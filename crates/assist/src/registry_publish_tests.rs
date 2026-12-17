//! Publishing against the fixture registry, which answers the contract's
//! publishing routes from what it was sent: the publisher key made and
//! registered on first use, public and private uploads, the registry's
//! refusals and gate findings in its own words, and the account's private
//! parts mirrored for offline search and placing, then removed on
//! sign-out.
use super::*;
use crate::registry::publish::{KEY_SERVICE, PUBLISHER_NEEDED};
use sparksmith_automation::session::online::{Gate, OnlineSource, Publication};
use sparksmith_core::library::registry::{
    Content, ContentAsset, MANIFEST_FORMAT, Manifest, Signatures, Signed,
};
use sparksmith_hub_contract::account::Account;
use sparksmith_hub_contract::publish::{
    EntryId, EntryKind, EntryVersion, GateFinding, GateState, Moderation, PartList, PartRow,
    Publisher, PublisherRequest, PublisherSlug, Spdx, Submission, Text, Trust, Visibility,
    VisibilityRequest,
};
use sparksmith_hub_contract::sign::{Ed25519Key, Ed25519Signature};

/// The fixture registry's publishing state.
#[derive(Default)]
pub(super) struct Uploads {
    /// The account's publisher: `None` keeps [`account_reply`]'s, `Some(None)`
    /// is an account without one.
    publisher: Option<Option<Publisher>>,
    /// Every version uploaded, with its canonical manifest and bundle.
    parts: Vec<(PartRow, Vec<u8>, Bundle)>,
    /// The next uploads are refused with this status, code and message.
    refuse: Option<(u16, &'static str, &'static str)>,
    /// The gate refuses the next uploads with these findings.
    gate: Vec<(&'static str, &'static str)>,
    /// Requests to `POST /v1/publisher`.
    registrations: usize,
}

impl Registry {
    fn uploads(&self) -> std::sync::MutexGuard<'_, Uploads> {
        self.uploads
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// `GET /v1/account`: the fixture account, with the publisher it was
    /// given.
    pub(super) fn account(&self) -> Account {
        let mut account = account_reply();
        if let Some(publisher) = &self.uploads().publisher {
            account.publisher = publisher.clone().map(Box::new);
        }
        account
    }

    /// `GET /v1/account/shard`: the account's private versions that passed
    /// the gate and were not removed, as one shard of their library.
    fn private_shard(&self) -> Vec<u8> {
        let uploads = self.uploads();
        let private: Vec<&(PartRow, Vec<u8>, Bundle)> = uploads
            .parts
            .iter()
            .filter(|(row, ..)| {
                row.visibility == Visibility::Private
                    && row.gate != GateState::Refused
                    && row.moderation != Some(Moderation::Removed)
            })
            .collect();
        let Some((_, _, first)) = private.first() else {
            drop(uploads);
            return self.account_shard();
        };
        let mut seen = BTreeSet::new();
        let mut records = Vec::new();
        for (.., bundle) in &private {
            for record in &bundle.records {
                let hash = sparksmith_core::library::bundle::content_hash(record);
                if hash.is_ok_and(|h| seen.insert(h)) {
                    records.push(record.clone());
                }
            }
        }
        let entries = private
            .iter()
            .map(|(row, _, bundle)| ShardEntry {
                lineage: bundle.root.lineage,
                id: row.id.to_string(),
                review: "unreviewed".into(),
                glb: None,
                category: None,
                aliases: Vec::new(),
                canonical_slug: None,
                part_class: None,
                aml: Vec::new(),
                completeness: None,
                key_map: std::collections::BTreeMap::new(),
                reference_blocks: Vec::new(),
                advisory: None,
            })
            .collect();
        match source_catalog(first.library, "Fixture registry (private)", &records) {
            Ok(catalog) => json(&Shard {
                format: FORMAT,
                catalog,
                entries,
            }),
            Err(e) => error_body(codes::REQUEST_INVALID, &e.to_string()),
        }
    }

