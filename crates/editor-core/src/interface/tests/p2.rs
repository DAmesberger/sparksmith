//! Pillar 2 (`v0.2.0-beta.2`) core tests: atomic `ConnectorPoseRead` +
//! `LinkParamRead` readback, `CopperImpact` preview accuracy, bit-exact
//! single-step undo/redo, idempotency, and zero false `assembly.cycle`.
use super::b3::{first_placed, publish, with_openings};
use super::{Fallible, Tier};
use crate::ids::ContentHash;
use crate::interface::assembly_link::{
    self, AssemblyCommand, AssemblyRead, ConnectorPoseRead, LinkParamRead, ObjectKind,
};
use crate::layout::fill::FillCommand;
use crate::layout::{LayoutCommand, RouteEditSet, RouteRequest};
use crate::library::footprint_source::ParamName;
use crate::model::CopperLayer;
use crate::model::fill::{FillRegion, FillSettings, FillSpec};
use crate::units::Nm;
use crate::{Operation, Outcome};

fn empty_read(hash: u8) -> AssemblyRead {
    AssemblyRead {
        label: "Outer Frame".into(),
        assembly_hint: "frame.sc".into(),
        design_hint: "board.sc".into(),
        component: "Board".into(),
        file_sha256: ContentHash([hash; 32]),
        board_revision: Some(1),
        references: Vec::new(),
        bindings: Vec::new(),
        consumers: Vec::new(),
        board_sha256: None,
        unexported: Vec::new(),
        clearance: None,
        connector_poses: Vec::new(),
        link_parameters: Vec::new(),
    }
}

