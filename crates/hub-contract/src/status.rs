//! Statuses, error bodies and their codes.
//!
//! | Status | Meaning | The client |
//! | --- | --- | --- |
//! | 2xx | done | reads the body |
//! | 400 | refused; on a poll, not approved yet ([`codes`]) | shows the message |
//! | 401 on a public route | the server is closed to the public | says so; never asks for a sign-in |
//! | 401 on a route with a bearer | no sign-in, or a token the server does not know | forgets the token, asks to sign in |
//! | 402 | not enough AI credit ([`codes::AI_NO_CREDIT`]) | shows the message |
//! | 403 | not allowed: the role, the plan, the allowance, the owner ([`codes`]) | shows the message |
//! | 404 | no such thing | shows the message |
//! | 409 | conflicts with what is stored ([`codes`]) | shows the message |
//! | 410 | removed for legal reasons ([`codes::CONTENT_REMOVED`]) | shows the message; never retries |
//! | 413 | larger than the plan allows | shows the message |
//! | 429 | too many requests | says when to try again ([`retry_after`]); a poll slows down |
//! | 502 | the AI provider failed; nothing was charged ([`codes::AI_UNAVAILABLE`]) | shows the message |
//! | 507 | the account's private shard is over its bound ([`codes::SHARD_TOO_LARGE`]) | shows the message |
//! | any other from 300 | refused | shows the message, else the status |
//!
//! A redirect is a refusal: the client never follows one, so a bearer never
//! leaves the server it was issued by.
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// What a server answers a request it refuses with.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct ErrorBody {
    pub error: ErrorInfo,
    /// With 429: seconds until the next try is welcome, as `Retry-After`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retry_after: Option<u64>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct ErrorInfo {
    /// One of [`codes`], or one this version does not know.
    pub code: String,
    /// For the person, in words.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
}

/// The error codes of this version. A reader treats any other by its status.
pub mod codes {
    /// 401: no token, or one the server does not know.
    pub const AUTH_REQUIRED: &str = "auth.required";
    /// 400: a search's text was not understood.
    pub const CATALOG_QUERY: &str = "catalog.query";
    /// 404: no such route, shard, lineage or revision.
    pub const NOT_FOUND: &str = "registry.not_found";
    /// 429.
    pub const RATE_LIMITED: &str = "rate.limited";
    /// 400 on a poll: not confirmed yet.
    pub const DEVICE_PENDING: &str = "device.pending";
    /// 400 on a poll: polled too fast.
    pub const DEVICE_SLOW_DOWN: &str = "device.slow_down";
    /// 400 on a poll: the code is no longer valid.
    pub const DEVICE_EXPIRED: &str = "device.expired";
    /// 400 on a poll: declined.
    pub const DEVICE_DENIED: &str = "device.denied";

    // Publishing, projects and reports (contract 1.1). A refusal over a
    // limit names the limit and what to delete in its message.

    /// 400: a body that is not the JSON the route takes, or over a bound.
    pub const REQUEST_INVALID: &str = "request.invalid";
    /// 403: the route needs the reviewer or admin role.
    pub const AUTH_ROLE: &str = "auth.role";
    /// 403: an admin action, and the sign-in is older than the server
    /// allows; sign in again.
    pub const AUTH_STALE: &str = "auth.stale";
    /// 403: the plan does not allow this visibility (`link` on Free).
    pub const PLAN_VISIBILITY: &str = "plan.visibility";
    /// 403: the plan's private allowance (parts or projects) is used up.
    pub const QUOTA_PRIVATE: &str = "quota.private";
    /// 403: the plan's storage is used up.
    pub const QUOTA_STORAGE: &str = "quota.storage";
    /// 413: a project revision larger than the plan allows.
    pub const QUOTA_REVISION: &str = "quota.revision";
    /// 429: the plan's submissions to the gate for today are used up;
    /// `retry_after` runs to the next UTC midnight.
    pub const QUOTA_GATE: &str = "quota.gate";
    /// 403: publishing needs a publisher name first (`POST /v1/publisher`).
    pub const PUBLISHER_REQUIRED: &str = "publisher.required";
    /// 403: a reserved name, or one that impersonates a manufacturer, a
    /// distributor or Sparksmith (the server's data).
    pub const PUBLISHER_RESERVED: &str = "publisher.reserved";
    /// 409: another account has that name, or had it.
    pub const PUBLISHER_TAKEN: &str = "publisher.taken";
    /// 409: the account already has another publisher name.
    pub const PUBLISHER_FIXED: &str = "publisher.fixed";
    /// 400: the manifest's publisher signature does not verify with a key
    /// of the account's publisher.
    pub const SIGNATURE_INVALID: &str = "signature.invalid";
    /// 400: the manifest and the bundle disagree (root, records, assets).
    pub const MANIFEST_MISMATCH: &str = "manifest.mismatch";
    /// 403: the entry or project belongs to another publisher.
    pub const NOT_OWNER: &str = "entry.not_owner";
    /// 409: that version is published already; a fix is a new version.
    pub const ENTRY_EXISTS: &str = "entry.exists";
    /// 409: a public entry stays public and cannot be deleted; withdraw it.
    pub const ENTRY_PUBLIC: &str = "entry.public";
    /// 404: the named project does not exist or is not visible to the caller.
    pub const PROJECT_NOT_FOUND: &str = "project.not_found";
    /// 409: the upload's parent is not the project's latest revision: the
    /// project changed on another machine. Nothing was overwritten.
    pub const PROJECT_DIVERGED: &str = "project.diverged";
    /// 410: removed for legal reasons; the bytes are gone for good.
    pub const CONTENT_REMOVED: &str = "content.removed";

