//! Desktop P6 Project Sync window (`project.sync`, `docs/parts-contract.md`,
//! "Projects"): first-sync explicit visibility/licence choice, background
//! preview generation & content-addressed revision upload, 409 divergence
//! handling (downloads account's latest as a separate file, never merges),
//! revision history, verified restore-as-new-file, and visibility switching.
use super::App;
use crate::kit;
use sparksmith_assist::project_sync::{
    LocalSyncRecord, ProjectSyncClient, ProjectSyncStore, SyncEntryName, SyncError, SyncHash,
    SyncOwnerRevision, SyncPage, SyncProjectRef, SyncVisibility, UploadInput, build_contract_bom,
    build_upload, format_bytes, suggest_project_slug,
};
use sparksmith_core::format::EditorFile;
use sparksmith_ui::ui_kit::{self, Button};
use std::path::PathBuf;
use std::sync::mpsc::{self, Receiver};

/// Result of a background project sync worker job.
enum JobDone {
    Refreshed {
        record: Option<LocalSyncRecord>,
        revisions: Vec<SyncOwnerRevision>,
        share_url: Option<String>,
        error: Option<String>,
    },
    Uploaded {
        record: LocalSyncRecord,
        revisions: Vec<SyncOwnerRevision>,
        share_url: Option<String>,
    },
    Diverged {
        message: String,
        revisions: Vec<SyncOwnerRevision>,
        account_copy: Option<PathBuf>,
    },
    Restored {
        path: PathBuf,
        sha256: SyncHash,
    },
    VisibilityChanged {
        visibility: SyncVisibility,
        share_url: Option<String>,
    },
    Failed(String),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum VisibilityChoice {
    Unset,
    Private,
    Public,
    Link,
}

impl VisibilityChoice {
    fn from_sync(v: SyncVisibility) -> Self {
        match v {
            SyncVisibility::Private => Self::Private,
            SyncVisibility::Public => Self::Public,
            SyncVisibility::Link => Self::Link,
        }
    }

    fn to_sync(self) -> Option<SyncVisibility> {
        match self {
            Self::Unset => None,
            Self::Private => Some(SyncVisibility::Private),
            Self::Public => Some(SyncVisibility::Public),
            Self::Link => Some(SyncVisibility::Link),
        }
    }
}

/// State of the Project Sync window (`File › Sync project…` / `project.sync`).
#[derive(Default)]
pub(super) struct ProjectSyncWindow {
    open: bool,
    /// Path of the open file this window was opened for (resets state if the
    /// user opens a different project).
    for_path: Option<PathBuf>,
    /// Local sync state for the open file, if already synced once.
    record: Option<LocalSyncRecord>,
    /// Project slug input (first sync).
    project_slug: String,
    /// Explicit visibility choice (starts `Unset` on first sync so nothing
    /// ever silently defaults to public).
    visibility: Option<VisibilityChoice>,
    /// Licence string (required when Public or Link).
    licence: String,
    /// Offer project file for download on the share page.
    download: bool,
    /// Fetched revision history (newest first).
    revisions: Vec<SyncOwnerRevision>,
    /// Share page URL when visibility is Public or Link.
    share_url: Option<String>,
    /// Separate file downloaded on divergence or restore, ready to open.
    separate_copy: Option<(String, PathBuf)>,
    /// Active background job receiver and status line.
    job: Option<(String, Receiver<JobDone>)>,
    /// Last user-visible error/refusal message.
    error: Option<String>,
    /// Last success confirmation note.
    status: Option<String>,
    #[cfg(test)]
    signed_in_override: Option<bool>,
}

impl ProjectSyncWindow {
    pub(crate) fn is_open(&self) -> bool {
        self.open
    }

    pub(crate) fn close(&mut self) {
        self.open = false;
    }

    fn visibility_choice(&mut self) -> &mut VisibilityChoice {
        self.visibility.get_or_insert(VisibilityChoice::Unset)
    }

