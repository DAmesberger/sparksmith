//! The online parts registry's client (registry R0 §5 and §10): search with
//! the app's own query text, the index and its shards for the offline
//! mirror, and bundles checked against the registry's content hashes
//! before anything uses them. This crate is the one with an HTTP client
//! (`cargo xtask layers`); the mirror's files are io's
//! ([`sparksmith_io::registry_mirror`]).
//!
//! [`RegistryClient`] calls block, and end when their call is cancelled or
//! the registry sends nothing for as long as the person allows
//! (`settings::Network`). [`RegistryWorker`] runs each on a thread of its
//! own: searches are debounced and tagged with the caller's generation, and
//! a newer one ends the request of the one before, so a silent registry
//! holds up neither typing nor a download. Offline, search runs the core's
//! own index over the mirrored shards and says the index's date.
//!
//! Downloading part data needs a free account ([`account`]): bundle
//! requests carry the sign-in's token, searches and the catalog never do.
pub mod account;
pub mod publish;

use crate::http::{self, Agents, Next, Silence};
use crate::model::{Endpoint, Secret};
use crate::settings::{Network, Wait};
use account::{Auth, DeviceCode};
use sparksmith_automation::cancel::Cancel;
use sparksmith_automation::session::online::{
    OnlineAccount, OnlineHit, OnlineNlReport, OnlinePart, OnlineReport, OnlineSource, Publication,
    Publishing, SignOut,
};
use sparksmith_core::catalog::{CatalogContext, Hit, Index, SearchOptions, Source, SourceCatalog};
use sparksmith_core::ids::{LibraryId, Revision, SourceLineageId};
use sparksmith_core::library::Drafts;
use sparksmith_core::library::bundle::{Bundle, SourceRevision};
use sparksmith_core::model::{NewBoard, Project};
use sparksmith_hub_contract::account::{DeviceCodeRequest, DeviceTokenRequest, Token, bearer};
use sparksmith_hub_contract::ai::decode_search_nl;
pub use sparksmith_hub_contract::ai::{SearchNlReply, SearchNlRequest, SearchNlRow};
use sparksmith_hub_contract::documents::{
    self as wire, GeneratorBundleReply, Index as RegistryIndex,
};
use sparksmith_hub_contract::issues::{CreatePartIssueRequest, PartIssueSummary};
use sparksmith_hub_contract::limits::MAX_CATALOG_BYTES;
use sparksmith_hub_contract::project::{PublicProjectsQuery, PublicProjectsReply};
use sparksmith_hub_contract::publish::{EntryId, EntryRef, PublisherSlug};
use sparksmith_hub_contract::route::{Route, SearchQuery};
use sparksmith_hub_contract::status::{self, ErrorBody};
use sparksmith_io::registry_mirror::{self as mirror, Mirror, MirroredIndex, Shard};
use std::collections::BTreeMap;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// A request its call was cancelled during.
const STOPPED: &str = "the request was stopped";
/// Who a silent request waited for, in words.
const REGISTRY: &str = "the online library";
/// How long typing must pause before a search is sent.
pub const DEBOUNCE: Duration = Duration::from_millis(120);

/// The index and shards a client works from: fetched, or the mirror's.
#[derive(Clone)]
pub struct Synced {
    pub index: RegistryIndex,
    pub shards: Vec<Arc<Shard>>,
    /// When the index was fetched (seconds since the epoch).
    pub fetched: u64,
    /// Read from the mirror because the registry did not answer.
    pub offline: bool,
    /// Lazily-built offline catalog index over `shards`, cached so offline
    /// shard searches reuse the same [`Index`] instead of rebuilding it on
    /// every keystroke.
    cached_index: Arc<Mutex<Option<Arc<Index>>>>,
}

impl std::fmt::Debug for Synced {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let index_cached = self
            .cached_index
            .lock()
            .ok()
            .is_some_and(|guard| guard.is_some());
        f.debug_struct("Synced")
            .field("index", &self.index)
            .field("shards", &self.shards)
            .field("fetched", &self.fetched)
            .field("offline", &self.offline)
            .field("index_cached", &index_cached)
            .finish()
    }
}

impl Synced {
    /// The shard holding `library`.
    fn shard(&self, library: LibraryId) -> Option<&Arc<Shard>> {
        self.shards.iter().find(|s| s.catalog.library == library)
    }

    /// Return the cached offline catalog [`Index`] over this snapshot's shards,
    /// building it once on first use.
    pub fn catalog_index(&self) -> Result<Arc<Index>, String> {
        if let Ok(guard) = self.cached_index.lock()
            && let Some(existing) = guard.as_ref()
        {
            return Ok(Arc::clone(existing));
        }
        let built = Arc::new(build_shard_index(&self.shards)?);
        if let Ok(mut guard) = self.cached_index.lock() {
            if let Some(existing) = guard.as_ref() {
                return Ok(Arc::clone(existing));
            }
            *guard = Some(Arc::clone(&built));
        }
        Ok(built)
    }
}

/// A blocking client of one registry.
pub struct RegistryClient {
    endpoint: Endpoint,
    host: String,
    agents: Agents,
    /// How long its requests may hear nothing.
    network: Mutex<Network>,
    /// The sign-in: its keychain and what is known of it.
    auth: Auth,
    mirror: Option<Mirror>,
    synced: Mutex<Option<Arc<Synced>>>,
    /// The signed-in account's private parts ([`publish`]): `None` until
    /// read from the mirror or the registry.
    private: Mutex<Option<Vec<Arc<Shard>>>>,
}

impl std::fmt::Debug for RegistryClient {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RegistryClient")
            .field("base", &self.endpoint.base())
            .finish_non_exhaustive()
    }
}

/// "index of 14 November" for a fetch time in seconds since the epoch.
pub fn index_date(seconds: u64) -> String {
    const MONTHS: [&str; 12] = [
        "January",
        "February",
        "March",
        "April",
        "May",
        "June",
        "July",
        "August",
        "September",
        "October",
        "November",
        "December",
    ];
    // Days since 1970-01-01 to a civil date (Howard Hinnant's algorithm).
    let days = i64::try_from(seconds / 86_400).unwrap_or(0);
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let name = usize::try_from(month - 1)
        .ok()
        .and_then(|m| MONTHS.get(m))
        .copied()
        .unwrap_or("?");
    format!("index of {day} {name}")
}

