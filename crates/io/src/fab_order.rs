//! Pure local 1-click PCB fabrication ordering engine (Layer 2 — no HTTP client).
//!
//! Single source of truth shared by Sparksmith Desktop, CLI, and Layer 4 upload
//! clients (`sparksmith-assist`) for:
//! - **Fab Profile Compatibility Gate** ([`check_fab_profile_compatibility`],
//!   [`compute_fab_compatibility`]): non-destructively evaluates a board
//!   against a target fabricator's matching-layer [`RuleProfile`], surfacing
//!   blocking violations and surcharge/tier advisories without mutating the
//!   active document.
//! - **Verified Fabrication ZIP Packaging** ([`build_verified_fab_zip`],
//!   [`build_public_hub_fab_zip`]): strictly gated on
//!   [`sparksmith_core::fabrication::preflight::check`] and
//!   [`sparksmith_core::fabrication::readback::check`] so no archive is ever
//!   emitted if preflight or geometric readback fails.
//! - **AISLER Project ID Persistence** ([`AISLER_PROJECT_ID_METADATA_KEY`],
//!   [`validate_aisler_project_id`], [`get_aisler_project_id`],
//!   [`set_aisler_project_id`], [`clear_aisler_project_id`],
//!   [`read_project_aisler_id`]).
use crate::odb_archive::sha256_hex;
use crate::persistence::{container, folder};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sparksmith_core::completeness;
use sparksmith_core::fabrication::{
    self, FabFile, FabricationOptions, FileGroup, Outputs, ProductionSnapshot, assembly, odb,
    preflight, readback,
};
use sparksmith_core::format::MANIFEST_PATH;
use sparksmith_core::issues::Severity;
use sparksmith_core::layout::CheckSettings;
use sparksmith_core::library::{Drafts, PadKind};
use sparksmith_core::model::{DielectricKind, Layer, Project};
use sparksmith_core::rules::RuleProfile;
use sparksmith_hub_contract::fab_order::{
    FabCompatibilityEntry, FabProviderId, FabProvidersManifest,
};
use sparksmith_hub_contract::limits::{
    MAX_FAB_FAILURE_SUMMARIES, MAX_FAB_ZIP_BYTES, MAX_FINDING_MESSAGE,
};
use sparksmith_hub_contract::publish::Text;
use std::collections::{BTreeMap, BTreeSet};
use std::io::{Cursor, Read, Write};
use std::path::Path;
use zip::write::SimpleFileOptions;
use zip::{CompressionMethod, ZipArchive, ZipWriter};

/// Blocking violation / refusal code when 1-click fab ordering is invoked on a
/// panelized project (until unified panel ordering is implemented).
pub const PANEL_ORDER_UNSUPPORTED_CODE: &str = "fabrication.panel_order_unsupported";
const PANEL_ORDER_UNSUPPORTED_MESSAGE: &str =
    "Panelized projects cannot be ordered via 1-click fab ordering yet.";
const PANEL_ORDER_UNSUPPORTED_DETAIL: &str = "Export panel fabrication files directly (File -> Export fabrication or `sparksmith fab`) and upload them to your fabricator until unified panel ordering is supported.";

fn panel_order_unsupported_error() -> String {
    format!(
        "{PANEL_ORDER_UNSUPPORTED_CODE}: {PANEL_ORDER_UNSUPPORTED_MESSAGE} {PANEL_ORDER_UNSUPPORTED_DETAIL}"
    )
}

/// Extension key inside `sparksmith-project.json`'s `extensions` map used to
/// persist a board's AISLER project ID across revisions (Rev 2, Rev 3, ...).
pub const AISLER_PROJECT_ID_EXTENSION_KEY: &str = "io.sparksmith.fab.aisler_project_id";
/// Alias kept for callers referencing the previous constant name.
pub const AISLER_PROJECT_ID_METADATA_KEY: &str = AISLER_PROJECT_ID_EXTENSION_KEY;

const MIN_AISLER_PROJECT_ID_LEN: usize = 4;
const MAX_AISLER_PROJECT_ID_LEN: usize = 32;

// ---------------------------------------------------------------------------
// 1. Fab Profile Compatibility Gate
// ---------------------------------------------------------------------------

/// Overall compatibility verdict of a board against one fabricator's matching
/// rule profile.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum FabGateStatus {
    /// Board passes the target fabricator's matching-layer profile cleanly.
    Compatible,
    /// Board passes all hard rules, with non-blocking warnings or surcharges.
    CompatibleWithWarnings,
    /// Board violates one or more hard rules or process limits of the fabricator.
    Incompatible,
    /// The fabricator has no matching profile for this board's layer count.
    NoMatchingProfile,
}

/// One blocking compatibility violation preventing 1-click ordering from a
/// fabricator until fixed or switched.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct FabGateViolation {
    pub code: String,
    pub message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

/// One non-blocking compatibility warning (such as a published surcharge tier
/// or unstated fab capability).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct FabGateWarning {
    pub code: String,
    pub message: String,
}

/// Result of evaluating a board against a target fabricator's matching
/// [`RuleProfile`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct FabProfileGateReport {
    pub fabricator_id: String,
    pub layer_count: usize,
    /// Target fabricator's matching-layer `RuleProfile.id`, used by Desktop UI
    /// for 1-click "Switch to <Fab> profile to fix".
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub matched_profile_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub matched_profile_name: Option<String>,
    /// `true` when the project's currently active profile already matches
    /// `matched_profile_id`.
    pub active_profile_matches_fab: bool,
    pub status: FabGateStatus,
    pub violations: Vec<FabGateViolation>,
    pub warnings: Vec<FabGateWarning>,
}

impl FabProfileGateReport {
    /// Whether the board is eligible for 1-click ordering from this fabricator.
    pub fn is_orderable(&self) -> bool {
        matches!(
            self.status,
            FabGateStatus::Compatible | FabGateStatus::CompatibleWithWarnings
        )
    }
}

/// Result of preparing and evaluating a board against a target fabricator's
/// matching-layer [`RuleProfile`].
///
/// Carries both the [`FabProfileGateReport`] and, when the target profile
/// resolved and refilled cleanly, the exact [`ProductionSnapshot`] evaluated
/// by preflight. Pass [`Self::snapshot`] to
/// [`build_verified_fab_zip_from_snapshot`] so preflight, Gerber/drill
/// generation, and geometric read-back all operate on the exact same resolved
/// profile and refilled copper pours.
pub struct PreparedFabOrder<'a> {
    pub report: FabProfileGateReport,
    snapshot: Option<ProductionSnapshot<'a>>,
}

impl<'a> PreparedFabOrder<'a> {
    /// The exact resolved and refilled [`ProductionSnapshot`] that passed the
    /// compatibility gate, or `None` when the board is not orderable.
    pub fn snapshot(&self) -> Option<&ProductionSnapshot<'a>> {
        if self.report.is_orderable() {
            self.snapshot.as_ref()
        } else {
            None
        }
    }
}