    fn reset_for(&mut self, path: Option<PathBuf>) {
        self.for_path = path.clone();
        self.record = None;
        self.revisions.clear();
        self.share_url = None;
        self.separate_copy = None;
        self.error = None;
        self.status = None;
        self.job = None;
        let stem = path
            .as_deref()
            .and_then(|p| p.file_stem())
            .and_then(|s| s.to_str())
            .unwrap_or("board");
        self.project_slug = suggest_project_slug(stem);
        self.visibility = Some(VisibilityChoice::Unset);
        self.licence = "MIT".into();
        self.download = false;

        if let Some(p) = &path
            && let Ok(store_path) = ProjectSyncStore::default_path()
            && let Ok(store) = ProjectSyncStore::load_from(&store_path)
            && let Some(rec) = store.get(p).cloned()
        {
            self.project_slug = rec.project.project.as_str().to_owned();
            self.visibility = Some(VisibilityChoice::from_sync(rec.visibility));
            self.licence = rec.licence.clone().unwrap_or_else(|| "MIT".into());
            self.download = rec.download;
            self.record = Some(rec);
        }
    }
}

impl App {
    /// Open the Project Sync window for the active project and refresh its
    /// online revision history if it has already been synced once.
    pub(super) fn open_project_sync(&mut self, ctx: &egui::Context) {
        let current_path = self.files.path().map(PathBuf::from);
        if !self.project_sync.open || self.project_sync.for_path != current_path {
            self.project_sync.reset_for(current_path);
        }
        self.project_sync.open = true;
        if let Some(rec) = self.project_sync.record.clone() {
            self.start_sync_refresh(ctx, rec);
        }
    }

