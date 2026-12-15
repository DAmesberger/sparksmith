//! The High speed card: differential pairs (with pairs suggested from net
//! names), length-matching groups and the length report (each routed,
//! paired or grouped net's length, tracks plus via barrels, against its
//! target). It opens from the Board card's High speed row.
//!
//! Every change is one typed `diff_pair.*` or `length_group.*` command and
//! one undo step; numbers commit when their field is left. The lengths
//! come from the core's `layout.length_report` (`layout::length::report`),
//! computed once per document revision.
use super::PcbEditor;
use crate::kit::{self, card::CardResponse};
use crate::refusal::{self, Origin};
use egui::Ui;
use sparksmith_core::layout::length::{self, LengthReport};
use sparksmith_core::layout::length::{PairMeasured, PairRow, path};
use sparksmith_core::rules::RulesCommand;
use sparksmith_core::rules::signal::{
    DiffPair, DiffPairId, LengthGroup, LengthGroupId, LengthGroupSpec, PairEndpoints,
    PairSuggestion, PairTarget,
};
use sparksmith_core::{Engine, Id, Operation, Project};
use sparksmith_ui::ui_kit::{self, Button};
use std::collections::HashMap;

/// The open card's state.
#[derive(Debug, Default)]
pub struct SignalCard {
    /// The selected pair or group.
    pair: Option<DiffPairId>,
    group: Option<LengthGroupId>,
    /// A number being typed, by field.
    staged: HashMap<egui::Id, f64>,
    nets_all: bool,
    suggestions_all: bool,
    suggestions: Vec<PairSuggestion>,
    /// The length report and the revision it is of.
    report: Option<(u64, LengthReport)>,
}

fn mm(value: f64) -> String {
    super::impedance_view::mm(value)
}

#[cfg(test)]
impl SignalCard {
    pub(super) fn select_pair(&mut self, pair: DiffPairId) {
        self.pair = Some(pair);
    }
}

impl PcbEditor {
    /// Open the High speed card.
    pub fn open_signals(&mut self) {
        self.setup = None;
        self.board_settings = None;
        self.stackup = None;
        self.rules = None;
        self.net_classes = None;
        self.variants = None;
        self.end_route();
        self.signals = Some(SignalCard::default());
    }

    /// The High speed card in the subject slot.
    pub(super) fn signals_card(&mut self, ui: &mut Ui, engine: &Engine) -> CardResponse<Operation> {
        let Some(mut card) = self.signals.take() else {
            return CardResponse::output(None);
        };
        let project = engine.project();
        if card.report.as_ref().map(|(r, _)| *r) != Some(engine.revision()) {
            if let Some(ctx) = engine.context() {
                card.suggestions = ctx.standards().pairs.suggest(
                    &project.rules,
                    project.nets.iter().map(|n| (n.id, n.name.as_str())),
                );
            } else {
                card.suggestions.clear();
            }

            card.report = Some((
                engine.revision(),
                length::report_with(project, &engine.copper_graph()),
            ));
        }
        let inspector = kit::card::Inspector {
            header: crate::shell::Header::new("trace", "High speed", "Rules"),
            subject: egui::Id::unique("pcb-signals"),
            footer: true,
            issues: None,
        };
        let mut close = false;
        let mut lit = None;
        let (response, dismissed) =
            kit::card::closable_card(ui, &inspector, |ui, region| match region {
                kit::card::Region::Body => {
                    let (operation, net) = body(ui, project, &mut card, self.highlighted);
                    lit = net.or(lit);
                    operation
                }
                kit::card::Region::Footer => {
                    let mut operation = None;
                    kit::actions(ui, |ui| {
                        close = kit::primary(ui, "Done", true).clicked();
                        if let Some(pair) = card.pair
                            && ui_kit::button(ui, "Delete pair", Button::Enabled(true)).clicked()
                        {
                            refusal::mark(ui.ctx(), Origin::Command);
                            operation =
                                Some(Operation::Rules(RulesCommand::DeleteDiffPair { pair }));
                            card.pair = None;
                        }
                        if let Some(group) = card.group
                            && ui_kit::button(ui, "Delete group", Button::Enabled(true)).clicked()
                        {
                            refusal::mark(ui.ctx(), Origin::Command);
                            operation =
                                Some(Operation::Rules(RulesCommand::DeleteLengthGroup { group }));
                            card.group = None;
                        }
                    });
                    operation
                }
            });
        close |= dismissed;
        if let Some(net) = lit {
            self.net = Some(net);
            self.highlighted = Some(net);
        }
        if !close {
            self.signals = Some(card);
        }
        response
    }
}

