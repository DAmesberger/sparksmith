//! Comprehensive tests for Smart Parametric Blueprints:
//! - Automatic netlist topology matching on a scrambled-designator AP6320x buck
//!   converter (including parallel 10 µF 0805 + 100 nF 0402 tie-breaking)
//! - Blueprint placement & strictly internal copper application (0 DRC, 0 open internal nets)
//! - Sandboxed Rhai formula rules in live ERC (3.3 V pass, 1.6 V forbid on R11/R12)
//! - Advisory `snap_e96` compute solver when `v_out` changes to 5.0 V (never silently mutates BOM;
//!   updates only on explicit `block.apply_suggested_values`, with 1-step undo)
//! - Rhai sandbox safety against infinite loops, `eval`, `import`, data growth, and bad returns
use crate::Id;
use crate::diagnostics::{FindingCode, ObjectRef};
use crate::fields::{FieldDefinition, QuantityKind, ValueType};
use crate::instances::blocks::BlockCommand as B;
use crate::instances::blocks::matcher::{
    extract_primary_si, format_si_value, normalize_package, parse_si_text,
};
use crate::instances::blocks::rules::{snap_e12, snap_e24, snap_e96};
use crate::layout::LayoutCommand as L;
use crate::layout::blocks::{BlueprintVerdictKind, pad_to_net_id};
use crate::model::block::{
    BlockBlueprint, BlueprintCompute, BlueprintParam, BlueprintPlacement, BlueprintRoute,
    BlueprintRouteKind, BlueprintRule, BlueprintSlot, BlueprintTerminal, BlueprintTopologyEdge,
    SlotRole,
};
use crate::model::{CopperLayer, Layer};
use crate::quantity::{UnitOfMeasure, UnitSet};
use crate::schematic::SchematicCommand;
use crate::tests::support::{self, Spec};
use crate::units::{Nm, PointNm};
use crate::{Engine, Operation, Outcome, Query, QueryResult};

type Fallible<T = ()> = std::result::Result<T, Box<dyn std::error::Error>>;

struct BuckFixture {
    engine: Engine,
    block_id: Id,
    u5: Id,
    c18: Id,
    c19: Id,
    c20: Id,
    c21: Id,
    l2: Id,
    r11: Id,
    r12: Id,
    res_field: crate::FieldRef,
}

fn unit(symbol: &str, aliases: &[&str]) -> UnitOfMeasure {
    UnitOfMeasure {
        symbol: symbol.into(),
        aliases: aliases.iter().map(|s| (*s).to_owned()).collect(),
        scale: 1.0,
        offset: None,
        si_prefixes: true,
    }
}

fn publish_qty_field(
    engine: &mut Engine,
    kind_name: &str,
    field_name: &str,
    symbol: &str,
    aliases: &[&str],
) -> Fallible<crate::FieldRef> {
    let kind = support::publish_kind(
        engine,
        kind_name,
        QuantityKind {
            units: UnitSet {
                dimension: [0; 7],
                units: vec![unit(symbol, aliases)],
            },
            default_unit: symbol.into(),
        },
    )?;
    let field = support::publish_field(
        engine,
        field_name,
        FieldDefinition {
            value_type: ValueType::Quantity {
                kind,
                min: None,
                max: None,
            },
            ..Default::default()
        },
    )?;
    Ok(field)
}

fn publish_named_part(
    engine: &mut Engine,
    spec: &Spec<'_>,
    package_name: &str,
    designator_prefix: &str,
    fields: Vec<crate::fields::FieldSelection>,
) -> Fallible<support::Fixture> {
    let f = support::draft(engine, spec)?;
    support::with(engine, f.component, support::component_body, |c| {
        c.designator_prefix = designator_prefix.into();
        c.fields = fields;
    })?;
    // Update package metadata name to carry the package code (e.g. "0805", "0402", "TSOT-23-6").
    let pkg_draft = engine
        .drafts()
        .get(f.package)
        .ok_or("missing pkg draft")?
        .clone();
    support::edit(
        engine,
        vec![crate::library::DraftEdit {
            id: f.package,
            meta: support::meta(package_name),
            definition: pkg_draft.definition,
        }],
    )?;
    support::publish(engine, f.all())?;
    Ok(f)
}

fn connect_net(engine: &mut Engine, name: &str, pins: &[(Id, u32)]) -> Fallible {
    support::apply(
        engine,
        Operation::Schematic(SchematicCommand::ConnectNetLabel {
            sheet: None,
            name: name.into(),
            kind: crate::LabelKind::Local,
            pins: pins.iter().map(|&(id, t)| support::ep(id, t)).collect(),
            stub: None,
        }),
    )?;
    Ok(())
}

