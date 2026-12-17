//! The online parts registry as a library source of the desktop
//! (registry R0 §10; Settings › Libraries turns it on). Searches and
//! bundle reads run on the registry worker's threads
//! (`sparksmith_assist::registry`): the palette asks with a generation and
//! only the newest reply ever comes back. A registry part is placed like a
//! folder's: its bundle, checked against the registry's content hashes (and
//! mirrored), goes to the same `library.place_from` as one undo step.
//!
//! Downloading part data needs a free account: Settings › Libraries signs
//! in with a code the person confirms in the browser, polled on the
//! worker's own thread, and signs out ([`OnlineLibrary::sign_in`]).
//!
//! Signed in, "My parts" lists the parts the person published, with their
//! visibility, trust and gate state, and makes a private one public or
//! withdraws a public one, each after the person confirmed it
//! ([`OnlineLibrary::part_action`]).
use crate::document_version::DocumentVersion;
use crate::library_sources::{BundlePurpose, FolderPick, ReadBundle};
use sparksmith_assist::registry::account::{self, DeviceCode, Known};
use sparksmith_assist::registry::{
    AccountEvent, DEBOUNCE, RegistryClient, RegistryEvent, RegistryWorker, SearchNlReply,
    SearchNlRequest,
};
use sparksmith_assist::settings::Network;
use sparksmith_automation::session::online::{MyParts, OnlineNlReport, OnlineReport, OnlineSource};
use sparksmith_core::catalog::Hit;
use sparksmith_core::library::bundle::SourceRevision;
use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

/// Open an `http(s)` page in the system browser, without waiting for it;
/// whether it was handed over. Anything else is refused. The app's one
/// way to a browser: egui's own `open_url` is dropped here (egui-winit
/// is built without its browser feature). Under test nothing is
/// started; the address is kept for [`opened`].
pub fn open_in_browser(url: &str) -> bool {
    let plain = url.chars().all(|c| c.is_ascii_graphic());
    if !plain || !(url.starts_with("https://") || url.starts_with("http://")) {
        return false;
    }
    #[cfg(test)]
    {
        OPENED.with(|opened| opened.borrow_mut().push(url.to_owned()));
        true
    }
    #[cfg(not(test))]
    open_spawned(url)
}

#[cfg(test)]
thread_local! {
    static OPENED: std::cell::RefCell<Vec<String>> = const { std::cell::RefCell::new(Vec::new()) };
}

/// The addresses this test's thread handed to the browser, taken.
#[cfg(test)]
pub fn opened() -> Vec<String> {
    OPENED.with(|opened| std::mem::take(&mut *opened.borrow_mut()))
}

#[cfg(not(test))]
fn open_spawned(url: &str) -> bool {
    let mut command = if cfg!(target_os = "macos") {
        std::process::Command::new("open")
    } else if cfg!(target_os = "windows") {
        std::process::Command::new("explorer")
    } else {
        std::process::Command::new("xdg-open")
    };
    // Spawned, never waited on: a slow browser cannot block the UI.
    command.arg(url).spawn().is_ok()
}

/// Rows one palette search asks the registry for.
pub const ONLINE_ROWS: usize = 30;

/// A finished palette search.
#[derive(Clone, Debug)]
pub struct OnlineSearch {
    pub generation: u64,
    pub text: String,
    pub result: Result<OnlineReport, String>,
}

/// How the registry's index stands.
#[derive(Clone, Debug, PartialEq)]
pub enum OnlineStatus {
    Syncing,
    /// Searchable; `offline` names the mirror's index date.
    Ready {
        entries: usize,
        offline: Option<String>,
    },
    Failed(String),
}

/// The sign-in as Settings shows it.
#[derive(Clone, Debug)]
pub enum AccountView {
    /// The kept sign-in is being read.
    Reading,
    SignedOut,
    /// Asking the registry for a code.
    Requesting,
    /// Waiting for the person to confirm `code` in the browser.
    Code(Box<DeviceCode>),
    /// Signed in; the account's name or email once known.
    SignedIn(Option<String>),
    SigningOut,
}

/// A button of the registry's pressed in Settings › Libraries.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AccountAction {
    SignIn,
    Cancel,
    SignOut,
    /// Stop telling the registry of the sign-out.
    StopSignOut,
    /// Read the registry's index again, or stop reading it.
    ReadIndex,
    StopIndex,
    /// Open the sign-in page with the code filled in.
    OpenBrowser(String),
    /// Copy the sign-in code.
    Copy(String),
    /// Read "My parts" (again).
    ReadMyParts,
    /// Ask to confirm a change to one of the person's parts.
    Confirm(PartAction),
    /// Confirmed: do it.
    Part(PartAction),
    /// Not confirmed.
    CancelPart,
}

