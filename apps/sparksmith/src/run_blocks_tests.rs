//! A run block from its record's rows: open while the run goes, folded to
//! the plugin's summary once it ended, and drawn again from a run's folder
//! alone, read-only with the reason.
use super::*;
use sparksmith_generator_abi::step::Usage;

type Fallible = Result<(), Box<dyn std::error::Error>>;

const REVIEW: &str = r#"{"format": 1, "name": "review", "title": "Pins",
    "parts": [{"part": "table", "id": "pins", "at": "/rows", "key": "number",
        "columns": [{"id": "number", "title": "Number", "kind": "text"},
                    {"id": "name", "title": "Name", "kind": "text", "editable": true}]}],
    "actions": [{"id": "continue", "title": "Continue", "primary": true}]}"#;

fn row(n: u64, event: Event, requests: Vec<Request>) -> StepRow {
    StepRow {
        record: "step".into(),
        n,
        event,
        state_sha256: String::new(),
        state_bytes: 0,
        requests,
        fuel: 0,
        ms: 0.0,
    }
}

/// A run that asks the model, shows the pins and is answered, then ends.
fn rows(answered: bool) -> Vec<StepRow> {
    let mut rows = vec![
        row(
            1,
            Event::Resume,
            vec![Request::Model {
                id: 1,
                prompt: "pin-table".into(),
                values: r#"{"part":"TPS62130"}"#.into(),
                context: vec!["page 26".into()],
                schema: "pin-table".into(),
                tools: Vec::new(),
                samples: 1,
            }],
        ),
        row(
            2,
            Event::Model {
                id: 1,
                answers: vec![r#"{"count":16}"#.into()],
                handles: Vec::new(),
                refusals: Vec::new(),
                usage: Usage::default(),
                samples: Vec::new(),
            },
            vec![Request::Item {
                id: 2,
                layout: "review".into(),
                data: r#"{"rows":[{"number":"1","name":"VIN"}]}"#.into(),
                waits: Waits::Once,
                place: "chat".into(),
            }],
        ),
    ];
    if answered {
        rows.push(row(
            3,
            Event::Answer {
                id: 2,
                action: "continue".into(),
                values: r#"{"cells":[{"part":"pins","row":"1","column":"name","value":"PVIN"}]}"#
                    .into(),
                actor: "person".into(),
            },
            vec![Request::Done {
                outcome: Outcome::Made,
                summary: "made · 16 pins".into(),
                result: "{}".into(),
            }],
        ));
    }
    rows
}

fn block(answered: bool) -> RunBlock {
    let mut block = RunBlock::new("Part design");
    block.set_layouts(&BTreeMap::from([("review".to_owned(), REVIEW.to_owned())]));
    for row in rows(answered) {
        block.apply(&row);
    }
    block
}

#[test]
fn a_block_is_open_while_its_run_goes_and_folds_to_its_summary() {
    let mut running = block(false);
    running.set_waiting(&[2]);
    assert!(running.open());
    assert_eq!(running.line(), "waits for you");
    assert_eq!(running.item_ids(), vec![2]);
    let item = &running.items[&2];
    assert_eq!(running.closed(item), None);
    // Every step in order: the model request with what it got and answered.
    assert!(
        matches!(&running.steps[0], Step::Model { prompt, answered: Some(a), .. }
        if prompt == "pin-table" && a.contains("16"))
    );

    let mut done = block(true);
    done.finish(None, true);
    assert!(!done.open());
    assert_eq!(done.line(), "made · 16 pins");
    assert_eq!(done.summary(), Some("made · 16 pins"));
    assert_eq!(done.closed(&done.items[&2]).as_deref(), Some("Continue"));
    // The answer is the item's: its cell shows the value given.
    assert_eq!(done.items[&2].state.answer.cells.len(), 1);
    // Opened by the person, it shows its steps again.
    done.folded = Some(false);
    assert!(done.open());
}

#[test]
fn a_finished_run_draws_again_from_its_folder_alone() -> Fallible {
    let dir = tempfile::tempdir()?;
    std::fs::write(
        dir.path().join(ITEMS_FILE),
        json!({"title": "Part design", "layouts": {"review": REVIEW},
            "warning": "Not tuned for your model; it runs on the harness made for Baseline"})
        .to_string(),
    )?;
    let mut record = String::new();
    for row in rows(false) {
        record.push_str(&serde_json::to_string(&row)?);
        record.push('\n');
    }
    // A row of another kind in the record is passed over.
    record.push_str("{\"record\":\"model\",\"n\":1}\n");
    std::fs::write(dir.path().join(RECORD_FILE), record)?;
    std::fs::write(
        dir.path().join(RUN_FILE),
        json!({"on": {}, "run": {"ended": {"outcome": "cancelled",
            "summary": "stopped at the pins", "result": "{}"}}})
        .to_string(),
    )?;
    let block = RunBlock::from_folder(dir.path())?;
    assert_eq!(block.title, "Part design");
    assert!(
        block
            .warning
            .as_deref()
            .is_some_and(|w| w.starts_with("Not tuned"))
    );
    assert!(!block.live);
    assert_eq!(block.line(), "stopped at the pins");
    assert_eq!(block.item_ids(), vec![2]);
    assert_eq!(
        block.closed(&block.items[&2]).as_deref(),
        Some("This run was stopped")
    );
    assert_eq!(block.item_title(2), "Pins");
    Ok(())
}

#[test]
fn a_decision_is_the_options_item_and_answers_its_value() -> Fallible {
    let mut block = RunBlock::new("Part design");
    let decision: Decision = serde_json::from_value(json!({
        "id": "package", "kind": "package.generator", "question": "Which package?",
        "candidates": [{"value": "qfn", "title": "QFN-16", "evidence": []},
                       {"value": "dfn", "title": "DFN-16", "evidence": []}],
        "status": "person"}))?;
    block.apply(&row(
        1,
        Event::Resume,
        vec![Request::Decide {
            id: 4,
            decision,
            recommended: "qfn".into(),
        }],
    ));
    assert_eq!(block.item_title(4), "Which package?");
    assert_eq!(
        block.items[&4].state.answer.chosen.get("choice"),
        Some(&vec!["qfn".to_owned()])
    );
    block.apply(&row(
        2,
        Event::Answer {
            id: 4,
            action: "choose".into(),
            values: r#"{"value":"dfn"}"#.into(),
            actor: "person".into(),
        },
        Vec::new(),
    ));
    assert_eq!(
        block.items[&4].state.answer.chosen.get("choice"),
        Some(&vec!["dfn".to_owned()])
    );
    assert_eq!(
        block.closed(&block.items[&4]).as_deref(),
        Some("Chosen: DFN-16")
    );
    Ok(())
}

#[test]
fn a_child_run_is_a_block_inside_its_parents() {
    let mut block = RunBlock::new("Import");
    block.apply(&row(
        1,
        Event::Resume,
        vec![Request::Sub {
            id: 7,
            plugin: "part-design".into(),
            inputs: "{}".into(),
        }],
    ));
    assert_eq!(block.children.len(), 1);
    block.apply(&row(
        2,
        Event::Child {
            id: 7,
            outcome: Outcome::Partial,
            result: "2 pins open".into(),
            ledger: "[]".into(),
        },
        Vec::new(),
    ));
    assert_eq!(block.children[0].line(), "Partial · 2 pins open");
    assert!(!block.children[0].live);
}

/// The pins item with its own arrangement in the window: the table beside
/// the cited page.
const REVIEW_LARGE: &str = r#"{"format": 1, "name": "review", "title": "Pins",
    "parts": [{"part": "table", "id": "pins", "at": "/rows", "key": "number",
        "columns": [{"id": "number", "title": "Number", "kind": "text"},
                    {"id": "name", "title": "Name", "kind": "text", "editable": true},
                    {"id": "state", "title": "State", "kind": "state"}]},
        {"part": "excerpt", "at": "/source"}],
    "large": [{"part": "row", "parts": [
        {"part": "table", "id": "pins", "at": "/rows", "key": "number",
         "columns": [{"id": "number", "title": "Number", "kind": "text"},
                     {"id": "name", "title": "Name", "kind": "text", "editable": true},
                     {"id": "state", "title": "State", "kind": "state"}]},
        {"part": "excerpt", "at": "/source"}]}],
    "actions": [{"id": "continue", "title": "Continue", "primary": true}]}"#;