    /// Poll background project sync jobs and draw the Project Sync window.
    pub(super) fn project_sync_window(&mut self, ctx: &egui::Context) {
        self.poll_project_sync();
        if !self.project_sync.open {
            return;
        }
        let current_path = self.files.path().map(PathBuf::from);
        if self.project_sync.for_path != current_path && self.project_sync.job.is_none() {
            self.project_sync.reset_for(current_path.clone());
        }

        let registry_url = self.sources.registry_setting().url;
        #[cfg(test)]
        let signed_in = self
            .project_sync
            .signed_in_override
            .unwrap_or_else(|| sparksmith_assist::model::keys::account_token_has(&registry_url));
        #[cfg(not(test))]
        let signed_in = sparksmith_assist::model::keys::account_token_has(&registry_url);
        let dirty = self.files.dirty();
        let busy = self.project_sync.job.is_some();

        let mut want_upload = false;
        let mut want_refresh = false;
        let mut want_save = false;
        let mut want_settings = false;
        let mut want_open_copy: Option<PathBuf> = None;
        let mut want_restore: Option<SyncHash> = None;
        let mut want_visibility: Option<SyncVisibility> = None;

        let closed = ui_kit::Window::new(
            egui::Id::unique("app-project-sync"),
            "export",
            "Sync project",
        )
        .show_body(ctx, |ui| {
            if let Some((label, _)) = &self.project_sync.job {
                kit::note(ui, label);
            }
            if let Some(err) = &self.project_sync.error {
                kit::refusal_wrapped(ui, err);
            }
            if let Some(ok) = &self.project_sync.status {
                kit::note(ui, ok);
            }

            if !signed_in {
                kit::section(ui, "sync-account", "Account", true, None, |ui| {
                    kit::note(
                        ui,
                        "Sign in to your Sparksmith account under Settings › Libraries to sync projects and view revision history.",
                    );
                    kit::actions(ui, |ui| {
                        if ui_kit::button(ui, "Open Settings…", Button::Primary).clicked() {
                            want_settings = true;
                        }
                    });
                });
                return;
            }

            let Some(path) = &current_path else {
                kit::section(ui, "sync-unsaved", "Project file", true, None, |ui| {
                    kit::note(
                        ui,
                        "Save this project as a .sparksmith file on disk before syncing it to your account.",
                    );
                    kit::actions(ui, |ui| {
                        if ui_kit::button(ui, "Save project…", Button::Primary).clicked() {
                            want_save = true;
                        }
                    });
                });
                return;
            };

            if dirty {
                kit::note(
                    ui,
                    "This project has unsaved changes. Save first so the synced revision matches the file on disk.",
                );
            }

            if let Some((label, copy_path)) = self.project_sync.separate_copy.clone() {
                kit::section(ui, "sync-copy", "Separate copy saved", true, None, |ui| {
                    kit::value_row(ui, "File", &copy_path.display().to_string());
                    kit::note(ui, &label);
                    kit::actions(ui, |ui| {
                        if ui_kit::button(ui, "Open copy", Button::Primary).clicked() {
                            want_open_copy = Some(copy_path);
                        }
                    });
                });
            }

            let record = self.project_sync.record.clone();
            match record {
                None => {
                    kit::section(ui, "sync-first", "First sync", true, None, |ui| {
                        kit::note(
                            ui,
                            "Choose a project name and visibility before your first sync. Public and link-shared projects require a licence.",
                        );
                        kit::text_row(ui, "Project name", &mut self.project_sync.project_slug);
                        let vis_options = [
                            (VisibilityChoice::Unset, "Choose visibility…".to_owned()),
                            (
                                VisibilityChoice::Private,
                                "Private (only your account)".to_owned(),
                            ),
                            (
                                VisibilityChoice::Link,
                                "Unlisted link (anyone with the link)".to_owned(),
                            ),
                            (
                                VisibilityChoice::Public,
                                "Public (publishes a share page)".to_owned(),
                            ),
                        ];
                        let choice = self.project_sync.visibility_choice();
                        kit::choice_row(ui, "Visibility", choice, &vis_options);
                        let current_vis = *choice;
                        if matches!(
                            current_vis,
                            VisibilityChoice::Public | VisibilityChoice::Link
                        ) {
                            kit::text_row(ui, "Licence (SPDX)", &mut self.project_sync.licence);
                            kit::note(
                                ui,
                                "Examples: MIT, CERN-OHL-S-2.0, CC-BY-4.0, or LicenseRef-All-Rights-Reserved. Publishing makes the board, 3D preview, and BOM viewable online.",
                            );
                            kit::check(
                                ui,
                                "Offer .sparksmith file for download on the share page",
                                &mut self.project_sync.download,
                            );
                        }
                        let can_sync = !busy
                            && !dirty
                            && current_vis.to_sync().is_some()
                            && !self.project_sync.project_slug.trim().is_empty()
                            && (current_vis == VisibilityChoice::Private
                                || !self.project_sync.licence.trim().is_empty());
                        kit::actions(ui, |ui| {
                            if dirty && ui_kit::button(ui, "Save first", Button::Normal).clicked() {
                                want_save = true;
                            }
                            if ui_kit::button(
                                ui,
                                "Sync project",
                                Button::Enabled(can_sync),
                            )
                            .clicked()
                            {
                                want_upload = true;
                            }
                        });
                    });
                }
                Some(rec) => {
                    let slug = format!(
                        "{}/{}",
                        rec.project.publisher.as_str(),
                        rec.project.project.as_str()
                    );
                    let short_sha = &rec.last_sha256.to_string()[..12];
                    kit::section(ui, "sync-status", "Synced project", true, None, |ui| {
                        kit::value_row(ui, "Project", &slug);
                        kit::value_row(ui, "Last synced", short_sha);
                        kit::value_row(ui, "Local file", &path.display().to_string());
                        if let Some(url) = &self.project_sync.share_url {
                            kit::value_row(ui, "Share page", url);
                        }
                        let vis_options = [
                            (VisibilityChoice::Private, "Private".to_owned()),
                            (VisibilityChoice::Link, "Unlisted link".to_owned()),
                            (VisibilityChoice::Public, "Public".to_owned()),
                        ];
                        let choice = self.project_sync.visibility_choice();
                        if kit::choice_row(ui, "Visibility", choice, &vis_options)
                            && let Some(new_vis) = choice.to_sync()
                            && new_vis != rec.visibility
                        {
                            want_visibility = Some(new_vis);
                        }
                        kit::actions(ui, |ui| {
                            if dirty && ui_kit::button(ui, "Save first", Button::Normal).clicked() {
                                want_save = true;
                            }
                            if ui_kit::button(
                                ui,
                                "Sync now",
                                Button::Enabled(!busy && !dirty),
                            )
                            .clicked()
                            {
                                want_upload = true;
                            }
                            if ui_kit::button(ui, "Refresh history", Button::Enabled(!busy))
                                .clicked()
                            {
                                want_refresh = true;
                            }
                        });
                    });

                    let count = self.project_sync.revisions.len();
                    kit::section(
                        ui,
                        "sync-history",
                        "Revision history",
                        true,
                        Some(count),
                        |ui| {
                            if self.project_sync.revisions.is_empty() {
                                kit::note(ui, "No revisions loaded yet.");
                            } else {
                                for rev in &self.project_sync.revisions {
                                    let sha = rev.revision.sha256;
                                    let short = &sha.to_string()[..8];
                                    let current_mark = if sha == rec.last_sha256 {
                                        " · current"
                                    } else {
                                        ""
                                    };
                                    let summary = format!(
                                        "{short} · {} · {}{current_mark}",
                                        format_bytes(rev.revision.bytes),
                                        rev.machine.as_str()
                                    );
                                    ui.push_id(sha.to_string(), |ui| {
                                        if kit::summary_row(
                                            ui,
                                            &summary,
                                            (!busy).then_some("Restore copy"),
                                        ) {
                                            want_restore = Some(sha);
                                        }
                                    });
                                }
                            }
                        },
                    );
                }
            }
        });

        if closed {
            self.project_sync.close();
        }
        if want_settings {
            self.project_sync.close();
            if !self.settings_window.is_open() {
                self.settings_window.toggle();
            }
            return;
        }
        if want_save {
            self.files.request(crate::file_ui::Action::Save);
            return;
        }
        if let Some(copy_path) = want_open_copy {
            self.project_sync.close();
            self.files
                .request(crate::file_ui::Action::OpenPath(copy_path));
            return;
        }
        if want_upload && let Some(path) = current_path.clone() {
            self.start_sync_upload(ctx, path);
        } else if want_refresh && let Some(rec) = self.project_sync.record.clone() {
            self.start_sync_refresh(ctx, rec);
        } else if let Some(sha) = want_restore
            && let (Some(rec), Some(path)) = (self.project_sync.record.clone(), current_path)
        {
            self.start_sync_restore(ctx, rec.project, sha, path);
        } else if let Some(new_vis) = want_visibility
            && let Some(rec) = self.project_sync.record.clone()
        {
            self.start_sync_visibility(ctx, rec, new_vis);
        }
    }

