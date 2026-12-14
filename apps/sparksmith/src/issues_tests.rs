//! The Issues surface over the demo project: groups keep every issue,
//! fixes name only known rules, locate routes to the workspace that shows
//! the objects, the card lists and locates, and the pill steps through the
//! listed issues.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use super::*;
use egui::{Event, PointerButton, Pos2, RawInput};
use sparksmith_core::Query;
use sparksmith_core::issues::{AreaCount, KNOWN_CODES};

type Fallible<T> = std::result::Result<T, Box<dyn std::error::Error>>;

fn report(engine: &Engine, scope: IssueScope) -> Fallible<Arc<IssueReport>> {
    match Answer::of(engine.query(Query::Issues { scope })) {
        Answer::Report(report) => Ok(report),
        Answer::Refused(why) => Err(why.into()),
        Answer::Pending => Err("a query answers at once".into()),
    }
}

/// A locate target that records what it was asked and answers `shows`.
struct Probe {
    shows: bool,
    asked: usize,
}

impl Locate for Probe {
    fn locate(&mut self, _: &Engine, _: &[ObjectRef]) -> bool {
        self.asked += 1;
        self.shows
    }
}

fn probe(shows: bool) -> Probe {
    Probe { shows, asked: 0 }
}

#[test]
fn every_fix_names_a_rule_core_knows() {
    for (code, label, _) in FIXES {
        assert!(KNOWN_CODES.contains(code), "{code}");
        assert!(
            label.ends_with('…'),
            "a Fix that opens a dialog says so: {label}"
        );
    }
}

/// Grouping is presentation only: every row of the report is in exactly one
/// group, groups come most severe first, and a filter keeps exactly the
/// rows of its severity.
#[test]
fn groups_keep_every_issue_and_the_filter_only_narrows() -> Fallible<()> {
    let engine = Engine::demo()?;
    let report = report(&engine, IssueScope::All)?;
    assert!(!report.rows.is_empty());
    let all = groups(&report, None);
    let mut listed = flat(&all);
    listed.sort_unstable();
    assert_eq!(listed, (0..report.rows.len()).collect::<Vec<_>>());
    assert!(all.windows(2).all(|w| w[0].level <= w[1].level));
    for group in &all {
        assert!(!group.title.is_empty());
        assert!(
            group
                .rows
                .iter()
                .all(|&i| group_key(&report.rows[i]) == group.key)
        );
    }
    for severity in [
        Severity::Error,
        Severity::Warning,
        Severity::ToDo,
        Severity::Info,
    ] {
        let kept = flat(&groups(&report, Some(severity))).len();
        let expected = report
            .rows
            .iter()
            .filter(|r| r.severity == severity)
            .count();
        assert_eq!(kept, expected, "{severity:?}");
    }
    // The demo's instances have no Part: one group-wide Resolve parts…
    let no_part = all
        .iter()
        .find(|g| g.key.starts_with("purchasing.no_part"))
        .ok_or("no-part group")?;
    assert_eq!(no_part.level, Level::ToDo);
    assert!(!opens_by_default(no_part.level), "to do starts folded");
    assert_eq!(no_part.fix.as_ref().map(Fix::label), Some("Resolve parts…"));
    Ok(())
}

#[test]
fn locate_prefers_the_issues_workspace_then_tries_the_others() -> Fallible<()> {
    let engine = Engine::default();
    let refs = [ObjectRef::Net { id: 1 }];
    let (mut part, mut schematic, mut pcb) = (probe(true), probe(true), probe(true));
    let mut editors = Editors {
        part: &mut part,
        schematic: &mut schematic,
        pcb: &mut pcb,
    };
    assert_eq!(
        route(&mut editors, &engine, &refs, Workspace::Pcb),
        Some(Workspace::Pcb)
    );
    assert_eq!((part.asked, schematic.asked, pcb.asked), (0, 0, 1));

    let (mut part, mut schematic, mut pcb) = (probe(false), probe(true), probe(false));
    let mut editors = Editors {
        part: &mut part,
        schematic: &mut schematic,
        pcb: &mut pcb,
    };
    assert_eq!(
        route(&mut editors, &engine, &refs, Workspace::Pcb),
        Some(Workspace::Schematic),
        "an object the preferred workspace cannot show is found elsewhere"
    );
    assert_eq!(pcb.asked, 1);

    let (mut part, mut schematic, mut pcb) = (probe(false), probe(false), probe(false));
    let mut editors = Editors {
        part: &mut part,
        schematic: &mut schematic,
        pcb: &mut pcb,
    };
    assert_eq!(route(&mut editors, &engine, &refs, Workspace::Part), None);
    assert_eq!(route(&mut editors, &engine, &[], Workspace::Part), None);
    assert_eq!(
        (part.asked, schematic.asked, pcb.asked),
        (1, 1, 1),
        "each asked once; nothing to locate asks no editor"
    );
    Ok(())
}

/// Through the editors' own selection: a Board issue selects in the PCB, a
/// Schematic issue selects its instance on the sheet.
#[test]
fn every_demo_issue_locates_in_its_workspace() -> Fallible<()> {
    let engine = Engine::demo()?;
    let report = report(&engine, IssueScope::All)?;
    for row in &report.rows {
        let mut part = crate::part_editor::PartEditor::default();
        let mut schematic = crate::schematic_editor::SchematicEditor::default();
        let mut pcb = crate::pcb_editor::PcbEditor::default();
        let refs: Vec<ObjectRef> = row.objects().copied().collect();
        let shown = {
            let mut editors = Editors {
                part: &mut part,
                schematic: &mut schematic,
                pcb: &mut pcb,
            };
            route(&mut editors, &engine, &refs, workspace(row.area))
        };
        assert_eq!(shown, Some(workspace(row.area)), "{}", row.title);
        match row.area {
            IssueArea::Board => assert!(
                pcb.selected_instance().is_some()
                    || pcb.selected_track().is_some()
                    || pcb.highlighted_net().is_some(),
                "{}",
                row.title
            ),
            IssueArea::Schematic => assert!(
                schematic.selected_instance().is_some()
                    || schematic.selected_net(&engine).is_some(),
                "{}",
                row.title
            ),
            IssueArea::Component => assert!(part.lineage().is_some(), "{}", row.title),
        }
    }
    Ok(())
}

