//! The Stackup dialog (Board card › Copper › Stackup…): the board's layer
//! sequence top to bottom as one table of copper foils and the dielectrics
//! between them, with a preset picker, the fabricators' stackups
//! ([`super::stackup_picker`]), add and remove, reordering, the total
//! thickness and the stack to scale. It edits a [`StackupDraft`] and OK sends the one
//! `layout.edit_stackup` that applies it, one undo step; the core's rules
//! (`Stackup::check`) say why a draft cannot be applied, and the engine's
//! refusal (copper on a removed layer) shows as the dialog's last row.
use super::PcbEditor;
use super::stack_section;
use super::stackup_picker::{Picked, Picker};
use crate::kit::{
    self,
    dialog::{DialogAction, DialogPanel},
};
use crate::refusal::{self, Origin};
use egui::Ui;
use sparksmith_core::{
    COPPER_UM_RANGE, CopperLayer, DIELECTRIC_MM_RANGE, DK_RANGE, DielectricKind, Engine,
    GlassStyle, OUNCE_UM, Operation, Project, Stackup, StackupPresets,
    layout::{
        LayoutCommand,
        restack::{DraftRow, StackupDraft},
    },
    model::fill::KeepoutLayers,
};
use sparksmith_ui::ui_kit::{self, Button};
use std::collections::BTreeMap;

/// The Stackup dialog's state: the draft, where removed layers' copper
/// goes, and the revision its OK was sent at.
pub(super) struct StackupSetup {
    /// The board's stackup when the dialog opened: OK replaces it only.
    base: Stackup,
    draft: StackupDraft,
    /// A removed layer's copper → the layer of the new stackup it moves to.
    dropped: BTreeMap<CopperLayer, CopperLayer>,
    /// The table row the editor below it edits.
    selected: Option<DraftRow>,
    sent: Option<u64>,
    refusal: Option<String>,
    opening: bool,
    /// The shipped stackup family presets and added layers come from, or
    /// why it could not be read.
    presets: Result<StackupPresets, String>,
    /// The fabricators' stackups, while they are shown.
    picker: Option<Picker>,
}

impl StackupSetup {
    pub(super) fn new(stackup: &Stackup) -> Self {
        Self {
            base: stackup.clone(),
            draft: StackupDraft::of(stackup),
            dropped: BTreeMap::new(),
            selected: None,
            sent: None,
            refusal: None,
            opening: true,
            presets: sparksmith_io::new_project::shipped()
                .map(|defaults| defaults.presets)
                .map_err(|e| e.to_string()),
            picker: None,
        }
    }

    fn id() -> egui::Id {
        egui::Id::unique("pcb-stackup")
    }

    /// Take a refusal of the dialog's OK, handed back this frame.
    pub(super) fn claim(&mut self, ctx: &egui::Context) {
        if let Some(text) = refusal::claim(ctx, Origin::Dialog(Self::id())) {
            self.refusal = Some(text);
            self.sent = None;
        }
    }

    /// What the picker chose: a stackup replaces the draft, which still
    /// waits for OK.
    fn picked(&mut self, picked: Picked) {
        self.picker = None;
        self.opening = true;
        if let Picked::Take(stackup) = picked {
            self.draft = StackupDraft::of(&self.base);
            self.draft.use_stackup(*stackup);
            self.dropped.clear();
            self.selected = None;
            self.refusal = None;
        }
    }

    /// The operation OK sends; `None` when the draft changes nothing.
    pub(super) fn operation(&self) -> Option<Operation> {
        self.draft
            .changed()
            .then(|| Operation::Layout(LayoutCommand::EditStackup(self.draft.edit(&self.dropped))))
    }
}

/// One edit a table row asks for, applied after the table is drawn.
enum RowEdit {
    Move(DraftRow, bool),
    Remove(usize),
}

/// "4 layers · 1.6 mm": the stackup in one line.
pub(super) fn stackup_summary(stackup: &Stackup) -> String {
    format!(
        "{} layers · {} mm",
        stackup.copper.len(),
        kit::number_text((stackup.thickness_mm() * 1000.0).round() / 1000.0)
    )
}

impl PcbEditor {
    pub(super) fn open_stackup(&mut self, project: &Project) {
        self.variants = None;
        self.net_classes = None;
        self.signals = None;
        self.rules = None;
        self.setup = None;
        self.board_settings = None;
        self.stackup = Some(StackupSetup::new(&project.stackup));
    }