/// Build a realistic scrambled-designator AP63203 buck converter schematic wrapped
/// in a Block with a complete Smart Parametric Blueprint (empty `slot_bindings` initially).
fn build_ap6320x_buck() -> Fallible<BuckFixture> {
    let mut engine = Engine::default();
    support::choose_profile(&mut engine)?;

    let res_field = publish_qty_field(&mut engine, "Resistance", "Resistance", "Ω", &["ohm", "R"])?;
    let cap_field = publish_qty_field(&mut engine, "Capacitance", "Capacitance", "F", &[])?;
    let ind_field = publish_qty_field(&mut engine, "Inductance", "Inductance", "H", &[])?;
    let volt_field = publish_qty_field(&mut engine, "Voltage", "Voltage Rating", "V", &[])?;
    let curr_field = publish_qty_field(&mut engine, "Current", "Saturation Current", "A", &[])?;

    // 1. AP63203 buck IC (TSOT-23-6): 1=BST, 2=GND, 3=FB, 4=EN, 5=VIN, 6=SW
    let ic_spec = Spec {
        name: "AP63203",
        terminals: vec![
            (1, "BST", support::passive()),
            (2, "GND", support::passive()),
            (3, "FB", support::passive()),
            (4, "EN", support::passive()),
            (5, "VIN", support::passive()),
            (6, "SW", support::passive()),
        ],
        units: vec![(
            1,
            "A",
            vec![
                (1, [-5.0, 5.0]),
                (2, [-5.0, 0.0]),
                (3, [-5.0, -5.0]),
                (4, [5.0, -5.0]),
                (5, [5.0, 0.0]),
                (6, [5.0, 5.0]),
            ],
        )],
        package: vec![(1, "1"), (2, "2"), (3, "3"), (4, "4"), (5, "5"), (6, "6")],
        mapping: vec![(1, 1), (2, 2), (3, 3), (4, 4), (5, 5), (6, 6)],
        physical: true,
    };
    let ic_fix = publish_named_part(&mut engine, &ic_spec, "TSOT-23-6", "U", vec![])?;

    let two_pin_spec = |name: &'static str| Spec {
        name,
        terminals: vec![(1, "1", support::passive()), (2, "2", support::passive())],
        units: vec![(1, "A", vec![(1, [-5.0, 0.0]), (2, [5.0, 0.0])])],
        package: vec![(1, "1"), (2, "2")],
        mapping: vec![(1, 1), (2, 2)],
        physical: true,
    };

    let cap_0805 = publish_named_part(
        &mut engine,
        &two_pin_spec("Cap 0805"),
        "Chip 0805 (2012 Metric)",
        "C",
        vec![support::select(cap_field), support::select(volt_field)],
    )?;
    let cap_0402 = publish_named_part(
        &mut engine,
        &two_pin_spec("Cap 0402"),
        "Chip 0402 (1005 Metric)",
        "C",
        vec![support::select(cap_field), support::select(volt_field)],
    )?;
    let ind_4040 = publish_named_part(
        &mut engine,
        &two_pin_spec("Inductor SMD-4040"),
        "SMD-4040",
        "L",
        vec![support::select(ind_field), support::select(curr_field)],
    )?;
    let res_0402 = publish_named_part(
        &mut engine,
        &two_pin_spec("Resistor 0402"),
        "Chip 0402 (1005 Metric)",
        "R",
        vec![support::select(res_field)],
    )?;

    // Place all 8 scrambled-designator parts on the schematic.
    let (u5, _) = support::place(&mut engine, &ic_fix, "U5", 1, [20.0, 20.0])?;
    let (c18, _) = support::place(&mut engine, &cap_0805, "C18", 1, [0.0, 30.0])?;
    let (c19, _) = support::place(&mut engine, &cap_0402, "C19", 1, [0.0, 15.0])?;
    let (c20, _) = support::place(&mut engine, &cap_0402, "C20", 1, [20.0, 40.0])?;
    let (l2, _) = support::place(&mut engine, &ind_4040, "L2", 1, [45.0, 30.0])?;
    let (c21, _) = support::place(&mut engine, &cap_0805, "C21", 1, [70.0, 30.0])?;
    let (r11, _) = support::place(&mut engine, &res_0402, "R11", 1, [45.0, 5.0])?;
    let (r12, _) = support::place(&mut engine, &res_0402, "R12", 1, [70.0, 5.0])?;

    // Assign realistic 3.3 V buck values & ratings.
    support::set_properties(
        &mut engine,
        c18,
        vec![
            support::text(cap_field, "10 uF"),
            support::text(volt_field, "25 V"),
        ],
    )?;
    support::set_properties(
        &mut engine,
        c19,
        vec![
            support::text(cap_field, "100 nF"),
            support::text(volt_field, "25 V"),
        ],
    )?;
    support::set_properties(
        &mut engine,
        c20,
        vec![
            support::text(cap_field, "100 nF"),
            support::text(volt_field, "25 V"),
        ],
    )?;
    support::set_properties(
        &mut engine,
        c21,
        vec![
            support::text(cap_field, "22 uF"),
            support::text(volt_field, "16 V"),
        ],
    )?;
    support::set_properties(
        &mut engine,
        l2,
        vec![
            support::text(ind_field, "4.7 uH"),
            support::text(curr_field, "3.5 A"),
        ],
    )?;
    support::set_properties(&mut engine, r11, vec![support::text(res_field, "31.6 kΩ")])?;
    support::set_properties(&mut engine, r12, vec![support::text(res_field, "10 kΩ")])?;

    // Wire the schematic nets with deliberately non-canonical names so the matcher
    // must rely on pure netlist graph isomorphism (never net-name guessing!):
    // N_RAIL_A (VIN): U5.5(VIN), U5.4(EN), C18.1, C19.1
    connect_net(
        &mut engine,
        "N_RAIL_A",
        &[(u5, 5), (u5, 4), (c18, 1), (c19, 1)],
    )?;
    // N_REF_0 (GND): U5.2(GND), C18.2, C19.2, C21.2, R12.2
    connect_net(
        &mut engine,
        "N_REF_0",
        &[(u5, 2), (c18, 2), (c19, 2), (c21, 2), (r12, 2)],
    )?;
    // N_BOOT (BST): U5.1(BST), C20.1
    connect_net(&mut engine, "N_BOOT", &[(u5, 1), (c20, 1)])?;
    // N_NODE1 (SW): U5.6(SW), C20.2, L2.1
    connect_net(&mut engine, "N_NODE1", &[(u5, 6), (c20, 2), (l2, 1)])?;
    // N_RAIL_B (VOUT): L2.2, C21.1, R11.1
    connect_net(&mut engine, "N_RAIL_B", &[(l2, 2), (c21, 1), (r11, 1)])?;
    // N_SENSE (FB): U5.3(FB), R11.2, R12.1
    connect_net(&mut engine, "N_SENSE", &[(u5, 3), (r11, 2), (r12, 1)])?;

    // Create the Block wrapping all 8 parts (with scrambled order!).
    let Outcome::BlockAdded { block: block_id } = support::apply(
        &mut engine,
        Operation::Block(B::Add {
            parts: vec![r12, c19, u5, c21, l2, c18, r11, c20],
            name: Some("Buck 3V3".into()),
        }),
    )?
    else {
        return Err("expected BlockAdded".into());
    };

    // Build the slot-keyed Smart Parametric Blueprint for AP6320x.
    let mm = |x: f64, y: f64| -> Fallible<PointNm> { Ok(PointNm::from_mm_f64_rounded([x, y])?) };
    let blueprint = BlockBlueprint {
        source: Some("AP63203 Datasheet Rev 2, Fig. 29".into()),
        anchor_slot: Some("ic".into()),
        slots: vec![
            BlueprintSlot {
                name: "ic".into(),
                role: SlotRole::Ic,
                optional: false,
                mpn_prefix: Some("AP6320".into()),
                nominal_si: None,
                package_hint: Some("TSOT-23-6".into()),
            },
            BlueprintSlot {
                name: "c_in".into(),
                role: SlotRole::Capacitor,
                optional: false,
                mpn_prefix: None,
                nominal_si: Some(10e-6),
                package_hint: Some("0805".into()),
            },
            BlueprintSlot {
                name: "c_in_hf".into(),
                role: SlotRole::Capacitor,
                optional: false,
                mpn_prefix: None,
                nominal_si: Some(100e-9),
                package_hint: Some("0402".into()),
            },
            BlueprintSlot {
                name: "c_bst".into(),
                role: SlotRole::Capacitor,
                optional: false,
                mpn_prefix: None,
                nominal_si: Some(100e-9),
                package_hint: Some("0402".into()),
            },
            BlueprintSlot {
                name: "l_sw".into(),
                role: SlotRole::Inductor,
                optional: false,
                mpn_prefix: None,
                nominal_si: Some(4.7e-6),
                package_hint: None,
            },
            BlueprintSlot {
                name: "c_out".into(),
                role: SlotRole::Capacitor,
                optional: false,
                mpn_prefix: None,
                nominal_si: Some(22e-6),
                package_hint: Some("0805".into()),
            },
            BlueprintSlot {
                name: "r_fb_top".into(),
                role: SlotRole::Resistor,
                optional: false,
                mpn_prefix: None,
                nominal_si: Some(31_600.0),
                package_hint: Some("0402".into()),
            },
            BlueprintSlot {
                name: "r_fb_bot".into(),
                role: SlotRole::Resistor,
                optional: false,
                mpn_prefix: None,
                nominal_si: Some(10_000.0),
                package_hint: Some("0402".into()),
            },
        ],
        topology: vec![
            BlueprintTopologyEdge {
                from_slot: "ic".into(),
                from_pin: "VIN".into(),
                to_slot: "c_in".into(),
                to_pin: "*".into(),
                net_tag: Some("vin".into()),
            },
            BlueprintTopologyEdge {
                from_slot: "ic".into(),
                from_pin: "GND".into(),
                to_slot: "c_in".into(),
                to_pin: "*".into(),
                net_tag: Some("gnd".into()),
            },
            BlueprintTopologyEdge {
                from_slot: "ic".into(),
                from_pin: "VIN".into(),
                to_slot: "c_in_hf".into(),
                to_pin: "*".into(),
                net_tag: Some("vin".into()),
            },
            BlueprintTopologyEdge {
                from_slot: "ic".into(),
                from_pin: "GND".into(),
                to_slot: "c_in_hf".into(),
                to_pin: "*".into(),
                net_tag: Some("gnd".into()),
            },
            BlueprintTopologyEdge {
                from_slot: "ic".into(),
                from_pin: "BST".into(),
                to_slot: "c_bst".into(),
                to_pin: "*".into(),
                net_tag: Some("bst".into()),
            },
            BlueprintTopologyEdge {
                from_slot: "ic".into(),
                from_pin: "SW".into(),
                to_slot: "c_bst".into(),
                to_pin: "*".into(),
                net_tag: Some("sw".into()),
            },
            BlueprintTopologyEdge {
                from_slot: "ic".into(),
                from_pin: "SW".into(),
                to_slot: "l_sw".into(),
                to_pin: "*".into(),
                net_tag: Some("sw".into()),
            },
            BlueprintTopologyEdge {
                from_slot: "l_sw".into(),
                from_pin: "*".into(),
                to_slot: "c_out".into(),
                to_pin: "*".into(),
                net_tag: Some("vout".into()),
            },
            BlueprintTopologyEdge {
                from_slot: "ic".into(),
                from_pin: "GND".into(),
                to_slot: "c_out".into(),
                to_pin: "*".into(),
                net_tag: Some("gnd".into()),
            },
            BlueprintTopologyEdge {
                from_slot: "r_fb_top".into(),
                from_pin: "*".into(),
                to_slot: "l_sw".into(),
                to_pin: "*".into(),
                net_tag: Some("vout".into()),
            },
            BlueprintTopologyEdge {
                from_slot: "r_fb_top".into(),
                from_pin: "*".into(),
                to_slot: "ic".into(),
                to_pin: "FB".into(),
                net_tag: Some("fb".into()),
            },
            BlueprintTopologyEdge {
                from_slot: "r_fb_bot".into(),
                from_pin: "*".into(),
                to_slot: "ic".into(),
                to_pin: "FB".into(),
                net_tag: Some("fb".into()),
            },
            BlueprintTopologyEdge {
                from_slot: "r_fb_bot".into(),
                from_pin: "*".into(),
                to_slot: "ic".into(),
                to_pin: "GND".into(),
                net_tag: Some("gnd".into()),
            },
        ],
        params: vec![
            BlueprintParam {
                name: "v_out".into(),
                label: "Output voltage".into(),
                unit: "V".into(),
                default_si: 3.3,
                min_si: Some(0.8),
                max_si: Some(12.0),
            },
            BlueprintParam {
                name: "v_in_max".into(),
                label: "Max input voltage".into(),
                unit: "V".into(),
                default_si: 12.0,
                min_si: Some(3.8),
                max_si: Some(32.0),
            },
        ],
        rules: vec![
            BlueprintRule {
                id: "fb_divider".into(),
                summary: "Feedback resistor ratio sets target Vout".into(),
                script: r#"
                    if !bound("r_fb_top") || !bound("r_fb_bot") {
                        return ok();
                    }
                    let v_target = param("v_out");
                    let v_calc = 0.8 * (1.0 + value("r_fb_top") / value("r_fb_bot"));
                    let err = abs(v_calc - v_target) / v_target;
                    if err > 0.05 {
                        forbid("Feedback divider sets Vout=" + v_calc + " V vs target " + v_target + " V.", ["r_fb_top", "r_fb_bot"])
                    } else if err > 0.02 {
                        warn("Feedback divider drifts >2% from target Vout.", ["r_fb_top", "r_fb_bot"])
                    } else {
                        ok()
                    }
                "#
                .into(),
                source: Some("p.14, Eq. 1 & Table 2".into()),
            },
            BlueprintRule {
                id: "cin_derating".into(),
                summary: "Input capacitor voltage derating >= 1.5x Vin_max".into(),
                script: r#"
                    if !bound("c_in") || !has_field("c_in", "voltage_rating") {
                        return ok();
                    }
                    let req_v = param("v_in_max") * 1.5;
                    if field("c_in", "voltage_rating") < req_v {
                        warn("Input capacitor voltage rating is below 1.5x Vin_max.", ["c_in"])
                    } else {
                        ok()
                    }
                "#
                .into(),
                source: Some("p.15, Input Capacitor".into()),
            },
            BlueprintRule {
                id: "inductor_range".into(),
                summary: "Switching inductor in recommended 2.2 uH - 10 uH range".into(),
                script: r#"
                    if !bound("l_sw") {
                        return ok();
                    }
                    let l = value("l_sw");
                    if l < 2.2e-6 || l > 10.0e-6 {
                        require("Switching inductor should be between 2.2 uH and 10 uH.", ["l_sw"])
                    } else {
                        ok()
                    }
                "#
                .into(),
                source: Some("p.14, Table 2".into()),
            },
        ],
        computes: vec![BlueprintCompute {
            slot: "r_fb_top".into(),
            label: "Top feedback resistor".into(),
            unit: "Ω".into(),
            script: r#"snap_e96(value("r_fb_bot") * (param("v_out") / 0.8 - 1.0))"#.into(),
            source: Some("p.14, Eq. 1".into()),
        }],
        // Well-spaced, DRC-clean relative poses around `ic` at (0, 0).
        // Fixture pads in support.rs sit at `x = i * 1.5 - 1.5, y = 0.0` (Top SMD):
        //   ic pads: 1=(-1.5,0), 2=(0,0), 3=(1.5,0), 4=(3.0,0), 5=(4.5,0), 6=(6.0,0)
        //   2-pin pads: 1=(-1.5,0), 2=(0,0)
        placements: vec![
            BlueprintPlacement {
                slot: "ic".into(),
                offset_nm: mm(0.0, 0.0)?,
                rotation_mdeg: crate::units::Angle::ZERO,
                side: Layer::Top,
            },
            BlueprintPlacement {
                slot: "c_bst".into(),
                offset_nm: mm(0.0, 7.0)?,
                rotation_mdeg: crate::units::Angle::ZERO,
                side: Layer::Top,
            },
            BlueprintPlacement {
                slot: "l_sw".into(),
                offset_nm: mm(7.5, 7.0)?,
                rotation_mdeg: crate::units::Angle::ZERO,
                side: Layer::Top,
            },
            BlueprintPlacement {
                slot: "c_out".into(),
                offset_nm: mm(15.0, 7.0)?,
                rotation_mdeg: crate::units::Angle::ZERO,
                side: Layer::Top,
            },
            BlueprintPlacement {
                slot: "c_in".into(),
                offset_nm: mm(-8.0, -7.0)?,
                rotation_mdeg: crate::units::Angle::ZERO,
                side: Layer::Top,
            },
            BlueprintPlacement {
                slot: "c_in_hf".into(),
                offset_nm: mm(-15.0, -7.0)?,
                rotation_mdeg: crate::units::Angle::ZERO,
                side: Layer::Top,
            },
            BlueprintPlacement {
                slot: "r_fb_bot".into(),
                offset_nm: mm(3.0, -7.0)?,
                rotation_mdeg: crate::units::Angle::ZERO,
                side: Layer::Top,
            },
            BlueprintPlacement {
                slot: "r_fb_top".into(),
                offset_nm: mm(10.0, -7.0)?,
                rotation_mdeg: crate::units::Angle::ZERO,
                side: Layer::Top,
            },
        ],
        // Strictly internal routes connecting BST, SW, and FB cleanly on Top with 0 crossings!
        routes: vec![
            // BST: ic pad 1 (-1.5, 0) -> c_bst pad 1 (-1.5, 7)
            BlueprintRoute {
                net_anchor: Some(BlueprintTerminal {
                    slot: "ic".into(),
                    pad: "1".into(),
                }),
                layer: CopperLayer::Top,
                width_nm: Nm::new(300_000)?,
                points: vec![mm(-1.5, 0.0)?, mm(-1.5, 7.0)?],
                kind: BlueprintRouteKind::Track,
            },
            // SW: c_bst pad 2 (0, 7) -> l_sw pad 1 (6.0, 7) -> ic pad 6 (6.0, 0)
            BlueprintRoute {
                net_anchor: Some(BlueprintTerminal {
                    slot: "ic".into(),
                    pad: "6".into(),
                }),
                layer: CopperLayer::Top,
                width_nm: Nm::new(400_000)?,
                points: vec![mm(0.0, 7.0)?, mm(6.0, 7.0)?, mm(6.0, 0.0)?],
                kind: BlueprintRouteKind::Track,
            },
            // FB: ic pad 3 (1.5, 0) -> (1.5, -4) -> r_fb_bot pad 1 (1.5, -7)
            //     and (1.5, -4) -> (10.0, -4) -> r_fb_top pad 2 (10.0, -7)
            BlueprintRoute {
                net_anchor: Some(BlueprintTerminal {
                    slot: "ic".into(),
                    pad: "3".into(),
                }),
                layer: CopperLayer::Top,
                width_nm: Nm::new(250_000)?,
                points: vec![mm(1.5, 0.0)?, mm(1.5, -4.0)?, mm(1.5, -7.0)?],
                kind: BlueprintRouteKind::Track,
            },
            BlueprintRoute {
                net_anchor: Some(BlueprintTerminal {
                    slot: "ic".into(),
                    pad: "3".into(),
                }),
                layer: CopperLayer::Top,
                width_nm: Nm::new(250_000)?,
                points: vec![mm(1.5, -4.0)?, mm(10.0, -4.0)?, mm(10.0, -7.0)?],
                kind: BlueprintRouteKind::Track,
            },
        ],
        vias: vec![],
        constraints: vec![],
    };

    support::apply(
        &mut engine,
        Operation::Block(B::SetBlueprint {
            id: block_id,
            blueprint: Some(blueprint),
        }),
    )?;

    Ok(BuckFixture {
        engine,
        block_id,
        u5,
        c18,
        c19,
        c20,
        c21,
        l2,
        r11,
        r12,
        res_field,
    })
}

