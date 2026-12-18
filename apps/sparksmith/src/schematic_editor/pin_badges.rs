//! Optional voltage-domain, drive, and strapping micro-pill badges for
//! schematic pins (derived purely from typed core metadata).
//!
//! Surfaced in two places:
//! 1. Always on pin hover (concise readout beside the hovered pin).
//! 2. Optional schematic overlay toggle (`Pin badges`, default OFF so default
//!    schematics and PDFs stay clean).
use egui::{Color32, Painter, Pos2, Rect, Stroke, pos2, vec2};
use sparksmith_core::functions::{Drive, PinElectrical, SignalKind};
use sparksmith_core::instances;
use sparksmith_core::library::{ComponentDefinition, Terminal, TerminalClass};
use sparksmith_core::schematic::{PlacedPin, plain_rich_text};
use sparksmith_core::{ComponentInstance, Endpoint, Project, TerminalId};
use sparksmith_ui::theme::Tokens;
use sparksmith_ui::ui_kit::type_face;

/// Semantic category for a pin micro-pill, mapped to theme-aware WCAG-AA ink
/// and fill colours.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum BadgeKind {
    /// Voltage domain or tolerance (`1.8V`, `3.3V`, `5V`, `5V-TOL`).
    Voltage,
    /// Drive / electrical mode (`OD`, `OS`, `3-ST`).
    Drive,
    /// Output-enable control / governed (`OE`).
    Control,
    /// Boot/configuration strapping pin referenced by a strapping pin rule (`STRAP`).
    Warning,
    /// Reserved / non-electrical metadata (`RSVD`).
    Neutral,
}

/// One concise pin annotation badge derived from typed core metadata.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct PinBadge {
    pub label: String,
    pub kind: BadgeKind,
}

/// Complete hover readout for one schematic pin.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct PinHoverSummary {
    pub pin_name: String,
    pub active_function: Option<String>,
    pub badges: Vec<PinBadge>,
}

/// Format a positive millivolt quantity concisely (`1800 -> "1.8V"`, `3300 -> "3.3V"`,
/// `5000 -> "5V"`, `1250 -> "1.25V"`).
pub(crate) fn format_voltage_mv(mv: i64) -> String {
    let whole = mv / 1000;
    let rem = (mv % 1000).abs();
    if rem == 0 {
        format!("{whole}V")
    } else if rem % 100 == 0 {
        format!("{whole}.{}V", rem / 100)
    } else if rem % 10 == 0 {
        format!("{whole}.{:02}V", rem / 10)
    } else {
        format!("{whole}.{:03}V", rem)
    }
}

/// Derive a concise voltage-domain or tolerance badge from `PinElectrical`.
pub(crate) fn voltage_badge(elec: &PinElectrical, signal: SignalKind) -> Option<String> {
    match (elec.voltage_min_mv, elec.voltage_max_mv) {
        (Some(lo), Some(hi)) => {
            if hi <= 0 {
                return None;
            }
            if (4500..=5600).contains(&lo) && (4500..=5600).contains(&hi) {
                Some("5V".to_owned())
            } else if (2700..=3600).contains(&lo) && (2700..=3700).contains(&hi) {
                Some("3.3V".to_owned())
            } else if (1600..=1950).contains(&lo) && (1600..=2050).contains(&hi) {
                Some("1.8V".to_owned())
            } else if (2200..=2650).contains(&lo) && (2200..=2750).contains(&hi) {
                Some("2.5V".to_owned())
            } else if (1050..=1300).contains(&lo) && (1050..=1350).contains(&hi) {
                Some("1.2V".to_owned())
            } else if signal == SignalKind::Digital && (4800..=5600).contains(&hi) && lo <= 3600 {
                Some("5V-TOL".to_owned())
            } else if lo == hi || lo <= 0 {
                Some(format_voltage_mv(hi))
            } else {
                Some(format!(
                    "{}–{}",
                    format_voltage_mv(lo),
                    format_voltage_mv(hi)
                ))
            }
        }
        (None, Some(hi)) if hi > 0 => {
            if signal == SignalKind::Digital && (4800..=5600).contains(&hi) {
                Some("5V-TOL".to_owned())
            } else if (3000..=3650).contains(&hi) {
                Some("3.3V".to_owned())
            } else if (1650..=2000).contains(&hi) {
                Some("1.8V".to_owned())
            } else {
                Some(format_voltage_mv(hi))
            }
        }
        (Some(lo), None) if lo > 0 => Some(format_voltage_mv(lo)),
        _ => None,
    }
}

