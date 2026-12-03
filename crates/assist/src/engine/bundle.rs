//! A plugin's files, read and checked (`docs/decision-engine.md`, "The
//! files of a plugin"): the module, the harnesses and what they share; and
//! which harness a run on a model takes.
use crate::workflow::Loaded;
use crate::workflow::plugin::{
    DATA_FOLDER, HARNESS_FILE, HARNESSES_FOLDER, HarnessFile, POLICIES_FILE, Policies,
    RESULTS_FILE, Results, Selected, Standing, harness_digest, select, standing,
};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::path::Path;

/// Largest file of a bundle the host reads.
pub const MAX_FILE_BYTES: u64 = 4 * 1024 * 1024;
/// Most files of one harness, and of a bundle's `data/`.
pub const MAX_FILES: usize = 512;
/// Deepest folder nesting read.
const MAX_DEPTH: usize = 4;

/// One harness: a folder of data tuned for the models its file lists.
#[derive(Clone, Debug, PartialEq)]
pub struct Harness {
    pub file: HarnessFile,
    pub policies: Policies,
    /// Every file of the folder, by its path within it with `/`
    /// (`prompts/pin-table.md`).
    pub files: BTreeMap<String, Vec<u8>>,
    /// [`harness_digest`] of the files as they are now.
    pub digest: String,
    /// What the evaluation runner measured, when it has.
    pub results: Option<Results>,
    /// A person's own, from their folder; else it came with the plugin.
    pub own: bool,
}

/// A plugin, ready to run.
#[derive(Clone, Debug, PartialEq)]
pub struct Bundle {
    pub loaded: Loaded,
    /// The module's bytes; their hash is the one the manifest names.
    pub module: Vec<u8>,
    /// A person's own harnesses first, then the plugin's in the manifest's
    /// order. An own harness of a shipped name takes that one's place.
    pub harnesses: Vec<Harness>,
    /// The files under `data/`, by their path from the bundle
    /// (`data/maps/type-codes.json`).
    pub data: BTreeMap<String, Vec<u8>>,
}

/// How a run's harness was found.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum How {
    /// The person named it for the connection.
    Named,
    /// It lists the model's exact id.
    Listed,
    /// No harness lists the model: the plugin's fallback.
    Fallback,
    /// No harness lists the model and the plugin names no fallback: the
    /// app's loop settings, with this harness's prompts, schemas and
    /// policies (the first the manifest lists).
    Generic,
}

/// The harness a run takes.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Chosen<'a> {
    pub how: How,
    pub harness: &'a Harness,
    /// Whether the harness is tuned for the model: a measurement of these
    /// files and this module on it.
    pub standing: Standing,
}

impl Chosen<'_> {
    /// The run is offered with the warning that the plugin is not tuned
    /// for this model.
    pub fn warns(&self) -> bool {
        matches!(self.how, How::Fallback | How::Generic)
    }
}

fn read(path: &Path) -> Result<Vec<u8>, String> {
    let size = std::fs::metadata(path)
        .map_err(|e| format!("{}: {e}", path.display()))?
        .len();
    if size > MAX_FILE_BYTES {
        return Err(format!(
            "{} is {size} bytes, more than the {MAX_FILE_BYTES} a plugin's file may be",
            path.display()
        ));
    }
    std::fs::read(path).map_err(|e| format!("{}: {e}", path.display()))
}

/// Every file under `dir`, by its path from `dir` with `/`, each preceded
/// by `prefix`.
fn tree(
    dir: &Path,
    prefix: &str,
    depth: usize,
    out: &mut BTreeMap<String, Vec<u8>>,
) -> Result<(), String> {
    if depth > MAX_DEPTH {
        return Err(format!(
            "{} nests folders more than {MAX_DEPTH} deep",
            dir.display()
        ));
    }
    let entries = std::fs::read_dir(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    for entry in entries {
        let entry = entry.map_err(|e| format!("{}: {e}", dir.display()))?;
        let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
            return Err(format!("{}: a file name is not text", dir.display()));
        };
        let kind = entry
            .file_type()
            .map_err(|e| format!("{}: {e}", entry.path().display()))?;
        let within = format!("{prefix}{name}");
        if kind.is_dir() {
            tree(&entry.path(), &format!("{within}/"), depth + 1, out)?;
        } else if kind.is_file() {
            if out.len() >= MAX_FILES {
                return Err(format!(
                    "{} holds more than {MAX_FILES} files",
                    dir.display()
                ));
            }
            out.insert(within, read(&entry.path())?);
        }
        // A link is not followed: a bundle's files are its own.
    }
    Ok(())
}

fn text<'a>(
    files: &'a BTreeMap<String, Vec<u8>>,
    name: &str,
    origin: &str,
) -> Result<&'a str, String> {
    let bytes = files
        .get(name)
        .ok_or_else(|| format!("harness {origin} has no {name}"))?;
    std::str::from_utf8(bytes).map_err(|_| format!("harness {origin}: {name} is not text"))
}

