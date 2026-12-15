//! The Design rules panel: live per-field overrides with reset, the
//! previewed profile switch as one undo step, saving the rules as a user
//! profile, and "Show rule" from a board finding.
use super::super::Tool;
use super::*;
use egui::{Pos2, Shape};
use sparksmith_core::Engine;
use sparksmith_core::diagnostics::FindingCode;
use sparksmith_core::rules::fixtures;
use sparksmith_ui::fonts;

type TestResult = Result<(), Box<dyn std::error::Error>>;

fn frame(
    editor: &mut PcbEditor,
    engine: &Engine,
    ctx: &egui::Context,
    events: Vec<egui::Event>,
) -> (egui::FullOutput, Option<Operation>) {
    let mut command = None;
    let output = crate::test_frame::run(
        ctx,
        egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                Pos2::ZERO,
                egui::vec2(700.0, 1400.0),
            )),
            events,
            ..Default::default()
        },
        |ui| {
            command = editor.subject_slot(ui, engine).output;
            let mark = refusal::take_mark(ui.ctx());
            ui.ctx()
                .data_mut(|d| d.insert_temp(egui::Id::unique("test-mark"), mark));
        },
    );
    (output, command)
}

fn marked(ctx: &egui::Context) -> Option<Origin> {
    ctx.data(|d| d.get_temp::<Option<Origin>>(egui::Id::unique("test-mark")))
        .flatten()
}

fn texts(output: &egui::FullOutput) -> Vec<String> {
    fn walk(shape: &Shape, out: &mut Vec<String>) {
        match shape {
            Shape::Vec(shapes) => shapes.iter().for_each(|s| walk(s, out)),
            Shape::Text(text) => out.push(text.galley.job.text.clone()),
            _ => {}
        }
    }
    let mut out = Vec::new();
    for shape in &output.shapes {
        walk(&shape.shape, &mut out);
    }
    out
}

/// Centres of every text equal to `label`.
fn positions(output: &egui::FullOutput, label: &str) -> Vec<Pos2> {
    fn walk(shape: &Shape, label: &str, out: &mut Vec<Pos2>) {
        match shape {
            Shape::Vec(shapes) => shapes.iter().for_each(|s| walk(s, label, out)),
            Shape::Text(text) if text.galley.job.text == label => {
                out.push(text.pos + text.galley.size() * 0.5);
            }
            _ => {}
        }
    }
    let mut out = Vec::new();
    for shape in &output.shapes {
        walk(&shape.shape, label, &mut out);
    }
    out
}

fn press(point: Pos2) -> Vec<egui::Event> {
    let button = |pressed| egui::Event::PointerButton {
        pos: point,
        button: egui::PointerButton::Primary,
        pressed,
        modifiers: egui::Modifiers::NONE,
    };
    vec![
        egui::Event::PointerMoved(point),
        button(true),
        button(false),
    ]
}

fn key(key: egui::Key, modifiers: egui::Modifiers) -> egui::Event {
    egui::Event::Key {
        key,
        physical_key: None,
        pressed: true,
        repeat: false,
        modifiers,
    }
}

/// Click the text `label` (the last of several, when `last`).
fn click(
    editor: &mut PcbEditor,
    engine: &Engine,
    ctx: &egui::Context,
    label: &str,
) -> Result<Option<Operation>, Box<dyn std::error::Error>> {
    let (output, _) = frame(editor, engine, ctx, vec![]);
    let point = *positions(&output, label)
        .first()
        .ok_or_else(|| format!("missing {label}"))?;
    Ok(frame(editor, engine, ctx, press(point)).1)
}

fn context() -> egui::Context {
    let ctx = egui::Context::default();
    fonts::setup_bundled_fonts(&ctx);
    ctx
}

fn library() -> Result<(tempfile::TempDir, ProfileLibrary), Box<dyn std::error::Error>> {
    let dir = tempfile::tempdir()?;
    let library = ProfileLibrary::new(
        dir.path().join(rule_profiles::PROFILES_DIR),
        sparksmith_io::shipped::ShippedLibrary::locate()?,
    );
    Ok((dir, library))
}

/// An empty project whose profile was removed, as a file that lost its
/// profile opens: no new project is like this.
fn unprofiled() -> Result<Engine, Box<dyn std::error::Error>> {
    let mut file = Engine::profiled()?.to_file();
    file.project.rules = Default::default();
    Ok(Engine::from_file(file)?)
}

#[test]
fn commits_set_clear_or_skip_an_override() -> TestResult {
    use sparksmith_core::units::Nm;
    let mut rules = fixtures::rules()?;
    let key = RuleKey::MaskWebMin;
    let l_01 = Nm::from_mm_f64_rounded(0.1)?;
    let l_015 = Nm::from_mm_f64_rounded(0.15)?;
    assert!(
        commit_for(&rules, key, RuleValue::Length(l_01)).is_none(),
        "unchanged"
    );
    let Some(set) = commit_for(&rules, key, RuleValue::Length(l_015)) else {
        return Err("no override".into());
    };
    assert!(
        matches!(set, RulesCommand::SetOverride { key: k, value: RuleValue::Length(v) }
        if k == key && (v.to_mm_f64() - 0.15).abs() < 1e-12)
    );
    rules::apply(&mut rules, set)?;
    // Back to the profile value removes the override instead of storing it.
    assert!(matches!(
        commit_for(&rules, key, RuleValue::Length(l_01)),
        Some(RulesCommand::ClearOverride { .. })
    ));
    assert!(commit_for(&rules, key, RuleValue::Length(l_015)).is_none());
    assert_eq!(rules_summary(&rules), "Test prototype · 1 override");
    assert_eq!(rules_summary(&ProjectRules::default()), "No fab profile");
    assert!(
        commit_for(&ProjectRules::default(), key, RuleValue::Length(l_015)).is_none(),
        "no override without a profile"
    );
    Ok(())
}

