//! End-to-end Floorplan Slice P2 acceptance tests through `Session` and
//! `sparksmith_io` container round-trip (`plan.get`, `plan.diff`, `plan.*`).
use super::*;
use crate::gate::Caller;
use serde_json::json;
use sparksmith_core::Engine;

type Fallible<T> = std::result::Result<T, Box<dyn std::error::Error>>;

fn apply_op(session: &mut Session, op: &str, params: Value) -> Fallible<Value> {
    let rev = session.engine().revision();
    let reply = session.respond(
        Caller::Operator,
        json!({
            "command": "project.apply",
            "params": {
                "expected_revision": rev,
                "operation": {
                    "editor": "Plan",
                    "operation": {
                        "command": op,
                        "params": params
                    }
                }
            }
        }),
    );
    assert_eq!(reply["ok"], true, "{op} failed: {reply}");
    Ok(reply)
}

#[test]
fn plan_get_full_compact_diff_and_container_roundtrip() -> Fallible<()> {
    let mut session = Session::fixture(Engine::demo()?);
    let net_id = session.engine().project().nets[0].id;
    let inst_a = session.engine().project().instances[0].id;
    let rev0 = session.engine().revision();

    // Empty floorplan compact form.
    let empty = session.respond(
        Caller::Operator,
        json!({"command": "plan.get", "params": {"encoding": "compact"}}),
    );
    assert_eq!(empty["ok"], true, "{empty}");
    assert_eq!(empty["result"]["compact"], "floorplan: empty");

    // Add two adjacent areas on Top.
    apply_op(
        &mut session,
        "plan.area_add",
        json!({
            "layer": "Top",
            "name": "Power",
            "points": [[0.0, 0.0], [30.0, 0.0], [30.0, 40.0], [0.0, 40.0]],
            "uses": ["parts", "pour"],
            "function": "power",
            "pour_net": net_id,
            "purpose": "Power converter"
        }),
    )?;
    apply_op(
        &mut session,
        "plan.area_add",
        json!({
            "layer": "Top",
            "name": "Digital",
            "points": [[30.0, 0.0], [60.0, 0.0], [60.0, 40.0], [30.0, 40.0]],
            "uses": ["parts", "routing"],
            "function": "digital",
            "purpose": "MCU and logic"
        }),
    )?;
    let rev_areas = session.engine().revision();

    // Inspect via plan.get (full) and locate the shared edge.
    let full = session.respond(
        Caller::Operator,
        json!({"command": "plan.get", "params": {"encoding": "full", "layers": ["Top"]}}),
    );
    assert_eq!(full["ok"], true, "{full}");
    let top = &full["result"]["layers"][0];
    let areas = top["areas"].as_array().ok_or("areas array")?;
    let edges = top["edges"].as_array().ok_or("edges array")?;
    assert_eq!(areas.len(), 2);
    assert_eq!(edges.len(), 7);
    let shared_edge = edges
        .iter()
        .find(|e| e["areas"].as_array().is_some_and(|a| a.len() == 2))
        .ok_or("shared edge listing both adjacent areas")?["id"]
        .as_u64()
        .ok_or("shared edge id")?;

    // Reshape shared edge, add a fast-lane corridor, power rail, and placement intent.
    apply_op(
        &mut session,
        "plan.edge_reshape",
        json!({
            "layer": "Top",
            "edge": shared_edge,
            "bends": [[26.0, 15.0], [34.0, 25.0]]
        }),
    )?;
    apply_op(
        &mut session,
        "plan.edge_lock",
        json!({
            "layer": "Top",
            "edges": [shared_edge],
            "locked": true
        }),
    )?;
    apply_op(
        &mut session,
        "plan.corridor_add",
        json!({
            "layer": "Top",
            "name": "USB_HS",
            "net_groups": [{"kind": "net", "net": net_id}],
            "spine": [[10.0, 20.0], [50.0, 20.0]],
            "width": "1.5mm",
            "reference_layer": "Bottom",
            "crossing": "forbid",
            "fast_lane": true
        }),
    )?;
    apply_op(
        &mut session,
        "plan.power_set",
        json!({
            "net": net_id,
            "plan": {
                "source_instance": inst_a,
                "voltage_mv": 5000
            }
        }),
    )?;
    apply_op(
        &mut session,
        "plan.intent_set",
        json!({
            "mode": "replace",
            "intents": [{
                "kind": "edge",
                "instance": inst_a,
                "edge": "left",
                "along_ppm": 500000,
                "fixed": true
            }]
        }),
    )?;

    // Compact encoding lists layers, areas, locked edge, corridor, power rail, and intents.
    let compact = session.respond(
        Caller::Operator,
        json!({"command": "plan.get", "params": {"encoding": "compact"}}),
    );
    assert_eq!(compact["ok"], true, "{compact}");
    let text = compact["result"]["compact"]
        .as_str()
        .ok_or("compact text")?;
    assert!(text.contains("Power"), "{text}");
    assert!(text.contains("Digital"), "{text}");
    assert!(text.contains("locked"), "{text}");
    assert!(text.contains("USB_HS"), "{text}");
    assert!(text.contains("fast_lane"), "{text}");
    assert!(text.contains("power: 1 rails"), "{text}");
    assert!(text.contains("intents: 1"), "{text}");

    // plan.diff from rev_areas to current reports edge bends/lock, corridor, power, intent.
    let diff_reply = session.respond(
        Caller::Operator,
        json!({"command": "plan.diff", "params": {"from_revision": rev_areas}}),
    );
    assert_eq!(diff_reply["ok"], true, "{diff_reply}");
    assert_eq!(diff_reply["result"]["diff"]["unchanged"], false);
    let rows = diff_reply["result"]["diff"]["rows"]
        .as_array()
        .ok_or("diff rows")?;
    assert!(
        rows.iter()
            .any(|r| r["element"] == "edge" && r["id"] == shared_edge)
    );
    assert!(
        rows.iter()
            .any(|r| r["element"] == "corridor" && r["change"] == "added")
    );
    assert!(
        rows.iter()
            .any(|r| r["element"] == "power_rail" && r["change"] == "added")
    );
    assert!(
        rows.iter()
            .any(|r| r["element"] == "intent" && r["change"] == "added")
    );

    // Resize board outline and confirm plan.diff reports resolved corner movement!
    let rev_pre_resize = session.engine().revision();
    let resize = session.respond(
        Caller::Operator,
        json!({
            "command": "project.apply",
            "params": {
                "expected_revision": rev_pre_resize,
                "operation": {
                    "editor": "Layout",
                    "operation": {
                        "command": "layout.set_board_size",
                        "params": {"size": [80.0, 50.0]}
                    }
                }
            }
        }),
    );
    assert_eq!(resize["ok"], true, "{resize}");
    let diff_resize = session.respond(
        Caller::Operator,
        json!({"command": "plan.diff", "params": {"from_revision": rev_pre_resize}}),
    );
    assert_eq!(diff_resize["ok"], true, "{diff_resize}");
    let resize_rows = diff_resize["result"]["diff"]["rows"]
        .as_array()
        .ok_or("resize diff rows")?;
    assert!(
        resize_rows
            .iter()
            .any(|r| r["element"] == "corner" && r["change"] == "modified"),
        "expected corner movement in plan.diff after board resize: {diff_resize}"
    );

    // Save and reopen through real .sparksmith container (sparksmith_io).
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("floorplan-p2.sparksmith");
    let before_fp = (*session.engine().project().floorplan).clone();
    let saved = session.respond(
        Caller::Operator,
        json!({"command": "project.save", "params": {"path": path.to_string_lossy()}}),
    );
    assert_eq!(saved["ok"], true, "{saved}");

    let reopened_file = sparksmith_io::read_project(&path)?;
    assert_eq!(*reopened_file.project.floorplan, before_fp);

    // Also diff from rev0 to rev_areas works across historical revisions.
    let diff_initial = session.respond(
        Caller::Operator,
        json!({
            "command": "plan.diff",
            "params": {"from_revision": rev0, "to_revision": rev_areas}
        }),
    );
    assert_eq!(diff_initial["ok"], true, "{diff_initial}");
    assert_eq!(diff_initial["result"]["from_revision"], rev0);
    assert_eq!(diff_initial["result"]["to_revision"], rev_areas);
    assert_eq!(diff_initial["result"]["diff"]["unchanged"], false);

    Ok(())
}

