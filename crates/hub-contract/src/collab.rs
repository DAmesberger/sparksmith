//! Paid-tier per-board cooperative editing (contract 1.12): room join,
//! WebSocket op envelopes, live presence, disjoint local ID leases, and
//! content-addressed binary assets scoped to
//! `{publisher}/{project}/boards/{board}`.
//!
//! Participant permissions use [`CollabRole`], kept strictly separate from
//! site moderation [`crate::account::Role`].
use crate::account::Token;
use crate::ids::{BoardSlug, ContentHash};
use crate::project::ProjectRef;
use serde::{Deserialize, Serialize};

/// Canonical HTTP header carrying the short-lived room WebSocket token issued
/// by [`CollabJoinReply::ws_token`] on `GET .../collab/ws` upgrades (1.14).
///
/// Clients keep the account session token (when present) in `Authorization`
/// and send the room-scoped WebSocket credential in this dedicated header.
pub const COLLAB_WS_TOKEN_HEADER: &str = "x-sparksmith-ws-token";

/// A participant's permissions in a cooperative editing room (1.7).
/// Distinct from moderation [`crate::account::Role`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CollabRole {
    /// Read-only participant: receives ops and presence, cannot edit or upload assets.
    #[default]
    Viewer,
    /// May edit the project, lease IDs, and upload CAS assets.
    Editor,
    /// Project owner with full room control.
    Owner,
}

impl CollabRole {
    /// Whether this role may submit editing operations and upload assets.
    pub fn can_edit(self) -> bool {
        matches!(self, Self::Owner | Self::Editor)
    }
}

/// A disjoint half-open range `[start, end)` of local numeric IDs leased to
/// one editor so concurrent creations never collide (1.7).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct IdLease {
    pub start: u64,
    pub end: u64,
}

impl IdLease {
    pub fn is_empty(self) -> bool {
        self.start >= self.end
    }

    pub fn len(self) -> u64 {
        self.end.saturating_sub(self.start)
    }
}

/// `POST /v1/projects/{publisher}/{project}/boards/{board}/collab/join`: request
/// to open or join a board's cooperative editing room (1.12).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CollabJoinRequest {
    /// The project revision SHA-256 the client holds, if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base_revision: Option<ContentHash>,
    /// Optional explicit room identifier carried from a Co-op invite link so
    /// the Hub can verify the caller joins the intended room (`APP-P0-3`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub room_id: Option<String>,
    /// Optional guest or collaborator invite token.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub invite_token: Option<Token>,
    /// Human-readable client label (for example the machine name).
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub client_name: String,
}

/// `POST /v1/projects/{publisher}/{project}/boards/{board}/collab/join` reply (1.15).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CollabJoinReply {
    /// Opaque room identifier assigned by the server.
    pub room_id: String,
    pub project: ProjectRef,
    /// Explicit board slug inside the project (required; never implicitly defaulted).
    pub board: BoardSlug,
    pub role: CollabRole,
    /// Base project revision SHA-256 the room is anchored on.
    pub base_revision: ContentHash,
    /// Latest committed operation sequence number in this room.
    #[serde(default)]
    pub seq: u64,
    /// Required sequence cursor corresponding to the client's verified
    /// `base_revision` snapshot (`0` when joining on the room's `base_revision`
    /// so ops `1..=seq` replay cleanly; contract 1.15).
    pub replay_from_seq: u64,
    /// Required lowest committed operation sequence still retained in the room
    /// journal (`0` when `seq == 0`, `1` when untruncated, `> 1` after eviction;
    /// contract 1.15).
    pub journal_min_seq: u64,
    /// Disjoint local ID lease for editors and owners; `None` for viewers.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id_lease: Option<IdLease>,
    /// Unique identifier for this participant's session in the room.
    pub session_id: String,
    /// Optional short-lived WebSocket session token (redacted in `Debug`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ws_token: Option<Token>,
    /// Currently connected participants.
    #[serde(default)]
    pub participants: Vec<CollabPresence>,
    /// Maximum concurrent editors allowed in this room by the owner's plan.
    #[serde(default)]
    pub max_editors: u32,
}

impl CollabJoinReply {
    /// Single-source-of-truth check for whether this room's retained journal
    /// can losslessly replay every operation strictly after `applied_seq` up to
    /// `self.seq` (contract 1.15).
    ///
    /// Returns `false` when `applied_seq` is ahead of `self.seq` or when
    /// journal eviction dropped `applied_seq + 1` (requiring a fresh snapshot
    /// resync via [`crate::status::codes::COLLAB_RESYNC_REQUIRED`]).
    pub fn can_replay_from(&self, applied_seq: u64) -> bool {
        applied_seq <= self.seq
            && (applied_seq == self.seq
                || (self.journal_min_seq > 0
                    && self.journal_min_seq <= applied_seq.saturating_add(1)))
    }
}

