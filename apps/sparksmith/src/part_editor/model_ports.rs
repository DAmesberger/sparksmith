//! The Component 3D tab's Mating Ports section: lists the package's
//! [`MatingPort`]s (interface summary, pitch/positions/gender/keying, contact
//! count) and lets the author add or remove ports through typed
//! [`PackageEdit::AddPort`] / [`PackageEdit::RemovePort`] commands.
use super::PartEditor;
use super::model_place;
use crate::kit;
use egui::{Align, Layout, RichText, Stroke, Ui, vec2};
use sparksmith_core::ids::DefinitionId;
use sparksmith_core::library::PackageDefinition;
use sparksmith_core::library::package_model::PackageEdit;
use sparksmith_core::library::port::{
    ContactSide, EntryOrientation, Keying, MatingPort, PortContact, PortFrame, PortGender,
    PortInterface, PortOrigin,
};
use sparksmith_core::units::Nm;
use sparksmith_core::{Engine, Operation};
use sparksmith_ui::theme::Tokens;
use sparksmith_ui::ui_kit::{self, Button};

impl PartEditor {
    /// The Mating Ports section of the 3D tab.
    pub(super) fn port_section(&mut self, ui: &mut Ui, _engine: &Engine) -> Option<Operation> {
        let set = self.draft.as_ref()?;
        let draft = set.ids.package;
        let package = set.package.clone();
        let mut operation = None;
        kit::summary_section(
            ui,
            "model-ports",
            "Mating ports",
            false,
            &summary(&package),
            |ui| {
                operation = port_section_body(ui, &package, draft);
            },
        );
        operation
    }
}

