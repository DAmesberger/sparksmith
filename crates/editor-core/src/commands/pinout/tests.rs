//! Slice C3 behaviour: typed pinout preview and apply over the original
//! EXL-48 fixture, the stale-base refusal, matching by number on
//! re-import, partial acceptance and the F8 review gate.
use crate::commands::Outcome;
use crate::completeness::CheckTarget;
use crate::diagnostics::{Error, Stage};
use crate::functions::MuxCode;
use crate::ids::{DefinitionId, TerminalId};
use crate::library::pinout::{
    ChangeKind, EXL48, ImportReview, PinoutAccept, PinoutApplied, PinoutApply, PinoutDocument,
    PinoutPlan, PinoutTarget, PlanBase, ReviewReason,
};
use crate::library::{ComponentDefinition, Definition, DraftEdit, TerminalClass};
use crate::tests::support::{Snapshot, check};
use crate::{Engine, LibraryCommand, Operation, Query, QueryResult};

type Fallible<T> = std::result::Result<T, Box<dyn std::error::Error>>;

fn exl48() -> Fallible<PinoutDocument> {
    Ok(serde_json::from_str(EXL48)?)
}

fn new_target() -> PinoutTarget {
    PinoutTarget::New {
        name: "EXL-48".into(),
        row: None,
    }
}

fn preview(
    engine: &Engine,
    target: &PinoutTarget,
    document: &PinoutDocument,
) -> crate::Result<PinoutPlan> {
    match engine.query(Query::PinoutPreview {
        target: target.clone(),
        document: Box::new(document.clone()),
        detail: true,
    })? {
        QueryResult::PinoutPlan(plan) => Ok(*plan),
        other => Err(Error::Invalid(format!("unexpected result {other:?}"))),
    }
}

fn apply(
    engine: &mut Engine,
    target: &PinoutTarget,
    document: &PinoutDocument,
    base: PlanBase,
    accept: PinoutAccept,
) -> crate::Result<PinoutApplied> {
    let operation = Operation::Library(LibraryCommand::PinoutApply(Box::new(PinoutApply {
        target: target.clone(),
        document: document.clone(),
        base,
        accept,
    })));
    match engine.apply(engine.revision(), operation)? {
        Outcome::PinoutApplied { report } => Ok(report),
        other => Err(Error::Invalid(format!("unexpected outcome {other:?}"))),
    }
}

fn component(engine: &Engine, id: DefinitionId) -> Fallible<ComponentDefinition> {
    match engine.drafts().get(id).map(|d| &d.definition) {
        Some(Definition::Component(c)) => Ok(c.clone()),
        _ => Err("no component draft".into()),
    }
}

fn terminal_named(c: &ComponentDefinition, name: &str) -> Fallible<TerminalId> {
    c.terminals
        .iter()
        .find(|t| t.name == name)
        .map(|t| t.id)
        .ok_or_else(|| format!("no terminal {name}").into())
}

/// Preview, then apply at the preview's base.
fn import_new(engine: &mut Engine, document: &PinoutDocument) -> Fallible<PinoutApplied> {
    let plan = preview(engine, &new_target(), document)?;
    Ok(apply(
        engine,
        &new_target(),
        document,
        plan.base,
        PinoutAccept::All,
    )?)
}

fn count(plan: &PinoutPlan, object: &str, kind: ChangeKind) -> usize {
    plan.changes
        .iter()
        .filter(|c| c.object == object && c.kind == kind)
        .count()
}

#[test]
fn the_exl48_fixture_previews_as_a_new_component_without_changing_anything() -> Fallible<()> {
    let engine = Engine::default();
    let before = Snapshot::of(&engine);
    let document = exl48()?;
    let plan = preview(&engine, &new_target(), &document)?;
    before.assert_kept(&engine, "a preview is read-only");
    assert_eq!(count(&plan, "terminal", ChangeKind::Added), 49);
    assert_eq!(count(&plan, "peripheral", ChangeKind::Added), 8);
    assert_eq!(count(&plan, "rule", ChangeKind::Added), 4);
    // QFN-48 numbers all 49 rows, LQFP-48 the 48 without the exposed pad.
    assert_eq!(count(&plan, "package_terminal", ChangeKind::Added), 49 + 48);
    let reasons: Vec<(&str, ReviewReason)> = plan
        .review
        .iter()
        .map(|r| (r.row.as_str(), r.reason))
        .collect();
    assert_eq!(
        reasons,
        vec![
            ("r47", ReviewReason::Uncertain),
            ("r49", ReviewReason::VariantsDisagree)
        ]
    );
    let codes: Vec<&str> = plan.findings.iter().map(|f| f.code.as_str()).collect();
    // F8: the flagged row blocks publishing; the rest are unreviewed.
    let uncertain: Vec<_> = plan
        .findings
        .iter()
        .filter(|f| f.code == "pinout.uncertain")
        .collect();
    assert_eq!(uncertain.len(), 1, "{codes:?}");
    assert!(uncertain.iter().all(|f| f.blocks_stage(Stage::Publish)));
    assert!(
        plan.findings
            .iter()
            .any(|f| f.code == "pinout.unreviewed" && f.blocks.is_none()),
        "{codes:?}"
    );
    // The fixture states every peripheral, role, default and count.
    for code in [
        "function.resource_unknown",
        "function.design_default",
        "function.combination",
        "function.label",
        "package.designation",
        "package.terminal_count",
        "component.pin_missing",
        "binding.mapping_missing",
        "symbol.pin_off_grid",
    ] {
        assert!(!codes.contains(&code), "{code}: {codes:?}");
    }
    // A preview made twice is the same plan.
    assert_eq!(preview(&engine, &new_target(), &document)?, plan);
    Ok(())
}

#[test]
fn the_preview_evaluates_each_rule_over_the_samples_it_names() -> Fallible<()> {
    let engine = Engine::default();
    let mut document = exl48()?;
    let plan = preview(&engine, &new_target(), &document)?;
    assert_eq!(plan.rules.len(), 4);
    let pin_set = plan
        .rules
        .iter()
        .find(|r| r.label == "uart0_pin_set")
        .ok_or("uart0_pin_set")?;
    // Without selections, each of the four named functions alone, and all
    // four together (two pin sets at once: forbidden).
    assert_eq!(pin_set.default, "ok");
    assert_eq!(pin_set.samples, 1 + 4 + 1);
    assert_eq!(pin_set.verdicts, vec!["forbid", "ok"]);
    assert!(pin_set.failures.is_empty());
    assert!(!plan.findings.iter().any(|f| f.code.starts_with("rule.")));

    // A guessed helper on a branch the default never takes.
    document.rules.push(crate::library::pinout::PinoutRule {
        label: "guessed".into(),
        script: r#"if active("P0_2", "uart0_tx") { pin_used("P0_2") } else { ok() }"#.into(),
        source: None,
    });
    let plan = preview(&engine, &new_target(), &document)?;
    let guessed = plan
        .rules
        .iter()
        .find(|r| r.label == "guessed")
        .ok_or("guessed")?;
    assert_eq!(guessed.default, "ok");
    assert_eq!(guessed.failures.len(), 1, "{guessed:?}");
    assert!(
        guessed.failures[0].starts_with("with P0_2.uart0_tx active: ")
            && guessed.failures[0].contains("pin_used")
            && guessed.failures[0].contains("is not a rule helper"),
        "{guessed:?}"
    );
    let runtime = plan
        .findings
        .iter()
        .find(|f| f.code == "rule.runtime")
        .ok_or("rule.runtime finding")?;
    assert!(runtime.blocks_stage(Stage::Publish));
    Ok(())
}

