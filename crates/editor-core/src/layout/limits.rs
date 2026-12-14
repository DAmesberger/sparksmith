//! Where the board checks take their limits from: the project's effective
//! design rules (profile snapshot plus overrides) and its net classes
//! (`rules::ProjectRules`). A [`BoardRules`] is built once per check run;
//! a clearance between two objects is a table lookup unless net classes
//! exist, and only a reported violation resolves its source text.
//!
//! Messages cite a limit as `needs 0.15 mm (Fine 4/4: min mask web)`, or
//! `(net class Power: clearance)` when a class sets it, after a `; ` so an
//! issue's title (its first clause) stays the same across profile
//! switches while its cause names the rule, value and source.
use crate::diagnostics::{Measured, Requirement, Unit};
use crate::ids::Id;
use crate::model::Project;
use crate::rules::{
    ClearanceSide, CopperObject, DesignRules, NetClassId, ProjectRules, RuleKey, RuleSource,
    RuleValue,
};
use std::collections::BTreeMap;

/// One limit a check compares against, with the text naming where it
/// comes from (`Fine 4/4: min mask web`).
#[derive(Clone, Debug, PartialEq)]
pub struct Need {
    pub mm: f64,
    /// Where the value comes from: `Fine 4/4`, `net class Power`.
    pub source: String,
    /// The rule's name: `min mask web`, `clearance`.
    pub rule: String,
    /// The fab profile's rule this limit is, when the board's fab profile
    /// sets it (not an override, a net class or a class pair): what a
    /// finding against it needs of a profile ([`Self::at_most`]).
    pub profile_rule: Option<RuleKey>,
}

impl Need {
    /// What a board measuring `measured` against this minimum needs of a
    /// fab profile: a profile rule of at most `measured`. `None` when the
    /// limit is not the profile's own, or nothing was measured (copper
    /// that touches or overlaps, a missing ring): no profile allows that.
    pub fn at_most(&self, measured: f64) -> Option<Requirement> {
        let key = self.profile_rule?;
        (measured.is_finite() && measured > super::EPS).then(|| Requirement::AtMost {
            rule: key.name(),
            value: measured,
        })
    }

    /// `measured` mm against this minimum, as the checks compare lengths.
    pub fn measured(&self, measured: f64) -> Measured {
        at_least_mm(measured, self.mm)
    }

    /// `Fine 4/4: min mask web`.
    pub fn cite(&self) -> String {
        format!("{}: {}", self.source, self.rule)
    }

    /// `needs 0.15 mm (Fine 4/4: min mask web)`.
    pub fn text(&self) -> String {
        format!("needs {} mm ({})", mm(self.mm), self.cite())
    }

    /// [`Self::text`] of a board measuring `measured` against this minimum,
    /// or, where its fab profile does not state the rule there, that
    /// sentence ([`crate::rules::requirement::not_stated`], the one wording
    /// a finding, its row and the production check share): a limit the
    /// profile does not state is not one the board needs.
    pub fn text_at(&self, rules: &ProjectRules, measured: f64) -> String {
        self.at_most(measured)
            .and_then(|r| crate::rules::requirement::not_stated(&r, rules.profile.as_ref()))
            .map_or_else(|| self.text(), |n| n.text)
    }

    /// `needs 0.15 mm (Fine 4/4)`: a refusal's shorter form, where the
    /// rule is what the refusal says.
    pub fn short(&self) -> String {
        format!("needs {} mm ({})", mm(self.mm), self.source)
    }
}

/// A length of `value` mm against a minimum, the same to the checks within
/// the layout tolerance.
pub fn at_least_mm(value: f64, limit: f64) -> Measured {
    Measured::at_least(value, limit, Unit::Mm, super::EPS)
}

/// A length for a message: at most three decimals, no trailing zeros
/// (`0.2`, `0.102`, `0`).
pub fn mm(value: f64) -> String {
    crate::rules::requirement::number(value)
}

/// A measured length for a message that compares it with `limit`: as
/// [`mm`], with more decimals (up to six) where three would read as the
/// limit itself, so a gap just under its rule does not read as meeting
/// it (`0.1996`, not `0.2`, against 0.2).
pub fn mm_against(value: f64, limit: f64) -> String {
    crate::rules::requirement::number_against(value, limit)
}

