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
