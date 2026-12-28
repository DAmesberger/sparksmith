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
use super::credentials::{CredentialStore, SupplySecret, percent_encode_query_value};
use super::{ProviderQuoteBatch, SupplyProvider, SupplyProviderError};
use crate::model::Endpoint;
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

fn is_group_space(c: char) -> bool {
    matches!(c, ' ' | '\u{00A0}' | '\u{202F}')
}

fn parse_thousands_int(s: &str, sep: char) -> Option<u64> {
    if s.is_empty() {
        return None;
    }
    let mut parts = s.split(sep);
    let first = parts.next()?;
    if first.is_empty() || !first.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let mut digits = String::with_capacity(s.len());
    digits.push_str(first);
    let mut has_rest = false;
    for part in parts {
        has_rest = true;
        if part.len() != 3 || !part.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        digits.push_str(part);
    }
    if has_rest && (first.len() > 3 || first.starts_with('0')) {
        return None;
    }
    digits.parse().ok()
}

fn parse_whole_part(s: &str, group_sep: Option<char>) -> Option<u64> {
    if s.is_empty() {
        return Some(0);
    }
    if let Some(sep) = group_sep {
        return parse_thousands_int(s, sep);
    }
    let has_apos = s.contains('\'');
    let has_space = s.chars().any(is_group_space);
    if has_apos && has_space {
        return None;
    }
    if has_apos {
        parse_thousands_int(s, '\'')
    } else if has_space {
        let normalized: String = s
            .chars()
            .map(|c| if is_group_space(c) { ' ' } else { c })
            .collect();
        parse_thousands_int(&normalized, ' ')
    } else if s.bytes().all(|b| b.is_ascii_digit()) {
        s.parse().ok()
    } else {
        None
    }
}