/// Only a read without a bearer may use plaintext transport off this computer.
#[derive(Clone, Copy)]
enum Request<'a> {
    Read(Option<&'a Secret>),
    SignIn(&'a str),
    Poll(&'a Secret),
    Revoke(&'a Secret),
    /// A signed-in POST: publishing, visibility, withdrawal.
    Write(&'a Secret, Option<&'a serde_json::Value>),
}

impl Request<'_> {
    fn clean(self, message: &str) -> String {
        match self {
            Self::Read(Some(secret))
            | Self::Poll(secret)
            | Self::Revoke(secret)
            | Self::Write(secret, _) => secret.redact(message),
            Self::Read(None) | Self::SignIn(_) => message.to_owned(),
        }
    }
}

/// A reply of any status.
pub(crate) struct Reply {
    status: u16,
    /// `Retry-After`, in seconds.
    retry_after: Option<u64>,
    bytes: Vec<u8>,
    diagnostic: Option<String>,
}

impl Reply {
    fn received(
        request: Request<'_>,
        status: u16,
        retry_after: Option<u64>,
        bytes: Vec<u8>,
    ) -> Self {
        let diagnostic = if status >= 300 {
            ErrorBody::read(&bytes)
                .error
                .message
                .map(|m| request.clean(&m))
        } else {
            None
        };
        Self {
            status,
            retry_after,
            bytes,
            diagnostic,
        }
    }
}

/// Why a registry call failed: the registry could not be reached (offline:
/// the mirror answers instead), or anything else. The kind is set where
/// the call fails, never read back from the words.
#[derive(Debug)]
enum Failed {
    Unreachable(String),
    Other(String),
}

impl Failed {
    fn map(self, f: impl FnOnce(&str) -> String) -> Self {
        match self {
            Self::Unreachable(m) => Self::Unreachable(f(&m)),
            Self::Other(m) => Self::Other(f(&m)),
        }
    }
}

impl From<String> for Failed {
    fn from(message: String) -> Self {
        Self::Other(message)
    }
}

impl From<&str> for Failed {
    fn from(message: &str) -> Self {
        Self::Other(message.to_owned())
    }
}

impl From<Failed> for String {
    fn from(failed: Failed) -> Self {
        match failed {
            Failed::Unreachable(m) | Failed::Other(m) => m,
        }
    }
}

fn get_err(error: ureq::Error, silence: Silence) -> Failed {
    match error {
        error if http::silent(&error) => Failed::Unreachable(format!(
            "the registry did not answer. {}",
            silence.why(REGISTRY)
        )),
        ureq::Error::BodyExceedsLimit(limit) => Failed::Other(format!(
            "the registry's reply is larger than {limit} bytes: refused"
        )),
        // Anything else on the way (no route, refused, closed): offline.
        other => Failed::Unreachable(format!("the registry cannot be reached ({other})")),
    }
}

/// A request as its thread sends it.
enum Sent {
    /// A body (none: an empty POST), with the sign-in's token or without.
    Post(Option<serde_json::Value>, Option<Secret>),
    Get(Option<Secret>),
    Delete(Secret),
}

impl From<Request<'_>> for Sent {
    fn from(request: Request<'_>) -> Self {
        match request {
            Request::SignIn(name) => Self::Post(
                Some(json(&DeviceCodeRequest {
                    client_name: name.into(),
                })),
                None,
            ),
            Request::Poll(code) => Self::Post(
                Some(json(&DeviceTokenRequest {
                    device_code: Token(code.expose().into()),
                })),
                None,
            ),
            Request::Write(token, body) => Self::Post(body.cloned(), Some(token.clone())),
            Request::Read(token) => Self::Get(token.cloned()),
            Request::Revoke(token) => Self::Delete(token.clone()),
        }
    }
}

/// A request body's JSON.
fn json(body: &impl serde::Serialize) -> serde_json::Value {
    serde_json::to_value(body).unwrap_or_default()
}

/// What came back: the status, `Retry-After` and the body.
type Answer = (u16, Option<u64>, Vec<u8>);

/// Send `sent` to `url` on `agent` and read at most `limit` bytes.
fn exchange(
    agent: &ureq::Agent,
    url: &str,
    sent: &Sent,
    silence: Silence,
    limit: u64,
) -> Result<Answer, ureq::Error> {
    let after = silence.after;
    let post = |body: Option<&serde_json::Value>, token: Option<&Secret>| {
        let mut request = agent
            .post(url)
            .config()
            .timeout_per_read(after)
            .timeout_per_write(after)
            .timeout_connect(after)
            .timeout_resolve(after)
            .build();
        if let Some(token) = token {
            request = request.header("authorization", bearer(token.expose()));
        }
        match body {
            Some(body) => request.send_json(body),
            None => request.send_empty(),
        }
    };
    let read = |request: ureq::RequestBuilder<_>, token: Option<&Secret>| {
        let mut request = request
            .config()
            .timeout_per_read(after)
            .timeout_per_write(after)
            .timeout_connect(after)
            .timeout_resolve(after)
            .build();
        if let Some(token) = token {
            request = request.header("authorization", bearer(token.expose()));
        }
        request.call()
    };
    let mut response = match sent {
        Sent::Post(body, token) => post(body.as_ref(), token.as_ref())?,
        Sent::Get(token) => read(agent.get(url), token.as_ref())?,
        Sent::Delete(token) => read(agent.delete(url), Some(token))?,
    };
    let status = response.status().as_u16();
    let retry_after = response
        .headers()
        .get("retry-after")
        .and_then(|v| v.to_str().ok())
        .and_then(status::retry_after);
    let bytes = response
        .body_mut()
        .with_config()
        .limit(limit)
        .read_to_vec()?;
    Ok((status, retry_after, bytes))
}

impl RegistryClient {
    /// A client of the registry at `url` (checked as Settings checks it),
    /// mirroring under `cache` (the user cache directory) when given.
    /// The sign-in is kept in the system keychain.
    pub fn new(url: &str, cache: Option<&Path>) -> Result<Self, String> {
        Self::with_auth(url, cache, Auth::system())
    }

    /// The same, with the sign-in kept in `store` (tests).
    #[cfg(test)]
    pub(crate) fn with_store(
        url: &str,
        cache: Option<&Path>,
        store: Arc<dyn crate::model::keys::Store>,
    ) -> Result<Self, String> {
        Self::with_auth(url, cache, Auth::with(store))
    }

    fn with_auth(url: &str, cache: Option<&Path>, auth: Auth) -> Result<Self, String> {
        sparksmith_io::settings::check_registry_url(url).map_err(|e| e.to_string())?;
        let endpoint = Endpoint::parse(url).map_err(|e| e.to_string())?;
        let base = endpoint.base();
        let host = base.split_once("://").map_or(base, |(_, h)| h).to_owned();
        let mirror = cache
            .map(|c| Mirror::open(c, url))
            .transpose()
            .map_err(|e| e.to_string())?;
        Ok(Self {
            agents: Agents::new(endpoint.is_loopback()),
            network: Mutex::new(Network::NO_LIMITS),
            endpoint,
            host,
            auth,
            mirror,
            synced: Mutex::new(None),
            private: Mutex::new(None),
        })
    }

    /// How long its requests may hear nothing, from now on.
    pub fn set_network(&self, network: Network) {
        if let Ok(mut held) = self.network.lock() {
            *held = network;
        }
    }

    fn silence(&self, wait: impl FnOnce(&Network) -> Wait) -> Silence {
        let network = self.network.lock().map_or(Network::NO_LIMITS, |n| *n);
        Network::silence(wait(&network))
    }

    /// The registry's display name: its host.
    pub fn host(&self) -> &str {
        &self.host
    }

    fn request_url(&self, request: Request<'_>, route: &Route) -> Result<String, String> {
        if !matches!(request, Request::Read(None)) && !self.may_sign_in() {
            return Err(format!(
                "Signing in to {} needs https://: a sign-in never travels over plain HTTP to \
                 another computer.",
                self.host
            ));
        }
        Ok(format!("{}{}", self.endpoint.base(), route.target()))
    }

    /// Check the destination before constructing or sending the HTTP
    /// request, which runs on a thread of its own ([`crate::http`]).
    fn send(&self, request: Request<'_>, route: &Route, silence: Silence) -> Result<Reply, Failed> {
        let url = self.request_url(request, route)?;
        let limit = route.max_reply();
        let sent = Sent::from(request);
        let running = self.agents.start(move |agent, said| {
            let _ = said.send(exchange(agent, &url, &sent, silence, limit));
        })?;
        match running.next() {
            Next::Step(answer) => {
                running.done();
                let (status, retry_after, bytes) =
                    answer.map_err(|e| get_err(e, silence).map(|m| request.clean(m)))?;
                Ok(Reply::received(request, status, retry_after, bytes))
            }
            Next::Cancelled => Err(Failed::Other(STOPPED.into())),
            Next::Gone => Err(Failed::Unreachable(
                "the registry cannot be reached (no answer)".into(),
            )),
        }
    }

    /// A refusal in words: the sign-in a download needs, when to try again
    /// after a limit, else the registry's own message.
    fn refusal(&self, reply: &Reply) -> String {
        match reply.status {
            401 => account::SIGN_IN_NEEDED.into(),
            429 => account::rate_limited(reply),
            status => {
                let message = reply
                    .diagnostic
                    .clone()
                    .unwrap_or_else(|| format!("status {status}"));
                format!("the registry refused: {message}")
            }
        }
    }

    /// A public read: never with the sign-in. Searching and the index
    /// need no account, so a 401 here is the server closed to the public
    /// (a password in front of it), not a missing sign-in.
    fn get(&self, route: &Route, silence: Silence) -> Result<Vec<u8>, Failed> {
        let reply = self.send(Request::Read(None), route, silence)?;
        if reply.status == 401 {
            return Err(format!(
                "{} is not open to the public: it asked for a password to search, which needs no account. Use another online library, or wait until this one opens",
                self.host
            ).into());
        }
        if reply.status >= 300 {
            return Err(self.refusal(&reply).into());
        }
        Ok(reply.bytes)
    }

    /// A download of part data: with the sign-in's token when there is
    /// one. A token the registry refuses is forgotten.
    fn download(&self, route: &Route, silence: Silence) -> Result<Vec<u8>, Failed> {
        let token = self.token();
        let reply = self.send(Request::Read(token.as_ref()), route, silence)?;
        if reply.status >= 300 {
            if reply.status == 401 && token.is_some() {
                self.token_refused();
            }
            return Err(self.refusal(&reply).into());
        }
        Ok(reply.bytes)
    }

    /// The index and shards: fetched now (the missing shards downloaded,
    /// checked and mirrored), else the mirror's last ones when the registry
    /// cannot be reached.
    pub fn sync(&self) -> Result<Arc<Synced>, String> {
        match self.fetch_sync(MAX_CATALOG_BYTES) {
            Ok(synced) => Ok(self.keep(synced)),
            Err(Failed::Unreachable(error)) => match self.mirrored()? {
                Some(synced) => Ok(self.keep(synced)),
                None => Err(error),
            },
            Err(Failed::Other(error)) => Err(error),
        }
    }

    fn keep(&self, synced: Synced) -> Arc<Synced> {
        let synced = Arc::new(synced);
        if let Ok(mut slot) = self.synced.lock() {
            *slot = Some(synced.clone());
        }
        synced
    }

    /// The last sync, or a new one.
    fn synced(&self) -> Result<Arc<Synced>, String> {
        let held = self.synced.lock().ok().and_then(|s| s.clone());
        match held {
            Some(synced) => Ok(synced),
            None => self.sync(),
        }
    }

    fn fetch_sync(&self, limit: u64) -> Result<Synced, Failed> {
        let silence = self.silence(|n| n.index);
        let index =
            wire::decode_index(&self.get(&Route::Index, silence)?).map_err(|e| e.to_string())?;
        let mut shards = Vec::with_capacity(index.shards.len());
        let mut budget = mirror::ShardBudget(limit);
        for info in &index.shards {
            let shard = match &self.mirror {
                Some(m) => budget.cached(m, info.sha256).map_err(|e| e.to_string())?,
                _ => None,
            };
            let shard = match shard {
                Some(shard) => shard,
                None => {
                    let bytes = self.get(&Route::Shard(info.sha256), silence)?;
                    budget.charge(bytes.len()).map_err(|e| e.to_string())?;
                    match &self.mirror {
                        Some(m) => m.store_shard(&bytes, info.sha256),
                        None => mirror::decode_shard(&bytes, info.sha256),
                    }
                    .map_err(|e| e.to_string())?
                }
            };
            shards.push(Arc::new(shard));
        }
        let fetched = mirror::now();
        if let Some(m) = &self.mirror {
            m.store_index(&index, fetched).map_err(|e| e.to_string())?;
        }
        Ok(Synced {
            index,
            shards,
            fetched,
            offline: false,
            cached_index: Arc::new(Mutex::new(None)),
        })
    }

    fn mirrored(&self) -> Result<Option<Synced>, String> {
        let Some((m, MirroredIndex { index, fetched })) =
            self.mirror.as_ref().and_then(|m| Some((m, m.index()?)))
        else {
            return Ok(None);
        };
        let shards = m
            .shards(&index, MAX_CATALOG_BYTES)
            .map_err(|e| e.to_string())?
            .into_iter()
            .map(Arc::new)
            .collect();
        Ok(Some(Synced {
            index,
            shards,
            fetched,
            offline: true,
            cached_index: Arc::new(Mutex::new(None)),
        }))
    }

    /// `library.search` of `text` on the registry; offline, on the mirror.
    pub fn search(&self, text: &str, limit: usize, offset: usize) -> Result<OnlineReport, String> {
        let route = Route::Search(SearchQuery {
            text: text.into(),
            limit: limit as u64,
            offset: offset as u64,
        });
        match self.get(&route, self.silence(|n| n.search)) {
            Ok(bytes) => {
                // Private shard may be empty or lack fields referenced by public
                // parametric queries; never let a private-shard miss discard
                // public Hub search hits.
                let mine = self.private_search(text, limit, offset).unwrap_or_default();
                let published_versions = extract_row_published_versions(&bytes);
                let wire: wire::SearchReply<Hit> =
                    wire::decode_search(&bytes).map_err(|e| match e {
                        sparksmith_hub_contract::Error::Unreadable(e) => {
                            format!("the registry's search reply is unreadable: {e}")
                        }
                        other => other.to_string(),
                    })?;
                // The account's own private parts first: the registry's
                // search is public and never names them.
                let mut results = mine.results;
                results.extend(wire.results.into_iter().enumerate().filter_map(|(i, row)| {
                    let published_version = published_versions.get(i).and_then(Clone::clone);
                    online_row(row.hit, row.id, row.review, published_version)
                }));
                results.truncate(limit.max(1));
                Ok(OnlineReport {
                    source: self.host.clone(),
                    snapshot: wire.snapshot,
                    chips: wire.chips,
                    total: wire.total.saturating_add(mine.total),
                    results,
                    offline: None,
                    took_us: wire.took_us,
                })
            }
            Err(Failed::Unreachable(error)) => self
                .offline_search(text, limit, offset)
                .map_err(|offline| if offline.is_empty() { error } else { offline }),
            Err(Failed::Other(error)) => Err(error),
        }
    }

    /// Connected hybrid natural-language search (`POST /v1/search/nl`, 1.7).
    /// Requires a signed-in account.
    pub fn search_nl(&self, request: &SearchNlRequest) -> Result<SearchNlReply<Hit>, String> {
        self.search_nl_with_versions(request)
            .map(|(reply, _)| reply)
    }

    fn search_nl_with_versions(
        &self,
        request: &SearchNlRequest,
    ) -> Result<(SearchNlReply<Hit>, Vec<Option<String>>), String> {
        let Some(token) = self.token() else {
            return Err(account::SIGN_IN_NEEDED.into());
        };
        let body = json(request);
        let reply = self
            .send(
                Request::Write(&token, Some(&body)),
                &Route::SearchNl,
                self.silence(|n| n.account),
            )
            .map_err(String::from)?;
        if reply.status == 401 {
            self.token_refused();
            return Err(account::SIGN_IN_NEEDED.into());
        }
        if reply.status >= 300 {
            return Err(self.refusal(&reply));
        }
        let published_versions = extract_row_published_versions(&reply.bytes);
        let mut decoded: SearchNlReply<Hit> =
            decode_search_nl(&reply.bytes).map_err(|e| match e {
                sparksmith_hub_contract::Error::Unreadable(e) => {
                    format!("the registry's natural-language search reply is unreadable: {e}")
                }
                other => other.to_string(),
            })?;
        let mut kept_versions = Vec::with_capacity(decoded.results.len());
        let mut retained = Vec::with_capacity(decoded.results.len());
        for (i, mut row) in decoded.results.into_iter().enumerate() {
            let Some(library) = row.hit.entry.source.library() else {
                continue;
            };
            row.hit.entry.source = Source::Online(library);
            if row.hit.entry.source_lineage.is_some() {
                retained.push(row);
                kept_versions.push(published_versions.get(i).and_then(Clone::clone));
            }
        }
        decoded.results = retained;
        Ok((decoded, kept_versions))
    }

    /// Connected hybrid natural-language search (`POST /v1/search/nl`, 1.7)
    /// wrapped for [`OnlineSource::search_nl`]: returns `Ok(None)` so callers
    /// degrade cleanly to lexical/offline search when signed out, offline, or
    /// when the server answers 401/402/403/404.
    pub fn search_nl_or_fallback(
        &self,
        text: &str,
        limit: usize,
    ) -> Result<Option<OnlineNlReport>, String> {
        if text.trim().is_empty() {
            return Ok(None);
        }
        let Some(token) = self.token() else {
            return Ok(None);
        };
        let request = SearchNlRequest {
            text: text.to_owned(),
            limit: Some(limit.max(1) as u64),
            category: None,
            include_snippets: false,
        };
        let body = json(&request);
        let reply = match self.send(
            Request::Write(&token, Some(&body)),
            &Route::SearchNl,
            self.silence(|n| n.search),
        ) {
            Ok(reply) => reply,
            Err(Failed::Unreachable(_)) => return Ok(None),
            Err(Failed::Other(err)) => return Err(err),
        };
        if reply.status == 401 {
            self.token_refused();
            return Ok(None);
        }
        if matches!(reply.status, 402..=404) {
            return Ok(None);
        }
        if reply.status >= 300 {
            return Err(self.refusal(&reply));
        }
        let published_versions = extract_row_published_versions(&reply.bytes);
        let decoded: SearchNlReply<Hit> = decode_search_nl(&reply.bytes).map_err(|e| match e {
            sparksmith_hub_contract::Error::Unreadable(e) => {
                format!("the registry's natural-language search reply is unreadable: {e}")
            }
            other => other.to_string(),
        })?;
        let mine = self.private_search(text, limit, 0).unwrap_or_default();
        let mut results = mine.results;
        results.extend(
            decoded
                .results
                .into_iter()
                .enumerate()
                .filter_map(|(i, row)| {
                    let published_version = published_versions.get(i).and_then(Clone::clone);
                    online_row(row.hit, row.id, row.review, published_version)
                }),
        );
        results.truncate(limit.max(1));
        let interpreted_query = if !decoded.query.trim().is_empty() {
            Some(decoded.query)
        } else if !decoded.intent.trim().is_empty() {
            Some(decoded.intent)
        } else {
            None
        };
        Ok(Some(OnlineNlReport {
            report: OnlineReport {
                source: self.host.clone(),
                snapshot: decoded.snapshot,
                chips: decoded.chips,
                total: decoded.total.saturating_add(mine.total),
                results,
                offline: None,
                took_us: decoded.took_us,
            },
            interpreted_query,
        }))
    }

    /// Public Hub project showcase (`GET /v1/projects`, 1.7). Needs no account.
    pub fn list_public_projects(
        &self,
        query: PublicProjectsQuery,
    ) -> Result<PublicProjectsReply, String> {
        let route = Route::PublicProjects(query);
        let bytes = self
            .get(&route, self.silence(|n| n.search))
            .map_err(String::from)?;
        let reply: PublicProjectsReply = sparksmith_hub_contract::decode_reply(&route, &bytes)
            .map_err(|e| match e {
                sparksmith_hub_contract::Error::Unreadable(e) => {
                    format!("the registry's public projects reply is unreadable: {e}")
                }
                other => other.to_string(),
            })?;
        reply.check().map_err(|e| e.to_string())?;
        Ok(reply)
    }

    /// The same search over the mirrored shards, with the core's own
    /// index: what works without the network. `offset` pages as the
    /// registry's search does, so offline page two follows page one.
    pub fn offline_search(
        &self,
        text: &str,
        limit: usize,
        offset: usize,
    ) -> Result<OnlineReport, String> {
        let synced = match self.synced.lock().ok().and_then(|s| s.clone()) {
            Some(s) => Some(s),
            None => self.mirrored()?.map(|s| self.keep(s)),
        };
        // The account's private parts answer even without a public index.
        let mut shards = self.private_shards();
        if synced.is_none() && shards.is_empty() {
            return Err(String::new());
        }
        let mut report = match (&synced, shards.is_empty()) {
            (Some(synced), true) => {
                let index = synced.catalog_index()?;
                search_with_index(&index, &synced.shards, text, limit, offset)?
            }
            _ => {
                if let Some(synced) = &synced {
                    shards.extend(synced.shards.iter().cloned());
                }
                search_shards(&shards, text, limit, offset)?
            }
        };
        report.source = self.host.clone();
        report.snapshot = synced
            .as_ref()
            .map(|s| s.index.snapshot.clone())
            .unwrap_or_default();
        report.offline = Some(index_date(
            synced.as_ref().map_or_else(mirror::now, |s| s.fetched),
        ));
        Ok(report)
    }

    /// The checked bundle of a registry root: the mirror's when it holds
    /// it, else fetched, checked against the shard's content hashes and
    /// mirrored. A record that does not match is refused, naming it.
    pub fn bundle(&self, library: LibraryId, root: SourceRevision) -> Result<Bundle, String> {
        if let Some(shard) = self.private_shard(library, root.lineage) {
            let mirror = self.mirror.as_ref().map(Mirror::private);
            return self.checked_bundle(root, &shard.catalog, mirror.as_ref());
        }
        let synced = self.synced()?;
        let shard = synced
            .shard(library)
            .ok_or_else(|| format!("{} has no library {library}", self.host))?;
        self.checked_bundle(root, &shard.catalog, self.mirror.as_ref())
    }

    /// Submit a part issue against `POST /v1/entries/{publisher}/{name}/issues`
    /// (registered users only).
    pub fn report_part_issue(
        &self,
        entry_id: &EntryId,
        request: &CreatePartIssueRequest,
    ) -> Result<PartIssueSummary, String> {
        request.check().map_err(|e| e.to_string())?;
        let Some(token) = self.token() else {
            return Err("Sign in on hub.sparksmith.io to report a part issue.".to_owned());
        };
        let route = Route::CreateEntryIssue(entry_id.clone());
        let body = serde_json::to_value(request).map_err(|e| e.to_string())?;
        let reply = self
            .send(
                Request::Write(&token, Some(&body)),
                &route,
                self.silence(|n| n.search),
            )
            .map_err(String::from)?;
        if reply.status == 401 {
            self.token_refused();
            return Err("Sign in on hub.sparksmith.io to report a part issue.".to_owned());
        }
        if reply.status >= 300 {
            return Err(self.refusal(&reply));
        }
        sparksmith_hub_contract::decode_reply(&route, &reply.bytes).map_err(|e| e.to_string())
    }

    /// Fetch an out-of-sync WASM generator bundle from
    /// `GET /v1/entries/{publisher}/{name}/{version}/generator`, verify its
    /// `generator.json` SHA-256 (against `expected_manifest_sha256` when given)
    /// and every module/part SHA-256, and store it into the origin mirror.
    pub fn fetch_and_mirror_generator_bundle(
        &self,
        entry: &EntryRef,
        expected_manifest_sha256: Option<sparksmith_core::ids::ContentHash>,
    ) -> Result<sparksmith_io::generator_bundle::GeneratorBundle, String> {
        let route = Route::GeneratorBundle(entry.clone());
        let bytes = self
            .download(&route, self.silence(|n| n.download))
            .map_err(String::from)?;
        let reply: GeneratorBundleReply =
            sparksmith_hub_contract::decode_reply(&route, &bytes).map_err(|e| e.to_string())?;
        if let Some(expected) = expected_manifest_sha256
            && reply.manifest_sha256 != expected
        {
            return Err(format!(
                "generator {}@{} manifest sha256 {} does not match signed index {}",
                entry.id, entry.version, reply.manifest_sha256, expected
            ));
        }
        let mirror = self
            .mirror
            .as_ref()
            .ok_or_else(|| "no local registry mirror is configured".to_owned())?;
        mirror
            .store_generator_bundle_reply(&reply)
            .map_err(|e| e.to_string())
    }

    /// The bundle of `root`: `mirror`'s when it holds it, else fetched,
    /// checked against `catalog` and mirrored there.
    fn checked_bundle(
        &self,
        root: SourceRevision,
        catalog: &SourceCatalog,
        mirror: Option<&Mirror>,
    ) -> Result<Bundle, String> {
        if let Some(m) = mirror
            && let Ok(Some(bundle)) = m.bundle(root, catalog)
        {
            return Ok(bundle);
        }
        let bytes = self.download(&Route::Bundle(root), self.silence(|n| n.download))?;
        let bundle: Bundle = wire::decode_bundle(&bytes).map_err(|e| match e {
            sparksmith_hub_contract::Error::Unreadable(_) => {
                "the registry's bundle is unreadable".to_owned()
            }
            other => other.to_string(),
        })?;
        match mirror {
            Some(m) => m.store_bundle(&bundle, catalog),
            None => mirror::verify_bundle(&bundle, root, catalog),
        }
        .map_err(|e| e.to_string())?;
        if bundle.root != root {
            return Err(format!(
                "the registry sent another root for {}",
                root.lineage
            ));
        }
        Ok(bundle)
    }

    /// Whether `library` is one of this registry's (after a sync).
    pub fn holds(&self, library: LibraryId) -> bool {
        if self
            .private_shards()
            .iter()
            .any(|s| s.catalog.library == library)
        {
            return true;
        }
        self.synced
            .lock()
            .ok()
            .and_then(|s| s.clone())
            .is_some_and(|s| s.shard(library).is_some())
    }

    /// The registry's review word for a root lineage, from its shard.
    pub fn review(&self, library: LibraryId, lineage: SourceLineageId) -> Option<String> {
        if let Some(shard) = self.private_shard(library, lineage) {
            return shard
                .entries
                .iter()
                .find(|e| e.lineage == lineage)
                .map(|e| e.review.clone());
        }
        let synced = self.synced.lock().ok().and_then(|s| s.clone())?;
        synced
            .shard(library)?
            .entries
            .iter()
            .find(|e| e.lineage == lineage)
            .map(|e| e.review.clone())
    }
}

/// Extract explicit published release versions (`published_version` or
/// `version` on each catalog search row, never from component specification
/// `fields`) from a raw Hub search JSON payload (`F7`).
fn extract_row_published_versions(bytes: &[u8]) -> Vec<Option<String>> {
    let Ok(val) = serde_json::from_slice::<serde_json::Value>(bytes) else {
        return Vec::new();
    };
    val.get("results")
        .and_then(serde_json::Value::as_array)
        .map(|rows| {
            rows.iter()
                .map(|row| {
                    row.get("published_version")
                        .or_else(|| row.get("version"))
                        .and_then(serde_json::Value::as_str)
                        .map(str::trim)
                        .filter(|v| !v.is_empty())
                        .map(ToOwned::to_owned)
                })
                .collect()
        })
        .unwrap_or_default()
}

/// A row whose hit is marked as this registry's; `None` for one that
/// names no source lineage (nothing could place it).
fn online_row(
    mut hit: Hit,
    id: String,
    review: String,
    published_version: Option<String>,
) -> Option<OnlineHit> {
    let library = hit.entry.source.library()?;
    hit.entry.source = Source::Online(library);
    hit.entry.source_lineage?;
    Some(OnlineHit {
        hit,
        id,
        review,
        published_version,
    })
}

fn build_shard_index(shards: &[Arc<Shard>]) -> Result<Index, String> {
    let catalogs: Vec<Arc<SourceCatalog>> =
        shards.iter().map(|s| Arc::new(s.catalog.clone())).collect();
    let project = Project::new(&NewBoard::without_board());
    Index::with_sources(&project, &Drafts::default(), &catalogs).map_err(|e| e.to_string())
}

fn search_with_index(
    index: &Index,
    shards: &[Arc<Shard>],
    text: &str,
    limit: usize,
    offset: usize,
) -> Result<OnlineReport, String> {
    let query = index.parse(text).map_err(|e| e.to_string())?;
    let report = index.search(
        &query,
        &CatalogContext::default(),
        SearchOptions {
            limit: limit.max(1),
            // The ranked search skips the rows before the page itself, so
            // a page past its result limit is never empty while more
            // match (review, offline registry).
            offset,
            include_drafts: false,
        },
    );
    let review = |hit: &Hit| {
        let lineage = hit.entry.source_lineage?;
        let library = hit.entry.source.library()?;
        shards
            .iter()
            .find(|s| s.catalog.library == library)?
            .entries
            .iter()
            .find(|e| e.lineage == lineage)
            .map(|e| (e.id.clone(), e.review.clone()))
    };
    Ok(OnlineReport {
        chips: report.chips,
        total: report.total,
        results: report
            .results
            .into_iter()
            .filter_map(|hit| {
                let (id, word) = review(&hit).unwrap_or_default();
                online_row(hit, id, word, None)
            })
            .collect(),
        ..OnlineReport::default()
    })
}

/// The core's search over shards (offline).
pub fn search_shards(
    shards: &[Arc<Shard>],
    text: &str,
    limit: usize,
    offset: usize,
) -> Result<OnlineReport, String> {
    let index = build_shard_index(shards)?;
    search_with_index(&index, shards, text, limit, offset)
}

impl OnlineSource for RegistryClient {
    fn name(&self) -> String {
        self.host.clone()
    }
    fn search(&self, text: &str, limit: usize) -> Result<OnlineReport, String> {
        RegistryClient::search(self, text, limit, 0)
    }
    fn search_nl(&self, query: &str, limit: usize) -> Result<Option<OnlineNlReport>, String> {
        RegistryClient::search_nl_or_fallback(self, query, limit)
    }
    fn bundle(
        &self,
        library: LibraryId,
        lineage: SourceLineageId,
        revision: Option<Revision>,
    ) -> Result<Option<Bundle>, String> {
        let shard = match self.private_shard(library, lineage) {
            Some(shard) => shard,
            None => {
                let synced = self.synced()?;
                let Some(shard) = synced.shard(library) else {
                    return Ok(None);
                };
                shard.clone()
            }
        };
        let revision = match revision {
            Some(r) => r,
            None => shard
                .catalog
                .revisions
                .iter()
                .filter(|r| r.lineage == lineage)
                .map(|r| r.revision)
                .max()
                .ok_or_else(|| format!("{} has no lineage {lineage}", self.host))?,
        };
        RegistryClient::bundle(self, library, SourceRevision { lineage, revision }).map(Some)
    }
    fn account(&self) -> Result<OnlineAccount, String> {
        Ok(self.account_status())
    }
    fn sign_out(&self) -> Result<SignOut, String> {
        RegistryClient::sign_out(self)
    }
    fn publishing(&self, chosen: Option<&PublisherSlug>) -> Result<Publishing, String> {
        RegistryClient::publishing(self, chosen)
    }
    fn publish(&self, publication: Publication) -> Result<OnlinePart, String> {
        RegistryClient::publish(self, publication)
    }
    fn my_parts(&self) -> Result<sparksmith_automation::session::online::MyParts, String> {
        RegistryClient::my_parts(self)
    }
    fn set_visibility(
        &self,
        id: &sparksmith_hub_contract::publish::EntryId,
        visibility: sparksmith_hub_contract::publish::Visibility,
    ) -> Result<(), String> {
        RegistryClient::set_visibility(self, id, visibility)
    }
    fn withdraw(&self, id: &sparksmith_hub_contract::publish::EntryId) -> Result<(), String> {
        RegistryClient::withdraw(self, id)
    }
}

/// What the worker reports.
#[derive(Debug)]
pub enum RegistryEvent {
    /// The search of `text` asked as `generation`: only ever the newest.
    Search {
        generation: u64,
        text: String,
        result: Result<OnlineReport, String>,
        /// From the request being sent to its reply, in milliseconds.
        round_trip_ms: f64,
    },
    /// A bundle asked for with `ticket`.
    Bundle {
        ticket: u64,
        library: LibraryId,
        root: SourceRevision,
        result: Result<Bundle, String>,
    },
    /// A sync finished: shards held, or why not.
    Synced(Result<Arc<Synced>, String>),
    /// The sign-in: read, started, finished or removed.
    Account(AccountEvent),
    /// "My parts": the account's parts, after a read, a visibility change
    /// or a withdrawal (`Err`: why that failed).
    MyParts(Result<sparksmith_automation::session::online::MyParts, String>),
}

/// What became of the sign-in. `attempt` tells a sign-in's events from an
/// earlier, cancelled one's.
#[derive(Debug)]
pub enum AccountEvent {
    /// The kept sign-in was read and the registry asked whose it is
    /// (`Ok`: [`RegistryClient::known`] says the rest).
    Read(Result<(), String>),
    /// A code to show; the registry is being polled.
    Code {
        attempt: u64,
        code: DeviceCode,
    },
    /// The sign-in ended: signed in, or why not.
    SignedIn {
        attempt: u64,
        result: Result<account::Account, String>,
    },
    SignedOut(Result<SignOut, String>),
}

enum SearchJob {
    Search {
        generation: u64,
        text: String,
        limit: usize,
        nl: bool,
    },
    /// No search is wanted any more.
    Drop,
    /// Typing paused: the debounce is over now. The tests' clock, which
    /// they start the worker with a debounce that never ends on its own for
    /// ([`RegistryWorker::typing_paused`]).
    #[cfg(test)]
    Paused,
}

/// Work that runs on a thread of its own, to be stopped by name.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Work {
    Sync,
    Account,
    SignOut,
    MyParts,
    Bundle(u64),
}

