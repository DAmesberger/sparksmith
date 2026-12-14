//! Pair routing and length tuning driven through the Layout canvas, as
//! the app does: a click on a pad of a differential pair starts both
//! halves, each click is one coupled step at the pair gap, Backspace
//! unwinds a step (giving back the tracks it extended), a layer change
//! places a via pair, a click on a pad of the pair fans in and finishes,
//! P routes a single net instead, and the Tune tool meanders a segment
//! to its pair partner's length.
use super::route_tests::{Canvas, TestResult, close, edits, screen};
use super::*;
use sparksmith_core::layout::length;
use sparksmith_core::rules::signal::{DiffPairSpec, SignalRules};
use sparksmith_core::rules::{NetClassSpec, RulesCommand};
use sparksmith_core::{InstanceCommand, Outcome, Stackup, UnitId, schematic::SchematicCommand};

struct Usb {
    engine: Engine,
    nets: [Id; 2],
    /// `[positive, negative]` pad centres of R3 and R4.
    start: [Point; 2],
    end: [Point; 2],
}

fn pad(engine: &Engine, instance: Id, terminal: u32) -> Result<Point, Box<dyn std::error::Error>> {
    layout::pads(engine.project())
        .into_iter()
        .find(|p| p.terminal.instance == instance && p.terminal.terminal.0 == terminal)
        .map(|p| p.position)
        .ok_or_else(|| "pad".into())
}

fn apply(engine: &mut Engine, operation: Operation) -> Result<Outcome, Box<dyn std::error::Error>> {
    Ok(engine.apply(engine.revision(), operation)?)
}

/// The demo with R3 and R4 joined pin for pin as USB_D+ and USB_D-, a
/// 90 Ω pair with a 0.1 mm skew limit, turned so each part's two pads
/// sit side by side across the route, on the 4-layer preset.
fn usb() -> Result<Usb, Box<dyn std::error::Error>> {
    let mut engine = Engine::demo()?;
    let r1 = engine
        .project()
        .instance_by_designator("R1")
        .cloned()
        .ok_or("R1")?;
    let mut parts = Vec::new();
    for (designator, x) in [("R3", 0.0), ("R4", 30.0)] {
        apply(
            &mut engine,
            Operation::Instance(InstanceCommand::Place(
                sparksmith_core::instances::NewInstance {
                    sheet: None,
                    component: r1.component,
                    designator: Some(designator.into()),
                    properties: vec![],
                    representation: Some(r1.representation),
                    unit: Some(UnitId(1)),
                    position: Some(crate::schematic_editor::pt([x, 40.0])),
                    physical: r1.physical,
                },
            )),
        )?;
        parts.push(
            engine
                .project()
                .instance_by_designator(designator)
                .map(|i| i.id)
                .ok_or("part")?,
        );
    }
    let [r3, r4] = parts[..] else {
        return Err("parts".into());
    };
    let ep = |instance, terminal| sparksmith_core::Endpoint {
        instance,
        terminal: sparksmith_core::TerminalId(terminal),
    };
    let mut nets = Vec::new();
    for (terminal, name) in [(1, "USB_D+"), (2, "USB_D-")] {
        apply(
            &mut engine,
            Operation::Schematic(SchematicCommand::Connect {
                from: ep(r3, terminal).into(),
                to: ep(r4, terminal).into(),
            }),
        )?;
        let net = engine
            .project()
            .net_of(ep(r3, terminal))
            .map(|n| n.id)
            .ok_or("net")?;
        apply(
            &mut engine,
            Operation::Schematic(SchematicCommand::RenameNet {
                net,
                name: name.into(),
            }),
        )?;
        nets.push(net);
    }
    apply(
        &mut engine,
        Operation::Board(
            sparksmith_core::layout::outline::BoardCommand::SetRectangle { size: [60.0, 40.0] },
        ),
    )?;
    apply(&mut engine, Operation::Layout(LayoutCommand::Sync))?;
    for (instance, x) in [(r3, 10.0), (r4, 40.0)] {
        apply(
            &mut engine,
            Operation::Layout(LayoutCommand::MoveParts {
                moves: vec![sparksmith_core::layout::arrange::PartMove {
                    instance,
                    position: [x, 25.0],
                    rotation_deg: 90.0,
                    layer: Layer::Top,
                }],
                copper: None,
            }),
        )?;
    }
    apply(
        &mut engine,
        Operation::Layout(LayoutCommand::EditStackup(
            sparksmith_core::layout::restack::StackupEdit {
                stackup: Stackup::preset(4)?,
                moves: Vec::new(),
                removed: Vec::new(),
            },
        )),
    )?;
    let Outcome::NetClassAdded { class } = apply(
        &mut engine,
        Operation::Rules(RulesCommand::AddNetClass {
            class: NetClassSpec {
                name: "USB".into(),
                signal: SignalRules {
                    diff_impedance: Some(90.0),
                    pair_max_skew_nm: Some(sparksmith_core::units::Nm::from_mm_f64_rounded(0.1)?),
                    ..Default::default()
                },
                ..Default::default()
            },
        }),
    )?
    else {
        return Err("class".into());
    };
    apply(
        &mut engine,
        Operation::Rules(RulesCommand::AssignNets {
            nets: nets.clone(),
            class: Some(class),
        }),
    )?;
    apply(
        &mut engine,
        Operation::Rules(RulesCommand::AddDiffPair {
            pair: DiffPairSpec {
                target: None,
                name: "USB_D".into(),
                positive: nets[0],
                negative: nets[1],
            },
        }),
    )?;
    let start = [pad(&engine, r3, 1)?, pad(&engine, r3, 2)?];
    let end = [pad(&engine, r4, 1)?, pad(&engine, r4, 2)?];
    Ok(Usb {
        engine,
        nets: [nets[0], nets[1]],
        start,
        end,
    })
}

