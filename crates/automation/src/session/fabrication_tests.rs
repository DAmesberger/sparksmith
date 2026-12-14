//! `project.export_fabrication` through the JSON request contract, on the
//! shipped showcase (sketched board, cutout, milled slot): a folder and a
//! ZIP, refusal of a used folder and of unwaived errors with nothing
//! written, and waivers that unblock export, survive save and reopen and
//! undo as one step each.
use super::*;

#[path = "../../../io/tests/support/esp32_preflight.rs"]
mod esp32_preflight;

type Fallible<T> = std::result::Result<T, Box<dyn std::error::Error>>;

fn ok(session: &mut Session, request: Value) -> Fallible<Value> {
    let reply = session.dispatch(request);
    if reply["ok"] == true {
        Ok(reply["result"].clone())
    } else {
        Err(format!("refused: {}", reply["error"]).into())
    }
}

fn export(output: &Path, zip: bool, profile: Option<&str>) -> Value {
    json!({"command": "project.export_fabrication", "params": {
        "output": output.display().to_string(),
        "zip": zip,
        "profile": profile,
        "options": {"base_name": "showcase"},
    }})
}

fn names(result: &Value) -> Vec<String> {
    result["files"]
        .as_array()
        .map(|files| {
            files
                .iter()
                .filter_map(|f| f["name"].as_str().map(str::to_string))
                .collect()
        })
        .unwrap_or_default()
}

#[test]
fn the_showcase_exports_as_a_folder_and_a_zip() -> Fallible<()> {
    let dir = tempfile::tempdir()?;
    let mut session = Session::new(showcase(
        sparksmith_core::library::standards::Context::fixture()?,
        &sparksmith_core::StackupPresets::fixture()?,
        sparksmith_core::rules::fixtures::prototype()?,
    )?);
    let revision = session.engine().revision();
    let folder = dir.path().join("fab");
    let result = ok(&mut session, export(&folder, false, None))?;
    assert_eq!(result["preflight"]["blocking"], 0);
    let written = names(&result);
    for expected in [
        "showcase-copper-l1-top.gbr",
        "showcase-copper-l2-inner1.gbr",
        "showcase-copper-l3-inner2.gbr",
        "showcase-copper-l4-bottom.gbr",
        "showcase-mask-top.gbr",
        "showcase-mask-bottom.gbr",
        "showcase-paste-top.gbr",
        "showcase-legend-top.gbr",
        "showcase-profile.gbr",
        "showcase-plated.drl",
        "showcase-drill-map.gbr",
        "showcase-drill-table.txt",
        "showcase.gbrjob",
        "showcase-pos-top.csv",
        "showcase-bom.csv",
        "showcase-fabrication.pdf",
        "showcase-assembly.pdf",
    ] {
        assert!(
            written.iter().any(|n| n == expected),
            "{expected} in {written:?}"
        );
        assert!(folder.join(expected).is_file(), "{expected} on disk");
    }
    // The shipped board's milled slot and round cutout are in the profile
    // (arcs), not in the drill files.
    let profile = std::fs::read_to_string(folder.join("showcase-profile.gbr"))?;
    assert!(profile.contains("G03*") && profile.contains("%TF.FileFunction,Profile,NP*%"));
    // A used folder is refused and left alone.
    let again = session.dispatch(export(&folder, false, None));
    assert_eq!(again["ok"], false);
    assert_eq!(std::fs::read_dir(&folder)?.count(), written.len());
    // One ZIP with the same entries, in order.
    let zip_path = dir.path().join("fab.zip");
    let zipped = ok(&mut session, export(&zip_path, true, None))?;
    assert_eq!(names(&zipped), written);
    let bytes = std::fs::read(&zip_path)?;
    assert!(bytes.starts_with(b"PK\x03\x04"));
    for name in &written {
        assert!(
            bytes.windows(name.len()).any(|w| w == name.as_bytes()),
            "{name} in the archive"
        );
    }
    // Export is a file effect: no revision, no undo step.
    assert_eq!(session.engine().revision(), revision);
    Ok(())
}