#[test]
fn values_and_sources_read_as_text() -> TestResult {
    use sparksmith_core::units::{Angle, Nm};
    assert_eq!(value_text(RuleValue::Fraction(0.15)), "0.15");
    assert_eq!(
        value_text(RuleValue::Length(Nm::from_mm_f64_rounded(0.2)?)),
        "0.2 mm"
    );
    assert_eq!(
        value_text(RuleValue::Angle(Angle::from_degrees_f64_rounded(45.0)?)),
        "45°"
    );
    assert_eq!(value_text(RuleValue::Ratio(None)), "Not checked");
    assert_eq!(value_text(RuleValue::Ratio(Some(10.0))), "10:1");
    // The etch checks are unset at 0, and say so.
    assert_eq!(
        rule_text(RuleKey::CopperAngleMin, RuleValue::Angle(Angle::ZERO)),
        "Not checked"
    );
    assert_eq!(
        rule_text(RuleKey::SliverWidthMin, RuleValue::Length(Nm::ZERO)),
        "Not checked"
    );
    assert_eq!(
        rule_text(
            RuleKey::CopperAngleMin,
            RuleValue::Angle(Angle::from_degrees_f64_rounded(90.0)?)
        ),
        "90°"
    );
    assert_eq!(
        rule_text(RuleKey::SilkEdgeClearance, RuleValue::Length(Nm::ZERO)),
        "0 mm"
    );
    assert_eq!(
        value_text(RuleValue::Connection(PadConnection::Thermal)),
        "Thermal relief"
    );
    assert_eq!(
        source_line(&fixtures::jlcpcb_example()?.source),
        "JLCPCB · PCB Manufacturing & Assembly Capabilities · read 2026-11-14"
    );
    // Every label the panel shows passes the message style check.
    for key in RuleKey::all() {
        let label = sentence(&key.label());
        assert!(
            sparksmith_core::issues::style::check(&label).is_empty(),
            "{label}"
        );
    }
    Ok(())
}

/// A board without a profile says so, and choosing one from the library
/// previews it and sets it as one undo step.
#[test]
fn a_board_without_a_profile_says_so_and_offers_the_library() -> TestResult {
    let mut engine = unprofiled()?;
    let ctx = context();
    let mut editor = PcbEditor::default();
    let (_dir, library) = library()?;
    library.create(&fixtures::jlcpcb_example()?)?;
    editor.open_rules_in(Some(library), None);
    let (output, _) = frame(&mut editor, &engine, &ctx, vec![]);
    let shown = texts(&output);
    assert!(
        shown
            .iter()
            .any(|t| t == "This board has no fab profile, so nothing is checked"),
        "{shown:?}"
    );
    assert!(click(&mut editor, &engine, &ctx, "Choose a profile…")?.is_none());
    assert!(click(&mut editor, &engine, &ctx, "JLCPCB 2-layer")?.is_none());
    assert_eq!(editor.subject(), Subject::Review);
    let switch = click(&mut editor, &engine, &ctx, "Switch to JLCPCB 2-layer")?
        .ok_or("Switch did nothing")?;
    engine.apply(engine.revision(), switch)?;
    assert_eq!(
        engine.project().rules.profile,
        Some(fixtures::jlcpcb_example()?)
    );
    engine.undo()?;
    assert!(engine.project().rules.profile.is_none(), "one undo step");
    Ok(())
}

