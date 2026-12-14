//! Net classes: named copper rules for groups of nets, assigned explicitly
//! by net or by an explicit name pattern. A class never follows from a
//! net's electrical behaviour or matching names elsewhere; only these
//! entries assign one.
use super::signal::SignalRules;
use super::{
    ClearanceSide, CopperObject, MAX_PROFILE_TEXT, MAX_RULE_MM, MAX_RULE_NM, PadConnection,
    ProjectRules, Resolved, RuleKey, RuleSource, RulesCommand,
};
use crate::diagnostics::{Error, Result};
use crate::ids::Id;
use crate::units::Nm;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

/// Project-local class identity; never reused.
#[derive(
    Clone, Copy, Debug, Serialize, Deserialize, JsonSchema, PartialEq, Eq, PartialOrd, Ord, Hash,
)]
#[serde(transparent)]
pub struct NetClassId(pub u32);

pub(super) fn first_id() -> u32 {
    1
}

/// The drill of a via, as a class names it.
#[derive(
    Clone, Copy, Debug, Serialize, Deserialize, JsonSchema, PartialEq, Eq, PartialOrd, Ord, Hash,
)]
#[serde(rename_all = "snake_case")]
pub enum ClassSpan {
    /// Through the whole board.
    Through,
    /// Blind via (outer layer to inner layer).
    Blind,
    /// Buried via (inner layer to inner layer).
    Buried,
    /// Laser-drilled microvia (single adjacent dielectric gap).
    Microvia,
}

/// The vias a class allows its nets.
#[derive(Clone, Debug, Default, Serialize, Deserialize, JsonSchema, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct ClassVias {
    /// The drills its vias may be; unset, any; an empty list, none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub spans: Option<Vec<ClassSpan>>,
    /// The most vias one net may have; unset, any number.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max: Option<u32>,
}

/// A named copper layer of the board, top to bottom. Its identity is its
/// name: `Inner(1)` is the first inner layer below the top, whatever the
/// stackup's count. Serialised as `"top"`, `{"inner": n}` and `"bottom"`,
/// so outer layers read as the board sides they are.
#[derive(
    Clone, Copy, Debug, Serialize, Deserialize, JsonSchema, PartialEq, Eq, PartialOrd, Ord, Hash,
)]
#[serde(rename_all = "snake_case")]
pub enum CopperLayer {
    Top,
    /// Inner layer `n`, counted from 1 below the top.
    Inner(u8),
    Bottom,
}

/// Type alias kept for net-class API ergonomics; identical to [`CopperLayer`].
pub type ClassLayer = CopperLayer;

/// Layers a class lists, at most: a 32-layer board's.
const MAX_LAYERS: usize = 32;

/// Confirmed electrical characteristics stored on a [`NetClass`] or a per-net
/// [`NetProfileOverride`] (`docs/design/autorouter.md` §3.2, Slice P1).
/// Integer units only, with an explicit provenance `source` (e.g. `"set by the person"`).
#[derive(Clone, Debug, Default, Serialize, Deserialize, JsonSchema, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct ConfirmedElectrical {
    /// Confirmed nominal voltage, millivolts.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub voltage_mv: Option<i64>,
    /// Confirmed maximum current, microamps.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub current_max_ua: Option<u32>,
    /// Confirmed highest toggle or bit rate, kilohertz.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_rate_khz: Option<u64>,
    /// Confirmed fastest rise/fall edge time, picoseconds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min_edge_ps: Option<u32>,
    /// Confirmed interface catalog id (e.g. `"usb2"`, `"i2c"`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub interface: Option<String>,
    /// Confirmed role id within the interface (e.g. `"dp"`, `"sda"`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub role: Option<String>,
    /// Confirmed electrical signal class override.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub signal_class: Option<super::signal::SignalClass>,
    /// Provenance of these confirmed values (non-blank, e.g. `"set by the person"`).
    pub source: String,
}

