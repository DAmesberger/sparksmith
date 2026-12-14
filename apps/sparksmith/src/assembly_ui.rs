//! Multi-Board Assembly Inspector window (`project.assembly`):
//! opens a `.sparksmith-asm.json` manifest, resolves child boards and 3D
//! parametric mates, inspects Board-to-Board / FFC-FPC (with `Straight` vs
//! `FLIPPED!` contact-side pin-order indicator) / Wire Harness interconnects,
//! displays live Cross-Board ERC & 3D collision/clearance findings grouped by
//! severity, and offers one-click **Export Unified BOM & Cut-List** and
//! **Panelize Assembly (Mixed Panel)**.
//!
//! Strictly uses `ui_kit::Window`, `ui_kit::button`, and `crate::kit` rows so
//! `xtask ui-containers`, `xtask ui-forms`, and `xtask raw-keys` all pass.
use crate::kit::{self, severity::Level, toast};
use sparksmith_assembly::{
    AssemblyCheckReport, AssemblySpec, BoardPlacement, ContactSide, FfcCableType, FfcFoldTopology,
    FfcPinOrder, FindingSeverity, Interconnect, MateConstraint, PinMapMode, ResolvedAssembly,
    UnifiedAssemblyBom, bom, build_unified_bom, check_assembly, generate_assembly_panel,
    suggest_assembly_panel,
};
use sparksmith_core::fabrication::mixed_panel::{MixedPanelSuggestRequest, MixedPanelSuggestion};
use sparksmith_core::fabrication::panel_suggest::DepanelPreference;
use sparksmith_core::fabrication::{FabricationOptions, Outputs};
use sparksmith_core::model::Project;
use sparksmith_ui::ui_kit::{self, Button};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver, TryRecvError};

/// Active tab of the Multi-Board Assembly Inspector window.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum AssemblyTab {
    #[default]
    BoardsMates,
    Interconnects,
    Erc3d,
    BomPanel,
}

/// Depanelization preference selector for one-click assembly mixed panelization.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum AssemblyPanelPrefer {
    #[default]
    Auto,
    VScore,
    MouseBite,
    Hybrid,
}

impl AssemblyPanelPrefer {
    fn to_core(self) -> DepanelPreference {
        match self {
            Self::Auto => DepanelPreference::Auto,
            Self::VScore => DepanelPreference::VScore,
            Self::MouseBite => DepanelPreference::MouseBite,
            Self::Hybrid => DepanelPreference::Hybrid,
        }
    }
}

/// Loaded multi-board assembly workspace snapshot.
pub struct LoadedAssembly {
    pub path: PathBuf,
    pub spec: AssemblySpec,
    pub projects: BTreeMap<String, Project>,
    pub resolved: ResolvedAssembly,
    pub report: AssemblyCheckReport,
    pub unified_bom: UnifiedAssemblyBom,
}

/// Persistent UI state for the Multi-Board Assembly Inspector window.
pub struct AssemblyInspectorState {
    pub open: bool,
    pub tab: AssemblyTab,
    pub path_input: String,
    pub export_dir_input: String,
    pub panel_prefer: AssemblyPanelPrefer,
    pub panel_include_odb: bool,
    pub loaded: Option<LoadedAssembly>,
    pub panel_preview: Option<MixedPanelSuggestion>,
    pub status_note: Option<String>,
    pub error: Option<String>,
    pub written_files: Vec<String>,
    picking_file: Option<Receiver<Option<PathBuf>>>,
    picking_export_dir: Option<Receiver<Option<PathBuf>>>,
}

impl Default for AssemblyInspectorState {
    fn default() -> Self {
        Self {
            open: false,
            tab: AssemblyTab::BoardsMates,
            path_input: String::new(),
            export_dir_input: String::new(),
            panel_prefer: AssemblyPanelPrefer::Auto,
            panel_include_odb: true,
            loaded: None,
            panel_preview: None,
            status_note: None,
            error: None,
            written_files: Vec::new(),
            picking_file: None,
            picking_export_dir: None,
        }
    }
}

impl AssemblyInspectorState {
    pub fn is_open(&self) -> bool {
        self.open
    }

    pub fn close(&mut self) {
        self.open = false;
    }

    /// Load a `.sparksmith-asm.json` manifest and all referenced child boards,
    /// solving 3D mates, Cross-Board ERC, 3D collisions, and unified BOM.
    pub fn load_manifest(&mut self, asm_path: PathBuf) -> Result<(), String> {
        let loaded = load_assembly(&asm_path)?;
        self.path_input = asm_path.display().to_string();
        if self.export_dir_input.trim().is_empty()
            && let Some(parent) = asm_path.parent()
        {
            self.export_dir_input = parent.join("assembly-out").display().to_string();
        }
        self.loaded = Some(loaded);
        self.panel_preview = None;
        self.error = None;
        self.status_note = Some(format!("Loaded {}", asm_path.display()));
        self.written_files.clear();
        Ok(())
    }

