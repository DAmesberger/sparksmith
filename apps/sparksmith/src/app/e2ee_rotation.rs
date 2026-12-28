//! Two-phase Zero-Knowledge E2EE key rotation (`SYNC-01`) and on-demand
//! Recovery Key export helpers (`SYNC-03`).
//!
//! Safety invariants:
//! 1. Never mutates the OS keychain until Hub confirms `PUT /v1/account/e2ee/keys`
//!    with optimistic CAS (`expected_updated_at`).
//! 2. Re-wraps ALL accessible epochs of every writable E2EE project with CAS
//!    `expected_epoch` before switching the account's active Hub public key.
//! 3. Archives the previous active keypair in `sparksmith-e2ee-archive` BEFORE
//!    promoting the staged keypair so Viewer-only, 0-revision, or unaccessible
//!    projects remain 100% decryptable.
//! 4. On any Hub conflict or network failure mid-rotation, performs best-effort
//!    rollback of already-rewrapped project DEKs and leaves the local OS
//!    keychain completely untouched.

use super::project_sync::RecoveryKeyModal;
use sparksmith_assist::e2ee::{
    AccountKeypair, AccountKeyring, ExportedRecoveryKey, HubAccountE2eeKeys, HubE2eeClient,
    HubRecipientKind, HubWrappedDekList, RotationActivation, StagedKeypair,
    export_recovery_key_for_active, generate_staged_keypair, load_keyring, project_aad_id,
    rewrap_project_deks_for_new_key, rotate_local_keypair_preserving_archive,
};
use sparksmith_assist::hub_review::HubError;
use sparksmith_assist::project_sync::{ProjectSyncClient, SyncError, SyncPage, SyncProjectRef};
use sparksmith_hub_contract::status::codes::E2EE_EPOCH_CONFLICT;
use std::collections::BTreeSet;
use std::fmt;

/// Account E2EE project discovered via `GET /v1/account/projects`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct AccountE2eeProject {
    pub project: SyncProjectRef,
    /// Current active DEK epoch from the project's E2EE policy (`0` if unknown).
    pub current_epoch: u32,
}

/// Summary of one writable project whose DEKs were re-wrapped during rotation.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct RewrappedProjectSummary {
    pub project_id: String,
    pub epochs_rewrapped: Vec<u32>,
    pub epochs_unaccessible: Vec<u32>,
}

/// Why an E2EE project was left on the archived previous keypair instead of
/// being re-wrapped during rotation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ArchivedProjectReason {
    /// Caller holds a read-only role (Viewer / Reviewer); Hub refused `PUT` with 403.
    ReadOnlyRole,
    /// Project has no wrapped DEKs initialized on Hub yet (e.g. 0 revisions).
    NoWrappedDeks,
    /// None of the project's wrapped DEKs could be unwrapped by the local keyring.
    NoAccessibleDek,
}

impl ArchivedProjectReason {
    pub(crate) fn label(self) -> &'static str {
        match self {
            Self::ReadOnlyRole => "read-only role",
            Self::NoWrappedDeks => "no wrapped keys yet",
            Self::NoAccessibleDek => "no matching local key",
        }
    }
}

/// Summary of one project that stays decryptable via the archived previous keypair.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ArchivedProjectSummary {
    pub project_id: String,
    pub reason: ArchivedProjectReason,
}

/// Structured audit report returned after a safe two-phase E2EE key rotation.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct RotationReport {
    pub previous_fingerprint: String,
    pub active_fingerprint: String,
    pub projects_rewrapped: Vec<RewrappedProjectSummary>,
    pub projects_kept_via_archive: Vec<ArchivedProjectSummary>,
    pub archived_count: usize,
    pub cleared_browser_recovery_vault: bool,
}

impl RotationReport {
    /// Human-readable one-paragraph summary suitable for Settings › Account & libraries.
    pub(crate) fn summary_message(&self) -> String {
        let rewrapped = self.projects_rewrapped.len();
        let kept = self.projects_kept_via_archive.len();
        let mut parts = Vec::new();
        parts.push(format!(
            "Rotated E2EE key ({} → {}).",
            self.previous_fingerprint, self.active_fingerprint
        ));
        if rewrapped > 0 {
            let noun = if rewrapped == 1 {
                "project"
            } else {
                "projects"
            };
            parts.push(format!("Re-wrapped {rewrapped} encrypted {noun}."));
        } else {
            parts.push("No writable encrypted projects required re-wrapping.".to_owned());
        }
        if kept > 0 {
            let noun = if kept == 1 { "project" } else { "projects" };
            let reasons: Vec<String> = self
                .projects_kept_via_archive
                .iter()
                .take(3)
                .map(|p| format!("{} ({})", p.project_id, p.reason.label()))
                .collect();
            let more = if kept > 3 {
                format!(", +{} more", kept - 3)
            } else {
                String::new()
            };
            parts.push(format!(
                "{kept} {noun} kept readable via archived key: {}{more}.",
                reasons.join(", ")
            ));
        }
        let archived_noun = if self.archived_count == 1 {
            "previous key"
        } else {
            "previous keys"
        };
        parts.push(format!(
            "{} {archived_noun} archived in OS keychain.",
            self.archived_count
        ));
        if self.cleared_browser_recovery_vault {
            parts.push(
                "Previous browser vault recovery blob was cleared; re-enable Browser Vault after saving your new Recovery Key."
                    .to_owned(),
            );
        }
        parts.push("Save your new Recovery Key from the dialog.".to_owned());
        parts.join(" ")
    }
}

/// Successful output of [`run_safe_e2ee_key_rotation`], carrying the new
/// [`ExportedRecoveryKey`] so the UI can open the Recovery Key modal immediately.
#[derive(Clone, Debug)]
pub(crate) struct RotationOutcome {
    pub active_fingerprint: String,
    pub exported_recovery: ExportedRecoveryKey,
    pub report: RotationReport,
}