fn apply_editor_op(
    session: &mut Session,
    editor: &str,
    op: &str,
    params: Value,
) -> Fallible<Value> {
    let rev = session.engine().revision();
    let reply = session.dispatch(json!({
        "command": "project.apply",
        "params": {
            "expected_revision": rev,
            "operation": {
                "editor": editor,
                "operation": {
                    "command": op,
                    "params": params
                }
            }
        }
    }));
    assert_eq!(reply["ok"], true, "{op} failed: {reply}");
    Ok(reply)
}

#[test]
fn rules_net_profiles_and_set_net_profile_end_to_end() -> Fallible<()> {
    let mut session = Session::fixture(Engine::demo()?);
    let net_id = session.engine().project().nets[0].id;

    // 1. Read all net profiles via Session::dispatch.
    let all = session.dispatch(json!({
        "command": "rules.net_profiles",
        "params": {}
    }));
    assert_eq!(all["ok"], true, "{all}");
    let nets = all["result"]["nets"].as_array().ok_or("nets array")?;
    assert_eq!(nets.len(), session.engine().project().nets.len());

    // 2. Confirm a per-net electrical profile via rules.set_net_profile.
    apply_editor_op(
        &mut session,
        "Rules",
        "rules.set_net_profile",
        json!({
            "net": net_id,
            "profile": {
                "voltage_mv": 3300,
                "current_max_ua": 500000,
                "max_rate_khz": 24000,
                "source": "set by the person"
            }
        }),
    )?;

    // 3. Filter rules.net_profiles to just that net and verify declared basis & values.
    let filtered = session.dispatch(json!({
        "command": "rules.net_profiles",
        "params": {"nets": [net_id]}
    }));
    assert_eq!(filtered["ok"], true, "{filtered}");
    let f_nets = filtered["result"]["nets"]
        .as_array()
        .ok_or("filtered nets")?;
    assert_eq!(f_nets.len(), 1);
    assert_eq!(f_nets[0]["net"], net_id);
    assert_eq!(f_nets[0]["voltage_mv"]["value"], 3300);
    assert_eq!(f_nets[0]["voltage_mv"]["basis"], "declared");
    assert_eq!(f_nets[0]["current_max_ua"]["value"], 500000);
    assert_eq!(f_nets[0]["current_max_ua"]["basis"], "declared");
    assert_eq!(f_nets[0]["max_rate_khz"]["value"], 24000);
    assert_eq!(f_nets[0]["max_rate_khz"]["basis"], "declared");

    // 4. unknowns_only omits nets/pairs while preserving unknowns.
    let unknowns_only = session.dispatch(json!({
        "command": "rules.net_profiles",
        "params": {"unknowns_only": true}
    }));
    assert_eq!(unknowns_only["ok"], true, "{unknowns_only}");
    assert!(unknowns_only["result"].get("nets").is_none());
    assert!(unknowns_only["result"].get("pairs").is_none());

    Ok(())
}