/// Prepare and evaluate `project` against `fabricator_id`'s matching-layer
/// profile from `shipped_profiles`.
///
/// Single shared preparation path used by both the compatibility gate and the
/// verified ZIP builder:
/// - Explicitly refuses panelized projects (`fabrication.panel_order_unsupported`)
///   so panel Gerbers can never be combined with single-board assembly files.
/// - Resolves the target profile and refills computed copper pours once via
///   [`ProductionSnapshot::resolve_refilled`], failing cleanly on refill error
///   rather than falling back to stale copper.
/// - Runs full preflight + DRC + process checks on that exact snapshot and
///   retains the snapshot in [`PreparedFabOrder`] for packaging.
pub fn prepare_fab_order<'a>(
    project: &'a Project,
    fabricator_id: &str,
    shipped_profiles: &[RuleProfile],
) -> PreparedFabOrder<'a> {
    let layer_count = project.stackup.copper.len();

    if project.production.panel.is_some() {
        return PreparedFabOrder {
            report: FabProfileGateReport {
                fabricator_id: fabricator_id.to_owned(),
                layer_count,
                matched_profile_id: None,
                matched_profile_name: None,
                active_profile_matches_fab: false,
                status: FabGateStatus::Incompatible,
                violations: vec![FabGateViolation {
                    code: PANEL_ORDER_UNSUPPORTED_CODE.into(),
                    message: PANEL_ORDER_UNSUPPORTED_MESSAGE.into(),
                    detail: Some(PANEL_ORDER_UNSUPPORTED_DETAIL.into()),
                }],
                warnings: Vec::new(),
            },
            snapshot: None,
        };
    }

    let Some(matched) = find_matching_profile(fabricator_id, layer_count, shipped_profiles) else {
        let offered = offered_layer_counts(fabricator_id, shipped_profiles);
        let detail = if offered.is_empty() {
            Some(format!(
                "No shipped capability profiles were found for fabricator '{fabricator_id}'."
            ))
        } else {
            let list: Vec<String> = offered.iter().map(u32::to_string).collect();
            Some(format!(
                "Available layer counts for '{fabricator_id}': {}.",
                list.join(", ")
            ))
        };
        return PreparedFabOrder {
            report: FabProfileGateReport {
                fabricator_id: fabricator_id.to_owned(),
                layer_count,
                matched_profile_id: None,
                matched_profile_name: None,
                active_profile_matches_fab: false,
                status: FabGateStatus::NoMatchingProfile,
                violations: vec![FabGateViolation {
                    code: "fab.no_matching_profile".into(),
                    message: format!(
                        "Fabricator '{fabricator_id}' does not have a matching {layer_count}-layer profile."
                    ),
                    detail,
                }],
                warnings: Vec::new(),
            },
            snapshot: None,
        };
    };

    let active_profile_matches_fab = project
        .rules
        .profile
        .as_ref()
        .is_some_and(|active| active.id == matched.id);

    let mut violations = Vec::new();
    let mut warnings = Vec::new();

    // Substrate check: rigid-flex / flex boards cannot be ordered on rigid-only profiles.
    if is_flex_stackup(project) && !profile_supports_flex(matched) {
        violations.push(FabGateViolation {
            code: "fab.substrate_incompatible".into(),
            message: format!(
                "Board uses a flex or rigid-flex stackup, which '{}' does not support.",
                matched.name
            ),
            detail: Some(
                "Switch to a rigid FR-4 stackup or choose a fabricator profile that supports flex substrates."
                    .into(),
            ),
        });
    }

    // Surface finish check against any finish requirements declared on the profile's options.
    check_surface_finish(project, matched, &mut violations);

    // Fast-pass when the board's active profile is already identical to `matched`:
    // `ProductionSnapshot::resolve_refilled(project, None)` borrows `project` with zero cloning.
    let target_override =
        if active_profile_matches_fab && project.rules.profile.as_ref() == Some(matched) {
            None
        } else {
            Some(matched)
        };

    let resolved_snapshot = match ProductionSnapshot::resolve_refilled(project, target_override) {
        Ok(eval_snapshot) => {
            let resolved_profile = eval_snapshot
                .project()
                .rules
                .profile
                .as_ref()
                .unwrap_or(matched);
            match preflight::check(
                &eval_snapshot,
                &Drafts::default(),
                &CheckSettings::default(),
            ) {
                Ok(report) => {
                    for item in &report.items {
                        if item.blocks() {
                            violations.push(FabGateViolation {
                                code: item.code.clone(),
                                message: item.title.clone(),
                                detail: item.fix.clone(),
                            });
                        } else if item.severity == Severity::Warning || item.not_stated.is_some() {
                            warnings.push(FabGateWarning {
                                code: item.code.clone(),
                                message: item.title.clone(),
                            });
                        }
                    }
                }
                Err(err) => {
                    violations.push(FabGateViolation {
                        code: err.code().to_owned(),
                        message: err.to_string(),
                        detail: None,
                    });
                }
            }
            collect_charge_warnings(
                eval_snapshot.project(),
                resolved_profile,
                layer_count,
                &mut warnings,
            );
            Some(eval_snapshot)
        }
        Err(err) => {
            if err.rule() == Some("fabrication.profile_refused") {
                violations.push(FabGateViolation {
                    code: "fab.profile_refused".into(),
                    message: err.to_string(),
                    detail: Some(format!(
                        "Switch the board to '{}' ({}) to reconcile options and rules.",
                        matched.name, matched.id
                    )),
                });
            } else {
                violations.push(FabGateViolation {
                    code: err.rule().unwrap_or_else(|| err.code()).to_owned(),
                    message: err.to_string(),
                    detail: Some(
                        "Fix or refill copper pours under the target fabricator's profile before ordering."
                            .into(),
                    ),
                });
            }
            None
        }
    };

    let status = if !violations.is_empty() {
        FabGateStatus::Incompatible
    } else if !warnings.is_empty() {
        FabGateStatus::CompatibleWithWarnings
    } else {
        FabGateStatus::Compatible
    };

    let report = FabProfileGateReport {
        fabricator_id: fabricator_id.to_owned(),
        layer_count,
        matched_profile_id: Some(matched.id.clone()),
        matched_profile_name: Some(matched.name.clone()),
        active_profile_matches_fab,
        status,
        violations,
        warnings,
    };

    PreparedFabOrder {
        report,
        snapshot: resolved_snapshot,
    }
}

/// Evaluate whether `project` can be ordered from `fabricator_id` under the
/// matching-layer profile from `shipped_profiles`.
///
/// Non-destructive wrapper around [`prepare_fab_order`].
pub fn check_fab_profile_compatibility(
    project: &Project,
    fabricator_id: &str,
    shipped_profiles: &[RuleProfile],
) -> FabProfileGateReport {
    prepare_fab_order(project, fabricator_id, shipped_profiles).report
}

fn provider_archive_matches_verified_public(
    snapshot: &ProductionSnapshot<'_>,
    provider: FabProviderId,
    public_pkg: &VerifiedFabPackage,
) -> bool {
    // Only a public Gerber+Excellon package (built with zero unverified extra
    // files) can certify a provider whose own generated output matches it.
    if public_pkg.provider != FabProviderId::OshPark {
        return false;
    }
    let Ok(provider_pkg) =
        build_verified_fab_zip_from_snapshot(snapshot, provider, &public_pkg.board_name)
    else {
        return false;
    };
    provider_pkg.file_names == public_pkg.file_names
        && provider_pkg.sha256 == public_pkg.sha256
        && provider_pkg.zip_bytes == public_pkg.zip_bytes
}

/// Evaluate every enabled provider in `manifest` (in canonical order) using
/// [`prepare_fab_order`] and return rich per-provider
/// [`FabCompatibilityEntry`] rows for public, non-E2EE Hub revisions (contract 1.16).
///
/// `verified_public_zip` MUST come from [`build_public_hub_fab_zip`] (whose
/// 5 µm geometric `readback::check` passed). Each entry sets
/// `readback_verified = true` ONLY when the provider is compatible,
/// `verified_public_zip` is `Some(public_pkg)`, AND building and readback-checking
/// that provider's own fab archive from its resolved profile snapshot produces the
/// exact same file set and byte-for-byte contents as `public_pkg` (covering copper,
/// mask, paste, silk, drill, job, and order notes, and rejecting any unverified or
/// divergent provider-specific extra files such as PCBWay BOM/CPL or AISLER ODB++).
pub fn compute_fab_compatibility(
    project: &Project,
    manifest: &FabProvidersManifest,
    shipped_profiles: &[RuleProfile],
    verified_public_zip: Option<&VerifiedFabPackage>,
) -> Vec<FabCompatibilityEntry> {
    manifest
        .providers
        .iter()
        .filter(|provider| provider.enabled)
        .map(|provider| {
            let prepared = prepare_fab_order(project, &provider.fabricator_id, shipped_profiles);
            let compatible = prepared.report.is_orderable();
            let readback_verified = if let (true, Some(public_pkg), Some(snap)) =
                (compatible, verified_public_zip, prepared.snapshot())
            {
                provider_archive_matches_verified_public(snap, provider.id, public_pkg)
            } else {
                false
            };
            let report = prepared.report;
            let profile_id = report.matched_profile_id.unwrap_or_default();
            let profile_name = report.matched_profile_name.unwrap_or_default();
            if compatible {
                FabCompatibilityEntry {
                    provider: provider.fabricator_id.clone(),
                    profile_id,
                    profile_name,
                    compatible: true,
                    readback_verified,
                    failure_count: 0,
                    failure_summaries: Vec::new(),
                }
            } else {
                let failure_count = u32::try_from(report.violations.len())
                    .unwrap_or(u32::MAX)
                    .max(1);
                let failure_summaries = report
                    .violations
                    .iter()
                    .take(MAX_FAB_FAILURE_SUMMARIES)
                    .filter_map(|v| {
                        let sanitized: String = v
                            .message
                            .chars()
                            .map(|c| if c.is_control() { ' ' } else { c })
                            .collect();
                        let trimmed = sanitized.trim();
                        if trimmed.is_empty() {
                            return None;
                        }
                        let bounded: String = trimmed.chars().take(MAX_FINDING_MESSAGE).collect();
                        Text::new(bounded)
                    })
                    .collect();
                FabCompatibilityEntry {
                    provider: provider.fabricator_id.clone(),
                    profile_id,
                    profile_name,
                    compatible: false,
                    readback_verified: false,
                    failure_count,
                    failure_summaries,
                }
            }
        })
        .collect()
}

fn find_matching_profile<'a>(
    fabricator_id: &str,
    layer_count: usize,
    profiles: &'a [RuleProfile],
) -> Option<&'a RuleProfile> {
    let target_layers = u32::try_from(layer_count).ok()?;
    let fab_profiles: Vec<&RuleProfile> = profiles
        .iter()
        .filter(|p| {
            p.fabricator
                .as_deref()
                .is_some_and(|f| f.eq_ignore_ascii_case(fabricator_id))
        })
        .collect();

    // 1. Prefer an explicit layer-count match (narrowest range first, then by id).
    let mut explicit: Vec<&RuleProfile> = fab_profiles
        .iter()
        .copied()
        .filter(|p| {
            p.boards
                .as_ref()
                .is_some_and(|b| b.copper_layers.contains(&target_layers))
        })
        .collect();
    explicit.sort_by(|a, b| {
        let len_a = a
            .boards
            .as_ref()
            .map_or(usize::MAX, |x| x.copper_layers.len());
        let len_b = b
            .boards
            .as_ref()
            .map_or(usize::MAX, |x| x.copper_layers.len());
        len_a.cmp(&len_b).then_with(|| a.id.cmp(&b.id))
    });
    if let Some(best) = explicit.first() {
        return Some(*best);
    }

    // 2. Fallback only if the fabricator ships an unconstrained profile (`boards: None`)
    // and no layer-specific profiles exist for it.
    let has_layer_specific = fab_profiles.iter().any(|p| p.boards.is_some());
    if !has_layer_specific {
        let mut generic: Vec<&RuleProfile> = fab_profiles
            .into_iter()
            .filter(|p| p.boards.is_none())
            .collect();
        generic.sort_by(|a, b| a.id.cmp(&b.id));
        return generic.first().copied();
    }
    None
}

fn offered_layer_counts(fabricator_id: &str, profiles: &[RuleProfile]) -> Vec<u32> {
    let mut counts = BTreeSet::new();
    for p in profiles {
        if p.fabricator
            .as_deref()
            .is_some_and(|f| f.eq_ignore_ascii_case(fabricator_id))
            && let Some(boards) = &p.boards
        {
            counts.extend(boards.copper_layers.iter().copied());
        }
    }
    counts.into_iter().collect()
}

