//! Organizations, Holistic Project Switcher, Rolled-Up Project BOM Table & CSV
//! Export, and 3-Way EU Sovereign AI Privacy Mode Toggle with `locked_sovereign`
//! Lock Badge (contract 1.12).
//!
//! Offline-first & zero-account invariant:
//! - Completely hidden and unobtrusive when offline or unsigned-in.
use crate::kit;
use egui::{Color32, CornerRadius, FontId, Sense, Stroke, StrokeKind, Ui, vec2};
use sparksmith_assist::hub_org::{
    BoardSlug, OrgDetailReply, OrgSummary, ProjectDetail, RolledUpBom, RolledUpBomLine,
};
use sparksmith_assist::hub_review::{AiPrivacyMode, ProjectAiPreferences};
use sparksmith_assist::project_sync::{SyncHash, SyncProjectRef};
use sparksmith_ui::theme::Tokens;
use sparksmith_ui::ui_kit::{self, Button};

/// Filter mode for the rolled-up project BOM table.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum BomFitFilter {
    #[default]
    All,
    FittedOnly,
    DnpOnly,
}

/// Actions emitted by the Organization / Project / AI Privacy Mode UI.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ProgramHubAction {
    RefreshOrgs,
    SelectOrg {
        org_slug: String,
    },
    SyncBoardToOrg {
        org_slug: String,
    },
    OpenTeamFiles {
        org_slug: String,
        org_name: String,
    },
    SelectProject {
        project: SyncProjectRef,
    },
    OpenProjectBoard {
        project: SyncProjectRef,
        board: BoardSlug,
        revision: Option<SyncHash>,
    },
    RefreshBom {
        project: SyncProjectRef,
    },
    ExportBomCsv {
        project: SyncProjectRef,
    },
    SetAccountAiMode(AiPrivacyMode),
    SetProjectAiMode(Option<AiPrivacyMode>),
}

/// State of the Organization & Holistic Project Switcher and AI Privacy Mode panel.
#[derive(Clone, Debug, Default)]
pub struct ProgramHubState {
    pub signed_in: bool,
    pub orgs: Vec<OrgSummary>,
    pub selected_org_slug: Option<String>,
    pub org_detail: Option<OrgDetailReply>,
    pub selected_project: Option<SyncProjectRef>,
    pub project_detail: Option<ProjectDetail>,
    pub rolled_up_bom: Option<RolledUpBom>,
    pub bom_filter: BomFitFilter,
    pub bom_search: String,
    pub account_ai_mode: AiPrivacyMode,
    /// True when the account's plan locks AI routing to EU Sovereign only.
    pub plan_locked_sovereign: bool,
    /// Optional explicit allow-list of mode slugs (`"eu-sovereign"`,
    /// `"eu-hybrid"`, `"frontier"`) permitted by the account's plan.
    pub allowed_ai_modes: Vec<String>,
    pub project_ai_prefs: Option<ProjectAiPreferences>,
    pub active_project_label: Option<String>,
    pub busy: bool,
    pub status_message: Option<String>,
    pub error_message: Option<String>,
}

impl ProgramHubState {
    pub fn is_offline(&self) -> bool {
        !self.signed_in
    }

    /// Effective AI privacy mode respecting a project's `locked_sovereign` lock
    /// and the account's `plan_locked_sovereign` lock.
    #[allow(dead_code)]
    pub fn effective_ai_mode(&self) -> AiPrivacyMode {
        if self.plan_locked_sovereign {
            return AiPrivacyMode::EuSovereign;
        }
        if let Some(proj) = self.project_ai_prefs {
            if proj.locked_sovereign {
                AiPrivacyMode::EuSovereign
            } else {
                proj.effective_ai_mode
            }
        } else {
            self.account_ai_mode
        }
    }

    /// Whether `mode` is allowed under both project and plan locks.
    pub fn is_mode_allowed(&self, mode: AiPrivacyMode) -> bool {
        if (self.is_project_sovereign_locked() || self.plan_locked_sovereign)
            && mode != AiPrivacyMode::EuSovereign
        {
            return false;
        }
        if !self.allowed_ai_modes.is_empty() {
            return self.allowed_ai_modes.iter().any(|m| m == mode.as_str());
        }
        true
    }