    fn start_sync_refresh(&mut self, ctx: &egui::Context, rec: LocalSyncRecord) {
        let registry_url = self.sources.registry_setting().url;
        let (tx, rx) = mpsc::channel();
        let wake = ctx.clone();
        self.project_sync.error = None;
        self.project_sync.job = Some(("Loading revision history…".into(), rx));
        std::thread::spawn(move || {
            let outcome = match ProjectSyncClient::from_keychain(&registry_url) {
                Ok(client) => match client.list_revisions(&rec.project, SyncPage::default()) {
                    Ok(list) => {
                        let share_url = (rec.visibility != SyncVisibility::Private)
                            .then(|| client.share_url(&rec.project));
                        JobDone::Refreshed {
                            record: Some(rec),
                            revisions: list.revisions,
                            share_url,
                            error: None,
                        }
                    }
                    Err(e) => JobDone::Refreshed {
                        record: Some(rec),
                        revisions: Vec::new(),
                        share_url: None,
                        error: Some(e.to_string()),
                    },
                },
                Err(e) => JobDone::Failed(e.to_string()),
            };
            let _ = tx.send(outcome);
            wake.request_repaint();
        });
    }

    fn start_sync_upload(&mut self, ctx: &egui::Context, path: PathBuf) {
        let registry_url = self.sources.registry_setting().url;
        let existing = self.project_sync.record.clone();
        let slug_raw = self.project_sync.project_slug.trim().to_owned();
        let vis = self
            .project_sync
            .visibility
            .and_then(VisibilityChoice::to_sync)
            .or_else(|| existing.as_ref().map(|r| r.visibility));
        let Some(visibility) = vis else {
            self.project_sync.error =
                Some("Choose Private, Unlisted link, or Public before syncing.".into());
            return;
        };
        let licence = if visibility == SyncVisibility::Private {
            None
        } else {
            Some(self.project_sync.licence.trim().to_owned())
        };
        let download = self.project_sync.download;
        let editor_file: EditorFile = self.engine.to_file();

        let (tx, rx) = mpsc::channel();
        let wake = ctx.clone();
        let standards = sparksmith_core::library::standards::Context::current().ok();
        self.project_sync.error = None;
        self.project_sync.status = None;
        self.project_sync.separate_copy = None;
        self.project_sync.job = Some(("Building 3D preview, renders, and uploading…".into(), rx));

        std::thread::spawn(move || {
            let _scope = standards.as_ref().map(|c| c.enter());
            let result = run_upload_job(
                &registry_url,
                &path,
                &editor_file,
                existing,
                &slug_raw,
                visibility,
                licence,
                download,
            );
            let _ = tx.send(result);
            wake.request_repaint();
        });
    }

