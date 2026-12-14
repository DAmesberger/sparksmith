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
use serde::{Deserialize, Serialize};
use sparksmith_core::collab::{
    CollabOpEnvelope, CollabOpPayload, CollabPresence, CollabRole, CollabSession, IdLease,
    RemoteApplyReport,
};
use sparksmith_core::{Engine, Operation, Outcome};
pub use sparksmith_hub_contract::account::Token as CollabToken;
pub use sparksmith_hub_contract::collab::{CollabAssetReceipt, CollabJoinReply, CollabJoinRequest};
use sparksmith_hub_contract::hash::bytes_hash;
use sparksmith_hub_contract::ids::{BoardSlug, ContentHash};
use sparksmith_hub_contract::limits::MAX_COLLAB_ASSET_BYTES;
use sparksmith_hub_contract::project::ProjectRef;
use sparksmith_hub_contract::route::Route;
use sparksmith_hub_contract::status::{ErrorBody, codes};
use std::collections::BTreeMap;
use std::time::{Duration, Instant};

/// Low-water threshold of remaining IDs in a disjoint lease before the client
/// proactively requests a fresh block from the relay.
pub const LEASE_RENEW_LOW_WATER: u64 = 64;
/// Maximum JSON reply size for room join and receipt replies (2 MiB).
const MAX_COLLAB_JSON_BYTES: u64 = 2 * 1024 * 1024;
/// Default HTTP timeout for room join and CAS asset transfers.
pub const DEFAULT_COLLAB_HTTP_TIMEOUT: Duration = Duration::from_secs(30);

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
    /// Viewer attempted a mutation or asset upload (`collab.read_only`).
    #[error("{message}")]
    ReadOnly { message: String },
    /// Room reached its concurrent editor limit (`collab.room_full`).
    #[error("{message}")]
    RoomFull { message: String },
    /// Base project revision SHA-256 diverged from the room (`collab.base_mismatch`).
    #[error("{message}")]
    BaseMismatch { message: String },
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

    pub fn is_read_only(&self) -> bool {
        matches!(self, Self::ReadOnly { .. })
    }

    pub fn code(&self) -> Option<&str> {
        match self {
            Self::PlanRequired { .. } => Some(codes::COLLAB_PLAN),
            Self::ReadOnly { .. } => Some(codes::COLLAB_READ_ONLY),
            Self::RoomFull { .. } => Some(codes::COLLAB_ROOM_FULL),
            Self::BaseMismatch { .. } => Some(codes::COLLAB_BASE_MISMATCH),
            Self::NotFound { .. } => Some(codes::COLLAB_NOT_FOUND),
            Self::AssetTooLarge { .. } => Some(codes::COLLAB_ASSET_TOO_LARGE),
            Self::Api { code, .. } => code.as_deref(),
            _ => None,
        }
    }
}

/// JSON message frames exchanged over `Route::BoardCollabWs`.
#[allow(clippy::large_enum_variant)]
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum CollabWireMessage {
    /// Editing operation envelope (client -> server submit, server -> client broadcast).
    Op(CollabOpEnvelope<CollabOpPayload>),
    /// Live participant presence update (cursor, selection, active workspace).
    Presence(CollabPresence),
    /// Client -> server: request all committed ops with `seq > after_seq`.
    CatchUp { after_seq: u64 },
    /// Client -> server: request a fresh disjoint local ID lease block.
    RenewLease,
    /// Server -> client: granted disjoint local ID lease block.
    LeaseGranted { id_lease: IdLease },
    /// Server -> client: structured refusal without tearing down the stream.
    Error { code: String, message: String },
}

/// Events surfaced to the caller by [`CollabRoomClient::poll_incoming`].
#[derive(Clone, Debug)]
pub enum CollabEvent {
    OpApplied(RemoteApplyReport),
    PresenceUpdated(CollabPresence),
    LeaseRenewed(IdLease),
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