#[test]
fn mux_tables_travel_with_their_codes() -> Fallible<()> {
    let mut engine = Engine::default();
    let mut document = exl48()?;
    let pin = document
        .pins
        .iter_mut()
        .find(|p| p.name == "P0_2")
        .ok_or("P0_2")?;
    let function = pin
        .functions
        .iter_mut()
        .find(|f| f.mux.is_some())
        .ok_or("a muxed function")?;
    function.mux_table = Some("LP IO MUX".into());
    let label = function.label.clone();
    let code = function.mux.clone().ok_or("a code")?;
    let applied = import_new(&mut engine, &document)?;
    let c = component(&engine, *applied.drafts.first().ok_or("drafts")?)?;
    let declared = c
        .terminals
        .iter()
        .find(|t| t.name == "P0_2")
        .and_then(|t| t.functions())
        .and_then(|f| f.functions.iter().find(|f| f.label == label))
        .ok_or("the function")?;
    assert_eq!(declared.mux_table.as_deref(), Some("LP IO MUX"));
    assert_eq!(declared.mux_text(), Some(format!("LP IO MUX {code}")));
    Ok(())
}

#[test]
fn apply_writes_the_drafts_as_one_undo_step_with_every_row_unreviewed() -> Fallible<()> {
    let mut engine = Engine::default();
    let start = engine.document().clone();
    let document = exl48()?;
    let applied = import_new(&mut engine, &document)?;
    // Component, symbol, then a package and a binding per variant.
    assert_eq!(applied.drafts.len(), 6);
    assert_eq!(applied.unreviewed.len(), 49);
    let id = *applied.drafts.first().ok_or("no component")?;
    let c = component(&engine, id)?;
    assert_eq!(c.terminals.len(), 49);
    assert_eq!(c.resources.len(), 8);
    assert_eq!(c.pin_rules.len(), 4);
    assert_eq!(c.designator_prefix, "U");
    let p0_2 = c
        .terminals
        .iter()
        .find(|t| t.name == "P0_2")
        .and_then(|t| t.functions())
        .ok_or("P0_2")?;
    let tx = p0_2
        .functions
        .iter()
        .find(|f| f.label == "uart0_tx")
        .ok_or("uart0_tx")?;
    assert_eq!(tx.mux, Some(MuxCode("ALT1".into())));
    let role = tx.resource_role.ok_or("explicit role")?;
    let uart0 = c
        .resources
        .iter()
        .find(|r| r.id == role.resource)
        .ok_or("UART0")?;
    assert_eq!(uart0.label, "UART0");
    assert_eq!(uart0.kind.as_deref(), Some("uart"));
    assert_eq!(uart0.role(role.role).map(|r| r.label.as_str()), Some("tx"));
    assert_eq!(
        p0_2.gpio.as_ref().map(|g| (g.port.as_str(), g.index)),
        Some(("P0", 2))
    );
    let nc = c.terminals.iter().find(|t| t.name == "NC").ok_or("NC")?;
    assert_eq!(nc.class, TerminalClass::DeviceNc);
    let review = c.review.as_deref().ok_or("review state")?;
    assert_eq!(review.unreviewed.len(), 49);
    assert_eq!(
        review.uncertain.iter().copied().collect::<Vec<_>>(),
        vec![terminal_named(&c, "P2_7")?]
    );
    let draft = engine.drafts().get(id).ok_or("draft")?;
    assert!(
        draft
            .meta
            .provenance
            .contains("EXL-48 controller datasheet")
    );
    engine.undo()?;
    assert_eq!(engine.document(), &start);
    assert!(!engine.can_undo(), "one undo step");
    Ok(())
}

#[test]
fn uncertain_rows_block_publishing_until_a_person_clears_them() -> Fallible<()> {
    let mut engine = Engine::default();
    let applied = import_new(&mut engine, &exl48()?)?;
    let id = *applied.drafts.first().ok_or("no component")?;
    let report = check(&engine, CheckTarget::Draft(id))?;
    assert!(!report.publishable);
    assert!(
        report
            .findings
            .iter()
            .any(|f| f.code == "pinout.uncertain" && f.blocks_stage(Stage::Publish))
    );
    let published = engine.apply(
        engine.revision(),
        Operation::Library(LibraryCommand::Publish {
            drafts: applied.drafts.clone(),
            close: false,
        }),
    );
    assert!(published.is_err(), "an uncertain row must not publish");
    // A person reviews: clear the uncertain flag, keep the rest unreviewed.
    let draft = engine.drafts().get(id).ok_or("draft")?.clone();
    let mut body = component(&engine, id)?;
    let mut review: ImportReview = body.review.as_deref().cloned().unwrap_or_default();
    review.uncertain.clear();
    body.review = Some(Box::new(review));
    engine.apply(
        engine.revision(),
        Operation::Library(LibraryCommand::Edit {
            edits: vec![DraftEdit {
                id,
                meta: draft.meta,
                definition: Definition::Component(body),
            }],
        }),
    )?;
    let report = check(&engine, CheckTarget::Draft(id))?;
    assert!(!report.findings.iter().any(|f| f.code == "pinout.uncertain"));
    let unreviewed = report
        .findings
        .iter()
        .find(|f| f.code == "pinout.unreviewed")
        .ok_or("unreviewed warning")?;
    assert_eq!(unreviewed.blocks, None);
    assert_eq!(unreviewed.objects.len(), 49);

    // Publishing with unreviewed rows keeps the review state out of the
    // immutable revision and drops it from the draft. The imported packages
    // have no outline yet, so the component and its symbol publish alone,
    // schematic-only.
    let draft = engine.drafts().get(id).ok_or("draft")?.clone();
    let mut body = component(&engine, id)?;
    body.implementations.clear();
    engine.apply(
        engine.revision(),
        Operation::Library(LibraryCommand::Edit {
            edits: vec![DraftEdit {
                id,
                meta: draft.meta,
                definition: Definition::Component(body),
            }],
        }),
    )?;
    let logical: Vec<DefinitionId> = applied
        .drafts
        .iter()
        .copied()
        .filter(|d| {
            engine.drafts().get(*d).is_some_and(|draft| {
                matches!(
                    draft.definition,
                    Definition::Component(_) | Definition::Symbol(_)
                )
            })
        })
        .collect();
    engine.apply(
        engine.revision(),
        Operation::Library(LibraryCommand::Publish {
            drafts: logical,
            close: false,
        }),
    )?;
    let published = engine
        .project()
        .library
        .components
        .iter()
        .find(|c| c.id == id)
        .ok_or("published revision")?;
    assert_eq!(published.definition.review, None);
    assert_eq!(component(&engine, id)?.review, None);
    assert_eq!(component(&engine, id)?, published.definition);
    // The pins still unreviewed stay beside the revision, outside it: the
    // part's review status, which a draft of the revision takes back.
    let at = crate::ids::ComponentRef::new(id, published.revision);
    let kept = engine
        .project()
        .library
        .review_of(at)
        .ok_or("the published review")?;
    assert_eq!(kept.unreviewed.len(), 49);
    engine.apply(
        engine.revision(),
        Operation::Library(LibraryCommand::DiscardDraft { id }),
    )?;
    engine.apply(
        engine.revision(),
        Operation::Library(LibraryCommand::DraftFrom {
            revision: at.erased(),
        }),
    )?;
    let redrafted = component(&engine, id)?;
    assert_eq!(
        redrafted.review.as_deref().map(|r| r.unreviewed.len()),
        Some(49)
    );
    // A Part needs a binding the component lists: this one lists none.
    let refused = engine.apply(
        engine.revision(),
        Operation::Library(LibraryCommand::DraftPart {
            component: id,
            manufacturer: "ExampleCo".into(),
            mpn: "EXL-48-QFN".into(),
            binding: None,
            description: None,
            package_code: None,
            datasheet: None,
        }),
    );
    assert!(
        matches!(&refused, Err(Error::Invalid(m)) if m.contains("lists no binding")),
        "{refused:?}"
    );
    Ok(())
}
#[test]
fn reimporting_into_the_draft_keeps_terminals_by_number() -> Fallible<()> {
    let mut engine = Engine::default();
    let mut document = exl48()?;
    let applied = import_new(&mut engine, &document)?;
    let id = *applied.drafts.first().ok_or("no component")?;
    let first = component(&engine, id)?;
    let target = PinoutTarget::Draft { id };
    // The same document again changes nothing.
    let plan = preview(&engine, &target, &document)?;
    assert!(plan.changes.is_empty(), "{:?}", plan.changes);
    // Rename the row numbered 11 and move its TX to another mux code: the
    // terminal keeps its ID, the function keeps its ID, both are changes,
    // and the name contradicts the draft.
    let pin = document
        .pins
        .iter_mut()
        .find(|p| p.row == "r11")
        .ok_or("r11")?;
    pin.name = "P0_2X".into();
    for f in &mut pin.functions {
        if f.label == "uart0_tx" {
            f.mux = Some("ALT7".into());
        }
    }
    let plan = preview(&engine, &target, &document)?;
    let kept = terminal_named(&first, "P0_2")?;
    assert!(plan.changes.iter().any(|c| c.object == "terminal"
        && c.kind == ChangeKind::Changed
        && c.terminal == Some(kept)));
    assert!(plan.changes.iter().any(|c| c.object == "function"
        && c.kind == ChangeKind::Changed
        && c.terminal == Some(kept)));
    assert!(
        plan.review
            .iter()
            .any(|r| r.row == "r11" && r.reason == ReviewReason::ContradictsDraft)
    );
    let applied = apply(
        &mut engine,
        &target,
        &document,
        plan.base,
        PinoutAccept::All,
    )?;
    // The component, then its symbol when the longer name widened its box.
    assert_eq!(applied.drafts.first(), Some(&id));
    let symbols: Vec<_> = first.representations.iter().map(|r| r.id).collect();
    assert!(applied.drafts[1..].iter().all(|d| symbols.contains(d)));
    assert_eq!(applied.unreviewed, vec!["r11".to_owned()]);
    let after = component(&engine, id)?;
    assert_eq!(terminal_named(&after, "P0_2X")?, kept);
    let old_tx = first
        .terminal(kept)
        .and_then(|t| t.functions())
        .and_then(|f| f.functions.iter().find(|x| x.label == "uart0_tx"))
        .map(|f| f.id);
    let new_tx = after
        .terminal(kept)
        .and_then(|t| t.functions())
        .and_then(|f| f.functions.iter().find(|x| x.label == "uart0_tx"))
        .map(|f| (f.id, f.mux.clone()));
    assert_eq!(new_tx, old_tx.map(|id| (id, Some(MuxCode("ALT7".into())))));
    assert_eq!(after.next_local, first.next_local, "no new identities");
    Ok(())
}