fn key(
    canvas: &mut Canvas,
    editor: &mut PcbEditor,
    engine: &Engine,
    at: Point,
    key: egui::Key,
) -> Option<Operation> {
    canvas.key(editor, engine, at, key, egui::Modifiers::NONE)
}

/// The edge gap of every parallel pair of positive and negative tracks
/// on one layer that overlap along their run.
fn coupled_gaps(engine: &Engine, nets: [Id; 2]) -> Vec<f64> {
    let project = engine.project();
    let Some(pair) = project.rules.pair_of(nets[0]).cloned() else {
        return vec![];
    };
    length::coupling(project, &pair)
        .coupled_runs
        .iter()
        .map(|(_, _, _, _, gap)| *gap)
        .collect()
}

#[test]
fn a_pad_of_a_pair_routes_both_halves_coupled_to_the_far_pads() -> TestResult {
    let Usb {
        mut engine,
        nets,
        start,
        end,
    } = usb()?;
    let (_, gap) = layout::impedance::pair_width_gap(engine.project(), nets[0], CopperLayer::Top);
    let mut canvas = Canvas::new();
    let mut editor = PcbEditor::default();
    editor.on_tool("route", &engine);
    canvas.frame(&mut editor, &engine, vec![], egui::Modifiers::NONE);
    // Either half's pad starts the pair: here the negative one.
    assert!(canvas.click(&mut editor, &engine, start[1]).is_none());
    let pair = editor.route.pair.clone().ok_or("no pair route")?;
    assert_eq!(pair.nets, nets);
    assert!(close(pair.head.ends[0], start[0]) && close(pair.head.ends[1], start[1]));
    let centre = [
        0.5 * (start[0][0] + start[1][0]),
        0.5 * (start[0][1] + start[1][1]),
    ];
    // Step one: straight on, both halves at the gap.
    let first = canvas.click(&mut editor, &engine, [centre[0] + 10.0, centre[1]]);
    let added = &edits(&first)?.add;
    assert!(added.iter().any(|r| r.net == nets[0]) && added.iter().any(|r| r.net == nets[1]));
    canvas.apply(&mut editor, &mut engine, first)?;
    assert_eq!(editor.route.steps.len(), 1);
    let gaps = coupled_gaps(&engine, nets);
    assert!(
        !gaps.is_empty() && gaps.iter().all(|g| (g - gap).abs() < 2e-6),
        "{gaps:?} {gap}"
    );
    let after_first = engine.project().tracks.clone();
    // Step two turns 45°: it extends step one's last tracks to the mitre.
    let second = canvas.click(&mut editor, &engine, [centre[0] + 13.0, centre[1] + 3.0]);
    assert_eq!(edits(&second)?.replace.len(), 2, "{:?}", edits(&second)?);
    canvas.apply(&mut editor, &mut engine, second)?;
    assert!(
        coupled_gaps(&engine, nets)
            .iter()
            .all(|g| (g - gap).abs() < 2e-6)
    );
    // Backspace takes step two back, extended tracks included.
    let unwind = key(
        &mut canvas,
        &mut editor,
        &engine,
        [30.0, 30.0],
        egui::Key::Backspace,
    );
    assert_eq!(edits(&unwind)?.replace.len(), 2);
    canvas.apply(&mut editor, &mut engine, unwind)?;
    assert_eq!(engine.project().tracks, after_first);
    assert_eq!(editor.route.steps.len(), 1);
    // V and a click: a via pair, then on along Bottom.
    let via_at = [centre[0] + 14.0, centre[1]];
    key(&mut canvas, &mut editor, &engine, via_at, egui::Key::V);
    assert_eq!(editor.layer, CopperLayer::Inner(1));
    key(&mut canvas, &mut editor, &engine, via_at, egui::Key::Num4);
    assert_eq!(editor.layer, CopperLayer::Bottom);
    let through = canvas.click(&mut editor, &engine, [centre[0] + 20.0, centre[1]]);
    let vias = &edits(&through)?.vias;
    assert_eq!(vias.len(), 2);
    assert_eq!((vias[0].net, vias[1].net), (nets[0], nets[1]));
    canvas.apply(&mut editor, &mut engine, through)?;
    assert_eq!(engine.project().vias.len(), 2);
    // Back to Top through another via pair, then onto R4's pads.
    let back_at = [centre[0] + 24.0, centre[1]];
    key(&mut canvas, &mut editor, &engine, back_at, egui::Key::Num1);
    let up = canvas.click(&mut editor, &engine, [centre[0] + 26.0, centre[1]]);
    canvas.apply(&mut editor, &mut engine, up)?;
    let finish = canvas.click(&mut editor, &engine, end[0]);
    let ends: Vec<Point> = edits(&finish)?
        .add
        .iter()
        .filter_map(|r| {
            [r.end, r.start]
                .into_iter()
                .find(|p| close(*p, end[0]) || close(*p, end[1]))
        })
        .collect();
    assert!(ends.len() >= 2, "fans into both pads: {ends:?}");
    canvas.apply(&mut editor, &mut engine, finish)?;
    assert!(
        editor.route_start.is_none() && editor.route.pair.is_none(),
        "finished"
    );
    let open: Vec<_> = layout::airwires(engine.project())
        .into_iter()
        .filter(|(a, _)| nets.contains(&a.net))
        .collect();
    assert!(open.is_empty(), "both halves join R3 to R4: {open:?}");
    // No clearance or pair gap finding on the routed pair.
    let codes: Vec<String> = layout::checks(engine.project(), engine.check_settings())
        .into_iter()
        .filter(|f| {
            matches!(
                f.code.as_str(),
                "board.clearance" | "board.overlap" | "pair.gap"
            )
        })
        .map(|f| f.message)
        .collect();
    assert!(codes.is_empty(), "{codes:?}");
    Ok(())
}