/// A change to one of the person's own published parts, by entry id.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PartAction {
    /// Private or unlisted to public: for good.
    MakePublic(String),
    /// A public part: out of search, no new downloads.
    Withdraw(String),
}

impl PartAction {
    /// What the person confirms, in plain words: the words an agent's call
    /// asks in.
    pub fn question(&self, registry: &str) -> String {
        use sparksmith_automation::session::online_parts::{make_public_words, withdraw_words};
        match self {
            Self::MakePublic(id) => make_public_words(id, registry),
            Self::Withdraw(id) => withdraw_words(id, registry),
        }
    }

    /// The session call that makes the change.
    pub fn call(&self) -> (&'static str, serde_json::Value) {
        match self {
            Self::MakePublic(id) => (
                "library.set_part_visibility",
                serde_json::json!({"id": id, "visibility": "public"}),
            ),
            Self::Withdraw(id) => ("library.withdraw_part", serde_json::json!({"id": id})),
        }
    }
}

/// "My parts" as Settings shows it.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum MyPartsView {
    /// Not asked for yet.
    #[default]
    Unread,
    /// Being read, or a change being made.
    Reading,
    Read(MyParts),
    Failed(String),
}

/// A sign-in under way.
struct Attempt {
    number: u64,
    cancel: Arc<AtomicBool>,
    code: Option<DeviceCode>,
}

impl Drop for OnlineLibrary {
    /// A registry turned off or changed stops polling its sign-in.
    fn drop(&mut self) {
        self.cancel_sign_in();
    }
}

/// One configured, turned-on registry.
pub struct OnlineLibrary {
    worker: RegistryWorker,
    tickets: BTreeMap<u64, (FolderPick, BundlePurpose, DocumentVersion)>,
    next: u64,
    status: OnlineStatus,
    attempt: Option<Attempt>,
    attempts: u64,
    signing_out: bool,
    /// What the last sign-in or sign-out said, and whether it is a problem.
    account_note: Option<(String, bool)>,
    my_parts: MyPartsView,
}

impl OnlineLibrary {
    /// Start the registry at `url`, mirrored under `cache`, and sync its
    /// index in the background. `repaint` asks for a frame when something
    /// arrives; `network` is how long its requests may hear nothing.
    pub fn start(
        url: &str,
        cache: Option<&Path>,
        repaint: Option<egui::Context>,
        network: Network,
    ) -> Result<Self, String> {
        let client = Arc::new(RegistryClient::new(url, cache)?);
        client.set_network(network);
        let notify: Arc<dyn Fn() + Send + Sync> = Arc::new(move || {
            if let Some(ctx) = &repaint {
                ctx.request_repaint();
            }
        });
        let worker = RegistryWorker::start(client, DEBOUNCE, notify);
        worker.sync();
        worker.read_account();
        Ok(Self {
            worker,
            tickets: BTreeMap::new(),
            next: 0,
            status: OnlineStatus::Syncing,
            attempt: None,
            attempts: 0,
            signing_out: false,
            account_note: None,
            my_parts: MyPartsView::Unread,
        })
    }

    /// The sign-in as Settings shows it.
    pub fn account(&self) -> AccountView {
        if let Some(attempt) = &self.attempt {
            return match &attempt.code {
                Some(code) => AccountView::Code(Box::new(code.clone())),
                None => AccountView::Requesting,
            };
        }
        if self.signing_out {
            return AccountView::SigningOut;
        }
        match self.worker.client().known() {
            None => AccountView::Reading,
            Some(Known::SignedOut) => AccountView::SignedOut,
            Some(Known::SignedIn(account)) => AccountView::SignedIn(
                account
                    .map(|a| a.label().to_owned())
                    .filter(|l| !l.trim().is_empty()),
            ),
        }
    }

    /// The signed-in handle (`@publisher` when known, else the account label),
    /// or `None` when signed out or not yet read.
    pub fn signed_in_handle(&self) -> Option<String> {
        match self.worker.client().known() {
            Some(Known::SignedIn(account)) => {
                let handle = account.and_then(|a| {
                    if let Some(p) = a.publisher {
                        Some(format!("@{}", p.slug))
                    } else {
                        let label = a.label().trim();
                        (!label.is_empty()).then(|| label.to_owned())
                    }
                });
                Some(handle.unwrap_or_else(|| "Account".into()))
            }
            _ => None,
        }
    }

