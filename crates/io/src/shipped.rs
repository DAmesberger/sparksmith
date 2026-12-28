//! The shipped library: the data that comes with Sparksmith (fab profiles,
//! stackups, materials, standards, standard fields, catalog vocabulary,
//! assistant profiles, part files, generator modules and
//! new-project defaults). It is loaded as data from one
//! folder, never compiled into the program, so the program holds no rules,
//! profiles or library data of its own.
//!
//! The folder is found once, in this order:
//!
//! 1. `SPARKSMITH_LIBRARY_DIR`, when set (it must hold the marker file);
//! 2. the macOS app bundle, `Contents/Resources/library`;
//! 3. `<prefix>/share/sparksmith/library` beside `<prefix>/bin`;
//! 4. `library` beside the executable;
//! 5. a `library` folder in the executable's ancestors, which is how a
//!    build or test run inside the source tree finds the repository's
//!    `library/`.
//!
//! Each candidate counts only when it holds [`MARKER`]. Per-user files
//! (for example `fab-profiles/` in the config folder) still override a
//! shipped entry with the same id; that stays with each loader.
use crate::{Error, Result};
use std::ffi::OsString;
use std::path::{Path, PathBuf};

/// The environment variable that names the shipped library folder.
pub const ENV: &str = "SPARKSMITH_LIBRARY_DIR";
/// The file that marks a folder as the shipped library.
pub const MARKER: &str = "sparksmith-shipped.json";
/// The folder name the library has in an install and in the source tree.
pub const FOLDER: &str = "library";
/// How many ancestors of the executable are searched for a source tree.
const MAX_ANCESTORS: usize = 8;

/// One kind of shipped data, each in its own subfolder.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Shelf {
    /// Offline help registries, topics and media.
    Help,
    /// Fab profiles (`profiles/*.json`).
    Profiles,
    /// Fabricator records the profiles name (`fabricators/*.json`).
    Fabricators,
    /// Layer stackups (`stackups/`).
    Stackups,
    /// Body, board and finish materials (`materials/`).
    Materials,
    /// Published standards: preferred number series, marking codes
    /// (`standards/`).
    Standards,
    /// Standard quantity fields (`standard-fields/`).
    StandardFields,
    /// The part catalog's search vocabulary (`catalog/`).
    Catalog,
    /// Assistant run profiles and prompts (`assist/`).
    Assist,
    /// Part files (`parts/*.solidcraft` with their sidecars).
    Parts,
    /// The PCB realism showcase's parts (`showcase/parts.json`).
    Showcase,
    /// Generator bundles (`generators/<name>/`, see
    /// [`crate::generator_bundle`]).
    Generators,
    /// What a new project starts with (`defaults/`).
    Defaults,
    /// Routing cost profiles and solver budgets (`routing/*.json`).
    Routing,
    /// Optional SHA-256-verified learned routing/floorplan models (`models/manifest.json`).
    Models,
    /// Marking artwork artwork templates name by id (`artwork/<id>.svg`):
    /// optional, installed with the library data that holds it (makers'
    /// marks are not part of Sparksmith's own repository).
    Artwork,
}

impl Shelf {
    /// The subfolder name.
    pub fn dir_name(self) -> &'static str {
        match self {
            Self::Help => "help",
            Self::Profiles => "profiles",
            Self::Fabricators => "fabricators",
            Self::Stackups => "stackups",
            Self::Materials => "materials",
            Self::Standards => "standards",
            Self::StandardFields => "standard-fields",
            Self::Catalog => "catalog",
            Self::Assist => "assist",
            Self::Parts => "parts",
            Self::Showcase => "showcase",
            Self::Generators => "generators",
            Self::Defaults => "defaults",
            Self::Routing => "routing",
            Self::Models => "models",
            Self::Artwork => "artwork",
        }
    }
}

/// The library this session reads after an update replaced the installation
/// under it ([`pin_session`]); None otherwise.
static SESSION: std::sync::RwLock<Option<PathBuf>> = std::sync::RwLock::new(None);

/// An update replaced the installation while this session runs: from now
/// on it reads its own library, which the update moved to `root`, until it
/// restarts, so the running version never reads the next version's data.
pub fn pin_session(root: &Path) {
    *SESSION
        .write()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(root.to_path_buf());
}

/// The located shipped library.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ShippedLibrary {
    root: PathBuf,
}

impl ShippedLibrary {
    /// Find the shipped library from the environment and the running
    /// executable; after an update in this session, the library it pinned
    /// ([`pin_session`]).
    pub fn locate() -> Result<Self> {
        if let Some(root) = SESSION
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
        {
            return Self::at(&root);
        }
        Self::locate_from(|name| std::env::var_os(name), std::env::current_exe().ok())
    }

