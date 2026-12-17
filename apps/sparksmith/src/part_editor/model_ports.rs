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
    PortInterface, PortKeepout, PortOrigin,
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

/// Transient UI editing draft for one [`MatingPort`] inside the Inspector,
/// stored in egui per-context memory so editing never mutates the package
/// until the author clicks `Apply`.
#[derive(Clone, Debug)]
struct PortEditDraft {
    original_name: String,
    name: String,
    origin_mm: [f64; 3],
    mating_axis: [f64; 3],
    gender: PortGender,
    family_or_standard: String,
    pitch_mm: f64,
    positions: u32,
    rows: u32,
    external: bool,
    has_keepout: bool,
    keepout_w_mm: f64,
    keepout_h_mm: f64,
    keepout_reach_mm: f64,
    error: Option<String>,
}

impl Default for PortEditDraft {
    fn default() -> Self {
        Self {
            original_name: String::new(),
            name: String::new(),
            origin_mm: [0.0; 3],
            mating_axis: [0.0, 0.0, 1.0],
            gender: PortGender::Neutral,
            family_or_standard: String::new(),
            pitch_mm: 2.54,
            positions: 1,
            rows: 1,
            external: false,
            has_keepout: false,
            keepout_w_mm: 10.0,
            keepout_h_mm: 5.0,
            keepout_reach_mm: 12.0,
            error: None,
        }
    }
}

impl PortEditDraft {
    fn from_port(port: &MatingPort) -> Self {
        let origin_mm = port.frame.origin_mm();
        let (gender, family_or_standard, pitch_mm, positions, rows) = match &port.interface {
            PortInterface::PinHeader {
                pitch_nm,
                rows,
                columns,
                gender,
                ..
            } => (
                *gender,
                String::new(),
                pitch_nm.to_mm_f64(),
                *columns,
                *rows,
            ),
            PortInterface::FfcFpc {
                pitch_nm,
                positions,
                ..
            } => (
                PortGender::Female,
                String::new(),
                pitch_nm.to_mm_f64(),
                *positions,
                1,
            ),
            PortInterface::WireToBoard {
                family,
                pitch_nm,
                positions,
                gender,
                ..
            } => (*gender, family.clone(), pitch_nm.to_mm_f64(), *positions, 1),
            PortInterface::Mezzanine {
                family,
                pitch_nm,
                positions,
                rows,
                gender,
                ..
            } => (
                *gender,
                family.clone(),
                pitch_nm.to_mm_f64(),
                *positions,
                *rows,
            ),
            PortInterface::PanelIo { standard, gender } => (*gender, standard.clone(), 0.0, 0, 1),
            PortInterface::ThreadedFastener {
                thread,
                gender,
                outer_diameter_nm,
                ..
            } => (*gender, thread.clone(), outer_diameter_nm.to_mm_f64(), 1, 1),
            PortInterface::ClearanceHole { diameter_nm, .. } => (
                PortGender::Neutral,
                String::new(),
                diameter_nm.to_mm_f64(),
                1,
                1,
            ),
            PortInterface::AlignmentFeature {
                diameter_nm,
                gender,
            } => (*gender, String::new(), diameter_nm.to_mm_f64(), 1, 1),
            PortInterface::Custom { family, gender, .. } => (*gender, family.clone(), 0.0, 0, 1),
        };
        let (has_keepout, keepout_w_mm, keepout_h_mm, keepout_reach_mm) = match port.keepout {
            Some(k) => (
                true,
                k.aperture_nm[0].to_mm_f64(),
                k.aperture_nm[1].to_mm_f64(),
                k.reach_nm.to_mm_f64(),
            ),
            None => (false, 10.0, 5.0, 12.0),
        };
        Self {
            original_name: port.name.clone(),
            name: port.name.clone(),
            origin_mm,
            mating_axis: port.frame.mating_axis,
            gender,
            family_or_standard,
            pitch_mm,
            positions,
            rows,
            external: port.external,
            has_keepout,
            keepout_w_mm,
            keepout_h_mm,
            keepout_reach_mm,
            error: None,
        }
    }

