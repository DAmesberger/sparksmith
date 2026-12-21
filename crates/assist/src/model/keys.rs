//! API keys: from the system keychain per connection, or from a named
//! environment variable for the CLI. A key lives in memory only; [`Secret`]
//! has no way to reach a file, a log or a recording by accident.
use super::Endpoint;
use crate::{Error, Result};
use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock, RwLock};

/// The keychain service every Sparksmith model key is stored under; the entry
/// is the connection's base URL, so a key is only ever used for its endpoint.
const SERVICE: &str = "sparksmith-llm";

/// A key in memory. It is not `Serialize`, and its `Debug` shows nothing.
#[derive(Clone)]
pub struct Secret(String);

impl std::fmt::Debug for Secret {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Secret([redacted])")
    }
}

impl Secret {
    /// `None` when the text is blank.
    pub fn new(text: &str) -> Option<Self> {
        let text = text.trim();
        (!text.is_empty()).then(|| Self(text.to_owned()))
    }

    /// The key, for the one request header that carries it.
    pub(crate) fn expose(&self) -> &str {
        &self.0
    }

    /// `text` with every occurrence of the key removed.
    pub(crate) fn redact(&self, text: &str) -> String {
        text.replace(&self.0, "[redacted]")
    }
}

/// Where a connection's key comes from.
#[derive(Clone, Debug, PartialEq, Eq, Default)]
pub enum KeySource {
    /// A local server that takes no key.
    #[default]
    None,
    /// A named environment variable (the CLI).
    Env(String),
    /// The system keychain's entry for this connection's endpoint.
    Keychain,
    /// The signed-in Sparksmith account bearer token stored in the system
    /// keychain under [`crate::registry::account::SERVICE`] for `registry_url`.
    SparksmithAccount { registry_url: String },
}

impl KeySource {
    /// The key, refused before it is read when the endpoint may not have
    /// one. A missing key names where it was looked for, never a value.
    pub fn resolve(&self, endpoint: &Endpoint) -> Result<Option<Secret>> {
        match self {
            Self::None => Ok(None),
            Self::Env(name) => {
                endpoint.check_key_allowed()?;
                let value = std::env::var(name).unwrap_or_default();
                Secret::new(&value)
                    .map(Some)
                    .ok_or_else(|| Error::Config(format!("{name} is not set")))
            }
            Self::Keychain => {
                endpoint.check_key_allowed()?;
                keychain_get(endpoint)?.map(Some).ok_or_else(|| {
                    Error::Config(format!(
                        "no key in the system keychain for {}",
                        endpoint.base()
                    ))
                })
            }
            Self::SparksmithAccount { registry_url } => {
                endpoint.check_sparksmith_account_allowed(registry_url)?;
                account_token_get(registry_url)?.map(Some).ok_or_else(|| {
                    Error::Config(
                        "Sign in to your Sparksmith account in Settings › Libraries to use built-in AI."
                            .into(),
                    )
                })
            }
        }
    }
}

/// The keychain, by service and entry; [`Keychain`] is the system's. The
/// online library's sign-in keeps its token through the same trait under
/// its own service (`registry::account`).
pub(crate) trait Store: Send + Sync {
    fn get(&self, service: &str, account: &str) -> Result<Option<String>>;
    fn set(&self, service: &str, account: &str, text: &str) -> Result<()>;
    /// Whether there was an entry.
    fn delete(&self, service: &str, account: &str) -> Result<bool>;
}

#[derive(Clone, Debug)]
enum CachedEntry {
    Present(Secret),
    Missing,
    Denied(String),
}

impl CachedEntry {
    fn to_result(&self) -> Result<Option<String>> {
        match self {
            Self::Present(secret) => Ok(Some(secret.expose().to_owned())),
            Self::Missing => Ok(None),
            Self::Denied(msg) => Err(Error::Config(msg.clone())),
        }
    }
}

struct KeychainCache {
    entries: RwLock<HashMap<(String, String), CachedEntry>>,
    /// Serializes cache-miss lookups and mutations so concurrent callers never
    /// trigger stacked OS keyring prompts.
    flight: Mutex<()>,
    /// Monotonic invalidation counter so an in-flight read never writes stale
    /// data back after `clear_keychain_cache()` or `invalidate_keychain_cache()`.
    generation: AtomicU64,
}

