//! Paid-tier per-board cooperative editing network client (`hub-contract 1.12`):
//! - Room join via [`Route::BoardCollabJoin`]
//! - Live RFC 6455 WebSocket stream via [`Route::BoardCollabWs`] (`ws://` / `wss://`)
//! - Out-of-band CAS binary asset pre-upload & verified fetch via
//!   [`Route::BoardCollabAssetPut`] and [`Route::BoardCollabAssetGet`]
//! - Reconnect catch-up from `last_server_seq`, automatic disjoint ID-lease
//!   renewal, and graceful non-blocking Team-tier entitlement handling
//!   (`collab.plan`).
//!
//! Offline-first invariant: this client is only constructed when a user
//! explicitly opts into a live cooperative editing session. Local-only
//! projects perform zero network calls and see zero paywall prompts.
use crate::collab_ws::{DEFAULT_CONNECT_TIMEOUT, WsConnection, WsError, WsMessage};
use crate::http::{Agents, Next, Silence};
use crate::model::Endpoint;
use crate::model::keys::Secret;
use sparksmith_core::collab::{
    CollabOpEnvelope, CollabOpPayload, CollabPresence, CollabRole, CollabSession, IdLease,
    RemoteApplyReport,
};
use sparksmith_core::{Engine, Operation, Outcome};
pub use sparksmith_hub_contract::account::Token as CollabToken;
pub use sparksmith_hub_contract::collab::{
    COLLAB_WS_TOKEN_HEADER, CollabAssetReceipt, CollabJoinReply, CollabJoinRequest, CollabWsFrame,
};
use sparksmith_hub_contract::e2ee::ProjectE2eePolicy;
use sparksmith_hub_contract::hash::bytes_hash;
use sparksmith_hub_contract::ids::{BoardSlug, ContentHash};
use sparksmith_hub_contract::limits::MAX_COLLAB_ASSET_BYTES;
use sparksmith_hub_contract::project::ProjectRef;
use sparksmith_hub_contract::route::Route;
use sparksmith_hub_contract::status::{ErrorBody, codes};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex, PoisonError};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

/// Low-water threshold of remaining IDs in a disjoint lease before the client
/// proactively requests a fresh block from the relay.
pub const LEASE_RENEW_LOW_WATER: u64 = 64;
/// Maximum JSON reply size for room join and receipt replies (2 MiB).
const MAX_COLLAB_JSON_BYTES: u64 = 2 * 1024 * 1024;
/// Default HTTP timeout for room join and CAS asset transfers.
pub const DEFAULT_COLLAB_HTTP_TIMEOUT: Duration = Duration::from_secs(30);
/// Canonical user-facing explanation when live Co-op Rooms are refused for
/// end-to-end encrypted projects (single source of truth shared with Desktop).
pub const E2EE_COLLAB_UNSUPPORTED_MESSAGE: &str = "Live Co-op Rooms are unavailable for end-to-end encrypted projects. Ordinary encrypted revision sync continues to work.";
/// Canonical user-facing explanation when a live Co-op Room must pause because
/// the local document fell out of sync with the room journal (single source of
/// truth shared with Desktop).
pub const COLLAB_RESYNC_REQUIRED_MESSAGE: &str =
    "Co-op Room paused: document fell out of sync. Pull/reopen the latest revision to rejoin.";

/// Format an actionable user-facing resync banner preserving any specific
/// server or engine diagnostic detail.
pub fn format_resync_required_message(detail: &str) -> String {
    let trimmed = detail.trim();
    if trimmed.is_empty() || trimmed == codes::COLLAB_RESYNC_REQUIRED {
        COLLAB_RESYNC_REQUIRED_MESSAGE.to_owned()
    } else if trimmed.starts_with("Co-op Room paused:") {
        trimmed.to_owned()
    } else {
        format!(
            "Co-op Room paused: document fell out of sync ({trimmed}). Pull/reopen the latest revision to rejoin."
        )
    }
}

