//! The Fill card of the selected fill: name, net, layer, region (the
//! board outline or drawn), priority and lock; its copper's state;
//! clearance and minimum width, pad and via connection styles, thermal reliefs, solid or hatched copper and island
//! removal, each following the design rules unless set here. Refill and
//! Delete fill are in the footer (docs/sidebar-ia.md, "Properties card by
//! subject"). Edits commit live as one `fill.edit` each: a choice or check
//! at once, typed text once no field has focus.
use super::{PcbEditor, copper_options, fill_paint::FillDisplay};
use crate::kit;
use crate::refusal::{self, Origin};
use egui::Ui;
use sparksmith_core::layout::fill::{FillCommand, RefillTarget};
use sparksmith_core::model::fill::{FillRegion, Hatch, IslandRemoval};
use sparksmith_core::rules::{PadConnection, ThermalRelief};
use sparksmith_core::{Fill, Id, Operation, Project};
use sparksmith_ui::ui_kit::{self, Button};

/// Why a locked fill's fields, Refill and Delete are disabled.
const LOCKED: &str = "Unlock the fill to change it";
/// Lengths a fill setting takes, mm.
const MM_RANGE: std::ops::RangeInclusive<f64> = 0.0..=10.0;
/// Hatch line widths and gaps, mm (above zero).
const HATCH_RANGE: std::ops::RangeInclusive<f64> = 0.01..=10.0;
const ANGLE_RANGE: std::ops::RangeInclusive<f64> = -360.0..=360.0;
const PRIORITY_RANGE: std::ops::RangeInclusive<f64> = 0.0..=1000.0;
const SPOKES_RANGE: std::ops::RangeInclusive<f64> = 1.0..=8.0;
const AREA_RANGE: std::ops::RangeInclusive<f64> = 0.0..=10_000.0;

/// The fill being edited in the card and the definition last sent.
pub(super) struct FillDraft {
    /// The document and the fill; its definition as stored (no copper).
    key: ((u64, u64), Id),
    stored: Fill,
    fill: Fill,
    sent: Option<Fill>,
}

fn mm(v: f64) -> String {
    format!("{} mm", kit::number_text(v))
}

fn connection_name(c: PadConnection) -> &'static str {
    match c {
        PadConnection::Solid => "Solid",
        PadConnection::Thermal => "Thermal relief",
        PadConnection::None => "Not connected",
    }
}

/// A setting that follows the rules (`None`) or is set here.
fn rule_or_own(ui: &mut Ui, label: &str, own: &mut bool, rule: &str) -> bool {
    let options = [
        (false, format!("Rules · {rule}")),
        (true, "Set here".to_owned()),
    ];
    kit::choice_row(ui, label, own, &options)
}

