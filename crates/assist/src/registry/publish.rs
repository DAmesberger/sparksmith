//! Publishing to the online library (`docs/parts-contract.md`,
//! "Publishing"; registry design §3–§4): the publisher key, the upload of a
//! signed part, the account's own parts with their visibility and
//! withdrawal, and the account's private parts mirrored for offline search
//! and placing.
//!
//! **The publisher key.** An Ed25519 key pair is made on this computer the
//! first time it publishes for a publisher name; its private half stays in
//! the system keychain under [`KEY_SERVICE`] (for the registry's base URL
//! and the publisher name) and never travels. The public half is registered
//! to the account with `POST /v1/publisher`, together with the publisher
//! name the person chose, which is fixed after the first time.
//!
//! **Private parts.** The registry's index and search are public and never
//! name an account's private parts, so this computer builds their catalog
//! itself from the owner-only routes: the account's part list, each private
//! version's manifest (its publisher signature checked) and its bundle
//! (checked against the manifest). The catalog and the bundles are kept in
//! the mirror's `private/` folder, which signing out removes.
use super::account::{SIGN_IN_NEEDED, retry_in};
use super::{Failed, RegistryClient, Reply, Request};
use crate::model::Secret;
use ed25519_dalek::{Signer, SigningKey};
use sparksmith_automation::session::online::{OnlinePart, Publication, Publishing};
use sparksmith_core::catalog::source_catalog;
use sparksmith_core::ids::LibraryId;
use sparksmith_core::library::bundle::{Bundle, RevisionRecord, content_hash, validate_bundle};
use sparksmith_core::library::registry::{Manifest, Signed};
use sparksmith_io::registry_mirror::{self as mirror, Mirror, Shard};
use sparksmith_parts_contract::account::Account;
use sparksmith_parts_contract::documents::{self as wire, Index, ShardEntry, ShardInfo};
use sparksmith_parts_contract::hash::bytes_hash;
use sparksmith_parts_contract::ids::{hex, unhex};
use sparksmith_parts_contract::limits::{MAX_CATALOG_BYTES, MAX_LIST_ROWS};
use sparksmith_parts_contract::publish::{
    EntryId, EntryRef, GateState, Moderation, Page, PartList, PartRow, Publisher, PublisherRequest,
    PublisherSlug, Submission, Visibility, VisibilityRequest,
};
use sparksmith_parts_contract::route::Route;
use sparksmith_parts_contract::sign::{Ed25519Key, Ed25519Signature};
use sparksmith_parts_contract::version::FORMAT;
use std::collections::BTreeSet;
use std::sync::Arc;

/// The keychain service publisher keys are kept under; the entry is the
/// registry's base URL and the publisher name.
pub const KEY_SERVICE: &str = "sparksmith-publisher";
/// Said when the first publish names no publisher name.
pub const PUBLISHER_NEEDED: &str = "Your account has no publisher name yet. Choose one for \
     your first publish (2–39 lower-case letters and digits, words joined by '-'): it is \
     fixed once chosen.";
/// The review word a private part's shard entry carries: a private part has
/// no trust level.
pub const PRIVATE_REVIEW: &str = "private";
/// Pages of the account's part list read at most when mirroring.
const MAX_PAGES: u64 = 64;

/// The account's own parts: a page of rows, in the app's words.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct MyParts {
    /// Rows before the page's limit.
    pub total: usize,
    pub rows: Vec<OnlinePart>,
}

impl RegistryClient {
    /// The library the person's uploads name: one per registry host.
    pub fn registry_library(&self) -> Result<LibraryId, String> {
        mirror::registry_library(self.endpoint.base()).map_err(|e| e.to_string())
    }

    /// The keychain entry of `publisher`'s key on this registry.
    fn key_entry(&self, publisher: &PublisherSlug) -> String {
        format!("{} {publisher}", self.endpoint.base())
    }