/// Board card › Rules… docks the panel; a value typed into a field
/// commits once on Enter as one override, marked as that field's; the
/// row then offers Reset, which clears it; undo restores each step.
#[test]
fn a_field_commits_one_override_and_reset_clears_it() -> TestResult {
    let mut engine = Engine::demo()?;
    let ctx = context();
    let mut editor = PcbEditor::default();
    let (output, _) = frame(&mut editor, &engine, &ctx, vec![]);
    assert!(texts(&output).iter().any(|t| t == "Test prototype"));
    assert!(click(&mut editor, &engine, &ctx, "Board Settings…")?.is_none());
    assert!(click(&mut editor, &engine, &ctx, "Design rules")?.is_none());
    assert_eq!(editor.subject(), Subject::Dialog);
    let (dir, library) = library()?;
    editor.rules = Some(RulesPanel::new(Some(library), None));
    let (output, _) = frame(&mut editor, &engine, &ctx, vec![]);
    let shown = texts(&output);
    for expected in [
        "Design rules",
        "Min track width",
        "Test prototype · this board",
    ] {
        assert!(shown.iter().any(|t| t == expected), "{expected}: {shown:?}");
    }
    // The value field is the rightmost "0.05 mm" of the row (the profile
    // column shows the same value).
    let field = positions(&output, "0.05 mm")
        .into_iter()
        .max_by(|a, b| a.x.total_cmp(&b.x))
        .ok_or("no min track width field")?;
    frame(&mut editor, &engine, &ctx, press(field));
    let (_, none) = frame(
        &mut editor,
        &engine,
        &ctx,
        vec![
            key(egui::Key::A, egui::Modifiers::COMMAND),
            egui::Event::Text("0.08".into()),
        ],
    );
    assert!(none.is_none(), "nothing commits while typing");
    let (_, op) = frame(
        &mut editor,
        &engine,
        &ctx,
        vec![key(egui::Key::Enter, egui::Modifiers::NONE)],
    );
    let op = op.ok_or("Enter did not commit")?;
    let Operation::Rules(RulesCommand::SetOverride {
        key: RuleKey::TrackWidthMin,
        value: RuleValue::Length(width),
    }) = op
    else {
        return Err(format!("unexpected {op:?}").into());
    };
    assert!((width.to_mm_f64() - 0.08).abs() < 1e-12);
    assert_eq!(
        marked(&ctx),
        Some(Origin::Field(field_id(RuleKey::TrackWidthMin)))
    );
    let before = engine.revision();
    engine.apply(before, op)?;
    assert_eq!(engine.project().rules.overrides.len(), 1);
    let (output, again) = frame(&mut editor, &engine, &ctx, vec![]);
    assert!(again.is_none(), "sent once");
    let shown = texts(&output);
    assert!(shown.iter().any(|t| t == "0.08 mm"), "{shown:?}");
    assert!(shown.iter().any(|t| t == "1 project override"));
    // Reset clears the override back to the profile value.
    let reset = click(&mut editor, &engine, &ctx, "Reset")?.ok_or("Reset did nothing")?;
    assert!(matches!(
        reset,
        Operation::Rules(RulesCommand::ClearOverride {
            key: RuleKey::TrackWidthMin
        })
    ));
    engine.apply(engine.revision(), reset)?;
    assert!(engine.project().rules.overrides.is_empty());
    engine.undo()?;
    assert_eq!(engine.project().rules.overrides.len(), 1);
    engine.undo()?;
    assert_eq!(engine.project().rules, fixtures::rules()?);
    // Done closes the panel; the Board card is back.
    assert!(click(&mut editor, &engine, &ctx, "Done")?.is_none());
    assert!(editor.rules.is_none());
    assert_eq!(editor.subject(), Subject::Properties);
    drop(dir);
    Ok(())
}

/// Choosing another profile shows its impact first; Switch commits
/// `rules.set_fab_profile` as one undo step and the panel returns to the
/// table, which now shows the new profile.
#[test]
fn a_profile_switch_is_previewed_then_one_undo_step() -> TestResult {
    let mut engine = Engine::demo()?;
    let ctx = context();
    let mut editor = PcbEditor::default();
    let (_dir, library) = library()?;
    library.create(&fixtures::fine()?)?;
    editor.open_rules_in(Some(library), None);
    assert!(click(&mut editor, &engine, &ctx, "Test prototype · this board")?.is_none());
    assert!(click(&mut editor, &engine, &ctx, "Test fine")?.is_none());
    assert_eq!(editor.subject(), Subject::Review);
    assert_eq!(
        engine.project().rules,
        fixtures::rules()?,
        "previewing changes nothing"
    );
    let (output, _) = frame(&mut editor, &engine, &ctx, vec![]);
    let shown = texts(&output);
    assert!(
        shown
            .iter()
            .any(|t| t.starts_with("Test fine · ") && t.contains("rules change")),
        "{shown:?}"
    );
    let switch =
        click(&mut editor, &engine, &ctx, "Switch to Test fine")?.ok_or("Switch did nothing")?;
    let Operation::Rules(RulesCommand::SetProfile {
        profile: ProfileChoice::Profile(profile),
        ..
    }) = &switch
    else {
        return Err("Switch issued another command".into());
    };
    assert_eq!(**profile, fixtures::fine()?);
    assert_eq!(marked(&ctx), Some(Origin::Dialog(preview_id())));
    let before = engine.revision();
    engine.apply(before, switch)?;
    assert_eq!(engine.project().rules.profile, Some(fixtures::fine()?));
    let (output, _) = frame(&mut editor, &engine, &ctx, vec![]);
    assert_eq!(editor.subject(), Subject::Dialog, "back to the table");
    assert!(texts(&output).iter().any(|t| t == "Test fine"));
    engine.undo()?;
    assert_eq!(engine.project().rules, fixtures::rules()?, "one undo step");
    Ok(())
}

