//! Ported engine, schematic and net-identity behaviour on the instance model.
use super::support::*;
use crate::layout::{LayoutCommand, RouteRequest};
use crate::schematic::{self, SchematicCommand};
use crate::{Engine, Error, InstanceCommand, Layer, Operation, Result, Track, erc, format};
use serde_json::json;
use std::sync::Arc;

fn two_terminal(engine: &mut Engine) -> Result<Fixture> {
    component(
        engine,
        &Spec {
            name: "Two terminal",
            terminals: vec![(1, "A", input()), (2, "B", output())],
            units: vec![(1, "A", vec![(1, [-5.0, 0.0]), (2, [5.0, 0.0])])],
            package: vec![(1, "1"), (2, "2")],
            mapping: vec![(1, 1), (2, 2)],
            physical: true,
        },
    )
}

fn designator_edit(instance: u64, designator: &str) -> Operation {
    Operation::Instance(InstanceCommand::SetDesignator {
        instance,
        designator: designator.into(),
    })
}

#[test]
fn public_command_workflow_authors_connects_places_routes_and_undoes() -> Result<()> {
    let mut engine = Engine::demo()?;
    let (r1, r2) = (by_designator(&engine, "R1")?, by_designator(&engine, "R2")?);
    assert_eq!(engine.project().placements.len(), 2);
    assert_eq!(schematic::nets(engine.project()).len(), 3);
    let shared = net_of(&engine, ep(r1, 2))?;
    let shared_net = engine
        .project()
        .net(shared)
        .ok_or_else(|| Error::NotFound("shared net".into()))?;
    assert_eq!(shared_net.terminals, [ep(r1, 2), ep(r2, 1)]);
    assert_eq!(shared_net.name, format!("N{shared}"));
    let before_route = engine.project().clone();
    apply(
        &mut engine,
        Operation::Layout(LayoutCommand::Route {
            request: RouteRequest {
                net: shared,
                start: [9.2, 8.0],
                end: [14.8, 8.0],
                width: 0.3,
                layer: Layer::Top.into(),
            },
        }),
    )?;
    assert_eq!(engine.project().tracks.len(), 1);
    assert_eq!(engine.project().tracks[0].net, shared);
    let routed = engine.project().clone();
    engine.undo()?;
    assert_eq!(engine.project(), &before_route);
    engine.redo()?;
    assert_eq!(engine.project(), &routed);
    Ok(())
}

/// BUG-S2-01: a part not yet placed on the board has no pads, so its pins
/// join and leave a routed net directly (a GND port on a new part). A pin
/// with a pad on the board still needs the review.
#[test]
fn unplaced_pins_join_and_leave_routed_nets_directly() -> Result<()> {
    let mut engine = Engine::demo()?;
    let fixture = demo_fixture(&engine)?;
    let (r1, r2) = (by_designator(&engine, "R1")?, by_designator(&engine, "R2")?);
    let shared = net_of(&engine, ep(r1, 2))?;
    apply(
        &mut engine,
        Operation::Layout(LayoutCommand::Route {
            request: RouteRequest {
                net: shared,
                start: [9.2, 8.0],
                end: [14.8, 8.0],
                width: 0.3,
                layer: Layer::Top.into(),
            },
        }),
    )?;
    assert!(engine.project().routed_nets().contains(&shared));
    let (r3, _) = place(&mut engine, &fixture, "R3", 1, [30.0, 0.0])?;
    assert!(engine.project().placement_of(r3).is_none());
    // Joining: R3 pin 1 is wired into the routed net.
    connect(&mut engine, ep(r2, 1), ep(r3, 1))?;
    assert_eq!(net_of(&engine, ep(r3, 1))?, shared);
    let tracks = engine.project().tracks.clone();
    // Leaving: the wire to R3 goes again.
    let wire = engine
        .project()
        .wires_at(ep(r3, 1))
        .next()
        .map(|w| w.id)
        .ok_or_else(|| Error::NotFound("wire".into()))?;
    apply(
        &mut engine,
        Operation::Schematic(SchematicCommand::Disconnect { wire }),
    )?;
    assert_ne!(net_of(&engine, ep(r3, 1))?, shared);
    assert_eq!(engine.project().tracks, tracks, "no copper changed");
    // A placed pin leaving the routed net is still refused, unchanged.
    let wire = wire_between(&engine, ep(r1, 2), ep(r2, 1))?;
    let before = engine.project().clone();
    let revision = engine.revision();
    let refused = engine
        .apply(
            revision,
            Operation::Schematic(SchematicCommand::Disconnect { wire }),
        )
        .err()
        .ok_or_else(|| Error::Invalid("a placed pin left a routed net".into()))?;
    assert!(refused.to_string().contains("routed copper"), "{refused}");
    assert_eq!(engine.project(), &before);
    assert_eq!(engine.revision(), revision);
    Ok(())
}

