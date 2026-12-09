//! Provider-agnostic BYO-credential HTTP adapters for DigiKey, Mouser, LCSC,
//! Nexar, and a hosted proxy slot (`hub.sparksmith.io`).
//!
//! Every adapter:
//! - Reads BYO credentials from [`CredentialStore`] (env vars / OS keyring),
//!   never touching `settings.rs`.
//! - Reports `is_configured() == false` and performs zero network I/O when no
//!   credentials are configured.
//! - Uses exact integer-micro decimal parsing ([`parse_price_to_micros`]) with
//!   zero floating-point money math.
use super::credentials::{CredentialStore, SupplySecret};
use super::{ProviderQuoteBatch, SupplyProvider, SupplyProviderError};
use serde_json::{Value, json};
use sparksmith_core::bom::supply::{
    Currency, LifecycleStatus, OfferQuote, PriceBreak, SupplyLookupResult, SupplyQuery,
};
use sparksmith_io::supply_cache::SupplyCache;
use std::sync::Arc;
use std::time::Duration;

/// Connect/read timeout for supply API requests so offline hosts degrade fast.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(10);

/// Maximum JSON response body size accepted from a supply provider (4 MiB).
const MAX_RESPONSE_BYTES: u64 = 4 * 1024 * 1024;

/// Parse a decimal currency string (e.g. `"$0.0125"`, `"1,234.50"`, `"0.0045"`)
/// into exact integer micros (`1_000_000` micros = 1.00 major unit) using pure
/// integer base-10 arithmetic (zero floating-point rounding).
pub fn parse_price_to_micros(raw: &str) -> Option<u64> {
    let cleaned: String = raw
        .chars()
        .filter(|c| c.is_ascii_digit() || *c == '.')
        .collect();
    if cleaned.is_empty() {
        return None;
    }
    let mut parts = cleaned.split('.');
    let whole_str = parts.next()?;
    let frac_str = parts.next();
    if parts.next().is_some() {
        return None;
    }
    let whole: u64 = if whole_str.is_empty() {
        0
    } else {
        whole_str.parse().ok()?
    };
    let mut frac_micros: u64 = 0;
    if let Some(frac) = frac_str {
        let digits: Vec<u8> = frac
            .bytes()
            .filter(u8::is_ascii_digit)
            .map(|b| b - b'0')
            .collect();
        let mut scale: u64 = 100_000;
        for &d in digits.iter().take(6) {
            frac_micros = frac_micros.checked_add(u64::from(d).checked_mul(scale)?)?;
            scale /= 10;
        }
        // Round half-up on the 7th fractional digit if present.
        if digits.get(6).is_some_and(|&seventh| seventh >= 5) {
            frac_micros = frac_micros.checked_add(1)?;
        }
    }
    whole
        .checked_mul(sparksmith_core::bom::supply::MICROS_PER_UNIT)?
        .checked_add(frac_micros)
}

/// Extract an integer-micro price from either a JSON string or a JSON number.
fn json_price_to_micros(value: &Value) -> Option<u64> {
    match value {
        Value::String(s) => parse_price_to_micros(s),
        Value::Number(n) => parse_price_to_micros(&n.to_string()),
        _ => None,
    }
}

fn build_agent() -> ureq::Agent {
    let config = ureq::Agent::config_builder()
        .http_status_as_error(false)
        .timeout_global(Some(REQUEST_TIMEOUT))
        .max_redirects(2)
        .build();
    ureq::Agent::new_with_config(config)
}

fn map_ureq_error(provider: &str, err: ureq::Error) -> SupplyProviderError {
    match err {
        ureq::Error::Timeout(_) | ureq::Error::HostNotFound | ureq::Error::ConnectionFailed => {
            SupplyProviderError::Offline(format!("{provider} could not be reached"))
        }
        other => SupplyProviderError::Http(format!("{provider} request failed: {other}")),
    }
}