/// The canvas pill of a pair route names the pair and the width both
/// halves are routed at (the pair's impedance width), not one net and
/// the single-track width W steps.
#[test]
fn the_pill_of_a_pair_route_names_the_pair_and_its_width() -> TestResult {
    let Usb {
        engine,
        nets,
        start,
        ..
    } = usb()?;
    let (width, _) = layout::impedance::pair_width_gap(engine.project(), nets[0], CopperLayer::Top);
    let mut canvas = Canvas::new();
    let mut editor = PcbEditor::default();
    editor.on_tool("route", &engine);
    canvas.frame(&mut editor, &engine, vec![], egui::Modifiers::NONE);
    assert!(canvas.click(&mut editor, &engine, start[0]).is_none());
    assert!(editor.route.pair.is_some());
    assert!((editor.width - width).abs() > 1e-6, "the widths differ");
    let pill = editor
        .pill_text(canvas.ctx(), engine.project())
        .ok_or("no pill")?;
    let expected = format!(
        "Routing pair USB_D · {} · ",
        super::impedance_view::mm(width)
    );
    assert!(pill.starts_with(&expected), "{pill}");
    Ok(())
}

#[test]
fn p_routes_one_net_of_a_pair() -> TestResult {
    let Usb {
        engine,
        nets,
        start,
        ..
    } = usb()?;
    let mut canvas = Canvas::new();
    let mut editor = PcbEditor::default();
    editor.on_tool("route", &engine);
    canvas.frame(&mut editor, &engine, vec![], egui::Modifiers::NONE);
    key(&mut canvas, &mut editor, &engine, start[0], egui::Key::P);
    assert!(editor.route.single);
    assert!(canvas.click(&mut editor, &engine, start[0]).is_none());
    assert!(editor.route.pair.is_none());
    assert_eq!(editor.net, Some(nets[0]));
    Ok(())
}

