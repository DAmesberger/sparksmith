//! The item components of decision engine E5 end to end in the whole app:
//! the step fixture, a plugin, shows an item of each view through the run
//! block in the chat (its `show` input names the layout, `show_data` the
//! data, with draft handles of this project); the person answers it with
//! the pointer as AccessKit names it; the answer goes back to the step,
//! which ends the run with it as its result, read here from the run's
//! record.
use super::plugin_tests::plugin;
use super::tests::{LARGE, app, wait};
use crate::app::ax_harness::{Ax, Fallible};
use egui::accesskit::Role;
use serde_json::{Value, json};
use sparksmith_assist::fixtures;
use sparksmith_assist::workflow::{HostCatalog, load};

/// The view items' layouts, by name.
fn layouts() -> Vec<(&'static str, Value)> {
    vec![
        (
            "pinmap",
            json!([{"part": "pinmap", "id": "map", "at": "/part", "rows_at": "/rows", "key": "number"}]),
        ),
        ("preview2d", json!([{"part": "preview2d", "at": "/part"}])),
        ("preview3d", json!([{"part": "preview3d", "at": "/part"}])),
        ("image", json!([{"part": "image", "at": "/picture"}])),
        (
            "diff",
            json!([{"part": "diff", "id": "side", "left_at": "/built", "right_at": "/drawing"}]),
        ),
        (
            "drawing",
            json!([{"part": "drawing", "id": "shape", "at": "/drawing_data"}]),
        ),
        (
            "chart",
            json!([{"part": "chart", "id": "rows", "at": "/rows", "kind": "bar", "x": "number", "y": ["length"]}]),
        ),
        (
            "canvas",
            json!([{"part": "canvas", "id": "land", "at": "/part", "select": "one"}]),
        ),
    ]
}

/// The fixture plugin with the view layouts in its bundle and its `show`
/// inputs declared; the app at full HD with it listed.
fn app_with_fixture() -> Fallible<Ax> {
    let mut ax = app(LARGE, vec![])?;
    let plugins = ax.dir.path().join("plugins");
    let folder = plugin(&plugins)?;
    let items = folder.join("data/items");
    std::fs::create_dir_all(&items)?;
    for (name, parts) in layouts() {
        let layout = json!({"format": 1, "name": name, "title": format!("View {name}"), "parts": parts,
            "actions": [{"id": "continue", "title": "Continue", "primary": true}]});
        std::fs::write(items.join(format!("{name}.json")), layout.to_string())?;
    }
    let manifest_path = folder.join("workflow.json");
    let mut manifest: Value = serde_json::from_str(&std::fs::read_to_string(&manifest_path)?)?;
    manifest["inputs"]["show"] =
        json!({"type": "text", "title": "Show", "optional": true, "max": 64});
    manifest["inputs"]["show_data"] =
        json!({"type": "text", "title": "Show data", "optional": true, "max": 4096});
    std::fs::write(&manifest_path, manifest.to_string())?;
    let conversation = ax.dir.path().join("conversation");
    ax.app.workflow_cards = crate::workflow_cards::WorkflowCards::with(
        load::list(Some(&plugins), None, &HostCatalog),
        Some(conversation),
    );
    Ok(ax)
}

/// The demo's first part opened as drafts: its component draft's handle.
fn drafted(ax: &mut Ax) -> Fallible<String> {
    let component = ax.app.engine.project().instances[0].component;
    ax.app.engine.apply(
        ax.app.engine.revision(),
        sparksmith_core::Operation::Library(sparksmith_core::LibraryCommand::DraftClosure {
            component,
        }),
    )?;
    Ok(format!("draft:{}", component.id.0))
}

/// Start a `show` run of `layout` with `data`.
fn show(ax: &mut Ax, layout: &str, data: &Value) -> Fallible {
    let pdf = ax.dir.path().join("exr22.pdf");
    if !pdf.exists() {
        fixtures::exr22_datasheet(&pdf)?;
    }
    let mut inputs = serde_json::Map::new();
    inputs.insert("datasheets".into(), json!([pdf.to_string_lossy()]));
    inputs.insert("part".into(), json!("EXR-22"));
    inputs.insert("terminals".into(), json!(2));
    inputs.insert("show".into(), json!(layout));
    inputs.insert("show_data".into(), json!(data.to_string()));
    ax.app.assistant.open = true;
    let ctx = ax.ctx.clone();
    ax.app.start_run(&ctx, "step-fixture", inputs);
    Ok(())
}

/// The newest run block's result: the step's answer, from its record.
fn result(ax: &Ax) -> Option<Value> {
    let key = ax
        .app
        .assistant
        .conversation
        .items
        .iter()
        .rev()
        .find_map(|item| match item {
            crate::assistant::Item::Run(key) => Some(*key),
            _ => None,
        })?;
    let folder = ax.app.assistant.blocks.get(key)?.folder.clone()?;
    let record =
        std::fs::read_to_string(folder.join(sparksmith_assist::engine::RECORD_FILE)).ok()?;
    fn find(value: &Value) -> Option<Value> {
        match value {
            Value::Object(map) => {
                if let Some(text) = map.get("result").and_then(Value::as_str)
                    && let Ok(parsed) = serde_json::from_str::<Value>(text)
                    && parsed.get("action").is_some()
                {
                    return Some(parsed);
                }
                map.values().find_map(find)
            }
            Value::Array(list) => list.iter().find_map(find),
            _ => None,
        }
    }
    record
        .lines()
        .filter_map(|l| serde_json::from_str::<Value>(l).ok())
        .find_map(|row| find(&row))
}

