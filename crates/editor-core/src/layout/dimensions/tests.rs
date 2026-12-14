//! Part dimensions without a sketch evaluator: the wire form and bounds of
//! the contract, the reference findings and their no-waiver rule, the
//! refusals that need no solve, and the held refusal's words. The parts
//! solve's tests live in `sparksmith_solidcraft::board::parts`.
use super::*;
use crate::fabrication::FabricationCommand;
use crate::ids::PadId;
use crate::library::footprint_source::{DimKind, Expr, SketchCurveId, SketchRef};
use crate::model::dimension::{
    AnchorName, BodyName, BoxSide, FaceName, ModelFaceRef, PadPoint, ReferenceStatus,
};
use crate::{Engine, Operation};

type Fallible<T> = std::result::Result<T, Box<dyn std::error::Error>>;

fn to_right(part: Id) -> PartDimension {
    PartDimension {
        id: 900,
        kind: PartRelation::Dim(DimKind::Distance),
        refs: vec![
            BoardRef::Part(FeatureRef::Origin {
                target: ConstraintTarget::Placement(part),
            }),
            BoardRef::Board(SketchRef::Curve(SketchCurveId("l2".into()))),
        ],
        value: Some(DimValue::Fixed(4.0)),
        reference: false,
    }
}

fn with(dimensions: Vec<PartDimension>) -> Project {
    let mut project = Project {
        next_id: 1000,
        ..Project::default()
    };
    *project.part_dimensions = dimensions;
    project
}

/// The wire form agents and files use: externally tagged relations and
/// references, a tagged feature, the value omitted for a constraint.
#[test]
fn a_part_dimension_has_a_stable_wire_form() -> Fallible<()> {
    let json = serde_json::to_value(to_right(5))?;
    assert_eq!(
        json,
        serde_json::json!({
            "id": 900,
            "kind": {"dim": "distance"},
            "refs": [
                {"part": {"feature": "origin", "target": {"kind": "placement", "id": 5}}},
                {"board": {"curve": "l2"}}
            ],
            "value": {"fixed": 4.0}
        })
    );
    let back: PartDimension = serde_json::from_value(json)?;
    assert_eq!(back, to_right(5));
    let pad = BoardRef::Part(FeatureRef::Pad {
        placement: 5,
        pad: PadId(2),
        at: PadPoint::Side(BoxSide::Left),
    });
    assert_eq!(
        serde_json::to_value(&pad)?,
        serde_json::json!({"part": {"feature": "pad", "placement": 5, "pad": 2, "at": {"side": "left"}}})
    );
    let expr = DimValue::Expr(Expr("width / 4".into()));
    assert_eq!(
        serde_json::to_value(&expr)?,
        serde_json::json!({"expr": "width / 4"})
    );
    assert_eq!(
        serde_json::to_value(ReferenceStatus::Inexact)?,
        serde_json::json!("inexact")
    );
    Ok(())
}

/// Structural bounds refuse malformed dimensions; a dangling reference is
/// not malformed (it is a check finding).
#[test]
fn validate_bounds_part_dimensions() {
    assert!(validate(&with(vec![to_right(5)])).is_ok());
    let mut four = to_right(5);
    four.refs = vec![four.refs[0].clone(); 4];
    let mut none = to_right(5);
    none.refs.clear();
    let mut nan = to_right(5);
    nan.value = Some(DimValue::Fixed(f64::NAN));
    let mut along = to_right(5);
    along.kind = PartRelation::PointAlong {
        at_ppm: crate::model::dimension::POINT_ALONG_PPM_SCALE + 1,
    };
    let mut blank = to_right(5);
    blank.refs[0] = BoardRef::Part(FeatureRef::Anchor {
        placement: 5,
        name: AnchorName(" ".into()),
    });
    let mut pick = to_right(5);
    pick.refs[0] = BoardRef::Part(FeatureRef::Face {
        placement: 5,
        face: ModelFaceRef {
            body: BodyName(" ".into()),
            face: FaceName("F3:side:l2".into()),
            pick: [crate::units::Nm::ZERO; 3],
        },
    });
    let mut empty_expr = to_right(5);
    empty_expr.value = Some(DimValue::Expr(Expr(String::new())));
    for bad in [four, none, nan, along, blank, pick, empty_expr] {
        assert!(validate(&with(vec![bad.clone()])).is_err(), "{bad:?}");
    }
    assert!(validate(&with(vec![to_right(5), to_right(6)])).is_err());
}

