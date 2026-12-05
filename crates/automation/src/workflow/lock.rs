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

/// The surface entries a bundle calls, each with its fingerprint now. Its
/// text files (manifest, method, prompts, policies) name an entry as a
/// whole name (not part of a longer one). Its module is read from the
/// plugin's source (`source`, `plugins/<id>/src`), which the generators
/// and bundle checks tie the shipped module to: each quoted entry name
/// there is a call. A name built at run time cannot be read, so it fails,
/// naming the file: a literal that is the start of an entry name or a
/// format of one, or a `Request::Call` whose entry is not a literal (nor a
/// closure's name that every use gives as a literal). A file that is not
/// text, in a bundle without source, fails the same way.
pub fn calls(
    folder: &Path,
    source: Option<&Path>,
    surface: &Surface,
) -> Result<BTreeMap<String, String>, String> {
    let mut found = BTreeMap::new();
    let mut add = |name: &str| {
        if let Some((_, fingerprint)) = surface.entry(name) {
            found.insert(name.to_owned(), fingerprint);
        }
    };
    let mut files = Vec::new();
    walk(folder, folder, 0, &mut files)?;
    for relative in &files {
        let path = folder.join(relative);
        let bytes = std::fs::read(&path).map_err(|e| format!("{}: {e}", path.display()))?;
        let Ok(text) = std::str::from_utf8(&bytes) else {
            if source.is_some() {
                continue;
            }
            return Err(format!(
                "{}: not text, and the bundle has no plugin source to read its calls from",
                path.display()
            ));
        };
        for module in &surface.modules {
            for entry in &module.entries {
                if names_whole(text, &entry.name) {
                    add(&entry.name);
                }
            }
        }
    }
    let Some(source) = source else {
        return Ok(found);
    };
    let prefixes: Vec<&str> = surface
        .modules
        .iter()
        .flat_map(|m| &m.entries)
        .filter_map(|e| e.name.split_once('.').map(|(p, _)| p))
        .collect();
    let mut files = Vec::new();
    walk(source, source, 0, &mut files)?;
    for relative in files
        .iter()
        .filter(|r| r.extension().is_some_and(|e| e == "rs"))
    {
        let path = source.join(relative);
        let text =
            std::fs::read_to_string(&path).map_err(|e| format!("{}: {e}", path.display()))?;
        for literal in literals(&text) {
            if surface.entry(&literal).is_some() {
                add(&literal);
                continue;
            }
            let entryish = literal
                .split_once('.')
                .is_some_and(|(p, _)| prefixes.contains(&p));
            let partial = surface
                .modules
                .iter()
                .flat_map(|m| &m.entries)
                .any(|e| e.name.starts_with(&literal));
            if entryish && (partial || literal.contains('{')) {
                return Err(format!(
                    "{}: \"{literal}\" builds an entry name at run time; name each entry whole, as a literal, so the lock can read what the bundle calls",
                    path.display()
                ));
            }
        }
        if let Some(why) = unread_entry(&text) {
            return Err(format!("{}: {why}", path.display()));
        }
    }
    Ok(found)
}

/// Whether `text` names `name` whole: not inside a longer name, a dot
/// ending it only where a sentence does (`entry.` then a space or the end).
fn names_whole(text: &str, name: &str) -> bool {
    let bytes = text.as_bytes();
    let part = |b: u8| b.is_ascii_alphanumeric() || b == b'_' || b == b'.';
    text.match_indices(name).any(|(at, _)| {
        (at == 0 || !part(bytes[at - 1]))
            && match bytes.get(at + name.len()) {
                Some(b'.') => bytes.get(at + name.len() + 1).is_none_or(|b| !part(*b)),
                Some(b) => !part(*b),
                None => true,
            }
    })
}

