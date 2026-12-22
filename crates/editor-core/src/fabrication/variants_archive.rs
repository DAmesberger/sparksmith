//! Pure, deterministic multi-variant production archive planner.
//!
//! Exports shared bare-board fabrication outputs ONCE under `fab/` (Gerber X2,
//! Excellon drills, `.gbrjob`, order notes, optional ODB++ v8.1 and IPC-2581,
//! and fabrication drawing), plus one assembly folder per variant under
//! `variants/<slug>/` (`default` and every named assembly variant) containing
//! variant-specific BOM, pick-and-place CPL, assembly drawing data, and a
//! `manifest.json` summarizing fitted, DNP, and substituted component deltas.
use super::assembly;
use super::drawing::{self, DrawingData};
use super::panel::ResolvedPanel;
use super::snapshot::Identity;
use super::{FabFile, FabricationOptions, FileGroup, ProductionSnapshot};
use crate::completeness;
use crate::diagnostics::{Error, Result};
use crate::ids::Id;
use crate::model::Project;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;

/// How one component instance differs in an assembly variant relative to Default.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum VariantDeltaKind {
    /// Populated in this variant while DNP in Default.
    Populated,
    /// Left off (DNP) in this variant while populated in Default.
    NotPopulated,
    /// Populated with a different part / value than Default.
    Substituted,
}

/// One component-level delta between an assembly variant and the Default build.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct VariantDelta {
    pub designator: String,
    pub kind: VariantDeltaKind,
    pub default_state: String,
    pub variant_state: String,
}

/// Per-variant assembly manifest written to `variants/<slug>/manifest.json` and
/// embedded in the top-level `manifest.json`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct VariantSummary {
    pub slug: String,
    pub name: String,
    pub is_default: bool,
    pub fitted_count: usize,
    pub dnp_count: usize,
    pub substituted_count: usize,
    pub deltas: Vec<VariantDelta>,
    pub files: Vec<String>,
}

/// Top-level `manifest.json` written to the root of a multi-variant archive.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct VariantsManifest {
    pub project: String,
    pub guid: String,
    pub revision: String,
    pub fab_files: Vec<String>,
    pub variants: Vec<VariantSummary>,
}

/// One variant's generated assembly files and optional drawing data.
#[derive(Clone, Debug)]
pub struct VariantAssemblyPackage {
    /// Variant identifier (`None` for the Default build).
    pub variant_id: Option<Id>,
    pub summary: VariantSummary,
    /// Relative paths inside the archive (`variants/<slug>/...`).
    pub files: Vec<FabFile>,
    /// Drawing data for rendering `{stem}-assembly.pdf` when drawings are enabled.
    pub drawing: Option<DrawingData>,
}

/// Produce a clean, deterministic, filesystem-safe folder slug for a variant name.
pub fn variant_slug(name: &str, used: &mut BTreeSet<String>) -> String {
    let mut raw = String::new();
    let mut prev_dash = false;
    for ch in name.trim().chars() {
        if ch.is_ascii_alphanumeric() {
            raw.push(ch.to_ascii_lowercase());
            prev_dash = false;
        } else if !prev_dash && !raw.is_empty() {
            raw.push('-');
            prev_dash = true;
        }
    }
    let base = raw.trim_matches('-');
    let base = if base.is_empty() { "variant" } else { base };
    let base: String = base.chars().take(48).collect();
    if used.insert(base.clone()) {
        return base;
    }
    for n in 2usize..1000 {
        let candidate = format!("{base}-{n}");
        if used.insert(candidate.clone()) {
            return candidate;
        }
    }
    format!("{base}-dup")
}

/// Clone `project` with its active assembly variant set to `variant_id`.
pub fn with_active_variant(project: &Project, variant_id: Option<Id>) -> Project {
    let mut cloned = project.clone();
    cloned.variants.active = variant_id;
    cloned
}

