use super::*;
use crate::Engine;
use crate::format::as_saved;
use crate::ids::Endpoint;
use crate::library::bundle::{AssetBytes, PackedAsset, asset_hash};
use crate::library::footprint_source::{DimKind, SketchPointId, SketchRef};
use crate::model::block::{
    BlockBlueprint, BlockTemplateLink, BlueprintCompute, BlueprintParam, BlueprintPlacement,
    BlueprintProximity, BlueprintRoute, BlueprintRouteKind, BlueprintRule, BlueprintSlot,
    BlueprintTerminal, BlueprintTopologyEdge, BlueprintVia, SheetBlockRegion, SlotRole,
};
use crate::model::board::ConstraintTarget;
use crate::model::dimension::{BoardRef, FeatureRef, PartDimension, PartRelation};
use crate::model::floorplan::{
    AreaMembers, AreaUse, CornerPosition, LayerMap, OrientedEdge, PlanArea, PlanCorner, PlanEdge,
    PlanEdgeKind,
};
use crate::model::production::Waiver;
use crate::model::{CopperLayer, Document};
use crate::units::{Nm, PointNm};

type Fallible = std::result::Result<(), Box<dyn std::error::Error>>;

fn round_trip(file: &EditorFile) -> Result<FileSet> {
    let encoded = encode_tree(file)?;
    let decoded = decode_tree(&encoded, LoadMode::Full)?;
    assert_eq!(decoded, as_saved(file.clone()));
    let reencoded = encode_tree(&decoded)?;
    assert_eq!(encoded, reencoded, "re-encoding changed bytes");
    assert_eq!(encoded.digest(), reencoded.digest());
    Ok(encoded)
}

#[test]
fn demo_and_showcase_round_trip_byte_for_byte() -> Fallible {
    for engine in [Engine::demo()?, Engine::showcase()?] {
        let file = engine.to_file();
        let tree = round_trip(&file)?;
        assert!(tree.get(MANIFEST_PATH).is_some());
        assert!(tree.get("boards/main/properties.json").is_some());
        assert!(tree.get("boards/main/circuit/instances.jsonl").is_some());
        assert!(tree.get("boards/main/circuit/nets.jsonl").is_some());
        assert!(tree.get("boards/main/schematic/sheets.json").is_some());
        assert!(tree.get("boards/main/schematic/sheet-1.jsonl").is_some());
        assert!(tree.get("boards/main/board.json").is_some());
        assert!(tree.get("boards/main/placements.jsonl").is_some());
        assert!(tree.get("boards/main/tracks.jsonl").is_some());
        assert!(tree.get("boards/main/vias.jsonl").is_some());
        assert!(tree.get("boards/main/fills.jsonl").is_some());
        assert!(tree.get("boards/main/keepouts.jsonl").is_some());
        assert!(tree.get("boards/main/blocks.jsonl").is_some());
        // No computed fill copper in fills.jsonl
        let fills = std::str::from_utf8(
            tree.get("boards/main/fills.jsonl")
                .ok_or("missing fills.jsonl")?
                .as_slice(),
        )?;
        assert!(!fills.contains("computed"), "{fills}");
    }
    Ok(())
}

#[test]
fn manifest_contains_explicit_format_version_and_no_local_paths() -> Fallible {
    let file = Engine::showcase()?.to_file();
    let tree = encode_tree(&file)?;
    let manifest_bytes = tree
        .get(MANIFEST_PATH)
        .ok_or("missing manifest")?
        .as_slice();
    let text = std::str::from_utf8(manifest_bytes)?;
    assert!(text.contains("\"format\":\"sparksmith/project\""));
    assert!(text.contains(&format!("\"version\":{FILE_VERSION}")));
    assert!(!text.contains("/home/"));
    assert!(!text.contains("/Users/"));
    Ok(())
}