/// When the board's profile, under another choice of one of its
/// manufacturing options, would hold the scalar rule `key` to a limit that
/// `value` meets: what that choice is ("JLCPCB 2-layer allows 0.18 mm under
/// JLCPCB values: Absolute minimum"). `None` when an override sets the
/// rule or no choice would allow `value`. A finding adds it so the person
/// reads a recommended value as one, not as the fabricator's last word.
pub fn looser_choice(rules: &ProjectRules, key: RuleKey, value: f64) -> Option<String> {
    if rules.override_of(key).is_some() {
        return None;
    }
    let profile = rules.profile.as_ref()?;
    for option in profile.options() {
        for choice in &option.choices {
            if profile.chosen().get(&option.id) == Some(&choice.id) {
                continue;
            }
            let pick = std::collections::BTreeMap::from([(option.id.clone(), choice.id.clone())]);
            let Ok(other) = profile.with_choices(&pick) else {
                continue;
            };
            if let RuleValue::Length(limit) = key.get(other.rules())
                && value >= limit.to_mm_f64() - 1e-9
            {
                return Some(format!(
                    "{} allows {} mm under {}: {}",
                    profile.name,
                    mm(limit.to_mm_f64()),
                    option.name,
                    choice.name
                ));
            }
        }
    }
    None
}

/// The cite of a scalar rule resolved from `rules`.
pub fn cite(rules: &ProjectRules, key: RuleKey) -> String {
    format!("{}: {}", rules.source_of(key).describe(), key.label())
}

/// The effective length of `key` with its cite (0 for a non-length key).
pub fn need(rules: &ProjectRules, effective: &DesignRules, key: RuleKey) -> Need {
    let mm = match key.get(effective) {
        RuleValue::Length(nm) => nm.to_mm_f64(),
        RuleValue::Area(um2) => um2 as f64 / 1_000_000.0,
        _ => 0.0,
    };
    let source = rules.source_of(key);
    Need {
        mm,
        profile_rule: profile_rule(rules, &source, key),
        source: source.describe(),
        rule: key.label(),
    }
}

/// `key` when `source` is the board's fab profile.
fn profile_rule(rules: &ProjectRules, source: &RuleSource, key: RuleKey) -> Option<RuleKey> {
    (rules.profile.is_some() && matches!(source, RuleSource::Profile { .. })).then_some(key)
}

/// What a board measuring `measured` against the scalar maximum `key`
/// needs of a fab profile: a profile rule of at least `measured`, when the
/// profile sets `key` (no override does).
pub fn at_least(rules: &ProjectRules, key: RuleKey, measured: f64) -> Option<Requirement> {
    profile_rule(rules, &rules.source_of(key), key)
        .filter(|_| measured.is_finite())
        .map(|key| Requirement::AtLeast {
            rule: key.name(),
            value: measured,
        })
}

/// What a board measuring `measured` against the scalar minimum `key`
/// resolved as `source` needs of a fab profile ([`Need::at_most`]).
pub fn at_most(
    rules: &ProjectRules,
    source: &RuleSource,
    key: RuleKey,
    measured: f64,
) -> Option<Requirement> {
    Need {
        mm: 0.0,
        source: String::new(),
        rule: String::new(),
        profile_rule: profile_rule(rules, source, key),
    }
    .at_most(measured)
}

/// How many kinds of clearance object there are.
const KINDS: usize = CopperObject::ALL.len();

fn index(object: CopperObject) -> usize {
    CopperObject::ALL
        .iter()
        .position(|o| *o == object)
        .unwrap_or(0)
}

/// The project's effective rules prepared for the board checks.
pub struct BoardRules<'a> {
    project: &'a ProjectRules,
    effective: DesignRules,
    /// The object-pair matrix by [`CopperObject::ALL`] index.
    pairs: [[f64; KINDS]; KINDS],
    /// Each net's class; empty when the project has no classes.
    classes: BTreeMap<Id, NetClassId>,
    /// The two halves of each differential pair, `(low, high)`: between
    /// them only the object-pair value applies, not class clearances, so
    /// a pair can run at its gap (`rules::signal`).
    pair_halves: std::collections::BTreeSet<(Id, Id)>,
}

fn ordered(a: Id, b: Id) -> (Id, Id) {
    if a <= b { (a, b) } else { (b, a) }
}

impl<'a> BoardRules<'a> {
    pub fn of(project: &'a Project) -> Self {
        let rules = &project.rules;
        let effective = rules.effective();
        let mut pairs = [[0.0; KINDS]; KINDS];
        for (i, a) in CopperObject::ALL.iter().enumerate() {
            for (j, b) in CopperObject::ALL.iter().enumerate() {
                pairs[i][j] = effective.copper.clearance.get(*a, *b);
            }
        }
        let classes = if rules.net_classes.is_empty() {
            BTreeMap::new()
        } else {
            // Explicit assignments by net once, so classing every net is
            // one pass, not nets × assignments.
            let assigned: BTreeMap<Id, NetClassId> = rules
                .assignments
                .iter()
                .rev()
                .map(|a| (a.net, a.class))
                .collect();
            project
                .nets
                .iter()
                .filter_map(|n| {
                    let class = match assigned.get(&n.id) {
                        Some(class) => Some(*class),
                        None => rules.pattern_class(&n.name),
                    };
                    Some((n.id, class?))
                })
                .collect()
        };
        let pair_halves = rules
            .diff_pairs
            .iter()
            .map(|p| ordered(p.positive, p.negative))
            .collect();
        Self {
            project: rules,
            effective,
            pairs,
            classes,
            pair_halves,
        }
    }

