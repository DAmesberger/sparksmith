use super::*;
use crate::library::Definition;
use crate::tests::support::*;
use crate::{
    DefinitionKind, Engine, InstanceCommand, Layer, Operation, Revision, SymbolRef,
    layout::{LayoutCommand, RouteRequest},
    schematic::SchematicCommand,
};

/// Route on the net of `terminal`.
fn route(engine: &mut Engine, terminal: Endpoint, start: [f64; 2], end: [f64; 2]) -> Result<Id> {
    let id = engine.project().next_id;
    let net = net_of(engine, terminal)?;
    apply(
        engine,
        Operation::Layout(LayoutCommand::Route {
            request: RouteRequest {
                net,
                start,
                end,
                width: 0.3,
                layer: Layer::Top.into(),
            },
        }),
    )?;
    Ok(id)
}

struct Routed {
    engine: Engine,
    fixture: Fixture,
    r1: Id,
    shared: Id,
    unaffected: Id,
}

fn routed() -> Result<Routed> {
    let mut engine = Engine::demo()?;
    let fixture = demo_fixture(&engine)?;
    let (r1, r2) = (by_designator(&engine, "R1")?, by_designator(&engine, "R2")?);
    let shared = route(&mut engine, ep(r1, 2), [9.2, 8.0], [14.8, 8.0])?;
    let unaffected = route(&mut engine, ep(r2, 2), [17.2, 8.0], [21.0, 8.0])?;
    Ok(Routed {
        engine,
        fixture,
        r1,
        shared,
        unaffected,
    })
}

fn revision_change(instance: Id, target: ComponentRef) -> Change {
    Change::ComponentRevision {
        instances: vec![instance],
        target,
        resolutions: Resolutions::default(),
    }
}

#[test]
fn compatible_geometry_preview_is_read_only_preserves_copper_and_survives_offline_reopen()
-> Result<()> {
    let Routed {
        mut engine,
        fixture: f,
        r1,
        ..
    } = routed()?;
    let target = cascade(&mut engine, &f, |e| {
        with(e, f.footprint, footprint_body, |fp| {
            fp.pads[1].position = pt([1.2, 2.0])
        })?;
        with(e, f.package, package_body, |p| {
            // A refusal would leave the envelope stale, which publishing rejects.
            let _ = p.resize_envelope([p.envelope()[0], p.envelope()[1], 2.0]);
        })
    })?;
    let before = engine.project().clone();
    let revision = engine.revision();
    let plan = engine.preview_update(revision_change(r1, target));
    assert!(plan.blockers.is_empty(), "{:?}", plan.blockers);
    assert!(plan.conflicting_tracks.is_empty());
    assert!(plan.warnings.iter().any(|w| w.contains("detached")));
    assert!(
        plan.changes
            .iter()
            .any(|c| c.starts_with("R1: body ") && c.contains("→") && c.contains("(L×W×H)")),
        "{:?}",
        plan.changes
    );
    assert!(
        plan.changes
            .iter()
            .any(|c| c.contains("world geometry") && c.contains("9.2, 10.0"))
    );
    assert_eq!(
        engine.project(),
        &before,
        "cancel is simply discarding a pure plan"
    );
    assert_eq!(engine.revision(), revision);
    engine.apply_update(plan.revision, plan.change, false)?;
    assert_eq!(engine.project().tracks, before.tracks);
    assert_eq!(engine.project().instances[0].component, target);
    assert_eq!(
        engine.project().instances[1].component.revision,
        Revision(1)
    );
    let after = engine.project().clone();
    engine.undo()?;
    assert_eq!(engine.project(), &before);
    engine.redo()?;
    assert_eq!(engine.project(), &after);
    let reopened = Engine::from_file(crate::format::roundtrip_tree(&engine.to_file())?)?;
    assert_eq!(reopened.project(), &after);
    Ok(())
}

#[test]
fn mapping_changes_require_listed_track_removal_without_retagging_others() -> Result<()> {
    let Routed {
        mut engine,
        fixture: f,
        r1,
        shared,
        unaffected,
        ..
    } = routed()?;
    let target = cascade(&mut engine, &f, |e| {
        with(e, f.binding, binding_body, |b| {
            b.mappings[0].terminal = crate::TerminalId(2);
            b.mappings[1].terminal = crate::TerminalId(1);
        })
    })?;
    let before = engine.project().clone();
    let revision = engine.revision();
    let plan = engine.preview_update(revision_change(r1, target));
    assert_eq!(
        schematic::nets(&before),
        schematic::nets(&stage_change(
            &before,
            &plan.change,
            &layout::CopperGraph::of(&before),
            None,
        )?)
    );
    assert_eq!(plan.conflicting_tracks, vec![shared]);
    assert!(plan.changes.iter().any(|c| c.contains("maps electrical")));
    assert!(
        engine
            .apply_update(plan.revision, plan.change.clone(), false)
            .is_err()
    );
    assert_eq!(engine.project(), &before);
    assert_eq!(engine.revision(), revision);
    engine.apply_update(plan.revision, plan.change, true)?;
    assert_eq!(engine.project().tracks.len(), 1);
    assert_eq!(
        engine.project().tracks[0],
        before
            .tracks
            .iter()
            .find(|t| t.id == unaffected)
            .ok_or_else(|| invalid("test track missing"))?
            .clone()
    );
    engine.undo()?;
    assert_eq!(engine.project(), &before);
    Ok(())
}