/// A profile's manufacturing options show under its source; choosing
/// another choice shows the limits that change first, then Use commits
/// `rules.set_fab_options` as one undo step.
#[test]
fn a_fab_option_is_previewed_then_one_undo_step() -> TestResult {
    let mut engine = Engine::demo()?;
    engine.apply(
        engine.revision(),
        Operation::Rules(RulesCommand::set_profile(
            fixtures::jlcpcb_example()?,
            false,
        )),
    )?;
    let before = engine.project().rules.clone();
    let ctx = context();
    let mut editor = PcbEditor::default();
    editor.open_rules_in(None, None);
    let (output, _) = frame(&mut editor, &engine, &ctx, vec![]);
    let shown = texts(&output);
    for label in ["JLCPCB values", "Recommended", "Solder mask colour"] {
        assert!(shown.iter().any(|t| t == label), "{label}: {shown:?}");
    }
    assert!(click(&mut editor, &engine, &ctx, "Recommended")?.is_none());
    assert!(click(&mut editor, &engine, &ctx, "Absolute minimum")?.is_none());
    assert_eq!(editor.subject(), Subject::Review);
    assert_eq!(engine.project().rules, before, "previewing changes nothing");
    let (output, _) = frame(&mut editor, &engine, &ctx, vec![]);
    let shown = texts(&output);
    assert!(
        shown
            .iter()
            .any(|t| t.starts_with("JLCPCB values: Absolute minimum · 7 rules change")),
        "{shown:?}"
    );
    assert!(
        shown
            .iter()
            .any(|t| t == "Min PTH annular ring: 0.25 mm → 0.18 mm"),
        "{shown:?}"
    );
    let apply = click(&mut editor, &engine, &ctx, "Use these limits")?.ok_or("Use did nothing")?;
    let Operation::Rules(RulesCommand::SetOptions { options }) = &apply else {
        return Err("Use issued another command".into());
    };
    assert_eq!(options.get("limits").map(String::as_str), Some("minimum"));
    engine.apply(engine.revision(), apply)?;
    assert_eq!(
        engine
            .project()
            .rules
            .effective()
            .holes
            .pth_annular_ring_min_nm,
        sparksmith_core::units::Nm::from_mm_f64_rounded(0.18)?
    );
    let (output, _) = frame(&mut editor, &engine, &ctx, vec![]);
    assert_eq!(editor.subject(), Subject::Dialog, "back to the table");
    let shown = texts(&output);
    assert!(shown.iter().any(|t| t == "Absolute minimum"), "{shown:?}");
    assert!(
        !shown
            .iter()
            .any(|t| t == "Differs from the library version"),
        "other choices are not a different profile"
    );
    engine.undo()?;
    assert_eq!(engine.project().rules, before, "one undo step");
    Ok(())
}

/// A stale preview offers Recompute and cannot be applied.
#[test]
fn a_stale_preview_must_be_recomputed() -> TestResult {
    let mut engine = Engine::demo()?;
    let ctx = context();
    let mut editor = PcbEditor::default();
    editor.open_rules_in(None, None);
    if let Some(panel) = &mut editor.rules {
        panel.preview(&engine, fixtures::fine()?, false);
    }
    engine.apply(
        engine.revision(),
        Operation::Rules(RulesCommand::SetOverride {
            key: RuleKey::MaskWebMin,
            value: RuleValue::Length(sparksmith_core::units::Nm::from_mm_f64_rounded(0.2)?),
        }),
    )?;
    let (output, _) = frame(&mut editor, &engine, &ctx, vec![]);
    assert!(texts(&output).iter().any(|t| t == "The project changed"));
    assert!(click(&mut editor, &engine, &ctx, "Switch to Test fine")?.is_none());
    assert!(click(&mut editor, &engine, &ctx, "Recompute")?.is_none());
    let (output, _) = frame(&mut editor, &engine, &ctx, vec![]);
    let shown = texts(&output);
    assert!(!shown.iter().any(|t| t == "The project changed"));
    assert!(shown.iter().any(|t| t == "Keep project overrides"));
    let switch = click(&mut editor, &engine, &ctx, "Switch to Test fine")?.ok_or("no switch")?;
    engine.apply(engine.revision(), switch)?;
    assert!(
        engine.project().rules.overrides.is_empty(),
        "dropped by default"
    );
    Ok(())
}

/// Save as profile writes the profile with its overrides as values, under
/// the entered source, to the library, and switches the board to it
/// without changing any effective rule.
#[test]
fn save_as_profile_writes_the_library_and_switches_the_board() -> TestResult {
    let mut engine = Engine::demo()?;
    engine.apply(
        engine.revision(),
        Operation::Rules(RulesCommand::SetOverride {
            key: RuleKey::MaskWebMin,
            value: RuleValue::Length(sparksmith_core::units::Nm::from_mm_f64_rounded(0.08)?),
        }),
    )?;
    let effective = engine.project().rules.effective();
    let ctx = context();
    let mut editor = PcbEditor::default();
    let (_dir, library) = library()?;
    editor.open_rules_in(Some(library.clone()), None);
    assert!(click(&mut editor, &engine, &ctx, "Save as fab profile…")?.is_none());
    if let Some(RulesPanel {
        mode: Mode::Save(form),
        ..
    }) = &mut editor.rules
    {
        form.publisher = "Example Fab".into();
        form.date = "2026-10-30".into();
    } else {
        return Err("the save form is not open".into());
    }
    let op = click(&mut editor, &engine, &ctx, "Save")?.ok_or("Save did not switch")?;
    let stored = library.list()?.profiles;
    assert_eq!(stored.len(), 1);
    let saved = &stored[0];
    assert_eq!(saved.name, "Test prototype copy");
    assert_eq!(saved.id, "test-prototype-copy");
    assert_eq!(saved.rules(), &effective);
    assert_eq!(saved.source.publisher, "Example Fab");
    assert_eq!(
        saved.entry(RuleKey::MaskWebMin).map(|e| e.source.as_str()),
        Some("Project override")
    );
    engine.apply(engine.revision(), op)?;
    let rules = &engine.project().rules;
    assert_eq!(rules.profile.as_ref(), Some(saved));
    assert!(rules.overrides.is_empty());
    assert_eq!(rules.effective(), effective, "nothing else changed");
    // The library row is listed, and the picker names the board's profile.
    let (output, _) = frame(&mut editor, &engine, &ctx, vec![]);
    let shown = texts(&output);
    assert!(
        shown
            .iter()
            .any(|t| t == "Test prototype copy · Example Fab"),
        "{shown:?}"
    );
    assert!(shown.iter().any(|t| t == "Test prototype copy"));
    // A second save under the same name is refused on the dialog.
    assert!(click(&mut editor, &engine, &ctx, "Save as fab profile…")?.is_none());
    if let Some(RulesPanel {
        mode: Mode::Save(form),
        ..
    }) = &mut editor.rules
    {
        form.name = "Test prototype copy".into();
    }
    assert!(click(&mut editor, &engine, &ctx, "Save")?.is_none());
    assert!(matches!(
        &editor.rules,
        Some(RulesPanel { mode: Mode::Save(form), .. }) if form.refusal.is_some()
    ));
    assert_eq!(library.list()?.profiles.len(), 1);
    Ok(())
}

