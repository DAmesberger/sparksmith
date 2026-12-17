//! Scoped, revocable encrypted snapshot shares (`snapshot-v1`) and optional
//! Share PIN PAKE wire types (`opaque-v1`, RFC 9807) (contract 1.16).
//!
//! Pure data, structural validation, and canonical AAD builders only: no
//! cryptographic execution, no I/O, and `wasm32`-clean.
//!
//! Trust boundary:
//! - A sharing client locally decrypts approved assets of one frozen board
//!   revision with the live project DEK and re-encrypts them under an
//!   independent random 32-byte snapshot key (`SK`). This flow NEVER exports
//!   or wraps the project DEK for a guest.
//! - The public share `id` (carried in `?snapshot=<id>`) and the immutable
//!   `snapshot` HKDF salt are independent random 32-byte unpadded Base64url
//!   identifiers (`id != snapshot`).
//! - Canonical context `S` is compact JSON `["snapshot-v1",id,snapshot,expires_at,unlock]`,
//!   manifest AAD is `S + "|manifest"`, and asset AAD is compact JSON
//!   `[S,publisher,project,board,revision,asset]` where `S` is a JSON string element.
use crate::e2ee::{E2eeBlobAsset, check_b64url_bounded, decode_exact_b64};
use crate::hash::{base64_decode, base64url_decode, base64url_encode};
use crate::ids::{BoardSlug, ContentHash};
use crate::limits::{
    MAX_LIST_ROWS, MAX_OPAQUE_MESSAGE_BYTES, MAX_SHARE_BYTES, MAX_SNAPSHOT_ASSETS,
    MAX_SNAPSHOT_LIFETIME_SECS,
};
use crate::publish::{EntryName, PublisherSlug};
use crate::{Error, Result};
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;
use std::fmt;

/// Scoped encrypted snapshot suite identifier (`"snapshot-v1"`, contract 1.16).
pub const SNAPSHOT_SUITE: &str = "snapshot-v1";
/// Optional Share PIN PAKE profile identifier (`"opaque-v1"`, RFC 9807
/// ristretto255-SHA512, contract 1.16).
pub const SNAPSHOT_PIN_PROFILE: &str = "opaque-v1";
/// Byte length of the random `id` and `snapshot` identifiers (32 bytes = 43 Base64url chars).
pub const SNAPSHOT_ID_BYTES: usize = 32;
/// Byte length of the random link secret `L` and snapshot AES-256-GCM key `SK` (32 bytes).
pub const SNAPSHOT_KEY_BYTES: usize = 32;
/// Byte length of the client-only RFC 9807 OPAQUE SHA-512 export key (64 bytes).
pub const SNAPSHOT_EXPORT_KEY_BYTES: usize = 64;
/// Byte length of an AES-256-GCM nonce (12 bytes).
pub const SNAPSHOT_NONCE_BYTES: usize = 12;
/// Byte length of an AES-256-GCM authentication tag (16 bytes).
pub const SNAPSHOT_TAG_BYTES: usize = 16;
/// Byte length of `unlock_envelope_b64` (32B wrapped snapshot key + 16B GCM tag = 48 bytes).
pub const SNAPSHOT_WRAPPED_KEY_BYTES: usize = 48;
/// Upload window from share creation to sealing (15 minutes = 900 seconds).
pub const SNAPSHOT_UPLOAD_DEADLINE_SECS: u64 = 15 * 60;
/// Maximum lifetime of a scoped PIN session cookie (5 minutes = 300 seconds).
pub const SNAPSHOT_PIN_SESSION_SECS: u64 = 5 * 60;

/// Validated 32-byte unpadded Base64url identifier used for a snapshot share's
/// public `id` (`?snapshot=<id>`) and its independent immutable `snapshot` HKDF
/// salt (contract 1.16).
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(try_from = "String", into = "String")]
#[cfg_attr(feature = "schema", schemars(with = "String"))]
pub struct SnapshotId(String);

impl SnapshotId {
    /// Parse a canonical 43-character unpadded Base64url string encoding exactly 32 bytes.
    pub fn parse(text: &str) -> Option<Self> {
        let raw = base64url_decode(text)?;
        (raw.len() == SNAPSHOT_ID_BYTES).then(|| Self(text.to_owned()))
    }

