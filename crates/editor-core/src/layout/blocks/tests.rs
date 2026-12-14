//! The `block.*` commands through the engine: one undo step each,
//! refusals that name what is in the way and change nothing, copper carried
//! or named, and blocks that follow the design's parts.
use super::*;
use crate::instances::blocks::{BlockCommand as B, block_of};
use crate::layout::arrange::{AlignTo, PartMove};
use crate::layout::{LayoutCommand as L, RouteRequest};
use crate::model::Block;
use crate::schematic::{ClipObject, SchematicCommand};
use crate::tests::support::{by_designator, demo_fixture, pt};
use crate::updates::Change;
use crate::{Engine, Operation, Outcome, Query, QueryResult, UnitId, format, instances};

type Fallible<T = ()> = std::result::Result<T, Box<dyn std::error::Error>>;

impl From<L> for Operation {
    fn from(command: L) -> Self {
        Self::Layout(command)
    }
}

impl From<B> for Operation {
    fn from(command: B) -> Self {
        Self::Block(command)
    }
}

fn run(engine: &mut Engine, command: impl Into<Operation>) -> Fallible<Outcome> {
    Ok(engine.apply(engine.revision(), command.into())?)
}

/// The refusal's words; nothing may have changed.
fn refused(engine: &mut Engine, command: impl Into<Operation>) -> Fallible<String> {
    let (before, revision) = (engine.project().clone(), engine.revision());
    let error = engine
        .apply(revision, command.into())
        .err()
        .ok_or("taken")?;
    assert_eq!(engine.project(), &before);
    assert_eq!(engine.revision(), revision);
    Ok(error.to_string())
}

fn mv(instance: Id, position: Point) -> L {
    L::MoveParts {
        moves: vec![PartMove {
            instance,
            position,
            rotation_deg: 0.0,
            layer: Layer::Top,
        }],
        copper: None,
    }
}

/// R1 and R2 of the demo at (10, 10) and (25, 10), a track between them.
fn pair() -> Fallible<(Engine, Id, Id)> {
    let mut engine = Engine::demo()?;
    let (r1, r2) = (by_designator(&engine, "R1")?, by_designator(&engine, "R2")?);
    run(&mut engine, mv(r1, [10.0, 10.0]))?;
    run(&mut engine, mv(r2, [25.0, 10.0]))?;
    let net = engine
        .project()
        .net_of(crate::Endpoint {
            instance: r1,
            terminal: crate::TerminalId(2),
        })
        .map(|n| n.id)
        .ok_or("no net")?;
    run(
        &mut engine,
        L::Route {
            request: RouteRequest {
                net,
                start: [11.2, 10.0],
                end: [23.8, 10.0],
                width: 0.3,
                layer: Layer::Top.into(),
            },
        },
    )?;
    Ok((engine, r1, r2))
}

/// A third resistor on the schematic, not on the board.
fn third(engine: &mut Engine) -> Fallible<Id> {
    let f = demo_fixture(engine)?;
    let outcome = engine.apply(
        engine.revision(),
        Operation::Instance(crate::InstanceCommand::Place(instances::NewInstance {
            sheet: None,
            component: f.r1(),
            designator: Some("R3".into()),
            properties: vec![],
            representation: Some(f.symbol),
            unit: Some(UnitId(1)),
            position: Some(pt([40.0, 0.0])),
            physical: Some(f.physical()),
        })),
    )?;
    let Outcome::InstancePlaced { instance, .. } = outcome else {
        return Err("R3 was not placed".into());
    };
    Ok(instance)
}

fn block(engine: &mut Engine, parts: &[Id], name: Option<&str>) -> Fallible<Id> {
    let outcome = run(
        engine,
        B::Add {
            parts: parts.to_vec(),
            name: name.map(str::to_owned),
        },
    )?;
    match outcome {
        Outcome::BlockAdded { block } => Ok(block),
        other => Err(format!("{other:?}").into()),
    }
}

fn move_block(id: Id, by: Point, turn_deg: f64, flip: bool) -> B {
    BlockMove { by, turn_deg, flip }.command(id)
}

fn near(a: Point, b: Point) -> bool {
    (a[0] - b[0]).abs() < 2e-6 && (a[1] - b[1]).abs() < 2e-6
}

fn at(engine: &Engine, id: Id) -> Fallible<Placement> {
    Ok(engine
        .project()
        .placement_of(id)
        .ok_or("not placed")?
        .clone())
}

#[test]
fn a_block_is_made_named_changed_and_deleted_in_one_step_each() -> Fallible {
    let (mut engine, r1, r2) = pair()?;
    let r3 = third(&mut engine)?;
    let start = engine.project().clone();
    let id = block(&mut engine, &[r2, r1], None)?;
    let made = engine.project().block(id).ok_or("no block")?.clone();
    assert_eq!(
        made,
        Block {
            id,
            name: "Block 1".into(),
            members: vec![r1.min(r2), r1.max(r2)],
            locked: false,
            sheet_region: None,
            outline: Vec::new(),
            template: None,
            blueprint: None,
            slot_bindings: BTreeMap::new(),
            param_values: BTreeMap::new(),
        }
    );
    assert_eq!(engine.project().placements, start.placements);
    engine.undo()?;
    assert_eq!(engine.project(), &start, "one undo step");
    engine.redo()?;
    run(
        &mut engine,
        B::Rename {
            id,
            name: " Converter ".into(),
        },
    )?;
    assert_eq!(engine.project().block(id).ok_or("gone")?.name, "Converter");
    // Its own name in another case is no other block's.
    run(
        &mut engine,
        B::Rename {
            id,
            name: "CONVERTER".into(),
        },
    )?;
    let why = refused(
        &mut engine,
        B::Add {
            parts: vec![r3, r1],
            name: None,
        },
    )?;
    assert!(why.contains("R1 is in the block CONVERTER"), "{why}");
    let why = refused(
        &mut engine,
        B::Add {
            parts: vec![r3],
            name: Some("converter".into()),
        },
    )?;
    assert!(why.contains("already a block CONVERTER"), "{why}");
    for (parts, name, word) in [
        (vec![], None, "at least one part"),
        (vec![r3, r3], None, "R3 is named twice"),
        (vec![99_999], None, "99999"),
        (vec![r3], Some("  "), "needs a name"),
        (vec![r3], Some("a\nb"), "needs a name"),
    ] {
        let name = name.map(str::to_owned);
        let why = refused(&mut engine, B::Add { parts, name })?;
        assert!(why.contains(word), "{why}");
    }
    run(
        &mut engine,
        B::Members {
            id,
            add: vec![r3],
            remove: vec![r2],
        },
    )?;
    assert_eq!(
        engine.project().block(id).ok_or("gone")?.members,
        vec![r1, r3]
    );
    let why = refused(
        &mut engine,
        B::Members {
            id,
            add: vec![],
            remove: vec![r2],
        },
    )?;
    assert!(why.contains("R2 is not in the block CONVERTER"), "{why}");
    let why = refused(
        &mut engine,
        B::Members {
            id,
            add: vec![],
            remove: vec![r1, r3],
        },
    )?;
    assert!(why.contains("would have no part left"), "{why}");
    let before = engine.project().clone();
    run(&mut engine, B::Delete { ids: vec![id] })?;
    assert!(engine.project().blocks.is_empty());
    assert_eq!(engine.project().placements, before.placements);
    assert_eq!(engine.project().tracks, before.tracks);
    engine.undo()?;
    assert_eq!(engine.project(), &before);
    Ok(())
}

/// A new block takes the first free number; a saved and reopened design has
/// its blocks, and one without writes none.
#[test]
fn blocks_are_saved_and_reopened() -> Fallible {
    let (mut engine, r1, r2) = pair()?;
    let empty_tree = format::encode_tree(&engine.to_file())?;
    let empty_blocks = std::str::from_utf8(
        empty_tree
            .get("boards/main/blocks.jsonl")
            .ok_or("missing blocks.jsonl")?
            .as_slice(),
    )?;
    assert_eq!(empty_blocks.lines().count(), 1, "{empty_blocks}");
    let first = block(&mut engine, &[r1], None)?;
    block(&mut engine, &[r2], None)?;
    run(&mut engine, B::Delete { ids: vec![first] })?;
    let again = block(&mut engine, &[r1], None)?;
    assert_ne!(again, first, "an identity is not used twice");
    let names: Vec<&str> = engine
        .project()
        .blocks
        .iter()
        .map(|b| b.name.as_str())
        .collect();
    assert_eq!(names, ["Block 2", "Block 1"]);
    run(
        &mut engine,
        B::BoardLock {
            ids: vec![again],
            locked: true,
        },
    )?;
    let tree = format::encode_tree(&engine.to_file())?;
    let opened = Engine::from_file(format::decode_tree(&tree, format::LoadMode::Full)?)?;
    assert_eq!(opened.project().blocks, engine.project().blocks);
    assert_eq!(format::encode_tree(&opened.to_file())?, tree);
    Ok(())
}