#[test]
fn disconnect_and_remove_plan_wires_placements_and_conflicts_atomically() -> Result<()> {
    let Routed {
        mut engine,
        r1,
        shared,
        unaffected,
        ..
    } = routed()?;
    let wire = engine.project().wires[0].id;
    let plan = engine.preview_update(Change::Schematic {
        command: SchematicCommand::Disconnect { wire },
    });
    assert_eq!(plan.removed_wires, vec![wire]);
    assert_eq!(plan.conflicting_tracks, vec![shared]);
    let before = engine.project().clone();
    engine.apply_update(plan.revision, plan.change, true)?;
    assert!(engine.project().wires.is_empty());
    assert_eq!(engine.project().tracks[0].id, unaffected);
    engine.undo()?;
    assert_eq!(engine.project(), &before);
    // Removing R1 leaves N2 with R2.1 alone: the shared track then joins
    // one pad, of its own net, so it is not offered for removal (slice 4
    // of `docs/copper-graph.md`). It stays for rerouting, with a warning.
    let plan = engine.preview_update(Change::Instance {
        edit: InstanceChange::Remove { instance: r1 },
    });
    assert_eq!(plan.removed_placements, vec![r1]);
    assert_eq!(plan.removed_wires, vec![wire]);
    assert!(plan.conflicting_tracks.is_empty());
    assert!(
        plan.warning_lines.iter().any(|w| w.line
            == "A track on N2 loses R1 pad 2; it stays for rerouting"
            && w.refs.contains(&ObjectRef::Track { id: shared })),
        "{:#?}",
        plan.warning_lines
    );
    engine.apply_update(plan.revision, plan.change, false)?;
    assert!(engine.project().instance(r1).is_none());
    assert!(engine.project().occurrences_of(r1).next().is_none());
    assert_eq!(engine.project().placements.len(), 1);
    assert_eq!(
        engine
            .project()
            .tracks
            .iter()
            .map(|t| t.id)
            .collect::<Vec<_>>(),
        [shared, unaffected]
    );
    engine.undo()?;
    assert_eq!(engine.project(), &before);
    Ok(())
}

#[test]
fn stale_preview_and_malformed_changes_do_not_touch_history() -> Result<()> {
    let Routed {
        mut engine,
        fixture: f,
        r1,
        ..
    } = routed()?;
    let target = cascade(&mut engine, &f, |e| {
        let draft = e
            .drafts()
            .get(f.component)
            .cloned()
            .ok_or_else(|| invalid("draft"))?;
        edit(
            e,
            vec![crate::library::DraftEdit {
                id: f.component,
                meta: crate::library::DefinitionMeta {
                    name: "Renamed".into(),
                    ..draft.meta
                },
                definition: draft.definition,
            }],
        )
    })?;
    let plan = engine.preview_update(revision_change(r1, target));
    apply(
        &mut engine,
        Operation::Instance(InstanceCommand::SetDesignator {
            instance: r1,
            designator: "R9".into(),
        }),
    )?;
    let before = engine.project().clone();
    let revision = engine.revision();
    assert!(matches!(
        engine.apply_update(plan.revision, plan.change.clone(), false),
        Err(Error::Stale { .. })
    ));
    assert!(matches!(
        engine.apply(
            revision,
            Operation::Update(Box::new(ApplyUpdate {
                expected_revision: plan.revision,
                change: plan.change,
                remove_conflicting_tracks: true,
                merge_named_nets: false,
            }))
        ),
        Err(Error::Stale { .. })
    ));
    let bad = revision_change(999, target);
    assert!(!engine.preview_update(bad.clone()).blockers.is_empty());
    assert!(engine.apply_update(revision, bad, true).is_err());
    assert_eq!(engine.project(), &before);
    assert_eq!(engine.revision(), revision);
    engine.undo()?;
    assert_eq!(engine.project().instances[0].designator, "R1");
    Ok(())
}

#[test]
fn locked_affected_tracks_and_placements_block_even_with_removal_opt_in() -> Result<()> {
    let Routed {
        mut engine,
        fixture: f,
        r1,
        shared,
        ..
    } = routed()?;
    let target = cascade(&mut engine, &f, |e| {
        with(e, f.footprint, footprint_body, |fp| {
            fp.pads[1].position = pt([1.2, 2.0])
        })
    })?;
    apply(
        &mut engine,
        Operation::Layout(LayoutCommand::LockObjects {
            objects: crate::layout::several::Objects {
                tracks: vec![shared],
                ..Default::default()
            },
            locked: true,
        }),
    )?;
    let plan = engine.preview_update(revision_change(r1, target));
    assert!(
        plan.blockers
            .iter()
            .any(|b| b.contains("Track") && b.contains("locked"))
    );
    let before = engine.project().clone();
    assert!(
        engine
            .apply_update(plan.revision, plan.change, true)
            .is_err()
    );
    assert_eq!(engine.project(), &before);
    apply(
        &mut engine,
        Operation::Layout(LayoutCommand::LockObjects {
            objects: crate::layout::several::Objects {
                tracks: vec![shared],
                ..Default::default()
            },
            locked: false,
        }),
    )?;
    apply(
        &mut engine,
        Operation::Layout(LayoutCommand::LockObjects {
            objects: crate::layout::several::Objects {
                parts: vec![r1],
                ..Default::default()
            },
            locked: true,
        }),
    )?;
    let plan = engine.preview_update(revision_change(r1, target));
    assert!(plan.blockers.iter().any(|b| b.contains("Placement of R1")));
    assert!(
        engine
            .apply_update(plan.revision, plan.change, true)
            .is_err()
    );
    Ok(())
}

#[test]
fn moved_foreign_pad_cannot_silently_short_retained_track() -> Result<()> {
    let Routed {
        mut engine,
        fixture: f,
        r1,
        shared,
        ..
    } = routed()?;
    let target = cascade(&mut engine, &f, |e| {
        with(e, f.footprint, footprint_body, |fp| {
            fp.pads[0].position = pt([3.0, 0.0])
        })
    })?;
    let plan = engine.preview_update(revision_change(r1, target));
    assert_eq!(plan.conflicting_tracks, vec![shared]);
    let before = engine.project().clone();
    assert!(
        engine
            .apply_update(plan.revision, plan.change, false)
            .is_err()
    );
    assert_eq!(engine.project(), &before);
    Ok(())
}

#[test]
fn removed_terminal_is_not_reconnected_by_name_and_lists_wire_loss() -> Result<()> {
    let Routed {
        mut engine,
        fixture: f,
        r1,
        shared,
        ..
    } = routed()?;
    let twenty = crate::TerminalId(20);
    let target = cascade(&mut engine, &f, |e| {
        with(e, f.component, component_body, |c| {
            c.terminals[1].id = twenty;
            c.next_local = 21;
        })?;
        with(e, f.symbol, symbol_body, |s| {
            s.units[0].pins[1].terminal = twenty
        })?;
        with(e, f.binding, binding_body, |b| {
            b.mappings[1].terminal = twenty
        })
    })?;
    let plan = engine.preview_update(revision_change(r1, target));
    assert_eq!(plan.removed_wires, vec![engine.project().wires[0].id]);
    assert_eq!(plan.conflicting_tracks, vec![shared]);
    engine.apply_update(plan.revision, plan.change, true)?;
    assert!(engine.project().wires.is_empty());
    assert!(engine.project().net_of(ep(r1, 20)).is_some());
    Ok(())
}