    fn start_sync_restore(
        &mut self,
        ctx: &egui::Context,
        project: SyncProjectRef,
        sha256: SyncHash,
        beside: PathBuf,
    ) {
        let registry_url = self.sources.registry_setting().url;
        let (tx, rx) = mpsc::channel();
        let wake = ctx.clone();
        self.project_sync.error = None;
        self.project_sync.status = None;
        self.project_sync.job = Some(("Downloading verified revision…".into(), rx));
        std::thread::spawn(move || {
            let done = match ProjectSyncClient::from_keychain(&registry_url) {
                Ok(client) => {
                    match client.download_as_separate_file(&project, sha256, &beside, "restored") {
                        Ok(path) => JobDone::Restored { path, sha256 },
                        Err(e) => JobDone::Failed(e.to_string()),
                    }
                }
                Err(e) => JobDone::Failed(e.to_string()),
            };
            let _ = tx.send(done);
            wake.request_repaint();
        });
    }

    fn start_sync_visibility(
        &mut self,
        ctx: &egui::Context,
        mut rec: LocalSyncRecord,
        visibility: SyncVisibility,
    ) {
        let registry_url = self.sources.registry_setting().url;
        let local_path = self.project_sync.for_path.clone();
        let (tx, rx) = mpsc::channel();
        let wake = ctx.clone();
        self.project_sync.error = None;
        self.project_sync.status = None;
        self.project_sync.job = Some(("Updating visibility…".into(), rx));
        std::thread::spawn(move || {
            let done = match ProjectSyncClient::from_keychain(&registry_url) {
                Ok(client) => match client.set_visibility(&rec.project, visibility) {
                    Ok(()) => {
                        rec.visibility = visibility;
                        if let Some(p) = &local_path
                            && let Ok(sp) = ProjectSyncStore::default_path()
                            && let Ok(mut store) = ProjectSyncStore::load_from(&sp)
                        {
                            store.set(p, rec.clone());
                            let _ = store.save_to(&sp);
                        }
                        let share_url = (visibility != SyncVisibility::Private)
                            .then(|| client.share_url(&rec.project));
                        JobDone::VisibilityChanged {
                            visibility,
                            share_url,
                        }
                    }
                    Err(e) => JobDone::Failed(e.to_string()),
                },
                Err(e) => JobDone::Failed(e.to_string()),
            };
            let _ = tx.send(done);
            wake.request_repaint();
        });
    }

