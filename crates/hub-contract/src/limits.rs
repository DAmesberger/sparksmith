//! Every bound of the contract. A reader refuses what is over one before it
//! keeps or parses it; a writer stays within them.

/// Bytes of the index.
pub const MAX_INDEX_BYTES: u64 = 4 * 1024 * 1024;
/// Shards one index lists.
pub const MAX_SHARDS: usize = 4096;
/// Bytes of one shard.
pub const MAX_SHARD_BYTES: u64 = 64 * 1024 * 1024;
/// Bytes of all shards of one index together.
pub const MAX_CATALOG_BYTES: u64 = MAX_PACKED_BYTES as u64;
/// Bytes of a search reply.
pub const MAX_SEARCH_BYTES: u64 = 4 * 1024 * 1024;
/// Bytes of a search's text.
pub const MAX_QUERY: usize = 512;
/// Rows one search reply holds.
pub const MAX_SEARCH_ROWS: usize = 500;
/// Rows of a search that gives no limit.
pub const DEFAULT_SEARCH_ROWS: usize = 50;
/// Bytes of a bundle reply: [`MAX_PACKED_BYTES`] and its records.
pub const MAX_BUNDLE_BYTES: u64 = 160 * 1024 * 1024;
/// Revision records one bundle carries (a root and its closure).
pub const MAX_BUNDLE_RECORDS: usize = 1024;
/// Links one record lists.
pub const MAX_LINKS: usize = 256;
/// Assets one bundle packs.
pub const MAX_ASSETS: usize = 256;
/// Bytes of one asset.
pub const MAX_ASSET_BYTES: usize = 64 * 1024 * 1024;
/// Bytes all assets of one bundle take as base64 text.
pub const MAX_PACKED_BYTES: usize = 96 * 1024 * 1024;
/// Bytes of an asset's media type.
pub const MAX_MEDIA_TYPE: usize = 128;
/// Bytes of a library's name in a bundle.
pub const MAX_LIBRARY_NAME: usize = 256;
/// Bytes of a device or account request or reply.
pub const MAX_ACCOUNT_BYTES: u64 = 64 * 1024;
/// Characters of the name a client signs in under.
pub const MAX_CLIENT_NAME: usize = 80;
/// Characters of a sign-in code a client shows.
pub const MAX_USER_CODE: usize = 32;
/// Bytes of a request's path and query (the length RFC 9110, 4.1, asks every
/// recipient to support).
pub const MAX_TARGET_BYTES: usize = 8000;

// Publishing (contract 1.1).

/// Bytes of an entry manifest's canonical encoding: a closure of
/// [`MAX_BUNDLE_RECORDS`] record hashes, [`MAX_ASSETS`] assets and the
/// longest texts fit.
pub const MAX_MANIFEST_BYTES: u64 = 320 * 1024;
/// Characters of a publisher slug.
pub const MAX_PUBLISHER: usize = 39;
/// Characters of a plan's id.
pub const MAX_PLAN_ID: usize = 32;
/// Characters of a plan's name.
pub const MAX_PLAN_NAME: usize = 64;
/// Characters of an entry's or a project's name.
pub const MAX_NAME: usize = 64;
/// Characters of an entry's title.
pub const MAX_TITLE: usize = 200;
/// Characters of an entry's summary.
pub const MAX_SUMMARY: usize = 2000;
/// Aliases one entry lists.
pub const MAX_ALIASES: usize = 32;
/// Characters of an alias, a manufacturer or an MPN.
pub const MAX_LABEL: usize = 128;
/// Generators one manifest pins.
pub const MAX_GENERATORS: usize = 16;
/// Datasheet reference layout blocks one part manifest or shard entry may link (1.10).
pub const MAX_REFERENCE_BLOCKS: usize = 16;
/// Bytes of one revision advisory message (1.10).
pub const MAX_ADVISORY_MESSAGE: usize = 1000;
/// Bytes of a reported part issue title (1.10).
pub const MAX_PART_ISSUE_TITLE: usize = 160;
/// Bytes of a reported part issue description (1.10).
pub const MAX_PART_ISSUE_DESCRIPTION: usize = 4000;
/// Bytes of an SPDX licence expression.
pub const MAX_SPDX: usize = 256;
/// Characters of the reason a review or moderation gives.
pub const MAX_REASON: usize = 2000;
/// Findings one gate result lists.
pub const MAX_FINDINGS: usize = 256;
/// Characters of one finding's message.
pub const MAX_FINDING_MESSAGE: usize = 1000;
/// Bytes of a submission: a bundle reply's bound and the manifest.
pub const MAX_SUBMISSION_BYTES: u64 = MAX_BUNDLE_BYTES + MAX_MANIFEST_BYTES + 64 * 1024;
/// Bytes of a list reply (my parts, the review queue, projects, revisions).
pub const MAX_LIST_BYTES: u64 = 4 * 1024 * 1024;
/// Rows one list reply holds.
pub const MAX_LIST_ROWS: usize = 500;
/// Rows of a list that gives no limit.
pub const DEFAULT_LIST_ROWS: usize = 50;