fn is_flex_stackup(project: &Project) -> bool {
    !project.stackup.zones.is_empty()
        || !project.stackup.bend_lines.is_empty()
        || project.stackup.dielectrics.iter().any(|d| {
            matches!(
                d.kind,
                DielectricKind::FlexCore
                    | DielectricKind::Coverlay
                    | DielectricKind::Adhesive
                    | DielectricKind::Stiffener
            )
        })
}

fn profile_supports_flex(profile: &RuleProfile) -> bool {
    let id = profile.id.to_ascii_lowercase();
    let name = profile.name.to_ascii_lowercase();
    id.contains("flex") || name.contains("flex")
}

fn check_surface_finish(
    project: &Project,
    profile: &RuleProfile,
    violations: &mut Vec<FabGateViolation>,
) {
    let finish_id = project.fabrication.pad_finish.id();
    for option in profile.options() {
        // Check the currently chosen choice (or the copper-matching choice when copper option).
        let active_choice = if option.choices.iter().any(|c| c.outer_copper_nm.is_some()) {
            option.choices.iter().find(|c| {
                c.outer_copper_nm
                    .is_some_and(|nm| project.stackup.outer_copper_is(nm.to_um_f64()))
            })
        } else {
            profile
                .chosen()
                .get(&option.id)
                .and_then(|cid| option.choice(cid))
                .or_else(|| option.choice(&option.default))
        };
        if let Some(choice) = active_choice
            && let Some(req) = &choice.requires
            && !req.finishes.is_empty()
            && !req
                .finishes
                .iter()
                .any(|f| f.eq_ignore_ascii_case(finish_id))
        {
            violations.push(FabGateViolation {
                code: "fab.finish_incompatible".into(),
                message: format!(
                    "Surface finish '{}' is not supported by '{}' ({} = {}).",
                    project.fabrication.pad_finish.label(),
                    profile.name,
                    option.name,
                    choice.name
                ),
                detail: Some(format!("Supported finishes: {}.", req.finishes.join(", "))),
            });
        }
    }
}

fn collect_charge_warnings(
    project: &Project,
    profile: &RuleProfile,
    layer_count: usize,
    warnings: &mut Vec<FabGateWarning>,
) {
    let mut seen = BTreeSet::new();
    for charge in &profile.charges {
        let triggered = if charge.when.fill.is_none()
            && charge.when.drill_below_nm.is_none()
            && charge.when.diameter_below_nm.is_none()
            && charge.when.diameter_at_most_nm.is_none()
        {
            !charge.when.copper_layers.is_empty()
                && charge
                    .when
                    .copper_layers
                    .iter()
                    .any(|n| usize::try_from(*n).is_ok_and(|n| n == layer_count))
        } else {
            project.vias.iter().any(|via| {
                charge
                    .when
                    .holds_nm(layer_count, via.fill, via.drill_nm, via.diameter_nm)
            })
        };
        if triggered && seen.insert(charge.text.clone()) {
            let message = if charge.source.is_empty() {
                charge.text.clone()
            } else {
                format!("{} ({})", charge.text, charge.source)
            };
            warnings.push(FabGateWarning {
                code: "fab.surcharge".into(),
                message,
            });
        }
    }
}

// ---------------------------------------------------------------------------
// 2. Verified Fabrication ZIP Packaging
// ---------------------------------------------------------------------------

/// A verified, deterministic fabrication ZIP archive ready for direct upload
/// to a PCB fabricator or attachment to a public Hub release.
#[derive(Clone, Debug, PartialEq)]
pub struct VerifiedFabPackage {
    pub provider: FabProviderId,
    pub board_name: String,
    pub board_width_mm: f64,
    pub board_height_mm: f64,
    pub layer_count: usize,
    pub zip_bytes: Vec<u8>,
    pub sha256: String,
    pub file_names: Vec<String>,
}

/// Errors produced when building a verified fabrication package.
#[derive(Debug, thiserror::Error)]
pub enum FabPackageError {
    #[error("fabrication preflight or export failed: {0}")]
    Export(String),
    #[error("fabrication geometric readback verification failed: {0}")]
    Readback(String),
    #[error("fabrication archive is {actual} bytes, exceeding the {limit}-byte limit")]
    ArchiveTooLarge { actual: usize, limit: usize },
    #[error("failed to encode fabrication ZIP: {0}")]
    Zip(String),
}

/// Build a verified, deterministic provider-specific fabrication ZIP in memory
/// using `project`'s active profile.
///
/// Strictly runs [`preflight::check`], [`fabrication::generate`], and
/// [`readback::check`] before emitting any bytes: if preflight has unwaived
/// blocking errors, the project is panelized, or geometric readback detects
/// any mismatch, returns an error and emits nothing.
///
/// When ordering against a target fabricator profile that differs from the
/// board's active profile, prefer [`prepare_fab_order`] followed by
/// [`build_verified_fab_zip_from_snapshot`] (or
/// [`build_verified_fab_zip_for_profile`]) so the uploaded archive contains the
/// exact resolved profile and refilled copper pours that passed preflight.
///
/// Archive contents by provider:
/// - **AISLER (`FabProviderId::Aisler`):** Gerber X2 + Excellon drill +
///   `odb.zip` (nested deterministic ODB++ archive) + `components.json`
///   matching the AISLER PushForKiCad specification.
/// - **PCBWay (`FabProviderId::PcbWay`):** Gerber X2 + Excellon drill +
///   `PCBWay_bom.csv` + `PCBWay_positions.csv`.
/// - **OSH Park (`FabProviderId::OshPark`):** Gerber X2 + Excellon drill.
pub fn build_verified_fab_zip(
    project: &Project,
    provider: FabProviderId,
    board_name: &str,
) -> std::result::Result<VerifiedFabPackage, FabPackageError> {
    build_verified_fab_zip_for_profile(project, provider, None, board_name)
}

/// Resolve and refill `project` under optional `profile` via
/// [`ProductionSnapshot::resolve_refilled`], then build and verify the
/// provider-specific fabrication ZIP from that exact snapshot.
pub fn build_verified_fab_zip_for_profile(
    project: &Project,
    provider: FabProviderId,
    profile: Option<&RuleProfile>,
    board_name: &str,
) -> std::result::Result<VerifiedFabPackage, FabPackageError> {
    if project.production.panel.is_some() {
        return Err(FabPackageError::Export(panel_order_unsupported_error()));
    }
    let snapshot = ProductionSnapshot::resolve_refilled(project, profile).map_err(|e| {
        let msg = e
            .rule()
            .map_or_else(|| e.to_string(), |rule| format!("{rule}: {e}"));
        FabPackageError::Export(msg)
    })?;
    build_verified_fab_zip_from_snapshot(&snapshot, provider, board_name)
}

/// Build a verified, deterministic provider-specific fabrication ZIP directly
/// from a prepared [`ProductionSnapshot`] (such as one returned by
/// [`prepare_fab_order`]).
pub fn build_verified_fab_zip_from_snapshot(
    snapshot: &ProductionSnapshot<'_>,
    provider: FabProviderId,
    board_name: &str,
) -> std::result::Result<VerifiedFabPackage, FabPackageError> {
    build_verified_fab_zip_from_snapshot_inner(snapshot, provider, board_name, None)
}

/// Build a verified, deterministic public Gerber X2 + Excellon ZIP
/// (`<= MAX_FAB_ZIP_BYTES`) suitable for public non-E2EE Hub
/// `ProjectUpload.fab_zip` (compatible with AISLER `url=` import, OSH Park
/// `url=` import, and Download Verified Fab ZIP for JLCPCB/Eurocircuits/PCBWay).
pub fn build_public_hub_fab_zip(
    project: &Project,
    board_name: &str,
) -> std::result::Result<VerifiedFabPackage, FabPackageError> {
    build_verified_fab_zip_for_profile(project, FabProviderId::OshPark, None, board_name)
}

type FaultInjector<'a> = &'a mut dyn FnMut(&mut Vec<FabFile>);

#[cfg(test)]
fn build_verified_fab_zip_inner(
    project: &Project,
    provider: FabProviderId,
    board_name: &str,
    fault_injector: Option<FaultInjector<'_>>,
) -> std::result::Result<VerifiedFabPackage, FabPackageError> {
    if project.production.panel.is_some() {
        return Err(FabPackageError::Export(panel_order_unsupported_error()));
    }
    let snapshot = ProductionSnapshot::resolve_refilled(project, None)
        .map_err(|e| FabPackageError::Export(e.to_string()))?;
    build_verified_fab_zip_from_snapshot_inner(&snapshot, provider, board_name, fault_injector)
}