#[test]
fn preview_and_apply_roundtrip_through_serialized_operations_and_schema() -> Result<()> {
    let mut engine = Engine::demo()?;
    let f = demo_fixture(&engine)?;
    let r1 = by_designator(&engine, "R1")?;
    let target = cascade(&mut engine, &f, |_| Ok(()))?;
    let revision = engine.revision();
    let value = serde_json::to_value(engine.preview_update(revision_change(r1, target)))?;
    let plan: UpdatePlan = serde_json::from_value(value)?;
    assert_eq!(plan.revision, revision);
    let operation: Operation = serde_json::from_value(serde_json::to_value(Operation::Update(
        Box::new(ApplyUpdate {
            expected_revision: plan.revision,
            change: plan.change,
            remove_conflicting_tracks: false,
            merge_named_nets: false,
        }),
    ))?)?;
    apply(&mut engine, operation)?;
    assert_eq!(engine.project().instances[0].component, target);
    assert!(crate::schemas().get("update_plan").is_some());
    let before = engine.project().clone();
    let plan = engine.preview_update(Change::SyncPcb {});
    assert!(plan.blockers.is_empty());
    engine.apply_update(plan.revision, plan.change, false)?;
    assert_eq!(
        engine.project(),
        &before,
        "sync preserves existing placements"
    );
    Ok(())
}

#[test]
fn label_only_terminal_changes_warn_and_preserve_all_routed_copper() -> Result<()> {
    let Routed {
        mut engine,
        fixture: f,
        r1,
        ..
    } = routed()?;
    let target = cascade(&mut engine, &f, |e| {
        with(e, f.component, component_body, |c| {
            c.terminals[1].name = "Signal".into()
        })
    })?;
    let before = engine.project().clone();
    let plan = engine.preview_update(revision_change(r1, target));
    assert!(plan.conflicting_tracks.is_empty());
    assert!(
        plan.warnings
            .iter()
            .any(|w| w.contains("renamed") && w.contains("different signal"))
    );
    engine.apply_update(plan.revision, plan.change, false)?;
    assert_eq!(engine.project().tracks, before.tracks);
    assert_eq!(schematic::nets(engine.project()), schematic::nets(&before));
    Ok(())
}

#[test]
fn unrelated_definition_with_matching_terminal_names_is_blocked() -> Result<()> {
    let Routed { mut engine, r1, .. } = routed()?;
    let other = component(
        &mut engine,
        &Spec {
            name: "Resistor",
            terminals: vec![(1, "1", passive()), (2, "2", passive())],
            units: vec![(1, "A", vec![(1, [-5.0, 0.0]), (2, [5.0, 0.0])])],
            package: vec![(1, "1"), (2, "2")],
            mapping: vec![(1, 1), (2, 2)],
            physical: true,
        },
    )?;
    let before = engine.project().clone();
    let plan = engine.preview_update(revision_change(r1, other.r1()));
    assert!(
        plan.blockers
            .iter()
            .any(|b| b.contains("definition lineage"))
    );
    assert!(
        engine
            .apply_update(plan.revision, plan.change, true)
            .is_err()
    );
    assert_eq!(engine.project(), &before);
    Ok(())
}

#[test]
fn pcb_sync_preview_adds_only_missing_placement_and_preserves_copper() -> Result<()> {
    let Routed {
        mut engine,
        fixture: f,
        ..
    } = routed()?;
    let (id, _) = place(&mut engine, &f, "R3", 1, [30.0, 0.0])?;
    let before = engine.project().clone();
    let plan = engine.preview_update(Change::SyncPcb {});
    assert_eq!(plan.affected_placements, vec![id]);
    assert!(plan.conflicting_tracks.is_empty());
    assert!(plan.removed_placements.is_empty());
    engine.apply_update(plan.revision, plan.change, false)?;
    assert_eq!(&engine.project().placements[..2], &before.placements[..]);
    assert_eq!(engine.project().tracks, before.tracks);
    assert_eq!(engine.project().placements[2].instance, id);
    Ok(())
}

/// Declaring R1.1 no-connect leaves it on its own net, so the track on
/// it joins one pad of its own net before and after: it is not offered for
/// removal (slice 4 of `docs/copper-graph.md`; it was, as copper of a net
/// whose terminal changed). Only copper that would join pads of different
/// nets is.
#[test]
fn newly_device_declared_nc_keeps_copper_that_joins_no_other_net() -> Result<()> {
    let Routed {
        mut engine,
        fixture: f,
        r1,
        ..
    } = routed()?;
    let nc_track = route(&mut engine, ep(r1, 1), [6.8, 8.0], [6.8, 5.0])?;
    let target = cascade(&mut engine, &f, |e| {
        with(e, f.component, component_body, |c| {
            c.terminals[0].class = crate::library::TerminalClass::DeviceNc
        })
    })?;
    let plan = engine.preview_update(revision_change(r1, target));
    assert!(plan.conflicting_tracks.is_empty(), "{:?}", plan.conflicts);
    engine.apply_update(plan.revision, plan.change, false)?;
    assert_eq!(engine.project().tracks.len(), 3);
    assert!(engine.project().tracks.iter().any(|t| t.id == nc_track));
    Ok(())
}

/// A second binding lineage of the demo component on the same package and
/// footprint, published in component r2 as its only implementation.
fn alternative_binding(engine: &mut Engine, f: &Fixture) -> Result<(DefinitionId, ComponentRef)> {
    let binding = new_draft(engine, DefinitionKind::Binding)?;
    let body = match body(engine, f.binding)? {
        Definition::Binding(b) => b,
        _ => return Err(invalid("binding draft")),
    };
    rewrite(engine, binding, |d| *d = Definition::Binding(body))?;
    let draft = engine
        .drafts()
        .get(binding)
        .cloned()
        .ok_or_else(|| invalid("draft"))?;
    edit(
        engine,
        vec![crate::library::DraftEdit {
            id: binding,
            meta: meta("Alternative binding"),
            definition: draft.definition,
        }],
    )?;
    with(engine, f.component, component_body, |c| {
        c.implementations = vec![crate::BindingRef::new(binding, Revision(1))]
    })?;
    let revisions = publish(engine, vec![binding, f.component])?;
    let target = revisions
        .into_iter()
        .find(|r| r.id == f.component)
        .map(|r| ComponentRef::new(r.id, r.revision))
        .ok_or_else(|| invalid("component revision"))?;
    Ok((binding, target))
}

