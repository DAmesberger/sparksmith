//! Publishing parts: publisher slugs and keys, entry identities and
//! versions, visibility, trust and moderation, the submission a client
//! uploads, the rows of "my parts" and the review queue, and the requests
//! of the owner and the admin (`docs/parts-contract.md`, "Publishing").
//!
//! The entry manifest itself is the core's (`library::registry::Manifest`);
//! a [`Submission`] is generic over it and over the core's bundle, as the
//! catalog documents are.
use crate::ids::ContentHash;
use crate::limits::{
    DEFAULT_LIST_ROWS, MAX_FINDING_MESSAGE, MAX_FINDINGS, MAX_NAME, MAX_PUBLISHER, MAX_REASON,
    MAX_SPDX,
};
use crate::sign::Ed25519Key;
#[cfg(feature = "schema")]
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fmt;

/// Text of at most `MAX` characters, refused when longer, never cut.
#[derive(Clone, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(JsonSchema))]
#[serde(try_from = "String", into = "String")]
#[cfg_attr(feature = "schema", schemars(with = "String"))]
pub struct Text<const MAX: usize>(String);

impl<const MAX: usize> Text<MAX> {
    pub fn new(text: impl Into<String>) -> Option<Self> {
        let text = text.into();
        (text.chars().count() <= MAX).then_some(Self(text))
    }
    pub fn as_str(&self) -> &str {
        &self.0
    }
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

impl<const MAX: usize> fmt::Display for Text<MAX> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl<const MAX: usize> From<Text<MAX>> for String {
    fn from(text: Text<MAX>) -> String {
        text.0
    }
}

impl<const MAX: usize> TryFrom<String> for Text<MAX> {
    type Error = String;
    fn try_from(text: String) -> std::result::Result<Self, String> {
        Self::new(text).ok_or_else(|| format!("a text here has at most {MAX} characters"))
    }
}

/// Whether `text` is a slug of at most `max` characters: lower-case ASCII
/// letters and digits in words joined by single `-`.
pub fn is_slug(text: &str, max: usize) -> bool {
    !text.is_empty()
        && text.len() <= max
        && text.split('-').all(|word| {
            !word.is_empty()
                && word
                    .bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
        })
}

macro_rules! slug {
    ($(#[$doc:meta])* $name:ident, $min:expr, $max:expr, $what:literal) => {
        $(#[$doc])*
        #[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
        #[cfg_attr(feature = "schema", derive(JsonSchema))]
        #[serde(try_from = "String", into = "String")]
        #[cfg_attr(feature = "schema", schemars(with = "String"))]
        pub struct $name(String);

        impl $name {
            pub fn parse(text: &str) -> Option<Self> {
                (text.len() >= $min && is_slug(text, $max)).then(|| Self(text.to_owned()))
            }
            pub fn as_str(&self) -> &str {
                &self.0
            }
        }
        impl fmt::Display for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str(&self.0)
            }
        }
        impl From<$name> for String {
            fn from(value: $name) -> String {
                value.0
            }
        }
        impl TryFrom<String> for $name {
            type Error = String;
            fn try_from(text: String) -> std::result::Result<Self, String> {
                Self::parse(&text).ok_or_else(|| {
                    format!(
                        "{} is {}–{} lower-case letters and digits, words joined by single '-'",
                        $what, $min, $max
                    )
                })
            }
        }
    };
}

slug!(
    /// An account's publisher name, chosen once and then fixed. Which
    /// slugs are reserved (`sparksmith`) or impersonate a manufacturer is
    /// the server's data, never this type's.
    PublisherSlug,
    2,
    MAX_PUBLISHER,
    "a publisher name"
);
slug!(
    /// An entry's or a project's name under its publisher: by convention
    /// the folded MPN, a series or a family.
    EntryName,
    1,
    MAX_NAME,
    "a name"
);

slug!(
    /// A plan's id in the server's plans file (`free`, `personal`, …).
    /// Data, never a word a client interprets.
    PlanId,
    1,
    crate::limits::MAX_PLAN_ID,
    "a plan id"
);

/// An entry: `publisher/name`.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(JsonSchema))]
#[serde(try_from = "String", into = "String")]
#[cfg_attr(feature = "schema", schemars(with = "String"))]
pub struct EntryId {
    pub publisher: PublisherSlug,
    pub name: EntryName,
}

impl EntryId {
    pub fn parse(text: &str) -> Option<Self> {
        let (publisher, name) = text.split_once('/')?;
        Some(Self {
            publisher: PublisherSlug::parse(publisher)?,
            name: EntryName::parse(name)?,
        })
    }
}

impl fmt::Display for EntryId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}/{}", self.publisher, self.name)
    }
}