    fn build_updated(&self, original: &MatingPort) -> Result<MatingPort, String> {
        let name = self.name.trim().to_owned();
        if name.is_empty() {
            return Err("Port name cannot be empty".into());
        }
        let mm = |v: f64, label: &str| -> Result<Nm, String> {
            if !v.is_finite() {
                return Err(format!("{label} must be finite"));
            }
            Nm::from_mm_f64_rounded(v).map_err(|e| format!("{label}: {e}"))
        };
        let origin_nm = [
            mm(self.origin_mm[0], "Origin X")?,
            mm(self.origin_mm[1], "Origin Y")?,
            mm(self.origin_mm[2], "Origin Z")?,
        ];
        let z = unit_axis(self.mating_axis)?;
        let index_axis = orthogonal_index_axis(z, original.frame.index_axis);
        let frame = PortFrame {
            origin_nm,
            mating_axis: z,
            index_axis,
        };

        let mut interface = original.interface.clone();
        match &mut interface {
            PortInterface::PinHeader {
                pitch_nm,
                rows,
                columns,
                gender,
                ..
            } => {
                *pitch_nm = mm(self.pitch_mm.max(0.1), "Pitch")?;
                *rows = self.rows.max(1);
                *columns = self.positions.max(1);
                *gender = self.gender;
            }
            PortInterface::FfcFpc {
                pitch_nm,
                positions,
                ..
            } => {
                *pitch_nm = mm(self.pitch_mm.max(0.1), "Pitch")?;
                *positions = self.positions.max(1);
            }
            PortInterface::WireToBoard {
                family,
                pitch_nm,
                positions,
                gender,
                ..
            } => {
                let fam = self.family_or_standard.trim();
                if fam.is_empty() {
                    return Err("Family name cannot be empty".into());
                }
                *family = fam.to_owned();
                *pitch_nm = mm(self.pitch_mm.max(0.1), "Pitch")?;
                *positions = self.positions.max(1);
                *gender = self.gender;
            }
            PortInterface::Mezzanine {
                family,
                pitch_nm,
                positions,
                rows,
                gender,
                ..
            } => {
                let fam = self.family_or_standard.trim();
                if fam.is_empty() {
                    return Err("Family name cannot be empty".into());
                }
                *family = fam.to_owned();
                *pitch_nm = mm(self.pitch_mm.max(0.1), "Pitch")?;
                *positions = self.positions.max(1);
                *rows = self.rows.max(1);
                *gender = self.gender;
            }
            PortInterface::PanelIo { standard, gender } => {
                let std_name = self.family_or_standard.trim();
                if std_name.is_empty() {
                    return Err("Panel I/O standard cannot be empty".into());
                }
                *standard = std_name.to_owned();
                *gender = self.gender;
            }
            PortInterface::ThreadedFastener {
                thread,
                gender,
                outer_diameter_nm,
                ..
            } => {
                let thr = self.family_or_standard.trim();
                if thr.is_empty() {
                    return Err("Thread designation cannot be empty".into());
                }
                *thread = thr.to_owned();
                *gender = self.gender;
                *outer_diameter_nm = mm(self.pitch_mm.max(0.5), "Diameter")?;
            }
            PortInterface::ClearanceHole { diameter_nm, .. } => {
                *diameter_nm = mm(self.pitch_mm.max(0.2), "Diameter")?;
            }
            PortInterface::AlignmentFeature {
                diameter_nm,
                gender,
            } => {
                *diameter_nm = mm(self.pitch_mm.max(0.2), "Diameter")?;
                *gender = self.gender;
            }
            PortInterface::Custom { family, gender, .. } => {
                let fam = self.family_or_standard.trim();
                if fam.is_empty() {
                    return Err("Custom family cannot be empty".into());
                }
                *family = fam.to_owned();
                *gender = self.gender;
            }
        }

        let keepout = if self.has_keepout {
            if self.keepout_w_mm <= 0.0 || self.keepout_h_mm <= 0.0 || self.keepout_reach_mm <= 0.0
            {
                return Err("Keepout width, height, and reach must be positive".into());
            }
            Some(PortKeepout {
                aperture_nm: [
                    mm(self.keepout_w_mm, "Keepout W")?,
                    mm(self.keepout_h_mm, "Keepout H")?,
                ],
                corner_radius_nm: original
                    .keepout
                    .map_or(Nm::ZERO, |k| k.corner_radius_nm)
                    .min(mm(
                        self.keepout_w_mm.min(self.keepout_h_mm) * 0.45,
                        "Keepout R",
                    )?),
                reach_nm: mm(self.keepout_reach_mm, "Keepout reach")?,
            })
        } else {
            None
        };

        Ok(MatingPort {
            name,
            frame,
            interface,
            keying: original.keying.clone(),
            engagement_nm: original.engagement_nm,
            keepout,
            contacts: original.contacts.clone(),
            external: self.external,
            origin: PortOrigin::Authored,
        })
    }
}