    /// The public half of this computer's key for `publisher`, if it has
    /// made one.
    pub fn publisher_key(&self, publisher: &PublisherSlug) -> Result<Option<Ed25519Key>, String> {
        Ok(self
            .read_key(publisher)?
            .map(|key| Ed25519Key(key.verifying_key().to_bytes())))
    }

    fn read_key(&self, publisher: &PublisherSlug) -> Result<Option<SigningKey>, String> {
        let kept = self
            .keychain()
            .get(KEY_SERVICE, &self.key_entry(publisher))
            .map_err(|e| format!("The system keychain could not be read: {e}"))?;
        let Some(text) = kept else {
            return Ok(None);
        };
        let seed = Secret::new(text.trim())
            .and_then(|s| unhex::<32>(s.expose()))
            .ok_or("The publisher key in the system keychain is damaged")?;
        Ok(Some(SigningKey::from_bytes(&seed)))
    }

    /// This computer's key for `publisher`: the keychain's, else a new one,
    /// kept there before it is used.
    fn signing_key(&self, publisher: &PublisherSlug) -> Result<SigningKey, String> {
        if let Some(key) = self.read_key(publisher)? {
            return Ok(key);
        }
        let mut seed = [0u8; 32];
        getrandom::fill(&mut seed)
            .map_err(|e| format!("No random bytes for a publisher key: {e}"))?;
        let text = Secret::new(&hex(&seed)).ok_or("the publisher key could not be written")?;
        self.keychain()
            .set(KEY_SERVICE, &self.key_entry(publisher), text.expose())
            .map_err(|e| format!("The system keychain did not keep the publisher key: {e}"))?;
        Ok(SigningKey::from_bytes(&seed))
    }

    /// A refusal of a publishing route: the registry's own words, with
    /// when to try again after a daily limit.
    fn publish_refusal(&self, reply: &Reply) -> String {
        let message = reply
            .diagnostic
            .clone()
            .unwrap_or_else(|| format!("{} refused it (status {})", self.host, reply.status));
        let after = reply.retry_after.or_else(|| {
            sparksmith_parts_contract::status::ErrorBody::read(&reply.bytes).retry_after
        });
        match (reply.status, after) {
            (429, Some(seconds)) => format!("{message} Try again {}.", retry_in(seconds)),
            _ => message,
        }
    }

    /// A signed-in request of a publishing route: `body` POSTed, or a GET
    /// without one. A token the registry refuses is forgotten.
    fn signed(&self, route: &Route, body: Option<&serde_json::Value>) -> Result<Reply, String> {
        let token = self.token().ok_or(SIGN_IN_NEEDED)?;
        let request = match route.method() {
            sparksmith_parts_contract::route::Method::Get => Request::Read(Some(&token)),
            _ => Request::Write(&token, body),
        };
        let silence = self.silence(|n| n.download);
        let reply = self
            .send(request, route, silence)
            .map_err(|e: Failed| String::from(e))?;
        if reply.status == 401 {
            self.token_refused();
            return Err(SIGN_IN_NEEDED.into());
        }
        if reply.status >= 300 {
            return Err(self.publish_refusal(&reply));
        }
        Ok(reply)
    }

    /// The account, as the registry says it now.
    fn signed_in_account(&self) -> Result<Account, String> {
        self.refresh_account()?
            .ok_or_else(|| SIGN_IN_NEEDED.to_owned())
    }

    /// Where an upload goes: this registry's library and the account's
    /// publisher name, or `chosen` for its first publish.
    pub fn publishing(&self, chosen: Option<&PublisherSlug>) -> Result<Publishing, String> {
        let account = self.signed_in_account()?;
        let publisher = match (account.publisher.as_deref(), chosen) {
            (Some(own), Some(chosen)) if own.slug != *chosen => {
                return Err(format!(
                    "Your publisher name is {}; it is fixed once chosen.",
                    own.slug
                ));
            }
            (Some(own), _) => own.slug.clone(),
            (None, Some(chosen)) => chosen.clone(),
            (None, None) => return Err(PUBLISHER_NEEDED.into()),
        };
        Ok(Publishing {
            library: self.registry_library()?,
            publisher,
        })
    }

