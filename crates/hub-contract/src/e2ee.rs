//! Zero-Knowledge End-to-End Encryption (E2EE) wire types and validation
//! (B2-3, contract 1.9).
//!
//! Pure data and structural validation only: no cryptographic execution, no I/O,
//! and `wasm32`-clean. Clients encrypt `.sparksmith` files, typed `ChangeSet`
//! journals, 3D GLBs, PNG renders, BOMs, scorecards, review notes, research
//! docs, ECO metadata and live co-op frames locally with `AES-256-GCM` and
//! wrap per-project Data Encryption Keys (DEKs) with `X25519` per collaborator,
//! optional org escrow key, or share-link fragment key.
use crate::hash::{base64_decode, base64url_decode};
use crate::limits::{
    MAX_BOM_BYTES, MAX_E2EE_FIELD_BYTES, MAX_E2EE_RECOVERY_BLOB_BYTES, MAX_PREVIEW_MODEL_BYTES,
    MAX_PROJECT_BYTES, MAX_RECOVERY_SLOTS, MAX_RENDER_BYTES, MAX_TITLE, MAX_WEBAUTHN_PAYLOAD_BYTES,
    MAX_WRAPPED_DEKS,
};
use crate::{Error, Result};
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;
use std::fmt;

/// Current [`E2eeEnvelope`] format version.
pub const E2EE_ENVELOPE_VERSION: u8 = 2;

/// Current [`AccountRecoveryDescriptor`] format version (contract 1.16).
pub const ACCOUNT_RECOVERY_VERSION: u8 = 1;

/// Canonical browser account recovery suite identifier (`"account-recovery-v1"`, contract 1.16).
pub const ACCOUNT_RECOVERY_SUITE: &str = "account-recovery-v1";

/// Fixed Argon2id KDF profile for passphrase recovery slots (`"argon2id-64m-v1"`, contract 1.16):
/// Argon2id v19, 65536 KiB memory, 3 passes, 4 lanes, 32-byte output (RFC 9106 §4).
pub const ARGON2ID_64M_V1_PROFILE: &str = "argon2id-64m-v1";
/// Argon2id memory parameter in KiB for [`ARGON2ID_64M_V1_PROFILE`].
pub const ARGON2ID_64M_V1_MEMORY_KIB: u32 = 65_536;
/// Argon2id time cost (passes) for [`ARGON2ID_64M_V1_PROFILE`].
pub const ARGON2ID_64M_V1_PASSES: u32 = 3;
/// Argon2id parallelism (lanes) for [`ARGON2ID_64M_V1_PROFILE`].
pub const ARGON2ID_64M_V1_LANES: u32 = 4;
/// Argon2id output key length in bytes for [`ARGON2ID_64M_V1_PROFILE`].
pub const ARGON2ID_64M_V1_OUTPUT_BYTES: usize = 32;
/// Minimum UTF-16 code units of a recovery passphrase before NFC normalization.
pub const MIN_RECOVERY_PASSPHRASE_UTF16_UNITS: usize = 1;
/// Maximum UTF-16 code units of a recovery passphrase before NFC normalization.
pub const MAX_RECOVERY_PASSPHRASE_UTF16_UNITS: usize = 1024;
/// Exact AES-256-GCM nonce length in bytes (96-bit).
pub const E2EE_NONCE_BYTES: usize = 12;
/// Exact 256-bit key / X25519 scalar / PRF salt length in bytes.
pub const E2EE_KEY_BYTES: usize = 32;
/// Exact Argon2id passphrase salt length in bytes (128-bit).
pub const RECOVERY_PASSPHRASE_SALT_BYTES: usize = 16;
/// Exact AES-256-GCM wrapped 32-byte secret + 16-byte tag length in bytes.
pub const E2EE_WRAPPED_32B_BYTES: usize = 48;
/// Exact WebAuthn challenge byte length (32 random bytes).
pub const WEBAUTHN_CHALLENGE_BYTES: usize = 32;

/// Canonical AEAD AAD `scope_id` used for all revision-level encrypted
/// artifacts (`project`, `top`, `bottom`, `model`, `bom`) (1.14).
///
/// Because a `.sparksmith` revision is identified by the SHA-256 of its own
/// ciphertext, that hash cannot be fed back into the AEAD AAD before
/// encryption. Both Desktop and Hub WebCrypto therefore authenticate every
/// revision asset with this constant scope plus its [`E2eeBlobKind`] and
/// `key_epoch`.
pub const E2EE_REVISION_SCOPE: &str = "revision";

/// HTTP response header carrying the serialized [`E2eeEnvelope`] JSON on
/// `GET /v1/web/projects/{publisher}/{project}/boards/{board}/e2ee/blobs/{sha256}/{asset}`
/// (1.14).
pub const E2EE_ENVELOPE_HEADER: &str = "x-sparksmith-e2ee-envelope";

/// AEAD cipher used to encrypt private PCB artifacts (1.9).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum E2eeCipher {
    /// AES-256-GCM (hardware AES-NI on desktop, native WebCrypto in browser).
    #[default]
    Aes256Gcm,
}

impl E2eeCipher {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Aes256Gcm => "aes256_gcm",
        }
    }

    pub fn parse(word: &str) -> Option<Self> {
        match word {
            "aes256_gcm" => Some(Self::Aes256Gcm),
            _ => None,
        }
    }
}