    /// Export unified BOM (`unified-bom.csv`) and wire harness cut-list
    /// (`harness-cut-list.csv`) into `out_dir`.
    pub fn export_unified_bom(&mut self, out_dir: &Path) -> Result<Vec<String>, String> {
        let Some(loaded) = &self.loaded else {
            return Err("Open a .sparksmith-asm.json assembly first".into());
        };
        std::fs::create_dir_all(out_dir)
            .map_err(|e| format!("Could not create '{}': {e}", out_dir.display()))?;
        let mut written = Vec::new();
        let bom_path = out_dir.join("unified-bom.csv");
        std::fs::write(&bom_path, bom::unified_bom_csv(&loaded.unified_bom))
            .map_err(|e| format!("Could not write '{}': {e}", bom_path.display()))?;
        written.push(bom_path.display().to_string());

        if !loaded.unified_bom.harness_wires.is_empty() {
            let cut_path = out_dir.join("harness-cut-list.csv");
            std::fs::write(&cut_path, bom::harness_cut_list_csv(&loaded.unified_bom))
                .map_err(|e| format!("Could not write '{}': {e}", cut_path.display()))?;
            written.push(cut_path.display().to_string());
        }
        self.written_files = written.clone();
        self.error = None;
        Ok(written)
    }

    /// Suggest (preview) a shared mixed-board fabrication panel combining every
    /// board in the loaded assembly.
    pub fn preview_mixed_panel(&mut self) -> Result<&MixedPanelSuggestion, String> {
        let Some(loaded) = &self.loaded else {
            return Err("Open a .sparksmith-asm.json assembly first".into());
        };
        let refs: BTreeMap<String, &Project> = loaded
            .projects
            .iter()
            .map(|(k, v)| (k.clone(), v))
            .collect();
        let req = MixedPanelSuggestRequest {
            prefer_method: self.panel_prefer.to_core(),
            ..Default::default()
        };
        let suggestion = suggest_assembly_panel(&loaded.spec, &refs, Some(&req))?;
        self.panel_preview = Some(suggestion);
        self.error = None;
        self.panel_preview
            .as_ref()
            .ok_or_else(|| "Panel preview unavailable".into())
    }

    /// One-click Panelize Assembly (Mixed Panel): suggests (if not already
    /// previewed) and writes merged Gerber X2, Excellon, optional ODB++
    /// `STEP-REPEAT`, unified CPL/BOM, and panel spec JSON into `out_dir`.
    pub fn export_mixed_panel(&mut self, out_dir: &Path) -> Result<Vec<String>, String> {
        if self.panel_preview.is_none() {
            self.preview_mixed_panel()?;
        }
        let Some(loaded) = &self.loaded else {
            return Err("Open a .sparksmith-asm.json assembly first".into());
        };
        let Some(suggestion) = &self.panel_preview else {
            return Err("Run Preview Mixed Panel first".into());
        };
        let refs: BTreeMap<String, &Project> = loaded
            .projects
            .iter()
            .map(|(k, v)| (k.clone(), v))
            .collect();
        let stem = sparksmith_core::fabrication::stem_of(&loaded.spec.name);
        let opts = FabricationOptions {
            outputs: Outputs {
                odb: self.panel_include_odb,
                ..Outputs::default()
            },
            ..FabricationOptions::default()
        };
        let files = generate_assembly_panel(&loaded.spec, &refs, suggestion, &opts, &stem)?;
        let panel_dir = out_dir.join(format!("{stem}-mixed-panel"));
        std::fs::create_dir_all(&panel_dir)
            .map_err(|e| format!("Could not create '{}': {e}", panel_dir.display()))?;
        let mut written = Vec::with_capacity(files.len() + 1);
        for f in &files {
            let p = panel_dir.join(&f.name);
            std::fs::write(&p, &f.bytes)
                .map_err(|e| format!("Could not write '{}': {e}", p.display()))?;
            written.push(p.display().to_string());
        }
        let spec_path = panel_dir.join(format!("{stem}-panel-spec.json"));
        let spec_json = serde_json::to_string_pretty(&suggestion.spec)
            .map_err(|e| format!("Could not serialize panel spec: {e}"))?;
        std::fs::write(&spec_path, spec_json)
            .map_err(|e| format!("Could not write '{}': {e}", spec_path.display()))?;
        written.push(spec_path.display().to_string());
        self.written_files = written.clone();
        self.error = None;
        Ok(written)
    }

