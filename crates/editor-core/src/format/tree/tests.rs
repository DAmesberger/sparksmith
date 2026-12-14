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
        assert!(tree.get("properties.json").is_some());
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
                    rotation_mdeg: 0,
                    side: Layer::Top,
                },
                BlueprintPlacement {
                    slot: "r_out".into(),
                    offset_nm: PointNm::new(Nm::new(5_000_000)?, Nm::new(0)?),
                    rotation_mdeg: 90_000,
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
    assert!(board_text.contains(&format!("\"dimension_order\":[{d_high},{d_low}]")));
    // boards/main/dimensions.jsonl itself is sorted ascending by id.
    let dims_text = std::str::from_utf8(
        tree.get("boards/main/dimensions.jsonl")
            .ok_or("missing dimensions.jsonl")?
            .as_slice(),
    )?;
    let lines: Vec<&str> = dims_text.lines().collect();
    assert_eq!(lines.len(), 3);
    assert!(lines[1].starts_with(&format!("{{\"id\":{d_low},")));
    assert!(lines[2].starts_with(&format!("{{\"id\":{d_high},")));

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
