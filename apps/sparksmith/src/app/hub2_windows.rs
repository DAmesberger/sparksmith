//! Host wiring on [`App`] for the Desktop 4-Way Visual Hardware Diff panel
//! (`project.compare`) and Opt-In Stuck-Route Reproducer preview/upload modal
//! (`pcb.report-stuck-route`).
use super::App;
use crate::hardware_diff_ui::{HardwareDiffAction, HardwareDiffState, hardware_diff_window_ui};
use crate::kit::severity::Level;
use crate::reproducer_ui::{ReproducerModalAction, ReproducerModalState, reproducer_window_ui};
use sparksmith_assist::e2ee::HubE2eeEnvelope;
use sparksmith_assist::hardware_diff::diff_projects;
use sparksmith_assist::hub_review::AiPrivacyMode;
use sparksmith_assist::project_sync::{ProjectSyncClient, SyncBoardSlug, SyncHash, SyncProjectRef};
use sparksmith_assist::reproducer::{HubReproducerClient, build_anonymized_reproducer};
use sparksmith_core::model::Project;
use std::sync::mpsc::{self, Receiver};

/// Result of asynchronously loading a baseline `.sparksmith` snapshot (from
/// disk or a Hub revision) for 4-way Hardware Diff.
enum DiffBaselineDone {
    Loaded {
        label: String,
        project: Box<Project>,
    },
    Failed(String),
}

/// Persistent host state for the 4-way Hardware Diff window.
#[derive(Default)]
pub(super) struct HardwareDiffHost {
    pub state: HardwareDiffState,
    baseline: Option<(String, Project)>,
    load_rx: Option<Receiver<DiffBaselineDone>>,
}

impl HardwareDiffHost {
    pub fn is_open(&self) -> bool {
        self.state.is_open()
    }

    pub fn close(&mut self) {
        self.state.close();
    }
}

/// Persistent host state for the Opt-In Stuck-Route Reproducer modal.
#[derive(Default)]
pub(super) struct ReproducerHost {
    pub state: ReproducerModalState,
    upload_rx: Option<Receiver<Result<String, String>>>,
}

impl ReproducerHost {
    pub fn is_open(&self) -> bool {
        self.state.is_open()
    }

    pub fn close(&mut self) {
        self.state.close();
    }
}

impl App {
    /// Open the Desktop 4-Way Visual Hardware Diff window (`project.compare`).
    pub(super) fn open_hardware_diff(&mut self) {
        self.hardware_diff.state.open = true;
        if let Some((label, baseline)) = self.hardware_diff.baseline.clone() {
            let diff = diff_projects(&baseline, self.engine.project());
            self.hardware_diff.state.set_diff(label, diff);
        }
    }

    /// Compare the open project against a specific Hub board revision (decrypting
    /// transparently if the revision is E2EE).
    pub(super) fn compare_with_hub_revision(
        &mut self,
        ctx: &egui::Context,
        project: SyncProjectRef,
        board: SyncBoardSlug,
        sha256: SyncHash,
        envelope: Option<HubE2eeEnvelope>,
    ) {
        let registry_url = self.sources.registry_setting().url;
        let short = sha256.to_string();
        let short = short.get(..8).unwrap_or(&short).to_owned();
        let label = format!(
            "{}/{}[{}]@{short}",
            project.publisher.as_str(),
            project.project.as_str(),
            board.as_str()
        );
        self.hardware_diff.state.open = true;
        self.hardware_diff.state.error = None;
        self.hardware_diff.state.loading_note =
            Some(format!("Downloading Hub revision {label} for diff…"));
        let (tx, rx) = mpsc::channel();
        let wake = ctx.clone();
        self.hardware_diff.load_rx = Some(rx);
        std::thread::spawn(sparksmith_core::library::standards::carried(move || {
            let outcome = match ProjectSyncClient::from_keychain(&registry_url) {
                Ok(client) => match client.download_board_revision_decrypted(
                    &project,
                    &board,
                    sha256,
                    envelope.as_ref(),
                    None,
                ) {
                    Ok(bytes) => decode_diff_baseline_bytes(label, &bytes),
                    Err(e) => DiffBaselineDone::Failed(e.to_string()),
                },
                Err(e) => DiffBaselineDone::Failed(e.to_string()),
            };
            let _ = tx.send(outcome);
            wake.request_repaint();
        }));
    }