    // The account's private shard (contract 1.2).

    /// 507: the account's private shard (`GET /v1/account/shard`) would
    /// exceed [`crate::limits::MAX_SHARD_BYTES`]; the message says what to
    /// delete or make public.
    pub const SHARD_TOO_LARGE: &str = "shard.too_large";

    // Publisher keys (contract 1.3).

    /// 403: the manifest is signed with a key the account revoked, or a
    /// revoked key is registered again; the app makes a new key.
    pub const KEY_REVOKED: &str = "publisher.key_revoked";

    // AI credit and search with AI (contract 1.4).

    /// 403: the account is suspended; the message says why.
    pub const ACCOUNT_SUSPENDED: &str = "account.suspended";
    /// 401 on an AI route: no sign-in, or a token the server does not know.
    pub const AI_NOT_SIGNED_IN: &str = "ai.not_signed_in";
    /// 402: not enough free AI credit for the request; the message says how
    /// much is free.
    pub const AI_NO_CREDIT: &str = "ai.no_credit";
    /// 403: the account's plan does not include AI.
    pub const AI_PLAN: &str = "ai.plan";
    /// 404: this server has search with AI switched off.
    pub const AI_OFF: &str = "ai.off";
    /// 502: the AI provider could not be reached or answered nonsense;
    /// nothing was charged. Trying again later may work.
    pub const AI_UNAVAILABLE: &str = "ai.unavailable";
    /// 400: the `X-Sparksmith-Project` header did not parse as a valid project ref.
    pub const AI_INVALID_PROJECT: &str = "ai.invalid_project";
    /// 502: an upstream AI inference provider returned an error; nothing was charged.
    pub const AI_UPSTREAM: &str = "ai.upstream";
    /// 502: an upstream AI provider reported exhausted upstream credits.
    pub const AI_UPSTREAM_CREDITS: &str = "ai.upstream_credits";
    /// 502/503: the credit authorization or settlement service could not complete.
    pub const AI_CREDITS_ERROR: &str = "ai.credits_error";
    /// 400: the requested AI model is unknown or unsupported for the chosen mode.
    pub const AI_MODEL: &str = "ai.model";
    /// 404/409: the credit reservation id is unknown or expired at settlement.
    pub const AI_RESERVATION_UNKNOWN: &str = "ai.reservation_unknown";
    /// 403: the account's plan locks AI routing to EU Sovereign.
    pub const AI_PLAN_MODE_LOCKED: &str = "ai.plan_mode_locked";

    // Cooperative editing (contract 1.7).

    /// 403: the account's plan does not include cooperative editing or its
    /// room allowance is used up.
    pub const COLLAB_PLAN: &str = "collab.plan";
    /// 409: the cooperative editing room has reached its concurrent editor limit.
    pub const COLLAB_ROOM_FULL: &str = "collab.room_full";
    /// 403: the participant has viewer permissions and may not edit or upload assets.
    pub const COLLAB_READ_ONLY: &str = "collab.read_only";
    /// 409: the client's base revision does not match the room's base revision.
    pub const COLLAB_BASE_MISMATCH: &str = "collab.base_mismatch";
    /// 409 (and WS `CollabWsFrame::Error`): the requested sequence cursor fell
    /// behind the retained room journal or lagged behind broadcast; the client
    /// must pause local editing and resync from a verified snapshot (contract 1.15).
    pub const COLLAB_RESYNC_REQUIRED: &str = "collab.resync_required";
    /// 404: no cooperative editing room or asset was found.
    pub const COLLAB_NOT_FOUND: &str = "collab.not_found";
    /// 413: the binary asset exceeds the allowed size.
    pub const COLLAB_ASSET_TOO_LARGE: &str = "collab.asset_too_large";
    /// 409: `board` was omitted and `revision_sha` matched more than one board
    /// in the project; callers must specify the target `BoardSlug` (contract 1.15).
    pub const BOARD_AMBIGUOUS: &str = "project.board_ambiguous";