impl RotationOutcome {
    /// Convert the newly activated keypair's recovery material into a
    /// [`RecoveryKeyModal`] ready for `ProjectSyncWindow::show_recovery_modal`.
    pub(crate) fn recovery_modal(&self) -> RecoveryKeyModal {
        recovery_modal_from_exported(&self.exported_recovery, None)
    }
}

/// Actionable error returned when E2EE key rotation refuses or aborts cleanly.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum RotationError {
    NotSignedIn(String),
    NoActiveKeypair,
    Keychain(String),
    Crypto(String),
    AccountKeyConflict(String),
    Hub(String),
}

impl fmt::Display for RotationError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotSignedIn(msg) => write!(
                f,
                "Sign in to Sparksmith Hub before rotating your E2EE key ({msg}). Existing key left untouched."
            ),
            Self::NoActiveKeypair => write!(
                f,
                "No active E2EE keypair found in the OS keychain. Initialize an E2EE key first."
            ),
            Self::Keychain(msg) => write!(f, "OS keychain error during E2EE key rotation: {msg}"),
            Self::Crypto(msg) => write!(
                f,
                "Cryptographic error during E2EE key rotation: {msg}. Existing key left untouched."
            ),
            Self::AccountKeyConflict(msg) => write!(
                f,
                "Another device updated your Hub E2EE key while rotating ({msg}). Existing key left untouched; retry rotation."
            ),
            Self::Hub(msg) => write!(
                f,
                "Hub rejected or failed during E2EE key rotation: {msg}. Existing key left untouched."
            ),
        }
    }
}

impl std::error::Error for RotationError {}

/// Per-project DEK fetch / update error classification used by [`RotationBackend`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum ProjectDekError {
    /// HTTP 403 (`collab.read_only` or insufficient role) — safe to skip and keep via archive.
    ReadOnly(String),
    /// HTTP 409 `e2ee.epoch_conflict` — retry once after refetching policy + DEKs.
    EpochConflict(String),
    /// Any other Hub / transport / server error — abort rotation cleanly.
    Hub(String),
}

/// Abstract Hub + OS-keychain boundary for [`run_safe_e2ee_key_rotation_with`],
/// enabling deterministic unit testing of every rotation state-machine branch.
pub(crate) trait RotationBackend {
    fn load_keyring(&self) -> Result<AccountKeyring, RotationError>;
    fn get_account_keys(&self) -> Result<Option<HubAccountE2eeKeys>, RotationError>;
    fn list_account_e2ee_projects(&self) -> Result<Vec<AccountE2eeProject>, RotationError>;
    fn get_project_deks(
        &self,
        project: &SyncProjectRef,
    ) -> Result<Option<HubWrappedDekList>, ProjectDekError>;
    fn get_project_policy_epoch(
        &self,
        project: &SyncProjectRef,
    ) -> Result<Option<u32>, ProjectDekError>;
    fn put_project_deks(
        &self,
        project: &SyncProjectRef,
        list: &HubWrappedDekList,
    ) -> Result<HubWrappedDekList, ProjectDekError>;
    fn put_account_keys(
        &self,
        keys: &HubAccountE2eeKeys,
    ) -> Result<HubAccountE2eeKeys, RotationError>;
    fn activate_staged_keypair(
        &self,
        staged: &StagedKeypair,
    ) -> Result<RotationActivation, RotationError>;
}

struct HubKeychainRotationBackend {
    registry_url: String,
    e2ee_client: HubE2eeClient,
    sync_client: ProjectSyncClient,
}

impl HubKeychainRotationBackend {
    fn from_keychain(registry_url: &str) -> Result<Self, RotationError> {
        let e2ee_client = HubE2eeClient::from_keychain(registry_url).map_err(|e| match e {
            HubError::NotSignedIn(msg) => RotationError::NotSignedIn(msg),
            other => RotationError::Hub(other.to_string()),
        })?;
        let sync_client = ProjectSyncClient::from_keychain(registry_url).map_err(|e| match e {
            SyncError::NotSignedIn(msg) => RotationError::NotSignedIn(msg),
            other => RotationError::Hub(other.to_string()),
        })?;
        Ok(Self {
            registry_url: registry_url.to_owned(),
            e2ee_client,
            sync_client,
        })
    }
}

fn map_project_hub_error(err: HubError) -> ProjectDekError {
    if err.is_read_only() {
        return ProjectDekError::ReadOnly(err.to_string());
    }
    match err {
        HubError::Api {
            status: 403,
            message,
            ..
        } => ProjectDekError::ReadOnly(message),
        HubError::Api {
            status: 409,
            code: Some(ref c),
            ref message,
        } if c == E2EE_EPOCH_CONFLICT => ProjectDekError::EpochConflict(message.clone()),
        other => ProjectDekError::Hub(other.to_string()),
    }
}

impl RotationBackend for HubKeychainRotationBackend {
    fn load_keyring(&self) -> Result<AccountKeyring, RotationError> {
        load_keyring(&self.registry_url).map_err(|e| RotationError::Keychain(e.to_string()))
    }

    fn get_account_keys(&self) -> Result<Option<HubAccountE2eeKeys>, RotationError> {
        self.e2ee_client.get_account_keys().map_err(|e| match e {
            HubError::NotSignedIn(msg) => RotationError::NotSignedIn(msg),
            other => RotationError::Hub(format!("Could not fetch account E2EE keys: {other}")),
        })
    }

