//! Manufacturing output, pure and deterministic: Gerber X2 artwork for every
//! copper, mask, paste, legend and profile layer, Excellon drill files with a
//! tool table and routed slots, a Gerber job file, pick-and-place and BOM
//! tables, the data the fabrication and assembly drawings print, and the
//! pre-flight report that gates export. Written from Ucamco's public Gerber
//! Layer Format and Gerber Job File specifications and the public Excellon
//! format description; no other tool's reader or writer was consulted.
//! `sparksmith-io` writes the files (a folder or one ZIP) and the PDF drawings,
//! and releases them only when [`readback`] finds no difference from the design.
//!
//! Coordinates are board millimetres (the board origin, y up), written at
//! 6 decimals (1 nm), the precision the Gerber specification recommends.
use crate::diagnostics::{Error, Result};
use crate::model::Project;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

pub mod artwork;
pub mod assembly;
pub mod drawing;
pub mod drill;
pub mod excellon;
pub mod gerber;
pub mod ipc2581;
pub mod job;
pub mod mixed_panel;
pub mod odb;
pub mod order;
pub mod panel;
pub mod panel_suggest;
pub mod preflight;
pub mod readback;
pub mod snapshot;
pub mod suggest;
#[cfg(test)]
mod tests;
pub mod variants_archive;

/// Temporary refusal message for ODB++ export in v0.3.5.
pub const ODB_DISABLED_MESSAGE: &str = "ODB++ export is temporarily disabled in v0.3.5 while component rotation and drill plating types are verified against an external viewer. Export Gerber X2 + Excellon instead.";

pub use assembly::{BottomRotation, PlacementConvention, PlacementOrigin, RotationOffset};
pub use drawing::DrawingData;
pub use drill::{DrillHole, DrillTable, DrillTool, HoleFeature, HoleFunction};
pub use preflight::{FabricationCommand, PreflightItem, PreflightReport, ProfileChoice};
pub use snapshot::{Identity, ProductionSnapshot};
pub use suggest::{ProfileSuggestions, Suggestion};

/// Files in one fabrication set (a target bound on the output, well above
/// a 32-layer board's).
pub const MAX_FILES: usize = 128;
/// Bytes of one generated file (a target bound; a 10,000-via board's drill
/// file is about 0.3 MB and its outer copper a few MB).
pub const MAX_FILE_BYTES: usize = 64 * 1024 * 1024;
/// Bytes of the whole set.
pub const MAX_SET_BYTES: usize = 256 * 1024 * 1024;

/// What to produce and how. Every field has a default, so `{}` is a
/// complete request.
#[derive(Clone, Debug, Default, Serialize, Deserialize, JsonSchema, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct FabricationOptions {
    /// The file name stem (`showcase` gives `showcase-F_Cu.gbr`, …):
    /// letters, digits, `-` and `_`, at most 64. Defaults to the project
    /// name with other characters replaced by `_`.
    #[serde(default)]
    pub base_name: Option<String>,
    /// ISO 8601 creation time written to `.CreationDate` and the job file.
    /// Left out (the default) for byte-identical output from the same
    /// design; the CLI passes the current time unless `SOURCE_DATE_EPOCH`
    /// is set.
    #[serde(default)]
    pub creation_date: Option<String>,
    /// Pick-and-place origin and rotation convention.
    #[serde(default)]
    pub placement: PlacementConvention,
    #[serde(default)]
    pub outputs: Outputs,
}

/// Which groups of files to write (all by default).
#[derive(Clone, Copy, Debug, Serialize, Deserialize, JsonSchema, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Outputs {
    /// Gerber X2 layers and the job file.
    #[serde(default = "yes")]
    pub gerber: bool,
    /// Excellon drill files, the drill map and the drill table, and the
    /// order notes when the order must say more than the files.
    #[serde(default = "yes")]
    pub drill: bool,
    /// Pick-and-place and BOM tables.
    #[serde(default = "yes")]
    pub assembly: bool,
    /// The fabrication and assembly drawings (PDF, laid out by
    /// `sparksmith-io` from the set's drawing data; the release revision
    /// covers the PDFs' bytes).
    #[serde(default = "yes")]
    pub drawings: bool,
    /// ODB++ v8.1 deterministic `.tgz` manufacturing archive (off by default
    /// so legacy fabrication sets remain byte-identical).
    #[serde(default)]
    pub odb: bool,
    /// IPC-2581 Rev B deterministic XML manufacturing & assembly package
    /// (off by default so legacy fabrication sets remain byte-identical).
    #[serde(default)]
    pub ipc2581: bool,
}