/// A pair click beside the end of a track of the pair on another layer
/// does not end there: the step would stop on copper it cannot join
/// without a via. It lands on the grid of the routing layer, as a single
/// route's click does.
#[test]
fn a_pair_click_at_another_layers_track_end_lands_on_the_grid() -> TestResult {
    let Usb {
        mut engine,
        nets,
        start,
        ..
    } = usb()?;
    let bottom_end = [18.2, 25.2];
    apply(
        &mut engine,
        Operation::Layout(LayoutCommand::Route {
            request: layout::RouteRequest {
                net: nets[0],
                start: bottom_end,
                end: [18.2, 32.0],
                width: 0.2,
                layer: CopperLayer::Bottom,
            },
        }),
    )?;
    let mut canvas = Canvas::new();
    let mut editor = PcbEditor::default();
    editor.on_tool("route", &engine);
    canvas.frame(&mut editor, &engine, vec![], egui::Modifiers::NONE);
    assert!(canvas.click(&mut editor, &engine, start[0]).is_none());
    assert_eq!(editor.layer, CopperLayer::Top);
    let step = canvas.click(&mut editor, &engine, [18.3, 25.3]);
    canvas.apply(&mut editor, &mut engine, step)?;
    let head = editor
        .route
        .pair
        .as_ref()
        .ok_or("no pair route")?
        .head
        .center;
    assert!(!close(head, bottom_end), "ended on the Bottom track's end");
    assert!(close(head, [18.5, 25.5]), "{head:?}");
    Ok(())
}

/// The Tune tool previews and commits the meander that brings the
/// shorter half to its partner's length.
#[test]
fn the_tune_tool_meanders_to_the_partner_length() -> TestResult {
    let Usb {
        mut engine,
        nets,
        start,
        end,
    } = usb()?;
    let centre = |p: [Point; 2]| [0.5 * (p[0][0] + p[1][0]), 0.5 * (p[0][1] + p[1][1])];
    let pair = engine
        .project()
        .rules
        .pair_of(nets[0])
        .map(|p| p.id)
        .ok_or("pair")?;
    apply(
        &mut engine,
        Operation::Layout(LayoutCommand::RoutePair {
            request: layout::pair::PairRouteRequest {
                pair,
                start,
                legs: vec![layout::pair::PairLeg {
                    layer: CopperLayer::Top,
                    points: vec![centre(start), centre(end)],
                }],
                end: Some(end),
                width: None,
                gap: None,
            },
        }),
    )?;
    // Lengthen the negative half by 0.6 mm: now the positive is short.
    let negative = engine
        .project()
        .tracks
        .iter()
        .filter(|t| t.net == nets[1])
        .max_by(|a, b| {
            let l = |t: &sparksmith_core::Track| {
                sparksmith_core::geometry::distance(t.start_mm(), t.end_mm())
            };
            l(a).total_cmp(&l(b))
        })
        .map(|t| t.id)
        .ok_or("track")?;
    apply(
        &mut engine,
        Operation::Layout(LayoutCommand::TuneLength {
            request: layout::meander::TuneRequest {
                track: negative,
                amount: layout::meander::TuneAmount::Add { mm: 0.6 },
                style: Default::default(),
                amplitude: Some(1.0),
                spacing: None,
                side: None,
            },
        }),
    )?;
    let positive = engine
        .project()
        .tracks
        .iter()
        .filter(|t| t.net == nets[0])
        .max_by(|a, b| {
            let l = |t: &sparksmith_core::Track| {
                sparksmith_core::geometry::distance(t.start_mm(), t.end_mm())
            };
            l(a).total_cmp(&l(b))
        })
        .cloned()
        .ok_or("track")?;
    let (ps, pe) = (positive.start_mm(), positive.end_mm());
    let middle = [0.5 * (ps[0] + pe[0]), 0.5 * (ps[1] + pe[1])];
    let mut canvas = Canvas::new();
    let mut editor = PcbEditor::default();
    editor.on_tool("tune", &engine);
    assert!(editor.tool == Tool::Tune);
    assert_eq!(editor.shortcut_context(), crate::commands::Context::PcbTune);
    canvas.frame(&mut editor, &engine, vec![], egui::Modifiers::NONE);
    let tune = canvas.click(&mut editor, &engine, middle);
    let Some(Operation::Layout(LayoutCommand::TuneLength { request })) = &tune else {
        return Err(format!("expected layout.tune_length, got {tune:?}").into());
    };
    assert_eq!(request.track, positive.id);
    canvas.apply(&mut editor, &mut engine, tune)?;
    let lengths = length::net_lengths(engine.project());
    let (p, n) = (
        lengths.get(&nets[0]).map_or(0.0, |l| l.total),
        lengths.get(&nets[1]).map_or(0.0, |l| l.total),
    );
    assert!((p - n).abs() < 1e-5, "{p} {n}");
    assert!(
        !layout::checks(engine.project(), engine.check_settings())
            .iter()
            .any(|f| f.code == "pair.skew"
                || f.code == "board.clearance"
                || f.code == "board.overlap")
    );
    Ok(())
}