fn read_json_response(
    provider: &str,
    response: ureq::http::Response<ureq::Body>,
) -> Result<Value, SupplyProviderError> {
    let status = response.status().as_u16();
    let retry_after = response
        .headers()
        .get("retry-after")
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.trim().parse::<u64>().ok());
    let text = response
        .into_body()
        .with_config()
        .limit(MAX_RESPONSE_BYTES)
        .read_to_string()
        .map_err(|e| SupplyProviderError::Http(format!("{provider} body read failed: {e}")))?;

    if status == 429 {
        return Err(SupplyProviderError::RateLimited {
            retry_after_secs: retry_after,
            message: format!("{provider} rate limit exceeded"),
        });
    }
    if status == 401 || status == 403 {
        return Err(SupplyProviderError::AuthFailed(format!(
            "{provider} rejected credentials (HTTP {status})"
        )));
    }
    if !(200..300).contains(&status) {
        return Err(SupplyProviderError::Http(format!(
            "{provider} returned HTTP {status}"
        )));
    }
    serde_json::from_str(&text)
        .map_err(|e| SupplyProviderError::Parse(format!("{provider} returned invalid JSON: {e}")))
}

// ---------------------------------------------------------------------------
// DigiKey (BYO OAuth2 Client Credentials + Product Information v4)
// ---------------------------------------------------------------------------

/// DigiKey Product Information v4 BYO-credential adapter.
pub struct DigiKeyProvider {
    credentials: Arc<dyn CredentialStore>,
    base_url: String,
    token_url: String,
}

impl DigiKeyProvider {
    pub const CLIENT_ID_ENV: &'static str = "SPARKSMITH_DIGIKEY_CLIENT_ID";
    pub const CLIENT_SECRET_ENV: &'static str = "SPARKSMITH_DIGIKEY_CLIENT_SECRET";
    pub const CLIENT_ID_KEY: &'static str = "digikey:client_id";
    pub const CLIENT_SECRET_KEY: &'static str = "digikey:client_secret";

    pub fn new(credentials: Arc<dyn CredentialStore>) -> Self {
        Self {
            credentials,
            base_url: "https://api.digikey.com/products/v4/search/keyword".into(),
            token_url: "https://api.digikey.com/v1/oauth2/token".into(),
        }
    }

    fn creds(&self) -> Option<(SupplySecret, SupplySecret)> {
        let id = self
            .credentials
            .get(Self::CLIENT_ID_ENV, Self::CLIENT_ID_KEY)?;
        let secret = self
            .credentials
            .get(Self::CLIENT_SECRET_ENV, Self::CLIENT_SECRET_KEY)?;
        Some((id, secret))
    }

    fn fetch_token(
        &self,
        agent: &ureq::Agent,
        client_id: &SupplySecret,
        client_secret: &SupplySecret,
    ) -> Result<SupplySecret, SupplyProviderError> {
        let resp = agent
            .post(&self.token_url)
            .send_form([
                ("client_id", client_id.expose()),
                ("client_secret", client_secret.expose()),
                ("grant_type", "client_credentials"),
            ])
            .map_err(|e| map_ureq_error(self.name(), e))?;
        let json = read_json_response(self.name(), resp)?;
        json.get("access_token")
            .and_then(Value::as_str)
            .and_then(SupplySecret::new)
            .ok_or_else(|| {
                SupplyProviderError::AuthFailed(
                    "DigiKey token response omitted access_token".into(),
                )
            })
    }
}

impl SupplyProvider for DigiKeyProvider {
    fn id(&self) -> &'static str {
        "digikey"
    }

    fn name(&self) -> &'static str {
        "DigiKey"
    }

    fn is_configured(&self) -> bool {
        self.creds().is_some()
    }

    fn fetch(
        &self,
        queries: &[SupplyQuery],
    ) -> Result<Vec<ProviderQuoteBatch>, SupplyProviderError> {
        let Some((client_id, client_secret)) = self.creds() else {
            return Err(SupplyProviderError::Unconfigured);
        };
        let agent = build_agent();
        let token = self.fetch_token(&agent, &client_id, &client_secret)?;
        let now = SupplyCache::now_unix();
        let mut batches = Vec::with_capacity(queries.len());
        for query in queries {
            let body = json!({
                "Keywords": query.mpn,
                "Limit": 5,
                "Offset": 0,
            });
            let resp = agent
                .post(&self.base_url)
                .header("Authorization", &format!("Bearer {}", token.expose()))
                .header("X-DIGIKEY-Client-Id", client_id.expose())
                .send_json(body)
                .map_err(|e| map_ureq_error(self.name(), e))?;
            let json = read_json_response(self.name(), resp)?;
            let offers = parse_digikey_response(&json, &query.mpn, now);
            batches.push(ProviderQuoteBatch {
                query: query.clone(),
                offers,
            });
        }
        Ok(batches)
    }
}