impl ConfirmedElectrical {
    pub(super) fn problem(&self, context: &str) -> Option<String> {
        let text_ok = |s: &str| {
            !s.trim().is_empty() && s.len() <= MAX_PROFILE_TEXT && !s.chars().any(char::is_control)
        };
        if !text_ok(&self.source) {
            return Some(format!(
                "net_profile.source: {context} needs a short, non-blank source"
            ));
        }
        if let Some(iface) = &self.interface
            && !text_ok(iface)
        {
            return Some(format!(
                "net_profile.interface: {context} needs a short, non-blank interface id"
            ));
        }
        if let Some(role) = &self.role
            && !text_ok(role)
        {
            return Some(format!(
                "net_profile.role: {context} needs a short, non-blank interface role"
            ));
        }
        None
    }
}

/// One net's confirmed electrical profile override (`ProjectRules::net_profiles`).
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct NetProfileOverride {
    pub net: Id,
    pub profile: ConfirmedElectrical,
}

/// A class's values; `None` falls back to the effective rules.
#[derive(Clone, Debug, Default, Serialize, Deserialize, JsonSchema, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct NetClassSpec {
    /// Unique (case-insensitively) and non-blank.
    pub name: String,
    /// The Route tool's width for this class's nets.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub track_width_nm: Option<Nm>,
    /// The narrowest track routing accepts on this class's nets (at
    /// least the effective rule minimum, which also applies when unset).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub track_width_min_nm: Option<Nm>,
    /// Least gap from this class's copper to any other net's copper.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub clearance_nm: Option<Nm>,
    /// Least gap between this class's copper and another net's fill, in
    /// place of `clearance_nm`; unset, `clearance_nm` applies to fills too.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fill_clearance_nm: Option<Nm>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub via_drill_nm: Option<Nm>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub via_diameter_nm: Option<Nm>,
    /// The vias its nets may have; unset, any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub vias: Option<ClassVias>,
    /// The copper layers its tracks may use; unset, any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub layers: Option<Vec<ClassLayer>>,
    /// Track width of this class's differential pairs.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub diff_pair_width_nm: Option<Nm>,
    /// Edge-to-edge gap of this class's differential pairs.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub diff_pair_gap_nm: Option<Nm>,
    /// How fills of this class's nets join its pads.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fill_connection: Option<PadConnection>,
    /// Impedance targets and pair limits (`rules::signal`).
    #[serde(default, skip_serializing_if = "SignalRules::is_empty")]
    pub signal: SignalRules,
    /// Confirmed electrical characteristics shared by nets in this class (Slice P1).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub electrical: Option<ConfirmedElectrical>,
}

#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct NetClass {
    pub id: NetClassId,
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub track_width_nm: Option<Nm>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub track_width_min_nm: Option<Nm>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub clearance_nm: Option<Nm>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fill_clearance_nm: Option<Nm>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub via_drill_nm: Option<Nm>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub via_diameter_nm: Option<Nm>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub vias: Option<ClassVias>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub layers: Option<Vec<ClassLayer>>,
    /// The layers in `layers` a stackup edit moved or removed since the
    /// list was set. The list itself is never changed for it. Setting other
    /// `layers`, or leaving a layer out here, settles it.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub moved_layers: Vec<ClassLayer>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub diff_pair_width_nm: Option<Nm>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub diff_pair_gap_nm: Option<Nm>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fill_connection: Option<PadConnection>,
    #[serde(default, skip_serializing_if = "SignalRules::is_empty")]
    pub signal: SignalRules,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub electrical: Option<ConfirmedElectrical>,
}

impl NetClass {
    pub fn from_spec(id: NetClassId, s: NetClassSpec) -> Self {
        Self {
            id,
            name: s.name,
            track_width_nm: s.track_width_nm,
            track_width_min_nm: s.track_width_min_nm,
            clearance_nm: s.clearance_nm,
            fill_clearance_nm: s.fill_clearance_nm,
            via_drill_nm: s.via_drill_nm,
            via_diameter_nm: s.via_diameter_nm,
            vias: s.vias,
            layers: s.layers,
            moved_layers: Vec::new(),
            diff_pair_width_nm: s.diff_pair_width_nm,
            diff_pair_gap_nm: s.diff_pair_gap_nm,
            fill_connection: s.fill_connection,
            signal: s.signal,
            electrical: s.electrical,
        }
    }