    /// The publishing routes, for a signed-in request; `None` for others.
    pub(super) fn publishing(&self, route: &Route, body: &[u8]) -> Option<Answer> {
        let refusal = |status: u16, code: &str, message: &str| {
            Some((status, vec![], error_body(code, message)))
        };
        let publisher = self.account().publisher.map(|p| *p);
        match route {
            Route::Publisher => {
                let Ok(request) = serde_json::from_slice::<PublisherRequest>(body) else {
                    return refusal(400, codes::REQUEST_INVALID, "not a publisher request");
                };
                let mut uploads = self.uploads();
                uploads.registrations += 1;
                if request.slug.as_str() == "sparksmith" {
                    return refusal(
                        403,
                        codes::PUBLISHER_RESERVED,
                        "That publisher name is reserved. Choose another.",
                    );
                }
                let mut publisher = match publisher {
                    Some(own) if own.slug != request.slug => {
                        return refusal(
                            409,
                            codes::PUBLISHER_FIXED,
                            "Your account already has another publisher name.",
                        );
                    }
                    Some(own) => own,
                    None => Publisher {
                        slug: request.slug,
                        keys: Vec::new(),
                    },
                };
                if let Some(key) = request.key
                    && !publisher.keys.contains(&key)
                {
                    publisher.keys.push(key);
                }
                uploads.publisher = Some(Some(publisher.clone()));
                Some((200, vec![], json(&publisher)))
            }
            Route::Submit => {
                let Ok(submission) = serde_json::from_slice::<Submission<Manifest, Bundle>>(body)
                else {
                    return refusal(400, codes::REQUEST_INVALID, "not a submission");
                };
                let manifest = submission.manifest;
                let Some(publisher) = publisher.filter(|p| p.slug == manifest.id.publisher) else {
                    return refusal(403, codes::PUBLISHER_REQUIRED, "Choose a publisher name.");
                };
                if !publisher.keys.contains(&manifest.signatures.publisher.key)
                    || manifest.verify_publisher().is_err()
                {
                    return refusal(
                        400,
                        codes::SIGNATURE_INVALID,
                        "The signature does not verify.",
                    );
                }
                if manifest.check_content(&submission.bundle).is_err() {
                    return refusal(
                        400,
                        codes::MANIFEST_MISMATCH,
                        "The bundle is not the named one.",
                    );
                }
                let mut uploads = self.uploads();
                if let Some((status, code, message)) = uploads.refuse {
                    return refusal(status, code, message);
                }
                let findings: Vec<GateFinding> = uploads
                    .gate
                    .iter()
                    .filter_map(|(code, message)| {
                        Some(GateFinding {
                            code: Text::new(*code)?,
                            message: Text::new(*message)?,
                        })
                    })
                    .collect();
                let refused = !findings.is_empty();
                let public = submission.visibility == Visibility::Public;
                let (Ok(digest), Ok(bytes)) = (manifest.digest(), manifest.encode()) else {
                    return refusal(400, codes::REQUEST_INVALID, "not canonical");
                };
                let row = PartRow {
                    id: manifest.id.clone(),
                    version: manifest.version,
                    digest,
                    title: Text::new(manifest.title.as_str()).unwrap_or_default(),
                    visibility: submission.visibility,
                    gate: if refused {
                        GateState::Refused
                    } else {
                        GateState::Passed
                    },
                    findings,
                    trust: (public && !refused).then_some(Trust::Community),
                    moderation: None,
                    submitted_at: 1_765_300_000,
                    canonical_slug: None,
                    part_class: None,
                    aml: Vec::new(),
                    completeness: None,
                    key_map: std::collections::BTreeMap::new(),
                    reference_blocks: Vec::new(),
                    advisory: None,
                };
                uploads
                    .parts
                    .insert(0, (row.clone(), bytes, submission.bundle));
                Some((202, vec![], json(&row)))
            }
            Route::MyParts(page) => {
                let uploads = self.uploads();
                let offset = usize::try_from(page.offset).unwrap_or(usize::MAX);
                let limit = usize::try_from(page.limit).unwrap_or(usize::MAX);
                let list = PartList {
                    total: uploads.parts.len(),
                    rows: uploads
                        .parts
                        .iter()
                        .skip(offset)
                        .take(limit)
                        .map(|(row, ..)| row.clone())
                        .collect(),
                };
                Some((200, vec![], json(&list)))
            }
            Route::AccountShard => Some((200, vec![], self.private_shard())),
            Route::Manifest(entry) => {
                let uploads = self.uploads();
                let found = uploads
                    .parts
                    .iter()
                    .find(|(row, ..)| row.id == entry.id && row.version == entry.version);
                match found {
                    Some((_, bytes, _)) => Some((200, vec![], bytes.clone())),
                    None => refusal(404, codes::NOT_FOUND, "no such version"),
                }
            }
            Route::Bundle(root) => {
                let uploads = self.uploads();
                let bundle = uploads
                    .parts
                    .iter()
                    .find(|(.., b)| b.root == *root)
                    .map(|(.., b)| b.clone())?;
                Some((
                    200,
                    vec![],
                    json(&wire::BundleReply {
                        format: FORMAT,
                        bundle,
                    }),
                ))
            }
            Route::PartVisibility(id) => {
                let Ok(request) = serde_json::from_slice::<VisibilityRequest>(body) else {
                    return refusal(400, codes::REQUEST_INVALID, "not a visibility request");
                };
                let mut uploads = self.uploads();
                let rows: Vec<&mut PartRow> = uploads
                    .parts
                    .iter_mut()
                    .map(|(row, ..)| row)
                    .filter(|row| row.id == *id)
                    .collect();
                if rows.is_empty() {
                    return refusal(404, codes::NOT_FOUND, "no such entry");
                }
                if rows.iter().any(|r| r.visibility == Visibility::Public) {
                    return refusal(
                        409,
                        codes::ENTRY_PUBLIC,
                        "A public part stays public. Withdraw it instead.",
                    );
                }
                for row in rows {
                    row.visibility = request.visibility;
                    if request.visibility == Visibility::Public {
                        row.trust = Some(Trust::Community);
                    }
                }
                Some((204, vec![], Vec::new()))
            }
            Route::Withdraw(id) => {
                let mut uploads = self.uploads();
                for (row, ..) in uploads.parts.iter_mut().filter(|(row, ..)| row.id == *id) {
                    row.moderation = Some(Moderation::Withdrawn);
                }
                Some((204, vec![], Vec::new()))
            }
            _ => None,
        }
    }
}