fn rule_mentions_terminal(source: &str, terminal: &Terminal) -> bool {
    let name = terminal.name.trim();
    if !name.is_empty() {
        let exact = format!("\"{name}\"");
        let dotted = format!("\"{name}.");
        if source.contains(&exact) || source.contains(&dotted) {
            return true;
        }
    }
    let id_exact = format!("\"#{}", terminal.id.0);
    if let Some(pos) = source.find(&id_exact) {
        let after = pos + id_exact.len();
        if matches!(source.as_bytes().get(after), Some(b'"' | b'.')) {
            return true;
        }
    }
    false
}

fn is_strapping_pin(component: &ComponentDefinition, terminal: &Terminal) -> bool {
    component.pin_rules.iter().any(|rule| {
        let is_strap_rule = rule.label.to_ascii_lowercase().contains("strap")
            || rule.script.source.to_ascii_lowercase().contains("strap");
        is_strap_rule && rule_mentions_terminal(&rule.script.source, terminal)
    })
}

/// Derive concise annotation badges for one terminal of `component`, using the
/// resolved `active_function` (if any) for drive/voltage/OE facts.
pub(crate) fn derive_pin_badges(
    component: &ComponentDefinition,
    terminal: &Terminal,
    active_function: Option<sparksmith_core::FunctionId>,
) -> Vec<PinBadge> {
    let mut badges = Vec::new();
    match &terminal.class {
        TerminalClass::Reserved => {
            badges.push(PinBadge {
                label: "RSVD".to_owned(),
                kind: BadgeKind::Neutral,
            });
            return badges;
        }
        TerminalClass::DeviceNc => return badges,
        TerminalClass::Electrical(tf) => {
            let func = active_function
                .and_then(|fid| tf.function(fid))
                .or_else(|| {
                    if tf.functions.len() == 1 {
                        tf.functions.first()
                    } else {
                        tf.design_default.and_then(|fid| tf.function(fid))
                    }
                });
            if let Some(f) = func {
                if let Some(elec) = &f.electrical
                    && let Some(v) = voltage_badge(elec, f.signal)
                {
                    badges.push(PinBadge {
                        label: v,
                        kind: BadgeKind::Voltage,
                    });
                }
                match f.drive {
                    Drive::OpenDrain => badges.push(PinBadge {
                        label: "OD".to_owned(),
                        kind: BadgeKind::Drive,
                    }),
                    Drive::OpenSource => badges.push(PinBadge {
                        label: "OS".to_owned(),
                        kind: BadgeKind::Drive,
                    }),
                    Drive::TriState => badges.push(PinBadge {
                        label: "3-ST".to_owned(),
                        kind: BadgeKind::Drive,
                    }),
                    Drive::None | Drive::PushPull | Drive::Unspecified => {}
                }
                let is_oe_control = component.terminals.iter().any(|other| {
                    other.functions().is_some_and(|otf| {
                        otf.functions
                            .iter()
                            .any(|of| of.output_enable.is_some_and(|oe| oe.control == terminal.id))
                    })
                });
                if f.output_enable.is_some() || is_oe_control {
                    badges.push(PinBadge {
                        label: "OE".to_owned(),
                        kind: BadgeKind::Control,
                    });
                }
            }
            if is_strapping_pin(component, terminal) {
                badges.push(PinBadge {
                    label: "STRAP".to_owned(),
                    kind: BadgeKind::Warning,
                });
            }
        }
    }
    badges
}