#[test]
fn invalid_and_stale_commands_preserve_document_revision_and_redo() -> Result<()> {
    let mut engine = Engine::demo()?;
    let r1 = by_designator(&engine, "R1")?;
    apply(&mut engine, designator_edit(r1, "R10"))?;
    engine.undo()?;
    let before = engine.document().clone();
    let revision = engine.revision();
    let operation = Operation::Schematic(SchematicCommand::MoveUnit {
        occurrence: 999,
        position: pt([1.0, 2.0]),
    });
    assert!(matches!(
        engine.apply(0, operation.clone()),
        Err(Error::Stale { .. })
    ));
    assert!(matches!(
        engine.apply(revision, operation),
        Err(Error::NotFound(_))
    ));
    let unknown_field = json!({"editor":"Schematic","operation":{"command":"symbol.move_unit","params":{"occurrence":2,"position":[1,2],"unexpected":true}}});
    assert!(serde_json::from_value::<Operation>(unknown_field).is_err());
    let removed = json!({"editor":"Part","operation":{"command":"part.publish","params":{}}});
    assert!(serde_json::from_value::<Operation>(removed).is_err());
    assert_eq!(engine.document(), &before);
    assert_eq!(engine.revision(), revision);
    assert!(engine.can_redo());
    engine.redo()?;
    assert_eq!(engine.project().instances[0].designator, "R10");
    Ok(())
}

#[test]
fn error_codes_classify_failures() -> Result<()> {
    let mut engine = Engine::demo()?;
    let (r1, r2) = (by_designator(&engine, "R1")?, by_designator(&engine, "R2")?);
    let revision = engine.revision();
    let duplicate = engine.apply(
        revision,
        Operation::Schematic(SchematicCommand::Connect {
            from: ep(r1, 2).into(),
            to: ep(r2, 1).into(),
        }),
    );
    assert_eq!(duplicate.err().map(|e| e.code()), Some("conflict"));
    let stale = engine.apply(revision + 5, Operation::Layout(LayoutCommand::Sync));
    let diagnostic = stale.err().map(|e| e.diagnostic());
    assert_eq!(
        diagnostic.as_ref().map(|d| d.code.as_str()),
        Some("stale_revision")
    );
    assert_eq!(diagnostic.and_then(|d| d.actual_revision), Some(revision));
    let empty = Engine::default().undo();
    assert_eq!(empty.err().map(|e| e.code()), Some("history_empty"));
    Ok(())
}

#[test]
fn net_identity_survives_unrelated_edits_renames_and_history() -> Result<()> {
    let mut engine = Engine::demo()?;
    let fixture = demo_fixture(&engine)?;
    let r1 = by_designator(&engine, "R1")?;
    let shared = net_of(&engine, ep(r1, 2))?;
    apply(
        &mut engine,
        Operation::Schematic(SchematicCommand::RenameNet {
            net: shared,
            name: "VOUT".into(),
        }),
    )?;
    place(&mut engine, &fixture, "R3", 1, [30.0, 0.0])?;
    let occurrence = engine
        .project()
        .occurrences_of(r1)
        .next()
        .map(|o| o.id)
        .ok_or_else(|| Error::NotFound("occurrence".into()))?;
    apply(
        &mut engine,
        Operation::Schematic(SchematicCommand::MoveUnit {
            occurrence,
            position: pt([-40.0, 5.0]),
        }),
    )?;
    assert_eq!(net_of(&engine, ep(r1, 2))?, shared);
    assert_eq!(engine.project().net_name(shared), "VOUT");
    let rename_clash = engine.apply(
        engine.revision(),
        Operation::Schematic(SchematicCommand::RenameNet {
            net: net_of(&engine, ep(r1, 1))?,
            name: "vout".into(),
        }),
    );
    assert_eq!(rename_clash.err().map(|e| e.code()), Some("conflict"));
    for _ in 0..3 {
        engine.undo()?;
    }
    assert_eq!(engine.project().net_name(shared), format!("N{shared}"));
    engine.redo()?;
    assert_eq!(engine.project().net_name(shared), "VOUT");
    Ok(())
}

#[test]
fn connecting_merges_into_the_older_net_and_disconnecting_splits_off_new_ids() -> Result<()> {
    let mut engine = Engine::demo()?;
    let fixture = demo_fixture(&engine)?;
    let (r1, r2) = (by_designator(&engine, "R1")?, by_designator(&engine, "R2")?);
    let (r3, _) = place(&mut engine, &fixture, "R3", 1, [30.0, 0.0])?;
    let shared = net_of(&engine, ep(r1, 2))?;
    let lone = net_of(&engine, ep(r3, 1))?;
    assert!(lone > shared);
    connect(&mut engine, ep(r2, 1), ep(r3, 1))?;
    assert_eq!(net_of(&engine, ep(r3, 1))?, shared);
    assert!(engine.project().net(lone).is_none());
    // The new wire may bend around R2's other pin through junction points;
    // removing its leg at R3.1 removes the whole run.
    let wire = engine
        .project()
        .wires_at(ep(r3, 1))
        .next()
        .map(|w| w.id)
        .ok_or_else(|| Error::NotFound("wire".into()))?;
    apply(
        &mut engine,
        Operation::Schematic(SchematicCommand::Disconnect { wire }),
    )?;
    // The larger group keeps the ID; the split-off terminal gets a fresh one.
    assert_eq!(net_of(&engine, ep(r1, 2))?, shared);
    let split = net_of(&engine, ep(r3, 1))?;
    assert!(split != shared && split != lone);
    Ok(())
}