impl From<EntryId> for String {
    fn from(id: EntryId) -> String {
        id.to_string()
    }
}

impl TryFrom<String> for EntryId {
    type Error = String;
    fn try_from(text: String) -> std::result::Result<Self, String> {
        Self::parse(&text).ok_or_else(|| "an entry id is publisher/name".into())
    }
}

/// An entry's version, `major.minor.patch`. Major: a pin, pad or mapping
/// moved or the electrical meaning changed; minor: an added optional field,
/// reference or a better body; patch: text only. A published version never
/// changes.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(JsonSchema))]
#[serde(try_from = "String", into = "String")]
#[cfg_attr(feature = "schema", schemars(with = "String"))]
pub struct EntryVersion {
    pub major: u32,
    pub minor: u32,
    pub patch: u32,
}

impl EntryVersion {
    /// Three decimal numbers without leading zeros, joined by dots.
    pub fn parse(text: &str) -> Option<Self> {
        let mut parts = text.split('.');
        let mut number = || {
            let part = parts.next()?;
            let canonical = part == "0" || (!part.starts_with('0') && !part.is_empty());
            (canonical && part.bytes().all(|b| b.is_ascii_digit()))
                .then(|| part.parse().ok())
                .flatten()
        };
        let version = Self {
            major: number()?,
            minor: number()?,
            patch: number()?,
        };
        parts.next().is_none().then_some(version)
    }
}

impl fmt::Display for EntryVersion {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}.{}.{}", self.major, self.minor, self.patch)
    }
}

impl From<EntryVersion> for String {
    fn from(version: EntryVersion) -> String {
        version.to_string()
    }
}

impl TryFrom<String> for EntryVersion {
    type Error = String;
    fn try_from(text: String) -> std::result::Result<Self, String> {
        Self::parse(&text).ok_or_else(|| "a version is major.minor.patch".into())
    }
}

/// One version of one entry.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(JsonSchema))]
pub struct EntryRef {
    pub id: EntryId,
    pub version: EntryVersion,
}

/// What an entry is.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum EntryKind {
    Part,
    Package,
    Generator,
    /// First-class datasheet reference layout block (1.10).
    Block,
}

/// Severity of an advisory attached to a published entry revision (1.10).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum AdvisorySeverity {
    Warning,
    Error,
}

/// Faulty-part advisory or yank notice attached to a specific revision (1.10).
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(JsonSchema))]
pub struct RevisionAdvisory {
    pub severity: AdvisorySeverity,
    #[serde(default)]
    pub yanked: bool,
    pub message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fixed_in: Option<EntryVersion>,
}

impl RevisionAdvisory {
    /// Enforce non-empty, bounded advisory message.
    pub fn check(&self) -> crate::Result<()> {
        if self.message.trim().is_empty() {
            return Err(crate::Error::Invalid(
                "advisory message must not be empty".into(),
            ));
        }
        if self.message.len() > crate::limits::MAX_ADVISORY_MESSAGE {
            return Err(crate::Error::TooLarge(format!(
                "advisory message exceeds {} bytes",
                crate::limits::MAX_ADVISORY_MESSAGE
            )));
        }
        Ok(())
    }

    /// True when this advisory requires an Error-severity alert (either
    /// explicitly yanked or marked `AdvisorySeverity::Error`).
    pub fn is_yanked_or_error(&self) -> bool {
        self.yanked || self.severity == AdvisorySeverity::Error
    }
}

/// An SPDX licence expression (SPDX 2.3, annex D), bounded and in its
/// character set. Whether it parses and which licences a part may carry is
/// the gate's, not the type's.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(JsonSchema))]
#[serde(try_from = "String", into = "String")]
#[cfg_attr(feature = "schema", schemars(with = "String"))]
pub struct Spdx(String);

