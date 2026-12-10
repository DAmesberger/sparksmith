//! The Board card (size, copper layers with Stackup…, and the finish
//! summary), its Board setup dialog, and the view popover's layer and display toggles
//! (docs/sidebar-ia.md, "Properties card by subject").
use super::PcbEditor;
use crate::kit::{
    self,
    dialog::{DialogAction, DialogPanel},
};
use crate::refusal::{self, Origin};
use egui::Ui;
use sparksmith_core::{
    Engine, Fabrication, MaskColour, MaskFinish, Operation, PadFinish, Project, SilkscreenColour,
    layout::LayoutCommand, schematic::SchematicCommand,
};
use sparksmith_ui::theme::Tokens;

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
    /// BOARD: size and copper layers, then the finish in one line with
    /// Setup…, which opens the Board setup dialog, and the fab profile
    /// with Rules…, which opens the Design rules panel.
    pub(super) fn board_section(&mut self, ui: &mut Ui, project: &Project) -> Option<Operation> {
        let mut renamed = None;
        let mut setup = false;
        let mut stackup = false;
        let mut classes = false;
        let mut rules = false;
        let mut signals = false;
        let mut variants = false;
        kit::section(ui, "pcb-board", "Board", true, None, |ui| {
            renamed = self.project_name_row(ui, project);
            kit::value_row(
                ui,
                "Size",
                &format!(
                    "{} × {} mm",
                    kit::number_text(project.board_size[0]),
                    kit::number_text(project.board_size[1])
                ),
            );
            kit::row(ui, "Copper", |ui| {
                stackup = kit::summary_row(
                    ui,
                    &super::stackup_panel::stackup_summary(&project.stackup),
                    Some("Stackup…"),
                );
            });
            kit::row(ui, "Finish", |ui| {
                setup = kit::summary_row(ui, &finish_summary(&project.fabrication), Some("Setup…"));
            });
            kit::row(ui, "Rules", |ui| {
                rules = kit::summary_row(
                    ui,
                    &super::rules_panel::rules_summary(&project.rules),
                    Some("Rules…"),
                );
            });
            kit::row(ui, "Net classes", |ui| {
                let count = project.rules.net_classes.len();
                let summary = match count {
                    0 => "None".to_owned(),
                    1 => "1 class".to_owned(),
                    n => format!("{n} classes"),
                };
                classes = kit::summary_row(ui, &summary, Some("Edit…"));
            });
            kit::row(ui, "High speed", |ui| {
                let rules = &project.rules;
                let summary = match (rules.diff_pairs.len(), rules.length_groups.len()) {
                    (0, 0) => "No pairs or groups".to_owned(),
                    (p, g) => format!(
                        "{p} pair{} · {g} group{}",
                        if p == 1 { "" } else { "s" },
                        if g == 1 { "" } else { "s" }
                    ),
                };
                signals = kit::summary_row(ui, &summary, Some("Edit…"));
            });
            kit::row(ui, "Variants", |ui| {
                let summary = match (project.variants.list.len(), project.variants.active()) {
                    (0, _) => "Default only".to_owned(),
                    (n, active) => format!(
                        "{n} variant{} · {} active",
                        if n == 1 { "" } else { "s" },
                        active.map_or("Default", |v| v.name.as_str())
                    ),
                };
                variants = kit::summary_row(ui, &summary, Some("Edit…"));
            });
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