    /// Whether any AI mode is locked by the account's plan.
    pub fn has_plan_mode_restriction(&self) -> bool {
        self.plan_locked_sovereign
            || (!self.allowed_ai_modes.is_empty()
                && AiPrivacyMode::ALL
                    .iter()
                    .any(|&m| !self.allowed_ai_modes.iter().any(|a| a == m.as_str())))
    }

    /// Whether the currently open Hub-linked project enforces EU Sovereign lock.
    pub fn is_project_sovereign_locked(&self) -> bool {
        self.project_ai_prefs
            .is_some_and(|prefs| prefs.locked_sovereign)
    }
}

/// Format a [`RolledUpBom`] into RFC 4180 CSV text suitable for local export
/// when the server CSV endpoint is not called directly.
#[allow(dead_code)]
pub fn format_rolled_up_bom_csv(bom: &RolledUpBom) -> String {
    let mut out = String::from("key,part,summary,fitted,total_quantity,boards\n");
    for line in &bom.lines {
        let boards_desc = format_boards_cell(line);
        let fitted = if line.fitted { "true" } else { "false" };
        let part = line.part.as_deref().unwrap_or("");
        out.push_str(&csv_escape(&line.key));
        out.push(',');
        out.push_str(&csv_escape(part));
        out.push(',');
        out.push_str(&csv_escape(&line.summary));
        out.push(',');
        out.push_str(fitted);
        out.push(',');
        out.push_str(&line.total_quantity.to_string());
        out.push(',');
        out.push_str(&csv_escape(&boards_desc));
        out.push('\n');
    }
    out
}

#[allow(dead_code)]
fn csv_escape(field: &str) -> String {
    if field.contains([',', '"', '\n', '\r']) {
        format!("\"{}\"", field.replace('"', "\"\""))
    } else {
        field.to_owned()
    }
}

fn format_boards_cell(line: &RolledUpBomLine) -> String {
    line.boards
        .iter()
        .map(|b| {
            let role = if b.board_role.is_empty() {
                b.board.as_str()
            } else {
                b.board_role.as_str()
            };
            let des = b.designators.join(", ");
            format!(
                "{role} (×{} unit, {} ea): {des}",
                b.quantity_per_unit, b.board_quantity
            )
        })
        .collect::<Vec<_>>()
        .join("; ")
}

/// Render the 3-way EU Sovereign AI Privacy Mode toggle with `locked_sovereign`
/// lock badge.
///
/// Silent when `state.is_offline()`.
pub fn ai_privacy_mode_ui(ui: &mut Ui, state: &mut ProgramHubState) -> Vec<ProgramHubAction> {
    let mut actions = Vec::new();
    if state.is_offline() {
        return actions;
    }
    kit::section(
        ui,
        "hub-ai-privacy-mode",
        "AI Privacy Mode",
        true,
        None,
        |ui| {
            if state.is_project_sovereign_locked() {
                paint_lock_badge(ui, "Locked: EU Sovereign");
                if let Some(proj) = &state.active_project_label {
                    kit::note(
                        ui,
                        &format!(
                            "Hub project {proj} is hard-locked to EU Sovereign routing. All AI requests for this project run exclusively on EU Sovereign infrastructure."
                        ),
                    );
                } else {
                    kit::note(
                        ui,
                        "This Hub-linked project is hard-locked to EU Sovereign routing.",
                    );
                }
            }

            let locked = state.is_project_sovereign_locked();
            let plan_restricted = state.has_plan_mode_restriction();
            let current = state.account_ai_mode;
            ui.horizontal_wrapped(|ui| {
                for mode in AiPrivacyMode::ALL {
                    let allowed = state.is_mode_allowed(mode);
                    let active = if locked || state.plan_locked_sovereign {
                        mode == AiPrivacyMode::EuSovereign
                    } else {
                        current == mode
                    };
                    let enabled = !state.busy && allowed;
                    let style = if active {
                        Button::Primary
                    } else {
                        Button::Enabled(enabled)
                    };
                    let mut resp = ui_kit::button(ui, mode.display_label(), style);
                    if !allowed && !locked {
                        resp = resp.on_disabled_hover_text(
                            "Requires Personal or Team — manage on hub.sparksmith.io",
                        );
                    }
                    if resp.clicked() && enabled && mode != state.account_ai_mode {
                        state.account_ai_mode = mode;
                        actions.push(ProgramHubAction::SetAccountAiMode(mode));
                    }
                }
            });
            if plan_restricted {
                ui.add_space(4.0);
                ui.horizontal_wrapped(|ui| {
                    kit::note(ui, "Requires Personal or Team — manage on");
                    ui.hyperlink_to(
                        egui::RichText::new("hub.sparksmith.io").small(),
                        "https://hub.sparksmith.io/account",
                    );
                });
            }

            if let Some(prefs) = state.project_ai_prefs
                && prefs.can_edit
            {
                ui.add_space(4.0);
                kit::actions(ui, |ui| {
                    if prefs.locked_sovereign {
                        if ui_kit::button(ui, "Inherit account mode", Button::Enabled(!state.busy))
                            .clicked()
                        {
                            actions.push(ProgramHubAction::SetProjectAiMode(None));
                        }
                    } else if ui_kit::button(
                        ui,
                        "Lock project to EU Sovereign",
                        Button::Enabled(!state.busy),
                    )
                    .clicked()
                    {
                        actions.push(ProgramHubAction::SetProjectAiMode(Some(
                            AiPrivacyMode::EuSovereign,
                        )));
                    }
                });
            }
        },
    );
    actions
}