    /// Open the Stackup dialog with a thicker dielectric (tests).
    #[cfg(test)]
    pub(crate) fn stage_stackup(&mut self, project: &Project) {
        self.open_stackup(project);
        if let Some(setup) = &mut self.stackup
            && let Some(dielectric) = setup.draft.stackup.dielectrics.first_mut()
            && let Ok(next) = dielectric
                .thickness_nm
                .checked_add(sparksmith_core::units::Nm::const_new(100_000))
        {
            dielectric.thickness_nm = next;
        }
    }

    /// The docked Stackup dialog.
    pub(super) fn stackup_setup(&mut self, ui: &mut Ui, engine: &Engine) -> Option<Operation> {
        let project = engine.project();
        let setup = self.stackup.as_mut()?;
        if setup.sent.is_some_and(|sent| !engine.still_at(sent)) {
            self.stackup = None;
            return None;
        }
        let rule = setup
            .draft
            .stackup
            .check()
            .err()
            .map(|e| refusal::shown_error(&e));
        let mut dialog = DialogPanel::new(StackupSetup::id(), "plane", "Stackup", "OK");
        dialog.kind = "Board";
        dialog.body_rows = 28.0;
        dialog.reset_scroll = setup.opening;
        let refused = setup.refusal.clone();
        dialog.refusal = refused.as_deref();
        dialog.primary_disabled = if setup.picker.is_some() {
            Some("Use a stackup or go back first")
        } else {
            rule.as_deref()
        };
        dialog.status = rule.as_deref();
        setup.opening = false;
        let carried = carried_layers(project);
        let action = dialog.show(ui, |ui| match &mut setup.picker {
            Some(picker) => {
                if let Some(picked) = picker.show(ui, engine) {
                    setup.picked(picked);
                }
            }
            None => body(ui, setup, project, &carried),
        });
        match action {
            Some(DialogAction::Cancel) => {
                self.stackup = None;
                None
            }
            Some(DialogAction::Primary) if rule.is_none() => match setup.operation() {
                // Undo, redo or another client changed it meanwhile.
                Some(_) if project.stackup != setup.base => {
                    setup.refusal = Some(super::board_card::CHANGED.into());
                    None
                }
                Some(operation) => {
                    setup.refusal = None;
                    setup.sent = Some(engine.revision());
                    refusal::mark(ui.ctx(), Origin::Dialog(StackupSetup::id()));
                    Some(operation)
                }
                None => {
                    self.stackup = None;
                    None
                }
            },
            _ => None,
        }
    }
}