impl KeychainCache {
    fn new() -> Self {
        Self {
            entries: RwLock::new(HashMap::new()),
            flight: Mutex::new(()),
            generation: AtomicU64::new(0),
        }
    }

    fn clear(&self) {
        self.generation.fetch_add(1, Ordering::SeqCst);
        if let Ok(mut guard) = self.entries.write() {
            guard.clear();
        }
    }

    fn invalidate(&self, service: &str, account: &str) {
        self.generation.fetch_add(1, Ordering::SeqCst);
        if let Ok(mut guard) = self.entries.write() {
            guard.remove(&(service.to_owned(), account.to_owned()));
        }
    }
}

/// Process-wide in-memory cache for OS keychain lookups so macOS never prompts
/// repeatedly for the same `(service, account)` entry during a session.
/// Invalidated cleanly on `set()`, `delete()`, or explicit `clear_keychain_cache()`.
static KEYCHAIN_CACHE: OnceLock<KeychainCache> = OnceLock::new();

fn cache() -> &'static KeychainCache {
    KEYCHAIN_CACHE.get_or_init(KeychainCache::new)
}

/// Clear every cached OS keychain entry in this process (e.g., on sign-out).
pub fn clear_keychain_cache() {
    cache().clear();
}

/// Drop one cached `(service, account)` entry so the next read queries the OS keychain.
pub fn invalidate_keychain_cache(service: &str, account: &str) {
    cache().invalidate(service, account);
}

/// A caching [`Store`] wrapper that hits the inner store at most once per
/// `(service, account)` until invalidated by [`Store::set`] or [`Store::delete`],
/// serializing concurrent cache misses (single-flight) and memoizing OS keyring
/// errors (e.g. user denied / keychain locked) so a denied prompt never loops.
struct CachedStore<'a, S: Store> {
    inner: &'a S,
    cache: &'a KeychainCache,
}

impl<S: Store> Store for CachedStore<'_, S> {
    fn get(&self, service: &str, account: &str) -> Result<Option<String>> {
        let key = (service.to_owned(), account.to_owned());
        if let Ok(guard) = self.cache.entries.read()
            && let Some(cached) = guard.get(&key)
        {
            return cached.to_result();
        }
        let _flight = self
            .cache
            .flight
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        // Double-checked locking: another thread may have populated the cache
        // while we waited on the single-flight lock.
        if let Ok(guard) = self.cache.entries.read()
            && let Some(cached) = guard.get(&key)
        {
            return cached.to_result();
        }
        let gen_before = self.cache.generation.load(Ordering::SeqCst);
        match self.inner.get(service, account) {
            Ok(fetched) => {
                let entry = match fetched.as_deref().and_then(Secret::new) {
                    Some(secret) => CachedEntry::Present(secret),
                    None => CachedEntry::Missing,
                };
                if self.cache.generation.load(Ordering::SeqCst) == gen_before
                    && let Ok(mut guard) = self.cache.entries.write()
                {
                    guard.insert(key, entry);
                }
                Ok(fetched)
            }
            Err(err) => {
                let msg = match &err {
                    Error::Config(m) => m.clone(),
                    other => other.to_string(),
                };
                if self.cache.generation.load(Ordering::SeqCst) == gen_before
                    && let Ok(mut guard) = self.cache.entries.write()
                {
                    guard.insert(key, CachedEntry::Denied(msg));
                }
                Err(err)
            }
        }
    }

    fn set(&self, service: &str, account: &str, text: &str) -> Result<()> {
        let _flight = self
            .cache
            .flight
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        self.inner.set(service, account, text)?;
        let entry = match Secret::new(text) {
            Some(secret) => CachedEntry::Present(secret),
            None => CachedEntry::Missing,
        };
        if let Ok(mut guard) = self.cache.entries.write() {
            guard.insert((service.to_owned(), account.to_owned()), entry);
        }
        Ok(())
    }

    fn delete(&self, service: &str, account: &str) -> Result<bool> {
        let _flight = self
            .cache
            .flight
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let res = self.inner.delete(service, account);
        if let Ok(mut guard) = self.cache.entries.write() {
            guard.remove(&(service.to_owned(), account.to_owned()));
        }
        res
    }
}

