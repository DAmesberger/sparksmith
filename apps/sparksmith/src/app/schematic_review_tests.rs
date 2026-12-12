//! Beta.2 QA shard 2 in the window: a schematic edit core refuses because
//! it changes the pads of a routed net opens the review instead of a dead
//! end; Add sheet opens the sheet it made.
use super::ax_harness::{Ax, Fallible};
use super::*;
use sparksmith_core::Layer;
use sparksmith_core::layout::{LayoutCommand, RouteRequest};
use sparksmith_core::schematic::{SchematicCommand, WireTarget};
use sparksmith_core::{Endpoint, LabelKind, TerminalId};

fn ep(instance: sparksmith_core::Id, terminal: u32) -> Endpoint {
    Endpoint {
        instance,
        terminal: TerminalId(terminal),
    }
}

fn label(name: &str, at: Endpoint) -> Operation {
    Operation::Schematic(SchematicCommand::PlaceLabel {
        sheet: None,
        name: name.into(),
        kind: LabelKind::Local,
        position: crate::schematic_editor::pt([0.0, 0.0]),
        rotation: Default::default(),
        attach: Some(WireTarget::Terminal(at)),
    })
}

/// Beta.2 QA BUG-S2-01: a label that puts a placed part's pin on a routed
/// net is refused directly; the window opens the review for it, even when
/// no track meets that pin's pad, so the refusal is never a dead end.
#[test]
fn a_label_joining_a_placed_pin_to_routed_copper_opens_the_review() -> Fallible {
    let mut ax = Ax::new(Workspace::Schematic)?;
    let ctx = ax.ctx.clone();
    let project = ax.app.engine.project();
    let (r1, r2) = (project.instances[0].id, project.instances[1].id);
    assert!(
        project.placement_of(r2).is_some(),
        "the demo's R2 is placed"
    );
    let revision = ax.app.engine.revision();
    ax.app.engine.apply(revision, label("SIG", ep(r1, 2)))?;
    let net = ax
        .app
        .engine
        .project()
        .net_of(ep(r1, 2))
        .ok_or("no net")?
        .id;
    let revision = ax.app.engine.revision();
    ax.app.engine.apply(
        revision,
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
    ax.settle();
    let before = ax.app.engine.document().clone();
    let join = label("SIG", ep(r2, 2));
    let revision = ax.app.engine.revision();
    let refused = ax.app.engine.fork().apply(revision, join.clone());
    assert!(
        matches!(&refused, Err(sparksmith_core::Error::Conflict(m)) if m.contains("routed copper")),
        "{refused:?}"
    );
    ax.app.apply(&ctx, Origin::Canvas, Some(join));
    assert_eq!(ax.app.engine.document(), &before, "applied unreviewed");
    assert!(ax.app.schematic.reviewing(), "no review: a dead end");
    Ok(())
}

/// Beta.2 QA BUG-S2-03: Add sheet shows the sheet it made.
#[test]
fn add_sheet_opens_the_new_sheet() -> Fallible {
    let mut ax = Ax::new(Workspace::Schematic)?;
    let ctx = ax.ctx.clone();
    let first = ax.app.schematic.active_sheet();
    let count = ax.app.engine.project().sheets.list.len();
    ax.app.apply(
        &ctx,
        Origin::Command,
        Some(Operation::Schematic(SchematicCommand::AddSheet {
            name: None,
            paper: None,
            orientation: None,
        })),
    );
    let sheets = &ax.app.engine.project().sheets.list;
    assert_eq!(sheets.len(), count + 1);
    let last = sheets.last().ok_or("no sheet")?.id;
    assert_ne!(last, first);
    assert_eq!(ax.app.schematic.active_sheet(), last);
    Ok(())
}
