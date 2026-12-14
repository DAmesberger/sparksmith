//! Net classes through the public engine: routing takes and enforces the
//! class width, assignments follow schematic merges and splits, and the
//! `net_class.*` queries describe membership without applying anything.
use super::support::*;
use crate::layout::{self, LayoutCommand, RouteRequest};
use crate::model::CopperLayer;
use crate::rules::netclass::{ClassBasis, NetClassReport};
use crate::rules::{
    ClassLayer, ClassSpan, ClassVias, NetClass, NetClassId, NetClassPattern, NetClassSpec,
    RulesCommand,
};
use crate::schematic::SchematicCommand;
use crate::{Engine, Error, Layer, Operation, Outcome, Query, QueryResult, Result};

fn add_class(engine: &mut Engine, class: NetClassSpec) -> Result<NetClassId> {
    match apply(
        engine,
        Operation::Rules(RulesCommand::AddNetClass { class }),
    )? {
        Outcome::NetClassAdded { class } => Ok(class),
        _ => Err(Error::Invalid("no class added".into())),
    }
}

fn assign(engine: &mut Engine, nets: Vec<crate::Id>, class: Option<NetClassId>) -> Result<()> {
    apply(
        engine,
        Operation::Rules(RulesCommand::AssignNets { nets, class }),
    )
    .map(|_| ())
}

fn power() -> NetClassSpec {
    NetClassSpec {
        name: "Power".into(),
        track_width_nm: Some(nm(0.5)),
        track_width_min_nm: Some(nm(0.4)),
        via_drill_nm: Some(nm(0.4)),
        via_diameter_nm: Some(nm(0.8)),
        ..Default::default()
    }
}

fn route(net: crate::Id, width: f64) -> Operation {
    Operation::Layout(LayoutCommand::Route {
        request: RouteRequest {
            net,
            start: [9.2, 8.0],
            end: [14.8, 8.0],
            width,
            layer: Layer::Top.into(),
        },
    })
}

fn list(engine: &Engine) -> Result<NetClassReport> {
    match engine.query(Query::NetClasses {})? {
        QueryResult::NetClasses(report) => Ok(*report),
        _ => Err(Error::Invalid("not a net class report".into())),
    }
}

#[test]
fn routing_takes_and_enforces_the_class_width() -> Result<()> {
    let mut engine = Engine::demo()?;
    let r1 = by_designator(&engine, "R1")?;
    let shared = net_of(&engine, ep(r1, 2))?;
    // Unclassed nets keep today's defaults.
    assert_eq!(layout::route_width(engine.project(), shared).value, 0.3);
    let via = layout::class_via(engine.project(), shared, [1.0, 1.0]);
    assert_eq!((via.drill, via.diameter), (0.3, 0.6));
    let class = add_class(&mut engine, power())?;
    assign(&mut engine, vec![shared], Some(class))?;
    let width = layout::route_width(engine.project(), shared);
    assert_eq!(width.value, 0.5);
    assert_eq!(width.source.describe(), "net class Power");
    let via = layout::class_via(engine.project(), shared, [1.0, 1.0]);
    assert_eq!(
        (via.drill, via.diameter, via.tenting),
        (0.4, 0.8, crate::model::ViaTenting::Both)
    );

    let kept = Snapshot::of(&engine);
    let refused = engine.apply(engine.revision(), route(shared, 0.3));
    let Err(error) = refused else {
        return Err(Error::Invalid("a narrow route was accepted".into()));
    };
    let text = error.to_string();
    assert!(
        text.contains("0.4 mm (net class Power: min track width)"),
        "{text}"
    );
    assert!(crate::issues::style::check(&text).is_empty(), "{text}");
    kept.assert_kept(&engine, "narrow route");

    apply(&mut engine, route(shared, 0.5))?;
    let track = engine.project().tracks[0].id;
    let narrow = engine.apply(
        engine.revision(),
        Operation::Layout(LayoutCommand::SetTrack {
            id: track,
            width: Some(0.35),
            layer: None,
            teardrop: None,
        }),
    );
    assert!(narrow.is_err());
    // Removing the class lifts its minimum again.
    assign(&mut engine, vec![shared], None)?;
    apply(
        &mut engine,
        Operation::Layout(LayoutCommand::SetTrack {
            id: track,
            width: Some(0.35),
            layer: None,
            teardrop: None,
        }),
    )?;
    Ok(())
}

