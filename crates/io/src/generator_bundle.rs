//! Generator bundles on the shipped library's Generators shelf (slice GP2,
//! docs/generator-plugins.md): one folder per generator,
//!
//! ```text
//! generators/<name>/generator.json   the manifest: module and part files by SHA-256
//! generators/<name>/<name>.wasm      the module
//! generators/<name>/parts/*.solidcraft   the part files its 3D models name
//! ```
//!
//! The bundle is identified, and approved, by one hash: the SHA-256 of the
//! manifest's bytes, which name every other file by its SHA-256. Reading a
//! bundle checks each file against the manifest, so a missing or changed
//! file is refused with the file named.
use crate::library_folder::read_bounded;
use crate::shipped::{Shelf, ShippedLibrary};
use crate::{Error, Result};
use serde::{Deserialize, Serialize};
use sparksmith_core::ids::ContentHash;
use sparksmith_core::library::bundle::asset_hash;
use sparksmith_hub_contract::publish::EntryVersion;
use std::collections::BTreeMap;
use std::path::{Component, Path, PathBuf};

/// The manifest's file name in a bundle.
pub const MANIFEST: &str = "generator.json";
/// The bundle manifest format this program reads.
pub const FORMAT: u32 = 1;
/// Most part files one bundle ships.
pub const MAX_PARTS: usize = 64;
/// Largest manifest read.
const MANIFEST_BYTES: u64 = 256 * 1024;
/// Largest part file read (the document's asset bound).
const PART_BYTES: u64 = sparksmith_core::library::bundle::MAX_ASSET_BYTES as u64;

/// A bundle's manifest (`generator.json`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Manifest {
    pub format: u32,
    /// The generator's folder name.
    pub name: String,
    /// Optional semantic version (`major.minor.patch`) used when overlaying
    /// Hub-synced generator bundles on top of shipped copies.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
    pub module: ManifestFile,
    pub parts: Vec<ManifestPart>,
}

/// A file of the bundle by its path inside the bundle and SHA-256.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ManifestFile {
    pub file: String,
    pub sha256: ContentHash,
}

/// A part file of the bundle, with what a Model of it records.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ManifestPart {
    pub file: String,
    pub sha256: ContentHash,
    pub title: String,
    /// SPDX.
    pub licence: String,
    pub provenance: String,
}

/// A part file read from a bundle.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BundledPart {
    pub entry: ManifestPart,
    pub bytes: Vec<u8>,
}

/// A generator bundle, every file checked against its manifest.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GeneratorBundle {
    /// SHA-256 of the manifest's bytes: the bundle's identity.
    pub hash: ContentHash,
    pub manifest: Manifest,
    pub module: Vec<u8>,
    pub parts: Vec<BundledPart>,
}

impl GeneratorBundle {
    /// The part file `hash`, if the bundle ships it.
    pub fn part(&self, hash: ContentHash) -> Option<&BundledPart> {
        self.parts.iter().find(|p| p.entry.sha256 == hash)
    }

    /// Parsed semantic version from `manifest.version`, if present and valid.
    pub fn parsed_version(&self) -> Option<EntryVersion> {
        self.manifest
            .version
            .as_deref()
            .and_then(EntryVersion::parse)
    }

    /// Names of verified-candidate generator folders directly under `dir`
    /// (folders holding a `generator.json` with a valid generator name), sorted.
    pub fn list_dir(dir: &Path) -> Result<Vec<String>> {
        if !dir.is_dir() {
            return Ok(Vec::new());
        }
        let mut names = Vec::new();
        for entry in std::fs::read_dir(dir)? {
            let entry = entry?;
            if entry.file_type()?.is_dir()
                && entry.path().join(MANIFEST).is_file()
                && let Some(name) = entry.file_name().to_str()
                && valid_name(name)
            {
                names.push(name.to_string());
            }
        }
        names.sort();
        Ok(names)
    }

