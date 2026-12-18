//! The contract's version.
//!
//! A version has two numbers. The **major** is what both sides say on the
//! wire: the client by the path it asks ([`PREFIX`], `/v1/…`), the server by
//! the `format` of every catalog document it sends ([`FORMAT`]). The
//! **minor** is this crate's and is never on the wire: within one major a
//! client and a server of any two minors understand each other.
//!
//! Within a major these may change, as a new minor:
//! - a new optional field in a reply or a request body, a new optional query
//!   parameter, a new route, a new error code, a new review word. A reader
//!   ignores fields and parameters it does not know, shows an unknown review
//!   word as "not reviewed", and reads an unknown error code by its status.
//! - a larger limit on what a *reader* accepts. A writer uses a larger limit
//!   only when every reader it serves has it.
//!
//! These need a new major, its routes beside the old ones: removing or
//! renaming a field, parameter, code or route; another type, meaning or
//! required sign-in; a field that becomes required; another content hash;
//! a smaller limit; a new value of a closed word set (a role, visibility,
//! trust, moderation, gate state or decision), which a reader refuses.
//!
//! Plans are not a word set but data: a server may add, rename or drop a
//! plan and change its limits within a major. A client shows a plan's name
//! and reads its limits; it never interprets the plan's id.
//!
//! The entry manifest (the core's `library::registry`) is read strictly in
//! both directions, as records are: its signatures cover its canonical
//! bytes, so a reader that dropped a field could not check them. A field
//! added to it needs a new manifest `format`.
//!
//! Strictness, per direction. A **client** reading a reply ignores unknown
//! fields, refuses a missing or mistyped field it needs, and refuses another
//! `format`, naming it. A **server** reading a request ignores unknown fields
//! and query parameters and refuses a missing or mistyped one it needs. The
//! records inside a bundle are the exception in both directions: the core
//! reads them strictly, since a field dropped from one would change its
//! content hash. A document inside another (`catalog`, `hit`, `bundle`) is
//! therefore as strict as the core's own type.

