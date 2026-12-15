//! Pillar 1B Slice C3: Comprehensive Two-Client Chaos & Convergence Suite.
//!
//! Drives TWO real `sparksmith_core::Engine` + `CollabSessionHandle` /
//! `CollabReconciler` (and `CollabRoomClient`) instances against a
//! deterministic in-process mock Hub relay faithful to `hub-contract v1.15`
//! (`CollabJoinReply::{replay_from_seq, journal_min_seq, can_replay_from}`,
//! `COLLAB_RESYNC_REQUIRED`, broadcast lag overflow, journal eviction, CAS
//! asset storage, role enforcement, disjoint ID leases, and E2EE refusal).
use sparksmith_assist::collab_client::{
    COLLAB_WS_TOKEN_HEADER, CollabAssetReceipt, CollabError, CollabEvent, CollabHttpClient,
    CollabJoinReply, CollabJoinRequest, CollabReconciler, CollabRoomClient, CollabSessionHandle,
    CollabSyncState, CollabWsFrame, E2EE_COLLAB_UNSUPPORTED_MESSAGE,
};
use sparksmith_assist::collab_ws::{WsConnection, WsMessage, WsRole, compute_accept_key};
use sparksmith_assist::model::keys::Secret;
use sparksmith_core::collab::{
    CollabOpEnvelope, CollabOpPayload, CollabPresence, CollabRole, IdLease,
    canonical_project_sha256,
};
use sparksmith_core::commands::{InstanceCommand, LibraryCommand};
use sparksmith_core::ids::{
    ComponentRef, ContentHash, DefinitionKind, DefinitionRef, LibraryId, Revision, SourceLineageId,
    UnitId,
};
use sparksmith_core::instances::NewInstance;
use sparksmith_core::layout::LayoutCommand;
use sparksmith_core::layout::arrange::PartMove;
use sparksmith_core::library::bundle::{self, AssetBytes, PackedAsset, validate_bundle};
use sparksmith_core::library::import::export as export_bundle;
use sparksmith_core::model::{LabelKind, Layer};
use sparksmith_core::schematic::SchematicCommand;
use sparksmith_core::units::PointNm;
use sparksmith_core::{Engine, Evaluators, Operation, Outcome};
use sparksmith_hub_contract::account::Token;
use sparksmith_hub_contract::e2ee::ProjectE2eePolicy;
use sparksmith_hub_contract::hash::bytes_hash;
use sparksmith_hub_contract::ids::BoardSlug;
use sparksmith_hub_contract::project::ProjectRef;
use sparksmith_hub_contract::publish::{EntryName, PublisherSlug};
use sparksmith_hub_contract::status::{ErrorBody, codes};
use std::collections::{BTreeSet, HashMap};
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Sender};
use std::sync::{Arc, Mutex, PoisonError};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

type Fallible<T = ()> = Result<T, Box<dyn std::error::Error>>;
type SubscriberTx = Sender<CollabWsFrame<CollabOpPayload>>;
type HeldBroadcast = (Vec<SubscriberTx>, CollabOpEnvelope<CollabOpPayload>);

/// Deterministic in-process mock Hub relay faithful to `hub-contract v1.15`.
struct ChaosHubRelay {
    base_url: String,
    state: Arc<Mutex<RelayState>>,
    stop: Arc<AtomicBool>,
    accept_handle: Option<JoinHandle<()>>,
}

struct RelayState {
    room_id: String,
    project: ProjectRef,
    /// Map of verified snapshot `ContentHash` -> `replay_from_seq` so late
    /// joiners and post-resync rejoiners anchor to the exact server sequence
    /// represented by their snapshot.
    snapshot_seqs: HashMap<ContentHash, u64>,
    room_base_revision: ContentHash,
    e2ee_enabled: bool,
    hold_broadcasts: bool,
    held_frames: Vec<CollabOpEnvelope<CollabOpPayload>>,
    corrupt_asset_hash: Option<ContentHash>,
    lease_stride: u64,
    next_lease_start: u64,
    next_session_num: u64,
    next_seq: u64,
    journal_min_seq: u64,
    ops_received: usize,
    ws_upgrades_received: usize,
    token_roles: HashMap<String, CollabRole>,
    sessions: HashMap<String, CollabRole>,
    session_ws_tokens: HashMap<String, String>,
    seen_client_ops: BTreeSet<String>,
    op_log: Vec<CollabOpEnvelope<CollabOpPayload>>,
    assets: HashMap<ContentHash, Vec<u8>>,
    subscribers: HashMap<String, Sender<CollabWsFrame<CollabOpPayload>>>,
}