/// A block over `rows` with the large pins layout, waiting on item 2.
fn pictured(rows: &[StepRow]) -> RunBlocks {
    let mut blocks = RunBlocks::default();
    let mut block = RunBlock::new("Part design");
    block.set_layouts(&BTreeMap::from([(
        "review".to_owned(),
        REVIEW_LARGE.to_owned(),
    )]));
    let key = blocks.add(block);
    blocks.apply(key, rows);
    if let Some(block) = blocks.get_mut(key) {
        block.set_waiting(&[2]);
    }
    blocks
}

/// The block open while it runs, the item larger, and the block folded
/// once done, in both themes. With `SPARKSMITH_TEXT_PICTURES=<dir>` the
/// pictures are written there.
#[test]
fn a_run_block_draws_open_larger_and_folded_in_both_themes() -> Fallible {
    use crate::kit::text::tests::{Screen, painted};
    let mut rows = rows(false);
    if let Some(Request::Item { data, place, .. }) = rows[1].requests.first_mut() {
        *data = json!({"rows": [
            {"number": "1", "name": "VIN", "state": "ok"},
            {"number": "2", "name": "SW", "state": "check"},
            {"number": "3", "name": "EN", "state": "open"}],
            "source": {"page": 3, "location": "Table 1", "quote": "1 VIN, 2 SW, 3 EN"}})
        .to_string();
        *place = "window".into();
    }
    let screen = Screen::new(egui::vec2(900.0, 700.0));
    let engine = sparksmith_core::Engine::default();
    for dark in [false, true] {
        sparksmith_ui::theme::set_dark(dark);
        let theme = if dark { "dark" } else { "light" };
        let mut blocks = pictured(&rows);
        // Placed in the window, the item opens there.
        assert_eq!(blocks.larger, Some((1, 2)));
        let out = screen.run(vec![], |ui| {
            blocks.show_larger(ui, &engine);
        });
        let texts: Vec<String> = painted(&out).into_iter().map(|(t, ..)| t).collect();
        assert!(
            texts.iter().any(|t| t.contains("Back to the chat")),
            "{texts:?}"
        );
        screen.picture(&format!("run-block-larger-{theme}"), &out, 2.0)?;
        // In the chat it says where it is; back, it is drawn there.
        blocks.larger = None;
        let out = screen.run(vec![], |ui| blocks.show_key(ui, 1, &engine));
        let texts: Vec<String> = painted(&out).into_iter().map(|(t, ..)| t).collect();
        for shown in [
            "Part design",
            "waits for you",
            "Model: pin-table",
            "Pins",
            "Continue",
        ] {
            assert!(
                texts.iter().any(|t| t.contains(shown)),
                "{shown}: {texts:?}"
            );
        }
        screen.picture(&format!("run-block-open-{theme}"), &out, 2.0)?;

        let mut done = rows.clone();
        done.extend(super::tests::rows(true).into_iter().skip(2));
        let mut blocks = pictured(&done);
        blocks.larger = None;
        if let Some(block) = blocks.get_mut(1) {
            block.finish(None, true);
        }
        let out = screen.run(vec![], |ui| blocks.show_key(ui, 1, &engine));
        let texts: Vec<String> = painted(&out).into_iter().map(|(t, ..)| t).collect();
        assert!(
            texts.iter().any(|t| t.contains("made · 16 pins")),
            "{texts:?}"
        );
        assert!(texts.iter().any(|t| t.contains("Undo run")), "{texts:?}");
        assert!(
            !texts.iter().any(|t| t.contains("Continue")),
            "folded: {texts:?}"
        );
        screen.picture(&format!("run-block-folded-{theme}"), &out, 2.0)?;
    }
    sparksmith_ui::theme::set_dark(false);
    Ok(())
}