impl fmt::Display for E2eeCipher {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Kind of encrypted blob bound into the AEAD Associated Data (AAD) so
/// ciphertexts cannot be swapped across artifact slots (1.9).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum E2eeBlobKind {
    Project,
    ChangeSet,
    PreviewGlb,
    PreviewPng,
    Bom,
    Scorecard,
    ReviewNote,
    ResearchDoc,
    EcoMetadata,
    CollabFrame,
    AssemblyGlb,
    MechanicalBlob,
    AssemblyManifest,
}

impl E2eeBlobKind {
    pub const ALL: [Self; 13] = [
        Self::Project,
        Self::ChangeSet,
        Self::PreviewGlb,
        Self::PreviewPng,
        Self::Bom,
        Self::Scorecard,
        Self::ReviewNote,
        Self::ResearchDoc,
        Self::EcoMetadata,
        Self::CollabFrame,
        Self::AssemblyGlb,
        Self::MechanicalBlob,
        Self::AssemblyManifest,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Project => "project",
            Self::ChangeSet => "change_set",
            Self::PreviewGlb => "preview_glb",
            Self::PreviewPng => "preview_png",
            Self::Bom => "bom",
            Self::Scorecard => "scorecard",
            Self::ReviewNote => "review_note",
            Self::ResearchDoc => "research_doc",
            Self::EcoMetadata => "eco_metadata",
            Self::CollabFrame => "collab_frame",
            Self::AssemblyGlb => "assembly_glb",
            Self::MechanicalBlob => "mechanical_blob",
            Self::AssemblyManifest => "assembly_manifest",
        }
    }

    pub fn parse(word: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|k| k.as_str() == word)
    }
}

impl fmt::Display for E2eeBlobKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Deterministic canonical AEAD Associated Data (AAD) string binding a
/// ciphertext to its project, scope (e.g. revision, note, doc, or room id),
/// blob kind, and key epoch (1.9).
pub fn aad(project_id: &str, scope_id: &str, kind: E2eeBlobKind, key_epoch: u32) -> String {
    format!("sparksmith-e2ee-v1|{project_id}|{scope_id}|{kind}|{key_epoch}")
}

/// Deterministic canonical AEAD Associated Data (AAD) string for any encrypted
/// asset belonging to a board revision (`"sparksmith-e2ee-v1|{publisher}/{project}|revision|{kind}|{key_epoch}"`,
/// 1.14).
pub fn revision_aad(publisher: &str, project: &str, kind: E2eeBlobKind, key_epoch: u32) -> String {
    let project_id = format!("{publisher}/{project}");
    aad(&project_id, E2EE_REVISION_SCOPE, kind, key_epoch)
}

/// Asset slot served by the board-scoped encrypted preview blob route
/// (`GET /v1/web/projects/{publisher}/{project}/boards/{board}/e2ee/blobs/{sha256}/{asset}`,
/// 1.14).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum E2eeBlobAsset {
    /// Encrypted `.sparksmith` board file (`"file"`).
    File,
    /// Encrypted top PNG render (`"top"`).
    Top,
    /// Encrypted bottom PNG render (`"bottom"`).
    Bottom,
    /// Encrypted 3D GLB preview (`"model"`).
    Model,
    /// Encrypted BOM JSON (`"bom"`).
    Bom,
}

impl E2eeBlobAsset {
    pub const ALL: [Self; 5] = [Self::File, Self::Top, Self::Bottom, Self::Model, Self::Bom];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::File => "file",
            Self::Top => "top",
            Self::Bottom => "bottom",
            Self::Model => "model",
            Self::Bom => "bom",
        }
    }

    pub fn parse(word: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|a| a.as_str() == word)
    }

    /// The [`E2eeBlobKind`] bound into this asset's AEAD AAD and [`E2eeEnvelope`].
    pub fn blob_kind(self) -> E2eeBlobKind {
        match self {
            Self::File => E2eeBlobKind::Project,
            Self::Top | Self::Bottom => E2eeBlobKind::PreviewPng,
            Self::Model => E2eeBlobKind::PreviewGlb,
            Self::Bom => E2eeBlobKind::Bom,
        }
    }

    /// Maximum ciphertext byte size accepted or served for this asset.
    pub fn max_bytes(self) -> u64 {
        match self {
            Self::File => MAX_PROJECT_BYTES as u64,
            Self::Top | Self::Bottom => MAX_RENDER_BYTES as u64,
            Self::Model => MAX_PREVIEW_MODEL_BYTES as u64,
            Self::Bom => MAX_BOM_BYTES,
        }
    }
}

impl fmt::Display for E2eeBlobAsset {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Deterministic canonical AEAD AAD string for one [`E2eeBlobAsset`] of a board
/// revision, binding both the board slug and the exact asset slot.
pub fn revision_aad_for_asset(
    publisher: &str,
    project: &str,
    board: &str,
    asset: E2eeBlobAsset,
    key_epoch: u32,
) -> String {
    format!(
        "sparksmith-e2ee-v2|{publisher}/{project}|board:{board}|{E2EE_REVISION_SCOPE}|{asset}|{}|{key_epoch}",
        asset.blob_kind()
    )
}

/// Metadata header describing an encrypted blob stored or relayed by Hub (1.9).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct E2eeEnvelope {
    /// Must be [`E2EE_ENVELOPE_VERSION`] (`2`).
    pub version: u8,
    pub cipher: E2eeCipher,
    pub key_epoch: u32,
    /// Base64-encoded AEAD nonce (96-bit for AES-256-GCM).
    pub nonce_b64: String,
    pub blob_kind: E2eeBlobKind,
}