#[test]
fn a_refused_query_is_not_counted_and_blockers_elsewhere_are_named() {
    let refused = Answer::of(Err(sparksmith_core::Error::Unsupported("issues".into())));
    assert!(matches!(Summary::of(&refused), Summary::NotCounted(_)));
    assert_eq!(Summary::of(&refused).counts(), None);
    let counts = IssueCounts {
        error: 1,
        to_do: 3,
        ..Default::default()
    };
    let report = IssueReport {
        counts,
        elsewhere: vec![
            AreaCount {
                area: IssueArea::Component,
                counts,
                blocking: 2,
            },
            AreaCount {
                area: IssueArea::Schematic,
                counts,
                blocking: 0,
            },
        ],
        ..Default::default()
    };
    assert_eq!(
        Summary::from_report(&report),
        Summary::Counted {
            checking: false,
            counts,
            elsewhere: Some("2 blocking in Component".into()),
        }
    );
}

/// The bar always counts the workspace, whatever scope the card lists.
#[test]
fn the_bar_counts_the_workspace_in_every_scope() -> Fallible<()> {
    let engine = Engine::demo()?;
    let board = report(
        &engine,
        IssueScope::Area {
            area: IssueArea::Board,
        },
    )?;
    let mut surface = Surface::default();
    for scope in [Scope::Workspace, Scope::All, Scope::Selection] {
        surface.scope = scope;
        assert_eq!(
            surface.summary(&engine, Workspace::Pcb).counts(),
            Some(board.counts)
        );
    }
    Ok(())
}

#[test]
fn browser_badges_mark_the_objects_of_every_issue() -> Fallible<()> {
    let engine = Engine::demo()?;
    let all = report(&engine, IssueScope::All)?;
    let badges = Badges::of(&engine, &all);
    let project = engine.project();
    for instance in &project.instances {
        let badge = badges.instances.get(&instance.id).ok_or("instance badge")?;
        assert!(badge.level <= Level::ToDo, "{}", instance.designator);
        assert!(!badge.tip().is_empty());
    }
    let board = badges.board.as_ref().ok_or("board badge")?;
    let board_rows = all
        .rows
        .iter()
        .filter(|r| r.area == IssueArea::Board)
        .count();
    assert_eq!(board.count, board_rows);
    assert!(!badges.nets.is_empty(), "unrouted nets are marked");
    Ok(())
}

#[test]
fn copy_report_lists_every_raw_finding() -> Fallible<()> {
    let engine = Engine::demo()?;
    let all = report(&engine, IssueScope::All)?;
    let text = report_text(&all);
    for row in &all.rows {
        assert!(text.contains(&row.title));
        for finding in std::iter::once(&row.finding).chain(&row.also) {
            assert!(text.contains(&finding.message), "{}", finding.message);
        }
    }
    let findings: usize = all.rows.iter().map(IssueRow::findings).sum();
    assert_eq!(text.lines().count(), all.rows.len() + findings + 1);
    Ok(())
}

/// One egui context driving the Issues card or pill.
struct Harness {
    ctx: egui::Context,
    time: f64,
}

impl Harness {
    fn new() -> Self {
        let ctx = egui::Context::default();
        sparksmith_ui::fonts::setup_bundled_fonts(&ctx);
        Self { ctx, time: 0.0 }
    }

    fn frame<R>(
        &mut self,
        events: Vec<Event>,
        mut add: impl FnMut(&mut Ui) -> R,
    ) -> (R, Vec<(String, Rect)>) {
        self.time += 0.05;
        let mut result = None;
        let output = crate::test_frame::run(
            &self.ctx,
            RawInput {
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, vec2(420.0, 900.0))),
                time: Some(self.time),
                events,
                ..Default::default()
            },
            |ui| result = Some(add(ui)),
        );
        fn walk(shape: &egui::Shape, out: &mut Vec<(String, Rect)>) {
            match shape {
                egui::Shape::Text(t) => out.push((
                    t.galley.text().to_owned(),
                    t.galley.rect.translate(t.pos.to_vec2()),
                )),
                egui::Shape::Vec(shapes) => shapes.iter().for_each(|s| walk(s, out)),
                _ => {}
            }
        }
        let mut painted = Vec::new();
        for shape in &output.shapes {
            walk(&shape.shape, &mut painted);
        }
        (result.expect("the frame ran"), painted)
    }

    fn click<R>(&mut self, at: Pos2, mut add: impl FnMut(&mut Ui) -> R) -> R {
        let button = |pressed| Event::PointerButton {
            pos: at,
            button: PointerButton::Primary,
            pressed,
            modifiers: Default::default(),
        };
        self.frame(vec![Event::PointerMoved(at)], &mut add);
        self.frame(vec![button(true)], &mut add);
        self.frame(vec![button(false)], &mut add).0
    }
}

fn at(painted: &[(String, Rect)], text: &str) -> Option<Rect> {
    painted.iter().find(|(t, _)| t == text).map(|(_, r)| *r)
}

/// Expanded, the card lists the workspace's groups under the bar and the
/// coverage in its footer; a row click locates the row's objects in its
/// area and the pill then names it.
#[test]
fn the_card_lists_groups_and_a_row_click_locates_it() -> Fallible<()> {
    let engine = Engine::demo()?;
    let board = report(
        &engine,
        IssueScope::Area {
            area: IssueArea::Board,
        },
    )?;
    let first = groups(&board, None).into_iter().next().ok_or("a group")?;
    let mut surface = Surface::default();
    let mut h = Harness::new();
    let (_, collapsed) = h.frame(Vec::new(), |ui| {
        surface.card(ui, &engine, Workspace::Pcb, &[])
    });
    assert!(at(&collapsed, "Issues").is_some());
    assert!(
        at(&collapsed, &first.title.to_uppercase()).is_none(),
        "collapsed is only the bar"
    );

    surface.open();
    // Open the first group whatever its default, so its rows show.
    if !surface.is_open(&first) {
        surface.toggled.insert(first.key.clone());
    }
    let (_, painted) = h.frame(Vec::new(), |ui| {
        surface.card(ui, &engine, Workspace::Pcb, &[])
    });
    assert!(
        at(&painted, &first.title.to_uppercase()).is_some(),
        "{painted:?}"
    );
    assert!(at(&painted, &board.coverage).is_some(), "{painted:?}");
    assert!(at(&painted, "Copy report").is_some());
    let row = &board.rows[first.rows[0]];
    let title = at(&painted, &row.title).ok_or("row title")?;
    let request = h.click(title.center(), |ui| {
        surface.card(ui, &engine, Workspace::Pcb, &[])
    });
    match request {
        Some(Request::Locate { refs, area, .. }) => {
            assert_eq!(area, IssueArea::Board);
            assert_eq!(refs, row.objects().copied().collect::<Vec<_>>());
        }
        other => panic!("expected locate, got {other:?}"),
    }
    let canvas = Rect::from_min_size(Pos2::ZERO, vec2(420.0, 300.0));
    let (_, painted) = h.frame(Vec::new(), |ui| {
        surface.pill(ui, canvas, &engine, Workspace::Pcb, &[])
    });
    let text = crate::refusal::clip(&format!("Showing: {}", row.title), 80);
    assert!(at(&painted, &text).is_some(), "{painted:?}");
    Ok(())
}