/// Pairs, suggestions, groups and lengths. Returns an operation and a net
/// to light.
fn body(
    ui: &mut Ui,
    project: &Project,
    card: &mut SignalCard,
    highlighted: Option<Id>,
) -> (Option<Operation>, Option<Id>) {
    let mut operation = None;
    let mut lit = None;
    let rules = &project.rules;
    let report = card
        .report
        .as_ref()
        .map(|(_, r)| r.clone())
        .unwrap_or_default();
    kit::section(
        ui,
        "signal-pairs",
        "Differential pairs",
        true,
        Some(rules.diff_pairs.len()),
        |ui| {
            if rules.diff_pairs.is_empty() {
                kit::hint(
                    ui,
                    "No pairs: add one from the suggestions below",
                    "A pair routes its two nets together at the pair gap",
                );
            }
            kit::list_frame(
                ui,
                rules.diff_pairs.len(),
                rules.diff_pairs.len(),
                |ui, i| {
                    let Some(pair) = rules.diff_pairs.get(i) else {
                        return;
                    };
                    let row = report.pairs.iter().find(|r| r.pair == pair.id);
                    let secondary = format!(
                        "{} / {}{}",
                        project.net_name(pair.positive),
                        project.net_name(pair.negative),
                        row.map_or_else(String::new, |r| format!(" · skew {}", mm(r.skew)))
                    );
                    let issue = row
                        .is_some_and(|r| r.max_skew.is_some_and(|m| r.skew > m + 1e-6))
                        .then_some(kit::severity::Level::Warning);
                    let tree = kit::Row {
                        icon: "trace",
                        label: &pair.name,
                        secondary: &secondary,
                        selected: card.pair == Some(pair.id),
                        issue,
                        tip: "Select this pair and highlight its positive net",
                        ..Default::default()
                    };
                    if kit::tree_row(ui, ui.scope_id().with(("pair", pair.id)), &tree).clicked {
                        card.pair = Some(pair.id);
                        card.group = None;
                        lit = Some(pair.positive);
                    }
                },
            );
        },
    );
    if let Some(pair) = card.pair.and_then(|p| rules.diff_pair(p)) {
        let row = report.pairs.iter().find(|r| r.pair == pair.id);
        operation = pair_section(ui, project, pair, row).or(operation);
    }
    let suggested = &card.suggestions;
    if !suggested.is_empty() {
        kit::section(
            ui,
            "signal-suggest",
            "Suggested pairs",
            true,
            Some(suggested.len()),
            |ui| {
                let max = if card.suggestions_all {
                    suggested.len()
                } else {
                    kit::LIST_MAX_ROWS
                };
                let shown = kit::list_frame(ui, suggested.len(), max, |ui, i| {
                    let Some(s) = suggested.get(i) else {
                        return;
                    };
                    let text = format!("{} / {}", s.positive_name, s.negative_name);
                    let mut accepted = None;
                    if let Some(target) = &s.target {
                        kit::value_row(ui, &s.name, &text);
                        target_rows(ui, target);
                        kit::actions(ui, |ui| {
                            if ui_kit::button(ui, "Add pair only", Button::Small).clicked() {
                                accepted = Some(false);
                            }
                            if kit::primary(ui, "Add with target", true).clicked() {
                                accepted = Some(true);
                            }
                        });
                    } else if kit::row(ui, &s.name, |ui| kit::summary_row(ui, &text, Some("Add"))) {
                        accepted = Some(false);
                    }
                    if let Some(with_target) = accepted {
                        refusal::mark(ui.ctx(), Origin::Command);
                        operation = Some(Operation::Rules(RulesCommand::AddDiffPair {
                            pair: s.pair_spec(with_target),
                        }));
                    }
                });
                card.suggestions_all |= shown.show_all;
            },
        );
    }
    let groups = &rules.length_groups;
    kit::section(
        ui,
        "signal-groups",
        "Length groups",
        true,
        Some(groups.len()),
        |ui| {
            kit::list_frame(ui, groups.len(), groups.len(), |ui, i| {
                let Some(group) = groups.get(i) else {
                    return;
                };
                let row = report.groups.iter().find(|r| r.group == group.id);
                let secondary = row.map_or_else(String::new, |r| {
                    format!(
                        "{} ± {} · {} nets",
                        mm(r.target),
                        mm(r.tolerance),
                        r.members.len()
                    )
                });
                let tree = kit::Row {
                    icon: "dimension",
                    label: &group.name,
                    secondary: &secondary,
                    selected: card.group == Some(group.id),
                    issue: row.filter(|r| !r.ok).map(|_| kit::severity::Level::Warning),
                    tip: "Edit this length group",
                    ..Default::default()
                };
                if kit::tree_row(ui, ui.scope_id().with(("group", group.id)), &tree).clicked {
                    card.group = Some(group.id);
                    card.pair = None;
                }
            });
            kit::actions(ui, |ui| {
                let from = card
                    .pair
                    .map(|p| (vec![], vec![p]))
                    .or(highlighted.map(|n| (vec![n], vec![])));
                let label = if card.pair.is_some() {
                    "New group with the pair"
                } else {
                    "New group with the net"
                };
                if ui_kit::button(ui, label, Button::Enabled(from.is_some()))
                    .on_disabled_hover_text("Select a pair or highlight a net first")
                    .clicked()
                    && let Some((nets, pairs)) = from
                {
                    card.group = Some(LengthGroupId(rules.next_group));
                    refusal::mark(ui.ctx(), Origin::Command);
                    operation = Some(Operation::Rules(RulesCommand::AddLengthGroup {
                        group: LengthGroupSpec {
                            name: fresh_group(project),
                            nets,
                            pairs,
                            target_nm: None,
                            tolerance_nm: sparksmith_core::units::Nm::from_mm_f64_rounded(0.5)
                                .unwrap_or(sparksmith_core::units::Nm::ZERO),
                        },
                    }));
                }
            });
        },
    );
    if let Some(group) = card.group.and_then(|g| rules.length_group(g)).cloned() {
        operation = group_section(ui, project, card, &group, highlighted).or(operation);
    }
    kit::section(
        ui,
        "signal-lengths",
        "Lengths",
        true,
        Some(report.nets.len()),
        |ui| {
            let max = if card.nets_all {
                report.nets.len()
            } else {
                kit::LIST_MAX_ROWS
            };
            let shown = kit::list_frame(ui, report.nets.len(), max, |ui, i| {
                let Some(row) = report.nets.get(i) else {
                    return;
                };
                let mut secondary = mm(row.path.unwrap_or(row.length.total));
                if let (Some(target), Some(delta)) = (row.target, row.delta) {
                    secondary = format!("{secondary} · target {} ({:+.3})", mm(target), delta);
                }
                let tree = kit::Row {
                    icon: "trace",
                    label: &row.name,
                    secondary: &secondary,
                    issue: (row.ok == Some(false)).then_some(kit::severity::Level::Warning),
                    tip: "Highlight this net; lengths include via barrels",
                    ..Default::default()
                };
                if kit::tree_row(ui, ui.scope_id().with(("length", row.net)), &tree).clicked {
                    lit = Some(row.net);
                }
            });
            if shown.show_all {
                card.nets_all = true;
            }
        },
    );
    (operation, lit)
}