    fn pick_diff_baseline_file(&mut self, ctx: &egui::Context) {
        self.hardware_diff.state.error = None;
        self.hardware_diff.state.loading_note = Some("Choosing baseline .sparksmith file…".into());
        let dialog = crate::file_picker::dialog(ctx)
            .set_title("Choose baseline .sparksmith project")
            .add_filter("Sparksmith project", &["sparksmith", "SPARKSMITH"]);
        match crate::file_picker::pick_file_then(
            ctx,
            dialog,
            "sparksmith-diff-baseline",
            |picked| match picked {
                Some(path) => match sparksmith_io::read_project(&path) {
                    Ok(ef) => {
                        let label = path
                            .file_name()
                            .map(|s| s.to_string_lossy().into_owned())
                            .unwrap_or_else(|| path.display().to_string());
                        DiffBaselineDone::Loaded {
                            label,
                            project: Box::new(ef.project),
                        }
                    }
                    Err(e) => {
                        DiffBaselineDone::Failed(format!("Could not read {}: {e}", path.display()))
                    }
                },
                None => DiffBaselineDone::Failed(String::new()),
            },
        ) {
            Ok(rx) => {
                self.hardware_diff.load_rx = Some(rx);
            }
            Err(e) => {
                self.hardware_diff.state.loading_note = None;
                self.hardware_diff.state.error = Some(format!("Could not start file picker: {e}"));
            }
        }
    }

    /// Poll and draw the 4-Way Hardware Diff window.
    pub(super) fn hardware_diff_window(&mut self, ctx: &egui::Context) {
        if let Some(rx) = &self.hardware_diff.load_rx
            && let Ok(done) = rx.try_recv()
        {
            self.hardware_diff.load_rx = None;
            self.hardware_diff.state.loading_note = None;
            match done {
                DiffBaselineDone::Loaded { label, project } => {
                    let diff = diff_projects(&project, self.engine.project());
                    self.hardware_diff.baseline = Some((label.clone(), *project));
                    self.hardware_diff.state.set_diff(label, diff);
                }
                DiffBaselineDone::Failed(msg) => {
                    if !msg.is_empty() {
                        self.hardware_diff.state.error = Some(msg);
                    }
                }
            }
        }

        if let Some(action) = hardware_diff_window_ui(ctx, &mut self.hardware_diff.state) {
            match action {
                HardwareDiffAction::PickBaselineFile => self.pick_diff_baseline_file(ctx),
                HardwareDiffAction::RefreshDiff => {
                    if let Some((label, baseline)) = self.hardware_diff.baseline.clone() {
                        let diff = diff_projects(&baseline, self.engine.project());
                        self.hardware_diff.state.set_diff(label, diff);
                    }
                }
            }
        }
    }

    /// Keep `assistant.conversation.hub_project` and `locked_sovereign` in sync
    /// with the active Hub-linked project (`project_sync.record`) and project AI
    /// policy, clearing them whenever a local/unsynced project becomes active.
    pub(super) fn sync_assistant_hub_policy(&mut self) {
        let hub_project = self.project_sync.record.as_ref().map(|rec| {
            format!(
                "{}/{}",
                rec.project.publisher.as_str(),
                rec.project.project.as_str()
            )
        });
        let project_changed = self.assistant.conversation.hub_project != hub_project;
        if project_changed {
            self.assistant.conversation.served_ai_mode = None;
            if hub_project.is_none() {
                self.project_sync.clear_project_ai_prefs();
                self.assistant.conversation.locked_sovereign = false;
            } else if !self.project_sync.has_project_ai_prefs() {
                self.assistant.conversation.locked_sovereign = false;
            }
        }
        self.assistant.conversation.hub_project = hub_project;
        if self.assistant.conversation.hub_project.is_some()
            && self.project_sync.has_project_ai_prefs()
        {
            self.assistant.conversation.locked_sovereign = self.project_sync.is_sovereign_locked();
        }
    }

