//! Pure supply-chain quotes, integer-micro BOM cost rollups, and verified
//! alternate part fit reports.
//!
//! Money values are represented as exact integer micros (`1_000_000` micros =
//! 1.00 major currency unit) so price breaks and build-quantity rollups across
//! `[1, 10, 100, 1000]` have zero floating-point rounding bugs.
//!
//! Strict D9 invariant: none of these quote or rollup types are part of
//! `Project`, `PartDefinition`, or `.sparksmith` persistence.
use crate::completeness::{BomLine, BomReport, PurchasingState};
use crate::fields;
use crate::ids::{Id, PartRef};
use crate::instances;
use crate::model::{ComponentInstance, Project};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// Exact integer micros per 1.00 major currency unit (`$1.00 = 1_000_000`).
pub const MICROS_PER_UNIT: u64 = 1_000_000;

/// Standard build quantities for BOM cost rollups.
pub const DEFAULT_BUILD_QUANTITIES: [u32; 4] = [1, 10, 100, 1000];

/// Low-stock warning multiplier relative to a single board's line quantity when
/// checking baseline inventory health.
const LOW_STOCK_MULTIPLIER: u64 = 10;

/// Supported ISO-4217 currencies for integer-micro pricing.
#[derive(
    Clone,
    Copy,
    Debug,
    Default,
    PartialEq,
    Eq,
    PartialOrd,
    Ord,
    Hash,
    Serialize,
    Deserialize,
    JsonSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum Currency {
    #[default]
    Usd,
    Eur,
    Gbp,
    Cny,
    Jpy,
}

impl Currency {
    /// Three-letter ISO currency code.
    pub const fn code(self) -> &'static str {
        match self {
            Self::Usd => "USD",
            Self::Eur => "EUR",
            Self::Gbp => "GBP",
            Self::Cny => "CNY",
            Self::Jpy => "JPY",
        }
    }

    /// Display symbol for formatted prices.
    pub const fn symbol(self) -> &'static str {
        match self {
            Self::Usd => "$",
            Self::Eur => "€",
            Self::Gbp => "£",
            Self::Cny | Self::Jpy => "¥",
        }
    }

    /// Parse a currency code case-insensitively (`"USD"`, `"eur"`, `"RMB"`, etc.).
    pub fn parse(code: &str) -> Option<Self> {
        match code.trim().to_ascii_uppercase().as_str() {
            "USD" | "$" => Some(Self::Usd),
            "EUR" | "€" => Some(Self::Eur),
            "GBP" | "£" => Some(Self::Gbp),
            "CNY" | "RMB" => Some(Self::Cny),
            "JPY" => Some(Self::Jpy),
            _ => None,
        }
    }
}

/// Format an integer-micro price deterministically without floating-point math.
///
/// Whole-cent amounts show two decimal places (`$1.25`); sub-cent amounts show
/// up to four significant fractional digits (`$0.0045`, `$0.0025`).
pub fn format_micros(micros: u64, currency: Currency) -> String {
    let whole = micros / MICROS_PER_UNIT;
    let frac = micros % MICROS_PER_UNIT;
    let sym = currency.symbol();
    if frac == 0 {
        return format!("{sym}{whole}.00");
    }
    // Six fractional digits, e.g. 004500 for $0.0045.
    let raw = format!("{frac:06}");
    let trimmed = raw.trim_end_matches('0');
    let shown = if trimmed.len() <= 2 {
        &raw[..2]
    } else if trimmed.len() <= 4 {
        trimmed
    } else {
        // Round to 4 fractional digits (tenths of a mill) deterministically via integer math.
        let rounded = (micros.saturating_add(50)) / 100;
        let r_whole = rounded / 10_000;
        let r_frac = rounded % 10_000;
        let r_raw = format!("{r_frac:04}");
        let r_trimmed = r_raw.trim_end_matches('0');
        let r_shown = if r_trimmed.len() <= 2 {
            &r_raw[..2]
        } else {
            r_trimmed
        };
        return format!("{sym}{r_whole}.{r_shown}");
    };
    format!("{sym}{whole}.{shown}")
}

/// One quantity price break for a distributor offer, priced in exact integer micros.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct PriceBreak {
    pub min_qty: u32,
    pub unit_price_micros: u64,
    pub currency: Currency,
}

/// Manufacturing lifecycle status of a part.
#[derive(
    Clone,
    Copy,
    Debug,
    Default,
    PartialEq,
    Eq,
    PartialOrd,
    Ord,
    Hash,
    Serialize,
    Deserialize,
    JsonSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum LifecycleStatus {
    Active,
    Nrnd,
    Obsolete,
    #[default]
    Unknown,
}

impl LifecycleStatus {
    /// Human-readable short label for UI pills and reports.
    pub const fn label(self) -> &'static str {
        match self {
            Self::Active => "Active",
            Self::Nrnd => "NRND",
            Self::Obsolete => "Obsolete",
            Self::Unknown => "Unknown",
        }
    }

    /// Whether this lifecycle status represents a sourcing risk.
    pub const fn is_risk(self) -> bool {
        matches!(self, Self::Nrnd | Self::Obsolete)
    }

    /// Sort rank for selecting preferred parts (lower is better).
    pub const fn preference_rank(self) -> u8 {
        match self {
            Self::Active => 0,
            Self::Unknown => 1,
            Self::Nrnd => 2,
            Self::Obsolete => 3,
        }
    }

    /// Parse common distributor lifecycle wording into a canonical status.
    pub fn parse(raw: &str) -> Self {
        let lower = raw.trim().to_ascii_lowercase();
        if lower.is_empty() {
            return Self::Unknown;
        }
        if lower.contains("obsolete")
            || lower.contains("discontinued")
            || lower.contains("end of life")
            || lower == "eol"
        {
            Self::Obsolete
        } else if lower.contains("nrnd")
            || lower.contains("not recommended")
            || lower.contains("not for new")
            || lower.contains("last time buy")
            || lower == "ltb"
        {
            Self::Nrnd
        } else if lower.contains("active") || lower.contains("production") {
            Self::Active
        } else {
            Self::Unknown
        }
    }
}