    fn list_account_e2ee_projects(&self) -> Result<Vec<AccountE2eeProject>, RotationError> {
        const PAGE_LIMIT: u64 = 100;
        const MAX_PAGES: usize = 100;
        let mut offset: u64 = 0;
        let mut projects = Vec::new();
        for _ in 0..MAX_PAGES {
            let page = self
                .sync_client
                .list_projects(SyncPage {
                    limit: PAGE_LIMIT,
                    offset,
                })
                .map_err(|e| match e {
                    SyncError::NotSignedIn(msg) => RotationError::NotSignedIn(msg),
                    other => {
                        RotationError::Hub(format!("Could not list Hub account projects: {other}"))
                    }
                })?;
            let fetched = page.rows.len();
            for row in page.rows {
                if let Some(policy) = row.e2ee
                    && policy.enabled
                {
                    projects.push(AccountE2eeProject {
                        project: row.project,
                        current_epoch: policy.key_epoch,
                    });
                }
            }
            if fetched == 0 {
                break;
            }
            offset = offset.saturating_add(fetched as u64);
            if (offset as usize) >= page.total {
                break;
            }
        }
        Ok(projects)
    }

    fn get_project_deks(
        &self,
        project: &SyncProjectRef,
    ) -> Result<Option<HubWrappedDekList>, ProjectDekError> {
        self.e2ee_client
            .get_project_deks_confirmed(project)
            .map_err(map_project_hub_error)
    }

    fn get_project_policy_epoch(
        &self,
        project: &SyncProjectRef,
    ) -> Result<Option<u32>, ProjectDekError> {
        self.e2ee_client
            .get_project_policy_confirmed(project)
            .map(|opt| opt.map(|p| p.key_epoch))
            .map_err(map_project_hub_error)
    }

    fn put_project_deks(
        &self,
        project: &SyncProjectRef,
        list: &HubWrappedDekList,
    ) -> Result<HubWrappedDekList, ProjectDekError> {
        self.e2ee_client
            .put_project_deks(project, list)
            .map_err(map_project_hub_error)
    }

    fn put_account_keys(
        &self,
        keys: &HubAccountE2eeKeys,
    ) -> Result<HubAccountE2eeKeys, RotationError> {
        self.e2ee_client
            .put_account_keys(keys)
            .map_err(|e| match e {
                HubError::NotSignedIn(msg) => RotationError::NotSignedIn(msg),
                HubError::Api {
                    status: 409,
                    message,
                    ..
                } => RotationError::AccountKeyConflict(message),
                other => {
                    RotationError::Hub(format!("Could not update Hub account E2EE keys: {other}"))
                }
            })
    }

    fn activate_staged_keypair(
        &self,
        staged: &StagedKeypair,
    ) -> Result<RotationActivation, RotationError> {
        rotate_local_keypair_preserving_archive(&self.registry_url, staged)
            .map_err(|e| RotationError::Keychain(e.to_string()))
    }
}

/// Run the full two-phase Zero-Knowledge E2EE key rotation workflow against
/// Hub + OS keychain for `registry_url` (`SYNC-01`).
pub(crate) fn run_safe_e2ee_key_rotation(
    registry_url: &str,
) -> Result<RotationOutcome, RotationError> {
    let keyring = load_keyring(registry_url).map_err(|e| RotationError::Keychain(e.to_string()))?;
    if keyring.active().is_none() {
        return Err(RotationError::NoActiveKeypair);
    }
    let backend = HubKeychainRotationBackend::from_keychain(registry_url)?;
    run_safe_e2ee_key_rotation_with(&backend)
}