#[test]
fn a_choice_no_longer_offered_blocks_until_resolved() -> Result<()> {
    let Routed {
        mut engine,
        fixture: f,
        r1,
        ..
    } = routed()?;
    let (binding, target) = alternative_binding(&mut engine, &f)?;
    let before = engine.document().clone();
    let plan = engine.preview_update(revision_change(r1, target));
    assert!(
        plan.blockers.iter().any(|b| b
            == "R1: Resistor r2 does not offer its current footprint; supply a ChoiceResolution."),
        "{:?}",
        plan.blockers
    );
    assert_eq!(
        plan.blocker_lines[0].line,
        "This update needs a decision before it can apply"
    );
    assert!(
        engine
            .apply_update(plan.revision, plan.change, true)
            .is_err()
    );
    assert_eq!(engine.document(), &before);
    let choice = PhysicalChoice {
        binding,
        footprint: f.footprint,
    };
    let resolved = Change::ComponentRevision {
        instances: vec![r1],
        target,
        resolutions: Resolutions {
            choices: vec![ChoiceResolution {
                instance: r1,
                representation: None,
                physical: Some(Some(choice)),
            }],
            ..Default::default()
        },
    };
    // The resolution survives the transport form, including `physical`.
    let resolved: Change = serde_json::from_value(serde_json::to_value(&resolved)?)?;
    let plan = engine.preview_update(resolved);
    assert!(plan.blockers.is_empty(), "{:?}", plan.blockers);
    assert!(
        plan.changes
            .iter()
            .any(|c| c.contains("physical implementation"))
    );
    engine.apply_update(plan.revision, plan.change, false)?;
    assert_eq!(
        engine.project().instance(r1).and_then(|i| i.physical),
        Some(choice)
    );
    // Direct implementation changes are refused while the instance is placed.
    let r2 = by_designator(&engine, "R2")?;
    let direct = engine.apply(
        engine.revision(),
        Operation::Instance(InstanceCommand::SetPhysical {
            instance: r2,
            choice: Some(choice),
        }),
    );
    assert_eq!(direct.err().map(|e| e.code()), Some("conflict"));
    Ok(())
}

#[test]
fn a_representation_lineage_change_needs_explicit_unit_resolutions() -> Result<()> {
    let Routed {
        mut engine,
        fixture: f,
        r1,
        ..
    } = routed()?;
    // R3 has only an unused flag, no occurrence.
    let (r3, occurrence) = place(&mut engine, &f, "R3", 1, [40.0, 0.0])?;
    apply(
        &mut engine,
        Operation::Schematic(SchematicCommand::UnplaceUnit { occurrence }),
    )?;
    apply(
        &mut engine,
        Operation::Instance(InstanceCommand::SetUnitUnused {
            instance: r3,
            unit: UnitId(1),
            unused: true,
        }),
    )?;
    // A new symbol lineage whose only unit also has ID 1.
    let symbol = new_draft(&mut engine, DefinitionKind::Symbol)?;
    let body = match self::body(&engine, f.symbol)? {
        Definition::Symbol(s) => s,
        _ => return Err(invalid("symbol draft")),
    };
    edit(
        &mut engine,
        vec![crate::library::DraftEdit {
            id: symbol,
            meta: meta("Alternative symbol"),
            definition: Definition::Symbol(body),
        }],
    )?;
    with(&mut engine, f.component, component_body, |c| {
        c.representations = vec![SymbolRef::new(symbol, Revision(1))]
    })?;
    let revisions = publish(&mut engine, vec![symbol, f.component])?;
    let target = revisions
        .into_iter()
        .find(|r| r.id == f.component)
        .map(|r| ComponentRef::new(r.id, r.revision))
        .ok_or_else(|| invalid("component revision"))?;
    for (instance, drop) in [(r1, false), (r3, true)] {
        let choice = ChoiceResolution {
            instance,
            representation: Some(symbol),
            physical: None,
        };
        let change = |units| Change::ComponentRevision {
            instances: vec![instance],
            target,
            resolutions: Resolutions {
                choices: vec![choice.clone()],
                units,
                regroups: vec![],
                fields: vec![],
                functions: vec![],
                parts: vec![],
            },
        };
        let blocked = engine.preview_update(change(vec![]));
        assert!(
            blocked
                .blockers
                .iter()
                .any(|b| b.contains("UnitResolution")),
            "{instance}: {:?}",
            blocked.blockers
        );
        let resolution = UnitResolution {
            instance,
            unit: UnitId(1),
            target: if drop {
                UnitTarget::Drop
            } else {
                UnitTarget::Unit(UnitId(1))
            },
        };
        let plan = engine.preview_update(change(vec![resolution]));
        assert!(plan.blockers.is_empty(), "{instance}: {:?}", plan.blockers);
        engine.apply_update(plan.revision, plan.change, false)?;
        let after = engine
            .project()
            .instance(instance)
            .cloned()
            .ok_or_else(|| invalid("instance"))?;
        assert_eq!(after.representation, symbol);
        assert!(after.unused_units.is_empty());
        assert_eq!(
            engine
                .project()
                .occurrences_of(instance)
                .map(|o| o.unit)
                .collect::<Vec<_>>(),
            if drop { vec![] } else { vec![UnitId(1)] }
        );
    }
    Ok(())
}