/// Cooperative editing client errors, preserving contract error codes cleanly.
#[derive(Debug, thiserror::Error)]
pub enum CollabError {
    #[error("{0}")]
    Config(String),
    #[error("Not signed in to {0}. Sign in under Settings › Libraries to join a live session.")]
    NotSignedIn(String),
    /// Non-blocking Team-tier entitlement notice (`collab.plan`).
    #[error("{message}")]
    PlanRequired { message: String },
    /// Live Co-op Rooms are disabled for end-to-end encrypted projects
    /// (`e2ee.collab_unsupported`).
    #[error("{message}")]
    E2eeUnsupported { message: String },
    /// Authoritative project E2EE policy lookup failed (fail-closed refusal).
    #[error("{message}")]
    PolicyCheckFailed { message: String },
    /// Viewer attempted a mutation or asset upload (`collab.read_only`).
    #[error("{message}")]
    ReadOnly { message: String },
    /// Room reached its concurrent editor limit (`collab.room_full`).
    #[error("{message}")]
    RoomFull { message: String },
    /// Base project revision SHA-256 diverged from the room (`collab.base_mismatch`).
    #[error("{message}")]
    BaseMismatch { message: String },
    /// Sequence cursor fell behind the retained room journal, hit a sequence
    /// gap, or failed to apply cleanly (`collab.resync_required`).
    #[error("{message}")]
    ResyncRequired { message: String },
    /// Room or CAS asset not found (`collab.not_found`).
    #[error("{message}")]
    NotFound { message: String },
    /// CAS binary asset exceeds plan/contract limit (`collab.asset_too_large`).
    #[error("{message}")]
    AssetTooLarge { message: String },
    #[error("{message}")]
    Api {
        status: u16,
        code: Option<String>,
        message: String,
    },
    #[error("{0}")]
    Offline(String),
    #[error("{0}")]
    Integrity(String),
    #[error(transparent)]
    WebSocket(#[from] WsError),
    #[error(transparent)]
    Core(#[from] sparksmith_core::Error),
}

impl CollabError {
    pub fn is_plan_required(&self) -> bool {
        matches!(self, Self::PlanRequired { .. })
    }

    pub fn is_e2ee_unsupported(&self) -> bool {
        matches!(self, Self::E2eeUnsupported { .. })
    }

    pub fn is_policy_check_failed(&self) -> bool {
        matches!(self, Self::PolicyCheckFailed { .. })
    }

    pub fn is_read_only(&self) -> bool {
        matches!(self, Self::ReadOnly { .. })
    }

    pub fn is_resync_required(&self) -> bool {
        matches!(self, Self::ResyncRequired { .. })
    }

    pub fn code(&self) -> Option<&str> {
        match self {
            Self::PlanRequired { .. } => Some(codes::COLLAB_PLAN),
            Self::E2eeUnsupported { .. } => Some(codes::E2EE_COLLAB_UNSUPPORTED),
            Self::ReadOnly { .. } => Some(codes::COLLAB_READ_ONLY),
            Self::RoomFull { .. } => Some(codes::COLLAB_ROOM_FULL),
            Self::BaseMismatch { .. } => Some(codes::COLLAB_BASE_MISMATCH),
            Self::ResyncRequired { .. } => Some(codes::COLLAB_RESYNC_REQUIRED),
            Self::NotFound { .. } => Some(codes::COLLAB_NOT_FOUND),
            Self::AssetTooLarge { .. } => Some(codes::COLLAB_ASSET_TOO_LARGE),
            Self::Api { code, .. } => code.as_deref(),
            _ => None,
        }
    }
}

/// Incoming remote operation delivered by the room relay for application on a
/// host's visible [`Engine`].
#[derive(Clone, Debug)]
pub struct CollabIncomingOp {
    pub seq: u64,
    pub actor: String,
    pub client_op_id: String,
    pub operation: Operation,
    pub assets: Vec<ContentHash>,
    pub envelope: CollabOpEnvelope<CollabOpPayload>,
}

/// Events surfaced to the caller by [`CollabRoomClient::poll_incoming`] or
/// [`CollabSessionHandle::poll_events`].
#[derive(Clone, Debug)]
pub enum CollabEvent {
    OpApplied(RemoteApplyReport),
    RemoteOp(Box<CollabIncomingOp>),
    PresenceUpdated(CollabPresence),
    PeerLeft { session_id: String },
    LeaseRenewed(IdLease),
    ResyncRequired { message: String },
    ServerError { code: String, message: String },
    Closed { code: u16, reason: String },
}

/// HTTP client for cooperative editing room setup and out-of-band CAS assets.
#[derive(Clone)]
pub struct CollabHttpClient {
    endpoint: Endpoint,
    token: Secret,
    timeout: Duration,
}

impl CollabHttpClient {
    /// Construct from the OS keychain token for `registry_url`.
    pub fn from_keychain(registry_url: &str) -> Result<Self, CollabError> {
        let token = crate::model::keys::account_token_get(registry_url)
            .map_err(|e| CollabError::Config(e.to_string()))?
            .ok_or_else(|| CollabError::NotSignedIn(registry_url.to_owned()))?;
        Self::new(registry_url, token)
    }

    /// Construct with an explicit bearer token.
    pub fn new(registry_url: &str, token: Secret) -> Result<Self, CollabError> {
        let endpoint =
            Endpoint::parse(registry_url).map_err(|e| CollabError::Config(e.to_string()))?;
        endpoint
            .check_key_allowed()
            .map_err(|e| CollabError::Config(e.to_string()))?;
        Ok(Self {
            endpoint,
            token,
            timeout: DEFAULT_COLLAB_HTTP_TIMEOUT,
        })
    }

    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }

    pub fn base_url(&self) -> &str {
        self.endpoint.base()
    }

    /// Query Hub's authoritative E2EE policy (`Route::ProjectE2eePolicy`) for
    /// `project` and refuse live Co-op Rooms fail-closed whenever E2EE is
    /// enabled or the policy cannot be verified. Never trusts any local cache.
    pub fn ensure_collab_allowed(&self, project: &ProjectRef) -> Result<(), CollabError> {
        let path = Route::ProjectE2eePolicy(project.clone()).path();
        let raw = match self.request("GET", &path, None, MAX_COLLAB_JSON_BYTES) {
            Ok(bytes) => bytes,
            Err(err @ CollabError::E2eeUnsupported { .. }) => return Err(err),
            Err(err) => {
                return Err(CollabError::PolicyCheckFailed {
                    message: format!(
                        "Could not verify the project's E2EE policy with Sparksmith Hub ({err}). Refusing to open a live Co-op Room until encryption policy can be confirmed."
                    ),
                });
            }
        };
        let policy: ProjectE2eePolicy = serde_json::from_slice(&raw).map_err(|e| {
            CollabError::PolicyCheckFailed {
                message: format!(
                    "Could not parse the project's E2EE policy from Sparksmith Hub ({e}). Refusing to open a live Co-op Room."
                ),
            }
        })?;
        if policy.enabled {
            return Err(CollabError::E2eeUnsupported {
                message: E2EE_COLLAB_UNSUPPORTED_MESSAGE.into(),
            });
        }
        Ok(())
    }

    /// `POST /v1/projects/{publisher}/{project}/boards/main/collab/join` (`Route::BoardCollabJoin`).
    pub fn join_room(
        &self,
        project: &ProjectRef,
        request: &CollabJoinRequest,
    ) -> Result<CollabJoinReply, CollabError> {
        self.join_board_room(project, &BoardSlug::main(), request)
    }

    /// `POST /v1/projects/{publisher}/{project}/boards/{board}/collab/join` (`Route::BoardCollabJoin`).
    ///
    /// Always checks Hub's authoritative E2EE policy first (fail-closed).
    pub fn join_board_room(
        &self,
        project: &ProjectRef,
        board: &BoardSlug,
        request: &CollabJoinRequest,
    ) -> Result<CollabJoinReply, CollabError> {
        self.ensure_collab_allowed(project)?;
        let body = serde_json::to_vec(request)
            .map_err(|e| CollabError::Config(format!("could not encode room join request: {e}")))?;
        let raw = self.request(
            "POST",
            &Route::BoardCollabJoin(project.clone(), board.clone()).path(),
            Some((&body, "application/json")),
            MAX_COLLAB_JSON_BYTES,
        )?;
        serde_json::from_slice(&raw)
            .map_err(|e| CollabError::Offline(format!("invalid room join reply JSON: {e}")))
    }

    /// `PUT /v1/projects/{publisher}/{project}/boards/main/collab/assets/{sha256}` (`Route::BoardCollabAssetPut`).
    pub fn upload_asset(
        &self,
        project: &ProjectRef,
        bytes: &[u8],
    ) -> Result<CollabAssetReceipt, CollabError> {
        self.upload_board_asset(project, &BoardSlug::main(), bytes)
    }

    /// `PUT /v1/projects/{publisher}/{project}/boards/{board}/collab/assets/{sha256}` (`Route::BoardCollabAssetPut`).
    pub fn upload_board_asset(
        &self,
        project: &ProjectRef,
        board: &BoardSlug,
        bytes: &[u8],
    ) -> Result<CollabAssetReceipt, CollabError> {
        if bytes.len() as u64 > MAX_COLLAB_ASSET_BYTES {
            return Err(CollabError::AssetTooLarge {
                message: format!(
                    "asset is {} bytes; maximum allowed is {MAX_COLLAB_ASSET_BYTES} bytes",
                    bytes.len()
                ),
            });
        }
        let sha256 = bytes_hash(bytes);
        let raw = self.request(
            "PUT",
            &Route::BoardCollabAssetPut(project.clone(), board.clone(), sha256).path(),
            Some((bytes, "application/octet-stream")),
            MAX_COLLAB_JSON_BYTES,
        )?;
        let receipt: CollabAssetReceipt = serde_json::from_slice(&raw)
            .map_err(|e| CollabError::Offline(format!("invalid asset receipt JSON: {e}")))?;
        if receipt.sha256 != sha256 {
            return Err(CollabError::Integrity(format!(
                "uploaded asset hash mismatch (expected {sha256}, server returned {})",
                receipt.sha256
            )));
        }
        Ok(receipt)
    }

    /// `GET /v1/projects/{publisher}/{project}/boards/main/collab/assets/{sha256}` (`Route::BoardCollabAssetGet`).
    pub fn download_asset(
        &self,
        project: &ProjectRef,
        sha256: ContentHash,
    ) -> Result<Vec<u8>, CollabError> {
        self.download_board_asset(project, &BoardSlug::main(), sha256)
    }

    /// `GET /v1/projects/{publisher}/{project}/boards/{board}/collab/assets/{sha256}` (`Route::BoardCollabAssetGet`).
    pub fn download_board_asset(
        &self,
        project: &ProjectRef,
        board: &BoardSlug,
        sha256: ContentHash,
    ) -> Result<Vec<u8>, CollabError> {
        let bytes = self.request(
            "GET",
            &Route::BoardCollabAssetGet(project.clone(), board.clone(), sha256).path(),
            None,
            MAX_COLLAB_ASSET_BYTES + 1024,
        )?;
        let actual = bytes_hash(&bytes);
        if actual != sha256 {
            return Err(CollabError::Integrity(format!(
                "downloaded asset failed SHA-256 verification (expected {sha256}, got {actual})"
            )));
        }
        Ok(bytes)
    }

    fn ws_url(
        &self,
        project: &ProjectRef,
        board: &BoardSlug,
        room_id: &str,
        session_id: &str,
        after_seq: u64,
    ) -> Result<String, CollabError> {
        let base = self.endpoint.base().trim_end_matches('/');
        let ws_base = if let Some(rest) = base.strip_prefix("https://") {
            format!("wss://{rest}")
        } else if let Some(rest) = base.strip_prefix("http://") {
            format!("ws://{rest}")
        } else {
            return Err(CollabError::Config(format!(
                "unsupported endpoint scheme for WebSocket: {base}"
            )));
        };
        let path = Route::BoardCollabWs(project.clone(), board.clone()).path();
        Ok(format!(
            "{ws_base}{path}?room_id={room_id}&session_id={session_id}&after_seq={after_seq}"
        ))
    }

    fn connect_ws(
        &self,
        project: &ProjectRef,
        board: &BoardSlug,
        room_id: &str,
        session_id: &str,
        after_seq: u64,
        ws_token: Option<&Secret>,
    ) -> Result<WsConnection, CollabError> {
        let ws_url = self.ws_url(project, board, room_id, session_id, after_seq)?;
        // Contract 1.14 (C1): keep the account session token in `Authorization: Bearer`
        // and send the short-lived room WebSocket ticket in `COLLAB_WS_TOKEN_HEADER`
        // (`x-sparksmith-ws-token`).
        let auth_header = format!("Bearer {}", self.token.expose());
        let mut headers: Vec<(&str, &str)> = Vec::with_capacity(2);
        headers.push(("Authorization", auth_header.as_str()));
        if let Some(tok) = ws_token {
            headers.push((COLLAB_WS_TOKEN_HEADER, tok.expose()));
        }
        WsConnection::connect(&ws_url, &headers, DEFAULT_CONNECT_TIMEOUT).map_err(map_ws_error)
    }

    fn request(
        &self,
        method: &'static str,
        path: &str,
        body: Option<(&[u8], &'static str)>,
        limit: u64,
    ) -> Result<Vec<u8>, CollabError> {
        let url = format!("{}{path}", self.endpoint.base());
        let agents = Agents::new(self.endpoint.is_loopback());
        let bearer = format!("Bearer {}", self.token.expose());
        let token_clean = self.token.clone();
        let payload = body.map(|(b, ct)| (b.to_vec(), ct));
        let silence = Silence {
            after: Some(self.timeout),
            set_in: "Cooperative Editing",
        };
        let running = agents
            .start(move |agent, said| {
                let res = send_http(
                    agent,
                    method,
                    &url,
                    &bearer,
                    &token_clean,
                    payload.as_ref().map(|(b, ct)| (b.as_slice(), *ct)),
                    limit,
                    silence,
                );
                let _ = said.send(res);
            })
            .map_err(CollabError::Offline)?;
        match running.next() {
            Next::Step(res) => {
                running.done();
                res
            }
            Next::Cancelled => Err(CollabError::Offline("cooperative request cancelled".into())),
            Next::Gone => Err(CollabError::Offline(
                "cooperative request ended without an answer".into(),
            )),
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn send_http(
    agent: &ureq::Agent,
    method: &str,
    url: &str,
    bearer: &str,
    token: &Secret,
    body: Option<(&[u8], &str)>,
    limit: u64,
    silence: Silence,
) -> Result<Vec<u8>, CollabError> {
    let after = silence.after;
    let map_err = |e: ureq::Error| {
        if crate::http::silent(&e) {
            CollabError::Offline(silence.why("cooperative editing"))
        } else {
            CollabError::Offline(token.redact(&e.to_string()))
        }
    };
    let mut response = match method {
        "GET" => agent
            .get(url)
            .config()
            .timeout_per_read(after)
            .timeout_connect(after)
            .timeout_resolve(after)
            .build()
            .header("authorization", bearer)
            .call()
            .map_err(map_err)?,
        "POST" => {
            let (bytes, ct) = body.unwrap_or((&[], "application/json"));
            agent
                .post(url)
                .config()
                .timeout_per_read(after)
                .timeout_connect(after)
                .timeout_resolve(after)
                .build()
                .header("authorization", bearer)
                .header("content-type", ct)
                .send(bytes)
                .map_err(map_err)?
        }
        "PUT" => {
            let (bytes, ct) = body.unwrap_or((&[], "application/octet-stream"));
            agent
                .put(url)
                .config()
                .timeout_per_read(after)
                .timeout_connect(after)
                .timeout_resolve(after)
                .build()
                .header("authorization", bearer)
                .header("content-type", ct)
                .send(bytes)
                .map_err(map_err)?
        }
        other => {
            return Err(CollabError::Config(format!(
                "unsupported HTTP method {other}"
            )));
        }
    };

    let status = response.status().as_u16();
    if (300..400).contains(&status) {
        return Err(CollabError::Api {
            status,
            code: None,
            message: "the server redirected the cooperative editing request".into(),
        });
    }
    let raw = response
        .body_mut()
        .with_config()
        .limit(limit)
        .read_to_vec()
        .map_err(|e| CollabError::Offline(token.redact(&e.to_string())))?;
    if (200..300).contains(&status) {
        return Ok(raw);
    }
    Err(map_api_error(status, &raw))
}

fn map_api_error(status: u16, raw: &[u8]) -> CollabError {
    let parsed = ErrorBody::read(raw);
    let code = (!parsed.error.code.is_empty()).then_some(parsed.error.code);
    let message = parsed
        .error
        .message
        .filter(|m| !m.trim().is_empty())
        .unwrap_or_else(|| {
            if code.as_deref() == Some(codes::COLLAB_PLAN) {
                "Live cooperative editing requires a Team plan. Local editing remains available offline."
                    .into()
            } else if code.as_deref() == Some(codes::E2EE_COLLAB_UNSUPPORTED) {
                E2EE_COLLAB_UNSUPPORTED_MESSAGE.into()
            } else if code.as_deref() == Some(codes::COLLAB_RESYNC_REQUIRED) {
                COLLAB_RESYNC_REQUIRED_MESSAGE.into()
            } else {
                format!("Server returned HTTP {status}.")
            }
        });
    match code.as_deref() {
        Some(codes::COLLAB_PLAN) => CollabError::PlanRequired { message },
        Some(codes::E2EE_COLLAB_UNSUPPORTED) => CollabError::E2eeUnsupported { message },
        Some(codes::COLLAB_READ_ONLY) => CollabError::ReadOnly { message },
        Some(codes::COLLAB_ROOM_FULL) => CollabError::RoomFull { message },
        Some(codes::COLLAB_BASE_MISMATCH) => CollabError::BaseMismatch { message },
        Some(codes::COLLAB_RESYNC_REQUIRED) => CollabError::ResyncRequired {
            message: format_resync_required_message(&message),
        },
        Some(codes::COLLAB_NOT_FOUND) => CollabError::NotFound { message },
        Some(codes::COLLAB_ASSET_TOO_LARGE) => CollabError::AssetTooLarge { message },
        _ => CollabError::Api {
            status,
            code,
            message,
        },
    }
}

fn is_e2ee_policy_close(code: u16, reason: &str) -> bool {
    let lower = reason.to_ascii_lowercase();
    lower.contains(codes::E2EE_COLLAB_UNSUPPORTED)
        || (code == 1008 && (lower.contains("e2ee") || lower.contains("encrypt")))
}

fn is_resync_required_close(code: u16, reason: &str) -> bool {
    let lower = reason.to_ascii_lowercase();
    lower.contains(codes::COLLAB_RESYNC_REQUIRED) || (code == 1008 && lower.contains("resync"))
}

fn normalize_e2ee_reason(reason: &str) -> String {
    let trimmed = reason.trim();
    if trimmed.is_empty() || trimmed == codes::E2EE_COLLAB_UNSUPPORTED {
        E2EE_COLLAB_UNSUPPORTED_MESSAGE.to_owned()
    } else {
        trimmed.to_owned()
    }
}

/// Validate that the room's retained journal can losslessly replay every
/// operation strictly after `reply.replay_from_seq` using the single-source-of-truth
/// contract helper [`CollabJoinReply::can_replay_from`].
fn validate_join_replay_cursor(reply: &CollabJoinReply) -> Result<u64, CollabError> {
    let cursor = reply.replay_from_seq;
    if !reply.can_replay_from(cursor) {
        return Err(CollabError::ResyncRequired {
            message: format_resync_required_message(&format!(
                "room journal starts at seq {} (head seq {}) and cannot replay from snapshot seq {cursor}",
                reply.journal_min_seq, reply.seq
            )),
        });
    }
    Ok(cursor)
}

/// Live cooperative editing room client combining HTTP room/CAS operations,
/// RFC 6455 WebSocket streaming (contract 1.14 [`CollabWsFrame`] +
/// [`COLLAB_WS_TOKEN_HEADER`]), peer presence, and [`CollabSession`].
pub struct CollabRoomClient {
    http: CollabHttpClient,
    project: ProjectRef,
    board: BoardSlug,
    ws_token: Option<Secret>,
    ws: WsConnection,
    session: CollabSession,
    peers: BTreeMap<String, CollabPresence>,
    received_seq: u64,
    applied_server_seq: u64,
    closed: bool,
    e2ee_revoked_message: Option<String>,
    resync_required_message: Option<String>,
}

impl CollabRoomClient {
    /// Join a cooperative editing room on board `main` via `Route::BoardCollabJoin`
    /// and open its WebSocket stream via `Route::BoardCollabWs`.
    pub fn connect(
        http: CollabHttpClient,
        project: ProjectRef,
        engine: Engine,
        join_req: CollabJoinRequest,
    ) -> Result<Self, CollabError> {
        Self::connect_board(http, project, BoardSlug::main(), engine, join_req)
    }

    /// Join a board-scoped cooperative editing room via `Route::BoardCollabJoin`
    /// and open its WebSocket stream via `Route::BoardCollabWs`.
    pub fn connect_board(
        http: CollabHttpClient,
        project: ProjectRef,
        board: BoardSlug,
        engine: Engine,
        join_req: CollabJoinRequest,
    ) -> Result<Self, CollabError> {
        let reply = http.join_board_room(&project, &board, &join_req)?;
        let initial_seq = validate_join_replay_cursor(&reply)?;
        let ws_token = reply
            .ws_token
            .as_ref()
            .and_then(|tok| Secret::new(tok.0.as_str()));
        let ws = http.connect_ws(
            &project,
            &board,
            &reply.room_id,
            &reply.session_id,
            initial_seq,
            ws_token.as_ref(),
        )?;

        let session = CollabSession::new(
            reply.room_id,
            reply.session_id,
            reply.role,
            reply.base_revision,
            initial_seq,
            reply.id_lease,
            engine,
        );
        let mut peers = BTreeMap::new();
        for participant in reply.participants {
            peers.insert(participant.session_id.clone(), participant);
        }

        Ok(Self {
            http,
            project,
            board,
            ws_token,
            ws,
            session,
            peers,
            received_seq: initial_seq,
            applied_server_seq: initial_seq,
            closed: false,
            e2ee_revoked_message: None,
            resync_required_message: None,
        })
    }

    pub fn is_closed(&self) -> bool {
        self.closed || self.ws.is_closed()
    }

    pub fn is_e2ee_revoked(&self) -> bool {
        self.e2ee_revoked_message.is_some()
    }

    pub fn is_resync_required(&self) -> bool {
        self.resync_required_message.is_some()
    }

    pub fn resync_required_message(&self) -> Option<&str> {
        self.resync_required_message.as_deref()
    }

    /// Highest contiguous server sequence verified applied to the engine.
    pub fn applied_server_seq(&self) -> u64 {
        self.applied_server_seq
    }

    /// Highest server sequence received over the WebSocket wire.
    pub fn received_server_seq(&self) -> u64 {
        self.received_seq
    }

    /// Record that the host verified and applied `seq` cleanly, checking strict
    /// monotonic continuity (`seq == applied_server_seq + 1`).
    pub fn mark_op_applied(&mut self, seq: u64) -> Result<(), CollabError> {
        if let Some(message) = &self.resync_required_message {
            return Err(CollabError::ResyncRequired {
                message: message.clone(),
            });
        }
        if seq <= self.applied_server_seq {
            return Ok(());
        }
        let expected = self.applied_server_seq.saturating_add(1);
        if seq != expected {
            let message = self.halt_for_resync(&format!(
                "sequence gap: expected op seq {expected} before applying seq {seq}"
            ));
            return Err(CollabError::ResyncRequired { message });
        }
        self.applied_server_seq = seq;
        self.received_seq = self.received_seq.max(seq);
        Ok(())
    }

    /// Report that applying `seq` failed on the host engine: never advances
    /// `applied_server_seq`, immediately halts outbound operations, and closes
    /// the WebSocket session fail-closed.
    pub fn report_apply_failed(&mut self, seq: u64, err: impl Into<String>) -> String {
        let detail = err.into();
        self.halt_for_resync(&format!("failed to apply remote op seq {seq}: {detail}"))
    }

    fn halt_for_resync(&mut self, detail: &str) -> String {
        let reason = format_resync_required_message(detail);
        self.resync_required_message = Some(reason.clone());
        self.closed = true;
        let _ = self.ws.send_close(1008, codes::COLLAB_RESYNC_REQUIRED);
        reason
    }

    fn ensure_session_open(&self) -> Result<(), CollabError> {
        if let Some(message) = &self.e2ee_revoked_message {
            return Err(CollabError::E2eeUnsupported {
                message: message.clone(),
            });
        }
        if let Some(message) = &self.resync_required_message {
            return Err(CollabError::ResyncRequired {
                message: message.clone(),
            });
        }
        if self.closed || self.ws.is_closed() {
            return Err(CollabError::Offline(
                "cooperative editing session is disconnected".into(),
            ));
        }
        Ok(())
    }

    pub fn session(&self) -> &CollabSession {
        &self.session
    }

    pub fn session_mut(&mut self) -> &mut CollabSession {
        &mut self.session
    }

    pub fn peers(&self) -> &BTreeMap<String, CollabPresence> {
        &self.peers
    }

    pub fn role(&self) -> CollabRole {
        self.session.role()
    }

    /// Pre-upload one or more binary blobs to the room's CAS store
    /// (`Route::BoardCollabAssetPut`) before submitting an op that references them.
    pub fn pre_upload_assets(&self, blobs: &[&[u8]]) -> Result<Vec<ContentHash>, CollabError> {
        self.ensure_session_open()?;
        if !self.session.role().can_edit() {
            return Err(CollabError::ReadOnly {
                message: "Viewers cannot upload assets to a cooperative editing room.".into(),
            });
        }
        let mut hashes = Vec::with_capacity(blobs.len());
        for blob in blobs {
            let receipt = self
                .http
                .upload_board_asset(&self.project, &self.board, blob)?;
            hashes.push(receipt.sha256);
        }
        Ok(hashes)
    }

    /// Download and SHA-256 verify a content-addressed binary asset
    /// (`Route::BoardCollabAssetGet`).
    pub fn download_asset(&self, sha256: ContentHash) -> Result<Vec<u8>, CollabError> {
        self.http
            .download_board_asset(&self.project, &self.board, sha256)
    }

    /// Apply a local [`Operation`] optimistically and broadcast it as a
    /// [`CollabWsFrame::Op`] frame if shared.
    pub fn submit_local(
        &mut self,
        operation: Operation,
        assets: Vec<ContentHash>,
        now_unix: u64,
    ) -> Result<Outcome, CollabError> {
        self.ensure_session_open()?;
        let applied = self
            .session
            .apply_local_with_assets(operation, assets, now_unix)
            .map_err(map_core_error)?;
        if let Some(envelope) = applied.broadcast {
            self.send_frame(&CollabWsFrame::Op(envelope))?;
        }
        Ok(applied.outcome)
    }

    /// Per-user compensating undo: applies inverse domain commands and
    /// broadcasts them without clobbering concurrent edits from peers.
    pub fn undo_local(&mut self, now_unix: u64) -> Result<usize, CollabError> {
        self.ensure_session_open()?;
        let envelopes = self.session.undo_local(now_unix).map_err(map_core_error)?;
        let count = envelopes.len();
        for env in envelopes {
            self.send_frame(&CollabWsFrame::Op(env))?;
        }
        Ok(count)
    }

    /// Per-user compensating redo.
    pub fn redo_local(&mut self, now_unix: u64) -> Result<usize, CollabError> {
        self.ensure_session_open()?;
        let envelopes = self.session.redo_local(now_unix).map_err(map_core_error)?;
        let count = envelopes.len();
        for env in envelopes {
            self.send_frame(&CollabWsFrame::Op(env))?;
        }
        Ok(count)
    }

    /// Broadcast this client's live cursor, workspace, and selection state.
    pub fn send_presence(&mut self, mut presence: CollabPresence) -> Result<(), CollabError> {
        self.ensure_session_open()?;
        presence.session_id = self.session.session_id().to_owned();
        presence.role = self.session.role();
        self.send_frame(&CollabWsFrame::Presence(presence))
    }

    /// Re-open the WebSocket connection with `after_seq = applied_server_seq` so
    /// Hub replays missed frames, and re-send any still-unconfirmed local
    /// pending operations. Re-checks Hub's authoritative E2EE policy first
    /// (fail-closed) and refuses to reconnect once a resync is required.
    pub fn reconnect(&mut self) -> Result<(), CollabError> {
        if let Some(message) = &self.e2ee_revoked_message {
            return Err(CollabError::E2eeUnsupported {
                message: message.clone(),
            });
        }
        if let Some(message) = &self.resync_required_message {
            return Err(CollabError::ResyncRequired {
                message: message.clone(),
            });
        }
        self.http.ensure_collab_allowed(&self.project)?;
        let after_seq = self.applied_server_seq;
        let new_ws = match self.http.connect_ws(
            &self.project,
            &self.board,
            self.session.room_id(),
            self.session.session_id(),
            after_seq,
            self.ws_token.as_ref(),
        ) {
            Ok(ws) => ws,
            Err(CollabError::ResyncRequired { message }) => {
                let formatted = format_resync_required_message(&message);
                self.resync_required_message = Some(formatted.clone());
                self.closed = true;
                return Err(CollabError::ResyncRequired { message: formatted });
            }
            Err(err) => return Err(err),
        };
        let old_ws = std::mem::replace(&mut self.ws, new_ws);
        old_ws.close();
        self.closed = false;

        for env in self.session.pending_envelopes() {
            self.send_frame(&CollabWsFrame::Op(env))?;
        }
        Ok(())
    }

    /// Poll and process incoming [`CollabWsFrame`] messages for up to `budget`.
    pub fn poll_incoming(&mut self, budget: Duration) -> Result<Vec<CollabEvent>, CollabError> {
        let deadline = Instant::now() + budget;
        let mut events = Vec::new();
        loop {
            let now = Instant::now();
            if now >= deadline && !events.is_empty() {
                break;
            }
            let remaining = deadline
                .saturating_duration_since(now)
                .max(Duration::from_millis(5));
            self.ws.set_read_timeout(Some(remaining))?;
            match self.ws.try_read_message()? {
                None => break,
                Some(WsMessage::Text(text)) => {
                    let frame: CollabWsFrame<CollabOpPayload> = serde_json::from_str(&text)
                        .map_err(|e| {
                            CollabError::Offline(format!("invalid collab WS frame: {e}"))
                        })?;
                    match frame {
                        CollabWsFrame::Op(envelope) => {
                            if envelope.seq == 0 {
                                let reason =
                                    self.halt_for_resync("server delivered unsequenced op (seq 0)");
                                events.push(CollabEvent::ResyncRequired {
                                    message: reason.clone(),
                                });
                                events.push(CollabEvent::Closed { code: 1008, reason });
                                break;
                            }
                            if envelope.seq <= self.applied_server_seq {
                                let report = self.session.apply_remote(envelope)?;
                                events.push(CollabEvent::OpApplied(report));
                                continue;
                            }
                            let expected = self.applied_server_seq.saturating_add(1);
                            if envelope.seq != expected {
                                let reason = self.halt_for_resync(&format!(
                                    "sequence gap: expected op seq {expected}, received seq {}",
                                    envelope.seq
                                ));
                                events.push(CollabEvent::ResyncRequired {
                                    message: reason.clone(),
                                });
                                events.push(CollabEvent::Closed { code: 1008, reason });
                                break;
                            }
                            self.received_seq = self.received_seq.max(envelope.seq);
                            let op_seq = envelope.seq;
                            let op_client_id = envelope.client_op_id.clone();
                            let is_remote = envelope.actor != self.session.session_id();
                            let incoming = is_remote.then(|| CollabIncomingOp {
                                seq: envelope.seq,
                                actor: envelope.actor.clone(),
                                client_op_id: envelope.client_op_id.clone(),
                                operation: envelope.payload.operation.clone(),
                                assets: envelope.payload.assets.clone(),
                                envelope: envelope.clone(),
                            });
                            let report = match self.session.apply_remote(envelope) {
                                Ok(report) => report,
                                Err(err) => {
                                    let reason = self.report_apply_failed(op_seq, err.to_string());
                                    events.push(CollabEvent::ResyncRequired {
                                        message: reason.clone(),
                                    });
                                    events.push(CollabEvent::Closed { code: 1008, reason });
                                    break;
                                }
                            };
                            if let Some(conflict) = report
                                .conflicts
                                .iter()
                                .find(|c| c.client_op_id == op_client_id)
                            {
                                let reason = self.report_apply_failed(
                                    op_seq,
                                    format!("{}: {}", conflict.command, conflict.reason),
                                );
                                events.push(CollabEvent::ResyncRequired {
                                    message: reason.clone(),
                                });
                                events.push(CollabEvent::Closed { code: 1008, reason });
                                break;
                            }
                            self.applied_server_seq = op_seq;
                            events.push(CollabEvent::OpApplied(report));
                            if let Some(op) = incoming {
                                events.push(CollabEvent::RemoteOp(Box::new(op)));
                            }
                        }
                        CollabWsFrame::Presence(presence) => {
                            self.peers
                                .insert(presence.session_id.clone(), presence.clone());
                            events.push(CollabEvent::PresenceUpdated(presence));
                        }
                        CollabWsFrame::Leave { session_id } => {
                            self.peers.remove(&session_id);
                            events.push(CollabEvent::PeerLeft { session_id });
                        }
                        CollabWsFrame::Error { code, message } => {
                            if code == codes::E2EE_COLLAB_UNSUPPORTED {
                                let reason = normalize_e2ee_reason(&message);
                                self.e2ee_revoked_message = Some(reason.clone());
                                self.closed = true;
                                let _ = self.ws.send_close(1008, codes::E2EE_COLLAB_UNSUPPORTED);
                                events.push(CollabEvent::ServerError {
                                    code,
                                    message: reason.clone(),
                                });
                                events.push(CollabEvent::Closed { code: 1008, reason });
                                break;
                            }
                            if code == codes::COLLAB_RESYNC_REQUIRED {
                                let reason = self.halt_for_resync(&message);
                                events.push(CollabEvent::ResyncRequired {
                                    message: reason.clone(),
                                });
                                events.push(CollabEvent::ServerError {
                                    code,
                                    message: reason.clone(),
                                });
                                events.push(CollabEvent::Closed { code: 1008, reason });
                                break;
                            }
                            events.push(CollabEvent::ServerError { code, message });
                        }
                    }
                }
                Some(WsMessage::Close { code, reason }) => {
                    self.closed = true;
                    let final_reason = if is_e2ee_policy_close(code, &reason) {
                        let normalized = normalize_e2ee_reason(&reason);
                        self.e2ee_revoked_message = Some(normalized.clone());
                        normalized
                    } else if is_resync_required_close(code, &reason) {
                        let normalized = format_resync_required_message(&reason);
                        self.resync_required_message = Some(normalized.clone());
                        events.push(CollabEvent::ResyncRequired {
                            message: normalized.clone(),
                        });
                        normalized
                    } else {
                        reason
                    };
                    events.push(CollabEvent::Closed {
                        code,
                        reason: final_reason,
                    });
                    break;
                }
                Some(WsMessage::Ping(_) | WsMessage::Pong(_) | WsMessage::Binary(_)) => {}
            }
            if Instant::now() >= deadline {
                break;
            }
        }
        Ok(events)
    }

    /// Convenience helper draining only remote peer operations arriving within `budget`.
    pub fn poll_incoming_ops(
        &mut self,
        budget: Duration,
    ) -> Result<Vec<CollabIncomingOp>, CollabError> {
        let events = self.poll_incoming(budget)?;
        Ok(events
            .into_iter()
            .filter_map(|ev| match ev {
                CollabEvent::RemoteOp(op) => Some(*op),
                _ => None,
            })
            .collect())
    }

    /// Close the live WebSocket session cleanly.
    pub fn disconnect(self) {
        self.ws.close();
    }

    fn send_frame(&mut self, frame: &CollabWsFrame<CollabOpPayload>) -> Result<(), CollabError> {
        let json = serde_json::to_string(frame)
            .map_err(|e| CollabError::Config(format!("could not encode collab WS frame: {e}")))?;
        self.ws.send_text(&json)?;
        Ok(())
    }

    /// Test-only helper to transmit an unvalidated raw op frame directly to the
    /// relay (used to prove server-side enforcement of `collab.read_only`).
    #[cfg(test)]
    fn send_raw_op_for_test(
        &mut self,
        envelope: CollabOpEnvelope<CollabOpPayload>,
    ) -> Result<(), CollabError> {
        self.send_frame(&CollabWsFrame::Op(envelope))
    }
}

/// Tracks received wire sequence separately from engine-committed applied
/// sequence so unapplied remote ops never advance the durable applied cursor,
/// while self-echoed local ops advance only once all earlier remote ops have
/// been verified applied.
struct SeqTracker {
    received_seq: u64,
    applied_seq: u64,
    pending_self_acks: BTreeSet<u64>,
    pending_remote_seqs: BTreeSet<u64>,
}

impl SeqTracker {
    fn new(initial_seq: u64) -> Self {
        Self {
            received_seq: initial_seq,
            applied_seq: initial_seq,
            pending_self_acks: BTreeSet::new(),
            pending_remote_seqs: BTreeSet::new(),
        }
    }

    fn advance_self_acks(&mut self) {
        while self
            .pending_self_acks
            .remove(&self.applied_seq.saturating_add(1))
        {
            self.applied_seq = self.applied_seq.saturating_add(1);
        }
    }

    fn record_self_echo(&mut self, seq: u64) {
        self.received_seq = self.received_seq.max(seq);
        if seq > self.applied_seq {
            self.pending_self_acks.insert(seq);
            self.advance_self_acks();
        }
    }

    fn record_remote_received(&mut self, seq: u64) {
        self.received_seq = self.received_seq.max(seq);
        if seq > self.applied_seq {
            self.pending_remote_seqs.insert(seq);
        }
    }
}

/// Non-blocking, thread-backed cooperative editing session handle designed for
/// Desktop's visible UI [`Engine`] loop (C1).
///
/// Unlike an isolated clone worker, [`CollabSessionHandle`] owns only the live
/// WebSocket transport and exposes lock-free/channel-backed [`Self::send_op`]
/// (to forward local committed [`Operation`]s to the room) and
/// [`Self::poll_incoming_ops`] (to drain remote peer [`Operation`]s for direct
/// application to the visible [`Engine`]).
///
/// Hosts MUST call [`Self::mark_op_applied`] only after [`Engine::apply`]
/// succeeds and [`Self::report_apply_failed`] on any application error so the
/// verified applied sequence cursor never advances past unapplied operations.
pub struct CollabSessionHandle {
    room_id: String,
    session_id: String,
    role: CollabRole,
    base_revision: ContentHash,
    id_lease: Option<IdLease>,
    next_op_seq: AtomicU64,
    seq_tracker: Arc<Mutex<SeqTracker>>,
    peers: Arc<Mutex<BTreeMap<String, CollabPresence>>>,
    seen_local_ops: Arc<Mutex<BTreeSet<String>>>,
    out_tx: Sender<CollabWsFrame<CollabOpPayload>>,
    in_ops_rx: Mutex<Receiver<CollabIncomingOp>>,
    in_events_tx: Sender<CollabEvent>,
    in_events_rx: Mutex<Receiver<CollabEvent>>,
    stop: Arc<AtomicBool>,
    e2ee_revoked: Arc<AtomicBool>,
    revoked_message: Arc<Mutex<Option<String>>>,
    resync_required: Arc<AtomicBool>,
    resync_message: Arc<Mutex<Option<String>>>,
    worker: Option<JoinHandle<()>>,
}

impl CollabSessionHandle {
    /// Join a board's cooperative editing room, open its authenticated
    /// WebSocket stream (using `Authorization` + [`COLLAB_WS_TOKEN_HEADER`]),
    /// and start the background frame relay thread.
    pub fn connect(
        http: CollabHttpClient,
        project: ProjectRef,
        board: BoardSlug,
        join_req: CollabJoinRequest,
    ) -> Result<Self, CollabError> {
        let reply = http.join_board_room(&project, &board, &join_req)?;
        let initial_seq = validate_join_replay_cursor(&reply)?;
        let ws_token = reply
            .ws_token
            .as_ref()
            .and_then(|tok| Secret::new(tok.0.as_str()));
        let mut ws = http.connect_ws(
            &project,
            &board,
            &reply.room_id,
            &reply.session_id,
            initial_seq,
            ws_token.as_ref(),
        )?;
        let _ = ws.set_read_timeout(Some(Duration::from_millis(20)));

        let mut initial_peers = BTreeMap::new();
        for p in reply.participants {
            initial_peers.insert(p.session_id.clone(), p);
        }
        let peers = Arc::new(Mutex::new(initial_peers));
        let seq_tracker = Arc::new(Mutex::new(SeqTracker::new(initial_seq)));
        let seen_local_ops = Arc::new(Mutex::new(BTreeSet::<String>::new()));
        let stop = Arc::new(AtomicBool::new(false));
        let e2ee_revoked = Arc::new(AtomicBool::new(false));
        let revoked_message = Arc::new(Mutex::new(None::<String>));
        let resync_required = Arc::new(AtomicBool::new(false));
        let resync_message = Arc::new(Mutex::new(None::<String>));
        let (out_tx, out_rx) = mpsc::channel::<CollabWsFrame<CollabOpPayload>>();
        let (in_ops_tx, in_ops_rx) = mpsc::channel::<CollabIncomingOp>();
        let (in_events_tx, in_events_rx) = mpsc::channel::<CollabEvent>();

        let session_id_bg = reply.session_id.clone();
        let peers_bg = Arc::clone(&peers);
        let seq_bg = Arc::clone(&seq_tracker);
        let seen_bg = Arc::clone(&seen_local_ops);
        let stop_bg = Arc::clone(&stop);
        let e2ee_revoked_bg = Arc::clone(&e2ee_revoked);
        let revoked_msg_bg = Arc::clone(&revoked_message);
        let resync_required_bg = Arc::clone(&resync_required);
        let resync_msg_bg = Arc::clone(&resync_message);
        let events_tx_bg = in_events_tx.clone();

        let worker = std::thread::Builder::new()
            .name("sparksmith-collab-ws".into())
            .spawn(move || {
                while !stop_bg.load(Ordering::Acquire) && !ws.is_closed() {
                    while let Ok(frame) = out_rx.try_recv() {
                        if stop_bg.load(Ordering::Acquire)
                            || e2ee_revoked_bg.load(Ordering::Acquire)
                            || resync_required_bg.load(Ordering::Acquire)
                        {
                            break;
                        }
                        if let Ok(json) = serde_json::to_string(&frame)
                            && ws.send_text(&json).is_err()
                        {
                            stop_bg.store(true, Ordering::Release);
                            break;
                        }
                    }
                    if stop_bg.load(Ordering::Acquire) {
                        break;
                    }
                    match ws.try_read_message() {
                        Ok(None) => {}
                        Ok(Some(WsMessage::Text(text))) => {
                            let Ok(frame) =
                                serde_json::from_str::<CollabWsFrame<CollabOpPayload>>(&text)
                            else {
                                continue;
                            };
                            match frame {
                                CollabWsFrame::Op(envelope) => {
                                    if envelope.seq == 0 {
                                        let reason = format_resync_required_message(
                                            "server delivered unsequenced op (seq 0)",
                                        );
                                        *resync_msg_bg
                                            .lock()
                                            .unwrap_or_else(PoisonError::into_inner) =
                                            Some(reason.clone());
                                        resync_required_bg.store(true, Ordering::Release);
                                        stop_bg.store(true, Ordering::Release);
                                        let _ = ws.send_close(1008, codes::COLLAB_RESYNC_REQUIRED);
                                        let _ = events_tx_bg.send(CollabEvent::ResyncRequired {
                                            message: reason.clone(),
                                        });
                                        let _ = events_tx_bg
                                            .send(CollabEvent::Closed { code: 1008, reason });
                                        break;
                                    }

                                    let removed_local = seen_bg
                                        .lock()
                                        .unwrap_or_else(PoisonError::into_inner)
                                        .remove(&envelope.client_op_id);
                                    let is_self_echo =
                                        envelope.actor == session_id_bg || removed_local;

                                    let gap_detail = {
                                        let mut tracker =
                                            seq_bg.lock().unwrap_or_else(PoisonError::into_inner);
                                        if envelope.seq <= tracker.received_seq {
                                            None
                                        } else if envelope.seq
                                            != tracker.received_seq.saturating_add(1)
                                        {
                                            Some(format!(
                                                "sequence gap: expected op seq {}, received seq {}",
                                                tracker.received_seq.saturating_add(1),
                                                envelope.seq
                                            ))
                                        } else {
                                            if is_self_echo {
                                                tracker.record_self_echo(envelope.seq);
                                            } else {
                                                tracker.record_remote_received(envelope.seq);
                                            }
                                            None
                                        }
                                    };

                                    if let Some(detail) = gap_detail {
                                        let reason = format_resync_required_message(&detail);
                                        *resync_msg_bg
                                            .lock()
                                            .unwrap_or_else(PoisonError::into_inner) =
                                            Some(reason.clone());
                                        resync_required_bg.store(true, Ordering::Release);
                                        stop_bg.store(true, Ordering::Release);
                                        let _ = ws.send_close(1008, codes::COLLAB_RESYNC_REQUIRED);
                                        let _ = events_tx_bg.send(CollabEvent::ResyncRequired {
                                            message: reason.clone(),
                                        });
                                        let _ = events_tx_bg
                                            .send(CollabEvent::Closed { code: 1008, reason });
                                        break;
                                    }

                                    let already_seen = {
                                        let tracker =
                                            seq_bg.lock().unwrap_or_else(PoisonError::into_inner);
                                        !is_self_echo
                                            && !tracker.pending_remote_seqs.contains(&envelope.seq)
                                    };
                                    if !is_self_echo && !already_seen {
                                        let incoming = CollabIncomingOp {
                                            seq: envelope.seq,
                                            actor: envelope.actor.clone(),
                                            client_op_id: envelope.client_op_id.clone(),
                                            operation: envelope.payload.operation.clone(),
                                            assets: envelope.payload.assets.clone(),
                                            envelope,
                                        };
                                        let _ = in_ops_tx.send(incoming);
                                    }
                                }
                                CollabWsFrame::Presence(presence) => {
                                    peers_bg
                                        .lock()
                                        .unwrap_or_else(PoisonError::into_inner)
                                        .insert(presence.session_id.clone(), presence.clone());
                                    let _ =
                                        events_tx_bg.send(CollabEvent::PresenceUpdated(presence));
                                }
                                CollabWsFrame::Leave { session_id } => {
                                    peers_bg
                                        .lock()
                                        .unwrap_or_else(PoisonError::into_inner)
                                        .remove(&session_id);
                                    let _ = events_tx_bg.send(CollabEvent::PeerLeft { session_id });
                                }
                                CollabWsFrame::Error { code, message } => {
                                    if code == codes::E2EE_COLLAB_UNSUPPORTED {
                                        let reason = normalize_e2ee_reason(&message);
                                        *revoked_msg_bg
                                            .lock()
                                            .unwrap_or_else(PoisonError::into_inner) =
                                            Some(reason.clone());
                                        e2ee_revoked_bg.store(true, Ordering::Release);
                                        stop_bg.store(true, Ordering::Release);
                                        let _ = ws.send_close(1008, codes::E2EE_COLLAB_UNSUPPORTED);
                                        let _ = events_tx_bg.send(CollabEvent::ServerError {
                                            code,
                                            message: reason.clone(),
                                        });
                                        let _ = events_tx_bg
                                            .send(CollabEvent::Closed { code: 1008, reason });
                                        break;
                                    }
                                    if code == codes::COLLAB_RESYNC_REQUIRED {
                                        let reason = format_resync_required_message(&message);
                                        *resync_msg_bg
                                            .lock()
                                            .unwrap_or_else(PoisonError::into_inner) =
                                            Some(reason.clone());
                                        resync_required_bg.store(true, Ordering::Release);
                                        stop_bg.store(true, Ordering::Release);
                                        let _ = ws.send_close(1008, codes::COLLAB_RESYNC_REQUIRED);
                                        let _ = events_tx_bg.send(CollabEvent::ResyncRequired {
                                            message: reason.clone(),
                                        });
                                        let _ = events_tx_bg.send(CollabEvent::ServerError {
                                            code,
                                            message: reason.clone(),
                                        });
                                        let _ = events_tx_bg
                                            .send(CollabEvent::Closed { code: 1008, reason });
                                        break;
                                    }
                                    let _ = events_tx_bg
                                        .send(CollabEvent::ServerError { code, message });
                                }
                            }
                        }
                        Ok(Some(WsMessage::Close { code, reason })) => {
                            let final_reason = if is_e2ee_policy_close(code, &reason) {
                                let normalized = normalize_e2ee_reason(&reason);
                                *revoked_msg_bg
                                    .lock()
                                    .unwrap_or_else(PoisonError::into_inner) =
                                    Some(normalized.clone());
                                e2ee_revoked_bg.store(true, Ordering::Release);
                                normalized
                            } else if is_resync_required_close(code, &reason) {
                                let normalized = format_resync_required_message(&reason);
                                *resync_msg_bg.lock().unwrap_or_else(PoisonError::into_inner) =
                                    Some(normalized.clone());
                                resync_required_bg.store(true, Ordering::Release);
                                let _ = events_tx_bg.send(CollabEvent::ResyncRequired {
                                    message: normalized.clone(),
                                });
                                normalized
                            } else {
                                reason
                            };
                            stop_bg.store(true, Ordering::Release);
                            let _ = events_tx_bg.send(CollabEvent::Closed {
                                code,
                                reason: final_reason,
                            });
                            break;
                        }
                        Ok(Some(
                            WsMessage::Ping(_) | WsMessage::Pong(_) | WsMessage::Binary(_),
                        )) => {}
                        Err(_) => {
                            stop_bg.store(true, Ordering::Release);
                            let _ = events_tx_bg.send(CollabEvent::Closed {
                                code: 1006,
                                reason: "connection lost".into(),
                            });
                            break;
                        }
                    }
                }
                ws.close();
            })
            .map_err(|e| CollabError::Offline(format!("could not spawn collab worker: {e}")))?;

        Ok(Self {
            room_id: reply.room_id,
            session_id: reply.session_id,
            role: reply.role,
            base_revision: reply.base_revision,
            id_lease: reply.id_lease,
            next_op_seq: AtomicU64::new(1),
            seq_tracker,
            peers,
            seen_local_ops,
            out_tx,
            in_ops_rx: Mutex::new(in_ops_rx),
            in_events_tx,
            in_events_rx: Mutex::new(in_events_rx),
            stop,
            e2ee_revoked,
            revoked_message,
            resync_required,
            resync_message,
            worker: Some(worker),
        })
    }

    /// Construct a channel-backed handle with no network socket for Desktop
    /// engine/resync regression tests.
    #[cfg(any(test, feature = "test-fixtures"))]
    pub fn for_test(
        room_id: impl Into<String>,
        session_id: impl Into<String>,
        role: CollabRole,
        base_revision: ContentHash,
        initial_seq: u64,
    ) -> (
        Self,
        Sender<CollabIncomingOp>,
        Sender<CollabEvent>,
        Receiver<CollabWsFrame<CollabOpPayload>>,
    ) {
        let (out_tx, out_rx) = mpsc::channel();
        let (in_ops_tx, in_ops_rx) = mpsc::channel();
        let (in_events_tx, in_events_rx) = mpsc::channel();
        let handle = Self {
            room_id: room_id.into(),
            session_id: session_id.into(),
            role,
            base_revision,
            id_lease: None,
            next_op_seq: AtomicU64::new(1),
            seq_tracker: Arc::new(Mutex::new(SeqTracker::new(initial_seq))),
            peers: Arc::new(Mutex::new(BTreeMap::new())),
            seen_local_ops: Arc::new(Mutex::new(BTreeSet::new())),
            out_tx,
            in_ops_rx: Mutex::new(in_ops_rx),
            in_events_tx: in_events_tx.clone(),
            in_events_rx: Mutex::new(in_events_rx),
            stop: Arc::new(AtomicBool::new(false)),
            e2ee_revoked: Arc::new(AtomicBool::new(false)),
            revoked_message: Arc::new(Mutex::new(None)),
            resync_required: Arc::new(AtomicBool::new(false)),
            resync_message: Arc::new(Mutex::new(None)),
            worker: None,
        };
        (handle, in_ops_tx, in_events_tx, out_rx)
    }

    pub fn room_id(&self) -> &str {
        &self.room_id
    }

    pub fn session_id(&self) -> &str {
        &self.session_id
    }

    pub fn role(&self) -> CollabRole {
        self.role
    }

    pub fn base_revision(&self) -> ContentHash {
        self.base_revision
    }

    pub fn id_lease(&self) -> Option<IdLease> {
        self.id_lease
    }

    /// Last verified applied (or self-acknowledged) server sequence number.
    pub fn last_server_seq(&self) -> u64 {
        self.applied_server_seq()
    }

    /// Highest contiguous server sequence number verified applied to the host
    /// [`Engine`]. Never advances for remote operations until the caller
    /// confirms success via [`Self::mark_op_applied`].
    pub fn applied_server_seq(&self) -> u64 {
        self.seq_tracker
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .applied_seq
    }

    /// Highest contiguous server sequence number received over the WebSocket
    /// wire (may be ahead of [`Self::applied_server_seq`] while remote ops
    /// await application on the host [`Engine`]).
    pub fn received_server_seq(&self) -> u64 {
        self.seq_tracker
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .received_seq
    }

    /// Confirm that the host [`Engine`] successfully applied remote op `seq`,
    /// advancing [`Self::applied_server_seq`] only on strict monotonic
    /// continuity (`seq == applied_server_seq + 1`).
    pub fn mark_op_applied(&self, seq: u64) -> Result<(), CollabError> {
        if self.resync_required.load(Ordering::Acquire) {
            let message = self
                .resync_required_message()
                .unwrap_or_else(|| COLLAB_RESYNC_REQUIRED_MESSAGE.to_owned());
            return Err(CollabError::ResyncRequired { message });
        }
        let gap_detail = {
            let mut tracker = self
                .seq_tracker
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            if seq == 0 {
                Some("cannot mark unsequenced op (seq 0) as applied".to_owned())
            } else if seq <= tracker.applied_seq {
                None
            } else {
                let expected = tracker.applied_seq.saturating_add(1);
                if seq != expected {
                    Some(format!(
                        "sequence gap: expected op seq {expected} before applying seq {seq}"
                    ))
                } else {
                    tracker.pending_remote_seqs.remove(&seq);
                    tracker.applied_seq = seq;
                    tracker.received_seq = tracker.received_seq.max(seq);
                    tracker.advance_self_acks();
                    None
                }
            }
        };
        if let Some(detail) = gap_detail {
            let message = self.halt_for_resync(&detail);
            return Err(CollabError::ResyncRequired { message });
        }
        Ok(())
    }

    /// Report that applying remote op `seq` failed on the host [`Engine`].
    /// Keeps [`Self::applied_server_seq`] unchanged, halts outbound ops and
    /// the WebSocket worker immediately, emits [`CollabEvent::ResyncRequired`],
    /// and returns the canonical user-facing resync banner message.
    pub fn report_apply_failed(&self, seq: u64, err: impl Into<String>) -> String {
        let detail = err.into();
        self.halt_for_resync(&format!("failed to apply remote op seq {seq}: {detail}"))
    }

    fn halt_for_resync(&self, detail: &str) -> String {
        let reason = format_resync_required_message(detail);
        *self
            .resync_message
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = Some(reason.clone());
        self.resync_required.store(true, Ordering::Release);
        self.stop.store(true, Ordering::Release);
        let _ = self.in_events_tx.send(CollabEvent::ResyncRequired {
            message: reason.clone(),
        });
        reason
    }

    /// Whether the room WebSocket session has stopped or been closed.
    pub fn is_disconnected(&self) -> bool {
        self.stop.load(Ordering::Acquire)
    }

    /// Whether the room was revoked mid-session because E2EE became enabled.
    pub fn is_e2ee_revoked(&self) -> bool {
        self.e2ee_revoked.load(Ordering::Acquire)
    }

    /// Whether the room was paused fail-closed and requires a snapshot resync.
    pub fn is_resync_required(&self) -> bool {
        self.resync_required.load(Ordering::Acquire)
    }

    /// User-facing explanation when [`Self::is_resync_required`] is true.
    pub fn resync_required_message(&self) -> Option<String> {
        self.resync_message
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    fn ensure_outbound_allowed(&self) -> Result<(), CollabError> {
        if self.e2ee_revoked.load(Ordering::Acquire) {
            let message = self
                .revoked_message
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .clone()
                .unwrap_or_else(|| E2EE_COLLAB_UNSUPPORTED_MESSAGE.to_owned());
            return Err(CollabError::E2eeUnsupported { message });
        }
        if self.resync_required.load(Ordering::Acquire) {
            let message = self
                .resync_required_message()
                .unwrap_or_else(|| COLLAB_RESYNC_REQUIRED_MESSAGE.to_owned());
            return Err(CollabError::ResyncRequired { message });
        }
        if self.stop.load(Ordering::Acquire) {
            return Err(CollabError::Offline(
                "collab WebSocket worker stopped".into(),
            ));
        }
        Ok(())
    }

    pub fn peers(&self) -> BTreeMap<String, CollabPresence> {
        self.peers
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    /// Forward a locally committed [`Operation`] from the visible [`Engine`]
    /// to the cooperative editing room as a [`CollabWsFrame::Op`].
    pub fn send_op(
        &self,
        operation: Operation,
        assets: Vec<ContentHash>,
        now_unix: u64,
    ) -> Result<String, CollabError> {
        self.ensure_outbound_allowed()?;
        if !self.role.can_edit() {
            return Err(CollabError::ReadOnly {
                message: "Viewers cannot submit editing operations.".into(),
            });
        }
        let n = self.next_op_seq.fetch_add(1, Ordering::Relaxed);
        let client_op_id = format!("{}-{n}", self.session_id);
        self.seen_local_ops
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(client_op_id.clone());
        let envelope = CollabOpEnvelope {
            room_id: self.room_id.clone(),
            seq: 0,
            client_op_id: client_op_id.clone(),
            actor: self.session_id.clone(),
            base_revision: self.base_revision,
            sent_at: now_unix,
            payload: CollabOpPayload {
                operation,
                id_lease: self.id_lease,
                assets,
                published_drafts: None,
            },
            e2ee_epoch: None,
            ciphertext_b64: None,
        };
        self.out_tx
            .send(CollabWsFrame::Op(envelope))
            .map_err(|_| CollabError::Offline("collab WebSocket worker stopped".into()))?;
        Ok(client_op_id)
    }

    /// Broadcast this client's live presence (cursor, selection, workspace).
    pub fn send_presence(&self, mut presence: CollabPresence) -> Result<(), CollabError> {
        self.ensure_outbound_allowed()?;
        presence.session_id = self.session_id.clone();
        presence.role = self.role;
        self.out_tx
            .send(CollabWsFrame::Presence(presence))
            .map_err(|_| CollabError::Offline("collab WebSocket worker stopped".into()))
    }

    /// Non-blocking drain of all incoming remote peer operations ready to apply
    /// to the host's visible [`Engine`].
    pub fn poll_incoming_ops(&self) -> Vec<CollabIncomingOp> {
        let rx = self
            .in_ops_rx
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let mut ops = Vec::new();
        while let Ok(op) = rx.try_recv() {
            ops.push(op);
        }
        ops
    }

    /// Non-blocking drain of presence updates, peer leaves, server errors, and
    /// close notices.
    pub fn poll_events(&self) -> Vec<CollabEvent> {
        let rx = self
            .in_events_rx
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let mut events = Vec::new();
        while let Ok(ev) = rx.try_recv() {
            events.push(ev);
        }
        events
    }

    /// Cleanly shut down the background WebSocket thread and close the room connection.
    pub fn disconnect(mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

impl Drop for CollabSessionHandle {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

fn map_ws_error(err: WsError) -> CollabError {
    match err {
        WsError::UpgradeRejected { status, body } => map_api_error(status, body.as_bytes()),
        other => CollabError::WebSocket(other),
    }
}

fn map_core_error(err: sparksmith_core::Error) -> CollabError {
    if err.rule() == Some(codes::COLLAB_READ_ONLY) {
        CollabError::ReadOnly {
            message: err.to_string(),
        }
    } else {
        CollabError::Core(err)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::collab_ws::{WsRole, compute_accept_key};
    use sparksmith_core::collab::canonical_project_sha256;
    use sparksmith_core::commands::InstanceCommand;
    use sparksmith_core::ids::{ComponentRef, Revision, UnitId};
    use sparksmith_core::instances::NewInstance;
    use sparksmith_core::layout::LayoutCommand;
    use sparksmith_core::layout::arrange::PartMove;
    use sparksmith_core::model::{LabelKind, Layer};
    use sparksmith_core::schematic::SchematicCommand;
    use sparksmith_core::units::PointNm;
    use sparksmith_hub_contract::account::Token;
    use sparksmith_hub_contract::publish::{EntryName, PublisherSlug};
    use std::collections::{BTreeSet, HashMap};
    use std::io::{Read, Write};
    use std::net::{TcpListener, TcpStream};
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::mpsc::{self, Sender};
    use std::sync::{Arc, Mutex, PoisonError};
    use std::thread::JoinHandle;

    /// In-process HTTP + RFC 6455 WebSocket mock relay server exercising the
    /// exact `parts-contract 1.7` routes (`CollabJoin`, `CollabWs`,
    /// `CollabAssetPut`, `CollabAssetGet`).
    struct MockRelay {
        base_url: String,
        state: Arc<Mutex<RelayState>>,
        stop: Arc<AtomicBool>,
        accept_handle: Option<JoinHandle<()>>,
    }

    struct RelayState {
        room_id: String,
        project: ProjectRef,
        base_revision: ContentHash,
        plan_denied: bool,
        e2ee_enabled: bool,
        policy_fail_status: Option<u16>,
        join_e2ee_refusal_status: Option<u16>,
        join_resync_refusal: bool,
        join_requests_received: usize,
        ws_upgrades_received: usize,
        ops_received: usize,
        lease_stride: u64,
        next_lease_start: u64,
        next_session_num: u64,
        next_seq: u64,
        journal_min_seq: u64,
        replay_from_seq_override: Option<u64>,
        /// Token -> role mapping so tests can connect Owners, Editors, and Viewers.
        token_roles: HashMap<String, CollabRole>,
        sessions: HashMap<String, CollabRole>,
        /// session_id -> expected short-lived ws_token (distinct from account bearer token!).
        session_ws_tokens: HashMap<String, String>,
        seen_client_ops: BTreeSet<String>,
        op_log: Vec<CollabOpEnvelope<CollabOpPayload>>,
        assets: HashMap<ContentHash, Vec<u8>>,
        subscribers: HashMap<String, Sender<CollabWsFrame<CollabOpPayload>>>,
    }

    impl MockRelay {
        fn start(
            project: ProjectRef,
            base_revision: ContentHash,
            token_roles: HashMap<String, CollabRole>,
            plan_denied: bool,
            lease_stride: u64,
        ) -> Result<Self, Box<dyn std::error::Error>> {
            let listener = TcpListener::bind("127.0.0.1:0")?;
            listener.set_nonblocking(true)?;
            let addr = listener.local_addr()?;
            let stop = Arc::new(AtomicBool::new(false));
            let state = Arc::new(Mutex::new(RelayState {
                room_id: "room-live-1".into(),
                project,
                base_revision,
                plan_denied,
                e2ee_enabled: false,
                policy_fail_status: None,
                join_e2ee_refusal_status: None,
                join_resync_refusal: false,
                join_requests_received: 0,
                ws_upgrades_received: 0,
                ops_received: 0,
                lease_stride,
                next_lease_start: 10_000,
                next_session_num: 1,
                next_seq: 0,
                journal_min_seq: 0,
                replay_from_seq_override: None,
                token_roles,
                sessions: HashMap::new(),
                session_ws_tokens: HashMap::new(),
                seen_client_ops: BTreeSet::new(),
                op_log: Vec::new(),
                assets: HashMap::new(),
                subscribers: HashMap::new(),
            }));

            let state_bg = Arc::clone(&state);
            let stop_bg = Arc::clone(&stop);
            let accept_handle = std::thread::spawn(move || {
                while !stop_bg.load(Ordering::Relaxed) {
                    match listener.accept() {
                        Ok((stream, _)) => {
                            let state_conn = Arc::clone(&state_bg);
                            let stop_conn = Arc::clone(&stop_bg);
                            let _ = std::thread::spawn(move || {
                                handle_connection(stream, state_conn, stop_conn);
                            });
                        }
                        Err(ref e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                            std::thread::sleep(Duration::from_millis(5));
                        }
                        Err(_) => break,
                    }
                }
            });

            Ok(Self {
                base_url: format!("http://{addr}"),
                state,
                stop,
                accept_handle: Some(accept_handle),
            })
        }

        fn set_e2ee_enabled(&self, enabled: bool) {
            let mut guard = self.state.lock().unwrap_or_else(PoisonError::into_inner);
            guard.e2ee_enabled = enabled;
        }

        fn set_policy_fail_status(&self, status: Option<u16>) {
            let mut guard = self.state.lock().unwrap_or_else(PoisonError::into_inner);
            guard.policy_fail_status = status;
        }

        fn set_join_e2ee_refusal_status(&self, status: Option<u16>) {
            let mut guard = self.state.lock().unwrap_or_else(PoisonError::into_inner);
            guard.join_e2ee_refusal_status = status;
        }

        fn set_join_resync_refusal(&self, enabled: bool) {
            let mut guard = self.state.lock().unwrap_or_else(PoisonError::into_inner);
            guard.join_resync_refusal = enabled;
        }

        fn truncate_journal_before(&self, min_seq: u64) {
            let mut guard = self.state.lock().unwrap_or_else(PoisonError::into_inner);
            guard.op_log.retain(|env| env.seq >= min_seq);
            guard.journal_min_seq = min_seq;
        }

        fn join_requests_received(&self) -> usize {
            self.state
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .join_requests_received
        }

        fn ws_upgrades_received(&self) -> usize {
            self.state
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .ws_upgrades_received
        }

        fn ops_received(&self) -> usize {
            self.state
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .ops_received
        }

        fn broadcast_e2ee_revocation(&self, message: &str) {
            let recipients: Vec<Sender<CollabWsFrame<CollabOpPayload>>> = {
                let mut guard = self.state.lock().unwrap_or_else(PoisonError::into_inner);
                guard.e2ee_enabled = true;
                guard.subscribers.values().cloned().collect()
            };
            for sub in recipients {
                let _ = sub.send(CollabWsFrame::Error {
                    code: codes::E2EE_COLLAB_UNSUPPORTED.into(),
                    message: message.into(),
                });
            }
        }

        fn broadcast_resync_required(&self, message: &str) {
            let recipients: Vec<Sender<CollabWsFrame<CollabOpPayload>>> = {
                let guard = self.state.lock().unwrap_or_else(PoisonError::into_inner);
                guard.subscribers.values().cloned().collect()
            };
            for sub in recipients {
                let _ = sub.send(CollabWsFrame::Error {
                    code: codes::COLLAB_RESYNC_REQUIRED.into(),
                    message: message.into(),
                });
            }
        }

        fn inject_raw_frame(&self, frame: CollabWsFrame<CollabOpPayload>) {
            let recipients: Vec<Sender<CollabWsFrame<CollabOpPayload>>> = {
                let guard = self.state.lock().unwrap_or_else(PoisonError::into_inner);
                guard.subscribers.values().cloned().collect()
            };
            for sub in recipients {
                let _ = sub.send(frame.clone());
            }
        }
    }

    impl RelayState {
        fn build_join_reply(
            &self,
            role: CollabRole,
            session_id: String,
            id_lease: Option<IdLease>,
            ws_token: Option<Token>,
        ) -> CollabJoinReply {
            CollabJoinReply {
                room_id: self.room_id.clone(),
                project: self.project.clone(),
                board: Some(BoardSlug::main()),
                role,
                base_revision: self.base_revision,
                seq: self.next_seq,
                replay_from_seq: self.replay_from_seq_override.unwrap_or(0),
                journal_min_seq: self.journal_min_seq,
                id_lease,
                session_id,
                ws_token,
                participants: Vec::new(),
                max_editors: 8,
            }
        }
    }

    impl Drop for MockRelay {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::Relaxed);
            if let Some(handle) = self.accept_handle.take() {
                let _ = handle.join();
            }
        }
    }

    fn handle_connection(
        mut stream: TcpStream,
        state: Arc<Mutex<RelayState>>,
        stop: Arc<AtomicBool>,
    ) {
        let _ = stream.set_nonblocking(false);
        let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
        let _ = stream.set_write_timeout(Some(Duration::from_secs(5)));

        let mut raw = Vec::new();
        let mut chunk = [0u8; 2048];
        let header_end = loop {
            if let Some(pos) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
                break pos;
            }
            match stream.read(&mut chunk) {
                Ok(0) | Err(_) => return,
                Ok(n) => raw.extend_from_slice(&chunk[..n]),
            }
            if raw.len() > 64 * 1024 {
                return;
            }
        };

        let mut leftover = raw.split_off(header_end + 4);
        let header_text = String::from_utf8_lossy(&raw).into_owned();
        let mut lines = header_text.split("\r\n");
        let Some(req_line) = lines.next() else {
            return;
        };
        let mut req_parts = req_line.split_whitespace();
        let Some(method) = req_parts.next() else {
            return;
        };
        let Some(target) = req_parts.next() else {
            return;
        };

        let mut headers: HashMap<String, String> = HashMap::new();
        for line in lines {
            if let Some((k, v)) = line.split_once(':') {
                headers.insert(k.trim().to_ascii_lowercase(), v.trim().to_owned());
            }
        }

        let bearer = headers
            .get("authorization")
            .and_then(|v| v.strip_prefix("Bearer "))
            .unwrap_or("")
            .to_owned();

        let (path, query) = target.split_once('?').unwrap_or((target, ""));

        // WebSocket upgrade path (`/collab/ws`).
        if method == "GET" && path.ends_with("/collab/ws") {
            let Some(ws_key) = headers.get("sec-websocket-key") else {
                write_http_json(
                    &mut stream,
                    400,
                    &ErrorBody::new(codes::REQUEST_INVALID, "missing Sec-WebSocket-Key").bytes(),
                );
                return;
            };
            let mut session_id = String::new();
            let mut after_seq: u64 = 0;
            for pair in query.split('&') {
                if let Some((k, v)) = pair.split_once('=') {
                    if k == "session_id" {
                        session_id = v.to_owned();
                    } else if k == "after_seq" {
                        after_seq = v.parse().unwrap_or(0);
                    }
                }
            }
            // C1 verification: room ticket MUST arrive in `x-sparksmith-ws-token`,
            // NOT in `Authorization: Bearer`!
            let ws_ticket = headers
                .get(COLLAB_WS_TOKEN_HEADER)
                .map(String::as_str)
                .unwrap_or("");
            let (role, expected_ticket, bearer_valid, can_replay, journal_min_seq, head_seq) = {
                let mut guard = state.lock().unwrap_or_else(PoisonError::into_inner);
                guard.ws_upgrades_received += 1;
                let probe = guard.build_join_reply(CollabRole::Viewer, String::new(), None, None);
                (
                    guard.sessions.get(&session_id).copied(),
                    guard.session_ws_tokens.get(&session_id).cloned(),
                    guard.token_roles.contains_key(&bearer),
                    probe.can_replay_from(after_seq),
                    guard.journal_min_seq,
                    guard.next_seq,
                )
            };
            if !bearer_valid {
                write_http_json(
                    &mut stream,
                    401,
                    &ErrorBody::new(
                        codes::AUTH_REQUIRED,
                        "Authorization header must carry the account token, not the ws_token",
                    )
                    .bytes(),
                );
                return;
            }
            if expected_ticket.as_deref() != Some(ws_ticket) {
                write_http_json(
                    &mut stream,
                    401,
                    &ErrorBody::new(
                        codes::AUTH_REQUIRED,
                        "missing or invalid x-sparksmith-ws-token header",
                    )
                    .bytes(),
                );
                return;
            }
            let Some(role) = role else {
                write_http_json(
                    &mut stream,
                    404,
                    &ErrorBody::new(codes::COLLAB_NOT_FOUND, "unknown session").bytes(),
                );
                return;
            };
            if !can_replay {
                write_http_json(
                    &mut stream,
                    409,
                    &ErrorBody::new(
                        codes::COLLAB_RESYNC_REQUIRED,
                        &format!(
                            "journal truncated at seq {journal_min_seq} (head seq {head_seq}); cannot replay after seq {after_seq}"
                        ),
                    )
                    .bytes(),
                );
                return;
            }

            let accept = compute_accept_key(ws_key);
            let resp = format!(
                "HTTP/1.1 101 Switching Protocols\r\n\
                 Upgrade: websocket\r\n\
                 Connection: Upgrade\r\n\
                 Sec-WebSocket-Accept: {accept}\r\n\r\n"
            );
            if stream.write_all(resp.as_bytes()).is_err() || stream.flush().is_err() {
                return;
            }
            serve_ws(stream, leftover, session_id, role, after_seq, state, stop);
            return;
        }

        // Read HTTP request body if Content-Length is present.
        let content_len: usize = headers
            .get("content-length")
            .and_then(|v| v.parse().ok())
            .unwrap_or(0);
        while leftover.len() < content_len {
            match stream.read(&mut chunk) {
                Ok(0) | Err(_) => return,
                Ok(n) => leftover.extend_from_slice(&chunk[..n]),
            }
        }
        leftover.truncate(content_len);

        // GET /v1/projects/{pub}/{proj}/e2ee/policy
        if method == "GET" && path.ends_with("/e2ee/policy") {
            let guard = state.lock().unwrap_or_else(PoisonError::into_inner);
            if let Some(fail_status) = guard.policy_fail_status {
                write_http_json(
                    &mut stream,
                    fail_status,
                    &ErrorBody::new("internal", "policy lookup failed").bytes(),
                );
                return;
            }
            if !guard.token_roles.contains_key(&bearer) {
                write_http_json(
                    &mut stream,
                    401,
                    &ErrorBody::new(codes::AUTH_REQUIRED, "unknown bearer token").bytes(),
                );
                return;
            }
            let policy = ProjectE2eePolicy {
                enabled: guard.e2ee_enabled,
                allow_browser_preview: false,
                key_epoch: if guard.e2ee_enabled { 1 } else { 0 },
                org_escrow_pubkey_b64: None,
                expected_epoch: None,
            };
            if let Ok(bytes) = serde_json::to_vec(&policy) {
                write_http_json(&mut stream, 200, &bytes);
            }
            return;
        }

        // POST /v1/projects/{pub}/{proj}/boards/{board}/collab/join
        if method == "POST" && path.ends_with("/collab/join") {
            let mut guard = state.lock().unwrap_or_else(PoisonError::into_inner);
            guard.join_requests_received += 1;
            if let Some(status) = guard.join_e2ee_refusal_status {
                let body = ErrorBody::new(
                    codes::E2EE_COLLAB_UNSUPPORTED,
                    E2EE_COLLAB_UNSUPPORTED_MESSAGE,
                );
                write_http_json(&mut stream, status, &body.bytes());
                return;
            }
            if guard.e2ee_enabled {
                let body = ErrorBody::new(
                    codes::E2EE_COLLAB_UNSUPPORTED,
                    E2EE_COLLAB_UNSUPPORTED_MESSAGE,
                );
                write_http_json(&mut stream, 403, &body.bytes());
                return;
            }
            if guard.plan_denied {
                let body = ErrorBody::new(
                    codes::COLLAB_PLAN,
                    "Cooperative editing requires a Team plan. Local editing works offline.",
                );
                write_http_json(&mut stream, 403, &body.bytes());
                return;
            }
            if guard.join_resync_refusal {
                let body = ErrorBody::new(
                    codes::COLLAB_RESYNC_REQUIRED,
                    "room journal no longer retains operations from the requested snapshot",
                );
                write_http_json(&mut stream, 409, &body.bytes());
                return;
            }
            if let Ok(req) = serde_json::from_slice::<CollabJoinRequest>(&leftover)
                && let Some(client_base) = req.base_revision
                && client_base != guard.base_revision
            {
                let body = ErrorBody::new(
                    codes::COLLAB_BASE_MISMATCH,
                    "client base revision does not match the active room base revision",
                );
                write_http_json(&mut stream, 409, &body.bytes());
                return;
            }
            let Some(&role) = guard.token_roles.get(&bearer) else {
                write_http_json(
                    &mut stream,
                    401,
                    &ErrorBody::new(codes::AUTH_REQUIRED, "unknown bearer token").bytes(),
                );
                return;
            };
            let sid = format!("sess-{}", guard.next_session_num);
            guard.next_session_num += 1;
            let lease = if role.can_edit() {
                let start = guard.next_lease_start;
                let end = start + guard.lease_stride;
                guard.next_lease_start = end;
                Some(IdLease { start, end })
            } else {
                None
            };
            let ws_ticket = format!("ws-ticket-{sid}");
            guard.sessions.insert(sid.clone(), role);
            guard
                .session_ws_tokens
                .insert(sid.clone(), ws_ticket.clone());
            let reply = guard.build_join_reply(role, sid, lease, Some(Token(ws_ticket)));
            if let Ok(bytes) = serde_json::to_vec(&reply) {
                write_http_json(&mut stream, 200, &bytes);
            }
            return;
        }

        // PUT /v1/projects/{pub}/{proj}/collab/assets/{sha256}
        if method == "PUT"
            && let Some((_, hash_hex)) = path.split_once("/collab/assets/")
        {
            let mut guard = state.lock().unwrap_or_else(PoisonError::into_inner);
            let Some(&role) = guard.token_roles.get(&bearer) else {
                write_http_json(
                    &mut stream,
                    401,
                    &ErrorBody::new(codes::AUTH_REQUIRED, "unknown bearer token").bytes(),
                );
                return;
            };
            if !role.can_edit() {
                write_http_json(
                    &mut stream,
                    403,
                    &ErrorBody::new(codes::COLLAB_READ_ONLY, "viewers cannot upload assets")
                        .bytes(),
                );
                return;
            }
            let actual = bytes_hash(&leftover);
            if actual.to_string() != hash_hex {
                write_http_json(
                    &mut stream,
                    400,
                    &ErrorBody::new(codes::REQUEST_INVALID, "asset SHA-256 mismatch").bytes(),
                );
                return;
            }
            let len = leftover.len() as u64;
            guard.assets.insert(actual, leftover);
            let receipt = CollabAssetReceipt {
                sha256: actual,
                bytes: len,
            };
            if let Ok(bytes) = serde_json::to_vec(&receipt) {
                write_http_json(&mut stream, 200, &bytes);
            }
            return;
        }

        // GET /v1/projects/{pub}/{proj}/collab/assets/{sha256}
        if method == "GET"
            && let Some((_, hash_hex)) = path.split_once("/collab/assets/")
        {
            let guard = state.lock().unwrap_or_else(PoisonError::into_inner);
            let found = guard
                .assets
                .iter()
                .find(|(k, _)| k.to_string() == hash_hex)
                .map(|(_, v)| v.clone());
            match found {
                Some(bytes) => {
                    let head = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/octet-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        bytes.len()
                    );
                    let _ = stream.write_all(head.as_bytes());
                    let _ = stream.write_all(&bytes);
                    let _ = stream.flush();
                }
                None => {
                    write_http_json(
                        &mut stream,
                        404,
                        &ErrorBody::new(codes::COLLAB_NOT_FOUND, "asset not found").bytes(),
                    );
                }
            }
            return;
        }

        write_http_json(
            &mut stream,
            404,
            &ErrorBody::new(codes::NOT_FOUND, "unknown route").bytes(),
        );
    }

    fn serve_ws(
        stream: TcpStream,
        leftover: Vec<u8>,
        session_id: String,
        role: CollabRole,
        after_seq: u64,
        state: Arc<Mutex<RelayState>>,
        stop: Arc<AtomicBool>,
    ) {
        let mut conn = WsConnection::from_accepted_stream(stream, WsRole::Server, leftover);
        let _ = conn.set_read_timeout(Some(Duration::from_millis(15)));
        let (tx, rx) = mpsc::channel::<CollabWsFrame<CollabOpPayload>>();
        let missed: Vec<CollabOpEnvelope<CollabOpPayload>> = {
            let mut guard = state.lock().unwrap_or_else(PoisonError::into_inner);
            guard.subscribers.insert(session_id.clone(), tx);
            guard
                .op_log
                .iter()
                .filter(|e| e.seq > after_seq)
                .cloned()
                .collect()
        };
        for env in missed {
            if let Ok(json) = serde_json::to_string(&CollabWsFrame::Op(env)) {
                let _ = conn.send_text(&json);
            }
        }

        while !stop.load(Ordering::Relaxed) && !conn.is_closed() {
            while let Ok(out) = rx.try_recv() {
                if let Ok(json) = serde_json::to_string(&out)
                    && conn.send_text(&json).is_err()
                {
                    break;
                }
            }

            match conn.try_read_message() {
                Ok(None) => {}
                Ok(Some(WsMessage::Text(text))) => {
                    let Ok(msg) = serde_json::from_str::<CollabWsFrame<CollabOpPayload>>(&text)
                    else {
                        continue;
                    };
                    match msg {
                        CollabWsFrame::Op(mut envelope) => {
                            if !role.can_edit() {
                                let err: CollabWsFrame<CollabOpPayload> = CollabWsFrame::Error {
                                    code: codes::COLLAB_READ_ONLY.into(),
                                    message: "Viewers cannot submit editing operations.".into(),
                                };
                                if let Ok(json) = serde_json::to_string(&err) {
                                    let _ = conn.send_text(&json);
                                }
                                continue;
                            }
                            let recipients: Vec<Sender<CollabWsFrame<CollabOpPayload>>> = {
                                let mut guard =
                                    state.lock().unwrap_or_else(PoisonError::into_inner);
                                guard.ops_received += 1;
                                if !guard.seen_client_ops.insert(envelope.client_op_id.clone()) {
                                    Vec::new()
                                } else {
                                    guard.next_seq += 1;
                                    if guard.journal_min_seq == 0 {
                                        guard.journal_min_seq = 1;
                                    }
                                    envelope.seq = guard.next_seq;
                                    guard.op_log.push(envelope.clone());
                                    guard.subscribers.values().cloned().collect()
                                }
                            };
                            for sub in recipients {
                                let _ = sub.send(CollabWsFrame::Op(envelope.clone()));
                            }
                        }
                        CollabWsFrame::Presence(presence) => {
                            let recipients: Vec<Sender<CollabWsFrame<CollabOpPayload>>> = {
                                let guard = state.lock().unwrap_or_else(PoisonError::into_inner);
                                guard.subscribers.values().cloned().collect()
                            };
                            for sub in recipients {
                                let _ = sub.send(CollabWsFrame::Presence(presence.clone()));
                            }
                        }
                        CollabWsFrame::Leave { .. } | CollabWsFrame::Error { .. } => {}
                    }
                }
                Ok(Some(WsMessage::Close { .. })) | Err(_) => break,
                Ok(Some(_)) => {}
            }
        }

        let remaining: Vec<Sender<CollabWsFrame<CollabOpPayload>>> = {
            let mut guard = state.lock().unwrap_or_else(PoisonError::into_inner);
            guard.subscribers.remove(&session_id);
            guard.subscribers.values().cloned().collect()
        };
        for sub in remaining {
            let _ = sub.send(CollabWsFrame::Leave {
                session_id: session_id.clone(),
            });
        }
    }

    fn write_http_json(stream: &mut TcpStream, status: u16, body: &[u8]) {
        let head = format!(
            "HTTP/1.1 {status} Status\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            body.len()
        );
        let _ = stream.write_all(head.as_bytes());
        let _ = stream.write_all(body);
        let _ = stream.flush();
    }

    fn test_project_ref() -> Result<ProjectRef, Box<dyn std::error::Error>> {
        let publisher = PublisherSlug::parse("acme").ok_or("invalid test publisher slug")?;
        let project = EntryName::parse("controller-board").ok_or("invalid test project slug")?;
        Ok(ProjectRef { publisher, project })
    }

    fn drain_until_seq(
        client: &mut CollabRoomClient,
        target_seq: u64,
    ) -> Result<Vec<CollabEvent>, Box<dyn std::error::Error>> {
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut all = Vec::new();
        while client.session().last_server_seq() < target_seq && Instant::now() < deadline {
            all.extend(client.poll_incoming(Duration::from_millis(40))?);
        }
        assert_eq!(
            client.session().last_server_seq(),
            target_seq,
            "client did not reach expected server_seq {target_seq}"
        );
        Ok(all)
    }

    #[test]
    fn two_editors_and_viewer_converge_with_undo_and_role_enforcement()
    -> Result<(), Box<dyn std::error::Error>> {
        let base = Engine::demo()?;
        let base_hash = canonical_project_sha256(base.project())?;
        let project_ref = test_project_ref()?;
        let comp = base.project().instances[0].component;
        let sym = base.project().instances[0].representation;
        let phys = base.project().instances[0].physical;
        let r1 = base.project().instances[0].id;
        let r2 = base.project().instances[1].id;

        let mut tokens = HashMap::new();
        tokens.insert("tok-a".into(), CollabRole::Owner);
        tokens.insert("tok-b".into(), CollabRole::Editor);
        tokens.insert("tok-v".into(), CollabRole::Viewer);

        let relay = MockRelay::start(project_ref.clone(), base_hash, tokens, false, 1_000)?;

        let secret = |s: &str| Secret::new(s).ok_or("invalid test secret");
        let mut editor_a = CollabRoomClient::connect(
            CollabHttpClient::new(&relay.base_url, secret("tok-a")?)?,
            project_ref.clone(),
            base.fork(),
            CollabJoinRequest {
                base_revision: Some(base_hash),
                client_name: "Alice".into(),
                ..Default::default()
            },
        )?;
        let mut editor_b = CollabRoomClient::connect(
            CollabHttpClient::new(&relay.base_url, secret("tok-b")?)?,
            project_ref.clone(),
            base.fork(),
            CollabJoinRequest {
                base_revision: Some(base_hash),
                client_name: "Bob".into(),
                ..Default::default()
            },
        )?;
        let mut viewer = CollabRoomClient::connect(
            CollabHttpClient::new(&relay.base_url, secret("tok-v")?)?,
            project_ref.clone(),
            base.fork(),
            CollabJoinRequest {
                base_revision: Some(base_hash),
                client_name: "Carol".into(),
                ..Default::default()
            },
        )?;

        assert_eq!(editor_a.role(), CollabRole::Owner);
        assert_eq!(editor_b.role(), CollabRole::Editor);
        assert_eq!(viewer.role(), CollabRole::Viewer);

        // Disjoint ID leases allocated by relay.
        let lease_a = editor_a
            .session()
            .id_lease()
            .ok_or("editor A missing lease")?;
        let lease_b = editor_b
            .session()
            .id_lease()
            .ok_or("editor B missing lease")?;
        assert!(lease_a.end <= lease_b.next || lease_b.end <= lease_a.next);
        assert_eq!(viewer.session().id_lease(), None);

        // 1. Interleaved schematic + layout edits from A and B concurrently.
        let out_a1 = editor_a.submit_local(
            Operation::Instance(InstanceCommand::Place(NewInstance {
                sheet: None,
                component: ComponentRef::new(comp.id, Revision::FIRST),
                designator: Some("R10".into()),
                properties: Vec::new(),
                representation: Some(sym),
                unit: Some(UnitId(1)),
                position: Some(PointNm::from_mm_f64_rounded([30.0, 12.0])?),
                physical: phys,
            })),
            Vec::new(),
            1000,
        )?;
        let Outcome::InstancePlaced { instance: id_a, .. } = out_a1 else {
            return Err("expected InstancePlaced for A".into());
        };

        let out_b1 = editor_b.submit_local(
            Operation::Instance(InstanceCommand::Place(NewInstance {
                sheet: None,
                component: ComponentRef::new(comp.id, Revision::FIRST),
                designator: Some("R20".into()),
                properties: Vec::new(),
                representation: Some(sym),
                unit: Some(UnitId(1)),
                position: Some(PointNm::from_mm_f64_rounded([45.0, -12.0])?),
                physical: phys,
            })),
            Vec::new(),
            1001,
        )?;
        let Outcome::InstancePlaced { instance: id_b, .. } = out_b1 else {
            return Err("expected InstancePlaced for B".into());
        };
        assert_ne!(id_a, id_b);

        // Layout edits on existing and newly leased parts.
        editor_a.submit_local(
            Operation::Layout(LayoutCommand::MoveParts {
                moves: vec![PartMove {
                    instance: r1,
                    position: [20.0, 14.0],
                    rotation_deg: 90.0,
                    layer: Layer::Top,
                }],
                copper: None,
            }),
            Vec::new(),
            1002,
        )?;
        editor_b.submit_local(
            Operation::Layout(LayoutCommand::MoveParts {
                moves: vec![PartMove {
                    instance: r2,
                    position: [36.0, 18.0],
                    rotation_deg: 180.0,
                    layer: Layer::Top,
                }],
                copper: None,
            }),
            Vec::new(),
            1003,
        )?;

        drain_until_seq(&mut editor_a, 4)?;
        drain_until_seq(&mut editor_b, 4)?;
        drain_until_seq(&mut viewer, 4)?;

        assert_eq!(editor_a.session().pending_count(), 0);
        assert_eq!(editor_b.session().pending_count(), 0);

        let json_a = editor_a.session().canonical_project_json()?;
        let json_b = editor_b.session().canonical_project_json()?;
        let json_v = viewer.session().canonical_project_json()?;
        assert_eq!(json_a, json_b);
        assert_eq!(json_b, json_v);
        assert_eq!(
            editor_a.session().canonical_project_sha256()?,
            editor_b.session().canonical_project_sha256()?
        );
        assert_eq!(
            editor_b.session().canonical_project_sha256()?,
            viewer.session().canonical_project_sha256()?
        );

        // 2. Editor A triggers per-user undo: reverts R1 move while keeping Editor B's R2 move!
        let undone = editor_a.undo_local(1004)?;
        assert_eq!(undone, 1);

        drain_until_seq(&mut editor_a, 5)?;
        drain_until_seq(&mut editor_b, 5)?;
        drain_until_seq(&mut viewer, 5)?;

        for client in [&editor_a, &editor_b, &viewer] {
            let p1 = client
                .session()
                .project()
                .placement_of(r1)
                .ok_or("R1 missing")?;
            let p2 = client
                .session()
                .project()
                .placement_of(r2)
                .ok_or("R2 missing")?;
            assert_eq!(p1.position_mm(), [8.0, 8.0]);
            assert_eq!(p1.rotation_deg(), 0.0);
            assert_eq!(p2.position_mm(), [36.0, 18.0]);
            assert_eq!(p2.rotation_deg(), 180.0);
        }
        assert_eq!(
            editor_a.session().canonical_project_sha256()?,
            viewer.session().canonical_project_sha256()?
        );

        // 3. Viewer write rejected locally AND by mock relay (`collab.read_only`).
        let local_err = viewer.submit_local(
            Operation::Schematic(SchematicCommand::RenameProject {
                name: "Hijack".into(),
            }),
            Vec::new(),
            1005,
        );
        assert!(local_err.as_ref().is_err_and(CollabError::is_read_only));

        let raw_envelope = CollabOpEnvelope {
            room_id: viewer.session().room_id().to_owned(),
            seq: 0,
            client_op_id: "viewer-bypass-1".into(),
            actor: viewer.session().session_id().to_owned(),
            base_revision: base_hash,
            sent_at: 1006,
            payload: CollabOpPayload {
                operation: Operation::Schematic(SchematicCommand::RenameProject {
                    name: "Bypass".into(),
                }),
                id_lease: None,
                assets: Vec::new(),
                published_drafts: None,
            },
            e2ee_epoch: None,
            ciphertext_b64: None,
        };
        viewer.send_raw_op_for_test(raw_envelope)?;
        let viewer_events = viewer.poll_incoming(Duration::from_millis(200))?;
        assert!(viewer_events.iter().any(|ev| matches!(
            ev,
            CollabEvent::ServerError { code, .. } if code == codes::COLLAB_READ_ONLY
        )));
        assert_eq!(viewer.session().last_server_seq(), 5);
        assert_ne!(viewer.session().project().name, "Bypass");

        // Viewer CAS upload also rejected locally and on server.
        assert!(
            viewer
                .pre_upload_assets(&[b"forbidden"])
                .is_err_and(|e| e.is_read_only())
        );

        editor_a.disconnect();
        editor_b.disconnect();
        viewer.disconnect();
        Ok(())
    }

    #[test]
    fn reconnect_catch_up_cas_assets_lease_renewal_and_plan_notice()
    -> Result<(), Box<dyn std::error::Error>> {
        let base = Engine::demo()?;
        let base_hash = canonical_project_sha256(base.project())?;
        let project_ref = test_project_ref()?;

        let mut tokens = HashMap::new();
        tokens.insert("tok-a".into(), CollabRole::Owner);
        tokens.insert("tok-b".into(), CollabRole::Editor);

        let secret = |s: &str| Secret::new(s).ok_or("invalid test secret");
        // A. Team-tier entitlement gate returns clean non-blocking PlanRequired error.
        let gated_relay =
            MockRelay::start(project_ref.clone(), base_hash, tokens.clone(), true, 1_000)?;
        let plan_err = CollabRoomClient::connect(
            CollabHttpClient::new(&gated_relay.base_url, secret("tok-a")?)?,
            project_ref.clone(),
            base.fork(),
            CollabJoinRequest::default(),
        );
        assert!(plan_err.is_err_and(|e| e.is_plan_required()));
        drop(gated_relay);

        // B. Live relay with small lease stride to exercise lease renewal + CAS + reconnect catch-up.
        let relay = MockRelay::start(project_ref.clone(), base_hash, tokens, false, 80)?;
        let mut editor_a = CollabRoomClient::connect(
            CollabHttpClient::new(&relay.base_url, secret("tok-a")?)?,
            project_ref.clone(),
            base.fork(),
            CollabJoinRequest::default(),
        )?;
        let mut editor_b = CollabRoomClient::connect(
            CollabHttpClient::new(&relay.base_url, secret("tok-b")?)?,
            project_ref.clone(),
            base.fork(),
            CollabJoinRequest::default(),
        )?;

        // Out-of-band CAS binary asset upload & verified download round-trip.
        let blob = b"STEP-3D-MODEL-BINARY-PAYLOAD-0123456789";
        let hashes = editor_a.pre_upload_assets(&[blob.as_slice()])?;
        assert_eq!(hashes.len(), 1);
        let downloaded = editor_b.download_asset(hashes[0])?;
        assert_eq!(downloaded, blob);

        // Editor A submits an op referencing the CAS hash.
        editor_a.submit_local(
            Operation::Schematic(SchematicCommand::PlaceLabel {
                sheet: None,
                name: "SDA".into(),
                kind: LabelKind::Local,
                position: PointNm::from_mm_f64_rounded([4.0, 14.0])?,
                rotation: Default::default(),
                attach: None,
            }),
            hashes,
            2000,
        )?;
        drain_until_seq(&mut editor_a, 1)?;
        drain_until_seq(&mut editor_b, 1)?;

        // Reconnect catch-up: Editor A commits 2 ops while Editor B does not poll,
        // then Editor B reconnects with `?after_seq=1` and catches up cleanly.
        editor_a.submit_local(
            Operation::Schematic(SchematicCommand::PlaceLabel {
                sheet: None,
                name: "SCL".into(),
                kind: LabelKind::Local,
                position: PointNm::from_mm_f64_rounded([8.0, 14.0])?,
                rotation: Default::default(),
                attach: None,
            }),
            Vec::new(),
            2001,
        )?;
        editor_a.submit_local(
            Operation::Schematic(SchematicCommand::RenameProject {
                name: "Converged Rev B".into(),
            }),
            Vec::new(),
            2002,
        )?;
        drain_until_seq(&mut editor_a, 3)?;

        editor_b.reconnect()?;
        drain_until_seq(&mut editor_b, 3)?;

        assert_eq!(editor_b.session().project().name, "Converged Rev B");
        assert_eq!(
            editor_a.session().canonical_project_sha256()?,
            editor_b.session().canonical_project_sha256()?
        );

        editor_a.disconnect();
        editor_b.disconnect();
        Ok(())
    }

    #[test]
    fn collab_ws_frames_round_trip_against_contract_golden_vector()
    -> Result<(), Box<dyn std::error::Error>> {
        let golden_json = include_str!("../../hub-contract/vectors/collab-ws-frames.json");
        let frames: Vec<CollabWsFrame<serde_json::Value>> = serde_json::from_str(golden_json)?;
        assert_eq!(frames.len(), 4);
        assert!(matches!(frames[0], CollabWsFrame::Op(_)));
        assert!(matches!(frames[1], CollabWsFrame::Presence(_)));
        assert!(matches!(
            &frames[2],
            CollabWsFrame::Leave { session_id } if session_id == "sess-1"
        ));
        assert!(matches!(
            &frames[3],
            CollabWsFrame::Error { code, .. } if code == codes::COLLAB_READ_ONLY
        ));
        assert_eq!(serde_json::to_string(&frames)?, golden_json);
        Ok(())
    }

    #[test]
    fn collab_session_handle_forwards_local_ops_applies_remote_ops_and_handles_leave()
    -> Result<(), Box<dyn std::error::Error>> {
        let mut engine_a = Engine::demo()?;
        let mut engine_b = engine_a.fork();
        let base_hash = canonical_project_sha256(engine_a.project())?;
        let project_ref = test_project_ref()?;

        let mut tokens = HashMap::new();
        tokens.insert("tok-a".into(), CollabRole::Owner);
        tokens.insert("tok-b".into(), CollabRole::Editor);
        let relay = MockRelay::start(project_ref.clone(), base_hash, tokens, false, 1_000)?;
        let secret = |s: &str| Secret::new(s).ok_or("invalid test secret");

        let handle_a = CollabSessionHandle::connect(
            CollabHttpClient::new(&relay.base_url, secret("tok-a")?)?,
            project_ref.clone(),
            BoardSlug::main(),
            CollabJoinRequest {
                base_revision: Some(base_hash),
                client_name: "Alice".into(),
                ..Default::default()
            },
        )?;
        let handle_b = CollabSessionHandle::connect(
            CollabHttpClient::new(&relay.base_url, secret("tok-b")?)?,
            project_ref.clone(),
            BoardSlug::main(),
            CollabJoinRequest {
                base_revision: Some(base_hash),
                client_name: "Bob".into(),
                ..Default::default()
            },
        )?;

        // Alice edits her visible Engine and forwards the op through `CollabSessionHandle::send_op`.
        let op = Operation::Schematic(SchematicCommand::RenameProject {
            name: "Live Co-Edited Board".into(),
        });
        let rev_a = engine_a.revision();
        engine_a.apply(rev_a, op.clone())?;
        let op_id = handle_a.send_op(op, Vec::new(), 3000)?;
        assert!(!op_id.is_empty());

        // Bob polls incoming remote ops and applies them directly to his visible Engine.
        let deadline = Instant::now() + Duration::from_secs(3);
        let mut received = Vec::new();
        while received.is_empty() && Instant::now() < deadline {
            received.extend(handle_b.poll_incoming_ops());
            std::thread::sleep(Duration::from_millis(15));
        }
        assert_eq!(received.len(), 1);
        assert_eq!(received[0].actor, handle_a.session_id());
        let rev_b = engine_b.revision();
        engine_b.apply(rev_b, received[0].operation.clone())?;
        assert_eq!(engine_b.project().name, "Live Co-Edited Board");
        assert_eq!(
            canonical_project_sha256(engine_a.project())?,
            canonical_project_sha256(engine_b.project())?
        );

        // Alice disconnects -> Bob receives `CollabEvent::PeerLeft`.
        let alice_sid = handle_a.session_id().to_owned();
        handle_a.disconnect();
        let leave_deadline = Instant::now() + Duration::from_secs(3);
        let mut saw_leave = false;
        while !saw_leave && Instant::now() < leave_deadline {
            for ev in handle_b.poll_events() {
                if matches!(ev, CollabEvent::PeerLeft { ref session_id } if session_id == &alice_sid)
                {
                    saw_leave = true;
                }
            }
            std::thread::sleep(Duration::from_millis(15));
        }
        assert!(
            saw_leave,
            "peer B must receive CollabWsFrame::Leave when peer A disconnects"
        );
        handle_b.disconnect();
        Ok(())
    }

    #[test]
    fn e2ee_project_refused_on_join_by_policy_and_by_server_403_409()
    -> Result<(), Box<dyn std::error::Error>> {
        let base = Engine::demo()?;
        let base_hash = canonical_project_sha256(base.project())?;
        let project_ref = test_project_ref()?;
        let mut tokens = HashMap::new();
        tokens.insert("tok-a".into(), CollabRole::Owner);
        let relay = MockRelay::start(project_ref.clone(), base_hash, tokens, false, 1_000)?;
        let secret = |s: &str| Secret::new(s).ok_or("invalid test secret");

        // 1. Authoritative GET .../e2ee/policy reports enabled = true -> refused BEFORE /collab/join!
        relay.set_e2ee_enabled(true);
        let err_handle = CollabSessionHandle::connect(
            CollabHttpClient::new(&relay.base_url, secret("tok-a")?)?,
            project_ref.clone(),
            BoardSlug::main(),
            CollabJoinRequest::default(),
        );
        let Err(err) = err_handle else {
            return Err("expected E2EE project join to be refused".into());
        };
        assert!(
            err.is_e2ee_unsupported(),
            "expected E2eeUnsupported, got {err:?}"
        );
        assert_eq!(err.code(), Some(codes::E2EE_COLLAB_UNSUPPORTED));
        assert!(
            err.to_string().contains("encrypted revision sync"),
            "error must clarify encrypted revision sync remains active: {err}"
        );
        assert_eq!(
            relay.join_requests_received(),
            0,
            "client must refuse via authoritative policy check before posting /collab/join"
        );

        let err_room = CollabRoomClient::connect(
            CollabHttpClient::new(&relay.base_url, secret("tok-a")?)?,
            project_ref.clone(),
            base.fork(),
            CollabJoinRequest::default(),
        );
        assert!(err_room.is_err_and(|e| e.is_e2ee_unsupported()));
        assert_eq!(relay.join_requests_received(), 0);

        // 2. Server-side 403 and 409 `e2ee.collab_unsupported` on /collab/join (e.g. policy race).
        relay.set_e2ee_enabled(false);
        for status in [403u16, 409u16] {
            relay.set_join_e2ee_refusal_status(Some(status));
            let err_join = CollabSessionHandle::connect(
                CollabHttpClient::new(&relay.base_url, secret("tok-a")?)?,
                project_ref.clone(),
                BoardSlug::main(),
                CollabJoinRequest::default(),
            );
            let Err(err) = err_join else {
                return Err(
                    format!("expected HTTP {status} e2ee.collab_unsupported refusal").into(),
                );
            };
            assert!(
                err.is_e2ee_unsupported(),
                "HTTP {status} e2ee.collab_unsupported must map to E2eeUnsupported, got {err:?}"
            );
            assert_eq!(err.code(), Some(codes::E2EE_COLLAB_UNSUPPORTED));
        }
        assert_eq!(relay.join_requests_received(), 2);
        Ok(())
    }

    #[test]
    fn policy_lookup_failure_fails_closed_and_refuses_coop_join()
    -> Result<(), Box<dyn std::error::Error>> {
        let base = Engine::demo()?;
        let base_hash = canonical_project_sha256(base.project())?;
        let project_ref = test_project_ref()?;
        let mut tokens = HashMap::new();
        tokens.insert("tok-a".into(), CollabRole::Owner);
        let relay = MockRelay::start(project_ref.clone(), base_hash, tokens, false, 1_000)?;
        let secret = |s: &str| Secret::new(s).ok_or("invalid test secret");

        for fail_status in [500u16, 503u16, 404u16] {
            relay.set_policy_fail_status(Some(fail_status));
            let res = CollabSessionHandle::connect(
                CollabHttpClient::new(&relay.base_url, secret("tok-a")?)?,
                project_ref.clone(),
                BoardSlug::main(),
                CollabJoinRequest::default(),
            );
            let Err(err) = res else {
                return Err(format!("policy HTTP {fail_status} must fail closed").into());
            };
            assert!(
                err.is_policy_check_failed(),
                "expected PolicyCheckFailed on HTTP {fail_status}, got {err:?}"
            );
        }
        assert_eq!(
            relay.join_requests_received(),
            0,
            "failed policy checks must never proceed to /collab/join"
        );

        // Network/unreachable endpoint must also fail closed.
        let closed_listener = TcpListener::bind("127.0.0.1:0")?;
        let unreachable_url = format!("http://{}", closed_listener.local_addr()?);
        drop(closed_listener);
        let res_net = CollabRoomClient::connect(
            CollabHttpClient::new(&unreachable_url, secret("tok-a")?)?
                .with_timeout(Duration::from_secs(2)),
            project_ref,
            base,
            CollabJoinRequest::default(),
        );
        assert!(res_net.is_err_and(|e| e.is_policy_check_failed()));
        Ok(())
    }

    #[test]
    fn mid_session_e2ee_collab_unsupported_halts_outbound_ops_and_closes_room()
    -> Result<(), Box<dyn std::error::Error>> {
        let base = Engine::demo()?;
        let base_hash = canonical_project_sha256(base.project())?;
        let project_ref = test_project_ref()?;
        let mut tokens = HashMap::new();
        tokens.insert("tok-a".into(), CollabRole::Owner);
        tokens.insert("tok-b".into(), CollabRole::Editor);
        let relay = MockRelay::start(project_ref.clone(), base_hash, tokens, false, 1_000)?;
        let secret = |s: &str| Secret::new(s).ok_or("invalid test secret");

        // A. Test CollabSessionHandle (Desktop transport).
        let handle = CollabSessionHandle::connect(
            CollabHttpClient::new(&relay.base_url, secret("tok-a")?)?,
            project_ref.clone(),
            BoardSlug::main(),
            CollabJoinRequest {
                base_revision: Some(base_hash),
                client_name: "Alice".into(),
                ..Default::default()
            },
        )?;

        // B. Test CollabRoomClient in parallel.
        let mut room_client = CollabRoomClient::connect(
            CollabHttpClient::new(&relay.base_url, secret("tok-b")?)?,
            project_ref.clone(),
            base.fork(),
            CollabJoinRequest {
                base_revision: Some(base_hash),
                client_name: "Bob".into(),
                ..Default::default()
            },
        )?;

        // Send one normal op while plaintext room is permitted.
        handle.send_op(
            Operation::Schematic(SchematicCommand::RenameProject {
                name: "Before E2EE".into(),
            }),
            Vec::new(),
            4000,
        )?;
        let op_deadline = Instant::now() + Duration::from_secs(2);
        while relay.ops_received() < 1 && Instant::now() < op_deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(relay.ops_received(), 1);

        // Hub flips E2EE on mid-session and broadcasts `CollabWsFrame::Error { code: "e2ee.collab_unsupported" }`.
        relay.broadcast_e2ee_revocation(E2EE_COLLAB_UNSUPPORTED_MESSAGE);

        // 1. CollabSessionHandle immediately marks itself revoked & disconnected and emits ServerError + Closed.
        let deadline = Instant::now() + Duration::from_secs(3);
        let mut saw_error = false;
        let mut saw_closed = false;
        while (!handle.is_disconnected() || !saw_error || !saw_closed) && Instant::now() < deadline
        {
            for ev in handle.poll_events() {
                match ev {
                    CollabEvent::ServerError { ref code, .. }
                        if code == codes::E2EE_COLLAB_UNSUPPORTED =>
                    {
                        saw_error = true;
                    }
                    CollabEvent::Closed { code: 1008, .. } => {
                        saw_closed = true;
                    }
                    _ => {}
                }
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(
            handle.is_disconnected(),
            "handle must disconnect immediately"
        );
        assert!(
            handle.is_e2ee_revoked(),
            "handle must record E2EE revocation"
        );
        assert!(
            saw_error,
            "must emit ServerError for e2ee.collab_unsupported"
        );
        assert!(
            saw_closed,
            "must emit Closed (1008) so Desktop closes the room"
        );

        // Subsequent outbound op & presence attempts MUST fail immediately with E2eeUnsupported.
        let blocked_op = handle.send_op(
            Operation::Schematic(SchematicCommand::RenameProject {
                name: "Leaked Plaintext".into(),
            }),
            Vec::new(),
            4001,
        );
        assert!(
            blocked_op.is_err_and(|e| e.is_e2ee_unsupported()),
            "outbound ops after E2EE revocation must fail with E2eeUnsupported"
        );
        let blocked_presence = handle.send_presence(CollabPresence::default());
        assert!(blocked_presence.is_err_and(|e| e.is_e2ee_unsupported()));

        // 2. CollabRoomClient also halts immediately and refuses submit_local & reconnect.
        let client_events = room_client.poll_incoming(Duration::from_millis(500))?;
        assert!(room_client.is_closed());
        assert!(room_client.is_e2ee_revoked());
        assert!(client_events.iter().any(|ev| matches!(
            ev,
            CollabEvent::ServerError { code, .. } if code == codes::E2EE_COLLAB_UNSUPPORTED
        )));
        assert!(
            client_events
                .iter()
                .any(|ev| matches!(ev, CollabEvent::Closed { code: 1008, .. }))
        );
        let blocked_submit = room_client.submit_local(
            Operation::Schematic(SchematicCommand::RenameProject {
                name: "Also Blocked".into(),
            }),
            Vec::new(),
            4002,
        );
        assert!(blocked_submit.is_err_and(|e| e.is_e2ee_unsupported()));
        assert!(
            room_client
                .reconnect()
                .is_err_and(|e| e.is_e2ee_unsupported())
        );

        // Wait briefly and verify ZERO additional ops ever reached the relay.
        std::thread::sleep(Duration::from_millis(50));
        assert_eq!(
            relay.ops_received(),
            1,
            "zero subsequent plaintext ops may reach the relay after E2EE revocation"
        );

        handle.disconnect();
        room_client.disconnect();
        Ok(())
    }

    #[test]
    fn late_join_from_saved_revision() -> Result<(), Box<dyn std::error::Error>> {
        let mut engine_a = Engine::demo()?;
        let mut engine_b = engine_a.fork();
        let base_hash = canonical_project_sha256(engine_a.project())?;
        let project_ref = test_project_ref()?;

        let mut tokens = HashMap::new();
        tokens.insert("tok-a".into(), CollabRole::Owner);
        tokens.insert("tok-b".into(), CollabRole::Editor);
        let relay = MockRelay::start(project_ref.clone(), base_hash, tokens, false, 1_000)?;
        let secret = |s: &str| Secret::new(s).ok_or("invalid test secret");

        let handle_a = CollabSessionHandle::connect(
            CollabHttpClient::new(&relay.base_url, secret("tok-a")?)?,
            project_ref.clone(),
            BoardSlug::main(),
            CollabJoinRequest {
                base_revision: Some(base_hash),
                client_name: "Alice".into(),
                ..Default::default()
            },
        )?;
        // Alice edits her visible Engine and forwards the op through `CollabSessionHandle::send_op`.
        let op = Operation::Schematic(SchematicCommand::RenameProject {
            name: "Live Co-Edited Board".into(),
        });
        let rev_a = engine_a.revision();
        engine_a.apply(rev_a, op.clone())?;
        let op_id = handle_a.send_op(op, Vec::new(), 3000)?;
        assert!(!op_id.is_empty());

        let until = Instant::now() + Duration::from_secs(3);
        while handle_a.last_server_seq() < 1 && Instant::now() < until {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(handle_a.last_server_seq(), 1);
        let handle_b = CollabSessionHandle::connect(
            CollabHttpClient::new(&relay.base_url, secret("tok-b")?)?,
            project_ref.clone(),
            BoardSlug::main(),
            CollabJoinRequest {
                base_revision: Some(base_hash),
                client_name: "Bob".into(),
                ..Default::default()
            },
        )?;

        eprintln!(
            "A acknowledged seq={}, B starts at seq={}, B title={:?}",
            handle_a.last_server_seq(),
            handle_b.last_server_seq(),
            engine_b.project().name
        );
        assert_eq!(
            handle_b.last_server_seq(),
            0,
            "late joiner must start at replay_from_seq (0) until remote ops are applied"
        );
        // Bob polls incoming remote ops and applies them directly to his visible Engine.
        let deadline = Instant::now() + Duration::from_secs(3);
        let mut received = Vec::new();
        while received.is_empty() && Instant::now() < deadline {
            received.extend(handle_b.poll_incoming_ops());
            std::thread::sleep(Duration::from_millis(15));
        }
        assert_eq!(received.len(), 1);
        assert_eq!(received[0].actor, handle_a.session_id());
        assert_eq!(
            handle_b.last_server_seq(),
            0,
            "applied_server_seq must not advance before Engine::apply succeeds"
        );
        let rev_b = engine_b.revision();
        engine_b.apply(rev_b, received[0].operation.clone())?;
        handle_b.mark_op_applied(received[0].seq)?;
        assert_eq!(handle_b.last_server_seq(), 1);
        assert_eq!(engine_b.project().name, "Live Co-Edited Board");
        assert_eq!(
            canonical_project_sha256(engine_a.project())?,
            canonical_project_sha256(engine_b.project())?
        );

        // Alice disconnects -> Bob receives `CollabEvent::PeerLeft`.
        let alice_sid = handle_a.session_id().to_owned();
        handle_a.disconnect();
        let leave_deadline = Instant::now() + Duration::from_secs(3);
        let mut saw_leave = false;
        while !saw_leave && Instant::now() < leave_deadline {
            for ev in handle_b.poll_events() {
                if matches!(ev, CollabEvent::PeerLeft { ref session_id } if session_id == &alice_sid)
                {
                    saw_leave = true;
                }
            }
            std::thread::sleep(Duration::from_millis(15));
        }
        assert!(
            saw_leave,
            "peer B must receive CollabWsFrame::Leave when peer A disconnects"
        );
        handle_b.disconnect();
        Ok(())
    }

    #[test]
    fn journal_truncation_on_join_and_reconnect_fails_closed_with_resync_required()
    -> Result<(), Box<dyn std::error::Error>> {
        let mut engine_a = Engine::demo()?;
        let base_hash = canonical_project_sha256(engine_a.project())?;
        let project_ref = test_project_ref()?;

        let mut tokens = HashMap::new();
        tokens.insert("tok-a".into(), CollabRole::Owner);
        tokens.insert("tok-b".into(), CollabRole::Editor);
        let relay = MockRelay::start(project_ref.clone(), base_hash, tokens, false, 1_000)?;
        let secret = |s: &str| Secret::new(s).ok_or("invalid test secret");

        let handle_a = CollabSessionHandle::connect(
            CollabHttpClient::new(&relay.base_url, secret("tok-a")?)?,
            project_ref.clone(),
            BoardSlug::main(),
            CollabJoinRequest {
                base_revision: Some(base_hash),
                client_name: "Alice".into(),
                ..Default::default()
            },
        )?;
        let mut room_b = CollabRoomClient::connect(
            CollabHttpClient::new(&relay.base_url, secret("tok-b")?)?,
            project_ref.clone(),
            engine_a.fork(),
            CollabJoinRequest {
                base_revision: Some(base_hash),
                client_name: "Bob-Room".into(),
                ..Default::default()
            },
        )?;

        // Commit 3 ops on Alice so room head advances to seq = 3.
        for idx in 1..=3u64 {
            let op = Operation::Schematic(SchematicCommand::RenameProject {
                name: format!("Rev {idx}"),
            });
            let rev = engine_a.revision();
            engine_a.apply(rev, op.clone())?;
            handle_a.send_op(op, Vec::new(), 5000 + idx)?;
        }
        let until = Instant::now() + Duration::from_secs(3);
        while handle_a.last_server_seq() < 3 && Instant::now() < until {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(handle_a.last_server_seq(), 3);

        // Truncate the room journal so seq 1 is evicted (`journal_min_seq = 2 > replay_from_seq(0) + 1`).
        relay.truncate_journal_before(2);
        let ws_upgrades_before = relay.ws_upgrades_received();

        // 1. Late join via CollabSessionHandle fails closed on `can_replay_from` BEFORE opening WS.
        let err_handle = CollabSessionHandle::connect(
            CollabHttpClient::new(&relay.base_url, secret("tok-b")?)?,
            project_ref.clone(),
            BoardSlug::main(),
            CollabJoinRequest {
                base_revision: Some(base_hash),
                client_name: "Bob-Late".into(),
                ..Default::default()
            },
        );
        let Err(err) = err_handle else {
            return Err("truncated journal on join must fail closed".into());
        };
        assert!(
            err.is_resync_required(),
            "expected CollabError::ResyncRequired, got {err:?}"
        );
        assert_eq!(err.code(), Some(codes::COLLAB_RESYNC_REQUIRED));
        assert_eq!(
            relay.ws_upgrades_received(),
            ws_upgrades_before,
            "client must fail closed on CollabJoinReply::can_replay_from before upgrading WS"
        );

        // 2. Late join via CollabRoomClient also fails closed before opening WS.
        let err_room = CollabRoomClient::connect(
            CollabHttpClient::new(&relay.base_url, secret("tok-b")?)?,
            project_ref.clone(),
            engine_a.fork(),
            CollabJoinRequest {
                base_revision: Some(base_hash),
                client_name: "Bob-Late-Room".into(),
                ..Default::default()
            },
        );
        assert!(err_room.is_err_and(|e| e.is_resync_required()));
        assert_eq!(relay.ws_upgrades_received(), ws_upgrades_before);

        // 3. Reconnect from applied_server_seq == 0 against truncated journal hits WS upgrade 409 collab.resync_required.
        let err_reconnect = room_b.reconnect();
        let Err(err_rec) = err_reconnect else {
            return Err("reconnect from truncated cursor must return ResyncRequired".into());
        };
        assert!(
            err_rec.is_resync_required(),
            "expected ResyncRequired from WS 409 upgrade refusal, got {err_rec:?}"
        );
        assert!(room_b.is_resync_required());
        assert!(room_b.is_closed());

        // 4. Server-side HTTP 409 collab.resync_required on /collab/join also maps to ResyncRequired.
        relay.set_join_resync_refusal(true);
        let err_http_join = CollabSessionHandle::connect(
            CollabHttpClient::new(&relay.base_url, secret("tok-b")?)?,
            project_ref,
            BoardSlug::main(),
            CollabJoinRequest {
                base_revision: Some(base_hash),
                client_name: "Bob-Http409".into(),
                ..Default::default()
            },
        );
        assert!(err_http_join.is_err_and(|e| e.is_resync_required()));

        handle_a.disconnect();
        room_b.disconnect();
        Ok(())
    }

    #[test]
    fn mid_session_resync_required_halts_outbound_ops_and_emits_event()
    -> Result<(), Box<dyn std::error::Error>> {
        let base = Engine::demo()?;
        let base_hash = canonical_project_sha256(base.project())?;
        let project_ref = test_project_ref()?;
        let mut tokens = HashMap::new();
        tokens.insert("tok-a".into(), CollabRole::Owner);
        tokens.insert("tok-b".into(), CollabRole::Editor);
        let relay = MockRelay::start(project_ref.clone(), base_hash, tokens, false, 1_000)?;
        let secret = |s: &str| Secret::new(s).ok_or("invalid test secret");

        let handle = CollabSessionHandle::connect(
            CollabHttpClient::new(&relay.base_url, secret("tok-a")?)?,
            project_ref.clone(),
            BoardSlug::main(),
            CollabJoinRequest {
                base_revision: Some(base_hash),
                client_name: "Alice".into(),
                ..Default::default()
            },
        )?;
        let mut room_client = CollabRoomClient::connect(
            CollabHttpClient::new(&relay.base_url, secret("tok-b")?)?,
            project_ref,
            base.fork(),
            CollabJoinRequest {
                base_revision: Some(base_hash),
                client_name: "Bob".into(),
                ..Default::default()
            },
        )?;

        // Send one valid op first.
        handle.send_op(
            Operation::Schematic(SchematicCommand::RenameProject {
                name: "Before Lag".into(),
            }),
            Vec::new(),
            6000,
        )?;
        let op_deadline = Instant::now() + Duration::from_secs(2);
        while relay.ops_received() < 1 && Instant::now() < op_deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(relay.ops_received(), 1);

        // Hub emits mid-session `CollabWsFrame::Error { code: "collab.resync_required" }`.
        relay.broadcast_resync_required("broadcast subscriber lagged behind journal");

        // 1. CollabSessionHandle halts immediately and emits ResyncRequired + Closed.
        let deadline = Instant::now() + Duration::from_secs(3);
        let mut saw_resync = false;
        let mut saw_closed = false;
        while (!handle.is_disconnected() || !saw_resync || !saw_closed) && Instant::now() < deadline
        {
            for ev in handle.poll_events() {
                match ev {
                    CollabEvent::ResyncRequired { ref message } => {
                        assert!(message.contains("lagged behind journal"));
                        saw_resync = true;
                    }
                    CollabEvent::Closed { code: 1008, .. } => {
                        saw_closed = true;
                    }
                    _ => {}
                }
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(handle.is_disconnected());
        assert!(handle.is_resync_required());
        assert!(saw_resync, "must emit CollabEvent::ResyncRequired");
        assert!(saw_closed, "must emit CollabEvent::Closed(1008)");

        let blocked_op = handle.send_op(
            Operation::Schematic(SchematicCommand::RenameProject {
                name: "Should Not Send".into(),
            }),
            Vec::new(),
            6001,
        );
        assert!(blocked_op.is_err_and(|e| e.is_resync_required()));
        assert!(
            handle
                .send_presence(CollabPresence::default())
                .is_err_and(|e| e.is_resync_required())
        );

        // 2. CollabRoomClient also halts immediately and refuses submit_local & reconnect.
        let events = room_client.poll_incoming(Duration::from_millis(500))?;
        assert!(room_client.is_closed());
        assert!(room_client.is_resync_required());
        assert!(
            events
                .iter()
                .any(|ev| matches!(ev, CollabEvent::ResyncRequired { .. }))
        );
        assert!(
            room_client
                .submit_local(
                    Operation::Schematic(SchematicCommand::RenameProject {
                        name: "Also Blocked".into(),
                    }),
                    Vec::new(),
                    6002,
                )
                .is_err_and(|e| e.is_resync_required())
        );
        assert!(
            room_client
                .reconnect()
                .is_err_and(|e| e.is_resync_required())
        );

        std::thread::sleep(Duration::from_millis(50));
        assert_eq!(
            relay.ops_received(),
            1,
            "zero subsequent ops may reach the relay after collab.resync_required"
        );

        handle.disconnect();
        room_client.disconnect();
        Ok(())
    }

    #[test]
    fn sequence_gap_and_apply_failure_do_not_advance_applied_seq_and_halt_session()
    -> Result<(), Box<dyn std::error::Error>> {
        let base = Engine::demo()?;
        let base_hash = canonical_project_sha256(base.project())?;
        let project_ref = test_project_ref()?;
        let mut tokens = HashMap::new();
        tokens.insert("tok-a".into(), CollabRole::Owner);
        tokens.insert("tok-b".into(), CollabRole::Editor);
        let relay = MockRelay::start(project_ref.clone(), base_hash, tokens, false, 1_000)?;
        let secret = |s: &str| Secret::new(s).ok_or("invalid test secret");

        let handle_a = CollabSessionHandle::connect(
            CollabHttpClient::new(&relay.base_url, secret("tok-a")?)?,
            project_ref.clone(),
            BoardSlug::main(),
            CollabJoinRequest {
                base_revision: Some(base_hash),
                client_name: "Alice".into(),
                ..Default::default()
            },
        )?;
        let handle_b = CollabSessionHandle::connect(
            CollabHttpClient::new(&relay.base_url, secret("tok-b")?)?,
            project_ref.clone(),
            BoardSlug::main(),
            CollabJoinRequest {
                base_revision: Some(base_hash),
                client_name: "Bob".into(),
                ..Default::default()
            },
        )?;

        // Alice sends op 1 -> Bob receives it on wire, but applied_server_seq MUST stay 0 until mark_op_applied(1).
        handle_a.send_op(
            Operation::Schematic(SchematicCommand::RenameProject {
                name: "Step 1".into(),
            }),
            Vec::new(),
            7000,
        )?;
        let deadline = Instant::now() + Duration::from_secs(3);
        let mut ops_b = Vec::new();
        while ops_b.is_empty() && Instant::now() < deadline {
            ops_b.extend(handle_b.poll_incoming_ops());
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(ops_b.len(), 1);
        assert_eq!(ops_b[0].seq, 1);
        assert_eq!(handle_b.received_server_seq(), 1);
        assert_eq!(handle_b.applied_server_seq(), 0);
        assert_eq!(handle_b.last_server_seq(), 0);

        // Simulated Engine::apply failure on op 1 must NOT advance applied_server_seq and must halt session.
        let banner = handle_b.report_apply_failed(1, "target instance missing");
        assert!(banner.contains("Co-op Room paused"));
        assert!(banner.contains("target instance missing"));
        assert_eq!(handle_b.applied_server_seq(), 0);
        assert!(handle_b.is_resync_required());
        assert!(handle_b.is_disconnected());
        assert!(
            handle_b
                .send_op(
                    Operation::Schematic(SchematicCommand::RenameProject {
                        name: "Blocked".into(),
                    }),
                    Vec::new(),
                    7001,
                )
                .is_err_and(|e| e.is_resync_required())
        );
        let b_events = handle_b.poll_events();
        assert!(
            b_events
                .iter()
                .any(|ev| matches!(ev, CollabEvent::ResyncRequired { .. }))
        );

        // Wire sequence gap: Alice is at seq 1, inject an op jumping directly to seq 5.
        let mut room_c = CollabRoomClient::connect(
            CollabHttpClient::new(&relay.base_url, secret("tok-b")?)?,
            project_ref,
            base.fork(),
            CollabJoinRequest {
                base_revision: Some(base_hash),
                client_name: "Carol".into(),
                ..Default::default()
            },
        )?;
        drain_until_seq(&mut room_c, 1)?;
        assert_eq!(room_c.applied_server_seq(), 1);

        let gap_env = CollabOpEnvelope {
            room_id: handle_a.room_id().to_owned(),
            seq: 5,
            client_op_id: "injected-gap-5".into(),
            actor: "sess-ghost".into(),
            base_revision: base_hash,
            sent_at: 7002,
            payload: CollabOpPayload {
                operation: Operation::Schematic(SchematicCommand::RenameProject {
                    name: "Skipped History".into(),
                }),
                id_lease: None,
                assets: Vec::new(),
                published_drafts: None,
            },
            e2ee_epoch: None,
            ciphertext_b64: None,
        };
        relay.inject_raw_frame(CollabWsFrame::Op(gap_env));

        // CollabSessionHandle (Alice) detects wire gap (expected 2, got 5), keeps applied_server_seq == 1, halts!
        let gap_deadline = Instant::now() + Duration::from_secs(3);
        let mut saw_a_resync = false;
        while (!handle_a.is_resync_required() || !saw_a_resync) && Instant::now() < gap_deadline {
            for ev in handle_a.poll_events() {
                if matches!(ev, CollabEvent::ResyncRequired { ref message } if message.contains("sequence gap"))
                {
                    saw_a_resync = true;
                }
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(handle_a.is_resync_required());
        assert!(handle_a.is_disconnected());
        assert!(saw_a_resync);
        assert_eq!(handle_a.applied_server_seq(), 1);
        assert_eq!(handle_a.received_server_seq(), 1);
        assert!(handle_a.poll_incoming_ops().is_empty());

        // CollabRoomClient (Carol) also rejects the gap without mutating engine or advancing applied_server_seq!
        let c_events = room_c.poll_incoming(Duration::from_millis(500))?;
        assert!(room_c.is_resync_required());
        assert!(room_c.is_closed());
        assert_eq!(room_c.applied_server_seq(), 1);
        assert_ne!(room_c.session().project().name, "Skipped History");
        assert!(
            c_events
                .iter()
                .any(|ev| matches!(ev, CollabEvent::ResyncRequired { .. }))
        );

        handle_a.disconnect();
        handle_b.disconnect();
        room_c.disconnect();
        Ok(())
    }
}
