//! Fabrication export: the pre-flight gate, the core's file set, the PDF
//! drawings, the check of the files read back
//! (`sparksmith_core::fabrication::readback`), and an atomic write as a
//! folder or one ZIP. The desktop dialog, the CLI (`sparksmith-cli fab`) and
//! the automation request `project.export_fabrication` (MCP's too) all call
//! [`export`], so nothing is released without both checks.
use crate::{Error, Result};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use sparksmith_core::fabrication::mixed_panel::{
    self, MixedBoardInput, MixedPanelSuggestRequest, MixedPanelSuggestion,
};
use sparksmith_core::fabrication::variants_archive::{self, VariantSummary, VariantsManifest};
use sparksmith_core::fabrication::{
    self, DrawingData, FabFile, FabricationOptions, FileGroup, Identity, Outputs, PreflightReport,
    ProductionSnapshot, ReleaseKind, ReleasePlan, readback,
};
use sparksmith_core::library::Drafts;
use sparksmith_core::rules::RuleProfile;
use sparksmith_core::{Project, fabrication::preflight};
use std::collections::BTreeMap;
use std::io::{Cursor, Read, Write};
use std::ops::ControlFlow;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

/// One export.
#[derive(Clone, Debug)]
pub struct ExportRequest {
    /// A new or empty folder, or with `zip` the `.zip` file to create.
    pub output: PathBuf,
    pub zip: bool,
    /// The fabrication fab profile to check against (the project's own
    /// rules when `None`).
    pub profile: Option<RuleProfile>,
    pub options: FabricationOptions,
}

/// One timed step of an export.
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema, PartialEq)]
pub struct Timing {
    pub step: String,
    pub ms: f64,
}

/// What an export wrote.
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema, PartialEq)]
pub struct ExportReport {
    pub preflight: PreflightReport,
    /// The folder or ZIP written.
    pub output: String,
    /// Every file, in order, with its size.
    pub files: Vec<WrittenFile>,
    pub timings: Vec<Timing>,
}

#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema, PartialEq)]
pub struct WrittenFile {
    pub name: String,
    pub group: FileGroup,
    pub description: String,
    pub bytes: usize,
}

/// Summary of one assembly variant packaged in [`VariantsExportReport`].
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema, PartialEq)]
pub struct VariantExportEntry {
    pub slug: String,
    pub name: String,
    pub is_default: bool,
    pub fitted_count: usize,
    pub dnp_count: usize,
    pub substituted_count: usize,
    pub delta_count: usize,
    pub files: Vec<WrittenFile>,
}

/// What a multi-variant production archive export wrote.
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema, PartialEq)]
pub struct VariantsExportReport {
    pub preflight: PreflightReport,
    /// The folder or ZIP written.
    pub output: String,
    /// Shared bare-board files written under `fab/`.
    pub bare_board_files: Vec<WrittenFile>,
    /// Per-variant assembly packages written under `variants/<slug>/`.
    pub variants: Vec<VariantExportEntry>,
    /// Every file in the archive, in order, with its relative path and size.
    pub files: Vec<WrittenFile>,
    pub timings: Vec<Timing>,
}

/// One distinct board supplied to the revision-bound mixed-panel planner
/// ([`plan_mixed_panel`]) and atomic staged publisher ([`export_mixed_panel_staged`]).
#[derive(Clone, Copy, Debug)]
pub struct MixedPanelBoard<'a> {
    /// Stable board identifier (e.g. `"mainboard"`, `"B1"`).
    pub id: &'a str,
    /// Short designator prefix for unified CPL/BOM (e.g. `"B1"`).
    pub prefix: &'a str,
    /// Optional human-readable board title.
    pub title: Option<&'a str>,
    /// Optional project path stored in `PanelBoardRef::project_path`.
    pub project_path: Option<&'a str>,
    /// Loaded Sparksmith project for this board.
    pub project: &'a Project,
    /// Unpublished library drafts evaluated during preflight.
    pub drafts: &'a Drafts,
    /// Number of copies of this board on the shared panel.
    pub count: u32,
}

impl<'a> MixedPanelBoard<'a> {
    /// Convert to the core panelizer input descriptor.
    pub fn as_core_input(&self) -> MixedBoardInput<'a> {
        MixedBoardInput {
            id: self.id,
            prefix: self.prefix,
            title: self.title,
            project_path: self.project_path,
            project: self.project,
            count: self.count,
        }
    }
}

/// A revision-bound mixed-panel plan tying a [`MixedPanelSuggestion`] to the
/// exact board contents, copy counts, and [`MixedPanelSuggestRequest`] used to
/// compute it. Passing a stale plan to [`export_mixed_panel_staged`] is refused.
#[derive(Clone, Debug)]
pub struct MixedPanelPlan {
    /// SHA-256 hex digest binding this plan to its exact board inputs and request.
    pub input_fingerprint: String,
    /// Suggest request parameters used to compute this plan.
    pub request: MixedPanelSuggestRequest,
    /// Resolved panel suggestion (`spec`, `resolved`, panel bounds, check findings).
    pub suggestion: MixedPanelSuggestion,
}

/// Request for atomic staged mixed-panel export ([`export_mixed_panel_staged`]).
#[derive(Clone, Debug)]
pub struct MixedPanelExportRequest<'a> {
    /// Destination folder (new or empty) or `.zip` file when `zip` is `true`.
    pub output: PathBuf,
    pub zip: bool,
    /// File name stem (`[A-Za-z0-9_-]`, 1..=64 chars).
    pub stem: String,
    /// Optional fabrication profile checked against every participating board.
    pub profile: Option<RuleProfile>,
    /// Fabrication options (outputs, placement convention, creation date).
    pub options: FabricationOptions,
    /// Current board inputs to publish; verified against `plan.input_fingerprint`.
    pub boards: &'a [MixedPanelBoard<'a>],
    /// Revision-bound plan produced by [`plan_mixed_panel`].
    pub plan: &'a MixedPanelPlan,
}

/// Verified outcome of [`export_mixed_panel_staged`].
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema, PartialEq)]
pub struct MixedPanelExportResult {
    /// Standard export report carrying the aggregated real preflight outcome,
    /// destination path, written files, and timings.
    pub report: ExportReport,
    /// Per-board preflight reports keyed by board ID.
    pub board_preflights: BTreeMap<String, PreflightReport>,
    /// Verified input fingerprint matching the exported plan.
    pub input_fingerprint: String,
    /// Deterministic content-derived release revision stamped on the files.
    pub revision: String,
}

/// Export progress: `step` of `total` named steps.
#[derive(Clone, Debug, PartialEq)]
pub struct Progress {
    pub step: usize,
    pub total: usize,
    pub label: &'static str,
}

const STEPS: usize = 5;

/// Check, generate, read back and write one fabrication set. The project and the
/// request's profile resolve once to a [`ProductionSnapshot`]; the check,
/// every Gerber, drill, job and assembly file and both drawings are made
/// from it, so every file describes the rules the check passed. Refused
/// (nothing written) when the design cannot take the request's profile
/// (`fabrication.profile_refused`, which no waiver accepts), while the
/// pre-flight report has unwaived errors, when
/// the output exists and is not an empty folder, on any generation
/// error, or when a file read back is not the design
/// (`fabrication.readback_mismatch`, which no waiver accepts): the files are
/// staged (a hidden folder beside the output, a ZIP in memory), read from
/// there, and only then moved or written to the output.
/// `checks` are the host's check settings ([`sparksmith_core::Engine::check_settings`]).
/// `progress` is called before each step and while the files are read back;
/// `Break` stops the export (`fabrication.stopped`) with nothing written; so
/// does cancelling the call it runs for (`sparksmith_generators::cancel`: an
/// agent's cancellation, a closed connection, Ctrl-C).
pub fn export(
    project: &Project,
    drafts: &Drafts,
    request: &ExportRequest,
    checks: &sparksmith_core::layout::CheckSettings,
    progress: &mut dyn FnMut(Progress) -> ControlFlow<()>,
) -> Result<ExportReport> {
    let mut timings = Vec::new();
    let mut timed = |step: &str, start: Instant| {
        timings.push(Timing {
            step: step.into(),
            ms: start.elapsed().as_secs_f64() * 1000.0,
        });
    };
    let mut step = |step: usize, label: &'static str| -> Result<()> {
        let total = STEPS;
        // The caller's stop, or the cancellation of the call this runs for.
        match progress(Progress { step, total, label }) {
            ControlFlow::Continue(()) if !sparksmith_generators::cancel::requested() => Ok(()),
            _ => Err(Error::Document(readback::stopped())),
        }
    };
    ReleasePlan::for_project(project, request.options.outputs)?;
    check_output(&request.output, request.zip)?;
    step(1, "Checking the design")?;
    let start = Instant::now();
    let snapshot = ProductionSnapshot::resolve(project, request.profile.as_ref())?;
    let report = preflight::check(&snapshot, drafts, checks)?;
    timed("preflight", start);
    if !report.ready() {
        return Err(Error::Document(sparksmith_core::Error::Conflict(format!(
            "fabrication.blocked: {} unwaived error{} in the production check; fix or waive {} before export",
            report.blocking,
            if report.blocking == 1 { "" } else { "s" },
            if report.blocking == 1 { "it" } else { "them" },
        ))));
    }
    step(2, "Making Gerber, drill and assembly files")?;
    let start = Instant::now();
    // The drawings are printed twice: once without the identity, for the
    // release digest, and once stating it.
    let mut drawn = Duration::ZERO;
    let mut set =
        fabrication::generate_printed(&snapshot, &request.options, checks, &mut |data, stem| {
            if drawn.is_zero() {
                step(3, "Drawing the fabrication and assembly PDFs")?;
            }
            let start = Instant::now();
            let files = crate::fab_drawings::files(data, stem);
            drawn += start.elapsed();
            files
        })?;
    timed("generate", start.checked_add(drawn).unwrap_or(start));
    if set.drawing.is_some() {
        timed(
            "drawings",
            Instant::now()
                .checked_sub(drawn)
                .unwrap_or_else(Instant::now),
        );
    }
    let drawing = set.drawing.take();
    #[cfg(any(test, feature = "seeded-faults"))]
    seeded::apply(&request.output, &mut set.files);
    const READING: &str = "Reading the files back";
    step(4, READING)?;
    let start = Instant::now();
    let staged = Staged::of(&request.output, request.zip, &set.files)?;
    let written = staged.files()?;
    timed("stage", start);
    let start = Instant::now();
    let found = readback::check(
        &readback::Set {
            snapshot: &snapshot,
            options: &request.options,
            identity: &set.identity,
            drawing: drawing.as_ref(),
        },
        &written,
        &mut |_| step(4, READING).is_ok(),
    )?;
    timed("read back", start);
    if !found.is_empty() {
        return Err(Error::Document(readback::refusal(&found)));
    }
    step(STEPS, "Saving")?;
    let start = Instant::now();
    staged.release(&request.output)?;
    timed("write", start);
    Ok(ExportReport {
        preflight: report,
        output: request.output.display().to_string(),
        files: set
            .files
            .iter()
            .map(|f| WrittenFile {
                name: f.name.clone(),
                group: f.group,
                description: f.description.clone(),
                bytes: f.bytes.len(),
            })
            .collect(),
        timings,
    })
}