/// A distributor's live or cached quote for one manufacturer part number.
///
/// Volatile external market data: kept in memory and user cache only, never
/// persisted into `.sparksmith` files (invariant D9).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct OfferQuote {
    pub distributor: String,
    pub sku: String,
    pub mpn: String,
    pub stock: u64,
    pub moq: u32,
    pub lifecycle: LifecycleStatus,
    pub breaks: Vec<PriceBreak>,
    /// Unix epoch seconds when this quote was fetched from the provider.
    pub fetched_at_unix: u64,
    /// `true` when returned from an expired cache entry (offline / provider fallback).
    pub stale: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub manufacturer: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub product_url: Option<String>,
}

impl OfferQuote {
    /// Best unit price break in `currency` for purchasing `required_qty` units,
    /// honouring this offer's MOQ.
    ///
    /// Returns `(order_qty, unit_price_micros, extended_price_micros)`.
    pub fn quote_for(&self, required_qty: u32, currency: Currency) -> Option<(u32, u64, u64)> {
        if required_qty == 0 {
            return None;
        }
        let order_qty = required_qty.max(self.moq.max(1));
        let chosen = self
            .breaks
            .iter()
            .filter(|b| b.currency == currency && b.min_qty <= order_qty)
            .max_by(|a, b| {
                a.min_qty
                    .cmp(&b.min_qty)
                    .then_with(|| b.unit_price_micros.cmp(&a.unit_price_micros))
            })?;
        let extended = chosen
            .unit_price_micros
            .saturating_mul(u64::from(order_qty));
        Some((order_qty, chosen.unit_price_micros, extended))
    }

    /// Distinct currencies present across this offer's price breaks.
    pub fn currencies(&self) -> Vec<Currency> {
        let mut out = Vec::new();
        for b in &self.breaks {
            if !out.contains(&b.currency) {
                out.push(b.currency);
            }
        }
        out
    }
}

/// One part lookup requested from a [`SupplySource`].
#[derive(
    Clone, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize, JsonSchema,
)]
pub struct SupplyQuery {
    pub mpn: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub manufacturer: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub quantity_needed: Option<u32>,
}

impl SupplyQuery {
    /// Normalized lookup key used to join BOM lines with supply results.
    pub fn normalized_mpn(&self) -> String {
        normalize_token(&self.mpn)
    }

    /// Normalized manufacturer token, if present and non-empty.
    pub fn normalized_manufacturer(&self) -> Option<String> {
        self.manufacturer
            .as_deref()
            .map(normalize_token)
            .filter(|s| !s.is_empty())
    }
}

/// Result returned by a [`SupplySource`] for one [`SupplyQuery`].
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct SupplyLookupResult {
    pub query: SupplyQuery,
    pub offers: Vec<OfferQuote>,
    pub stale: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fetched_at_unix: Option<u64>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub notices: Vec<String>,
}

/// Pure, host-injected source of distributor stock, lifecycle and price quotes.
///
/// Injected into automation `Session` as `Option<Arc<dyn SupplySource>>`. When
/// `None` (or unconfigured), Sparksmith runs 100% offline without error.
pub trait SupplySource: Send + Sync {
    /// Look up supply offers for every query in `queries`.
    fn lookup(&self, queries: &[SupplyQuery]) -> Vec<SupplyLookupResult>;

    /// Whether at least one live supply provider is configured.
    fn is_configured(&self) -> bool {
        true
    }

    /// Human-readable label for the configured source(s).
    fn source_label(&self) -> String {
        "Supply".into()
    }
}

/// Exact integer-micro cost summary for one build quantity (`1`, `10`, `100`, `1000`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct QuantityCost {
    pub build_qty: u32,
    pub currency: Currency,
    /// Sum of extended costs across all priced fitted lines for `build_qty` boards.
    pub total_micros: u64,
    /// Exact integer micros per board (`total_micros / build_qty`).
    pub per_board_micros: u64,
    pub priced_lines: usize,
    pub unpriced_lines: usize,
    pub stock_shortfall_lines: usize,
}

/// Exact integer-micro cost for one BOM line at one build quantity.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct LineQuantityCost {
    pub build_qty: u32,
    pub required_qty: u32,
    pub order_qty: u32,
    pub unit_price_micros: u64,
    pub extended_price_micros: u64,
    pub currency: Currency,
    pub distributor: String,
    pub sku: String,
    pub stock_shortfall: bool,
}

/// Category of supply-chain warning on a BOM line.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum SupplyWarningKind {
    UnresolvedPart,
    Unpriced,
    OutOfStock,
    LowStock,
    Nrnd,
    Obsolete,
    StaleQuote,
    MixedCurrency,
}

/// One actionable supply-chain warning tied to designators.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct SupplyWarning {
    pub kind: SupplyWarningKind,
    pub designators: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mpn: Option<String>,
    pub message: String,
}

