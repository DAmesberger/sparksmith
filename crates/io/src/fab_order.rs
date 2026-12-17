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

/// Evaluate whether `project` can be ordered from `fabricator_id` under the
/// matching-layer profile from `shipped_profiles`.
///
/// Non-destructive: when the board's active profile already matches the target
/// fabricator's profile, evaluates `project` directly without cloning;
/// otherwise clones `project` in memory, applies the target profile via
/// [`ProductionSnapshot::resolve`], and runs full preflight + DRC + process
/// checks.
pub fn check_fab_profile_compatibility(
    project: &Project,
    fabricator_id: &str,
    shipped_profiles: &[RuleProfile],
) -> FabProfileGateReport {
    let layer_count = project.stackup.copper.len();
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
        return FabProfileGateReport {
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
    // `ProductionSnapshot::resolve(project, None)` borrows `project` with zero cloning.
    let target_override =
        if active_profile_matches_fab && project.rules.profile.as_ref() == Some(matched) {
            None
        } else {
            Some(matched)
        };

    match ProductionSnapshot::resolve(project, target_override) {
        Ok(snapshot) => {
            // When evaluating against a different fab's profile in memory,
            // copper fills computed under the original profile become stale
            // solely due to the profile switch. Refill them on the in-memory
            // clone so DRC checks the true refilled copper under the target
            // fab's clearance and minimum-width rules.
            let refilled_clone = if target_override.is_some()
                && !project.fills.is_empty()
                && project.fills.iter().all(|f| f.computed.is_some())
            {
                let mut candidate = snapshot.project().clone();
                if let Ok(recomputed) = sparksmith_core::layout::fill::refill(
                    &candidate,
                    sparksmith_core::layout::fill::RefillTarget::All,
                ) {
                    for (id, copper) in recomputed {
                        if let Some(fill) = candidate.fills.iter_mut().find(|f| f.id == id) {
                            fill.computed = Some(copper);
                        }
                    }
                    Some(candidate)
                } else {
                    None
                }
            } else {
                None
            };

            let eval_snapshot = match refilled_clone.as_ref() {
                Some(candidate) => ProductionSnapshot::resolve(candidate, None).unwrap_or(snapshot),
                None => snapshot,
            };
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
        }
        Err(err) => {
            violations.push(FabGateViolation {
                code: "fab.profile_refused".into(),
                message: err.to_string(),
                detail: Some(format!(
                    "Switch the board to '{}' ({}) to reconcile options and rules.",
                    matched.name, matched.id
                )),
            });
        }
    }

    let status = if !violations.is_empty() {
        FabGateStatus::Incompatible
    } else if !warnings.is_empty() {
        FabGateStatus::CompatibleWithWarnings
    } else {
        FabGateStatus::Compatible
    };

    FabProfileGateReport {
        fabricator_id: fabricator_id.to_owned(),
        layer_count,
        matched_profile_id: Some(matched.id.clone()),
        matched_profile_name: Some(matched.name.clone()),
        active_profile_matches_fab,
        status,
        violations,
        warnings,
    }
}

/// Evaluate every enabled provider in `manifest` (in canonical order) using
/// [`check_fab_profile_compatibility`] and return rich per-provider
/// [`FabCompatibilityEntry`] rows for public, non-E2EE Hub revisions (contract 1.16).
///
/// `fab_zip_readback_verified` MUST be `true` only when
/// [`build_public_hub_fab_zip`]'s 5 µm geometric `readback::check` passed.
/// Each entry sets `readback_verified = report.is_orderable() && fab_zip_readback_verified`.
pub fn compute_fab_compatibility(
    project: &Project,
    manifest: &FabProvidersManifest,
    shipped_profiles: &[RuleProfile],
    fab_zip_readback_verified: bool,
) -> Vec<FabCompatibilityEntry> {
    manifest
        .providers
        .iter()
        .filter(|provider| provider.enabled)
        .map(|provider| {
            let report =
                check_fab_profile_compatibility(project, &provider.fabricator_id, shipped_profiles);
            let compatible = report.is_orderable();
            let readback_verified = compatible && fab_zip_readback_verified;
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

/// Build a verified, deterministic provider-specific fabrication ZIP in memory.
///
/// Strictly runs [`preflight::check`], [`fabrication::generate`], and
/// [`readback::check`] before emitting any bytes: if preflight has unwaived
/// blocking errors or geometric readback detects any mismatch, returns an
/// error and emits nothing.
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
    build_verified_fab_zip_inner(project, provider, board_name, None)
}

/// Build a verified, deterministic public Gerber X2 + Excellon ZIP
/// (`<= MAX_FAB_ZIP_BYTES`) suitable for public non-E2EE Hub
/// `ProjectUpload.fab_zip` (compatible with AISLER `url=` import, OSH Park
/// `url=` import, and Download Verified Fab ZIP for JLCPCB/Eurocircuits/PCBWay).
pub fn build_public_hub_fab_zip(
    project: &Project,
    board_name: &str,
) -> std::result::Result<VerifiedFabPackage, FabPackageError> {
    build_verified_fab_zip_inner(project, FabProviderId::OshPark, board_name, None)
}

type FaultInjector<'a> = &'a mut dyn FnMut(&mut Vec<FabFile>);

fn build_verified_fab_zip_inner(
    project: &Project,
    provider: FabProviderId,
    board_name: &str,
    mut fault_injector: Option<FaultInjector<'_>>,
) -> std::result::Result<VerifiedFabPackage, FabPackageError> {
    let snapshot = ProductionSnapshot::resolve(project, None)
        .map_err(|e| FabPackageError::Export(e.to_string()))?;
    let checks = CheckSettings::default();
    let report = preflight::check(&snapshot, &Drafts::default(), &checks)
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

    let mut set = fabrication::generate(&snapshot, &options, &checks)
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
            snapshot: &snapshot,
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
    let raw = if board_name.trim().is_empty() {
        project_name
    } else {
        board_name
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

fn round_4(v: f64) -> f64 {
    let r = (v * 10_000.0).round() / 10_000.0;
    if r == 0.0 { 0.0 } else { r }
}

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
        let entries =
            compute_fab_compatibility(&project, &manifest, &[aisler, pcbway_6, oshpark], true);
        sparksmith_hub_contract::fab_order::check_fab_compatibility_list(&entries)?;
        assert_eq!(entries.len(), 3);
        assert_eq!(entries[0].provider, "aisler");
        assert!(entries[0].compatible);
        assert!(entries[0].readback_verified);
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

        assert_eq!(entries[2].provider, "oshpark");
        assert!(entries[2].compatible);
        assert!(entries[2].readback_verified);

        // When 5 µm readback failed/was not verified, compatible entries MUST have readback_verified == false.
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
            compute_fab_compatibility(&project, &manifest, &[aisler_no_rb, oshpark_no_rb], false);
        sparksmith_hub_contract::fab_order::check_fab_compatibility_list(&entries_no_rb)?;
        assert!(entries_no_rb[0].compatible);
        assert!(!entries_no_rb[0].readback_verified);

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
        let entries2 =
            compute_fab_compatibility(&project, &disabled_manifest, &[aisler2, oshpark2], true);
        sparksmith_hub_contract::fab_order::check_fab_compatibility_list(&entries2)?;
        assert_eq!(entries2.len(), 2);
        assert_eq!(entries2[0].provider, "pcbway");
        assert!(!entries2[0].compatible);
        assert_eq!(entries2[1].provider, "oshpark");
        assert!(entries2[1].compatible);
        assert!(entries2[1].readback_verified);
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
}