/// The client off the UI thread: each request on a thread of its own, so a
/// silent registry holds up no other one. Searches are debounced and the
/// newest wins: a newer one ends the request of the one before. Dropping it
/// ends every request.
pub struct RegistryWorker {
    client: Arc<RegistryClient>,
    searches: Sender<SearchJob>,
    sender: Sender<RegistryEvent>,
    notify: Arc<dyn Fn() + Send + Sync>,
    events: Receiver<RegistryEvent>,
    /// The newest search generation asked for; replies of others are
    /// dropped.
    latest: Arc<AtomicU64>,
    running: Mutex<BTreeMap<Work, Cancel>>,
}

impl Drop for RegistryWorker {
    fn drop(&mut self) {
        if let Ok(running) = self.running.lock() {
            running.values().for_each(Cancel::set);
        }
    }
}

impl RegistryWorker {
    /// Start the searches' thread. `notify` runs after each event is sent
    /// (the app asks for a repaint).
    pub fn start(
        client: Arc<RegistryClient>,
        debounce: Duration,
        notify: Arc<dyn Fn() + Send + Sync>,
    ) -> Self {
        let (searches, search_jobs) = mpsc::channel::<SearchJob>();
        let (sender, events) = mpsc::channel();
        let latest = Arc::new(AtomicU64::new(0));
        let search = Search {
            client: client.clone(),
            sender: sender.clone(),
            latest: latest.clone(),
            notify: notify.clone(),
        };
        std::thread::spawn(sparksmith_core::library::standards::carried(move || {
            search_loop(&search, &search_jobs, debounce);
        }));
        Self {
            client,
            searches,
            sender,
            notify,
            events,
            latest,
            running: Mutex::default(),
        }
    }

