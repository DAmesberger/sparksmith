//! The wire contract between Sparksmith and Sparksmith Hub: what
//! the client and the server both build against, so that each shape, limit
//! and hash is written once (`docs/hub-contract.md`).
//!
//! Nothing here does I/O, opens a connection, reads a clock or waits. The
//! documents a library's parts are made of (a catalog, a search hit, a
//! bundle) are the core's; the wire types around them are generic over
//! them, so a server that only stores and serves them needs no more than
//! this crate, and one that searches or checks them names the core's types.
//!
//! | Module | What it fixes |
//! | --- | --- |
//! | [`version`] | the contract's version and what may change within it |
//! | [`route`] | every route: method, path, query, sign-in, limits, caching |
//! | [`documents`] | index, shard, search reply, bundle reply |
//! | [`account`] | device sign-in, account, token, role, plan (data) and its limits |
//! | [`ai`] | AI credit, search with AI, natural-language search, and AI privacy preferences |
//! | [`assembly`] | holistic 3D assemblies, mechanical 3D assets, and glTF 2.0 node conventions (contract 1.12) |
//! | [`collab`] | per-board cooperative editing rooms, operations, presence and CAS assets |
//! | [`review`] | unified 2D + 3D spatial review notes, discipline sign-offs, research docs & CAS assets |
//! | [`org`] | organizations, members, org security policy, and org projects |
//! | [`org_files`] | version-controlled Team Shared Folder (`OrgFilePath`, entries, revisions, revert; contract 1.17) |
//! | [`publish`] | publishers, entries, visibility, trust, moderation, submissions, review |
//! | [`project`] | holistic projects, boards, revisions, ECO metadata, signed milestones, rolled-up BOM, share page |
//! | [`e2ee`] | Zero-Knowledge E2EE envelopes, canonical AAD, wrapped DEKs, project & account keys, browser vault recovery (`account-recovery-v1`) |
//! | [`snapshot`] | Scoped, revocable encrypted snapshot shares (`snapshot-v1`) & Share PIN PAKE wire types (`opaque-v1`, contract 1.16) |
//! | [`fab_order`] | 1-click PCB fab ordering manifest (`GET /v1/fab-providers.json`), HTTPS allowlist & URL builders (contract 1.13) |
//! | [`feedback`] | unified in-app feedback & bug reporting (`POST /v1/feedback/issues`, contract 1.11) |
//! | [`sparkroute_repro`] | structurally anonymized SparkRoute stuck-route reproducers & opt-in turn metrics |
//! | [`legal`] | legal notices, wrong-data reports, the account export |
//! | [`links`] | canonical `sparksmith://` project and 2D/3D review-pin deep links |
//! | [`sign`] | Ed25519 keys and signature verification |
//! | [`status`] | statuses, error bodies and their codes |
//! | [`limits`] | every bound, as data |
//! | [`ids`], [`hash`] | identities, content hashes, asset text |
//! | `vectors`, `conformance` | example documents and the server's test (feature `test-fixtures`) |
#![forbid(unsafe_code)]
pub mod account;
pub mod ai;
pub mod assembly;
pub mod collab;
pub mod documents;
pub mod e2ee;
pub mod fab_order;
pub mod feedback;
pub mod hash;
pub mod ids;
pub mod issues;
pub mod legal;
pub mod library;
pub mod limits;
pub mod links;
pub mod org;
pub mod org_files;
pub mod project;
pub mod publish;
pub mod review;
pub mod route;
pub mod sign;
pub mod snapshot;
pub mod sparkroute_repro;
pub mod status;
pub mod version;

#[cfg(test)]
mod tests;

#[cfg(any(test, feature = "test-fixtures"))]
pub mod conformance;
#[cfg(any(test, feature = "test-fixtures"))]
pub mod vectors;

use serde::de::DeserializeOwned;
use serde::{Deserialize, Deserializer};
use std::fmt;

/// Why a document was refused.
#[derive(Debug)]
pub enum Error {
    /// Over one of [`limits`].
    TooLarge(String),
    /// Read, and not what it must be.
    Invalid(String),
    /// Not the JSON it must be.
    Unreadable(serde_json::Error),
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::TooLarge(message) | Self::Invalid(message) => f.write_str(message),
            Self::Unreadable(error) => error.fmt(f),
        }
    }
}

impl std::error::Error for Error {}

impl From<serde_json::Error> for Error {
    fn from(error: serde_json::Error) -> Self {
        Self::Unreadable(error)
    }
}

pub type Result<T> = std::result::Result<T, Error>;

/// Decode `bytes`, at most `limit` of them, as `what`. Fields the type does
/// not name are ignored ([`version`]).
pub(crate) fn decode<T: DeserializeOwned>(bytes: &[u8], limit: u64, what: &str) -> Result<T> {
    if bytes.len() as u64 > limit {
        return Err(Error::TooLarge(format!("{what} exceeds {limit} bytes")));
    }
    Ok(serde_json::from_slice(bytes)?)
}

/// Decode a request body of `route` within its bound (a server's side).
/// The document's own `check`, where it has one, is the caller's next step.
pub fn decode_request<T: DeserializeOwned>(route: &route::Route, bytes: &[u8]) -> Result<T> {
    decode(
        bytes,
        route.max_request(),
        &format!("the body of {}", route.path()),
    )
}

/// Decode a JSON reply of `route` within its bound (a client's side).
pub fn decode_reply<T: DeserializeOwned>(route: &route::Route, bytes: &[u8]) -> Result<T> {
    decode(
        bytes,
        route.max_reply(),
        &format!("the reply of {}", route.path()),
    )
}

/// A field a reader only passes on or ignores: any value of another type
/// reads as absent, so it never costs the rest of the document.
pub(crate) fn lenient<'de, D, T>(deserializer: D) -> std::result::Result<T, D::Error>
where
    D: Deserializer<'de>,
    T: DeserializeOwned + Default,
{
    let value = serde_json::Value::deserialize(deserializer)?;
    Ok(serde_json::from_value(value).unwrap_or_default())
}