/// A fault in any file is refused through the request every automation and
/// MCP client sends, as a folder and as a ZIP, and nothing is written.
#[test]
fn files_that_are_not_the_design_are_refused() -> Fallible<()> {
    use sparksmith_io::fabrication::seeded;
    let mut session = Session::new(showcase(
        sparksmith_core::library::standards::Context::fixture()?,
        &sparksmith_core::StackupPresets::fixture()?,
        sparksmith_core::rules::fixtures::prototype()?,
    )?);
    for zip in [false, true] {
        for (what, file, fault) in seeded::faults() {
            let dir = tempfile::tempdir()?;
            let output = dir.path().join(if zip { "fab.zip" } else { "fab" });
            seeded::seed(&output, fault);
            let refused = session.dispatch(export(&output, zip, None));
            assert_eq!(refused["ok"], false, "{what}");
            assert_eq!(
                refused["error"]["rule"], "fabrication.readback_mismatch",
                "{what}: {refused}"
            );
            let message = refused["error"]["message"].as_str().unwrap_or_default();
            assert!(message.contains(file), "{what}: {message}");
            assert_eq!(std::fs::read_dir(dir.path())?.count(), 0, "{what}");
        }
    }
    Ok(())
}

/// A waiver over the JSON contract keeps what the finding measured: the
/// check shows it, saving and undo keep it, and a stricter limit ends it,
/// saying what it was and is.
#[test]
fn a_waiver_states_the_value_it_accepts_and_lapses_when_it_gets_worse() -> Fallible<()> {
    let dir = tempfile::tempdir()?;
    let mut session = Session::new(showcase(
        sparksmith_core::library::standards::Context::fixture()?,
        &sparksmith_core::StackupPresets::fixture()?,
        sparksmith_core::rules::fixtures::prototype()?,
    )?);
    let apply = |session: &mut Session, editor: &str, command: &str, params: Value| {
        let revision = session.engine().revision();
        ok(
            session,
            json!({"command": "project.apply", "params": {"expected_revision": revision,
                "operation": {"editor": editor, "operation": {
                    "command": command, "params": params}}}}),
        )
    };
    let minimum = |session: &mut Session, mm: f64| -> Fallible<()> {
        for (key, mm) in [("track_width_default", 0.5), ("track_width_min", mm)] {
            let key = serde_json::to_value(match key {
                "track_width_min" => sparksmith_core::rules::RuleKey::TrackWidthMin,
                _ => sparksmith_core::rules::RuleKey::TrackWidthDefault,
            })?;
            let value = serde_json::to_value(sparksmith_core::rules::RuleValue::Length(
                sparksmith_core::units::Nm::from_mm_f64_rounded(mm)?,
            ))?;
            apply(
                session,
                "Rules",
                "rules.set_override",
                json!({"key": key, "value": value}),
            )?;
        }
        Ok(())
    };
    let narrow = |session: &mut Session| -> Fallible<Value> {
        let reply = ok(
            session,
            json!({"command": "project.query", "params": {
                "query": "fabrication.preflight", "params": {}}}),
        )?;
        reply["result"]["items"]
            .as_array()
            .into_iter()
            .flatten()
            .find(|i| i["code"] == "board.track_width")
            .cloned()
            .ok_or_else(|| "no narrow track".into())
    };
    minimum(&mut session, 0.4)?;
    let found = narrow(&mut session)?;
    let measured = found["measured"][0].clone();
    assert_eq!(measured["limit"], 0.4);
    assert_eq!(measured["unit"], "mm");
    let key = found["key"].clone();
    apply(
        &mut session,
        "Fabrication",
        "fabrication.waive",
        json!({"keys": [key], "reason": "taken"}),
    )?;
    let of = |report: &Value| report["waiver"]["accepted"][0].clone();
    let waived = |session: &mut Session| -> Fallible<Value> {
        let reply = ok(
            session,
            json!({"command": "project.query", "params": {
                "query": "fabrication.preflight", "params": {}}}),
        )?;
        reply["result"]["items"]
            .as_array()
            .into_iter()
            .flatten()
            .find(|i| i["key"] == key)
            .cloned()
            .ok_or_else(|| "no such finding".into())
    };
    assert_eq!(of(&waived(&mut session)?), measured);
    let file = dir.path().join("waived.sparksmith");
    ok(
        &mut session,
        json!({"command": "project.save", "params": {"path": file.display().to_string()}}),
    )?;
    let mut reopened = Session::new(Engine::default());
    ok(
        &mut reopened,
        json!({"command": "project.open", "params": {"expected_revision": 0,
            "path": file.display().to_string()}}),
    )?;
    assert_eq!(of(&waived(&mut reopened)?), measured);
    minimum(&mut reopened, 0.45)?;
    let lapsed = waived(&mut reopened)?;
    assert!(lapsed.get("waiver").is_none(), "{lapsed}");
    let text = lapsed["lapsed"]["text"].as_str().unwrap_or_default();
    assert!(
        text.starts_with("Was accepted at") && text.contains("0.45 mm"),
        "{text}"
    );
    let now = session.engine().revision();
    ok(
        &mut session,
        json!({"command": "project.undo", "params": {"expected_revision": now}}),
    )?;
    assert!(waived(&mut session)?.get("waiver").is_none());
    Ok(())
}

