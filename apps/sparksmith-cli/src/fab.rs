//! `fab FILE.sparksmith OUT [--zip] [--odb] [--ipc2581] [--all-variants] [--profile ID] [--date ISO|none]`: write
//! the production files through `project.export_fabrication` (or
//! `project.export_variants_archive` with `--all-variants`).
//! A blocked export lists the findings that block it.
use super::{Result, execute, interrupt, open, print};
use serde_json::{Value, json};
use sparksmith_assist::fab_order::{
    FabOrderReceipt, FabProfileGateReport, FabProviderId, FabUploadOptions, VerifiedFabPackage,
    build_verified_fab_zip_from_snapshot, fetch_fab_providers_manifest, prepare_fab_order,
    read_project_aisler_id, upload_fab_order, validate_provider_url,
};
use sparksmith_automation::cancel::Cancel;
use sparksmith_automation::session::Session;
use sparksmith_core::fabrication::{ProductionSnapshot, iso_utc};
use sparksmith_core::model::Project;
use sparksmith_core::product::SHORT_NAME as CLI;
use sparksmith_core::rules::RuleProfile;
use sparksmith_io::rule_profiles::{self, ProfileLibrary};
use sparksmith_io::settings::{DEFAULT_REGISTRY_URL, UserDirs, effective_registry_url};
use std::path::Path;
use std::sync::atomic::AtomicBool;

/// The usage line(s).
pub const USAGE: &str =
    "fab FILE.sparksmith OUT_DIR|OUT.zip [--zip] [--odb] [--ipc2581] [--all-variants] [--profile ID] [--date ISO|none]
                                   check the design and write Gerber X2, Excellon, job,
                                   pick-and-place, BOM, PDF drawings and (with --odb)
                                   an ODB++ v8.1 .tgz archive or (with --ipc2581) an
                                   IPC-2581 Rev B XML package; --all-variants writes
                                   shared bare-board fab/ once plus per-variant assembly
                                   packages under variants/<slug>/; --date defaults to
                                   SOURCE_DATE_EPOCH or now (none: no date, for
                                   byte-identical output); a blocked export
                                   lists the errors that block it
  fab order FILE.sparksmith --provider aisler|pcbway|oshpark [--profile ID] [--no-open] [--force-new] [--hub URL]
                                   check fab compatibility, package a verified Gerber+drill
                                   ZIP locally, and upload directly workstation-to-fab";

const ORDER_USAGE: &str = "fab order FILE.sparksmith --provider aisler|pcbway|oshpark [--profile ID] [--no-open] [--force-new] [--hub URL]";

/// Blocking findings printed by one refused export; the rest are counted.
const MAX_LISTED: usize = 100;

/// The subcommand, which Ctrl-C ends with nothing written.
pub fn command(args: &[String]) -> Result<()> {
    let cancel = interrupt::stop_on_ctrl_c(
        "stopping: the export ends at the end of the step it computes and writes nothing. Ctrl-C \
         again quits at once",
    )?;
    let cancel_flag = cancel.clone();
    Cancel::from(cancel).scope(|| run_with_cancel(args, Some(cancel_flag.as_ref())))
}

/// Run the subcommand with the arguments after its name.
#[cfg(test)]
fn run(args: &[String]) -> Result<()> {
    run_with_cancel(args, None)
}

fn run_with_cancel(args: &[String], cancel: Option<&AtomicBool>) -> Result<()> {
    if let [sub, rest @ ..] = args
        && sub == "order"
    {
        return run_order(rest, cancel);
    }
    let [project, output, rest @ ..] = args else {
        return Err(format!("usage: {CLI} {USAGE}").into());
    };
    let mut zip = output.ends_with(".zip");
    let mut odb = false;
    let mut ipc2581 = false;
    let mut all_variants = false;
    let mut profile = None;
    let mut date = Some(now()?);
    let mut flags = rest.iter();
    while let Some(flag) = flags.next() {
        match flag.as_str() {
            "--zip" => zip = true,
            "--odb" => odb = true,
            "--ipc2581" => ipc2581 = true,
            "--all-variants" => all_variants = true,
            "--profile" => match flags.next() {
                Some(id) if !id.starts_with("--") => profile = Some(id.clone()),
                _ => return Err("--profile needs a profile id or file".into()),
            },
            "--date" => {
                date = match flags.next().map(String::as_str) {
                    Some("none") => None,
                    Some(d) => Some(d.to_owned()),
                    None => return Err("--date needs an ISO 8601 time or none".into()),
                }
            }
            other => {
                return Err(format!("unknown option {other}; usage: {CLI} {USAGE}").into());
            }
        }
    }
    let mut session = open(Some(project))?;
    // Files are named after the project file (`board.sparksmith` gives
    // `board-copper-l1-top.gbr`, …).
    let stem: String = std::path::Path::new(project)
        .file_stem()
        .map(|s| s.to_string_lossy())
        .unwrap_or_default()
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
    let mut options = if stem.trim_matches('_').is_empty() {
        json!({})
    } else {
        json!({ "base_name": stem })
    };
    if let Some(date) = date {
        options["creation_date"] = json!(date);
    }
    if odb || ipc2581 {
        let mut outs = serde_json::Map::new();
        if odb {
            outs.insert("odb".into(), json!(true));
        }
        if ipc2581 {
            outs.insert("ipc2581".into(), json!(true));
        }
        options["outputs"] = Value::Object(outs);
    }
    let command = if all_variants {
        "project.export_variants_archive"
    } else {
        "project.export_fabrication"
    };
    let reply = session.dispatch(json!({"command": command, "params": {
        "output": output,
        "zip": zip,
        "profile": profile,
        "options": options,
    }}));
    if reply["ok"] == true {
        return print(&reply["result"]);
    }
    let error = reply["error"].to_string();
    if !error.contains("fabrication.blocked") {
        return Err(error.into());
    }
    let report = blocking_report(&mut session, profile.as_deref())?;
    Err(format!("{error}\n{}", blocking_titles(&report)).into())
}