#[test]
fn assignments_follow_a_schematic_merge_and_undo() -> Result<()> {
    let mut engine = Engine::demo()?;
    let r1 = by_designator(&engine, "R1")?;
    let (left, shared) = (net_of(&engine, ep(r1, 1))?, net_of(&engine, ep(r1, 2))?);
    assert_ne!(left, shared);
    let class = add_class(&mut engine, power())?;
    assign(&mut engine, vec![left], Some(class))?;
    let before = engine.project().rules.clone();
    connect(&mut engine, ep(r1, 1), ep(r1, 2))?;
    let merged = net_of(&engine, ep(r1, 1))?;
    assert_eq!(merged, net_of(&engine, ep(r1, 2))?);
    let project = engine.project();
    assert_eq!(
        project.rules.class_of(merged, project.net_name(merged)),
        Some(class)
    );
    assert_eq!(project.rules.assignments.len(), 1);
    // Splitting again: the wire goes, both pieces keep the class.
    let wire = wire_between(&engine, ep(r1, 1), ep(r1, 2))?;
    apply(
        &mut engine,
        Operation::Schematic(SchematicCommand::Disconnect { wire }),
    )?;
    let project = engine.project();
    for terminal in [ep(r1, 1), ep(r1, 2)] {
        let net = net_of(&engine, terminal)?;
        assert_eq!(
            project.rules.class_of(net, project.net_name(net)),
            Some(class)
        );
    }
    engine.undo()?;
    engine.undo()?;
    assert_eq!(engine.project().rules, before);
    Ok(())
}

#[test]
fn queries_report_membership_and_preview_patterns() -> Result<()> {
    let mut engine = Engine::demo()?;
    let r1 = by_designator(&engine, "R1")?;
    let shared = net_of(&engine, ep(r1, 2))?;
    let class = add_class(&mut engine, power())?;
    let report = list(&engine)?;
    assert_eq!(report.classes.len(), 1);
    assert_eq!(report.classes[0].members, 0);
    assert_eq!(report.classes[0].track_width.value, 0.5);
    assert_eq!(report.nets.len(), engine.project().nets.len());

    let patterns = vec![NetClassPattern {
        pattern: "N*".into(),
        class,
    }];
    let kept = Snapshot::of(&engine);
    let QueryResult::NetClassChanges(changes) = engine.query(Query::PreviewNetClassPatterns {
        patterns: patterns.clone(),
    })?
    else {
        return Err(Error::Invalid("not a pattern preview".into()));
    };
    // Every demo net has a default "N…" name.
    assert_eq!(changes.len(), engine.project().nets.len());
    kept.assert_kept(&engine, "pattern preview");

    apply(
        &mut engine,
        Operation::Rules(RulesCommand::SetPatterns { patterns }),
    )?;
    assign(&mut engine, vec![shared], Some(class))?;
    let report = list(&engine)?;
    assert_eq!(report.classes[0].members, engine.project().nets.len());
    let basis = |net| {
        report
            .nets
            .iter()
            .find(|m| m.net == net)
            .and_then(|m| m.basis.clone())
    };
    assert_eq!(basis(shared), Some(ClassBasis::Explicit));
    let other = net_of(&engine, ep(r1, 1))?;
    assert!(matches!(basis(other), Some(ClassBasis::Pattern { .. })));
    Ok(())
}

#[test]
fn refused_class_commands_leave_the_document_unchanged() -> Result<()> {
    let mut engine = Engine::demo()?;
    let class = add_class(&mut engine, power())?;
    let kept = Snapshot::of(&engine);
    for operation in [
        RulesCommand::AddNetClass {
            class: NetClassSpec {
                name: "power".into(),
                ..Default::default()
            },
        },
        RulesCommand::AssignNets {
            nets: vec![99_999],
            class: Some(class),
        },
        RulesCommand::AssignNets {
            nets: vec![],
            class: Some(class),
        },
        RulesCommand::SetClassClearance {
            a: class,
            b: NetClassId(77),
            nm: Some(nm(0.3)),
            isolation: false,
        },
        RulesCommand::DeleteNetClass {
            class: NetClassId(77),
        },
    ] {
        let result = engine.apply(engine.revision(), Operation::Rules(operation));
        let Err(error) = result else {
            return Err(Error::Invalid("a bad class command was accepted".into()));
        };
        assert!(
            crate::issues::style::check(&error.to_string()).is_empty(),
            "{error}"
        );
        kept.assert_kept(&engine, "refused class command");
    }
    Ok(())
}

#[test]
fn net_class_queries_are_served() {
    let text = crate::schemas().to_string();
    for name in [
        "net_class.list",
        "net_class.preview_patterns",
        "track_width_min_nm",
    ] {
        assert!(text.contains(name), "{name}");
    }
}