/// A lost or inexact reference cannot be waived for fabrication output.
#[test]
fn reference_findings_cannot_be_waived() -> Fallible<()> {
    for code in [REFERENCE_LOST, REFERENCE_INEXACT] {
        let mut engine = Engine::demo()?;
        let rev = engine.revision();
        let refused = engine.apply(
            rev,
            Operation::Fabrication(FabricationCommand::Waive {
                keys: vec![format!("{code} []")],
                reason: "checked".into(),
                profile: None,
            }),
        );
        assert!(refused.is_err(), "{code}");
        assert_eq!(engine.revision(), rev);
    }
    Ok(())
}

/// A dimension naming a pad the part no longer has reports
/// `board.reference_lost` (the part keeps its pose) and blocks
/// fabrication output.
#[test]
fn a_lost_pad_reference_is_reported_and_blocks_preflight() -> Fallible<()> {
    let engine = Engine::demo()?;
    let mut project = engine.project().clone();
    let part = project.placements.first().ok_or("no part")?.instance;
    let before = project.placements.first().cloned();
    let mut lost = to_right(part);
    lost.refs[0] = BoardRef::Part(FeatureRef::Pad {
        placement: part,
        pad: PadId(9999),
        at: PadPoint::Centre,
    });
    lost.id = project.allocate()?;
    project.part_dimensions.push(lost);
    let findings = checks(&project);
    assert_eq!(
        findings.iter().filter(|f| f.code == REFERENCE_LOST).count(),
        1,
        "{findings:#?}"
    );
    assert_eq!(project.placements.first().cloned(), before);
    let report = crate::fabrication::preflight::report(
        &project,
        &engine.document().drafts,
        None,
        &Default::default(),
    )?;
    assert!(
        report
            .items
            .iter()
            .any(|i| i.code == REFERENCE_LOST && i.blocks())
    );
    Ok(())
}

/// A dimension must name live objects and at least one part, a driving
/// dimension needs a value and a constraint takes none; each refusal
/// leaves the document unchanged. A valid dimension needs the host's
/// sketch evaluator to solve its part, so without one it is refused too.
#[test]
fn bad_dimensions_and_a_missing_evaluator_are_refused() -> Fallible<()> {
    let mut engine = Engine::demo()?;
    let part = engine
        .project()
        .placements
        .first()
        .ok_or("no part")?
        .instance;
    let rev = engine.revision();
    let before = engine.to_file();
    let spec = |d: PartDimension| PartDimensionSpec {
        kind: d.kind,
        refs: d.refs,
        value: d.value,
        reference: d.reference,
    };
    let mut gone = to_right(Id::MAX);
    gone.refs[0] = BoardRef::Part(FeatureRef::Origin {
        target: ConstraintTarget::Placement(Id::MAX),
    });
    let mut fill = to_right(part);
    fill.refs[0] = BoardRef::Part(FeatureRef::Origin {
        target: ConstraintTarget::Fill(part),
    });
    let mut board_only = to_right(part);
    board_only.refs.remove(0);
    let mut no_value = to_right(part);
    no_value.value = None;
    let mut valued = to_right(part);
    valued.kind = PartRelation::Geom(crate::library::footprint_source::GeomConstraint::Coincident);
    let mut assembly_link = to_right(part);
    assembly_link.refs[1] = BoardRef::FollowedFace {
        link: crate::model::AssemblyLinkId(1),
        id: crate::model::dimension::FollowedFaceId(1),
    };
    let mut pad = to_right(part);
    pad.refs[0] = BoardRef::Part(FeatureRef::Pad {
        placement: part,
        pad: PadId(9999),
        at: PadPoint::Centre,
    });
    for bad in [
        gone,
        fill,
        board_only,
        no_value,
        valued,
        assembly_link,
        pad,
        to_right(part),
    ] {
        let refused = engine.apply(
            rev,
            Operation::Dimension(DimensionCommand::Add {
                dimension: spec(bad.clone()),
            }),
        );
        assert!(refused.is_err(), "{bad:?}");
        assert_eq!(engine.revision(), rev);
        assert_eq!(engine.to_file(), before);
    }
    // Editing or deleting a dimension that does not exist is refused.
    for missing in [
        DimensionCommand::Edit {
            dimension: to_right(part),
        },
        DimensionCommand::Delete { id: 900 },
    ] {
        assert!(engine.apply(rev, Operation::Dimension(missing)).is_err());
        assert_eq!(engine.to_file(), before);
    }
    Ok(())
}