fn yes() -> bool {
    true
}

impl Default for Outputs {
    fn default() -> Self {
        Self {
            gerber: true,
            drill: true,
            assembly: true,
            drawings: true,
            odb: false,
            ipc2581: false,
        }
    }
}

/// The kind of manufacturing release being generated or exported.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ReleaseKind {
    /// Standard single-board release.
    SingleBoard,
    /// Uniform single-board panel (`Project::production.panel` is `Some`).
    RegularPanel,
    /// Multi-variant archive (`fab/` once + `variants/<slug>/` per variant).
    VariantsArchive { panelized: bool },
    /// Heterogeneous / mixed-board panel combining multiple distinct boards.
    MixedPanel,
}

/// Which output groups a [`ReleaseKind`] supports.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ReleaseCapabilities {
    pub gerber: bool,
    pub drill: bool,
    pub assembly: bool,
    pub drawings: bool,
    pub odb: bool,
    pub ipc2581: bool,
}

impl ReleaseCapabilities {
    /// Output groups supported for `kind`.
    pub const fn for_kind(kind: ReleaseKind) -> Self {
        match kind {
            ReleaseKind::SingleBoard | ReleaseKind::VariantsArchive { panelized: false } => Self {
                gerber: true,
                drill: true,
                assembly: true,
                drawings: true,
                odb: true,
                ipc2581: true,
            },
            ReleaseKind::RegularPanel | ReleaseKind::VariantsArchive { panelized: true } => Self {
                gerber: true,
                drill: true,
                assembly: true,
                drawings: true,
                odb: true,
                ipc2581: false,
            },
            ReleaseKind::MixedPanel => Self {
                gerber: true,
                drill: true,
                assembly: true,
                drawings: false,
                odb: true,
                ipc2581: false,
            },
        }
    }

    /// Default enabled outputs for `kind` (Gerber, drill, assembly, plus
    /// drawings when supported; ODB++ and IPC-2581 opt-in).
    pub const fn default_outputs(self) -> Outputs {
        Outputs {
            gerber: self.gerber,
            drill: self.drill,
            assembly: self.assembly,
            drawings: self.drawings,
            odb: false,
            ipc2581: false,
        }
    }

    /// Mask `outputs` to the formats supported by this capability set (used by
    /// UI forms that share one [`Outputs`] selection across release modes).
    pub const fn mask(self, outputs: Outputs) -> Outputs {
        Outputs {
            gerber: outputs.gerber && self.gerber,
            drill: outputs.drill && self.drill,
            assembly: outputs.assembly && self.assembly,
            drawings: outputs.drawings && self.drawings,
            odb: outputs.odb && self.odb,
            ipc2581: outputs.ipc2581 && self.ipc2581,
        }
    }

    /// Human-readable note explaining which formats are disabled for `kind`,
    /// or `None` when every output format is supported.
    pub const fn unsupported_note(kind: ReleaseKind) -> Option<&'static str> {
        match kind {
            ReleaseKind::SingleBoard | ReleaseKind::VariantsArchive { panelized: false } => None,
            ReleaseKind::RegularPanel | ReleaseKind::VariantsArchive { panelized: true } => {
                Some("IPC-2581 is single-board only and is unavailable for panelized releases.")
            }
            ReleaseKind::MixedPanel => {
                Some("PDF drawings and IPC-2581 are unavailable for mixed-board panels.")
            }
        }
    }

    /// Verify that no unsupported output flag in `outputs` is requested for `kind`.
    pub fn check_supported(self, kind: ReleaseKind, outputs: Outputs) -> Result<()> {
        let mut unsupported = Vec::new();
        if outputs.gerber && !self.gerber {
            unsupported.push("Gerber");
        }
        if outputs.drill && !self.drill {
            unsupported.push("Drill");
        }
        if outputs.assembly && !self.assembly {
            unsupported.push("Assembly");
        }
        if outputs.drawings && !self.drawings {
            unsupported.push("PDF drawings");
        }
        if outputs.odb && !self.odb {
            unsupported.push("ODB++");
        }
        if outputs.ipc2581 && !self.ipc2581 {
            unsupported.push("IPC-2581");
        }
        if !unsupported.is_empty() {
            let scope = match kind {
                ReleaseKind::SingleBoard => "single-board",
                ReleaseKind::RegularPanel => "panelized",
                ReleaseKind::VariantsArchive { panelized: true } => "panelized multi-variant",
                ReleaseKind::VariantsArchive { panelized: false } => "multi-variant",
                ReleaseKind::MixedPanel => "mixed-board panel",
            };
            return Err(Error::Invalid(format!(
                "fabrication.unsupported_output: {} {} not supported for {scope} releases",
                unsupported.join(" and "),
                if unsupported.len() == 1 { "is" } else { "are" },
            )));
        }
        Ok(())
    }
}