#[test]
fn drafts_are_engine_state_with_shared_undo_and_no_project_copy() -> Result<()> {
    let mut engine = Engine::demo()?;
    let fixture = demo_fixture(&engine)?;
    let project = Arc::clone(engine.project_arc());
    let original = engine.drafts().clone();
    with(&mut engine, fixture.binding, binding_body, |b| {
        b.mappings.clear()
    })?;
    assert!(
        Arc::ptr_eq(&project, engine.project_arc()),
        "a draft edit shares the unchanged project"
    );
    let unfinished = engine.drafts().clone();
    let revision = engine.revision();
    with(&mut engine, fixture.binding, binding_body, |b| {
        b.mappings.clear()
    })?;
    assert_eq!(engine.revision(), revision, "no-op edits add no history");
    let refused = publish(&mut engine, fixture.all());
    assert_eq!(refused.err().map(|e| e.code()), Some("conflict"));
    assert_eq!(
        engine.revision(),
        revision,
        "an unfinished draft cannot be published"
    );
    assert_eq!(engine.drafts(), &unfinished);
    engine.undo()?;
    assert_eq!(engine.drafts(), &original);
    retarget(&mut engine, &fixture)?;
    let published = publish(&mut engine, fixture.all())?;
    assert!(published.iter().all(|r| r.revision.0 == 2));
    assert_eq!(engine.project().library.components.len(), 2);
    engine.undo()?;
    assert_eq!(engine.project().library.components.len(), 1);
    engine.undo()?;
    assert_eq!(engine.drafts(), &original);
    assert!(Arc::ptr_eq(&project, engine.project_arc()));
    Ok(())
}

#[test]
fn undo_history_is_bounded() -> Result<()> {
    let mut engine = Engine::demo()?;
    let occurrence = engine.project().occurrences[0].id;
    for i in 0..(crate::MAX_UNDO + 20) {
        apply(
            &mut engine,
            Operation::Schematic(SchematicCommand::MoveUnit {
                occurrence,
                position: pt([i as f64, 0.0]),
            }),
        )?;
    }
    let mut undone = 0;
    while engine.undo().is_ok() {
        undone += 1;
    }
    assert_eq!(undone, crate::MAX_UNDO);
    Ok(())
}

/// An undo or redo prepared at an older revision is refused with nothing
/// changed: an agent's undo never takes back the person's newer edit.
#[test]
fn undo_and_redo_at_a_stale_revision_change_nothing() -> Result<()> {
    let mut engine = Engine::demo()?;
    let r1 = by_designator(&engine, "R1")?;
    apply(&mut engine, designator_edit(r1, "R10"))?;
    let agent_saw = engine.revision();
    apply(&mut engine, designator_edit(r1, "R11"))?;
    let before = engine.document().clone();
    let revision = engine.revision();
    assert!(matches!(
        engine.undo_at(agent_saw),
        Err(Error::Stale { expected, actual }) if expected == agent_saw && actual == revision
    ));
    assert_eq!(engine.document(), &before);
    assert_eq!(engine.revision(), revision);
    assert!(!engine.can_redo());
    engine.undo_at(revision)?;
    assert_eq!(engine.project().instances[0].designator, "R10");
    let undone = engine.revision();
    assert!(matches!(engine.redo_at(revision), Err(Error::Stale { .. })));
    assert_eq!(engine.project().instances[0].designator, "R10");
    assert_eq!(engine.revision(), undone);
    engine.redo_at(undone)?;
    assert_eq!(engine.project().instances[0].designator, "R11");
    Ok(())
}

/// An undo step shares every project section the edit did not write: a
/// track edit copies the tracks, not the library, nets, vias or wires, and
/// undo restores the very sections it shared.
#[test]
fn an_edit_copies_only_the_sections_it_writes() -> Result<()> {
    use crate::Shared;
    let mut engine = Engine::showcase()?;
    let before = Arc::clone(engine.project_arc());
    let track = before.tracks[0].id;
    apply(
        &mut engine,
        Operation::Layout(LayoutCommand::SetTrack {
            id: track,
            width: Some(before.tracks[0].width_mm() + 0.05),
            layer: None,
            teardrop: None,
        }),
    )?;
    let after = engine.project();
    assert!(!Shared::ptr_eq(&before.tracks, &after.tracks));
    let (library, now) = (&before.library, &after.library);
    assert!(Shared::ptr_eq(&library.components, &now.components));
    assert!(Shared::ptr_eq(&library.footprints, &now.footprints));
    assert!(Shared::ptr_eq(&library.assets, &now.assets));
    assert!(Shared::ptr_eq(&before.nets, &after.nets));
    assert!(Shared::ptr_eq(&before.vias, &after.vias));
    assert!(Shared::ptr_eq(&before.wires, &after.wires));
    assert!(Shared::ptr_eq(&before.instances, &after.instances));
    assert!(Shared::ptr_eq(&before.placements, &after.placements));
    engine.undo()?;
    assert!(Arc::ptr_eq(&before, engine.project_arc()));
    Ok(())
}