    fn poll_pickers(&mut self) {
        if let Some(rx) = &self.picking_file {
            match rx.try_recv() {
                Ok(Some(path)) => {
                    self.picking_file = None;
                    if let Err(e) = self.load_manifest(path) {
                        self.error = Some(e);
                    }
                }
                Ok(None) | Err(TryRecvError::Disconnected) => {
                    self.picking_file = None;
                }
                Err(TryRecvError::Empty) => {}
            }
        }
        if let Some(rx) = &self.picking_export_dir {
            match rx.try_recv() {
                Ok(Some(path)) => {
                    self.picking_export_dir = None;
                    self.export_dir_input = path.display().to_string();
                }
                Ok(None) | Err(TryRecvError::Disconnected) => {
                    self.picking_export_dir = None;
                }
                Err(TryRecvError::Empty) => {}
            }
        }
    }

    fn start_pick_manifest(&mut self, ctx: &egui::Context) {
        if self.picking_file.is_some() {
            return;
        }
        let dialog = rfd::AsyncFileDialog::new()
            .set_title("Open Multi-Board Assembly (.sparksmith-asm.json)")
            .add_filter("Sparksmith Assembly", &["json"]);
        let (tx, rx) = mpsc::channel();
        let wake = ctx.clone();
        if std::thread::Builder::new()
            .name("sparksmith-asm-open".into())
            .spawn(sparksmith_core::library::standards::carried(move || {
                let picked = pollster::block_on(dialog.pick_file()).map(|f| f.path().to_path_buf());
                let _ = tx.send(picked);
                wake.request_repaint();
            }))
            .is_ok()
        {
            self.picking_file = Some(rx);
        }
    }

    fn start_pick_export_dir(&mut self, ctx: &egui::Context) {
        if self.picking_export_dir.is_some() {
            return;
        }
        let dialog = rfd::AsyncFileDialog::new().set_title("Choose assembly output folder");
        let (tx, rx) = mpsc::channel();
        let wake = ctx.clone();
        if std::thread::Builder::new()
            .name("sparksmith-asm-outdir".into())
            .spawn(sparksmith_core::library::standards::carried(move || {
                let picked =
                    pollster::block_on(dialog.pick_folder()).map(|f| f.path().to_path_buf());
                let _ = tx.send(picked);
                wake.request_repaint();
            }))
            .is_ok()
        {
            self.picking_export_dir = Some(rx);
        }
    }
}

/// Load a `.sparksmith-asm.json` manifest and solve all boards, mates, ERC,
/// 3D collisions, and unified BOM.
pub fn load_assembly(asm_path: &Path) -> Result<LoadedAssembly, String> {
    let bytes = std::fs::read(asm_path)
        .map_err(|e| format!("Cannot read assembly '{}': {e}", asm_path.display()))?;
    let spec: AssemblySpec = serde_json::from_slice(&bytes)
        .map_err(|e| format!("Invalid assembly manifest '{}': {e}", asm_path.display()))?;
    spec.validate()?;

    let base_dir = asm_path.parent().unwrap_or_else(|| Path::new("."));
    let mut projects = BTreeMap::new();
    for entry in &spec.boards {
        let p = Path::new(&entry.project_path);
        let full = if p.is_absolute() {
            p.to_path_buf()
        } else {
            base_dir.join(p)
        };
        let editor_file = sparksmith_io::persistence::read_project(&full).map_err(|e| {
            format!(
                "Cannot load board '{}' from '{}': {e}",
                entry.id,
                full.display()
            )
        })?;
        projects.insert(entry.id.clone(), editor_file.project);
    }

    let refs: BTreeMap<String, &Project> = projects.iter().map(|(k, v)| (k.clone(), v)).collect();
    let resolved = ResolvedAssembly::solve(&spec, &refs)?;
    let report = check_assembly(&spec, &refs)?;
    let unified_bom = build_unified_bom(&spec, &refs)?;

    Ok(LoadedAssembly {
        path: asm_path.to_path_buf(),
        spec,
        projects,
        resolved,
        report,
        unified_bom,
    })
}