/// A class clearance applies between copper of different parts and
/// tracks, but not between two pads of one footprint, whose spacing the
/// footprint fixes: on the showcase a Power class of 0.3 mm over GND and
/// VCC flags none of the QFN's pads against its exposed pad, while a
/// clearance of 1 mm still flags Power copper against other parts.
#[test]
fn class_clearance_spares_pads_of_one_footprint() -> Result<()> {
    use crate::diagnostics::ObjectRef;
    let mut engine = Engine::showcase()?;
    let nets: Vec<crate::Id> = engine
        .project()
        .nets
        .iter()
        .filter(|n| n.name == "GND" || n.name == "VCC")
        .map(|n| n.id)
        .collect();
    assert_eq!(nets.len(), 2);
    let class = add_class(
        &mut engine,
        NetClassSpec {
            name: "Power".into(),
            clearance_nm: Some(nm(0.3)),
            ..Default::default()
        },
    )?;
    assign(&mut engine, nets, Some(class))?;
    let same_part = |objects: &[ObjectRef]| match objects {
        [
            ObjectRef::Pad { instance: a, .. },
            ObjectRef::Pad { instance: b, .. },
        ] => a == b,
        _ => false,
    };
    let clearance = |engine: &Engine| -> Vec<crate::diagnostics::Finding> {
        layout::checks(engine.project(), engine.check_settings())
            .into_iter()
            .filter(|f| f.code == "board.clearance")
            .collect()
    };
    let findings = clearance(&engine);
    assert!(
        findings.iter().all(|f| !same_part(&f.objects)),
        "{findings:#?}"
    );
    let mut wide = list(&engine)?
        .classes
        .into_iter()
        .find(|c| c.class.id == class)
        .ok_or_else(|| Error::Invalid("class".into()))?
        .class;
    wide.clearance_nm = Some(nm(1.0));
    apply(
        &mut engine,
        Operation::Rules(RulesCommand::EditNetClass { class: wide }),
    )?;
    let findings = clearance(&engine);
    assert!(
        findings
            .iter()
            .any(|f| f.message.contains("net class Power") && !same_part(&f.objects)),
        "{findings:#?}"
    );
    assert!(findings.iter().all(|f| !same_part(&f.objects)));
    Ok(())
}

/// The footprint exception is for fab spacing only. With VCC and GND in
/// classes of their own, a 1 mm class-to-class clearance flags no two pads
/// of one footprint; marked as an isolation clearance, the separation the
/// design requires, it flags the VCC and GND pads of one footprint too,
/// citing the isolation.
#[test]
fn an_isolation_clearance_holds_inside_a_footprint_and_fab_spacing_does_not() -> Result<()> {
    use crate::diagnostics::ObjectRef;
    let mut engine = Engine::showcase()?;
    let net = |engine: &Engine, name: &str| -> Result<crate::Id> {
        engine
            .project()
            .nets
            .iter()
            .find(|n| n.name == name)
            .map(|n| n.id)
            .ok_or_else(|| Error::Invalid(name.into()))
    };
    let (vcc, gnd) = (net(&engine, "VCC")?, net(&engine, "GND")?);
    let supply = add_class(
        &mut engine,
        NetClassSpec {
            name: "Supply".into(),
            ..Default::default()
        },
    )?;
    let ground = add_class(
        &mut engine,
        NetClassSpec {
            name: "Ground".into(),
            ..Default::default()
        },
    )?;
    assign(&mut engine, vec![vcc], Some(supply))?;
    assign(&mut engine, vec![gnd], Some(ground))?;
    let set = |engine: &mut Engine, isolation: bool| {
        apply(
            engine,
            Operation::Rules(RulesCommand::SetClassClearance {
                a: supply,
                b: ground,
                nm: Some(nm(1.0)),
                isolation,
            }),
        )
    };
    let inside = |engine: &Engine| -> Vec<crate::diagnostics::Finding> {
        layout::checks(engine.project(), engine.check_settings())
            .into_iter()
            .filter(|f| f.code == "board.clearance")
            .filter(|f| {
                matches!(
                    f.objects.as_slice(),
                    [ObjectRef::Pad { instance: a, .. }, ObjectRef::Pad { instance: b, .. }]
                        if a == b
                )
            })
            .collect()
    };
    set(&mut engine, false)?;
    assert!(inside(&engine).is_empty(), "{:#?}", inside(&engine));
    set(&mut engine, true)?;
    let found = inside(&engine);
    assert!(!found.is_empty(), "the VCC and GND pads of one part");
    for f in &found {
        assert!(
            f.message
                .contains("(net classes Supply and Ground: isolation)"),
            "{}",
            f.message
        );
        assert!(f.message.starts_with("Clearance < 1 mm"), "{}", f.message);
    }
    // The isolation flag is saved with the pair.
    let file = crate::format::EditorFile::from_document(engine.document());
    let reopened = crate::format::roundtrip_tree(&file)?;
    assert!(reopened.project.rules.class_clearances[0].isolation);
    Ok(())
}

fn side(
    object: crate::rules::CopperObject,
    class: Option<NetClassId>,
) -> crate::rules::ClearanceSide {
    crate::rules::ClearanceSide { object, class }
}