    /// This class's own clearance for a pair of objects (nm): its fill
    /// clearance, when set, if either object is a fill.
    pub fn clearance_for_nm(&self, against_fill: bool) -> Option<Nm> {
        if against_fill {
            self.fill_clearance_nm.or(self.clearance_nm)
        } else {
            self.clearance_nm
        }
    }

    /// This class's own clearance for a pair of objects (mm).
    pub fn clearance_for(&self, against_fill: bool) -> Option<f64> {
        self.clearance_for_nm(against_fill).map(Nm::to_mm_f64)
    }
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, JsonSchema, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct NetClassAssignment {
    pub net: Id,
    pub class: NetClassId,
}

/// Nets whose name matches `pattern` (`*` any run, `?` one character,
/// case-sensitive) join `class`, unless explicitly assigned.
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct NetClassPattern {
    pub pattern: String,
    pub class: NetClassId,
}

/// A class-to-class clearance, unordered (`a <= b`).
///
/// Fab spacing by default: what the fabricator needs between copper of the
/// two classes. Two pads of one placed footprint are exempt from it, since
/// the footprint fixes their spacing (a QFN's pitch cannot meet a power
/// class's spacing to its own exposed pad). An `isolation` clearance is an
/// electrical separation the design requires between the two classes (an
/// isolator's two sides, a mains connector's live and low-voltage pins),
/// so it applies between the pads of one footprint too.
#[derive(Clone, Copy, Debug, Serialize, Deserialize, JsonSchema, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct ClassClearance {
    pub a: NetClassId,
    pub b: NetClassId,
    pub nm: Nm,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub isolation: bool,
}

impl ClassClearance {
    pub fn is(&self, a: NetClassId, b: NetClassId) -> bool {
        (self.a == a && self.b == b) || (self.a == b && self.b == a)
    }

    pub fn mm(&self) -> f64 {
        self.nm.to_mm_f64()
    }
}

/// `*`/`?` glob match over characters.
pub fn glob_matches(pattern: &str, name: &str) -> bool {
    let p: Vec<char> = pattern.chars().collect();
    let n: Vec<char> = name.chars().collect();
    let (mut pi, mut ni) = (0, 0);
    let mut star: Option<(usize, usize)> = None;
    while ni < n.len() {
        match p.get(pi) {
            Some('*') => {
                star = Some((pi, ni));
                pi += 1;
            }
            Some(c) if *c == '?' || *c == n[ni] => {
                pi += 1;
                ni += 1;
            }
            _ => match star {
                Some((sp, sn)) => {
                    pi = sp + 1;
                    ni = sn + 1;
                    star = Some((sp, sn + 1));
                }
                None => return false,
            },
        }
    }
    p[pi..].iter().all(|c| *c == '*')
}

fn nm_ok(v: Option<Nm>, positive: bool) -> bool {
    v.is_none_or(|nm| {
        nm <= MAX_RULE_NM
            && if positive {
                nm > Nm::ZERO
            } else {
                nm >= Nm::ZERO
            }
    })
}