impl E2eeEnvelope {
    /// Validate envelope version and canonical 96-bit Base64 nonce.
    pub fn check(&self) -> Result<()> {
        if self.version != E2EE_ENVELOPE_VERSION {
            return Err(Error::Invalid(format!(
                "E2EE envelope version {} is not supported ({E2EE_ENVELOPE_VERSION} is)",
                self.version
            )));
        }
        check_non_empty_field(&self.nonce_b64, MAX_E2EE_FIELD_BYTES, "nonce_b64")?;
        let _ = decode_exact_b64::<E2EE_NONCE_BYTES>(&self.nonce_b64, "nonce_b64")?;
        Ok(())
    }
}

/// Per-asset AEAD envelopes for an end-to-end encrypted board revision (1.14).
///
/// Each encrypted artifact carries its own independent nonce and
/// [`E2eeBlobKind`] envelope so browser WebCrypto previews and local history
/// comparisons can decrypt every asset independently without reusing the
/// `.sparksmith` file's envelope.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct E2eeRevisionEnvelopes {
    /// Envelope for the encrypted `.sparksmith` board file (`blob_kind == Project`).
    pub project: E2eeEnvelope,
    /// Envelope for the encrypted top PNG render (`blob_kind == PreviewPng`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub top: Option<E2eeEnvelope>,
    /// Envelope for the encrypted bottom PNG render (`blob_kind == PreviewPng`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bottom: Option<E2eeEnvelope>,
    /// Envelope for the encrypted 3D GLB preview (`blob_kind == PreviewGlb`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<E2eeEnvelope>,
    /// Envelope for the encrypted BOM JSON (`blob_kind == Bom`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bom: Option<E2eeEnvelope>,
}

impl E2eeRevisionEnvelopes {
    /// Look up the envelope corresponding to `asset`, if present.
    pub fn for_asset(&self, asset: E2eeBlobAsset) -> Option<&E2eeEnvelope> {
        match asset {
            E2eeBlobAsset::File => Some(&self.project),
            E2eeBlobAsset::Top => self.top.as_ref(),
            E2eeBlobAsset::Bottom => self.bottom.as_ref(),
            E2eeBlobAsset::Model => self.model.as_ref(),
            E2eeBlobAsset::Bom => self.bom.as_ref(),
        }
    }

    /// Validate every present envelope, enforce expected `blob_kind` per slot,
    /// require a single consistent `key_epoch`, and refuse reused nonces across
    /// assets.
    pub fn check(&self) -> Result<()> {
        self.project.check()?;
        if self.project.blob_kind != E2eeBlobKind::Project {
            return Err(Error::Invalid(format!(
                "e2ee_assets.project must have blob_kind 'project', got '{}'",
                self.project.blob_kind
            )));
        }
        let epoch = self.project.key_epoch;
        let mut nonces = BTreeSet::new();
        nonces.insert(self.project.nonce_b64.as_str());

        let slots = [
            ("top", E2eeBlobKind::PreviewPng, self.top.as_ref()),
            ("bottom", E2eeBlobKind::PreviewPng, self.bottom.as_ref()),
            ("model", E2eeBlobKind::PreviewGlb, self.model.as_ref()),
            ("bom", E2eeBlobKind::Bom, self.bom.as_ref()),
        ];
        for (name, expected_kind, env) in slots {
            let Some(env) = env else {
                continue;
            };
            env.check()?;
            if env.blob_kind != expected_kind {
                return Err(Error::Invalid(format!(
                    "e2ee_assets.{name} must have blob_kind '{expected_kind}', got '{}'",
                    env.blob_kind
                )));
            }
            if env.key_epoch != epoch {
                return Err(Error::Invalid(format!(
                    "e2ee_assets.{name} key_epoch {} does not match project key_epoch {epoch}",
                    env.key_epoch
                )));
            }
            if !nonces.insert(env.nonce_b64.as_str()) {
                return Err(Error::Invalid(format!(
                    "e2ee_assets.{name} reuses a nonce already present in another revision asset"
                )));
            }
        }
        Ok(())
    }
}

/// Recipient class for a wrapped per-project Data Encryption Key (1.9).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RecipientKind {
    /// Individual collaborator account X25519 key.
    Account,
    /// Offline company-held organization escrow X25519 key.
    OrgEscrow,
    /// Read-only link recipient whose key material lives in the URL `#fragment`.
    ShareLink,
}

impl RecipientKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Account => "account",
            Self::OrgEscrow => "org_escrow",
            Self::ShareLink => "share_link",
        }
    }

    pub fn parse(word: &str) -> Option<Self> {
        match word {
            "account" => Some(Self::Account),
            "org_escrow" => Some(Self::OrgEscrow),
            "share_link" => Some(Self::ShareLink),
            _ => None,
        }
    }
}

/// Per-recipient X25519-wrapped Data Encryption Key (DEK) for one project key
/// epoch (1.9).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct WrappedDek {
    pub recipient_kind: RecipientKind,
    /// Account id, org slug/id, or share-link token id.
    pub recipient_id: String,
    pub key_epoch: u32,
    /// Ephemeral X25519 public key (base64) used for ECDH key wrapping.
    pub ephemeral_x25519_pub_b64: String,
    /// AEAD nonce (base64) used to wrap the DEK.
    pub nonce_b64: String,
    /// AEAD-encrypted DEK ciphertext + tag (base64).
    pub wrapped_key_b64: String,
}

