//! `sparksmith sync`: P6 Project Sync from the command line (`docs/parts-contract.md`,
//! "Projects").
//!
//! Subcommands:
//! - `sync push FILE.sparksmith [--project SLUG] [--visibility private|public|link]
//!   [--licence SPDX] [--download] [--no-download] [--registry URL]`
//! - `sync list [--limit N] [--offset N] [--registry URL]`
//! - `sync history <FILE.sparksmith | PUBLISHER/PROJECT> [--limit N] [--offset N] [--registry URL]`
//! - `sync restore <PUBLISHER/PROJECT> <SHA256> --out NEW_FILE.sparksmith [--registry URL]`
//! - `sync visibility <PUBLISHER/PROJECT> <private|public|link> [--registry URL]`
use serde_json::json;
use sparksmith_assist::project_sync::{
    LocalSyncRecord, ProjectSyncClient, ProjectSyncStore, SyncEntryName, SyncHash, SyncPage,
    SyncProjectRef, SyncVisibility, UploadInput, build_contract_bom, build_upload,
    parse_project_ref, suggest_project_slug,
};
use sparksmith_io::settings::DEFAULT_REGISTRY_URL;
use std::path::{Path, PathBuf};

pub const USAGE: &str = "\
sync push FILE.sparksmith [--project SLUG] [--visibility private|public|link] [--licence SPDX] [--download] [--registry URL]
                                   sync a saved project revision with your Sparksmith account
  sync list [--limit N] [--offset N] [--registry URL]
                                   list projects synced to your Sparksmith account
  sync history <FILE.sparksmith | PUBLISHER/PROJECT> [--limit N] [--offset N] [--registry URL]
                                   list saved revisions of a synced project
  sync restore <PUBLISHER/PROJECT> <SHA256> --out NEW_FILE.sparksmith [--registry URL]
                                   download a verified revision as a new project file
  sync visibility <PUBLISHER/PROJECT> <private|public|link> [--registry URL]
                                   change a synced project's visibility";

pub const PUSH_USAGE: &str = "usage: sparksmith sync push FILE.sparksmith [--project SLUG] [--visibility private|public|link] [--licence SPDX] [--download] [--no-download] [--registry URL]";
pub const LIST_USAGE: &str =
    "usage: sparksmith sync list [--limit N] [--offset N] [--registry URL]";
pub const HISTORY_USAGE: &str = "usage: sparksmith sync history <FILE.sparksmith | PUBLISHER/PROJECT> [--limit N] [--offset N] [--registry URL]";
pub const RESTORE_USAGE: &str = "usage: sparksmith sync restore <PUBLISHER/PROJECT> <SHA256> --out NEW_FILE.sparksmith [--registry URL]";
pub const VISIBILITY_USAGE: &str =
    "usage: sparksmith sync visibility <PUBLISHER/PROJECT> <private|public|link> [--registry URL]";

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

fn wants_help(args: &[String]) -> bool {
    args.iter()
        .any(|a| matches!(a.as_str(), "-h" | "--help" | "help"))
}

pub fn run(args: &[String]) -> Result<()> {
    match args {
        [sub] if matches!(sub.as_str(), "-h" | "--help" | "help") => {
            println!("usage: sparksmith {USAGE}");
            Ok(())
        }
        [sub, rest @ ..] if sub == "push" => {
            if wants_help(rest) {
                println!("{PUSH_USAGE}");
                return Ok(());
            }
            push(rest)
        }
        [sub, rest @ ..] if sub == "list" => {
            if wants_help(rest) {
                println!("{LIST_USAGE}");
                return Ok(());
            }
            list(rest)
        }
        [sub, rest @ ..] if sub == "history" => {
            if wants_help(rest) {
                println!("{HISTORY_USAGE}");
                return Ok(());
            }
            history(rest)
        }
        [sub, rest @ ..] if sub == "restore" => {
            if wants_help(rest) {
                println!("{RESTORE_USAGE}");
                return Ok(());
            }
            restore(rest)
        }
        [sub, rest @ ..] if sub == "visibility" => {
            if wants_help(rest) {
                println!("{VISIBILITY_USAGE}");
                return Ok(());
            }
            set_visibility(rest)
        }
        _ => Err(format!("usage: sparksmith {USAGE}").into()),
    }
}

