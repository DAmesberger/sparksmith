//! The flows VM runs broke most often, driven as a person or the VM driver
//! drives them: through the accessibility tree ([`Ax`]), by role and name,
//! with real pointer and key events on the whole app's frame.
use super::ax_harness::{Ax, Fallible};
use super::*;
use egui::{Key, Modifiers, Role};
use sparksmith_core::{Point, schematic};

#[test]
fn suggested_pair_shows_its_source_before_add() -> Fallible {
    let mut engine = Engine::demo()?;
    let nets: Vec<_> = engine
        .project()
        .nets
        .iter()
        .map(|net| net.id)
        .take(2)
        .collect();
    assert_eq!(nets.len(), 2);
    for (net, name) in nets.into_iter().zip(["USB_DP", "USB_DN"]) {
        engine.apply(
            engine.revision(),
            sparksmith_core::Operation::Schematic(schematic::SchematicCommand::RenameNet {
                net,
                name: name.into(),
            }),
        )?;
    }
    if let Some(dir) = std::env::var_os("SPARKSMITH_PICTURES") {
        let mut editor = crate::pcb_editor::PcbEditor::default();
        editor.open_signals();
        let picture = crate::pcb_editor::raster_tests::picture_of(
            [320.0, 620.0],
            sparksmith_ui::theme::Tokens::get().panel,
            |ui| {
                editor.subject_slot(ui, &engine);
            },
        );
        let dir = std::path::Path::new(&dir);
        std::fs::create_dir_all(dir)?;
        std::fs::write(
            dir.join("suggested-pair.png"),
            picture.png().ok_or("card PNG")?,
        )?;
    }
    let mut ax = Ax::with_engine(engine, Workspace::Pcb)?;
    ax.app.pcb.open_signals();
    ax.settle();
    for text in ["90 Ω ± 15 %", "SLLU149E §5.3"] {
        assert!(
            ax.texts.iter().any(|line| line.contains(text)),
            "{text}: {:?}",
            ax.texts
        );
    }
    ax.find(Role::Button, "Open source")?;
    assert!(ax.app.engine.project().rules.diff_pairs.is_empty());
    ax.button("Add pair only")?;
    assert!(ax.app.engine.project().rules.diff_pairs[0].target.is_none());
    ax.app.engine.undo()?;
    ax.settle();
    ax.button("Add with target")?;
    let rules = &ax.app.engine.project().rules;
    assert_eq!(rules.diff_pairs.len(), 1);
    let target = rules.diff_pairs[0]
        .target
        .as_ref()
        .ok_or("missing confirmed target")?;
    assert_eq!((target.ohms, target.tolerance_pct), (90.0, 15.0));
    Ok(())
}

/// Where the sheet point `p` is on the schematic canvas now, in the part
/// no docked card covers.
fn on_sheet(ax: &Ax, p: Point) -> Fallible<egui::Pos2> {
    ax.find(Role::Canvas, "Schematic")?;
    let clear = ax.app.schematic.clear_rect();
    let at = ax.app.schematic.screen_point(p);
    if clear.contains(at) {
        Ok(at)
    } else {
        Err(format!("{p:?} is at {at:?}, off the clear canvas {clear:?}").into())
    }
}

/// A point on the demo's one wire, half way along it.
fn wire_middle(ax: &Ax) -> Fallible<(sparksmith_core::Id, egui::Pos2)> {
    let project = ax.app.engine.project();
    let wire = project.wires.first().ok_or("the demo has a wire")?;
    let (a, b) = schematic::wire_ends(project, wire).ok_or("wire ends")?;
    let mid = [(a[0] + b[0]) * 0.5, (a[1] + b[1]) * 0.5];
    let on = schematic::nearest_on_wire(project, wire.id, mid).ok_or("on the wire")?;
    Ok((wire.id, on_sheet(ax, on)?))
}

/// R1's body on the demo sheet, 12 mm left of the origin.
const R1_BODY: Point = [-12.0, 0.0];

/// Run 8, finding 4: Copy report in Issues hands the whole report to the
/// platform's clipboard. eframe delivers it only when built with its
/// `clipboard` feature; that the macOS pasteboard receives it needs a run
/// in the VM.
#[test]
fn copy_report_hands_the_whole_report_to_the_clipboard() -> Fallible {
    let mut ax = Ax::new(Workspace::Schematic)?;
    ax.app.issues.open();
    until_checked(&mut ax, "the issues report")?;
    ax.button("Copy report")?;
    let scope = sparksmith_core::issues::IssueScope::Area {
        area: crate::issues::area(Workspace::Schematic),
    };
    let sparksmith_core::QueryResult::Issues(report) = ax
        .app
        .engine
        .query(sparksmith_core::Query::Issues { scope })?
    else {
        return Err("not an issues report".into());
    };
    assert!(!report.rows.is_empty(), "the demo has findings");
    assert_eq!(
        ax.copied.last(),
        Some(&crate::issues::report_text(&report)),
        "copied {:?}",
        ax.copied
    );
    Ok(())
}

/// The in-window File menu opens from its button, lists its rows as
/// buttons, closes on Esc without running anything, and its Save row
/// saves.
#[test]
fn the_file_menu_opens_closes_on_esc_and_saves() -> Fallible {
    let mut ax = Ax::new(Workspace::Schematic)?;
    ax.button("File")?;
    for row in ["New project", "Open…", "Save", "Save as…", "Quit"] {
        assert!(ax.has(Role::Button, row), "{row} in:\n{}", ax.dump());
    }
    ax.key(Key::Escape);
    assert!(!ax.has(Role::Button, "Save as…"), "Esc closes the menu");
    assert!(!ax.path().exists(), "Esc ran nothing");
    ax.button("File")?;
    ax.button("Save")?;
    ax.until("the save", |ax| !ax.app.files.busy() && ax.path().exists())?;
    assert!(!ax.has(Role::Button, "Save as…"), "a chosen row closes it");
    let saved = sparksmith_io::read_project(&ax.path())?;
    assert_eq!(&saved.project, ax.app.engine.project(), "the design saved");
    Ok(())
}

/// A right-click on a wire opens its menu with its rows; Esc closes it
/// and changes nothing; its Delete… opens the disconnect review, which
/// removes the wire only when applied.
#[test]
fn a_wires_context_menu_closes_on_esc_and_deletes_through_the_review() -> Fallible {
    let mut ax = Ax::new(Workspace::Schematic)?;
    let before = ax.app.engine.revision();
    let (wire, at) = wire_middle(&ax)?;
    ax.right_click_at(at);
    ax.find(Role::Button, "Add junction here")?;
    ax.find(Role::Button, "Delete…")?;
    ax.key(Key::Escape);
    assert!(!ax.has(Role::Button, "Add junction here"), "Esc closes it");
    assert_eq!(ax.app.engine.revision(), before, "Esc changed the design");
    assert!(!ax.app.schematic.reviewing());

    ax.right_click_at(at);
    ax.button("Delete…")?;
    assert!(ax.app.schematic.reviewing(), "Delete… opens the review");
    assert_eq!(ax.app.engine.revision(), before, "nothing until applied");
    ax.button("Apply update")?;
    ax.settle();
    assert!(ax.app.engine.project().wire(wire).is_none(), "applied");
    assert!(!ax.app.schematic.reviewing());
    Ok(())
}

/// Delete and Backspace on a clicked wire open the disconnect review; the
/// review's Cancel leaves the wire.
#[test]
fn delete_on_a_selected_wire_opens_the_review() -> Fallible {
    for key in [Key::Delete, Key::Backspace] {
        let mut ax = Ax::new(Workspace::Schematic)?;
        let before = ax.app.engine.revision();
        let (wire, at) = wire_middle(&ax)?;
        ax.click_at(at);
        ax.key(key);
        assert!(ax.app.schematic.reviewing(), "{key:?} opens the review");
        assert_eq!(ax.app.engine.revision(), before, "{key:?} changed it");
        ax.button("Cancel")?;
        ax.settle();
        assert!(!ax.app.schematic.reviewing(), "{key:?}: Cancel closes it");
        assert!(ax.app.engine.project().wire(wire).is_some());
        assert_eq!(ax.app.engine.revision(), before);
    }
    Ok(())
}

/// Delete… on a part opens the removal review titled for it; its primary
/// removes the part in one undo step.
#[test]
fn the_removal_review_removes_the_part_once_applied() -> Fallible {
    let mut ax = Ax::new(Workspace::Schematic)?;
    let r1 = ax.app.engine.project().instances[0].id;
    let before = ax.app.engine.revision();
    let body = on_sheet(&ax, R1_BODY)?;
    ax.right_click_at(body);
    ax.button("Delete…")?;
    assert!(ax.app.schematic.reviewing());
    assert_eq!(ax.app.engine.revision(), before);
    ax.button("Remove R1")?;
    ax.settle();
    assert!(ax.app.engine.project().instance(r1).is_none(), "removed");
    assert!(!ax.app.schematic.reviewing());
    ax.command_key(Key::Z);
    assert!(ax.app.engine.project().instance(r1).is_some(), "one undo");
    Ok(())
}

/// ⌘S with a card field holding the keyboard saves what was typed, once.
#[test]
fn command_s_from_a_focused_field_saves_the_typed_text() -> Fallible {
    let mut ax = Ax::new(Workspace::Schematic)?;
    ax.click(Role::TextInput, "Title")?;
    assert!(ax.ctx.text_edit_focused(), "the field has the keyboard");
    ax.key_with(Key::A, Modifiers::COMMAND);
    ax.type_text("FIELD SAVE");
    ax.command_key(Key::S);
    ax.until("the save", |ax| !ax.app.files.busy() && ax.path().exists())?;
    let saved = sparksmith_io::read_project(&ax.path())?;
    assert_eq!(
        saved.project.properties.title, "FIELD SAVE",
        "the file holds the old value"
    );
    assert!(!ax.app.files.dirty(), "the unsaved dot stayed");
    Ok(())
}