/// A file whose blocks break the rules is refused when it is read.
#[test]
fn a_file_with_a_wrong_block_is_refused() -> Fallible {
    let (mut engine, r1, r2) = pair()?;
    let id = block(&mut engine, &[r1, r2], None)?;
    let wrong = |change: &dyn Fn(&mut Vec<Block>)| -> bool {
        let mut file = engine.to_file();
        change(&mut file.project.blocks);
        Engine::from_file(file).is_err()
    };
    assert!(!wrong(&|_| ()));
    assert!(wrong(&|b| b[0].members.push(99_999)));
    assert!(wrong(&|b| b[0].members.clear()));
    assert!(wrong(&|b| b[0].members.push(r1)));
    assert!(wrong(&|b| b[0].name = " ".into()));
    assert!(wrong(&|b| b[0].id = r1));
    assert!(wrong(&|b| {
        let mut twin = b[0].clone();
        twin.name = "Other".into();
        twin.id = id + 1;
        b.push(twin);
    }));
    Ok(())
}

/// The border is the convex hull of the courtyards of the parts on the
/// board: it holds every point of them, each corner is one, and no margin
/// is added. A part without a courtyard counts with its outline.
#[test]
fn the_border_is_the_hull_of_the_parts() -> Fallible {
    let mut engine = Engine::showcase()?;
    let parts: Vec<Id> = engine
        .project()
        .placements
        .iter()
        .map(|p| p.instance)
        .take(4)
        .collect();
    let id = block(&mut engine, &parts, None)?;
    let project = engine.project();
    let mut points: Vec<Point> = super::super::placed_courtyards(project)
        .iter()
        .filter(|c| parts.contains(&c.instance))
        .flat_map(|c| c.shape.flatten(CHORD_MM))
        .collect();
    let with: BTreeSet<Id> = super::super::placed_courtyards(project)
        .iter()
        .map(|c| c.instance)
        .collect();
    for part in parts.iter().filter(|p| !with.contains(p)) {
        let placement = project.placement_of(*part).ok_or("not placed")?;
        points.extend(super::super::part_envelope(project, placement).ok_or("no outline")?);
    }
    let found = borders(project);
    let [(of, ring)] = &found[..] else {
        return Err("one border".into());
    };
    assert_eq!(*of, id);
    assert!(ring.len() >= 3 && ring.iter().all(|c| points.contains(c)));
    for (k, a) in ring.iter().enumerate() {
        let b = ring[(k + 1) % ring.len()];
        for p in &points {
            let side = (b[0] - a[0]) * (p[1] - a[1]) - (b[1] - a[1]) * (p[0] - a[0]);
            assert!(side >= -1e-9, "{p:?} is outside {a:?}–{b:?}");
        }
    }
    let QueryResult::Blocks(rows) = engine.query(Query::Blocks {})? else {
        return Err("no rows".into());
    };
    assert_eq!(rows[0].board_border, *ring);
    assert_eq!(rows[0].parts.len(), 4);
    assert!(rows[0].parts.iter().all(|p| p.board_side.is_some()));
    Ok(())
}

/// One step moves every part and the copper between them; a whole turn and
/// two flips are where they began.
#[test]
fn a_block_moves_turns_and_flips_as_one() -> Fallible {
    let (mut engine, r1, r2) = pair()?;
    let id = block(&mut engine, &[r1, r2], None)?;
    let before = engine.project().clone();
    run(&mut engine, move_block(id, [2.0, 3.0], 0.0, false))?;
    assert!(near(at(&engine, r1)?.position_mm(), [12.0, 13.0]));
    assert!(near(at(&engine, r2)?.position_mm(), [27.0, 13.0]));
    let track = engine.project().tracks.first().ok_or("no track")?;
    assert!(near(track.start_mm(), [13.2, 13.0]) && near(track.end_mm(), [25.8, 13.0]));
    assert!(engine.rerouted().is_empty());
    engine.undo()?;
    assert_eq!(engine.project(), &before, "one undo step");

    // A quarter turn takes the track between the parts round with them.
    run(&mut engine, move_block(id, [0.0, 0.0], 90.0, false))?;
    let (a, b) = (at(&engine, r1)?, at(&engine, r2)?);
    assert!(near(a.position_mm(), [17.5, 2.5]) && near(b.position_mm(), [17.5, 17.5]));
    assert_eq!((a.rotation_deg(), b.rotation_deg()), (90.0, 90.0));
    let track = engine.project().tracks.first().ok_or("no track")?;
    assert!(
        near(track.start_mm(), [17.5, 3.7]) && near(track.end_mm(), [17.5, 16.3]),
        "{track:?}"
    );
    assert!(engine.rerouted().is_empty(), "{:?}", engine.rerouted());
    for _ in 0..3 {
        run(&mut engine, move_block(id, [0.0, 0.0], 90.0, false))?;
    }
    assert!(near(at(&engine, r1)?.position_mm(), [10.0, 10.0]));
    assert_eq!(at(&engine, r1)?.rotation_deg(), 0.0);

    // Over to the other side, left to right: the connection whose track
    // stays on the top is named.
    run(&mut engine, move_block(id, [0.0, 0.0], 0.0, true))?;
    let (a, b) = (at(&engine, r1)?, at(&engine, r2)?);
    assert!(near(a.position_mm(), [25.0, 10.0]) && near(b.position_mm(), [10.0, 10.0]));
    assert_eq!((a.layer, b.layer), (Layer::Bottom, Layer::Bottom));
    assert_eq!(
        engine.rerouted().unrouted.len(),
        1,
        "{:?}",
        engine.rerouted()
    );
    run(&mut engine, move_block(id, [0.0, 0.0], 0.0, true))?;
    let a = at(&engine, r1)?;
    assert!(near(a.position_mm(), [10.0, 10.0]) && a.layer == Layer::Top);
    assert_eq!(a.rotation_deg(), 0.0);
    Ok(())
}

/// What a flip does to a part is a mirror of the board, left to right: every
/// pad lands where its mirror image is.
#[test]
fn a_flipped_block_is_its_mirror_image() -> Fallible {
    let (mut engine, r1, r2) = pair()?;
    run(
        &mut engine,
        L::MoveParts {
            moves: vec![PartMove {
                instance: r2,
                position: [25.0, 14.0],
                rotation_deg: 30.0,
                layer: Layer::Bottom,
            }],
            copper: None,
        },
    )?;
    let id = block(&mut engine, &[r1, r2], None)?;
    let pads = |engine: &Engine| -> Vec<(Id, crate::PadId, Point)> {
        placed_pads(engine.project())
            .iter()
            .filter(|p| [r1, r2].contains(&p.instance))
            .map(|p| (p.instance, p.pad.id, p.transform.apply([0.4, 0.3])))
            .collect()
    };
    let was = pads(&engine);
    let m = middle(engine.project(), engine.project().block(id).ok_or("gone")?);
    run(&mut engine, move_block(id, [0.0, 0.0], 0.0, true))?;
    let now = pads(&engine);
    assert_eq!(was.len(), now.len());
    for (a, b) in was.iter().zip(&now) {
        assert_eq!((a.0, a.1), (b.0, b.1));
        assert!(near(b.2, [2.0 * m[0] - a.2[0], a.2[1]]), "{a:?} {b:?}");
    }
    Ok(())
}

/// Nothing moves a locked block or one part of it by hand; a locked part
/// refuses the block's move; each is named.
#[test]
fn locks_refuse_and_are_named() -> Fallible {
    let (mut engine, r1, r2) = pair()?;
    let r3 = third(&mut engine)?;
    run(
        &mut engine,
        L::Place {
            instance: r3,
            position: [40.0, 20.0],
            rotation_deg: 0.0,
            layer: Layer::Top,
        },
    )?;
    let id = block(&mut engine, &[r1, r2], Some("Converter"))?;
    run(
        &mut engine,
        B::BoardLock {
            ids: vec![id],
            locked: true,
        },
    )?;
    assert!(!at(&engine, r1)?.locked, "the parts' own locks stay");
    let words = "R1 is in the locked block Converter; unlock the block to";
    let one = PartMove {
        instance: r1,
        position: [11.0, 10.0],
        rotation_deg: 0.0,
        layer: Layer::Top,
    };
    for (command, verb) in [
        (mv(r1, [11.0, 10.0]), "move"),
        (
            L::MoveParts {
                moves: vec![one],
                copper: None,
            },
            "move",
        ),
        (
            L::Align {
                instances: vec![r1, r3],
                to: AlignTo::Right,
            },
            "align",
        ),
    ] {
        let why = refused(&mut engine, command)?;
        assert!(why.contains(&format!("{words} {verb} it")), "{why}");
    }
    let error = super::super::move_refusal(engine.project(), r1, None).ok_or("may move")?;
    assert!(error.to_string().contains(words));
    for (command, verb) in [
        (move_block(id, [1.0, 0.0], 0.0, false), "move"),
        (move_block(id, [0.0, 0.0], 90.0, false), "rotate"),
        (move_block(id, [0.0, 0.0], 0.0, true), "flip"),
    ] {
        let why = refused(&mut engine, command)?;
        let wanted = format!("The block Converter is locked; unlock it to {verb} it");
        assert!(why.contains(&wanted), "{why}");
    }
    // A part outside moves, and so does one the block lets go.
    run(&mut engine, mv(r3, [41.0, 20.0]))?;
    run(
        &mut engine,
        B::Members {
            id,
            add: vec![],
            remove: vec![r1],
        },
    )?;
    run(&mut engine, mv(r1, [11.0, 10.0]))?;
    run(
        &mut engine,
        B::BoardLock {
            ids: vec![id],
            locked: false,
        },
    )?;
    run(
        &mut engine,
        L::LockObjects {
            objects: crate::layout::several::Objects {
                parts: vec![r2],
                ..Default::default()
            },
            locked: true,
        },
    )?;
    let why = refused(&mut engine, move_block(id, [1.0, 0.0], 0.0, false))?;
    assert!(why.contains("R2 is locked"), "{why}");
    Ok(())
}