    /// `POST /v1/publisher`: register `key` to the account under `slug`
    /// (the first time, the account's publisher name from now on).
    pub fn register_publisher(
        &self,
        slug: &PublisherSlug,
        key: Ed25519Key,
    ) -> Result<Publisher, String> {
        let body = serde_json::to_value(PublisherRequest {
            slug: slug.clone(),
            key,
        })
        .map_err(|e| e.to_string())?;
        let reply = self.signed(&Route::Publisher, Some(&body))?;
        let publisher: Publisher =
            sparksmith_parts_contract::decode_reply(&Route::Publisher, &reply.bytes)
                .map_err(|_| "the registry's publisher reply is unreadable")?;
        if !publisher.keys.contains(&key) {
            return Err("the registry did not register this computer's publisher key".into());
        }
        self.keep_publisher(publisher.clone());
        Ok(publisher)
    }

    /// Sign `publication`'s manifest with this computer's key for its
    /// publisher (made and registered first when it has none) and upload
    /// it with its visibility (`POST /v1/parts`). A private part joins the
    /// mirrored private parts.
    pub fn publish(&self, publication: Publication) -> Result<OnlinePart, String> {
        let Publication {
            mut manifest,
            bundle,
            visibility,
        } = publication;
        let slug = manifest.id.publisher.clone();
        let key = self.signing_key(&slug)?;
        let public = Ed25519Key(key.verifying_key().to_bytes());
        let account = match self.cached_account() {
            Some(account) => account,
            None => self.signed_in_account()?,
        };
        let registered = account
            .publisher
            .as_deref()
            .is_some_and(|p| p.slug == slug && p.keys.contains(&public));
        if !registered {
            self.register_publisher(&slug, public)?;
        }
        let message = manifest.publisher_message().map_err(|e| e.to_string())?;
        manifest.signatures.publisher = Signed {
            key: public,
            sig: Ed25519Signature(key.sign(&message).to_bytes()),
        };
        manifest.verify_publisher().map_err(|e| e.to_string())?;
        let submission = Submission {
            manifest,
            bundle,
            visibility,
        };
        let body = serde_json::to_value(&submission).map_err(|e| e.to_string())?;
        let size = serde_json::to_vec(&body).map_err(|e| e.to_string())?.len() as u64;
        if size > Route::Submit.max_request() {
            return Err(format!(
                "The part is larger than the online library takes ({} bytes)",
                Route::Submit.max_request()
            ));
        }
        let reply = self.signed(&Route::Submit, Some(&body))?;
        let row: PartRow = sparksmith_parts_contract::decode_reply(&Route::Submit, &reply.bytes)
            .map_err(|_| "the registry's reply to the upload is unreadable")?;
        if visibility == Visibility::Private {
            // Best effort: the part is uploaded either way, and the next
            // sign-in or refresh mirrors it.
            let _ = self.sync_private();
        }
        Ok(row.into())
    }

    /// One page of the account's parts (`GET /v1/account/parts`), newest
    /// first.
    pub fn my_parts_page(&self, page: Page) -> Result<PartList, String> {
        let route = Route::MyParts(page);
        let reply = self.signed(&route, None)?;
        let list: PartList = sparksmith_parts_contract::decode_reply(&route, &reply.bytes)
            .map_err(|_| "the registry's list of your parts is unreadable")?;
        list.check().map_err(|e| e.to_string())?;
        Ok(list)
    }

    /// The account's parts, in the app's words: "My parts".
    pub fn my_parts(&self) -> Result<MyParts, String> {
        let list = self.my_parts_page(Page {
            limit: MAX_LIST_ROWS as u64,
            offset: 0,
        })?;
        Ok(MyParts {
            total: list.total,
            rows: list.rows.into_iter().map(OnlinePart::from).collect(),
        })
    }

