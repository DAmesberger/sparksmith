//! The entry manifest of an online parts registry: what one published
//! version of a part, package or generator is, which bundle it is made of,
//! its licence and who signed it (parts registry design §2.2, §3;
//! `docs/parts-contract.md`, "Publishing").
//!
//! **Encoding.** A manifest travels and is stored as canonical JSON in the
//! generator ABI's encoding (`sparksmith_generator_abi::codec`): keys
//! sorted, no insignificant whitespace, integers only, strings in NFC,
//! absent values left out. [`Manifest::decode`] accepts only those bytes,
//! so a manifest has one encoding and is read strictly in both directions.
//!
//! **Two signatures.** The publisher signs the *core*: the canonical
//! manifest without `derived`, `review` and `signatures`
//! ([`Manifest::publisher_message`]). After the gate (and a review) the
//! registry adds its previews and review and countersigns everything but
//! its own signature ([`Manifest::registry_message`]). The manifest's
//! [`Manifest::digest`] is the SHA-256 of the core, so it stays the same
//! from upload through review.
//!
//! What a bundle says about search (category, style, package shape, typed
//! fields, level) is derived from the bundle into the registry's shards
//! (`catalog::source_catalog`), not repeated here.
use super::bundle::{Bundle, content_hash};
use crate::diagnostics::{Error, Result};
use crate::ids::ContentHash;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use sparksmith_generator_abi::codec;
use sparksmith_hub_contract::hash::bytes_hash;
use sparksmith_hub_contract::ids::SourceRevision;
use sparksmith_hub_contract::limits::{
    MAX_ALIASES, MAX_ASSET_BYTES, MAX_ASSETS, MAX_BUNDLE_RECORDS, MAX_GENERATORS, MAX_LABEL,
    MAX_MANIFEST_BYTES, MAX_MEDIA_TYPE, MAX_REFERENCE_BLOCKS, MAX_SUMMARY, MAX_TITLE,
};
pub use sparksmith_hub_contract::publish::{
    EntryId, EntryKind, EntryRef, EntryVersion, Spdx, Text, Trust,
};
use sparksmith_hub_contract::sign::{self, Ed25519Key, Ed25519Signature};
use std::collections::BTreeSet;

/// The manifest's `format`.
pub const MANIFEST_FORMAT: u32 = 1;

/// One published version of one entry.
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Manifest {
    /// [`MANIFEST_FORMAT`].
    pub format: u32,
    pub id: EntryId,
    pub version: EntryVersion,
    pub kind: EntryKind,
    /// Search text written by people.
    pub title: Text<MAX_TITLE>,
    #[serde(default, skip_serializing_if = "Text::is_empty")]
    pub summary: Text<MAX_SUMMARY>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub aliases: Vec<Text<MAX_LABEL>>,
    /// As on the Part record; both absent for a generic or series part.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub manufacturer: Option<Text<MAX_LABEL>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mpn: Option<Text<MAX_LABEL>>,
    pub content: Content,
    /// The generator bundle behind each generator a record's `generated`
    /// recipe names, so the gate and a client can make the content again.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub generators: Vec<GeneratorPin>,
    /// Optional datasheet reference layout block entries linked to this part.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub reference_blocks: Vec<EntryRef>,
    /// The data's licence; a file may carry its own ([`ContentAsset`]).
    pub licence: Spdx,
    /// Previews the registry made; outside the publisher's signature.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub derived: Option<Derived>,
    /// Set by the registry for a public version; outside the publisher's
    /// signature.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub review: Option<ManifestReview>,
    pub signatures: Signatures,
}

/// The bundle a manifest names: its root, its records' content hashes in
/// the bundle's order and its assets.
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Content {
    pub root: SourceRevision,
    pub records: Vec<ContentHash>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub assets: Vec<ContentAsset>,
}

/// One packed asset of the bundle.
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct ContentAsset {
    pub sha256: ContentHash,
    pub media_type: String,
    pub bytes: u64,
    /// The file's own licence, where it is not the data's.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub licence: Option<Spdx>,
}

/// A generator, by the id its recipes name, and the hash of the generator
/// bundle that made them (what a person approves before it runs).
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct GeneratorPin {
    pub generator: Text<MAX_LABEL>,
    pub bundle_hash: ContentHash,
}

