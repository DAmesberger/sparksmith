//! A KiCad project imported into a new project: a building block of a
//! coming AI-assisted import, not a product entry point (founder decision,
//! 25 November 2026); `cargo xtask kicad-compare` and tests run it. It reads the board (a `.kicad_pcb`, the board a
//! `.kicad_pro` names by its stem, or the one board in a folder), its
//! project file and its schematics, and builds the project through the one
//! command engine (`sparksmith_kicad::import`) on the fab profile library's
//! profile with SolidCraft's sketch engines. Nothing is written: the host
//! saves the project, and the report's detail where it chooses.
use sparksmith_core::Engine;
use std::path::{Path, PathBuf};

pub use sparksmith_kicad::Report;
pub use sparksmith_kicad::report::{Case, Fidelity, LooserRule};

/// Largest board file read, bytes (the reader's own bound).
const MAX_BOARD: u64 = sparksmith_kicad::sexpr::MAX_INPUT as u64;
/// Largest project file read, bytes (the reader's own bound).
const MAX_PROJECT: u64 = sparksmith_kicad::project::MAX_PROJECT as u64;

/// The extensions this import starts from, without the dot.
pub const EXTENSIONS: &[&str] = &["kicad_pro", "kicad_pcb"];

/// Whether `path` names a KiCad project or board file (any letter case).
pub fn is_kicad_file(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| EXTENSIONS.iter().any(|k| e.eq_ignore_ascii_case(k)))
}

/// The new project and what the import did.
pub struct KicadImport {
    pub engine: Engine,
    pub report: Report,
    /// The board file read.
    pub board: PathBuf,
    /// Each source pad's board box, for difference reports.
    pub pads: Vec<sparksmith_kicad::PadRecord>,
}

/// The one board file of `source`: a `.kicad_pcb` itself, the board of a
/// `.kicad_pro` (its stem), or the only `.kicad_pcb` directly in a folder
/// (KiCad's backups and hidden files aside).
pub fn board_file(source: &Path) -> Result<PathBuf, String> {
    if !source.is_dir() {
        let is = |ext: &str| {
            source
                .extension()
                .and_then(|e| e.to_str())
                .is_some_and(|e| e.eq_ignore_ascii_case(ext))
        };
        if is("kicad_pro") {
            let board = source.with_extension("kicad_pcb");
            return if board.is_file() {
                Ok(board)
            } else {
                Err("KiCad import: the project has no board beside it (its .kicad_pcb)".into())
            };
        }
        return Ok(source.to_path_buf());
    }
    let mut found = Vec::new();
    for entry in std::fs::read_dir(source).map_err(|e| e.to_string())? {
        let path = entry.map_err(|e| e.to_string())?.path();
        let name = path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or_default();
        if path.is_file() && name.ends_with(".kicad_pcb") && !name.starts_with(['.', '_']) {
            found.push(path);
        }
    }
    match found.as_slice() {
        [one] => Ok(one.clone()),
        [] => Err("KiCad import: the folder holds no .kicad_pcb board".into()),
        more => Err(format!(
            "KiCad import: the folder holds {} boards; name the .kicad_pcb file",
            more.len()
        )),
    }
}

/// Import the KiCad project at `source` into a new project, on the fab
/// profile `profile` names (else the user's default). It has no time limit;
/// a host cancels it through the call it runs it in
/// ([`sparksmith_generators::cancel`]).
pub fn import(source: &Path, profile: Option<&str>) -> Result<KicadImport, String> {
    ImportCatalog::default().import(source, profile)
}

/// Preset matching for successive imports on one host. Completed or
/// interrupted work may be reused while the generator manifests match.
#[derive(Default)]
pub struct ImportCatalog(crate::kicad_models::presets::Presets);

impl ImportCatalog {
    pub fn import(&mut self, source: &Path, profile: Option<&str>) -> Result<KicadImport, String> {
        self.import_on(source, &profile_for(profile)?)
    }

