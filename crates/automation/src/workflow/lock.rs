//! The workflows' versions lock (`library/assist/workflows/versions.lock`):
//! each shipped workflow and plugin bundle with its version and the digest
//! of every file in its folder. A bundle whose files change keeps the lock
//! only with a newer version, so a version names one content, and a
//! person's copy is newer than the shipped one exactly when its version is
//! ([`super::load::list`]). `cargo xtask workflows --check` holds it,
//! `--update` records it once the versions are right.
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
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
    /// Each command-surface entry the bundle names (in its module, its
    /// prompts or its method), with the entry's schema and reply digests
    /// (`schema:reply`, as `crates/automation/surface.lock` records them)
    /// when the bundle was last recorded against them ([`lagging`]).
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub calls: BTreeMap<String, String>,
}

/// The command surface as `crates/automation/surface.lock` records it:
/// each module's version and each of its entries' schema and reply
/// digests.
#[derive(Clone, Debug, Default, Deserialize)]
pub struct Surface {
    pub modules: Vec<SurfaceModule>,
}

#[derive(Clone, Debug, Default, Deserialize)]
pub struct SurfaceModule {
    pub id: String,
    pub version: String,
    pub entries: Vec<SurfaceEntry>,
}

#[derive(Clone, Debug, Default, Deserialize)]
pub struct SurfaceEntry {
    pub name: String,
    pub schema: String,
    pub reply: String,
}

impl Surface {
    /// The module of entry `name` with its version, and the entry's
    /// fingerprint (`schema:reply`).
    fn entry(&self, name: &str) -> Option<(&SurfaceModule, String)> {
        self.modules.iter().find_map(|module| {
            module
                .entries
                .iter()
                .find(|e| e.name == name)
                .map(|e| (module, format!("{}:{}", e.schema, e.reply)))
        })
    }
}

/// The surface entries `folder`'s files name, with each one's fingerprint
/// now: what the bundle calls, whether from its module or as text in its
/// prompts and method. In text a name counts whole (not part of a longer
/// one). A module's string constants sit packed against each other with
/// nothing between them, so in a file that is not text any occurrence
/// counts: that can only count a call too many, never miss one.
pub fn calls(folder: &Path, surface: &Surface) -> Result<BTreeMap<String, String>, String> {
    let mut files = Vec::new();
    walk(folder, folder, 0, &mut files)?;
    let mut found = BTreeMap::new();
    let part = |b: u8| b.is_ascii_alphanumeric() || b == b'_' || b == b'.';
    for relative in &files {
        let bytes = std::fs::read(folder.join(relative))
            .map_err(|e| format!("{}: {e}", folder.join(relative).display()))?;
        let text = std::str::from_utf8(&bytes).is_ok();
        for module in &surface.modules {
            for entry in &module.entries {
                let name = entry.name.as_bytes();
                let named = bytes.windows(name.len()).enumerate().any(|(at, window)| {
                    window == name
                        && (!text
                            || (at == 0 || !part(bytes[at - 1]))
                                && match bytes.get(at + name.len()) {
                                    // A name ends at a dot only where a sentence
                                    // does: `entry.` then a space or the end.
                                    Some(b'.') => {
                                        bytes.get(at + name.len() + 1).is_none_or(|b| !part(*b))
                                    }
                                    Some(b) => !part(*b),
                                    None => true,
                                })
                });
                if named {
                    found.insert(
                        entry.name.clone(),
                        format!("{}:{}", entry.schema, entry.reply),
                    );
                }
            }
        }
    }
    Ok(found)
}