/// The fixture's Part exported to the registry's library under fresh
/// lineages, as a session would for `entry`: the bundle, and its manifest
/// with the publisher signature still to make.
fn publication(
    client: &RegistryClient,
    publisher: &str,
    entry: &str,
    version: &str,
    visibility: Visibility,
) -> std::result::Result<Publication, Box<dyn std::error::Error>> {
    use sparksmith_core::library::bundle::content_hash;
    let library =
        sparksmith_core::catalog::synthetic::project_with_parts(1, &NewBoard::fixture())?.library;
    let part = library.parts.first().ok_or("no Part")?;
    let root = DefinitionRef {
        kind: DefinitionKind::Part,
        id: part.id,
        revision: part.revision,
    };
    // Lineages of their own per entry, as a session derives them.
    let base = 0xc000 + u128::from(bytes_hash(entry.as_bytes()).0[0]) * 0x100;
    let fresh: Vec<SourceLineageId> = (0..64).map(|i| SourceLineageId(base + i)).collect();
    let plan = sparksmith_core::library::import::export(
        &library,
        root,
        client.registry_library()?,
        "parts",
        &fresh,
    )?;
    let bundle = plan.bundle;
    let manifest = Manifest {
        format: MANIFEST_FORMAT,
        id: EntryId::parse(&format!("{publisher}/{entry}")).ok_or("id")?,
        version: EntryVersion::parse(version).ok_or("version")?,
        kind: EntryKind::Part,
        title: Text::new("ExampleCo EX-R0603 resistor").ok_or("title")?,
        summary: Text::default(),
        aliases: Vec::new(),
        manufacturer: None,
        mpn: None,
        content: Content {
            root: bundle.root,
            records: bundle
                .records
                .iter()
                .map(content_hash)
                .collect::<std::result::Result<_, _>>()?,
            assets: bundle
                .assets
                .iter()
                .map(|a| ContentAsset {
                    sha256: a.hash,
                    media_type: a.media_type.clone(),
                    bytes: a.data.as_slice().len() as u64,
                    licence: None,
                })
                .collect(),
        },
        generators: Vec::new(),
        reference_blocks: Vec::new(),
        licence: Spdx::parse("MIT OR Apache-2.0").ok_or("spdx")?,
        derived: None,
        review: None,
        signatures: Signatures {
            publisher: Signed {
                key: Ed25519Key([0; 32]),
                sig: Ed25519Signature([0; 64]),
            },
            registry: None,
        },
    };
    manifest.check_content(&bundle)?;
    Ok(Publication {
        manifest,
        bundle,
        visibility,
    })
}