/// The raw system keychain without caching.
struct OsKeychain;

fn entry(service: &str, account: &str) -> Result<keyring::Entry> {
    keyring::Entry::new(service, account)
        .map_err(|e| Error::Config(format!("the system keychain: {e}")))
}

fn keyring_get_raw(service: &str, account: &str) -> Result<Option<String>> {
    entry(service, account).and_then(|e| match e.get_password() {
        Ok(text) => Ok(Some(text)),
        Err(keyring::Error::NoEntry) => Ok(None),
        Err(err) => Err(Error::Config(format!("the system keychain: {err}"))),
    })
}

fn keyring_set_raw(service: &str, account: &str, text: &str) -> Result<()> {
    entry(service, account)?
        .set_password(text)
        .map_err(|e| Error::Config(format!("the system keychain: {e}")))
}

fn keyring_delete_raw(service: &str, account: &str) -> Result<bool> {
    match entry(service, account)?.delete_credential() {
        Ok(()) => Ok(true),
        Err(keyring::Error::NoEntry) => Ok(false),
        Err(e) => Err(Error::Config(format!("the system keychain: {e}"))),
    }
}

impl Store for OsKeychain {
    fn get(&self, service: &str, account: &str) -> Result<Option<String>> {
        #[cfg(target_os = "macos")]
        let from_keychain = super::macos_keychain::resolve_or_fallback(
            super::macos_keychain::get(service, account),
            Error::Config,
            || keyring_get_raw(service, account),
        );
        #[cfg(not(target_os = "macos"))]
        let from_keychain = keyring_get_raw(service, account);
        if let Ok(Some(text)) = from_keychain {
            return Ok(Some(text));
        }
        let normalized_account = account.trim().trim_end_matches('/');
        if service == crate::registry::account::SERVICE
            && (normalized_account == sparksmith_io::settings::DEFAULT_REGISTRY_URL
                || normalized_account == sparksmith_io::settings::effective_registry_url(""))
            && let Ok(val) = std::env::var("SPARKSMITH_ACCOUNT_TOKEN")
        {
            let trimmed = val.trim();
            if !trimmed.is_empty() {
                return Ok(Some(trimmed.to_owned()));
            }
        }
        from_keychain
    }

    fn set(&self, service: &str, account: &str, text: &str) -> Result<()> {
        #[cfg(target_os = "macos")]
        {
            super::macos_keychain::resolve_or_fallback(
                super::macos_keychain::set(service, account, text),
                Error::Config,
                || keyring_set_raw(service, account, text),
            )
        }
        #[cfg(not(target_os = "macos"))]
        {
            keyring_set_raw(service, account, text)
        }
    }

    fn delete(&self, service: &str, account: &str) -> Result<bool> {
        #[cfg(target_os = "macos")]
        {
            super::macos_keychain::resolve_or_fallback(
                super::macos_keychain::delete(service, account),
                Error::Config,
                || keyring_delete_raw(service, account),
            )
        }
        #[cfg(not(target_os = "macos"))]
        {
            keyring_delete_raw(service, account)
        }
    }
}

/// The system keychain, backed by a process-wide in-memory cache.
pub(crate) struct Keychain;

impl Store for Keychain {
    fn get(&self, service: &str, account: &str) -> Result<Option<String>> {
        CachedStore {
            inner: &OsKeychain,
            cache: cache(),
        }
        .get(service, account)
    }

    fn set(&self, service: &str, account: &str, text: &str) -> Result<()> {
        CachedStore {
            inner: &OsKeychain,
            cache: cache(),
        }
        .set(service, account, text)
    }

    fn delete(&self, service: &str, account: &str) -> Result<bool> {
        CachedStore {
            inner: &OsKeychain,
            cache: cache(),
        }
        .delete(service, account)
    }
}

/// The key under [`SERVICE`].
fn get_from(store: &impl Store, account: &str) -> Result<Option<Secret>> {
    Ok(store
        .get(SERVICE, account)?
        .and_then(|text| Secret::new(&text)))
}