/// The dialog's body: preset, total, the layer table, the add buttons and
/// a row per removed layer that carries copper.
fn body(ui: &mut Ui, setup: &mut StackupSetup, project: &Project, carried: &[CopperLayer]) {
    let family = setup.presets.as_ref().ok();
    let counts = || family.into_iter().flat_map(|_| Stackup::preset_counts());
    let presets: Vec<(Option<usize>, String)> = std::iter::once((None, "Custom".to_owned()))
        .chain(counts().map(|n| (Some(n), format!("{n} layers"))))
        .collect();
    let mut preset = counts().find(|n| {
        family.is_some_and(|f| {
            setup.draft.preset(f, *n).is_ok_and(|p| {
                p.copper == setup.draft.stackup.copper
                    && p.dielectrics == setup.draft.stackup.dielectrics
            })
        })
    });
    if kit::choice_row(ui, "Preset", &mut preset, &presets)
        && let Some(count) = preset
        && let Some(family) = family
        && setup.draft.use_preset(family, count).is_ok()
    {
        setup.refusal = None;
    }
    if let Err(error) = &setup.presets {
        kit::hint(ui, "No stackup presets", error);
    }
    let from = setup
        .draft
        .stackup
        .picked()
        .map_or("Fabricators' stackups", |p| p.name.as_str());
    if kit::summary_row(ui, from, Some("Choose…")) {
        setup.picker = Some(Picker::new(project));
        setup.opening = true;
        return;
    }
    kit::value_row(
        ui,
        "Total",
        &format!(
            "{} mm over copper",
            kit::number_text((setup.draft.stackup.thickness_mm() * 1000.0).round() / 1000.0)
        ),
    );
    if let Some(plating) = &mut setup.draft.stackup.barrel_plating {
        use sparksmith_core::units::{MAX_COORD_NM, Nm};
        let mut um = plating.wall_nm.to_mm_f64() * 1000.0;
        if kit::number_row(
            ui,
            "Plated hole wall",
            &mut um,
            "µm",
            0.001..=MAX_COORD_NM as f64 / 1000.0,
        ) && let Ok(wall) = Nm::from_mm_f64_rounded(um / 1000.0)
            && wall != plating.wall_nm
        {
            plating.wall_nm = wall;
            plating.source.clear();
            plating.assumed = true;
        }
        kit::text_row(ui, "Wall source", &mut plating.source);
        kit::check_row(ui, "Assumed wall", &mut plating.assumed);
    }
    if let Some(row) = table(ui, &setup.draft, setup.selected) {
        setup.selected = Some(row);
    }
    let edit = match setup.selected {
        Some(row) => {
            ui.push_id(("stackup-row", row_key(row)), |ui| {
                row_editor(ui, &mut setup.draft, row)
            })
            .inner
        }
        None => {
            kit::hint(ui, "Select a row to edit it", "");
            None
        }
    };
    if let Some(edit) = edit {
        let done = match edit {
            RowEdit::Move(row, up) => setup.draft.move_row(row, up).map(|()| {
                let step = |i: usize| if up { i.saturating_sub(1) } else { i + 1 };
                Some(match row {
                    DraftRow::Foil(i) => DraftRow::Foil(step(i)),
                    DraftRow::Dielectric(i) => DraftRow::Dielectric(step(i)),
                })
            }),
            RowEdit::Remove(index) => setup.draft.remove_layer(index).map(|()| None),
        };
        if let Ok(selected) = done {
            setup.selected = selected;
            setup.refusal = None;
        }
    }
    kit::actions(ui, |ui| {
        let family = setup.presets.as_ref().ok();
        let full = setup.draft.stackup.copper.len() >= sparksmith_core::MAX_COPPER_LAYERS
            || family.is_none();
        let pair = ui_kit::button(ui, "Add pair", Button::Enabled(!full))
            .on_hover_text("A prepreg and a core with two inner foils, above the bottom");
        if pair.clicked()
            && let Some(family) = family
            && setup.draft.add_pair(family).is_ok()
        {
            setup.refusal = None;
        }
        for (kind, label) in [
            (DielectricKind::Core, "Add core"),
            (DielectricKind::Prepreg, "Add prepreg"),
        ] {
            let add = ui_kit::button(ui, label, Button::Enabled(!full))
                .on_hover_text("One inner foil on it, above the bottom");
            if add.clicked()
                && let Some(family) = family
                && setup.draft.add_layer(family, kind).is_ok()
            {
                setup.refusal = None;
            }
        }
    });
    // The selection may name a row the draft no longer has.
    let foils = setup.draft.stackup.copper.len();
    if setup.selected.is_some_and(|row| match row {
        DraftRow::Foil(i) => i >= foils,
        DraftRow::Dielectric(i) => i + 1 >= foils,
    }) {
        setup.selected = None;
    }
    // A removed layer that carries copper: where its copper goes. Left
    // unmoved, the engine refuses the edit and names what it carries.
    let layers = setup.draft.stackup.layers();
    for removed in setup.draft.removed() {
        if !carried.contains(&removed) {
            setup.dropped.remove(&removed);
            continue;
        }
        let mut to = setup.dropped.get(&removed).copied();
        let options: Vec<(Option<CopperLayer>, String)> =
            std::iter::once((None, "Not moved".to_owned()))
                .chain(
                    layers
                        .iter()
                        .map(|l| (Some(*l), format!("Move to {}", l.name()))),
                )
                .collect();
        if kit::choice_row(ui, &format!("{} copper", removed.name()), &mut to, &options) {
            match to {
                Some(to) => setup.dropped.insert(removed, to),
                None => setup.dropped.remove(&removed),
            };
            setup.refusal = None;
        }
    }
    setup.dropped.retain(|_, to| layers.contains(to));
    kit::section(ui, "stackup-section", "Section", false, None, |ui| {
        // The board's drills belong to the stackup it has.
        let drills = if setup.draft.changed() {
            Vec::new()
        } else {
            stack_section::barrels(project)
        };
        stack_section::show(ui, &stack_section::bands(&setup.draft.stackup), &drills);
    });
}

/// A stable key of a draft row, for ids.
fn row_key(row: DraftRow) -> (bool, usize) {
    match row {
        DraftRow::Foil(i) => (true, i),
        DraftRow::Dielectric(i) => (false, i),
    }
}