/// Check, generate, read back, and atomically write a multi-variant production
/// archive (folder or single `.zip`):
///
/// - `fab/`: shared bare-board fabrication files generated ONCE (Gerber X2,
///   Excellon drills, `.gbrjob`, order notes, optional ODB++ v8.1 and IPC-2581,
///   and fabrication PDF drawing).
/// - `variants/<slug>/`: per-variant assembly BOM, pick-and-place CPL,
///   assembly PDF drawing, and `manifest.json` with fitted/DNP/substituted
///   deltas relative to Default (`default` plus every named assembly variant).
/// - `manifest.json`: root manifest indexing `fab/` and all variants.
///
/// Release identity (`Identity::revision`) is computed over EVERY delivered
/// file across `fab/`, ALL variants, and root `manifest.json` with
/// self-identifying fields (`guid`, `revision`, `creation_date`) omitted, and
/// every bare-board file, drawing, and variant package is read back from the
/// staged archive before publication.
pub fn export_all_variants_archive(
    project: &Project,
    drafts: &Drafts,
    request: &ExportRequest,
    checks: &sparksmith_core::layout::CheckSettings,
    progress: &mut dyn FnMut(Progress) -> ControlFlow<()>,
) -> Result<VariantsExportReport> {
    let mut timings = Vec::new();
    let mut timed = |step: &str, start: Instant| {
        timings.push(Timing {
            step: step.into(),
            ms: start.elapsed().as_secs_f64() * 1000.0,
        });
    };
    let mut step = |step: usize, label: &'static str| -> Result<()> {
        let total = STEPS;
        match progress(Progress { step, total, label }) {
            ControlFlow::Continue(()) if !sparksmith_generators::cancel::requested() => Ok(()),
            _ => Err(Error::Document(readback::stopped())),
        }
    };

    ReleasePlan::resolve(
        ReleaseKind::VariantsArchive {
            panelized: project.production.panel.is_some(),
        },
        request.options.outputs,
    )?;
    check_output(&request.output, request.zip)?;
    step(1, "Checking the design")?;
    let start = Instant::now();
    let snapshot = ProductionSnapshot::resolve(project, request.profile.as_ref())?;
    let report = preflight::check(&snapshot, drafts, checks)?;
    timed("preflight", start);
    if !report.ready() {
        return Err(Error::Document(sparksmith_core::Error::Conflict(format!(
            "fabrication.blocked: {} unwaived error{} in the production check; fix or waive {} before export",
            report.blocking,
            if report.blocking == 1 { "" } else { "s" },
            if report.blocking == 1 { "it" } else { "them" },
        ))));
    }

    let stem = fabrication::base_name(snapshot.project(), &request.options)?;
    let bare_options_for = |opts: &FabricationOptions| FabricationOptions {
        outputs: Outputs {
            assembly: false,
            drawings: false,
            ..opts.outputs
        },
        ..opts.clone()
    };

    struct BuiltArchive {
        all_files: Vec<FabFile>,
        fab_names: Vec<String>,
        bare_written: Vec<WrittenFile>,
        fab_drawing: Option<DrawingData>,
        packages: Vec<variants_archive::VariantAssemblyPackage>,
        variant_entries: Vec<VariantExportEntry>,
        variant_summaries: Vec<VariantSummary>,
    }

    let build_archive = |identity: &Identity, opts: &FabricationOptions| -> Result<BuiltArchive> {
        let bare_opts = bare_options_for(opts);
        let bare_files = variants_archive::generate_bare_files_with_identity(
            &snapshot, identity, &bare_opts, &stem,
        )?;

        let mut all_files: Vec<FabFile> = Vec::new();
        let mut fab_names: Vec<String> = Vec::new();
        let mut bare_written: Vec<WrittenFile> = Vec::new();

        for mut f in bare_files {
            f.name = format!("fab/{}", f.name);
            fab_names.push(f.name.clone());
            bare_written.push(WrittenFile {
                name: f.name.clone(),
                group: f.group,
                description: f.description.clone(),
                bytes: f.bytes.len(),
            });
            all_files.push(f);
        }
        let fab_drawing = if opts.outputs.drawings {
            let fab_drawing_data = fabrication::drawing::data(&snapshot, identity, checks)?;
            let pdf_bytes = crate::fab_drawings::fabrication_pdf(&fab_drawing_data)?;
            let fab_pdf = FabFile {
                name: format!("fab/{stem}-fabrication.pdf"),
                group: FileGroup::Drawing,
                description: "Fabrication drawing (board outline, drills, stackup)".into(),
                bytes: pdf_bytes,
            };
            fab_names.push(fab_pdf.name.clone());
            bare_written.push(WrittenFile {
                name: fab_pdf.name.clone(),
                group: fab_pdf.group,
                description: fab_pdf.description.clone(),
                bytes: fab_pdf.bytes.len(),
            });
            all_files.push(fab_pdf);
            Some(fab_drawing_data)
        } else {
            None
        };

        let packages =
            variants_archive::build_variant_packages(&snapshot, identity, opts, checks, &stem)?;
        let mut variant_summaries = Vec::with_capacity(packages.len());
        let mut variant_entries = Vec::with_capacity(packages.len());

        for pkg in &packages {
            let mut var_written = Vec::new();
            for f in &pkg.files {
                var_written.push(WrittenFile {
                    name: f.name.clone(),
                    group: f.group,
                    description: f.description.clone(),
                    bytes: f.bytes.len(),
                });
                all_files.push(f.clone());
            }
            if let Some(drawing_data) = &pkg.drawing {
                let pdf_bytes = crate::fab_drawings::assembly_pdf(drawing_data)?;
                let asm_pdf = FabFile {
                    name: format!("variants/{}/{stem}-assembly.pdf", pkg.summary.slug),
                    group: FileGroup::Drawing,
                    description: format!("Assembly drawing ({})", pkg.summary.name),
                    bytes: pdf_bytes,
                };
                var_written.push(WrittenFile {
                    name: asm_pdf.name.clone(),
                    group: asm_pdf.group,
                    description: asm_pdf.description.clone(),
                    bytes: asm_pdf.bytes.len(),
                });
                all_files.push(asm_pdf);
            }
            variant_entries.push(VariantExportEntry {
                slug: pkg.summary.slug.clone(),
                name: pkg.summary.name.clone(),
                is_default: pkg.summary.is_default,
                fitted_count: pkg.summary.fitted_count,
                dnp_count: pkg.summary.dnp_count,
                substituted_count: pkg.summary.substituted_count,
                delta_count: pkg.summary.deltas.len(),
                files: var_written,
            });
            variant_summaries.push(pkg.summary.clone());
        }

        let (_, root_manifest) = variants_archive::root_manifest_file(
            identity,
            fab_names.clone(),
            variant_summaries.clone(),
        )?;
        all_files.push(root_manifest);

        Ok(BuiltArchive {
            all_files,
            fab_names,
            bare_written,
            fab_drawing,
            packages,
            variant_entries,
            variant_summaries,
        })
    };

    // Pass 1: Build every delivered file without self-identifying fields
    // (`guid`, `revision`, `creation_date`) to compute the archive-wide
    // release digest over `fab/`, ALL variants, and root `manifest.json`.
    step(2, "Computing multi-variant release identity")?;
    let start = Instant::now();
    let unnamed = Identity {
        name: snapshot.project().name.clone(),
        ..Identity::default()
    };
    let undated = FabricationOptions {
        creation_date: None,
        ..request.options.clone()
    };
    let undated_archive = build_archive(&unnamed, &undated)?;
    let digest = fabrication::release_digest(&undated_archive.all_files);
    let identity = Identity {
        name: snapshot.project().name.clone(),
        guid: snapshot
            .project()
            .production
            .board_id
            .as_deref()
            .map(str::to_owned)
            .unwrap_or_else(|| sparksmith_core::model::production::guid_of(&digest)),
        revision: digest.iter().take(8).map(|b| format!("{b:02x}")).collect(),
    };
    timed("identity", start);

    // Pass 2: Build the final delivered archive stamping the full-archive identity.
    step(3, "Building bare-board and per-variant packages")?;
    let start = Instant::now();
    #[cfg_attr(not(any(test, feature = "seeded-faults")), allow(unused_mut))]
    let mut built = build_archive(&identity, &request.options)?;
    #[cfg(any(test, feature = "seeded-faults"))]
    seeded::apply(&request.output, &mut built.all_files);
    timed("variants", start);

    // Stage and read back EVERY delivered file (bare board, fabrication PDF,
    // every variant's assembly CSVs + manifest + assembly PDF, and root manifest)
    // before atomic publication.
    const READING: &str = "Reading bare-board and variant packages back";
    step(4, READING)?;
    let start = Instant::now();
    let staged = Staged::of(&request.output, request.zip, &built.all_files)?;
    let staged_files = staged.files()?;
    timed("stage", start);

    let start = Instant::now();
    let mut found: Vec<readback::Mismatch> = Vec::new();
    let fab_pdf_rel = format!("{stem}-fabrication.pdf");
    let asm_pdf_rel = format!("{stem}-assembly.pdf");
    let mut fab_pairs: Vec<(String, Vec<u8>)> = Vec::new();
    let mut fab_pdf_pair: Option<(String, Vec<u8>)> = None;
    let mut variant_buckets: BTreeMap<String, Vec<(String, Vec<u8>)>> = BTreeMap::new();
    let mut root_manifest_bytes: Option<Vec<u8>> = None;

    for (rel, bytes) in staged_files {
        if rel == "manifest.json" {
            root_manifest_bytes = Some(bytes);
        } else if let Some(fab_rel) = rel.strip_prefix("fab/") {
            if fab_rel == fab_pdf_rel {
                fab_pdf_pair = Some((fab_rel.to_owned(), bytes));
            } else {
                fab_pairs.push((fab_rel.to_owned(), bytes));
            }
        } else if let Some(rest) = rel.strip_prefix("variants/")
            && let Some((slug, var_rel)) = rest.split_once('/')
        {
            variant_buckets
                .entry(slug.to_owned())
                .or_default()
                .push((var_rel.to_owned(), bytes));
        } else {
            found.push(readback::Mismatch {
                file: rel,
                at: None,
                written: "an unexpected archive entry".into(),
                design: "only fab/, variants/<slug>/, or manifest.json".into(),
            });
        }
    }

    // 1. Bare-board readback
    let bare_opts = bare_options_for(&request.options);
    found.extend(readback::check(
        &readback::Set {
            snapshot: &snapshot,
            options: &bare_opts,
            identity: &identity,
            drawing: None,
        },
        &fab_pairs,
        &mut |_| step(4, READING).is_ok(),
    )?);

    // 2. Bare-board fabrication PDF readback
    if let Some(fab_drawing) = &built.fab_drawing {
        let pdf_files: Vec<(String, Vec<u8>)> = fab_pdf_pair.into_iter().collect();
        found.extend(readback::check_fabrication_drawing(
            &readback::Set {
                snapshot: &snapshot,
                options: &request.options,
                identity: &identity,
                drawing: Some(fab_drawing),
            },
            &pdf_files,
        )?);
    } else if fab_pdf_pair.is_some() {
        found.push(readback::Mismatch {
            file: format!("fab/{fab_pdf_rel}"),
            at: None,
            written: "a fabrication drawing".into(),
            design: "drawings disabled".into(),
        });
    }

    // 3. Per-variant assembly CSV, manifest, and assembly PDF readback
    let var_asm_opts = FabricationOptions {
        outputs: Outputs {
            gerber: false,
            drill: false,
            assembly: true,
            drawings: false,
            odb: false,
            ipc2581: false,
        },
        ..request.options.clone()
    };
    for pkg in &built.packages {
        let slug = &pkg.summary.slug;
        let Some(bucket) = variant_buckets.remove(slug) else {
            found.push(readback::Mismatch {
                file: format!("variants/{slug}/"),
                at: None,
                written: "missing variant folder".into(),
                design: format!("variant '{}'", pkg.summary.name),
            });
            continue;
        };
        let mut asm_pairs = Vec::new();
        let mut asm_pdf_pair: Option<(String, Vec<u8>)> = None;
        let mut var_manifest_bytes: Option<Vec<u8>> = None;
        for (var_rel, bytes) in bucket {
            if var_rel == "manifest.json" {
                var_manifest_bytes = Some(bytes);
            } else if var_rel == asm_pdf_rel {
                asm_pdf_pair = Some((var_rel, bytes));
            } else {
                asm_pairs.push((var_rel, bytes));
            }
        }
        match var_manifest_bytes {
            Some(bytes) => match serde_json::from_slice::<VariantSummary>(&bytes) {
                Ok(parsed) if parsed == pkg.summary => {}
                Ok(_) => found.push(readback::Mismatch {
                    file: format!("variants/{slug}/manifest.json"),
                    at: None,
                    written: "a manifest that differs from the variant summary".into(),
                    design: format!("the summary of variant '{}'", pkg.summary.name),
                }),
                Err(e) => found.push(readback::Mismatch {
                    file: format!("variants/{slug}/manifest.json"),
                    at: None,
                    written: format!("unreadable JSON ({e})"),
                    design: "a valid VariantSummary".into(),
                }),
            },
            None => found.push(readback::Mismatch {
                file: format!("variants/{slug}/manifest.json"),
                at: None,
                written: "no manifest.json".into(),
                design: "the variant manifest".into(),
            }),
        }

        let var_proj = variants_archive::with_active_variant(snapshot.project(), pkg.variant_id);
        let var_snap = ProductionSnapshot::resolve(&var_proj, None)?;
        let var_found = readback::check(
            &readback::Set {
                snapshot: &var_snap,
                options: &var_asm_opts,
                identity: &identity,
                drawing: None,
            },
            &asm_pairs,
            &mut |_| step(4, READING).is_ok(),
        )?;
        for mut m in var_found {
            m.file = format!("variants/{slug}/{}", m.file);
            found.push(m);
        }
        if let Some(var_drawing) = &pkg.drawing {
            let pdf_files: Vec<(String, Vec<u8>)> = asm_pdf_pair.into_iter().collect();
            let pdf_found = readback::check_assembly_drawing(
                &readback::Set {
                    snapshot: &var_snap,
                    options: &request.options,
                    identity: &identity,
                    drawing: Some(var_drawing),
                },
                &pdf_files,
            )?;
            for mut m in pdf_found {
                m.file = format!("variants/{slug}/{}", m.file);
                found.push(m);
            }
        } else if asm_pdf_pair.is_some() {
            found.push(readback::Mismatch {
                file: format!("variants/{slug}/{asm_pdf_rel}"),
                at: None,
                written: "an assembly drawing".into(),
                design: "drawings disabled".into(),
            });
        }
    }
    for extra_slug in variant_buckets.keys() {
        found.push(readback::Mismatch {
            file: format!("variants/{extra_slug}/"),
            at: None,
            written: "an unexpected variant folder".into(),
            design: "no such variant".into(),
        });
    }

    // 4. Root manifest.json readback
    match root_manifest_bytes {
        Some(bytes) => match serde_json::from_slice::<VariantsManifest>(&bytes) {
            Ok(parsed) => {
                if parsed.project != identity.name
                    || parsed.guid != identity.guid
                    || parsed.revision != identity.revision
                    || parsed.fab_files != built.fab_names
                    || parsed.variants != built.variant_summaries
                {
                    found.push(readback::Mismatch {
                        file: "manifest.json".into(),
                        at: None,
                        written: format!(
                            "manifest rev '{}' ({} fab, {} variants)",
                            parsed.revision,
                            parsed.fab_files.len(),
                            parsed.variants.len()
                        ),
                        design: format!(
                            "manifest rev '{}' ({} fab, {} variants)",
                            identity.revision,
                            built.fab_names.len(),
                            built.variant_summaries.len()
                        ),
                    });
                }
            }
            Err(e) => found.push(readback::Mismatch {
                file: "manifest.json".into(),
                at: None,
                written: format!("unreadable JSON ({e})"),
                design: "a valid VariantsManifest".into(),
            }),
        },
        None => found.push(readback::Mismatch {
            file: "manifest.json".into(),
            at: None,
            written: "no root manifest.json".into(),
            design: "root manifest.json".into(),
        }),
    }

    timed("read back", start);
    if !found.is_empty() {
        return Err(Error::Document(readback::refusal(&found)));
    }

    // 5. Atomically release staged archive as folder or single ZIP.
    step(STEPS, "Saving")?;
    let start = Instant::now();
    staged.release(&request.output)?;
    timed("write", start);

    Ok(VariantsExportReport {
        preflight: report,
        output: request.output.display().to_string(),
        bare_board_files: built.bare_written,
        variants: built.variant_entries,
        files: built
            .all_files
            .iter()
            .map(|f| WrittenFile {
                name: f.name.clone(),
                group: f.group,
                description: f.description.clone(),
                bytes: f.bytes.len(),
            })
            .collect(),
        timings,
    })
}