/// Derive badges and concise hover summary for a placed schematic pin.
pub(crate) fn pin_hover_summary(
    project: &Project,
    instance: &ComponentInstance,
    terminal_id: TerminalId,
) -> Option<PinHoverSummary> {
    let component = &project.library.component(instance.component)?.definition;
    let terminal = component.terminal(terminal_id)?;
    let resolved = instances::function_resolution(&project.library, instance).ok();
    let active = resolved.as_ref().and_then(|r| r.active(terminal_id));
    let badges = derive_pin_badges(component, terminal, active.map(|a| a.function));
    let active_function = active
        .map(|a| plain_rich_text(a.label.trim()))
        .filter(|lbl| {
            !lbl.is_empty() && !lbl.eq_ignore_ascii_case(&plain_rich_text(terminal.name.trim()))
        });
    Some(PinHoverSummary {
        pin_name: plain_rich_text(terminal.name.trim()),
        active_function,
        badges,
    })
}

fn badge_colors(kind: BadgeKind, t: &Tokens) -> (Color32, Color32, Color32) {
    // Returns (fill, border, ink) using theme-aware WCAG-AA tokens.
    let ink_and_border = match kind {
        BadgeKind::Voltage => (t.accent, t.accent),
        BadgeKind::Drive => (t.form_success, t.form_success),
        BadgeKind::Control => (t.text, t.border),
        BadgeKind::Warning => (t.warning, t.warning),
        BadgeKind::Neutral => (t.text_dim, t.border),
    };
    (
        t.panel.gamma_multiply(0.94),
        ink_and_border.1,
        ink_and_border.0,
    )
}

/// Paint a horizontal row of compact micro-pills starting at `origin`.
fn paint_pills_at(painter: &Painter, origin: Pos2, badges: &[PinBadge], t: &Tokens) {
    if badges.is_empty() {
        return;
    }
    let font = type_face::semibold(t.font_micro.max(8.5));
    let pad = vec2(3.5, 1.0);
    let gap = 3.0;
    let mut x = origin.x;
    for badge in badges {
        let (fill, border, ink) = badge_colors(badge.kind, t);
        let galley = painter.layout_no_wrap(badge.label.clone(), font.clone(), ink);
        let size = galley.size() + pad * 2.0;
        let rect = Rect::from_min_size(pos2(x, origin.y), size);
        painter.rect_filled(rect, t.radius_sm, fill);
        painter.rect_stroke(
            rect,
            t.radius_sm,
            Stroke::new(0.8, border.gamma_multiply(0.85)),
            egui::StrokeKind::Inside,
        );
        painter.galley(rect.min + pad, galley, ink);
        x += size.x + gap;
    }
}

/// Paint compact micro-pills beside a single placed schematic pin when the
/// `"Pin badges"` overlay is enabled.
pub(crate) fn paint_pin_overlay_badges(
    painter: &Painter,
    view: crate::symbol_view::View,
    pin: &PlacedPin,
    badges: &[PinBadge],
    t: &Tokens,
) {
    if badges.is_empty() || view.scale < 4.0 {
        return;
    }
    let end = view.screen(pin.end);
    let body = view.screen(pin.body_end);
    let mid = pos2((end.x + body.x) * 0.5, (end.y + body.y) * 0.5);
    let out = end - body;
    // Measure total strip width so left-pointing pins right-align neatly outward.
    let font = type_face::semibold(t.font_micro.max(8.5));
    let pad = vec2(3.5, 1.0);
    let gap = 3.0;
    let mut total_w = 0.0_f32;
    let mut max_h = 0.0_f32;
    for (i, badge) in badges.iter().enumerate() {
        let g = painter.layout_no_wrap(badge.label.clone(), font.clone(), t.text);
        let sz = g.size() + pad * 2.0;
        if i > 0 {
            total_w += gap;
        }
        total_w += sz.x;
        max_h = max_h.max(sz.y);
    }
    let origin = if out.x.abs() >= out.y.abs() {
        // Horizontal pin: place strip below the stub so it clears the pin number above.
        let y = mid.y + 4.0;
        let x = if out.x < 0.0 {
            end.x - total_w - 4.0
        } else {
            end.x + 4.0
        };
        pos2(x, y)
    } else {
        // Vertical pin: place strip to the right of the stub.
        let x = mid.x + 5.0;
        let y = if out.y < 0.0 {
            end.y - max_h - 4.0
        } else {
            end.y + 4.0
        };
        pos2(x, y)
    };
    paint_pills_at(painter, origin, badges, t);
}

