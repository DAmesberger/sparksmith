//! The Board card (size, copper layers with Stackup…, and the finish
//! summary), its Board setup dialog, and the view popover's layer and display toggles
//! (docs/sidebar-ia.md, "Properties card by subject").
use super::PcbEditor;
use crate::kit::{
    self,
    dialog::{DialogAction, DialogPanel},
};
use crate::refusal::{self, Origin};
use egui::{FontId, RichText, Sense, Stroke, Ui, pos2, vec2};
use sparksmith_core::{
    Engine, Fabrication, MaskColour, MaskFinish, Operation, PadFinish, Project, SilkscreenColour,
    layout::LayoutCommand, schematic::SchematicCommand,
};
use sparksmith_ui::theme::Tokens;
use sparksmith_ui::ui_kit::type_face;

/// The Board setup dialog's state: the fabrication choices being edited,
/// and the revision its OK was sent at.
pub(super) struct BoardSetup {
    /// The board's choices when the dialog opened: OK replaces these only.
    base: Fabrication,
    fabrication: Fabrication,
    /// The revision OK sent its operation at; the dialog closes once the
    /// document has moved on, and stays open with the refusal otherwise.
    sent: Option<u64>,
    refusal: Option<String>,
    /// True until the dialog has drawn once (its body starts at the top).
    opening: bool,
}

/// Why OK is refused when the board is not what the dialog opened on.
pub(super) const CHANGED: &str = "The board changed while this was open. Cancel and open it again";

impl BoardSetup {
    fn new(fabrication: Fabrication) -> Self {
        Self {
            base: fabrication,
            fabrication,
            sent: None,
            refusal: None,
            opening: true,
        }
    }

    fn id() -> egui::Id {
        egui::Id::unique("pcb-board-setup")
    }

    /// Take a refusal of the dialog's OK, handed back this frame.
    pub(super) fn claim(&mut self, ctx: &egui::Context) {
        if let Some(text) = refusal::claim(ctx, Origin::Dialog(Self::id())) {
            self.refusal = Some(text);
            self.sent = None;
        }
    }
}