    /// [`Self::import`] on `profile`.
    pub fn import_on(
        &mut self,
        source: &Path,
        profile: &sparksmith_core::rules::RuleProfile,
    ) -> Result<KicadImport, String> {
        import_with(
            source,
            profile,
            Some(crate::session::generators::session_runtime),
            &mut self.0,
        )
    }
}

/// The fab profile `id` names, else the one a new board takes.
fn profile_for(id: Option<&str>) -> Result<sparksmith_core::rules::RuleProfile, String> {
    sparksmith_io::rule_profiles::for_new_board_from_env(id).map_err(|e| e.to_string())
}

/// The generator runtime an import's models are made with.
pub(crate) type Runtime =
    fn() -> std::sync::Arc<dyn sparksmith_core::library::generated::GeneratorRuntime + Send + Sync>;

/// [`import`] with its models made on a test fixture's own worker pool, so
/// parallel tests do not wait on each other's generators.
#[cfg(any(test, feature = "test-fixtures"))]
pub fn import_in_fixture_pool(source: &Path, profile: Option<&str>) -> Result<KicadImport, String> {
    import_with(
        source,
        &profile_for(profile)?,
        Some(crate::session::generators::fixture_runtime),
        &mut Default::default(),
    )
}

/// [`import`] with no parts made by generators: every footprint a project
/// part of its lands. The reference a test compares generated parts'
/// copper with.
#[cfg(test)]
pub(crate) fn import_source_lands(source: &Path) -> Result<KicadImport, String> {
    import_with(source, &profile_for(None)?, None, &mut Default::default())
}

fn import_with(
    source: &Path,
    profile: &sparksmith_core::rules::RuleProfile,
    runtime: Option<Runtime>,
    presets: &mut crate::kicad_models::presets::Presets,
) -> Result<KicadImport, String> {
    build(
        None,
        &read(source)?,
        profile,
        runtime.map(|runtime| runtime()),
        presets,
        &Choices::new(),
        None,
    )
}

/// A KiCad project's files, read once: its board, its project file and its
/// schematic sheets, each within the reader's bound. What a build is made
/// from, and what [`Source::inventory`] tells of.
#[derive(Clone)]
pub struct Source {
    /// The board file read.
    pub board: PathBuf,
    bytes: Vec<u8>,
    project: Option<Vec<u8>>,
    /// The root sheet's name and every sheet file it reaches.
    schematic: Option<(String, std::collections::BTreeMap<String, Vec<u8>>)>,
}

impl Source {
    /// The bytes held, all files together.
    pub fn len(&self) -> usize {
        self.bytes.len()
            + self.project.as_ref().map_or(0, Vec::len)
            + self
                .schematic
                .as_ref()
                .map_or(0, |(_, files)| files.values().map(Vec::len).sum())
    }

    /// Whether it holds no bytes (never, once read).
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    fn schematic(&self) -> Option<sparksmith_kicad::schematic::SchematicFiles<'_>> {
        self.schematic
            .as_ref()
            .map(|(root, files)| sparksmith_kicad::schematic::SchematicFiles { root, files })
    }

    /// What the project holds, grouped into parts as a build groups them.
    pub fn inventory(&self) -> Result<sparksmith_kicad::inventory::Inventory, String> {
        sparksmith_kicad::inventory::inventory(
            &self.bytes,
            self.project.as_deref(),
            self.schematic(),
        )
        .map_err(|e| e.to_string())
    }
}

/// Read the KiCad project at `source` (a board, the board a project file
/// names, or the one board in a folder): every file it is built from, once.
pub fn read(source: &Path) -> Result<Source, String> {
    let board = board_file(source)?;
    let size = |path: &Path| std::fs::metadata(path).map(|m| m.len());
    if size(&board).map_err(|e| e.to_string())? > MAX_BOARD {
        return Err("KiCad import: the board file is too large".into());
    }
    let bytes = std::fs::read(&board).map_err(|e| e.to_string())?;
    let project = board.with_extension("kicad_pro");
    let project = if project.is_file() {
        if size(&project).map_err(|e| e.to_string())? > MAX_PROJECT {
            return Err("KiCad import: the project file is too large".into());
        }
        Some(std::fs::read(&project).map_err(|e| e.to_string())?)
    } else {
        None
    };
    let schematic = sparksmith_io::kicad_files::root_schematic(&board)
        .map(|root| {
            let mut sheets = sparksmith_io::kicad_files::SheetReader::new(&board)?;
            let files = sparksmith_kicad::schematic::collect(&root, |name| sheets.read(name))?;
            Ok::<_, std::io::Error>((root, files))
        })
        .transpose()
        .map_err(|e| e.to_string())?;
    Ok(Source {
        board,
        bytes,
        project,
        schematic,
    })
}

