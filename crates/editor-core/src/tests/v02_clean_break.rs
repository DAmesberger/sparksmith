//! Clean-break v0.2 schema & command contract tests:
//! - `library.compact` garbage collection
//! - Multi-link mechanical assemblies (`Project::assembly_links`)
//! - `layout.via_edit` (per-side `ViaTenting`, `ViaBackdrill`) & `layout.track_set` (`TrackTeardrop`)
//! - `instance.set_alternates` & typed `CompanionTarget`
//! - Tier-2 additive types (`StackupZone`, `BendLine`, `df`, `DielectricKind`, `SimModelRef`, `ThermalSpec`, `PadKind::ExposedThermal`)
//! - Unified `boards/main/` tree layout (`assemblies/`, `mechanical/`, `cache/` excluded from digest)
//! - Permission surface reset to `1.0` & pruned verbs absent
use crate::fields::QuantityKind;
use crate::interface::assembly_link::{AssemblyCommand, AssemblyRead};
use crate::layout::LayoutCommand;
use crate::layout::via::ViaRequest;
use crate::library::bundle::AssetBytes;
use crate::library::{
    Definition, DefinitionMeta, PadKind, PartDefinition, SimModelKind, SimModelRef, ThermalSpec,
};
use crate::model::{
    AssemblyLinkId, BendLine, CompanionTarget, CopperLayer, DielectricKind, Layer, StackupZone,
    StackupZoneId, TrackTeardrop, ViaBackdrill, ViaFill, ViaSpan, ViaTenting,
};
use crate::quantity::{UnitOfMeasure, UnitSet};
use crate::units::{Nm, PointNm};
use crate::{
    ContentHash, Engine, Error, InstanceCommand, LibraryCommand, Operation, Outcome, PartRef,
    Result, Revision, TerminalId, format, permission, validate,
};

fn nm(mm: f64) -> Result<Nm> {
    Nm::from_mm_f64_rounded(mm)
}

fn pt(p: [f64; 2]) -> Result<PointNm> {
    PointNm::from_mm_f64_rounded(p)
}

#[test]
fn permission_modules_are_valid_and_pruned_verbs_are_absent() {
    for module in permission::MODULES {
        assert!(
            module.version >= (1, 0),
            "module {} version {:?} must be >= 1.0",
            module.id,
            module.version
        );
    }
    let names: std::collections::BTreeSet<&str> = Operation::entries().map(|e| e.name).collect();
    for pruned in [
        "update",
        "layout.set_board_size",
        "layout.move",
        "layout.set_stackup",
        "layout.track_delete",
        "layout.via_delete",
        "layout.track_lock",
        "layout.via_lock",
        "layout.placement_lock",
        "layout.via_tent",
        "layout.via_set",
    ] {
        assert!(!names.contains(pruned), "pruned verb {pruned} still listed");
    }
    for added in [
        "layout.via_edit",
        "library.compact",
        "instance.set_alternates",
        "schematic.auto_layout",
    ] {
        assert!(names.contains(added), "new verb {added} missing");
    }
}

#[test]
fn library_compact_prunes_unreferenced_revisions_and_assets() -> Result<()> {
    let mut engine = Engine::demo()?;
    let draft_ids: Vec<_> = engine.drafts().items.iter().map(|d| d.id).collect();
    for id in draft_ids {
        engine.apply(
            engine.revision(),
            Operation::Library(LibraryCommand::DiscardDraft { id }),
        )?;
    }
    let unused_qk = match engine.apply(
        engine.revision(),
        Operation::Library(LibraryCommand::NewDraft {
            meta: DefinitionMeta {
                name: "UnusedKind".into(),
                ..Default::default()
            },
            definition: Definition::QuantityKind(QuantityKind {
                units: UnitSet {
                    dimension: [0, 0, -1, 0, 0, 0, 0],
                    units: vec![UnitOfMeasure {
                        symbol: "Hz".into(),
                        aliases: Vec::new(),
                        scale: 1.0,
                        offset: None,
                        si_prefixes: true,
                    }],
                },
                default_unit: "Hz".into(),
            }),
        }),
    )? {
        Outcome::DraftCreated { id } => id,
        other => return Err(Error::Invalid(format!("expected DraftCreated: {other:?}"))),
    };
    engine.apply(
        engine.revision(),
        Operation::Library(LibraryCommand::Publish {
            drafts: vec![unused_qk],
            close: true,
        }),
    )?;
    let report = match engine.apply(
        engine.revision(),
        Operation::Library(LibraryCommand::Compact {}),
    )? {
        Outcome::LibraryCompacted { report } => report,
        other => {
            return Err(Error::Invalid(format!(
                "expected LibraryCompacted: {other:?}"
            )));
        }
    };
    assert_eq!(report.removed_revisions, 1);
    assert!(
        !engine
            .project()
            .library
            .quantity_kinds
            .iter()
            .any(|q| q.id == unused_qk)
    );
    validate::document(engine.project(), engine.drafts())?;
    let reopened = format::roundtrip_tree(&engine.to_file())?;
    assert_eq!(reopened, format::as_saved(engine.to_file()));
    Ok(())
}