/// Parse a DigiKey v4 keyword search JSON payload into canonical [`OfferQuote`]s.
pub fn parse_digikey_response(
    payload: &Value,
    requested_mpn: &str,
    now_unix: u64,
) -> Vec<OfferQuote> {
    let mut out = Vec::new();
    let Some(products) = payload.get("Products").and_then(Value::as_array) else {
        return out;
    };
    let req_norm = requested_mpn.trim().to_ascii_uppercase();
    for product in products {
        let mpn = product
            .get("ManufacturerProductNumber")
            .and_then(Value::as_str)
            .unwrap_or_default();
        if !mpn.trim().eq_ignore_ascii_case(&req_norm) {
            continue;
        }
        let manufacturer = product
            .get("Manufacturer")
            .and_then(|m| m.get("Name"))
            .and_then(Value::as_str)
            .map(str::to_owned);
        let lifecycle = product
            .get("ProductStatus")
            .and_then(|s| s.get("Status"))
            .and_then(Value::as_str)
            .map(LifecycleStatus::parse)
            .unwrap_or(LifecycleStatus::Unknown);
        let stock = product
            .get("QuantityAvailable")
            .and_then(Value::as_u64)
            .unwrap_or(0);
        let product_url = product
            .get("ProductUrl")
            .and_then(Value::as_str)
            .map(str::to_owned);

        let variations = product
            .get("ProductVariations")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        for var in variations {
            let sku = var
                .get("DigiKeyProductNumber")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned();
            if sku.is_empty() {
                continue;
            }
            let var_stock = var
                .get("QuantityAvailableforPackageType")
                .and_then(Value::as_u64)
                .unwrap_or(stock);
            let moq = var
                .get("MinimumOrderQuantity")
                .and_then(Value::as_u64)
                .and_then(|v| u32::try_from(v).ok())
                .unwrap_or(1)
                .max(1);
            let mut breaks = Vec::new();
            if let Some(pricing) = var.get("StandardPricing").and_then(Value::as_array) {
                for tier in pricing {
                    let min_qty = tier
                        .get("BreakQuantity")
                        .and_then(Value::as_u64)
                        .and_then(|v| u32::try_from(v).ok())
                        .unwrap_or(1);
                    if let Some(micros) = tier.get("UnitPrice").and_then(json_price_to_micros) {
                        breaks.push(PriceBreak {
                            min_qty: min_qty.max(1),
                            unit_price_micros: micros,
                            currency: Currency::Usd,
                        });
                    }
                }
            }
            out.push(OfferQuote {
                distributor: "DigiKey".into(),
                sku,
                mpn: mpn.to_owned(),
                stock: var_stock,
                moq,
                lifecycle,
                breaks,
                fetched_at_unix: now_unix,
                stale: false,
                manufacturer: manufacturer.clone(),
                product_url: product_url.clone(),
            });
        }
    }
    out
}

// ---------------------------------------------------------------------------
// Mouser (BYO Search API Key)
// ---------------------------------------------------------------------------

/// Mouser Search API v1 BYO-credential adapter.
pub struct MouserProvider {
    credentials: Arc<dyn CredentialStore>,
    base_url: String,
}

impl MouserProvider {
    pub const API_KEY_ENV: &'static str = "SPARKSMITH_MOUSER_API_KEY";
    pub const API_KEY_KEY: &'static str = "mouser:api_key";

    pub fn new(credentials: Arc<dyn CredentialStore>) -> Self {
        Self {
            credentials,
            base_url: "https://api.mouser.com/api/v1/search/partnumber".into(),
        }
    }