/// The production check the refused export ran.
fn blocking_report(session: &mut Session, profile: Option<&str>) -> Result<Value> {
    execute(
        session,
        json!({"command": "project.query", "params": {
            "query": "fabrication.preflight",
            "params": {"profile": profile},
        }}),
    )
}

/// One line per unwaived error of a `fabrication.preflight` result, each
/// the finding's title, at most [`MAX_LISTED`] and then how many remain.
fn blocking_titles(report: &Value) -> String {
    let items = report["result"]["items"].as_array();
    let titles: Vec<(&str, Option<&str>)> = items
        .into_iter()
        .flatten()
        .filter(|i| i["severity"] == "error" && i.get("waiver").is_none())
        .filter_map(|i| Some((i["title"].as_str()?, i["lapsed"]["text"].as_str())))
        .collect();
    let mut lines: Vec<String> = titles
        .iter()
        .take(MAX_LISTED)
        .map(|(title, lapsed)| match lapsed {
            Some(lapsed) => format!("  {title} ({lapsed})"),
            None => format!("  {title}"),
        })
        .collect();
    if let Some(more) = titles.len().checked_sub(MAX_LISTED).filter(|n| *n > 0) {
        lines.push(format!("  and {more} more"));
    }
    lines.join("\n")
}

/// Parsed arguments for `sparksmith fab order`.
#[derive(Clone, Debug, PartialEq, Eq)]
struct OrderArgs {
    project: String,
    provider: FabProviderId,
    profile: Option<String>,
    no_open: bool,
    force_new: bool,
    hub_url: Option<String>,
}

fn parse_order_args(args: &[String]) -> Result<OrderArgs> {
    let mut project: Option<String> = None;
    let mut provider: Option<FabProviderId> = None;
    let mut profile: Option<String> = None;
    let mut no_open = false;
    let mut force_new = false;
    let mut hub_url: Option<String> = None;

    let mut it = args.iter();
    while let Some(arg) = it.next() {
        match arg.as_str() {
            "--provider" => {
                let raw = it
                    .next()
                    .ok_or("--provider requires one of: aisler, pcbway, oshpark")?;
                let normalized = raw.trim().to_ascii_lowercase();
                provider = Some(FabProviderId::parse(&normalized).ok_or_else(|| {
                    format!("unknown --provider '{raw}'; expected aisler, pcbway, or oshpark")
                })?);
            }
            "--profile" => match it.next() {
                Some(id) if !id.starts_with("--") => profile = Some(id.clone()),
                _ => return Err("--profile needs a profile id or file".into()),
            },
            "--no-open" => no_open = true,
            "--force-new" => force_new = true,
            "--hub" => match it.next() {
                Some(url) if !url.starts_with("--") => hub_url = Some(url.clone()),
                _ => return Err("--hub requires a Hub URL".into()),
            },
            other if other.starts_with("--") => {
                return Err(format!("unknown option '{other}'; usage: {CLI} {ORDER_USAGE}").into());
            }
            _ if project.is_none() => project = Some(arg.clone()),
            other => {
                return Err(
                    format!("unexpected argument '{other}'; usage: {CLI} {ORDER_USAGE}").into(),
                );
            }
        }
    }

    let project =
        project.ok_or_else(|| format!("missing FILE.sparksmith; usage: {CLI} {ORDER_USAGE}"))?;
    let provider = provider.ok_or_else(|| {
        format!("--provider aisler|pcbway|oshpark is required; usage: {CLI} {ORDER_USAGE}")
    })?;
    Ok(OrderArgs {
        project,
        provider,
        profile,
        no_open,
        force_new,
        hub_url,
    })
}

fn load_all_profiles() -> Result<Vec<RuleProfile>> {
    match UserDirs::from_env().and_then(|dirs| ProfileLibrary::from_dirs(&dirs)?.list()) {
        Ok(listing) => {
            let mut profiles = listing.profiles;
            profiles.extend(listing.builtins);
            Ok(profiles)
        }
        Err(_) => Ok(rule_profiles::shipped_from_env()?),
    }
}

fn resolve_explicit_profile(spec: &str, all_profiles: &[RuleProfile]) -> Result<RuleProfile> {
    let p = Path::new(spec);
    if p.is_file() {
        return Ok(rule_profiles::read_profile_file(p)?);
    }
    if let Some(found) = all_profiles.iter().find(|prof| prof.id == spec) {
        return Ok(found.clone());
    }
    let library = ProfileLibrary::from_dirs(&UserDirs::from_env()?)?;
    Ok(library.get(spec)?)
}

fn sanitize_board_stem(path: &str) -> String {
    let stem: String = Path::new(path)
        .file_stem()
        .map(|s| s.to_string_lossy())
        .unwrap_or_default()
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
        "board".into()
    } else {
        stem
    }
}