/// Every text a frame of the subject slot paints.
fn card_texts(editor: &mut PcbEditor, engine: &Engine, ctx: &egui::Context) -> Vec<String> {
    fn walk(shape: &egui::Shape, out: &mut Vec<String>) {
        match shape {
            egui::Shape::Vec(shapes) => shapes.iter().for_each(|s| walk(s, out)),
            egui::Shape::Text(text) => out.push(text.galley.job.text.clone()),
            _ => {}
        }
    }
    let mut out = Vec::new();
    // Two frames: sections lay out on the first.
    for _ in 0..2 {
        let output = crate::test_frame::run(
            ctx,
            egui::RawInput {
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, egui::vec2(700.0, 2400.0))),
                ..Default::default()
            },
            |ui| {
                editor.subject_slot(ui, engine);
            },
        );
        out.clear();
        for shape in &output.shapes {
            walk(&shape.shape, &mut out);
        }
    }
    out
}

/// The Net classes card shows the class's derived pair width, gap and
/// impedance per layer; the High speed card lists the pair and the
/// lengths; the Route card shows the pair and its impedance.
#[test]
fn the_cards_show_derived_impedance_pairs_and_lengths() -> TestResult {
    let Usb { engine, start, .. } = usb()?;
    let ctx = egui::Context::default();
    fonts::setup_bundled_fonts(&ctx);
    let mut editor = PcbEditor::default();
    let class = engine.project().rules.net_classes.first().map(|c| c.id);
    editor.open_net_classes(class);
    let texts = card_texts(&mut editor, &engine, &ctx);
    assert!(
        texts.iter().any(|t| t.eq_ignore_ascii_case("High speed")),
        "{texts:?}"
    );
    assert!(
        texts.iter().any(|t| t.contains("gap 0.2 mm → 90.0 Ω")),
        "{texts:?}"
    );
    editor.open_signals();
    let texts = card_texts(&mut editor, &engine, &ctx);
    for label in ["Differential pairs", "USB_D", "Lengths"] {
        assert!(
            texts.iter().any(|t| t.eq_ignore_ascii_case(label)),
            "{label}: {texts:?}"
        );
    }
    let mut editor = PcbEditor::default();
    let mut canvas = Canvas::new();
    editor.on_tool("route", &engine);
    canvas.frame(&mut editor, &engine, vec![], egui::Modifiers::NONE);
    canvas.click(&mut editor, &engine, start[0]);
    let texts = card_texts(&mut editor, &engine, &ctx);
    assert!(texts.iter().any(|t| t.contains("pair 90.0 Ω")), "{texts:?}");
    Ok(())
}

/// The High speed card shows what a selected pair's lengths measure: each
/// half's path (from-pin, to-pin, length), the skew and the uncoupled
/// length. Copper off the path (here a 3 mm open spur) has no row: it is
/// net copper, and its open end is in Issues as `board.track_dangling`.
#[test]
fn the_high_speed_card_lists_the_paths_and_not_the_copper_off_them() -> TestResult {
    let Usb {
        mut engine,
        nets,
        start,
        end,
    } = usb()?;
    let pair = engine.project().rules.diff_pairs.first().ok_or("pair")?.id;
    let middle = [
        0.25 * (start[0][0] + start[1][0] + end[0][0] + end[1][0]),
        0.25 * (start[0][1] + start[1][1] + end[0][1] + end[1][1]),
    ];
    apply(
        &mut engine,
        Operation::Layout(LayoutCommand::RoutePair {
            request: layout::pair::PairRouteRequest {
                pair,
                start,
                legs: vec![layout::pair::PairLeg {
                    layer: CopperLayer::Top,
                    points: vec![
                        [0.5 * (start[0][0] + start[1][0]), middle[1]],
                        [0.5 * (end[0][0] + end[1][0]), middle[1]],
                    ],
                }],
                end: Some(end),
                width: None,
                gap: None,
            },
        }),
    )?;
    let track = engine
        .project()
        .tracks
        .iter()
        .filter(|t| t.net == nets[0])
        .max_by(|a, b| {
            sparksmith_core::geometry::distance(a.start_mm(), a.end_mm()).total_cmp(
                &sparksmith_core::geometry::distance(b.start_mm(), b.end_mm()),
            )
        })
        .cloned()
        .ok_or("track")?;
    let (ts, te) = (track.start_mm(), track.end_mm());
    let at = [0.5 * (ts[0] + te[0]), 0.5 * (ts[1] + te[1])];
    let side = if at[1] > middle[1] { 3.0 } else { -3.0 };
    apply(
        &mut engine,
        Operation::Layout(LayoutCommand::Route {
            request: layout::RouteRequest {
                net: nets[0],
                start: at,
                end: [at[0], at[1] + side],
                width: 0.2,
                layer: CopperLayer::Top,
            },
        }),
    )?;
    let ctx = egui::Context::default();
    fonts::setup_bundled_fonts(&ctx);
    let mut editor = PcbEditor::default();
    editor.open_signals();
    if let Some(card) = &mut editor.signals {
        card.select_pair(pair);
    }
    let texts = card_texts(&mut editor, &engine, &ctx);
    for wanted in ["Between the farthest shared parts", "Set endpoints"] {
        assert!(texts.iter().any(|t| t == wanted), "{wanted}: {texts:?}");
    }
    assert!(
        texts.iter().any(|t| t.contains("R3.1 to R4.1")),
        "{texts:?}"
    );
    for wanted in ["USB_D+", "Skew", "Uncoupled"] {
        assert!(texts.iter().any(|t| t == wanted), "{wanted}: {texts:?}");
    }
    for unwanted in ["Stub", "Branch", "Link to", "via fill"] {
        assert!(
            !texts.iter().any(|t| t.contains(unwanted)),
            "{unwanted}: {texts:?}"
        );
    }
    Ok(())
}