impl Spdx {
    pub fn parse(text: &str) -> Option<Self> {
        let allowed = |c: char| c.is_ascii_alphanumeric() || " .-+():".contains(c);
        (!text.trim().is_empty() && text.len() <= MAX_SPDX && text.chars().all(allowed))
            .then(|| Self(text.to_owned()))
    }
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl From<Spdx> for String {
    fn from(value: Spdx) -> String {
        value.0
    }
}

impl TryFrom<String> for Spdx {
    type Error = String;
    fn try_from(text: String) -> std::result::Result<Self, String> {
        Self::parse(&text)
            .ok_or_else(|| format!("a licence is an SPDX expression of at most {MAX_SPDX} bytes"))
    }
}

/// Who sees a part or a project. Private and link need a plan that allows
/// them (`account::PlanLimits`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum Visibility {
    /// Listed and searchable.
    Public,
    /// Its owner only.
    Private,
    /// Anyone with the address; search does not show it.
    Link,
}

/// How far a public part is trusted. Private parts have none.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum Trust {
    /// Passed the automatic gate.
    Community,
    /// Promoted by a person's review.
    Reviewed,
}

impl Trust {
    /// The review word a shard and a search row carry for it
    /// ([`crate::documents::Review`]).
    pub fn word(self) -> &'static str {
        match self {
            Self::Community => "community",
            Self::Reviewed => "reviewed",
        }
    }
}

/// What moderation did to an entry.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum Moderation {
    /// Out of search, still fetchable.
    Hidden,
    /// Also no new downloads; still fetchable by hash for projects that
    /// hold it.
    Withdrawn,
    /// Illegal or infringing: its blobs are deleted, and its routes answer
    /// 410 [`crate::status::codes::CONTENT_REMOVED`].
    Removed,
}

/// `POST /v1/publisher`: the account's publisher name (fixed after the
/// first time) and an optional Ed25519 signing public key to add to it.
/// Each machine registering for catalog part publishing sends its own key;
/// claiming a handle for project syncing / Hub Web omits `key`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PublisherRequest {
    pub slug: PublisherSlug,
    /// Optional Ed25519 signing public key (only needed when registering a
    /// Desktop signing device for catalog part publishing; omitted when
    /// claiming a publisher handle for project syncing / Hub Web).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub key: Option<Ed25519Key>,
}

/// An account's publisher: its name and every key it signs with (a
/// revoked key is not among them).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Publisher {
    pub slug: PublisherSlug,
    pub keys: Vec<Ed25519Key>,
}

/// One of the account's publisher keys, as `GET /v1/publisher/keys` lists
/// it (contract 1.3).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PublisherKey {
    pub key: Ed25519Key,
    /// The machine it was registered from, as the server knows it (the
    /// name of the app sign-in that registered it); absent when unknown.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<Text<{ crate::limits::MAX_CLIENT_NAME }>>,
    /// Seconds since the Unix epoch.
    pub added_at: u64,
    /// The last upload signed with it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_used_at: Option<u64>,
    /// Once revoked, the server refuses every new upload signed with it
    /// (403 [`crate::status::codes::KEY_REVOKED`]) and does not register
    /// it again. Versions it signed before stay published.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub revoked_at: Option<u64>,
}

/// `GET /v1/publisher/keys`: every key the account's publisher has had,
/// oldest first; empty without a publisher.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PublisherKeys {
    pub keys: Vec<PublisherKey>,
}

/// `POST /v1/parts`: a signed manifest, the bundle it names and who may
/// see it. `M` is the core's `library::registry::Manifest`, `B` its
/// `library::bundle::Bundle`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Submission<M, B> {
    pub manifest: M,
    pub bundle: B,
    pub visibility: Visibility,
}

/// Where a submitted version stands in the automatic gate.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GateState {
    Queued,
    Passed,
    Refused,
}

/// Why the gate refused a version, in the app's own codes and words.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct GateFinding {
    pub code: Text<MAX_NAME>,
    pub message: Text<MAX_FINDING_MESSAGE>,
}

/// Whether a canonical `/p/{slug}` catalog part is a standard commodity value
/// (backed by an AML table) or a specific manufacturer part number (B2-4, 1.9).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum PartClass {
    StandardCommodity,
    SpecificMpn,
}

impl PartClass {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::StandardCommodity => "standard_commodity",
            Self::SpecificMpn => "specific_mpn",
        }
    }

    pub fn parse(word: &str) -> Option<Self> {
        match word {
            "standard_commodity" => Some(Self::StandardCommodity),
            "specific_mpn" => Some(Self::SpecificMpn),
            _ => None,
        }
    }
}

/// One Approved Manufacturer List (AML) cross-reference entry or folded
/// packaging variant for a canonical catalog part (B2-4, 1.9).
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(JsonSchema))]
pub struct AmlEntry {
    pub manufacturer: String,
    pub mpn: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub packaging_suffix: Option<String>,
}