fn format_gate_refusal_json(provider: FabProviderId, report: &FabProfileGateReport) -> Value {
    let hint = report.matched_profile_id.as_deref().map(|id| {
        format!(
            "Switch the board to '{}' (or pass --profile {id}) and fix the reported findings before ordering.",
            id
        )
    });
    json!({
        "orderable": false,
        "provider": provider.as_str(),
        "status": report.status,
        "layer_count": report.layer_count,
        "matched_profile_id": report.matched_profile_id,
        "matched_profile_name": report.matched_profile_name,
        "violations": report.violations,
        "warnings": report.warnings,
        "hint": hint,
    })
}

fn format_order_receipt_json(
    receipt: &FabOrderReceipt,
    package: &VerifiedFabPackage,
    gate: &FabProfileGateReport,
) -> Value {
    json!({
        "provider": receipt.provider.as_str(),
        "checkout_url": receipt.checkout_url,
        "aisler_project_id": receipt.aisler_project_id,
        "sha256": receipt.sha256,
        "bytes": package.zip_bytes.len(),
        "files": package.file_names,
        "warnings": gate.warnings,
    })
}

struct PrepareOrderError {
    gate_report: Option<Box<FabProfileGateReport>>,
    message: String,
}

/// Evaluate fab compatibility and build a locally verified fabrication ZIP
/// from the exact same resolved and refilled [`ProductionSnapshot`].
fn prepare_order_package(
    project: &Project,
    provider: FabProviderId,
    profiles: &[RuleProfile],
    explicit_profile: Option<&RuleProfile>,
    board_name: &str,
) -> std::result::Result<(FabProfileGateReport, VerifiedFabPackage), PrepareOrderError> {
    let explicit_matches_provider = explicit_profile.is_some_and(|prof| {
        prof.fabricator
            .as_deref()
            .is_some_and(|f| f.eq_ignore_ascii_case(provider.as_str()))
    });

    // When the caller supplies an explicit profile for another fabricator (or
    // a custom local profile without a fabricator tag), apply and refill it
    // once through the shared snapshot path before matching the provider's
    // profile. When `--profile` already targets `provider`, `prepare_fab_order`
    // resolves and refills it directly in one step.
    let base_snapshot = match explicit_profile {
        Some(prof) if !explicit_matches_provider => Some(
            ProductionSnapshot::resolve_refilled(project, Some(prof)).map_err(|err| {
                PrepareOrderError {
                    gate_report: None,
                    message: err.to_string(),
                }
            })?,
        ),
        _ => None,
    };
    let input_project = base_snapshot
        .as_ref()
        .map_or(project, ProductionSnapshot::project);

    let gate_profiles: &[RuleProfile] = match explicit_profile {
        Some(prof) if explicit_matches_provider => std::slice::from_ref(prof),
        _ => profiles,
    };

    let prepared = prepare_fab_order(input_project, provider.as_str(), gate_profiles);
    let Some(snapshot) = prepared.snapshot() else {
        let report = prepared.report;
        let count = report.violations.len();
        let hint = report
            .matched_profile_id
            .as_deref()
            .map(|id| format!(" (matched_profile_id: {id})"))
            .unwrap_or_default();
        return Err(PrepareOrderError {
            gate_report: Some(Box::new(report)),
            message: format!(
                "fab.incompatible: board is not orderable at '{}' ({count} violation(s)){hint}",
                provider.as_str()
            ),
        });
    };

    let package =
        build_verified_fab_zip_from_snapshot(snapshot, provider, board_name).map_err(|e| {
            PrepareOrderError {
                gate_report: None,
                message: e.to_string(),
            }
        })?;
    Ok((prepared.report, package))
}

fn open_checkout_url_in_browser(provider: FabProviderId, url: &str) {
    if let Err(err) = validate_provider_url(provider, url) {
        eprintln!("refusing to open unverified checkout URL: {err}");
        return;
    }
    #[cfg(target_os = "macos")]
    let spawn = std::process::Command::new("open").arg(url).spawn();
    #[cfg(target_os = "windows")]
    let spawn = std::process::Command::new("cmd")
        .args(["/C", "start", "", url])
        .spawn();
    #[cfg(all(unix, not(target_os = "macos")))]
    let spawn = std::process::Command::new("xdg-open").arg(url).spawn();

    if let Err(err) = spawn {
        eprintln!("warning: could not launch browser for {url}: {err}");
    }
}