    /// Encode 32 raw bytes as a canonical unpadded Base64url [`SnapshotId`].
    pub fn from_bytes(bytes: &[u8; SNAPSHOT_ID_BYTES]) -> Self {
        Self(base64url_encode(bytes))
    }

    /// Decode back to the exact 32 raw bytes (used as HKDF salt for `snapshot`).
    pub fn decode_bytes(&self) -> Option<[u8; SNAPSHOT_ID_BYTES]> {
        let raw = base64url_decode(&self.0)?;
        raw.try_into().ok()
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for SnapshotId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl From<SnapshotId> for String {
    fn from(id: SnapshotId) -> String {
        id.0
    }
}

impl TryFrom<String> for SnapshotId {
    type Error = String;

    fn try_from(text: String) -> std::result::Result<Self, String> {
        Self::parse(&text).ok_or_else(|| {
            format!(
                "a snapshot identifier must be canonical unpadded Base64url encoding exactly {SNAPSHOT_ID_BYTES} bytes"
            )
        })
    }
}

/// Unlock mechanism required to unwrap a scoped encrypted snapshot share (contract 1.16).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SnapshotUnlockMode {
    /// Unlocked solely by the 32-byte link secret `L` in the URL `#fragment`.
    Fragment,
    /// Unlocked by `L` concatenated with the 64-byte client-only OPAQUE export
    /// key derived from an out-of-band 8-digit Share PIN (`opaque-v1`).
    FragmentAndPin,
}

impl SnapshotUnlockMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Fragment => "fragment",
            Self::FragmentAndPin => "fragment_and_pin",
        }
    }

    pub fn parse(word: &str) -> Option<Self> {
        match word {
            "fragment" => Some(Self::Fragment),
            "fragment_and_pin" => Some(Self::FragmentAndPin),
            _ => None,
        }
    }
}

impl fmt::Display for SnapshotUnlockMode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Lifecycle state of a scoped encrypted snapshot share (contract 1.16).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SnapshotShareState {
    /// Created and awaiting encrypted asset uploads (and optional PIN enrollment) before sealing.
    Uploading,
    /// Sealed, immutable, and active until `expires_at` or revocation.
    Active,
    /// Explicitly revoked by its owner.
    Revoked,
    /// Past its `expires_at` timestamp or abandoned past `upload_deadline`.
    Expired,
}

impl SnapshotShareState {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Uploading => "uploading",
            Self::Active => "active",
            Self::Revoked => "revoked",
            Self::Expired => "expired",
        }
    }

    pub fn parse(word: &str) -> Option<Self> {
        match word {
            "uploading" => Some(Self::Uploading),
            "active" => Some(Self::Active),
            "revoked" => Some(Self::Revoked),
            "expired" => Some(Self::Expired),
            _ => None,
        }
    }
}

impl fmt::Display for SnapshotShareState {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Canonical JSON context `S` for `snapshot-v1`:
/// compact JSON array `["snapshot-v1",id,snapshot,expires_at,unlock]`.
///
/// Guarantees `id != snapshot` and `expires_at > 0`. Because every component is
/// validated ASCII Base64url, integer seconds, or closed snake-case enum,
/// `serde_json::to_string` and JavaScript `JSON.stringify` produce byte-identical
/// UTF-8 output.
pub fn snapshot_context(
    id: &SnapshotId,
    snapshot: &SnapshotId,
    expires_at: u64,
    unlock: SnapshotUnlockMode,
) -> Result<String> {
    if id == snapshot {
        return Err(Error::Invalid(
            "snapshot share id and immutable snapshot salt must be distinct".into(),
        ));
    }
    if expires_at == 0 {
        return Err(Error::Invalid("snapshot expires_at must be > 0".into()));
    }
    serde_json::to_string(&(
        SNAPSHOT_SUITE,
        id.as_str(),
        snapshot.as_str(),
        expires_at,
        unlock.as_str(),
    ))
    .map_err(Error::from)
}

/// Canonical AEAD AAD for the encrypted snapshot manifest: `S + "|manifest"`.
pub fn snapshot_manifest_aad(context: &str) -> String {
    format!("{context}|manifest")
}

/// Canonical AEAD AAD for one encrypted snapshot asset:
/// compact JSON array `[S,publisher,project,board,revision,asset]` where `S` is
/// a JSON string element (NOT a nested array).
pub fn snapshot_asset_aad(
    context: &str,
    publisher: &PublisherSlug,
    project: &EntryName,
    board: &BoardSlug,
    revision: &ContentHash,
    asset: E2eeBlobAsset,
) -> Result<String> {
    let rev = revision.to_string();
    serde_json::to_string(&[
        context,
        publisher.as_str(),
        project.as_str(),
        board.as_str(),
        rev.as_str(),
        asset.as_str(),
    ])
    .map_err(Error::from)
}

/// `POST /v1/projects/{pub}/{proj}/shares` request (contract 1.16).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CreateSnapshotShareRequest {
    pub board: BoardSlug,
    pub revision: ContentHash,
    pub assets: Vec<E2eeBlobAsset>,
    pub expires_at: u64,
    pub unlock: SnapshotUnlockMode,
}

