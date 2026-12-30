//! AI credit and search with AI (contract 1.4): the public routes a signed-in
//! client reads its credit from and asks a search in plain words with.
//!
//! Money is in nano-euros (`_neur`, 10⁻⁹ EUR), whole numbers, so a client
//! adds and shows amounts without rounding. Credit is prepaid; a request
//! needs credit that is free (the balance less what running requests hold)
//! and is refused with 402 [`crate::status::codes::AI_NO_CREDIT`] without
//! it. What a request costs is the server's to work out; a client only
//! shows the amounts it is given.
use crate::limits::MAX_SEARCH_BYTES;
use crate::version::FORMAT;
use crate::{Error, Result, decode};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};

/// Nano-euros in one euro.
pub const NANO_PER_EURO: i64 = 1_000_000_000;
/// Nano-euros in one euro-cent (`€0.01`).
pub const NANO_PER_CENT: i64 = 10_000_000;
/// Nano-euros in one ten-thousandth of a euro (`€0.0001`).
const NANO_PER_TEN_THOUSANDTH: u64 = 100_000;
/// Boundary where 4-decimal sub-cent formatting rolls over to nearest-cent
/// (`€0.01`) half-up rounding (`9_950_000` neur = €0.00995).
const SUB_CENT_ROUND_THRESHOLD: u64 = 9_950_000;

/// Canonical euro formatting for nano-euro (`10^-9` EUR) balances and costs,
/// shared verbatim between Desktop (`hub-contract`) and Hub Web (F13):
/// - `0` -> `"€0.00"`
/// - Negative amounts always use ASCII hyphen `'-'` (e.g. `"-€0.15"`, `"-€2.00"`).
/// - `0 < |neur| < 100_000` (below €0.0001): `"< €0.0001"` (or `"-< €0.0001"` if negative).
/// - `100_000 <= |neur| < 9_950_000`: half-up round to 4 decimals (`0.0001` EUR =
///   `100_000` neur), stripping trailing zeros after the decimal point
///   (`100_000 -> "€0.0001"`, `3_000_000 -> "€0.003"`, `3_500_000 -> "€0.0035"`,
///   `8_300_000 -> "€0.0083"`, `9_949_999 -> "€0.0099"`).
/// - `|neur| >= 9_950_000`: half-up round to nearest cent (`10_000_000` neur = €0.01)
///   with exactly 2 decimal places (`9_950_000 -> "€0.01"`, `15_000_000 -> "€0.02"`,
///   `19_900_000 -> "€0.02"`, `1_999_900_000 -> "€2.00"`).
pub fn format_eur(neur: i64) -> String {
    let neg = neur < 0;
    let abs = neur.unsigned_abs();
    let sign = if neg { "-" } else { "" };
    if abs == 0 {
        return "€0.00".to_owned();
    }
    if abs < NANO_PER_TEN_THOUSANDTH {
        return format!("{sign}< €0.0001");
    }
    if abs < SUB_CENT_ROUND_THRESHOLD {
        // Half-up rounding to 0.0001 EUR units (100_000 neur; half = 50_000 neur).
        let ten_thousandths =
            abs.saturating_add(NANO_PER_TEN_THOUSANDTH / 2) / NANO_PER_TEN_THOUSANDTH;
        let frac = format!("{ten_thousandths:04}");
        let shown = frac.trim_end_matches('0');
        return format!("{sign}€0.{shown}");
    }
    // Nearest-cent half-up rounding (10_000_000 neur = €0.01; half = 5_000_000 neur).
    let cents = abs.saturating_add((NANO_PER_CENT as u64) / 2) / (NANO_PER_CENT as u64);
    let euros = cents / 100;
    let rem_cents = cents % 100;
    format!("{sign}€{euros}.{rem_cents:02}")
}

