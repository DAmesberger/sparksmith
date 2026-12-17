//! `sparksmith sync`: P6 Project Sync from the command line (`docs/parts-contract.md`,
//! "Projects"), wired to the shared policy-aware `sparksmith_assist::project_sync`
//! engine so CLI and Desktop share one E2EE/visibility/fab-zip sync path.
//!
//! Subcommands:
//! - `sync push FILE.sparksmith [--board SLUG] [--project SLUG] [--visibility private|public|link | --public | --private]
//!   [--e2ee] [--licence SPDX] [--download | --no-download] [--registry URL]`
//! - `sync list [--limit N] [--offset N] [--registry URL]`
//! - `sync history <FILE.sparksmith | PUBLISHER/PROJECT --board SLUG> [--board SLUG] [--limit N] [--offset N] [--registry URL]`
//! - `sync restore <PUBLISHER/PROJECT> <SHA256> --board SLUG --out NEW_FILE.sparksmith [--registry URL]`
//! - `sync visibility <PUBLISHER/PROJECT> <private|public|link> [--licence SPDX] [--download | --no-download] [--registry URL]`
use serde_json::{Value, json};
use sparksmith_assist::e2ee::AccountKeypair;
use sparksmith_assist::fab_order::{FabProvidersManifest, fetch_fab_providers_manifest};
use sparksmith_assist::project_sync::{
    InitialProjectSettings, LocalSyncRecord, ProjectSyncClient, ProjectSyncStore, PublicFabContext,
    PushRevisionRequest, SyncBoardSlug, SyncEntryName, SyncHash, SyncOrgSlug, SyncPage,
    SyncProjectRef, SyncPublisherSlug, SyncSpdx, SyncUpdateProjectRequest, SyncVisibility,
    build_contract_bom, parse_project_ref, suggest_project_slug,
};
use sparksmith_core::format::{EditorFile, MultiBoardFile};
use sparksmith_core::rules::RuleProfile;
use sparksmith_io::settings::DEFAULT_REGISTRY_URL;
use std::path::{Path, PathBuf};

pub const USAGE: &str = "\
sync push FILE.sparksmith [--board SLUG] [--project SLUG] [--org ORG_SLUG | --claim-handle SLUG] [--visibility private|public|link | --public | --private] [--e2ee] [--licence SPDX] [--download | --no-download] [--registry URL]
                                   sync a saved board revision with your Sparksmith account
  sync list [--limit N] [--offset N] [--registry URL]
                                   list projects synced to your Sparksmith account
  sync history <FILE.sparksmith | PUBLISHER/PROJECT --board SLUG> [--board SLUG] [--limit N] [--offset N] [--registry URL]
                                   list saved revisions of a synced board
  sync restore <PUBLISHER/PROJECT> <SHA256> --board SLUG --out NEW_FILE.sparksmith [--registry URL]
                                   download a verified board revision as a new project file
  sync visibility <PUBLISHER/PROJECT> <private|public|link> [--licence SPDX] [--download | --no-download] [--registry URL]
                                   change a synced project's visibility and sharing settings";

pub const PUSH_USAGE: &str = "usage: sparksmith sync push FILE.sparksmith [--board SLUG] [--project SLUG] [--org ORG_SLUG | --claim-handle SLUG] [--visibility private|public|link | --public | --private] [--e2ee] [--licence SPDX] [--download | --no-download] [--registry URL]";
pub const LIST_USAGE: &str =
    "usage: sparksmith sync list [--limit N] [--offset N] [--registry URL]";
pub const HISTORY_USAGE: &str = "usage: sparksmith sync history <FILE.sparksmith | PUBLISHER/PROJECT --board SLUG> [--board SLUG] [--limit N] [--offset N] [--registry URL]";
pub const RESTORE_USAGE: &str = "usage: sparksmith sync restore <PUBLISHER/PROJECT> <SHA256> --board SLUG --out NEW_FILE.sparksmith [--registry URL]";
pub const VISIBILITY_USAGE: &str = "usage: sparksmith sync visibility <PUBLISHER/PROJECT> <private|public|link> [--licence SPDX] [--download | --no-download] [--registry URL]";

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

#[derive(Clone, Debug)]
struct PushArgs {
    file: PathBuf,
    board: Option<String>,
    project_slug: Option<String>,
    org_slug: Option<String>,
    claim_handle: Option<String>,
    visibility: Option<SyncVisibility>,
    licence: Option<String>,
    download: Option<bool>,
    e2ee: bool,
    allow_browser_preview: bool,
    registry: String,
}

fn parse_push_args(args: &[String]) -> Result<PushArgs> {
    let mut file: Option<PathBuf> = None;
    let mut board: Option<String> = None;
    let mut project_slug: Option<String> = None;
    let mut org_slug: Option<String> = None;
    let mut claim_handle: Option<String> = None;
    let mut visibility: Option<SyncVisibility> = None;
    let mut licence: Option<String> = None;
    let mut download: Option<bool> = None;
    let mut e2ee = false;
    let mut allow_browser_preview = false;
    let mut registry = DEFAULT_REGISTRY_URL.to_owned();

    let mut it = args.iter();
    while let Some(arg) = it.next() {
        let mut next = |flag: &str| -> Result<String> {
            it.next()
                .cloned()
                .ok_or_else(|| format!("{flag} requires a value").into())
        };
        match arg.as_str() {
            "--board" => board = Some(next("--board")?),
            "--project" => project_slug = Some(next("--project")?),
            "--org" => org_slug = Some(next("--org")?),
            "--claim-handle" => claim_handle = Some(next("--claim-handle")?),
            "--visibility" => visibility = Some(parse_visibility(&next("--visibility")?)?),
            "--public" => visibility = Some(SyncVisibility::Public),
            "--private" => visibility = Some(SyncVisibility::Private),
            "--e2ee" => e2ee = true,
            "--allow-browser-preview" => allow_browser_preview = true,
            "--licence" | "--license" => licence = Some(next(arg)?),
            "--download" => download = Some(true),
            "--no-download" => download = Some(false),
            "--registry" => registry = next("--registry")?,
            other if other.starts_with("--") || file.is_some() => {
                return Err(format!("unexpected argument {other}\n{PUSH_USAGE}").into());
            }
            _ => file = Some(PathBuf::from(arg)),
        }
    }
    let file = file.ok_or_else(|| format!("sync push requires FILE.sparksmith\n{PUSH_USAGE}"))?;
    Ok(PushArgs {
        file,
        board,
        project_slug,
        org_slug,
        claim_handle,
        visibility,
        licence,
        download,
        e2ee,
        allow_browser_preview,
        registry,
    })
}

fn parse_board_slug(raw: &str) -> Result<SyncBoardSlug> {
    SyncBoardSlug::parse(raw).ok_or_else(|| {
        format!("invalid board slug {raw:?} (use lowercase letters, digits, and single hyphens)")
            .into()
    })
}

