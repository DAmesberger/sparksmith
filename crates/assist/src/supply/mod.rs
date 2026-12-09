//! Provider-agnostic supply-chain orchestration with disk TTL caching and
//! offline stale fallback.
//!
//! - When no credentials are configured, [`CachedSupplySource`] is completely
//!   silent (zero network requests) and serves any locally cached quotes cleanly.
//! - Fresh cache hits (within TTL, default 24 h) return immediately without
//!   hitting any distributor API.
//! - Expired cache entries refresh against configured [`SupplyProvider`]s; if
//!   offline, rate-limited, or errored, the expired cache is returned with
//!   `stale: true` and its original `fetched_at_unix`.
pub mod credentials;
pub mod providers;

use credentials::{CredentialStore, SystemCredentials};
use providers::{
    DigiKeyProvider, HostedProxyProvider, LcscProvider, MouserProvider, NexarProvider,
};
use sparksmith_core::bom::supply::{OfferQuote, SupplyLookupResult, SupplyQuery, SupplySource};
use sparksmith_io::supply_cache::{CacheHit, SupplyCache};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

/// Batch of quotes returned by a [`SupplyProvider`] for one [`SupplyQuery`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProviderQuoteBatch {
    pub query: SupplyQuery,
    pub offers: Vec<OfferQuote>,
}

/// Recoverable failure from an external distributor provider.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SupplyProviderError {
    Unconfigured,
    Offline(String),
    RateLimited {
        retry_after_secs: Option<u64>,
        message: String,
    },
    AuthFailed(String),
    Http(String),
    Parse(String),
}

impl std::fmt::Display for SupplyProviderError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Unconfigured => f.write_str("provider is not configured"),
            Self::Offline(msg) | Self::AuthFailed(msg) | Self::Http(msg) | Self::Parse(msg) => {
                f.write_str(msg)
            }
            Self::RateLimited {
                retry_after_secs,
                message,
            } => match retry_after_secs {
                Some(secs) => write!(f, "{message} (retry after {secs}s)"),
                None => f.write_str(message),
            },
        }
    }
}

impl std::error::Error for SupplyProviderError {}

/// Pluggable distributor quote backend (DigiKey, Mouser, LCSC, Nexar, proxy, or mock).
pub trait SupplyProvider: Send + Sync {
    /// Short machine identifier (`"digikey"`, `"mouser"`, `"lcsc"`, `"nexar"`, `"sparksmith-proxy"`).
    fn id(&self) -> &'static str;

    /// Display name for notices and logs.
    fn name(&self) -> &'static str;

    /// Whether this provider currently has valid BYO credentials configured.
    fn is_configured(&self) -> bool;

    /// Fetch live quotes for `queries`.
    fn fetch(
        &self,
        queries: &[SupplyQuery],
    ) -> Result<Vec<ProviderQuoteBatch>, SupplyProviderError>;
}

/// Composite [`SupplySource`] wrapping an optional disk [`SupplyCache`] and
/// zero or more [`SupplyProvider`] adapters.
pub struct CachedSupplySource {
    cache: Option<SupplyCache>,
    providers: Vec<Arc<dyn SupplyProvider>>,
    clock: Arc<dyn Fn() -> u64 + Send + Sync>,
}

impl CachedSupplySource {
    /// Construct a supply source with explicit cache and providers.
    pub fn new(cache: Option<SupplyCache>, providers: Vec<Arc<dyn SupplyProvider>>) -> Self {
        Self {
            cache,
            providers,
            clock: Arc::new(SupplyCache::now_unix),
        }
    }

    /// Override the Unix clock (deterministic TTL tests).
    pub fn with_clock(mut self, clock: Arc<dyn Fn() -> u64 + Send + Sync>) -> Self {
        self.clock = clock;
        self
    }