/// A part a block's move takes over the board's edge is said at once, also
/// when it is turned or flipped there; one that was beyond it already, or a
/// block that stays on the board, says nothing.
#[test]
fn parts_taken_over_the_edge_are_named() -> Fallible {
    let (mut engine, r1, r2) = pair()?;
    // Without copper that would have to stay on the board.
    let tracks = engine.project().tracks.iter().map(|t| t.id).collect();
    run(
        &mut engine,
        L::DeleteObjects {
            objects: crate::layout::several::Objects {
                tracks,
                ..Default::default()
            },
        },
    )?;
    let id = block(&mut engine, &[r1, r2], None)?;
    run(&mut engine, move_block(id, [2.0, 0.0], 0.0, false))?;
    assert!(engine.rerouted().over_edge.is_empty());
    run(&mut engine, move_block(id, [-12.0, 0.0], 0.0, false))?;
    assert_eq!(engine.rerouted().over_edge, ["R1 extends beyond the board"]);
    run(&mut engine, move_block(id, [0.0, 1.0], 0.0, false))?;
    assert!(engine.rerouted().over_edge.is_empty(), "it was there");
    engine.undo()?;
    engine.undo()?;
    run(&mut engine, move_block(id, [-40.0, 0.0], 0.0, false))?;
    assert_eq!(
        engine.rerouted().over_edge,
        ["R1 and 1 more extend beyond the board"]
    );
    Ok(())
}

/// A part that is not on the board yet stays in its block; the move takes
/// the others, and a block with none on the board says so.
#[test]
fn a_part_not_on_the_board_stays_where_it_is() -> Fallible {
    let (mut engine, r1, _) = pair()?;
    let r3 = third(&mut engine)?;
    let id = block(&mut engine, &[r1, r3], None)?;
    run(&mut engine, move_block(id, [1.0, 0.0], 0.0, false))?;
    assert!(near(at(&engine, r1)?.position_mm(), [11.0, 10.0]));
    assert!(engine.project().placement_of(r3).is_none());
    run(
        &mut engine,
        B::Members {
            id,
            add: vec![],
            remove: vec![r1],
        },
    )?;
    let why = refused(&mut engine, move_block(id, [1.0, 0.0], 0.0, false))?;
    assert!(
        why.contains("No part of the block Block 1 is on the board"),
        "{why}"
    );
    assert!(borders(engine.project()).is_empty());
    Ok(())
}

/// A removed part leaves its block and the last one takes the block along;
/// undo brings both back. A pasted copy is in no block.
#[test]
fn a_block_follows_the_designs_parts() -> Fallible {
    let (mut engine, r1, r2) = pair()?;
    let r3 = third(&mut engine)?;
    let id = block(&mut engine, &[r1, r3], None)?;
    let before = engine.project().clone();
    let remove = |engine: &mut Engine, part: Id| -> Fallible {
        let change = Change::RemoveObjects {
            objects: vec![ClipObject::Instance { id: part }],
        };
        engine.apply_update(engine.revision(), change, false)?;
        Ok(())
    };
    remove(&mut engine, r3)?;
    assert_eq!(engine.project().block(id).ok_or("gone")?.members, vec![r1]);
    engine.undo()?;
    assert_eq!(engine.project().blocks, before.blocks);
    run(
        &mut engine,
        B::Members {
            id,
            add: vec![],
            remove: vec![r1],
        },
    )?;
    remove(&mut engine, r3)?;
    assert!(engine.project().blocks.is_empty());
    engine.undo()?;
    engine.undo()?;
    assert_eq!(engine.project().blocks, before.blocks);

    let QueryResult::SheetClip(clip) = engine.query(Query::SheetCopy {
        sheet: None,
        objects: vec![
            ClipObject::Instance { id: r1 },
            ClipObject::Instance { id: r2 },
        ],
        portable: false,
    })?
    else {
        return Err("no clip".into());
    };
    let outcome = engine.apply(
        engine.revision(),
        Operation::Schematic(SchematicCommand::Paste {
            sheet: None,
            clip,
            offset: pt([0.0, -100.0]),
        }),
    )?;
    let Outcome::Pasted { report } = outcome else {
        return Err("not pasted".into());
    };
    for symbol in report.symbols {
        assert!(block_of(engine.project(), symbol.instance).is_none());
    }
    assert_eq!(engine.project().blocks, before.blocks);
    Ok(())
}

/// Several blocks are deleted or locked in one step, and never their parts;
/// naming one twice or none is refused, and a command that changes nothing
/// takes no step.
#[test]
fn several_blocks_are_deleted_and_locked_at_once() -> Fallible {
    let (mut engine, r1, r2) = pair()?;
    let (a, b) = (
        block(&mut engine, &[r1], None)?,
        block(&mut engine, &[r2], None)?,
    );
    let lock = |locked| B::BoardLock {
        ids: vec![a, b],
        locked,
    };
    run(&mut engine, lock(true))?;
    assert!(engine.project().blocks.iter().all(|b| b.locked));
    assert!(!at(&engine, r1)?.locked);
    let revision = engine.revision();
    run(&mut engine, lock(true))?;
    assert_eq!(engine.revision(), revision, "nothing changed");
    run(&mut engine, lock(false))?;
    for (ids, word) in [
        (vec![], "at least one block"),
        (vec![a, a], "named twice"),
        (vec![99_999], "unknown block"),
    ] {
        let why = refused(&mut engine, B::Delete { ids })?;
        assert!(why.contains(word), "{why}");
    }
    let before = engine.project().clone();
    run(&mut engine, B::Delete { ids: vec![a, b] })?;
    assert!(engine.project().blocks.is_empty());
    assert_eq!(engine.project().placements, before.placements);
    assert_eq!(engine.project().tracks, before.tracks);
    engine.undo()?;
    assert_eq!(engine.project(), &before);
    Ok(())
}

/// What a flip leaves behind is named with its net and counted as the checks
/// count it: one entry for each connection the copper graph newly has open.
/// Undo puts everything back.
#[test]
fn a_flip_names_what_it_leaves_as_the_checks_count_it() -> Fallible {
    let mut engine = Engine::showcase()?;
    let parts: Vec<Id> = engine
        .project()
        .placements
        .iter()
        .filter(|p| !p.locked)
        .map(|p| p.instance)
        .take(3)
        .collect();
    let id = block(&mut engine, &parts, None)?;
    let before = engine.project().clone();
    let open = |engine: &Engine| -> BTreeMap<Id, usize> {
        let mut out = BTreeMap::new();
        let graph = crate::layout::CopperGraph::of(engine.project());
        for (a, _) in graph.airwires() {
            *out.entry(a.net).or_default() += 1;
        }
        out
    };
    let was = open(&engine);
    run(&mut engine, move_block(id, [0.0, 0.0], 0.0, true))?;
    let said = engine.rerouted().unrouted.clone();
    assert!(!said.is_empty(), "the flip opened nothing");
    let poured: BTreeSet<Id> = before.fills.iter().filter_map(|f| f.net).collect();
    for (net, now) in open(&engine) {
        // A poured net is counted as its refill will join it.
        if poured.contains(&net) {
            continue;
        }
        let opened = now.saturating_sub(was.get(&net).copied().unwrap_or(0));
        let name = before.net_name(net);
        let named = said.iter().filter(|n| *n == name).count();
        assert_eq!(named, opened, "{name}: {said:?}");
    }
    let line = engine.rerouted().line().ok_or("nothing said")?;
    for name in &said {
        assert!(line.contains(name.as_str()), "{name} is not in {line:?}");
    }
    engine.undo()?;
    assert_eq!(engine.project(), &before);
    Ok(())
}