    /// Whether nets `a` and `b` are the two halves of one differential
    /// pair.
    pub fn paired(&self, a: Option<Id>, b: Option<Id>) -> bool {
        match (a, b) {
            (Some(a), Some(b)) => self.pair_halves.contains(&ordered(a, b)),
            _ => false,
        }
    }

    /// The largest clearance any pair of objects and classes resolves to:
    /// how far apart the board checks look for a pair to compare.
    pub fn max_clearance(&self) -> f64 {
        let pairs = self.pairs.iter().flatten().copied();
        let classes = self.project.net_classes.iter().flat_map(|c| {
            c.clearance_nm
                .into_iter()
                .chain(c.fill_clearance_nm)
                .map(crate::units::Nm::to_mm_f64)
        });
        let class_pairs = self.project.class_clearances.iter().map(|p| p.mm());
        pairs
            .chain(classes)
            .chain(class_pairs)
            .filter(|mm| mm.is_finite())
            .fold(0.0, f64::max)
    }

    /// The effective design rules (profile with overrides).
    pub fn rules(&self) -> &DesignRules {
        &self.effective
    }

    /// The project rules the limits resolve from.
    pub fn project(&self) -> &ProjectRules {
        self.project
    }

    /// A scalar rule's effective length with its cite.
    pub fn need(&self, key: RuleKey) -> Need {
        need(self.project, &self.effective, key)
    }

    /// The class of `net` (none for an object without a net).
    pub fn class_of(&self, net: Option<Id>) -> Option<NetClassId> {
        net.and_then(|n| self.classes.get(&n).copied())
    }

    fn side(&self, object: CopperObject, net: Option<Id>) -> ClearanceSide {
        ClearanceSide {
            object,
            class: self.class_of(net),
        }
    }

    /// The least gap between `a` (on net `an`) and `b` (on `bn`), with the
    /// resolution of `ProjectRules::clearance`: the larger of the
    /// object-pair value, each copper side's class clearance and the
    /// class-pair entry.
    pub fn clearance(
        &self,
        a: CopperObject,
        an: Option<Id>,
        b: CopperObject,
        bn: Option<Id>,
    ) -> f64 {
        let base = self.pairs[index(a)][index(b)];
        if self.classes.is_empty() || self.paired(an, bn) {
            return base;
        }
        let copper = CopperObject::is_copper;
        let (ca, cb) = (self.class_of(an), self.class_of(bn));
        let fill = a == CopperObject::Fill || b == CopperObject::Fill;
        let mut best = base;
        for (object, class) in [(a, ca), (b, cb)] {
            if copper(object)
                && let Some(mm) = class
                    .and_then(|c| self.project.class(c))
                    .and_then(|c| c.clearance_for(fill))
            {
                best = best.max(mm);
            }
        }
        if copper(a)
            && copper(b)
            && let (Some(ca), Some(cb)) = (ca, cb)
            && let Some(pair) = self.project.class_clearances.iter().find(|p| p.is(ca, cb))
        {
            best = best.max(pair.mm());
        }
        best
    }

    /// The isolation clearance between the classes of nets `an` and `bn`
    /// (`ClassClearance::isolation`), with its cite: an electrical
    /// separation the design requires, which holds even between two pads
    /// of one footprint, where the classes' fab spacing does not.
    pub fn isolation(&self, an: Id, bn: Id) -> Option<Need> {
        let (ca, cb) = (self.class_of(Some(an))?, self.class_of(Some(bn))?);
        let pair = self
            .project
            .class_clearances
            .iter()
            .find(|p| p.isolation && p.is(ca, cb))?;
        let name = |c| self.project.class(c).map_or("?", |c| c.name.as_str());
        Some(Need {
            mm: pair.mm(),
            source: format!("net classes {} and {}", name(pair.a), name(pair.b)),
            rule: "isolation".into(),
            profile_rule: None,
        })
    }

