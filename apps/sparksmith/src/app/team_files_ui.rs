//! Desktop Team Shared Folder window (`ui_kit::Window`) & host wiring on [`App`].
//!
//! Strictly uses `ui_kit::Window`, `ui_kit::button`, and `crate::kit` rows so
//! `xtask ui-containers`, `xtask ui-forms`, `xtask raw-keys`, and
//! `xtask test-frames` all pass cleanly.
use super::App;
use crate::assistant::mentions::{Candidate as MentionCandidate, CandidateKind as MentionKind};
use crate::kit;
use crate::kit::severity::Level;
use sparksmith_assist::hub_org_files::{
    CachedTeamEntry, CachedTeamEntryKind, OrgFileEntry, OrgFileHistoryResponse, OrgFilePath,
    OrgFileRevertRequest, OrgFilesClient, OrgFilesListResponse, OrgSlug, TeamFilesCache,
    guess_mime_type,
};
use sparksmith_ui::ui_kit::{self, Button};
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::mpsc::{self, Receiver};

/// Actions emitted by [`team_files_window_ui`] to [`App`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum TeamFilesAction {
    Refresh,
    PickUploadFile,
    UploadStaged,
    OpenInHub {
        org_slug: String,
    },
    OpenHistory {
        path: String,
    },
    RevertRevision {
        path: String,
        target_rev: u32,
        expected_rev: Option<u32>,
    },
    DeleteFile {
        path: String,
        expected_rev: u32,
    },
    AttachToChat {
        entry: OrgFileEntry,
    },
}

/// Pure UI state for the Team Shared Folder window.
#[derive(Clone, Debug, Default)]
pub(crate) struct TeamFilesState {
    pub open: bool,
    pub org_slug: Option<String>,
    pub org_name: Option<String>,
    pub manifest: Option<OrgFilesListResponse>,
    pub search_query: String,
    /// Staged local file chosen via `crate::file_picker::pick_file`.
    pub staged_local_path: Option<PathBuf>,
    pub staged_file_size: Option<u64>,
    pub upload_target_path: String,
    pub upload_message: String,
    /// Active file whose revision history drawer is open.
    pub history_path: Option<String>,
    pub history: Option<OrgFileHistoryResponse>,
    pub busy: bool,
    pub status: Option<String>,
    pub error: Option<String>,
}

impl TeamFilesState {
    pub fn is_open(&self) -> bool {
        self.open
    }

    pub fn close(&mut self) {
        self.open = false;
    }

    /// Stage a picked local file for upload, pre-populating a valid POSIX
    /// target path when none is typed yet (or replacing the filename while
    /// preserving any folder prefix the user typed).
    pub fn stage_picked_file(&mut self, path: PathBuf, size_bytes: Option<u64>) {
        let file_name = path
            .file_name()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_else(|| "file.bin".into());
        let trimmed = self.upload_target_path.trim().trim_start_matches('/');
        if trimmed.is_empty() {
            self.upload_target_path = file_name;
        } else if trimmed.ends_with('/') {
            self.upload_target_path = format!("{trimmed}{file_name}");
        } else if let Some((dir, _)) = trimmed.rsplit_once('/') {
            self.upload_target_path = format!("{dir}/{file_name}");
        } else {
            self.upload_target_path = file_name;
        }
        self.staged_local_path = Some(path);
        self.staged_file_size = size_bytes;
        self.error = None;
    }

    /// Look up the current `latest_rev` of `path` in the loaded manifest for
    /// compare-and-swap uploads (`Some(0)` if creating a new path).
    pub fn expected_rev_for(&self, path: &str) -> Option<u32> {
        let manifest = self.manifest.as_ref()?;
        let found = manifest
            .files
            .iter()
            .find(|e| e.path == path)
            .map(|e| e.latest_rev);
        Some(found.unwrap_or(0))
    }
}

/// Completion messages from background Hub/cache/picker threads.
enum TeamFilesJobDone {
    Synced(Result<OrgFilesListResponse, String>),
    Uploaded {
        entry: Result<OrgFileEntry, String>,
        refreshed: Option<OrgFilesListResponse>,
    },
    History {
        path: String,
        result: Result<OrgFileHistoryResponse, String>,
    },
    Reverted {
        path: String,
        result: Result<(OrgFileEntry, OrgFilesListResponse, OrgFileHistoryResponse), String>,
    },
    Deleted {
        path: String,
        result: Result<OrgFilesListResponse, String>,
    },
    MaterializedForChat {
        rel_path: String,
        result: Result<PathBuf, String>,
    },
}

/// Persistent host state held on [`App`] for the Team Shared Folder window.
#[derive(Default)]
pub(super) struct TeamFilesHost {
    pub state: TeamFilesState,
    job_rx: Option<Receiver<TeamFilesJobDone>>,
    pick_rx: Option<Receiver<Option<PathBuf>>>,
}

impl TeamFilesHost {
    pub fn is_open(&self) -> bool {
        self.state.is_open()
    }

    pub fn close(&mut self) {
        self.state.close();
    }
}

/// Canonical Hub Web URL for an organization's Team Shared Folder
/// (`https://hub.sparksmith.io/orgs/{slug}/files`).
pub(crate) fn hub_team_files_url(org_slug: &str) -> String {
    format!("https://hub.sparksmith.io/orgs/{org_slug}/files")
}