/// Resolve the target board for a local `.sparksmith` container.
///
/// - When `--board <slug>` is given, validates that the board exists in the
///   container.
/// - When `--board` is omitted on a single-board container, selects that sole
///   board (whether `main` or a custom slug like `sensor`).
/// - When `--board` is omitted on a multi-board container, refuses cleanly
///   (never silently picking `boards[0]` or `main`).
fn resolve_container_board<'a>(
    multi: &'a MultiBoardFile,
    requested: Option<&str>,
) -> Result<(SyncBoardSlug, &'a EditorFile)> {
    let available: Vec<&str> = multi.board_ids();
    let slug_str = match requested {
        Some(wanted) => {
            if !multi.boards.contains_key(wanted) {
                return Err(format!(
                    "Board {wanted:?} was not found in this project (available boards: {}).",
                    available.join(", ")
                )
                .into());
            }
            wanted
        }
        None => match available.as_slice() {
            [only] => *only,
            [] => {
                return Err("Project container has no boards to sync.".into());
            }
            many => {
                return Err(format!(
                    "Refusing ambiguous sync for multi-board project ({}): pass --board <slug> to select which board to sync.",
                    many.join(", ")
                )
                .into());
            }
        },
    };
    let board_slug = parse_board_slug(slug_str)?;
    let board_file = multi.board(slug_str).ok_or_else(|| {
        format!("Board {slug_str:?} is listed in the manifest but missing from the container.")
    })?;
    Ok((board_slug, board_file))
}

fn push(args: &[String]) -> Result<()> {
    let opts = parse_push_args(args)?;
    let client = ProjectSyncClient::from_keychain(&opts.registry)?;
    let store_path = ProjectSyncStore::default_path()?;
    let mut store = ProjectSyncStore::load_from(&store_path)?;
    let shipped_profiles = sparksmith_io::rule_profiles::shipped_from_env().unwrap_or_default();
    let manifest = fetch_fab_providers_manifest(Some(client.base_url()));
    let reply = push_with_client(
        &client,
        &mut store,
        &store_path,
        &opts,
        &shipped_profiles,
        &manifest,
        None,
    )?;
    crate::print(&reply)
}

fn write_unique_diverged_copy(
    beside: &Path,
    tag: &str,
    sha: SyncHash,
    bytes: &[u8],
) -> Result<PathBuf> {
    let parent = beside.parent().unwrap_or_else(|| Path::new("."));
    let stem = beside
        .file_stem()
        .and_then(|s| s.to_str())
        .filter(|s| !s.is_empty())
        .unwrap_or("board");
    let ext = beside
        .extension()
        .and_then(|s| s.to_str())
        .filter(|s| !s.is_empty())
        .unwrap_or(sparksmith_core::format::EXTENSION);
    let short_sha: String = sha.to_string().chars().take(8).collect();
    for attempt in 0u32..1000 {
        let name = if attempt == 0 {
            format!("{stem}-{tag}-{short_sha}.{ext}")
        } else {
            format!("{stem}-{tag}-{short_sha}-{attempt}.{ext}")
        };
        let candidate = parent.join(name);
        match sparksmith_io::persistence::atomic_create(&candidate, bytes) {
            Ok(()) => return Ok(candidate),
            Err(sparksmith_io::Error::Io(e)) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                continue;
            }
            Err(e) => return Err(e.into()),
        }
    }
    Err("could not allocate a unique sibling path for diverged account copy".into())
}

fn parse_spdx_opt(raw: Option<&str>) -> Result<Option<SyncSpdx>> {
    match raw.map(str::trim).filter(|s| !s.is_empty()) {
        Some(s) => Ok(Some(
            SyncSpdx::parse(s).ok_or_else(|| format!("invalid licence '{s}'"))?,
        )),
        None => Ok(None),
    }
}