/// Responsive body of the Mating Ports section: two-line port cards with
/// right-aligned `Remove` buttons allocated first inside `ui.available_width()`,
/// plus wrapped action buttons so zero widgets overflow default Inspector width.
fn port_section_body(
    ui: &mut Ui,
    package: &PackageDefinition,
    draft: DefinitionId,
) -> Option<Operation> {
    let t = Tokens::get();
    let mut operation = None;
    if package.ports.is_empty() {
        kit::note(ui, "No mating ports declared on this package.");
    }
    for port in &package.ports {
        let card_width = ui.available_width().max(0.0);
        egui::Frame::NONE
            .fill(t.panel_header)
            .stroke(Stroke::new(1.0, t.border))
            .corner_radius(t.radius_sm)
            .inner_margin(egui::Margin::symmetric(t.space_8 as i8, t.space_6 as i8))
            .show(ui, |ui| {
                let inner_w = (card_width - 2.0 * t.space_8).max(0.0);
                ui.set_min_width(inner_w);
                ui.set_max_width(inner_w);
                // Line 1: Port title & semantic interface summary wrapped inside available width.
                ui.horizontal_wrapped(|ui| {
                    ui.spacing_mut().item_spacing.x = t.space_6;
                    ui.label(
                        RichText::new(&port.name)
                            .size(t.font_label)
                            .strong()
                            .color(t.form_ink),
                    );
                    ui.label(
                        RichText::new(interface_summary(port))
                            .size(t.font_small)
                            .color(t.form_dim),
                    );
                });
                ui.add_space(t.space_2);
                // Line 2: Allocate right-aligned `Remove` FIRST so it never clips off-screen,
                // and let compact metadata truncate cleanly in the remaining left width.
                ui.allocate_ui_with_layout(
                    vec2(inner_w, t.control_height),
                    Layout::right_to_left(Align::Center),
                    |ui| {
                        ui.push_id(&port.name, |ui| {
                            if ui_kit::button(ui, "Remove", Button::Small).clicked() {
                                operation = Some(model_place::edit(
                                    draft,
                                    vec![PackageEdit::RemovePort(port.name.clone())],
                                ));
                            }
                        });
                        ui.with_layout(Layout::left_to_right(Align::Center), |ui| {
                            let detail = port_detail(port);
                            let resp = kit::note_line(ui, &detail);
                            resp.on_hover_text(detail);
                        });
                    },
                );
            });
        ui.add_space(t.space_4);
    }
    ui.add_space(t.space_2);
    ui.horizontal_wrapped(|ui| {
        ui.spacing_mut().item_spacing = vec2(t.space_6, t.space_4);
        if let Some(port) = new_default_port(package, NewPortKind::PinHeader)
            && ui_kit::button(ui, "Add header port", Button::Small).clicked()
        {
            operation = Some(model_place::edit(draft, vec![PackageEdit::AddPort(port)]));
        }
        if let Some(port) = new_default_port(package, NewPortKind::FfcSlot)
            && ui_kit::button(ui, "Add FFC slot", Button::Small).clicked()
        {
            operation = Some(model_place::edit(draft, vec![PackageEdit::AddPort(port)]));
        }
        if let Some(port) = new_default_port(package, NewPortKind::StandoffMount)
            && ui_kit::button(ui, "Add mount port", Button::Small).clicked()
        {
            operation = Some(model_place::edit(draft, vec![PackageEdit::AddPort(port)]));
        }
    });
    kit::hint(
        ui,
        "Blue arrow = mating axis (+Z), red arrow = pin-1 index axis (+X)",
        "Mating ports define exact 3D connector/fastener frames, compatibility rules (pitch, gender, keying), and electrical pin contacts used by Multi-Board Assemblies.",
    );
    operation
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum NewPortKind {
    PinHeader,
    FfcSlot,
    StandoffMount,
}

/// The folded section's summary line: "None", or the ports' names.
fn summary(package: &PackageDefinition) -> String {
    if package.ports.is_empty() {
        return "None".into();
    }
    package
        .ports
        .iter()
        .map(|p| p.name.as_str())
        .collect::<Vec<_>>()
        .join(", ")
}

/// Concise semantic interface summary for one [`MatingPort`].
pub(super) fn interface_summary(port: &MatingPort) -> String {
    let n = |v: f64| kit::number_text(v);
    let gender = |g: PortGender| match g {
        PortGender::Male => "Male",
        PortGender::Female => "Female",
        PortGender::Hermaphroditic => "Hermaphroditic",
        PortGender::Neutral => "Neutral",
    };
    match &port.interface {
        PortInterface::FfcFpc {
            pitch_nm,
            positions,
            contact_side,
            entry,
            ..
        } => {
            let side = match contact_side {
                ContactSide::Top => "Top",
                ContactSide::Bottom => "Bottom",
                ContactSide::Dual => "Dual",
            };
            let ent = match entry {
                EntryOrientation::Horizontal => "Horiz",
                EntryOrientation::Vertical => "Vert",
            };
            format!(
                "FFC/FPC · {} mm · {positions}p · {side} · {ent}",
                n(pitch_nm.to_mm_f64())
            )
        }
        PortInterface::PinHeader {
            pitch_nm,
            rows,
            columns,
            gender: g,
            shrouded,
            ..
        } => {
            let shroud = if *shrouded { " · Shrouded" } else { "" };
            format!(
                "PinHeader · {} mm · {rows}×{columns} · {}{shroud}",
                n(pitch_nm.to_mm_f64()),
                gender(*g)
            )
        }
        PortInterface::Mezzanine {
            family,
            pitch_nm,
            positions,
            rows,
            gender: g,
            ..
        } => format!(
            "Mezzanine ({family}) · {} mm · {positions}p/{rows}r · {}",
            n(pitch_nm.to_mm_f64()),
            gender(*g)
        ),
        PortInterface::WireToBoard {
            family,
            pitch_nm,
            positions,
            gender: g,
            ..
        } => format!(
            "WireToBoard ({family}) · {} mm · {positions}p · {}",
            n(pitch_nm.to_mm_f64()),
            gender(*g)
        ),
        PortInterface::PanelIo {
            standard,
            gender: g,
        } => format!("Panel I/O ({standard}) · {}", gender(*g)),
        PortInterface::ThreadedFastener {
            thread,
            gender: g,
            standoff_height_nm,
            ..
        } => match standoff_height_nm {
            Some(h) => format!(
                "Threaded {thread} · {} · {} mm",
                gender(*g),
                n(h.to_mm_f64())
            ),
            None => format!("Threaded {thread} · {}", gender(*g)),
        },
        PortInterface::ClearanceHole {
            diameter_nm,
            plated,
            ..
        } => format!(
            "ClearanceHole · ⌀ {} mm · {}",
            n(diameter_nm.to_mm_f64()),
            if *plated { "Plated" } else { "NPTH" }
        ),
        PortInterface::AlignmentFeature {
            diameter_nm,
            gender: g,
        } => format!(
            "Alignment · ⌀ {} mm · {}",
            n(diameter_nm.to_mm_f64()),
            gender(*g)
        ),
        PortInterface::Custom {
            family, gender: g, ..
        } => {
            format!("Custom ({family}) · {}", gender(*g))
        }
    }
}

fn port_detail(port: &MatingPort) -> String {
    let keying = match &port.keying {
        Keying::Polarized => "Polarized",
        Keying::Symmetric180 => "Symmetric 180°",
        Keying::Discrete(_) => "Discrete keying",
        Keying::FreeRotation => "Free rotation",
    };
    let origin = match port.origin {
        PortOrigin::Authored => "authored",
        PortOrigin::Generator => "generated",
        PortOrigin::PartFile => "part file",
    };
    let contacts = if port.contacts.is_empty() {
        "mechanical".to_owned()
    } else if port.contacts.len() == 1 {
        "1 contact".to_owned()
    } else {
        format!("{} contacts", port.contacts.len())
    };
    format!("{keying} · {contacts} · {origin}")
}

/// Synthesize a sensible starting [`MatingPort`] anchored to `package.envelope()`
/// with a free unique name.
pub(super) fn new_default_port(
    package: &PackageDefinition,
    kind: NewPortKind,
) -> Option<MatingPort> {
    let [length, width, height] = package.envelope();
    if !(length > 0.0 && width > 0.0 && height > 0.0) {
        return None;
    }
    let base = match kind {
        NewPortKind::PinHeader => "mating",
        NewPortKind::FfcSlot => "ffc_slot",
        NewPortKind::StandoffMount => "top_mount",
    };
    let name = std::iter::once(base.to_owned())
        .chain((2..100).map(|k| format!("{base}_{k}")))
        .find(|n| package.port(n).is_none())?;
    let mm = |v: f64| Nm::from_mm_f64_rounded(v).ok();
    let count = (package.terminals.len() as u32).max(1);

    let (frame, interface, keying, engagement_nm, contacts) = match kind {
        NewPortKind::PinHeader => {
            let pitch = mm(2.54)?;
            let contacts: Vec<PortContact> = package
                .terminals
                .iter()
                .enumerate()
                .filter_map(|(idx, term)| {
                    let x = (idx as f64 - (count.saturating_sub(1) as f64) * 0.5) * 2.54;
                    Some(PortContact {
                        index: (idx + 1) as u32,
                        terminal: term.id,
                        position_nm: [mm(x)?, Nm::ZERO, mm(height)?],
                        contact_side: None,
                    })
                })
                .collect();
            (
                PortFrame {
                    origin_nm: [Nm::ZERO, Nm::ZERO, mm(height)?],
                    mating_axis: [0.0, 0.0, 1.0],
                    index_axis: [1.0, 0.0, 0.0],
                },
                PortInterface::PinHeader {
                    pitch_nm: pitch,
                    row_pitch_nm: None,
                    rows: 1,
                    columns: count,
                    gender: PortGender::Male,
                    shrouded: false,
                    post_length_nm: mm(height),
                },
                Keying::Symmetric180,
                mm(2.5)?,
                contacts,
            )
        }
        NewPortKind::FfcSlot => {
            let pitch = mm(0.5)?;
            let y_mouth = -width * 0.5;
            let z_slot = height * 0.5;
            let contacts: Vec<PortContact> = package
                .terminals
                .iter()
                .enumerate()
                .filter_map(|(idx, term)| {
                    let x = (idx as f64 - (count.saturating_sub(1) as f64) * 0.5) * 0.5;
                    Some(PortContact {
                        index: (idx + 1) as u32,
                        terminal: term.id,
                        position_nm: [mm(x)?, mm(y_mouth + 1.0)?, mm(z_slot)?],
                        contact_side: Some(ContactSide::Bottom),
                    })
                })
                .collect();
            (
                PortFrame {
                    origin_nm: [Nm::ZERO, mm(y_mouth)?, mm(z_slot)?],
                    mating_axis: [0.0, -1.0, 0.0],
                    index_axis: [1.0, 0.0, 0.0],
                },
                PortInterface::FfcFpc {
                    pitch_nm: pitch,
                    positions: count,
                    contact_side: ContactSide::Bottom,
                    cable_thickness_min_nm: mm(0.25)?,
                    cable_thickness_max_nm: mm(0.35)?,
                    entry: EntryOrientation::Horizontal,
                },
                Keying::Polarized,
                mm(2.0)?,
                contacts,
            )
        }
        NewPortKind::StandoffMount => (
            PortFrame {
                origin_nm: [Nm::ZERO, Nm::ZERO, mm(height)?],
                mating_axis: [0.0, 0.0, 1.0],
                index_axis: [1.0, 0.0, 0.0],
            },
            PortInterface::ThreadedFastener {
                thread: "M3".into(),
                gender: PortGender::Female,
                outer_diameter_nm: mm(3.0)?,
                standoff_height_nm: mm(height),
            },
            Keying::FreeRotation,
            Nm::ZERO,
            Vec::new(),
        ),
    };

    Some(MatingPort {
        name,
        frame,
        interface,
        keying,
        engagement_nm,
        keepout: None,
        contacts,
        external: false,
        origin: PortOrigin::Authored,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use sparksmith_core::ids::PackageTerminalId;
    use sparksmith_core::library::PackageTerminal;
    use sparksmith_core::library::package_model::edit_package;

    #[test]
    fn adding_and_removing_ports_uses_package_edit_and_picks_unique_names() -> Result<(), String> {
        let package = PackageDefinition {
            envelope_nm: [10.0, 5.0, 2.0].map(|v| Nm::from_mm_f64_rounded(v).unwrap_or(Nm::ZERO)),
            terminals: vec![
                PackageTerminal {
                    id: PackageTerminalId(1),
                    designation: "1".into(),
                },
                PackageTerminal {
                    id: PackageTerminalId(2),
                    designation: "2".into(),
                },
            ],
            ..PackageDefinition::default()
        };
        let first = new_default_port(&package, NewPortKind::FfcSlot).ok_or("first port")?;
        assert_eq!(first.name, "ffc_slot");
        assert_eq!(first.contacts.len(), 2);
        let edited =
            edit_package(&package, &[PackageEdit::AddPort(first)]).map_err(|e| e.to_string())?;
        assert_eq!(summary(&edited), "ffc_slot");
        assert!(interface_summary(&edited.ports[0]).contains("FFC/FPC"));

        let second = new_default_port(&edited, NewPortKind::FfcSlot).ok_or("second port")?;
        assert_eq!(second.name, "ffc_slot_2");

        let removed = edit_package(&edited, &[PackageEdit::RemovePort("ffc_slot".into())])
            .map_err(|e| e.to_string())?;
        assert_eq!(summary(&removed), "None");
        Ok(())
    }

    #[test]
    fn mating_ports_inspector_cards_and_actions_fit_without_horizontal_overflow()
    -> Result<(), String> {
        use crate::kit::text::tests::{Screen, painted};

        let mut package = PackageDefinition {
            envelope_nm: [13.5, 7.2, 2.0].map(|v| Nm::from_mm_f64_rounded(v).unwrap_or(Nm::ZERO)),
            terminals: (1..=10)
                .map(|i| PackageTerminal {
                    id: PackageTerminalId(i),
                    designation: i.to_string(),
                })
                .collect(),
            ..PackageDefinition::default()
        };
        let ffc = new_default_port(&package, NewPortKind::FfcSlot).ok_or("ffc port")?;
        let mount = new_default_port(&package, NewPortKind::StandoffMount).ok_or("mount port")?;
        package = edit_package(
            &package,
            &[PackageEdit::AddPort(ffc), PackageEdit::AddPort(mount)],
        )
        .map_err(|e| e.to_string())?;

        // Default Inspector column width (~250 logical px).
        let inspector_w = 250.0_f32;
        let screen = Screen::new(vec2(inspector_w, 600.0));
        let last_op = std::cell::RefCell::new(None);
        let mut draw = |ui: &mut Ui| {
            kit::form(ui, |ui| {
                ui.set_max_width(inspector_w - 16.0);
                if let Some(op) = port_section_body(ui, &package, DefinitionId(42)) {
                    *last_op.borrow_mut() = Some(op);
                }
            });
        };
        screen.run(vec![], &mut draw);
        let out = screen.run(vec![], &mut draw);
        let texts = painted(&out);

        let remove_rects: Vec<egui::Rect> = texts
            .iter()
            .filter(|(t, ..)| t == "Remove")
            .map(|(_, r, ..)| *r)
            .collect();
        assert_eq!(
            remove_rects.len(),
            2,
            "expected 2 Remove buttons (one per port): {texts:?}"
        );
        for rect in &remove_rects {
            assert!(
                rect.left() >= 0.0 && rect.right() <= inspector_w,
                "Remove button {rect:?} overflowed {inspector_w}px Inspector width"
            );
        }
        for label in ["Add header port", "Add FFC slot", "Add mount port"] {
            let rect = texts
                .iter()
                .find(|(t, ..)| t == label)
                .map(|(_, r, ..)| *r)
                .ok_or_else(|| format!("missing action button '{label}': {texts:?}"))?;
            assert!(
                rect.left() >= 0.0 && rect.right() <= inspector_w,
                "action button '{label}' ({rect:?}) overflowed {inspector_w}px Inspector width"
            );
        }

        // Clicking the first Remove button emits a RemovePort operation.
        let click_pos = remove_rects[0].center();
        screen.run(
            vec![
                egui::Event::PointerMoved(click_pos),
                egui::Event::PointerButton {
                    pos: click_pos,
                    button: egui::PointerButton::Primary,
                    pressed: true,
                    modifiers: egui::Modifiers::NONE,
                },
                egui::Event::PointerButton {
                    pos: click_pos,
                    button: egui::PointerButton::Primary,
                    pressed: false,
                    modifiers: egui::Modifiers::NONE,
                },
            ],
            &mut draw,
        );
        assert!(
            last_op.borrow().is_some(),
            "clicking Remove inside default Inspector width must emit PackageEdit::RemovePort"
        );
        Ok(())
    }
}