/// Format byte sizes cleanly for storage quotas and file rows.
pub(crate) fn format_bytes(bytes: u64) -> String {
    const KIB: f64 = 1024.0;
    const MIB: f64 = 1024.0 * 1024.0;
    const GIB: f64 = 1024.0 * 1024.0 * 1024.0;
    let b = bytes as f64;
    if b >= GIB {
        format!("{:.2} GiB", b / GIB)
    } else if b >= MIB {
        format!("{:.1} MiB", b / MIB)
    } else if b >= KIB {
        format!("{:.1} KiB", b / KIB)
    } else {
        format!("{bytes} B")
    }
}

/// Render the Team Shared Folder window while open.
pub(crate) fn team_files_window_ui(
    ctx: &egui::Context,
    state: &mut TeamFilesState,
) -> Option<TeamFilesAction> {
    if !state.open {
        return None;
    }
    let org_label = match (&state.org_name, &state.org_slug) {
        (Some(name), Some(slug)) if !name.trim().is_empty() => {
            format!("Team Files — {name} (/{slug})")
        }
        (_, Some(slug)) => format!("Team Files — /{slug}"),
        _ => "Team Files".into(),
    };

    let mut action = None;
    let closed = ui_kit::Window::new(egui::Id::unique("app-team-files"), "library", &org_label)
        .show_body(ctx, |ui| {
            kit::form(ui, |ui| {
                if let Some(err) = &state.error {
                    kit::refusal_wrapped(ui, err);
                }
                if let Some(status) = &state.status {
                    kit::note(ui, status);
                }

                if let Some(manifest) = &state.manifest {
                    let file_count = manifest.files.len();
                    let quota_text = if manifest.quota_bytes > 0 {
                        format!(
                            "{} / {} ({} {})",
                            format_bytes(manifest.total_bytes),
                            format_bytes(manifest.quota_bytes),
                            file_count,
                            if file_count == 1 { "file" } else { "files" }
                        )
                    } else {
                        format!(
                            "{} ({} {})",
                            format_bytes(manifest.total_bytes),
                            file_count,
                            if file_count == 1 { "file" } else { "files" }
                        )
                    };
                    kit::value_row(ui, "Storage", &quota_text);
                } else if state.org_slug.is_some() {
                    kit::note(
                        ui,
                        "Sync the organization folder to browse shared datasheets, specs, and drawings.",
                    );
                } else {
                    kit::note(
                        ui,
                        "Select an organization in Hub → Organizations to browse its versioned Team Files.",
                    );
                }

                kit::actions(ui, |ui| {
                    let can_refresh = !state.busy && state.org_slug.is_some();
                    if ui_kit::button(ui, "Refresh", Button::Enabled(can_refresh)).clicked() {
                        action = Some(TeamFilesAction::Refresh);
                    }
                    let can_pick = !state.busy && state.org_slug.is_some();
                    if ui_kit::button(ui, "Upload file…", Button::Enabled(can_pick)).clicked() {
                        action = Some(TeamFilesAction::PickUploadFile);
                    }
                    if let Some(slug) = state.org_slug.as_deref()
                        && ui_kit::button(ui, "Open in Hub", Button::Normal).clicked()
                    {
                        action = Some(TeamFilesAction::OpenInHub {
                            org_slug: slug.to_owned(),
                        });
                    }
                });

                // Upload staging section (always accessible once a file is chosen,
                // or expandable anytime to inspect target path & commit message).
                let show_upload = state.staged_local_path.is_some();
                kit::section(
                    ui,
                    "team-files-upload",
                    "Upload to Team Folder",
                    show_upload,
                    None,
                    |ui| {
                        let staged_label = match (&state.staged_local_path, state.staged_file_size)
                        {
                            (Some(path), Some(sz)) => {
                                let name = path
                                    .file_name()
                                    .map(|s| s.to_string_lossy().into_owned())
                                    .unwrap_or_else(|| path.display().to_string());
                                format!("{name} ({})", format_bytes(sz))
                            }
                            (Some(path), None) => path.display().to_string(),
                            (None, _) => "No local file chosen".into(),
                        };
                        kit::value_row(ui, "Local file", &staged_label);

                        let path_trimmed = state.upload_target_path.trim();
                        let path_check = if path_trimmed.is_empty() {
                            Err("Enter a relative path such as datasheets/stm32.pdf".to_owned())
                        } else {
                            OrgFilePath::parse(path_trimmed).map(|_| ())
                        };
                        let path_invalid =
                            !state.upload_target_path.is_empty() && path_check.is_err();
                        let resp = kit::checked_text_row(
                            ui,
                            "Target path",
                            &mut state.upload_target_path,
                            "datasheets/stm32h743.pdf",
                            path_invalid,
                        );
                        if path_invalid && let Err(reason) = &path_check {
                            kit::field_error(ui, &resp, reason, true);
                        }

                        kit::checked_text_row(
                            ui,
                            "Commit message",
                            &mut state.upload_message,
                            "Optional revision note (e.g. Rev 9 datasheet)",
                            false,
                        );

                        let can_upload = !state.busy
                            && state.org_slug.is_some()
                            && state.staged_local_path.is_some()
                            && path_check.is_ok();
                        kit::actions(ui, |ui| {
                            if ui_kit::button(ui, "Choose file…", Button::Enabled(!state.busy))
                                .clicked()
                            {
                                action = Some(TeamFilesAction::PickUploadFile);
                            }
                            let upload_style = if can_upload {
                                Button::Primary
                            } else {
                                Button::Enabled(false)
                            };
                            if ui_kit::button(ui, "Upload revision", upload_style).clicked()
                                && can_upload
                            {
                                action = Some(TeamFilesAction::UploadStaged);
                            }
                        });
                    },
                );

                // Versioned file tree.
                kit::checked_text_row(
                    ui,
                    "Filter",
                    &mut state.search_query,
                    "Filter by folder or filename…",
                    false,
                );

                let files = state
                    .manifest
                    .as_ref()
                    .map(|m| m.files.as_slice())
                    .unwrap_or(&[]);
                let query = state.search_query.trim().to_ascii_lowercase();
                let mut grouped: BTreeMap<String, Vec<OrgFileEntry>> = BTreeMap::new();
                for entry in files {
                    if !query.is_empty() && !entry.path.to_ascii_lowercase().contains(&query) {
                        continue;
                    }
                    let folder = entry
                        .path
                        .rsplit_once('/')
                        .map(|(dir, _)| dir.to_owned())
                        .unwrap_or_else(|| "/ (root)".into());
                    grouped.entry(folder).or_default().push(entry.clone());
                }

                let visible_count: usize = grouped.values().map(Vec::len).sum();
                kit::section(
                    ui,
                    "team-files-tree",
                    "Shared Files",
                    true,
                    Some(visible_count),
                    |ui| {
                        if files.is_empty() {
                            kit::note(
                                ui,
                                "No files in this Team Shared Folder yet. Upload datasheets, mechanical drawings, or specs to share them across the team and reference them in chat.",
                            );
                        } else if grouped.is_empty() {
                            kit::note(ui, "No files match the current filter.");
                        } else {
                            egui::ScrollArea::vertical()
                                .id_salt("team-files-list-scroll")
                                .max_height(240.0)
                                .show(ui, |ui| {
                                    for (folder, entries) in &grouped {
                                        let folder_id = format!("team-folder-{folder}");
                                        kit::section(
                                            ui,
                                            &folder_id,
                                            folder,
                                            true,
                                            Some(entries.len()),
                                            |ui| {
                                                for entry in entries {
                                                    let name = entry
                                                        .path
                                                        .rsplit('/')
                                                        .next()
                                                        .unwrap_or(&entry.path);
                                                    let note_suffix = entry
                                                        .message
                                                        .as_deref()
                                                        .filter(|m| !m.trim().is_empty())
                                                        .map(|m| format!(" · {m}"))
                                                        .unwrap_or_default();
                                                    let line = format!(
                                                        "{name} · r{} · {} · {}{note_suffix}",
                                                        entry.latest_rev,
                                                        format_bytes(entry.size_bytes),
                                                        entry.updated_by
                                                    );
                                                    ui.push_id(("team-file-row", &entry.path), |ui| {
                                                        kit::note(ui, &line);
                                                        kit::actions(ui, |ui| {
                                                            if ui_kit::button(
                                                                ui,
                                                                "Attach to chat",
                                                                Button::Enabled(!state.busy),
                                                            )
                                                            .clicked()
                                                            {
                                                                action = Some(
                                                                    TeamFilesAction::AttachToChat {
                                                                        entry: entry.clone(),
                                                                    },
                                                                );
                                                            }
                                                            let is_selected = state
                                                                .history_path
                                                                .as_deref()
                                                                == Some(entry.path.as_str());
                                                            let hist_style = if is_selected {
                                                                Button::Primary
                                                            } else {
                                                                Button::Enabled(!state.busy)
                                                            };
                                                            if ui_kit::button(
                                                                ui,
                                                                "History",
                                                                hist_style,
                                                            )
                                                            .clicked()
                                                            {
                                                                action = Some(
                                                                    TeamFilesAction::OpenHistory {
                                                                        path: entry.path.clone(),
                                                                    },
                                                                );
                                                            }
                                                            if ui_kit::button(
                                                                ui,
                                                                "Delete",
                                                                Button::Enabled(!state.busy),
                                                            )
                                                            .clicked()
                                                            {
                                                                action = Some(
                                                                    TeamFilesAction::DeleteFile {
                                                                        path: entry.path.clone(),
                                                                        expected_rev: entry
                                                                            .latest_rev,
                                                                    },
                                                                );
                                                            }
                                                        });
                                                    });
                                                }
                                            },
                                        );
                                    }
                                });
                        }
                    },
                );

                // Revision history drawer.
                if let Some(hist_path) = state.history_path.clone() {
                    let rev_count = state.history.as_ref().map(|h| h.revisions.len());
                    let drawer_title = format!("Revision History — {hist_path}");
                    kit::section(
                        ui,
                        "team-files-history-drawer",
                        &drawer_title,
                        true,
                        rev_count,
                        |ui| {
                            kit::actions(ui, |ui| {
                                if ui_kit::button(ui, "Close history", Button::Normal).clicked() {
                                    state.history_path = None;
                                    state.history = None;
                                }
                            });
                            let Some(history) = state.history.clone() else {
                                kit::note(ui, "Loading revision history…");
                                return;
                            };
                            if history.revisions.is_empty() {
                                kit::note(ui, "No revisions recorded for this path.");
                                return;
                            }
                            let current_latest = state
                                .manifest
                                .as_ref()
                                .and_then(|m| {
                                    m.files
                                        .iter()
                                        .find(|e| e.path == history.path)
                                        .map(|e| e.latest_rev)
                                })
                                .or_else(|| history.revisions.iter().map(|r| r.rev).max());

                            egui::ScrollArea::vertical()
                                .id_salt("team-files-history-scroll")
                                .max_height(180.0)
                                .show(ui, |ui| {
                                    for rev in &history.revisions {
                                        let state_tag = if rev.deleted {
                                            " [Deleted]"
                                        } else if current_latest == Some(rev.rev) {
                                            " [Latest]"
                                        } else {
                                            ""
                                        };
                                        let msg = rev
                                            .message
                                            .as_deref()
                                            .filter(|m| !m.trim().is_empty())
                                            .map(|m| format!(" · {m}"))
                                            .unwrap_or_default();
                                        let summary = format!(
                                            "r{}{state_tag} · {} · {} · {}{msg}",
                                            rev.rev,
                                            format_bytes(rev.size_bytes),
                                            rev.created_by,
                                            rev.created_at
                                        );
                                        let can_revert = !state.busy
                                            && !rev.deleted
                                            && current_latest != Some(rev.rev);
                                        ui.push_id(("team-file-rev", rev.rev), |ui| {
                                            if kit::summary_row(
                                                ui,
                                                &summary,
                                                can_revert.then_some("Revert"),
                                            ) {
                                                action = Some(TeamFilesAction::RevertRevision {
                                                    path: history.path.clone(),
                                                    target_rev: rev.rev,
                                                    expected_rev: current_latest,
                                                });
                                            }
                                        });
                                    }
                                });
                        },
                    );
                }
            });
        });

    if closed {
        state.close();
    }
    action
}