#[test]
fn plan_suggest_propose_notes_preview_and_decide_accepted() -> Fallible<()> {
    let mut session = Session::fixture(Engine::demo()?);
    let net_a = session.engine().project().nets[0].id;
    let net_b = session.engine().project().nets[1].id;

    // Add an intentionally too-narrow corridor carrying two nets (width 0.10 mm).
    apply_editor_op(
        &mut session,
        "Plan",
        "plan.corridor_add",
        json!({
            "layer": "Top",
            "name": "NarrowBus",
            "net_groups": [
                {"kind": "net", "net": net_a},
                {"kind": "net", "net": net_b}
            ],
            "spine": [[10.0, 20.0], [45.0, 20.0]],
            "width": "0.1mm"
        }),
    )?;
    let fp_get = session.dispatch(json!({"command": "plan.get", "params": {}}));
    assert_eq!(fp_get["ok"], true, "{fp_get}");
    let corridor_id = fp_get["result"]["layers"][0]["corridors"][0]["id"]
        .as_u64()
        .ok_or("corridor id")?;

    // 1. plan.notes reports the corridor width note as short in Full and Compact modes.
    let notes_short = session.dispatch(json!({
        "command": "plan.notes",
        "params": {"only_short": true}
    }));
    assert_eq!(notes_short["ok"], true, "{notes_short}");
    let note_id = format!("corridor_width:{corridor_id}");
    assert!(
        notes_short["result"]["notes"]
            .as_array()
            .is_some_and(|arr| arr
                .iter()
                .any(|n| n["id"] == note_id && n["status"] == "short")),
        "expected short corridor_width note: {notes_short}"
    );
    assert!(
        notes_short["result"]["summary"]["short"]
            .as_u64()
            .unwrap_or(0)
            >= 1
    );

    let notes_compact = session.dispatch(json!({
        "command": "plan.notes",
        "params": {"encoding": "compact", "only_short": true}
    }));
    assert_eq!(notes_compact["ok"], true, "{notes_compact}");
    let compact_text = notes_compact["result"]["compact"]
        .as_str()
        .ok_or("compact notes text")?;
    assert!(compact_text.contains(&note_id), "{compact_text}");
    assert!(compact_text.contains("[short]"), "{compact_text}");
    assert!(
        !compact_text.contains("CorridorWidth"),
        "no Debug formatting: {compact_text}"
    );

    // 2. plan.suggest emits a deterministic widening proposal for NarrowBus.
    let suggested = session.dispatch(json!({
        "command": "plan.suggest",
        "params": {}
    }));
    assert_eq!(suggested["ok"], true, "{suggested}");
    let suggestions = suggested["result"]["suggestions"]
        .as_array()
        .ok_or("suggestions array")?;
    assert!(
        !suggestions.is_empty(),
        "expected suggestion for narrow corridor: {suggested}"
    );
    let first_suggestion = suggestions[0].clone();
    assert_eq!(first_suggestion["kind"], "reshape_corridor");

    // 3. Submit the suggestion directly to plan.propose and read its id via plan.get.
    apply_editor_op(&mut session, "Plan", "plan.propose", first_suggestion)?;
    let fp_after_propose = session.dispatch(json!({"command": "plan.get", "params": {}}));
    assert_eq!(fp_after_propose["ok"], true, "{fp_after_propose}");
    let proposal_id = fp_after_propose["result"]["proposals"][0]["id"]
        .as_u64()
        .ok_or("proposal id")?;

    // 4. Preview post-proposal notes via plan.notes { proposal } before deciding!
    let preview_notes = session.dispatch(json!({
        "command": "plan.notes",
        "params": {"proposal": proposal_id}
    }));
    assert_eq!(preview_notes["ok"], true, "{preview_notes}");
    assert_eq!(preview_notes["result"]["proposal"], proposal_id);
    assert!(
        preview_notes["result"]["notes"]
            .as_array()
            .is_some_and(|arr| arr
                .iter()
                .any(|n| n["id"] == note_id && n["status"] == "fits")),
        "expected proposal preview note to flip to fits: {preview_notes}"
    );

    // 5. Accept the proposal via plan.decide and verify live notes now read fits.
    apply_editor_op(
        &mut session,
        "Plan",
        "plan.decide",
        json!({
            "proposal": proposal_id,
            "outcome": "accepted",
            "by": "operator",
            "note": "Approved wider corridor"
        }),
    )?;

    let live_after = session.dispatch(json!({
        "command": "plan.notes",
        "params": {}
    }));
    assert_eq!(live_after["ok"], true, "{live_after}");
    assert!(
        live_after["result"]["notes"]
            .as_array()
            .is_some_and(|arr| arr
                .iter()
                .any(|n| n["id"] == note_id && n["status"] == "fits")),
        "expected live note to read fits after accepting proposal: {live_after}"
    );

    Ok(())
}