// Projects (contract 1.1). A plan's own limits are smaller or equal; they
// are the server's data (`account::PlanLimits`), these are what any reader
// accepts.

/// Bytes of one project revision (a saved `.sparksmith` file).
pub const MAX_PROJECT_BYTES: usize = 256 * 1024 * 1024;
/// Bytes of a project's GLB preview.
pub const MAX_PREVIEW_MODEL_BYTES: usize = 32 * 1024 * 1024;
/// Bytes of one PNG render.
pub const MAX_RENDER_BYTES: usize = 8 * 1024 * 1024;
/// Lines of a BOM.
pub const MAX_BOM_LINES: usize = 10_000;
/// Designators of all lines of a BOM together.
pub const MAX_BOM_DESIGNATORS: usize = 100_000;
/// Values one BOM line prints.
pub const MAX_BOM_VALUES: usize = 16;
/// Characters of a designator.
pub const MAX_DESIGNATOR: usize = 32;
/// Bytes of a BOM's JSON.
pub const MAX_BOM_BYTES: u64 = 8 * 1024 * 1024;
/// Characters of the machine name a revision was uploaded from.
pub const MAX_MACHINE: usize = 80;
/// Bytes of a verified public fabrication ZIP (`fab.zip`) attached to a public, non-E2EE board (16 MiB, contract 1.13).
pub const MAX_FAB_ZIP_BYTES: usize = 16 * 1024 * 1024;
/// Bytes of the public fab providers manifest (`GET /v1/fab-providers.json`, 64 KiB, contract 1.13).
pub const MAX_FAB_PROVIDERS_BYTES: u64 = 64 * 1024;
/// Bytes of a project revision upload: the file, the previews as base64,
/// the optional public fabrication ZIP as base64, and the BOM.
pub const MAX_PROJECT_UPLOAD_BYTES: u64 = (MAX_PROJECT_BYTES.div_ceil(3) * 4
    + MAX_PREVIEW_MODEL_BYTES.div_ceil(3) * 4
    + 2 * MAX_RENDER_BYTES.div_ceil(3) * 4
    + MAX_FAB_ZIP_BYTES.div_ceil(3) * 4) as u64
    + MAX_BOM_BYTES
    + 64 * 1024;
/// Bytes of a share page's data.
pub const MAX_SHARE_BYTES: u64 = MAX_BOM_BYTES + 64 * 1024;

// Reports and export (contract 1.1).

/// Characters of a reporter's name.
pub const MAX_REPORTER_NAME: usize = 200;
/// Characters of an email address (RFC 5321, 4.5.3.1.3).
pub const MAX_EMAIL: usize = 254;
/// Bytes of a report.
pub const MAX_REPORT_BYTES: u64 = 64 * 1024;
/// Bytes of an account's export.
pub const MAX_EXPORT_BYTES: u64 = 64 * 1024 * 1024;

// Cooperative editing (contract 1.7).

/// Bytes of one cooperative editing operation envelope.
pub const MAX_COLLAB_OP_BYTES: u64 = 1024 * 1024;
/// Bytes of one content-addressed cooperative editing binary asset.
pub const MAX_COLLAB_ASSET_BYTES: u64 = MAX_ASSET_BYTES as u64;

// Board review workspace & research docs (contract 1.8).

/// Bytes of a Markdown research document request or reply (512 KiB).
pub const MAX_RESEARCH_DOC_BYTES: u64 = 512 * 1024;
/// Bytes of one content-addressed research document attachment (16 MiB).
pub const MAX_DOC_ASSET_BYTES: u64 = 16 * 1024 * 1024;

// Zero-Knowledge E2EE, ECO revisions/milestones & SparkRoute reproducers (contract 1.9).