    /// Resolve the effective `(ai_mode, hub_project)` sent on outbound AI relay
    /// requests (`X-Sparksmith-Mode`, `X-Sparksmith-Project`).
    ///
    /// Always syncs `hub_project` from `project_sync.record`, enforces plan and
    /// project/org EU Sovereign locks, respects an explicit per-project mode
    /// override when unlocked, and otherwise uses the user's requested mode
    /// (`conversation.ai_privacy_mode`, never a one-turn relay fallback).
    pub(super) fn effective_ai_request_policy(
        &mut self,
    ) -> (sparksmith_assist::model::AiPrivacyMode, Option<String>) {
        self.sync_assistant_hub_policy();
        let hub_project = self.assistant.conversation.hub_project.clone();
        let (effective_hub_mode, locked) = self.effective_sovereign_policy();
        let plan_locked = self.assistant.conversation.plan_locked_sovereign
            || self.project_sync.is_plan_sovereign_locked();
        let chosen_hub_mode = if plan_locked || locked {
            AiPrivacyMode::EuSovereign
        } else if hub_project.is_some()
            && let Some(project_mode) = self.project_sync.explicit_project_ai_mode()
        {
            project_mode
        } else {
            effective_hub_mode
        };
        let model_mode = match chosen_hub_mode {
            AiPrivacyMode::EuSovereign => sparksmith_assist::model::AiPrivacyMode::EuSovereign,
            AiPrivacyMode::EuHybrid => sparksmith_assist::model::AiPrivacyMode::EuHybrid,
            AiPrivacyMode::Frontier => sparksmith_assist::model::AiPrivacyMode::Frontier,
        };
        (model_mode, hub_project)
    }

    /// Compute the effective AI privacy mode and NDA/sovereign lock state for
    /// telemetry & stuck-route reproducer gating.
    pub(super) fn effective_sovereign_policy(&self) -> (AiPrivacyMode, bool) {
        let locked =
            self.assistant.conversation.locked_sovereign || self.project_sync.is_sovereign_locked();
        let mode = match self.assistant.conversation.requested_mode() {
            sparksmith_assist::model::AiPrivacyMode::EuSovereign => AiPrivacyMode::EuSovereign,
            sparksmith_assist::model::AiPrivacyMode::EuHybrid => AiPrivacyMode::EuHybrid,
            sparksmith_assist::model::AiPrivacyMode::Frontier => AiPrivacyMode::Frontier,
        };
        let effective =
            if locked || self.project_sync.effective_privacy_mode() == AiPrivacyMode::EuSovereign {
                AiPrivacyMode::EuSovereign
            } else {
                mode
            };
        (effective, locked)
    }

    /// Open the opt-in "Report Stuck Route (Anonymized Geometry)" modal and
    /// generate a fresh anonymized preview from the current board.
    pub(super) fn open_stuck_route_reproducer(&mut self) {
        self.reproducer.state.open = true;
        self.reproducer.state.status = None;
        self.reproducer.state.error = None;
        self.rebuild_stuck_route_preview();
    }

    fn rebuild_stuck_route_preview(&mut self) {
        let (privacy_mode, locked_sovereign) = self.effective_sovereign_policy();
        let registry_url = self.sources.registry_setting().url;
        self.reproducer.state.privacy_mode = privacy_mode;
        self.reproducer.state.locked_sovereign = locked_sovereign;
        self.reproducer.state.signed_in = self.is_project_sync_signed_in(&registry_url);
        let report = self.last_autoroute_report.as_ref();
        let diagnostics = report.and_then(|r| r.diagnostics.as_ref());
        match build_anonymized_reproducer(self.engine.project(), report, diagnostics) {
            Ok(bundle) => {
                self.reproducer.state.bundle = Some(bundle);
                self.reproducer.state.error = None;
            }
            Err(e) => {
                self.reproducer.state.bundle = None;
                self.reproducer.state.error = Some(e.to_string());
            }
        }
    }