/// Without a binding, rows keep terminals by equal name only, and every
/// such row is a review item, never trusted silently.
#[test]
fn a_reimport_without_a_binding_flags_every_name_match() -> Fallible<()> {
    let mut engine = Engine::default();
    let document = exl48()?;
    let applied = import_new(&mut engine, &document)?;
    let id = *applied.drafts.first().ok_or("no component")?;
    // Drop the binding drafts (and the component's link to them).
    let draft = engine.drafts().get(id).ok_or("draft")?.clone();
    let mut body = component(&engine, id)?;
    body.implementations.clear();
    engine.apply(
        engine.revision(),
        Operation::Library(LibraryCommand::Edit {
            edits: vec![DraftEdit {
                id,
                meta: draft.meta,
                definition: Definition::Component(body),
            }],
        }),
    )?;
    let bindings: Vec<DefinitionId> = engine
        .drafts()
        .items
        .iter()
        .filter(|d| matches!(d.definition, Definition::Binding(_)))
        .map(|d| d.id)
        .collect();
    for binding in bindings {
        engine.apply(
            engine.revision(),
            Operation::Library(LibraryCommand::DiscardDraft { id: binding }),
        )?;
    }
    let plan = preview(&engine, &PinoutTarget::Draft { id }, &document)?;
    let by_name = plan
        .review
        .iter()
        .filter(|r| r.reason == ReviewReason::MatchedByName)
        .count();
    assert_eq!(by_name, document.pins.len(), "{:?}", plan.review);
    Ok(())
}

/// A JSON client that reads every number as a double (as JavaScript
/// does) keeps the base, which is a string, and its apply goes through;
/// an integer base is read too, and a string that is no base is refused.
#[test]
fn the_base_survives_a_client_that_reads_numbers_as_doubles() -> Fallible<()> {
    let mut engine = Engine::default();
    let document = exl48()?;
    let plan = preview(&engine, &new_target(), &document)?;
    let wire = serde_json::to_value(&plan)?;
    assert_eq!(wire["base"], serde_json::json!(plan.base.0.to_string()));
    // Every integer through f64, as such a client sends it back: one
    // above 2^53 loses its last digits.
    fn doubles(value: &mut serde_json::Value) {
        match value {
            serde_json::Value::Number(n) => {
                if let Some(u) = n.as_u64() {
                    #[allow(
                        clippy::cast_precision_loss,
                        clippy::cast_possible_truncation,
                        clippy::cast_sign_loss
                    )]
                    let rounded = u as f64 as u64;
                    *n = rounded.into();
                }
            }
            serde_json::Value::Array(items) => items.iter_mut().for_each(doubles),
            serde_json::Value::Object(map) => map.values_mut().for_each(doubles),
            _ => {}
        }
    }
    let mut sent = serde_json::json!({"target": {"target": "new", "name": "EXL-48"},
        "document": serde_json::to_value(&document)?, "base": wire["base"],
        "accept": {"accept": "all"}});
    doubles(&mut sent);
    let request: PinoutApply = serde_json::from_value(sent)?;
    assert_eq!(request.base, plan.base);
    let applied = apply(
        &mut engine,
        &new_target(),
        &document,
        request.base,
        PinoutAccept::All,
    )?;
    assert!(!applied.drafts.is_empty());

    let integer: PlanBase = serde_json::from_value(serde_json::json!(plan.base.0))?;
    assert_eq!(integer, plan.base);
    for bad in [
        serde_json::json!("0x12"),
        serde_json::json!(-1),
        serde_json::json!(1.5),
    ] {
        assert!(
            serde_json::from_value::<PlanBase>(bad.clone()).is_err(),
            "{bad}"
        );
    }
    Ok(())
}

#[test]
fn a_stale_plan_is_refused_and_changes_nothing() -> Fallible<()> {
    let mut engine = Engine::default();
    let document = exl48()?;
    let applied = import_new(&mut engine, &document)?;
    let id = *applied.drafts.first().ok_or("no component")?;
    let target = PinoutTarget::Draft { id };
    let plan = preview(&engine, &target, &document)?;
    // Someone edits the draft after the preview.
    let draft = engine.drafts().get(id).ok_or("draft")?.clone();
    let mut body = component(&engine, id)?;
    body.designator_prefix = "IC".into();
    engine.apply(
        engine.revision(),
        Operation::Library(LibraryCommand::Edit {
            edits: vec![DraftEdit {
                id,
                meta: draft.meta,
                definition: Definition::Component(body),
            }],
        }),
    )?;
    let before = Snapshot::of(&engine);
    let refused = apply(
        &mut engine,
        &target,
        &document,
        plan.base,
        PinoutAccept::All,
    );
    assert!(
        matches!(&refused, Err(Error::Conflict(m)) if m.starts_with("pinout.stale_base")),
        "{refused:?}"
    );
    before.assert_kept(&engine, "a stale plan");
    // A fresh preview applies.
    let plan = preview(&engine, &target, &document)?;
    apply(
        &mut engine,
        &target,
        &document,
        plan.base,
        PinoutAccept::All,
    )?;
    Ok(())
}

#[test]
fn excluded_rows_and_rules_are_not_imported() -> Fallible<()> {
    let mut engine = Engine::default();
    let document = exl48()?;
    let plan = preview(&engine, &new_target(), &document)?;
    let accept = PinoutAccept::Except(vec!["r47".into(), "rule:swd_as_gpio".into()]);
    let applied = apply(&mut engine, &new_target(), &document, plan.base, accept)?;
    let id = *applied.drafts.first().ok_or("no component")?;
    let c = component(&engine, id)?;
    assert_eq!(c.terminals.len(), 48);
    assert!(c.terminals.iter().all(|t| t.name != "P2_7"));
    assert_eq!(c.pin_rules.len(), 3);
    // Nothing uncertain was taken, so nothing blocks on F8.
    assert!(c.review.as_deref().is_some_and(|r| r.uncertain.is_empty()));
    let report = check(&engine, CheckTarget::Draft(id))?;
    assert!(!report.findings.iter().any(|f| f.code == "pinout.uncertain"));
    Ok(())
}