    fn api_key(&self) -> Option<SupplySecret> {
        self.credentials.get(Self::API_KEY_ENV, Self::API_KEY_KEY)
    }
}

impl SupplyProvider for MouserProvider {
    fn id(&self) -> &'static str {
        "mouser"
    }

    fn name(&self) -> &'static str {
        "Mouser"
    }

    fn is_configured(&self) -> bool {
        self.api_key().is_some()
    }

    fn fetch(
        &self,
        queries: &[SupplyQuery],
    ) -> Result<Vec<ProviderQuoteBatch>, SupplyProviderError> {
        let Some(api_key) = self.api_key() else {
            return Err(SupplyProviderError::Unconfigured);
        };
        let agent = build_agent();
        let now = SupplyCache::now_unix();
        let mut batches = Vec::with_capacity(queries.len());
        for query in queries {
            let url = format!("{}?apiKey={}", self.base_url, api_key.expose());
            let body = json!({
                "SearchByPartRequest": {
                    "mouserPartNumber": query.mpn,
                    "partSearchOptions": "Exact",
                }
            });
            let resp = agent
                .post(&url)
                .send_json(body)
                .map_err(|e| map_ureq_error(self.name(), e))?;
            let json = read_json_response(self.name(), resp)?;
            let offers = parse_mouser_response(&json, &query.mpn, now);
            batches.push(ProviderQuoteBatch {
                query: query.clone(),
                offers,
            });
        }
        Ok(batches)
    }
}

/// Parse a Mouser Search API v1 JSON payload into canonical [`OfferQuote`]s.
pub fn parse_mouser_response(
    payload: &Value,
    requested_mpn: &str,
    now_unix: u64,
) -> Vec<OfferQuote> {
    let mut out = Vec::new();
    let Some(parts) = payload
        .get("SearchResults")
        .and_then(|r| r.get("Parts"))
        .and_then(Value::as_array)
    else {
        return out;
    };
    let req_norm = requested_mpn.trim().to_ascii_uppercase();
    for part in parts {
        let mpn = part
            .get("ManufacturerPartNumber")
            .and_then(Value::as_str)
            .unwrap_or_default();
        if !mpn.trim().eq_ignore_ascii_case(&req_norm) {
            continue;
        }
        let sku = part
            .get("MouserPartNumber")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned();
        if sku.is_empty() {
            continue;
        }
        let manufacturer = part
            .get("Manufacturer")
            .and_then(Value::as_str)
            .map(str::to_owned);
        let stock = part
            .get("AvailabilityInStock")
            .and_then(|v| match v {
                Value::String(s) => s
                    .chars()
                    .filter(char::is_ascii_digit)
                    .collect::<String>()
                    .parse::<u64>()
                    .ok(),
                Value::Number(n) => n.as_u64(),
                _ => None,
            })
            .unwrap_or(0);
        let moq = part
            .get("Min")
            .and_then(|v| match v {
                Value::String(s) => s.trim().parse::<u32>().ok(),
                Value::Number(n) => n.as_u64().and_then(|u| u32::try_from(u).ok()),
                _ => None,
            })
            .unwrap_or(1)
            .max(1);
        let lifecycle = part
            .get("LifecycleStatus")
            .and_then(Value::as_str)
            .map(LifecycleStatus::parse)
            .unwrap_or(LifecycleStatus::Unknown);
        let product_url = part
            .get("ProductDetailUrl")
            .and_then(Value::as_str)
            .map(str::to_owned);

        let mut breaks = Vec::new();
        if let Some(tiers) = part.get("PriceBreaks").and_then(Value::as_array) {
            for tier in tiers {
                let min_qty = tier
                    .get("Quantity")
                    .and_then(Value::as_u64)
                    .and_then(|v| u32::try_from(v).ok())
                    .unwrap_or(1);
                let currency = tier
                    .get("Currency")
                    .and_then(Value::as_str)
                    .and_then(Currency::parse)
                    .unwrap_or(Currency::Usd);
                if let Some(micros) = tier.get("Price").and_then(json_price_to_micros) {
                    breaks.push(PriceBreak {
                        min_qty: min_qty.max(1),
                        unit_price_micros: micros,
                        currency,
                    });
                }
            }
        }
        out.push(OfferQuote {
            distributor: "Mouser".into(),
            sku,
            mpn: mpn.to_owned(),
            stock,
            moq,
            lifecycle,
            breaks,
            fetched_at_unix: now_unix,
            stale: false,
            manufacturer,
            product_url,
        });
    }
    out
}