/// Why a class's own values are invalid, or `None`.
fn class_problem(c: &NetClass) -> Option<String> {
    let name = &c.name;
    if c.name.trim().is_empty()
        || c.name.len() > MAX_PROFILE_TEXT
        || c.name.chars().any(char::is_control)
    {
        return Some("net_class.name: a net class needs a short, non-blank name".into());
    }
    if !(nm_ok(c.track_width_nm, true)
        && nm_ok(c.track_width_min_nm, true)
        && nm_ok(c.clearance_nm, false)
        && nm_ok(c.fill_clearance_nm, false)
        && nm_ok(c.via_drill_nm, true)
        && nm_ok(c.via_diameter_nm, true)
        && nm_ok(c.diff_pair_width_nm, true)
        && nm_ok(c.diff_pair_gap_nm, false))
    {
        return Some(format!(
            "net_class.bounds: net class {name} needs values of 0–{MAX_RULE_MM} mm"
        ));
    }
    if let (Some(width), Some(min)) = (c.track_width_nm, c.track_width_min_nm)
        && width < min
    {
        return Some(format!(
            "net_class.width: net class {name} width is below its minimum width"
        ));
    }
    if let (Some(drill), Some(pad)) = (c.via_drill_nm, c.via_diameter_nm)
        && pad <= drill
    {
        return Some(format!(
            "net_class.via: net class {name} via pad must be wider than its drill"
        ));
    }
    if let Some(layers) = &c.layers {
        let named: BTreeSet<&ClassLayer> = layers.iter().collect();
        if layers.is_empty() || layers.len() > MAX_LAYERS || named.len() != layers.len() {
            return Some(format!(
                "net_class.layers: net class {name} needs at least one layer, each listed once"
            ));
        }
    }
    let spans = c.vias.iter().filter_map(|v| v.spans.as_ref());
    if spans
        .into_iter()
        .any(|s| s.iter().collect::<BTreeSet<_>>().len() != s.len())
    {
        return Some(format!(
            "net_class.vias: net class {name} lists a kind of via twice"
        ));
    }
    if let Some(electrical) = &c.electrical
        && let Some(problem) = electrical.problem(&format!("net class {name}"))
    {
        return Some(problem);
    }
    c.signal.problem(name)
}

pub(super) fn validate(rules: &ProjectRules) -> Result<()> {
    let mut ids = BTreeSet::new();
    let mut names = BTreeSet::new();
    for c in &rules.net_classes {
        if let Some(problem) = class_problem(c) {
            return Err(Error::Invalid(problem));
        }
        if c.id.0 >= rules.next_class || !ids.insert(c.id) || !names.insert(c.name.to_lowercase()) {
            return Err(Error::Conflict(format!(
                "net_class.duplicate: a net class named {} already exists",
                c.name
            )));
        }
    }
    let known = |c: NetClassId| ids.contains(&c);
    let mut nets = BTreeSet::new();
    for a in &rules.assignments {
        if !known(a.class) || !nets.insert(a.net) {
            return Err(Error::Invalid(
                "net_class.assignment: each net has at most one explicit class, which exists"
                    .into(),
            ));
        }
    }
    for p in &rules.patterns {
        if !known(p.class)
            || p.pattern.trim().is_empty()
            || p.pattern.len() > MAX_PROFILE_TEXT
            || p.pattern.chars().any(char::is_control)
        {
            return Err(Error::Invalid(
                "net_class.pattern: a pattern is non-blank, bounded and names an existing class"
                    .into(),
            ));
        }
    }
    let mut pairs = BTreeSet::new();
    for p in &rules.class_clearances {
        if !known(p.a)
            || !known(p.b)
            || p.a > p.b
            || !nm_ok(Some(p.nm), false)
            || !pairs.insert((p.a, p.b))
        {
            return Err(Error::Invalid(
                "net_class.pair: class pairs are unique, ordered and within bounds".into(),
            ));
        }
    }
    let mut profiled = BTreeSet::new();
    for entry in &rules.net_profiles {
        if !profiled.insert(entry.net) {
            return Err(Error::Invalid(
                "net_profile.duplicate: each net has at most one confirmed electrical profile"
                    .into(),
            ));
        }
        if let Some(problem) = entry.profile.problem(&format!("net {}", entry.net)) {
            return Err(Error::Invalid(problem));
        }
    }
    Ok(())
}