/// Complex L-shaped `outline` polygon round-trips through `board/blocks.jsonl`,
/// is preserved verbatim by `borders` (concave shape, NOT convex-hulled),
/// transforms under `block.board_move` (translate/rotate/flip), and rejects
/// self-intersecting or degenerate outlines.
#[test]
fn complex_outline_round_trips_and_transforms_under_board_move() -> Fallible {
    use crate::units::PointNm;

    let (mut engine, r1, r2) = pair()?;
    let id = block(&mut engine, &[r1, r2], Some("LBlock"))?;

    // L-shaped concave polygon (6 vertices).
    let l_shape = vec![
        PointNm::from_mm_f64_rounded([10.0, 10.0])?,
        PointNm::from_mm_f64_rounded([30.0, 10.0])?,
        PointNm::from_mm_f64_rounded([30.0, 18.0])?,
        PointNm::from_mm_f64_rounded([20.0, 18.0])?,
        PointNm::from_mm_f64_rounded([20.0, 26.0])?,
        PointNm::from_mm_f64_rounded([10.0, 26.0])?,
    ];
    run(
        &mut engine,
        Operation::Block(B::SetOutline {
            id,
            outline: l_shape.clone(),
        }),
    )?;

    // `borders()` preserves all 6 concave vertices verbatim.
    let brd = borders(engine.project());
    assert_eq!(brd.len(), 1);
    assert_eq!(brd[0].1.len(), 6);
    assert!((brd[0].1[3][0] - 20.0).abs() < 1e-6);
    assert!((brd[0].1[3][1] - 18.0).abs() < 1e-6);

    // Round-trip through file format preserves exact integer-nm vertices.
    let reopened = Engine::from_file(format::roundtrip_tree(&engine.to_file())?)?;
    assert_eq!(reopened.project().blocks, engine.project().blocks);

    // `block.board_move` translates & rotates 90° CCW & flips the L-shaped outline!
    let before_outline = engine.project().block(id).ok_or("missing")?.outline.clone();
    run(
        &mut engine,
        Operation::Block(B::BoardMove {
            id,
            by: [5.0, -2.0],
            turn_deg: 90.0,
            flip: false,
        }),
    )?;
    let after_outline = &engine.project().block(id).ok_or("missing")?.outline;
    assert_eq!(after_outline.len(), 6);
    assert_ne!(after_outline, &before_outline);
    // Bounding box center of L-shape was (20, 18); after +[5, -2] it must be (25, 16).
    let after_mm: Vec<Point> = after_outline.iter().map(|p| p.to_mm_f64()).collect();
    let b = crate::geometry::Bounds::of(after_mm).ok_or("empty bounds")?;
    assert!((b.center()[0] - 25.0).abs() < 1e-3, "cx={}", b.center()[0]);
    assert!((b.center()[1] - 16.0).abs() < 1e-3, "cy={}", b.center()[1]);

    // Clearing outline with empty Vec reverts to derived courtyard hull.
    run(
        &mut engine,
        Operation::Block(B::SetOutline {
            id,
            outline: Vec::new(),
        }),
    )?;
    assert!(
        engine
            .project()
            .block(id)
            .ok_or("missing")?
            .outline
            .is_empty()
    );

    // Self-intersecting bowtie polygon and < 3 vertices must be refused.
    let bowtie = vec![
        PointNm::from_mm_f64_rounded([0.0, 0.0])?,
        PointNm::from_mm_f64_rounded([10.0, 10.0])?,
        PointNm::from_mm_f64_rounded([10.0, 0.0])?,
        PointNm::from_mm_f64_rounded([0.0, 10.0])?,
    ];
    assert!(
        run(
            &mut engine,
            Operation::Block(B::SetOutline {
                id,
                outline: bowtie,
            }),
        )
        .is_err()
    );
    assert!(
        run(
            &mut engine,
            Operation::Block(B::SetOutline {
                id,
                outline: vec![
                    PointNm::from_mm_f64_rounded([0.0, 0.0])?,
                    PointNm::from_mm_f64_rounded([5.0, 0.0])?,
                ],
            }),
        )
        .is_err()
    );
    Ok(())
}

/// Strictly internal-only capture: `block.capture_blueprint` captures internal
/// tracks and vias inside the block boundary, and STRICTLY EXCLUDES tracks
/// exiting the block boundary to external components.
#[test]
fn capture_blueprint_captures_internal_copper_and_excludes_external_tracks() -> Fallible {
    use crate::layout::{LayoutCommand, RouteRequest, ViaRequest};
    use crate::units::PointNm;

    let (mut engine, r1, r2) = pair()?;
    // Start with bare copper so we control every internal vs exiting track explicitly.
    let mut bare = engine.to_file();
    bare.project.tracks.clear();
    bare.project.vias.clear();
    engine = Engine::from_file(bare)?;
    let r3 = third(&mut engine)?;
    // Place R1 & R2 close together inside block [5..25, 10..26], R3 outside at (45, 18).
    run(&mut engine, mv(r1, [12.0, 18.0]))?;
    run(&mut engine, mv(r2, [18.0, 18.0]))?;
    run(
        &mut engine,
        Operation::Layout(LayoutCommand::Place {
            instance: r3,
            position: [45.0, 18.0],
            rotation_deg: 0.0,
            layer: Layer::Top,
        }),
    )?;

    let id = block(&mut engine, &[r1, r2], Some("Stage1"))?;
    let outline = vec![
        PointNm::from_mm_f64_rounded([5.0, 10.0])?,
        PointNm::from_mm_f64_rounded([25.0, 10.0])?,
        PointNm::from_mm_f64_rounded([25.0, 26.0])?,
        PointNm::from_mm_f64_rounded([5.0, 26.0])?,
    ];
    run(&mut engine, Operation::Block(B::SetOutline { id, outline }))?;

    // Find the internal net connecting BOTH R1 and R2 (net 2 in Engine::demo).
    let partition = classify_block_nets(engine.project(), engine.project().block(id).ok_or("blk")?);
    let internal_net = engine
        .project()
        .nets
        .iter()
        .find(|n| {
            partition.internal_nets.contains(&n.id)
                && n.terminals.iter().any(|e| e.instance == r1)
                && n.terminals.iter().any(|e| e.instance == r2)
        })
        .map(|n| n.id)
        .ok_or("expected an internal net connecting R1 and R2")?;

    // Add an internal track & via strictly inside the block, AND an external
    // track leaving the block boundary to (45, 18).
    let r1_pad = placed_pads(engine.project())
        .into_iter()
        .find(|p| {
            p.instance == r1
                && pad_to_net_id(engine.project(), p.instance, &p.pad.number) == Some(internal_net)
        })
        .ok_or("r1 pad")?;
    let r2_pad = placed_pads(engine.project())
        .into_iter()
        .find(|p| {
            p.instance == r2
                && pad_to_net_id(engine.project(), p.instance, &p.pad.number) == Some(internal_net)
        })
        .ok_or("r2 pad")?;
    let p_a = r1_pad.outline().bounds(0.0).center();
    let p_b = r2_pad.outline().bounds(0.0).center();
    let mid = [0.5 * (p_a[0] + p_b[0]), 0.5 * (p_a[1] + p_b[1])];

    run(
        &mut engine,
        Operation::Layout(LayoutCommand::Route {
            request: RouteRequest {
                net: internal_net,
                start: p_a,
                end: p_b,
                width: 0.35,
                layer: CopperLayer::Top,
            },
        }),
    )?;
    run(
        &mut engine,
        Operation::Layout(LayoutCommand::AddVia {
            via: ViaRequest {
                net: internal_net,
                position: mid,
                drill: 0.3,
                diameter: 0.6,
                span: crate::model::ViaSpan::Through,
                tenting: crate::model::ViaTenting::None,
                fill: crate::model::ViaFill::None,
                backdrill: None,
            },
        }),
    )?;
    // External exiting track leaving the block boundary upward (y=18 -> y=34, clearing R2 pad 2).
    run(
        &mut engine,
        Operation::Layout(LayoutCommand::Route {
            request: RouteRequest {
                net: internal_net,
                start: p_b,
                end: [p_b[0], 34.0],
                width: 0.25,
                layer: CopperLayer::Top,
            },
        }),
    )?;

    run(
        &mut engine,
        Operation::Block(B::CaptureBlueprint {
            id,
            source: Some("pre-routed".into()),
            sync_instances: false,
        }),
    )?;

    let bp = engine
        .project()
        .block(id)
        .ok_or("blk")?
        .blueprint
        .as_ref()
        .ok_or("blueprint missing")?;
    assert_eq!(bp.placements.len(), 2);
    assert_eq!(
        bp.routes.len(),
        1,
        "expected ONLY the 1 internal track captured (exiting track excluded), got {:?}",
        bp.routes
    );
    assert_eq!(bp.routes[0].width_nm.get(), 350_000);
    assert_eq!(bp.vias.len(), 1);
    Ok(())
}

