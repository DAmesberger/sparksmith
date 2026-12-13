//! `fab FILE.sparksmith OUT [--zip] [--odb] [--ipc2581] [--all-variants] [--profile ID] [--date ISO|none]`: write
//! the production files through `project.export_fabrication` (or
//! `project.export_variants_archive` with `--all-variants`).
//! A blocked export lists the findings that block it.
use super::{Result, execute, interrupt, open, print};
use serde_json::{Value, json};
use sparksmith_automation::cancel::Cancel;
use sparksmith_automation::session::Session;
use sparksmith_core::fabrication::iso_utc;
use sparksmith_core::product::SHORT_NAME as CLI;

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
                                   lists the errors that block it";

/// Blocking findings printed by one refused export; the rest are counted.
const MAX_LISTED: usize = 100;

/// The subcommand, which Ctrl-C ends with nothing written.
pub fn command(args: &[String]) -> Result<()> {
    let cancel = interrupt::stop_on_ctrl_c(
        "stopping: the export ends at the end of the step it computes and writes nothing. Ctrl-C \
         again quits at once",
    )?;
    Cancel::from(cancel).scope(|| run(args))
}

/// Run the subcommand with the arguments after its name.
fn run(args: &[String]) -> Result<()> {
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
                    "command": "layout.track_delete", "params": {"id": track}}},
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
        let out1 = dir.path().join("fab-odb-1");
        let out2 = dir.path().join("fab-odb-2");
        let arg = |p: &std::path::Path| p.display().to_string();
        for out in [&out1, &out2] {
            run(&[
                arg(&example),
                arg(out),
                "--odb".into(),
                "--date".into(),
                "none".into(),
            ])?;
        }
        let a = std::fs::read(out1.join("esp32-s31-devboard-odb.tgz"))?;
        let b = std::fs::read(out2.join("esp32-s31-devboard-odb.tgz"))?;
        assert!(!a.is_empty());
        assert_eq!(
            sparksmith_io::odb_archive::sha256_hex(&a),
            sparksmith_io::odb_archive::sha256_hex(&b),
            "two consecutive fab --odb runs must have identical SHA-256"
        );
        assert_eq!(a, b);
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
}