impl PcbEditor {
    /// FILL, RULES, CONNECTIONS, STYLE and ISLANDS of `fill`.
    pub(super) fn fill_section(
        &mut self,
        ui: &mut Ui,
        project: &Project,
        content: (u64, u64),
        fill: &Fill,
    ) -> Option<Operation> {
        // The definition only: the copper is computed, and stored whenever it
        // is ready. What is being typed stays while what it shows does.
        let key = (content, fill.id);
        let stored = Fill {
            computed: None,
            ..fill.clone()
        };
        let typing = ui.memory(|m| m.focused()).is_some();
        let kept = |d: &FillDraft| {
            d.key.1 == fill.id && d.stored == stored && (d.key.0 == content || typing)
        };
        if self.fill_card.as_ref().is_none_or(|d| !kept(d)) {
            self.fill_card = Some(FillDraft {
                key,
                fill: stored.clone(),
                stored: stored.clone(),
                sent: None,
            });
        }
        let draft = self.fill_card.as_mut()?;
        draft.key = key;
        let mut d = draft.fill.clone();
        let locked = fill.locked;
        let rules = project.rules.effective().fill;
        // What a setting that follows the rules takes; without a profile
        // the rules have no value to show.
        let profiled = project.rules.profile.is_some();
        let rule = |text: String| {
            if profiled {
                text
            } else {
                "no fab profile".to_owned()
            }
        };
        kit::section(ui, "pcb-fill", "Fill", true, None, |ui| {
            ui.add_enabled_ui(!locked, |ui| {
                kit::text_row(ui, "Name", &mut d.name);
                let nets = super::net_options(project, "No net");
                kit::choice_row(ui, "Net", &mut d.net, &nets);
                let layers = copper_options(&project.stackup.layers());
                kit::choice_row(ui, "Layer", &mut d.layer, &layers);
                let regions = [
                    (FillRegion::Board, "Board outline".to_owned()),
                    (FillRegion::Drawn, "Drawn".to_owned()),
                ];
                kit::choice_row(ui, "Region", &mut d.region, &regions);
                let mut priority = f64::from(d.priority);
                kit::number_row(ui, "Priority", &mut priority, "", PRIORITY_RANGE);
                d.priority = priority.round().clamp(0.0, 1000.0) as u32;
            })
            .response
            .on_disabled_hover_text(LOCKED);
            kit::value_row(ui, "Copper", &self.fill_state(profiled, fill));
            kit::check_row(ui, "Locked", &mut d.locked);
        });
        ui.add_enabled_ui(!locked, |ui| {
            kit::section(ui, "pcb-fill-rules", "Clearance", true, None, |ui| {
                let s = &mut d.settings;
                let mut own = s.clearance_nm.is_some();
                rule_or_own(
                    ui,
                    "Clearance",
                    &mut own,
                    &rule(mm(rules.clearance_nm.to_mm_f64())),
                );
                s.clearance_nm = own.then(|| s.clearance_nm.unwrap_or(rules.clearance_nm));
                if let Some(v) = &mut s.clearance_nm {
                    let mut mv = v.to_mm_f64();
                    if kit::number_row(ui, "Gap", &mut mv, "mm", MM_RANGE)
                        && let Ok(nm) = sparksmith_core::units::Nm::from_mm_f64_rounded(mv)
                    {
                        *v = nm;
                    }
                }
                let mut own = s.width_min_nm.is_some();
                rule_or_own(
                    ui,
                    "Min width",
                    &mut own,
                    &rule(mm(rules.width_min_nm.to_mm_f64())),
                );
                s.width_min_nm = own.then(|| s.width_min_nm.unwrap_or(rules.width_min_nm));
                if let Some(v) = &mut s.width_min_nm {
                    let mut mv = v.to_mm_f64();
                    if kit::number_row(ui, "Width", &mut mv, "mm", MM_RANGE)
                        && let Ok(nm) = sparksmith_core::units::Nm::from_mm_f64_rounded(mv)
                    {
                        *v = nm;
                    }
                }
            });
            kit::section(ui, "pcb-fill-connect", "Connections", true, None, |ui| {
                let options: Vec<(Option<PadConnection>, String)> = std::iter::once((
                    None,
                    format!(
                        "Rules · {}",
                        rule(connection_name(rules.connection).to_owned())
                    ),
                ))
                .chain(
                    [
                        PadConnection::Thermal,
                        PadConnection::Solid,
                        PadConnection::None,
                    ]
                    .map(|c| (Some(c), connection_name(c).to_owned())),
                )
                .collect();
                let c = &mut d.settings.connections;
                kit::choice_row(ui, "SMD pads", &mut c.smd, &options);
                kit::choice_row(ui, "Through-hole", &mut c.through_hole, &options);
                kit::choice_row(ui, "Vias", &mut c.via, &options);
                let s = &mut d.settings;
                let mut own = s.thermal.is_some();
                let thermal = rule(format!(
                    "{} × {}",
                    rules.thermal.spoke_count,
                    mm(rules.thermal.spoke_width_mm())
                ));
                rule_or_own(ui, "Thermals", &mut own, &thermal);
                s.thermal = own.then(|| s.thermal.unwrap_or(rules.thermal));
                if let Some(t) = &mut s.thermal {
                    thermal_rows(ui, t);
                }
            });
            kit::section(ui, "pcb-fill-style", "Style", true, None, |ui| {
                let s = &mut d.settings;
                let mut hatched = s.hatch.is_some();
                let options = [(false, "Solid".to_owned()), (true, "Hatched".to_owned())];
                kit::choice_row(ui, "Copper", &mut hatched, &options);
                s.hatch = hatched.then(|| {
                    s.hatch.unwrap_or(Hatch {
                        width_nm: sparksmith_core::units::Nm::from_mm_f64_rounded(0.25)
                            .unwrap_or(sparksmith_core::units::Nm::ZERO),
                        gap_nm: sparksmith_core::units::Nm::from_mm_f64_rounded(0.5)
                            .unwrap_or(sparksmith_core::units::Nm::ZERO),
                        angle_mdeg: sparksmith_core::units::Angle::from_degrees_f64_rounded(45.0)
                            .unwrap_or(sparksmith_core::units::Angle::ZERO),
                    })
                });
                if let Some(h) = &mut s.hatch {
                    let mut w = h.width_mm();
                    if kit::number_row(ui, "Line width", &mut w, "mm", HATCH_RANGE)
                        && let Ok(nm) = sparksmith_core::units::Nm::from_mm_f64_rounded(w)
                    {
                        h.width_nm = nm;
                    }
                    let mut g = h.gap_mm();
                    if kit::number_row(ui, "Opening", &mut g, "mm", HATCH_RANGE)
                        && let Ok(nm) = sparksmith_core::units::Nm::from_mm_f64_rounded(g)
                    {
                        h.gap_nm = nm;
                    }
                    let mut a = h.angle_deg();
                    if kit::number_row(ui, "Angle", &mut a, "°", ANGLE_RANGE)
                        && let Ok(ang) = sparksmith_core::units::Angle::from_degrees_f64_rounded(a)
                    {
                        h.angle_mdeg = ang;
                    }
                }
                island_rows(ui, &mut s.islands, rules.island_area_min_um2);
            });
        })
        .response
        .on_disabled_hover_text(LOCKED);
        let draft = self.fill_card.as_mut()?;
        draft.fill = d;
        let typing = ui.memory(|m| m.focused()).is_some();
        if draft.fill == stored || typing || draft.sent.as_ref() == Some(&draft.fill) {
            return None;
        }
        draft.sent = Some(draft.fill.clone());
        refusal::mark(ui.ctx(), Origin::Command);
        Some(Operation::Fill(FillCommand::Edit {
            fill: Box::new(draft.fill.clone()),
        }))
    }