/// Summary of cache freshness across the BOM.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct CacheStaleness {
    /// `true` when no live supply provider is configured or installed.
    pub offline_only: bool,
    pub stale_lines: usize,
    pub fresh_lines: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub oldest_fetched_at_unix: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub newest_fetched_at_unix: Option<u64>,
}

/// One BOM line enriched with volatile supply quotes and per-quantity pricing.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct BomSupplyLine {
    pub line: BomLine,
    pub lifecycle: LifecycleStatus,
    pub total_stock: u64,
    pub offers: Vec<OfferQuote>,
    pub pricing: Vec<LineQuantityCost>,
    pub stale: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fetched_at_unix: Option<u64>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub warnings: Vec<SupplyWarning>,
}

/// Aggregated BOM cost rollup across build quantities `[1, 10, 100, 1000]`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct BomCostRollup {
    pub currency: Currency,
    pub quantities: Vec<QuantityCost>,
    pub total_fitted_lines: usize,
    pub unpriced_lines: usize,
    pub low_stock_lines: usize,
    pub obsolete_lines: usize,
    pub nrnd_lines: usize,
    pub warnings: Vec<SupplyWarning>,
    pub staleness: CacheStaleness,
}

impl BomCostRollup {
    /// Look up the rollup row for a specific build quantity.
    pub fn for_quantity(&self, build_qty: u32) -> Option<&QuantityCost> {
        self.quantities.iter().find(|q| q.build_qty == build_qty)
    }
}

/// Full reply of `bom.supply_status`.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct BomSupplyReport {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub variant: Option<String>,
    pub source_configured: bool,
    pub lines: Vec<BomSupplyLine>,
    pub rollup: BomCostRollup,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub notices: Vec<String>,
}

/// Build deduplicated [`SupplyQuery`] items for every fitted BOM line with an MPN.
pub fn bom_supply_queries(bom: &BomReport) -> Vec<SupplyQuery> {
    let mut seen: BTreeMap<(String, Option<String>), SupplyQuery> = BTreeMap::new();
    for line in &bom.lines {
        if !line.fitted {
            continue;
        }
        let Some(mpn) = line.mpn.as_deref().map(str::trim).filter(|s| !s.is_empty()) else {
            continue;
        };
        let manufacturer = line
            .manufacturer
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        let key = (
            normalize_token(mpn),
            manufacturer.as_deref().map(normalize_token),
        );
        seen.entry(key)
            .and_modify(|q| {
                q.quantity_needed =
                    Some(q.quantity_needed.unwrap_or(0).saturating_add(line.quantity));
            })
            .or_insert_with(|| SupplyQuery {
                mpn: mpn.to_owned(),
                manufacturer,
                quantity_needed: Some(line.quantity),
            });
    }
    seen.into_values().collect()
}