    /// Build the default source using the user's cache folder and standard BYO
    /// credential providers (DigiKey, Mouser, LCSC, Nexar, HostedProxy).
    ///
    /// When no credentials are configured, every provider reports
    /// `is_configured() == false` and this source operates 100% silently offline.
    pub fn from_default_environment() -> Self {
        Self::with_credentials(SupplyCache::default_location(), Arc::new(SystemCredentials))
    }

    /// Build the standard provider list backed by a custom [`CredentialStore`].
    pub fn with_credentials(
        cache: Option<SupplyCache>,
        credentials: Arc<dyn CredentialStore>,
    ) -> Self {
        let providers: Vec<Arc<dyn SupplyProvider>> = vec![
            Arc::new(HostedProxyProvider::new(Arc::clone(&credentials))),
            Arc::new(DigiKeyProvider::new(Arc::clone(&credentials))),
            Arc::new(MouserProvider::new(Arc::clone(&credentials))),
            Arc::new(LcscProvider::new(Arc::clone(&credentials))),
            Arc::new(NexarProvider::new(credentials)),
        ];
        Self::new(cache, providers)
    }

    fn configured_providers(&self) -> Vec<&Arc<dyn SupplyProvider>> {
        self.providers
            .iter()
            .filter(|p| p.is_configured())
            .collect()
    }
}

impl SupplySource for CachedSupplySource {
    fn is_configured(&self) -> bool {
        self.providers.iter().any(|p| p.is_configured())
    }

    fn source_label(&self) -> String {
        let names: Vec<&str> = self
            .configured_providers()
            .into_iter()
            .map(|p| p.name())
            .collect();
        if names.is_empty() {
            "Local cache (offline)".into()
        } else {
            names.join(", ")
        }
    }