/// Resolved, validated manufacturing release plan shared across single-board,
/// regular-panel, multi-variant, mixed-panel, CLI, and Desktop exports.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ReleasePlan {
    pub kind: ReleaseKind,
    pub capabilities: ReleaseCapabilities,
    pub outputs: Outputs,
}

impl ReleasePlan {
    /// Validate `outputs` against `kind`, refusing unsupported combinations and
    /// empty deliverable sets before any file generation or staging.
    pub fn resolve(kind: ReleaseKind, outputs: Outputs) -> Result<Self> {
        let capabilities = ReleaseCapabilities::for_kind(kind);
        capabilities.check_supported(kind, outputs)?;
        let any_deliverable = outputs.gerber
            || outputs.drill
            || outputs.assembly
            || outputs.drawings
            || outputs.odb
            || outputs.ipc2581;
        if !any_deliverable {
            return Err(Error::Invalid(
                "fabrication.empty_outputs: select at least one supported manufacturing output before exporting"
                    .into(),
            ));
        }
        Ok(Self {
            kind,
            capabilities,
            outputs,
        })
    }

    /// Resolve a release plan for a single-project export (single-board or
    /// regular panel depending on `project.production.panel`).
    pub fn for_project(project: &Project, outputs: Outputs) -> Result<Self> {
        let kind = if project.production.panel.is_some() {
            ReleaseKind::RegularPanel
        } else {
            ReleaseKind::SingleBoard
        };
        Self::resolve(kind, outputs)
    }
}

/// What a generated file is, for listings and the job file.
#[derive(Clone, Copy, Debug, Serialize, Deserialize, JsonSchema, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum FileGroup {
    Gerber,
    Drill,
    Job,
    Assembly,
    Drawing,
    Order,
    Odb,
    Ipc2581,
}

/// One generated file: its name inside the output folder (or ZIP), its
/// group, a one-line description and its bytes.
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema, PartialEq)]
pub struct FabFile {
    pub name: String,
    pub group: FileGroup,
    pub description: String,
    #[serde(skip)]
    pub bytes: Vec<u8>,
}

/// One fabrication set, files in a fixed order.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct FabricationSet {
    pub files: Vec<FabFile>,
    pub drills: DrillTable,
    /// The release identity every file states.
    pub identity: Identity,
    /// What the drawings print, stating [`Self::identity`], when the
    /// drawings are asked for ([`Outputs::drawings`]); `sparksmith-io`
    /// lays them out on paper.
    pub drawing: Option<drawing::DrawingData>,
}

impl FabricationSet {
    /// Add a file, refusing a repeated name or one past the bounds.
    pub fn push(&mut self, file: FabFile) -> Result<()> {
        if self.files.iter().any(|f| f.name == file.name) {
            return Err(Error::Invalid(format!(
                "fabrication.file_repeated: {} is produced twice",
                file.name
            )));
        }
        let total: usize = self.files.iter().map(|f| f.bytes.len()).sum();
        if self.files.len() >= MAX_FILES
            || file.bytes.len() > MAX_FILE_BYTES
            || total.saturating_add(file.bytes.len()) > MAX_SET_BYTES
        {
            return Err(Error::Limit(format!(
                "fabrication.too_large: {} exceeds the output bounds",
                file.name
            )));
        }
        self.files.push(file);
        Ok(())
    }
}

/// Seconds since 1970 as the UTC ISO 8601 time
/// [`FabricationOptions::creation_date`] takes (`YYYY-MM-DDThh:mm:ssZ`;
/// proleptic Gregorian days from the epoch to a civil date). A caller that
/// dates an export passes the current time through this.
pub fn iso_utc(seconds: i64) -> String {
    let days = seconds.div_euclid(86_400);
    let rem = seconds.rem_euclid(86_400);
    let z = days.saturating_add(719_468);
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe
        .saturating_add(era.saturating_mul(400))
        .saturating_add(i64::from(month <= 2));
    format!(
        "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}Z",
        rem / 3600,
        rem % 3600 / 60,
        rem % 60
    )
}