// ---------------------------------------------------------------------------
// LCSC (BYO API Key + Secret)
// ---------------------------------------------------------------------------

/// LCSC Open API BYO-credential adapter.
pub struct LcscProvider {
    credentials: Arc<dyn CredentialStore>,
    base_url: String,
}

impl LcscProvider {
    pub const API_KEY_ENV: &'static str = "SPARKSMITH_LCSC_API_KEY";
    pub const API_SECRET_ENV: &'static str = "SPARKSMITH_LCSC_API_SECRET";
    pub const API_KEY_KEY: &'static str = "lcsc:api_key";
    pub const API_SECRET_KEY: &'static str = "lcsc:api_secret";

    pub fn new(credentials: Arc<dyn CredentialStore>) -> Self {
        Self {
            credentials,
            base_url: "https://ips.lcsc.com/rest/wmsc2agent/search/product".into(),
        }
    }

    fn creds(&self) -> Option<(SupplySecret, SupplySecret)> {
        let key = self.credentials.get(Self::API_KEY_ENV, Self::API_KEY_KEY)?;
        let secret = self
            .credentials
            .get(Self::API_SECRET_ENV, Self::API_SECRET_KEY)?;
        Some((key, secret))
    }
}

impl SupplyProvider for LcscProvider {
    fn id(&self) -> &'static str {
        "lcsc"
    }

    fn name(&self) -> &'static str {
        "LCSC"
    }

    fn is_configured(&self) -> bool {
        self.creds().is_some()
    }

    fn fetch(
        &self,
        queries: &[SupplyQuery],
    ) -> Result<Vec<ProviderQuoteBatch>, SupplyProviderError> {
        let Some((api_key, api_secret)) = self.creds() else {
            return Err(SupplyProviderError::Unconfigured);
        };
        let agent = build_agent();
        let now = SupplyCache::now_unix();
        let mut batches = Vec::with_capacity(queries.len());
        for query in queries {
            let body = json!({
                "keyword": query.mpn,
                "pageSize": 5,
                "currentPage": 1,
            });
            let resp = agent
                .post(&self.base_url)
                .header("X-LCSC-Key", api_key.expose())
                .header("X-LCSC-Secret", api_secret.expose())
                .send_json(body)
                .map_err(|e| map_ureq_error(self.name(), e))?;
            let json = read_json_response(self.name(), resp)?;
            let offers = parse_lcsc_response(&json, &query.mpn, now);
            batches.push(ProviderQuoteBatch {
                query: query.clone(),
                offers,
            });
        }
        Ok(batches)
    }
}