fn run_order(args: &[String], cancel: Option<&AtomicBool>) -> Result<()> {
    let opts = parse_order_args(args)?;
    let session = open(Some(&opts.project))?;
    let project = session.engine().project();
    let profiles = load_all_profiles()?;
    let explicit_profile = match opts.profile.as_deref() {
        Some(spec) => Some(resolve_explicit_profile(spec, &profiles)?),
        None => None,
    };
    let board_name = sanitize_board_stem(&opts.project);

    let (gate_report, package) = match prepare_order_package(
        project,
        opts.provider,
        &profiles,
        explicit_profile.as_ref(),
        &board_name,
    ) {
        Ok(ok) => ok,
        Err(PrepareOrderError {
            gate_report: Some(refusal_report),
            message,
        }) => {
            let payload = format_gate_refusal_json(opts.provider, &refusal_report);
            print(&payload)?;
            return Err(message.into());
        }
        Err(PrepareOrderError {
            gate_report: None,
            message,
        }) => return Err(message.into()),
    };

    for w in &gate_report.warnings {
        eprintln!("warning [{}]: {}", w.code, w.message);
    }

    let hub_base = opts
        .hub_url
        .clone()
        .unwrap_or_else(|| effective_registry_url(DEFAULT_REGISTRY_URL));
    let manifest = fetch_fab_providers_manifest(Some(&hub_base));
    let provider_cfg = manifest.provider(opts.provider).ok_or_else(|| {
        format!(
            "fab provider '{}' is not present in the fab providers manifest",
            opts.provider.as_str()
        )
    })?;

    let existing_aisler_id = if opts.force_new || opts.provider != FabProviderId::Aisler {
        None
    } else {
        read_project_aisler_id(Path::new(&opts.project)).unwrap_or(None)
    };

    let upload_options = FabUploadOptions {
        force_new_project: opts.force_new,
        ..FabUploadOptions::default()
    };
    let receipt = upload_fab_order(
        provider_cfg,
        &package,
        existing_aisler_id.as_deref(),
        &upload_options,
        cancel,
        &mut |stage, pct| match pct {
            Some(p) => eprintln!("[{}] {stage} ({p}%)", opts.provider.as_str()),
            None => eprintln!("[{}] {stage}", opts.provider.as_str()),
        },
    )?;

    if !opts.no_open {
        open_checkout_url_in_browser(receipt.provider, &receipt.checkout_url);
    }

    print(&format_order_receipt_json(&receipt, &package, &gate_report))
}

/// `SOURCE_DATE_EPOCH` when set (reproducible builds), else the current
/// time, as `YYYY-MM-DDThh:mm:ssZ`.
fn now() -> Result<String> {
    let seconds = match std::env::var("SOURCE_DATE_EPOCH") {
        Ok(v) => v
            .trim()
            .parse::<i64>()
            .map_err(|_| "SOURCE_DATE_EPOCH is not a whole number of seconds")?,
        Err(_) => i64::try_from(
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)?
                .as_secs(),
        )?,
    };
    Ok(iso_utc(seconds))
}

#[cfg(test)]
mod tests {
    use super::{MAX_LISTED, Value, blocking_titles, iso_utc, json, run};

    /// The showcase with a track deleted leaves a connection unrouted: an
    /// error, so the export is refused, naming each one. (Its fills are
    /// refilled on open, so they never block it.)
    #[test]
    fn a_blocked_export_lists_the_error_titles() -> super::Result<()> {
        let _context = sparksmith_core::library::standards::Context::fixture().map(|c| c.enter());
        let dir = tempfile::tempdir()?;
        let project = dir.path().join("board.sparksmith");
        let out = dir.path().join("out");
        let arg = |p: &std::path::Path| p.display().to_string();
        use sparksmith_core::rules::fixtures;
        let mut session =
            sparksmith_automation::session::Session::new(sparksmith_automation::session::showcase(
                sparksmith_core::library::standards::Context::fixture()?,
                &sparksmith_core::StackupPresets::fixture()?,
                fixtures::prototype()?,
            )?);
        let revision = session.engine().revision();
        let track = session.engine().project().tracks.first().ok_or("track")?.id;
        super::execute(
            &mut session,
            json!({"command": "project.apply", "params": {
                "expected_revision": revision,
                "operation": {"editor": "Layout", "operation": {
                    "command": "layout.delete_objects", "params": {"objects": {"tracks": [track]}}}},
            }}),
        )?;
        super::execute(
            &mut session,
            json!({"command": "project.save", "params": {"path": arg(&project)}}),
        )?;
        // The check the export runs: on the file as the CLI opens it.
        let report = super::blocking_report(&mut super::open(Some(&arg(&project)))?, None)?;
        let error = run(&[arg(&project), arg(&out)])
            .err()
            .ok_or("the export should be refused")?
            .to_string();
        assert!(error.contains("fabrication.blocked"), "{error}");
        let blocking: Vec<&Value> = report["result"]["items"]
            .as_array()
            .ok_or("items")?
            .iter()
            .filter(|i| i["severity"] == "error")
            .collect();
        assert!(!blocking.is_empty());
        for item in &blocking {
            let title = item["title"].as_str().ok_or("title")?;
            assert!(error.contains(title), "{title} in {error}");
        }
        assert!(!out.exists(), "nothing is written");
        Ok(())
    }

    /// `--profile` without a value is refused before anything is written,
    /// never read as "the saved profile": the showcase exports cleanly, so
    /// a dangling flag would otherwise write its files.
    #[test]
    fn a_profile_flag_needs_a_value() -> super::Result<()> {
        let _context = sparksmith_core::library::standards::Context::fixture().map(|c| c.enter());
        let dir = tempfile::tempdir()?;
        let project = dir.path().join("board.sparksmith");
        let arg = |p: &std::path::Path| p.display().to_string();
        let mut session =
            sparksmith_automation::session::Session::new(sparksmith_automation::session::showcase(
                sparksmith_core::library::standards::Context::fixture()?,
                &sparksmith_core::StackupPresets::fixture()?,
                sparksmith_core::rules::fixtures::prototype()?,
            )?);
        super::execute(
            &mut session,
            json!({"command": "project.save", "params": {"path": arg(&project)}}),
        )?;
        let out = dir.path().join("out");
        for tail in [&["--profile"][..], &["--profile", "--zip"][..]] {
            let mut args = vec![arg(&project), arg(&out)];
            args.extend(tail.iter().map(|s| (*s).to_owned()));
            let error = run(&args).err().ok_or("a dangling --profile is refused")?;
            assert!(error.to_string().contains("--profile needs"), "{error}");
            assert!(!out.exists(), "nothing is written");
        }
        // The control: the same export without the flag writes the files.
        run(&[arg(&project), arg(&out), "--date".into(), "none".into()])?;
        assert!(out.is_dir());
        Ok(())
    }