fn paint_lock_badge(ui: &mut Ui, text: &str) {
    let fill = Color32::from_rgb(30, 64, 175);
    let galley =
        ui.painter()
            .layout_no_wrap(text.to_owned(), FontId::proportional(11.0), Color32::WHITE);
    let (rect, _) = ui.allocate_exact_size(galley.size() + vec2(14.0, 6.0), Sense::hover());
    ui.painter().rect(
        rect,
        CornerRadius::same(4),
        fill,
        Stroke::new(1.0, Tokens::get().border),
        StrokeKind::Inside,
    );
    ui.painter()
        .galley(rect.min + vec2(7.0, 3.0), galley, Color32::WHITE);
}

/// Render the rolled-up project BOM table and CSV export action.
///
/// Silent when `state.is_offline()`.
pub fn rolled_up_bom_ui(ui: &mut Ui, state: &mut ProgramHubState) -> Vec<ProgramHubAction> {
    let mut actions = Vec::new();
    if state.is_offline() {
        return actions;
    }
    let Some(bom) = state.rolled_up_bom.clone() else {
        return actions;
    };
    let Some(project) = state.selected_project.clone() else {
        return actions;
    };

    kit::section(
        ui,
        "hub-project-rolled-up-bom",
        "Rolled-Up Project BOM",
        true,
        Some(bom.lines.len()),
        |ui| {
            kit::note(
                ui,
                &format!(
                    "Project {} · {} boards · {} unique lines · {} total fitted parts",
                    bom.project, bom.boards_included, bom.unique_lines, bom.total_fitted_parts
                ),
            );
            let filter_opts = [
                (BomFitFilter::All, "All parts".to_owned()),
                (BomFitFilter::FittedOnly, "Fitted only".to_owned()),
                (BomFitFilter::DnpOnly, "DNP only".to_owned()),
            ];
            kit::choice_row(ui, "Filter", &mut state.bom_filter, &filter_opts);
            ui.add(
                egui::TextEdit::singleline(&mut state.bom_search)
                    .hint_text("Filter by part, summary, board, or designator…"),
            );
            kit::actions(ui, |ui| {
                if ui_kit::button(ui, "Refresh BOM", Button::Enabled(!state.busy)).clicked() {
                    actions.push(ProgramHubAction::RefreshBom {
                        project: project.clone(),
                    });
                }
                if ui_kit::button(ui, "Export CSV", Button::Enabled(!state.busy)).clicked() {
                    actions.push(ProgramHubAction::ExportBomCsv {
                        project: project.clone(),
                    });
                }
            });

            let needle = state.bom_search.trim().to_ascii_lowercase();
            let filtered: Vec<&RolledUpBomLine> = bom
                .lines
                .iter()
                .filter(|line| match state.bom_filter {
                    BomFitFilter::All => true,
                    BomFitFilter::FittedOnly => line.fitted,
                    BomFitFilter::DnpOnly => !line.fitted,
                })
                .filter(|line| {
                    if needle.is_empty() {
                        return true;
                    }
                    line.summary.to_ascii_lowercase().contains(&needle)
                        || line
                            .part
                            .as_deref()
                            .is_some_and(|p| p.to_ascii_lowercase().contains(&needle))
                        || line.key.to_ascii_lowercase().contains(&needle)
                        || line.boards.iter().any(|b| {
                            b.board.as_str().to_ascii_lowercase().contains(&needle)
                                || b.board_role.to_ascii_lowercase().contains(&needle)
                                || b.designators
                                    .iter()
                                    .any(|d| d.to_ascii_lowercase().contains(&needle))
                        })
                })
                .collect();

            if filtered.is_empty() {
                kit::note(ui, "No BOM lines match the filter.");
            } else {
                egui::Grid::new("hub-rolled-up-bom-grid")
                    .striped(true)
                    .num_columns(4)
                    .show(ui, |ui| {
                        ui.label("Part / Summary");
                        ui.label("Qty");
                        ui.label("Fit");
                        ui.label("Boards & Designators");
                        ui.end_row();
                        for line in filtered {
                            let label = match &line.part {
                                Some(part) if !line.summary.is_empty() => {
                                    format!("{} ({part})", line.summary)
                                }
                                Some(part) => part.clone(),
                                None => line.summary.clone(),
                            };
                            ui.label(label);
                            ui.label(line.total_quantity.to_string());
                            ui.label(if line.fitted { "Fitted" } else { "DNP" });
                            ui.label(format_boards_cell(line));
                            ui.end_row();
                        }
                    });
            }
        },
    );
    actions
}