    /// Run `request` as `work` on a thread of its own, ending an earlier
    /// one that still runs.
    fn run(
        &self,
        work: Work,
        request: impl FnOnce(&RegistryClient) -> RegistryEvent + Send + 'static,
    ) -> bool {
        let cancel = Cancel::default();
        if let Ok(mut running) = self.running.lock()
            && let Some(earlier) = running.insert(work, cancel.clone())
        {
            earlier.set();
        }
        let client = self.client.clone();
        let sender = self.sender.clone();
        let notify = self.notify.clone();
        std::thread::Builder::new()
            .name("registry-request".into())
            .spawn(sparksmith_core::library::standards::carried(move || {
                let event = cancel.scope(|| request(&client));
                if sender.send(event).is_ok() {
                    notify();
                }
            }))
            .is_ok()
    }

    fn stop(&self, work: Work) {
        if let Ok(mut running) = self.running.lock()
            && let Some(cancel) = running.remove(&work)
        {
            cancel.set();
        }
    }

    /// Stop the bundle asked for with `ticket`: its event says so.
    pub fn stop_bundle(&self, ticket: u64) {
        self.stop(Work::Bundle(ticket));
    }

    /// Stop reading the index.
    pub fn stop_sync(&self) {
        self.stop(Work::Sync);
    }