/// Join a [`BomReport`] with supply lookup results and compute exact
/// integer-micro cost rollups across `build_quantities` (defaulting to
/// `[1, 10, 100, 1000]` when empty).
pub fn compute_bom_supply(
    bom: &BomReport,
    results: &[SupplyLookupResult],
    source_configured: bool,
    currency: Currency,
    build_quantities: &[u32],
) -> BomSupplyReport {
    let quantities: Vec<u32> = if build_quantities.is_empty() {
        DEFAULT_BUILD_QUANTITIES.to_vec()
    } else {
        let mut qs: Vec<u32> = build_quantities
            .iter()
            .copied()
            .filter(|&q| q > 0)
            .collect();
        qs.sort_unstable();
        qs.dedup();
        if qs.is_empty() {
            DEFAULT_BUILD_QUANTITIES.to_vec()
        } else {
            qs
        }
    };

    // Index results by (normalized mpn, normalized mfr) and fallback by normalized mpn.
    let mut by_exact: BTreeMap<(String, String), &SupplyLookupResult> = BTreeMap::new();
    let mut by_mpn: BTreeMap<String, &SupplyLookupResult> = BTreeMap::new();
    let mut notices: Vec<String> = Vec::new();
    for result in results {
        let mpn_key = result.query.normalized_mpn();
        if !mpn_key.is_empty() {
            if let Some(mfr_key) = result.query.normalized_manufacturer() {
                by_exact.insert((mpn_key.clone(), mfr_key), result);
            }
            by_mpn.entry(mpn_key).or_insert(result);
        }
        for notice in &result.notices {
            if !notices.contains(notice) {
                notices.push(notice.clone());
            }
        }
    }

    let mut qty_totals: Vec<QuantityCost> = quantities
        .iter()
        .map(|&build_qty| QuantityCost {
            build_qty,
            currency,
            total_micros: 0,
            per_board_micros: 0,
            priced_lines: 0,
            unpriced_lines: 0,
            stock_shortfall_lines: 0,
        })
        .collect();

    let mut supply_lines = Vec::with_capacity(bom.lines.len());
    let mut all_warnings = Vec::new();
    let mut total_fitted_lines = 0usize;
    let mut unpriced_lines = 0usize;
    let mut low_stock_lines = 0usize;
    let mut obsolete_lines = 0usize;
    let mut nrnd_lines = 0usize;
    let mut staleness = CacheStaleness {
        offline_only: !source_configured,
        ..CacheStaleness::default()
    };

    for line in &bom.lines {
        let mut line_warnings = Vec::new();
        let matched = line
            .mpn
            .as_deref()
            .map(normalize_token)
            .filter(|k| !k.is_empty())
            .and_then(|mpn_key| {
                let mfr_key = line
                    .manufacturer
                    .as_deref()
                    .map(normalize_token)
                    .filter(|s| !s.is_empty());
                mfr_key
                    .and_then(|m| by_exact.get(&(mpn_key.clone(), m)).copied())
                    .or_else(|| by_mpn.get(&mpn_key).copied())
            });

        let offers: Vec<OfferQuote> = matched.map(|r| r.offers.clone()).unwrap_or_default();
        let total_stock: u64 = offers
            .iter()
            .fold(0u64, |acc, o| acc.saturating_add(o.stock));
        let lifecycle = aggregate_lifecycle(&offers);
        let stale = matched.is_some_and(|r| r.stale || r.offers.iter().any(|o| o.stale));
        let fetched_at_unix = matched.and_then(|r| {
            r.fetched_at_unix.or_else(|| {
                r.offers
                    .iter()
                    .map(|o| o.fetched_at_unix)
                    .filter(|&t| t > 0)
                    .min()
            })
        });

        let mut pricing = Vec::new();
        if line.fitted {
            total_fitted_lines += 1;

            if let Some(ts) = fetched_at_unix {
                staleness.oldest_fetched_at_unix = Some(
                    staleness
                        .oldest_fetched_at_unix
                        .map_or(ts, |old| old.min(ts)),
                );
                staleness.newest_fetched_at_unix = Some(
                    staleness
                        .newest_fetched_at_unix
                        .map_or(ts, |new| new.max(ts)),
                );
            }
            if !offers.is_empty() {
                if stale {
                    staleness.stale_lines += 1;
                } else {
                    staleness.fresh_lines += 1;
                }
            }

            if line.state != PurchasingState::Resolved || line.mpn.is_none() {
                line_warnings.push(SupplyWarning {
                    kind: SupplyWarningKind::UnresolvedPart,
                    designators: line.designators.clone(),
                    mpn: line.mpn.clone(),
                    message: format!(
                        "{}: no resolved manufacturer part assigned",
                        join_designators(&line.designators)
                    ),
                });
            }

            let mut any_priced = false;
            let mut has_other_currency = false;
            for (slot, &build_qty) in qty_totals.iter_mut().zip(&quantities) {
                let required_qty = line.quantity.saturating_mul(build_qty);
                if let Some(best) = best_offer_for_qty(&offers, required_qty, currency) {
                    any_priced = true;
                    slot.total_micros =
                        slot.total_micros.saturating_add(best.extended_price_micros);
                    slot.priced_lines += 1;
                    if best.stock_shortfall {
                        slot.stock_shortfall_lines += 1;
                    }
                    pricing.push(LineQuantityCost {
                        build_qty,
                        required_qty,
                        order_qty: best.order_qty,
                        unit_price_micros: best.unit_price_micros,
                        extended_price_micros: best.extended_price_micros,
                        currency,
                        distributor: best.distributor,
                        sku: best.sku,
                        stock_shortfall: best.stock_shortfall,
                    });
                } else {
                    slot.unpriced_lines += 1;
                    if offers
                        .iter()
                        .any(|o| !o.breaks.is_empty() && !o.currencies().contains(&currency))
                    {
                        has_other_currency = true;
                    }
                }
            }

            if !any_priced {
                unpriced_lines += 1;
                if has_other_currency {
                    line_warnings.push(SupplyWarning {
                        kind: SupplyWarningKind::MixedCurrency,
                        designators: line.designators.clone(),
                        mpn: line.mpn.clone(),
                        message: format!(
                            "{}: quotes are not available in {}",
                            join_designators(&line.designators),
                            currency.code()
                        ),
                    });
                } else if line.mpn.is_some() {
                    line_warnings.push(SupplyWarning {
                        kind: SupplyWarningKind::Unpriced,
                        designators: line.designators.clone(),
                        mpn: line.mpn.clone(),
                        message: format!(
                            "{}: no price quote available",
                            join_designators(&line.designators)
                        ),
                    });
                }
            }

            if !offers.is_empty() {
                let low_threshold = u64::from(line.quantity).saturating_mul(LOW_STOCK_MULTIPLIER);
                if total_stock == 0 {
                    low_stock_lines += 1;
                    line_warnings.push(SupplyWarning {
                        kind: SupplyWarningKind::OutOfStock,
                        designators: line.designators.clone(),
                        mpn: line.mpn.clone(),
                        message: format!(
                            "{}: out of stock across all quoted distributors",
                            join_designators(&line.designators)
                        ),
                    });
                } else if total_stock < low_threshold {
                    low_stock_lines += 1;
                    line_warnings.push(SupplyWarning {
                        kind: SupplyWarningKind::LowStock,
                        designators: line.designators.clone(),
                        mpn: line.mpn.clone(),
                        message: format!(
                            "{}: low distributor stock ({total_stock} available)",
                            join_designators(&line.designators)
                        ),
                    });
                }
            }

            match lifecycle {
                LifecycleStatus::Obsolete => {
                    obsolete_lines += 1;
                    line_warnings.push(SupplyWarning {
                        kind: SupplyWarningKind::Obsolete,
                        designators: line.designators.clone(),
                        mpn: line.mpn.clone(),
                        message: format!(
                            "{}: part is marked obsolete",
                            join_designators(&line.designators)
                        ),
                    });
                }
                LifecycleStatus::Nrnd => {
                    nrnd_lines += 1;
                    line_warnings.push(SupplyWarning {
                        kind: SupplyWarningKind::Nrnd,
                        designators: line.designators.clone(),
                        mpn: line.mpn.clone(),
                        message: format!(
                            "{}: part is not recommended for new designs (NRND)",
                            join_designators(&line.designators)
                        ),
                    });
                }
                LifecycleStatus::Active | LifecycleStatus::Unknown => {}
            }

            if stale && !offers.is_empty() {
                line_warnings.push(SupplyWarning {
                    kind: SupplyWarningKind::StaleQuote,
                    designators: line.designators.clone(),
                    mpn: line.mpn.clone(),
                    message: format!(
                        "{}: showing cached supply quote (stale)",
                        join_designators(&line.designators)
                    ),
                });
            }
        }

        all_warnings.extend(line_warnings.iter().cloned());
        supply_lines.push(BomSupplyLine {
            line: line.clone(),
            lifecycle,
            total_stock,
            offers,
            pricing,
            stale,
            fetched_at_unix,
            warnings: line_warnings,
        });
    }

    for slot in &mut qty_totals {
        if slot.build_qty > 0 {
            slot.per_board_micros = slot.total_micros / u64::from(slot.build_qty);
        }
    }

    BomSupplyReport {
        variant: bom.variant.clone(),
        source_configured,
        lines: supply_lines,
        rollup: BomCostRollup {
            currency,
            quantities: qty_totals,
            total_fitted_lines,
            unpriced_lines,
            low_stock_lines,
            obsolete_lines,
            nrnd_lines,
            warnings: all_warnings,
            staleness,
        },
        notices,
    }
}

