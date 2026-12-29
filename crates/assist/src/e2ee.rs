//! Local Zero-Knowledge End-to-End Encryption (E2EE) for private PCB projects
//! (`sparksmith-hub-contract` 1.9).
//!
//! Pure Rust (`#![forbid(unsafe_code)]`), using audited RustCrypto crates:
//! - `X25519` (`x25519-dalek`) for per-account identity keys & ephemeral ECDH
//! - `HKDF-SHA256` (`hkdf` + `sha2`) for domain-separated key-wrapping KEK derivation
//! - `AES-256-GCM` (`aes-gcm`) for authenticated encryption of `.sparksmith` files,
//!   previews, BOM blobs, and wrapped per-project Data Encryption Keys (DEKs)
//! - Exact canonical AAD from [`sparksmith_hub_contract::e2ee::aad`]
//! - OS Keychain storage via [`crate::model::keys::Keychain`] under
//!   [`E2EE_KEYCHAIN_SERVICE`] (private keys are NEVER written to settings JSON).
use crate::hub_review::{HubError, HubTransport};
use crate::model::Endpoint;
use crate::model::keys::{Keychain, Secret, Store};
use aes_gcm::aead::{Aead, KeyInit, Payload};
use aes_gcm::{Aes256Gcm, Nonce};
use argon2::{
    Algorithm as Argon2Algorithm, Argon2, Params as Argon2Params, Version as Argon2Version,
};
use base64::Engine as _;
use base64::engine::general_purpose::{STANDARD as B64, URL_SAFE_NO_PAD as B64URL};
use hkdf::Hkdf;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use sparksmith_hub_contract::e2ee::{
    ACCOUNT_RECOVERY_SUITE, ACCOUNT_RECOVERY_VERSION, ARGON2ID_64M_V1_LANES,
    ARGON2ID_64M_V1_MEMORY_KIB, ARGON2ID_64M_V1_OUTPUT_BYTES, ARGON2ID_64M_V1_PASSES,
    ARGON2ID_64M_V1_PROFILE, AccountE2eeKeys, AccountRecoveryDescriptor, E2EE_ENVELOPE_VERSION,
    E2EE_REVISION_SCOPE as CONTRACT_REVISION_SCOPE, E2eeBlobAsset, E2eeBlobKind, E2eeCipher,
    E2eeEnvelope, E2eeRevisionEnvelopes, MAX_RECOVERY_PASSPHRASE_UTF16_UNITS,
    MIN_RECOVERY_PASSPHRASE_UTF16_UNITS, ProjectE2eePolicy, RECOVERY_PASSPHRASE_SALT_BYTES,
    RecipientKind, RecoverySlot, RecoverySlotKind, WrappedDek, WrappedDekList, aad,
    account_recovery_context, account_recovery_slot_aad, revision_aad_for_asset,
};
use sparksmith_hub_contract::hash::bytes_hash;
use sparksmith_hub_contract::ids::{BoardSlug, ContentHash};
use sparksmith_hub_contract::project::{MilestoneList, MilestoneTag, ProjectRef};
use sparksmith_hub_contract::publish::{EntryName, PublisherSlug};
use sparksmith_hub_contract::route::Route;
use sparksmith_hub_contract::snapshot::{
    SNAPSHOT_EXPORT_KEY_BYTES, SNAPSHOT_PIN_PROFILE, SealSnapshotShareRequest, SnapshotId,
    SnapshotInfoReply, SnapshotManifest, SnapshotManifestAsset, SnapshotManifestEnvelope,
    SnapshotSealedAsset, SnapshotUnlockMode, snapshot_asset_aad, snapshot_context,
    snapshot_manifest_aad,
};
use std::collections::{BTreeMap, BTreeSet};
use unicode_normalization::UnicodeNormalization;
use x25519_dalek::{PublicKey, StaticSecret};
use zeroize::{Zeroize, ZeroizeOnDrop};

pub use sparksmith_hub_contract::e2ee::{
    AccountE2eeKeys as HubAccountE2eeKeys,
    AccountRecoveryDescriptor as HubAccountRecoveryDescriptor,
    E2EE_ENVELOPE_HEADER as HUB_E2EE_ENVELOPE_HEADER, E2eeBlobAsset as HubE2eeBlobAsset,
    E2eeBlobKind as HubE2eeBlobKind, E2eeCipher as HubE2eeCipher, E2eeEnvelope as HubE2eeEnvelope,
    E2eeProjectInit as HubE2eeProjectInit, E2eeRevisionEnvelopes as HubE2eeRevisionEnvelopes,
    ProjectE2eePolicy as HubProjectE2eePolicy, RecipientKind as HubRecipientKind,
    RecoverySlot as HubRecoverySlot, RecoverySlotKind as HubRecoverySlotKind,
    WrappedDek as HubWrappedDek, WrappedDekList as HubWrappedDekList,
    account_recovery_context as hub_account_recovery_context,
    account_recovery_slot_aad as hub_account_recovery_slot_aad, revision_aad as hub_revision_aad,
    revision_aad_for_asset as hub_revision_aad_for_asset,
};
pub use sparksmith_hub_contract::project::{MilestoneStage, MilestoneTag as HubMilestoneTag};
pub use sparksmith_hub_contract::snapshot::{
    CreateSnapshotShareReply, CreateSnapshotShareRequest, RevokeSnapshotShareReply,
    SealSnapshotShareReply, SnapshotAssetUploadReply, SnapshotShareListReply, SnapshotShareState,
    SnapshotShareSummary, snapshot_asset_aad as hub_snapshot_asset_aad,
    snapshot_context as hub_snapshot_context, snapshot_manifest_aad as hub_snapshot_manifest_aad,
};

/// Keychain service name for per-registry X25519 E2EE account private keys.
/// Secrets are stored only in the OS keychain, never in settings JSON.
pub const E2EE_KEYCHAIN_SERVICE: &str = "sparksmith-e2ee";

/// Keychain service name for archived previous X25519 E2EE account private keys.
///
/// Stored separately from [`E2EE_KEYCHAIN_SERVICE`] so existing single-keypair
/// keychain entries remain 100% backward-compatible with older desktop builds
/// and crash-safe during key rotation (`SYNC-01`).
pub const E2EE_KEYCHAIN_ARCHIVE_SERVICE: &str = "sparksmith-e2ee-archive";

/// Maximum number of archived previous X25519 keypairs retained per Hub URL in
/// the OS keychain. Sized to stay safely below Windows Credential Manager's
/// 2,560-byte blob limit without silently discarding older decryption keys.
pub const MAX_ARCHIVED_KEYPAIRS: usize = 32;

const KEYCHAIN_ARCHIVE_VERSION: u8 = 1;

/// Canonical AAD scope identifier used when encrypting/decrypting project
/// revision blobs (`E2eeBlobKind::Project`, previews, BOM).
pub const E2EE_REVISION_SCOPE: &str = CONTRACT_REVISION_SCOPE;

/// AES-256-GCM nonce length (96 bits / 12 bytes).
pub const NONCE_LEN: usize = 12;
/// 256-bit key length (32 bytes) for DEKs and X25519 secrets.
pub const KEY_LEN: usize = 32;

const DEK_WRAP_SALT: &[u8] = b"sparksmith-e2ee-dek-wrap-v1";
const HEX_RECOVERY_PREFIX: &str = "SSK1";

/// 64 distinct lowercase adjectives/prefixes (6 bits) for 24-word recovery phrases.
const WORD_PREFIXES: [&str; 64] = [
    "amber", "apex", "arc", "ash", "atlas", "azure", "basalt", "birch", "bolt", "brass", "breeze",
    "cedar", "chalk", "cinder", "cobalt", "copper", "coral", "crest", "crisp", "delta", "drift",
    "dune", "echo", "ember", "ferrite", "flint", "forge", "frost", "garnet", "glade", "granite",
    "harbor", "hazel", "indigo", "iron", "ivory", "jade", "jasper", "kelp", "larch", "linen",
    "lotus", "maple", "marble", "meadow", "mica", "nickel", "ochre", "olive", "onyx", "opal",
    "orbit", "pebble", "pine", "prism", "quartz", "ridge", "river", "sable", "sage", "silver",
    "slate", "spruce", "zinc",
];

/// 32 distinct lowercase hardware/nature nouns (5 bits) paired with [`WORD_PREFIXES`]
/// to encode 11 bits per token (`24 * 11 = 264 bits = 256-bit secret + 8-bit checksum`).
const WORD_SUFFIXES: [&str; 32] = [
    "anode", "beam", "bridge", "bus", "cell", "chip", "clock", "coil", "core", "diode", "field",
    "frame", "gate", "grid", "hub", "lane", "layer", "lead", "link", "loop", "mesh", "node", "pad",
    "path", "pin", "plane", "port", "pulse", "rail", "ring", "trace", "via",
];

/// Errors produced by local E2EE cryptography, recovery key parsing, or keychain I/O.
#[derive(Debug, thiserror::Error)]
pub enum E2eeError {
    #[error("random number generator failed: {0}")]
    Random(String),
    #[error("invalid key material: {0}")]
    InvalidKey(String),
    #[error("invalid E2EE envelope: {0}")]
    InvalidEnvelope(String),
    #[error("encryption failed")]
    Encrypt,
    #[error("decryption failed (wrong key, tampered ciphertext, or mismatched AAD)")]
    Decrypt,
    #[error("invalid recovery key: {0}")]
    InvalidRecoveryKey(String),
    #[error("keychain error: {0}")]
    Keychain(String),
    #[error("no matching wrapped DEK found for this account and key epoch {0}")]
    NoMatchingDek(u32),
}

/// Fill `buf` from the operating system CSPRNG.
fn fill_random(buf: &mut [u8]) -> Result<(), E2eeError> {
    getrandom::fill(buf).map_err(|e| E2eeError::Random(e.to_string()))
}

/// Account-level X25519 keypair. The 32-byte private key is zeroized on drop
/// and never implements `Serialize` or prints its secret in `Debug`.
#[derive(Clone, Zeroize, ZeroizeOnDrop)]
pub struct AccountKeypair {
    secret: [u8; KEY_LEN],
}

impl std::fmt::Debug for AccountKeypair {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AccountKeypair")
            .field("fingerprint", &self.fingerprint())
            .finish()
    }
}

impl AccountKeypair {
    /// Generate a fresh random X25519 keypair from the OS CSPRNG.
    pub fn generate() -> Result<Self, E2eeError> {
        let mut secret = [0u8; KEY_LEN];
        fill_random(&mut secret)?;
        Ok(Self { secret })
    }

    /// Construct a keypair from raw 32-byte X25519 secret bytes.
    pub fn from_secret_bytes(secret: [u8; KEY_LEN]) -> Self {
        Self { secret }
    }

    /// Raw secret bytes (for keychain serialization or recovery key export).
    pub fn secret_bytes(&self) -> &[u8; KEY_LEN] {
        &self.secret
    }

    /// Derive the corresponding 32-byte X25519 public key.
    pub fn public_key_bytes(&self) -> [u8; KEY_LEN] {
        let static_secret = StaticSecret::from(self.secret);
        PublicKey::from(&static_secret).to_bytes()
    }

    /// Standard padded base64 encoding of the X25519 public key (`AccountE2eeKeys::x25519_pub_b64`).
    pub fn public_key_b64(&self) -> String {
        B64.encode(self.public_key_bytes())
    }

    /// Short deterministic human-verifiable fingerprint of the public key (`XXXX:XXXX:XXXX:XXXX`).
    pub fn fingerprint(&self) -> String {
        let digest = Sha256::digest(self.public_key_bytes());
        format!(
            "{:02X}{:02X}:{:02X}{:02X}:{:02X}{:02X}:{:02X}{:02X}",
            digest[0], digest[1], digest[2], digest[3], digest[4], digest[5], digest[6], digest[7]
        )
    }

    /// Export a human-readable Recovery Key (24-word phrase + checksummed hex string).
    pub fn export_recovery_key(&self) -> RecoveryKey {
        RecoveryKey::from_secret(self.secret)
    }

    /// Restore an [`AccountKeypair`] from either a 24-word recovery phrase or
    /// a `SSK1-...` hex recovery key, verifying its SHA-256 checksum.
    pub fn from_recovery_key(input: &str) -> Result<Self, E2eeError> {
        let rk = RecoveryKey::parse(input)?;
        Ok(Self::from_secret_bytes(rk.secret))
    }

    /// Build a wire [`AccountE2eeKeys`] payload for `PUT /v1/account/e2ee/keys`.
    pub fn to_wire_public_keys(&self, recovery_blob_b64: Option<String>) -> AccountE2eeKeys {
        self.to_wire_public_keys_with_expected_updated_at(recovery_blob_b64, None)
    }

    /// Build a wire [`AccountE2eeKeys`] payload for `PUT /v1/account/e2ee/keys`
    /// carrying an optimistic-concurrency `expected_updated_at` guard so Hub
    /// refuses raced rotations with `409 Conflict`.
    pub fn to_wire_public_keys_with_expected_updated_at(
        &self,
        recovery_blob_b64: Option<String>,
        expected_updated_at: Option<u64>,
    ) -> AccountE2eeKeys {
        AccountE2eeKeys {
            x25519_pub_b64: self.public_key_b64(),
            recovery_blob_b64,
            updated_at: 0,
            recovery: None,
            expected_updated_at,
        }
    }
}

/// Human-readable backup representation of an [`AccountKeypair`]'s 256-bit
/// X25519 secret key. Supports both a 24-word checksummed phrase and a
/// checksummed `SSK1-XXXX-...` hex key. Zeroized on drop.
#[derive(Clone, Zeroize, ZeroizeOnDrop)]
pub struct RecoveryKey {
    secret: [u8; KEY_LEN],
}

impl std::fmt::Debug for RecoveryKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("RecoveryKey([redacted])")
    }
}

impl RecoveryKey {
    pub fn from_secret(secret: [u8; KEY_LEN]) -> Self {
        Self { secret }
    }

    pub fn secret_bytes(&self) -> &[u8; KEY_LEN] {
        &self.secret
    }

    /// 24 space-separated recovery words encoding 256 bits of secret + 8-bit
    /// SHA-256 checksum (`24 × 11 = 264` bits).
    pub fn to_words(&self) -> Vec<String> {
        let checksum = Sha256::digest(self.secret)[0];
        let mut bytes = [0u8; KEY_LEN + 1];
        bytes[..KEY_LEN].copy_from_slice(&self.secret);
        bytes[KEY_LEN] = checksum;

        let mut words = Vec::with_capacity(24);
        for word_idx in 0..24 {
            let bit_start = word_idx * 11;
            let mut val: u16 = 0;
            for offset in 0..11 {
                let bit_pos = bit_start + offset;
                let byte = bytes[bit_pos / 8];
                let bit = (byte >> (7 - (bit_pos % 8))) & 1;
                val = (val << 1) | u16::from(bit);
            }
            let prefix_idx = usize::from(val >> 5);
            let suffix_idx = usize::from(val & 0x1f);
            words.push(format!(
                "{}-{}",
                WORD_PREFIXES[prefix_idx], WORD_SUFFIXES[suffix_idx]
            ));
        }
        bytes.zeroize();
        words
    }

    /// 24-word recovery phrase joined by single spaces.
    pub fn to_phrase(&self) -> String {
        self.to_words().join(" ")
    }

    /// Checksummed uppercase hex recovery key (`SSK1-XXXX-…`, 32-byte key +
    /// 2-byte SHA-256 checksum grouped in 4-hex-digit blocks).
    pub fn to_hex_key(&self) -> String {
        let digest = Sha256::digest(self.secret);
        let mut all = [0u8; KEY_LEN + 2];
        all[..KEY_LEN].copy_from_slice(&self.secret);
        all[KEY_LEN] = digest[0];
        all[KEY_LEN + 1] = digest[1];

        let mut out = String::from(HEX_RECOVERY_PREFIX);
        for pair in all.chunks_exact(2) {
            out.push('-');
            out.push_str(&format!("{:02X}{:02X}", pair[0], pair[1]));
        }
        all.zeroize();
        out
    }

    /// Parse either a 24-word recovery phrase or a `SSK1-...` hex recovery key
    /// and strictly verify its embedded SHA-256 checksum.
    pub fn parse(input: &str) -> Result<Self, E2eeError> {
        let trimmed = input.trim();
        if trimmed.is_empty() {
            return Err(E2eeError::InvalidRecoveryKey(
                "recovery key must not be empty".into(),
            ));
        }
        if trimmed
            .get(..HEX_RECOVERY_PREFIX.len())
            .is_some_and(|p| p.eq_ignore_ascii_case(HEX_RECOVERY_PREFIX))
        {
            return Self::parse_hex_key(trimmed);
        }
        Self::parse_phrase(trimmed)
    }

    fn parse_hex_key(input: &str) -> Result<Self, E2eeError> {
        let body = input
            .get(HEX_RECOVERY_PREFIX.len()..)
            .unwrap_or_default()
            .trim();
        let hex: String = body
            .chars()
            .filter(|c| !matches!(c, '-' | ' ' | '\t' | '\n' | '\r'))
            .collect();
        if hex.len() != (KEY_LEN + 2) * 2 {
            return Err(E2eeError::InvalidRecoveryKey(format!(
                "expected {} hex characters after {HEX_RECOVERY_PREFIX}, found {}",
                (KEY_LEN + 2) * 2,
                hex.len()
            )));
        }
        let mut decoded = [0u8; KEY_LEN + 2];
        for (i, slot) in decoded.iter_mut().enumerate() {
            let chunk = hex.get(i * 2..i * 2 + 2).ok_or_else(|| {
                E2eeError::InvalidRecoveryKey("truncated hex recovery key".into())
            })?;
            *slot = u8::from_str_radix(chunk, 16)
                .map_err(|_| E2eeError::InvalidRecoveryKey("invalid hex digit".into()))?;
        }
        let mut secret = [0u8; KEY_LEN];
        secret.copy_from_slice(&decoded[..KEY_LEN]);
        let expected = Sha256::digest(secret);
        let ok = decoded[KEY_LEN] == expected[0] && decoded[KEY_LEN + 1] == expected[1];
        decoded.zeroize();
        if !ok {
            secret.zeroize();
            return Err(E2eeError::InvalidRecoveryKey(
                "recovery key checksum mismatch (check for typos)".into(),
            ));
        }
        Ok(Self { secret })
    }

    fn parse_phrase(input: &str) -> Result<Self, E2eeError> {
        let tokens: Vec<String> = input
            .split_whitespace()
            .map(|w| w.trim().to_ascii_lowercase())
            .filter(|w| !w.is_empty())
            .collect();
        if tokens.len() != 24 {
            return Err(E2eeError::InvalidRecoveryKey(format!(
                "expected 24 recovery words or a {HEX_RECOVERY_PREFIX}-... hex key (got {} words)",
                tokens.len()
            )));
        }
        let mut bytes = [0u8; KEY_LEN + 1];
        for (word_idx, token) in tokens.iter().enumerate() {
            let (prefix, suffix) = token.split_once('-').ok_or_else(|| {
                E2eeError::InvalidRecoveryKey(format!(
                    "word #{} '{token}' is not a valid recovery word",
                    word_idx + 1
                ))
            })?;
            let p_idx = WORD_PREFIXES
                .iter()
                .position(|p| *p == prefix)
                .ok_or_else(|| {
                    E2eeError::InvalidRecoveryKey(format!(
                        "unknown recovery word #{} '{token}'",
                        word_idx + 1
                    ))
                })?;
            let s_idx = WORD_SUFFIXES
                .iter()
                .position(|s| *s == suffix)
                .ok_or_else(|| {
                    E2eeError::InvalidRecoveryKey(format!(
                        "unknown recovery word #{} '{token}'",
                        word_idx + 1
                    ))
                })?;
            let val = ((p_idx as u16) << 5) | (s_idx as u16);
            let bit_start = word_idx * 11;
            for offset in 0..11 {
                let bit = ((val >> (10 - offset)) & 1) as u8;
                let bit_pos = bit_start + offset;
                bytes[bit_pos / 8] |= bit << (7 - (bit_pos % 8));
            }
        }
        let mut secret = [0u8; KEY_LEN];
        secret.copy_from_slice(&bytes[..KEY_LEN]);
        let expected_checksum = Sha256::digest(secret)[0];
        let got_checksum = bytes[KEY_LEN];
        bytes.zeroize();
        if got_checksum != expected_checksum {
            secret.zeroize();
            return Err(E2eeError::InvalidRecoveryKey(
                "recovery phrase checksum mismatch (check word order or spelling)".into(),
            ));
        }
        Ok(Self { secret })
    }
}

/// Per-project 256-bit Data Encryption Key (AES-256-GCM), zeroized on drop.
#[derive(Clone, Zeroize, ZeroizeOnDrop)]
pub struct ProjectDek {
    bytes: [u8; KEY_LEN],
}

impl std::fmt::Debug for ProjectDek {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("ProjectDek([redacted])")
    }
}

impl ProjectDek {
    /// Generate a fresh random 256-bit DEK using the OS CSPRNG.
    pub fn generate() -> Result<Self, E2eeError> {
        let mut bytes = [0u8; KEY_LEN];
        fill_random(&mut bytes)?;
        Ok(Self { bytes })
    }

    pub fn from_bytes(bytes: [u8; KEY_LEN]) -> Self {
        Self { bytes }
    }

    pub fn as_bytes(&self) -> &[u8; KEY_LEN] {
        &self.bytes
    }
}

/// Canonical project identifier bound into AEAD AAD (`"{publisher}/{project}"`).
pub fn project_aad_id(project: &ProjectRef) -> String {
    format!(
        "{}/{}",
        project.publisher.as_str(),
        project.project.as_str()
    )
}

/// Encrypt `plaintext` locally using `AES-256-GCM` with the exact
/// `hub-contract` 1.9 canonical AAD (`sparksmith-e2ee-v1|...`).
pub fn encrypt_blob(
    dek: &ProjectDek,
    project_id: &str,
    scope_id: &str,
    kind: E2eeBlobKind,
    key_epoch: u32,
    plaintext: &[u8],
) -> Result<(E2eeEnvelope, Vec<u8>), E2eeError> {
    let mut nonce_bytes = [0u8; NONCE_LEN];
    fill_random(&mut nonce_bytes)?;
    encrypt_blob_with_nonce(
        dek,
        project_id,
        scope_id,
        kind,
        key_epoch,
        &nonce_bytes,
        plaintext,
    )
}

fn encrypt_blob_with_nonce(
    dek: &ProjectDek,
    project_id: &str,
    scope_id: &str,
    kind: E2eeBlobKind,
    key_epoch: u32,
    nonce_bytes: &[u8; NONCE_LEN],
    plaintext: &[u8],
) -> Result<(E2eeEnvelope, Vec<u8>), E2eeError> {
    let cipher = Aes256Gcm::new_from_slice(dek.as_bytes())
        .map_err(|_| E2eeError::InvalidKey("invalid AES-256 key length".into()))?;
    let aad_str = aad(project_id, scope_id, kind, key_epoch);
    let nonce = Nonce::from_slice(nonce_bytes);
    let ciphertext = cipher
        .encrypt(
            nonce,
            Payload {
                msg: plaintext,
                aad: aad_str.as_bytes(),
            },
        )
        .map_err(|_| E2eeError::Encrypt)?;
    let envelope = E2eeEnvelope {
        version: E2EE_ENVELOPE_VERSION,
        cipher: E2eeCipher::Aes256Gcm,
        key_epoch,
        nonce_b64: B64.encode(nonce_bytes),
        blob_kind: kind,
    };
    envelope
        .check()
        .map_err(|e| E2eeError::InvalidEnvelope(e.to_string()))?;
    Ok((envelope, ciphertext))
}

/// Decrypt `ciphertext` using `AES-256-GCM` and verify the exact
/// `hub-contract` 1.9 canonical AAD and envelope header.
pub fn decrypt_blob(
    dek: &ProjectDek,
    project_id: &str,
    scope_id: &str,
    envelope: &E2eeEnvelope,
    ciphertext: &[u8],
) -> Result<Vec<u8>, E2eeError> {
    envelope
        .check()
        .map_err(|e| E2eeError::InvalidEnvelope(e.to_string()))?;
    match envelope.cipher {
        E2eeCipher::Aes256Gcm => {}
    }
    let nonce_raw = B64
        .decode(&envelope.nonce_b64)
        .map_err(|_| E2eeError::InvalidEnvelope("nonce_b64 is not valid base64".into()))?;
    if nonce_raw.len() != NONCE_LEN {
        return Err(E2eeError::InvalidEnvelope(format!(
            "AES-256-GCM nonce must be {NONCE_LEN} bytes, got {}",
            nonce_raw.len()
        )));
    }
    let cipher = Aes256Gcm::new_from_slice(dek.as_bytes())
        .map_err(|_| E2eeError::InvalidKey("invalid AES-256 key length".into()))?;
    let aad_str = aad(project_id, scope_id, envelope.blob_kind, envelope.key_epoch);
    let nonce = Nonce::from_slice(&nonce_raw);
    cipher
        .decrypt(
            nonce,
            Payload {
                msg: ciphertext,
                aad: aad_str.as_bytes(),
            },
        )
        .map_err(|_| E2eeError::Decrypt)
}