impl Harness {
    /// Read and check the harness in `dir`, whose folder name is `name`,
    /// for a plugin that declares `loaded`'s decision kinds.
    pub fn load(dir: &Path, name: &str, loaded: &Loaded, own: bool) -> Result<Self, String> {
        let mut files = BTreeMap::new();
        tree(dir, "", 1, &mut files)?;
        let file = HarnessFile::parse(text(&files, HARNESS_FILE, name)?, name)?;
        if file.name != name {
            return Err(format!(
                "harness {name}: its {HARNESS_FILE} names itself {}",
                file.name
            ));
        }
        let policies = Policies::parse(
            text(&files, POLICIES_FILE, name)?,
            &loaded.workflow.decisions,
            name,
        )?;
        let results = match files.get(RESULTS_FILE) {
            Some(_) => Some(Results::parse(text(&files, RESULTS_FILE, name)?, name)?),
            None => None,
        };
        let listed: Vec<(String, Vec<u8>)> = files
            .iter()
            .map(|(path, bytes)| (path.clone(), bytes.clone()))
            .collect();
        Ok(Self {
            file,
            policies,
            digest: harness_digest(&listed),
            files,
            results,
            own,
        })
    }

    /// A file of the harness as text (`prompts/pin-table.md`).
    pub fn text(&self, name: &str) -> Result<&str, String> {
        text(&self.files, name, &self.file.name)
    }
}

impl Bundle {
    /// Read the plugin in `loaded`'s folder: its module, held to the hash
    /// the manifest names, its harnesses and its `data/`. `own` is the
    /// person's folder of harnesses for this plugin, when they have one.
    pub fn load(loaded: Loaded, own: Option<&Path>) -> Result<Self, String> {
        let workflow = &loaded.workflow;
        let Some(named) = &workflow.module else {
            return Err(format!("workflow {} has no module of its own", workflow.id));
        };
        let module = read(&loaded.folder.join(&named.file))?;
        let hash: String = Sha256::digest(&module)
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect();
        if hash != named.sha256 {
            return Err(format!(
                "workflow {}: {} is not the module its manifest names (sha256 {hash}, not {})",
                workflow.id, named.file, named.sha256
            ));
        }
        let mut harnesses = Vec::new();
        if let Some(own) = own.filter(|dir| dir.is_dir()) {
            let mut names: Vec<String> = std::fs::read_dir(own)
                .map_err(|e| format!("{}: {e}", own.display()))?
                .filter_map(|entry| entry.ok())
                .filter(|entry| entry.path().is_dir())
                .filter_map(|entry| entry.file_name().to_str().map(str::to_owned))
                .collect();
            names.sort();
            for name in names {
                harnesses.push(Harness::load(&own.join(&name), &name, &loaded, true)?);
            }
        }
        for name in &workflow.harnesses {
            if harnesses.iter().any(|h| &h.file.name == name) {
                continue;
            }
            let dir = loaded.folder.join(HARNESSES_FOLDER).join(name);
            harnesses.push(Harness::load(&dir, name, &loaded, false)?);
        }
        let mut data = BTreeMap::new();
        let folder = loaded.folder.join(DATA_FOLDER);
        if folder.is_dir() {
            tree(&folder, &format!("{DATA_FOLDER}/"), 1, &mut data)?;
        }
        Ok(Self {
            loaded,
            module,
            harnesses,
            data,
        })
    }

    /// SHA-256 of the module, as the manifest names it.
    pub fn module_sha256(&self) -> &str {
        self.loaded
            .workflow
            .module
            .as_ref()
            .map_or("", |m| m.sha256.as_str())
    }

    fn harness(&self, name: &str) -> Option<&Harness> {
        self.harnesses.iter().find(|h| h.file.name == name)
    }

    /// The harness a run on `model` takes: the one the person `named` for
    /// the connection, else the first that lists the model's exact id, else
    /// the plugin's fallback, else the first the manifest lists under the
    /// app's own loop settings. No model is refused.
    pub fn choose(&self, model: &str, named: Option<&str>) -> Result<Chosen<'_>, String> {
        let workflow = &self.loaded.workflow;
        let files: Vec<HarnessFile> = self.harnesses.iter().map(|h| h.file.clone()).collect();
        let (how, name) = match select(&files, model, named, workflow.fallback.as_deref()) {
            Selected::Named(name) => (How::Named, name.to_owned()),
            Selected::Listed(name) => (How::Listed, name.to_owned()),
            Selected::Fallback(name) => (How::Fallback, name.to_owned()),
            Selected::Generic => (
                How::Generic,
                workflow.harnesses.first().cloned().unwrap_or_default(),
            ),
        };
        let harness = self
            .harness(&name)
            .ok_or_else(|| format!("workflow {} has no harness to run on", workflow.id))?;
        Ok(Chosen {
            how,
            harness,
            standing: standing(
                harness.results.as_ref(),
                model,
                &harness.digest,
                self.module_sha256(),
            ),
        })
    }

    /// A file a `data` request names: `data/…` of the bundle, or
    /// `harness:…` of `harness`.
    pub fn file<'a>(&'a self, harness: &'a Harness, name: &str) -> Option<&'a [u8]> {
        match name.strip_prefix("harness:") {
            Some(within) => harness.files.get(within),
            None => self.data.get(name),
        }
        .map(Vec::as_slice)
    }
}