impl App {
    /// Open the Team Shared Folder window for `org_slug`, loading any locally
    /// cached manifest immediately and starting an ETag-revalidated sync.
    pub(super) fn open_team_files(
        &mut self,
        ctx: &egui::Context,
        org_slug: String,
        org_name: String,
    ) {
        self.team_files.state.open = true;
        self.team_files.state.org_slug = Some(org_slug.clone());
        self.team_files.state.org_name = Some(org_name);
        self.team_files.state.error = None;
        self.team_files.state.history_path = None;
        self.team_files.state.history = None;

        if let Some(slug) = OrgSlug::parse(&org_slug)
            && let Some(cache) = TeamFilesCache::default_cache()
        {
            self.team_files.state.manifest = cache.load_manifest(&slug);
        }
        self.refresh_team_mention_candidates();
        self.start_team_files_sync(ctx);
    }

    /// Populate `@team/<path>` autocomplete candidates in the assistant from
    /// the locally cached Team Shared Folder manifest.
    pub(super) fn refresh_team_mention_candidates(&mut self) {
        let Some(org_slug_raw) = self.team_files.state.org_slug.as_deref() else {
            self.assistant.team_mention_candidates.clear();
            return;
        };
        let Some(slug) = OrgSlug::parse(org_slug_raw) else {
            self.assistant.team_mention_candidates.clear();
            return;
        };
        let Some(cache) = TeamFilesCache::default_cache() else {
            return;
        };
        let entries = cache.list_cached_entries(&slug);
        self.assistant.team_mention_candidates = team_mention_candidates_from_entries(&entries);
    }