#[test]
fn floorplan_and_generic_blocks_with_outline_blueprint_and_template_round_trip() -> Fallible {
    use crate::model::Layer;
    use std::collections::BTreeMap;

    let mut file = Engine::demo()?.to_file();
    let inst_a = file.project.instances[0].id;
    let inst_b = file.project.instances[1].id;
    let sheet_id = file.project.sheets.first();

    // Add a generic template block with complex L-shaped outline, sheet_region,
    // and internal-only BlockBlueprint (all integer nm).
    let block_id = file.project.next_id;
    file.project.next_id += 1;
    let l_outline = vec![
        PointNm::new(Nm::new(0)?, Nm::new(0)?),
        PointNm::new(Nm::new(20_000_000)?, Nm::new(0)?),
        PointNm::new(Nm::new(20_000_000)?, Nm::new(8_000_000)?),
        PointNm::new(Nm::new(10_000_000)?, Nm::new(8_000_000)?),
        PointNm::new(Nm::new(10_000_000)?, Nm::new(16_000_000)?),
        PointNm::new(Nm::new(0)?, Nm::new(16_000_000)?),
    ];
    let mut slot_bindings = BTreeMap::new();
    slot_bindings.insert("r_in".into(), inst_a);
    slot_bindings.insert("r_out".into(), inst_b);
    let mut param_values = BTreeMap::new();
    param_values.insert("v_out".into(), 3.3);
    file.project.blocks.push(Block {
        id: block_id,
        name: "Power Stage".into(),
        members: vec![inst_a, inst_b],
        locked: false,
        sheet_region: Some(SheetBlockRegion {
            sheet: sheet_id,
            outline: vec![
                PointNm::new(Nm::new(10_000_000)?, Nm::new(10_000_000)?),
                PointNm::new(Nm::new(40_000_000)?, Nm::new(10_000_000)?),
                PointNm::new(Nm::new(40_000_000)?, Nm::new(30_000_000)?),
                PointNm::new(Nm::new(10_000_000)?, Nm::new(30_000_000)?),
            ],
        }),
        outline: l_outline,
        template: None,
        blueprint: Some(BlockBlueprint {
            source: Some("datasheet-ref".into()),
            anchor_slot: Some("r_in".into()),
            slots: vec![
                BlueprintSlot {
                    name: "r_in".into(),
                    role: SlotRole::Resistor,
                    optional: false,
                    mpn_prefix: None,
                    nominal_si: Some(10_000.0),
                    package_hint: Some("0603".into()),
                },
                BlueprintSlot {
                    name: "r_out".into(),
                    role: SlotRole::Resistor,
                    optional: false,
                    mpn_prefix: None,
                    nominal_si: Some(10_000.0),
                    package_hint: Some("0603".into()),
                },
            ],
            topology: vec![BlueprintTopologyEdge {
                from_slot: "r_in".into(),
                from_pin: "*".into(),
                to_slot: "r_out".into(),
                to_pin: "*".into(),
                net_tag: Some("mid".into()),
            }],
            params: vec![BlueprintParam {
                name: "v_out".into(),
                label: "Output voltage".into(),
                unit: "V".into(),
                default_si: 3.3,
                min_si: Some(0.8),
                max_si: Some(12.0),
            }],
            rules: vec![BlueprintRule {
                id: "check_vout".into(),
                summary: "Verify output voltage".into(),
                script: "ok()".into(),
                source: Some("p.14, Eq. 1".into()),
            }],
            computes: vec![BlueprintCompute {
                slot: "r_out".into(),
                label: "Feedback resistor".into(),
                unit: "Ω".into(),
                script: "snap_e96(param(\"v_out\") * 10000.0)".into(),
                source: Some("p.14, Table 2".into()),
            }],
            placements: vec![
                BlueprintPlacement {
                    slot: "r_in".into(),
                    offset_nm: PointNm::new(Nm::ZERO, Nm::ZERO),
                    rotation_mdeg: Angle::ZERO,
                    side: Layer::Top,
                },
                BlueprintPlacement {
                    slot: "r_out".into(),
                    offset_nm: PointNm::new(Nm::new(5_000_000)?, Nm::new(0)?),
                    rotation_mdeg: Angle::new(90_000)?,
                    side: Layer::Top,
                },
            ],
            routes: vec![BlueprintRoute {
                net_anchor: Some(BlueprintTerminal {
                    slot: "r_in".into(),
                    pad: "2".into(),
                }),
                layer: CopperLayer::Top,
                width_nm: Nm::new(400_000)?,
                points: vec![
                    PointNm::new(Nm::new(1_000_000)?, Nm::ZERO),
                    PointNm::new(Nm::new(4_000_000)?, Nm::ZERO),
                ],
                kind: BlueprintRouteKind::Track,
            }],
            vias: vec![BlueprintVia {
                net_anchor: BlueprintTerminal {
                    slot: "r_in".into(),
                    pad: "2".into(),
                },
                offset_nm: PointNm::new(Nm::new(2_500_000)?, Nm::ZERO),
                drill_nm: Nm::new(300_000)?,
                diameter_nm: Nm::new(600_000)?,
            }],
            constraints: vec![BlueprintProximity {
                slot: "r_out".into(),
                near_slot: "r_in".into(),
                max_dist_nm: Nm::new(6_000_000)?,
            }],
        }),
        slot_bindings,
        param_values,
    });

    // Also add a linked instanced block (using another instance if present)
    // to verify BlockTemplateLink and slot_bindings round-trip in board/blocks.jsonl.
    if file.project.instances.len() >= 3 {
        let inst_c = file.project.instances[2].id;
        let inst_block_id = file.project.next_id;
        file.project.next_id += 1;
        let mut inst_bindings = BTreeMap::new();
        inst_bindings.insert("r_in".into(), inst_c);
        file.project.blocks.push(Block {
            id: inst_block_id,
            name: "Power Stage 2".into(),
            members: vec![inst_c],
            locked: false,
            sheet_region: None,
            outline: Vec::new(),
            template: Some(BlockTemplateLink {
                template_block: block_id,
                auto_sync: true,
            }),
            blueprint: None,
            slot_bindings: inst_bindings,
            param_values: BTreeMap::new(),
        });
    }

    // Add a floorplan with corners, shared edges and an area (all integer nm).
    let c1 = file.project.next_id;
    let c2 = c1 + 1;
    let c3 = c1 + 2;
    let e1 = c1 + 3;
    let e2 = c1 + 4;
    let e3 = c1 + 5;
    let a1 = c1 + 6;
    file.project.next_id = a1 + 1;

    let fp = Floorplan {
        layers: vec![LayerMap {
            layer: CopperLayer::Top,
            corners: vec![
                PlanCorner {
                    id: c1,
                    position: CornerPosition::Free {
                        at: PointNm::new(Nm::new(0)?, Nm::new(0)?),
                    },
                },
                PlanCorner {
                    id: c2,
                    position: CornerPosition::Free {
                        at: PointNm::new(Nm::new(20_000_000)?, Nm::new(0)?),
                    },
                },
                PlanCorner {
                    id: c3,
                    position: CornerPosition::Free {
                        at: PointNm::new(Nm::new(20_000_000)?, Nm::new(20_000_000)?),
                    },
                },
            ],
            edges: vec![
                PlanEdge {
                    id: e1,
                    start: c1,
                    end: c2,
                    bends: Vec::new(),
                    locked: false,
                    kind: PlanEdgeKind::Interior,
                },
                PlanEdge {
                    id: e2,
                    start: c2,
                    end: c3,
                    bends: Vec::new(),
                    locked: true,
                    kind: PlanEdgeKind::Interior,
                },
                PlanEdge {
                    id: e3,
                    start: c3,
                    end: c1,
                    bends: Vec::new(),
                    locked: false,
                    kind: PlanEdgeKind::Interior,
                },
            ],
            areas: vec![PlanArea {
                id: a1,
                name: "PSU".into(),
                uses: vec![AreaUse::Parts],
                function: Some("power".into()),
                boundary: vec![
                    OrientedEdge {
                        edge: e1,
                        reversed: false,
                    },
                    OrientedEdge {
                        edge: e2,
                        reversed: false,
                    },
                    OrientedEdge {
                        edge: e3,
                        reversed: false,
                    },
                ],
                holes: Vec::new(),
                members: AreaMembers {
                    parts: vec![inst_a],
                    blocks: vec![block_id],
                    nets: Vec::new(),
                    groups: Vec::new(),
                },
                pour_net: None,
                purpose: "Power stage".into(),
                rationale: None,
            }],
            corridors: Vec::new(),
        }],
        ..Floorplan::default()
    };
    file.project.floorplan = Shared::new(fp);

    let tree = round_trip(&file)?;
    let fp_text = std::str::from_utf8(
        tree.get("boards/main/floorplan.json")
            .ok_or("missing boards/main/floorplan.json")?
            .as_slice(),
    )?;
    assert!(fp_text.contains("\"format\":\"sparksmith/floorplan\""));
    assert!(fp_text.contains("\"PSU\""));

    let blocks_text = std::str::from_utf8(
        tree.get("boards/main/blocks.jsonl")
            .ok_or("missing boards/main/blocks.jsonl")?
            .as_slice(),
    )?;
    assert!(blocks_text.contains("\"sheet_region\""));
    assert!(blocks_text.contains("\"outline\""));
    assert!(blocks_text.contains("\"blueprint\""));
    assert!(blocks_text.contains("\"net_anchor\""));
    Ok(())
}

#[test]
fn part_dimensions_preserve_non_id_order_via_board_json() -> Fallible {
    let mut file = Engine::demo()?.to_file();
    let inst = file.project.instances[0].id;
    let d_low = file.project.next_id;
    let d_high = d_low + 1;
    file.project.next_id = d_high + 1;
    // Deliberately put the higher id FIRST in part_dimensions.
    file.project.part_dimensions.push(PartDimension {
        id: d_high,
        kind: PartRelation::Dim(DimKind::HorizontalDistance),
        refs: vec![
            BoardRef::Board(SketchRef::Point(SketchPointId("origin".into()))),
            BoardRef::Part(FeatureRef::Origin {
                target: ConstraintTarget::Placement(inst),
            }),
        ],
        value: None,
        reference: true,
    });
    file.project.part_dimensions.push(PartDimension {
        id: d_low,
        kind: PartRelation::Dim(DimKind::VerticalDistance),
        refs: vec![
            BoardRef::Board(SketchRef::Point(SketchPointId("origin".into()))),
            BoardRef::Part(FeatureRef::Origin {
                target: ConstraintTarget::Placement(inst),
            }),
        ],
        value: None,
        reference: true,
    });

    let tree = round_trip(&file)?;
    let board_text = std::str::from_utf8(
        tree.get("boards/main/board.json")
            .ok_or("missing board.json")?
            .as_slice(),
    )?;
    assert!(!board_text.contains("dimension_order"), "{board_text}");
    // boards/main/dimensions.json preserves exact user list order [d_high, d_low] in Layout B.
    let dims_text = std::str::from_utf8(
        tree.get("boards/main/dimensions.json")
            .ok_or("missing dimensions.json")?
            .as_slice(),
    )?;
    let pos_high = dims_text
        .find(&format!("{{\"id\":{d_high},"))
        .ok_or("missing d_high")?;
    let pos_low = dims_text
        .find(&format!("{{\"id\":{d_low},"))
        .ok_or("missing d_low")?;
    assert!(pos_high < pos_low, "{dims_text}");

    // Decoded order matches [d_high, d_low].
    let decoded = decode_tree(&tree, LoadMode::Full)?;
    let ids: Vec<Id> = decoded
        .project
        .part_dimensions
        .iter()
        .map(|d| d.id)
        .collect();
    assert_eq!(ids, vec![d_high, d_low]);
    Ok(())
}

#[test]
fn assets_are_stored_under_assets_sha256_and_shared() -> Fallible {
    let mut file = Engine::demo()?.to_file();
    let payload = b"synthetic step solid body bytes".to_vec();
    let hash = asset_hash(&payload);
    let shared_bytes = AssetBytes::new(payload);
    file.project.library.assets.push(PackedAsset {
        hash,
        media_type: "model/step".into(),
        data: shared_bytes.clone(),
    });
    file.project.production.waivers = vec![Waiver {
        key: "fill.stale []".into(),
        reason: "ok".into(),
        accepted: Vec::new(),
        footprints: Vec::new(),
        given_for: None,
    }];

    let tree = round_trip(&file)?;
    let asset_path = format!("{ASSET_FOLDER}{hash}");
    match tree.get(&asset_path) {
        Some(FileBytes::Asset(bytes)) => assert!(bytes.shares(&shared_bytes)),
        other => return Err(format!("expected shared asset, got {other:?}").into()),
    }
    let index = std::str::from_utf8(
        tree.get("library/assets.jsonl")
            .ok_or("missing library/assets.jsonl")?
            .as_slice(),
    )?;
    assert!(index.contains(&hash.to_string()));
    assert!(index.contains("model/step"));

    // Summary mode decodes without asset bytes present.
    let mut without_assets = tree.clone();
    without_assets.remove(&asset_path);
    let summary = decode_tree(&without_assets, LoadMode::Summary)?;
    assert_eq!(summary.project.library.assets.len(), 1);
    assert!(summary.project.library.assets[0].data.is_empty());

    // Full mode refuses missing asset bytes.
    let err = decode_tree(&without_assets, LoadMode::Full)
        .err()
        .ok_or("expected missing asset error")?;
    assert_eq!(
        err.diagnostic().rule.as_deref(),
        Some("container.asset_missing")
    );
    assert!(err.to_string().contains(&hash.to_string()), "{err}");
    assert!(err.to_string().contains("is missing"), "{err}");
    Ok(())
}