/// Encrypt one board revision asset (`file`, `top`, `bottom`, `model`, or `bom`)
/// using a fresh random 96-bit nonce and the canonical board+asset AAD from
/// [`sparksmith_hub_contract::e2ee::revision_aad_for_asset`].
pub fn encrypt_revision_asset(
    dek: &ProjectDek,
    publisher: &str,
    project: &str,
    board: &str,
    asset: E2eeBlobAsset,
    key_epoch: u32,
    plaintext: &[u8],
) -> Result<(E2eeEnvelope, Vec<u8>), E2eeError> {
    let mut nonce_bytes = [0u8; NONCE_LEN];
    fill_random(&mut nonce_bytes)?;
    encrypt_revision_asset_with_nonce(
        dek,
        publisher,
        project,
        board,
        asset,
        key_epoch,
        &nonce_bytes,
        plaintext,
    )
}

#[allow(clippy::too_many_arguments)]
fn encrypt_revision_asset_with_nonce(
    dek: &ProjectDek,
    publisher: &str,
    project: &str,
    board: &str,
    asset: E2eeBlobAsset,
    key_epoch: u32,
    nonce_bytes: &[u8; NONCE_LEN],
    plaintext: &[u8],
) -> Result<(E2eeEnvelope, Vec<u8>), E2eeError> {
    let kind = asset.blob_kind();
    let cipher = Aes256Gcm::new_from_slice(dek.as_bytes())
        .map_err(|_| E2eeError::InvalidKey("invalid AES-256 key length".into()))?;
    let aad_str = revision_aad_for_asset(publisher, project, board, asset, key_epoch);
    let nonce = Nonce::from_slice(nonce_bytes);
    let ciphertext = cipher
        .encrypt(
            nonce,
            Payload {
                msg: plaintext,
                aad: aad_str.as_bytes(),
            },
        )
        .map_err(|_| E2eeError::Encrypt)?;
    let envelope = E2eeEnvelope {
        version: E2EE_ENVELOPE_VERSION,
        cipher: E2eeCipher::Aes256Gcm,
        key_epoch,
        nonce_b64: B64.encode(nonce_bytes),
        blob_kind: kind,
    };
    envelope
        .check()
        .map_err(|e| E2eeError::InvalidEnvelope(e.to_string()))?;
    Ok((envelope, ciphertext))
}

/// Decrypt one board revision asset (`file`, `top`, `bottom`, `model`, or `bom`),
/// strictly checking that `envelope.blob_kind` matches `asset.blob_kind()` and
/// verifying the canonical board+asset AAD from
/// [`sparksmith_hub_contract::e2ee::revision_aad_for_asset`].
pub fn decrypt_revision_asset(
    dek: &ProjectDek,
    publisher: &str,
    project: &str,
    board: &str,
    asset: E2eeBlobAsset,
    envelope: &E2eeEnvelope,
    ciphertext: &[u8],
) -> Result<Vec<u8>, E2eeError> {
    if envelope.blob_kind != asset.blob_kind() {
        return Err(E2eeError::InvalidEnvelope(format!(
            "asset '{}' expects blob_kind '{}', got '{}'",
            asset.as_str(),
            asset.blob_kind().as_str(),
            envelope.blob_kind.as_str()
        )));
    }
    envelope
        .check()
        .map_err(|e| E2eeError::InvalidEnvelope(e.to_string()))?;
    match envelope.cipher {
        E2eeCipher::Aes256Gcm => {}
    }
    let nonce_raw = B64
        .decode(&envelope.nonce_b64)
        .map_err(|_| E2eeError::InvalidEnvelope("nonce_b64 is not valid base64".into()))?;
    if nonce_raw.len() != NONCE_LEN {
        return Err(E2eeError::InvalidEnvelope(format!(
            "AES-256-GCM nonce must be {NONCE_LEN} bytes, got {}",
            nonce_raw.len()
        )));
    }
    let cipher = Aes256Gcm::new_from_slice(dek.as_bytes())
        .map_err(|_| E2eeError::InvalidKey("invalid AES-256 key length".into()))?;
    let aad_str = revision_aad_for_asset(publisher, project, board, asset, envelope.key_epoch);
    let nonce = Nonce::from_slice(&nonce_raw);
    cipher
        .decrypt(
            nonce,
            Payload {
                msg: ciphertext,
                aad: aad_str.as_bytes(),
            },
        )
        .map_err(|_| E2eeError::Decrypt)
}

/// Encrypted project artifact bundle ready for zero-knowledge Hub upload (1.14).
///
/// Every asset (`project`, `top`, `bottom`, `model`, `bom`) carries its own
/// independent [`E2eeEnvelope`] with a unique random 96-bit nonce inside
/// [`Self::envelopes`].
#[derive(Clone, Debug)]
pub struct EncryptedProjectBundle {
    pub envelopes: E2eeRevisionEnvelopes,
    pub project_ciphertext: Vec<u8>,
    pub model_glb_ciphertext: Vec<u8>,
    pub top_png_ciphertext: Vec<u8>,
    pub bottom_png_ciphertext: Vec<u8>,
    pub bom_ciphertext: Vec<u8>,
}

impl EncryptedProjectBundle {
    /// Convenience accessor for the `.sparksmith` file envelope (`envelopes.project`).
    pub fn project_envelope(&self) -> &E2eeEnvelope {
        &self.envelopes.project
    }
}

/// Encrypt a `.sparksmith` file and its preview/BOM blobs locally with `dek`,
/// authenticating every asset with canonical board+asset
/// [`sparksmith_hub_contract::e2ee::revision_aad_for_asset`] and independent 96-bit nonces.
#[allow(clippy::too_many_arguments)]
pub fn encrypt_revision_bundle(
    dek: &ProjectDek,
    project: &ProjectRef,
    board: &str,
    key_epoch: u32,
    project_bytes: &[u8],
    model_glb: &[u8],
    top_png: &[u8],
    bottom_png: &[u8],
    bom_json: &[u8],
) -> Result<EncryptedProjectBundle, E2eeError> {
    let publisher = project.publisher.as_str();
    let proj = project.project.as_str();
    let (project_envelope, project_ciphertext) = encrypt_revision_asset(
        dek,
        publisher,
        proj,
        board,
        E2eeBlobAsset::File,
        key_epoch,
        project_bytes,
    )?;
    let (top_envelope, top_png_ciphertext) = encrypt_revision_asset(
        dek,
        publisher,
        proj,
        board,
        E2eeBlobAsset::Top,
        key_epoch,
        top_png,
    )?;
    let (bottom_envelope, bottom_png_ciphertext) = encrypt_revision_asset(
        dek,
        publisher,
        proj,
        board,
        E2eeBlobAsset::Bottom,
        key_epoch,
        bottom_png,
    )?;
    let (model_envelope, model_glb_ciphertext) = encrypt_revision_asset(
        dek,
        publisher,
        proj,
        board,
        E2eeBlobAsset::Model,
        key_epoch,
        model_glb,
    )?;
    let (bom_envelope, bom_ciphertext) = encrypt_revision_asset(
        dek,
        publisher,
        proj,
        board,
        E2eeBlobAsset::Bom,
        key_epoch,
        bom_json,
    )?;
    let envelopes = E2eeRevisionEnvelopes {
        project: project_envelope,
        top: Some(top_envelope),
        bottom: Some(bottom_envelope),
        model: Some(model_envelope),
        bom: Some(bom_envelope),
    };
    envelopes
        .check()
        .map_err(|e| E2eeError::InvalidEnvelope(e.to_string()))?;
    Ok(EncryptedProjectBundle {
        envelopes,
        project_ciphertext,
        model_glb_ciphertext,
        top_png_ciphertext,
        bottom_png_ciphertext,
        bom_ciphertext,
    })
}

/// Encrypt a `.sparksmith` file and its preview/BOM blobs locally with `dek`.
/// Each artifact is encrypted under its own [`E2eeBlobKind`] AAD slot with a
/// distinct random 96-bit nonce and recorded in `envelopes`.
#[allow(clippy::too_many_arguments)]
pub fn encrypt_project_bundle(
    dek: &ProjectDek,
    project_id: &str,
    scope_id: &str,
    key_epoch: u32,
    project_bytes: &[u8],
    model_glb: &[u8],
    top_png: &[u8],
    bottom_png: &[u8],
    bom_json: &[u8],
) -> Result<EncryptedProjectBundle, E2eeError> {
    let (project_envelope, project_ciphertext) = encrypt_blob(
        dek,
        project_id,
        scope_id,
        E2eeBlobKind::Project,
        key_epoch,
        project_bytes,
    )?;
    let (model_envelope, model_glb_ciphertext) = encrypt_blob(
        dek,
        project_id,
        scope_id,
        E2eeBlobKind::PreviewGlb,
        key_epoch,
        model_glb,
    )?;
    let (top_envelope, top_png_ciphertext) = encrypt_blob(
        dek,
        project_id,
        scope_id,
        E2eeBlobKind::PreviewPng,
        key_epoch,
        top_png,
    )?;
    let (bottom_envelope, bottom_png_ciphertext) = encrypt_blob(
        dek,
        project_id,
        scope_id,
        E2eeBlobKind::PreviewPng,
        key_epoch,
        bottom_png,
    )?;
    let (bom_envelope, bom_ciphertext) = encrypt_blob(
        dek,
        project_id,
        scope_id,
        E2eeBlobKind::Bom,
        key_epoch,
        bom_json,
    )?;
    let envelopes = E2eeRevisionEnvelopes {
        project: project_envelope,
        top: Some(top_envelope),
        bottom: Some(bottom_envelope),
        model: Some(model_envelope),
        bom: Some(bom_envelope),
    };
    envelopes
        .check()
        .map_err(|e| E2eeError::InvalidEnvelope(e.to_string()))?;
    Ok(EncryptedProjectBundle {
        envelopes,
        project_ciphertext,
        model_glb_ciphertext,
        top_png_ciphertext,
        bottom_png_ciphertext,
        bom_ciphertext,
    })
}

/// Recipient metadata for wrapping a project DEK.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DekRecipient {
    pub kind: RecipientKind,
    pub id: String,
    pub x25519_pub_b64: String,
}

fn dek_wrap_info(
    project_id: &str,
    kind: RecipientKind,
    recipient_id: &str,
    key_epoch: u32,
) -> String {
    format!(
        "sparksmith-e2ee-wrap-v1|{project_id}|{}|{recipient_id}|{key_epoch}",
        kind.as_str()
    )
}

fn decode_x25519_pub(b64: &str) -> Result<PublicKey, E2eeError> {
    let raw = B64
        .decode(b64.trim())
        .map_err(|_| E2eeError::InvalidKey("X25519 public key is not valid base64".into()))?;
    let bytes: [u8; KEY_LEN] = raw
        .try_into()
        .map_err(|_| E2eeError::InvalidKey(format!("X25519 public key must be {KEY_LEN} bytes")))?;
    Ok(PublicKey::from(bytes))
}

/// Validate that `b64` decodes to a well-formed 32-byte X25519 public key.
pub fn validate_x25519_public_key_b64(b64: &str) -> Result<(), E2eeError> {
    let _ = decode_x25519_pub(b64)?;
    Ok(())
}

/// Wrap `dek` for a single recipient using ephemeral `X25519` ECDH +
/// `HKDF-SHA256` + `AES-256-GCM`.
pub fn wrap_dek(
    dek: &ProjectDek,
    recipient_kind: RecipientKind,
    recipient_id: &str,
    recipient_x25519_pub_b64: &str,
    project_id: &str,
    key_epoch: u32,
) -> Result<WrappedDek, E2eeError> {
    let recipient_pub = decode_x25519_pub(recipient_x25519_pub_b64)?;
    let mut eph_bytes = [0u8; KEY_LEN];
    fill_random(&mut eph_bytes)?;
    let eph_secret = StaticSecret::from(eph_bytes);
    eph_bytes.zeroize();
    let eph_pub = PublicKey::from(&eph_secret);

    let shared = eph_secret.diffie_hellman(&recipient_pub);
    if !shared.was_contributory() {
        return Err(E2eeError::InvalidKey(
            "X25519 shared secret is non-contributory (low-order or all-zero point)".into(),
        ));
    }
    let info = dek_wrap_info(project_id, recipient_kind, recipient_id, key_epoch);
    let hk = Hkdf::<Sha256>::new(Some(DEK_WRAP_SALT), shared.as_bytes());
    let mut kek = [0u8; KEY_LEN];
    hk.expand(info.as_bytes(), &mut kek)
        .map_err(|_| E2eeError::Encrypt)?;

    let mut nonce_bytes = [0u8; NONCE_LEN];
    fill_random(&mut nonce_bytes)?;
    let cipher = Aes256Gcm::new_from_slice(&kek).map_err(|_| E2eeError::Encrypt);
    kek.zeroize();
    let cipher = cipher?;
    let wrapped_key = cipher
        .encrypt(
            Nonce::from_slice(&nonce_bytes),
            Payload {
                msg: dek.as_bytes(),
                aad: info.as_bytes(),
            },
        )
        .map_err(|_| E2eeError::Encrypt)?;

    let wrapped = WrappedDek {
        recipient_kind,
        recipient_id: recipient_id.to_owned(),
        key_epoch,
        ephemeral_x25519_pub_b64: B64.encode(eph_pub.to_bytes()),
        nonce_b64: B64.encode(nonce_bytes),
        wrapped_key_b64: B64.encode(wrapped_key),
    };
    wrapped
        .check()
        .map_err(|e| E2eeError::InvalidEnvelope(e.to_string()))?;
    Ok(wrapped)
}

/// Unwrap a single [`WrappedDek`] using `keypair`'s X25519 private key.
pub fn unwrap_dek(
    keypair: &AccountKeypair,
    wrapped: &WrappedDek,
    project_id: &str,
) -> Result<ProjectDek, E2eeError> {
    wrapped
        .check()
        .map_err(|e| E2eeError::InvalidEnvelope(e.to_string()))?;
    let eph_pub = decode_x25519_pub(&wrapped.ephemeral_x25519_pub_b64)?;
    let nonce_raw = B64
        .decode(&wrapped.nonce_b64)
        .map_err(|_| E2eeError::InvalidEnvelope("wrapped DEK nonce_b64 is invalid".into()))?;
    if nonce_raw.len() != NONCE_LEN {
        return Err(E2eeError::InvalidEnvelope(format!(
            "wrapped DEK nonce must be {NONCE_LEN} bytes"
        )));
    }
    let ciphertext = B64
        .decode(&wrapped.wrapped_key_b64)
        .map_err(|_| E2eeError::InvalidEnvelope("wrapped_key_b64 is invalid".into()))?;

    let static_secret = StaticSecret::from(keypair.secret);
    let shared = static_secret.diffie_hellman(&eph_pub);
    if !shared.was_contributory() {
        return Err(E2eeError::InvalidKey(
            "X25519 shared secret is non-contributory (low-order or all-zero point)".into(),
        ));
    }
    let info = dek_wrap_info(
        project_id,
        wrapped.recipient_kind,
        &wrapped.recipient_id,
        wrapped.key_epoch,
    );
    let hk = Hkdf::<Sha256>::new(Some(DEK_WRAP_SALT), shared.as_bytes());
    let mut kek = [0u8; KEY_LEN];
    hk.expand(info.as_bytes(), &mut kek)
        .map_err(|_| E2eeError::Decrypt)?;
    let cipher = Aes256Gcm::new_from_slice(&kek).map_err(|_| E2eeError::Decrypt);
    kek.zeroize();
    let cipher = cipher?;
    let plain = cipher
        .decrypt(
            Nonce::from_slice(&nonce_raw),
            Payload {
                msg: &ciphertext,
                aad: info.as_bytes(),
            },
        )
        .map_err(|_| E2eeError::Decrypt)?;
    let dek_bytes: [u8; KEY_LEN] = plain
        .try_into()
        .map_err(|_| E2eeError::InvalidKey("unwrapped DEK was not 32 bytes".into()))?;
    Ok(ProjectDek::from_bytes(dek_bytes))
}

/// Wrap `dek` for a list of recipients (owner, collaborators, optional org escrow).
pub fn wrap_dek_for_recipients(
    dek: &ProjectDek,
    project_id: &str,
    key_epoch: u32,
    recipients: &[DekRecipient],
) -> Result<WrappedDekList, E2eeError> {
    wrap_dek_for_recipients_with_expected_epoch(dek, project_id, key_epoch, None, recipients)
}

/// Wrap `dek` for a list of recipients, attaching an optimistic concurrency
/// `expected_epoch` guard (`0` for initial provisioning, or current active epoch
/// on key rotation) so Hub refuses stale/raced writes with `409 e2ee.epoch_conflict`.
pub fn wrap_dek_for_recipients_with_expected_epoch(
    dek: &ProjectDek,
    project_id: &str,
    key_epoch: u32,
    expected_epoch: Option<u32>,
    recipients: &[DekRecipient],
) -> Result<WrappedDekList, E2eeError> {
    let mut deks = Vec::with_capacity(recipients.len());
    for r in recipients {
        deks.push(wrap_dek(
            dek,
            r.kind,
            &r.id,
            &r.x25519_pub_b64,
            project_id,
            key_epoch,
        )?);
    }
    let list = WrappedDekList {
        deks,
        expected_epoch,
    };
    list.check()
        .map_err(|e| E2eeError::InvalidEnvelope(e.to_string()))?;
    Ok(list)
}

/// Find and unwrap the project DEK matching `key_epoch` (current or historical)
/// from `list` via [`WrappedDekList::for_epoch`] using `keypair`.
pub fn unwrap_project_dek(
    keypair: &AccountKeypair,
    list: &WrappedDekList,
    project_id: &str,
    key_epoch: u32,
) -> Result<ProjectDek, E2eeError> {
    for wrapped in list.for_epoch(key_epoch) {
        if let Ok(dek) = unwrap_dek(keypair, wrapped, project_id) {
            return Ok(dek);
        }
    }
    Err(E2eeError::NoMatchingDek(key_epoch))
}

// --- OS Keychain persistence & Keyring (NEVER writes private keys to settings JSON) ---

/// Exported recovery material derived from the active X25519 account keypair
/// (`SYNC-03` "Show Recovery Key" in Settings).
///
/// Because [`RecoveryKey`] is deterministically derived from the 32-byte X25519
/// secret stored in the OS keychain, it can be re-derived safely on demand
/// without storing a second copy on disk. Zeroizes secret bytes on drop and
/// never prints key material in [`std::fmt::Debug`].
#[derive(Clone)]
pub struct ExportedRecoveryKey {
    pub fingerprint: String,
    pub public_key_b64: String,
    pub recovery_key: RecoveryKey,
}

impl std::fmt::Debug for ExportedRecoveryKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ExportedRecoveryKey")
            .field("fingerprint", &self.fingerprint)
            .field("public_key_b64", &self.public_key_b64)
            .field("recovery_key", &"[redacted]")
            .finish()
    }
}

impl ExportedRecoveryKey {
    /// Construct exported recovery material directly from an [`AccountKeypair`].
    pub fn from_keypair(keypair: &AccountKeypair) -> Self {
        Self {
            fingerprint: keypair.fingerprint(),
            public_key_b64: keypair.public_key_b64(),
            recovery_key: keypair.export_recovery_key(),
        }
    }

    /// 24-word recovery phrase joined by single spaces.
    pub fn phrase(&self) -> String {
        self.recovery_key.to_phrase()
    }

    /// 24 individual recovery words.
    pub fn words(&self) -> Vec<String> {
        self.recovery_key.to_words()
    }

    /// Checksummed uppercase `SSK1-XXXX-...` hex recovery key.
    pub fn hex_key(&self) -> String {
        self.recovery_key.to_hex_key()
    }

    /// Verify that a user-entered recovery phrase or `SSK1-...` hex key parses
    /// cleanly and reproduces this exact keypair.
    pub fn verify(&self, input: &str) -> Result<(), E2eeError> {
        let parsed = RecoveryKey::parse(input)?;
        if parsed.secret_bytes() != self.recovery_key.secret_bytes() {
            return Err(E2eeError::InvalidRecoveryKey(
                "recovery key does not match the active E2EE keypair".into(),
            ));
        }
        Ok(())
    }
}

/// Active account X25519 keypair plus any archived previous keypairs loaded from
/// the OS keychain for one Hub URL.
///
/// Decryption helpers try a caller-specified fingerprint first (when provided),
/// then [`Self::active`], then [`Self::archived`] in most-recently-archived-first
/// order so Viewer-only, 0-revision, or partially re-wrapped projects remain
/// decryptable after one or more key rotations (`SYNC-01`).
#[derive(Clone, Default)]
pub struct AccountKeyring {
    active: Option<AccountKeypair>,
    archived: Vec<AccountKeypair>,
}

impl std::fmt::Debug for AccountKeyring {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let active_fp = self.active.as_ref().map(AccountKeypair::fingerprint);
        let archived_fps: Vec<String> = self
            .archived
            .iter()
            .map(AccountKeypair::fingerprint)
            .collect();
        f.debug_struct("AccountKeyring")
            .field("active_fingerprint", &active_fp)
            .field("archived_fingerprints", &archived_fps)
            .finish()
    }
}

impl AccountKeyring {
    /// Construct a deduplicated keyring preserving active-first order.
    pub fn new(active: Option<AccountKeypair>, archived: Vec<AccountKeypair>) -> Self {
        let mut seen = BTreeSet::new();
        if let Some(ref kp) = active {
            seen.insert(kp.public_key_bytes());
        }
        let mut deduped = Vec::with_capacity(archived.len());
        for kp in archived {
            if seen.insert(kp.public_key_bytes()) {
                deduped.push(kp);
            }
        }
        Self {
            active,
            archived: deduped,
        }
    }

    /// Construct a keyring from decryption-ordered keypairs (first entry becomes
    /// active; remaining deduplicated entries become archived).
    pub fn from_decryption_keypairs(keypairs: Vec<AccountKeypair>) -> Self {
        let mut iter = keypairs.into_iter();
        let active = iter.next();
        Self::new(active, iter.collect())
    }

    /// Current active keypair used for new encryptions and Hub registration.
    pub fn active(&self) -> Option<&AccountKeypair> {
        self.active.as_ref()
    }

    /// Archived previous keypairs ordered most-recently-archived first.
    pub fn archived(&self) -> &[AccountKeypair] {
        &self.archived
    }

    /// Whether the keyring contains neither an active nor any archived keypairs.
    pub fn is_empty(&self) -> bool {
        self.active.is_none() && self.archived.is_empty()
    }

    /// Total number of distinct keypairs (active + archived).
    pub fn len(&self) -> usize {
        usize::from(self.active.is_some()) + self.archived.len()
    }

    /// Iterate over all keypairs in decryption order: active first, then archived.
    pub fn iter_decryption_keypairs(&self) -> impl Iterator<Item = &AccountKeypair> {
        self.active.iter().chain(self.archived.iter())
    }

    /// Borrowed list of all keypairs in decryption order (active first, then archived).
    pub fn all_decryption_keypairs(&self) -> Vec<&AccountKeypair> {
        self.iter_decryption_keypairs().collect()
    }

    /// Fingerprints of all archived keypairs (most-recently-archived first).
    pub fn archived_fingerprints(&self) -> Vec<String> {
        self.archived
            .iter()
            .map(AccountKeypair::fingerprint)
            .collect()
    }

    /// Look up a keypair (active or archived) by its `XXXX:XXXX:XXXX:XXXX`
    /// fingerprint (trimmed, ASCII case-insensitive).
    pub fn find_by_fingerprint(&self, fingerprint: &str) -> Option<&AccountKeypair> {
        let needle = fingerprint.trim();
        self.iter_decryption_keypairs()
            .find(|kp| kp.fingerprint().eq_ignore_ascii_case(needle))
    }

    /// Look up a keypair (active or archived) by its standard padded Base64
    /// X25519 public key (`AccountE2eeKeys::x25519_pub_b64`).
    pub fn find_by_public_key_b64(&self, public_key_b64: &str) -> Option<&AccountKeypair> {
        let needle = public_key_b64.trim();
        self.iter_decryption_keypairs()
            .find(|kp| kp.public_key_b64() == needle)
    }

    /// Export recovery material for the active keypair, if present.
    pub fn export_recovery_key_for_active(&self) -> Option<ExportedRecoveryKey> {
        self.active.as_ref().map(ExportedRecoveryKey::from_keypair)
    }

    /// Return a cloned keyring that also includes `extra` in its decryption
    /// candidates (useful when retrying a partially re-wrapped rotation so both
    /// old and newly staged envelopes can be unwrapped).
    pub fn with_additional_keypair(&self, extra: &AccountKeypair) -> Self {
        let mut archived = self.archived.clone();
        archived.push(extra.clone());
        Self::new(self.active.clone(), archived)
    }
}

/// Newly generated X25519 keypair + recovery key staged strictly in memory for
/// safe two-phase key rotation (`SYNC-01`).
///
/// Creating a [`StagedKeypair`] never writes to the OS keychain. The caller:
/// 1. Generates a staged keypair via [`generate_staged_keypair`];
/// 2. Displays and confirms the recovery key with the user;
/// 3. Re-wraps all writable project DEKs across all epochs using
///    [`rewrap_project_deks_for_new_key`];
/// 4. Uploads the new public key via `PUT /v1/account/e2ee/keys` with
///    `expected_updated_at` ([`StagedKeypair::to_wire_public_keys`]);
/// 5. Only AFTER Hub confirms, promotes it via [`activate_and_archive_previous`]
///    or [`rotate_local_keypair_preserving_archive`].
#[derive(Clone)]
pub struct StagedKeypair {
    keypair: AccountKeypair,
    recovery_key: RecoveryKey,
}