/// A step that finishes the one before joins it: one undo takes back both.
/// Joining is refused, with history unchanged, unless the latest step was
/// applied at the given revision and nothing was undone or redone since.
#[test]
fn a_joined_step_undoes_with_the_one_before() -> Result<()> {
    let mut engine = Engine::demo()?;
    let occurrence = engine.project().occurrences[0].id;
    let moved = |x: f64| {
        Operation::Schematic(SchematicCommand::MoveUnit {
            occurrence,
            position: pt([x, 0.0]),
        })
    };
    apply(&mut engine, moved(1.0))?;
    let before = engine.project().clone();
    apply(&mut engine, moved(2.0))?;
    let at = engine.revision();
    apply(&mut engine, moved(3.0))?;
    assert!(engine.join_last_step(at + 1).is_err(), "another revision");
    engine.join_last_step(at)?;
    assert!(engine.join_last_step(at).is_err(), "only once");
    engine.undo()?;
    assert_eq!(*engine.project(), before, "both steps went");
    engine.redo()?;
    let at = engine.revision();
    assert!(engine.join_last_step(at).is_err(), "not after a redo");
    engine.undo()?;
    assert_eq!(*engine.project(), before, "the history is as it was");
    Ok(())
}

/// An undo group gathers its steps, over several openings of the same
/// group, into one undo step named by its label; a step made while it is
/// closed (a person's edit) splits it, and the rest of the group makes a new
/// step under the same label.
#[test]
fn a_group_undoes_as_one_step_named_by_its_label() -> Result<()> {
    let mut engine = Engine::demo()?;
    let occurrence = engine.project().occurrences[0].id;
    let moved = |x: f64| {
        Operation::Schematic(SchematicCommand::MoveUnit {
            occurrence,
            position: pt([x, 0.0]),
        })
    };
    apply(&mut engine, moved(1.0))?;
    let before = engine.project().clone();
    let depth = |engine: &Engine| {
        let mut fork = engine.fork();
        let mut steps = 0;
        while fork.undo().is_ok() {
            steps += 1;
        }
        steps
    };
    let start = depth(&engine);
    assert!(engine.begin_group("  ").is_err(), "a label is needed");
    engine.begin_group("AI assistant: tidy")?;
    assert!(engine.begin_group("again").is_err(), "one group at a time");
    apply(&mut engine, moved(2.0))?;
    let mut mark = engine
        .end_group()
        .ok_or_else(|| Error::History("the group made no step".into()))?;
    for x in [3.0, 4.0, 5.0, 6.0] {
        engine.continue_group("AI assistant: tidy", mark)?;
        apply(&mut engine, moved(x))?;
        mark = engine
            .end_group()
            .ok_or_else(|| Error::History("the group made no step".into()))?;
    }
    assert_eq!(depth(&engine), start + 1, "five applies, one step");
    let step = engine
        .undo_step()
        .ok_or_else(|| Error::History("no step".into()))?;
    assert_eq!(step.line(), "AI assistant: tidy");
    // A person's edit between two of the group's splits it.
    let instance = engine.project().instances[0].id;
    apply(&mut engine, designator_edit(instance, "Q9"))?;
    engine.continue_group("AI assistant: tidy", mark)?;
    apply(&mut engine, moved(7.0))?;
    apply(&mut engine, moved(8.0))?;
    engine.end_group();
    assert_eq!(depth(&engine), start + 3, "group, person, group");
    assert_eq!(
        engine.undo_step().map(|s| s.line()).as_deref(),
        Some("AI assistant: tidy")
    );
    engine.undo()?;
    assert_ne!(
        engine.undo_step().map(|s| s.line()).as_deref(),
        Some("AI assistant: tidy")
    );
    engine.undo()?;
    engine.undo()?;
    assert_eq!(
        *engine.project(),
        before,
        "the first part of the group went"
    );
    Ok(())
}