#[test]
fn ap6320x_scrambled_buck_auto_matches_all_slots_with_parallel_cap_tie_break_and_applies_cleanly()
-> Fallible {
    let mut f = build_ap6320x_buck()?;

    // Before matching, all 8 required slots are unbound -> ERC flags BlockSlotUnbound!
    let pre_erc = crate::erc::checks(f.engine.project());
    let unbound_count = pre_erc
        .iter()
        .filter(|x| x.code == FindingCode::BlockSlotUnbound)
        .count();
    assert_eq!(
        unbound_count, 8,
        "expected 8 unbound slots before match: {pre_erc:?}"
    );

    // 1. Auto-match via schematic netlist topology isomorphism.
    let Outcome::BlockMatched { report } = support::apply(
        &mut f.engine,
        Operation::Block(B::MatchBlueprint { id: f.block_id }),
    )?
    else {
        return Err("expected BlockMatched".into());
    };

    assert!(
        report.unmatched_required.is_empty(),
        "all required slots must match: {report:?}"
    );
    assert!(
        report.ambiguous_slots.is_empty(),
        "parallel 10uF 0805 + 100nF 0402 caps must disambiguate cleanly: {report:?}"
    );
    assert!(
        (report.confidence - 1.0).abs() < 1e-9,
        "confidence={}",
        report.confidence
    );
    assert_eq!(report.bindings.get("ic"), Some(&f.u5));
    assert_eq!(report.bindings.get("c_in"), Some(&f.c18));
    assert_eq!(report.bindings.get("c_in_hf"), Some(&f.c19));
    assert_eq!(report.bindings.get("c_bst"), Some(&f.c20));
    assert_eq!(report.bindings.get("c_out"), Some(&f.c21));
    assert_eq!(report.bindings.get("l_sw"), Some(&f.l2));
    assert_eq!(report.bindings.get("r_fb_top"), Some(&f.r11));
    assert_eq!(report.bindings.get("r_fb_bot"), Some(&f.r12));

    // 2. Place anchor U5 on the board and apply the slot-keyed blueprint.
    support::apply(
        &mut f.engine,
        Operation::Layout(L::Place {
            instance: f.u5,
            position: [22.0, 20.0],
            rotation_deg: 0.0,
            layer: Layer::Top,
        }),
    )?;
    support::apply(
        &mut f.engine,
        Operation::Block(B::ApplyBlueprint {
            id: f.block_id,
            apply_routes: true,
        }),
    )?;

    // Every member is placed at its exact blueprint relative pose.
    let c_bst_pl = f
        .engine
        .project()
        .placement_of(f.c20)
        .ok_or("c_bst unplaced")?;
    assert!((c_bst_pl.position_mm()[0] - 22.0).abs() < 1e-3);
    assert!((c_bst_pl.position_mm()[1] - 27.0).abs() < 1e-3);
    let l_sw_pl = f
        .engine
        .project()
        .placement_of(f.l2)
        .ok_or("l_sw unplaced")?;
    assert!((l_sw_pl.position_mm()[0] - 29.5).abs() < 1e-3);
    assert!((l_sw_pl.position_mm()[1] - 27.0).abs() < 1e-3);

    // Verify 0 DRC copper overlap/clearance/dangling errors and 0 open airwires on
    // the 3 blueprint-routed internal nets (BST, SW, FB).
    let drc = crate::layout::checks(f.engine.project(), &Default::default());
    let copper_drc: Vec<_> = drc
        .iter()
        .filter(|x| {
            matches!(
                x.code,
                FindingCode::BoardOverlap
                    | FindingCode::BoardClearance
                    | FindingCode::BoardTrackDangling
                    | FindingCode::BoardCourtyardOverlap
            )
        })
        .collect();
    assert!(
        copper_drc.is_empty(),
        "expected 0 copper DRC defects: {copper_drc:?}"
    );

    let graph = crate::layout::CopperGraph::of(f.engine.project());
    let bst_net = pad_to_net_id(f.engine.project(), f.u5, "1").ok_or("bst net")?;
    let sw_net = pad_to_net_id(f.engine.project(), f.u5, "6").ok_or("sw net")?;
    let fb_net = pad_to_net_id(f.engine.project(), f.u5, "3").ok_or("fb net")?;
    let open_internal: Vec<_> = graph
        .airwires()
        .into_iter()
        .filter(|(a, _)| [bst_net, sw_net, fb_net].contains(&a.net))
        .collect();
    assert!(
        open_internal.is_empty(),
        "expected 0 open airwires on internal blueprint nets: {open_internal:?}"
    );
    Ok(())
}

