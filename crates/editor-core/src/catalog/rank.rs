//! Field-weighted BM25F scoring, parametric tightness/headroom ranking,
//! trigram + bounded Damerau-Levenshtein fuzzy MPN/typo fallback, and
//! explainable [`MatchChip`] generation.
//!
//! Built once inside [`super::Index::new`] and reused across keystrokes via
//! the engine's cached `Arc<Index>`. Completely deterministic: equal entry
//! sets in any order produce identical scores and ranks.
use super::package_norm;
use super::query::{FieldTest, Op, Term, Test, approx_equal, fold};
use super::words::{self, Meaning};
use super::{CatalogEntry, EntryField, MatchTier};
use crate::fields::{FieldValue, SpecMeaning};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap};

/// BM25F field count (`mpn`, `name`, `packages`, `mfr/category`, `fields`, `description`).
const NUM_FIELDS: usize = 6;

/// BM25F field weights: `mpn` 6.0, `name`/`aliases` 4.0, `packages` 3.0,
/// `mfr`/`category` 2.5, `fields` 2.0, `description`/`skus` 1.2.
const FIELD_WEIGHTS: [f64; NUM_FIELDS] = [6.0, 4.0, 3.0, 2.5, 2.0, 1.2];
/// Per-field length normalization parameter `b`.
const FIELD_B: [f64; NUM_FIELDS] = [0.3, 0.4, 0.3, 0.4, 0.5, 0.6];
/// BM25F saturation parameter `k1`.
const K1: f64 = 1.2;
/// Multiplier for ontology synonym matches vs direct matches.
const SYNONYM_DISCOUNT: f64 = 0.85;
/// Weight of each completeness badge (symbol, footprint, model, mpn).
const BADGE_BOOST: f64 = 0.15;
/// Multiplier on parametric tightness / headroom bonus.
const PARAMETRIC_WEIGHT: f64 = 3.0;
/// Bonus when a soft pin-count hint (`16-pin`) matches an entry's package shape or text.
const PIN_HINT_BONUS: f64 = 2.5;
/// Maximum vocabulary tokens indexed into the trigram map to bound memory.
const MAX_TRIGRAM_VOCAB: usize = 65_536;