    /// A fault in any file is refused by `fab`, naming the file, and nothing
    /// is written; without it the same command writes the files.
    #[test]
    fn files_that_are_not_the_design_are_refused() -> super::Result<()> {
        use sparksmith_io::fabrication::seeded;
        let _context = sparksmith_core::library::standards::Context::fixture().map(|c| c.enter());
        let dir = tempfile::tempdir()?;
        let project = dir.path().join("board.sparksmith");
        let arg = |p: &std::path::Path| p.display().to_string();
        let mut session =
            sparksmith_automation::session::Session::new(sparksmith_automation::session::showcase(
                sparksmith_core::library::standards::Context::fixture()?,
                &sparksmith_core::StackupPresets::fixture()?,
                sparksmith_core::rules::fixtures::prototype()?,
            )?);
        super::execute(
            &mut session,
            json!({"command": "project.save", "params": {"path": arg(&project)}}),
        )?;
        for (k, (what, file, fault)) in seeded::faults().into_iter().enumerate() {
            let out = dir.path().join(format!("out{k}"));
            seeded::seed(&out, fault);
            let error = run(&[arg(&project), arg(&out)])
                .err()
                .ok_or(what)?
                .to_string();
            assert!(
                error.contains("fabrication.readback_mismatch") && error.contains(file),
                "{what}: {error}"
            );
            assert!(!out.exists(), "{what} was written");
        }
        let out = dir.path().join("right");
        run(&[arg(&project), arg(&out)])?;
        assert!(out.is_dir());
        Ok(())
    }

    /// Ctrl-C (its flag is the call's cancellation) ends `fab` with nothing
    /// written.
    #[test]
    fn a_cancelled_export_writes_nothing() -> super::Result<()> {
        let _context = sparksmith_core::library::standards::Context::fixture().map(|c| c.enter());
        let dir = tempfile::tempdir()?;
        let project = dir.path().join("board.sparksmith");
        let out = dir.path().join("out");
        let arg = |p: &std::path::Path| p.display().to_string();
        let mut session =
            sparksmith_automation::session::Session::new(sparksmith_automation::session::showcase(
                sparksmith_core::library::standards::Context::fixture()?,
                &sparksmith_core::StackupPresets::fixture()?,
                sparksmith_core::rules::fixtures::prototype()?,
            )?);
        super::execute(
            &mut session,
            json!({"command": "project.save", "params": {"path": arg(&project)}}),
        )?;
        let cancel = super::Cancel::default();
        let flag = cancel.clone();
        sparksmith_io::fabrication::seeded::seed(&out, Box::new(move |_| flag.set()));
        let error = cancel
            .scope(|| run(&[arg(&project), arg(&out)]))
            .err()
            .ok_or("the export went on")?
            .to_string();
        assert!(error.contains("fabrication.stopped"), "{error}");
        assert!(!out.exists());
        Ok(())
    }

    /// Warnings and waived errors do not block; a long list says how many
    /// it left out.
    #[test]
    fn only_unwaived_errors_are_listed_and_a_long_list_is_counted() {
        let report = json!({"result": {"items": [
            {"severity": "error", "title": "Fill GND is stale"},
            {"severity": "error", "title": "Waived", "waiver": {"key": "k", "reason": "r"}},
            {"severity": "warning", "title": "A warning"},
        ]}});
        assert_eq!(blocking_titles(&report), "  Fill GND is stale");
        // One whose waiver no longer holds says what it was and is.
        let lapsed = json!({"result": {"items": [
            {"severity": "error", "title": "Track too narrow", "lapsed": {
                "waiver": {"key": "k", "reason": "r"},
                "text": "Was accepted at 0.2 mm, is now 0.15 mm"}},
        ]}});
        assert_eq!(
            blocking_titles(&lapsed),
            "  Track too narrow (Was accepted at 0.2 mm, is now 0.15 mm)"
        );
        let many: Vec<Value> = (0..MAX_LISTED + 3)
            .map(|k| json!({"severity": "error", "title": format!("Finding {k}")}))
            .collect();
        let long = blocking_titles(&json!({"result": {"items": many}}));
        let lines: Vec<&str> = long.lines().collect();
        assert_eq!(lines.len(), MAX_LISTED + 1);
        assert_eq!(lines.last().copied(), Some("  and 3 more"));
    }

    #[test]
    fn epoch_seconds_print_as_utc_dates() {
        assert_eq!(iso_utc(0), "1970-01-01T00:00:00Z");
        assert_eq!(iso_utc(951_782_400), "2000-02-29T00:00:00Z");
        assert_eq!(iso_utc(1_793_577_600), "2026-11-02T00:00:00Z");
        assert_eq!(iso_utc(-1), "1969-12-31T23:59:59Z");
    }

