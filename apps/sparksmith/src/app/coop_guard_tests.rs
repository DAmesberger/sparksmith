//! Regression tests for `app-shell/SHELL-01` (`APP-P0-1-a`, `SYNC-06`, `AUI-6`):
//! direct engine mutations outside `App::apply` must either route through the
//! Co-op reconciler or refuse cleanly without mutating `self.engine`.
use super::ax_harness::{Ax, Fallible};
use super::*;
use crate::collab_ui::LiveSessionStatus;
use sparksmith_assist::collab_client::{CollabSessionHandle, CollabWsFrame};
use sparksmith_assist::model::AgentRole;
use sparksmith_assist::project_sync::{
    LocalSyncRecord, SyncBoardSlug, SyncEntryName, SyncHash, SyncProjectRef, SyncPublisherSlug,
    SyncVisibility,
};
use sparksmith_assist::subagent::{ChangeSet, compute_scorecard};
use sparksmith_core::Operation;
use sparksmith_core::catalog::EntryKey;
use sparksmith_core::collab::CollabOpPayload;
use sparksmith_core::ids::ComponentRef;
use sparksmith_core::instances::blocks::BlockCommand;
use sparksmith_core::layout::CheckSettings;
use sparksmith_core::schematic::SchematicCommand;
use sparksmith_core::schematic::blocks::extract_library_block;
use sparksmith_hub_contract::collab::CollabRole;
use std::sync::mpsc::Receiver;

const SAMPLE_SHA: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

fn coop_guard_lock() -> std::sync::MutexGuard<'static, ()> {
    static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
    LOCK.lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

fn attach_live_coop_room(
    ax: &mut Ax,
    room: &str,
) -> Fallible<Receiver<CollabWsFrame<CollabOpPayload>>> {
    let base_sha = SyncHash::parse(SAMPLE_SHA).ok_or("valid sample sha")?;
    let pref = SyncProjectRef {
        publisher: SyncPublisherSlug::parse("alice").ok_or("pub")?,
        project: SyncEntryName::parse("coop-guard").ok_or("proj")?,
    };
    ax.app.project_sync.record = Some(LocalSyncRecord::new_for_board(
        pref.clone(),
        SyncBoardSlug::main(),
        base_sha,
        SyncVisibility::Private,
        None,
        false,
        1_765_000_000,
        false,
    ));
    let (handle, _ops_tx, _events_tx, out_rx) =
        CollabSessionHandle::for_test(room, "sess-alice", CollabRole::Owner, base_sha, 0);
    ax.app
        .attach_test_coop_room(handle, pref, SyncBoardSlug::main(), base_sha);
    ax.settle();
    assert!(
        ax.app.project_sync.coop.is_editing_live(),
        "test room must be editing live"
    );
    Ok(out_rx)
}

#[test]
fn coop_room_refuses_catalog_place_project_without_mutating_engine() -> Fallible {
    let _guard = coop_guard_lock();
    let mut ax = Ax::new(Workspace::Schematic)?;
    let _out_rx = attach_live_coop_room(&mut ax, "room-guard-place")?;

    let comp = ax
        .app
        .engine
        .project()
        .library
        .components
        .first()
        .ok_or("demo project must hold a published component")?;
    let comp_ref = ComponentRef::new(comp.id, comp.revision);
    let lineage = comp.id;
    let key = EntryKey::Project { lineage };

    let rev_before = ax.app.engine.revision();
    let instances_before = ax.app.engine.project().instances.len();
    ax.app
        .catalog_action(browser_catalog::Action::Place(
            browser_catalog::Item::Project {
                lineage,
                component: Some(comp_ref),
                key,
            },
        ));
    assert_eq!(
        ax.app.engine.revision(),
        rev_before,
        "place_project must not mutate engine during live Co-op"
    );
    assert_eq!(ax.app.engine.project().instances.len(), instances_before);
    Ok(())
}

#[test]
fn coop_room_refuses_part_requests_without_mutating_engine() -> Fallible {
    let _guard = coop_guard_lock();
    let mut ax = Ax::new(Workspace::Part)?;
    let _out_rx = attach_live_coop_room(&mut ax, "room-guard-part")?;

    let rev_before = ax.app.engine.revision();
    let drafts_before = ax.app.engine.drafts().items.len();
    ax.button("Blank component")?;
    ax.settle();

    assert_eq!(
        ax.app.engine.revision(),
        rev_before,
        "part_requests(Blank) must not mutate engine during live Co-op"
    );
    assert_eq!(ax.app.engine.drafts().items.len(), drafts_before);
    Ok(())
}