/// Previews the registry derived from the content, by hash.
#[derive(Clone, Debug, Default, Serialize, Deserialize, JsonSchema, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Derived {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub footprint_svg: Option<ContentHash>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub symbol_svg: Option<ContentHash>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub glb: Option<ContentHash>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thumbnail: Option<ContentHash>,
}

/// The trust the registry gives a public version, and since when.
#[derive(Clone, Copy, Debug, Serialize, Deserialize, JsonSchema, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct ManifestReview {
    pub trust: Trust,
    /// Seconds since the Unix epoch.
    pub at: u64,
}

/// A key and its signature.
#[derive(Clone, Copy, Debug, Serialize, Deserialize, JsonSchema, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Signed {
    pub key: Ed25519Key,
    pub sig: Ed25519Signature,
}

/// The publisher's signature over the core, and the registry's over the
/// whole manifest once it has countersigned.
#[derive(Clone, Copy, Debug, Serialize, Deserialize, JsonSchema, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Signatures {
    pub publisher: Signed,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub registry: Option<Signed>,
}

/// Refuse the first item named twice.
fn unique(items: impl Iterator<Item = String>, what: &str) -> Result<()> {
    let mut seen = BTreeSet::new();
    for item in items {
        if !seen.insert(item.clone()) {
            return Err(Error::Invalid(format!("{what} {item} is named twice")));
        }
    }
    Ok(())
}

fn codec_error(error: codec::CodecError) -> Error {
    Error::Invalid(format!("entry manifest: {error}"))
}

impl Manifest {
    /// The canonical bytes.
    pub fn encode(&self) -> Result<Vec<u8>> {
        codec::encode(self).map_err(codec_error)
    }

    /// Read canonical bytes, at most [`MAX_MANIFEST_BYTES`], and check the
    /// manifest's own rules ([`Self::check`]).
    pub fn decode(bytes: &[u8]) -> Result<Self> {
        let limit = usize::try_from(MAX_MANIFEST_BYTES).unwrap_or(usize::MAX);
        if bytes.len() > limit {
            return Err(Error::Limit(format!(
                "an entry manifest has at most {MAX_MANIFEST_BYTES} bytes"
            )));
        }
        let manifest: Self = codec::decode(bytes, limit).map_err(codec_error)?;
        manifest.check()?;
        Ok(manifest)
    }

    /// Its format, bounds and uniqueness: one root among the records, each
    /// record and asset once, each generator pinned once.
    pub fn check(&self) -> Result<()> {
        if self.format != MANIFEST_FORMAT {
            return Err(Error::Unsupported(format!(
                "entry manifest format {} is not supported ({MANIFEST_FORMAT} is)",
                self.format
            )));
        }
        let limit = |holds: bool, what: String| {
            if holds {
                Ok(())
            } else {
                Err(Error::Limit(what))
            }
        };
        limit(
            self.aliases.len() <= MAX_ALIASES,
            format!("an entry lists at most {MAX_ALIASES} aliases"),
        )?;
        limit(
            (1..=MAX_BUNDLE_RECORDS).contains(&self.content.records.len()),
            format!("an entry names 1–{MAX_BUNDLE_RECORDS} records"),
        )?;
        limit(
            self.content.assets.len() <= MAX_ASSETS,
            format!("an entry names at most {MAX_ASSETS} assets"),
        )?;
        limit(
            self.generators.len() <= MAX_GENERATORS,
            format!("an entry pins at most {MAX_GENERATORS} generators"),
        )?;
        limit(
            self.reference_blocks.len() <= MAX_REFERENCE_BLOCKS,
            format!("an entry links at most {MAX_REFERENCE_BLOCKS} reference blocks"),
        )?;
        for asset in &self.content.assets {
            limit(
                asset.bytes <= MAX_ASSET_BYTES as u64,
                format!("asset {} exceeds {MAX_ASSET_BYTES} bytes", asset.sha256),
            )?;
            limit(
                (1..=MAX_MEDIA_TYPE).contains(&asset.media_type.len()),
                format!(
                    "asset {}: a media type has 1–{MAX_MEDIA_TYPE} bytes",
                    asset.sha256
                ),
            )?;
        }
        if self.title.as_str().trim().is_empty() {
            return Err(Error::Invalid("an entry needs a title".into()));
        }
        unique(
            self.content.records.iter().map(ToString::to_string),
            "record",
        )?;
        unique(
            self.content.assets.iter().map(|a| a.sha256.to_string()),
            "asset",
        )?;
        unique(
            self.generators.iter().map(|g| g.generator.to_string()),
            "generator",
        )?;
        unique(
            self.reference_blocks
                .iter()
                .map(|r| format!("{}@{}", r.id, r.version)),
            "reference_block",
        )
    }