/// The fixture registry, its URL, the keychain and a client signed in to it.
type SignedIn = (Arc<Registry>, String, Arc<Memory>, RegistryClient);

/// A signed-in client of a fresh fixture registry whose account has no
/// publisher yet, mirroring under `cache`.
fn signed_in(cache: &Path) -> std::result::Result<SignedIn, Box<dyn std::error::Error>> {
    let registry = registry()?;
    registry.uploads().publisher = Some(None);
    let url = serve(registry.clone())?;
    let store = Arc::new(Memory::default());
    store.set(account::SERVICE, &url, TOKEN)?;
    let client = client_with(&url, Some(cache), &store)?;
    Ok((registry, url, store, client))
}

fn slug(text: &str) -> std::result::Result<PublisherSlug, String> {
    PublisherSlug::parse(text).ok_or_else(|| format!("{text} is no slug"))
}

/// The first publish needs a publisher name; with one, a key is made, kept
/// in the keychain (never sent), registered with the name and signs the
/// manifest. A second publish reuses the key without registering again,
/// and another name is refused: it is fixed.
#[test]
fn the_publisher_key_is_made_kept_and_registered_on_first_publish() -> TestResult {
    let dir = tempfile::tempdir()?;
    let (registry, url, store, client) = signed_in(dir.path())?;
    assert_eq!(
        client.publishing(None).err().as_deref(),
        Some(PUBLISHER_NEEDED)
    );
    let maker = slug("maker")?;
    let publishing = client.publishing(Some(&maker))?;
    assert_eq!(publishing.publisher, maker);
    assert_eq!(publishing.library, client.registry_library()?);
    assert_eq!(
        client.publisher_key(&maker)?,
        None,
        "no key before publishing"
    );

    let part = client.publish(publication(
        &client,
        "maker",
        "ex-r0603",
        "1.0.0",
        Visibility::Public,
    )?)?;
    assert_eq!(part.id, "maker/ex-r0603");
    let key = client.publisher_key(&maker)?.ok_or("no key was made")?;
    let kept = store
        .get(KEY_SERVICE, &format!("{url} maker"))?
        .ok_or("the key is not in the keychain")?;
    let registered = registry.account().publisher.ok_or("no publisher")?;
    assert_eq!(registered.slug, maker);
    assert_eq!(registered.keys, vec![key]);
    let uploads = registry.uploads();
    let (row, bytes, _) = uploads.parts.first().ok_or("nothing uploaded")?;
    let manifest = Manifest::decode(bytes)?;
    assert_eq!(manifest.signatures.publisher.key, key);
    manifest.verify_publisher()?;
    assert_eq!(row.digest, manifest.digest()?);
    drop(uploads);
    // The private half never travels.
    let bodies = registry.seen.lock().map(|s| s.clone()).unwrap_or_default();
    assert!(bodies.iter().all(|(line, _)| !line.contains(&kept)));

    client.publish(publication(
        &client,
        "maker",
        "ex-r0603",
        "1.0.1",
        Visibility::Public,
    )?)?;
    assert_eq!(registry.uploads().registrations, 1, "registered once");
    let other = slug("someone-else")?;
    let fixed = client.publishing(Some(&other)).err().unwrap_or_default();
    assert!(fixed.contains("Your publisher name is maker"), "{fixed}");
    Ok(())
}