/// The string literals of Rust source, comments and character literals
/// left out; escapes kept as written but for `\"`.
fn literals(src: &str) -> Vec<String> {
    let b = src.as_bytes();
    let mut out = Vec::new();
    let mut i = 0;
    let ident = |at: usize| at > 0 && (b[at - 1].is_ascii_alphanumeric() || b[at - 1] == b'_');
    while i < b.len() {
        match b[i] {
            b'/' if b.get(i + 1) == Some(&b'/') => {
                while i < b.len() && b[i] != b'\n' {
                    i += 1;
                }
            }
            b'/' if b.get(i + 1) == Some(&b'*') => {
                i = src[i + 2..]
                    .find("*/")
                    .map_or(b.len(), |end| i + 2 + end + 2);
            }
            b'\'' => {
                // A character literal, or a lifetime (skipped one byte).
                let rest = &src[i + 1..];
                // `close` is where the closing quote sits in `rest`.
                let close = if let Some(escaped) = rest.strip_prefix('\\') {
                    // Past the escaped character, which may be a quote.
                    escaped
                        .get(1..)
                        .and_then(|s| s.find('\''))
                        .map(|end| end + 2)
                } else {
                    rest.chars()
                        .next()
                        .map(char::len_utf8)
                        .filter(|n| rest[*n..].starts_with('\''))
                };
                i += close.map_or(1, |n| n + 2);
            }
            b'r' if !ident(i) && matches!(b.get(i + 1), Some(b'"' | b'#')) => {
                let hashes = b[i + 1..].iter().take_while(|c| **c == b'#').count();
                if b.get(i + 1 + hashes) != Some(&b'"') {
                    i += 1;
                    continue;
                }
                let start = i + 2 + hashes;
                let close = format!("\"{}", "#".repeat(hashes));
                let end = src[start..].find(&close).map_or(b.len(), |n| start + n);
                out.push(src[start..end].to_owned());
                i = end + close.len();
            }
            b'"' => {
                let start = i + 1;
                let mut end = start;
                while end < b.len() && b[end] != b'"' {
                    end += if b[end] == b'\\' { 2 } else { 1 };
                }
                let end = end.min(b.len());
                out.push(src[start..end].replace("\\\"", "\""));
                i = end + 1;
            }
            _ => i += 1,
        }
    }
    out
}