/// Full Organization & Holistic Project Switcher + Rolled-Up BOM + AI Privacy
/// Mode panel.
///
/// Completely hidden when `state.is_offline()`.
pub fn program_hub_panel_ui(ui: &mut Ui, state: &mut ProgramHubState) -> Vec<ProgramHubAction> {
    let mut actions = Vec::new();
    if state.is_offline() {
        return actions;
    }

    if let Some(err) = &state.error_message {
        kit::refusal_wrapped(ui, err);
    }
    if let Some(msg) = &state.status_message {
        kit::note(ui, msg);
    }

    actions.extend(ai_privacy_mode_ui(ui, state));

    kit::section(
        ui,
        "hub-orgs-switcher",
        "Organizations & Projects",
        true,
        Some(state.orgs.len()),
        |ui| {
            kit::actions(ui, |ui| {
                if ui_kit::button(ui, "Refresh organizations", Button::Enabled(!state.busy))
                    .clicked()
                {
                    actions.push(ProgramHubAction::RefreshOrgs);
                }
            });
            if state.orgs.is_empty() {
                kit::note(
                    ui,
                    "No organizations loaded yet. Organizations group shared projects, boards, and cross-company reviewers.",
                );
            } else {
                for org in &state.orgs {
                    let selected = state.selected_org_slug.as_deref() == Some(org.slug.as_str());
                    let proj_word = if org.project_count == 1 {
                        "project"
                    } else {
                        "projects"
                    };
                    let summary = format!(
                        "{} (/{}) · {} · {} {proj_word} · {}/{} editor seats (reviewers free)",
                        org.name,
                        org.slug,
                        org.role.as_str(),
                        org.project_count,
                        org.editor_seats_used,
                        org.editor_seats_limit
                    );
                    ui.push_id(&org.slug, |ui| {
                        let btn = if selected { "Active" } else { "Switch" };
                        if kit::summary_row(ui, &summary, (!state.busy).then_some(btn)) {
                            state.selected_org_slug = Some(org.slug.clone());
                            actions.push(ProgramHubAction::SelectOrg {
                                org_slug: org.slug.clone(),
                            });
                        }
                    });
                }
            }

            if let Some(detail) = state.org_detail.clone() {
                ui.add_space(6.0);
                ui_kit::section_heading(ui, &format!("Projects in {}", detail.org.name));
                kit::actions(ui, |ui| {
                    if ui_kit::button(
                        ui,
                        format!("Sync current board to {}", detail.org.name),
                        Button::Primary,
                    )
                    .clicked()
                    {
                        actions.push(ProgramHubAction::SyncBoardToOrg {
                            org_slug: detail.org.slug.clone(),
                        });
                    }
                    if ui_kit::button(ui, "Team Files…", Button::Enabled(!state.busy)).clicked() {
                        actions.push(ProgramHubAction::OpenTeamFiles {
                            org_slug: detail.org.slug.clone(),
                            org_name: detail.org.name.clone(),
                        });
                    }
                });
                if detail.projects.is_empty() {
                    kit::note(ui, "No projects in this organization yet.");
                } else {
                    for proj in &detail.projects {
                        let selected = state.selected_project.as_ref() == Some(&proj.project);
                        let summary = format!(
                            "{} ({}/{}) · {} boards · {} members · {} docs",
                            proj.title,
                            proj.project.publisher.as_str(),
                            proj.project.project.as_str(),
                            proj.board_count,
                            proj.member_count,
                            proj.doc_count
                        );
                        ui.push_id(proj.project.project.as_str(), |ui| {
                            let btn = if selected { "Selected" } else { "Open" };
                            if kit::summary_row(ui, &summary, (!state.busy).then_some(btn)) {
                                state.selected_project = Some(proj.project.clone());
                                actions.push(ProgramHubAction::SelectProject {
                                    project: proj.project.clone(),
                                });
                            }
                        });
                    }
                }
            }

            if let Some(project) = state.project_detail.clone() {
                ui.add_space(6.0);
                ui_kit::section_heading(
                    ui,
                    &format!("{} — Boards ({})", project.title, project.boards.len()),
                );
                if !project.description.is_empty() {
                    kit::note(ui, &project.description);
                }
                for board in &project.boards {
                    let slug = board.board.as_str();
                    let role_prefix = if board.role.is_empty() {
                        format!("{} ({slug})", board.title)
                    } else {
                        format!("{} ({slug})", board.role)
                    };
                    let summary = format!(
                        "{role_prefix} · ×{}/unit · {} open notes · {} approved",
                        board.quantity_per_unit, board.open_notes, board.approved_reviews
                    );
                    ui.push_id(slug, |ui| {
                        if kit::summary_row(ui, &summary, (!state.busy).then_some("Open board")) {
                            actions.push(ProgramHubAction::OpenProjectBoard {
                                project: project.project.clone(),
                                board: board.board.clone(),
                                revision: board.latest_sha256,
                            });
                        }
                    });
                }
            }
        },
    );

    actions.extend(rolled_up_bom_ui(ui, state));
    actions
}