/// The pill's › locates the next listed issue and × ends the pill.
#[test]
fn the_pill_steps_to_the_next_issue_and_ends() -> Fallible<()> {
    let engine = Engine::demo()?;
    let board = report(&engine, IssueScope::All)?;
    let order = flat(&groups(&board, None));
    assert!(order.len() >= 2, "the demo has several issues");
    let mut surface = Surface {
        scope: Scope::All,
        ..Default::default()
    };
    surface.show(&board.rows[order[0]]);
    let canvas = Rect::from_min_size(Pos2::ZERO, vec2(420.0, 300.0));
    let mut h = Harness::new();
    let pill =
        |ui: &mut Ui, surface: &mut Surface| surface.pill(ui, canvas, &engine, Workspace::Pcb, &[]);
    let (_, painted) = h.frame(Vec::new(), |ui| pill(ui, &mut surface));
    let next = at(&painted, "›").ok_or("next")?;
    let request = h.click(next.center(), |ui| pill(ui, &mut surface));
    match request {
        Some(Request::Locate { refs, .. }) => {
            assert_eq!(
                refs,
                board.rows[order[1]].objects().copied().collect::<Vec<_>>()
            );
        }
        other => panic!("expected the next issue, got {other:?}"),
    }
    assert_eq!(
        surface.shown.as_ref().map(|s| s.key.clone()),
        Some(row_key(&board.rows[order[1]]))
    );
    let (_, painted) = h.frame(Vec::new(), |ui| pill(ui, &mut surface));
    let close = at(&painted, "×").ok_or("close")?;
    h.click(close.center(), |ui| pill(ui, &mut surface));
    assert!(surface.shown.is_none());
    Ok(())
}

/// Night round 3 (R3-2): the Board card's "N on this board ›" row (nothing
/// selected) lists the board's issues; the Selection scope with nothing
/// selected says which scope lists the ones the bar counts.
#[test]
fn the_selection_scope_without_a_selection_says_so() -> Fallible<()> {
    let engine = Engine::demo()?;
    let board = report(
        &engine,
        IssueScope::Area {
            area: IssueArea::Board,
        },
    )?;
    let first = groups(&board, None).into_iter().next().ok_or("a group")?;
    let mut surface = Surface::default();
    surface.show_slot(true);
    let mut h = Harness::new();
    let (_, painted) = h.frame(Vec::new(), |ui| {
        surface.card(ui, &engine, Workspace::Pcb, &[])
    });
    assert!(
        at(&painted, &first.title.to_uppercase()).is_some(),
        "{painted:?}"
    );

    surface.scope = Scope::Selection;
    let here = match surface.summary(&engine, Workspace::Pcb) {
        Summary::Counted { counts, .. } => {
            counts.error + counts.warning + counts.to_do + counts.info
        }
        Summary::NotCounted(why) => return Err(why.into()),
    };
    let (_, painted) = h.frame(Vec::new(), |ui| {
        surface.card(ui, &engine, Workspace::Pcb, &[])
    });
    let said = if here == 1 {
        "None on the selection; PCB only lists the 1 issue here".to_owned()
    } else {
        format!("None on the selection; PCB only lists the {here} issues here")
    };
    assert!(here > 0 && at(&painted, &said).is_some(), "{painted:?}");

    surface.show_slot(false);
    assert_eq!(surface.scope, Scope::Selection);
    Ok(())
}

/// Expanded in a column as narrow as at an 860 pt window, the card keeps to
/// the column: its scope and filter share the width instead of pushing the
/// card over the canvas.
#[test]
fn the_expanded_card_keeps_to_a_narrow_column() -> Fallible<()> {
    let engine = Engine::demo()?;
    let mut surface = Surface::default();
    surface.open();
    let column = Rect::from_min_size(pos2(100.0, 0.0), vec2(250.0, 700.0));
    let mut h = Harness::new();
    let (used, painted) = h.frame(Vec::new(), |ui| {
        let mut child = ui.new_child(UiBuilder::new().max_rect(column));
        child.set_max_width(column.width());
        surface.card(&mut child, &engine, Workspace::Pcb, &[]);
        child.min_rect()
    });
    assert!(at(&painted, "PCB only").is_some(), "{painted:?}");
    assert!(at(&painted, "Every kind").is_some(), "{painted:?}");
    assert!(
        used.left() >= column.left() - 0.5 && used.right() <= column.right() + 0.5,
        "the card took {used:?} in a column of {column:?}"
    );
    Ok(())
}

/// However long the shown issue's title, the pill keeps clear of the
/// badge's corner at the canvas's top right and keeps its × and arrows.
#[test]
fn the_pill_keeps_clear_of_the_badge() -> Fallible<()> {
    let engine = Engine::demo()?;
    let all = report(&engine, IssueScope::All)?;
    let longest = all
        .rows
        .iter()
        .max_by_key(|r| r.title.chars().count())
        .ok_or("an issue")?;
    let mut surface = Surface {
        scope: Scope::All,
        ..Default::default()
    };
    surface.show(longest);
    let canvas = Rect::from_min_size(Pos2::ZERO, vec2(400.0, 300.0));
    let mut h = Harness::new();
    let (_, painted) = h.frame(Vec::new(), |ui| {
        surface.pill(ui, canvas, &engine, Workspace::Pcb, &[])
    });
    let next = at(&painted, "›").ok_or("next")?;
    let previous = at(&painted, "‹").ok_or("previous")?;
    assert!(next.right() <= canvas.right() - BADGE_RESERVE, "{next:?}");
    assert!(previous.left() >= canvas.left(), "{previous:?}");
    let close = at(&painted, "×").ok_or("close")?;
    assert!(
        close.right() <= next.left(),
        "the × {close:?} sits inside the pill, before › {next:?}"
    );
    for (text, rect) in &painted {
        assert!(
            rect.right() <= canvas.right() - BADGE_RESERVE + 0.5,
            "{text} at {rect:?}"
        );
    }
    Ok(())
}