#[test]
fn ap6320x_erc_passes_at_3v3_forbids_wrong_1v6_divider_and_suggests_e96_for_5v_without_silent_mutation()
-> Fallible {
    let mut f = build_ap6320x_buck()?;
    support::apply(
        &mut f.engine,
        Operation::Block(B::MatchBlueprint { id: f.block_id }),
    )?;

    // 1. At 3.3 V with R11 = 31.6 kΩ, R12 = 10 kΩ -> 0 block ERC findings!
    let erc_3v3 = crate::erc::checks(f.engine.project());
    let block_findings: Vec<_> = erc_3v3
        .iter()
        .filter(|x| x.code.as_str().starts_with("block."))
        .collect();
    assert!(
        block_findings.is_empty(),
        "3.3 V AP63203 divider must pass ERC cleanly: {block_findings:?}"
    );

    // 2. Wrong divider: R11 = 10 kΩ -> Vout = 1.6 V vs 3.3 V -> BlockRuleForbid on R11 & R12!
    support::set_properties(
        &mut f.engine,
        f.r11,
        vec![support::text(f.res_field, "10 kΩ")],
    )?;
    let erc_wrong = crate::erc::checks(f.engine.project());
    let forbid = erc_wrong
        .iter()
        .find(|x| x.code == FindingCode::BlockRuleForbid)
        .ok_or("expected BlockRuleForbid for 1.6 V divider")?;
    assert!(
        forbid.objects.contains(&ObjectRef::Instance { id: f.r11 }),
        "forbid must point at R11: {:?}",
        forbid.objects
    );
    assert!(
        forbid.objects.contains(&ObjectRef::Instance { id: f.r12 }),
        "forbid must point at R12: {:?}",
        forbid.objects
    );
    assert!(
        forbid.message.contains("p.14, Eq. 1 & Table 2"),
        "forbid must include datasheet citation: {}",
        forbid.message
    );

    // 3. Restore R11 = 31.6 kΩ, then change `v_out` parameter to 5.0 V.
    support::set_properties(
        &mut f.engine,
        f.r11,
        vec![support::text(f.res_field, "31.6 kΩ")],
    )?;
    support::apply(
        &mut f.engine,
        Operation::Block(B::SetParam {
            id: f.block_id,
            name: "v_out".into(),
            value_si: Some(5.0),
        }),
    )?;

    // CRITICAL: Changing `v_out` MUST NOT silently mutate R11's BOM value!
    let r11_before = extract_primary_si(
        f.engine.project(),
        f.engine.project().instance(f.r11).ok_or("r11")?,
    )
    .ok_or("r11 value")?;
    assert!(
        (r11_before - 31_600.0).abs() < 1.0,
        "BOM must never be silently rewritten on set_param: got {r11_before}"
    );

    // Evaluate blueprint (read-only query) -> suggests exact snap_e96 value 52.3 kΩ!
    let QueryResult::BlueprintEvaluation(eval) = f
        .engine
        .query(Query::EvaluateBlueprint { id: f.block_id })?
    else {
        return Err("expected BlueprintEvaluation".into());
    };
    assert!(
        eval.rules
            .iter()
            .any(|r| r.id == "fb_divider" && r.kind == BlueprintVerdictKind::Forbid),
        "fb_divider should forbid 31.6k at 5.0V: {:?}",
        eval.rules
    );
    let suggestion = eval
        .suggestions
        .iter()
        .find(|s| s.slot == "r_fb_top")
        .ok_or("missing r_fb_top suggestion")?;
    assert_eq!(suggestion.instance, Some(f.r11));
    assert_eq!(suggestion.designator.as_deref(), Some("R11"));
    assert!(
        (suggestion.suggested_si - 52_300.0).abs() < 1e-6,
        "expected E96 52.3 kΩ, got {}",
        suggestion.suggested_si
    );
    assert_eq!(suggestion.suggested_text, "52.3 kΩ");
    assert!(suggestion.differs);

    // Still untouched after evaluate_blueprint!
    let r11_still = extract_primary_si(
        f.engine.project(),
        f.engine.project().instance(f.r11).ok_or("r11")?,
    )
    .ok_or("r11 value")?;
    assert!(
        (r11_still - 31_600.0).abs() < 1.0,
        "evaluate_blueprint must be strictly read-only"
    );

    // 4. Explicitly invoke `block.apply_suggested_values` -> updates R11 to 52.3 kΩ and clears ERC!
    let Outcome::BlockValuesApplied { updated } = support::apply(
        &mut f.engine,
        Operation::Block(B::ApplySuggestedValues {
            id: f.block_id,
            slots: Vec::new(),
        }),
    )?
    else {
        return Err("expected BlockValuesApplied".into());
    };
    assert_eq!(updated, vec![f.r11]);
    let r11_after = extract_primary_si(
        f.engine.project(),
        f.engine.project().instance(f.r11).ok_or("r11")?,
    )
    .ok_or("r11 value")?;
    assert!(
        (r11_after - 52_300.0).abs() < 1.0,
        "expected R11 updated to 52.3 kΩ, got {r11_after}"
    );

    let erc_5v = crate::erc::checks(f.engine.project());
    let errors_5v: Vec<_> = erc_5v
        .iter()
        .filter(|x| x.code.as_str().starts_with("block."))
        .collect();
    assert!(
        errors_5v.is_empty(),
        "ERC must clear to green after explicit Apply Suggested Values: {errors_5v:?}"
    );

    // 5. Undo reverts R11 back to 31.6 kΩ in one undo step!
    f.engine.undo()?;
    let r11_undone = extract_primary_si(
        f.engine.project(),
        f.engine.project().instance(f.r11).ok_or("r11")?,
    )
    .ok_or("r11 value")?;
    assert!((r11_undone - 31_600.0).abs() < 1.0);
    Ok(())
}

