//! High-speed signal rules as data: the controlled-impedance targets and
//! pair limits a net class carries ([`SignalRules`]), differential pairs
//! (explicit positive and negative nets, [`DiffPair`]) and length-matching
//! groups ([`LengthGroup`]). Bounds, identities and the commands that edit
//! them live here; the impedance model, pair geometry, length measurement
//! and checks read them from `layout` (docs/high-speed-routing.md).
//!
//! A pair is never inferred: [`PairCatalog::suggest`] proposes pairs from net names
//! (`USB_D+`/`USB_D-`, `_P`/`_N`, `DP`/`DM`), and only `diff_pair.add`
//! makes one.
use super::{MAX_PROFILE_TEXT, ProjectRules, RulesCommand};
use crate::diagnostics::{Error, Result};
use crate::ids::{Endpoint, Id};
use crate::units::Nm;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

mod suggestions;
pub use suggestions::{PairCatalog, PairSuggestion, PairTarget};

/// Single-ended impedance targets accepted, Ω.
pub const IMPEDANCE_RANGE: std::ops::RangeInclusive<f64> = 10.0..=200.0;
/// Differential impedance targets accepted, Ω.
pub const DIFF_IMPEDANCE_RANGE: std::ops::RangeInclusive<f64> = 20.0..=300.0;
/// Impedance tolerance accepted, percent of the target.
pub const TOLERANCE_RANGE: std::ops::RangeInclusive<f64> = 0.5..=50.0;
/// Longest target length and largest length tolerance, mm.
pub const MAX_LENGTH_MM: f64 = 2_000.0;
/// Longest target length and largest length tolerance, nm (matches `MAX_COORD_NM`).
pub const MAX_LENGTH_NM: Nm = Nm::const_new(crate::units::MAX_COORD_NM);
/// High-speed toggle/bit-rate threshold (10 MHz) used by both `layout::signal_class`
/// and `plan::profiles`.
pub const HIGH_SPEED_RATE_KHZ: u64 = 10_000;
/// Fast rise/fall edge-time threshold (2 ns) used by both `layout::signal_class`
/// and `plan::profiles`.
pub const HIGH_SPEED_EDGE_PS: u32 = 2_000;

/// Unified electrical signal classification used by return-path physics,
/// the 5-stage monotonic autorouter, and `xtask route-grade`.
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
pub enum SignalClass {
    PowerGround,
    Rf,
    HighSpeedDiff,
    FastDigitalClock,
    SensitiveAnalog,
    #[default]
    SlowDigital,
}

/// Strictly ordered monotonic autorouter stage (`0..=4`).
///
/// Rip-up & reroute enforces `victim_stage >= target_stage` so a later stage
/// never disturbs copper committed by an earlier stage.
#[derive(
    Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize, JsonSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum RoutingStage {
    Power = 0,
    Escapes = 1,
    Critical = 2,
    Slow = 3,
    Cleanup = 4,
}

impl RoutingStage {
    /// Snake-case display label matching serde serialization.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Power => "power",
            Self::Escapes => "escapes",
            Self::Critical => "critical",
            Self::Slow => "slow",
            Self::Cleanup => "cleanup",
        }
    }
}

impl std::fmt::Display for RoutingStage {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

impl SignalClass {
    /// Every signal class in canonical priority order.
    pub const ALL: [Self; 6] = [
        Self::PowerGround,
        Self::Rf,
        Self::HighSpeedDiff,
        Self::FastDigitalClock,
        Self::SensitiveAnalog,
        Self::SlowDigital,
    ];