#[test]
fn document_problems_are_findings_and_unreadable_documents_refuse() -> Fallible<()> {
    let engine = Engine::default();
    let before = Snapshot::of(&engine);
    let mut document = exl48()?;
    // Findings: an undeclared peripheral, a default that is not a
    // function, a number used twice and a stated count that disagrees.
    let pins = &mut document.pins;
    if let Some(pin) = pins.iter_mut().find(|p| p.row == "r9") {
        if let Some(f) = pin.functions.iter_mut().find(|f| f.label == "uart0_cts") {
            f.peripheral = Some("UART9".into());
        }
        pin.default = Some("gpio_hiz".into());
    }
    if let Some(pin) = pins.iter_mut().find(|p| p.row == "r10") {
        pin.number.insert("LQFP-48".into(), "9".into());
    }
    if let Some(variant) = document.variants.first_mut() {
        variant.terminal_count = 50;
    }
    let plan = preview(&engine, &new_target(), &document)?;
    let codes: Vec<&str> = plan.findings.iter().map(|f| f.code.as_str()).collect();
    for code in [
        "function.resource_unknown",
        "function.design_default",
        "package.designation",
        "package.terminal_count",
    ] {
        assert!(codes.contains(&code), "{code}: {codes:?}");
    }
    // Refusals: format, duplicate rows, undeclared variants, unknown
    // excepted rows.
    let base = exl48()?;
    let mut wrong_format = base.clone();
    wrong_format.format = 2;
    assert!(matches!(
        preview(&engine, &new_target(), &wrong_format),
        Err(Error::Unsupported(_))
    ));
    let mut duplicate = base.clone();
    if let Some(pin) = duplicate.pins.get_mut(1) {
        pin.row = "r1".into();
    }
    assert!(matches!(
        preview(&engine, &new_target(), &duplicate),
        Err(Error::Invalid(_))
    ));
    // A reserved row with a function: the refusal names its rule, the
    // row's class and an example of the row as it should be.
    let mut reserved = base.clone();
    if let Some(pin) = reserved.pins.iter_mut().find(|p| !p.functions.is_empty()) {
        pin.class = crate::library::pinout::PinoutClass::Reserved;
    }
    let refused = preview(&engine, &new_target(), &reserved);
    let Err(error) = refused else {
        return Err("a reserved row with functions previews".into());
    };
    assert_eq!(error.rule(), Some("pinout.class_functions"), "{error}");
    let text = error.to_string();
    assert!(
        text.contains("class reserved") && text.contains("\"functions\": []"),
        "{text}"
    );
    let mut undeclared = base.clone();
    if let Some(pin) = undeclared.pins.first_mut() {
        pin.number.insert("SOIC-8".into(), "1".into());
    }
    assert!(matches!(
        preview(&engine, &new_target(), &undeclared),
        Err(Error::Invalid(_))
    ));
    let mut engine = engine;
    let plan = preview(&engine, &new_target(), &base)?;
    let refused = apply(
        &mut engine,
        &new_target(),
        &base,
        plan.base,
        PinoutAccept::Except(vec!["r999".into()]),
    );
    assert!(matches!(refused, Err(Error::Invalid(_))), "{refused:?}");
    before.assert_kept(&engine, "refused documents");
    Ok(())
}

#[test]
fn the_fixture_is_its_own_schema_and_a_round_trip() -> Fallible<()> {
    let document = exl48()?;
    let text = serde_json::to_string(&document)?;
    let back: PinoutDocument = serde_json::from_str(&text)?;
    assert_eq!(back, document);
    let schema = crate::schemas();
    assert!(schema["pinout"]["properties"]["pins"].is_object());
    Ok(())
}

#[test]
fn datasheet_part_selects_typed_fields_atomically() -> Fallible<()> {
    use crate::commands::{PartDatasheet, PrintedRating};
    use crate::fields::{FieldValue, SpecMeaning};
    use crate::library::{Basis, ReferenceKind};
    let mut engine = Engine::demo()?;
    let (id, revision) = engine
        .project()
        .library
        .latest_components()
        .into_iter()
        .find(|c| c.definition.implementations.len() == 1)
        .map(|c| (c.id, c.revision))
        .ok_or("no demo component")?;
    if engine.drafts().get(id).is_none() {
        engine.apply(
            engine.revision(),
            Operation::Library(LibraryCommand::DraftFrom {
                revision: crate::ids::ComponentRef::new(id, revision).erased(),
            }),
        )?;
    }
    let draft = |value: &str| {
        Operation::Library(LibraryCommand::DraftPart {
            component: id,
            manufacturer: "ExampleCo".into(),
            mpn: "EX-DEMO-R".into(),
            binding: None,
            description: None,
            package_code: None,
            datasheet: Some(Box::new(PartDatasheet {
                title: "EX-DEMO-R.pdf".into(),
                ratings: vec![PrintedRating {
                    field: "Rated current".into(),
                    value: value.into(),
                    meaning: SpecMeaning::MinimumRating,
                    kind: None,
                    conditions: Vec::new(),
                    citation: None,
                }],
            })),
        })
    };
    let before = Snapshot::of(&engine);
    for value in ["500", "500m", "500mV"] {
        assert!(engine.apply(engine.revision(), draft(value)).is_err());
        before.assert_kept(&engine, "an invalid current");
    }
    let Outcome::DraftCreated { id: part } = engine.apply(engine.revision(), draft("500 mA"))?
    else {
        return Err("missing Part".into());
    };
    let Definition::Part(body) = &engine.drafts().get(part).ok_or("missing draft")?.definition
    else {
        return Err("wrong draft".into());
    };
    assert_eq!(body.provenance.basis, Basis::FromReference(1));
    assert_eq!(body.references[0].kind, ReferenceKind::Datasheet);
    assert_eq!(body.references[0].title, "EX-DEMO-R.pdf");
    assert_eq!(body.next_local, 2);
    let spec = &body.specs[0];
    assert_eq!(spec.meaning, SpecMeaning::MinimumRating);
    assert!(matches!(&spec.value, FieldValue::Quantity { si, .. } if si.to_string() == "0.5"));
    assert_eq!(
        component(&engine, id)?
            .field(spec.field.id)
            .map(|s| s.field),
        Some(spec.field)
    );
    engine.apply(
        engine.revision(),
        Operation::Library(LibraryCommand::Publish {
            drafts: vec![id, part],
            close: true,
        }),
    )?;
    Ok(())
}