/// An agent's cancellation ends an export within its read-back: refused as
/// stopped, with nothing written.
#[test]
fn a_cancelled_export_writes_nothing() -> Fallible<()> {
    use sparksmith_generators::cancel::Cancel;
    let mut session = Session::new(showcase(
        sparksmith_core::library::standards::Context::fixture()?,
        &sparksmith_core::StackupPresets::fixture()?,
        sparksmith_core::rules::fixtures::prototype()?,
    )?);
    for zip in [false, true] {
        let dir = tempfile::tempdir()?;
        let output = dir.path().join(if zip { "fab.zip" } else { "fab" });
        let cancel = Cancel::default();
        let call = cancel.clone();
        // Cancelled once the files are made, before they are read back.
        sparksmith_io::fabrication::seeded::seed(&output, Box::new(move |_| call.set()));
        let refused = cancel.scope(|| session.dispatch(export(&output, zip, None)));
        assert_eq!(refused["error"]["rule"], "fabrication.stopped", "{refused}");
        assert_eq!(std::fs::read_dir(dir.path())?.count(), 0);
        // Another call is not cancelled.
        let other = dir.path().join("other");
        ok(&mut session, export(&other, false, None))?;
    }
    Ok(())
}

/// `project.rename` over the JSON contract names every output, and one
/// undo step takes it back.
#[test]
fn the_project_name_reaches_the_production_files() -> Fallible<()> {
    let dir = tempfile::tempdir()?;
    let mut session = Session::new(showcase(
        sparksmith_core::library::standards::Context::fixture()?,
        &sparksmith_core::StackupPresets::fixture()?,
        sparksmith_core::rules::fixtures::prototype()?,
    )?);
    let was = session.engine().project().name.clone();
    let revision = session.engine().revision();
    let renamed = ok(
        &mut session,
        json!({"command": "project.apply", "params": {
            "expected_revision": revision,
            "operation": {"editor": "Schematic", "operation": {
                "command": "project.rename", "params": {"name": "Dev board A"}}},
        }}),
    )?;
    assert_eq!(renamed["revision"], revision + 1);
    let stale = session.dispatch(json!({"command": "project.apply", "params": {
        "expected_revision": revision,
        "operation": {"editor": "Schematic", "operation": {
            "command": "project.rename", "params": {"name": "Late"}}},
    }}));
    assert_eq!(stale["ok"], false, "{stale}");
    let malformed = session.dispatch(json!({"command": "project.apply", "params": {
        "expected_revision": revision + 1,
        "operation": {"editor": "Schematic", "operation": {
            "command": "project.rename", "params": {"title": "Wrong field"}}},
    }}));
    assert_eq!(malformed["ok"], false, "{malformed}");
    assert_eq!(session.engine().project().name, "Dev board A");

    let out = dir.path().join("named");
    ok(&mut session, export(&out, false, None))?;
    let mut gerbers = 0;
    for entry in std::fs::read_dir(&out)? {
        let path = entry?.path();
        if path.extension().is_some_and(|e| e == "gbr") {
            let text = std::fs::read_to_string(&path)?;
            assert!(
                text.contains("%TF.ProjectId,Dev board A,"),
                "{}",
                path.display()
            );
            assert!(!text.contains(&was), "{}", path.display());
            gerbers += 1;
        }
        if path.to_string_lossy().ends_with("-drill-table.txt") {
            let text = std::fs::read_to_string(&path)?;
            assert!(text.starts_with("Drill table: Dev board A\n"), "{text}");
        }
    }
    assert!(gerbers > 0);
    let now = session.engine().revision();
    ok(
        &mut session,
        json!({"command": "project.undo", "params": {"expected_revision": now}}),
    )?;
    assert_eq!(session.engine().project().name, was);
    Ok(())
}

