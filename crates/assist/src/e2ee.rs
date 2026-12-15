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
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as B64;
use hkdf::Hkdf;
use sha2::{Digest, Sha256};
use sparksmith_hub_contract::e2ee::{
    AccountE2eeKeys, E2EE_ENVELOPE_VERSION, E2EE_REVISION_SCOPE as CONTRACT_REVISION_SCOPE,
    E2eeBlobAsset, E2eeBlobKind, E2eeCipher, E2eeEnvelope, E2eeRevisionEnvelopes,
    ProjectE2eePolicy, RecipientKind, WrappedDek, WrappedDekList, aad, revision_aad,
    revision_aad_for_asset,
};
use sparksmith_hub_contract::project::{MilestoneList, MilestoneTag, ProjectRef};
use sparksmith_hub_contract::route::Route;
use x25519_dalek::{PublicKey, StaticSecret};
use zeroize::{Zeroize, ZeroizeOnDrop};

pub use sparksmith_hub_contract::e2ee::{
    AccountE2eeKeys as HubAccountE2eeKeys, E2EE_ENVELOPE_HEADER as HUB_E2EE_ENVELOPE_HEADER,
    E2eeBlobAsset as HubE2eeBlobAsset, E2eeBlobKind as HubE2eeBlobKind,
    E2eeCipher as HubE2eeCipher, E2eeEnvelope as HubE2eeEnvelope,
    E2eeProjectInit as HubE2eeProjectInit, E2eeRevisionEnvelopes as HubE2eeRevisionEnvelopes,
    ProjectE2eePolicy as HubProjectE2eePolicy, RecipientKind as HubRecipientKind,
    WrappedDek as HubWrappedDek, WrappedDekList as HubWrappedDekList,
    revision_aad as hub_revision_aad, revision_aad_for_asset as hub_revision_aad_for_asset,
};
pub use sparksmith_hub_contract::project::{MilestoneStage, MilestoneTag as HubMilestoneTag};

/// Keychain service name for per-registry X25519 E2EE account private keys.
/// Secrets are stored only in the OS keychain, never in settings JSON.
pub const E2EE_KEYCHAIN_SERVICE: &str = "sparksmith-e2ee";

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
        AccountE2eeKeys {
            x25519_pub_b64: self.public_key_b64(),
            recovery_blob_b64,
            updated_at: 0,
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
/// using a fresh random 96-bit nonce and the canonical contract 1.14 AAD from
/// [`sparksmith_hub_contract::e2ee::revision_aad`].
pub fn encrypt_revision_asset(
    dek: &ProjectDek,
    publisher: &str,
    project: &str,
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
        asset,
        key_epoch,
        &nonce_bytes,
        plaintext,
    )
}