    /// Load and SHA-256-verify generator bundle `name` from `<dir>/<name>/`.
    pub fn load_from_dir(dir: &Path, name: &str) -> Result<Self> {
        Self::load_from_dir_with_budget(
            dir,
            name,
            sparksmith_core::library::bundle::MAX_PACKED_BYTES as u64,
        )
    }

    fn load_from_dir_with_budget(dir: &Path, name: &str, mut remaining: u64) -> Result<Self> {
        if !valid_name(name) {
            return Err(Error::Invalid(format!(
                "{name:?} is not a generator name: lower-case letters, digits, - and _."
            )));
        }
        let bundle_dir = dir.join(name);
        let manifest_path = bundle_dir.join(MANIFEST);
        if !manifest_path.is_file() {
            return Err(Error::Invalid(format!(
                "No generator {name} found in {}.",
                dir.display()
            )));
        }
        let bytes = read_bounded(
            &manifest_path,
            usize::try_from(MANIFEST_BYTES).unwrap_or(usize::MAX),
        )?;
        let manifest: Manifest = serde_json::from_slice(&bytes).map_err(|e| {
            Error::Invalid(format!(
                "The manifest of the generator {name} cannot be read: {e}."
            ))
        })?;
        if manifest.format != FORMAT {
            return Err(Error::Invalid(format!(
                "The generator {name} is a bundle of format {}; this program reads format {FORMAT}.",
                manifest.format
            )));
        }
        if manifest.name != name || manifest.parts.len() > MAX_PARTS {
            return Err(Error::Invalid(format!(
                "The manifest of the generator {name} names another generator or more than {MAX_PARTS} part files."
            )));
        }
        let module_limit = u64::try_from(sparksmith_core::library::generated::MAX_MODULE_BYTES)
            .unwrap_or(u64::MAX);
        let module = read_checked_file(&bundle_dir, name, &manifest.module, module_limit, &mut remaining)?;
        let mut parts = Vec::with_capacity(manifest.parts.len());
        for entry in &manifest.parts {
            let file = ManifestFile {
                file: entry.file.clone(),
                sha256: entry.sha256,
            };
            parts.push(BundledPart {
                bytes: read_checked_file(&bundle_dir, name, &file, PART_BYTES, &mut remaining)?,
                entry: entry.clone(),
            });
        }
        Ok(Self {
            hash: asset_hash(&bytes),
            manifest,
            module,
            parts,
        })
    }

    /// Load shipped `Shelf::Generators` bundles and overlay any verified
    /// Hub-synced generator bundles from `hub_mirror_dirs` (typically
    /// `<cache>/registry/origins/<origin-digest>/generators/`).
    ///
    /// Corrupted or unreadable Hub mirror entries are skipped cleanly so
    /// offline shipped generators always stay usable. When both shipped and
    /// Hub provide the same generator name, the Hub copy wins unless its
    /// parsed `version` is strictly older than the shipped copy.
    pub fn load_merged(
        shipped: &ShippedLibrary,
        hub_mirror_dirs: &[PathBuf],
    ) -> Result<BTreeMap<String, Self>> {
        let mut merged: BTreeMap<String, Self> = BTreeMap::new();
        for name in shipped.generators()? {
            if let Ok(bundle) = shipped.generator(&name) {
                merged.insert(name, bundle);
            }
        }
        for dir in hub_mirror_dirs {
            let Ok(names) = Self::list_dir(dir) else {
                continue;
            };
            for name in names {
                let Ok(candidate) = Self::load_from_dir(dir, &name) else {
                    continue;
                };
                let prefer = match merged.get(&name) {
                    None => true,
                    Some(existing) => should_prefer_overlay(existing, &candidate),
                };
                if prefer {
                    merged.insert(name, candidate);
                }
            }
        }
        Ok(merged)
    }