/// Golden boundary vectors for [`format_eur`] (shared cross-product spec for F13).
pub const CREDIT_FORMAT_VECTORS: &[(i64, &str)] = &[
    (0, "€0.00"),
    (1, "< €0.0001"),
    (50_000, "< €0.0001"),
    (99_999, "< €0.0001"),
    (100_000, "€0.0001"),
    (3_000_000, "€0.003"),
    (3_500_000, "€0.0035"),
    (8_300_000, "€0.0083"),
    (9_949_999, "€0.0099"),
    (9_950_000, "€0.01"),
    (10_000_000, "€0.01"),
    (14_999_999, "€0.01"),
    (15_000_000, "€0.02"),
    (19_900_000, "€0.02"),
    (420_000_000, "€0.42"),
    (1_994_999_999, "€1.99"),
    (1_995_000_000, "€2.00"),
    (1_999_900_000, "€2.00"),
    (5_000_000_000, "€5.00"),
    (-150_000_000, "-€0.15"),
    (-1_999_900_000, "-€2.00"),
];

/// Canonical hardware-engineering AI design phase sent in `X-Sparksmith-Phase`
/// and shared across Desktop, Hub usage attribution, and the AI relay.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DesignPhase {
    Qa,
    PartDesign,
    Schematic,
    Floorplan,
    Placement,
    Routing,
    Repair,
    Fabrication,
    VisualCritique,
    GeneralEdit,
}

impl DesignPhase {
    /// All 10 canonical hardware-engineering phases.
    pub const ALL: [Self; 10] = [
        Self::Qa,
        Self::PartDesign,
        Self::Schematic,
        Self::Floorplan,
        Self::Placement,
        Self::Routing,
        Self::Repair,
        Self::Fabrication,
        Self::VisualCritique,
        Self::GeneralEdit,
    ];

    /// Exhaustive list of all 38 canonical and relay-accepted `X-Sparksmith-Phase`
    /// header spellings and the canonical [`DesignPhase`] each maps to.
    pub const ACCEPTED_HEADER_SPELLING_TABLE: &'static [(&'static str, Self)] = &[
        // Qa (2)
        ("qa", Self::Qa),
        ("read_only", Self::Qa),
        // PartDesign (7)
        ("part_design", Self::PartDesign),
        ("part-design", Self::PartDesign),
        ("datasheet", Self::PartDesign),
        ("requirements_and_parts", Self::PartDesign),
        ("requirements-and-parts", Self::PartDesign),
        ("requirements", Self::PartDesign),
        ("architecture", Self::PartDesign),
        // Schematic (2)
        ("schematic", Self::Schematic),
        ("schematic_and_erc", Self::Schematic),
        // Floorplan (7)
        ("floorplan", Self::Floorplan),
        ("floorplan_review", Self::Floorplan),
        ("floorplan-review", Self::Floorplan),
        ("floorplan_anchor_lock", Self::Floorplan),
        ("plan", Self::Floorplan),
        ("characterize", Self::Floorplan),
        ("revise", Self::Floorplan),
        // Placement (3)
        ("placement", Self::Placement),
        ("place", Self::Placement),
        ("placement_picker", Self::Placement),
        // Routing (3)
        ("routing", Self::Routing),
        ("route", Self::Routing),
        ("autoroute_repair", Self::Routing),
        // Repair (4)
        ("repair", Self::Repair),
        ("debug", Self::Repair),
        ("drc", Self::Repair),
        ("erc", Self::Repair),
        // Fabrication (4)
        ("fabrication", Self::Fabrication),
        ("fab", Self::Fabrication),
        ("dfm", Self::Fabrication),
        ("export", Self::Fabrication),
        // VisualCritique (4)
        ("visual_critique", Self::VisualCritique),
        ("visual-critique", Self::VisualCritique),
        ("visual_critique_fab", Self::VisualCritique),
        ("visual", Self::VisualCritique),
        // GeneralEdit (2)
        ("general_edit", Self::GeneralEdit),
        ("edit", Self::GeneralEdit),
    ];

    /// Canonical snake_case `X-Sparksmith-Phase` wire string.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Qa => "qa",
            Self::PartDesign => "part_design",
            Self::Schematic => "schematic",
            Self::Floorplan => "floorplan",
            Self::Placement => "placement",
            Self::Routing => "routing",
            Self::Repair => "repair",
            Self::Fabrication => "fabrication",
            Self::VisualCritique => "visual_critique",
            Self::GeneralEdit => "general_edit",
        }
    }

    /// Alias of [`Self::as_str`] for header-oriented call sites.
    pub const fn as_header(self) -> &'static str {
        self.as_str()
    }

    /// Parse any canonical `X-Sparksmith-Phase` value or relay-accepted alias
    /// (case-insensitive, surrounding ASCII whitespace trimmed).
    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "qa" | "read_only" => Some(Self::Qa),
            "part_design"
            | "part-design"
            | "datasheet"
            | "requirements_and_parts"
            | "requirements-and-parts"
            | "requirements"
            | "architecture" => Some(Self::PartDesign),
            "schematic" | "schematic_and_erc" => Some(Self::Schematic),
            "floorplan"
            | "floorplan_review"
            | "floorplan-review"
            | "floorplan_anchor_lock"
            | "plan"
            | "characterize"
            | "revise" => Some(Self::Floorplan),
            "placement" | "place" | "placement_picker" => Some(Self::Placement),
            "routing" | "route" | "autoroute_repair" => Some(Self::Routing),
            "repair" | "debug" | "drc" | "erc" => Some(Self::Repair),
            "fabrication" | "fab" | "dfm" | "export" => Some(Self::Fabrication),
            "visual_critique" | "visual-critique" | "visual_critique_fab" | "visual" => {
                Some(Self::VisualCritique)
            }
            "general_edit" | "edit" => Some(Self::GeneralEdit),
            _ => None,
        }
    }
}