fn encrypt_revision_asset_with_nonce(
    dek: &ProjectDek,
    publisher: &str,
    project: &str,
    asset: E2eeBlobAsset,
    key_epoch: u32,
    nonce_bytes: &[u8; NONCE_LEN],
    plaintext: &[u8],
) -> Result<(E2eeEnvelope, Vec<u8>), E2eeError> {
    let kind = asset.blob_kind();
    let cipher = Aes256Gcm::new_from_slice(dek.as_bytes())
        .map_err(|_| E2eeError::InvalidKey("invalid AES-256 key length".into()))?;
    let aad_str = revision_aad_for_asset(publisher, project, asset, key_epoch);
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
/// verifying the canonical contract 1.14 AAD from
/// [`sparksmith_hub_contract::e2ee::revision_aad`].
pub fn decrypt_revision_asset(
    dek: &ProjectDek,
    publisher: &str,
    project: &str,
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
    let aad_str = revision_aad(publisher, project, envelope.blob_kind, envelope.key_epoch);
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
/// authenticating every asset with canonical contract 1.14
/// [`sparksmith_hub_contract::e2ee::revision_aad`] and independent 96-bit nonces.
#[allow(clippy::too_many_arguments)]
pub fn encrypt_revision_bundle(
    dek: &ProjectDek,
    project: &ProjectRef,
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
        E2eeBlobAsset::File,
        key_epoch,
        project_bytes,
    )?;
    let (top_envelope, top_png_ciphertext) =
        encrypt_revision_asset(dek, publisher, proj, E2eeBlobAsset::Top, key_epoch, top_png)?;
    let (bottom_envelope, bottom_png_ciphertext) = encrypt_revision_asset(
        dek,
        publisher,
        proj,
        E2eeBlobAsset::Bottom,
        key_epoch,
        bottom_png,
    )?;
    let (model_envelope, model_glb_ciphertext) = encrypt_revision_asset(
        dek,
        publisher,
        proj,
        E2eeBlobAsset::Model,
        key_epoch,
        model_glb,
    )?;
    let (bom_envelope, bom_ciphertext) = encrypt_revision_asset(
        dek,
        publisher,
        proj,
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

// --- OS Keychain persistence (NEVER writes private keys to settings JSON) ---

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
    let Some(b64) = raw else {
        return Ok(None);
    };
    let mut decoded = B64.decode(b64.trim()).map_err(|_| {
        E2eeError::InvalidKey("stored keychain E2EE key is not valid base64".into())
    })?;
    let bytes: [u8; KEY_LEN] = decoded.as_slice().try_into().map_err(|_| {
        decoded.zeroize();
        E2eeError::InvalidKey(format!("stored keychain E2EE key must be {KEY_LEN} bytes"))
    })?;
    decoded.zeroize();
    Ok(Some(AccountKeypair::from_secret_bytes(bytes)))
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

/// Delete the account's X25519 E2EE keypair from the OS keychain for `registry_url`.
pub fn keychain_delete_keypair(registry_url: &str) -> Result<bool, E2eeError> {
    delete_keypair_from(&Keychain, registry_url)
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
    use std::net::TcpListener;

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
                    let mut buf = [0u8; 4096];
                    let n = stream.read(&mut buf).unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]);
                    assert!(
                        req.starts_with(expected_prefix),
                        "expected {expected_prefix}, got {req}"
                    );
                    let reply = format!(
                        "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = stream.write_all(reply.as_bytes());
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
            E2eeBlobAsset::File,
            1,
            &[0x00; NONCE_LEN],
            b"sparksmith-file-bytes",
        )?;
        let (top_env, top_ct) = encrypt_revision_asset_with_nonce(
            &dek,
            "maker",
            "blinky",
            E2eeBlobAsset::Top,
            1,
            &[0x01; NONCE_LEN],
            b"top-png-bytes",
        )?;
        let (bot_env, bot_ct) = encrypt_revision_asset_with_nonce(
            &dek,
            "maker",
            "blinky",
            E2eeBlobAsset::Bottom,
            1,
            &[0x02; NONCE_LEN],
            b"bottom-png-bytes",
        )?;
        let (model_env, model_ct) = encrypt_revision_asset_with_nonce(
            &dek,
            "maker",
            "blinky",
            E2eeBlobAsset::Model,
            1,
            &[0x03; NONCE_LEN],
            b"glb-model-bytes",
        )?;
        let (bom_env, bom_ct) = encrypt_revision_asset_with_nonce(
            &dek,
            "maker",
            "blinky",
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
            revision_aad("maker", "blinky", E2eeBlobKind::Project, 1),
            "sparksmith-e2ee-v1|maker/blinky|revision|project|1"
        );
        assert_eq!(
            revision_aad("maker", "blinky", E2eeBlobKind::PreviewPng, 1),
            "sparksmith-e2ee-v1|maker/blinky|revision|preview_png|1"
        );
        assert_eq!(
            revision_aad("maker", "blinky", E2eeBlobKind::PreviewGlb, 1),
            "sparksmith-e2ee-v1|maker/blinky|revision|preview_glb|1"
        );
        assert_eq!(
            revision_aad("maker", "blinky", E2eeBlobKind::Bom, 1),
            "sparksmith-e2ee-v1|maker/blinky|revision|bom|1"
        );

        // Decrypt every asset independently using its own envelope.
        assert_eq!(
            decrypt_revision_asset(
                &dek,
                "maker",
                "blinky",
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
                E2eeBlobAsset::Bom,
                built.for_asset(E2eeBlobAsset::Bom).ok_or("bom")?,
                &bom_ct,
            )?,
            br#"{"format":1,"lines":[]}"#
        );

        // Cross-slot substitution (using project envelope to decrypt top PNG or BOM) MUST fail.
        assert!(
            decrypt_revision_asset(
                &dek,
                "maker",
                "blinky",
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
                E2eeBlobAsset::File,
                &built.project,
                &bom_ct
            )
            .is_err()
        );

        // Full `encrypt_revision_bundle` generates 5 distinct random nonces and passes check().
        let pref = ProjectRef {
            publisher: PublisherSlug::parse("maker").ok_or("pub")?,
            project: EntryName::parse("blinky").ok_or("proj")?,
        };
        let bundle =
            encrypt_revision_bundle(&dek, &pref, 2, b"proj", b"glb", b"top", b"bot", b"{}")?;
        bundle.envelopes.check()?;
        assert_eq!(
            decrypt_revision_asset(
                &dek,
                "maker",
                "blinky",
                E2eeBlobAsset::Bom,
                bundle
                    .envelopes
                    .for_asset(E2eeBlobAsset::Bom)
                    .ok_or("bom")?,
                &bundle.bom_ciphertext,
            )?,
            b"{}"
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
}