/// Every kind of object an issue can name locates: routed through
/// `issues::route` with no workspace preferred over the one that shows it,
/// it opens that workspace (and tab) and selects or frames the object.
#[test]
fn every_object_kind_locates_in_the_workspace_that_shows_it() -> Fallible<()> {
    use sparksmith_core::layout::{LayoutCommand, RouteRequest};
    use sparksmith_core::{Endpoint, Layer, Operation, TerminalId};
    let mut engine = Engine::demo()?;
    let r1 = engine
        .project()
        .instance_by_designator("R1")
        .ok_or("R1")?
        .id;
    let net = engine
        .project()
        .net_of(Endpoint {
            instance: r1,
            terminal: TerminalId(2),
        })
        .ok_or("R1 pin 2's net")?
        .id;
    engine.apply(
        engine.revision(),
        Operation::Layout(LayoutCommand::Route {
            request: RouteRequest {
                net,
                start: [9.2, 8.0],
                end: [14.8, 8.0],
                width: 0.3,
                layer: Layer::Top.into(),
            },
        }),
    )?;
    let project = engine.project();
    let track = project.tracks.first().ok_or("a track")?.id;
    let pad = sparksmith_core::layout::pads(project)
        .into_iter()
        .find(|p| p.instance == r1)
        .ok_or("an R1 pad")?
        .pad;
    let occurrence = project.occurrences_of(r1).next().ok_or("R1's symbol")?;
    let set = crate::part_editor::WorkingSet::find(engine.drafts(), None).ok_or("a draft")?;
    let ids = set.ids;
    let terminal = set.component.terminals.first().ok_or("a terminal")?.id;
    let footprint_pad = set.footprint.pads.first().ok_or("a footprint pad")?.id;
    let package_terminal = set
        .package
        .terminals
        .first()
        .ok_or("a package terminal")?
        .id;
    let local = |definition, local| ObjectRef::LibraryObject { definition, local };
    // (object, workspace, tab or what is selected)
    let cases: Vec<(ObjectRef, Workspace, &str)> = vec![
        (ObjectRef::Instance { id: r1 }, Workspace::Schematic, "R1"),
        (
            ObjectRef::Terminal {
                endpoint: Endpoint {
                    instance: r1,
                    terminal: TerminalId(1),
                },
            },
            Workspace::Schematic,
            "R1",
        ),
        (
            ObjectRef::Occurrence { id: occurrence.id },
            Workspace::Schematic,
            "R1",
        ),
        (
            ObjectRef::Unit {
                instance: r1,
                unit: occurrence.unit,
            },
            Workspace::Schematic,
            "R1",
        ),
        (
            ObjectRef::Property {
                instance: r1,
                field: ids.component,
            },
            Workspace::Schematic,
            "R1",
        ),
        (ObjectRef::Net { id: net }, Workspace::Schematic, "net"),
        (ObjectRef::Pad { instance: r1, pad }, Workspace::Pcb, "R1"),
        (ObjectRef::Track { id: track }, Workspace::Pcb, "track"),
        (ObjectRef::Board, Workspace::Pcb, "board"),
        (
            ObjectRef::Definition { id: ids.component },
            Workspace::Part,
            "details",
        ),
        (
            ObjectRef::Definition { id: ids.symbol },
            Workspace::Part,
            "symbol",
        ),
        (local(ids.component, terminal.0), Workspace::Part, "symbol"),
        (
            ObjectRef::Definition { id: ids.footprint },
            Workspace::Part,
            "footprint",
        ),
        (
            local(ids.footprint, footprint_pad.0),
            Workspace::Part,
            "footprint",
        ),
        (
            ObjectRef::Definition { id: ids.binding },
            Workspace::Part,
            "mapping",
        ),
        (
            local(ids.package, package_terminal.0),
            Workspace::Part,
            "mapping",
        ),
        (
            ObjectRef::Definition { id: ids.package },
            Workspace::Part,
            "3d",
        ),
    ];
    for (object, expected, what) in cases {
        let mut part = crate::part_editor::PartEditor::default();
        let mut schematic = crate::schematic_editor::SchematicEditor::default();
        let mut pcb = crate::pcb_editor::PcbEditor::default();
        let shown = {
            let mut editors = Editors {
                part: &mut part,
                schematic: &mut schematic,
                pcb: &mut pcb,
            };
            route(&mut editors, &engine, &[object], expected)
        };
        assert_eq!(shown, Some(expected), "{object:?}");
        match (expected, what) {
            (Workspace::Schematic, "net") => {
                assert_eq!(schematic.selected_net(&engine), Some(net), "{object:?}");
            }
            (Workspace::Schematic, _) => {
                assert_eq!(schematic.selected_instance(), Some(r1), "{object:?}");
            }
            (Workspace::Pcb, "track") => assert_eq!(pcb.selected_track(), Some(track)),
            (Workspace::Pcb, "board") => {
                assert_eq!(pcb.selected_instance(), None);
                assert!(pcb.has_frame_request(), "the board is framed");
            }
            (Workspace::Pcb, _) => assert_eq!(pcb.selected_instance(), Some(r1), "{object:?}"),
            (Workspace::Part, tab) => {
                let (shown, selected) = part.located();
                assert_eq!(shown, tab, "{object:?}");
                // A definition is its tab's subject; its objects are selected.
                if matches!(object, ObjectRef::LibraryObject { .. }) {
                    assert!(selected, "{object:?}");
                }
            }
        }
    }
    Ok(())
}

/// A clearance issue between two parts selects both and frames them, at a
/// zoom that keeps the parts and their neighbours on screen.
#[test]
fn a_two_part_issue_selects_and_frames_both() -> Fallible<()> {
    let engine = Engine::demo()?;
    let project = engine.project();
    let id = |d: &str| {
        project
            .instance_by_designator(d)
            .map(|i| i.id)
            .ok_or_else(|| d.to_owned())
    };
    let (r1, r2) = (id("R1")?, id("R2")?);
    let mut pcb = crate::pcb_editor::PcbEditor::default();
    let refs = [
        ObjectRef::Instance { id: r1 },
        ObjectRef::Instance { id: r2 },
    ];
    assert!(Locate::locate(&mut pcb, &engine, &refs));
    assert_eq!(pcb.selected_instance(), Some(r1));
    assert!(pcb.is_located(r2), "the second part is selected too");
    Ok(())
}