impl std::fmt::Debug for StagedKeypair {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("StagedKeypair")
            .field("fingerprint", &self.keypair.fingerprint())
            .finish()
    }
}

impl StagedKeypair {
    /// Generate a fresh random staged X25519 keypair + recovery key without
    /// touching the OS keychain.
    pub fn generate() -> Result<Self, E2eeError> {
        let keypair = AccountKeypair::generate()?;
        Ok(Self::from_keypair(keypair))
    }

    /// Stage an existing [`AccountKeypair`] (for example, imported from a
    /// Recovery Key) for safe two-phase activation without mutating the keychain.
    pub fn from_keypair(keypair: AccountKeypair) -> Self {
        let recovery_key = keypair.export_recovery_key();
        Self {
            keypair,
            recovery_key,
        }
    }

    pub fn keypair(&self) -> &AccountKeypair {
        &self.keypair
    }

    pub fn recovery_key(&self) -> &RecoveryKey {
        &self.recovery_key
    }

    pub fn exported_recovery_key(&self) -> ExportedRecoveryKey {
        ExportedRecoveryKey::from_keypair(&self.keypair)
    }

    pub fn public_key_b64(&self) -> String {
        self.keypair.public_key_b64()
    }

    pub fn fingerprint(&self) -> String {
        self.keypair.fingerprint()
    }

    /// Build a wire [`AccountE2eeKeys`] payload for `PUT /v1/account/e2ee/keys`
    /// carrying an optimistic-concurrency `expected_updated_at` guard.
    pub fn to_wire_public_keys(
        &self,
        recovery_blob_b64: Option<String>,
        expected_updated_at: Option<u64>,
    ) -> AccountE2eeKeys {
        self.keypair
            .to_wire_public_keys_with_expected_updated_at(recovery_blob_b64, expected_updated_at)
    }
}

/// Generate a fresh staged X25519 keypair + recovery key in memory without
/// mutating the OS keychain (`SYNC-01` phase 1).
pub fn generate_staged_keypair() -> Result<StagedKeypair, E2eeError> {
    StagedKeypair::generate()
}

/// Summary returned when promoting a staged/new active keypair while preserving
/// any previous active keypair in the OS keychain archive.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RotationActivation {
    pub active_fingerprint: String,
    pub active_public_key_b64: String,
    pub archived_previous_fingerprint: Option<String>,
    pub archived_count: usize,
}

/// Result of re-wrapping one project's accessible `RecipientKind::Account` DEK
/// envelopes across all epochs to a newly staged X25519 public key.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RewrappedProjectDeks {
    /// Newly wrapped DEK entries ready for `PUT /v1/projects/{pub}/{proj}/e2ee/deks`.
    /// Contains only the caller's re-wrapped account envelopes; collaborator and
    /// org escrow entries remain untouched under Hub's per-recipient UPSERT.
    pub rewrapped: WrappedDekList,
    /// Sorted distinct key epochs successfully re-wrapped for the new keypair.
    pub epochs_rewrapped: Vec<u32>,
    /// Sorted distinct key epochs present in `existing` that no keypair in the
    /// caller's keyring could unwrap.
    pub epochs_unaccessible: Vec<u32>,
}

/// Try a keypair-based decryption or unwrap operation against `keyring`.
///
/// If `preferred_fingerprint` matches a keypair in `keyring`, that keypair is
/// tried first. Otherwise (or if it fails), the active keypair is tried first,
/// followed by all archived keypairs in most-recently-archived-first order.
/// Returns `(decrypted, matched_fingerprint)`.
pub fn decrypt_with_keyring<T>(
    keyring: &AccountKeyring,
    preferred_fingerprint: Option<&str>,
    mut decrypt_fn: impl FnMut(&AccountKeypair) -> Result<T, E2eeError>,
) -> Result<(T, String), E2eeError> {
    let mut tried_pubs: BTreeSet<[u8; KEY_LEN]> = BTreeSet::new();
    let mut last_err: Option<E2eeError> = None;

    if let Some(fp) = preferred_fingerprint
        && let Some(kp) = keyring.find_by_fingerprint(fp)
    {
        tried_pubs.insert(kp.public_key_bytes());
        match decrypt_fn(kp) {
            Ok(val) => return Ok((val, kp.fingerprint())),
            Err(err) => last_err = Some(err),
        }
    }

    for kp in keyring.iter_decryption_keypairs() {
        if !tried_pubs.insert(kp.public_key_bytes()) {
            continue;
        }
        match decrypt_fn(kp) {
            Ok(val) => return Ok((val, kp.fingerprint())),
            Err(err) => last_err = Some(err),
        }
    }

    Err(last_err.unwrap_or(E2eeError::Decrypt))
}

/// Unwrap a single [`WrappedDek`] using `keyring`, prioritizing
/// `preferred_fingerprint` (if given), then the active keypair, then archived
/// keypairs. Returns `(dek, matched_fingerprint)`.
pub fn unwrap_dek_with_keyring(
    keyring: &AccountKeyring,
    wrapped: &WrappedDek,
    project_id: &str,
    preferred_fingerprint: Option<&str>,
) -> Result<(ProjectDek, String), E2eeError> {
    wrapped
        .check()
        .map_err(|e| E2eeError::InvalidEnvelope(e.to_string()))?;
    decrypt_with_keyring(keyring, preferred_fingerprint, |kp| {
        unwrap_dek(kp, wrapped, project_id)
    })
}

/// Find and unwrap the project DEK matching `key_epoch` from `list` using any
/// keypair in `keyring` (trying `preferred_fingerprint` first if given, then
/// active, then archived). Returns `(dek, matched_fingerprint)`.
pub fn unwrap_project_dek_with_keyring(
    keyring: &AccountKeyring,
    list: &WrappedDekList,
    project_id: &str,
    key_epoch: u32,
    preferred_fingerprint: Option<&str>,
) -> Result<(ProjectDek, String), E2eeError> {
    if keyring.is_empty() {
        return Err(E2eeError::NoMatchingDek(key_epoch));
    }
    decrypt_with_keyring(keyring, preferred_fingerprint, |kp| {
        unwrap_project_dek(kp, list, project_id, key_epoch)
    })
}

/// Decrypt a board revision asset (`file`, `top`, `bottom`, `model`, or `bom`)
/// by unwrapping its epoch DEK from `deks` with `keyring` (trying
/// `preferred_fingerprint`, then active, then archived keypairs) and verifying
/// the canonical board+asset AAD. Returns `(plaintext, matched_fingerprint)`.
#[allow(clippy::too_many_arguments)]
pub fn decrypt_revision_asset_with_keyring(
    keyring: &AccountKeyring,
    deks: &WrappedDekList,
    publisher: &str,
    project: &str,
    board: &str,
    asset: E2eeBlobAsset,
    envelope: &E2eeEnvelope,
    ciphertext: &[u8],
    preferred_fingerprint: Option<&str>,
) -> Result<(Vec<u8>, String), E2eeError> {
    if envelope.blob_kind != asset.blob_kind() {
        return Err(E2eeError::InvalidEnvelope(format!(
            "asset '{}' expects blob_kind '{}', got '{}'",
            asset.as_str(),
            asset.blob_kind().as_str(),
            envelope.blob_kind.as_str()
        )));
    }
    envelope
        .check()
        .map_err(|e| E2eeError::InvalidEnvelope(e.to_string()))?;
    let project_id = format!("{publisher}/{project}");
    let (dek, used_fp) = unwrap_project_dek_with_keyring(
        keyring,
        deks,
        &project_id,
        envelope.key_epoch,
        preferred_fingerprint,
    )?;
    let plaintext =
        decrypt_revision_asset(&dek, publisher, project, board, asset, envelope, ciphertext)?;
    Ok((plaintext, used_fp))
}

/// Decrypt a generic E2EE blob (`E2eeBlobKind`) by unwrapping its epoch DEK
/// from `deks` with `keyring` (trying `preferred_fingerprint`, then active,
/// then archived keypairs). Returns `(plaintext, matched_fingerprint)`.
#[allow(clippy::too_many_arguments)]
pub fn decrypt_blob_with_keyring(
    keyring: &AccountKeyring,
    deks: &WrappedDekList,
    project_id: &str,
    scope_id: &str,
    envelope: &E2eeEnvelope,
    ciphertext: &[u8],
    preferred_fingerprint: Option<&str>,
) -> Result<(Vec<u8>, String), E2eeError> {
    envelope
        .check()
        .map_err(|e| E2eeError::InvalidEnvelope(e.to_string()))?;
    let (dek, used_fp) = unwrap_project_dek_with_keyring(
        keyring,
        deks,
        project_id,
        envelope.key_epoch,
        preferred_fingerprint,
    )?;
    let plaintext = decrypt_blob(&dek, project_id, scope_id, envelope, ciphertext)?;
    Ok((plaintext, used_fp))
}

/// Unwrap every `RecipientKind::Account` DEK across all epochs in `existing`
/// that any keypair in `keyring` can decrypt, and re-wrap each one to
/// `new_public_key_b64`.
///
/// Preserves each unwrapped entry's `(recipient_kind, recipient_id, key_epoch)`
/// so Hub's UPSERT updates only this account's wrapped envelopes across all
/// epochs without modifying collaborators' or org escrow entries.
pub fn rewrap_project_deks_for_new_key(
    keyring: &AccountKeyring,
    existing: &WrappedDekList,
    project_id: &str,
    new_public_key_b64: &str,
    expected_epoch: Option<u32>,
) -> Result<RewrappedProjectDeks, E2eeError> {
    validate_x25519_public_key_b64(new_public_key_b64)?;

    let mut all_epochs = BTreeSet::new();
    for entry in &existing.deks {
        all_epochs.insert(entry.key_epoch);
    }

    let mut epochs_rewrapped_set = BTreeSet::new();
    let mut seen_targets: BTreeSet<(String, u32)> = BTreeSet::new();
    let mut rewrapped_deks = Vec::new();

    for entry in &existing.deks {
        if entry.recipient_kind != RecipientKind::Account {
            continue;
        }
        let target_key = (entry.recipient_id.clone(), entry.key_epoch);
        if seen_targets.contains(&target_key) {
            continue;
        }
        if let Ok((dek, _used_fp)) = unwrap_dek_with_keyring(keyring, entry, project_id, None) {
            let wrapped = wrap_dek(
                &dek,
                RecipientKind::Account,
                &entry.recipient_id,
                new_public_key_b64,
                project_id,
                entry.key_epoch,
            )?;
            rewrapped_deks.push(wrapped);
            epochs_rewrapped_set.insert(entry.key_epoch);
            seen_targets.insert(target_key);
        }
    }

    let rewrapped = WrappedDekList {
        deks: rewrapped_deks,
        expected_epoch,
    };
    rewrapped
        .check()
        .map_err(|e| E2eeError::InvalidEnvelope(e.to_string()))?;

    let epochs_unaccessible = all_epochs
        .difference(&epochs_rewrapped_set)
        .copied()
        .collect();
    let epochs_rewrapped = epochs_rewrapped_set.into_iter().collect();

    Ok(RewrappedProjectDeks {
        rewrapped,
        epochs_rewrapped,
        epochs_unaccessible,
    })
}

#[derive(Serialize, Deserialize)]
struct KeychainArchiveBlob {
    v: u8,
    keys: Vec<String>,
}

impl Drop for KeychainArchiveBlob {
    fn drop(&mut self) {
        for key in &mut self.keys {
            key.zeroize();
        }
    }
}

fn decode_stored_secret_b64(b64: &str) -> Result<AccountKeypair, E2eeError> {
    let mut decoded = B64.decode(b64.trim()).map_err(|_| {
        E2eeError::InvalidKey("stored keychain E2EE key is not valid base64".into())
    })?;
    let mut bytes: [u8; KEY_LEN] = decoded.as_slice().try_into().map_err(|_| {
        decoded.zeroize();
        E2eeError::InvalidKey(format!("stored keychain E2EE key must be {KEY_LEN} bytes"))
    })?;
    decoded.zeroize();
    let kp = AccountKeypair::from_secret_bytes(bytes);
    bytes.zeroize();
    Ok(kp)
}

fn keychain_account_key(registry_url: &str) -> Result<String, E2eeError> {
    let endpoint = Endpoint::parse(registry_url)
        .map_err(|e| E2eeError::Keychain(format!("invalid Hub URL: {e}")))?;
    Ok(endpoint.base().to_owned())
}

pub(crate) fn load_keypair_from(
    store: &dyn Store,
    registry_url: &str,
) -> Result<Option<AccountKeypair>, E2eeError> {
    let account = keychain_account_key(registry_url)?;
    let raw = store
        .get(E2EE_KEYCHAIN_SERVICE, &account)
        .map_err(|e| E2eeError::Keychain(e.to_string()))?;
    let Some(mut b64) = raw else {
        return Ok(None);
    };
    let res = decode_stored_secret_b64(&b64);
    b64.zeroize();
    res.map(Some)
}

pub(crate) fn load_active_keypair_from(
    store: &dyn Store,
    registry_url: &str,
) -> Result<Option<AccountKeypair>, E2eeError> {
    load_keypair_from(store, registry_url)
}

pub(crate) fn store_keypair_in(
    store: &dyn Store,
    registry_url: &str,
    keypair: &AccountKeypair,
) -> Result<(), E2eeError> {
    let account = keychain_account_key(registry_url)?;
    let mut encoded = B64.encode(keypair.secret_bytes());
    let res = store
        .set(E2EE_KEYCHAIN_SERVICE, &account, &encoded)
        .map_err(|e| E2eeError::Keychain(e.to_string()));
    encoded.zeroize();
    res
}

pub(crate) fn delete_keypair_from(
    store: &dyn Store,
    registry_url: &str,
) -> Result<bool, E2eeError> {
    let account = keychain_account_key(registry_url)?;
    store
        .delete(E2EE_KEYCHAIN_SERVICE, &account)
        .map_err(|e| E2eeError::Keychain(e.to_string()))
}

pub(crate) fn load_archived_keypairs_from(
    store: &dyn Store,
    registry_url: &str,
) -> Result<Vec<AccountKeypair>, E2eeError> {
    let account = keychain_account_key(registry_url)?;
    let raw = store
        .get(E2EE_KEYCHAIN_ARCHIVE_SERVICE, &account)
        .map_err(|e| E2eeError::Keychain(e.to_string()))?;
    let Some(mut text) = raw else {
        return Ok(Vec::new());
    };
    let parsed: Result<KeychainArchiveBlob, _> = serde_json::from_str(text.trim());
    text.zeroize();
    let blob = parsed.map_err(|e| {
        E2eeError::InvalidKey(format!("stored keychain E2EE archive is corrupt: {e}"))
    })?;
    if blob.v != KEYCHAIN_ARCHIVE_VERSION {
        return Err(E2eeError::Keychain(format!(
            "unsupported keychain E2EE archive version {} (expected {KEYCHAIN_ARCHIVE_VERSION})",
            blob.v
        )));
    }
    let mut seen = BTreeSet::new();
    let mut archived = Vec::with_capacity(blob.keys.len());
    for entry in &blob.keys {
        let kp = decode_stored_secret_b64(entry)?;
        if seen.insert(kp.public_key_bytes()) {
            archived.push(kp);
        }
    }
    Ok(archived)
}

fn write_archived_keypairs_raw(
    store: &dyn Store,
    registry_url: &str,
    archived: &[AccountKeypair],
) -> Result<(), E2eeError> {
    let account = keychain_account_key(registry_url)?;
    if archived.is_empty() {
        let _ = store
            .delete(E2EE_KEYCHAIN_ARCHIVE_SERVICE, &account)
            .map_err(|e| E2eeError::Keychain(e.to_string()))?;
        return Ok(());
    }
    let mut keys = Vec::with_capacity(archived.len());
    let mut seen = BTreeSet::new();
    for kp in archived {
        if seen.insert(kp.public_key_bytes()) {
            keys.push(B64.encode(kp.secret_bytes()));
        }
    }
    let blob = KeychainArchiveBlob {
        v: KEYCHAIN_ARCHIVE_VERSION,
        keys,
    };
    let mut json = serde_json::to_string(&blob)
        .map_err(|e| E2eeError::Keychain(format!("cannot encode E2EE archive: {e}")))?;
    let res = store
        .set(E2EE_KEYCHAIN_ARCHIVE_SERVICE, &account, &json)
        .map_err(|e| E2eeError::Keychain(e.to_string()));
    json.zeroize();
    res
}

pub(crate) fn store_archived_keypairs_in(
    store: &dyn Store,
    registry_url: &str,
    archived: &[AccountKeypair],
) -> Result<(), E2eeError> {
    if archived.len() > MAX_ARCHIVED_KEYPAIRS {
        return Err(E2eeError::Keychain(format!(
            "cannot archive more than {MAX_ARCHIVED_KEYPAIRS} previous E2EE keypairs for one Hub"
        )));
    }
    write_archived_keypairs_raw(store, registry_url, archived)
}

pub(crate) fn delete_archived_keypairs_from(
    store: &dyn Store,
    registry_url: &str,
) -> Result<bool, E2eeError> {
    let account = keychain_account_key(registry_url)?;
    store
        .delete(E2EE_KEYCHAIN_ARCHIVE_SERVICE, &account)
        .map_err(|e| E2eeError::Keychain(e.to_string()))
}

pub(crate) fn clear_keyring_from(store: &dyn Store, registry_url: &str) -> Result<bool, E2eeError> {
    let deleted_active = delete_keypair_from(store, registry_url)?;
    let deleted_archive = delete_archived_keypairs_from(store, registry_url)?;
    Ok(deleted_active || deleted_archive)
}

pub(crate) fn load_keyring_from(
    store: &dyn Store,
    registry_url: &str,
) -> Result<AccountKeyring, E2eeError> {
    let active = load_active_keypair_from(store, registry_url)?;
    let archived = load_archived_keypairs_from(store, registry_url)?;
    Ok(AccountKeyring::new(active, archived))
}

pub(crate) fn load_all_decryption_keypairs_from(
    store: &dyn Store,
    registry_url: &str,
) -> Result<Vec<AccountKeypair>, E2eeError> {
    let keyring = load_keyring_from(store, registry_url)?;
    let mut out = Vec::with_capacity(keyring.len());
    if let Some(active) = keyring.active {
        out.push(active);
    }
    out.extend(keyring.archived);
    Ok(out)
}

pub(crate) fn export_recovery_key_for_active_from(
    store: &dyn Store,
    registry_url: &str,
) -> Result<Option<ExportedRecoveryKey>, E2eeError> {
    Ok(load_active_keypair_from(store, registry_url)?
        .as_ref()
        .map(ExportedRecoveryKey::from_keypair))
}

pub(crate) fn activate_and_archive_previous_in(
    store: &dyn Store,
    registry_url: &str,
    new_keypair: &AccountKeypair,
) -> Result<RotationActivation, E2eeError> {
    let _ = keychain_account_key(registry_url)?;
    let previous = load_active_keypair_from(store, registry_url)?;
    let mut archived = load_archived_keypairs_from(store, registry_url)?;
    let new_pub = new_keypair.public_key_bytes();

    match previous {
        Some(prev) if prev.public_key_bytes() == new_pub => {
            // Already active; strip any stale duplicate of the active key from the archive.
            let before = archived.len();
            archived.retain(|kp| kp.public_key_bytes() != new_pub);
            if archived.len() != before {
                store_archived_keypairs_in(store, registry_url, &archived)?;
            }
            Ok(RotationActivation {
                active_fingerprint: new_keypair.fingerprint(),
                active_public_key_b64: new_keypair.public_key_b64(),
                archived_previous_fingerprint: None,
                archived_count: archived.len(),
            })
        }
        Some(prev) => {
            let prev_pub = prev.public_key_bytes();
            let prev_fp = prev.fingerprint();
            let new_was_archived = archived.iter().any(|kp| kp.public_key_bytes() == new_pub);

            // Compute final archive state first to check capacity before any write.
            let mut final_archived = archived.clone();
            final_archived.retain(|kp| {
                let p = kp.public_key_bytes();
                p != prev_pub && p != new_pub
            });
            if final_archived.len() >= MAX_ARCHIVED_KEYPAIRS {
                return Err(E2eeError::Keychain(format!(
                    "archived E2EE keyring is full ({MAX_ARCHIVED_KEYPAIRS} previous keys); refusing to rotate without discarding an older key"
                )));
            }
            final_archived.insert(0, prev.clone());

            // Crash-safe two-step write:
            // 1. Archive `prev` FIRST (keeping `new_keypair` in archive too if it
            //    was already there, so a failure writing `active` loses neither key).
            // 2. Promote `new_keypair` to `E2EE_KEYCHAIN_SERVICE`.
            // 3. If `new_keypair` was previously archived, strip its duplicate copy
            //    from the archive only AFTER `active` is durably updated.
            if new_was_archived {
                archived.retain(|kp| kp.public_key_bytes() != prev_pub);
                archived.insert(0, prev);
                write_archived_keypairs_raw(store, registry_url, &archived)?;
            } else {
                store_archived_keypairs_in(store, registry_url, &final_archived)?;
            }
            store_keypair_in(store, registry_url, new_keypair)?;
            if new_was_archived {
                let _ = store_archived_keypairs_in(store, registry_url, &final_archived);
            }

            Ok(RotationActivation {
                active_fingerprint: new_keypair.fingerprint(),
                active_public_key_b64: new_keypair.public_key_b64(),
                archived_previous_fingerprint: Some(prev_fp),
                archived_count: final_archived.len(),
            })
        }
        None => {
            let new_was_archived = archived.iter().any(|kp| kp.public_key_bytes() == new_pub);
            store_keypair_in(store, registry_url, new_keypair)?;
            if new_was_archived {
                archived.retain(|kp| kp.public_key_bytes() != new_pub);
                let _ = store_archived_keypairs_in(store, registry_url, &archived);
            }
            Ok(RotationActivation {
                active_fingerprint: new_keypair.fingerprint(),
                active_public_key_b64: new_keypair.public_key_b64(),
                archived_previous_fingerprint: None,
                archived_count: archived.len(),
            })
        }
    }
}

pub(crate) fn rotate_local_keypair_preserving_archive_in(
    store: &dyn Store,
    registry_url: &str,
    staged: &StagedKeypair,
) -> Result<RotationActivation, E2eeError> {
    activate_and_archive_previous_in(store, registry_url, staged.keypair())
}

/// Read the active account X25519 E2EE keypair from the OS keychain for
/// `registry_url` (100% backward-compatible with legacy single-keypair entries).
pub fn load_active_keypair(registry_url: &str) -> Result<Option<AccountKeypair>, E2eeError> {
    load_active_keypair_from(&Keychain, registry_url)
}

/// Read all archived previous X25519 E2EE keypairs from the OS keychain for
/// `registry_url` (most-recently-archived first).
pub fn load_archived_keypairs(registry_url: &str) -> Result<Vec<AccountKeypair>, E2eeError> {
    load_archived_keypairs_from(&Keychain, registry_url)
}

/// Read all decryption keypairs from the OS keychain for `registry_url`:
/// active keypair first (if present), followed by all archived previous keypairs
/// in most-recently-archived-first order.
pub fn load_all_decryption_keypairs(registry_url: &str) -> Result<Vec<AccountKeypair>, E2eeError> {
    load_all_decryption_keypairs_from(&Keychain, registry_url)
}

/// Load the full [`AccountKeyring`] (active + archived keypairs) from the OS
/// keychain for `registry_url`.
pub fn load_keyring(registry_url: &str) -> Result<AccountKeyring, E2eeError> {
    load_keyring_from(&Keychain, registry_url)
}

/// Promote `new_keypair` to active in the OS keychain while archiving any
/// previous active keypair under [`E2EE_KEYCHAIN_ARCHIVE_SERVICE`] first.
///
/// Call this ONLY after Hub confirms `PUT /v1/account/e2ee/keys` (`SYNC-01`).
pub fn activate_and_archive_previous(
    registry_url: &str,
    new_keypair: &AccountKeypair,
) -> Result<RotationActivation, E2eeError> {
    activate_and_archive_previous_in(&Keychain, registry_url, new_keypair)
}

/// Promote a [`StagedKeypair`] to active in the OS keychain while preserving
/// the previous active keypair in the archive (`SYNC-01` phase 2).
pub fn rotate_local_keypair_preserving_archive(
    registry_url: &str,
    staged: &StagedKeypair,
) -> Result<RotationActivation, E2eeError> {
    rotate_local_keypair_preserving_archive_in(&Keychain, registry_url, staged)
}

/// Re-derive and export the Recovery Key (24-word phrase + `SSK1-...` hex key)
/// for the currently active OS keychain keypair (`SYNC-03` "Show Recovery Key").
pub fn export_recovery_key_for_active(
    registry_url: &str,
) -> Result<Option<ExportedRecoveryKey>, E2eeError> {
    export_recovery_key_for_active_from(&Keychain, registry_url)
}

/// Read the account's X25519 E2EE keypair from the OS keychain for `registry_url`.
pub fn keychain_load_keypair(registry_url: &str) -> Result<Option<AccountKeypair>, E2eeError> {
    load_keypair_from(&Keychain, registry_url)
}