fn unit_axis(v: [f64; 3]) -> Result<[f64; 3], String> {
    if !v.iter().all(|c| c.is_finite()) {
        return Err("Mating axis must be finite".into());
    }
    let len = (v[0] * v[0] + v[1] * v[1] + v[2] * v[2]).sqrt();
    if len < 1e-6 {
        return Err("Mating axis cannot be zero".into());
    }
    Ok([v[0] / len, v[1] / len, v[2] / len])
}

fn orthogonal_index_axis(mating_axis: [f64; 3], preferred: [f64; 3]) -> [f64; 3] {
    let dot = preferred[0] * mating_axis[0]
        + preferred[1] * mating_axis[1]
        + preferred[2] * mating_axis[2];
    let proj = [
        preferred[0] - dot * mating_axis[0],
        preferred[1] - dot * mating_axis[1],
        preferred[2] - dot * mating_axis[2],
    ];
    if let Ok(u) = unit_axis(proj) {
        return u;
    }
    let fallback = if mating_axis[0].abs() < 0.9 {
        [1.0, 0.0, 0.0]
    } else {
        [0.0, 1.0, 0.0]
    };
    let d =
        fallback[0] * mating_axis[0] + fallback[1] * mating_axis[1] + fallback[2] * mating_axis[2];
    unit_axis([
        fallback[0] - d * mating_axis[0],
        fallback[1] - d * mating_axis[1],
        fallback[2] - d * mating_axis[2],
    ])
    .unwrap_or([1.0, 0.0, 0.0])
}

const AXIS_PRESETS: [(&str, [f64; 3]); 6] = [
    ("+Z", [0.0, 0.0, 1.0]),
    ("-Z", [0.0, 0.0, -1.0]),
    ("+X", [1.0, 0.0, 0.0]),
    ("-X", [-1.0, 0.0, 0.0]),
    ("+Y", [0.0, 1.0, 0.0]),
    ("-Y", [0.0, -1.0, 0.0]),
];

fn axis_matches(a: [f64; 3], b: [f64; 3]) -> bool {
    (a[0] - b[0]).abs() < 1e-3 && (a[1] - b[1]).abs() < 1e-3 && (a[2] - b[2]).abs() < 1e-3
}