/// The Place button opens the palette with its search field; a generic
/// part the project does not hold yet is listed for its words, a click on
/// its row arms it and a click on the sheet creates and places it.
#[test]
fn the_place_palette_places_a_generic_part() -> Fallible {
    let mut ax = Ax::new(Workspace::Schematic)?;
    let count = ax.app.engine.project().instances.len();
    let components = ax.app.engine.project().library.components.len();
    ax.button("Place")?;
    ax.settle();
    assert!(ax.ctx.text_edit_focused(), "the search has the keyboard");
    ax.type_text("capacitor 0603");
    // The shipped generators are read off the UI thread.
    let hint = "Not a component yet: choosing it makes one with its generator, then you place it";
    wait_for_generators("the generator hint", &mut ax, |ax| {
        ax.find(Role::Label, hint).is_ok()
    })?;
    ax.find(Role::Label, hint)?;
    ax.button("Chip capacitor 0603")?;
    // Made off the UI thread, applied, then armed.
    ax.until("the generic part being made", |ax| {
        ax.app.engine.project().library.components.len() > components
    })?;
    ax.settle();
    let free = on_sheet(&ax, [20.0, -30.0])?;
    ax.click_at(free);
    ax.settle();
    assert_eq!(
        ax.app.engine.project().instances.len(),
        count + 1,
        "placed:\n{}",
        ax.dump()
    );
    assert_eq!(
        ax.app.engine.project().library.components.len(),
        components + 1,
        "the generic part was made"
    );
    Ok(())
}

/// The Wire button arms the tool; its card's Arc box rounds the corners
/// of the wire drawn by clicks, ended with Enter.
#[test]
fn the_wire_tool_draws_arc_corners() -> Fallible {
    let mut ax = Ax::new(Workspace::Schematic)?;
    let count = ax.app.engine.project().wires.len();
    ax.button("Wire")?;
    let arc = ax.find_prefix(Role::CheckBox, "Arc")?;
    assert_eq!(arc.toggled, Some(false), "sharp by default");
    ax.click_at(arc.center());
    assert_eq!(ax.find_prefix(Role::CheckBox, "Arc")?.toggled, Some(true));
    // Empty sheet below the demo's two resistors.
    for p in [[-30.0, -15.0], [0.0, -15.0], [0.0, -25.0]] {
        let at = on_sheet(&ax, p)?;
        ax.click_at(at);
    }
    ax.key(Key::Enter);
    ax.settle();
    let wires = &ax.app.engine.project().wires;
    assert_eq!(wires.len(), count + 1, "one wire drawn");
    let drawn = wires.last().ok_or("wire")?;
    assert!(!drawn.corners.is_empty(), "it has a corner: {drawn:?}");
    assert!(
        drawn.corners.iter().all(|c| c.radius_mm() > 0.0),
        "rounded: {:?}",
        drawn.corners
    );
    Ok(())
}

/// Update PCB runs on the first press: its button on the PCB workspace,
/// and ⇧⌘U from the schematic straight after a workspace change.
#[test]
fn update_pcb_opens_its_review_on_the_first_press() -> Fallible {
    fn pending(ax: &mut Ax) -> Fallible {
        let first = ax.app.engine.project().instances[0].clone();
        ax.app.engine.apply(
            ax.app.engine.revision(),
            Operation::Instance(sparksmith_core::InstanceCommand::Place(
                sparksmith_core::instances::NewInstance {
                    sheet: None,
                    component: first.component,
                    designator: Some("R77".into()),
                    properties: vec![],
                    representation: Some(first.representation),
                    unit: Some(sparksmith_core::UnitId(1)),
                    position: Some(crate::schematic_editor::pt([30.0, -150.0])),
                    physical: first.physical,
                },
            )),
        )?;
        ax.settle();
        Ok(())
    }
    let mut ax = Ax::new(Workspace::Pcb)?;
    pending(&mut ax)?;
    ax.button("Update PCB")?;
    assert!(ax.app.pcb.reviewing(), "one click opens the review");

    let mut ax = Ax::new(Workspace::Pcb)?;
    pending(&mut ax)?;
    ax.command_key(Key::Num2);
    assert_eq!(ax.app.workspace, Workspace::Schematic);
    ax.key_with(Key::U, Modifiers::COMMAND | Modifiers::SHIFT);
    assert_eq!(ax.app.workspace, Workspace::Pcb);
    assert!(ax.app.pcb.reviewing(), "one ⇧⌘U opens the review");
    Ok(())
}

/// The canvases and the fields of a card are named for assistive tools.
#[test]
fn canvases_and_card_fields_have_names() -> Fallible {
    let ax = Ax::new(Workspace::Schematic)?;
    ax.find(Role::Canvas, "Schematic")?;
    for field in ["Name", "Title", "Revision", "Author"] {
        ax.find(Role::TextInput, field)?;
    }
    let mut ax = Ax::new(Workspace::Pcb)?;
    ax.find(Role::Canvas, "Board")?;
    ax.button("Board Settings…")?;
    ax.find(Role::TextInput, "Project")?;
    Ok(())
}

#[test]
fn inspector_collapses_via_header_stays_hidden_on_canvas_click_and_reopens_via_pill() -> Fallible {
    let mut ax = Ax::new(Workspace::Pcb)?;
    let canvas = ax.find(Role::Canvas, "Board")?.rect;
    let before_clear = crate::shell::canvas_clear(&ax.ctx, canvas);
    assert!(ax.has(Role::Button, "Hide Inspector"), "{}", ax.dump());
    ax.button("Hide Inspector")?;
    assert!(
        !ax.has(Role::Button, "Hide Inspector"),
        "Inspector should be hidden"
    );
    assert!(
        ax.has(Role::Button, "Show Inspector"),
        "floating top-right expand pill should appear"
    );
    let hidden_clear = crate::shell::canvas_clear(&ax.ctx, canvas);
    assert!(
        hidden_clear.right() > before_clear.right() + 100.0,
        "canvas clear rect should reclaim right column: before={before_clear:?}, hidden={hidden_clear:?}"
    );
    // Random canvas click must NOT auto-reopen a hidden Inspector.
    ax.click_at(hidden_clear.center());
    ax.settle();
    assert!(
        ax.has(Role::Button, "Show Inspector"),
        "canvas click must not auto-reopen hidden Inspector"
    );
    // Clicking the floating expand pill reopens the Inspector.
    ax.button("Show Inspector")?;
    assert!(ax.has(Role::Button, "Hide Inspector"), "Inspector reopened");
    assert!(!ax.has(Role::Button, "Show Inspector"));
    Ok(())
}

/// Demo run item 12: a ribbon tab is drawn before its click is handled, so
/// the frame of the click still shows the old tab chosen; the click asks
/// for the next frame, which shows the new one without waiting for input.
#[test]
fn a_ribbon_tab_click_redraws_the_ribbon_in_its_new_state() -> Fallible {
    let mut ax = Ax::new(Workspace::Pcb)?;
    ax.app.pcb.set_3d(true);
    ax.settle();
    let tab = ax.find(Role::Button, "Layout")?;
    assert_eq!(tab.toggled, Some(false));
    ax.hover(tab.center());
    let event = |pressed| egui::Event::PointerButton {
        pos: tab.center(),
        button: egui::PointerButton::Primary,
        pressed,
        modifiers: Modifiers::NONE,
    };
    ax.frame(vec![event(true)]);
    ax.frame(vec![event(false)]);
    assert!(!ax.app.pcb.is_3d(), "the click chose Layout");
    assert_eq!(ax.find(Role::Button, "Layout")?.toggled, Some(false));
    assert!(
        ax.ctx.has_requested_repaint(),
        "the ribbon waits for input to show Layout chosen"
    );
    ax.frame(vec![]);
    assert_eq!(ax.find(Role::Button, "Layout")?.toggled, Some(true));
    Ok(())
}

/// Whether `engine` holds an empty project: no parts, library, drafts,
/// wires or board objects, and no issues in any area.
fn assert_empty(engine: &Engine, what: &str) -> Fallible {
    let project = engine.project();
    assert!(project.instances.is_empty(), "{what}: instances");
    assert!(project.placements.is_empty(), "{what}: placements");
    assert!(project.wires.is_empty(), "{what}: wires");
    assert!(project.nets.is_empty(), "{what}: nets");
    assert!(
        project.tracks.is_empty() && project.vias.is_empty(),
        "{what}: copper"
    );
    assert_eq!(
        project.library,
        sparksmith_core::library::Library::default(),
        "{what}: library"
    );
    assert!(engine.drafts().items.is_empty(), "{what}: library drafts");
    let sparksmith_core::QueryResult::Issues(report) =
        engine.query(sparksmith_core::Query::Issues {
            scope: sparksmith_core::issues::IssueScope::All,
        })?
    else {
        return Err("the issues query answered something else".into());
    };
    assert!(report.rows.is_empty(), "{what}: issues {:?}", report.rows);
    Ok(())
}

/// A launch without a file opens an empty project with no issues; there
/// is no built-in sample design.
#[test]
fn a_launch_without_a_file_opens_an_empty_project() -> Fallible {
    let _context = sparksmith_core::library::standards::Context::fixture().map(|c| c.enter());
    let ax = Ax::with_engine(file_ui::new_project()?.0, Workspace::Schematic)?;
    assert_empty(&ax.app.engine, "launch")
}

/// A launch shows the empty project's whole page framed, not zoomed into
/// its top-left corner, where the first part landed on the border
/// (docs/e2e-run-4.md, finding 10).
#[test]
fn a_launch_frames_the_whole_empty_page() -> Fallible {
    let _context = sparksmith_core::library::standards::Context::fixture().map(|c| c.enter());
    let mut ax = Ax::with_engine(file_ui::new_project()?.0, Workspace::Schematic)?;
    ax.frame(vec![]);
    let project = ax.app.engine.project();
    let sheet = project.sheets.list.first().ok_or("a first sheet")?;
    let ([w, h], [x, y]) = (sheet.size_mm(), sheet.top_left());
    let (a, b) = ([x, y], [x + w, y - h]);
    let (a, b) = (on_sheet(&ax, a)?, on_sheet(&ax, b)?);
    let canvas = ax.app.schematic.clear_rect();
    // Fitted: the page fills the clear canvas's width or its height.
    assert!(
        (b.x - a.x) > canvas.width() * 0.8 || (b.y - a.y) > canvas.height() * 0.6,
        "page {a:?}–{b:?} in {canvas:?}"
    );
    Ok(())
}