    /// The signed-in account's personal publisher slug once known:
    /// - `Some(Some(slug))` when the account has a publisher handle,
    /// - `Some(None)` when the signed-in account has not claimed a handle yet,
    /// - `None` when signed out or still reading account state.
    pub fn account_publisher(&self) -> Option<Option<String>> {
        match self.worker.client().known() {
            Some(Known::SignedIn(Some(account))) => {
                Some(account.publisher.map(|p| p.slug.as_str().to_owned()))
            }
            _ => None,
        }
    }

    /// Whether the online library is reachable (neither offline nor failed).
    pub fn is_connected(&self) -> bool {
        !matches!(
            self.status,
            OnlineStatus::Ready {
                offline: Some(_),
                ..
            } | OnlineStatus::Failed(_)
        )
    }

    /// Re-read the kept sign-in and refresh account details in the background.
    pub fn refresh_account(&self) {
        self.worker.read_account();
    }

    /// What the last sign-in or sign-out said, and whether it is a problem.
    pub fn account_note(&self) -> Option<&(String, bool)> {
        self.account_note.as_ref()
    }

    /// Whether this registry may be signed in to (HTTPS, or this computer).
    pub fn may_sign_in(&self) -> bool {
        self.worker.client().may_sign_in()
    }

    /// Start signing in: a code comes back to show, and the registry is
    /// polled until the person confirms it in the browser.
    pub fn sign_in(&mut self) {
        if let Some(old) = self.attempt.take() {
            old.cancel.store(true, Ordering::SeqCst);
        }
        self.attempts = self.attempts.wrapping_add(1);
        let cancel = Arc::new(AtomicBool::new(false));
        self.worker
            .sign_in(self.attempts, account::client_name(), cancel.clone());
        self.attempt = Some(Attempt {
            number: self.attempts,
            cancel,
            code: None,
        });
        self.account_note = None;
    }

    /// Stop waiting for the registry to know of the sign-out: this computer
    /// is signed out either way.
    pub fn stop_sign_out(&self) {
        self.worker.stop_sign_out();
    }

    /// Read the index again.
    pub fn sync(&mut self) {
        self.status = OnlineStatus::Syncing;
        self.worker.sync();
    }

    /// Stop reading the index.
    pub fn stop_sync(&self) {
        self.worker.stop_sync();
    }

    /// Whether a part's data is being fetched to place or import it.
    pub fn downloading(&self) -> bool {
        !self.tickets.is_empty()
    }

    /// Stop fetching parts' data: each says it was stopped.
    pub fn stop_downloads(&self) {
        for ticket in self.tickets.keys() {
            self.worker.stop_bundle(*ticket);
        }
    }

    /// Stop waiting for the sign-in.
    pub fn cancel_sign_in(&mut self) {
        if let Some(attempt) = self.attempt.take() {
            attempt.cancel.store(true, Ordering::SeqCst);
        }
        self.account_note = None;
    }

    /// Sign out: the registry revokes the token and the keychain forgets it.
    pub fn sign_out(&mut self) {
        self.cancel_sign_in();
        self.signing_out = true;
        self.my_parts = MyPartsView::Unread;
        self.worker.sign_out();
    }

    /// "My parts" as it stands.
    pub fn my_parts(&self) -> &MyPartsView {
        &self.my_parts
    }

    /// Read "My parts" (again).
    pub fn read_my_parts(&mut self) {
        self.my_parts = MyPartsView::Reading;
        self.worker.my_parts();
    }

    /// A change the person confirmed is under way (the window runs it
    /// through the session); the list is read again when it ends.
    pub fn part_started(&mut self) {
        self.my_parts = MyPartsView::Reading;
    }

    fn account_event(&mut self, event: AccountEvent) {
        let current = |attempt: u64, held: &Option<Attempt>| {
            held.as_ref().is_some_and(|a| a.number == attempt)
        };
        match event {
            AccountEvent::Read(Ok(())) => {}
            AccountEvent::Read(Err(error)) => self.account_note = Some((error, true)),
            AccountEvent::Code { attempt, code } => {
                if current(attempt, &self.attempt)
                    && let Some(held) = &mut self.attempt
                {
                    held.code = Some(code);
                }
            }
            AccountEvent::SignedIn { attempt, result } => {
                if !current(attempt, &self.attempt) {
                    return;
                }
                self.attempt = None;
                self.account_note = match result {
                    Ok(_) => None,
                    Err(error) => Some((error, true)),
                };
            }
            AccountEvent::SignedOut(result) => {
                self.signing_out = false;
                self.account_note = match result {
                    Ok(out) => out.problem.map(|problem| {
                        (
                            format!(
                                "Signed out on this computer. The online library could not be \
                                 told ({problem}); revoke the sign-in on your account page."
                            ),
                            false,
                        )
                    }),
                    Err(error) => Some((error, true)),
                };
            }
        }
    }