    /// `POST /v1/projects/{publisher}/{project}/boards/main/collab/join` (`Route::BoardCollabJoin`).
    pub fn join_room(
        &self,
        project: &ProjectRef,
        request: &CollabJoinRequest,
    ) -> Result<CollabJoinReply, CollabError> {
        let body = serde_json::to_vec(request)
            .map_err(|e| CollabError::Config(format!("could not encode room join request: {e}")))?;
        let raw = self.request(
            "POST",
            &Route::BoardCollabJoin(project.clone(), BoardSlug::main()).path(),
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
            &Route::BoardCollabAssetPut(project.clone(), BoardSlug::main(), sha256).path(),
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
        let bytes = self.request(
            "GET",
            &Route::BoardCollabAssetGet(project.clone(), BoardSlug::main(), sha256).path(),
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
        let path = Route::BoardCollabWs(project.clone(), BoardSlug::main()).path();
        Ok(format!(
            "{ws_base}{path}?room_id={room_id}&session_id={session_id}&after_seq={after_seq}"
        ))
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
    let message = parsed.error.message.unwrap_or_else(|| {
        if code.as_deref() == Some(codes::COLLAB_PLAN) {
            "Live cooperative editing requires a Team plan. Local editing remains available offline."
                .into()
        } else {
            format!("Server returned HTTP {status}.")
        }
    });
    match code.as_deref() {
        Some(codes::COLLAB_PLAN) => CollabError::PlanRequired { message },
        Some(codes::COLLAB_READ_ONLY) => CollabError::ReadOnly { message },
        Some(codes::COLLAB_ROOM_FULL) => CollabError::RoomFull { message },
        Some(codes::COLLAB_BASE_MISMATCH) => CollabError::BaseMismatch { message },
        Some(codes::COLLAB_NOT_FOUND) => CollabError::NotFound { message },
        Some(codes::COLLAB_ASSET_TOO_LARGE) => CollabError::AssetTooLarge { message },
        _ => CollabError::Api {
            status,
            code,
            message,
        },
    }
}

/// Live cooperative editing room client combining HTTP room/CAS operations,
/// RFC 6455 WebSocket streaming, peer presence, and [`CollabSession`].
pub struct CollabRoomClient {
    http: CollabHttpClient,
    project: ProjectRef,
    ws_bearer: Secret,
    ws: WsConnection,
    session: CollabSession,
    peers: BTreeMap<String, CollabPresence>,
    lease_renewal_in_flight: bool,
}

impl CollabRoomClient {
    /// Join a cooperative editing room via `Route::BoardCollabJoin` and open its
    /// WebSocket stream via `Route::BoardCollabWs`.
    pub fn connect(
        http: CollabHttpClient,
        project: ProjectRef,
        engine: Engine,
        join_req: CollabJoinRequest,
    ) -> Result<Self, CollabError> {
        let reply = http.join_room(&project, &join_req)?;
        let ws_bearer = reply
            .ws_token
            .as_ref()
            .and_then(|tok| Secret::new(tok.0.as_str()))
            .unwrap_or_else(|| http.token.clone());
        let ws_url = http.ws_url(&project, &reply.room_id, &reply.session_id, reply.seq)?;
        let auth_header = format!("Bearer {}", ws_bearer.expose());
        let ws = WsConnection::connect(
            &ws_url,
            &[("Authorization", auth_header.as_str())],
            DEFAULT_CONNECT_TIMEOUT,
        )
        .map_err(map_ws_error)?;

        let session = CollabSession::new(
            reply.room_id,
            reply.session_id,
            reply.role,
            reply.base_revision,
            reply.seq,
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
            ws_bearer,
            ws,
            session,
            peers,
            lease_renewal_in_flight: false,
        })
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
        if !self.session.role().can_edit() {
            return Err(CollabError::ReadOnly {
                message: "Viewers cannot upload assets to a cooperative editing room.".into(),
            });
        }
        let mut hashes = Vec::with_capacity(blobs.len());
        for blob in blobs {
            let receipt = self.http.upload_asset(&self.project, blob)?;
            hashes.push(receipt.sha256);
        }
        Ok(hashes)
    }

    /// Download and SHA-256 verify a content-addressed binary asset
    /// (`Route::BoardCollabAssetGet`).
    pub fn download_asset(&self, sha256: ContentHash) -> Result<Vec<u8>, CollabError> {
        self.http.download_asset(&self.project, sha256)
    }

    /// Apply a local [`Operation`] optimistically and broadcast it if shared.
    pub fn submit_local(
        &mut self,
        operation: Operation,
        assets: Vec<ContentHash>,
        now_unix: u64,
    ) -> Result<Outcome, CollabError> {
        let applied = self
            .session
            .apply_local_with_assets(operation, assets, now_unix)
            .map_err(map_core_error)?;
        if let Some(envelope) = applied.broadcast {
            self.send_wire(&CollabWireMessage::Op(envelope))?;
        }
        self.maybe_request_lease_renewal()?;
        Ok(applied.outcome)
    }

    /// Per-user compensating undo: applies inverse domain commands and
    /// broadcasts them without clobbering concurrent edits from peers.
    pub fn undo_local(&mut self, now_unix: u64) -> Result<usize, CollabError> {
        let envelopes = self.session.undo_local(now_unix).map_err(map_core_error)?;
        let count = envelopes.len();
        for env in envelopes {
            self.send_wire(&CollabWireMessage::Op(env))?;
        }
        self.maybe_request_lease_renewal()?;
        Ok(count)
    }

    /// Per-user compensating redo.
    pub fn redo_local(&mut self, now_unix: u64) -> Result<usize, CollabError> {
        let envelopes = self.session.redo_local(now_unix).map_err(map_core_error)?;
        let count = envelopes.len();
        for env in envelopes {
            self.send_wire(&CollabWireMessage::Op(env))?;
        }
        self.maybe_request_lease_renewal()?;
        Ok(count)
    }

    /// Broadcast this client's live cursor, workspace, and selection state.
    pub fn send_presence(&mut self, mut presence: CollabPresence) -> Result<(), CollabError> {
        presence.session_id = self.session.session_id().to_owned();
        presence.role = self.session.role();
        self.send_wire(&CollabWireMessage::Presence(presence))
    }

    /// Proactively request a fresh disjoint ID lease block from the relay.
    pub fn request_lease_renewal(&mut self) -> Result<(), CollabError> {
        if !self.session.role().can_edit() {
            return Err(CollabError::ReadOnly {
                message: "Viewers cannot lease editing IDs.".into(),
            });
        }
        self.lease_renewal_in_flight = true;
        self.send_wire(&CollabWireMessage::RenewLease)
    }

    /// Re-open the WebSocket connection, catch up from `last_server_seq`, and
    /// re-send any still-unconfirmed local pending operations.
    pub fn reconnect(&mut self) -> Result<(), CollabError> {
        let after_seq = self.session.last_server_seq();
        let ws_url = self.http.ws_url(
            &self.project,
            self.session.room_id(),
            self.session.session_id(),
            after_seq,
        )?;
        let auth_header = format!("Bearer {}", self.ws_bearer.expose());
        let new_ws = WsConnection::connect(
            &ws_url,
            &[("Authorization", auth_header.as_str())],
            DEFAULT_CONNECT_TIMEOUT,
        )
        .map_err(map_ws_error)?;
        let old_ws = std::mem::replace(&mut self.ws, new_ws);
        old_ws.close();
        self.lease_renewal_in_flight = false;

        self.send_wire(&CollabWireMessage::CatchUp { after_seq })?;
        for env in self.session.pending_envelopes() {
            self.send_wire(&CollabWireMessage::Op(env))?;
        }
        Ok(())
    }

    /// Poll and process incoming WebSocket messages for up to `budget`.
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
                    let wire: CollabWireMessage = serde_json::from_str(&text).map_err(|e| {
                        CollabError::Offline(format!("invalid collab wire message: {e}"))
                    })?;
                    match wire {
                        CollabWireMessage::Op(envelope) => {
                            let report = self.session.apply_remote(envelope)?;
                            events.push(CollabEvent::OpApplied(report));
                        }
                        CollabWireMessage::Presence(presence) => {
                            self.peers
                                .insert(presence.session_id.clone(), presence.clone());
                            events.push(CollabEvent::PresenceUpdated(presence));
                        }
                        CollabWireMessage::LeaseGranted { id_lease } => {
                            self.session.renew_lease(id_lease);
                            self.lease_renewal_in_flight = false;
                            events.push(CollabEvent::LeaseRenewed(id_lease));
                        }
                        CollabWireMessage::Error { code, message } => {
                            events.push(CollabEvent::ServerError { code, message });
                        }
                        CollabWireMessage::CatchUp { .. } | CollabWireMessage::RenewLease => {}
                    }
                }
                Some(WsMessage::Close { code, reason }) => {
                    events.push(CollabEvent::Closed { code, reason });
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

    /// Close the live WebSocket session cleanly.
    pub fn disconnect(self) {
        self.ws.close();
    }

    fn maybe_request_lease_renewal(&mut self) -> Result<(), CollabError> {
        if !self.lease_renewal_in_flight && self.session.needs_lease_renewal(LEASE_RENEW_LOW_WATER)
        {
            self.lease_renewal_in_flight = true;
            self.send_wire(&CollabWireMessage::RenewLease)?;
        }
        Ok(())
    }

    fn send_wire(&mut self, msg: &CollabWireMessage) -> Result<(), CollabError> {
        let json = serde_json::to_string(msg)
            .map_err(|e| CollabError::Config(format!("could not encode wire message: {e}")))?;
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
        self.send_wire(&CollabWireMessage::Op(envelope))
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
        stop: Arc<AtomicBool>,
        accept_handle: Option<JoinHandle<()>>,
    }

    struct RelayState {
        room_id: String,
        project: ProjectRef,
        base_revision: ContentHash,
        plan_denied: bool,
        lease_stride: u64,
        next_lease_start: u64,
        next_session_num: u64,
        next_seq: u64,
        /// Token -> role mapping so tests can connect Owners, Editors, and Viewers.
        token_roles: HashMap<String, CollabRole>,
        sessions: HashMap<String, CollabRole>,
        seen_client_ops: BTreeSet<String>,
        op_log: Vec<CollabOpEnvelope<CollabOpPayload>>,
        assets: HashMap<ContentHash, Vec<u8>>,
        subscribers: HashMap<String, Sender<CollabWireMessage>>,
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
                lease_stride,
                next_lease_start: 10_000,
                next_session_num: 1,
                next_seq: 0,
                token_roles,
                sessions: HashMap::new(),
                seen_client_ops: BTreeSet::new(),
                op_log: Vec::new(),
                assets: HashMap::new(),
                subscribers: HashMap::new(),
            }));