#[test]
fn removing_an_unused_unit_in_the_same_lineage_lists_the_flag_without_blocking() -> Result<()> {
    let mut engine = Engine::default();
    let f = component(
        &mut engine,
        &Spec {
            name: "Split pair",
            terminals: vec![(1, "1", passive()), (2, "2", passive())],
            units: vec![
                (1, "A", vec![(1, [-5.0, 0.0])]),
                (2, "B", vec![(2, [5.0, 0.0])]),
            ],
            package: vec![(1, "1"), (2, "2")],
            mapping: vec![(1, 1), (2, 2)],
            physical: true,
        },
    )?;
    let (x1, _) = place(&mut engine, &f, "X1", 1, [0.0, 0.0])?;
    apply(
        &mut engine,
        Operation::Instance(InstanceCommand::SetUnitUnused {
            instance: x1,
            unit: UnitId(2),
            unused: true,
        }),
    )?;
    let target = cascade(&mut engine, &f, |e| {
        with(e, f.symbol, symbol_body, |s| {
            let moved: Vec<_> = s.units[1].pins.drain(..).collect();
            s.units[0].pins.extend(moved);
            s.units.remove(1);
        })
    })?;
    let plan = engine.preview_update(revision_change(x1, target));
    assert!(plan.blockers.is_empty(), "{:?}", plan.blockers);
    assert!(
        plan.changes
            .iter()
            .any(|c| c == "X1: unit 2 is no longer marked unused."),
        "{:#?}",
        plan.changes
    );
    assert!(
        plan.changes
            .iter()
            .any(|c| c.contains("unit B (2) is removed"))
    );
    engine.apply_update(plan.revision, plan.change, false)?;
    assert!(
        engine
            .project()
            .instance(x1)
            .is_some_and(|i| i.unused_units.is_empty())
    );
    Ok(())
}

#[test]
fn symbol_drawing_changes_are_reported_as_presentation_only() -> Result<()> {
    let Routed {
        mut engine,
        fixture: f,
        r1,
        shared,
        ..
    } = routed()?;
    let target = cascade(&mut engine, &f, |e| {
        with(e, f.symbol, symbol_body, |s| {
            s.next_local = 6;
            // Move the designator, add a line and decorate pin 1 without
            // moving its connection end.
            if let crate::library::Item::Text(t) = &mut s.units[0].graphics[1].item {
                t.at.y_nm = nm(t.at.to_mm_f64()[1] + 1.0);
            }
            s.units[0].graphics.push(crate::library::Graphic {
                id: crate::GraphicId(5),
                item: crate::library::Item::Shape {
                    shape: shape_nm(crate::geometry::Shape::Line {
                        a: [-2.5, 0.0],
                        b: [2.5, 0.0],
                    }),
                    width_nm: nm(0.25),
                    fill: crate::library::Fill::None,
                },
            });
            s.units[0].pins[0].decorations.inverted = true;
        })
    })?;
    let plan = engine.preview_update(revision_change(r1, target));
    assert!(plan.blockers.is_empty(), "{:?}", plan.blockers);
    let graphics = "R1: unit A graphics: 1 added, 0 removed, 1 changed (presentation only; terminals and nets unchanged).";
    assert!(
        plan.changes.iter().any(|c| c == graphics),
        "{:?}",
        plan.changes
    );
    assert!(
        plan.changes
            .iter()
            .any(|c| c.starts_with("R1 terminal 1 pin in unit A: direction")),
        "{:?}",
        plan.changes
    );
    // No connection point moved, so no pin move is reported and the routed
    // copper is untouched.
    assert!(
        !plan
            .changes
            .iter()
            .any(|c| c.contains("pin in unit") && c.contains(" → ")),
        "{:?}",
        plan.changes
    );
    assert!(plan.conflicting_tracks.is_empty());
    engine.apply_update(engine.revision(), revision_change(r1, target), false)?;
    assert!(engine.project().tracks.iter().any(|t| t.id == shared));
    Ok(())
}

#[test]
fn a_pin_that_moves_and_changes_drawing_is_not_called_presentation_only() -> Result<()> {
    let Routed {
        mut engine,
        fixture: f,
        r1,
        ..
    } = routed()?;
    let target = cascade(&mut engine, &f, |e| {
        with(e, f.symbol, symbol_body, |s| {
            let pin = &mut s.units[0].pins[0];
            pin.position.y_nm = nm(pin.position_mm()[1] + 2.5);
            pin.decorations.inverted = true;
        })
    })?;
    let plan = engine.preview_update(revision_change(r1, target));
    let presentation: Vec<_> = plan
        .changes
        .iter()
        .filter(|c| c.starts_with("R1 terminal 1 pin in unit A: direction"))
        .collect();
    assert_eq!(presentation.len(), 1, "{:?}", plan.changes);
    assert!(
        presentation
            .iter()
            .all(|c| !c.contains("connection point") && !c.contains("presentation only")),
        "{:?}",
        plan.changes
    );
    assert!(
        plan.changes
            .iter()
            .any(|c| c.starts_with("R1 terminal 1 pin in unit A [") && c.contains(" → ")),
        "{:?}",
        plan.changes
    );
    Ok(())
}

#[test]
fn footprint_pad_diffs_name_each_aspect_by_pad_id() -> Result<()> {
    use crate::library::{
        DrawingLayer, Fill, FootprintGraphic, Hole, HoleShape, Item, MaskRule, PadKind, PadShape,
        Side,
    };
    let Routed {
        mut engine,
        fixture: f,
        r1,
        ..
    } = routed()?;
    let target = cascade(&mut engine, &f, |e| {
        with(e, f.footprint, footprint_body, |fp| {
            // Pad 1: reshaped, renumbered and given a tented mask; a 180°
            // turn of a rectangle is no turn. Pad 2: a plated hole, so it
            // becomes plated-through. A new mechanical pad with no terminal.
            let p1 = &mut fp.pads[0];
            p1.shape = PadShape::Oblong {
                size: pt([1.0, 1.4]),
            };
            p1.number = "A".into();
            p1.mask = MaskRule::Tented;
            p1.rotation_mdeg = mdeg(180.0);
            let p2 = &mut fp.pads[1];
            p2.kind = PadKind::PlatedThrough;
            p2.hole = Some(Hole {
                shape: HoleShape::Round {
                    diameter_nm: nm(0.5),
                },
                plated: true,
                offset: pt([0.0, 0.0]),
            });
            let mut tab = fp.pads[0].clone();
            tab.id = crate::PadId(fp.next_local);
            tab.kind = PadKind::Mechanical;
            tab.terminal = None;
            tab.number = "MP".into();
            tab.position = pt([0.0, 3.0]);
            // One assembly graphic changes, one silkscreen line is added.
            if let Some(FootprintGraphic {
                item: Item::Shape { width_nm, .. },
                ..
            }) = fp
                .graphics
                .iter_mut()
                .find(|g| g.layer == DrawingLayer::Assembly)
            {
                *width_nm = nm(0.12);
            }
            fp.graphics.push(FootprintGraphic {
                id: crate::GraphicId(fp.next_local + 1),
                layer: DrawingLayer::Silkscreen,
                side: Side::Component,
                item: Item::Shape {
                    shape: shape_nm(crate::geometry::Shape::Line {
                        a: [-1.0, 2.0],
                        b: [1.0, 2.0],
                    }),
                    width_nm: nm(0.15),
                    fill: Fill::None,
                },
            });
            fp.next_local += 2;
            fp.pads.push(tab);
        })
    })?;
    let plan = engine.preview_update(revision_change(r1, target));
    assert!(plan.blockers.is_empty(), "{:?}", plan.blockers);
    let has = |needle: &str| plan.changes.iter().any(|c| c.contains(needle));
    for needle in [
        "footprint pad ‘A’ is reshaped rect [1.0, 1.4] mm → oblong [1.0, 1.4] mm",
        "footprint pad ‘A’ is renumbered ‘1’ → ‘A’ (display only)",
        "footprint pad ‘A’ mask Inherit → Tented",
        "footprint pad ‘2’ kind Smd on Top → PlatedThrough on Top",
        "footprint pad ‘2’ hole none → drill ⌀0.5 mm",
        "add footprint pad ‘MP’: mechanical oblong",
        "at [0.0, 3.0] mm",
        "R1 pad A world geometry: rect",
        "→ oblong [1.0, 1.4] mm",
        "footprint Silkscreen graphics: 1 added, 0 removed, 0 changed (presentation only",
        "footprint Assembly graphics: 0 added, 0 removed, 1 changed (presentation only",
    ] {
        assert!(has(needle), "{needle}: {:#?}", plan.changes);
    }
    assert!(
        !has("turns"),
        "a rectangle turned 180° is unchanged: {:#?}",
        plan.changes
    );
    assert!(!has("unresolved"), "a mechanical pad needs no terminal");
    assert!(!has("moves"), "{:#?}", plan.changes);
    Ok(())
}