/// "Show rule" on a board finding opens the panel at its group, even a
/// folded one, and marks the rule's row.
#[test]
fn show_rule_opens_the_folded_group_at_its_rule() -> TestResult {
    let engine = Engine::demo()?;
    let ctx = context();
    let mut editor = PcbEditor::default();
    let (output, _) = {
        editor.open_rules_in(None, None);
        frame(&mut editor, &engine, &ctx, vec![])
    };
    assert!(
        !texts(&output).iter().any(|t| t == "Min via annular ring"),
        "Holes & vias starts folded"
    );
    editor.open_rules_in(None, Some(RuleTopic::ViaAnnularRing));
    let (output, _) = frame(&mut editor, &engine, &ctx, vec![]);
    assert!(texts(&output).iter().any(|t| t == "Min via annular ring"));
    assert_eq!(
        topic_for("board.via_annular_ring"),
        Some(RuleTopic::ViaAnnularRing)
    );
    assert_eq!(topic_for("board.unrouted"), None);
    for (code, topic) in TOPICS {
        if let Some(key) = topic.key() {
            assert_eq!(key.group(), topic.group(), "{code}");
        }
    }
    Ok(())
}

#[test]
fn impact_text_counts_changes_and_issues() -> TestResult {
    let impact = ProfileImpact {
        changes: rules::rule_changes(
            &fixtures::rules()?,
            &ProjectRules {
                profile: Some(fixtures::fine()?),
                ..ProjectRules::default()
            },
        )
        .changes,
        dropped_overrides: vec![RuleKey::MaskWebMin],
        new_issues: vec!["Clearance R1 ↔ R2".into()],
        resolved_issues: Vec::new(),
        worse_issues: vec!["USB_D: 90 Ω check excludes … (positive 1.556 mm → 30.456 mm)".into()],
        kept_choices: Vec::new(),
        reset_choices: Vec::new(),
        chosen_choices: Vec::new(),
        outer_copper_nm: None,
        refusal: None,
    };
    let summary = impact_summary("Fine 4/4", &impact);
    assert!(summary.starts_with("Fine 4/4 · "), "{summary}");
    assert!(
        summary.ends_with("rules change · 1 new issue · 1 worse"),
        "{summary}"
    );
    let groups = impact_groups(&impact);
    let titles: Vec<_> = groups.iter().map(|g| g.title.as_str()).collect();
    assert_eq!(
        titles,
        [
            "Rules that change",
            "Overrides dropped",
            "New issues",
            "Issues that get worse"
        ]
    );
    assert!(
        groups[0]
            .lines
            .iter()
            .any(|l| l == "Min track width: 0.05 mm → 0.1016 mm"),
        "{:?}",
        groups[0].lines
    );
    // A switch's review names the stackup change and the choices kept
    // and set to the new profile's defaults.
    let note = |label: &str| rules::ChoiceNote {
        option: String::new(),
        choice: String::new(),
        label: label.into(),
    };
    let switch = ProfileImpact {
        kept_choices: vec![note("Outer copper weight: 2 oz (70 µm)")],
        reset_choices: vec![note("Solder mask colour: Green")],
        chosen_choices: Vec::new(),
        outer_copper_nm: Some((
            sparksmith_core::units::Nm::from_um_f64_rounded(35.0)?,
            sparksmith_core::units::Nm::from_um_f64_rounded(70.0)?,
        )),
        ..impact
    };
    let groups = impact_groups(&switch);
    let titles: Vec<_> = groups.iter().map(|g| g.title.as_str()).collect();
    assert_eq!(
        titles,
        [
            "Rules that change",
            "Stackup",
            "Choices kept",
            "Choices set to the profile's defaults",
            "Overrides dropped",
            "New issues",
            "Issues that get worse"
        ]
    );
    assert_eq!(groups[1].lines, ["Top and bottom copper: 35 µm → 70 µm"]);
    assert_eq!(groups[2].lines, ["Outer copper weight: 2 oz (70 µm)"]);
    Ok(())
}