/// Why a result matched one query term, shown as a compact pill in the UI.
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct MatchChip {
    /// Compact explanation, e.g. `"3.3 V ✓"`, `"600 mA ≥ 500 mA ✓"`, `"SOT-23-5 ✓"`.
    pub label: String,
    /// Kind of match that produced this chip.
    pub kind: MatchChipKind,
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, JsonSchema, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum MatchChipKind {
    Parametric,
    Package,
    Pins,
    Mpn,
    Synonym,
    Fuzzy,
    Text,
}

/// Pre-tokenized BM25F document for one catalog entry.
pub(super) struct DocStats {
    /// Per-field `(token, count)` pairs, sorted by token for deterministic lookup.
    pub(super) fields: [Vec<(String, u16)>; NUM_FIELDS],
    pub(super) lengths: [u32; NUM_FIELDS],
    /// Alphanumeric-only lowercased MPN (`"AP2112K-3.3TRG1"` -> `"ap2112k33trg1"`).
    pub(super) compact_mpn: Option<String>,
    /// Alphanumeric-only lowercased name.
    pub(super) compact_name: String,
}

/// Corpus-wide BM25F statistics and trigram index built once per [`super::Index`].
pub(super) struct RankIndex {
    pub(super) docs: Vec<DocStats>,
    pub(super) avg_len: [f64; NUM_FIELDS],
    /// Document frequency of each normalized token across the corpus.
    pub(super) df: HashMap<String, u32>,
    /// Distinct searchable words (sorted for deterministic tie-breaking).
    pub(super) vocab: Vec<String>,
    /// 3-byte ASCII/UTF-8 trigram -> indices into `vocab`.
    pub(super) trigrams: HashMap<[u8; 3], Vec<u32>>,
    /// Distinct compact MPNs (sorted) for fuzzy MPN lookup.
    pub(super) mpn_vocab: Vec<String>,
    /// 3-byte trigram -> indices into `mpn_vocab`.
    pub(super) mpn_trigrams: HashMap<[u8; 3], Vec<u32>>,
}

/// Tokenize text into folded words (also emitting singularized stems for
/// plural folding, and boundary-split alphanumeric sub-tokens).
pub(super) fn tokenize(text: &str) -> Vec<String> {
    let folded = fold(text);
    let mut out = Vec::new();
    for raw in folded.split(|c: char| !c.is_alphanumeric() && c != '-' && c != '.') {
        let trimmed = raw.trim_matches(['-', '.']);
        if trimmed.is_empty() {
            continue;
        }
        out.push(trimmed.to_owned());
        if let Some(stem) = words::singularize(trimmed) {
            out.push(stem);
        }
        // Also emit sub-parts of hyphenated tokens (`sot-23-5` -> `sot`, `23`, `5`; `n-mosfet` -> `n`, `mosfet`).
        if trimmed.contains('-') {
            for part in trimmed.split('-').filter(|p| !p.is_empty()) {
                out.push(part.to_owned());
                if let Some(stem) = words::singularize(part) {
                    out.push(stem);
                }
            }
        }
    }
    out
}

fn tally(tokens: Vec<String>) -> (Vec<(String, u16)>, u32) {
    let len = u32::try_from(tokens.len()).unwrap_or(u32::MAX);
    let mut counts: BTreeMap<String, u16> = BTreeMap::new();
    for tok in tokens {
        let slot = counts.entry(tok).or_insert(0);
        *slot = slot.saturating_add(1);
    }
    (counts.into_iter().collect(), len)
}

fn doc_of(entry: &CatalogEntry) -> DocStats {
    let mpn_tokens = entry.mpn.as_deref().map(tokenize).unwrap_or_default();
    let name_tokens = tokenize(&entry.name);
    let mut pkg_tokens = Vec::new();
    for pkg in &entry.packages {
        pkg_tokens.extend(tokenize(pkg));
        // Include normalized package aliases so BM25F scores package equivalents directly.
        for alias in package_norm::aliases_of(pkg).into_iter().skip(1) {
            pkg_tokens.extend(tokenize(&alias));
        }
    }
    let mut mfr_cat_tokens = Vec::new();
    if let Some(mfr) = &entry.manufacturer {
        mfr_cat_tokens.extend(tokenize(mfr));
    }
    if let Some(generated) = &entry.generated {
        mfr_cat_tokens.extend(tokenize(&generated.generator));
        if let Some(fam) = &generated.family {
            mfr_cat_tokens.extend(tokenize(fam));
        }
        if let Some(preset) = &generated.preset {
            mfr_cat_tokens.extend(tokenize(preset));
        }
    }
    let mut field_tokens = Vec::new();
    for f in &entry.fields {
        field_tokens.extend(tokenize(&f.label));
        field_tokens.extend(tokenize(&f.text));
    }
    let desc_tokens = tokenize(&entry.description);

    let (f0, l0) = tally(mpn_tokens);
    let (f1, l1) = tally(name_tokens);
    let (f2, l2) = tally(pkg_tokens);
    let (f3, l3) = tally(mfr_cat_tokens);
    let (f4, l4) = tally(field_tokens);
    let (f5, l5) = tally(desc_tokens);

    DocStats {
        fields: [f0, f1, f2, f3, f4, f5],
        lengths: [l0, l1, l2, l3, l4, l5],
        compact_mpn: entry.mpn.as_deref().map(package_norm::compact),
        compact_name: package_norm::compact(&entry.name),
    }
}

fn add_trigrams(text: &str, id: u32, map: &mut HashMap<[u8; 3], Vec<u32>>) {
    let bytes = text.as_bytes();
    if bytes.len() < 3 {
        return;
    }
    let mut seen: Vec<[u8; 3]> = Vec::with_capacity(bytes.len() - 2);
    for window in bytes.windows(3) {
        let tri = [window[0], window[1], window[2]];
        if !seen.contains(&tri) {
            seen.push(tri);
            map.entry(tri).or_default().push(id);
        }
    }
}

impl RankIndex {
    pub(super) fn build(entries: &[CatalogEntry]) -> Self {
        let docs: Vec<DocStats> = entries.iter().map(doc_of).collect();
        let n = docs.len().max(1) as f64;
        let mut sum_len = [0u64; NUM_FIELDS];
        let mut df: HashMap<String, u32> = HashMap::new();
        let mut mpn_set: std::collections::BTreeSet<String> = std::collections::BTreeSet::new();

        for doc in &docs {
            let mut seen_in_doc: Vec<&str> = Vec::new();
            for ((sum, len), field_tokens) in sum_len.iter_mut().zip(&doc.lengths).zip(&doc.fields)
            {
                *sum += u64::from(*len);
                for (tok, _) in field_tokens {
                    seen_in_doc.push(tok.as_str());
                }
            }
            seen_in_doc.sort_unstable();
            seen_in_doc.dedup();
            for tok in seen_in_doc {
                *df.entry(tok.to_owned()).or_insert(0) += 1;
            }
            if let Some(cmpn) = &doc.compact_mpn
                && cmpn.len() >= 4
            {
                mpn_set.insert(cmpn.clone());
            }
            if doc.compact_name.len() >= 4
                && doc.compact_name.bytes().any(|b| b.is_ascii_digit())
                && doc.compact_name.bytes().any(|b| b.is_ascii_alphabetic())
            {
                mpn_set.insert(doc.compact_name.clone());
            }
        }

        let mut avg_len = [1.0; NUM_FIELDS];
        for (avg, sum) in avg_len.iter_mut().zip(&sum_len) {
            *avg = (*sum as f64 / n).max(1.0);
        }

        // Build deterministic sorted vocabulary & trigram index for typo recovery.
        let mut vocab: Vec<String> = df
            .keys()
            .filter(|w| w.len() >= 3 && w.is_ascii())
            .cloned()
            .collect();
        vocab.sort_unstable();
        if vocab.len() > MAX_TRIGRAM_VOCAB {
            // Keep highest-DF tokens deterministically if corpus is huge.
            vocab.sort_by(|a, b| {
                let da = df.get(a).copied().unwrap_or(0);
                let db = df.get(b).copied().unwrap_or(0);
                db.cmp(&da).then_with(|| a.cmp(b))
            });
            vocab.truncate(MAX_TRIGRAM_VOCAB);
            vocab.sort_unstable();
        }
        let mut trigrams: HashMap<[u8; 3], Vec<u32>> = HashMap::new();
        for (idx, word) in vocab.iter().enumerate() {
            if let Ok(id) = u32::try_from(idx) {
                add_trigrams(word, id, &mut trigrams);
            }
        }

        let mpn_vocab: Vec<String> = mpn_set.into_iter().take(MAX_TRIGRAM_VOCAB).collect();
        let mut mpn_trigrams: HashMap<[u8; 3], Vec<u32>> = HashMap::new();
        for (idx, mpn) in mpn_vocab.iter().enumerate() {
            if let Ok(id) = u32::try_from(idx) {
                add_trigrams(mpn, id, &mut mpn_trigrams);
            }
        }

        Self {
            docs,
            avg_len,
            df,
            vocab,
            trigrams,
            mpn_vocab,
            mpn_trigrams,
        }
    }

    /// Standard non-negative BM25+ IDF for `term`.
    fn idf(&self, term: &str) -> f64 {
        let n = self.docs.len().max(1) as f64;
        let df = f64::from(self.df.get(term).copied().unwrap_or(0));
        (((n - df + 0.5) / (df + 0.5)).max(0.0) + 1.0).ln()
    }

    /// Field-weighted BM25F score of `doc_idx` for a single normalized token `term`.
    fn bm25f_token(&self, doc_idx: usize, term: &str) -> f64 {
        let Some(doc) = self.docs.get(doc_idx) else {
            return 0.0;
        };
        let mut weighted_tf = 0.0;
        for f in 0..NUM_FIELDS {
            let fields = &doc.fields[f];
            let count = if let Ok(pos) = fields.binary_search_by(|(t, _)| t.as_str().cmp(term)) {
                f64::from(fields[pos].1)
            } else {
                // Prefix match credit (0.85x) for partial typed words / prefixes.
                fields
                    .iter()
                    .find(|(t, _)| t.starts_with(term))
                    .map_or(0.0, |(_, c)| f64::from(*c) * 0.85)
            };
            if count > 0.0 {
                let norm =
                    1.0 - FIELD_B[f] + FIELD_B[f] * (f64::from(doc.lengths[f]) / self.avg_len[f]);
                weighted_tf += FIELD_WEIGHTS[f] * (count / norm.max(0.25));
            }
        }
        if weighted_tf <= 0.0 {
            return 0.0;
        }
        self.idf(term) * ((weighted_tf * (K1 + 1.0)) / (K1 + weighted_tf))
    }

    /// BM25F score for a query word and its expanded meanings, applying the
    /// `0.85x` synonym discount when matched via an ontology synonym.
    pub(super) fn bm25f_meanings(&self, doc_idx: usize, meanings: &[Meaning]) -> (f64, bool) {
        let mut best = 0.0f64;
        let mut via_synonym = false;
        for meaning in meanings {
            let discount = if meaning.is_synonym {
                SYNONYM_DISCOUNT
            } else {
                1.0
            };
            // Multi-word synonym (e.g. "operational amplifier"): average its token scores.
            let mut sum = 0.0;
            let mut parts = 0u32;
            for tok in meaning.text.split_whitespace() {
                sum += self.bm25f_token(doc_idx, tok);
                parts += 1;
            }
            let score = if parts > 0 {
                (sum / f64::from(parts)) * discount
            } else {
                0.0
            };
            if score > best {
                best = score;
                via_synonym = meaning.is_synonym;
            }
        }
        (best, via_synonym)
    }

    /// Compact MPN / alphanumeric code prefix match (`"AP2112K33"` -> `"AP2112K-3.3TRG1"`).
    /// Used for free-text queries where matching a component's alphanumeric name is helpful.
    pub(super) fn compact_mpn_matches(&self, doc_idx: usize, compact_query: &str) -> bool {
        if compact_query.len() < 4
            || !(compact_query.bytes().any(|b| b.is_ascii_digit())
                && compact_query.bytes().any(|b| b.is_ascii_alphabetic()))
        {
            return false;
        }
        let Some(doc) = self.docs.get(doc_idx) else {
            return false;
        };
        doc.compact_mpn
            .as_deref()
            .is_some_and(|m| m.starts_with(compact_query) || m.contains(compact_query))
            || doc.compact_name.starts_with(compact_query)
    }

    /// Strict compact MPN match for explicit `mpn:<value>` filters: checks ONLY
    /// `doc.compact_mpn` and never falls back to a generic component's `name`.
    pub(super) fn compact_mpn_only_matches(&self, doc_idx: usize, compact_query: &str) -> bool {
        if compact_query.len() < 4
            || !(compact_query.bytes().any(|b| b.is_ascii_digit())
                && compact_query.bytes().any(|b| b.is_ascii_alphabetic()))
        {
            return false;
        }
        let Some(doc) = self.docs.get(doc_idx) else {
            return false;
        };
        doc.compact_mpn
            .as_deref()
            .is_some_and(|m| m.starts_with(compact_query) || m.contains(compact_query))
    }

    /// Best typo correction for `word` from the corpus vocabulary using trigrams
    /// + bounded Damerau-Levenshtein distance (`<= 1` for len 4..=6, `<= 2` for len >= 7).
    pub(super) fn suggest_word(&self, word: &str) -> Option<(String, usize)> {
        let max_dist = match word.len() {
            0..=3 => return None,
            4..=6 => 1,
            _ => 2,
        };
        if !word.is_ascii() {
            return None;
        }
        let candidates = trigram_candidates(word, &self.trigrams, &self.vocab, 48);
        let mut best: Option<(usize, u32, &str)> = None;
        for cand in candidates {
            if let Some(dist) = damerau_levenshtein_bounded(word, cand, max_dist)
                && dist > 0
            {
                let freq = self.df.get(cand).copied().unwrap_or(0);
                let better = match best {
                    None => true,
                    Some((bd, bf, bw)) => {
                        dist < bd || (dist == bd && (freq > bf || (freq == bf && cand < bw)))
                    }
                };
                if better {
                    best = Some((dist, freq, cand));
                }
            }
        }
        best.map(|(d, _, w)| (w.to_owned(), d))
    }

    /// Fuzzy MPN match using compact alphanumeric trigrams + bounded
    /// Damerau-Levenshtein (`"AP2112K32"` -> `"ap2112k33trg1"`).
    pub(super) fn fuzzy_mpn_matches(&self, compact_query: &str) -> Vec<String> {
        let query_chars = compact_query.chars().count();
        if query_chars < 5
            || !(compact_query.bytes().any(|b| b.is_ascii_digit())
                && compact_query.bytes().any(|b| b.is_ascii_alphabetic()))
        {
            return Vec::new();
        }
        let max_dist = if query_chars >= 7 { 2 } else { 1 };
        let candidates = trigram_candidates(compact_query, &self.mpn_trigrams, &self.mpn_vocab, 48);
        let mut out = Vec::new();
        for cand in candidates {
            // Compare against the prefix of `cand` of length `query_chars` characters
            // as well as the full compact MPN, so `"AP2112K32"` matches `"ap2112k33trg1"`.
            let prefix_match = cand
                .char_indices()
                .nth(query_chars)
                .is_some_and(|(end, _)| {
                    damerau_levenshtein_bounded(compact_query, &cand[..end], max_dist).is_some()
                });
            let full_match = damerau_levenshtein_bounded(compact_query, cand, max_dist).is_some();
            if prefix_match || full_match {
                out.push(cand.to_owned());
            }
        }
        out
    }
}

/// Top candidate strings from a trigram inverted map, ordered deterministically
/// by trigram overlap count descending then index ascending.
fn trigram_candidates<'a>(
    query: &str,
    map: &HashMap<[u8; 3], Vec<u32>>,
    vocab: &'a [String],
    limit: usize,
) -> Vec<&'a str> {
    let bytes = query.as_bytes();
    if bytes.len() < 3 {
        return Vec::new();
    }
    let mut overlap: HashMap<u32, u16> = HashMap::new();
    let mut seen: Vec<[u8; 3]> = Vec::new();
    for window in bytes.windows(3) {
        let tri = [window[0], window[1], window[2]];
        if seen.contains(&tri) {
            continue;
        }
        seen.push(tri);
        if let Some(ids) = map.get(&tri) {
            for &id in ids {
                let slot = overlap.entry(id).or_insert(0);
                *slot = slot.saturating_add(1);
            }
        }
    }
    let mut ranked: Vec<(u16, u32)> = overlap.into_iter().map(|(id, c)| (c, id)).collect();
    ranked.sort_unstable_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
    ranked.truncate(limit);
    ranked
        .into_iter()
        .filter_map(|(_, id)| vocab.get(id as usize).map(String::as_str))
        .collect()
}