            let stop_bg = Arc::clone(&stop);
            let accept_handle = std::thread::spawn(move || {
                while !stop_bg.load(Ordering::Relaxed) {
                    match listener.accept() {
                        Ok((stream, _)) => {
                            let state_conn = Arc::clone(&state);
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
                stop,
                accept_handle: Some(accept_handle),
            })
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
            for pair in query.split('&') {
                if let Some((k, v)) = pair.split_once('=')
                    && k == "session_id"
                {
                    session_id = v.to_owned();
                }
            }
            let role = {
                let guard = state.lock().unwrap_or_else(PoisonError::into_inner);
                guard.sessions.get(&session_id).copied()
            };
            let Some(role) = role else {
                write_http_json(
                    &mut stream,
                    404,
                    &ErrorBody::new(codes::COLLAB_NOT_FOUND, "unknown session").bytes(),
                );
                return;
            };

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
            serve_ws(stream, leftover, session_id, role, state, stop);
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

        // POST /v1/projects/{pub}/{proj}/boards/{board}/collab/join
        if method == "POST" && path.ends_with("/collab/join") {
            let mut guard = state.lock().unwrap_or_else(PoisonError::into_inner);
            if guard.plan_denied {
                let body = ErrorBody::new(
                    codes::COLLAB_PLAN,
                    "Cooperative editing requires a Team plan. Local editing works offline.",
                );
                write_http_json(&mut stream, 403, &body.bytes());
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
            guard.sessions.insert(sid.clone(), role);
            let reply = CollabJoinReply {
                room_id: guard.room_id.clone(),
                project: guard.project.clone(),
                board: Some(BoardSlug::main()),
                role,
                base_revision: guard.base_revision,
                seq: guard.next_seq,
                id_lease: lease,
                session_id: sid,
                ws_token: Some(Token(bearer)),
                participants: Vec::new(),
                max_editors: 8,
            };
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
        state: Arc<Mutex<RelayState>>,
        stop: Arc<AtomicBool>,
    ) {
        let mut conn = WsConnection::from_accepted_stream(stream, WsRole::Server, leftover);
        let _ = conn.set_read_timeout(Some(Duration::from_millis(15)));
        let (tx, rx) = mpsc::channel::<CollabWireMessage>();
        {
            let mut guard = state.lock().unwrap_or_else(PoisonError::into_inner);
            guard.subscribers.insert(session_id.clone(), tx);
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
                    let Ok(msg) = serde_json::from_str::<CollabWireMessage>(&text) else {
                        continue;
                    };
                    match msg {
                        CollabWireMessage::Op(mut envelope) => {
                            if !role.can_edit() {
                                let err = CollabWireMessage::Error {
                                    code: codes::COLLAB_READ_ONLY.into(),
                                    message: "Viewers cannot submit editing operations.".into(),
                                };
                                if let Ok(json) = serde_json::to_string(&err) {
                                    let _ = conn.send_text(&json);
                                }
                                continue;
                            }
                            let recipients: Vec<Sender<CollabWireMessage>> = {
                                let mut guard =
                                    state.lock().unwrap_or_else(PoisonError::into_inner);
                                if !guard.seen_client_ops.insert(envelope.client_op_id.clone()) {
                                    Vec::new()
                                } else {
                                    guard.next_seq += 1;
                                    envelope.seq = guard.next_seq;
                                    guard.op_log.push(envelope.clone());
                                    guard.subscribers.values().cloned().collect()
                                }
                            };
                            for sub in recipients {
                                let _ = sub.send(CollabWireMessage::Op(envelope.clone()));
                            }
                        }
                        CollabWireMessage::Presence(presence) => {
                            let recipients: Vec<Sender<CollabWireMessage>> = {
                                let guard = state.lock().unwrap_or_else(PoisonError::into_inner);
                                guard.subscribers.values().cloned().collect()
                            };
                            for sub in recipients {
                                let _ = sub.send(CollabWireMessage::Presence(presence.clone()));
                            }
                        }
                        CollabWireMessage::CatchUp { after_seq } => {
                            let missed: Vec<CollabOpEnvelope<CollabOpPayload>> = {
                                let guard = state.lock().unwrap_or_else(PoisonError::into_inner);
                                guard
                                    .op_log
                                    .iter()
                                    .filter(|e| e.seq > after_seq)
                                    .cloned()
                                    .collect()
                            };
                            for env in missed {
                                if let Ok(json) = serde_json::to_string(&CollabWireMessage::Op(env))
                                {
                                    let _ = conn.send_text(&json);
                                }
                            }
                        }
                        CollabWireMessage::RenewLease => {
                            if !role.can_edit() {
                                let err = CollabWireMessage::Error {
                                    code: codes::COLLAB_READ_ONLY.into(),
                                    message: "Viewers cannot renew an ID lease.".into(),
                                };
                                if let Ok(json) = serde_json::to_string(&err) {
                                    let _ = conn.send_text(&json);
                                }
                                continue;
                            }
                            let lease = {
                                let mut guard =
                                    state.lock().unwrap_or_else(PoisonError::into_inner);
                                let start = guard.next_lease_start;
                                let end = start + guard.lease_stride;
                                guard.next_lease_start = end;
                                IdLease { start, end }
                            };
                            if let Ok(json) =
                                serde_json::to_string(&CollabWireMessage::LeaseGranted {
                                    id_lease: lease,
                                })
                            {
                                let _ = conn.send_text(&json);
                            }
                        }
                        CollabWireMessage::LeaseGranted { .. }
                        | CollabWireMessage::Error { .. } => {}
                    }
                }
                Ok(Some(WsMessage::Close { .. })) | Err(_) => break,
                Ok(Some(_)) => {}
            }
        }

        let mut guard = state.lock().unwrap_or_else(PoisonError::into_inner);
        guard.subscribers.remove(&session_id);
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
            Operation::Layout(LayoutCommand::Move {
                instance: r1,
                position: [20.0, 14.0],
                rotation_deg: 90.0,
                layer: Layer::Top,
            }),
            Vec::new(),
            1002,
        )?;
        editor_b.submit_local(
            Operation::Layout(LayoutCommand::Move {
                instance: r2,
                position: [36.0, 18.0],
                rotation_deg: 180.0,
                layer: Layer::Top,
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
            assert_eq!(p1.position, [8.0, 8.0]);
            assert_eq!(p1.rotation_deg, 0.0);
            assert_eq!(p2.position, [36.0, 18.0]);
            assert_eq!(p2.rotation_deg, 180.0);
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

        // Lease renewal round-trip.
        let old_lease = editor_a
            .session()
            .id_lease()
            .ok_or("missing initial lease")?;
        editor_a.request_lease_renewal()?;
        let mut renewed = None;
        let deadline = Instant::now() + Duration::from_secs(3);
        while renewed.is_none() && Instant::now() < deadline {
            for ev in editor_a.poll_incoming(Duration::from_millis(30))? {
                if let CollabEvent::LeaseRenewed(lease) = ev {
                    renewed = Some(lease);
                }
            }
        }
        let new_lease = renewed.ok_or("expected LeaseRenewed event")?;
        assert!(new_lease.start >= old_lease.end);

        // Reconnect catch-up: Editor A commits 2 ops while Editor B does not poll,
        // then Editor B reconnects and catches up cleanly from `last_server_seq = 1`.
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
}