#[cfg(test)]
mod tests {
    use super::*;
    use sparksmith_assist::hub_org::{
        BoardSummary, OrgSummary, ProjectDetail, ProjectSummary, RolledUpBomBoard,
    };
    use sparksmith_assist::hub_review::{WorkspaceReviewCounts, WorkspaceRole};
    use sparksmith_assist::project_sync::{SyncEntryName, SyncPublisherSlug, SyncVisibility};

    fn sample_bom() -> RolledUpBom {
        RolledUpBom {
            project: "acme/drone-v2".into(),
            assembly_rev: Some(1),
            boards_included: 2,
            unique_lines: 2,
            total_fitted_parts: 6,
            lines: vec![
                RolledUpBomLine {
                    key: "passives/r-10k-0402".into(),
                    part: Some("passives/r-10k-0402".into()),
                    summary: "10k, 1% 0402".into(),
                    fitted: true,
                    total_quantity: 6,
                    boards: vec![RolledUpBomBoard {
                        board: BoardSlug::main(),
                        board_role: "Main Controller".into(),
                        quantity_per_unit: 1,
                        board_quantity: 2,
                        designators: vec!["R1".into(), "R2".into()],
                    }],
                },
                RolledUpBomLine {
                    key: "test-point".into(),
                    part: None,
                    summary: "DNP Debug Header".into(),
                    fitted: false,
                    total_quantity: 1,
                    boards: vec![RolledUpBomBoard {
                        board: BoardSlug::parse("esc").unwrap_or_else(BoardSlug::main),
                        board_role: "Motor ESC".into(),
                        quantity_per_unit: 4,
                        board_quantity: 1,
                        designators: vec!["J1".into()],
                    }],
                },
            ],
        }
    }

    #[test]
    fn program_hub_is_silent_when_offline() {
        let mut state = ProgramHubState::default();
        assert!(state.is_offline());
        let ctx = egui::Context::default();
        let mut actions = Vec::new();
        let _ = crate::test_frame::run(&ctx, egui::RawInput::default(), |ui| {
            actions = program_hub_panel_ui(ui, &mut state);
        });
        assert!(actions.is_empty());
    }