pub(super) fn apply(rules: &mut ProjectRules, command: RulesCommand) -> Result<Option<NetClassId>> {
    let exists = |rules: &ProjectRules, id: NetClassId| -> Result<()> {
        rules.class(id).map(|_| ()).ok_or_else(|| {
            Error::NotFound("net_class.missing: that net class no longer exists".into())
        })
    };
    match command {
        RulesCommand::AddNetClass { class } => {
            let id = NetClassId(rules.next_class);
            rules.next_class = rules
                .next_class
                .checked_add(1)
                .ok_or_else(|| Error::Limit("net class identity space exhausted".into()))?;
            rules.net_classes.push(NetClass::from_spec(id, class));
            return Ok(Some(id));
        }
        RulesCommand::EditNetClass { mut class } => {
            exists(rules, class.id)?;
            if let Some(slot) = rules.net_classes.iter_mut().find(|c| c.id == class.id) {
                // Only a stackup edit moves layers; an edit only settles it.
                let same = slot.layers == class.layers;
                class
                    .moved_layers
                    .retain(|l| same && slot.moved_layers.contains(l));
                *slot = class;
            }
        }
        RulesCommand::DeleteNetClass { class } => {
            exists(rules, class)?;
            rules.net_classes.retain(|c| c.id != class);
            rules.assignments.retain(|a| a.class != class);
            rules.patterns.retain(|p| p.class != class);
            rules
                .class_clearances
                .retain(|p| p.a != class && p.b != class);
        }
        RulesCommand::AssignNets { nets, class } => {
            if nets.is_empty() {
                return Err(Error::Invalid(
                    "net_class.assign_empty: choose at least one net to assign".into(),
                ));
            }
            if let Some(c) = class {
                exists(rules, c)?;
            }
            rules.assignments.retain(|a| !nets.contains(&a.net));
            if let Some(class) = class {
                let mut nets = nets;
                nets.sort_unstable();
                nets.dedup();
                rules.assignments.extend(
                    nets.into_iter()
                        .map(|net| NetClassAssignment { net, class }),
                );
                rules.assignments.sort_by_key(|a| a.net);
            }
        }
        RulesCommand::SetPatterns { patterns } => rules.patterns = patterns,
        RulesCommand::SetClassClearance {
            a,
            b,
            nm,
            isolation,
        } => {
            exists(rules, a)?;
            exists(rules, b)?;
            let (a, b) = if a <= b { (a, b) } else { (b, a) };
            rules.class_clearances.retain(|p| !p.is(a, b));
            if let Some(nm) = nm {
                rules.class_clearances.push(ClassClearance {
                    a,
                    b,
                    nm,
                    isolation,
                });
                rules.class_clearances.sort_by_key(|p| (p.a, p.b));
            }
        }
        RulesCommand::SetNetProfile { net, profile } => {
            rules.net_profiles.retain(|p| p.net != net);
            if let Some(profile) = profile {
                rules.net_profiles.push(NetProfileOverride { net, profile });
                rules.net_profiles.sort_by_key(|p| p.net);
            }
        }
        RulesCommand::SetProfile { .. }
        | RulesCommand::SetOptions { .. }
        | RulesCommand::SetOverride { .. }
        | RulesCommand::ClearOverride { .. }
        | RulesCommand::SetTieCurrent { .. }
        | RulesCommand::SetProjectSource { .. }
        | RulesCommand::AddDiffPair { .. }
        | RulesCommand::EditDiffPair { .. }
        | RulesCommand::DeleteDiffPair { .. }
        | RulesCommand::AddLengthGroup { .. }
        | RulesCommand::EditLengthGroup { .. }
        | RulesCommand::DeleteLengthGroup { .. } => {
            return Err(Error::Invalid("not a net class command".into()));
        }
    }
    Ok(None)
}

impl ProjectRules {
    /// The narrowest track routing accepts on a net of `class`: the larger
    /// of the effective rule minimum and the class's own minimum (mm).
    pub fn track_width_min(&self, class: Option<NetClassId>) -> Resolved<f64> {
        let base_nm = self.effective().copper.track_width_min_nm;
        let rule = Resolved {
            value: base_nm.to_mm_f64(),
            source: self.source_of(RuleKey::TrackWidthMin),
        };
        match class.and_then(|c| self.class(c)) {
            Some(c) if c.track_width_min_nm.is_some_and(|min| min > base_nm) => Resolved {
                value: c.track_width_min_nm.unwrap_or(base_nm).to_mm_f64(),
                source: RuleSource::NetClass {
                    class: c.name.clone(),
                },
            },
            _ => rule,
        }
    }