    /// Load a single generator bundle by `name`, overlaying verified Hub
    /// mirror copies over the shipped library and falling back to shipped if
    /// Hub mirrors are absent or corrupted.
    pub fn load_named_merged(
        name: &str,
        shipped: &ShippedLibrary,
        hub_mirror_dirs: &[PathBuf],
    ) -> Result<Self> {
        if !valid_name(name) {
            return Err(Error::Invalid(format!(
                "{name:?} is not a generator name: lower-case letters, digits, - and _."
            )));
        }
        let mut best = shipped.generator(name).ok();
        for dir in hub_mirror_dirs {
            if let Ok(candidate) = Self::load_from_dir(dir, name) {
                let prefer = match &best {
                    None => true,
                    Some(existing) => should_prefer_overlay(existing, &candidate),
                };
                if prefer {
                    best = Some(candidate);
                }
            }
        }
        match best {
            Some(bundle) => Ok(bundle),
            None => shipped.generator(name),
        }
    }
}

/// Whether `overlay` (from a Hub mirror) should supersede `existing` (shipped or
/// an earlier mirror): never downgrades an explicit semantic version.
fn should_prefer_overlay(existing: &GeneratorBundle, overlay: &GeneratorBundle) -> bool {
    if existing.hash == overlay.hash {
        return false;
    }
    match (existing.parsed_version(), overlay.parsed_version()) {
        (Some(old), Some(new)) => new > old,
        (Some(_), None) => false,
        (None, Some(_)) => true,
        (None, None) => true,
    }
}

/// Validate a relative file path inside a generator bundle (no `..`, no root).
pub(crate) fn check_bundle_rel_path(path: &str) -> Result<&Path> {
    let rel = Path::new(path);
    if path.is_empty()
        || rel.is_absolute()
        || rel
            .components()
            .any(|part| !matches!(part, Component::Normal(_)))
    {
        return Err(Error::Invalid(format!(
            "{path:?} is not a relative file path inside a generator bundle."
        )));
    }
    Ok(rel)
}

fn read_checked_file(
    bundle_dir: &Path,
    name: &str,
    file: &ManifestFile,
    limit: u64,
    remaining: &mut u64,
) -> Result<Vec<u8>> {
    let rel = check_bundle_rel_path(&file.file)?;
    let full = bundle_dir.join(rel);
    let cap = limit.min(*remaining);
    let bytes = read_bounded(&full, usize::try_from(cap).unwrap_or(usize::MAX)).map_err(|e| {
        match e {
            Error::TooLarge(_) if *remaining < limit => Error::TooLarge(format!(
                "The generator payload budget was exceeded reading {name}/{}.",
                file.file
            )),
            Error::Io(_) => Error::Invalid(format!(
                "The generator {name} lacks {}, which its manifest names.",
                file.file
            )),
            other => other,
        }
    })?;
    let actual = asset_hash(&bytes);
    if actual != file.sha256 {
        return Err(Error::Invalid(format!(
            "The generator {name}'s {} has been changed: its manifest records sha256 {}, the file hashes to sha256 {actual}.",
            file.file, file.sha256
        )));
    }
    *remaining -= bytes.len() as u64;
    Ok(bytes)
}

/// Scan `<cache>/registry/origins/*/generators/` and return every existing Hub
/// generator mirror directory in deterministic sorted order.
pub fn hub_generator_dirs_in_cache(cache: &Path) -> Vec<PathBuf> {
    let origins = cache.join("registry").join("origins");
    let Ok(entries) = std::fs::read_dir(origins) else {
        return Vec::new();
    };
    let mut dirs = Vec::new();
    for entry in entries.flatten() {
        let gens = entry.path().join("generators");
        if gens.is_dir() {
            dirs.push(gens);
        }
    }
    dirs.sort();
    dirs
}

/// Discover Hub-synced generator mirror directories under the current user's
/// cache directory (`UserDirs::from_env()`). Returns empty cleanly if unavailable.
pub fn default_hub_generator_dirs() -> Vec<PathBuf> {
    crate::settings::UserDirs::from_env()
        .map(|dirs| hub_generator_dirs_in_cache(&dirs.cache))
        .unwrap_or_default()
}

pub fn valid_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 64
        && name
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-' || c == '_')
}