/// The High speed card's footer buttons share one height: Delete pair is
/// a secondary button as tall as Done, as in every other card footer,
/// not a small one.
#[test]
fn the_high_speed_footer_buttons_share_one_height() -> TestResult {
    let Usb { engine, .. } = usb()?;
    let pair = engine.project().rules.diff_pairs.first().ok_or("pair")?.id;
    let ctx = egui::Context::default();
    fonts::setup_bundled_fonts(&ctx);
    let mut editor = PcbEditor::default();
    editor.open_signals();
    if let Some(card) = &mut editor.signals {
        card.select_pair(pair);
    }
    let mut heights = Vec::new();
    for _ in 0..2 {
        ctx.enable_accesskit();
        let mut output = crate::test_frame::run(
            &ctx,
            egui::RawInput {
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, egui::vec2(700.0, 2400.0))),
                ..Default::default()
            },
            |ui| {
                editor.subject_slot(ui, &engine);
            },
        );
        let update = output
            .platform_output
            .accesskit_update
            .take()
            .ok_or("no accessibility tree")?;
        heights = update
            .nodes
            .iter()
            .filter(|(_, n)| n.role() == egui::accesskit::Role::Button)
            .filter_map(|(_, n)| Some((n.label()?.to_owned(), n.bounds()?.height() as f32)))
            .collect();
    }
    let height = |label: &str| heights.iter().find(|(t, _)| t == label).map(|(_, h)| *h);
    let done = height("Done").ok_or("no Done")?;
    assert_eq!(height("Delete pair"), Some(done), "{heights:?}");
    Ok(())
}

/// K10: a pair's pad on another layer than the active one starts both
/// halves there, as a single route starts on the pad's layer.
#[test]
fn a_pair_pad_on_another_layer_starts_both_halves_there() -> TestResult {
    let Usb {
        engine,
        nets,
        start,
        ..
    } = usb()?;
    let mut canvas = Canvas::new();
    let mut editor = PcbEditor::default();
    editor.on_tool("route", &engine);
    canvas.frame(&mut editor, &engine, vec![], egui::Modifiers::NONE);
    editor.layer = CopperLayer::Bottom;
    assert!(canvas.click(&mut editor, &engine, start[0]).is_none());
    let pair = editor.route.pair.as_ref().ok_or("one net was started")?;
    assert_eq!(pair.nets, nets);
    assert_eq!(editor.layer, CopperLayer::Top);
    Ok(())
}

/// A pair whose partner has no pad on that layer does not start one net
/// silently: the click is refused in words.
#[test]
fn a_pair_without_a_partner_pad_on_the_layer_is_refused_in_words() -> TestResult {
    let Usb { mut engine, .. } = usb()?;
    let project = engine.project();
    let id = |d: &str| {
        project
            .instance_by_designator(d)
            .map(|i| i.id)
            .ok_or("part")
    };
    let (r1, r2) = (id("R1")?, id("R2")?);
    let net = |instance, terminal| {
        layout::pads(project)
            .into_iter()
            .find(|p| p.terminal.instance == instance && p.terminal.terminal.0 == terminal)
            .map(|p| p.net)
            .ok_or("net")
    };
    let (positive, negative) = (net(r1, 1)?, net(r2, 2)?);
    let place = |p: Point, instance, layer| {
        Operation::Layout(LayoutCommand::MoveParts {
            moves: vec![sparksmith_core::layout::arrange::PartMove {
                instance,
                position: p,
                rotation_deg: 0.0,
                layer,
            }],
            copper: None,
        })
    };
    apply(&mut engine, place([10.0, 10.0], r1, Layer::Top))?;
    apply(&mut engine, place([25.0, 10.0], r2, Layer::Bottom))?;
    apply(
        &mut engine,
        Operation::Rules(RulesCommand::AddDiffPair {
            pair: DiffPairSpec {
                target: None,
                name: "ODD".into(),
                positive,
                negative,
            },
        }),
    )?;
    let at = pad(&engine, r1, 1)?;
    let mut canvas = Canvas::new();
    let mut editor = PcbEditor::default();
    editor.on_tool("route", &engine);
    canvas.frame(&mut editor, &engine, vec![], egui::Modifiers::NONE);
    let p = screen(&editor, &engine, at);
    let button = |pressed| egui::Event::PointerButton {
        pos: p,
        button: PointerButton::Primary,
        pressed,
        modifiers: egui::Modifiers::NONE,
    };
    canvas.frame(
        &mut editor,
        &engine,
        vec![egui::Event::PointerMoved(p)],
        egui::Modifiers::NONE,
    );
    let sent = canvas.frame(
        &mut editor,
        &engine,
        vec![button(true), button(false)],
        egui::Modifiers::NONE,
    );
    assert!(sent.is_none() && editor.route.pair.is_none() && editor.route_start.is_none());
    let said: Vec<String> = crate::kit::toast::take_posted(canvas.ctx())
        .into_iter()
        .map(|t| t.text)
        .collect();
    assert!(
        said.iter().any(|t| t.contains("has no pad on Top")),
        "{said:?}"
    );
    Ok(())
}