/// Store the account's X25519 E2EE keypair securely in the OS keychain for `registry_url`.
pub fn keychain_store_keypair(
    registry_url: &str,
    keypair: &AccountKeypair,
) -> Result<(), E2eeError> {
    store_keypair_in(&Keychain, registry_url, keypair)
}

/// Check whether an X25519 E2EE keypair exists in the OS keychain for `registry_url`.
pub fn keychain_has_keypair(registry_url: &str) -> bool {
    matches!(keychain_load_keypair(registry_url), Ok(Some(_)))
}

/// Delete the account's active X25519 E2EE keypair from the OS keychain for `registry_url`.
pub fn keychain_delete_keypair(registry_url: &str) -> Result<bool, E2eeError> {
    delete_keypair_from(&Keychain, registry_url)
}

/// Delete only the archived previous X25519 E2EE keypairs from the OS keychain for `registry_url`.
pub fn keychain_delete_archived_keypairs(registry_url: &str) -> Result<bool, E2eeError> {
    delete_archived_keypairs_from(&Keychain, registry_url)
}

/// Delete both the active and all archived X25519 E2EE keypairs from the OS
/// keychain for `registry_url`.
pub fn keychain_clear_keyring(registry_url: &str) -> Result<bool, E2eeError> {
    clear_keyring_from(&Keychain, registry_url)
}

// ---------------------------------------------------------------------------
// Browser E2EE Vault (`account-recovery-v1`, contract 1.16)
// ---------------------------------------------------------------------------

fn decode_b64_fixed<const N: usize>(b64: &str, field: &str) -> Result<[u8; N], E2eeError> {
    let raw = B64
        .decode(b64)
        .map_err(|_| E2eeError::InvalidEnvelope(format!("{field} is not valid standard base64")))?;
    raw.try_into()
        .map_err(|_| E2eeError::InvalidEnvelope(format!("{field} must be exactly {N} bytes")))
}

fn aes_gcm_encrypt_exact(
    key: &[u8; KEY_LEN],
    nonce: &[u8; NONCE_LEN],
    plaintext: &[u8],
    aad_bytes: &[u8],
) -> Result<Vec<u8>, E2eeError> {
    let cipher = Aes256Gcm::new_from_slice(key).map_err(|_| E2eeError::Encrypt)?;
    cipher
        .encrypt(
            Nonce::from_slice(nonce),
            Payload {
                msg: plaintext,
                aad: aad_bytes,
            },
        )
        .map_err(|_| E2eeError::Encrypt)
}

fn aes_gcm_decrypt_exact(
    key: &[u8; KEY_LEN],
    nonce: &[u8; NONCE_LEN],
    ciphertext: &[u8],
    aad_bytes: &[u8],
) -> Result<Vec<u8>, E2eeError> {
    let cipher = Aes256Gcm::new_from_slice(key).map_err(|_| E2eeError::Decrypt)?;
    cipher
        .decrypt(
            Nonce::from_slice(nonce),
            Payload {
                msg: ciphertext,
                aad: aad_bytes,
            },
        )
        .map_err(|_| E2eeError::Decrypt)
}

/// Derive a 32-byte `account-recovery-v1` passphrase slot key using the fixed
/// `argon2id-64m-v1` profile (Argon2id v19, 65536 KiB, 3 passes, 4 lanes, 32 B).
///
/// Validates `1..=1024` UTF-16 code units BEFORE NFC normalization (without
/// trimming), matching `BACKEND_API_PROPOSALS.md` P0 §1 step 2 byte-for-byte.
pub fn derive_account_recovery_passphrase_key(
    passphrase: &str,
    salt: &[u8; RECOVERY_PASSPHRASE_SALT_BYTES],
) -> Result<[u8; KEY_LEN], E2eeError> {
    let utf16_units = passphrase.encode_utf16().count();
    if !(MIN_RECOVERY_PASSPHRASE_UTF16_UNITS..=MAX_RECOVERY_PASSPHRASE_UTF16_UNITS)
        .contains(&utf16_units)
    {
        return Err(E2eeError::InvalidRecoveryKey(format!(
            "recovery passphrase must be {MIN_RECOVERY_PASSPHRASE_UTF16_UNITS}..={MAX_RECOVERY_PASSPHRASE_UTF16_UNITS} UTF-16 code units before NFC normalization (got {utf16_units})"
        )));
    }
    let mut normalized: String = passphrase.nfc().collect();
    let params = Argon2Params::new(
        ARGON2ID_64M_V1_MEMORY_KIB,
        ARGON2ID_64M_V1_PASSES,
        ARGON2ID_64M_V1_LANES,
        Some(ARGON2ID_64M_V1_OUTPUT_BYTES),
    )
    .map_err(|e| E2eeError::InvalidRecoveryKey(format!("invalid Argon2id params: {e}")))?;
    let argon2 = Argon2::new(Argon2Algorithm::Argon2id, Argon2Version::V0x13, params);
    let mut out = [0u8; KEY_LEN];
    let res = argon2.hash_password_into(normalized.as_bytes(), salt, &mut out);
    normalized.zeroize();
    res.map_err(|e| E2eeError::InvalidRecoveryKey(format!("Argon2id KDF failed: {e}")))?;
    Ok(out)
}

/// Derive a 32-byte `account-recovery-v1` WebAuthn PRF slot key using
/// `HKDF-SHA-256(ikm = prf_output, salt = prf_salt, info = slot_aad)`.
pub fn derive_account_recovery_prf_key(
    prf_output: &[u8; KEY_LEN],
    prf_salt: &[u8; KEY_LEN],
    slot_aad: &str,
) -> Result<[u8; KEY_LEN], E2eeError> {
    let hk = Hkdf::<Sha256>::new(Some(prf_salt), prf_output);
    let mut out = [0u8; KEY_LEN];
    hk.expand(slot_aad.as_bytes(), &mut out)
        .map_err(|_| E2eeError::Encrypt)?;
    Ok(out)
}

/// Seal `keypair` under a fresh `account-recovery-v1` passphrase slot
/// (`argon2id-64m-v1`) ready for `PUT /v1/account/e2ee/keys`.
pub fn seal_account_recovery_passphrase(
    keypair: &AccountKeypair,
    account_id: &str,
    key_id: &str,
    passphrase: &str,
    expected_updated_at: Option<u64>,
) -> Result<AccountE2eeKeys, E2eeError> {
    let mut recovery_key = [0u8; KEY_LEN];
    let mut recovery_nonce = [0u8; NONCE_LEN];
    let mut salt = [0u8; RECOVERY_PASSPHRASE_SALT_BYTES];
    let mut slot_nonce = [0u8; NONCE_LEN];
    fill_random(&mut recovery_key)?;
    fill_random(&mut recovery_nonce)?;
    fill_random(&mut salt)?;
    fill_random(&mut slot_nonce)?;

    let res = seal_account_recovery_passphrase_deterministic(
        keypair,
        account_id,
        key_id,
        passphrase,
        &recovery_key,
        &recovery_nonce,
        &salt,
        &slot_nonce,
        expected_updated_at,
    );
    recovery_key.zeroize();
    res
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn seal_account_recovery_passphrase_deterministic(
    keypair: &AccountKeypair,
    account_id: &str,
    key_id: &str,
    passphrase: &str,
    recovery_key: &[u8; KEY_LEN],
    recovery_nonce: &[u8; NONCE_LEN],
    salt: &[u8; RECOVERY_PASSPHRASE_SALT_BYTES],
    slot_nonce: &[u8; NONCE_LEN],
    expected_updated_at: Option<u64>,
) -> Result<AccountE2eeKeys, E2eeError> {
    let x25519_pub_b64 = keypair.public_key_b64();
    let context = account_recovery_context(account_id, key_id, &x25519_pub_b64)
        .map_err(|e| E2eeError::InvalidEnvelope(e.to_string()))?;
    let slot_aad = account_recovery_slot_aad(
        account_id,
        key_id,
        &x25519_pub_b64,
        RecoverySlotKind::Passphrase,
    )
    .map_err(|e| E2eeError::InvalidEnvelope(e.to_string()))?;

    let mut slot_key = derive_account_recovery_passphrase_key(passphrase, salt)?;
    let wrapped_rk =
        aes_gcm_encrypt_exact(&slot_key, slot_nonce, recovery_key, slot_aad.as_bytes());
    slot_key.zeroize();
    let wrapped_rk = wrapped_rk?;

    let recovery_blob = aes_gcm_encrypt_exact(
        recovery_key,
        recovery_nonce,
        keypair.secret_bytes(),
        context.as_bytes(),
    )?;

    let keys = AccountE2eeKeys {
        x25519_pub_b64,
        recovery_blob_b64: Some(B64.encode(recovery_blob)),
        updated_at: 0,
        recovery: Some(AccountRecoveryDescriptor {
            version: ACCOUNT_RECOVERY_VERSION,
            suite: ACCOUNT_RECOVERY_SUITE.to_owned(),
            account_id: account_id.to_owned(),
            key_id: key_id.to_owned(),
            nonce_b64: B64.encode(recovery_nonce),
            slots: vec![RecoverySlot::Passphrase {
                kdf_profile: ARGON2ID_64M_V1_PROFILE.to_owned(),
                salt_b64: B64.encode(salt),
                wrapped_recovery_key_b64: B64.encode(wrapped_rk),
                nonce_b64: B64.encode(slot_nonce),
            }],
        }),
        expected_updated_at,
    };
    keys.check()
        .map_err(|e| E2eeError::InvalidEnvelope(e.to_string()))?;
    Ok(keys)
}

/// Seal `keypair` under a fresh `account-recovery-v1` WebAuthn `passkey_prf` slot
/// ready for `PUT /v1/account/e2ee/keys`.
#[allow(clippy::too_many_arguments)]
pub fn seal_account_recovery_prf(
    keypair: &AccountKeypair,
    account_id: &str,
    key_id: &str,
    credential_id_b64url: &str,
    rp_id: &str,
    prf_salt: &[u8; KEY_LEN],
    prf_output: &[u8; KEY_LEN],
    expected_updated_at: Option<u64>,
) -> Result<AccountE2eeKeys, E2eeError> {
    let mut recovery_key = [0u8; KEY_LEN];
    let mut recovery_nonce = [0u8; NONCE_LEN];
    let mut slot_nonce = [0u8; NONCE_LEN];
    fill_random(&mut recovery_key)?;
    fill_random(&mut recovery_nonce)?;
    fill_random(&mut slot_nonce)?;

    let res = seal_account_recovery_prf_deterministic(
        keypair,
        account_id,
        key_id,
        credential_id_b64url,
        rp_id,
        prf_salt,
        prf_output,
        &recovery_key,
        &recovery_nonce,
        &slot_nonce,
        expected_updated_at,
    );
    recovery_key.zeroize();
    res
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn seal_account_recovery_prf_deterministic(
    keypair: &AccountKeypair,
    account_id: &str,
    key_id: &str,
    credential_id_b64url: &str,
    rp_id: &str,
    prf_salt: &[u8; KEY_LEN],
    prf_output: &[u8; KEY_LEN],
    recovery_key: &[u8; KEY_LEN],
    recovery_nonce: &[u8; NONCE_LEN],
    slot_nonce: &[u8; NONCE_LEN],
    expected_updated_at: Option<u64>,
) -> Result<AccountE2eeKeys, E2eeError> {
    let x25519_pub_b64 = keypair.public_key_b64();
    let context = account_recovery_context(account_id, key_id, &x25519_pub_b64)
        .map_err(|e| E2eeError::InvalidEnvelope(e.to_string()))?;
    let slot_aad = account_recovery_slot_aad(
        account_id,
        key_id,
        &x25519_pub_b64,
        RecoverySlotKind::PasskeyPrf,
    )
    .map_err(|e| E2eeError::InvalidEnvelope(e.to_string()))?;

    let mut slot_key = derive_account_recovery_prf_key(prf_output, prf_salt, &slot_aad)?;
    let wrapped_rk =
        aes_gcm_encrypt_exact(&slot_key, slot_nonce, recovery_key, slot_aad.as_bytes());
    slot_key.zeroize();
    let wrapped_rk = wrapped_rk?;

    let recovery_blob = aes_gcm_encrypt_exact(
        recovery_key,
        recovery_nonce,
        keypair.secret_bytes(),
        context.as_bytes(),
    )?;

    let keys = AccountE2eeKeys {
        x25519_pub_b64,
        recovery_blob_b64: Some(B64.encode(recovery_blob)),
        updated_at: 0,
        recovery: Some(AccountRecoveryDescriptor {
            version: ACCOUNT_RECOVERY_VERSION,
            suite: ACCOUNT_RECOVERY_SUITE.to_owned(),
            account_id: account_id.to_owned(),
            key_id: key_id.to_owned(),
            nonce_b64: B64.encode(recovery_nonce),
            slots: vec![RecoverySlot::PasskeyPrf {
                credential_id_b64url: credential_id_b64url.to_owned(),
                rp_id: rp_id.to_owned(),
                prf_salt_b64: B64.encode(prf_salt),
                wrapped_recovery_key_b64: B64.encode(wrapped_rk),
                nonce_b64: B64.encode(slot_nonce),
            }],
        }),
        expected_updated_at,
    };
    keys.check()
        .map_err(|e| E2eeError::InvalidEnvelope(e.to_string()))?;
    Ok(keys)
}

fn unseal_recovery_blob_with_key(
    keys: &AccountE2eeKeys,
    recovery: &AccountRecoveryDescriptor,
    recovery_key: &[u8; KEY_LEN],
    context: &str,
) -> Result<AccountKeypair, E2eeError> {
    let blob_b64 = keys
        .recovery_blob_b64
        .as_deref()
        .ok_or_else(|| E2eeError::InvalidEnvelope("missing recovery_blob_b64".into()))?;
    let blob = B64
        .decode(blob_b64)
        .map_err(|_| E2eeError::InvalidEnvelope("recovery_blob_b64 is invalid base64".into()))?;
    let nonce = decode_b64_fixed::<NONCE_LEN>(&recovery.nonce_b64, "recovery.nonce_b64")?;
    let mut plain = aes_gcm_decrypt_exact(recovery_key, &nonce, &blob, context.as_bytes())?;
    let secret: [u8; KEY_LEN] = plain.as_slice().try_into().map_err(|_| {
        plain.zeroize();
        E2eeError::InvalidKey("decrypted X25519 private key must be 32 bytes".into())
    })?;
    plain.zeroize();
    let kp = AccountKeypair::from_secret_bytes(secret);
    if kp.public_key_b64() != keys.x25519_pub_b64 {
        return Err(E2eeError::InvalidKey(
            "recovered X25519 private key does not match account x25519_pub_b64".into(),
        ));
    }
    Ok(kp)
}

/// Unseal an `account-recovery-v1` [`AccountE2eeKeys`] document using its
/// `passphrase` (`argon2id-64m-v1`) slot and verify the derived X25519 public key.
pub fn unseal_account_recovery_passphrase(
    keys: &AccountE2eeKeys,
    passphrase: &str,
) -> Result<AccountKeypair, E2eeError> {
    keys.check()
        .map_err(|e| E2eeError::InvalidEnvelope(e.to_string()))?;
    let recovery = keys.recovery.as_ref().ok_or_else(|| {
        E2eeError::InvalidEnvelope("account keys lack recovery descriptor".into())
    })?;
    let (kdf_profile, salt_b64, wrapped_rk_b64, slot_nonce_b64) = recovery
        .slots
        .iter()
        .find_map(|slot| match slot {
            RecoverySlot::Passphrase {
                kdf_profile,
                salt_b64,
                wrapped_recovery_key_b64,
                nonce_b64,
            } => Some((kdf_profile, salt_b64, wrapped_recovery_key_b64, nonce_b64)),
            RecoverySlot::PasskeyPrf { .. } => None,
        })
        .ok_or_else(|| {
            E2eeError::InvalidEnvelope("recovery descriptor has no passphrase slot".into())
        })?;
    if kdf_profile != ARGON2ID_64M_V1_PROFILE {
        return Err(E2eeError::InvalidEnvelope(format!(
            "unsupported passphrase kdf_profile '{kdf_profile}'"
        )));
    }
    let salt = decode_b64_fixed::<RECOVERY_PASSPHRASE_SALT_BYTES>(salt_b64, "salt_b64")?;
    let slot_nonce = decode_b64_fixed::<NONCE_LEN>(slot_nonce_b64, "slot.nonce_b64")?;
    let wrapped_rk = B64
        .decode(wrapped_rk_b64)
        .map_err(|_| E2eeError::InvalidEnvelope("wrapped_recovery_key_b64 is invalid".into()))?;

    let context =
        account_recovery_context(&recovery.account_id, &recovery.key_id, &keys.x25519_pub_b64)
            .map_err(|e| E2eeError::InvalidEnvelope(e.to_string()))?;
    let slot_aad = account_recovery_slot_aad(
        &recovery.account_id,
        &recovery.key_id,
        &keys.x25519_pub_b64,
        RecoverySlotKind::Passphrase,
    )
    .map_err(|e| E2eeError::InvalidEnvelope(e.to_string()))?;

    let mut slot_key = derive_account_recovery_passphrase_key(passphrase, &salt)?;
    let rk_plain = aes_gcm_decrypt_exact(&slot_key, &slot_nonce, &wrapped_rk, slot_aad.as_bytes());
    slot_key.zeroize();
    let mut rk_plain = rk_plain?;
    let mut recovery_key: [u8; KEY_LEN] = rk_plain.as_slice().try_into().map_err(|_| {
        rk_plain.zeroize();
        E2eeError::InvalidKey("unwrapped recovery key must be 32 bytes".into())
    })?;
    rk_plain.zeroize();

    let res = unseal_recovery_blob_with_key(keys, recovery, &recovery_key, &context);
    recovery_key.zeroize();
    res
}

/// Unseal an `account-recovery-v1` [`AccountE2eeKeys`] document using its
/// `passkey_prf` slot and verify the derived X25519 public key.
pub fn unseal_account_recovery_prf(
    keys: &AccountE2eeKeys,
    prf_output: &[u8; KEY_LEN],
) -> Result<AccountKeypair, E2eeError> {
    keys.check()
        .map_err(|e| E2eeError::InvalidEnvelope(e.to_string()))?;
    let recovery = keys.recovery.as_ref().ok_or_else(|| {
        E2eeError::InvalidEnvelope("account keys lack recovery descriptor".into())
    })?;
    let (prf_salt_b64, wrapped_rk_b64, slot_nonce_b64) = recovery
        .slots
        .iter()
        .find_map(|slot| match slot {
            RecoverySlot::PasskeyPrf {
                prf_salt_b64,
                wrapped_recovery_key_b64,
                nonce_b64,
                ..
            } => Some((prf_salt_b64, wrapped_recovery_key_b64, nonce_b64)),
            RecoverySlot::Passphrase { .. } => None,
        })
        .ok_or_else(|| {
            E2eeError::InvalidEnvelope("recovery descriptor has no passkey_prf slot".into())
        })?;
    let prf_salt = decode_b64_fixed::<KEY_LEN>(prf_salt_b64, "prf_salt_b64")?;
    let slot_nonce = decode_b64_fixed::<NONCE_LEN>(slot_nonce_b64, "slot.nonce_b64")?;
    let wrapped_rk = B64
        .decode(wrapped_rk_b64)
        .map_err(|_| E2eeError::InvalidEnvelope("wrapped_recovery_key_b64 is invalid".into()))?;

    let context =
        account_recovery_context(&recovery.account_id, &recovery.key_id, &keys.x25519_pub_b64)
            .map_err(|e| E2eeError::InvalidEnvelope(e.to_string()))?;
    let slot_aad = account_recovery_slot_aad(
        &recovery.account_id,
        &recovery.key_id,
        &keys.x25519_pub_b64,
        RecoverySlotKind::PasskeyPrf,
    )
    .map_err(|e| E2eeError::InvalidEnvelope(e.to_string()))?;

    let mut slot_key = derive_account_recovery_prf_key(prf_output, &prf_salt, &slot_aad)?;
    let rk_plain = aes_gcm_decrypt_exact(&slot_key, &slot_nonce, &wrapped_rk, slot_aad.as_bytes());
    slot_key.zeroize();
    let mut rk_plain = rk_plain?;
    let mut recovery_key: [u8; KEY_LEN] = rk_plain.as_slice().try_into().map_err(|_| {
        rk_plain.zeroize();
        E2eeError::InvalidKey("unwrapped recovery key must be 32 bytes".into())
    })?;
    rk_plain.zeroize();

    let res = unseal_recovery_blob_with_key(keys, recovery, &recovery_key, &context);
    recovery_key.zeroize();
    res
}

// ---------------------------------------------------------------------------
// Scoped Encrypted Snapshot Shares (`snapshot-v1`, contract 1.16)
// ---------------------------------------------------------------------------

/// Random 32-byte link secret `L` placed ONLY in the external recipient URL
/// `#fragment` (never sent to Hub). Zeroized on drop.
#[derive(Clone, Zeroize, ZeroizeOnDrop)]
pub struct SnapshotLinkSecret {
    bytes: [u8; KEY_LEN],
}

impl std::fmt::Debug for SnapshotLinkSecret {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("SnapshotLinkSecret([redacted])")
    }
}

impl SnapshotLinkSecret {
    pub fn generate() -> Result<Self, E2eeError> {
        let mut bytes = [0u8; KEY_LEN];
        fill_random(&mut bytes)?;
        Ok(Self { bytes })
    }

    pub fn from_bytes(bytes: [u8; KEY_LEN]) -> Self {
        Self { bytes }
    }

    pub fn as_bytes(&self) -> &[u8; KEY_LEN] {
        &self.bytes
    }

    /// Unpadded Base64url representation for the external URL `#fragment`.
    pub fn to_b64url(&self) -> String {
        B64URL.encode(self.bytes)
    }

    pub fn from_b64url(text: &str) -> Result<Self, E2eeError> {
        let raw = B64URL.decode(text).map_err(|_| {
            E2eeError::InvalidKey("snapshot link secret is not valid base64url".into())
        })?;
        let bytes: [u8; KEY_LEN] = raw.try_into().map_err(|_| {
            E2eeError::InvalidKey(format!("snapshot link secret must be {KEY_LEN} bytes"))
        })?;
        Ok(Self { bytes })
    }
}

/// Inputs required to locally seal a `snapshot-v1` share over approved plaintext
/// assets of a single frozen board revision.
#[derive(Clone, Debug)]
pub struct SnapshotSealInput<'a> {
    pub id: SnapshotId,
    pub snapshot: SnapshotId,
    pub expires_at: u64,
    pub unlock: SnapshotUnlockMode,
    pub publisher: PublisherSlug,
    pub project: EntryName,
    pub board: BoardSlug,
    pub revision: ContentHash,
    pub assets: Vec<(E2eeBlobAsset, Vec<u8>)>,
    /// Required when `unlock == SnapshotUnlockMode::FragmentAndPin`, must be
    /// `None` when `unlock == SnapshotUnlockMode::Fragment`.
    pub opaque_export_key: Option<&'a [u8; SNAPSHOT_EXPORT_KEY_BYTES]>,
}

/// Output of [`seal_snapshot_share`]: independent link secret `L`, encrypted
/// assets to upload via `PUT .../shares/{id}/assets/{board}/{asset}`, and the
/// exact [`SealSnapshotShareRequest`] body for `POST .../seal`.
#[derive(Clone, Debug)]
pub struct SealedSnapshotShare {
    pub link_secret: SnapshotLinkSecret,
    pub info: SnapshotInfoReply,
    pub seal_request: SealSnapshotShareRequest,
    pub manifest_envelope: SnapshotManifestEnvelope,
    pub manifest: SnapshotManifest,
    pub encrypted_assets: BTreeMap<E2eeBlobAsset, Vec<u8>>,
}

/// Decrypted and verified output of [`unseal_snapshot_share`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DecryptedSnapshotShare {
    pub manifest: SnapshotManifest,
    pub assets: BTreeMap<E2eeBlobAsset, Vec<u8>>,
}

fn derive_snapshot_unlock_key(
    snapshot: &SnapshotId,
    context: &str,
    unlock: SnapshotUnlockMode,
    link_secret: &[u8; KEY_LEN],
    opaque_export_key: Option<&[u8; SNAPSHOT_EXPORT_KEY_BYTES]>,
) -> Result<[u8; KEY_LEN], E2eeError> {
    let salt = snapshot.decode_bytes().ok_or_else(|| {
        E2eeError::InvalidEnvelope("snapshot salt is not 32-byte base64url".into())
    })?;
    let mut ikm = Vec::with_capacity(KEY_LEN + SNAPSHOT_EXPORT_KEY_BYTES);
    match (unlock, opaque_export_key) {
        (SnapshotUnlockMode::Fragment, None) => {
            ikm.extend_from_slice(link_secret);
        }
        (SnapshotUnlockMode::Fragment, Some(_)) => {
            return Err(E2eeError::InvalidKey(
                "fragment-only snapshot must not supply an OPAQUE export key".into(),
            ));
        }
        (SnapshotUnlockMode::FragmentAndPin, Some(export_key)) => {
            ikm.extend_from_slice(link_secret);
            ikm.extend_from_slice(export_key);
        }
        (SnapshotUnlockMode::FragmentAndPin, None) => {
            return Err(E2eeError::InvalidKey(
                "fragment_and_pin snapshot requires a 64-byte OPAQUE export key".into(),
            ));
        }
    }
    let hk = Hkdf::<Sha256>::new(Some(&salt), &ikm);
    ikm.zeroize();
    let mut out = [0u8; KEY_LEN];
    hk.expand(context.as_bytes(), &mut out)
        .map_err(|_| E2eeError::Encrypt)?;
    Ok(out)
}