#[test]
fn multi_link_assemblies_roundtrip_and_unlink_independently() -> Result<()> {
    let mut engine = Engine::demo()?;
    let read1 = AssemblyRead {
        label: "Outer Shell".into(),
        assembly_hint: "mechanical/shell.sc".into(),
        design_hint: "mechanical/board.sc".into(),
        component: "main_board".into(),
        file_sha256: ContentHash([0x11; 32]),
        board_revision: None,
        references: Vec::new(),
        bindings: Vec::new(),
        consumers: Vec::new(),
        board_sha256: None,
        unexported: Vec::new(),
        clearance: None,
        connector_poses: Vec::new(),
        link_parameters: Vec::new(),
    };
    let read2 = AssemblyRead {
        label: "Heatsink".into(),
        assembly_hint: "mechanical/heatsink.sc".into(),
        design_hint: "mechanical/board.sc".into(),
        component: "main_board".into(),
        file_sha256: ContentHash([0x22; 32]),
        board_revision: None,
        references: Vec::new(),
        bindings: Vec::new(),
        consumers: Vec::new(),
        board_sha256: None,
        unexported: Vec::new(),
        clearance: None,
        connector_poses: Vec::new(),
        link_parameters: Vec::new(),
    };
    let id1 = match engine.apply(
        engine.revision(),
        Operation::Assembly(AssemblyCommand::RecordLink { read: read1 }),
    )? {
        Outcome::AssemblyLinkAdded { link } => link,
        other => {
            return Err(Error::Invalid(format!(
                "expected AssemblyLinkAdded: {other:?}"
            )));
        }
    };
    let id2 = match engine.apply(
        engine.revision(),
        Operation::Assembly(AssemblyCommand::RecordLink { read: read2 }),
    )? {
        Outcome::AssemblyLinkAdded { link } => link,
        other => {
            return Err(Error::Invalid(format!(
                "expected AssemblyLinkAdded: {other:?}"
            )));
        }
    };
    assert_eq!(id1, AssemblyLinkId(1));
    assert_eq!(id2, AssemblyLinkId(2));
    assert_eq!(engine.project().assembly_links.len(), 2);

    let tree = format::encode_tree(&engine.to_file())?;
    assert!(tree.get("boards/main/assembly-links.jsonl").is_some());
    let reopened = format::decode_tree(&tree, format::LoadMode::Full)?;
    assert_eq!(reopened.project.assembly_links.len(), 2);
    assert_eq!(reopened.project.assembly_links[0].label, "Outer Shell");
    assert_eq!(reopened.project.assembly_links[1].label, "Heatsink");

    engine.apply(
        engine.revision(),
        Operation::Assembly(AssemblyCommand::Unlink { link: id1 }),
    )?;
    assert_eq!(engine.project().assembly_links.len(), 1);
    assert_eq!(engine.project().assembly_links[0].id, id2);
    Ok(())
}