/// The layer table, top to bottom: each foil, then the dielectric below
/// it, read-only (layer, thickness, use or glass and Dk). Returns the row
/// clicked, which the editor below the table then edits.
fn table(ui: &mut Ui, draft: &StackupDraft, selected: Option<DraftRow>) -> Option<DraftRow> {
    let columns = [
        // Room for the indented "Prepreg" and for "THICKNESS", what a
        // stackup is read for; uses are short words. A cut caption shows
        // whole on hover.
        kit::TableColumn {
            title: "Layer",
            weight: 1.1,
        },
        kit::TableColumn {
            title: "Thickness",
            weight: 1.05,
        },
        kit::TableColumn {
            title: "Use · glass",
            weight: 0.85,
        },
    ];
    let stackup = &draft.stackup;
    let foils = stackup.copper.len();
    let rows = foils + stackup.dielectrics.len();
    let layers = stackup.layers();
    let mut clicked = None;
    kit::table(
        ui,
        &columns,
        rows,
        |ui, row, column| {
            // Even rows are foils, odd rows the dielectric below.
            let index = row / 2;
            let this = if row % 2 == 0 {
                DraftRow::Foil(index)
            } else {
                DraftRow::Dielectric(index)
            };
            let text = match this {
                DraftRow::Foil(i) => {
                    let (Some(layer), Some(foil)) = (layers.get(i), stackup.copper.get(i)) else {
                        return;
                    };
                    match column {
                        0 => layer.name(),
                        1 => format!("{} µm", kit::number_text(foil.thickness_um())),
                        _ => if foil.plane { "Plane" } else { "Signal" }.to_owned(),
                    }
                }
                DraftRow::Dielectric(i) => {
                    let Some(d) = stackup.dielectrics.get(i) else {
                        return;
                    };
                    match column {
                        0 => format!("  {}", kind_label(d.kind)),
                        1 => format!("{} mm", kit::number_text(d.thickness_mm())),
                        _ => glass_label(d.glass).to_owned(),
                    }
                }
            };
            if ui.selectable_label(selected == Some(this), text).clicked() {
                clicked = Some(this);
            }
        },
        None,
    );
    clicked
}

fn kind_label(kind: DielectricKind) -> &'static str {
    match kind {
        DielectricKind::Core => "Core",
        DielectricKind::Prepreg => "Prepreg",
        DielectricKind::FlexCore => "Flex core",
        DielectricKind::Coverlay => "Coverlay",
        DielectricKind::Adhesive => "Adhesive",
        DielectricKind::Stiffener => "Stiffener",
    }
}

fn glass_label(glass: GlassStyle) -> &'static str {
    glass.designation().unwrap_or("Not stated")
}

/// The selected row's fields, edited in the draft, and its move and
/// remove buttons.
fn row_editor(ui: &mut Ui, draft: &mut StackupDraft, row: DraftRow) -> Option<RowEdit> {
    let foils = draft.stackup.copper.len();
    let layers = draft.stackup.layers();
    match row {
        DraftRow::Foil(i) => {
            let layer = layers.get(i).copied()?;
            let origin = draft.origin(i);
            let foil = draft.stackup.copper.get_mut(i)?;
            let mut thickness_um = foil.thickness_um();
            let ounces = kit::number_text((thickness_um / OUNCE_UM * 10.0).round() / 10.0);
            let title = match origin {
                None => format!("{} · new · {ounces} oz", layer.name()),
                Some(o) if o != layer => {
                    format!("{} · was {} · {ounces} oz", layer.name(), o.name())
                }
                Some(_) => format!("{} · {ounces} oz", layer.name()),
            };
            kit::value_row(ui, "Foil", &title);
            if kit::number_row(ui, "Copper", &mut thickness_um, "µm", COPPER_UM_RANGE)
                && let Ok(nm) =
                    sparksmith_core::units::Nm::from_mm_f64_rounded(thickness_um / 1000.0)
            {
                foil.thickness_nm = nm;
            }
            let roles = [(false, "Signal".to_owned()), (true, "Plane".to_owned())];
            kit::choice_row(ui, "Use", &mut foil.plane, &roles);
            let inner = i > 0 && i + 1 < foils;
            row_buttons(ui, row, inner && i > 1, inner && i + 2 < foils, inner)
        }
        DraftRow::Dielectric(i) => {
            let count = draft.stackup.dielectrics.len();
            let estimates = draft.stackup.dk_estimates.0.clone();
            let d = draft.stackup.dielectrics.get_mut(i)?;
            let kinds = [DielectricKind::Core, DielectricKind::Prepreg]
                .map(|k| (k, kind_label(k).to_owned()));
            kit::choice_row(ui, "Material", &mut d.kind, &kinds);
            let mut thickness_mm = d.thickness_mm();
            if kit::number_row(
                ui,
                "Thickness",
                &mut thickness_mm,
                "mm",
                DIELECTRIC_MM_RANGE,
            ) && let Ok(nm) = sparksmith_core::units::Nm::from_mm_f64_rounded(thickness_mm)
            {
                d.thickness_nm = nm;
            }
            let glasses = GlassStyle::ALL.map(|g| (g, glass_label(g).to_owned()));
            kit::choice_row(ui, "Glass", &mut d.glass, &glasses);
            // No entered Dk and no estimate for the glass: the field
            // starts at the bottom of the accepted range.
            let mut dk =
                d.dk.or_else(|| estimates.get(d.glass))
                    .unwrap_or(*DK_RANGE.start());
            if kit::number_row(ui, "Dk", &mut dk, "", DK_RANGE) {
                d.dk = Some(dk);
            }
            if let Some(how) = d.calculated_text() {
                kit::note(ui, &how);
            }
            if d.dk.is_none() {
                kit::hint(
                    ui,
                    "Dk estimated from the glass; enter the fabricator's",
                    "",
                );
            }
            row_buttons(ui, row, i > 0, i + 1 < count, false)
        }
    }
}