/// Lost references stop driving: a part whose only dimension lost its
/// pad is not in any solve, so unrelated edits need no evaluator and the
/// part keeps its pose.
#[test]
fn a_lost_reference_stops_driving() -> Fallible<()> {
    let engine = Engine::demo()?;
    let mut project = engine.project().clone();
    let part = project.placements.first().ok_or("no part")?.instance;
    let mut lost = to_right(part);
    lost.refs[0] = BoardRef::Part(FeatureRef::Pad {
        placement: part,
        pad: PadId(9999),
        at: PadPoint::Centre,
    });
    *project.part_dimensions = vec![lost];
    let before = project.clone();
    project.board_size = crate::units::PointNm::from_mm_f64_rounded([80.0, 40.0])?;
    follow(&before, &mut project, None)?;
    assert_eq!(project.placements, before.placements);
    Ok(())
}

/// The held refusal reads as a sentence about the part and where its
/// dimensions hold it, in one message line however long the names: where
/// it is held goes first, never the way out.
#[test]
fn the_held_refusal_fits_one_line_and_keeps_the_way_out() {
    let way_out = |verb: &str| format!("; edit or delete one to {verb} it");
    assert_eq!(
        held_message("J1", Some("2 mm from the right edge"), "move"),
        "J1 is held 2 mm from the right edge; edit or delete its dimensions to move it"
    );
    assert_eq!(
        held_message("J1", None, "turn"),
        format!("J1 is held by its dimensions{}", way_out("turn"))
    );
    assert_eq!(edge_words("USB edge"), "the USB edge");
    assert_eq!(edge_words("right"), "the right edge");
    // Two distances to named edges do not fit with a long name: where it
    // is held goes, the name and the way out stay.
    let at = "12.25 mm from the bottom edge and 3.5 mm from the left edge";
    let long = held_message("CONN12", Some(at), "move");
    assert_eq!(
        long,
        format!("CONN12 is held by its dimensions{}", way_out("move"))
    );
    let longer = held_message(
        "CONNECTOR_LONG_NAME_7_WITH_MORE_WORDS_IN_IT",
        Some(at),
        "move",
    );
    assert!(longer.ends_with(&way_out("move")), "{longer}");
    for text in [
        long,
        longer,
        held_message("J1", Some("on the left edge"), "turn"),
    ] {
        assert!(text.chars().count() <= crate::issues::MAX_TITLE, "{text}");
        assert!(crate::issues::style::check(&text).is_empty(), "{text}");
    }
}