/// An excerpt shows the page it cites, rendered from the document the run
/// was given, beside the value it speaks for; a page of a document the run
/// was not given shows the citation and the quoted words.
#[test]
fn an_excerpt_shows_the_cited_page_of_the_runs_document() -> Fallible {
    use crate::kit::text::tests::{Screen, painted};
    let dir = tempfile::tempdir()?;
    let pdf = dir.path().join("exr22.pdf");
    sparksmith_assist::fixtures::exr22_datasheet(&pdf)?;
    let mut inputs = serde_json::Map::new();
    inputs.insert("datasheets".into(), json!([pdf.to_string_lossy()]));
    inputs.insert("part".into(), json!("EXR-22"));
    let documents = Pages::from_inputs(&inputs);
    assert_eq!(documents.keys().collect::<Vec<_>>(), ["exr22.pdf"]);

    let lands = r#"{"format": 1, "name": "lands", "title": "Lands",
        "parts": [{"part": "excerpt", "at": "/source", "value_at": "/stated"}],
        "actions": [{"id": "apply", "title": "Apply", "primary": true}]}"#;
    let mut block = RunBlock::new("Part design");
    block.set_layouts(&BTreeMap::from([("lands".to_owned(), lands.to_owned())]));
    block.pages.set_documents(documents);
    block.apply(&row(
        1,
        Event::Resume,
        vec![Request::Item {
            id: 3,
            layout: "lands".into(),
            data: json!({"stated": "0.60 mm",
                "source": {"source": "document", "reference": "exr22.pdf", "page": 1,
                           "location": "", "quote": "EXR-22 PIN TABLE"}})
            .to_string(),
            waits: Waits::Once,
            place: "chat".into(),
        }],
    ));
    block.set_waiting(&[3]);
    let mut blocks = RunBlocks::default();
    let key = blocks.add(block);
    let screen = Screen::new(egui::vec2(900.0, 1100.0));
    let engine = sparksmith_core::Engine::default();
    let ready = |blocks: &RunBlocks| blocks.get(key).map_or(0, |b| b.pages.ready());
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
    let out = screen.run(vec![], |ui| blocks.show_key(ui, key, &engine));
    // Until it is rendered, the quoted words.
    let texts: Vec<String> = painted(&out).into_iter().map(|(t, ..)| t).collect();
    assert!(
        texts.iter().any(|t| t.contains("EXR-22 PIN TABLE")),
        "{texts:?}"
    );
    while ready(&blocks) < 2 && std::time::Instant::now() < deadline {
        std::thread::sleep(std::time::Duration::from_millis(20));
        let _ = screen.run(vec![], |ui| blocks.show_key(ui, key, &engine));
    }
    assert_eq!(ready(&blocks), 1, "the page, rendered");
    // Drawn: the quoted words give way to the page.
    let out = screen.run(vec![], |ui| blocks.show_key(ui, key, &engine));
    let texts: Vec<String> = painted(&out).into_iter().map(|(t, ..)| t).collect();
    assert!(
        texts.iter().any(|t| t.contains("0.60 mm")),
        "the value beside it: {texts:?}"
    );
    assert!(
        !texts.iter().any(|t| t.contains("\u{201c}EXR-22 PIN TABLE")),
        "the page instead of the quoted words: {texts:?}"
    );
    screen.picture("run-block-excerpt-page", &out, 1.0)?;
    Ok(())
}