/// The same citation accompanies the proposal and the saved pair.
fn target_rows(ui: &mut Ui, target: &PairTarget) {
    kit::value_row(
        ui,
        &target.interface,
        &format!("{} Ω ± {} %", target.ohms, target.tolerance_pct),
    );
    kit::value_row(ui, "Source", &target.source);
    if kit::action_row(ui, "Open source", &target.url) {
        crate::online_library::open_in_browser(&target.url);
    }
}

/// The selected pair: what its lengths measure, each half's path (from-pin,
/// to-pin, length), the skew, the uncoupled length and its endpoints.
fn pair_section(
    ui: &mut Ui,
    project: &Project,
    pair: &DiffPair,
    row: Option<&PairRow>,
) -> Option<Operation> {
    let mut edited: Option<Option<PairEndpoints>> = None;
    kit::section(ui, ("signal-pair", pair.id), &pair.name, true, None, |ui| {
        if let Some(target) = &pair.target {
            target_rows(ui, target);
        }
        let Some(row) = row else {
            return;
        };
        kit::value_row(
            ui,
            "Measured",
            match row.measured {
                PairMeasured::Set => "Between the set endpoints",
                PairMeasured::Derived => "Between the farthest shared parts",
                PairMeasured::Copper => "Total copper: no pad-to-pad path yet",
            },
        );
        for (name, length, side) in [
            (project.net_name(pair.positive), row.positive, 0),
            (project.net_name(pair.negative), row.negative, 1),
        ] {
            let path = row.paths.as_ref().and_then(|p| p.get(side));
            let value = path.map_or_else(
                || mm(length),
                |p| {
                    let fill = if p.via_fill { " via fill" } else { "" };
                    format!("{} · {} to {}{fill}", mm(length), p.from, p.to)
                },
            );
            kit::value_row(ui, name, &value);
        }
        kit::value_row(ui, "Skew", &mm(row.skew));
        kit::value_row(ui, "Uncoupled", &mm(row.uncoupled));
        let options = |net: Id| -> Vec<(sparksmith_core::ids::Endpoint, String)> {
            path::net_pads(project, net)
        };
        let (plus, minus) = (options(pair.positive), options(pair.negative));
        let (Some(p0), Some(p1), Some(n0), Some(n1)) =
            (plus.first(), plus.last(), minus.first(), minus.last())
        else {
            return;
        };
        let mut ends = pair.endpoints;
        let mut set = ends.is_some();
        if kit::check_row(ui, "Set endpoints", &mut set) {
            edited = Some(set.then_some(PairEndpoints {
                positive: [p0.0, p1.0],
                negative: [n0.0, n1.0],
            }));
        }
        if let Some(chosen) = &mut ends {
            let [a, b] = &mut chosen.positive;
            let mut changed = kit::choice_row(ui, "+ from", a, &plus);
            changed |= kit::choice_row(ui, "+ to", b, &plus);
            let [c, d] = &mut chosen.negative;
            changed |= kit::choice_row(ui, "− from", c, &minus);
            changed |= kit::choice_row(ui, "− to", d, &minus);
            if changed {
                edited = Some(ends);
            }
        }
    });
    let endpoints = edited?;
    refusal::mark(ui.ctx(), Origin::Command);
    Some(Operation::Rules(RulesCommand::EditDiffPair {
        pair: DiffPair {
            endpoints,
            ..pair.clone()
        },
    }))
}