/// Beta.2 QA BUG-S3-04: binding a resistor to a capacitor slot is taken
/// (a binding is the user's call) but warned about, in the blueprint's
/// checks and in ERC, naming the part; a part of the slot's kind is not.
#[test]
fn a_part_of_the_wrong_kind_in_a_slot_is_warned_about() -> Fallible {
    let mut f = build_ap6320x_buck()?;
    support::apply(
        &mut f.engine,
        Operation::Block(B::MatchBlueprint { id: f.block_id }),
    )?;
    let role_checks =
        |engine: &Engine| -> Fallible<Vec<crate::instances::blocks::BlueprintRuleResult>> {
            let block = engine.project().block(f.block_id).ok_or("block")?;
            Ok(
                crate::instances::blocks::evaluate_blueprint(engine.project(), block)
                    .rules
                    .into_iter()
                    .filter(|r| {
                        r.id.starts_with(crate::instances::blocks::rules::SLOT_ROLE_CHECK)
                    })
                    .collect(),
            )
        };
    assert!(
        role_checks(&f.engine)?.is_empty(),
        "every matched part is of its slot's kind"
    );

    support::apply(
        &mut f.engine,
        Operation::Block(B::SetSlotBinding {
            id: f.block_id,
            slot: "c_in".into(),
            instance: Some(f.r11),
        }),
    )?;
    let checks = role_checks(&f.engine)?;
    assert_eq!(checks.len(), 1, "{checks:?}");
    let check = &checks[0];
    assert_eq!(check.id, "slot_role.c_in");
    assert_eq!(check.kind, BlueprintVerdictKind::Warn);
    assert_eq!(check.instances, vec![f.r11]);
    assert_eq!(
        check.message.as_deref(),
        Some("R11 is a resistor; slot 'c_in' takes a capacitor.")
    );
    let erc = crate::erc::checks(f.engine.project());
    let note = erc
        .iter()
        .find(|x| x.code == FindingCode::BlockRuleNote && x.message.contains("slot_role.c_in"))
        .ok_or("expected an ERC note for R11 in the capacitor slot")?;
    assert_eq!(note.objects, vec![ObjectRef::Instance { id: f.r11 }]);
    Ok(())
}