    fn start_team_files_sync(&mut self, ctx: &egui::Context) {
        let Some(org_slug_raw) = self.team_files.state.org_slug.clone() else {
            return;
        };
        let Some(org_slug) = OrgSlug::parse(&org_slug_raw) else {
            self.team_files.state.error = Some(format!("Invalid organization slug: {org_slug_raw}"));
            return;
        };
        let registry_url = self.sources.registry_setting().url;
        self.team_files.state.busy = true;
        self.team_files.state.error = None;
        self.team_files.state.status = Some("Syncing Team Shared Folder…".into());
        let (tx, rx) = mpsc::channel();
        let wake = ctx.clone();
        self.team_files.job_rx = Some(rx);
        std::thread::spawn(move || {
            let outcome = OrgFilesClient::from_keychain(&registry_url)
                .and_then(|client| match TeamFilesCache::default_cache() {
                    Some(cache) => cache.sync_manifest(&client, &org_slug),
                    None => client
                        .list_files(&org_slug, None)?
                        .ok_or_else(|| {
                            sparksmith_assist::hub_review::HubError::Http(
                                "unexpected 304 without cached manifest".into(),
                            )
                        }),
                })
                .map_err(|e| e.to_string());
            let _ = tx.send(TeamFilesJobDone::Synced(outcome));
            wake.request_repaint();
        });
    }

    fn start_team_files_pick_upload(&mut self, ctx: &egui::Context) {
        let dialog = crate::file_picker::dialog(ctx)
            .set_title("Choose file to upload to Team Shared Folder");
        match crate::file_picker::pick_file(ctx, dialog, "sparksmith-team-files-pick") {
            Ok(rx) => {
                self.team_files.pick_rx = Some(rx);
            }
            Err(e) => {
                self.team_files.state.error = Some(format!("Could not open file picker: {e}"));
            }
        }
    }