/// Demo run 2, finding 4: a 3D model reference reads in a designer's
/// words from where it lies on the part, never by its persistent name.
#[test]
fn model_references_read_as_sides_of_the_part() -> Fallible<()> {
    use crate::model::dimension::{End, ModelEdgeName, ModelEdgeRef};
    let engine = Engine::demo()?;
    let project = engine.project();
    let placement = project.placements.first().ok_or("a placed part")?;
    let part = placement.instance;
    let instance = project.instance(part).ok_or("its instance")?;
    let designator = instance.designator.clone();
    let physical = crate::instances::resolve(&project.library, instance)?
        .physical
        .ok_or("a package")?;
    let package = &physical.package.definition;
    let frame = package.placement.transform();
    let [l, w, h] = package.envelope();
    assert!(
        l >= 1.5 * w,
        "the demo part is long in x: {:?}",
        package.envelope()
    );
    // The envelope's centre and top in the part frame.
    let c = frame.apply([0.0, 0.0, h / 2.0]);
    // The model point a part-frame point comes from: the rigid frame
    // undone.
    let back = |p: [f64; 3]| -> [f64; 3] {
        let d: [f64; 3] = std::array::from_fn(|k| p[k] - frame.translation[k]);
        std::array::from_fn(|j| (0..3).map(|i| frame.rotation[i][j] * d[i]).sum())
    };
    let pt2 = |p: [f64; 2]| {
        crate::units::PointNm::from_mm_f64_rounded(p).unwrap_or(crate::units::PointNm::ORIGIN)
    };
    let pt3 = |p: [f64; 3]| {
        p.map(|v| crate::units::Nm::from_mm_f64_rounded(v).unwrap_or(crate::units::Nm::ZERO))
    };
    let face = |pick: [f64; 3]| FeatureRef::Face {
        placement: part,
        face: ModelFaceRef {
            body: BodyName("body".into()),
            face: FaceName("F1:+x".into()),
            pick: pt3(pick),
        },
    };
    let edge = |pick: [f64; 3]| ModelEdgeRef {
        body: BodyName("body".into()),
        edge: ModelEdgeName("F1:-y|F1:+z".into()),
        pick: pt3(pick),
    };
    let (x1, y0) = (c[0] + l / 2.0, c[1] - w / 2.0);
    // The +x end, square to the board: a line along y.
    let end = FeatureGeometry::Line {
        a: pt2([x1, c[1] - w / 2.0]),
        b: pt2([x1, c[1] + w / 2.0]),
    };
    let words = model_feature_words_with(project, &face(back([x1, c[1], c[2]])), Some(&end), true);
    assert_eq!(words, format!("{designator} · right end face"));
    // The front side's top edge: a line along x at −y, up high.
    let front = FeatureGeometry::Line {
        a: pt2([c[0] - l / 2.0, y0]),
        b: pt2([c[0] + l / 2.0, y0]),
    };
    let top = back([c[0], y0, c[2] + h / 2.0]);
    let edge_ref = FeatureRef::Edge {
        placement: part,
        edge: edge(top),
    };
    let words = model_feature_words_with(project, &edge_ref, Some(&front), true);
    assert_eq!(words, format!("{designator} · top-front edge"));
    let vertex = FeatureRef::Vertex {
        placement: part,
        edge: edge(top),
        end: End::Start,
    };
    let words = model_feature_words_with(project, &vertex, Some(&front), true);
    assert_eq!(words, format!("{designator} · start of the top-front edge"));
    // A vertical edge at the front-left corner traces a point.
    let corner = FeatureGeometry::Point {
        at: pt2([c[0] - l / 2.0, y0]),
    };
    let upright = FeatureRef::Edge {
        placement: part,
        edge: edge(back([c[0] - l / 2.0, y0, c[2]])),
    };
    let words = model_feature_words_with(project, &upright, Some(&corner), true);
    assert_eq!(words, format!("{designator} · front-left edge"));
    Ok(())
}