/// Which operation applies a verified alternate part swap.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum SwapActionKind {
    /// Direct drop-in for the same component revision (`instance.assign_part`).
    AssignPart,
    /// Footprint- and electrically-compatible substitute (`variant.set_part`).
    VariantSetPart,
}

/// Deterministic compatibility verification result for an alternate candidate.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct AlternateFitReport {
    /// Verified by `instances::variants::substitute_fit` (identical land pattern).
    pub footprint_compatible: bool,
    /// Verified by `instances::variants::substitute_fit` (identical pad grouping & ties).
    pub pin_grouping_compatible: bool,
    /// Verified by `fields::satisfies` / `instances::rating_findings` on every requirement.
    pub electrical_compatible: bool,
    /// Verified by applying the swap on an isolated `Engine::fork()`.
    pub fork_verified: bool,
    /// `true` when the candidate implements the exact same component revision & binding.
    pub same_component_revision: bool,
    pub package: String,
    pub footprint: String,
    pub checked_requirements: usize,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub unmet_findings: Vec<String>,
}

/// A verified compatible alternate part candidate, with optional supply quotes.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct AlternateCandidate {
    pub part: PartRef,
    pub manufacturer: String,
    pub mpn: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub value: Option<String>,
    pub fit: AlternateFitReport,
    pub recommended_action: SwapActionKind,
    pub lifecycle: LifecycleStatus,
    pub total_stock: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unit_price_micros_1: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unit_price_micros_100: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub currency: Option<Currency>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub offers: Vec<OfferQuote>,
    pub stale: bool,
}

/// Full reply of `bom.suggest_alternates`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct AlternatesReport {
    pub instances: Vec<Id>,
    pub designators: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub current_part: Option<PartRef>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub current_mpn: Option<String>,
    pub candidates: Vec<AlternateCandidate>,
    pub rejected_count: usize,
    pub source_configured: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub notices: Vec<String>,
}

/// Deterministically verify whether `candidate` fits `instance` in `project`:
///
/// 1. Physical land pattern and pad grouping (via `instances::variants::substitute_fit`).
/// 2. Electrical specifications against every instance requirement (via
///    `instances::requirements`, `fields::satisfies`, and `instances::rating_findings`).
///
/// Returns `Ok(AlternateFitReport)` only when ALL physical, pin-grouping, and
/// electrical checks pass. Returns `Err(reason)` when the candidate is rejected.
pub fn verify_candidate_fit(
    project: &Project,
    instance: &ComponentInstance,
    candidate: PartRef,
) -> std::result::Result<AlternateFitReport, String> {
    let library = &project.library;
    let physical = instances::variants::substitute_fit(library, instance, candidate)
        .map_err(|e| e.to_string())?;
    let part = library
        .part(candidate)
        .ok_or_else(|| "Candidate part is missing from the project library.".to_owned())?;

    // Check every requirement through both `instances::rating_findings` (which handles
    // multi-basis tolerances and unrated specs) and `fields::satisfies` directly.
    let requirements = instances::requirements(library, instance).map_err(|e| e.to_string())?;
    let mut unmet: Vec<String> =
        instances::rating_findings(library, instance, candidate, &part.definition)
            .into_iter()
            .map(|f| f.message)
            .collect();

    if unmet.is_empty() {
        for req in &requirements {
            if let Some(spec) = part
                .definition
                .specs
                .iter()
                .find(|s| s.field.id == req.field.id)
            {
                for finding in fields::satisfies(req, spec) {
                    if !unmet.contains(&finding.message) {
                        unmet.push(finding.message);
                    }
                }
            }
        }
    }

    if !unmet.is_empty() {
        return Err(unmet.join("; "));
    }

    let same_component = part.definition.component == instance.component;
    let same_binding = library
        .component(instance.component)
        .and_then(|c| {
            instance
                .physical
                .and_then(|p| c.definition.implementation(p.binding))
        })
        .is_some_and(|b| b == part.definition.binding);

    Ok(AlternateFitReport {
        footprint_compatible: true,
        pin_grouping_compatible: true,
        electrical_compatible: true,
        fork_verified: false,
        same_component_revision: same_component && same_binding,
        package: physical.package.meta.name.clone(),
        footprint: physical.footprint.meta.name.clone(),
        checked_requirements: requirements.len(),
        unmet_findings: Vec::new(),
    })
}