/// e2e UX run 2 finding 1: an unconnected pin's row offers Mark no-connect,
/// one typed `instance.set_no_connect` that clears the issue and one undo
/// restores; a wired no-connect pin's row offers Clear no-connect.
#[test]
fn an_unconnected_pin_row_marks_it_no_connect_with_one_undo() -> Fallible<()> {
    use sparksmith_core::instances::NewInstance;
    use sparksmith_core::schematic::SchematicCommand;
    use sparksmith_core::{Endpoint, InstanceCommand, UnitId};
    let mut engine = Engine::demo()?;
    let first = engine.project().instances[0].clone();
    let place = |engine: &mut Engine, name: &str, at: [f64; 2]| -> Fallible<Id> {
        engine.apply(
            engine.revision(),
            Operation::Instance(InstanceCommand::Place(NewInstance {
                sheet: None,
                component: first.component,
                designator: Some(name.into()),
                properties: vec![],
                representation: Some(first.representation),
                unit: Some(UnitId(1)),
                position: Some(crate::schematic_editor::pt(at)),
                physical: None,
            })),
        )?;
        Ok(engine
            .project()
            .instance_by_designator(name)
            .map(|i| i.id)
            .ok_or("placed")?)
    };
    let r90 = place(&mut engine, "R90", [0.0, -400.0])?;
    let pin = |id, t| Endpoint {
        instance: id,
        terminal: TerminalId(t),
    };
    let row_of = |engine: &Engine, code: &str| -> Fallible<Option<IssueRow>> {
        Ok(report(engine, IssueScope::All)?
            .rows
            .iter()
            .find(|r| {
                r.group.code == code
                    && r.objects().any(
                        |o| matches!(o, ObjectRef::Terminal { endpoint } if *endpoint == pin(r90, 1)),
                    )
            })
            .cloned())
    };
    let row = row_of(&engine, "instance.terminal_unaccounted")?.ok_or("no unconnected row")?;
    let Some(Fix::Apply {
        label, operation, ..
    }) = fix(&row)
    else {
        return Err("no Mark no-connect".into());
    };
    assert_eq!(label, "Mark no-connect");
    let before = engine.document().clone();
    engine.apply(engine.revision(), *operation)?;
    assert!(row_of(&engine, "instance.terminal_unaccounted")?.is_none());
    engine.undo()?;
    assert_eq!(engine.document(), &before);

    // Marked, then wired: the row clears the mark.
    let Some(Fix::Apply { operation, .. }) = fix(&row) else {
        return Err("no fix".into());
    };
    engine.apply(engine.revision(), *operation)?;
    let r91 = place(&mut engine, "R91", [40.0, -400.0])?;
    engine.apply(
        engine.revision(),
        Operation::Schematic(SchematicCommand::Connect {
            from: pin(r90, 1).into(),
            to: pin(r91, 2).into(),
        }),
    )?;
    let row = row_of(&engine, "instance.no_connect_connected")?.ok_or("no connected row")?;
    let Some(Fix::Apply {
        label, operation, ..
    }) = fix(&row)
    else {
        return Err("no Clear no-connect".into());
    };
    assert_eq!(label, "Clear no-connect");
    engine.apply(engine.revision(), *operation)?;
    assert!(row_of(&engine, "instance.no_connect_connected")?.is_none());
    Ok(())
}

/// A row's right-click menu offers the row's own Locate and Fix: a click on
/// each sends the request the row's own buttons send; nothing is applied.
#[test]
fn a_rows_right_click_menu_offers_locate_and_its_fix() -> Fallible<()> {
    let engine = Engine::demo()?;
    let all = report(&engine, IssueScope::All)?;
    let group = groups(&all, None)
        .into_iter()
        .find(|g| all.rows[g.rows[0]].group.code == "instance.terminal_unaccounted")
        .ok_or("no unconnected group")?;
    let row = &all.rows[group.rows[0]];
    let labels: Vec<String> = row_menu(row)
        .into_iter()
        .flatten()
        .map(|e| e.label)
        .collect();
    assert_eq!(labels, ["Locate", "Mark no-connect"]);

    let mut surface = Surface {
        scope: Scope::All,
        ..Default::default()
    };
    surface.open();
    if !surface.is_open(&group) {
        surface.toggled.insert(group.key.clone());
    }
    let mut h = Harness::new();
    let (_, painted) = h.frame(Vec::new(), |ui| {
        surface.card(ui, &engine, Workspace::Schematic, &[])
    });
    let title = at(&painted, &row.title).ok_or("row title")?.center();
    let revision = engine.revision();
    let right_click = |h: &mut Harness, surface: &mut Surface| {
        let button = |pressed| Event::PointerButton {
            pos: title,
            button: PointerButton::Secondary,
            pressed,
            modifiers: Default::default(),
        };
        for events in [
            vec![Event::PointerMoved(title)],
            vec![button(true)],
            vec![button(false)],
        ] {
            let (request, _) = h.frame(events, |ui| {
                surface.card(ui, &engine, Workspace::Schematic, &[])
            });
            assert!(request.is_none(), "a right-click alone requests nothing");
        }
        // The menu's first frame measures it; the next shows it.
        h.frame(Vec::new(), |ui| {
            surface.card(ui, &engine, Workspace::Schematic, &[])
        });
        h.frame(Vec::new(), |ui| {
            surface.card(ui, &engine, Workspace::Schematic, &[])
        })
        .1
    };
    let painted = right_click(&mut h, &mut surface);
    // The menu's row: painted last, on top (the hovered row shows its own
    // Fix button too).
    let fix_row = painted
        .iter()
        .rfind(|(t, _)| t == "Mark no-connect")
        .map(|(_, r)| r.center())
        .ok_or("the Fix row")?;
    let request = h.click(fix_row, |ui| {
        surface.card(ui, &engine, Workspace::Schematic, &[])
    });
    assert!(
        matches!(
            request,
            Some(Request::Fix(Fix::Apply {
                label: "Mark no-connect",
                ..
            }))
        ),
        "{request:?}"
    );
    let painted = right_click(&mut h, &mut surface);
    let locate = at(&painted, "Locate").ok_or("the Locate row")?.center();
    let request = h.click(locate, |ui| {
        surface.card(ui, &engine, Workspace::Schematic, &[])
    });
    assert!(
        matches!(request, Some(Request::Locate { .. })),
        "{request:?}"
    );
    assert_eq!(engine.revision(), revision, "nothing was applied");
    Ok(())
}