    /// What the publisher signs: the canonical manifest without `derived`,
    /// `review` and `signatures`.
    pub fn publisher_message(&self) -> Result<Vec<u8>> {
        let mut value = serde_json::to_value(self)?;
        if let Some(object) = value.as_object_mut() {
            for key in ["derived", "review", "signatures"] {
                object.remove(key);
            }
        }
        codec::encode(&value).map_err(codec_error)
    }

    /// What the registry signs: the canonical manifest without its own
    /// signature (the publisher's included).
    pub fn registry_message(&self) -> Result<Vec<u8>> {
        let mut unsigned = self.clone();
        unsigned.signatures.registry = None;
        unsigned.encode()
    }

    /// The manifest's identity: SHA-256 of [`Self::publisher_message`].
    pub fn digest(&self) -> Result<ContentHash> {
        Ok(bytes_hash(&self.publisher_message()?))
    }

    /// The publisher's signature verifies with its key. Whether that key
    /// is one of the publisher's is the registry's to know.
    pub fn verify_publisher(&self) -> Result<()> {
        let signed = self.signatures.publisher;
        if sign::verify(&signed.key, &self.publisher_message()?, &signed.sig) {
            Ok(())
        } else {
            Err(Error::Invalid(format!(
                "the publisher signature of {}@{} does not verify",
                self.id, self.version
            )))
        }
    }

    /// The registry countersigned with one of `keys` (the registry keys a
    /// client holds), and the publisher's signature verifies too.
    pub fn verify_registry(&self, keys: &[Ed25519Key]) -> Result<()> {
        self.verify_publisher()?;
        let Some(signed) = self.signatures.registry else {
            return Err(Error::Invalid(format!(
                "{}@{} has no registry signature",
                self.id, self.version
            )));
        };
        if !keys.contains(&signed.key) {
            return Err(Error::Invalid(format!(
                "{}@{} is signed with a registry key this client does not know",
                self.id, self.version
            )));
        }
        if sign::verify(&signed.key, &self.registry_message()?, &signed.sig) {
            Ok(())
        } else {
            Err(Error::Invalid(format!(
                "the registry signature of {}@{} does not verify",
                self.id, self.version
            )))
        }
    }

    /// The manifest names exactly `bundle`: its root, every record's content
    /// hash in order, every asset with its media type and size, and a pin
    /// for every generator a record's recipe names. The bundle's own
    /// structure is [`super::bundle::validate_bundle`]'s.
    pub fn check_content(&self, bundle: &Bundle) -> Result<()> {
        let mismatch = |what: String| Err(Error::Invalid(format!("manifest.mismatch: {what}")));
        if bundle.root != self.content.root {
            return mismatch("the bundle has another root".into());
        }
        let records = bundle
            .records
            .iter()
            .map(content_hash)
            .collect::<Result<Vec<_>>>()?;
        if records != self.content.records {
            return mismatch("the bundle's records are not the ones named".into());
        }
        let assets: Vec<(ContentHash, &str, u64)> = bundle
            .assets
            .iter()
            .map(|a| {
                (
                    a.hash,
                    a.media_type.as_str(),
                    a.data.as_slice().len() as u64,
                )
            })
            .collect();
        let named: Vec<(ContentHash, &str, u64)> = self
            .content
            .assets
            .iter()
            .map(|a| (a.sha256, a.media_type.as_str(), a.bytes))
            .collect();
        if assets != named {
            return mismatch("the bundle's assets are not the ones named".into());
        }
        for record in &bundle.records {
            if let Some(recipe) = &record.generated
                && !self
                    .generators
                    .iter()
                    .any(|g| g.generator.as_str() == recipe.generator)
            {
                return mismatch(format!("generator {} is not pinned", recipe.generator));
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests;