/// `library.draft_part` drafts a component's manufacturer Part pinning the
/// component's latest revision and its one binding; it publishes as any
/// Part, and an empty part number is refused with nothing changed.
#[test]
fn a_component_gets_its_manufacturer_part_as_a_draft() -> Fallible<()> {
    let mut engine = Engine::demo()?;
    let (id, revision, binding) = engine
        .project()
        .library
        .latest_components()
        .into_iter()
        .find_map(|c| match c.definition.implementations.as_slice() {
            [only] => Some((c.id, c.revision, *only)),
            _ => None,
        })
        .ok_or("a demo component with one binding")?;
    // Its published revision, not a draft of it, is what the Part pins
    // here, so the Part publishes on its own.
    if engine.drafts().get(id).is_some() {
        engine.apply(
            engine.revision(),
            Operation::Library(LibraryCommand::DiscardDraft { id }),
        )?;
    }
    let before = Snapshot::of(&engine);
    let empty = engine.apply(
        engine.revision(),
        Operation::Library(LibraryCommand::DraftPart {
            component: id,
            manufacturer: "ExampleCo".into(),
            mpn: " ".into(),
            binding: None,
            description: None,
            package_code: None,
            datasheet: None,
        }),
    );
    assert!(matches!(empty, Err(Error::Invalid(_))), "{empty:?}");
    before.assert_kept(&engine, "an empty part number");
    let Outcome::DraftCreated { id: part } = engine.apply(
        engine.revision(),
        Operation::Library(LibraryCommand::DraftPart {
            component: id,
            manufacturer: "ExampleCo".into(),
            mpn: "EX-DEMO-1".into(),
            binding: None,
            description: None,
            package_code: None,
            datasheet: None,
        }),
    )?
    else {
        return Err("no Part draft".into());
    };
    let draft = engine.drafts().get(part).ok_or("the Part draft")?;
    assert_eq!(draft.meta.name, "ExampleCo EX-DEMO-1");
    let Definition::Part(body) = &draft.definition else {
        return Err("not a Part".into());
    };
    assert_eq!(body.mpn, "EX-DEMO-1");
    // The component's draft, when it has one, is what the Part pins: the
    // revision publishing the draft makes.
    let pinned = engine
        .drafts()
        .get(id)
        .and_then(|d| d.pending())
        .unwrap_or(revision);
    assert_eq!(body.component, crate::ids::ComponentRef::new(id, pinned));
    assert_eq!(body.binding, binding);
    engine.apply(
        engine.revision(),
        Operation::Library(LibraryCommand::Publish {
            drafts: vec![part],
            close: true,
        }),
    )?;
    assert!(engine.project().library.parts.iter().any(|p| p.id == part));
    Ok(())
}

/// A component whose symbol has no unit yet (Blank component, then Paste
/// table…) gets the block symbol on import: a unit with a pin for every
/// terminal, so the Symbol tab has something to draw on.
#[test]
fn an_import_into_a_draft_without_a_symbol_unit_draws_the_block_symbol() -> Fallible<()> {
    let mut engine = Engine::default();
    let document = exl48()?;
    let applied = import_new(&mut engine, &document)?;
    let id = *applied.drafts.first().ok_or("no component")?;
    let symbol_id = component(&engine, id)?
        .representations
        .first()
        .map(|r| r.id)
        .ok_or("no symbol")?;
    let draft = engine
        .drafts()
        .get(symbol_id)
        .ok_or("symbol draft")?
        .clone();
    let Definition::Symbol(mut empty) = draft.definition.clone() else {
        return Err("not a symbol".into());
    };
    empty.units.clear();
    engine.apply(
        engine.revision(),
        Operation::Library(LibraryCommand::Edit {
            edits: vec![DraftEdit {
                id: symbol_id,
                meta: draft.meta,
                definition: Definition::Symbol(empty),
            }],
        }),
    )?;
    let target = PinoutTarget::Draft { id };
    let plan = preview(&engine, &target, &document)?;
    apply(
        &mut engine,
        &target,
        &document,
        plan.base,
        PinoutAccept::All,
    )?;
    let Some(Definition::Symbol(symbol)) = engine.drafts().get(symbol_id).map(|d| &d.definition)
    else {
        return Err("no symbol draft".into());
    };
    let terminals = component(&engine, id)?.terminals;
    let unit = symbol.units.first().ok_or("still no unit")?;
    assert_eq!(unit.pins.len(), terminals.len());
    assert!(terminals.iter().all(|t| unit.pin(t.id).is_some()));
    Ok(())
}

/// GUI run 3 (C6): a Blank component's working set has a package with no
/// terminals and a binding that maps nothing. Paste table… then numbers
/// the package from the rows and maps each number to its row's terminal,
/// as a new import does, so a generator's package (`terminals matched by
/// number`) lands every terminal. Names are never matched.
#[test]
fn an_import_into_an_empty_working_set_numbers_its_package() -> Fallible<()> {
    use crate::library::{BindingDefinition, PackageDefinition};
    let mut engine = Engine::default();
    let document = exl48()?;
    let applied = import_new(&mut engine, &document)?;
    let id = *applied.drafts.first().ok_or("no component")?;
    let first = component(&engine, id)?;
    let binding_id = first
        .implementations
        .first()
        .map(|b| b.id)
        .ok_or("binding")?;
    let binding_draft = engine
        .drafts()
        .get(binding_id)
        .ok_or("binding draft")?
        .clone();
    let Definition::Binding(binding) = binding_draft.definition.clone() else {
        return Err("not a binding".into());
    };
    let package_id = binding.package.id;
    let package_draft = engine
        .drafts()
        .get(package_id)
        .ok_or("package draft")?
        .clone();
    let Definition::Package(package) = package_draft.definition.clone() else {
        return Err("not a package".into());
    };
    // Empty them, as Blank component leaves them.
    engine.apply(
        engine.revision(),
        Operation::Library(LibraryCommand::Edit {
            edits: vec![
                DraftEdit {
                    id: binding_id,
                    meta: binding_draft.meta,
                    definition: Definition::Binding(BindingDefinition {
                        mappings: Vec::new(),
                        ..binding
                    }),
                },
                DraftEdit {
                    id: package_id,
                    meta: package_draft.meta,
                    definition: Definition::Package(PackageDefinition {
                        terminals: Vec::new(),
                        ..package
                    }),
                },
            ],
        }),
    )?;
    // A pasted table names one package, as the Pins tab's does.
    let mut document = document;
    document.variants.retain(|v| v.name == "QFN-48");
    for pin in &mut document.pins {
        pin.number.retain(|variant, _| variant == "QFN-48");
    }
    let target = PinoutTarget::Draft { id };
    let plan = preview(&engine, &target, &document)?;
    apply(
        &mut engine,
        &target,
        &document,
        plan.base,
        PinoutAccept::All,
    )?;
    let Some(Definition::Package(numbered)) =
        engine.drafts().get(package_id).map(|d| &d.definition)
    else {
        return Err("no package".into());
    };
    let Some(Definition::Binding(mapped)) = engine.drafts().get(binding_id).map(|d| &d.definition)
    else {
        return Err("no binding".into());
    };
    let variant = &document.variants.first().ok_or("variant")?.name;
    let after = component(&engine, id)?;
    // Every number of every row is a package terminal mapped to a
    // terminal of that row's name (the fixture has several VDD rows, each
    // its own terminal), and no terminal is mapped twice by one number.
    for pin in &document.pins {
        let Some(numbers) = pin.number.get(variant) else {
            continue;
        };
        for number in numbers.iter() {
            let physical = numbered
                .terminals
                .iter()
                .find(|t| &t.designation == number)
                .ok_or_else(|| format!("no package terminal {number}"))?;
            let maps: Vec<_> = mapped
                .mappings
                .iter()
                .filter(|m| m.package_terminal == physical.id)
                .collect();
            assert_eq!(maps.len(), 1, "{number}");
            let name = maps
                .first()
                .and_then(|m| after.terminal(m.terminal))
                .map(|t| t.name.as_str());
            assert_eq!(name, Some(pin.name.as_str()), "{number}");
        }
    }
    Ok(())
}