/// An Issues row of a rule-based board finding offers "Show rule", which
/// opens the panel at that rule; other rows keep their own Fix or none.
#[test]
fn board_rule_findings_offer_show_rule() {
    use sparksmith_core::issues::{IssueArea, IssueDetail, IssueGroup, IssueRow, Severity};
    let row = |code: FindingCode| IssueRow {
        severity: Severity::Error,
        area: IssueArea::Board,
        group: IssueGroup {
            code: code.to_string(),
            key: code.to_string(),
            title: "Clearance".into(),
        },
        title: "Clearance R1 ↔ R2".into(),
        detail: IssueDetail::default(),
        finding: sparksmith_core::Finding::new(code, String::new(), Vec::new()),
        also: Default::default(),
        needs: Vec::new(),
    };
    match crate::issues::fix(&row(FindingCode::BoardViaHoleSpacing)) {
        Some(crate::issues::Fix::Open {
            label: "Show rule",
            dialog: crate::issues::FixDialog::DesignRules(RuleTopic::HoleSpacing),
        }) => {}
        other => panic_free_fail(&format!("{other:?}")),
    }
    assert!(crate::issues::fix(&row(FindingCode::BoardUnrouted)).is_none());
    assert_eq!(
        crate::issues::fix(&row(FindingCode::BoardUnplaced))
            .map(|f| f.label().to_owned())
            .as_deref(),
        Some("Update PCB…")
    );
}

/// Fail the test without the denied `panic!` family.
fn panic_free_fail(what: &str) {
    assert!(what.is_empty(), "unexpected fix {what}");
}

/// At the Properties column's width (the app's is about 260 points) the
/// rule rows stand one under the other at full height, as at any width:
/// they never overlap.
#[test]
fn the_rule_rows_do_not_overlap_in_the_properties_column() -> TestResult {
    let engine = Engine::demo()?;
    let ctx = context();
    sparksmith_ui::theme::apply(&ctx);
    let mut editor = PcbEditor::default();
    click(&mut editor, &engine, &ctx, "Board Settings…")?;
    click(&mut editor, &engine, &ctx, "Design rules")?;
    assert_eq!(editor.subject(), Subject::Dialog);
    let mut output = None;
    for _ in 0..3 {
        let out = crate::test_frame::run(
            &ctx,
            egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    Pos2::ZERO,
                    egui::vec2(262.0, 900.0),
                )),
                ..Default::default()
            },
            |ui| {
                editor.subject_slot(ui, &engine);
            },
        );
        output = Some(out);
    }
    let output = output.ok_or("no frame")?;
    let first = positions(&output, "Min track width");
    let second = positions(&output, "Default track width");
    let (Some(a), Some(b)) = (first.first(), second.first()) else {
        return Err(format!("rows not drawn: {:?}", texts(&output)).into());
    };
    let t = sparksmith_ui::theme::Tokens::get();
    assert!(b.y - a.y >= t.control_height, "rows {} apart", b.y - a.y);
    Ok(())
}

/// The Via, Route and Pair tools start tented as the profile's `tent vias`
/// says, until the tool's own Tented box is changed.
#[test]
fn the_via_tools_start_tented_as_the_profile_says() -> TestResult {
    let mut engine = Engine::demo()?;
    let mut editor = PcbEditor::default();
    assert!(editor.via_tented(engine.project()));
    engine.apply(
        engine.revision(),
        Operation::Rules(RulesCommand::SetOverride {
            key: RuleKey::ViaTenting,
            value: RuleValue::ViaTenting(sparksmith_core::ViaTenting::None),
        }),
    )?;
    assert!(!editor.via_tented(engine.project()));
    editor.via_tented = Some(true);
    assert!(editor.via_tented(engine.project()), "the tool's own choice");
    Ok(())
}

/// A new project is on the shipped default profile: nothing asks, the Route
/// card shows the profile's via size without an error, every tool that needs
/// rules arms, Edit shape starts the outline sketch, and undoing back to the
/// start, a profile switch included, leaves the board its profile.
#[test]
fn a_new_project_has_the_shipped_profile_and_works_at_once() -> TestResult {
    let shipped = sparksmith_io::new_project::shipped()?.fab_profile;
    let standard = rule_profiles::shipped_from_env()?
        .into_iter()
        .find(|p| p.id == shipped)
        .ok_or("shipped default")?;
    let context = sparksmith_io::standards::shipped_context()?;
    let mut engine = sparksmith_io::new_project::engine_on(standard.clone(), &context)?;
    assert_eq!(engine.project().rules.profile.as_ref(), Some(&standard));
    assert!(!engine.can_undo());
    let ctx = self::context();
    let mut editor = PcbEditor::default();
    frame(&mut editor, &engine, &ctx, vec![]);
    assert!(editor.rules.is_none(), "nothing asks");
    assert_eq!(editor.subject(), Subject::Properties);
    for (id, tool) in [
        ("via", Tool::Via),
        ("tune", Tool::Tune),
        ("fill", Tool::Fill),
        ("dimension", Tool::Dimension),
        ("route", Tool::Route),
    ] {
        assert!(editor.on_tool(id, &engine).is_none());
        assert!(editor.tool == tool, "{id}");
        assert!(editor.rules.is_none(), "{id}");
    }
    frame(&mut editor, &engine, &ctx, vec![]);
    let (output, _) = frame(&mut editor, &engine, &ctx, vec![]);
    let shown = texts(&output);
    assert!(!shown.iter().any(|t| t == "Enter 0.1 to 6 mm"), "{shown:?}");
    for size in ["0.3 mm", "0.6 mm"] {
        assert!(shown.iter().any(|t| t == size), "{size}: {shown:?}");
    }
    // The Board card's Edit shape… starts the outline sketch.
    let hosted = || sparksmith_core::Evaluators {
        footprint: None,
        board: super::super::board_shape::host_evaluator(),
    };
    let mut editor = PcbEditor::default();
    let edit = click(&mut editor, &engine, &ctx, "Edit shape…")?.ok_or("Edit shape did nothing")?;
    engine.apply_hosted(engine.revision(), edit, hosted())?;
    assert!(matches!(
        engine.project().board_shape,
        sparksmith_core::BoardShape::Sketch(_)
    ));
    engine.undo()?;
    engine.apply(
        engine.revision(),
        Operation::Rules(RulesCommand::set_profile(
            fixtures::jlcpcb_example()?,
            false,
        )),
    )?;
    while engine.can_undo() {
        engine.undo()?;
    }
    assert_eq!(engine.project().rules.profile.as_ref(), Some(&standard));
    Ok(())
}