#[test]
fn rules_with_unchecked_ratio_and_empty_document_round_trip_without_null() -> Fallible {
    let mut file = Engine::demo()?.to_file();
    file.project.rules.overrides.push(RuleOverride {
        key: RuleKey::AspectRatioMax,
        value: RuleValue::Ratio(None),
    });
    let tree = round_trip(&file)?;
    let rules_text = std::str::from_utf8(
        tree.get("boards/main/rules/rules.json")
            .ok_or("missing boards/main/rules/rules.json")?
            .as_slice(),
    )?;
    assert!(!rules_text.contains("null"), "{rules_text}");
    assert!(rules_text.contains("ratio_unchecked"), "{rules_text}");

    // Empty default document also round-trips cleanly.
    let empty = EditorFile::from_document(&Document::default());
    round_trip(&empty)?;
    Ok(())
}

#[test]
fn legacy_project_json_unknown_files_and_mixed_versions_are_refused() -> Fallible {
    let file = Engine::demo()?.to_file();
    let tree = encode_tree(&file)?;

    // Legacy project.json is refused cleanly.
    let mut legacy = FileSet::new();
    legacy.insert_text("project.json", b"{}\n".to_vec())?;
    let msg = decode_tree(&legacy, LoadMode::Full)
        .err()
        .map(|e| e.to_string())
        .unwrap_or_default();
    assert!(msg.contains("legacy project.json"), "{msg}");

    // Unknown file in tree is refused by name.
    let mut extra = tree.clone();
    extra.insert_text("notes.json", b"{}\n".to_vec())?;
    let msg = decode_tree(&extra, LoadMode::Full)
        .err()
        .map(|e| e.to_string())
        .unwrap_or_default();
    assert!(msg.contains("notes.json"), "{msg}");

    // Different top-level manifest version -> Error::Unsupported.
    let mut newer = tree.clone();
    let manifest = std::str::from_utf8(tree.get(MANIFEST_PATH).ok_or("manifest")?.as_slice())?
        .replace(&format!("\"version\":{FILE_VERSION}"), "\"version\":999");
    newer.insert_text(MANIFEST_PATH, manifest.into_bytes())?;
    assert!(matches!(
        decode_tree(&newer, LoadMode::Full),
        Err(Error::Unsupported(_))
    ));

    // Mixed version in a single file -> merge explanation.
    let mut mixed = tree.clone();
    let tracks = std::str::from_utf8(
        tree.get("boards/main/tracks.jsonl")
            .ok_or("tracks")?
            .as_slice(),
    )?
    .replace(&format!("\"version\":{FILE_VERSION}"), "\"version\":2");
    mixed.insert_text("boards/main/tracks.jsonl", tracks.into_bytes())?;
    let msg = decode_tree(&mixed, LoadMode::Full)
        .err()
        .map(|e| e.to_string())
        .unwrap_or_default();
    assert!(msg.contains("another branch"), "{msg}");

    // Unreferenced asset entry is refused by name.
    let mut stray_asset = tree.clone();
    let asset = AssetBytes::new(b"unreferenced".to_vec());
    let stray_path = stray_asset.insert_asset(&asset)?;
    let msg = decode_tree(&stray_asset, LoadMode::Full)
        .err()
        .map(|e| e.to_string())
        .unwrap_or_default();
    assert!(msg.contains(&stray_path), "{msg}");
    Ok(())
}

#[test]
fn import_review_and_board_texts_round_trip() -> Fallible {
    let mut file = Engine::demo()?.to_file();
    let inst = file.project.instances[0].id;
    let text_id = file.project.next_id;
    file.project.next_id += 1;
    file.project.board_texts.push(BoardText {
        id: text_id,
        text: "REV A".into(),
        position: PointNm::new(Nm::new(5_000_000)?, Nm::new(5_000_000)?),
        height_nm: Nm::new(1_500_000)?,
        rotation: Default::default(),
        side: crate::model::Layer::Top,
    });
    file.project.net_disagreements.push(NetDisagreement {
        kind: crate::model::import_review::DisagreementKind::BoardJoins,
        groups: vec![
            vec![Endpoint {
                instance: inst,
                terminal: crate::ids::TerminalId(1),
            }],
            vec![Endpoint {
                instance: inst,
                terminal: crate::ids::TerminalId(2),
            }],
        ],
    });
    let tree = round_trip(&file)?;
    assert!(tree.get("boards/main/board-texts.jsonl").is_some());
    assert!(tree.get("boards/main/import-review.json").is_some());
    Ok(())
}

#[test]
fn companion_of_round_trip() -> Fallible {
    let mut file = Engine::demo()?.to_file();
    let target = crate::model::CompanionTarget {
        instance: file.project.instances[1].id,
        terminal: Some(crate::ids::TerminalId(1)),
    };
    file.project.instances[0].companion_of = Some(target);
    let tree = round_trip(&file)?;
    let raw = std::str::from_utf8(
        tree.get("boards/main/circuit/instances.jsonl")
            .ok_or("boards/main/circuit/instances.jsonl")?
            .as_slice(),
    )?;
    assert!(
        raw.contains(&format!(
            "\"companion_of\":{{\"instance\":{},\"terminal\":1}}",
            target.instance
        )),
        "{raw}"
    );
    let decoded = decode_tree(&tree, LoadMode::Full)?;
    assert_eq!(decoded.project.instances[0].companion_of, Some(target));
    Ok(())
}

#[test]
fn multi_board_dynamic_slug_and_shared_lineage_allocator_round_trip() -> Fallible {
    let mut ctrl = Engine::demo()?.to_file();
    ctrl.project.name = "Multi-Board Product".into();
    ctrl.project.production.project_id = Some("11111111-1111-4111-8111-111111111111".into());
    ctrl.project.production.board_id = Some("22222222-2222-4222-8222-222222222222".into());
    ctrl.project.properties.title = "Controller PCB".into();
    ctrl.project
        .properties
        .custom
        .insert("part_number".into(), "PN-CTRL-01".into());

    let mut sensor = Engine::demo()?.to_file();
    sensor.project.name = "Multi-Board Product".into();
    sensor.project.production.project_id = Some("11111111-1111-4111-8111-111111111111".into());
    sensor.project.production.board_id = Some("33333333-3333-4333-8333-333333333333".into());
    sensor.project.properties.title = "Sensor Flex PCB".into();
    sensor
        .project
        .properties
        .custom
        .insert("part_number".into(), "PN-SENS-02".into());
    sensor.project.board_size = PointNm::new(Nm::new(30_000_000)?, Nm::new(20_000_000)?);

    // Encode each board under its own dynamic slug (zero hardcoded "main").
    let ctrl_tree = encode_tree_with_board_id(&ctrl, "controller")?;
    let sensor_tree = encode_tree_with_board_id(&sensor, "sensor-flex")?;
    assert!(ctrl_tree.get("boards/controller/board.json").is_some());
    assert!(ctrl_tree.get("boards/controller/properties.json").is_some());
    assert!(ctrl_tree.get("boards/main/board.json").is_none());

    // Combine both boards into one unified multi-board FileSet.
    let mut combined = ctrl_tree.clone();
    for (path, bytes) in sensor_tree.iter() {
        if path.starts_with("boards/sensor-flex/") {
            combined.insert(path, bytes.clone())?;
        }
    }
    let manifest_bytes = combined
        .get(MANIFEST_PATH)
        .ok_or("missing manifest")?
        .as_slice();
    let mut manifest: ProjectManifest = layout::read_document(
        MANIFEST_PATH,
        manifest_bytes,
        &records::PROJECT_MANIFEST,
        FILE_VERSION,
    )?;
    manifest.boards.push(BoardManifestEntry {
        id: "sensor-flex".into(),
        name: "Sensor Flex".into(),
        path: "boards/sensor-flex".into(),
    });
    manifest.assemblies.push(AssemblyManifestEntry {
        id: "main".into(),
        name: "System Assembly".into(),
        path: "assemblies/system.json".into(),
    });
    manifest.mechanical.push(MechanicalManifestEntry {
        id: "shell".into(),
        path: "mechanical/shell.solidcraft".into(),
    });
    let updated_manifest =
        layout::write_document(&records::PROJECT_MANIFEST, FILE_VERSION, &manifest)?;
    combined.insert_text(MANIFEST_PATH, updated_manifest)?;
    combined.insert_text(
        "assemblies/system.json",
        b"{\"boards\":[\"controller\",\"sensor-flex\"]}\n".to_vec(),
    )?;
    combined.insert_binary(
        "mechanical/shell.solidcraft",
        b"PK\x03\x04solidcraft".to_vec(),
    )?;

    // Decode BOTH boards cleanly by board_id (and default None picks boards[0] = controller).
    let decoded_default = decode_tree(&combined, LoadMode::Full)?;
    assert_eq!(decoded_default, as_saved(ctrl.clone()));

    let decoded_ctrl = decode_board_from_tree(&combined, Some("controller"), LoadMode::Full)?;
    assert_eq!(decoded_ctrl, as_saved(ctrl));
    assert_eq!(
        decoded_ctrl.project.production.board_id.as_deref(),
        Some("22222222-2222-4222-8222-222222222222")
    );
    assert_eq!(
        decoded_ctrl
            .project
            .properties
            .custom
            .get("part_number")
            .map(String::as_str),
        Some("PN-CTRL-01")
    );

    let decoded_sensor = decode_board_from_tree(&combined, Some("sensor-flex"), LoadMode::Full)?;
    assert_eq!(decoded_sensor, as_saved(sensor));
    assert_eq!(
        decoded_sensor.project.production.board_id.as_deref(),
        Some("33333333-3333-4333-8333-333333333333")
    );
    assert_eq!(
        decoded_sensor.project.board_size,
        PointNm::new(Nm::new(30_000_000)?, Nm::new(20_000_000)?)
    );
    assert!(decode_board_from_tree(&combined, Some("missing"), LoadMode::Full).is_err());
    Ok(())
}

