//! The generator gallery (slice D1): rows from `library.generators`, one
//! form for every generator, the regenerate rule (G15) visible where it
//! applies, and a working set's package taken from a generator in one
//! command.
use super::*;
use crate::generators::test_shelf;
use egui::{Pos2, Rect};
use sparksmith_core::library::generated::GeneratorScope;
use sparksmith_core::{Evaluators, LibraryCommand};

type TestResult = Result<(), Box<dyn std::error::Error>>;

fn context() -> egui::Context {
    let ctx = egui::Context::default();
    sparksmith_ui::fonts::setup_bundled_fonts(&ctx);
    ctx
}

fn engine() -> Engine {
    let mut engine = Engine::profiled().unwrap_or_default();
    engine.set_generators(sparksmith_automation::session::generators::fixture_runtime());
    engine
}

/// One frame of the sheet: its texts and the command it sent.
fn frame(
    ctx: &egui::Context,
    gallery: &mut GeneratorGallery,
    engine: &Engine,
    events: Vec<egui::Event>,
) -> (Vec<String>, Option<Operation>) {
    frame_of(ctx, gallery, engine, events, 900.0)
}

/// [`frame`] on a screen `height` points tall.
fn frame_of(
    ctx: &egui::Context,
    gallery: &mut GeneratorGallery,
    engine: &Engine,
    events: Vec<egui::Event>,
    height: f32,
) -> (Vec<String>, Option<Operation>) {
    let mut sent = None;
    let output = crate::test_frame::run(
        ctx,
        egui::RawInput {
            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, vec2(1400.0, height))),
            events,
            ..Default::default()
        },
        |ui| sent = gallery.show(ui.ctx(), engine),
    );
    fn walk(shape: &egui::Shape, out: &mut Vec<String>) {
        match shape {
            egui::Shape::Text(text) => out.push(text.galley.job.text.clone()),
            egui::Shape::Vec(shapes) => shapes.iter().for_each(|s| walk(s, out)),
            _ => {}
        }
    }
    let mut texts = Vec::new();
    for shape in &output.shapes {
        walk(&shape.shape, &mut texts);
    }
    (texts, sent)
}

/// One frame `width` x `height` points: each text with whether it was cut
/// short, and whether it painted a refusal's error fill.
fn painted(
    ctx: &egui::Context,
    gallery: &mut GeneratorGallery,
    engine: &Engine,
    width: f32,
    height: f32,
) -> (Vec<(String, bool)>, bool) {
    let output = crate::test_frame::run(
        ctx,
        egui::RawInput {
            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, vec2(width, height))),
            ..Default::default()
        },
        |ui| {
            gallery.show(ui.ctx(), engine);
        },
    );
    fn walk(shape: &egui::Shape, texts: &mut Vec<(String, bool)>, fill: &mut bool) {
        match shape {
            egui::Shape::Text(text) => {
                texts.push((text.galley.job.text.clone(), text.galley.elided));
            }
            egui::Shape::Rect(rect) => *fill |= rect.fill == Tokens::get().form_error_fill,
            egui::Shape::Vec(shapes) => shapes.iter().for_each(|s| walk(s, texts, fill)),
            _ => {}
        }
    }
    let (mut texts, mut fill) = (Vec::new(), false);
    for shape in &output.shapes {
        walk(&shape.shape, &mut texts, &mut fill);
    }
    (texts, fill)
}

fn enter() -> egui::Event {
    egui::Event::Key {
        key: egui::Key::Enter,
        physical_key: None,
        pressed: true,
        repeat: false,
        modifiers: egui::Modifiers::NONE,
    }
}