/// GUI check 1, U1: on a board whose profile is missing Route, Via, Tune and
/// Fill are refused before anything is drawn. Each opens the Design rules at
/// the picker with the sentence every other refusal uses; Done leaves Select
/// armed; with a profile each arms, and losing the profile (undo) ends a
/// copper tool. Dimension reads no rule, so it arms without one.
#[test]
fn a_copper_tool_without_a_profile_opens_the_rules() -> TestResult {
    let mut engine = unprofiled()?;
    let ctx = context();
    let tools = [
        ("route", "Can't route", Tool::Route),
        ("via", "Can't place a via", Tool::Via),
        ("tune", "Can't tune a track", Tool::Tune),
        ("fill", "Can't draw a fill", Tool::Fill),
    ];
    let mut editor = PcbEditor::default();
    assert!(editor.on_tool("dimension", &engine).is_none());
    assert!(editor.tool == Tool::Dimension && editor.rules.is_none());
    frame(&mut editor, &engine, &ctx, vec![]);
    assert!(editor.tool == Tool::Dimension, "and stays");
    let error = ProjectRules::default().require().err().ok_or("refused")?;
    for (id, what, _) in tools {
        let mut editor = PcbEditor::default();
        let (_dir, library) = library()?;
        editor.open_rules_in(Some(library), None);
        assert!(editor.on_tool(id, &engine).is_none());
        assert!(editor.tool == Tool::Select, "{id}");
        let (output, _) = frame(&mut editor, &engine, &ctx, vec![]);
        let shown = texts(&output);
        let sentence = format!("{what}: {}", refusal::shown_error(&error));
        for text in [sentence.as_str(), "Choose a profile…"] {
            assert!(shown.iter().any(|t| t == text), "{text}: {shown:?}");
        }
        assert!(!shown.iter().any(|t| t.contains("NaN")), "{shown:?}");
        assert!(click(&mut editor, &engine, &ctx, "Done")?.is_none());
        assert!(editor.rules.is_none(), "{id}");
        assert_eq!(editor.subject(), Subject::Properties, "{id}");
    }
    // Edit shape is refused too, from the ribbon and from the Board card.
    let sentence = format!("Can't edit the shape: {}", refusal::shown_error(&error));
    for card in [false, true] {
        let mut editor = PcbEditor::default();
        let (_dir, library) = library()?;
        let sent = if card {
            click(&mut editor, &engine, &ctx, "Edit shape…")?
        } else {
            editor.open_rules_in(Some(library), None);
            editor.on_tool("board-shape", &engine)
        };
        assert!(sent.is_none(), "nothing is sent for the engine to refuse");
        let (output, _) = frame(&mut editor, &engine, &ctx, vec![]);
        let shown = texts(&output);
        for text in [sentence.as_str(), "Choose a profile…"] {
            assert!(shown.iter().any(|t| t == text), "{text}: {shown:?}");
        }
    }
    engine.apply(
        engine.revision(),
        Operation::Rules(RulesCommand::set_profile(
            fixtures::jlcpcb_example()?,
            false,
        )),
    )?;
    for (id, _, tool) in tools {
        let mut editor = PcbEditor::default();
        editor.on_tool(id, &engine);
        assert!(editor.tool == tool, "{id}");
        assert!(editor.rules.is_none(), "{id} opens nothing");
    }
    let mut editor = PcbEditor::default();
    editor.on_tool("route", &engine);
    engine.undo()?;
    frame(&mut editor, &engine, &ctx, vec![]);
    assert!(editor.tool == Tool::Select, "the profile was undone");
    Ok(())
}

/// Without a profile no rule has a value, so the panel lists none: no row
/// of zeros stands under "nothing is checked".
#[test]
fn a_board_without_a_profile_lists_no_rule_values() -> TestResult {
    let ctx = context();
    let shown = |engine: &Engine| -> Result<Vec<String>, Box<dyn std::error::Error>> {
        let mut editor = PcbEditor::default();
        let (_dir, library) = library()?;
        editor.open_rules_in(Some(library), None);
        let (output, _) = frame(&mut editor, engine, &ctx, vec![]);
        Ok(texts(&output))
    };
    let header = |shown: &[String]| shown.iter().any(|t| t == "RULE · PROFILE");
    let without = shown(&unprofiled()?)?;
    assert!(!header(&without), "{without:?}");
    let profiled = shown(&Engine::profiled()?)?;
    assert!(header(&profiled), "{profiled:?}");
    Ok(())
}