    /// Stop telling the registry of the sign-out, which this computer has
    /// done either way.
    pub fn stop_sign_out(&self) {
        self.stop(Work::SignOut);
    }

    pub fn client(&self) -> &Arc<RegistryClient> {
        &self.client
    }

    /// Ask for `text` as `generation` (larger than any before). Older
    /// searches still waiting are dropped; an older reply is never reported.
    pub fn search(&self, generation: u64, text: &str, limit: usize) {
        self.latest.fetch_max(generation, Ordering::SeqCst);
        let _ = self.searches.send(SearchJob::Search {
            generation,
            text: text.to_owned(),
            limit,
            nl: false,
        });
    }

    /// Ask for natural-language AI search (`POST /v1/search/nl`) as `generation`.
    pub fn search_nl(&self, generation: u64, text: &str, limit: usize) {
        self.latest.fetch_max(generation, Ordering::SeqCst);
        let _ = self.searches.send(SearchJob::Search {
            generation,
            text: text.to_owned(),
            limit,
            nl: true,
        });
    }

    /// End the debounce now, as if the person had stopped typing for its
    /// whole length: a test that starts the worker with a debounce of
    /// [`Duration::MAX`] decides when a burst of typing ends, so a busy
    /// machine cannot split one burst or merge two.
    #[cfg(test)]
    pub(crate) fn typing_paused(&self) {
        let _ = self.searches.send(SearchJob::Paused);
    }