    /// Make the account's entry `id` public, private or unlisted
    /// (`POST /v1/parts/{publisher}/{name}/visibility`). A public entry
    /// stays public: the registry refuses, in its words. The private
    /// parts are mirrored again.
    pub fn set_visibility(&self, id: &EntryId, visibility: Visibility) -> Result<(), String> {
        let body =
            serde_json::to_value(VisibilityRequest { visibility }).map_err(|e| e.to_string())?;
        self.signed(&Route::PartVisibility(id.clone()), Some(&body))?;
        let _ = self.sync_private();
        Ok(())
    }

    /// Withdraw the account's entry `id`
    /// (`POST /v1/parts/{publisher}/{name}/withdraw`): no new downloads;
    /// projects that hold it keep their copy.
    pub fn withdraw(&self, id: &EntryId) -> Result<(), String> {
        self.signed(&Route::Withdraw(id.clone()), None)?;
        let _ = self.sync_private();
        Ok(())
    }

    /// Every row of the account's parts, page by page.
    fn all_rows(&self) -> Result<Vec<PartRow>, String> {
        let mut rows = Vec::new();
        for page in 0..MAX_PAGES {
            let list = self.my_parts_page(Page {
                limit: MAX_LIST_ROWS as u64,
                offset: page * MAX_LIST_ROWS as u64,
            })?;
            let empty = list.rows.is_empty();
            rows.extend(list.rows);
            if empty || rows.len() >= list.total {
                break;
            }
        }
        Ok(rows)
    }

    /// A private version's manifest and bundle, each checked: the manifest
    /// is canonical, its publisher signature verifies and its digest is the
    /// row's; the bundle is the one it names and valid.
    fn private_version(&self, row: &PartRow) -> Result<(Manifest, Bundle), String> {
        let route = Route::Manifest(EntryRef {
            id: row.id.clone(),
            version: row.version,
        });
        let reply = self.signed(&route, None)?;
        let manifest = Manifest::decode(&reply.bytes).map_err(|e| e.to_string())?;
        manifest.verify_publisher().map_err(|e| e.to_string())?;
        if manifest.digest().map_err(|e| e.to_string())? != row.digest {
            return Err(format!(
                "the manifest of {}@{} is not the one listed",
                row.id, row.version
            ));
        }
        let route = Route::Bundle(manifest.content.root);
        let reply = self.signed(&route, None)?;
        let bundle: Bundle = wire::decode_bundle(&reply.bytes).map_err(|e| e.to_string())?;
        manifest.check_content(&bundle).map_err(|e| e.to_string())?;
        validate_bundle(&bundle).map_err(|e| e.to_string())?;
        Ok((manifest, bundle))
    }