#[test]
fn plan_rough_place_then_plan_place_dry_run_commit_and_single_undo() -> Fallible<()> {
    use sparksmith_core::instances::NewInstance;
    use sparksmith_core::{InstanceCommand, Operation, Outcome, PhysicalChoice, UnitId};

    let mut session = Session::fixture(Engine::demo()?);

    // Add two unplaced resistors to the demo schematic.
    let template = session.engine().project().instances[0].clone();
    let phys = template.physical.ok_or("demo physical")?;
    let mut unplaced_ids = Vec::new();
    for i in 0..2 {
        let rev = session.engine().revision();
        let pos =
            sparksmith_core::units::PointNm::from_mm_f64_rounded([-35.0 - (i as f64) * 5.0, 10.0])?;
        let op = Operation::Instance(InstanceCommand::Place(NewInstance {
            sheet: None,
            component: template.component,
            designator: None,
            properties: Vec::new(),
            representation: Some(template.representation),
            unit: Some(UnitId(1)),
            position: Some(pos),
            physical: Some(PhysicalChoice {
                binding: phys.binding,
                footprint: phys.footprint,
            }),
        }));
        let reply = session.dispatch(json!({
            "command": "project.apply",
            "params": {
                "expected_revision": rev,
                "operation": serde_json::to_value(&op)?
            }
        }));
        assert_eq!(reply["ok"], true, "{reply}");
        let outcome: Outcome = serde_json::from_value(reply["result"]["outcome"].clone())?;
        if let Outcome::InstancePlaced { instance, .. } = outcome {
            unplaced_ids.push(instance);
        }
    }
    assert_eq!(unplaced_ids.len(), 2);

    // Add a Top parts area and assign both unplaced resistors to it.
    apply_editor_op(
        &mut session,
        "Plan",
        "plan.area_add",
        json!({
            "layer": "Top",
            "name": "Passives",
            "points": [[30.0, 5.0], [55.0, 5.0], [55.0, 35.0], [30.0, 35.0]],
            "uses": ["parts"],
            "members": {"parts": unplaced_ids}
        }),
    )?;

    // 1. Compute rough positions via plan.rough_place.
    apply_editor_op(&mut session, "Plan", "plan.rough_place", json!({}))?;
    assert_eq!(
        session.engine().project().floorplan.rough_positions.len(),
        2
    );

    // 2. Preview legal placement with plan.place dry_run: true (no board mutation).
    let rev_before_place = session.engine().revision();
    let preview = session.dispatch(json!({
        "command": "plan.place",
        "params": {
            "expected_revision": rev_before_place,
            "dry_run": true
        }
    }));
    assert_eq!(preview["ok"], true, "{preview}");
    assert_eq!(preview["result"]["dry_run"], true);
    assert_eq!(preview["result"]["revision"], rev_before_place);
    assert_eq!(
        preview["result"]["placed"].as_array().map(Vec::len),
        Some(2),
        "{preview}"
    );
    assert_eq!(session.engine().revision(), rev_before_place);
    assert_eq!(
        session.engine().project().floorplan.rough_positions.len(),
        2
    );
    for &id in &unplaced_ids {
        assert!(session.engine().project().placement_of(id).is_none());
    }

    // 3. Commit legal placement with plan.place dry_run: false in ONE undo step.
    let committed = session.dispatch(json!({
        "command": "plan.place",
        "params": {
            "expected_revision": rev_before_place,
            "dry_run": false
        }
    }));
    assert_eq!(committed["ok"], true, "{committed}");
    assert_eq!(committed["result"]["dry_run"], false);
    assert_eq!(committed["result"]["revision"], rev_before_place + 1);
    assert_eq!(
        committed["result"]["placed"].as_array().map(Vec::len),
        Some(2),
        "{committed}"
    );
    // Both parts are now legally placed, and plan::follow auto-cleared rough_positions!
    for &id in &unplaced_ids {
        assert!(session.engine().project().placement_of(id).is_some());
    }
    assert!(
        session
            .engine()
            .project()
            .floorplan
            .rough_positions
            .is_empty(),
        "expected plan::follow to clear rough_positions once placed"
    );

    // 4. One undo step restores both placements and their rough_positions.
    let undone = session.dispatch(json!({
        "command": "project.undo",
        "params": {"expected_revision": session.engine().revision()}
    }));
    assert_eq!(undone["ok"], true, "{undone}");
    for &id in &unplaced_ids {
        assert!(session.engine().project().placement_of(id).is_none());
    }
    assert_eq!(
        session.engine().project().floorplan.rough_positions.len(),
        2
    );

    Ok(())
}