    /// The library under test, even when the test binary is built elsewhere.
    /// The ordinary explicit override also applies here.
    #[cfg(any(test, feature = "test-fixtures"))]
    pub fn for_checkout() -> Result<Self> {
        Self::from_override(std::env::var_os(ENV)).unwrap_or_else(|| {
            let checkout = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
            Self::at(&checkout.join(FOLDER))
        })
    }

    fn from_override(value: Option<OsString>) -> Option<Result<Self>> {
        let dir = PathBuf::from(value.filter(|value| !value.is_empty())?);
        Some(Self::at(&dir).map_err(|_| {
            Error::Invalid(format!(
                "{ENV} names {}, which is not Sparksmith's shipped library: it holds no {MARKER}.",
                dir.display()
            ))
        }))
    }

    /// [`locate`](Self::locate) with the environment and executable path
    /// given, for tests.
    pub fn locate_from(
        var: impl Fn(&str) -> Option<OsString>,
        exe: Option<PathBuf>,
    ) -> Result<Self> {
        if let Some(library) = Self::from_override(var(ENV)) {
            return library;
        }
        let candidates = exe.as_deref().map(candidates).unwrap_or_default();
        for dir in &candidates {
            if let Ok(found) = Self::at(dir) {
                return Ok(found);
            }
        }
        let looked = if candidates.is_empty() {
            "nowhere (the program's own path is unknown)".to_string()
        } else {
            candidates
                .iter()
                .map(|dir| dir.display().to_string())
                .collect::<Vec<_>>()
                .join(", ")
        };
        Err(Error::Invalid(format!(
            "Sparksmith's shipped library was not found. Looked in {looked}. Reinstall Sparksmith, or set {ENV} to the folder that holds {MARKER}."
        )))
    }

    /// The library at `root`, which must hold [`MARKER`].
    pub fn at(root: &Path) -> Result<Self> {
        if root.join(MARKER).is_file() {
            Ok(Self {
                root: root.to_path_buf(),
            })
        } else {
            Err(Error::Invalid(format!(
                "{} holds no {MARKER}.",
                root.display()
            )))
        }
    }

    /// The library's folder.
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// The folder of one kind of data. It may not exist when nothing of
    /// that kind ships.
    pub fn shelf(&self, shelf: Shelf) -> PathBuf {
        self.root.join(shelf.dir_name())
    }

    /// Read `name` from `shelf`, refusing a file over `max_bytes` and a
    /// name that leaves the shelf.
    pub fn read(&self, shelf: Shelf, name: &str, max_bytes: u64) -> Result<Vec<u8>> {
        let relative = Path::new(name);
        if name.is_empty()
            || relative.is_absolute()
            || relative
                .components()
                .any(|part| !matches!(part, std::path::Component::Normal(_)))
        {
            return Err(Error::Invalid(format!(
                "{name:?} is not a file name inside the shipped {} folder.",
                shelf.dir_name()
            )));
        }
        let path = self.shelf(shelf).join(relative);
        crate::library_folder::read_bounded(&path, usize::try_from(max_bytes).unwrap_or(usize::MAX))
    }

    /// The files directly in `shelf` whose names end with `suffix`, sorted
    /// by name. A missing shelf lists nothing.
    pub fn list(&self, shelf: Shelf, suffix: &str) -> Result<Vec<String>> {
        let dir = self.shelf(shelf);
        if !dir.is_dir() {
            return Ok(Vec::new());
        }
        let mut names = Vec::new();
        for entry in std::fs::read_dir(dir)? {
            let entry = entry?;
            if !entry.file_type()?.is_file() {
                continue;
            }
            if let Some(name) = entry.file_name().to_str()
                && name.ends_with(suffix)
            {
                names.push(name.to_string());
            }
        }
        names.sort();
        Ok(names)
    }
}

/// Load a shipped routing profile (`library/routing/<id>.json`).
pub fn load_routing_profile(
    id: &str,
) -> Result<sparksmith_core::layout::autoroute::RoutingProfile> {
    if id.is_empty()
        || !id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
    {
        return Err(Error::Invalid(format!(
            "routing profile id {id:?} must contain only ASCII letters, digits, '-' or '_'"
        )));
    }
    let shipped = ShippedLibrary::locate()?;
    let bytes = shipped.read(Shelf::Routing, &format!("{id}.json"), 64 * 1024)?;
    serde_json::from_slice(&bytes)
        .map_err(|e| Error::Invalid(format!("invalid routing profile {id:?}: {e}")))
}