/// Parse a decimal currency string in either US (`"$0.0125"`, `"1,234.50"`) or
/// EU (`"0,45 €"`, `"1.234,50 €"`, `"1 234,50 €"`) notation into exact integer
/// micros (`1_000_000` micros = 1.00 major unit) using pure integer base-10
/// arithmetic (zero floating-point rounding). Ambiguous or malformed inputs
/// (e.g. `"1,250"`, `"1.2.3"`, negative values) return `None`.
pub fn parse_price_to_micros(raw: &str) -> Option<u64> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.contains('-') {
        return None;
    }

    let first_digit = trimmed.find(|c: char| c.is_ascii_digit())?;
    let last_digit = trimmed.rfind(|c: char| c.is_ascii_digit())?;
    let mut start = first_digit;
    if first_digit > 0 {
        let prefix = &trimmed[..first_digit];
        if let Some(prev) = prefix.chars().next_back()
            && matches!(prev, '.' | ',')
        {
            let before_prev = prefix[..prefix.len() - prev.len_utf8()].chars().next_back();
            if before_prev.is_some_and(|c| matches!(c, '.' | ',')) {
                return None;
            }
            if before_prev.is_none_or(|c| !c.is_ascii_alphabetic()) {
                start = first_digit - prev.len_utf8();
            }
        }
    }
    let num = &trimmed[start..=last_digit];

    if !num
        .chars()
        .all(|c| c.is_ascii_digit() || matches!(c, '.' | ',' | '\'') || is_group_space(c))
    {
        return None;
    }

    let dot_count = num.bytes().filter(|&b| b == b'.').count();
    let comma_count = num.bytes().filter(|&b| b == b',').count();
    let has_other_group = num.chars().any(|c| c == '\'' || is_group_space(c));

    let (whole, frac_str): (u64, Option<&str>) = match (dot_count, comma_count) {
        (0, 0) => (parse_whole_part(num, None)?, None),
        (1, 0) => {
            let (whole_s, frac_s) = num.split_once('.')?;
            if frac_s.is_empty() || !frac_s.bytes().all(|b| b.is_ascii_digit()) {
                return None;
            }
            (parse_whole_part(whole_s, None)?, Some(frac_s))
        }
        (d, 0) if d > 1 => {
            if has_other_group {
                return None;
            }
            (parse_thousands_int(num, '.')?, None)
        }
        (0, 1) => {
            let (whole_s, frac_s) = num.split_once(',')?;
            if frac_s.is_empty() || !frac_s.bytes().all(|b| b.is_ascii_digit()) {
                return None;
            }
            // A single comma with 1..=3 non-zero digits before and exactly 3 digits
            // after (and no other grouping separator), e.g. "1,250", is ambiguous
            // between US thousands (1250) and EU 3-decimal (1.250): refuse it.
            let ambiguous_thousands = !has_other_group
                && frac_s.len() == 3
                && (1..=3).contains(&whole_s.len())
                && whole_s.bytes().all(|b| b.is_ascii_digit())
                && !whole_s.starts_with('0');
            if ambiguous_thousands {
                return None;
            }
            (parse_whole_part(whole_s, None)?, Some(frac_s))
        }
        (0, c) if c > 1 => {
            if has_other_group {
                return None;
            }
            (parse_thousands_int(num, ',')?, None)
        }
        _ => {
            if has_other_group {
                return None;
            }
            let last_dot = num.rfind('.')?;
            let last_comma = num.rfind(',')?;
            if last_dot > last_comma {
                if dot_count != 1 {
                    return None;
                }
                let (whole_s, frac_s) = num.split_once('.')?;
                if frac_s.is_empty() || !frac_s.bytes().all(|b| b.is_ascii_digit()) {
                    return None;
                }
                (parse_thousands_int(whole_s, ',')?, Some(frac_s))
            } else {
                if comma_count != 1 {
                    return None;
                }
                let (whole_s, frac_s) = num.split_once(',')?;
                if frac_s.is_empty() || !frac_s.bytes().all(|b| b.is_ascii_digit()) {
                    return None;
                }
                (parse_thousands_int(whole_s, '.')?, Some(frac_s))
            }
        }
    };

    let mut frac_micros: u64 = 0;
    if let Some(frac) = frac_str {
        let mut scale: u64 = 100_000;
        for (idx, b) in frac.bytes().enumerate() {
            let d = u64::from(b - b'0');
            if idx < 6 {
                frac_micros = frac_micros.checked_add(d.checked_mul(scale)?)?;
                scale /= 10;
            } else if idx == 6 {
                // Round half-up on the 7th fractional digit if present.
                if d >= 5 {
                    frac_micros = frac_micros.checked_add(1)?;
                }
                break;
            }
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

fn validate_endpoint(provider: &str, url: &str) -> Result<Endpoint, SupplyProviderError> {
    let endpoint = Endpoint::parse(url)
        .map_err(|e| SupplyProviderError::Http(format!("{provider} endpoint invalid: {e}")))?;
    endpoint
        .check_key_allowed()
        .map_err(|e| SupplyProviderError::Http(format!("{provider} endpoint refused: {e}")))?;
    Ok(endpoint)
}

fn build_agent(loopback: bool) -> ureq::Agent {
    let mut config = ureq::Agent::config_builder()
        .http_status_as_error(false)
        .https_only(!loopback)
        .timeout_global(Some(REQUEST_TIMEOUT))
        .max_redirects(0);
    if loopback {
        config = config.proxy(None);
    }
    ureq::Agent::new_with_config(config.build())
}

fn redact_supply_text(text: &str, secrets: &[&SupplySecret]) -> String {
    let mut cleaned = text.to_owned();
    for secret in secrets {
        cleaned = secret.redact(&cleaned);
    }
    // Belt-and-suspenders: scrub any `apiKey=...` query value even if transformed.
    let mut out = String::with_capacity(cleaned.len());
    let mut rest = cleaned.as_str();
    while let Some(pos) = rest.to_ascii_lowercase().find("apikey=") {
        let value_start = pos + "apikey=".len();
        out.push_str(&rest[..value_start]);
        out.push_str("[redacted]");
        let after = &rest[value_start..];
        let end = after
            .find(['&', ' ', '"', '\'', ')', ']', '\r', '\n'])
            .unwrap_or(after.len());
        rest = &after[end..];
    }
    out.push_str(rest);
    out
}

fn map_ureq_error(
    provider: &str,
    err: ureq::Error,
    secrets: &[&SupplySecret],
) -> SupplyProviderError {
    match err {
        ureq::Error::Timeout(_) | ureq::Error::HostNotFound | ureq::Error::ConnectionFailed => {
            SupplyProviderError::Offline(format!("{provider} could not be reached"))
        }
        other => {
            let clean = redact_supply_text(&other.to_string(), secrets);
            SupplyProviderError::Http(format!("{provider} request failed: {clean}"))
        }
    }
}

fn read_json_response(
    provider: &str,
    response: ureq::http::Response<ureq::Body>,
    secrets: &[&SupplySecret],
) -> Result<Value, SupplyProviderError> {
    let status = response.status().as_u16();
    let retry_after = response
        .headers()
        .get("retry-after")
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.trim().parse::<u64>().ok());
    if (300..400).contains(&status) {
        return Err(SupplyProviderError::Http(format!(
            "{provider} returned redirect HTTP {status}; redirects are refused to protect credentials"
        )));
    }
    let text = response
        .into_body()
        .with_config()
        .limit(MAX_RESPONSE_BYTES)
        .read_to_string()
        .map_err(|e| {
            let clean = redact_supply_text(&e.to_string(), secrets);
            SupplyProviderError::Http(format!("{provider} body read failed: {clean}"))
        })?;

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
    serde_json::from_str(&text).map_err(|e| {
        let clean = redact_supply_text(&e.to_string(), secrets);
        SupplyProviderError::Parse(format!("{provider} returned invalid JSON: {clean}"))
    })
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
        client_id: &SupplySecret,
        client_secret: &SupplySecret,
    ) -> Result<SupplySecret, SupplyProviderError> {
        let endpoint = validate_endpoint(self.name(), &self.token_url)?;
        let agent = build_agent(endpoint.is_loopback());
        let secrets = [client_id, client_secret];
        let resp = agent
            .post(endpoint.base())
            .send_form([
                ("client_id", client_id.expose()),
                ("client_secret", client_secret.expose()),
                ("grant_type", "client_credentials"),
            ])
            .map_err(|e| map_ureq_error(self.name(), e, &secrets))?;
        let json = read_json_response(self.name(), resp, &secrets)?;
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
        let endpoint = validate_endpoint(self.name(), &self.base_url)?;
        let token = self.fetch_token(&client_id, &client_secret)?;
        let agent = build_agent(endpoint.is_loopback());
        let secrets = [&token, &client_id, &client_secret];
        let now = SupplyCache::now_unix();
        let mut batches = Vec::with_capacity(queries.len());
        for query in queries {
            let body = json!({
                "Keywords": query.mpn,
                "Limit": 5,
                "Offset": 0,
            });
            let resp = agent
                .post(endpoint.base())
                .header("Authorization", &format!("Bearer {}", token.expose()))
                .header("X-DIGIKEY-Client-Id", client_id.expose())
                .send_json(body)
                .map_err(|e| map_ureq_error(self.name(), e, &secrets))?;
            let json = read_json_response(self.name(), resp, &secrets)?;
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
        let endpoint = validate_endpoint(self.name(), &self.base_url)?;
        let agent = build_agent(endpoint.is_loopback());
        let secrets = [&api_key];
        let encoded_key = percent_encode_query_value(api_key.expose());
        let now = SupplyCache::now_unix();
        let mut batches = Vec::with_capacity(queries.len());
        for query in queries {
            let url = format!("{}?apiKey={encoded_key}", endpoint.base());
            let body = json!({
                "SearchByPartRequest": {
                    "mouserPartNumber": query.mpn,
                    "partSearchOptions": "Exact",
                }
            });
            let resp = agent
                .post(&url)
                .send_json(body)
                .map_err(|e| map_ureq_error(self.name(), e, &secrets))?;
            let json = read_json_response(self.name(), resp, &secrets)?;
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
        let endpoint = validate_endpoint(self.name(), &self.base_url)?;
        let agent = build_agent(endpoint.is_loopback());
        let secrets = [&api_key, &api_secret];
        let now = SupplyCache::now_unix();
        let mut batches = Vec::with_capacity(queries.len());
        for query in queries {
            let body = json!({
                "keyword": query.mpn,
                "pageSize": 5,
                "currentPage": 1,
            });
            let resp = agent
                .post(endpoint.base())
                .header("X-LCSC-Key", api_key.expose())
                .header("X-LCSC-Secret", api_secret.expose())
                .send_json(body)
                .map_err(|e| map_ureq_error(self.name(), e, &secrets))?;
            let json = read_json_response(self.name(), resp, &secrets)?;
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
        client_id: &SupplySecret,
        client_secret: &SupplySecret,
    ) -> Result<SupplySecret, SupplyProviderError> {
        let endpoint = validate_endpoint(self.name(), &self.token_url)?;
        let agent = build_agent(endpoint.is_loopback());
        let secrets = [client_id, client_secret];
        let resp = agent
            .post(endpoint.base())
            .send_form([
                ("client_id", client_id.expose()),
                ("client_secret", client_secret.expose()),
                ("grant_type", "client_credentials"),
                ("scope", "supply.domain"),
            ])
            .map_err(|e| map_ureq_error(self.name(), e, &secrets))?;
        let json = read_json_response(self.name(), resp, &secrets)?;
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
        let endpoint = validate_endpoint(self.name(), &self.graphql_url)?;
        let token = self.fetch_token(&client_id, &client_secret)?;
        let agent = build_agent(endpoint.is_loopback());
        let secrets = [&token, &client_id, &client_secret];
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
                .post(endpoint.base())
                .header("Authorization", &format!("Bearer {}", token.expose()))
                .send_json(body)
                .map_err(|e| map_ureq_error(self.name(), e, &secrets))?;
            let json = read_json_response(self.name(), resp, &secrets)?;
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
        let Some(endpoint_raw) = self.endpoint() else {
            return Err(SupplyProviderError::Unconfigured);
        };
        let endpoint = validate_endpoint(self.name(), &endpoint_raw)?;
        let agent = build_agent(endpoint.is_loopback());
        let token = self.credentials.get(Self::TOKEN_ENV, Self::TOKEN_KEY);
        let secrets: Vec<&SupplySecret> = token.iter().collect();
        let mut req = agent.post(endpoint.base());
        if let Some(tok) = &token {
            req = req.header("Authorization", &format!("Bearer {}", tok.expose()));
        }
        let resp = req
            .send_json(json!({ "queries": queries }))
            .map_err(|e| map_ureq_error(self.name(), e, &secrets))?;
        let json = read_json_response(self.name(), resp, &secrets)?;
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

#[cfg(test)]
mod security_tests {
    use super::*;
    use crate::supply::credentials::MemoryCredentials;
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::sync::atomic::{AtomicUsize, Ordering};

    type TestResult = Result<(), Box<dyn std::error::Error>>;

    fn query() -> SupplyQuery {
        SupplyQuery {
            mpn: "RC0603FR-0710KL".into(),
            manufacturer: Some("Yageo".into()),
            quantity_needed: Some(1),
        }
    }

    #[test]
    fn supply_client_refuses_redirects_and_never_forwards_credentials() -> TestResult {
        // Trap server that must NEVER be contacted via redirect.
        let trap = TcpListener::bind("127.0.0.1:0")?;
        let trap_addr = trap.local_addr()?;
        let trap_hits = Arc::new(AtomicUsize::new(0));
        let trap_hits_bg = Arc::clone(&trap_hits);
        let trap_handle = std::thread::spawn(move || {
            if let Some(mut s) =
                crate::http::test_server::accept_within(&trap, Duration::from_millis(400))
            {
                trap_hits_bg.fetch_add(1, Ordering::SeqCst);
                let _ = s.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\n{}");
            }
        });

        let origin = TcpListener::bind("127.0.0.1:0")?;
        let origin_addr = origin.local_addr()?;
        let redirect_reply = format!(
            "HTTP/1.1 302 Found\r\nLocation: http://{trap_addr}/steal\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
        );
        let origin_handle = std::thread::spawn(move || {
            if let Some(mut s) =
                crate::http::test_server::accept_within(&origin, crate::http::test_server::WAIT)
            {
                let mut buf = [0u8; 4096];
                let _ = s.read(&mut buf);
                let _ = s.write_all(redirect_reply.as_bytes());
                let _ = s.flush();
            }
        });

        let creds = Arc::new(MemoryCredentials::default());
        creds.insert(MouserProvider::API_KEY_KEY, "mouser-secret-key-9999");
        let mouser = MouserProvider {
            credentials: creds,
            base_url: format!("http://{origin_addr}/api/v1/search/partnumber"),
        };

        let err = mouser
            .fetch(&[query()])
            .err()
            .ok_or("expected 302 redirect to be refused")?;
        let msg = err.to_string();
        assert!(msg.contains("redirect"), "unexpected error: {msg}");
        assert!(
            !msg.contains("mouser-secret-key-9999"),
            "Mouser secret leaked in redirect error: {msg}"
        );

        let _ = origin_handle.join();
        let _ = trap_handle.join();
        assert_eq!(
            trap_hits.load(Ordering::SeqCst),
            0,
            "redirect target must never receive credentials"
        );
        Ok(())
    }

    #[test]
    fn mouser_redacts_api_key_in_transport_and_parse_errors() -> TestResult {
        let secret = SupplySecret::new("mouser-top-secret+key&1").ok_or("secret")?;
        let raw = format!(
            "transport failed for https://api.mouser.com/api/v1/search/partnumber?apiKey={} and raw {}",
            percent_encode_query_value(secret.expose()),
            secret.expose()
        );
        let scrubbed = redact_supply_text(&raw, &[&secret]);
        assert!(!scrubbed.contains("mouser-top-secret"), "{scrubbed}");
        assert!(!scrubbed.contains("%2B"), "{scrubbed}");
        assert!(scrubbed.contains("apiKey=[redacted]"), "{scrubbed}");

        // Malformed HTTP response over loopback: ensure error never leaks apiKey.
        let listener = TcpListener::bind("127.0.0.1:0")?;
        let addr = listener.local_addr()?;
        let handle = std::thread::spawn(move || {
            if let Some(mut s) =
                crate::http::test_server::accept_within(&listener, crate::http::test_server::WAIT)
            {
                let mut buf = [0u8; 4096];
                let _ = s.read(&mut buf);
                let _ = s.write_all(b"NOT_HTTP_GARBAGE\r\n");
                let _ = s.flush();
            }
        });
        let creds = Arc::new(MemoryCredentials::default());
        creds.insert(MouserProvider::API_KEY_KEY, secret.expose());
        let mouser = MouserProvider {
            credentials: creds,
            base_url: format!("http://{addr}/api/v1/search/partnumber"),
        };
        let err = mouser
            .fetch(&[query()])
            .err()
            .ok_or("expected malformed HTTP failure")?;
        let msg = err.to_string();
        assert!(
            !msg.contains("mouser-top-secret"),
            "Mouser API key leaked in transport error: {msg}"
        );
        let _ = handle.join();
        Ok(())
    }

    #[test]
    fn hosted_proxy_refuses_plaintext_non_loopback_http() -> TestResult {
        let creds = Arc::new(MemoryCredentials::default());
        creds.insert(HostedProxyProvider::TOKEN_KEY, "proxy-bearer-secret");
        let proxy = HostedProxyProvider::with_url(creds, "http://example.com/v1/supply/lookup");
        let err = proxy
            .fetch(&[query()])
            .err()
            .ok_or("expected plaintext remote HTTP proxy to be refused")?;
        let msg = err.to_string();
        assert!(msg.contains("plain HTTP"), "unexpected error: {msg}");
        assert!(
            !msg.contains("proxy-bearer-secret"),
            "proxy bearer token leaked: {msg}"
        );
        Ok(())
    }

    #[test]
    fn parse_price_handles_us_eu_thousands_currencies_and_rejects_ambiguous() {
        // US formats
        assert_eq!(parse_price_to_micros("0.10"), Some(100_000));
        assert_eq!(parse_price_to_micros("$0.0045"), Some(4_500));
        assert_eq!(parse_price_to_micros("1,234.56"), Some(1_234_560_000));
        assert_eq!(
            parse_price_to_micros("$1,234,567.89"),
            Some(1_234_567_890_000)
        );
        assert_eq!(parse_price_to_micros("€1,234.5678"), Some(1_234_567_800));
        assert_eq!(parse_price_to_micros(".50"), Some(500_000));
        assert_eq!(parse_price_to_micros("$.50"), Some(500_000));

        // EU comma-decimal and dot/space thousands formats
        assert_eq!(parse_price_to_micros("0,45 €"), Some(450_000));
        assert_eq!(parse_price_to_micros("6,85 €"), Some(6_850_000));
        assert_eq!(parse_price_to_micros("0,0045 €"), Some(4_500));
        assert_eq!(parse_price_to_micros("0,125 €"), Some(125_000));
        assert_eq!(parse_price_to_micros("1.234,50 €"), Some(1_234_500_000));
        assert_eq!(
            parse_price_to_micros("1.234.567,89 €"),
            Some(1_234_567_890_000)
        );
        assert_eq!(parse_price_to_micros("1 234,50 €"), Some(1_234_500_000));
        assert_eq!(
            parse_price_to_micros("1\u{00A0}234,50 €"),
            Some(1_234_500_000)
        );
        assert_eq!(parse_price_to_micros(",45 €"), Some(450_000));
        assert_eq!(parse_price_to_micros("kr. 6,85"), Some(6_850_000));
        assert_eq!(parse_price_to_micros("1'234.50 CHF"), Some(1_234_500_000));

        // Integer-only and multi-group thousands
        assert_eq!(parse_price_to_micros("25"), Some(25_000_000));
        assert_eq!(parse_price_to_micros("1,234,567"), Some(1_234_567_000_000));
        assert_eq!(parse_price_to_micros("1.234.567"), Some(1_234_567_000_000));

        // Rounding on 7th fractional digit
        assert_eq!(parse_price_to_micros("0,0000016 €"), Some(2));
        assert_eq!(parse_price_to_micros("0.9999995"), Some(1_000_000));

        // Refused ambiguous / malformed / negative inputs
        assert_eq!(parse_price_to_micros(""), None);
        assert_eq!(parse_price_to_micros("   "), None);
        assert_eq!(parse_price_to_micros("1.2.3"), None);
        assert_eq!(parse_price_to_micros("1,2,3"), None);
        assert_eq!(parse_price_to_micros("1,250"), None);
        assert_eq!(parse_price_to_micros("1,23.45"), None);
        assert_eq!(parse_price_to_micros("1.23,45"), None);
        assert_eq!(parse_price_to_micros("1,234.56.78"), None);
        assert_eq!(parse_price_to_micros("1.234,56,78"), None);
        assert_eq!(parse_price_to_micros("-0.50"), None);
        assert_eq!(parse_price_to_micros("$1.00 - $2.00"), None);
        assert_eq!(parse_price_to_micros("10 USD 20"), None);
        assert_eq!(parse_price_to_micros("..50"), None);
    }

    #[test]
    fn mouser_eu_decimal_comma_reply_parses_exact_eur_micros() {
        let eu_mouser = json!({
            "SearchResults": {
                "Parts": [{
                    "ManufacturerPartNumber": "STM32G431CBU6",
                    "MouserPartNumber": "511-STM32G431CBU6",
                    "Manufacturer": "STMicroelectronics",
                    "AvailabilityInStock": "4.250",
                    "Min": "1",
                    "LifecycleStatus": "Active",
                    "PriceBreaks": [
                        { "Quantity": 1, "Price": "6,85 €", "Currency": "EUR" },
                        { "Quantity": 100, "Price": "0,45 €", "Currency": "EUR" },
                        { "Quantity": 1000, "Price": "0,0045 €", "Currency": "EUR" },
                        { "Quantity": 10000, "Price": "1.234,50 €", "Currency": "EUR" }
                    ]
                }]
            }
        });
        let offers = parse_mouser_response(&eu_mouser, "STM32G431CBU6", 1_700_000_000);
        assert_eq!(offers.len(), 1);
        assert_eq!(offers[0].breaks.len(), 4);
        assert_eq!(offers[0].breaks[0].currency, Currency::Eur);
        assert_eq!(offers[0].breaks[0].unit_price_micros, 6_850_000);
        assert_eq!(offers[0].breaks[1].unit_price_micros, 450_000);
        assert_eq!(offers[0].breaks[2].unit_price_micros, 4_500);
        assert_eq!(offers[0].breaks[3].unit_price_micros, 1_234_500_000);
    }
}