#[test]
fn connector_pose_and_link_param_atomic_update_with_copper_impact_and_exact_undo() -> Fallible {
    let mut engine = with_openings()?;
    let _ = publish(&mut engine, Tier::Mechanical)?;
    let (j1_id, ..) = first_placed(&engine)?;
    let j1_designator = engine
        .project()
        .instance(j1_id)
        .ok_or("missing J1 instance")?
        .designator
        .clone();

    let [bw, bh] = engine.project().board_size_mm();
    // Position J1 near the right board edge so a +5.000 mm shift along +X pulls
    // J1's pad cleanly away from its interior routed track (opening an airwire).
    let j1_initial_layer = engine
        .project()
        .placement_of(j1_id)
        .ok_or("J1 placement")?
        .layer;
    let rev = engine.revision();
    engine.apply(
        rev,
        Operation::Layout(LayoutCommand::MoveParts {
            moves: vec![crate::layout::arrange::PartMove {
                instance: j1_id,
                position: [bw - 8.0, bh * 0.5],
                rotation_deg: 0.0,
                layer: j1_initial_layer,
            }],
            copper: None,
        }),
    )?;

    // Find a 2-pad net touching J1 and route a track on it + add a copper fill
    // so the +5.000 mm shift produces measurable CopperImpact.
    let pads = crate::layout::pads(engine.project());
    let j1_pad = pads
        .iter()
        .find(|p| {
            p.instance == j1_id
                && pads
                    .iter()
                    .any(|other| other.net == p.net && other.instance != j1_id)
        })
        .ok_or("J1 has a net shared with another part")?
        .clone();
    let other_pad = pads
        .iter()
        .find(|p| p.net == j1_pad.net && p.instance != j1_id)
        .ok_or("other pad on J1 net")?
        .clone();
    let net_id = j1_pad.net;

    let clear_y = bh - 4.0;
    let rev = engine.revision();
    engine.apply(
        rev,
        Operation::Layout(LayoutCommand::ApplyRoute {
            edits: RouteEditSet {
                add: vec![
                    RouteRequest {
                        net: net_id,
                        start: other_pad.position,
                        end: [other_pad.position[0], clear_y],
                        width: 0.25,
                        layer: CopperLayer::Top,
                    },
                    RouteRequest {
                        net: net_id,
                        start: [other_pad.position[0], clear_y],
                        end: [j1_pad.position[0], clear_y],
                        width: 0.25,
                        layer: CopperLayer::Top,
                    },
                    RouteRequest {
                        net: net_id,
                        start: [j1_pad.position[0], clear_y],
                        end: j1_pad.position,
                        width: 0.25,
                        layer: CopperLayer::Top,
                    },
                ],
                ..Default::default()
            },
        }),
    )?;

    let rev = engine.revision();
    engine.apply(
        rev,
        Operation::Fill(FillCommand::Add {
            fill: Box::new(FillSpec {
                name: "GND_POUR".into(),
                net: Some(net_id),
                layer: CopperLayer::Bottom,
                region: FillRegion::Board,
                outline: crate::library::Outline::from_polygon_mm(&[
                    [2.0, 2.0],
                    [bw - 2.0, 2.0],
                    [bw - 2.0, bh - 2.0],
                    [2.0, bh - 2.0],
                ])?,
                priority: 0,
                settings: FillSettings::default(),
            }),
        }),
    )?;

    // Link a native `.sc` design.
    let rev = engine.revision();
    let link_id = match engine.apply(
        rev,
        Operation::Assembly(AssemblyCommand::RecordLink {
            read: empty_read(1),
        }),
    )? {
        Outcome::AssemblyLinkAdded { link } => link,
        other => return Err(format!("expected AssemblyLinkAdded, got {other:?}").into()),
    };

    let pre_project = engine.project().clone();
    let pre_j1 = pre_project
        .placement_of(j1_id)
        .ok_or("J1 placement")?
        .clone();
    let pre_bw_nm = pre_project.board_size.x_nm;
    let [pre_x, pre_y] = pre_j1.position_mm();
    let target_x = pre_x + 5.0;
    let target_bw = bw + 5.0;

    let mut update_read = empty_read(2);
    update_read.connector_poses.push(ConnectorPoseRead {
        instance: Some(j1_id),
        designator: j1_designator.clone(),
        position_mm: [target_x, pre_y],
        rotation_deg: pre_j1.rotation_deg(),
        source: "Distance constraint ‘PortClearance’".into(),
    });
    update_read.link_parameters.push(LinkParamRead {
        name: ParamName("board_width".into()),
        value_mm: target_bw,
        expression: format!("{target_bw} mm"),
    });

    // 1. Preview reports +5.000 mm on J1 & board right edge + exact CopperImpact,
    //    and zero assembly.cycle findings.
    let preview = engine.assembly_preview(link_id, update_read.clone(), Default::default());
    assert!(preview.refused.is_none(), "refused: {:?}", preview.refused);
    assert!(preview.changed);
    assert!(
        preview
            .objects
            .iter()
            .any(|o| o.kind == ObjectKind::Part && o.name == j1_designator),
        "expected moved part {j1_designator} in {:?}",
        preview.objects
    );
    assert!(
        preview
            .objects
            .iter()
            .any(|o| o.kind == ObjectKind::Edge && o.name == "right"),
        "expected moved right board edge in {:?}",
        preview.objects
    );
    assert!(
        !preview
            .findings
            .iter()
            .any(|f| f.code == crate::interface::findings::ASSEMBLY_CYCLE),
        "unexpected cycle finding: {:?}",
        preview.findings
    );
    let impact = preview
        .copper_impact
        .as_ref()
        .ok_or("expected CopperImpact on preview")?;
    assert!(
        impact.affected_nets.contains(&net_id),
        "expected net {net_id} in {impact:?}"
    );
    assert!(impact.affected_tracks >= 1, "{impact:?}");
    assert!(impact.opened_airwires >= 1, "{impact:?}");
    assert!(impact.stale_fills >= 1, "{impact:?}");
    assert!(impact.drc_delta >= 1, "{impact:?}");

    // 2. Apply in ONE atomic undo step.
    let rev_before = engine.revision();
    engine.apply(
        rev_before,
        Operation::Assembly(AssemblyCommand::RecordUpdate {
            link: link_id,
            read: update_read.clone(),
            resolve: Vec::new(),
        }),
    )?;
    assert_eq!(engine.revision(), rev_before + 1);
    let post_j1 = engine
        .project()
        .placement_of(j1_id)
        .ok_or("post J1 placement")?;
    assert_eq!(
        post_j1.position.x_nm.get() - pre_j1.position.x_nm.get(),
        Nm::from_mm_f64_rounded(5.0)?.get()
    );
    assert_eq!(
        engine.project().board_size.x_nm.get() - pre_bw_nm.get(),
        Nm::from_mm_f64_rounded(5.0)?.get()
    );
    assert!(
        !assembly_link::checks(engine.project())
            .iter()
            .any(|f| f.code == crate::interface::findings::ASSEMBLY_CYCLE),
        "no false assembly.cycle after atomic update"
    );

    // 3. Re-previewing the same read is idempotent (zero double-offset).
    let repeat_preview = engine.assembly_preview(link_id, update_read, Default::default());
    assert!(
        repeat_preview.objects.is_empty(),
        "expected idempotent preview, got {:?}",
        repeat_preview.objects
    );

    // 4. Single undo() restores bit-exact pre-update Project!
    engine.undo()?;
    assert_eq!(
        *engine.project(),
        pre_project,
        "single undo must restore bit-exact pre-update Project"
    );

    // 5. Single redo() restores the +5.000 mm update cleanly.
    engine.redo()?;
    let redone_j1 = engine
        .project()
        .placement_of(j1_id)
        .ok_or("redone J1 placement")?;
    assert_eq!(
        redone_j1.position.x_nm.get() - pre_j1.position.x_nm.get(),
        5_000_000
    );
    assert_eq!(
        engine.project().board_size.x_nm.get() - pre_bw_nm.get(),
        5_000_000
    );
    Ok(())
}