impl CreateSnapshotShareRequest {
    /// Validate non-empty unique asset list (`1..=5`) and positive expiry.
    pub fn check(&self) -> Result<()> {
        check_unique_asset_list(&self.assets)?;
        if self.expires_at == 0 {
            return Err(Error::Invalid("snapshot expires_at must be > 0".into()));
        }
        Ok(())
    }

    /// Validate against wall-clock `now_unix_secs`: expiry must be in the
    /// future and at most [`MAX_SNAPSHOT_LIFETIME_SECS`] (30 days) from `now`.
    pub fn check_against_now(&self, now_unix_secs: u64) -> Result<()> {
        self.check()?;
        if self.expires_at <= now_unix_secs {
            return Err(Error::Invalid(
                "snapshot expires_at must be in the future".into(),
            ));
        }
        if self.expires_at - now_unix_secs > MAX_SNAPSHOT_LIFETIME_SECS {
            return Err(Error::Invalid(format!(
                "snapshot lifetime exceeds {MAX_SNAPSHOT_LIFETIME_SECS} seconds (30 days)"
            )));
        }
        Ok(())
    }
}

/// `POST /v1/projects/{pub}/{proj}/shares` 201 reply (contract 1.16).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CreateSnapshotShareReply {
    pub id: SnapshotId,
    pub snapshot: SnapshotId,
    pub state: SnapshotShareState,
    pub upload_deadline: u64,
    pub expires_at: u64,
}

impl CreateSnapshotShareReply {
    pub fn check(&self) -> Result<()> {
        if self.id == self.snapshot {
            return Err(Error::Invalid(
                "snapshot share id and immutable snapshot salt must be distinct".into(),
            ));
        }
        if self.upload_deadline == 0 || self.expires_at == 0 {
            return Err(Error::Invalid(
                "snapshot upload_deadline and expires_at must be > 0".into(),
            ));
        }
        Ok(())
    }
}

/// `PUT /v1/projects/{pub}/{proj}/shares/{id}/assets/{board}/{asset}` 201 reply (contract 1.16).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SnapshotAssetUploadReply {
    /// SHA-256 of the uploaded ciphertext (including 16-byte AES-GCM tag).
    pub sha256: ContentHash,
    /// Byte length of the uploaded ciphertext.
    pub bytes: u64,
}

impl SnapshotAssetUploadReply {
    pub fn check(&self) -> Result<()> {
        if self.bytes < SNAPSHOT_TAG_BYTES as u64 {
            return Err(Error::Invalid(format!(
                "snapshot asset ciphertext must be at least {SNAPSHOT_TAG_BYTES} bytes"
            )));
        }
        Ok(())
    }
}

/// One uploaded encrypted asset committed during snapshot sealing (contract 1.16).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SnapshotSealedAsset {
    pub board: BoardSlug,
    pub asset: E2eeBlobAsset,
    pub sha256: ContentHash,
    pub bytes: u64,
}

impl SnapshotSealedAsset {
    pub fn check(&self) -> Result<()> {
        if self.bytes < SNAPSHOT_TAG_BYTES as u64 {
            return Err(Error::Invalid(format!(
                "sealed snapshot asset '{}' must be at least {SNAPSHOT_TAG_BYTES} bytes",
                self.asset
            )));
        }
        if self.bytes > self.asset.max_bytes() {
            return Err(Error::TooLarge(format!(
                "sealed snapshot asset '{}' exceeds {} bytes",
                self.asset,
                self.asset.max_bytes()
            )));
        }
        Ok(())
    }
}