fn build_verified_fab_zip_from_snapshot_inner(
    snapshot: &ProductionSnapshot<'_>,
    provider: FabProviderId,
    board_name: &str,
    mut fault_injector: Option<FaultInjector<'_>>,
) -> std::result::Result<VerifiedFabPackage, FabPackageError> {
    if snapshot.project().production.panel.is_some() {
        return Err(FabPackageError::Export(panel_order_unsupported_error()));
    }
    let checks = CheckSettings::default();
    let report = preflight::check(snapshot, &Drafts::default(), &checks)
        .map_err(|e| FabPackageError::Export(e.to_string()))?;
    if !report.ready() {
        return Err(FabPackageError::Export(format!(
            "fabrication.blocked: {} unwaived blocking error{} in production check; fix or waive before ordering",
            report.blocking,
            if report.blocking == 1 { "" } else { "s" }
        )));
    }

    let stem = sanitize_stem(board_name, &snapshot.project().name);
    let options = FabricationOptions {
        base_name: Some(stem.clone()),
        creation_date: None,
        placement: Default::default(),
        outputs: Outputs {
            gerber: true,
            drill: true,
            assembly: false,
            drawings: false,
            odb: false,
            ipc2581: false,
        },
    };

    let mut set = fabrication::generate(snapshot, &options, &checks)
        .map_err(|e| FabPackageError::Export(e.to_string()))?;

    if let Some(inject) = fault_injector.as_mut() {
        inject(&mut set.files);
    }

    // Mandatory geometric readback verification — NEVER emit a ZIP if readback fails.
    let written: Vec<(String, Vec<u8>)> = set
        .files
        .iter()
        .map(|f| (f.name.clone(), f.bytes.clone()))
        .collect();
    let found = readback::check(
        &readback::Set {
            snapshot,
            options: &options,
            identity: &set.identity,
            drawing: None,
        },
        &written,
        &mut |_| true,
    )
    .map_err(|e| FabPackageError::Readback(e.to_string()))?;
    if !found.is_empty() {
        return Err(FabPackageError::Readback(
            readback::refusal(&found).to_string(),
        ));
    }

    let mut entries: BTreeMap<String, Vec<u8>> = BTreeMap::new();
    for file in &set.files {
        if matches!(
            file.group,
            FileGroup::Gerber | FileGroup::Drill | FileGroup::Job | FileGroup::Order
        ) {
            entries.insert(file.name.clone(), file.bytes.clone());
        }
    }

    match provider {
        FabProviderId::Aisler => {
            let odb_tree = odb::build_tree(snapshot.project(), &set.identity, &options, &stem)
                .map_err(|e| FabPackageError::Export(e.to_string()))?;
            let odb_zip = pack_deterministic_zip(&odb_tree.files)?;
            entries.insert("odb.zip".to_owned(), odb_zip);

            let components_json = build_aisler_components_json(snapshot.project(), &options)?;
            entries.insert("components.json".to_owned(), components_json);
        }
        FabProviderId::PcbWay => {
            let bom = assembly::bom_csv(snapshot.project())
                .map_err(|e| FabPackageError::Export(e.to_string()))?;
            let rows = assembly::rows(snapshot.project(), &options.placement)
                .map_err(|e| FabPackageError::Export(e.to_string()))?;
            let positions = assembly::placement_csv(&rows);
            entries.insert("PCBWay_bom.csv".to_owned(), bom.into_bytes());
            entries.insert("PCBWay_positions.csv".to_owned(), positions.into_bytes());
        }
        FabProviderId::OshPark => {}
    }

    let file_names: Vec<String> = entries.keys().cloned().collect();
    let zip_bytes = pack_deterministic_zip(&entries)?;
    if zip_bytes.len() > MAX_FAB_ZIP_BYTES {
        return Err(FabPackageError::ArchiveTooLarge {
            actual: zip_bytes.len(),
            limit: MAX_FAB_ZIP_BYTES,
        });
    }

    let sha256 = sha256_hex(&zip_bytes);
    let bounds = snapshot.project().board().bounds();
    let size = bounds.size();
    let resolved_name = if board_name.trim().is_empty() {
        snapshot.project().name.clone()
    } else {
        board_name.trim().to_owned()
    };

    Ok(VerifiedFabPackage {
        provider,
        board_name: resolved_name,
        board_width_mm: size[0],
        board_height_mm: size[1],
        layer_count: snapshot.project().stackup.copper.len(),
        zip_bytes,
        sha256,
        file_names,
    })
}

fn sanitize_stem(board_name: &str, project_name: &str) -> String {
    let trimmed = board_name.trim();
    let raw = if trimmed.is_empty() {
        project_name.trim()
    } else {
        trimmed
    };
    let mut stem: String = raw
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .take(64)
        .collect();
    while stem.ends_with('_') && stem.len() > 1 {
        stem.pop();
    }
    if stem.is_empty() || stem.chars().all(|c| c == '_') {
        "board".to_owned()
    } else {
        stem
    }
}

fn pack_deterministic_zip(
    entries: &BTreeMap<String, Vec<u8>>,
) -> std::result::Result<Vec<u8>, FabPackageError> {
    let mut cursor = Cursor::new(Vec::new());
    {
        let mut zip = ZipWriter::new(&mut cursor);
        let opts = SimpleFileOptions::default()
            .compression_method(CompressionMethod::Deflated)
            .last_modified_time(zip::DateTime::default())
            .unix_permissions(0o644)
            .system(zip::System::Unix);
        for (name, bytes) in entries {
            zip.start_file(name, opts)
                .map_err(|e| FabPackageError::Zip(e.to_string()))?;
            zip.write_all(bytes)
                .map_err(|e| FabPackageError::Zip(e.to_string()))?;
        }
        zip.finish()
            .map_err(|e| FabPackageError::Zip(e.to_string()))?;
    }
    Ok(cursor.into_inner())
}

/// AISLER `components.json` entry matching `AislerHQ/PushForKiCad`.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
struct AislerComponent {
    pos_x: f64,
    pos_y: f64,
    rotation: f64,
    side: &'static str,
    designator: String,
    mpn: String,
    pack: String,
    value: String,
    mount_type: &'static str,
    place: bool,
}

fn build_aisler_components_json(
    project: &Project,
    options: &FabricationOptions,
) -> std::result::Result<Vec<u8>, FabPackageError> {
    let rows = assembly::rows(project, &options.placement)
        .map_err(|e| FabPackageError::Export(e.to_string()))?;
    let mut rows_by_instance: BTreeMap<sparksmith_core::Id, assembly::PlacementRow> =
        BTreeMap::new();
    for row in rows {
        rows_by_instance.insert(row.instance, row);
    }

    let mut placements: Vec<_> = project.placements.iter().collect();
    placements.sort_by(|a, b| {
        let da = project
            .instance(a.instance)
            .map_or("", |i| i.designator.as_str());
        let db = project
            .instance(b.instance)
            .map_or("", |i| i.designator.as_str());
        sparksmith_core::instances::designator_key(da)
            .cmp(&sparksmith_core::instances::designator_key(db))
            .then_with(|| a.instance.cmp(&b.instance))
    });

    let mut out = Vec::with_capacity(placements.len());
    for placement in placements {
        let Some(instance) = project.instance(placement.instance) else {
            continue;
        };
        let decision = completeness::assembly(project, instance);
        let (pos_x, pos_y, rotation, side, value, pack) =
            if let Some(row) = rows_by_instance.get(&instance.id) {
                (
                    round_4(row.x),
                    round_4(row.y),
                    round_3(row.rotation_deg),
                    match row.side {
                        Layer::Top => "top",
                        Layer::Bottom => "bottom",
                    },
                    row.value.clone(),
                    row.package.clone(),
                )
            } else {
                let pos = placement.position_mm();
                let value = assembly::instance_value(project, instance, &decision)
                    .map_err(|e| FabPackageError::Export(e.to_string()))?;
                let pack = assembly::package_name(project, instance).unwrap_or_default();
                (
                    round_4(pos[0]),
                    round_4(pos[1]),
                    round_3(placement.rotation_deg().rem_euclid(360.0)),
                    match placement.layer {
                        Layer::Top => "top",
                        Layer::Bottom => "bottom",
                    },
                    value,
                    pack,
                )
            };

        let mount_type = infer_mount_type(&decision);
        out.push(AislerComponent {
            pos_x,
            pos_y,
            rotation,
            side,
            designator: instance.designator.clone(),
            mpn: decision.purchase.mpn.clone().unwrap_or_default(),
            pack,
            value,
            mount_type,
            place: decision.placement && decision.populated(),
        });
    }

    let mut json = serde_json::to_vec_pretty(&out)
        .map_err(|e| FabPackageError::Export(format!("components.json: {e}")))?;
    json.push(b'\n');
    Ok(json)
}