/// A batch is one revision and one undo step; a failing member, wherever
/// it is, leaves document, revision and history as they were, and names
/// itself.
#[test]
fn a_batch_applies_as_one_step_or_not_at_all() -> Result<()> {
    let mut engine = Engine::demo()?;
    let occurrence = engine.project().occurrences[0].id;
    let moved = |x: f64| {
        Operation::Schematic(SchematicCommand::MoveUnit {
            occurrence,
            position: pt([x, 0.0]),
        })
    };
    let before = engine.project().clone();
    let start = engine.revision();
    let can_undo = engine.can_undo();
    let failing = vec![moved(1.0), designator_edit(u64::MAX, "X1"), moved(2.0)];
    let Err(error) = engine.apply_all_hosted(start, failing, Default::default()) else {
        return Err(Error::Invalid(
            "a batch with a missing instance applied".into(),
        ));
    };
    assert!(error.to_string().ends_with("(operation 2 of 3)"), "{error}");
    assert_eq!(*engine.project(), before);
    assert_eq!(engine.revision(), start);
    assert_eq!(engine.can_undo(), can_undo);

    let outcomes =
        engine.apply_all_hosted(start, vec![moved(1.0), moved(2.0)], Default::default())?;
    assert_eq!(outcomes.len(), 2);
    assert_eq!(engine.revision(), start + 1, "one revision");
    assert_ne!(*engine.project(), before);
    engine.undo()?;
    assert_eq!(*engine.project(), before, "one undo takes the whole batch");

    let stale = engine.apply_all_hosted(start, vec![moved(3.0)], Default::default());
    assert!(matches!(stale, Err(Error::Stale { .. })));
    let empty = engine.apply_all_hosted(engine.revision(), Vec::new(), Default::default());
    assert!(matches!(empty, Err(Error::Invalid(_))));
    let many = vec![moved(1.0); crate::MAX_BATCH + 1];
    let limit = engine.apply_all_hosted(engine.revision(), many, Default::default());
    assert!(matches!(limit, Err(Error::Limit(_))));

    // A fork tries steps without touching the engine it came from.
    let mut fork = engine.fork();
    fork.apply(fork.revision(), moved(9.0))?;
    assert_eq!(*engine.project(), before);
    assert_ne!(fork.project(), engine.project());
    Ok(())
}

/// Every undo step keeps its operation's title and area through undo and
/// redo: a batch of one kind takes that kind's title, a mixed batch is
/// several changes, and a joined step is named by its latest part.
#[test]
fn undo_steps_carry_their_title_and_area() -> Result<()> {
    use crate::{Area, Step};
    let mut engine = Engine::demo()?;
    assert_eq!(engine.undo_step(), None);
    let occurrence = engine.project().occurrences[0].id;
    let r1 = by_designator(&engine, "R1")?;
    let placed = engine
        .project()
        .placements
        .iter()
        .find(|p| p.instance == r1)
        .cloned()
        .ok_or_else(|| Error::NotFound("R1's placement".into()))?;
    let moved = |x: f64| {
        Operation::Schematic(SchematicCommand::MoveUnit {
            occurrence,
            position: pt([x, 0.0]),
        })
    };
    let unit = Step {
        title: "Move a symbol unit",
        area: Area::Schematic,
        subject: None,
        label: None,
    };
    apply(&mut engine, moved(1.0))?;
    assert_eq!(engine.undo_step(), Some(unit.clone()));
    apply(
        &mut engine,
        Operation::Layout(LayoutCommand::MoveParts {
            moves: vec![crate::layout::arrange::PartMove {
                instance: r1,
                position: [placed.position_mm()[0] + 0.5, placed.position_mm()[1]],
                rotation_deg: placed.rotation_deg(),
                layer: placed.layer,
            }],
            copper: None,
        }),
    )?;
    let part = Step {
        title: "Move several parts together",
        area: Area::Pcb,
        subject: Some("R1".into()),
        label: Some("Move R1".into()),
    };
    assert_eq!(engine.undo_step(), Some(part.clone()));
    assert_eq!(part.line(), "Move R1");
    engine.undo()?;
    assert_eq!(
        (engine.undo_step(), engine.redo_step()),
        (Some(unit.clone()), Some(part.clone()))
    );
    engine.redo()?;
    assert_eq!((engine.undo_step(), engine.redo_step()), (Some(part), None));

    let same = vec![moved(2.0), moved(3.0)];
    engine.apply_all_hosted(engine.revision(), same, Default::default())?;
    assert_eq!(engine.undo_step(), Some(unit), "one kind");
    let mixed = vec![moved(4.0), designator_edit(r1, "R9")];
    engine.apply_all_hosted(engine.revision(), mixed, Default::default())?;
    let several = Step {
        title: Step::MIXED,
        area: Area::Schematic,
        subject: None,
        label: None,
    };
    assert_eq!(engine.undo_step(), Some(several), "a mix");

    let at = engine.revision();
    apply(&mut engine, designator_edit(r1, "R8"))?;
    engine.join_last_step(at)?;
    let designator = Step {
        title: "Set a designator",
        area: Area::Schematic,
        subject: Some("R9".into()),
        label: None,
    };
    assert_eq!(engine.undo_step(), Some(designator.clone()), "joined");
    engine.undo()?;
    assert_eq!(engine.redo_step(), Some(designator));
    Ok(())
}

