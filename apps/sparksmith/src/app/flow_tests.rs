//! The whole app's frame, headless: one ⌘S over a focused card field writes
//! the typed value (e2e batch F1), by key and through the menu bar, and
//! ⇧⌘U runs on its first press after a workspace change (F6).
use super::*;
use crate::commands::Registry;
use sparksmith_core::model::LabelKind;
use sparksmith_core::schematic::SchematicCommand;
use sparksmith_ui::fonts;

type Fallible<T = ()> = Result<T, Box<dyn std::error::Error>>;

struct Harness {
    app: App,
    ctx: egui::Context,
    dir: tempfile::TempDir,
    frame: eframe::Frame,
    label: sparksmith_core::Id,
}

impl Harness {
    /// The demo with one label, whose card field commits on focus loss, on
    /// the Schematic workspace, with a project file.
    fn new() -> Fallible<Self> {
        let dir = tempfile::tempdir()?;
        let ctx = egui::Context::default();
        fonts::setup_bundled_fonts(&ctx);
        let mut engine = Engine::demo()?;
        engine.apply(
            engine.revision(),
            Operation::Schematic(SchematicCommand::PlaceLabel {
                sheet: None,
                name: "FIRST".into(),
                kind: LabelKind::Local,
                position: crate::schematic_editor::pt([100.0, -100.0]),
                rotation: Default::default(),
                attach: None,
            }),
        )?;
        let label = engine
            .project()
            .labels
            .last()
            .map(|l| l.id)
            .ok_or("label")?;
        let mut files = FileUi::with_directory(
            &ctx,
            rfd::AsyncFileDialog::new(),
            &engine,
            dir.path().to_path_buf(),
        );
        files.adopt(
            &engine,
            Some(dir.path().join("board.sparksmith")),
            None,
            false,
        )?;
        let mut app = App::with_parts(
            &ctx,
            viewport::Viewport::detached(),
            Parts {
                engine,
                files,
                sources: LibrarySources::new(None),
                registry: Arc::new(Registry::standard()),
                keymap_problems: Vec::new(),
                messages: Messages::default(),
                browser_width: chrome::BROWSER_WIDTH,
                #[cfg(target_os = "macos")]
                native_menu: None,
            },
        );
        app.workspace = Workspace::Schematic;
        crate::keys::publish(&ctx, &app.registry);
        Ok(Self {
            app,
            ctx,
            dir,
            frame: eframe::Frame::_new_kittest(),
            label,
        })
    }

    fn path(&self) -> std::path::PathBuf {
        self.dir.path().join("board.sparksmith")
    }