/// The query takes a whole profile; an id the profile library does not
/// hold and a malformed profile are refused. Sparksmith has no built-in ids.
#[test]
fn the_production_check_takes_a_whole_profile() -> Fallible<()> {
    let mut session = Session::new(showcase(
        sparksmith_core::library::standards::Context::fixture()?,
        &sparksmith_core::StackupPresets::fixture()?,
        sparksmith_core::rules::fixtures::prototype()?,
    )?);
    let query = |profile: Value| {
        json!({"command": "project.query", "params": {
            "query": "fabrication.preflight",
            "params": {"profile": profile},
        }})
    };
    let whole = ok(
        &mut session,
        query(serde_json::to_value(
            sparksmith_core::rules::fixtures::fine()?,
        )?),
    )?;
    // The report names the profile it checked under; the fills computed
    // under the board's own rules are stale under it.
    assert_eq!(whole["result"]["profile"], "Test fine");
    assert!(whole["result"]["blocking"].as_u64() > Some(0));

    let revision = session.engine().revision();
    let unknown = session.dispatch(query(json!("no-such-profile")));
    assert_eq!(unknown["ok"], false, "{unknown}");
    for malformed in [json!(6), json!({"id": "test-fine"})] {
        let reply = session.dispatch(query(malformed));
        assert_eq!(reply["ok"], false, "{reply}");
    }
    assert_eq!(session.engine().revision(), revision);

    // The engine alone resolves no id.
    let engine = session.engine();
    let refused = engine.query(sparksmith_core::Query::Preflight {
        profile: Some(sparksmith_core::fabrication::ProfileChoice::Id(
            "mine".into(),
        )),
    });
    assert!(refused.is_err());
    Ok(())
}