impl ShippedLibrary {
    /// The names of the shipped generator bundles (folders under
    /// `generators/` holding a manifest), sorted.
    pub fn generators(&self) -> Result<Vec<String>> {
        let dir = self.shelf(Shelf::Generators);
        if !dir.is_dir() {
            return Ok(Vec::new());
        }
        let mut names = Vec::new();
        for entry in std::fs::read_dir(dir)? {
            let entry = entry?;
            if entry.file_type()?.is_dir()
                && entry.path().join(MANIFEST).is_file()
                && let Some(name) = entry.file_name().to_str()
                && valid_name(name)
            {
                names.push(name.to_string());
            }
        }
        names.sort();
        Ok(names)
    }

    /// Sorted bundle names and their content revisions. A manifest names all
    /// module and part bytes by hash, so the index need not load those bytes
    /// to check whether it can reuse previously evaluated presets.
    pub fn generator_revisions(&self) -> Result<Vec<(String, ContentHash)>> {
        self.generators()?
            .into_iter()
            .map(|name| {
                let bytes = self.read(
                    Shelf::Generators,
                    &format!("{name}/{MANIFEST}"),
                    MANIFEST_BYTES,
                )?;
                Ok((name, asset_hash(&bytes)))
            })
            .collect()
    }

    /// The shipped generator bundle `name`, each file checked against the
    /// manifest. A missing bundle names the folder it was looked for in; a
    /// missing or changed file of the bundle is named.
    pub fn generator(&self, name: &str) -> Result<GeneratorBundle> {
        self.generator_with_budget(
            name,
            sparksmith_core::library::bundle::MAX_PACKED_BYTES as u64,
        )
    }

    fn generator_with_budget(&self, name: &str, mut remaining: u64) -> Result<GeneratorBundle> {
        if !valid_name(name) {
            return Err(Error::Invalid(format!(
                "{name:?} is not a generator name: lower-case letters, digits, - and _."
            )));
        }
        if !self
            .shelf(Shelf::Generators)
            .join(name)
            .join(MANIFEST)
            .is_file()
        {
            let shipped = self.generators().unwrap_or_default();
            return Err(Error::Invalid(format!(
                "No generator {name} is shipped in {}; shipped: {}.",
                self.shelf(Shelf::Generators).display(),
                if shipped.is_empty() {
                    "none".to_string()
                } else {
                    shipped.join(", ")
                }
            )));
        }
        let bytes = self.read(
            Shelf::Generators,
            &format!("{name}/{MANIFEST}"),
            MANIFEST_BYTES,
        )?;
        let manifest: Manifest = serde_json::from_slice(&bytes).map_err(|e| {
            Error::Invalid(format!(
                "The manifest of the generator {name} cannot be read: {e}."
            ))
        })?;
        if manifest.format != FORMAT {
            return Err(Error::Invalid(format!(
                "The generator {name} is a bundle of format {}; this program reads format {FORMAT}.",
                manifest.format
            )));
        }
        if manifest.name != name || manifest.parts.len() > MAX_PARTS {
            return Err(Error::Invalid(format!(
                "The manifest of the generator {name} names another generator or more than {MAX_PARTS} part files."
            )));
        }
        let module_limit = u64::try_from(sparksmith_core::library::generated::MAX_MODULE_BYTES)
            .unwrap_or(u64::MAX);
        let module = self.checked(name, &manifest.module, module_limit, &mut remaining)?;
        let mut parts = Vec::with_capacity(manifest.parts.len());
        for entry in &manifest.parts {
            let file = ManifestFile {
                file: entry.file.clone(),
                sha256: entry.sha256,
            };
            parts.push(BundledPart {
                bytes: self.checked(name, &file, PART_BYTES, &mut remaining)?,
                entry: entry.clone(),
            });
        }
        Ok(GeneratorBundle {
            hash: asset_hash(&bytes),
            manifest,
            module,
            parts,
        })
    }

