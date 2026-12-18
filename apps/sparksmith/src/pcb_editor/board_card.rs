//! The Board card (size, copper layers with Stackup…, and the finish
//! summary), its Board setup dialog, and the view popover's layer and display toggles
//! (docs/sidebar-ia.md, "Properties card by subject").
use super::PcbEditor;
use crate::kit::{
    self,
    dialog::{DialogAction, DialogPanel},
};
use crate::refusal::{self, Origin};
use egui::{FontId, Sense, Ui, pos2, vec2};
use sparksmith_core::{
    Engine, Fabrication, MaskColour, MaskFinish, Operation, PadFinish, Project, SilkscreenColour,
    layout::LayoutCommand, schematic::SchematicCommand,
};
use sparksmith_ui::theme::Tokens;
use sparksmith_ui::ui_kit::{self, type_face};

/// The Board Settings overview dialog's state (`pcb.board-settings`).
pub(super) struct BoardSettings {
    /// True until the dialog has drawn once (its body starts at the top).
    opening: bool,
}

impl BoardSettings {
    fn new() -> Self {
        Self { opening: true }
    }

    fn id() -> egui::Id {
        egui::Id::unique("pcb-board-settings")
    }
}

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
    /// Compact read-only Board summary for the idle PCB Inspector, with a
    /// single `Board Settings…` launcher into the full configuration dialog.
    pub(super) fn board_section(&mut self, ui: &mut Ui, project: &Project) -> Option<Operation> {
        let mut open_settings = false;
        kit::section(ui, "pcb-board", "Board", true, None, |ui| {
            let [bw, bh] = project.board_size_mm();
            kit::value_row(ui, "Name", &project.name);
            kit::value_row(
                ui,
                "Size",
                &format!("{} × {} mm", kit::number_text(bw), kit::number_text(bh)),
            );
            kit::value_row(
                ui,
                "Stackup",
                &super::stackup_panel::stackup_summary(&project.stackup),
            );
            kit::value_row(ui, "Finish", &finish_summary(&project.fabrication));
            kit::value_row(
                ui,
                "Rules",
                &super::rules_panel::rules_summary(&project.rules),
            );
            kit::check_row(ui, "Allow pin-swap", &mut self.allow_pin_swap_autoroute);
            ui.add_space(Tokens::get().space_6);
            if ui_kit::button(ui, "Board Settings…", ui_kit::Button::Enabled(true))
                .on_hover_text(
                    "Open board settings (name, stackup, finish, design rules, net classes, high speed, variants)",
                )
                .clicked()
            {
                open_settings = true;
            }
        });
        if open_settings {
            self.open_board_settings();
        }
        None
    }

    /// Open the full Board Settings overview dialog (`pcb.board-settings`).
    pub fn open_board_settings(&mut self) {
        self.production = None;
        self.variants = None;
        self.net_classes = None;
        self.signals = None;
        self.rules = None;
        self.stackup = None;
        self.setup = None;
        self.end_route();
        self.board_settings = Some(BoardSettings::new());
    }

    /// Dedicated Board Settings overview dialog showing the full board
    /// configuration with direct transitions into each sub-editor.
    pub(super) fn board_settings_dialog(
        &mut self,
        ui: &mut Ui,
        engine: &Engine,
    ) -> Option<Operation> {
        let project = engine.project();
        let opening = {
            let settings = self.board_settings.as_mut()?;
            let first = settings.opening;
            settings.opening = false;
            first
        };
        let mut dialog =
            DialogPanel::new(BoardSettings::id(), "settings", "Board Settings", "Done");
        dialog.kind = "Board";
        dialog.body_rows = 18.0;
        dialog.reset_scroll = opening;

        let mut renamed = None;
        let mut open_setup = false;
        let mut open_stackup = false;
        let mut open_rules = false;
        let mut open_classes = false;
        let mut open_signals = false;
        let mut open_variants = false;

        let action = dialog.show(ui, |ui| {
            let [bw, bh] = project.board_size_mm();
            kit::section(ui, "board-settings-general", "General", true, None, |ui| {
                renamed = self.project_name_row(ui, project);
                kit::value_row(
                    ui,
                    "Dimensions",
                    &format!("{} × {} mm", kit::number_text(bw), kit::number_text(bh)),
                );
            });
            kit::section(
                ui,
                "board-settings-fab",
                "Fabrication & Stackup",
                true,
                None,
                |ui| {
                    open_stackup = board_action_row(
                        ui,
                        "Copper stackup",
                        &super::stackup_panel::stackup_summary(&project.stackup),
                        "Edit copper layers, dielectrics and thickness",
                    );
                    open_setup = board_action_row(
                        ui,
                        "Finish",
                        &finish_summary(&project.fabrication),
                        "Edit soldermask, pad finish and silkscreen",
                    );
                },
            );
            kit::section(
                ui,
                "board-settings-rules",
                "Rules & Signals",
                true,
                None,
                |ui| {
                    open_rules = board_action_row(
                        ui,
                        "Design rules",
                        &super::rules_panel::rules_summary(&project.rules),
                        "Edit design rules and fabrication profile",
                    );
                    let class_count = project.rules.net_classes.len();
                    let classes_summary = match class_count {
                        0 => "None".to_owned(),
                        1 => "1 class".to_owned(),
                        n => format!("{n} classes"),
                    };
                    open_classes = board_action_row(
                        ui,
                        "Net classes",
                        &classes_summary,
                        "Edit net classes, widths, clearances and vias",
                    );
                    let pairs = project.rules.diff_pairs.len();
                    let groups = project.rules.length_groups.len();
                    let signals_summary = if pairs == 0 && groups == 0 {
                        "None".to_owned()
                    } else {
                        format!(
                            "{pairs} pair{} · {groups} group{}",
                            if pairs == 1 { "" } else { "s" },
                            if groups == 1 { "" } else { "s" }
                        )
                    };
                    open_signals = board_action_row(
                        ui,
                        "High speed",
                        &signals_summary,
                        "Edit differential pairs and length-matching groups",
                    );
                },
            );
            kit::section(
                ui,
                "board-settings-assembly",
                "Assembly",
                true,
                None,
                |ui| {
                    let count = project.variants.list.len();
                    let variants_summary = if count == 0 {
                        "Default only".to_owned()
                    } else {
                        let active = project.variants.active();
                        format!(
                            "{count} variant{} · {} active",
                            if count == 1 { "" } else { "s" },
                            active.map_or("Default", |v| v.name.as_str())
                        )
                    };
                    open_variants = board_action_row(
                        ui,
                        "Variants",
                        &variants_summary,
                        "Edit assembly variants and DNP overrides",
                    );
                },
            );
        });

        if open_stackup {
            self.open_stackup(project);
        } else if open_setup {
            self.open_board_setup(project);
        } else if open_rules {
            self.open_rules(None);
        } else if open_classes {
            self.open_net_classes(None);
        } else if open_signals {
            self.open_signals();
        } else if open_variants {
            self.open_variants();
        } else if matches!(action, Some(DialogAction::Primary | DialogAction::Cancel)) {
            self.board_settings = None;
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
            D::BoardSettings => self.open_board_settings(),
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
        if self.board_settings.is_some() {
            Some(D::BoardSettings)
        } else if self.rules.is_some() {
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
        self.board_settings = None;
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
    fn idle_board_card_is_compact_and_launches_board_settings_and_sub_editors()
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
            // Compact summary rows and single Board Settings… button; no NOT SET YET strip.
            assert!(texts.iter().any(|t| t == "Name"), "{texts:?}");
            assert!(texts.iter().any(|t| t == "Size"), "{texts:?}");
            assert!(texts.iter().any(|t| t == "Stackup"), "{texts:?}");
            assert!(texts.iter().any(|t| t == "Finish"), "{texts:?}");
            assert!(texts.iter().any(|t| t == "Rules"), "{texts:?}");
            assert!(texts.iter().any(|t| t == "Board Settings…"), "{texts:?}");
            assert!(!texts.iter().any(|t| t == "NOT SET YET"), "{texts:?}");
            assert!(!texts.iter().any(|t| t == "+ Net classes"), "{texts:?}");
            assert!(!texts.iter().any(|t| t == "+ Diff pairs"), "{texts:?}");
            assert!(!texts.iter().any(|t| t == "+ Variants"), "{texts:?}");

            click_text(&mut editor, &engine, &ctx, "Board Settings…")?;
            assert_eq!(editor.open_dialog_now(), Some(PcbDialog::BoardSettings));

            // Inside Board Settings, every sub-editor transitions cleanly.
            for (row, expected) in [
                ("Copper stackup", PcbDialog::Stackup),
                ("Design rules", PcbDialog::Rules),
                ("Net classes", PcbDialog::NetClasses),
                ("High speed", PcbDialog::HighSpeed),
                ("Variants", PcbDialog::Variants),
            ] {
                let mut editor = PcbEditor::default();
                editor.open_board_settings();
                click_text(&mut editor, &engine, &ctx, row)?;
                assert_eq!(editor.open_dialog_now(), Some(expected), "{row}");
            }

            // Finish transitions into Board setup dialog.
            let mut editor = PcbEditor::default();
            editor.open_board_settings();
            click_text(&mut editor, &engine, &ctx, "Finish")?;
            assert!(editor.setup.is_some(), "Finish opens Board setup");
            assert!(editor.board_settings.is_none());
        }
        Ok(())
    }

    #[test]
    fn board_settings_shows_configured_counts_and_idle_preserves_board_parameters()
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
        editor.open_board_settings();
        let (out, _) = render_board_card(&mut editor, &engine, &ctx, Vec::new());
        let texts = painted_texts(&out);
        assert!(texts.iter().any(|t| t == "Board Settings"), "{texts:?}");
        assert!(texts.iter().any(|t| t == "Net classes"), "{texts:?}");
        assert!(texts.iter().any(|t| t == "1 class"), "{texts:?}");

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