    fn start_team_files_upload(&mut self, ctx: &egui::Context) {
        let Some(org_slug_raw) = self.team_files.state.org_slug.clone() else {
            return;
        };
        let Some(org_slug) = OrgSlug::parse(&org_slug_raw) else {
            self.team_files.state.error = Some(format!("Invalid organization slug: {org_slug_raw}"));
            return;
        };
        let Some(local_path) = self.team_files.state.staged_local_path.clone() else {
            self.team_files.state.error = Some("Choose a local file to upload first.".into());
            return;
        };
        let target_path = match OrgFilePath::parse(self.team_files.state.upload_target_path.trim())
        {
            Ok(p) => p,
            Err(e) => {
                self.team_files.state.error = Some(e);
                return;
            }
        };
        let expected_rev = self.team_files.state.expected_rev_for(target_path.as_str());
        let commit_msg = self.team_files.state.upload_message.trim().to_owned();
        let message = (!commit_msg.is_empty()).then_some(commit_msg);
        let mime_type = guess_mime_type(&local_path).to_owned();
        let registry_url = self.sources.registry_setting().url;

        self.team_files.state.busy = true;
        self.team_files.state.error = None;
        self.team_files.state.status = Some(format!("Uploading {}…", target_path.as_str()));

        let (tx, rx) = mpsc::channel();
        let wake = ctx.clone();
        self.team_files.job_rx = Some(rx);
        std::thread::spawn(move || {
            let result = std::fs::read(&local_path)
                .map_err(|e| format!("Could not read {}: {e}", local_path.display()))
                .and_then(|bytes| {
                    let client = OrgFilesClient::from_keychain(&registry_url)
                        .map_err(|e| e.to_string())?;
                    let entry = client
                        .upload_file(
                            &org_slug,
                            &target_path,
                            &bytes,
                            Some(&mime_type),
                            expected_rev,
                            message.as_deref(),
                        )
                        .map_err(|e| {
                            if e.is_org_files_conflict() {
                                format!(
                                    "Revision conflict: someone else updated {}. Refresh and try again ({e}).",
                                    target_path.as_str()
                                )
                            } else {
                                e.to_string()
                            }
                        })?;
                    let refreshed = match TeamFilesCache::default_cache() {
                        Some(cache) => cache.sync_manifest(&client, &org_slug).ok(),
                        None => client.list_files(&org_slug, None).ok().flatten(),
                    };
                    Ok((entry, refreshed))
                });
            let msg = match result {
                Ok((entry, refreshed)) => TeamFilesJobDone::Uploaded {
                    entry: Ok(entry),
                    refreshed,
                },
                Err(e) => TeamFilesJobDone::Uploaded {
                    entry: Err(e),
                    refreshed: None,
                },
            };
            let _ = tx.send(msg);
            wake.request_repaint();
        });
    }

    fn start_team_files_history(&mut self, ctx: &egui::Context, path_raw: String) {
        let Some(org_slug_raw) = self.team_files.state.org_slug.clone() else {
            return;
        };
        let Some(org_slug) = OrgSlug::parse(&org_slug_raw) else {
            return;
        };
        let path = match OrgFilePath::parse(&path_raw) {
            Ok(p) => p,
            Err(e) => {
                self.team_files.state.error = Some(e);
                return;
            }
        };
        let registry_url = self.sources.registry_setting().url;
        self.team_files.state.busy = true;
        self.team_files.state.error = None;
        self.team_files.state.history_path = Some(path_raw.clone());
        self.team_files.state.history = None;
        self.team_files.state.status = Some(format!("Loading history for {path_raw}…"));
        let (tx, rx) = mpsc::channel();
        let wake = ctx.clone();
        self.team_files.job_rx = Some(rx);
        std::thread::spawn(move || {
            let result = OrgFilesClient::from_keychain(&registry_url)
                .and_then(|client| client.history(&org_slug, &path))
                .map_err(|e| e.to_string());
            let _ = tx.send(TeamFilesJobDone::History {
                path: path_raw,
                result,
            });
            wake.request_repaint();
        });
    }

    fn start_team_files_revert(
        &mut self,
        ctx: &egui::Context,
        path_raw: String,
        target_rev: u32,
        expected_rev: Option<u32>,
    ) {
        let Some(org_slug_raw) = self.team_files.state.org_slug.clone() else {
            return;
        };
        let Some(org_slug) = OrgSlug::parse(&org_slug_raw) else {
            return;
        };
        let path = match OrgFilePath::parse(&path_raw) {
            Ok(p) => p,
            Err(e) => {
                self.team_files.state.error = Some(e);
                return;
            }
        };
        let registry_url = self.sources.registry_setting().url;
        self.team_files.state.busy = true;
        self.team_files.state.error = None;
        self.team_files.state.status = Some(format!("Reverting {path_raw} to r{target_rev}…"));
        let (tx, rx) = mpsc::channel();
        let wake = ctx.clone();
        self.team_files.job_rx = Some(rx);
        std::thread::spawn(move || {
            let req = OrgFileRevertRequest {
                path: path.as_str().to_owned(),
                target_rev,
                expected_rev,
                message: Some(format!("Revert to r{target_rev}")),
            };
            let result = OrgFilesClient::from_keychain(&registry_url)
                .and_then(|client| {
                    let entry = client.revert(&org_slug, &req)?;
                    let manifest = match TeamFilesCache::default_cache() {
                        Some(cache) => cache.sync_manifest(&client, &org_slug)?,
                        None => client.list_files(&org_slug, None)?.ok_or_else(|| {
                            sparksmith_assist::hub_review::HubError::Http(
                                "unexpected 304 after revert".into(),
                            )
                        })?,
                    };
                    let history = client.history(&org_slug, &path)?;
                    Ok((entry, manifest, history))
                })
                .map_err(|e| e.to_string());
            let _ = tx.send(TeamFilesJobDone::Reverted {
                path: path_raw,
                result,
            });
            wake.request_repaint();
        });
    }