#[test]
fn autoroute_prefer_floorplan_and_route_report_left_corridor() -> Fallible<()> {
    let mut session = Session::fixture(Engine::demo()?);
    // Unroute all existing tracks on demo board so we start clean.
    let rev = session.engine().revision();
    let unrouted = session.dispatch(json!({
        "command": "layout.unroute",
        "params": {"expected_revision": rev, "all": true}
    }));
    assert_eq!(unrouted["ok"], true, "{unrouted}");

    // Net 2 connects R1 and R2 around y=20 on the demo board.
    let net_2 = 2u64;
    // Place a floorplan corridor for net 2 far north (y=34) so a direct straight route at y=20
    // leaves the corridor when `prefer_floorplan: false`, whereas `prefer_floorplan: true`
    // honors the floorplan brief field cleanly.
    apply_editor_op(
        &mut session,
        "Plan",
        "plan.corridor_add",
        json!({
            "layer": "Top",
            "name": "NorthRibbon",
            "net_groups": [{"kind": "net", "net": net_2}],
            "spine": [[10.0, 34.0], [20.0, 34.0]],
            "width": "1.5mm"
        }),
    )?;

    // Route with prefer_floorplan: false -> routes straight across y=20, leaving NorthRibbon.
    let rev = session.engine().revision();
    let routed_no_fp = session.dispatch(json!({
        "command": "layout.autoroute",
        "params": {
            "expected_revision": rev,
            "nets": [net_2],
            "prefer_floorplan": false
        }
    }));
    assert_eq!(routed_no_fp["ok"], true, "{routed_no_fp}");

    let report_no_fp = session.dispatch(json!({
        "command": "layout.route_report",
        "params": {}
    }));
    assert_eq!(report_no_fp["ok"], true, "{report_no_fp}");
    let row_no_fp = report_no_fp["result"]["nets"]
        .as_array()
        .ok_or("route_report nets")?
        .iter()
        .find(|r| r["net"] == net_2)
        .ok_or("net 2 row")?;
    assert_eq!(
        row_no_fp["left_corridor"], true,
        "expected left_corridor=true when routed outside NorthRibbon: {row_no_fp}"
    );

    // Undo and re-run with prefer_floorplan: true (default) through Session::dispatch.
    let undone = session.dispatch(json!({
        "command": "project.undo",
        "params": {"expected_revision": session.engine().revision()}
    }));
    assert_eq!(undone["ok"], true, "{undone}");

    let rev = session.engine().revision();
    let routed_with_fp = session.dispatch(json!({
        "command": "layout.autoroute",
        "params": {
            "expected_revision": rev,
            "nets": [net_2],
            "prefer_floorplan": true
        }
    }));
    assert_eq!(routed_with_fp["ok"], true, "{routed_with_fp}");
    assert_eq!(routed_with_fp["result"]["report"]["open_connections"], 0);

    Ok(())
}