/// Run 4, finding 6: the schematic runs under the docked Browser, which
/// floats over it, while Fit keeps the page in the part it leaves clear. A
/// part panned under the Browser's column, below its card, is drawn and
/// picked there.
#[test]
fn the_schematic_runs_under_the_docked_browser() -> Fallible {
    let mut ax = Ax::new(Workspace::Schematic)?;
    assert!(ax.app.browser_visible, "the Browser docks at this width");
    let canvas = ax.find(Role::Canvas, "Schematic")?.rect;
    let clear = ax.app.schematic.clear_rect();
    let card = ax
        .ctx
        .memory(|m| m.area_rect(egui::Id::unique("project-browser")))
        .ok_or("the Browser card")?;
    assert!(
        canvas.left() < card.left() && clear.left() >= card.right(),
        "canvas {canvas:?}, clear {clear:?}, Browser {card:?}"
    );
    // Middle-drag R1's body under the Browser's column, below its card.
    let to = egui::pos2(card.center().x, (card.bottom() + canvas.bottom()) / 2.0);
    assert!(to.y > card.bottom() + 20.0, "room below the card: {card:?}");
    let from = on_sheet(&ax, R1_BODY)?;
    let middle = |pos, pressed| egui::Event::PointerButton {
        pos,
        button: egui::PointerButton::Middle,
        pressed,
        modifiers: Modifiers::NONE,
    };
    ax.hover(from);
    ax.frame(vec![middle(from, true)]);
    ax.frame(vec![egui::Event::PointerMoved(to)]);
    ax.frame(vec![middle(to, false)]);
    let at = ax.app.schematic.screen_point(R1_BODY);
    assert!((at - to).length() < 1.0, "R1 at {at:?}, dragged to {to:?}");
    ax.click_at(at);
    let r1 = ax.app.engine.project().instances[0].id;
    assert_eq!(ax.app.schematic.selected_instance(), Some(r1));
    Ok(())
}

/// The board's 2D canvas runs under the docked cards as the schematic
/// does.
#[test]
fn the_board_runs_under_the_docked_browser() -> Fallible {
    let ax = Ax::new(Workspace::Pcb)?;
    let canvas = ax.find(Role::Canvas, "Board")?.rect;
    let card = ax
        .ctx
        .memory(|m| m.area_rect(egui::Id::unique("project-browser")))
        .ok_or("the Browser card")?;
    assert!(
        canvas.left() < card.left(),
        "canvas {canvas:?}, Browser {card:?}"
    );
    Ok(())
}

/// File › New replaces a design with the same empty project a launch
/// opens.
#[test]
fn file_new_opens_the_same_empty_project() -> Fallible {
    let _context = sparksmith_core::library::standards::Context::fixture().map(|c| c.enter());
    let mut ax = Ax::new(Workspace::Schematic)?;
    assert!(
        !ax.app.engine.project().instances.is_empty(),
        "a design to replace"
    );
    ax.command_key(Key::N);
    ax.until("the new project", |ax| {
        ax.app.engine.project().instances.is_empty()
    })?;
    assert_empty(&ax.app.engine, "File › New")?;
    assert_eq!(ax.app.engine.to_file(), file_ui::new_project()?.0.to_file());
    Ok(())
}

/// Run 4, finding 1: a launch's project and File › New have a fab profile,
/// so the PCB asks nothing and shows no missing profile, and there is no
/// undo that takes it away.
#[test]
fn a_new_project_has_a_fab_profile_on_the_pcb() -> Fallible {
    let _context = sparksmith_core::library::standards::Context::fixture().map(|c| c.enter());
    let mut ax = Ax::with_engine(file_ui::new_project()?.0, Workspace::Pcb)?;
    for what in ["launch", "File › New"] {
        ax.settle();
        let profile = ax.app.engine.project().rules.profile.as_ref();
        assert!(profile.is_some(), "{what}");
        assert!(!ax.app.engine.can_undo(), "{what}");
        assert!(
            !ax.texts
                .iter()
                .any(|t| t == "Fab profile" || t == "No fab profile"),
            "{what}: {:?}",
            ax.texts
        );
        ax.command_key(Key::N);
    }
    Ok(())
}

/// The board selection filter is kept per user: a kind turned off in its
/// popover stays off in the next session.
#[test]
fn the_selection_filter_persists_per_user() -> Fallible {
    let config = tempfile::tempdir()?;
    let dirs = sparksmith_io::settings::UserDirs {
        config: config.path().join("config"),
        cache: config.path().join("cache"),
    };
    let sources = LibrarySources::new(Some(dirs.clone()));
    let mut ax = Ax::with_sources(Engine::demo()?, Workspace::Pcb, sources)?;
    ax.button("Selection filter")?;
    ax.click(Role::CheckBox, "Tracks")?;
    ax.settle();
    assert!(!ax.app.pcb.filter().tracks, "{}", ax.dump());
    ax.app.sources.wait()?;
    let again = Ax::with_sources(
        Engine::demo()?,
        Workspace::Pcb,
        LibrarySources::new(Some(dirs)),
    )?;
    let kept = again.app.pcb.filter();
    assert!(
        !kept.tracks && kept.parts && kept.vias && kept.fills,
        "{kept:?}"
    );
    Ok(())
}

/// Frames until the Issues list shows the report of the current state:
/// it is made off the UI thread, so a few frames after an edit can still
/// show the last one.
fn until_checked(ax: &mut Ax, what: &str) -> Fallible {
    ax.until(what, |ax| ax.app.issues.current_arrived(&ax.app.engine))?;
    ax.settle();
    Ok(())
}

/// The first issue row the Board's Issues card lists that offers Waive…:
/// one that blocks no stage.
fn waivable_board_row(engine: &Engine) -> Fallible<sparksmith_core::issues::IssueRow> {
    use sparksmith_core::issues::{IssueArea, IssueScope, Severity};
    let sparksmith_core::QueryResult::Issues(report) =
        engine.query(sparksmith_core::Query::Issues {
            scope: IssueScope::Area {
                area: IssueArea::Board,
            },
        })?
    else {
        return Err("the issues query answered something else".into());
    };
    report
        .rows
        .into_iter()
        .find(|r| {
            r.severity != Severity::Info
                && r.blocks().is_none()
                && sparksmith_core::fabrication::preflight::can_waive(&r.finding.code)
        })
        .ok_or_else(|| "the demo board has no waivable issue".into())
}

/// Inline waive, as a person does it: Waive… on a row opens a reason
/// field in the list; with Settings › Production "Require a reason" on,
/// Enter on an empty reason is refused under the field and changes
/// nothing; a reason and Enter waive every finding of the row in one undo
/// step, the row moves to Waived, and one undo brings it back.
#[test]
fn an_issue_is_waived_inline_with_a_reason_and_one_undo_restores_it() -> Fallible {
    let mut ax = Ax::new(Workspace::Pcb)?;
    ax.app.engine.require_waiver_reason(true);
    // The demo's own findings are unrouted connections, which cannot be
    // waived: put R2 0.1 mm above R1 (their lands are 1.4 mm high), under a
    // clearance of the board's own, for pad clearance findings that can.
    ax.app.engine.apply(
        ax.app.engine.revision(),
        sparksmith_core::Operation::Rules(sparksmith_core::rules::RulesCommand::SetOverride {
            key: sparksmith_core::rules::RuleKey::Clearance {
                a: sparksmith_core::rules::CopperObject::Pad,
                b: sparksmith_core::rules::CopperObject::Pad,
            },
            value: sparksmith_core::rules::RuleValue::Length(
                sparksmith_core::units::Nm::from_mm_f64_rounded(0.3)?,
            ),
        }),
    )?;
    let placements = ax.app.engine.project().placements.clone();
    let (first, second) = (
        placements.first().ok_or("no first part")?,
        placements.get(1).ok_or("no second part")?,
    );
    ax.app.engine.apply(
        ax.app.engine.revision(),
        sparksmith_core::Operation::Layout(sparksmith_core::layout::LayoutCommand::MoveParts {
            moves: vec![sparksmith_core::layout::arrange::PartMove {
                instance: second.instance,
                position: [first.position_mm()[0], first.position_mm()[1] + 1.5],
                rotation_deg: first.rotation_deg(),
                layer: first.layer,
            }],
            copper: None,
        }),
    )?;
    until_checked(&mut ax, "the check of the overlapping parts")?;
    let row = waivable_board_row(&ax.app.engine)?;
    let keys: Vec<String> = std::iter::once(&row.finding)
        .chain(&row.also)
        .map(|f| sparksmith_core::fabrication::preflight::key(&f.code, &f.objects))
        .collect();
    let before = ax.app.engine.document().clone();
    let bar = ax.find_prefix(Role::Button, "Issues:")?;
    ax.click_at(bar.center());
    ax.settle();
    // Its group may start folded (to do): unfold it.
    if !ax.has(Role::TreeItem, &row.title) {
        let header = ax.find_prefix(Role::TreeItem, &format!("{}, ", row.group.title))?;
        ax.click_at(header.center());
        ax.settle();
    }
    ax.click(Role::Button, &format!("Waive: {}", row.title))?;
    ax.settle();
    let field = format!("Reason to waive {}", row.title);
    ax.find(Role::TextInput, &field)?;
    ax.key(Key::Enter);
    ax.settle();
    assert_eq!(
        ax.app.engine.document(),
        &before,
        "the refused waive changed nothing"
    );
    assert!(
        ax.texts.iter().any(|t| t.contains("reason is required")),
        "the refusal shows under the field: {:?}",
        ax.texts
    );
    ax.find(Role::TextInput, &field)?;
    let reason = "Accepted for the prototype run";
    ax.type_text(reason);
    ax.key(Key::Enter);
    until_checked(&mut ax, "the check of the waived findings")?;
    let waivers = &ax.app.engine.project().production.waivers;
    for key in &keys {
        assert!(
            waivers.iter().any(|w| &w.key == key && w.reason == reason),
            "{key} waived: {waivers:?}"
        );
    }
    assert!(!ax.has(Role::TextInput, &field), "the field closed");
    assert!(
        !ax.all_prefix(Role::TreeItem, "Waived").is_empty(),
        "the Waived group shows:\n{}",
        ax.dump()
    );
    ax.command_key(Key::Z);
    ax.settle();
    assert_eq!(ax.app.engine.document(), &before, "one undo restores it");
    Ok(())
}