impl ChaosHubRelay {
    fn start(
        project: ProjectRef,
        base_revision: ContentHash,
        token_roles: HashMap<String, CollabRole>,
        lease_stride: u64,
    ) -> Fallible<Self> {
        let listener = TcpListener::bind("127.0.0.1:0")?;
        listener.set_nonblocking(true)?;
        let addr = listener.local_addr()?;
        let stop = Arc::new(AtomicBool::new(false));
        let mut snapshot_seqs = HashMap::new();
        snapshot_seqs.insert(base_revision, 0);
        let state = Arc::new(Mutex::new(RelayState {
            room_id: "room-c3-chaos".into(),
            project,
            snapshot_seqs,
            room_base_revision: base_revision,
            e2ee_enabled: false,
            hold_broadcasts: false,
            held_frames: Vec::new(),
            corrupt_asset_hash: None,
            lease_stride,
            next_lease_start: 20_000,
            next_session_num: 1,
            next_seq: 0,
            journal_min_seq: 0,
            ops_received: 0,
            ws_upgrades_received: 0,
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
                        let s = Arc::clone(&state_bg);
                        let st = Arc::clone(&stop_bg);
                        let _ = std::thread::spawn(move || handle_connection(stream, s, st));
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

    fn set_hold_broadcasts(&self, hold: bool) {
        let to_flush: Vec<HeldBroadcast> = {
            let mut guard = self.state.lock().unwrap_or_else(PoisonError::into_inner);
            guard.hold_broadcasts = hold;
            if hold {
                Vec::new()
            } else {
                let subs: Vec<_> = guard.subscribers.values().cloned().collect();
                guard
                    .held_frames
                    .drain(..)
                    .map(|env| (subs.clone(), env))
                    .collect()
            }
        };
        for (subs, env) in to_flush {
            for sub in subs {
                let _ = sub.send(CollabWsFrame::Op(env.clone()));
            }
        }
    }

    fn current_seq(&self) -> u64 {
        self.state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .next_seq
    }

    fn ops_received(&self) -> usize {
        self.state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .ops_received
    }

    fn ws_upgrades_received(&self) -> usize {
        self.state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .ws_upgrades_received
    }

    fn register_snapshot_at_seq(&self, revision: ContentHash, seq: u64) {
        let mut guard = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        guard.snapshot_seqs.insert(revision, seq);
    }

    fn truncate_journal_before(&self, min_seq: u64) {
        let mut guard = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        guard.op_log.retain(|env| env.seq >= min_seq);
        guard.journal_min_seq = min_seq;
    }

    fn corrupt_asset(&self, hash: ContentHash) {
        let mut guard = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        guard.corrupt_asset_hash = Some(hash);
    }

    fn broadcast_lag_overflow(&self, message: &str) {
        let subs: Vec<_> = {
            let guard = self.state.lock().unwrap_or_else(PoisonError::into_inner);
            guard.subscribers.values().cloned().collect()
        };
        for sub in subs {
            let _ = sub.send(CollabWsFrame::Error {
                code: codes::COLLAB_RESYNC_REQUIRED.into(),
                message: message.into(),
            });
        }
    }

    fn enable_e2ee_and_revoke(&self) {
        let subs: Vec<_> = {
            let mut guard = self.state.lock().unwrap_or_else(PoisonError::into_inner);
            guard.e2ee_enabled = true;
            guard.subscribers.values().cloned().collect()
        };
        for sub in subs {
            let _ = sub.send(CollabWsFrame::Error {
                code: codes::E2EE_COLLAB_UNSUPPORTED.into(),
                message: E2EE_COLLAB_UNSUPPORTED_MESSAGE.into(),
            });
        }
    }

    fn wait_for_seq(&self, target: u64) -> Fallible {
        let deadline = Instant::now() + Duration::from_secs(5);
        while self.current_seq() < target && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
        if self.current_seq() < target {
            return Err(format!(
                "relay did not reach seq {target} (at {})",
                self.current_seq()
            )
            .into());
        }
        Ok(())
    }
}

impl Drop for ChaosHubRelay {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(handle) = self.accept_handle.take() {
            let _ = handle.join();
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
        base_revision: ContentHash,
        replay_from_seq: u64,
    ) -> CollabJoinReply {
        CollabJoinReply {
            room_id: self.room_id.clone(),
            project: self.project.clone(),
            board: Some(BoardSlug::main()),
            role,
            base_revision,
            seq: self.next_seq,
            replay_from_seq,
            journal_min_seq: self.journal_min_seq,
            id_lease,
            session_id,
            ws_token,
            participants: Vec::new(),
            max_editors: 8,
        }
    }
}

fn handle_connection(mut stream: TcpStream, state: Arc<Mutex<RelayState>>, stop: Arc<AtomicBool>) {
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
    let mut parts = req_line.split_whitespace();
    let (Some(method), Some(target)) = (parts.next(), parts.next()) else {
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

    // WebSocket upgrade (`/collab/ws`)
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
        let mut after_seq = 0u64;
        for pair in query.split('&') {
            if let Some((k, v)) = pair.split_once('=') {
                if k == "session_id" {
                    session_id = v.to_owned();
                } else if k == "after_seq" {
                    after_seq = v.parse().unwrap_or(0);
                }
            }
        }
        let ws_ticket = headers
            .get(COLLAB_WS_TOKEN_HEADER)
            .map(String::as_str)
            .unwrap_or("");
        let (role, expected_ticket, bearer_valid, e2ee, can_replay, jmin, head) = {
            let mut guard = state.lock().unwrap_or_else(PoisonError::into_inner);
            guard.ws_upgrades_received += 1;
            let probe = guard.build_join_reply(
                CollabRole::Viewer,
                String::new(),
                None,
                None,
                guard.room_base_revision,
                after_seq,
            );
            (
                guard.sessions.get(&session_id).copied(),
                guard.session_ws_tokens.get(&session_id).cloned(),
                guard.token_roles.contains_key(&bearer),
                guard.e2ee_enabled,
                probe.can_replay_from(after_seq),
                guard.journal_min_seq,
                guard.next_seq,
            )
        };
        if e2ee {
            write_http_json(
                &mut stream,
                403,
                &ErrorBody::new(
                    codes::E2EE_COLLAB_UNSUPPORTED,
                    E2EE_COLLAB_UNSUPPORTED_MESSAGE,
                )
                .bytes(),
            );
            return;
        }
        if !bearer_valid || expected_ticket.as_deref() != Some(ws_ticket) {
            write_http_json(
                &mut stream,
                401,
                &ErrorBody::new(codes::AUTH_REQUIRED, "invalid WS credentials").bytes(),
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
                        "journal truncated at seq {jmin} (head seq {head}); cannot replay after seq {after_seq}"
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

    // GET /e2ee/policy
    if method == "GET" && path.ends_with("/e2ee/policy") {
        let guard = state.lock().unwrap_or_else(PoisonError::into_inner);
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

    // POST /collab/join
    if method == "POST" && path.ends_with("/collab/join") {
        let mut guard = state.lock().unwrap_or_else(PoisonError::into_inner);
        if guard.e2ee_enabled {
            write_http_json(
                &mut stream,
                403,
                &ErrorBody::new(
                    codes::E2EE_COLLAB_UNSUPPORTED,
                    E2EE_COLLAB_UNSUPPORTED_MESSAGE,
                )
                .bytes(),
            );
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
        let req = serde_json::from_slice::<CollabJoinRequest>(&leftover).unwrap_or_default();
        let (effective_base, replay_from_seq) = match req.base_revision {
            Some(client_base) => match guard.snapshot_seqs.get(&client_base).copied() {
                Some(seq) => (client_base, seq),
                None => {
                    write_http_json(
                        &mut stream,
                        409,
                        &ErrorBody::new(
                            codes::COLLAB_BASE_MISMATCH,
                            "unknown base revision snapshot",
                        )
                        .bytes(),
                    );
                    return;
                }
            },
            None => (guard.room_base_revision, 0),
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
        let reply = guard.build_join_reply(
            role,
            sid,
            lease,
            Some(Token(ws_ticket)),
            effective_base,
            replay_from_seq,
        );
        if let Ok(bytes) = serde_json::to_vec(&reply) {
            write_http_json(&mut stream, 200, &bytes);
        }
        return;
    }

    // PUT /collab/assets/{sha256}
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
                &ErrorBody::new(codes::COLLAB_READ_ONLY, "viewers cannot upload assets").bytes(),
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

    // GET /collab/assets/{sha256}
    if method == "GET"
        && let Some((_, hash_hex)) = path.split_once("/collab/assets/")
    {
        let guard = state.lock().unwrap_or_else(PoisonError::into_inner);
        let found = guard
            .assets
            .iter()
            .find(|(k, _)| k.to_string() == hash_hex)
            .map(|(k, v)| {
                if guard.corrupt_asset_hash == Some(*k) {
                    let mut bad = v.clone();
                    if let Some(first) = bad.first_mut() {
                        *first ^= 0xFF;
                    }
                    bad
                } else {
                    v.clone()
                }
            });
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
                let Ok(msg) = serde_json::from_str::<CollabWsFrame<CollabOpPayload>>(&text) else {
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
                        let (e2ee_refused, recipients) = {
                            let mut guard = state.lock().unwrap_or_else(PoisonError::into_inner);
                            if guard.e2ee_enabled {
                                (true, Vec::new())
                            } else {
                                guard.ops_received += 1;
                                if !guard.seen_client_ops.insert(envelope.client_op_id.clone()) {
                                    (false, Vec::new())
                                } else {
                                    guard.next_seq += 1;
                                    if guard.journal_min_seq == 0 {
                                        guard.journal_min_seq = 1;
                                    }
                                    envelope.seq = guard.next_seq;
                                    guard.op_log.push(envelope.clone());
                                    if guard.hold_broadcasts {
                                        guard.held_frames.push(envelope.clone());
                                        (false, Vec::new())
                                    } else {
                                        (false, guard.subscribers.values().cloned().collect())
                                    }
                                }
                            }
                        };
                        if e2ee_refused {
                            let err: CollabWsFrame<CollabOpPayload> = CollabWsFrame::Error {
                                code: codes::E2EE_COLLAB_UNSUPPORTED.into(),
                                message: E2EE_COLLAB_UNSUPPORTED_MESSAGE.into(),
                            };
                            if let Ok(json) = serde_json::to_string(&err) {
                                let _ = conn.send_text(&json);
                            }
                            continue;
                        }
                        for sub in recipients {
                            let _ = sub.send(CollabWsFrame::Op(envelope.clone()));
                        }
                    }
                    CollabWsFrame::Presence(presence) => {
                        let recipients: Vec<_> = {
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

    let remaining: Vec<_> = {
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

fn test_project_ref() -> Fallible<ProjectRef> {
    let publisher = PublisherSlug::parse("acme").ok_or("invalid publisher slug")?;
    let project = EntryName::parse("chaos-board").ok_or("invalid project slug")?;
    Ok(ProjectRef { publisher, project })
}

fn secret(s: &str) -> Fallible<Secret> {
    Secret::new(s).ok_or_else(|| "invalid test secret".into())
}

/// Paired real `Engine` + `CollabSessionHandle` + `CollabReconciler` simulating
/// a full shipping Desktop client loop.
struct ChaosClient {
    engine: Engine,
    handle: CollabSessionHandle,
    reconciler: CollabReconciler,
}

impl ChaosClient {
    fn connect(
        base_url: &str,
        tok: &str,
        project_ref: ProjectRef,
        engine: Engine,
        base_revision: ContentHash,
        client_name: &str,
    ) -> Fallible<Self> {
        let http = CollabHttpClient::new(base_url, secret(tok)?)?;
        let handle = CollabSessionHandle::connect(
            http,
            project_ref,
            BoardSlug::main(),
            CollabJoinRequest {
                base_revision: Some(base_revision),
                client_name: client_name.into(),
                ..Default::default()
            },
        )?;
        let reconciler = CollabReconciler::from_handle(&handle, &engine);
        Ok(Self {
            engine,
            handle,
            reconciler,
        })
    }

    fn apply_local(&mut self, op: Operation, now_unix: u64) -> Result<Outcome, CollabError> {
        self.reconciler.apply_local_and_broadcast(
            &self.handle,
            &mut self.engine,
            op,
            &[],
            now_unix,
            Evaluators::default(),
        )
    }

    fn apply_local_with_blobs(
        &mut self,
        op: Operation,
        blobs: &[&[u8]],
        now_unix: u64,
    ) -> Result<Outcome, CollabError> {
        self.reconciler.apply_local_and_broadcast(
            &self.handle,
            &mut self.engine,
            op,
            blobs,
            now_unix,
            Evaluators::default(),
        )
    }

    fn apply_disconnected(&mut self, op: Operation, now_unix: u64) -> Result<Outcome, CollabError> {
        self.reconciler.apply_local_disconnected(
            &mut self.engine,
            op,
            Vec::new(),
            now_unix,
            Evaluators::default(),
        )
    }

    fn undo(&mut self, now_unix: u64) -> Result<usize, CollabError> {
        self.reconciler.undo_local_and_broadcast(
            &self.handle,
            &mut self.engine,
            now_unix,
            Evaluators::default(),
        )
    }

    fn redo(&mut self, now_unix: u64) -> Result<usize, CollabError> {
        self.reconciler.redo_local_and_broadcast(
            &self.handle,
            &mut self.engine,
            now_unix,
            Evaluators::default(),
        )
    }

    fn drop_transport(&mut self) {
        self.handle.close_transport();
        self.reconciler.mark_disconnected("simulated network drop");
    }

    fn reconnect(&mut self) -> Result<(), CollabError> {
        let pending = self.reconciler.pending_envelopes();
        self.handle.reconnect_with_pending(&pending)?;
        self.reconciler.mark_reconnected();
        Ok(())
    }

    fn drain_until_synced(&mut self, target_seq: u64) -> Fallible {
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            let outcome = self.reconciler.poll_and_reconcile(
                &self.handle,
                &mut self.engine,
                Evaluators::default(),
            );
            if let Some(conflict) = outcome.conflict_banner {
                return Err(format!("unexpected conflict: {conflict}").into());
            }
            if let Some(resync) = outcome.resync_banner {
                return Err(format!("unexpected resync: {resync}").into());
            }
            if self.reconciler.applied_server_seq() >= target_seq
                && self.reconciler.provisional_count() == 0
                && self.reconciler.sync_state().is_synchronized()
            {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(self.reconciler.applied_server_seq(), target_seq);
        assert_eq!(self.handle.applied_server_seq(), target_seq);
        assert_eq!(self.reconciler.provisional_count(), 0);
        assert_eq!(
            *self.reconciler.sync_state(),
            CollabSyncState::Synced {
                applied_seq: target_seq
            }
        );
        Ok(())
    }

    fn drain_until_conflict_or_resync(&mut self) -> Fallible<Vec<CollabEvent>> {
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut collected = Vec::new();
        while Instant::now() < deadline {
            let _ = self.reconciler.poll_and_reconcile(
                &self.handle,
                &mut self.engine,
                Evaluators::default(),
            );
            collected.extend(self.handle.poll_events());
            if self.reconciler.sync_state().needs_resync() || self.handle.is_resync_required() {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        Ok(collected)
    }

    fn sha256(&self) -> Fallible<ContentHash> {
        Ok(canonical_project_sha256(self.engine.project())?)
    }
}

fn assert_converged(a: &ChaosClient, b: &ChaosClient, expected_seq: u64) -> Fallible {
    assert_eq!(a.reconciler.applied_server_seq(), expected_seq);
    assert_eq!(b.reconciler.applied_server_seq(), expected_seq);
    assert_eq!(a.handle.applied_server_seq(), expected_seq);
    assert_eq!(b.handle.applied_server_seq(), expected_seq);
    assert!(a.reconciler.sync_state().is_synchronized());
    assert!(b.reconciler.sync_state().is_synchronized());
    assert_eq!(a.sha256()?, b.sha256()?);
    Ok(())
}

/// Build a valid asset-bearing `Bundle` from the demo project carrying a
/// genuine binary `PackedAsset` (attached SPICE simulation model payload).
fn build_asset_bearing_bundle(base: &Engine, payload_bytes: Vec<u8>) -> Fallible<bundle::Bundle> {
    let comp = base
        .project()
        .library
        .components
        .first()
        .ok_or("demo project missing component definition")?;
    let root = DefinitionRef {
        kind: DefinitionKind::Component,
        id: comp.id,
        revision: comp.revision,
    };
    let mut fresh = Vec::new();
    for i in 1u128..=64u128 {
        fresh.push(SourceLineageId(
            0xC300_0000_0000_0000_0000_0000_0000_0000u128 + i,
        ));
    }
    let mut plan = export_bundle(
        &base.project().library,
        root,
        LibraryId(0xAB_CD_EF_01),
        "Chaos Shared Parts",
        &fresh,
    )?;
    let asset = PackedAsset {
        hash: bundle::asset_hash(&payload_bytes),
        media_type: "text/plain".into(),
        data: AssetBytes::new(payload_bytes),
    };
    let root_record = plan
        .bundle
        .records
        .iter_mut()
        .find(|r| r.lineage == plan.bundle.root.lineage)
        .ok_or("missing root component record in bundle")?;
    let sparksmith_core::library::Definition::Component(comp_def) = &mut root_record.definition
    else {
        return Err("root record is not a Component".into());
    };
    comp_def
        .sim_models
        .push(sparksmith_core::library::SimModelRef {
            kind: sparksmith_core::library::SimModelKind::Spice,
            asset: asset.hash,
            model_name: "CHAOS_MODEL".into(),
            pin_map: Vec::new(),
        });
    root_record.assets = bundle::named_assets(&root_record.definition)?;
    let mut named = BTreeSet::new();
    for r in &plan.bundle.records {
        named.extend(bundle::named_assets(&r.definition)?);
    }
    let mut assets: Vec<PackedAsset> = plan
        .bundle
        .assets
        .iter()
        .filter(|a| named.contains(&a.hash))
        .cloned()
        .collect();
    assets.push(asset);
    assets.sort_by_key(|a| a.hash);
    plan.bundle.assets = assets;
    validate_bundle(&plan.bundle)?;
    Ok(plan.bundle)
}

#[test]
fn chaos_01_late_join_from_saved_revision_converges_bit_equally() -> Fallible {
    let base = Engine::demo()?;
    let base_hash = canonical_project_sha256(base.project())?;
    let r1 = base.project().instances[0].id;
    let project_ref = test_project_ref()?;

    let mut tokens = HashMap::new();
    tokens.insert("tok-a".into(), CollabRole::Owner);
    tokens.insert("tok-b".into(), CollabRole::Editor);
    let relay = ChaosHubRelay::start(project_ref.clone(), base_hash, tokens, 1_000)?;

    // Alice joins at saved rev 0 and commits 3 edits BEFORE Bob ever joins.
    let mut alice = ChaosClient::connect(
        &relay.base_url,
        "tok-a",
        project_ref.clone(),
        base.fork(),
        base_hash,
        "Alice",
    )?;
    alice.apply_local(
        Operation::Schematic(SchematicCommand::RenameProject {
            name: "Late-Join Rev 1".into(),
        }),
        1000,
    )?;
    alice.apply_local(
        Operation::Layout(LayoutCommand::MoveParts {
            moves: vec![PartMove {
                instance: r1,
                position: [19.0, 11.0],
                rotation_deg: 90.0,
                layer: Layer::Top,
            }],
            copper: None,
        }),
        1001,
    )?;
    alice.apply_local(
        Operation::Schematic(SchematicCommand::PlaceLabel {
            sheet: None,
            name: "I2C_SDA".into(),
            kind: LabelKind::Local,
            position: PointNm::from_mm_f64_rounded([6.0, 10.0])?,
            rotation: Default::default(),
            attach: None,
        }),
        1002,
    )?;
    alice.drain_until_synced(3)?;

    // Bob late-joins from the original saved revision (seq 0 snapshot).
    let mut bob = ChaosClient::connect(
        &relay.base_url,
        "tok-b",
        project_ref,
        base.fork(),
        base_hash,
        "Bob",
    )?;
    assert_eq!(
        bob.reconciler.applied_server_seq(),
        0,
        "late joiner must start at replay_from_seq = 0 before applying replayed ops"
    );
    bob.drain_until_synced(3)?;

    assert_eq!(bob.engine.project().name, "Late-Join Rev 1");
    assert_converged(&alice, &bob, 3)?;
    Ok(())
}

#[test]
fn chaos_02_disconnected_edits_and_reconnect_reconciliation() -> Fallible {
    let base = Engine::demo()?;
    let base_hash = canonical_project_sha256(base.project())?;
    let r1 = base.project().instances[0].id;
    let r2 = base.project().instances[1].id;
    let project_ref = test_project_ref()?;

    let mut tokens = HashMap::new();
    tokens.insert("tok-a".into(), CollabRole::Owner);
    tokens.insert("tok-b".into(), CollabRole::Editor);
    let relay = ChaosHubRelay::start(project_ref.clone(), base_hash, tokens, 1_000)?;

    let mut alice = ChaosClient::connect(
        &relay.base_url,
        "tok-a",
        project_ref.clone(),
        base.fork(),
        base_hash,
        "Alice",
    )?;
    let mut bob = ChaosClient::connect(
        &relay.base_url,
        "tok-b",
        project_ref,
        base.fork(),
        base_hash,
        "Bob",
    )?;

    // Baseline shared edit at seq 1.
    alice.apply_local(
        Operation::Schematic(SchematicCommand::RenameProject {
            name: "Before Disconnect".into(),
        }),
        2000,
    )?;
    alice.drain_until_synced(1)?;
    bob.drain_until_synced(1)?;

    // Bob drops his connection, while Alice commits seq 2 & seq 3 and Bob makes
    // two offline provisional edits anchored at base_seq = 1.
    bob.drop_transport();
    assert!(matches!(
        bob.reconciler.sync_state(),
        CollabSyncState::Disconnected { applied_seq: 1, .. }
    ));

    alice.apply_local(
        Operation::Layout(LayoutCommand::MoveParts {
            moves: vec![PartMove {
                instance: r1,
                position: [14.0, 12.0],
                rotation_deg: 90.0,
                layer: Layer::Top,
            }],
            copper: None,
        }),
        2001,
    )?;
    alice.apply_local(
        Operation::Schematic(SchematicCommand::PlaceLabel {
            sheet: None,
            name: "SPI_MOSI".into(),
            kind: LabelKind::Local,
            position: PointNm::from_mm_f64_rounded([10.0, 16.0])?,
            rotation: Default::default(),
            attach: None,
        }),
        2002,
    )?;
    alice.drain_until_synced(3)?;

    bob.apply_disconnected(
        Operation::Layout(LayoutCommand::MoveParts {
            moves: vec![PartMove {
                instance: r2,
                position: [32.0, 18.0],
                rotation_deg: 180.0,
                layer: Layer::Top,
            }],
            copper: None,
        }),
        2003,
    )?;
    bob.apply_disconnected(
        Operation::Schematic(SchematicCommand::RenameProject {
            name: "Reconciled After Reconnect".into(),
        }),
        2004,
    )?;
    assert_eq!(bob.reconciler.provisional_count(), 2);
    assert_eq!(bob.reconciler.applied_server_seq(), 1);

    // Bob reconnects from after_seq = 1 -> replays seq 2..=3, flushes his 2
    // provisional ops as seq 4..=5, rebases cleanly, and converges bit-equally!
    bob.reconnect()?;
    alice.drain_until_synced(5)?;
    bob.drain_until_synced(5)?;

    assert_eq!(alice.engine.project().name, "Reconciled After Reconnect");
    assert_eq!(
        alice
            .engine
            .project()
            .placement_of(r1)
            .ok_or("R1")?
            .position_mm(),
        [14.0, 12.0]
    );
    assert_eq!(
        alice
            .engine
            .project()
            .placement_of(r2)
            .ok_or("R2")?
            .position_mm(),
        [32.0, 18.0]
    );
    assert_converged(&alice, &bob, 5)?;
    Ok(())
}

#[test]
fn chaos_03_simultaneous_edits_disjoint_same_field_and_unresolvable_conflict() -> Fallible {
    let base = Engine::demo()?;
    let base_hash = canonical_project_sha256(base.project())?;
    let comp = base.project().instances[0].component;
    let sym = base.project().instances[0].representation;
    let phys = base.project().instances[0].physical;
    let r1 = base.project().instances[0].id;
    let r2 = base.project().instances[1].id;
    let project_ref = test_project_ref()?;

    let mut tokens = HashMap::new();
    tokens.insert("tok-a".into(), CollabRole::Owner);
    tokens.insert("tok-b".into(), CollabRole::Editor);
    let relay = ChaosHubRelay::start(project_ref.clone(), base_hash, tokens, 1_000)?;

    let mut alice = ChaosClient::connect(
        &relay.base_url,
        "tok-a",
        project_ref.clone(),
        base.fork(),
        base_hash,
        "Alice",
    )?;
    let mut bob = ChaosClient::connect(
        &relay.base_url,
        "tok-b",
        project_ref,
        base.fork(),
        base_hash,
        "Bob",
    )?;

    // Hold relay broadcasts so BOTH clients execute provisional ops concurrently
    // before receiving any server confirmations!
    relay.set_hold_broadcasts(true);

    // Part A: Simultaneous edits to DIFFERENT fields / parts (leased IDs + disjoint moves).
    let out_a_place = alice.apply_local(
        Operation::Instance(InstanceCommand::Place(NewInstance {
            sheet: None,
            component: ComponentRef::new(comp.id, Revision::FIRST),
            designator: Some("R10".into()),
            properties: Vec::new(),
            representation: Some(sym),
            unit: Some(UnitId(1)),
            position: Some(PointNm::from_mm_f64_rounded([30.0, 10.0])?),
            physical: phys,
        })),
        3000,
    )?;
    let Outcome::InstancePlaced {
        instance: r10_id, ..
    } = out_a_place
    else {
        return Err("expected InstancePlaced for R10".into());
    };
    alice.apply_local(
        Operation::Layout(LayoutCommand::MoveParts {
            moves: vec![PartMove {
                instance: r1,
                position: [18.0, 12.0],
                rotation_deg: 90.0,
                layer: Layer::Top,
            }],
            copper: None,
        }),
        3001,
    )?;
    // Part B: Simultaneous edits to the EXACT SAME fields (project name & R1 pose).
    alice.apply_local(
        Operation::Schematic(SchematicCommand::RenameProject {
            name: "Alpha Concurrent".into(),
        }),
        3002,
    )?;
    relay.wait_for_seq(3)?;

    bob.apply_local(
        Operation::Instance(InstanceCommand::Place(NewInstance {
            sheet: None,
            component: ComponentRef::new(comp.id, Revision::FIRST),
            designator: Some("R20".into()),
            properties: Vec::new(),
            representation: Some(sym),
            unit: Some(UnitId(1)),
            position: Some(PointNm::from_mm_f64_rounded([44.0, -10.0])?),
            physical: phys,
        })),
        3003,
    )?;
    bob.apply_local(
        Operation::Layout(LayoutCommand::MoveParts {
            moves: vec![PartMove {
                instance: r2,
                position: [36.0, 20.0],
                rotation_deg: 180.0,
                layer: Layer::Top,
            }],
            copper: None,
        }),
        3004,
    )?;
    bob.apply_local(
        Operation::Schematic(SchematicCommand::RenameProject {
            name: "Beta Concurrent".into(),
        }),
        3005,
    )?;
    bob.apply_local(
        Operation::Layout(LayoutCommand::MoveParts {
            moves: vec![PartMove {
                instance: r1,
                position: [26.0, 22.0],
                rotation_deg: 270.0,
                layer: Layer::Top,
            }],
            copper: None,
        }),
        3006,
    )?;
    relay.wait_for_seq(7)?;

    assert_eq!(alice.reconciler.provisional_count(), 3);
    assert_eq!(bob.reconciler.provisional_count(), 4);
    assert!(matches!(
        bob.reconciler.sync_state(),
        CollabSyncState::Provisional {
            applied_seq: 0,
            pending: 4
        }
    ));

    // Release all 7 server-ordered envelopes simultaneously!
    relay.set_hold_broadcasts(false);
    alice.drain_until_synced(7)?;
    bob.drain_until_synced(7)?;

    // Deterministic total server order: Beta's later Rename & R1 move win, AND
    // both R10, R20, and R2 move survive identically on both engines!
    assert_eq!(alice.engine.project().name, "Beta Concurrent");
    assert_eq!(
        alice
            .engine
            .project()
            .placement_of(r1)
            .ok_or("R1")?
            .position_mm(),
        [26.0, 22.0]
    );
    assert_eq!(
        alice
            .engine
            .project()
            .placement_of(r2)
            .ok_or("R2")?
            .position_mm(),
        [36.0, 20.0]
    );
    assert_converged(&alice, &bob, 7)?;

    // Part C: Unresolvable conflict (Alice deletes unwired R10 while Bob concurrently moves R10).
    // Neither client may silently present as synchronized!
    relay.set_hold_broadcasts(true);
    alice.apply_local(
        Operation::Instance(InstanceCommand::Remove { instance: r10_id }),
        3010,
    )?;
    relay.wait_for_seq(8)?;
    bob.apply_local(
        Operation::Instance(InstanceCommand::SetDesignator {
            instance: r10_id,
            designator: "R10_CONFLICT".into(),
        }),
        3011,
    )?;
    relay.wait_for_seq(9)?;
    relay.set_hold_broadcasts(false);

    let events_a = alice.drain_until_conflict_or_resync()?;
    let events_b = bob.drain_until_conflict_or_resync()?;

    // Both Alice (failed remote MoveParts on deleted R1 at seq 9) and Bob
    // (failed provisional rebase of MoveParts on deleted R1 at seq 8) MUST be
    // in explicit Conflict state and MUST refuse further outbound ops!
    assert!(alice.reconciler.sync_state().is_conflict());
    assert!(bob.reconciler.sync_state().is_conflict());
    assert!(!alice.reconciler.sync_state().is_synchronized());
    assert!(!bob.reconciler.sync_state().is_synchronized());
    assert_eq!(
        alice.reconciler.applied_server_seq(),
        8,
        "Alice must NOT advance applied_server_seq past failed seq 9"
    );
    assert!(
        events_a
            .iter()
            .any(|e| matches!(e, CollabEvent::Conflict { .. }))
    );
    assert!(
        events_b
            .iter()
            .any(|e| matches!(e, CollabEvent::Conflict { .. }))
    );
    assert!(
        alice
            .apply_local(
                Operation::Schematic(SchematicCommand::RenameProject {
                    name: "Blocked After Conflict".into(),
                }),
                3012,
            )
            .is_err_and(|e| e.needs_resync())
    );
    assert!(
        bob.apply_local(
            Operation::Schematic(SchematicCommand::RenameProject {
                name: "Blocked After Conflict".into(),
            }),
            3013,
        )
        .is_err_and(|e| e.needs_resync())
    );
    Ok(())
}

#[test]
fn chaos_04_peer_undo_and_redo_across_two_live_clients() -> Fallible {
    let base = Engine::demo()?;
    let base_hash = canonical_project_sha256(base.project())?;
    let r1 = base.project().instances[0].id;
    let r2 = base.project().instances[1].id;
    let orig_r1 = base
        .project()
        .placement_of(r1)
        .ok_or("orig R1")?
        .position_mm();
    let orig_r2 = base
        .project()
        .placement_of(r2)
        .ok_or("orig R2")?
        .position_mm();
    let project_ref = test_project_ref()?;

    let mut tokens = HashMap::new();
    tokens.insert("tok-a".into(), CollabRole::Owner);
    tokens.insert("tok-b".into(), CollabRole::Editor);
    let relay = ChaosHubRelay::start(project_ref.clone(), base_hash, tokens, 1_000)?;

    let mut alice = ChaosClient::connect(
        &relay.base_url,
        "tok-a",
        project_ref.clone(),
        base.fork(),
        base_hash,
        "Alice",
    )?;
    let mut bob = ChaosClient::connect(
        &relay.base_url,
        "tok-b",
        project_ref,
        base.fork(),
        base_hash,
        "Bob",
    )?;

    // Interleaved edits from Alice and Bob.
    alice.apply_local(
        Operation::Layout(LayoutCommand::MoveParts {
            moves: vec![PartMove {
                instance: r1,
                position: [22.0, 14.0],
                rotation_deg: 90.0,
                layer: Layer::Top,
            }],
            copper: None,
        }),
        4000,
    )?;
    bob.apply_local(
        Operation::Layout(LayoutCommand::MoveParts {
            moves: vec![PartMove {
                instance: r2,
                position: [38.0, 18.0],
                rotation_deg: 180.0,
                layer: Layer::Top,
            }],
            copper: None,
        }),
        4001,
    )?;
    alice.apply_local(
        Operation::Schematic(SchematicCommand::PlaceLabel {
            sheet: None,
            name: "ALICE_NET".into(),
            kind: LabelKind::Local,
            position: PointNm::from_mm_f64_rounded([6.0, 12.0])?,
            rotation: Default::default(),
            attach: None,
        }),
        4002,
    )?;
    bob.apply_local(
        Operation::Schematic(SchematicCommand::PlaceLabel {
            sheet: None,
            name: "BOB_NET".into(),
            kind: LabelKind::Local,
            position: PointNm::from_mm_f64_rounded([14.0, 12.0])?,
            rotation: Default::default(),
            attach: None,
        }),
        4003,
    )?;
    alice.drain_until_synced(4)?;
    bob.drain_until_synced(4)?;
    assert_converged(&alice, &bob, 4)?;

    // 1. Alice undoes her label -> ALICE_NET removed, BOB_NET & R2 preserved!
    assert_eq!(alice.undo(4004)?, 1);
    alice.drain_until_synced(5)?;
    bob.drain_until_synced(5)?;
    assert!(
        !bob.engine
            .project()
            .labels
            .iter()
            .any(|l| l.name == "ALICE_NET")
    );
    assert!(
        bob.engine
            .project()
            .labels
            .iter()
            .any(|l| l.name == "BOB_NET")
    );
    assert_converged(&alice, &bob, 5)?;

    // 2. Alice undoes her R1 move -> R1 back to original, Bob's R2 preserved!
    assert_eq!(alice.undo(4005)?, 1);
    alice.drain_until_synced(6)?;
    bob.drain_until_synced(6)?;
    assert_eq!(
        bob.engine
            .project()
            .placement_of(r1)
            .ok_or("R1")?
            .position_mm(),
        orig_r1
    );
    assert_eq!(
        bob.engine
            .project()
            .placement_of(r2)
            .ok_or("R2")?
            .position_mm(),
        [38.0, 18.0]
    );
    assert_converged(&alice, &bob, 6)?;

    // 3. Alice redoes her R1 move -> R1 back to [22, 14], Bob's R2 preserved!
    assert_eq!(alice.redo(4006)?, 1);
    alice.drain_until_synced(7)?;
    bob.drain_until_synced(7)?;
    assert_eq!(
        bob.engine
            .project()
            .placement_of(r1)
            .ok_or("R1")?
            .position_mm(),
        [22.0, 14.0]
    );
    assert_eq!(
        bob.engine
            .project()
            .placement_of(r2)
            .ok_or("R2")?
            .position_mm(),
        [38.0, 18.0]
    );
    assert_converged(&alice, &bob, 7)?;

    // 4. Bob undoes his label and R2 move -> R2 back to original, Alice's R1 preserved!
    assert_eq!(bob.undo(4007)?, 1);
    assert_eq!(bob.undo(4008)?, 1);
    alice.drain_until_synced(9)?;
    bob.drain_until_synced(9)?;
    assert_eq!(
        alice
            .engine
            .project()
            .placement_of(r1)
            .ok_or("R1")?
            .position_mm(),
        [22.0, 14.0]
    );
    assert_eq!(
        alice
            .engine
            .project()
            .placement_of(r2)
            .ok_or("R2")?
            .position_mm(),
        orig_r2
    );
    assert_converged(&alice, &bob, 9)?;
    Ok(())
}

#[test]
fn chaos_05_asset_bearing_operation_propagation_and_cas_integrity() -> Fallible {
    let base = Engine::demo()?;
    let base_hash = canonical_project_sha256(base.project())?;
    let project_ref = test_project_ref()?;

    let mut tokens = HashMap::new();
    tokens.insert("tok-a".into(), CollabRole::Owner);
    tokens.insert("tok-b".into(), CollabRole::Editor);
    tokens.insert("tok-c".into(), CollabRole::Editor);
    let relay = ChaosHubRelay::start(project_ref.clone(), base_hash, tokens, 1_000)?;

    let mut alice = ChaosClient::connect(
        &relay.base_url,
        "tok-a",
        project_ref.clone(),
        base.fork(),
        base_hash,
        "Alice",
    )?;
    let mut bob = ChaosClient::connect(
        &relay.base_url,
        "tok-b",
        project_ref.clone(),
        base.fork(),
        base_hash,
        "Bob",
    )?;

    let payload_bytes = b"%PDF-1.7\nSPARKSMITH-CAS-ASSET-BINARY-PAYLOAD-C3\n".to_vec();
    let expected_asset_hash = bytes_hash(&payload_bytes);
    let bundle = build_asset_bearing_bundle(&base, payload_bytes.clone())?;

    // Alice submits the asset-bearing `LibraryCommand::Import` through the
    // unified `CollabReconciler` path: auto-extracts & pre-uploads CAS asset
    // BEFORE broadcasting the op!
    alice.apply_local(
        Operation::Library(LibraryCommand::Import {
            bundle: Box::new(bundle),
        }),
        5000,
    )?;
    alice.drain_until_synced(1)?;
    bob.drain_until_synced(1)?;

    // Bob verified and downloaded the CAS blob AND applied the import cleanly.
    assert_eq!(
        bob.handle.download_and_verify_asset(expected_asset_hash)?,
        payload_bytes
    );
    assert!(
        bob.engine
            .project()
            .library
            .assets
            .iter()
            .any(|a| a.hash == expected_asset_hash)
    );
    assert_converged(&alice, &bob, 1)?;

    // Also test explicit extra CAS blob attachment on a schematic op.
    let step_blob = b"ISO-10303-21;STEP-MODEL-BYTES-C3;END-ISO-10303-21;";
    let step_hash = bytes_hash(step_blob);
    alice.apply_local_with_blobs(
        Operation::Schematic(SchematicCommand::RenameProject {
            name: "With Attached STEP CAS".into(),
        }),
        &[step_blob.as_slice()],
        5001,
    )?;
    alice.drain_until_synced(2)?;
    bob.drain_until_synced(2)?;
    assert_eq!(bob.handle.download_and_verify_asset(step_hash)?, step_blob);
    assert_converged(&alice, &bob, 2)?;

    // Tampered CAS asset on relay -> late joiner Carol MUST fail closed on
    // SHA-256 verification and MUST NOT advance applied_server_seq!
    relay.corrupt_asset(expected_asset_hash);
    let mut carol = ChaosClient::connect(
        &relay.base_url,
        "tok-c",
        project_ref,
        base.fork(),
        base_hash,
        "Carol",
    )?;
    let _ = carol.drain_until_conflict_or_resync()?;
    assert!(carol.reconciler.sync_state().needs_resync());
    assert!(carol.handle.is_resync_required());
    assert_eq!(
        carol.reconciler.applied_server_seq(),
        0,
        "corrupted CAS asset must halt fail-closed without advancing applied_server_seq"
    );
    Ok(())
}

#[test]
fn chaos_06_read_only_viewer_enforcement_and_live_convergence() -> Fallible {
    let base = Engine::demo()?;
    let base_hash = canonical_project_sha256(base.project())?;
    let project_ref = test_project_ref()?;

    let mut tokens = HashMap::new();
    tokens.insert("tok-a".into(), CollabRole::Owner);
    tokens.insert("tok-v".into(), CollabRole::Viewer);
    let relay = ChaosHubRelay::start(project_ref.clone(), base_hash, tokens, 1_000)?;

    let mut alice = ChaosClient::connect(
        &relay.base_url,
        "tok-a",
        project_ref.clone(),
        base.fork(),
        base_hash,
        "Alice",
    )?;
    let mut viewer = ChaosClient::connect(
        &relay.base_url,
        "tok-v",
        project_ref.clone(),
        base.fork(),
        base_hash,
        "Carol-Viewer",
    )?;
    assert_eq!(viewer.reconciler.role(), CollabRole::Viewer);
    assert_eq!(viewer.handle.id_lease(), None);

    // Presence broadcast from Alice reaches Viewer cleanly.
    alice.handle.send_presence(CollabPresence {
        display_name: "Alice".into(),
        workspace: Some("layout".into()),
        cursor_nm: Some([12_000_000, 8_000_000]),
        ..Default::default()
    })?;
    let p_deadline = Instant::now() + Duration::from_secs(3);
    let mut saw_presence = false;
    while !saw_presence && Instant::now() < p_deadline {
        for ev in viewer.handle.poll_events() {
            if matches!(ev, CollabEvent::PresenceUpdated(p) if p.display_name == "Alice") {
                saw_presence = true;
            }
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(saw_presence, "viewer must receive live peer presence");

    // Alice edits -> Viewer receives & converges bit-equally.
    alice.apply_local(
        Operation::Schematic(SchematicCommand::RenameProject {
            name: "Authoritative Editor Title".into(),
        }),
        6000,
    )?;
    alice.drain_until_synced(1)?;
    viewer.drain_until_synced(1)?;
    assert_converged(&alice, &viewer, 1)?;

    // Viewer attempts local op, undo, redo, and CAS upload -> ALL blocked with ReadOnly.
    assert!(
        viewer
            .apply_local(
                Operation::Schematic(SchematicCommand::RenameProject {
                    name: "Viewer Hijack".into(),
                }),
                6001,
            )
            .is_err_and(|e| e.is_read_only())
    );
    assert!(viewer.undo(6002).is_err_and(|e| e.is_read_only()));
    assert!(viewer.redo(6003).is_err_and(|e| e.is_read_only()));
    let blob = b"viewer-forbidden-blob".to_vec();
    assert!(
        viewer
            .handle
            .upload_assets_if_needed(&[(bytes_hash(&blob), blob)])
            .is_err_and(|e| e.is_read_only())
    );
    assert_eq!(viewer.engine.project().name, "Authoritative Editor Title");
    assert_eq!(relay.current_seq(), 1);

    // Server-side enforcement: forged raw op frame from a viewer WebSocket is
    // rejected with `collab.read_only` without advancing seq!
    let raw_http = CollabHttpClient::new(&relay.base_url, secret("tok-v")?)?;
    let raw_reply = raw_http.join_board_room(
        &project_ref,
        &BoardSlug::main(),
        &CollabJoinRequest {
            base_revision: Some(base_hash),
            client_name: "RawViewer".into(),
            ..Default::default()
        },
    )?;
    let ws_ticket = raw_reply
        .ws_token
        .as_ref()
        .map(|t| t.0.as_str())
        .ok_or("missing viewer ws_token")?;
    let ws_base = relay
        .base_url
        .strip_prefix("http://")
        .ok_or("expected http relay url")?;
    let ws_url = format!(
        "ws://{ws_base}/v1/projects/{}/{}/boards/main/collab/ws?room_id={}&session_id={}&after_seq=1",
        project_ref.publisher.as_str(),
        project_ref.project.as_str(),
        raw_reply.room_id,
        raw_reply.session_id
    );
    let mut raw_ws = WsConnection::connect(
        &ws_url,
        &[
            ("Authorization", "Bearer tok-v"),
            (COLLAB_WS_TOKEN_HEADER, ws_ticket),
        ],
        Duration::from_secs(5),
    )?;
    let forged = CollabWsFrame::Op(CollabOpEnvelope {
        room_id: raw_reply.room_id,
        seq: 0,
        client_op_id: "forged-viewer-op".into(),
        actor: raw_reply.session_id,
        base_revision: base_hash,
        sent_at: 6004,
        payload: CollabOpPayload {
            operation: Operation::Schematic(SchematicCommand::RenameProject {
                name: "Forged Bypass".into(),
            }),
            id_lease: None,
            assets: Vec::new(),
            published_drafts: None,
        },
        e2ee_epoch: None,
        ciphertext_b64: None,
    });
    raw_ws.send_text(&serde_json::to_string(&forged)?)?;
    raw_ws.set_read_timeout(Some(Duration::from_secs(2)))?;
    let reply_msg = raw_ws.read_message()?;
    let WsMessage::Text(reply_text) = reply_msg else {
        return Err(format!("expected text error frame, got {reply_msg:?}").into());
    };
    let reply_frame: CollabWsFrame<CollabOpPayload> = serde_json::from_str(&reply_text)?;
    assert!(matches!(
        reply_frame,
        CollabWsFrame::Error { ref code, .. } if code == codes::COLLAB_READ_ONLY
    ));
    assert_eq!(relay.current_seq(), 1);
    raw_ws.close();
    Ok(())
}

#[test]
fn chaos_07_journal_truncation_broadcast_lag_and_snapshot_resync_recovery() -> Fallible {
    let base = Engine::demo()?;
    let base_hash = canonical_project_sha256(base.project())?;
    let project_ref = test_project_ref()?;

    let mut tokens = HashMap::new();
    tokens.insert("tok-a".into(), CollabRole::Owner);
    tokens.insert("tok-b".into(), CollabRole::Editor);
    let relay = ChaosHubRelay::start(project_ref.clone(), base_hash, tokens, 1_000)?;

    let mut alice = ChaosClient::connect(
        &relay.base_url,
        "tok-a",
        project_ref.clone(),
        base.fork(),
        base_hash,
        "Alice",
    )?;
    let mut bob = ChaosClient::connect(
        &relay.base_url,
        "tok-b",
        project_ref.clone(),
        base.fork(),
        base_hash,
        "Bob",
    )?;

    // Commit seq 1..=2 while both connected.
    for i in 1..=2u64 {
        alice.apply_local(
            Operation::Schematic(SchematicCommand::RenameProject {
                name: format!("Step {i}"),
            }),
            7000 + i,
        )?;
    }
    alice.drain_until_synced(2)?;
    bob.drain_until_synced(2)?;

    // Part A: Broadcast lag overflow (`COLLAB_RESYNC_REQUIRED`) -> fail-closed pause.
    bob.drop_transport();
    alice.apply_local(
        Operation::Schematic(SchematicCommand::RenameProject {
            name: "Step 3".into(),
        }),
        7003,
    )?;
    alice.apply_local(
        Operation::Schematic(SchematicCommand::RenameProject {
            name: "Step 4".into(),
        }),
        7004,
    )?;
    alice.drain_until_synced(4)?;

    // Truncate journal so seq 1..=3 are evicted (`journal_min_seq = 4 > bob.applied_seq(2) + 1`).
    relay.truncate_journal_before(4);

    // Bob's reconnect from after_seq = 2 hits WS 409 `collab.resync_required` and pauses fail-closed!
    let rec_err = bob.reconnect();
    assert!(rec_err.is_err_and(|e| e.is_resync_required()));
    assert!(bob.handle.is_resync_required());
    assert!(bob.handle.is_disconnected());
    assert_eq!(bob.reconciler.applied_server_seq(), 2);

    // Late join from rev 0 also fails closed on `CollabJoinReply::can_replay_from` BEFORE WS upgrade!
    let upgrades_before = relay.ws_upgrades_received();
    let late_err = ChaosClient::connect(
        &relay.base_url,
        "tok-b",
        project_ref.clone(),
        base.fork(),
        base_hash,
        "Bob-Late",
    );
    assert!(late_err.is_err());
    assert_eq!(
        relay.ws_upgrades_received(),
        upgrades_before,
        "must fail closed on CollabJoinReply::can_replay_from before WS upgrade"
    );

    // Part B: Mid-session broadcast lag overflow frame pauses an active client fail-closed.
    let mut lagged_room = CollabRoomClient::connect(
        CollabHttpClient::new(&relay.base_url, secret("tok-b")?)?,
        project_ref.clone(),
        alice.engine.fork(),
        {
            let snap_hash = alice.sha256()?;
            relay.register_snapshot_at_seq(snap_hash, 4);
            CollabJoinRequest {
                base_revision: Some(snap_hash),
                client_name: "LagClient".into(),
                ..Default::default()
            }
        },
    )?;
    relay.broadcast_lag_overflow("broadcast subscriber lagged 128 frames behind room journal");
    let lag_events = lagged_room.poll_incoming(Duration::from_millis(300))?;
    assert!(lagged_room.is_resync_required());
    assert!(lagged_room.is_closed());
    assert!(
        lag_events
            .iter()
            .any(|e| matches!(e, CollabEvent::ResyncRequired { .. }))
    );

    // Part C: Clean snapshot resync recovery!
    // Alice was also hit by broadcast_lag_overflow; both Alice and Bob resync
    // from the verified seq-4 snapshot, rejoin cleanly, commit seq 5, and
    // converge bit-equally!
    let snap_engine = alice.engine.fork();
    let snap_hash = canonical_project_sha256(snap_engine.project())?;
    relay.register_snapshot_at_seq(snap_hash, 4);

    let mut alice_recovered = ChaosClient::connect(
        &relay.base_url,
        "tok-a",
        project_ref.clone(),
        snap_engine.fork(),
        snap_hash,
        "Alice-Recovered",
    )?;
    let mut bob_recovered = ChaosClient::connect(
        &relay.base_url,
        "tok-b",
        project_ref.clone(),
        snap_engine.fork(),
        snap_hash,
        "Bob-Recovered",
    )?;
    assert_eq!(alice_recovered.reconciler.applied_server_seq(), 4);
    assert_eq!(bob_recovered.reconciler.applied_server_seq(), 4);

    // Also prove CollabRoomClient::reset_from_snapshot recovers cleanly!
    lagged_room.reset_from_snapshot(
        snap_engine,
        CollabJoinRequest {
            base_revision: Some(snap_hash),
            client_name: "LagClient-Recovered".into(),
            ..Default::default()
        },
    )?;
    assert!(!lagged_room.is_resync_required());
    assert_eq!(lagged_room.applied_server_seq(), 4);

    alice_recovered.apply_local(
        Operation::Schematic(SchematicCommand::RenameProject {
            name: "Converged After Snapshot Resync".into(),
        }),
        7010,
    )?;
    alice_recovered.drain_until_synced(5)?;
    bob_recovered.drain_until_synced(5)?;
    let _ = lagged_room.poll_incoming(Duration::from_millis(300))?;

    assert_eq!(
        bob_recovered.engine.project().name,
        "Converged After Snapshot Resync"
    );
    assert_eq!(lagged_room.applied_server_seq(), 5);
    assert_eq!(
        lagged_room.session().canonical_project_sha256()?,
        alice_recovered.sha256()?
    );
    assert_converged(&alice_recovered, &bob_recovered, 5)?;
    lagged_room.disconnect();
    Ok(())
}

#[test]
fn chaos_08_automated_batch_edits_and_e2ee_refusal_intact() -> Fallible {
    let base = Engine::demo()?;
    let base_hash = canonical_project_sha256(base.project())?;
    let r1 = base.project().instances[0].id;
    let project_ref = test_project_ref()?;

    let mut tokens = HashMap::new();
    tokens.insert("tok-a".into(), CollabRole::Owner);
    tokens.insert("tok-b".into(), CollabRole::Editor);
    let relay = ChaosHubRelay::start(project_ref.clone(), base_hash, tokens, 1_000)?;

    let mut alice = ChaosClient::connect(
        &relay.base_url,
        "tok-a",
        project_ref.clone(),
        base.fork(),
        base_hash,
        "Alice",
    )?;
    let mut bob = ChaosClient::connect(
        &relay.base_url,
        "tok-b",
        project_ref.clone(),
        base.fork(),
        base_hash,
        "Bob",
    )?;

    // Automated/AI batch routed through `apply_automated_batch` -> converges bit-equally.
    alice.reconciler.apply_automated_batch(
        &alice.handle,
        &mut alice.engine,
        vec![
            Operation::Schematic(SchematicCommand::RenameProject {
                name: "AI Assisted Board".into(),
            }),
            Operation::Layout(LayoutCommand::MoveParts {
                moves: vec![PartMove {
                    instance: r1,
                    position: [15.0, 15.0],
                    rotation_deg: 0.0,
                    layer: Layer::Top,
                }],
                copper: None,
            }),
        ],
        8000,
        Evaluators::default(),
    )?;
    alice.drain_until_synced(2)?;
    bob.drain_until_synced(2)?;
    assert_converged(&alice, &bob, 2)?;

    // Mid-session E2EE enablement revokes both rooms fail-closed and blocks all subsequent ops.
    relay.enable_e2ee_and_revoke();
    let deadline = Instant::now() + Duration::from_secs(3);
    while (!alice.handle.is_e2ee_revoked() || !bob.handle.is_e2ee_revoked())
        && Instant::now() < deadline
    {
        let _ = alice.handle.poll_events();
        let _ = bob.handle.poll_events();
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(alice.handle.is_e2ee_revoked());
    assert!(bob.handle.is_e2ee_revoked());

    let ops_before = relay.ops_received();
    assert!(
        alice
            .apply_local(
                Operation::Schematic(SchematicCommand::RenameProject {
                    name: "Must Not Leak".into(),
                }),
                8001,
            )
            .is_err_and(|e| e.is_e2ee_unsupported())
    );
    // New joins must also be refused fail-closed.
    let join_err = ChaosClient::connect(
        &relay.base_url,
        "tok-a",
        project_ref,
        base.fork(),
        base_hash,
        "Alice-Rejoin",
    );
    assert!(join_err.is_err());
    std::thread::sleep(Duration::from_millis(50));
    assert_eq!(relay.ops_received(), ops_before);
    Ok(())
}