    /// "3 regions", "3 regions · 1 island removed", "Out of date" or "Not
    /// filled": what the fill's copper is.
    pub(super) fn fill_state(&self, profiled: bool, fill: &Fill) -> String {
        match &fill.computed {
            None if !profiled => "Not filled · choose a fab profile (Board › Rules)".to_owned(),
            Some(_) if !profiled && self.stale_fills.contains(&fill.id) => {
                "Out of date · choose a fab profile (Board › Rules)".to_owned()
            }
            None => "Not filled · Refill computes it".to_owned(),
            Some(_) if self.stale_fills.contains(&fill.id) => {
                "Out of date · Refill updates it".to_owned()
            }
            Some(c) => {
                let regions = match c.regions.len() {
                    1 => "1 region".to_owned(),
                    n => format!("{n} regions"),
                };
                match c.removed_islands {
                    0 => regions,
                    1 => format!("{regions} · 1 island removed"),
                    n => format!("{regions} · {n} islands removed"),
                }
            }
        }
    }

    /// The view popover's Fills row: solid, hatched or outlines only.
    pub(super) fn fill_view_row(&mut self, ui: &mut Ui) {
        kit::choice_row(ui, "Fills", &mut self.fill_display, &FillDisplay::options());
    }
}

fn thermal_rows(ui: &mut Ui, t: &mut ThermalRelief) {
    let mut spoke_w = t.spoke_width_mm();
    if kit::number_row(ui, "Spoke width", &mut spoke_w, "mm", MM_RANGE)
        && let Ok(nm) = sparksmith_core::units::Nm::from_mm_f64_rounded(spoke_w)
    {
        t.spoke_width_nm = nm;
    }
    let mut gap = t.gap_nm.to_mm_f64();
    if kit::number_row(ui, "Relief gap", &mut gap, "mm", MM_RANGE)
        && let Ok(nm) = sparksmith_core::units::Nm::from_mm_f64_rounded(gap)
    {
        t.gap_nm = nm;
    }
    let mut count = f64::from(t.spoke_count);
    kit::number_row(ui, "Spokes", &mut count, "", SPOKES_RANGE);
    t.spoke_count = count.round().clamp(1.0, 8.0) as u32;
    let mut angle = t.angle_deg();
    if kit::number_row(ui, "Spoke angle", &mut angle, "°", ANGLE_RANGE)
        && let Ok(ang) = sparksmith_core::units::Angle::from_degrees_f64_rounded(angle)
    {
        t.angle_mdeg = ang;
    }
}