#[test]
fn via_edit_tenting_backdrill_and_track_teardrop_roundtrip() -> Result<()> {
    let mut engine = Engine::demo()?;
    let net = engine.project().nets[0].id;
    let via_id = match engine.apply(
        engine.revision(),
        Operation::Layout(LayoutCommand::AddVia {
            via: ViaRequest {
                net,
                position: [20.0, 20.0],
                drill: 0.3,
                diameter: 0.6,
                span: ViaSpan::Through,
                tenting: ViaTenting::None,
                fill: ViaFill::None,
                backdrill: None,
            },
        }),
    )? {
        Outcome::ViaAdded { via } => via,
        other => return Err(Error::Invalid(format!("expected ViaAdded: {other:?}"))),
    };
    let bd = ViaBackdrill {
        from_side: Layer::Bottom,
        stop_layer: CopperLayer::Top,
        drill_nm: nm(0.45)?,
        max_stub_nm: Some(nm(0.2)?),
    };
    engine.apply(
        engine.revision(),
        Operation::Layout(LayoutCommand::ViaEdit {
            ids: vec![via_id],
            drill_nm: None,
            diameter_nm: None,
            span: None,
            tenting: Some(ViaTenting::Top),
            fill: Some(ViaFill::Capped),
            backdrill: Some(Some(bd)),
        }),
    )?;
    let v = engine
        .project()
        .via(via_id)
        .ok_or_else(|| Error::NotFound("via".into()))?;
    assert_eq!(v.tenting, ViaTenting::Top);
    assert!(v.is_tented_on(Layer::Top));
    assert!(!v.is_tented_on(Layer::Bottom));
    assert_eq!(v.fill, ViaFill::Capped);
    assert_eq!(v.backdrill, Some(bd));

    engine.apply(
        engine.revision(),
        Operation::Layout(LayoutCommand::Route {
            request: crate::layout::RouteRequest {
                net,
                start: [20.0, 20.0],
                end: [25.0, 20.0],
                width: 0.25,
                layer: CopperLayer::Top,
            },
        }),
    )?;
    let track_id = engine.project().tracks[0].id;
    let td = TrackTeardrop {
        start: true,
        end: false,
        length_nm: Some(nm(0.5)?),
        width_nm: Some(nm(0.4)?),
    };
    engine.apply(
        engine.revision(),
        Operation::Layout(LayoutCommand::SetTrack {
            id: track_id,
            width: None,
            layer: None,
            teardrop: Some(Some(td)),
        }),
    )?;
    assert_eq!(engine.project().tracks[0].teardrop, Some(td));

    let reopened = format::roundtrip_tree(&engine.to_file())?;
    assert_eq!(
        reopened.project.via(via_id).and_then(|v| v.backdrill),
        Some(bd)
    );
    assert_eq!(reopened.project.tracks[0].teardrop, Some(td));
    Ok(())
}

#[test]
fn typed_companion_and_alternates_validate_and_roundtrip() -> Result<()> {
    let mut engine = Engine::demo()?;
    let r1 = engine.project().instances[0].id;
    let r2 = engine.project().instances[1].id;
    let comp = engine.project().instances[0].component;
    let binding_id = engine.project().instances[0]
        .physical
        .ok_or_else(|| Error::NotFound("physical".into()))?
        .binding;
    let binding = engine
        .project()
        .library
        .component(comp)
        .ok_or_else(|| Error::NotFound("comp".into()))?
        .definition
        .implementation(binding_id)
        .ok_or_else(|| Error::NotFound("binding".into()))?;

    let target = CompanionTarget {
        instance: r1,
        terminal: Some(TerminalId(1)),
    };
    engine.apply(
        engine.revision(),
        Operation::Instance(InstanceCommand::SetCompanion {
            instance: r2,
            target: Some(target),
        }),
    )?;
    assert_eq!(
        engine.project().instance(r2).and_then(|i| i.companion_of),
        Some(target)
    );

    assert!(
        engine
            .apply(
                engine.revision(),
                Operation::Instance(InstanceCommand::SetCompanion {
                    instance: r1,
                    target: Some(CompanionTarget {
                        instance: r1,
                        terminal: None,
                    }),
                }),
            )
            .is_err()
    );

    let part_id = match engine.apply(
        engine.revision(),
        Operation::Library(LibraryCommand::NewDraft {
            meta: DefinitionMeta {
                name: "Yageo RC0603FR-0710KL".into(),
                ..Default::default()
            },
            definition: Definition::Part(Box::new(PartDefinition {
                manufacturer: "Yageo".into(),
                mpn: "RC0603FR-0710KL".into(),
                component: comp,
                binding,
                ..Default::default()
            })),
        }),
    )? {
        Outcome::DraftCreated { id } => id,
        other => return Err(Error::Invalid(format!("expected DraftCreated: {other:?}"))),
    };
    engine.apply(
        engine.revision(),
        Operation::Library(LibraryCommand::Publish {
            drafts: vec![part_id],
            close: true,
        }),
    )?;
    let alt = PartRef::new(part_id, Revision::FIRST);
    engine.apply(
        engine.revision(),
        Operation::Instance(InstanceCommand::SetAlternates {
            instance: r1,
            alternates: vec![alt],
        }),
    )?;
    assert_eq!(
        engine
            .project()
            .instance(r1)
            .ok_or_else(|| Error::NotFound("r1".into()))?
            .alternates,
        vec![alt]
    );

    let reopened = format::roundtrip_tree(&engine.to_file())?;
    assert_eq!(
        reopened
            .project
            .instance(r1)
            .ok_or_else(|| Error::NotFound("r1".into()))?
            .alternates,
        vec![alt]
    );
    assert_eq!(
        reopened.project.instance(r2).and_then(|i| i.companion_of),
        Some(target)
    );
    Ok(())
}