#[test]
fn unwaived_errors_block_export_and_waivers_are_saved_and_undoable() -> Fallible<()> {
    let dir = tempfile::tempdir()?;
    let mut engine = showcase(
        sparksmith_core::library::standards::Context::fixture()?,
        &sparksmith_core::StackupPresets::fixture()?,
        sparksmith_core::rules::fixtures::prototype()?,
    )?;
    // Every track is narrower than the board's own minimum: design rule
    // errors a person may accept.
    for key in [
        sparksmith_core::rules::RuleKey::TrackWidthDefault,
        sparksmith_core::rules::RuleKey::TrackWidthMin,
    ] {
        engine.apply(
            engine.revision(),
            sparksmith_core::Operation::Rules(sparksmith_core::rules::RulesCommand::SetOverride {
                key,
                value: sparksmith_core::rules::RuleValue::Length(
                    sparksmith_core::units::Nm::from_mm_f64_rounded(0.4)?,
                ),
            }),
        )?;
    }
    let mut session = Session::new(engine);
    // Switched to a finer profile, the board's own minimum kept, the fills
    // were computed under other rules: they are stale, an error that blocks
    // production and cannot be waived.
    let revision = session.engine().revision();
    ok(
        &mut session,
        json!({"command": "project.apply", "params": {
            "expected_revision": revision,
            "operation": {"editor": "Rules", "operation": {
                "command": "rules.set_fab_profile",
                "params": {"profile": sparksmith_core::rules::fixtures::fine()?,
                    "keep_overrides": true}}},
        }}),
    )?;
    let out = dir.path().join("blocked");
    let refused = session.dispatch(export(&out, false, None));
    assert_eq!(refused["ok"], false, "{refused}");
    assert!(
        refused["error"].to_string().contains("fabrication.blocked"),
        "{refused}"
    );
    assert!(!out.exists(), "nothing is written");
    let preflight = json!({"command": "project.query", "params": {
        "query": "fabrication.preflight",
        "params": {},
    }});
    let found = ok(&mut session, preflight)?;
    let of = |code: &str| -> Vec<String> {
        found["result"]["items"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|i| i["code"] == code)
            .filter_map(|i| i["key"].as_str().map(str::to_string))
            .collect()
    };
    let (stale, narrow) = (of("fill.stale"), of("board.track_width"));
    assert!(!stale.is_empty() && !narrow.is_empty(), "{found}");
    let revision = session.engine().revision();
    let refused = session.dispatch(json!({"command": "project.apply", "params": {
        "expected_revision": revision,
        "operation": {"editor": "Fabrication", "operation": {
            "command": "fabrication.waive", "params": {"keys": stale, "reason": "prototype"}}},
    }}));
    assert_eq!(refused["ok"], false, "{refused}");
    assert!(
        refused["error"]
            .to_string()
            .contains("fabrication.not_waivable"),
        "{refused}"
    );
    // With the ones that may be waived waived, the stale fills still block.
    ok(
        &mut session,
        json!({"command": "project.apply", "params": {
            "expected_revision": revision,
            "operation": {"editor": "Fabrication", "operation": {
                "command": "fabrication.waive", "params": {"keys": narrow}}},
        }}),
    )?;
    let refused = session.dispatch(export(&out, false, None));
    assert!(
        refused["error"].to_string().contains("fabrication.blocked"),
        "{refused}"
    );
    assert!(!out.exists(), "nothing is written");
    let now = session.engine().revision();
    ok(
        &mut session,
        json!({"command": "project.undo", "params": {"expected_revision": now}}),
    )?;
    let revision = session.engine().revision();
    ok(
        &mut session,
        json!({"command": "project.apply", "params": {
            "expected_revision": revision,
            "operation": {"editor": "Fill", "operation": {
                "command": "fill.refill", "params": {"target": {"fills": "all"}}}},
        }}),
    )?;
    let report = ok(
        &mut session,
        json!({"command": "project.query", "params": {
            "query": "fabrication.preflight",
            "params": {},
        }}),
    )?;
    let blocking: Vec<String> = report["result"]["items"]
        .as_array()
        .ok_or("items")?
        .iter()
        .filter(|i| i["severity"] == "error" && i.get("waiver").is_none())
        .filter_map(|i| i["key"].as_str().map(str::to_string))
        .collect();
    // None of them is one the board needs more of its profile for: those
    // are never waived.
    assert!(
        report["result"]["items"]
            .as_array()
            .ok_or("items")?
            .iter()
            .all(|i| i.get("needs").is_none())
    );
    assert!(!blocking.is_empty());
    assert_eq!(report["result"]["blocking"], blocking.len());
    // A reason is optional: without one the waiver keeps an empty reason.
    let revision = session.engine().revision();
    ok(
        &mut session,
        json!({"command": "project.apply", "params": {
            "expected_revision": revision,
            "operation": {"editor": "Fabrication", "operation": {
                "command": "fabrication.waive", "params": {"keys": [blocking[0]]}}},
        }}),
    )?;
    let waivers = &session.engine().project().production.waivers;
    assert_eq!(waivers.len(), 1);
    assert_eq!(waivers[0].reason, "");
    let now = session.engine().revision();
    ok(
        &mut session,
        json!({"command": "project.undo", "params": {"expected_revision": now}}),
    )?;
    // One key that is not printable refuses the whole list.
    let revision = session.engine().revision();
    let mut bad = blocking.clone();
    bad.push("bad\u{7}key".into());
    let refused = session.dispatch(json!({"command": "project.apply", "params": {
        "expected_revision": revision,
        "operation": {"editor": "Fabrication", "operation": {
            "command": "fabrication.waive", "params": {"keys": bad, "reason": "prototype"}}},
    }}));
    assert_eq!(refused["ok"], false);
    assert_eq!(session.engine().revision(), revision);
    assert!(session.engine().project().production.waivers.is_empty());
    // Every blocking finding is waived with one reason in one command.
    let revision = session.engine().revision();
    ok(
        &mut session,
        json!({"command": "project.apply", "params": {
            "expected_revision": revision,
            "operation": {"editor": "Fabrication", "operation": {
                "command": "fabrication.waive",
                "params": {"keys": blocking, "reason": "fabricator takes the width"}}},
        }}),
    )?;
    let result = ok(&mut session, export(&out, false, None))?;
    assert_eq!(result["preflight"]["blocking"], 0);
    assert_eq!(result["preflight"]["waived"], blocking.len());
    // Waivers are saved with the project.
    let file = dir.path().join("waived.sparksmith");
    ok(
        &mut session,
        json!({"command": "project.save", "params": {"path": file.display().to_string()}}),
    )?;
    let mut reopened = Session::new(Engine::default());
    ok(
        &mut reopened,
        json!({"command": "project.open", "params": {"expected_revision": 0, "path": file.display().to_string()}}),
    )?;
    assert_eq!(
        reopened.engine().project().production.waivers.len(),
        blocking.len()
    );
    // The waivers were one undo step.
    let now = session.engine().revision();
    ok(
        &mut session,
        json!({"command": "project.undo", "params": {"expected_revision": now}}),
    )?;
    assert!(session.engine().project().production.waivers.is_empty());
    // An unknown profile is refused.
    let unknown = session.dispatch(export(
        &dir.path().join("x"),
        false,
        Some("no-such-profile"),
    ));
    assert_eq!(unknown["ok"], false);
    Ok(())
}