/// The contract this crate is: the major is on the wire, the minor is not.
pub const MAJOR: u32 = 1;
/// Counts the additions made within [`MAJOR`]. 1: publishing, roles, plans,
/// projects, reports and the account export. 2: the account's private
/// shard (`GET /v1/account/shard`). 3: publisher keys listed and revoked
/// (`GET /v1/publisher/keys`, `POST /v1/publisher/keys/{key}/revoke`,
/// `publisher.key_revoked`), and the export's keys, apps and part files.
/// 4: AI credit and search with AI (`GET /v1/account/ai`,
/// `POST /v1/search/ai`, the `ai.*` codes, `account.suspended`).
/// 5: a project's visibility changed without a new revision
/// (`POST /v1/projects/{publisher}/{project}/visibility`).
/// 6: remixes (`remix_of` on `ProjectUpload` and `SharePage`, the share
/// page's `remixes`).
/// 7: public project showcase (`GET /v1/projects`), connected hybrid
/// natural-language search (`POST /v1/search/nl`), additive `PlanLimits`,
/// `AiSearchInfo` and `ShardEntry` fields, and cooperative editing rooms
/// (`POST /v1/projects/{publisher}/{project}/collab`,
/// `GET .../collab/ws`, `PUT`/`GET .../collab/assets/{sha256}`, `collab.*`).
/// 8: Phase B board review workspaces, spatial notes, revision sign-offs,
/// research docs & CAS assets; Phase C organizations, multi-PCB programs,
/// cross-company members, rolled-up BOM JSON/CSV; and per-account/per-project
/// AI privacy modes (`eu-sovereign`/`eu-hybrid`/`frontier`).
/// 9: Beta 2.0/2.1 Zero-Knowledge E2EE private PCBs (`e2ee`, org `require_e2ee`,
/// opaque E2EE co-op frames), "Git for PCBs" ECO revisions & signed release
/// milestones, canonical `/p/{slug}` parts catalog metadata (`PartClass`,
/// `AmlEntry`, `PartCompleteness`, `key_map`), AI category/phase ledger spend,
/// and structurally anonymized SparkRoute stuck-route reproducers & turn metrics.
/// 10: First-class datasheet reference layout blocks (`EntryKind::Block`,
/// `reference_blocks`), out-of-sync Hub WASM generator bundles (`GeneratorBundle`),
/// faulty-part revision advisories (`RevisionAdvisory`, `AdvisorySeverity`),
/// registered-user part issue reporting (`CreatePartIssueRequest`, `PartIssueSummary`,
/// `POST`/`GET /v1/entries/{publisher}/{name}/issues`), and Desktop AI-mode plan
/// lock fields (`plan_locked_sovereign`, `allowed_modes` on `AccountAiPreferences`).
/// 11: Unified in-app feedback issue reporting (`POST /v1/feedback/issues`,
/// signed-in + rate-limited anonymous via `Auth::WhenSignedIn`,
/// `CreateFeedbackIssueRequest`, `FeedbackIssueReceipt`, `feedback.rate_limited`).
/// 12: Clean-break holistic `Project` → `Boards + Assemblies + Mechanical 3D +
/// Unified 2D/3D Review Notes & Discipline Sign-Offs` (`BoardSlug`, `assembly`
/// module, `/boards/{board}/...`, `/assemblies/...`, `/bom`, project members,
/// `OrgDetailReply.projects`, zero legacy `Program*` types or routes).
/// 13: 1-Click PCB fab ordering (`fab_order` module, `GET /v1/fab-providers.json`,
/// `ShareFile::FabZip` (`fab.zip`), `MAX_FAB_ZIP_BYTES`, optional public-only
/// `fab_zip` / `public_fab_zip_sha256` on `ProjectUpload` & `RevisionInfo`,
/// and `fab_zip_bytes` / `fab_order_links` on `SharePage`).
/// 14: E2EE key-epoch concurrency control & atomic private project init
/// (`expected_epoch` on `WrappedDekList` & `ProjectE2eePolicy`, `E2eeProjectInit`
/// on `CreateProjectRequest`, `e2ee.epoch_conflict`, `e2ee.required`),
/// optional `visibility`/`download` on `ProjectUpload` (preserving server
/// settings by default) and `download` on `UpdateProjectRequest`, per-asset
/// E2EE revision envelopes (`E2eeRevisionEnvelopes`, `E2eeBlobAsset`,
/// `E2EE_REVISION_SCOPE`, `E2EE_ENVELOPE_HEADER`, `revision_aad`, `e2ee_assets`
/// on `ProjectUpload` & `RevisionInfo`, `encrypted_bom_b64` on `ProjectUpload`),
/// direct board revision lookup (`GET /v1/projects/{pub}/{proj}/boards/{board}/revisions/{sha256}`),
/// board-scoped encrypted preview blob route
/// (`GET /v1/web/projects/{pub}/{proj}/boards/{board}/e2ee/blobs/{sha256}/{asset}`),
/// and unified co-edit WebSocket auth & tagged frame contract
/// (`COLLAB_WS_TOKEN_HEADER`, `CollabWsFrame`).
/// 15: Snapshot-anchored co-edit replay cursor & truncation/lag resync
/// (`CollabJoinReply::{replay_from_seq, journal_min_seq, can_replay_from}`,
/// `codes::COLLAB_RESYNC_REQUIRED`, `codes::E2EE_COLLAB_UNSUPPORTED`), plus
/// unambiguous board-scoped vs project-wide review state
/// (`WorkspaceSummary::{board, project_reviews}`, `BoardSummary::latest_reviews`,
/// `codes::BOARD_AMBIGUOUS`).
/// 16: Clean-slate pre-`v0.3.0` Hub alignment:
/// - Rich per-fab compatibility (`FabCompatibilityEntry`, `fab_compatibility` on
///   `ProjectUpload` & `RevisionInfo` only — Option A single source of truth;
///   cleanly removes `compatible_fab_providers` with zero duplicate field or alias;
///   strictly forbidden on E2EE and non-public revisions).
/// - Typed review note metadata (`NoteSeverity::{Blocking, Question, Note}`,
///   optional `discipline` & `severity` on `CreateNoteRequest` and `ProjectNote`).
/// - Day-1 Browser E2EE Vault Unlock (`account-recovery-v1`: `AccountRecoveryDescriptor`,
///   `RecoverySlot::{PasskeyPrf, Passphrase}`, WebAuthn passkey challenge/verify
///   routes & payloads, `AccountE2eeKeys::{recovery, expected_updated_at}`,
///   `account_recovery_context`, `account_recovery_slot_aad`, `codes::E2EE_RECOVERY_*`).
/// - Scoped Revocable Encrypted Snapshot Shares (`snapshot` module, `snapshot-v1` +
///   `opaque-v1` wire types, `SnapshotId`, `snapshot_context`, `snapshot_manifest_aad`,
///   `snapshot_asset_aad`, 12 snapshot & Share PIN routes, `codes::SNAPSHOT_*`),
///   plus shared Rust/WebCrypto positive + negative golden vectors.
/// - Handle-only publisher claim (`PublisherRequest::key` is `Option<Ed25519Key>`,
///   omitted when claiming a handle for project sync / Hub Web without registering
///   a Desktop signing key) and organization-namespaced projects
///   (`CreateProjectRequest::org_slug` with `<org-slug>/<project>`).
///
/// 17: Version-controlled Team Shared Folder (`org_files` module, `OrgFilePath`,
/// `OrgFileEntry`, `OrgFilesListResponse`, `OrgFileRevision`,
/// `OrgFileHistoryResponse`, `OrgFileRevertRequest`, 6 routes under
/// `/v1/orgs/{slug}/files*`, `codes::ORG_FILES_CONFLICT`, `MAX_ORG_FILE_BYTES`,
/// `MAX_ORG_FILE_PATH_BYTES`).
pub const MINOR: u32 = 17;
/// What every path starts with.
pub const PREFIX: &str = "/v1";
/// The `format` of the index, of shards, of search replies and of bundle
/// replies.
pub const FORMAT: u32 = 1;