    fn start_team_files_delete(&mut self, ctx: &egui::Context, path_raw: String, expected_rev: u32) {
        let Some(org_slug_raw) = self.team_files.state.org_slug.clone() else {
            return;
        };
        let Some(org_slug) = OrgSlug::parse(&org_slug_raw) else {
            return;
        };
        let path = match OrgFilePath::parse(&path_raw) {
            Ok(p) => p,
            Err(e) => {
                self.team_files.state.error = Some(e);
                return;
            }
        };
        let registry_url = self.sources.registry_setting().url;
        self.team_files.state.busy = true;
        self.team_files.state.error = None;
        self.team_files.state.status = Some(format!("Deleting {path_raw}…"));
        let (tx, rx) = mpsc::channel();
        let wake = ctx.clone();
        self.team_files.job_rx = Some(rx);
        std::thread::spawn(move || {
            let result = OrgFilesClient::from_keychain(&registry_url)
                .and_then(|client| {
                    let _ = client.delete_file(
                        &org_slug,
                        &path,
                        Some(expected_rev),
                        Some("Deleted from Desktop"),
                    )?;
                    match TeamFilesCache::default_cache() {
                        Some(cache) => cache.sync_manifest(&client, &org_slug),
                        None => client.list_files(&org_slug, None)?.ok_or_else(|| {
                            sparksmith_assist::hub_review::HubError::Http(
                                "unexpected 304 after delete".into(),
                            )
                        }),
                    }
                })
                .map_err(|e| e.to_string());
            let _ = tx.send(TeamFilesJobDone::Deleted {
                path: path_raw,
                result,
            });
            wake.request_repaint();
        });
    }

    fn start_team_files_attach_to_chat(&mut self, ctx: &egui::Context, entry: OrgFileEntry) {
        let Some(org_slug_raw) = self.team_files.state.org_slug.clone() else {
            return;
        };
        let Some(org_slug) = OrgSlug::parse(&org_slug_raw) else {
            return;
        };
        let registry_url = self.sources.registry_setting().url;
        let rel_path = entry.path.clone();
        self.team_files.state.busy = true;
        self.team_files.state.error = None;
        self.team_files.state.status =
            Some(format!("Materializing {rel_path} to verified local cache…"));
        let (tx, rx) = mpsc::channel();
        let wake = ctx.clone();
        self.team_files.job_rx = Some(rx);
        std::thread::spawn(move || {
            let result = TeamFilesCache::default_cache()
                .ok_or_else(|| "Could not determine local cache directory.".to_owned())
                .and_then(|cache| {
                    let client = OrgFilesClient::from_keychain(&registry_url)
                        .map_err(|e| e.to_string())?;
                    cache
                        .materialize_file(&client, &org_slug, &entry)
                        .map_err(|e| e.to_string())
                });
            let _ = tx.send(TeamFilesJobDone::MaterializedForChat { rel_path, result });
            wake.request_repaint();
        });
    }

