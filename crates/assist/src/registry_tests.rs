//! The registry client against a small registry on a local socket that
//! answers with the core's own search over an original fixture shard:
//! search, the offline mirror, refused bundles and dropped stale replies.
use super::*;
use crate::model::keys::Store;
use crate::model::keys::memory::Memory;
use account::{Account, Known, Poll};
use sparksmith_core::catalog::source_catalog;
use sparksmith_core::ids::{DefinitionKind, DefinitionRef};
use sparksmith_hub_contract::account::{DeviceCodeReply, DeviceTokenReply, Token, read_bearer};
use sparksmith_hub_contract::ai::{SearchAiReply, SearchAiRequest};
use sparksmith_hub_contract::documents::{ShardEntry, ShardInfo};
use sparksmith_hub_contract::hash::bytes_hash;
use sparksmith_hub_contract::limits::MAX_SEARCH_ROWS;
use sparksmith_hub_contract::route::{MEDIA_TYPE, Refused};
use sparksmith_hub_contract::status::codes;
use sparksmith_hub_contract::version::FORMAT;
use std::collections::{BTreeSet, VecDeque};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::sync::atomic::AtomicBool;

type TestResult = std::result::Result<(), Box<dyn std::error::Error>>;

const LIBRARY: LibraryId = LibraryId(0x5eed);