fn parse_visibility(raw: &str) -> Result<SyncVisibility> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "private" => Ok(SyncVisibility::Private),
        "public" => Ok(SyncVisibility::Public),
        "link" => Ok(SyncVisibility::Link),
        other => Err(format!("visibility must be private, public, or link, not {other:?}").into()),
    }
}

fn visibility_name(v: SyncVisibility) -> &'static str {
    match v {
        SyncVisibility::Private => "private",
        SyncVisibility::Public => "public",
        SyncVisibility::Link => "link",
    }
}

fn push(args: &[String]) -> Result<()> {
    let mut file: Option<PathBuf> = None;
    let mut project_slug: Option<String> = None;
    let mut visibility: Option<SyncVisibility> = None;
    let mut licence: Option<String> = None;
    let mut download: Option<bool> = None;
    let mut registry = DEFAULT_REGISTRY_URL.to_owned();

    let mut it = args.iter();
    while let Some(arg) = it.next() {
        let mut next = |flag: &str| -> Result<String> {
            it.next()
                .cloned()
                .ok_or_else(|| format!("{flag} requires a value").into())
        };
        match arg.as_str() {
            "--project" => project_slug = Some(next("--project")?),
            "--visibility" => visibility = Some(parse_visibility(&next("--visibility")?)?),
            "--licence" | "--license" => licence = Some(next(arg)?),
            "--download" => download = Some(true),
            "--no-download" => download = Some(false),
            "--registry" => registry = next("--registry")?,
            other if other.starts_with("--") || file.is_some() => {
                return Err(
                    format!("unexpected argument {other}\nusage: sparksmith {USAGE}").into(),
                );
            }
            _ => file = Some(PathBuf::from(arg)),
        }
    }
    let path = file.ok_or_else(|| format!("sync push requires FILE.sparksmith\n{USAGE}"))?;
    let abs = crate::normalize_absolute(&path)?;
    if !abs.is_file() {
        return Err(format!("file not found: {}", abs.display()).into());
    }

    let client = ProjectSyncClient::from_keychain(&registry)?;
    let store_path = ProjectSyncStore::default_path()?;
    let mut store = ProjectSyncStore::load_from(&store_path)?;
    let existing = store.get(&abs).cloned();

    let (pref, parent, vis, lic, dl) = match existing {
        Some(rec) => {
            let vis = visibility.unwrap_or(rec.visibility);
            let lic = licence.or(rec.licence);
            let dl = download.unwrap_or(rec.download);
            (rec.project, Some(rec.last_sha256), vis, lic, dl)
        }
        None => {
            // Rule 1 of docs/projects.md: first sync MUST explicitly state visibility.
            let vis = visibility.ok_or(
                "First sync requires an explicit --visibility <private|public|link> choice (never defaults to public).",
            )?;
            let account = client.fetch_account()?;
            let publisher = account
                .publisher
                .ok_or(
                    "Syncing projects requires a publisher name on your Sparksmith account first.",
                )?
                .slug;
            let slug_raw = project_slug.unwrap_or_else(|| {
                let stem = abs.file_stem().and_then(|s| s.to_str()).unwrap_or("board");
                suggest_project_slug(stem)
            });
            let project = SyncEntryName::parse(&slug_raw).ok_or_else(|| {
                format!(
                    "invalid project slug {slug_raw:?} (use lowercase letters, digits, and hyphens)"
                )
            })?;
            let dl = download.unwrap_or(false);
            (
                SyncProjectRef { publisher, project },
                None,
                vis,
                licence,
                dl,
            )
        }
    };

    let editor_file = sparksmith_io::read_project(&abs)?;
    let file_bytes = std::fs::read(&abs)?;
    let previews =
        sparksmith_solidcraft::project_preview::build_sync_previews(&editor_file.project, None)?;
    let bom = build_contract_bom(&editor_file.project)?;
    let upload = build_upload(UploadInput {
        parent,
        visibility: vis,
        licence: lic.as_deref(),
        download: dl,
        file_bytes: &file_bytes,
        model_glb: &previews.model_glb,
        top_png: &previews.top_png,
        bottom_png: &previews.bottom_png,
        bom,
    })?;

    match client.upload_revision(&pref, &upload) {
        Ok(rev) => {
            store.set(
                &abs,
                LocalSyncRecord {
                    project: pref.clone(),
                    last_sha256: rev.revision.sha256,
                    visibility: vis,
                    licence: lic,
                    download: dl,
                    uploaded_at: rev.revision.uploaded_at,
                    e2ee_enabled: false,
                },
            );
            store.save_to(&store_path)?;
            crate::print(&json!({
                "synced": true,
                "project": format!("{}/{}", pref.publisher.as_str(), pref.project.as_str()),
                "visibility": visibility_name(vis),
                "sha256": rev.revision.sha256.to_string(),
                "bytes": rev.revision.bytes,
                "uploaded_at": rev.revision.uploaded_at,
                "machine": rev.machine.as_str(),
                "share_url": (vis != SyncVisibility::Private).then(|| client.share_url(&pref)),
            }))
        }
        Err(err) if err.is_diverged() => {
            // Rule 3 of docs/projects.md: never overwrite or merge; fetch history
            // and download the account's latest as a separate file beside `abs`.
            let history = client.list_revisions(&pref, SyncPage::default())?;
            let account_copy = if let Some(latest) = history.revisions.first() {
                Some(client.download_as_separate_file(
                    &pref,
                    latest.revision.sha256,
                    &abs,
                    "account",
                )?)
            } else {
                None
            };
            crate::print(&json!({
                "synced": false,
                "diverged": true,
                "message": err.to_string(),
                "local_file": abs.display().to_string(),
                "account_copy": account_copy.as_ref().map(|p| p.display().to_string()),
                "revisions": history.revisions.len(),
            }))?;
            Err(err.into())
        }
        Err(err) => Err(err.into()),
    }
}