    /// Mirror the account's private parts: read their versions from the
    /// registry, check them, build their catalog and keep both in the
    /// mirror's `private/` folder in place of the last ones. Returns how
    /// many versions it holds.
    pub fn sync_private(&self) -> Result<usize, String> {
        let rows: Vec<PartRow> = self
            .all_rows()?
            .into_iter()
            .filter(|r| {
                r.visibility == Visibility::Private
                    && r.gate != GateState::Refused
                    && r.moderation != Some(Moderation::Removed)
            })
            .collect();
        let mut versions = Vec::with_capacity(rows.len());
        for row in &rows {
            versions.push((row, self.private_version(row)?));
        }
        // One shard per library the bundles name (one per registry host).
        let libraries: BTreeSet<LibraryId> = versions.iter().map(|(_, (_, b))| b.library).collect();
        let private = self.mirror.as_ref().map(Mirror::private);
        if let Some(m) = &private {
            m.remove().map_err(|e| e.to_string())?;
        }
        let mut shards = Vec::new();
        let mut infos = Vec::new();
        for library in libraries {
            let mut seen = BTreeSet::new();
            let mut records: Vec<RevisionRecord> = Vec::new();
            let mut entries = Vec::new();
            let mut bundles = Vec::new();
            for (row, (_, bundle)) in versions.iter().filter(|(_, (_, b))| b.library == library) {
                for record in &bundle.records {
                    if seen.insert(content_hash(record).map_err(|e| e.to_string())?) {
                        records.push(record.clone());
                    }
                }
                entries.push(ShardEntry {
                    lineage: bundle.root.lineage,
                    id: row.id.to_string(),
                    review: PRIVATE_REVIEW.into(),
                    glb: None,
                });
                bundles.push(bundle);
            }
            let name = format!("{} (private)", self.host);
            let catalog = source_catalog(library, &name, &records).map_err(|e| e.to_string())?;
            let bytes = serde_json::to_vec(&Shard {
                format: FORMAT,
                catalog,
                entries,
            })
            .map_err(|e| e.to_string())?;
            let hash = bytes_hash(&bytes);
            let shard = match &private {
                Some(m) => {
                    let shard = m.store_shard(&bytes, hash).map_err(|e| e.to_string())?;
                    for bundle in bundles {
                        m.store_bundle(bundle, &shard.catalog)
                            .map_err(|e| e.to_string())?;
                    }
                    shard
                }
                None => mirror::decode_shard(&bytes, hash).map_err(|e| e.to_string())?,
            };
            infos.push(ShardInfo {
                library,
                name,
                sha256: hash,
                entries: shard.entries.len(),
            });
            shards.push(Arc::new(shard));
        }
        if let Some(m) = &private {
            let index = Index {
                format: FORMAT,
                snapshot: PRIVATE_REVIEW.into(),
                shards: infos,
            };
            m.store_index(&index, mirror::now())
                .map_err(|e| e.to_string())?;
        }
        if let Ok(mut held) = self.private.lock() {
            *held = Some(shards);
        }
        Ok(versions.len())
    }

    /// The account's private parts this computer holds: the last ones
    /// mirrored, read back from the mirror after a restart; none when
    /// signed out.
    pub(super) fn private_shards(&self) -> Vec<Arc<Shard>> {
        if self.token().is_none() {
            return Vec::new();
        }
        let Ok(mut held) = self.private.lock() else {
            return Vec::new();
        };
        if let Some(shards) = held.as_ref() {
            return shards.clone();
        }
        let read = self
            .mirror
            .as_ref()
            .map(Mirror::private)
            .and_then(|m| {
                let index = m.index()?.index;
                m.shards(&index, MAX_CATALOG_BYTES).ok()
            })
            .unwrap_or_default()
            .into_iter()
            .map(Arc::new)
            .collect::<Vec<_>>();
        *held = Some(read.clone());
        read
    }

    /// The private shard holding `lineage` of `library`, if any.
    pub(super) fn private_shard(
        &self,
        library: LibraryId,
        lineage: sparksmith_core::ids::SourceLineageId,
    ) -> Option<Arc<Shard>> {
        self.private_shards().into_iter().find(|s| {
            s.catalog.library == library && s.catalog.revisions.iter().any(|r| r.lineage == lineage)
        })
    }

    /// The core's search over the private parts only (the registry's
    /// search never names them).
    pub(super) fn private_search(
        &self,
        text: &str,
        limit: usize,
        offset: usize,
    ) -> Result<sparksmith_automation::session::online::OnlineReport, String> {
        let shards = self.private_shards();
        if shards.is_empty() || offset > 0 {
            return Ok(Default::default());
        }
        super::search_shards(&shards, text, limit, 0)
    }

    /// Forget the private parts here and in the mirror (signing out).
    pub(super) fn forget_private(&self) -> Result<(), String> {
        if let Ok(mut held) = self.private.lock() {
            *held = None;
        }
        if let Some(m) = &self.mirror {
            m.private().remove().map_err(|e| e.to_string())?;
        }
        Ok(())
    }
}