/// Beta.2 QA P1-4 & P1-5: when Apply Suggested Values mutates a component's
/// primary value (e.g. 31.6 kΩ → 52.3 kΩ), any stale bound Part MPN or MPN
/// property override is cleared so the BOM never carries a conflicting part
/// number; and changing a blueprint parameter immediately updates Datasheet
/// Check verdicts.
#[test]
fn apply_suggested_values_clears_stale_mpn_and_param_edit_updates_checks() -> Fallible {
    let mut f = build_ap6320x_buck()?;
    support::apply(
        &mut f.engine,
        Operation::Block(B::MatchBlueprint { id: f.block_id }),
    )?;
    // Assign a concrete Part (with MPN) matching the initial 31.6 kΩ R11.
    let r11_inst = f.engine.project().instance(f.r11).ok_or("r11")?;
    let comp_ref = r11_inst.component;
    let binding = crate::ids::BindingRef::new(
        r11_inst.physical.as_ref().ok_or("r11 physical")?.binding,
        crate::ids::Revision::FIRST,
    );
    let Some(crate::fields::FieldOverride::Assigned(r11_val)) =
        r11_inst.properties.get(&f.res_field.id).cloned()
    else {
        return Err("r11 resistance value".into());
    };
    let Outcome::DraftCreated { id: part_id } = support::apply(
        &mut f.engine,
        Operation::Library(crate::LibraryCommand::NewDraft {
            meta: crate::library::DefinitionMeta {
                name: "RC0603FR-0731K6L".into(),
                ..crate::library::DefinitionMeta::default()
            },
            definition: crate::library::Definition::Part(Box::new(
                crate::library::PartDefinition {
                    next_local: 1,
                    component: comp_ref,
                    binding,
                    manufacturer: "Yageo".into(),
                    mpn: "RC0603FR-0731K6L".into(),
                    specs: vec![crate::fields::RatedSpec {
                        field: f.res_field,
                        value: r11_val,
                        meaning: crate::fields::SpecMeaning::ExactNominal,
                        kind: None,
                        conditions: Vec::new(),
                        citation: None,
                    }],
                    references: Vec::new(),
                    offers: Vec::new(),
                    provenance: crate::library::Provenance::default(),
                    top_mark: None,
                },
            )),
        }),
    )?
    else {
        return Err("expected Part draft".into());
    };
    let Outcome::Published { revisions } = support::apply(
        &mut f.engine,
        Operation::Library(crate::LibraryCommand::Publish {
            drafts: vec![part_id],
            close: true,
        }),
    )?
    else {
        return Err("expected Published".into());
    };
    let part_ref = crate::ids::PartRef::new(revisions[0].id, revisions[0].revision);
    support::apply(
        &mut f.engine,
        Operation::Instance(crate::InstanceCommand::AssignPart {
            instances: vec![f.r11],
            part: Some(part_ref),
        }),
    )?;
    assert!(
        f.engine
            .project()
            .instance(f.r11)
            .ok_or("r11")?
            .part
            .is_some(),
        "R11 should start bound to the 31.6 kΩ Part"
    );

    // Change v_out from 3.3 V -> 5.0 V: datasheet check verdict must flip
    // immediately from Ok to Forbid/Require (never stale Pass!).
    support::apply(
        &mut f.engine,
        Operation::Block(B::SetParam {
            id: f.block_id,
            name: "v_out".into(),
            value_si: Some(5.0),
        }),
    )?;
    let block = f.engine.project().block(f.block_id).ok_or("block")?;
    let eval_before_apply = crate::instances::blocks::evaluate_blueprint(f.engine.project(), block);
    assert!(
        eval_before_apply
            .rules
            .iter()
            .any(|r| r.kind != BlueprintVerdictKind::Ok),
        "datasheet check must fail immediately after param change: {:?}",
        eval_before_apply.rules
    );

    // Explicit Apply Suggested Values updates R11 to 52.3 kΩ and MUST clear
    // the stale 31.6 kΩ bound Part so the BOM doesn't ship a wrong MPN!
    support::apply(
        &mut f.engine,
        Operation::Block(B::ApplySuggestedValues {
            id: f.block_id,
            slots: Vec::new(),
        }),
    )?;
    let r11 = f.engine.project().instance(f.r11).ok_or("r11")?;
    assert!(
        r11.part.is_none(),
        "Apply Suggested Values must clear stale bound Part MPN when value changes"
    );
    let block_after = f.engine.project().block(f.block_id).ok_or("block")?;
    let eval_after_apply =
        crate::instances::blocks::evaluate_blueprint(f.engine.project(), block_after);
    assert!(
        eval_after_apply
            .rules
            .iter()
            .all(|r| r.kind == BlueprintVerdictKind::Ok),
        "datasheet checks must pass after Apply Suggested Values: {:?}",
        eval_after_apply.rules
    );
    Ok(())
}