/// An `image` part shows the picture the run holds under its blob handle
/// (a rendered page, or a file input the run holds), read from the kept
/// run alone; a handle the run does not hold, or one that is no picture,
/// shows none.
#[test]
fn an_image_shows_the_picture_the_runs_blob_holds() -> Fallible {
    use crate::kit::text::tests::Screen;
    use base64::Engine as _;
    let dir = tempfile::tempdir()?;
    // A 4×2 picture, as assist.document_page replies.
    let mut png = Vec::new();
    image::RgbaImage::from_pixel(4, 2, image::Rgba([200, 30, 30, 255]))
        .write_to(&mut std::io::Cursor::new(&mut png), image::ImageFormat::Png)?;
    let blob = json!({"text": "Page 31 of exr6.pdf, rendered", "media_type": "image/png",
        "data": base64::engine::general_purpose::STANDARD.encode(&png)});
    // The same picture as a file input the run holds.
    let file = dir.path().join("mark.png");
    std::fs::write(&file, &png)?;
    let held = sparksmith_assist::engine::held::read(&file, &["image/png".to_owned()])?.value();
    std::fs::write(
        dir.path().join(RUN_FILE),
        json!({"on": {}, "run": {"blobs": {"next": 2,
            "held": {"blob:1": blob, "blob:2": {"text": "not a picture"}, "blob:3": held}}}})
        .to_string(),
    )?;
    let layout = r#"{"format": 1, "name": "drawing", "title": "Drawing",
        "parts": [{"part": "image", "at": "/picture"}]}"#;
    std::fs::write(
        dir.path().join(ITEMS_FILE),
        json!({"title": "Part design", "layouts": {"drawing": layout}}).to_string(),
    )?;
    let item = |id: u32, handle: &str| Request::Item {
        id,
        layout: "drawing".into(),
        data: json!({"picture": handle}).to_string(),
        waits: Waits::No,
        place: "chat".into(),
    };
    let rows = [row(
        1,
        Event::Resume,
        vec![
            item(1, "blob:1"),
            item(2, "blob:2"),
            item(3, "draft:9"),
            item(4, "blob:3"),
        ],
    )];
    let mut record = String::new();
    for row in &rows {
        record.push_str(&serde_json::to_string(row)?);
        record.push('\n');
    }
    std::fs::write(dir.path().join(RECORD_FILE), record)?;

    let mut blocks = RunBlocks::default();
    let key = blocks.add(RunBlock::from_folder(dir.path())?);
    if let Some(block) = blocks.get_mut(key) {
        block.folded = Some(false);
    }
    let screen = Screen::new(egui::vec2(900.0, 900.0));
    let engine = sparksmith_core::Engine::default();
    let ready = |blocks: &RunBlocks| blocks.get(key).map_or(0, |b| b.pages.pictures_ready());
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
    while ready(&blocks) == 0 && std::time::Instant::now() < deadline {
        let _ = screen.run(vec![], |ui| blocks.show_key(ui, key, &engine));
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    // Some frames more: the two that hold no picture are settled too.
    for _ in 0..5 {
        let _ = screen.run(vec![], |ui| blocks.show_key(ui, key, &engine));
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    assert_eq!(ready(&blocks), 2, "only blob:1 and blob:3 are pictures");
    let block = blocks.get(key).ok_or("the block")?;
    let probe = egui::Context::default();
    let mut named = None;
    let mut held_name = None;
    crate::test_frame::run(&probe, egui::RawInput::default(), |ui| {
        named = block
            .pages
            .image(ui, "blob:1")
            .map(|(_, size, name)| (size, name));
        assert!(
            block.pages.image(ui, "draft:9").is_none(),
            "a draft is no blob"
        );
        held_name = block.pages.image(ui, "blob:3").map(|(_, _, name)| name);
    });
    let (size, name) = named.ok_or("the picture")?;
    assert_eq!(size, egui::vec2(4.0, 2.0));
    assert_eq!(name, "Page 31 of exr6.pdf, rendered");
    // A held file is named by its title.
    assert_eq!(held_name.as_deref(), Some("mark.png"));
    Ok(())
}

/// A cell the plugin filled by handle (`{"$ref", "at"}`, as the KiCad
/// import's datasheet links are) shows what the run held there once the run
/// is read back, as every finished run is: here a link, named by its column
/// and host. The record keeps the handle; the run's kept blobs fill it in.
#[test]
fn a_cell_holding_a_handle_shows_what_the_run_held_there() -> Fallible {
    let dir = tempfile::tempdir()?;
    let layout = r#"{"format": 1, "name": "sheets", "title": "Datasheets",
        "parts": [{"part": "table", "id": "sheets", "at": "/rows", "key": "part", "columns": [
            {"id": "part", "title": "Part", "kind": "text"},
            {"id": "link", "title": "Link in the file", "kind": "link"}]}]}"#;
    std::fs::write(
        dir.path().join(ITEMS_FILE),
        json!({"title": "KiCad import", "layouts": {"sheets": layout}}).to_string(),
    )?;
    let item = Request::Item {
        id: 1,
        layout: "sheets".into(),
        data: json!({"rows": [{"part": "J1 Pads",
            "link": {"$ref": "blob:2", "at": "/parts/0/datasheet_url"}}]})
        .to_string(),
        waits: Waits::No,
        place: "chat".into(),
    };
    let record = serde_json::to_string(&row(1, Event::Resume, vec![item]))? + "\n";
    std::fs::write(dir.path().join(RECORD_FILE), record)?;
    std::fs::write(
        dir.path().join(RUN_FILE),
        json!({"on": {}, "run": {"blobs": {"next": 3, "held": {
            "blob:2": {"parts": [{"datasheet_url": "https://docs.example.com/exp2.pdf"}]}}}}})
        .to_string(),
    )?;
    let mut blocks = RunBlocks::default();
    let key = blocks.add(RunBlock::from_folder(dir.path())?);
    if let Some(block) = blocks.get_mut(key) {
        block.folded = Some(false);
    }
    let ctx = egui::Context::default();
    sparksmith_ui::fonts::setup_bundled_fonts(&ctx);
    ctx.enable_accesskit();
    let engine = sparksmith_core::Engine::default();
    let input = || egui::RawInput {
        screen_rect: Some(egui::Rect::from_min_size(
            egui::Pos2::ZERO,
            egui::vec2(900.0, 900.0),
        )),
        ..Default::default()
    };
    crate::test_frame::run(&ctx, input(), |ui| blocks.show_key(ui, key, &engine));
    let out = crate::test_frame::run(&ctx, input(), |ui| blocks.show_key(ui, key, &engine));
    let nodes: Vec<(egui::accesskit::Role, String)> = out
        .platform_output
        .accesskit_update
        .map(|u| {
            u.nodes
                .iter()
                .map(|(_, n)| (n.role(), n.label().unwrap_or_default().to_owned()))
                .collect()
        })
        .unwrap_or_default();
    let links: Vec<&str> = nodes
        .iter()
        .filter(|(role, _)| *role == egui::accesskit::Role::Link)
        .map(|(_, name)| name.as_str())
        .collect();
    assert_eq!(links, ["Link in the file: docs.example.com"], "{nodes:?}");
    assert!(
        !nodes.iter().any(|(_, name)| name.contains("$ref")),
        "no handle is shown: {nodes:?}"
    );
    Ok(())
}

