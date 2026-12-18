//! Committed example documents and their hashes, for both sides' tests. The
//! documents are written by the core, which a test of the client holds them
//! to; a server's test reads and writes the same bytes.
use crate::ids::ContentHash;
use crate::sign::Ed25519Key;
use serde::{Deserialize, Serialize};

pub const INDEX: &[u8] = include_bytes!("../vectors/index.json");
pub const SHARD: &[u8] = include_bytes!("../vectors/shard.json");
pub const SEARCH: &[u8] = include_bytes!("../vectors/search.json");
pub const BUNDLE: &[u8] = include_bytes!("../vectors/bundle.json");
pub const CODE_REQUEST: &[u8] = include_bytes!("../vectors/code-request.json");
pub const CODE: &[u8] = include_bytes!("../vectors/code.json");
pub const TOKEN_REQUEST: &[u8] = include_bytes!("../vectors/token-request.json");
pub const TOKEN: &[u8] = include_bytes!("../vectors/token.json");
pub const ACCOUNT: &[u8] = include_bytes!("../vectors/account.json");
pub const RATE_LIMITED: &[u8] = include_bytes!("../vectors/rate-limited.json");
pub const CASES: &[u8] = include_bytes!("../vectors/cases.json");
/// The fixture Part's manifest, countersigned (canonical bytes).
pub const MANIFEST: &[u8] = include_bytes!("../vectors/manifest.json");
/// Its submission: the publisher-signed manifest, the bundle, public.
pub const SUBMISSION: &[u8] = include_bytes!("../vectors/submission.json");
pub const PUBLISHER_REQUEST: &[u8] = include_bytes!("../vectors/publisher-request.json");
pub const PART_LIST: &[u8] = include_bytes!("../vectors/part-list.json");
pub const VISIBILITY_REQUEST: &[u8] = include_bytes!("../vectors/visibility-request.json");
pub const REVIEW_REQUEST: &[u8] = include_bytes!("../vectors/review-request.json");
pub const MODERATION_REQUEST: &[u8] = include_bytes!("../vectors/moderation-request.json");
pub const PROJECT_UPLOAD: &[u8] = include_bytes!("../vectors/project-upload.json");
pub const REVISIONS: &[u8] = include_bytes!("../vectors/revisions.json");
pub const PROJECTS: &[u8] = include_bytes!("../vectors/projects.json");
pub const SHARE: &[u8] = include_bytes!("../vectors/share.json");
pub const NOTICE: &[u8] = include_bytes!("../vectors/notice.json");
pub const DATA_REPORT: &[u8] = include_bytes!("../vectors/data-report.json");
pub const RECEIPT: &[u8] = include_bytes!("../vectors/receipt.json");
pub const EXPORT: &[u8] = include_bytes!("../vectors/export.json");
/// `GET /v1/publisher/keys` (1.3).
pub const PUBLISHER_KEYS: &[u8] = include_bytes!("../vectors/publisher-keys.json");
/// 410: the tombstone of removed content.
pub const REMOVED: &[u8] = include_bytes!("../vectors/removed.json");
/// 403: the private allowance is used up.
pub const PRIVATE_ALLOWANCE: &[u8] = include_bytes!("../vectors/private-allowance.json");
/// `GET /v1/account/shard` of an account without private versions.
pub const ACCOUNT_SHARD: &[u8] = include_bytes!("../vectors/account-shard.json");
/// `GET /v1/account/ai` (1.4).
pub const ACCOUNT_AI: &[u8] = include_bytes!("../vectors/account-ai.json");
/// `POST /v1/search/ai`: its body and its reply (1.4).
pub const SEARCH_AI_REQUEST: &[u8] = include_bytes!("../vectors/search-ai-request.json");
pub const SEARCH_AI: &[u8] = include_bytes!("../vectors/search-ai.json");
/// 402: not enough AI credit (1.4).
pub const NO_CREDIT: &[u8] = include_bytes!("../vectors/no-credit.json");
/// `GET /v1/projects` (1.7).
pub const PUBLIC_PROJECTS: &[u8] = include_bytes!("../vectors/public-projects.json");
/// `POST /v1/search/nl`: its body and its reply (1.7).
pub const SEARCH_NL_REQUEST: &[u8] = include_bytes!("../vectors/search-nl-request.json");
pub const SEARCH_NL: &[u8] = include_bytes!("../vectors/search-nl.json");
/// Cooperative editing join request, reply, op envelope and presence (1.7).
pub const COLLAB_JOIN_REQUEST: &[u8] = include_bytes!("../vectors/collab-join-request.json");
pub const COLLAB_JOIN: &[u8] = include_bytes!("../vectors/collab-join.json");
pub const COLLAB_OP: &[u8] = include_bytes!("../vectors/collab-op.json");
pub const COLLAB_PRESENCE: &[u8] = include_bytes!("../vectors/collab-presence.json");
/// Unified 2D/3D review workspace, spatial note, project review and research doc.
pub const WORKSPACE_SUMMARY: &[u8] = include_bytes!("../vectors/workspace-summary.json");
pub const PROJECT_NOTE: &[u8] = include_bytes!("../vectors/project-note.json");
pub const REVISION_REVIEW: &[u8] = include_bytes!("../vectors/revision-review.json");
pub const RESEARCH_DOC: &[u8] = include_bytes!("../vectors/research-doc.json");
/// Organizations, holistic project detail, assembly snapshot, and rolled-up BOM (1.12).
pub const ORG_DETAIL: &[u8] = include_bytes!("../vectors/org-detail.json");
pub const PROJECT_DETAIL: &[u8] = include_bytes!("../vectors/project-detail.json");
pub const ASSEMBLY_SNAPSHOT: &[u8] = include_bytes!("../vectors/assembly-snapshot.json");
pub const ROLLED_UP_BOM: &[u8] = include_bytes!("../vectors/rolled-up-bom.json");
/// Per-account and per-project AI privacy preferences (1.8).
pub const ACCOUNT_AI_PREFS: &[u8] = include_bytes!("../vectors/account-ai-prefs.json");
pub const PROJECT_AI_PREFS: &[u8] = include_bytes!("../vectors/project-ai-prefs.json");
/// Zero-Knowledge E2EE, ECO revisions, milestones & SparkRoute telemetry (1.9).
pub const E2EE_ENVELOPE: &[u8] = include_bytes!("../vectors/e2ee-envelope.json");
pub const WRAPPED_DEK_LIST: &[u8] = include_bytes!("../vectors/wrapped-dek-list.json");
pub const PROJECT_E2EE_POLICY: &[u8] = include_bytes!("../vectors/project-e2ee-policy.json");
pub const ACCOUNT_E2EE_KEYS: &[u8] = include_bytes!("../vectors/account-e2ee-keys.json");
pub const REVISION_ECO: &[u8] = include_bytes!("../vectors/revision-eco.json");
pub const MILESTONE_TAG: &[u8] = include_bytes!("../vectors/milestone-tag.json");
pub const STUCK_ROUTE_REPRODUCER: &[u8] = include_bytes!("../vectors/stuck-route-reproducer.json");
pub const TURN_METRICS: &[u8] = include_bytes!("../vectors/turn-metrics.json");
/// Public 1-click fab providers manifest (`GET /v1/fab-providers.json`, 1.13).
pub const FAB_PROVIDERS: &[u8] = include_bytes!("../vectors/fab-providers.json");
/// Per-asset E2EE revision envelopes, atomic E2EE project init, and unified
/// tagged cooperative editing WebSocket frames (1.14).
pub const E2EE_REVISION_ENVELOPES: &[u8] =
    include_bytes!("../vectors/e2ee-revision-envelopes.json");