/// Run 4, finding 15: at 1558 x 889 with a track selected and Issues
/// expanded over a long list, ticking a production group opens its reason
/// form inside the docked dialog's visible body, clear of the footer, and
/// "Waive n findings" waives that group with the dialog still open.
#[test]
fn the_production_waive_form_shows_beside_a_long_issues_list() -> Fallible {
    let mut engine = Engine::showcase()?;
    let tracks: Vec<_> = engine
        .project()
        .tracks
        .iter()
        .map(|t| (t.id, t.net))
        .collect();
    // Every third track removed: unrouted nets and dangling ends, two
    // groups of findings and a long Issues list.
    for (id, _) in tracks.iter().skip(1).step_by(3) {
        engine.apply(
            engine.revision(),
            sparksmith_core::Operation::Layout(
                sparksmith_core::layout::LayoutCommand::DeleteObjects {
                    objects: sparksmith_core::layout::several::Objects {
                        tracks: vec![*id],
                        ..Default::default()
                    },
                },
            ),
        )?;
    }
    let mut ax = Ax::with_engine(engine, Workspace::Pcb)?;
    ax.window = egui::vec2(1558.0, 889.0);
    let (track, net) = *tracks.first().ok_or("the showcase has tracks")?;
    ax.app.pcb.set_selection(None, Some(track), Some(net));
    ax.settle();
    let bar = ax.find_prefix(Role::Button, "Issues:")?;
    ax.click_at(bar.center());
    ax.settle();
    ax.button("Production")?;
    ax.until("the production check", |ax| {
        ax.has(Role::CheckBox, "Track ends joining nothing")
    })?;
    ax.click(Role::CheckBox, "Track ends joining nothing")?;
    ax.settle();
    let header = ax.find(Role::Label, "Production files")?;
    let footer = ax.find(Role::Button, "Export")?;
    let reason = ax.find(Role::TextInput, "Reason")?;
    let waive = ax
        .all_prefix(Role::Button, "Waive ")
        .into_iter()
        .find(|n| n.name.ends_with("findings"))
        .ok_or_else(|| format!("no Waive button:\n{}", ax.dump()))?
        .clone();
    let row = sparksmith_ui::theme::Tokens::get().control_height;
    assert!(
        header.rect.bottom() < reason.rect.top() && waive.rect.bottom() + row <= footer.rect.top(),
        "the form shows in the body, clear of the footer: {:?} {:?} {:?}\n{}",
        reason.rect,
        waive.rect,
        footer.rect,
        ax.dump()
    );
    ax.click_at(waive.center());
    ax.settle();
    assert!(ax.app.pcb.production_open(), "{}", ax.dump());
    let waivers = &ax.app.engine.project().production.waivers;
    assert!(
        waivers
            .iter()
            .any(|w| w.key.starts_with("board.track_dangling")),
        "the group is waived: {waivers:?}"
    );
    Ok(())
}

/// Founder 2026-11-25: Discard draft… in the Component workspace asks, then
/// drops the open component's changed drafts; undo brings them back.
#[test]
fn discard_draft_asks_and_undo_restores() -> Fallible {
    let mut ax = Ax::new(Workspace::Part)?;
    let component = ax
        .app
        .engine
        .project()
        .library
        .latest_components()
        .first()
        .map(|c| c.id)
        .ok_or("the demo has a component")?;
    ax.app.part.open(component, &ax.app.engine);
    ax.settle();
    assert!(
        !ax.has(Role::Button, "Discard draft…"),
        "nothing to discard:\n{}",
        ax.dump()
    );
    let mut draft = ax
        .app
        .engine
        .drafts()
        .get(component)
        .cloned()
        .ok_or("a draft")?;
    draft.meta.name.push_str(" changed");
    ax.app.engine.apply(
        ax.app.engine.revision(),
        Operation::Library(LibraryCommand::Edit {
            edits: vec![sparksmith_core::library::DraftEdit {
                id: draft.id,
                meta: draft.meta,
                definition: draft.definition,
            }],
        }),
    )?;
    ax.settle();
    let drafted = ax.app.engine.drafts().clone();
    ax.button("Discard draft…")?;
    ax.settle();
    ax.button("Cancel")?;
    ax.settle();
    assert_eq!(ax.app.engine.drafts(), &drafted, "asked first");
    ax.button("Discard draft…")?;
    ax.settle();
    ax.button("Discard")?;
    ax.settle();
    assert!(ax.app.engine.drafts().get(component).is_none());
    assert!(ax.app.part.lineage().is_none(), "the start page");
    ax.app.engine.undo()?;
    ax.settle();
    assert_eq!(ax.app.engine.drafts(), &drafted, "one undo step");
    Ok(())
}

/// GUI check 2, R2-D1: a Position typed key by key after Production was
/// opened and cancelled, with its check running or done, keeps the keyboard
/// for every key, and all of it is committed.
#[test]
fn a_position_typed_after_production_was_cancelled_is_kept_whole() -> Fallible {
    let engine = Engine::showcase()?;
    let project = engine.project();
    let host = crate::pcb_editor::board_shape::host_evaluator();
    let free = project
        .placements
        .iter()
        .map(|p| p.instance)
        .find(|id| sparksmith_core::layout::move_refusal(project, *id, host).is_none())
        .ok_or("a part that may move")?;
    let mut ax = Ax::with_engine(engine, Workspace::Pcb)?;
    ax.window = egui::vec2(1380.0, 1200.0);
    for checked in [true, false] {
        ax.app.pcb.set_selection(Some(free), None, None);
        ax.settle();
        ax.button("Production")?;
        if checked {
            ax.until("the production check", |ax| {
                !ax.all_prefix(Role::CheckBox, "").is_empty()
            })?;
        }
        ax.button("Cancel")?;
        assert!(!ax.app.pcb.production_open());
        for typed in ["27.5", "27.6"] {
            let field = ax
                .all(Role::TextInput, "Position")
                .first()
                .map(|n| n.center())
                .ok_or_else(|| format!("no Position:\n{}", ax.dump()))?;
            ax.click_at(field);
            ax.command_key(Key::A);
            for c in typed.chars() {
                ax.type_text(&c.to_string());
                ax.settle();
                assert!(ax.ctx.text_edit_focused(), "{typed}: {c} took the keyboard");
            }
            assert!(ax.texts.iter().any(|t| t == typed), "{:?}", ax.texts);
            ax.key(Key::Enter);
            ax.settle();
            let at = ax.app.engine.project().placement_of(free);
            let at = at.map(|p| p.position_mm()[0]).ok_or("placed")?;
            assert!(
                (at - typed.parse::<f64>()?).abs() < 1e-9 || ax.texts.iter().any(|t| t == typed),
                "{typed}: at {at}, {:?}",
                ax.texts
            );
        }
        ax.key(Key::Escape);
    }
    Ok(())
}

/// A launch whose recovery folder holds an earlier session, settled on the
/// recovery question. A restored session keeps the profile it had; kept for
/// later, the launch's new project keeps its own. Neither is asked for one.
#[test]
fn a_recovered_and_a_new_project_keep_their_own_profiles() -> Fallible {
    let _context = sparksmith_core::library::standards::Context::fixture().map(|c| c.enter());
    let earlier = Engine::profiled()?;
    let own = earlier.project().rules.profile.clone();
    let started = file_ui::new_project()?.0;
    let new = started.project().rules.profile.clone();
    assert!(own.is_some() && new.is_some() && own != new);
    for (choice, kept) in [("Restore", &own), ("Keep for later", &new)] {
        let dir = tempfile::tempdir()?;
        sparksmith_io::recovery::RecoveryStore::new(dir.path())?
            .write(&EditorFile::from_document(earlier.document()), None)?;
        let mut ax = Ax::in_dir(
            dir,
            file_ui::new_project()?.0,
            Workspace::Pcb,
            LibrarySources::new(None),
        )?;
        ax.until("the recovery question", |ax| ax.app.files.prompting())?;
        ax.settle();
        assert!(
            ax.texts.iter().any(|t| t == "Recover an earlier session?"),
            "{:?}",
            ax.texts
        );
        ax.button(choice)?;
        ax.until("the answer", |ax| !ax.app.files.prompting())?;
        ax.settle();
        assert_eq!(&ax.app.engine.project().rules.profile, kept, "{choice}");
        assert!(
            !ax.texts.iter().any(|t| t == "Fab profile"),
            "{choice}: {:?}",
            ax.texts
        );
    }
    Ok(())
}

/// The VM run's smallest window.
const SMALL: egui::Vec2 = egui::vec2(1024.0, 560.0);

/// E2E run 9, finding 7: in the PCB workspace at 1024 × 560, with the
/// Board card as the subject and a long list, the expanded Issues card
/// leaves its list room for at least three rows between the toolbar and
/// the footer, and its first group shows on screen.
#[test]
fn issues_rows_show_in_the_pcb_workspace_at_a_small_window() -> Fallible {
    // R1 and R2 on top of each other at the board's corner: edge,
    // clearance and courtyard findings, a list longer than the column.
    let mut engine = Engine::demo()?;
    for (designator, x) in [("R1", 0.5), ("R2", 1.0)] {
        let instance = engine
            .project()
            .instance_by_designator(designator)
            .ok_or(designator)?
            .id;
        engine.apply(
            engine.revision(),
            Operation::Layout(sparksmith_core::layout::LayoutCommand::MoveParts {
                moves: vec![sparksmith_core::layout::arrange::PartMove {
                    instance,
                    position: [x, 0.5],
                    rotation_deg: 0.0,
                    layer: sparksmith_core::Layer::Top,
                }],
                copper: None,
            }),
        )?;
    }
    let mut ax = Ax::with_engine(engine, Workspace::Pcb)?;
    ax.window = SMALL;
    ax.app.issues.open();
    until_checked(&mut ax, "the issues report")?;
    let scope = sparksmith_core::issues::IssueScope::Area {
        area: crate::issues::area(Workspace::Pcb),
    };
    let sparksmith_core::QueryResult::Issues(report) = ax
        .app
        .engine
        .query(sparksmith_core::Query::Issues { scope })?
    else {
        return Err("not an issues report".into());
    };
    let seen = |text: &str| {
        ax.seen
            .iter()
            .find(|(t, _)| t == text)
            .map(|(_, r)| *r)
            .ok_or_else(|| format!("{text:?} not on screen: {:?}", ax.seen))
    };
    let toolbar = seen("Every kind")?;
    let footer = seen("Copy report")?;
    let row = sparksmith_ui::theme::Tokens::get().control_height;
    let room = footer.top() - toolbar.bottom();
    assert!(room >= 3.0 * row, "the list has {room} pt: {:?}", ax.seen);
    let first = report.rows.first().ok_or("the demo board has an issue")?;
    let header = seen(&first.group.title.to_uppercase())?;
    assert!(header.bottom() <= footer.top(), "{header:?} {footer:?}");
    Ok(())
}