/// Process-wide cache of the shipped [`RoutingStrategy`] keyed by resolved
/// `models/` directory path so repeated `layout.autoroute`, `plan.notes`, and
/// `plan.sample_placements` calls do zero repeated disk I/O while test suites
/// overriding `SPARKSMITH_LIBRARY_DIR` always resolve the active library.
static ROUTING_STRATEGY_CACHE: std::sync::Mutex<
    Option<(
        PathBuf,
        Option<sparksmith_core::layout::autoroute::strategy::RoutingStrategy>,
    )>,
> = std::sync::Mutex::new(None);

/// Load optional external JSON models from `dir/manifest.json` using bounded
/// reads, verifying every model file's SHA-256 digest before deserializing.
///
/// Returns `Ok(None)` cleanly when `dir/manifest.json` does not exist.
pub fn load_routing_strategy_from_dir(
    dir: &Path,
) -> sparksmith_core::Result<Option<sparksmith_core::layout::autoroute::strategy::RoutingStrategy>>
{
    use sparksmith_core::layout::autoroute::strategy::{MAX_MODEL_FILE_BYTES, RoutingStrategy};

    let manifest_path = dir.join("manifest.json");
    let manifest_bytes =
        match crate::library_folder::read_bounded(&manifest_path, MAX_MODEL_FILE_BYTES) {
            Ok(bytes) => bytes,
            Err(Error::Io(ref e)) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => {
                return Err(sparksmith_core::Error::Invalid(format!(
                    "cannot read routing model manifest: {e}"
                )));
            }
        };
    RoutingStrategy::load_from_bytes(&manifest_bytes, |file| {
        crate::library_folder::read_bounded(&dir.join(file), MAX_MODEL_FILE_BYTES).map_err(|e| {
            sparksmith_core::Error::Invalid(format!("cannot read routing model file {file}: {e}"))
        })
    })
}

/// Load the optional SHA-256-verified learned routing strategy from
/// `<shipped>/models/manifest.json` (`L3a`/`L3b`/`L4`/`L5`/`L6`), returning
/// `None` cleanly when absent or unverifiable so classical routing stays active.
pub fn load_routing_strategy_from(
    shipped: &ShippedLibrary,
) -> Option<sparksmith_core::layout::autoroute::strategy::RoutingStrategy> {
    let dir = shipped.shelf(Shelf::Models);
    if let Ok(guard) = ROUTING_STRATEGY_CACHE.lock()
        && let Some((cached_dir, cached)) = guard.as_ref()
        && cached_dir == &dir
    {
        return cached.clone();
    }
    let loaded = load_routing_strategy_from_dir(&dir).ok().flatten();
    if let Ok(mut guard) = ROUTING_STRATEGY_CACHE.lock() {
        *guard = Some((dir, loaded.clone()));
    }
    loaded
}

/// Locate the shipped library and load its optional verified
/// [`RoutingStrategy`] (`library/models/manifest.json`), cached per library path.
pub fn load_routing_strategy()
-> Option<sparksmith_core::layout::autoroute::strategy::RoutingStrategy> {
    let shipped = ShippedLibrary::locate().ok()?;
    load_routing_strategy_from(&shipped)
}

/// Where an executable at `exe` may find the library, in search order.
fn candidates(exe: &Path) -> Vec<PathBuf> {
    let Some(bin) = exe.parent() else {
        return Vec::new();
    };
    let mut dirs = Vec::new();
    if let Some(contents) = bin.parent() {
        dirs.push(contents.join("Resources").join(FOLDER));
        dirs.push(contents.join("share").join("sparksmith").join(FOLDER));
    }
    dirs.push(bin.join(FOLDER));
    for ancestor in bin.ancestors().skip(1).take(MAX_ANCESTORS) {
        let dir = ancestor.join(FOLDER);
        if !dirs.contains(&dir) {
            dirs.push(dir);
        }
    }
    dirs
}

#[cfg(test)]
mod tests {
    use super::*;

    fn library(dir: &Path) -> Result<PathBuf> {
        let root = dir.join(FOLDER);
        std::fs::create_dir_all(root.join("profiles"))?;
        std::fs::write(root.join(MARKER), "{\"format\":1}\n")?;
        Ok(root)
    }