impl WrappedDek {
    /// Validate that all key-wrapping fields are present, within bounds, and
    /// canonical exact-length Base64 (`32`-byte X25519 pubkey, `12`-byte nonce,
    /// `48`-byte AES-256-GCM wrapped 32-byte DEK).
    pub fn check(&self) -> Result<()> {
        check_non_empty_field(&self.recipient_id, MAX_E2EE_FIELD_BYTES, "recipient_id")?;
        check_non_empty_field(
            &self.ephemeral_x25519_pub_b64,
            MAX_E2EE_FIELD_BYTES,
            "ephemeral_x25519_pub_b64",
        )?;
        let _ = decode_exact_b64::<E2EE_KEY_BYTES>(
            &self.ephemeral_x25519_pub_b64,
            "ephemeral_x25519_pub_b64",
        )?;
        check_non_empty_field(&self.nonce_b64, MAX_E2EE_FIELD_BYTES, "nonce_b64")?;
        let _ = decode_exact_b64::<E2EE_NONCE_BYTES>(&self.nonce_b64, "nonce_b64")?;
        check_non_empty_field(
            &self.wrapped_key_b64,
            MAX_E2EE_FIELD_BYTES,
            "wrapped_key_b64",
        )?;
        let _ =
            decode_exact_b64::<E2EE_WRAPPED_32B_BYTES>(&self.wrapped_key_b64, "wrapped_key_b64")?;
        Ok(())
    }
}

/// `GET` / `PUT /v1/projects/{publisher}/{project}/e2ee/deks` document (1.9,
/// extended in 1.14 with optimistic `expected_epoch` concurrency control).
///
/// Hub UPSERTs wrapped DEKs per `(recipient_kind, recipient_id, key_epoch)`
/// without deleting prior key epochs, so `deks` retains historical-epoch keys
/// needed to decrypt older revisions after a key rotation.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct WrappedDekList {
    #[serde(default)]
    pub deks: Vec<WrappedDek>,
    /// Optimistic concurrency guard on `PUT`: when set, the server verifies
    /// that the project's current active `key_epoch` equals `expected_epoch`
    /// (`0` for initial provisioning) and refuses stale/raced writes with
    /// `409 Conflict` ([`crate::status::codes::E2EE_EPOCH_CONFLICT`]) (1.14).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected_epoch: Option<u32>,
}

impl WrappedDekList {
    /// Iterate over wrapped DEKs matching `key_epoch` (current or historical).
    pub fn for_epoch(&self, key_epoch: u32) -> impl Iterator<Item = &WrappedDek> {
        self.deks.iter().filter(move |d| d.key_epoch == key_epoch)
    }

    /// Validate list length and each wrapped DEK entry.
    pub fn check(&self) -> Result<()> {
        if self.deks.len() > MAX_WRAPPED_DEKS {
            return Err(Error::TooLarge(format!(
                "a project carries at most {MAX_WRAPPED_DEKS} wrapped DEKs"
            )));
        }
        for dek in &self.deks {
            dek.check()?;
        }
        Ok(())
    }
}

/// `GET` / `PUT /v1/projects/{publisher}/{project}/e2ee/policy` document (1.9,
/// extended in 1.14 with optimistic `expected_epoch` concurrency control).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProjectE2eePolicy {
    /// Whether Zero-Knowledge E2EE is enabled for this project.
    #[serde(default)]
    pub enabled: bool,
    /// Opt-in flag allowing signed-in collaborators to decrypt previews locally
    /// in browser RAM via WebCrypto (`false` for strict desktop-only NDA boards).
    #[serde(default)]
    pub allow_browser_preview: bool,
    /// Current active DEK epoch (`0` before E2EE is initialized).
    #[serde(default)]
    pub key_epoch: u32,
    /// Optional company-held offline org escrow X25519 public key (base64).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub org_escrow_pubkey_b64: Option<String>,
    /// Optimistic concurrency guard on `PUT`: when set, the server verifies
    /// that the project's current active `key_epoch` equals `expected_epoch`
    /// and refuses stale/raced updates with `409 Conflict`
    /// ([`crate::status::codes::E2EE_EPOCH_CONFLICT`]) (1.14).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected_epoch: Option<u32>,
}

impl ProjectE2eePolicy {
    /// Validate optional escrow public key bounds and canonical 32-byte Base64.
    pub fn check(&self) -> Result<()> {
        if let Some(escrow) = &self.org_escrow_pubkey_b64 {
            check_non_empty_field(escrow, MAX_E2EE_FIELD_BYTES, "org_escrow_pubkey_b64")?;
            let _ = decode_exact_b64::<E2EE_KEY_BYTES>(escrow, "org_escrow_pubkey_b64")?;
        }
        Ok(())
    }
}

/// Atomic E2EE initialization payload attached to
/// [`crate::project::CreateProjectRequest`] (`POST /v1/projects`, 1.14).
///
/// Creates a brand-new private project, enables its [`ProjectE2eePolicy`], and
/// provisions its initial epoch [`WrappedDekList`] in a single atomic
/// transaction without ever requiring a plaintext first upload.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct E2eeProjectInit {
    pub policy: ProjectE2eePolicy,
    pub deks: WrappedDekList,
}