fn island_rows(ui: &mut Ui, islands: &mut IslandRemoval, rule_area_um2: u64) {
    #[derive(Clone, Copy, PartialEq)]
    enum Kind {
        Never,
        Unconnected,
        Below,
    }
    let mut kind = match islands {
        IslandRemoval::Never => Kind::Never,
        IslandRemoval::Unconnected => Kind::Unconnected,
        IslandRemoval::BelowArea(_) => Kind::Below,
    };
    let options = [
        (Kind::Unconnected, "Unconnected".to_owned()),
        (Kind::Below, "Unconnected and small".to_owned()),
        (Kind::Never, "Keep all".to_owned()),
    ];
    kit::choice_row(ui, "Remove islands", &mut kind, &options);
    *islands = match (kind, *islands) {
        (Kind::Never, _) => IslandRemoval::Never,
        (Kind::Unconnected, _) => IslandRemoval::Unconnected,
        (Kind::Below, IslandRemoval::BelowArea(a)) => IslandRemoval::BelowArea(a),
        (Kind::Below, _) => IslandRemoval::BelowArea(rule_area_um2.max(1_000_000)),
    };
    if let IslandRemoval::BelowArea(area_um2) = islands {
        let mut area_mm2 = (*area_um2 as f64) / 1_000_000.0;
        if kit::number_row(ui, "Below", &mut area_mm2, "mm²", AREA_RANGE) {
            *area_um2 = (area_mm2.max(0.0) * 1_000_000.0).round() as u64;
        }
    }
}

/// The fill footer: Refill (its copper now) and Delete fill, both
/// disabled while the fill is locked.
pub(super) fn fill_footer(ui: &mut Ui, fill: &Fill) -> Option<Operation> {
    let enabled = !fill.locked;
    let refill = ui_kit::button(ui, "Refill", Button::Enabled(enabled))
        .on_hover_text("Compute this fill's copper from the board as it is now")
        .on_disabled_hover_text(LOCKED)
        .clicked();
    let delete = ui_kit::button(ui, "Delete fill", Button::Enabled(enabled))
        .on_disabled_hover_text(LOCKED)
        .clicked();
    if !enabled {
        return None;
    }
    if refill {
        refusal::mark(ui.ctx(), Origin::Command);
        return Some(Operation::Fill(FillCommand::Refill {
            target: RefillTarget::One(fill.id),
        }));
    }
    delete.then_some(Operation::Fill(FillCommand::Delete { id: fill.id }))
}

#[cfg(test)]
impl FillDraft {
    /// Stage a priority as typing it would.
    pub(super) fn set_priority(&mut self, priority: u32) {
        self.fill.priority = priority;
    }
}