/// Run `layout` with `data`, let `drive` answer it, press Continue; the
/// answer the step got.
fn answered(
    ax: &mut Ax,
    layout: &str,
    data: &Value,
    drive: impl FnOnce(&mut Ax) -> Fallible,
) -> Fallible<Value> {
    show(ax, layout, data)?;
    wait(ax, &format!("the {layout} item"), |ax| {
        ax.has(Role::Button, "Continue")
    })?;
    ax.settle();
    drive(ax)?;
    ax.settle();
    ax.button("Continue")?;
    wait(ax, &format!("the {layout} run's end"), |ax| {
        ax.app.assistant.run.is_none() && result(ax).is_some()
    })?;
    let got = result(ax).ok_or("no result")?;
    assert_eq!(got["action"], "continue", "{layout}: {got}");
    Ok(got["values"].clone())
}

fn chosen(values: &Value, part: &str) -> Vec<String> {
    values["chosen"][part]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|v| v.as_str().map(str::to_owned))
        .collect()
}

/// Every E5 view in a plugin's run: drawn in the chat by the app's
/// renderers, answered by a click, and its answer back at the step.
#[test]
fn every_view_answers_its_step_through_the_run_block() -> Fallible {
    let mut ax = app_with_fixture()?;
    let part = drafted(&mut ax)?;
    let rows = json!([{"number": "1", "name": "A", "state": "ok", "length": 3},
        {"number": "2", "name": "B", "state": "check", "length": 5}]);

    let pinmap = answered(
        &mut ax,
        "pinmap",
        &json!({"part": part, "rows": rows}),
        |ax| ax.click(Role::RadioButton, "Pin 2 B, ? check"),
    )?;
    assert_eq!(chosen(&pinmap, "map"), ["2"]);

    let preview = answered(&mut ax, "preview2d", &json!({"part": part}), |ax| {
        ax.find_prefix(Role::Image, "Preview of ").map(|_| ())
    })?;
    assert_eq!(preview["chosen"], Value::Null);

    answered(&mut ax, "preview3d", &json!({"part": part}), |ax| {
        ax.find_prefix(Role::Image, "3D preview of ").map(|_| ())
    })?;

    // No file of the run's under this handle: the view says so.
    answered(&mut ax, "image", &json!({"picture": "blob:404"}), |ax| {
        ax.find(Role::Label, "The picture is not shown here")
            .map(|_| ())
    })?;

    let diff = answered(
        &mut ax,
        "diff",
        &json!({"built": {"Pad": "1.70 mm"}, "drawing": {"Pad": "1.68 mm"}}),
        |ax| ax.click(Role::RadioButton, "Use second"),
    )?;
    assert_eq!(chosen(&diff, "side"), ["second"]);

    let drawing = json!({"drawing_data": {"width": 100, "height": 50, "shapes": [
        {"draw": {"circle": {"centre": [25, 25], "radius": 20, "filled": true}}, "role": "first", "id": "left"},
        {"draw": {"circle": {"centre": [75, 25], "radius": 20, "filled": true}}, "role": "second", "id": "right"}]}});
    let shape = answered(&mut ax, "drawing", &drawing, |ax| {
        ax.click(Role::RadioButton, "right")
    })?;
    assert_eq!(chosen(&shape, "shape"), ["right"]);

    let chart = answered(&mut ax, "chart", &json!({"rows": rows}), |ax| {
        ax.click(Role::RadioButton, "2: length 5")
    })?;
    assert_eq!(chosen(&chart, "rows"), ["2"]);

    let canvas = answered(&mut ax, "canvas", &json!({"part": part}), |ax| {
        ax.click(Role::CheckBox, "Pad 1")
    })?;
    let picked = chosen(&canvas, "land");
    assert!(
        picked.len() == 1 && picked[0].starts_with("pad:"),
        "{picked:?}"
    );
    Ok(())
}

/// An item opened larger leaves the assistant column as it was: its title
/// stays where it was and whole, and the chat's line about the item fits
/// the column (live check: the column grew under a line that could not
/// wrap, and its left edge was cut, "ssistant").
#[test]
fn opening_an_item_larger_keeps_the_assistant_column() -> Fallible {
    let mut ax = app_with_fixture()?;
    let part = drafted(&mut ax)?;
    show(&mut ax, "preview2d", &json!({"part": part}))?;
    wait(&mut ax, "the preview item", |ax| {
        ax.has(Role::Button, "Continue")
    })?;
    ax.settle();
    let title = |ax: &Ax| ax.find(Role::Label, "Assistant").map(|n| n.rect);
    let before = title(&ax)?;
    ax.button("Open View preview2d larger")?;
    ax.settle();
    ax.settle();
    let after = title(&ax)?;
    assert_eq!(before, after, "the column moved or grew");
    let back = ax.find(Role::Button, "Back to the chat")?;
    assert!(
        back.rect.right() <= ax.window.x,
        "{:?} beyond the window",
        back.rect
    );
    Ok(())
}