impl E2eeProjectInit {
    /// Validate atomic project E2EE initialization invariants: E2EE must be
    /// enabled with `key_epoch >= 1` and at least one wrapped DEK for that
    /// epoch.
    pub fn check(&self) -> Result<()> {
        self.policy.check()?;
        self.deks.check()?;
        if !self.policy.enabled {
            return Err(Error::Invalid(
                "e2ee_init policy must have enabled = true".into(),
            ));
        }
        if self.policy.key_epoch == 0 {
            return Err(Error::Invalid(
                "e2ee_init policy.key_epoch must be at least 1".into(),
            ));
        }
        if self.deks.deks.is_empty() {
            return Err(Error::Invalid(
                "e2ee_init must include at least one wrapped DEK".into(),
            ));
        }
        if self.deks.deks.iter().any(|d| d.key_epoch == 0) {
            return Err(Error::Invalid(
                "e2ee_init wrapped DEKs must have key_epoch >= 1".into(),
            ));
        }
        if !self
            .deks
            .deks
            .iter()
            .any(|d| d.key_epoch == self.policy.key_epoch)
        {
            return Err(Error::Invalid(format!(
                "e2ee_init must include at least one wrapped DEK for key_epoch {}",
                self.policy.key_epoch
            )));
        }
        if self.policy.org_escrow_pubkey_b64.is_some()
            && !self
                .deks
                .for_epoch(self.policy.key_epoch)
                .any(|d| d.recipient_kind == RecipientKind::OrgEscrow)
        {
            return Err(Error::Invalid(format!(
                "e2ee_init with org_escrow_pubkey_b64 must include an org_escrow wrapped DEK for key_epoch {}",
                self.policy.key_epoch
            )));
        }
        Ok(())
    }
}

/// Kind of recovery slot in [`AccountRecoveryDescriptor`] (contract 1.16).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RecoverySlotKind {
    /// WebAuthn Level 3 PRF extension slot (`"passkey_prf"`).
    PasskeyPrf,
    /// Argon2id passphrase slot (`"passphrase"`).
    Passphrase,
}

impl RecoverySlotKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::PasskeyPrf => "passkey_prf",
            Self::Passphrase => "passphrase",
        }
    }

    pub fn parse(word: &str) -> Option<Self> {
        match word {
            "passkey_prf" => Some(Self::PasskeyPrf),
            "passphrase" => Some(Self::Passphrase),
            _ => None,
        }
    }
}

impl fmt::Display for RecoverySlotKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// One browser-unlockable recovery slot wrapping the 32-byte account recovery
/// key (`account-recovery-v1`, contract 1.16).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum RecoverySlot {
    /// WebAuthn PRF recovery slot: HKDF-SHA-256 over 32-byte PRF result with
    /// decoded `prf_salt_b64` as salt and `slot_aad` as info.
    PasskeyPrf {
        /// Unpadded Base64url WebAuthn credential ID.
        credential_id_b64url: String,
        /// Relying Party ID (configured Hub hostname, e.g. `"hub.sparksmith.io"`).
        rp_id: String,
        /// Standard padded Base64 32-byte PRF evaluation salt.
        prf_salt_b64: String,
        /// Standard padded Base64 48-byte AES-256-GCM ciphertext (32B key + 16B tag).
        wrapped_recovery_key_b64: String,
        /// Standard padded Base64 12-byte AES-256-GCM nonce.
        nonce_b64: String,
    },
    /// Passphrase recovery slot: fixed [`ARGON2ID_64M_V1_PROFILE`] KDF over
    /// NFC-normalized UTF-8 passphrase (1–1024 UTF-16 code units before NFC,
    /// without trimming) and random 16-byte salt.
    Passphrase {
        /// Must equal [`ARGON2ID_64M_V1_PROFILE`] (`"argon2id-64m-v1"`).
        kdf_profile: String,
        /// Standard padded Base64 16-byte Argon2id salt.
        salt_b64: String,
        /// Standard padded Base64 48-byte AES-256-GCM ciphertext (32B key + 16B tag).
        wrapped_recovery_key_b64: String,
        /// Standard padded Base64 12-byte AES-256-GCM nonce.
        nonce_b64: String,
    },
}

impl RecoverySlot {
    /// Slot kind discriminant.
    pub fn kind(&self) -> RecoverySlotKind {
        match self {
            Self::PasskeyPrf { .. } => RecoverySlotKind::PasskeyPrf,
            Self::Passphrase { .. } => RecoverySlotKind::Passphrase,
        }
    }

    /// Validate slot crypto profile, identifier encoding, and exact byte lengths.
    pub fn check(&self) -> Result<()> {
        match self {
            Self::PasskeyPrf {
                credential_id_b64url,
                rp_id,
                prf_salt_b64,
                wrapped_recovery_key_b64,
                nonce_b64,
            } => {
                check_b64url_bounded(credential_id_b64url, 1, 1024, "credential_id_b64url")?;
                check_rp_id(rp_id)?;
                let _ = decode_exact_b64::<E2EE_KEY_BYTES>(prf_salt_b64, "prf_salt_b64")?;
                let _ = decode_exact_b64::<E2EE_WRAPPED_32B_BYTES>(
                    wrapped_recovery_key_b64,
                    "wrapped_recovery_key_b64",
                )?;
                let _ = decode_exact_b64::<E2EE_NONCE_BYTES>(nonce_b64, "nonce_b64")?;
                Ok(())
            }
            Self::Passphrase {
                kdf_profile,
                salt_b64,
                wrapped_recovery_key_b64,
                nonce_b64,
            } => {
                if kdf_profile != ARGON2ID_64M_V1_PROFILE {
                    return Err(Error::Invalid(format!(
                        "unsupported passphrase kdf_profile '{kdf_profile}' (expected '{ARGON2ID_64M_V1_PROFILE}')"
                    )));
                }
                let _ = decode_exact_b64::<RECOVERY_PASSPHRASE_SALT_BYTES>(salt_b64, "salt_b64")?;
                let _ = decode_exact_b64::<E2EE_WRAPPED_32B_BYTES>(
                    wrapped_recovery_key_b64,
                    "wrapped_recovery_key_b64",
                )?;
                let _ = decode_exact_b64::<E2EE_NONCE_BYTES>(nonce_b64, "nonce_b64")?;
                Ok(())
            }
        }
    }
}