#[test]
fn topology_uses_ids_and_survives_moving_and_reannotation() -> Result<()> {
    let mut engine = Engine::default();
    let fixture = two_terminal(&mut engine)?;
    let (a, occurrence) = place(&mut engine, &fixture, "U1", 1, [0.0, 0.0])?;
    let (b, _) = place(&mut engine, &fixture, "U2", 1, [0.0, 0.0])?;
    assert_eq!(
        schematic::nets(engine.project()).len(),
        4,
        "coincident symbols do not short terminals"
    );
    connect(&mut engine, ep(a, 2), ep(b, 1))?;
    let before = schematic::nets(engine.project()).to_vec();
    apply(
        &mut engine,
        Operation::Schematic(SchematicCommand::MoveUnit {
            occurrence,
            position: pt([20.0, 10.0]),
        }),
    )?;
    apply(&mut engine, designator_edit(a, "AMP7"))?;
    assert_eq!(schematic::nets(engine.project()), before);
    assert_eq!(engine.project().instances[0].component, fixture.r1());
    assert_eq!(
        schematic::pin_position(engine.project(), ep(a, 2)),
        Some([25.0, 10.0])
    );
    Ok(())
}

#[test]
fn malformed_references_and_routed_connectivity_changes_leave_state_unchanged() -> Result<()> {
    let mut engine = Engine::default();
    let fixture = two_terminal(&mut engine)?;
    let (a, occurrence) = place(&mut engine, &fixture, "U1", 1, [0.0, 0.0])?;
    let (b, _) = place(&mut engine, &fixture, "U2", 1, [20.0, 0.0])?;
    let before = engine.document().clone();
    let revision = engine.revision();
    for operation in [
        Operation::Schematic(SchematicCommand::Connect {
            from: ep(a, 2).into(),
            to: ep(999, 1).into(),
        }),
        Operation::Schematic(SchematicCommand::MoveUnit {
            occurrence: 999,
            position: pt([0.0, 0.0]),
        }),
    ] {
        // A position that is not finite is refused where the command is read.
        let not_finite = serde_json::json!({"command": "symbol.move_unit",
            "params": {"occurrence": occurrence, "position": ["NaN", 0.0]}});
        assert!(serde_json::from_value::<SchematicCommand>(not_finite).is_err());
        assert!(engine.apply(revision, operation).is_err());
        assert_eq!(engine.document(), &before);
        assert_eq!(engine.revision(), revision);
    }
    connect(&mut engine, ep(a, 2), ep(b, 1))?;
    crate::tests::support::sync_onto_board(&mut engine)?;
    let net = net_of(&engine, ep(a, 2))?;
    let pad = crate::layout::pads(engine.project())
        .into_iter()
        .find(|p| p.terminal == ep(a, 2))
        .ok_or_else(|| Error::NotFound("pad".into()))?;
    crate::tests::support::choose_profile(&mut engine)?;
    apply(
        &mut engine,
        Operation::Layout(LayoutCommand::Route {
            request: RouteRequest {
                net,
                start: pad.position,
                end: [pad.position[0] + 2.0, pad.position[1]],
                width: 0.3,
                layer: Layer::Top.into(),
            },
        }),
    )?;
    let before = engine.document().clone();
    let revision = engine.revision();
    let wire = engine.project().wires[0].id;
    assert!(
        apply(
            &mut engine,
            Operation::Schematic(SchematicCommand::Disconnect { wire })
        )
        .is_err()
    );
    assert_eq!(engine.document(), &before);
    assert_eq!(engine.revision(), revision);
    Ok(())
}

#[test]
fn a_lone_input_is_a_completeness_finding_not_an_erc_finding() -> Result<()> {
    let mut engine = Engine::default();
    let fixture = two_terminal(&mut engine)?;
    let (a, _) = place(&mut engine, &fixture, "U1", 1, [0.0, 0.0])?;
    let (b, _) = place(&mut engine, &fixture, "U2", 1, [20.0, 0.0])?;
    assert!(erc::checks(engine.project()).is_empty());
    let report = inspect(&engine, a)?;
    let unaccounted: Vec<_> = report
        .findings
        .iter()
        .filter(|f| f.code == "instance.terminal_unaccounted")
        .map(|f| f.objects.clone())
        .collect();
    assert_eq!(
        unaccounted,
        vec![
            vec![crate::ObjectRef::Terminal { endpoint: ep(a, 1) }],
            vec![crate::ObjectRef::Terminal { endpoint: ep(a, 2) }],
        ]
    );
    assert!(
        report
            .findings
            .iter()
            .all(|f| f.blocks_stage(crate::Stage::ElectricallyResolved))
    );
    connect(&mut engine, ep(a, 2), ep(b, 2))?;
    let codes: Vec<_> = erc::checks(engine.project())
        .into_iter()
        .map(|f| f.code.to_string())
        .collect();
    assert_eq!(codes, ["erc.driver_conflict"]);
    Ok(())
}