/// Optimal String Alignment (bounded Damerau-Levenshtein) distance between
/// ASCII/UTF-8 strings, returning `None` when distance exceeds `max_dist`.
pub fn damerau_levenshtein_bounded(a: &str, b: &str, max_dist: usize) -> Option<usize> {
    let a: Vec<char> = a.chars().collect();
    let b: Vec<char> = b.chars().collect();
    let (m, n) = (a.len(), b.len());
    if m.abs_diff(n) > max_dist {
        return None;
    }
    if m == 0 {
        return (n <= max_dist).then_some(n);
    }
    if n == 0 {
        return (m <= max_dist).then_some(m);
    }
    let inf = max_dist + 1;
    let mut prev2 = vec![inf; n + 1];
    let mut prev1: Vec<usize> = (0..=n).collect();
    let mut curr = vec![inf; n + 1];

    for i in 1..=m {
        curr.fill(inf);
        curr[0] = i;
        let lo = i.saturating_sub(max_dist).max(1);
        let hi = (i + max_dist).min(n);
        let mut row_min = curr[0];
        for j in lo..=hi {
            let cost = usize::from(a[i - 1] != b[j - 1]);
            let mut val = (prev1[j] + 1).min(curr[j - 1] + 1).min(prev1[j - 1] + cost);
            if i > 1 && j > 1 && a[i - 1] == b[j - 2] && a[i - 2] == b[j - 1] {
                val = val.min(prev2[j - 2] + 1);
            }
            curr[j] = val;
            if val < row_min {
                row_min = val;
            }
        }
        if row_min > max_dist {
            return None;
        }
        std::mem::swap(&mut prev2, &mut prev1);
        std::mem::swap(&mut prev1, &mut curr);
    }
    (prev1[n] <= max_dist).then_some(prev1[n])
}