/// An account that first claimed its handle via handle-only `POST /v1/publisher`
/// (`key: None`, `keys: []`) seamlessly generates and registers its Desktop
/// Ed25519 signing key on its first catalog part publish.
#[test]
fn first_part_publish_after_keyless_handle_claim_registers_signing_key() -> TestResult {
    let dir = tempfile::tempdir()?;
    let (registry, url, _store, client) = signed_in(dir.path())?;
    let maker = slug("maker")?;

    // 1. Claim publisher handle without any signing key (`key: None`).
    let sync_client = crate::project_sync::ProjectSyncClient::new(
        &url,
        crate::model::Secret::new(TOKEN).ok_or("token")?,
    )?;
    let claimed = sync_client.claim_publisher(&maker)?;
    assert_eq!(claimed.slug, maker);
    assert!(
        claimed.keys.is_empty(),
        "handle-only claim should leave keys empty"
    );
    assert_eq!(registry.uploads().registrations, 1);

    // Account now has the publisher handle, with zero keys registered yet.
    let publishing = client.publishing(None)?;
    assert_eq!(publishing.publisher, maker);
    assert_eq!(client.publisher_key(&maker)?, None);

    // 2. First part publish automatically creates & registers the Ed25519 key!
    let part = client.publish(publication(
        &client,
        "maker",
        "ex-r0603",
        "1.0.0",
        Visibility::Public,
    )?)?;
    assert_eq!(part.id, "maker/ex-r0603");
    let key = client
        .publisher_key(&maker)?
        .ok_or("part publish must create a Desktop Ed25519 signing key")?;
    let registered = registry.account().publisher.ok_or("no publisher")?;
    assert_eq!(registered.slug, maker);
    assert_eq!(registered.keys, vec![key]);
    assert_eq!(
        registry.uploads().registrations,
        2,
        "1 handle claim + 1 key registration"
    );
    let uploads = registry.uploads();
    let (_, bytes, _) = uploads.parts.first().ok_or("nothing uploaded")?;
    let manifest = Manifest::decode(bytes)?;
    assert_eq!(manifest.signatures.publisher.key, key);
    manifest.verify_publisher()?;
    Ok(())
}

/// The registry's refusal of a publisher name is shown in its words.
#[test]
fn a_refused_publisher_name_is_shown_in_the_registrys_words() -> TestResult {
    let dir = tempfile::tempdir()?;
    let (_registry, _url, _store, client) = signed_in(dir.path())?;
    let refused = client
        .publish(publication(
            &client,
            "sparksmith",
            "ex-r0603",
            "1.0.0",
            Visibility::Public,
        )?)
        .err();
    assert_eq!(
        refused.as_deref(),
        Some("That publisher name is reserved. Choose another.")
    );
    Ok(())
}