#[test]
fn rhai_blueprint_sandbox_rejects_infinite_loops_eval_imports_and_bad_returns_cleanly() -> Fallible
{
    let mut engine = Engine::demo()?;
    let r1 = engine.project().instances[0].id;
    let Outcome::BlockAdded { block: block_id } = support::apply(
        &mut engine,
        Operation::Block(B::Add {
            parts: vec![r1],
            name: Some("SandboxBlock".into()),
        }),
    )?
    else {
        return Err("expected BlockAdded".into());
    };

    let malicious_bp = BlockBlueprint {
        slots: vec![BlueprintSlot {
            name: "r1".into(),
            role: SlotRole::Resistor,
            optional: false,
            mpn_prefix: None,
            nominal_si: None,
            package_hint: None,
        }],
        rules: vec![
            BlueprintRule {
                id: "inf_loop".into(),
                summary: "Infinite loop must hit ops budget".into(),
                script: "loop { let x = 1; } ok()".into(),
                source: None,
            },
            BlueprintRule {
                id: "no_eval".into(),
                summary: "eval must be disabled".into(),
                script: r#"eval("1 + 1"); ok()"#.into(),
                source: None,
            },
            BlueprintRule {
                id: "no_import".into(),
                summary: "import must be disabled".into(),
                script: r#"import "fs" as fs; ok()"#.into(),
                source: None,
            },
            BlueprintRule {
                id: "string_bomb".into(),
                summary: "Unbounded string growth must hit size limit".into(),
                script: r#"let s = "abcdefgh"; for i in 0..30 { s += s; } ok()"#.into(),
                source: None,
            },
            BlueprintRule {
                id: "bad_return".into(),
                summary: "Non-verdict return must fail cleanly".into(),
                script: "42".into(),
                source: None,
            },
        ],
        ..Default::default()
    };

    support::apply(
        &mut engine,
        Operation::Block(B::SetBlueprint {
            id: block_id,
            blueprint: Some(malicious_bp),
        }),
    )?;
    support::apply(
        &mut engine,
        Operation::Block(B::SetSlotBinding {
            id: block_id,
            slot: "r1".into(),
            instance: Some(r1),
        }),
    )?;

    let QueryResult::BlueprintEvaluation(eval) =
        engine.query(Query::EvaluateBlueprint { id: block_id })?
    else {
        return Err("expected BlueprintEvaluation".into());
    };
    assert_eq!(eval.rules.len(), 5);
    for r in &eval.rules {
        assert_eq!(
            r.kind,
            BlueprintVerdictKind::Error,
            "malicious rule {} must fail cleanly: {r:?}",
            r.id
        );
        assert!(
            r.message.as_deref().is_some_and(|m| !m.is_empty()),
            "rule {} must carry an error message",
            r.id
        );
    }

    // ERC also reports all 5 safely as bounded BlockRuleUnmet findings without panicking.
    let erc = crate::erc::checks(engine.project());
    let unmet = erc
        .iter()
        .filter(|x| x.code == FindingCode::BlockRuleUnmet)
        .count();
    assert_eq!(unmet, 5, "expected 5 bounded ERC findings: {erc:?}");
    Ok(())
}