/// Bytes of a single base64 E2EE header/key field (nonce, X25519 pubkey, wrapped DEK).
pub const MAX_E2EE_FIELD_BYTES: usize = 4096;
/// Bytes of an account's client-encrypted E2EE recovery backup blob (base64).
pub const MAX_E2EE_RECOVERY_BLOB_BYTES: usize = 32 * 1024;
/// Wrapped DEKs carried for one project.
pub const MAX_WRAPPED_DEKS: usize = 2048;
/// Parent revision hashes listed on one ECO commit.
pub const MAX_ECO_PARENTS: usize = 16;
/// Sign-off identifiers pinned to one release milestone tag.
pub const MAX_MILESTONE_SIGNOFFS: usize = 64;
/// Bytes of an anonymized SparkRoute stuck-route reproducer body (4 MiB).
pub const MAX_REPRO_BYTES: u64 = 4 * 1024 * 1024;
/// Maximum copper layers in an anonymized stuck-route reproducer.
pub const MAX_REPRO_LAYERS: u8 = 32;
/// Maximum vertices in a reproducer board outline or obstacle polygon.
pub const MAX_REPRO_OUTLINE_VERTICES: usize = 4_096;
/// Maximum anonymized pads in one stuck-route reproducer.
pub const MAX_REPRO_PADS: usize = 50_000;
/// Maximum anonymized obstacles in one stuck-route reproducer.
pub const MAX_REPRO_OBSTACLES: usize = 50_000;
/// Maximum anonymized nets in one stuck-route reproducer.
pub const MAX_REPRO_NETS: usize = 20_000;
/// Maximum machine diagnostic codes or `describe_counts` entries.
pub const MAX_REPRO_DIAGNOSTIC_CODES: usize = 256;
/// Bytes of one machine diagnostic code or verb key.
pub const MAX_REPRO_DIAGNOSTIC_CODE_LEN: usize = 64;

// Unified in-app feedback issue reporting (contract 1.11).

/// Bytes of a feedback report title.
pub const MAX_FEEDBACK_TITLE: usize = 160;
/// Bytes of a feedback report description.
pub const MAX_FEEDBACK_DESCRIPTION: usize = 8_000;
/// Bytes of short environment / panel / action metadata fields.
pub const MAX_FEEDBACK_META_SHORT: usize = 64;
/// Bytes of the optional GPU backend description.
pub const MAX_FEEDBACK_GPU_BACKEND: usize = 128;
/// Bytes of an optional hosted AI run identifier.
pub const MAX_FEEDBACK_RUN_ID: usize = 128;
/// Maximum open panel names attached to a feedback report.
pub const MAX_FEEDBACK_PANELS: usize = 16;
/// Maximum recent safe UI action tokens attached to a feedback report.
pub const MAX_FEEDBACK_ACTIONS: usize = 12;
/// Bytes of an opt-in redacted AI chat & tool log JSON payload (512 KiB).
pub const MAX_FEEDBACK_CHAT_LOG_BYTES: usize = 512 * 1024;
/// Bytes of a decoded opt-in annotated PNG screenshot (2 MiB).
pub const MAX_FEEDBACK_SCREENSHOT_PNG_BYTES: usize = 2 * 1024 * 1024;
/// Bytes of a base64-encoded opt-in annotated PNG screenshot (~2.75 MiB).
pub const MAX_FEEDBACK_SCREENSHOT_B64_BYTES: usize = 2_800_000;
/// Bytes of an opt-in anonymized board geometry reproducer JSON payload (1 MiB).
pub const MAX_FEEDBACK_REPRO_BYTES: usize = 1_024 * 1024;
/// Bytes of a `POST /v1/feedback/issues` request body.
pub const MAX_FEEDBACK_REQUEST_BYTES: u64 = 4_500_000;
/// Bytes of a `POST /v1/feedback/issues` reply body (16 KiB).
pub const MAX_FEEDBACK_REPLY_BYTES: u64 = 16 * 1024;

// Holistic projects, boards, assemblies & mechanical 3D assets (contract 1.12).