pub const E2EE_PROJECT_INIT: &[u8] = include_bytes!("../vectors/e2ee-project-init.json");
pub const COLLAB_WS_FRAMES: &[u8] = include_bytes!("../vectors/collab-ws-frames.json");
/// Shared positive & negative cryptographic golden vectors for Browser E2EE
/// Vault (`account-recovery-v1`) and Scoped Encrypted Snapshot Shares
/// (`snapshot-v1` + `opaque-v1`), consumed by both Rust and Hub WebCrypto (1.16).
pub const ACCOUNT_RECOVERY_V1: &[u8] = include_bytes!("../vectors/account-recovery-v1.json");
pub const SNAPSHOT_V1: &[u8] = include_bytes!("../vectors/snapshot-v1.json");
/// Golden JSON vectors for Version-Controlled Team Shared Folder (`org_files`, contract 1.17).
pub const ORG_FILES_V1: &[u8] = include_bytes!("../vectors/org-files-v1.json");

/// Hashes and request lines both sides must agree on.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Cases {
    /// SHA-256 of [`SHARD`], its name.
    pub shard: ContentHash,
    /// The content hash of every record of [`BUNDLE`], in order.
    pub records: Vec<ContentHash>,
    /// The hash of every asset of [`BUNDLE`], in order.
    pub assets: Vec<ContentHash>,
    /// Request lines that are routes, each exactly as a client writes it.
    pub routes: Vec<(String, String)>,
    /// Request lines that are none.
    pub refused: Vec<(String, String)>,
    /// The digest of [`MANIFEST`]: SHA-256 of its publisher-signed core.
    pub manifest: ContentHash,
    /// The key [`MANIFEST`]'s publisher signed with.
    pub publisher_key: Ed25519Key,
    /// The key the registry countersigned [`MANIFEST`] with.
    pub registry_key: Ed25519Key,
}

pub fn cases() -> serde_json::Result<Cases> {
    serde_json::from_slice(CASES)
}