/// What the lock asks of each bundle's declared `needs` against the entries
/// it calls: every module it calls is declared, at a version the host has;
/// and an entry whose schema or reply changed since the bundle was recorded
/// against it (or one it newly calls) needs the bundle's `needs` raised to
/// the module's version now, unless the bundle is `reviewed` (its author
/// recorded that it does not use what changed). A requirement that lags
/// fails open: the bundle would run on a host that lacks what it reads.
pub fn lagging(
    locked: &Lock,
    current: &[Locked],
    needs: &BTreeMap<String, Vec<super::Need>>,
    surface: &Surface,
    reviewed: &[String],
) -> Vec<String> {
    let mut problems = Vec::new();
    for now in current {
        let was = locked.workflows.iter().find(|w| w.id == now.id);
        let declared = needs.get(&now.id).map(Vec::as_slice).unwrap_or_default();
        for (entry, fingerprint) in &now.calls {
            let Some((module, _)) = surface.entry(entry) else {
                continue;
            };
            let Some(host) = super::parse_version(&module.version) else {
                problems.push(format!(
                    "the surface's {} version {:?} is not major.minor",
                    module.id, module.version
                ));
                continue;
            };
            let Some(need) = declared.iter().find(|n| n.module == module.id) else {
                problems.push(format!(
                    "{}: it calls {entry} but declares no need of the module {}; add {{\"module\": \"{}\", \"major\": {}, \"minor\": {}}} to its needs",
                    now.id, module.id, module.id, host.0, host.1
                ));
                continue;
            };
            if (need.major, need.minor) > host || need.major != host.0 {
                problems.push(format!(
                    "{}: it needs {} {}.{}, which the host does not have ({} is {})",
                    now.id, module.id, need.major, need.minor, module.id, module.version
                ));
                continue;
            }
            let recorded = was.and_then(|w| w.calls.get(entry));
            if recorded == Some(fingerprint)
                || (need.major, need.minor) == host
                || reviewed.iter().any(|r| r == &now.id)
            {
                continue;
            }
            let what = if recorded.is_some() {
                "changed since the bundle was recorded against it"
            } else {
                "the bundle did not call when it was recorded"
            };
            problems.push(format!(
                "{}: it calls {entry} ({} {}), which {what}, and it still needs {} {}.{}. Raise its needs to {} {} (and its version), or, if it does not use what changed, record that: cargo xtask workflows --update --reviewed {}",
                now.id,
                module.id,
                module.version,
                module.id,
                need.major,
                need.minor,
                module.id,
                module.version,
                now.id
            ));
        }
    }
    problems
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

    /// The command surface as committed.
    fn surface() -> Result<Surface, Box<dyn std::error::Error>> {
        let bytes = std::fs::read(repo().join("crates/automation/surface.lock"))?;
        Ok(serde_json::from_slice(&bytes)?)
    }

    /// Every bundle in the repository: the shipped workflows, and the
    /// plugins' bundles (`plugins/<crate>/<id>/`), by id, with the
    /// entries each calls; and each bundle's declared needs.
    #[allow(clippy::type_complexity)]
    fn current(
        surface: &Surface,
    ) -> Result<
        (Vec<Locked>, BTreeMap<String, Vec<crate::workflow::Need>>),
        Box<dyn std::error::Error>,
    > {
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
        let mut needs = BTreeMap::new();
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
            needs.insert(workflow.id.clone(), workflow.needs.clone());
            out.push(Locked {
                id: workflow.id,
                version: workflow.version,
                digest: bundle_digest(&folder)?,
                folder: relative,
                calls: calls(&folder, surface)?,
            });
        }
        out.sort_by(|a, b| a.id.cmp(&b.id));
        Ok((out, needs))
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
        let surface = surface()?;
        let (current, needs) = current(&surface)?;
        let path = lock_path();
        let locked: Option<Lock> = match std::fs::read(&path) {
            Ok(bytes) => Some(serde_json::from_slice(&bytes)?),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
            Err(error) => return Err(error.into()),
        };
        // `--update --reviewed ID,…`: bundles whose authors recorded that
        // they do not use what changed in the entries they call.
        let reviewed: Vec<String> = std::env::var("SPARKSMITH_WORKFLOWS_REVIEWED")
            .unwrap_or_default()
            .split(',')
            .map(|id| id.trim().to_owned())
            .filter(|id| !id.is_empty())
            .collect();
        let problems = locked
            .as_ref()
            .map(|locked| {
                let mut problems = ratchet(locked, &current);
                problems.extend(lagging(locked, &current, &needs, &surface, &reviewed));
                problems
            })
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
            calls: BTreeMap::new(),
        }
    }

    fn need(module: &str, major: u16, minor: u16) -> crate::workflow::Need {
        crate::workflow::Need {
            module: module.into(),
            major,
            minor,
        }
    }

    /// The guard on `needs`: a bundle calling an entry whose schema or
    /// reply changed with its module's new version fails while it still
    /// needs the older version, naming the bundle and the entry; raising
    /// its needs, or recording that it does not use the change, clears it.
    /// An unchanged entry in a raised module asks nothing.
    #[test]
    fn a_need_that_lags_a_changed_entry_fails_naming_the_bundle_and_the_call() {
        let surface = Surface {
            modules: vec![SurfaceModule {
                id: "assist".into(),
                version: "2.5".into(),
                entries: vec![
                    SurfaceEntry {
                        name: "assist.pinout_edit".into(),
                        schema: "s2".into(),
                        reply: "r2".into(),
                    },
                    SurfaceEntry {
                        name: "assist.document_text".into(),
                        schema: "s".into(),
                        reply: "r".into(),
                    },
                ],
            }],
        };
        let with = |calls: &[(&str, &str)]| {
            let mut bundle = locked("part-design", "0.2", "sha256:a");
            bundle.calls = calls
                .iter()
                .map(|(e, f)| ((*e).to_owned(), (*f).to_owned()))
                .collect();
            bundle
        };
        let lock = Lock {
            format: LOCK_FORMAT,
            workflows: vec![with(&[
                ("assist.pinout_edit", "s1:r1"),
                ("assist.document_text", "s:r"),
            ])],
        };
        let now = [with(&[
            ("assist.pinout_edit", "s2:r2"),
            ("assist.document_text", "s:r"),
        ])];
        let needs =
            |minor| BTreeMap::from([("part-design".to_owned(), vec![need("assist", 2, minor)])]);
        let lag = lagging(&lock, &now, &needs(4), &surface, &[]);
        assert_eq!(lag.len(), 1, "{lag:?}");
        assert!(
            lag[0].starts_with("part-design: it calls assist.pinout_edit (assist 2.5)")
                && lag[0].contains("still needs assist 2.4")
                && lag[0].contains("--reviewed part-design"),
            "{lag:?}"
        );
        assert!(lagging(&lock, &now, &needs(5), &surface, &[]).is_empty());
        assert!(lagging(&lock, &now, &needs(4), &surface, &["part-design".into()]).is_empty());
        // Unchanged calls ask nothing of a raised module.
        assert!(lagging(&lock, &lock.workflows, &needs(4), &surface, &[]).is_empty());
        // A call without the module declared, or a need the host lacks.
        let none = lagging(&lock, &now, &BTreeMap::new(), &surface, &[]);
        assert!(
            none.iter()
                .any(|p| p.contains("declares no need of the module assist"))
        );
        let ahead = lagging(&lock, &now, &needs(6), &surface, &[]);
        assert!(
            ahead
                .iter()
                .any(|p| p.contains("which the host does not have"))
        );
    }

    /// A bundle's calls are the entry names its files hold whole, not
    /// part of a longer name.
    #[test]
    fn a_bundle_calls_the_entries_its_text_names_whole_and_its_module_names_at_all() -> Fallible {
        let temp = tempfile::tempdir()?;
        std::fs::write(
            temp.path().join("method.md"),
            "Call assist.pinout_edit, then library.edit_copy.",
        )?;
        let surface = Surface {
            modules: vec![SurfaceModule {
                id: "x".into(),
                version: "1.0".into(),
                entries: ["assist.pinout_edit", "library.edit", "library.edit_copy"]
                    .iter()
                    .map(|name| SurfaceEntry {
                        name: (*name).into(),
                        schema: "s".into(),
                        reply: "r".into(),
                    })
                    .collect(),
            }],
        };
        let found: Vec<String> = calls(temp.path(), &surface)?.into_keys().collect();
        assert_eq!(found, ["assist.pinout_edit", "library.edit_copy"]);
        // A module's constants run into each other; any occurrence there
        // is a call (`library.edit` too, as a prefix of `library.edit_copy`).
        std::fs::remove_file(temp.path().join("method.md"))?;
        std::fs::write(
            temp.path().join("x.wasm"),
            b"\x00\x08library.edit_copyWhat the read did\xff",
        )?;
        let found: Vec<String> = calls(temp.path(), &surface)?.into_keys().collect();
        assert_eq!(found, ["library.edit", "library.edit_copy"]);
        Ok(())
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