impl PcbEditor {
    /// BOARD: project name, size, uniform full-width clickable rows for Copper,
    /// Finish and Rules (plus any configured optional rows), and a quiet
    /// `NOT SET YET` strip of `+ Net classes` / `+ Diff pairs` / `+ Variants`
    /// chips for unset optional sections.
    pub(super) fn board_section(&mut self, ui: &mut Ui, project: &Project) -> Option<Operation> {
        let mut renamed = None;
        let mut setup = false;
        let mut stackup = false;
        let mut classes = false;
        let mut rules = false;
        let mut signals = false;
        let mut variants = false;
        let has_classes = !project.rules.net_classes.is_empty();
        let has_signals =
            !project.rules.diff_pairs.is_empty() || !project.rules.length_groups.is_empty();
        let has_variants = !project.variants.list.is_empty();

        kit::section(ui, "pcb-board", "Board", true, None, |ui| {
            renamed = self.project_name_row(ui, project);
            let [bw, bh] = project.board_size_mm();
            kit::value_row(
                ui,
                "Size",
                &format!("{} × {} mm", kit::number_text(bw), kit::number_text(bh)),
            );
            stackup = board_action_row(
                ui,
                "Copper",
                &super::stackup_panel::stackup_summary(&project.stackup),
                "Edit copper stackup",
            );
            setup = board_action_row(
                ui,
                "Finish",
                &finish_summary(&project.fabrication),
                "Edit soldermask, pad finish and silkscreen",
            );
            rules = board_action_row(
                ui,
                "Rules",
                &super::rules_panel::rules_summary(&project.rules),
                "Edit design rules",
            );
            if has_classes {
                let count = project.rules.net_classes.len();
                let summary = match count {
                    1 => "1 class".to_owned(),
                    n => format!("{n} classes"),
                };
                classes = board_action_row(ui, "Net classes", &summary, "Edit net classes");
            }
            if has_signals {
                let r = &project.rules;
                let p = r.diff_pairs.len();
                let g = r.length_groups.len();
                let summary = format!(
                    "{p} pair{} · {g} group{}",
                    if p == 1 { "" } else { "s" },
                    if g == 1 { "" } else { "s" }
                );
                signals = board_action_row(
                    ui,
                    "High speed",
                    &summary,
                    "Edit differential pairs and length groups",
                );
            }
            if has_variants {
                let n = project.variants.list.len();
                let active = project.variants.active();
                let summary = format!(
                    "{n} variant{} · {} active",
                    if n == 1 { "" } else { "s" },
                    active.map_or("Default", |v| v.name.as_str())
                );
                variants = board_action_row(ui, "Variants", &summary, "Edit assembly variants");
            }

            if !has_classes || !has_signals || !has_variants {
                let t = Tokens::get();
                ui.add_space(t.space_6);
                ui.add(
                    egui::Label::new(
                        RichText::new("NOT SET YET")
                            .font(type_face::semibold(t.font_small))
                            .color(t.form_dim),
                    )
                    .selectable(false),
                );
                ui.add_space(t.space_2);
                ui.horizontal_wrapped(|ui| {
                    ui.spacing_mut().item_spacing = vec2(t.space_6, t.space_4);
                    if !has_classes && board_add_chip(ui, "+ Net classes").clicked() {
                        classes = true;
                    }
                    if !has_signals && board_add_chip(ui, "+ Diff pairs").clicked() {
                        signals = true;
                    }
                    if !has_variants && board_add_chip(ui, "+ Variants").clicked() {
                        variants = true;
                    }
                });
            }
        });
        if variants {
            self.open_variants();
        }
        if signals {
            self.open_signals();
        }
        if setup {
            self.open_board_setup(project);
        }
        if stackup {
            self.open_stackup(project);
        }
        if rules {
            self.open_rules(None);
        }
        if classes {
            self.open_net_classes(None);
        }
        renamed
    }

    /// The project's name, committed when focus leaves the row. An empty or
    /// over-long name goes back to the current one.
    fn project_name_row(&mut self, ui: &mut Ui, project: &Project) -> Option<Operation> {
        if self.project_name.0 != project.name {
            self.project_name = (project.name.clone(), project.name.clone());
        }
        let response = kit::text_row(ui, "Project", &mut self.project_name.1);
        if !response.lost_focus() {
            return None;
        }
        let name = self.project_name.1.trim().to_owned();
        if name.is_empty() || name.len() > 256 {
            self.project_name.1.clone_from(&project.name);
            return None;
        }
        (name != project.name).then_some(Operation::Schematic(SchematicCommand::RenameProject {
            name,
        }))
    }

    /// Open a setup dialog by name (the command palette), as its Board
    /// card button does; an open Production dialog gives way to it.
    pub fn open_dialog(&mut self, dialog: crate::commands::PcbDialog, project: &Project) {
        use crate::commands::PcbDialog as D;
        self.production = None;
        match dialog {
            D::Rules => self.open_rules(None),
            D::Stackup => self.open_stackup(project),
            D::NetClasses => self.open_net_classes(None),
            D::HighSpeed => self.open_signals(),
            D::Variants => self.open_variants(),
        }
    }

    /// The setup dialog open now, if any (tests).
    #[cfg(test)]
    pub(crate) fn open_dialog_now(&self) -> Option<crate::commands::PcbDialog> {
        use crate::commands::PcbDialog as D;
        if self.rules.is_some() {
            Some(D::Rules)
        } else if self.stackup.is_some() {
            Some(D::Stackup)
        } else if self.net_classes.is_some() {
            Some(D::NetClasses)
        } else if self.signals.is_some() {
            Some(D::HighSpeed)
        } else if self.variants.is_some() {
            Some(D::Variants)
        } else {
            None
        }
    }