#[test]
fn tier2_additive_types_and_unified_tree_optional_sections_roundtrip() -> Result<()> {
    let engine = Engine::demo()?;
    let mut file = engine.to_file();

    file.project.stackup.dielectrics[0].df = Some(0.02);
    file.project.stackup.dielectrics[0].kind = DielectricKind::FlexCore;
    file.project.stackup.zones.push(StackupZone {
        id: StackupZoneId(1),
        name: "FlexTail".into(),
        outline: vec![
            pt([0.0, 0.0])?,
            pt([10.0, 0.0])?,
            pt([10.0, 5.0])?,
            pt([0.0, 5.0])?,
        ],
        copper_indices: vec![0, 1],
        dielectric_indices: vec![0],
        flexible: true,
    });
    file.project.stackup.bend_lines.push(BendLine {
        id: 1,
        zone: StackupZoneId(1),
        start: pt([5.0, 0.0])?,
        end: pt([5.0, 5.0])?,
        width_nm: nm(2.0)?,
        radius_nm: nm(3.0)?,
        angle_mdeg: crate::units::SignedAngle::new(90_000)?,
        k_factor_permille: 500,
    });

    let asset = AssetBytes::new(b"* SPICE subckt\n.ends\n".to_vec());
    let hash = asset.hash();
    file.project
        .library
        .assets
        .push(crate::library::PackedAsset {
            hash,
            media_type: "text/plain".into(),
            data: asset,
        });
    file.project.library.components[0]
        .definition
        .sim_models
        .push(SimModelRef {
            kind: SimModelKind::Spice,
            asset: hash,
            model_name: "RES_10K".into(),
            pin_map: vec![TerminalId(1), TerminalId(2)],
        });
    file.project.library.components[0].definition.thermal = Some(ThermalSpec {
        tj_max_c: Some(155.0),
        r_theta_ja_c_per_w: Some(250.0),
        r_theta_jb_c_per_w: None,
        r_theta_jc_c_per_w: None,
        max_power_mw: Some(100),
    });
    assert_eq!(
        PadKind::ExposedThermal.copper(),
        crate::library::PadCopper::OneSide
    );

    let mut tree = format::encode_tree(&file)?;
    assert!(tree.get("boards/main/board.json").is_some());
    assert!(tree.get("boards/main/circuit/instances.jsonl").is_some());
    let base_digest = tree.digest();

    tree.insert_text(
        "assemblies/system.json",
        b"{\"boards\":[\"main\"]}\n".to_vec(),
    )?;
    tree.insert_text("mechanical/case.sc", b"SC".to_vec())?;
    let with_extra_digest = tree.digest();
    assert_ne!(base_digest, with_extra_digest);

    tree.insert_text("cache/thumbnail.png", b"\x89PNG".to_vec())?;
    assert_eq!(tree.digest(), with_extra_digest);

    let reopened = format::decode_tree(&tree, format::LoadMode::Full)?;
    assert_eq!(reopened.project.stackup.dielectrics[0].df, Some(0.02));
    assert_eq!(reopened.project.stackup.zones.len(), 1);
    assert_eq!(reopened.project.stackup.bend_lines.len(), 1);
    assert_eq!(
        reopened.project.library.components[0]
            .definition
            .sim_models
            .len(),
        1
    );
    assert!(
        reopened.project.library.components[0]
            .definition
            .thermal
            .is_some()
    );
    Ok(())
}