    /// [`Self::clearance`] with its cite, for a message.
    pub fn clearance_need(
        &self,
        a: CopperObject,
        an: Option<Id>,
        b: CopperObject,
        bn: Option<Id>,
    ) -> Need {
        if self.paired(an, bn) {
            return self.need(RuleKey::Clearance { a, b }.normalized());
        }
        let resolved = self.project.clearance(self.side(a, an), self.side(b, bn));
        let key = RuleKey::Clearance { a, b }.normalized();
        let rule = match &resolved.source {
            RuleSource::Profile { .. } | RuleSource::Override => key.label(),
            _ => "clearance".into(),
        };
        Need {
            mm: resolved.value,
            profile_rule: profile_rule(self.project, &resolved.source, key),
            source: resolved.source.describe(),
            rule,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rules::{ClassClearance, NetClass, NetClassAssignment, RuleOverride};

    #[test]
    fn lengths_print_without_trailing_zeros() {
        assert_eq!(mm(0.2), "0.2");
        assert_eq!(mm(0.25), "0.25");
        assert_eq!(mm(4.0 * 0.0254), "0.102");
        assert_eq!(mm(0.0), "0");
        assert_eq!(mm(1.0), "1");
    }

    #[test]
    fn a_measured_length_never_reads_as_its_limit_unless_it_is() {
        assert_eq!(mm_against(0.198, 0.2), "0.198");
        assert_eq!(mm_against(0.1996, 0.2), "0.1996");
        assert_eq!(mm_against(0.199_999, 0.2), "0.199999");
        assert_eq!(mm_against(0.2, 0.2), "0.2");
        assert_eq!(mm_against(0.123_456, 0.2), "0.123");
        assert_eq!(mm_against(0.350_04, 0.35), "0.35004");
    }

    fn class(id: u32, name: &str, clearance: Option<f64>) -> NetClass {
        NetClass {
            id: NetClassId(id),
            name: name.into(),
            track_width_nm: None,
            track_width_min_nm: None,
            clearance_nm: clearance.and_then(|v| crate::units::Nm::from_mm_f64_rounded(v).ok()),
            fill_clearance_nm: None,
            via_drill_nm: None,
            via_diameter_nm: None,
            vias: None,
            layers: None,
            moved_layers: Vec::new(),
            diff_pair_width_nm: None,
            diff_pair_gap_nm: None,
            fill_connection: None,
            signal: Default::default(),
            electrical: None,
        }
    }

    /// The fast lookup resolves exactly as `ProjectRules::clearance` for
    /// every object pair and class combination.
    #[test]
    fn clearance_lookup_matches_the_rules_resolution() {
        let mut project = Project {
            rules: crate::rules::fixtures::rules().unwrap_or_default(),
            ..Project::default()
        };
        for (id, name) in [(1, "GND"), (2, "VBUS"), (3, "SDA")] {
            project.nets.push(crate::model::Net {
                id,
                name: name.into(),
                terminals: Vec::new(),
            });
        }
        project.rules.overrides.push(RuleOverride {
            key: RuleKey::Clearance {
                a: CopperObject::PthHole,
                b: CopperObject::Pad,
            },
            value: RuleValue::Length(crate::units::Nm::const_new(400_000)),
        });
        project.rules.net_classes = vec![
            class(1, "Power", Some(0.3)),
            NetClass {
                fill_clearance_nm: Some(crate::units::Nm::const_new(350_000)),
                ..class(2, "Signal", None)
            },
        ];
        project.rules.assignments = vec![
            NetClassAssignment {
                net: 2,
                class: NetClassId(1),
            },
            NetClassAssignment {
                net: 3,
                class: NetClassId(2),
            },
        ];
        project.rules.class_clearances = vec![ClassClearance {
            a: NetClassId(1),
            b: NetClassId(2),
            nm: crate::units::Nm::const_new(500_000),
            isolation: false,
        }];
        let limits = BoardRules::of(&project);
        for a in CopperObject::ALL {
            for b in CopperObject::ALL {
                for an in [None, Some(1), Some(2), Some(3)] {
                    for bn in [None, Some(1), Some(2), Some(3)] {
                        let want = project.rules.clearance(
                            ClearanceSide {
                                object: a,
                                class: limits.class_of(an),
                            },
                            ClearanceSide {
                                object: b,
                                class: limits.class_of(bn),
                            },
                        );
                        let got = limits.clearance(a, an, b, bn);
                        assert_eq!(got, want.value, "{a:?}/{b:?} {an:?}/{bn:?}");
                        assert_eq!(limits.clearance_need(a, an, b, bn).mm, got);
                    }
                }
            }
        }
        let need = limits.clearance_need(CopperObject::Track, Some(2), CopperObject::Pad, Some(1));
        assert_eq!(need.text(), "needs 0.3 mm (net class Power: clearance)");
        let need = limits.clearance_need(CopperObject::Track, Some(2), CopperObject::Pad, Some(3));
        assert_eq!(
            need.text(),
            "needs 0.5 mm (net classes Power / Signal: clearance)"
        );
        let need = limits.clearance_need(CopperObject::PthHole, None, CopperObject::Pad, Some(1));
        assert_eq!(
            need.text(),
            "needs 0.4 mm (project override: pad to plated hole clearance)"
        );
        let need = limits.clearance_need(CopperObject::Track, Some(1), CopperObject::Pad, Some(3));
        assert_eq!(
            need.text(),
            "needs 0.2 mm (Test prototype: track to pad clearance)"
        );
    }
}