/// Render the Multi-Board Assembly Inspector window while open.
pub fn assembly_window_ui(ctx: &egui::Context, state: &mut AssemblyInspectorState) {
    if !state.open {
        return;
    }
    state.poll_pickers();
    let closed = ui_kit::Window::new(
        egui::Id::unique("app-multi-board-assembly"),
        "component",
        "Multi-Board Assembly",
    )
    .cards(2.0)
    .show_body(ctx, |ui| {
        if let Some(err) = &state.error {
            kit::refusal_wrapped(ui, err);
        }
        if let Some(note) = &state.status_note {
            kit::note(ui, note);
        }

        kit::row(ui, "Manifest", |ui| {
            kit::text_field(
                ui,
                "assembly-manifest-path",
                &mut state.path_input,
                "Path to .sparksmith-asm.json",
                false,
            );
        });
        let open_style = if state.loaded.is_some() {
            Button::Normal
        } else {
            Button::Primary
        };
        kit::actions(ui, |ui| {
            if ui_kit::button(ui, "Open assembly…", open_style).clicked() {
                state.start_pick_manifest(ctx);
            }
            if ui_kit::button(ui, "Load path", Button::Normal).clicked() {
                let p = state.path_input.trim().to_owned();
                if p.is_empty() {
                    state.error = Some("Enter a .sparksmith-asm.json file path".into());
                } else if let Err(e) = state.load_manifest(PathBuf::from(p)) {
                    state.error = Some(e);
                }
            }
            if let Some(current_path) = state.loaded.as_ref().map(|l| l.path.clone())
                && ui_kit::button(ui, "Refresh", Button::Normal).clicked()
                && let Err(e) = state.load_manifest(current_path)
            {
                state.error = Some(e);
            }
        });

        let Some(loaded_summary) = state.loaded.as_ref().map(|l| {
            (
                l.spec.name.clone(),
                l.spec.description.clone(),
                l.spec.boards.len(),
                l.spec.interconnects.len(),
                l.report.errors().count(),
                l.report.warnings().count(),
                l.report.passed(),
            )
        }) else {
            kit::note(
                ui,
                "Open a .sparksmith-asm.json assembly manifest to inspect 3D board mates, FFC/FPC contact-side pin orientation, wire harnesses, cross-board ERC & 3D clearance checks, unified BOM, and mixed-board panelization.",
            );
            return;
        };

        let (asm_name, desc, board_count, ic_count, err_count, warn_count, passed) = loaded_summary;
        let status_text = if passed && warn_count == 0 {
            "PASS · 0 errors · 0 warnings".to_owned()
        } else if passed {
            format!("PASS with {warn_count} warning(s)")
        } else {
            format!("FAIL · {err_count} error(s) · {warn_count} warning(s)")
        };
        kit::value_row(ui, "Assembly", &asm_name);
        if let Some(d) = desc {
            kit::value_row(ui, "Description", &d);
        }
        kit::value_row(ui, "Verification", &status_text);

        // 4 compact tabs on a single stable row.
        ui.horizontal(|ui| {
            let tab_btn =
                |ui: &mut egui::Ui, current: AssemblyTab, target: AssemblyTab, label: &str| {
                    let style = if current == target {
                        Button::SmallSelected
                    } else {
                        Button::Small
                    };
                    ui_kit::button(ui, label, style).clicked()
                };
            if tab_btn(
                ui,
                state.tab,
                AssemblyTab::BoardsMates,
                &format!("Boards ({board_count})"),
            ) {
                state.tab = AssemblyTab::BoardsMates;
            }
            if tab_btn(
                ui,
                state.tab,
                AssemblyTab::Interconnects,
                &format!("Interconnects ({ic_count})"),
            ) {
                state.tab = AssemblyTab::Interconnects;
            }
            if tab_btn(
                ui,
                state.tab,
                AssemblyTab::Erc3d,
                &format!("ERC & 3D ({err_count}E/{warn_count}W)"),
            ) {
                state.tab = AssemblyTab::Erc3d;
            }
            if tab_btn(ui, state.tab, AssemblyTab::BomPanel, "BOM & Panel") {
                state.tab = AssemblyTab::BomPanel;
            }
        });

        let tab_h = 340.0;
        ui.style_mut().spacing.scroll = egui::style::ScrollStyle::solid();
        egui::ScrollArea::vertical()
            .id_salt("asm-tab-scroll")
            .min_scrolled_height(tab_h)
            .max_height(tab_h)
            .auto_shrink([false, false])
            .show(ui, |ui| {
                ui.set_min_height(tab_h);
                let inner_w = (ui.available_width() - 12.0).max(200.0);
                ui.set_max_width(inner_w);
                match state.tab {
                    AssemblyTab::BoardsMates => {
                        if let Some(loaded) = &state.loaded {
                            render_boards_tab(ui, loaded);
                        }
                    }
                    AssemblyTab::Interconnects => {
                        if let Some(loaded) = &state.loaded {
                            render_interconnects_tab(ui, loaded);
                        }
                    }
                    AssemblyTab::Erc3d => {
                        if let Some(loaded) = &state.loaded {
                            render_erc_tab(ui, loaded);
                        }
                    }
                    AssemblyTab::BomPanel => {
                        render_bom_panel_tab(ctx, ui, state);
                    }
                }
                ui.add_space(8.0);
            });
    });

    if closed {
        state.close();
    }
}

