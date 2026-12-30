//! An online parts registry as a session source (part-search §5.2, registry
//! R0 §10). The session holds no HTTP client: the host installs an
//! [`OnlineSource`] (the desktop's registry client), and `library.search`
//! with `src:online` adds its rows after the local ones, ranked last. A
//! registry root is then placed or imported like a folder's
//! (`library.place_from_folder`, `library.import_from_folder`): its bundle
//! is fetched, checked against the registry's content hashes and imported
//! as an exact snapshot, so the project never depends on the network.
use super::Session;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sparksmith_core::catalog::{Hit, term_spans};
use sparksmith_core::ids::{LibraryId, Revision, SourceLineageId};
use sparksmith_core::library::bundle::Bundle;
use sparksmith_core::library::registry::Manifest;
use sparksmith_hub_contract::documents::Review;
/// The contract's words a host needs about publishing.
pub use sparksmith_hub_contract::publish::{EntryId, Moderation, PublisherSlug, Trust, Visibility};
use sparksmith_hub_contract::publish::{GateState, PartRow};
use std::sync::Arc;

/// Said when no registry is installed.
pub(super) const NO_REGISTRY: &str = "no online registry is turned on (Settings › Libraries)";

pub(super) fn refused(message: String) -> crate::Error {
    crate::Error::Document(sparksmith_core::Error::Invalid(message))
}

/// Rows one online search returns at most.
pub const MAX_ONLINE_ROWS: usize = 100;

/// One registry row: the core's hit (its entry marked
/// `Source::Online`) and what the registry says about the entry.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct OnlineHit {
    pub hit: Hit,
    /// The registry's entry id (`publisher/name`).
    #[serde(default)]
    pub id: String,
    /// A review word of the parts contract ([`Review`]).
    #[serde(default)]
    pub review: String,
    /// Explicit published release version reported by the Hub catalog
    /// (for example `"2.1.0"`), distinct from generic component specification
    /// fields and internal numeric revisions (`F7`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub published_version: Option<String>,
}

impl OnlineHit {
    /// Whether a person has reviewed the entry.
    pub fn reviewed(&self) -> bool {
        Review::of(&self.review) == Review::Reviewed
    }
    /// The review badge's words.
    pub fn review_label(&self) -> &'static str {
        match Review::of(&self.review) {
            Review::Reviewed => "reviewed",
            Review::InReview => "in review",
            Review::NotReviewed => "not reviewed",
        }
    }
}

/// One online search: the same query text read by the registry with the
/// same core, or by the mirror's last index when offline.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
pub struct OnlineReport {
    /// The registry's display name (its host).
    pub source: String,
    pub snapshot: String,
    pub chips: Vec<String>,
    /// Matching entries before the limit.
    pub total: usize,
    pub results: Vec<OnlineHit>,
    /// Offline: the mirror answered, with the index's date ("index of 14
    /// November"); `None` when the registry did.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub offline: Option<String>,
    /// The registry's own search time, in microseconds (0 offline).
    #[serde(default)]
    pub took_us: u64,
}

/// Result of a Tier-2 natural-language search (`OnlineSource::search_nl`,
/// `parts-contract 1.7` seam). Separate from [`OnlineReport`] so existing
/// registry clients compile unchanged.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
pub struct OnlineNlReport {
    pub report: OnlineReport,
    /// Optional structured parametric query the registry interpreted the NL
    /// request into.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub interpreted_query: Option<String>,
}

/// Who is signed in to the registry, as far as this computer knows:
/// searching needs no account, downloading part data needs one.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq, schemars::JsonSchema)]
pub struct OnlineAccount {
    pub signed_in: bool,
    /// The account's email, once the registry said it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub email: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub display_name: Option<String>,
}

/// What signing out did.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq, schemars::JsonSchema)]
pub struct SignOut {
    /// There was a sign-in to remove.
    pub was_signed_in: bool,
    /// The registry revoked the token; `false` when it could not be
    /// reached (the token is removed from this computer either way).
    pub revoked: bool,
    /// Why the registry did not revoke it, in words.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub problem: Option<String>,
}

