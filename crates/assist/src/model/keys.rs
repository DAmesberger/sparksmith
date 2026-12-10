//! API keys: from the system keychain per connection, or from a named
//! environment variable for the CLI. A key lives in memory only; [`Secret`]
//! has no way to reach a file, a log or a recording by accident.
use super::Endpoint;
use crate::{Error, Result};
use std::collections::HashMap;
use std::sync::{OnceLock, RwLock};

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
                endpoint.check_key_allowed()?;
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

type KeychainCache = RwLock<HashMap<(String, String), Option<Secret>>>;

/// Process-wide in-memory cache for OS keychain lookups so macOS never prompts
/// repeatedly for the same `(service, account)` entry during a session.
/// Invalidated cleanly on `set()`, `delete()`, or explicit `clear_keychain_cache()`.
static KEYCHAIN_CACHE: OnceLock<KeychainCache> = OnceLock::new();

fn cache() -> &'static KeychainCache {
    KEYCHAIN_CACHE.get_or_init(|| RwLock::new(HashMap::new()))
}

/// Clear every cached OS keychain entry in this process (e.g., on sign-out).
pub fn clear_keychain_cache() {
    if let Ok(mut guard) = cache().write() {
        guard.clear();
    }
}

/// Drop one cached `(service, account)` entry so the next read queries the OS keychain.
pub fn invalidate_keychain_cache(service: &str, account: &str) {
    if let Ok(mut guard) = cache().write() {
        guard.remove(&(service.to_owned(), account.to_owned()));
    }
}

/// A caching [`Store`] wrapper that hits the inner store at most once per
/// `(service, account)` until invalidated by [`Store::set`] or [`Store::delete`].
struct CachedStore<'a, S: Store> {
    inner: &'a S,
    cache: &'a KeychainCache,
}

impl<S: Store> Store for CachedStore<'_, S> {
    fn get(&self, service: &str, account: &str) -> Result<Option<String>> {
        let key = (service.to_owned(), account.to_owned());
        if let Ok(guard) = self.cache.read()
            && let Some(cached) = guard.get(&key)
        {
            return Ok(cached.as_ref().map(|s| s.expose().to_owned()));
        }
        let fetched = self.inner.get(service, account)?;
        let secret = fetched.as_deref().and_then(Secret::new);
        if let Ok(mut guard) = self.cache.write() {
            guard.insert(key, secret);
        }
        Ok(fetched)
    }

    fn set(&self, service: &str, account: &str, text: &str) -> Result<()> {
        self.inner.set(service, account, text)?;
        if let Ok(mut guard) = self.cache.write() {
            guard.insert((service.to_owned(), account.to_owned()), Secret::new(text));
        }
        Ok(())
    }

    fn delete(&self, service: &str, account: &str) -> Result<bool> {
        let res = self.inner.delete(service, account);
        if let Ok(mut guard) = self.cache.write() {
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

impl Store for OsKeychain {
    fn get(&self, service: &str, account: &str) -> Result<Option<String>> {
        let from_keyring = match entry(service, account).and_then(|e| match e.get_password() {
            Ok(text) => Ok(Some(text)),
            Err(keyring::Error::NoEntry) => Ok(None),
            Err(err) => Err(Error::Config(format!("the system keychain: {err}"))),
        }) {
            Ok(Some(text)) => return Ok(Some(text)),
            other => other,
        };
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
        from_keyring
    }

    fn set(&self, service: &str, account: &str, text: &str) -> Result<()> {
        entry(service, account)?
            .set_password(text)
            .map_err(|e| Error::Config(format!("the system keychain: {e}")))
    }

    fn delete(&self, service: &str, account: &str) -> Result<bool> {
        match entry(service, account)?.delete_credential() {
            Ok(()) => Ok(true),
            Err(keyring::Error::NoEntry) => Ok(false),
            Err(e) => Err(Error::Config(format!("the system keychain: {e}"))),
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
        let local_cache: RwLock<HashMap<(String, String), Option<Secret>>> =
            RwLock::new(HashMap::new());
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
}