/// `GET /v1/account/ai`: the account's AI credit.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AccountAi {
    /// What the account has: every credit less every charge.
    pub balance_neur: i64,
    /// What a new request may use: the balance less what running requests
    /// hold.
    pub available_neur: i64,
    /// Charged since `month_start`.
    #[serde(default)]
    pub month_neur: i64,
    /// The start of this calendar month (UTC), in seconds since 1970.
    #[serde(default)]
    pub month_start: u64,
    /// Whether the account may use AI at all (its plan, its standing); with
    /// no credit it may still be `true`.
    pub allowed: bool,
    /// The latest requests, newest first: what was charged, never what was
    /// asked or answered.
    #[serde(default)]
    pub recent: Vec<AiRequest>,
    /// The latest credits added or taken away, newest first.
    #[serde(default)]
    pub credits: Vec<AiCredit>,
    /// The list prices of the models the server offers, to show.
    #[serde(default)]
    pub prices: Vec<AiPrice>,
    /// Search with AI, when the server has it switched on.
    #[serde(default)]
    pub search: Option<AiSearchInfo>,
    /// Month-to-date AI spend grouped by category/phase (1.9).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub by_category: Vec<AiCategorySpend>,
}

/// Month-to-date AI spend for one category/phase in [`AccountAi::by_category`] (1.9).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AiCategorySpend {
    pub category: String,
    /// Charged in nano-euros since `AccountAi::month_start`.
    pub month_neur: i64,
    #[serde(default)]
    pub requests: u32,
}

/// One settled request.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AiRequest {
    /// When, in seconds since 1970.
    pub at: u64,
    #[serde(default)]
    pub model: Option<String>,
    #[serde(default)]
    pub input_tokens: Option<u64>,
    /// Of `input_tokens`, those the provider had cached.
    #[serde(default)]
    pub cached_input_tokens: Option<u64>,
    #[serde(default)]
    pub output_tokens: Option<u64>,
    pub cost_neur: i64,
    /// What it was for: `assistant`, `search` or a word this version does
    /// not know, which a client shows as it is.
    #[serde(default)]
    pub purpose: Option<String>,
    /// Optional design phase tag (e.g. `floorplan`, `schematic`, `placement`,
    /// `routing`, `part_design`, `visual_critique`, 1.9).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub phase: Option<String>,
}