/// Remove the key; whether there was one.
fn delete_from(store: &impl Store, account: &str) -> Result<bool> {
    store.delete(SERVICE, account)
}

fn keychain_get(endpoint: &Endpoint) -> Result<Option<Secret>> {
    get_from(&Keychain, endpoint.base())
}

/// Keep `key` in the system keychain for this connection only. Refused for
/// an endpoint the key could never be sent to.
pub fn keychain_store(endpoint: &Endpoint, key: &Secret) -> Result<()> {
    endpoint.check_key_allowed()?;
    Keychain.set(SERVICE, endpoint.base(), key.expose())
}

/// Remove this connection's key; whether there was one.
pub fn keychain_delete(endpoint: &Endpoint) -> Result<bool> {
    delete_from(&Keychain, endpoint.base())
}

/// Whether this connection has a key, without reading it into anything else.
pub fn keychain_has(endpoint: &Endpoint) -> bool {
    matches!(keychain_get(endpoint), Ok(Some(_)))
}

/// Reads the signed-in Sparksmith account bearer token from the system keychain
/// (stored by `registry::account` under `crate::registry::account::SERVICE` for
/// the online library's canonical base URL).
pub fn account_token_get(registry_url: &str) -> Result<Option<Secret>> {
    let reg = Endpoint::parse(registry_url)?;
    if !reg.allows_credentials() {
        return Ok(None);
    }
    Ok(Keychain
        .get(crate::registry::account::SERVICE, reg.base())?
        .and_then(|text| Secret::new(&text)))
}

/// Whether the system keychain holds a Sparksmith account sign-in token for
/// `registry_url`.
pub fn account_token_has(registry_url: &str) -> bool {
    matches!(account_token_get(registry_url), Ok(Some(_)))
}

#[cfg(test)]
pub(crate) mod memory {
    //! An in-memory keychain for tests.
    use super::Store;
    use crate::Result;
    use std::collections::BTreeMap;
    use std::sync::Mutex;

    #[derive(Default)]
    pub(crate) struct Memory(Mutex<BTreeMap<(String, String), String>>);