/// Extract the display bound text from a [`FieldTest::display`] string
/// (e.g. `"Rated current = 500 mA"` -> `"500 mA"`).
fn target_display(display: &str) -> &str {
    for sep in [" = ", " ≥ ", " ≤ ", " > ", " < "] {
        if let Some((_, rhs)) = display.split_once(sep) {
            return rhs.trim();
        }
    }
    display.trim()
}

/// Parametric tightness / headroom bonus and explainable [`MatchChip`] for one
/// satisfied `(field, test)` pair.
///
/// - For minimum-rated specs (`600mA` meeting `"500mA"`, `25V` meeting `"16V"`)
///   or explicit `>=` / `>` floors: tighter headroom closer to target ranks higher.
/// - For explicit upper bounds (`< 20mOhm`, `<= 1%`): MORE headroom below the
///   ceiling (`8 mΩ` beats `19 mΩ`) ranks higher.
/// - For exact nominals (`3.3 V`): full bonus.
pub(super) fn parametric_score_and_chip(field: &EntryField, test: &FieldTest) -> (f64, MatchChip) {
    let target_str = target_display(&test.display);
    match (&test.test, &field.value) {
        (
            Test::Compare {
                op: Op::Eq,
                value: target,
            },
            FieldValue::Quantity { si, .. },
        ) => {
            let v = si.to_f64();
            if field.meaning == Some(SpecMeaning::MinimumRating) && *target > 0.0 && v >= *target {
                let ratio = (v / *target).max(1.0);
                let tightness = 1.0 / (1.0 + ratio.ln().abs());
                let label = if approx_equal(v, *target) {
                    format!("{} ✓", field.text)
                } else {
                    format!("{} ≥ {target_str} ✓", field.text)
                };
                (
                    tightness * PARAMETRIC_WEIGHT,
                    MatchChip {
                        label,
                        kind: MatchChipKind::Parametric,
                    },
                )
            } else {
                (
                    PARAMETRIC_WEIGHT,
                    MatchChip {
                        label: format!("{} ✓", field.text),
                        kind: MatchChipKind::Parametric,
                    },
                )
            }
        }
        (
            Test::Compare {
                op: op @ (Op::Lt | Op::Le),
                value: bound,
            },
            FieldValue::Quantity { si, .. },
        ) => {
            let v = si.to_f64();
            // Lower value below upper ceiling = more headroom = better (8 mΩ beats 19 mΩ for < 20 mΩ).
            let headroom = if *bound > 0.0 && v >= 0.0 {
                1.0 - (v / *bound).clamp(0.0, 1.0)
            } else {
                0.5
            };
            let op_sym = if *op == Op::Lt { "<" } else { "≤" };
            (
                (0.5 + headroom) * PARAMETRIC_WEIGHT,
                MatchChip {
                    label: format!("{} {op_sym} {target_str} ✓", field.text),
                    kind: MatchChipKind::Parametric,
                },
            )
        }
        (
            Test::Compare {
                op: op @ (Op::Gt | Op::Ge),
                value: bound,
            },
            FieldValue::Quantity { si, .. },
        ) => {
            let v = si.to_f64();
            let bonus =
                if field.meaning == Some(SpecMeaning::MinimumRating) && *bound > 0.0 && v >= *bound
                {
                    let ratio = (v / *bound).max(1.0);
                    0.5 + 1.0 / (1.0 + ratio.ln().abs())
                } else {
                    0.9
                };
            let op_sym = if *op == Op::Gt { ">" } else { "≥" };
            (
                bonus * PARAMETRIC_WEIGHT,
                MatchChip {
                    label: format!("{} {op_sym} {target_str} ✓", field.text),
                    kind: MatchChipKind::Parametric,
                },
            )
        }
        (Test::Between { .. }, _) => (
            0.9 * PARAMETRIC_WEIGHT,
            MatchChip {
                label: format!("{} ✓", field.text),
                kind: MatchChipKind::Parametric,
            },
        ),
        (Test::Tolerance { op, minus, plus }, FieldValue::Tolerance { minus: m, plus: p }) => {
            let bound = minus.max(*plus);
            let actual = m.to_f64().max(p.to_f64());
            let bonus = if matches!(op, Op::Lt | Op::Le) && bound > 0.0 {
                0.5 + (1.0 - (actual / bound).clamp(0.0, 1.0))
            } else {
                0.9
            };
            (
                bonus * PARAMETRIC_WEIGHT,
                MatchChip {
                    label: format!("{} ✓", field.text),
                    kind: MatchChipKind::Parametric,
                },
            )
        }
        _ => (
            0.9 * PARAMETRIC_WEIGHT,
            MatchChip {
                label: format!("{} ✓", field.text),
                kind: MatchChipKind::Parametric,
            },
        ),
    }
}