/// A part's plane via, carried and shoved clear, is still a stub in the
/// graph without pours, with an elbow more: no connection is lost. A via
/// that is gone, or no longer joined to its pads, is a lost one.
#[test]
fn a_board_edit_may_lay_a_plane_vias_stub_anew_but_not_lose_the_via() -> Fallible<()> {
    use crate::layout::router::reroute::Rerouted;
    use crate::layout::tests::SHARED;
    use crate::layout::{LayoutCommand, RouteRequest, ViaRequest, apply};
    use crate::model::CopperLayer::Top;
    let mut before = crate::layout::tests::fixture()?;
    let route = |p: &mut Project, start, end| {
        apply(
            p,
            LayoutCommand::Route {
                request: RouteRequest {
                    net: SHARED,
                    start,
                    end,
                    width: 0.3,
                    layer: Top,
                },
            },
        )
    };
    let pad = [11.2, 10.0];
    route(&mut before, pad, [11.2, 14.0])?;
    apply(
        &mut before,
        LayoutCommand::AddVia {
            via: ViaRequest::fixture(SHARED, [11.2, 14.0]),
        },
    )?;
    let check = |p: &Project| protect_connections(&before, p, &Rerouted::default());
    check(&before)?;

    let mut shoved = before.clone();
    for t in shoved.tracks.iter_mut() {
        t.end = crate::units::PointNm::from_mm_f64_rounded([11.2, 13.0])?;
    }
    for v in shoved.vias.iter_mut() {
        v.position = crate::units::PointNm::from_mm_f64_rounded([11.7, 13.5])?;
    }
    route(&mut shoved, [11.2, 13.0], [11.7, 13.5])?;
    check(&shoved)?;

    let mut without = before.clone();
    without.vias.clear();
    without.tracks.clear();
    let mut apart = before.clone();
    for v in apart.vias.iter_mut() {
        v.position = crate::units::PointNm::from_mm_f64_rounded([11.2, 18.0])?;
    }
    for lost in [without, apart] {
        let error = check(&lost).err().ok_or("accepted")?.to_string();
        assert!(error.contains(lost.net_name(SHARED)), "{error}");
    }
    Ok(())
}