/// The ESP32 board with its USB pair unrouted: the pair's nets and the
/// module's two pads' positions, `[positive, negative]`.
type Esp32 = (Engine, [Id; 2], [Point; 2]);

fn esp32() -> Result<Esp32, Box<dyn std::error::Error>> {
    let path = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../examples/esp32-s31-devboard/esp32-s31-devboard.sparksmith"
    );
    let mut engine = Engine::demo()?;
    engine.replace_document(sparksmith_io::read_project(std::path::Path::new(path))?)?;
    let project = engine.project();
    let pair = project.rules.diff_pairs.first().ok_or("pair")?;
    let nets = [pair.positive, pair.negative];
    let u1 = project.instance_by_designator("U1").ok_or("U1")?.id;
    let pads = layout::pads(project);
    let at = |net: Id| {
        pads.iter()
            .find(|p| p.instance == u1 && p.net == net)
            .map(|p| p.position)
            .ok_or("pad")
    };
    let at = [at(nets[0])?, at(nets[1])?];
    let edits = layout::RouteEditSet {
        remove: project
            .tracks
            .iter()
            .filter(|t| nets.contains(&t.net))
            .map(|t| t.id)
            .collect(),
        remove_vias: project
            .vias
            .iter()
            .filter(|v| nets.contains(&v.net))
            .map(|v| v.id)
            .collect(),
        ..Default::default()
    };
    apply(
        &mut engine,
        Operation::Layout(LayoutCommand::ApplyRoute { edits }),
    )?;
    Ok((engine, nets, at))
}

/// K3: a layer change on the first leg, off the pads' own grid, and right
/// at a corner: two vias a pitch apart, tracks of both halves on Bottom,
/// and the card on the layer they go to.
#[test]
fn a_pair_changes_layer_on_its_first_leg_and_at_a_corner() -> TestResult {
    // The corner (if any), the pointer at the layer key and the next click,
    // from the middle of the pads.
    type Gesture = (Option<Point>, Point, Point);
    let gestures: [Gesture; 4] = [
        (None, [0.0, -4.0], [0.0, -8.0]),
        (None, [0.0, 0.0], [0.0, -8.0]),
        (None, [0.0, -2.0], [0.0, -8.0]),
        (Some([0.0, -4.0]), [0.0, -4.0], [0.0, -9.0]),
    ];
    for (corner, via, to) in gestures {
        let (mut engine, nets, pads) = esp32()?;
        let d = |p: Point| {
            [
                0.5 * (pads[0][0] + pads[1][0]) + p[0],
                0.5 * (pads[0][1] + pads[1][1]) + p[1],
            ]
        };
        let mut canvas = Canvas::new();
        let mut editor = PcbEditor::default();
        editor.on_tool("route", &engine);
        canvas.frame(&mut editor, &engine, vec![], egui::Modifiers::NONE);
        assert!(canvas.click(&mut editor, &engine, pads[0]).is_none());
        assert!(editor.route.pair.is_some());
        if let Some(corner) = corner {
            let step = canvas.click(&mut editor, &engine, d(corner));
            canvas.apply(&mut editor, &mut engine, step)?;
        }
        key(&mut canvas, &mut editor, &engine, d(via), egui::Key::Num4);
        let step = canvas.click(&mut editor, &engine, d(to));
        let name = format!("{corner:?} {via:?} {to:?}");
        let sent = edits(&step).map_err(|e| format!("{name}: {e}"))?;
        let at: Vec<Point> = sent.vias.iter().map(|v| v.position).collect();
        assert_eq!(at.len(), 2, "{name}");
        let apart = sparksmith_core::geometry::distance(at[0], at[1]);
        // The USB class's 0.6 mm vias and JLCPCB 4-layer's 0.09 mm via to
        // via, with 5 µm to spare, rounded up: 0.70 mm (`layout::pair::via_pitch`).
        assert!((0.69..0.71).contains(&apart), "{name}: {at:?}");
        for net in nets {
            assert!(
                sent.add
                    .iter()
                    .any(|t| t.net == net && t.layer == CopperLayer::Bottom),
                "{name}"
            );
        }
        canvas.apply(&mut editor, &mut engine, step)?;
        assert_eq!(editor.layer, CopperLayer::Bottom, "{name}");
        assert_eq!(editor.pending_via, None, "{name}");
        let close_calls: Vec<String> = layout::checks(engine.project(), engine.check_settings())
            .into_iter()
            .filter(|f| f.code.contains("clearance") && f.message.contains("USB_D"))
            .map(|f| f.message)
            .collect();
        assert!(close_calls.is_empty(), "{name}: {close_calls:?}");
    }
    Ok(())
}