/// A public upload passes the gate as Community; a private one has no
/// trust and is listed as private in "My parts".
#[test]
fn public_and_private_parts_are_published_and_listed() -> TestResult {
    let dir = tempfile::tempdir()?;
    let (_registry, _url, _store, client) = signed_in(dir.path())?;
    client.publishing(Some(&slug("maker")?))?;
    let public = client.publish(publication(
        &client,
        "maker",
        "ex-public",
        "1.0.0",
        Visibility::Public,
    )?)?;
    assert_eq!(public.visibility, Visibility::Public);
    assert_eq!(public.gate, Gate::Passed);
    assert_eq!(public.trust, Some(Trust::Community));
    let private = client.publish(publication(
        &client,
        "maker",
        "ex-private",
        "1.0.0",
        Visibility::Private,
    )?)?;
    assert_eq!(private.visibility, Visibility::Private);
    assert_eq!(private.trust, None);
    let mine = client.my_parts()?;
    assert_eq!(mine.total, 2);
    let words: Vec<(&str, Visibility)> = mine
        .parts
        .iter()
        .map(|r| (r.id.as_str(), r.visibility))
        .collect();
    assert_eq!(
        words,
        vec![
            ("maker/ex-private", Visibility::Private),
            ("maker/ex-public", Visibility::Public),
        ]
    );

    // Private to public is allowed; public stays public, in the registry's
    // words; withdrawing marks it.
    let id = EntryId::parse("maker/ex-private").ok_or("id")?;
    client.set_visibility(&id, Visibility::Public)?;
    let public_id = EntryId::parse("maker/ex-public").ok_or("id")?;
    let stays = client.set_visibility(&public_id, Visibility::Private).err();
    assert_eq!(
        stays.as_deref(),
        Some("A public part stays public. Withdraw it instead.")
    );
    client.withdraw(&public_id)?;
    let mine = client.my_parts()?;
    let withdrawn = mine
        .parts
        .iter()
        .find(|r| r.id == "maker/ex-public")
        .ok_or("gone")?;
    assert_eq!(withdrawn.moderation, Some(Moderation::Withdrawn));
    assert_eq!(mine.offline, None);

    // With the registry down, the list last read, saying so; signed out,
    // none.
    _registry.up.store(false, Ordering::SeqCst);
    let kept = client.my_parts()?;
    assert_eq!(kept.parts, mine.parts);
    assert!(
        kept.offline
            .is_some_and(|o| o.read_at > 0 && !o.reason.is_empty())
    );
    _registry.up.store(true, Ordering::SeqCst);
    client.sign_out()?;
    _registry.up.store(false, Ordering::SeqCst);
    assert!(client.my_parts().is_err(), "signed out, no list is kept");
    Ok(())
}

/// Over the private allowance, the upload is refused with the registry's
/// message saying what to do; the daily gate limit says when to try again.
#[test]
fn a_quota_refusal_is_shown() -> TestResult {
    let dir = tempfile::tempdir()?;
    let (registry, _url, _store, client) = signed_in(dir.path())?;
    client.publishing(Some(&slug("maker")?))?;
    let message =
        "Your plan holds 25 private parts and all are used. Make one public or delete one.";
    registry.uploads().refuse = Some((403, codes::QUOTA_PRIVATE, message));
    let refused = client
        .publish(publication(
            &client,
            "maker",
            "ex-r0603",
            "1.0.0",
            Visibility::Private,
        )?)
        .err();
    assert_eq!(refused.as_deref(), Some(message));
    registry.uploads().refuse = Some((
        429,
        codes::QUOTA_GATE,
        "You have sent 20 parts to the gate today, your plan's limit.",
    ));
    let refused = client
        .publish(publication(
            &client,
            "maker",
            "ex-r0603",
            "1.0.0",
            Visibility::Public,
        )?)
        .err()
        .unwrap_or_default();
    assert!(refused.starts_with("You have sent 20 parts"), "{refused}");
    assert!(registry.uploads().parts.is_empty());
    Ok(())
}