/// Execute the two-phase E2EE key rotation state machine against an abstract
/// [`RotationBackend`] (shared by production and deterministic unit tests).
pub(crate) fn run_safe_e2ee_key_rotation_with(
    backend: &dyn RotationBackend,
) -> Result<RotationOutcome, RotationError> {
    // Phase 1.1: Load existing AccountKeyring and require an active keypair.
    let keyring = backend.load_keyring()?;
    let Some(previous_active) = keyring.active() else {
        return Err(RotationError::NoActiveKeypair);
    };
    let previous_fingerprint = previous_active.fingerprint();

    // Phase 1.2: Fetch current Hub account E2EE keys for CAS `expected_updated_at`.
    let current_hub_keys = backend.get_account_keys()?;
    let expected_updated_at = Some(current_hub_keys.as_ref().map_or(0, |k| k.updated_at));
    let had_browser_recovery_vault = current_hub_keys
        .as_ref()
        .is_some_and(|k| k.recovery.is_some() || k.recovery_blob_b64.is_some());

    // Phase 1.3: Generate StagedKeypair strictly in memory (never mutates keychain).
    let staged = generate_staged_keypair().map_err(|e| RotationError::Crypto(e.to_string()))?;
    let new_pub_b64 = staged.public_key_b64();

    // Phase 1.4: Re-wrap all accessible epochs of every writable E2EE project.
    let e2ee_projects = backend.list_account_e2ee_projects()?;
    let mut projects_rewrapped = Vec::new();
    let mut projects_kept_via_archive = Vec::new();
    let mut rollback_stack: Vec<(SyncProjectRef, HubWrappedDekList)> = Vec::new();

    for entry in e2ee_projects {
        let project_id = project_aad_id(&entry.project);
        let mut known_epoch = entry.current_epoch;

        for attempt in 0..2 {
            let existing = match backend.get_project_deks(&entry.project) {
                Ok(Some(list)) if !list.deks.is_empty() => list,
                Ok(_) => {
                    projects_kept_via_archive.push(ArchivedProjectSummary {
                        project_id: project_id.clone(),
                        reason: ArchivedProjectReason::NoWrappedDeks,
                    });
                    break;
                }
                Err(ProjectDekError::ReadOnly(_)) => {
                    projects_kept_via_archive.push(ArchivedProjectSummary {
                        project_id: project_id.clone(),
                        reason: ArchivedProjectReason::ReadOnlyRole,
                    });
                    break;
                }
                Err(ProjectDekError::EpochConflict(msg) | ProjectDekError::Hub(msg)) => {
                    rollback_project_deks(backend, &rollback_stack);
                    return Err(RotationError::Hub(format!(
                        "Could not read wrapped keys for {project_id}: {msg}"
                    )));
                }
            };

            let expected_epoch = if known_epoch > 0 {
                Some(known_epoch)
            } else {
                match backend.get_project_policy_epoch(&entry.project) {
                    Ok(Some(ep)) if ep > 0 => Some(ep),
                    Ok(_) => existing.deks.iter().map(|d| d.key_epoch).max(),
                    Err(ProjectDekError::ReadOnly(_)) => {
                        projects_kept_via_archive.push(ArchivedProjectSummary {
                            project_id: project_id.clone(),
                            reason: ArchivedProjectReason::ReadOnlyRole,
                        });
                        break;
                    }
                    Err(ProjectDekError::EpochConflict(msg) | ProjectDekError::Hub(msg)) => {
                        rollback_project_deks(backend, &rollback_stack);
                        return Err(RotationError::Hub(format!(
                            "Could not read E2EE policy for {project_id}: {msg}"
                        )));
                    }
                }
            };

            let rewrapped_res = match rewrap_project_deks_for_new_key(
                &keyring,
                &existing,
                &project_id,
                &new_pub_b64,
                expected_epoch,
            ) {
                Ok(r) => r,
                Err(e) => {
                    rollback_project_deks(backend, &rollback_stack);
                    return Err(RotationError::Crypto(format!(
                        "Could not re-wrap keys for {project_id}: {e}"
                    )));
                }
            };

            if rewrapped_res.epochs_rewrapped.is_empty() {
                projects_kept_via_archive.push(ArchivedProjectSummary {
                    project_id: project_id.clone(),
                    reason: ArchivedProjectReason::NoAccessibleDek,
                });
                break;
            }

            let original_caller_deks =
                collect_matching_caller_deks(&existing, &rewrapped_res.rewrapped, expected_epoch);

            match backend.put_project_deks(&entry.project, &rewrapped_res.rewrapped) {
                Ok(_) => {
                    rollback_stack.push((entry.project.clone(), original_caller_deks));
                    projects_rewrapped.push(RewrappedProjectSummary {
                        project_id: project_id.clone(),
                        epochs_rewrapped: rewrapped_res.epochs_rewrapped,
                        epochs_unaccessible: rewrapped_res.epochs_unaccessible,
                    });
                    break;
                }
                Err(ProjectDekError::ReadOnly(_)) => {
                    projects_kept_via_archive.push(ArchivedProjectSummary {
                        project_id: project_id.clone(),
                        reason: ArchivedProjectReason::ReadOnlyRole,
                    });
                    break;
                }
                Err(ProjectDekError::EpochConflict(_)) if attempt == 0 => {
                    known_epoch = 0;
                    continue;
                }
                Err(ProjectDekError::EpochConflict(msg) | ProjectDekError::Hub(msg)) => {
                    rollback_project_deks(backend, &rollback_stack);
                    return Err(RotationError::Hub(format!(
                        "Could not update wrapped keys for {project_id}: {msg}"
                    )));
                }
            }
        }
    }

    // Phase 1.5: Upload new public key to Hub with CAS `expected_updated_at`.
    // Any existing `recovery_blob_b64` encrypts the previous keypair (and any
    // `account-recovery-v1` descriptor binds the previous public key in AAD), so
    // we publish the clean new public key and surface the fresh Recovery Key
    // immediately after Hub confirms.
    let wire_keys = staged.to_wire_public_keys(None, expected_updated_at);
    if let Err(err) = backend.put_account_keys(&wire_keys) {
        rollback_project_deks(backend, &rollback_stack);
        return Err(err);
    }

    // Phase 2: ONLY after Hub confirms `PUT /v1/account/e2ee/keys`, archive the
    // previous keypair and promote the staged keypair in the OS keychain.
    let activation = backend.activate_staged_keypair(&staged)?;
    let exported_recovery = staged.exported_recovery_key();
    let report = RotationReport {
        previous_fingerprint,
        active_fingerprint: activation.active_fingerprint.clone(),
        projects_rewrapped,
        projects_kept_via_archive,
        archived_count: activation.archived_count,
        cleared_browser_recovery_vault: had_browser_recovery_vault,
    };

    Ok(RotationOutcome {
        active_fingerprint: activation.active_fingerprint,
        exported_recovery,
        report,
    })
}

fn collect_matching_caller_deks(
    existing: &HubWrappedDekList,
    rewrapped: &HubWrappedDekList,
    expected_epoch: Option<u32>,
) -> HubWrappedDekList {
    let targets: BTreeSet<(String, u32)> = rewrapped
        .deks
        .iter()
        .map(|d| (d.recipient_id.clone(), d.key_epoch))
        .collect();
    let deks = existing
        .deks
        .iter()
        .filter(|d| {
            d.recipient_kind == HubRecipientKind::Account
                && targets.contains(&(d.recipient_id.clone(), d.key_epoch))
        })
        .cloned()
        .collect();
    HubWrappedDekList {
        deks,
        expected_epoch,
    }
}

fn rollback_project_deks(
    backend: &dyn RotationBackend,
    written: &[(SyncProjectRef, HubWrappedDekList)],
) {
    for (project, original) in written.iter().rev() {
        if !original.deks.is_empty() {
            let _ = backend.put_project_deks(project, original);
        }
    }
}