/// A layer change with no room lays no copper, and the card goes back to
/// the layer the route is on and says so.
#[test]
fn a_refused_pair_layer_change_stays_on_its_layer() -> TestResult {
    use sparksmith_core::layout::fill::FillCommand;
    use sparksmith_core::library::Outline;
    use sparksmith_core::model::fill::{KeepoutLayers, KeepoutRules, KeepoutSpec};
    let (mut engine, _, pads) = esp32()?;
    let mid = [
        0.5 * (pads[0][0] + pads[1][0]),
        0.5 * (pads[0][1] + pads[1][1]),
    ];
    let (x, y) = (mid[0], mid[1] - 4.0);
    let corners = [
        [x - 2.0, y - 2.0],
        [x + 2.0, y - 2.0],
        [x + 2.0, y + 2.0],
        [x - 2.0, y + 2.0],
    ];
    apply(
        &mut engine,
        Operation::Fill(FillCommand::AddKeepout {
            keepout: Box::new(KeepoutSpec {
                name: String::new(),
                outline: Outline::from_polygon_mm(&corners)?,
                layers: KeepoutLayers::All,
                forbid: KeepoutRules {
                    fills: false,
                    tracks: false,
                    vias: true,
                    pads: false,
                },
            }),
        }),
    )?;
    let mut canvas = Canvas::new();
    let mut editor = PcbEditor::default();
    editor.on_tool("route", &engine);
    canvas.frame(&mut editor, &engine, vec![], egui::Modifiers::NONE);
    assert!(canvas.click(&mut editor, &engine, pads[0]).is_none());
    key(&mut canvas, &mut editor, &engine, [x, y], egui::Key::Num4);
    assert_eq!(editor.layer, CopperLayer::Bottom);
    crate::kit::toast::take_posted(canvas.ctx());
    let sent = canvas.click(&mut editor, &engine, [x, y - 4.0]);
    assert!(sent.is_none(), "no copper: {sent:?}");
    assert_eq!(editor.layer, CopperLayer::Top);
    assert_eq!(editor.pending_via, None);
    let said: Vec<String> = crate::kit::toast::take_posted(canvas.ctx())
        .into_iter()
        .map(|t| t.text)
        .collect();
    assert!(
        said.iter().any(|t| t.ends_with("The route stays on Top.")),
        "{said:?}"
    );
    Ok(())
}

/// A route dropped with a via still pending (the 3D view, another tool, an
/// edit from elsewhere) leaves the card on the layer its tracks are on.
#[test]
fn a_route_dropped_with_a_via_pending_shows_its_tracks_layer() -> TestResult {
    let Usb {
        mut engine, start, ..
    } = usb()?;
    let mut canvas = Canvas::new();
    let mut editor = PcbEditor::default();
    editor.on_tool("route", &engine);
    canvas.frame(&mut editor, &engine, vec![], egui::Modifiers::NONE);
    assert!(canvas.click(&mut editor, &engine, start[0]).is_none());
    let on = [20.0, 0.5 * (start[0][1] + start[1][1])];
    let step = canvas.click(&mut editor, &engine, on);
    canvas.apply(&mut editor, &mut engine, step)?;
    key(
        &mut canvas,
        &mut editor,
        &engine,
        [24.0, on[1]],
        egui::Key::Num4,
    );
    assert!(editor.pending_via.is_some());
    assert_eq!(editor.layer, CopperLayer::Bottom);
    editor.set_3d(true);
    assert_eq!(editor.pending_via, None);
    assert_eq!(editor.layer, CopperLayer::Top);
    Ok(())
}