/// Where a part the person uploads goes: the registry's library (one per
/// registry host) and the account's publisher name.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Publishing {
    pub library: LibraryId,
    pub publisher: PublisherSlug,
}

/// A part ready to upload: its manifest (the host makes the publisher's
/// signature with the key it keeps), the bundle it names and who may see it.
#[derive(Clone, Debug, PartialEq)]
pub struct Publication {
    pub manifest: Manifest,
    pub bundle: Bundle,
    pub visibility: Visibility,
}

/// Where an uploaded version stands in the registry's automatic gate.
#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum Gate {
    /// Waiting for its turn.
    Queued,
    /// Passed: a public version is listed as Community.
    Passed,
    /// Refused, with the findings that say why.
    Refused,
}

/// One finding of the registry's gate: the app's own code and words.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq, schemars::JsonSchema)]
pub struct GateWords {
    pub code: String,
    pub message: String,
}

/// One version of one of the person's own parts in the registry.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq, schemars::JsonSchema)]
pub struct OnlinePart {
    /// `publisher/name`.
    pub id: String,
    /// `major.minor.patch`.
    pub version: String,
    pub title: String,
    pub visibility: Visibility,
    pub gate: Gate,
    /// Why the gate refused it.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub findings: Vec<GateWords>,
    /// A public version that passed the gate: community or reviewed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub trust: Option<Trust>,
    /// Hidden, withdrawn or removed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub moderation: Option<Moderation>,
}

/// The account's own parts, as `library.my_parts` reports them.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq, schemars::JsonSchema)]
pub struct MyParts {
    /// Versions the registry holds for the account; `parts` may list fewer.
    pub total: usize,
    /// Newest first.
    pub parts: Vec<OnlinePart>,
    /// Set when the registry could not be asked: `parts` is the list as
    /// this computer last read it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub offline: Option<Offline>,
}

/// Why a list is the last one read, and from when.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq, schemars::JsonSchema)]
pub struct Offline {
    /// When the list was read, in seconds since the Unix epoch.
    pub read_at: u64,
    /// Why the registry could not be asked now.
    pub reason: String,
}

impl From<PartRow> for OnlinePart {
    fn from(row: PartRow) -> Self {
        Self {
            id: row.id.to_string(),
            version: row.version.to_string(),
            title: row.title.to_string(),
            visibility: row.visibility,
            gate: match row.gate {
                GateState::Queued => Gate::Queued,
                GateState::Passed => Gate::Passed,
                GateState::Refused => Gate::Refused,
            },
            findings: row
                .findings
                .into_iter()
                .map(|f| GateWords {
                    code: f.code.to_string(),
                    message: f.message.to_string(),
                })
                .collect(),
            trust: row.trust,
            moderation: row.moderation,
        }
    }
}

/// Said by a registry that takes no uploads.
fn no_uploads(name: &str) -> String {
    format!("{name} takes no uploads")
}