    fn lookup(&self, queries: &[SupplyQuery]) -> Vec<SupplyLookupResult> {
        let now = (self.clock)();
        let configured = self.configured_providers();

        // Phase 1: check disk TTL cache for every query.
        let mut results: Vec<Option<SupplyLookupResult>> = vec![None; queries.len()];
        let mut stale_fallbacks: BTreeMap<usize, (u64, Vec<OfferQuote>)> = BTreeMap::new();
        let mut to_fetch_indices: Vec<usize> = Vec::new();

        for (idx, query) in queries.iter().enumerate() {
            if let Some(cache) = &self.cache {
                match cache.get_at(query, now) {
                    CacheHit::Fresh(entry) => {
                        results[idx] = Some(SupplyLookupResult {
                            query: query.clone(),
                            offers: entry.offers,
                            stale: false,
                            fetched_at_unix: Some(entry.fetched_at_unix),
                            notices: Vec::new(),
                        });
                        continue;
                    }
                    CacheHit::Stale(entry) => {
                        stale_fallbacks.insert(idx, (entry.fetched_at_unix, entry.offers));
                        to_fetch_indices.push(idx);
                        continue;
                    }
                    CacheHit::Miss => {}
                }
            }
            to_fetch_indices.push(idx);
        }

        // Phase 2: if no providers are configured, stay completely silent on the network.
        if configured.is_empty() || to_fetch_indices.is_empty() {
            for idx in to_fetch_indices {
                let Some(query) = queries.get(idx) else {
                    continue;
                };
                if let Some((ts, offers)) = stale_fallbacks.remove(&idx) {
                    results[idx] = Some(SupplyLookupResult {
                        query: query.clone(),
                        offers,
                        stale: true,
                        fetched_at_unix: Some(ts),
                        notices: vec!["Using cached supply data (offline).".into()],
                    });
                } else {
                    results[idx] = Some(SupplyLookupResult {
                        query: query.clone(),
                        offers: Vec::new(),
                        stale: false,
                        fetched_at_unix: None,
                        notices: Vec::new(),
                    });
                }
            }
            return results
                .into_iter()
                .zip(queries.iter())
                .map(|(res, q)| {
                    res.unwrap_or_else(|| SupplyLookupResult {
                        query: q.clone(),
                        ..SupplyLookupResult::default()
                    })
                })
                .collect();
        }

        // Phase 3: query configured providers for uncached / expired entries.
        let fetch_queries: Vec<SupplyQuery> = to_fetch_indices
            .iter()
            .filter_map(|&idx| queries.get(idx).cloned())
            .collect();

        let mut merged_offers: BTreeMap<usize, Vec<OfferQuote>> = BTreeMap::new();
        let mut provider_notices: Vec<String> = Vec::new();
        let mut any_provider_succeeded = false;

        for provider in configured {
            match provider.fetch(&fetch_queries) {
                Ok(batches) => {
                    any_provider_succeeded = true;
                    for batch in batches {
                        let key_mpn = batch.query.normalized_mpn();
                        for &orig_idx in &to_fetch_indices {
                            if queries
                                .get(orig_idx)
                                .is_some_and(|q| q.normalized_mpn() == key_mpn)
                            {
                                merged_offers
                                    .entry(orig_idx)
                                    .or_default()
                                    .extend(batch.offers.iter().cloned());
                            }
                        }
                    }
                }
                Err(SupplyProviderError::Unconfigured) => {}
                Err(err) => {
                    provider_notices.push(format!("{}: {err}", provider.name()));
                }
            }
        }

        // Phase 4: populate fresh results + write atomic cache, or degrade cleanly to stale cache.
        for idx in to_fetch_indices {
            let Some(query) = queries.get(idx) else {
                continue;
            };
            let mut offers = dedup_offers(merged_offers.remove(&idx).unwrap_or_default(), now);

            if any_provider_succeeded && (!offers.is_empty() || !stale_fallbacks.contains_key(&idx))
            {
                if let Some(cache) = &self.cache
                    && !offers.is_empty()
                {
                    let _ = cache.put_at(query, &offers, now);
                }
                for offer in &mut offers {
                    offer.stale = false;
                }
                results[idx] = Some(SupplyLookupResult {
                    query: query.clone(),
                    offers,
                    stale: false,
                    fetched_at_unix: Some(now),
                    notices: provider_notices.clone(),
                });
            } else if let Some((ts, mut stale_offers)) = stale_fallbacks.remove(&idx) {
                for offer in &mut stale_offers {
                    offer.stale = true;
                }
                let mut notices = provider_notices.clone();
                notices.push("Showing cached supply quote after live refresh failed.".into());
                results[idx] = Some(SupplyLookupResult {
                    query: query.clone(),
                    offers: stale_offers,
                    stale: true,
                    fetched_at_unix: Some(ts),
                    notices,
                });
            } else {
                results[idx] = Some(SupplyLookupResult {
                    query: query.clone(),
                    offers: Vec::new(),
                    stale: false,
                    fetched_at_unix: None,
                    notices: provider_notices.clone(),
                });
            }
        }

        results
            .into_iter()
            .zip(queries.iter())
            .map(|(res, q)| {
                res.unwrap_or_else(|| SupplyLookupResult {
                    query: q.clone(),
                    ..SupplyLookupResult::default()
                })
            })
            .collect()
    }
}