fn render_boards_tab(ui: &mut egui::Ui, loaded: &LoadedAssembly) {
    kit::section(
        ui,
        "asm-boards-tree",
        "Child boards & 3D mate tree",
        true,
        Some(loaded.spec.boards.len()),
        |ui| {
            for entry in &loaded.spec.boards {
                let title = entry.title.as_deref().unwrap_or(entry.id.as_str());
                let prefix = entry.effective_prefix();
                let mate_desc = match &entry.placement {
                    BoardPlacement::Explicit { origin_nm, .. } => format!(
                        "Root / Explicit @ ({:.1}, {:.1}, {:.1}) mm",
                        origin_nm[0].to_mm_f64(),
                        origin_nm[1].to_mm_f64(),
                        origin_nm[2].to_mm_f64(),
                    ),
                    BoardPlacement::Mate(MateConstraint::StackedBoardToBoard {
                        parent_board,
                        parent_connector,
                        child_connector,
                        mated_height_nm,
                        face_to_face,
                        ..
                    }) => format!(
                        "↳ Stacked over {parent_board}.{parent_connector} ↔ {child_connector} @ {:.2} mm{}",
                        mated_height_nm.to_mm_f64(),
                        if *face_to_face { " (face-to-face)" } else { "" },
                    ),
                    BoardPlacement::Mate(MateConstraint::RightAngle {
                        parent_board,
                        parent_connector,
                        child_connector,
                        angle_deg,
                        ..
                    }) => format!(
                        "↳ Right-angle {angle_deg}° on {parent_board}.{parent_connector} ↔ {child_connector}"
                    ),
                    BoardPlacement::Mate(MateConstraint::MountingBossOffset {
                        parent_board,
                        standoff_height_nm,
                        ..
                    }) => format!(
                        "↳ Mounting boss over {parent_board} @ {:.2} mm standoff",
                        standoff_height_nm.to_mm_f64()
                    ),
                };
                kit::value_row(ui, &format!("{prefix} · {title}"), &mate_desc);
                if let Some(rb) = loaded.resolved.boards.get(&entry.id) {
                    let b = &rb.substrate_aabb;
                    kit::note(
                        ui,
                        &format!(
                            "File: {} · 3D AABB: ({:.1}, {:.1}, {:.1})..({:.1}, {:.1}, {:.1}) mm · t={:.2} mm",
                            entry.project_path,
                            b.min[0],
                            b.min[1],
                            b.min[2],
                            b.max[0],
                            b.max[1],
                            b.max[2],
                            rb.thickness_mm,
                        ),
                    );
                }
            }
        },
    );
}

fn render_interconnects_tab(ui: &mut egui::Ui, loaded: &LoadedAssembly) {
    // 1. Board-to-Board links
    let b2bs: Vec<_> = loaded
        .spec
        .interconnects
        .iter()
        .filter_map(|ic| match ic {
            Interconnect::BoardToBoard(b) => Some(b),
            _ => None,
        })
        .collect();
    if !b2bs.is_empty() {
        kit::section(
            ui,
            "asm-ic-b2b",
            "Board-to-Board connectors",
            true,
            Some(b2bs.len()),
            |ui| {
                for b in b2bs {
                    let map_str = match &b.pin_map {
                        PinMapMode::OneToOne => "1:1 straight",
                        PinMapMode::Reversed => "Reversed (1 ↔ N)",
                        PinMapMode::Explicit(_) => "Explicit map",
                    };
                    kit::value_row(
                        ui,
                        &b.id,
                        &format!(
                            "{}.{} ↔ {}.{} ({map_str})",
                            b.board_a, b.connector_a, b.board_b, b.connector_b
                        ),
                    );
                }
            },
        );
    }

    // 2. FFC / FPC flat-flex ribbons with prominent Straight vs FLIPPED! indicator
    if !loaded.report.resolved_ffcs.is_empty() {
        kit::section(
            ui,
            "asm-ic-ffc",
            "FFC / FPC flat-flex ribbons",
            true,
            Some(loaded.report.resolved_ffcs.len()),
            |ui| {
                for ffc in &loaded.report.resolved_ffcs {
                    let pin_order_badge = match ffc.pin_order {
                        FfcPinOrder::Straight => "Straight (Pin 1 → Pin 1)",
                        FfcPinOrder::Flipped => "FLIPPED! (Pin 1 → Pin N)",
                    };
                    let cable_type = match ffc.cable_type {
                        FfcCableType::SameSideTypeA => "Type-A (same-side)",
                        FfcCableType::OppositeSideTypeD => "Type-D (opposite-side)",
                    };
                    let side_str = |s: ContactSide| match s {
                        ContactSide::TopContact => "Top",
                        ContactSide::BottomContact => "Bottom",
                    };
                    let fold_str = match ffc.fold_topology {
                        FfcFoldTopology::StraightOrSBend => "Straight / S-bend",
                        FfcFoldTopology::UFold180 => "180° U-fold",
                        FfcFoldTopology::LBend90 => "90° L-bend",
                    };
                    kit::value_row(
                        ui,
                        &format!("{} ({}-pin {:.2} mm)", ffc.id, ffc.pin_count, ffc.pitch_mm),
                        &format!("{pin_order_badge} · {cable_type}"),
                    );
                    if ffc.pin_order == FfcPinOrder::Flipped {
                        kit::warning_row(
                            ui,
                            &format!(
                                "FLIPPED! Pin 1 maps to Pin {} ({} → {}, {}). Verify connector contact side or switch Type-A / Type-D cable.",
                                ffc.pin_count,
                                side_str(ffc.contact_side_a),
                                side_str(ffc.contact_side_b),
                                fold_str,
                            ),
                        );
                    }
                    let bend_str = match ffc.effective_bend_radius_mm {
                        Some(r) => format!("R={r:.2} mm (min {:.2} mm)", ffc.min_bend_radius_mm),
                        None => "Flat (no bend)".into(),
                    };
                    kit::note(
                        ui,
                        &format!(
                            "Contacts: {} → {} · Fold: {fold_str} · Cut length: {:.1} mm (span {:.1} mm) · {bend_str}",
                            side_str(ffc.contact_side_a),
                            side_str(ffc.contact_side_b),
                            ffc.effective_length_mm,
                            ffc.span_mm,
                        ),
                    );
                    if !ffc.explanation.is_empty() {
                        kit::note(ui, &ffc.explanation);
                    }
                }
            },
        );
    }

    // 3. Wire harnesses & cut lengths
    if !loaded.report.resolved_harnesses.is_empty() {
        kit::section(
            ui,
            "asm-ic-harness",
            "Wire harnesses & cut lengths",
            true,
            Some(loaded.report.resolved_harnesses.len()),
            |ui| {
                for h in &loaded.report.resolved_harnesses {
                    kit::value_row(
                        ui,
                        &h.id,
                        &format!(
                            "{} wire(s) · total {:.1} mm",
                            h.wires.len(),
                            h.total_wire_length_mm
                        ),
                    );
                    for w in &h.wires {
                        let gauge = format!("{} AWG", w.awg);
                        let color = if w.color.is_empty() {
                            "—"
                        } else {
                            w.color.as_str()
                        };
                        kit::note(
                            ui,
                            &format!(
                                "  {} · {}.{}:{} ↔ {}.{}:{} · {gauge} {color} · cut {:.1} mm",
                                w.wire_id,
                                w.from_board,
                                w.from_connector,
                                w.from_pin,
                                w.to_board,
                                w.to_connector,
                                w.to_pin,
                                w.cut_length_mm,
                            ),
                        );
                    }
                }
            },
        );
    }

    if loaded.spec.interconnects.is_empty() {
        kit::note(ui, "No interconnects declared in this assembly manifest.");
    }
}