    /// Drop every search asked so far (the palette closed): the request in
    /// flight ends.
    pub fn cancel(&self, generation: u64) {
        if self.latest.fetch_max(generation, Ordering::SeqCst) < generation {
            let _ = self.searches.send(SearchJob::Drop);
        }
    }

    pub fn bundle(&self, ticket: u64, library: LibraryId, root: SourceRevision) {
        let started = self.run(Work::Bundle(ticket), move |client| RegistryEvent::Bundle {
            ticket,
            library,
            root,
            result: client.bundle(library, root),
        });
        if !started {
            let result = Err("the download could not be started".into());
            let _ = self.sender.send(RegistryEvent::Bundle {
                ticket,
                library,
                root,
                result,
            });
        }
    }

    pub fn sync(&self) {
        if !self.run(Work::Sync, |client| RegistryEvent::Synced(client.sync())) {
            let result = Err("the index could not be read: no thread".into());
            let _ = self.sender.send(RegistryEvent::Synced(result));
        }
    }

    /// Read the kept sign-in and ask whose it is; signed in, mirror the
    /// account's private parts.
    pub fn read_account(&self) {
        self.account(Work::Account, |client| {
            AccountEvent::Read(client.refresh_account().map(|account| {
                if account.is_some() {
                    // Best effort: offline, the last mirrored ones stay.
                    let _ = client.sync_private();
                }
            }))
        });
    }

    /// Read "My parts".
    pub fn my_parts(&self) {
        self.parts(|client| client.my_parts());
    }

    fn parts(
        &self,
        request: impl FnOnce(
            &RegistryClient,
        ) -> Result<sparksmith_automation::session::online::MyParts, String>
        + Send
        + 'static,
    ) {
        if !self.run(Work::MyParts, |client| {
            RegistryEvent::MyParts(request(client))
        }) {
            let event =
                RegistryEvent::MyParts(Err("your parts could not be read: no thread".into()));
            if self.sender.send(event).is_ok() {
                (self.notify)();
            }
        }
    }