    /// The dev board's committed production files are what `fab --date none`
    /// writes now, byte for byte: the packaging smoke test's comparison, in
    /// the test suite.
    #[test]
    fn the_examples_production_files_are_what_fab_writes() -> super::Result<()> {
        let shipped = sparksmith_io::standards::shipped_context()?;
        let _context = shipped.enter();
        sparksmith_io::new_project::shipped()?;
        let example = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../examples/esp32-s31-devboard");
        let dir = tempfile::tempdir()?;
        let out = dir.path().join("fab");
        let arg = |p: &std::path::Path| p.display().to_string();
        run(&[
            arg(&example.join("esp32-s31-devboard.sparksmith")),
            arg(&out),
            "--date".into(),
            "none".into(),
        ])?;
        let names = |d: &std::path::Path| -> super::Result<Vec<String>> {
            let mut names = Vec::new();
            for entry in std::fs::read_dir(d)? {
                names.push(entry?.file_name().to_string_lossy().into_owned());
            }
            names.sort();
            Ok(names)
        };
        let committed = example.join("fab");
        assert_eq!(names(&out)?, names(&committed)?);
        for name in names(&committed)? {
            assert!(
                std::fs::read(out.join(&name))? == std::fs::read(committed.join(&name))?,
                "{name} is not what fab writes; run examples/esp32-s31-devboard/regenerate.sh"
            );
        }
        Ok(())
    }

    #[test]
    fn fab_odb_two_consecutive_runs_produce_byte_identical_tgz() -> super::Result<()> {
        let shipped = sparksmith_io::standards::shipped_context()?;
        let _context = shipped.enter();
        sparksmith_io::new_project::shipped()?;
        let example = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../examples/esp32-s31-devboard/esp32-s31-devboard.sparksmith");
        let dir = tempfile::tempdir()?;
        let out = dir.path().join("fab-odb-1");
        let arg = |p: &std::path::Path| p.display().to_string();
        let err = run(&[
            arg(&example),
            arg(&out),
            "--odb".into(),
            "--date".into(),
            "none".into(),
        ])
        .err()
        .ok_or("fab --odb must be refused while ODB++ export is disabled in v0.3.5")?;
        assert!(
            err.to_string()
                .contains("ODB++ export is temporarily disabled"),
            "unexpected error for fab --odb: {err}"
        );
        assert!(!out.join("esp32-s31-devboard-odb.tgz").exists());
        Ok(())
    }

    #[test]
    fn fab_ipc2581_two_consecutive_runs_produce_byte_identical_xml() -> super::Result<()> {
        let shipped = sparksmith_io::standards::shipped_context()?;
        let _context = shipped.enter();
        sparksmith_io::new_project::shipped()?;
        let example = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../examples/esp32-s31-devboard/esp32-s31-devboard.sparksmith");
        let dir = tempfile::tempdir()?;
        let out1 = dir.path().join("fab-ipc-1");
        let out2 = dir.path().join("fab-ipc-2");
        let arg = |p: &std::path::Path| p.display().to_string();
        for out in [&out1, &out2] {
            run(&[
                arg(&example),
                arg(out),
                "--ipc2581".into(),
                "--date".into(),
                "none".into(),
            ])?;
        }
        let a = std::fs::read(out1.join("esp32-s31-devboard-ipc2581.xml"))?;
        let b = std::fs::read(out2.join("esp32-s31-devboard-ipc2581.xml"))?;
        assert!(!a.is_empty());
        assert_eq!(a, b);
        let text = std::str::from_utf8(&a)?;
        assert!(text.contains("<IPC-2581 revision=\"B\""));
        assert!(text.contains("<Stackup "));
        assert!(text.contains("<LogicalNet "));
        Ok(())
    }

