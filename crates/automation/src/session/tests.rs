use super::*;
use sparksmith_core::{
    Engine, InstanceCommand, Operation, QueryResult, UnitId, instances::NewInstance,
};

/// A sheet point a test writes in mm; test points lie within the range.
fn pt(p: [f64; 2]) -> sparksmith_core::units::PointNm {
    sparksmith_core::units::PointNm::from_mm_f64_rounded(p).unwrap_or_default()
}

type TestResult = std::result::Result<(), Box<dyn std::error::Error>>;

fn r1(engine: &Engine) -> u64 {
    engine
        .project()
        .instance_by_designator("R1")
        .or_else(|| engine.project().instances.first())
        .map_or(0, |i| i.id)
}

fn apply(operation: &Operation, revision: u64) -> Value {
    json!({"command": "project.apply", "params": {
        "expected_revision": revision,
        "operation": serde_json::to_value(operation).unwrap_or_default()
    }})
}

fn edit(session: &Session, designator: &str, revision: u64) -> Value {
    apply(
        &Operation::Instance(InstanceCommand::SetDesignator {
            instance: r1(session.engine()),
            designator: designator.into(),
        }),
        revision,
    )
}

#[test]
fn json_requests_reach_the_engine_and_report_typed_errors() -> TestResult {
    let mut session = Session::new(Engine::demo()?);
    let revision = session.engine().revision();
    let reply = session.dispatch(edit(&session, "R10", revision));
    assert_eq!(reply["ok"], true, "{reply}");
    assert_eq!(
        reply["result"]["project"]["instances"][0]["designator"],
        "R10"
    );
    assert_eq!(reply["result"]["outcome"], json!({"outcome": "none"}));
    assert!(reply["result"]["erc"].is_array());

    let stale = session.dispatch(edit(&session, "R11", revision));
    assert_eq!(stale["ok"], false);
    assert_eq!(stale["error"]["code"], "stale_revision");
    assert_eq!(stale["error"]["actual_revision"], revision + 1);

    let unknown = session.dispatch(json!({"command": "project.unknown", "params": {}}));
    assert_eq!(unknown["error"]["code"], "catalog.unknown");
    let extra = session.dispatch(json!({"command": "project.undo", "params": {"x": 1}}));
    assert_eq!(extra["error"]["code"], "malformed_request");

    assert_eq!(
        session.dispatch(json!({"command": "project.undo", "params": {"expected_revision": session.engine().revision()}}))["ok"],
        true
    );
    let empty = session.dispatch(json!({"command": "project.undo", "params": {"expected_revision": session.engine().revision()}}));
    assert_eq!(empty["error"]["code"], "history_empty");
    Ok(())
}

#[test]
fn save_and_open_are_file_effects_outside_undo_history() -> TestResult {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("session.sparksmith");
    let path_text = path.display().to_string();
    let mut session = Session::new(Engine::demo()?);
    let revision = session.engine().revision();
    assert_eq!(
        session.dispatch(edit(&session, "R10", revision))["ok"],
        true
    );
    let before = session.engine().to_file();
    let revision = session.engine().revision();

    let saved = session.dispatch(json!({"command": "project.save", "params": {"path": path_text}}));
    // The first save gives the project its identity and its file's name,
    // and nothing else.
    let mut before = before;
    before.project.name = "session".into();
    before.project.production.project_id = session.engine().project().production.project_id.clone();
    assert!(before.project.production.project_id.is_some());
    assert_eq!(session.engine().to_file(), before);
    assert_eq!(saved["result"]["saved_path"], path_text.as_str());
    assert_eq!(
        session.engine().revision(),
        revision,
        "saving is not an edit"
    );
    assert!(session.engine().can_undo());
    // Save without a path reuses the session's file.
    assert_eq!(
        session.dispatch(json!({"command": "project.save", "params": {}}))["ok"],
        true
    );

    let mut other = Session::default();
    let refused = other.dispatch(json!({"command": "project.save", "params": {}}));
    assert_eq!(refused["error"]["code"], "invalid_input");
    let opened = other.dispatch(json!({"command": "project.open", "params": {"expected_revision": other.engine().revision(), "path": path_text}}));
    assert_eq!(opened["ok"], true);
    assert_eq!(other.engine().to_file(), before);
    assert!(!other.engine().can_undo());

    std::fs::write(&path, b"broken")?;
    let failed = other.dispatch(json!({"command": "project.open", "params": {"expected_revision": other.engine().revision(), "path": path_text}}));
    assert_eq!(failed["ok"], false);
    assert_eq!(
        other.engine().to_file(),
        before,
        "a failed open changes nothing"
    );
    Ok(())
}