/// Summarize fitted/DNP/substituted counts and per-designator deltas of
/// `variant_project` relative to `default_project`.
pub fn summarize_variant(
    default_project: &Project,
    variant_project: &Project,
) -> Result<(usize, usize, usize, Vec<VariantDelta>)> {
    let mut instances: Vec<&crate::model::ComponentInstance> = default_project
        .instances
        .iter()
        .filter(|i| crate::instances::on_bom(&default_project.library, i))
        .collect();
    instances.sort_by(|a, b| {
        crate::instances::designator_key(&a.designator)
            .cmp(&crate::instances::designator_key(&b.designator))
            .then_with(|| a.id.cmp(&b.id))
    });

    let mut fitted_count = 0usize;
    let mut dnp_count = 0usize;
    let mut substituted_count = 0usize;
    let mut deltas = Vec::new();

    for inst in instances {
        let def_dec = completeness::assembly(default_project, inst);
        let var_dec = completeness::assembly(variant_project, inst);
        let def_pop = def_dec.populated();
        let var_pop = var_dec.populated();

        if var_pop {
            fitted_count += 1;
        } else {
            dnp_count += 1;
        }

        let def_val = assembly::instance_value(default_project, inst, &def_dec)?;
        let var_val = assembly::instance_value(variant_project, inst, &var_dec)?;
        let def_mpn = def_dec.purchase.mpn.as_deref().unwrap_or("");
        let var_mpn = var_dec.purchase.mpn.as_deref().unwrap_or("");
        let fmt_state = |pop: bool, val: &str, mpn: &str| -> String {
            if !pop {
                "DNP".into()
            } else if !mpn.is_empty() && !val.is_empty() && mpn != val {
                format!("{val} ({mpn})")
            } else if !mpn.is_empty() {
                mpn.to_owned()
            } else if !val.is_empty() {
                val.to_owned()
            } else {
                "Fitted".into()
            }
        };

        if !def_pop && var_pop {
            deltas.push(VariantDelta {
                designator: inst.designator.clone(),
                kind: VariantDeltaKind::Populated,
                default_state: fmt_state(def_pop, &def_val, def_mpn),
                variant_state: fmt_state(var_pop, &var_val, var_mpn),
            });
        } else if def_pop && !var_pop {
            deltas.push(VariantDelta {
                designator: inst.designator.clone(),
                kind: VariantDeltaKind::NotPopulated,
                default_state: fmt_state(def_pop, &def_val, def_mpn),
                variant_state: fmt_state(var_pop, &var_val, var_mpn),
            });
        } else if def_pop && var_pop && (def_mpn != var_mpn || def_val != var_val) {
            substituted_count += 1;
            deltas.push(VariantDelta {
                designator: inst.designator.clone(),
                kind: VariantDeltaKind::Substituted,
                default_state: fmt_state(def_pop, &def_val, def_mpn),
                variant_state: fmt_state(var_pop, &var_val, var_mpn),
            });
        }
    }

    Ok((fitted_count, dnp_count, substituted_count, deltas))
}

/// Build assembly packages for Default plus every named assembly variant in
/// `snapshot.project()`.
///
/// The returned `files` inside each package already carry `variants/<slug>/`
/// relative paths; the caller (`sparksmith-io`) may append the rendered
/// assembly PDF into the same folder before writing `variants/<slug>/manifest.json`
/// and the root `manifest.json`.
pub fn build_variant_packages(
    snapshot: &ProductionSnapshot<'_>,
    identity: &Identity,
    options: &FabricationOptions,
    settings: &crate::layout::CheckSettings,
    stem: &str,
) -> Result<Vec<VariantAssemblyPackage>> {
    let base = snapshot.project();
    let default_proj = with_active_variant(base, None);
    let resolved_panel = base
        .production
        .panel
        .as_ref()
        .map(|spec| ResolvedPanel::resolve(&default_proj, spec))
        .transpose()?;

    let mut targets: Vec<(Option<Id>, String, bool)> = vec![(None, "Default".to_owned(), true)];
    for v in &base.variants.list {
        targets.push((Some(v.id), v.name.clone(), false));
    }

    let mut used_slugs = BTreeSet::new();
    let mut packages = Vec::with_capacity(targets.len());

    for (variant_id, name, is_default) in targets {
        let slug = variant_slug(&name, &mut used_slugs);
        let var_proj = with_active_variant(base, variant_id);
        let (fitted_count, dnp_count, substituted_count, deltas) =
            summarize_variant(&default_proj, &var_proj)?;

        let raw_assembly = match &resolved_panel {
            Some(resolved) => {
                super::panel::panel_assembly_files(&var_proj, resolved, options, stem)?
            }
            None => assembly::files(&var_proj, options, stem)?,
        };
        let mut files: Vec<FabFile> = raw_assembly
            .into_iter()
            .map(|mut f| {
                f.name = format!("variants/{slug}/{}", f.name);
                f
            })
            .collect();

        let drawing_data = if options.outputs.drawings {
            let var_snap = ProductionSnapshot::resolve(&var_proj, None)?;
            Some(drawing::data(&var_snap, identity, settings)?)
        } else {
            None
        };

        let mut file_names: Vec<String> = files.iter().map(|f| f.name.clone()).collect();
        if drawing_data.is_some() {
            file_names.push(format!("variants/{slug}/{stem}-assembly.pdf"));
        }
        let manifest_path = format!("variants/{slug}/manifest.json");
        file_names.push(manifest_path.clone());

        let summary = VariantSummary {
            slug: slug.clone(),
            name,
            is_default,
            fitted_count,
            dnp_count,
            substituted_count,
            deltas,
            files: file_names,
        };
        let mut manifest_bytes = serde_json::to_vec_pretty(&summary)?;
        manifest_bytes.push(b'\n');
        files.push(FabFile {
            name: manifest_path,
            group: FileGroup::Assembly,
            description: format!("Assembly variant manifest ({})", summary.name),
            bytes: manifest_bytes,
        });

        packages.push(VariantAssemblyPackage {
            variant_id,
            summary,
            files,
            drawing: drawing_data,
        });
    }

    Ok(packages)
}

