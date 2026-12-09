//! Disk TTL cache for distributor supply quotes with offline stale fallback.
//!
//! Quotes are stored atomically as JSON files under the user's cache directory
//! (`<cache>/supply/quotes/<sha256>.json`), with a default 24-hour TTL.
//!
//! Strict D9 invariant: supply quotes are volatile external market data stored
//! ONLY in this external user cache and NEVER inside `.sparksmith` project
//! files or `PartDefinition`.
use crate::persistence::atomic_write;
use crate::{Error, Result};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use sparksmith_core::bom::supply::{OfferQuote, SupplyLookupResult, SupplyQuery, SupplySource};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

/// Current on-disk supply cache entry format version.
pub const CACHE_FORMAT: u32 = 1;

/// Default time-to-live for cached distributor quotes: 24 hours.
pub const DEFAULT_TTL_SECS: u64 = 24 * 60 * 60;

/// Maximum bytes read for a single cached quote entry.
const MAX_ENTRY_BYTES: u64 = 2 * 1024 * 1024;

/// Environment variable overriding the default supply cache directory.
pub const SUPPLY_CACHE_DIR_ENV: &str = "SPARKSMITH_SUPPLY_CACHE_DIR";

/// One cached set of quotes stored on disk for a single `(mpn, manufacturer)` key.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CachedQuotes {
    pub format: u32,
    pub mpn: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub manufacturer: Option<String>,
    pub fetched_at_unix: u64,
    pub offers: Vec<OfferQuote>,
}

/// Outcome of reading a query from [`SupplyCache`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CacheHit {
    /// Entry exists and is within the configured TTL (`stale: false`).
    Fresh(CachedQuotes),
    /// Entry exists but has exceeded TTL; suitable for offline/error fallback (`stale: true`).
    Stale(CachedQuotes),
    /// Entry is absent or unreadable.
    Miss,
}

/// Resolve the default per-user supply cache directory without touching settings.
pub fn default_cache_dir() -> Option<PathBuf> {
    if let Some(override_dir) = std::env::var_os(SUPPLY_CACHE_DIR_ENV)
        && !override_dir.is_empty()
    {
        return Some(PathBuf::from(override_dir));
    }
    let var = |name: &str| {
        std::env::var_os(name)
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
    };
    let base = if cfg!(target_os = "macos") {
        var("HOME")
            .filter(|p| p.is_absolute())?
            .join("Library/Caches/Sparksmith")
    } else if cfg!(target_os = "windows") {
        var("LOCALAPPDATA")?.join("Sparksmith/cache")
    } else {
        var("XDG_CACHE_HOME")
            .filter(|p| p.is_absolute())
            .or_else(|| {
                var("HOME")
                    .filter(|p| p.is_absolute())
                    .map(|h| h.join(".cache"))
            })?
            .join("sparksmith")
    };
    Some(base.join("supply"))
}

/// Atomic JSON disk cache for supply quotes with TTL expiry and stale fallback.
#[derive(Clone, Debug)]
pub struct SupplyCache {
    root: PathBuf,
    ttl_secs: u64,
}

impl SupplyCache {
    /// Create a cache rooted at `root` with the given `ttl_secs`.
    pub fn new(root: PathBuf, ttl_secs: u64) -> Self {
        Self { root, ttl_secs }
    }

    /// Open the default per-user cache location with [`DEFAULT_TTL_SECS`].
    pub fn default_location() -> Option<Self> {
        Some(Self::new(default_cache_dir()?, DEFAULT_TTL_SECS))
    }

    /// Root folder of this cache.
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Configured TTL in seconds.
    pub const fn ttl_secs(&self) -> u64 {
        self.ttl_secs
    }