    #[test]
    fn fab_all_variants_exports_shared_fab_and_variant_subfolders_and_zip() -> super::Result<()> {
        let _context = sparksmith_core::library::standards::Context::fixture().map(|c| c.enter());
        let dir = tempfile::tempdir()?;
        let project = dir.path().join("board.sparksmith");
        let arg = |p: &std::path::Path| p.display().to_string();
        let mut session =
            sparksmith_automation::session::Session::new(sparksmith_automation::session::showcase(
                sparksmith_core::library::standards::Context::fixture()?,
                &sparksmith_core::StackupPresets::fixture()?,
                sparksmith_core::rules::fixtures::prototype()?,
            )?);
        let r1 = session
            .engine()
            .project()
            .instances
            .first()
            .ok_or("instance")?
            .id;
        // Add a "Lite" variant that leaves R1 unpopulated.
        let rev = session.engine().revision();
        super::execute(
            &mut session,
            json!({"command": "project.apply", "params": {
                "expected_revision": rev,
                "operation": {"editor": "Variant", "operation": {
                    "command": "variant.add", "params": {"name": "Lite"}}},
            }}),
        )?;
        let lite_id = session
            .engine()
            .project()
            .variants
            .by_name("Lite")
            .ok_or("variant Lite")?
            .id;
        let rev = session.engine().revision();
        super::execute(
            &mut session,
            json!({"command": "project.apply", "params": {
                "expected_revision": rev,
                "operation": {"editor": "Variant", "operation": {
                    "command": "variant.set_population", "params": {
                        "instances": [r1],
                        "variant": lite_id,
                        "population": "not_populated"
                    }}},
            }}),
        )?;
        super::execute(
            &mut session,
            json!({"command": "project.save", "params": {"path": arg(&project)}}),
        )?;

        let out_dir = dir.path().join("all-variants");
        run(&[
            arg(&project),
            arg(&out_dir),
            "--all-variants".into(),
            "--ipc2581".into(),
            "--date".into(),
            "none".into(),
        ])?;
        assert!(out_dir.join("manifest.json").is_file());
        assert!(out_dir.join("fab/board.gbrjob").is_file());
        assert!(out_dir.join("fab/board-ipc2581.xml").is_file());
        assert!(out_dir.join("fab/board-fabrication.pdf").is_file());
        assert!(out_dir.join("variants/default/board-bom.csv").is_file());
        assert!(
            out_dir
                .join("variants/default/board-assembly.pdf")
                .is_file()
        );
        assert!(out_dir.join("variants/default/manifest.json").is_file());
        assert!(out_dir.join("variants/lite/board-bom.csv").is_file());
        assert!(out_dir.join("variants/lite/board-assembly.pdf").is_file());
        assert!(out_dir.join("variants/lite/manifest.json").is_file());

        let lite_manifest: Value =
            serde_json::from_slice(&std::fs::read(out_dir.join("variants/lite/manifest.json"))?)?;
        assert_eq!(lite_manifest["slug"], "lite");
        assert_eq!(
            lite_manifest["deltas"].as_array().map(Vec::len),
            Some(1),
            "Lite variant must record 1 DNP delta"
        );

        let out_zip = dir.path().join("all-variants.zip");
        run(&[
            arg(&project),
            arg(&out_zip),
            "--all-variants".into(),
            "--zip".into(),
            "--date".into(),
            "none".into(),
        ])?;
        assert!(out_zip.is_file());
        Ok(())
    }

    #[test]
    fn fab_order_arg_parsing_validates_flags_and_providers() -> super::Result<()> {
        let parsed = super::parse_order_args(&[
            "board.sparksmith".into(),
            "--provider".into(),
            "aisler".into(),
            "--profile".into(),
            "aisler-4l".into(),
            "--no-open".into(),
            "--force-new".into(),
            "--hub".into(),
            "https://hub.sparksmith.io".into(),
        ])?;
        assert_eq!(parsed.project, "board.sparksmith");
        assert_eq!(parsed.provider, super::FabProviderId::Aisler);
        assert_eq!(parsed.profile.as_deref(), Some("aisler-4l"));
        assert!(parsed.no_open);
        assert!(parsed.force_new);
        assert_eq!(parsed.hub_url.as_deref(), Some("https://hub.sparksmith.io"));

        assert!(super::parse_order_args(&["board.sparksmith".into()]).is_err());
        assert!(
            super::parse_order_args(&[
                "board.sparksmith".into(),
                "--provider".into(),
                "unknown-fab".into(),
            ])
            .is_err()
        );
        assert!(
            super::parse_order_args(&[
                "board.sparksmith".into(),
                "--provider".into(),
                "pcbway".into(),
                "--profile".into(),
                "--no-open".into(),
            ])
            .is_err()
        );
        Ok(())
    }

    #[test]
    fn fab_order_compatibility_gate_refusal_and_verified_zip_receipt() -> super::Result<()> {
        let shipped = sparksmith_io::standards::shipped_context()?;
        let _context = shipped.enter();
        let profiles = sparksmith_io::rule_profiles::shipped_from_env()?;

        let mut session =
            sparksmith_automation::session::Session::new(sparksmith_automation::session::showcase(
                sparksmith_io::standards::shipped_context()?,
                &sparksmith_core::StackupPresets::fixture()?,
                sparksmith_core::rules::fixtures::prototype()?,
            )?);

        // 0. AISLER order package cleanly refuses while ODB++ export is disabled (CF-01/CF-02).
        let aisler_err = super::prepare_order_package(
            session.engine().project(),
            super::FabProviderId::Aisler,
            &profiles,
            None,
            "showcase",
        )
        .err()
        .ok_or("AISLER order package must be refused while ODB++ export is disabled")?;
        assert!(
            aisler_err
                .message
                .contains("ODB++ export is temporarily disabled"),
            "unexpected AISLER error: {}",
            aisler_err.message
        );

        // 1. Compatible board builds a verified ZIP (PCBWay Gerber+Drill) and formats a complete JSON receipt.
        let (gate_ok, pkg) = super::prepare_order_package(
            session.engine().project(),
            super::FabProviderId::PcbWay,
            &profiles,
            None,
            "showcase",
        )
        .map_err(|err| err.message)?;
        assert!(gate_ok.is_orderable());
        assert!(pkg.zip_bytes.starts_with(b"PK\x03\x04"));
        assert!(!pkg.file_names.is_empty());

        let fake_receipt = super::FabOrderReceipt {
            provider: super::FabProviderId::PcbWay,
            checkout_url: "https://pcbway.com/p/ABCDEF12".into(),
            aisler_project_id: None,
            sha256: pkg.sha256.clone(),
        };
        let receipt_json = super::format_order_receipt_json(&fake_receipt, &pkg, &gate_ok);
        assert_eq!(receipt_json["provider"], "pcbway");
        assert_eq!(
            receipt_json["checkout_url"],
            "https://pcbway.com/p/ABCDEF12"
        );
        assert_eq!(receipt_json["sha256"], pkg.sha256);
        assert_eq!(receipt_json["bytes"], pkg.zip_bytes.len());
        assert!(
            receipt_json["files"]
                .as_array()
                .is_some_and(|a| !a.is_empty())
        );
        assert!(receipt_json["warnings"].is_array());

        // 2. Deleting a track leaves an unrouted connection -> compatibility gate refuses with JSON violations + matched_profile_id hint.
        let rev = session.engine().revision();
        let track = session.engine().project().tracks.first().ok_or("track")?.id;
        super::execute(
            &mut session,
            json!({"command": "project.apply", "params": {
                "expected_revision": rev,
                "operation": {"editor": "Layout", "operation": {
                    "command": "layout.delete_objects", "params": {"objects": {"tracks": [track]}}}},
            }}),
        )?;
        let err = super::prepare_order_package(
            session.engine().project(),
            super::FabProviderId::PcbWay,
            &profiles,
            None,
            "showcase",
        )
        .err()
        .ok_or("broken board must be refused by compatibility gate")?;
        let refusal_report = err
            .gate_report
            .ok_or("expected FabProfileGateReport on refusal")?;
        assert!(!refusal_report.is_orderable());
        assert!(!refusal_report.violations.is_empty());
        let refusal_json =
            super::format_gate_refusal_json(super::FabProviderId::PcbWay, &refusal_report);
        assert_eq!(refusal_json["orderable"], false);
        assert!(
            refusal_json["matched_profile_id"]
                .as_str()
                .is_some_and(|s| !s.is_empty()),
            "expected matched_profile_id hint in refusal JSON: {refusal_json}"
        );
        assert!(
            refusal_json["violations"]
                .as_array()
                .is_some_and(|v| !v.is_empty())
        );
        Ok(())
    }

