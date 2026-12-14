//! Zero-Knowledge End-to-End Encryption (E2EE) wire types and validation
//! (B2-3, contract 1.9).
//!
//! Pure data and structural validation only: no cryptographic execution, no I/O,
//! and `wasm32`-clean. Clients encrypt `.sparksmith` files, typed `ChangeSet`
//! journals, 3D GLBs, PNG renders, BOMs, scorecards, review notes, research
//! docs, ECO metadata and live co-op frames locally with `AES-256-GCM` and
//! wrap per-project Data Encryption Keys (DEKs) with `X25519` per collaborator,
//! optional org escrow key, or share-link fragment key.
use crate::limits::{MAX_E2EE_FIELD_BYTES, MAX_E2EE_RECOVERY_BLOB_BYTES, MAX_WRAPPED_DEKS};
use crate::{Error, Result};
use serde::{Deserialize, Serialize};
use std::fmt;

/// Current [`E2eeEnvelope`] format version.
pub const E2EE_ENVELOPE_VERSION: u8 = 1;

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

/// `GET` / `PUT /v1/projects/{publisher}/{project}/e2ee/deks` document (1.9).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct WrappedDekList {
    #[serde(default)]
    pub deks: Vec<WrappedDek>,
}

impl WrappedDekList {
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

/// `GET` / `PUT /v1/projects/{publisher}/{project}/e2ee/policy` document (1.9).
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