/// `POST /v1/projects/{pub}/{proj}/shares/{id}/seal` request (contract 1.16).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SealSnapshotShareRequest {
    pub snapshot: SnapshotId,
    pub manifest_nonce_b64: String,
    pub manifest_ciphertext_b64: String,
    pub assets: Vec<SnapshotSealedAsset>,
    pub unlock_nonce_b64: String,
    pub unlock_envelope_b64: String,
}

impl SealSnapshotShareRequest {
    pub fn check(&self) -> Result<()> {
        let _ = decode_exact_b64::<SNAPSHOT_NONCE_BYTES>(
            &self.manifest_nonce_b64,
            "manifest_nonce_b64",
        )?;
        check_manifest_ciphertext(&self.manifest_ciphertext_b64)?;
        let _ =
            decode_exact_b64::<SNAPSHOT_NONCE_BYTES>(&self.unlock_nonce_b64, "unlock_nonce_b64")?;
        let _ = decode_exact_b64::<SNAPSHOT_WRAPPED_KEY_BYTES>(
            &self.unlock_envelope_b64,
            "unlock_envelope_b64",
        )?;
        if self.assets.is_empty() {
            return Err(Error::Invalid(
                "seal snapshot request must list at least one asset".into(),
            ));
        }
        if self.assets.len() > MAX_SNAPSHOT_ASSETS {
            return Err(Error::TooLarge(format!(
                "seal snapshot request lists at most {MAX_SNAPSHOT_ASSETS} assets"
            )));
        }
        let mut seen = BTreeSet::new();
        for item in &self.assets {
            item.check()?;
            if !seen.insert(item.asset) {
                return Err(Error::Invalid(format!(
                    "duplicate asset '{}' in seal snapshot request",
                    item.asset
                )));
            }
        }
        Ok(())
    }
}

/// `POST /v1/projects/{pub}/{proj}/shares/{id}/seal` 200 reply (contract 1.16).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SealSnapshotShareReply {
    pub state: SnapshotShareState,
    /// Relative Hub web path carrying `?snapshot=<id>` (NEVER contains `#fragment`).
    pub path: String,
    pub expires_at: u64,
}

impl SealSnapshotShareReply {
    pub fn check(&self) -> Result<()> {
        if self.state != SnapshotShareState::Active {
            return Err(Error::Invalid(format!(
                "sealed snapshot share state must be 'active', got '{}'",
                self.state
            )));
        }
        if !self.path.starts_with("/b/") || !self.path.contains("?snapshot=") {
            return Err(Error::Invalid(
                "sealed snapshot share path must be '/b/{pub}/{proj}?snapshot={id}'".into(),
            ));
        }
        if self.path.contains('#') {
            return Err(Error::Invalid(
                "sealed snapshot share path must never contain a URL fragment".into(),
            ));
        }
        if self.expires_at == 0 {
            return Err(Error::Invalid("snapshot expires_at must be > 0".into()));
        }
        Ok(())
    }
}

/// One row of `GET /v1/projects/{pub}/{proj}/shares` (contract 1.16).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SnapshotShareSummary {
    pub id: SnapshotId,
    pub board: BoardSlug,
    pub revision: ContentHash,
    pub state: SnapshotShareState,
    pub unlock: SnapshotUnlockMode,
    pub expires_at: u64,
}

/// `GET /v1/projects/{pub}/{proj}/shares` 200 reply (contract 1.16).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SnapshotShareListReply {
    #[serde(default)]
    pub shares: Vec<SnapshotShareSummary>,
}

impl SnapshotShareListReply {
    pub fn check(&self) -> Result<()> {
        if self.shares.len() > MAX_LIST_ROWS {
            return Err(Error::TooLarge(format!(
                "a share list holds at most {MAX_LIST_ROWS} rows"
            )));
        }
        Ok(())
    }
}

/// `DELETE /v1/projects/{pub}/{proj}/shares/{id}` 200 idempotent reply (contract 1.16).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RevokeSnapshotShareReply {
    pub state: SnapshotShareState,
    pub revoked_at: u64,
}