/// Format a candidate Part's rated values as concise BOM value text.
pub fn part_display_value(project: &Project, candidate: PartRef) -> Option<String> {
    let library = &project.library;
    let part = library.part(candidate)?;
    let texts: BTreeMap<crate::ids::DefinitionId, String> = part
        .definition
        .specs
        .iter()
        .filter_map(|spec| {
            let view = library.field_view(spec.field)?;
            let text = fields::display(
                &spec.value,
                &view.field.definition.value_type,
                view.kind_body(),
            );
            Some((spec.field.id, text))
        })
        .collect();
    if let Some(template) = library
        .component(part.definition.component)
        .and_then(|c| c.definition.value_template.as_ref())
        && let Some(rendered) = template.render(|lineage| texts.get(&lineage).cloned())
    {
        return Some(rendered);
    }
    let joined: Vec<String> = part
        .definition
        .specs
        .iter()
        .filter_map(|s| texts.get(&s.field.id))
        .map(|t| t.trim().to_owned())
        .filter(|t| !t.is_empty())
        .collect();
    (!joined.is_empty()).then(|| joined.join(" "))
}

/// Populate supply metadata on an [`AlternateCandidate`] from matched offers.
pub fn attach_candidate_offers(
    candidate: &mut AlternateCandidate,
    result: Option<&SupplyLookupResult>,
    currency: Currency,
) {
    let Some(result) = result else {
        return;
    };
    candidate.offers = result.offers.clone();
    candidate.stale = result.stale || result.offers.iter().any(|o| o.stale);
    candidate.total_stock = result
        .offers
        .iter()
        .fold(0u64, |acc, o| acc.saturating_add(o.stock));
    candidate.lifecycle = aggregate_lifecycle(&result.offers);
    if let Some(best1) = best_offer_for_qty(&result.offers, 1, currency) {
        candidate.unit_price_micros_1 = Some(best1.unit_price_micros);
        candidate.currency = Some(currency);
    }
    if let Some(best100) = best_offer_for_qty(&result.offers, 100, currency) {
        candidate.unit_price_micros_100 = Some(best100.unit_price_micros);
        candidate.currency = Some(currency);
    }
}

/// Deterministic ranking for verified alternate candidates.
pub fn sort_alternate_candidates(candidates: &mut [AlternateCandidate]) {
    candidates.sort_by(|a, b| {
        a.lifecycle
            .preference_rank()
            .cmp(&b.lifecycle.preference_rank())
            .then_with(|| {
                let rank = |k: SwapActionKind| match k {
                    SwapActionKind::AssignPart => 0u8,
                    SwapActionKind::VariantSetPart => 1u8,
                };
                rank(a.recommended_action).cmp(&rank(b.recommended_action))
            })
            .then_with(|| (b.total_stock > 0).cmp(&(a.total_stock > 0)))
            .then_with(|| {
                let price_a = a
                    .unit_price_micros_100
                    .or(a.unit_price_micros_1)
                    .unwrap_or(u64::MAX);
                let price_b = b
                    .unit_price_micros_100
                    .or(b.unit_price_micros_1)
                    .unwrap_or(u64::MAX);
                price_a.cmp(&price_b)
            })
            .then_with(|| b.total_stock.cmp(&a.total_stock))
            .then_with(|| a.mpn.cmp(&b.mpn))
            .then_with(|| a.part.id.cmp(&b.part.id))
    });
}

struct BestOffer {
    order_qty: u32,
    unit_price_micros: u64,
    extended_price_micros: u64,
    distributor: String,
    sku: String,
    stock_shortfall: bool,
}

fn best_offer_for_qty(
    offers: &[OfferQuote],
    required_qty: u32,
    currency: Currency,
) -> Option<BestOffer> {
    let mut best: Option<BestOffer> = None;
    for offer in offers {
        let Some((order_qty, unit_price_micros, extended_price_micros)) =
            offer.quote_for(required_qty, currency)
        else {
            continue;
        };
        let stock_shortfall = offer.stock < u64::from(order_qty);
        let candidate = BestOffer {
            order_qty,
            unit_price_micros,
            extended_price_micros,
            distributor: offer.distributor.clone(),
            sku: offer.sku.clone(),
            stock_shortfall,
        };
        let replace = match &best {
            None => true,
            Some(current) => {
                (
                    candidate.stock_shortfall,
                    candidate.extended_price_micros,
                    &candidate.distributor,
                    &candidate.sku,
                ) < (
                    current.stock_shortfall,
                    current.extended_price_micros,
                    &current.distributor,
                    &current.sku,
                )
            }
        };
        if replace {
            best = Some(candidate);
        }
    }
    best
}

fn aggregate_lifecycle(offers: &[OfferQuote]) -> LifecycleStatus {
    // Most severe known lifecycle wins: Obsolete > Nrnd > Active > Unknown.
    if offers
        .iter()
        .any(|o| o.lifecycle == LifecycleStatus::Obsolete)
    {
        LifecycleStatus::Obsolete
    } else if offers.iter().any(|o| o.lifecycle == LifecycleStatus::Nrnd) {
        LifecycleStatus::Nrnd
    } else if offers
        .iter()
        .any(|o| o.lifecycle == LifecycleStatus::Active)
    {
        LifecycleStatus::Active
    } else {
        LifecycleStatus::Unknown
    }
}