/// Compute a deterministic SHA-256 hex fingerprint over the complete set of
/// mixed-panel inputs (every board's ID, prefix, copy count, and serialized
/// project contents, plus the [`MixedPanelSuggestRequest`]).
///
/// Any edit to a participating board, copy count, rail width, panel size limit,
/// or depanelization preference changes this fingerprint so stale plans are
/// refused at publish time.
pub fn mixed_panel_input_fingerprint(
    boards: &[MixedPanelBoard<'_>],
    request: &MixedPanelSuggestRequest,
) -> Result<String> {
    if boards.is_empty() {
        return Err(Error::Document(sparksmith_core::Error::Invalid(
            "fabrication.mixed_panel: at least one board is required".into(),
        )));
    }
    let mut by_id: BTreeMap<&str, &MixedPanelBoard<'_>> = BTreeMap::new();
    for b in boards {
        if by_id.insert(b.id, b).is_some() {
            return Err(Error::Document(sparksmith_core::Error::Invalid(format!(
                "fabrication.mixed_panel: duplicate board id '{}'",
                b.id
            ))));
        }
    }
    let req_bytes = serde_json::to_vec(request)
        .map_err(|e| Error::Invalid(format!("fabrication.mixed_panel: serialize request: {e}")))?;
    let mut hasher = Sha256::new();
    hasher.update(b"sparksmith mixed-panel input 1\0");
    hasher.update((req_bytes.len() as u64).to_le_bytes());
    hasher.update(&req_bytes);
    for (id, board) in by_id {
        let proj_bytes = serde_json::to_vec(board.project).map_err(|e| {
            Error::Invalid(format!(
                "fabrication.mixed_panel: serialize board '{id}': {e}"
            ))
        })?;
        hasher.update((id.len() as u64).to_le_bytes());
        hasher.update(id.as_bytes());
        hasher.update((board.prefix.len() as u64).to_le_bytes());
        hasher.update(board.prefix.as_bytes());
        hasher.update(board.count.to_le_bytes());
        hasher.update((proj_bytes.len() as u64).to_le_bytes());
        hasher.update(&proj_bytes);
    }
    let digest = hasher.finalize();
    Ok(digest.iter().map(|b| format!("{b:02x}")).collect())
}

/// Compute a revision-bound [`MixedPanelPlan`] for `boards` and `request`.
pub fn plan_mixed_panel(
    boards: &[MixedPanelBoard<'_>],
    request: &MixedPanelSuggestRequest,
) -> Result<MixedPanelPlan> {
    let input_fingerprint = mixed_panel_input_fingerprint(boards, request)?;
    let core_inputs: Vec<MixedBoardInput<'_>> =
        boards.iter().map(MixedPanelBoard::as_core_input).collect();
    let suggestion = mixed_panel::suggest_mixed(&core_inputs, request)?;
    Ok(MixedPanelPlan {
        input_fingerprint,
        request: request.clone(),
        suggestion,
    })
}

/// Single atomic staged mixed-panel publisher shared by desktop, assembly UI,
/// and CLI:
///
/// 1. Validates the destination path (`check_output`: never overwrites an
///    existing non-empty folder or existing ZIP).
/// 2. Verifies `request.plan` matches the current board inputs and counts via
///    [`mixed_panel_input_fingerprint`] (refusing stale plans!).
/// 3. Resolves each participating board against `request.profile` and runs the
///    real [`preflight::check`], refusing export when any board has unwaived
///    blocking errors (never returning a dummy default preflight report).
/// 4. Generates all mixed-panel outputs (Gerbers, per-span Excellon drills,
///    unified CPL/BOM, optional multi-step ODB++, and `{stem}-panel-spec.json`)
///    with a deterministic content-derived release identity.
/// 5. Stages ALL files into a hidden temp folder beside the destination (or
///    in-memory ZIP), runs full [`readback::check_mixed_panel`] BEFORE commit,
///    and atomically moves the staged release into place — so any mid-export
///    error leaves any existing destination completely untouched.
pub fn export_mixed_panel_staged(
    request: &MixedPanelExportRequest<'_>,
    checks: &sparksmith_core::layout::CheckSettings,
    progress: &mut dyn FnMut(Progress) -> ControlFlow<()>,
) -> Result<MixedPanelExportResult> {
    let mut timings = Vec::new();
    let mut timed = |step: &str, start: Instant| {
        timings.push(Timing {
            step: step.into(),
            ms: start.elapsed().as_secs_f64() * 1000.0,
        });
    };
    let mut step = |step: usize, label: &'static str| -> Result<()> {
        let total = STEPS;
        match progress(Progress { step, total, label }) {
            ControlFlow::Continue(()) if !sparksmith_generators::cancel::requested() => Ok(()),
            _ => Err(Error::Document(readback::stopped())),
        }
    };

    ReleasePlan::resolve(ReleaseKind::MixedPanel, request.options.outputs)?;
    check_output(&request.output, request.zip)?;
    let valid_stem = !request.stem.is_empty()
        && request.stem.len() <= 64
        && request
            .stem
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_');
    if !valid_stem {
        return Err(Error::Document(sparksmith_core::Error::Invalid(
            "fabrication.base_name: use letters, digits, - and _ (at most 64)".into(),
        )));
    }

    // 1. Validate plan freshness against exact current board inputs and counts.
    let actual_fingerprint = mixed_panel_input_fingerprint(request.boards, &request.plan.request)?;
    if actual_fingerprint != request.plan.input_fingerprint {
        return Err(Error::Document(sparksmith_core::Error::Conflict(
            "fabrication.mixed_panel_stale: the mixed-panel plan does not match the current boards, counts, or panel limits; recalculate the plan before export".into(),
        )));
    }
    let resolved = &request.plan.suggestion.resolved;
    if resolved.boards.len() != request.boards.len() {
        return Err(Error::Document(sparksmith_core::Error::Conflict(
            "fabrication.mixed_panel_stale: the mixed-panel plan board list does not match the current boards".into(),
        )));
    }
    for board in request.boards {
        let Some(meta) = resolved.boards.get(board.id) else {
            return Err(Error::Document(sparksmith_core::Error::Conflict(format!(
                "fabrication.mixed_panel_stale: board '{}' is missing from the mixed-panel plan",
                board.id
            ))));
        };
        if meta.copy_count != board.count as usize {
            return Err(Error::Document(sparksmith_core::Error::Conflict(format!(
                "fabrication.mixed_panel_stale: board '{}' count changed ({} vs planned {}); recalculate the plan before export",
                board.id, board.count, meta.copy_count
            ))));
        }
    }

    // 2. Run real preflight checks on every participating board.
    step(1, "Checking participating boards")?;
    let start = Instant::now();
    let mut resolved_projects: Vec<(String, Project)> = Vec::with_capacity(request.boards.len());
    let mut board_preflights: BTreeMap<String, PreflightReport> = BTreeMap::new();
    let mut combined = PreflightReport::default();

    for board in request.boards {
        let snapshot = ProductionSnapshot::resolve(board.project, request.profile.as_ref())?;
        let board_report = preflight::check(&snapshot, board.drafts, checks)?;
        combined.errors += board_report.errors;
        combined.warnings += board_report.warnings;
        combined.waived += board_report.waived;
        combined.blocking += board_report.blocking;
        for mut item in board_report.items.clone() {
            item.key = format!("{}:{}", board.id, item.key);
            item.title = format!("[{}] {}", board.id, item.title);
            combined.items.push(item);
        }
        if combined.profile.is_empty() && !board_report.profile.is_empty() {
            combined.profile = board_report.profile.clone();
        }
        board_preflights.insert(board.id.to_owned(), board_report);
        resolved_projects.push((board.id.to_owned(), snapshot.project().clone()));
    }
    timed("preflight", start);

    if !combined.ready() {
        return Err(Error::Document(sparksmith_core::Error::Conflict(format!(
            "fabrication.blocked: {} unwaived error{} across the mixed-panel boards; fix or waive {} before export",
            combined.blocking,
            if combined.blocking == 1 { "" } else { "s" },
            if combined.blocking == 1 { "it" } else { "them" },
        ))));
    }

    // 3. Generate mixed-panel files with deterministic release identity.
    step(2, "Making mixed-panel Gerber, drill, and assembly files")?;
    let start = Instant::now();
    let project_refs: BTreeMap<String, &Project> = resolved_projects
        .iter()
        .map(|(id, p)| (id.clone(), p))
        .collect();
    let gen_options = FabricationOptions {
        base_name: Some(request.stem.clone()),
        ..request.options.clone()
    };
    #[cfg_attr(not(any(test, feature = "seeded-faults")), allow(unused_mut))]
    let (identity, mut files) = mixed_panel::generate_mixed_panel_set(
        &project_refs,
        resolved,
        &request.plan.suggestion.spec,
        &gen_options,
        &request.stem,
    )?;
    #[cfg(any(test, feature = "seeded-faults"))]
    seeded::apply(&request.output, &mut files);
    timed("generate", start);

    // 4. Stage ALL files into temp dir beside destination (or ZIP in memory)
    // and run full readback verification BEFORE commit.
    const READING: &str = "Reading mixed-panel files back";
    step(3, "Staging mixed-panel files")?;
    let start = Instant::now();
    let staged = Staged::of(&request.output, request.zip, &files)?;
    let written = staged.files()?;
    timed("stage", start);

    step(4, READING)?;
    let start = Instant::now();
    let found = readback::check_mixed_panel(
        &project_refs,
        resolved,
        &gen_options,
        &identity,
        &request.stem,
        &written,
        &mut |_| step(4, READING).is_ok(),
    )?;
    timed("read back", start);
    if !found.is_empty() {
        return Err(Error::Document(readback::refusal(&found)));
    }

    // 5. Atomically publish into the destination.
    step(STEPS, "Saving mixed-panel release")?;
    let start = Instant::now();
    staged.release(&request.output)?;
    timed("write", start);

    let report = ExportReport {
        preflight: combined,
        output: request.output.display().to_string(),
        files: files
            .iter()
            .map(|f| WrittenFile {
                name: f.name.clone(),
                group: f.group,
                description: f.description.clone(),
                bytes: f.bytes.len(),
            })
            .collect(),
        timings,
    };
    Ok(MixedPanelExportResult {
        report,
        board_preflights,
        input_fingerprint: actual_fingerprint,
        revision: identity.revision,
    })
}

/// A ZIP must be a new `.zip` file; a folder must be new or empty, and not
/// write-protected. No file is replaced, write-protected or not.
fn check_output(output: &Path, zip: bool) -> Result<()> {
    if zip {
        if output.extension().and_then(|e| e.to_str()) != Some("zip") {
            return Err(Error::Invalid(
                "fabrication.output: a ZIP output needs a .zip file name".into(),
            ));
        }
        if output.try_exists()? {
            return Err(Error::Invalid(format!(
                "fabrication.output: {} exists; choose a new file",
                output.display()
            )));
        }
        return Ok(());
    }
    // What to do comes first: a card or a toast may show only the start.
    if output.try_exists()? && (!output.is_dir() || std::fs::read_dir(output)?.next().is_some()) {
        return Err(Error::Invalid(format!(
            "fabrication.output: choose a new folder; {} already holds files, which are never replaced",
            output.display()
        )));
    }
    if crate::persistence::write_protected(output) {
        return Err(Error::WriteProtected(crate::persistence::shown(output)));
    }
    // The folder it is made in.
    let folder = existing_folder(output)?;
    if folder.is_dir() && crate::persistence::write_protected(folder) {
        return Err(protected_folder(folder));
    }
    Ok(())
}

/// A folder nothing may be written in, in words.
fn protected_folder(folder: &Path) -> Error {
    Error::Invalid(format!(
        "fabrication.output: choose another folder; {} is write-protected, so nothing can be written in it",
        folder.display()
    ))
}

/// The nearest folder of `output` that exists: where its files are staged.
fn existing_folder(output: &Path) -> Result<&Path> {
    let mut parent = folder_of(output);
    while !parent.try_exists()? && parent != Path::new(".") {
        parent = folder_of(parent);
    }
    Ok(parent)
}

/// A set made and not released: dropped, it leaves nothing.
enum Staged {
    /// In a hidden folder beside the output, with the permissions the output
    /// folder it replaces has.
    Folder {
        folder: tempfile::TempDir,
        #[cfg(unix)]
        existing: Option<u32>,
    },
    Zip(Vec<u8>),
}

impl Staged {
    fn of(output: &Path, zip: bool, files: &[FabFile]) -> Result<Self> {
        if zip {
            return Ok(Self::Zip(zipped(files)?));
        }
        stage_folder(output, files)
    }

    /// Every file as it would be released, read from where it is staged
    /// (walking nested subdirectories for multi-variant archives).
    fn files(&self) -> Result<Vec<(String, Vec<u8>)>> {
        let mut out = Vec::new();
        match self {
            Self::Folder { folder, .. } => {
                collect_staged_dir(folder.path(), String::new(), &mut out)?;
                out.sort();
            }
            Self::Zip(bytes) => {
                let broken =
                    |e: zip::result::ZipError| Error::Invalid(format!("fabrication.zip: {e}"));
                let mut archive =
                    zip::ZipArchive::new(Cursor::new(bytes.as_slice())).map_err(broken)?;
                for k in 0..archive.len() {
                    let mut file = archive.by_index(k).map_err(broken)?;
                    let name = file.name().map_err(broken)?.into_owned();
                    let mut bytes = Vec::new();
                    file.read_to_end(&mut bytes)?;
                    out.push((name, bytes));
                }
            }
        }
        Ok(out)
    }

    /// Move the files to the output: complete or not at all.
    fn release(self, output: &Path) -> Result<()> {
        match self {
            Self::Zip(bytes) => write_zip(output, &bytes),
            Self::Folder {
                folder,
                #[cfg(unix)]
                existing,
            } => {
                #[cfg(unix)]
                if let Some(existing) = existing {
                    use std::os::unix::fs::PermissionsExt;
                    let mode = std::fs::Permissions::from_mode(existing);
                    std::fs::set_permissions(folder.path(), mode)?;
                }
                std::fs::create_dir_all(folder_of(output))?;
                let staged = folder.keep();
                if let Err(error) = move_into_place(&staged, output) {
                    let _ = std::fs::remove_dir_all(&staged);
                    return Err(error.into());
                }
                Ok(())
            }
        }
    }
}

/// Recursively collect every staged file under `dir` with `/`-separated relative paths.
fn collect_staged_dir(dir: &Path, prefix: String, out: &mut Vec<(String, Vec<u8>)>) -> Result<()> {
    for entry in std::fs::read_dir(dir)? {
        let entry = entry?;
        let name = entry.file_name().to_string_lossy().into_owned();
        let rel = if prefix.is_empty() {
            name
        } else {
            format!("{prefix}/{name}")
        };
        let path = entry.path();
        if entry.file_type()?.is_dir() {
            collect_staged_dir(&path, rel, out)?;
        } else {
            out.push((rel, std::fs::read(&path)?));
        }
    }
    Ok(())
}

/// The folder `path` is in.
fn folder_of(path: &Path) -> &Path {
    path.parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."))
}

/// Write every file into a hidden temporary folder.
fn stage_folder(output: &Path, files: &[FabFile]) -> Result<Staged> {
    // Beside the output, or above it where that folder is not made yet: a
    // refused set leaves no folder behind.
    let parent = existing_folder(output)?;
    let mut builder = tempfile::Builder::new();
    builder.prefix(".sparksmith-fab-");
    // tempfile's folders are owner-only. The output folder gets the usual
    // permissions (0777 less the umask), or keeps those of the empty
    // folder it replaces.
    #[cfg(unix)]
    let existing = {
        use std::os::unix::fs::PermissionsExt;
        let existing = match std::fs::metadata(output) {
            Ok(meta) => Some(meta.permissions().mode() & 0o777),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
            Err(error) => return Err(error.into()),
        };
        builder.permissions(std::fs::Permissions::from_mode(
            existing.map_or(0o777, |_| 0o700),
        ));
        existing
    };
    // A folder that refuses the staging folder is write-protected to this
    // person, whatever its mode says.
    let staging = builder.tempdir_in(parent).map_err(|e| match e.kind() {
        std::io::ErrorKind::PermissionDenied => protected_folder(parent),
        _ => e.into(),
    })?;
    for file in files {
        let rel = Path::new(&file.name);
        if rel.is_absolute()
            || rel
                .components()
                .any(|c| matches!(c, std::path::Component::ParentDir))
        {
            return Err(Error::Invalid(format!(
                "fabrication.output: invalid file path '{}'",
                file.name
            )));
        }
        let path = staging.path().join(rel);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let mut f = std::fs::File::create(&path)?;
        f.write_all(&file.bytes)?;
        f.sync_all()?;
    }
    Ok(Staged::Folder {
        folder: staging,
        #[cfg(unix)]
        existing,
    })
}

/// Rename `staged` to `output`. On Unix the rename itself replaces an
/// empty folder the user chose, so a failed rename leaves that folder as
/// it was. Windows refuses to rename over a folder: there the empty folder
/// is removed only after that refusal, and made again if the second rename
/// fails too.
fn move_into_place(staged: &Path, output: &Path) -> std::io::Result<()> {
    match std::fs::rename(staged, output) {
        Err(_)
            if cfg!(windows) && output.is_dir() && std::fs::read_dir(output)?.next().is_none() =>
        {
            std::fs::remove_dir(output)?;
            std::fs::rename(staged, output).inspect_err(|_| {
                let _ = std::fs::create_dir(output);
            })
        }
        other => other,
    }
}

/// One ZIP, entries in set order with a fixed timestamp, so the same set
/// gives the same archive.
fn zipped(files: &[FabFile]) -> Result<Vec<u8>> {
    let mut zip = zip::ZipWriter::new(Cursor::new(Vec::new()));
    let options = zip::write::SimpleFileOptions::default()
        .compression_method(zip::CompressionMethod::Deflated)
        .last_modified_time(zip::DateTime::default())
        .unix_permissions(0o644)
        .system(zip::System::Unix);
    for file in files {
        zip.start_file(file.name.as_str(), options)
            .map_err(|e| Error::Invalid(format!("fabrication.zip: {e}")))?;
        zip.write_all(&file.bytes)?;
    }
    let archive = zip
        .finish()
        .map_err(|e| Error::Invalid(format!("fabrication.zip: {e}")))?;
    Ok(archive.into_inner())
}

/// Write one ZIP atomically. The archive is created, never replaced: a file
/// that appears at `output` after the export's own check is kept and the
/// export is refused (review finding 9).
fn write_zip(output: &Path, archive: &[u8]) -> Result<()> {
    let created = crate::persistence::atomic_create_with(output, |target| {
        target.write_all(archive)?;
        Ok(())
    });
    match created {
        Err(Error::Io(error)) if error.kind() == std::io::ErrorKind::AlreadyExists => {
            Err(Error::Invalid(format!(
                "fabrication.output: {} exists; choose a new file",
                output.display()
            )))
        }
        other => other,
    }
}

/// A fabrication profile by id from the user's library
/// (`UserDirs::config/fab-profiles/`) or the shipped library.
pub fn resolve_profile(id: &str) -> Result<RuleProfile> {
    let dirs = crate::settings::UserDirs::from_env()?;
    crate::rule_profiles::ProfileLibrary::from_dirs(&dirs)?.get(id)
}

/// Every installed fab profile (the user's, then the shipped ones no user
/// profile replaces) and every fabricator record (the user's over the
/// shipped ones): what profile suggestions check a board under
/// (`fabrication.profile_suggestions`).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Installed {
    pub profiles: Vec<RuleProfile>,
    pub fabricators: Vec<sparksmith_core::rules::Fabricator>,
}