/// Package datum references serialize cleanly (with an optional datum name
/// falling back to the placement anchor) and resolve to their 2D part-frame
/// geometry (`opening` volume -> mating line, `frame` / omitted -> origin,
/// missing datum -> `board.reference_lost`).
#[test]
fn package_datum_feature_refs_round_trip_and_resolve_geometry() -> Fallible<()> {
    use crate::library::datum::{
        DatumFrame, DatumName, DatumProfile, PackageDatum, PackageDatumGeometry, PackageDatumOrigin,
    };
    use crate::library::package_model::{PackageEdit, edit_package};
    use crate::units::Nm;

    let named = BoardRef::Part(FeatureRef::Datum {
        placement: 5,
        name: Some(DatumName("opening".into())),
    });
    let named_json = serde_json::to_value(&named)?;
    assert_eq!(
        named_json,
        serde_json::json!({"part": {"feature": "datum", "placement": 5, "name": "opening"}})
    );
    assert_eq!(serde_json::from_value::<BoardRef>(named_json)?, named);

    let fallback = BoardRef::Part(FeatureRef::Datum {
        placement: 5,
        name: None,
    });
    let fallback_json = serde_json::to_value(&fallback)?;
    assert_eq!(
        fallback_json,
        serde_json::json!({"part": {"feature": "datum", "placement": 5}})
    );
    assert_eq!(serde_json::from_value::<BoardRef>(fallback_json)?, fallback);

    // Invalid datum name fails structural validation.
    let mut bad = to_right(5);
    bad.refs[0] = BoardRef::Part(FeatureRef::Datum {
        placement: 5,
        name: Some(DatumName("Bad Name!".into())),
    });
    assert!(validate(&with(vec![bad])).is_err());

    // Add an opening volume datum (vertical mating plane facing -Y, 8 mm wide)
    // and an axis datum to the demo package, then verify `features::geometry`.
    let engine = Engine::demo()?;
    let mut project = engine.project().clone();
    let part = project.placements.first().ok_or("no part")?.instance;
    let instance = project.instance(part).ok_or("instance")?;
    let pkg_ref = crate::instances::resolve(&project.library, instance)?
        .physical
        .ok_or("physical")?
        .package;
    let pkg_id = pkg_ref.id;
    let pkg_rev = pkg_ref.revision;
    let opening = PackageDatum {
        name: DatumName("opening".into()),
        geometry: PackageDatumGeometry::Volume {
            frame: DatumFrame {
                origin_nm: [Nm::ZERO, Nm::new(-3_000_000)?, Nm::new(2_000_000)?],
                x: [1.0, 0.0, 0.0],
                y: [0.0, 0.0, 1.0],
            },
            profile: DatumProfile::Rect {
                size_nm: [Nm::new(8_000_000)?, Nm::new(2_500_000)?],
                corner_radius_nm: Nm::new(1_250_000)?,
            },
            height_nm: Nm::new(2_000_000)?,
        },
        clearance_nm: Some(Nm::new(300_000)?),
        external: true,
        origin: PackageDatumOrigin::Authored,
    };
    let axis = PackageDatum {
        name: DatumName("axis_led".into()),
        geometry: PackageDatumGeometry::Axis {
            point_nm: [Nm::new(1_500_000)?, Nm::new(-500_000)?, Nm::ZERO],
            direction: [0.0, 0.0, 1.0],
            diameter_nm: Some(Nm::new(2_000_000)?),
        },
        clearance_nm: None,
        external: true,
        origin: PackageDatumOrigin::Authored,
    };
    let entry = project
        .library
        .packages
        .iter_mut()
        .find(|p| p.id == pkg_id && p.revision == pkg_rev)
        .ok_or("package entry")?;
    entry.definition = edit_package(
        &entry.definition,
        &[PackageEdit::AddDatum(opening), PackageEdit::AddDatum(axis)],
    )?;
    let to_part = entry.definition.placement.transform();

    // `frame` and `None` both fall back to the placement anchor at [0, 0].
    for name in [None, Some(DatumName("frame".into()))] {
        assert_eq!(
            features::geometry(
                &project,
                &FeatureRef::Datum {
                    placement: part,
                    name,
                }
            )?,
            FeatureGeometry::Point {
                at: crate::units::PointNm::ORIGIN,
            }
        );
    }

    // `opening` projects to a horizontal 8 mm line centred at the mating plane origin.
    let opening_geom = features::geometry(
        &project,
        &FeatureRef::Datum {
            placement: part,
            name: Some(DatumName("opening".into())),
        },
    )?;
    let expected_origin = to_part.apply([0.0, -3.0, 2.0]);
    match opening_geom {
        FeatureGeometry::Line { a, b } => {
            let (a, b) = (a.to_mm_f64(), b.to_mm_f64());
            let mid = [(a[0] + b[0]) / 2.0, (a[1] + b[1]) / 2.0];
            let len = (b[0] - a[0]).hypot(b[1] - a[1]);
            assert!(
                (mid[0] - expected_origin[0]).abs() < 1e-9,
                "{opening_geom:?}"
            );
            assert!(
                (mid[1] - expected_origin[1]).abs() < 1e-9,
                "{opening_geom:?}"
            );
            assert!((len - 8.0).abs() < 1e-9, "{opening_geom:?}");
        }
        other => return Err(format!("expected mating line, got {other:?}").into()),
    }

    // `axis_led` projects to its axis centre point.
    let axis_geom = features::geometry(
        &project,
        &FeatureRef::Datum {
            placement: part,
            name: Some(DatumName("axis_led".into())),
        },
    )?;
    let expected_axis = to_part.apply([1.5, -0.5, 0.0]);
    match axis_geom {
        FeatureGeometry::Point { at } => {
            let at = at.to_mm_f64();
            assert!((at[0] - expected_axis[0]).abs() < 1e-9, "{axis_geom:?}");
            assert!((at[1] - expected_axis[1]).abs() < 1e-9, "{axis_geom:?}");
        }
        other => return Err(format!("expected axis point, got {other:?}").into()),
    }

    // A missing package datum reports `board.reference_lost`.
    let mut missing = to_right(part);
    missing.refs[0] = BoardRef::Part(FeatureRef::Datum {
        placement: part,
        name: Some(DatumName("nonexistent".into())),
    });
    missing.id = project.allocate()?;
    project.part_dimensions.push(missing);
    let findings = checks(&project);
    assert!(
        findings
            .iter()
            .any(|f| f.code == REFERENCE_LOST && f.message.contains("datum ‘nonexistent’")),
        "{findings:#?}"
    );
    Ok(())
}