fn infer_mount_type(decision: &completeness::Assembly<'_>) -> &'static str {
    let Some(physical) = &decision.fitted.physical else {
        return "other";
    };
    let mut has_tht = false;
    let mut has_smd = false;
    for pad in &physical.footprint.definition.pads {
        if pad.kind.through_hole() {
            has_tht = true;
        } else if pad.kind == PadKind::Smd {
            has_smd = true;
        }
    }
    if has_tht {
        "tht"
    } else if has_smd {
        "smd"
    } else {
        "other"
    }
}

#[allow(dead_code)]
fn round_4(v: f64) -> f64 {
    let r = (v * 10_000.0).round() / 10_000.0;
    if r == 0.0 { 0.0 } else { r }
}

#[allow(dead_code)]
fn round_3(v: f64) -> f64 {
    let r = (v * 1_000.0).round() / 1_000.0;
    if r == 0.0 { 0.0 } else { r }
}

// ---------------------------------------------------------------------------
// 3. AISLER Project ID Persistence Helper
// ---------------------------------------------------------------------------

/// Validate an AISLER `project_id` (4..=32 ASCII alphanumeric, `-`, or `_`
/// characters, matching `sparksmith_hub_contract::fab_order`).
pub fn validate_aisler_project_id(project_id: &str) -> std::result::Result<(), String> {
    if !(MIN_AISLER_PROJECT_ID_LEN..=MAX_AISLER_PROJECT_ID_LEN).contains(&project_id.len()) {
        return Err(format!(
            "AISLER project_id must be {MIN_AISLER_PROJECT_ID_LEN}..={MAX_AISLER_PROJECT_ID_LEN} characters"
        ));
    }
    if !project_id
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    {
        return Err("AISLER project_id may only contain ASCII alphanumeric, '-', or '_'".into());
    }
    Ok(())
}

/// Read a validated AISLER `project_id` from a `ProjectManifest.metadata` map.
pub fn get_aisler_project_id(metadata: &BTreeMap<String, Value>) -> Option<String> {
    let raw = metadata.get(AISLER_PROJECT_ID_METADATA_KEY)?.as_str()?;
    validate_aisler_project_id(raw).ok()?;
    Some(raw.to_owned())
}

/// Validate and store an AISLER `project_id` into a `ProjectManifest.metadata` map.
pub fn set_aisler_project_id(
    metadata: &mut BTreeMap<String, Value>,
    project_id: &str,
) -> std::result::Result<(), String> {
    validate_aisler_project_id(project_id)?;
    metadata.insert(
        AISLER_PROJECT_ID_METADATA_KEY.to_owned(),
        Value::String(project_id.to_owned()),
    );
    Ok(())
}

/// Remove any saved AISLER `project_id` from a `ProjectManifest.metadata` map,
/// returning the previous value if it was a valid string.
pub fn clear_aisler_project_id(metadata: &mut BTreeMap<String, Value>) -> Option<String> {
    let prev = metadata.remove(AISLER_PROJECT_ID_METADATA_KEY)?;
    prev.as_str().map(str::to_owned)
}

/// Read the saved AISLER `project_id` (if any) directly from a `.sparksmith`
/// ZIP container or folder project's `sparksmith-project.json` `extensions` map.
pub fn read_project_aisler_id(path: &Path) -> crate::Result<Option<String>> {
    crate::persistence::check_project_path(path)?;
    let manifest_bytes = if folder::is_folder(path) {
        std::fs::read(path.join(MANIFEST_PATH))?
    } else {
        let mut archive = ZipArchive::new(std::fs::File::open(path)?)
            .map_err(|e| crate::Error::Invalid(format!("container.malformed: {e}")))?;
        let entry = archive
            .by_name(MANIFEST_PATH)
            .map_err(|e| crate::Error::Invalid(format!("container.entry: {e}")))?;
        let mut buf = Vec::new();
        entry
            .take(sparksmith_core::format::files::MAX_DOCUMENT_BYTES as u64 + 1)
            .read_to_end(&mut buf)?;
        buf
    };
    let manifest: Value = serde_json::from_slice(&manifest_bytes)?;
    let Some(ext_obj) = manifest.get("extensions").and_then(Value::as_object) else {
        return Ok(None);
    };
    let map: BTreeMap<String, Value> = ext_obj
        .iter()
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect();
    let _ = container::asset_name;
    Ok(get_aisler_project_id(&map))
}

#[cfg(test)]
mod tests {
    use super::*;
    use sparksmith_core::Engine;
    use sparksmith_core::model::CopperLayer;
    use sparksmith_core::rules::drills::{Charge, ChargeWhen};
    use sparksmith_core::rules::{
        BoardSetting, FabChoice, FabOption, ProfileBoards, RuleEntry, RuleKey, RuleValue, fixtures,
    };
    use sparksmith_core::units::{Nm, PointNm};
    use sparksmith_hub_contract::fab_order::FabProviderConfig;

    type Fallible<T = ()> = std::result::Result<T, Box<dyn std::error::Error>>;

    fn showcase_project() -> Fallible<Project> {
        let mut engine = Engine::showcase()?;
        engine.refill_stale()?;
        Ok(engine.project().clone())
    }

    fn make_fab_profile(
        id: &str,
        name: &str,
        fabricator: &str,
        layers: Vec<u32>,
    ) -> Fallible<RuleProfile> {
        let mut p = fixtures::prototype()?;
        p.id = id.into();
        p.name = name.into();
        p.fabricator = Some(fabricator.into());
        p.boards = Some(ProfileBoards {
            copper_layers: layers,
            source: "Test fixture.".into(),
        });
        Ok(p)
    }

    #[test]
    fn compatibility_gate_passes_matching_profile_and_fast_passes_when_active() -> Fallible {
        // 1. Clean empty board with matching 2-layer profile -> strictly Compatible (zero warnings).
        let mut clean = Engine::default().project().clone();
        let clean_layers = clean.stackup.copper.len();
        let clean_aisler = make_fab_profile(
            "aisler-2-layer",
            "AISLER 2-layer",
            "aisler",
            vec![clean_layers as u32],
        )?;
        let clean_report =
            check_fab_profile_compatibility(&clean, "aisler", std::slice::from_ref(&clean_aisler));
        assert_eq!(
            clean_report.status,
            FabGateStatus::Compatible,
            "{clean_report:#?}"
        );
        assert!(clean_report.is_orderable());
        assert_eq!(
            clean_report.matched_profile_id.as_deref(),
            Some("aisler-2-layer")
        );
        assert_eq!(
            clean_report.matched_profile_name.as_deref(),
            Some("AISLER 2-layer")
        );
        assert!(!clean_report.active_profile_matches_fab);
        assert!(clean_report.violations.is_empty());

        // Fast-pass when active profile already matches target fab.
        clean.rules.profile = Some(clean_aisler.clone());
        let active_report = check_fab_profile_compatibility(&clean, "aisler", &[clean_aisler]);
        assert!(active_report.active_profile_matches_fab);
        assert_eq!(
            active_report.status,
            FabGateStatus::Compatible,
            "{active_report:#?}"
        );

        // 2. Populated 4-layer showcase board switches non-destructively to AISLER 4-layer,
        // refills pours in memory, and is orderable (with non-blocking purchasing warnings).
        let showcase = showcase_project()?;
        let sc_layers = showcase.stackup.copper.len();
        let aisler_4 = make_fab_profile(
            "aisler-4-layer",
            "AISLER 4-layer",
            "aisler",
            vec![sc_layers as u32],
        )?;
        let sc_report = check_fab_profile_compatibility(&showcase, "aisler", &[aisler_4]);
        assert!(sc_report.is_orderable(), "{sc_report:#?}");
        assert!(sc_report.violations.is_empty());
        Ok(())
    }

    #[test]
    fn compatibility_gate_reports_no_matching_profile_for_layer_count() -> Fallible {
        let project = showcase_project()?;
        // Showcase is 4-layer; offering only a 6-layer profile yields NoMatchingProfile.
        let six_layer =
            make_fab_profile("oshpark-6-layer", "OSH Park 6-layer", "oshpark", vec![6])?;
        let report = check_fab_profile_compatibility(&project, "oshpark", &[six_layer]);
        assert_eq!(report.status, FabGateStatus::NoMatchingProfile);
        assert!(!report.is_orderable());
        assert_eq!(report.matched_profile_id, None);
        assert_eq!(report.violations.len(), 1);
        assert_eq!(report.violations[0].code, "fab.no_matching_profile");
        Ok(())
    }

    #[test]
    fn compatibility_gate_reports_incompatible_on_drc_violation() -> Fallible {
        let project = showcase_project()?;
        let layer_count = project.stackup.copper.len();
        let mut strict = make_fab_profile(
            "pcbway-4-layer",
            "PCBWay 4-layer strict",
            "pcbway",
            vec![layer_count as u32],
        )?;
        // Raise TrackWidthDefault first so TrackWidthMin stays <= TrackWidthDefault.
        strict.set(
            RuleKey::TrackWidthDefault,
            RuleEntry::value(
                RuleValue::Length(Nm::from_mm_f64_rounded(2.5)?),
                "Test strict default track width.",
            ),
        )?;
        strict.set(
            RuleKey::TrackWidthMin,
            RuleEntry::value(
                RuleValue::Length(Nm::from_mm_f64_rounded(2.0)?),
                "Test strict track width.",
            ),
        )?;
        let report = check_fab_profile_compatibility(&project, "pcbway", &[strict]);
        assert_eq!(report.status, FabGateStatus::Incompatible, "{report:#?}");
        assert!(!report.is_orderable());
        assert_eq!(report.matched_profile_id.as_deref(), Some("pcbway-4-layer"));
        assert!(!report.violations.is_empty());
        Ok(())
    }

    #[test]
    fn compatibility_gate_surfaces_surcharge_warnings_while_remaining_orderable() -> Fallible {
        let mut project = showcase_project()?;
        let layer_count = project.stackup.copper.len();
        // Ensure a via exists that triggers the surcharge condition.
        if project.vias.is_empty() {
            let net = project.nets[0].id;
            let id = project.allocate()?;
            project.vias.push(sparksmith_core::Via {
                id,
                net,
                position: PointNm::from_mm_f64_rounded([10.0, 10.0])?,
                drill_nm: Nm::from_mm_f64_rounded(0.2)?,
                diameter_nm: Nm::from_mm_f64_rounded(0.45)?,
                span: Default::default(),
                tenting: Default::default(),
                fill: Default::default(),
                backdrill: None,
                locked: false,
            });
        }
        let mut profile = make_fab_profile(
            "aisler-2-layer",
            "AISLER 2-layer",
            "aisler",
            vec![layer_count as u32],
        )?;
        profile.charges.push(Charge {
            when: ChargeWhen {
                copper_layers: vec![layer_count as u32],
                drill_below_nm: Some(Nm::from_mm_f64_rounded(1.0)?),
                ..Default::default()
            },
            text: "Small drill surcharge tier applies.".into(),
            source: "AISLER pricing table".into(),
        });
        let report = check_fab_profile_compatibility(&project, "aisler", &[profile]);
        assert_eq!(
            report.status,
            FabGateStatus::CompatibleWithWarnings,
            "{report:#?}"
        );
        assert!(report.is_orderable());
        assert!(report.warnings.iter().any(|w| w.code == "fab.surcharge"));
        Ok(())
    }

    #[test]
    fn compatibility_gate_rejects_flex_stackup_and_incompatible_finish() -> Fallible {
        let mut flex_project = showcase_project()?;
        let layer_count = flex_project.stackup.copper.len();
        if let Some(d) = flex_project.stackup.dielectrics.first_mut() {
            d.kind = DielectricKind::FlexCore;
        }
        let rigid = make_fab_profile(
            "oshpark-2-layer",
            "OSH Park 2-layer",
            "oshpark",
            vec![layer_count as u32],
        )?;
        let report = check_fab_profile_compatibility(&flex_project, "oshpark", &[rigid]);
        assert_eq!(report.status, FabGateStatus::Incompatible);
        assert!(
            report
                .violations
                .iter()
                .any(|v| v.code == "fab.substrate_incompatible")
        );

        // Surface finish incompatibility check via ChoiceRequires::finishes.
        let mut finish_project = showcase_project()?;
        finish_project.fabrication.pad_finish = sparksmith_core::model::PadFinish::Hasl;
        let base = make_fab_profile(
            "oshpark-enig",
            "OSH Park ENIG-only",
            "oshpark",
            vec![layer_count as u32],
        )?;
        let opt = FabOption {
            id: "finish_tier".into(),
            name: "Finish".into(),
            default: "enig_only".into(),
            choices: vec![FabChoice {
                id: "enig_only".into(),
                name: "ENIG".into(),
                outer_copper_nm: None,
                mask_colours: Vec::new(),
                requires: Some(sparksmith_core::rules::profile::ChoiceRequires {
                    board_thickness_max_nm: None,
                    finishes: vec!["enig".into()],
                }),
            }],
            source: "Test fixture.".into(),
            follows: None,
        };
        let _ = BoardSetting::MaskColour;
        let with_finish_req = base.with_options(vec![opt], BTreeMap::new())?;
        let report =
            check_fab_profile_compatibility(&finish_project, "oshpark", &[with_finish_req]);
        assert_eq!(report.status, FabGateStatus::Incompatible);
        assert!(
            report
                .violations
                .iter()
                .any(|v| v.code == "fab.finish_incompatible"),
            "{report:#?}"
        );
        Ok(())
    }

    #[test]
    fn compute_fab_compatibility_emits_rich_entries_and_readback_flag() -> Fallible {
        let project = showcase_project()?;
        let layer_count = project.stackup.copper.len() as u32;
        let public_pkg = build_public_hub_fab_zip(&project, "Demo Board")?;
        let aisler = make_fab_profile(
            "aisler-2-layer",
            "AISLER 2-layer",
            "aisler",
            vec![layer_count],
        )?;
        let oshpark = make_fab_profile(
            "oshpark-2-layer",
            "OSH Park 2-layer",
            "oshpark",
            vec![layer_count],
        )?;
        // PCBWay only has a 6-layer profile -> NoMatchingProfile for this board.
        let pcbway_6 = make_fab_profile("pcbway-6-layer", "PCBWay 6-layer", "pcbway", vec![6])?;

        let manifest = FabProvidersManifest::builtin_defaults();
        let entries = compute_fab_compatibility(
            &project,
            &manifest,
            &[aisler, pcbway_6, oshpark],
            Some(&public_pkg),
        );
        sparksmith_hub_contract::fab_order::check_fab_compatibility_list(&entries)?;
        assert_eq!(entries.len(), 3);
        // AISLER is rule-compatible, but its provider archive (ODB++/components.json)
        // does not match the Gerber-only public Hub ZIP -> readback_verified MUST be false.
        assert_eq!(entries[0].provider, "aisler");
        assert!(entries[0].compatible);
        assert!(!entries[0].readback_verified);
        assert_eq!(entries[0].profile_id, "aisler-2-layer");
        assert_eq!(entries[0].profile_name, "AISLER 2-layer");
        assert_eq!(entries[0].failure_count, 0);
        assert!(entries[0].failure_summaries.is_empty());

        assert_eq!(entries[1].provider, "pcbway");
        assert!(!entries[1].compatible);
        assert!(!entries[1].readback_verified);
        assert!(entries[1].profile_id.is_empty());
        assert!(entries[1].profile_name.is_empty());
        assert!(entries[1].failure_count >= 1);
        assert!(!entries[1].failure_summaries.is_empty());

        // OSH Park has zero extra unverified files and identical Gerber/drill/job
        // output to `public_pkg` -> readback_verified MUST be true.
        assert_eq!(entries[2].provider, "oshpark");
        assert!(entries[2].compatible);
        assert!(entries[2].readback_verified);

        // When 5 µm readback failed/was not verified (`None`), compatible entries MUST have readback_verified == false.
        let aisler_no_rb = make_fab_profile(
            "aisler-2-layer",
            "AISLER 2-layer",
            "aisler",
            vec![layer_count],
        )?;
        let oshpark_no_rb = make_fab_profile(
            "oshpark-2-layer",
            "OSH Park 2-layer",
            "oshpark",
            vec![layer_count],
        )?;
        let entries_no_rb =
            compute_fab_compatibility(&project, &manifest, &[aisler_no_rb, oshpark_no_rb], None);
        sparksmith_hub_contract::fab_order::check_fab_compatibility_list(&entries_no_rb)?;
        assert!(entries_no_rb[0].compatible);
        assert!(!entries_no_rb[0].readback_verified);
        assert!(entries_no_rb[2].compatible);
        assert!(!entries_no_rb[2].readback_verified);

        // Disabled provider is excluded even when profile matches.
        let mut disabled_manifest = manifest;
        if let Some(cfg) = disabled_manifest
            .providers
            .iter_mut()
            .find(|p: &&mut FabProviderConfig| p.id == FabProviderId::Aisler)
        {
            cfg.enabled = false;
        }
        let aisler2 = make_fab_profile(
            "aisler-2-layer",
            "AISLER 2-layer",
            "aisler",
            vec![layer_count],
        )?;
        let oshpark2 = make_fab_profile(
            "oshpark-2-layer",
            "OSH Park 2-layer",
            "oshpark",
            vec![layer_count],
        )?;
        let entries2 = compute_fab_compatibility(
            &project,
            &disabled_manifest,
            &[aisler2, oshpark2],
            Some(&public_pkg),
        );
        sparksmith_hub_contract::fab_order::check_fab_compatibility_list(&entries2)?;
        assert_eq!(entries2.len(), 2);
        assert_eq!(entries2[0].provider, "pcbway");
        assert!(!entries2[0].compatible);
        assert_eq!(entries2[1].provider, "oshpark");
        assert!(entries2[1].compatible);
        assert!(entries2[1].readback_verified);
        Ok(())
    }

    #[test]
    fn compute_fab_compatibility_rejects_divergent_mask_and_extra_provider_files() -> Fallible {
        let project = showcase_project()?;
        let layer_count = project.stackup.copper.len() as u32;
        let public_pkg = build_public_hub_fab_zip(&project, "Demo Board")?;
        let manifest = FabProvidersManifest::builtin_defaults();

        // 1. All three providers share identical rules with `project`, yet ONLY
        //    OSH Park's archive matches `public_pkg` (PCBWay adds unverified
        //    PCBWay_bom.csv + PCBWay_positions.csv; AISLER requires ODB++).
        let aisler_same = make_fab_profile("aisler-same", "AISLER", "aisler", vec![layer_count])?;
        let pcbway_same = make_fab_profile("pcbway-same", "PCBWay", "pcbway", vec![layer_count])?;
        let oshpark_same =
            make_fab_profile("oshpark-same", "OSH Park", "oshpark", vec![layer_count])?;
        let entries = compute_fab_compatibility(
            &project,
            &manifest,
            &[aisler_same, pcbway_same.clone(), oshpark_same],
            Some(&public_pkg),
        );
        sparksmith_hub_contract::fab_order::check_fab_compatibility_list(&entries)?;
        let by_provider = |id: &str| {
            entries
                .iter()
                .find(|e| e.provider == id)
                .ok_or_else(|| format!("missing entry for {id}"))
        };
        assert!(by_provider("aisler")?.compatible);
        assert!(
            !by_provider("aisler")?.readback_verified,
            "AISLER must not be marked readback_verified against Gerber-only public ZIP"
        );
        assert!(by_provider("pcbway")?.compatible);
        assert!(
            !by_provider("pcbway")?.readback_verified,
            "PCBWay must not be marked readback_verified because its archive adds extra BOM/CPL files"
        );
        assert!(by_provider("oshpark")?.compatible);
        assert!(
            by_provider("oshpark")?.readback_verified,
            "OSH Park matches the verified public ZIP byte-for-byte"
        );

        // 2. Divergent non-copper profile rule (solder mask expansion 0 mm vs
        //    prototype's 0.05 mm): copper fills are identical, preflight passes,
        //    yet solder mask Gerbers differ -> readback_verified MUST be false.
        let mut oshpark_diff_mask = make_fab_profile(
            "oshpark-zero-mask",
            "OSH Park Zero Mask Expansion",
            "oshpark",
            vec![layer_count],
        )?;
        oshpark_diff_mask.set(
            RuleKey::MaskExpansion,
            RuleEntry::value(RuleValue::Length(Nm::ZERO), "Test zero mask expansion."),
        )?;
        let entries_diff_mask = compute_fab_compatibility(
            &project,
            &manifest,
            std::slice::from_ref(&oshpark_diff_mask),
            Some(&public_pkg),
        );
        let osh_mask = entries_diff_mask
            .iter()
            .find(|e| e.provider == "oshpark")
            .ok_or("missing oshpark entry")?;
        assert!(osh_mask.compatible, "{osh_mask:#?}");
        assert!(
            !osh_mask.readback_verified,
            "divergent solder mask expansion must NOT be marked readback_verified"
        );

        // 3. Passing a provider archive containing unverified extra files
        //    (PCBWay BOM/CPL) cannot certify readback_verified for anyone.
        let pcbway_pkg = build_verified_fab_zip(&project, FabProviderId::PcbWay, "Demo Board")?;
        let entries_unverified_pkg = compute_fab_compatibility(
            &project,
            &manifest,
            std::slice::from_ref(&pcbway_same),
            Some(&pcbway_pkg),
        );
        assert!(
            entries_unverified_pkg.iter().all(|e| !e.readback_verified),
            "archive with unverified extra BOM/CPL files must never set readback_verified"
        );
        Ok(())
    }

    fn zip_entry_names(bytes: &[u8]) -> Fallible<Vec<String>> {
        let mut archive = ZipArchive::new(Cursor::new(bytes))?;
        let mut names = Vec::with_capacity(archive.len());
        for i in 0..archive.len() {
            names.push(archive.by_index(i)?.name()?.into_owned());
        }
        Ok(names)
    }

    fn zip_entry_bytes(bytes: &[u8], name: &str) -> Fallible<Vec<u8>> {
        let mut archive = ZipArchive::new(Cursor::new(bytes))?;
        let mut entry = archive.by_name(name)?;
        let mut buf = Vec::new();
        entry.read_to_end(&mut buf)?;
        Ok(buf)
    }

    #[test]
    fn verified_fab_zips_pack_provider_specific_files_and_are_deterministic() -> Fallible {
        let project = showcase_project()?;

        // 1. AISLER: Gerber X2 + Excellon + odb.zip + components.json
        let aisler_1 = build_verified_fab_zip(&project, FabProviderId::Aisler, "Demo Board")?;
        let aisler_2 = build_verified_fab_zip(&project, FabProviderId::Aisler, "Demo Board")?;
        assert_eq!(aisler_1.sha256, aisler_2.sha256);
        assert_eq!(aisler_1.zip_bytes, aisler_2.zip_bytes);
        assert_eq!(aisler_1.provider, FabProviderId::Aisler);
        assert_eq!(aisler_1.layer_count, project.stackup.copper.len());
        assert!(aisler_1.board_width_mm > 0.0 && aisler_1.board_height_mm > 0.0);
        let aisler_names = zip_entry_names(&aisler_1.zip_bytes)?;
        assert_eq!(aisler_names, aisler_1.file_names);
        assert!(aisler_names.iter().any(|n| n.ends_with(".gbr")));
        assert!(aisler_names.iter().any(|n| n.ends_with(".drl")));
        assert!(aisler_names.contains(&"odb.zip".to_owned()));
        assert!(aisler_names.contains(&"components.json".to_owned()));

        // Nested odb.zip is itself a valid ZIP containing ODB++ files.
        let odb_bytes = zip_entry_bytes(&aisler_1.zip_bytes, "odb.zip")?;
        let odb_names = zip_entry_names(&odb_bytes)?;
        assert!(odb_names.iter().any(|n| n.ends_with("/misc/info")));
        assert!(odb_names.iter().any(|n| n.ends_with("/matrix/matrix")));

        // components.json matches AISLER schema fields.
        let comp_bytes = zip_entry_bytes(&aisler_1.zip_bytes, "components.json")?;
        let comps: Vec<Value> = serde_json::from_slice(&comp_bytes)?;
        assert!(!comps.is_empty());
        let first = &comps[0];
        for key in [
            "pos_x",
            "pos_y",
            "rotation",
            "side",
            "designator",
            "mpn",
            "pack",
            "value",
            "mount_type",
            "place",
        ] {
            assert!(first.get(key).is_some(), "missing {key} in {first}");
        }

        // 2. PCBWay: Gerber X2 + Excellon + PCBWay_bom.csv + PCBWay_positions.csv
        let pcbway = build_verified_fab_zip(&project, FabProviderId::PcbWay, "Demo Board")?;
        assert_eq!(pcbway.provider, FabProviderId::PcbWay);
        assert!(pcbway.file_names.iter().any(|n| n.ends_with(".gbr")));
        assert!(pcbway.file_names.iter().any(|n| n.ends_with(".drl")));
        assert!(pcbway.file_names.contains(&"PCBWay_bom.csv".to_owned()));
        assert!(
            pcbway
                .file_names
                .contains(&"PCBWay_positions.csv".to_owned())
        );
        let bom_csv = String::from_utf8(zip_entry_bytes(&pcbway.zip_bytes, "PCBWay_bom.csv")?)?;
        assert!(bom_csv.starts_with("Line,Quantity,Designators,Value,Package"));
        let pos_csv =
            String::from_utf8(zip_entry_bytes(&pcbway.zip_bytes, "PCBWay_positions.csv")?)?;
        assert!(pos_csv.starts_with("Designator,Value,Package,X (mm),Y (mm),Rotation (deg),Side"));

        // 3. OSH Park & Public Hub ZIP: Gerber X2 + Excellon only
        let oshpark = build_verified_fab_zip(&project, FabProviderId::OshPark, "Demo Board")?;
        let public = build_public_hub_fab_zip(&project, "Demo Board")?;
        assert_eq!(oshpark.sha256, public.sha256);
        assert!(public.file_names.iter().any(|n| n.ends_with(".gbr")));
        assert!(public.file_names.iter().any(|n| n.ends_with(".drl")));
        assert!(!public.file_names.contains(&"odb.zip".to_owned()));
        assert!(!public.file_names.contains(&"PCBWay_bom.csv".to_owned()));
        Ok(())
    }

    #[test]
    fn verified_fab_zip_refuses_when_readback_detects_corrupted_gerber() -> Fallible {
        let project = showcase_project()?;
        let mut corrupt = |files: &mut Vec<FabFile>| {
            if let Some(gbr) = files
                .iter_mut()
                .find(|f| f.group == FileGroup::Gerber && f.name.contains("copper"))
            {
                let text = String::from_utf8_lossy(&gbr.bytes).into_owned();
                let mutated = text.replacen("D01*", "D02*", 1);
                gbr.bytes = mutated.into_bytes();
            }
        };
        let err = build_verified_fab_zip_inner(
            &project,
            FabProviderId::Aisler,
            "Corrupt Board",
            Some(&mut corrupt),
        )
        .err()
        .ok_or("expected readback refusal")?;
        assert!(matches!(err, FabPackageError::Readback(_)), "{err}");
        Ok(())
    }

    #[test]
    fn verified_fab_zip_refuses_when_preflight_has_blocking_error() -> Fallible {
        let mut project = showcase_project()?;
        // Add a stray track off the board so preflight fails with unwaived blocking error.
        let net = project.tracks[0].net;
        let id = project.allocate()?;
        let [w, h] = project.board_size.to_mm_f64();
        project.tracks.push(sparksmith_core::Track {
            id,
            net,
            start: PointNm::from_mm_f64_rounded([w + 5.0, h + 5.0])?,
            end: PointNm::from_mm_f64_rounded([w + 10.0, h + 5.0])?,
            width_nm: Nm::from_mm_f64_rounded(0.25)?,
            layer: CopperLayer::Top,
            locked: false,
            arc: None,
            teardrop: Default::default(),
        });
        let err = build_verified_fab_zip(&project, FabProviderId::OshPark, "Broken")
            .err()
            .ok_or("expected preflight refusal")?;
        assert!(matches!(err, FabPackageError::Export(_)), "{err}");
        Ok(())
    }

    #[test]
    fn aisler_project_id_metadata_validation_and_roundtrip() -> Fallible {
        let mut metadata = BTreeMap::new();
        assert_eq!(get_aisler_project_id(&metadata), None);

        // Valid 8-char AISLER ID roundtrips cleanly.
        set_aisler_project_id(&mut metadata, "AB12CD34")?;
        assert_eq!(
            get_aisler_project_id(&metadata).as_deref(),
            Some("AB12CD34")
        );
        assert_eq!(
            metadata.get(AISLER_PROJECT_ID_METADATA_KEY),
            Some(&Value::String("AB12CD34".into()))
        );

        // Invalid IDs are rejected (too short, too long, invalid chars).
        assert!(set_aisler_project_id(&mut metadata, "ABC").is_err());
        assert!(set_aisler_project_id(&mut metadata, &"a".repeat(33)).is_err());
        assert!(set_aisler_project_id(&mut metadata, "bad/id").is_err());
        assert!(set_aisler_project_id(&mut metadata, "bad id").is_err());

        // Clearing removes the entry and returns the previous value.
        assert_eq!(
            clear_aisler_project_id(&mut metadata).as_deref(),
            Some("AB12CD34")
        );
        assert_eq!(get_aisler_project_id(&metadata), None);

        // Corrupted/invalid value in metadata map returns None from getter.
        metadata.insert(
            AISLER_PROJECT_ID_METADATA_KEY.to_owned(),
            Value::String("../evil".into()),
        );
        assert_eq!(get_aisler_project_id(&metadata), None);
        Ok(())
    }

    #[test]
    fn fab_order_refuses_panelized_projects_across_all_providers() -> Fallible {
        use sparksmith_core::model::panel::{
            DepanelMethod, PanelLayout, PanelSpec, PerimeterRails,
        };
        let single = showcase_project()?;
        let layer_count = single.stackup.copper.len() as u32;
        let profiles = vec![
            make_fab_profile(
                "aisler-4-layer",
                "AISLER 4-layer",
                "aisler",
                vec![layer_count],
            )?,
            make_fab_profile(
                "pcbway-4-layer",
                "PCBWay 4-layer",
                "pcbway",
                vec![layer_count],
            )?,
            make_fab_profile(
                "oshpark-4-layer",
                "OSH Park 4-layer",
                "oshpark",
                vec![layer_count],
            )?,
        ];

        // Build a valid 2x1 panelized copy of the showcase project.
        let mut panelized = single.clone();
        let [w_mm, h_mm] = panelized.board_size.to_mm_f64();
        panelized.production.panel = Some(PanelSpec {
            layout: PanelLayout::Grid {
                cols: 2,
                rows: 1,
                pitch_x_nm: Nm::from_mm_f64_rounded(w_mm)?,
                pitch_y_nm: Nm::from_mm_f64_rounded(h_mm)?,
                alternate_rows_180: false,
                alternate_cols_180: false,
            },
            depanel: DepanelMethod::VScore,
            rails: PerimeterRails::top_bottom(Nm::from_mm_f64_rounded(5.0)?),
            tooling_holes: Vec::new(),
            fiducials: Vec::new(),
            hybrid_mouse_bite: None,
            hybrid_vscore_horizontal: None,
            hybrid_vscore_vertical: None,
            boards: Vec::new(),
            rationale: None,
        });

        for (fab_id, provider) in [
            ("aisler", FabProviderId::Aisler),
            ("pcbway", FabProviderId::PcbWay),
            ("oshpark", FabProviderId::OshPark),
        ] {
            let report = check_fab_profile_compatibility(&panelized, fab_id, &profiles);
            assert!(
                !report.is_orderable(),
                "{fab_id} compatibility gate must refuse panelized project: {report:#?}"
            );
            assert_eq!(report.status, FabGateStatus::Incompatible, "{report:#?}");
            assert!(
                report
                    .violations
                    .iter()
                    .any(|v| v.code == "fabrication.panel_order_unsupported"),
                "expected fabrication.panel_order_unsupported for {fab_id}, got: {report:#?}"
            );

            let err = build_verified_fab_zip(&panelized, provider, "Panel Board")
                .err()
                .ok_or_else(|| format!("{fab_id} build_verified_fab_zip must refuse panel"))?;
            match &err {
                FabPackageError::Export(msg) => assert!(
                    msg.contains("fabrication.panel_order_unsupported"),
                    "unexpected error for {fab_id}: {msg}"
                ),
                other => {
                    return Err(format!("expected Export error for {fab_id}, got {other}").into());
                }
            }

            // Ensure normal single-board orders still succeed for every provider.
            let ok_report = check_fab_profile_compatibility(&single, fab_id, &profiles);
            assert!(
                ok_report.is_orderable(),
                "{fab_id} single board: {ok_report:#?}"
            );
            let ok_pkg = build_verified_fab_zip(&single, provider, "Single Board")?;
            assert!(!ok_pkg.zip_bytes.is_empty());
        }

        // Public Hub ZIP must also refuse panelized projects.
        let pub_err = build_public_hub_fab_zip(&panelized, "Panel Board")
            .err()
            .ok_or("build_public_hub_fab_zip must refuse panel")?;
        assert!(
            matches!(&pub_err, FabPackageError::Export(msg) if msg.contains("fabrication.panel_order_unsupported")),
            "unexpected public hub error: {pub_err}"
        );

        // Also test a MouseBite panel (which would otherwise pass panel DRC).
        let mut mousebite = single;
        mousebite.production.panel = Some(PanelSpec {
            layout: PanelLayout::Grid {
                cols: 2,
                rows: 1,
                pitch_x_nm: Nm::from_mm_f64_rounded(w_mm + 2.0)?,
                pitch_y_nm: Nm::from_mm_f64_rounded(h_mm + 2.0)?,
                alternate_rows_180: false,
                alternate_cols_180: false,
            },
            depanel: DepanelMethod::MouseBite {
                hole_dia_nm: Nm::from_mm_f64_rounded(0.5)?,
                pitch_nm: Nm::from_mm_f64_rounded(0.8)?,
                hole_count: 5,
                tab_width_nm: Nm::from_mm_f64_rounded(5.0)?,
            },
            rails: PerimeterRails::top_bottom(Nm::from_mm_f64_rounded(5.0)?),
            tooling_holes: Vec::new(),
            fiducials: Vec::new(),
            hybrid_mouse_bite: None,
            hybrid_vscore_horizontal: None,
            hybrid_vscore_vertical: None,
            boards: Vec::new(),
            rationale: None,
        });
        let mb_report = check_fab_profile_compatibility(&mousebite, "aisler", &profiles);
        assert!(!mb_report.is_orderable());
        assert!(
            mb_report
                .violations
                .iter()
                .any(|v| v.code == PANEL_ORDER_UNSUPPORTED_CODE)
        );
        let mb_err = build_verified_fab_zip(&mousebite, FabProviderId::PcbWay, "MB Panel")
            .err()
            .ok_or("mousebite panel must be refused")?;
        assert!(
            matches!(&mb_err, FabPackageError::Export(msg) if msg.contains(PANEL_ORDER_UNSUPPORTED_CODE)),
            "unexpected mousebite error: {mb_err}"
        );
        Ok(())
    }

    #[test]
    fn prepare_fab_order_and_zip_export_identical_refilled_copper_for_stricter_profile() -> Fallible
    {
        use sparksmith_core::rules::CopperObject;

        let project = showcase_project()?;
        assert!(!project.fills.is_empty(), "showcase must have copper pours");
        let layer_count = project.stackup.copper.len() as u32;

        // Build a stricter target fabricator profile with wider fill-to-board-edge
        // clearance so refilling genuinely changes copper pours while passing DRC.
        let mut strict_pcbway = make_fab_profile(
            "pcbway-strict-edge",
            "PCBWay Strict Edge",
            "pcbway",
            vec![layer_count],
        )?;
        strict_pcbway.set(
            RuleKey::Clearance {
                a: CopperObject::Fill,
                b: CopperObject::BoardEdge,
            },
            RuleEntry::value(
                RuleValue::Length(Nm::from_mm_f64_rounded(1.0)?),
                "Test strict fill-to-edge clearance.",
            ),
        )?;

        let prepared = prepare_fab_order(&project, "pcbway", std::slice::from_ref(&strict_pcbway));
        assert!(prepared.report.is_orderable(), "{:#?}", prepared.report);
        let snapshot = prepared
            .snapshot()
            .ok_or("orderable PreparedFabOrder must expose its resolved snapshot")?;

        // Package directly from the prepared snapshot AND via `build_verified_fab_zip_for_profile`.
        let from_snapshot =
            build_verified_fab_zip_from_snapshot(snapshot, FabProviderId::PcbWay, "Demo Board")?;
        let from_profile = build_verified_fab_zip_for_profile(
            &project,
            FabProviderId::PcbWay,
            Some(&strict_pcbway),
            "Demo Board",
        )?;
        assert_eq!(from_snapshot.sha256, from_profile.sha256);

        // Compare extracted copper Gerbers against original un-refilled project.
        let orig_pkg = build_verified_fab_zip(&project, FabProviderId::PcbWay, "Demo Board")?;
        let copper_gerbers = |zip_bytes: &[u8]| -> Fallible<Vec<(String, Vec<u8>)>> {
            let names = zip_entry_names(zip_bytes)?;
            let mut out = Vec::new();
            for name in names {
                if name.ends_with(".gbr") && name.contains("copper") {
                    out.push((name.clone(), zip_entry_bytes(zip_bytes, &name)?));
                }
            }
            out.sort_by(|a, b| a.0.cmp(&b.0));
            Ok(out)
        };
        let orig_copper = copper_gerbers(&orig_pkg.zip_bytes)?;
        let refilled_copper = copper_gerbers(&from_snapshot.zip_bytes)?;
        assert!(
            !refilled_copper.is_empty(),
            "expected copper Gerbers in verified ZIP"
        );
        assert_ne!(
            orig_copper, refilled_copper,
            "stricter target profile must emit refilled copper Gerbers distinct from original looser profile"
        );

        // Verify the exported Gerbers match the refilled snapshot under geometric readback.
        let expected_gerbers = copper_gerbers(
            &build_verified_fab_zip(snapshot.project(), FabProviderId::PcbWay, "Demo Board")?
                .zip_bytes,
        )?;
        assert_eq!(refilled_copper, expected_gerbers);

        // Public Hub compatibility must NOT claim `readback_verified == true` for a
        // provider whose refilled copper differs from the board's stored copper.
        let public_pkg = build_public_hub_fab_zip(&project, "Demo Board")?;
        let mut strict_oshpark = strict_pcbway.clone();
        strict_oshpark.id = "oshpark-strict-edge".into();
        strict_oshpark.name = "OSH Park Strict Edge".into();
        strict_oshpark.fabricator = Some("oshpark".into());
        let manifest = FabProvidersManifest::builtin_defaults();
        let compat = compute_fab_compatibility(
            &project,
            &manifest,
            &[strict_pcbway, strict_oshpark],
            Some(&public_pkg),
        );
        let pcbway_entry = compat
            .iter()
            .find(|e| e.provider == "pcbway")
            .ok_or("missing pcbway compatibility entry")?;
        assert!(pcbway_entry.compatible);
        assert!(
            !pcbway_entry.readback_verified,
            "readback_verified must be false when target fab requires refilled copper that differs from stored public ZIP copper"
        );
        let oshpark_entry = compat
            .iter()
            .find(|e| e.provider == "oshpark")
            .ok_or("missing oshpark compatibility entry")?;
        assert!(oshpark_entry.compatible);
        assert!(
            !oshpark_entry.readback_verified,
            "readback_verified must be false for OSH Park when refilled copper differs from stored public ZIP copper"
        );
        Ok(())
    }

    #[test]
    fn fab_order_refuses_when_copper_refill_fails_instead_of_falling_back_to_stale_copper()
    -> Fallible {
        use sparksmith_core::model::fill::Hatch;
        use sparksmith_core::units::Angle;

        let mut project = showcase_project()?;
        let layer_count = project.stackup.copper.len() as u32;
        // Attach an ultra-fine hatch that exceeds MAX_HATCH_LINES so `fill::refill`
        // returns `Err(Error::Limit("fill.limit: ..."))` when switching profiles,
        // while keeping `computed: Some(...)` populated from the original fill.
        let fill = project
            .fills
            .first_mut()
            .ok_or("showcase must have a fill")?;
        assert!(fill.computed.is_some());
        fill.settings.hatch = Some(Hatch {
            width_nm: Nm::new(1_000)?,
            gap_nm: Nm::new(1_000)?,
            angle_mdeg: Angle::ZERO,
        });

        let target = make_fab_profile(
            "aisler-4-layer",
            "AISLER 4-layer",
            "aisler",
            vec![layer_count],
        )?;
        let prepared = prepare_fab_order(&project, "aisler", std::slice::from_ref(&target));
        assert!(
            !prepared.report.is_orderable(),
            "refill failure must not silently fall back to stale copper: {:#?}",
            prepared.report
        );
        assert!(prepared.snapshot().is_none());
        assert!(
            prepared
                .report
                .violations
                .iter()
                .any(|v| v.code == "fill.limit"),
            "expected fill.limit violation on refill failure, got: {:#?}",
            prepared.report.violations
        );

        let zip_err = build_verified_fab_zip_for_profile(
            &project,
            FabProviderId::Aisler,
            Some(&target),
            "Broken Refill",
        )
        .err()
        .ok_or("build_verified_fab_zip_for_profile must refuse when refill fails")?;
        assert!(
            matches!(&zip_err, FabPackageError::Export(msg) if msg.contains("fill.limit")),
            "unexpected refill failure error: {zip_err}"
        );
        Ok(())
    }
}