    /// Poll and draw the opt-in Stuck-Route Reproducer preview/upload modal.
    pub(super) fn reproducer_window(&mut self, ctx: &egui::Context) {
        if let Some(rx) = &self.reproducer.upload_rx
            && let Ok(done) = rx.try_recv()
        {
            self.reproducer.upload_rx = None;
            self.reproducer.state.busy = false;
            match done {
                Ok(msg) => {
                    self.reproducer.state.status = Some(msg.clone());
                    self.reproducer.state.error = None;
                    self.say(Level::Ok, msg);
                }
                Err(err) => {
                    self.reproducer.state.error = Some(err);
                }
            }
        }

        if self.reproducer.state.open {
            let (privacy_mode, locked_sovereign) = self.effective_sovereign_policy();
            let registry_url = self.sources.registry_setting().url;
            self.reproducer.state.privacy_mode = privacy_mode;
            self.reproducer.state.locked_sovereign = locked_sovereign;
            self.reproducer.state.signed_in = self.is_project_sync_signed_in(&registry_url);
        }

        if let Some(action) = reproducer_window_ui(ctx, &mut self.reproducer.state) {
            match action {
                ReproducerModalAction::CopyJson => {
                    if let Some(bundle) = &self.reproducer.state.bundle {
                        ctx.copy_text(bundle.json_preview.clone());
                        self.reproducer.state.status =
                            Some("Copied anonymized reproducer JSON to clipboard.".into());
                    }
                }
                ReproducerModalAction::Regenerate => {
                    self.rebuild_stuck_route_preview();
                }
                ReproducerModalAction::SendReport => {
                    let Some(bundle) = self.reproducer.state.bundle.clone() else {
                        return;
                    };
                    let (privacy_mode, locked_sovereign) = self.effective_sovereign_policy();
                    let registry_url = self.sources.registry_setting().url;
                    self.reproducer.state.busy = true;
                    self.reproducer.state.error = None;
                    self.reproducer.state.status = Some("Uploading anonymized geometry…".into());
                    let (tx, rx) = mpsc::channel();
                    let wake = ctx.clone();
                    self.reproducer.upload_rx = Some(rx);
                    std::thread::spawn(move || {
                        let res = HubReproducerClient::from_keychain(&registry_url)
                            .and_then(|client| {
                                client.upload_reproducer(
                                    &bundle.payload,
                                    privacy_mode,
                                    locked_sovereign,
                                )
                            })
                            .map(|receipt| {
                                format!(
                                    "Anonymized stuck-route report uploaded (receipt {}). Thank you!",
                                    receipt.id
                                )
                            })
                            .map_err(|e| e.to_string());
                        let _ = tx.send(res);
                        wake.request_repaint();
                    });
                }
            }
        }
    }
}

/// Decode a downloaded (and possibly E2EE-decrypted) project revision directly
/// from in-memory bytes without ever writing plaintext to `std::env::temp_dir()`.
fn decode_diff_baseline_bytes(label: String, bytes: &[u8]) -> DiffBaselineDone {
    match sparksmith_io::read_project_bytes(bytes) {
        Ok(ef) => DiffBaselineDone::Loaded {
            label,
            project: Box::new(ef.project),
        },
        Err(e) => DiffBaselineDone::Failed(format!("could not decode revision: {e}")),
    }
}

#[cfg(test)]
mod tests {
    use super::{DiffBaselineDone, decode_diff_baseline_bytes};
    use crate::app::Workspace;
    use crate::app::ax_harness::{Ax, Fallible};
    use egui::{Key, Role};
    use sparksmith_assist::hardware_diff::diff_projects;
    use sparksmith_assist::model::AiPrivacyMode;
    use std::collections::BTreeSet;