#[test]
fn a_retired_pad_lists_the_copper_touching_it() -> Result<()> {
    let Routed {
        mut engine,
        fixture: f,
        r1,
        shared,
        ..
    } = routed()?;
    let target = cascade(&mut engine, &f, |e| {
        with(e, f.footprint, footprint_body, |fp| {
            // Pad 2 is retired; a new pad with a new ID lands its terminal.
            let mut replacement = fp.pads[1].clone();
            replacement.id = crate::PadId(fp.next_local);
            fp.next_local += 1;
            fp.pads[1] = replacement;
        })
    })?;
    let plan = engine.preview_update(revision_change(r1, target));
    assert!(
        plan.changes
            .iter()
            .any(|c| c.starts_with("R1: footprint pad ‘2’ is retired")),
        "{:#?}",
        plan.changes
    );
    assert!(
        plan.warning_lines.iter().any(|w| w
            .detail
            .starts_with("A track on N2 touches R1 pad 2, which the update retires")
            && w.line == "A track on N2 loses R1 pad 2; it stays for rerouting"
            && w.refs.contains(&ObjectRef::Track { id: shared })),
        "{:#?}",
        plan.warning_lines
    );
    assert_eq!(
        plan.warnings,
        plan.warning_lines
            .iter()
            .map(|w| w.detail.clone())
            .collect::<Vec<_>>()
    );
    Ok(())
}

#[test]
fn array_growth_and_shrink_list_new_and_retired_pads() {
    use crate::library::footprint_source::{
        ArrayId, FootprintSource, GenerationKey, KeyedPad, SketchBlob, SolveSummary,
    };
    use crate::library::{FootprintDefinition, Pad};
    use crate::{PackageTerminalId, PadId};
    let key = |i| GenerationKey::Array {
        array: ArrayId(9),
        i,
        j: 0,
    };
    let footprint = |pads: &[(u32, u16, Option<u32>)]| FootprintDefinition {
        pads: pads
            .iter()
            .map(|(id, _, t)| {
                let mut pad = Pad::smd_rect(
                    PadId(*id),
                    PackageTerminalId(1),
                    "",
                    pt([0.0, 0.0]),
                    pt([1.0, 1.0]),
                );
                pad.terminal = t.map(PackageTerminalId);
                pad
            })
            .collect(),
        source: Some(Box::new(FootprintSource {
            evaluator: Default::default(),
            sketch: SketchBlob("{}".into()),
            parameters: vec![],
            pads: vec![],
            arrays: vec![],
            graphics: vec![],
            keys: pads
                .iter()
                .map(|(id, i, _)| KeyedPad {
                    key: key(*i),
                    pad: PadId(*id),
                })
                .collect(),
            overrides: vec![],
            solve: SolveSummary::default(),
            datum: None,
        })),
        ..FootprintDefinition::default()
    };
    let mut plan = UpdatePlan::new(0, revision_change(1, ComponentRef::default()));
    let a = footprint(&[(1, 0, Some(1)), (2, 1, Some(2)), (3, 2, Some(3))]);
    let grown = footprint(&[
        (1, 0, Some(1)),
        (2, 1, Some(2)),
        (3, 2, Some(3)),
        (4, 3, None),
        (5, 4, None),
    ]);
    footprint_details(&mut plan, "U1", 7, &a, &grown);
    let shrunk = footprint(&[(1, 0, Some(1))]);
    footprint_details(&mut plan, "U1", 7, &a, &shrunk);
    assert_eq!(
        plan.changes,
        vec![
            "U1: footprint array 9 3 → 5 instances; new pads 4, 5 (2 without a package terminal), retired pads none.".to_string(),
            "U1: footprint array 9 3 → 1 instances; new pads none (0 without a package terminal), retired pads 2, 3.".to_string(),
        ]
    );
    let lines: Vec<&str> = plan.items.iter().map(|c| c.line.as_str()).collect();
    assert_eq!(
        lines,
        [
            "U1: a footprint pad array grows from 3 to 5",
            "U1: a footprint pad array shrinks from 3 to 1",
        ]
    );
    assert!(plan.items.iter().all(|c| c.area == ChangeArea::Board
        && c.object == ChangeObject::Pad
        && c.refs == [ObjectRef::Instance { id: 7 }]));
}