#[test]
fn refused_open_preserves_document_history_and_save_path() -> TestResult {
    // Defaults are cached process-wide. A child exercises their real load
    // failure without changing the environment of parallel tests.
    const CHILD: &str = "SPARKSMITH_TEST_OPEN_MISSING_LIBRARY";
    if std::env::var_os(CHILD).is_none() {
        let dir = tempfile::tempdir()?;
        let output = std::process::Command::new(std::env::current_exe()?)
            .args([
                "--exact",
                "session::tests::refused_open_preserves_document_history_and_save_path",
                "--nocapture",
            ])
            .env(CHILD, "1")
            .env(sparksmith_io::shipped::ENV, dir.path())
            .output()?;
        assert!(
            output.status.success(),
            "{}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        return Ok(());
    }

    let dir = tempfile::tempdir()?;
    let original = dir.path().join("original.sparksmith");
    let incoming = dir.path().join("incoming.sparksmith");
    let mut session = Session::new(Engine::demo()?);
    let revision = session.engine().revision();
    assert_eq!(
        session.dispatch(edit(&session, "R10", revision))["ok"],
        true
    );
    let revision = session.engine().revision();
    assert_eq!(
        session.dispatch(edit(&session, "R11", revision))["ok"],
        true
    );
    assert_eq!(
        session.dispatch(json!({"command": "project.undo", "params": {
            "expected_revision": session.engine().revision()
        }}))["ok"],
        true
    );
    assert_eq!(
        session.dispatch(json!({"command": "project.save", "params": {"path": original}}))["ok"],
        true
    );
    let mut other = Session::new(Engine::demo()?);
    assert_eq!(
        other.dispatch(json!({"command": "project.save", "params": {"path": incoming}}))["ok"],
        true
    );
    let before = session.engine().to_file();
    let revision = session.engine().revision();
    let refused = session.dispatch(json!({"command": "project.open", "params": {
        "path": incoming, "expected_revision": revision
    }}));
    assert_eq!(refused["ok"], false, "{refused}");
    assert!(
        refused.to_string().contains(sparksmith_io::shipped::ENV),
        "{refused}"
    );
    assert_eq!(session.engine().to_file(), before);
    assert_eq!(session.engine().revision(), revision);
    assert_eq!(session.path(), Some(original.as_path()));
    assert!(session.engine().can_undo());
    assert!(session.engine().can_redo());
    assert_eq!(
        session.dispatch(json!({"command": "project.save", "params": {}}))["ok"],
        true
    );
    assert_eq!(sparksmith_io::read_project(&original)?, before);
    assert_eq!(
        session.dispatch(
            json!({"command": "project.undo", "params": {"expected_revision": revision}})
        )["ok"],
        true
    );
    // Two files, two projects: each took its identity when first saved.
    let (mut mine, mut theirs) = (session.engine().to_file(), other.engine().to_file());
    assert_ne!(
        mine.project.production.project_id,
        theirs.project.production.project_id
    );
    assert_eq!(mine.project.name, "original");
    assert_eq!(theirs.project.name, "incoming");
    mine.project.name.clone_from(&theirs.project.name);
    mine.project.production.project_id = None;
    theirs.project.production.project_id = None;
    assert_eq!(mine, theirs);
    Ok(())
}

#[test]
fn refused_pinout_edits_do_not_allocate_working_documents() {
    let mut session = Session::default();
    for _ in 0..assist::MAX_WORKING * 2 {
        let reply = session.dispatch(json!({"command": "assist.pinout_edit", "params": {
            "doc": {"new": true}, "pins": {"upsert": [{}]}
        }}));
        assert_eq!(reply["error"]["code"], "assist.pinout_edit", "{reply}");
        let preview = session.dispatch(json!({"command": "assist.pinout_preview", "params": {
            "document": {}, "target": {"target": "new", "name": "Empty"}
        }}));
        assert_eq!(preview["error"]["code"], "assist.pinout_empty", "{preview}");
    }
    // Failed implicit allocation must not leave an ambiguous or empty slot either.
    let failed = session
        .dispatch(json!({"command": "assist.pinout_edit", "params": {"pins": {"upsert": [{}]}}}));
    assert_eq!(failed["error"]["code"], "assist.pinout_edit", "{failed}");
    for index in 1..=assist::MAX_WORKING {
        let reply = session
            .dispatch(json!({"command": "assist.pinout_edit", "params": {"doc": {"new": true}}}));
        assert_eq!(reply["ok"], true, "{reply}");
        assert_eq!(reply["result"]["handle"], format!("pin_{index}"));
    }
    let full = session
        .dispatch(json!({"command": "assist.pinout_edit", "params": {"doc": {"new": true}}}));
    assert_eq!(full["error"]["code"], "assist.limit", "{full}");

    let valid = session.dispatch(json!({"command": "assist.pinout_edit", "params": {
        "doc": {"handle": "pin_1"}, "pins": {"upsert": [{"row": "supply"}]}
    }}));
    assert_eq!(valid["result"]["document"]["pins"], 1, "{valid}");
    let failed = session.dispatch(json!({"command": "assist.pinout_edit", "params": {
        "doc": {"handle": "pin_1", "clear": true}, "pins": {"upsert": [{}]}
    }}));
    assert_eq!(failed["error"]["code"], "assist.pinout_edit", "{failed}");
    let unchanged = session
        .dispatch(json!({"command": "assist.pinout_edit", "params": {"doc": {"handle": "pin_1"}}}));
    assert_eq!(unchanged["result"]["document"], valid["result"]["document"]);
}

#[test]
fn native_export_writes_a_new_solidcraft_file_only() -> TestResult {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("board.solidcraft").display().to_string();
    let mut session = Session::new(Engine::demo()?);
    let request = json!({"command": "project.export_native", "params": {"path": path}});
    let first = session.dispatch(request.clone());
    assert_eq!(first["ok"], true, "{first}");
    assert!(std::path::Path::new(&path).exists());
    let second = session.dispatch(request);
    assert_eq!(second["ok"], false, "existing files are never overwritten");
    Ok(())
}

/// Beta.2 QA gap: `project.export_native {format: step}` writes the board
/// as a STEP assembly through Solidcraft's exporter, after the same plan
/// check; a path of another extension is refused, writing nothing.
#[test]
fn native_export_writes_step_when_asked() -> TestResult {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("board.step").display().to_string();
    let mut session = Session::new(Engine::demo()?);
    let reply = session.dispatch(json!({"command": "project.export_native",
        "params": {"path": path, "format": "step"}}));
    assert_eq!(reply["ok"], true, "{reply}");
    let bytes = std::fs::read(&path)?;
    assert!(bytes.starts_with(b"ISO-10303-21;"));
    let wrong = dir.path().join("other.solidcraft").display().to_string();
    let refused = session.dispatch(json!({"command": "project.export_native",
        "params": {"path": wrong, "format": "step"}}));
    assert_eq!(refused["ok"], false, "{refused}");
    assert!(!std::path::Path::new(&wrong).exists());
    Ok(())
}

/// `project.export_native` exports the mechanical tier unless asked for
/// the full one, and reports the board's bodies checked against the board
/// plan (A5); the interface tier is refused, writing nothing.
#[test]
fn native_export_reports_its_tier_and_the_check_against_the_plan() -> TestResult {
    let dir = tempfile::tempdir()?;
    let mut session = Session::new(Engine::showcase()?);
    let at = |name: &str| dir.path().join(name).display().to_string();
    let mechanical = session.dispatch(json!({"command": "project.export_native",
        "params": {"path": at("mechanical.solidcraft")}}));
    assert_eq!(mechanical["ok"], true, "{mechanical}");
    let mechanical = &mechanical["result"];
    assert_eq!(mechanical["tier"], "mechanical");
    assert_eq!(mechanical["check"]["differs"], false, "{mechanical}");
    assert_eq!(mechanical["check"]["differences"], json!([]));
    // Every face on its plan outline to the check's tolerance (1 µm).
    let deviation = mechanical["check"]["max_deviation_mm"].as_f64();
    assert!(deviation.is_some_and(|d| d < 1e-3), "{mechanical}");
    // Writing anyway is a typed choice; a board that fits is written the same.
    let full = session.dispatch(json!({"command": "project.export_native",
        "params": {"path": at("full.solidcraft"), "tier": "full", "write_anyway": true}}));
    assert_eq!(full["ok"], true, "{full}");
    let full = &full["result"];
    assert_eq!(full["tier"], "full");
    assert_eq!(full["check"]["differs"], false, "{full}");
    let planned = |r: &Value| r["check"]["planned"].as_u64().unwrap_or(0);
    assert!(planned(mechanical) > 0);
    assert!(
        planned(full) > planned(mechanical),
        "the full tier adds the tracks, vias and fills"
    );
    assert!(full["bodies"].as_u64() > mechanical["bodies"].as_u64());
    let interface = session.dispatch(json!({"command": "project.export_native",
        "params": {"path": at("interface.solidcraft"), "tier": "interface"}}));
    assert_eq!(interface["ok"], false, "{interface}");
    assert!(!dir.path().join("interface.solidcraft").exists());
    Ok(())
}

/// A refused export (its bodies do not fit the board plan) reaches every
/// transport as `export_unfit`, its message the one naming the bodies.
#[test]
fn an_unfit_export_is_reported_as_export_unfit() {
    let report = sparksmith_solidcraft::export::report(
        sparksmith_core::model::interface::Tier::Full,
        0,
        None,
        Default::default(),
    );
    let error = crate::Error::from(sparksmith_solidcraft::Error::Unfit {
        message: "export.unfit: 1 body of the model does not fit the board".into(),
        report: Box::new(report),
    });
    let diagnostic = error.diagnostic();
    assert_eq!(diagnostic.code, "export_unfit");
    assert_eq!(
        diagnostic.message,
        "export.unfit: 1 body of the model does not fit the board"
    );
}

#[test]
fn catalog_matches_the_request_type() -> TestResult {
    let catalog = Request::catalog();
    // help.search and help.topic joined the session's own requests; then
    // kicad.read, kicad.compare_copper, kicad.build, library.match_generators;
    // then library.compare_lands and library.value_on_page.
    // then library.compare_pins; then library.explain_rules and library.rule_sweep;
    // then assist.review_report; then assist.pinout_rows; then
    // library.source.personal; then library.publish_to_registry; then
    // library.my_parts, library.set_part_visibility and
    // library.withdraw_part; then layout.route_connect, layout.unroute,
    // layout.autoroute and layout.route_report; then plan.get and plan.diff;
    // then rules.net_profiles, plan.notes, plan.place and plan.suggest; then
    // layout.tune_pairs, layout.fanout, plan.sample_placements, bom.supply_sync,
    // plan.apply_option and block.arrange; then block.instantiate_from_library;
    // then assist.workflow_start, assist.workflow_submit and assist.workflow_status;
    // then assembly.ports, assembly.check, assembly.mate, assembly.connect and assembly.bridge_net;
    // then library.author_part_file;
    // then assist.folder_list, assist.folder_search and assist.file_read.
    assert_eq!(catalog.len(), 118);
    let schema = serde_json::to_string(&schemas())?;
    for command in &catalog {
        assert!(
            schema.contains(command.id),
            "{} is in the schema",
            command.id
        );
        assert!(command.params.is_object());
    }
    Ok(())
}

/// The same requests through the JSON transport and directly through the
/// engine give the same document and the same query reports.
#[test]
fn placing_and_inspecting_through_json_matches_the_engine() -> TestResult {
    let mut session = Session::new(Engine::demo()?);
    let mut engine = Engine::demo()?;
    let component = engine.project().instances[0].component;
    let first = engine.project().instances[0].clone();
    let place = Operation::Instance(InstanceCommand::Place(NewInstance {
        sheet: None,
        component,
        designator: Some("R3".into()),
        properties: vec![],
        representation: Some(first.representation),
        unit: Some(UnitId(1)),
        position: Some(pt([30.0, 0.0])),
        physical: first.physical,
    }));
    let reply = session.dispatch(apply(&place, session.engine().revision()));
    assert_eq!(reply["ok"], true, "{reply}");
    let outcome = engine.apply(engine.revision(), place)?;
    assert_eq!(reply["result"]["outcome"], serde_json::to_value(&outcome)?);
    let instance = reply["result"]["outcome"]["instance"]
        .as_u64()
        .ok_or("instance outcome")?;
    assert_eq!(session.engine().project(), engine.project());

    let inspected =
        session.dispatch(json!({"command": "project.query", "params": {"query": "component.inspect", "params": {"instance": instance}}}));
    assert_eq!(inspected["ok"], true, "{inspected}");
    let direct = engine.query(Query::InspectInstance { instance })?;
    assert_eq!(inspected["result"], serde_json::to_value(&direct)?);
    let QueryResult::Instance(report) = direct else {
        return Err("instance report expected".into());
    };
    assert_eq!(report.designator, "R3");
    assert_eq!(report.occurrences, 1);
    assert_eq!(
        inspected["result"]["result"]["units"][0]["state"]["state"],
        "placed"
    );

    let target = json!({"target": "revision", "id": {"kind": "component", "id": component.id, "revision": component.revision}});
    let checked =
        session.dispatch(json!({"command": "project.query", "params": {"query": "component.check", "params": {"target": target}}}));
    assert_eq!(checked["ok"], true, "{checked}");
    let direct = engine.query(Query::CheckDefinition {
        target: serde_json::from_value(target)?,
    })?;
    assert_eq!(checked["result"], serde_json::to_value(&direct)?);
    let revision = session.engine().revision();
    let missing =
        session.dispatch(json!({"command": "project.query", "params": {"query": "component.inspect", "params": {"instance": 999}}}));
    assert_eq!(missing["error"]["code"], "not_found");
    assert_eq!(
        session.engine().revision(),
        revision,
        "queries change nothing"
    );
    assert!(!session.engine().can_redo());
    Ok(())
}

/// `instance.set_properties` sent as JSON text returns the same effective
/// values as the engine; invalid text is a typed error that changes nothing.
#[test]
fn set_properties_through_json_returns_the_engine_effective_values() -> TestResult {
    let mut session = Session::new(Engine::demo()?);
    let mut engine = Engine::demo()?;
    let instance = r1(&engine);
    let field = engine
        .project()
        .library
        .fields
        .first()
        .map(|f| f.id)
        .ok_or("demo field")?;
    let request = |text: &str, revision: u64| {
        json!({"command": "project.apply", "params": {
            "expected_revision": revision,
            "operation": {"editor": "Instance", "operation": {
                "command": "instance.set_properties",
                "params": {"instance": instance, "edits": [
                    {"field": field, "input": {"input": "text", "value": text}}
                ]}
            }}
        }})
    };
    let reply = session.dispatch(request("4.7k", session.engine().revision()));
    assert_eq!(reply["ok"], true, "{reply}");
    let operation: Operation =
        serde_json::from_value(request("4.7k", engine.revision())["params"]["operation"].clone())?;
    let outcome = engine.apply(engine.revision(), operation)?;
    assert_eq!(reply["result"]["outcome"], serde_json::to_value(&outcome)?);
    let effective = &reply["result"]["outcome"]["effective"][0];
    assert_eq!(effective["value"]["value"]["si"], "4700");
    assert_eq!(effective["value"]["value"]["display_unit"], "kΩ");
    assert_eq!(effective["origin"], "assigned");
    assert_eq!(effective["text"], "4.7 kΩ");
    assert_eq!(session.engine().project(), engine.project());

    let revision = session.engine().revision();
    let rejected = session.dispatch(request("10 µF", revision));
    assert_eq!(rejected["error"]["code"], "invalid_input", "{rejected}");
    assert_eq!(session.engine().revision(), revision);
    assert_eq!(session.engine().project(), engine.project());
    Ok(())
}

/// `instance.select_functions` sent as JSON returns the engine's resolution;
/// a function of another terminal is a typed error that changes nothing.
#[test]
fn select_functions_through_json_returns_the_engine_resolution() -> TestResult {
    let mut session = Session::new(Engine::demo()?);
    let mut engine = Engine::demo()?;
    let instance = r1(&engine);
    let functions: Vec<u32> = engine
        .project()
        .library
        .components
        .first()
        .ok_or("demo component")?
        .definition
        .terminals
        .iter()
        .filter_map(|t| t.functions())
        .filter_map(|f| f.functions.first().map(|f| f.id.0))
        .collect();
    let [first, second] = functions[..] else {
        return Err("two fixed functions".into());
    };
    let request = |function: u32, revision: u64| {
        json!({"command": "project.apply", "params": {
            "expected_revision": revision,
            "operation": {"editor": "Instance", "operation": {
                "command": "instance.select_functions",
                "params": {"instance": instance, "edits": [
                    {"terminal": 1, "function": function}
                ]}
            }}
        }})
    };
    let reply = session.dispatch(request(first, session.engine().revision()));
    assert_eq!(reply["ok"], true, "{reply}");
    let operation: Operation =
        serde_json::from_value(request(first, engine.revision())["params"]["operation"].clone())?;
    let outcome = engine.apply(engine.revision(), operation)?;
    assert_eq!(reply["result"]["outcome"], serde_json::to_value(&outcome)?);
    let active = &reply["result"]["outcome"]["resolution"]["active"][0];
    assert_eq!(active["function"], first);
    assert_eq!(active["origin"], "selected");
    assert_eq!(active["direction"], "passive");
    assert_eq!(session.engine().project(), engine.project());

    let revision = session.engine().revision();
    let rejected = session.dispatch(request(second, revision));
    assert_eq!(rejected["error"]["code"], "invalid_input", "{rejected}");
    assert_eq!(session.engine().revision(), revision);
    assert_eq!(session.engine().project(), engine.project());
    Ok(())
}

/// A synthetic parts project as a session, built through the public format.
fn parts_session() -> std::result::Result<Session, Box<dyn std::error::Error>> {
    let file = EditorFile {
        version: sparksmith_core::format::FILE_VERSION,
        project: sparksmith_core::catalog::synthetic::project(
            24,
            &sparksmith_core::NewBoard::fixture(),
        )?,
        drafts: Default::default(),
    };
    Ok(Session::new(Engine::from_file(file)?))
}

fn query(name: &str, params: Value) -> Value {
    json!({"command": "project.query", "params": {"query": name, "params": params}})
}

/// `library.search`, `library.facets` and `library.inspect` reach the engine
/// through JSON and agree with a direct query; the found revision places
/// through `project.apply`; a malformed query reports the term.
#[test]
fn library_search_through_json_matches_the_engine_and_places() -> TestResult {
    let mut session = parts_session()?;
    let reply = session.dispatch(query(
        "library.search",
        json!({"query": "res:4k7..22k pkg:0603"}),
    ));
    assert_eq!(reply["ok"], true, "{reply}");
    let direct = session.engine().query(Query::Search {
        query: "res:4k7..22k pkg:0603".into(),
        limit: None,
        include_drafts: false,
        filters: Vec::new(),
        natural_language: false,
    })?;
    assert_eq!(reply["result"], serde_json::to_value(&direct)?);
    let results = reply["result"]["result"]["results"]
        .as_array()
        .ok_or("no results")?
        .clone();
    let found: Vec<&str> = results
        .iter()
        .filter_map(|h| h["entry"]["name"].as_str())
        .collect();
    assert_eq!(found, ["EX-R0603-10K0-F", "EX-R0603-22K0-D"]);
    assert_eq!(
        reply["result"]["result"]["chips"][0],
        "Resistance 4.7 kΩ .. 22 kΩ"
    );

    let facets = session.dispatch(query("library.facets", json!({"query": "ex-c"})));
    assert_eq!(facets["ok"], true, "{facets}");
    let labels: Vec<&str> = facets["result"]["result"]["fields"]
        .as_array()
        .ok_or("no facets")?
        .iter()
        .filter_map(|f| f["label"].as_str())
        .collect();
    assert_eq!(labels, ["Capacitance", "Max voltage"]);

    let lineage = results[0]["entry"]["lineage"].as_u64().ok_or("lineage")?;
    let inspected = session.dispatch(query("library.inspect", json!({"lineage": lineage})));
    assert_eq!(inspected["ok"], true, "{inspected}");
    let report = inspected["result"]["result"].clone();
    assert_eq!(report["latest"], true);

    // Place the found revision through the one engine.
    let id = |value: &Value| value.as_u64().map(sparksmith_core::DefinitionId);
    let revision = results[0]["entry"]["revision"].as_u64().ok_or("revision")?;
    let place = Operation::Instance(InstanceCommand::Place(NewInstance {
        sheet: None,
        component: sparksmith_core::ComponentRef::new(
            sparksmith_core::DefinitionId(lineage),
            sparksmith_core::Revision(u32::try_from(revision)?),
        ),
        designator: None,
        properties: vec![],
        representation: Some(id(&report["symbols"][0]["symbol"]["id"]).ok_or("symbol")?),
        unit: Some(UnitId(1)),
        position: Some(pt([0.0, 0.0])),
        physical: Some(sparksmith_core::PhysicalChoice {
            binding: id(&report["implementations"][0]["binding"]["id"]).ok_or("binding")?,
            footprint: id(&report["implementations"][0]["footprints"][0]["footprint"]["id"])
                .ok_or("footprint")?,
        }),
    }));
    // Without a designator the request carries none and the core numbers
    // the resistor under its component's prefix.
    let request = apply(&place, session.engine().revision());
    assert!(
        request["params"]["operation"]["params"]
            .get("designator")
            .is_none()
    );
    let placed = session.dispatch(request);
    assert_eq!(placed["ok"], true, "{placed}");
    assert_eq!(placed["result"]["outcome"]["designator"], "R1");
    assert_eq!(
        placed["result"]["project"]["instances"][0]["designator"],
        "R1"
    );
    // Now used in the project, the part ranks first for a shared prefix.
    let again = session.dispatch(query(
        "library.search",
        json!({"query": "ex-r0603", "limit": 3}),
    ));
    let first = &again["result"]["result"]["results"][0]["entry"];
    assert_eq!(first["name"], "EX-R0603-10K0-F");
    assert_eq!(first["used"], 1);

    let revision = session.engine().revision();
    let bad = session.dispatch(query("library.search", json!({"query": "V>=10k"})));
    assert_eq!(bad["ok"], false);
    assert_eq!(bad["error"]["code"], "invalid_input");
    assert_eq!(
        bad["error"]["message"],
        "V>=10k: 10 k has no unit of voltage"
    );
    assert_eq!(
        session.engine().revision(),
        revision,
        "queries change nothing"
    );
    Ok(())
}

/// `layout.set_fabrication` sent as JSON changes the saved attributes, is
/// undoable, appears in the discovery schemas, and an unknown colour is a
/// malformed request that changes nothing.
#[test]
fn board_fabrication_through_json_is_undoable_and_discoverable() -> TestResult {
    let mut session = Session::new(Engine::demo()?);
    let request = |colour: &str, revision: u64| {
        json!({"command": "project.apply", "params": {
            "expected_revision": revision,
            "operation": {"editor": "Layout", "operation": {
                "command": "layout.set_fabrication",
                "params": {"mask_colour": colour, "mask_finish": "matte",
                    "pad_finish": "immersion_silver", "silkscreen_colour": "black"}
            }}
        }})
    };
    let revision = session.engine().revision();
    let reply = session.dispatch(request("black", revision));
    assert_eq!(reply["ok"], true, "{reply}");
    assert_eq!(
        reply["result"]["project"]["fabrication"],
        json!({"mask_colour": "black", "mask_finish": "matte",
            "pad_finish": "immersion_silver", "silkscreen_colour": "black"})
    );
    let rejected = session.dispatch(request("orange", revision + 1));
    assert_eq!(rejected["error"]["code"], "malformed_request", "{rejected}");
    assert_eq!(session.engine().revision(), revision + 1);
    let undo = session.dispatch(json!({"command": "project.undo", "params": {"expected_revision": session.engine().revision()}}));
    assert_eq!(undo["ok"], true);
    // The reply names the step by its title, as the desktop's toast does.
    let step = json!({"title": "Set fabrication settings", "area": "pcb"});
    assert_eq!(undo["result"]["step"], step, "{undo}");
    assert_eq!(
        session.engine().project().fabrication,
        sparksmith_core::Fabrication::default()
    );
    let redo = session.dispatch(json!({"command": "project.redo", "params": {"expected_revision": session.engine().revision()}}));
    assert_eq!(redo["result"]["step"], step, "{redo}");
    let compact = session.respond(
        crate::Caller::Operator,
        json!({"command": "project.undo", "params": {"expected_revision": session.engine().revision()}}),
    );
    assert_eq!(compact["result"]["step"], step, "{compact}");
    let schemas = schemas().to_string();
    assert!(schemas.contains("layout.set_fabrication"));
    assert!(schemas.contains("immersion_silver"));
    Ok(())
}

/// `symbol.orient_unit` sent as JSON turns and mirrors R1 in one undo step,
/// its pins (and so its wire ends) follow, and the generated schemas list
/// the command.
#[test]
fn orienting_a_unit_through_json_is_one_undo_step() -> TestResult {
    let mut session = Session::new(Engine::demo()?);
    let r1 = r1(session.engine());
    let occurrence = session
        .engine()
        .project()
        .occurrences_of(r1)
        .next()
        .map(|o| o.id)
        .ok_or("occurrence")?;
    let before = session.engine().project().clone();
    let revision = session.engine().revision();
    let reply = session.dispatch(json!({"command": "project.apply", "params": {
        "expected_revision": revision,
        "operation": {"editor": "Schematic", "operation": {
            "command": "symbol.orient_unit",
            "params": {"occurrence": occurrence, "rotation": "r90", "mirror": true}
        }}
    }}));
    assert_eq!(reply["ok"], true, "{reply}");
    let stored = reply["result"]["project"]["occurrences"]
        .as_array()
        .and_then(|all| all.iter().find(|o| o["id"] == occurrence))
        .ok_or("occurrence in reply")?;
    assert_eq!(stored["rotation"], "r90");
    assert_eq!(stored["mirror"], true);
    // R1 at (−12, 0): local pin 1 (−5, 0) mirrors to itself, then turns.
    let pin = sparksmith_core::schematic::pin_position(
        session.engine().project(),
        sparksmith_core::Endpoint {
            instance: r1,
            terminal: sparksmith_core::TerminalId(1),
        },
    );
    assert_eq!(pin, Some([-12.0, -5.0]));
    let bad = session.dispatch(json!({"command": "project.apply", "params": {
        "expected_revision": revision + 1,
        "operation": {"editor": "Schematic", "operation": {
            "command": "symbol.orient_unit",
            "params": {"occurrence": occurrence, "rotation": "r45", "mirror": false}
        }}
    }}));
    assert_eq!(bad["error"]["code"], "malformed_request", "{bad}");
    assert_eq!(
        session.dispatch(json!({"command": "project.undo", "params": {"expected_revision": session.engine().revision()}}))["ok"],
        true
    );
    assert_eq!(session.engine().project(), &before);
    assert!(schemas().to_string().contains("symbol.orient_unit"));
    Ok(())
}

/// `library.edit_footprint`, `library.footprint_preview` and
/// `library.assign_terminals` reach the core through JSON with the host's
/// `SketchEvaluator`; a failed edit changes nothing; undo restores.
#[test]
fn parametric_footprint_through_json_is_atomic_and_undoable() -> TestResult {
    use sparksmith_core::library::{
        Definition, DefinitionMeta, FootprintDefinition, PackageDefinition, PackageTerminal,
    };
    use sparksmith_core::{DefinitionId, LibraryCommand, PackageRef, PackageTerminalId, Revision};
    let mut session = Session::default();
    let meta = |name: &str| DefinitionMeta {
        name: name.into(),
        description: String::new(),
        provenance: "original test fixture".into(),
    };
    let package = Definition::Package(PackageDefinition {
        next_local: 3,
        terminals: (1..=2)
            .map(|n| PackageTerminal {
                id: PackageTerminalId(n),
                designation: n.to_string(),
            })
            .collect(),
        envelope_nm: [2.0, 1.2, 0.5]
            .map(|mm| sparksmith_core::units::Nm::from_mm_f64_rounded(mm).unwrap_or_default()),
        ..PackageDefinition::default()
    });
    let created = |reply: &Value| -> std::result::Result<u64, Box<dyn std::error::Error>> {
        reply["result"]["outcome"]["id"]
            .as_u64()
            .ok_or_else(|| format!("no draft id in {reply}").into())
    };
    let new_draft = |definition, name: &str| {
        Operation::Library(LibraryCommand::NewDraft {
            meta: meta(name),
            definition,
        })
    };
    let reply = session.dispatch(apply(
        &new_draft(package, "chip"),
        session.engine().revision(),
    ));
    let package_id = DefinitionId(created(&reply)?);
    let footprint = Definition::Footprint(FootprintDefinition {
        package: PackageRef::new(package_id, Revision::FIRST),
        next_local: 1,
        ..FootprintDefinition::default()
    });
    let reply = session.dispatch(apply(
        &new_draft(footprint, "chip-fp"),
        session.engine().revision(),
    ));
    let draft = created(&reply)?;
    let pad = |x: f64, number: &str| {
        json!({"add_pad": {"template": "rect", "at": [x, 0.0], "params": {
            "width": "w", "height": "0.8 mm", "radius_ratio": null, "kind": "smd",
            "side": "top", "terminal": null, "number": number}}})
    };
    let edit = |edits: Value, revision: u64| {
        json!({"command": "project.apply", "params": {"expected_revision": revision,
            "operation": {"editor": "Library", "operation": {
                "command": "library.edit_footprint",
                "params": {"draft": draft, "edits": edits}}}}})
    };
    let revision = session.engine().revision();
    let reply = session.dispatch(edit(
        json!([{"set_parameter": {"name": "w", "expr": "0.6 mm", "unit": "mm"}},
               pad(-0.75, "1"), pad(0.75, "2")]),
        revision,
    ));
    assert_eq!(reply["ok"], true, "{reply}");
    let report = &reply["result"]["outcome"]["report"];
    assert_eq!(report["pads"].as_array().map(Vec::len), Some(2));
    let revision = session.engine().revision();

    let bad = session.dispatch(edit(
        json!([{"set_parameter": {"name": "w", "expr": "-1 mm", "unit": "mm"}}]),
        revision,
    ));
    assert_eq!(bad["ok"], false, "{bad}");
    assert_eq!(
        session.engine().revision(),
        revision,
        "a refused edit changes nothing"
    );

    let preview = session.dispatch(query(
        "library.footprint_preview",
        json!({"draft": draft, "edits": [{"set_parameter": {"name": "w", "expr": "1 mm", "unit": "mm"}}]}),
    ));
    assert_eq!(preview["ok"], true, "{preview}");
    assert_eq!(preview["result"]["result"]["committable"], true);
    assert_eq!(session.engine().revision(), revision);

    let assign = |confirm: bool, revision: u64| {
        json!({"command": "project.apply", "params": {"expected_revision": revision,
            "operation": {"editor": "Library", "operation": {
                "command": "library.assign_terminals",
                "params": {"draft": draft, "rule": "by_package_designation", "confirm": confirm}}}}})
    };
    let shown = session.dispatch(assign(false, revision));
    assert_eq!(shown["result"]["outcome"]["applied"], false, "{shown}");
    assert_eq!(
        shown["result"]["outcome"]["changes"]
            .as_array()
            .map(Vec::len),
        Some(2)
    );
    assert_eq!(
        session.engine().revision(),
        revision,
        "a preview takes no revision"
    );
    let done = session.dispatch(assign(true, revision));
    assert_eq!(done["result"]["outcome"]["applied"], true, "{done}");

    let publish = session.dispatch(apply(
        &Operation::Library(LibraryCommand::Publish {
            drafts: vec![package_id, DefinitionId(draft)],
            close: false,
        }),
        session.engine().revision(),
    ));
    assert_eq!(
        publish["ok"], true,
        "the fresh footprint publishes: {publish}"
    );

    for _ in 0..2 {
        session.dispatch(json!({"command": "project.undo", "params": {"expected_revision": session.engine().revision()}}));
    }
    let drafts = session.engine().drafts();
    let Some(Definition::Footprint(f)) = drafts.get(DefinitionId(draft)).map(|d| &d.definition)
    else {
        return Err("the footprint draft is back after undo".into());
    };
    assert!(f.pads.iter().all(|p| p.terminal.is_none()));
    Ok(())
}

/// `layout.track_set` reaches the core through JSON: a track's width
/// changes by ID in one undo step.
#[test]
fn track_set_through_json_is_one_undo_step() -> TestResult {
    use sparksmith_core::layout::{LayoutCommand, RouteRequest};
    // A routed track on the demo board, then its width by ID.
    let mut session = Session::new(Engine::demo()?);
    let r2 = session
        .engine()
        .project()
        .instance_by_designator("R2")
        .map_or(0, |i| i.id);
    let mut ops = vec![Operation::Layout(LayoutCommand::Sync)];
    for (instance, x) in [(r1(session.engine()), 10.0), (r2, 25.0)] {
        ops.push(Operation::Layout(LayoutCommand::MoveParts {
            moves: vec![sparksmith_core::layout::arrange::PartMove {
                instance,
                position: [x, 10.0],
                rotation_deg: 0.0,
                layer: sparksmith_core::Layer::Top,
            }],
            copper: None,
        }));
    }
    ops.push(Operation::Layout(LayoutCommand::Route {
        request: RouteRequest {
            net: 2,
            start: [11.2, 10.0],
            end: [23.8, 10.0],
            width: 0.3,
            layer: sparksmith_core::Layer::Top.into(),
        },
    }));
    for op in &ops {
        let reply = session.dispatch(apply(op, session.engine().revision()));
        assert_eq!(reply["ok"], true, "{reply}");
    }
    let before = session.engine().project().clone();
    let id = before.tracks.first().map_or(0, |t| t.id);
    let set = |width: f64, revision: u64| {
        json!({"command": "project.apply", "params": {"expected_revision": revision,
            "operation": {"editor": "Layout", "operation": {
                "command": "layout.track_set", "params": {"id": id, "width": width}}}}})
    };
    let revision = session.engine().revision();
    let wide = session.dispatch(set(9.0, revision));
    assert_eq!(wide["ok"], false, "{wide}");
    assert_eq!(session.engine().project(), &before);
    let reply = session.dispatch(set(0.5, revision));
    assert_eq!(reply["ok"], true, "{reply}");
    assert_eq!(reply["result"]["project"]["tracks"][0]["width_nm"], 500_000);
    session.dispatch(json!({"command": "project.undo", "params": {"expected_revision": session.engine().revision()}}));
    assert_eq!(session.engine().project(), &before);
    assert!(schemas().to_string().contains("layout.track_set"));
    Ok(())
}

#[test]
fn set_marking_refuses_a_missing_draft_and_changes_nothing() -> TestResult {
    let mut session = Session::new(Engine::demo()?);
    let before = session.engine().revision();
    let reply = session.dispatch(json!({"command": "library.set_marking", "params": {
        "expected_revision": before, "draft": 9999,
        "marking": {"items": [{"item": "text", "template": "X"}]}}}));
    assert_eq!(reply["ok"], false, "{reply}");
    assert_eq!(session.engine().revision(), before);
    Ok(())
}

#[test]
fn schematic_export_pdf_writes_a_pdf_without_changing_the_document() -> TestResult {
    let mut session = Session::new(Engine::demo()?);
    let before = session.engine().revision();
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("schematic.pdf");
    let reply = session.dispatch(json!({"command": "schematic.export_pdf", "params": {
        "path": path.to_string_lossy()}}));
    assert_eq!(reply["ok"], true, "{reply}");
    assert_eq!(reply["result"]["pages"], 1, "{reply}");
    assert!(std::fs::read(&path)?.starts_with(b"%PDF-"));
    assert_eq!(session.engine().revision(), before);
    let other = dir.path().join("other.pdf");
    let refused = session.dispatch(json!({"command": "schematic.export_pdf", "params": {
        "path": other.to_string_lossy(), "sheets": [77]}}));
    assert_eq!(refused["ok"], false, "{refused}");
    assert!(!other.exists());
    Ok(())
}

/// Undo, redo, new and open prepared before someone else's newer edit are
/// refused with nothing changed: an agent's undo never takes back the
/// person's edit, and its open or new never discards it.
#[test]
fn history_and_replacing_requests_at_a_stale_revision_change_nothing() -> TestResult {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("other.sparksmith").display().to_string();
    let mut session = Session::new(Engine::demo()?);
    let saved = session.dispatch(json!({"command": "project.save", "params": {"path": path}}));
    assert_eq!(saved["ok"], true, "{saved}");
    let agent = session.engine().revision();
    assert_eq!(session.dispatch(edit(&session, "R10", agent))["ok"], true);
    let agent_saw = session.engine().revision();
    assert_eq!(
        session.dispatch(edit(&session, "R11", agent_saw))["ok"],
        true
    );
    let before = session.engine().document().clone();
    let revision = session.engine().revision();
    for (command, params) in [
        ("project.undo", json!({"expected_revision": agent_saw})),
        ("project.redo", json!({"expected_revision": agent_saw})),
        ("project.new", json!({"expected_revision": agent_saw})),
        (
            "project.open",
            json!({"expected_revision": agent_saw, "path": path}),
        ),
    ] {
        let reply = session.dispatch(json!({"command": command, "params": params}));
        assert_eq!(
            reply["error"]["code"], "stale_revision",
            "{command}: {reply}"
        );
        assert_eq!(reply["error"]["actual_revision"], revision, "{command}");
        assert_eq!(session.engine().document(), &before, "{command}");
        assert_eq!(session.engine().revision(), revision, "{command}");
        assert!(session.engine().can_undo() && !session.engine().can_redo());
    }
    let missing = session.dispatch(json!({"command": "project.undo", "params": {}}));
    assert_eq!(missing["error"]["code"], "malformed_request");
    let undone = session
        .dispatch(json!({"command": "project.undo", "params": {"expected_revision": revision}}));
    assert_eq!(undone["ok"], true, "{undone}");
    assert_eq!(
        session.engine().project().instances[0].designator,
        "R10",
        "only the latest edit is undone"
    );
    Ok(())
}

/// Every request that can change the document requires the revision it
/// expects: all but reads, the window's show entries and the requests that
/// only write files or the user's library settings, named here.
#[test]
fn every_document_changing_request_requires_an_expected_revision() {
    let no_document_change = [
        "project.save",
        "project.export_native",
        "project.export_fabrication",
        "project.export_variants_archive",
        "library.source.add",
        "library.source.create",
        "library.source.personal",
        "library.source.remove",
        "library.source.enable",
        "library.favourite",
        "library.sign_out",
        "library.set_part_visibility",
        "library.withdraw_part",
        "firmware.export",
        "library.inspect_model_file",
        "schematic.export_pdf",
        "assembly.mate",
        "assembly.connect",
        "assembly.bridge_net",
    ];
    let optional_for_dry_run = ["library.author_part_file"];
    for info in Request::catalog() {
        let required = info.params["required"]
            .as_array()
            .is_some_and(|names| names.iter().any(|n| n == "expected_revision"));
        let changes = !matches!(info.class, Class::Read | Class::Show)
            && !no_document_change.contains(&info.id);
        if optional_for_dry_run.contains(&info.id) {
            assert!(
                info.params["properties"].get("expected_revision").is_some()
                    && info.params["properties"].get("dry_run").is_some(),
                "{} must declare both expected_revision and dry_run",
                info.id
            );
            continue;
        }
        assert_eq!(required, changes, "{}", info.id);
    }
}

/// S2b: two sessions in one process, each on an engine handed its own
/// standards, answer the same request each by its own; one with no
/// context refuses rather than borrowing another's.
#[test]
fn sessions_answer_with_their_own_context() -> TestResult {
    use sparksmith_core::library::standards::Context;
    let session = |context: Option<std::sync::Arc<Context>>| {
        let mut engine = Engine::default();
        match context {
            Some(context) => engine.set_context(context),
            None => engine.clear_context(),
        }
        Ok::<_, Box<dyn std::error::Error>>(Session::new(engine))
    };
    let ask = |session: &mut Session| {
        session.execute(serde_json::from_value(json!({
            "command": "project.query",
            "params": {"query": "library.standard_fields", "params": {}},
        }))?)
    };
    let mut shipped = session(Some(Context::fixture()?))?;
    let mut none = session(None)?;
    assert!(ask(&mut shipped).is_ok());
    assert!(ask(&mut none).is_err(), "no context, no standards");
    Ok(())
}

#[test]
fn describe_exposes_the_wire_reply_for_a_query() -> TestResult {
    let mut session = Session::new(Engine::demo()?);
    let description = session.dispatch(json!({
        "command": "project.schema", "params": {"name": "project.issues", "detail":"full"}
    }));
    let reply = session.dispatch(json!({
        "command": "project.query", "params": {"query": "project.issues", "params": {"scope": {"kind": "all"}}}
    }));
    assert_eq!(reply["ok"], true, "{reply}");
    let contract = &description["result"]["matches"][0]["reply"];
    assert_eq!(
        contract["properties"]["report"]["const"],
        reply["result"]["report"]
    );
    assert!(contract["properties"]["result"].is_object(), "{contract}");
    Ok(())
}

#[test]
fn every_registered_entry_has_a_concrete_reply_contract() -> TestResult {
    for entry in discovery::entries() {
        let schema = entry.reply_schema();
        assert_ne!(
            schema["properties"]["outcome"],
            Value::Bool(false),
            "{} declares an unknown outcome tag",
            entry.name
        );
        assert!(
            schema["properties"].is_object()
                || schema["oneOf"].is_array()
                || schema["anyOf"].is_array(),
            "{} {} has no result shape",
            entry.kind,
            entry.name
        );
    }
    let via = discovery::result_schema("layout.add_via").ok_or("missing add-via contract")?;
    let layer_change = discovery::result_schema("layout.route_layer_change")
        .ok_or("missing layer-change contract")?;
    assert!(std::ptr::eq(via, layer_change));
    assert_eq!(
        via["properties"]["outcome"]["properties"]["outcome"]["const"],
        "via_added"
    );
    let rename = discovery::result_schema("project.rename").ok_or("missing rename contract")?;
    assert_eq!(
        rename["properties"]["outcome"]["properties"]["outcome"]["const"],
        "none"
    );
    Ok(())
}

#[test]
fn describes_a_paged_reply_definition_from_its_own_schema() -> TestResult {
    let describe = |def| {
        discovery::schema_reply(SchemaParams {
            name: Some("project.apply".into()),
            def,
            detail: SchemaDetail::Full,
        })
    };
    let response = describe(None)?;
    let visible = &response["matches"][0]["reply"];
    let deferred = visible["more_defs"]
        .as_array()
        .and_then(|defs| defs.first())
        .and_then(Value::as_str)
        .ok_or("the full mutation contract needs more than one page")?;
    let page = describe(Some(deferred.to_owned()))?;
    let key = deferred
        .strip_prefix("reply:")
        .ok_or("missing reply definition prefix")?;
    let full = discovery::result_schema("project.apply").ok_or("missing apply contract")?;
    assert_eq!(page["schema"], full["$defs"][key]);
    Ok(())
}

#[test]
fn raw_input_view_uses_a_resolvable_reply_reference() -> TestResult {
    let mut session = Session::default();
    let name = "library.publish";
    let mut describe =
        |params| session.dispatch(json!({"command":"project.schema","params":params}));
    let input = describe(json!({"name":name}));
    let input = &input["result"]["matches"][0];
    let reference = input["reply"]["$ref"]
        .as_str()
        .ok_or("no reply reference")?;
    let full = describe(input["full"].clone());
    let page = describe(json!({"name":name,"def":reference}));
    assert_eq!(page["ok"], true, "{page}");
    assert_eq!(
        page["result"]["schema"],
        full["result"]["matches"][0]["reply"]
    );
    let wrong = describe(json!({"name":"project.undo","def":reference}));
    assert_eq!(wrong["ok"], false);
    let contract = discovery::result_schema("project.schema").ok_or("discovery schema")?;
    assert!(
        jsonschema::draft202012::new(contract)?.is_valid(&json!({"name":name,"matches":[input]}))
    );
    Ok(())
}

#[test]
fn input_definitions_can_be_read_from_their_advertised_pages() -> TestResult {
    let read = |def| {
        discovery::schema_reply(SchemaParams {
            name: Some("project.apply".into()),
            def,
            ..SchemaParams::default()
        })
    };
    let response = read(None)?;
    let page = &response["matches"][0];
    let names = page["more_defs"]
        .as_array()
        .ok_or("project.apply input exceeds one page")?;
    let entry = discovery::entries()
        .iter()
        .find(|entry| entry.name == "project.apply")
        .ok_or("missing project.apply")?;
    for key in names {
        let key = key.as_str().ok_or("non-string page key")?;
        let def = read(Some(key.to_owned()))?;
        assert_eq!(def["schema"], entry.root["$defs"][key], "{key}");
    }
    Ok(())
}

/// `assist.pinout_edit`'s `defaults` set and clear a row's default
/// function by label; a row that is not in the document, or a default that
/// is not one of the row's functions, refuses the whole edit and leaves
/// the working document as it was (part design P3: the engine holds a
/// default to the pin's own functions).
#[test]
fn pinout_defaults_are_set_by_label_and_refused_off_the_row() {
    let mut session = Session::default();
    let edit = |session: &mut Session, params: Value| {
        session.dispatch(json!({"command": "assist.pinout_edit", "params": params}))
    };
    let made = edit(
        &mut session,
        json!({"doc": {"new": true}, "pins": {"upsert": [
            {"row": "r5", "name": "IO5", "functions": [{"label": "gpio5"}, {"label": "spi_sck"}]},
            {"row": "r6", "name": "IO6", "functions": [{"label": "gpio6"}]}]}}),
    );
    assert_eq!(made["ok"], true, "{made}");
    let handle = made["result"]["handle"].clone();
    let set = edit(
        &mut session,
        json!({"doc": {"handle": handle}, "pins": {"defaults": [{"row": "r5", "default": "spi_sck"}]}}),
    );
    assert_eq!(set["result"]["changed"]["defaults set"], 1, "{set}");
    // The same default again changes nothing: it is stored.
    let again = edit(
        &mut session,
        json!({"doc": {"handle": handle}, "pins": {"defaults": [{"row": "r5", "default": "spi_sck"}]}}),
    );
    assert_eq!(again["ok"], true, "{again}");
    assert!(
        again["result"]["changed"].get("defaults set").is_none(),
        "{again}"
    );
    let before = edit(&mut session, json!({"doc": {"handle": handle}}));
    // A row the document does not have.
    let unknown = edit(
        &mut session,
        json!({"doc": {"handle": handle}, "pins": {"defaults": [
            {"row": "r6", "default": "gpio6"}, {"row": "r9", "default": "gpio9"}]}}),
    );
    assert_eq!(unknown["error"]["code"], "assist.pinout_edit", "{unknown}");
    assert!(
        unknown.to_string().contains("no row r9 in the document"),
        "{unknown}"
    );
    // A default that is not one of the row's functions, naming them.
    let foreign = edit(
        &mut session,
        json!({"doc": {"handle": handle}, "pins": {"defaults": [{"row": "r5", "default": "uart_tx"}]}}),
    );
    assert_eq!(foreign["error"]["code"], "assist.pinout_edit", "{foreign}");
    assert!(
        foreign
            .to_string()
            .contains("uart_tx is not a function of row r5; its functions are gpio5, spi_sck"),
        "{foreign}"
    );
    // Both refusals left the document as it was: r6 has no default yet,
    // so setting it now is a change, and r5 still holds spi_sck.
    let after = edit(&mut session, json!({"doc": {"handle": handle}}));
    assert_eq!(after["result"]["document"], before["result"]["document"]);
    let r6 = edit(
        &mut session,
        json!({"doc": {"handle": handle}, "pins": {"defaults": [{"row": "r6", "default": "gpio6"}]}}),
    );
    assert_eq!(r6["result"]["changed"]["defaults set"], 1, "{r6}");
    let kept = edit(
        &mut session,
        json!({"doc": {"handle": handle}, "pins": {"defaults": [{"row": "r5", "default": "spi_sck"}]}}),
    );
    assert!(
        kept["result"]["changed"].get("defaults set").is_none(),
        "{kept}"
    );
    // Without `default` the row has none again.
    let cleared = edit(
        &mut session,
        json!({"doc": {"handle": handle}, "pins": {"defaults": [{"row": "r5"}]}}),
    );
    assert_eq!(cleared["result"]["changed"]["defaults set"], 1, "{cleared}");
}

/// `assist.pinout_edit`'s `functions` add a function to a row already in
/// the document (part design P3: a pin tied off in one mode takes the
/// tied state as a second function), which a default in the same edit may
/// name; `remove_functions` take one out again, before any are added. A
/// row that is not there, a label the row has already (or, to remove, does
/// not have), a function without a label, a row at the core's bound of
/// functions, or taking out the row's default refuses the whole edit and
/// leaves the working document as it was.
#[test]
fn pinout_functions_are_added_and_taken_out_and_refused_past_the_row() {
    let mut session = Session::default();
    let edit = |session: &mut Session, params: Value| {
        session.dispatch(json!({"command": "assist.pinout_edit", "params": params}))
    };
    let most = sparksmith_core::functions::MAX_FUNCTIONS;
    let full: Vec<Value> = (0..most)
        .map(|n| json!({"label": format!("f{n}")}))
        .collect();
    let made = edit(
        &mut session,
        json!({"doc": {"new": true}, "pins": {"upsert": [
            {"row": "r1", "name": "IO0", "functions": [{"label": "IO0"}]},
            {"row": "r2", "name": "IO2", "functions": full}]}}),
    );
    assert_eq!(made["ok"], true, "{made}");
    let handle = made["result"]["handle"].clone();
    let tied = json!({"label": "low", "direction": "input", "signal": "digital"});
    let added = edit(
        &mut session,
        json!({"doc": {"handle": handle}, "pins": {
            "add_functions": [
                {"row": "r1", "function": tied}, {"row": "r1", "function": {"label": "high"}}],
            "defaults": [{"row": "r1", "default": "low"}]}}),
    );
    assert_eq!(added["ok"], true, "{added}");
    assert_eq!(added["result"]["changed"]["functions added"], 2, "{added}");
    assert_eq!(added["result"]["changed"]["defaults set"], 1, "{added}");
    let before = edit(&mut session, json!({"doc": {"handle": handle}}));
    let refused = |session: &mut Session, pins_patch: Value, says: &str| {
        let reply = edit(
            session,
            json!({"doc": {"handle": handle.clone()}, "pins": pins_patch}),
        );
        assert_eq!(reply["error"]["code"], "assist.pinout_edit", "{reply}");
        assert!(reply.to_string().contains(says), "{says}: {reply}");
    };
    // A row the document does not have, after one that would be added.
    refused(
        &mut session,
        json!({"add_functions": [{"row": "r1", "function": {"label": "mid"}},
                             {"row": "r9", "function": {"label": "low"}}]}),
        "no row r9 in the document",
    );
    refused(
        &mut session,
        json!({"add_functions": [{"row": "r1", "function": {"label": "low"}}]}),
        "row r1 has the function low already",
    );
    refused(
        &mut session,
        json!({"add_functions": [{"row": "r1", "function": {"direction": "input"}}]}),
        "the function added to row r1 needs a text label",
    );
    refused(
        &mut session,
        json!({"add_functions": [{"row": "r2", "function": {"label": "low"}}]}),
        &format!("row r2 lists {most} functions, the most a row may list"),
    );
    // Taking out: a row that is not there, a label it does not have, and
    // its default, each after a removal that would hold.
    refused(
        &mut session,
        json!({"remove_functions": [{"row": "r1", "label": "high"}, {"row": "r9", "label": "low"}]}),
        "no row r9 in the document",
    );
    refused(
        &mut session,
        json!({"remove_functions": [{"row": "r1", "label": "high"}, {"row": "r1", "label": "mid"}]}),
        "row r1 has no function mid",
    );
    refused(
        &mut session,
        json!({"remove_functions": [{"row": "r1", "label": "high"}, {"row": "r1", "label": "low"}]}),
        "low is the default of row r1; set another default first",
    );
    // Every refusal left the document as it was: mid is not on r1 and high
    // still is, so adding the one and taking out the other are changes,
    // and a full row has room once one of its functions is out.
    let after = edit(&mut session, json!({"doc": {"handle": handle}}));
    assert_eq!(after["result"]["document"], before["result"]["document"]);
    let changed = edit(
        &mut session,
        json!({"doc": {"handle": handle}, "pins": {
               "remove_functions": [{"row": "r1", "label": "high"}, {"row": "r2", "label": "f0"}],
               "add_functions": [{"row": "r1", "function": {"label": "mid"}},
                             {"row": "r2", "function": {"label": "low"}}]}}),
    );
    assert_eq!(
        changed["result"]["changed"]["functions removed"], 2,
        "{changed}"
    );
    assert_eq!(
        changed["result"]["changed"]["functions added"], 2,
        "{changed}"
    );
    let gone = edit(
        &mut session,
        json!({"doc": {"handle": handle}, "pins": {"defaults": [{"row": "r1", "default": "high"}]}}),
    );
    assert!(
        gone.to_string()
            .contains("high is not a function of row r1; its functions are IO0, low, mid"),
        "{gone}"
    );
}

/// `assist.pinout_rows` gives a run of the working document's rows in its
/// order, each with its key, name, function labels and default, and the
/// document's row count: a caller reading a long pin table keeps only the
/// rows in hand. A run past the end is short; from 0, no count or more
/// than 40 rows a call are refused.
#[test]
fn pinout_rows_give_a_run_of_the_working_document_in_order() {
    let mut session = Session::default();
    let call = |session: &mut Session, command: &str, params: Value| {
        session.dispatch(json!({"command": command, "params": params}))
    };
    let made = call(
        &mut session,
        "assist.pinout_edit",
        json!({"doc": {"new": true}, "pins": {"upsert": [
            {"row": "r1", "name": "IN", "functions": [{"label": "IN"}]},
            {"row": "r5", "name": "IO5", "functions": [{"label": "gpio5"}, {"label": "spi_sck"}],
             "default": "spi_sck"},
            {"row": "r6", "name": "IO6", "functions": [{"label": "gpio6"}, {"label": "uart_tx"}]}]}}),
    );
    assert_eq!(made["ok"], true, "{made}");
    let handle = made["result"]["handle"].clone();
    let read = call(
        &mut session,
        "assist.pinout_rows",
        json!({"handle": handle, "from": 2, "count": 5}),
    );
    assert_eq!(read["ok"], true, "{read}");
    assert_eq!(read["result"]["total"], 3, "{read}");
    assert_eq!(
        read["result"]["rows"],
        json!([
            {"at": 2, "row": "r5", "name": "IO5", "functions": ["gpio5", "spi_sck"],
             "default": "spi_sck"},
            {"at": 3, "row": "r6", "name": "IO6", "functions": ["gpio6", "uart_tx"]}
        ])
    );
    for (from, count) in [(0, 1), (1, 0), (1, 41)] {
        let refused = call(
            &mut session,
            "assist.pinout_rows",
            json!({"handle": handle, "from": from, "count": count}),
        );
        assert_eq!(refused["error"]["code"], "assist.pinout_rows", "{refused}");
    }
}

/// A pin row printed with many numbers (a module's GND on 32 pads) stays
/// one row of the working document, its numbers each a pad.
#[test]
fn a_row_printed_with_many_numbers_is_one_row_on_each() -> TestResult {
    let mut session = Session::fixture(Engine::default());
    let reply = session.dispatch(json!({"command": "assist.pinout_edit", "params": {
        "doc": {"new": true},
        "header": {"variants": [{"name": "MODULE", "terminal_count": 99}]},
        "pins": {"upsert": [{"row": "r1", "name": "GND", "number": {"MODULE": "1, 2, 26, 47, 48, 72~90, 92~99"},
            "class": "electrical", "functions": [{"label": "GND"}]}]}}}));
    assert_eq!(reply["ok"], true, "{reply}");
    let summary = &reply["result"]["document"];
    assert_eq!(summary["pins"], 1, "{reply}");
    assert_eq!(summary["variants"]["MODULE"]["numbered"], 32, "{reply}");
    let bad = session.dispatch(json!({"command": "assist.pinout_edit", "params": {
        "doc": {"handle": reply["result"]["handle"].clone()},
        "pins": {"upsert": [{"row": "r2", "name": "VDD", "number": {"MODULE": "3, 90~72"}}]}}}));
    assert_eq!(bad["ok"], false, "{bad}");
    assert!(bad.to_string().contains("90~72"), "{bad}");
    Ok(())
}

/// A row given again under another name is not replaced silently: the
/// edit's reply names it, for the caller to settle; given again under
/// its own name, it is not named.
#[test]
fn a_row_replaced_under_another_name_is_named() -> TestResult {
    let mut session = Session::fixture(Engine::default());
    let pin = |name: &str| {
        json!({"row": "r26", "name": name, "number": {"MODULE": "26"},
        "class": "electrical", "functions": [{"label": name}]})
    };
    let first = session.dispatch(json!({"command": "assist.pinout_edit", "params": {
        "doc": {"new": true},
        "header": {"variants": [{"name": "MODULE", "terminal_count": 99}]},
        "pins": {"upsert": [pin("IO26")]}}}));
    assert_eq!(first["ok"], true, "{first}");
    let handle = first["result"]["handle"].clone();
    let same = session.dispatch(json!({"command": "assist.pinout_edit", "params": {
        "doc": {"handle": handle.clone()}, "pins": {"upsert": [pin("IO26")]}}}));
    assert!(same["result"]["renamed"].is_null(), "{same}");
    let other = session.dispatch(json!({"command": "assist.pinout_edit", "params": {
        "doc": {"handle": handle}, "pins": {"upsert": [pin("GND")]}}}));
    assert_eq!(
        other["result"]["renamed"],
        json!(["r26: IO26, now GND"]),
        "{other}"
    );
    Ok(())
}