/// Credit added or taken away.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AiCredit {
    pub at: u64,
    /// `grant`, `refund`, `correction` or a word this version does not
    /// know, which a client shows as it is.
    pub kind: String,
    /// Negative when taken away.
    pub amount_neur: i64,
}

/// What one model costs, in euros per million tokens as decimal text
/// (`"0.14"`), excluding VAT. For showing only.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AiPrice {
    pub model: String,
    pub input: String,
    pub cached_input: String,
    pub output: String,
}

/// How search with AI is offered.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AiSearchInfo {
    /// Offer it when a plain search finds fewer than this many parts.
    pub few_results: u32,
    /// Whether connected hybrid natural-language search (`POST /v1/search/nl`)
    /// is available on this server (1.7).
    #[serde(default)]
    pub semantic: bool,
    /// Natural-language searches included in the account's plan per month (1.7).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub included_per_month: Option<u32>,
    /// Remaining included natural-language searches this calendar month (1.7).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub included_remaining: Option<u32>,
}

/// `POST /v1/search/ai`: a part described in plain words, in one line.
/// How long a line the server reads is its own setting; a longer one is
/// refused with 400 [`crate::status::codes::REQUEST_INVALID`].
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SearchAiRequest {
    pub text: String,
}

/// The query a sentence became. The client runs it as an ordinary search
/// (`GET /v1/search`) and shows it, so the person sees and can change what
/// was searched.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SearchAiReply {
    /// `false` when the text is a query already, or a plain search finds
    /// enough: then `query` is the text, and nothing was charged.
    pub needed: bool,
    /// What to search for.
    pub query: String,
    /// How the server reads `query`, one chip per term, for showing.
    #[serde(default)]
    pub chips: Vec<String>,
    /// No query the model gave was usable, so `query` is the text as typed.
    #[serde(default)]
    pub fell_back: bool,
    /// The same text was asked before: answered from the cache, for free.
    #[serde(default)]
    pub cached: bool,
    /// What this answer cost.
    #[serde(default)]
    pub cost_neur: i64,
    /// The balance after it; `null` when nothing was charged or read.
    #[serde(default)]
    pub balance_neur: Option<i64>,
}

/// `POST /v1/search/nl`: connected hybrid natural-language part search (1.7).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SearchNlRequest {
    pub text: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub category: Option<String>,
    #[serde(default)]
    pub include_snippets: bool,
}

/// `POST /v1/search/nl` reply: ranked hits returned directly alongside the
/// structured query, intent summary and billing details (1.7).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SearchNlReply<H> {
    /// [`FORMAT`].
    pub format: u32,
    #[serde(default)]
    pub snapshot: String,
    /// Structured query produced or executed for this search.
    pub query: String,
    /// Parsed terms for display as chips.
    #[serde(default)]
    pub chips: Vec<String>,
    /// Short summary of what the search understood.
    #[serde(default)]
    pub intent: String,
    /// Matching entries before the limit.
    pub total: usize,
    pub results: Vec<SearchNlRow<H>>,
    /// True when semantic or model parsing fell back to plain lexical search.
    #[serde(default)]
    pub fell_back: bool,
    /// True when answered from cache without charging credit.
    #[serde(default)]
    pub cached: bool,
    /// What this search cost in nano-euros.
    #[serde(default)]
    pub cost_neur: i64,
    /// The balance after it; `null` when nothing was charged or read.
    #[serde(default)]
    pub balance_neur: Option<i64>,
    /// Server-side search duration in microseconds.
    #[serde(default)]
    pub took_us: u64,
}

/// One row of a [`SearchNlReply`] (1.7).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SearchNlRow<H> {
    pub hit: H,
    #[serde(default)]
    pub id: String,
    /// A review word ([`crate::documents::Review`]).
    #[serde(default)]
    pub review: String,
    /// Short human-readable match reasons.
    #[serde(default)]
    pub reasons: Vec<String>,
    /// Optional matched datasheet/description snippet when requested.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub snippet: Option<String>,
}