    /// Sign in as `client_name` (attempt `attempt`), on a thread of its
    /// own: the code arrives first, then the end. Setting `cancel` stops
    /// the polling.
    pub fn sign_in(&self, attempt: u64, client_name: String, cancel: Arc<AtomicBool>) {
        let sender = self.sender.clone();
        let notify = self.notify.clone();
        self.account(Work::Account, move |client| {
            // The person's Cancel ends a request in flight too.
            Cancel::from(cancel.clone()).scope(|| {
                let code = match client.start_sign_in(&client_name) {
                    Ok(code) => code,
                    Err(error) => {
                        return AccountEvent::SignedIn {
                            attempt,
                            result: Err(error),
                        };
                    }
                };
                let event = AccountEvent::Code {
                    attempt,
                    code: code.clone(),
                };
                if sender.send(RegistryEvent::Account(event)).is_ok() {
                    notify();
                }
                let result = client.wait_for_sign_in(&code, &cancel, &account::sleep_unless);
                if result.is_ok() {
                    // Best effort: the account's private parts for offline
                    // search and placing.
                    let _ = client.sync_private();
                }
                AccountEvent::SignedIn { attempt, result }
            })
        });
    }

    /// Sign out.
    pub fn sign_out(&self) {
        self.account(Work::SignOut, |client| {
            AccountEvent::SignedOut(client.sign_out())
        });
    }

    fn account(
        &self,
        work: Work,
        request: impl FnOnce(&RegistryClient) -> AccountEvent + Send + 'static,
    ) {
        if !self.run(work, |client| RegistryEvent::Account(request(client))) {
            let event = AccountEvent::Read(Err("could not start the sign-in's thread".into()));
            if self.sender.send(RegistryEvent::Account(event)).is_ok() {
                (self.notify)();
            }
        }
    }

    /// Events since the last call; a search reply that is no longer the
    /// newest is dropped here too.
    pub fn receive(&self) -> Vec<RegistryEvent> {
        let latest = self.latest.load(Ordering::SeqCst);
        let events: Vec<_> = self
            .events
            .try_iter()
            .filter(
                |e| !matches!(e, RegistryEvent::Search { generation, .. } if *generation != latest),
            )
            .collect();
        if let Ok(mut running) = self.running.lock() {
            for event in &events {
                if let RegistryEvent::Bundle { ticket, .. } = event {
                    running.remove(&Work::Bundle(*ticket));
                }
            }
        }
        events
    }
}

/// What a search's thread needs.
#[derive(Clone)]
struct Search {
    client: Arc<RegistryClient>,
    sender: Sender<RegistryEvent>,
    latest: Arc<AtomicU64>,
    notify: Arc<dyn Fn() + Send + Sync>,
}

impl Search {
    fn run(&self, generation: u64, text: String, limit: usize, nl: bool) {
        let started = Instant::now();
        let result = if nl {
            let req = SearchNlRequest {
                text: text.clone(),
                limit: Some(limit.max(1) as u64),
                category: None,
                include_snippets: false,
            };
            self.client
                .search_nl_with_versions(&req)
                .map(|(reply, versions)| {
                    let mut chips = reply.chips;
                    if !reply.intent.trim().is_empty() && !chips.contains(&reply.intent) {
                        chips.insert(0, reply.intent);
                    }
                    let results = reply
                        .results
                        .into_iter()
                        .enumerate()
                        .filter_map(|(i, row)| {
                            let ver = versions.get(i).and_then(Clone::clone);
                            online_row(row.hit, row.id, row.review, ver)
                        })
                        .collect();
                    OnlineReport {
                        source: self.client.host.clone(),
                        snapshot: reply.snapshot,
                        chips,
                        total: reply.total,
                        results,
                        offline: None,
                        took_us: reply.took_us,
                    }
                })
        } else {
            self.client.search(&text, limit, 0)
        };
        let round_trip_ms = started.elapsed().as_secs_f64() * 1000.0;
        // A newer search was asked while this one ran: drop its reply.
        if generation != self.latest.load(Ordering::SeqCst) {
            return;
        }
        let event = RegistryEvent::Search {
            generation,
            text,
            result,
            round_trip_ms,
        };
        if self.sender.send(event).is_ok() {
            (self.notify)();
        }
    }
}

fn search_loop(search: &Search, jobs: &Receiver<SearchJob>, debounce: Duration) {
    /// The request in flight, ended when a newer is asked or none is left.
    #[derive(Default)]
    struct InFlight(Cancel);
    impl Drop for InFlight {
        fn drop(&mut self) {
            self.0.set();
        }
    }
    let mut in_flight = InFlight::default();
    while let Ok(mut job) = jobs.recv() {
        // Debounce: wait for typing to pause, keeping only the newest.
        loop {
            match jobs.recv_timeout(debounce) {
                #[cfg(test)]
                Ok(SearchJob::Paused) => break,
                Ok(newer) => job = newer,
                Err(RecvTimeoutError::Timeout) => break,
                Err(RecvTimeoutError::Disconnected) => return,
            }
        }
        in_flight.0.set();
        in_flight = InFlight::default();
        let SearchJob::Search {
            generation,
            text,
            limit,
            nl,
        } = job
        else {
            continue;
        };
        if generation != search.latest.load(Ordering::SeqCst) {
            continue;
        }
        let (own, cancel) = (search.clone(), in_flight.0.clone());
        let text_shown = text.clone();
        let started = std::thread::Builder::new()
            .name("registry-search".into())
            .spawn(sparksmith_core::library::standards::carried(move || {
                cancel.scope(|| own.run(generation, text, limit, nl));
            }));
        if let Err(error) = started {
            let _ = search.sender.send(RegistryEvent::Search {
                generation,
                text: text_shown,
                result: Err(format!("the search could not be started: {error}")),
                round_trip_ms: 0.0,
            });
            (search.notify)();
        }
    }
}

#[cfg(test)]
#[path = "registry_tests.rs"]
mod tests;

#[cfg(test)]
mod hub_nl_cache_tests {
    use super::*;
    use crate::model::keys::Store;
    use crate::model::keys::memory::Memory;
    use sparksmith_core::catalog::{MatchTier, source_catalog};
    use sparksmith_core::ids::{DefinitionKind, DefinitionRef};
    use sparksmith_hub_contract::ai::{SearchNlReply, SearchNlRow};
    use sparksmith_hub_contract::documents::{ShardEntry, ShardInfo};
    use sparksmith_hub_contract::hash::bytes_hash;
    use sparksmith_hub_contract::version::FORMAT;
    use std::io::{Read, Write};
    use std::net::TcpListener;

    type TestResult = std::result::Result<(), Box<dyn std::error::Error>>;