/// In a column as narrow as at an 800 × 560 window and at any height, no
/// two of the card's painted texts overlap: the footer is as tall as its
/// wrapped coverage note, and a short card gives the list no room before
/// anything is painted over the toolbar.
#[test]
fn the_card_never_paints_over_itself_in_a_small_column() -> Fallible<()> {
    let engine = Engine::demo()?;
    let mut surface = Surface::default();
    surface.open();
    surface.scope = Scope::Selection;
    let h = Harness::new();
    for height in (60..=320).step_by(20) {
        let column = Rect::from_min_size(pos2(100.0, 40.0), vec2(220.0, height as f32));
        let mut shown = Vec::new();
        for _ in 0..3 {
            let output = crate::test_frame::run(
                &h.ctx,
                RawInput {
                    screen_rect: Some(Rect::from_min_size(Pos2::ZERO, vec2(420.0, 900.0))),
                    ..Default::default()
                },
                |ui| {
                    let mut child = ui.new_child(UiBuilder::new().max_rect(column));
                    child.set_max_width(column.width());
                    surface.card(&mut child, &engine, Workspace::Pcb, &[]);
                },
            );
            shown = output
                .shapes
                .iter()
                .filter_map(|c| match &c.shape {
                    egui::Shape::Text(t) => {
                        let rect = t
                            .galley
                            .rect
                            .translate(t.pos.to_vec2())
                            .intersect(c.clip_rect);
                        (rect.is_positive() && !t.galley.text().trim().is_empty())
                            .then(|| (t.galley.text().to_owned(), rect))
                    }
                    _ => None,
                })
                .collect::<Vec<_>>();
        }
        assert!(
            shown.iter().any(|(t, _)| t == "Selection"),
            "at {height}: {shown:?}"
        );
        for (i, (a, ra)) in shown.iter().enumerate() {
            for (b, rb) in &shown[i + 1..] {
                assert!(
                    !ra.shrink(0.5).intersects(rb.shrink(0.5)),
                    "at {height}: {a:?} {ra:?} overlaps {b:?} {rb:?}"
                );
            }
        }
    }
    Ok(())
}

/// A click on a folded group's header opens it and lists its rows.
#[test]
fn a_header_click_opens_a_folded_group() -> Fallible<()> {
    let engine = Engine::demo()?;
    let schematic = report(
        &engine,
        IssueScope::Area {
            area: IssueArea::Schematic,
        },
    )?;
    let group = groups(&schematic, None)
        .into_iter()
        .find(|g| !opens_by_default(g.level))
        .ok_or("a group that starts folded")?;
    let row = &schematic.rows[group.rows[0]];
    let mut surface = Surface::default();
    surface.open();
    let mut h = Harness::new();
    let (_, painted) = h.frame(Vec::new(), |ui| {
        surface.card(ui, &engine, Workspace::Schematic, &[])
    });
    assert!(at(&painted, &row.title).is_none(), "folded at first");
    let header = at(&painted, &group.title.to_uppercase()).ok_or("the header")?;
    h.click(header.center(), |ui| {
        surface.card(ui, &engine, Workspace::Schematic, &[])
    });
    let (_, painted) = h.frame(Vec::new(), |ui| {
        surface.card(ui, &engine, Workspace::Schematic, &[])
    });
    assert!(at(&painted, &row.title).is_some(), "{painted:?}");
    Ok(())
}

fn key(key: egui::Key) -> Event {
    Event::Key {
        key,
        physical_key: None,
        pressed: true,
        repeat: false,
        modifiers: Default::default(),
    }
}

/// A waiver a project saved before its finding could not be waived counts
/// for nothing, so Issues does not list it as waived; the others stay.
#[test]
fn a_saved_waiver_of_what_cannot_be_waived_is_not_listed() -> Fallible<()> {
    let mut file = Engine::demo()?.to_file();
    let keys = [
        "board.clearance []",
        "board.overlap []",
        "board.shape_invalid []",
        "fabrication.slot_unroutable.3 []",
        "fill.stale []",
    ];
    file.project.production.waivers = keys
        .iter()
        .map(|key| sparksmith_core::model::production::Waiver {
            key: (*key).into(),
            reason: String::new(),
            accepted: Vec::new(),
            footprints: Vec::new(),
            given_for: None,
        })
        .collect();
    let engine = Engine::from_file(file)?;
    assert_eq!(engine.project().production.waivers.len(), keys.len());
    assert_eq!(waived_rows(&engine, None).keys, [keys[0]]);
    Ok(())
}

/// Inline waive in the card: Waive… opens a reason field under the row,
/// Enter asks for one `fabrication.waive` with the key of every finding
/// the row merges; applied, the row leaves the open list for Waived, whose
/// Restore asks for `fabrication.unwaive` and brings it back.
#[test]
fn a_waived_row_moves_to_waived_and_restore_brings_it_back() -> Fallible<()> {
    let mut engine = Engine::demo()?;
    let all = report(&engine, IssueScope::All)?;
    let listed = groups(&all, None);
    let (group, row) = listed
        .iter()
        .find_map(|g| {
            g.rows
                .iter()
                .map(|&i| &all.rows[i])
                .find(|r| waivable(r))
                .map(|r| (g.key.clone(), r.clone()))
        })
        .ok_or("the demo has a waivable issue")?;
    let mut surface = Surface {
        scope: Scope::All,
        ..Default::default()
    };
    surface.open();
    // Only the row's group open, so the row and Waived both show.
    for g in &listed {
        if (g.key == group) != surface.is_open(g) {
            surface.toggled.insert(g.key.clone());
        }
    }
    let mut h = Harness::new();
    let (_, painted) = h.frame(Vec::new(), |ui| {
        surface.card(ui, &engine, Workspace::Pcb, &[])
    });
    let title = at(&painted, &row.title).ok_or("row title")?;
    h.frame(vec![Event::PointerMoved(title.center())], |ui| {
        surface.card(ui, &engine, Workspace::Pcb, &[])
    });
    let (_, painted) = h.frame(Vec::new(), |ui| {
        surface.card(ui, &engine, Workspace::Pcb, &[])
    });
    let waive = at(&painted, "Waive\u{2026}").ok_or("Waive… on the hovered row")?;
    h.click(waive.center(), |ui| {
        surface.card(ui, &engine, Workspace::Pcb, &[])
    });
    h.frame(Vec::new(), |ui| {
        surface.card(ui, &engine, Workspace::Pcb, &[])
    });
    h.frame(
        vec![Event::Text("Accepted for the prototype".into())],
        |ui| surface.card(ui, &engine, Workspace::Pcb, &[]),
    );
    let (request, _) = h.frame(vec![key(egui::Key::Enter)], |ui| {
        surface.card(ui, &engine, Workspace::Pcb, &[])
    });
    let Some(Request::Fix(Fix::Apply { operation, .. })) = request else {
        return Err(format!("expected the waive, got {request:?}").into());
    };
    let Operation::Fabrication(FabricationCommand::Waive { keys, reason, .. }) = *operation.clone()
    else {
        return Err(format!("expected fabrication.waive, got {operation:?}").into());
    };
    assert_eq!(reason, "Accepted for the prototype");
    assert_eq!(keys, waiver_keys(&row));
    assert!(!keys.is_empty());
    engine.apply(engine.revision(), *operation)?;
    for key in &keys {
        assert!(engine.project().production.waiver(key).is_some(), "{key}");
    }
    let key = row_key(&row);
    assert!(
        !report(&engine, IssueScope::All)?
            .rows
            .iter()
            .any(|r| row_key(r) == key),
        "the row left the open list"
    );
    h.frame(Vec::new(), |ui| {
        surface.card(ui, &engine, Workspace::Pcb, &[])
    });
    let (_, painted) = h.frame(Vec::new(), |ui| {
        surface.card(ui, &engine, Workspace::Pcb, &[])
    });
    assert!(at(&painted, "WAIVED").is_some(), "{painted:?}");
    let waived = waived_rows(&engine, None);
    let at_waived = waived
        .keys
        .iter()
        .position(|k| *k == keys[0])
        .ok_or("the waiver is listed")?;
    let name = &waived.views[at_waived].name;
    let entry = at(&painted, name).ok_or("the waived entry")?;
    h.frame(vec![Event::PointerMoved(entry.center())], |ui| {
        surface.card(ui, &engine, Workspace::Pcb, &[])
    });
    let (_, painted) = h.frame(Vec::new(), |ui| {
        surface.card(ui, &engine, Workspace::Pcb, &[])
    });
    let restore = at(&painted, "Restore").ok_or("Restore on the hovered entry")?;
    let request = h.click(restore.center(), |ui| {
        surface.card(ui, &engine, Workspace::Pcb, &[])
    });
    let Some(Request::Fix(Fix::Apply { operation, .. })) = request else {
        return Err(format!("expected Restore, got {request:?}").into());
    };
    assert!(
        matches!(&*operation, Operation::Fabrication(FabricationCommand::Unwaive { key }) if *key == keys[0]),
        "{operation:?}"
    );
    engine.apply(engine.revision(), *operation)?;
    assert!(engine.project().production.waiver(&keys[0]).is_none());
    if keys.len() == 1 {
        assert!(
            report(&engine, IssueScope::All)?
                .rows
                .iter()
                .any(|r| row_key(r) == key),
            "the row is back in the open list"
        );
    }
    Ok(())
}