impl RevokeSnapshotShareReply {
    pub fn check(&self) -> Result<()> {
        if self.state != SnapshotShareState::Revoked {
            return Err(Error::Invalid(format!(
                "revoked snapshot share state must be 'revoked', got '{}'",
                self.state
            )));
        }
        if self.revoked_at == 0 {
            return Err(Error::Invalid("snapshot revoked_at must be > 0".into()));
        }
        Ok(())
    }
}

/// `GET /v1/snapshots/{id}` 200 reply (contract 1.16).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SnapshotInfoReply {
    pub id: SnapshotId,
    pub snapshot: SnapshotId,
    pub expires_at: u64,
    pub unlock: SnapshotUnlockMode,
    /// Must be `Some("opaque-v1")` when `unlock == FragmentAndPin` and `None`
    /// when `unlock == Fragment`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pin_profile: Option<String>,
}

impl SnapshotInfoReply {
    pub fn check(&self) -> Result<()> {
        if self.id == self.snapshot {
            return Err(Error::Invalid(
                "snapshot share id and immutable snapshot salt must be distinct".into(),
            ));
        }
        if self.expires_at == 0 {
            return Err(Error::Invalid("snapshot expires_at must be > 0".into()));
        }
        match (self.unlock, self.pin_profile.as_deref()) {
            (SnapshotUnlockMode::Fragment, None) => Ok(()),
            (SnapshotUnlockMode::Fragment, Some(profile)) => Err(Error::Invalid(format!(
                "fragment-only snapshot must not specify pin_profile '{profile}'"
            ))),
            (SnapshotUnlockMode::FragmentAndPin, Some(SNAPSHOT_PIN_PROFILE)) => Ok(()),
            (SnapshotUnlockMode::FragmentAndPin, other) => Err(Error::Invalid(format!(
                "fragment_and_pin snapshot requires pin_profile '{SNAPSHOT_PIN_PROFILE}', got {other:?}"
            ))),
        }
    }
}

/// `GET /v1/snapshots/{id}/manifest` 200 reply (contract 1.16).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SnapshotManifestEnvelope {
    pub manifest_nonce_b64: String,
    pub manifest_ciphertext_b64: String,
    pub unlock_nonce_b64: String,
    pub unlock_envelope_b64: String,
}

impl SnapshotManifestEnvelope {
    pub fn check(&self) -> Result<()> {
        let _ = decode_exact_b64::<SNAPSHOT_NONCE_BYTES>(
            &self.manifest_nonce_b64,
            "manifest_nonce_b64",
        )?;
        check_manifest_ciphertext(&self.manifest_ciphertext_b64)?;
        let _ =
            decode_exact_b64::<SNAPSHOT_NONCE_BYTES>(&self.unlock_nonce_b64, "unlock_nonce_b64")?;
        let _ = decode_exact_b64::<SNAPSHOT_WRAPPED_KEY_BYTES>(
            &self.unlock_envelope_b64,
            "unlock_envelope_b64",
        )?;
        Ok(())
    }
}

/// One asset entry inside the decrypted [`SnapshotManifest`] JSON (contract 1.16).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SnapshotManifestAsset {
    pub asset: E2eeBlobAsset,
    /// Standard padded Base64 12-byte AES-256-GCM nonce for this asset ciphertext.
    pub nonce_b64: String,
    /// SHA-256 digest of the asset ciphertext (verified before decryption).
    pub sha256: ContentHash,
    /// Exact byte length of the asset ciphertext.
    pub bytes: u64,
}

/// Decrypted snapshot manifest JSON authenticated with `S + "|manifest"` (contract 1.16).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SnapshotManifest {
    pub publisher: PublisherSlug,
    pub project: EntryName,
    pub board: BoardSlug,
    pub revision: ContentHash,
    pub assets: Vec<SnapshotManifestAsset>,
}