/// Why a `Request::Call` in `src` names its entry some way the source does
/// not show whole: its `entry` is neither a literal nor the parameter of
/// the closure it is the body of, whose every use gives a literal first.
/// A `Request::Call { .. }` pattern names nothing.
fn unread_entry(src: &str) -> Option<String> {
    for (at, _) in src.match_indices("Request::Call") {
        let rest = &src[at..];
        let body = rest.find('{').and_then(|open| {
            let mut depth = 0;
            rest[open..].char_indices().find_map(|(n, c)| {
                match c {
                    '{' => depth += 1,
                    '}' => depth -= 1,
                    _ => {}
                }
                (depth == 0).then(|| &rest[open + 1..open + n])
            })
        })?;
        if body.contains("..") {
            continue;
        }
        let value =
            body.split(',')
                .map(str::trim)
                .find_map(|field| match field.split_once(':') {
                    Some((name, value)) if name.trim() == "entry" => Some(value.trim()),
                    None if field == "entry" => Some("entry"),
                    _ => None,
                })?;
        if value.starts_with('"') {
            continue;
        }
        let name = value
            .strip_suffix(".into()")
            .or_else(|| value.strip_suffix(".to_owned()"))
            .or_else(|| value.strip_suffix(".to_string()"))
            .unwrap_or(value);
        // `let call = |name: &str, …| Request::Call { …, entry: name.into(), … }`
        let head = src[..at].trim_end();
        let closure = head.rfind('|').and_then(|close| {
            let open = head[..close].rfind('|')?;
            let first = head[open + 1..close]
                .split(',')
                .next()?
                .split(':')
                .next()?
                .trim();
            (first == name).then_some(open)
        });
        let called = closure.and_then(|open| {
            let before = head[..open].trim_end().strip_suffix('=')?.trim_end();
            let binding = before
                .rsplit(|c: char| !(c.is_alphanumeric() || c == '_'))
                .next()?;
            (!binding.is_empty()).then_some(binding)
        });
        let Some(binding) = called else {
            return Some(format!(
                "a Request::Call names its entry as `{value}`, which the source does not show whole; give it as a literal"
            ));
        };
        let unliteral = src.match_indices(&format!("{binding}(")).find(|(n, _)| {
            let before = src[..*n].chars().next_back();
            !before.is_some_and(|c| c.is_alphanumeric() || c == '_' || c == '.')
                && !src[n + binding.len() + 1..].trim_start().starts_with('"')
        });
        if let Some((n, _)) = unliteral {
            let line = src[..n].matches('\n').count() + 1;
            return Some(format!(
                "line {line}: `{binding}(` names its entry by something other than a literal; give it as a literal"
            ));
        }
    }
    None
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
            // A plugin's module is read from its source.
            let source = root.join("plugins").join(&workflow.id).join("src");
            let source = source.is_dir().then_some(source);
            let calls = calls(&folder, source.as_deref(), surface)?;
            out.push(Locked {
                id: workflow.id,
                version: workflow.version,
                digest: bundle_digest(&folder)?,
                folder: relative,
                calls,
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
    fn the_literals_of_source_leave_out_comments_and_characters() {
        let src =
            "'\\\\'\"a\" '\\''\"b\" '\"' \"c\\\"d\" // \"e\"\n/* \"f\" */ r#\"g\"h\"# &'static str";
        assert_eq!(literals(src), ["a", "b", "c\"d", "g\"h"]);
    }

    #[test]
    fn a_bundle_calls_what_its_text_names_whole_and_its_source_names_as_literals() -> Fallible {
        let temp = tempfile::tempdir()?;
        let (bundle, source) = (temp.path().join("bundle"), temp.path().join("src"));
        std::fs::create_dir_all(&bundle)?;
        std::fs::create_dir_all(&source)?;
        std::fs::write(
            bundle.join("method.md"),
            "Call assist.pinout_edit, then library.edit_copy.",
        )?;
        let surface = Surface {
            modules: vec![SurfaceModule {
                id: "x".into(),
                version: "1.0".into(),
                entries: [
                    "assist.pinout_edit",
                    "library.edit",
                    "library.edit_copy",
                    "kicad.build",
                ]
                .iter()
                .map(|name| SurfaceEntry {
                    name: (*name).into(),
                    schema: "s".into(),
                    reply: "r".into(),
                })
                .collect(),
            }],
        };
        let found: Vec<String> = calls(&bundle, None, &surface)?.into_keys().collect();
        assert_eq!(found, ["assist.pinout_edit", "library.edit_copy"]);

        // A module is read from its source, never from its bytes.
        std::fs::write(bundle.join("x.wasm"), b"\x00\x08kicad.buildWhat\xff")?;
        let without = calls(&bundle, None, &surface).err().unwrap_or_default();
        assert!(without.contains("x.wasm: not text"), "{without}");
        let lib = source.join("lib.rs");
        let plugin = r#"
            // "library.edit" in a comment is not a call.
            let call = |name: &str, params: String| Request::Call {
                id: 1,
                entry: name.into(),
                params,
            };
            let quotes = ('"', '\'', '\\');
            call("kicad.build", json(&Build { source: "a" }));
            if let Request::Call { entry, .. } = request {}
        "#;
        std::fs::write(&lib, plugin)?;
        let found: Vec<String> = calls(&bundle, Some(&source), &surface)?
            .into_keys()
            .collect();
        assert_eq!(
            found,
            ["assist.pinout_edit", "kicad.build", "library.edit_copy"]
        );

        // A name built at run time fails, naming the file.
        for built in [
            plugin.replace("\"kicad.build\"", "&format!(\"library.{op}\")"),
            plugin.replace("\"kicad.build\"", "&[\"library.edit\", \"_copy\"].concat()"),
            plugin.replace("\"kicad.build\"", "&op"),
            plugin.replace("name.into()", "format!(\"{m}.{name}\")"),
        ] {
            std::fs::write(&lib, &built)?;
            let why = calls(&bundle, Some(&source), &surface)
                .err()
                .unwrap_or_default();
            assert!(
                why.starts_with(&lib.display().to_string()),
                "{built}: {why}"
            );
        }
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