/// Build a [`RecoveryKeyModal`] from exported active or newly rotated recovery
/// material (`SYNC-01` & `SYNC-03`).
pub(crate) fn recovery_modal_from_exported(
    exported: &ExportedRecoveryKey,
    note: Option<String>,
) -> RecoveryKeyModal {
    RecoveryKeyModal {
        fingerprint: exported.fingerprint.clone(),
        phrase_24_words: exported.phrase(),
        hex_key: exported.hex_key(),
        copied_note: note,
    }
}

/// Build a [`RecoveryKeyModal`] directly from an [`AccountKeypair`].
#[allow(dead_code)]
pub(crate) fn recovery_modal_from_keypair(
    keypair: &AccountKeypair,
    note: Option<String>,
) -> RecoveryKeyModal {
    let exported = ExportedRecoveryKey::from_keypair(keypair);
    recovery_modal_from_exported(&exported, note)
}

/// Load the currently active E2EE keypair's 24-word phrase + `SSK1-...` hex key
/// from the OS keychain for display in the Recovery Key modal (`SYNC-03`).
pub(crate) fn load_active_recovery_key_for_display(
    registry_url: &str,
) -> Result<RecoveryKeyModal, String> {
    load_active_recovery_key_for_display_with(registry_url, |url| {
        export_recovery_key_for_active(url).map_err(|e| e.to_string())
    })
}

pub(crate) fn load_active_recovery_key_for_display_with(
    registry_url: &str,
    loader: impl FnOnce(&str) -> Result<Option<ExportedRecoveryKey>, String>,
) -> Result<RecoveryKeyModal, String> {
    match loader(registry_url)? {
        Some(exported) => Ok(recovery_modal_from_exported(&exported, None)),
        None => Err("No active E2EE keypair is stored in the OS keychain for this Hub.".to_owned()),
    }
}