/// What a host gives a session to search and fetch from an online
/// registry. Calls block; the session runs them on its own thread.
pub trait OnlineSource: Send + Sync {
    /// The registry's display name.
    fn name(&self) -> String;
    /// `library.search` of `text` on the registry.
    fn search(&self, text: &str, limit: usize) -> Result<OnlineReport, String>;
    /// Tier-2 natural-language search (`parts-contract 1.7` seam).
    /// Defaults to `Ok(None)` so existing registry clients compile without
    /// changes and callers degrade gracefully when offline or unsupported.
    fn search_nl(&self, query: &str, limit: usize) -> Result<Option<OnlineNlReport>, String> {
        let _ = (query, limit);
        Ok(None)
    }
    /// The checked bundle of a registry root; `Ok(None)` when `library` is
    /// not this registry's.
    fn bundle(
        &self,
        library: LibraryId,
        lineage: SourceLineageId,
        revision: Option<Revision>,
    ) -> Result<Option<Bundle>, String>;
    /// Who is signed in, from this computer's sign-in (no network).
    fn account(&self) -> Result<OnlineAccount, String>;
    /// Revoke the sign-in at the registry (best effort) and remove it from
    /// this computer.
    fn sign_out(&self) -> Result<SignOut, String>;
    /// Where an upload goes: the registry's library and the account's
    /// publisher name, or `chosen` for the account's first publish (a name
    /// is fixed once chosen). Needs a sign-in.
    fn publishing(&self, chosen: Option<&PublisherSlug>) -> Result<Publishing, String> {
        let _ = chosen;
        Err(no_uploads(&self.name()))
    }
    /// Sign `publication`'s manifest with this computer's publisher key
    /// (made, kept in the system keychain and registered on first use) and
    /// upload it. A refusal is the registry's message.
    fn publish(&self, publication: Publication) -> Result<OnlinePart, String> {
        let _ = publication;
        Err(no_uploads(&self.name()))
    }
    /// The account's own parts, newest first; the last list read when the
    /// registry cannot be asked. Needs a sign-in.
    fn my_parts(&self) -> Result<MyParts, String> {
        Err(no_uploads(&self.name()))
    }
    /// Change the visibility of the account's entry `id`. A refusal is the
    /// registry's message.
    fn set_visibility(&self, id: &EntryId, visibility: Visibility) -> Result<(), String> {
        let _ = (id, visibility);
        Err(no_uploads(&self.name()))
    }
    /// Withdraw the account's entry `id`: out of search, no new downloads.
    fn withdraw(&self, id: &EntryId) -> Result<(), String> {
        let _ = id;
        Err(no_uploads(&self.name()))
    }
}

/// Whether `text` asks for online rows: an unquoted `src:online` term.
pub fn asks_online(text: &str) -> bool {
    term_spans(text).is_ok_and(|spans| {
        spans
            .into_iter()
            .filter_map(|r| text.get(r))
            .any(|t| t.eq_ignore_ascii_case("src:online"))
    })
}

/// Whether `text` explicitly restricts search to local sources (`src:project` or
/// `src:library`), suppressing automatic online fallback.
pub fn asks_local_only(text: &str) -> bool {
    term_spans(text).is_ok_and(|spans| {
        spans
            .into_iter()
            .filter_map(|r| text.get(r))
            .any(|t| t.eq_ignore_ascii_case("src:project") || t.eq_ignore_ascii_case("src:library"))
    })
}

/// Minimum local catalog hits before automatic online fallback triggers when an
/// online source is configured.
pub const AUTO_ONLINE_THRESHOLD: usize = 5;

impl Session {
    /// Install (or remove) the online registry `library.search` reaches
    /// with `src:online` or automatic sparse-hit fallback.
    pub fn set_online(&mut self, online: Option<Arc<dyn OnlineSource>>) {
        self.online = online;
    }

    /// The online registry the host installed, if any.
    pub fn online_source(&self) -> Option<Arc<dyn OnlineSource>> {
        self.online.clone()
    }