impl SnapshotManifest {
    /// Validate non-empty unique assets, ciphertext size bounds, exact 12-byte
    /// nonces, and nonce uniqueness across `manifest_nonce_b64` and every asset.
    pub fn check(&self, manifest_nonce_b64: &str) -> Result<()> {
        let _ = decode_exact_b64::<SNAPSHOT_NONCE_BYTES>(manifest_nonce_b64, "manifest_nonce_b64")?;
        if self.assets.is_empty() {
            return Err(Error::Invalid(
                "snapshot manifest must contain at least one asset".into(),
            ));
        }
        if self.assets.len() > MAX_SNAPSHOT_ASSETS {
            return Err(Error::TooLarge(format!(
                "snapshot manifest contains at most {MAX_SNAPSHOT_ASSETS} assets"
            )));
        }
        let mut seen_assets = BTreeSet::new();
        let mut seen_nonces = BTreeSet::new();
        seen_nonces.insert(manifest_nonce_b64);
        for item in &self.assets {
            if !seen_assets.insert(item.asset) {
                return Err(Error::Invalid(format!(
                    "duplicate asset '{}' in snapshot manifest",
                    item.asset
                )));
            }
            let _ = decode_exact_b64::<SNAPSHOT_NONCE_BYTES>(&item.nonce_b64, "asset.nonce_b64")?;
            if !seen_nonces.insert(item.nonce_b64.as_str()) {
                return Err(Error::Invalid(format!(
                    "snapshot manifest asset '{}' reuses a nonce",
                    item.asset
                )));
            }
            if item.bytes < SNAPSHOT_TAG_BYTES as u64 {
                return Err(Error::Invalid(format!(
                    "snapshot manifest asset '{}' must be at least {SNAPSHOT_TAG_BYTES} bytes",
                    item.asset
                )));
            }
            if item.bytes > item.asset.max_bytes() {
                return Err(Error::TooLarge(format!(
                    "snapshot manifest asset '{}' exceeds {} bytes",
                    item.asset,
                    item.asset.max_bytes()
                )));
            }
        }
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// Optional separate Share PIN (`opaque-v1`, RFC 9807 OPAQUE wire messages)
// ---------------------------------------------------------------------------

/// `POST /v1/projects/{pub}/{proj}/shares/{id}/pin/start` request (contract 1.16).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SnapshotPinEnrollStartRequest {
    pub registration_request_b64: String,
}

impl SnapshotPinEnrollStartRequest {
    pub fn check(&self) -> Result<()> {
        check_opaque_b64(&self.registration_request_b64, "registration_request_b64")
    }
}

/// `POST /v1/projects/{pub}/{proj}/shares/{id}/pin/start` 200 reply (contract 1.16).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SnapshotPinEnrollStartReply {
    pub enrollment: String,
    pub registration_response_b64: String,
    pub expires_at: u64,
}

impl SnapshotPinEnrollStartReply {
    pub fn check(&self) -> Result<()> {
        check_b64url_bounded(&self.enrollment, 1, 128, "enrollment")?;
        check_opaque_b64(&self.registration_response_b64, "registration_response_b64")?;
        if self.expires_at == 0 {
            return Err(Error::Invalid("enrollment expires_at must be > 0".into()));
        }
        Ok(())
    }
}

/// `POST /v1/projects/{pub}/{proj}/shares/{id}/pin/finish` request (contract 1.16).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SnapshotPinEnrollFinishRequest {
    pub enrollment: String,
    pub registration_record_b64: String,
}

impl SnapshotPinEnrollFinishRequest {
    pub fn check(&self) -> Result<()> {
        check_b64url_bounded(&self.enrollment, 1, 128, "enrollment")?;
        check_opaque_b64(&self.registration_record_b64, "registration_record_b64")
    }
}

/// `POST /v1/projects/{pub}/{proj}/shares/{id}/pin/finish` 200 reply (contract 1.16).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SnapshotPinEnrollFinishReply {
    pub pin_registered: bool,
}

/// `POST /v1/snapshots/{id}/pin/start` request (contract 1.16).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SnapshotPinAuthStartRequest {
    pub ke1_b64: String,
}

impl SnapshotPinAuthStartRequest {
    pub fn check(&self) -> Result<()> {
        check_opaque_b64(&self.ke1_b64, "ke1_b64")
    }
}

/// `POST /v1/snapshots/{id}/pin/start` 200 reply (contract 1.16).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SnapshotPinAuthStartReply {
    pub attempt: String,
    pub ke2_b64: String,
    pub expires_at: u64,
}