#[test]
fn package_details_name_each_physical_change() {
    use crate::library::{ModelPlacement, PackageLead, PackageModel};
    use crate::materials::MaterialId;
    let a = PackageDefinition {
        envelope_nm: [nm(1.6), nm(0.8), nm(0.45)],
        ..PackageDefinition::default()
    };
    assert!(package_details(&a, &a).is_empty());
    // Lead contacts, a body, a model source, a placement.
    let mut b = a.clone();
    b.leads = vec![PackageLead {
        terminal: crate::PackageTerminalId(1),
        contact: crate::tests::support::pt([-0.65, 0.0]),
    }];
    assert_eq!(package_details(&a, &b), ["lead contacts 0 → 1."]);
    let mut c = a.clone();
    c.envelope_nm = [nm(2.0), nm(0.8), nm(0.45)];
    c.model = PackageModel::Envelope {
        material: MaterialId::Alumina96,
    };
    c.placement = ModelPlacement {
        translation_nm: crate::tests::support::nm3([0.0, 0.0, 0.05]),
        rotation_mdeg: [0, 0, 90_000].map(crate::units::Angle::normalized),
    };
    let lines = package_details(&a, &c);
    assert_eq!(lines.len(), 3, "{lines:?}");
    assert!(lines[0].starts_with("body "), "{lines:?}");
    assert!(lines[1].starts_with("3D model "), "{lines:?}");
    assert!(lines[2].starts_with("model placement"), "{lines:?}");
}

/// A package datum a linked design may reference is named in the update
/// preview when a revision adds, changes or removes it.
#[test]
fn package_details_name_each_datum_change() {
    let plain = PackageDefinition::default();
    let usb = PackageDefinition {
        datums: vec![crate::interface::tests::package_datums::usb4105_opening()],
        ..PackageDefinition::default()
    };
    assert_eq!(package_details(&plain, &usb), ["datum opening added."]);
    assert_eq!(package_details(&usb, &plain), ["datum opening removed."]);
    let mut wider = usb.clone();
    for d in &mut wider.datums {
        d.external = false;
    }
    assert_eq!(package_details(&usb, &wider), ["datum opening changed."]);
}

#[test]
fn a_package_change_is_listed_once_for_every_instance_it_reaches() -> Result<()> {
    let Routed {
        mut engine,
        fixture: f,
        r1,
        ..
    } = routed()?;
    let r2 = by_designator(&engine, "R2")?;
    let target = cascade(&mut engine, &f, |e| {
        with(e, f.package, package_body, |p| {
            let _ = p.resize_envelope([1.6, 0.8, 0.45]);
        })
    })?;
    let plan = engine.preview_update(Change::ComponentRevision {
        instances: vec![r1, r2],
        target,
        resolutions: Resolutions::default(),
    });
    let body: Vec<&String> = plan
        .changes
        .iter()
        .filter(|c| c.contains(": body "))
        .collect();
    assert_eq!(body.len(), 1, "{:?}", plan.changes);
    assert!(
        body[0].starts_with("R1, R2: body 2.0×1.2×0.6 → 1.6×0.8×0.45 mm"),
        "{body:?}"
    );
    Ok(())
}

/// Splitting a net offers only the copper that would join pads now on
/// different nets. Copper of the net elsewhere that joins no such pad (here
/// a floating track) stays; the old rule offered every track of the net.
#[test]
fn a_split_offers_only_the_copper_joining_both_sides() -> Result<()> {
    let Routed {
        mut engine,
        r1,
        shared,
        unaffected,
        ..
    } = routed()?;
    let floating = route(&mut engine, ep(r1, 2), [20.0, 20.0], [24.0, 20.0])?;
    let wire = engine.project().wires[0].id;
    let plan = engine.preview_update(Change::Schematic {
        command: SchematicCommand::Disconnect { wire },
    });
    assert_eq!(plan.conflicting_tracks, vec![shared]);
    let [conflict] = plan.conflicts.as_slice() else {
        return Err(invalid("one conflict expected"));
    };
    assert_eq!(conflict.reason, ConflictReason::NetChanged);
    // The conflict names the pad its copper would join on the other net.
    let Some(ObjectRef::Pad { instance, .. }) = conflict.pad else {
        return Err(invalid("the pad of the other net is named"));
    };
    let net_after = |engine: &Engine, terminal| {
        stage_change(engine.project(), &plan.change, &engine.copper_graph(), None)
            .ok()
            .and_then(|next| next.net_of(terminal).map(|n| n.id))
    };
    let r2 = by_designator(&engine, "R2")?;
    let pad_terminal = if instance == r1 { ep(r1, 2) } else { ep(r2, 1) };
    assert_ne!(
        net_after(&engine, pad_terminal),
        Some(conflict.net),
        "the named pad is on another net after the update"
    );
    engine.apply_update(plan.revision, plan.change, true)?;
    assert_eq!(
        engine
            .project()
            .tracks
            .iter()
            .map(|t| t.id)
            .collect::<Vec<_>>(),
        [unaffected, floating]
    );
    Ok(())
}

/// A net that only loses a terminal keeps all its copper: R3.1 joins N2
/// and leaves it again, and the track between R1.2 and R2.1 still joins
/// pads of N2 only. The old rule offered it for removal.
#[test]
fn a_net_losing_an_unrouted_terminal_keeps_its_copper() -> Result<()> {
    let Routed {
        mut engine,
        fixture: f,
        r1,
        ..
    } = routed()?;
    let (r3, _) = place(&mut engine, &f, "R3", 1, [30.0, 0.0])?;
    let wired = engine.preview_update(Change::Schematic {
        command: SchematicCommand::Connect {
            from: crate::schematic::WireTarget::Terminal(ep(r3, 1)),
            to: crate::schematic::WireTarget::Terminal(ep(r1, 2)),
        },
    });
    engine.apply_update(wired.revision, wired.change, false)?;
    let synced = engine.preview_update(Change::SyncPcb {});
    engine.apply_update(synced.revision, synced.change, false)?;
    let wire = engine
        .project()
        .wires
        .iter()
        .find(|w| w.from.terminal() == Some(ep(r3, 1)) || w.to.terminal() == Some(ep(r3, 1)))
        .map(|w| w.id)
        .ok_or_else(|| invalid("R3 wire"))?;
    let tracks = engine.project().tracks.clone();
    let plan = engine.preview_update(Change::Schematic {
        command: SchematicCommand::Disconnect { wire },
    });
    assert!(plan.blockers.is_empty(), "{:?}", plan.blockers);
    assert!(plan.conflicting_tracks.is_empty(), "{:?}", plan.conflicts);
    assert!(plan.conflicting_vias.is_empty());
    engine.apply_update(plan.revision, plan.change, false)?;
    assert_eq!(engine.project().tracks, tracks);
    Ok(())
}