#[test]
fn mixed_board_panel_spec_with_boards_round_trips() -> Fallible {
    use crate::model::panel::{
        DepanelMethod, PanelBoardRef, PanelLayout, PanelSlot, PerimeterRails, SlotArray,
    };
    let mut file = Engine::demo()?.to_file();
    file.project.production.panel = Some(PanelSpec {
        layout: PanelLayout::Mixed {
            slots: vec![
                PanelSlot {
                    board_id: Some("controller".into()),
                    origin: PointNm::new(Nm::ZERO, Nm::new(5_000_000)?),
                    rotation_mdeg: Angle::ZERO,
                    array: None,
                    label: Some("A1".into()),
                },
                PanelSlot {
                    board_id: Some("sensor".into()),
                    origin: PointNm::new(Nm::new(65_000_000)?, Nm::new(5_000_000)?),
                    rotation_mdeg: Angle::new(90_000)?,
                    array: Some(SlotArray {
                        cols: 1,
                        rows: 2,
                        pitch_x_nm: Nm::new(25_000_000)?,
                        pitch_y_nm: Nm::new(22_000_000)?,
                    }),
                    label: Some("B1".into()),
                },
            ],
        },
        depanel: DepanelMethod::Hybrid,
        rails: PerimeterRails::top_bottom(Nm::new(5_000_000)?),
        tooling_holes: Vec::new(),
        fiducials: Vec::new(),
        hybrid_mouse_bite: None,
        hybrid_vscore_horizontal: Some(true),
        hybrid_vscore_vertical: Some(false),
        boards: vec![
            PanelBoardRef {
                id: "controller".into(),
                project_path: None,
                title: Some("Controller".into()),
                prefix: Some("B1".into()),
                width_nm: Nm::new(60_000_000)?,
                height_nm: Nm::new(40_000_000)?,
                count: 1,
            },
            PanelBoardRef {
                id: "sensor".into(),
                project_path: None,
                title: Some("Sensor".into()),
                prefix: Some("B2".into()),
                width_nm: Nm::new(20_000_000)?,
                height_nm: Nm::new(20_000_000)?,
                count: 2,
            },
        ],
        rationale: None,
    });
    let tree = round_trip(&file)?;
    let panel_text = std::str::from_utf8(
        tree.get("boards/main/panel.json")
            .ok_or("missing panel.json")?
            .as_slice(),
    )?;
    assert!(panel_text.contains("\"boards\":["), "{panel_text}");
    assert!(
        panel_text.contains("\"rotation_mdeg\":90000"),
        "{panel_text}"
    );
    Ok(())
}

/// Schema-vs-`records.rs` completeness gate: EVERY DocumentLayout and EVERY
/// Collection in `records.rs` must cover 100% of the JSON schema properties
/// of its stored Rust type, so no future struct field can ever be omitted and
/// crash on save.
#[test]
fn records_declarations_cover_every_document_and_collection_schema_field() -> Fallible {
    fn schema_props<T: schemars::JsonSchema>() -> Result<BTreeSet<String>> {
        let schema = schemars::schema_for!(T);
        let props = schema
            .as_value()
            .get("properties")
            .and_then(Value::as_object)
            .ok_or_else(|| Error::Invalid("schema has no properties".into()))?;
        Ok(props.keys().cloned().collect())
    }
    fn check_doc<T: schemars::JsonSchema>(layout: &records::DocumentLayout) -> Fallible {
        let actual = schema_props::<T>()?;
        let declared: BTreeSet<String> = layout.fields.iter().map(|s| (*s).to_owned()).collect();
        assert_eq!(declared, actual, "DocumentLayout '{}'", layout.name);
        Ok(())
    }
    fn check_col<T: schemars::JsonSchema>(
        col: &records::Collection,
        kind: Option<&str>,
        left_out: &[&str],
    ) -> Fallible {
        let order = col
            .record(kind)
            .ok_or_else(|| format!("missing record order for {} {kind:?}", col.name))?;
        let mut declared: BTreeSet<String> = order
            .fields
            .iter()
            .filter(|f| Some(**f) != col.type_field)
            .map(|s| (*s).to_owned())
            .collect();
        declared.extend(left_out.iter().map(|s| (*s).to_owned()));
        let actual = schema_props::<T>()?;
        assert_eq!(declared, actual, "Collection '{}' {kind:?}", col.name);
        Ok(())
    }

    // All Layout B documents in tree.rs
    check_doc::<ProjectManifest>(&records::PROJECT_MANIFEST)?;
    check_doc::<ProjectProperties>(&records::PROPERTIES)?;
    check_doc::<SheetsDocument>(&records::SHEETS)?;
    check_doc::<BoardDocument>(&records::BOARD)?;
    check_doc::<DimensionsDocument>(&records::DIMENSIONS)?;
    check_doc::<Floorplan>(&records::FLOORPLAN)?;
    check_doc::<InterfaceMeta>(&records::INTERFACE_META)?;
    check_doc::<PanelSpec>(&records::PANEL)?;
    check_doc::<AssemblyVariants>(&records::VARIANTS)?;
    check_doc::<ImportReviewDocument>(&records::IMPORT_REVIEW)?;
    check_doc::<StoredRules>(&records::RULES)?;
    check_doc::<StoredProfile>(&records::RULE_PROFILE)?;
    check_doc::<Published<crate::library::ComponentDefinition>>(&records::LIBRARY_REVISION)?;
    check_doc::<DraftsDocument>(&records::DRAFTS_SETTINGS)?;
    check_doc::<Draft>(&records::DRAFT_ITEM)?;

    // All Layout A collections in tree.rs
    check_col::<ComponentInstance>(&records::INSTANCES, None, &[])?;
    check_col::<PhysicalPart>(&records::OCCURRENCE_PARTS, None, &[])?;
    check_col::<Net>(&records::NETS, None, &[])?;
    check_col::<Placement>(&records::PLACEMENTS, None, &[])?;
    check_col::<Track>(&records::TRACKS, None, &[])?;
    check_col::<Via>(&records::VIAS, None, &[])?;
    check_col::<Fill>(&records::FILLS, None, &[])?;
    check_col::<Keepout>(&records::KEEPOUTS, None, &[])?;
    check_col::<Block>(&records::BLOCKS, None, &[])?;
    check_col::<BoardText>(&records::BOARD_TEXTS, None, &[])?;
    check_col::<ModelTrace>(&records::MODEL_TRACES, None, &[])?;
    check_col::<InterfaceDatum>(&records::INTERFACE_DATUMS, None, &[])?;
    check_col::<StoredAssemblyLink>(&records::ASSEMBLY_LINKS, None, &[])?;
    check_col::<Waiver>(&records::WAIVERS, None, &[])?;
    check_col::<SheetUse>(&records::SHEET_USES, None, &[])?;
    check_col::<ComponentInstance>(&records::SHEET_LOCALS, None, &[])?;
    check_col::<HarnessDefinition>(&records::HARNESSES, None, &[])?;
    check_col::<OriginRecord>(&records::LIBRARY_ORIGINS, None, &[])?;
    check_col::<AssetIndexRecord>(&records::LIBRARY_ASSETS, None, &[])?;
    check_col::<GeneratedPart>(&records::LIBRARY_GENERATED, None, &[])?;
    check_col::<PublishedReview>(&records::LIBRARY_REVIEWS, None, &[])?;
    Ok(())
}