fn list(args: &[String]) -> Result<()> {
    let mut limit = None;
    let mut offset = None;
    let mut registry = DEFAULT_REGISTRY_URL.to_owned();
    let mut it = args.iter();
    while let Some(arg) = it.next() {
        let mut next = |flag: &str| -> Result<String> {
            it.next()
                .cloned()
                .ok_or_else(|| format!("{flag} requires a value").into())
        };
        match arg.as_str() {
            "--limit" => limit = Some(next("--limit")?.parse::<u64>()?),
            "--offset" => offset = Some(next("--offset")?.parse::<u64>()?),
            "--registry" => registry = next("--registry")?,
            other => return Err(format!("unexpected argument {other}").into()),
        }
    }
    let page = SyncPage {
        limit: limit.unwrap_or(50),
        offset: offset.unwrap_or(0),
    };
    let client = ProjectSyncClient::from_keychain(&registry)?;
    let projects = client.list_projects(page)?;
    crate::print(&serde_json::to_value(&projects)?)
}

fn history(args: &[String]) -> Result<()> {
    let mut target: Option<String> = None;
    let mut limit = None;
    let mut offset = None;
    let mut registry = DEFAULT_REGISTRY_URL.to_owned();
    let mut it = args.iter();
    while let Some(arg) = it.next() {
        let mut next = |flag: &str| -> Result<String> {
            it.next()
                .cloned()
                .ok_or_else(|| format!("{flag} requires a value").into())
        };
        match arg.as_str() {
            "--limit" => limit = Some(next("--limit")?.parse::<u64>()?),
            "--offset" => offset = Some(next("--offset")?.parse::<u64>()?),
            "--registry" => registry = next("--registry")?,
            other if other.starts_with("--") || target.is_some() => {
                return Err(format!("unexpected argument {other}").into());
            }
            _ => target = Some(arg.clone()),
        }
    }
    let target = target.ok_or("sync history requires FILE.sparksmith or PUBLISHER/PROJECT")?;
    let pref = if target.ends_with(".sparksmith") || Path::new(&target).is_file() {
        let abs = crate::normalize_absolute(Path::new(&target))?;
        let store = ProjectSyncStore::load_from(&ProjectSyncStore::default_path()?)?;
        store
            .get(&abs)
            .ok_or_else(|| format!("{} has not been synced yet", abs.display()))?
            .project
            .clone()
    } else {
        parse_project_ref(&target)?
    };
    let page = SyncPage {
        limit: limit.unwrap_or(50),
        offset: offset.unwrap_or(0),
    };
    let client = ProjectSyncClient::from_keychain(&registry)?;
    let list = client.list_revisions(&pref, page)?;
    crate::print(&serde_json::to_value(&list)?)
}