    /// Snake-case display label matching serde serialization.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::PowerGround => "power_ground",
            Self::Rf => "rf",
            Self::HighSpeedDiff => "high_speed_diff",
            Self::FastDigitalClock => "fast_digital_clock",
            Self::SensitiveAnalog => "sensitive_analog",
            Self::SlowDigital => "slow_digital",
        }
    }

    /// Monotonic autorouter stage owning this signal class.
    pub const fn routing_stage(self) -> RoutingStage {
        match self {
            Self::PowerGround => RoutingStage::Power,
            Self::Rf | Self::HighSpeedDiff | Self::FastDigitalClock | Self::SensitiveAnalog => {
                RoutingStage::Critical
            }
            Self::SlowDigital => RoutingStage::Slow,
        }
    }

    /// True when this signal class belongs to Stage 3 (Critical Signals).
    pub const fn is_critical(self) -> bool {
        matches!(self.routing_stage(), RoutingStage::Critical)
    }

    /// Return-path discontinuity penalty weight for grading & prioritization.
    pub const fn return_path_weight(self) -> f64 {
        match self {
            Self::Rf => 10.0,
            Self::HighSpeedDiff => 8.0,
            Self::FastDigitalClock => 4.0,
            Self::SensitiveAnalog => 3.0,
            Self::SlowDigital => 0.2,
            Self::PowerGround => 0.0,
        }
    }

    /// Maximum distance (mm) from a layer-change via to a reference-return
    /// stitching via or bridging decoupling capacitor; `None` when stitching is
    /// not required for this class.
    pub const fn stitch_radius_mm(self) -> Option<f64> {
        match self {
            Self::Rf | Self::HighSpeedDiff => Some(2.0),
            Self::FastDigitalClock | Self::SensitiveAnalog => Some(3.0),
            Self::SlowDigital | Self::PowerGround => None,
        }
    }
}

/// What the checks take from the host rather than the document: values
/// the user sets in Settings (`sparksmith_io::settings`) for limits a
/// project leaves open. The core holds no default; an unset value means
/// the host has none, and the check says so.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct CheckSettings {
    /// Impedance tolerance, percent, for a net class that states none.
    pub impedance_tolerance: Option<f64>,
}

impl CheckSettings {
    /// Refuse a value outside the accepted bounds.
    pub fn check(&self) -> Result<()> {
        match self.impedance_tolerance {
            Some(v) if !(v.is_finite() && TOLERANCE_RANGE.contains(&v)) => Err(Error::Invalid(
                "The impedance tolerance setting must be 0.5–50 %.".into(),
            )),
            _ => Ok(()),
        }
    }
}

/// A net class's high-speed rules. Every value is optional; an empty set
/// is not saved.
#[derive(Clone, Debug, Default, Serialize, Deserialize, JsonSchema, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct SignalRules {
    /// Single-ended characteristic impedance target, Ω. Routing derives
    /// the track width on each layer from the stackup.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub impedance: Option<f64>,
    /// Differential (edge-coupled) impedance target of the class's pairs,
    /// Ω. Routing derives the pair width and gap on each layer.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub diff_impedance: Option<f64>,
    /// How far a routed track's impedance may stray from the target,
    /// percent. Unset, the host's Settings value applies
    /// ([`CheckSettings::impedance_tolerance`]); with neither, routed
    /// impedance is reported unchecked, never checked against a guess.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub impedance_tolerance: Option<f64>,
    /// Longest stretch, in nm, of either half of a pair that does not run
    /// coupled to the other at the pair gap (pad fan-out included).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pair_max_uncoupled_nm: Option<Nm>,
    /// Largest length difference between a pair's two halves, nm. Unset:
    /// no limit, and skew is not checked.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pair_max_skew_nm: Option<Nm>,
    /// How far, nm, a coupled stretch's edge gap may stray from the pair
    /// gap; unset: the rules' `pair gap tolerance`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pair_gap_tolerance_nm: Option<Nm>,
    /// Require an unbroken adjacent reference plane under routed traces
    /// (enforced by return-path DRC and autorouter plane-split avoidance).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub needs_unbroken_reference: bool,
}

impl SignalRules {
    pub fn is_empty(&self) -> bool {
        *self == Self::default()
    }

    /// The impedance tolerance in percent the checks use: the class's
    /// own, else the host's Settings value, else none.
    pub fn tolerance_pct(&self, settings: &CheckSettings) -> Option<f64> {
        self.impedance_tolerance.or(settings.impedance_tolerance)
    }