    /// The registry's display name: its host.
    pub fn name(&self) -> String {
        self.worker.client().host().to_owned()
    }

    pub fn status(&self) -> &OnlineStatus {
        &self.status
    }

    /// The blocking client, for work already off the UI thread (previews,
    /// the chat's session).
    pub fn client(&self) -> Arc<RegistryClient> {
        self.worker.client().clone()
    }

    /// Search `text` as `generation`; older replies are dropped.
    pub fn search(&self, generation: u64, text: &str) {
        self.worker.search(generation, text, ONLINE_ROWS);
    }

    /// Natural-language AI search (`POST /v1/search/nl`) as `generation`.
    pub fn search_nl_async(&self, generation: u64, text: &str) {
        self.worker.search_nl(generation, text, ONLINE_ROWS);
    }

    /// Tier-2 natural-language search (`OnlineSource::search_nl`, `parts-contract 1.7`).
    /// Returns `Ok(None)` when signed out, offline, or when the server declines
    /// NL search (401/402/403/404) so callers degrade cleanly to lexical/offline search.
    pub fn search_nl(&self, text: &str, limit: usize) -> Result<Option<OnlineNlReport>, String> {
        OnlineSource::search_nl(self.worker.client().as_ref(), text, limit)
    }

    /// Connected hybrid natural-language search returning the raw
    /// [`SearchNlReply`] (`intent`, `reasons`, `snippet`, `cost_neur`, `cached`).
    #[allow(dead_code)]
    pub fn search_nl_reply(&self, text: &str, limit: usize) -> Result<SearchNlReply<Hit>, String> {
        let request = SearchNlRequest {
            text: text.to_owned(),
            limit: Some(limit.max(1) as u64),
            category: None,
            include_snippets: true,
        };
        self.worker.client().search_nl(&request)
    }

    /// Drop every search asked up to `generation`.
    pub fn cancel(&self, generation: u64) {
        self.worker.cancel(generation);
    }

    /// Fetch a registry root's bundle for `purpose`; it comes back from
    /// [`Self::receive`] as a [`ReadBundle`].
    pub fn bundle(&mut self, pick: FolderPick, purpose: BundlePurpose, version: DocumentVersion) {
        self.next = self.next.wrapping_add(1);
        let root = SourceRevision {
            lineage: pick.lineage,
            revision: pick.revision,
        };
        self.worker.bundle(self.next, pick.library, root);
        self.tickets.insert(self.next, (pick, purpose, version));
    }

    /// What arrived: the newest palette search and finished bundle reads.
    pub fn receive(&mut self) -> (Vec<OnlineSearch>, Vec<ReadBundle>) {
        let mut searches = Vec::new();
        let mut bundles = Vec::new();
        for event in self.worker.receive() {
            match event {
                RegistryEvent::Search {
                    generation,
                    text,
                    result,
                    ..
                } => searches.push(OnlineSearch {
                    generation,
                    text,
                    result,
                }),
                RegistryEvent::Bundle { ticket, result, .. } => {
                    if let Some((pick, purpose, version)) = self.tickets.remove(&ticket) {
                        let name = pick.name.clone();
                        bundles.push(ReadBundle {
                            version,
                            pick,
                            purpose,
                            result: result.map_err(|e| format!("Fetching {name} failed: {e}")),
                        });
                    }
                }
                RegistryEvent::Synced(result) => {
                    self.status = match result {
                        Ok(synced) => OnlineStatus::Ready {
                            entries: synced.shards.iter().map(|s| s.catalog.entries.len()).sum(),
                            offline: synced
                                .offline
                                .then(|| sparksmith_assist::registry::index_date(synced.fetched)),
                        },
                        Err(error) => OnlineStatus::Failed(error),
                    };
                }
                RegistryEvent::Account(event) => self.account_event(event),
                RegistryEvent::MyParts(result) => {
                    self.my_parts = match result {
                        Ok(parts) => MyPartsView::Read(parts),
                        Err(error) => MyPartsView::Failed(error),
                    };
                }
            }
        }
        (searches, bundles)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn online_library_search_nl_falls_back_cleanly_when_offline_or_signed_out()
    -> Result<(), Box<dyn std::error::Error>> {
        let online = OnlineLibrary::start("http://127.0.0.1:9", None, None, Network::NO_LIMITS)?;
        assert_eq!(
            online.search_nl("low noise 3.3V regulator", 10)?,
            None,
            "search_nl must fall back cleanly to Ok(None) when unsigned-in/offline"
        );
        Ok(())
    }
}