    /// Add the registry's rows to a `library.search` reply when:
    /// - `src:online` is explicitly requested, OR
    /// - `natural_language` is requested and an online source is configured, OR
    /// - an online source is configured, the query is non-empty and not restricted
    ///   to local sources (`src:project`/`src:library`), and local hits `< 5`.
    ///
    /// When no online source is configured (offline), normal queries return
    /// untouched without error; only explicit `src:online` reports `NO_REGISTRY`.
    pub(super) fn add_online(
        &self,
        text: &str,
        limit: Option<usize>,
        natural_language: bool,
        reply: &mut Value,
    ) {
        let explicit = asks_online(text);
        let Some(online) = &self.online else {
            if explicit {
                reply["online"] = json!({"error": NO_REGISTRY});
            }
            return;
        };
        let local_total = reply["result"]["total"].as_u64().unwrap_or(0) as usize;
        let auto_fallback = !text.trim().is_empty()
            && !asks_local_only(text)
            && local_total < AUTO_ONLINE_THRESHOLD;
        if !explicit && !natural_language && !auto_fallback {
            return;
        }
        let limit = limit
            .unwrap_or(sparksmith_core::catalog::DEFAULT_LIMIT)
            .min(MAX_ONLINE_ROWS);
        let nl_result = if natural_language {
            match online.search_nl(text, limit) {
                Ok(Some(nl)) => Some(Ok(nl)),
                Ok(None) => None,
                Err(err) => Some(Err(err)),
            }
        } else {
            None
        };
        let (outcome, interpreted_query) = match nl_result {
            Some(Ok(nl)) => (Ok(nl.report), nl.interpreted_query),
            Some(Err(err)) => (Err(err), None),
            None => (online.search(text, limit), None),
        };
        match outcome {
            Ok(report) => {
                let rows: Vec<Value> = report
                    .results
                    .iter()
                    .filter_map(|r| serde_json::to_value(&r.hit).ok())
                    .collect();
                let total = reply["result"]["total"].as_u64().unwrap_or(0) + report.total as u64;
                if let Some(results) = reply["result"]["results"].as_array_mut() {
                    results.extend(rows);
                }
                reply["result"]["total"] = json!(total);
                let mut online_meta = json!({
                    "source": report.source,
                    "snapshot": report.snapshot,
                    "total": report.total,
                    "offline": report.offline,
                    "entries": report.results.iter().map(|r| {
                        let mut entry = json!({
                            "library": r.hit.entry.source.library(),
                            "lineage": r.hit.entry.source_lineage,
                            "id": r.id,
                            "review": r.review_label(),
                        });
                        if let Some(ver) = &r.published_version {
                            entry["published_version"] = json!(ver);
                        }
                        entry
                    }).collect::<Vec<_>>(),
                    "place": "apply library.place_from_folder {expected_revision, library, lineage, position: [x_mm, y_mm]} (send ALONE — never batch with other ops; library is the 32-hex library ID above; position is [x, y] in mm)",
                });
                if let Some(iq) = interpreted_query {
                    online_meta["interpreted_query"] = json!(iq);
                }
                reply["online"] = online_meta;
            }
            Err(error) => {
                reply["online"] = json!({"source": online.name(), "error": error});
            }
        }
    }

    /// `library.account`: the registry and who is signed in to it.
    pub(super) fn online_account(&self) -> crate::Result<Value> {
        let Some(online) = &self.online else {
            return Ok(json!({
                "registry": null,
                "signed_in": false,
                "note": NO_REGISTRY,
            }));
        };
        let account = online
            .account()
            .map_err(|why| refused(format!("{}: {why}", online.name())))?;
        let mut reply = json!({"registry": online.name()});
        if let (Value::Object(reply), Ok(Value::Object(fields))) =
            (&mut reply, serde_json::to_value(&account))
        {
            reply.extend(fields);
        }
        if !account.signed_in {
            reply["note"] = json!(format!(
                "Downloading parts from {} needs a free account; the person signs in \
                 in Settings › Libraries. Searching works without one.",
                online.name()
            ));
        }
        Ok(reply)
    }

    /// `library.sign_out`: revoke and forget the registry sign-in.
    pub(super) fn online_sign_out(&self) -> crate::Result<Value> {
        let Some(online) = &self.online else {
            return Err(refused(NO_REGISTRY.into()));
        };
        let out = online
            .sign_out()
            .map_err(|why| refused(format!("{}: {why}", online.name())))?;
        let mut reply = serde_json::to_value(&out)?;
        reply["registry"] = json!(online.name());
        reply["signed_in"] = json!(false);
        Ok(reply)
    }