/// Structured browser vault recovery descriptor (`account-recovery-v1`, contract 1.16).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AccountRecoveryDescriptor {
    /// Must be [`ACCOUNT_RECOVERY_VERSION`] (`1`).
    pub version: u8,
    /// Must be [`ACCOUNT_RECOVERY_SUITE`] (`"account-recovery-v1"`).
    pub suite: String,
    /// Account identifier derived from the authenticated session (strict ASCII).
    pub account_id: String,
    /// Immutable unpadded Base64url identifier for this account key generation.
    pub key_id: String,
    /// Standard padded Base64 12-byte AES-256-GCM nonce used for `recovery_blob_b64`.
    pub nonce_b64: String,
    /// One or two recovery slots (at most one per [`RecoverySlotKind`]).
    pub slots: Vec<RecoverySlot>,
}

impl AccountRecoveryDescriptor {
    /// Validate descriptor version, suite, identifiers, nonce, and slots.
    pub fn check(&self) -> Result<()> {
        if self.version != ACCOUNT_RECOVERY_VERSION {
            return Err(Error::Invalid(format!(
                "unsupported account recovery version {} (expected {ACCOUNT_RECOVERY_VERSION})",
                self.version
            )));
        }
        if self.suite != ACCOUNT_RECOVERY_SUITE {
            return Err(Error::Invalid(format!(
                "unsupported account recovery suite '{}' (expected '{ACCOUNT_RECOVERY_SUITE}')",
                self.suite
            )));
        }
        check_recovery_ascii_ident(&self.account_id, 128, "account_id")?;
        check_recovery_key_id(&self.key_id)?;
        let _ = decode_exact_b64::<E2EE_NONCE_BYTES>(&self.nonce_b64, "recovery.nonce_b64")?;
        if self.slots.is_empty() {
            return Err(Error::Invalid(
                "account recovery descriptor must include at least one slot".into(),
            ));
        }
        if self.slots.len() > MAX_RECOVERY_SLOTS {
            return Err(Error::TooLarge(format!(
                "account recovery descriptor supports at most {MAX_RECOVERY_SLOTS} slots"
            )));
        }
        let mut seen = BTreeSet::new();
        for slot in &self.slots {
            slot.check()?;
            if !seen.insert(slot.kind()) {
                return Err(Error::Invalid(format!(
                    "duplicate recovery slot kind '{}'",
                    slot.kind()
                )));
            }
        }
        Ok(())
    }
}

/// Canonical JSON context `C` for `account-recovery-v1`:
/// compact JSON serialization of `["account-recovery-v1",account_id,key_id,x25519_pub_b64]`.
///
/// Enforces strict ASCII `[A-Za-z0-9+/=_-]` identifiers and a canonical 32-byte
/// padded Base64 `x25519_pub_b64` so Rust `serde_json::to_string` and JavaScript
/// `JSON.stringify` always produce byte-identical UTF-8 bytes.
pub fn account_recovery_context(
    account_id: &str,
    key_id: &str,
    x25519_pub_b64: &str,
) -> Result<String> {
    check_recovery_ascii_ident(account_id, 128, "account_id")?;
    check_recovery_key_id(key_id)?;
    let _ = decode_exact_b64::<E2EE_KEY_BYTES>(x25519_pub_b64, "x25519_pub_b64")?;
    serde_json::to_string(&[ACCOUNT_RECOVERY_SUITE, account_id, key_id, x25519_pub_b64])
        .map_err(Error::from)
}

/// Canonical AEAD AAD for one `account-recovery-v1` slot: `C + "|" + kind`.
pub fn account_recovery_slot_aad(
    account_id: &str,
    key_id: &str,
    x25519_pub_b64: &str,
    kind: RecoverySlotKind,
) -> Result<String> {
    let context = account_recovery_context(account_id, key_id, x25519_pub_b64)?;
    Ok(format!("{context}|{}", kind.as_str()))
}

/// WebAuthn passkey ceremony operation (`POST /v1/account/e2ee/passkeys/challenges`, contract 1.16).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PasskeyChallengeOperation {
    /// Register a new PRF-capable WebAuthn credential.
    Register,
    /// Unlock the browser vault with an existing registered credential.
    Unlock,
}

impl PasskeyChallengeOperation {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Register => "register",
            Self::Unlock => "unlock",
        }
    }

    pub fn parse(word: &str) -> Option<Self> {
        match word {
            "register" => Some(Self::Register),
            "unlock" => Some(Self::Unlock),
            _ => None,
        }
    }
}

/// `POST /v1/account/e2ee/passkeys/challenges` request (contract 1.16).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PasskeyChallengeRequest {
    pub operation: PasskeyChallengeOperation,
    pub key_id: String,
    /// Required for `operation == Unlock`, omitted for `operation == Register`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub credential_id_b64url: Option<String>,
}

impl PasskeyChallengeRequest {
    pub fn check(&self) -> Result<()> {
        check_recovery_key_id(&self.key_id)?;
        match (self.operation, self.credential_id_b64url.as_deref()) {
            (PasskeyChallengeOperation::Register, None) => Ok(()),
            (PasskeyChallengeOperation::Register, Some(_)) => Err(Error::Invalid(
                "register passkey challenge must not include credential_id_b64url".into(),
            )),
            (PasskeyChallengeOperation::Unlock, None) => Err(Error::Invalid(
                "unlock passkey challenge requires credential_id_b64url".into(),
            )),
            (PasskeyChallengeOperation::Unlock, Some(cid)) => {
                check_b64url_bounded(cid, 1, 1024, "credential_id_b64url")
            }
        }
    }
}