/// [`Installed`] of the user folders `dirs` over the located shipped
/// library.
pub fn installed(dirs: &crate::settings::UserDirs) -> Result<Installed> {
    let listing = crate::rule_profiles::ProfileLibrary::from_dirs(dirs)?.list()?;
    Ok(Installed {
        profiles: listing
            .profiles
            .into_iter()
            .chain(listing.builtins)
            .collect(),
        fabricators: crate::fabricators::FabricatorLibrary::from_dirs(dirs)?
            .list()?
            .fabricators,
    })
}

/// [`installed`] of the user folders the environment names.
pub fn installed_from_env() -> Result<Installed> {
    installed(&crate::settings::UserDirs::from_env()?)
}

/// Faults seeded into a set before it is read back, to show in tests that
/// every way to export refuses them. Never in a shipped build: the feature
/// is enabled by dev-dependencies only.
#[cfg(any(test, feature = "seeded-faults"))]
pub mod seeded {
    use super::{FabFile, Path, PathBuf};
    use std::sync::{Mutex, PoisonError};

    /// What a fault does to the files.
    pub type Fault = Box<dyn Fn(&mut Vec<FabFile>) + Send>;

    static FAULTS: Mutex<Vec<(PathBuf, Fault)>> = Mutex::new(Vec::new());

    /// Seed `fault` into every later export to `output`.
    pub fn seed(output: &Path, fault: Fault) {
        FAULTS
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push((output.to_owned(), fault));
    }

    pub(super) fn apply(output: &Path, files: &mut Vec<FabFile>) {
        let faults = FAULTS.lock().unwrap_or_else(PoisonError::into_inner);
        for (_, fault) in faults.iter().filter(|(path, _)| path == output) {
            fault(files);
        }
    }

    /// A fault that changes the text of the file whose name ends so.
    pub fn edit(suffix: &'static str, change: fn(&str) -> String) -> Fault {
        Box::new(move |files| {
            for file in files.iter_mut().filter(|f| f.name.ends_with(suffix)) {
                let text: String = file.bytes.iter().map(|b| char::from(*b)).collect();
                let changed = change(&text);
                file.bytes = changed
                    .chars()
                    .filter_map(|c| u8::try_from(u32::from(c)).ok())
                    .collect();
            }
        })
    }

    /// `line`'s number after `axis` (in the units it is written in) changed
    /// by `by`.
    pub fn moved(line: &str, axis: char, by: f64) -> String {
        let Some(at) = line.find(axis) else {
            return line.to_owned();
        };
        let rest = &line[at + 1..];
        let end = rest
            .find(|c: char| !(c.is_ascii_digit() || c == '-' || c == '.'))
            .unwrap_or(rest.len());
        let value: f64 = rest[..end].parse().unwrap_or(0.0);
        let value = if rest[..end].contains('.') {
            format!("{:.3}", value + by)
        } else {
            format!("{}", (value + by).round() as i64)
        };
        format!("{}{axis}{value}{}", &line[..at], &rest[end..])
    }

    /// The first line of `text` that `pick` takes, changed (`None` drops it).
    pub fn first(
        text: &str,
        pick: impl Fn(&str) -> bool,
        change: impl Fn(&str) -> Option<String>,
    ) -> String {
        let mut done = false;
        let mut out = String::new();
        for line in text.split_inclusive('\n') {
            let body = line.trim_end_matches('\n');
            if !done && pick(body) {
                done = true;
                if let Some(changed) = change(body) {
                    out.push_str(&changed);
                    out.push('\n');
                }
            } else {
                out.push_str(line);
            }
        }
        out
    }

    /// The last line of `text` that `pick` takes, changed.
    pub fn last(
        text: &str,
        pick: impl Fn(&str) -> bool,
        change: impl Fn(&str) -> String,
    ) -> String {
        let mut lines: Vec<String> = text.lines().map(str::to_owned).collect();
        if let Some(line) = lines.iter_mut().rev().find(|l| pick(l)) {
            *line = change(line);
        }
        lines.join("\n") + "\n"
    }