#[test]
fn sn74hc595_pinout_output_enable_staging_roundtrip_and_validation() -> Fallible<()> {
    use crate::diagnostics::FindingCode;
    use crate::functions::{Drive, EnablePolarity, OutputEnable};

    let sn74hc595_json = r#"{
        "format": 1,
        "device": {
            "name": "SN74HC595",
            "reference": { "title": "TI SN74HC595 Datasheet" }
        },
        "variants": [
            { "name": "SOIC-16", "terminal_count": 5 }
        ],
        "pins": [
            {
                "row": "r1",
                "number": { "SOIC-16": "15" },
                "name": "QA",
                "class": "electrical",
                "functions": [{
                    "label": "qa",
                    "direction": "output",
                    "signal": "digital",
                    "drive": "tri_state",
                    "output_enable": { "control": "OE#", "polarity": "active_low" }
                }]
            },
            {
                "row": "r2",
                "number": { "SOIC-16": "9" },
                "name": "QH'",
                "class": "electrical",
                "functions": [{
                    "label": "qh_prime",
                    "direction": "output",
                    "signal": "digital",
                    "drive": "push_pull"
                }]
            },
            {
                "row": "r3",
                "number": { "SOIC-16": "13" },
                "name": "OE#",
                "class": "electrical",
                "functions": [{
                    "label": "oe_n",
                    "direction": "input",
                    "signal": "digital",
                    "drive": "none"
                }]
            },
            {
                "row": "r4",
                "number": { "SOIC-16": "1" },
                "name": "RSVD",
                "class": "reserved",
                "functions": [],
                "note": "Reserved: leave open."
            },
            {
                "row": "r5",
                "number": { "SOIC-16": "2" },
                "name": "NC",
                "class": "device_nc",
                "functions": []
            }
        ]
    }"#;

    let doc: PinoutDocument = serde_json::from_str(sn74hc595_json)?;
    let mut engine = Engine::default();
    let target = PinoutTarget::New {
        name: "SN74HC595".into(),
        row: None,
    };
    let plan = preview(&engine, &target, &doc)?;
    let fn_or_pinout_blocking: Vec<_> = plan
        .findings
        .iter()
        .filter(|f| {
            f.blocks.is_some() && (f.code.starts_with("function.") || f.code.starts_with("pinout."))
        })
        .collect();
    assert!(
        fn_or_pinout_blocking.is_empty(),
        "expected no function/pinout blocking findings: {fn_or_pinout_blocking:?}"
    );
    let applied = apply(&mut engine, &target, &doc, plan.base, PinoutAccept::All)?;
    let comp_id = *applied.drafts.first().ok_or("component draft")?;
    let c = component(&engine, comp_id)?;

    let oe_id = terminal_named(&c, "OE#")?;
    let qa = c
        .terminals
        .iter()
        .find(|t| t.name == "QA")
        .ok_or("QA terminal")?;
    let qa_fn = qa
        .functions()
        .and_then(|tf| tf.functions.first())
        .ok_or("QA function")?;
    assert_eq!(qa_fn.drive, Drive::TriState);
    assert_eq!(
        qa_fn.output_enable,
        Some(OutputEnable {
            control: oe_id,
            polarity: EnablePolarity::ActiveLow,
        })
    );

    let qhp = c
        .terminals
        .iter()
        .find(|t| t.name == "QH'")
        .ok_or("QH' terminal")?;
    let qhp_fn = qhp
        .functions()
        .and_then(|tf| tf.functions.first())
        .ok_or("QH' function")?;
    assert_eq!(qhp_fn.drive, Drive::PushPull);
    assert_eq!(qhp_fn.output_enable, None);

    // Reserved stays Reserved (never silently converted to DeviceNc).
    let rsvd = c
        .terminals
        .iter()
        .find(|t| t.name == "RSVD")
        .ok_or("RSVD terminal")?;
    assert!(matches!(rsvd.class, TerminalClass::Reserved));
    let nc = c
        .terminals
        .iter()
        .find(|t| t.name == "NC")
        .ok_or("NC terminal")?;
    assert!(matches!(nc.class, TerminalClass::DeviceNc));

    // JSON roundtrip of ComponentDefinition keeps output_enable on QA and omits it on QH'.
    let serialized = serde_json::to_string(&c)?;
    let roundtripped: ComponentDefinition = serde_json::from_str(&serialized)?;
    assert_eq!(roundtripped, c);
    let qhp_json = serde_json::to_string(qhp_fn)?;
    assert!(!qhp_json.contains("output_enable"), "{qhp_json}");

    // 1. output_enable on push_pull is rejected with blocking function.combination.
    let mut bad_drive = doc.clone();
    bad_drive.pins[1].functions[0].output_enable =
        Some(crate::library::pinout::PinoutOutputEnable {
            control: "OE#".into(),
            polarity: EnablePolarity::ActiveLow,
        });
    let plan = preview(&engine, &target, &bad_drive)?;
    assert!(
        plan.findings.iter().any(|f| {
            f.code == FindingCode::FunctionCombination && f.blocks_stage(Stage::Publish)
        }),
        "{:?}",
        plan.findings
    );

    // 2. output_enable naming a missing pin, itself, a reserved pin, or a device_nc pin is rejected.
    for bad_name in ["MISSING_OE", "QA", "RSVD", "NC"] {
        let mut bad_ctrl = doc.clone();
        bad_ctrl.pins[0].functions[0].output_enable =
            Some(crate::library::pinout::PinoutOutputEnable {
                control: bad_name.into(),
                polarity: EnablePolarity::ActiveLow,
            });
        let plan = preview(&engine, &target, &bad_ctrl)?;
        assert!(
            plan.findings.iter().any(|f| {
                f.code == FindingCode::FunctionOutputEnable && f.blocks_stage(Stage::Publish)
            }),
            "control '{bad_name}' should fail: {:?}",
            plan.findings
        );
    }

    Ok(())
}