    /// Why these values are invalid for class `name`, or `None`.
    pub(super) fn problem(&self, name: &str) -> Option<String> {
        let within = |v: Option<f64>, range: &std::ops::RangeInclusive<f64>| {
            v.is_none_or(|v| v.is_finite() && range.contains(&v))
        };
        let within_nm = |v: Option<Nm>, max: Nm| v.is_none_or(|v| v >= Nm::ZERO && v <= max);
        if !within(self.impedance, &IMPEDANCE_RANGE) {
            return Some(format!(
                "net_class.impedance: net class {name} needs an impedance of 10–200 Ω"
            ));
        }
        if !within(self.diff_impedance, &DIFF_IMPEDANCE_RANGE) {
            return Some(format!(
                "net_class.impedance: net class {name} needs a differential impedance of 20–300 Ω"
            ));
        }
        if !within(self.impedance_tolerance, &TOLERANCE_RANGE) {
            return Some(format!(
                "net_class.impedance: net class {name} needs a tolerance of 0.5–50 %"
            ));
        }
        if !within_nm(self.pair_max_uncoupled_nm, MAX_LENGTH_NM)
            || !within_nm(self.pair_max_skew_nm, MAX_LENGTH_NM)
            || !within_nm(self.pair_gap_tolerance_nm, super::MAX_RULE_NM)
        {
            return Some(format!(
                "net_class.pair: net class {name} needs pair limits of 0–2000 mm and a gap tolerance of 0–25 mm"
            ));
        }
        None
    }
}

/// Project-local identity of a differential pair; never reused.
#[derive(
    Clone, Copy, Debug, Serialize, Deserialize, JsonSchema, PartialEq, Eq, PartialOrd, Ord, Hash,
)]
#[serde(transparent)]
pub struct DiffPairId(pub u32);

/// Project-local identity of a length group; never reused.
#[derive(
    Clone, Copy, Debug, Serialize, Deserialize, JsonSchema, PartialEq, Eq, PartialOrd, Ord, Hash,
)]
#[serde(transparent)]
pub struct LengthGroupId(pub u32);

/// A differential pair: two distinct nets routed together, with an
/// explicit polarity. A confirmed target overrides the differential impedance
/// and tolerance of the positive net's class for this pair alone.
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct DiffPair {
    pub id: DiffPairId,
    /// Unique (case-insensitively) and non-blank, such as `USB_D`.
    pub name: String,
    pub positive: Id,
    pub negative: Id,
    /// Published differential impedance accepted for this pair.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target: Option<PairTarget>,
    /// Where the pair's signal path runs, for skew and uncoupled length;
    /// derived from the copper when unset (`layout::length::path`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub endpoints: Option<PairEndpoints>,
}

/// The pads a pair's signal path joins: `[start, end]` terminals per half.
#[derive(Clone, Copy, Debug, Serialize, Deserialize, JsonSchema, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct PairEndpoints {
    pub positive: [Endpoint; 2],
    pub negative: [Endpoint; 2],
}

impl DiffPair {
    /// Whether `net` is one of the pair's halves.
    pub fn has(&self, net: Id) -> bool {
        self.positive == net || self.negative == net
    }

    /// All class rules still apply, with the accepted differential target and
    /// tolerance taking precedence for this pair alone.
    pub fn signal(&self, mut class_signal: SignalRules) -> SignalRules {
        if let Some(target) = &self.target {
            class_signal.diff_impedance = Some(target.ohms);
            class_signal.impedance_tolerance = Some(target.tolerance_pct);
        }
        class_signal
    }

    /// The other half of the pair from `net`.
    pub fn partner(&self, net: Id) -> Option<Id> {
        if net == self.positive {
            Some(self.negative)
        } else if net == self.negative {
            Some(self.positive)
        } else {
            None
        }
    }
}

/// A new pair's values (`diff_pair.add`).
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct DiffPairSpec {
    pub name: String,
    pub positive: Id,
    pub negative: Id,
    /// Published differential impedance accepted for this pair.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target: Option<PairTarget>,
}

/// Nets whose routed lengths must match. With a `target_nm`, every member
/// must lie within `tolerance_nm` of it; without one, within `tolerance_nm` of
/// the longest member.
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct LengthGroup {
    pub id: LengthGroupId,
    pub name: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub nets: Vec<Id>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub pairs: Vec<DiffPairId>,
    /// Target routed length, nm.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_nm: Option<Nm>,
    /// Allowed deviation, nm.
    pub tolerance_nm: Nm,
}

/// A new group's values (`length_group.add`).
#[derive(Clone, Debug, Default, Serialize, Deserialize, JsonSchema, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct LengthGroupSpec {
    pub name: String,
    #[serde(default)]
    pub nets: Vec<Id>,
    #[serde(default)]
    pub pairs: Vec<DiffPairId>,
    #[serde(default)]
    pub target_nm: Option<Nm>,
    pub tolerance_nm: Nm,
}