/// Parse an LCSC search JSON payload into canonical [`OfferQuote`]s.
pub fn parse_lcsc_response(payload: &Value, requested_mpn: &str, now_unix: u64) -> Vec<OfferQuote> {
    let mut out = Vec::new();
    let Some(products) = payload
        .get("result")
        .and_then(|r| r.get("productList"))
        .and_then(Value::as_array)
    else {
        return out;
    };
    let req_norm = requested_mpn.trim().to_ascii_uppercase();
    for item in products {
        let mpn = item
            .get("productModel")
            .and_then(Value::as_str)
            .unwrap_or_default();
        if !mpn.trim().eq_ignore_ascii_case(&req_norm) {
            continue;
        }
        let sku = item
            .get("productCode")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned();
        if sku.is_empty() {
            continue;
        }
        let manufacturer = item
            .get("brandNameEn")
            .and_then(Value::as_str)
            .map(str::to_owned);
        let stock = item.get("stockNumber").and_then(Value::as_u64).unwrap_or(0);
        let moq = item
            .get("minPacketNumber")
            .and_then(Value::as_u64)
            .and_then(|v| u32::try_from(v).ok())
            .unwrap_or(1)
            .max(1);
        let lifecycle = item
            .get("productStatus")
            .and_then(Value::as_str)
            .map(LifecycleStatus::parse)
            .unwrap_or(LifecycleStatus::Active);
        let product_url = item
            .get("productUrl")
            .and_then(Value::as_str)
            .map(str::to_owned);
        let mut breaks = Vec::new();
        if let Some(tiers) = item.get("productPriceList").and_then(Value::as_array) {
            for tier in tiers {
                let min_qty = tier
                    .get("ladder")
                    .and_then(Value::as_u64)
                    .and_then(|v| u32::try_from(v).ok())
                    .unwrap_or(1);
                let currency = tier
                    .get("currencySymbol")
                    .and_then(Value::as_str)
                    .and_then(Currency::parse)
                    .unwrap_or(Currency::Usd);
                if let Some(micros) = tier.get("usdPrice").and_then(json_price_to_micros) {
                    breaks.push(PriceBreak {
                        min_qty: min_qty.max(1),
                        unit_price_micros: micros,
                        currency,
                    });
                }
            }
        }
        out.push(OfferQuote {
            distributor: "LCSC".into(),
            sku,
            mpn: mpn.to_owned(),
            stock,
            moq,
            lifecycle,
            breaks,
            fetched_at_unix: now_unix,
            stale: false,
            manufacturer,
            product_url,
        });
    }
    out
}

// ---------------------------------------------------------------------------
// Nexar (BYO OAuth2 Client Credentials + GraphQL supSearchMpn)
// ---------------------------------------------------------------------------

/// Nexar (Octopart) GraphQL BYO-credential adapter.
pub struct NexarProvider {
    credentials: Arc<dyn CredentialStore>,
    graphql_url: String,
    token_url: String,
}

impl NexarProvider {
    pub const CLIENT_ID_ENV: &'static str = "SPARKSMITH_NEXAR_CLIENT_ID";
    pub const CLIENT_SECRET_ENV: &'static str = "SPARKSMITH_NEXAR_CLIENT_SECRET";
    pub const CLIENT_ID_KEY: &'static str = "nexar:client_id";
    pub const CLIENT_SECRET_KEY: &'static str = "nexar:client_secret";

    pub fn new(credentials: Arc<dyn CredentialStore>) -> Self {
        Self {
            credentials,
            graphql_url: "https://api.nexar.com/graphql".into(),
            token_url: "https://identity.nexar.com/connect/token".into(),
        }
    }

    fn creds(&self) -> Option<(SupplySecret, SupplySecret)> {
        let id = self
            .credentials
            .get(Self::CLIENT_ID_ENV, Self::CLIENT_ID_KEY)?;
        let secret = self
            .credentials
            .get(Self::CLIENT_SECRET_ENV, Self::CLIENT_SECRET_KEY)?;
        Some((id, secret))
    }

    fn fetch_token(
        &self,
        agent: &ureq::Agent,
        client_id: &SupplySecret,
        client_secret: &SupplySecret,
    ) -> Result<SupplySecret, SupplyProviderError> {
        let resp = agent
            .post(&self.token_url)
            .send_form([
                ("client_id", client_id.expose()),
                ("client_secret", client_secret.expose()),
                ("grant_type", "client_credentials"),
                ("scope", "supply.domain"),
            ])
            .map_err(|e| map_ureq_error(self.name(), e))?;
        let json = read_json_response(self.name(), resp)?;
        json.get("access_token")
            .and_then(Value::as_str)
            .and_then(SupplySecret::new)
            .ok_or_else(|| {
                SupplyProviderError::AuthFailed("Nexar token response omitted access_token".into())
            })
    }
}