/// The cached answer is reused for the same document and check settings,
/// and the one report of every area and its projection are computed again when only the settings change (the impedance
/// tolerance in Settings takes no revision).
#[test]
fn a_check_settings_change_recomputes_the_cached_issues() -> Fallible<()> {
    let mut engine = Engine::showcase()?;
    // Without a worker the reports are made on this thread.
    let mut reports = crate::issue_reports::Reports::default();
    let mut slot = Slot::default();
    let all = reports.latest(&engine);
    let first = slot.get(&engine, &all, IssueScope::All);
    let all = reports.latest(&engine);
    let again = slot.get(&engine, &all, IssueScope::All);
    let same = |a: &Answer, b: &Answer| match (a, b) {
        (Answer::Report(a), Answer::Report(b)) => Arc::ptr_eq(a, b),
        _ => false,
    };
    assert!(same(&first, &again), "cached");
    engine.set_check_settings(sparksmith_core::layout::CheckSettings {
        impedance_tolerance: Some(10.0),
    })?;
    let all = reports.latest(&engine);
    let after = slot.get(&engine, &all, IssueScope::All);
    assert!(matches!(after, Answer::Report(_)));
    assert!(
        !same(&first, &after),
        "computed again under the new settings"
    );
    Ok(())
}

/// The test prototype as `id` of `fabricator`, its via annular ring
/// minimum `ring` (its default via keeping it).
fn ring_profile(
    id: &str,
    fabricator: &str,
    ring: f64,
) -> Fallible<sparksmith_core::rules::RuleProfile> {
    use sparksmith_core::rules::{RuleEntry, RuleKey, RuleValue};
    let mut p = sparksmith_core::rules::fixtures::prototype()?;
    p.id = id.into();
    p.name = format!("Profile {id}");
    p.fabricator = Some(fabricator.into());
    p.set(
        RuleKey::ViaDiameterDefault,
        RuleEntry::value(
            RuleValue::Length(sparksmith_core::units::Nm::from_mm_f64_rounded(
                0.3 + 2.0 * ring + 0.1,
            )?),
            "Invented",
        ),
    )?;
    p.set(
        RuleKey::ViaAnnularRingMin,
        RuleEntry::value(
            RuleValue::Length(sparksmith_core::units::Nm::from_mm_f64_rounded(ring)?),
            "Invented row: via ring",
        ),
    )?;
    Ok(p)
}

/// A row the board needs more of its fab profile for says what it needs
/// in its details, offers no Waive…, and its Fix switches to the first
/// installed profile that allows the board, as one rules edit.
#[test]
fn a_profile_limited_row_says_what_it_needs_and_offers_the_switch() -> Fallible<()> {
    let tmp = tempfile::tempdir()?;
    let library = sparksmith_io::rule_profiles::ProfileLibrary::new(
        tmp.path().join("fab-profiles"),
        sparksmith_io::shipped::ShippedLibrary::locate()?,
    );
    let relaxed = ring_profile("relaxed", "fab-a", 0.1)?;
    library.create(&relaxed)?;
    let mut engine = Engine::showcase()?;
    engine.apply(
        engine.revision(),
        Operation::Rules(sparksmith_core::rules::RulesCommand::set_profile(
            ring_profile("strict", "fab-a", 0.25)?,
            false,
        )),
    )?;
    let all = report(&engine, IssueScope::All)?;
    let (group, row) = groups(&all, None)
        .iter()
        .find_map(|g| {
            g.rows
                .iter()
                .map(|&i| &all.rows[i])
                .find(|r| !r.needs.is_empty())
                .map(|r| (g.key.clone(), r.clone()))
        })
        .ok_or("a row needs more of the profile")?;
    assert!(!waivable(&row), "never waived");
    let mut surface = Surface {
        scope: Scope::All,
        ..Default::default()
    };
    surface.suggestions.library = Some(library);
    surface.open();
    for g in &groups(&all, None) {
        if (g.key == group) != surface.is_open(g) {
            surface.toggled.insert(g.key.clone());
        }
    }
    surface.open.insert(RowKey::of(row_key(&row)));
    let mut h = Harness::new();
    let ctx = h.ctx.clone();
    surface
        .suggestions
        .wait(&ctx, &engine)
        .ok_or("the suggestions arrive")?;
    h.frame(Vec::new(), |ui| {
        surface.card(ui, &engine, Workspace::Pcb, &[])
    });
    let (_, painted) = h.frame(Vec::new(), |ui| {
        surface.card(ui, &engine, Workspace::Pcb, &[])
    });
    assert!(
        painted
            .iter()
            .any(|(t, _)| t.starts_with("Needs min via annular ring")),
        "{painted:?}"
    );
    let title = at(&painted, &row.title).ok_or("row title")?;
    h.frame(vec![Event::PointerMoved(title.center())], |ui| {
        surface.card(ui, &engine, Workspace::Pcb, &[])
    });
    let (_, painted) = h.frame(Vec::new(), |ui| {
        surface.card(ui, &engine, Workspace::Pcb, &[])
    });
    assert!(at(&painted, "Waive\u{2026}").is_none(), "{painted:?}");
    let switch = at(&painted, "Switch to Profile relaxed").ok_or("the switch")?;
    let request = h.click(switch.center(), |ui| {
        surface.card(ui, &engine, Workspace::Pcb, &[])
    });
    let Some(Request::Fix(Fix::Switch { operation, .. })) = request else {
        return Err(format!("expected the switch, got {request:?}").into());
    };
    engine.apply(engine.revision(), *operation)?;
    assert_eq!(
        engine
            .project()
            .rules
            .profile
            .as_ref()
            .map(|p| p.id.as_str()),
        Some("relaxed")
    );
    assert!(
        report(&engine, IssueScope::All)?
            .rows
            .iter()
            .all(|r| r.needs.is_empty()),
        "the switch clears every need"
    );
    Ok(())
}