/// "Group 1", "Group 2", ….
fn fresh_group(project: &Project) -> String {
    let taken = |name: &str| {
        project
            .rules
            .length_groups
            .iter()
            .any(|g| g.name.eq_ignore_ascii_case(name))
    };
    (1..=project.rules.length_groups.len() + 1)
        .map(|n| format!("Group {n}"))
        .find(|n| !taken(n))
        .unwrap_or_else(|| "New group".into())
}

/// A number field that commits when it is left: returns the new value.
fn committed_number(
    ui: &mut Ui,
    card: &mut SignalCard,
    label: &str,
    current: f64,
    range: std::ops::RangeInclusive<f64>,
) -> Option<f64> {
    let id = ui.scope_id().with(("signal-number", label));
    let mut value = card.staged.get(&id).copied().unwrap_or(current);
    let input = kit::row(ui, label, |ui| {
        kit::number_input(ui, label, &mut value, "mm", range)
    });
    if let Some(message) = &input.invalid {
        kit::field_error(ui, &input.response, message, true);
    }
    if input.response.has_focus() {
        card.staged.insert(id, value);
        return None;
    }
    card.staged.remove(&id);
    ((value - current).abs() > 1e-12 && input.invalid.is_none()).then_some(value)
}

/// The selected group: target, tolerance and members.
fn group_section(
    ui: &mut Ui,
    project: &Project,
    card: &mut SignalCard,
    group: &LengthGroup,
    highlighted: Option<Id>,
) -> Option<Operation> {
    let mut edited: Option<LengthGroup> = None;
    kit::section(
        ui,
        ("signal-group", group.id),
        &group.name,
        true,
        None,
        |ui| {
            let mut matched = group.target_nm.is_none();
            if kit::check_row(ui, "Match longest", &mut matched) {
                let target = card
                    .report
                    .as_ref()
                    .and_then(|(_, r)| r.groups.iter().find(|g| g.group == group.id))
                    .map_or(0.0, |g| g.target);
                let target_nm = (!matched)
                    .then(|| sparksmith_core::units::Nm::from_mm_f64_rounded(target).ok())
                    .flatten();
                edited = Some(LengthGroup {
                    target_nm,
                    ..group.clone()
                });
            }
            if let Some(target_nm) = group.target_nm
                && let Some(value) =
                    committed_number(ui, card, "Target", target_nm.to_mm_f64(), 0.0..=10_000.0)
                && let Ok(nm) = sparksmith_core::units::Nm::from_mm_f64_rounded(value)
            {
                edited = Some(LengthGroup {
                    target_nm: Some(nm),
                    ..group.clone()
                });
            }
            if let Some(value) = committed_number(
                ui,
                card,
                "Tolerance",
                group.tolerance_nm.to_mm_f64(),
                0.0..=10_000.0,
            ) && let Ok(nm) = sparksmith_core::units::Nm::from_mm_f64_rounded(value)
            {
                edited = Some(LengthGroup {
                    tolerance_nm: nm,
                    ..group.clone()
                });
            }
            let rules = &project.rules;
            // Each member is one row: its name, whether it is a pair or a
            // net, and its remove icon.
            let pairs: Vec<_> = group
                .pairs
                .iter()
                .filter_map(|p| rules.diff_pair(*p))
                .collect();
            let column = kit::value_column(ui, ["Pair", "Net"]);
            let count = pairs.len() + group.nets.len();
            kit::list_frame(ui, count, count, |ui, index| {
                let (name, kind) = match pairs.get(index) {
                    Some(pair) => (pair.name.as_str(), "Pair"),
                    None => match group.nets.get(index - pairs.len()) {
                        Some(net) => (project.net_name(*net), "Net"),
                        None => return,
                    },
                };
                let parts = [name];
                let remove = format!("Remove {} {name} from the group", kind.to_lowercase());
                let mut row = kit::ItemRow::new(&parts, column);
                row.action = Some(kit::RowAction {
                    icon: "close",
                    label: &remove,
                    tip: "",
                });
                let (response, _) = kit::item_row(ui, &row, |ui| kit::value_text(ui, kind));
                if !response.action {
                    return;
                }
                edited = Some(match pairs.get(index) {
                    Some(pair) => LengthGroup {
                        pairs: group
                            .pairs
                            .iter()
                            .copied()
                            .filter(|p| *p != pair.id)
                            .collect(),
                        ..group.clone()
                    },
                    None => {
                        let net = group.nets.get(index - pairs.len()).copied();
                        LengthGroup {
                            nets: group
                                .nets
                                .iter()
                                .copied()
                                .filter(|n| Some(*n) != net)
                                .collect(),
                            ..group.clone()
                        }
                    }
                });
            });
            if let Some(net) = highlighted
                .filter(|n| !group.member_nets(rules).contains(n) && project.net(*n).is_some())
            {
                kit::actions(ui, |ui| {
                    let label = format!("Add {}", project.net_name(net));
                    if ui_kit::button(ui, &label, Button::Small).clicked() {
                        let mut nets = group.nets.clone();
                        nets.push(net);
                        edited = Some(LengthGroup {
                            nets,
                            ..group.clone()
                        });
                    }
                });
            }
        },
    );
    let group = edited?;
    refusal::mark(ui.ctx(), Origin::Command);
    Some(Operation::Rules(RulesCommand::EditLengthGroup { group }))
}