/// `block.instance_schematic` + pre-routing Instance 1 +
/// `block.capture_blueprint(sync_instances: true)` automatically copies relative
/// placements & internal copper/vias to a rotated 90° and flipped-to-Bottom
/// Instance 2 with remapped net IDs, while keeping external tracks independent.
#[test]
fn instance_schematic_and_auto_sync_copies_internal_copper_to_rotated_flipped_instance() -> Fallible
{
    use crate::layout::{LayoutCommand, RouteRequest, ViaRequest};
    use crate::units::PointNm;

    let (mut engine, r1, r2) = pair()?;
    let mut bare = engine.to_file();
    bare.project.tracks.clear();
    bare.project.vias.clear();
    engine = Engine::from_file(bare)?;
    run(&mut engine, mv(r1, [12.0, 16.0]))?;
    run(&mut engine, mv(r2, [18.0, 16.0]))?;
    let sheet = engine.project().sheets.first();
    let src_block = block(&mut engine, &[r1, r2], Some("SubBlock"))?;

    // Instance the block on the schematic (1 atomic undo step!).
    let outcome = run(
        &mut engine,
        Operation::Block(B::InstanceSchematic {
            source_block: src_block,
            sheet,
            offset_nm: PointNm::from_mm_f64_rounded([30.0, 0.0])?,
            name: Some("SubBlock 2".into()),
        }),
    )?;
    let inst_block = match outcome {
        Outcome::BlockAdded { block } => block,
        other => return Err(format!("expected BlockAdded, got {other:?}").into()),
    };

    let src_blk = engine.project().block(src_block).ok_or("src block")?;
    let inst_blk = engine.project().block(inst_block).ok_or("inst block")?;
    let link = inst_blk.template.as_ref().ok_or("template link missing")?;
    assert_eq!(link.template_block, src_block);
    assert!(link.auto_sync);
    let r1_slot = src_blk
        .slot_bindings
        .iter()
        .find_map(|(k, &v)| (v == r1).then(|| k.clone()))
        .ok_or("r1 slot missing")?;
    let r2_slot = src_blk
        .slot_bindings
        .iter()
        .find_map(|(k, &v)| (v == r2).then(|| k.clone()))
        .ok_or("r2 slot missing")?;
    let r1_copy = *inst_blk
        .slot_bindings
        .get(&r1_slot)
        .ok_or("r1 copy missing")?;
    let r2_copy = *inst_blk
        .slot_bindings
        .get(&r2_slot)
        .ok_or("r2 copy missing")?;

    // Verify Instance 2's internal net connecting (r1_copy, r2_copy) is distinct
    // from Instance 1's internal net connecting (r1, r2).
    let part1 = classify_block_nets(
        engine.project(),
        engine.project().block(src_block).ok_or("b1")?,
    );
    let part2 = classify_block_nets(
        engine.project(),
        engine.project().block(inst_block).ok_or("b2")?,
    );
    let net1 = engine
        .project()
        .nets
        .iter()
        .find(|n| {
            part1.internal_nets.contains(&n.id)
                && n.terminals.iter().any(|e| e.instance == r1)
                && n.terminals.iter().any(|e| e.instance == r2)
        })
        .map(|n| n.id)
        .ok_or("net1")?;
    let net2 = engine
        .project()
        .nets
        .iter()
        .find(|n| {
            part2.internal_nets.contains(&n.id)
                && n.terminals.iter().any(|e| e.instance == r1_copy)
                && n.terminals.iter().any(|e| e.instance == r2_copy)
        })
        .map(|n| n.id)
        .ok_or("net2")?;
    assert_ne!(
        net1, net2,
        "instanced block must have its own internal net ID"
    );

    // Place Instance 2's anchor rotated 90° and flipped to Bottom!
    run(
        &mut engine,
        Operation::Layout(LayoutCommand::Place {
            instance: r1_copy,
            position: [36.0, 24.0],
            rotation_deg: 90.0,
            layer: Layer::Bottom,
        }),
    )?;

    // Pre-route Instance 1's internal net on Top with a via, plus an external
    // exiting track far outside Instance 1.
    let p_a = placed_pads(engine.project())
        .into_iter()
        .find(|p| {
            p.instance == r1
                && pad_to_net_id(engine.project(), p.instance, &p.pad.number) == Some(net1)
        })
        .ok_or("p_a")?
        .outline()
        .bounds(0.0)
        .center();
    let p_b = placed_pads(engine.project())
        .into_iter()
        .find(|p| {
            p.instance == r2
                && pad_to_net_id(engine.project(), p.instance, &p.pad.number) == Some(net1)
        })
        .ok_or("p_b")?
        .outline()
        .bounds(0.0)
        .center();
    let mid = [0.5 * (p_a[0] + p_b[0]), 0.5 * (p_a[1] + p_b[1])];
    run(
        &mut engine,
        Operation::Layout(LayoutCommand::Route {
            request: RouteRequest {
                net: net1,
                start: p_a,
                end: p_b,
                width: 0.4,
                layer: CopperLayer::Top,
            },
        }),
    )?;
    run(
        &mut engine,
        Operation::Layout(LayoutCommand::AddVia {
            via: ViaRequest {
                net: net1,
                position: mid,
                drill: 0.3,
                diameter: 0.6,
                span: crate::model::ViaSpan::Through,
                tenting: crate::model::ViaTenting::None,
                fill: crate::model::ViaFill::None,
                backdrill: None,
            },
        }),
    )?;
    // Exiting track (leaving Instance 1 downward to y=2, clearing R2 pad 2 -> excluded from blueprint).
    run(
        &mut engine,
        Operation::Layout(LayoutCommand::Route {
            request: RouteRequest {
                net: net1,
                start: p_b,
                end: [p_b[0], 2.0],
                width: 0.2,
                layer: CopperLayer::Top,
            },
        }),
    )?;

    // Capture on Instance 1 with `sync_instances: true` -> auto-syncs Instance 2!
    run(
        &mut engine,
        Operation::Block(B::CaptureBlueprint {
            id: src_block,
            source: Some("inst1".into()),
            sync_instances: true,
        }),
    )?;

    // Verify Instance 2's r2_copy was placed on Bottom at 90° CCW relative offset!
    // In Instance 1, r2 was at (+6, 0) from r1. Rotated 90° CCW around r1_copy=(36, 24)
    // and mirrored along Y (Bottom): local (+6, 0) -> mirror (+6, 0) -> rot90 (0, +6) -> (36, 30)!
    let r2_pl = at(&engine, r2_copy)?;
    let r2_pos = r2_pl.position_mm();
    assert_eq!(r2_pl.layer, Layer::Bottom);
    assert!((r2_pos[0] - 36.0).abs() < 0.05, "x={}", r2_pos[0]);
    assert!((r2_pos[1] - 30.0).abs() < 0.05, "y={}", r2_pos[1]);

    // Verify Instance 2 got its internal track remapped to `net2` on `CopperLayer::Bottom`
    // (mirrored!) and its internal via on `net2`, with NO copy of the exiting track!
    let inst2_tracks: Vec<_> = engine
        .project()
        .tracks
        .iter()
        .filter(|t| t.net == net2)
        .collect();
    assert_eq!(
        inst2_tracks.len(),
        1,
        "expected 1 internal track on net2: {inst2_tracks:?}"
    );
    assert_eq!(inst2_tracks[0].layer, CopperLayer::Bottom);
    assert!((inst2_tracks[0].width_mm() - 0.4).abs() < 1e-4);

    let inst2_vias: Vec<_> = engine
        .project()
        .vias
        .iter()
        .filter(|v| v.net == net2)
        .collect();
    assert_eq!(inst2_vias.len(), 1, "expected 1 internal via on net2");
    Ok(())
}

/// Generic `block.arrange` packs members tightly around the block's anchor with
/// zero courtyard or SMD-pad overlaps (and respects `BlueprintProximity` constraints).
#[test]
fn block_arrange_packs_members_tightly_without_overlap() -> Fallible {
    use crate::model::block::{BlockBlueprint, BlueprintProximity};
    use crate::units::Nm;

    let (mut engine, r1, r2) = pair()?;
    let r3 = third(&mut engine)?;
    // Place r1 (anchor) at (20, 20); r2 far away at (45, 30); r3 unplaced!
    run(&mut engine, mv(r1, [20.0, 20.0]))?;
    run(&mut engine, mv(r2, [45.0, 30.0]))?;
    let id = block(&mut engine, &[r1, r2, r3], Some("GenericBlock"))?;

    run(
        &mut engine,
        Operation::Block(B::SetSlotBinding {
            id,
            slot: "anchor_r".into(),
            instance: Some(r1),
        }),
    )?;
    run(
        &mut engine,
        Operation::Block(B::SetSlotBinding {
            id,
            slot: "near_r".into(),
            instance: Some(r2),
        }),
    )?;
    run(
        &mut engine,
        Operation::Block(B::SetBlueprint {
            id,
            blueprint: Some(BlockBlueprint {
                anchor_slot: Some("anchor_r".into()),
                constraints: vec![BlueprintProximity {
                    slot: "near_r".into(),
                    near_slot: "anchor_r".into(),
                    max_dist_nm: Nm::new(6_000_000)?,
                }],
                ..Default::default()
            }),
        }),
    )?;

    let plan = arrange_block(
        engine.project(),
        &BlockArrangeRequest {
            block: id,
            anchor: None,
            dry_run: false,
        },
    )?;
    assert_eq!(plan.anchor, r1);
    assert!(plan.unplaceable.is_empty(), "{:?}", plan.unplaceable);
    assert_eq!(plan.arranged.len(), 2, "{:?}", plan.arranged);

    let rev = engine.revision();
    let ops: Vec<Operation> = plan.operations.into_iter().map(Operation::Layout).collect();
    engine.apply_all_hosted(rev, ops, crate::Evaluators::default())?;

    let p1 = at(&engine, r1)?.position_mm();
    let p2 = at(&engine, r2)?.position_mm();
    let p3 = at(&engine, r3)?.position_mm();
    assert!(
        crate::geometry::distance(p1, p2) < 8.0,
        "prox-constrained member should be packed tightly near anchor: p1={p1:?}, p2={p2:?}"
    );
    assert!(
        crate::geometry::distance(p1, p3) < 10.0,
        "member should be packed tightly near anchor: p1={p1:?}, p3={p3:?}"
    );
    let overlaps: Vec<_> = super::super::courtyard::findings(engine.project())
        .into_iter()
        .filter(|f| f.code == super::super::courtyard::COURTYARD_OVERLAP)
        .collect();
    assert!(
        overlaps.is_empty(),
        "arranged block must have zero overlaps: {overlaps:?}"
    );
    Ok(())
}