/// Decode a connected natural-language search reply, refusing another format.
pub fn decode_search_nl<H: DeserializeOwned>(bytes: &[u8]) -> Result<SearchNlReply<H>> {
    let reply: SearchNlReply<H> =
        decode(bytes, MAX_SEARCH_BYTES, "a natural-language search reply")?;
    if reply.format != FORMAT {
        return Err(Error::Invalid(format!(
            "registry search reply format {} is not supported ({FORMAT} is)",
            reply.format
        )));
    }
    Ok(reply)
}

/// Per-account and per-project AI routing & data-residency privacy mode (1.8).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum AiPrivacyMode {
    /// Strict EU Sovereign routing only; enforced unconditionally when locked
    /// on a Hub-linked project.
    #[serde(rename = "eu-sovereign")]
    EuSovereign,
    /// EU-first hybrid routing with frontier escalation when permitted.
    #[default]
    #[serde(rename = "eu-hybrid")]
    EuHybrid,
    /// Maximum frontier model routing.
    #[serde(rename = "frontier")]
    Frontier,
}

impl AiPrivacyMode {
    pub const ALL: [Self; 3] = [Self::EuSovereign, Self::EuHybrid, Self::Frontier];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::EuSovereign => "eu-sovereign",
            Self::EuHybrid => "eu-hybrid",
            Self::Frontier => "frontier",
        }
    }

    pub fn parse(word: &str) -> Option<Self> {
        match word {
            "eu-sovereign" => Some(Self::EuSovereign),
            "eu-hybrid" => Some(Self::EuHybrid),
            "frontier" => Some(Self::Frontier),
            _ => None,
        }
    }

    pub fn display_label(self) -> &'static str {
        match self {
            Self::EuSovereign => "EU Sovereign",
            Self::EuHybrid => "EU Hybrid",
            Self::Frontier => "Frontier",
        }
    }
}

/// `GET` / `PUT /v1/account/ai/preferences` document (1.8; plan lock fields 1.10;
/// explicit required `allowed_modes` policy 1.15).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AccountAiPreferences {
    pub ai_mode: AiPrivacyMode,
    /// True when the account's plan restricts AI routing to EU Sovereign only (1.10).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub plan_locked_sovereign: bool,
    /// Required explicit allow-list of mode identifiers (`"eu-sovereign"`,
    /// `"eu-hybrid"`, `"frontier"`) permitted by the account's plan.
    /// An empty list permits NO modes (fail-closed; never treated as unrestricted).
    pub allowed_modes: Vec<String>,
}

impl Default for AccountAiPreferences {
    fn default() -> Self {
        Self {
            ai_mode: AiPrivacyMode::EuHybrid,
            plan_locked_sovereign: false,
            allowed_modes: Self::all_modes(),
        }
    }
}

impl AccountAiPreferences {
    /// Explicit list of all supported privacy mode wire identifiers.
    pub fn all_modes() -> Vec<String> {
        AiPrivacyMode::ALL
            .iter()
            .map(|mode| mode.as_str().to_owned())
            .collect()
    }

    /// Whether `mode` is explicitly permitted under this account's plan lock and allow-list.
    /// Fails closed when `allowed_modes` is empty.
    pub fn is_mode_allowed(&self, mode: AiPrivacyMode) -> bool {
        if self.plan_locked_sovereign && mode != AiPrivacyMode::EuSovereign {
            return false;
        }
        self.allowed_modes.iter().any(|m| m == mode.as_str())
    }