/// Completeness flags enforced by the public catalog gate
/// (`Symbol + Footprint + 3D`, B2-4, 1.9).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(JsonSchema))]
pub struct PartCompleteness {
    #[serde(default)]
    pub has_symbol: bool,
    #[serde(default)]
    pub has_footprint: bool,
    #[serde(default)]
    pub has_3d: bool,
}

impl PartCompleteness {
    /// True when symbol, footprint, and 3D model are all present.
    pub fn is_complete(self) -> bool {
        self.has_symbol && self.has_footprint && self.has_3d
    }
}

/// One version of one of the account's entries, or of the review queue:
/// the reply to a submission and a row of [`PartList`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PartRow {
    pub id: EntryId,
    pub version: EntryVersion,
    /// The manifest's digest (`library::registry::Manifest::digest`).
    pub digest: ContentHash,
    pub title: Text<{ crate::limits::MAX_TITLE }>,
    pub visibility: Visibility,
    pub gate: GateState,
    /// With [`GateState::Refused`]: why, at most [`MAX_FINDINGS`].
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub findings: Vec<GateFinding>,
    /// A public version that passed the gate.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub trust: Option<Trust>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub moderation: Option<Moderation>,
    /// Seconds since the Unix epoch.
    pub submitted_at: u64,
    /// Canonical `/p/{slug}` catalog identifier (1.9).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub canonical_slug: Option<String>,
    /// Commodity vs. specific MPN classification (1.9).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub part_class: Option<PartClass>,
    /// Approved Manufacturer List / folded packaging alternates (1.9).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub aml: Vec<AmlEntry>,
    /// Public catalog gate completeness flags (`symbol + footprint + 3D`, 1.9).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub completeness: Option<PartCompleteness>,
    /// Generator key-to-canonical-slug mapping (1.9).
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub key_map: BTreeMap<String, String>,
    /// Optional datasheet reference layout block entries linked to this part (1.10).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub reference_blocks: Vec<EntryRef>,
    /// Optional revision advisory or yank notice for this version (1.10).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub advisory: Option<RevisionAdvisory>,
}

/// `GET /v1/account/parts` and `GET /v1/admin/review`: one page of rows,
/// newest first.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PartList {
    /// Rows before the page's limit and offset.
    pub total: usize,
    pub rows: Vec<PartRow>,
}

/// `POST /v1/parts/{publisher}/{name}/visibility` (and the same for a
/// project). A public entry stays public: it can only be withdrawn.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct VisibilityRequest {
    pub visibility: Visibility,
}

/// A reviewer's verdict on a version in the queue.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReviewDecision {
    /// To [`Trust::Reviewed`].
    Promote,
    /// Stays [`Trust::Community`]; the reason goes to its publisher.
    Reject,
}

/// `POST /v1/admin/parts/{publisher}/{name}/{version}/review`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReviewRequest {
    pub decision: ReviewDecision,
    pub reason: Text<MAX_REASON>,
}

/// What a moderator does to an entry.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ModerationAction {
    Hide,
    Withdraw,
    /// For legal reasons; the blobs are deleted for good.
    Remove,
    /// Undo a hide or a withdrawal. A removal cannot be undone.
    Restore,
}

/// `POST /v1/admin/parts/{publisher}/{name}/moderation`. The reason is
/// logged and sent to the entry's owner.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModerationRequest {
    pub action: ModerationAction,
    pub reason: Text<MAX_REASON>,
}

/// One page of a list route (`?limit=&offset=`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Page {
    /// Rows wanted; a server returns at most
    /// [`crate::limits::MAX_LIST_ROWS`].
    pub limit: u64,
    /// Rows to skip.
    pub offset: u64,
}

impl Default for Page {
    fn default() -> Self {
        Self {
            limit: DEFAULT_LIST_ROWS as u64,
            offset: 0,
        }
    }
}

impl PartList {
    /// Whether the list keeps its bounds.
    pub fn check(&self) -> crate::Result<()> {
        if self.rows.len() > crate::limits::MAX_LIST_ROWS {
            return Err(crate::Error::TooLarge(format!(
                "a list holds at most {} rows",
                crate::limits::MAX_LIST_ROWS
            )));
        }
        if self.rows.iter().any(|r| r.findings.len() > MAX_FINDINGS) {
            return Err(crate::Error::TooLarge(format!(
                "a gate result lists at most {MAX_FINDINGS} findings"
            )));
        }
        Ok(())
    }
}