/// Completeness badge boost (`symbol`, `footprint`, `model`, `mpn`).
pub(super) fn completeness_boost(entry: &CatalogEntry) -> f64 {
    let count = usize::from(entry.badges.symbol)
        + usize::from(entry.badges.footprint)
        + usize::from(entry.badges.model)
        + usize::from(entry.badges.mpn);
    count as f64 * BADGE_BOOST
}

/// Prior boost for project usage, favourites, and recency.
/// Preserves strict order `used > favourite > recent(0) > recent(1) > unused`
/// when text and parametric scores tie.
pub(super) fn prior_boost(entry: &CatalogEntry, favourite: bool, recent_pos: Option<usize>) -> f64 {
    let used = if entry.used > 0 {
        0.8 + (entry.used as f64).ln_1p() * 0.1
    } else {
        0.0
    };
    let fav = if favourite { 0.4 } else { 0.0 };
    let rec = recent_pos.map_or(0.0, |pos| 0.2 / (1.0 + pos as f64));
    used + fav + rec
}

/// Soft pin-hint bonus when an entry's `PackageShape` or text matches `count` pins.
pub(super) fn pin_hint_score_and_chip(
    entry: &CatalogEntry,
    count: u32,
) -> Option<(f64, MatchChip)> {
    if entry.shapes.iter().any(|s| s.pins == count) {
        return Some((
            PIN_HINT_BONUS,
            MatchChip {
                label: format!("{count} pins ✓"),
                kind: MatchChipKind::Pins,
            },
        ));
    }
    let hay = fold(&format!("{} {}", entry.name, entry.description));
    let patterns = [
        format!("{count}-pin"),
        format!("{count} pin"),
        format!("{count}pin"),
        format!("{count} contacts"),
        format!("{count}-contact"),
    ];
    if patterns.iter().any(|p| words::starts_word(&hay, p)) {
        return Some((
            PIN_HINT_BONUS * 0.9,
            MatchChip {
                label: format!("{count} pins ✓"),
                kind: MatchChipKind::Pins,
            },
        ));
    }
    None
}

