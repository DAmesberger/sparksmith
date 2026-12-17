use crate::layout::outline::BoardCommand;
use crate::library::{ComponentDefinition, Definition, DefinitionMeta};
use crate::{Engine, LibraryCommand, Operation, Result};
use std::sync::Arc;

#[test]
fn adopt_shared_library_noop_when_unchanged_preserves_component_undo_and_redo() -> Result<()> {
    let mut engine = Engine::demo()?;
    let before_count = engine.drafts().items.len();
    let r0 = engine.revision();
    engine.apply(
        r0,
        Operation::Library(LibraryCommand::NewDraft {
            meta: DefinitionMeta {
                name: "Originator Draft".into(),
                ..Default::default()
            },
            definition: Definition::Component(ComponentDefinition::default()),
        }),
    )?;
    assert_eq!(engine.drafts().items.len(), before_count + 1);
    let project_ptr = Arc::as_ptr(&engine.document().project);
    let drafts_ptr = Arc::as_ptr(&engine.document().drafts);

    // Re-adopting the identical shared library state must be a no-op so
    // the originator's Area::Component undo/redo targets stay intact.
    let snapshot_lib = engine.project().library.clone();
    let snapshot_drafts = engine.drafts().clone();
    let next_def = engine.project().next_definition_id;
    let name = engine.project().name.clone();
    let mat = engine.project().material_table;
    engine.adopt_shared_library(&snapshot_lib, &snapshot_drafts, next_def, &name, mat);

    assert_eq!(Arc::as_ptr(&engine.document().project), project_ptr);
    assert_eq!(Arc::as_ptr(&engine.document().drafts), drafts_ptr);

    engine.undo()?;
    assert_eq!(
        engine.drafts().items.len(),
        before_count,
        "undo must remove the originator draft"
    );
    engine.redo()?;
    assert_eq!(
        engine.drafts().items.len(),
        before_count + 1,
        "redo must restore the originator draft"
    );
    Ok(())
}

#[test]
fn adopt_shared_library_newer_sibling_edit_protects_history_and_sibling_undo() -> Result<()> {
    let mut main = Engine::demo()?;
    let mut sensor = Engine::demo()?;

    // Main resizes its board (board-local undo step).
    let r0 = main.revision();
    main.apply(
        r0,
        Operation::Board(BoardCommand::SetRectangle { size: [70.0, 40.0] }),
    )?;

    // Sensor creates a draft D1.
    let sr = sensor.revision();
    let before_count = sensor.drafts().items.len();
    sensor.apply(
        sr,
        Operation::Library(LibraryCommand::NewDraft {
            meta: DefinitionMeta {
                name: "Sensor Draft D1".into(),
                ..Default::default()
            },
            definition: Definition::Component(ComponentDefinition::default()),
        }),
    )?;

    // Propagate D1 to main: main's resize undo must preserve D1.
    main.adopt_shared_library(
        &sensor.project().library,
        sensor.drafts(),
        sensor.project().next_definition_id,
        &sensor.project().name,
        sensor.project().material_table,
    );
    assert_eq!(main.drafts().items.len(), before_count + 1);
    main.undo()?;
    assert_eq!(main.drafts().items.len(), before_count + 1);

    // Main now creates a newer draft D2 and propagates back to sensor.
    let mr = main.revision();
    main.apply(
        mr,
        Operation::Library(LibraryCommand::NewDraft {
            meta: DefinitionMeta {
                name: "Main Draft D2".into(),
                ..Default::default()
            },
            definition: Definition::Component(ComponentDefinition::default()),
        }),
    )?;
    assert_eq!(main.drafts().items.len(), before_count + 2);
    sensor.adopt_shared_library(
        &main.project().library,
        main.drafts(),
        main.project().next_definition_id,
        &main.project().name,
        main.project().material_table,
    );
    assert_eq!(sensor.drafts().items.len(), before_count + 2);

    // Undoing sensor's superseded older step must NOT silently clobber D2.
    sensor.undo()?;
    assert!(
        sensor
            .drafts()
            .items
            .iter()
            .any(|d| d.meta.name == "Main Draft D2"),
        "newer sibling draft D2 must not be clobbered"
    );
    Ok(())
}
