//! Zero-Knowledge End-to-End Encryption (E2EE) wire types and validation
//! (B2-3, contract 1.9).
//!
//! Pure data and structural validation only: no cryptographic execution, no I/O,
//! and `wasm32`-clean. Clients encrypt `.sparksmith` files, typed `ChangeSet`
//! journals, 3D GLBs, PNG renders, BOMs, scorecards, review notes, research
//! docs, ECO metadata and live co-op frames locally with `AES-256-GCM` and
//! wrap per-project Data Encryption Keys (DEKs) with `X25519` per collaborator,
//! optional org escrow key, or share-link fragment key.
use crate::limits::{
    MAX_BOM_BYTES, MAX_E2EE_FIELD_BYTES, MAX_E2EE_RECOVERY_BLOB_BYTES, MAX_PREVIEW_MODEL_BYTES,
    MAX_PROJECT_BYTES, MAX_RENDER_BYTES, MAX_WRAPPED_DEKS,
};
use crate::{Error, Result};
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;
use std::fmt;

/// Current [`E2eeEnvelope`] format version.
pub const E2EE_ENVELOPE_VERSION: u8 = 1;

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
/// revision (1.14).
pub fn revision_aad_for_asset(
    publisher: &str,
    project: &str,
    asset: E2eeBlobAsset,
    key_epoch: u32,
) -> String {
    revision_aad(publisher, project, asset.blob_kind(), key_epoch)
}

/// Metadata header describing an encrypted blob stored or relayed by Hub (1.9).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct E2eeEnvelope {
    /// Must be [`E2EE_ENVELOPE_VERSION`] (`1`).
    pub version: u8,
    pub cipher: E2eeCipher,
    pub key_epoch: u32,
    /// Base64-encoded AEAD nonce (96-bit for AES-256-GCM).
    pub nonce_b64: String,
    pub blob_kind: E2eeBlobKind,
}

impl E2eeEnvelope {
    /// Validate envelope version and nonce bounds.
    pub fn check(&self) -> Result<()> {
        if self.version != E2EE_ENVELOPE_VERSION {
            return Err(Error::Invalid(format!(
                "E2EE envelope version {} is not supported ({E2EE_ENVELOPE_VERSION} is)",
                self.version
            )));
        }
        check_non_empty_field(&self.nonce_b64, MAX_E2EE_FIELD_BYTES, "nonce_b64")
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
    /// Validate that all key-wrapping fields are present and within bounds.
    pub fn check(&self) -> Result<()> {
        check_non_empty_field(&self.recipient_id, MAX_E2EE_FIELD_BYTES, "recipient_id")?;
        check_non_empty_field(
            &self.ephemeral_x25519_pub_b64,
            MAX_E2EE_FIELD_BYTES,
            "ephemeral_x25519_pub_b64",
        )?;
        check_non_empty_field(&self.nonce_b64, MAX_E2EE_FIELD_BYTES, "nonce_b64")?;
        check_non_empty_field(
            &self.wrapped_key_b64,
            MAX_E2EE_FIELD_BYTES,
            "wrapped_key_b64",
        )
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
    /// Validate optional escrow public key bounds.
    pub fn check(&self) -> Result<()> {
        if let Some(escrow) = &self.org_escrow_pubkey_b64 {
            check_non_empty_field(escrow, MAX_E2EE_FIELD_BYTES, "org_escrow_pubkey_b64")?;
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

/// `GET` / `PUT /v1/account/e2ee/keys` document (1.9).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AccountE2eeKeys {
    /// Account's X25519 public key (base64) for receiving wrapped project DEKs.
    pub x25519_pub_b64: String,
    /// Optional client-encrypted recovery backup blob (Argon2id + AEAD, base64);
    /// passphrase never leaves the client.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recovery_blob_b64: Option<String>,
    /// Seconds since the Unix epoch when keys were last updated.
    #[serde(default)]
    pub updated_at: u64,
}

impl AccountE2eeKeys {
    /// Validate public key and optional recovery blob bounds.
    pub fn check(&self) -> Result<()> {
        check_non_empty_field(&self.x25519_pub_b64, MAX_E2EE_FIELD_BYTES, "x25519_pub_b64")?;
        if let Some(blob) = &self.recovery_blob_b64 {
            check_non_empty_field(blob, MAX_E2EE_RECOVERY_BLOB_BYTES, "recovery_blob_b64")?;
        }
        Ok(())
    }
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