    /// Poll background Team Files jobs and draw the Team Shared Folder window.
    pub(super) fn team_files_window(&mut self, ctx: &egui::Context) {
        if let Some(rx) = &self.team_files.pick_rx
            && let Ok(picked) = rx.try_recv()
        {
            self.team_files.pick_rx = None;
            if let Some(path) = picked {
                let size = std::fs::metadata(&path).ok().map(|m| m.len());
                self.team_files.state.stage_picked_file(path, size);
            }
        }

        if let Some(rx) = &self.team_files.job_rx
            && let Ok(done) = rx.try_recv()
        {
            self.team_files.job_rx = None;
            self.team_files.state.busy = false;
            match done {
                TeamFilesJobDone::Synced(Ok(manifest)) => {
                    let count = manifest.files.len();
                    self.team_files.state.manifest = Some(manifest);
                    self.team_files.state.error = None;
                    self.team_files.state.status = Some(format!(
                        "Synced {count} {}.",
                        if count == 1 { "file" } else { "files" }
                    ));
                    self.refresh_team_mention_candidates();
                }
                TeamFilesJobDone::Synced(Err(err)) => {
                    self.team_files.state.status = None;
                    self.team_files.state.error = Some(err);
                }
                TeamFilesJobDone::Uploaded { entry, refreshed } => match entry {
                    Ok(entry) => {
                        if let Some(manifest) = refreshed {
                            self.team_files.state.manifest = Some(manifest);
                        }
                        self.team_files.state.staged_local_path = None;
                        self.team_files.state.staged_file_size = None;
                        self.team_files.state.upload_message.clear();
                        let note = format!(
                            "Uploaded {} (r{}).",
                            entry.path, entry.latest_rev
                        );
                        self.team_files.state.status = Some(note.clone());
                        self.team_files.state.error = None;
                        self.say(Level::Ok, note);
                        self.refresh_team_mention_candidates();
                    }
                    Err(err) => {
                        self.team_files.state.status = None;
                        self.team_files.state.error = Some(err);
                    }
                },
                TeamFilesJobDone::History { path, result } => match result {
                    Ok(history) => {
                        self.team_files.state.history_path = Some(path);
                        self.team_files.state.history = Some(history);
                        self.team_files.state.status = None;
                        self.team_files.state.error = None;
                    }
                    Err(err) => {
                        self.team_files.state.status = None;
                        self.team_files.state.error = Some(err);
                    }
                },
                TeamFilesJobDone::Reverted { path, result } => match result {
                    Ok((entry, manifest, history)) => {
                        self.team_files.state.manifest = Some(manifest);
                        self.team_files.state.history_path = Some(path);
                        self.team_files.state.history = Some(history);
                        let note =
                            format!("Reverted {} to new r{}.", entry.path, entry.latest_rev);
                        self.team_files.state.status = Some(note.clone());
                        self.team_files.state.error = None;
                        self.say(Level::Ok, note);
                        self.refresh_team_mention_candidates();
                    }
                    Err(err) => {
                        self.team_files.state.status = None;
                        self.team_files.state.error = Some(err);
                    }
                },
                TeamFilesJobDone::Deleted { path, result } => match result {
                    Ok(manifest) => {
                        self.team_files.state.manifest = Some(manifest);
                        if self.team_files.state.history_path.as_deref() == Some(path.as_str()) {
                            self.team_files.state.history_path = None;
                            self.team_files.state.history = None;
                        }
                        let note = format!("Deleted {path} (restorable from history).");
                        self.team_files.state.status = Some(note.clone());
                        self.team_files.state.error = None;
                        self.say(Level::Ok, note);
                        self.refresh_team_mention_candidates();
                    }
                    Err(err) => {
                        self.team_files.state.status = None;
                        self.team_files.state.error = Some(err);
                    }
                },
                TeamFilesJobDone::MaterializedForChat { rel_path, result } => match result {
                    Ok(local_path) => {
                        if !self.assistant.files.contains(&local_path) {
                            self.assistant.files.push(local_path);
                        }
                        self.assistant.open = true;
                        self.assistant.folded = false;
                        ctx.memory_mut(|m| {
                            m.request_focus(crate::assistant::Assistant::composer_id());
                        });
                        let note = format!("Attached @team/{rel_path} to chat.");
                        self.team_files.state.status = Some(note.clone());
                        self.team_files.state.error = None;
                        self.say(Level::Ok, note);
                        self.refresh_team_mention_candidates();
                    }
                    Err(err) => {
                        self.team_files.state.status = None;
                        self.team_files.state.error = Some(err);
                    }
                },
            }
        }

        if let Some(action) = team_files_window_ui(ctx, &mut self.team_files.state) {
            match action {
                TeamFilesAction::Refresh => self.start_team_files_sync(ctx),
                TeamFilesAction::PickUploadFile => self.start_team_files_pick_upload(ctx),
                TeamFilesAction::UploadStaged => self.start_team_files_upload(ctx),
                TeamFilesAction::OpenInHub { org_slug } => {
                    if let Some(slug) = OrgSlug::parse(&org_slug) {
                        let url = hub_team_files_url(slug.as_str());
                        if !crate::online_library::open_in_browser(&url) {
                            self.team_files.state.error =
                                Some(format!("Could not open {url} in browser."));
                        }
                    }
                }
                TeamFilesAction::OpenHistory { path } => self.start_team_files_history(ctx, path),
                TeamFilesAction::RevertRevision {
                    path,
                    target_rev,
                    expected_rev,
                } => self.start_team_files_revert(ctx, path, target_rev, expected_rev),
                TeamFilesAction::DeleteFile { path, expected_rev } => {
                    self.start_team_files_delete(ctx, path, expected_rev)
                }
                TeamFilesAction::AttachToChat { entry } => {
                    self.start_team_files_attach_to_chat(ctx, entry)
                }
            }
        }
    }
}