fn restore(args: &[String]) -> Result<()> {
    let mut project_spec: Option<String> = None;
    let mut sha_spec: Option<String> = None;
    let mut out: Option<PathBuf> = None;
    let mut registry = DEFAULT_REGISTRY_URL.to_owned();
    let mut it = args.iter();
    while let Some(arg) = it.next() {
        let mut next = |flag: &str| -> Result<String> {
            it.next()
                .cloned()
                .ok_or_else(|| format!("{flag} requires a value").into())
        };
        match arg.as_str() {
            "--out" => out = Some(PathBuf::from(next("--out")?)),
            "--registry" => registry = next("--registry")?,
            other if other.starts_with("--") => {
                return Err(format!("unexpected argument {other}").into());
            }
            _ if project_spec.is_none() => project_spec = Some(arg.clone()),
            _ if sha_spec.is_none() => sha_spec = Some(arg.clone()),
            other => return Err(format!("unexpected argument {other}").into()),
        }
    }
    let pref = parse_project_ref(
        project_spec
            .as_deref()
            .ok_or("sync restore requires PUBLISHER/PROJECT")?,
    )?;
    let sha = SyncHash::parse(sha_spec.as_deref().ok_or("sync restore requires SHA256")?)
        .ok_or("invalid SHA-256 hex digest")?;
    let out = out.ok_or("sync restore requires --out NEW_FILE.sparksmith")?;
    // Rule 4 of docs/projects.md: restore always writes a new file, never overwrites.
    if out.exists() {
        return Err(format!(
            "{} already exists; restore writes to a new file and never overwrites",
            out.display()
        )
        .into());
    }
    let client = ProjectSyncClient::from_keychain(&registry)?;
    let bytes = client.download_revision(&pref, sha)?;
    if let Some(parent) = out.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::write(&out, &bytes)?;
    crate::print(&json!({
        "restored": true,
        "project": format!("{}/{}", pref.publisher.as_str(), pref.project.as_str()),
        "sha256": sha.to_string(),
        "bytes": bytes.len(),
        "path": out.display().to_string(),
    }))
}

fn set_visibility(args: &[String]) -> Result<()> {
    let mut project_spec: Option<String> = None;
    let mut vis_spec: Option<String> = None;
    let mut registry = DEFAULT_REGISTRY_URL.to_owned();
    let mut it = args.iter();
    while let Some(arg) = it.next() {
        let mut next = |flag: &str| -> Result<String> {
            it.next()
                .cloned()
                .ok_or_else(|| format!("{flag} requires a value").into())
        };
        match arg.as_str() {
            "--registry" => registry = next("--registry")?,
            other if other.starts_with("--") => {
                return Err(format!("unexpected argument {other}").into());
            }
            _ if project_spec.is_none() => project_spec = Some(arg.clone()),
            _ if vis_spec.is_none() => vis_spec = Some(arg.clone()),
            other => return Err(format!("unexpected argument {other}").into()),
        }
    }
    let pref = parse_project_ref(
        project_spec
            .as_deref()
            .ok_or("sync visibility requires PUBLISHER/PROJECT")?,
    )?;
    let vis = parse_visibility(
        vis_spec
            .as_deref()
            .ok_or("sync visibility requires private|public|link")?,
    )?;
    let client = ProjectSyncClient::from_keychain(&registry)?;
    client.set_visibility(&pref, vis)?;
    crate::print(&json!({
        "project": format!("{}/{}", pref.publisher.as_str(), pref.project.as_str()),
        "visibility": visibility_name(vis),
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sync_and_subcommand_help_flags_exit_ok() -> Result<()> {
        for argv in [
            vec!["--help"],
            vec!["-h"],
            vec!["push", "--help"],
            vec!["push", "-h"],
            vec!["list", "--help"],
            vec!["history", "--help"],
            vec!["restore", "--help"],
            vec!["visibility", "--help"],
        ] {
            let owned: Vec<String> = argv.into_iter().map(String::from).collect();
            run(&owned)?;
        }
        Ok(())
    }
}