    fn poll_project_sync(&mut self) {
        let Some((_, rx)) = &self.project_sync.job else {
            return;
        };
        let Ok(done) = rx.try_recv() else {
            return;
        };
        self.project_sync.job = None;
        match done {
            JobDone::Refreshed {
                record,
                revisions,
                share_url,
                error,
            } => {
                if let Some(rec) = record {
                    self.project_sync.record = Some(rec);
                }
                self.project_sync.revisions = revisions;
                self.project_sync.share_url = share_url;
                self.project_sync.error = error;
            }
            JobDone::Uploaded {
                record,
                revisions,
                share_url,
            } => {
                let short = &record.last_sha256.to_string()[..8];
                self.project_sync.status = Some(format!("Synced revision {short}."));
                self.project_sync.visibility = Some(VisibilityChoice::from_sync(record.visibility));
                self.project_sync.record = Some(record);
                self.project_sync.revisions = revisions;
                self.project_sync.share_url = share_url;
            }
            JobDone::Diverged {
                message,
                revisions,
                account_copy,
            } => {
                self.project_sync.error = Some(message);
                self.project_sync.revisions = revisions;
                if let Some(copy_path) = account_copy {
                    self.project_sync.separate_copy = Some((
                        "The account's latest revision was downloaded as a separate file so nothing was overwritten or merged."
                            .into(),
                        copy_path,
                    ));
                }
            }
            JobDone::Restored { path, sha256 } => {
                let short = &sha256.to_string()[..8];
                self.project_sync.status =
                    Some(format!("Restored revision {short} to a new file."));
                self.project_sync.separate_copy = Some((
                    "Your current open project was left untouched. Open the restored copy to inspect or continue from it."
                        .into(),
                    path,
                ));
            }
            JobDone::VisibilityChanged {
                visibility,
                share_url,
            } => {
                if let Some(rec) = self.project_sync.record.as_mut() {
                    rec.visibility = visibility;
                }
                self.project_sync.visibility = Some(VisibilityChoice::from_sync(visibility));
                self.project_sync.share_url = share_url;
                self.project_sync.status = Some("Visibility updated.".into());
            }
            JobDone::Failed(why) => {
                if let Some(rec) = &self.project_sync.record {
                    self.project_sync.visibility =
                        Some(VisibilityChoice::from_sync(rec.visibility));
                }
                self.project_sync.error = Some(why);
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn run_upload_job(
    registry_url: &str,
    path: &std::path::Path,
    editor_file: &EditorFile,
    existing: Option<LocalSyncRecord>,
    slug_raw: &str,
    visibility: SyncVisibility,
    licence: Option<String>,
    download: bool,
) -> JobDone {
    let client = match ProjectSyncClient::from_keychain(registry_url) {
        Ok(c) => c,
        Err(e) => return JobDone::Failed(e.to_string()),
    };
    let (pref, parent) = match existing {
        Some(rec) => (rec.project, Some(rec.last_sha256)),
        None => {
            let account = match client.fetch_account() {
                Ok(a) => a,
                Err(e) => return JobDone::Failed(e.to_string()),
            };
            let Some(publisher) = account.publisher.map(|p| p.slug) else {
                return JobDone::Failed(
                    "Syncing projects requires a publisher name on your Sparksmith account first."
                        .into(),
                );
            };
            let Some(project) = SyncEntryName::parse(slug_raw) else {
                return JobDone::Failed(format!(
                    "Invalid project name {slug_raw:?} (use lowercase letters, digits, and hyphens)."
                ));
            };
            (SyncProjectRef { publisher, project }, None)
        }
    };
    let file_bytes = match sparksmith_io::encode_container_bytes(editor_file) {
        Ok(b) => b,
        Err(e) => return JobDone::Failed(format!("Could not encode project container: {e}")),
    };
    let previews = match sparksmith_solidcraft::project_preview::build_sync_previews(
        &editor_file.project,
        None,
    ) {
        Ok(p) => p,
        Err(e) => return JobDone::Failed(format!("Could not build board previews: {e}")),
    };
    let bom = match build_contract_bom(&editor_file.project) {
        Ok(b) => b,
        Err(e) => return JobDone::Failed(e.to_string()),
    };
    let upload = match build_upload(UploadInput {
        parent,
        visibility,
        licence: licence.as_deref(),
        download,
        file_bytes: &file_bytes,
        model_glb: &previews.model_glb,
        top_png: &previews.top_png,
        bottom_png: &previews.bottom_png,
        bom,
    }) {
        Ok(u) => u,
        Err(e) => return JobDone::Failed(e.to_string()),
    };

    match client.upload_revision(&pref, &upload) {
        Ok(rev) => {
            let record = LocalSyncRecord {
                project: pref.clone(),
                last_sha256: rev.revision.sha256,
                visibility,
                licence,
                download,
                uploaded_at: rev.revision.uploaded_at,
            };
            if let Ok(sp) = ProjectSyncStore::default_path()
                && let Ok(mut store) = ProjectSyncStore::load_from(&sp)
            {
                store.set(path, record.clone());
                let _ = store.save_to(&sp);
            }
            let revisions = client
                .list_revisions(&pref, SyncPage::default())
                .map(|l| l.revisions)
                .unwrap_or_else(|_| vec![rev]);
            let share_url =
                (visibility != SyncVisibility::Private).then(|| client.share_url(&pref));
            JobDone::Uploaded {
                record,
                revisions,
                share_url,
            }
        }
        Err(SyncError::Diverged { message }) => {
            let revisions = client
                .list_revisions(&pref, SyncPage::default())
                .map(|l| l.revisions)
                .unwrap_or_default();
            let account_copy = revisions.first().and_then(|latest| {
                client
                    .download_as_separate_file(&pref, latest.revision.sha256, path, "account")
                    .ok()
            });
            JobDone::Diverged {
                message,
                revisions,
                account_copy,
            }
        }
        Err(e) => JobDone::Failed(e.to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::Workspace;
    use crate::app::ax_harness::{Ax, Fallible};
    use egui::{Key, Role};

    #[test]
    fn project_sync_signed_out_prompts_settings_and_closes_on_escape() -> Fallible {
        let mut ax = Ax::new(Workspace::Pcb)?;
        ax.app.project_sync.signed_in_override = Some(false);
        ax.app.open_project_sync(&ax.ctx);
        ax.settle();

        assert!(ax.app.project_sync.is_open());
        ax.find(Role::Button, "Open Settings…")?;
        assert!(ax.find(Role::Button, "Sync project").is_err());

        ax.key(Key::Escape);
        ax.settle();
        assert!(!ax.app.project_sync.is_open());
        Ok(())
    }

    #[test]
    fn project_sync_first_sync_requires_explicit_visibility_and_licence() -> Fallible {
        let mut ax = Ax::new(Workspace::Pcb)?;
        ax.app.project_sync.signed_in_override = Some(true);
        ax.app.open_project_sync(&ax.ctx);
        ax.settle();

        assert!(ax.app.project_sync.is_open());
        // Starts Unset: Sync project must be disabled so nothing silently defaults to Public.
        let btn = ax.find(Role::Button, "Sync project")?;
        assert!(
            btn.disabled,
            "Sync project must stay disabled until visibility is explicitly chosen"
        );

        // Public with empty licence stays disabled.
        ax.app.project_sync.visibility = Some(VisibilityChoice::Public);
        ax.app.project_sync.licence.clear();
        ax.settle();
        let btn = ax.find(Role::Button, "Sync project")?;
        assert!(
            btn.disabled,
            "Public sync without a licence must remain disabled"
        );

        // Public with SPDX licence enables Sync project.
        ax.app.project_sync.licence = "MIT".into();
        ax.settle();
        let btn = ax.find(Role::Button, "Sync project")?;
        assert!(
            !btn.disabled,
            "Public sync with project name and SPDX licence should be enabled"
        );
        Ok(())
    }
}