/// Cross-project `extract_library_block` + `block.instantiate_snapshot` imports
/// all member definitions, de-duplicates designators, preserves internal wiring,
/// `SheetBlockRegion`, PCB `outline`, slot-keyed `BlockBlueprint` and remapped `slot_bindings` so
/// `block.apply_blueprint` stamps placements & internal copper in the target project.
#[test]
fn instantiate_snapshot_imports_definitions_wiring_outline_and_blueprint() -> Fallible {
    use crate::layout::LayoutCommand;
    use crate::model::block::SheetBlockRegion;
    use crate::schematic::blocks::extract_library_block;
    use crate::units::{Nm, PointNm};

    let pt = |x: i64, y: i64| -> std::result::Result<PointNm, Box<dyn std::error::Error>> {
        Ok(PointNm::new(Nm::new(x)?, Nm::new(y)?))
    };

    // Build a reference-layout library project with a 2-resistor block, internal
    // wire, sheet_region, PCB outline, and captured BlockBlueprint.
    let (mut src_engine, r1, r2) = pair()?;
    let src_block = block(&mut src_engine, &[r1, r2], Some("BuckRef"))?;
    let sheet_region = SheetBlockRegion {
        sheet: crate::ids::SheetId::FIRST,
        outline: vec![
            pt(0, 0)?,
            pt(20_000_000, 0)?,
            pt(20_000_000, 15_000_000)?,
            pt(0, 15_000_000)?,
        ],
    };
    run(
        &mut src_engine,
        Operation::Block(B::SetSheetRegion {
            id: src_block,
            region: Some(sheet_region.clone()),
        }),
    )?;
    let pcb_outline = vec![
        pt(5_000_000, 5_000_000)?,
        pt(25_000_000, 5_000_000)?,
        pt(25_000_000, 20_000_000)?,
        pt(5_000_000, 20_000_000)?,
    ];
    run(
        &mut src_engine,
        Operation::Block(B::SetOutline {
            id: src_block,
            outline: pcb_outline.clone(),
        }),
    )?;
    run(
        &mut src_engine,
        Operation::Block(B::CaptureBlueprint {
            id: src_block,
            source: Some("datasheet-fig-12".into()),
            sync_instances: false,
        }),
    )?;

    let mut snapshot = extract_library_block(src_engine.project(), "buck-ref", Some("BuckRef"))?;
    assert_eq!(snapshot.instances.len(), 2);
    // A configured design parameter travels with the snapshot.
    snapshot.block.param_values.insert("ratio".into(), 5.0);
    assert!(!snapshot.wires.is_empty(), "internal wire must be captured");
    assert!(snapshot.block.blueprint.is_some());

    // Instantiate into a fresh target project that ALREADY has R1 so refdes
    // de-duplication is exercised!
    let mut target = Engine::demo()?;
    let existing_designators: std::collections::BTreeSet<String> = target
        .project()
        .instances
        .iter()
        .map(|i| i.designator.clone())
        .collect();
    let before_instances = target.project().instances.len();
    let rev = target.revision();
    let outcome = target.apply_hosted(
        rev,
        Operation::Block(B::InstantiateSnapshot {
            snapshot: Box::new(snapshot.clone()),
            sheet: crate::ids::SheetId::FIRST,
            offset_nm: pt(30_000_000, 10_000_000)?,
            board_offset_nm: Some(pt(10_000_000, 5_000_000)?),
            name: None,
        }),
        crate::Evaluators::default(),
    )?;
    let Outcome::BlockAdded {
        block: new_block_id,
    } = outcome
    else {
        return Err("expected BlockAdded".into());
    };
    assert_eq!(target.project().instances.len(), before_instances + 2);
    let blk = target
        .project()
        .block(new_block_id)
        .ok_or("new block missing")?
        .clone();
    assert_eq!(blk.name, "BuckRef");
    assert_eq!(blk.members.len(), 2);
    // All newly placed member designators must not collide with pre-existing ones.
    for &m in &blk.members {
        let inst = target.project().instance(m).ok_or("member missing")?;
        assert!(
            !existing_designators.contains(&inst.designator),
            "designator {} collided with existing project",
            inst.designator
        );
    }
    // Sheet region and PCB outline were shifted cleanly.
    let reg = blk.sheet_region.as_ref().ok_or("sheet_region missing")?;
    assert_eq!(reg.outline[0], pt(30_000_000, 10_000_000)?);
    assert_eq!(blk.outline[0], pt(15_000_000, 10_000_000)?);
    // The slot-keyed blueprint is carried verbatim; only the block's
    // `slot_bindings` are remapped onto the new member IDs, and its
    // `param_values` are preserved.
    let bp = blk.blueprint.as_ref().ok_or("blueprint missing")?;
    assert_eq!(bp.source.as_deref(), Some("datasheet-fig-12"));
    assert_eq!(Some(bp), snapshot.block.blueprint.as_ref());
    assert_eq!(blk.param_values, snapshot.block.param_values);
    assert_eq!(blk.slot_bindings.len(), 2);
    assert_eq!(
        blk.slot_bindings.keys().collect::<Vec<_>>(),
        snapshot.block.slot_bindings.keys().collect::<Vec<_>>()
    );
    assert!(
        blk.slot_bindings
            .values()
            .all(|id| blk.members.contains(id))
    );
    assert!(
        blk.slot_bindings
            .values()
            .all(|id| !snapshot.block.members.contains(id)),
        "slot bindings must point at the new members, not the source ones"
    );
    let anchor_slot = bp.anchor_slot.as_deref().ok_or("anchor_slot missing")?;
    let anchor = *blk
        .slot_bindings
        .get(anchor_slot)
        .ok_or("anchor slot unbound")?;
    assert!(blk.members.contains(&anchor));
    assert_eq!(bp.placements.len(), 2);
    assert!(
        bp.placements
            .iter()
            .all(|p| blk.slot_bindings.contains_key(&p.slot))
    );
    // Internal schematic wire connects the two new members on an internal net.
    let has_internal_net = target.project().nets.iter().any(|n| {
        n.terminals.len() >= 2
            && n.terminals
                .iter()
                .all(|ep| blk.members.contains(&ep.instance))
    });
    assert!(
        has_internal_net,
        "expected internal net between instantiated members"
    );

    // Place anchor on the board and verify `block.apply_blueprint` places the companion member!
    run(
        &mut target,
        Operation::Layout(LayoutCommand::Place {
            instance: anchor,
            position: [20.0, 20.0],
            rotation_deg: 0.0,
            layer: Layer::Top,
        }),
    )?;
    run(
        &mut target,
        Operation::Block(B::ApplyBlueprint {
            id: new_block_id,
            apply_routes: true,
        }),
    )?;
    for &m in &blk.members {
        assert!(
            target.project().placement_of(m).is_some(),
            "member {m} should be placed by block.apply_blueprint"
        );
    }

    // Instantiating a second time reuses imported definitions and creates "BuckRef 2".
    let rev2 = target.revision();
    let outcome2 = target.apply_hosted(
        rev2,
        Operation::Block(B::InstantiateSnapshot {
            snapshot: Box::new(snapshot),
            sheet: crate::ids::SheetId::FIRST,
            offset_nm: pt(60_000_000, 10_000_000)?,
            board_offset_nm: None,
            name: None,
        }),
        crate::Evaluators::default(),
    )?;
    let Outcome::BlockAdded { block: second_id } = outcome2 else {
        return Err("expected BlockAdded".into());
    };
    let blk2 = target.project().block(second_id).ok_or("second block")?;
    assert_eq!(blk2.name, "BuckRef 2");
    Ok(())
}