#[test]
fn si_parser_formatter_package_normalizer_and_e_series_snapping() {
    assert!((parse_si_text("31.6k").unwrap_or(0.0) - 31_600.0).abs() < 1e-6);
    assert!((parse_si_text("10 kΩ").unwrap_or(0.0) - 10_000.0).abs() < 1e-6);
    assert!((parse_si_text("4.7uH").unwrap_or(0.0) - 4.7e-6).abs() < 1e-12);
    assert!((parse_si_text("22µF").unwrap_or(0.0) - 22e-6).abs() < 1e-12);
    assert!((parse_si_text("100nF").unwrap_or(0.0) - 100e-9).abs() < 1e-14);
    assert!((parse_si_text("4k7").unwrap_or(0.0) - 4_700.0).abs() < 1e-6);
    assert!((parse_si_text("4R7").unwrap_or(0.0) - 4.7).abs() < 1e-9);
    assert!((parse_si_text("±1%").unwrap_or(0.0) - 0.01).abs() < 1e-9);

    assert_eq!(format_si_value(52_300.0, "Ω"), "52.3 kΩ");
    assert_eq!(format_si_value(4.7e-6, "H"), "4.7 µH");
    assert_eq!(format_si_value(100e-9, "F"), "100 nF");
    assert_eq!(format_si_value(3.3, "V"), "3.3 V");

    assert_eq!(normalize_package("Chip 0402 (1005 Metric)"), "0402");
    assert_eq!(normalize_package("R_0805_2012Metric"), "0805");
    assert_eq!(normalize_package("TSOT-23-6"), "TSOT-23-6");

    assert!((snap_e96(31_250.0) - 31_600.0).abs() < 1e-6);
    assert!((snap_e96(52_500.0) - 52_300.0).abs() < 1e-6);
    assert!((snap_e24(5_050.0) - 5_100.0).abs() < 1e-6);
    assert!((snap_e12(4_500.0) - 4_700.0).abs() < 1e-6);
}