#[test]
fn view_open_floorplan_roundtrip_over_front_door() -> Fallible<()> {
    use crate::front::{Call, CallCx, NoOne, Surface};
    use crate::gate::{Grant, Mode, Principal};
    use crate::view::{Fake, PcbView, WindowHost};

    let mut session = Session::fixture(Engine::demo()?);
    let mut window = Fake::idle();
    let grant = Grant::new(Mode::AskEveryTime, []);

    let opened = session
        .call(
            CallCx {
                who: Principal::RemoteAgent {
                    grant: &grant,
                    client: "test",
                },
                asker: &mut NoOne,
                verbose: false,
                window: Some(&mut window as &mut dyn WindowHost),
            },
            Call {
                entry: "view.open".into(),
                params: json!({"workspace": "pcb", "view": "floorplan"}),
                project: None,
                expected_revision: None,
                dry_run: false,
                confirm: None,
                turn: None,
                job: false,
            },
        )
        .map_err(|e| format!("{e:?}"))?;

    assert_eq!(opened["workspace"], "pcb", "{opened}");
    assert_eq!(opened["view"], "floorplan", "{opened}");
    assert_eq!(window.view, Some(PcbView::Floorplan));

    let ctx = session
        .call(
            CallCx {
                who: Principal::RemoteAgent {
                    grant: &grant,
                    client: "test",
                },
                asker: &mut NoOne,
                verbose: false,
                window: Some(&mut window as &mut dyn WindowHost),
            },
            Call {
                entry: "view.context".into(),
                params: json!({}),
                project: None,
                expected_revision: None,
                dry_run: false,
                confirm: None,
                turn: None,
                job: false,
            },
        )
        .map_err(|e| format!("{e:?}"))?;
    assert_eq!(ctx["workspace"], "pcb", "{ctx}");
    assert_eq!(ctx["view"], "floorplan", "{ctx}");

    Ok(())
}