#[test]
fn coop_room_refuses_subagent_changeset_and_mission_front_door() -> Fallible {
    let _guard = coop_guard_lock();
    let mut ax = Ax::new(Workspace::Pcb)?;
    let _out_rx = attach_live_coop_room(&mut ax, "room-guard-subagent")?;

    let rev_before = ax.app.engine.revision();
    let name_before = ax.app.engine.project().name.clone();
    let scorecard = compute_scorecard(ax.app.engine.project(), &CheckSettings::default(), 1);
    let changeset = ChangeSet::from_operations(
        "cand-1",
        AgentRole::LayoutSandbox,
        rev_before,
        vec![Operation::Schematic(SchematicCommand::RenameProject {
            name: "Bypassed Candidate".into(),
        })],
        scorecard,
    );

    let err = ax
        .app
        .apply_subagent_changeset(&changeset)
        .err()
        .ok_or("apply_subagent_changeset must be refused in live Co-op")?;
    assert!(
        err.contains("Co-op Room"),
        "expected Co-op refusal message, got: {err}"
    );
    assert_eq!(ax.app.engine.revision(), rev_before);
    assert_eq!(ax.app.engine.project().name, name_before);

    let mission_err = ax
        .app
        .run_mission_front_door(
            "Mission edit",
            vec![(
                "schematic.rename_project".to_owned(),
                serde_json::json!({"name": "Bypassed Mission"}),
            )],
        )
        .err()
        .ok_or("run_mission_front_door must be refused in live Co-op")?;
    assert!(
        mission_err.contains("Co-op Room"),
        "expected Co-op refusal message for mission card, got: {mission_err}"
    );
    assert_eq!(ax.app.engine.revision(), rev_before);
    assert_eq!(ax.app.engine.project().name, name_before);
    Ok(())
}

#[test]
fn coop_room_routes_floorplan_batch_and_reference_block_through_reconciler() -> Fallible {
    let _guard = coop_guard_lock();
    let mut ax = Ax::new(Workspace::Pcb)?;
    let out_rx = attach_live_coop_room(&mut ax, "room-guard-routed")?;

    // 1. Floorplan batch must route through coop_apply_automated_ops.
    ax.app.apply_floorplan_batch(
        "Applied floorplan test".into(),
        vec![Operation::Schematic(SchematicCommand::RenameProject {
            name: "Co-op Floorplan Name".into(),
        })],
    );
    assert_eq!(ax.app.engine.project().name, "Co-op Floorplan Name");
    assert!(
        matches!(out_rx.try_recv(), Ok(CollabWsFrame::Op(_))),
        "floorplan batch must broadcast a Co-op Op frame"
    );
    assert!(
        matches!(
            ax.app.project_sync.coop.status,
            LiveSessionStatus::Connected {
                pending_ops: 1,
                ..
            }
        ),
        "expected 1 pending Co-op op after floorplan batch, got {:?}",
        ax.app.project_sync.coop.status
    );

    // 2. Reference layout InstantiateSnapshot must route through coop_apply_local_op.
    let mut src = Engine::demo()?;
    let member_ids: Vec<_> = src
        .project()
        .instances
        .iter()
        .take(1)
        .map(|i| i.id)
        .collect();
    src.apply(
        src.revision(),
        Operation::Block(BlockCommand::Add {
            parts: member_ids,
            name: Some("RefBlock".into()),
        }),
    )?;
    let snapshot = extract_library_block(src.project(), "ref-block", Some("RefBlock"))?;
    let comp_id = src
        .project()
        .library
        .components
        .first()
        .ok_or("demo component")?
        .id;
    ax.app
        .instantiate_reference_snapshot(EntryKey::Project { lineage: comp_id }, snapshot);

    assert!(
        matches!(out_rx.try_recv(), Ok(CollabWsFrame::Op(_))),
        "InstantiateSnapshot must broadcast a Co-op Op frame"
    );
    assert!(
        matches!(
            ax.app.project_sync.coop.status,
            LiveSessionStatus::Connected {
                pending_ops: 2,
                ..
            }
        ),
        "expected 2 pending Co-op ops after InstantiateSnapshot, got {:?}",
        ax.app.project_sync.coop.status
    );
    Ok(())
}