    #[test]
    fn the_variable_wins_and_must_name_a_library() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let root = library(temp.path())?;
        let found = ShippedLibrary::locate_from(
            |name| (name == ENV).then(|| root.clone().into_os_string()),
            None,
        )?;
        assert_eq!(found.root(), root);
        let wrong = temp.path().to_path_buf();
        let error = ShippedLibrary::locate_from(
            |name| (name == ENV).then(|| wrong.clone().into_os_string()),
            None,
        );
        assert!(matches!(error, Err(Error::Invalid(message)) if message.contains(MARKER)));
        Ok(())
    }

    #[test]
    fn a_bundle_and_a_source_tree_are_found_from_the_executable() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let contents = temp.path().join("Sparksmith.app/Contents");
        std::fs::create_dir_all(contents.join("MacOS"))?;
        let bundled = library(&contents.join("Resources"))?;
        let found = ShippedLibrary::locate_from(|_| None, Some(contents.join("MacOS/app")))?;
        assert_eq!(found.root(), bundled);

        let tree = temp.path().join("src");
        let in_tree = library(&tree)?;
        let exe = tree.join("target/nix/ci/deps/test-binary");
        let found = ShippedLibrary::locate_from(|_| None, Some(exe))?;
        assert_eq!(found.root(), in_tree);
        Ok(())
    }

    #[test]
    fn a_missing_library_says_where_it_looked() {
        let bin = Path::new("/nowhere").join("bin");
        let error = ShippedLibrary::locate_from(|_| None, Some(bin.join("app")));
        let looked = bin.join(FOLDER).display().to_string();
        assert!(
            matches!(error, Err(Error::Invalid(message)) if message.contains(&looked) && message.contains(ENV))
        );
    }

    #[test]
    fn reads_stay_inside_their_shelf_and_within_the_limit() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let root = library(temp.path())?;
        std::fs::write(root.join("profiles/a.json"), "{}")?;
        std::fs::write(root.join("profiles/b.txt"), "x")?;
        let shipped = ShippedLibrary::at(&root)?;
        assert_eq!(shipped.read(Shelf::Profiles, "a.json", 16)?, b"{}");
        assert!(matches!(
            shipped.read(Shelf::Profiles, "a.json", 1),
            Err(Error::TooLarge(_))
        ));
        assert!(
            shipped
                .read(Shelf::Profiles, "../sparksmith-shipped.json", 64)
                .is_err()
        );
        assert_eq!(
            shipped.list(Shelf::Profiles, ".json")?,
            vec!["a.json".to_string()]
        );
        assert!(shipped.list(Shelf::Materials, ".json")?.is_empty());
        Ok(())
    }

    #[test]
    fn load_routing_strategy_loads_shipped_models_when_present() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../library");
        if root.join("models/manifest.json").is_file()
            && let Ok(shipped) = ShippedLibrary::at(&root)
        {
            let strategy = load_routing_strategy_from(&shipped);
            assert!(
                strategy.as_ref().is_some_and(|s| s.has_routing_models()),
                "expected shipped library/models/manifest.json to load verified routing models"
            );
        }
    }

    #[test]
    fn load_routing_strategy_from_dir_handles_missing_and_verifies_sha256() -> Result<()> {
        use sparksmith_core::layout::autoroute::strategy::{
            CostSchedulePolicy, L6_NUM_FEATURES, ModelManifest, ModelManifestEntry, sha256_hex,
        };

        let temp = tempfile::tempdir()?;
        assert!(matches!(
            load_routing_strategy_from_dir(temp.path()),
            Ok(None)
        ));

        let policy = CostSchedulePolicy {
            version: 1,
            input_dim: L6_NUM_FEATURES,
            hidden_dim: 2,
            w1: vec![vec![0.0; L6_NUM_FEATURES]; 2],
            b1: vec![0.0; 2],
            w2: vec![vec![0.0; 2]; 4],
            b2: vec![0.0; 4],
        };
        let policy_bytes = serde_json::to_vec_pretty(&policy)?;
        let hash = sha256_hex(&policy_bytes);
        std::fs::write(temp.path().join("l6_cost_policy.json"), &policy_bytes)?;

        let manifest = ModelManifest {
            version: 1,
            l3a_order: None,
            l3b_portal_gnn: None,
            l4_floorplan_gnn: None,
            l5_flow_placer: None,
            l6_cost_policy: Some(ModelManifestEntry {
                file: "l6_cost_policy.json".into(),
                sha256: hash,
            }),
        };
        std::fs::write(
            temp.path().join("manifest.json"),
            serde_json::to_vec_pretty(&manifest)?,
        )?;
        let loaded = load_routing_strategy_from_dir(temp.path());
        assert!(matches!(loaded, Ok(Some(ref s)) if s.l6.is_some()));

        let mut tampered = policy_bytes;
        tampered.push(b' ');
        std::fs::write(temp.path().join("l6_cost_policy.json"), &tampered)?;
        assert!(load_routing_strategy_from_dir(temp.path()).is_err());
        Ok(())
    }

    #[test]
    fn an_executable_in_the_checkout_finds_its_repository_library() -> Result<()> {
        let checkout = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        let found =
            ShippedLibrary::locate_from(|_| None, Some(checkout.join("target/debug/sparksmith")))?;
        assert_eq!(found.root(), checkout.join(FOLDER));
        Ok(())
    }
}