fn render_erc_tab(ui: &mut egui::Ui, loaded: &LoadedAssembly) {
    let errors: Vec<_> = loaded.report.errors().collect();
    let warnings: Vec<_> = loaded.report.warnings().collect();

    kit::section(
        ui,
        "asm-erc-errors",
        "Errors",
        true,
        Some(errors.len()),
        |ui| {
            if errors.is_empty() {
                kit::note(ui, "No cross-board ERC or 3D collision errors.");
            } else {
                for f in errors {
                    let mut text = format!("[{}] {}", f.code, f.message);
                    if let Some(at) = f.at_mm {
                        text.push_str(&format!(" @ ({:.2}, {:.2}, {:.2}) mm", at[0], at[1], at[2]));
                    }
                    kit::refusal_wrapped(ui, &text);
                    if let Some(hint) = &f.hint {
                        kit::note(ui, &format!("  Hint: {hint}"));
                    }
                }
            }
        },
    );

    kit::section(
        ui,
        "asm-erc-warnings",
        "Warnings",
        true,
        Some(warnings.len()),
        |ui| {
            if warnings.is_empty() {
                kit::note(ui, "No warnings.");
            } else {
                for f in warnings {
                    let mut text = format!("[{}] {}", f.code, f.message);
                    if let Some(at) = f.at_mm {
                        text.push_str(&format!(" @ ({:.2}, {:.2}, {:.2}) mm", at[0], at[1], at[2]));
                    }
                    kit::warning_row(ui, &text);
                    if let Some(hint) = &f.hint {
                        kit::note(ui, &format!("  Hint: {hint}"));
                    }
                }
            }
        },
    );

    let _ = FindingSeverity::Error;
    kit::section(
        ui,
        "asm-cross-nets",
        "Cross-board nets",
        false,
        Some(loaded.report.cross_board_nets.len()),
        |ui| {
            for net in &loaded.report.cross_board_nets {
                let members: Vec<String> = net
                    .members
                    .iter()
                    .map(|m| format!("{}:{}", m.board_id, m.net_name))
                    .collect();
                kit::value_row(ui, &net.canonical_name, &members.join(" ↔ "));
            }
        },
    );
}