/// While a call of the run waits for the window, the block's line says so
/// from the run's state, and goes back to running once the window is free.
#[test]
fn a_run_waiting_for_the_window_says_so_and_goes_on() {
    let mut block = RunBlock::new("Part design");
    assert_eq!(block.line(), "running");
    block.window = Some("A file operation or file question is open in the window".into());
    assert_eq!(
        block.line(),
        "waiting for you to answer the window's question"
    );
    block.window = None;
    assert_eq!(block.line(), "running");
}

#[test]
fn read_picture_enforces_png_dimension_limits() -> Fallible {
    use base64::Engine as _;
    use image::ImageEncoder as _;

    let encode_png = |width: u32, height: u32| -> Result<String, Box<dyn std::error::Error>> {
        let mut png = Vec::new();
        let pixels = vec![0u8; (width as usize) * (height as usize) * 4];
        image::codecs::png::PngEncoder::new(&mut png).write_image(
            &pixels,
            width,
            height,
            image::ExtendedColorType::Rgba8,
        )?;
        Ok(base64::engine::general_purpose::STANDARD.encode(png))
    };

    let dir = tempfile::tempdir()?;
    let run_file = dir.path().join(RUN_FILE);

    let ok_png = encode_png(4, 4)?;
    let oversized_png = encode_png(MAX_PICTURE_DIM + 1, 1)?;
    std::fs::write(
        &run_file,
        json!({"on": {}, "run": {"blobs": {"next": 3, "held": {
            "blob:ok": {"media_type": "image/png", "title": "Small", "data": ok_png},
            "blob:big": {"media_type": "image/png", "title": "Oversized", "data": oversized_png}
        }}}})
        .to_string(),
    )?;

    let (img, title) = read_picture(&run_file, "blob:ok")?;
    assert_eq!(img.size, [4, 4]);
    assert_eq!(title, "Small");

    let err = read_picture(&run_file, "blob:big").err();
    assert!(
        err.is_some(),
        "PNG wider than {MAX_PICTURE_DIM}px must be rejected"
    );
    Ok(())
}