/// Gap 13 of the E2E log: the two clearances resolve separately. Rule
/// values are the default profile's 0.2 mm.
#[test]
fn fill_clearance_applies_to_fills_only() -> Result<()> {
    use crate::rules::CopperObject::{Fill, Pad, Track};
    let mut engine = Engine::demo()?;
    let usb = add_class(
        &mut engine,
        NetClassSpec {
            name: "USB".into(),
            fill_clearance_nm: Some(nm(0.35)),
            ..Default::default()
        },
    )?;
    let wide = add_class(
        &mut engine,
        NetClassSpec {
            name: "Wide".into(),
            clearance_nm: Some(nm(0.5)),
            ..Default::default()
        },
    )?;
    let near = add_class(
        &mut engine,
        NetClassSpec {
            name: "Near".into(),
            clearance_nm: Some(nm(0.5)),
            fill_clearance_nm: Some(nm(0.25)),
            ..Default::default()
        },
    )?;
    let low = add_class(
        &mut engine,
        NetClassSpec {
            name: "Low".into(),
            fill_clearance_nm: Some(nm(0.05)),
            ..Default::default()
        },
    )?;
    let rules = &engine.project().rules;
    let mm = |a, b| rules.clearance(a, b).value;
    // Fill clearance set: fills keep it, tracks and pads do not.
    assert_eq!(mm(side(Fill, None), side(Track, Some(usb))), 0.35);
    assert_eq!(mm(side(Fill, None), side(Pad, Some(usb))), 0.35);
    assert_eq!(mm(side(Track, Some(usb)), side(Pad, None)), 0.2);
    assert_eq!(mm(side(Track, Some(usb)), side(Track, None)), 0.2);
    // A fill of the class keeps it too.
    assert_eq!(mm(side(Fill, Some(usb)), side(Track, None)), 0.35);
    // Unset: the class clearance applies to fills, as before.
    assert_eq!(mm(side(Fill, None), side(Track, Some(wide))), 0.5);
    assert_eq!(mm(side(Track, Some(wide)), side(Track, None)), 0.5);
    // Set lower than the clearance: it stands in for it against fills.
    assert_eq!(mm(side(Fill, None), side(Track, Some(near))), 0.25);
    assert_eq!(mm(side(Track, Some(near)), side(Track, None)), 0.5);
    // Never below the rule.
    assert_eq!(mm(side(Fill, None), side(Track, Some(low))), 0.2);
    // The source names the class that set it.
    assert_eq!(
        rules
            .clearance(side(Fill, None), side(Track, Some(usb)))
            .source,
        crate::rules::RuleSource::NetClass {
            class: "USB".into()
        }
    );
    // The report carries both.
    let report = list(&engine)?;
    let row = report
        .classes
        .iter()
        .find(|r| r.class.id == usb)
        .ok_or_else(|| Error::Invalid("no row".into()))?;
    assert_eq!(row.clearance.value, 0.2);
    assert_eq!(row.fill_clearance.value, 0.35);
    assert_eq!(row.class.fill_clearance_nm, Some(nm(0.35)));
    Ok(())
}

/// The E2E board's trouble: a class keeping fills 0.35 mm off must still
/// route between pads 0.2 mm apart. The same value as a plain clearance is
/// refused.
#[test]
fn a_fill_clearance_leaves_a_tight_route_routable() -> Result<()> {
    let route_near_pad = |engine: &mut Engine, net| {
        // Past R2's pad, whose edge is at x 15.2 − 0.5: the track's edge is
        // 14.7 − 14.3 − 0.15 = 0.25 mm from it.
        apply(
            engine,
            Operation::Layout(LayoutCommand::Route {
                request: RouteRequest {
                    net,
                    start: [14.3, 6.0],
                    end: [14.3, 10.0],
                    width: 0.3,
                    layer: Layer::Top.into(),
                },
            }),
        )
    };
    for (spec, routes) in [
        (
            NetClassSpec {
                name: "Fill only".into(),
                fill_clearance_nm: Some(nm(0.35)),
                ..Default::default()
            },
            true,
        ),
        (
            NetClassSpec {
                name: "All".into(),
                clearance_nm: Some(nm(0.35)),
                ..Default::default()
            },
            false,
        ),
    ] {
        let mut engine = Engine::demo()?;
        let pad_net = layout::placed_pads(engine.project())
            .into_iter()
            .find(|p| (p.pad_transform().apply([0.0, 0.0])[0] - 15.2).abs() < 1e-6)
            .and_then(|p| p.net);
        let net = engine
            .project()
            .nets
            .iter()
            .map(|n| n.id)
            .find(|n| Some(*n) != pad_net)
            .ok_or_else(|| Error::Invalid("no other net".into()))?;
        let class = add_class(&mut engine, spec)?;
        assign(&mut engine, vec![net], Some(class))?;
        let revision = engine.revision();
        assert_eq!(route_near_pad(&mut engine, net).is_ok(), routes);
        assert_eq!(engine.revision(), revision + u64::from(routes));
    }
    Ok(())
}