/// `name` as a file name stem: letters, digits, `-` and `_` (others become
/// `_`), at most 64, or "board" when nothing is left.
pub fn stem_of(name: &str) -> String {
    let stem: String = name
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
    if stem.trim_matches('_').is_empty() {
        return "board".into();
    }
    stem
}

/// The file name stem for `project` under `options`.
pub fn base_name(project: &Project, options: &FabricationOptions) -> Result<String> {
    let valid = |s: &str| {
        !s.is_empty()
            && s.len() <= 64
            && s.chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
    };
    match &options.base_name {
        Some(name) if valid(name) => Ok(name.clone()),
        Some(_) => Err(Error::Invalid(
            "fabrication.base_name: use letters, digits, - and _ (at most 64)".into(),
        )),
        None => Ok(stem_of(&project.name)),
    }
}

/// Every text file of the set for `snapshot`: Gerber layers and the job
/// file, drill files, drill map and table, order notes, pick-and-place and
/// BOM, in a
/// fixed order, all from the snapshot's one project, and the drawings'
/// data ([`FabricationSet::drawing`], [`drawing::data`] under the host's
/// check `settings`). Deterministic: the same snapshot and options give
/// the same bytes. The PDF drawings are `sparksmith-io`'s, laid out from
/// that data; [`generate_printed`] adds them to the set.
///
/// Every file states one release identity ([`Identity`]): the project's
/// stored identity and, as the revision, a digest of the bytes of every
/// file the set delivers, written without an identity. Here that is the
/// text files; the drawings' data is not a delivered file, so a change
/// only the drawings print is not in it ([`generate_printed`] covers it).
pub fn generate(
    snapshot: &ProductionSnapshot<'_>,
    options: &FabricationOptions,
    settings: &crate::layout::CheckSettings,
) -> Result<FabricationSet> {
    generate_printed(snapshot, options, settings, &mut |_, _| Ok(Vec::new()))
}

/// Lays the drawings' data out as files, named after the stem it is given
/// ([`generate_printed`]).
pub type PrintDrawings<'a, E> =
    dyn FnMut(&DrawingData, &str) -> std::result::Result<Vec<FabFile>, E> + 'a;

/// [`generate`] with the drawings delivered as files: `print` lays the
/// drawings' data out (`sparksmith-io`'s PDFs; the second argument is the
/// file name stem), and its files join the set after the text files.
///
/// The revision is a digest of the bytes of every delivered file, each
/// written without an identity, the drawings printed by `print` among
/// them; the files are then written again stating it. So the revision
/// names exactly what the files say: a waiver's reason or a profile name
/// that only a drawing prints changes it, and an edit that changes nothing
/// delivered (a construction line, or a last bit of a computed coordinate
/// that no file prints) does not.
///
/// Generation does not check the design; run [`preflight::check`] on the
/// same snapshot first. It fails only on input it cannot represent
/// ([`representable`], a coordinate past the format, an output past the
/// bounds), whatever was waived, or when `print` fails.
pub fn generate_printed<E: From<Error>>(
    snapshot: &ProductionSnapshot<'_>,
    options: &FabricationOptions,
    settings: &crate::layout::CheckSettings,
    print: &mut PrintDrawings<'_, E>,
) -> std::result::Result<FabricationSet, E> {
    let project = snapshot.project();
    ReleasePlan::for_project(project, options.outputs)?;
    representable(project)?;
    let stem = base_name(project, options)?;
    let undated = FabricationOptions {
        creation_date: None,
        ..options.clone()
    };
    let unnamed = Identity {
        name: project.name.clone(),
        ..Identity::default()
    };
    let resolved_panel = project
        .production
        .panel
        .as_ref()
        .map(|spec| panel::ResolvedPanel::resolve(project, spec))
        .transpose()?;
    let assembly = if options.outputs.assembly {
        match &resolved_panel {
            Some(resolved) => panel::panel_assembly_files(project, resolved, options, &stem)?,
            None => assembly::files(project, options, &stem)?,
        }
    } else {
        Vec::new()
    };
    // The drawings as printed without an identity: their title blocks
    // state it once it is known.
    let drawing = if options.outputs.drawings {
        Some(drawing::data(snapshot, &unnamed, settings)?)
    } else {
        None
    };
    let printed = match &drawing {
        Some(drawing) => print(drawing, &stem)?,
        None => Vec::new(),
    };
    let digest = release_digest(
        fabrication_files(project, resolved_panel.as_ref(), &unnamed, &undated, &stem)?
            .iter()
            .chain(&assembly)
            .chain(&printed),
    );
    let identity = Identity {
        guid: project
            .production
            .board_id
            .as_deref()
            .map(str::to_owned)
            .unwrap_or_else(|| crate::model::production::guid_of(&digest)),
        revision: digest.iter().take(8).map(|b| format!("{b:02x}")).collect(),
        ..unnamed
    };
    let drawing = drawing.map(|mut d| {
        d.release.clone_from(&identity.revision);
        d.project_id.clone_from(&identity.guid);
        d
    });
    let printed = match &drawing {
        Some(drawing) => print(drawing, &stem)?,
        None => Vec::new(),
    };
    let drills = match &resolved_panel {
        Some(resolved) => drill::table(&panel::panel_holes(project, resolved)),
        None => drill::table(&drill::holes(project)),
    };
    let mut set = FabricationSet {
        drills,
        identity: identity.clone(),
        drawing,
        ..Default::default()
    };
    for file in fabrication_files(project, resolved_panel.as_ref(), &identity, options, &stem)?
        .into_iter()
        .chain(assembly)
        .chain(printed)
    {
        set.push(file)?;
    }
    Ok(set)
}