    pub(super) fn open_board_setup(&mut self, project: &Project) {
        self.variants = None;
        self.net_classes = None;
        self.signals = None;
        self.rules = None;
        self.stackup = None;
        self.setup = Some(BoardSetup::new(project.fabrication));
    }

    /// Open Board setup with another soldermask chosen (tests).
    #[cfg(test)]
    pub(crate) fn stage_board_setup(&mut self, project: &Project) {
        self.open_board_setup(project);
        if let Some(setup) = &mut self.setup {
            setup.fabrication.mask_colour = match setup.base.mask_colour {
                MaskColour::Red => MaskColour::Blue,
                _ => MaskColour::Red,
            };
        }
    }

    /// The docked Board setup dialog: soldermask, mask finish, pad finish
    /// and silkscreen, committed together by OK as one
    /// `layout.set_fabrication` step.
    pub(super) fn board_setup(&mut self, ui: &mut Ui, engine: &Engine) -> Option<Operation> {
        let project = engine.project();
        let setup = self.setup.as_mut()?;
        if setup.sent.is_some_and(|sent| !engine.still_at(sent)) {
            self.setup = None;
            return None;
        }
        let mut dialog = DialogPanel::new(BoardSetup::id(), "plane", "Board setup", "OK");
        dialog.kind = "Board";
        dialog.body_rows = 6.0;
        dialog.reset_scroll = setup.opening;
        dialog.refusal = setup.refusal.as_deref();
        setup.opening = false;
        let mut fabrication = setup.fabrication;
        let action = dialog.show(ui, |ui| {
            let f = &mut fabrication;
            kit::choice_row(ui, "Soldermask", &mut f.mask_colour, &mask_colour_options());
            kit::choice_row(
                ui,
                "Mask finish",
                &mut f.mask_finish,
                &mask_finish_options(),
            );
            kit::choice_row(ui, "Pad finish", &mut f.pad_finish, &pad_finish_options());
            kit::choice_row(
                ui,
                "Silkscreen",
                &mut f.silkscreen_colour,
                &silkscreen_options(),
            );
        });
        setup.fabrication = fabrication;
        match action {
            Some(DialogAction::Cancel) => {
                self.setup = None;
                None
            }
            Some(DialogAction::Primary) => match fabrication_edit(setup.base, fabrication) {
                // Undo, redo or another client changed it meanwhile.
                Some(_) if project.fabrication != setup.base => {
                    setup.refusal = Some(CHANGED.into());
                    None
                }
                Some(operation) => {
                    setup.refusal = None;
                    setup.sent = Some(engine.revision());
                    refusal::mark(ui.ctx(), Origin::Dialog(BoardSetup::id()));
                    Some(operation)
                }
                None => {
                    self.setup = None;
                    None
                }
            },
            None => None,
        }
    }

    /// Whether the navigation bar offers the view popover: Layout only;
    /// PCB 3D offers its own Layers popover ([`crate::layer_view::button`]).
    pub fn has_view_menu(&self) -> bool {
        !self.view_3d
    }