impl LengthGroup {
    /// The member nets: the listed nets, then each pair's halves, in
    /// order without repeats. Pairs the rules lack are skipped.
    pub fn member_nets(&self, rules: &ProjectRules) -> Vec<Id> {
        let mut seen = BTreeSet::new();
        let mut out = Vec::new();
        let halves = self
            .pairs
            .iter()
            .filter_map(|p| rules.diff_pair(*p))
            .flat_map(|p| [p.positive, p.negative]);
        for net in self.nets.iter().copied().chain(halves) {
            if seen.insert(net) {
                out.push(net);
            }
        }
        out
    }
}

/// What a rules command created, for its outcome.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Added {
    Class(super::NetClassId),
    Pair(DiffPairId),
    Group(LengthGroupId),
}

fn name_ok(name: &str) -> bool {
    !name.trim().is_empty() && name.len() <= MAX_PROFILE_TEXT && !name.chars().any(char::is_control)
}

/// Bounds and identities of the pairs and groups. Whether their nets
/// exist is the layout validation's (`layout::length::validate`), which
/// sees nets.
pub(super) fn validate(rules: &ProjectRules) -> Result<()> {
    let mut ids = BTreeSet::new();
    let mut names = BTreeSet::new();
    let mut halves = BTreeSet::new();
    for pair in &rules.diff_pairs {
        if let Some(target) = &pair.target {
            target.check()?;
        }
        if !name_ok(&pair.name) {
            return Err(Error::Invalid(
                "diff_pair.name: a pair needs a short, non-blank name".into(),
            ));
        }
        if pair.id.0 >= rules.next_pair
            || !ids.insert(pair.id)
            || !names.insert(pair.name.to_lowercase())
        {
            return Err(Error::Conflict(format!(
                "diff_pair.duplicate: a pair named {} already exists",
                pair.name
            )));
        }
        if pair.positive == pair.negative {
            return Err(Error::Invalid(format!(
                "diff_pair.nets: pair {} needs two different nets",
                pair.name
            )));
        }
        if !halves.insert(pair.positive) || !halves.insert(pair.negative) {
            return Err(Error::Conflict(format!(
                "diff_pair.nets: a net of pair {} is already in another pair",
                pair.name
            )));
        }
    }
    let mut group_ids = BTreeSet::new();
    let mut group_names = BTreeSet::new();
    for group in &rules.length_groups {
        if !name_ok(&group.name) {
            return Err(Error::Invalid(
                "length_group.name: a length group needs a short, non-blank name".into(),
            ));
        }
        if group.id.0 >= rules.next_group
            || !group_ids.insert(group.id)
            || !group_names.insert(group.name.to_lowercase())
        {
            return Err(Error::Conflict(format!(
                "length_group.duplicate: a length group named {} already exists",
                group.name
            )));
        }
        let length_ok = |v: Nm| v >= Nm::ZERO && v <= MAX_LENGTH_NM;
        if !length_ok(group.tolerance_nm) || !group.target_nm.is_none_or(length_ok) {
            return Err(Error::Invalid(format!(
                "length_group.bounds: length group {} needs lengths of 0–2000 mm",
                group.name
            )));
        }
        if group.pairs.iter().any(|p| !ids.contains(p)) {
            return Err(Error::NotFound(format!(
                "length_group.pair_missing: length group {} lists a pair that no longer exists",
                group.name
            )));
        }
        let unique_nets: BTreeSet<_> = group.nets.iter().collect();
        let unique_pairs: BTreeSet<_> = group.pairs.iter().collect();
        if unique_nets.len() != group.nets.len() || unique_pairs.len() != group.pairs.len() {
            return Err(Error::Invalid(format!(
                "length_group.duplicate_member: length group {} lists a member twice",
                group.name
            )));
        }
        if group.nets.is_empty() && group.pairs.is_empty() {
            return Err(Error::Invalid(format!(
                "length_group.empty: length group {} needs at least one net or pair",
                group.name
            )));
        }
    }
    Ok(())
}