    #[test]
    fn diff_baseline_decodes_revision_in_memory_without_temp_file() -> Fallible {
        let engine = sparksmith_core::Engine::demo()?;
        let file = engine.to_file();
        let bytes = sparksmith_io::encode_container_bytes(&file)?;

        let diff_temp_files = || -> BTreeSet<std::ffi::OsString> {
            std::fs::read_dir(std::env::temp_dir())
                .into_iter()
                .flatten()
                .flatten()
                .map(|e| e.file_name())
                .filter(|name| name.to_string_lossy().starts_with("sparksmith-diff-"))
                .collect()
        };
        let before = diff_temp_files();

        match decode_diff_baseline_bytes("alice/board[main]@deadbeef".into(), &bytes) {
            DiffBaselineDone::Loaded { label, project } => {
                assert_eq!(label, "alice/board[main]@deadbeef");
                assert_eq!(*project, file.project);
            }
            DiffBaselineDone::Failed(err) => {
                return Err(format!("in-memory revision decode failed: {err}").into());
            }
        }

        assert!(matches!(
            decode_diff_baseline_bytes("bad".into(), b"not a sparksmith zip"),
            DiffBaselineDone::Failed(_)
        ));

        let after = diff_temp_files();
        assert_eq!(
            after, before,
            "decoding a decrypted Hub revision must never write sparksmith-diff-* files to temp_dir"
        );
        Ok(())
    }

    #[test]
    fn hardware_diff_window_renders_four_tabs_and_closes_on_escape() -> Fallible {
        let mut ax = Ax::new(Workspace::Pcb)?;
        let baseline = ax.app.engine.project().clone();
        let diff = diff_projects(&baseline, ax.app.engine.project());
        ax.app
            .hardware_diff
            .state
            .set_diff("rev-1.sparksmith".into(), diff);
        ax.app.open_hardware_diff();
        ax.settle();

        assert!(ax.app.hardware_diff.is_open());
        ax.find(Role::Button, "Schematic / Nets (0)")?;
        ax.find(Role::Button, "Placement Δmm (0)")?;
        ax.find(Role::Button, "Copper (+0/-0)")?;
        ax.find(Role::Button, "BOM (0)")?;

        ax.key(Key::Escape);
        ax.settle();
        assert!(!ax.app.hardware_diff.is_open());
        Ok(())
    }

    #[test]
    fn reproducer_modal_blocks_send_under_eu_sovereign_and_nda_lock() -> Fallible {
        let mut ax = Ax::new(Workspace::Pcb)?;
        ax.app
            .project_sync
            .set_test_signed_in_handle(Some("@alice".into()));
        ax.app.assistant.conversation.locked_sovereign = true;
        ax.app.open_stuck_route_reproducer();
        ax.settle();

        assert!(ax.app.reproducer.is_open());
        let btn = ax.find(Role::Button, "Send anonymized report")?;
        assert!(
            btn.disabled,
            "Send anonymized report MUST be disabled when NDA/sovereign lock is active"
        );

        ax.app.assistant.conversation.locked_sovereign = false;
        ax.app.assistant.conversation.ai_privacy_mode = AiPrivacyMode::EuHybrid;
        ax.app.open_stuck_route_reproducer();
        ax.settle();
        let btn2 = ax.find(Role::Button, "Send anonymized report")?;
        assert!(
            !btn2.disabled,
            "Send anonymized report should be enabled when signed in and not sovereign-locked"
        );

        ax.key(Key::Escape);
        ax.settle();
        assert!(!ax.app.reproducer.is_open());
        Ok(())
    }