/// The release digest of `files`, the delivered files written without an
/// identity, in the set's order: each one's name and bytes, nothing else.
pub fn release_digest<'a>(files: impl IntoIterator<Item = &'a FabFile>) -> [u8; 32] {
    use sha2::{Digest, Sha256};
    let mut hasher = Sha256::new();
    hasher.update(b"sparksmith release 3\0");
    for file in files {
        hasher.update(file.name.as_bytes());
        hasher.update(b"\0");
        hasher.update((file.bytes.len() as u64).to_le_bytes());
        hasher.update(&file.bytes);
    }
    hasher.finalize().into()
}

/// Refuses a board the files cannot hold, where another board would be
/// written instead: one whose outline is not valid (what is held of it is
/// an earlier shape, or a frame round an import), a plated slot the drill
/// file cannot route (on the profile it would be milled unplated), and a via
/// that does not pass through the whole board (every drill in the files
/// does).
pub fn representable(project: &Project) -> Result<()> {
    use crate::model::board::CutoutKind;
    if let Some(why) = project.board_shape.invalid() {
        return Err(Error::Conflict(format!(
            "fabrication.outline_invalid: the board outline is not valid: {why} No file is made until it is"
        )));
    }
    for cutout in &project.board().cutouts {
        if cutout.kind == (CutoutKind::Slot { plated: true })
            && drill::stadium(&cutout.outline).is_none()
        {
            return Err(Error::Unsupported(format!(
                "{}: a plated board slot is not a straight slot the drill file can route; draw it with two parallel sides and round ends",
                preflight::SLOT_UNROUTABLE
            )));
        }
    }
    let layers = project.stackup.layers();
    if project
        .vias
        .iter()
        .any(|v| v.span.layer_indices(&layers).is_none())
    {
        return Err(Error::Unsupported(
            "fabrication.via_span: a via span references layers not present in the board stackup"
                .into(),
        ));
    }
    Ok(())
}

/// The Gerber, drill, job, order and optional ODB++ archive files of
/// `options`' outputs, stating `identity`.
fn fabrication_files(
    project: &Project,
    resolved_panel: Option<&panel::ResolvedPanel>,
    identity: &Identity,
    options: &FabricationOptions,
    stem: &str,
) -> Result<Vec<FabFile>> {
    let mut files = Vec::new();
    if options.outputs.gerber {
        match resolved_panel {
            Some(resolved) => {
                files.extend(artwork::layers_panel(
                    project, resolved, identity, options, stem,
                )?);
            }
            None => files.extend(artwork::layers(project, identity, options, stem)?),
        }
    }
    if options.outputs.drill {
        match resolved_panel {
            Some(resolved) => {
                files.extend(excellon::files_panel(
                    project, resolved, identity, options, stem,
                )?);
            }
            None => files.extend(excellon::files(project, identity, options, stem)?),
        }
    }
    if options.outputs.gerber {
        let job = job::file(project, identity, options, stem, &files)?;
        files.push(job);
    }
    if options.outputs.drill {
        files.extend(order::file(project, identity, stem));
    }
    if options.outputs.odb {
        return Err(Error::Invalid(ODB_DISABLED_MESSAGE.into()));
    }
    if options.outputs.ipc2581 {
        files.push(ipc2581::file(project, identity, options, stem)?);
    }
    Ok(files)
}