#[test]
fn a_bad_fill_clearance_is_refused_and_an_unset_one_stays_off_the_wire() -> Result<()> {
    let mut engine = Engine::demo()?;
    let revision = engine.revision();
    for bad in [nm(-0.1), nm(30.0)] {
        let refused = add_class(
            &mut engine,
            NetClassSpec {
                name: "Bad".into(),
                fill_clearance_nm: Some(bad),
                ..Default::default()
            },
        );
        assert!(refused.is_err(), "{bad:?}");
        assert_eq!(engine.revision(), revision);
    }
    // Set, edit, undo through the public commands.
    let id = add_class(
        &mut engine,
        NetClassSpec {
            name: "USB".into(),
            ..Default::default()
        },
    )?;
    let mut class = engine
        .project()
        .rules
        .class(id)
        .cloned()
        .ok_or_else(|| Error::Invalid("no class".into()))?;
    // Existing files and fill keys are unchanged while it is unset.
    let unset = serde_json::to_value(&class).map_err(|e| Error::Invalid(e.to_string()))?;
    assert!(unset.get("fill_clearance_nm").is_none());
    class.fill_clearance_nm = Some(nm(0.4));
    apply(
        &mut engine,
        Operation::Rules(RulesCommand::EditNetClass {
            class: class.clone(),
        }),
    )?;
    assert_eq!(
        engine
            .project()
            .rules
            .class(id)
            .and_then(|c| c.fill_clearance_nm),
        Some(nm(0.4))
    );
    engine.undo()?;
    assert_eq!(
        engine
            .project()
            .rules
            .class(id)
            .and_then(|c| c.fill_clearance_nm),
        None
    );
    Ok(())
}

/// Red when the class's vias are not read by one of: adding a via, a route
/// edit set, the board check.
#[test]
fn a_class_allows_its_nets_so_many_vias() -> Result<()> {
    let mut engine = Engine::demo()?;
    let net = engine.project().nets.first().map(|n| n.id);
    let net = net.ok_or_else(|| Error::NotFound("a net".into()))?;
    let name = engine.project().net_name(net).to_owned();
    let row = |max| NetClassSpec {
        name: "B-row".into(),
        vias: Some(ClassVias {
            spans: Some(vec![ClassSpan::Through]),
            max: Some(max),
        }),
        ..Default::default()
    };
    let class = add_class(&mut engine, row(1))?;
    assign(&mut engine, vec![net], Some(class))?;
    let [w, h] = engine.project().board_size_mm();
    let via = |k: f64| layout::ViaRequest::fixture(net, [w - 1.0 - 3.0 * k, h - 1.0]);
    let add = |via| Operation::Layout(LayoutCommand::AddVia { via });
    apply(&mut engine, add(via(0.0)))?;
    let edits = Operation::Layout(LayoutCommand::ApplyRoute {
        edits: layout::RouteEditSet {
            vias: vec![via(1.0)],
            ..Default::default()
        },
    });
    for second in [add(via(1.0)), edits] {
        let refused = apply(&mut engine, second).err().map(|e| e.to_string());
        assert_eq!(
            refused,
            Some(format!("Net class B-row allows 1 via on {name}"))
        );
    }
    assert!(layout::via_class::findings(engine.project()).is_empty());
    assert!(
        layout::via_class::check_change(engine.project(), net, CopperLayer::Bottom, true).is_err()
    );
    // A class edit leaves the copper and the check tells it.
    let edited = |max| {
        Operation::Rules(RulesCommand::EditNetClass {
            class: NetClass::from_spec(class, row(max)),
        })
    };
    apply(&mut engine, edited(2))?;
    apply(&mut engine, add(via(1.0)))?;
    apply(&mut engine, edited(1))?;
    let found = layout::via_class::findings(engine.project());
    assert_eq!(
        found.iter().map(|f| f.message.clone()).collect::<Vec<_>>(),
        [format!(
            "Via on {name}: net class B-row allows 1 via, this is the 2nd; {name} has 2 vias"
        )]
    );
    // A waiver holds for the second via, not for a third.
    assert!(found.iter().all(|f| !f.measured.is_empty()));
    apply(&mut engine, edited(0))?;
    assert_eq!(layout::via_class::findings(engine.project()).len(), 2);
    Ok(())
}

/// Red when a class's layers are not read by routing or the board check.
#[test]
fn a_class_keeps_its_nets_on_its_layers() -> Result<()> {
    let mut engine = Engine::demo()?;
    let net = engine.project().nets.first().map(|n| n.id);
    let net = net.ok_or_else(|| Error::NotFound("a net".into()))?;
    let name = engine.project().net_name(net).to_owned();
    let row = |layers| NetClassSpec {
        name: "A-row".into(),
        layers,
        ..Default::default()
    };
    let class = add_class(&mut engine, row(Some(vec![ClassLayer::Top])))?;
    assign(&mut engine, vec![net], Some(class))?;
    let [w, h] = engine.project().board_size_mm();
    let route = |layer| {
        Operation::Layout(LayoutCommand::ApplyRoute {
            edits: layout::RouteEditSet {
                add: vec![RouteRequest {
                    net,
                    start: [w - 4.0, h - 1.0],
                    end: [w - 2.0, h - 1.0],
                    width: 0.25,
                    layer,
                }],
                ..Default::default()
            },
        })
    };
    let refused = apply(&mut engine, route(CopperLayer::Bottom));
    assert_eq!(
        refused.err().map(|e| e.to_string()),
        Some(format!("Net class A-row does not allow {name} on Bottom"))
    );
    let edited = |layers| {
        Operation::Rules(RulesCommand::EditNetClass {
            class: NetClass::from_spec(class, row(layers)),
        })
    };
    apply(&mut engine, edited(None))?;
    apply(&mut engine, route(CopperLayer::Bottom))?;
    assert!(layout::via_class::findings(engine.project()).is_empty());
    apply(&mut engine, edited(Some(vec![ClassLayer::Top])))?;
    let found = layout::via_class::findings(engine.project());
    assert_eq!(
        found.iter().map(|f| f.message.clone()).collect::<Vec<_>>(),
        [format!(
            "Track on {name}: net class A-row does not allow Bottom; allowed layers: Top"
        )]
    );
    // A list without a layer, or with one twice, is no list.
    for bad in [vec![], vec![ClassLayer::Top, ClassLayer::Top]] {
        assert!(apply(&mut engine, edited(Some(bad))).is_err());
    }
    Ok(())
}