    fn fixture_shard() -> Result<(Arc<Shard>, Hit), Box<dyn std::error::Error>> {
        let library_id = LibraryId(0x5eed);
        let library =
            sparksmith_core::catalog::synthetic::project_with_parts(1, &NewBoard::fixture())?
                .library;
        let part = library.parts.first().ok_or("no synthetic part")?;
        let root = DefinitionRef {
            kind: DefinitionKind::Part,
            id: part.id,
            revision: part.revision,
        };
        let fresh: Vec<SourceLineageId> = (0..64).map(|i| SourceLineageId(0xa000 + i)).collect();
        let plan = sparksmith_core::library::import::export(
            &library,
            root,
            library_id,
            "Fixture Hub",
            &fresh,
        )?;
        let mut catalog = source_catalog(library_id, "Fixture Hub", &plan.bundle.records)?;
        for entry in &mut catalog.entries {
            entry.source = Source::Online(library_id);
        }
        let first_entry = catalog
            .entries
            .iter()
            .find(|e| e.source_lineage.is_some())
            .cloned()
            .ok_or("no entry with source_lineage")?;
        let entries = catalog
            .entries
            .iter()
            .filter_map(|e| e.source_lineage)
            .map(|lineage| ShardEntry {
                lineage,
                id: format!("fixture/{lineage}"),
                review: "reviewed".into(),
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
        let shard = Arc::new(Shard {
            format: FORMAT,
            catalog,
            entries,
        });
        let hit = Hit {
            entry: first_entry,
            tier: MatchTier::Filter,
            favourite: false,
            matched: Vec::new(),
        };
        Ok((shard, hit))
    }

    #[test]
    fn synced_caches_offline_catalog_index_across_searches() -> TestResult {
        let _standards = sparksmith_core::library::standards::Context::fixture()?.enter();
        let (shard, _) = fixture_shard()?;
        let shard_bytes = serde_json::to_vec(&*shard)?;
        let synced = Synced {
            index: RegistryIndex {
                format: FORMAT,
                snapshot: "snap-1".into(),
                shards: vec![ShardInfo {
                    library: shard.catalog.library,
                    name: shard.catalog.name.clone(),
                    sha256: bytes_hash(&shard_bytes),
                    entries: shard.catalog.entries.len(),
                }],
            },
            shards: vec![shard],
            fetched: 1_765_000_000,
            offline: true,
            cached_index: Arc::new(Mutex::new(None)),
        };

        let store = Arc::new(Memory::default());
        let client = RegistryClient::with_store("http://127.0.0.1:9", None, store)?;
        let kept = client.keep(synced);

        let first = client.offline_search("", 10, 0)?;
        assert!(!first.results.is_empty(), "offline search should find hits");
        let idx1 = kept.catalog_index()?;

        let second = client.offline_search("resistor", 10, 0)?;
        assert_eq!(second.snapshot, "snap-1");
        let idx2 = kept.catalog_index()?;

        assert!(
            Arc::ptr_eq(&idx1, &idx2),
            "Synced::catalog_index must reuse the cached Arc<Index> across offline searches"
        );
        Ok(())
    }

    fn spawn_nl_server(
        responses: Vec<(u16, Vec<u8>)>,
    ) -> std::io::Result<(String, std::thread::JoinHandle<()>)> {
        let listener = TcpListener::bind("127.0.0.1:0")?;
        let url = format!("http://{}", listener.local_addr()?);
        let handle = std::thread::spawn(move || {
            for (status, body) in responses {
                let Ok((mut stream, _)) = listener.accept() else {
                    break;
                };
                let mut req = Vec::new();
                let mut chunk = [0u8; 4096];
                let mut expected_total: Option<usize> = None;
                while let Ok(n) = stream.read(&mut chunk) {
                    if n == 0 {
                        break;
                    }
                    req.extend_from_slice(&chunk[..n]);
                    if expected_total.is_none()
                        && let Some(hdr_end) = req.windows(4).position(|w| w == b"\r\n\r\n")
                    {
                        let headers = String::from_utf8_lossy(&req[..hdr_end]);
                        let content_len = headers
                            .lines()
                            .find_map(|l| {
                                let (k, v) = l.split_once(':')?;
                                k.eq_ignore_ascii_case("content-length")
                                    .then(|| v.trim().parse::<usize>().ok())?
                            })
                            .unwrap_or(0);
                        expected_total = Some(hdr_end + 4 + content_len);
                    }
                    if expected_total.is_some_and(|need| req.len() >= need) {
                        break;
                    }
                }
                let reason = match status {
                    200 => "OK",
                    402 => "Payment Required",
                    403 => "Forbidden",
                    404 => "Not Found",
                    _ => "Error",
                };
                let head = format!(
                    "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                let _ = stream.write_all(head.as_bytes());
                let _ = stream.write_all(&body);
                let _ = stream.flush();
            }
        });
        Ok((url, handle))
    }

    #[test]
    fn online_source_search_nl_wires_to_endpoint_and_falls_back_cleanly() -> TestResult {
        let _standards = sparksmith_core::library::standards::Context::fixture()?.enter();
        let (_, hit) = fixture_shard()?;

        // 1. Signed out -> Ok(None) with zero network traffic.
        let store = Arc::new(Memory::default());
        let signed_out = RegistryClient::with_store("http://127.0.0.1:9", None, store)?;
        assert_eq!(
            OnlineSource::search_nl(&signed_out, "low noise 3.3V LDO", 10)?,
            None
        );

        // 2. Signed in -> HTTP 200 returns OnlineNlReport; 402/403/404 fall back cleanly to Ok(None).
        let reply = SearchNlReply {
            format: FORMAT,
            snapshot: "snap-nl".into(),
            query: "3.3V 500mA LDO".into(),
            chips: vec!["3.3V".into(), "LDO".into()],
            intent: "3.3V low-dropout regulator".into(),
            total: 1,
            results: vec![SearchNlRow {
                hit,
                id: "fixture/resistor".into(),
                review: "reviewed".into(),
                reasons: vec!["matches 3.3V".into()],
                snippet: None,
            }],
            fell_back: false,
            cached: false,
            cost_neur: 0,
            balance_neur: None,
            took_us: 1200,
        };
        let ok_body = serde_json::to_vec(&reply)?;
        let err_body = br#"{"error":{"code":"ai.no_credit","message":"no credit"}}"#.to_vec();
        let (url, handle) = spawn_nl_server(vec![
            (200, ok_body),
            (402, err_body.clone()),
            (403, err_body.clone()),
            (404, err_body),
        ])?;

        let store = Arc::new(Memory::default());
        store.set(account::SERVICE, &url, "tok_nl_test")?;
        let client = RegistryClient::with_store(&url, None, store)?;

        let nl = OnlineSource::search_nl(&client, "low noise 3.3V LDO", 10)?
            .ok_or("expected Some(OnlineNlReport) on HTTP 200")?;
        assert_eq!(nl.interpreted_query.as_deref(), Some("3.3V 500mA LDO"));
        assert_eq!(nl.report.results.len(), 1);
        assert_eq!(nl.report.results[0].id, "fixture/resistor");
        assert_eq!(nl.report.snapshot, "snap-nl");

        assert_eq!(
            OnlineSource::search_nl(&client, "low noise 3.3V LDO", 10)?,
            None,
            "HTTP 402 must fall back to Ok(None)"
        );
        assert_eq!(
            OnlineSource::search_nl(&client, "low noise 3.3V LDO", 10)?,
            None,
            "HTTP 403 must fall back to Ok(None)"
        );
        assert_eq!(
            OnlineSource::search_nl(&client, "low noise 3.3V LDO", 10)?,
            None,
            "HTTP 404 must fall back to Ok(None)"
        );
        let _ = handle.join();

        // 3. Offline / unreachable server -> Ok(None).
        let dead_listener = TcpListener::bind("127.0.0.1:0")?;
        let dead_url = format!("http://{}", dead_listener.local_addr()?);
        drop(dead_listener);
        let offline_store = Arc::new(Memory::default());
        offline_store.set(account::SERVICE, &dead_url, "tok_offline_test")?;
        let offline_client = RegistryClient::with_store(&dead_url, None, offline_store)?;
        assert_eq!(
            OnlineSource::search_nl(&offline_client, "low noise 3.3V LDO", 10)?,
            None,
            "unreachable server must fall back to Ok(None)"
        );
        Ok(())
    }

    #[test]
    fn f7_extract_row_published_versions_reads_row_metadata_only() {
        let payload = br#"{
            "format": 1,
            "results": [
                {"id": "acme/sensor", "version": "2.1.0", "hit": {"entry": {"fields": [{"label": "version", "text": "9.9.9"}]}}},
                {"id": "acme/reg", "published_version": "1.4.2", "hit": {}},
                {"id": "acme/spoofed", "hit": {"entry": {"fields": [{"label": "version", "text": "2.1.0"}]}}},
                {"id": "acme/blank", "version": "   ", "hit": {}}
            ]
        }"#;
        assert_eq!(
            extract_row_published_versions(payload),
            vec![
                Some("2.1.0".to_owned()),
                Some("1.4.2".to_owned()),
                None,
                None,
            ]
        );
    }
}