#[test]
fn compat_loader_strips_nested_unknown_fields_and_refuses_required_features() -> Fallible {
    use crate::format::{decode_tree_compat, merge_preserved_newer};

    let file = Engine::demo()?.to_file();
    let base_tree = encode_tree(&file)?;

    // Synthetic v0.3 tree: nested unknown field in board.json stackup.dielectrics[0],
    // top-level unknown field in board.json, and an unknown extra file.
    let mut tree = base_tree.clone();
    let mut board: Value = serde_json::from_slice(
        tree.get("boards/main/board.json")
            .ok_or("missing board.json")?
            .as_slice(),
    )?;
    board["future_board_hint"] = serde_json::json!("impedance_v3");
    board["stackup"]["dielectrics"][0]["future_flag"] = serde_json::json!(true);
    let mut board_bytes = serde_json::to_vec_pretty(&board)?;
    board_bytes.push(b'\n');
    tree.insert_text("boards/main/board.json", board_bytes)?;
    tree.insert_text("future/thermal_map.json", b"{\"version\":2}\n".to_vec())?;

    // Strict decode refuses it even at version == FILE_VERSION.
    assert!(decode_tree(&tree, LoadMode::Full).is_err());

    // Compat loader succeeds even at version == FILE_VERSION, stripping both top-level
    // and deeply nested unknown fields and preserving every stripped entry & extra file.
    let decoded = decode_tree_compat(&tree, LoadMode::Full)?;
    assert_eq!(decoded.file, as_saved(file.clone()));
    assert!(decoded.has_preserved_newer());
    assert!(decoded.preserved.requires_save_as_or_readonly());
    assert_eq!(
        decoded.warnings.unknown_files,
        vec!["future/thermal_map.json"]
    );
    assert!(
        decoded
            .preserved
            .stripped_fields
            .iter()
            .any(|f| f.path == "boards/main/board.json"
                && f.pointer == "/stackup/dielectrics/0/future_flag"
                && f.value == serde_json::json!(true)),
        "missing nested stripped field: {:?}",
        decoded.preserved.stripped_fields
    );
    assert!(
        decoded
            .preserved
            .stripped_fields
            .iter()
            .any(|f| f.path == "boards/main/board.json"
                && f.pointer == "/future_board_hint"
                && f.value == serde_json::json!("impedance_v3")),
        "missing top-level stripped field: {:?}",
        decoded.preserved.stripped_fields
    );

    // merge_preserved_newer carries extra files forward without overwriting known entries.
    let mut reencoded = encode_tree(&decoded.file)?;
    merge_preserved_newer(&mut reencoded, &decoded.preserved)?;
    assert!(reencoded.get("future/thermal_map.json").is_some());

    // Unknown `required_features` MUST be refused cleanly by BOTH strict and compat loaders!
    let mut req_tree = base_tree.clone();
    let mut manifest: Value = serde_json::from_slice(
        req_tree
            .get(MANIFEST_PATH)
            .ok_or("missing manifest")?
            .as_slice(),
    )?;
    manifest["required_features"] = serde_json::json!(["copper.future_3d"]);
    let mut m_bytes = serde_json::to_vec_pretty(&manifest)?;
    m_bytes.push(b'\n');
    req_tree.insert_text(MANIFEST_PATH, m_bytes)?;
    assert!(matches!(
        decode_tree(&req_tree, LoadMode::Full),
        Err(Error::Unsupported(_))
    ));
    assert!(matches!(
        decode_tree_compat(&req_tree, LoadMode::Full),
        Err(Error::Unsupported(_))
    ));

    // Higher `min_reader_version` MUST also be hard-refused by BOTH loaders!
    let mut min_tree = base_tree;
    manifest
        .as_object_mut()
        .ok_or("obj")?
        .remove("required_features");
    manifest["min_reader_version"] = serde_json::json!(FILE_VERSION + 1);
    let mut m2 = serde_json::to_vec_pretty(&manifest)?;
    m2.push(b'\n');
    min_tree.insert_text(MANIFEST_PATH, m2)?;
    assert!(matches!(
        decode_tree(&min_tree, LoadMode::Full),
        Err(Error::Unsupported(_))
    ));
    assert!(matches!(
        decode_tree_compat(&min_tree, LoadMode::Full),
        Err(Error::Unsupported(_))
    ));
    Ok(())
}

#[test]
fn full_65536_cell_clearance_grid_round_trips_as_asset_and_survives_compact() -> Fallible {
    let mut file = Engine::demo()?.to_file();
    let cols = 256u32;
    let rows = 256u32;
    let total = (cols * rows) as usize;
    // Worst-case alternating values across all 65,536 cells.
    let mut top_nm = Vec::with_capacity(total);
    let mut bottom_nm = Vec::with_capacity(total);
    for i in 0..total {
        if i % 2 == 0 {
            top_nm.push(Some(Nm::new(1_500_000 + (i as i64) * 10)?));
            bottom_nm.push(None);
        } else {
            top_nm.push(None);
            bottom_nm.push(Some(Nm::new(2_000_000 + (i as i64) * 5)?));
        }
    }
    let link_id = file.project.allocate_assembly_link()?;
    file.project.assembly_links.push(AssemblyLink {
        id: link_id,
        label: "Full Grid".into(),
        assembly_hint: "mechanical/case.solidcraft".into(),
        design_hint: "board.solidcraft".into(),
        component: "Board".into(),
        file_sha256: ContentHash([7; 32]),
        board_revision: Some(1),
        references: Vec::new(),
        bindings: Vec::new(),
        consumers: Vec::new(),
        board_sha256: None,
        unexported: Vec::new(),
        cycles: Vec::new(),
        agreed: Vec::new(),
        clearance: Some(ClearanceEnvelope {
            source_sha256: Some(ContentHash([7; 32])),
            grid: ClearanceGrid {
                origin: PointNm::ORIGIN,
                step_nm: Nm::new(250_000)?,
                cols,
                rows,
                top_nm,
                bottom_nm,
            },
        }),
        next_ref: 1,
    });

    // Compaction never drops the ClearanceGrid.
    let _report = crate::model::compact(&mut file.project, &file.drafts);
    let tree = round_trip(&file)?;

    // Line length in assembly-links.jsonl stays tiny (< 1 KiB vs 1 MiB limit).
    let links_bytes = tree
        .get("boards/main/assembly-links.jsonl")
        .ok_or("missing assembly-links.jsonl")?
        .as_slice();
    let links_text = std::str::from_utf8(links_bytes)?;
    for line in links_text.lines() {
        assert!(line.len() < 1024, "line too long: {} bytes", line.len());
    }
    assert!(links_text.contains("\"cells_asset\":\""), "{links_text}");

    // Summary mode also decodes cleanly and referenced_asset_hashes includes the blob.
    let summary = decode_tree(&tree, LoadMode::Summary)?;
    assert_eq!(summary.project.assembly_links.len(), 1);
    let referenced = referenced_asset_hashes(&tree)?;
    assert!(!referenced.is_empty());
    Ok(())
}