/// Red when a stackup edit rewrites a class's layers, or moves or drops a
/// layer it names without a word.
#[test]
fn a_class_that_names_a_moved_or_lost_layer_keeps_it_and_is_told() -> Result<()> {
    use crate::layout::restack::{LayerMove, StackupEdit};
    let mut engine = Engine::demo()?;
    let four = crate::model::Stackup::preset(4)?;
    apply(
        &mut engine,
        Operation::Layout(LayoutCommand::EditStackup(StackupEdit {
            stackup: four.clone(),
            moves: Vec::new(),
            removed: Vec::new(),
        })),
    )?;
    let net = engine.project().nets.first().map(|n| n.id);
    let net = net.ok_or_else(|| Error::NotFound("a net".into()))?;
    let named = Some(vec![ClassLayer::Top, ClassLayer::Inner(1)]);
    let spec = NetClassSpec {
        name: "A-row".into(),
        layers: named.clone(),
        ..Default::default()
    };
    let class = add_class(&mut engine, spec)?;
    assign(&mut engine, vec![net], Some(class))?;
    let told = |engine: &Engine| -> Vec<String> {
        layout::via_class::findings(engine.project())
            .into_iter()
            .map(|f| f.message)
            .collect()
    };
    let now = |engine: &Engine| engine.project().rules.class(class).cloned();
    let layers = |engine: &Engine| now(engine).and_then(|c| c.layers);
    assert!(told(&engine).is_empty());
    let (one, two) = (CopperLayer::Inner(1), CopperLayer::Inner(2));
    let swap = StackupEdit {
        stackup: four,
        moves: vec![
            LayerMove { from: one, to: two },
            LayerMove { from: two, to: one },
        ],
        removed: Vec::new(),
    };
    apply(
        &mut engine,
        Operation::Layout(LayoutCommand::EditStackup(swap)),
    )?;
    assert_eq!(layers(&engine), named);
    assert_eq!(
        told(&engine),
        ["Net class A-row names Inner 1, which the stackup moved"]
    );
    // Another edit of the class does not settle it; confirming it does.
    let moved = now(&engine).ok_or_else(|| Error::NotFound("the class".into()))?;
    let edit = |class| Operation::Rules(RulesCommand::EditNetClass { class });
    apply(
        &mut engine,
        edit(NetClass {
            track_width_nm: Some(nm(0.3)),
            ..moved.clone()
        }),
    )?;
    assert_eq!(told(&engine).len(), 1);
    apply(
        &mut engine,
        edit(NetClass {
            moved_layers: Vec::new(),
            ..moved.clone()
        }),
    )?;
    assert!(told(&engine).is_empty());
    // An edit cannot say that a layer moved.
    apply(&mut engine, edit(moved))?;
    assert!(told(&engine).is_empty());
    let two_layers = crate::model::Stackup::preset(2)?;
    apply(
        &mut engine,
        Operation::Layout(LayoutCommand::EditStackup(StackupEdit {
            stackup: two_layers,
            moves: Vec::new(),
            removed: Vec::new(),
        })),
    )?;
    assert_eq!(layers(&engine), named);
    assert_eq!(
        told(&engine),
        ["Net class A-row names Inner 1, which the board does not have"]
    );
    Ok(())
}