/// Responsive body of the Mating Ports section: two-line port cards with
/// right-aligned `Edit` & `Remove` buttons allocated first inside
/// `ui.available_width()`, inline field editor (name, origin, mating axis,
/// gender, family/pitch/positions, keepout), and wrapped action buttons so
/// zero widgets overflow default Inspector width.
fn port_section_body(
    ui: &mut Ui,
    package: &PackageDefinition,
    draft: DefinitionId,
) -> Option<Operation> {
    let t = Tokens::get();
    let mut operation = None;
    let draft_key = egui::Id::unique(("part-editor-port-draft", draft));
    let mut active_draft: Option<PortEditDraft> =
        ui.ctx().data(|d| d.get_temp::<PortEditDraft>(draft_key));
    if active_draft
        .as_ref()
        .is_some_and(|d| package.port(&d.original_name).is_none())
    {
        active_draft = None;
    }

    if package.ports.is_empty() {
        kit::note(ui, "No mating ports declared on this package.");
    }
    for port in &package.ports {
        let is_editing = active_draft
            .as_ref()
            .is_some_and(|d| d.original_name == port.name);
        let card_width = ui.available_width().max(0.0);
        egui::Frame::NONE
            .fill(t.panel_header)
            .stroke(Stroke::new(
                1.0,
                if is_editing { t.accent } else { t.border },
            ))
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
                            .color(t.form_ink),
                    );
                    ui.label(
                        RichText::new(interface_summary(port))
                            .size(t.font_small)
                            .color(t.form_dim),
                    );
                });
                ui.add_space(t.space_2);
                // Line 2: Allocate right-aligned `Remove` & `Edit` FIRST so neither clips off-screen,
                // and let compact metadata truncate cleanly in the remaining left width.
                ui.allocate_ui_with_layout(
                    vec2(inner_w, t.control_height),
                    Layout::right_to_left(Align::Center),
                    |ui| {
                        ui.spacing_mut().item_spacing.x = t.space_4;
                        ui.push_id(&port.name, |ui| {
                            if ui_kit::button(ui, "Remove", Button::Small).clicked() {
                                if is_editing {
                                    active_draft = None;
                                }
                                operation = Some(model_place::edit(
                                    draft,
                                    vec![PackageEdit::RemovePort(port.name.clone())],
                                ));
                            }
                            let edit_style = if is_editing {
                                Button::SmallSelected
                            } else {
                                Button::Small
                            };
                            if ui_kit::button(ui, "Edit", edit_style).clicked() {
                                if is_editing {
                                    active_draft = None;
                                } else {
                                    active_draft = Some(PortEditDraft::from_port(port));
                                }
                            }
                        });
                        ui.with_layout(Layout::left_to_right(Align::Center), |ui| {
                            let detail = port_detail(port);
                            let resp = kit::note_line(ui, &detail);
                            resp.on_hover_text(detail);
                        });
                    },
                );

                // Inline editable form inside `inner_w` (zero horizontal overflow).
                if is_editing && let Some(ed) = active_draft.as_mut() {
                    ui.add_space(t.space_6);
                    let mut close_editor = false;
                    let apply_op = render_port_inline_editor(
                        ui,
                        port,
                        package,
                        draft,
                        ed,
                        inner_w,
                        &mut close_editor,
                    );
                    if let Some(op) = apply_op {
                        operation = Some(op);
                        close_editor = true;
                    }
                    if close_editor {
                        active_draft = None;
                    }
                }
            });
        ui.add_space(t.space_4);
    }
    ui.ctx().data_mut(|d| {
        if let Some(ed) = active_draft {
            d.insert_temp(draft_key, ed);
        } else {
            d.remove_temp::<PortEditDraft>(draft_key);
        }
    });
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