    /// The faults of every kind of file: what each is, the file it is in.
    pub fn faults() -> Vec<(&'static str, &'static str, Fault)> {
        vec![
            (
                "a pad moved by 0.05 mm",
                "copper-l1-top.gbr",
                edit("copper-l1-top.gbr", |t| {
                    last(
                        t,
                        |l| l.starts_with('X') && l.ends_with("D03*"),
                        |l| moved(l, 'X', 50_000.0),
                    )
                }),
            ),
            (
                "an aperture of another size",
                "copper-l1-top.gbr",
                edit("copper-l1-top.gbr", |t| {
                    first(
                        t,
                        |l| l.starts_with("%ADD") && l.contains("C,"),
                        |l| Some(l.replacen("C,", "C,1", 1)),
                    )
                }),
            ),
            (
                "a track on another net",
                "copper-l1-top.gbr",
                edit("copper-l1-top.gbr", |t| {
                    first(
                        t,
                        |l| l.starts_with("%TO.N,"),
                        |_| Some("%TO.N,WRONG*%".into()),
                    )
                }),
            ),
            (
                "the outer layers swapped",
                "copper-l1-top.gbr",
                Box::new(|files| {
                    let at = |end: &str| files.iter().position(|f| f.name.ends_with(end));
                    if let (Some(i), Some(j)) = (at("copper-l1-top.gbr"), at("-bottom.gbr")) {
                        let bytes = files[i].bytes.clone();
                        files[i].bytes = files[j].bytes.clone();
                        files[j].bytes = bytes;
                    }
                }),
            ),
            (
                "a mask opening missing",
                "mask-top.gbr",
                edit("mask-top.gbr", |t| {
                    first(t, |l| l.ends_with("D03*"), |_| None)
                }),
            ),
            (
                "a paste opening moved by 0.05 mm",
                "paste-top.gbr",
                edit("paste-top.gbr", |t| {
                    first(
                        t,
                        |l| l.starts_with('X') && l.ends_with("D03*"),
                        |l| Some(moved(l, 'Y', 50_000.0)),
                    )
                }),
            ),
            (
                "a legend line missing",
                "legend-top.gbr",
                edit("legend-top.gbr", |t| {
                    first(t, |l| l.starts_with('X') && l.ends_with("D01*"), |_| None)
                }),
            ),
            (
                "the profile moved at one corner by 0.1 mm",
                "profile.gbr",
                edit("profile.gbr", |t| {
                    first(
                        t,
                        |l| l.starts_with('X') && l.ends_with("D01*"),
                        |l| Some(moved(l, 'X', 100_000.0)),
                    )
                }),
            ),
            (
                "a drill of another size",
                "-plated.drl",
                edit("-plated.drl", |t| {
                    first(
                        t,
                        |l| l.starts_with('T') && l.contains('C'),
                        |l| Some(moved(l, 'C', 0.05)),
                    )
                }),
            ),
            (
                "a hole missing",
                "-plated.drl",
                edit("-plated.drl", |t| {
                    first(t, |l| l.starts_with('X') && !l.contains("G85"), |_| None)
                }),
            ),
            (
                "a hole moved by 0.02 mm",
                "-plated.drl",
                edit("-plated.drl", |t| {
                    first(t, |l| l.starts_with('X'), |l| Some(moved(l, 'Y', 0.02)))
                }),
            ),
            (
                "plated holes called non-plated",
                "-plated.drl",
                edit("-plated.drl", |t| t.replace("Plated,1,", "NonPlated,1,")),
            ),
            (
                "a tool's count in the drill table",
                "drill-table.txt",
                edit("drill-table.txt", |t| {
                    first(
                        t,
                        |l| l.starts_with("T1 "),
                        |l| Some(l.replace(" plated ", " non-plated ")),
                    )
                }),
            ),
            (
                "a symbol missing on the drill map",
                "drill-map.gbr",
                Box::new(|files| {
                    for file in files
                        .iter_mut()
                        .filter(|f| f.name.ends_with("drill-map.gbr"))
                    {
                        // The last line drawn is of the last hole's symbol.
                        let text = String::from_utf8_lossy(&file.bytes).into_owned();
                        let mut lines: Vec<&str> = text.lines().collect();
                        if let Some(k) = lines.iter().rposition(|l| l.ends_with("D01*")) {
                            lines.remove(k);
                        }
                        file.bytes = (lines.join("\n") + "\n").into_bytes();
                    }
                }),
            ),
            (
                "another board thickness",
                ".gbrjob",
                edit(".gbrjob", |t| {
                    t.replacen("\"BoardThickness\": ", "\"BoardThickness\": 1", 1)
                }),
            ),
            (
                "another layer count",
                ".gbrjob",
                edit(".gbrjob", |t| {
                    t.replacen("\"LayerNumber\": ", "\"LayerNumber\": 1", 1)
                }),
            ),
            (
                "a part turned by a quarter",
                "pos-top.csv",
                edit("pos-top.csv", |t| {
                    first(
                        t,
                        |l| l.ends_with(",Top"),
                        |l| {
                            let (head, _) = l.rsplit_once(',')?;
                            let (head, angle) = head.rsplit_once(',')?;
                            let angle: f64 = angle.parse().ok()?;
                            Some(format!(
                                "{head},{:.3},Top",
                                (angle + 90.0).rem_euclid(360.0)
                            ))
                        },
                    )
                }),
            ),
            (
                "a part missing from the bill of materials",
                "bom-parts.csv",
                edit("bom-parts.csv", |t| {
                    first(t, |l| !l.starts_with("Designator,"), |_| None)
                }),
            ),
            (
                "a line of the bill of materials missing",
                "bom.csv",
                edit("bom.csv", |t| {
                    first(t, |l| !l.starts_with("Line,"), |_| None)
                }),
            ),
            (
                "another release on the drawing",
                "fabrication.pdf",
                Box::new(|files| {
                    for file in files
                        .iter_mut()
                        .filter(|f| f.name.ends_with("fabrication.pdf"))
                    {
                        // A run of sixteen hexadecimal digits: the release.
                        let hex = |w: &[u8]| {
                            w[0] == b'('
                                && w[17] == b')'
                                && w[1..17].iter().all(u8::is_ascii_hexdigit)
                        };
                        if let Some(k) = file.bytes.windows(18).position(hex) {
                            file.bytes[k + 1] = if file.bytes[k + 1] == b'0' {
                                b'1'
                            } else {
                                b'0'
                            };
                        }
                    }
                }),
            ),
            (
                "a file cut short",
                "assembly.pdf",
                Box::new(|files| {
                    for file in files
                        .iter_mut()
                        .filter(|f| f.name.ends_with("assembly.pdf"))
                    {
                        file.bytes.truncate(file.bytes.len() / 2);
                    }
                }),
            ),
            (
                "a layer missing",
                "profile.gbr",
                Box::new(|files| files.retain(|f| !f.name.ends_with("profile.gbr"))),
            ),
            (
                "a file that is not one of the board's",
                "copper-l9-inner8.gbr",
                Box::new(|files| {
                    if let Some(mut file) = files.first().cloned() {
                        file.name = file.name.replace("l1-top", "l9-inner8");
                        files.push(file);
                    }
                }),
            ),
        ]
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sparksmith_core::fabrication::ReleaseCapabilities;

    fn request(output: &Path, zip: bool) -> ExportRequest {
        ExportRequest {
            output: output.to_owned(),
            zip,
            profile: None,
            options: FabricationOptions {
                base_name: Some("b".into()),
                ..Default::default()
            },
        }
    }

    fn run(project: &Project, output: &Path, zip: bool) -> Result<ExportReport> {
        export(
            project,
            &Default::default(),
            &request(output, zip),
            &Default::default(),
            &mut |_| ControlFlow::Continue(()),
        )
    }

    /// Nothing is left of a refused export: no output, no staging folder.
    fn assert_nothing(dir: &Path, what: &str) -> Result<()> {
        let left: Vec<_> = std::fs::read_dir(dir)?.collect();
        assert!(left.is_empty(), "{what}: {left:?}");
        Ok(())
    }

    /// The read-back releases what is the design: a folder and a ZIP of the
    /// showcase, under every placement convention and without some outputs.
    #[test]
    fn a_set_that_is_the_design_is_released() -> Result<()> {
        use sparksmith_core::fabrication::{
            BottomRotation, Outputs, PlacementConvention, PlacementOrigin, RotationOffset,
        };
        let project = sparksmith_core::Engine::showcase()?.project().clone();
        let dir = tempfile::tempdir()?;
        // In folders that are not made yet.
        for (out, zip) in [("a/b/fab", false), ("c/d/fab.zip", true)] {
            let output = dir.path().join(out);
            if let Some(parent) = output.parent().filter(|_| zip) {
                std::fs::create_dir_all(parent)?;
            }
            let report = run(&project, &output, zip)?;
            assert!(report.timings.iter().any(|t| t.step == "read back"));
            assert!(output.exists());
        }
        let placement = PlacementConvention {
            origin: PlacementOrigin::OutlineLowerLeft,
            bottom: BottomRotation::ViewedFromBottom,
            mirror_bottom_x: true,
            rotation_offsets: vec![RotationOffset {
                package: "*".into(),
                degrees: 90.0,
            }],
        };
        let outputs = |gerber, drill, assembly, drawings| Outputs {
            gerber,
            drill,
            assembly,
            drawings,
            odb: false,
            ipc2581: false,
        };
        for (k, outputs) in [
            outputs(true, true, true, true),
            outputs(true, false, false, false),
            outputs(false, true, false, false),
            outputs(false, false, true, false),
            outputs(false, false, false, true),
        ]
        .into_iter()
        .enumerate()
        {
            let mut request = request(&dir.path().join(format!("{k}")), false);
            request.options.placement = placement.clone();
            request.options.outputs = outputs;
            request.options.creation_date = Some("2026-11-24T00:00:00Z".into());
            export(
                &project,
                &Default::default(),
                &request,
                &Default::default(),
                &mut |_| ControlFlow::Continue(()),
            )?;
        }
        Ok(())
    }

    /// Regression for FAB-04: under the default `ViewedFromTop` bottom-side
    /// convention, a package rotation offset is specified in the component's
    /// own view and must be subtracted on bottom parts in BOTH writer and
    /// read-back verifier so single-board export passes verification.
    #[test]
    fn bottom_viewed_from_top_with_rotation_offset_passes_readback() -> Result<()> {
        use sparksmith_core::fabrication::{
            BottomRotation, Outputs, PlacementConvention, PlacementOrigin, RotationOffset,
            assembly,
        };
        let project = sparksmith_core::Engine::showcase()?.project().clone();
        let base_rows = assembly::rows(
            &project,
            &PlacementConvention {
                origin: PlacementOrigin::BoardOrigin,
                bottom: BottomRotation::ViewedFromTop,
                mirror_bottom_x: false,
                rotation_offsets: Vec::new(),
            },
        )?;
        let r3_base = base_rows
            .iter()
            .find(|r| r.designator == "R3" && r.side == sparksmith_core::model::Layer::Bottom)
            .ok_or_else(|| Error::Invalid("showcase must have bottom part R3".into()))?;

        let dir = tempfile::tempdir()?;
        let out_dir = dir.path().join("fab-offset-top-view");
        let mut req = request(&out_dir, false);
        req.options.placement = PlacementConvention {
            origin: PlacementOrigin::BoardOrigin,
            bottom: BottomRotation::ViewedFromTop,
            mirror_bottom_x: false,
            rotation_offsets: vec![RotationOffset {
                package: "*".into(),
                degrees: 90.0,
            }],
        };
        req.options.outputs = Outputs {
            gerber: false,
            drill: false,
            assembly: true,
            drawings: false,
            odb: false,
            ipc2581: false,
        };
        req.options.creation_date = Some("2026-11-24T00:00:00Z".into());
        let report = export(
            &project,
            &Default::default(),
            &req,
            &Default::default(),
            &mut |_| ControlFlow::Continue(()),
        )?;
        assert!(report.timings.iter().any(|t| t.step == "read back"));

        let pos_bottom_path = std::fs::read_dir(&out_dir)?
            .filter_map(|e| e.ok().map(|e| e.path()))
            .find(|p| {
                p.file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(|n| n.ends_with("-pos-bottom.csv"))
            })
            .ok_or_else(|| Error::Invalid("expected pos-bottom.csv".into()))?;
        let csv = std::fs::read_to_string(pos_bottom_path)?;
        let r3_line = csv
            .lines()
            .find(|l| l.starts_with("R3,"))
            .ok_or_else(|| Error::Invalid("expected R3 in pos-bottom.csv".into()))?;
        let cols: Vec<&str> = r3_line.split(',').collect();
        let written_deg: f64 = cols
            .get(5)
            .ok_or_else(|| Error::Invalid("rotation column".into()))?
            .parse()
            .map_err(|e: std::num::ParseFloatError| Error::Invalid(e.to_string()))?;
        let expected_deg = (r3_base.rotation_deg - 90.0).rem_euclid(360.0);
        let diff = (written_deg - expected_deg).rem_euclid(360.0);
        assert!(
            diff.min(360.0 - diff) < 0.01,
            "expected R3 bottom ViewedFromTop rotation {expected_deg:.3}, got {written_deg:.3}"
        );
        Ok(())
    }

    /// Copper off the board, as an import keeps it: refused until it is
    /// accepted, then released with the drawings, read back as it is.
    #[test]
    fn copper_off_the_board_is_released_only_once_it_is_accepted() -> Result<()> {
        use sparksmith_core::Operation;
        use sparksmith_core::fabrication::{FabricationCommand, preflight};
        use sparksmith_core::model::{CopperLayer, Track};
        use sparksmith_core::units::{Nm, PointNm};
        let mut file = sparksmith_core::Engine::showcase()?.to_file();
        let net = file.project.tracks[0].net;
        let [width, height] = file.project.board_size.to_mm_f64();
        for (start, end) in [
            ([width - 1.0, height + 2.0], [width + 8.0, height + 5.0]),
            ([-9.0, -4.0], [-3.0, -4.0]),
        ] {
            let id = file.project.next_id;
            file.project.next_id += 1;
            file.project.tracks.push(Track {
                id,
                net,
                start: PointNm::from_mm_f64_rounded(start)?,
                end: PointNm::from_mm_f64_rounded(end)?,
                width_nm: Nm::from_mm_f64_rounded(0.4)?,
                layer: CopperLayer::Top,
                arc: None,
                locked: false,
                teardrop: Default::default(),
            });
        }
        let mut engine = sparksmith_core::Engine::from_file(file)?;
        engine.refill_stale()?;
        let dir = tempfile::tempdir()?;
        let output = dir.path().join("fab");
        let refused = run(engine.project(), &output, false);
        let text = refused.err().map(|e| e.to_string()).unwrap_or_default();
        assert!(text.starts_with("4 unwaived errors"), "{text}");
        assert_nothing(dir.path(), "refused")?;
        let report = preflight::report(
            engine.project(),
            engine.drafts(),
            None,
            engine.check_settings(),
        )?;
        let keys: Vec<String> = report
            .items
            .iter()
            .filter(|i| i.blocks())
            .map(|i| i.key.clone())
            .collect();
        engine.apply(
            engine.revision(),
            Operation::Fabrication(FabricationCommand::Waive {
                keys,
                reason: "a coupon in the frame".into(),
                profile: None,
            }),
        )?;
        run(engine.project(), &output, false)?;
        // Whole, at its place: not cut at the outline.
        let copper = std::fs::read_to_string(output.join("b-copper-l1-top.gbr"))?;
        let place = |[x, y]: [f64; 2]| {
            let nm = |v: f64| (v * 1e6).round() as i64;
            format!("X{}Y{}", nm(x), nm(y))
        };
        assert!(copper.contains(&place([width + 8.0, height + 5.0])));
        assert!(copper.contains("X-9000000Y-4000000"));
        Ok(())
    }

    /// The outline of a board that is none yet is not released, waived or
    /// not, as a folder or a ZIP.
    #[test]
    fn a_board_without_a_valid_outline_is_not_released() -> Result<()> {
        use sparksmith_core::library::footprint_source::{EvaluatorRef, SketchBlob, SolveSummary};
        use sparksmith_core::model::board::{
            BoardShape, BoardSketch, ShapeFault, ShapeFaultKind, SolvedBoard,
        };
        let mut project = sparksmith_core::Engine::showcase()?.project().clone();
        let evaluator = EvaluatorRef {
            engine: "test".into(),
            rev: "0".into(),
        };
        project.board_shape = BoardShape::Sketch(Box::new(BoardSketch {
            evaluator: evaluator.clone(),
            sketch: SketchBlob("{}".into()),
            parameters: Vec::new(),
            cutouts: Vec::new(),
            holes: Vec::new(),
            edges: Vec::new(),
            next_feature: 1,
            solve: SolveSummary {
                evaluator,
                status: Default::default(),
                dof: 0,
                result_hash: String::new(),
            },
            solved: SolvedBoard::rectangle(project.board_size),
            current: false,
            outline_fit_nm: sparksmith_core::units::Nm::from_mm_f64_rounded(0.01)?,
            fault: Some(ShapeFault {
                kind: ShapeFaultKind::Open,
                message: "The outline is open".into(),
                at: Vec::new(),
            }),
            idle: Vec::new(),
        }));
        for (id, copper) in sparksmith_core::layout::fill::refill(
            &project,
            sparksmith_core::layout::fill::RefillTarget::All,
        )? {
            if let Some(f) = project.fills.iter_mut().find(|f| f.id == id) {
                f.computed = Some(copper);
            }
        }
        let dir = tempfile::tempdir()?;
        for (name, zip) in [("fab", false), ("fab.zip", true)] {
            let refused = run(&project, &dir.path().join(name), zip);
            let text = refused.err().map(|e| e.to_string()).unwrap_or_default();
            assert!(text.starts_with("1 unwaived error"), "{text}");
            assert_nothing(dir.path(), name)?;
        }
        // Nor as a file may say it was accepted.
        let report = sparksmith_core::fabrication::preflight::report(
            &project,
            &Default::default(),
            None,
            &Default::default(),
        )?;
        for item in report.items.iter().filter(|i| i.blocks()) {
            project
                .production
                .waivers
                .push(sparksmith_core::model::production::Waiver {
                    key: item.key.clone(),
                    reason: "accepted".into(),
                    accepted: Vec::new(),
                    footprints: Vec::new(),
                    given_for: None,
                });
        }
        let refused = run(&project, &dir.path().join("fab"), false);
        assert!(refused.is_err());
        assert_nothing(dir.path(), "waived")?;
        Ok(())
    }

    /// A board of a picked fabricator's stackup is released with its name in
    /// the order notes, and its drawing reads back.
    #[test]
    fn a_picked_stackup_is_released_with_its_name() -> Result<()> {
        let mut project = sparksmith_core::Engine::showcase()?.project().clone();
        project.stackup = project
            .stackup
            .clone()
            .picked_from("test-4", "TEST-4-7628 1.6 mm");
        let dir = tempfile::tempdir()?;
        let output = dir.path().join("fab");
        run(&project, &output, false)?;
        let notes = std::fs::read_to_string(output.join("b-order-notes.txt"))?;
        assert!(
            notes.contains("\nStackup: TEST-4-7628 1.6 mm (test-4)\n"),
            "{notes}"
        );
        Ok(())
    }

    /// Every kind of fault in every kind of file is refused, as a folder and
    /// as a ZIP, naming the file, and nothing is written; no waiver releases
    /// it.
    #[test]
    fn a_fault_in_any_file_is_refused_and_nothing_is_written() -> Result<()> {
        use sparksmith_core::model::production::Waiver;
        let mut project = sparksmith_core::Engine::showcase()?.project().clone();
        project.production.waivers = vec![Waiver {
            key: format!("{} []", readback::MISMATCH),
            reason: "as it is".into(),
            accepted: Vec::new(),
            footprints: Vec::new(),
            given_for: None,
        }];
        for zip in [false, true] {
            for (what, file, fault) in seeded::faults() {
                let dir = tempfile::tempdir()?;
                let output = dir.path().join(if zip { "fab.zip" } else { "fab" });
                seeded::seed(&output, fault);
                let refused = run(&project, &output, zip)
                    .err()
                    .map(|e| e.to_string())
                    .unwrap_or_default();
                assert!(
                    refused.contains("do not match the design") && refused.contains(file),
                    "{what}: {refused}"
                );
                assert_nothing(dir.path(), what)?;
            }
        }
        Ok(())
    }

    /// What stands between a fault and its refusal is a difference named in
    /// plain words: the file, the place and both values.
    #[test]
    fn a_refusal_names_the_file_the_place_and_both_values() -> Result<()> {
        let project = sparksmith_core::Engine::showcase()?.project().clone();
        let dir = tempfile::tempdir()?;
        let output = dir.path().join("fab");
        seeded::seed(
            &output,
            seeded::edit("b-plated.drl", |t| {
                seeded::first(t, |l| l.starts_with('X'), |_| None)
            }),
        );
        let refused = run(&project, &output, false)
            .err()
            .map(|e| e.to_string())
            .unwrap_or_default();
        assert!(
            refused.contains("b-plated.drl at (")
                && refused.contains("the file has no such hole")
                && refused.contains("the design has a plated hole of "),
            "{refused}"
        );
        Ok(())
    }

    /// Stop at any step, also within the read-back, writes nothing.
    #[test]
    fn a_stopped_export_writes_nothing() -> Result<()> {
        let project = sparksmith_core::Engine::showcase()?.project().clone();
        // The call that stops it; 0 is the one before the release.
        for stop_at in [1, 2, 4, 9, 0] {
            let dir = tempfile::tempdir()?;
            let mut calls = 0;
            let stopped = export(
                &project,
                &Default::default(),
                &request(&dir.path().join("fab"), false),
                &Default::default(),
                &mut |p| {
                    calls += 1;
                    if calls == stop_at || stop_at == 0 && p.step == STEPS {
                        ControlFlow::Break(())
                    } else {
                        ControlFlow::Continue(())
                    }
                },
            );
            match stopped {
                Err(Error::Document(e)) => assert_eq!(e.rule(), Some(readback::STOPPED)),
                other => return Err(Error::Invalid(format!("{stop_at}: {other:?}"))),
            }
            assert_nothing(dir.path(), "stopped")?;
        }
        Ok(())
    }

    /// The finished folder replaces the user's empty one; a move that
    /// fails leaves the user's folder where it was, never deleted.
    #[test]
    fn a_failed_move_keeps_the_users_empty_folder() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let output = dir.path().join("fab");
        std::fs::create_dir(&output)?;
        let missing = dir.path().join(".sparksmith-fab-gone");
        assert!(move_into_place(&missing, &output).is_err());
        assert!(output.is_dir(), "the user's folder is kept");

        let staged = dir.path().join(".sparksmith-fab-done");
        std::fs::create_dir(&staged)?;
        std::fs::write(staged.join("board.gbr"), "G04*")?;
        move_into_place(&staged, &output)?;
        assert_eq!(std::fs::read_to_string(output.join("board.gbr"))?, "G04*");
        assert!(!staged.exists());
        Ok(())
    }