#[test]
fn exact_revisions_and_connectivity_survive_engine_history() -> Result<()> {
    let mut engine = Engine::demo()?;
    let fixture = demo_fixture(&engine)?;
    let (r1, r2) = (by_designator(&engine, "R1")?, by_designator(&engine, "R2")?);
    let (r3, _) = place(&mut engine, &fixture, "R3", 1, [40.0, 0.0])?;
    connect(&mut engine, ep(r2, 1), ep(r3, 1))?;
    let connected = schematic::nets(engine.project()).to_vec();
    assert_eq!(
        connected
            .iter()
            .filter(|net| net.terminals.len() == 3)
            .count(),
        1
    );
    engine.undo()?;
    assert_eq!(schematic::nets(engine.project()).len(), connected.len() + 1);
    engine.redo()?;
    assert_eq!(schematic::nets(engine.project()), connected);
    let anchor = schematic::pin_position(engine.project(), ep(r1, 2));
    cascade(&mut engine, &fixture, |engine| {
        with(engine, fixture.symbol, symbol_body, |s| {
            s.units[0].pins[1].position = pt([15.0, 0.0])
        })
    })?;
    assert_eq!(engine.project().library.symbols.len(), 2);
    assert_eq!(schematic::pin_position(engine.project(), ep(r1, 2)), anchor);
    assert_eq!(engine.project().instances[0].component, fixture.r1());
    assert_eq!(schematic::nets(engine.project()), connected);
    let before = engine.document().clone();
    let revision = engine.revision();
    let missing = place_ref(
        &mut engine,
        &fixture,
        crate::ComponentRef::new(fixture.component, crate::Revision(99)),
        "R99",
        1,
        [0.0, 0.0],
    );
    assert!(missing.is_err());
    assert_eq!(engine.document(), &before);
    assert_eq!(engine.revision(), revision);
    Ok(())
}

#[test]
fn routed_project_and_incomplete_drafts_roundtrip_through_the_document() -> Result<()> {
    let mut engine = Engine::demo()?;
    let fixture = demo_fixture(&engine)?;
    let r1 = by_designator(&engine, "R1")?;
    let shared = net_of(&engine, ep(r1, 2))?;
    apply(
        &mut engine,
        Operation::Layout(LayoutCommand::Route {
            request: RouteRequest {
                net: shared,
                start: [9.2, 8.0],
                end: [14.8, 8.0],
                width: 0.3,
                layer: Layer::Top.into(),
            },
        }),
    )?;
    let empty = new_draft(&mut engine, crate::DefinitionKind::Component)?;
    with(&mut engine, fixture.symbol, symbol_body, |s| {
        s.units[0].pins[0].terminal = crate::TerminalId(999);
        // Finite but degenerate: a draft keeps it; publishing would not.
        s.units[0].graphics.push(crate::library::Graphic {
            id: crate::GraphicId(999),
            item: crate::library::Item::Shape {
                shape: shape_nm(crate::geometry::Shape::rect([0.0, 0.0], [0.0, -1.0])),
                width_nm: nm(0.0),
                fill: crate::library::Fill::Solid,
            },
        });
    })?;
    let opened = Engine::from_file(format::roundtrip_tree(&engine.to_file())?)?;
    assert_eq!(opened.drafts(), engine.drafts());
    assert!(opened.drafts().get(empty).is_some());
    assert_eq!(opened.project(), engine.project());
    assert_eq!(opened.project().tracks.len(), 1);
    assert!(!opened.can_undo());
    Ok(())
}

#[test]
fn corrupt_newer_and_invalid_documents_leave_engine_and_history_unchanged() -> Result<()> {
    let mut engine = Engine::demo()?;
    let fixture = demo_fixture(&engine)?;
    with(&mut engine, fixture.binding, binding_body, |b| {
        b.mappings.clear()
    })?;
    let r1 = by_designator(&engine, "R1")?;
    apply(&mut engine, designator_edit(r1, "R99"))?;
    let before = engine.to_file();
    let revision = engine.revision();
    let mut newer = serde_json::to_value(&before)?;
    newer["version"] = json!(999);
    let mut feature = serde_json::to_value(&before)?;
    feature["required_features"] = json!(["future-editor"]);
    let mut missing = serde_json::to_value(&before)?;
    missing["project"]["library"]["components"] = json!([]);
    let mut net = serde_json::to_value(&before)?;
    net["project"]["nets"][0]["terminals"] = json!([]);
    let mut draft = serde_json::to_value(&before)?;
    draft["drafts"]["items"][1]["definition"]["body"]["units"][0]["pins"][0]["position"] =
        json!([null, 2]);
    let mut legacy = serde_json::to_value(&before)?;
    legacy["authoring_draft"] = json!(null);
    let mut unplaced_wire = serde_json::to_value(&before)?;
    unplaced_wire["project"]["occurrences"] = json!([]);
    let mut stamp = serde_json::to_value(&before)?;
    stamp["project"]["library"]["components"][0]["verified"] = json!(true);
    let parse_and_validate = |bytes: &[u8]| -> Result<format::EditorFile> {
        let file: format::EditorFile = serde_json::from_slice(bytes)?;
        file.validate()?;
        Ok(file)
    };
    assert!(matches!(
        parse_and_validate(&serde_json::to_vec(&newer)?),
        Err(Error::Unsupported(_))
    ));
    // Package looks are read from the built-in material table: a project of
    // another table revision is refused, never reopened with other looks.
    let mut materials = serde_json::to_value(&before)?;
    materials["project"]["material_table"] =
        json!(crate::materials::BUILTIN_REVISION.wrapping_add(1));
    assert!(matches!(
        parse_and_validate(&serde_json::to_vec(&materials)?),
        Err(Error::Unsupported(_))
    ));
    for bytes in [
        b"broken".to_vec(),
        serde_json::to_vec(&newer)?,
        serde_json::to_vec(&feature)?,
        serde_json::to_vec(&missing)?,
        serde_json::to_vec(&net)?,
        serde_json::to_vec(&draft)?,
        serde_json::to_vec(&legacy)?,
        serde_json::to_vec(&unplaced_wire)?,
        serde_json::to_vec(&stamp)?,
    ] {
        assert!(
            parse_and_validate(&bytes)
                .and_then(|file| engine.replace_document(file))
                .is_err()
        );
        assert_eq!(engine.to_file(), before);
        assert_eq!(engine.revision(), revision);
        assert!(engine.can_undo());
    }
    let mut unsafe_draft = before.clone();
    for draft in &mut unsafe_draft.drafts.items {
        if let crate::library::Definition::Footprint(f) = &mut draft.definition {
            // Pad geometry is whole nanometres; a round-rect ratio is still f64.
            f.pads[0].shape = crate::library::PadShape::RoundRect {
                size: pt([1.0, 1.0]),
                radius_ratio: f64::INFINITY,
                max_radius_nm: None,
                corners: crate::library::CornerMask::ALL,
            };
        }
    }
    assert!(engine.replace_document(unsafe_draft).is_err());
    assert_eq!(engine.to_file(), before);
    engine.undo()?;
    assert_eq!(engine.project().instances[0].designator, "R1");
    Ok(())
}