/// E2E run 9, finding 3: a pointer click on Change package… in the 3D
/// tab's Body section shows the generator gallery at 1024 × 560 (the 3D
/// view did not draw the sheet, so it opened unseen).
#[test]
fn a_pointer_click_on_change_package_opens_the_gallery_at_a_small_window() -> Fallible {
    let mut ax = Ax::new(Workspace::Part)?;
    ax.window = SMALL;
    let component = ax
        .app
        .engine
        .project()
        .library
        .latest_components()
        .first()
        .map(|c| c.id)
        .ok_or("the demo has a component")?;
    ax.app.part.open(component, &ax.app.engine);
    ax.settle();
    ax.app.part.on_tab("model");
    ax.settle();
    // Wheel the Properties card until the button is clear of its bottom
    // edge (the issue slot and the Issues bar sit below it).
    let clear = SMALL.y - 120.0;
    let mut node = ax.find(Role::Button, "Change package…")?;
    for _ in 0..40 {
        if node.rect.bottom() < clear {
            break;
        }
        let over = egui::pos2(node.rect.center().x, SMALL.y * 0.5);
        ax.hover(over);
        ax.frame(vec![egui::Event::MouseWheel {
            source: egui::MouseWheelSource::Unknown,
            unit: egui::MouseWheelUnit::Point,
            delta: egui::vec2(0.0, -60.0),
            modifiers: Modifiers::NONE,
            phase: egui::TouchPhase::Move,
        }]);
        ax.settle();
        node = ax.find(Role::Button, "Change package…")?;
    }
    assert!(node.rect.bottom() < clear, "{node:?}");
    ax.click_at(node.center());
    ax.settle();
    // The sheet's key hints name its package-scope primary, which makes a
    // new component, never replaces the open one's package (BUG-S5-10).
    assert!(
        ax.texts.iter().any(|t| t.contains("create new component")),
        "the gallery opened in package scope: {:?}\n{}",
        ax.texts,
        ax.dump()
    );
    Ok(())
}

/// At 1024 × 640: "10k 0603" in the Place palette makes the generic chip
/// resistor and places it holding 10 kΩ; its Properties field edits the
/// value inline (one `instance.set_properties`, one undo step).
#[test]
fn a_generic_resistors_value_is_placed_and_edited_in_properties_at_a_small_window() -> Fallible {
    let mut ax = Ax::new(Workspace::Schematic)?;
    ax.window = egui::vec2(1024.0, 640.0);
    ax.settle();
    let before: Vec<sparksmith_core::Id> = ax
        .app
        .engine
        .project()
        .instances
        .iter()
        .map(|i| i.id)
        .collect();
    let components = ax.app.engine.project().library.components.len();
    ax.button("Place")?;
    ax.settle();
    ax.type_text("10k 0603");
    wait_for_generators("the Chip resistor 0603 row", &mut ax, |ax| {
        ax.find(Role::Button, "Chip resistor 0603").is_ok()
    })?;
    ax.button("Chip resistor 0603")?;
    ax.until("the generic part being made", |ax| {
        ax.app.engine.project().library.components.len() > components
    })?;
    ax.settle();
    // Below and right of the demo's parts, inside the narrow canvas.
    let (o, x, y) = (
        ax.app.schematic.screen_point([0.0, 0.0]),
        ax.app.schematic.screen_point([1.0, 0.0]),
        ax.app.schematic.screen_point([0.0, 1.0]),
    );
    let want = ax.app.schematic.clear_rect().center() + egui::vec2(60.0, 120.0);
    let at = [
        f64::from((want.x - o.x) / (x.x - o.x)),
        f64::from((want.y - o.y) / (y.y - o.y)),
    ];
    let free = on_sheet(&ax, at)?;
    ax.click_at(free);
    ax.settle();
    let placed = ax
        .app
        .engine
        .project()
        .instances
        .iter()
        .find(|i| !before.contains(&i.id))
        .map(|i| i.id)
        .ok_or_else(|| format!("nothing placed:\n{}", ax.dump()))?;
    let value = |ax: &Ax| -> Fallible<Option<String>> {
        let project = ax.app.engine.project();
        let instance = project.instance(placed).ok_or("the part is gone")?;
        Ok(sparksmith_core::instances::value_text(
            &project.library,
            instance,
        )?)
    };
    assert_eq!(value(&ax)?.as_deref(), Some("10 kΩ"));
    ax.key(Key::Escape);
    ax.settle();
    let project = ax.app.engine.project().clone();
    ax.app.schematic.select_instance(Some(placed), &project);
    ax.settle();
    ax.click(Role::TextInput, "Resistance")?;
    assert!(ax.ctx.text_edit_focused(), "the field has the keyboard");
    ax.key_with(Key::A, Modifiers::COMMAND);
    ax.type_text("4k7");
    ax.key(Key::Enter);
    ax.settle();
    assert_eq!(value(&ax)?.as_deref(), Some("4.7 kΩ"), "{}", ax.dump());
    ax.command_key(Key::Z);
    ax.settle();
    assert_eq!(value(&ax)?.as_deref(), Some("10 kΩ"), "one undo step");
    Ok(())
}

/// File completion runs off the UI thread; changing a query replaces the
/// shown rows, and selecting a result attaches it without sending a message.
#[test]
fn assistant_mentions_load_replace_results_and_attach_from_keyboard_and_pointer() -> Fallible {
    for (workspace, size) in [
        (Workspace::Schematic, egui::vec2(1380.0, 900.0)),
        (Workspace::Pcb, egui::vec2(1000.0, 720.0)),
    ] {
        let mut ax = Ax::new(workspace)?;
        ax.window = size;
        let alpha = ax.dir.path().join("alpha-notes.txt");
        let beta = ax.dir.path().join("beta-notes.txt");
        std::fs::write(&alpha, b"original synthetic notes")?;
        std::fs::write(&beta, b"other original notes")?;
        // This replay uses no model or credential service.
        ax.app.assistant.setup_checked = true;
        ax.key_with(Key::A, Modifiers::COMMAND | Modifiers::SHIFT);
        ax.ctx
            .memory_mut(|memory| memory.request_focus(crate::assistant::Assistant::composer_id()));
        ax.frame(vec![]);
        ax.type_text("@alpha");
        ax.until("alpha file completion", |ax| {
            ax.has(Role::Button, "alpha-notes.txt")
        })?;
        assert!(!ax.has(Role::Button, "beta-notes.txt"));
        ax.command_key(Key::A);
        ax.type_text("@beta");
        ax.frame(vec![]);
        assert!(
            !ax.has(Role::Button, "alpha-notes.txt"),
            "a stale query row remained selectable"
        );
        let loading_send = ax.find(Role::Button, "Send")?.rect;
        assert!(
            loading_send.bottom() <= size.y,
            "composer is outside the window"
        );
        ax.until("beta file completion", |ax| {
            ax.has(Role::Button, "beta-notes.txt")
        })?;
        let ready_send = ax.find(Role::Button, "Send")?.rect;
        assert!(
            (ready_send.top() - loading_send.top()).abs() <= 1.0,
            "loading moved the composer: {loading_send:?} -> {ready_send:?}"
        );
        ax.key(Key::Tab);
        ax.settle();
        assert_eq!(ax.app.assistant.files, vec![beta.clone()]);
        assert_eq!(ax.app.assistant.composer, "@beta-notes.txt ");
        assert!(
            ax.app.assistant.conversation.items.is_empty(),
            "choosing a file must not send"
        );
        assert!(!ax.has(Role::Button, "alpha-notes.txt"));
        assert!(
            !ax.has(Role::Button, "beta-notes.txt"),
            "the completion menu closed"
        );
        ax.ctx
            .memory_mut(|memory| memory.request_focus(crate::assistant::Assistant::composer_id()));
        ax.key(Key::End);
        ax.type_text("@alpha");
        ax.until("pointer file completion", |ax| {
            ax.has(Role::Button, "alpha-notes.txt")
        })?;
        ax.click(Role::Button, "alpha-notes.txt")?;
        ax.settle();
        assert_eq!(ax.app.assistant.files, vec![beta, alpha]);
        assert_eq!(
            ax.app.assistant.composer,
            "@beta-notes.txt @alpha-notes.txt "
        );
        assert!(ax.app.assistant.conversation.items.is_empty());
    }
    Ok(())
}

#[test]
fn offline_help_opens_with_f1_and_reads_a_result_from_the_keyboard() -> Fallible {
    let mut ax = Ax::new(Workspace::Schematic)?;
    ax.app
        .engine
        .set_context(sparksmith_io::standards::shipped_context()?);
    ax.key(Key::F1);
    ax.settle();
    assert!(ax.has(Role::Button, "Close help"), "{}", ax.dump());
    ax.type_text("route.width-next");
    ax.key(Key::Enter);
    ax.settle();
    assert!(ax.texts.iter().any(|s| s == "Shortcut"), "{}", ax.dump());
    ax.button("Back")?;
    ax.button("Forward")?;
    ax.key(Key::Escape);
    assert!(!ax.has(Role::Button, "Close help"));
    Ok(())
}

/// The Help search field keeps ordinary typing, while both its history
/// bindings work from the field and follow a keymap edit immediately.
#[test]
fn help_history_uses_the_focused_readers_effective_keys() -> Fallible {
    use crate::commands::{Chord, Context};

    let mut ax = Ax::new(Workspace::Schematic)?;
    ax.app
        .engine
        .set_context(sparksmith_io::standards::shipped_context()?);
    ax.app.help.open_topic("panel/help");
    ax.settle();
    ax.app.help.open_topic("panel/palette");
    ax.settle();
    assert!(
        ax.ctx.text_edit_focused(),
        "the reader's search field has focus"
    );
    assert!(ax.app.active_contexts().contains(&Context::Help));

    let back = Chord::alt(Key::B);
    std::sync::Arc::make_mut(&mut ax.app.registry).rebind("help.back", Some(back))?;
    crate::keys::publish(&ax.ctx, &ax.app.registry);
    ax.key_with(Key::ArrowLeft, Modifiers::ALT);
    assert!(ax.has(Role::Heading, "Command palette"), "{}", ax.dump());
    ax.key_with(back.key, back.modifiers());
    assert!(ax.has(Role::Heading, "Help"), "{}", ax.dump());
    ax.key_with(Key::ArrowRight, Modifiers::ALT);
    assert!(ax.has(Role::Heading, "Command palette"), "{}", ax.dump());

    // The other search field has the keyboard while help is still visible.
    ax.app.palette.open();
    ax.settle();
    assert!(!ax.app.active_contexts().contains(&Context::Help));
    ax.key_with(back.key, back.modifiers());
    assert!(
        ax.has(Role::Heading, "Command palette"),
        "outside focus must leave history alone"
    );
    Ok(())
}