#[test]
fn signed_angle_track_arc_snake_case_enums_and_multi_span_netclass() -> Fallible {
    use crate::model::Layer;
    use crate::rules::netclass::{ClassSpan, ClassVias, NetClassId};
    use crate::units::{ArcDirection, ArcNm, SignedAngle};

    // 1. Layer and CopperLayer serialize in snake_case.
    assert_eq!(serde_json::to_string(&Layer::Top)?, "\"top\"");
    assert_eq!(serde_json::to_string(&Layer::Bottom)?, "\"bottom\"");
    assert_eq!(serde_json::to_string(&CopperLayer::Top)?, "\"top\"");
    assert_eq!(
        serde_json::to_string(&CopperLayer::Inner(1))?,
        "{\"inner\":1}"
    );
    assert_eq!(serde_json::to_string(&CopperLayer::Bottom)?, "\"bottom\"");

    // 2. SignedAngle bounds and BendLine round-trip.
    assert!(SignedAngle::new(-360_000).is_ok());
    assert!(SignedAngle::new(360_000).is_ok());
    assert!(SignedAngle::new(-360_001).is_err());
    assert!(SignedAngle::new(360_001).is_err());
    assert_eq!(SignedAngle::from_degrees_f64_rounded(-90.0)?.get(), -90_000);

    // 3. Track.arc round-trips cleanly.
    let mut file = Engine::demo()?.to_file();
    let net = file.project.nets[0].id;
    let id = file.project.allocate()?;
    let start = PointNm::new(Nm::new(10_000_000)?, Nm::new(10_000_000)?);
    let end = PointNm::new(Nm::new(15_000_000)?, Nm::new(15_000_000)?);
    let centre = PointNm::new(Nm::new(15_000_000)?, Nm::new(10_000_000)?);
    let arc = ArcNm {
        end,
        centre,
        direction: ArcDirection::Clockwise,
    };
    arc.check(start)?;
    file.project.tracks.push(Track {
        id,
        net,
        start,
        end,
        width_nm: Nm::new(250_000)?,
        layer: CopperLayer::Top,
        arc: Some(arc),
        teardrop: None,
        locked: false,
    });

    // 4. Multi-span NetClass ([Through, Microvia]) is accepted cleanly; duplicates rejected.
    let cid = NetClassId(file.project.rules.next_class);
    file.project.rules.next_class += 1;
    file.project.rules.net_classes.push(NetClass {
        id: cid,
        name: "HDI".into(),
        track_width_nm: None,
        track_width_min_nm: None,
        clearance_nm: None,
        fill_clearance_nm: None,
        via_drill_nm: None,
        via_diameter_nm: None,
        vias: Some(ClassVias {
            spans: Some(vec![ClassSpan::Through, ClassSpan::Microvia]),
            max: None,
        }),
        layers: Some(vec![CopperLayer::Top, CopperLayer::Bottom]),
        moved_layers: Vec::new(),
        diff_pair_width_nm: None,
        diff_pair_gap_nm: None,
        fill_connection: None,
        signal: Default::default(),
        electrical: None,
    });

    let tree = round_trip(&file)?;
    let tracks_text = std::str::from_utf8(
        tree.get("boards/main/tracks.jsonl")
            .ok_or("missing tracks.jsonl")?
            .as_slice(),
    )?;
    assert!(tracks_text.contains("\"arc\":{"), "{tracks_text}");
    assert!(tracks_text.contains("\"layer\":\"top\""), "{tracks_text}");
    assert!(!tracks_text.contains("\"locked\":false"), "{tracks_text}");

    // Duplicate spans must still be rejected!
    let mut bad = file;
    if let Some(nc) = bad.project.rules.net_classes.last_mut() {
        nc.vias = Some(ClassVias {
            spans: Some(vec![ClassSpan::Through, ClassSpan::Through]),
            max: None,
        });
    }
    assert!(bad.validate().is_err());
    Ok(())
}

#[test]
fn model_traces_are_stably_keyed_without_positional_index() -> Fallible {
    use crate::model::dimension::{
        BodyName, FaceName, FeatureRef, ModelFaceRef, ModelTrace, ReferenceStatus,
    };

    let mut file = Engine::demo()?.to_file();
    let placement = file.project.placements[0].instance;
    let trace_a = ModelTrace {
        feature: FeatureRef::Face {
            placement,
            face: ModelFaceRef {
                body: BodyName("body_a".into()),
                face: FaceName("top".into()),
                pick: [Nm::ZERO, Nm::ZERO, Nm::ZERO],
            },
        },
        package: None,
        design: None,
        status: ReferenceStatus::Lost,
        geometry: None,
        note: "alpha".into(),
    };
    let trace_b = ModelTrace {
        feature: FeatureRef::Face {
            placement,
            face: ModelFaceRef {
                body: BodyName("body_b".into()),
                face: FaceName("front".into()),
                pick: [Nm::ZERO, Nm::ZERO, Nm::ZERO],
            },
        },
        package: None,
        design: None,
        status: ReferenceStatus::Lost,
        geometry: None,
        note: "beta".into(),
    };
    file.project.model_traces = vec![trace_b.clone(), trace_a.clone()].into();
    let tree_both = round_trip(&file)?;
    let both_lines: Vec<String> = std::str::from_utf8(
        tree_both
            .get("boards/main/model-traces.jsonl")
            .ok_or("missing model-traces.jsonl")?
            .as_slice(),
    )?
    .lines()
    .map(str::to_owned)
    .collect();
    assert_eq!(both_lines.len(), 3);
    assert!(!both_lines[1].contains("\"index\":"));
    assert!(!both_lines[2].contains("\"index\":"));

    // Deleting trace #0 (`body_a`) leaves trace `body_b`'s line byte-identical!
    file.project.model_traces = vec![trace_b].into();
    let tree_one = round_trip(&file)?;
    let one_lines: Vec<String> = std::str::from_utf8(
        tree_one
            .get("boards/main/model-traces.jsonl")
            .ok_or("missing model-traces.jsonl")?
            .as_slice(),
    )?
    .lines()
    .map(str::to_owned)
    .collect();
    assert_eq!(one_lines.len(), 2);
    assert_eq!(one_lines[1], both_lines[2]);
    Ok(())
}