    /// How `net` (named `net_name`) gets its class, if it has one.
    pub fn class_basis(&self, net: Id, net_name: &str) -> Option<(NetClassId, ClassBasis)> {
        if let Some(a) = self.assignments.iter().find(|a| a.net == net) {
            return Some((a.class, ClassBasis::Explicit));
        }
        self.patterns
            .iter()
            .find(|p| glob_matches(&p.pattern, net_name))
            .map(|p| {
                (
                    p.class,
                    ClassBasis::Pattern {
                        pattern: p.pattern.clone(),
                    },
                )
            })
    }
}

/// How a net got its class: an explicit assignment or the first matching
/// name pattern. Nothing else assigns a class.
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema, PartialEq, Eq)]
#[serde(rename_all = "snake_case", tag = "basis")]
pub enum ClassBasis {
    Explicit,
    Pattern { pattern: String },
}

/// One net's class in `net_class.list`.
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema, PartialEq)]
pub struct NetClassMember {
    pub net: Id,
    pub name: String,
    /// `None`: the net follows the effective rules only.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub class: Option<NetClassId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub basis: Option<ClassBasis>,
}

/// One class in `net_class.list` with the values routing and checks use
/// for its nets and where each comes from.
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema, PartialEq)]
pub struct NetClassRow {
    pub class: NetClass,
    /// Nets of this class (explicit and by pattern).
    pub members: usize,
    pub track_width: Resolved<f64>,
    pub track_width_min: Resolved<f64>,
    /// Via (drill, diameter).
    pub via: Resolved<(f64, f64)>,
    /// Track-to-track clearance to an unclassed net.
    pub clearance: Resolved<f64>,
    /// This class's tracks to an unclassed net's fill.
    pub fill_clearance: Resolved<f64>,
}

/// `net_class.list`: every class with its resolved values, every net with
/// its class and basis, the patterns and the class-pair clearances.
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema, PartialEq)]
pub struct NetClassReport {
    pub classes: Vec<NetClassRow>,
    pub nets: Vec<NetClassMember>,
    pub patterns: Vec<NetClassPattern>,
    pub class_clearances: Vec<ClassClearance>,
}

/// The class of each of `nets` (id, name) under `rules`.
pub fn members<'a>(
    rules: &ProjectRules,
    nets: impl IntoIterator<Item = (Id, &'a str)>,
) -> Vec<NetClassMember> {
    nets.into_iter()
        .map(|(net, name)| {
            let basis = rules.class_basis(net, name);
            NetClassMember {
                net,
                name: name.to_owned(),
                class: basis.as_ref().map(|(c, _)| *c),
                basis: basis.map(|(_, b)| b),
            }
        })
        .collect()
}

pub fn report<'a>(
    rules: &ProjectRules,
    nets: impl IntoIterator<Item = (Id, &'a str)>,
) -> NetClassReport {
    let nets = members(rules, nets);
    let mut counts: BTreeMap<NetClassId, usize> = BTreeMap::new();
    for class in nets.iter().filter_map(|m| m.class) {
        *counts.entry(class).or_default() += 1;
    }
    let side = |class| ClearanceSide {
        object: CopperObject::Track,
        class,
    };
    let classes = rules
        .net_classes
        .iter()
        .map(|c| NetClassRow {
            class: c.clone(),
            members: counts.get(&c.id).copied().unwrap_or(0),
            track_width: rules.track_width(Some(c.id)),
            track_width_min: rules.track_width_min(Some(c.id)),
            via: rules.via_size(Some(c.id)),
            clearance: rules.clearance(side(Some(c.id)), side(None)),
            fill_clearance: rules.clearance(
                side(Some(c.id)),
                ClearanceSide {
                    object: CopperObject::Fill,
                    class: None,
                },
            ),
        })
        .collect();
    NetClassReport {
        classes,
        nets,
        patterns: rules.patterns.clone(),
        class_clearances: rules.class_clearances.clone(),
    }
}

/// One net whose class a pattern change would change.
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema, PartialEq)]
pub struct ClassChange {
    pub net: Id,
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub from: Option<NetClassId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub to: Option<NetClassId>,
}

