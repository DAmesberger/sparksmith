//! BYO distributor API credentials read from environment variables or the OS
//! keyring (`sparksmith-supply` service).
//!
//! Credentials live only in memory as [`SupplySecret`], never reach
//! `.sparksmith` files or `settings.rs`, and never block offline workflows:
//! an absent key or unavailable keyring simply returns `None`.
use std::collections::BTreeMap;
use std::sync::Mutex;

/// Keyring service name dedicated to BYO supply-chain distributor API keys.
pub const KEYRING_SERVICE: &str = "sparksmith-supply";

/// An in-memory API secret. Never implements `Serialize` and redacts `Debug`.
#[derive(Clone)]
pub struct SupplySecret(String);

impl std::fmt::Debug for SupplySecret {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("SupplySecret([redacted])")
    }
}

impl SupplySecret {
    /// Wrap non-blank text as a secret; blank text returns `None`.
    pub fn new(text: &str) -> Option<Self> {
        let trimmed = text.trim();
        (!trimmed.is_empty()).then(|| Self(trimmed.to_owned()))
    }

    /// Expose the raw secret strictly for outbound request headers/forms.
    pub(crate) fn expose(&self) -> &str {
        &self.0
    }
}

/// Source of BYO supply credentials (env vars + OS keyring, or in-memory for tests).
pub trait CredentialStore: Send + Sync {
    /// Look up a secret by environment variable name, falling back to the OS
    /// keyring entry `keyring_account`. Returns `None` silently if absent.
    fn get(&self, env_var: &str, keyring_account: &str) -> Option<SupplySecret>;
}

/// Default runtime credential store: checks `env_var` first, then the OS
/// keyring under [`KEYRING_SERVICE`]. Errors from an unavailable/headless
/// keyring are treated silently as absent so offline workflows never fail.
#[derive(Clone, Copy, Debug, Default)]
pub struct SystemCredentials;

impl CredentialStore for SystemCredentials {
    fn get(&self, env_var: &str, keyring_account: &str) -> Option<SupplySecret> {
        if let Ok(value) = std::env::var(env_var)
            && let Some(secret) = SupplySecret::new(&value)
        {
            return Some(secret);
        }
        let entry = keyring::Entry::new(KEYRING_SERVICE, keyring_account).ok()?;
        let password = entry.get_password().ok()?;
        SupplySecret::new(&password)
    }
}

/// Store a BYO supply credential in the OS keyring under [`KEYRING_SERVICE`].
pub fn store_in_keyring(account: &str, secret: &SupplySecret) -> Result<(), String> {
    let entry = keyring::Entry::new(KEYRING_SERVICE, account)
        .map_err(|e| format!("Keyring entry could not be opened: {e}"))?;
    entry
        .set_password(secret.expose())
        .map_err(|e| format!("Keyring credential could not be stored: {e}"))
}

/// Delete a BYO supply credential from the OS keyring. Returns `true` if one existed.
pub fn delete_from_keyring(account: &str) -> Result<bool, String> {
    let entry = keyring::Entry::new(KEYRING_SERVICE, account)
        .map_err(|e| format!("Keyring entry could not be opened: {e}"))?;
    match entry.delete_credential() {
        Ok(()) => Ok(true),
        Err(keyring::Error::NoEntry) => Ok(false),
        Err(e) => Err(format!("Keyring credential could not be removed: {e}")),
    }
}

/// Deterministic in-memory credential store for tests and isolated environments.
#[derive(Default)]
pub struct MemoryCredentials {
    values: Mutex<BTreeMap<String, String>>,
}

impl MemoryCredentials {
    /// Insert a value keyed by either `env_var` or `keyring_account`.
    pub fn insert(&self, key: impl Into<String>, value: impl Into<String>) {
        if let Ok(mut map) = self.values.lock() {
            map.insert(key.into(), value.into());
        }
    }
}

impl CredentialStore for MemoryCredentials {
    fn get(&self, env_var: &str, keyring_account: &str) -> Option<SupplySecret> {
        let map = self.values.lock().ok()?;
        map.get(env_var)
            .or_else(|| map.get(keyring_account))
            .and_then(|v| SupplySecret::new(v))
    }
}