    /// Current Unix timestamp in seconds.
    pub fn now_unix() -> u64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_secs())
    }

    /// Deterministic file path for `query`'s cache entry.
    pub fn entry_path(&self, query: &SupplyQuery) -> PathBuf {
        self.root
            .join("quotes")
            .join(format!("{}.json", cache_key_hex(query)))
    }

    /// Look up `query` at the current system time.
    pub fn get(&self, query: &SupplyQuery) -> CacheHit {
        self.get_at(query, Self::now_unix())
    }

    /// Look up `query` at an explicit Unix timestamp `now_unix` (deterministic for tests).
    pub fn get_at(&self, query: &SupplyQuery, now_unix: u64) -> CacheHit {
        let path = self.entry_path(query);
        let Ok(bytes) = read_limited(&path, MAX_ENTRY_BYTES) else {
            return CacheHit::Miss;
        };
        let Ok(mut entry) = serde_json::from_slice::<CachedQuotes>(&bytes) else {
            return CacheHit::Miss;
        };
        if entry.format != CACHE_FORMAT {
            return CacheHit::Miss;
        }
        let age = now_unix.saturating_sub(entry.fetched_at_unix);
        let is_fresh = age <= self.ttl_secs;
        for offer in &mut entry.offers {
            offer.stale = !is_fresh;
            if offer.fetched_at_unix == 0 {
                offer.fetched_at_unix = entry.fetched_at_unix;
            }
        }
        if is_fresh {
            CacheHit::Fresh(entry)
        } else {
            CacheHit::Stale(entry)
        }
    }

    /// Atomically persist `offers` for `query` at the current system time.
    pub fn put(&self, query: &SupplyQuery, offers: &[OfferQuote]) -> Result<()> {
        self.put_at(query, offers, Self::now_unix())
    }

    /// Atomically persist `offers` for `query` stamped with `fetched_at_unix`.
    pub fn put_at(
        &self,
        query: &SupplyQuery,
        offers: &[OfferQuote],
        fetched_at_unix: u64,
    ) -> Result<()> {
        let path = self.entry_path(query);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let normalized_offers: Vec<OfferQuote> = offers
            .iter()
            .cloned()
            .map(|mut offer| {
                offer.stale = false;
                if offer.fetched_at_unix == 0 {
                    offer.fetched_at_unix = fetched_at_unix;
                }
                offer
            })
            .collect();
        let record = CachedQuotes {
            format: CACHE_FORMAT,
            mpn: query.mpn.trim().to_owned(),
            manufacturer: query
                .manufacturer
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned),
            fetched_at_unix,
            offers: normalized_offers,
        };
        let bytes = serde_json::to_vec(&record)?;
        atomic_write(&path, &bytes)
    }

    /// Remove a cached entry if present.
    pub fn remove(&self, query: &SupplyQuery) -> Result<()> {
        let path = self.entry_path(query);
        match std::fs::remove_file(&path) {
            Ok(()) => Ok(()),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(err) => Err(Error::Io(err)),
        }
    }
}

/// Pure offline [`SupplySource`] backed solely by a local [`SupplyCache`].
///
/// Serves fresh hits as fresh and expired hits as `stale: true`, never touching
/// the network.
impl SupplySource for SupplyCache {
    fn lookup(&self, queries: &[SupplyQuery]) -> Vec<SupplyLookupResult> {
        let now = Self::now_unix();
        queries
            .iter()
            .map(|query| match self.get_at(query, now) {
                CacheHit::Fresh(entry) => SupplyLookupResult {
                    query: query.clone(),
                    offers: entry.offers,
                    stale: false,
                    fetched_at_unix: Some(entry.fetched_at_unix),
                    notices: Vec::new(),
                },
                CacheHit::Stale(entry) => SupplyLookupResult {
                    query: query.clone(),
                    offers: entry.offers,
                    stale: true,
                    fetched_at_unix: Some(entry.fetched_at_unix),
                    notices: vec!["Offline cache: showing expired supply quote.".into()],
                },
                CacheHit::Miss => SupplyLookupResult {
                    query: query.clone(),
                    offers: Vec::new(),
                    stale: false,
                    fetched_at_unix: None,
                    notices: Vec::new(),
                },
            })
            .collect()
    }