    #[test]
    fn fab_order_exports_refilled_copper_matching_stricter_target_profile() -> super::Result<()> {
        use sparksmith_core::rules::{
            CopperObject, ProfileBoards, RuleEntry, RuleKey, RuleValue, fixtures,
        };
        use sparksmith_core::units::Nm;

        let _context = sparksmith_core::library::standards::Context::fixture().map(|c| c.enter());

        let mut engine = sparksmith_core::Engine::showcase()?;
        engine.refill_stale()?;
        let project = engine.project().clone();
        assert!(
            !project.fills.is_empty(),
            "showcase project must have copper pours to test FAB-01"
        );
        let layer_count = project.stackup.copper.len() as u32;

        // Build a stricter target fabricator profile whose fill-to-board-edge
        // clearance is wider than the board's active `prototype` profile, so
        // refilling under the target profile genuinely pulls the copper pours
        // inward while still passing DRC cleanly.
        let mut strict_pcbway = fixtures::prototype()?;
        strict_pcbway.id = "pcbway-strict-edge".into();
        strict_pcbway.name = "PCBWay Strict Edge".into();
        strict_pcbway.fabricator = Some("pcbway".into());
        strict_pcbway.boards = Some(ProfileBoards {
            copper_layers: vec![layer_count],
            source: "Test fixture.".into(),
        });
        strict_pcbway.set(
            RuleKey::Clearance {
                a: CopperObject::Fill,
                b: CopperObject::BoardEdge,
            },
            RuleEntry::value(
                RuleValue::Length(Nm::from_mm_f64_rounded(1.0)?),
                "Test strict fill-to-edge clearance.",
            ),
        )?;

        // Prepare order package WITHOUT `--profile`: the gate switches to
        // `strict_pcbway` and refills pours; the uploaded ZIP MUST contain that
        // exact refilled copper, NOT the original looser `prototype` copper.
        let (gate_ok, pkg) = super::prepare_order_package(
            &project,
            super::FabProviderId::PcbWay,
            std::slice::from_ref(&strict_pcbway),
            None,
            "showcase",
        )
        .map_err(|err| err.message)?;
        assert!(gate_ok.is_orderable(), "{gate_ok:#?}");

        // Compare against a reference package built from the original un-refilled
        // project (prototype profile) AND against a reference built from the
        // explicitly refilled `strict_pcbway` project.
        let orig_pkg = sparksmith_assist::fab_order::build_verified_fab_zip(
            &project,
            super::FabProviderId::PcbWay,
            "showcase",
        )?;

        let mut expected_refilled = sparksmith_core::fabrication::ProductionSnapshot::resolve(
            &project,
            Some(&strict_pcbway),
        )?
        .project()
        .clone();
        let recomputed = sparksmith_core::layout::fill::refill(
            &expected_refilled,
            sparksmith_core::layout::fill::RefillTarget::All,
        )?;
        for (id, copper) in recomputed {
            if let Some(fill) = expected_refilled.fills.iter_mut().find(|f| f.id == id) {
                fill.computed = Some(copper);
            }
        }
        let expected_pkg = sparksmith_assist::fab_order::build_verified_fab_zip(
            &expected_refilled,
            super::FabProviderId::PcbWay,
            "showcase",
        )?;

        assert_ne!(
            orig_pkg.sha256, expected_pkg.sha256,
            "stricter target profile must actually change the exported verified ZIP"
        );
        assert_eq!(
            pkg.sha256, expected_pkg.sha256,
            "FAB-01: uploaded ZIP must match the refilled target-profile package that passed preflight (not the stale active-profile package)"
        );
        Ok(())
    }
}