/// One cooperative editing operation envelope exchanged over
/// `GET /v1/projects/{publisher}/{project}/boards/{board}/collab/ws` (1.12).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CollabOpEnvelope<P = serde_json::Value> {
    pub room_id: String,
    /// Server-assigned monotonic sequence number (`0` when submitted by a client).
    #[serde(default)]
    pub seq: u64,
    /// Client-generated idempotency identifier for deduplicating echoed ops.
    pub client_op_id: String,
    /// Session identifier of the participant who authored the operation.
    pub actor: String,
    /// Base revision SHA-256 the operation targets.
    pub base_revision: ContentHash,
    /// Timestamp in seconds since the Unix epoch.
    #[serde(default)]
    pub sent_at: u64,
    /// Encoded operation payload (empty/null when `ciphertext_b64` carries an
    /// E2EE frame).
    pub payload: P,
    /// E2EE key epoch when this operation frame is end-to-end encrypted (1.9).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub e2ee_epoch: Option<u32>,
    /// Opaque base64 AES-256-GCM ciphertext relayed by Hub without reading
    /// plaintext (1.9).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ciphertext_b64: Option<String>,
}

/// Live presence state of one participant in a cooperative editing room (1.7).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CollabPresence {
    pub session_id: String,
    #[serde(default)]
    pub display_name: String,
    #[serde(default)]
    pub role: CollabRole,
    /// Active workspace name (e.g. `"schematic"`, `"layout"`, `"3d"`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace: Option<String>,
    /// Cursor position in integer nanometres `[x_nm, y_nm]`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cursor_nm: Option<[i64; 2]>,
    /// Selected item identifiers, if shared.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub selection: Vec<String>,
    /// Seconds since the Unix epoch when this presence was updated.
    #[serde(default)]
    pub updated_at: u64,
    /// E2EE key epoch when cursor/selection presence is end-to-end encrypted (1.9).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub e2ee_epoch: Option<u32>,
    /// Opaque base64 AES-256-GCM encrypted presence payload relayed by Hub
    /// without reading plaintext (1.9).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ciphertext_b64: Option<String>,
}

/// Receipt returned when storing a content-addressed binary asset via
/// `PUT /v1/projects/{publisher}/{project}/boards/{board}/collab/assets/{sha256}` (1.12).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CollabAssetReceipt {
    pub sha256: ContentHash,
    pub bytes: u64,
}

/// Canonical tagged JSON frame exchanged over
/// `GET /v1/projects/{publisher}/{project}/boards/{board}/collab/ws`
/// (`Route::BoardCollabWs`, 1.14).
///
/// Both Hub relays (`P = serde_json::Value`) and Desktop clients (`P =
/// CollabOpPayload`) serialize and deserialize this exact tagged enum.
#[allow(clippy::large_enum_variant)]
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum CollabWsFrame<P = serde_json::Value> {
    /// Editing operation envelope (client -> server submit, server -> client broadcast).
    Op(CollabOpEnvelope<P>),
    /// Live participant presence update (cursor, selection, active workspace).
    Presence(CollabPresence),
    /// Server -> client notification when a participant leaves the room.
    Leave { session_id: String },
    /// Server -> client structured refusal without tearing down the stream.
    Error { code: String, message: String },
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn collab_join_request_room_id_is_backward_compatible() -> Result<(), serde_json::Error> {
        // Legacy JSON without `room_id` deserializes cleanly with `room_id: None`.
        let legacy: CollabJoinRequest =
            serde_json::from_str(r#"{"client_name":"Sparksmith desktop"}"#)?;
        assert_eq!(legacy.room_id, None);
        let serialized_legacy = serde_json::to_string(&legacy)?;
        assert!(
            !serialized_legacy.contains("room_id"),
            "room_id: None must be omitted from JSON: {serialized_legacy}"
        );

        // Request with `room_id: Some(...)` round-trips cleanly.
        let with_room = CollabJoinRequest {
            room_id: Some("room-42".into()),
            client_name: "Sparksmith desktop".into(),
            ..Default::default()
        };
        let json = serde_json::to_string(&with_room)?;
        assert!(json.contains("\"room_id\":\"room-42\""), "got {json}");
        let decoded: CollabJoinRequest = serde_json::from_str(&json)?;
        assert_eq!(decoded, with_room);
        Ok(())
    }
}