/// Reproduces an AP63200-style buck converter captured with NO explicit
/// `block.outline` (`len < 3`): wide Top pours (`SW` internal net + `GND`
/// external port net) extending 2–3 mm outside the tight component courtyard
/// hull AND GND stitching vias inside the GND pour / adjacent to member pads
/// must ALL be captured cleanly, while distant external pours & vias stay excluded.
#[test]
fn capture_blueprint_without_outline_captures_wide_pours_and_stitching_vias() -> Fallible {
    use crate::layout::fill::FillCommand;
    use crate::layout::{LayoutCommand, ViaRequest};
    use crate::model::CopperLayer;
    use crate::model::block::BlueprintRouteKind;
    use crate::model::fill::{FillRegion, FillSettings, FillSpec};

    let (mut engine, r1, r2) = pair()?;
    let mut bare = engine.to_file();
    bare.project.tracks.clear();
    bare.project.vias.clear();
    bare.project.fills.clear();

    // Place R1 & R2 tightly at (15, 20) and (20, 20) inside the buck block;
    // leave no explicit block.outline (empty Vec).
    engine = Engine::from_file(bare)?;
    let r3 = third(&mut engine)?;
    run(&mut engine, mv(r1, [15.0, 20.0]))?;
    run(&mut engine, mv(r2, [20.0, 20.0]))?;
    run(
        &mut engine,
        Operation::Layout(LayoutCommand::Place {
            instance: r3,
            position: [50.0, 20.0],
            rotation_deg: 0.0,
            layer: Layer::Top,
        }),
    )?;

    // Connect R2 pin 2 to R3 pin 1 via schematic wire so that net is a true
    // external_port_net (like GND), while R1<->R2 stays strictly internal (like SW).
    run(
        &mut engine,
        Operation::Schematic(SchematicCommand::Connect {
            from: crate::Endpoint {
                instance: r2,
                terminal: crate::TerminalId(2),
            }
            .into(),
            to: crate::Endpoint {
                instance: r3,
                terminal: crate::TerminalId(1),
            }
            .into(),
        }),
    )?;

    let id = block(&mut engine, &[r1, r2], Some("Buck_AP63200"))?;
    let gnd_net = engine
        .project()
        .net_of(crate::Endpoint {
            instance: r2,
            terminal: crate::TerminalId(2),
        })
        .map(|n| n.id)
        .ok_or("missing r2 pin 2 net")?;
    let sw_net = engine
        .project()
        .net_of(crate::Endpoint {
            instance: r1,
            terminal: crate::TerminalId(2),
        })
        .map(|n| n.id)
        .ok_or("missing sw internal net")?;

    let part = classify_block_nets(engine.project(), engine.project().block(id).ok_or("blk")?);
    assert!(part.internal_nets.contains(&sw_net), "SW must be internal");
    assert!(
        part.external_port_nets.contains(&gnd_net),
        "GND must be external port"
    );

    let r1_sw = placed_pads(engine.project())
        .into_iter()
        .find(|p| {
            p.instance == r1
                && pad_to_net_id(engine.project(), p.instance, &p.pad.number) == Some(sw_net)
        })
        .ok_or("r1 sw pad")?
        .outline()
        .bounds(0.0)
        .center();
    let r2_gnd = placed_pads(engine.project())
        .into_iter()
        .find(|p| {
            p.instance == r2
                && pad_to_net_id(engine.project(), p.instance, &p.pad.number) == Some(gnd_net)
        })
        .ok_or("r2 gnd pad")?
        .outline()
        .bounds(0.0)
        .center();
    let r3_gnd = placed_pads(engine.project())
        .into_iter()
        .find(|p| {
            p.instance == r3
                && pad_to_net_id(engine.project(), p.instance, &p.pad.number) == Some(gnd_net)
        })
        .ok_or("r3 gnd pad")?
        .outline()
        .bounds(0.0)
        .center();

    // Add:
    // 1. Wide Top SW pour extending 3.0 mm below the courtyard hull (y down to 16.0).
    // 2. Wide Top GND pour covering R2's GND pad and extending 3.0 mm above/right
    //    (x up to 24.5, y up to 24.0) — well outside the tight courtyard hull!
    // 3. External GND pour around R3 (must NOT be captured!).
    let rect_outline = |x0: f64, y0: f64, x1: f64, y1: f64| {
        outline_from_points(&[[x0, y0], [x1, y0], [x1, y1], [x0, y1]])
    };
    for (name, net, outline) in [
        (
            "SW_POUR",
            sw_net,
            rect_outline(r1_sw[0] - 0.8, 16.0, 20.5, r1_sw[1] + 0.8),
        ),
        (
            "GND_LOCAL",
            gnd_net,
            rect_outline(r2_gnd[0] - 0.8, r2_gnd[1] - 0.8, 24.5, 24.0),
        ),
        (
            "GND_EXT",
            gnd_net,
            rect_outline(
                r3_gnd[0] - 2.0,
                r3_gnd[1] - 2.0,
                r3_gnd[0] + 2.0,
                r3_gnd[1] + 2.0,
            ),
        ),
    ] {
        run(
            &mut engine,
            Operation::Fill(FillCommand::Add {
                fill: Box::new(FillSpec {
                    name: name.into(),
                    net: Some(net),
                    layer: CopperLayer::Top,
                    outline: outline?,
                    region: FillRegion::Drawn,
                    settings: FillSettings::default(),
                    priority: 0,
                }),
            }),
        )?;
    }

    // Add 3 stitching vias belonging to the buck block:
    // - 2 GND stitching vias inside the wide Top GND pour (at (23.5, 23.0) and (24.0, 21.5),
    //   both well outside the tight courtyard hull!)
    // - 1 GND stitching via just outside R2's GND pad (at (r2_gnd.x, r2_gnd.y - 1.5))
    // Plus 1 distant external GND via near R3 (at (48.0, 20.0)) that MUST be excluded.
    for pos in [
        [23.5, 23.0],
        [24.0, 21.5],
        [r2_gnd[0], r2_gnd[1] - 1.5],
        [48.0, 20.0],
    ] {
        run(
            &mut engine,
            Operation::Layout(LayoutCommand::AddVia {
                via: ViaRequest {
                    net: gnd_net,
                    position: pos,
                    drill: 0.3,
                    diameter: 0.6,
                    span: crate::model::ViaSpan::Through,
                    tenting: crate::model::ViaTenting::None,
                    fill: crate::model::ViaFill::None,
                    backdrill: None,
                },
            }),
        )?;
    }

    // Confirm block.outline is empty before capture.
    assert!(engine.project().block(id).ok_or("blk")?.outline.is_empty());

    run(
        &mut engine,
        Operation::Block(B::CaptureBlueprint {
            id,
            source: Some("ap63200-default-outline".into()),
            sync_instances: false,
        }),
    )?;

    let bp = engine
        .project()
        .block(id)
        .ok_or("blk")?
        .blueprint
        .as_ref()
        .ok_or("blueprint missing")?;
    let pours: Vec<_> = bp
        .routes
        .iter()
        .filter(|r| r.kind == BlueprintRouteKind::Pour)
        .collect();
    assert_eq!(
        pours.len(),
        2,
        "expected BOTH wide Top pours (SW + local GND) captured without manual outline, and external R3 pour excluded; got {:?}",
        pours
    );
    assert_eq!(
        bp.vias.len(),
        3,
        "expected ALL 3 local GND stitching vias captured (and distant external via excluded); got {:?}",
        bp.vias
    );
    Ok(())
}

fn place(engine: &mut Engine, instance: Id, position: Point, rot: f64, layer: Layer) -> Fallible {
    let command = if engine.project().placement_of(instance).is_some() {
        L::MoveParts {
            moves: vec![PartMove {
                instance,
                position,
                rotation_deg: rot,
                layer,
            }],
            copper: None,
        }
    } else {
        L::Place {
            instance,
            position,
            rotation_deg: rot,
            layer,
        }
    };
    run(engine, command)?;
    Ok(())
}

fn assert_pose(engine: &Engine, id: Id, position: Point, rot: f64, layer: Layer) -> Fallible {
    let p = at(engine, id)?;
    let pos = p.position_mm();
    assert!(
        (pos[0] - position[0]).abs() < 1e-6 && (pos[1] - position[1]).abs() < 1e-6,
        "{} at {pos:?}, expected {position:?}",
        outline::part_name(engine.project(), id),
    );
    assert!(
        (p.rotation_deg().rem_euclid(360.0) - rot).abs() < 1e-6,
        "{} turned {}, expected {rot}",
        outline::part_name(engine.project(), id),
        p.rotation_deg()
    );
    assert_eq!(
        p.layer,
        layer,
        "{} side",
        outline::part_name(engine.project(), id)
    );
    Ok(())
}

/// Arranging a block whose anchor is on the bottom leaves its top-side
/// parts on the top (BUG-S3-01: they all went to the bottom).
#[test]
fn block_arrange_keeps_every_placed_part_on_its_side() -> Fallible {
    let (mut engine, r1, r2) = pair()?;
    let r3 = third(&mut engine)?;
    place(&mut engine, r1, [20.0, 20.0], 0.0, Layer::Bottom)?;
    place(&mut engine, r2, [40.0, 30.0], 0.0, Layer::Top)?;
    place(&mut engine, r3, [8.0, 30.0], 0.0, Layer::Top)?;
    let id = block(&mut engine, &[r1, r2, r3], None)?;
    let plan = arrange_block(
        engine.project(),
        &BlockArrangeRequest {
            block: id,
            anchor: Some(r1),
            dry_run: false,
        },
    )?;
    assert_eq!(plan.arranged.len(), 2, "{:?}", plan.arranged);
    assert!(plan.arranged.iter().all(|p| p.side == Layer::Top));
    let ops: Vec<Operation> = plan.operations.into_iter().map(Operation::Layout).collect();
    engine.apply_all_hosted(engine.revision(), ops, crate::Evaluators::default())?;
    assert_eq!(at(&engine, r1)?.layer, Layer::Bottom);
    assert_eq!(at(&engine, r2)?.layer, Layer::Top);
    assert_eq!(at(&engine, r3)?.layer, Layer::Top);
    Ok(())
}