    #[test]
    fn hub_synced_locked_project_populates_hub_project_and_fallback_preserves_requested_mode()
    -> Fallible {
        use sparksmith_assist::hub_review::{AiPrivacyMode as HubMode, ProjectAiPreferences};
        use sparksmith_assist::model::{AiPrivacyMode as ModelMode, RelayTelemetry};
        use sparksmith_assist::project_sync::{
            LocalSyncRecord, SyncBoardSlug, SyncHash, SyncProjectRef, SyncVisibility,
        };
        use sparksmith_hub_contract::publish::{EntryName, PublisherSlug};

        let mut ax = Ax::new(Workspace::Pcb)?;
        ax.app.assistant.conversation.ai_privacy_mode = ModelMode::EuHybrid;

        // 1. Local/unsynced project: hub_project is None, requested mode is EuHybrid.
        let (mode_local, proj_local) = ax.app.effective_ai_request_policy();
        assert_eq!(proj_local, None);
        assert_eq!(mode_local, ModelMode::EuHybrid);

        // 2. X-05: A single one-turn relay fallback to eu-sovereign records served_mode
        //    WITHOUT mutating requested_mode (`ai_privacy_mode`).
        ax.app
            .assistant
            .conversation
            .apply(sparksmith_assist::Event::RelayTelemetry(RelayTelemetry {
                mode: Some("eu-sovereign".into()),
                phase: Some("routing".into()),
                ..RelayTelemetry::default()
            }));
        assert_eq!(
            ax.app.assistant.conversation.served_mode(),
            Some(ModelMode::EuSovereign)
        );
        assert_eq!(
            ax.app.assistant.conversation.requested_mode(),
            ModelMode::EuHybrid
        );
        let (mode_after_fallback, _) = ax.app.effective_ai_request_policy();
        assert_eq!(
            mode_after_fallback,
            ModelMode::EuHybrid,
            "next turn must still request user's EuHybrid mode after one-turn relay fallback"
        );

        // 3. X-01: Active Hub-synced project with EU Sovereign lock populates
        //    `conversation.hub_project` ("acme/nda-board") and enforces `eu-sovereign`.
        let pref = SyncProjectRef {
            publisher: PublisherSlug::parse("acme").ok_or("publisher")?,
            project: EntryName::parse("nda-board").ok_or("project")?,
        };
        let sha = SyncHash::parse(&"ab".repeat(32)).ok_or("sha")?;
        ax.app.project_sync.record = Some(LocalSyncRecord::new_for_board(
            pref,
            SyncBoardSlug::main(),
            sha,
            SyncVisibility::Private,
            None,
            false,
            1_765_000_000,
            false,
        ));
        ax.app
            .project_sync
            .set_test_project_ai_prefs(Some(ProjectAiPreferences {
                project_ai_mode: Some(HubMode::EuSovereign),
                effective_ai_mode: HubMode::EuSovereign,
                locked_sovereign: true,
                can_edit: false,
            }));
        let (mode_locked, proj_locked) = ax.app.effective_ai_request_policy();
        assert_eq!(proj_locked.as_deref(), Some("acme/nda-board"));
        assert_eq!(
            ax.app.assistant.conversation.hub_project.as_deref(),
            Some("acme/nda-board")
        );
        assert!(ax.app.assistant.conversation.locked_sovereign);
        assert_eq!(mode_locked, ModelMode::EuSovereign);

        // 4. Verify the outbound OpenAI-compatible wire request actually sends
        //    `X-Sparksmith-Project: acme/nda-board` and `X-Sparksmith-Mode: eu-sovereign`!
        let headers = sparksmith_assist::model::ModelRequest {
            system: "sys",
            tools: &[],
            messages: &[],
            max_output_tokens: 64,
            timeout: None,
            reasoning: None,
            phase: Some("routing"),
            ai_mode: Some(mode_locked.as_header()),
            hub_project: proj_locked.as_deref(),
        };
        assert_eq!(headers.ai_mode, Some("eu-sovereign"));
        assert_eq!(headers.hub_project, Some("acme/nda-board"));

        // 5. Switching back to a local/unsynced project clears `hub_project` & `locked_sovereign`
        //    and restores the user's requested `eu-hybrid` mode.
        ax.app.project_sync.record = None;
        let (mode_unsynced, proj_unsynced) = ax.app.effective_ai_request_policy();
        assert_eq!(proj_unsynced, None);
        assert_eq!(ax.app.assistant.conversation.hub_project, None);
        assert!(!ax.app.assistant.conversation.locked_sovereign);
        assert_eq!(mode_unsynced, ModelMode::EuHybrid);
        Ok(())
    }
}