/// Apply one pair or group command to `rules` (the caller validates and
/// discards on failure). Returns what `*.add` created.
pub(super) fn apply(rules: &mut ProjectRules, command: RulesCommand) -> Result<Option<Added>> {
    match command {
        RulesCommand::AddDiffPair { pair } => {
            let id = DiffPairId(rules.next_pair);
            rules.next_pair = rules
                .next_pair
                .checked_add(1)
                .ok_or_else(|| Error::Limit("pair identity space exhausted".into()))?;
            rules.diff_pairs.push(DiffPair {
                id,
                name: pair.name,
                positive: pair.positive,
                negative: pair.negative,
                target: pair.target,
                endpoints: None,
            });
            return Ok(Some(Added::Pair(id)));
        }
        RulesCommand::EditDiffPair { pair } => {
            let slot = rules
                .diff_pairs
                .iter_mut()
                .find(|p| p.id == pair.id)
                .ok_or_else(|| {
                    Error::NotFound("diff_pair.missing: that pair no longer exists".into())
                })?;
            *slot = pair;
        }
        RulesCommand::DeleteDiffPair { pair } => {
            let before = rules.diff_pairs.len();
            rules.diff_pairs.retain(|p| p.id != pair);
            if rules.diff_pairs.len() == before {
                return Err(Error::NotFound(
                    "diff_pair.missing: that pair no longer exists".into(),
                ));
            }
            for group in &mut rules.length_groups {
                group.pairs.retain(|p| *p != pair);
            }
            rules
                .length_groups
                .retain(|g| !g.nets.is_empty() || !g.pairs.is_empty());
        }
        RulesCommand::AddLengthGroup { group } => {
            let id = LengthGroupId(rules.next_group);
            rules.next_group = rules
                .next_group
                .checked_add(1)
                .ok_or_else(|| Error::Limit("group identity space exhausted".into()))?;
            rules.length_groups.push(LengthGroup {
                id,
                name: group.name,
                nets: group.nets,
                pairs: group.pairs,
                target_nm: group.target_nm,
                tolerance_nm: group.tolerance_nm,
            });
            return Ok(Some(Added::Group(id)));
        }
        RulesCommand::EditLengthGroup { group } => {
            let slot = rules
                .length_groups
                .iter_mut()
                .find(|g| g.id == group.id)
                .ok_or_else(|| {
                    Error::NotFound(
                        "length_group.missing: that length group no longer exists".into(),
                    )
                })?;
            *slot = group;
        }
        RulesCommand::DeleteLengthGroup { group } => {
            let before = rules.length_groups.len();
            rules.length_groups.retain(|g| g.id != group);
            if rules.length_groups.len() == before {
                return Err(Error::NotFound(
                    "length_group.missing: that length group no longer exists".into(),
                ));
            }
        }
        _ => return Err(Error::Invalid("not a pair or length group command".into())),
    }
    Ok(None)
}

/// Let pairs and groups follow a net rebuild: a merged-away net is
/// replaced by its survivor; nets that no longer exist (`live`) leave
/// their groups; a pair loses its meaning, and is removed, when a half is
/// gone or both halves became one net. Groups left without members go.
pub fn follow_nets(rules: &mut ProjectRules, merged: &[(Id, Id)], live: &BTreeSet<Id>) {
    if rules.diff_pairs.is_empty() && rules.length_groups.is_empty() {
        return;
    }
    let survivor: BTreeMap<Id, Id> = merged.iter().copied().collect();
    let follow = |net: Id| survivor.get(&net).copied().unwrap_or(net);
    let mut dropped = BTreeSet::new();
    for pair in &mut rules.diff_pairs {
        pair.positive = follow(pair.positive);
        pair.negative = follow(pair.negative);
        if pair.positive == pair.negative
            || !live.contains(&pair.positive)
            || !live.contains(&pair.negative)
        {
            dropped.insert(pair.id);
        }
    }
    rules.diff_pairs.retain(|p| !dropped.contains(&p.id));
    // Two pairs merged onto one net: keep the first.
    let mut halves = BTreeSet::new();
    rules
        .diff_pairs
        .retain(|p| halves.insert(p.positive) && halves.insert(p.negative));
    let pairs: BTreeSet<DiffPairId> = rules.diff_pairs.iter().map(|p| p.id).collect();
    for group in &mut rules.length_groups {
        let mut seen = BTreeSet::new();
        group.nets = group
            .nets
            .iter()
            .map(|n| follow(*n))
            .filter(|n| live.contains(n) && seen.insert(*n))
            .collect();
        group.pairs.retain(|p| pairs.contains(p));
    }
    rules
        .length_groups
        .retain(|g| !g.nets.is_empty() || !g.pairs.is_empty());
}

impl ProjectRules {
    pub fn diff_pair(&self, id: DiffPairId) -> Option<&DiffPair> {
        self.diff_pairs.iter().find(|p| p.id == id)
    }