/// How one distinct part (by its index among an inventory's parts) is made.
#[derive(Clone, Debug, PartialEq)]
pub enum Choice {
    /// As the import decides: the one shipped preset its lands identify,
    /// else a project part of its lands.
    Auto,
    /// A project part of the source's own lands, whatever fits.
    SourceLands,
    /// This shipped preset (`generator/preset`), when its lands fit; else
    /// a project part of the source's lands, saying why.
    Preset(String),
    /// This revision of the open project's library, placed as that part:
    /// copied with its closure and posed on the source's lands; else a
    /// project part of the source's lands, saying why.
    Library(sparksmith_core::ComponentRef),
}

/// The choices of a build, by part index; a part not named is [`Choice::Auto`].
pub type Choices = std::collections::BTreeMap<usize, Choice>;

/// Build the project `source` holds into a new project on `profile`, each
/// part made as `choices` say, or into `start`: a new project already begun
/// (the run's), which keeps what it holds. Today's import is this with no
/// choices.
pub(crate) fn build(
    start: Option<sparksmith_core::Engine>,
    source: &Source,
    profile: &sparksmith_core::rules::RuleProfile,
    runtime: Option<
        std::sync::Arc<dyn sparksmith_core::library::generated::GeneratorRuntime + Send + Sync>,
    >,
    presets: &mut crate::kicad_models::presets::Presets,
    choices: &Choices,
    library: Option<std::sync::Arc<sparksmith_core::library::Library>>,
) -> Result<KicadImport, String> {
    let folder = sparksmith_io::kicad_files::folder(&source.board);
    let defaults = sparksmith_io::new_project::shipped().map_err(|e| e.to_string())?;
    let mut models = runtime
        .map(|runtime| crate::kicad_models::Models::new(folder, runtime, presets))
        .transpose()?
        .map(|m| m.with_choices(choices.clone()).with_library(library));
    let engine = start.unwrap_or_else(|| sparksmith_core::Engine::new(&defaults.board));
    let imported = sparksmith_kicad::import::import_into(
        engine,
        &source.bytes,
        &sparksmith_kicad::Setup {
            board: &defaults.board,
            presets: &defaults.presets,
            profile: Some(profile),
            evaluators: crate::session::hosted(),
            project_file: source.project.as_deref(),
            schematic: source.schematic(),
        },
        models
            .as_mut()
            .map(|m| m as &mut dyn sparksmith_kicad::models::Provider),
    )
    .map_err(|e| e.to_string())?;
    Ok(KicadImport {
        engine: imported.engine,
        report: imported.report,
        board: source.board.clone(),
        pads: imported.pads,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn kicad_files_are_known_by_extension() {
        assert!(is_kicad_file(Path::new("/a/board.kicad_pcb")));
        assert!(is_kicad_file(Path::new("/a/Board.KICAD_PRO")));
        assert!(!is_kicad_file(Path::new("/a/board.kicad_sch")));
        assert!(!is_kicad_file(Path::new("/a/board.sparksmith")));
    }

    #[test]
    fn a_project_file_names_its_board_by_stem() -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let pro = dir.path().join("demo.kicad_pro");
        std::fs::write(&pro, b"{}")?;
        assert!(board_file(&pro).is_err());
        std::fs::write(dir.path().join("demo.kicad_pcb"), b"(kicad_pcb)")?;
        assert_eq!(board_file(&pro)?, dir.path().join("demo.kicad_pcb"));
        assert_eq!(board_file(dir.path())?, dir.path().join("demo.kicad_pcb"));
        Ok(())
    }
}