/// Slice A3 acceptance: a differential pair held to Top with zero vias is
/// flagged by `layout::checks`, `project.issues`, and `fabrication.preflight`
/// when drawn through a via onto Bottom by hand, and emits zero findings when
/// `layers` and `vias` are unset.
#[test]
fn a3_diff_pair_held_to_top_is_flagged_when_drawn_through_a_via_by_hand() -> Result<()> {
    use crate::diagnostics::{FindingCode, ObjectRef, Severity};
    use crate::issues::{IssueScope, style};
    use crate::rules::signal::DiffPairSpec;

    let mut engine = Engine::demo()?;
    assert!(
        engine.project().nets.len() >= 2,
        "demo fixture needs at least two nets for a differential pair"
    );
    let pos = engine.project().nets[0].id;
    let neg = engine.project().nets[1].id;
    let pos_name = engine.project().net_name(pos).to_owned();

    // Declare the differential pair and an initially unrestricted net class.
    apply(
        &mut engine,
        Operation::Rules(RulesCommand::AddDiffPair {
            pair: DiffPairSpec {
                name: "USB_D".into(),
                positive: pos,
                negative: neg,
                target: None,
            },
        }),
    )?;
    let usb_spec = |layers, vias| NetClassSpec {
        name: "USB".into(),
        layers,
        vias,
        ..Default::default()
    };
    let class = add_class(&mut engine, usb_spec(None, None))?;
    assign(&mut engine, vec![pos, neg], Some(class))?;

    // Draw one half of the pair by hand through a via from Top to Bottom while
    // `layers` and `vias` are unset.
    let [w, h] = engine.project().board_size_mm();
    let via_pos = [w - 4.0, h - 2.0];
    let Outcome::ViaAdded { via: via_id } = apply(
        &mut engine,
        Operation::Layout(LayoutCommand::RouteLayerChange {
            request: layout::LayerChangeRequest {
                request: RouteRequest {
                    net: pos,
                    start: [w - 7.0, h - 2.0],
                    end: via_pos,
                    width: 0.25,
                    layer: CopperLayer::Top,
                },
                via: layout::ViaRequest::fixture(pos, via_pos),
                to_layer: CopperLayer::Bottom,
                end: [w - 1.5, h - 2.0],
            },
        }),
    )?
    else {
        return Err(Error::Invalid("expected ViaAdded".into()));
    };
    let bottom_track_id = engine
        .project()
        .tracks
        .iter()
        .find(|t| t.net == pos && t.layer == CopperLayer::Bottom)
        .map(|t| t.id)
        .ok_or_else(|| Error::NotFound("bottom track".into()))?;

    // When `layers` and `vias` are unset (`None`), ZERO findings are emitted.
    assert!(
        layout::checks(engine.project(), &Default::default())
            .iter()
            .all(|f| f.code != FindingCode::BoardViaClass),
        "unset layers/vias must emit no board.via_class findings"
    );

    // Hold the pair's net class to Top with at most 0 vias.
    apply(
        &mut engine,
        Operation::Rules(RulesCommand::EditNetClass {
            class: NetClass::from_spec(
                class,
                usb_spec(
                    Some(vec![ClassLayer::Top]),
                    Some(ClassVias {
                        spans: None,
                        max: Some(0),
                    }),
                ),
            ),
        }),
    )?;

    // Interactive layer-change / Bottom track / via edits are now refused.
    assert!(
        layout::via_class::check_change(engine.project(), neg, CopperLayer::Bottom, true).is_err()
    );

    // `layout::checks` flags BOTH the forbidden Bottom track and the via-limit violation.
    let board_findings: Vec<_> = layout::checks(engine.project(), &Default::default())
        .into_iter()
        .filter(|f| f.code == FindingCode::BoardViaClass)
        .collect();
    assert_eq!(board_findings.len(), 2, "{board_findings:?}");

    // `Engine::query(Query::Issues)` surfaces both as Error rows with crisp wording.
    let QueryResult::Issues(report) = engine.query(Query::Issues {
        scope: IssueScope::All,
    })?
    else {
        return Err(Error::Invalid("expected IssueReport".into()));
    };
    let rows: Vec<_> = report
        .rows
        .iter()
        .filter(|r| r.group.code == FindingCode::BoardViaClass.as_str())
        .collect();
    assert_eq!(rows.len(), 2, "{rows:?}");

    let via_row = rows
        .iter()
        .find(|r| r.finding.objects.contains(&ObjectRef::Via { id: via_id }))
        .ok_or_else(|| Error::NotFound("via-limit issue row".into()))?;
    assert_eq!(via_row.severity, Severity::Error);
    assert_eq!(
        via_row.group.title,
        "Vias or tracks the net class does not allow"
    );
    assert_eq!(
        via_row.title,
        format!("Via on {pos_name}: net class USB allows no vias")
    );
    assert_eq!(
        via_row.detail.cause.as_deref(),
        Some(
            format!("Via on {pos_name}: net class USB allows no vias; {pos_name} has 1 via")
                .as_str()
        )
    );
    assert!(
        via_row.detail.fix.is_some(),
        "via issue row should include offline help fix"
    );
    assert!(
        via_row
            .finding
            .objects
            .contains(&ObjectRef::Net { id: pos })
    );
    assert!(style::check(&via_row.title).is_empty(), "{}", via_row.title);
    assert!(
        style::naming(&via_row.finding.message).is_empty(),
        "{}",
        via_row.finding.message
    );

    let track_row = rows
        .iter()
        .find(|r| {
            r.finding.objects.contains(&ObjectRef::Track {
                id: bottom_track_id,
            })
        })
        .ok_or_else(|| Error::NotFound("forbidden-layer track issue row".into()))?;
    assert_eq!(track_row.severity, Severity::Error);
    assert_eq!(
        track_row.title,
        format!("Track on {pos_name}: net class USB does not allow Bottom")
    );
    assert_eq!(
        track_row.detail.cause.as_deref(),
        Some(
            format!(
                "Track on {pos_name}: net class USB does not allow Bottom; allowed layers: Top"
            )
            .as_str()
        )
    );
    assert!(
        track_row.detail.fix.is_some(),
        "track issue row should include offline help fix"
    );
    assert!(
        track_row
            .finding
            .objects
            .contains(&ObjectRef::Net { id: pos })
    );
    assert!(
        style::check(&track_row.title).is_empty(),
        "{}",
        track_row.title
    );
    assert!(
        style::naming(&track_row.finding.message).is_empty(),
        "{}",
        track_row.finding.message
    );

    // `fabrication.preflight` blocks on both Error-severity `board.via_class` findings.
    let QueryResult::Preflight(preflight) = engine.query(Query::Preflight { profile: None })?
    else {
        return Err(Error::Invalid("expected PreflightReport".into()));
    };
    let blocking: Vec<_> = preflight
        .items
        .iter()
        .filter(|item| item.code == FindingCode::BoardViaClass.as_str())
        .collect();
    assert_eq!(blocking.len(), 2, "{blocking:?}");
    assert!(blocking.iter().all(|item| item.severity == Severity::Error));
    assert!(!preflight.ready(), "preflight must be blocked by A3 errors");
    Ok(())
}

