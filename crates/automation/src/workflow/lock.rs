//! The workflows' versions lock (`library/assist/workflows/versions.lock`):
//! each shipped workflow and plugin bundle with its version and the digest
//! of every file in its folder. A bundle whose files change keeps the lock
//! only with a newer version, so a version names one content, and a
//! person's copy is newer than the shipped one exactly when its version is
//! ([`super::load::list`]). `cargo xtask workflows --check` holds it,
//! `--update` records it once the versions are right.
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};

/// The lock's file name, in the shipped workflows' folder.
pub const LOCK_FILE: &str = "versions.lock";
/// The one format of the lock.
pub const LOCK_FORMAT: u32 = 1;
/// The most files of one bundle the digest reads.
const MAX_FILES: usize = 4096;
/// The deepest folder of a bundle the digest reads.
const MAX_DEPTH: usize = 8;

/// The lock as stored.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Lock {
    pub format: u32,
    pub workflows: Vec<Locked>,
}

/// One bundle in the lock.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Locked {
    pub id: String,
    pub version: String,
    /// `sha256:` over every file of the folder ([`bundle_digest`]).
    pub digest: String,
    /// The folder, relative to the repository's root.
    pub folder: String,
}

/// `sha256:` over every file under `folder`, by relative path in order,
/// each preceded by its path and length; symbolic links and anything
/// beyond [`MAX_FILES`] files or [`MAX_DEPTH`] folders are refused.
pub fn bundle_digest(folder: &Path) -> Result<String, String> {
    let mut files = Vec::new();
    walk(folder, folder, 0, &mut files)?;
    files.sort();
    let mut hash = Sha256::new();
    for relative in &files {
        let bytes = std::fs::read(folder.join(relative))
            .map_err(|e| format!("{}: {e}", folder.join(relative).display()))?;
        let name = relative.to_string_lossy().replace('\\', "/");
        hash.update(name.as_bytes());
        hash.update([0]);
        hash.update((bytes.len() as u64).to_le_bytes());
        hash.update(&bytes);
    }
    let hex: String = hash.finalize().iter().map(|b| format!("{b:02x}")).collect();
    Ok(format!("sha256:{hex}"))
}