/// Seal a scoped encrypted snapshot share (`snapshot-v1`) under an independent
/// random 32-byte snapshot key and independent random 32-byte link secret `L`.
pub fn seal_snapshot_share(
    input: &SnapshotSealInput<'_>,
) -> Result<SealedSnapshotShare, E2eeError> {
    let link_secret = SnapshotLinkSecret::generate()?;
    let mut snapshot_key = [0u8; KEY_LEN];
    let mut unlock_nonce = [0u8; NONCE_LEN];
    let mut manifest_nonce = [0u8; NONCE_LEN];
    fill_random(&mut snapshot_key)?;
    fill_random(&mut unlock_nonce)?;
    fill_random(&mut manifest_nonce)?;

    let mut asset_nonces = BTreeMap::new();
    for (asset, _) in &input.assets {
        let mut nonce = [0u8; NONCE_LEN];
        fill_random(&mut nonce)?;
        asset_nonces.insert(*asset, nonce);
    }

    let res = seal_snapshot_share_deterministic(
        input,
        link_secret,
        &snapshot_key,
        &unlock_nonce,
        &manifest_nonce,
        &asset_nonces,
    );
    snapshot_key.zeroize();
    res
}

pub(crate) fn seal_snapshot_share_deterministic(
    input: &SnapshotSealInput<'_>,
    link_secret: SnapshotLinkSecret,
    snapshot_key: &[u8; KEY_LEN],
    unlock_nonce: &[u8; NONCE_LEN],
    manifest_nonce: &[u8; NONCE_LEN],
    asset_nonces: &BTreeMap<E2eeBlobAsset, [u8; NONCE_LEN]>,
) -> Result<SealedSnapshotShare, E2eeError> {
    if input.assets.is_empty() {
        return Err(E2eeError::InvalidEnvelope(
            "snapshot share must include at least one asset".into(),
        ));
    }
    let context = snapshot_context(&input.id, &input.snapshot, input.expires_at, input.unlock)
        .map_err(|e| E2eeError::InvalidEnvelope(e.to_string()))?;

    let mut unlock_key = derive_snapshot_unlock_key(
        &input.snapshot,
        &context,
        input.unlock,
        link_secret.as_bytes(),
        input.opaque_export_key,
    )?;
    let unlock_envelope =
        aes_gcm_encrypt_exact(&unlock_key, unlock_nonce, snapshot_key, context.as_bytes());
    unlock_key.zeroize();
    let unlock_envelope = unlock_envelope?;

    let mut used_nonces: BTreeSet<[u8; NONCE_LEN]> = BTreeSet::new();
    used_nonces.insert(*manifest_nonce);

    let mut manifest_assets = Vec::with_capacity(input.assets.len());
    let mut sealed_assets = Vec::with_capacity(input.assets.len());
    let mut encrypted_assets = BTreeMap::new();
    let mut seen_assets = BTreeSet::new();

    for (asset, plaintext) in &input.assets {
        if !seen_assets.insert(*asset) {
            return Err(E2eeError::InvalidEnvelope(format!(
                "duplicate asset '{asset}' in snapshot share"
            )));
        }
        let asset_nonce = asset_nonces.get(asset).ok_or_else(|| {
            E2eeError::InvalidEnvelope(format!("missing nonce for snapshot asset '{asset}'"))
        })?;
        if !used_nonces.insert(*asset_nonce) {
            return Err(E2eeError::InvalidEnvelope(format!(
                "reused nonce for snapshot asset '{asset}'"
            )));
        }
        let aad_str = snapshot_asset_aad(
            &context,
            &input.publisher,
            &input.project,
            &input.board,
            &input.revision,
            *asset,
        )
        .map_err(|e| E2eeError::InvalidEnvelope(e.to_string()))?;
        let ciphertext =
            aes_gcm_encrypt_exact(snapshot_key, asset_nonce, plaintext, aad_str.as_bytes())?;
        let sha256 = bytes_hash(&ciphertext);
        let bytes = ciphertext.len() as u64;
        manifest_assets.push(SnapshotManifestAsset {
            asset: *asset,
            nonce_b64: B64.encode(asset_nonce),
            sha256,
            bytes,
        });
        sealed_assets.push(SnapshotSealedAsset {
            board: input.board.clone(),
            asset: *asset,
            sha256,
            bytes,
        });
        encrypted_assets.insert(*asset, ciphertext);
    }

    let manifest = SnapshotManifest {
        publisher: input.publisher.clone(),
        project: input.project.clone(),
        board: input.board.clone(),
        revision: input.revision,
        assets: manifest_assets,
    };
    let manifest_nonce_b64 = B64.encode(manifest_nonce);
    manifest
        .check(&manifest_nonce_b64)
        .map_err(|e| E2eeError::InvalidEnvelope(e.to_string()))?;
    let manifest_json = serde_json::to_vec(&manifest)
        .map_err(|e| E2eeError::InvalidEnvelope(format!("cannot encode snapshot manifest: {e}")))?;
    let manifest_aad = snapshot_manifest_aad(&context);
    let manifest_ciphertext = aes_gcm_encrypt_exact(
        snapshot_key,
        manifest_nonce,
        &manifest_json,
        manifest_aad.as_bytes(),
    )?;

    let manifest_ciphertext_b64 = B64.encode(&manifest_ciphertext);
    let unlock_nonce_b64 = B64.encode(unlock_nonce);
    let unlock_envelope_b64 = B64.encode(&unlock_envelope);

    let seal_request = SealSnapshotShareRequest {
        snapshot: input.snapshot.clone(),
        manifest_nonce_b64: manifest_nonce_b64.clone(),
        manifest_ciphertext_b64: manifest_ciphertext_b64.clone(),
        assets: sealed_assets,
        unlock_nonce_b64: unlock_nonce_b64.clone(),
        unlock_envelope_b64: unlock_envelope_b64.clone(),
    };
    seal_request
        .check()
        .map_err(|e| E2eeError::InvalidEnvelope(e.to_string()))?;

    let manifest_envelope = SnapshotManifestEnvelope {
        manifest_nonce_b64,
        manifest_ciphertext_b64,
        unlock_nonce_b64,
        unlock_envelope_b64,
    };
    manifest_envelope
        .check()
        .map_err(|e| E2eeError::InvalidEnvelope(e.to_string()))?;

    let info = SnapshotInfoReply {
        id: input.id.clone(),
        snapshot: input.snapshot.clone(),
        expires_at: input.expires_at,
        unlock: input.unlock,
        pin_profile: (input.unlock == SnapshotUnlockMode::FragmentAndPin)
            .then(|| SNAPSHOT_PIN_PROFILE.to_owned()),
    };
    info.check()
        .map_err(|e| E2eeError::InvalidEnvelope(e.to_string()))?;

    Ok(SealedSnapshotShare {
        link_secret,
        info,
        seal_request,
        manifest_envelope,
        manifest,
        encrypted_assets,
    })
}

/// Unseal and verify a `snapshot-v1` share (`fragment` or `fragment_and_pin`):
/// verifies descriptor & envelope invariants, unwraps `SK`, decrypts and checks
/// the manifest (including unique nonces), verifies every asset's exact byte
/// length & SHA-256 BEFORE decryption, and decrypts every asset under its
/// canonical `[S,publisher,project,board,revision,asset]` AAD.
pub fn unseal_snapshot_share(
    info: &SnapshotInfoReply,
    envelope: &SnapshotManifestEnvelope,
    link_secret: &SnapshotLinkSecret,
    opaque_export_key: Option<&[u8; SNAPSHOT_EXPORT_KEY_BYTES]>,
    encrypted_assets: &BTreeMap<E2eeBlobAsset, Vec<u8>>,
) -> Result<DecryptedSnapshotShare, E2eeError> {
    info.check()
        .map_err(|e| E2eeError::InvalidEnvelope(e.to_string()))?;
    envelope
        .check()
        .map_err(|e| E2eeError::InvalidEnvelope(e.to_string()))?;

    let context = snapshot_context(&info.id, &info.snapshot, info.expires_at, info.unlock)
        .map_err(|e| E2eeError::InvalidEnvelope(e.to_string()))?;
    let mut unlock_key = derive_snapshot_unlock_key(
        &info.snapshot,
        &context,
        info.unlock,
        link_secret.as_bytes(),
        opaque_export_key,
    )?;

    let unlock_nonce =
        decode_b64_fixed::<NONCE_LEN>(&envelope.unlock_nonce_b64, "unlock_nonce_b64")?;
    let unlock_ct = B64
        .decode(&envelope.unlock_envelope_b64)
        .map_err(|_| E2eeError::InvalidEnvelope("unlock_envelope_b64 is invalid".into()))?;
    let sk_plain =
        aes_gcm_decrypt_exact(&unlock_key, &unlock_nonce, &unlock_ct, context.as_bytes());
    unlock_key.zeroize();
    let mut sk_plain = sk_plain?;
    let mut snapshot_key: [u8; KEY_LEN] = sk_plain.as_slice().try_into().map_err(|_| {
        sk_plain.zeroize();
        E2eeError::InvalidKey("unwrapped snapshot key must be 32 bytes".into())
    })?;
    sk_plain.zeroize();

    let res = (|| -> Result<DecryptedSnapshotShare, E2eeError> {
        let manifest_nonce =
            decode_b64_fixed::<NONCE_LEN>(&envelope.manifest_nonce_b64, "manifest_nonce_b64")?;
        let manifest_ct = B64
            .decode(&envelope.manifest_ciphertext_b64)
            .map_err(|_| E2eeError::InvalidEnvelope("manifest_ciphertext_b64 is invalid".into()))?;
        let manifest_aad = snapshot_manifest_aad(&context);
        let manifest_plain = aes_gcm_decrypt_exact(
            &snapshot_key,
            &manifest_nonce,
            &manifest_ct,
            manifest_aad.as_bytes(),
        )?;
        let manifest: SnapshotManifest = serde_json::from_slice(&manifest_plain).map_err(|e| {
            E2eeError::InvalidEnvelope(format!("decrypted snapshot manifest is invalid JSON: {e}"))
        })?;
        manifest
            .check(&envelope.manifest_nonce_b64)
            .map_err(|e| E2eeError::InvalidEnvelope(e.to_string()))?;

        let mut decrypted = BTreeMap::new();
        for entry in &manifest.assets {
            let ct = encrypted_assets.get(&entry.asset).ok_or_else(|| {
                E2eeError::InvalidEnvelope(format!(
                    "missing encrypted snapshot asset '{}'",
                    entry.asset
                ))
            })?;
            if ct.len() as u64 != entry.bytes {
                return Err(E2eeError::InvalidEnvelope(format!(
                    "snapshot asset '{}' byte length mismatch (expected {}, got {})",
                    entry.asset,
                    entry.bytes,
                    ct.len()
                )));
            }
            if bytes_hash(ct) != entry.sha256 {
                return Err(E2eeError::InvalidEnvelope(format!(
                    "snapshot asset '{}' SHA-256 mismatch",
                    entry.asset
                )));
            }
            let asset_nonce = decode_b64_fixed::<NONCE_LEN>(&entry.nonce_b64, "asset.nonce_b64")?;
            let aad_str = snapshot_asset_aad(
                &context,
                &manifest.publisher,
                &manifest.project,
                &manifest.board,
                &manifest.revision,
                entry.asset,
            )
            .map_err(|e| E2eeError::InvalidEnvelope(e.to_string()))?;
            let pt = aes_gcm_decrypt_exact(&snapshot_key, &asset_nonce, ct, aad_str.as_bytes())?;
            decrypted.insert(entry.asset, pt);
        }
        Ok(DecryptedSnapshotShare {
            manifest,
            assets: decrypted,
        })
    })();
    snapshot_key.zeroize();
    res
}

// --- Hub 1.9 E2EE & ECO Milestones HTTP Client ---

/// Synchronous HTTP client for Hub 1.9 E2EE key management, per-project E2EE
/// policies & wrapped DEKs, and signed ECO release milestones.
#[derive(Clone)]
pub struct HubE2eeClient {
    transport: HubTransport,
}

impl HubE2eeClient {
    pub fn from_keychain(registry_url: &str) -> Result<Self, HubError> {
        Ok(Self {
            transport: HubTransport::from_keychain(registry_url)?,
        })
    }

    pub fn from_keychain_optional(registry_url: &str) -> Option<Self> {
        HubTransport::from_keychain_optional(registry_url).map(|transport| Self { transport })
    }

    pub fn new(registry_url: &str, token: Secret) -> Result<Self, HubError> {
        Ok(Self {
            transport: HubTransport::new(registry_url, token)?,
        })
    }

    pub fn base_url(&self) -> &str {
        self.transport.base_url()
    }

    /// `GET /v1/account/e2ee/keys` — returns `Ok(None)` when the account has not
    /// published E2EE keys yet (`404`).
    pub fn get_account_keys(&self) -> Result<Option<AccountE2eeKeys>, HubError> {
        match self
            .transport
            .json::<AccountE2eeKeys>(&Route::AccountE2eeKeys, None)
        {
            Ok(keys) => Ok(Some(keys)),
            Err(HubError::Api { status: 404, .. }) => Ok(None),
            Err(err) => Err(err),
        }
    }

    /// `PUT /v1/account/e2ee/keys` — register or rotate the account's X25519 public key.
    pub fn put_account_keys(&self, keys: &AccountE2eeKeys) -> Result<AccountE2eeKeys, HubError> {
        keys.check()
            .map_err(|e| HubError::Config(format!("invalid account E2EE keys: {e}")))?;
        let body = serde_json::to_vec(keys)
            .map_err(|e| HubError::Config(format!("cannot encode account E2EE keys: {e}")))?;
        self.transport
            .json(&Route::UpdateAccountE2eeKeys, Some(&body))
    }

    /// `GET /v1/projects/{pub}/{proj}/e2ee/policy` — strictly distinguishes
    /// confirmed `404 Not Found` (`Ok(None)`) from transient/network/5xx errors
    /// (`Err(...)`). Callers MUST abort sync on `Err` and never fall back to
    /// default policy.
    pub fn get_project_policy_confirmed(
        &self,
        project: &ProjectRef,
    ) -> Result<Option<ProjectE2eePolicy>, HubError> {
        let route = Route::ProjectE2eePolicy(project.clone());
        match self.transport.json::<ProjectE2eePolicy>(&route, None) {
            Ok(policy) => Ok(Some(policy)),
            Err(HubError::Api { status: 404, .. }) => Ok(None),
            Err(err) => Err(err),
        }
    }

    /// `GET /v1/projects/{pub}/{proj}/e2ee/policy` — returns default disabled
    /// policy only on confirmed `404`; propagates all transient/server errors.
    pub fn get_project_policy(&self, project: &ProjectRef) -> Result<ProjectE2eePolicy, HubError> {
        Ok(self
            .get_project_policy_confirmed(project)?
            .unwrap_or_default())
    }

    /// `PUT /v1/projects/{pub}/{proj}/e2ee/policy`
    pub fn put_project_policy(
        &self,
        project: &ProjectRef,
        policy: &ProjectE2eePolicy,
    ) -> Result<ProjectE2eePolicy, HubError> {
        policy
            .check()
            .map_err(|e| HubError::Config(format!("invalid project E2EE policy: {e}")))?;
        let route = Route::UpdateProjectE2eePolicy(project.clone());
        let body = serde_json::to_vec(policy)
            .map_err(|e| HubError::Config(format!("cannot encode project E2EE policy: {e}")))?;
        self.transport.json(&route, Some(&body))
    }

    /// `GET /v1/projects/{pub}/{proj}/e2ee/deks` — strictly distinguishes
    /// confirmed `404` (`Ok(None)`) from transient/network/5xx errors (`Err`).
    pub fn get_project_deks_confirmed(
        &self,
        project: &ProjectRef,
    ) -> Result<Option<WrappedDekList>, HubError> {
        let route = Route::ProjectWrappedDeks(project.clone());
        match self.transport.json::<WrappedDekList>(&route, None) {
            Ok(list) => Ok(Some(list)),
            Err(HubError::Api { status: 404, .. }) => Ok(None),
            Err(err) => Err(err),
        }
    }

    /// `GET /v1/projects/{pub}/{proj}/e2ee/deks` — returns empty list only on
    /// confirmed `404`; propagates all transient/server errors.
    pub fn get_project_deks(&self, project: &ProjectRef) -> Result<WrappedDekList, HubError> {
        Ok(self
            .get_project_deks_confirmed(project)?
            .unwrap_or_default())
    }

    /// `PUT /v1/projects/{pub}/{proj}/e2ee/deks`
    pub fn put_project_deks(
        &self,
        project: &ProjectRef,
        list: &WrappedDekList,
    ) -> Result<WrappedDekList, HubError> {
        list.check()
            .map_err(|e| HubError::Config(format!("invalid wrapped DEK list: {e}")))?;
        let route = Route::PutProjectWrappedDeks(project.clone());
        let body = serde_json::to_vec(list)
            .map_err(|e| HubError::Config(format!("cannot encode wrapped DEKs: {e}")))?;
        self.transport.json(&route, Some(&body))
    }

    /// `GET /v1/projects/{pub}/{proj}/boards/main/milestones`
    pub fn list_milestones(&self, project: &ProjectRef) -> Result<MilestoneList, HubError> {
        let route = Route::BoardMilestones(
            project.clone(),
            sparksmith_hub_contract::ids::BoardSlug::main(),
        );
        match self.transport.json::<MilestoneList>(&route, None) {
            Ok(list) => Ok(list),
            Err(HubError::Api { status: 404, .. }) => Ok(MilestoneList::default()),
            Err(err) => Err(err),
        }
    }