/// The gate's findings come back with the version, in the app's own codes
/// and words.
#[test]
fn gate_findings_are_shown() -> TestResult {
    let dir = tempfile::tempdir()?;
    let (registry, _url, _store, client) = signed_in(dir.path())?;
    client.publishing(Some(&slug("maker")?))?;
    registry.uploads().gate = vec![(
        "library.pad_unmapped",
        "Pad 3 lands no pin and is not a typed no-connect.",
    )];
    let part = client.publish(publication(
        &client,
        "maker",
        "ex-r0603",
        "1.0.0",
        Visibility::Public,
    )?)?;
    assert_eq!(part.gate, Gate::Refused);
    assert_eq!(part.trust, None);
    let finding = part.findings.first().ok_or("no finding")?;
    assert_eq!(finding.code, "library.pad_unmapped");
    assert_eq!(
        finding.message,
        "Pad 3 lands no pin and is not a typed no-connect."
    );
    let listed = client.my_parts()?;
    assert_eq!(listed.parts.first().map(|r| r.gate), Some(Gate::Refused));
    Ok(())
}

/// Signed in, the account's private parts are mirrored: search finds them
/// with the registry down, and their bundle places from the mirror. A new
/// client reads them back from the mirror. Signing out removes them from
/// this computer.
#[test]
fn private_parts_are_mirrored_and_removed_on_sign_out() -> TestResult {
    let dir = tempfile::tempdir()?;
    let (registry, url, store, client) = signed_in(dir.path())?;
    client.publishing(Some(&slug("maker")?))?;
    let publication = publication(&client, "maker", "ex-private", "1.0.0", Visibility::Private)?;
    let root = publication.bundle.root;
    let library = publication.bundle.library;
    client.publish(publication)?;
    assert_eq!(client.sync_private()?, 1);
    assert!(
        registry
            .seen
            .lock()
            .is_ok_and(|seen| seen.iter().any(|(line, _)| line == "GET /v1/account/shard")),
        "the private shard is the registry's"
    );

    registry.up.store(false, Ordering::SeqCst);
    let again = client_with(&url, Some(dir.path()), &store)?;
    let found = again.search("EX-R0603 kind:part", 10, 0)?;
    let row = found
        .results
        .iter()
        .find(|r| r.hit.entry.source_lineage == Some(root.lineage))
        .ok_or("the private part is not found offline")?;
    assert_eq!(row.id, "maker/ex-private");
    assert_eq!(row.review, "unreviewed");
    assert_eq!(row.hit.entry.source, Source::Online(library));
    let bundle = OnlineSource::bundle(&again, library, root.lineage, None)?
        .ok_or("the private part does not place")?;
    assert_eq!(bundle.root, root);
    assert!(again.holds(library));

    registry.up.store(true, Ordering::SeqCst);
    again.sign_out()?;
    let private = Mirror::open(dir.path(), &url)?.private();
    assert!(!private.root().exists(), "the private mirror is removed");
    assert!(!again.holds(library));
    let after = again.search("EX-R0603 kind:part", 10, 0)?;
    assert!(
        after
            .results
            .iter()
            .all(|r| r.hit.entry.source_lineage != Some(root.lineage)),
        "signed out, the private part is not found"
    );
    Ok(())
}