    fn frame(&mut self, events: Vec<egui::Event>) {
        let input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(1380.0, 900.0),
            )),
            events,
            ..Default::default()
        };
        let Self {
            app, ctx, frame, ..
        } = self;
        crate::test_frame::run(ctx, input, |ui| eframe::App::ui(app, ui, frame));
    }

    /// Select the label, give its name field the keyboard and type over it.
    fn type_in_the_field(&mut self, text: &str) -> Fallible {
        self.app
            .schematic
            .edit_label(self.app.engine.project(), self.label);
        self.frame(vec![]);
        self.frame(vec![]);
        assert!(self.ctx.text_edit_focused(), "the field has no keyboard");
        self.frame(vec![
            press(egui::Key::A, egui::Modifiers::COMMAND),
            egui::Event::Text(text.into()),
        ]);
        assert!(self.ctx.text_edit_focused());
        Ok(())
    }

    fn saved_name(&self) -> Fallible<String> {
        let saved = sparksmith_io::read_project(&self.path())?;
        let label = saved.project.label(self.label).ok_or("label")?;
        Ok(label.name.clone())
    }

    /// Frames until the file workflow is idle.
    fn until_saved(&mut self) -> Fallible {
        for _ in 0..500 {
            self.frame(vec![]);
            if !self.app.files.busy() && self.path().exists() {
                self.frame(vec![]);
                return Ok(());
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        Err("the save did not finish".into())
    }
}

fn press(key: egui::Key, modifiers: egui::Modifiers) -> egui::Event {
    egui::Event::Key {
        key,
        physical_key: None,
        pressed: true,
        repeat: false,
        modifiers,
    }
}

/// The messages said so far.
fn said(app: &App) -> String {
    app.messages
        .entries()
        .map(|m| m.text.clone())
        .collect::<Vec<_>>()
        .join("\n")
}

fn assert_saved(h: &Harness) -> Fallible {
    assert_eq!(h.saved_name()?, "TYPED", "the file holds the old value");
    assert!(!h.app.files.dirty(), "the unsaved dot stayed");
    let said = said(&h.app);
    assert!(!said.contains("remain unsaved"), "{said}");
    Ok(())
}

/// F1: one ⌘S by key over a focused field.
#[test]
fn one_command_s_by_key_saves_the_typed_value() -> Fallible {
    let mut h = Harness::new()?;
    h.type_in_the_field("TYPED")?;
    h.frame(vec![press(egui::Key::S, egui::Modifiers::COMMAND)]);
    h.until_saved()?;
    assert_saved(&h)
}

/// F1: one ⌘S through the menu bar over a focused field, as
/// `raw_input_hook` queues it: the system menu takes the key.
#[cfg(target_os = "macos")]
#[test]
fn one_command_s_through_the_menu_saves_the_typed_value() -> Fallible {
    let mut h = Harness::new()?;
    h.type_in_the_field("TYPED")?;
    h.app.menu_runs.push("file.save".into());
    h.frame(vec![]);
    h.until_saved()?;
    assert_saved(&h)
}

/// F6: ⇧⌘U from the schematic opens the review on the first press, also
/// straight after coming from another workspace and with a field focused.
#[test]
fn update_pcb_runs_on_the_first_press() -> Fallible {
    let shift_cmd = egui::Modifiers::COMMAND | egui::Modifiers::SHIFT;
    let pending = |h: &mut Harness| -> Fallible {
        // A part on the schematic that is not on the board yet.
        let first = h.app.engine.project().instances[0].clone();
        h.app.engine.apply(
            h.app.engine.revision(),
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
        Ok(())
    };
    // Settled on the schematic.
    let mut h = Harness::new()?;
    pending(&mut h)?;
    h.frame(vec![]);
    h.frame(vec![]);
    h.frame(vec![press(egui::Key::U, shift_cmd)]);
    assert_eq!(h.app.workspace, Workspace::Pcb, "settled");
    assert!(h.app.pcb.reviewing(), "settled: no review");
    // In the very frame after arriving from the PCB workspace.
    let mut h = Harness::new()?;
    pending(&mut h)?;
    h.app.workspace = Workspace::Pcb;
    h.frame(vec![]);
    h.frame(vec![press(egui::Key::Num2, egui::Modifiers::COMMAND)]);
    assert_eq!(h.app.workspace, Workspace::Schematic, "⌘2");
    h.frame(vec![press(egui::Key::U, shift_cmd)]);
    assert_eq!(h.app.workspace, Workspace::Pcb, "after ⌘2");
    assert!(h.app.pcb.reviewing(), "after ⌘2: no review");
    // With a card field holding the keyboard: held one frame, then run.
    let mut h = Harness::new()?;
    pending(&mut h)?;
    h.type_in_the_field("TYPED")?;
    h.frame(vec![press(egui::Key::U, shift_cmd)]);
    h.frame(vec![]);
    assert_eq!(h.app.workspace, Workspace::Pcb, "over a field");
    assert!(h.app.pcb.reviewing(), "over a field: no review");
    Ok(())
}

/// F4: Messages shows the engine's text in full, and an engine refusal is
/// written for people; internal command names belong to the MCP instructions
/// and the session's schema, outside what this scan reads.
#[test]
fn no_internal_command_names_reach_a_person() -> Fallible {
    fn walk(dir: &std::path::Path, out: &mut Vec<std::path::PathBuf>) -> std::io::Result<()> {
        for entry in std::fs::read_dir(dir)? {
            let path = entry?.path();
            if path.is_dir() {
                walk(&path, out)?;
            } else if path.extension().is_some_and(|e| e == "rs") {
                out.push(path);
            }
        }
        Ok(())
    }
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
    let mut files = Vec::new();
    walk(&root.join("src"), &mut files)?;
    walk(&root.join("../../crates/editor-core/src"), &mut files)?;
    let mut found = Vec::new();
    for file in files {
        let name = file.to_string_lossy();
        // The style checker's own list and its test name them on purpose.
        // Matched by path components, which Windows separates with `\`.
        if file.ends_with("issues/style.rs")
            || file.ends_with("issues/tests.rs")
            || file.ends_with("flow_tests.rs")
            || file.ends_with("editor-core/src/lib.rs")
        {
            continue;
        }
        for (number, line) in std::fs::read_to_string(&file)?.lines().enumerate() {
            if !line.trim_start().starts_with("//")
                && (line.contains("project.preview_update")
                    || line.contains("project.apply_update"))
            {
                found.push(format!("{name}:{}", number + 1));
            }
        }
    }
    assert_eq!(found, Vec::<String>::new());
    Ok(())
}

/// `key` let go, so its next press is a new press.
fn release(key: egui::Key, modifiers: egui::Modifiers) -> egui::Event {
    egui::Event::Key {
        key,
        physical_key: None,
        pressed: false,
        repeat: false,
        modifiers,
    }
}

/// The toasts shown now, oldest first.
fn toasts(app: &App) -> Vec<String> {
    app.toasts.items().map(|t| t.text.clone()).collect()
}

/// ⌘Z in PCB 3D that undoes a schematic step says so, by the step's
/// title and workspace: it no longer looks as if nothing happened.
#[test]
fn undo_in_pcb_names_the_schematic_step_it_took_back() -> Fallible {
    let mut h = Harness::new()?;
    h.app.workspace = Workspace::Pcb;
    h.app.pcb.set_3d(true);
    h.frame(vec![]);
    h.frame(vec![press(egui::Key::Z, egui::Modifiers::COMMAND)]);
    assert!(
        h.app.engine.project().label(h.label).is_none(),
        "not undone"
    );
    let text = "Undid: Place a label · Schematic";
    assert_eq!(toasts(&h.app), [text]);
    assert!(said(&h.app).contains(text), "{}", said(&h.app));
    Ok(())
}

/// ⇧⌘Z says what it applied again.
#[test]
fn redo_names_the_step_it_applied_again() -> Fallible {
    let mut h = Harness::new()?;
    h.app.workspace = Workspace::Pcb;
    h.frame(vec![]);
    h.frame(vec![
        press(egui::Key::Z, egui::Modifiers::COMMAND),
        release(egui::Key::Z, egui::Modifiers::COMMAND),
    ]);
    let shift_cmd = egui::Modifiers::COMMAND | egui::Modifiers::SHIFT;
    h.frame(vec![press(egui::Key::Z, shift_cmd)]);
    assert!(
        h.app.engine.project().label(h.label).is_some(),
        "not redone"
    );
    assert_eq!(toasts(&h.app), ["Redid: Place a label · Schematic"]);
    Ok(())
}

/// Delete on a selection of parts and copper deletes the copper and says
/// which parts it kept, with an info toast.
#[test]
fn delete_on_a_mixed_selection_names_the_kept_parts() -> Fallible {
    use sparksmith_core::layout::{LayoutCommand, RouteRequest};
    let mut h = Harness::new()?;
    let engine = &mut h.app.engine;
    let r1 = engine
        .project()
        .instance_by_designator("R1")
        .ok_or("R1")?
        .id;
    engine.apply(
        engine.revision(),
        Operation::Layout(LayoutCommand::MoveParts {
            moves: vec![sparksmith_core::layout::arrange::PartMove {
                instance: r1,
                position: [10.0, 10.0],
                rotation_deg: 0.0,
                layer: sparksmith_core::Layer::Top,
            }],
            copper: None,
        }),
    )?;
    let net = engine
        .project()
        .net_of(sparksmith_core::Endpoint {
            instance: r1,
            terminal: sparksmith_core::TerminalId(2),
        })
        .ok_or("no net")?
        .id;
    engine.apply(
        engine.revision(),
        Operation::Layout(LayoutCommand::Route {
            request: RouteRequest {
                net,
                start: [11.2, 10.0],
                end: [14.0, 10.0],
                width: 0.3,
                layer: sparksmith_core::Layer::Top.into(),
            },
        }),
    )?;
    h.app.workspace = Workspace::Pcb;
    h.frame(vec![]);
    let project = h.app.engine.project().clone();
    h.app.pcb.select_all(&project);
    let parts = h.app.pcb.selected().parts.len();
    assert!(parts >= 2 && !h.app.pcb.selected().tracks.is_empty());
    h.frame(vec![press(egui::Key::Delete, egui::Modifiers::NONE)]);
    h.frame(vec![]);
    assert!(h.app.engine.project().tracks.is_empty(), "the copper went");
    assert_eq!(
        h.app.engine.project().placements.len(),
        project.placements.len()
    );
    let shown = toasts(&h.app);
    assert!(
        shown
            .iter()
            .any(|t| t.starts_with(&format!("Kept {parts} parts ("))
                && t.contains("R1")
                && t.ends_with(": delete them in the schematic")),
        "{shown:?}"
    );
    Ok(())
}

/// A project-level step (its name, its properties) says Project, not
/// Schematic.
#[test]
fn undo_of_a_project_rename_says_project() -> Fallible {
    let mut h = Harness::new()?;
    h.app.engine.apply(
        h.app.engine.revision(),
        Operation::Schematic(SchematicCommand::RenameProject {
            name: "Renamed board".into(),
        }),
    )?;
    h.app.history(false);
    assert_eq!(toasts(&h.app), ["Undid: Rename the project · Project"]);
    Ok(())
}

/// A step on one part names it: "Move R1", not the registry's "Move a
/// placed part"; a step on several parts keeps the title.
#[test]
fn undo_names_the_one_part_it_took_back() -> Fallible {
    use sparksmith_core::layout::LayoutCommand;
    let mut h = Harness::new()?;
    let project = h.app.engine.project();
    let r1 = project.instance_by_designator("R1").ok_or("R1")?.id;
    let placed = project.placement_of(r1).ok_or("R1 placed")?.clone();
    h.app.engine.apply(
        h.app.engine.revision(),
        Operation::Layout(LayoutCommand::MoveParts {
            moves: vec![sparksmith_core::layout::arrange::PartMove {
                instance: r1,
                position: [placed.position_mm()[0] + 2.0, placed.position_mm()[1]],
                rotation_deg: placed.rotation_deg(),
                layer: placed.layer,
            }],
            copper: None,
        }),
    )?;
    h.app.history(false);
    assert_eq!(toasts(&h.app), ["Undid: Move R1 · PCB"]);
    h.app.history(true);
    assert_eq!(toasts(&h.app), ["Redid: Move R1 · PCB"]);
    let project = h.app.engine.project();
    let r2 = project.instance_by_designator("R2").ok_or("R2")?.id;
    let placed_r1 = project.placement_of(r1).ok_or("R1 placed")?.clone();
    let placed_r2 = project.placement_of(r2).ok_or("R2 placed")?.clone();
    h.app.engine.apply(
        h.app.engine.revision(),
        Operation::Layout(LayoutCommand::MoveParts {
            moves: vec![
                sparksmith_core::layout::arrange::PartMove {
                    instance: r1,
                    position: [placed_r1.position_mm()[0] + 1.0, placed_r1.position_mm()[1]],
                    rotation_deg: placed_r1.rotation_deg(),
                    layer: placed_r1.layer,
                },
                sparksmith_core::layout::arrange::PartMove {
                    instance: r2,
                    position: [placed_r2.position_mm()[0] + 1.0, placed_r2.position_mm()[1]],
                    rotation_deg: placed_r2.rotation_deg(),
                    layer: placed_r2.layer,
                },
            ],
            copper: None,
        }),
    )?;
    h.app.history(false);
    assert_eq!(toasts(&h.app), ["Undid: Move 2 parts · PCB"]);
    h.app.history(true);
    assert_eq!(toasts(&h.app), ["Redid: Move 2 parts · PCB"]);
    Ok(())
}

/// ⌘Z after ⌘Z undoes step after step with one toast, which names the
/// latest step; Messages keeps each. (The app acts on presses, not key
/// repeats, so a key held down undoes once.)
#[test]
fn repeated_undo_replaces_its_toast() -> Fallible {
    let mut h = Harness::new()?;
    h.app.engine.apply(
        h.app.engine.revision(),
        Operation::Schematic(SchematicCommand::MoveLabel {
            label: h.label,
            position: crate::schematic_editor::pt([110.0, -100.0]),
        }),
    )?;
    h.frame(vec![]);
    let cmd = egui::Modifiers::COMMAND;
    h.frame(vec![press(egui::Key::Z, cmd), release(egui::Key::Z, cmd)]);
    assert_eq!(toasts(&h.app), ["Undid: Move a label · Schematic"]);
    h.frame(vec![press(egui::Key::Z, cmd)]);
    assert_eq!(toasts(&h.app), ["Undid: Place a label · Schematic"]);
    let said = said(&h.app);
    assert!(said.contains("Undid: Move a label · Schematic"), "{said}");
    Ok(())
}

/// The toast reads the history's own name for the step, so the two never
/// differ: a step's title and area come from the engine's history.
#[test]
fn the_undo_toast_is_the_history_title() -> Fallible {
    let mut h = Harness::new()?;
    let step = h.app.engine.undo_step().ok_or("no step to undo")?;
    assert_eq!(step.title, "Place a label");
    assert_eq!(step.area, sparksmith_core::Area::Schematic);
    h.app.history(false);
    let toast = format!(
        "Undid: {} · {}",
        step.line(),
        crate::shell::area_label(step.area)
    );
    assert_eq!(toasts(&h.app), [toast]);
    assert_eq!(h.app.engine.redo_step(), Some(step));
    Ok(())
}

/// The demo with a VBUS port on R1's pin 2, whose wire runs to R2's pin 1,
/// and a GND port on R2's pin 2: the VBUS wire and its middle.
fn vbus_and_gnd(
    engine: &mut Engine,
) -> Result<(sparksmith_core::Id, sparksmith_core::geometry::Point), Box<dyn std::error::Error>> {
    let project = engine.project();
    let (r1, r2) = (project.instances[0].id, project.instances[1].id);
    let (from, to) = (
        sparksmith_core::WireEnd::from(flow_ep(r1, 2)),
        sparksmith_core::WireEnd::from(flow_ep(r2, 1)),
    );
    let wire = project
        .wires
        .iter()
        .find(|w| (w.from, w.to) == (from, to) || (w.from, w.to) == (to, from))
        .map(|w| w.id)
        .ok_or("the demo's wire")?;
    let a = sparksmith_core::schematic::pin_position(project, flow_ep(r1, 2)).ok_or("pin")?;
    let b = sparksmith_core::schematic::pin_position(project, flow_ep(r2, 1)).ok_or("pin")?;
    for (name, style, at) in [
        ("VBUS", sparksmith_core::PowerStyle::Bar, flow_ep(r1, 2)),
        ("GND", sparksmith_core::PowerStyle::Ground, flow_ep(r2, 2)),
    ] {
        engine.apply(
            engine.revision(),
            Operation::Schematic(SchematicCommand::PlaceLabel {
                sheet: None,
                name: name.into(),
                kind: LabelKind::Power { style },
                position: crate::schematic_editor::pt([0.0, 0.0]),
                rotation: Default::default(),
                attach: Some(sparksmith_core::schematic::WireTarget::Terminal(at)),
            }),
        )?;
    }
    Ok((wire, [(a[0] + b[0]) / 2.0, (a[1] + b[1]) / 2.0]))
}

fn flow_ep(instance: sparksmith_core::Id, terminal: u32) -> sparksmith_core::Endpoint {
    sparksmith_core::Endpoint {
        instance,
        terminal: sparksmith_core::TerminalId(terminal),
    }
}

/// Z4: whatever tool sends it, a schematic edit that core refuses as a
/// named-net merge opens the review instead of a refusal toast, and the
/// document is unchanged until the review applies.
#[test]
fn a_named_net_merge_refused_by_core_opens_the_review() -> Fallible {
    let mut h = Harness::new()?;
    let (wire, middle) = vbus_and_gnd(&mut h.app.engine)?;
    let before = h.app.engine.document().clone();
    let messages = h.app.messages.len();
    h.app.apply(
        &h.ctx,
        Origin::Canvas,
        Some(Operation::Schematic(SchematicCommand::PlaceLabel {
            sheet: None,
            name: "GND".into(),
            kind: LabelKind::Power {
                style: sparksmith_core::PowerStyle::Ground,
            },
            position: crate::schematic_editor::pt(middle),
            rotation: Default::default(),
            attach: Some(sparksmith_core::schematic::WireTarget::OnWire(
                sparksmith_core::schematic::WirePoint {
                    wire,
                    at: crate::schematic_editor::pt(middle),
                },
            )),
        })),
    );
    assert!(h.app.schematic.reviewing(), "no review: {}", said(&h.app));
    assert_eq!(h.app.engine.document(), &before);
    assert_eq!(h.app.messages.len(), messages, "a refusal was logged");
    assert!(h.app.toasts.is_empty(), "a refusal toast");
    Ok(())
}

/// Run 8, finding 5: a placement says what it joined and how many issues
/// it added, with Undo and Show; a part clear of every wire joins no net.
#[test]
fn a_placement_says_what_it_joined_and_the_issues_it_added() -> Fallible {
    let mut h = Harness::new()?;
    let first = h.app.engine.project().instances[0].clone();
    let total = |h: &mut Harness| {
        let workspace = h.app.workspace;
        h.app
            .issues
            .counted_now(&h.app.engine, workspace)
            .counts()
            .map(|c| c.error + c.warning + c.to_do + c.info)
            .ok_or("not counted")
    };
    let before = total(&mut h)?;
    h.app.apply(
        &h.ctx,
        Origin::Canvas,
        Some(Operation::Instance(
            sparksmith_core::InstanceCommand::Place(sparksmith_core::instances::NewInstance {
                sheet: None,
                component: first.component,
                designator: Some("R9".into()),
                properties: vec![],
                representation: Some(first.representation),
                unit: Some(sparksmith_core::UnitId(1)),
                position: Some(crate::schematic_editor::pt([150.0, -150.0])),
                physical: first.physical,
            }),
        )),
    );
    let added = total(&mut h)? - before;
    assert!(added > 0, "an unwired part adds issues");
    let toast = h.app.toasts.items().last().cloned().ok_or("no toast")?;
    assert_eq!(
        toast.text,
        format!("Placed R9, joining no net; {added} new issues")
    );
    assert_eq!(toast.actions, vec![ToastAction::Undo, ToastAction::Show]);
    Ok(())
}

/// Demo run item 11: the Production dialog belongs to the project it
/// checked; opening another project closes it, so the previous project's
/// written files are never shown for the new one.
#[test]
fn opening_another_project_closes_the_production_dialog() -> Fallible {
    let mut h = Harness::new()?;
    h.app.workspace = Workspace::Pcb;
    assert!(h.app.pcb.on_tool("production", &h.app.engine).is_none());
    h.frame(vec![]);
    assert!(h.app.pcb.production_open());
    let other = Engine::showcase()?.to_file();
    h.app.replace(
        other,
        Some(h.dir.path().join("other.sparksmith")),
        None,
        false,
        None,
    );
    h.frame(vec![]);
    assert!(!h.app.pcb.production_open(), "{}", said(&h.app));
    Ok(())
}

/// Night round 3 (R3-3): ⌘P finds the Board card's setup dialogs by name
/// and by the words a designer types ("drc", "stackup", "net class",
/// "diff pair"), and running one opens that dialog on the PCB, from
/// another workspace and over an open Production dialog.
#[test]
fn the_palette_opens_the_board_setup_dialogs() -> Fallible {
    use crate::commands::PcbDialog as D;
    let mut h = Harness::new()?;
    for (query, id, dialog) in [
        ("drc", "pcb.rules", D::Rules),
        ("design rules", "pcb.rules", D::Rules),
        ("stackup", "pcb.stackup", D::Stackup),
        ("net class", "pcb.net-classes", D::NetClasses),
        ("diff pair", "pcb.high-speed", D::HighSpeed),
        ("high speed", "pcb.high-speed", D::HighSpeed),
    ] {
        h.app.workspace = Workspace::Pcb;
        let active = h.app.active_contexts();
        let hits = h.app.registry.search(query, &[], &active);
        // Letters in order ("drc" in "Draw arc") do not bury it.
        assert!(
            hits.iter().all(|c| !c.id.starts_with("symbol.draw")),
            "{query}: {:?}",
            hits.iter().map(|c| c.id.as_str()).collect::<Vec<_>>()
        );
        let first = hits.first().map(|c| c.id.clone());
        assert_eq!(first.as_deref(), Some(id), "{query}");
        h.app.workspace = Workspace::Schematic;
        h.app.pcb.on_tool("production", &h.app.engine);
        let ctx = h.ctx.clone();
        h.app.run_command(&ctx, id);
        h.frame(vec![]);
        assert_eq!(h.app.workspace, Workspace::Pcb, "{query}");
        assert_eq!(h.app.pcb.open_dialog_now(), Some(dialog), "{query}");
        assert!(!h.app.pcb.production_open(), "{query}");
    }
    Ok(())
}

/// Night round 4 Q2: a refused card action names what was refused and on
/// what ("Can't rotate J1: …"), not only the engine's reason; an operation
/// whose editor named nothing is named by its title. Refused, the document
/// is unchanged.
#[test]
fn a_refusal_toast_names_the_action_and_the_part() -> Fallible {
    let mut h = Harness::new()?;
    let r1 = h
        .app
        .engine
        .project()
        .instance_by_designator("R1")
        .ok_or("R1")?
        .id;
    let placement = h
        .app
        .engine
        .project()
        .placements
        .iter()
        .find(|p| p.instance == r1)
        .ok_or("R1 is not placed")?
        .clone();
    let far = || {
        Some(Operation::Layout(
            sparksmith_core::layout::LayoutCommand::MoveParts {
                moves: vec![sparksmith_core::layout::arrange::PartMove {
                    instance: r1,
                    position: [-1500.0, 9.0],
                    rotation_deg: placement.rotation_deg(),
                    layer: placement.layer,
                }],
                copper: None,
            },
        ))
    };
    let before = h.app.engine.document().clone();
    crate::refusal::name_action(&h.ctx, "rotate R1");
    h.app.apply(&h.ctx, Origin::Command, far());
    assert_eq!(h.app.engine.document(), &before);
    let shown: Vec<_> = h.app.toasts.items().map(|t| t.text.clone()).collect();
    assert_eq!(
        shown,
        ["Can't rotate R1: R1 must stay within -1000 to 2000 mm on each axis"]
    );
    h.app.toasts.dismiss_errors();
    h.app.apply(&h.ctx, Origin::Canvas, far());
    let shown: Vec<_> = h.app.toasts.items().map(|t| t.text.clone()).collect();
    assert_eq!(
        shown,
        ["Can't move several parts together: R1 must stay within -1000 to 2000 mm on each axis"]
    );
    Ok(())
}

/// An edit whose moved parts drag copper that the engine re-routes says
/// so in one toast, with Undo: on the ESP32 board, J1 moved 0.5 mm along
/// the tab's edge by its dimension takes the parts held beside it along,
/// and the USB pair is re-routed as a pair, with the regulator's and the
/// power LED's routes. (A wider board moves the module with J1, so it
/// re-routes nothing.)
#[test]
fn a_reroute_after_a_board_edit_is_one_toast() -> Fallible {
    use sparksmith_core::layout::dimensions::DimensionCommand;
    use sparksmith_core::library::footprint_source::{DimValue, Expr};
    use sparksmith_core::model::board::ConstraintTarget;
    use sparksmith_core::model::dimension::{BoardRef, FeatureRef};
    let mut h = Harness::new()?;
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../examples/esp32-s31-devboard/esp32-s31-devboard.sparksmith");
    h.app.engine = Engine::from_file(sparksmith_io::read_project(&path)?)?;
    h.app.document_replaced();
    let project = h.app.engine.project();
    let j1 = project.instance_by_designator("J1").ok_or("J1")?.id;
    let mut dimension = project
        .part_dimensions
        .iter()
        .find(|d| {
            matches!(d.refs.first(), Some(BoardRef::Part(FeatureRef::Origin {
                target: ConstraintTarget::Placement(p),
            })) if *p == j1)
                && matches!(d.refs.get(1), Some(BoardRef::Board(_)))
        })
        .cloned()
        .ok_or("J1's dimension from the left edge")?;
    dimension.value = Some(DimValue::Expr(Expr("width / 2 + 0.5 mm".into())));
    let moved = Operation::Dimension(DimensionCommand::Edit { dimension });
    h.app.apply(&h.ctx, Origin::Command, Some(moved));
    let shown: Vec<_> = h
        .app
        .toasts
        .items()
        .map(|t| (t.text.clone(), t.actions.clone()))
        .collect();
    // The pair's two halves. IO42 stays: the +3V3 via J1 carries ends
    // 0.128 mm from it, clear of JLCPCB 4-layer's 0.09 mm track to via
    // (PCBWay 4-layer's 0.18 mm re-routed it too).
    assert_eq!(
        shown,
        [(
            "Re-routed 2 connections".to_owned(),
            vec![ToastAction::Undo]
        )]
    );
    Ok(())
}

/// Night finding N7: the project file just opened joins File › Open
/// Recent; a recent file that is gone is removed when chosen, with a toast,
/// and nothing is opened.
#[test]
fn open_recent_keeps_the_project_and_drops_a_missing_file() -> Fallible {
    let mut h = Harness::new()?;
    h.frame(vec![]);
    assert_eq!(h.app.sources.recent_projects(), [h.path()]);
    let gone = h.dir.path().join("gone.sparksmith");
    h.app.sources.remember_project(&gone);
    assert_eq!(h.app.sources.recent_projects(), [gone.clone(), h.path()]);
    h.app.open_recent(gone);
    assert_eq!(h.app.sources.recent_projects(), [h.path()]);
    assert!(!h.app.files.busy(), "nothing is opened");
    let said = said(&h.app);
    assert!(
        said.contains("gone.sparksmith is no longer there; removed from Open Recent"),
        "{said}"
    );
    Ok(())
}

/// The folder is ready before a request is submitted, as it is when the
/// palette offers its entries. Nothing here uses the person's source cache.
fn install_parts_folder(h: &mut Harness, bundle: &sparksmith_core::library::Bundle) -> Fallible {
    use sparksmith_io::library_folder as folder;
    h.app.sources = LibrarySources::new(Some(sparksmith_io::settings::UserDirs {
        config: h.dir.path().join("config"),
        cache: h.dir.path().join("cache"),
    }));
    let path = h.dir.path().join("parts");
    let folder = folder::create_folder_as(&path, "Sample Parts", bundle.library)?;
    folder::write_bundle(&folder, bundle)?;
    h.app.sources.add(path)?;
    h.app.sources.wait()?;
    assert!(
        h.app
            .sources
            .sources()
            .iter()
            .any(|source| source.library() == Some(bundle.library))
    );
    Ok(())
}

#[test]
fn folder_placement_stays_with_the_project_that_requested_it() -> Fallible {
    let context = sparksmith_core::library::standards::Context::fixture()?;
    let _entered = context.enter();
    let mut h = Harness::new()?;
    let (pick, bundle) = crate::part_editor::sample_item()?;
    install_parts_folder(&mut h, &bundle)?;
    h.app.sources.read_bundle(
        &h.app.engine,
        pick.clone(),
        BundlePurpose::Place(Default::default()),
    );
    // An open chooser also holds IDs from this project.
    let selected = h.app.engine.project().instances[0].id;
    h.app
        .schematic
        .palette_mut()
        .open_assign(String::new(), vec![selected]);
    let mut other = Engine::default().to_file();
    other.project.name = "Second project".into();
    h.app.replace(other, None, None, false, None);
    assert!(!h.app.schematic.palette_mut().is_open());
    let before = h.app.engine.document().clone();
    h.app.sources.wait_for_bundle()?;
    h.app.library_bundles();
    assert_eq!(h.app.engine.document(), &before);
    assert_eq!(h.app.engine.project().name, "Second project");
    assert!(h.app.engine.project().instances.is_empty());
    assert!(!h.app.engine.can_undo());

    // The same part explicitly requested in the new project still places.
    h.app.sources.read_bundle(
        &h.app.engine,
        pick,
        BundlePurpose::Place(Default::default()),
    );
    h.app.sources.wait_for_bundle()?;
    h.app.library_bundles();
    assert_eq!(
        h.app.engine.project().instances.len(),
        1,
        "{}",
        said(&h.app)
    );
    Ok(())
}

#[test]
fn folder_assignment_requires_the_instance_version_that_was_chosen() -> Fallible {
    use sparksmith_core::ids::{LibraryId, SourceLineageId};
    use sparksmith_core::{InstanceCommand, LibraryCommand, Query, QueryResult};
    let context = sparksmith_core::library::standards::Context::fixture()?;
    let _entered = context.enter();
    let mut h = Harness::new()?;
    let engine = &mut h.app.engine;
    let part = crate::resolve_parts::demo_part(engine, "Sample-R")?;
    let instance = engine.project().instances[0].id;
    let library = LibraryId(7);
    let fresh: Vec<_> = (1..65).map(SourceLineageId).collect();
    let root = part.erased();
    let name = "Sample Parts".to_owned();
    let QueryResult::Promote(plan) = engine.query(Query::PromotePreview {
        root,
        library,
        name: name.clone(),
        fresh: fresh.clone(),
    })?
    else {
        return Err("missing promotion plan".into());
    };
    engine.apply(
        engine.revision(),
        Operation::Library(LibraryCommand::Promote {
            root,
            library,
            name,
            fresh,
        }),
    )?;
    let pick = library_sources::FolderPick {
        library,
        lineage: plan.bundle.root.lineage,
        revision: plan.bundle.root.revision,
        name: "Sample-R".into(),
    };
    install_parts_folder(&mut h, &plan.bundle)?;
    let purpose = BundlePurpose::Assign(vec![instance]);
    h.app
        .sources
        .read_bundle(&h.app.engine, pick.clone(), purpose.clone());
    h.app.engine.apply(
        h.app.engine.revision(),
        Operation::Instance(InstanceCommand::SetDesignator {
            instance,
            designator: "R27".into(),
        }),
    )?;
    let before = h.app.engine.document().clone();
    let revision = h.app.engine.revision();
    h.app.sources.wait_for_bundle()?;
    h.app.library_bundles();
    assert_eq!(h.app.engine.document(), &before);
    assert_eq!(h.app.engine.revision(), revision);
    assert_eq!(
        h.app
            .engine
            .project()
            .instance(instance)
            .ok_or("instance")?
            .part,
        None
    );

    // A separately opened copy has the same instance IDs and Part records.
    h.app
        .sources
        .read_bundle(&h.app.engine, pick.clone(), purpose.clone());
    let mut copy = h.app.engine.to_file();
    copy.project.name = "Project copy".into();
    h.app.replace(copy, None, None, false, None);
    let before = h.app.engine.document().clone();
    h.app.sources.wait_for_bundle()?;
    h.app.library_bundles();
    assert_eq!(h.app.engine.document(), &before);
    assert!(!h.app.engine.can_undo());

    h.app.sources.read_bundle(&h.app.engine, pick, purpose);
    h.app.sources.wait_for_bundle()?;
    h.app.library_bundles();
    assert_eq!(
        h.app
            .engine
            .project()
            .instance(instance)
            .ok_or("instance")?
            .part,
        Some(part),
        "{}",
        said(&h.app)
    );
    Ok(())
}

/// A flip that a dimension turns into a part over the board's edge is made,
/// and one toast with Undo says so at once: the part with the dimension
/// that put it there, and the connections it opened.
#[test]
fn a_part_put_over_the_boards_edge_is_said_at_once() -> Fallible {
    use sparksmith_core::layout::LayoutCommand;
    let mut h = Harness::new()?;
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../examples/esp32-s31-devboard/esp32-s31-devboard.sparksmith");
    h.app.engine = Engine::from_file(sparksmith_io::read_project(&path)?)?;
    h.app.document_replaced();
    let project = h.app.engine.project();
    let j1 = project.instance_by_designator("J1").ok_or("J1")?.id;
    let at = project.placement_of(j1).cloned().ok_or("placed")?;
    let flip = Operation::Layout(LayoutCommand::MoveParts {
        moves: vec![sparksmith_core::layout::arrange::PartMove {
            instance: j1,
            position: at.position_mm(),
            rotation_deg: at.rotation_deg(),
            layer: sparksmith_core::model::Layer::Bottom,
        }],
        copper: None,
    });
    h.app.apply(&h.ctx, Origin::Command, Some(flip));
    let shown: Vec<_> = h
        .app
        .toasts
        .items()
        .map(|t| (t.text.clone(), t.actions.clone()))
        .collect();
    let [(text, actions)] = shown.as_slice() else {
        return Err(format!("{shown:?}").into());
    };
    // 15 connections. 975986b4 counted 16 on the example as it was then:
    // the board left had the same pads unrouted as before pairs counted
    // coupled out to three pair gaps (A23), and the re-route also took J1's
    // USB receptacle stubs, which ran coupled 0.2 mm apart, as one of its
    // connections. 2bacc472 moved the example to JLCPCB 4-layer (and
    // regenerated it); with that file the same code leaves 15, one fewer,
    // and its later regenerations (f03c8c1c, ecd6a8d6) keep 15. The v0.2
    // clean-break regeneration (06204ad75) leaves 17. Measured
    // by running this test with each commit's example; the board.unrouted
    // naming of A21 (9a6f4cd8) does not enter this count, which is the
    // re-route's own list, and gives 17 with it switched off too.
    assert!(
        text.starts_with(
            "J1 extends beyond the board: J1 · front face to the bottom edge (0 mm). Re-routed "
        ) && text.contains("17 left unrouted (")
            && text.contains("VBUS"),
        "{text}"
    );
    assert_eq!(*actions, [ToastAction::Undo]);
    Ok(())
}

/// Run 4, N3: deleting a keep-out says so, with Undo, as every Layout
/// delete now does; Undo brings it back.
#[test]
fn deleting_a_keepout_says_so_with_undo() -> Fallible {
    use sparksmith_core::layout::fill::FillCommand;
    use sparksmith_core::model::fill::{KeepoutLayers, KeepoutRules, KeepoutSpec};
    let mut h = Harness::new()?;
    let outline = sparksmith_core::library::Outline {
        start: sparksmith_core::units::PointNm::from_mm_f64_rounded([2.0, 2.0])?,
        segments: [[6.0, 2.0], [6.0, 6.0], [2.0, 6.0], [2.0, 2.0]]
            .into_iter()
            .map(|to| {
                Ok::<_, sparksmith_core::Error>(sparksmith_core::library::Segment::Line {
                    to: sparksmith_core::units::PointNm::from_mm_f64_rounded(to)?,
                })
            })
            .collect::<Result<Vec<_>, _>>()?,
    };
    let sparksmith_core::Outcome::KeepoutAdded { keepout } = h.app.engine.apply(
        h.app.engine.revision(),
        Operation::Fill(FillCommand::AddKeepout {
            keepout: Box::new(KeepoutSpec {
                name: "Test".into(),
                outline,
                layers: KeepoutLayers::All,
                forbid: KeepoutRules::default(),
            }),
        }),
    )?
    else {
        return Err("no keepout".into());
    };
    h.app.apply(
        &h.ctx,
        Origin::Command,
        Some(Operation::Fill(FillCommand::DeleteKeepout { id: keepout })),
    );
    assert!(h.app.engine.project().keepout(keepout).is_none());
    let shown: Vec<_> = h
        .app
        .toasts
        .items()
        .map(|t| (t.text.clone(), t.actions.clone()))
        .collect();
    assert_eq!(
        shown,
        [("Deleted the keep-out".to_owned(), vec![ToastAction::Undo])]
    );
    h.app.engine.undo()?;
    assert!(h.app.engine.project().keepout(keepout).is_some());
    Ok(())
}

/// Run 5, A14: a part moved so that its pad lies on another net's pad was
/// taken with no word; only Issues listed the short. The move is still
/// taken (Undo takes it back), and its toast now says the short at once,
/// naming both pads and both nets. A move that makes no short says none.
#[test]
fn a_move_that_shorts_two_nets_says_so_at_once() -> Fallible {
    use sparksmith_core::layout::LayoutCommand;
    let mut h = Harness::new()?;
    h.app.workspace = Workspace::Pcb;
    let project = h.app.engine.project_arc().clone();
    let r1 = project.instance_by_designator("R1").ok_or("R1")?.id;
    let r2 = project.instance_by_designator("R2").ok_or("R2")?.id;
    let placed = project.placement_of(r2).cloned().ok_or("R2 placed")?;
    let net = |instance, terminal| {
        project
            .net_of(sparksmith_core::Endpoint {
                instance,
                terminal: sparksmith_core::TerminalId(terminal),
            })
            .map(|n| project.net_name(n.id))
            .ok_or("demo net")
    };
    let (r2_2, r1_1) = (net(r2, 2)?, net(r1, 1)?);
    assert_ne!(r2_2, r1_1);
    let move_by = |dx: f64| {
        Operation::Layout(LayoutCommand::MoveParts {
            moves: vec![sparksmith_core::layout::arrange::PartMove {
                instance: r2,
                position: [placed.position_mm()[0] + dx, placed.position_mm()[1]],
                rotation_deg: placed.rotation_deg(),
                layer: placed.layer,
            }],
            copper: None,
        })
    };
    // 1 mm to the left: clear of R1, nothing to say about shorts.
    h.app.apply(&h.ctx, Origin::Command, Some(move_by(-1.0)));
    assert!(
        !toasts(&h.app).iter().any(|t| t.contains("Short")),
        "{:?}",
        toasts(&h.app)
    );
    // R2's pad 2 (at x 16.8) onto R1's pad 1 (at x 7.2).
    h.app.apply(&h.ctx, Origin::Command, Some(move_by(-9.6)));
    let said: Vec<_> = h
        .app
        .toasts
        .items()
        .map(|t| (t.text.clone(), t.level, t.actions.clone()))
        .collect();
    let short = format!("Short: R2 pad 2 ({r2_2}) touches R1 pad 1 ({r1_1})");
    assert!(
        said.iter()
            .any(|(text, level, actions)| text.starts_with(&short)
                && *level == Level::Warning
                && actions.contains(&ToastAction::Undo)),
        "{said:?}"
    );
    Ok(())
}

/// DD1 end-to-end regression: from an empty PCB, `10k 0603` via both Enter and
/// click transitions cleanly to Schematic preserving explicit `10 kΩ`
/// Resistance with 0 premature PCB placements; Esc cancel creates 0 unused
/// definitions; a board-only `fiducial` still places directly on the PCB.
#[test]
fn dd1_pcb_place_10k_0603_preserves_value_and_fiducial_stays_on_pcb() -> Fallible {
    use crate::app::ax_harness::Ax;
    use egui::accesskit::Role;

    let _context = sparksmith_core::library::standards::Context::fixture().map(|c| c.enter());
    let (mut engine, _) = crate::file_ui::new_project()?;
    engine.set_context(sparksmith_io::standards::shipped_context()?);
    let mut ax = Ax::with_engine(engine, Workspace::Pcb)?;
    ax.app.enter_project();
    ax.until("shipped generators ready", |ax| {
        ax.app.schematic.palette_ref().shelf_ready()
    })?;
    assert_eq!(ax.app.workspace, Workspace::Pcb);
    assert!(ax.app.engine.project().instances.is_empty());
    assert!(ax.app.engine.project().library.components.is_empty());

    let has_10k_resistance = |inst: &sparksmith_core::model::ComponentInstance| -> bool {
        inst.properties.values().any(|v| {
            matches!(
                v,
                sparksmith_core::fields::FieldOverride::Assigned(
                    sparksmith_core::fields::FieldValue::Quantity { si, .. }
                ) if (si.to_f64() - 10_000.0).abs() < 1e-6
            )
        })
    };

    // 1. Open Place from PCB, type `10k 0603`, press Esc -> 0 unused definitions.
    ax.app.schematic.open_board_place();
    ax.settle();
    ax.frame(vec![egui::Event::Text("10k 0603".into())]);
    ax.settle();
    assert!(
        ax.texts
            .iter()
            .any(|t| t.contains("Enter: Place in Schematic")),
        "PCB Place footer must advertise Place in Schematic: {:?}",
        ax.texts
    );
    ax.key(egui::Key::Escape);
    ax.settle();
    assert!(ax.app.engine.project().instances.is_empty());
    assert!(
        ax.app.engine.project().library.components.is_empty(),
        "cancelling must leave 0 unused definitions"
    );

    // Helper: click centre of schematic canvas once Place tool is armed.
    let place_on_sheet = |ax: &mut Ax, expected_instances: usize| -> Fallible {
        ax.until("component created and Place tool armed", |ax| {
            ax.app.workspace == Workspace::Schematic
                && ax.app.schematic.making().is_none()
                && !ax.app.engine.project().library.components.is_empty()
        })?;
        // Click clear centre of the schematic canvas to place the armed component.
        let center = egui::pos2(ax.window.x * 0.45, ax.window.y * 0.55);
        ax.click_at(center);
        ax.until("instance placed on schematic", |ax| {
            ax.app.engine.project().instances.len() == expected_instances
        })?;
        Ok(())
    };

    // 2. Enter path: from empty PCB, run `10k 0603` via Enter -> transitions to
    //    Schematic, 0 premature PCB placements, R1 keeps explicit 10 kΩ Resistance.
    ax.app.schematic.open_board_place();
    ax.settle();
    ax.frame(vec![egui::Event::Text("10k 0603".into())]);
    ax.settle();
    ax.key(egui::Key::Enter);
    ax.settle();
    assert_eq!(
        ax.app.workspace,
        Workspace::Schematic,
        "Enter on 10k 0603 from PCB must transition to Schematic"
    );
    assert!(
        ax.app.engine.project().placements.is_empty(),
        "PCB must have 0 premature placements"
    );
    place_on_sheet(&mut ax, 1)?;
    assert!(
        ax.app.engine.project().placements.is_empty(),
        "PCB must still have 0 premature placements before Update PCB"
    );
    let r1 = ax
        .app
        .engine
        .project()
        .instances
        .first()
        .ok_or("R1 placed")?;
    assert!(
        has_10k_resistance(r1),
        "R1 must preserve explicit 10 kΩ Resistance, got {:?}",
        r1.properties
    );

    // 3. Click path: return to PCB, open Place, type `10k 0603`, click the row ->
    //    transitions to Schematic and places R2 with explicit 10 kΩ Resistance.
    ax.app.window().show_workspace(Workspace::Pcb);
    ax.settle();
    ax.app.schematic.open_board_place();
    ax.settle();
    ax.frame(vec![egui::Event::Text("10k 0603".into())]);
    ax.settle();
    let row = ax
        .find_prefix(Role::Button, "Chip resistor")
        .or_else(|_| ax.find_prefix(Role::Button, "10 k"))
        .or_else(|_| ax.find_prefix(Role::Button, "Resistor"))?;
    ax.click_at(row.rect.center());
    ax.settle();
    assert_eq!(
        ax.app.workspace,
        Workspace::Schematic,
        "Click on 10k 0603 from PCB must transition to Schematic"
    );
    place_on_sheet(&mut ax, 2)?;
    let r2 = ax
        .app
        .engine
        .project()
        .instances
        .get(1)
        .ok_or("R2 placed")?;
    assert!(
        has_10k_resistance(r2),
        "R2 placed via click must preserve explicit 10 kΩ Resistance, got {:?}",
        r2.properties
    );

    // 4. Board-only mechanical part (`fiducial`) from PCB still places directly on PCB.
    ax.app.window().show_workspace(Workspace::Pcb);
    ax.settle();
    ax.app.schematic.open_board_place();
    ax.settle();
    ax.frame(vec![egui::Event::Text("fiducial".into())]);
    ax.settle();
    ax.key(egui::Key::Enter);
    ax.until("fiducial placed directly on PCB", |ax| {
        ax.app
            .engine
            .project()
            .instances
            .iter()
            .any(|i| i.board_only)
    })?;
    assert_eq!(
        ax.app.workspace,
        Workspace::Pcb,
        "board-only fiducial must stay on PCB workspace"
    );
    assert!(
        !ax.app.engine.project().placements.is_empty(),
        "fiducial must be placed directly on the PCB"
    );
    Ok(())
}