    /// The bytes of `file` in bundle `name`, refused when missing or not
    /// what the manifest records.
    fn checked(
        &self,
        name: &str,
        file: &ManifestFile,
        limit: u64,
        remaining: &mut u64,
    ) -> Result<Vec<u8>> {
        let path = format!("{name}/{}", file.file);
        let bytes = self
            .read(Shelf::Generators, &path, limit.min(*remaining))
            .map_err(|e| match e {
                Error::TooLarge(_) if *remaining < limit =>
                    Error::TooLarge(format!("The generator payload budget was exceeded reading {path}.")),
                Error::Io(_) => Error::Invalid(format!(
                    "The generator {name} lacks {}, which its manifest names. Reinstall Sparksmith.",
                    file.file
                )),
                other => other,
            })?;
        let actual = asset_hash(&bytes);
        if actual != file.sha256 {
            return Err(Error::Invalid(format!(
                "The generator {name}'s {} has been changed: its manifest records sha256 {}, the file hashes to sha256 {actual}. Reinstall Sparksmith.",
                file.file, file.sha256
            )));
        }
        *remaining -= bytes.len() as u64;
        Ok(bytes)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::shipped::MARKER;

    fn bundle(root: &std::path::Path) -> Result<()> {
        let dir = root.join("generators/chip");
        std::fs::create_dir_all(dir.join("parts"))?;
        std::fs::write(dir.join("chip.wasm"), b"\0asm")?;
        std::fs::write(dir.join("parts/a.solidcraft"), b"{}")?;
        let manifest = Manifest {
            format: FORMAT,
            name: "chip".into(),
            version: None,
            module: ManifestFile {
                file: "chip.wasm".into(),
                sha256: asset_hash(b"\0asm"),
            },
            parts: vec![ManifestPart {
                file: "parts/a.solidcraft".into(),
                sha256: asset_hash(b"{}"),
                title: "A".into(),
                licence: "MIT".into(),
                provenance: "Original.".into(),
            }],
        };
        std::fs::write(
            dir.join(MANIFEST),
            serde_json::to_vec_pretty(&manifest).map_err(|e| Error::Invalid(e.to_string()))?,
        )?;
        Ok(())
    }

    #[test]
    fn generator_payload_budget_counts_module_and_parts() -> Result<()> {
        let temp = tempfile::tempdir()?;
        std::fs::write(temp.path().join(MARKER), r#"{"format":1}"#)?;
        bundle(temp.path())?;
        let shipped = ShippedLibrary::at(temp.path())?;
        assert_eq!(shipped.generator_with_budget("chip", 6)?.parts.len(), 1);
        assert!(matches!(shipped.generator_with_budget("chip", 5),
            Err(Error::TooLarge(m)) if m.contains("generator payload budget")));
        Ok(())
    }

    #[test]
    fn a_bundle_is_read_by_name_and_checked_file_by_file() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let root = temp.path().join("library");
        std::fs::create_dir_all(&root)?;
        std::fs::write(root.join(MARKER), "{\"format\":1}\n")?;
        bundle(&root)?;
        let shipped = ShippedLibrary::at(&root)?;
        assert_eq!(shipped.generators()?, vec!["chip".to_string()]);
        let read = shipped.generator("chip")?;
        assert_eq!(read.module, b"\0asm");
        assert_eq!(
            read.part(asset_hash(b"{}")).map(|p| p.bytes.clone()),
            Some(b"{}".to_vec())
        );
        assert!(matches!(
            shipped.generator("../chip"),
            Err(Error::Invalid(_))
        ));
        assert!(
            matches!(shipped.generator("gone"), Err(Error::Invalid(m)) if m.contains("shipped: chip"))
        );
        // A changed part file is refused, named.
        std::fs::write(root.join("generators/chip/parts/a.solidcraft"), b"[]")?;
        let changed = shipped.generator("chip");
        assert!(
            matches!(&changed, Err(Error::Invalid(m)) if m.contains("parts/a.solidcraft has been changed")),
            "{changed:?}"
        );
        // A missing one too.
        std::fs::remove_file(root.join("generators/chip/parts/a.solidcraft"))?;
        let missing = shipped.generator("chip");
        assert!(
            matches!(&missing, Err(Error::Invalid(m)) if m.contains("lacks parts/a.solidcraft")),
            "{missing:?}"
        );
        Ok(())
    }

    fn write_bundle_dir(
        dir: &Path,
        name: &str,
        version: Option<&str>,
        module: &[u8],
    ) -> Result<ContentHash> {
        let bdir = dir.join(name);
        std::fs::create_dir_all(&bdir)?;
        std::fs::write(bdir.join(format!("{name}.wasm")), module)?;
        let manifest = Manifest {
            format: FORMAT,
            name: name.into(),
            version: version.map(str::to_owned),
            module: ManifestFile {
                file: format!("{name}.wasm"),
                sha256: asset_hash(module),
            },
            parts: Vec::new(),
        };
        let bytes =
            serde_json::to_vec_pretty(&manifest).map_err(|e| Error::Invalid(e.to_string()))?;
        std::fs::write(bdir.join(MANIFEST), &bytes)?;
        Ok(asset_hash(&bytes))
    }

    #[test]
    fn load_merged_overlays_newer_hub_generators_and_falls_back_on_corruption() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let shipped_root = temp.path().join("library");
        std::fs::create_dir_all(shipped_root.join("generators"))?;
        std::fs::write(shipped_root.join(MARKER), "{\"format\":1}\n")?;
        write_bundle_dir(
            &shipped_root.join("generators"),
            "chip",
            Some("1.0.0"),
            b"\0asm-shipped",
        )?;
        let shipped = ShippedLibrary::at(&shipped_root)?;

        // Hub mirror provides:
        // 1. Newer version of `chip` (1.2.0) -> wins over shipped 1.0.0
        // 2. Brand-new `usb-c-receptacle` (1.0.0) -> added out-of-sync with app release
        // 3. Corrupted `bad-gen` -> skipped cleanly without breaking load_merged
        let hub_gens = temp
            .path()
            .join("cache/registry/origins/abc123/generators");
        write_bundle_dir(&hub_gens, "chip", Some("1.2.0"), b"\0asm-hub-v12")?;
        write_bundle_dir(
            &hub_gens,
            "usb-c-receptacle",
            Some("1.0.0"),
            b"\0asm-usbc",
        )?;
        write_bundle_dir(&hub_gens, "bad-gen", Some("1.0.0"), b"\0asm-good")?;
        std::fs::write(hub_gens.join("bad-gen/bad-gen.wasm"), b"\0asm-tampered")?;

        let mirror_dirs = hub_generator_dirs_in_cache(&temp.path().join("cache"));
        assert_eq!(mirror_dirs, vec![hub_gens.clone()]);

        let merged = GeneratorBundle::load_merged(&shipped, &mirror_dirs)?;
        assert_eq!(
            merged.keys().cloned().collect::<Vec<_>>(),
            vec!["chip".to_string(), "usb-c-receptacle".to_string()]
        );
        assert_eq!(merged["chip"].module, b"\0asm-hub-v12");
        assert_eq!(merged["usb-c-receptacle"].module, b"\0asm-usbc");

        // Corrupt the Hub copy of `chip` -> falls back cleanly to shipped offline copy!
        std::fs::write(hub_gens.join("chip/chip.wasm"), b"\0asm-corrupt")?;
        let chip = GeneratorBundle::load_named_merged("chip", &shipped, &mirror_dirs)?;
        assert_eq!(chip.module, b"\0asm-shipped");

        // Older Hub version never downgrades shipped.
        write_bundle_dir(&hub_gens, "chip", Some("0.9.0"), b"\0asm-old")?;
        let chip2 = GeneratorBundle::load_named_merged("chip", &shipped, &mirror_dirs)?;
        assert_eq!(chip2.module, b"\0asm-shipped");
        Ok(())
    }
}
