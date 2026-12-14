//! Bridge from a multi-board [`AssemblySpec`] directly into the mixed-board
//! smart panelization engine (`sparksmith_core::fabrication::mixed_panel`).
use crate::model::AssemblySpec;
use sparksmith_core::fabrication::mixed_panel::{
    self, MixedBoardInput, MixedPanelSuggestRequest, MixedPanelSuggestion,
};
use sparksmith_core::fabrication::{FabFile, FabricationOptions};
use sparksmith_core::model::Project;
use std::collections::BTreeMap;

/// Suggest a shared mixed-board fabrication panel combining every board in an
/// assembly (honoring `AssemblySpec::panel_defaults` when present).
pub fn suggest_assembly_panel(
    spec: &AssemblySpec,
    projects: &BTreeMap<String, &Project>,
    override_request: Option<&MixedPanelSuggestRequest>,
) -> Result<MixedPanelSuggestion, String> {
    spec.validate()?;
    let defaults = spec.panel_defaults.as_ref();
    let mut request = override_request.cloned().unwrap_or_default();
    if let Some(d) = defaults {
        if request.max_panel_x_nm.is_none() {
            request.max_panel_x_nm = d.max_panel_x_nm;
        }
        if request.max_panel_y_nm.is_none() {
            request.max_panel_y_nm = d.max_panel_y_nm;
        }
        if request.rail_width_nm.is_none() {
            request.rail_width_nm = d.rail_width_nm;
        }
    }

    let mut inputs: Vec<MixedBoardInput<'_>> = Vec::with_capacity(spec.boards.len());
    for b in &spec.boards {
        let project = projects
            .get(&b.id)
            .copied()
            .ok_or_else(|| format!("assembly.panel: missing project for board '{}'", b.id))?;
        let count = defaults
            .and_then(|d| d.counts.get(&b.id).copied())
            .unwrap_or(1)
            .max(1);
        inputs.push(MixedBoardInput {
            id: &b.id,
            prefix: b.effective_prefix(),
            title: b.title.as_deref(),
            project_path: b.project_path.as_deref(),
            project,
            count,
        });
    }

    mixed_panel::suggest_mixed(&inputs, &request).map_err(|e| e.to_string())
}

/// Generate the complete mixed-board fabrication archive (Gerber X2, V-score,
/// routing, Excellon, unified CPL, unified BOM, and optional multi-step ODB++)
/// for an assembly's suggested mixed panel.
pub fn generate_assembly_panel(
    spec: &AssemblySpec,
    projects: &BTreeMap<String, &Project>,
    suggestion: &MixedPanelSuggestion,
    options: &FabricationOptions,
    stem: &str,
) -> Result<Vec<FabFile>, String> {
    let _ = spec;
    mixed_panel::generate_mixed_panel(projects, &suggestion.resolved, options, stem)
        .map_err(|e| e.to_string())
}