/// GUI check 1, section 3: a board without a fab profile never shows a
/// passed "No issues"; the bar and the empty list name the missing profile,
/// and the list says where to choose one.
#[test]
fn a_board_without_a_profile_is_not_shown_as_passed() -> Fallible<()> {
    let passed = |engine: &Engine, workspace| {
        let mut surface = Surface::default();
        surface.open();
        let mut h = Harness::new();
        let (_, painted) = h.frame(Vec::new(), |ui| surface.card(ui, engine, workspace, &[]));
        painted.into_iter().map(|(t, _)| t).collect::<Vec<_>>()
    };
    let mut file = Engine::profiled()?.to_file();
    file.project.rules = Default::default();
    let engine = Engine::from_file(file)?;
    let shown = passed(&engine, Workspace::Pcb);
    assert!(shown.iter().any(|t| t == NO_PROFILE), "{shown:?}");
    assert!(shown.iter().any(|t| t == CHOOSE_PROFILE), "{shown:?}");
    assert!(!shown.iter().any(|t| t == "No issues"), "{shown:?}");
    // With a profile, and where no board rule is checked, nothing changes.
    let profiled = passed(&Engine::profiled()?, Workspace::Pcb);
    assert!(
        !profiled
            .iter()
            .any(|t| t == NO_PROFILE || t == CHOOSE_PROFILE),
        "{profiled:?}"
    );
    let schematic = passed(&engine, Workspace::Schematic);
    assert!(schematic.iter().any(|t| t == "No issues"), "{schematic:?}");
    Ok(())
}

/// The Waived list shows what each waiver accepted, and that one whose
/// finding is open again no longer holds.
#[test]
fn the_waived_list_shows_the_accepted_value() {
    use sparksmith_core::diagnostics::{Measured, Unit};
    let waiver = |accepted, reason: &str| sparksmith_core::model::production::Waiver {
        key: "board.clearance []".into(),
        reason: reason.into(),
        accepted,
        footprints: Vec::new(),
        given_for: None,
    };
    let number = vec![Measured::at_least(0.15, 0.2, Unit::Mm, 0.0)];
    assert_eq!(
        waived_reason(&waiver(number.clone(), "taken"), false),
        "Accepted: 0.15 mm, needs at least 0.2 mm \u{b7} taken"
    );
    assert_eq!(
        waived_reason(&waiver(number, ""), true),
        "No longer holds \u{b7} Accepted: 0.15 mm, needs at least 0.2 mm"
    );
    assert_eq!(waived_reason(&waiver(Vec::new(), "taken"), false), "taken");
}

/// Run 4: a waive refused for an empty reason says why under the field as
/// a sentence ("The fabricator states nothing about this, …"), though core
/// words it after its code in lower case.
#[test]
fn a_refused_waive_s_reason_starts_with_a_capital() {
    assert_eq!(
        capitalised("the fabricator states nothing about this, so accepting it needs a reason"),
        "The fabricator states nothing about this, so accepting it needs a reason"
    );
    assert_eq!(capitalised(""), "");
    assert_eq!(capitalised("Already"), "Already");
}

/// Beta.2 QA BUG-S5-13: in the Component workspace the area scope read
/// "Component only" but listed every component's issues. It now says what
/// it lists, and the open component is the "This component" scope.
#[test]
fn the_component_scopes_say_what_they_list() {
    let labels = |w| scope_labels(w).map(|(scope, label)| (scope, label));
    assert_eq!(
        labels(Workspace::Part),
        [
            (Scope::Workspace, "All components".to_owned()),
            (Scope::All, "Whole project".to_owned()),
            (Scope::Selection, "This component".to_owned()),
        ]
    );
    assert_eq!(labels(Workspace::Pcb)[0].1, "PCB only");
    assert!(
        scope_labels(Workspace::Part)
            .iter()
            .all(|(_, l)| l != "Component only")
    );
}

/// Beta.2 QA S1-10 (P1-9): the Issues ribbon toggle and canvas badge include
/// blocking errors in other workspaces (e.g. Schematic) so their error count
/// reconciles with Production check rather than undercounting.
#[test]
fn ribbon_toggle_includes_blocking_errors_elsewhere() -> Fallible<()> {
    let engine = Engine::demo()?;
    let pcb_report = report(
        &engine,
        IssueScope::Area {
            area: area(Workspace::Pcb),
        },
    )?;
    let elsewhere_blocking: usize = pcb_report.elsewhere.iter().map(|a| a.blocking).sum();
    let mut surface = Surface::default();
    let toggle = surface.ribbon_toggle(&engine, Workspace::Pcb);
    let counts = toggle.counts.ok_or("expected counted ribbon toggle")?;
    assert_eq!(
        counts.error,
        pcb_report.counts.error + elsewhere_blocking,
        "ribbon Issues badge must include blocking errors from other workspaces"
    );
    Ok(())
}