/// `POST /v1/account/e2ee/passkeys/challenges` 200 reply (contract 1.16).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PasskeyChallengeReply {
    pub id: String,
    pub account_id: String,
    pub key_id: String,
    /// Present for `unlock` challenges.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub credential_id_b64url: Option<String>,
    /// Unpadded Base64url 32-byte WebAuthn challenge.
    pub challenge_b64url: String,
    pub rp_id: String,
    /// Present for `register` challenges (e.g. `"Sparksmith Hub"`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rp_name: Option<String>,
    /// Present for `register` challenges (unpadded Base64url user handle, <= 64 bytes).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub user_handle_b64url: Option<String>,
    /// COSE algorithm IDs for `register` challenges (e.g. `[-7, -257]`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub algorithms: Vec<i32>,
    /// Must be `"required"`.
    pub user_verification: String,
    pub expires_at: u64,
}

impl PasskeyChallengeReply {
    pub fn check(&self) -> Result<()> {
        check_b64url_bounded(&self.id, 1, 128, "id")?;
        check_recovery_ascii_ident(&self.account_id, 128, "account_id")?;
        check_recovery_key_id(&self.key_id)?;
        if let Some(cid) = &self.credential_id_b64url {
            check_b64url_bounded(cid, 1, 1024, "credential_id_b64url")?;
        }
        let _ = decode_exact_b64url::<WEBAUTHN_CHALLENGE_BYTES>(
            &self.challenge_b64url,
            "challenge_b64url",
        )?;
        check_rp_id(&self.rp_id)?;
        if let Some(rp_name) = &self.rp_name {
            if rp_name.trim().is_empty() || rp_name.chars().any(char::is_control) {
                return Err(Error::Invalid(
                    "rp_name must be non-empty printable text".into(),
                ));
            }
            if rp_name.chars().count() > MAX_TITLE {
                return Err(Error::TooLarge(format!(
                    "rp_name exceeds {MAX_TITLE} characters"
                )));
            }
        }
        if let Some(handle) = &self.user_handle_b64url {
            check_b64url_bounded(handle, 1, 64, "user_handle_b64url")?;
        }
        if self.user_verification != "required" {
            return Err(Error::Invalid(format!(
                "passkey user_verification must be 'required', got '{}'",
                self.user_verification
            )));
        }
        if self.expires_at == 0 {
            return Err(Error::Invalid(
                "passkey challenge expires_at must be > 0".into(),
            ));
        }
        Ok(())
    }
}

/// `POST /v1/account/e2ee/passkeys/verify` request (contract 1.16).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PasskeyVerifyRequest {
    pub id: String,
    pub credential_id_b64url: String,
    pub client_data_json_b64url: String,
    /// Registration verification payload (`attestation_object_b64url`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub attestation_object_b64url: Option<String>,
    /// Unlock assertion verification payload (`authenticator_data_b64url`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub authenticator_data_b64url: Option<String>,
    /// Unlock assertion verification payload (`signature_b64url`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub signature_b64url: Option<String>,
}

impl PasskeyVerifyRequest {
    pub fn check(&self) -> Result<()> {
        check_b64url_bounded(&self.id, 1, 128, "id")?;
        check_b64url_bounded(&self.credential_id_b64url, 1, 1024, "credential_id_b64url")?;
        check_b64url_bounded(
            &self.client_data_json_b64url,
            1,
            MAX_WEBAUTHN_PAYLOAD_BYTES,
            "client_data_json_b64url",
        )?;
        match (
            self.attestation_object_b64url.as_deref(),
            self.authenticator_data_b64url.as_deref(),
            self.signature_b64url.as_deref(),
        ) {
            (Some(att), None, None) => check_b64url_bounded(
                att,
                1,
                MAX_WEBAUTHN_PAYLOAD_BYTES,
                "attestation_object_b64url",
            ),
            (None, Some(auth), Some(sig)) => {
                check_b64url_bounded(
                    auth,
                    1,
                    MAX_WEBAUTHN_PAYLOAD_BYTES,
                    "authenticator_data_b64url",
                )?;
                check_b64url_bounded(sig, 1, MAX_WEBAUTHN_PAYLOAD_BYTES, "signature_b64url")
            }
            _ => Err(Error::Invalid(
                "passkey verify request must carry either attestation_object_b64url (register) or both authenticator_data_b64url and signature_b64url (unlock)".into(),
            )),
        }
    }
}

/// `POST /v1/account/e2ee/passkeys/verify` 200 reply (contract 1.16).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PasskeyVerifyReply {
    pub verified: bool,
    pub credential_id_b64url: String,
}

impl PasskeyVerifyReply {
    pub fn check(&self) -> Result<()> {
        check_b64url_bounded(&self.credential_id_b64url, 1, 1024, "credential_id_b64url")
    }
}

fn is_zero_u64(v: &u64) -> bool {
    *v == 0
}