    /// The view popover: layer visibility, the layer focus, the side the
    /// board is seen from, and the net highlight and airwire overlays. Display state
    /// only; nothing here changes the document or rebuilds the board.
    pub fn view_menu(&mut self, ui: &mut Ui) {
        kit::form(ui, |ui| {
            ui.set_width(Tokens::get().form_label_width * 3.2);
            kit::section(ui, "pcb-view-layers", "Layers", true, None, |ui| {
                // Every copper layer of the stackup, top to bottom (a
                // scrolled list past ten), with an independent Plan overlay
                // switch beside each layer, then the vias through them.
                let stack = self.stack.clone();
                let is_floorplan = self.mode == super::PcbMode::Floorplan;
                let active_layer = self.layer;
                let layers = &mut self.layers;
                let plan_overlays = &mut self.floorplan.overlays;
                crate::layer_view::copper_rows(ui, stack.len(), |ui, index| {
                    if let Some(layer) = stack.get(index).copied() {
                        kit::row(ui, &format!("{} copper", layer.name()), |ui| {
                            if let Some(shown) = layers.copper_layer_mut(layer) {
                                kit::check(ui, "Copper", shown);
                            }
                            let default_plan = is_floorplan && layer == active_layer;
                            let mut plan_shown =
                                plan_overlays.get(&layer).copied().unwrap_or(default_plan);
                            if kit::check(ui, "Plan", &mut plan_shown) {
                                plan_overlays.insert(layer, plan_shown);
                            }
                        });
                    }
                });
                let l = &mut self.layers;
                kit::check_row(ui, "Vias", &mut l.vias);
                kit::check_row(ui, "Top silkscreen", &mut l.silk_top);
                kit::check_row(ui, "Bottom silkscreen", &mut l.silk_bottom);
                kit::check_row(ui, "Courtyard", &mut l.courtyard);
                kit::check_row(ui, "Assembly", &mut l.assembly);
                kit::check_row(ui, "Holes", &mut l.holes);
                // One setting with PCB 3D's entry: display only.
                kit::check_row(ui, "Board interface", &mut self.interface_shown);
                kit::hint(ui, "Hidden layers are not picked", "");
            });
            kit::section(ui, "pcb-view-display", "View", true, None, |ui| {
                self.focus_row(ui);
                kit::check_row(ui, "View from bottom", &mut self.from_bottom);
                let mut highlight = self.highlighted.is_some();
                let net = self.net;
                ui.add_enabled_ui(net.is_some() || highlight, |ui| {
                    if kit::check_row(ui, "Highlight complete net", &mut highlight) {
                        self.highlighted = if highlight { net } else { None };
                    }
                })
                .response
                .on_disabled_hover_text("Select a pad or track to choose its net");
                kit::check_row(ui, "Show airwires", &mut self.show_airwires);
                kit::choice_row(
                    ui,
                    "Plan overlay",
                    &mut self.floorplan.layout_reference,
                    &super::plan_card::LayoutPlanOverlay::options(),
                );
                self.fill_view_row(ui);
                self.block_detail_row(ui);
            });
        });
    }
}

/// "Green · HASL · White silk": the finish in one line.
pub(super) fn finish_summary(f: &Fabrication) -> String {
    let label = |options: &[(MaskColour, String)], v: MaskColour| {
        options
            .iter()
            .find(|(o, _)| *o == v)
            .map_or_else(String::new, |(_, l)| l.clone())
    };
    let pad = pad_finish_options()
        .into_iter()
        .find(|(o, _)| *o == f.pad_finish)
        .map_or_else(String::new, |(_, l)| l);
    let silk = silkscreen_options()
        .into_iter()
        .find(|(o, _)| *o == f.silkscreen_colour)
        .map_or_else(String::new, |(_, l)| l);
    format!(
        "{} · {pad} · {silk} silk",
        label(&mask_colour_options(), f.mask_colour)
    )
}