impl SupplyProvider for NexarProvider {
    fn id(&self) -> &'static str {
        "nexar"
    }

    fn name(&self) -> &'static str {
        "Nexar"
    }

    fn is_configured(&self) -> bool {
        self.creds().is_some()
    }

    fn fetch(
        &self,
        queries: &[SupplyQuery],
    ) -> Result<Vec<ProviderQuoteBatch>, SupplyProviderError> {
        let Some((client_id, client_secret)) = self.creds() else {
            return Err(SupplyProviderError::Unconfigured);
        };
        let agent = build_agent();
        let token = self.fetch_token(&agent, &client_id, &client_secret)?;
        let now = SupplyCache::now_unix();
        const QUERY_DOC: &str = r#"
            query SupplyLookup($mpn: String!) {
                supSearchMpn(q: $mpn, limit: 3) {
                    results {
                        part {
                            mpn
                            manufacturer { name }
                            lifecycleStatus
                            sellers {
                                company { name }
                                offers {
                                    sku
                                    inventoryLevel
                                    moq
                                    clickUrl
                                    prices { quantity price currency }
                                }
                            }
                        }
                    }
                }
            }
        "#;
        let mut batches = Vec::with_capacity(queries.len());
        for query in queries {
            let body = json!({
                "query": QUERY_DOC,
                "variables": { "mpn": query.mpn },
            });
            let resp = agent
                .post(&self.graphql_url)
                .header("Authorization", &format!("Bearer {}", token.expose()))
                .send_json(body)
                .map_err(|e| map_ureq_error(self.name(), e))?;
            let json = read_json_response(self.name(), resp)?;
            let offers = parse_nexar_response(&json, &query.mpn, now);
            batches.push(ProviderQuoteBatch {
                query: query.clone(),
                offers,
            });
        }
        Ok(batches)
    }
}

/// Parse a Nexar GraphQL `supSearchMpn` JSON response into canonical [`OfferQuote`]s.
pub fn parse_nexar_response(
    payload: &Value,
    requested_mpn: &str,
    now_unix: u64,
) -> Vec<OfferQuote> {
    let mut out = Vec::new();
    let Some(results) = payload
        .get("data")
        .and_then(|d| d.get("supSearchMpn"))
        .and_then(|s| s.get("results"))
        .and_then(Value::as_array)
    else {
        return out;
    };
    let req_norm = requested_mpn.trim().to_ascii_uppercase();
    for entry in results {
        let Some(part) = entry.get("part") else {
            continue;
        };
        let mpn = part.get("mpn").and_then(Value::as_str).unwrap_or_default();
        if !mpn.trim().eq_ignore_ascii_case(&req_norm) {
            continue;
        }
        let manufacturer = part
            .get("manufacturer")
            .and_then(|m| m.get("name"))
            .and_then(Value::as_str)
            .map(str::to_owned);
        let lifecycle = part
            .get("lifecycleStatus")
            .and_then(Value::as_str)
            .map(LifecycleStatus::parse)
            .unwrap_or(LifecycleStatus::Unknown);
        let Some(sellers) = part.get("sellers").and_then(Value::as_array) else {
            continue;
        };
        for seller in sellers {
            let distributor = seller
                .get("company")
                .and_then(|c| c.get("name"))
                .and_then(Value::as_str)
                .unwrap_or("Distributor")
                .to_owned();
            let Some(offers) = seller.get("offers").and_then(Value::as_array) else {
                continue;
            };
            for offer in offers {
                let sku = offer
                    .get("sku")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_owned();
                if sku.is_empty() {
                    continue;
                }
                let stock = offer
                    .get("inventoryLevel")
                    .and_then(Value::as_u64)
                    .unwrap_or(0);
                let moq = offer
                    .get("moq")
                    .and_then(Value::as_u64)
                    .and_then(|v| u32::try_from(v).ok())
                    .unwrap_or(1)
                    .max(1);
                let product_url = offer
                    .get("clickUrl")
                    .and_then(Value::as_str)
                    .map(str::to_owned);
                let mut breaks = Vec::new();
                if let Some(prices) = offer.get("prices").and_then(Value::as_array) {
                    for tier in prices {
                        let min_qty = tier
                            .get("quantity")
                            .and_then(Value::as_u64)
                            .and_then(|v| u32::try_from(v).ok())
                            .unwrap_or(1);
                        let currency = tier
                            .get("currency")
                            .and_then(Value::as_str)
                            .and_then(Currency::parse)
                            .unwrap_or(Currency::Usd);
                        if let Some(micros) = tier.get("price").and_then(json_price_to_micros) {
                            breaks.push(PriceBreak {
                                min_qty: min_qty.max(1),
                                unit_price_micros: micros,
                                currency,
                            });
                        }
                    }
                }
                out.push(OfferQuote {
                    distributor: distributor.clone(),
                    sku,
                    mpn: mpn.to_owned(),
                    stock,
                    moq,
                    lifecycle,
                    breaks,
                    fetched_at_unix: now_unix,
                    stale: false,
                    manufacturer: manufacturer.clone(),
                    product_url,
                });
            }
        }
    }
    out
}