/// A host that requires a reason (the app's setting) refuses a waiver
/// without one, changing nothing; with a reason it is kept.
#[test]
fn a_required_reason_refuses_a_waiver_without_one() -> Fallible<()> {
    let mut engine = Engine::default();
    engine.require_waiver_reason(true);
    let mut session = Session::new(engine);
    let waive = |revision: u64, reason: Value| {
        json!({"command": "project.apply", "params": {
            "expected_revision": revision,
            "operation": {"editor": "Fabrication", "operation": {
                "command": "fabrication.waive", "params": {"keys": ["board.clearance []"], "reason": reason}}},
        }})
    };
    let revision = session.engine().revision();
    for reason in [json!(" "), json!("")] {
        let refused = session.dispatch(waive(revision, reason));
        assert_eq!(refused["ok"], false, "{refused}");
        assert!(
            refused["error"]
                .to_string()
                .contains("fabrication.waiver_reason"),
            "{refused}"
        );
        assert_eq!(session.engine().revision(), revision);
        assert!(session.engine().project().production.waivers.is_empty());
    }
    ok(&mut session, waive(revision, json!("prototype")))?;
    assert_eq!(
        session.engine().project().production.waivers[0].reason,
        "prototype"
    );
    Ok(())
}

/// A file holds no fill copper: `project.open` refills
/// before it answers, so the production check never sees an unfilled fill
/// and fabrication never writes empty copper.
#[test]
fn opening_a_file_refills_its_fills_before_answering() -> Fallible<()> {
    let path = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../examples/esp32-s31-devboard/esp32-s31-devboard.sparksmith"
    );
    let mut session = Session::new(Engine::default());
    ok(
        &mut session,
        json!({"command": "project.open", "params": {"expected_revision": 0, "path": path}}),
    )?;
    let fills = &session.engine().project().fills;
    assert!(!fills.is_empty());
    assert!(fills.iter().all(|f| f.computed.is_some()));
    let report = ok(
        &mut session,
        json!({"command": "project.query", "params": {"query": "fabrication.preflight", "params": {}}}),
    )?;
    // Every fill is computed. The only remaining finding is the measured
    // USB impedance coverage warning on this particular board.
    let report = serde_json::from_value(report["result"].clone())?;
    esp32_preflight::assert_usb_preflight(&report, esp32_preflight::USB_UNCOUPLED_MM);
    Ok(())
}

/// A waiver names a finding by its key; any other text is refused, since
/// it could never match a finding and a file stores the key as JSON.
#[test]
fn a_waiver_key_that_names_no_finding_is_refused() -> Fallible<()> {
    let mut session = Session::new(Engine::default());
    let revision = session.engine().revision();
    let refused = session.dispatch(json!({"command": "project.apply", "params": {
        "expected_revision": revision,
        "operation": {"editor": "Fabrication", "operation": {
            "command": "fabrication.waive", "params": {"keys": ["k"], "reason": "r"}}},
    }}));
    assert_eq!(refused["ok"], false);
    assert!(
        refused["error"]
            .to_string()
            .contains("fabrication.waiver_key"),
        "{refused}"
    );
    assert_eq!(session.engine().revision(), revision);
    Ok(())
}