/// The operation a changed fabrication form issues; `None` when unchanged.
pub(super) fn fabrication_edit(current: Fabrication, edited: Fabrication) -> Option<Operation> {
    (current != edited).then_some(Operation::Layout(LayoutCommand::SetFabrication(edited)))
}
fn mask_colour_options() -> [(MaskColour, String); 8] {
    [
        (MaskColour::Green, "Green"),
        (MaskColour::Blue, "Blue"),
        (MaskColour::Red, "Red"),
        (MaskColour::Purple, "Purple"),
        (MaskColour::Yellow, "Yellow"),
        (MaskColour::Black, "Black"),
        (MaskColour::White, "White"),
        (MaskColour::Clear, "Clear"),
    ]
    .map(|(value, label)| (value, label.to_owned()))
}
fn mask_finish_options() -> [(MaskFinish, String); 3] {
    [
        (MaskFinish::Gloss, "Gloss"),
        (MaskFinish::Satin, "Satin"),
        (MaskFinish::Matte, "Matte"),
    ]
    .map(|(value, label)| (value, label.to_owned()))
}
fn pad_finish_options() -> [(PadFinish, String); 5] {
    [
        (PadFinish::Enig, "ENIG"),
        (PadFinish::Hasl, "HASL (tin-lead)"),
        (PadFinish::LeadFreeHasl, "Lead-free HASL"),
        (PadFinish::Osp, "OSP"),
        (PadFinish::ImmersionSilver, "Immersion silver"),
    ]
    .map(|(value, label)| (value, label.to_owned()))
}
fn silkscreen_options() -> [(SilkscreenColour, String); 3] {
    [
        (SilkscreenColour::White, "White"),
        (SilkscreenColour::Black, "Black"),
        (SilkscreenColour::Yellow, "Yellow"),
    ]
    .map(|(value, label)| (value, label.to_owned()))
}

/// Uniform full-width clickable Board card row: muted label on left, full value
/// across the middle without ragged button chrome, and a subtle right-aligned
/// `Edit` affordance. Clicking anywhere on the row opens its dialog.
fn board_action_row(ui: &mut Ui, label: &str, value: &str, hover_tip: &str) -> bool {
    let t = Tokens::get();
    let width = ui.available_width().max(1.0);
    let (rect, response) = ui.allocate_exact_size(vec2(width, t.control_height), Sense::click());
    let hovered = response.hovered() || response.has_focus();
    if hovered {
        ui.painter()
            .rect_filled(rect.shrink2(vec2(0.0, 1.0)), t.radius_sm, t.hover);
    }

    let label_w = t.form_label_width.min((width * 0.36).max(48.0));
    let label_galley = kit::text::one_line(
        ui,
        label,
        FontId::proportional(t.font_label),
        t.form_dim,
        label_w,
    );
    ui.painter().galley(
        pos2(rect.left(), rect.center().y - label_galley.size().y * 0.5),
        label_galley,
        t.form_dim,
    );

    let edit_ink = if hovered { t.form_primary } else { t.accent };
    let edit_galley =
        ui.painter()
            .layout_no_wrap("Edit".to_owned(), type_face::medium(t.font_small), edit_ink);
    let edit_x = (rect.right() - t.space_4 - edit_galley.size().x).max(rect.left() + label_w);
    ui.painter().galley(
        pos2(edit_x, rect.center().y - edit_galley.size().y * 0.5),
        edit_galley,
        edit_ink,
    );

    let val_left = rect.left() + label_w + t.space_8;
    let val_w = (edit_x - t.space_8 - val_left).max(0.0);
    let val_galley = kit::text::one_line(
        ui,
        value,
        FontId::proportional(t.font_label),
        t.form_ink,
        val_w,
    );
    let cut = val_galley.elided;
    ui.painter().galley(
        pos2(val_left, rect.center().y - val_galley.size().y * 0.5),
        val_galley,
        t.form_ink,
    );

    if hovered {
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
    }
    let accessible = format!("{label}: {value} · Edit");
    response.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Button, true, &accessible));
    let clicked = response.clicked();
    if cut {
        response.on_hover_text(format!("{value}\n{hover_tip}"));
    } else if !hover_tip.is_empty() {
        response.on_hover_text(hover_tip);
    }
    clicked
}