/// Against a real registry, signed in by a person (`SPARKSMITH_REGISTRY_URL`,
/// `SPARKSMITH_PUBLISHER`): the whole publishing path with one private part,
/// removed again at the end. Prints a sign-in code for the person to confirm
/// in the browser; the token and the publisher key live only in this test's
/// memory keychain, and the token is revoked at the end. Also downloads one
/// public part, which needs the sign-in.
/// `cargo test -p sparksmith-assist live_publish -- --ignored --nocapture`.
#[test]
#[ignore = "needs a running registry and a person to confirm the sign-in"]
fn live_publish_round_trip() -> TestResult {
    let url = std::env::var("SPARKSMITH_REGISTRY_URL")?;
    let publisher = std::env::var("SPARKSMITH_PUBLISHER")?;
    let cache = tempfile::tempdir()?;
    let store = Arc::new(Memory::default());
    let client = client_with(&url, Some(cache.path()), &store)?;
    let step = |what: &str, started: Instant| {
        println!("{what} in {:.2} s", started.elapsed().as_secs_f64())
    };

    // 1. Sign in as the app does: a code the person confirms.
    let code = client.start_sign_in(&account::client_name_for("live publish test"))?;
    println!(
        "SIGN-IN CODE {} at {} (valid {} s)",
        code.user_code,
        code.pages.manual(),
        code.expires_in
    );
    let started = Instant::now();
    let account =
        client.wait_for_sign_in(&code, &AtomicBool::new(false), &account::sleep_unless)?;
    step(
        &format!(
            "signed in (publisher {:?}, roles {:?})",
            account.publisher.as_ref().map(|p| p.slug.to_string()),
            account.role
        ),
        started,
    );

    // 2. Download a public part: needs the sign-in.
    let started = Instant::now();
    client.sync()?;
    let row = client
        .search("usb", 1, 0)?
        .results
        .into_iter()
        .next()
        .ok_or("no usb row")?;
    let library = row.hit.entry.source.library().ok_or("no library")?;
    let root = SourceRevision {
        lineage: row.hit.entry.source_lineage.ok_or("no lineage")?,
        revision: row.hit.entry.revision.ok_or("no revision")?,
    };
    let bundle = client.bundle(library, root)?;
    step(
        &format!(
            "downloaded a public part ({} records)",
            bundle.records.len()
        ),
        started,
    );

    // 3. Publish one private part: key made and registered, manifest signed,
    // upload, gate on the server.
    let entry = format!("e2e-test-{}", sparksmith_io::registry_mirror::now());
    let mut publication = publication(&client, &publisher, &entry, "1.0.0", Visibility::Private)?;
    publication.manifest.licence = Spdx::parse("CC0-1.0").ok_or("spdx")?;
    let started = Instant::now();
    let uploaded = client.publish(publication)?;
    step(
        &format!(
            "uploaded {}@{} gate {:?}",
            uploaded.id, uploaded.version, uploaded.gate
        ),
        started,
    );

    // 4. Wait for the gate (it runs in the server's sandbox), via My parts.
    let started = Instant::now();
    let mine = loop {
        let parts = client.my_parts()?;
        let part = parts
            .parts
            .iter()
            .find(|p| p.id == uploaded.id && p.version == uploaded.version)
            .cloned()
            .ok_or("the upload is not in My parts")?;
        if part.gate != Gate::Queued || started.elapsed() > Duration::from_secs(240) {
            break part;
        }
        std::thread::sleep(Duration::from_secs(2));
    };
    step(
        &format!("gate {:?}, findings {:?}", mine.gate, mine.findings),
        started,
    );

    // 5. The private part in the account's own shard, mirrored.
    if mine.gate == Gate::Passed {
        let started = Instant::now();
        let mirrored = client.sync_private()?;
        step(
            &format!("private shard mirrored ({mirrored} parts)"),
            started,
        );
        assert!(
            mirrored >= 1,
            "the passed private part is in the account shard"
        );
    }

    // 6. Remove it (private parts can be deleted), then sign out.
    let token = client.token().ok_or("no token")?;
    let entry_ref = sparksmith_hub_contract::publish::EntryRef {
        id: EntryId::parse(&uploaded.id).ok_or("id")?,
        version: EntryVersion::parse(&uploaded.version).ok_or("version")?,
    };
    let reply = client
        .send(
            Request::Revoke(&token),
            &Route::DeleteVersion(entry_ref),
            client.silence(|n| n.download),
        )
        .map_err(String::from)?;
    println!("deleted: HTTP {}", reply.status);
    assert_eq!(reply.status, 204, "the private version is deleted");
    let left = client.my_parts()?;
    assert!(
        left.parts.iter().all(|p| p.id != uploaded.id),
        "the deleted part is gone from My parts"
    );
    client.sign_out()?;
    println!("signed out; token revoked");
    assert_eq!(mine.gate, Gate::Passed, "the gate passed the part");
    Ok(())
}