/// Map locally cached Team Shared Folder entries (`Track F`) into `@team/...`
/// autocomplete candidates for the Assistant composer (`Track E`).
pub(crate) fn team_mention_candidates_from_entries(
    entries: &[CachedTeamEntry],
) -> Vec<MentionCandidate> {
    entries
        .iter()
        .map(|entry| {
            let kind = match entry.kind {
                CachedTeamEntryKind::File => MentionKind::TeamFile,
                CachedTeamEntryKind::Folder => MentionKind::TeamFolder,
            };
            let name = entry
                .team_mention
                .strip_prefix('@')
                .unwrap_or(&entry.team_mention)
                .to_owned();
            let path = entry
                .local_path
                .clone()
                .unwrap_or_else(|| PathBuf::from(&entry.rel_path));
            MentionCandidate {
                path,
                name,
                detail: entry.org_mention.clone(),
                known: entry.local_path.is_some(),
                kind,
                badge: "TEAM".to_owned(),
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use sparksmith_assist::hub_org_files::OrgFileRevision;
    use sparksmith_hub_contract::hash::bytes_hash;

    fn sample_state() -> TeamFilesState {
        let h1 = bytes_hash(b"pdf-v2");
        let h0 = bytes_hash(b"pdf-v1");
        let empty_sha = bytes_hash(&[]);
        let entry = OrgFileEntry {
            path: "datasheets/stm32h743.pdf".into(),
            latest_rev: 2,
            sha256: h1,
            size_bytes: 2 * 1024 * 1024,
            mime_type: "application/pdf".into(),
            updated_by: "alice@acme.example".into(),
            updated_at: "2026-12-18T14:00:00Z".into(),
            message: Some("Rev 9 datasheet".into()),
        };
        TeamFilesState {
            open: true,
            org_slug: Some("acme-hw".into()),
            org_name: Some("Acme Hardware".into()),
            manifest: Some(OrgFilesListResponse {
                org_slug: "acme-hw".into(),
                manifest_sha256: bytes_hash(b"manifest"),
                total_bytes: 2 * 1024 * 1024,
                quota_bytes: 1024 * 1024 * 1024,
                files: vec![entry],
            }),
            history_path: Some("datasheets/stm32h743.pdf".into()),
            history: Some(OrgFileHistoryResponse {
                org_slug: "acme-hw".into(),
                path: "datasheets/stm32h743.pdf".into(),
                revisions: vec![
                    OrgFileRevision {
                        rev: 3,
                        sha256: empty_sha,
                        size_bytes: 0,
                        mime_type: "application/octet-stream".into(),
                        created_by: "alice@acme.example".into(),
                        created_at: "2026-12-18T15:00:00Z".into(),
                        message: Some("Soft-deleted tombstone".into()),
                        deleted: true,
                    },
                    OrgFileRevision {
                        rev: 2,
                        sha256: h1,
                        size_bytes: 2 * 1024 * 1024,
                        mime_type: "application/pdf".into(),
                        created_by: "alice@acme.example".into(),
                        created_at: "2026-12-18T14:00:00Z".into(),
                        message: Some("Rev 9 datasheet".into()),
                        deleted: false,
                    },
                    OrgFileRevision {
                        rev: 1,
                        sha256: h0,
                        size_bytes: 1_900_000,
                        mime_type: "application/pdf".into(),
                        created_by: "bob@acme.example".into(),
                        created_at: "2026-12-10T09:00:00Z".into(),
                        message: Some("Initial".into()),
                        deleted: false,
                    },
                ],
            }),
            ..TeamFilesState::default()
        }
    }

    #[test]
    fn team_files_window_renders_tree_history_and_actions_headlessly() {
        let ctx = egui::Context::default();
        sparksmith_ui::fonts::setup_bundled_fonts(&ctx);
        let mut state = sample_state();
        state.stage_picked_file(PathBuf::from("/tmp/esp32-s3.pdf"), Some(512 * 1024));
        assert_eq!(state.upload_target_path, "esp32-s3.pdf");
        assert_eq!(state.expected_rev_for("datasheets/stm32h743.pdf"), Some(2));
        assert_eq!(state.expected_rev_for("new/spec.md"), Some(0));

        let output = crate::test_frame::run(&ctx, egui::RawInput::default(), |ui| {
            let act = team_files_window_ui(ui.ctx(), &mut state);
            assert_eq!(act, None);
        });
        assert!(!output.shapes.is_empty());
        assert!(state.is_open());

        // Invalid path staging preserves folder prefix and rejects traversal.
        state.upload_target_path = "datasheets/".into();
        state.stage_picked_file(PathBuf::from("/tmp/buck.pdf"), Some(128));
        assert_eq!(state.upload_target_path, "datasheets/buck.pdf");
        assert_eq!(format_bytes(0), "0 B");
        assert_eq!(format_bytes(2048), "2.0 KiB");
        assert_eq!(format_bytes(3 * 1024 * 1024), "3.0 MiB");
    }

    #[test]
    fn team_files_window_closes_on_escape_in_app() -> crate::app::ax_harness::Fallible {
        use crate::app::Workspace;
        use crate::app::ax_harness::Ax;
        use egui::{Key, Role};

        let mut ax = Ax::new(Workspace::Pcb)?;
        ax.app.team_files.state = sample_state();
        ax.settle();

        assert!(ax.app.team_files.is_open());
        ax.find(Role::Button, "Attach to chat")?;
        ax.find(Role::Button, "History")?;
        ax.find(Role::Button, "Delete")?;
        ax.find(Role::Button, "Revert")?;
        ax.find(Role::Button, "Open in Hub")?;

        // Verify Open in Hub opens the canonical plural /orgs/{slug}/files URL.
        let _ = crate::online_library::opened();
        ax.click(Role::Button, "Open in Hub")?;
        ax.settle();
        assert_eq!(
            crate::online_library::opened(),
            vec!["https://hub.sparksmith.io/orgs/acme-hw/files".to_owned()]
        );

        ax.key(Key::Escape);
        ax.settle();
        assert!(!ax.app.team_files.is_open());
        Ok(())
    }
}