    /// The pair `net` belongs to, if any.
    pub fn pair_of(&self, net: Id) -> Option<&DiffPair> {
        self.diff_pairs.iter().find(|p| p.has(net))
    }

    pub fn length_group(&self, id: LengthGroupId) -> Option<&LengthGroup> {
        self.length_groups.iter().find(|g| g.id == id)
    }

    /// The signal rules of `class` (empty for none).
    pub fn signal(&self, class: Option<super::NetClassId>) -> SignalRules {
        class
            .and_then(|c| self.class(c))
            .map(|c| c.signal.clone())
            .unwrap_or_default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn names() -> Vec<(Id, &'static str)> {
        vec![
            (1, "USB_D+"),
            (2, "USB_D-"),
            (3, "ETH_TX_P"),
            (4, "ETH_TX_N"),
            (5, "GND"),
            (6, "OTG_DP"),
            (7, "OTG_DM"),
            (8, "VP"),
        ]
    }

    #[test]
    fn suggestions_pair_names_with_polarity_endings() -> Result<()> {
        let context = crate::library::standards::Context::fixture()?;
        let rules = ProjectRules::default();
        let got: Vec<(String, Id, Id)> = context
            .standards()
            .pairs
            .suggest(&rules, names())
            .into_iter()
            .map(|s| (s.name, s.positive, s.negative))
            .collect();
        assert_eq!(
            got,
            vec![
                ("ETH_TX".to_owned(), 3, 4),
                ("OTG".to_owned(), 6, 7),
                ("USB_D".to_owned(), 1, 2),
            ]
        );
        Ok(())
    }

    #[test]
    fn paired_nets_are_not_suggested_again() -> Result<()> {
        let mut rules = ProjectRules::default();
        super::super::apply_added(
            &mut rules,
            RulesCommand::AddDiffPair {
                pair: DiffPairSpec {
                    target: None,
                    name: "USB".into(),
                    positive: 1,
                    negative: 2,
                },
            },
        )?;
        assert!(
            crate::library::standards::Context::fixture()?
                .standards()
                .pairs
                .suggest(&rules, names())
                .iter()
                .all(|s| s.positive != 1)
        );
        Ok(())
    }

    #[test]
    fn pairs_and_groups_are_checked_and_follow_merges() -> Result<()> {
        let mut rules = ProjectRules::default();
        let Some(Added::Pair(pair)) = super::super::apply_added(
            &mut rules,
            RulesCommand::AddDiffPair {
                pair: DiffPairSpec {
                    target: None,
                    name: "USB".into(),
                    positive: 1,
                    negative: 2,
                },
            },
        )?
        else {
            return Err(Error::Invalid("no pair".into()));
        };
        // A net in two pairs, a pair of one net and a blank name refuse.
        for (name, positive, negative) in [("B", 2, 3), ("C", 4, 4), (" ", 5, 6)] {
            let mut copy = rules.clone();
            let refused = super::super::apply_added(
                &mut copy,
                RulesCommand::AddDiffPair {
                    pair: DiffPairSpec {
                        target: None,
                        name: name.into(),
                        positive,
                        negative,
                    },
                },
            );
            assert!(refused.is_err(), "{name}");
        }
        super::super::apply_added(
            &mut rules,
            RulesCommand::AddLengthGroup {
                group: LengthGroupSpec {
                    name: "Bus".into(),
                    nets: vec![3, 4],
                    pairs: vec![pair],
                    target_nm: Some(Nm::from_mm_f64_rounded(40.0)?),
                    tolerance_nm: Nm::from_mm_f64_rounded(0.5)?,
                },
            },
        )?;
        let group = rules.length_groups.first().cloned();
        assert_eq!(group.map(|g| g.member_nets(&rules)), Some(vec![3, 4, 1, 2]));
        // Net 2 merges into 1: the pair has one net and goes; net 4 merges
        // into 3 and the group lists 3 once.
        let live: BTreeSet<Id> = [1, 3].into_iter().collect();
        follow_nets(&mut rules, &[(2, 1), (4, 3)], &live);
        assert!(rules.diff_pairs.is_empty());
        assert_eq!(
            rules
                .length_groups
                .first()
                .map(|g| (g.nets.clone(), g.pairs.len())),
            Some((vec![3], 0))
        );
        Ok(())
    }
}