#[test]
fn pin_decorations_round_trip_and_ambiguity_review() -> Fallible<()> {
    use crate::functions::{Direction, Drive, EnablePolarity, SignalKind};
    use crate::library::Decorations;
    use crate::library::pinout::{
        ClockEdge, PINOUT_FORMAT, PinNumbers, PinPolarity, PinoutClass, PinoutDevice,
        PinoutFunction, PinoutPeripheral, PinoutPin, PinoutReference, PinoutRole, PinoutVariant,
    };
    use std::collections::BTreeMap;

    let mut engine = Engine::default();
    let doc = PinoutDocument {
        format: PINOUT_FORMAT,
        device: PinoutDevice {
            name: "GEN-SR8".into(),
            reference: PinoutReference {
                title: "GEN-SR8 Datasheet".into(),
                document_revision: None,
                url: None,
            },
        },
        variants: vec![PinoutVariant {
            name: "SOIC-8".into(),
            terminal_count: 8,
            package_row: None,
        }],
        peripherals: vec![PinoutPeripheral {
            label: "SPI0".into(),
            kind: Some("spi".into()),
            interface: Some("spi".into()),
            roles: vec![PinoutRole {
                label: "sck".into(),
                signal: Some("SCK".into()),
                capacity: 1,
                required_when_used: false,
                interface_role: Some("sck".into()),
            }],
        }],
        pins: vec![
            // 1. Explicit active_low polarity (plain name, no slash/hash) -> inverted bubble
            PinoutPin {
                row: "r1".into(),
                number: BTreeMap::from([("SOIC-8".into(), PinNumbers::from("1"))]),
                name: "CLR".into(),
                class: PinoutClass::Electrical,
                gpio: None,
                options: Default::default(),
                polarity: Some(PinPolarity::ActiveLow),
                clock_edge: None,
                functions: vec![PinoutFunction {
                    label: "CLR".into(),
                    direction: Direction::Input,
                    signal: SignalKind::Digital,
                    drive: Drive::None,
                    output_enable: None,
                    peripheral: None,
                    role: None,
                    mux: None,
                    mux_table: None,
                    voltage_min_mv: None,
                    voltage_max_mv: None,
                    current_max_ua: None,
                    current_kind: None,
                    max_rate_khz: None,
                    min_edge_ps: None,
                    electrical_source: None,
                    electrical_conditions: Vec::new(),
                    electrical_facts: Vec::new(),
                }],
                default: None,
                source: None,
                uncertain: false,
                note: Some("Active-low shift register clear".into()),
            },
            // 2. Explicit rising clock_edge -> clock triangle only
            PinoutPin {
                row: "r2".into(),
                number: BTreeMap::from([("SOIC-8".into(), PinNumbers::from("2"))]),
                name: "SRCLK".into(),
                class: PinoutClass::Electrical,
                gpio: None,
                options: Default::default(),
                polarity: None,
                clock_edge: Some(ClockEdge::Rising),
                functions: vec![PinoutFunction {
                    label: "SRCLK".into(),
                    direction: Direction::Input,
                    signal: SignalKind::Digital,
                    drive: Drive::None,
                    output_enable: None,
                    peripheral: None,
                    role: None,
                    mux: None,
                    mux_table: None,
                    voltage_min_mv: None,
                    voltage_max_mv: None,
                    current_max_ua: None,
                    current_kind: None,
                    max_rate_khz: None,
                    min_edge_ps: None,
                    electrical_source: None,
                    electrical_conditions: Vec::new(),
                    electrical_facts: Vec::new(),
                }],
                default: None,
                source: None,
                uncertain: false,
                note: None,
            },
            // 3. Explicit falling clock_edge -> BOTH clock triangle AND inversion bubble
            PinoutPin {
                row: "r3".into(),
                number: BTreeMap::from([("SOIC-8".into(), PinNumbers::from("3"))]),
                name: "LATCH".into(),
                class: PinoutClass::Electrical,
                gpio: None,
                options: Default::default(),
                polarity: None,
                clock_edge: Some(ClockEdge::Falling),
                functions: vec![PinoutFunction {
                    label: "LATCH".into(),
                    direction: Direction::Input,
                    signal: SignalKind::Digital,
                    drive: Drive::None,
                    output_enable: None,
                    peripheral: None,
                    role: None,
                    mux: None,
                    mux_table: None,
                    voltage_min_mv: None,
                    voltage_max_mv: None,
                    current_max_ua: None,
                    current_kind: None,
                    max_rate_khz: None,
                    min_edge_ps: None,
                    electrical_source: None,
                    electrical_conditions: Vec::new(),
                    electrical_facts: Vec::new(),
                }],
                default: None,
                source: None,
                uncertain: false,
                note: None,
            },
            // 4. Tri-state output controlled by OE (active_low) -> pin 5 gets inverted bubble
            PinoutPin {
                row: "r4".into(),
                number: BTreeMap::from([("SOIC-8".into(), PinNumbers::from("4"))]),
                name: "QA".into(),
                class: PinoutClass::Electrical,
                gpio: None,
                options: Default::default(),
                polarity: None,
                clock_edge: None,
                functions: vec![PinoutFunction {
                    label: "QA".into(),
                    direction: Direction::Output,
                    signal: SignalKind::Digital,
                    drive: Drive::TriState,
                    output_enable: Some(crate::library::pinout::PinoutOutputEnable {
                        control: "OE".into(),
                        polarity: EnablePolarity::ActiveLow,
                    }),
                    peripheral: None,
                    role: None,
                    mux: None,
                    mux_table: None,
                    voltage_min_mv: None,
                    voltage_max_mv: None,
                    current_max_ua: None,
                    current_kind: None,
                    max_rate_khz: None,
                    min_edge_ps: None,
                    electrical_source: None,
                    electrical_conditions: Vec::new(),
                    electrical_facts: Vec::new(),
                }],
                default: None,
                source: None,
                uncertain: false,
                note: None,
            },
            // 5. Plain-named OE referenced as active_low by output_enable -> inverted bubble
            PinoutPin {
                row: "r5".into(),
                number: BTreeMap::from([("SOIC-8".into(), PinNumbers::from("5"))]),
                name: "OE".into(),
                class: PinoutClass::Electrical,
                gpio: None,
                options: Default::default(),
                polarity: None,
                clock_edge: None,
                functions: vec![PinoutFunction {
                    label: "OE".into(),
                    direction: Direction::Input,
                    signal: SignalKind::Digital,
                    drive: Drive::None,
                    output_enable: None,
                    peripheral: None,
                    role: None,
                    mux: None,
                    mux_table: None,
                    voltage_min_mv: None,
                    voltage_max_mv: None,
                    current_max_ua: None,
                    current_kind: None,
                    max_rate_khz: None,
                    min_edge_ps: None,
                    electrical_source: None,
                    electrical_conditions: Vec::new(),
                    electrical_facts: Vec::new(),
                }],
                default: None,
                source: None,
                uncertain: false,
                note: None,
            },
            // 6. Clock peripheral role (`sck`) -> clock triangle even without clock_edge
            PinoutPin {
                row: "r6".into(),
                number: BTreeMap::from([("SOIC-8".into(), PinNumbers::from("6"))]),
                name: "BUS_S".into(),
                class: PinoutClass::Electrical,
                gpio: None,
                options: Default::default(),
                polarity: None,
                clock_edge: None,
                functions: vec![PinoutFunction {
                    label: "SPI0_SCK".into(),
                    direction: Direction::Input,
                    signal: SignalKind::Digital,
                    drive: Drive::None,
                    output_enable: None,
                    peripheral: Some("SPI0".into()),
                    role: Some("sck".into()),
                    mux: None,
                    mux_table: None,
                    voltage_min_mv: None,
                    voltage_max_mv: None,
                    current_max_ua: None,
                    current_kind: None,
                    max_rate_khz: None,
                    min_edge_ps: None,
                    electrical_source: None,
                    electrical_conditions: Vec::new(),
                    electrical_facts: Vec::new(),
                }],
                default: None,
                source: None,
                uncertain: false,
                note: None,
            },
            // 7. Ambiguous active-low prose note without explicit polarity -> AmbiguousDecoration
            PinoutPin {
                row: "r7".into(),
                number: BTreeMap::from([("SOIC-8".into(), PinNumbers::from("7"))]),
                name: "ENABLE".into(),
                class: PinoutClass::Electrical,
                gpio: None,
                options: Default::default(),
                polarity: None,
                clock_edge: None,
                functions: vec![PinoutFunction {
                    label: "ENABLE".into(),
                    direction: Direction::Input,
                    signal: SignalKind::Digital,
                    drive: Drive::None,
                    output_enable: None,
                    peripheral: None,
                    role: None,
                    mux: None,
                    mux_table: None,
                    voltage_min_mv: None,
                    voltage_max_mv: None,
                    current_max_ua: None,
                    current_kind: None,
                    max_rate_khz: None,
                    min_edge_ps: None,
                    electrical_source: None,
                    electrical_conditions: Vec::new(),
                    electrical_facts: Vec::new(),
                }],
                default: None,
                source: None,
                uncertain: false,
                note: Some("Active low enable input".into()),
            },
            // 8. Ambiguous clock-named pin without clock_edge or clock role -> AmbiguousDecoration
            PinoutPin {
                row: "r8".into(),
                number: BTreeMap::from([("SOIC-8".into(), PinNumbers::from("8"))]),
                name: "RCLK".into(),
                class: PinoutClass::Electrical,
                gpio: None,
                options: Default::default(),
                polarity: None,
                clock_edge: None,
                functions: vec![PinoutFunction {
                    label: "RCLK".into(),
                    direction: Direction::Input,
                    signal: SignalKind::Digital,
                    drive: Drive::None,
                    output_enable: None,
                    peripheral: None,
                    role: None,
                    mux: None,
                    mux_table: None,
                    voltage_min_mv: None,
                    voltage_max_mv: None,
                    current_max_ua: None,
                    current_kind: None,
                    max_rate_khz: None,
                    min_edge_ps: None,
                    electrical_source: None,
                    electrical_conditions: Vec::new(),
                    electrical_facts: Vec::new(),
                }],
                default: None,
                source: None,
                uncertain: false,
                note: None,
            },
        ],
        rules: Vec::new(),
    };

    let target = PinoutTarget::New {
        name: "GEN-SR8".into(),
        row: None,
    };
    let plan = preview(&engine, &target, &doc)?;
    let ambig_rows: Vec<&str> = plan
        .review
        .iter()
        .filter(|r| {
            r.reason == ReviewReason::Uncertain && r.message.starts_with("Ambiguous decoration:")
        })
        .map(|r| r.row.as_str())
        .collect();
    assert_eq!(ambig_rows, vec!["r7", "r8"], "{:?}", plan.review);

    let applied = apply(&mut engine, &target, &doc, plan.base, PinoutAccept::All)?;
    let comp_id = *applied.drafts.first().ok_or("component")?;
    let sym_id = *applied.drafts.get(1).ok_or("symbol")?;
    let comp = component(&engine, comp_id)?;
    let sym = match &engine
        .drafts()
        .get(sym_id)
        .ok_or("symbol draft")?
        .definition
    {
        Definition::Symbol(s) => s,
        other => return Err(format!("expected symbol, got {other:?}").into()),
    };
    let dec_of = |name: &str| -> Result<Decorations, String> {
        let tid = comp
            .terminals
            .iter()
            .find(|t| t.name == name)
            .ok_or_else(|| format!("missing terminal {name}"))?
            .id;
        sym.units
            .iter()
            .flat_map(|u| u.pins.iter())
            .find(|p| p.terminal == tid)
            .map(|p| p.decorations)
            .ok_or_else(|| format!("missing symbol pin {name}"))
    };
    assert_eq!(
        dec_of("CLR")?,
        Decorations {
            inverted: true,
            clock: false
        }
    );
    assert_eq!(
        dec_of("SRCLK")?,
        Decorations {
            inverted: false,
            clock: true
        }
    );
    assert_eq!(
        dec_of("LATCH")?,
        Decorations {
            inverted: true,
            clock: true
        }
    );
    assert_eq!(
        dec_of("QA")?,
        Decorations {
            inverted: false,
            clock: false
        }
    );
    assert_eq!(
        dec_of("OE")?,
        Decorations {
            inverted: true,
            clock: false
        }
    );
    assert_eq!(
        dec_of("BUS_S")?,
        Decorations {
            inverted: false,
            clock: true
        }
    );
    assert_eq!(
        dec_of("ENABLE")?,
        Decorations {
            inverted: false,
            clock: false
        }
    );
    assert_eq!(
        dec_of("RCLK")?,
        Decorations {
            inverted: false,
            clock: false
        }
    );

    // Re-importing onto the existing draft with ENABLE active_low and RCLK rising
    // updates the existing symbol draft's Pin.decorations in place and clears the review items.
    let mut updated = doc.clone();
    updated.pins[6].polarity = Some(PinPolarity::ActiveLow);
    updated.pins[7].clock_edge = Some(ClockEdge::Rising);
    let draft_target = PinoutTarget::Draft { id: comp_id };
    let plan2 = preview(&engine, &draft_target, &updated)?;
    assert!(
        !plan2.review.iter().any(|r| {
            r.reason == ReviewReason::Uncertain && r.message.starts_with("Ambiguous decoration:")
        }),
        "{:?}",
        plan2.review
    );
    apply(
        &mut engine,
        &draft_target,
        &updated,
        plan2.base,
        PinoutAccept::All,
    )?;
    let sym2 = match &engine
        .drafts()
        .get(sym_id)
        .ok_or("symbol draft 2")?
        .definition
    {
        Definition::Symbol(s) => s,
        other => return Err(format!("expected symbol, got {other:?}").into()),
    };
    let dec2_of = |name: &str| -> Result<Decorations, String> {
        let tid = comp
            .terminals
            .iter()
            .find(|t| t.name == name)
            .ok_or_else(|| format!("missing terminal {name}"))?
            .id;
        sym2.units
            .iter()
            .flat_map(|u| u.pins.iter())
            .find(|p| p.terminal == tid)
            .map(|p| p.decorations)
            .ok_or_else(|| format!("missing symbol pin {name}"))
    };
    assert_eq!(
        dec2_of("ENABLE")?,
        Decorations {
            inverted: true,
            clock: false
        }
    );
    assert_eq!(
        dec2_of("RCLK")?,
        Decorations {
            inverted: false,
            clock: true
        }
    );
    Ok(())
}