    /// `POST /v1/projects/{pub}/{proj}/boards/main/milestones`
    pub fn create_milestone(
        &self,
        project: &ProjectRef,
        tag: &MilestoneTag,
    ) -> Result<MilestoneTag, HubError> {
        tag.check()
            .map_err(|e| HubError::Config(format!("invalid milestone tag: {e}")))?;
        let route = Route::CreateBoardMilestone(
            project.clone(),
            sparksmith_hub_contract::ids::BoardSlug::main(),
        );
        let body = serde_json::to_vec(tag)
            .map_err(|e| HubError::Config(format!("cannot encode milestone tag: {e}")))?;
        self.transport.json(&route, Some(&body))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::keys::memory::Memory;
    use sparksmith_hub_contract::ids::ContentHash;
    use sparksmith_hub_contract::publish::{EntryName, PublisherSlug};
    use std::io::{Read, Write};
    use std::net::{Shutdown, TcpListener, TcpStream};
    use std::time::Duration;

    fn read_http_request(stream: &mut TcpStream) -> String {
        let _ = stream.set_nodelay(true);
        let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
        let mut raw = Vec::new();
        let mut chunk = [0u8; 2048];
        let header_end = loop {
            if let Some(pos) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
                break pos;
            }
            match stream.read(&mut chunk) {
                Err(ref e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                Ok(0) | Err(_) => return String::from_utf8_lossy(&raw).into_owned(),
                Ok(n) => raw.extend_from_slice(&chunk[..n]),
            }
            if raw.len() > 256 * 1024 {
                break raw.len();
            }
        };
        if header_end + 4 <= raw.len() {
            let header_text = String::from_utf8_lossy(&raw[..header_end]).into_owned();
            let content_len: usize = header_text
                .split("\r\n")
                .skip(1)
                .find_map(|line| {
                    let (k, v) = line.split_once(':')?;
                    k.trim()
                        .eq_ignore_ascii_case("content-length")
                        .then(|| v.trim().parse().ok())
                        .flatten()
                })
                .unwrap_or(0);
            let total_needed = header_end + 4 + content_len;
            while raw.len() < total_needed {
                match stream.read(&mut chunk) {
                    Err(ref e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                    Ok(0) | Err(_) => break,
                    Ok(n) => raw.extend_from_slice(&chunk[..n]),
                }
            }
        }
        String::from_utf8_lossy(&raw).into_owned()
    }

    fn write_http_response(stream: &mut TcpStream, body: &str) {
        let reply = format!(
            "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
            body.len()
        );
        let _ = stream.write_all(reply.as_bytes());
        let _ = stream.flush();
        let _ = stream.shutdown(Shutdown::Write);
        let _ = stream.set_read_timeout(Some(Duration::from_millis(250)));
        let mut drain = [0u8; 256];
        while matches!(stream.read(&mut drain), Ok(n) if n > 0) {}
    }

    #[test]
    fn aes_gcm_encrypt_decrypt_round_trip_and_aad_binding() -> Result<(), Box<dyn std::error::Error>>
    {
        let dek = ProjectDek::generate()?;
        let plaintext = b"sparksmith zero-knowledge PCB container bytes";
        let (env, ct) = encrypt_blob(
            &dek,
            "acme/flight-ctrl",
            "rev-1",
            E2eeBlobKind::Project,
            1,
            plaintext,
        )?;
        assert_eq!(env.version, E2EE_ENVELOPE_VERSION);
        assert_eq!(env.cipher, E2eeCipher::Aes256Gcm);
        assert_eq!(env.blob_kind, E2eeBlobKind::Project);
        assert_eq!(env.key_epoch, 1);
        assert_ne!(ct.as_slice(), plaintext);

        let dec = decrypt_blob(&dek, "acme/flight-ctrl", "rev-1", &env, &ct)?;
        assert_eq!(dec, plaintext);

        // Wrong project_id AAD must fail decryption.
        assert!(decrypt_blob(&dek, "acme/other-board", "rev-1", &env, &ct).is_err());
        // Wrong scope_id AAD must fail decryption.
        assert!(decrypt_blob(&dek, "acme/flight-ctrl", "rev-2", &env, &ct).is_err());
        // Swapping blob kind in envelope must fail AAD check.
        let mut swapped_kind = env.clone();
        swapped_kind.blob_kind = E2eeBlobKind::Bom;
        assert!(decrypt_blob(&dek, "acme/flight-ctrl", "rev-1", &swapped_kind, &ct).is_err());
        // Changing key epoch must fail AAD check.
        let mut wrong_epoch = env.clone();
        wrong_epoch.key_epoch = 2;
        assert!(decrypt_blob(&dek, "acme/flight-ctrl", "rev-1", &wrong_epoch, &ct).is_err());
        // Tampering ciphertext must fail authentication tag.
        let mut tampered = ct.clone();
        tampered[0] ^= 0x01;
        assert!(decrypt_blob(&dek, "acme/flight-ctrl", "rev-1", &env, &tampered).is_err());
        // Wrong DEK must fail.
        let other_dek = ProjectDek::generate()?;
        assert!(decrypt_blob(&other_dek, "acme/flight-ctrl", "rev-1", &env, &ct).is_err());
        Ok(())
    }

    #[test]
    fn x25519_wrap_unwrap_dek_for_owner_collaborator_and_org_escrow()
    -> Result<(), Box<dyn std::error::Error>> {
        let owner = AccountKeypair::generate()?;
        let collab = AccountKeypair::generate()?;
        let escrow = AccountKeypair::generate()?;
        let outsider = AccountKeypair::generate()?;
        let dek = ProjectDek::generate()?;

        let recipients = vec![
            DekRecipient {
                kind: RecipientKind::Account,
                id: "acct-owner".into(),
                x25519_pub_b64: owner.public_key_b64(),
            },
            DekRecipient {
                kind: RecipientKind::Account,
                id: "acct-collab".into(),
                x25519_pub_b64: collab.public_key_b64(),
            },
            DekRecipient {
                kind: RecipientKind::OrgEscrow,
                id: "org-acme".into(),
                x25519_pub_b64: escrow.public_key_b64(),
            },
        ];
        let wrapped_list = wrap_dek_for_recipients(&dek, "acme/flight-ctrl", 3, &recipients)?;
        assert_eq!(wrapped_list.deks.len(), 3);

        let u_owner = unwrap_project_dek(&owner, &wrapped_list, "acme/flight-ctrl", 3)?;
        assert_eq!(u_owner.as_bytes(), dek.as_bytes());

        let u_collab = unwrap_project_dek(&collab, &wrapped_list, "acme/flight-ctrl", 3)?;
        assert_eq!(u_collab.as_bytes(), dek.as_bytes());

        let u_escrow = unwrap_project_dek(&escrow, &wrapped_list, "acme/flight-ctrl", 3)?;
        assert_eq!(u_escrow.as_bytes(), dek.as_bytes());

        // Outsider cannot unwrap.
        assert!(unwrap_project_dek(&outsider, &wrapped_list, "acme/flight-ctrl", 3).is_err());
        // Wrong project_id AAD cannot unwrap.
        assert!(unwrap_project_dek(&owner, &wrapped_list, "acme/wrong", 3).is_err());
        // Wrong epoch cannot unwrap.
        assert!(unwrap_project_dek(&owner, &wrapped_list, "acme/flight-ctrl", 4).is_err());
        Ok(())
    }

    #[test]
    fn recovery_key_phrase_and_hex_round_trip_and_detect_typos()
    -> Result<(), Box<dyn std::error::Error>> {
        let kp = AccountKeypair::generate()?;
        let rk = kp.export_recovery_key();
        let words = rk.to_words();
        assert_eq!(words.len(), 24);
        let phrase = rk.to_phrase();
        let hex = rk.to_hex_key();
        assert!(hex.starts_with("SSK1-"));

        let restored_phrase = AccountKeypair::from_recovery_key(&phrase)?;
        assert_eq!(restored_phrase.public_key_bytes(), kp.public_key_bytes());
        assert_eq!(restored_phrase.fingerprint(), kp.fingerprint());

        let restored_hex = AccountKeypair::from_recovery_key(&hex)?;
        assert_eq!(restored_hex.public_key_bytes(), kp.public_key_bytes());

        // Flip one word -> checksum mismatch.
        let mut bad_words = words.clone();
        bad_words[0] = if bad_words[0] == "amber-anode" {
            "zinc-via".into()
        } else {
            "amber-anode".into()
        };
        assert!(AccountKeypair::from_recovery_key(&bad_words.join(" ")).is_err());

        // Corrupt last hex char -> checksum mismatch.
        let mut bad_hex = hex.clone();
        let last = bad_hex.pop().unwrap_or('0');
        bad_hex.push(if last == '0' { '1' } else { '0' });
        assert!(AccountKeypair::from_recovery_key(&bad_hex).is_err());
        Ok(())
    }

    #[test]
    fn keychain_store_load_delete_uses_memory_store() -> Result<(), Box<dyn std::error::Error>> {
        let store = Memory::default();
        let url = "https://hub.sparksmith.io";
        assert!(load_keypair_from(&store, url)?.is_none());

        let kp = AccountKeypair::generate()?;
        store_keypair_in(&store, url, &kp)?;

        let loaded = load_keypair_from(&store, url)?.ok_or("expected stored keypair")?;
        assert_eq!(loaded.public_key_bytes(), kp.public_key_bytes());
        assert!(delete_keypair_from(&store, url)?);
        assert!(load_keypair_from(&store, url)?.is_none());
        Ok(())
    }

    #[test]
    fn hub_e2ee_client_hits_contract_1_9_endpoints() -> Result<(), Box<dyn std::error::Error>> {
        let listener = TcpListener::bind("127.0.0.1:0")?;
        let addr = listener.local_addr()?;

        let kp = AccountKeypair::generate()?;
        let pub_b64 = kp.public_key_b64();
        let expected_keys_json = serde_json::to_string(&AccountE2eeKeys {
            x25519_pub_b64: pub_b64.clone(),
            recovery_blob_b64: None,
            updated_at: 1_770_000_000,
            recovery: None,
            expected_updated_at: None,
        })?;
        let expected_policy_json = serde_json::to_string(&ProjectE2eePolicy {
            enabled: true,
            allow_browser_preview: false,
            key_epoch: 1,
            org_escrow_pubkey_b64: None,
            expected_epoch: None,
        })?;
        let expected_deks_json = serde_json::to_string(&WrappedDekList::default())?;
        let sha =
            ContentHash::parse("0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef")
                .ok_or("valid sha")?;
        let milestone = MilestoneTag {
            name: "Rev A".into(),
            stage: MilestoneStage::Evt,
            revision: sha,
            fab_archive_sha256: None,
            signoff_ids: vec![],
            author_sig: "ed25519:test".into(),
            created_at: 1_770_000_001,
        };
        let expected_ms_json = serde_json::to_string(&MilestoneList {
            milestones: vec![milestone.clone()],
        })?;

        let server = std::thread::spawn(move || {
            let responses = [
                ("PUT /v1/account/e2ee/keys", expected_keys_json.clone()),
                ("GET /v1/account/e2ee/keys", expected_keys_json),
                (
                    "PUT /v1/projects/acme/flight/e2ee/policy",
                    expected_policy_json.clone(),
                ),
                (
                    "GET /v1/projects/acme/flight/e2ee/policy",
                    expected_policy_json,
                ),
                (
                    "PUT /v1/projects/acme/flight/e2ee/deks",
                    expected_deks_json.clone(),
                ),
                ("GET /v1/projects/acme/flight/e2ee/deks", expected_deks_json),
                (
                    "GET /v1/projects/acme/flight/boards/main/milestones",
                    expected_ms_json,
                ),
            ];
            for (expected_prefix, body) in responses {
                if let Ok((mut stream, _)) = listener.accept() {
                    let req = read_http_request(&mut stream);
                    assert!(
                        req.starts_with(expected_prefix),
                        "expected {expected_prefix}, got {req}"
                    );
                    write_http_response(&mut stream, &body);
                }
            }
        });

        let client = HubE2eeClient::new(
            &format!("http://{addr}"),
            Secret::new("test-token").ok_or("secret")?,
        )?;
        let pref = ProjectRef {
            publisher: PublisherSlug::parse("acme").ok_or("pub")?,
            project: EntryName::parse("flight").ok_or("proj")?,
        };
        let put_keys = client.put_account_keys(&kp.to_wire_public_keys(None))?;
        assert_eq!(put_keys.x25519_pub_b64, pub_b64);
        let got_keys = client.get_account_keys()?.ok_or("keys")?;
        assert_eq!(got_keys.x25519_pub_b64, pub_b64);

        let policy = ProjectE2eePolicy {
            enabled: true,
            allow_browser_preview: false,
            key_epoch: 1,
            org_escrow_pubkey_b64: None,
            expected_epoch: Some(0),
        };
        assert!(client.put_project_policy(&pref, &policy)?.enabled);
        assert!(client.get_project_policy(&pref)?.enabled);
        assert!(
            client
                .put_project_deks(&pref, &WrappedDekList::default())?
                .deks
                .is_empty()
        );
        assert!(client.get_project_deks(&pref)?.deks.is_empty());
        let ms = client.list_milestones(&pref)?;
        assert_eq!(ms.milestones.len(), 1);
        assert_eq!(ms.milestones[0].name, "Rev A");
        let _ = server.join();
        Ok(())
    }

    #[test]
    fn per_asset_envelopes_match_contract_golden_vector_and_revision_aad()
    -> Result<(), Box<dyn std::error::Error>> {
        let golden_json = include_str!("../../hub-contract/vectors/e2ee-revision-envelopes.json");
        let golden: E2eeRevisionEnvelopes = serde_json::from_str(golden_json)?;
        golden.check()?;

        // Reproduce the exact golden nonces and verify every asset encrypts/decrypts
        // under canonical `revision_aad("maker", "blinky", kind, 1)` and produces
        // the exact golden `E2eeRevisionEnvelopes` JSON.
        let dek = ProjectDek::from_bytes([0x42u8; KEY_LEN]);
        let (proj_env, proj_ct) = encrypt_revision_asset_with_nonce(
            &dek,
            "maker",
            "blinky",
            "main",
            E2eeBlobAsset::File,
            1,
            &[0x00; NONCE_LEN],
            b"sparksmith-file-bytes",
        )?;
        let (top_env, top_ct) = encrypt_revision_asset_with_nonce(
            &dek,
            "maker",
            "blinky",
            "main",
            E2eeBlobAsset::Top,
            1,
            &[0x01; NONCE_LEN],
            b"top-png-bytes",
        )?;
        let (bot_env, bot_ct) = encrypt_revision_asset_with_nonce(
            &dek,
            "maker",
            "blinky",
            "main",
            E2eeBlobAsset::Bottom,
            1,
            &[0x02; NONCE_LEN],
            b"bottom-png-bytes",
        )?;
        let (model_env, model_ct) = encrypt_revision_asset_with_nonce(
            &dek,
            "maker",
            "blinky",
            "main",
            E2eeBlobAsset::Model,
            1,
            &[0x03; NONCE_LEN],
            b"glb-model-bytes",
        )?;
        let (bom_env, bom_ct) = encrypt_revision_asset_with_nonce(
            &dek,
            "maker",
            "blinky",
            "main",
            E2eeBlobAsset::Bom,
            1,
            &[0x04; NONCE_LEN],
            br#"{"format":1,"lines":[]}"#,
        )?;

        let built = E2eeRevisionEnvelopes {
            project: proj_env,
            top: Some(top_env),
            bottom: Some(bot_env),
            model: Some(model_env),
            bom: Some(bom_env),
        };
        assert_eq!(built, golden);
        assert_eq!(serde_json::to_string(&built)?, golden_json);
        assert_eq!(
            revision_aad_for_asset("maker", "blinky", "main", E2eeBlobAsset::File, 1),
            "sparksmith-e2ee-v2|maker/blinky|board:main|revision|file|project|1"
        );
        assert_eq!(
            revision_aad_for_asset("maker", "blinky", "main", E2eeBlobAsset::Top, 1),
            "sparksmith-e2ee-v2|maker/blinky|board:main|revision|top|preview_png|1"
        );
        assert_eq!(
            revision_aad_for_asset("maker", "blinky", "main", E2eeBlobAsset::Bottom, 1),
            "sparksmith-e2ee-v2|maker/blinky|board:main|revision|bottom|preview_png|1"
        );
        assert_eq!(
            revision_aad_for_asset("maker", "blinky", "main", E2eeBlobAsset::Model, 1),
            "sparksmith-e2ee-v2|maker/blinky|board:main|revision|model|preview_glb|1"
        );
        assert_eq!(
            revision_aad_for_asset("maker", "blinky", "main", E2eeBlobAsset::Bom, 1),
            "sparksmith-e2ee-v2|maker/blinky|board:main|revision|bom|bom|1"
        );

        // Decrypt every asset independently using its own envelope.
        assert_eq!(
            decrypt_revision_asset(
                &dek,
                "maker",
                "blinky",
                "main",
                E2eeBlobAsset::File,
                &built.project,
                &proj_ct
            )?,
            b"sparksmith-file-bytes"
        );
        assert_eq!(
            decrypt_revision_asset(
                &dek,
                "maker",
                "blinky",
                "main",
                E2eeBlobAsset::Top,
                built.for_asset(E2eeBlobAsset::Top).ok_or("top")?,
                &top_ct,
            )?,
            b"top-png-bytes"
        );
        assert_eq!(
            decrypt_revision_asset(
                &dek,
                "maker",
                "blinky",
                "main",
                E2eeBlobAsset::Bottom,
                built.for_asset(E2eeBlobAsset::Bottom).ok_or("bottom")?,
                &bot_ct,
            )?,
            b"bottom-png-bytes"
        );
        assert_eq!(
            decrypt_revision_asset(
                &dek,
                "maker",
                "blinky",
                "main",
                E2eeBlobAsset::Model,
                built.for_asset(E2eeBlobAsset::Model).ok_or("model")?,
                &model_ct,
            )?,
            b"glb-model-bytes"
        );
        assert_eq!(
            decrypt_revision_asset(
                &dek,
                "maker",
                "blinky",
                "main",
                E2eeBlobAsset::Bom,
                built.for_asset(E2eeBlobAsset::Bom).ok_or("bom")?,
                &bom_ct,
            )?,
            br#"{"format":1,"lines":[]}"#
        );

        // Cross-slot substitution (including Top <-> Bottom sharing PreviewPng!) MUST fail.
        assert!(
            decrypt_revision_asset(
                &dek,
                "maker",
                "blinky",
                "main",
                E2eeBlobAsset::Top,
                &built.project,
                &top_ct
            )
            .is_err()
        );
        assert!(
            decrypt_revision_asset(
                &dek,
                "maker",
                "blinky",
                "main",
                E2eeBlobAsset::File,
                &built.project,
                &bom_ct
            )
            .is_err()
        );
        assert!(
            decrypt_revision_asset(
                &dek,
                "maker",
                "blinky",
                "main",
                E2eeBlobAsset::Bottom,
                built.for_asset(E2eeBlobAsset::Top).ok_or("top")?,
                &top_ct,
            )
            .is_err(),
            "swapping Top ciphertext+envelope into Bottom slot MUST fail AEAD decryption"
        );
        assert!(
            decrypt_revision_asset(
                &dek,
                "maker",
                "blinky",
                "main",
                E2eeBlobAsset::Top,
                built.for_asset(E2eeBlobAsset::Bottom).ok_or("bottom")?,
                &bot_ct,
            )
            .is_err(),
            "swapping Bottom ciphertext+envelope into Top slot MUST fail AEAD decryption"
        );

        // Cross-board substitution (`main` <-> `sensor`) MUST fail AEAD decryption.
        assert!(
            decrypt_revision_asset(
                &dek,
                "maker",
                "blinky",
                "sensor",
                E2eeBlobAsset::File,
                &built.project,
                &proj_ct,
            )
            .is_err(),
            "swapping main board ciphertext into sensor board MUST fail AEAD decryption"
        );

        // Full `encrypt_revision_bundle` generates 5 distinct random nonces and passes check().
        let pref = ProjectRef {
            publisher: PublisherSlug::parse("maker").ok_or("pub")?,
            project: EntryName::parse("blinky").ok_or("proj")?,
        };
        let bundle = encrypt_revision_bundle(
            &dek, &pref, "sensor", 2, b"proj", b"glb", b"top", b"bot", b"{}",
        )?;
        bundle.envelopes.check()?;
        assert_eq!(
            decrypt_revision_asset(
                &dek,
                "maker",
                "blinky",
                "sensor",
                E2eeBlobAsset::Bom,
                bundle
                    .envelopes
                    .for_asset(E2eeBlobAsset::Bom)
                    .ok_or("bom")?,
                &bundle.bom_ciphertext,
            )?,
            b"{}"
        );
        assert!(
            decrypt_revision_asset(
                &dek,
                "maker",
                "blinky",
                "main",
                E2eeBlobAsset::Bom,
                bundle
                    .envelopes
                    .for_asset(E2eeBlobAsset::Bom)
                    .ok_or("bom")?,
                &bundle.bom_ciphertext,
            )
            .is_err(),
            "decrypting sensor bundle under main board slug MUST fail"
        );
        Ok(())
    }

    #[test]
    fn historical_epoch_dek_lookup_via_for_epoch_decrypts_older_revisions()
    -> Result<(), Box<dyn std::error::Error>> {
        let owner = AccountKeypair::generate()?;
        let dek1 = ProjectDek::generate()?;
        let dek2 = ProjectDek::generate()?;
        let recipients = [DekRecipient {
            kind: RecipientKind::Account,
            id: "acme".into(),
            x25519_pub_b64: owner.public_key_b64(),
        }];
        let mut combined = wrap_dek_for_recipients_with_expected_epoch(
            &dek1,
            "acme/ctrl",
            1,
            Some(0),
            &recipients,
        )?;
        assert_eq!(combined.expected_epoch, Some(0));
        let epoch2 = wrap_dek_for_recipients_with_expected_epoch(
            &dek2,
            "acme/ctrl",
            2,
            Some(1),
            &recipients,
        )?;
        assert_eq!(epoch2.expected_epoch, Some(1));
        combined.deks.extend(epoch2.deks);

        let u1 = unwrap_project_dek(&owner, &combined, "acme/ctrl", 1)?;
        let u2 = unwrap_project_dek(&owner, &combined, "acme/ctrl", 2)?;
        assert_eq!(u1.as_bytes(), dek1.as_bytes());
        assert_eq!(u2.as_bytes(), dek2.as_bytes());
        Ok(())
    }

    #[test]
    fn wrap_and_unwrap_dek_reject_low_order_and_all_zero_x25519_points()
    -> Result<(), Box<dyn std::error::Error>> {
        let kp = AccountKeypair::generate()?;
        let dek = ProjectDek::generate()?;
        let low_order_points = [
            B64.encode([0u8; KEY_LEN]),
            B64.encode({
                let mut p = [0u8; KEY_LEN];
                p[0] = 1;
                p
            }),
        ];
        for bad_pub in &low_order_points {
            assert!(
                wrap_dek(
                    &dek,
                    RecipientKind::Account,
                    "acct_1",
                    bad_pub,
                    "maker/blinky",
                    1,
                )
                .is_err(),
                "wrap_dek MUST reject low-order/all-zero X25519 public key {bad_pub}"
            );
            let forged = WrappedDek {
                recipient_kind: RecipientKind::Account,
                recipient_id: "acct_1".into(),
                key_epoch: 1,
                ephemeral_x25519_pub_b64: bad_pub.clone(),
                nonce_b64: B64.encode([7u8; NONCE_LEN]),
                wrapped_key_b64: B64.encode([9u8; 48]),
            };
            assert!(
                unwrap_dek(&kp, &forged, "maker/blinky").is_err(),
                "unwrap_dek MUST reject low-order/all-zero ephemeral X25519 key {bad_pub}"
            );
        }
        Ok(())
    }

    #[test]
    fn account_recovery_passphrase_utf16_bounds_and_nfc_no_trim()
    -> Result<(), Box<dyn std::error::Error>> {
        let salt = [0x55u8; RECOVERY_PASSPHRASE_SALT_BYTES];
        // Empty passphrase rejected (0 UTF-16 code units).
        assert!(derive_account_recovery_passphrase_key("", &salt).is_err());
        // 1025 ASCII chars (1025 UTF-16 code units) rejected.
        let too_long_ascii = "a".repeat(1025);
        assert!(derive_account_recovery_passphrase_key(&too_long_ascii, &salt).is_err());
        // 513 emoji (each is a surrogate pair = 2 UTF-16 code units -> 1026 units) rejected BEFORE NFC.
        let too_long_surrogates = "🔑".repeat(513);
        assert_eq!(too_long_surrogates.encode_utf16().count(), 1026);
        assert!(derive_account_recovery_passphrase_key(&too_long_surrogates, &salt).is_err());
        // 513 NFD "e\u{0301}" sequences = 1026 UTF-16 code units BEFORE NFC (even though NFC would be 513!).
        let too_long_nfd = "e\u{0301}".repeat(513);
        assert_eq!(too_long_nfd.encode_utf16().count(), 1026);
        assert!(derive_account_recovery_passphrase_key(&too_long_nfd, &salt).is_err());

        // NFC equivalence + NO trimming verified via seal/unseal.
        let kp = AccountKeypair::from_secret_bytes([0x24u8; KEY_LEN]);
        let key_id = B64URL.encode([0x33u8; 16]);
        let sealed =
            seal_account_recovery_passphrase(&kp, "acct_1", &key_id, "cafe\u{0301} ", Some(0))?;
        // NFC-composed equivalent with trailing space unlocks identically.
        let recovered = unseal_account_recovery_passphrase(&sealed, "café ")?;
        assert_eq!(recovered.secret_bytes(), kp.secret_bytes());
        // Trimmed passphrase MUST FAIL (no trimming allowed).
        assert!(unseal_account_recovery_passphrase(&sealed, "café").is_err());
        Ok(())
    }

    fn build_deterministic_wrapped_dek(
        dek: &ProjectDek,
        eph_secret_bytes: [u8; KEY_LEN],
        recipient_pub_b64: &str,
        recipient_id: &str,
        project_id: &str,
        key_epoch: u32,
        nonce_bytes: [u8; NONCE_LEN],
    ) -> Result<(String, WrappedDek), Box<dyn std::error::Error>> {
        let recipient_pub = decode_x25519_pub(recipient_pub_b64)?;
        let eph_secret = StaticSecret::from(eph_secret_bytes);
        let eph_pub = PublicKey::from(&eph_secret);
        let shared = eph_secret.diffie_hellman(&recipient_pub);
        if !shared.was_contributory() {
            return Err("non-contributory test key".into());
        }
        let info = dek_wrap_info(project_id, RecipientKind::Account, recipient_id, key_epoch);
        let hk = Hkdf::<Sha256>::new(Some(DEK_WRAP_SALT), shared.as_bytes());
        let mut kek = [0u8; KEY_LEN];
        hk.expand(info.as_bytes(), &mut kek)
            .map_err(|_| "hkdf expand")?;
        let wrapped_key =
            aes_gcm_encrypt_exact(&kek, &nonce_bytes, dek.as_bytes(), info.as_bytes())?;
        Ok((
            info,
            WrappedDek {
                recipient_kind: RecipientKind::Account,
                recipient_id: recipient_id.to_owned(),
                key_epoch,
                ephemeral_x25519_pub_b64: B64.encode(eph_pub.to_bytes()),
                nonce_b64: B64.encode(nonce_bytes),
                wrapped_key_b64: B64.encode(wrapped_key),
            },
        ))
    }

    fn build_account_recovery_v1_golden()
    -> Result<(serde_json::Value, AccountE2eeKeys), Box<dyn std::error::Error>> {
        let mut secret = [0u8; KEY_LEN];
        for (i, b) in secret.iter_mut().enumerate() {
            *b = 0x10u8.wrapping_add(i as u8);
        }
        let kp = AccountKeypair::from_secret_bytes(secret);
        let x25519_pub_b64 = kp.public_key_b64();
        let account_id = "acct_1";
        let key_id = B64URL.encode([0x11u8; 16]);
        let mut recovery_key = [0u8; KEY_LEN];
        for (i, b) in recovery_key.iter_mut().enumerate() {
            *b = 0x30u8.wrapping_add(i as u8);
        }
        let mut recovery_nonce = [0u8; NONCE_LEN];
        for (i, b) in recovery_nonce.iter_mut().enumerate() {
            *b = 0x60u8.wrapping_add(i as u8);
        }

        // Passphrase slot inputs (NFD with combining accent + trailing space -> tests NFC + no-trim).
        let raw_nfd = "cafe\u{0301} spark-2026 ";
        let normalized_nfc: String = raw_nfd.nfc().collect();
        let mut pass_salt = [0u8; RECOVERY_PASSPHRASE_SALT_BYTES];
        for (i, b) in pass_salt.iter_mut().enumerate() {
            *b = 0x70u8.wrapping_add(i as u8);
        }
        let mut pass_slot_nonce = [0u8; NONCE_LEN];
        for (i, b) in pass_slot_nonce.iter_mut().enumerate() {
            *b = 0x80u8.wrapping_add(i as u8);
        }

        // Passkey PRF slot inputs.
        let credential_id_b64url = B64URL.encode([0x90u8; 16]);
        let rp_id = "hub.sparksmith.io";
        let mut prf_salt = [0u8; KEY_LEN];
        for (i, b) in prf_salt.iter_mut().enumerate() {
            *b = 0xa0u8.wrapping_add(i as u8);
        }
        let mut prf_output = [0u8; KEY_LEN];
        for (i, b) in prf_output.iter_mut().enumerate() {
            *b = 0xc0u8.wrapping_add(i as u8);
        }
        let mut prf_slot_nonce = [0u8; NONCE_LEN];
        for (i, b) in prf_slot_nonce.iter_mut().enumerate() {
            *b = 0xe0u8.wrapping_add(i as u8);
        }

        let context_c = account_recovery_context(account_id, &key_id, &x25519_pub_b64)?;
        let passphrase_slot_aad = account_recovery_slot_aad(
            account_id,
            &key_id,
            &x25519_pub_b64,
            RecoverySlotKind::Passphrase,
        )?;
        let passkey_prf_slot_aad = account_recovery_slot_aad(
            account_id,
            &key_id,
            &x25519_pub_b64,
            RecoverySlotKind::PasskeyPrf,
        )?;

        let pass_slot_key = derive_account_recovery_passphrase_key(raw_nfd, &pass_salt)?;
        let prf_slot_key =
            derive_account_recovery_prf_key(&prf_output, &prf_salt, &passkey_prf_slot_aad)?;

        let prf_keys = seal_account_recovery_prf_deterministic(
            &kp,
            account_id,
            &key_id,
            &credential_id_b64url,
            rp_id,
            &prf_salt,
            &prf_output,
            &recovery_key,
            &recovery_nonce,
            &prf_slot_nonce,
            None,
        )?;
        let pass_keys = seal_account_recovery_passphrase_deterministic(
            &kp,
            account_id,
            &key_id,
            raw_nfd,
            &recovery_key,
            &recovery_nonce,
            &pass_salt,
            &pass_slot_nonce,
            None,
        )?;
        assert_eq!(prf_keys.recovery_blob_b64, pass_keys.recovery_blob_b64);

        let prf_slot = prf_keys
            .recovery
            .as_ref()
            .and_then(|r| r.slots.first())
            .cloned()
            .ok_or("prf slot")?;
        let pass_slot = pass_keys
            .recovery
            .as_ref()
            .and_then(|r| r.slots.first())
            .cloned()
            .ok_or("pass slot")?;

        let dual_keys = AccountE2eeKeys {
            x25519_pub_b64: x25519_pub_b64.clone(),
            recovery_blob_b64: prf_keys.recovery_blob_b64.clone(),
            updated_at: 1_765_300_000,
            recovery: Some(AccountRecoveryDescriptor {
                version: ACCOUNT_RECOVERY_VERSION,
                suite: ACCOUNT_RECOVERY_SUITE.to_owned(),
                account_id: account_id.to_owned(),
                key_id: key_id.clone(),
                nonce_b64: B64.encode(recovery_nonce),
                slots: vec![prf_slot, pass_slot],
            }),
            expected_updated_at: None,
        };
        dual_keys.check()?;

        // Step 5 member DEK unwrap chain.
        let dek = ProjectDek::from_bytes([0x5au8; KEY_LEN]);
        let eph_secret = [0x2bu8; KEY_LEN];
        let wrap_nonce = [0x1cu8; NONCE_LEN];
        let (wrap_info, wrapped_dek) = build_deterministic_wrapped_dek(
            &dek,
            eph_secret,
            &x25519_pub_b64,
            account_id,
            "maker/blinky",
            2,
            wrap_nonce,
        )?;

        let mut wrong_prf = prf_output;
        wrong_prf[0] ^= 0x01;
        let mut bad_rec_nonce = recovery_nonce;
        bad_rec_nonce[0] ^= 0x01;
        let mut bad_slot_nonce = pass_slot_nonce;
        bad_slot_nonce[0] ^= 0x01;
        let other_kp = AccountKeypair::from_secret_bytes([0x77u8; KEY_LEN]);

        let mut bad_version = dual_keys.clone();
        if let Some(rec) = bad_version.recovery.as_mut() {
            rec.version = 2;
        }
        let mut bad_suite = dual_keys.clone();
        if let Some(rec) = bad_suite.recovery.as_mut() {
            rec.suite = "account-recovery-v2".into();
        }
        let mut bad_kdf = dual_keys.clone();
        if let Some(rec) = bad_kdf.recovery.as_mut()
            && let Some(RecoverySlot::Passphrase { kdf_profile, .. }) = rec.slots.get_mut(1)
        {
            *kdf_profile = "argon2id-16m-v1".into();
        }
        let mut empty_slots = dual_keys.clone();
        if let Some(rec) = empty_slots.recovery.as_mut() {
            rec.slots.clear();
        }
        let mut dup_slot_kind = dual_keys.clone();
        if let Some(rec) = dup_slot_kind.recovery.as_mut() {
            let first = rec.slots[0].clone();
            rec.slots = vec![first.clone(), first];
        }
        let mut short_nonce = dual_keys.clone();
        if let Some(rec) = short_nonce.recovery.as_mut() {
            rec.nonce_b64 = B64.encode([0u8; 11]);
        }
        let mut short_blob = dual_keys.clone();
        short_blob.recovery_blob_b64 = Some(B64.encode([0u8; 47]));
        let mut bad_acct_id = dual_keys.clone();
        if let Some(rec) = bad_acct_id.recovery.as_mut() {
            rec.account_id = "acct with space".into();
        }

        let vector = serde_json::json!({
            "version": ACCOUNT_RECOVERY_VERSION,
            "suite": ACCOUNT_RECOVERY_SUITE,
            "inputs": {
                "account_id": account_id,
                "key_id": key_id,
                "x25519_secret_b64": B64.encode(secret),
                "x25519_pub_b64": x25519_pub_b64,
                "recovery_key_b64": B64.encode(recovery_key),
                "recovery_nonce_b64": B64.encode(recovery_nonce),
                "passphrase": {
                    "raw_nfd": raw_nfd,
                    "normalized_nfc": normalized_nfc,
                    "kdf_profile": ARGON2ID_64M_V1_PROFILE,
                    "salt_b64": B64.encode(pass_salt),
                    "slot_nonce_b64": B64.encode(pass_slot_nonce),
                    "derived_slot_key_b64": B64.encode(pass_slot_key),
                },
                "passkey_prf": {
                    "credential_id_b64url": credential_id_b64url,
                    "rp_id": rp_id,
                    "prf_salt_b64": B64.encode(prf_salt),
                    "prf_output_b64": B64.encode(prf_output),
                    "slot_nonce_b64": B64.encode(prf_slot_nonce),
                    "derived_slot_key_b64": B64.encode(prf_slot_key),
                }
            },
            "expected": {
                "context_c": context_c,
                "passphrase_slot_aad": passphrase_slot_aad,
                "passkey_prf_slot_aad": passkey_prf_slot_aad,
                "account_e2ee_keys": dual_keys,
            },
            "member_unwrap_chain": {
                "project_id": "maker/blinky",
                "key_epoch": 2,
                "dek_b64": B64.encode(dek.as_bytes()),
                "ephemeral_secret_b64": B64.encode(eph_secret),
                "wrap_nonce_b64": B64.encode(wrap_nonce),
                "wrap_info_and_aad": wrap_info,
                "wrapped_dek": wrapped_dek,
            },
            "negative_cases": {
                "wrong_passphrase_trimmed": "café spark-2026",
                "wrong_prf_output_b64": B64.encode(wrong_prf),
                "mutated_account_id": "acct_2",
                "mutated_key_id": B64URL.encode([0x22u8; 16]),
                "mutated_x25519_pub_b64": other_kp.public_key_b64(),
                "mutated_recovery_nonce_b64": B64.encode(bad_rec_nonce),
                "mutated_slot_nonce_b64": B64.encode(bad_slot_nonce),
                "low_order_x25519_pubs_b64": [
                    B64.encode([0u8; KEY_LEN]),
                    B64.encode({
                        let mut p = [0u8; KEY_LEN];
                        p[0] = 1;
                        p
                    }),
                ],
                "invalid_descriptors": [
                    { "reason": "unsupported version", "document": bad_version },
                    { "reason": "unsupported suite", "document": bad_suite },
                    { "reason": "unsupported kdf_profile", "document": bad_kdf },
                    { "reason": "empty slots", "document": empty_slots },
                    { "reason": "duplicate slot kind", "document": dup_slot_kind },
                    { "reason": "11-byte recovery nonce", "document": short_nonce },
                    { "reason": "47-byte recovery_blob_b64", "document": short_blob },
                    { "reason": "non-ASCII/space account_id", "document": bad_acct_id },
                ]
            }
        });
        Ok((vector, dual_keys))
    }

    fn build_snapshot_v1_golden() -> Result<serde_json::Value, Box<dyn std::error::Error>> {
        let publisher = PublisherSlug::parse("maker").ok_or("publisher")?;
        let project = EntryName::parse("blinky").ok_or("project")?;
        let board = BoardSlug::parse("sensor").ok_or("board")?;
        let revision =
            ContentHash::parse("24c16ea177f9c605003e2ba4d65a4a287e419d817e4eb393b7a23074d94bfe93")
                .ok_or("revision")?;
        let top_pt = b"\x89PNG\r\n\x1a\nsnapshot-top-render-v1".to_vec();
        let bom_pt =
            br#"{"format":1,"lines":[{"designators":["R1"],"quantity":1,"fitted":true}]}"#.to_vec();

        // Case 1: fragment-only
        let frag_id = SnapshotId::from_bytes(&[0x11u8; 32]);
        let frag_salt = SnapshotId::from_bytes(&[0x22u8; 32]);
        let frag_expires = 1_765_386_400u64;
        let frag_link = SnapshotLinkSecret::from_bytes([0x33u8; KEY_LEN]);
        let frag_sk = [0x44u8; KEY_LEN];
        let frag_unlock_nonce = [0x51u8; NONCE_LEN];
        let frag_manifest_nonce = [0x52u8; NONCE_LEN];
        let mut frag_asset_nonces = BTreeMap::new();
        frag_asset_nonces.insert(E2eeBlobAsset::Top, [0x53u8; NONCE_LEN]);
        frag_asset_nonces.insert(E2eeBlobAsset::Bom, [0x54u8; NONCE_LEN]);

        let frag_input = SnapshotSealInput {
            id: frag_id.clone(),
            snapshot: frag_salt.clone(),
            expires_at: frag_expires,
            unlock: SnapshotUnlockMode::Fragment,
            publisher: publisher.clone(),
            project: project.clone(),
            board: board.clone(),
            revision,
            assets: vec![
                (E2eeBlobAsset::Top, top_pt.clone()),
                (E2eeBlobAsset::Bom, bom_pt.clone()),
            ],
            opaque_export_key: None,
        };
        let frag_sealed = seal_snapshot_share_deterministic(
            &frag_input,
            frag_link.clone(),
            &frag_sk,
            &frag_unlock_nonce,
            &frag_manifest_nonce,
            &frag_asset_nonces,
        )?;
        let frag_s = snapshot_context(
            &frag_id,
            &frag_salt,
            frag_expires,
            SnapshotUnlockMode::Fragment,
        )?;
        let frag_unlock_key = derive_snapshot_unlock_key(
            &frag_salt,
            &frag_s,
            SnapshotUnlockMode::Fragment,
            frag_link.as_bytes(),
            None,
        )?;

        // Case 2: fragment_and_pin with fixed 64-byte OPAQUE export key
        let pin_id = SnapshotId::from_bytes(&[0x61u8; 32]);
        let pin_salt = SnapshotId::from_bytes(&[0x62u8; 32]);
        let pin_expires = 1_765_472_800u64;
        let pin_link = SnapshotLinkSecret::from_bytes([0x63u8; KEY_LEN]);
        let mut export_key = [0u8; SNAPSHOT_EXPORT_KEY_BYTES];
        for (i, b) in export_key.iter_mut().enumerate() {
            *b = 0x80u8.wrapping_add(i as u8);
        }
        let pin_sk = [0x64u8; KEY_LEN];
        let pin_unlock_nonce = [0x65u8; NONCE_LEN];
        let pin_manifest_nonce = [0x66u8; NONCE_LEN];
        let mut pin_asset_nonces = BTreeMap::new();
        pin_asset_nonces.insert(E2eeBlobAsset::Top, [0x67u8; NONCE_LEN]);
        pin_asset_nonces.insert(E2eeBlobAsset::Bom, [0x68u8; NONCE_LEN]);

        let pin_input = SnapshotSealInput {
            id: pin_id.clone(),
            snapshot: pin_salt.clone(),
            expires_at: pin_expires,
            unlock: SnapshotUnlockMode::FragmentAndPin,
            publisher: publisher.clone(),
            project: project.clone(),
            board: board.clone(),
            revision,
            assets: vec![
                (E2eeBlobAsset::Top, top_pt.clone()),
                (E2eeBlobAsset::Bom, bom_pt.clone()),
            ],
            opaque_export_key: Some(&export_key),
        };
        let pin_sealed = seal_snapshot_share_deterministic(
            &pin_input,
            pin_link.clone(),
            &pin_sk,
            &pin_unlock_nonce,
            &pin_manifest_nonce,
            &pin_asset_nonces,
        )?;
        let pin_s = snapshot_context(
            &pin_id,
            &pin_salt,
            pin_expires,
            SnapshotUnlockMode::FragmentAndPin,
        )?;
        let pin_unlock_key = derive_snapshot_unlock_key(
            &pin_salt,
            &pin_s,
            SnapshotUnlockMode::FragmentAndPin,
            pin_link.as_bytes(),
            Some(&export_key),
        )?;

        let mut wrong_link = *frag_link.as_bytes();
        wrong_link[0] ^= 0x01;
        let mut wrong_export = export_key;
        wrong_export[0] ^= 0x01;

        let frag_assets_b64: BTreeMap<String, String> = frag_sealed
            .encrypted_assets
            .iter()
            .map(|(k, v)| (k.as_str().to_owned(), B64.encode(v)))
            .collect();
        let pin_assets_b64: BTreeMap<String, String> = pin_sealed
            .encrypted_assets
            .iter()
            .map(|(k, v)| (k.as_str().to_owned(), B64.encode(v)))
            .collect();

        Ok(serde_json::json!({
            "suite": sparksmith_hub_contract::snapshot::SNAPSHOT_SUITE,
            "pin_profile": SNAPSHOT_PIN_PROFILE,
            "fragment_case": {
                "inputs": {
                    "id": frag_id,
                    "snapshot": frag_salt,
                    "expires_at": frag_expires,
                    "unlock": SnapshotUnlockMode::Fragment,
                    "publisher": publisher,
                    "project": project,
                    "board": board,
                    "revision": revision,
                    "link_secret_b64url": frag_link.to_b64url(),
                    "snapshot_key_b64": B64.encode(frag_sk),
                    "unlock_nonce_b64": B64.encode(frag_unlock_nonce),
                    "manifest_nonce_b64": B64.encode(frag_manifest_nonce),
                    "assets": [
                        {
                            "asset": "top",
                            "nonce_b64": B64.encode(frag_asset_nonces[&E2eeBlobAsset::Top]),
                            "plaintext_b64": B64.encode(&top_pt),
                        },
                        {
                            "asset": "bom",
                            "nonce_b64": B64.encode(frag_asset_nonces[&E2eeBlobAsset::Bom]),
                            "plaintext_b64": B64.encode(&bom_pt),
                        }
                    ]
                },
                "expected": {
                    "context_s": frag_s,
                    "manifest_aad": snapshot_manifest_aad(&frag_s),
                    "asset_aads": {
                        "top": snapshot_asset_aad(&frag_s, &publisher, &project, &board, &revision, E2eeBlobAsset::Top)?,
                        "bom": snapshot_asset_aad(&frag_s, &publisher, &project, &board, &revision, E2eeBlobAsset::Bom)?,
                    },
                    "derived_unlock_key_b64": B64.encode(frag_unlock_key),
                    "info": frag_sealed.info,
                    "manifest_envelope": frag_sealed.manifest_envelope,
                    "seal_request": frag_sealed.seal_request,
                    "manifest": frag_sealed.manifest,
                    "encrypted_assets_b64": frag_assets_b64,
                }
            },
            "fragment_and_pin_case": {
                "inputs": {
                    "id": pin_id,
                    "snapshot": pin_salt,
                    "expires_at": pin_expires,
                    "unlock": SnapshotUnlockMode::FragmentAndPin,
                    "publisher": publisher,
                    "project": project,
                    "board": board,
                    "revision": revision,
                    "link_secret_b64url": pin_link.to_b64url(),
                    "opaque_export_key_b64": B64.encode(export_key),
                    "snapshot_key_b64": B64.encode(pin_sk),
                    "unlock_nonce_b64": B64.encode(pin_unlock_nonce),
                    "manifest_nonce_b64": B64.encode(pin_manifest_nonce),
                    "assets": [
                        {
                            "asset": "top",
                            "nonce_b64": B64.encode(pin_asset_nonces[&E2eeBlobAsset::Top]),
                            "plaintext_b64": B64.encode(&top_pt),
                        },
                        {
                            "asset": "bom",
                            "nonce_b64": B64.encode(pin_asset_nonces[&E2eeBlobAsset::Bom]),
                            "plaintext_b64": B64.encode(&bom_pt),
                        }
                    ]
                },
                "expected": {
                    "context_s": pin_s,
                    "manifest_aad": snapshot_manifest_aad(&pin_s),
                    "asset_aads": {
                        "top": snapshot_asset_aad(&pin_s, &publisher, &project, &board, &revision, E2eeBlobAsset::Top)?,
                        "bom": snapshot_asset_aad(&pin_s, &publisher, &project, &board, &revision, E2eeBlobAsset::Bom)?,
                    },
                    "derived_unlock_key_b64": B64.encode(pin_unlock_key),
                    "info": pin_sealed.info,
                    "manifest_envelope": pin_sealed.manifest_envelope,
                    "seal_request": pin_sealed.seal_request,
                    "manifest": pin_sealed.manifest,
                    "encrypted_assets_b64": pin_assets_b64,
                }
            },
            "negative_cases": {
                "wrong_link_secret_b64url": B64URL.encode(wrong_link),
                "wrong_opaque_export_key_b64": B64.encode(wrong_export),
                "substituted_expires_at": frag_expires + 1,
                "substituted_board": "other-board",
                "invalid_info_same_id_and_snapshot": {
                    "id": frag_id,
                    "snapshot": frag_id,
                    "expires_at": frag_expires,
                    "unlock": "fragment"
                },
                "invalid_info_fragment_with_pin_profile": {
                    "id": frag_id,
                    "snapshot": frag_salt,
                    "expires_at": frag_expires,
                    "unlock": "fragment",
                    "pin_profile": "opaque-v1"
                },
                "invalid_info_pin_missing_profile": {
                    "id": pin_id,
                    "snapshot": pin_salt,
                    "expires_at": pin_expires,
                    "unlock": "fragment_and_pin"
                }
            }
        }))
    }

    #[test]
    fn golden_vectors_account_recovery_v1_and_snapshot_v1_verify_end_to_end()
    -> Result<(), Box<dyn std::error::Error>> {
        let (recovery_vec, dual_keys) = build_account_recovery_v1_golden()?;
        let snapshot_vec = build_snapshot_v1_golden()?;

        let recovery_bytes = format!("{}\n", serde_json::to_string_pretty(&recovery_vec)?);
        let snapshot_bytes = format!("{}\n", serde_json::to_string_pretty(&snapshot_vec)?);
        let account_keys_bytes = serde_json::to_string(&dual_keys)?;

        if std::env::var_os("SPARKSMITH_BLESS").is_some() {
            let vectors_dir =
                std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../hub-contract/vectors");
            std::fs::write(
                vectors_dir.join("account-recovery-v1.json"),
                &recovery_bytes,
            )?;
            std::fs::write(vectors_dir.join("snapshot-v1.json"), &snapshot_bytes)?;
            std::fs::write(
                vectors_dir.join("account-e2ee-keys.json"),
                &account_keys_bytes,
            )?;
            return Ok(());
        }

        // 1. Committed fixtures match deterministic generator byte-for-byte.
        assert_eq!(
            String::from_utf8_lossy(sparksmith_hub_contract::vectors::ACCOUNT_RECOVERY_V1),
            recovery_bytes,
            "crates/hub-contract/vectors/account-recovery-v1.json out of date"
        );
        assert_eq!(
            String::from_utf8_lossy(sparksmith_hub_contract::vectors::SNAPSHOT_V1),
            snapshot_bytes,
            "crates/hub-contract/vectors/snapshot-v1.json out of date"
        );
        assert_eq!(
            String::from_utf8_lossy(sparksmith_hub_contract::vectors::ACCOUNT_E2EE_KEYS),
            account_keys_bytes,
            "crates/hub-contract/vectors/account-e2ee-keys.json out of date"
        );

        // 2. Full cryptographic verification of `account-recovery-v1.json`.
        let parsed_rec: serde_json::Value =
            serde_json::from_slice(sparksmith_hub_contract::vectors::ACCOUNT_RECOVERY_V1)?;
        let keys: AccountE2eeKeys =
            serde_json::from_value(parsed_rec["expected"]["account_e2ee_keys"].clone())?;
        let raw_nfd = parsed_rec["inputs"]["passphrase"]["raw_nfd"]
            .as_str()
            .ok_or("raw_nfd")?;
        let normalized_nfc = parsed_rec["inputs"]["passphrase"]["normalized_nfc"]
            .as_str()
            .ok_or("normalized_nfc")?;
        let prf_out_raw = B64.decode(
            parsed_rec["inputs"]["passkey_prf"]["prf_output_b64"]
                .as_str()
                .ok_or("prf_output_b64")?,
        )?;
        let prf_out: [u8; KEY_LEN] = prf_out_raw.try_into().map_err(|_| "32B prf")?;
        let expected_secret = B64.decode(
            parsed_rec["inputs"]["x25519_secret_b64"]
                .as_str()
                .ok_or("x25519_secret_b64")?,
        )?;

        // Both slots unlock the exact same X25519 private key!
        let kp_from_nfd = unseal_account_recovery_passphrase(&keys, raw_nfd)?;
        let kp_from_nfc = unseal_account_recovery_passphrase(&keys, normalized_nfc)?;
        let kp_from_prf = unseal_account_recovery_prf(&keys, &prf_out)?;
        assert_eq!(
            kp_from_nfd.secret_bytes().as_slice(),
            expected_secret.as_slice()
        );
        assert_eq!(
            kp_from_nfc.secret_bytes().as_slice(),
            expected_secret.as_slice()
        );
        assert_eq!(
            kp_from_prf.secret_bytes().as_slice(),
            expected_secret.as_slice()
        );

        // Step 5 member DEK unwrap chain succeeds with recovered keypair.
        let wrapped_dek: WrappedDek =
            serde_json::from_value(parsed_rec["member_unwrap_chain"]["wrapped_dek"].clone())?;
        let project_id = parsed_rec["member_unwrap_chain"]["project_id"]
            .as_str()
            .ok_or("project_id")?;
        let expected_dek = B64.decode(
            parsed_rec["member_unwrap_chain"]["dek_b64"]
                .as_str()
                .ok_or("dek_b64")?,
        )?;
        let unwrapped_dek = unwrap_dek(&kp_from_prf, &wrapped_dek, project_id)?;
        assert_eq!(unwrapped_dek.as_bytes().as_slice(), expected_dek.as_slice());

        // Negative cases for `account-recovery-v1`.
        let wrong_pass = parsed_rec["negative_cases"]["wrong_passphrase_trimmed"]
            .as_str()
            .ok_or("wrong_pass")?;
        assert!(unseal_account_recovery_passphrase(&keys, wrong_pass).is_err());

        let wrong_prf: [u8; KEY_LEN] = B64
            .decode(
                parsed_rec["negative_cases"]["wrong_prf_output_b64"]
                    .as_str()
                    .ok_or("wrong_prf")?,
            )?
            .try_into()
            .map_err(|_| "32B wrong prf")?;
        assert!(unseal_account_recovery_prf(&keys, &wrong_prf).is_err());

        let mut mut_acct = keys.clone();
        if let Some(rec) = mut_acct.recovery.as_mut() {
            rec.account_id = parsed_rec["negative_cases"]["mutated_account_id"]
                .as_str()
                .ok_or("mut_acct")?
                .to_owned();
        }
        assert!(unseal_account_recovery_prf(&mut_acct, &prf_out).is_err());
        assert!(unseal_account_recovery_passphrase(&mut_acct, normalized_nfc).is_err());

        let mut mut_key_id = keys.clone();
        if let Some(rec) = mut_key_id.recovery.as_mut() {
            rec.key_id = parsed_rec["negative_cases"]["mutated_key_id"]
                .as_str()
                .ok_or("mut_key_id")?
                .to_owned();
        }
        assert!(unseal_account_recovery_prf(&mut_key_id, &prf_out).is_err());

        let mut mut_pub = keys.clone();
        mut_pub.x25519_pub_b64 = parsed_rec["negative_cases"]["mutated_x25519_pub_b64"]
            .as_str()
            .ok_or("mut_pub")?
            .to_owned();
        assert!(unseal_account_recovery_prf(&mut_pub, &prf_out).is_err());

        let mut mut_rec_nonce = keys.clone();
        if let Some(rec) = mut_rec_nonce.recovery.as_mut() {
            rec.nonce_b64 = parsed_rec["negative_cases"]["mutated_recovery_nonce_b64"]
                .as_str()
                .ok_or("mut_rec_nonce")?
                .to_owned();
        }
        assert!(unseal_account_recovery_prf(&mut_rec_nonce, &prf_out).is_err());

        let mut mut_slot_nonce = keys.clone();
        if let Some(rec) = mut_slot_nonce.recovery.as_mut()
            && let Some(RecoverySlot::Passphrase { nonce_b64, .. }) = rec.slots.get_mut(1)
        {
            *nonce_b64 = parsed_rec["negative_cases"]["mutated_slot_nonce_b64"]
                .as_str()
                .ok_or("mut_slot_nonce")?
                .to_owned();
        }
        assert!(unseal_account_recovery_passphrase(&mut_slot_nonce, normalized_nfc).is_err());

        // 3. Full cryptographic verification of `snapshot-v1.json` (fragment & fragment_and_pin).
        let parsed_snap: serde_json::Value =
            serde_json::from_slice(sparksmith_hub_contract::vectors::SNAPSHOT_V1)?;
        for (case_name, has_pin) in [("fragment_case", false), ("fragment_and_pin_case", true)] {
            let case = &parsed_snap[case_name];
            let info: SnapshotInfoReply = serde_json::from_value(case["expected"]["info"].clone())?;
            let envelope: SnapshotManifestEnvelope =
                serde_json::from_value(case["expected"]["manifest_envelope"].clone())?;
            let link = SnapshotLinkSecret::from_b64url(
                case["inputs"]["link_secret_b64url"]
                    .as_str()
                    .ok_or("link_secret_b64url")?,
            )?;
            let export_key: Option<[u8; SNAPSHOT_EXPORT_KEY_BYTES]> = if has_pin {
                let raw = B64.decode(
                    case["inputs"]["opaque_export_key_b64"]
                        .as_str()
                        .ok_or("opaque_export_key_b64")?,
                )?;
                Some(raw.try_into().map_err(|_| "64B export key")?)
            } else {
                None
            };
            let mut enc_assets = BTreeMap::new();
            let enc_obj = case["expected"]["encrypted_assets_b64"]
                .as_object()
                .ok_or("encrypted_assets_b64")?;
            for (k, v) in enc_obj {
                let kind = E2eeBlobAsset::parse(k).ok_or("asset kind")?;
                let bytes = B64.decode(v.as_str().ok_or("ct b64")?)?;
                enc_assets.insert(kind, bytes);
            }
            let decrypted =
                unseal_snapshot_share(&info, &envelope, &link, export_key.as_ref(), &enc_assets)?;
            let expected_manifest: SnapshotManifest =
                serde_json::from_value(case["expected"]["manifest"].clone())?;
            assert_eq!(decrypted.manifest, expected_manifest);

            for asset_in in case["inputs"]["assets"].as_array().ok_or("assets")? {
                let kind = E2eeBlobAsset::parse(asset_in["asset"].as_str().ok_or("asset")?)
                    .ok_or("kind")?;
                let expected_pt = B64.decode(asset_in["plaintext_b64"].as_str().ok_or("pt")?)?;
                assert_eq!(
                    decrypted.assets.get(&kind).map(Vec::as_slice),
                    Some(expected_pt.as_slice())
                );
            }

            // Negative: wrong link secret fails.
            let wrong_link = SnapshotLinkSecret::from_b64url(
                parsed_snap["negative_cases"]["wrong_link_secret_b64url"]
                    .as_str()
                    .ok_or("wrong_link")?,
            )?;
            assert!(
                unseal_snapshot_share(
                    &info,
                    &envelope,
                    &wrong_link,
                    export_key.as_ref(),
                    &enc_assets
                )
                .is_err()
            );

            // Negative: substituted expires_at fails AAD `S`.
            let mut bad_exp = info.clone();
            bad_exp.expires_at += 1;
            assert!(
                unseal_snapshot_share(&bad_exp, &envelope, &link, export_key.as_ref(), &enc_assets)
                    .is_err()
            );

            // Negative: asset slot swap fails SHA-256 & asset AAD.
            let mut swapped = enc_assets.clone();
            if let (Some(top), Some(bom)) = (
                enc_assets.get(&E2eeBlobAsset::Top).cloned(),
                enc_assets.get(&E2eeBlobAsset::Bom).cloned(),
            ) {
                swapped.insert(E2eeBlobAsset::Top, bom);
                swapped.insert(E2eeBlobAsset::Bom, top);
                assert!(
                    unseal_snapshot_share(&info, &envelope, &link, export_key.as_ref(), &swapped)
                        .is_err()
                );
            }

            // Negative: 1-bit ciphertext tamper fails SHA-256 pre-check.
            let mut tampered = enc_assets.clone();
            if let Some(top) = tampered.get_mut(&E2eeBlobAsset::Top) {
                top[0] ^= 0x01;
                assert!(
                    unseal_snapshot_share(&info, &envelope, &link, export_key.as_ref(), &tampered)
                        .is_err()
                );
            }

            // Negative for fragment_and_pin: wrong export key or downgrade to fragment fails.
            if has_pin {
                let wrong_export: [u8; SNAPSHOT_EXPORT_KEY_BYTES] = B64
                    .decode(
                        parsed_snap["negative_cases"]["wrong_opaque_export_key_b64"]
                            .as_str()
                            .ok_or("wrong_export")?,
                    )?
                    .try_into()
                    .map_err(|_| "64B wrong export")?;
                assert!(
                    unseal_snapshot_share(
                        &info,
                        &envelope,
                        &link,
                        Some(&wrong_export),
                        &enc_assets
                    )
                    .is_err()
                );
                let mut downgraded = info.clone();
                downgraded.unlock = SnapshotUnlockMode::Fragment;
                downgraded.pin_profile = None;
                assert!(
                    unseal_snapshot_share(&downgraded, &envelope, &link, None, &enc_assets)
                        .is_err()
                );
            }
        }
        Ok(())
    }

    #[test]
    fn legacy_single_keypair_entry_loads_cleanly_through_keyring_apis()
    -> Result<(), Box<dyn std::error::Error>> {
        let store = Memory::default();
        let url = "https://hub.sparksmith.io/";
        let legacy_kp = AccountKeypair::generate()?;

        // Simulate a legacy v0.3.x keychain entry: raw base64 secret under
        // `E2EE_KEYCHAIN_SERVICE` with no archive service entry at all.
        store.set(
            E2EE_KEYCHAIN_SERVICE,
            "https://hub.sparksmith.io",
            &B64.encode(legacy_kp.secret_bytes()),
        )?;

        let active = load_active_keypair_from(&store, url)?.ok_or("expected legacy active key")?;
        assert_eq!(active.public_key_bytes(), legacy_kp.public_key_bytes());
        assert_eq!(active.fingerprint(), legacy_kp.fingerprint());

        let archived = load_archived_keypairs_from(&store, url)?;
        assert!(archived.is_empty());

        let all = load_all_decryption_keypairs_from(&store, url)?;
        assert_eq!(all.len(), 1);
        assert_eq!(all[0].public_key_bytes(), legacy_kp.public_key_bytes());

        let keyring = load_keyring_from(&store, url)?;
        assert_eq!(keyring.len(), 1);
        assert!(!keyring.is_empty());
        assert!(keyring.archived().is_empty());
        assert_eq!(
            keyring
                .find_by_fingerprint(&legacy_kp.fingerprint().to_ascii_lowercase())
                .map(AccountKeypair::public_key_bytes),
            Some(legacy_kp.public_key_bytes())
        );
        assert_eq!(
            keyring
                .find_by_public_key_b64(&legacy_kp.public_key_b64())
                .map(AccountKeypair::public_key_bytes),
            Some(legacy_kp.public_key_bytes())
        );

        let dek = ProjectDek::generate()?;
        let deks = wrap_dek_for_recipients(
            &dek,
            "maker/legacy-board",
            1,
            &[DekRecipient {
                kind: RecipientKind::Account,
                id: "acct-maker".into(),
                x25519_pub_b64: legacy_kp.public_key_b64(),
            }],
        )?;
        let (env, ct) = encrypt_revision_asset(
            &dek,
            "maker",
            "legacy-board",
            "main",
            E2eeBlobAsset::File,
            1,
            b"legacy-v037-project-bytes",
        )?;
        let (pt, matched_fp) = decrypt_revision_asset_with_keyring(
            &keyring,
            &deks,
            "maker",
            "legacy-board",
            "main",
            E2eeBlobAsset::File,
            &env,
            &ct,
            None,
        )?;
        assert_eq!(pt, b"legacy-v037-project-bytes");
        assert_eq!(matched_fp, legacy_kp.fingerprint());
        Ok(())
    }

    #[test]
    fn rotation_archives_previous_keypairs_and_decrypts_old_projects_after_multiple_rotations()
    -> Result<(), Box<dyn std::error::Error>> {
        let store = Memory::default();
        let url = "https://hub.sparksmith.io";

        // Initial active keypair (kp1).
        let kp1 = AccountKeypair::generate()?;
        store_keypair_in(&store, url, &kp1)?;

        // Project A: Viewer-only project wrapped ONLY to kp1 (never re-wrapped on rotation).
        let dek_a = ProjectDek::generate()?;
        let deks_a = wrap_dek_for_recipients(
            &dek_a,
            "org/viewer-only-a",
            1,
            &[DekRecipient {
                kind: RecipientKind::Account,
                id: "acct-viewer".into(),
                x25519_pub_b64: kp1.public_key_b64(),
            }],
        )?;
        let (env_a, ct_a) = encrypt_revision_asset(
            &dek_a,
            "org",
            "viewer-only-a",
            "main",
            E2eeBlobAsset::File,
            1,
            b"viewer-only-project-a",
        )?;

        // Rotation #1: kp1 -> kp2 (stage first, confirm active is still kp1 before activation).
        let staged2 = generate_staged_keypair()?;
        assert_eq!(
            load_active_keypair_from(&store, url)?
                .ok_or("active before rot1")?
                .public_key_bytes(),
            kp1.public_key_bytes()
        );
        let rot1 = rotate_local_keypair_preserving_archive_in(&store, url, &staged2)?;
        assert_eq!(rot1.active_fingerprint, staged2.fingerprint());
        assert_eq!(rot1.archived_previous_fingerprint, Some(kp1.fingerprint()));
        assert_eq!(rot1.archived_count, 1);

        // Project B: wrapped ONLY to kp2 (plus a generic review-note blob).
        let dek_b = ProjectDek::generate()?;
        let deks_b = wrap_dek_for_recipients(
            &dek_b,
            "org/project-b",
            2,
            &[DekRecipient {
                kind: RecipientKind::Account,
                id: "acct-viewer".into(),
                x25519_pub_b64: staged2.public_key_b64(),
            }],
        )?;
        let (env_b, ct_b) = encrypt_blob(
            &dek_b,
            "org/project-b",
            "note-42",
            E2eeBlobKind::ReviewNote,
            2,
            b"review-note-from-kp2-era",
        )?;

        // Rotation #2: kp2 -> kp3.
        let staged3 = generate_staged_keypair()?;
        let rot2 = rotate_local_keypair_preserving_archive_in(&store, url, &staged3)?;
        assert_eq!(rot2.active_fingerprint, staged3.fingerprint());
        assert_eq!(
            rot2.archived_previous_fingerprint,
            Some(staged2.fingerprint())
        );
        assert_eq!(rot2.archived_count, 2);

        // Project C: wrapped to the new active keypair kp3.
        let dek_c = ProjectDek::generate()?;
        let deks_c = wrap_dek_for_recipients(
            &dek_c,
            "org/project-c",
            1,
            &[DekRecipient {
                kind: RecipientKind::Account,
                id: "acct-viewer".into(),
                x25519_pub_b64: staged3.public_key_b64(),
            }],
        )?;
        let (env_c, ct_c) = encrypt_revision_asset(
            &dek_c,
            "org",
            "project-c",
            "main",
            E2eeBlobAsset::File,
            1,
            b"active-project-c",
        )?;

        // Verify decryption keypair ordering: active (kp3), then most-recent archived (kp2, kp1).
        let all = load_all_decryption_keypairs_from(&store, url)?;
        assert_eq!(all.len(), 3);
        assert_eq!(
            all[0].public_key_bytes(),
            staged3.keypair().public_key_bytes()
        );
        assert_eq!(
            all[1].public_key_bytes(),
            staged2.keypair().public_key_bytes()
        );
        assert_eq!(all[2].public_key_bytes(), kp1.public_key_bytes());

        // Legacy active-only loader still reads kp3 transparently.
        let legacy_active = load_keypair_from(&store, url)?.ok_or("legacy active")?;
        assert_eq!(
            legacy_active.public_key_bytes(),
            staged3.keypair().public_key_bytes()
        );

        let keyring = load_keyring_from(&store, url)?;
        assert_eq!(
            keyring.archived_fingerprints(),
            vec![staged2.fingerprint(), kp1.fingerprint()]
        );

        // All three projects decrypt seamlessly via the keyring!
        let (pt_c, fp_c) = decrypt_revision_asset_with_keyring(
            &keyring,
            &deks_c,
            "org",
            "project-c",
            "main",
            E2eeBlobAsset::File,
            &env_c,
            &ct_c,
            None,
        )?;
        assert_eq!(pt_c, b"active-project-c");
        assert_eq!(fp_c, staged3.fingerprint());

        let (pt_b, fp_b) = decrypt_blob_with_keyring(
            &keyring,
            &deks_b,
            "org/project-b",
            "note-42",
            &env_b,
            &ct_b,
            None,
        )?;
        assert_eq!(pt_b, b"review-note-from-kp2-era");
        assert_eq!(fp_b, staged2.fingerprint());

        let (pt_a, fp_a) = decrypt_revision_asset_with_keyring(
            &keyring,
            &deks_a,
            "org",
            "viewer-only-a",
            "main",
            E2eeBlobAsset::File,
            &env_a,
            &ct_a,
            None,
        )?;
        assert_eq!(pt_a, b"viewer-only-project-a");
        assert_eq!(fp_a, kp1.fingerprint());

        // Hinting kp1's fingerprint tries kp1 first without touching kp3/kp2.
        let mut tried = Vec::new();
        let (unwrapped_a, hinted_fp) =
            decrypt_with_keyring(&keyring, Some(&kp1.fingerprint()), |kp| {
                tried.push(kp.fingerprint());
                unwrap_project_dek(kp, &deks_a, "org/viewer-only-a", 1)
            })?;
        assert_eq!(unwrapped_a.as_bytes(), dek_a.as_bytes());
        assert_eq!(hinted_fp, kp1.fingerprint());
        assert_eq!(tried, vec![kp1.fingerprint()]);

        // Clearing keyring removes both active and archived entries.
        assert!(clear_keyring_from(&store, url)?);
        assert!(load_keyring_from(&store, url)?.is_empty());
        Ok(())
    }

    #[test]
    fn rewrap_project_deks_across_multiple_epochs_decrypts_with_new_keypair_alone()
    -> Result<(), Box<dyn std::error::Error>> {
        let old_kp = AccountKeypair::generate()?;
        let collab_kp = AccountKeypair::generate()?;
        let escrow_kp = AccountKeypair::generate()?;
        let staged = generate_staged_keypair()?;

        let wire = staged.to_wire_public_keys(None, Some(1_770_000_123));
        wire.check()?;
        assert_eq!(wire.x25519_pub_b64, staged.public_key_b64());
        assert_eq!(wire.expected_updated_at, Some(1_770_000_123));

        let project_id = "acme/flight-ctrl";
        let dek1 = ProjectDek::generate()?;
        let dek2 = ProjectDek::generate()?;
        let dek3 = ProjectDek::generate()?;

        let epoch1 = wrap_dek_for_recipients(
            &dek1,
            project_id,
            1,
            &[
                DekRecipient {
                    kind: RecipientKind::Account,
                    id: "acct-owner".into(),
                    x25519_pub_b64: old_kp.public_key_b64(),
                },
                DekRecipient {
                    kind: RecipientKind::Account,
                    id: "acct-collab".into(),
                    x25519_pub_b64: collab_kp.public_key_b64(),
                },
                DekRecipient {
                    kind: RecipientKind::OrgEscrow,
                    id: "org-acme".into(),
                    x25519_pub_b64: escrow_kp.public_key_b64(),
                },
            ],
        )?;
        let epoch2 = wrap_dek_for_recipients(
            &dek2,
            project_id,
            2,
            &[
                DekRecipient {
                    kind: RecipientKind::Account,
                    id: "acct-owner".into(),
                    x25519_pub_b64: old_kp.public_key_b64(),
                },
                DekRecipient {
                    kind: RecipientKind::Account,
                    id: "acct-collab".into(),
                    x25519_pub_b64: collab_kp.public_key_b64(),
                },
                DekRecipient {
                    kind: RecipientKind::OrgEscrow,
                    id: "org-acme".into(),
                    x25519_pub_b64: escrow_kp.public_key_b64(),
                },
            ],
        )?;
        // Epoch 3 wrapped only to collaborator (not accessible to owner's keyring).
        let epoch3 = wrap_dek_for_recipients(
            &dek3,
            project_id,
            3,
            &[DekRecipient {
                kind: RecipientKind::Account,
                id: "acct-collab".into(),
                x25519_pub_b64: collab_kp.public_key_b64(),
            }],
        )?;

        let mut existing = WrappedDekList::default();
        existing.deks.extend(epoch1.deks);
        existing.deks.extend(epoch2.deks);
        existing.deks.extend(epoch3.deks);

        // Encrypt revisions under epoch 1 and epoch 2.
        let (env1, ct1) = encrypt_revision_asset(
            &dek1,
            "acme",
            "flight-ctrl",
            "main",
            E2eeBlobAsset::File,
            1,
            b"rev-epoch-1-bytes",
        )?;
        let (env2, ct2) = encrypt_revision_asset(
            &dek2,
            "acme",
            "flight-ctrl",
            "main",
            E2eeBlobAsset::File,
            2,
            b"rev-epoch-2-bytes",
        )?;

        let old_keyring = AccountKeyring::new(Some(old_kp.clone()), Vec::new());
        let result = rewrap_project_deks_for_new_key(
            &old_keyring,
            &existing,
            project_id,
            &staged.public_key_b64(),
            Some(2),
        )?;

        assert_eq!(result.epochs_rewrapped, vec![1, 2]);
        assert_eq!(result.epochs_unaccessible, vec![3]);
        assert_eq!(result.rewrapped.expected_epoch, Some(2));
        assert_eq!(result.rewrapped.deks.len(), 2);
        assert!(result.rewrapped.deks.iter().all(|d| {
            d.recipient_kind == RecipientKind::Account && d.recipient_id == "acct-owner"
        }));

        // New keypair ALONE (without archive) unwraps both epochs and decrypts both revisions.
        let new_only_keyring = AccountKeyring::new(Some(staged.keypair().clone()), Vec::new());
        let (pt1, fp1) = decrypt_revision_asset_with_keyring(
            &new_only_keyring,
            &result.rewrapped,
            "acme",
            "flight-ctrl",
            "main",
            E2eeBlobAsset::File,
            &env1,
            &ct1,
            None,
        )?;
        let (pt2, fp2) = decrypt_revision_asset_with_keyring(
            &new_only_keyring,
            &result.rewrapped,
            "acme",
            "flight-ctrl",
            "main",
            E2eeBlobAsset::File,
            &env2,
            &ct2,
            None,
        )?;
        assert_eq!(pt1, b"rev-epoch-1-bytes");
        assert_eq!(fp1, staged.fingerprint());
        assert_eq!(pt2, b"rev-epoch-2-bytes");
        assert_eq!(fp2, staged.fingerprint());

        // Old keypair can no longer unwrap the newly re-wrapped DEKs.
        assert!(unwrap_project_dek(&old_kp, &result.rewrapped, project_id, 1).is_err());
        assert!(unwrap_project_dek(&old_kp, &result.rewrapped, project_id, 2).is_err());
        Ok(())
    }

    #[test]
    fn failed_mid_rotation_never_mutates_or_destroys_active_keypair()
    -> Result<(), Box<dyn std::error::Error>> {
        use std::sync::atomic::{AtomicBool, Ordering};

        struct FaultyStore {
            inner: Memory,
            fail_archive_set: AtomicBool,
            fail_active_set: AtomicBool,
        }

        impl Store for FaultyStore {
            fn get(&self, service: &str, account: &str) -> crate::Result<Option<String>> {
                self.inner.get(service, account)
            }
            fn set(&self, service: &str, account: &str, text: &str) -> crate::Result<()> {
                if service == E2EE_KEYCHAIN_ARCHIVE_SERVICE
                    && self.fail_archive_set.load(Ordering::SeqCst)
                {
                    return Err(crate::Error::Config(
                        "simulated archive keychain write failure".into(),
                    ));
                }
                if service == E2EE_KEYCHAIN_SERVICE && self.fail_active_set.load(Ordering::SeqCst) {
                    return Err(crate::Error::Config(
                        "simulated active keychain write failure".into(),
                    ));
                }
                self.inner.set(service, account, text)
            }
            fn delete(&self, service: &str, account: &str) -> crate::Result<bool> {
                self.inner.delete(service, account)
            }
        }

        let store = FaultyStore {
            inner: Memory::default(),
            fail_archive_set: AtomicBool::new(false),
            fail_active_set: AtomicBool::new(false),
        };
        let url = "https://hub.sparksmith.io";
        let kp1 = AccountKeypair::generate()?;
        store_keypair_in(&store, url, &kp1)?;

        // Phase 1 failure: staged key generated, Hub rejects PUT -> activation never called.
        let staged = generate_staged_keypair()?;
        let active_after_stage = load_active_keypair_from(&store, url)?.ok_or("active")?;
        assert_eq!(
            active_after_stage.public_key_bytes(),
            kp1.public_key_bytes()
        );
        assert!(load_archived_keypairs_from(&store, url)?.is_empty());

        // Phase 2 failure A: archive write fails -> active keypair MUST remain kp1 untouched.
        store.fail_archive_set.store(true, Ordering::SeqCst);
        assert!(rotate_local_keypair_preserving_archive_in(&store, url, &staged).is_err());
        let active_after_arch_err = load_active_keypair_from(&store, url)?.ok_or("active")?;
        assert_eq!(
            active_after_arch_err.public_key_bytes(),
            kp1.public_key_bytes()
        );
        assert!(load_archived_keypairs_from(&store, url)?.is_empty());
        store.fail_archive_set.store(false, Ordering::SeqCst);

        // Phase 2 failure B: archive write succeeds, active write fails -> active keypair MUST
        // STILL be kp1, and loading all decryption keypairs deduplicates kp1 cleanly.
        store.fail_active_set.store(true, Ordering::SeqCst);
        assert!(rotate_local_keypair_preserving_archive_in(&store, url, &staged).is_err());
        let active_after_act_err = load_active_keypair_from(&store, url)?.ok_or("active")?;
        assert_eq!(
            active_after_act_err.public_key_bytes(),
            kp1.public_key_bytes()
        );
        let deduped = load_all_decryption_keypairs_from(&store, url)?;
        assert_eq!(deduped.len(), 1);
        assert_eq!(deduped[0].public_key_bytes(), kp1.public_key_bytes());
        store.fail_active_set.store(false, Ordering::SeqCst);

        // Retry after transient failure succeeds cleanly: staged becomes active, kp1 archived once.
        let ok = rotate_local_keypair_preserving_archive_in(&store, url, &staged)?;
        assert_eq!(ok.active_fingerprint, staged.fingerprint());
        assert_eq!(ok.archived_previous_fingerprint, Some(kp1.fingerprint()));
        assert_eq!(ok.archived_count, 1);

        // Re-activating the already-active keypair is an idempotent no-op.
        let noop = activate_and_archive_previous_in(&store, url, staged.keypair())?;
        assert_eq!(noop.active_fingerprint, staged.fingerprint());
        assert_eq!(noop.archived_previous_fingerprint, None);
        assert_eq!(noop.archived_count, 1);

        // Re-activating previously archived kp1 while active write fails keeps BOTH keys intact.
        store.fail_active_set.store(true, Ordering::SeqCst);
        assert!(activate_and_archive_previous_in(&store, url, &kp1).is_err());
        let keyring_mid = load_keyring_from(&store, url)?;
        assert_eq!(
            keyring_mid.active().map(AccountKeypair::public_key_bytes),
            Some(staged.keypair().public_key_bytes())
        );
        assert!(
            keyring_mid
                .find_by_fingerprint(&kp1.fingerprint())
                .is_some()
        );
        store.fail_active_set.store(false, Ordering::SeqCst);

        // Completing re-activation promotes kp1 and keeps staged archived.
        let swapped = activate_and_archive_previous_in(&store, url, &kp1)?;
        assert_eq!(swapped.active_fingerprint, kp1.fingerprint());
        assert_eq!(
            swapped.archived_previous_fingerprint,
            Some(staged.fingerprint())
        );
        assert_eq!(swapped.archived_count, 1);
        Ok(())
    }

    #[test]
    fn export_recovery_key_for_active_round_trip_and_verification()
    -> Result<(), Box<dyn std::error::Error>> {
        let store = Memory::default();
        let url = "https://hub.sparksmith.io";

        // Empty keychain returns None.
        assert!(export_recovery_key_for_active_from(&store, url)?.is_none());

        let kp1 = AccountKeypair::generate()?;
        let other_kp = AccountKeypair::generate()?;
        store_keypair_in(&store, url, &kp1)?;

        let exported =
            export_recovery_key_for_active_from(&store, url)?.ok_or("expected exported key")?;
        assert_eq!(exported.fingerprint, kp1.fingerprint());
        assert_eq!(exported.public_key_b64, kp1.public_key_b64());

        let phrase = exported.phrase();
        let hex_key = exported.hex_key();
        assert_eq!(exported.words().len(), 24);
        assert!(hex_key.starts_with("SSK1-"));

        // Debug output must never leak recovery phrase or hex key.
        let dbg = format!("{exported:?}");
        assert!(!dbg.contains(&phrase));
        assert!(!dbg.contains(&hex_key));
        assert!(dbg.contains(&kp1.fingerprint()));

        // Verification succeeds for matching phrase/hex and fails for another keypair's phrase.
        exported.verify(&phrase)?;
        exported.verify(&hex_key)?;
        assert!(
            exported
                .verify(&other_kp.export_recovery_key().to_phrase())
                .is_err()
        );

        // Round-trip restore reproduces exact keypair.
        let from_phrase = AccountKeypair::from_recovery_key(&phrase)?;
        let from_hex = AccountKeypair::from_recovery_key(&hex_key)?;
        assert_eq!(from_phrase.secret_bytes(), kp1.secret_bytes());
        assert_eq!(from_hex.secret_bytes(), kp1.secret_bytes());

        // After rotation, export reflects the newly active keypair (not the archived one).
        let staged2 = generate_staged_keypair()?;
        rotate_local_keypair_preserving_archive_in(&store, url, &staged2)?;
        let exported2 =
            export_recovery_key_for_active_from(&store, url)?.ok_or("expected exported key 2")?;
        assert_eq!(exported2.fingerprint, staged2.fingerprint());
        assert!(exported2.verify(&phrase).is_err());
        exported2.verify(&staged2.recovery_key().to_phrase())?;
        Ok(())
    }

    #[test]
    fn archive_capacity_limit_refuses_silently_dropping_keys()
    -> Result<(), Box<dyn std::error::Error>> {
        let store = Memory::default();
        let url = "https://hub.sparksmith.io";

        let initial = AccountKeypair::generate()?;
        store_keypair_in(&store, url, &initial)?;

        let mut last_active = initial;
        for _ in 0..MAX_ARCHIVED_KEYPAIRS {
            let next = generate_staged_keypair()?;
            let res = rotate_local_keypair_preserving_archive_in(&store, url, &next)?;
            assert_eq!(res.active_fingerprint, next.fingerprint());
            last_active = next.keypair().clone();
        }
        assert_eq!(
            load_archived_keypairs_from(&store, url)?.len(),
            MAX_ARCHIVED_KEYPAIRS
        );

        // One more rotation must be refused rather than silently dropping the oldest key.
        let overflow = generate_staged_keypair()?;
        assert!(rotate_local_keypair_preserving_archive_in(&store, url, &overflow).is_err());
        assert_eq!(
            load_active_keypair_from(&store, url)?
                .ok_or("active after overflow refusal")?
                .public_key_bytes(),
            last_active.public_key_bytes()
        );
        assert_eq!(
            load_archived_keypairs_from(&store, url)?.len(),
            MAX_ARCHIVED_KEYPAIRS
        );
        Ok(())
    }
}