/// A linked instance of a three-part template whose blueprint anchor is on
/// the bottom, turned a quarter, and whose other two parts are on the top,
/// unturned; the copies are not on the board yet.
struct Linked {
    instance: Id,
    /// The copy of the template's anchor.
    anchor: Id,
    /// The copies of the template's other two parts.
    others: [Id; 2],
    /// Where those two sit in the template, from its anchor, mm.
    offsets: [Point; 2],
}

fn linked_instance(engine: &mut Engine) -> Fallible<Linked> {
    use crate::units::PointNm;
    let (r1, r2) = (by_designator(engine, "R1")?, by_designator(engine, "R2")?);
    let r3 = third(engine)?;
    place(engine, r1, [20.0, 20.0], 0.0, Layer::Top)?;
    place(engine, r2, [26.0, 20.0], 0.0, Layer::Top)?;
    place(engine, r3, [20.0, 25.0], 0.0, Layer::Top)?;
    let template = block(engine, &[r1, r2, r3], Some("Template"))?;
    let capture = B::CaptureBlueprint {
        id: template,
        source: None,
        sync_instances: false,
    };
    run(engine, capture.clone())?;
    // The blueprint's anchor goes to the bottom, turned a quarter, and the
    // blueprint is captured again (a capture keeps its anchor).
    let t = engine.project().block(template).ok_or("template")?;
    let anchor_slot = t
        .blueprint
        .as_ref()
        .and_then(|bp| bp.anchor_slot.clone())
        .ok_or("no anchor")?;
    let anchor = *t.slot_bindings.get(&anchor_slot).ok_or("anchor slot")?;
    let others: Vec<Id> = [r1, r2, r3].into_iter().filter(|&r| r != anchor).collect();
    let a = at(engine, anchor)?.position_mm();
    let offset = |engine: &Engine, r: Id| -> Fallible<Point> {
        let p = at(engine, r)?.position_mm();
        Ok([p[0] - a[0], p[1] - a[1]])
    };
    let offsets = [offset(engine, others[0])?, offset(engine, others[1])?];
    place(engine, anchor, a, 90.0, Layer::Bottom)?;
    run(engine, capture)?;
    let sheet = engine.project().sheets.first();
    let Outcome::BlockAdded { block: instance } = run(
        engine,
        B::InstanceSchematic {
            source_block: template,
            sheet,
            offset_nm: PointNm::from_mm_f64_rounded([60.0, 0.0])?,
            name: None,
        },
    )?
    else {
        return Err("no instance".into());
    };
    let inst = engine.project().block(instance).ok_or("instance")?;
    let t = engine.project().block(template).ok_or("template")?;
    let copy_of = |orig: Id| -> Fallible<Id> {
        let slot = t
            .slot_bindings
            .iter()
            .find_map(|(s, &v)| (v == orig).then_some(s))
            .ok_or("slot")?;
        Ok(*inst.slot_bindings.get(slot).ok_or("copy")?)
    };
    Ok(Linked {
        instance,
        anchor: copy_of(anchor)?,
        others: [copy_of(others[0])?, copy_of(others[1])?],
        offsets,
    })
}

/// Apply blueprint on a linked instance whose copies were all staged on the
/// top, unturned (as Update PCB stages them), lays them out as the template
/// is: the anchor's copy alone goes to the bottom, turned a quarter, and
/// nothing else changes side or turns (BUG-S3-03: the staged anchor's pose
/// was taken for the block's, so every other part was mirrored and turned).
/// A quarter turn and offset of the instance afterwards is kept by the
/// next Apply blueprint, with one part dragged out of pose snapped back.
#[test]
fn apply_blueprint_on_a_linked_instance_keeps_its_side_and_turn() -> Fallible {
    let (mut engine, _, _) = pair()?;
    let mut bare = engine.to_file();
    bare.project.tracks.clear();
    engine = Engine::from_file(bare)?;
    let l = linked_instance(&mut engine)?;
    let [b, c] = l.others;
    let [ob, oc] = l.offsets;
    // Staged: everything on the top, unturned, in a row.
    place(&mut engine, l.anchor, [12.0, 32.0], 0.0, Layer::Top)?;
    place(&mut engine, b, [20.0, 32.0], 0.0, Layer::Top)?;
    place(&mut engine, c, [28.0, 32.0], 0.0, Layer::Top)?;
    let apply = B::ApplyBlueprint {
        id: l.instance,
        apply_routes: true,
    };
    run(&mut engine, apply.clone())?;
    // The frame is the template's orientation at the anchor's place.
    let a = [12.0, 32.0];
    assert_pose(&engine, l.anchor, a, 90.0, Layer::Bottom)?;
    assert_pose(&engine, b, [a[0] + ob[0], a[1] + ob[1]], 0.0, Layer::Top)?;
    assert_pose(&engine, c, [a[0] + oc[0], a[1] + oc[1]], 0.0, Layer::Top)?;

    // Turn the instance a quarter (about its middle) and slide it; then drag
    // one part out of pose. Apply blueprint keeps the turn and the offset.
    run(
        &mut engine,
        move_block(l.instance, [3.0, -4.0], 90.0, false),
    )?;
    let a2 = at(&engine, l.anchor)?.position_mm();
    assert_pose(&engine, l.anchor, a2, 180.0, Layer::Bottom)?;
    let turned = |o: Point| [a2[0] - o[1], a2[1] + o[0]];
    let (b2, c2) = (turned(ob), turned(oc));
    assert_pose(&engine, b, b2, 90.0, Layer::Top)?;
    place(&mut engine, c, [5.0, 5.0], 0.0, Layer::Top)?;
    run(&mut engine, apply)?;
    assert_pose(&engine, l.anchor, a2, 180.0, Layer::Bottom)?;
    assert_pose(&engine, b, b2, 90.0, Layer::Top)?;
    assert_pose(&engine, c, c2, 90.0, Layer::Top)?;
    Ok(())
}

/// A flipped instance stays flipped: its parts' sides are the template's,
/// inverted, and its turn is kept.
#[test]
fn apply_blueprint_on_a_flipped_linked_instance_keeps_it_flipped() -> Fallible {
    let (mut engine, _, _) = pair()?;
    let mut bare = engine.to_file();
    bare.project.tracks.clear();
    engine = Engine::from_file(bare)?;
    let l = linked_instance(&mut engine)?;
    let [b, c] = l.others;
    let [ob, oc] = l.offsets;
    // Laid out as the template, then flipped left to right as one.
    let a = [12.0, 32.0];
    place(&mut engine, l.anchor, a, 90.0, Layer::Bottom)?;
    place(
        &mut engine,
        b,
        [a[0] + ob[0], a[1] + ob[1]],
        0.0,
        Layer::Top,
    )?;
    place(
        &mut engine,
        c,
        [a[0] + oc[0], a[1] + oc[1]],
        0.0,
        Layer::Top,
    )?;
    run(&mut engine, move_block(l.instance, [0.0, 0.0], 0.0, true))?;
    let (pa, pb, pc) = (at(&engine, l.anchor)?, at(&engine, b)?, at(&engine, c)?);
    assert_eq!(
        (pa.layer, pb.layer, pc.layer),
        (Layer::Top, Layer::Bottom, Layer::Bottom)
    );
    place(&mut engine, c, [5.0, 5.0], 0.0, Layer::Top)?;
    run(
        &mut engine,
        B::ApplyBlueprint {
            id: l.instance,
            apply_routes: true,
        },
    )?;
    assert_pose(
        &engine,
        l.anchor,
        pa.position_mm(),
        pa.rotation_deg(),
        Layer::Top,
    )?;
    assert_pose(
        &engine,
        b,
        pb.position_mm(),
        pb.rotation_deg(),
        Layer::Bottom,
    )?;
    assert_pose(
        &engine,
        c,
        pc.position_mm(),
        pc.rotation_deg(),
        Layer::Bottom,
    )?;
    Ok(())
}

/// Beta.2 QA BUG-S3-05: an instance of "Block 1" is "Block 2" (it was
/// "Block 1 2"); a name with no number counts from 2.
#[test]
fn an_instance_counts_on_from_its_templates_number() -> Fallible {
    use crate::units::PointNm;
    let (mut engine, r1, r2) = pair()?;
    let id = block(&mut engine, &[r1, r2], None)?;
    assert_eq!(engine.project().block(id).ok_or("block")?.name, "Block 1");
    let sheet = engine.project().sheets.first();
    let instance = |engine: &mut Engine, source: Id| -> Fallible<String> {
        let Outcome::BlockAdded { block } = run(
            engine,
            B::InstanceSchematic {
                source_block: source,
                sheet,
                offset_nm: PointNm::from_mm_f64_rounded([60.0, 0.0])?,
                name: None,
            },
        )?
        else {
            return Err("no instance".into());
        };
        Ok(engine
            .project()
            .block(block)
            .ok_or("instance")?
            .name
            .clone())
    };
    assert_eq!(instance(&mut engine, id)?, "Block 2");
    assert_eq!(instance(&mut engine, id)?, "Block 3");
    run(
        &mut engine,
        B::Rename {
            id,
            name: "Buck".into(),
        },
    )?;
    assert_eq!(instance(&mut engine, id)?, "Buck 2");
    Ok(())
}