    /// The bundle of a folder root, else of a registry root.
    pub(super) fn source_bundle(
        &self,
        library: LibraryId,
        lineage: SourceLineageId,
        revision: Option<Revision>,
    ) -> crate::Result<Bundle> {
        match self.sources.bundle(library, lineage, revision) {
            Ok(bundle) => Ok(bundle),
            Err(folder) => match &self.online {
                Some(online) => match online.bundle(library, lineage, revision) {
                    Ok(Some(bundle)) => Ok(bundle),
                    Ok(None) => Err(folder),
                    Err(why) => Err(crate::Error::Document(sparksmith_core::Error::Invalid(
                        format!("{}: {why}", online.name()),
                    ))),
                },
                None => Err(folder),
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sparksmith_core::Engine;
    use sparksmith_core::catalog::{MatchTier, Source, source_catalog};
    use sparksmith_core::ids::{DefinitionKind, DefinitionRef};
    use std::sync::atomic::{AtomicUsize, Ordering};

    type TestResult = std::result::Result<(), Box<dyn std::error::Error>>;

    const REGISTRY: LibraryId = LibraryId(0x0e1);

    /// A registry of one synthetic component, counting its searches.
    struct Fake {
        bundle: Bundle,
        hit: Hit,
        searches: AtomicUsize,
        signed_in: std::sync::atomic::AtomicBool,
    }

    impl OnlineSource for Fake {
        fn name(&self) -> String {
            "registry.test".into()
        }
        fn search(&self, _text: &str, _limit: usize) -> Result<OnlineReport, String> {
            self.searches.fetch_add(1, Ordering::SeqCst);
            Ok(OnlineReport {
                source: self.name(),
                total: 1,
                results: vec![OnlineHit {
                    hit: self.hit.clone(),
                    id: "sparksmith/fixture".into(),
                    review: "unreviewed".into(),
                    published_version: Some("2.1.0".into()),
                }],
                ..OnlineReport::default()
            })
        }
        fn bundle(
            &self,
            library: LibraryId,
            lineage: SourceLineageId,
            _revision: Option<Revision>,
        ) -> Result<Option<Bundle>, String> {
            Ok((library == REGISTRY && lineage == self.bundle.root.lineage)
                .then(|| self.bundle.clone()))
        }
        fn account(&self) -> Result<OnlineAccount, String> {
            let signed_in = self.signed_in.load(Ordering::SeqCst);
            Ok(OnlineAccount {
                signed_in,
                email: signed_in.then(|| "maker@example.com".into()),
                display_name: None,
            })
        }
        fn sign_out(&self) -> Result<SignOut, String> {
            Ok(SignOut {
                was_signed_in: self.signed_in.swap(false, Ordering::SeqCst),
                revoked: true,
                problem: None,
            })
        }
    }

    fn fake() -> std::result::Result<Fake, Box<dyn std::error::Error>> {
        let library = sparksmith_core::catalog::synthetic::project_with_parts(
            1,
            &sparksmith_core::NewBoard::fixture(),
        )?
        .library;
        let component = library
            .latest_components()
            .first()
            .map(|c| (c.id, c.revision))
            .ok_or("no component")?;
        let root = DefinitionRef {
            kind: DefinitionKind::Component,
            id: component.0,
            revision: component.1,
        };
        let fresh: Vec<SourceLineageId> = (0..64).map(|i| SourceLineageId(0xb000 + i)).collect();
        let bundle =
            sparksmith_core::library::import::export(&library, root, REGISTRY, "Registry", &fresh)?
                .bundle;
        let mut entry = source_catalog(REGISTRY, "Registry", &bundle.records)?
            .entries
            .into_iter()
            .find(|e| e.source_lineage == Some(bundle.root.lineage))
            .ok_or("no entry for the root")?;
        entry.source = Source::Online(REGISTRY);
        Ok(Fake {
            bundle,
            hit: Hit {
                entry,
                tier: MatchTier::Filter,
                favourite: false,
                matched: Vec::new(),
            },
            searches: AtomicUsize::new(0),
            signed_in: std::sync::atomic::AtomicBool::new(true),
        })
    }

    fn call(session: &mut Session, command: &str, params: Value) -> Value {
        session.dispatch(json!({"command": command, "params": params}))
    }

    /// The chat's path: `library.search … src:online` lists the registry's
    /// rows after the local ones, and `library.place_from_folder` places
    /// one from its checked bundle in one undo step. Without `src:online`
    /// the registry is not asked.
    #[test]
    fn src_online_searches_the_registry_and_places_from_it() -> TestResult {
        let mut session = Session::new(Engine::demo()?);
        let none = call(
            &mut session,
            "project.query",
            json!({"query": "library.search", "params": {"query": "src:online"}}),
        );
        assert_eq!(none["ok"], true, "{none}");
        assert!(none["result"]["online"]["error"].is_string(), "{none}");
        let fake = Arc::new(fake()?);
        session.set_online(Some(fake.clone()));
        // Explicit `src:project` stays strictly local and never queries online.
        let local = call(
            &mut session,
            "project.query",
            json!({"query": "library.search", "params": {"query": "src:project resistor"}}),
        );
        assert_eq!(local["ok"], true, "{local}");
        assert_eq!(
            fake.searches.load(Ordering::SeqCst),
            0,
            "not asked when restricted to src:project"
        );
        // Sparse local hits (< 5) auto-include online fallback when configured.
        let auto = call(
            &mut session,
            "project.query",
            json!({"query": "library.search", "params": {"query": "resistor"}}),
        );
        assert_eq!(auto["ok"], true, "{auto}");
        assert_eq!(
            fake.searches.load(Ordering::SeqCst),
            1,
            "auto-fallback queries online when local hits < 5"
        );
        let found = call(
            &mut session,
            "project.query",
            json!({"query": "library.search", "params": {"query": "src:online"}}),
        );
        let result = &found["result"]["result"];
        assert_eq!(result["total"], 1, "{found}");
        let entry = &result["results"][0]["entry"];
        assert_eq!(entry["source"]["online"], json!(REGISTRY), "{entry}");
        assert_eq!(
            found["result"]["online"]["entries"][0]["review"],
            "not reviewed"
        );
        assert_eq!(
            found["result"]["online"]["entries"][0]["library"],
            json!(REGISTRY)
        );
        assert_eq!(
            found["result"]["online"]["entries"][0]["published_version"],
            "2.1.0"
        );
        let place_hint = found["result"]["online"]["place"]
            .as_str()
            .unwrap_or_default();
        assert!(
            place_hint.starts_with("apply library.place_from_folder"),
            "online place hint must use apply (edit op), got: {place_hint}"
        );
        assert!(
            place_hint.contains("position") && place_hint.contains("expected_revision"),
            "online place hint must include required position and expected_revision: {place_hint}"
        );
        let revision = session.engine().revision();
        let placed = call(
            &mut session,
            "library.place_from_folder",
            json!({
                "expected_revision": revision,
                "library": REGISTRY,
                "lineage": entry["source_lineage"],
                "position": [20.0, 20.0],
            }),
        );
        assert_eq!(placed["ok"], true, "{placed}");
        assert_eq!(
            placed["result"]["outcome"]["outcome"], "placed_from",
            "{placed}"
        );
        assert_eq!(session.engine().revision(), revision + 1, "one undo step");
        assert!(
            session
                .engine()
                .project()
                .library
                .origins
                .iter()
                .any(|o| o.origin.library == REGISTRY),
            "the copy records the registry as its origin"
        );
        Ok(())
    }

    /// `library.account` names the registry and who is signed in, without
    /// a registry says none is turned on; `library.sign_out` signs out and
    /// is refused without a registry.
    #[test]
    fn the_account_entries_report_and_sign_out() -> TestResult {
        let mut session = Session::new(Engine::demo()?);
        let none = call(&mut session, "library.account", json!({}));
        assert_eq!(none["ok"], true, "{none}");
        assert_eq!(none["result"]["signed_in"], false, "{none}");
        assert!(none["result"]["registry"].is_null(), "{none}");
        let refused = call(&mut session, "library.sign_out", json!({}));
        assert_eq!(refused["ok"], false, "{refused}");

        let fake = Arc::new(fake()?);
        session.set_online(Some(fake.clone()));
        let status = call(&mut session, "library.account", json!({}));
        let result = &status["result"];
        assert_eq!(result["registry"], "registry.test", "{status}");
        assert_eq!(result["signed_in"], true, "{status}");
        assert_eq!(result["email"], "maker@example.com", "{status}");
        assert!(result["note"].is_null(), "{status}");

        let out = call(&mut session, "library.sign_out", json!({}));
        assert_eq!(out["ok"], true, "{out}");
        assert_eq!(out["result"]["was_signed_in"], true, "{out}");
        assert_eq!(out["result"]["revoked"], true, "{out}");
        assert_eq!(out["result"]["signed_in"], false, "{out}");
        let after = call(&mut session, "library.account", json!({}));
        assert_eq!(after["result"]["signed_in"], false, "{after}");
        assert!(
            after["result"]["note"]
                .as_str()
                .is_some_and(|n| n.contains("Settings › Libraries")),
            "{after}"
        );
        Ok(())
    }

    #[test]
    fn only_an_unquoted_online_source_term_asks_online() {
        assert!(asks_online("usb src:online"));
        assert!(asks_online("SRC:ONLINE pins:4"));
        assert!(!asks_online("usb"));
        assert!(!asks_online("\"src:online\" usb"));
        assert!(!asks_online("src:library"));
        assert!(asks_local_only("src:project resistor"));
        assert!(asks_local_only("src:library 0603"));
        assert!(!asks_local_only("usb"));
    }

    #[test]
    fn search_nl_seam_and_filters_work_and_degrade_offline() -> TestResult {
        // 1. Offline (no online source): filters work, natural_language degrades cleanly with no error!
        let mut session = Session::new(Engine::demo()?);
        let offline = call(
            &mut session,
            "library.search",
            json!({
                "query": "resistor",
                "filters": ["src:project"],
                "natural_language": true
            }),
        );
        assert_eq!(offline["ok"], true, "{offline}");
        assert!(
            offline["result"].get("online").is_none(),
            "offline search must not emit an online error: {offline}"
        );

        // 2. With an OnlineSource implementing search_nl: natural_language invokes search_nl!
        struct NlFake {
            inner: Fake,
            nl_calls: AtomicUsize,
        }
        impl OnlineSource for NlFake {
            fn name(&self) -> String {
                self.inner.name()
            }
            fn search(&self, text: &str, limit: usize) -> Result<OnlineReport, String> {
                self.inner.search(text, limit)
            }
            fn search_nl(
                &self,
                text: &str,
                limit: usize,
            ) -> Result<Option<OnlineNlReport>, String> {
                self.nl_calls.fetch_add(1, Ordering::SeqCst);
                let report = self.inner.search(text, limit)?;
                Ok(Some(OnlineNlReport {
                    report,
                    interpreted_query: Some("3.3V 500mA LDO SOT-23-5".into()),
                }))
            }
            fn bundle(
                &self,
                library: LibraryId,
                lineage: SourceLineageId,
                revision: Option<Revision>,
            ) -> Result<Option<Bundle>, String> {
                self.inner.bundle(library, lineage, revision)
            }
            fn account(&self) -> Result<OnlineAccount, String> {
                self.inner.account()
            }
            fn sign_out(&self) -> Result<SignOut, String> {
                self.inner.sign_out()
            }
        }
        let nl = Arc::new(NlFake {
            inner: fake()?,
            nl_calls: AtomicUsize::new(0),
        });
        session.set_online(Some(nl.clone()));
        let reply = call(
            &mut session,
            "library.search",
            json!({
                "query": "low noise 3.3V regulator",
                "natural_language": true
            }),
        );
        assert_eq!(reply["ok"], true, "{reply}");
        assert_eq!(nl.nl_calls.load(Ordering::SeqCst), 1);
        assert_eq!(
            reply["result"]["online"]["interpreted_query"],
            "3.3V 500mA LDO SOT-23-5"
        );
        Ok(())
    }
}