/// Preserve a newly provisioned first-push [`RecoveryKeyModal`] when the
/// subsequent `push_revision` call fails (`SYNC-03`).
///
/// Because the keypair was already persisted to the OS keychain before the
/// upload request ran, dropping `generated_recovery` on upload failure would
/// leave the user without their Recovery Key prompt on retries.
#[allow(dead_code)]
pub(crate) fn preserve_first_push_recovery_on_error(
    generated_recovery: Option<RecoveryKeyModal>,
) -> Option<RecoveryKeyModal> {
    generated_recovery.map(|mut modal| {
        modal.copied_note = Some(
            "A new E2EE keypair was saved to your OS keychain before the upload failed. Save this Recovery Key now (you can also view it anytime in Settings › Account & libraries)."
                .to_owned(),
        );
        modal
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use sparksmith_assist::e2ee::{
        DekRecipient, ProjectDek, unwrap_project_dek, unwrap_project_dek_with_keyring,
        wrap_dek_for_recipients,
    };
    use sparksmith_assist::project_sync::{SyncEntryName, SyncPublisherSlug};
    use std::cell::RefCell;
    use std::collections::BTreeMap;

    type Fallible = Result<(), Box<dyn std::error::Error>>;

    fn pref(publisher: &str, project: &str) -> Result<SyncProjectRef, Box<dyn std::error::Error>> {
        Ok(SyncProjectRef {
            publisher: SyncPublisherSlug::parse(publisher).ok_or("valid publisher")?,
            project: SyncEntryName::parse(project).ok_or("valid project")?,
        })
    }

    struct MockProject {
        project: SyncProjectRef,
        epoch: u32,
        deks: Option<HubWrappedDekList>,
        read_only_on_put: bool,
        fail_put_once_conflict: bool,
        fail_put_server_error: Option<String>,
    }

    struct MockBackend {
        keyring: RefCell<AccountKeyring>,
        hub_keys: RefCell<Option<HubAccountE2eeKeys>>,
        projects: RefCell<BTreeMap<String, MockProject>>,
        fail_put_account_keys: Option<RotationError>,
        put_account_keys_calls: RefCell<Vec<HubAccountE2eeKeys>>,
        activate_calls: RefCell<usize>,
    }

    impl MockBackend {
        fn new(
            active: Option<AccountKeypair>,
            archived: Vec<AccountKeypair>,
            hub_updated_at: Option<u64>,
        ) -> Self {
            let hub_keys = active.as_ref().and_then(|kp| {
                hub_updated_at.map(|ts| HubAccountE2eeKeys {
                    x25519_pub_b64: kp.public_key_b64(),
                    recovery_blob_b64: None,
                    updated_at: ts,
                    recovery: None,
                    expected_updated_at: None,
                })
            });
            Self {
                keyring: RefCell::new(AccountKeyring::new(active, archived)),
                hub_keys: RefCell::new(hub_keys),
                projects: RefCell::new(BTreeMap::new()),
                fail_put_account_keys: None,
                put_account_keys_calls: RefCell::new(Vec::new()),
                activate_calls: RefCell::new(0),
            }
        }

        fn add_project(&self, proj: MockProject) {
            let key = project_aad_id(&proj.project);
            self.projects.borrow_mut().insert(key, proj);
        }

        fn project_deks(&self, project_id: &str) -> Option<HubWrappedDekList> {
            self.projects
                .borrow()
                .get(project_id)
                .and_then(|p| p.deks.clone())
        }
    }

    impl RotationBackend for MockBackend {
        fn load_keyring(&self) -> Result<AccountKeyring, RotationError> {
            Ok(self.keyring.borrow().clone())
        }

        fn get_account_keys(&self) -> Result<Option<HubAccountE2eeKeys>, RotationError> {
            Ok(self.hub_keys.borrow().clone())
        }

        fn list_account_e2ee_projects(&self) -> Result<Vec<AccountE2eeProject>, RotationError> {
            Ok(self
                .projects
                .borrow()
                .values()
                .map(|p| AccountE2eeProject {
                    project: p.project.clone(),
                    current_epoch: p.epoch,
                })
                .collect())
        }

        fn get_project_deks(
            &self,
            project: &SyncProjectRef,
        ) -> Result<Option<HubWrappedDekList>, ProjectDekError> {
            let id = project_aad_id(project);
            Ok(self.projects.borrow().get(&id).and_then(|p| p.deks.clone()))
        }

        fn get_project_policy_epoch(
            &self,
            project: &SyncProjectRef,
        ) -> Result<Option<u32>, ProjectDekError> {
            let id = project_aad_id(project);
            Ok(self.projects.borrow().get(&id).map(|p| p.epoch))
        }

        fn put_project_deks(
            &self,
            project: &SyncProjectRef,
            list: &HubWrappedDekList,
        ) -> Result<HubWrappedDekList, ProjectDekError> {
            let id = project_aad_id(project);
            let mut projects = self.projects.borrow_mut();
            let entry = projects
                .get_mut(&id)
                .ok_or_else(|| ProjectDekError::Hub(format!("unknown project {id}")))?;
            if entry.read_only_on_put {
                return Err(ProjectDekError::ReadOnly(
                    "Viewer role cannot update DEKs".into(),
                ));
            }
            if let Some(err) = &entry.fail_put_server_error {
                return Err(ProjectDekError::Hub(err.clone()));
            }
            if entry.fail_put_once_conflict {
                entry.fail_put_once_conflict = false;
                entry.epoch += 1;
                return Err(ProjectDekError::EpochConflict(
                    "project epoch advanced concurrently".into(),
                ));
            }
            if let Some(expected) = list.expected_epoch
                && expected != entry.epoch
            {
                return Err(ProjectDekError::EpochConflict(format!(
                    "expected epoch {expected}, server has {}",
                    entry.epoch
                )));
            }
            // Simulate Hub per-(recipient_kind, recipient_id, key_epoch) UPSERT.
            let mut merged = entry.deks.clone().unwrap_or_default();
            for incoming in &list.deks {
                if let Some(existing) = merged.deks.iter_mut().find(|d| {
                    d.recipient_kind == incoming.recipient_kind
                        && d.recipient_id == incoming.recipient_id
                        && d.key_epoch == incoming.key_epoch
                }) {
                    *existing = incoming.clone();
                } else {
                    merged.deks.push(incoming.clone());
                }
            }
            entry.deks = Some(merged.clone());
            Ok(merged)
        }

        fn put_account_keys(
            &self,
            keys: &HubAccountE2eeKeys,
        ) -> Result<HubAccountE2eeKeys, RotationError> {
            self.put_account_keys_calls.borrow_mut().push(keys.clone());
            if let Some(err) = &self.fail_put_account_keys {
                return Err(err.clone());
            }
            let mut updated = keys.clone();
            updated.updated_at = keys.expected_updated_at.unwrap_or(0) + 1;
            *self.hub_keys.borrow_mut() = Some(updated.clone());
            Ok(updated)
        }

        fn activate_staged_keypair(
            &self,
            staged: &StagedKeypair,
        ) -> Result<RotationActivation, RotationError> {
            *self.activate_calls.borrow_mut() += 1;
            let mut kr = self.keyring.borrow_mut();
            let prev = kr.active().cloned();
            let mut archived = kr.archived().to_vec();
            let prev_fp = prev.as_ref().map(AccountKeypair::fingerprint);
            if let Some(p) = prev {
                archived.insert(0, p);
            }
            let archived_count = archived.len();
            *kr = AccountKeyring::new(Some(staged.keypair().clone()), archived);
            Ok(RotationActivation {
                active_fingerprint: staged.fingerprint(),
                active_public_key_b64: staged.public_key_b64(),
                archived_previous_fingerprint: prev_fp,
                archived_count,
            })
        }
    }

    #[test]
    fn refuses_rotation_cleanly_when_no_active_keypair_exists() -> Fallible {
        let backend = MockBackend::new(None, Vec::new(), None);
        let err = run_safe_e2ee_key_rotation_with(&backend)
            .err()
            .ok_or("expected NoActiveKeypair error")?;
        assert_eq!(err, RotationError::NoActiveKeypair);
        assert!(backend.put_account_keys_calls.borrow().is_empty());
        assert_eq!(*backend.activate_calls.borrow(), 0);
        Ok(())
    }

    #[test]
    fn rotates_writable_projects_preserves_viewer_projects_via_archive_and_formats_summary()
    -> Fallible {
        let old_kp = AccountKeypair::generate()?;
        let collab_kp = AccountKeypair::generate()?;
        let escrow_kp = AccountKeypair::generate()?;

        let backend = MockBackend::new(Some(old_kp.clone()), Vec::new(), Some(1_770_000_500));

        // 1. Writable project with epochs 1 and 2 + collaborator + org escrow.
        let p_write = pref("acme", "flight-ctrl")?;
        let dek1 = ProjectDek::generate()?;
        let dek2 = ProjectDek::generate()?;
        let mut write_deks = wrap_dek_for_recipients(
            &dek1,
            "acme/flight-ctrl",
            1,
            &[
                DekRecipient {
                    kind: HubRecipientKind::Account,
                    id: "acct-owner".into(),
                    x25519_pub_b64: old_kp.public_key_b64(),
                },
                DekRecipient {
                    kind: HubRecipientKind::Account,
                    id: "acct-collab".into(),
                    x25519_pub_b64: collab_kp.public_key_b64(),
                },
                DekRecipient {
                    kind: HubRecipientKind::OrgEscrow,
                    id: "org-acme".into(),
                    x25519_pub_b64: escrow_kp.public_key_b64(),
                },
            ],
        )?;
        let epoch2 = wrap_dek_for_recipients(
            &dek2,
            "acme/flight-ctrl",
            2,
            &[DekRecipient {
                kind: HubRecipientKind::Account,
                id: "acct-owner".into(),
                x25519_pub_b64: old_kp.public_key_b64(),
            }],
        )?;
        write_deks.deks.extend(epoch2.deks);
        backend.add_project(MockProject {
            project: p_write,
            epoch: 2,
            deks: Some(write_deks),
            read_only_on_put: false,
            fail_put_once_conflict: false,
            fail_put_server_error: None,
        });

        // 2. Viewer-only project (Hub returns 403 on PUT /e2ee/deks).
        let p_viewer = pref("partner", "readonly-board")?;
        let dek_viewer = ProjectDek::generate()?;
        let viewer_deks = wrap_dek_for_recipients(
            &dek_viewer,
            "partner/readonly-board",
            1,
            &[DekRecipient {
                kind: HubRecipientKind::Account,
                id: "acct-owner".into(),
                x25519_pub_b64: old_kp.public_key_b64(),
            }],
        )?;
        backend.add_project(MockProject {
            project: p_viewer,
            epoch: 1,
            deks: Some(viewer_deks),
            read_only_on_put: true,
            fail_put_once_conflict: false,
            fail_put_server_error: None,
        });

        // 3. Project with 0 revisions / no wrapped DEKs yet.
        let p_empty = pref("acme", "empty-board")?;
        backend.add_project(MockProject {
            project: p_empty,
            epoch: 0,
            deks: None,
            read_only_on_put: false,
            fail_put_once_conflict: false,
            fail_put_server_error: None,
        });

        let outcome = run_safe_e2ee_key_rotation_with(&backend)?;
        assert_ne!(outcome.active_fingerprint, old_kp.fingerprint());
        assert_eq!(outcome.report.previous_fingerprint, old_kp.fingerprint());
        assert_eq!(outcome.report.archived_count, 1);
        assert_eq!(outcome.report.projects_rewrapped.len(), 1);
        assert_eq!(
            outcome.report.projects_rewrapped[0].project_id,
            "acme/flight-ctrl"
        );
        assert_eq!(
            outcome.report.projects_rewrapped[0].epochs_rewrapped,
            vec![1, 2]
        );
        assert_eq!(outcome.report.projects_kept_via_archive.len(), 2);
        assert!(outcome.report.projects_kept_via_archive.iter().any(|p| {
            p.project_id == "partner/readonly-board"
                && p.reason == ArchivedProjectReason::ReadOnlyRole
        }));
        assert!(outcome.report.projects_kept_via_archive.iter().any(|p| {
            p.project_id == "acme/empty-board" && p.reason == ArchivedProjectReason::NoWrappedDeks
        }));

        // Verify CAS expected_updated_at was sent on PUT /v1/account/e2ee/keys.
        let calls = backend.put_account_keys_calls.borrow();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].expected_updated_at, Some(1_770_000_500));
        assert_eq!(
            calls[0].x25519_pub_b64,
            outcome.exported_recovery.public_key_b64
        );

        // Verify new active keypair alone decrypts BOTH epochs of acme/flight-ctrl,
        // and collaborator + org escrow entries are still intact.
        let new_keyring = backend.keyring.borrow().clone();
        let new_active = new_keyring.active().ok_or("new active")?;
        let updated_write = backend
            .project_deks("acme/flight-ctrl")
            .ok_or("updated write deks")?;
        assert_eq!(
            unwrap_project_dek(new_active, &updated_write, "acme/flight-ctrl", 1)?.as_bytes(),
            dek1.as_bytes()
        );
        assert_eq!(
            unwrap_project_dek(new_active, &updated_write, "acme/flight-ctrl", 2)?.as_bytes(),
            dek2.as_bytes()
        );
        assert_eq!(
            unwrap_project_dek(&collab_kp, &updated_write, "acme/flight-ctrl", 1)?.as_bytes(),
            dek1.as_bytes()
        );
        assert_eq!(
            unwrap_project_dek(&escrow_kp, &updated_write, "acme/flight-ctrl", 1)?.as_bytes(),
            dek1.as_bytes()
        );

        // Verify Viewer-only project STILL decrypts seamlessly via archived old keypair!
        let viewer_after = backend
            .project_deks("partner/readonly-board")
            .ok_or("viewer deks")?;
        let (unwrapped_viewer, used_fp) = unwrap_project_dek_with_keyring(
            &new_keyring,
            &viewer_after,
            "partner/readonly-board",
            1,
            None,
        )?;
        assert_eq!(unwrapped_viewer.as_bytes(), dek_viewer.as_bytes());
        assert_eq!(used_fp, old_kp.fingerprint());

        // Recovery modal carries valid 24-word phrase & SSK1 hex key for new keypair.
        let modal = outcome.recovery_modal();
        assert_eq!(modal.fingerprint, new_active.fingerprint());
        assert!(modal.hex_key.starts_with("SSK1-"));
        assert_eq!(
            AccountKeypair::from_recovery_key(&modal.phrase_24_words)?.public_key_bytes(),
            new_active.public_key_bytes()
        );

        let summary = outcome.report.summary_message();
        assert!(summary.contains("Re-wrapped 1 encrypted project"));
        assert!(summary.contains("partner/readonly-board (read-only role)"));
        assert!(summary.contains("1 previous key archived in OS keychain"));
        Ok(())
    }

    #[test]
    fn abort_on_hub_account_key_conflict_leaves_keychain_untouched_and_rolls_back_deks() -> Fallible
    {
        let old_kp = AccountKeypair::generate()?;
        let mut backend = MockBackend::new(Some(old_kp.clone()), Vec::new(), Some(42));
        backend.fail_put_account_keys = Some(RotationError::AccountKeyConflict(
            "409 e2ee.recovery_conflict".into(),
        ));

        let p = pref("acme", "motor-driver")?;
        let dek = ProjectDek::generate()?;
        let deks = wrap_dek_for_recipients(
            &dek,
            "acme/motor-driver",
            1,
            &[DekRecipient {
                kind: HubRecipientKind::Account,
                id: "acct-owner".into(),
                x25519_pub_b64: old_kp.public_key_b64(),
            }],
        )?;
        backend.add_project(MockProject {
            project: p,
            epoch: 1,
            deks: Some(deks),
            read_only_on_put: false,
            fail_put_once_conflict: false,
            fail_put_server_error: None,
        });

        let err = run_safe_e2ee_key_rotation_with(&backend)
            .err()
            .ok_or("expected AccountKeyConflict")?;
        assert!(matches!(err, RotationError::AccountKeyConflict(_)));

        // Keychain MUST remain 100% untouched.
        assert_eq!(*backend.activate_calls.borrow(), 0);
        let kr = backend.keyring.borrow();
        assert_eq!(
            kr.active().map(AccountKeypair::public_key_bytes),
            Some(old_kp.public_key_bytes())
        );
        assert!(kr.archived().is_empty());

        // Already-rewrapped project DEKs were rolled back so old_kp still unwraps them!
        let restored = backend
            .project_deks("acme/motor-driver")
            .ok_or("project deks after rollback")?;
        assert_eq!(
            unwrap_project_dek(&old_kp, &restored, "acme/motor-driver", 1)?.as_bytes(),
            dek.as_bytes()
        );
        Ok(())
    }

    #[test]
    fn abort_on_writable_project_server_error_never_updates_account_key_or_keychain() -> Fallible {
        let old_kp = AccountKeypair::generate()?;
        let backend = MockBackend::new(Some(old_kp.clone()), Vec::new(), Some(10));

        let p1 = pref("acme", "board-a")?;
        let dek1 = ProjectDek::generate()?;
        backend.add_project(MockProject {
            project: p1,
            epoch: 1,
            deks: Some(wrap_dek_for_recipients(
                &dek1,
                "acme/board-a",
                1,
                &[DekRecipient {
                    kind: HubRecipientKind::Account,
                    id: "acct-owner".into(),
                    x25519_pub_b64: old_kp.public_key_b64(),
                }],
            )?),
            read_only_on_put: false,
            fail_put_once_conflict: false,
            fail_put_server_error: None,
        });

        let p2 = pref("acme", "board-b")?;
        let dek2 = ProjectDek::generate()?;
        backend.add_project(MockProject {
            project: p2,
            epoch: 1,
            deks: Some(wrap_dek_for_recipients(
                &dek2,
                "acme/board-b",
                1,
                &[DekRecipient {
                    kind: HubRecipientKind::Account,
                    id: "acct-owner".into(),
                    x25519_pub_b64: old_kp.public_key_b64(),
                }],
            )?),
            read_only_on_put: false,
            fail_put_once_conflict: false,
            fail_put_server_error: Some("503 service unavailable".into()),
        });

        let err = run_safe_e2ee_key_rotation_with(&backend)
            .err()
            .ok_or("expected Hub error")?;
        assert!(matches!(err, RotationError::Hub(_)));
        assert!(backend.put_account_keys_calls.borrow().is_empty());
        assert_eq!(*backend.activate_calls.borrow(), 0);

        // board-a rolled back to old_kp cleanly.
        let restored_a = backend.project_deks("acme/board-a").ok_or("board-a")?;
        assert_eq!(
            unwrap_project_dek(&old_kp, &restored_a, "acme/board-a", 1)?.as_bytes(),
            dek1.as_bytes()
        );
        Ok(())
    }

    #[test]
    fn retries_once_after_project_epoch_conflict_and_succeeds() -> Fallible {
        let old_kp = AccountKeypair::generate()?;
        let backend = MockBackend::new(Some(old_kp.clone()), Vec::new(), Some(7));

        let p = pref("acme", "raced-board")?;
        let dek = ProjectDek::generate()?;
        backend.add_project(MockProject {
            project: p,
            epoch: 1,
            deks: Some(wrap_dek_for_recipients(
                &dek,
                "acme/raced-board",
                1,
                &[DekRecipient {
                    kind: HubRecipientKind::Account,
                    id: "acct-owner".into(),
                    x25519_pub_b64: old_kp.public_key_b64(),
                }],
            )?),
            read_only_on_put: false,
            fail_put_once_conflict: true,
            fail_put_server_error: None,
        });

        let outcome = run_safe_e2ee_key_rotation_with(&backend)?;
        assert_eq!(outcome.report.projects_rewrapped.len(), 1);
        assert_eq!(*backend.activate_calls.borrow(), 1);
        Ok(())
    }

    #[test]
    fn sync03_display_recovery_key_and_first_push_error_preservation() -> Fallible {
        let kp = AccountKeypair::generate()?;
        let expected_fp = kp.fingerprint();
        let exported = ExportedRecoveryKey::from_keypair(&kp);

        let modal = load_active_recovery_key_for_display_with("https://hub.sparksmith.io", |_| {
            Ok(Some(exported.clone()))
        })?;
        assert_eq!(modal.fingerprint, expected_fp);
        assert!(modal.hex_key.starts_with("SSK1-"));
        assert!(modal.copied_note.is_none());

        let missing =
            load_active_recovery_key_for_display_with("https://hub.sparksmith.io", |_| Ok(None));
        assert!(missing.is_err());

        let preserved =
            preserve_first_push_recovery_on_error(Some(modal)).ok_or("expected preserved modal")?;
        assert_eq!(preserved.fingerprint, expected_fp);
        assert!(
            preserved
                .copied_note
                .as_deref()
                .is_some_and(|n| n.contains("before the upload failed") && n.contains("Settings"))
        );
        assert!(preserve_first_push_recovery_on_error(None).is_none());
        Ok(())
    }
}