/// Slice A3 acceptance: `ClassVias.spans: Some(vec![])` forbids through vias
/// even when `max` is unset, while `spans: Some(vec![ClassSpan::Through]), max: None`
/// emits no findings.
#[test]
fn a3_forbidden_via_span_flags_through_via_as_error() -> Result<()> {
    use crate::diagnostics::{FindingCode, ObjectRef, Severity};
    use crate::issues::{IssueScope, style};

    let mut engine = Engine::demo()?;
    let net = engine.project().nets[0].id;
    let name = engine.project().net_name(net).to_owned();
    let class = add_class(
        &mut engine,
        NetClassSpec {
            name: "NoThrough".into(),
            ..Default::default()
        },
    )?;
    assign(&mut engine, vec![net], Some(class))?;

    let [w, h] = engine.project().board_size_mm();
    let Outcome::ViaAdded { via: via_id } = apply(
        &mut engine,
        Operation::Layout(LayoutCommand::AddVia {
            via: layout::ViaRequest::fixture(net, [w - 2.0, h - 2.0]),
        }),
    )?
    else {
        return Err(Error::Invalid("expected ViaAdded".into()));
    };

    // Allowing through vias with no max emits ZERO findings.
    apply(
        &mut engine,
        Operation::Rules(RulesCommand::EditNetClass {
            class: NetClass::from_spec(
                class,
                NetClassSpec {
                    name: "NoThrough".into(),
                    vias: Some(ClassVias {
                        spans: Some(vec![ClassSpan::Through]),
                        max: None,
                    }),
                    ..Default::default()
                },
            ),
        }),
    )?;
    assert!(layout::via_class::findings(engine.project()).is_empty());

    // Forbidding through vias (`spans: Some(vec![])`) flags the existing via as Error.
    apply(
        &mut engine,
        Operation::Rules(RulesCommand::EditNetClass {
            class: NetClass::from_spec(
                class,
                NetClassSpec {
                    name: "NoThrough".into(),
                    vias: Some(ClassVias {
                        spans: Some(vec![]),
                        max: None,
                    }),
                    ..Default::default()
                },
            ),
        }),
    )?;
    assert!(
        layout::via_class::check_change(engine.project(), net, CopperLayer::Bottom, true).is_err()
    );
    let refused = apply(
        &mut engine,
        Operation::Layout(LayoutCommand::AddVia {
            via: layout::ViaRequest::fixture(net, [w - 5.0, h - 2.0]),
        }),
    );
    assert_eq!(
        refused.err().map(|e| e.to_string()),
        Some(format!(
            "Net class NoThrough does not allow through vias on {name}"
        ))
    );

    let QueryResult::Issues(report) = engine.query(Query::Issues {
        scope: IssueScope::All,
    })?
    else {
        return Err(Error::Invalid("expected IssueReport".into()));
    };
    let rows: Vec<_> = report
        .rows
        .iter()
        .filter(|r| r.group.code == FindingCode::BoardViaClass.as_str())
        .collect();
    assert_eq!(rows.len(), 1, "{rows:?}");
    let row = rows[0];
    assert_eq!(row.severity, Severity::Error);
    assert_eq!(
        row.title,
        format!("Via on {name}: net class NoThrough does not allow through vias")
    );
    assert_eq!(
        row.detail.cause.as_deref(),
        Some(
            format!(
                "Via on {name}: net class NoThrough does not allow through vias; allowed spans: none"
            )
            .as_str()
        )
    );
    assert!(row.finding.objects.contains(&ObjectRef::Via { id: via_id }));
    assert!(row.finding.objects.contains(&ObjectRef::Net { id: net }));
    assert!(style::check(&row.title).is_empty(), "{}", row.title);
    assert!(
        style::naming(&row.finding.message).is_empty(),
        "{}",
        row.finding.message
    );
    Ok(())
}