#[test]
fn encoding_is_bounded_and_validated() -> Result<()> {
    let engine = Engine::demo()?;
    let mut invalid = engine.to_file();
    invalid.drafts.items[0].meta.provenance = "x".repeat(4097);
    assert!(format::encode_tree(&invalid).is_err());
    assert!(
        format::tree_document_len(&engine.to_file(), 64).is_err(),
        "serialization is bounded before writing"
    );
    Ok(())
}

#[test]
fn tracks_on_removed_terminals_fail_validation_instead_of_retagging() -> Result<()> {
    let mut engine = Engine::demo()?;
    let r1 = by_designator(&engine, "R1")?;
    let mut project = engine.project().clone();
    let net = net_of(&engine, ep(r1, 1))?;
    let id = project.allocate()?;
    project.tracks.push(Track {
        id,
        net: net + 1000,
        start: pt([5.0, 5.0]),
        end: pt([6.0, 5.0]),
        width_nm: nm(0.3),
        layer: Layer::Top.into(),
        arc: None,
        teardrop: None,
        locked: false,
    });
    assert!(crate::validate::project(&project).is_err());
    let mut file = engine.to_file();
    file.project = project;
    assert!(engine.replace_document(file).is_err());
    Ok(())
}

/// Run 4, A25: a session recovered over the file it was saved from is one
/// undo step on that file, so Undo shows what was saved and Redo the
/// recovery; a recovery equal to the file adds no step.
#[test]
fn a_recovery_over_its_saved_file_is_one_undo_step() -> crate::Result<()> {
    let saved = crate::Engine::demo()?.to_file();
    let mut recovered = saved.clone();
    recovered.project.name = "Recovered".into();
    let mut engine = crate::Engine::default();
    engine.recover_over(saved.clone(), recovered)?;
    assert_eq!(engine.project().name, "Recovered");
    assert_eq!(
        engine.undo_step().map(|s| s.title),
        Some(crate::Step::RECOVER)
    );
    engine.undo()?;
    assert_eq!(engine.project().name, saved.project.name);
    assert!(!engine.can_undo());
    engine.redo()?;
    assert_eq!(engine.project().name, "Recovered");

    let mut same = crate::Engine::default();
    same.recover_over(saved.clone(), saved)?;
    assert!(!same.can_undo());
    Ok(())
}

/// Run 4, A7: a schematic edit applied as a reviewed update (a drawn wire
/// joins nets through one) is named on the undo list by the edit, not as
/// "Apply an update".
#[test]
fn a_reviewed_schematic_edit_is_named_by_its_edit() -> Result<()> {
    let mut engine = Engine::demo()?;
    let occurrence = engine.project().occurrences[0].id;
    let command = SchematicCommand::MoveUnit {
        occurrence,
        position: pt([4.0, 0.0]),
    };
    let title = Operation::Schematic(command.clone()).title();
    assert_ne!(title, "Apply an update");
    let revision = engine.revision();
    engine.apply(
        revision,
        Operation::Update(Box::new(crate::updates::ApplyUpdate {
            expected_revision: revision,
            change: crate::updates::Change::Schematic { command },
            remove_conflicting_tracks: false,
            merge_named_nets: false,
        })),
    )?;
    let step = engine
        .undo_step()
        .ok_or_else(|| Error::History("no step".into()))?;
    assert_eq!(step.title, title);
    Ok(())
}