/// Maximum boards contained inside a single holistic project.
pub const MAX_BOARDS_PER_PROJECT: usize = 128;
/// Characters of a board role label (e.g. `"Main Controller"`).
pub const MAX_BOARD_ROLE: usize = 128;
/// Bytes of a Studio PBR `assembly.glb` blob uploaded via CAS (32 MiB).
pub const MAX_ASSEMBLY_GLB_BYTES: u64 = 32 * 1024 * 1024;
/// Bytes of a single mechanical 3D asset blob (`.solidcraft`/`.step`/`.glb`, 16 MiB).
pub const MAX_MECHANICAL_BLOB_BYTES: u64 = 16 * 1024 * 1024;
/// Maximum CAS blob size on `/assemblies/blobs/{sha256}` (32 MiB).
pub const MAX_ASSEMBLY_BLOB_BYTES: u64 = MAX_ASSEMBLY_GLB_BYTES;
/// Bytes of a `POST /v1/projects/{pub}/{proj}/assemblies` request or reply (16 MiB).
pub const MAX_ASSEMBLY_REQUEST_BYTES: u64 = 16 * 1024 * 1024;
/// Maximum child pins (`pcb` + `mechanical`) in one assembly snapshot.
pub const MAX_ASSEMBLY_PINS: usize = 512;
/// Characters of a 3D review pin glTF `node_key` (`pcb__<id>`, `mech__<id>`, `ic__<id>`).
pub const MAX_NOTE_NODE_KEY: usize = 128;

// Rich fab compatibility, browser E2EE vault & scoped snapshot shares (contract 1.16).

/// Maximum fab providers listed in one manifest or `fab_compatibility` list (contract 1.16).
pub const MAX_FAB_PROVIDERS: usize = 64;
/// Maximum failure summaries carried on one incompatible `FabCompatibilityEntry` (contract 1.16).
pub const MAX_FAB_FAILURE_SUMMARIES: usize = 16;
/// Maximum recovery slots in one `AccountRecoveryDescriptor` (`passkey_prf` + `passphrase`, contract 1.16).
pub const MAX_RECOVERY_SLOTS: usize = 2;
/// Maximum assets authorized in one scoped encrypted snapshot share (`top|bottom|model|bom|file`, contract 1.16).
pub const MAX_SNAPSHOT_ASSETS: usize = 5;
/// Maximum lifetime of a scoped encrypted snapshot share (30 days in seconds, contract 1.16).
pub const MAX_SNAPSHOT_LIFETIME_SECS: u64 = 30 * 24 * 3600;
/// Maximum size of a single RFC 9807 OPAQUE binary wire message (4 KiB, contract 1.16).
pub const MAX_OPAQUE_MESSAGE_BYTES: usize = 4096;
/// Maximum size of a WebAuthn registration/assertion payload field (32 KiB, contract 1.16).
pub const MAX_WEBAUTHN_PAYLOAD_BYTES: usize = 32 * 1024;

// Version-controlled Team Shared Folder (contract 1.17).

/// Maximum UTF-8 byte length of a normalized POSIX relative path in an org shared folder (contract 1.17).
pub const MAX_ORG_FILE_PATH_BYTES: usize = 256;
/// Maximum raw binary upload or download size of one file in an org shared folder (50 MiB, contract 1.17).
pub const MAX_ORG_FILE_BYTES: u64 = 50 * 1024 * 1024;
/// Maximum UTF-8 byte length of an optional commit message on an org file upload, delete, or revert (contract 1.17).
pub const MAX_ORG_FILE_MESSAGE_BYTES: usize = 512;

const _: () = assert!(MAX_ASSET_BYTES.div_ceil(3) * 4 <= MAX_PACKED_BYTES);
const _: () = assert!((MAX_PACKED_BYTES as u64) < MAX_BUNDLE_BYTES);
const _: () =
    assert!(MAX_BUNDLE_RECORDS * 67 + MAX_ASSETS * 512 + 64 * 1024 < MAX_MANIFEST_BYTES as usize);
const _: () = assert!(MAX_LIST_ROWS >= DEFAULT_LIST_ROWS);
const _: () =
    assert!(MAX_FEEDBACK_SCREENSHOT_PNG_BYTES.div_ceil(3) * 4 <= MAX_FEEDBACK_SCREENSHOT_B64_BYTES);
const _: () = assert!(
    ((MAX_FEEDBACK_CHAT_LOG_BYTES
        + MAX_FEEDBACK_SCREENSHOT_B64_BYTES
        + MAX_FEEDBACK_REPRO_BYTES
        + MAX_FEEDBACK_DESCRIPTION) as u64)
        < MAX_FEEDBACK_REQUEST_BYTES
);