/// Move up, Move down and, for an inner foil, Remove.
fn row_buttons(
    ui: &mut Ui,
    row: DraftRow,
    up: bool,
    down: bool,
    removable: bool,
) -> Option<RowEdit> {
    let mut edit = None;
    kit::actions(ui, |ui| {
        if removable
            && ui_kit::button(ui, "Remove", Button::Enabled(true))
                .on_hover_text("Remove this layer and the dielectric below it")
                .clicked()
            && let DraftRow::Foil(i) = row
        {
            edit = Some(RowEdit::Remove(i));
        }
        if ui_kit::button(ui, "Move down", Button::Enabled(down)).clicked() {
            edit = Some(RowEdit::Move(row, false));
        }
        if ui_kit::button(ui, "Move up", Button::Enabled(up)).clicked() {
            edit = Some(RowEdit::Move(row, true));
        }
    });
    edit
}

/// The copper layers that carry tracks, fills, keepouts or blind vias.
fn carried_layers(project: &Project) -> Vec<CopperLayer> {
    let mut out: Vec<CopperLayer> = project
        .tracks
        .iter()
        .map(|t| t.layer)
        .chain(project.fills.iter().map(|f| f.layer))
        .collect();
    for keepout in &project.keepouts {
        if let KeepoutLayers::Only(layers) = &keepout.layers {
            out.extend(layers.iter().copied());
        }
    }
    for via in &project.vias {
        if let Some((from, to)) = via.span.endpoints() {
            out.extend([from, to]);
        }
    }
    out.sort();
    out.dedup();
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use sparksmith_ui::fonts;

    /// At the Properties column's width (about 230 points, as measured in
    /// the app), in the dialog's form, the table shows every value and
    /// the Thickness caption whole: the 4-layer preset's "0.2 mm" is not
    /// cut to "0.2 m…", nor "Prepreg" to "Prep…". Only the last caption
    /// may be cut (it shows whole on hover).
    #[test]
    fn the_layer_table_fits_the_properties_column() -> Result<(), Box<dyn std::error::Error>> {
        let ctx = egui::Context::default();
        fonts::setup_bundled_fonts(&ctx);
        sparksmith_ui::theme::apply(&ctx);
        let draft = StackupDraft::of(&Stackup::preset(4)?);
        let input = || egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(230.0, 600.0),
            )),
            ..Default::default()
        };
        let mut cut = Vec::new();
        // The second frame lays out with the fonts the first loaded.
        for _ in 0..2 {
            let output = crate::test_frame::run(&ctx, input(), |ui| {
                // In the dialog's form, with its label font.
                kit::form(ui, |ui| table(ui, &draft, None));
            });
            cut = output
                .shapes
                .iter()
                .filter_map(|c| match &c.shape {
                    egui::Shape::Text(t) if t.galley.elided => Some(t.galley.job.text.clone()),
                    _ => None,
                })
                .collect();
        }
        cut.retain(|text| text != "USE · GLASS");
        assert_eq!(cut, Vec::<String>::new());
        Ok(())
    }
}