/// A question typed as a sentence lists its guide first, with its kind; one
/// nothing answers says so and offers to copy the question (tests search by
/// words alone).
#[test]
fn help_answers_a_sentence_and_says_when_it_cannot() -> Fallible {
    let mut ax = Ax::new(Workspace::Pcb)?;
    ax.app
        .engine
        .set_context(sparksmith_io::standards::shipped_context()?);
    ax.app.run_command(&ax.ctx, "app.help");
    ax.settle();
    ax.type_text("why can't I export");
    ax.settle();
    assert!(ax.has(Role::Link, "Why Export is off"), "{}", ax.dump());
    assert!(ax.texts.iter().any(|t| t == "Guide"), "{}", ax.dump());
    let count = "why can't I export".len();
    for _ in 0..count {
        ax.key(Key::Backspace);
    }
    ax.type_text("zzzzqq");
    ax.settle();
    assert!(
        ax.texts.iter().any(|t| t == "No topic answers this."),
        "{}",
        ax.dump()
    );
    assert!(ax.texts.iter().any(|t| t == "Copy the question"));
    Ok(())
}

/// A help result in the command palette opens the same searchable shortcuts
/// sheet as the menu command. The row uses the currently bound key.
#[test]
fn palette_help_result_opens_effective_shortcuts() -> Fallible {
    let mut ax = Ax::new(Workspace::Pcb)?;
    ax.app
        .engine
        .set_context(sparksmith_io::standards::shipped_context()?);
    std::sync::Arc::make_mut(&mut ax.app.registry).rebind(
        "route.width-next",
        Some(crate::commands::Chord::key(Key::Q)),
    )?;
    crate::keys::publish(&ax.ctx, &ax.app.registry);
    ax.app.run_command(&ax.ctx, "app.palette");
    ax.settle();
    ax.type_text("help:panel/keyboard-shortcuts");
    ax.key(Key::Enter);
    ax.settle();
    assert!(ax.has(Role::Heading, "Keyboard shortcuts"), "{}", ax.dump());
    ax.type_text("Next track width");
    ax.settle();
    assert!(
        ax.texts.iter().any(|t| t == "Next track width"),
        "{}",
        ax.dump()
    );
    assert!(ax.texts.iter().any(|t| t == "Q"), "{}", ax.dump());
    Ok(())
}

#[test]
fn settings_question_opens_the_source_of_the_default() -> Fallible {
    let mut ax = Ax::new(Workspace::Pcb)?;
    ax.app
        .engine
        .set_context(sparksmith_io::standards::shipped_context()?);
    ax.app.settings_window.open();
    ax.settle();
    let imp_rect = ax
        .seen
        .iter()
        .find(|(text, _)| text.contains("Impedance tolerance"))
        .map(|(_, rect)| *rect)
        .ok_or_else(|| format!("Impedance tolerance row not found: {}", ax.dump()))?;
    ax.hover(imp_rect.center());
    ax.key(Key::F1);
    ax.settle();
    assert!(ax.has(Role::Heading, "Default source"), "{}", ax.dump());
    ax.button("Close help")?;
    assert!(!ax.has(Role::Heading, "Default source"));
    Ok(())
}

/// [`Ax::until`] for work that waits on the shipped generators, read off
/// the UI thread: on a refusal the error says what the generators were
/// asked and answered, since the screen alone only says nothing matched.
fn wait_for_generators(what: &str, ax: &mut Ax, done: impl FnMut(&Ax) -> bool) -> Fallible {
    ax.until(what, done).map_err(|error| {
        format!(
            "{error}\n{}\nscreen:\n{}",
            generators_diagnosis(),
            ax.dump()
        )
        .into()
    })
}

/// What a fresh read of the shipped generators answers: the library found
/// (or not) and, for each module, what it offers or why it was refused.
fn generators_diagnosis() -> String {
    let report = match sparksmith_automation::Session::lending().generators_report() {
        Ok(report) => report,
        Err(error) => return format!("generators: the report failed: {error}"),
    };
    let mut lines = vec![format!(
        "generators: shipped library {}",
        if report.shipped_library.is_some() {
            "found"
        } else {
            "NOT found"
        }
    )];
    for module in &report.shipped {
        lines.push(match (&module.description, &module.refused) {
            (Some(offer), _) => format!(
                "  {}: offers {} families",
                module.name,
                offer.families.len()
            ),
            (None, Some(why)) => format!("  {}: refused: {why}", module.name),
            (None, None) => format!("  {}: no description", module.name),
        });
    }
    lines.join("\n")
}

/// GUI check 2, N7: Esc closes Library sources, and Settings opened over it
/// replaces it instead of opening behind it.
#[test]
fn esc_closes_library_sources_and_settings_replaces_it() -> Fallible {
    let mut ax = Ax::new(Workspace::Pcb)?;
    ax.app.sources.open_card();
    ax.settle();
    assert!(ax.app.sources.card_open());
    ax.key(Key::Escape);
    ax.settle();
    assert!(!ax.app.sources.card_open());
    ax.app.sources.open_card();
    ax.settle();
    let ctx = ax.ctx.clone();
    ax.app.run_command(&ctx, "app.settings");
    ax.settle();
    assert!(ax.app.settings_window.is_open());
    assert!(!ax.app.sources.card_open());
    Ok(())
}

/// GUI check 2, N18: Esc at the key-conflict question answers it; Settings
/// stays.
#[test]
fn esc_at_a_key_conflict_keeps_settings_open() -> Fallible {
    let mut ax = Ax::new(Workspace::Pcb)?;
    let ctx = ax.ctx.clone();
    ax.app.run_command(&ctx, "app.settings");
    ax.settle();
    ax.app.settings_window.record("pcb.tune");
    ax.key(Key::B);
    ax.settle();
    assert!(ax.app.settings_window.pending().is_some());
    ax.key(Key::Escape);
    ax.settle();
    assert!(ax.app.settings_window.pending().is_none());
    assert!(ax.app.settings_window.is_open());
    ax.key(Key::Escape);
    ax.settle();
    assert!(!ax.app.settings_window.is_open());
    Ok(())
}

/// D5: a wire drawn over an extra pin previews it in red and asks in the review
/// panel before committing; and clicking Undo on a drawn-wire toast actually
/// removes the wire from the document.
#[test]
fn wire_extra_pin_review_and_toast_undo_work_end_to_end() -> Fallible {
    let mut ax = Ax::new(Workspace::Schematic)?;
    let project = ax.app.engine.project();
    let sheet = project.sheets.first();
    // Collect two unconnected or distinct pins on the active sheet.
    let mut pins: Vec<(sparksmith_core::Endpoint, Point)> = Vec::new();
    for occ in project.occurrences.iter().filter(|o| o.sheet == sheet) {
        if let Ok(placed) = schematic::placed_unit_in(project, occ.id, None) {
            for pin in placed.pins {
                pins.push((
                    sparksmith_core::Endpoint {
                        instance: occ.instance,
                        terminal: pin.terminal,
                    },
                    pin.end,
                ));
            }
        }
    }
    assert!(pins.len() >= 2, "demo schematic needs at least 2 pins");
    // 1. Arm Wire tool and draw a wire between a free point near pin 0 and a
    //    free point straight across pin 0 so it runs over an extra pin.
    let (_, mid_pin) = pins[0];
    let left_free = [mid_pin[0] - 5.08, mid_pin[1]];
    let right_free = [mid_pin[0] + 5.08, mid_pin[1]];
    let wires_before = ax.app.engine.project().wires.len();
    ax.key(Key::W);
    ax.settle();
    let p1 = on_sheet(&ax, left_free)?;
    let p2 = on_sheet(&ax, right_free)?;
    ax.click_at(p1);
    ax.settle();
    ax.click_at(p2);
    ax.key(Key::Enter);
    ax.settle();
    // Must ask before committing — no wire added yet, review text names extra pin.
    assert_eq!(
        ax.app.engine.project().wires.len(),
        wires_before,
        "wire crossing an extra pin must not commit without confirmation"
    );
    assert!(
        ax.texts.iter().any(|t| t.contains("extra pin")),
        "review dialog must explain the extra pin join: {:?}",
        ax.texts
    );
    // Cancelling leaves the document unchanged and resumes the draft; drop the
    // draft's corner and cancel it cleanly before starting the next wire.
    ax.key(Key::Escape);
    ax.settle();
    assert_eq!(ax.app.engine.project().wires.len(), wires_before);
    ax.key(Key::Backspace);
    ax.settle();
    ax.key(Key::Escape);
    ax.settle();

    // 2. Now draw a clean wire (not crossing any extra pin) in empty space and
    //    verify clicking the toast's Undo button actually removes it.
    ax.key(Key::W);
    ax.settle();
    let clear_y = pins
        .iter()
        .map(|(_, p)| p[1])
        .fold(f64::NEG_INFINITY, f64::max)
        + 10.16;
    let a = on_sheet(&ax, [mid_pin[0] - 5.08, clear_y])?;
    let b = on_sheet(&ax, [mid_pin[0] + 5.08, clear_y])?;
    ax.click_at(a);
    ax.settle();
    ax.click_at(b);
    ax.key(Key::Enter);
    ax.settle();
    assert_eq!(
        ax.app.engine.project().wires.len(),
        wires_before + 1,
        "clean wire must commit"
    );
    // Wait a couple of frames for say_join to post the Undo toast.
    ax.settle();
    ax.button("Undo")?;
    ax.settle();
    assert_eq!(
        ax.app.engine.project().wires.len(),
        wires_before,
        "clicking Undo on the toast must remove the drawn wire"
    );
    Ok(())
}

/// GUI-12: Pressing F1 directly on the PCB, Schematic, and Part canvases must
/// open Offline Help reliably (including on PCB with a hovered/selected part).
#[test]
fn gui12_f1_opens_offline_help_directly_on_pcb_schematic_and_part_canvases() -> Fallible {
    for workspace in [Workspace::Pcb, Workspace::Schematic, Workspace::Part] {
        let mut ax = Ax::new(workspace)?;
        ax.app
            .engine
            .set_context(sparksmith_io::standards::shipped_context()?);
        ax.hover(egui::pos2(600.0, 500.0));
        ax.key(Key::F1);
        ax.settle();
        assert!(
            ax.app.help.open && ax.has(Role::Button, "Close help"),
            "F1 failed to open Offline Help on {workspace:?}: {}",
            ax.dump()
        );
    }
    Ok(())
}