    impl Store for Memory {
        fn get(&self, service: &str, account: &str) -> Result<Option<String>> {
            Ok(self
                .0
                .lock()
                .ok()
                .and_then(|m| m.get(&(service.into(), account.into())).cloned()))
        }
        fn set(&self, service: &str, account: &str, text: &str) -> Result<()> {
            if let Ok(mut m) = self.0.lock() {
                m.insert((service.into(), account.into()), text.into());
            }
            Ok(())
        }
        fn delete(&self, service: &str, account: &str) -> Result<bool> {
            Ok(self
                .0
                .lock()
                .is_ok_and(|mut m| m.remove(&(service.into(), account.into())).is_some()))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_secret_never_prints_and_redacts_itself() {
        let Some(secret) = Secret::new("  sk-test-123 ") else {
            unreachable_key();
            return;
        };
        assert_eq!(format!("{secret:?}"), "Secret([redacted])");
        assert_eq!(
            secret.redact("bad key sk-test-123 here"),
            "bad key [redacted] here"
        );
        assert!(Secret::new("   ").is_none());
    }

    fn unreachable_key() {
        assert_eq!("a key", "none");
    }

    #[test]
    fn a_key_is_refused_before_it_is_read_for_plain_http_to_another_computer() -> Result<()> {
        let far = Endpoint::parse("http://192.168.1.20:11434/v1")?;
        let refused = |source: KeySource| {
            source
                .resolve(&far)
                .err()
                .map(|e| e.to_string())
                .unwrap_or_default()
        };
        // The variable need not exist: the refusal comes first.
        assert!(refused(KeySource::Env("SPARKSMITH_NO_SUCH_VAR".into())).contains("plain HTTP"));
        // Refused before the keychain is touched.
        assert!(refused(KeySource::Keychain).contains("plain HTTP"));
        // A server without a key may be anywhere.
        assert!(KeySource::None.resolve(&far)?.is_none());
        Ok(())
    }

    use crate::model::keys::memory::Memory;

    #[test]
    fn a_key_is_kept_per_connection_and_removed() -> Result<()> {
        let account = "https://api.example.com/v1";
        let store = Memory::default();
        assert_eq!(SERVICE, "sparksmith-llm");
        assert!(get_from(&store, account)?.is_none());
        store.set(SERVICE, account, "sk-test")?;
        let read = get_from(&store, account)?.map(|s| s.expose().to_owned());
        assert_eq!(read.as_deref(), Some("sk-test"));
        // Another connection's key is not taken.
        assert!(get_from(&store, "http://localhost:1/v1")?.is_none());
        assert!(delete_from(&store, account)?);
        assert!(get_from(&store, account)?.is_none());
        assert!(!delete_from(&store, account)?);
        Ok(())
    }

    #[test]
    fn a_missing_key_names_the_variable() -> Result<()> {
        let near = Endpoint::parse("http://localhost:1/v1")?;
        let e = KeySource::Env("SPARKSMITH_NO_SUCH_VAR".into()).resolve(&near);
        assert!(e.is_err_and(|e| e.to_string().contains("SPARKSMITH_NO_SUCH_VAR")));
        Ok(())
    }

    #[test]
    fn cached_store_hits_underlying_keychain_at_most_once_and_invalidates_on_write_and_delete()
    -> Result<()> {
        use std::sync::atomic::{AtomicUsize, Ordering};

        struct CountingStore {
            inner: Memory,
            gets: AtomicUsize,
        }

        impl Store for CountingStore {
            fn get(&self, service: &str, account: &str) -> Result<Option<String>> {
                self.gets.fetch_add(1, Ordering::SeqCst);
                self.inner.get(service, account)
            }
            fn set(&self, service: &str, account: &str, text: &str) -> Result<()> {
                self.inner.set(service, account, text)
            }
            fn delete(&self, service: &str, account: &str) -> Result<bool> {
                self.inner.delete(service, account)
            }
        }

        let backing = CountingStore {
            inner: Memory::default(),
            gets: AtomicUsize::new(0),
        };
        backing.inner.set("svc", "acct", "tok-1")?;
        let local_cache = KeychainCache::new();
        let cached = CachedStore {
            inner: &backing,
            cache: &local_cache,
        };

        // Repeated reads hit backing store only once.
        assert_eq!(cached.get("svc", "acct")?.as_deref(), Some("tok-1"));
        assert_eq!(cached.get("svc", "acct")?.as_deref(), Some("tok-1"));
        assert_eq!(cached.get("svc", "acct")?.as_deref(), Some("tok-1"));
        assert_eq!(backing.gets.load(Ordering::SeqCst), 1);

        // Missing entry is also cached as None after 1 lookup.
        assert!(cached.get("svc", "missing")?.is_none());
        assert!(cached.get("svc", "missing")?.is_none());
        assert_eq!(backing.gets.load(Ordering::SeqCst), 2);

        // set() updates the cache immediately without another backing get.
        cached.set("svc", "acct", "tok-2")?;
        assert_eq!(cached.get("svc", "acct")?.as_deref(), Some("tok-2"));
        assert_eq!(backing.gets.load(Ordering::SeqCst), 2);

        // delete() invalidates the cache so the next get sees None from backing.
        assert!(cached.delete("svc", "acct")?);
        assert!(cached.get("svc", "acct")?.is_none());
        assert_eq!(backing.gets.load(Ordering::SeqCst), 3);
        Ok(())
    }

    #[test]
    fn cached_store_single_flight_deduplicates_concurrent_gets() -> Result<()> {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::{Arc, Barrier};
        use std::time::Duration;

        struct SlowStore {
            inner: Memory,
            gets: AtomicUsize,
        }

        impl Store for SlowStore {
            fn get(&self, service: &str, account: &str) -> Result<Option<String>> {
                self.gets.fetch_add(1, Ordering::SeqCst);
                std::thread::sleep(Duration::from_millis(50));
                self.inner.get(service, account)
            }
            fn set(&self, service: &str, account: &str, text: &str) -> Result<()> {
                self.inner.set(service, account, text)
            }
            fn delete(&self, service: &str, account: &str) -> Result<bool> {
                self.inner.delete(service, account)
            }
        }

        let backing = Arc::new(SlowStore {
            inner: Memory::default(),
            gets: AtomicUsize::new(0),
        });
        backing.inner.set("svc", "acct", "tok-concurrent")?;
        let local_cache = Arc::new(KeychainCache::new());
        let barrier = Arc::new(Barrier::new(8));

        let mut handles = Vec::new();
        for _ in 0..8 {
            let backing = Arc::clone(&backing);
            let local_cache = Arc::clone(&local_cache);
            let barrier = Arc::clone(&barrier);
            handles.push(std::thread::spawn(move || {
                let cached = CachedStore {
                    inner: backing.as_ref(),
                    cache: local_cache.as_ref(),
                };
                barrier.wait();
                cached.get("svc", "acct")
            }));
        }

        for handle in handles {
            let value = handle
                .join()
                .map_err(|_| Error::Config("worker thread panicked".into()))??;
            assert_eq!(value.as_deref(), Some("tok-concurrent"));
        }
        assert_eq!(
            backing.gets.load(Ordering::SeqCst),
            1,
            "concurrent callers on a cold cache must invoke inner.get exactly once"
        );
        Ok(())
    }

    #[test]
    fn cached_store_memoizes_denied_error_until_set_or_clear() -> Result<()> {
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

        struct DenyingStore {
            inner: Memory,
            deny: AtomicBool,
            gets: AtomicUsize,
        }

        impl Store for DenyingStore {
            fn get(&self, service: &str, account: &str) -> Result<Option<String>> {
                self.gets.fetch_add(1, Ordering::SeqCst);
                if self.deny.load(Ordering::SeqCst) {
                    return Err(Error::Config("the system keychain: user denied".into()));
                }
                self.inner.get(service, account)
            }
            fn set(&self, service: &str, account: &str, text: &str) -> Result<()> {
                self.inner.set(service, account, text)
            }
            fn delete(&self, service: &str, account: &str) -> Result<bool> {
                self.inner.delete(service, account)
            }
        }

        let backing = DenyingStore {
            inner: Memory::default(),
            deny: AtomicBool::new(true),
            gets: AtomicUsize::new(0),
        };
        let local_cache = KeychainCache::new();
        let cached = CachedStore {
            inner: &backing,
            cache: &local_cache,
        };

        // First get hits backing and caches Denied.
        let first = cached.get("svc", "acct");
        assert!(first.is_err_and(|e| e.to_string().contains("user denied")));
        assert_eq!(backing.gets.load(Ordering::SeqCst), 1);

        // Subsequent gets return cached Err without hitting backing again.
        let second = cached.get("svc", "acct");
        assert!(second.is_err_and(|e| e.to_string().contains("user denied")));
        let third = cached.get("svc", "acct");
        assert!(third.is_err_and(|e| e.to_string().contains("user denied")));
        assert_eq!(
            backing.gets.load(Ordering::SeqCst),
            1,
            "denied keyring error must be memoized without re-prompting"
        );

        // clear() drops the denied entry so the next get queries backing again.
        local_cache.clear();
        let after_clear = cached.get("svc", "acct");
        assert!(after_clear.is_err_and(|e| e.to_string().contains("user denied")));
        assert_eq!(backing.gets.load(Ordering::SeqCst), 2);

        // invalidate() drops the denied entry as well.
        backing.deny.store(false, Ordering::SeqCst);
        backing.inner.set("svc", "acct", "tok-after-unlock")?;
        local_cache.invalidate("svc", "acct");
        assert_eq!(
            cached.get("svc", "acct")?.as_deref(),
            Some("tok-after-unlock")
        );
        assert_eq!(backing.gets.load(Ordering::SeqCst), 3);

        // set() replaces a cached Denied entry immediately without another get.
        local_cache.clear();
        backing.deny.store(true, Ordering::SeqCst);
        assert!(cached.get("svc", "acct").is_err());
        assert_eq!(backing.gets.load(Ordering::SeqCst), 4);
        cached.set("svc", "acct", "tok-fresh")?;
        assert_eq!(cached.get("svc", "acct")?.as_deref(), Some("tok-fresh"));
        assert_eq!(backing.gets.load(Ordering::SeqCst), 4);

        Ok(())
    }

    #[test]
    fn protected_keychain_routing_falls_back_only_on_missing_entitlement() -> Result<()> {
        use crate::model::macos_keychain::{ProtectedOutcome, resolve_or_fallback};
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

        struct RoutedStore {
            entitled: AtomicBool,
            protected: Memory,
            legacy: Memory,
            legacy_gets: AtomicUsize,
        }

        impl Store for RoutedStore {
            fn get(&self, service: &str, account: &str) -> Result<Option<String>> {
                let outcome = if self.entitled.load(Ordering::SeqCst) {
                    ProtectedOutcome::Available(
                        self.protected
                            .get(service, account)
                            .map_err(|e| e.to_string()),
                    )
                } else {
                    ProtectedOutcome::MissingEntitlement
                };
                resolve_or_fallback(outcome, Error::Config, || {
                    self.legacy_gets.fetch_add(1, Ordering::SeqCst);
                    self.legacy.get(service, account)
                })
            }

            fn set(&self, service: &str, account: &str, text: &str) -> Result<()> {
                let outcome = if self.entitled.load(Ordering::SeqCst) {
                    ProtectedOutcome::Available(
                        self.protected
                            .set(service, account, text)
                            .map_err(|e| e.to_string()),
                    )
                } else {
                    ProtectedOutcome::MissingEntitlement
                };
                resolve_or_fallback(outcome, Error::Config, || {
                    self.legacy.set(service, account, text)
                })
            }

            fn delete(&self, service: &str, account: &str) -> Result<bool> {
                let outcome = if self.entitled.load(Ordering::SeqCst) {
                    ProtectedOutcome::Available(
                        self.protected
                            .delete(service, account)
                            .map_err(|e| e.to_string()),
                    )
                } else {
                    ProtectedOutcome::MissingEntitlement
                };
                resolve_or_fallback(outcome, Error::Config, || {
                    self.legacy.delete(service, account)
                })
            }
        }

        let backing = RoutedStore {
            entitled: AtomicBool::new(true),
            protected: Memory::default(),
            legacy: Memory::default(),
            legacy_gets: AtomicUsize::new(0),
        };
        backing.legacy.set("svc", "acct", "legacy-token")?;
        let local_cache = KeychainCache::new();
        let cached = CachedStore {
            inner: &backing,
            cache: &local_cache,
        };

        // Signed app with no Data Protection Keychain entry returns None without probing legacy.
        assert!(cached.get("svc", "acct")?.is_none());
        assert_eq!(backing.legacy_gets.load(Ordering::SeqCst), 0);

        // Unsigned binary without entitlement falls back cleanly to legacy keyring.
        local_cache.clear();
        backing.entitled.store(false, Ordering::SeqCst);
        assert_eq!(cached.get("svc", "acct")?.as_deref(), Some("legacy-token"));
        assert_eq!(backing.legacy_gets.load(Ordering::SeqCst), 1);
        // Subsequent read is served from cache without touching legacy again.
        assert_eq!(cached.get("svc", "acct")?.as_deref(), Some("legacy-token"));
        assert_eq!(backing.legacy_gets.load(Ordering::SeqCst), 1);

        Ok(())
    }

    #[test]
    fn sparksmith_account_key_source_refuses_untrusted_base_url() -> Result<()> {
        let source = KeySource::SparksmithAccount {
            registry_url: "https://hub.sparksmith.io".into(),
        };
        let evil = Endpoint::parse("https://evil.example.com/v1")?;
        let err = source
            .resolve(&evil)
            .err()
            .ok_or_else(|| Error::Config("expected untrusted endpoint refusal".into()))?;
        let msg = err.to_string();
        assert!(
            msg.contains("refusing to send the Sparksmith account token"),
            "unexpected error: {msg}"
        );

        let lookalike = Endpoint::parse("https://ai.sparksmith.io.attacker.test/v1")?;
        assert!(source.resolve(&lookalike).is_err());
        Ok(())
    }
}