impl SnapshotPinAuthStartReply {
    pub fn check(&self) -> Result<()> {
        check_b64url_bounded(&self.attempt, 1, 128, "attempt")?;
        check_opaque_b64(&self.ke2_b64, "ke2_b64")?;
        if self.expires_at == 0 {
            return Err(Error::Invalid("pin attempt expires_at must be > 0".into()));
        }
        Ok(())
    }
}

/// `POST /v1/snapshots/{id}/pin/finish` request (contract 1.16).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SnapshotPinAuthFinishRequest {
    pub attempt: String,
    pub ke3_b64: String,
}

impl SnapshotPinAuthFinishRequest {
    pub fn check(&self) -> Result<()> {
        check_b64url_bounded(&self.attempt, 1, 128, "attempt")?;
        check_opaque_b64(&self.ke3_b64, "ke3_b64")
    }
}

/// `POST /v1/snapshots/{id}/pin/finish` 200 reply (contract 1.16).
///
/// Server also sets a `Secure; HttpOnly; SameSite=Strict` cookie scoped to
/// `/v1/snapshots/{id}/` with lifetime capped at 5 minutes or remaining grant
/// lifetime.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SnapshotPinAuthFinishReply {
    pub verified: bool,
    pub expires_at: u64,
}

impl SnapshotPinAuthFinishReply {
    pub fn check(&self) -> Result<()> {
        if self.expires_at == 0 {
            return Err(Error::Invalid("pin session expires_at must be > 0".into()));
        }
        Ok(())
    }
}

fn check_unique_asset_list(assets: &[E2eeBlobAsset]) -> Result<()> {
    if assets.is_empty() {
        return Err(Error::Invalid(
            "snapshot share must authorize at least one asset".into(),
        ));
    }
    if assets.len() > MAX_SNAPSHOT_ASSETS {
        return Err(Error::TooLarge(format!(
            "snapshot share authorizes at most {MAX_SNAPSHOT_ASSETS} assets"
        )));
    }
    let mut seen = BTreeSet::new();
    for &asset in assets {
        if !seen.insert(asset) {
            return Err(Error::Invalid(format!(
                "duplicate asset '{asset}' in snapshot share"
            )));
        }
    }
    Ok(())
}

fn check_manifest_ciphertext(value: &str) -> Result<()> {
    let max_bytes = usize::try_from(MAX_SHARE_BYTES).unwrap_or(usize::MAX);
    if value.len() > max_bytes.div_ceil(3) * 4 {
        return Err(Error::TooLarge(format!(
            "manifest_ciphertext_b64 exceeds {MAX_SHARE_BYTES} bytes"
        )));
    }
    let raw = base64_decode(value).ok_or_else(|| {
        Error::Invalid("manifest_ciphertext_b64 must be canonical standard padded Base64".into())
    })?;
    if raw.len() < SNAPSHOT_TAG_BYTES {
        return Err(Error::Invalid(format!(
            "manifest_ciphertext_b64 must decode to at least {SNAPSHOT_TAG_BYTES} bytes"
        )));
    }
    if raw.len() > max_bytes {
        return Err(Error::TooLarge(format!(
            "manifest_ciphertext_b64 exceeds {MAX_SHARE_BYTES} bytes"
        )));
    }
    Ok(())
}

fn check_opaque_b64(value: &str, field: &str) -> Result<()> {
    if value.is_empty() {
        return Err(Error::Invalid(format!("{field} must not be empty")));
    }
    if value.len() > MAX_OPAQUE_MESSAGE_BYTES.div_ceil(3) * 4 {
        return Err(Error::TooLarge(format!(
            "{field} exceeds {MAX_OPAQUE_MESSAGE_BYTES} bytes"
        )));
    }
    let raw = base64_decode(value).ok_or_else(|| {
        Error::Invalid(format!("{field} must be canonical standard padded Base64"))
    })?;
    if raw.is_empty() {
        return Err(Error::Invalid(format!("{field} must not be empty")));
    }
    if raw.len() > MAX_OPAQUE_MESSAGE_BYTES {
        return Err(Error::TooLarge(format!(
            "{field} exceeds {MAX_OPAQUE_MESSAGE_BYTES} bytes"
        )));
    }
    Ok(())
}