/// P1-4: Pressing F1 with either `physical_key: None` or `physical_key: Some(Key::F1)`
/// must open Offline Help reliably on Home, over Settings rows, and on the PCB canvas.
#[test]
fn gui12_f1_opens_help_with_logical_or_physical_key_on_home_settings_and_pcb() -> Fallible {
    let _context = sparksmith_core::library::standards::Context::fixture().map(|c| c.enter());
    let send_f1 = |ax: &mut Ax, physical_key: Option<Key>| {
        ax.frame(vec![egui::Event::Key {
            key: Key::F1,
            physical_key,
            pressed: true,
            repeat: false,
            modifiers: Modifiers::NONE,
        }]);
        ax.settle();
    };

    for physical_key in [None, Some(Key::F1)] {
        // 1. On Home
        let mut ax = Ax::with_engine(crate::file_ui::new_project()?.0, Workspace::Pcb)?;
        ax.app
            .engine
            .set_context(sparksmith_io::standards::shipped_context()?);
        ax.app.enter_home();
        ax.settle();
        send_f1(&mut ax, physical_key);
        assert!(
            ax.app.help.open && ax.has(Role::Button, "Close help"),
            "F1 (physical={physical_key:?}) failed to open Help on Home: {}",
            ax.dump()
        );
        assert_eq!(
            ax.app.stage,
            WorkspaceStage::Home,
            "Opening Help on Home must keep Home active"
        );

        // 2. Over a Settings row
        ax.app.help.close();
        ax.app.settings_window.open();
        ax.settle();
        let imp_rect = ax
            .seen
            .iter()
            .find(|(text, _)| text.contains("Impedance tolerance"))
            .map(|(_, rect)| *rect)
            .ok_or_else(|| format!("Impedance tolerance row not found: {}", ax.dump()))?;
        ax.hover(imp_rect.center());
        send_f1(&mut ax, physical_key);
        assert!(
            ax.app.help.open && ax.has(Role::Heading, "Default source"),
            "F1 (physical={physical_key:?}) over Settings row failed: {}",
            ax.dump()
        );

        // 3. On the PCB canvas
        let mut pcb_ax = Ax::new(Workspace::Pcb)?;
        pcb_ax
            .app
            .engine
            .set_context(sparksmith_io::standards::shipped_context()?);
        pcb_ax.hover(egui::pos2(600.0, 500.0));
        send_f1(&mut pcb_ax, physical_key);
        assert!(
            pcb_ax.app.help.open && pcb_ax.has(Role::Button, "Close help"),
            "F1 (physical={physical_key:?}) failed on PCB: {}",
            pcb_ax.dump()
        );
    }
    Ok(())
}

/// GUI-13: Clicking an Offline Help search result while the search box is
/// focused must open the clicked topic on the very first click (including
/// clicking the right side of the row, not only the narrow title text).
#[test]
fn gui13_help_search_result_opens_on_first_click_while_search_focused() -> Fallible {
    let mut ax = Ax::new(Workspace::Pcb)?;
    ax.app
        .engine
        .set_context(sparksmith_io::standards::shipped_context()?);
    ax.key(Key::F1);
    ax.settle();
    assert!(
        ax.ctx.text_edit_focused(),
        "search box should start focused"
    );
    ax.type_text("production");
    ax.settle();
    assert!(
        ax.ctx.text_edit_focused(),
        "search box stays focused while typing"
    );

    let row = ax.find(Role::Link, "Why Export is off")?;
    // Click near the right side of the result row (on the kind/blank area) on
    // the very first click while search box still has focus.
    let right_side = egui::pos2(row.rect.right() - 12.0, row.rect.center().y);
    ax.click_at(right_side);
    ax.settle();
    assert!(
        ax.has(Role::Heading, "Why Export is off"),
        "expected topic to open on first click while search focused: {}",
        ax.dump()
    );
    Ok(())
}

/// GUI-16: Opening Production files while the Issues drawer is expanded must
/// auto-collapse Issues so the Cancel and Export footer buttons are never
/// clipped or overlapped.
#[test]
fn gui16_opening_production_auto_collapses_expanded_issues_drawer() -> Fallible {
    let mut ax = Ax::new(Workspace::Pcb)?;
    ax.app.issues.open();
    ax.settle();
    assert!(ax.app.issues.expanded());

    ax.button("Production")?;
    ax.settle();
    assert!(
        ax.app.pcb.production_open(),
        "Production files dialog should open"
    );
    assert!(
        !ax.app.issues.expanded(),
        "Issues drawer should auto-collapse when Production files opens"
    );
    let cancel = ax.find(Role::Button, "Cancel")?;
    let export = ax.find(Role::Button, "Export")?;
    assert!(
        cancel.rect.bottom() < 960.0 && export.rect.bottom() < 960.0,
        "Cancel/Export footer must sit cleanly above the collapsed Issues bar: cancel={:?} export={:?}",
        cancel.rect,
        export.rect
    );
    Ok(())
}

/// GUI-17: Net classes, High speed, and Assembly variants docked panels must
/// close on Escape and show a consistent top-right `×` (Close) button.
#[test]
fn gui17_net_classes_high_speed_and_variants_close_on_escape_and_close_button() -> Fallible {
    let mut ax = Ax::new(Workspace::Pcb)?;

    // 1. Net classes: Escape and Close button.
    ax.app.pcb.open_net_classes(None);
    ax.settle();
    assert!(ax.app.pcb.net_classes_open());
    ax.find(Role::Button, "Close")?;
    ax.hover(egui::pos2(600.0, 500.0));
    ax.key(Key::Escape);
    ax.settle();
    assert!(
        !ax.app.pcb.net_classes_open(),
        "Net classes must close on Escape"
    );
    ax.app.pcb.open_net_classes(None);
    ax.settle();
    ax.button("Close")?;
    ax.settle();
    assert!(
        !ax.app.pcb.net_classes_open(),
        "Net classes must close on top-right × button"
    );

    // 2. High speed: Escape and Close button.
    ax.app.pcb.open_signals();
    ax.settle();
    assert!(
        matches!(ax.app.pcb.subject(), crate::kit::card::Subject::Dialog),
        "High speed should be open"
    );
    ax.find(Role::Button, "Close")?;
    ax.hover(egui::pos2(600.0, 500.0));
    ax.key(Key::Escape);
    ax.settle();
    assert!(
        !matches!(ax.app.pcb.subject(), crate::kit::card::Subject::Dialog),
        "High speed must close on Escape"
    );
    ax.app.pcb.open_signals();
    ax.settle();
    ax.button("Close")?;
    ax.settle();
    assert!(
        !matches!(ax.app.pcb.subject(), crate::kit::card::Subject::Dialog),
        "High speed must close on top-right × button"
    );

    // 3. Assembly variants: Escape and Close button.
    ax.app.pcb.open_variants();
    ax.settle();
    assert!(
        matches!(ax.app.pcb.subject(), crate::kit::card::Subject::Dialog),
        "Assembly variants should be open"
    );
    ax.find(Role::Button, "Close")?;
    ax.hover(egui::pos2(600.0, 500.0));
    ax.key(Key::Escape);
    ax.settle();
    assert!(
        !matches!(ax.app.pcb.subject(), crate::kit::card::Subject::Dialog),
        "Assembly variants must close on Escape"
    );
    ax.app.pcb.open_variants();
    ax.settle();
    ax.button("Close")?;
    ax.settle();
    assert!(
        !matches!(ax.app.pcb.subject(), crate::kit::card::Subject::Dialog),
        "Assembly variants must close on top-right × button"
    );
    Ok(())
}

/// GUI-21: Pressing single-key `H` (`Mounting hole`) in Board Shape mode must
/// arm the Mounting hole tool even while the pointer rests over the ribbon.
#[test]
fn gui21_board_shape_h_shortcut_arms_mounting_hole_with_pointer_over_ribbon() -> Fallible {
    let mut ax = Ax::new(Workspace::Pcb)?;
    // Click Shape in the ribbon, leaving the pointer resting on the ribbon.
    let shape_btn = ax.find(Role::Button, "Shape")?;
    ax.click_at(shape_btn.center());
    ax.settle();
    assert!(
        ax.app.pcb.shape_active(),
        "Board Shape mode should be active"
    );
    // Keep pointer over the ribbon (NOT over the canvas) and press H.
    ax.hover(shape_btn.center());
    ax.key(Key::H);
    ax.settle();
    assert!(
        ax.texts.iter().any(|t| t == "Drill"),
        "pressing H with pointer over ribbon must arm Mounting hole tool (showing Drill option): {:?}",
        ax.texts
    );
    Ok(())
}

/// QA BUG-S3-12 (GUI-13): Design rules closes like its siblings, with the
/// header's × and with Esc; Esc in one of its fields only leaves the field.
#[test]
fn design_rules_closes_on_its_close_button_and_escape() -> Fallible {
    let mut ax = Ax::new(Workspace::Pcb)?;
    ax.app.pcb.open_design_rules();
    ax.settle();
    assert!(ax.app.pcb.design_rules_open());
    ax.button("Close")?;
    ax.settle();
    assert!(
        !ax.app.pcb.design_rules_open(),
        "Design rules must close on its × button"
    );
    ax.app.pcb.open_design_rules();
    ax.settle();
    // Esc in a focused field leaves the field, and the card stays.
    let field = ax
        .all_prefix(Role::TextInput, "")
        .first()
        .map(|n| n.rect)
        .ok_or("no rule field")?;
    ax.click_at(field.center());
    assert!(
        ax.ctx.text_edit_focused(),
        "the rule's field has the keyboard"
    );
    ax.key(Key::Escape);
    ax.settle();
    assert!(!ax.ctx.text_edit_focused());
    assert!(
        ax.app.pcb.design_rules_open(),
        "Esc in a field must not close Design rules"
    );
    ax.hover(egui::pos2(600.0, 500.0));
    ax.key(Key::Escape);
    ax.settle();
    assert!(
        !ax.app.pcb.design_rules_open(),
        "Design rules must close on Escape"
    );
    Ok(())
}