fn push_with_client(
    client: &ProjectSyncClient,
    store: &mut ProjectSyncStore,
    store_path: &Path,
    opts: &PushArgs,
    shipped_profiles: &[RuleProfile],
    manifest: &FabProvidersManifest,
    keypair: Option<&AccountKeypair>,
) -> Result<Value> {
    let abs = crate::normalize_absolute(&opts.file)?;
    if !abs.exists() {
        return Err(format!("file not found: {}", abs.display()).into());
    }
    if opts.e2ee && opts.visibility == Some(SyncVisibility::Public) {
        return Err(
            "Cannot enable --e2ee on a public project; use --visibility private (or --private)."
                .into(),
        );
    }
    if opts.org_slug.is_some() && opts.claim_handle.is_some() {
        return Err(
            "Cannot combine --org and --claim-handle: organization projects use the org slug directly without claiming a personal handle."
                .into(),
        );
    }
    let org_slug = opts
        .org_slug
        .as_deref()
        .map(|raw| {
            let trimmed = raw.trim();
            SyncOrgSlug::parse(trimmed).ok_or_else(|| {
                format!(
                    "invalid organization slug {raw:?} (use lowercase letters, digits, and hyphens)"
                )
            })
        })
        .transpose()?;

    let (multi, _) = sparksmith_io::open_multi_board_project(&abs)?;
    let (board_slug, editor_file) = resolve_container_board(&multi, opts.board.as_deref())?;
    let is_multi_board = multi.board_entries.len() > 1;

    let existing = store.get(&abs).cloned();
    let (pref, parent, initial_settings) = match existing.as_ref() {
        Some(rec) => {
            // S3: Explicit settings flags on an existing project call PATCH /v1/projects/...
            // via `update_project_settings(...)`; ordinary `sync push` without flags NEVER
            // overwrites server-side privacy/licence/download!
            if opts.visibility.is_some() || opts.licence.is_some() || opts.download.is_some() {
                let update_req = SyncUpdateProjectRequest {
                    visibility: opts.visibility,
                    licence: parse_spdx_opt(opts.licence.as_deref())?,
                    download: opts.download,
                    ..Default::default()
                };
                let _ = client.update_project_settings(&rec.project, &update_req)?;
            }
            let board_parent = rec.parent_for_board(&board_slug);
            (rec.project.clone(), board_parent, None)
        }
        None => {
            // Rule 1 of docs/projects.md: first sync MUST explicitly state visibility
            // (or `--e2ee`, which strictly creates a private encrypted project).
            let vis = match opts.visibility {
                Some(v) => v,
                None if opts.e2ee => SyncVisibility::Private,
                None => {
                    return Err(
                        "First sync requires an explicit --visibility <private|public|link> choice (never defaults to public)."
                            .into(),
                    );
                }
            };
            let publisher = if let Some(org) = org_slug.as_ref() {
                // Organization workspace sync uses `<org-slug>/<project>` directly
                // without requiring a personal publisher handle.
                SyncPublisherSlug::parse(org.as_str()).ok_or_else(|| {
                    format!(
                        "organization slug {:?} cannot be used as a project namespace (must be 2–39 lowercase letters, digits, and single hyphens)",
                        org.as_str()
                    )
                })?
            } else {
                let account = client.fetch_account()?;
                match (account.publisher, opts.claim_handle.as_deref()) {
                    (Some(own), Some(requested)) if own.slug.as_str() != requested.trim() => {
                        return Err(format!(
                            "Your Sparksmith account already has publisher handle '@{}' (cannot claim '{}').",
                            own.slug.as_str(),
                            requested.trim()
                        )
                        .into());
                    }
                    (Some(own), _) => own.slug,
                    (None, Some(requested)) => {
                        let trimmed = requested.trim();
                        let slug = SyncPublisherSlug::parse(trimmed).ok_or_else(|| {
                            format!(
                                "invalid handle {requested:?} (use 2–39 lowercase letters, digits, and single hyphens)"
                            )
                        })?;
                        client.claim_publisher(&slug)?.slug
                    }
                    (None, None) => {
                        return Err(
                            "Syncing personal projects requires a Sparksmith handle first. Pass --claim-handle <slug> to claim one, or --org <org-slug> to sync to an organization."
                                .into(),
                        );
                    }
                }
            };
            let slug_raw = opts.project_slug.clone().unwrap_or_else(|| {
                let stem = abs.file_stem().and_then(|s| s.to_str()).unwrap_or("board");
                suggest_project_slug(stem)
            });
            let project = SyncEntryName::parse(&slug_raw).ok_or_else(|| {
                format!(
                    "invalid project slug {slug_raw:?} (use lowercase letters, digits, and hyphens)"
                )
            })?;
            let init = InitialProjectSettings {
                visibility: vis,
                licence: opts.licence.as_deref(),
                download: opts.download.unwrap_or(false),
            };
            (SyncProjectRef { publisher, project }, None, Some(init))
        }
    };

    let file_bytes = if !is_multi_board && abs.is_file() {
        std::fs::read(&abs)?
    } else {
        sparksmith_io::encode_board_container_bytes(editor_file, board_slug.as_str())?
    };
    let previews =
        sparksmith_solidcraft::project_preview::build_sync_previews(&editor_file.project, None)?;
    let bom = build_contract_bom(&editor_file.project)?;
    let board_name = if is_multi_board {
        board_slug.as_str().to_owned()
    } else {
        abs.file_stem()
            .and_then(|s| s.to_str())
            .filter(|s| !s.is_empty())
            .unwrap_or(pref.project.as_str())
            .to_owned()
    };
    let title = if editor_file.project.name.trim().is_empty() {
        board_name.as_str()
    } else {
        editor_file.project.name.trim()
    };
    let remix_of = store.pending_remix(&abs).cloned();

    match client.push_revision(PushRevisionRequest {
        project_ref: pref.clone(),
        board: board_slug.clone(),
        title,
        parent,
        local_record: existing.as_ref(),
        initial_settings,
        request_e2ee: opts.e2ee,
        allow_browser_preview: opts.allow_browser_preview,
        file_bytes: &file_bytes,
        model_glb: &previews.model_glb,
        top_png: &previews.top_png,
        bottom_png: &previews.bottom_png,
        bom,
        remix_of,
        eco: None,
        public_fab: Some(PublicFabContext {
            project: &editor_file.project,
            board_name: &board_name,
            shipped_profiles,
            manifest,
        }),
        keypair,
        recipient_id: None,
        org_slug,
        org_escrow: None,
    }) {
        Ok(pushed) => {
            store.clear_pending_remix(&abs);
            let mut next_record = existing.unwrap_or_else(|| {
                LocalSyncRecord::new_for_board(
                    pref.clone(),
                    board_slug.clone(),
                    pushed.revision.revision.sha256,
                    pushed.visibility,
                    pushed.licence.clone(),
                    pushed.download,
                    pushed.revision.revision.uploaded_at,
                    pushed.e2ee_enabled,
                )
            });
            next_record.project = pref.clone();
            next_record.visibility = pushed.visibility;
            next_record.licence = pushed.licence.clone();
            next_record.download = pushed.download;
            next_record.e2ee_enabled = pushed.e2ee_enabled;
            next_record.record_board_push(
                board_slug.clone(),
                pushed.revision.revision.sha256,
                pushed.revision.revision.uploaded_at,
            );
            store.set(&abs, next_record);
            store.save_to(store_path)?;
            Ok(json!({
                "synced": true,
                "project": format!("{}/{}", pref.publisher.as_str(), pref.project.as_str()),
                "board": board_slug.as_str(),
                "visibility": visibility_name(pushed.visibility),
                "e2ee_enabled": pushed.e2ee_enabled,
                "key_epoch": pushed.key_epoch,
                "sha256": pushed.revision.revision.sha256.to_string(),
                "bytes": pushed.revision.revision.bytes,
                "uploaded_at": pushed.revision.revision.uploaded_at,
                "machine": pushed.revision.machine.as_str(),
                "share_url": (pushed.visibility != SyncVisibility::Private)
                    .then(|| client.share_url(&pref)),
                "public_fab_zip_sha256": pushed.public_fab_zip_sha256.map(|h| h.to_string()),
                "public_fab_zip_error": pushed.public_fab_zip_error,
                "fab_compatibility": pushed.fab_compatibility,
            }))
        }
        Err(err) if err.is_diverged() => {
            // Rule 3 of docs/projects.md: never overwrite or merge; fetch history
            // and download (decrypting transparently if E2EE) the account's latest
            // as a separate file beside `abs`.
            let history = client.list_board_revisions(&pref, &board_slug, SyncPage::default())?;
            let account_copy = if let Some(latest) = history.revisions.first() {
                let bytes = client.download_board_revision_decrypted(
                    &pref,
                    &board_slug,
                    latest.revision.sha256,
                    None,
                    keypair,
                )?;
                Some(write_unique_diverged_copy(
                    &abs,
                    "account",
                    latest.revision.sha256,
                    &bytes,
                )?)
            } else {
                None
            };
            crate::print(&json!({
                "synced": false,
                "diverged": true,
                "board": board_slug.as_str(),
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
    let mut board: Option<String> = None;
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
            "--board" => board = Some(next("--board")?),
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
    let (pref, board_slug) = if target.ends_with(".sparksmith") || Path::new(&target).exists() {
        let abs = crate::normalize_absolute(Path::new(&target))?;
        let (multi, _) = sparksmith_io::open_multi_board_project(&abs)?;
        let (slug, _) = resolve_container_board(&multi, board.as_deref())?;
        let store = ProjectSyncStore::load_from(&ProjectSyncStore::default_path()?)?;
        let pref = store
            .get(&abs)
            .ok_or_else(|| format!("{} has not been synced yet", abs.display()))?
            .project
            .clone();
        (pref, slug)
    } else {
        let raw_board = board.as_deref().ok_or(
            "sync history on PUBLISHER/PROJECT requires --board <slug> (never implicitly defaults to 'main')",
        )?;
        let slug = parse_board_slug(raw_board)?;
        (parse_project_ref(&target)?, slug)
    };
    let page = SyncPage {
        limit: limit.unwrap_or(50),
        offset: offset.unwrap_or(0),
    };
    let client = ProjectSyncClient::from_keychain(&registry)?;
    let list = client.list_board_revisions(&pref, &board_slug, page)?;
    crate::print(&serde_json::to_value(&list)?)
}

fn restore(args: &[String]) -> Result<()> {
    let mut project_spec: Option<String> = None;
    let mut sha_spec: Option<String> = None;
    let mut board: Option<String> = None;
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
            "--board" => board = Some(next("--board")?),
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
    let raw_board = board
        .as_deref()
        .ok_or("sync restore requires --board <slug> (never implicitly defaults to 'main')")?;
    let board_slug = parse_board_slug(raw_board)?;
    let out = out.ok_or("sync restore requires --out NEW_FILE.sparksmith")?;
    let client = ProjectSyncClient::from_keychain(&registry)?;
    let reply = restore_with_client(&client, &pref, &board_slug, sha, &out, None)?;
    crate::print(&reply)
}

fn restore_with_client(
    client: &ProjectSyncClient,
    pref: &SyncProjectRef,
    board: &SyncBoardSlug,
    sha: SyncHash,
    out: &Path,
    keypair: Option<&AccountKeypair>,
) -> Result<Value> {
    // Rule 4 of docs/projects.md: restore always writes a new file, never overwrites.
    // `restore_board_revision_to_path` queries `Route::BoardRevision` directly (works
    // for revision 51+), transparently decrypts E2EE revisions, and publishes atomically
    // without clobbering existing files.
    let written = client.restore_board_revision_to_path(pref, board, sha, None, keypair, out)?;
    let bytes = std::fs::metadata(&written)?.len();
    Ok(json!({
        "restored": true,
        "project": format!("{}/{}", pref.publisher.as_str(), pref.project.as_str()),
        "board": board.as_str(),
        "sha256": sha.to_string(),
        "bytes": bytes,
        "path": written.display().to_string(),
    }))
}

fn set_visibility(args: &[String]) -> Result<()> {
    let mut project_spec: Option<String> = None;
    let mut vis_spec: Option<String> = None;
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
            "--licence" | "--license" => licence = Some(next(arg)?),
            "--download" => download = Some(true),
            "--no-download" => download = Some(false),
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
    let req = SyncUpdateProjectRequest {
        visibility: Some(vis),
        licence: parse_spdx_opt(licence.as_deref())?,
        download,
        ..Default::default()
    };
    let client = ProjectSyncClient::from_keychain(&registry)?;
    let reply = update_visibility_with_client(&client, &pref, &req)?;
    crate::print(&reply)
}

fn update_visibility_with_client(
    client: &ProjectSyncClient,
    pref: &SyncProjectRef,
    req: &SyncUpdateProjectRequest,
) -> Result<Value> {
    let updated = client.update_project_settings(pref, req)?;
    Ok(json!({
        "project": format!("{}/{}", pref.publisher.as_str(), pref.project.as_str()),
        "visibility": visibility_name(updated.visibility),
        "licence": updated.licence.as_ref().map(|l| l.as_str()),
        "e2ee_enabled": updated.e2ee_enabled,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use sparksmith_assist::e2ee::{
        DekRecipient, ProjectDek, encrypt_revision_bundle, project_aad_id,
        wrap_dek_for_recipients_with_expected_epoch,
    };
    use sparksmith_assist::model::keys::Secret;
    use sparksmith_core::format::{EditorFile, FILE_VERSION};
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::sync::{Arc, Mutex};
    use std::thread;

    type MockHubServer = (String, Arc<Mutex<Vec<String>>>, thread::JoinHandle<()>);

    /// Minimal HTTP/1.1 mock server for deterministic CLI sync policy tests.
    fn spawn_mock_hub(responses: Vec<(u16, &'static str, Vec<u8>)>) -> Result<MockHubServer> {
        let listener = TcpListener::bind("127.0.0.1:0")?;
        let addr = listener.local_addr()?;
        let seen: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let seen_bg = Arc::clone(&seen);
        let handle = thread::spawn(move || {
            for (status, ctype, body) in responses {
                let Ok((mut stream, _)) = listener.accept() else {
                    break;
                };
                let mut buf = Vec::new();
                let mut chunk = [0u8; 8192];
                let mut header_end = None;
                let mut content_length: usize = 0;
                while let Ok(n) = stream.read(&mut chunk) {
                    if n == 0 {
                        break;
                    }
                    buf.extend_from_slice(&chunk[..n]);
                    if header_end.is_none()
                        && let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n")
                    {
                        header_end = Some(pos + 4);
                        let headers = String::from_utf8_lossy(&buf[..pos]);
                        for line in headers.lines() {
                            if let Some((k, v)) = line.split_once(':')
                                && k.trim().eq_ignore_ascii_case("content-length")
                            {
                                content_length = v.trim().parse().unwrap_or(0);
                            }
                        }
                    }
                    if let Some(end) = header_end
                        && buf.len() >= end + content_length
                    {
                        break;
                    }
                }
                if let Ok(mut guard) = seen_bg.lock() {
                    guard.push(String::from_utf8_lossy(&buf).into_owned());
                }
                let reason = match status {
                    200 => "OK",
                    201 => "Created",
                    204 => "No Content",
                    404 => "Not Found",
                    409 => "Conflict",
                    _ => "Error",
                };
                let resp = format!(
                    "HTTP/1.1 {status} {reason}\r\nContent-Type: {ctype}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                let _ = stream.write_all(resp.as_bytes());
                let _ = stream.write_all(&body);
                let _ = stream.flush();
            }
        });
        Ok((format!("http://{addr}"), seen, handle))
    }

    fn http_body(raw_req: &str) -> &str {
        raw_req.split_once("\r\n\r\n").map_or("", |(_, b)| b)
    }

    fn sample_detail(publisher: &str, project: &str, vis: &str, e2ee: bool) -> Result<Vec<u8>> {
        Ok(serde_json::to_vec(&json!({
            "project": { "publisher": publisher, "project": project },
            "title": "Board",
            "description": "",
            "visibility": vis,
            "licence": if vis == "public" { Value::String("MIT".into()) } else { Value::Null },
            "role": "owner",
            "e2ee_enabled": e2ee,
            "updated_at": 1_765_000_000u64
        }))?)
    }

    fn write_fixture_board(path: &Path) -> Result<Vec<u8>> {
        let engine = sparksmith_automation::session::showcase(
            sparksmith_core::library::standards::Context::fixture()?,
            &sparksmith_core::StackupPresets::fixture()?,
            sparksmith_core::rules::fixtures::prototype()?,
        )?;
        sparksmith_io::persistence::write_project(
            path,
            &EditorFile {
                version: FILE_VERSION,
                project: engine.project().clone(),
                drafts: Default::default(),
            },
        )?;
        Ok(std::fs::read(path)?)
    }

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

    #[test]
    fn cli_sync_push_s3_preserves_server_privacy_and_visibility_uses_patch() -> Result<()> {
        let _context = sparksmith_core::library::standards::Context::fixture().map(|c| c.enter());
        let dir = tempfile::tempdir()?;
        let board_path = dir.path().join("sensor.sparksmith");
        let store_path = dir.path().join("project-sync.json");
        let file_bytes = write_fixture_board(&board_path)?;
        let sha = sparksmith_core::fabrication::iso_utc(0);
        let _ = sha;
        let fake_hash =
            SyncHash::parse("0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef")
                .ok_or("hash")?;
        let pref = parse_project_ref("alice/sensor")?;

        let rev_reply = serde_json::to_vec(&json!({
            "revision": {
                "sha256": fake_hash.to_string(),
                "bytes": file_bytes.len(),
                "uploaded_at": 1_765_001_000u64
            },
            "machine": "Sparksmith CLI"
        }))?;
        let (url, seen, handle) = spawn_mock_hub(vec![
            (
                200,
                "application/json",
                sample_detail("alice", "sensor", "private", false)?,
            ),
            (
                200,
                "application/json",
                serde_json::to_vec(&json!({
                    "enabled": false,
                    "allow_browser_preview": false,
                    "key_epoch": 0
                }))?,
            ),
            (200, "application/json", rev_reply),
            (
                200,
                "application/json",
                sample_detail("alice", "sensor", "public", false)?,
            ),
        ])?;

        let client = ProjectSyncClient::new(&url, Secret::new("tok_cli_s3").ok_or("tok")?)?;
        let mut store = ProjectSyncStore::default();
        // Local store stalely claims Public + download=true while Hub is Private!
        store.set(
            &board_path,
            LocalSyncRecord::new_for_board(
                pref.clone(),
                SyncBoardSlug::main(),
                fake_hash,
                SyncVisibility::Public,
                Some("MIT".into()),
                true,
                1_765_000_000,
                false,
            ),
        );
        let opts = parse_push_args(&[board_path.display().to_string()])?;
        let reply = push_with_client(
            &client,
            &mut store,
            &store_path,
            &opts,
            &[],
            &FabProvidersManifest::builtin_defaults(),
            None,
        )?;
        assert_eq!(reply["synced"], true);
        assert_eq!(reply["visibility"], "private");
        assert_eq!(reply["e2ee_enabled"], false);

        // Explicit `sync visibility` calls PATCH /v1/projects/alice/sensor via update_project_settings.
        let vis_reply = update_visibility_with_client(
            &client,
            &pref,
            &SyncUpdateProjectRequest {
                visibility: Some(SyncVisibility::Public),
                ..Default::default()
            },
        )?;
        assert_eq!(vis_reply["visibility"], "public");

        let _ = handle.join();
        let reqs = seen.lock().map_err(|_| "lock")?;
        assert_eq!(reqs.len(), 4);
        let upload_body = http_body(&reqs[2]);
        assert!(
            !upload_body.contains("\"visibility\""),
            "ordinary CLI push MUST omit visibility: {upload_body}"
        );
        assert!(
            !upload_body.contains("\"licence\""),
            "ordinary CLI push MUST omit licence: {upload_body}"
        );
        assert!(
            !upload_body.contains("\"download\""),
            "ordinary CLI push MUST omit download: {upload_body}"
        );
        assert!(reqs[3].starts_with("PATCH /v1/projects/alice/sensor "));
        Ok(())
    }

    #[test]
    fn cli_sync_s4_e2ee_push_never_sends_plaintext_and_restore_decrypts_atomically() -> Result<()> {
        let _context = sparksmith_core::library::standards::Context::fixture().map(|c| c.enter());
        let dir = tempfile::tempdir()?;
        let board_path = dir.path().join("secret.sparksmith");
        let store_path = dir.path().join("project-sync.json");
        let file_bytes = write_fixture_board(&board_path)?;
        let pref = parse_project_ref("alice/secret-board")?;
        let kp = AccountKeypair::generate()?;
        let dek = ProjectDek::generate()?;
        let project_id = project_aad_id(&pref);
        let recipients = [DekRecipient {
            kind: sparksmith_assist::e2ee::HubRecipientKind::Account,
            id: "alice".into(),
            x25519_pub_b64: kp.public_key_b64(),
        }];
        let deks = wrap_dek_for_recipients_with_expected_epoch(
            &dek,
            &project_id,
            1,
            Some(0),
            &recipients,
        )?;
        let bundle =
            encrypt_revision_bundle(&dek, &pref, 1, &file_bytes, b"glb", b"top", b"bot", b"{}")?;
        let cipher_sha = SyncHash::parse(&sparksmith_io::odb_archive::sha256_hex(
            &bundle.project_ciphertext,
        ))
        .ok_or("cipher hash")?;

        let rev_meta = serde_json::to_vec(&json!({
            "revision": {
                "sha256": cipher_sha.to_string(),
                "bytes": bundle.project_ciphertext.len(),
                "uploaded_at": 1_765_002_000u64,
                "e2ee_assets": bundle.envelopes
            },
            "machine": "Sparksmith CLI"
        }))?;
        let policy_on = serde_json::to_vec(&json!({
            "enabled": true,
            "allow_browser_preview": false,
            "key_epoch": 1
        }))?;
        let deks_json = serde_json::to_vec(&deks)?;

        let (url, seen, handle) = spawn_mock_hub(vec![
            // Push sequence: detail, policy, deks, upload
            (
                200,
                "application/json",
                sample_detail("alice", "secret-board", "private", true)?,
            ),
            (200, "application/json", policy_on),
            (200, "application/json", deks_json.clone()),
            (200, "application/json", rev_meta.clone()),
            // Restore sequence: direct BoardRevision meta, file download, deks
            (200, "application/json", rev_meta),
            (200, "application/octet-stream", bundle.project_ciphertext),
            (200, "application/json", deks_json),
        ])?;

        let client = ProjectSyncClient::new(&url, Secret::new("tok_cli_s4").ok_or("tok")?)?;
        let mut store = ProjectSyncStore::default();
        store.set(
            &board_path,
            LocalSyncRecord::new_for_board(
                pref.clone(),
                SyncBoardSlug::main(),
                cipher_sha,
                SyncVisibility::Private,
                None,
                false,
                1_765_000_000,
                true,
            ),
        );
        // Push without even passing --e2ee: server policy + local record enforce E2EE!
        let opts = parse_push_args(&[board_path.display().to_string()])?;
        let reply = push_with_client(
            &client,
            &mut store,
            &store_path,
            &opts,
            &[],
            &FabProvidersManifest::builtin_defaults(),
            Some(&kp),
        )?;
        assert_eq!(reply["e2ee_enabled"], true);
        assert_eq!(reply["key_epoch"], 1);
        assert!(reply["public_fab_zip_sha256"].is_null());

        // Restore via Route::BoardRevision + E2EE decryption + atomic no-overwrite.
        let restored_path = dir.path().join("restored-secret.sparksmith");
        let restore_reply = restore_with_client(
            &client,
            &pref,
            &SyncBoardSlug::main(),
            cipher_sha,
            &restored_path,
            Some(&kp),
        )?;
        assert_eq!(restore_reply["restored"], true);
        assert_eq!(std::fs::read(&restored_path)?, file_bytes);

        let _ = handle.join();
        let reqs = seen.lock().map_err(|_| "lock")?;
        assert_eq!(reqs.len(), 7);
        let upload_body = http_body(&reqs[3]);
        assert!(upload_body.contains("\"e2ee_assets\""));
        assert!(upload_body.contains("\"encrypted_bom_b64\""));
        assert!(!upload_body.contains("\"fab_zip\""));
        // Verify restore queried direct Route::BoardRevision (works for revision 51+).
        assert!(reqs[4].starts_with(&format!(
            "GET /v1/projects/alice/secret-board/boards/main/revisions/{cipher_sha} "
        )));
        Ok(())
    }

    #[test]
    fn cli_sync_push_fails_closed_on_multiboard_and_non_main_containers() -> Result<()> {
        use sparksmith_core::format::{
            BoardManifestEntry, MANIFEST_PATH, encode_tree_with_board_id,
        };
        let _context = sparksmith_core::library::standards::Context::fixture().map(|c| c.enter());
        let dir = tempfile::tempdir()?;
        let store_path = dir.path().join("project-sync.json");

        let engine = sparksmith_automation::session::showcase(
            sparksmith_core::library::standards::Context::fixture()?,
            &sparksmith_core::StackupPresets::fixture()?,
            sparksmith_core::rules::fixtures::prototype()?,
        )?;
        let base_file = EditorFile {
            version: FILE_VERSION,
            project: engine.project().clone(),
            drafts: Default::default(),
        };
        let main_tree = encode_tree_with_board_id(&base_file, "main")?;
        let sensor_tree = encode_tree_with_board_id(&base_file, "sensor")?;

        let write_zip =
            |path: &Path, tree: &sparksmith_core::format::files::FileSet| -> Result<()> {
                let decoded = sparksmith_core::format::decode_tree(
                    tree,
                    sparksmith_core::format::LoadMode::Full,
                )?;
                sparksmith_io::write_project(path, &decoded)?;
                Ok(())
            };

        // 1. Single non-main board [sensor]: resolves cleanly without `--board`.
        let sensor_only = dir.path().join("sensor-only.sparksmith");
        write_zip(&sensor_only, &sensor_tree)?;
        let sensor_multi = sparksmith_io::read_multi_board_project(&sensor_only)?;
        let (resolved_slug, _) = resolve_container_board(&sensor_multi, None)?;
        assert_eq!(resolved_slug.as_str(), "sensor");

        // 2. Multi-board [main, sensor] and [sensor, main]
        let mut combined = main_tree.clone();
        for (name, bytes) in sensor_tree.iter() {
            if name.starts_with("boards/sensor/") {
                combined.insert(name, bytes.clone())?;
            }
        }
        let manifest_raw = combined
            .get(MANIFEST_PATH)
            .ok_or("manifest")?
            .as_slice()
            .to_vec();
        let mut manifest_val: Value = serde_json::from_slice(&manifest_raw)?;
        let main_entry = serde_json::to_value(BoardManifestEntry {
            id: "main".into(),
            name: "Main".into(),
            path: "boards/main".into(),
        })?;
        let sensor_entry = serde_json::to_value(BoardManifestEntry {
            id: "sensor".into(),
            name: "Sensor".into(),
            path: "boards/sensor".into(),
        })?;

        let encode_manifest = |val: &Value| -> Result<Vec<u8>> {
            let mut stripped = val.clone();
            if let Some(obj) = stripped.as_object_mut() {
                obj.remove("format");
                obj.remove("version");
            }
            Ok(sparksmith_core::format::layout::write_document(
                &sparksmith_core::format::records::PROJECT_MANIFEST,
                FILE_VERSION,
                &stripped,
            )?)
        };

        let mut main_first = combined.clone();
        manifest_val["boards"] = json!([main_entry.clone(), sensor_entry.clone()]);
        main_first.insert_text(MANIFEST_PATH, encode_manifest(&manifest_val)?)?;
        let main_first_path = dir.path().join("main-first.sparksmith");
        write_zip(&main_first_path, &main_first)?;

        let mut sensor_first = combined;
        manifest_val["boards"] = json!([sensor_entry, main_entry]);
        sensor_first.insert_text(MANIFEST_PATH, encode_manifest(&manifest_val)?)?;
        let sensor_first_path = dir.path().join("sensor-first.sparksmith");
        write_zip(&sensor_first_path, &sensor_first)?;

        // Mock server accepts 0 responses — failing closed MUST make zero network requests.
        let (url, seen, _handle) = spawn_mock_hub(Vec::new())?;
        let client = ProjectSyncClient::new(&url, Secret::new("tok_fail_closed").ok_or("tok")?)?;
        let mut store = ProjectSyncStore::default();

        for (case, path, expected_fragment) in [
            (
                "main-first",
                &main_first_path,
                "ambiguous sync for multi-board project",
            ),
            (
                "sensor-first",
                &sensor_first_path,
                "ambiguous sync for multi-board project",
            ),
        ] {
            let opts = parse_push_args(&[
                path.display().to_string(),
                "--visibility".into(),
                "private".into(),
            ])?;
            let err = push_with_client(
                &client,
                &mut store,
                &store_path,
                &opts,
                &[],
                &FabProvidersManifest::builtin_defaults(),
                None,
            )
            .err()
            .ok_or_else(|| format!("{case}: expected single-board sync refusal"))?;
            assert!(
                err.to_string().contains(expected_fragment),
                "{case}: unexpected error: {err}"
            );
        }
        let reqs = seen.lock().map_err(|_| "lock")?;
        assert!(
            reqs.is_empty(),
            "fail-closed sync must make zero HTTP requests, got: {reqs:?}"
        );
        Ok(())
    }

    #[test]
    fn cli_sync_board_flag_pushes_restores_tracks_per_board_heads_and_surfaces_fab_error()
    -> Result<()> {
        use sparksmith_core::format::{
            BoardManifestEntry, MANIFEST_PATH, encode_tree_with_board_id,
        };
        let _context = sparksmith_core::library::standards::Context::fixture().map(|c| c.enter());
        let dir = tempfile::tempdir()?;
        let store_path = dir.path().join("project-sync.json");

        let engine = sparksmith_automation::session::showcase(
            sparksmith_core::library::standards::Context::fixture()?,
            &sparksmith_core::StackupPresets::fixture()?,
            sparksmith_core::rules::fixtures::prototype()?,
        )?;
        let mut base_file = EditorFile {
            version: FILE_VERSION,
            project: engine.project().clone(),
            drafts: Default::default(),
        };
        // Drop routed tracks so previews still render cleanly while public push
        // deterministically fails preflight and surfaces `public_fab_zip_error`.
        base_file.project.tracks.clear();

        let main_tree = encode_tree_with_board_id(&base_file, "main")?;
        let sensor_tree = encode_tree_with_board_id(&base_file, "sensor")?;
        let mut combined = main_tree;
        for (name, bytes) in sensor_tree.iter() {
            if name.starts_with("boards/sensor/") {
                combined.insert(name, bytes.clone())?;
            }
        }
        let manifest_raw = combined
            .get(MANIFEST_PATH)
            .ok_or("manifest")?
            .as_slice()
            .to_vec();
        let mut manifest_val: Value = serde_json::from_slice(&manifest_raw)?;
        manifest_val["boards"] = json!([
            BoardManifestEntry {
                id: "main".into(),
                name: "Main".into(),
                path: "boards/main".into(),
            },
            BoardManifestEntry {
                id: "sensor".into(),
                name: "Sensor".into(),
                path: "boards/sensor".into(),
            }
        ]);
        if let Some(obj) = manifest_val.as_object_mut() {
            obj.remove("format");
            obj.remove("version");
        }
        let mbytes = sparksmith_core::format::layout::write_document(
            &sparksmith_core::format::records::PROJECT_MANIFEST,
            FILE_VERSION,
            &manifest_val,
        )?;
        combined.insert_text(MANIFEST_PATH, mbytes)?;

        let multi = sparksmith_core::format::decode_multi_board_tree(
            &combined,
            sparksmith_core::format::LoadMode::Full,
        )?;
        let multi_path = dir.path().join("dual.sparksmith");
        sparksmith_io::write_multi_board_project(&multi_path, &multi)?;

        let sensor_bytes = sparksmith_io::encode_board_container_bytes(
            multi.board("sensor").ok_or("sensor")?,
            "sensor",
        )?;
        let sensor_sha = SyncHash::parse(&sparksmith_io::odb_archive::sha256_hex(&sensor_bytes))
            .ok_or("sensor sha")?;
        let main_sha =
            SyncHash::parse("dddddddddddddddddddddddddddddddddddddddddddddddddddddddddddddddd")
                .ok_or("main sha")?;

        let account_json = serde_json::to_vec(&json!({
            "id": "acct-alice",
            "publisher": { "slug": "alice", "keys": [] }
        }))?;
        let not_found = serde_json::to_vec(&json!({
            "error": { "code": "not_found", "message": "not found" }
        }))?;
        let policy_off = serde_json::to_vec(&json!({
            "enabled": false,
            "allow_browser_preview": false,
            "key_epoch": 0
        }))?;
        let sensor_rev_reply = serde_json::to_vec(&json!({
            "revision": {
                "sha256": sensor_sha.to_string(),
                "bytes": sensor_bytes.len(),
                "uploaded_at": 1_765_003_000u64
            },
            "machine": "Sparksmith CLI"
        }))?;
        let main_rev_reply = serde_json::to_vec(&json!({
            "revision": {
                "sha256": main_sha.to_string(),
                "bytes": 42,
                "uploaded_at": 1_765_003_100u64
            },
            "machine": "Sparksmith CLI"
        }))?;

        let (url, seen, handle) = spawn_mock_hub(vec![
            // Push 1 (--board sensor, public, new project): account, detail 404, policy 404, upload
            (200, "application/json", account_json),
            (404, "application/json", not_found.clone()),
            (404, "application/json", not_found),
            (200, "application/json", sensor_rev_reply.clone()),
            // Push 2 (--board main, existing project): detail, policy, upload
            (
                200,
                "application/json",
                sample_detail("alice", "dual", "public", false)?,
            ),
            (200, "application/json", policy_off),
            (200, "application/json", main_rev_reply),
            // Restore (--board sensor): BoardRevision meta, BoardFile bytes
            (200, "application/json", sensor_rev_reply),
            (200, "application/octet-stream", sensor_bytes.clone()),
        ])?;

        let client = ProjectSyncClient::new(&url, Secret::new("tok_multi").ok_or("tok")?)?;
        let mut store = ProjectSyncStore::default();

        // 1. Push `--board sensor` publicly -> hits `/boards/sensor/revisions` and surfaces `public_fab_zip_error`!
        let opts_sensor = parse_push_args(&[
            multi_path.display().to_string(),
            "--board".into(),
            "sensor".into(),
            "--project".into(),
            "dual".into(),
            "--visibility".into(),
            "public".into(),
            "--licence".into(),
            "MIT".into(),
        ])?;
        let reply_sensor = push_with_client(
            &client,
            &mut store,
            &store_path,
            &opts_sensor,
            &[],
            &FabProvidersManifest::builtin_defaults(),
            None,
        )?;
        assert_eq!(reply_sensor["synced"], true);
        assert_eq!(reply_sensor["board"], "sensor");
        assert!(reply_sensor["public_fab_zip_sha256"].is_null());
        assert!(
            reply_sensor["public_fab_zip_error"]
                .as_str()
                .is_some_and(|s| !s.trim().is_empty()),
            "expected public_fab_zip_error diagnostic in CLI JSON: {reply_sensor}"
        );

        // 2. Push `--board main` -> hits `/boards/main/revisions` with parent=None (independent of `sensor`!),
        //    and preserves BOTH `sensor` and `main` heads in `LocalSyncRecord.boards`!
        let opts_main = parse_push_args(&[
            multi_path.display().to_string(),
            "--board".into(),
            "main".into(),
        ])?;
        let reply_main = push_with_client(
            &client,
            &mut store,
            &store_path,
            &opts_main,
            &[],
            &FabProvidersManifest::builtin_defaults(),
            None,
        )?;
        assert_eq!(reply_main["synced"], true);
        assert_eq!(reply_main["board"], "main");

        let reloaded = ProjectSyncStore::load_from(&store_path)?;
        let rec = reloaded.get(&multi_path).ok_or("saved sync record")?;
        let sensor_slug = SyncBoardSlug::parse("sensor").ok_or("sensor slug")?;
        assert_eq!(rec.parent_for_board(&sensor_slug), Some(sensor_sha));
        assert_eq!(rec.parent_for_board(&SyncBoardSlug::main()), Some(main_sha));

        // 3. Restore `--board sensor` -> hits `/boards/sensor/revisions/{sha}` and writes exact bytes!
        let pref = parse_project_ref("alice/dual")?;
        let restored_path = dir.path().join("restored-sensor.sparksmith");
        let restore_reply = restore_with_client(
            &client,
            &pref,
            &sensor_slug,
            sensor_sha,
            &restored_path,
            None,
        )?;
        assert_eq!(restore_reply["restored"], true);
        assert_eq!(restore_reply["board"], "sensor");
        assert_eq!(std::fs::read(&restored_path)?, sensor_bytes);

        let _ = handle.join();
        let reqs = seen.lock().map_err(|_| "lock")?;
        assert!(reqs[3].starts_with("POST /v1/projects/alice/dual/boards/sensor/revisions "));
        assert!(reqs[6].starts_with("POST /v1/projects/alice/dual/boards/main/revisions "));
        assert!(
            !http_body(&reqs[6]).contains(&sensor_sha.to_string()),
            "main push must NOT inherit sensor's parent sha!"
        );
        assert!(reqs[7].starts_with(&format!(
            "GET /v1/projects/alice/dual/boards/sensor/revisions/{sensor_sha} "
        )));
        Ok(())
    }

    #[test]
    fn cli_history_and_restore_fail_closed_without_explicit_board() -> Result<()> {
        let history_err = history(&["alice/dual".into()])
            .err()
            .ok_or("history on PUBLISHER/PROJECT without --board must fail closed")?;
        assert!(
            history_err.to_string().contains("--board"),
            "unexpected history error: {history_err}"
        );

        let restore_err = restore(&[
            "alice/dual".into(),
            "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".into(),
            "--out".into(),
            "/tmp/should-not-be-written.sparksmith".into(),
        ])
        .err()
        .ok_or("restore without --board must fail closed")?;
        assert!(
            restore_err.to_string().contains("--board"),
            "unexpected restore error: {restore_err}"
        );
        Ok(())
    }

    #[test]
    fn cli_push_claim_handle_and_org_flags_work_without_existing_publisher() -> Result<()> {
        let _context = sparksmith_core::library::standards::Context::fixture().map(|c| c.enter());
        let dir = tempfile::tempdir()?;
        let board_path = dir.path().join("onboard-board.sparksmith");
        let file_bytes = write_fixture_board(&board_path)?;
        let sha =
            SyncHash::parse("0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef")
                .ok_or("hash")?;

        let account_no_pub = serde_json::to_vec(&json!({
            "id": 99,
            "email": "fresh@example.com",
            "providers": ["email"],
            "publisher": null
        }))?;
        let claimed = serde_json::to_vec(&json!({
            "slug": "fresh-maker",
            "keys": []
        }))?;
        let not_found = serde_json::to_vec(&json!({
            "error": { "code": "registry.not_found", "message": "not found" }
        }))?;
        let rev_reply = serde_json::to_vec(&json!({
            "revision": {
                "sha256": sha.to_string(),
                "bytes": file_bytes.len(),
                "uploaded_at": 1_765_012_000u64
            },
            "machine": "Sparksmith CLI"
        }))?;

        // 1. Personal push with `--claim-handle fresh-maker` claims handle without key, then pushes!
        let (url, seen, handle) = spawn_mock_hub(vec![
            (200, "application/json", account_no_pub),
            (200, "application/json", claimed),
            (404, "application/json", not_found.clone()),
            (404, "application/json", not_found.clone()),
            (200, "application/json", rev_reply.clone()),
        ])?;
        let client = ProjectSyncClient::new(&url, Secret::new("tok_cli_claim").ok_or("tok")?)?;
        let store_path = dir.path().join("store-claim.json");
        let mut store = ProjectSyncStore::default();
        let opts = parse_push_args(&[
            board_path.display().to_string(),
            "--claim-handle".into(),
            "fresh-maker".into(),
            "--project".into(),
            "first-board".into(),
            "--private".into(),
        ])?;
        let manifest = FabProvidersManifest::builtin_defaults();
        let reply = push_with_client(
            &client,
            &mut store,
            &store_path,
            &opts,
            &[],
            &manifest,
            None,
        )?;
        let _ = handle.join();
        assert_eq!(reply["synced"], true);
        assert_eq!(reply["project"], "fresh-maker/first-board");
        let reqs = seen.lock().map_err(|_| "lock")?;
        assert!(reqs[1].starts_with("POST /v1/publisher "));
        assert_eq!(http_body(&reqs[1]), r#"{"slug":"fresh-maker"}"#);

        // 2. Organization push with `--org suessco` skips GET /v1/account & POST /v1/publisher completely!
        let org_policy = serde_json::to_vec(&json!({ "require_e2ee": false }))?;
        let created_org_proj = serde_json::to_vec(&json!({
            "project": { "publisher": "suessco", "project": "sensor-hub" },
            "title": "Onboard Board",
            "description": "",
            "visibility": "private",
            "org_slug": "suessco",
            "role": "owner",
            "e2ee_enabled": false,
            "updated_at": 1_765_012_100u64
        }))?;
        let (url2, seen2, handle2) = spawn_mock_hub(vec![
            (404, "application/json", not_found.clone()),
            (404, "application/json", not_found),
            (200, "application/json", org_policy),
            (200, "application/json", created_org_proj),
            (200, "application/json", rev_reply),
        ])?;
        let client2 = ProjectSyncClient::new(&url2, Secret::new("tok_cli_org").ok_or("tok")?)?;
        let store_path2 = dir.path().join("store-org.json");
        let mut store2 = ProjectSyncStore::default();
        let opts2 = parse_push_args(&[
            board_path.display().to_string(),
            "--org".into(),
            "suessco".into(),
            "--project".into(),
            "sensor-hub".into(),
            "--private".into(),
        ])?;
        let reply2 = push_with_client(
            &client2,
            &mut store2,
            &store_path2,
            &opts2,
            &[],
            &manifest,
            None,
        )?;
        let _ = handle2.join();
        assert_eq!(reply2["synced"], true);
        assert_eq!(reply2["project"], "suessco/sensor-hub");
        let reqs2 = seen2.lock().map_err(|_| "lock")?;
        assert!(reqs2.iter().all(|r| !r.starts_with("POST /v1/publisher ")));
        assert!(reqs2.iter().all(|r| !r.starts_with("GET /v1/account ")));
        assert!(reqs2[2].starts_with("GET /v1/orgs/suessco/policy "));
        assert!(reqs2[3].starts_with("POST /v1/projects "));
        assert!(http_body(&reqs2[3]).contains(r#""org_slug":"suessco""#));
        Ok(())
    }
}