#[cfg(test)]
mod link_tests {
    use super::*;

    /// The pair target's "Open source" row hands its address to the app's
    /// one open-in-browser path, on the person's click and not before.
    #[test]
    fn the_signal_cards_source_link_reaches_the_browser_path() -> Result<(), String> {
        let target = PairTarget {
            interface: "USB 2.0".into(),
            ohms: 90.0,
            tolerance_pct: 15.0,
            source: "Example Standards Body, USB guide, section 4".into(),
            url: "https://standards.example.org/usb-guide".into(),
        };
        let ctx = egui::Context::default();
        ctx.enable_accesskit();
        let frame = |events: Vec<egui::Event>| {
            let input = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(400.0, 300.0),
                )),
                events,
                ..Default::default()
            };
            crate::test_frame::run(&ctx, input, |ui| target_rows(ui, &target))
        };
        frame(Vec::new());
        let out = frame(Vec::new());
        let open = out.platform_output.accesskit_update.and_then(|u| {
            u.nodes
                .iter()
                .find(|(_, n)| n.label().is_some_and(|l| l.contains("Open source")))
                .and_then(|(_, n)| n.bounds())
        });
        let bounds = open.ok_or("no Open source row in the tree")?;
        assert!(
            crate::online_library::opened().is_empty(),
            "nothing opens before the click"
        );
        let at = egui::pos2(
            ((bounds.x0 + bounds.x1) / 2.0) as f32,
            ((bounds.y0 + bounds.y1) / 2.0) as f32,
        );
        frame(vec![egui::Event::PointerMoved(at)]);
        for pressed in [true, false] {
            frame(vec![egui::Event::PointerButton {
                pos: at,
                button: egui::PointerButton::Primary,
                pressed,
                modifiers: egui::Modifiers::NONE,
            }]);
        }
        assert_eq!(
            crate::online_library::opened(),
            ["https://standards.example.org/usb-guide"]
        );
        Ok(())
    }
}