/// `net_class.preview_patterns`: the nets whose class `patterns` would
/// change, evaluated explicitly over today's nets. Refused like
/// `net_class.set_patterns` when a pattern is invalid.
pub fn preview_patterns<'a>(
    rules: &ProjectRules,
    patterns: Vec<NetClassPattern>,
    nets: impl IntoIterator<Item = (Id, &'a str)> + Clone,
) -> Result<Vec<ClassChange>> {
    let mut candidate = rules.clone();
    super::apply(&mut candidate, RulesCommand::SetPatterns { patterns })?;
    Ok(nets
        .into_iter()
        .filter_map(|(net, name)| {
            let from = rules.class_of(net, name);
            let to = candidate.class_of(net, name);
            (from != to).then(|| ClassChange {
                net,
                name: name.to_owned(),
                from,
                to,
            })
        })
        .collect())
}

/// Let explicit assignments follow a net rebuild. A merged-away net's
/// class passes to the surviving net when the survivor has no explicit
/// class of its own and every merged-away net with one names the same
/// class (conflicting classes pass none). A net newly created by a split
/// takes the explicit class of the net it split from. Assignments of nets
/// that no longer exist (`live`) go. Patterns need no follow-up: they
/// match the surviving names.
pub fn follow_nets(
    rules: &mut ProjectRules,
    merged: &[(Id, Id)],
    split: &[(Id, Id)],
    created: &[Id],
    live: &BTreeSet<Id>,
) {
    let created_set: BTreeSet<Id> = created.iter().copied().collect();
    if !rules.assignments.is_empty() {
        let explicit: BTreeMap<Id, NetClassId> =
            rules.assignments.iter().map(|a| (a.net, a.class)).collect();
        // survivor -> candidate classes from merged-away nets
        let mut inherited: BTreeMap<Id, BTreeSet<NetClassId>> = BTreeMap::new();
        for (gone, survivor) in merged {
            if let Some(class) = explicit.get(gone) {
                inherited.entry(*survivor).or_default().insert(*class);
            }
        }
        for (original, piece) in split {
            if created_set.contains(piece)
                && let Some(class) = explicit.get(original)
            {
                inherited.entry(*piece).or_default().insert(*class);
            }
        }
        let mut next: BTreeMap<Id, NetClassId> = explicit
            .into_iter()
            .filter(|(net, _)| live.contains(net))
            .collect();
        for (net, classes) in inherited {
            if live.contains(&net)
                && !next.contains_key(&net)
                && classes.len() == 1
                && let Some(class) = classes.first()
            {
                next.insert(net, *class);
            }
        }
        rules.assignments = next
            .into_iter()
            .map(|(net, class)| NetClassAssignment { net, class })
            .collect();
    }
    if !rules.net_profiles.is_empty() {
        let existing: BTreeMap<Id, ConfirmedElectrical> = rules
            .net_profiles
            .iter()
            .map(|p| (p.net, p.profile.clone()))
            .collect();
        let mut inherited: BTreeMap<Id, Vec<ConfirmedElectrical>> = BTreeMap::new();
        for (gone, survivor) in merged {
            if let Some(profile) = existing.get(gone) {
                inherited
                    .entry(*survivor)
                    .or_default()
                    .push(profile.clone());
            }
        }
        for (original, piece) in split {
            if created_set.contains(piece)
                && let Some(profile) = existing.get(original)
            {
                inherited.entry(*piece).or_default().push(profile.clone());
            }
        }
        let mut next: BTreeMap<Id, ConfirmedElectrical> = existing
            .into_iter()
            .filter(|(net, _)| live.contains(net))
            .collect();
        for (net, mut profiles) in inherited {
            profiles.dedup();
            if live.contains(&net)
                && !next.contains_key(&net)
                && profiles.len() == 1
                && let Some(profile) = profiles.into_iter().next()
            {
                next.insert(net, profile);
            }
        }
        rules.net_profiles = next
            .into_iter()
            .map(|(net, profile)| NetProfileOverride { net, profile })
            .collect();
    }
}

#[cfg(test)]
mod tests;