    /// Validate explicit policy semantics: `allowed_modes` must be non-empty,
    /// contain only known mode identifiers, respect `plan_locked_sovereign`,
    /// and include `ai_mode`.
    pub fn check(&self) -> Result<()> {
        if self.allowed_modes.is_empty() {
            return Err(Error::Invalid(
                "allowed_modes must explicitly list at least one AI privacy mode".into(),
            ));
        }
        for mode_str in &self.allowed_modes {
            let Some(mode) = AiPrivacyMode::parse(mode_str) else {
                return Err(Error::Invalid(format!(
                    "unknown AI privacy mode '{mode_str}' in allowed_modes"
                )));
            };
            if self.plan_locked_sovereign && mode != AiPrivacyMode::EuSovereign {
                return Err(Error::Invalid(format!(
                    "plan_locked_sovereign forbids '{mode_str}' in allowed_modes"
                )));
            }
        }
        if !self.is_mode_allowed(self.ai_mode) {
            return Err(Error::Invalid(format!(
                "ai_mode '{}' is not permitted by allowed_modes",
                self.ai_mode.as_str()
            )));
        }
        Ok(())
    }
}

/// `GET` / `PUT /v1/projects/{publisher}/{project}/ai/preferences` reply (1.8).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProjectAiPreferences {
    /// Explicit per-project override, or `None` when inheriting the account's mode.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project_ai_mode: Option<AiPrivacyMode>,
    /// Effective privacy mode enforced for this project.
    pub effective_ai_mode: AiPrivacyMode,
    /// True when the project is hard-locked to `eu-sovereign` on Hub.
    #[serde(default)]
    pub locked_sovereign: bool,
    /// True when the signed-in caller (`Admin+`) may update the project override.
    #[serde(default)]
    pub can_edit: bool,
}

/// `PUT /v1/account/ai/preferences` request.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct UpdateAccountAiPreferences {
    pub ai_mode: AiPrivacyMode,
}

/// `PUT /v1/projects/{publisher}/{project}/ai/preferences` request (1.8).
///
/// Serializes `None` as `"ai_mode": null` (inherit account preference), and
/// accepts `"eu-sovereign"`, `"eu-hybrid"`, `"frontier"`, `"inherit"`, or
/// `null` when deserializing.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct UpdateProjectAiPreferences {
    #[serde(default, deserialize_with = "deserialize_project_ai_mode")]
    pub ai_mode: Option<AiPrivacyMode>,
}

fn deserialize_project_ai_mode<'de, D>(
    deserializer: D,
) -> std::result::Result<Option<AiPrivacyMode>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let raw: Option<String> = Option::deserialize(deserializer)?;
    match raw.as_deref() {
        None | Some("inherit") => Ok(None),
        Some(word) => AiPrivacyMode::parse(word).map(Some).ok_or_else(|| {
            serde::de::Error::custom(format!(
                "invalid ai_mode '{word}' (expected eu-sovereign, eu-hybrid, frontier, inherit, or null)"
            ))
        }),
    }
}

#[cfg(test)]
mod privacy_label_tests {
    use super::{
        AiPrivacyMode, CREDIT_FORMAT_VECTORS, DesignPhase, UpdateAccountAiPreferences, format_eur,
    };

    #[test]
    fn format_eur_matches_all_golden_boundary_vectors() {
        assert_eq!(CREDIT_FORMAT_VECTORS.len(), 21);
        for &(neur, expected) in CREDIT_FORMAT_VECTORS {
            assert_eq!(format_eur(neur), expected, "format_eur({neur}) mismatch");
        }
        // Negative sub-€0.0001 and sub-cent boundaries use ASCII hyphen '-'.
        assert_eq!(format_eur(-1), "-< €0.0001");
        assert_eq!(format_eur(-50_000), "-< €0.0001");
        assert_eq!(format_eur(-99_999), "-< €0.0001");
        assert_eq!(format_eur(-100_000), "-€0.0001");
        assert_eq!(format_eur(-3_000_000), "-€0.003");
        assert_eq!(format_eur(-9_949_999), "-€0.0099");
        assert_eq!(format_eur(-9_950_000), "-€0.01");
        // Extreme negative integer must never panic.
        assert!(format_eur(i64::MIN).starts_with("-€"));
    }