fn walk(root: &Path, dir: &Path, depth: usize, out: &mut Vec<PathBuf>) -> Result<(), String> {
    if depth > MAX_DEPTH {
        return Err(format!(
            "{}: deeper than {MAX_DEPTH} folders",
            dir.display()
        ));
    }
    let entries = std::fs::read_dir(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    for entry in entries {
        let entry = entry.map_err(|e| format!("{}: {e}", dir.display()))?;
        let path = entry.path();
        let kind = entry
            .file_type()
            .map_err(|e| format!("{}: {e}", path.display()))?;
        if kind.is_symlink() {
            return Err(format!("{}: a symbolic link", path.display()));
        } else if kind.is_dir() {
            walk(root, &path, depth + 1, out)?;
        } else if kind.is_file() {
            if out.len() >= MAX_FILES {
                return Err(format!("{}: more than {MAX_FILES} files", root.display()));
            }
            let relative = path
                .strip_prefix(root)
                .map_err(|e| format!("{}: {e}", path.display()))?;
            out.push(relative.to_owned());
        }
    }
    Ok(())
}

/// What the lock asks of `current` against `locked`: each bundle whose
/// digest changed needs a version newer than its locked one, and a version
/// never goes back. Empty when it holds.
pub fn ratchet(locked: &Lock, current: &[Locked]) -> Vec<String> {
    let mut problems = Vec::new();
    for now in current {
        let Some(was) = locked.workflows.iter().find(|w| w.id == now.id) else {
            continue;
        };
        let (Some(old), Some(new)) = (
            super::parse_version(&was.version),
            super::parse_version(&now.version),
        ) else {
            problems.push(format!(
                "{}: version {:?} or {:?} is not major.minor",
                now.id, was.version, now.version
            ));
            continue;
        };
        if new < old {
            problems.push(format!(
                "{}: version {} goes back from the locked {}",
                now.id, now.version, was.version
            ));
        } else if now.digest != was.digest && new == old {
            problems.push(format!(
                "{} ({}): its files changed, still at version {}; raise the version in its workflow.json",
                now.id, now.folder, now.version
            ));
        }
    }
    problems
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::workflow::{WORKFLOW_FILE, Workflow};

    type Fallible = Result<(), Box<dyn std::error::Error>>;

    fn repo() -> PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../..")
    }

    fn lock_path() -> PathBuf {
        repo().join("library/assist/workflows").join(LOCK_FILE)
    }

    /// Every bundle in the repository: the shipped workflows, and the
    /// plugins' bundles (`plugins/<crate>/<id>/`), by id.
    fn current() -> Result<Vec<Locked>, Box<dyn std::error::Error>> {
        let root = repo();
        let mut folders = Vec::new();
        for parent in [root.join("library/assist/workflows")] {
            for entry in std::fs::read_dir(&parent)? {
                folders.push(entry?.path());
            }
        }
        for plugin in std::fs::read_dir(root.join("plugins"))? {
            let plugin = plugin?.path();
            if plugin.is_dir() {
                for entry in std::fs::read_dir(&plugin)? {
                    folders.push(entry?.path());
                }
            }
        }
        let mut out = Vec::new();
        for folder in folders {
            let manifest = folder.join(WORKFLOW_FILE);
            if !manifest.is_file() {
                continue;
            }
            let workflow = Workflow::parse(&std::fs::read_to_string(&manifest)?, "lock")?;
            let relative = folder
                .strip_prefix(&root)?
                .to_string_lossy()
                .replace('\\', "/");
            out.push(Locked {
                id: workflow.id,
                version: workflow.version,
                digest: bundle_digest(&folder)?,
                folder: relative,
            });
        }
        out.sort_by(|a, b| a.id.cmp(&b.id));
        Ok(out)
    }

    fn text(lock: &Lock) -> Result<String, serde_json::Error> {
        let rows: Vec<String> = lock
            .workflows
            .iter()
            .map(serde_json::to_string)
            .collect::<Result<_, _>>()?;
        Ok(format!(
            "{{\"format\": {}, \"workflows\": [\n {}\n]}}\n",
            lock.format,
            rows.join(",\n ")
        ))
    }

    /// The lock holds: every bundle whose files changed has a newer
    /// version. With `SPARKSMITH_WORKFLOWS_UPDATE=1` (`cargo xtask
    /// workflows --update`) it is recorded, once it holds.
    #[test]
    fn the_lock_holds() -> Fallible {
        let current = current()?;
        let path = lock_path();
        let locked: Option<Lock> = match std::fs::read(&path) {
            Ok(bytes) => Some(serde_json::from_slice(&bytes)?),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
            Err(error) => return Err(error.into()),
        };
        let problems = locked
            .as_ref()
            .map(|locked| ratchet(locked, &current))
            .unwrap_or_default();
        let now = Lock {
            format: LOCK_FORMAT,
            workflows: current,
        };
        if std::env::var_os("SPARKSMITH_WORKFLOWS_UPDATE").is_some() {
            if !problems.is_empty() {
                return Err(format!("{LOCK_FILE} not updated:\n{}", problems.join("\n")).into());
            }
            std::fs::write(&path, text(&now)?)?;
            return Ok(());
        }
        let Some(locked) = locked else {
            return Err(
                format!("{LOCK_FILE} is missing: run cargo xtask workflows --update").into(),
            );
        };
        if !problems.is_empty() {
            return Err(format!(
                "a workflow changed without a new version (library/assist/workflows/{LOCK_FILE}):\n{}",
                problems.join("\n")
            )
            .into());
        }
        if locked != now {
            return Err(format!(
                "library/assist/workflows/{LOCK_FILE} is behind (a new version or a new workflow): run cargo xtask workflows --update"
            )
            .into());
        }
        Ok(())
    }

    fn locked(id: &str, version: &str, digest: &str) -> Locked {
        Locked {
            id: id.into(),
            version: version.into(),
            digest: digest.into(),
            folder: format!("plugins/{id}/{id}"),
        }
    }

    #[test]
    fn changed_files_need_a_newer_version_and_a_version_never_goes_back() {
        let lock = Lock {
            format: LOCK_FORMAT,
            workflows: vec![locked("part-design", "0.2", "sha256:a")],
        };
        assert!(ratchet(&lock, &[locked("part-design", "0.2", "sha256:a")]).is_empty());
        let same = ratchet(&lock, &[locked("part-design", "0.2", "sha256:b")]);
        assert!(
            same.first()
                .is_some_and(|p| p.contains("its files changed, still at version 0.2")),
            "{same:?}"
        );
        assert!(ratchet(&lock, &[locked("part-design", "0.3", "sha256:b")]).is_empty());
        let back = ratchet(&lock, &[locked("part-design", "0.1", "sha256:a")]);
        assert!(
            back.first().is_some_and(|p| p.contains("goes back")),
            "{back:?}"
        );
        // A new workflow needs nothing of the lock but to be recorded.
        assert!(ratchet(&lock, &[locked("kicad-import", "0.1", "sha256:c")]).is_empty());
    }

    #[test]
    fn the_digest_reads_every_file_and_its_path() -> Fallible {
        let temp = tempfile::tempdir()?;
        let dir = temp.path();
        std::fs::create_dir_all(dir.join("data/maps"))?;
        std::fs::write(dir.join("workflow.json"), "{}")?;
        std::fs::write(dir.join("data/maps/a.json"), "[1]")?;
        let first = bundle_digest(dir)?;
        std::fs::write(dir.join("data/maps/a.json"), "[2]")?;
        let second = bundle_digest(dir)?;
        assert_ne!(first, second, "a nested file's content counts");
        std::fs::rename(dir.join("data/maps/a.json"), dir.join("data/maps/b.json"))?;
        assert_ne!(bundle_digest(dir)?, second, "its path counts");
        Ok(())
    }
}