/// The ExampleCo resistor Part's bundle and its shard; the Part's
/// reference carries an attached copy, so the bundle packs one asset.
fn fixture() -> std::result::Result<(Bundle, Shard), Box<dyn std::error::Error>> {
    let mut library =
        sparksmith_core::catalog::synthetic::project_with_parts(1, &NewBoard::fixture())?.library;
    let data = b"An original datasheet of the fixture registry.".to_vec();
    let packed = sparksmith_core::library::bundle::PackedAsset {
        hash: bytes_hash(&data),
        media_type: "application/pdf".into(),
        data: sparksmith_core::library::bundle::AssetBytes::new(data),
    };
    let first = library.parts.first_mut().ok_or("no Part")?;
    let reference = first
        .definition
        .references
        .first_mut()
        .ok_or("the synthetic Part has no reference")?;
    reference.asset = Some(packed.hash);
    library.assets.push(packed);
    let part = library.parts.first().ok_or("no Part")?;
    let root = DefinitionRef {
        kind: DefinitionKind::Part,
        id: part.id,
        revision: part.revision,
    };
    let fresh: Vec<SourceLineageId> = (0..64).map(|i| SourceLineageId(0xa000 + i)).collect();
    let plan = sparksmith_core::library::import::export(
        &library,
        root,
        LIBRARY,
        "Fixture registry",
        &fresh,
    )?;
    let mut catalog = source_catalog(LIBRARY, "Fixture registry", &plan.bundle.records)?;
    for entry in &mut catalog.entries {
        entry.source = Source::Online(LIBRARY);
    }
    let entries = catalog
        .entries
        .iter()
        .filter_map(|e| e.source_lineage)
        .map(|lineage| ShardEntry {
            lineage,
            id: format!("fixture/{lineage}"),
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
    Ok((
        plan.bundle,
        Shard {
            format: FORMAT,
            catalog,
            entries,
        },
    ))
}

/// What the local registry serves, and how.
struct Registry {
    shard: Arc<Shard>,
    shard_bytes: Vec<u8>,
    bundle: Bundle,
    /// Searches answered, by query text.
    searched: Mutex<Vec<String>>,
    tamper: AtomicBool,
    up: AtomicBool,
    /// Requests whose path has this in it are never answered.
    silent: Mutex<String>,
    /// Requests held so, and those of them the client closed.
    held: AtomicU64,
    let_go: AtomicU64,
    /// Every request: method and path, and its `Authorization` header.
    seen: Mutex<Vec<(String, Option<String>)>>,
    /// Bundles need [`TOKEN`] as their bearer (the accounts contract).
    needs_account: AtomicBool,
    /// Bundles answer 429 with `Retry-After: 300`.
    limited: AtomicBool,
    /// Every request answers 401 with a Basic challenge and no body, as a
    /// server behind a password does.
    closed: AtomicBool,
    /// The answers of the next device-token polls, in order; `pending`
    /// once they run out.
    polls: Mutex<VecDeque<&'static str>>,
    /// Request bodies of the device endpoints.
    bodies: Mutex<Vec<serde_json::Value>>,
    /// The tokens it knows: [`TOKEN`] until revoked.
    tokens: Mutex<BTreeSet<String>>,
    /// What it was published (`registry_publish_tests.rs`).
    uploads: Mutex<publish_tests::Uploads>,
}

/// The token the fixture registry issues.
const TOKEN: &str = "ssp_fixturetoken0123456789abcdefghijklmnopqrstu";

/// A reply: status, extra headers and body.
type Answer = (u16, Vec<(&'static str, String)>, Vec<u8>);

fn error_body(code: &str, message: &str) -> Vec<u8> {
    ErrorBody::new(code, message).bytes()
}

fn json(value: &impl serde::Serialize) -> Vec<u8> {
    serde_json::to_vec(value).unwrap_or_default()
}

/// The bundle of `root`, one of `whole`'s records: it and the records it
/// reaches (records are dependencies first), and the assets they name.
fn closure(whole: &Bundle, root: SourceRevision) -> Bundle {
    let mut wanted = BTreeSet::from([root.lineage]);
    let mut records = Vec::new();
    for record in whole.records.iter().rev() {
        if wanted.contains(&record.lineage) {
            wanted.extend(record.links.iter().map(|l| l.lineage));
            records.push(record.clone());
        }
    }
    records.reverse();
    let named: BTreeSet<_> = records.iter().flat_map(|r| r.assets.iter()).collect();
    Bundle {
        root,
        assets: whole
            .assets
            .iter()
            .filter(|a| named.contains(&a.hash))
            .cloned()
            .collect(),
        records,
        ..whole.clone()
    }
}

/// What the fixture registry answers a sign-in code request with.
fn device_code() -> DeviceCodeReply {
    DeviceCodeReply {
        device_code: Token("dev-secret-code".into()),
        user_code: "BCDF-GHJK".into(),
        verification_uri: "https://parts.example/device".into(),
        verification_uri_complete: "https://parts.example/device?code=BCDF-GHJK".into(),
        expires_in: 900,
        interval: 1,
    }
}

/// An approved sign-in of the fixture registry.
fn approved() -> DeviceTokenReply {
    DeviceTokenReply {
        access_token: Token(TOKEN.into()),
        token_type: "bearer".into(),
        token_id: "t1".into(),
        // The whole account, as `GET /v1/account` answers it (contract 1.3).
        account: Account {
            display_name: "Maker".into(),
            ..account_reply()
        },
    }
}

/// `GET /v1/publisher/keys` of the fixture registry: the account's
/// publisher keys, none revoked.
fn publisher_keys(account: &Account) -> sparksmith_hub_contract::publish::PublisherKeys {
    use sparksmith_hub_contract::publish::{PublisherKey, PublisherKeys, Text};
    PublisherKeys {
        keys: account
            .publisher
            .iter()
            .flat_map(|p| p.keys.iter())
            .map(|key| PublisherKey {
                key: *key,
                label: Text::new("Sparksmith on bench"),
                added_at: 1_765_000_000,
                last_used_at: Some(1_765_200_000),
                revoked_at: None,
            })
            .collect(),
    }
}

/// `GET /v1/account/ai` of an account with test credit, after one search
/// with AI and one assistant request.
fn account_ai() -> sparksmith_hub_contract::ai::AccountAi {
    use sparksmith_hub_contract::ai::{AccountAi, AiCredit, AiPrice, AiRequest, AiSearchInfo};
    let request = |at, model: &str, tokens: [u64; 3], cost_neur, purpose: &str| AiRequest {
        at,
        model: Some(model.into()),
        input_tokens: Some(tokens[0]),
        cached_input_tokens: Some(tokens[1]),
        output_tokens: Some(tokens[2]),
        cost_neur,
        purpose: Some(purpose.into()),
        phase: None,
    };
    let price = |model: &str, input: &str, cached_input: &str, output: &str| AiPrice {
        model: model.into(),
        input: input.into(),
        cached_input: cached_input.into(),
        output: output.into(),
    };
    AccountAi {
        balance_neur: 1_991_700_800,
        available_neur: 1_991_700_800,
        month_neur: 8_299_200,
        month_start: 1_764_547_200,
        allowed: true,
        recent: vec![
            request(
                1_765_200_300,
                "zai-org/GLM-5.3",
                [8_200, 6_000, 1_400],
                8_206_800,
                "assistant",
            ),
            request(
                1_765_200_000,
                "zai-org/GLM-5.3-Flash",
                [596, 0, 16],
                92_400,
                "search",
            ),
        ],
        credits: vec![AiCredit {
            at: 1_765_100_000,
            kind: "grant".into(),
            amount_neur: 2_000_000_000,
        }],
        prices: vec![
            price("zai-org/GLM-5.3", "0.882", "0.2212", "3.528"),
            price("zai-org/GLM-5.3-Flash", "0.14", "0.035", "0.56"),
        ],
        search: Some(AiSearchInfo {
            few_results: 1,
            semantic: true,
            included_per_month: Some(100),
            included_remaining: Some(98),
        }),
        by_category: Vec::new(),
    }
}

/// `GET /v1/account` of the fixture registry.
fn account_reply() -> Account {
    use sparksmith_hub_contract::account::{Plan, PlanLimits, Role, Usage};
    use sparksmith_hub_contract::publish::{PlanId, Publisher, PublisherSlug, Text};
    let (key, _) = sparksmith_hub_contract::sign::sign_for_test(PUBLISHER_SEED, b"");
    let plan = PlanId::parse("free")
        .zip(Text::new("Free"))
        .map(|(id, name)| {
            Box::new(Plan {
                id,
                name,
                limits: PlanLimits {
                    private_parts: Some(25),
                    private_projects: Some(1),
                    link: false,
                    storage_bytes: 1 << 30,
                    revision_bytes: 64 << 20,
                    gate_per_day: 20,
                    collab_rooms: 0,
                    collab_editors: 0,
                    collab_guest_links: 0,
                    nl_search_per_month: 0,
                },
            })
        });
    Account {
        id: "a1".into(),
        email: "maker@example.com".into(),
        display_name: String::new(),
        providers: vec!["email".into()],
        role: Role::User,
        plan,
        publisher: PublisherSlug::parse("maker").map(|slug| {
            Box::new(Publisher {
                slug,
                keys: vec![key],
            })
        }),
        usage: Some(Box::new(Usage {
            private_parts: 3,
            private_projects: 1,
            storage_bytes: 52_428_800,
            gate_today: 2,
        })),
    }
}

/// The test publisher's and the test registry's signing seeds.
const PUBLISHER_SEED: [u8; 32] = [7; 32];
const REGISTRY_SEED: [u8; 32] = [9; 32];

impl Registry {
    /// `GET /v1/account/shard` of an account without private versions: the
    /// fixture library's catalog with nothing in it.
    fn account_shard(&self) -> Vec<u8> {
        let catalog = source_catalog(self.shard.catalog.library, &self.shard.catalog.name, &[]);
        catalog.map_or_else(
            |e| error_body(codes::REQUEST_INVALID, &e.to_string()),
            |catalog| {
                json(&Shard {
                    format: FORMAT,
                    catalog,
                    entries: Vec::new(),
                })
            },
        )
    }

    /// The accounts contract's routes, then the catalog's.
    fn respond(&self, method: &str, path: &str, auth: Option<&str>, body: &[u8]) -> Answer {
        if let Ok(mut seen) = self.seen.lock() {
            seen.push((format!("{method} {path}"), auth.map(str::to_owned)));
        }
        if self.closed.load(Ordering::SeqCst) {
            return (
                401,
                vec![("www-authenticate", "Basic realm=\"restricted\"".into())],
                Vec::new(),
            );
        }
        let bearer = auth
            .and_then(read_bearer)
            .is_some_and(|token| self.tokens.lock().is_ok_and(|t| t.contains(token)));
        let route = match Route::parse(method, path) {
            Ok(route) => route,
            Err(Refused::Query(message)) => {
                return (400, vec![], error_body(codes::CATALOG_QUERY, &message));
            }
            Err(Refused::Invalid(message)) => {
                return (400, vec![], error_body(codes::REQUEST_INVALID, &message));
            }
            Err(Refused::NotFound) => {
                return (404, vec![], error_body(codes::NOT_FOUND, "no such thing"));
            }
        };
        let keep = |body: &[u8]| {
            if let Ok(mut b) = self.bodies.lock() {
                b.push(serde_json::from_slice(body).unwrap_or_default());
            }
        };
        if route.auth() == sparksmith_hub_contract::route::Auth::Required && !bearer {
            return (401, vec![], error_body(codes::AUTH_REQUIRED, "Sign in"));
        }
        if route.role().is_some() {
            return (403, vec![], error_body(codes::AUTH_ROLE, "Reviewers only"));
        }
        if let Some(answer) = self.publishing(&route, body) {
            return answer;
        }
        match route {
            Route::AccountShard => return (200, vec![], self.account_shard()),
            Route::PublisherKeys => return (200, vec![], json(&publisher_keys(&self.account()))),
            Route::PublicProjects(_) => {
                let publisher = PublisherSlug::parse("maker");
                let name = sparksmith_hub_contract::publish::EntryName::parse("blinky");
                let title = sparksmith_hub_contract::publish::Text::new("Blinky");
                let rows = match (publisher, name, title) {
                    (Some(publisher), Some(project), Some(title)) => {
                        vec![sparksmith_hub_contract::project::PublicProjectRow {
                            project: sparksmith_hub_contract::project::ProjectRef {
                                publisher,
                                project,
                            },
                            title,
                            revision: sparksmith_hub_contract::project::RevisionInfo {
                                sha256: bytes_hash(b"fixture-project"),
                                parent: None,
                                bytes: 15,
                                uploaded_at: 1_765_200_000,
                                eco: None,
                                e2ee_assets: None,
                                public_fab_zip_sha256: None,
                                fab_compatibility: Vec::new(),
                            },
                            licence: sparksmith_hub_contract::publish::Spdx::parse("CC0-1.0"),
                            download: true,
                            remix_count: 2,
                            updated_at: 1_765_200_000,
                            remix_of: None,
                            featured: false,
                            featured_order: None,
                            description: String::new(),
                            layers: None,
                            part_count: None,
                        }]
                    }
                    _ => Vec::new(),
                };
                let reply = sparksmith_hub_contract::project::PublicProjectsReply {
                    total: rows.len(),
                    rows,
                };
                return (200, vec![], json(&reply));
            }
            Route::SearchNl => {
                let Ok(req) =
                    serde_json::from_slice::<sparksmith_hub_contract::ai::SearchNlRequest>(body)
                else {
                    return (
                        400,
                        vec![],
                        error_body(codes::REQUEST_INVALID, "invalid search/nl body"),
                    );
                };
                let limit = req
                    .limit
                    .and_then(|n| usize::try_from(n).ok())
                    .unwrap_or(10)
                    .min(MAX_SEARCH_ROWS);
                let shards = std::slice::from_ref(&self.shard);
                let report = search_shards(shards, "EX-R0603", limit, 0).unwrap_or_default();
                let reply = sparksmith_hub_contract::ai::SearchNlReply {
                    format: FORMAT,
                    snapshot: "fixture-1".into(),
                    query: "EX-R0603".into(),
                    chips: report.chips,
                    intent: format!("Find parts matching {}", req.text),
                    total: report.total,
                    results: report
                        .results
                        .into_iter()
                        .map(|r| sparksmith_hub_contract::ai::SearchNlRow {
                            hit: r.hit,
                            id: r.id,
                            review: r.review,
                            reasons: vec!["0603 package".into()],
                            snippet: req
                                .include_snippets
                                .then(|| "10 kΩ thick-film chip resistor".into()),
                        })
                        .collect(),
                    fell_back: false,
                    cached: false,
                    cost_neur: 0,
                    balance_neur: Some(1_991_700_800),
                    took_us: 12,
                };
                return (200, vec![], json(&reply));
            }
            Route::MyProjects(_) => {
                let list = sparksmith_hub_contract::project::ProjectList {
                    total: 0,
                    rows: Vec::new(),
                };
                return (200, vec![], json(&list));
            }
            Route::DeviceCode => {
                keep(body);
                return (200, vec![], json(&device_code()));
            }
            Route::DeviceToken => {
                keep(body);
                let next = self
                    .polls
                    .lock()
                    .ok()
                    .and_then(|mut p| p.pop_front())
                    .unwrap_or("pending");
                if next == "approve" {
                    return (200, vec![], json(&approved()));
                }
                return (400, vec![], error_body(&format!("device.{next}"), next));
            }
            Route::Account if bearer => return (200, vec![], json(&self.account())),
            Route::Revoke if bearer => {
                if let (Ok(mut tokens), Some(token)) =
                    (self.tokens.lock(), auth.and_then(read_bearer))
                {
                    tokens.remove(token);
                }
                return (204, vec![], Vec::new());
            }
            Route::Account | Route::Revoke => {
                return (401, vec![], error_body(codes::AUTH_REQUIRED, "Sign in"));
            }
            Route::Bundle(_) => {
                if self.limited.load(Ordering::SeqCst) {
                    let mut refusal = ErrorBody::new(codes::RATE_LIMITED, "Too many");
                    refusal.retry_after = Some(300);
                    return (429, vec![("retry-after", "300".into())], refusal.bytes());
                }
                if self.needs_account.load(Ordering::SeqCst) && !bearer {
                    return (
                        401,
                        vec![("www-authenticate", "Bearer".into())],
                        error_body(codes::AUTH_REQUIRED, "Sign in to download parts."),
                    );
                }
            }
            _ => {}
        }
        let (status, body) = self.answer(&route);
        (status, vec![], body)
    }

    fn answer(&self, route: &Route) -> (u16, Vec<u8>) {
        let hash = bytes_hash(&self.shard_bytes);
        match route {
            Route::Index => {
                let index = RegistryIndex {
                    format: FORMAT,
                    snapshot: "fixture-1".into(),
                    shards: vec![ShardInfo {
                        library: LIBRARY,
                        name: self.shard.catalog.name.clone(),
                        sha256: hash,
                        entries: self.shard.catalog.entries.len(),
                    }],
                };
                (200, json(&index))
            }
            Route::Shard(asked) if *asked == hash => (200, self.shard_bytes.clone()),
            Route::Search(query) => {
                let text = query.text.clone();
                if let Ok(mut s) = self.searched.lock() {
                    s.push(text.clone());
                }
                let limit = usize::try_from(query.limit).unwrap_or(MAX_SEARCH_ROWS);
                let offset = usize::try_from(query.offset).unwrap_or(usize::MAX);
                let shards = std::slice::from_ref(&self.shard);
                match search_shards(shards, &text, limit.min(MAX_SEARCH_ROWS), offset) {
                    Ok(report) => {
                        let reply = wire::SearchReply {
                            format: FORMAT,
                            snapshot: "fixture-1".into(),
                            query: text,
                            chips: report.chips,
                            total: report.total,
                            offset: query.offset,
                            hidden: Vec::new(),
                            results: report
                                .results
                                .into_iter()
                                .map(|r| wire::SearchRow {
                                    hit: r.hit,
                                    id: r.id,
                                    review: r.review,
                                })
                                .collect(),
                            took_us: 7,
                        };
                        (200, json(&reply))
                    }
                    Err(message) => (400, error_body(codes::CATALOG_QUERY, &message)),
                }
            }
            Route::Bundle(root)
                if self
                    .bundle
                    .records
                    .iter()
                    .any(|r| r.lineage == root.lineage && r.revision == root.revision) =>
            {
                let mut bundle = closure(&self.bundle, *root);
                if self.tamper.load(Ordering::SeqCst)
                    && let Some(record) = bundle.records.last_mut()
                {
                    record.meta.description.push_str(" (changed on the way)");
                }
                (
                    200,
                    json(&wire::BundleReply {
                        format: FORMAT,
                        bundle,
                    }),
                )
            }
            _ => (404, error_body(codes::NOT_FOUND, "no such thing")),
        }
    }
}

/// A second token the fixture registry knows, for the conformance test to
/// revoke.
const SPEND: &str = "ssp_fixturespend0123456789abcdefghijklmnopqrst";

/// The publishing, project and report vectors, and what `cases.json` says
/// of them.
struct Publishing {
    files: Vec<(&'static str, Vec<u8>)>,
    routes: Vec<Route>,
    refused: Vec<(String, String)>,
    digest: sparksmith_core::ids::ContentHash,
    publisher_key: sparksmith_hub_contract::sign::Ed25519Key,
    registry_key: sparksmith_hub_contract::sign::Ed25519Key,
}

/// The fixture's Part as the test publisher submits it and as the test
/// registry countersigns it, and the documents around it.
fn publishing_vectors(
    registry: &Registry,
) -> std::result::Result<Publishing, Box<dyn std::error::Error>> {
    use sparksmith_core::library::bundle::content_hash;
    use sparksmith_core::library::registry::{
        Content, ContentAsset, Derived, MANIFEST_FORMAT, Manifest, ManifestReview, Signatures,
        Signed,
    };
    use sparksmith_hub_contract::legal::{
        AccountExport, ConnectedApp, DataReport, EXPORT_FORMAT, ExportedProject, Notice, PartFiles,
        ReportReceipt, Reported,
    };
    use sparksmith_hub_contract::project::{
        BOM_FORMAT, Bom, BomLine, BomValue, OwnerRevision, Previews, ProjectList, ProjectRef,
        ProjectRow, ProjectUpload, RemixOf, Remixes, RevisionInfo, RevisionList, ShareFile,
        SharePage,
    };
    use sparksmith_hub_contract::publish::{
        EntryId, EntryKind, EntryName, EntryRef, EntryVersion, GateState, ModerationAction,
        ModerationRequest, Page, PartList, PartRow, PublisherRequest, PublisherSlug,
        ReviewDecision, ReviewRequest, Spdx, Submission, Text, Trust, Visibility,
        VisibilityRequest,
    };
    use sparksmith_hub_contract::sign::{Ed25519Key, Ed25519Signature, sign_for_test};
    fn text<const N: usize>(s: &str) -> std::result::Result<Text<N>, String> {
        Text::new(s).ok_or_else(|| format!("{s} is too long"))
    }
    let bundle = closure(&registry.bundle, registry.bundle.root);
    let id = EntryId::parse("maker/ex-r0603").ok_or("id")?;
    let version = EntryVersion::parse("1.0.0").ok_or("version")?;
    let mut manifest = Manifest {
        format: MANIFEST_FORMAT,
        id: id.clone(),
        version,
        kind: EntryKind::Part,
        title: text("ExampleCo EX-R0603 resistor")?,
        summary: text("A 0603 chip resistor of the fixture registry.")?,
        aliases: vec![text("EX-R0603")?],
        manufacturer: Some(text("ExampleCo")?),
        mpn: Some(text("EX-R0603")?),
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
                    licence: Spdx::parse("CC-BY-4.0"),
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
    let (publisher_key, sig) = sign_for_test(PUBLISHER_SEED, &manifest.publisher_message()?);
    manifest.signatures.publisher = Signed {
        key: publisher_key,
        sig,
    };
    manifest.check_content(&bundle)?;
    let submitted = manifest.clone();
    let digest = manifest.digest()?;
    manifest.derived = Some(Derived {
        glb: Some(bytes_hash(b"the fixture's model")),
        ..Derived::default()
    });
    manifest.review = Some(ManifestReview {
        trust: Trust::Community,
        at: 1_765_100_000,
    });
    let (registry_key, sig) = sign_for_test(REGISTRY_SEED, &manifest.registry_message()?);
    manifest.signatures.registry = Some(Signed {
        key: registry_key,
        sig,
    });
    manifest.verify_registry(&[registry_key])?;

    let row = PartRow {
        id: id.clone(),
        version,
        digest,
        title: text("ExampleCo EX-R0603 resistor")?,
        visibility: Visibility::Public,
        gate: GateState::Passed,
        findings: Vec::new(),
        trust: Some(Trust::Community),
        moderation: None,
        submitted_at: 1_765_000_000,
        canonical_slug: None,
        part_class: None,
        aml: Vec::new(),
        completeness: None,
        key_map: std::collections::BTreeMap::new(),
        reference_blocks: Vec::new(),
        advisory: None,
    };
    let project = ProjectRef {
        publisher: PublisherSlug::parse("maker").ok_or("slug")?,
        project: EntryName::parse("blinky").ok_or("name")?,
    };
    let file = b"an original .sparksmith file of the fixture".to_vec();
    let remix_of = RemixOf {
        project: ProjectRef {
            publisher: PublisherSlug::parse("someone-else").ok_or("slug")?,
            project: EntryName::parse("blinky-base").ok_or("name")?,
        },
        revision: bytes_hash(b"the original's revision"),
    };
    let first = RevisionInfo {
        sha256: bytes_hash(b"the parent revision"),
        parent: None,
        bytes: 40,
        uploaded_at: 1_765_000_000,
        eco: None,
        e2ee_assets: None,
        public_fab_zip_sha256: None,
        fab_compatibility: Vec::new(),
    };
    let sample_fab_compat = vec![
        sparksmith_hub_contract::fab_order::FabCompatibilityEntry {
            provider: "aisler".into(),
            profile_id: "aisler-2-layer".into(),
            profile_name: "AISLER 2-layer".into(),
            compatible: true,
            readback_verified: true,
            failure_count: 0,
            failure_summaries: Vec::new(),
        },
        sparksmith_hub_contract::fab_order::FabCompatibilityEntry {
            provider: "oshpark".into(),
            profile_id: String::new(),
            profile_name: String::new(),
            compatible: false,
            readback_verified: false,
            failure_count: 1,
            failure_summaries: vec![
                sparksmith_hub_contract::publish::Text::new(
                    "Fabricator 'oshpark' does not have a matching 6-layer profile.",
                )
                .ok_or("summary")?,
            ],
        },
    ];
    let latest = RevisionInfo {
        sha256: bytes_hash(&file),
        parent: Some(first.sha256),
        bytes: file.len() as u64,
        uploaded_at: 1_765_200_000,
        eco: None,
        e2ee_assets: None,
        public_fab_zip_sha256: None,
        fab_compatibility: sample_fab_compat.clone(),
    };
    let owned = |revision: &RevisionInfo| -> std::result::Result<OwnerRevision, String> {
        Ok(OwnerRevision {
            revision: revision.clone(),
            machine: text("bench")?,
        })
    };
    let bom = Bom {
        format: BOM_FORMAT,
        lines: vec![BomLine {
            designators: vec![text("R1")?, text("R2")?],
            quantity: 2,
            manufacturer: Some(text("ExampleCo")?),
            mpn: Some(text("EX-R0603")?),
            values: vec![BomValue {
                label: text("Resistance")?,
                text: text("10 kΩ")?,
            }],
            part: Some(EntryRef {
                id: id.clone(),
                version,
            }),
            purchasing_key: None,
            fitted: true,
        }],
    };
    let licence = Spdx::parse("CC-BY-4.0");
    let upload = ProjectUpload {
        parent: Some(first.sha256),
        machine: text("bench")?,
        visibility: Some(Visibility::Public),
        licence: licence.clone(),
        download: Some(true),
        file: sparksmith_hub_contract::hash::base64_encode(&file),
        previews: Previews {
            model: sparksmith_hub_contract::hash::base64_encode(b"glTF"),
            top: sparksmith_hub_contract::hash::base64_encode(b"\x89PNG top"),
            bottom: sparksmith_hub_contract::hash::base64_encode(b"\x89PNG bottom"),
            bom: bom.clone(),
        },
        remix_of: Some(remix_of.clone()),
        eco: None,
        e2ee_assets: None,
        encrypted_bom_b64: None,
        fab_zip: None,
        public_fab_zip_sha256: None,
        fab_compatibility: sample_fab_compat,
    };
    let history = vec![owned(&latest)?, owned(&first)?];
    let notice = Notice {
        reported: Reported::Part {
            id: id.clone(),
            version: Some(version),
        },
        reason: text("The symbol copies a drawing from a book I hold the rights to.")?,
        reporter_name: text("A. Reporter")?,
        reporter_email: text("reporter@example.com")?,
        good_faith: true,
    };
    let data_report = DataReport {
        part: EntryRef {
            id: id.clone(),
            version,
        },
        reason: text("Pin 2 is not the datasheet's pin 2 (page 3).")?,
    };
    let page = Page::default();
    let no_credit = ErrorBody::new(
        codes::AI_NO_CREDIT,
        "There is no AI credit on your account. AI through your Sparksmith account is paid ahead in euros and stops at zero; your own key or a local model in the app still works.",
    );
    let removed = ErrorBody::new(codes::CONTENT_REMOVED, "Removed for legal reasons.");
    let private = ErrorBody::new(
        codes::QUOTA_PRIVATE,
        "Your plan holds 25 private parts and all are used. Make one public or delete one.",
    );
    let files = vec![
        ("manifest.json", manifest.encode()?),
        (
            "submission.json",
            json(&Submission {
                manifest: submitted,
                bundle,
                visibility: Visibility::Public,
            }),
        ),
        (
            "publisher-request.json",
            json(&PublisherRequest {
                slug: project.publisher.clone(),
                key: Some(publisher_key),
            }),
        ),
        (
            "part-list.json",
            json(&PartList {
                total: 1,
                rows: vec![row.clone()],
            }),
        ),
        (
            "visibility-request.json",
            json(&VisibilityRequest {
                visibility: Visibility::Private,
            }),
        ),
        (
            "review-request.json",
            json(&ReviewRequest {
                decision: ReviewDecision::Promote,
                reason: text("Every pin matches the datasheet's table on page 3.")?,
            }),
        ),
        (
            "moderation-request.json",
            json(&ModerationRequest {
                action: ModerationAction::Remove,
                reason: text("A court order names this entry.")?,
            }),
        ),
        ("project-upload.json", json(&upload)),
        (
            "revisions.json",
            json(&RevisionList {
                total: 2,
                revisions: history.clone(),
            }),
        ),
        (
            "projects.json",
            json(&ProjectList {
                total: 1,
                rows: vec![ProjectRow {
                    project: project.clone(),
                    visibility: Visibility::Public,
                    latest: owned(&latest)?,
                    revisions: 2,
                    org_slug: None,
                    e2ee: None,
                }],
            }),
        ),
        (
            "share.json",
            json(&SharePage {
                project: project.clone(),
                board: sparksmith_hub_contract::ids::BoardSlug::main(),
                title: text("Blinky")?,
                revision: latest.clone(),
                licence: licence.clone(),
                download: true,
                bom,
                remix_of: Some(remix_of.clone()),
                remixes: Remixes {
                    total: 2,
                    public: vec![ProjectRef {
                        publisher: PublisherSlug::parse("another-maker").ok_or("slug")?,
                        project: EntryName::parse("blinky-remix").ok_or("name")?,
                    }],
                },
                e2ee: None,
                fab_zip_bytes: None,
                fab_order_links: Vec::new(),
            }),
        ),
        (
            "fab-providers.json",
            json(&sparksmith_hub_contract::fab_order::FabProvidersManifest::builtin_defaults()),
        ),
        ("notice.json", json(&notice)),
        ("data-report.json", json(&data_report)),
        (
            "receipt.json",
            json(&ReportReceipt {
                id: text("r-0001")?,
                received_at: 1_765_300_000,
            }),
        ),
        (
            "export.json",
            json(&AccountExport {
                format: EXPORT_FORMAT,
                account: account_reply(),
                parts: vec![row],
                projects: vec![ExportedProject {
                    project: project.clone(),
                    visibility: Visibility::Public,
                    revisions: history,
                }],
                notices: Vec::new(),
                data_reports: vec![data_report],
                publisher_keys: publisher_keys(&account_reply()).keys,
                apps: vec![ConnectedApp {
                    name: text("Sparksmith on bench")?,
                    created_at: 1_765_000_000,
                    last_used_at: Some(1_765_200_000),
                }],
                part_files: vec![PartFiles {
                    part: EntryRef {
                        id: id.clone(),
                        version,
                    },
                    manifest: Route::Manifest(EntryRef {
                        id: id.clone(),
                        version,
                    })
                    .target(),
                    bundle: Some(Route::Bundle(registry.bundle.root).target()),
                }],
            }),
        ),
        (
            "publisher-keys.json",
            json(&publisher_keys(&account_reply())),
        ),
        ("removed.json", removed.bytes()),
        ("private-allowance.json", private.bytes()),
        ("account-shard.json", registry.account_shard()),
        ("account-ai.json", json(&account_ai())),
        (
            "search-ai-request.json",
            json(&SearchAiRequest {
                text: "a 10k resistor in 0603".into(),
            }),
        ),
        (
            "search-ai.json",
            json(&SearchAiReply {
                needed: true,
                query: "resistor pkg:0603 res:10k".into(),
                chips: vec![
                    "“resistor”".into(),
                    "package 0603".into(),
                    "resistance 10 kΩ".into(),
                ],
                fell_back: false,
                cached: false,
                cost_neur: 92_400,
                balance_neur: Some(1_999_907_600),
            }),
        ),
        ("no-credit.json", no_credit.bytes()),
        (
            "public-projects.json",
            json(&sparksmith_hub_contract::project::PublicProjectsReply {
                total: 1,
                rows: vec![sparksmith_hub_contract::project::PublicProjectRow {
                    project: project.clone(),
                    title: text("Blinky")?,
                    revision: latest.clone(),
                    licence,
                    download: true,
                    remix_count: 2,
                    updated_at: latest.uploaded_at,
                    remix_of: Some(remix_of),
                    featured: false,
                    featured_order: None,
                    description: String::new(),
                    layers: None,
                    part_count: None,
                }],
            }),
        ),
        (
            "search-nl-request.json",
            json(&sparksmith_hub_contract::ai::SearchNlRequest {
                text: "a 10k 0603 resistor".into(),
                limit: Some(10),
                category: Some("resistors".into()),
                include_snippets: true,
            }),
        ),
        ("search-nl.json", {
            let shards = std::slice::from_ref(&registry.shard);
            let report = search_shards(shards, "EX-R0603", 2, 0).unwrap_or_default();
            json(&sparksmith_hub_contract::ai::SearchNlReply {
                format: FORMAT,
                snapshot: "fixture-1".into(),
                query: "resistor pkg:0603 res:10k".into(),
                chips: vec!["“resistor”".into(), "package 0603".into()],
                intent: "10 kΩ 0603 surface-mount resistor".into(),
                total: report.total,
                results: report
                    .results
                    .into_iter()
                    .map(|r| sparksmith_hub_contract::ai::SearchNlRow {
                        hit: r.hit,
                        id: r.id,
                        review: r.review,
                        reasons: vec!["0603 package".into()],
                        snippet: Some("10 kΩ thick-film chip resistor".into()),
                    })
                    .collect(),
                fell_back: false,
                cached: false,
                cost_neur: 0,
                balance_neur: Some(1_991_700_800),
                took_us: 42,
            })
        }),
        (
            "collab-join-request.json",
            json(&sparksmith_hub_contract::collab::CollabJoinRequest {
                base_revision: Some(latest.sha256),
                invite_token: None,
                client_name: "Sparksmith on bench".into(),
                room_id: None,
            }),
        ),
        (
            "collab-join.json",
            json(&sparksmith_hub_contract::collab::CollabJoinReply {
                room_id: "room-blinky-1".into(),
                project: project.clone(),
                board: sparksmith_hub_contract::ids::BoardSlug::main(),
                role: sparksmith_hub_contract::collab::CollabRole::Owner,
                base_revision: latest.sha256,
                seq: 4,
                replay_from_seq: 0,
                journal_min_seq: 1,
                id_lease: Some(sparksmith_hub_contract::collab::IdLease {
                    start: 1000,
                    end: 2000,
                }),
                session_id: "sess-1".into(),
                ws_token: Some(Token("ws-secret-token".into())),
                participants: vec![sparksmith_hub_contract::collab::CollabPresence {
                    session_id: "sess-1".into(),
                    display_name: "Maker".into(),
                    role: sparksmith_hub_contract::collab::CollabRole::Owner,
                    workspace: Some("layout".into()),
                    cursor_nm: Some([12_500_000, -4_000_000]),
                    selection: vec!["R1".into()],
                    updated_at: 1_765_200_100,
                    e2ee_epoch: None,
                    ciphertext_b64: None,
                }],
                max_editors: 4,
            }),
        ),
        (
            "collab-op.json",
            json(&sparksmith_hub_contract::collab::CollabOpEnvelope {
                room_id: "room-blinky-1".into(),
                seq: 5,
                client_op_id: "op-1".into(),
                actor: "sess-1".into(),
                base_revision: latest.sha256,
                sent_at: 1_765_200_105,
                payload: serde_json::json!({"kind": "move", "id": "R1", "dx_nm": 1_000_000}),
                e2ee_epoch: None,
                ciphertext_b64: None,
            }),
        ),
        (
            "collab-presence.json",
            json(&sparksmith_hub_contract::collab::CollabPresence {
                session_id: "sess-1".into(),
                display_name: "Maker".into(),
                role: sparksmith_hub_contract::collab::CollabRole::Owner,
                workspace: Some("layout".into()),
                cursor_nm: Some([12_500_000, -4_000_000]),
                selection: vec!["R1".into()],
                updated_at: 1_765_200_100,
                e2ee_epoch: None,
                ciphertext_b64: None,
            }),
        ),
        (
            "workspace-summary.json",
            json(&sparksmith_hub_contract::review::WorkspaceSummary {
                project: project.clone(),
                visibility: Visibility::Private,
                licence: Some(Spdx::parse("MIT").ok_or("licence")?),
                role: sparksmith_hub_contract::review::WorkspaceRole::Owner,
                board: Some(sparksmith_hub_contract::ids::BoardSlug::main()),
                latest: Some(owned(&RevisionInfo {
                    fab_compatibility: Vec::new(),
                    ..latest.clone()
                })?),
                revisions: 4,
                open_notes: 2,
                total_notes: 5,
                docs: 1,
                latest_reviews: sparksmith_hub_contract::review::WorkspaceReviewCounts {
                    approved: 1,
                    changes_requested: 0,
                },
                project_reviews: None,
            }),
        ),
        (
            "project-note.json",
            json(&sparksmith_hub_contract::review::ProjectNote {
                id: 1,
                board: None,
                revision_sha: Some(latest.sha256),
                assembly_rev: None,
                view: sparksmith_hub_contract::review::NoteView::Layout,
                x_nm: Some(12_500_000),
                y_nm: Some(-4_200_000),
                layer: Some("F.Cu".into()),
                refdes: Some("U1".into()),
                node_key: None,
                local_pos_mm: None,
                normal_dir: None,
                discipline: Some(sparksmith_hub_contract::review::ReviewDiscipline::Ee),
                severity: Some(sparksmith_hub_contract::review::NoteSeverity::Blocking),
                status: sparksmith_hub_contract::review::NoteStatus::Open,
                author_email: "alice@company-b.com".into(),
                body: "Move U1 decoupling cap C4 closer to pin 3.".into(),
                created_at: 1_765_200_100,
                updated_at: 1_765_200_100,
                resolved_at: None,
                replies: vec![sparksmith_hub_contract::review::NoteReply {
                    id: 1,
                    author_email: "bob@acme.com".into(),
                    body: "Moved C4 within 1.2 mm of pin 3.".into(),
                    created_at: 1_765_200_200,
                }],
            }),
        ),
        (
            "revision-review.json",
            json(&sparksmith_hub_contract::review::ProjectReview {
                id: 1,
                board: None,
                revision_sha: Some(latest.sha256),
                assembly_rev: None,
                reviewer_email: "alice@company-b.com".into(),
                discipline: sparksmith_hub_contract::review::ReviewDiscipline::Ee,
                decision: sparksmith_hub_contract::review::ReviewDecision::Approved,
                summary: "Power tree and 90-ohm USB pair verified.".into(),
                created_at: 1_765_200_300,
            }),
        ),
        (
            "research-doc.json",
            json(&sparksmith_hub_contract::review::ResearchDoc {
                id: 1,
                slug: "power-tree".into(),
                title: "Power Tree Bring-Up".into(),
                body_md: "# Power Tree\n\nAll rails nominal.\n".into(),
                author_email: "bob@acme.com".into(),
                version: 0,
                created_at: 1_765_200_100,
                updated_at: 1_765_200_400,
                assets: vec![sparksmith_hub_contract::review::DocAsset {
                    id: 7,
                    hash: latest.sha256,
                    filename: "report.pdf".into(),
                    content_type: "application/pdf".into(),
                    bytes: 4096,
                    created_at: 1_765_200_400,
                }],
            }),
        ),
        (
            "org-detail.json",
            json(&sparksmith_hub_contract::org::OrgDetailReply {
                org: sparksmith_hub_contract::org::OrgSummary {
                    id: 1,
                    slug: "acme-hw".into(),
                    name: "Acme Hardware".into(),
                    role: sparksmith_hub_contract::review::WorkspaceRole::Owner,
                    seats: 3,
                    editor_seats_limit: 9,
                    editor_seats_used: 2,
                    project_count: 1,
                    member_count: 2,
                    created_at: 1_765_100_000,
                    require_e2ee: false,
                },
                members: vec![sparksmith_hub_contract::org::MemberRow {
                    id: 1,
                    email: "alice@company-b.com".into(),
                    account_id: Some("acct_1".into()),
                    display_name: Some("Alice".into()),
                    role: sparksmith_hub_contract::review::WorkspaceRole::Reviewer,
                    created_at: 1_765_100_100,
                    accepted_at: Some(1_765_100_200),
                }],
                projects: vec![sparksmith_hub_contract::project::ProjectSummary {
                    project: project.clone(),
                    title: "Blinky".into(),
                    description: "Flight controller and ESC assembly.".into(),
                    visibility: Visibility::Private,
                    licence: None,
                    org_slug: sparksmith_hub_contract::org::OrgSlug::parse("acme-hw"),
                    board_count: 2,
                    doc_count: 1,
                    member_count: 2,
                    open_notes: 1,
                    latest_assembly: None,
                    updated_at: 1_765_200_500,
                }],
            }),
        ),
        (
            "project-detail.json",
            json(&sparksmith_hub_contract::project::ProjectDetail {
                project: project.clone(),
                title: "Blinky".into(),
                description: "Flight controller and ESC assembly.".into(),
                visibility: Visibility::Private,
                licence: None,
                org_slug: sparksmith_hub_contract::org::OrgSlug::parse("acme-hw"),
                role: sparksmith_hub_contract::review::WorkspaceRole::Owner,
                boards: vec![sparksmith_hub_contract::project::BoardSummary {
                    board: sparksmith_hub_contract::ids::BoardSlug::main(),
                    title: "Main Controller".into(),
                    role: "Main Controller".into(),
                    substrate: sparksmith_hub_contract::assembly::BoardSubstrateKind::Rigid,
                    quantity_per_unit: 1,
                    latest_sha256: Some(latest.sha256),
                    latest_uploaded_at: Some(1_765_200_000),
                    revisions: 1,
                    open_notes: 1,
                    approved_reviews: 1,
                    latest_reviews: None,
                }],
                latest_assembly: Some(sparksmith_hub_contract::assembly::AssemblySummary {
                    rev: 1,
                    preview_glb_sha256: latest.sha256,
                    pcb_count: 1,
                    mechanical_count: 1,
                    erc_errors: 0,
                    created_at: 1_765_200_400,
                    author_email: Some("bob@acme.com".into()),
                    e2ee: None,
                }),
                members: vec![sparksmith_hub_contract::org::MemberRow {
                    id: 1,
                    email: "alice@company-b.com".into(),
                    account_id: Some("acct_1".into()),
                    display_name: Some("Alice".into()),
                    role: sparksmith_hub_contract::review::WorkspaceRole::Reviewer,
                    created_at: 1_765_100_100,
                    accepted_at: Some(1_765_100_200),
                }],
                docs: vec![sparksmith_hub_contract::review::ResearchDocSummary {
                    id: 1,
                    slug: "power-tree".into(),
                    title: "Power Tree Bring-Up".into(),
                    author_email: "bob@acme.com".into(),
                    created_at: 1_765_200_100,
                    updated_at: 1_765_200_400,
                    asset_count: 1,
                }],
                e2ee_enabled: false,
                ai_mode: Some(sparksmith_hub_contract::ai::AiPrivacyMode::EuSovereign),
                open_notes: 1,
                review_counts: sparksmith_hub_contract::review::WorkspaceReviewCounts {
                    approved: 1,
                    changes_requested: 0,
                },
                updated_at: 1_765_200_500,
            }),
        ),
        (
            "assembly-snapshot.json",
            json(&sparksmith_hub_contract::assembly::AssemblySnapshotReply {
                rev: 1,
                assembly_manifest: serde_json::json!({"format": 1, "name": "blinky-asm"}),
                child_pins: vec![
                    sparksmith_hub_contract::assembly::AssemblyPin::Pcb {
                        id: "ctrl".into(),
                        board: sparksmith_hub_contract::ids::BoardSlug::main(),
                        revision_sha256: latest.sha256,
                        substrate: sparksmith_hub_contract::assembly::BoardSubstrateKind::Rigid,
                        transform_mm_deg: [0.0; 6],
                        quantity_per_unit: None,
                        role: None,
                    },
                    sparksmith_hub_contract::assembly::AssemblyPin::Mechanical {
                        id: "shell-top".into(),
                        filename: "shell-top.solidcraft".into(),
                        format: sparksmith_hub_contract::assembly::MechanicalFormat::Solidcraft,
                        blob_sha256: latest.sha256,
                        transform_mm_deg: [0.0, 0.0, 12.5, 0.0, 0.0, 0.0],
                        default_opacity: 0.35,
                    },
                ],
                preview_glb_sha256: latest.sha256,
                erc_report: None,
                unified_bom: None,
                net_index: None,
                e2ee: None,
                created_at: 1_765_200_400,
                author_email: Some("bob@acme.com".into()),
            }),
        ),
        (
            "rolled-up-bom.json",
            json(&sparksmith_hub_contract::project::RolledUpBom {
                project: "maker/blinky".into(),
                assembly_rev: Some(1),
                boards_included: 2,
                unique_lines: 1,
                total_fitted_parts: 6,
                lines: vec![sparksmith_hub_contract::project::RolledUpBomLine {
                    key: "passives/r-10k-0402".into(),
                    part: Some("passives/r-10k-0402".into()),
                    summary: "10k 1% 0402".into(),
                    fitted: true,
                    total_quantity: 6,
                    boards: vec![sparksmith_hub_contract::project::RolledUpBomBoard {
                        board: sparksmith_hub_contract::ids::BoardSlug::main(),
                        board_role: "Main Controller".into(),
                        quantity_per_unit: 1,
                        board_quantity: 2,
                        designators: vec!["R1".into(), "R2".into()],
                    }],
                }],
            }),
        ),
        (
            "account-ai-prefs.json",
            json(&sparksmith_hub_contract::ai::AccountAiPreferences {
                ai_mode: sparksmith_hub_contract::ai::AiPrivacyMode::EuHybrid,
                plan_locked_sovereign: false,
                allowed_modes: sparksmith_hub_contract::ai::AccountAiPreferences::all_modes(),
            }),
        ),
        (
            "project-ai-prefs.json",
            json(&sparksmith_hub_contract::ai::ProjectAiPreferences {
                project_ai_mode: Some(sparksmith_hub_contract::ai::AiPrivacyMode::EuSovereign),
                effective_ai_mode: sparksmith_hub_contract::ai::AiPrivacyMode::EuSovereign,
                locked_sovereign: true,
                can_edit: true,
            }),
        ),
    ];
    let entry = EntryRef {
        id: id.clone(),
        version,
    };
    let doc_slug =
        sparksmith_hub_contract::review::DocSlug::parse("power-tree").ok_or("doc slug")?;
    let org_slug = sparksmith_hub_contract::org::OrgSlug::parse("acme-hw").ok_or("org slug")?;
    let main_board = sparksmith_hub_contract::ids::BoardSlug::main();
    let sample_share_id = sparksmith_hub_contract::snapshot::SnapshotId::from_bytes(&[0x11; 32]);
    let routes = vec![
        Route::AccountAi,
        Route::AccountAiPreferences,
        Route::UpdateAccountAiPreferences,
        Route::SearchAi,
        Route::SearchNl,
        Route::Publisher,
        Route::PublisherKeys,
        Route::RevokeKey(publisher_key),
        Route::Submit,
        Route::MyParts(page),
        Route::AccountShard,
        Route::PartVisibility(id.clone()),
        Route::Withdraw(id.clone()),
        Route::DeleteVersion(entry.clone()),
        Route::ReviewQueue(page),
        Route::Review(entry.clone()),
        Route::ModeratePart(id),
        Route::ModerateProject(project.clone()),
        Route::PublicProjects(sparksmith_hub_contract::project::PublicProjectsQuery {
            page,
            sort: sparksmith_hub_contract::project::ProjectSort::Updated,
            featured: false,
        }),
        Route::CreateProject,
        Route::MyProjects(page),
        Route::ProjectDetail(project.clone()),
        Route::UpdateProject(project.clone()),
        Route::DeleteProject(project.clone()),
        Route::ProjectVisibility(project.clone()),
        Route::ProjectBom(
            project.clone(),
            sparksmith_hub_contract::project::ProjectBomQuery::default(),
        ),
        Route::ProjectBom(
            project.clone(),
            sparksmith_hub_contract::project::ProjectBomQuery {
                format: sparksmith_hub_contract::project::BomFormat::Csv,
                assembly_rev: Some(1),
            },
        ),
        Route::ProjectMembers(project.clone()),
        Route::InviteProjectMember(project.clone()),
        Route::RemoveProjectMember(project.clone(), 1),
        Route::ListBoards(project.clone()),
        Route::UpsertBoard(project.clone(), main_board.clone()),
        Route::DeleteBoard(project.clone(), main_board.clone()),
        Route::BoardRevisions(project.clone(), main_board.clone(), page),
        Route::UploadBoardRevision(project.clone(), main_board.clone()),
        Route::BoardFile(project.clone(), main_board.clone(), latest.sha256),
        Route::BoardDiff(
            project.clone(),
            main_board.clone(),
            sparksmith_hub_contract::project::BoardDiffQuery {
                from: latest.sha256,
                to: latest.sha256,
            },
        ),
        Route::BoardMilestones(project.clone(), main_board.clone()),
        Route::CreateBoardMilestone(project.clone(), main_board.clone()),
        Route::BoardCollabJoin(project.clone(), main_board.clone()),
        Route::BoardCollabWs(project.clone(), main_board.clone()),
        Route::BoardCollabAssetPut(project.clone(), main_board.clone(), latest.sha256),
        Route::BoardCollabAssetGet(project.clone(), main_board.clone(), latest.sha256),
        Route::UploadAssemblyBlob(project.clone(), latest.sha256),
        Route::AssemblyBlob(project.clone(), latest.sha256),
        Route::CreateAssembly(project.clone()),
        Route::ListAssemblies(project.clone()),
        Route::AssemblyDetail(
            project.clone(),
            sparksmith_hub_contract::assembly::AssemblyRev::Latest,
        ),
        Route::AssemblyDetail(
            project.clone(),
            sparksmith_hub_contract::assembly::AssemblyRev::Seq(1),
        ),
        Route::ProjectWorkspace(project.clone()),
        Route::ProjectNotes(project.clone(), None),
        Route::ProjectNotes(
            project.clone(),
            Some(sparksmith_hub_contract::review::NoteStatusFilter::Open),
        ),
        Route::CreateProjectNote(project.clone()),
        Route::CreateNoteReply(project.clone(), 1),
        Route::UpdateNoteStatus(project.clone(), 1),
        Route::DeleteProjectNote(project.clone(), 1),
        Route::ProjectReviews(
            project.clone(),
            sparksmith_hub_contract::review::ProjectReviewsQuery::default(),
        ),
        Route::ProjectReviews(
            project.clone(),
            sparksmith_hub_contract::review::ProjectReviewsQuery {
                board: Some(main_board),
                revision_sha: Some(latest.sha256),
                assembly_rev: None,
            },
        ),
        Route::CreateProjectReview(project.clone()),
        Route::ProjectDocs(project.clone()),
        Route::ProjectDoc(project.clone(), doc_slug.clone()),
        Route::UpsertProjectDoc(project.clone(), doc_slug.clone()),
        Route::DeleteProjectDoc(project.clone(), doc_slug.clone()),
        Route::UploadProjectDocAsset(project.clone(), doc_slug.clone()),
        Route::DownloadProjectDocAsset(project.clone(), doc_slug, 7),
        Route::ProjectAiPreferences(project.clone()),
        Route::UpdateProjectAiPreferences(project.clone()),
        Route::Orgs,
        Route::CreateOrg,
        Route::OrgDetail(org_slug.clone()),
        Route::DeleteOrg(org_slug.clone()),
        Route::InviteOrgMember(org_slug.clone()),
        Route::RemoveOrgMember(org_slug.clone(), 1),
        Route::OrgPolicy(org_slug.clone()),
        Route::UpdateOrgPolicy(org_slug.clone()),
        Route::Share(project.clone()),
        Route::ShareFile(project.clone(), ShareFile::Model),
        Route::ShareFile(project.clone(), ShareFile::Project),
        Route::ShareFile(project.clone(), ShareFile::FabZip),
        Route::FabProvidersManifest,
        Route::AccountE2eePasskeyChallenges,
        Route::AccountE2eePasskeyVerify,
        Route::ProjectShares(project.clone()),
        Route::CreateProjectShare(project.clone()),
        Route::ProjectShare(project.clone(), sample_share_id.clone()),
        Route::ProjectShareAsset(
            project.clone(),
            sample_share_id.clone(),
            sparksmith_hub_contract::ids::BoardSlug::main(),
            sparksmith_hub_contract::e2ee::E2eeBlobAsset::Top,
        ),
        Route::ProjectShareSeal(project.clone(), sample_share_id.clone()),
        Route::ProjectSharePinStart(project.clone(), sample_share_id.clone()),
        Route::ProjectSharePinFinish(project, sample_share_id.clone()),
        Route::SnapshotInfo(sample_share_id.clone()),
        Route::SnapshotManifest(sample_share_id.clone()),
        Route::SnapshotAsset(
            sample_share_id.clone(),
            sparksmith_hub_contract::ids::BoardSlug::main(),
            sparksmith_hub_contract::e2ee::E2eeBlobAsset::Top,
        ),
        Route::SnapshotPinStart(sample_share_id.clone()),
        Route::SnapshotPinFinish(sample_share_id),
        Route::Notice,
        Route::DataReport,
        Route::Export,
        Route::Manifest(entry),
        Route::OrgFiles(org_slug.clone()),
        Route::OrgFileUpload(
            org_slug.clone(),
            sparksmith_hub_contract::org_files::OrgFileUploadQuery {
                path: sparksmith_hub_contract::org_files::OrgFilePath::parse(
                    "datasheets/stm32.pdf",
                )?,
                expected_rev: Some(0),
                message: Some("Initial upload".into()),
                mime_type: Some("application/pdf".into()),
            },
        ),
        Route::OrgFileDownload(
            org_slug.clone(),
            sparksmith_hub_contract::org_files::OrgFileDownloadQuery {
                path: sparksmith_hub_contract::org_files::OrgFilePath::parse(
                    "datasheets/stm32.pdf",
                )?,
                rev: Some(2),
            },
        ),
        Route::OrgFileHistory(
            org_slug.clone(),
            sparksmith_hub_contract::org_files::OrgFilePath::parse("datasheets/stm32.pdf")?,
        ),
        Route::OrgFileRevert(org_slug.clone()),
        Route::OrgFileDelete(
            org_slug,
            sparksmith_hub_contract::org_files::OrgFileDeleteQuery {
                path: sparksmith_hub_contract::org_files::OrgFilePath::parse(
                    "datasheets/stm32.pdf",
                )?,
                expected_rev: Some(2),
                message: Some("Obsolete".into()),
            },
        ),
    ];
    let line = |method: &str, target: &str| (method.to_owned(), target.to_owned());
    let refused = vec![
        line("GET", "/v1/search/ai"),
        line("GET", "/v1/search/nl"),
        line("POST", "/v1/account/ai"),
        line("POST", "/v1/account/ai/preferences"),
        line("DELETE", "/v1/projects"),
        line("GET", "/v1/projects?sort=popular"),
        line("GET", "/v1/projects/maker/blinky/notes?status=archived"),
        line("GET", "/v1/projects/maker/blinky/bom?format=xml"),
        line("GET", "/v1/orgs/acme-hw/programs/drone-v2"),
        line("POST", "/v1/orgs/acme-hw/programs"),
        line("DELETE", "/v1/orgs"),
        line("GET", "/v1/projects/maker/blinky/boards/main/collab/join"),
        line("POST", "/v1/projects/maker/blinky/boards/main/collab/ws"),
        line(
            "DELETE",
            &format!(
                "/v1/projects/maker/blinky/boards/main/collab/assets/{}",
                latest.sha256
            ),
        ),
        line(
            "PUT",
            "/v1/projects/maker/blinky/boards/main/collab/assets/ABC",
        ),
        line("GET", "/v1/publisher"),
        line("GET", &format!("/v1/publisher/keys/{publisher_key}/revoke")),
        line(
            "POST",
            &format!(
                "/v1/publisher/keys/{}/revoke",
                publisher_key.to_string().to_uppercase()
            ),
        ),
        line("POST", "/v1/entries/maker/ex-r0603/1.0.0/manifest"),
        line("POST", "/v1/parts/Maker/ex-r0603/visibility"),
        line("POST", "/v1/parts/maker/ex--r0603/withdraw"),
        line("DELETE", "/v1/parts/maker/ex-r0603/1.0"),
        line("DELETE", "/v1/parts/maker/ex-r0603/1.01.0"),
        line("POST", "/v1/admin/parts/maker/ex-r0603/v1.0.0/review"),
        line("GET", "/v1/account/parts?limit=many"),
        line("GET", "/v1/projects/maker/blinky/boards/main/files/ABC"),
        line("GET", "/v1/projects/maker/blinky/assemblies/0"),
        line("GET", "/v1/share/maker/blinky/model.gltf"),
        line("GET", "/v1/share/m/blinky"),
        line("DELETE", "/v1/share/maker/blinky"),
        line("POST", "/v1/fab-providers.json"),
        line("GET", "/v1/account/e2ee/passkeys/challenges"),
        line("GET", "/v1/account/e2ee/passkeys/verify"),
        line("GET", "/v1/snapshots/not-32-bytes"),
        line(
            "POST",
            "/v1/snapshots/ERERERERERERERERERERERERERERERERERERERERERE",
        ),
        line("GET", "/v1/orgs/acme-hw/files/content?path=..%2Fsecret.pdf"),
        line("GET", "/v1/orgs/acme-hw/files/content?path=%2Fetc%2Fpasswd"),
        line(
            "GET",
            "/v1/orgs/acme-hw/files/content?path=datasheets%2Fstm32.pdf&rev=0",
        ),
        line("GET", "/v1/orgs/acme-hw/files/history"),
        line("GET", "/v1/orgs/acme-hw/files/revert"),
    ];
    Ok(Publishing {
        files,
        routes,
        refused,
        digest,
        publisher_key,
        registry_key,
    })
}

/// The parts contract's example documents (`crates/parts-contract/vectors`)
/// are what the core and the fixture registry write, byte for byte. Set
/// `SPARKSMITH_BLESS=1` to rewrite them after a deliberate change.
#[test]
fn the_contract_vectors_are_what_the_core_writes() -> TestResult {
    use sparksmith_hub_contract::account::{DeviceCodeRequest, DeviceTokenRequest};
    use sparksmith_hub_contract::vectors;
    let registry = registry()?;
    let root = registry.bundle.root;
    let search = Route::Search(SearchQuery {
        text: "EX-R0603".into(),
        limit: 2,
        offset: 0,
    });
    let mut rate_limited = ErrorBody::new(codes::RATE_LIMITED, "Too many");
    rate_limited.retry_after = Some(300);
    let publishing = publishing_vectors(&registry)?;
    let mut routes = vec![
        Route::Index,
        Route::Shard(bytes_hash(&registry.shard_bytes)),
        search.clone(),
        Route::Bundle(root),
        Route::DeviceCode,
        Route::DeviceToken,
        Route::Account,
        Route::Revoke,
    ];
    routes.extend(publishing.routes);
    let line = |method: &str, target: String| (method.to_owned(), target);
    let cases = vectors::Cases {
        shard: bytes_hash(&registry.shard_bytes),
        records: registry
            .bundle
            .records
            .iter()
            .map(sparksmith_core::library::bundle::content_hash)
            .collect::<std::result::Result<_, _>>()?,
        assets: registry.bundle.assets.iter().map(|a| a.hash).collect(),
        routes: routes
            .iter()
            .map(|r| line(r.method().as_str(), r.target()))
            .collect(),
        refused: vec![
            line("POST", "/v1/index".into()),
            line("GET", "/v1/index/".into()),
            line("GET", "/v2/index".into()),
            line("GET", "/v1/shards/ABCDEF".into()),
            line("GET", format!("/v1/shards/{}", "A".repeat(64))),
            line(
                "GET",
                format!("/v1/bundles/{}/r{}", root.lineage, root.revision.0),
            ),
            line(
                "GET",
                format!("/v1/bundles/{}/0{}", root.lineage, root.revision.0),
            ),
            line("GET", format!("/v1/bundles/{}/4294967296", root.lineage)),
            line("GET", "/v1/search?q=%E2%28".into()),
            line("GET", "/v1/search?q=ok&limit=many".into()),
            line("GET", format!("/v1/search?q={}", "x".repeat(513))),
            line("DELETE", "/v1/account".into()),
        ]
        .into_iter()
        .chain(publishing.refused)
        .collect(),
        manifest: publishing.digest,
        publisher_key: publishing.publisher_key,
        registry_key: publishing.registry_key,
    };
    let mut files: Vec<(&str, Vec<u8>)> = vec![
        ("index.json", registry.answer(&Route::Index).1),
        ("shard.json", registry.shard_bytes.clone()),
        ("search.json", registry.answer(&search).1),
        ("bundle.json", registry.answer(&Route::Bundle(root)).1),
        (
            "code-request.json",
            json(&DeviceCodeRequest {
                client_name: "Sparksmith on bench".into(),
            }),
        ),
        ("code.json", json(&device_code())),
        (
            "token-request.json",
            json(&DeviceTokenRequest {
                device_code: device_code().device_code,
            }),
        ),
        ("token.json", json(&approved())),
        ("account.json", json(&account_reply())),
        ("rate-limited.json", rate_limited.bytes()),
        ("cases.json", serde_json::to_vec_pretty(&cases)?),
    ];
    files.extend(publishing.files);
    let folder = Path::new(env!("CARGO_MANIFEST_DIR")).join("../hub-contract/vectors");
    let bless = std::env::var_os("SPARKSMITH_BLESS").is_some();
    for (name, written) in files {
        if bless {
            std::fs::write(folder.join(name), &written)?;
        } else {
            assert!(
                std::fs::read(folder.join(name))? == written,
                "vectors/{name} is not what the core writes; SPARKSMITH_BLESS=1 rewrites it"
            );
        }
    }
    assert!(bless || vectors::cases()? == cases);
    Ok(())
}

/// The fixture registry passes the parts contract's conformance test,
/// asked over its socket as a server's own test-suite would.
#[test]
fn the_fixture_registry_passes_the_contracts_conformance_test() -> TestResult {
    use sparksmith_hub_contract::conformance::{self, Expected, Outcome, Setup};
    use sparksmith_hub_contract::route::Method;
    let registry = registry()?;
    registry.needs_account.store(true, Ordering::SeqCst);
    if let Ok(mut tokens) = registry.tokens.lock() {
        tokens.insert(SPEND.into());
    }
    if let Ok(mut polls) = registry.polls.lock() {
        polls.extend(["pending", "slow_down", "expired", "denied", "approve"]);
    }
    let base = serve(registry)?;
    let agent = ureq::Agent::new_with_config(
        ureq::Agent::config_builder()
            .http_status_as_error(false)
            .max_redirects(0)
            .build(),
    );
    let mut transport =
        |request: &conformance::Request| -> std::result::Result<conformance::Reply, String> {
            let url = format!("{base}{}", request.target);
            let auth = request.authorization.clone().unwrap_or_default();
            let sent = match request.method {
                Method::Get => agent.get(&url).header("authorization", &auth).call(),
                Method::Delete => agent.delete(&url).header("authorization", &auth).call(),
                Method::Post => agent
                    .post(&url)
                    .header("authorization", &auth)
                    .header("content-type", MEDIA_TYPE)
                    .send(request.body.clone().unwrap_or_default()),
                Method::Put => agent
                    .put(&url)
                    .header("authorization", &auth)
                    .send(request.body.clone().unwrap_or_default()),
                Method::Patch => agent
                    .patch(&url)
                    .header("authorization", &auth)
                    .header("content-type", MEDIA_TYPE)
                    .send(request.body.clone().unwrap_or_default()),
            };
            let mut reply = sent.map_err(|e| e.to_string())?;
            let content_type = reply
                .headers()
                .get("content-type")
                .and_then(|v| v.to_str().ok())
                .map(str::to_owned);
            let body = reply
                .body_mut()
                .with_config()
                .limit(request.max_reply)
                .read_to_vec()
                .map_err(|e| e.to_string())?;
            Ok(conformance::Reply {
                status: reply.status().as_u16(),
                content_type,
                body,
            })
        };
    let polls = [
        ("dev-secret-code", Expected::SlowDown),
        ("dev-secret-code", Expected::Expired),
        ("dev-secret-code", Expected::Denied),
        ("dev-secret-code", Expected::Approved),
    ];
    let report = conformance::run(
        &mut transport,
        Setup {
            search: "EX-R0603",
            refused_search: Some("pins:many"),
            token: Some(TOKEN),
            spend: Some(SPEND),
            polls: &polls,
        },
    );
    let failures = conformance::failures(&report);
    assert!(failures.is_empty(), "{failures}");
    let skipped: Vec<_> = report
        .iter()
        .filter(|(_, outcome)| *outcome != Outcome::Passed)
        .collect();
    assert!(skipped.is_empty(), "{skipped:?}");
    Ok(())
}

/// Serve `registry` on a local port; the URL.
fn serve(registry: Arc<Registry>) -> std::result::Result<String, Box<dyn std::error::Error>> {
    let listener = TcpListener::bind("127.0.0.1:0")?;
    let url = format!("http://127.0.0.1:{}", listener.local_addr()?.port());
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { continue };
            let registry = registry.clone();
            std::thread::spawn(move || {
                let mut reader = BufReader::new(match stream.try_clone() {
                    Ok(s) => s,
                    Err(_) => return,
                });
                let mut line = String::new();
                if reader.read_line(&mut line).is_err() {
                    return;
                }
                let mut auth = None;
                let mut length = 0usize;
                loop {
                    let mut header = String::new();
                    if reader.read_line(&mut header).is_err() || header.trim().is_empty() {
                        break;
                    }
                    if let Some((name, value)) = header.split_once(':') {
                        let value = value.trim().to_owned();
                        match name.trim().to_ascii_lowercase().as_str() {
                            "authorization" => auth = Some(value),
                            "content-length" => length = value.parse().unwrap_or(0),
                            _ => {}
                        }
                    }
                }
                let mut body = vec![0; length.min(16 << 20)];
                if reader.read_exact(&mut body).is_err() {
                    return;
                }
                if !registry.up.load(Ordering::SeqCst) {
                    // Down: close without an answer, as an unreachable host.
                    return;
                }
                let mut words = line.split_whitespace();
                let method = words.next().unwrap_or("GET").to_owned();
                let path = words.next().unwrap_or("/").to_owned();
                if registry.holds(&path) {
                    // Never answered: until the client closes.
                    registry.held.fetch_add(1, Ordering::SeqCst);
                    let _ = reader.read(&mut [0]);
                    registry.let_go.fetch_add(1, Ordering::SeqCst);
                    return;
                }
                let (status, headers, body) =
                    registry.respond(&method, &path, auth.as_deref(), &body);
                let extra: String = headers
                    .iter()
                    .map(|(name, value)| format!("{name}: {value}\r\n"))
                    .collect();
                let head = format!(
                    "HTTP/1.1 {status} X\r\ncontent-type: application/json\r\n{extra}content-length: {}\r\nconnection: close\r\n\r\n",
                    body.len()
                );
                let _ = stream.write_all(head.as_bytes());
                let _ = stream.write_all(&body);
            });
        }
    });
    Ok(url)
}

fn registry() -> std::result::Result<Arc<Registry>, Box<dyn std::error::Error>> {
    let (bundle, shard) = fixture()?;
    Ok(Arc::new(Registry {
        shard_bytes: serde_json::to_vec(&shard)?,
        shard: Arc::new(shard),
        bundle,
        searched: Mutex::new(Vec::new()),
        tamper: AtomicBool::new(false),
        up: AtomicBool::new(true),
        silent: Mutex::new(String::new()),
        held: AtomicU64::new(0),
        let_go: AtomicU64::new(0),
        seen: Mutex::new(Vec::new()),
        needs_account: AtomicBool::new(false),
        limited: AtomicBool::new(false),
        closed: AtomicBool::new(false),
        polls: Mutex::new(VecDeque::new()),
        bodies: Mutex::new(Vec::new()),
        tokens: Mutex::new(BTreeSet::from([TOKEN.to_owned()])),
        uploads: Mutex::default(),
    }))
}

/// A client of `url` whose sign-in lives in `store`, never the system
/// keychain.
fn client_with(
    url: &str,
    cache: Option<&Path>,
    store: &Arc<Memory>,
) -> std::result::Result<RegistryClient, String> {
    RegistryClient::with_store(url, cache, store.clone())
}

/// A client with no sign-in, in a keychain of its own.
fn plain(url: &str, cache: Option<&Path>) -> std::result::Result<RegistryClient, String> {
    client_with(url, cache, &Arc::new(Memory::default()))
}

#[test]
fn sync_charges_downloaded_and_cached_shards() -> TestResult {
    let registry = registry()?;
    let size = registry.shard_bytes.len() as u64;
    let cache = tempfile::tempdir()?;
    let client = plain(&serve(registry)?, Some(cache.path()))?;
    assert!(
        matches!(client.fetch_sync(size - 1).map_err(String::from), Err(m) if m.contains("registry catalog budget"))
    );
    assert!(client.fetch_sync(size).is_ok());
    assert!(
        matches!(client.fetch_sync(size - 1).map_err(String::from), Err(m) if m.contains("registry catalog budget"))
    );
    Ok(())
}

#[test]
fn online_search_reads_the_same_query_and_marks_rows_online() -> TestResult {
    let registry = registry()?;
    let client = plain(&serve(registry.clone())?, None)?;
    let report = client.search("EX-R0603 kind:part", 10, 0)?;
    assert_eq!(report.offline, None);
    assert_eq!(report.total, 1, "{report:?}");
    let row = report.results.first().ok_or("no row")?;
    assert_eq!(row.hit.entry.source, Source::Online(LIBRARY));
    assert_eq!(row.review_label(), "not reviewed");
    // The registry's refusal of a term comes back as its message.
    let refused = client.search("pins:many", 10, 0);
    assert!(
        matches!(&refused, Err(m) if m.contains("pins")),
        "{refused:?}"
    );
    Ok(())
}

#[test]
fn a_tampered_bundle_is_refused_naming_the_record_and_never_mirrored() -> TestResult {
    let registry = registry()?;
    registry.tamper.store(true, Ordering::SeqCst);
    let cache = tempfile::tempdir()?;
    let url = serve(registry.clone())?;
    let client = plain(&url, Some(cache.path()))?;
    let refused = client.bundle(LIBRARY, registry.bundle.root);
    let message = refused.err().ok_or("a tampered bundle was accepted")?;
    assert!(
        message.contains("does not match its content hash"),
        "{message}"
    );
    let mirror = Mirror::open(cache.path(), &url)?;
    assert!(
        mirror
            .bundle(registry.bundle.root, &registry.shard.catalog)?
            .is_none()
    );
    Ok(())
}

#[test]
fn the_mirror_answers_search_and_bundles_when_the_registry_is_down() -> TestResult {
    let registry = registry()?;
    let cache = tempfile::tempdir()?;
    let url = serve(registry.clone())?;
    let client = plain(&url, Some(cache.path()))?;
    client.sync()?;
    let fetched = client.bundle(LIBRARY, registry.bundle.root)?;
    assert_eq!(fetched, registry.bundle);
    registry.up.store(false, Ordering::SeqCst);
    // A new client (the next session) on the same cache, offline.
    let offline = plain(&url, Some(cache.path()))?;
    let report = offline.search("EX-R0603 kind:part", 10, 0)?;
    assert!(
        report
            .offline
            .as_deref()
            .is_some_and(|d| d.starts_with("index of ")),
        "{report:?}"
    );
    assert_eq!(report.total, 1);
    let again = OnlineSource::bundle(&offline, LIBRARY, registry.bundle.root.lineage, None)?;
    assert_eq!(again.as_ref(), Some(&registry.bundle));
    // Another registry's library is not this one's.
    assert!(
        OnlineSource::bundle(&offline, LibraryId(1), registry.bundle.root.lineage, None)?.is_none()
    );
    Ok(())
}

/// The offline fallback pages as the registry does: page two of a search
/// follows page one instead of repeating it.
#[test]
fn the_offline_fallback_keeps_the_page_offset() -> TestResult {
    let registry = registry()?;
    let cache = tempfile::tempdir()?;
    let url = serve(registry.clone())?;
    let client = plain(&url, Some(cache.path()))?;
    client.sync()?;
    registry.up.store(false, Ordering::SeqCst);
    let offline = plain(&url, Some(cache.path()))?;
    let ids = |report: &OnlineReport| -> Vec<String> {
        report.results.iter().map(|r| r.id.clone()).collect()
    };
    let all = offline.search("kind:part", 10, 0)?;
    assert!(all.offline.is_some(), "{all:?}");
    for offset in 0..=all.results.len() {
        let page = offline.search("kind:part", 1, offset)?;
        assert_eq!(
            ids(&page),
            ids(&all)
                .into_iter()
                .skip(offset)
                .take(1)
                .collect::<Vec<_>>(),
            "offline page at {offset}"
        );
        assert_eq!(page.total, all.total, "the total is the whole search's");
    }
    Ok(())
}

/// The outer bound of [`wait_for`], in real time: only a hung test meets
/// it. A wait ends on its condition, at the machine's pace.
const HUNG: Duration = Duration::from_secs(10 * 60);

/// The worker's events until `until` holds of them all; an error naming
/// `what` and what came only at [`HUNG`].
fn wait_for(
    worker: &RegistryWorker,
    what: &str,
    until: impl Fn(&[RegistryEvent]) -> bool,
) -> std::result::Result<Vec<RegistryEvent>, String> {
    let started = Instant::now();
    let mut all = Vec::new();
    loop {
        all.extend(worker.receive());
        if until(&all) {
            return Ok(all);
        }
        if started.elapsed() > HUNG {
            return Err(format!(
                "{what} did not come in {} minutes, the bound for a hung test; came: {all:?}",
                HUNG.as_secs() / 60
            ));
        }
        std::thread::sleep(Duration::from_millis(1));
    }
}

/// Typing is debounced, and an older search still in flight when a newer
/// one starts is ended and never reported. The test is the debounce's clock
/// ([`RegistryWorker::typing_paused`]) and the registry holds the older
/// search unanswered, so nothing depends on how fast the machine is (band-
/// aid audit finding 11: sleeps of 150 and 500 ms used to stand for both).
#[test]
fn a_slow_older_search_is_dropped_and_typing_is_debounced() -> TestResult {
    let registry = registry()?;
    registry.hold("EX-R");
    let client = Arc::new(plain(&serve(registry.clone())?, None)?);
    let worker = RegistryWorker::start(client, Duration::MAX, Arc::new(|| {}));
    // Typing quickly: only the last text of a burst is sent.
    worker.search(1, "E", 10);
    worker.search(2, "EX", 10);
    worker.search(3, "EX-R", 10);
    worker.typing_paused();
    // The older request is in flight, unanswered, when the next text
    // arrives; the newer search ends it.
    while registry.held() == 0 {
        std::thread::yield_now();
    }
    worker.search(4, "EX-C", 10);
    worker.typing_paused();
    registry.wait_let_go(1);
    let events = wait_for(&worker, "the newest search's reply", |e| {
        e.iter()
            .any(|e| matches!(e, RegistryEvent::Search { generation: 4, .. }))
    })?;
    let generations: Vec<u64> = events
        .iter()
        .filter_map(|e| match e {
            RegistryEvent::Search { generation, .. } => Some(*generation),
            _ => None,
        })
        .collect();
    assert_eq!(generations, [4], "only the newest search is reported");
    assert_eq!(registry.held(), 1, "the burst's last text was sent, once");
    let searched = registry
        .searched
        .lock()
        .map(|s| s.clone())
        .unwrap_or_default();
    assert_eq!(searched, ["EX-C"], "debounced: {searched:?}");
    if let Some(RegistryEvent::Search { result, text, .. }) = events.first() {
        assert_eq!(text, "EX-C");
        let report = result.as_ref().map_err(|e| e.clone())?;
        assert!(report.results.iter().all(|r| {
            r.hit.entry.name.contains("EX-C")
                || r.hit
                    .entry
                    .mpn
                    .as_deref()
                    .is_some_and(|m| m.contains("EX-C"))
        }));
    }
    Ok(())
}

#[test]
fn index_dates_read_as_people_write_them() {
    assert_eq!(index_date(0), "index of 1 January");
    // 2026-11-14 00:00 UTC.
    assert_eq!(index_date(1_794_614_400), "index of 14 November");
}

impl Registry {
    /// Never answer a request whose path has `part` in it (empty: all are).
    fn hold(&self, part: &str) {
        if let Ok(mut silent) = self.silent.lock() {
            *silent = part.to_owned();
        }
    }

    fn holds(&self, path: &str) -> bool {
        self.silent
            .lock()
            .is_ok_and(|part| !part.is_empty() && path.contains(part.as_str()))
    }

    fn held(&self) -> u64 {
        self.held.load(Ordering::SeqCst)
    }

    fn wait_let_go(&self, requests: u64) {
        while self.let_go.load(Ordering::SeqCst) < requests {
            std::thread::yield_now();
        }
    }
}

fn limited(seconds: u32) -> Network {
    Network {
        search: Wait::Limit(seconds),
        index: Wait::Limit(seconds),
        download: Wait::Limit(seconds),
        account: Wait::Limit(seconds),
        sign_out: Wait::Limit(seconds),
        ..Network::NO_LIMITS
    }
}

/// A silent registry is given up at the person's limit, which the message
/// names with its place; the mirror then answers a search. A limit set
/// later holds from then on.
#[test]
fn a_silent_registry_is_given_up_at_the_persons_limit() -> TestResult {
    let registry = registry()?;
    let cache = tempfile::tempdir()?;
    let client = plain(&serve(registry.clone())?, Some(cache.path()))?;
    client.sync()?;
    client.set_network(limited(1));
    registry.hold("/v1/");
    let offline = client.search("EX-R0603", 10, 0)?;
    assert!(offline.offline.is_some(), "the last index answered");
    let refused = client
        .bundle(LIBRARY, registry.bundle.root)
        .err()
        .ok_or("a silent download ended")?;
    assert!(
        refused.contains("for 1 second, the limit set in Settings › Network"),
        "{refused}"
    );
    registry.wait_let_go(2);
    // Tried again, it is there.
    registry.hold("");
    client.bundle(LIBRARY, registry.bundle.root)?;
    Ok(())
}

/// With "No limit", a silent registry is waited for until the call is
/// cancelled, which closes the connection; the next request is answered.
#[test]
fn without_a_limit_a_cancel_ends_the_wait() -> TestResult {
    let registry = registry()?;
    let client = Arc::new(plain(&serve(registry.clone())?, None)?);
    client.sync()?;
    registry.hold("/v1/bundles");
    let cancel = Cancel::default();
    let (own, call, root) = (client.clone(), cancel.clone(), registry.bundle.root);
    let request = sparksmith_core::library::standards::carried(move || {
        call.scope(|| own.bundle(LIBRARY, root).map(|_| ()))
    });
    let waiting = std::thread::spawn(request);
    while registry.held() == 0 {
        std::thread::yield_now();
    }
    cancel.set();
    let ended = waiting.join().map_err(|_| "the request's thread")?;
    assert_eq!(ended.err().as_deref(), Some(STOPPED));
    registry.wait_let_go(1);
    registry.hold("");
    client.bundle(LIBRARY, registry.bundle.root)?;
    Ok(())
}

/// A silent search and a silent download hold up no other request: a newer
/// search ends the older one's, and Stop the download's.
#[test]
fn a_silent_request_holds_up_no_other() -> TestResult {
    let registry = registry()?;
    let client = Arc::new(plain(&serve(registry.clone())?, None)?);
    client.sync()?;
    registry.hold("SILENT");
    let worker = RegistryWorker::start(client, Duration::ZERO, Arc::new(|| {}));
    worker.search(1, "SILENT", 10);
    while registry.held() == 0 {
        std::thread::yield_now();
    }
    worker.search(2, "EX-C", 10);
    registry.wait_let_go(1);
    let events = wait_for(&worker, "an event", |e| !e.is_empty())?;
    assert!(
        matches!(
            events.as_slice(),
            [RegistryEvent::Search {
                generation: 2,
                result: Ok(_),
                ..
            }]
        ),
        "{events:?}"
    );
    registry.hold("/v1/bundles");
    let root = registry.bundle.root;
    worker.bundle(7, LIBRARY, root);
    while registry.held() < 2 {
        std::thread::yield_now();
    }
    worker.stop_bundle(7);
    registry.wait_let_go(2);
    let events = wait_for(&worker, "an event", |e| !e.is_empty())?;
    assert!(
        matches!(
            events.as_slice(),
            [RegistryEvent::Bundle { ticket: 7, result: Err(why), .. }] if why == STOPPED
        ),
        "{events:?}"
    );
    Ok(())
}

fn seen(registry: &Registry) -> Vec<(String, Option<String>)> {
    registry.seen.lock().map(|s| s.clone()).unwrap_or_default()
}

/// The sign-in's token goes with bundle downloads and nothing else: not
/// with a search, the index or a shard, and never to another registry.
#[test]
fn the_token_goes_with_bundles_only_and_only_to_its_registry() -> TestResult {
    let registry = registry()?;
    registry.needs_account.store(true, Ordering::SeqCst);
    let url = serve(registry.clone())?;
    let store = Arc::new(Memory::default());
    store.set(account::SERVICE, &url, TOKEN)?;
    let signed_in = client_with(&url, None, &store)?;
    signed_in.search("EX-R0603 kind:part", 10, 0)?;
    let bundle = signed_in.bundle(LIBRARY, registry.bundle.root)?;
    assert_eq!(bundle, registry.bundle);
    let requests = seen(&registry);
    for (request, auth) in &requests {
        if request.starts_with("GET /v1/bundles/") {
            assert_eq!(auth.as_deref(), Some(format!("Bearer {TOKEN}").as_str()));
        } else {
            assert_eq!(auth, &None, "{request} carried the token");
        }
    }
    assert!(
        requests
            .iter()
            .any(|(r, _)| r.starts_with("GET /v1/search"))
    );
    assert!(requests.iter().any(|(r, _)| r == "GET /v1/index"));

    // Another registry, same keychain: its own entry is empty, so nothing
    // is sent, and its refusal says to sign in.
    let other = self::registry()?;
    other.needs_account.store(true, Ordering::SeqCst);
    let elsewhere = client_with(&serve(other.clone())?, None, &store)?;
    let refused = elsewhere.bundle(LIBRARY, other.bundle.root);
    assert_eq!(refused.err().as_deref(), Some(account::SIGN_IN_NEEDED));
    assert!(seen(&other).iter().all(|(_, auth)| auth.is_none()));
    Ok(())
}

/// A download without an account is refused with the words saying where
/// to sign in; a limit says when to try again. Search still works.
#[test]
fn refusals_say_to_sign_in_or_when_to_retry() -> TestResult {
    let registry = registry()?;
    registry.needs_account.store(true, Ordering::SeqCst);
    let client = plain(&serve(registry.clone())?, None)?;
    assert_eq!(client.search("EX-R0603 kind:part", 10, 0)?.total, 1);
    let refused = client.bundle(LIBRARY, registry.bundle.root).err();
    assert_eq!(refused.as_deref(), Some(account::SIGN_IN_NEEDED));
    registry.limited.store(true, Ordering::SeqCst);
    let limited = client.bundle(LIBRARY, registry.bundle.root).err();
    assert_eq!(
        limited.as_deref(),
        Some("The online library's download limit is reached. Try again in 5 minutes.")
    );
    Ok(())
}

/// A token the registry no longer knows is forgotten when a download is
/// refused, and Settings then shows signed out.
#[test]
fn a_refused_token_is_forgotten() -> TestResult {
    let registry = registry()?;
    registry.needs_account.store(true, Ordering::SeqCst);
    let url = serve(registry.clone())?;
    let store = Arc::new(Memory::default());
    store.set(account::SERVICE, &url, "ssp_revoked")?;
    let client = client_with(&url, None, &store)?;
    assert!(client.account_status().signed_in);
    let refused = client.bundle(LIBRARY, registry.bundle.root).err();
    assert_eq!(refused.as_deref(), Some(account::SIGN_IN_NEEDED));
    assert_eq!(store.get(account::SERVICE, &url)?, None);
    assert_eq!(client.known(), Some(Known::SignedOut));
    Ok(())
}

#[test]
fn sign_in_button_names_the_origin_of_its_parsed_destination() -> TestResult {
    use account::VerificationPages;
    let manual = "https://parts.example/device";
    for (complete, origin, separate) in [
        ("", "https://parts.example", false),
        (
            "https://PARTS.example:443/approve?c=123",
            "https://parts.example",
            false,
        ),
        (
            "https://identity.example:8443/approve?c=123",
            "https://identity.example:8443",
            true,
        ),
    ] {
        let pages = VerificationPages::parse(manual, complete)?;
        assert_eq!(pages.browser().origin().ascii_serialization(), origin);
        assert!(pages.button_label().contains(origin));
        assert_eq!(pages.button_label().contains("identity provider"), separate);
    }
    for invalid in [
        "file:///device",
        "https://user@example.org/device",
        "http://remote.example/device",
        "/relative",
    ] {
        assert!(VerificationPages::parse(invalid, manual).is_err());
        assert!(VerificationPages::parse(manual, invalid).is_err());
    }
    Ok(())
}

/// The device flow: a code under the client's name, polled at the
/// registry's interval, 5 s longer after `slow_down`, until approved; the
/// token goes to the keychain and the account is known.
#[test]
fn signing_in_polls_until_approved_and_keeps_the_token() -> TestResult {
    let registry = registry()?;
    if let Ok(mut polls) = registry.polls.lock() {
        polls.extend(["pending", "slow_down", "pending", "approve"]);
    }
    let url = serve(registry.clone())?;
    let store = Arc::new(Memory::default());
    let client = client_with(&url, None, &store)?;
    assert_eq!(
        client.known(),
        None,
        "the keychain is not read before asked"
    );
    let code = client.start_sign_in("Sparksmith on bench")?;
    assert_eq!(code.user_code, "BCDF-GHJK");
    assert_eq!(
        code.pages.browser().as_str(),
        "https://parts.example/device?code=BCDF-GHJK"
    );
    assert!(!format!("{code:?}").contains("dev-secret-code"));
    let waits = Mutex::new(Vec::new());
    let sleep = |_: &AtomicBool, wait: Duration| {
        if let Ok(mut w) = waits.lock() {
            w.push(wait.as_secs());
        }
        false
    };
    let account = client.wait_for_sign_in(&code, &AtomicBool::new(false), &sleep)?;
    assert_eq!(account.email, "maker@example.com");
    assert_eq!(account.label(), "Maker");
    assert_eq!(
        waits.lock().map(|w| w.clone()).unwrap_or_default(),
        [1, 1, 6, 6]
    );
    assert_eq!(store.get(account::SERVICE, &url)?.as_deref(), Some(TOKEN));
    assert_eq!(client.known(), Some(Known::SignedIn(Some(account))));
    let status = client.account_status();
    assert!(status.signed_in);
    assert_eq!(status.email.as_deref(), Some("maker@example.com"));
    let bodies = registry
        .bodies
        .lock()
        .map(|b| b.clone())
        .unwrap_or_default();
    assert_eq!(bodies[0]["client_name"], "Sparksmith on bench");
    assert_eq!(bodies[1]["device_code"], "dev-secret-code");
    // Polls never carry a token.
    assert!(seen(&registry).iter().all(|(_, auth)| auth.is_none()));
    Ok(())
}

/// Declined, expired, past its time or cancelled: no token is kept.
#[test]
fn a_declined_expired_or_cancelled_sign_in_keeps_nothing() -> TestResult {
    let registry = registry()?;
    let url = serve(registry.clone())?;
    let store = Arc::new(Memory::default());
    let client = client_with(&url, None, &store)?;
    let no_wait = |_: &AtomicBool, _: Duration| false;
    let go = AtomicBool::new(false);
    for (answer, said) in [
        ("denied", account::SIGN_IN_DENIED),
        ("expired", account::SIGN_IN_EXPIRED),
    ] {
        if let Ok(mut polls) = registry.polls.lock() {
            polls.push_back(answer);
        }
        let code = client.start_sign_in("Sparksmith")?;
        let ended = client.wait_for_sign_in(&code, &go, &no_wait);
        assert_eq!(ended.err().as_deref(), Some(said));
    }
    assert_eq!(
        client.poll_sign_in(&client.start_sign_in("Sparksmith")?)?,
        Poll::Pending
    );
    // Pending past `expires_in`: given up after that long.
    let mut code = client.start_sign_in("Sparksmith")?;
    code.expires_in = 3;
    let polls = registry.bodies.lock().map(|b| b.len()).unwrap_or_default();
    let ended = client.wait_for_sign_in(&code, &go, &no_wait);
    assert_eq!(ended.err().as_deref(), Some(account::SIGN_IN_EXPIRED));
    let after = registry.bodies.lock().map(|b| b.len()).unwrap_or_default();
    assert_eq!(after - polls, 3, "one poll a second for three seconds");
    // Cancelled while waiting.
    let stop = AtomicBool::new(true);
    let ended = client.wait_for_sign_in(&code, &stop, &account::sleep_unless);
    assert_eq!(ended.err().as_deref(), Some(account::SIGN_IN_CANCELLED));
    assert_eq!(store.get(account::SERVICE, &url)?, None);
    assert_eq!(client.known(), None);
    Ok(())
}

/// Sign-out revokes the token at the registry and removes it from the
/// keychain; offline, it is removed all the same and says it was not
/// revoked.
#[test]
fn signing_out_revokes_and_forgets_the_token() -> TestResult {
    let registry = registry()?;
    let url = serve(registry.clone())?;
    let store = Arc::new(Memory::default());
    store.set(account::SERVICE, &url, TOKEN)?;
    let client = client_with(&url, None, &store)?;
    assert_eq!(client.refresh_account()?, Some(account_reply()));
    let out = client.sign_out()?;
    assert!(
        out.was_signed_in && out.revoked && out.problem.is_none(),
        "{out:?}"
    );
    assert!(
        seen(&registry)
            .iter()
            .any(|(r, auth)| r == "DELETE /v1/auth/token"
                && auth.as_deref() == Some(format!("Bearer {TOKEN}").as_str()))
    );
    assert_eq!(store.get(account::SERVICE, &url)?, None);
    assert!(!client.account_status().signed_in);
    assert!(!client.sign_out()?.was_signed_in);

    store.set(account::SERVICE, &url, TOKEN)?;
    let offline = client_with(&url, None, &store)?;
    registry.up.store(false, Ordering::SeqCst);
    let out = offline.sign_out()?;
    assert!(
        out.was_signed_in && !out.revoked && out.problem.is_some(),
        "{out:?}"
    );
    assert!(!out.problem.unwrap_or_default().contains(TOKEN));
    assert_eq!(store.get(account::SERVICE, &url)?, None);
    Ok(())
}

/// A registry over plain HTTP on another computer is never sent a token
/// and cannot be signed in to.
#[test]
fn no_token_travels_over_plain_http_to_another_computer() -> TestResult {
    let url = "http://192.168.1.20:8787";
    let store = Arc::new(Memory::default());
    store.set(account::SERVICE, url, TOKEN)?;
    let client = client_with(url, None, &store)?;
    assert!(!client.may_sign_in());
    assert!(client.token().is_none());
    assert!(!client.account_status().signed_in);
    let refused = client.start_sign_in("Sparksmith").err().unwrap_or_default();
    assert!(refused.contains("https://"), "{refused}");
    Ok(())
}

/// Prepare the same destinations as the HTTP sender, without DNS, sockets
/// or a system keychain. Only an anonymous read is public.
#[test]
fn registry_credentials_follow_the_parsed_endpoint() -> TestResult {
    let token = Secret::new("inert-test-marker").ok_or("missing marker")?;
    let poll = Secret::new("inert-code-marker").ok_or("missing marker")?;
    for (base, local, allowed) in [
        ("http://LOCALHOST:8787", true, true),
        ("http://127.1.2.3", true, true),
        ("http://[::1]:8787", true, true),
        ("http://[::ffff:127.0.0.1]", true, true),
        ("http://localhost.parts.example", false, false),
        ("http://127.0.0.1.parts.example", false, false),
        ("http://parts.example", false, false),
        ("http://192.0.2.1", false, false),
        ("https://parts.example", false, true),
    ] {
        let client = plain(base, None)?;
        assert_eq!(client.endpoint.is_loopback(), local, "{base}");
        assert_eq!(client.may_sign_in(), allowed, "{base}");
        assert_eq!(
            client.request_url(Request::Read(None), &Route::Index)?,
            format!("{base}/v1/index")
        );
        let root = SourceRevision {
            lineage: SourceLineageId(1),
            revision: Revision(1),
        };
        for (request, route) in [
            (Request::SignIn("test"), Route::DeviceCode),
            (Request::Poll(&poll), Route::DeviceToken),
            (Request::Read(Some(&token)), Route::Bundle(root)),
            (Request::Read(Some(&token)), Route::Account),
            (Request::Revoke(&token), Route::Revoke),
        ] {
            let url = client.request_url(request, &route);
            let path = route.target();
            if allowed {
                assert_eq!(url?, format!("{base}{path}"));
            } else {
                assert!(url.is_err_and(|e| e.contains("https://")), "{base}{path}");
            }
        }
    }
    Ok(())
}

#[test]
fn the_client_name_names_this_computer_within_its_bound() {
    let product = sparksmith_core::product::NAME;
    assert_eq!(
        account::client_name_for("bench-mac.local"),
        format!("{product} on bench-mac")
    );
    assert_eq!(account::client_name_for("  "), product);
    assert_eq!(
        account::client_name_for("\u{1b}[31m"),
        format!("{product} on 31m")
    );
    let long = account::client_name_for(&"a".repeat(200));
    assert_eq!(long.chars().count(), account::MAX_CLIENT_NAME);
    assert!(account::client_name().starts_with(product));
}

/// Against a running registry (`SPARKSMITH_REGISTRY_URL`, e.g. the
/// sparksmith-parts server on http://localhost:8787): sync, search with the
/// app's own query text, fetch, check and mirror a bundle, then reuse it
/// offline. `cargo test -p sparksmith-assist live_registry -- --ignored`.
#[test]
#[ignore = "needs a running registry"]
fn live_registry_round_trip() -> TestResult {
    let url = std::env::var("SPARKSMITH_REGISTRY_URL")?;
    let cache = tempfile::tempdir()?;
    let client = plain(&url, Some(cache.path()))?;
    let started = Instant::now();
    let synced = client.sync()?;
    println!(
        "sync: {} shards in {:?}",
        synced.shards.len(),
        started.elapsed()
    );
    for text in [
        "usb",
        "header",
        "pins:10",
        "has:3d kind:part",
        "resistor",
        "src:online led",
    ] {
        let started = Instant::now();
        let report = client.search(text, 30, 0)?;
        println!(
            "{text:>18}: {:>3} of {:>3}, server {} µs, round trip {:.2} ms",
            report.results.len(),
            report.total,
            report.took_us,
            started.elapsed().as_secs_f64() * 1000.0
        );
        let offline = search_shards(&synced.shards, text, 30, 0)?;
        assert_eq!(
            offline.total, report.total,
            "{text}: mirror and registry agree"
        );
    }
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
    let started = Instant::now();
    let bundle = client.bundle(library, root)?;
    println!(
        "bundle: {} records, {} assets in {:?}",
        bundle.records.len(),
        bundle.assets.len(),
        started.elapsed()
    );
    let mirror = Mirror::open(cache.path(), &url)?;
    let shard = synced.shard(library).ok_or("no shard")?;
    assert_eq!(mirror.bundle(root, &shard.catalog)?.as_ref(), Some(&bundle));
    Ok(())
}

/// A server behind a password answers 401 to a search: the refusal says
/// the library is not open, never that searching needs a sign-in (E2E
/// run 13 finding 3).
#[test]
fn a_registry_behind_a_password_says_it_is_not_open()
-> std::result::Result<(), Box<dyn std::error::Error>> {
    let registry = self::registry()?;
    registry.closed.store(true, Ordering::SeqCst);
    let store = Arc::new(Memory::default());
    let client = client_with(&serve(registry)?, None, &store)?;
    let refused = client.search("resistor", 5, 0).err().unwrap_or_default();
    assert!(refused.contains("is not open to the public"), "{refused}");
    assert_ne!(refused, account::SIGN_IN_NEEDED);
    Ok(())
}

#[test]
fn registry_diagnostics_redact_device_codes_and_bearers_in_memory() -> TestResult {
    let marker = Secret::new("fixture-sensitive-text").ok_or("missing marker")?;
    let message = "could not use fixture-sensitive-text";
    let client = plain("https://parts.example", None)?;
    for request in [
        Request::Poll(&marker),
        Request::Read(Some(&marker)),
        Request::Revoke(&marker),
    ] {
        assert_eq!(request.clean(message), "could not use [redacted]");
        let reply = Reply::received(
            request,
            403,
            None,
            serde_json::to_vec(&serde_json::json!({"error": {"message": message}}))?,
        );
        assert_eq!(
            client.refusal(&reply),
            "the registry refused: could not use [redacted]"
        );
    }
    Ok(())
}

#[test]
fn client_lists_public_projects_and_runs_nl_search() -> TestResult {
    use sparksmith_hub_contract::ai::SearchNlRequest;
    use sparksmith_hub_contract::project::{ProjectSort, PublicProjectsQuery, ShareFile};
    use sparksmith_hub_contract::publish::Page;

    let registry = self::registry()?;
    let base = serve(registry)?;
    let store = Arc::new(Memory::default());
    let client = client_with(&base, None, &store)?;

    // Public projects work without a sign-in and derive top.png from ShareFile::Top.
    let public = client.list_public_projects(PublicProjectsQuery {
        page: Page {
            limit: 10,
            offset: 0,
        },
        sort: ProjectSort::Remixes,
        featured: false,
    })?;
    assert_eq!(public.total, 1);
    assert_eq!(public.rows[0].title.as_str(), "Blinky");
    assert_eq!(public.rows[0].remix_count, 2);
    assert_eq!(
        public.rows[0].top_preview_route(),
        Route::ShareFile(public.rows[0].project.clone(), ShareFile::Top)
    );

    // NL search requires a sign-in.
    let request = SearchNlRequest {
        text: "10k 0603 resistor".into(),
        limit: Some(5),
        category: Some("resistors".into()),
        include_snippets: true,
    };
    let signed_out = client.search_nl(&request).err().unwrap_or_default();
    assert_eq!(signed_out, account::SIGN_IN_NEEDED);

    // Signed in, NL search returns online hits with reasons and snippets.
    store.set(account::SERVICE, &base, TOKEN)?;
    let signed_in_client = client_with(&base, None, &store)?;
    let reply = signed_in_client.search_nl(&request)?;
    assert_eq!(reply.format, FORMAT);
    assert!(!reply.results.is_empty());
    assert!(matches!(
        reply.results[0].hit.entry.source,
        Source::Online(_)
    ));
    assert_eq!(reply.results[0].reasons, vec!["0603 package"]);
    assert!(reply.results[0].snippet.is_some());
    Ok(())
}

#[path = "registry_publish_tests.rs"]
mod publish_tests;