/// One drawn text: its whole text, the characters it shows, whether it is
/// monospace (a value field), its rect and its clip.
struct Drawn {
    text: String,
    shown: String,
    mono: bool,
    rect: egui::Rect,
    clip: egui::Rect,
}

/// At the Properties column's width every rule's value field shows its
/// whole value with its unit ("0.1 mm", not "0.1 ı"; run-4 finding 15),
/// each rule's name shows at least its first two words ("Min track…", not
/// "Min tr…") and its profile value shows whole ("0.15 mm", not "0.…").
#[test]
fn the_value_fields_show_their_whole_value_in_the_properties_column() -> TestResult {
    fn walk(shape: &Shape, clip: egui::Rect, out: &mut Vec<Drawn>) {
        match shape {
            Shape::Vec(shapes) => shapes.iter().for_each(|s| walk(s, clip, out)),
            Shape::Text(t) => out.push(Drawn {
                text: t.galley.text().to_owned(),
                shown: t
                    .galley
                    .rows
                    .iter()
                    .flat_map(|r| r.row.glyphs.iter().map(|g| g.chr))
                    .collect(),
                mono: t
                    .galley
                    .job
                    .sections
                    .first()
                    .is_some_and(|s| s.format.font_id.family == egui::FontFamily::Monospace),
                rect: t.galley.rect.translate(t.pos.to_vec2()),
                clip,
            }),
            _ => {}
        }
    }
    let engine = Engine::demo()?;
    let ctx = context();
    sparksmith_ui::theme::apply(&ctx);
    let mut editor = PcbEditor::default();
    click(&mut editor, &engine, &ctx, "Board Settings…")?;
    click(&mut editor, &engine, &ctx, "Design rules")?;
    let mut output = None;
    for _ in 0..3 {
        let out = crate::test_frame::run(
            &ctx,
            egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    Pos2::ZERO,
                    egui::vec2(262.0, 2400.0),
                )),
                ..Default::default()
            },
            |ui| {
                editor.subject_slot(ui, &engine);
            },
        );
        output = Some(out);
    }
    let output = output.ok_or("no frame")?;
    let mut drawn = Vec::new();
    for shape in &output.shapes {
        walk(&shape.shape, shape.clip_rect, &mut drawn);
    }
    let visible = |d: &Drawn| d.clip.intersect(d.rect).area() > 0.0;
    let fields: Vec<&Drawn> = drawn.iter().filter(|d| d.mono).collect();
    assert!(
        fields.iter().any(|d| d.text.ends_with(" mm")),
        "no value fields: {:?}",
        texts(&output)
    );
    for d in fields.iter().filter(|d| visible(d)) {
        assert!(
            d.rect.right() <= d.clip.right() + 0.5,
            "{:?} at {:?} is clipped by {:?}",
            d.text,
            d.rect,
            d.clip
        );
    }
    // Each rule's name shows its first two words, and its profile value
    // (drawn under the name) shows whole.
    let report = rules::report(&engine.project().rules);
    let mut checked = 0;
    for row in &report.rows {
        let name = sentence(&row.label);
        let Some(label) = drawn
            .iter()
            .filter(|d| visible(d))
            .find(|d| !d.mono && d.text == name)
        else {
            continue;
        };
        checked += 1;
        let words: Vec<&str> = name.split(' ').take(2).collect();
        let readable = words.join(" ");
        assert!(
            label.shown.starts_with(&readable) && label.rect.right() <= label.clip.right() + 0.5,
            "rule {name:?} shows only {:?}",
            label.shown
        );
        let profile = rule_text(row.key, row.profile);
        let profile = match row.formula {
            Some(_) => format!("ƒ {profile}"),
            None => profile,
        };
        let shown = drawn
            .iter()
            .filter(|d| visible(d))
            .find(|d| !d.mono && d.text == profile && d.rect.top() >= label.rect.top())
            .ok_or_else(|| format!("no profile value {profile:?} under {name:?}"))?;
        assert!(
            shown.shown == profile && shown.rect.right() <= shown.clip.right() + 0.5,
            "profile value of {name:?} shows only {:?}",
            shown.shown
        );
    }
    assert!(checked >= 3, "only {checked} rule names drawn");
    Ok(())
}

#[test]
fn changing_and_clearing_allowed_rise_keep_the_designers_table() -> TestResult {
    use rules::current::{CurrentPoint, CurrentRule, CurrentTable};
    let mut engine = Engine::demo()?;
    // Synthetic values for this test only.
    let table = CurrentTable {
        edition: "Test edition".into(),
        figure: "Test figure".into(),
        source: "Test measurement".into(),
        rows: vec![CurrentPoint {
            rise_c: 4.0,
            area_um2: 160_000,
            amperes: 1.2,
        }],
    };
    engine.apply(
        engine.revision(),
        Operation::Rules(RulesCommand::SetTieCurrent {
            rule: Some(CurrentRule {
                rise_c: None,
                table: Some(table.clone()),
            }),
        }),
    )?;
    for rise in [Some(4.0), None] {
        let command = set_tie_rise(&engine.project().rules, rise);
        engine.apply(engine.revision(), Operation::Rules(command))?;
        let stored = engine
            .project()
            .rules
            .current
            .as_ref()
            .ok_or("missing current rule")?;
        assert_eq!(stored.rise_c, rise);
        assert_eq!(stored.table.as_ref(), Some(&table));
    }
    Ok(())
}
