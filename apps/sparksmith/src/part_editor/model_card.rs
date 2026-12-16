//! The 3D tab's Properties card: Body (form, size), Model (the model card
//! with Choose model… and Import model file…), Model offset with its quick
//! actions and lead fit (bodies in `model_body.rs` and `model_props.rs`).
//! While a model import runs its steps fill the card
//! (`model_import.rs`), and the package's datums (`model_datums.rs`).
//! Package findings (range, lead count, leads off their lands) show in
//! Issues, never here.
use super::PartEditor;
use egui::Ui;
use sparksmith_core::{Engine, ObjectRef, Operation};

impl PartEditor {
    pub(super) fn model_card(&mut self, ui: &mut Ui, engine: &Engine) -> Option<Operation> {
        // M5: the part-file chooser sheet floats above the card.
        if let Some(operation) = self.part_chooser_sheet(&ui.ctx().clone(), engine) {
            return Some(operation);
        }
        // D3: the import wizard's steps replace the card while it runs.
        let wizard = self.import_wizard(ui, engine);
        if wizard.is_some() || self.model_import.is_open() {
            return wizard;
        }
        let operation = self.body_inspector(ui, engine);
        let placement = self.placement_inspector(ui, engine);
        // D6: the Marking section.
        let marking = self.marking_section(ui, engine);
        // B2: the datums a linked design may reference.
        let datums = self.datum_section(ui, engine);
        // Beta.3: first-class Mating Ports for multi-board assembly mating & interconnects.
        let ports = self.port_section(ui, engine);
        operation.or(placement).or(marking).or(datums).or(ports)
    }

    /// `Locate` target of the 3D tab: a reference to the package draft
    /// itself (its form, envelope or model placement), or to a package
    /// object other than a terminal, shows the 3D tab. Returns whether it
    /// showed anything.
    pub(super) fn locate_model(&mut self, refs: &[ObjectRef]) -> bool {
        let Some(set) = &self.draft else {
            return false;
        };
        let package = set.ids.package;
        if !refs.iter().any(|r| match *r {
            ObjectRef::Definition { id } => id == package,
            ObjectRef::LibraryObject { definition, local } => {
                definition == package
                    && set
                        .package
                        .terminal(sparksmith_core::PackageTerminalId(local))
                        .is_none()
            }
            _ => false,
        }) {
            return false;
        }
        self.view = super::View::Model;
        true
    }
}