// ---------------------------------------------------------------------------
// Hosted Proxy Slot (`hub.sparksmith.io` future drop-in)
// ---------------------------------------------------------------------------

/// Clean drop-in adapter for a future hosted supply proxy (`hub.sparksmith.io`).
///
/// Unconfigured and completely silent by default until `SPARKSMITH_SUPPLY_PROXY_URL`
/// (or an explicit endpoint) is supplied — requires zero core or UI changes when
/// the hosted proxy comes online.
pub struct HostedProxyProvider {
    credentials: Arc<dyn CredentialStore>,
    explicit_url: Option<String>,
}

impl HostedProxyProvider {
    pub const URL_ENV: &'static str = "SPARKSMITH_SUPPLY_PROXY_URL";
    pub const TOKEN_ENV: &'static str = "SPARKSMITH_SUPPLY_PROXY_TOKEN";
    pub const URL_KEY: &'static str = "proxy:url";
    pub const TOKEN_KEY: &'static str = "proxy:token";

    pub fn new(credentials: Arc<dyn CredentialStore>) -> Self {
        Self {
            credentials,
            explicit_url: None,
        }
    }

    /// Configure an explicit proxy endpoint URL (e.g. `https://hub.sparksmith.io/v1/supply/lookup`).
    pub fn with_url(credentials: Arc<dyn CredentialStore>, url: impl Into<String>) -> Self {
        Self {
            credentials,
            explicit_url: Some(url.into()),
        }
    }

    fn endpoint(&self) -> Option<String> {
        if let Some(url) = &self.explicit_url
            && !url.trim().is_empty()
        {
            return Some(url.trim().to_owned());
        }
        self.credentials
            .get(Self::URL_ENV, Self::URL_KEY)
            .map(|s| s.expose().to_owned())
    }
}

impl SupplyProvider for HostedProxyProvider {
    fn id(&self) -> &'static str {
        "sparksmith-proxy"
    }

    fn name(&self) -> &'static str {
        "Sparksmith Supply Proxy"
    }

    fn is_configured(&self) -> bool {
        self.endpoint().is_some()
    }

    fn fetch(
        &self,
        queries: &[SupplyQuery],
    ) -> Result<Vec<ProviderQuoteBatch>, SupplyProviderError> {
        let Some(endpoint) = self.endpoint() else {
            return Err(SupplyProviderError::Unconfigured);
        };
        let agent = build_agent();
        let mut req = agent.post(&endpoint);
        if let Some(token) = self.credentials.get(Self::TOKEN_ENV, Self::TOKEN_KEY) {
            req = req.header("Authorization", &format!("Bearer {}", token.expose()));
        }
        let resp = req
            .send_json(json!({ "queries": queries }))
            .map_err(|e| map_ureq_error(self.name(), e))?;
        let json = read_json_response(self.name(), resp)?;
        parse_proxy_response(&json)
    }
}

/// Parse a hosted supply proxy response (`{ "results": [SupplyLookupResult] }`).
pub fn parse_proxy_response(
    payload: &Value,
) -> Result<Vec<ProviderQuoteBatch>, SupplyProviderError> {
    let results_val = payload.get("results").ok_or_else(|| {
        SupplyProviderError::Parse("Supply proxy reply did not include a results array".into())
    })?;
    let results: Vec<SupplyLookupResult> = serde_json::from_value(results_val.clone())
        .map_err(|e| SupplyProviderError::Parse(format!("Invalid supply proxy results: {e}")))?;
    Ok(results
        .into_iter()
        .map(|r| ProviderQuoteBatch {
            query: r.query,
            offers: r.offers,
        })
        .collect())
}