#[test]
fn b3_differential_pair_suffix_b_has_no_inversion_bubble_while_active_low_still_works()
-> Fallible<()> {
    use crate::functions::{Direction, Drive, SignalKind};
    use crate::library::Decorations;
    use crate::library::pinout::{
        PINOUT_FORMAT, PinNumbers, PinoutClass, PinoutDevice, PinoutFunction, PinoutPin,
        PinoutReference, PinoutVariant,
    };
    use std::collections::BTreeMap;

    let mut engine = Engine::default();
    let make_pin = |n: u32, name: &str, dir: Direction, signal: SignalKind| PinoutPin {
        row: format!("r{n}"),
        number: BTreeMap::from([("SOIC-8".into(), PinNumbers::from(n.to_string()))]),
        name: name.into(),
        class: PinoutClass::Electrical,
        gpio: None,
        options: Default::default(),
        polarity: None,
        clock_edge: None,
        functions: vec![PinoutFunction {
            label: name.into(),
            direction: dir,
            signal,
            drive: Drive::None,
            output_enable: None,
            peripheral: None,
            role: None,
            mux: None,
            mux_table: None,
            voltage_min_mv: None,
            voltage_max_mv: None,
            current_max_ua: None,
            current_kind: None,
            max_rate_khz: None,
            min_edge_ps: None,
            electrical_source: None,
            electrical_conditions: Vec::new(),
            electrical_facts: Vec::new(),
        }],
        default: None,
        source: None,
        uncertain: false,
        note: None,
    };
    let doc = PinoutDocument {
        format: PINOUT_FORMAT,
        device: PinoutDevice {
            name: "DIFF-TEST".into(),
            reference: PinoutReference {
                title: "diff.pdf".into(),
                url: None,
                document_revision: None,
            },
        },
        variants: vec![PinoutVariant {
            name: "SOIC-8".into(),
            terminal_count: 8,
            package_row: None,
        }],
        peripherals: Vec::new(),
        pins: vec![
            make_pin(1, "SIG_A", Direction::Bidirectional, SignalKind::Analog),
            make_pin(2, "SIG_B", Direction::Bidirectional, SignalKind::Analog),
            make_pin(3, "RS485_A", Direction::Bidirectional, SignalKind::Digital),
            make_pin(4, "RS485_B", Direction::Bidirectional, SignalKind::Digital),
            make_pin(5, "/RESET", Direction::Input, SignalKind::Digital),
            make_pin(6, "~{CS}", Direction::Input, SignalKind::Digital),
            make_pin(7, "~{Q}H", Direction::Output, SignalKind::Digital),
            make_pin(8, "QH", Direction::Output, SignalKind::Digital),
        ],
        rules: Vec::new(),
    };
    let target = PinoutTarget::New {
        name: "DIFF-TEST".into(),
        row: None,
    };
    let plan = preview(&engine, &target, &doc)?;
    let applied = apply(&mut engine, &target, &doc, plan.base, PinoutAccept::All)?;
    let comp_id = *applied.drafts.first().ok_or("component")?;
    let sym_id = *applied.drafts.get(1).ok_or("symbol")?;
    let comp = component(&engine, comp_id)?;
    let sym = match &engine.drafts().get(sym_id).ok_or("sym")?.definition {
        Definition::Symbol(s) => s,
        other => return Err(format!("expected symbol, got {other:?}").into()),
    };
    let dec_of = |name: &str| -> Result<Decorations, String> {
        let tid = comp
            .terminals
            .iter()
            .find(|t| t.name == name)
            .ok_or_else(|| format!("missing terminal {name}"))?
            .id;
        sym.units
            .iter()
            .flat_map(|u| u.pins.iter())
            .find(|p| p.terminal == tid)
            .map(|p| p.decorations)
            .ok_or_else(|| format!("missing symbol pin {name}"))
    };
    // Differential / channel pairs ending in _B MUST NOT get an inversion bubble!
    assert!(!dec_of("SIG_A")?.inverted, "SIG_A must not be inverted");
    assert!(
        !dec_of("SIG_B")?.inverted,
        "SIG_B paired with SIG_A must NOT get an inversion bubble"
    );
    assert!(!dec_of("RS485_A")?.inverted, "RS485_A must not be inverted");
    assert!(
        !dec_of("RS485_B")?.inverted,
        "RS485_B paired with RS485_A must NOT get an inversion bubble"
    );
    // Genuine active-low names MUST still get an inversion bubble, and ~{Q}H vs QH stay distinct!
    assert!(dec_of("/RESET")?.inverted, "/RESET must be inverted");
    assert!(dec_of("~{CS}")?.inverted, "~{{CS}} must be inverted");
    assert!(dec_of("~{Q}H")?.inverted, "~{{Q}}H must be inverted");
    assert!(!dec_of("QH")?.inverted, "QH must not be inverted");
    Ok(())
}