/// `GET` / `PUT /v1/account/e2ee/keys` document (1.9, extended in 1.16 with
/// structured `account-recovery-v1` descriptor and `expected_updated_at` CAS).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AccountE2eeKeys {
    /// Account's X25519 public key (standard padded base64, 32 bytes) for
    /// receiving wrapped project DEKs.
    pub x25519_pub_b64: String,
    /// Optional client-encrypted recovery backup blob (standard padded base64;
    /// exact 48-byte AES-256-GCM ciphertext when `recovery` is present);
    /// passphrase / PRF key never leaves the client.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recovery_blob_b64: Option<String>,
    /// Seconds since the Unix epoch when keys were last updated (returned by
    /// `GET`, omitted on `PUT`).
    #[serde(default, skip_serializing_if = "is_zero_u64")]
    pub updated_at: u64,
    /// Optional structured browser vault recovery descriptor (`account-recovery-v1`, 1.16).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recovery: Option<AccountRecoveryDescriptor>,
    /// Optimistic compare-and-swap guard on `PUT /v1/account/e2ee/keys` (`0` for
    /// first creation; server returns `409 e2ee.recovery_conflict` on mismatch, 1.16).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected_updated_at: Option<u64>,
}

impl AccountE2eeKeys {
    /// Validate public key, optional recovery blob, and optional
    /// `account-recovery-v1` descriptor invariants.
    pub fn check(&self) -> Result<()> {
        check_non_empty_field(&self.x25519_pub_b64, MAX_E2EE_FIELD_BYTES, "x25519_pub_b64")?;
        if let Some(recovery) = &self.recovery {
            let _ = decode_exact_b64::<E2EE_KEY_BYTES>(&self.x25519_pub_b64, "x25519_pub_b64")?;
            let Some(blob) = &self.recovery_blob_b64 else {
                return Err(Error::Invalid(
                    "recovery descriptor requires recovery_blob_b64".into(),
                ));
            };
            let _ = decode_exact_b64::<E2EE_WRAPPED_32B_BYTES>(blob, "recovery_blob_b64")?;
            recovery.check()?;
        } else if let Some(blob) = &self.recovery_blob_b64 {
            check_non_empty_field(blob, MAX_E2EE_RECOVERY_BLOB_BYTES, "recovery_blob_b64")?;
        }
        Ok(())
    }
}

pub(crate) fn decode_exact_b64<const N: usize>(value: &str, field: &str) -> Result<[u8; N]> {
    let raw = base64_decode(value).ok_or_else(|| {
        Error::Invalid(format!("{field} must be canonical standard padded Base64"))
    })?;
    raw.try_into().map_err(|v: Vec<u8>| {
        Error::Invalid(format!(
            "{field} must decode to exactly {N} bytes (got {})",
            v.len()
        ))
    })
}

pub(crate) fn decode_exact_b64url<const N: usize>(value: &str, field: &str) -> Result<[u8; N]> {
    let raw = base64url_decode(value)
        .ok_or_else(|| Error::Invalid(format!("{field} must be canonical unpadded Base64url")))?;
    raw.try_into().map_err(|v: Vec<u8>| {
        Error::Invalid(format!(
            "{field} must decode to exactly {N} bytes (got {})",
            v.len()
        ))
    })
}

pub(crate) fn check_b64url_bounded(
    value: &str,
    min_bytes: usize,
    max_bytes: usize,
    field: &str,
) -> Result<()> {
    if value.is_empty() {
        return Err(Error::Invalid(format!("{field} must not be empty")));
    }
    let max_chars = (max_bytes * 4).div_ceil(3);
    if value.len() > max_chars {
        return Err(Error::TooLarge(format!(
            "{field} exceeds {max_bytes} decoded bytes"
        )));
    }
    let raw = base64url_decode(value)
        .ok_or_else(|| Error::Invalid(format!("{field} must be canonical unpadded Base64url")))?;
    if raw.len() < min_bytes {
        return Err(Error::Invalid(format!(
            "{field} must decode to at least {min_bytes} bytes"
        )));
    }
    if raw.len() > max_bytes {
        return Err(Error::TooLarge(format!(
            "{field} exceeds {max_bytes} decoded bytes"
        )));
    }
    Ok(())
}

fn check_recovery_ascii_ident(value: &str, max_bytes: usize, field: &str) -> Result<()> {
    if value.is_empty() {
        return Err(Error::Invalid(format!("{field} must not be empty")));
    }
    if value.len() > max_bytes {
        return Err(Error::TooLarge(format!(
            "{field} exceeds {max_bytes} bytes"
        )));
    }
    if !value
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'/' | b'=' | b'_' | b'-'))
    {
        return Err(Error::Invalid(format!(
            "{field} must contain only ASCII [A-Za-z0-9+/=_-]"
        )));
    }
    Ok(())
}

fn check_recovery_key_id(key_id: &str) -> Result<()> {
    check_b64url_bounded(key_id, 1, 64, "key_id")
}

fn check_rp_id(rp_id: &str) -> Result<()> {
    if rp_id.is_empty() || rp_id.len() > 253 {
        return Err(Error::Invalid(format!("invalid rp_id '{rp_id}'")));
    }
    for label in rp_id.split('.') {
        if label.is_empty() || label.len() > 63 {
            return Err(Error::Invalid(format!("invalid rp_id '{rp_id}'")));
        }
        let bytes = label.as_bytes();
        if bytes[0] == b'-' || bytes[bytes.len() - 1] == b'-' {
            return Err(Error::Invalid(format!("invalid rp_id '{rp_id}'")));
        }
        if !bytes
            .iter()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || *b == b'-')
        {
            return Err(Error::Invalid(format!(
                "rp_id '{rp_id}' must be a lowercase DNS hostname"
            )));
        }
    }
    Ok(())
}

fn check_non_empty_field(value: &str, max_bytes: usize, field: &str) -> Result<()> {
    if value.trim().is_empty() {
        return Err(Error::Invalid(format!("{field} must not be empty")));
    }
    if value.len() > max_bytes {
        return Err(Error::TooLarge(format!(
            "{field} exceeds {max_bytes} bytes"
        )));
    }
    Ok(())
}