    // Guarded research document writes and deletes (F1).

    /// 409: `create_only: true` was requested on a research document slug that
    /// already exists.
    pub const DOC_SLUG_EXISTS: &str = "doc.slug_exists";
    /// 409: `expected_updated_at` did not match the stored research document's
    /// current `updated_at` version (concurrent edit or delete conflict).
    pub const DOC_CONFLICT: &str = "doc.conflict";

    // Unified in-app feedback issue reporting (contract 1.11).

    /// 429: anonymous or signed-in feedback submission rate limit reached.
    pub const FEEDBACK_RATE_LIMITED: &str = "feedback.rate_limited";

    // Zero-Knowledge E2EE epoch concurrency & enforcement (contract 1.14).

    /// 409: `expected_epoch` did not match the project's current active E2EE
    /// key epoch (stale or raced key initialization / rotation).
    pub const E2EE_EPOCH_CONFLICT: &str = "e2ee.epoch_conflict";
    /// 409: plaintext revision upload refused because the project or
    /// organization requires Zero-Knowledge E2EE.
    pub const E2EE_REQUIRED: &str = "e2ee.required";
    /// 403/409 (and WS `CollabWsFrame::Error`): live cooperative editing is
    /// unavailable for end-to-end encrypted projects because co-op frames are
    /// relayed in plaintext; ordinary encrypted revision sync remains active.
    pub const E2EE_COLLAB_UNSUPPORTED: &str = "e2ee.collab_unsupported";
    /// 409/503: assembly blob uploads, snapshots, and 3D notes/attachments are
    /// refused fail-closed on end-to-end encrypted or unknown-policy projects
    /// until full E2EE assembly support is implemented.
    pub const E2EE_ASSEMBLY_UNSUPPORTED: &str = "e2ee.assembly_unsupported";

    // Browser E2EE vault recovery & scoped encrypted snapshot shares (contract 1.16).

    /// 409: `expected_updated_at` did not match the account's current E2EE
    /// key record or a WebAuthn challenge was replayed.
    pub const E2EE_RECOVERY_CONFLICT: &str = "e2ee.recovery_conflict";
    /// 403: passkey registration/assertion proof was invalid or not verified
    /// before attaching a `passkey_prf` recovery slot.
    pub const E2EE_RECOVERY_UNVERIFIED: &str = "e2ee.recovery_unverified";
    /// 410: scoped encrypted snapshot share has passed its `expires_at` deadline.
    pub const SNAPSHOT_EXPIRED: &str = "snapshot.expired";
    /// 410: scoped encrypted snapshot share was revoked by its owner.
    pub const SNAPSHOT_REVOKED: &str = "snapshot.revoked";
    /// 409: snapshot seal conflicted with uploaded assets, upload deadline, or
    /// required Share PIN enrollment.
    pub const SNAPSHOT_SEAL_CONFLICT: &str = "snapshot.seal_conflict";
    /// 403: accessing a `fragment_and_pin` snapshot manifest or asset requires
    /// a valid scoped Share PIN session.
    pub const SNAPSHOT_PIN_REQUIRED: &str = "snapshot.pin_required";

    // Version-controlled Team Shared Folder (contract 1.17).

    /// 409: `expected_rev` did not match the org file's current `latest_rev`
    /// (compare-and-swap conflict; refresh and retry without clobbering).
    pub const ORG_FILES_CONFLICT: &str = "org_files.conflict";
}

impl ErrorBody {
    pub fn new(code: &str, message: &str) -> Self {
        Self {
            error: ErrorInfo {
                code: code.into(),
                message: Some(message.into()),
            },
            retry_after: None,
        }
    }

    /// What can be read of a refusal's body: any part that is missing or of
    /// another type is absent, and a body that is not JSON says nothing. The
    /// caller has bounded `bytes` by its route's limit.
    pub fn read(bytes: &[u8]) -> Self {
        let value: Value = serde_json::from_slice(bytes).unwrap_or_default();
        let text = |field: &str| value["error"][field].as_str().map(str::to_owned);
        Self {
            error: ErrorInfo {
                code: text("code").unwrap_or_default(),
                message: text("message"),
            },
            retry_after: value["retry_after"].as_u64(),
        }
    }

    /// The bytes a server sends.
    pub fn bytes(&self) -> Vec<u8> {
        serde_json::to_vec(self).unwrap_or_default()
    }
}

/// Seconds of a `Retry-After` header: the number form only.
pub fn retry_after(header: &str) -> Option<u64> {
    header.trim().parse().ok()
}