fn render_bom_panel_tab(
    ctx: &egui::Context,
    ui: &mut egui::Ui,
    state: &mut AssemblyInspectorState,
) {
    kit::section(
        ui,
        "asm-output-dir",
        "Export destination",
        true,
        None,
        |ui| {
            kit::row(ui, "Output folder", |ui| {
                kit::text_field(
                    ui,
                    "asm-export-dir",
                    &mut state.export_dir_input,
                    "Output directory path",
                    false,
                );
            });
            kit::actions(ui, |ui| {
                if ui_kit::button(ui, "Choose folder…", Button::Normal).clicked() {
                    state.start_pick_export_dir(ctx);
                }
            });
        },
    );

    if let Some(loaded) = &state.loaded {
        let line_count = loaded.unified_bom.lines.len();
        let ffc_count = loaded.unified_bom.ffc_ribbons.len();
        let wire_count = loaded.unified_bom.harness_wires.len();
        kit::section(
            ui,
            "asm-bom-export",
            "Unified BOM & Cut-List",
            true,
            Some(line_count),
            |ui| {
                kit::value_row(
                    ui,
                    "Rollup",
                    &format!(
                        "{line_count} BOM lines · {ffc_count} FFC · {wire_count} harness wires"
                    ),
                );
                kit::list_frame(ui, loaded.unified_bom.lines.len(), 6, |ui, idx| {
                    if let Some(line) = loaded.unified_bom.lines.get(idx) {
                        let t = sparksmith_ui::theme::Tokens::get();
                        let part = if line.mpn.is_empty() {
                            line.value.as_str()
                        } else {
                            line.mpn.as_str()
                        };
                        let refs = line.designators.join(", ");
                        let summary =
                            format!("{}× {} ({}) · {}", line.quantity, part, line.package, refs);
                        let resp = ui.add(
                            egui::Label::new(
                                egui::RichText::new(&summary)
                                    .font(egui::FontId::proportional(t.font_small))
                                    .color(t.form_ink),
                            )
                            .truncate(),
                        );
                        resp.on_hover_text(format!(
                            "{}× {} ({})\nDesignators ({}): {}",
                            line.quantity,
                            part,
                            line.package,
                            line.designators.len(),
                            refs
                        ));
                    }
                });
            },
        );
    }

    kit::actions(ui, |ui| {
        if ui_kit::button(ui, "Export Unified BOM & Cut-List", Button::Normal).clicked() {
            let out_dir = PathBuf::from(state.export_dir_input.trim());
            if out_dir.as_os_str().is_empty() {
                state.error = Some("Choose an output folder first".into());
            } else {
                match state.export_unified_bom(&out_dir) {
                    Ok(files) => {
                        toast::post(
                            ctx,
                            Level::Ok,
                            format!("Wrote {} assembly BOM file(s)", files.len()),
                            Vec::new(),
                        );
                        state.status_note = Some(format!(
                            "Exported {} BOM/cut-list file(s) to {}",
                            files.len(),
                            out_dir.display()
                        ));
                    }
                    Err(e) => state.error = Some(e),
                }
            }
        }
    });

    kit::section(
        ui,
        "asm-mixed-panel",
        "Mixed-board panelization",
        true,
        None,
        |ui| {
            let prefs = [
                (AssemblyPanelPrefer::Auto, "Auto".to_owned()),
                (AssemblyPanelPrefer::VScore, "V-Score".to_owned()),
                (AssemblyPanelPrefer::MouseBite, "Mouse-Bite".to_owned()),
                (AssemblyPanelPrefer::Hybrid, "Hybrid".to_owned()),
            ];
            kit::choice_row(ui, "Depanelization", &mut state.panel_prefer, &prefs);
            kit::check_row(
                ui,
                "Include ODB++ v8.1 STEP-REPEAT",
                &mut state.panel_include_odb,
            );
            if let Some(s) = &state.panel_preview {
                let util = f64::from(s.utilization_ppm) / 10_000.0;
                kit::value_row(
                    ui,
                    "Preview",
                    &format!(
                        "{:.1} × {:.1} mm · {} boards ({} slots) · {:.1}% util · {} V-score / {} tabs",
                        s.panel_width_nm.to_mm_f64(),
                        s.panel_height_nm.to_mm_f64(),
                        s.distinct_boards,
                        s.unit_count,
                        util,
                        s.resolved.vscores.len(),
                        s.resolved.mouse_bite_holes.len(),
                    ),
                );
            }
            kit::actions(ui, |ui| {
                if ui_kit::button(ui, "Preview Mixed Panel", Button::Normal).clicked()
                    && let Err(e) = state.preview_mixed_panel()
                {
                    state.error = Some(e);
                }
                if ui_kit::button(ui, "Panelize Assembly (Mixed Panel)", Button::Primary).clicked()
                {
                    let out_dir = PathBuf::from(state.export_dir_input.trim());
                    if out_dir.as_os_str().is_empty() {
                        state.error = Some("Choose an output folder first".into());
                    } else {
                        match state.export_mixed_panel(&out_dir) {
                            Ok(files) => {
                                toast::post(
                                    ctx,
                                    Level::Ok,
                                    format!("Wrote {} mixed-panel files", files.len()),
                                    Vec::new(),
                                );
                                state.status_note = Some(format!(
                                    "Panelized assembly: {} files written",
                                    files.len()
                                ));
                            }
                            Err(e) => state.error = Some(e),
                        }
                    }
                }
            });
        },
    );

    if !state.written_files.is_empty() {
        kit::section(
            ui,
            "asm-written-files",
            "Written files",
            true,
            Some(state.written_files.len()),
            |ui| {
                kit::list_frame(ui, state.written_files.len(), 8, |ui, idx| {
                    if let Some(f) = state.written_files.get(idx) {
                        kit::summary_row(ui, f, None);
                    }
                });
            },
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sparksmith_assembly::{BoardEntry, BoardPlacement};
    use sparksmith_core::Engine;
    use sparksmith_core::format::{EditorFile, FILE_VERSION};
    use sparksmith_core::units::{Angle, Nm};

    type TestResult = Result<(), Box<dyn std::error::Error>>;

    #[test]
    fn assembly_inspector_loads_exports_bom_and_panelizes_assembly() -> TestResult {
        let dir = tempfile::tempdir()?;
        let p1 = dir.path().join("main.sparksmith");
        let p2 = dir.path().join("ui.sparksmith");
        let asm_path = dir.path().join("system.sparksmith-asm.json");
        let out_dir = dir.path().join("out");

        let mut e1 = Engine::demo()?.project().clone();
        e1.board_size = [50.0, 40.0];
        let mut e2 = Engine::demo()?.project().clone();
        e2.board_size = [30.0, 20.0];
        sparksmith_io::persistence::write_project(
            &p1,
            &EditorFile {
                version: FILE_VERSION,
                project: e1,
                drafts: Default::default(),
            },
        )?;
        sparksmith_io::persistence::write_project(
            &p2,
            &EditorFile {
                version: FILE_VERSION,
                project: e2,
                drafts: Default::default(),
            },
        )?;

        let spec = AssemblySpec {
            schema_version: 1,
            name: "sensor-rig".into(),
            description: Some("Mainboard + UI daughterboard".into()),
            boards: vec![
                BoardEntry {
                    id: "main".into(),
                    title: Some("Mainboard".into()),
                    prefix: Some("B1".into()),
                    project_path: "main.sparksmith".into(),
                    placement: BoardPlacement::Explicit {
                        origin_nm: [Nm::ZERO; 3],
                        rotation_mdeg: [Angle::ZERO; 3],
                    },
                    thickness_override_nm: None,
                },
                BoardEntry {
                    id: "ui".into(),
                    title: Some("UI Board".into()),
                    prefix: Some("B2".into()),
                    project_path: "ui.sparksmith".into(),
                    placement: BoardPlacement::Explicit {
                        origin_nm: [Nm::new(70_000_000)?, Nm::ZERO, Nm::ZERO],
                        rotation_mdeg: [Angle::ZERO; 3],
                    },
                    thickness_override_nm: None,
                },
            ],
            linked_mechanical: None,
            interconnects: Vec::new(),
            min_clearance_nm: None,
            panel_defaults: None,
        };
        std::fs::write(&asm_path, serde_json::to_string_pretty(&spec)?)?;

        let mut state = AssemblyInspectorState {
            open: true,
            ..Default::default()
        };
        state.load_manifest(asm_path)?;
        assert!(state.loaded.is_some());

        let bom_files = state.export_unified_bom(&out_dir)?;
        assert!(!bom_files.is_empty());
        assert!(out_dir.join("unified-bom.csv").is_file());

        let panel_files = state.export_mixed_panel(&out_dir)?;
        assert!(!panel_files.is_empty());
        assert!(
            out_dir
                .join("sensor-rig-mixed-panel/sensor-rig-odb.tgz")
                .is_file()
        );
        assert!(
            out_dir
                .join("sensor-rig-mixed-panel/sensor-rig-bom.csv")
                .is_file()
        );

        // Exercise all 4 UI tabs in headless egui without panicking.
        let ctx = egui::Context::default();
        for tab in [
            AssemblyTab::BoardsMates,
            AssemblyTab::Interconnects,
            AssemblyTab::Erc3d,
            AssemblyTab::BomPanel,
        ] {
            state.tab = tab;
            let _ = crate::test_frame::run(&ctx, egui::RawInput::default(), |ui| {
                assembly_window_ui(ui.ctx(), &mut state);
            });
        }
        Ok(())
    }
}