/// Wave 0A regression: decoding, editing (renaming project + editing active
/// board), and re-encoding a multi-board or non-default-board tree MUST
/// preserve manifest board order, per-board properties titles, EVERY untouched
/// sibling board file byte-for-byte, assemblies, mechanical files, extensions,
/// and sibling-referenced clearance assets.
#[test]
fn multiboard_preserve_across_orders_non_main_and_assets() -> Fallible {
    use crate::model::assembly_link::{
        AssemblyLink, AssemblyLinkId, ClearanceEnvelope, ClearanceGrid,
    };

    let make_board =
        |slug: &str, title: &str, size_mm: i64, with_clearance: bool| -> Result<EditorFile> {
            let mut f = Engine::demo()?.to_file();
            f.project.name = "Original Project".into();
            f.project.production.project_id = Some("aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa".into());
            let board_guid = match slug {
                "main" => "11111111-1111-4111-8111-111111111111",
                "sensor" => "22222222-2222-4222-8222-222222222222",
                _ => "33333333-3333-4333-8333-333333333333",
            };
            f.project.production.board_id = Some(board_guid.into());
            f.project.properties.title = title.into();
            f.project.board_size =
                PointNm::new(Nm::new(size_mm * 1_000_000)?, Nm::new(40_000_000)?);
            if with_clearance {
                let link_id = AssemblyLinkId(f.project.next_assembly_link);
                f.project.next_assembly_link += 1;
                let grid = ClearanceGrid {
                    origin: PointNm::ORIGIN,
                    step_nm: Nm::new(1_000_000)?,
                    cols: 2,
                    rows: 2,
                    top_nm: vec![Some(Nm::new(5_000_000)?); 4],
                    bottom_nm: vec![None; 4],
                };
                f.project.assembly_links.push(AssemblyLink {
                    id: link_id,
                    label: format!("linked-design-{slug}"),
                    assembly_hint: "linked-design.solidcraft".into(),
                    design_hint: "board.solidcraft".into(),
                    component: "pcb".into(),
                    file_sha256: ContentHash([0x11; 32]),
                    board_revision: Some(1),
                    board_sha256: Some(ContentHash([0x22; 32])),
                    next_ref: 1,
                    references: Vec::new(),
                    bindings: Vec::new(),
                    consumers: Vec::new(),
                    unexported: Vec::new(),
                    cycles: Vec::new(),
                    agreed: Vec::new(),
                    clearance: Some(ClearanceEnvelope {
                        source_sha256: Some(ContentHash([0x33; 32])),
                        grid,
                    }),
                });
            }
            Ok(f)
        };

    let build_container = |specs: &[(&str, &str, &str, i64, bool)]| -> Result<FileSet> {
        let mut combined = FileSet::new();
        let mut board_entries = Vec::new();
        for (idx, &(slug, board_name, title, size_mm, with_clearance)) in specs.iter().enumerate() {
            let board_file = make_board(slug, title, size_mm, with_clearance)?;
            let board_tree = encode_tree_with_board_id(&board_file, slug)?;
            for (path, bytes) in board_tree.iter() {
                if (idx == 0
                    || path.starts_with(&format!("boards/{slug}/"))
                    || path.starts_with(ASSET_FOLDER))
                    && combined.get(path).is_none()
                {
                    combined.insert(path, bytes.clone())?;
                }
            }
            board_entries.push(BoardManifestEntry {
                id: slug.to_owned(),
                name: board_name.to_owned(),
                path: format!("boards/{slug}"),
            });
        }
        let manifest_bytes = combined
            .get(MANIFEST_PATH)
            .ok_or_else(|| Error::Invalid("missing manifest".into()))?
            .as_slice();
        let mut manifest: ProjectManifest = layout::read_document(
            MANIFEST_PATH,
            manifest_bytes,
            &records::PROJECT_MANIFEST,
            FILE_VERSION,
        )?;
        manifest.boards = board_entries;
        manifest.assemblies = vec![AssemblyManifestEntry {
            id: "system".into(),
            name: "System Assembly".into(),
            path: "assemblies/system.json".into(),
        }];
        manifest.mechanical = vec![MechanicalManifestEntry {
            id: "shell".into(),
            path: "mechanical/shell.solidcraft".into(),
        }];
        manifest
            .extensions
            .insert("com.example.fixture".into(), serde_json::json!({"rev": 7}));
        let updated = layout::write_document(&records::PROJECT_MANIFEST, FILE_VERSION, &manifest)?;
        combined.insert_text(MANIFEST_PATH, updated)?;
        combined.insert_text(
            "assemblies/system.json",
            b"{\"format\":\"sparksmith/assembly\",\"version\":1}\n".to_vec(),
        )?;
        combined.insert_binary(
            "mechanical/shell.solidcraft",
            b"PK\x03\x04shell-bytes".to_vec(),
        )?;
        Ok(combined)
    };

    type BoardCaseSpec<'a> = (&'a str, &'a str, &'a str, i64, bool);
    let cases: &[(&str, &[BoardCaseSpec<'_>])] = &[
        (
            "main-first",
            &[
                ("main", "Main Board", "main unique title", 60, false),
                ("sensor", "Sensor", "sensor unique title", 30, true),
            ],
        ),
        (
            "sensor-first",
            &[
                ("sensor", "Sensor", "sensor unique title", 30, false),
                ("main", "Main Board", "main unique title", 60, true),
            ],
        ),
        (
            "single-sensor",
            &[("sensor", "Sensor Only", "sensor only title", 35, true)],
        ),
        (
            "no-main",
            &[
                ("power", "Power Stage", "power unique title", 50, false),
                ("sensor", "Sensor", "sensor unique title", 30, true),
            ],
        ),
    ];

    for &(label, specs) in cases {
        let before = build_container(specs)?;
        let active_slug = specs[0].0;
        let active_prefix = format!("boards/{active_slug}/");

        let mut decoded = decode_tree(&before, LoadMode::Full)?;
        assert_eq!(active_board_id(&decoded), active_slug, "{label}");
        assert_eq!(
            active_board_prefix(&decoded),
            format!("boards/{active_slug}"),
            "{label}"
        );
        // Verify board-targeted encoding succeeds for the active board's canonical ID.
        let standalone = encode_tree_with_board_id(&decoded, active_slug)?;
        assert_eq!(
            active_board_id(&decode_tree(&standalone, LoadMode::Full)?),
            active_slug,
            "{label}: board-targeted encode should preserve active board id"
        );

        // Rename project (the exact action that destroyed data on v0.2.0-beta.1).
        decoded.project.name = format!("Renamed {label}");
        let after = encode_tree(&decoded)?;

        // Check manifest preserves exact board order, ids, names, paths, assemblies, mechanical, extensions.
        let before_manifest: ProjectManifest = layout::read_document(
            MANIFEST_PATH,
            before
                .get(MANIFEST_PATH)
                .ok_or("before manifest")?
                .as_slice(),
            &records::PROJECT_MANIFEST,
            FILE_VERSION,
        )?;
        let after_manifest: ProjectManifest = layout::read_document(
            MANIFEST_PATH,
            after.get(MANIFEST_PATH).ok_or("after manifest")?.as_slice(),
            &records::PROJECT_MANIFEST,
            FILE_VERSION,
        )?;
        assert_eq!(after_manifest.name, format!("Renamed {label}"), "{label}");
        assert_eq!(after_manifest.boards, before_manifest.boards, "{label}");
        assert_eq!(
            after_manifest.assemblies, before_manifest.assemblies,
            "{label}"
        );
        assert_eq!(
            after_manifest.mechanical, before_manifest.mechanical,
            "{label}"
        );
        assert_eq!(
            after_manifest.extensions, before_manifest.extensions,
            "{label}"
        );

        // Never synthesize a stray boards/main/ directory when `main` is not a listed board.
        if !specs.iter().any(|(s, ..)| *s == "main") {
            assert!(
                after.iter().all(|(p, _)| !p.starts_with("boards/main/")),
                "{label}: stray boards/main/ created"
            );
        }

        // Verify EVERY per-board properties.json title is untouched.
        for &(slug, _, expected_title, _, _) in specs {
            let prop_path = format!("boards/{slug}/properties.json");
            let props: ProjectProperties = layout::read_document(
                &prop_path,
                after
                    .get(&prop_path)
                    .ok_or("missing properties.json")?
                    .as_slice(),
                &records::PROPERTIES,
                FILE_VERSION,
            )?;
            assert_eq!(props.title, expected_title, "{label} {slug} title");
        }

        // Verify EVERY untouched sibling board file, assembly, mechanical, and asset survived byte-for-byte.
        for (path, before_bytes) in before.iter() {
            if path == MANIFEST_PATH || path.starts_with(&active_prefix) {
                continue;
            }
            let after_bytes = after
                .get(path)
                .ok_or_else(|| format!("{label}: missing preserved entry {path}"))?;
            assert_eq!(
                after_bytes.as_slice(),
                before_bytes.as_slice(),
                "{label}: preserved entry {path} changed bytes"
            );
        }

        // Verify every referenced asset exists and re-decoding every board succeeds.
        for &(slug, _, expected_title, _, _) in specs {
            let reopened = decode_board_from_tree(&after, Some(slug), LoadMode::Full)?;
            assert_eq!(reopened.project.name, format!("Renamed {label}"));
            assert_eq!(reopened.project.properties.title, expected_title);
        }
    }

    // Standard single-board [main] project encodes cleanly under its declared board id.
    let single_main = Engine::demo()?.to_file();
    let encoded_main = encode_tree_with_board_id(&single_main, DEFAULT_BOARD_ID)?;
    assert_eq!(
        active_board_id(&decode_tree(&encoded_main, LoadMode::Full)?),
        DEFAULT_BOARD_ID
    );
    Ok(())
}

#[test]
fn canonical_board_id_validator_and_strict_manifest_reject_invalid_and_unlisted_boards() -> Fallible
{
    // 1. Canonical board ID validator matches Hub BoardSlug::parse.
    for valid in [
        "main",
        "sensor",
        "sensor-aux",
        "board-1",
        "0f3c2a10-5b7e-8d21-9a44-61c0de5f7b12",
    ] {
        assert!(
            validate_board_slug(valid).is_ok(),
            "expected valid board id '{valid}'"
        );
    }
    for invalid in [
        "",
        "sensor_aux",
        "a--b",
        "a-",
        "-a",
        "Main",
        "board 1",
        &"a".repeat(65),
    ] {
        assert!(
            validate_board_slug(invalid).is_err(),
            "expected invalid board id '{invalid}' to be refused"
        );
    }

    // 2. Empty `boards: []` manifest is refused by BOTH decode_tree and decode_multi_board_tree.
    let demo = Engine::demo()?.to_file();
    let base_tree = encode_tree(&demo)?;
    let mut empty_boards_tree = base_tree.clone();
    let mut manifest: Value = serde_json::from_slice(
        base_tree
            .get(MANIFEST_PATH)
            .ok_or("missing manifest")?
            .as_slice(),
    )?;
    manifest["boards"] = serde_json::json!([]);
    empty_boards_tree.insert_text(MANIFEST_PATH, serde_json::to_vec_pretty(&manifest)?)?;
    assert!(
        decode_tree(&empty_boards_tree, LoadMode::Full).is_err(),
        "empty boards manifest must be refused by decode_tree"
    );
    assert!(
        decode_multi_board_tree(&empty_boards_tree, LoadMode::Full).is_err(),
        "empty boards manifest must be refused by decode_multi_board_tree"
    );

    // 3. Unlisted `boards/<other>/` subtree is refused by BOTH decoders.
    let mut unlisted_tree = base_tree.clone();
    let extra_tree = encode_tree_with_board_id(&demo, "rogue")?;
    for (path, bytes) in extra_tree.iter() {
        if path.starts_with("boards/rogue/") {
            unlisted_tree.insert(path, bytes.clone())?;
        }
    }
    assert!(
        decode_tree(&unlisted_tree, LoadMode::Full).is_err(),
        "unlisted boards/rogue/ subtree must be refused by decode_tree"
    );
    assert!(
        decode_multi_board_tree(&unlisted_tree, LoadMode::Full).is_err(),
        "unlisted boards/rogue/ subtree must be refused by decode_multi_board_tree"
    );

    // 4. Mismatched board `id` vs `path` is refused.
    let mut mismatched_tree = base_tree;
    let mut m_val: Value = serde_json::from_slice(
        mismatched_tree
            .get(MANIFEST_PATH)
            .ok_or("missing manifest")?
            .as_slice(),
    )?;
    m_val["boards"] = serde_json::json!([
        { "id": "controller", "name": "Controller", "path": "boards/main" }
    ]);
    mismatched_tree.insert_text(MANIFEST_PATH, serde_json::to_vec_pretty(&m_val)?)?;
    assert!(decode_tree(&mismatched_tree, LoadMode::Full).is_err());
    assert!(decode_multi_board_tree(&mismatched_tree, LoadMode::Full).is_err());
    Ok(())
}

#[test]
fn multi_board_file_single_main_is_byte_identical_to_encode_tree() -> Fallible {
    for engine in [Engine::demo()?, Engine::showcase()?] {
        let single = engine.to_file();
        let single_tree = encode_tree(&single)?;
        let multi = MultiBoardFile::from_editor_file(single)?;
        assert!(multi.is_default_single_board());
        let multi_tree = encode_multi_board_tree(&multi)?;
        assert_eq!(multi_tree, single_tree);
        assert_eq!(multi_tree.digest(), single_tree.digest());

        let decoded = decode_multi_board_tree(&multi_tree, LoadMode::Full)?;
        assert_eq!(decoded.board_ids(), vec!["main"]);
        assert_eq!(encode_multi_board_tree(&decoded)?, single_tree);
    }
    Ok(())
}

#[test]
fn multi_board_file_roundtrip_all_orders_monotonic_def_id_assets_and_extensions() -> Fallible {
    use crate::model::assembly_link::{
        AssemblyLink, AssemblyLinkId, ClearanceEnvelope, ClearanceGrid,
    };

    let build_board = |slug: &str, title: &str, width_mm: i64, def_id: Id| -> Result<EditorFile> {
        let mut f = Engine::demo()?.to_file();
        f.project.name = "Dual System".into();
        f.project.next_definition_id = def_id;
        f.project.properties.title = title.into();
        f.project.board_size = PointNm::new(Nm::new(width_mm * 1_000_000)?, Nm::new(35_000_000)?);
        let link_id = AssemblyLinkId(f.project.next_assembly_link);
        f.project.next_assembly_link += 1;
        f.project.assembly_links.push(AssemblyLink {
            id: link_id,
            label: format!("link-{slug}"),
            assembly_hint: "linked.sc".into(),
            design_hint: "board.sc".into(),
            component: "pcb".into(),
            file_sha256: ContentHash([0x11; 32]),
            board_revision: Some(1),
            board_sha256: Some(ContentHash([0x22; 32])),
            next_ref: 1,
            references: Vec::new(),
            bindings: Vec::new(),
            consumers: Vec::new(),
            unexported: Vec::new(),
            cycles: Vec::new(),
            agreed: Vec::new(),
            clearance: Some(ClearanceEnvelope {
                source_sha256: Some(ContentHash([0x33; 32])),
                grid: ClearanceGrid {
                    origin: PointNm::ORIGIN,
                    step_nm: Nm::new(1_000_000)?,
                    cols: 2,
                    rows: 2,
                    top_nm: vec![Some(Nm::new(width_mm * 100_000)?); 4],
                    bottom_nm: vec![None; 4],
                },
            }),
        });
        Ok(f)
    };

    type BoardSeed<'a> = (&'a str, &'a str, &'a str, i64, Id);
    let cases: &[(&str, &[BoardSeed<'_>])] = &[
        (
            "main-first",
            &[
                ("main", "Main", "Main Title", 60, 100),
                ("sensor", "Sensor", "Sensor Title", 30, 250),
            ],
        ),
        (
            "sensor-first",
            &[
                ("sensor", "Sensor", "Sensor Title", 30, 180),
                ("main", "Main", "Main Title", 60, 120),
            ],
        ),
        (
            "single-sensor",
            &[("sensor", "Sensor Only", "Only", 34, 150)],
        ),
        (
            "power-sensor",
            &[
                ("power", "Power", "Power Stage", 50, 200),
                ("sensor", "Sensor", "Sensor Array", 28, 300),
            ],
        ),
    ];

    for &(case, specs) in cases {
        let mut board_entries = Vec::new();
        let mut boards = BTreeMap::new();
        let mut library = Library::default();
        let mut drafts = Drafts::default();
        let mut expected_max_def = 1u64;
        for (idx, &(slug, name, title, w, def_id)) in specs.iter().enumerate() {
            let f = build_board(slug, title, w, def_id)?;
            if idx == 0 {
                library = f.project.library.clone();
                drafts = f.drafts.clone();
            }
            expected_max_def = expected_max_def.max(def_id);
            board_entries.push(BoardManifestEntry {
                id: slug.into(),
                name: name.into(),
                path: format!("boards/{slug}"),
            });
            boards.insert(slug.into(), f);
        }
        let mut extensions = BTreeMap::new();
        extensions.insert(
            "com.example.multi".into(),
            serde_json::json!({ "case": case, "preserved": true }),
        );
        let mut extra_entries = BTreeMap::new();
        extra_entries.insert(
            "assemblies/system.json".into(),
            PreservedEntry::Text(Arc::from(
                b"{\"format\":\"sparksmith/assembly\",\"version\":1}\n".as_slice(),
            )),
        );
        extra_entries.insert(
            "mechanical/frame.sc".into(),
            PreservedEntry::Binary(Arc::from(vec![0x50, 0x4B, 0x03, 0x04, 1, 2, 3, 4])),
        );

        let multi = MultiBoardFile {
            version: FILE_VERSION,
            kind: ProjectKind::Project,
            name: format!("Project {case}"),
            project_id: Some("aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa".into()),
            min_reader_version: FILE_VERSION,
            required_features: Vec::new(),
            material_table: 1,
            next_definition_id: 50, // intentionally lower than board max -> monotonic bump!
            library,
            drafts,
            board_entries,
            boards,
            assemblies: vec![AssemblyManifestEntry {
                id: "sys".into(),
                name: "System".into(),
                path: "assemblies/system.json".into(),
            }],
            mechanical: vec![MechanicalManifestEntry {
                id: "frame".into(),
                path: "mechanical/frame.sc".into(),
            }],
            extensions: extensions.clone(),
            extra_entries: extra_entries.clone(),
        };

        let tree = encode_multi_board_tree(&multi)?;
        let decoded = decode_multi_board_tree(&tree, LoadMode::Full)?;
        assert_eq!(
            decoded.board_ids(),
            specs.iter().map(|s| s.0).collect::<Vec<_>>()
        );
        assert!(decoded.next_definition_id >= expected_max_def);
        assert_eq!(decoded.extensions, extensions);
        assert_eq!(decoded.extra_entries, extra_entries);
        for &(slug, _, title, w, _) in specs {
            let b = decoded.board(slug).ok_or("missing decoded board")?;
            assert_eq!(b.project.properties.title, title);
            assert_eq!(b.project.board_size_mm()[0], w as f64);
        }
        // Determinism: re-encoding decoded multi-board tree produces identical bytes.
        assert_eq!(encode_multi_board_tree(&decoded)?, tree);
    }
    Ok(())
}