    #[test]
    fn design_phase_canonical_and_all_38_relay_spellings_match() {
        assert_eq!(DesignPhase::ALL.len(), 10);
        assert_eq!(DesignPhase::ACCEPTED_HEADER_SPELLING_TABLE.len(), 38);
        for phase in DesignPhase::ALL {
            assert_eq!(DesignPhase::parse(phase.as_str()), Some(phase));
            assert!(
                DesignPhase::ACCEPTED_HEADER_SPELLING_TABLE
                    .iter()
                    .any(|&(spelling, mapped)| spelling == phase.as_str() && mapped == phase),
                "canonical spelling {} missing from table",
                phase.as_str()
            );
        }
        for &(spelling, expected) in DesignPhase::ACCEPTED_HEADER_SPELLING_TABLE {
            assert_eq!(
                DesignPhase::parse(spelling),
                Some(expected),
                "spelling {spelling:?}"
            );
            assert_eq!(
                DesignPhase::parse(&format!("  {}  ", spelling.to_ascii_uppercase())),
                Some(expected),
                "trimmed/uppercased {spelling:?}"
            );
        }
        assert_eq!(DesignPhase::parse("unknown_phase"), None);
        assert_eq!(DesignPhase::parse(""), None);
    }

    #[test]
    fn privacy_mode_display_labels_are_canonical_and_wire_strings_unchanged()
    -> std::result::Result<(), Box<dyn std::error::Error>> {
        let cases = [
            (
                AiPrivacyMode::EuSovereign,
                "EU Sovereign",
                "\"eu-sovereign\"",
            ),
            (AiPrivacyMode::EuHybrid, "EU Hybrid", "\"eu-hybrid\""),
            (AiPrivacyMode::Frontier, "Frontier", "\"frontier\""),
        ];
        for (mode, expected_label, expected_json) in cases {
            assert_eq!(mode.display_label(), expected_label);
            let encoded = serde_json::to_string(&mode)?;
            assert_eq!(encoded, expected_json);
            let decoded: AiPrivacyMode = serde_json::from_str(&encoded)?;
            assert_eq!(decoded, mode);
        }
        Ok(())
    }

    #[test]
    fn update_account_ai_preferences_serializes_only_ai_mode_and_ignores_unknown_fields()
    -> std::result::Result<(), Box<dyn std::error::Error>> {
        for (mode, expected_json) in [
            (AiPrivacyMode::EuSovereign, r#"{"ai_mode":"eu-sovereign"}"#),
            (AiPrivacyMode::EuHybrid, r#"{"ai_mode":"eu-hybrid"}"#),
            (AiPrivacyMode::Frontier, r#"{"ai_mode":"frontier"}"#),
        ] {
            let body = UpdateAccountAiPreferences { ai_mode: mode };
            let encoded = serde_json::to_string(&body)?;
            assert_eq!(encoded, expected_json);
            let decoded: UpdateAccountAiPreferences = serde_json::from_str(&encoded)?;
            assert_eq!(decoded, body);
        }
        // Shipped v0.3.4 desktops may include extra fields like `allowed_modes` or
        // `plan_locked_sovereign`; Hub ignores unknown fields and saves `ai_mode`.
        let with_allowed = r#"{"ai_mode":"eu-sovereign","allowed_modes":["eu-sovereign"]}"#;
        assert_eq!(
            serde_json::from_str::<UpdateAccountAiPreferences>(with_allowed)?,
            UpdateAccountAiPreferences {
                ai_mode: AiPrivacyMode::EuSovereign
            }
        );
        let with_lock = r#"{"ai_mode":"eu-hybrid","plan_locked_sovereign":false}"#;
        assert_eq!(
            serde_json::from_str::<UpdateAccountAiPreferences>(with_lock)?,
            UpdateAccountAiPreferences {
                ai_mode: AiPrivacyMode::EuHybrid
            }
        );
        Ok(())
    }
}