    /// A file that appears at the archive's path after the export checked
    /// it is kept: the export is refused, never written over it.
    #[test]
    fn a_zip_never_replaces_a_file_created_meanwhile() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let output = dir.path().join("fab.zip");
        std::fs::write(&output, b"another program's file")?;
        let files = [FabFile {
            name: "board.gbr".into(),
            group: sparksmith_core::fabrication::FileGroup::Gerber,
            description: String::new(),
            bytes: b"G04*".to_vec(),
        }];
        let refused = write_zip(&output, &zipped(&files)?)
            .err()
            .map(|e| e.to_string())
            .unwrap_or_default();
        assert!(refused.contains("exists; choose a new file"), "{refused}");
        assert_eq!(std::fs::read(&output)?, b"another program's file");
        assert_eq!(std::fs::read_dir(dir.path())?.count(), 1);
        Ok(())
    }

    /// A set goes over nothing that is there: not over a write-protected
    /// ZIP or file in the folder, and not into a write-protected folder.
    #[test]
    fn a_set_replaces_nothing_that_is_write_protected() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let folder = dir.path().join("fab");
        std::fs::create_dir(&folder)?;
        let mut kept = Vec::new();
        for (file, output, zip) in [
            (dir.path().join("fab.zip"), dir.path().join("fab.zip"), true),
            (folder.join("board.gbr"), folder.clone(), false),
        ] {
            std::fs::write(&file, b"theirs")?;
            let writable = std::fs::metadata(&file)?.permissions();
            let mut protected = writable.clone();
            protected.set_readonly(true);
            std::fs::set_permissions(&file, protected)?;
            let refused = check_output(&output, zip).err().map(|e| e.to_string());
            let named = refused.is_some_and(|e| e.contains(&output.display().to_string()));
            assert!(named, "{output:?}");
            kept.push((file, writable));
        }
        for (file, writable) in kept {
            assert_eq!(std::fs::read(&file)?, b"theirs");
            std::fs::set_permissions(&file, writable)?;
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let empty = dir.path().join("empty");
            std::fs::create_dir(&empty)?;
            std::fs::set_permissions(&empty, std::fs::Permissions::from_mode(0o555))?;
            let refused = check_output(&empty, false);
            assert!(
                matches!(refused, Err(Error::WriteProtected(_))),
                "{refused:?}"
            );
            // A new folder in a write-protected one (run 3, A27): said in
            // words, what to do first, never a hidden temporary file.
            let inside = empty.join("fab");
            let said = check_output(&inside, false).err().map(|e| e.to_string());
            let said = said.unwrap_or_default();
            assert!(
                said.starts_with("fabrication.output: choose another folder; ")
                    && said.contains(&empty.display().to_string())
                    && said.contains("write-protected")
                    && !said.contains(".sparksmith-fab"),
                "{said}"
            );
            std::fs::set_permissions(&empty, std::fs::Permissions::from_mode(0o755))?;
        }
        Ok(())
    }

    /// An output that already holds files says what to do first, so a card
    /// that shows only the start of it still says it (run 3, A26).
    #[test]
    fn a_full_folder_says_to_choose_a_new_one_first() -> Result<()> {
        let dir = tempfile::tempdir()?;
        std::fs::write(dir.path().join("board.gbr"), b"theirs")?;
        let said = check_output(dir.path(), false)
            .err()
            .map(|e| e.to_string())
            .unwrap_or_default();
        assert!(
            said.starts_with("fabrication.output: choose a new folder; "),
            "{said}"
        );
        Ok(())
    }

    /// A new output folder gets the usual permissions, like one made by
    /// `create_dir` (not tempfile's owner-only 0700); a chosen empty folder
    /// keeps its own.
    #[cfg(unix)]
    #[test]
    fn output_folders_get_usual_or_kept_permissions() -> Result<()> {
        use std::os::unix::fs::PermissionsExt;
        let mode =
            |p: &Path| -> Result<u32> { Ok(std::fs::metadata(p)?.permissions().mode() & 0o777) };
        let dir = tempfile::tempdir()?;
        let reference = dir.path().join("reference");
        std::fs::create_dir(&reference)?;
        let output = dir.path().join("fab");
        stage_folder(&output, &[])?.release(&output)?;
        assert_eq!(mode(&output)?, mode(&reference)?);

        let chosen = dir.path().join("chosen");
        std::fs::create_dir(&chosen)?;
        std::fs::set_permissions(&chosen, std::fs::Permissions::from_mode(0o750))?;
        stage_folder(&chosen, &[])?.release(&chosen)?;
        assert_eq!(mode(&chosen)?, 0o750);
        Ok(())
    }

    /// M2 regression: `export_mixed_panel_staged` refuses stale plans (count or
    /// board edit), enforces real per-board preflight checks, and publishes a
    /// verified staged folder and ZIP with real preflight reports.
    #[test]
    fn mixed_panel_staged_publishes_verified_release_and_rejects_stale_plan() -> Result<()> {
        let board_a = sparksmith_core::Engine::showcase()?.project().clone();
        let mut board_b = sparksmith_core::Engine::showcase()?.project().clone();
        board_b.name = "Companion".into();
        let drafts = Drafts::default();

        let boards = [
            MixedPanelBoard {
                id: "main",
                prefix: "B1",
                title: Some("Main"),
                project_path: None,
                project: &board_a,
                drafts: &drafts,
                count: 1,
            },
            MixedPanelBoard {
                id: "comp",
                prefix: "B2",
                title: Some("Companion"),
                project_path: None,
                project: &board_b,
                drafts: &drafts,
                count: 1,
            },
        ];
        let suggest_req = MixedPanelSuggestRequest::default();
        let plan = plan_mixed_panel(&boards, &suggest_req)?;

        let mixed_opts = FabricationOptions {
            outputs: ReleaseCapabilities::for_kind(ReleaseKind::MixedPanel).default_outputs(),
            ..FabricationOptions::default()
        };

        // 1. Changing a count after preview must refuse export as stale with nothing written.
        let stale_dir = tempfile::tempdir()?;
        let stale_boards = [
            MixedPanelBoard {
                count: 2,
                ..boards[0]
            },
            boards[1],
        ];
        let stale_req = MixedPanelExportRequest {
            output: stale_dir.path().join("panel"),
            zip: false,
            stem: "combo".into(),
            profile: None,
            options: mixed_opts.clone(),
            boards: &stale_boards,
            plan: &plan,
        };
        let err = export_mixed_panel_staged(&stale_req, &Default::default(), &mut |_| {
            ControlFlow::Continue(())
        })
        .err()
        .ok_or_else(|| Error::Invalid("expected stale count refusal".into()))?;
        assert!(
            err.to_string().contains("does not match"),
            "unexpected stale error: {err}"
        );
        assert_nothing(stale_dir.path(), "stale count")?;

        // 2. Editing a board after preview must refuse export as stale with nothing written.
        let mut edited_b = board_b.clone();
        edited_b.name = "Companion Edited".into();
        let edited_boards = [
            boards[0],
            MixedPanelBoard {
                project: &edited_b,
                ..boards[1]
            },
        ];
        let edited_req = MixedPanelExportRequest {
            output: stale_dir.path().join("panel-edited"),
            zip: false,
            stem: "combo".into(),
            profile: None,
            options: mixed_opts.clone(),
            boards: &edited_boards,
            plan: &plan,
        };
        assert!(
            export_mixed_panel_staged(&edited_req, &Default::default(), &mut |_| {
                ControlFlow::Continue(())
            },)
            .is_err()
        );
        assert_nothing(stale_dir.path(), "edited board")?;

        // 3. A blocking preflight error on a participating board must block export
        //    (proving real preflight runs rather than returning a default dummy report).
        let mut bad_b = board_b.clone();
        let net = bad_b.tracks[0].net;
        let id = bad_b.next_id;
        bad_b.next_id += 1;
        bad_b.tracks.push(sparksmith_core::model::Track {
            id,
            net,
            start: sparksmith_core::units::PointNm::from_mm_f64_rounded([-15.0, -5.0])?,
            end: sparksmith_core::units::PointNm::from_mm_f64_rounded([-5.0, -5.0])?,
            width_nm: sparksmith_core::units::Nm::from_mm_f64_rounded(0.4)?,
            layer: sparksmith_core::model::CopperLayer::Top,
            arc: None,
            locked: false,
            teardrop: Default::default(),
        });
        let bad_boards = [
            boards[0],
            MixedPanelBoard {
                project: &bad_b,
                ..boards[1]
            },
        ];
        let bad_plan = plan_mixed_panel(&bad_boards, &suggest_req)?;
        let bad_req = MixedPanelExportRequest {
            output: stale_dir.path().join("panel-blocked"),
            zip: false,
            stem: "combo".into(),
            profile: None,
            options: mixed_opts.clone(),
            boards: &bad_boards,
            plan: &bad_plan,
        };
        let blocked = export_mixed_panel_staged(&bad_req, &Default::default(), &mut |_| {
            ControlFlow::Continue(())
        })
        .err()
        .ok_or_else(|| Error::Invalid("expected preflight block".into()))?;
        assert!(
            blocked.to_string().contains("unwaived error"),
            "unexpected preflight error: {blocked}"
        );
        assert_nothing(stale_dir.path(), "preflight blocked")?;

        // 4. Clean staged publish succeeds as folder and ZIP with real preflight reports.
        let ok_dir = tempfile::tempdir()?;
        for (name, zip) in [("panel-out", false), ("panel-out.zip", true)] {
            let output = ok_dir.path().join(name);
            let req = MixedPanelExportRequest {
                output: output.clone(),
                zip,
                stem: "combo".into(),
                profile: None,
                options: FabricationOptions {
                    outputs: Outputs {
                        odb: true,
                        ..ReleaseCapabilities::for_kind(ReleaseKind::MixedPanel).default_outputs()
                    },
                    ..FabricationOptions::default()
                },
                boards: &boards,
                plan: &plan,
            };
            let result = export_mixed_panel_staged(&req, &Default::default(), &mut |_| {
                ControlFlow::Continue(())
            })?;
            assert!(output.exists());
            assert_eq!(result.input_fingerprint, plan.input_fingerprint);
            assert_eq!(result.revision.len(), 16);
            assert_eq!(result.board_preflights.len(), 2);
            assert!(result.report.preflight.ready());
            assert!(!result.report.preflight.profile.is_empty());
            assert!(
                result
                    .report
                    .files
                    .iter()
                    .any(|f| f.name == "combo-panel-spec.json")
            );
            assert!(
                result
                    .report
                    .files
                    .iter()
                    .any(|f| f.name == "combo-odb.tgz")
            );
        }
        Ok(())
    }

    /// M2 regression: an existing non-empty destination directory or a mid-export
    /// write/readback failure leaves the existing destination 100% untouched.
    #[test]
    fn mixed_panel_staged_failure_keeps_existing_destination_intact() -> Result<()> {
        let board = sparksmith_core::Engine::showcase()?.project().clone();
        let drafts = Drafts::default();
        let boards = [MixedPanelBoard {
            id: "main",
            prefix: "B1",
            title: Some("Main"),
            project_path: None,
            project: &board,
            drafts: &drafts,
            count: 2,
        }];
        let plan = plan_mixed_panel(&boards, &MixedPanelSuggestRequest::default())?;

        let mixed_opts = FabricationOptions {
            outputs: ReleaseCapabilities::for_kind(ReleaseKind::MixedPanel).default_outputs(),
            ..FabricationOptions::default()
        };

        // 1. Existing non-empty destination directory stays 100% intact.
        let dir = tempfile::tempdir()?;
        let existing = dir.path().join("existing-panel");
        std::fs::create_dir(&existing)?;
        std::fs::write(existing.join("old-art.gbr"), b"OLD ARTWORK")?;
        std::fs::write(existing.join("old-panel-spec.json"), b"{\"old\":true}")?;

        let req_existing = MixedPanelExportRequest {
            output: existing.clone(),
            zip: false,
            stem: "combo".into(),
            profile: None,
            options: mixed_opts.clone(),
            boards: &boards,
            plan: &plan,
        };
        assert!(
            export_mixed_panel_staged(&req_existing, &Default::default(), &mut |_| {
                ControlFlow::Continue(())
            },)
            .is_err()
        );
        assert_eq!(std::fs::read(existing.join("old-art.gbr"))?, b"OLD ARTWORK");
        assert_eq!(
            std::fs::read(existing.join("old-panel-spec.json"))?,
            b"{\"old\":true}"
        );
        // No leaked hidden staging directories beside `existing`.
        let entries: Vec<_> =
            std::fs::read_dir(dir.path())?.collect::<std::io::Result<Vec<_>>>()?;
        assert_eq!(entries.len(), 1);

        // 2. Simulated mid-export failure via seeded readback fault writes nothing.
        let fault_dir = tempfile::tempdir()?;
        let fault_out = fault_dir.path().join("faulted-panel");
        seeded::seed(
            &fault_out,
            seeded::edit("combo-panel-spec.json", |_| "{not valid json".into()),
        );
        let req_fault = MixedPanelExportRequest {
            output: fault_out,
            zip: false,
            stem: "combo".into(),
            profile: None,
            options: mixed_opts.clone(),
            boards: &boards,
            plan: &plan,
        };
        let err = export_mixed_panel_staged(&req_fault, &Default::default(), &mut |_| {
            ControlFlow::Continue(())
        })
        .err()
        .ok_or_else(|| Error::Invalid("expected seeded readback failure".into()))?;
        assert!(
            err.to_string().contains("do not match the design"),
            "unexpected fault error: {err}"
        );
        assert_nothing(fault_dir.path(), "seeded mixed-panel fault")?;

        // 3. Invalid write-protected parent directory refuses cleanly without partial output.
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let ro_dir = tempfile::tempdir()?;
            let locked = ro_dir.path().join("readonly");
            std::fs::create_dir(&locked)?;
            std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o555))?;
            let req_ro = MixedPanelExportRequest {
                output: locked.join("panel"),
                zip: false,
                stem: "combo".into(),
                profile: None,
                options: mixed_opts,
                boards: &boards,
                plan: &plan,
            };
            let res = export_mixed_panel_staged(&req_ro, &Default::default(), &mut |_| {
                ControlFlow::Continue(())
            });
            std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o755))?;
            assert!(res.is_err());
            assert_nothing(&locked, "readonly parent")?;
        }
        Ok(())
    }

    /// M4 regression: the all-variants archive release ID covers EVERY delivered
    /// file across ALL variants — changing only an inactive variant's population
    /// changes the release ID, repeating the exact export reproduces it, and
    /// corrupting an inactive variant's file is rejected by readback.
    #[test]
    fn all_variants_release_id_tracks_inactive_variants_and_verifies_every_package() -> Result<()> {
        use sparksmith_core::instances::variants::VariantCommand;
        use sparksmith_core::model::Population;
        use sparksmith_core::{Engine, Operation, Outcome};

        let mut engine = Engine::showcase()?;
        let inst_id = engine
            .project()
            .instances
            .iter()
            .find(|i| sparksmith_core::instances::on_bom(&engine.project().library, i))
            .ok_or_else(|| Error::Invalid("showcase must have a BOM instance".into()))?
            .id;
        let lite_id = match engine.apply(
            engine.revision(),
            Operation::Variant(VariantCommand::Add {
                name: "Lite".into(),
                copy_of: None,
            }),
        )? {
            Outcome::VariantAdded { variant } => variant,
            other => {
                return Err(Error::Invalid(format!(
                    "unexpected variant outcome: {other:?}"
                )));
            }
        };
        // Keep Default active (None); "Lite" is inactive.
        assert_eq!(engine.project().variants.active, None);

        let dir = tempfile::tempdir()?;
        let export_rev = |project: &Project, name: &str| -> Result<String> {
            let out = dir.path().join(name);
            let req = ExportRequest {
                output: out.clone(),
                zip: false,
                profile: None,
                options: FabricationOptions {
                    base_name: Some("vtest".into()),
                    ..Default::default()
                },
            };
            export_all_variants_archive(
                project,
                &Default::default(),
                &req,
                &Default::default(),
                &mut |_| ControlFlow::Continue(()),
            )?;
            let manifest: VariantsManifest =
                serde_json::from_slice(&std::fs::read(out.join("manifest.json"))?)?;
            // The shared .gbrjob under fab/ must carry the exact same archive revision.
            let gbrjob: serde_json::Value =
                serde_json::from_slice(&std::fs::read(out.join("fab/vtest.gbrjob"))?)?;
            assert_eq!(
                gbrjob["GeneralSpecs"]["ProjectId"]["Revision"].as_str(),
                Some(manifest.revision.as_str())
            );
            Ok(manifest.revision)
        };

        let rev_1 = export_rev(engine.project(), "run1")?;
        let rev_2 = export_rev(engine.project(), "run2")?;
        assert_eq!(
            rev_1, rev_2,
            "repeating exact export must reproduce release ID"
        );

        // Mutate ONLY the inactive "Lite" variant (Default remains active & unchanged).
        engine.apply(
            engine.revision(),
            Operation::Variant(VariantCommand::SetPopulation {
                instances: vec![inst_id],
                variant: Some(lite_id),
                population: Some(Population::NotPopulated),
            }),
        )?;
        assert_eq!(engine.project().variants.active, None);

        let rev_3 = export_rev(engine.project(), "run3")?;
        assert_ne!(
            rev_3, rev_1,
            "changing only an inactive variant's population MUST change the archive release ID"
        );

        // Corrupting a file inside the inactive variant package must be rejected by readback!
        let fault_dir = tempfile::tempdir()?;
        let fault_out = fault_dir.path().join("faulted-variants");
        seeded::seed(
            &fault_out,
            seeded::edit("variants/lite/vtest-bom.csv", |t| {
                seeded::first(t, |l| !l.starts_with("Line,"), |_| None)
            }),
        );
        let fault_req = ExportRequest {
            output: fault_out,
            zip: false,
            profile: None,
            options: FabricationOptions {
                base_name: Some("vtest".into()),
                ..Default::default()
            },
        };
        let err = export_all_variants_archive(
            engine.project(),
            &Default::default(),
            &fault_req,
            &Default::default(),
            &mut |_| ControlFlow::Continue(()),
        )
        .err()
        .ok_or_else(|| Error::Invalid("expected inactive-variant readback refusal".into()))?;
        assert!(
            err.to_string().contains("variants/lite/vtest-bom.csv"),
            "unexpected readback error: {err}"
        );
        assert_nothing(fault_dir.path(), "faulted variant archive")?;
        Ok(())
    }

    /// D5 regression: regular 2-up panel + IPC-2581 and mixed panel +
    /// IPC-2581 / drawings-only / empty outputs MUST fail closed BEFORE staging
    /// with explicit `fabrication.unsupported_output` / `fabrication.empty_outputs`
    /// errors and ZERO destination files.
    #[test]
    fn release_plan_refuses_unsupported_panel_outputs_before_staging() -> Result<()> {
        let mut engine = sparksmith_core::Engine::showcase()?;
        let board_size = engine.project().board().bounds().size();
        let pitch_x = sparksmith_core::units::Nm::from_mm_f64_rounded(board_size[0])?;
        let pitch_y = sparksmith_core::units::Nm::from_mm_f64_rounded(board_size[1])?;
        let spec = sparksmith_core::fabrication::panel_suggest::suggest(
            engine.project(),
            &sparksmith_core::fabrication::panel_suggest::PanelSuggestRequest {
                cols: Some(2),
                rows: Some(1),
                ..Default::default()
            },
        )?
        .spec;
        let _ = (pitch_x, pitch_y);
        let rev = engine.revision();
        engine.apply(
            rev,
            sparksmith_core::Operation::Fabrication(
                sparksmith_core::fabrication::FabricationCommand::PanelSet { panel: spec },
            ),
        )?;

        // 1. Regular 2-up panel + IPC-2581 (alone AND alongside Gerbers) -> refused!
        let dir = tempfile::tempdir()?;
        for (label, outputs) in [
            (
                "regular-panel-ipc-only",
                Outputs {
                    gerber: false,
                    drill: false,
                    assembly: false,
                    drawings: false,
                    odb: false,
                    ipc2581: true,
                },
            ),
            (
                "regular-panel-gerber-and-ipc",
                Outputs {
                    ipc2581: true,
                    ..Outputs::default()
                },
            ),
        ] {
            let out = dir.path().join(label);
            let req = ExportRequest {
                output: out.clone(),
                zip: false,
                profile: None,
                options: FabricationOptions {
                    outputs,
                    ..FabricationOptions::default()
                },
            };
            let err = export(
                engine.project(),
                engine.drafts(),
                &req,
                engine.check_settings(),
                &mut |_| ControlFlow::Continue(()),
            )
            .err()
            .ok_or_else(|| Error::Invalid(format!("expected refusal for {label}")))?;
            assert_eq!(
                err.diagnostic().rule.as_deref(),
                Some("fabrication.unsupported_output"),
                "{label}: unexpected error: {err}"
            );
            assert!(
                !out.exists(),
                "{label}: must not stage or create destination"
            );
        }

        // 2. Mixed panel + IPC-2581, drawings-only, drawings+gerber, and all-false -> refused!
        let board_a = sparksmith_core::Engine::showcase()?.project().clone();
        let mut board_b = sparksmith_core::Engine::showcase()?.project().clone();
        board_b.name = "Companion".into();
        let drafts = Drafts::default();
        let boards = [
            MixedPanelBoard {
                id: "main",
                prefix: "B1",
                title: Some("Main"),
                project_path: None,
                project: &board_a,
                drafts: &drafts,
                count: 1,
            },
            MixedPanelBoard {
                id: "comp",
                prefix: "B2",
                title: Some("Companion"),
                project_path: None,
                project: &board_b,
                drafts: &drafts,
                count: 1,
            },
        ];
        let plan = plan_mixed_panel(&boards, &MixedPanelSuggestRequest::default())?;
        for (label, outputs, expected_code) in [
            (
                "mixed-ipc-only",
                Outputs {
                    gerber: false,
                    drill: false,
                    assembly: false,
                    drawings: false,
                    odb: false,
                    ipc2581: true,
                },
                "fabrication.unsupported_output",
            ),
            (
                "mixed-drawings-only",
                Outputs {
                    gerber: false,
                    drill: false,
                    assembly: false,
                    drawings: true,
                    odb: false,
                    ipc2581: false,
                },
                "fabrication.unsupported_output",
            ),
            (
                "mixed-empty",
                Outputs {
                    gerber: false,
                    drill: false,
                    assembly: false,
                    drawings: false,
                    odb: false,
                    ipc2581: false,
                },
                "fabrication.empty_outputs",
            ),
        ] {
            let out = dir.path().join(label);
            let req = MixedPanelExportRequest {
                output: out.clone(),
                zip: false,
                stem: "combo".into(),
                profile: None,
                options: FabricationOptions {
                    outputs,
                    ..FabricationOptions::default()
                },
                boards: &boards,
                plan: &plan,
            };
            let err = export_mixed_panel_staged(&req, &Default::default(), &mut |_| {
                ControlFlow::Continue(())
            })
            .err()
            .ok_or_else(|| Error::Invalid(format!("expected refusal for {label}")))?;
            assert_eq!(
                err.diagnostic().rule.as_deref(),
                Some(expected_code),
                "{label}: expected {expected_code}, got: {err}"
            );
            assert!(
                !out.exists(),
                "{label}: must not stage or create destination"
            );
        }
        assert_nothing(dir.path(), "unsupported panel outputs")?;
        Ok(())
    }

    /// D7 + X5.2 regression: seeded count-preserving mutations across
    /// (1) mixed-panel Gerber copper track, (2) regular & mixed-panel CPL X,
    /// (3) mixed-panel BOM MPN, (4) mixed-panel ODB++ STEP-REPEAT offset, and
    /// (5) regular IPC-2581 track endpoint MUST ALL refuse publication with
    /// zero destination files.
    #[test]
    fn deep_readback_refuses_count_preserving_seeded_mutations() -> Result<()> {
        let board_a = sparksmith_core::Engine::showcase()?.project().clone();
        let mut board_b = sparksmith_core::Engine::showcase()?.project().clone();
        board_b.name = "Companion".into();
        let drafts = Drafts::default();
        let boards = [
            MixedPanelBoard {
                id: "main",
                prefix: "B1",
                title: Some("Main"),
                project_path: None,
                project: &board_a,
                drafts: &drafts,
                count: 1,
            },
            MixedPanelBoard {
                id: "comp",
                prefix: "B2",
                title: Some("Companion"),
                project_path: None,
                project: &board_b,
                drafts: &drafts,
                count: 1,
            },
        ];
        let plan = plan_mixed_panel(&boards, &MixedPanelSuggestRequest::default())?;
        let mixed_opts = FabricationOptions {
            outputs: Outputs {
                odb: true,
                ..ReleaseCapabilities::for_kind(ReleaseKind::MixedPanel).default_outputs()
            },
            ..FabricationOptions::default()
        };

        let shift_first_csv_x = |text: &str| -> String {
            seeded::first(
                text,
                |l| !l.starts_with("Designator,"),
                |line| {
                    let mut cols: Vec<String> = line.split(',').map(str::to_owned).collect();
                    if let Some(x_col) = cols.get_mut(3)
                        && let Ok(val) = x_col.parse::<f64>()
                    {
                        *x_col = format!("{:.4}", val + 1.25);
                    }
                    Some(cols.join(","))
                },
            )
        };

        // (1) Shifted mixed-panel Gerber copper track (D01 draw line shifted by 0.5 mm).
        {
            let dir = tempfile::tempdir()?;
            let out = dir.path().join("mut-gerber-track");
            seeded::seed(
                &out,
                seeded::edit("copper-l1-top.gbr", |t| {
                    seeded::first(
                        t,
                        |l| l.starts_with('X') && l.ends_with("D01*"),
                        |l| Some(seeded::moved(l, 'X', 500_000.0)),
                    )
                }),
            );
            let req = MixedPanelExportRequest {
                output: out.clone(),
                zip: false,
                stem: "combo".into(),
                profile: None,
                options: mixed_opts.clone(),
                boards: &boards,
                plan: &plan,
            };
            let err = export_mixed_panel_staged(&req, &Default::default(), &mut |_| {
                ControlFlow::Continue(())
            })
            .err()
            .ok_or_else(|| Error::Invalid("expected shifted mixed-panel Gerber refusal".into()))?;
            assert_eq!(
                err.diagnostic().rule.as_deref(),
                Some(readback::MISMATCH),
                "expected readback mismatch for shifted Gerber track, got: {err}"
            );
            assert_nothing(dir.path(), "shifted mixed-panel Gerber track")?;
        }

        // (2a) Shifted mixed-panel CPL X coordinate with unchanged row count.
        {
            let dir = tempfile::tempdir()?;
            let out = dir.path().join("mut-mixed-cpl-x");
            seeded::seed(&out, seeded::edit("pos-top.csv", shift_first_csv_x));
            let req = MixedPanelExportRequest {
                output: out.clone(),
                zip: false,
                stem: "combo".into(),
                profile: None,
                options: mixed_opts.clone(),
                boards: &boards,
                plan: &plan,
            };
            let err = export_mixed_panel_staged(&req, &Default::default(), &mut |_| {
                ControlFlow::Continue(())
            })
            .err()
            .ok_or_else(|| Error::Invalid("expected shifted mixed-panel CPL X refusal".into()))?;
            assert_eq!(
                err.diagnostic().rule.as_deref(),
                Some(readback::MISMATCH),
                "expected readback mismatch for shifted mixed-panel CPL X, got: {err}"
            );
            assert_nothing(dir.path(), "shifted mixed-panel CPL X")?;
        }

        // (2b) Shifted regular-panel CPL X coordinate with unchanged row count (X5.2).
        {
            let mut panel_engine = sparksmith_core::Engine::showcase()?;
            let spec = sparksmith_core::fabrication::panel_suggest::suggest(
                panel_engine.project(),
                &sparksmith_core::fabrication::panel_suggest::PanelSuggestRequest {
                    cols: Some(2),
                    rows: Some(1),
                    ..Default::default()
                },
            )?
            .spec;
            let rev = panel_engine.revision();
            panel_engine.apply(
                rev,
                sparksmith_core::Operation::Fabrication(
                    sparksmith_core::fabrication::FabricationCommand::PanelSet { panel: spec },
                ),
            )?;
            let dir = tempfile::tempdir()?;
            let out = dir.path().join("mut-regular-panel-cpl-x");
            seeded::seed(&out, seeded::edit("pos-top.csv", shift_first_csv_x));
            let req = ExportRequest {
                output: out.clone(),
                zip: false,
                profile: None,
                options: FabricationOptions {
                    outputs: Outputs {
                        gerber: false,
                        drill: false,
                        assembly: true,
                        drawings: false,
                        odb: false,
                        ipc2581: false,
                    },
                    ..FabricationOptions::default()
                },
            };
            let err = export(
                panel_engine.project(),
                panel_engine.drafts(),
                &req,
                panel_engine.check_settings(),
                &mut |_| ControlFlow::Continue(()),
            )
            .err()
            .ok_or_else(|| Error::Invalid("expected shifted regular-panel CPL X refusal".into()))?;
            assert_eq!(
                err.diagnostic().rule.as_deref(),
                Some(readback::MISMATCH),
                "expected readback mismatch for shifted regular-panel CPL X, got: {err}"
            );
            assert_nothing(dir.path(), "shifted regular-panel CPL X")?;
        }

        // (3) Altered BOM MPN in mixed-panel `bom.csv` (unchanged row count & qty).
        {
            let dir = tempfile::tempdir()?;
            let out = dir.path().join("mut-mixed-bom-mpn");
            seeded::seed(
                &out,
                seeded::edit("bom.csv", |text| {
                    seeded::first(
                        text,
                        |l| !l.starts_with("Line,"),
                        |line| {
                            let mut cols: Vec<String> =
                                line.split(',').map(str::to_owned).collect();
                            if let Some(mpn_col) = cols.get_mut(6) {
                                *mpn_col = "WRONG-MPN-9999".to_owned();
                            }
                            Some(cols.join(","))
                        },
                    )
                }),
            );
            let req = MixedPanelExportRequest {
                output: out.clone(),
                zip: false,
                stem: "combo".into(),
                profile: None,
                options: mixed_opts.clone(),
                boards: &boards,
                plan: &plan,
            };
            let err = export_mixed_panel_staged(&req, &Default::default(), &mut |_| {
                ControlFlow::Continue(())
            })
            .err()
            .ok_or_else(|| Error::Invalid("expected altered mixed-panel BOM MPN refusal".into()))?;
            assert_eq!(
                err.diagnostic().rule.as_deref(),
                Some(readback::MISMATCH),
                "expected readback mismatch for altered BOM MPN, got: {err}"
            );
            assert_nothing(dir.path(), "altered mixed-panel BOM MPN")?;
        }

        // (4) Shifted ODB++ `STEP-REPEAT` X offset in mixed-panel `odb.tgz`.
        {
            let dir = tempfile::tempdir()?;
            let out = dir.path().join("mut-mixed-odb-sr");
            seeded::seed(
                &out,
                Box::new(|files| {
                    for file in files.iter_mut().filter(|f| f.name.ends_with("-odb.tgz")) {
                        if let Ok(mut tree) =
                            sparksmith_core::fabrication::odb::unpack_tgz(&file.bytes)
                        {
                            for (path, data) in &mut tree {
                                if path.ends_with("/steps/panel/stephdr")
                                    && let Ok(text) = String::from_utf8(data.clone())
                                {
                                    let mutated = seeded::first(
                                        &text,
                                        |l| l.trim_start().starts_with("X="),
                                        |l| {
                                            if let Some((prefix, val_s)) = l.split_once('=')
                                                && let Ok(v) = val_s.trim().parse::<f64>()
                                            {
                                                Some(format!("{prefix}={:.6}", v + 2.5))
                                            } else {
                                                Some(l.to_owned())
                                            }
                                        },
                                    );
                                    *data = mutated.into_bytes();
                                }
                            }
                            if let Ok(repacked) = sparksmith_core::fabrication::odb::pack_tgz(&tree)
                            {
                                file.bytes = repacked;
                            }
                        }
                    }
                }),
            );
            let req = MixedPanelExportRequest {
                output: out.clone(),
                zip: false,
                stem: "combo".into(),
                profile: None,
                options: mixed_opts,
                boards: &boards,
                plan: &plan,
            };
            let err = export_mixed_panel_staged(&req, &Default::default(), &mut |_| {
                ControlFlow::Continue(())
            })
            .err()
            .ok_or_else(|| Error::Invalid("expected shifted ODB++ STEP-REPEAT refusal".into()))?;
            assert_eq!(
                err.diagnostic().rule.as_deref(),
                Some(readback::MISMATCH),
                "expected readback mismatch for shifted STEP-REPEAT, got: {err}"
            );
            assert_nothing(dir.path(), "shifted mixed-panel ODB++ STEP-REPEAT")?;
        }

        // (5) Shifted regular IPC-2581 copper track endpoint with unchanged line count.
        {
            let dir = tempfile::tempdir()?;
            let out = dir.path().join("mut-ipc2581-track");
            seeded::seed(
                &out,
                seeded::edit("ipc2581.xml", |text| {
                    seeded::first(
                        text,
                        |l| l.contains("<Line startX="),
                        |line| {
                            if let Some(pos) = line.find("startX=\"") {
                                let after = &line[pos + 8..];
                                if let Some(end) = after.find('"')
                                    && let Ok(v) = after[..end].parse::<f64>()
                                {
                                    return Some(format!(
                                        "{}startX=\"{:.6}\"{}",
                                        &line[..pos],
                                        v + 1.0,
                                        &after[end + 1..]
                                    ));
                                }
                            }
                            Some(line.to_owned())
                        },
                    )
                }),
            );
            let req = ExportRequest {
                output: out.clone(),
                zip: false,
                profile: None,
                options: FabricationOptions {
                    outputs: Outputs {
                        gerber: false,
                        drill: false,
                        assembly: false,
                        drawings: false,
                        odb: false,
                        ipc2581: true,
                    },
                    ..FabricationOptions::default()
                },
            };
            let err = export(&board_a, &drafts, &req, &Default::default(), &mut |_| {
                ControlFlow::Continue(())
            })
            .err()
            .ok_or_else(|| Error::Invalid("expected shifted IPC-2581 track refusal".into()))?;
            assert_eq!(
                err.diagnostic().rule.as_deref(),
                Some(readback::MISMATCH),
                "expected readback mismatch for shifted IPC-2581 track, got: {err}"
            );
            assert_nothing(dir.path(), "shifted IPC-2581 track")?;
        }
        Ok(())
    }
}