/// Frames until the part is made: the command the sheet sends, or why it
/// shows the part was not made.
fn made(
    ctx: &egui::Context,
    gallery: &mut GeneratorGallery,
    engine: &Engine,
) -> Result<Operation, Box<dyn std::error::Error>> {
    let started = std::time::Instant::now();
    while started.elapsed() < generators::TEST_PATIENCE {
        if let (_, Some(operation)) = frame(ctx, gallery, engine, vec![]) {
            return Ok(operation);
        }
        let open = gallery.open.as_ref().ok_or("the sheet closed")?;
        if open.making.is_none() {
            let why = open.refusal.as_deref();
            return Err(format!("nothing is being made: {why:?}").into());
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    Err(format!("nothing was made in {:?}", generators::TEST_PATIENCE).into())
}

fn apply(engine: &mut Engine, operation: Operation) -> TestResult {
    engine.apply_hosted(engine.revision(), operation, Evaluators::default())?;
    Ok(())
}

#[test]
fn every_generator_lists_its_values_and_its_presets() -> TestResult {
    let offers = test_shelf().offers().ok_or("the shipped generators")?;
    let ids: Vec<&str> = offers.iter().map(|o| o.description.id.as_str()).collect();
    for id in [
        "chip",
        "grid",
        "gull-wing",
        "header",
        "module",
        "molded",
        "no-lead",
        "tabbed",
        "tht",
    ] {
        assert!(ids.contains(&id), "{id} ships: {ids:?}");
    }
    let all = rows(&offers, None, "");
    let custom = all.iter().filter(|r| r.preset.is_none()).count();
    assert_eq!(custom, offers.len(), "a custom row per generator");
    let presets: usize = offers.iter().map(|o| o.summary.presets.len()).sum();
    assert_eq!(all.len(), (custom + presets).min(ROWS));
    let qfn = rows(&offers, None, "qfn-16");
    assert!(
        !qfn.is_empty() && qfn.iter().all(|r| r.generator == "no-lead"),
        "{qfn:?}"
    );
    // VM run 8: the module generator's presets are offered, not only its
    // custom values.
    for text in ["wroom", "module"] {
        let found = rows(&offers, None, text);
        assert!(
            found
                .iter()
                .any(|r| r.preset.is_some() && r.name.contains("WROOM-3")),
            "{text}: {found:?}"
        );
    }
    let chip = rows(&offers, Some("chip"), "0603");
    assert!(
        chip.iter().all(|r| r.generator == "chip") && chip.len() >= 4,
        "{chip:?}"
    );
    Ok(())
}

/// GUI check 1, F8: a size code reads as imperial. The parts of that size
/// come first and the first is selected; a part that has the code only as
/// its metric name is still listed, after them.
#[test]
fn a_size_code_ranks_the_imperial_size_first() -> TestResult {
    let _context = sparksmith_core::library::standards::Context::fixture()?.enter();
    let offers = test_shelf().offers().ok_or("the shipped generators")?;
    for (code, metric_name_of) in [("0603", "0201"), ("0402", "01005")] {
        for text in [
            code.to_owned(),
            format!("{code} resistor"),
            format!("chip {code}"),
        ] {
            let found = rows(&offers, None, &text);
            let at = |key: &str| {
                found
                    .iter()
                    .position(|r| r.preset.as_deref() == Some(key))
                    .ok_or(format!("{text}: no {key} in {found:?}"))
            };
            let imperial = at(&format!("resistor-{code}"))?;
            let metric = at(&format!("resistor-{metric_name_of}"))?;
            assert!(imperial < metric, "{text}: {found:?}");
            assert!(!found[0].metric_only, "{text}: {found:?}");
            let first_metric = found.iter().position(|r| r.metric_only);
            let last_imperial = found.iter().rposition(|r| !r.metric_only);
            assert!(first_metric > last_imperial, "{text}: {found:?}");
        }
    }
    // Codes that are no part's metric name, and a text that says metric.
    for (text, key) in [
        ("0805", "resistor-0805"),
        ("1206", "resistor-1206"),
        ("01005", "resistor-01005"),
    ] {
        let found = rows(&offers, None, text);
        assert!(
            found.iter().any(|r| r.preset.as_deref() == Some(key)),
            "{text}: {found:?}"
        );
        assert!(!found.iter().any(|r| r.metric_only), "{text}: {found:?}");
    }
    let metric = rows(&offers, None, "0603 metric");
    assert!(
        metric
            .iter()
            .any(|r| r.preset.as_deref() == Some("resistor-0201") && !r.metric_only),
        "{metric:?}"
    );
    Ok(())
}

/// Typed a digit at a time, the code ends on the imperial size, though
/// "06" put the 0201 first; a row a person chose stays.
#[test]
fn typing_a_size_code_selects_the_imperial_size() -> TestResult {
    let _context = sparksmith_core::library::standards::Context::fixture()?.enter();
    let offers = test_shelf().offers().ok_or("the shipped generators")?;
    let mut gallery = GeneratorGallery::default();
    gallery.set_shelf(&test_shelf());
    gallery.open_new();
    let type_code = |gallery: &mut GeneratorGallery, code: &str| {
        for n in 1..=code.len() {
            if let Some(open) = &mut gallery.open {
                open.query = code[..n].to_owned();
            }
            gallery.refresh(&offers);
        }
        let row = gallery.open.as_ref().and_then(|o| o.row().cloned());
        row.map(|r| (r.name, r.metric_only))
    };
    for code in ["0603", "0402", "0805"] {
        let (name, metric) = type_code(&mut gallery, code).ok_or("a row")?;
        assert!(!metric && name.contains(code), "{code}: {name}");
        assert!(
            !name.contains(&format!("({code} metric)")),
            "{code}: {name}"
        );
    }
    // The 0201, chosen by hand, stays through the same search.
    if let Some(open) = &mut gallery.open {
        open.query = "0603".to_owned();
    }
    gallery.refresh(&offers);
    let open = gallery.open.as_mut().ok_or("open")?;
    open.highlighted = open
        .rows
        .iter()
        .position(|r| r.metric_only)
        .ok_or("a metric row")?;
    open.chosen = true;
    open.moved(&offers);
    let held = open.kept.clone();
    open.query = "0603 ".to_owned();
    gallery.refresh(&offers);
    assert_eq!(gallery.open.as_ref().and_then(|o| o.kept.clone()), held);
    Ok(())
}

/// The form is the description's: every parameter of every generator
/// has a row, by its label, and a preset fills its values.
#[test]
fn one_form_shows_every_generators_parameters() -> TestResult {
    let ctx = context();
    let engine = engine();
    let shelf = test_shelf();
    let offers = shelf.offers().ok_or("the shipped generators")?;
    for offer in offers.iter() {
        let mut gallery = GeneratorGallery::default();
        gallery.set_shelf(&shelf);
        let preset = offer.summary.presets.first().map(|p| p.key.clone());
        let request = MakeRequest {
            generator: offer.description.id.clone(),
            preset: preset.clone(),
            params: Default::default(),
            name: None,
            values: Vec::new(),
        };
        gallery.open_on(&request, String::new(), false);
        frame_of(&ctx, &mut gallery, &engine, vec![], 6000.0);
        let (texts, _) = frame_of(&ctx, &mut gallery, &engine, vec![], 6000.0);
        let id = &offer.description.id;
        let values = gallery
            .open
            .as_ref()
            .and_then(|o| o.values.clone())
            .ok_or("values")?;
        assert_eq!(values.preset, preset, "{id}");
        // The primary values up front, 2 to 6 of them; the rest folded
        // under the advanced section.
        let (primary, advanced) = generator_form::form_params(offer, &values);
        assert!(
            (2..=6).contains(&primary.len()),
            "{id}: {} primary values: {:?}",
            primary.len(),
            primary.iter().map(|p| &p.key).collect::<Vec<_>>()
        );
        for param in &primary {
            assert!(
                texts.contains(&param.label),
                "{id}: {}: {texts:?}",
                param.label
            );
        }
        for param in advanced
            .iter()
            .filter(|a| !primary.iter().any(|p| p.label == a.label))
        {
            assert!(
                !texts.contains(&param.label),
                "{id}: {} shown folded",
                param.label
            );
        }
        if !advanced.is_empty() {
            assert!(
                texts.contains(&"ADVANCED GEOMETRY".to_owned()),
                "{id}: {texts:?}"
            );
        }
        // Opened, on a tall enough sheet every shown parameter's label shows.
        if let Some(values) = gallery.open.as_mut().and_then(|o| o.values.as_mut()) {
            values.reveal_advanced = true;
        }
        frame_of(&ctx, &mut gallery, &engine, vec![], 9000.0);
        let (texts, _) = frame_of(&ctx, &mut gallery, &engine, vec![], 9000.0);
        let all = primary.len() + advanced.len();
        let labels = primary
            .iter()
            .chain(advanced.iter())
            .filter(|p| texts.contains(&p.label))
            .count();
        assert_eq!(labels, all, "{id}: {labels} of {all} labels: {texts:?}");
    }
    Ok(())
}

/// G15 in the form: the part a version made is held (nothing changes); a
/// newer version offers making its next revision; an older one is refused
/// with the reason, its primary disabled.
#[test]
fn the_regenerate_rule_shows_where_it_applies() -> TestResult {
    let ctx = context();
    let mut engine = engine();
    let shelf = test_shelf();
    let chip = shelf.offer("chip").ok_or("the chip generator")?;
    let request = MakeRequest {
        generator: "chip".into(),
        preset: Some("resistor-0603".into()),
        params: Default::default(),
        name: Some("Chip resistor 0603 (1608 metric)".into()),
        values: Vec::new(),
    };
    let operation = generators::command(&engine, &request, Into::Part(GeneratorScope::Component))?;
    apply(&mut engine, operation)?;

    let with_version = |version: u32| {
        let offers: Vec<Offer> = shelf
            .offers()
            .map(|o| o.to_vec())
            .unwrap_or_default()
            .into_iter()
            .map(|mut o| {
                if o.description.id == "chip" {
                    o.summary.version = version;
                    o.description = o.summary.description();
                }
                o
            })
            .collect();
        Shelf::with(offers)
    };
    let shown = |shelf: &Shelf| -> Result<Vec<String>, Box<dyn std::error::Error>> {
        let mut gallery = GeneratorGallery::default();
        gallery.set_shelf(shelf);
        gallery.open_on(&request, String::new(), false);
        frame(&ctx, &mut gallery, &engine, vec![]);
        Ok(frame(&ctx, &mut gallery, &engine, vec![]).0)
    };
    let version = chip.summary.version;
    let same = shown(&shelf)?;
    assert!(same.iter().any(|t| t == "Open component"), "{same:?}");
    assert!(
        same.iter().any(|t| t.contains("nothing changes")),
        "{same:?}"
    );

    let newer = shown(&with_version(version + 1))?;
    let again = format!("Make again (version {})", version + 1);
    assert!(newer.contains(&again), "{newer:?}");
    assert!(
        newer.iter().any(|t| t.contains("makes its next revision")),
        "{newer:?}"
    );

    let older = shown(&with_version(version - 1))?;
    assert!(
        older.iter().any(|t| t.contains("never downgrades")),
        "{older:?}"
    );
    let mut gallery = GeneratorGallery::default();
    gallery.set_shelf(&with_version(version - 1));
    gallery.open_on(&request, String::new(), false);
    frame(&ctx, &mut gallery, &engine, vec![]);
    frame(&ctx, &mut gallery, &engine, vec![enter()]);
    assert!(
        gallery.open.as_ref().is_some_and(|o| o.making.is_none()),
        "refused: nothing is made"
    );
    Ok(())
}

/// A new component from a preset: Enter makes it, the sheet sends one
/// `library.generate`, and the made component is handed to the host.
#[test]
fn create_makes_the_part_and_hands_it_over() -> TestResult {
    let ctx = context();
    let mut engine = engine();
    let mut gallery = GeneratorGallery::default();
    gallery.set_shelf(&test_shelf());
    gallery.open_new();
    frame(&ctx, &mut gallery, &engine, vec![]);
    frame(
        &ctx,
        &mut gallery,
        &engine,
        vec![egui::Event::Text("sot-23-5".into())],
    );
    let (texts, _) = frame(&ctx, &mut gallery, &engine, vec![]);
    assert!(texts.iter().any(|t| t == "Create component"), "{texts:?}");
    frame(&ctx, &mut gallery, &engine, vec![enter()]);
    let operation = made(&ctx, &mut gallery, &engine)?;
    assert!(matches!(
        operation,
        Operation::Library(LibraryCommand::Generate(_))
    ));
    // E2E run 10, finding 5: while the part is made and applied the form
    // is busy, not refused: a neutral row, never the red refusal box.
    let (texts, error_fill) = painted(&ctx, &mut gallery, &engine, 1400.0, 900.0);
    assert!(
        texts.iter().any(|(t, _)| t == "Waiting for the engine…"),
        "{texts:?}"
    );
    assert!(!error_fill, "a busy form paints no refusal");
    apply(&mut engine, operation)?;
    frame(&ctx, &mut gallery, &engine, vec![]);
    let created = gallery.take_created().ok_or("handed over")?;
    let component = engine
        .project()
        .library
        .latest_components()
        .into_iter()
        .find(|c| c.id == created)
        .ok_or("published")?;
    assert!(
        component.meta.name.contains("SOT-23-5"),
        "{}",
        component.meta.name
    );
    assert!(!gallery.is_open());
    Ok(())
}

/// E2E run 9, finding 2: a value the module refuses (the ground array
/// turned 30°) is marked in the module's words while the form is open,
/// before Create, and Create makes nothing while it stands.
#[test]
fn a_value_the_module_refuses_is_marked_before_create() -> TestResult {
    let ctx = context();
    let engine = engine();
    let mut gallery = GeneratorGallery::default();
    gallery.set_shelf(&test_shelf());
    let mut params = sparksmith_core::library::generated::GeneratorParams::new();
    params.insert(
        "ground_rotation".into(),
        sparksmith_core::library::generated::ParamValue::Int(30_000),
    );
    let request = MakeRequest {
        generator: "module".into(),
        preset: Some("module-esp32-s31-wroom-3".into()),
        params,
        name: None,
        values: Vec::new(),
    };
    gallery.open_on(&request, String::new(), false);
    let message =
        "The ground array is turned 30°; the module's part files turn it by a multiple of 45°.";
    // The banner names the field by its label, never its key.
    let label = test_shelf()
        .offer("module")
        .and_then(|o| {
            o.summary
                .params
                .iter()
                .find(|p| p.key == "ground_rotation")
                .map(|p| p.label.clone())
        })
        .ok_or("the ground rotation's label")?;
    let banner = format!("{label}: {message}");
    let mut marked = false;
    for _ in 0..600 {
        let (texts, _) = frame(&ctx, &mut gallery, &engine, vec![]);
        if texts.iter().any(|t| t == message) {
            marked = true;
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    assert!(marked, "the module's refusal is marked before Create");
    // E2E run 10, finding 6: at 1024 x 560 the sentence is read whole,
    // under the field and in the banner, not cut.
    painted(&ctx, &mut gallery, &engine, 1024.0, 560.0);
    let (texts, _) = painted(&ctx, &mut gallery, &engine, 1024.0, 560.0);
    let shown: Vec<bool> = texts
        .iter()
        .filter(|(t, _)| t == message || *t == banner)
        .map(|(_, cut)| *cut)
        .collect();
    assert_eq!(shown, [false, false], "{texts:?}");
    assert!(texts.iter().any(|(t, _)| *t == banner), "{texts:?}");
    assert!(
        !texts.iter().any(|(t, _)| t.contains("ground_rotation")),
        "{texts:?}"
    );
    frame(&ctx, &mut gallery, &engine, vec![enter()]);
    for _ in 0..5 {
        let (_, sent) = frame(&ctx, &mut gallery, &engine, vec![]);
        assert!(sent.is_none(), "Create made nothing");
    }
    assert!(gallery.open.as_ref().is_some_and(|o| o.making.is_none()));
    Ok(())
}

/// E2E run 11, finding 3: a list of lengths reads in mm with its unit,
/// like every single length (never the stored nanometres), and each
/// section is captioned with the module's whole group name.
#[test]
fn list_lengths_read_in_mm_under_whole_group_captions() -> TestResult {
    let ctx = context();
    let engine = engine();
    let shelf = test_shelf();
    let offer = shelf.offer("module").ok_or("the module generator")?;
    let mut gallery = GeneratorGallery::default();
    gallery.set_shelf(&shelf);
    let request = MakeRequest {
        generator: "module".into(),
        preset: None,
        params: Default::default(),
        name: None,
        values: Vec::new(),
    };
    gallery.open_on(&request, String::new(), false);
    if let Some(values) = gallery.open.as_mut().and_then(|o| o.values.as_mut()) {
        values.reveal_advanced = true;
    }
    frame_of(&ctx, &mut gallery, &engine, vec![], 9000.0);
    let (texts, _) = frame_of(&ctx, &mut gallery, &engine, vec![], 9000.0);
    for row in ["-8.4 mm, -5.715 mm, 8.4 mm", "5.5 mm, -11.9 mm, -11.01 mm"] {
        assert!(texts.iter().any(|t| t == row), "{row}: {texts:?}");
    }
    assert!(
        !texts.iter().any(|t| t.contains("8400000")),
        "nanometres shown: {texts:?}"
    );
    let values = gallery
        .open
        .as_ref()
        .and_then(|o| o.values.clone())
        .ok_or("values")?;
    let (_, advanced) = generator_form::form_params(&offer, &values);
    let mut groups: Vec<&str> = advanced.iter().filter_map(|p| p.group.as_deref()).collect();
    groups.dedup();
    for group in groups {
        let caption = group.to_uppercase();
        assert!(texts.contains(&caption), "{caption}: {texts:?}");
    }
    Ok(())
}

#[test]
fn a_package_edit_during_generation_requires_a_fresh_replacement() -> TestResult {
    use sparksmith_core::library::{Definition, DraftEdit};
    let context = sparksmith_core::library::standards::Context::fixture()?;
    let _entered = context.enter();
    let ctx = self::context();
    let mut engine = Engine::demo()?;
    engine.set_generators(sparksmith_automation::session::generators::fixture_runtime());
    let footprint = engine
        .drafts()
        .items
        .iter()
        .find(|draft| matches!(draft.definition, Definition::Footprint(_)))
        .cloned()
        .ok_or("footprint draft")?;
    let Definition::Footprint(mut body) = footprint.definition else {
        return Err("expected a footprint".into());
    };
    let package = body.package.id;
    assert!(body.pads.len() >= 2);
    let mut gallery = GeneratorGallery::default();
    gallery.set_shelf(&test_shelf());
    gallery.open_package(&engine, package, footprint.id, "resistor 0603".into());
    frame(&ctx, &mut gallery, &engine, vec![]);
    gallery.review(true);
    gallery.submit(&ctx, &engine, Action::ReplacePackage);
    assert!(gallery.open.as_ref().is_some_and(|o| o.making.is_some()));

    body.pads.pop();
    let remaining = body.pads.len();
    apply(
        &mut engine,
        Operation::Library(LibraryCommand::Edit {
            edits: vec![DraftEdit {
                id: footprint.id,
                meta: footprint.meta,
                definition: Definition::Footprint(body),
            }],
        }),
    )?;
    let edited = engine.document().clone();
    let revision = engine.revision();
    // Enter in the frame that first learns of the edit cannot approve it.
    let (_, stale) = frame(&ctx, &mut gallery, &engine, vec![enter()]);
    assert!(stale.is_none());
    assert!(gallery.open.as_ref().is_some_and(|o| o.making.is_none()));
    assert_eq!(
        gallery.scope(),
        Some(&Scope::Package {
            draft: package,
            pads: remaining
        })
    );
    assert_eq!(engine.document(), &edited);
    assert_eq!(engine.revision(), revision);
    // An explicit retry from the refreshed preview uses the edited draft.
    gallery.submit(&ctx, &engine, Action::ReplacePackage);
    let replacement = made(&ctx, &mut gallery, &engine)?;
    assert!(
        matches!(&replacement, Operation::Library(LibraryCommand::PackageFromGenerator(p))
        if p.draft == package && p.replace)
    );
    apply(&mut engine, replacement)?;
    engine.undo()?;
    assert_eq!(engine.document(), &edited);
    Ok(())
}

/// Red when a part without pads is said to have a footprint like any other.
#[test]
fn a_made_kelvin_tie_says_it_has_no_pads() {
    let said = made_text("Kelvin tie", false, true);
    assert!(
        said.contains("no pads of its own") && said.contains("anchor"),
        "{said}"
    );
    assert!(!made_text("R 0603", false, false).contains("anchor"));
}

/// Red when the gallery's default (its primary, Enter or a double click)
/// changes the open component (BUG-S5-10: opened from the part editor on a
/// component with pads, the primary read "Replace package" and Enter
/// overwrote the open component's package, footprint and model).
#[test]
fn the_default_action_never_changes_the_open_component() {
    let draft = DefinitionId::default();
    let scopes = [
        Scope::NewComponent,
        Scope::Package { draft, pads: 0 },
        Scope::Package { draft, pads: 6 },
    ];
    for scope in &scopes {
        // Whatever the sheet was opened for, the primary makes a new
        // component, and Enter does the same.
        assert_eq!(buttons(scope, false).0, Action::Create, "{scope:?}");
        assert_eq!(
            enter_action(scope, false),
            Some(Action::Create),
            "{scope:?}"
        );
        // In the review, Enter confirms nothing: only the named button does.
        assert_eq!(
            enter_action(scope, true).filter(|a| *a != Action::Create),
            None
        );
    }
    // Taking the package is the secondary, and it only opens the review.
    assert_eq!(buttons(&scopes[0], false).1, None);
    assert_eq!(buttons(&scopes[2], false).1, Some(Action::ReviewPackage));
    // The review's primary names what it does; replacing pads is only
    // offered where there are pads, and Back leaves without a change.
    assert_eq!(
        buttons(&scopes[1], true),
        (Action::UsePackage, Some(Action::Back))
    );
    assert_eq!(
        buttons(&scopes[2], true),
        (Action::ReplacePackage, Some(Action::Back))
    );
    let said = review_text("SW EVQP2", 6);
    assert!(
        said.contains("Overwrites SW EVQP2")
            && said.contains("6 pads")
            && said.contains("3D model"),
        "{said}"
    );
    assert!(label(Action::Create, &scopes[2], None, false).contains("new component"));
}

/// Through the sheet: opened on the demo component's package (which has
/// pads), Enter makes a new component and leaves the package untouched;
/// the replacement is sent only from the review, and a stale confirm
/// outside it is ignored.
#[test]
fn enter_in_package_scope_makes_a_new_component() -> TestResult {
    use sparksmith_core::library::Definition;
    let context = sparksmith_core::library::standards::Context::fixture()?;
    let _entered = context.enter();
    let ctx = self::context();
    let mut engine = Engine::demo()?;
    engine.set_generators(sparksmith_automation::session::generators::fixture_runtime());
    let footprint = engine
        .drafts()
        .items
        .iter()
        .find(|draft| matches!(draft.definition, Definition::Footprint(_)))
        .cloned()
        .ok_or("footprint draft")?;
    let Definition::Footprint(body) = &footprint.definition else {
        return Err("expected a footprint".into());
    };
    let package = body.package.id;
    let mut gallery = GeneratorGallery::default();
    gallery.set_shelf(&test_shelf());
    gallery.open_package(&engine, package, footprint.id, "resistor 0603".into());
    // The sheet's first frame only sizes it.
    frame(&ctx, &mut gallery, &engine, vec![]);
    let (texts, _) = frame(&ctx, &mut gallery, &engine, vec![]);
    assert!(
        texts.iter().any(|t| t == "Create new component"),
        "{texts:?}"
    );
    assert!(!texts.iter().any(|t| t == "Replace package"), "{texts:?}");
    // A confirm outside the review does nothing.
    gallery.submit(&ctx, &engine, Action::ReplacePackage);
    assert!(gallery.open.as_ref().is_some_and(|o| o.making.is_none()));
    frame(&ctx, &mut gallery, &engine, vec![enter()]);
    let operation = made(&ctx, &mut gallery, &engine)?;
    assert!(
        matches!(&operation, Operation::Library(LibraryCommand::Generate(_))),
        "{operation:?}"
    );
    // The review names what would be overwritten before anything is sent.
    let mut gallery = GeneratorGallery::default();
    gallery.set_shelf(&test_shelf());
    gallery.open_package(&engine, package, footprint.id, "resistor 0603".into());
    frame(&ctx, &mut gallery, &engine, vec![]);
    gallery.review(true);
    let (texts, sent) = frame(&ctx, &mut gallery, &engine, vec![enter()]);
    assert!(sent.is_none());
    assert!(gallery.open.as_ref().is_some_and(|o| o.making.is_none()));
    assert!(
        texts.iter().any(|t| t.starts_with("Overwrites")),
        "{texts:?}"
    );
    assert!(texts.iter().any(|t| t == "Replace package"), "{texts:?}");
    Ok(())
}

/// The header of `rows` × `columns` at `pitch` nm from the shipped presets.
fn header_preset(
    rows: i64,
    columns: i64,
    pitch: i64,
) -> Result<String, Box<dyn std::error::Error>> {
    let offer = test_shelf().offer("header").ok_or("the header generator")?;
    let int =
        |p: &sparksmith_automation::session::generators::v1::Preset, k: &str| match p.params.get(k)
        {
            Some(sparksmith_automation::session::generators::v1::ParamValue::Int(v)) => Some(*v),
            _ => None,
        };
    offer
        .summary
        .presets
        .iter()
        .find(|p| {
            int(p, "rows") == Some(rows)
                && int(p, "columns") == Some(columns)
                && int(p, "pitch") == Some(pitch)
        })
        .map(|p| p.key.clone())
        .ok_or_else(|| format!("no {rows}x{columns} header preset").into())
}

/// Frames until the module's suggestions are in and it has checked the
/// values they give, with a preview of them when it makes the part.
fn settled(
    ctx: &egui::Context,
    gallery: &mut GeneratorGallery,
    engine: &Engine,
) -> Result<Vec<String>, Box<dyn std::error::Error>> {
    let started = std::time::Instant::now();
    while started.elapsed() < generators::TEST_PATIENCE {
        let (texts, _) = frame_of(ctx, gallery, engine, vec![], 3000.0);
        let open = gallery.open.as_ref().ok_or("the sheet closed")?;
        let request = open.values.as_ref().map(|v| v.request(None));
        let checked = open
            .checked
            .as_ref()
            .is_some_and(|(r, _)| Some(r) == request.as_ref());
        if open.deriving.is_none() && !open.derive_due && open.checking.is_none() && checked {
            return Ok(texts);
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    Err("the form did not settle".into())
}

fn int(value: i64) -> sparksmith_core::library::generated::ParamValue {
    sparksmith_core::library::generated::ParamValue::Int(value)
}

/// Edit `key` to `value` as the form does: pinned, and a change others
/// may derive from.
fn edit(
    gallery: &mut GeneratorGallery,
    key: &str,
    value: sparksmith_core::library::generated::ParamValue,
) {
    if let Some(open) = gallery.open.as_mut()
        && let Some(values) = open.values.as_mut()
    {
        values.params.insert(key.into(), value);
        values.pinned.insert(key.into());
        values.preset = None;
        open.derive_due = true;
    }
}

/// The founder's case: a 2×5 2.54 mm header made 2×14 at 1.27 mm by its
/// two primary values alone. The module derives the row pitch, pin side,
/// lands and body, so the part is made with no problem, its preview grows
/// to 28 pads, and the derived values are marked Auto.
#[test]
fn changing_columns_and_pitch_derives_a_valid_header() -> TestResult {
    let ctx = context();
    let engine = engine();
    let mut gallery = GeneratorGallery::default();
    gallery.set_shelf(&test_shelf());
    let preset = header_preset(2, 5, 2_540_000)?;
    gallery.open_on(
        &MakeRequest {
            generator: "header".into(),
            preset: Some(preset),
            params: Default::default(),
            name: None,
            values: Vec::new(),
        },
        String::new(),
        false,
    );
    settled(&ctx, &mut gallery, &engine)?;
    let open = gallery.open.as_ref().ok_or("open")?;
    assert_eq!(open.preview.as_ref().map(|(_, p)| p.pad_count), Some(10));
    edit(&mut gallery, "columns", int(14));
    edit(&mut gallery, "pitch", int(1_270_000));
    let texts = settled(&ctx, &mut gallery, &engine)?;
    assert_eq!(gallery.refused(), None, "the 2x14 1.27 mm header is made");
    let open = gallery.open.as_ref().ok_or("open")?;
    let values = open.values.as_ref().ok_or("values")?;
    assert_eq!(values.params.get("row_pitch"), Some(&int(1_270_000)));
    assert!(!values.pinned.contains("row_pitch"));
    let (made, preview) = open.preview.as_ref().ok_or("a preview")?;
    assert_eq!(
        Some(made),
        Some(&values.request(None)),
        "the preview is of these values"
    );
    assert_eq!(preview.pad_count, 28);
    assert!(texts.iter().any(|t| t == "Auto"), "{texts:?}");
    assert!(texts.iter().any(|t| t.ends_with("· 28 pads")), "{texts:?}");
    Ok(())
}

/// A derived value set by hand stays as set when what it follows changes,
/// until its ↺ Auto lets it follow again.
#[test]
fn a_value_set_by_hand_is_kept_until_it_follows_again() -> TestResult {
    let ctx = context();
    let engine = engine();
    let mut gallery = GeneratorGallery::default();
    gallery.set_shelf(&test_shelf());
    gallery.open_on(
        &MakeRequest {
            generator: "header".into(),
            preset: Some(header_preset(2, 5, 2_540_000)?),
            params: Default::default(),
            name: None,
            values: Vec::new(),
        },
        String::new(),
        false,
    );
    settled(&ctx, &mut gallery, &engine)?;
    edit(&mut gallery, "row_pitch", int(2_540_000));
    edit(&mut gallery, "pitch", int(2_000_000));
    settled(&ctx, &mut gallery, &engine)?;
    let values = gallery
        .open
        .as_ref()
        .and_then(|o| o.values.clone())
        .ok_or("values")?;
    assert_eq!(
        values.params.get("row_pitch"),
        Some(&int(2_540_000)),
        "pinned"
    );
    if let Some(values) = gallery.open.as_mut().and_then(|o| o.values.as_mut()) {
        values.reveal_advanced = true;
    }
    let texts = settled(&ctx, &mut gallery, &engine)?;
    assert!(texts.iter().any(|t| t == "↺ Auto"), "{texts:?}");
    // Following again takes the module's value.
    if let Some(open) = gallery.open.as_mut()
        && let Some(values) = open.values.as_mut()
    {
        values.pinned.remove("row_pitch");
        open.derive_due = true;
    }
    settled(&ctx, &mut gallery, &engine)?;
    let values = gallery
        .open
        .as_ref()
        .and_then(|o| o.values.clone())
        .ok_or("values")?;
    assert_eq!(values.params.get("row_pitch"), Some(&int(2_000_000)));
    Ok(())
}

/// The bottom-entry socket's own fields show only for that style; switched
/// to it, they show and the derived socket is made.
#[test]
fn socket_fields_show_only_for_the_style_that_uses_them() -> TestResult {
    let ctx = context();
    let engine = engine();
    let shelf = test_shelf();
    let offer = shelf.offer("header").ok_or("the header generator")?;
    let label = |key: &str| {
        offer
            .summary
            .params
            .iter()
            .find(|p| p.key == key)
            .map(|p| p.label.clone())
            .unwrap_or_default()
    };
    let smd = [
        "land_width",
        "land_span",
        "mating_hole",
        "tail_span",
        "standoff",
    ];
    let mut gallery = GeneratorGallery::default();
    gallery.set_shelf(&shelf);
    gallery.open_on(
        &MakeRequest {
            generator: "header".into(),
            preset: Some(header_preset(2, 5, 2_540_000)?),
            params: Default::default(),
            name: None,
            values: Vec::new(),
        },
        String::new(),
        false,
    );
    if let Some(values) = gallery.open.as_mut().and_then(|o| o.values.as_mut()) {
        values.reveal_advanced = true;
    }
    let texts = settled(&ctx, &mut gallery, &engine)?;
    for key in smd {
        assert!(!texts.contains(&label(key)), "{key} shown for a pin header");
    }
    edit(
        &mut gallery,
        "style",
        sparksmith_core::library::generated::ParamValue::Text("socket_smd_bottom".into()),
    );
    if let Some(values) = gallery.open.as_mut().and_then(|o| o.values.as_mut()) {
        values.reveal_advanced = true;
    }
    settled(&ctx, &mut gallery, &engine)?;
    let texts = settled(&ctx, &mut gallery, &engine)?;
    for key in smd {
        assert!(
            texts.contains(&label(key)),
            "{key} hidden for the SMD socket: {texts:?}"
        );
    }
    assert!(
        !texts.contains(&label("pin_above")),
        "a socket has no pin above"
    );
    assert_eq!(gallery.refused(), None, "the derived SMD socket is made");
    Ok(())
}