/// Paint a crisp hover readout strip beside a hovered pin (always enabled on
/// pin hover, even when the `"Pin badges"` overlay toggle is OFF).
pub(crate) fn paint_pin_hover_badges(
    painter: &Painter,
    anchor: Pos2,
    project: &Project,
    endpoint: Endpoint,
    t: &Tokens,
) {
    let Some(instance) = project
        .instance(endpoint.instance)
        .or_else(|| project.drawing_instance(endpoint.instance))
    else {
        return;
    };
    let Some(summary) = pin_hover_summary(project, instance, endpoint.terminal) else {
        return;
    };
    if summary.badges.is_empty() && summary.active_function.is_none() {
        return;
    }
    let mut pills = Vec::with_capacity(summary.badges.len() + 1);
    let header = match &summary.active_function {
        Some(active) if !summary.pin_name.is_empty() => format!("{} · {active}", summary.pin_name),
        Some(active) => active.clone(),
        None => summary.pin_name.clone(),
    };
    if !header.is_empty() {
        pills.push(PinBadge {
            label: header,
            kind: BadgeKind::Control,
        });
    }
    pills.extend(summary.badges);
    // Place just below-right of the hovered pin stub so it stays clear of the
    // cursor and complements the hover card without obscuring the pin tip.
    paint_pills_at(painter, anchor + vec2(8.0, 10.0), &pills, t);
}

#[cfg(test)]
mod tests {
    use super::*;
    use sparksmith_core::functions::{
        Direction, EnablePolarity, Function, OutputEnable, PinRule, PinRuleScript,
        TerminalFunctions,
    };
    use sparksmith_core::{FunctionId, RuleId};

    fn make_fn(
        id: u32,
        label: &str,
        drive: Drive,
        signal: SignalKind,
        electrical: Option<PinElectrical>,
        output_enable: Option<OutputEnable>,
    ) -> Function {
        Function {
            id: FunctionId(id),
            label: label.to_owned(),
            direction: Direction::Bidirectional,
            signal,
            drive,
            resource_role: None,
            mux: None,
            mux_table: None,
            source: None,
            electrical,
            output_enable,
        }
    }

    #[test]
    fn voltage_badge_formats_standard_rails_and_5v_tolerant() {
        let elec = |lo, hi| PinElectrical {
            voltage_min_mv: lo,
            voltage_max_mv: hi,
            ..PinElectrical::default()
        };
        assert_eq!(
            voltage_badge(&elec(Some(1650), Some(1950)), SignalKind::Digital).as_deref(),
            Some("1.8V")
        );
        assert_eq!(
            voltage_badge(&elec(Some(3000), Some(3600)), SignalKind::Digital).as_deref(),
            Some("3.3V")
        );
        assert_eq!(
            voltage_badge(&elec(Some(4500), Some(5500)), SignalKind::Power).as_deref(),
            Some("5V")
        );
        assert_eq!(
            voltage_badge(&elec(Some(0), Some(5500)), SignalKind::Digital).as_deref(),
            Some("5V-TOL")
        );
        assert_eq!(
            voltage_badge(&elec(None, Some(5500)), SignalKind::Digital).as_deref(),
            Some("5V-TOL")
        );
        assert_eq!(
            voltage_badge(&elec(Some(1800), Some(3300)), SignalKind::Digital).as_deref(),
            Some("1.8V–3.3V")
        );
    }