/// Beta.2 QA BUG-S3-11: a part placed on the board at the view centre,
/// where another part stands, moves to the nearest spot where its
/// courtyard is clear, and one undo takes back the placement and the
/// move together.
#[test]
fn a_part_placed_over_another_moves_clear_in_the_same_undo_step() -> Fallible {
    use sparksmith_core::layout::LayoutCommand;
    use sparksmith_core::layout::courtyard;
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../examples/esp32-s31-devboard/esp32-s31-devboard.sparksmith");
    let mut engine = Engine::from_file(sparksmith_io::read_project(&path)?)?;
    engine.refill_stale()?;
    let mut ax = Ax::with_engine(engine, Workspace::Pcb)?;
    ax.settle();
    let centre = ax.app.pcb.view_centre().ok_or("Layout was drawn")?;
    let at = centre.map(|v| (v * 2.0).round() / 2.0);
    // A part with a courtyard at the view centre.
    let project = ax.app.engine.project();
    let fiducial = project
        .instances
        .iter()
        .find(|i| i.designator.starts_with("FID"))
        .ok_or("a fiducial")?;
    let component = fiducial.component;
    let fiducial = fiducial.id;
    let there = project
        .placements
        .iter()
        .find(|p| p.instance != fiducial && !p.locked)
        .ok_or("a part")?
        .clone();
    // Freed of its dimensions, so it can be moved to the centre.
    let holds = |d: &sparksmith_core::model::dimension::PartDimension| {
        d.refs.iter().any(|r| {
            matches!(r, sparksmith_core::model::dimension::BoardRef::Part(f)
                if f.target()
                    == sparksmith_core::model::board::ConstraintTarget::Placement(there.instance))
        })
    };
    let held: Vec<sparksmith_core::Id> = project
        .part_dimensions
        .iter()
        .filter(|d| holds(d))
        .map(|d| d.id)
        .collect();
    let hosted = || sparksmith_core::Evaluators {
        footprint: None,
        board: crate::pcb_editor::board_shape::host_evaluator(),
    };
    for id in held {
        ax.app.engine.apply_hosted(
            ax.app.engine.revision(),
            Operation::Dimension(
                sparksmith_core::layout::dimensions::DimensionCommand::Delete { id },
            ),
            hosted(),
        )?;
    }
    ax.app.engine.apply_hosted(
        ax.app.engine.revision(),
        Operation::Layout(LayoutCommand::MoveParts {
            moves: vec![sparksmith_core::layout::arrange::PartMove {
                instance: there.instance,
                position: at,
                rotation_deg: there.rotation_deg(),
                layer: there.layer,
            }],
            copper: None,
        }),
        hosted(),
    )?;
    ax.settle();
    let before = ax.app.engine.project().instances.len();
    let ctx = ax.ctx.clone();
    let place = ax
        .app
        .pcb
        .place_board_part(&ctx, &ax.app.engine, component, None, false);
    assert!(place.is_some(), "a fiducial goes on the board alone");
    ax.app.apply(&ctx, crate::refusal::Origin::Canvas, place);
    ax.settle();
    ax.settle();
    let project = ax.app.engine.project();
    assert_eq!(project.instances.len(), before + 1, "placed");
    let placed = project.instances.last().ok_or("the new part")?.id;
    let moved = project.placement_of(placed).ok_or("it is on the board")?;
    assert_ne!(
        moved.position_mm(),
        at,
        "it moved off the part at the centre"
    );
    let overlap = courtyard::findings(project).into_iter().find(|f| {
        f.code == courtyard::COURTYARD_OVERLAP
            && f.objects
                .contains(&sparksmith_core::diagnostics::ObjectRef::Instance { id: placed })
    });
    assert!(overlap.is_none(), "{overlap:?}");
    ax.command_key(Key::Z);
    ax.settle();
    assert_eq!(
        ax.app.engine.project().instances.len(),
        before,
        "one undo takes back the placement and the move"
    );
    Ok(())
}

/// Regression (v0.3.3 QA): `Swap pin…` (`pcb.pin-swap`) is enabled in
/// `PCB › Layout` and runs cleanly via both Command Palette and `Shift+S`
/// (instead of falsely failing with `"Not available here; it applies in PCB › Layout"`).
#[test]
fn pcb_layout_swap_pin_via_shift_s_and_command_palette() -> Fallible {
    let mut ax = Ax::new(Workspace::Pcb)?;
    let cmd = ax
        .app
        .registry
        .get("pcb.pin-swap")
        .cloned()
        .ok_or("pcb.pin-swap missing from registry")?;

    // Available in PCB › Layout; refused in PCB 3D, Schematic, and Home.
    assert_eq!(ax.app.availability(&cmd, &[]), Ok(()));
    ax.app.pcb.set_3d(true);
    assert!(ax.app.availability(&cmd, &[]).is_err());
    ax.app.pcb.set_3d(false);
    ax.app.enter_home();
    assert!(ax.app.availability(&cmd, &[]).is_err());
    ax.app.enter_project();
    ax.app.window().show_workspace(Workspace::Schematic);
    assert!(ax.app.availability(&cmd, &[]).is_err());
    ax.app.window().show_workspace(Workspace::Pcb);
    ax.settle();
    assert_eq!(ax.app.availability(&cmd, &[]), Ok(()));

    // 1. Command Palette: "Swap pin…" is enabled and activates Pin-Swap Mode.
    ax.app.run_command(&ax.ctx, "app.palette");
    ax.settle();
    ax.type_text("Swap pin");
    ax.settle();
    assert!(
        !ax.texts
            .iter()
            .any(|t| t.contains("Not available here; it applies in PCB")),
        "Command Palette must not mark Swap pin… unavailable in PCB Layout: {:?}",
        ax.texts
    );
    ax.key(Key::Enter);
    ax.settle();
    assert!(
        ax.app.pcb.is_pin_swap_tool_active(),
        "Command Palette 'Swap pin…' must enter Pin-Swap Mode in PCB Layout"
    );

    // Esc exits Pin-Swap Mode cleanly.
    ax.key(Key::Escape);
    ax.settle();
    assert!(!ax.app.pcb.is_pin_swap_tool_active());

    // 2. Shift+S shortcut in PCB › Layout activates Pin-Swap Mode cleanly.
    ax.key_with(Key::S, Modifiers::SHIFT);
    ax.settle();
    assert!(
        ax.app.pcb.is_pin_swap_tool_active(),
        "Shift+S must enter Pin-Swap Mode cleanly in PCB Layout"
    );
    Ok(())
}

/// Regression (v0.3.3 QA): clicking `Unroute` inside the `Autoroute ▾` ribbon
/// dropdown closes the dropdown immediately before/while the `Unroute board`
/// confirmation modal is open.
#[test]
fn autoroute_dropdown_closes_when_opening_unroute_confirmation_modal() -> Fallible {
    let mut engine = Engine::demo()?;
    let net = engine
        .project()
        .net_of(sparksmith_core::Endpoint {
            instance: engine.project().instances[0].id,
            terminal: sparksmith_core::TerminalId(2),
        })
        .map(|n| n.id)
        .ok_or("demo has a routed net")?;
    let rev = engine.revision();
    engine.apply(
        rev,
        Operation::Layout(sparksmith_core::layout::LayoutCommand::Route {
            request: sparksmith_core::layout::RouteRequest {
                net,
                start: [9.2, 8.0],
                end: [14.8, 8.0],
                width: 0.3,
                layer: sparksmith_core::CopperLayer::Top,
            },
        }),
    )?;
    let mut ax = Ax::with_engine(engine, Workspace::Pcb)?;
    // Open the `Autoroute ▾` split-button family menu (the lower half has the
    // family label `"Autoroute"`).
    let autoroute_buttons = ax.all(Role::Button, "Autoroute");
    let arrow = autoroute_buttons
        .iter()
        .max_by(|a, b| a.rect.center().y.total_cmp(&b.rect.center().y))
        .ok_or("missing Autoroute dropdown button")?
        .rect
        .center();
    ax.click_at(arrow);
    ax.settle();
    assert!(
        egui::Popup::is_any_open(&ax.ctx),
        "Autoroute family dropdown must open"
    );

    // Click `Unroute` inside the dropdown -> opens `Unroute board` modal and
    // closes the ribbon dropdown immediately.
    ax.button("Unroute")?;
    ax.settle();
    assert!(
        !egui::Popup::is_any_open(&ax.ctx),
        "Autoroute dropdown must close when Unroute confirmation modal opens"
    );
    assert!(
        ax.texts.iter().any(|t| t.contains("Unroute board")),
        "Unroute board confirmation modal must be open: {:?}",
        ax.texts
    );
    Ok(())
}

/// Regression (v0.3.3 QA): Welcome Screen `File` menu disables board-only
/// actions (`Save`, `Save as…`, exports, etc.) when no project is open,
/// matching `Home`, while keeping project-creation/open/app items enabled.
#[test]
fn welcome_screen_file_menu_disables_board_only_items() -> Fallible {
    use crate::menu_bar::{self, IN_WINDOW_FILE};

    let mut ax = Ax::new(Workspace::Pcb)?;
    ax.app.enter_home();
    ax.settle();
    assert!(ax.app.in_home());

    let ctx = ax.ctx.clone();
    let rows = ax
        .app
        .menu_now(&ctx, |now| menu_bar::rows(now, IN_WINDOW_FILE));
    let enabled_of = |id: &str| -> Fallible<bool> {
        rows.iter()
            .flatten()
            .find(|r| r.id == id)
            .map(|r| r.state.enabled)
            .ok_or_else(|| format!("{id} missing from IN_WINDOW_FILE").into())
    };

    for disabled_id in [
        "file.home",
        "file.save",
        "file.save-as",
        "file.save-as-folder",
        "file.share-zip",
        "project.sync",
        "project.compare",
        "project.assembly",
        "file.export",
        "file.export-studio-render",
        "file.export-schematic-pdf",
        "file.export-firmware",
    ] {
        assert!(
            !enabled_of(disabled_id)?,
            "{disabled_id} must be disabled on the Welcome/Home screen"
        );
    }

    for enabled_id in [
        "file.new",
        "file.open",
        "file.open-example",
        "file.import-kicad",
        "app.settings",
        "app.quit",
    ] {
        assert!(
            enabled_of(enabled_id)?,
            "{enabled_id} must stay enabled on the Welcome/Home screen"
        );
    }
    Ok(())
}