/// Locked Partmaker `part.publish` contract:
/// (a) Clean `part.publish` (`keep.evidence` empty, `publish.evidence` has
///     `Source::Check` summary + `library.review_check` accepted) renders NO
///     warning callout and shows `"Review accepted"` + `Recommended` on `publish`.
/// (b) Warning `part.publish` (`keep.evidence` has `footprint.mask_web` and
///     `pin.electrical_conflict`, `publish.evidence` has `Source::Check` summary)
///     renders ONLY the `keep` warnings (with codes, locations, and quotes)
///     inside a high-contrast warning callout, marks `keep` as `Recommended`,
///     styles `publish` with caution, and never clips across narrow and wide
///     columns in both Dark and Light themes.
#[test]
fn part_publish_decide_card_clean_and_warning_contract_in_both_themes() -> Fallible {
    use crate::kit::text::tests::{Screen, painted};

    let engine = sparksmith_core::Engine::default();

    // (a) Clean part.publish: keep.evidence is empty; publish.evidence carries Source::Check summary.
    let clean_decision: Decision = serde_json::from_value(json!({
        "id": "part/publish",
        "kind": "part.publish",
        "question": "Publish EXR-8SOIC by Exemplar Devices to the project's library?",
        "candidates": [
            {
                "value": "publish",
                "title": "Ready to publish 5 new component revisions",
                "evidence": [
                    {
                        "source": "check",
                        "reference": "component.check",
                        "page": 0,
                        "location": "the publish set",
                        "quote": "publishable: 5 new revisions — component r1, symbol r1, package r1, footprint r1, part r1"
                    },
                    {
                        "source": "check",
                        "reference": "library.review_check",
                        "page": 0,
                        "location": "",
                        "quote": "accepted"
                    }
                ]
            },
            {
                "value": "keep",
                "title": "Keep as drafts, unpublished",
                "evidence": []
            }
        ],
        "status": "person"
    }))?;
    let mut clean_block = RunBlock::new("Part design");
    clean_block.apply(&row(
        1,
        Event::Resume,
        vec![Request::Decide {
            id: 8,
            decision: clean_decision,
            recommended: "publish".into(),
        }],
    ));
    clean_block.set_waiting(&[8]);
    let clean_gate = clean_block
        .waiting_publish()
        .ok_or("clean waiting publish gate missing")?;
    assert_eq!(clean_gate.recommended, "publish");
    assert!(
        clean_gate.warnings.is_empty(),
        "clean part.publish with empty keep.evidence must produce zero warnings: {:?}",
        clean_gate.warnings
    );

    let mut clean_blocks = RunBlocks::default();
    let clean_key = clean_blocks.add(clean_block);
    let screen = Screen::new(egui::vec2(360.0, 700.0));
    let out = screen.run(vec![], |ui| {
        clean_blocks.show_key(ui, clean_key, &engine);
    });
    let clean_texts: Vec<String> = painted(&out).into_iter().map(|(t, ..)| t).collect();
    assert!(
        !clean_texts
            .iter()
            .any(|t| t.contains("Unresolved review warnings")),
        "clean part.publish must NOT render a warning callout: {clean_texts:?}"
    );
    assert!(
        clean_texts.iter().any(|t| t.contains("Review accepted")),
        "clean part.publish must show Review accepted: {clean_texts:?}"
    );
    assert!(
        clean_texts.iter().any(|t| t.contains("Recommended")),
        "clean part.publish must mark publish as Recommended: {clean_texts:?}"
    );

    // (b) Warning part.publish: keep.evidence has ONLY warnings; publish.evidence has Source::Check summary.
    let warn_decision: Decision = serde_json::from_value(json!({
        "id": "part/publish",
        "kind": "part.publish",
        "question": "Publish EXR-16QFN by Exemplar Devices to the project's library?",
        "candidates": [
            {
                "value": "publish",
                "title": "Publish with warnings",
                "evidence": [
                    {
                        "source": "check",
                        "reference": "component.check",
                        "page": 0,
                        "location": "the publish set",
                        "quote": "publishable: 5 new revisions — component r1, symbol r1, package r1, footprint r1, part r1"
                    },
                    {
                        "source": "check",
                        "reference": "library.review_check",
                        "page": 0,
                        "location": "",
                        "quote": "accepted"
                    }
                ]
            },
            {
                "value": "keep",
                "title": "Keep drafts for review",
                "evidence": [
                    {
                        "source": "check",
                        "reference": "footprint.mask_web",
                        "page": 0,
                        "location": "draft 26 (14 occurrences)",
                        "quote": "solder mask web between pads 3 and 4 is 0.06 mm"
                    },
                    {
                        "source": "rule",
                        "reference": "pin.electrical_conflict",
                        "page": 0,
                        "location": "pin 7",
                        "quote": "open-drain output paired with push-pull driver on net SDA"
                    }
                ]
            }
        ],
        "status": "person"
    }))?;

    let mut warn_block = RunBlock::new("Part design");
    warn_block.apply(&row(
        1,
        Event::Resume,
        vec![Request::Decide {
            id: 9,
            decision: warn_decision,
            recommended: "keep".into(),
        }],
    ));
    warn_block.set_waiting(&[9]);

    let gate = warn_block
        .waiting_publish()
        .ok_or("waiting publish gate missing")?;
    assert_eq!(gate.recommended, "keep");
    assert_eq!(
        gate.warnings,
        vec![
            "footprint.mask_web \u{00b7} draft 26 (14 occurrences) \u{2014} solder mask web between pads 3 and 4 is 0.06 mm".to_owned(),
            "pin.electrical_conflict \u{00b7} pin 7 \u{2014} open-drain output paired with push-pull driver on net SDA".to_owned(),
        ],
        "warning part.publish must extract ONLY keep.evidence preserving code, location, and quote"
    );

    let mut blocks = RunBlocks::default();
    let key = blocks.add(warn_block);

    // Verify both Dark and Light themes at narrow (1280x800 column = 320px)
    // and desktop (1920x1080 column = 440px) widths with zero clipping.
    for dark in [false, true] {
        sparksmith_ui::theme::set_dark(dark);
        for width in [320.0_f32, 440.0_f32] {
            let screen = Screen::new(egui::vec2(width, 900.0));
            let out = screen.run(vec![], |ui| {
                blocks.show_key(ui, key, &engine);
            });
            let items = painted(&out);
            let texts: Vec<String> = items.iter().map(|(t, ..)| t.clone()).collect();
            for expected in [
                "Unresolved review warnings",
                "footprint.mask_web",
                "draft 26 (14 occurrences)",
                "solder mask web between pads 3 and 4 is 0.06 mm",
                "pin.electrical_conflict",
                "pin 7",
                "open-drain output paired with push-pull driver on net SDA",
                "Keep drafts for review",
                "Recommended",
                "Publishes with warnings",
                "Review & Publish…",
                "Choose",
            ] {
                assert!(
                    texts.iter().any(|t| t.contains(expected)),
                    "dark={dark} width={width}: missing {expected:?} in {texts:?}"
                );
            }
            // No misleading green "Review accepted" badge when warnings exist.
            assert!(
                !texts.iter().any(|t| t.contains("Review accepted")),
                "dark={dark} width={width}: must not show Review accepted alongside warnings"
            );
            // Zero horizontal clipping past the column right edge.
            for (text, rect, ..) in &items {
                assert!(
                    rect.right() <= width + 1.0,
                    "dark={dark} width={width}: clipped text {text:?} right={} > {width}",
                    rect.right()
                );
            }
        }
    }
    sparksmith_ui::theme::set_dark(false);
    Ok(())
}
