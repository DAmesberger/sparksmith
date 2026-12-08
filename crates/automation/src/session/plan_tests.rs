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