fn render_port_inline_editor(
    ui: &mut Ui,
    port: &MatingPort,
    package: &PackageDefinition,
    draft: DefinitionId,
    ed: &mut PortEditDraft,
    inner_w: f32,
    close_editor: &mut bool,
) -> Option<Operation> {
    let t = Tokens::get();
    let field_w = (inner_w - 4.0).max(80.0);
    let triple_w = ((inner_w - 2.0 * t.space_4) / 3.0).max(36.0);
    let mut op = None;
    let form_id = ed.original_name.clone();

    ui.push_id(("port-edit-form", form_id), |ui| {
        ui.label(RichText::new("Name").size(t.font_small).color(t.form_dim));
        ui.add_sized(
            vec2(field_w, t.control_height),
            egui::TextEdit::singleline(&mut ed.name),
        );

        ui.add_space(t.space_4);
        ui.label(
            RichText::new("Origin (X, Y, Z mm)")
                .size(t.font_small)
                .color(t.form_dim),
        );
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = t.space_4;
            for (idx, id) in [(0, "ox"), (1, "oy"), (2, "oz")] {
                ui.allocate_ui_with_layout(
                    vec2(triple_w, t.control_height),
                    Layout::left_to_right(Align::Center),
                    |ui| {
                        let _ = kit::number_field(
                            ui,
                            id,
                            &mut ed.origin_mm[idx],
                            "mm",
                            -1000.0..=1000.0,
                        );
                    },
                );
            }
        });

        ui.add_space(t.space_4);
        ui.label(
            RichText::new("Mating axis (+Z)")
                .size(t.font_small)
                .color(t.form_dim),
        );
        ui.horizontal_wrapped(|ui| {
            ui.spacing_mut().item_spacing = vec2(t.space_4, t.space_2);
            for (label, axis) in AXIS_PRESETS {
                let selected = axis_matches(ed.mating_axis, axis);
                let style = if selected {
                    Button::SmallSelected
                } else {
                    Button::Small
                };
                if ui_kit::button(ui, label, style).clicked() {
                    ed.mating_axis = axis;
                }
            }
        });

        // Gender selector for gendered interfaces.
        if !matches!(
            port.interface,
            PortInterface::FfcFpc { .. } | PortInterface::ClearanceHole { .. }
        ) {
            ui.add_space(t.space_4);
            ui.label(RichText::new("Gender").size(t.font_small).color(t.form_dim));
            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().item_spacing = vec2(t.space_4, t.space_2);
                for (g, label) in [
                    (PortGender::Male, "Male"),
                    (PortGender::Female, "Female"),
                    (PortGender::Hermaphroditic, "Herm"),
                    (PortGender::Neutral, "Neutral"),
                ] {
                    let style = if ed.gender == g {
                        Button::SmallSelected
                    } else {
                        Button::Small
                    };
                    if ui_kit::button(ui, label, style).clicked() {
                        ed.gender = g;
                    }
                }
            });
        }

        // Interface-specific Family / Standard / Pitch / Positions fields.
        match &port.interface {
            PortInterface::WireToBoard { .. }
            | PortInterface::Mezzanine { .. }
            | PortInterface::PanelIo { .. }
            | PortInterface::ThreadedFastener { .. }
            | PortInterface::Custom { .. } => {
                ui.add_space(t.space_4);
                let caption = match &port.interface {
                    PortInterface::PanelIo { .. } => "Standard",
                    PortInterface::ThreadedFastener { .. } => "Thread",
                    _ => "Family",
                };
                ui.label(RichText::new(caption).size(t.font_small).color(t.form_dim));
                ui.add_sized(
                    vec2(field_w, t.control_height),
                    egui::TextEdit::singleline(&mut ed.family_or_standard),
                );
            }
            _ => {}
        }

        match &port.interface {
            PortInterface::PinHeader { .. } | PortInterface::Mezzanine { .. } => {
                ui.add_space(t.space_4);
                ui.label(
                    RichText::new("Pitch (mm) · Pos · Rows")
                        .size(t.font_small)
                        .color(t.form_dim),
                );
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = t.space_4;
                    ui.allocate_ui_with_layout(
                        vec2(triple_w, t.control_height),
                        Layout::left_to_right(Align::Center),
                        |ui| {
                            let _ =
                                kit::number_field(ui, "pitch", &mut ed.pitch_mm, "mm", 0.1..=50.0);
                        },
                    );
                    ui.allocate_ui_with_layout(
                        vec2(triple_w, t.control_height),
                        Layout::left_to_right(Align::Center),
                        |ui| {
                            let mut pos_f = f64::from(ed.positions);
                            if kit::number_field(ui, "positions", &mut pos_f, "", 1.0..=256.0) {
                                ed.positions = pos_f.round().clamp(1.0, 256.0) as u32;
                            }
                        },
                    );
                    ui.allocate_ui_with_layout(
                        vec2(triple_w, t.control_height),
                        Layout::left_to_right(Align::Center),
                        |ui| {
                            let mut rows_f = f64::from(ed.rows);
                            if kit::number_field(ui, "rows", &mut rows_f, "", 1.0..=16.0) {
                                ed.rows = rows_f.round().clamp(1.0, 16.0) as u32;
                            }
                        },
                    );
                });
            }
            PortInterface::WireToBoard { .. } | PortInterface::FfcFpc { .. } => {
                ui.add_space(t.space_4);
                let pair_w = ((inner_w - t.space_4) * 0.5).max(48.0);
                ui.label(
                    RichText::new("Pitch (mm) · Positions")
                        .size(t.font_small)
                        .color(t.form_dim),
                );
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = t.space_4;
                    ui.allocate_ui_with_layout(
                        vec2(pair_w, t.control_height),
                        Layout::left_to_right(Align::Center),
                        |ui| {
                            let _ =
                                kit::number_field(ui, "pitch", &mut ed.pitch_mm, "mm", 0.1..=50.0);
                        },
                    );
                    ui.allocate_ui_with_layout(
                        vec2(pair_w, t.control_height),
                        Layout::left_to_right(Align::Center),
                        |ui| {
                            let mut pos_f = f64::from(ed.positions);
                            if kit::number_field(ui, "positions", &mut pos_f, "", 1.0..=256.0) {
                                ed.positions = pos_f.round().clamp(1.0, 256.0) as u32;
                            }
                        },
                    );
                });
            }
            PortInterface::ThreadedFastener { .. }
            | PortInterface::ClearanceHole { .. }
            | PortInterface::AlignmentFeature { .. } => {
                ui.add_space(t.space_4);
                ui.label(
                    RichText::new("Diameter (mm)")
                        .size(t.font_small)
                        .color(t.form_dim),
                );
                ui.allocate_ui_with_layout(
                    vec2(field_w, t.control_height),
                    Layout::left_to_right(Align::Center),
                    |ui| {
                        let _ =
                            kit::number_field(ui, "diameter", &mut ed.pitch_mm, "mm", 0.2..=50.0);
                    },
                );
            }
            PortInterface::PanelIo { .. } | PortInterface::Custom { .. } => {}
        }

        ui.add_space(t.space_4);
        let _ = kit::check(ui, "External port (panel / cable)", &mut ed.external);
        let _ = kit::check(ui, "Keepout clearance", &mut ed.has_keepout);
        if ed.has_keepout {
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = t.space_4;
                ui.allocate_ui_with_layout(
                    vec2(triple_w, t.control_height),
                    Layout::left_to_right(Align::Center),
                    |ui| {
                        let _ =
                            kit::number_field(ui, "kw", &mut ed.keepout_w_mm, "mm", 0.5..=200.0);
                    },
                );
                ui.allocate_ui_with_layout(
                    vec2(triple_w, t.control_height),
                    Layout::left_to_right(Align::Center),
                    |ui| {
                        let _ =
                            kit::number_field(ui, "kh", &mut ed.keepout_h_mm, "mm", 0.5..=200.0);
                    },
                );
                ui.allocate_ui_with_layout(
                    vec2(triple_w, t.control_height),
                    Layout::left_to_right(Align::Center),
                    |ui| {
                        let _ = kit::number_field(
                            ui,
                            "kr",
                            &mut ed.keepout_reach_mm,
                            "mm",
                            0.5..=200.0,
                        );
                    },
                );
            });
        }

        if let Some(err) = ed.error.as_deref() {
            ui.add_space(t.space_4);
            kit::refusal(ui, err);
        }

        ui.add_space(t.space_6);
        ui.horizontal_wrapped(|ui| {
            ui.spacing_mut().item_spacing = vec2(t.space_6, t.space_4);
            if kit::primary(ui, "Apply", true).clicked() {
                match ed.build_updated(port) {
                    Ok(updated) => {
                        let edits = if updated.name == ed.original_name {
                            vec![PackageEdit::ReplacePort(updated)]
                        } else {
                            vec![
                                PackageEdit::RemovePort(ed.original_name.clone()),
                                PackageEdit::AddPort(updated),
                            ]
                        };
                        match sparksmith_core::library::package_model::edit_package(package, &edits)
                        {
                            Ok(_) => {
                                ed.error = None;
                                op = Some(model_place::edit(draft, edits));
                            }
                            Err(err) => {
                                ed.error = Some(err.to_string());
                            }
                        }
                    }
                    Err(err) => {
                        ed.error = Some(err);
                    }
                }
            }
            if ui_kit::button(ui, "Cancel", Button::Small).clicked() {
                *close_editor = true;
            }
        });
    });

    op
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

    #[test]
    fn mating_port_inline_editor_updates_fields_and_fits_inspector_without_overflow()
    -> Result<(), String> {
        use crate::kit::text::tests::{Screen, painted};

        let mut package = PackageDefinition {
            envelope_nm: [13.5, 7.2, 2.0].map(|v| Nm::from_mm_f64_rounded(v).unwrap_or(Nm::ZERO)),
            terminals: (1..=4)
                .map(|i| PackageTerminal {
                    id: PackageTerminalId(i),
                    designation: i.to_string(),
                })
                .collect(),
            ..PackageDefinition::default()
        };
        let hdr = new_default_port(&package, NewPortKind::PinHeader).ok_or("header port")?;
        package =
            edit_package(&package, &[PackageEdit::AddPort(hdr)]).map_err(|e| e.to_string())?;

        // 1. Programmatic draft edit updates name, origin, mating axis, gender, pitch/positions & keepout.
        let mut ed = PortEditDraft::from_port(&package.ports[0]);
        ed.name = "ext_hdr".into();
        ed.origin_mm = [1.5, -2.0, 3.0];
        ed.mating_axis = [0.0, -1.0, 0.0];
        ed.gender = PortGender::Female;
        ed.pitch_mm = 2.0;
        ed.positions = 6;
        ed.rows = 2;
        ed.external = true;
        ed.has_keepout = true;
        ed.keepout_w_mm = 13.0;
        ed.keepout_h_mm = 5.5;
        ed.keepout_reach_mm = 18.0;
        let updated = ed.build_updated(&package.ports[0])?;
        assert!(updated.frame.is_right_handed());
        assert_eq!(updated.name, "ext_hdr");
        assert!(updated.external);
        assert!(updated.keepout.is_some());
        let renamed = edit_package(
            &package,
            &[
                PackageEdit::RemovePort("mating".into()),
                PackageEdit::AddPort(updated),
            ],
        )
        .map_err(|e| e.to_string())?;
        assert_eq!(summary(&renamed), "ext_hdr");

        // 2. Opening inline editor inside 250px Inspector causes ZERO horizontal overflow.
        let inspector_w = 250.0_f32;
        let screen = Screen::new(vec2(inspector_w, 720.0));
        let mut draw = |ui: &mut Ui| {
            kit::form(ui, |ui| {
                ui.set_max_width(inspector_w - 16.0);
                let _ = port_section_body(ui, &package, DefinitionId(99));
            });
        };
        screen.run(vec![], &mut draw);
        let out = screen.run(vec![], &mut draw);
        let edit_pos = painted(&out)
            .into_iter()
            .find(|(t, ..)| t == "Edit")
            .map(|(_, r, ..)| r.center())
            .ok_or("missing Edit button")?;
        let expanded = screen.run(
            vec![
                egui::Event::PointerMoved(edit_pos),
                egui::Event::PointerButton {
                    pos: edit_pos,
                    button: egui::PointerButton::Primary,
                    pressed: true,
                    modifiers: egui::Modifiers::NONE,
                },
                egui::Event::PointerButton {
                    pos: edit_pos,
                    button: egui::PointerButton::Primary,
                    pressed: false,
                    modifiers: egui::Modifiers::NONE,
                },
            ],
            &mut draw,
        );
        let after = screen.run(vec![], &mut draw);
        let texts = painted(&after);
        assert!(
            texts.iter().any(|(t, ..)| t == "Apply") && texts.iter().any(|(t, ..)| t == "Cancel"),
            "inline editor must render Apply & Cancel buttons (expanded={})",
            expanded.shapes.len()
        );
        for (label, rect, ..) in &texts {
            if matches!(
                label.as_str(),
                "Edit" | "Remove" | "Apply" | "Cancel" | "+Z" | "-Z" | "+X" | "-X" | "+Y" | "-Y"
            ) {
                assert!(
                    rect.left() >= 0.0 && rect.right() <= inspector_w,
                    "editor control '{label}' ({rect:?}) overflowed {inspector_w}px Inspector"
                );
            }
        }
        Ok(())
    }
}