/// Compact bordered add chip used under `NOT SET YET` for optional board features.
fn board_add_chip(ui: &mut Ui, label: &str) -> egui::Response {
    let t = Tokens::get();
    let galley = ui.painter().layout_no_wrap(
        label.to_owned(),
        FontId::proportional(t.font_small),
        t.form_dim,
    );
    let size = vec2(
        galley.size().x + t.space_14,
        (t.control_height - 2.0).max(22.0),
    );
    let (rect, response) = ui.allocate_exact_size(size, Sense::click());
    let hovered = response.hovered() || response.has_focus();
    let fill = if hovered { t.hover } else { t.input_fill() };
    let border = if hovered { t.form_primary } else { t.border };
    let ink = if hovered { t.form_ink } else { t.form_dim };
    ui.painter().rect(
        rect,
        t.radius_sm,
        fill,
        Stroke::new(1.0, border),
        egui::StrokeKind::Inside,
    );
    ui.painter()
        .galley(rect.center() - galley.size() * 0.5, galley, ink);
    if hovered {
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
    }
    response.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Button, true, label));
    response
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::commands::PcbDialog;
    use sparksmith_core::rules::{NetClassSpec, RulesCommand};

    fn render_board_card(
        editor: &mut PcbEditor,
        engine: &Engine,
        ctx: &egui::Context,
        events: Vec<egui::Event>,
    ) -> (egui::FullOutput, Option<Operation>) {
        let mut op = None;
        let out = crate::test_frame::run(
            ctx,
            egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    vec2(300.0, 900.0),
                )),
                events,
                ..Default::default()
            },
            |ui| {
                op = editor.subject_slot(ui, engine).output;
            },
        );
        (out, op)
    }

    fn painted_texts(out: &egui::FullOutput) -> Vec<String> {
        let mut texts = Vec::new();
        for clipped in &out.shapes {
            if let egui::Shape::Text(t) = &clipped.shape {
                texts.push(t.galley.text().to_owned());
            }
        }
        texts
    }

    fn click_text(
        editor: &mut PcbEditor,
        engine: &Engine,
        ctx: &egui::Context,
        target: &str,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let (out, _) = render_board_card(editor, engine, ctx, Vec::new());
        let pos = out
            .shapes
            .iter()
            .find_map(|s| match &s.shape {
                egui::Shape::Text(t) if t.galley.text() == target => {
                    Some(t.pos + t.galley.size() * 0.5)
                }
                _ => None,
            })
            .ok_or_else(|| format!("missing text {target:?} in {:?}", painted_texts(&out)))?;
        render_board_card(
            editor,
            engine,
            ctx,
            vec![
                egui::Event::PointerMoved(pos),
                egui::Event::PointerButton {
                    pos,
                    button: egui::PointerButton::Primary,
                    pressed: true,
                    modifiers: egui::Modifiers::NONE,
                },
            ],
        );
        render_board_card(
            editor,
            engine,
            ctx,
            vec![
                egui::Event::PointerMoved(pos),
                egui::Event::PointerButton {
                    pos,
                    button: egui::PointerButton::Primary,
                    pressed: false,
                    modifiers: egui::Modifiers::NONE,
                },
            ],
        );
        Ok(())
    }

    #[test]
    fn board_card_collapses_unset_optional_rows_into_add_chips_and_opens_dialogs()
    -> Result<(), Box<dyn std::error::Error>> {
        let _context = sparksmith_core::library::standards::Context::fixture().map(|c| c.enter());
        let (engine, _) = crate::file_ui::new_project()?;
        for dark in [true, false] {
            sparksmith_ui::theme::set_dark(dark);
            let ctx = egui::Context::default();
            sparksmith_ui::fonts::setup_bundled_fonts(&ctx);
            let mut editor = PcbEditor::default();
            let (out, _) = render_board_card(&mut editor, &engine, &ctx, Vec::new());
            let texts = painted_texts(&out);

            // Duplicate "Board" kind chip is hidden under "Board" title.
            assert_eq!(
                texts.iter().filter(|t| t.as_str() == "Board").count(),
                1,
                "duplicate Board kind chip must be hidden: {texts:?}"
            );
            // Unset optional rows collapse into NOT SET YET add chips.
            assert!(texts.iter().any(|t| t == "NOT SET YET"), "{texts:?}");
            assert!(texts.iter().any(|t| t == "+ Net classes"), "{texts:?}");
            assert!(texts.iter().any(|t| t == "+ Diff pairs"), "{texts:?}");
            assert!(texts.iter().any(|t| t == "+ Variants"), "{texts:?}");
            assert!(!texts.iter().any(|t| t == "No pairs or groups"));
            assert!(!texts.iter().any(|t| t == "Default only"));
            // Ragged legacy buttons are gone.
            assert!(!texts.iter().any(|t| t == "Stackup…"));
            assert!(!texts.iter().any(|t| t == "Setup…"));
            assert!(!texts.iter().any(|t| t == "Rules…"));

            click_text(&mut editor, &engine, &ctx, "+ Net classes")?;
            assert_eq!(editor.open_dialog_now(), Some(PcbDialog::NetClasses));

            let mut editor = PcbEditor::default();
            click_text(&mut editor, &engine, &ctx, "+ Diff pairs")?;
            assert_eq!(editor.open_dialog_now(), Some(PcbDialog::HighSpeed));

            let mut editor = PcbEditor::default();
            click_text(&mut editor, &engine, &ctx, "+ Variants")?;
            assert_eq!(editor.open_dialog_now(), Some(PcbDialog::Variants));

            let mut editor = PcbEditor::default();
            click_text(&mut editor, &engine, &ctx, "Copper")?;
            assert_eq!(editor.open_dialog_now(), Some(PcbDialog::Stackup));

            let mut editor = PcbEditor::default();
            click_text(&mut editor, &engine, &ctx, "Rules")?;
            assert_eq!(editor.open_dialog_now(), Some(PcbDialog::Rules));
        }
        Ok(())
    }

    #[test]
    fn board_card_shows_set_optional_rows_and_preserves_board_parameters()
    -> Result<(), Box<dyn std::error::Error>> {
        let _context = sparksmith_core::library::standards::Context::fixture().map(|c| c.enter());
        let mut engine = Engine::demo()?;
        let rev = engine.revision();
        engine.apply(
            rev,
            Operation::Rules(RulesCommand::AddNetClass {
                class: NetClassSpec {
                    name: "Power".into(),
                    ..Default::default()
                },
            }),
        )?;

        let ctx = egui::Context::default();
        sparksmith_ui::fonts::setup_bundled_fonts(&ctx);
        let mut editor = PcbEditor::default();
        let (out, _) = render_board_card(&mut editor, &engine, &ctx, Vec::new());
        let texts = painted_texts(&out);
        assert!(texts.iter().any(|t| t == "Net classes"), "{texts:?}");
        assert!(texts.iter().any(|t| t == "1 class"), "{texts:?}");
        assert!(
            !texts.iter().any(|t| t == "+ Net classes"),
            "set Net classes must not appear under NOT SET YET: {texts:?}"
        );
        assert!(texts.iter().any(|t| t == "+ Diff pairs"), "{texts:?}");

        // Verify parametric Board Parameters remain visible on the ESP32-S31 example.
        let example_path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../examples/esp32-s31-devboard/esp32-s31-devboard.sparksmith");
        if example_path.is_file() {
            let loaded = sparksmith_io::read_project(&example_path)?;
            let example_engine = Engine::from_file(loaded)?;
            let mut ex_editor = PcbEditor::default();
            let (ex_out, _) = render_board_card(&mut ex_editor, &example_engine, &ctx, Vec::new());
            let ex_texts = painted_texts(&ex_out);
            assert!(
                ex_texts.iter().any(|t| t.starts_with("BOARD PARAMETERS")),
                "parametric Board Parameters must stay visible when populated: {ex_texts:?}"
            );
            assert!(
                ex_texts.iter().any(|t| t == "width"),
                "Board Parameters must still show width: {ex_texts:?}"
            );
        }
        Ok(())
    }
}