    #[test]
    fn derive_pin_badges_emits_voltage_od_tristate_oe_rsvd_and_strap() {
        let comp = ComponentDefinition {
            terminals: vec![
                Terminal {
                    id: TerminalId(1),
                    name: "SDA".to_owned(),
                    class: TerminalClass::Electrical(TerminalFunctions {
                        functions: vec![make_fn(
                            10,
                            "i2c0_sda",
                            Drive::OpenDrain,
                            SignalKind::Digital,
                            Some(PinElectrical {
                                voltage_min_mv: Some(0),
                                voltage_max_mv: Some(5500),
                                ..PinElectrical::default()
                            }),
                            None,
                        )],
                        design_default: Some(FunctionId(10)),
                        gpio: None,
                        options: Vec::new(),
                    }),
                    note: None,
                },
                Terminal {
                    id: TerminalId(2),
                    name: "IO0".to_owned(),
                    class: TerminalClass::Electrical(TerminalFunctions {
                        functions: vec![make_fn(
                            20,
                            "data0",
                            Drive::TriState,
                            SignalKind::Digital,
                            Some(PinElectrical {
                                voltage_min_mv: Some(3000),
                                voltage_max_mv: Some(3600),
                                ..PinElectrical::default()
                            }),
                            Some(OutputEnable {
                                control: TerminalId(4),
                                polarity: EnablePolarity::ActiveLow,
                            }),
                        )],
                        design_default: Some(FunctionId(20)),
                        gpio: None,
                        options: Vec::new(),
                    }),
                    note: None,
                },
                Terminal {
                    id: TerminalId(3),
                    name: "RSVD0".to_owned(),
                    class: TerminalClass::Reserved,
                    note: None,
                },
                Terminal {
                    id: TerminalId(4),
                    name: "~{OE}".to_owned(),
                    class: TerminalClass::Electrical(TerminalFunctions {
                        functions: vec![make_fn(
                            40,
                            "~{OE}",
                            Drive::None,
                            SignalKind::Digital,
                            None,
                            None,
                        )],
                        design_default: Some(FunctionId(40)),
                        gpio: None,
                        options: Vec::new(),
                    }),
                    note: None,
                },
            ],
            pin_rules: vec![PinRule {
                id: RuleId(1),
                label: "boot_strapping".to_owned(),
                script: PinRuleScript {
                    source: r#"if active("IO0.data0") { warn("Boot strapping pin", ["IO0"]) } else { ok() }"#
                        .to_owned(),
                },
                source: None,
            }],
            ..ComponentDefinition::default()
        };

        let labels = |tid: TerminalId| -> Vec<String> {
            let term = comp.terminal(tid);
            term.map(|t| {
                derive_pin_badges(&comp, t, None)
                    .into_iter()
                    .map(|b| b.label)
                    .collect()
            })
            .unwrap_or_default()
        };

        assert_eq!(labels(TerminalId(1)), vec!["5V-TOL", "OD"]);
        assert_eq!(labels(TerminalId(2)), vec!["3.3V", "3-ST", "OE", "STRAP"]);
        assert_eq!(labels(TerminalId(3)), vec!["RSVD"]);
        assert_eq!(labels(TerminalId(4)), vec!["OE"]);
    }

    #[test]
    fn pin_badges_overlay_defaults_off_and_toggles_via_ribbon() {
        let engine = sparksmith_core::Engine::default();
        let mut editor = super::super::SchematicEditor::default();
        assert!(
            !editor.show_pin_badges,
            "pin badges overlay must default OFF"
        );
        let ribbon = editor.ribbon(&engine);
        let button = ribbon
            .groups
            .iter()
            .flat_map(|g| &g.tools)
            .find(|t| t.id == "pin-badges");
        assert!(button.is_some_and(|b| !b.selected));
        assert!(editor.on_tool("pin-badges", &engine).is_none());
        assert!(editor.show_pin_badges);
        let ribbon_on = editor.ribbon(&engine);
        let button_on = ribbon_on
            .groups
            .iter()
            .flat_map(|g| &g.tools)
            .find(|t| t.id == "pin-badges");
        assert!(button_on.is_some_and(|b| b.selected));
    }
}