mod review_data;

/// The impact plan measures pad clearance with the project's effective
/// rules: a pad moved to 0.3 mm from another net's track passes the
/// default 0.2 mm, but becomes a planned conflict once the track's net is
/// in a class of 0.4 mm clearance.
#[test]
fn the_impact_plan_reads_net_class_clearances() -> Result<()> {
    use crate::rules::{NetClassSpec, RulesCommand};
    let Routed {
        mut engine,
        fixture: f,
        r1,
        shared,
        ..
    } = routed()?;
    let track = engine
        .project()
        .tracks
        .iter()
        .find(|t| t.id == shared)
        .cloned()
        .ok_or_else(|| invalid("track"))?;
    // R1 stands unrotated at (8, 8) with the track along y = 8 from its
    // pad 2: pad 1 moves to 0.3 mm above the track's edge.
    let placement = engine
        .project()
        .placements
        .iter()
        .find(|p| p.instance == r1)
        .cloned()
        .ok_or_else(|| invalid("placement"))?;
    assert_eq!(placement.rotation_deg(), 0.0);
    let above = track.start_mm()[1] - placement.position_mm()[1] + track.width_mm() / 2.0 + 0.3;
    let target = cascade(&mut engine, &f, |e| {
        with(e, f.footprint, footprint_body, |fp| {
            let pad = &mut fp.pads[0];
            let unturned = pad.rotation_deg() == 0.0 || pad.rotation_deg() == 180.0;
            let half = pad.shape.extent()[usize::from(unturned)] / 2.0;
            pad.position = pt([3.0, above + half]);
        })
    })?;
    let plan = engine.preview_update(revision_change(r1, target));
    assert!(
        plan.conflicts
            .iter()
            .all(|c| c.reason != ConflictReason::Clearance),
        "0.3 mm passes the default 0.2 mm: {:?}",
        plan.conflicts
    );
    let crate::Outcome::NetClassAdded { class } = apply(
        &mut engine,
        Operation::Rules(RulesCommand::AddNetClass {
            class: NetClassSpec {
                name: "Wide".into(),
                clearance_nm: Some(crate::units::Nm::from_mm_f64_rounded(0.4)?),
                ..NetClassSpec::default()
            },
        }),
    )?
    else {
        return Err(invalid("class added"));
    };
    apply(
        &mut engine,
        Operation::Rules(RulesCommand::AssignNets {
            nets: vec![track.net],
            class: Some(class),
        }),
    )?;
    let plan = engine.preview_update(revision_change(r1, target));
    let [conflict] = plan.conflicts.as_slice() else {
        return Err(invalid("one conflict expected"));
    };
    assert_eq!(conflict.track, shared);
    assert_eq!(conflict.reason, ConflictReason::Clearance);
    Ok(())
}

/// Run 3, finding 9: a new part joining a routed net reports its own pads
/// as new, not every pad of the net that was fine before the update.
#[test]
fn a_part_joining_a_routed_net_reports_only_its_own_pads_as_new() -> Result<()> {
    let Routed {
        mut engine,
        fixture: f,
        r1,
        ..
    } = routed()?;
    let r2 = by_designator(&engine, "R2")?;
    let (id, _) = place(&mut engine, &f, "R3", 1, [30.0, 0.0])?;
    let wired = engine.preview_update(Change::Schematic {
        command: SchematicCommand::Connect {
            from: crate::schematic::WireTarget::Terminal(ep(id, 1)),
            to: crate::schematic::WireTarget::Terminal(ep(r1, 2)),
        },
    });
    engine.apply_update(wired.revision, wired.change, false)?;
    let plan = engine.preview_update(Change::SyncPcb {});
    let unrouted: Vec<_> = plan
        .findings
        .new
        .iter()
        .filter(|f| f.code == "board.unrouted")
        .collect();
    assert_eq!(unrouted.len(), 1, "{unrouted:?}");
    assert!(unrouted[0].message.contains("R3"), "{unrouted:?}");
    for other in [r1, r2] {
        assert!(
            !unrouted[0]
                .objects
                .iter()
                .any(|o| matches!(o, ObjectRef::Pad { instance, .. } if *instance == other)),
            "{unrouted:?}"
        );
    }
    Ok(())
}

/// Run 4, A13: a part the update stages beside the board has its holes and
/// copper past the board's edge; the review's "after this update" leaves
/// out their edge-clearance findings as it leaves out their copper outside
/// the outline. Measured on the showcase: a placement taken off the board
/// (as a staged one is) whose pads have holes.
#[test]
fn a_staged_part_s_edge_clearance_is_not_a_new_finding() -> Result<()> {
    let engine = Engine::showcase()?;
    let project = engine.project().clone();
    let holed = crate::layout::placed_pads(&project)
        .into_iter()
        .find(|p| p.pad.kind == crate::library::PadKind::PlatedThrough)
        .map(|p| p.instance)
        .ok_or_else(|| crate::Error::NotFound("no part with plated holes".into()))?;
    // `project` without it, `next` with it beyond the board's right edge.
    let mut before = project.clone();
    before.placements.retain(|p| p.instance != holed);
    let mut next = project.clone();
    let outline_right = next.board_size.x_nm.to_mm_f64();
    for p in &mut next.placements {
        if p.instance == holed {
            p.position = crate::units::PointNm::from_mm_f64_rounded([
                outline_right + 0.5,
                p.position_mm()[1],
            ])?;
        }
    }
    let names_it = |f: &Finding| {
        f.objects.iter().any(
            |o| matches!(o, ObjectRef::Pad { instance, .. } | ObjectRef::Instance { id: instance } if *instance == holed),
        )
    };
    let settings = crate::layout::CheckSettings::default();
    let edge = |fs: &[Finding]| {
        fs.iter()
            .filter(|f| f.code == "board.edge_clearance" && names_it(f))
            .count()
    };
    assert!(
        edge(&findings(&next, &settings)) > 0,
        "the board checks flag the holes past the edge"
    );
    assert_eq!(edge(&findings_after(&before, &next, &settings)), 0);
    Ok(())
}