    #[test]
    fn rolled_up_bom_csv_escapes_commas_and_lists_boards() {
        let csv = format_rolled_up_bom_csv(&sample_bom());
        assert!(csv.starts_with("key,part,summary,fitted,total_quantity,boards\n"));
        assert!(csv.contains("\"10k, 1% 0402\""));
        assert!(csv.contains("Main Controller (×1 unit, 2 ea): R1, R2"));
        assert!(csv.contains(",false,1,"));
    }

    #[test]
    fn locked_sovereign_enforces_eu_sovereign_effective_mode() {
        let mut state = ProgramHubState {
            signed_in: true,
            account_ai_mode: AiPrivacyMode::Frontier,
            project_ai_prefs: Some(ProjectAiPreferences {
                project_ai_mode: Some(AiPrivacyMode::EuSovereign),
                effective_ai_mode: AiPrivacyMode::EuSovereign,
                locked_sovereign: true,
                can_edit: true,
            }),
            active_project_label: Some("acme/flight-ctrl".into()),
            ..Default::default()
        };
        assert!(state.is_project_sovereign_locked());
        assert_eq!(state.effective_ai_mode(), AiPrivacyMode::EuSovereign);

        let ctx = egui::Context::default();
        let _ = crate::test_frame::run(&ctx, egui::RawInput::default(), |ui| {
            let _ = ai_privacy_mode_ui(ui, &mut state);
        });
    }

    #[test]
    fn org_hub_renders_orgs_projects_boards_and_bom() -> Result<(), Box<dyn std::error::Error>> {
        let org = OrgSummary {
            id: 1,
            slug: "acme-hw".into(),
            name: "Acme Hardware".into(),
            role: WorkspaceRole::Owner,
            seats: 3,
            editor_seats_limit: 9,
            editor_seats_used: 2,
            project_count: 1,
            member_count: 2,
            created_at: 1_765_100_000,
            require_e2ee: false,
        };
        let pref = SyncProjectRef {
            publisher: SyncPublisherSlug::parse("acme").ok_or("pub")?,
            project: SyncEntryName::parse("drone-v2").ok_or("proj")?,
        };
        let proj = ProjectSummary {
            project: pref.clone(),
            title: "Drone v2".into(),
            description: "Multi-board UAV".into(),
            visibility: SyncVisibility::Private,
            licence: None,
            org_slug: sparksmith_assist::hub_org::OrgSlug::parse("acme-hw"),
            board_count: 2,
            doc_count: 1,
            member_count: 2,
            open_notes: 2,
            latest_assembly: None,
            updated_at: 1_765_200_000,
        };
        let board = BoardSummary {
            board: BoardSlug::main(),
            title: "Flight Controller".into(),
            role: "Main Controller".into(),
            substrate: sparksmith_assist::hub_org::BoardSubstrateKind::Rigid,
            quantity_per_unit: 1,
            latest_sha256: None,
            latest_uploaded_at: None,
            revisions: 3,
            open_notes: 2,
            approved_reviews: 1,
            latest_reviews: None,
        };
        let mut state = ProgramHubState {
            signed_in: true,
            orgs: vec![org.clone()],
            selected_org_slug: Some("acme-hw".into()),
            org_detail: Some(OrgDetailReply {
                org,
                members: Vec::new(),
                projects: vec![proj],
            }),
            selected_project: Some(pref.clone()),
            project_detail: Some(ProjectDetail {
                project: pref,
                title: "Drone v2".into(),
                description: "Multi-board UAV".into(),
                visibility: SyncVisibility::Private,
                licence: None,
                org_slug: sparksmith_assist::hub_org::OrgSlug::parse("acme-hw"),
                role: WorkspaceRole::Owner,
                boards: vec![board],
                latest_assembly: None,
                members: Vec::new(),
                docs: Vec::new(),
                e2ee_enabled: false,
                ai_mode: None,
                open_notes: 2,
                review_counts: WorkspaceReviewCounts {
                    approved: 1,
                    changes_requested: 0,
                },
                updated_at: 1_765_200_000,
            }),
            rolled_up_bom: Some(sample_bom()),
            ..Default::default()
        };

        let ctx = egui::Context::default();
        let _ = crate::test_frame::run(&ctx, egui::RawInput::default(), |ui| {
            let _ = program_hub_panel_ui(ui, &mut state);
        });
        Ok(())
    }
}