/// Build the root `manifest.json` [`FabFile`] summarizing bare-board files and
/// all variant packages.
pub fn root_manifest_file(
    identity: &Identity,
    fab_files: Vec<String>,
    variants: Vec<VariantSummary>,
) -> Result<(VariantsManifest, FabFile)> {
    let manifest = VariantsManifest {
        project: identity.name.clone(),
        guid: identity.guid.clone(),
        revision: identity.revision.clone(),
        fab_files,
        variants,
    };
    let mut bytes = serde_json::to_vec_pretty(&manifest)?;
    bytes.push(b'\n');
    let file = FabFile {
        name: "manifest.json".into(),
        group: FileGroup::Job,
        description: "Multi-variant production archive manifest".into(),
        bytes,
    };
    Ok((manifest, file))
}

/// Generate the shared bare-board fabrication files (Gerber X2, Excellon,
/// `.gbrjob`, order notes, and optional ODB++ / IPC-2581) stamping the
/// supplied `identity` (computed over the full multi-variant archive).
pub fn generate_bare_files_with_identity(
    snapshot: &ProductionSnapshot<'_>,
    identity: &Identity,
    options: &FabricationOptions,
    stem: &str,
) -> Result<Vec<FabFile>> {
    let project = snapshot.project();
    let kind = super::ReleaseKind::VariantsArchive {
        panelized: project.production.panel.is_some(),
    };
    super::ReleaseCapabilities::for_kind(kind).check_supported(kind, options.outputs)?;
    super::representable(project)?;
    let resolved_panel = project
        .production
        .panel
        .as_ref()
        .map(|spec| ResolvedPanel::resolve(project, spec))
        .transpose()?;
    let mut files = Vec::new();
    if options.outputs.gerber {
        match resolved_panel.as_ref() {
            Some(resolved) => {
                files.extend(super::artwork::layers_panel(
                    project, resolved, identity, options, stem,
                )?);
            }
            None => files.extend(super::artwork::layers(project, identity, options, stem)?),
        }
    }
    if options.outputs.drill {
        match resolved_panel.as_ref() {
            Some(resolved) => {
                files.extend(super::excellon::files_panel(
                    project, resolved, identity, options, stem,
                )?);
            }
            None => files.extend(super::excellon::files(project, identity, options, stem)?),
        }
    }
    if options.outputs.gerber {
        let job = super::job::file(project, identity, options, stem, &files)?;
        files.push(job);
    }
    if options.outputs.drill {
        files.extend(super::order::file(project, identity, stem));
    }
    if options.outputs.odb {
        return Err(Error::Invalid(super::ODB_DISABLED_MESSAGE.into()));
    }
    if options.outputs.ipc2581 {
        files.push(super::ipc2581::file(project, identity, options, stem)?);
    }
    Ok(files)
}