/// Quantize a finite score into a deterministic `i64` key (micro-points).
pub(super) fn quantize(score: f64) -> i64 {
    if !score.is_finite() {
        return 0;
    }
    (score * 1_000_000.0).round() as i64
}

/// Push a chip onto `chips`, deduplicating by label and capping at 6 compact pills.
pub(super) fn push_chip(chips: &mut Vec<MatchChip>, chip: MatchChip) {
    if chips.len() < 6 && !chips.iter().any(|c| c.label == chip.label) {
        chips.push(chip);
    }
}

/// Whether `term` is an explicit hard filter that should never be dropped by
/// relaxed fallback.
pub(super) fn is_hard_filter(term: &Term) -> bool {
    matches!(
        term,
        Term::Field { .. }
            | Term::Package { .. }
            | Term::Has { .. }
            | Term::Project
            | Term::Library
            | Term::Online
            | Term::Components
            | Term::Parts
            | Term::Mpn { .. }
            | Term::Generator { .. }
            | Term::Implements { .. }
            | Term::Pins { .. }
            | Term::Pitch { .. }
            | Term::Body { .. }
            | Term::SizeCode { .. }
    )
}

/// Effective tier for a matched entry (keeping existing single-term tier
/// semantics intact while preventing a parametric `Term::Value` from demoting
/// a `Term::Text` word/prefix match in multi-term queries).
pub(super) fn combine_tiers(
    text_worst: Option<MatchTier>,
    value_worst: Option<MatchTier>,
) -> MatchTier {
    match (text_worst, value_worst) {
        (Some(t), Some(v)) => {
            if v < MatchTier::Field {
                t.max(v)
            } else {
                t
            }
        }
        (Some(t), None) => t,
        (None, Some(v)) => v,
        (None, None) => MatchTier::Filter,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::catalog::{Badges, Source};
    use crate::ids::{DefinitionId, DefinitionKind, Revision};

    fn test_entry(id: u64, name: &str, mpn: Option<&str>) -> CatalogEntry {
        CatalogEntry {
            source: Source::Project,
            kind: DefinitionKind::Part,
            lineage: DefinitionId(id),
            revision: Some(Revision(1)),
            name: name.to_owned(),
            description: String::new(),
            draft: false,
            fields: Vec::new(),
            packages: Vec::new(),
            badges: Badges::default(),
            used: 0,
            manufacturer: None,
            mpn: mpn.map(str::to_owned),
            implements: None,
            source_lineage: None,
            update: None,
            origin: None,
            shapes: Vec::new(),
            generated: None,
            takes: Vec::new(),
            recipe: None,
            fits: Vec::new(),
            reference_blocks: Vec::new(),
            advisory: None,
        }
    }

    #[test]
    fn fuzzy_mpn_matches_handles_multibyte_utf8_without_panicking() {
        let entries = vec![
            test_entry(1, "STM32F4µC", Some("STM32F4µC")),
            test_entry(2, "R100Ω0603", Some("R100Ω0603")),
            test_entry(3, "C10µF16V", Some("C10µF16V")),
            test_entry(4, "IC-Café123", Some("IC-Café123")),
            test_entry(5, "AP2112K-3.3TRG1", Some("AP2112K-3.3TRG1")),
        ];
        let index = RankIndex::build(&entries);

        // Byte index 8 lands inside 'µ' of "stm32f4µc" (10 bytes, 9 chars).
        let hits = index.fuzzy_mpn_matches("stm32f41");
        assert!(
            hits.iter().any(|h| h == "stm32f4µc"),
            "expected fuzzy MPN hit for stm32f4µc, got {hits:?}"
        );

        let _ = index.fuzzy_mpn_matches("r100x0603");
        let _ = index.fuzzy_mpn_matches("c10uf16v");
        let _ = index.fuzzy_mpn_matches("iccafe12");

        // Standard ASCII prefix fuzzy match still works.
        let ascii_hits = index.fuzzy_mpn_matches("ap2112k32");
        assert!(
            ascii_hits.iter().any(|h| h == "ap2112k33trg1"),
            "expected ASCII fuzzy MPN hit, got {ascii_hits:?}"
        );
    }
}