fn dedup_offers(offers: Vec<OfferQuote>, now_unix: u64) -> Vec<OfferQuote> {
    let mut seen: BTreeSet<(String, String)> = BTreeSet::new();
    let mut out = Vec::new();
    for mut offer in offers {
        let key = (
            offer.distributor.to_ascii_lowercase(),
            offer.sku.to_ascii_uppercase(),
        );
        if seen.insert(key) {
            if offer.fetched_at_unix == 0 {
                offer.fetched_at_unix = now_unix;
            }
            offer.stale = false;
            out.push(offer);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use credentials::MemoryCredentials;
    use providers::{
        parse_digikey_response, parse_lcsc_response, parse_mouser_response, parse_nexar_response,
        parse_price_to_micros, parse_proxy_response,
    };
    use serde_json::json;
    use sparksmith_core::bom::supply::{Currency, LifecycleStatus, PriceBreak};
    use sparksmith_io::supply_cache::DEFAULT_TTL_SECS;
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};

    type TestResult = Result<(), Box<dyn std::error::Error>>;

    struct MockProvider {
        calls: AtomicUsize,
        mode: Mutex<MockMode>,
    }

    enum MockMode {
        Offers(Vec<OfferQuote>),
        Error(SupplyProviderError),
    }

    impl MockProvider {
        fn returning(offers: Vec<OfferQuote>) -> Self {
            Self {
                calls: AtomicUsize::new(0),
                mode: Mutex::new(MockMode::Offers(offers)),
            }
        }

        fn set_mode(&self, mode: MockMode) {
            if let Ok(mut guard) = self.mode.lock() {
                *guard = mode;
            }
        }

        fn calls(&self) -> usize {
            self.calls.load(Ordering::SeqCst)
        }
    }

    impl SupplyProvider for MockProvider {
        fn id(&self) -> &'static str {
            "mock"
        }

        fn name(&self) -> &'static str {
            "MockDistributor"
        }

        fn is_configured(&self) -> bool {
            true
        }

        fn fetch(
            &self,
            queries: &[SupplyQuery],
        ) -> Result<Vec<ProviderQuoteBatch>, SupplyProviderError> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            let Ok(guard) = self.mode.lock() else {
                return Err(SupplyProviderError::Http("lock poisoned".into()));
            };
            match &*guard {
                MockMode::Offers(offers) => Ok(queries
                    .iter()
                    .map(|q| ProviderQuoteBatch {
                        query: q.clone(),
                        offers: offers.clone(),
                    })
                    .collect()),
                MockMode::Error(err) => Err(err.clone()),
            }
        }
    }

    fn sample_offer(unit_micros: u64, stock: u64) -> OfferQuote {
        OfferQuote {
            distributor: "MockDistributor".into(),
            sku: "MOCK-10K".into(),
            mpn: "RC0603FR-0710KL".into(),
            stock,
            moq: 1,
            lifecycle: LifecycleStatus::Active,
            breaks: vec![PriceBreak {
                min_qty: 1,
                unit_price_micros: unit_micros,
                currency: Currency::Usd,
            }],
            fetched_at_unix: 0,
            stale: false,
            manufacturer: Some("Yageo".into()),
            product_url: None,
        }
    }

    #[test]
    fn ttl_cache_serves_fresh_hits_and_falls_back_to_stale_when_offline_or_rate_limited()
    -> TestResult {
        let dir = tempfile::tempdir()?;
        let cache = SupplyCache::new(dir.path().to_path_buf(), DEFAULT_TTL_SECS);
        let clock_val = Arc::new(AtomicU64::new(1_700_000_000));
        let clock_reader = Arc::clone(&clock_val);

        let provider = Arc::new(MockProvider::returning(vec![sample_offer(100_000, 5000)]));
        let source = CachedSupplySource::new(Some(cache), vec![provider.clone()])
            .with_clock(Arc::new(move || clock_reader.load(Ordering::SeqCst)));

        let query = SupplyQuery {
            mpn: "RC0603FR-0710KL".into(),
            manufacturer: Some("Yageo".into()),
            quantity_needed: Some(10),
        };

        // 1. Cold miss -> calls provider, caches fresh result
        let first = source.lookup(std::slice::from_ref(&query));
        assert_eq!(provider.calls(), 1);
        assert_eq!(first.len(), 1);
        assert!(!first[0].stale);
        assert_eq!(first[0].fetched_at_unix, Some(1_700_000_000));
        assert_eq!(first[0].offers[0].stock, 5000);

        // 2. Within 24h TTL -> served from disk cache, zero provider calls
        clock_val.store(1_700_000_000 + 3600, Ordering::SeqCst);
        let second = source.lookup(std::slice::from_ref(&query));
        assert_eq!(
            provider.calls(),
            1,
            "fresh cache hit must not call provider"
        );
        assert!(!second[0].stale);
        assert_eq!(second[0].fetched_at_unix, Some(1_700_000_000));

        // 3. After 24h TTL expiry + provider rate-limited -> stale fallback with original timestamp!
        clock_val.store(1_700_000_000 + DEFAULT_TTL_SECS + 60, Ordering::SeqCst);
        provider.set_mode(MockMode::Error(SupplyProviderError::RateLimited {
            retry_after_secs: Some(30),
            message: "MockDistributor rate limit exceeded".into(),
        }));
        let third = source.lookup(std::slice::from_ref(&query));
        assert_eq!(provider.calls(), 2);
        assert!(third[0].stale, "expired fallback must set stale=true");
        assert!(third[0].offers[0].stale);
        assert_eq!(third[0].fetched_at_unix, Some(1_700_000_000));
        assert_eq!(third[0].offers[0].stock, 5000);
        assert!(
            third[0]
                .notices
                .iter()
                .any(|n| n.contains("rate limit exceeded"))
        );

        // 4. Provider recovers -> cache refreshes cleanly with stale=false
        provider.set_mode(MockMode::Offers(vec![sample_offer(85_000, 9000)]));
        let fourth = source.lookup(std::slice::from_ref(&query));
        assert_eq!(provider.calls(), 3);
        assert!(!fourth[0].stale);
        assert_eq!(fourth[0].offers[0].stock, 9000);
        assert_eq!(fourth[0].offers[0].breaks[0].unit_price_micros, 85_000);
        Ok(())
    }

    #[test]
    fn unconfigured_source_is_silent_and_serves_cached_quotes_offline() -> TestResult {
        let dir = tempfile::tempdir()?;
        let cache = SupplyCache::new(dir.path().to_path_buf(), DEFAULT_TTL_SECS);
        let creds = Arc::new(MemoryCredentials::default());
        let query = SupplyQuery {
            mpn: "RC0603FR-0710KL".into(),
            manufacturer: Some("Yageo".into()),
            quantity_needed: Some(1),
        };
        cache.put_at(&query, &[sample_offer(50_000, 1200)], 1_700_000_000)?;

        let source = CachedSupplySource::with_credentials(Some(cache), creds)
            .with_clock(Arc::new(|| 1_700_000_000 + DEFAULT_TTL_SECS + 10));
        assert!(!source.is_configured());

        let out = source.lookup(&[query]);
        assert_eq!(out.len(), 1);
        assert!(out[0].stale);
        assert_eq!(out[0].offers.len(), 1);
        assert_eq!(out[0].offers[0].stock, 1200);
        Ok(())
    }

    #[test]
    fn exact_integer_price_parser_handles_currencies_commas_and_subcents() {
        assert_eq!(parse_price_to_micros("0.10"), Some(100_000));
        assert_eq!(parse_price_to_micros("$0.0045"), Some(4_500));
        assert_eq!(parse_price_to_micros("€1,234.5678"), Some(1_234_567_800));
        assert_eq!(parse_price_to_micros("0.000001"), Some(1));
        assert_eq!(parse_price_to_micros("0.0000016"), Some(2));
        assert_eq!(parse_price_to_micros("25"), Some(25_000_000));
        assert_eq!(parse_price_to_micros(""), None);
        assert_eq!(parse_price_to_micros("1.2.3"), None);
    }

    #[test]
    fn distributor_json_parsers_decode_quotes_without_floats() -> TestResult {
        let ts = 1_700_000_000;

        let dk = json!({
            "Products": [{
                "ManufacturerProductNumber": "RC0603FR-0710KL",
                "Manufacturer": { "Name": "Yageo" },
                "ProductStatus": { "Status": "Active" },
                "QuantityAvailable": 25000,
                "ProductVariations": [{
                    "DigiKeyProductNumber": "311-10.0KHRCT-ND",
                    "QuantityAvailableforPackageType": 25000,
                    "MinimumOrderQuantity": 1,
                    "StandardPricing": [
                        { "BreakQuantity": 1, "UnitPrice": 0.10 },
                        { "BreakQuantity": 100, "UnitPrice": 0.0125 }
                    ]
                }]
            }]
        });
        let dk_offers = parse_digikey_response(&dk, "RC0603FR-0710KL", ts);
        assert_eq!(dk_offers.len(), 1);
        assert_eq!(dk_offers[0].distributor, "DigiKey");
        assert_eq!(dk_offers[0].breaks[1].unit_price_micros, 12_500);

        let mouser = json!({
            "SearchResults": {
                "Parts": [{
                    "ManufacturerPartNumber": "RC0603FR-0710KL",
                    "MouserPartNumber": "603-RC0603FR-0710KL",
                    "Manufacturer": "Yageo",
                    "AvailabilityInStock": "18,400",
                    "Min": "1",
                    "LifecycleStatus": "Not Recommended for New Designs",
                    "PriceBreaks": [
                        { "Quantity": 1, "Price": "$0.10", "Currency": "USD" },
                        { "Quantity": 1000, "Price": "$0.0045", "Currency": "USD" }
                    ]
                }]
            }
        });
        let m_offers = parse_mouser_response(&mouser, "RC0603FR-0710KL", ts);
        assert_eq!(m_offers.len(), 1);
        assert_eq!(m_offers[0].stock, 18_400);
        assert_eq!(m_offers[0].lifecycle, LifecycleStatus::Nrnd);
        assert_eq!(m_offers[0].breaks[1].unit_price_micros, 4_500);

        let lcsc = json!({
            "result": {
                "productList": [{
                    "productModel": "RC0603FR-0710KL",
                    "productCode": "C25804",
                    "brandNameEn": "Yageo",
                    "stockNumber": 90000,
                    "minPacketNumber": 10,
                    "productPriceList": [
                        { "ladder": 10, "usdPrice": "0.0032", "currencySymbol": "$" }
                    ]
                }]
            }
        });
        let l_offers = parse_lcsc_response(&lcsc, "RC0603FR-0710KL", ts);
        assert_eq!(l_offers.len(), 1);
        assert_eq!(l_offers[0].sku, "C25804");
        assert_eq!(l_offers[0].moq, 10);
        assert_eq!(l_offers[0].breaks[0].unit_price_micros, 3_200);

        let nexar = json!({
            "data": {
                "supSearchMpn": {
                    "results": [{
                        "part": {
                            "mpn": "RC0603FR-0710KL",
                            "manufacturer": { "name": "Yageo" },
                            "lifecycleStatus": "Obsolete",
                            "sellers": [{
                                "company": { "name": "Arrow" },
                                "offers": [{
                                    "sku": "ARR-10K",
                                    "inventoryLevel": 400,
                                    "moq": 5,
                                    "prices": [
                                        { "quantity": 5, "price": 0.02, "currency": "USD" }
                                    ]
                                }]
                            }]
                        }
                    }]
                }
            }
        });
        let n_offers = parse_nexar_response(&nexar, "RC0603FR-0710KL", ts);
        assert_eq!(n_offers.len(), 1);
        assert_eq!(n_offers[0].distributor, "Arrow");
        assert_eq!(n_offers[0].lifecycle, LifecycleStatus::Obsolete);
        assert_eq!(n_offers[0].breaks[0].unit_price_micros, 20_000);

        let proxy = json!({
            "results": [{
                "query": { "mpn": "RC0603FR-0710KL" },
                "offers": [dk_offers[0]],
                "stale": false
            }]
        });
        let p_batches = parse_proxy_response(&proxy)?;
        assert_eq!(p_batches.len(), 1);
        assert_eq!(p_batches[0].offers.len(), 1);
        Ok(())
    }
}