    fn is_configured(&self) -> bool {
        false
    }

    fn source_label(&self) -> String {
        "Local cache (offline)".into()
    }
}

fn cache_key_hex(query: &SupplyQuery) -> String {
    let mut hasher = Sha256::new();
    hasher.update(query.normalized_mpn().as_bytes());
    hasher.update(b"\0");
    if let Some(mfr) = query.normalized_manufacturer() {
        hasher.update(mfr.as_bytes());
    }
    let digest = hasher.finalize();
    let mut out = String::with_capacity(digest.len() * 2);
    for byte in digest {
        use std::fmt::Write;
        let _ = write!(&mut out, "{byte:02x}");
    }
    out
}

fn read_limited(path: &Path, limit: u64) -> Result<Vec<u8>> {
    let file = std::fs::File::open(path)?;
    let mut bytes = Vec::new();
    file.take(limit.saturating_add(1)).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > limit {
        return Err(Error::TooLarge(format!(
            "{} exceeds the supply cache entry limit",
            path.display()
        )));
    }
    Ok(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;
    use sparksmith_core::bom::supply::{
        Currency, LifecycleStatus, OfferQuote, PriceBreak, compute_bom_supply,
    };
    use sparksmith_core::{Engine, completeness};

    type TestResult = std::result::Result<(), Box<dyn std::error::Error>>;

    fn sample_offer(ts: u64) -> OfferQuote {
        OfferQuote {
            distributor: "DigiKey".into(),
            sku: "DK-SENSITIVE-SKU-998877".into(),
            mpn: "RC0603FR-0710KL".into(),
            stock: 42_123,
            moq: 1,
            lifecycle: LifecycleStatus::Active,
            breaks: vec![
                PriceBreak {
                    min_qty: 1,
                    unit_price_micros: 100_000,
                    currency: Currency::Usd,
                },
                PriceBreak {
                    min_qty: 100,
                    unit_price_micros: 12_500,
                    currency: Currency::Usd,
                },
            ],
            fetched_at_unix: ts,
            stale: false,
            manufacturer: Some("Yageo".into()),
            product_url: Some("https://example.invalid/part".into()),
        }
    }

    #[test]
    fn atomic_cache_returns_fresh_within_ttl_and_stale_after_expiry() -> TestResult {
        let dir = tempfile::tempdir()?;
        let cache = SupplyCache::new(dir.path().to_path_buf(), DEFAULT_TTL_SECS);
        let query = SupplyQuery {
            mpn: " rc0603fr-0710kl ".into(),
            manufacturer: Some("yageo".into()),
            quantity_needed: Some(10),
        };
        let t0 = 1_700_000_000;
        assert_eq!(cache.get_at(&query, t0), CacheHit::Miss);

        cache.put_at(&query, &[sample_offer(t0)], t0)?;

        // Case-insensitive lookup within 24h TTL is Fresh
        let lookup_q = SupplyQuery {
            mpn: "RC0603FR-0710KL".into(),
            manufacturer: Some("YAGEO".into()),
            quantity_needed: Some(1),
        };
        match cache.get_at(&lookup_q, t0 + DEFAULT_TTL_SECS - 1) {
            CacheHit::Fresh(entry) => {
                assert_eq!(entry.fetched_at_unix, t0);
                assert_eq!(entry.offers.len(), 1);
                assert!(!entry.offers[0].stale);
                assert_eq!(entry.offers[0].stock, 42_123);
            }
            other => return Err(format!("expected Fresh hit, got {other:?}").into()),
        }

        // After 24h TTL expiry, returns Stale with stale=true and preserved fetched_at_unix
        match cache.get_at(&lookup_q, t0 + DEFAULT_TTL_SECS + 1) {
            CacheHit::Stale(entry) => {
                assert_eq!(entry.fetched_at_unix, t0);
                assert_eq!(entry.offers.len(), 1);
                assert!(entry.offers[0].stale);
                assert_eq!(entry.offers[0].sku, "DK-SENSITIVE-SKU-998877");
            }
            other => return Err(format!("expected Stale hit, got {other:?}").into()),
        }
        Ok(())
    }

    #[test]
    fn corrupted_cache_entry_degrades_cleanly_to_miss() -> TestResult {
        let dir = tempfile::tempdir()?;
        let cache = SupplyCache::new(dir.path().to_path_buf(), DEFAULT_TTL_SECS);
        let query = SupplyQuery {
            mpn: "BAD-PART".into(),
            manufacturer: None,
            quantity_needed: None,
        };
        let path = cache.entry_path(&query);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::write(&path, b"{not valid json")?;
        assert_eq!(cache.get_at(&query, 1_700_000_000), CacheHit::Miss);
        Ok(())
    }

    /// Strict D9 test: computing supply rollups and caching quotes NEVER leaks
    /// any distributor, SKU, price, stock, or offer field into `.sparksmith`
    /// project files.
    #[test]
    fn d9_supply_quotes_never_persist_into_sparksmith_project_files() -> TestResult {
        let dir = tempfile::tempdir()?;
        let cache = SupplyCache::new(dir.path().join("supply-cache"), DEFAULT_TTL_SECS);
        let engine = Engine::demo()?;
        let bom = completeness::bom(engine.project())?;

        let sentinel_dist = "SENTINEL_DISTRIBUTOR_D9";
        let sentinel_sku = "SENTINEL_SKU_D9_999999";
        let offer = OfferQuote {
            distributor: sentinel_dist.into(),
            sku: sentinel_sku.into(),
            mpn: "SENTINEL_MPN_D9".into(),
            stock: 87_654,
            moq: 1,
            lifecycle: LifecycleStatus::Active,
            breaks: vec![PriceBreak {
                min_qty: 1,
                unit_price_micros: 123_456,
                currency: Currency::Usd,
            }],
            fetched_at_unix: 1_700_000_000,
            stale: false,
            manufacturer: Some("SentinelMfr".into()),
            product_url: None,
        };
        let query = SupplyQuery {
            mpn: "SENTINEL_MPN_D9".into(),
            manufacturer: Some("SentinelMfr".into()),
            quantity_needed: Some(1),
        };
        cache.put_at(&query, std::slice::from_ref(&offer), 1_700_000_000)?;
        let _report = compute_bom_supply(
            &bom,
            &[SupplyLookupResult {
                query,
                offers: vec![offer],
                stale: false,
                fetched_at_unix: Some(1_700_000_000),
                notices: Vec::new(),
            }],
            true,
            Currency::Usd,
            &[],
        );

        let project_path = dir.path().join("board.sparksmith");
        crate::save_project(&project_path, &engine.to_file(), None)?;

        // Inspect EVERY entry inside the saved `.sparksmith` ZIP container!
        let file = std::fs::File::open(&project_path)?;
        let mut archive = zip::ZipArchive::new(file)?;
        for index in 0..archive.len() {
            let mut entry = archive.by_index(index)?;
            let entry_name = entry.name().map(|n| n.into_owned()).unwrap_or_default();
            let mut contents = String::new();
            if entry.read_to_string(&mut contents).is_ok() {
                for forbidden in [
                    sentinel_dist,
                    sentinel_sku,
                    "unit_price_micros",
                    "fetched_at_unix",
                    "OfferQuote",
                    "87654",
                    "123456",
                ] {
                    assert!(
                        !contents.contains(forbidden),
                        "D9 violation: saved .sparksmith entry {entry_name} contains {forbidden}",
                    );
                }
            }
        }
        Ok(())
    }
}