fn normalize_token(raw: &str) -> String {
    raw.trim().to_ascii_uppercase()
}

fn join_designators(designators: &[String]) -> String {
    if designators.len() <= 4 {
        designators.join(", ")
    } else {
        let shown = designators[..4].join(", ");
        format!("{shown} +{}", designators.len() - 4)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ids::{ComponentRef, DefinitionId, Revision};

    fn sample_line(
        designators: &[&str],
        mpn: Option<&str>,
        mfr: Option<&str>,
        fitted: bool,
    ) -> BomLine {
        BomLine {
            component: ComponentRef::new(DefinitionId(1), Revision::FIRST),
            footprint: None,
            part: mpn.map(|_| PartRef::new(DefinitionId(10), Revision::FIRST)),
            manufacturer: mfr.map(str::to_owned),
            mpn: mpn.map(str::to_owned),
            values: Vec::new(),
            designators: designators.iter().map(|s| (*s).to_owned()).collect(),
            instances: (0..designators.len() as u64).collect(),
            quantity: designators.len() as u32,
            unresolved: mpn.is_none(),
            state: if mpn.is_some() {
                PurchasingState::Resolved
            } else {
                PurchasingState::NoPart
            },
            fitted,
        }
    }

    #[test]
    fn integer_micro_price_breaks_roll_up_exactly_across_1_10_100_1000() {
        let bom = BomReport {
            lines: vec![
                // Qty 2 per board: total needed at [1, 10, 100, 1000] = [2, 20, 200, 2000]
                sample_line(&["R1", "R2"], Some("RC0603FR-0710KL"), Some("Yageo"), true),
                // Qty 1 per board: total needed at [1, 10, 100, 1000] = [1, 10, 100, 1000]
                sample_line(&["U1"], Some("STM32G030F6P6"), Some("ST"), true),
                // Unfitted DNP part must not affect totals
                sample_line(&["R99"], Some("DNP-PART"), Some("Yageo"), false),
            ],
            unresolved: 0,
            variant: None,
        };

        let results = vec![
            SupplyLookupResult {
                query: SupplyQuery {
                    mpn: "RC0603FR-0710KL".into(),
                    manufacturer: Some("Yageo".into()),
                    quantity_needed: Some(2),
                },
                offers: vec![OfferQuote {
                    distributor: "DigiKey".into(),
                    sku: "311-10.0KHRCT-ND".into(),
                    mpn: "RC0603FR-0710KL".into(),
                    stock: 50_000,
                    moq: 1,
                    lifecycle: LifecycleStatus::Active,
                    breaks: vec![
                        PriceBreak {
                            min_qty: 1,
                            unit_price_micros: 100_000,
                            currency: Currency::Usd,
                        }, // $0.10
                        PriceBreak {
                            min_qty: 10,
                            unit_price_micros: 40_000,
                            currency: Currency::Usd,
                        }, // $0.04
                        PriceBreak {
                            min_qty: 100,
                            unit_price_micros: 12_000,
                            currency: Currency::Usd,
                        }, // $0.012
                        PriceBreak {
                            min_qty: 1000,
                            unit_price_micros: 4_500,
                            currency: Currency::Usd,
                        }, // $0.0045
                    ],
                    fetched_at_unix: 1_700_000_000,
                    stale: false,
                    manufacturer: Some("Yageo".into()),
                    product_url: None,
                }],
                stale: false,
                fetched_at_unix: Some(1_700_000_000),
                notices: Vec::new(),
            },
            SupplyLookupResult {
                query: SupplyQuery {
                    mpn: "STM32G030F6P6".into(),
                    manufacturer: Some("ST".into()),
                    quantity_needed: Some(1),
                },
                offers: vec![OfferQuote {
                    distributor: "Mouser".into(),
                    sku: "511-STM32G030F6P6".into(),
                    mpn: "STM32G030F6P6".into(),
                    stock: 500,
                    moq: 1,
                    lifecycle: LifecycleStatus::Active,
                    breaks: vec![
                        PriceBreak {
                            min_qty: 1,
                            unit_price_micros: 1_500_000,
                            currency: Currency::Usd,
                        }, // $1.50
                        PriceBreak {
                            min_qty: 10,
                            unit_price_micros: 1_250_000,
                            currency: Currency::Usd,
                        }, // $1.25
                        PriceBreak {
                            min_qty: 100,
                            unit_price_micros: 950_000,
                            currency: Currency::Usd,
                        }, // $0.95
                        PriceBreak {
                            min_qty: 1000,
                            unit_price_micros: 720_000,
                            currency: Currency::Usd,
                        }, // $0.72
                    ],
                    fetched_at_unix: 1_700_000_050,
                    stale: false,
                    manufacturer: Some("ST".into()),
                    product_url: None,
                }],
                stale: false,
                fetched_at_unix: Some(1_700_000_050),
                notices: Vec::new(),
            },
        ];

        let report = compute_bom_supply(&bom, &results, true, Currency::Usd, &[]);
        assert_eq!(report.rollup.total_fitted_lines, 2);
        assert_eq!(report.rollup.unpriced_lines, 0);
        assert_eq!(report.rollup.quantities.len(), 4);

        // 1 board: 2 * $0.10 + 1 * $1.50 = $1.70 = 1_700_000 micros
        let q1 = report.rollup.for_quantity(1);
        assert_eq!(q1.map(|q| q.total_micros), Some(1_700_000));
        assert_eq!(q1.map(|q| q.per_board_micros), Some(1_700_000));
        assert_eq!(q1.map(|q| q.stock_shortfall_lines), Some(0));

        // 10 boards: 20 * $0.04 + 10 * $1.25 = $0.80 + $12.50 = $13.30 = 13_300_000 micros
        let q10 = report.rollup.for_quantity(10);
        assert_eq!(q10.map(|q| q.total_micros), Some(13_300_000));
        assert_eq!(q10.map(|q| q.per_board_micros), Some(1_330_000));

        // 100 boards: 200 * $0.012 + 100 * $0.95 = $2.40 + $95.00 = $97.40 = 97_400_000 micros
        let q100 = report.rollup.for_quantity(100);
        assert_eq!(q100.map(|q| q.total_micros), Some(97_400_000));
        assert_eq!(q100.map(|q| q.per_board_micros), Some(974_000));
        assert_eq!(q100.map(|q| q.stock_shortfall_lines), Some(0));

        // 1000 boards: 2000 * $0.0045 + 1000 * $0.72 = $9.00 + $720.00 = $729.00 = 729_000_000 micros
        // U1 only has 500 in stock -> 1 stock shortfall at 1000 boards!
        let q1000 = report.rollup.for_quantity(1000);
        assert_eq!(q1000.map(|q| q.total_micros), Some(729_000_000));
        assert_eq!(q1000.map(|q| q.per_board_micros), Some(729_000));
        assert_eq!(q1000.map(|q| q.stock_shortfall_lines), Some(1));
    }

    #[test]
    fn offline_and_risk_warnings_and_currency_isolation_are_exact() {
        let bom = BomReport {
            lines: vec![
                sample_line(&["C1"], Some("OBS-CAP"), Some("Acme"), true),
                sample_line(&["R1"], Some("EUR-ONLY"), Some("EuroCo"), true),
                sample_line(&["R2"], None, None, true),
            ],
            unresolved: 1,
            variant: None,
        };
        let results = vec![
            SupplyLookupResult {
                query: SupplyQuery {
                    mpn: "OBS-CAP".into(),
                    manufacturer: Some("Acme".into()),
                    quantity_needed: Some(1),
                },
                offers: vec![OfferQuote {
                    distributor: "LCSC".into(),
                    sku: "C12345".into(),
                    mpn: "OBS-CAP".into(),
                    stock: 0,
                    moq: 1,
                    lifecycle: LifecycleStatus::Obsolete,
                    breaks: vec![PriceBreak {
                        min_qty: 1,
                        unit_price_micros: 50_000,
                        currency: Currency::Usd,
                    }],
                    fetched_at_unix: 1_700_000_000,
                    stale: true,
                    manufacturer: Some("Acme".into()),
                    product_url: None,
                }],
                stale: true,
                fetched_at_unix: Some(1_700_000_000),
                notices: Vec::new(),
            },
            SupplyLookupResult {
                query: SupplyQuery {
                    mpn: "EUR-ONLY".into(),
                    manufacturer: Some("EuroCo".into()),
                    quantity_needed: Some(1),
                },
                offers: vec![OfferQuote {
                    distributor: "Mouser".into(),
                    sku: "EUR-1".into(),
                    mpn: "EUR-ONLY".into(),
                    stock: 500,
                    moq: 1,
                    lifecycle: LifecycleStatus::Nrnd,
                    breaks: vec![PriceBreak {
                        min_qty: 1,
                        unit_price_micros: 100_000,
                        currency: Currency::Eur,
                    }],
                    fetched_at_unix: 1_700_000_100,
                    stale: false,
                    manufacturer: Some("EuroCo".into()),
                    product_url: None,
                }],
                stale: false,
                fetched_at_unix: Some(1_700_000_100),
                notices: Vec::new(),
            },
        ];

        let report = compute_bom_supply(&bom, &results, false, Currency::Usd, &[1, 10]);
        assert!(report.rollup.staleness.offline_only);
        assert_eq!(report.rollup.staleness.stale_lines, 1);
        assert_eq!(report.rollup.staleness.fresh_lines, 1);
        assert_eq!(report.rollup.obsolete_lines, 1);
        assert_eq!(report.rollup.nrnd_lines, 1);
        assert_eq!(report.rollup.low_stock_lines, 1);
        // EUR-ONLY and unresolved R2 must NOT be added to USD totals
        assert_eq!(report.rollup.unpriced_lines, 2);
        assert_eq!(
            report.rollup.for_quantity(1).map(|q| q.total_micros),
            Some(50_000)
        );
        assert!(
            report
                .rollup
                .warnings
                .iter()
                .any(|w| w.kind == SupplyWarningKind::MixedCurrency)
        );
        assert!(
            report
                .rollup
                .warnings
                .iter()
                .any(|w| w.kind == SupplyWarningKind::StaleQuote)
        );
    }

    #[test]
    fn format_micros_is_exact_without_floats() {
        assert_eq!(format_micros(0, Currency::Usd), "$0.00");
        assert_eq!(format_micros(1_250_000, Currency::Usd), "$1.25");
        assert_eq!(format_micros(4_500, Currency::Usd), "$0.0045");
        assert_eq!(format_micros(12_000, Currency::Eur), "€0.012");
        assert_eq!(format_micros(1_000_050, Currency::Gbp), "£1.0001");
    }
}
