//! Pure, deterministic IPC-2581 (Rev B) XML manufacturing export reading
//! directly from the resolved production project ([`ProductionSnapshot`]).
//!
//! Written independently from the public IPC-2581B specification (`MILLIMETER`
//! units, 6-decimal nanometre coordinates) with zero external XML crate
//! dependencies. Every copper, mask, paste, silkscreen, profile, drill,
//! stackup, net, component and BOM element is derived from the exact same
//! production inventory as the Gerber X2, Excellon, and ODB++ v8.1 writers.
use super::artwork;
use super::assembly::{self, PlacementConvention};
use super::drill::{self, DrillHole, DrillSpanPair, HoleFeature, HoleFunction};
use super::gerber::Seg;
use super::job;
use super::snapshot::Identity;
use super::{FabFile, FabricationOptions, FileGroup};
use crate::completeness;
use crate::diagnostics::{Error, Result};
use crate::geometry::{Point, Shape, Transform2};
use crate::ids::Id;
use crate::layout::physical::LandOwner;
use crate::layout::{self, BoardDrawing, PlacedItem, PlacedPad};
use crate::library::{CHECK_CHORD_MM, OffsetPiece, Outline, PadKind, PadShape, PasteRule};
use crate::model::board::CutoutKind;
use crate::model::fill::FilledRegion;
use crate::model::{CopperLayer, DielectricKind, Layer, Project};
use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;

/// Canonical IPC-2581 copper layer name matching stackup order.
pub fn copper_layer_name(project: &Project, layer: CopperLayer) -> String {
    let n = project.stackup.index(layer).map_or(1, |i| i + 1);
    match layer {
        CopperLayer::Top => format!("L{n}_TOP"),
        CopperLayer::Bottom => format!("L{n}_BOTTOM"),
        CopperLayer::Inner(k) => format!("L{n}_INNER{k}"),
    }
}

/// Canonical IPC-2581 drill layer name for a non-through [`DrillSpanPair`]
/// (`"DRILL_L1_L2_BLIND"`, `"DRILL_L2_L3_BURIED"`, `"DRILL_L1_L2_MICROVIA"`).
pub fn drill_span_layer_name(pair: DrillSpanPair, layer_count: usize) -> String {
    let (s, e) = pair.one_based();
    let kind = if pair.microvia {
        "MICROVIA"
    } else if pair.is_blind(layer_count) {
        "BLIND"
    } else {
        "BURIED"
    };
    format!("DRILL_L{s}_L{e}_{kind}")
}

/// Canonical IPC-2581 `span` attribute (`"L1_TOP:L2_INNER1"`) for a drill pair.
pub fn drill_span_attr(
    project: &Project,
    copper_layers: &[CopperLayer],
    pair: DrillSpanPair,
) -> String {
    let start = copper_layers
        .get(pair.lo)
        .or_else(|| copper_layers.first())
        .map(|l| copper_layer_name(project, *l))
        .unwrap_or_else(|| "L1_TOP".into());
    let end = copper_layers
        .get(pair.hi)
        .or_else(|| copper_layers.last())
        .map(|l| copper_layer_name(project, *l))
        .unwrap_or_else(|| "L2_BOTTOM".into());
    format!("{start}:{end}")
}

/// Build the `{stem}-ipc2581.xml` [`FabFile`] for `project`.
pub fn file(
    project: &Project,
    identity: &Identity,
    options: &FabricationOptions,
    stem: &str,
) -> Result<FabFile> {
    let xml = render(project, identity, options)?;
    Ok(FabFile {
        name: format!("{stem}-ipc2581.xml"),
        group: FileGroup::Ipc2581,
        description: "IPC-2581 Rev B XML manufacturing & assembly package".into(),
        bytes: xml.into_bytes(),
    })
}

/// Render the complete deterministic IPC-2581 Rev B XML document.
pub fn render(
    project: &Project,
    identity: &Identity,
    options: &FabricationOptions,
) -> Result<String> {
    super::representable(project)?;

    let board = IpcBoard::of(project);
    let placement_rows = assembly::rows(project, &PlacementConvention::default())?;
    let copper_layers = project.stackup.layers();
    let layer_count = copper_layers.len();
    let first_copper = copper_layers
        .first()
        .map(|l| copper_layer_name(project, *l))
        .unwrap_or_else(|| "L1_TOP".into());
    let last_copper = copper_layers
        .last()
        .map(|l| copper_layer_name(project, *l))
        .unwrap_or_else(|| "L2_BOTTOM".into());
    let full_span = format!("{first_copper}:{last_copper}");

    // Partition drills by exact copper span so blind, buried, and microvia
    // holes are emitted in dedicated span-scoped drill layers instead of
    // collapsed into full-stack DRILL_PTH.
    let mut through_plated = Vec::new();
    let mut through_npth = Vec::new();
    let mut by_pair: BTreeMap<DrillSpanPair, Vec<DrillHole>> = BTreeMap::new();
    for item in drill::span_holes(project) {
        if !item.hole.plated {
            through_npth.push(item.hole);
            continue;
        }
        let pair = DrillSpanPair::of(item.span, &copper_layers).ok_or_else(|| {
            Error::Unsupported(
                "fabrication.via_span: a via span references layers not present in the board stackup"
                    .into(),
            )
        })?;
        if pair.is_through(layer_count) {
            through_plated.push(item.hole);
        } else {
            by_pair.entry(pair).or_default().push(item.hole);
        }
    }
    let has_pth = !through_plated.is_empty();
    let has_npth = !through_npth.is_empty();

    // Collect layer declarations in stackup order.
    let mut layer_decls: Vec<LayerDecl> = Vec::new();
    let has_top_silk = project.stackup.silkscreen_top && has_silk_content(&board, Layer::Top);
    let has_bot_silk = project.stackup.silkscreen_bottom && has_silk_content(&board, Layer::Bottom);
    let has_top_paste = has_paste_content(&board, Layer::Top);
    let has_bot_paste = has_paste_content(&board, Layer::Bottom);

    if has_top_silk {
        layer_decls.push(LayerDecl::new("TOP_LEGEND", "SILKSCREEN", "TOP", None));
    }
    if has_top_paste {
        layer_decls.push(LayerDecl::new("TOP_PASTE", "PASTE", "TOP", None));
    }
    if project.stackup.mask_top {
        layer_decls.push(LayerDecl::new("TOP_MASK", "SOLDERMASK", "TOP", None));
    }
    for (idx, layer) in copper_layers.iter().enumerate() {
        let name = copper_layer_name(project, *layer);
        let side = match layer {
            CopperLayer::Top => "TOP",
            CopperLayer::Bottom => "BOTTOM",
            CopperLayer::Inner(_) => "INTERNAL",
        };
        layer_decls.push(LayerDecl::new(&name, "SIGNAL", side, None));
        if let Some(d) = project.stackup.dielectrics.get(idx) {
            let func = match d.kind {
                DielectricKind::Core | DielectricKind::FlexCore => "DIELCORE",
                DielectricKind::Prepreg => "DIELPREG",
                DielectricKind::Coverlay => "COVERLAY",
                DielectricKind::Adhesive => "DIELADHV",
                DielectricKind::Stiffener => "OTHER",
            };
            layer_decls.push(LayerDecl::new(
                &format!("DIELECTRIC_{}", idx + 1),
                func,
                "INTERNAL",
                None,
            ));
        }
    }
    if project.stackup.mask_bottom {
        layer_decls.push(LayerDecl::new("BOT_MASK", "SOLDERMASK", "BOTTOM", None));
    }
    if has_bot_paste {
        layer_decls.push(LayerDecl::new("BOT_PASTE", "PASTE", "BOTTOM", None));
    }
    if has_bot_silk {
        layer_decls.push(LayerDecl::new("BOT_LEGEND", "SILKSCREEN", "BOTTOM", None));
    }
    if has_pth {
        layer_decls.push(LayerDecl::new(
            "DRILL_PTH",
            "DRILL",
            "ALL",
            Some(full_span.clone()),
        ));
    }
    if has_npth {
        layer_decls.push(LayerDecl::new(
            "DRILL_NPTH",
            "DRILL",
            "ALL",
            Some(full_span),
        ));
    }
    for &pair in by_pair.keys() {
        let name = drill_span_layer_name(pair, layer_count);
        let span = drill_span_attr(project, &copper_layers, pair);
        layer_decls.push(LayerDecl::new(&name, "DRILL", "ALL", Some(span)));
    }

    let mut xml = String::with_capacity(64 * 1024);
    xml.push_str("<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n");
    xml.push_str("<IPC-2581 revision=\"B\" xmlns=\"http://webstds.ipc.org/2581\">\n");

    // 1. <Content>
    let mode = if placement_rows.is_empty() {
        "FABRICATION"
    } else {
        "ASSEMBLY"
    };
    xml.push_str("  <Content roleRef=\"Owner\">\n");
    let _ = writeln!(xml, "    <FunctionMode mode=\"{mode}\" level=\"1\"/>");
    xml.push_str("    <StepRef name=\"pcb\"/>\n");
    for decl in &layer_decls {
        let _ = writeln!(xml, "    <LayerRef name=\"{}\"/>", xml_escape(&decl.name));
    }
    xml.push_str("    <BomRef name=\"BOM\"/>\n");
    xml.push_str("    <DictionaryStandard units=\"MILLIMETER\"/>\n");
    xml.push_str("    <DictionaryUser units=\"MILLIMETER\"/>\n");
    xml.push_str("  </Content>\n");

    // 2. <LogisticHeader>
    xml.push_str("  <LogisticHeader>\n");
    xml.push_str("    <Role id=\"Owner\" roleFunction=\"DESIGNER\"/>\n");
    let _ = writeln!(
        xml,
        "    <Enterprise id=\"Sparksmith\" code=\"SPARKSMITH\" name=\"{}\"/>",
        xml_escape(crate::product::NAME)
    );
    xml.push_str(
        "    <Person name=\"sparksmith\" enterpriseRef=\"Sparksmith\" roleRef=\"Owner\"/>\n",
    );
    xml.push_str("  </LogisticHeader>\n");

    // 3. <HistoryRecord> (deterministic when creation_date is None)
    let ts = options
        .creation_date
        .as_deref()
        .unwrap_or("1970-01-01T00:00:00Z");
    let comment = format!(
        "project={}, guid={}, revision={}",
        identity.name, identity.guid, identity.revision
    );
    let _ = writeln!(
        xml,
        "  <HistoryRecord number=\"1\" origination=\"{}\" lastChange=\"{}\" software=\"{}\" softwareVersion=\"{}\" comment=\"{}\">",
        xml_escape(ts),
        xml_escape(ts),
        xml_escape(crate::product::NAME),
        xml_escape(env!("CARGO_PKG_VERSION")),
        xml_escape(&comment),
    );
    let _ = writeln!(
        xml,
        "    <FileRevision fileRevisionId=\"{}\" comment=\"{}\"/>",
        xml_escape(&identity.revision),
        xml_escape(&identity.guid),
    );
    xml.push_str("  </HistoryRecord>\n");

    // 4. <Bom>
    write_bom(&mut xml, project, identity)?;

    // 5. <Ecad>
    let _ = writeln!(xml, "  <Ecad name=\"{}\">", xml_escape(&identity.name));
    xml.push_str("    <CadHeader units=\"MILLIMETER\">\n");
    xml.push_str("      <Spec name=\"SURFACE_FINISH\">\n");
    let _ = writeln!(
        xml,
        "        <SurfaceFinish finish=\"{}\"/>",
        xml_escape(job::finish(project.fabrication.pad_finish))
    );
    xml.push_str("      </Spec>\n");
    xml.push_str("    </CadHeader>\n");
    xml.push_str("    <CadData>\n");

    // 5a. <Layer> declarations
    for decl in &layer_decls {
        if let Some(span) = &decl.span {
            let _ = writeln!(
                xml,
                "      <Layer name=\"{}\" layerFunction=\"{}\" side=\"{}\" polarity=\"POSITIVE\" span=\"{}\"/>",
                xml_escape(&decl.name),
                decl.function,
                decl.side,
                xml_escape(span),
            );
        } else {
            let _ = writeln!(
                xml,
                "      <Layer name=\"{}\" layerFunction=\"{}\" side=\"{}\" polarity=\"POSITIVE\"/>",
                xml_escape(&decl.name),
                decl.function,
                decl.side,
            );
        }
    }

    // 5b. <Stackup>
    write_stackup(
        &mut xml,
        project,
        &copper_layers,
        has_top_silk,
        has_bot_silk,
    );

    // 5c. <Step name="pcb">
    xml.push_str("      <Step name=\"pcb\">\n");
    xml.push_str("        <Datum x=\"0.000000\" y=\"0.000000\"/>\n");
    write_profile(&mut xml, project)?;
    write_logical_nets(&mut xml, project, &board);
    write_packages(&mut xml, &board, &placement_rows);
    write_components(&mut xml, project, &board, &placement_rows);

    // Layer features: copper, mask, paste, silkscreen, drills
    for layer in &copper_layers {
        let name = copper_layer_name(project, *layer);
        write_copper_layer(&mut xml, &board, *layer, &name);
    }
    if project.stackup.mask_top {
        write_mask_layer(&mut xml, &board, Layer::Top, "TOP_MASK");
    }
    if project.stackup.mask_bottom {
        write_mask_layer(&mut xml, &board, Layer::Bottom, "BOT_MASK");
    }
    if has_top_paste {
        write_paste_layer(&mut xml, &board, Layer::Top, "TOP_PASTE");
    }
    if has_bot_paste {
        write_paste_layer(&mut xml, &board, Layer::Bottom, "BOT_PASTE");
    }
    if has_top_silk {
        write_silkscreen_layer(&mut xml, &board, Layer::Top, "TOP_LEGEND");
    }
    if has_bot_silk {
        write_silkscreen_layer(&mut xml, &board, Layer::Bottom, "BOT_LEGEND");
    }
    if has_pth {
        write_drill_layer(&mut xml, project, &through_plated, true, "DRILL_PTH");
    }
    if has_npth {
        write_drill_layer(&mut xml, project, &through_npth, false, "DRILL_NPTH");
    }
    for (pair, pair_holes) in &by_pair {
        let lyr_name = drill_span_layer_name(*pair, layer_count);
        write_drill_layer(&mut xml, project, pair_holes, true, &lyr_name);
    }

    xml.push_str("      </Step>\n");
    xml.push_str("    </CadData>\n");
    xml.push_str("  </Ecad>\n");
    xml.push_str("</IPC-2581>\n");
    Ok(xml)
}

// ---------------------------------------------------------------------------
// Board inventory & section writers
// ---------------------------------------------------------------------------

struct LayerDecl {
    name: String,
    function: &'static str,
    side: &'static str,
    span: Option<String>,
}

impl LayerDecl {
    fn new(name: &str, function: &'static str, side: &'static str, span: Option<String>) -> Self {
        Self {
            name: name.to_owned(),
            function,
            side,
            span,
        }
    }
}

struct IpcBoard<'a> {
    project: &'a Project,
    pads: Vec<PlacedPad>,
    bridges: Vec<layout::PlacedBridge>,
    labels: BTreeMap<(Id, crate::ids::PadId), String>,
    designators: BTreeMap<Id, String>,
    mask_expansion: f64,
    paste_reduction: f64,
}

impl<'a> IpcBoard<'a> {
    fn of(project: &'a Project) -> Self {
        let rules = project.rules.effective();
        Self {
            project,
            pads: layout::placed_pads(project),
            bridges: layout::placed_bridges(project),
            labels: layout::pad_labels(project),
            designators: project
                .instances
                .iter()
                .map(|i| (i.id, i.designator.clone()))
                .collect(),
            mask_expansion: rules.mask.expansion_nm.to_mm_f64(),
            paste_reduction: rules.paste.reduction_nm.to_mm_f64(),
        }
    }

    fn net_name(&self, net: Option<Id>) -> Option<String> {
        net.map(|id| self.project.net_name(id).to_owned())
    }

    fn designator(&self, id: Id) -> &str {
        self.designators.get(&id).map_or("", String::as_str)
    }
}

fn write_bom(xml: &mut String, project: &Project, identity: &Identity) -> Result<()> {
    xml.push_str("  <Bom name=\"BOM\">\n");
    let _ = writeln!(
        xml,
        "    <BomHeader assembly=\"{}\" revision=\"{}\" affecting=\"true\">",
        xml_escape(&identity.name),
        xml_escape(&identity.revision),
    );
    xml.push_str("      <StepRef name=\"pcb\"/>\n");
    xml.push_str("    </BomHeader>\n");

    let mut instances: Vec<&crate::model::ComponentInstance> = project
        .instances
        .iter()
        .filter(|i| crate::instances::on_bom(&project.library, i))
        .collect();
    instances.sort_by(|a, b| {
        crate::instances::designator_key(&a.designator)
            .cmp(&crate::instances::designator_key(&b.designator))
            .then_with(|| a.id.cmp(&b.id))
    });

    // Group by (mpn, manufacturer, value, package, populated) deterministically.
    #[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
    struct BomKey {
        mpn: String,
        manufacturer: String,
        value: String,
        package: String,
        populated: bool,
    }
    struct BomEntry {
        designator: String,
        package: String,
        layer: &'static str,
        populated: bool,
    }
    let mut grouped: BTreeMap<BomKey, Vec<BomEntry>> = BTreeMap::new();
    for inst in instances {
        let decision = completeness::assembly(project, inst);
        let value = assembly::instance_value(project, inst, &decision)?;
        let package = assembly::package_name(project, inst).unwrap_or_default();
        let mpn = decision.purchase.mpn.clone().unwrap_or_default();
        let manufacturer = decision.purchase.manufacturer.clone().unwrap_or_default();
        let populated = decision.populated();
        let layer = project
            .placement_of(inst.id)
            .map_or("TOP", |p| match p.layer {
                Layer::Top => "TOP",
                Layer::Bottom => "BOTTOM",
            });
        let key = BomKey {
            mpn,
            manufacturer,
            value,
            package: package.clone(),
            populated,
        };
        grouped.entry(key).or_default().push(BomEntry {
            designator: inst.designator.clone(),
            package,
            layer,
            populated,
        });
    }

    for (idx, (key, entries)) in grouped.into_iter().enumerate() {
        let oem_ref = if !key.mpn.is_empty() {
            key.mpn.clone()
        } else if !key.value.is_empty() {
            format!("{}_{}", key.value, key.package)
        } else {
            format!("ITEM_{}", idx + 1)
        };
        let qty = if key.populated { entries.len() } else { 0 };
        let desc = if key.value.is_empty() {
            key.package.clone()
        } else {
            format!("{} {}", key.value, key.package).trim().to_owned()
        };
        let _ = writeln!(
            xml,
            "    <BomItem OEMDesignNumberRef=\"{}\" quantity=\"{qty}\" category=\"ELECTRICAL\" description=\"{}\" internalPartNumber=\"{}\">",
            xml_escape(&oem_ref),
            xml_escape(&desc),
            xml_escape(&oem_ref),
        );
        for e in &entries {
            let _ = writeln!(
                xml,
                "      <RefDes name=\"{}\" packageRef=\"{}\" populate=\"{}\" layerRef=\"{}\"/>",
                xml_escape(&e.designator),
                xml_escape(&e.package),
                if e.populated { "true" } else { "false" },
                e.layer,
            );
        }
        xml.push_str("      <Characteristics category=\"ELECTRICAL\">\n");
        let _ = writeln!(
            xml,
            "        <Textual definitionSource=\"Sparksmith\" textualCharacteristicName=\"VALUE\" textualCharacteristicValue=\"{}\"/>",
            xml_escape(&key.value),
        );
        if !key.mpn.is_empty() {
            let _ = writeln!(
                xml,
                "        <Textual definitionSource=\"Sparksmith\" textualCharacteristicName=\"MPN\" textualCharacteristicValue=\"{}\"/>",
                xml_escape(&key.mpn),
            );
        }
        if !key.manufacturer.is_empty() {
            let _ = writeln!(
                xml,
                "        <Textual definitionSource=\"Sparksmith\" textualCharacteristicName=\"MANUFACTURER\" textualCharacteristicValue=\"{}\"/>",
                xml_escape(&key.manufacturer),
            );
        }
        if !key.package.is_empty() {
            let _ = writeln!(
                xml,
                "        <Textual definitionSource=\"Sparksmith\" textualCharacteristicName=\"PACKAGE\" textualCharacteristicValue=\"{}\"/>",
                xml_escape(&key.package),
            );
        }
        xml.push_str("      </Characteristics>\n");
        xml.push_str("    </BomItem>\n");
    }

    xml.push_str("  </Bom>\n");
    Ok(())
}

fn write_stackup(
    xml: &mut String,
    project: &Project,
    copper_layers: &[CopperLayer],
    has_top_silk: bool,
    has_bot_silk: bool,
) {
    let stackup = &project.stackup;
    let total = fmt_mm(stackup.thickness_mm());
    let _ = writeln!(
        xml,
        "      <Stackup name=\"PRIMARY_STACKUP\" overallThickness=\"{total}\" tolPlus=\"0.100000\" tolMinus=\"0.100000\" whereMeasured=\"METAL\">"
    );
    let _ = writeln!(
        xml,
        "        <StackupGroup name=\"BOARD\" thickness=\"{total}\" tolPlus=\"0.100000\" tolMinus=\"0.100000\">"
    );
    let mut seq = 1usize;
    if has_top_silk {
        let _ = writeln!(
            xml,
            "          <StackupLayer layerOrGroupRef=\"TOP_LEGEND\" thickness=\"0.010000\" tolPlus=\"0.005000\" tolMinus=\"0.005000\" sequence=\"{seq}\" material=\"SILKSCREEN\"/>"
        );
        seq += 1;
    }
    if stackup.mask_top {
        let _ = writeln!(
            xml,
            "          <StackupLayer layerOrGroupRef=\"TOP_MASK\" thickness=\"{}\" tolPlus=\"0.005000\" tolMinus=\"0.005000\" sequence=\"{seq}\" material=\"SOLDERMASK\"/>",
            fmt_mm(stackup.mask_nm.to_mm_f64()),
        );
        seq += 1;
    }
    for (idx, layer) in copper_layers.iter().enumerate() {
        let name = copper_layer_name(project, *layer);
        let um = stackup.copper.get(idx).map_or(35.0, |c| c.thickness_um());
        let weight = format!("{:.2}oz", um / 35.0);
        let _ = writeln!(
            xml,
            "          <StackupLayer layerOrGroupRef=\"{}\" thickness=\"{}\" tolPlus=\"0.005000\" tolMinus=\"0.005000\" sequence=\"{seq}\" material=\"COPPER\" copperWeight=\"{weight}\"/>",
            xml_escape(&name),
            fmt_mm(um / 1000.0),
        );
        seq += 1;
        if let Some(d) = stackup.dielectrics.get(idx) {
            let mat = match d.kind {
                DielectricKind::Core => "FR4_CORE",
                DielectricKind::Prepreg => "FR4_PREPREG",
                DielectricKind::FlexCore => "POLYIMIDE_CORE",
                DielectricKind::Coverlay => "COVERLAY",
                DielectricKind::Adhesive => "ADHESIVE",
                DielectricKind::Stiffener => "STIFFENER",
            };
            let _ = writeln!(
                xml,
                "          <StackupLayer layerOrGroupRef=\"DIELECTRIC_{}\" thickness=\"{}\" tolPlus=\"0.020000\" tolMinus=\"0.020000\" sequence=\"{seq}\" material=\"{mat}\"/>",
                idx + 1,
                fmt_mm(d.thickness_mm()),
            );
            seq += 1;
        }
    }
    if stackup.mask_bottom {
        let _ = writeln!(
            xml,
            "          <StackupLayer layerOrGroupRef=\"BOT_MASK\" thickness=\"{}\" tolPlus=\"0.005000\" tolMinus=\"0.005000\" sequence=\"{seq}\" material=\"SOLDERMASK\"/>",
            fmt_mm(stackup.mask_nm.to_mm_f64()),
        );
        seq += 1;
    }
    if has_bot_silk {
        let _ = writeln!(
            xml,
            "          <StackupLayer layerOrGroupRef=\"BOT_LEGEND\" thickness=\"0.010000\" tolPlus=\"0.005000\" tolMinus=\"0.005000\" sequence=\"{seq}\" material=\"SILKSCREEN\"/>"
        );
    }
    xml.push_str("        </StackupGroup>\n");
    xml.push_str("      </Stackup>\n");
}

fn write_profile(xml: &mut String, project: &Project) -> Result<()> {
    let board = project.board();
    xml.push_str("        <Profile>\n");
    let (start, segs) = artwork::outline_path(&board.outer, &Transform2::default());
    write_ipc_contour(xml, "          ", "Polygon", start, &segs);
    for cutout in &board.cutouts {
        if matches!(cutout.kind, CutoutKind::Slot { plated: true }) {
            super::representable(project)?;
            continue;
        }
        let (start, segs) = artwork::outline_path(&cutout.outline, &Transform2::default());
        write_ipc_contour(xml, "          ", "Cutout", start, &segs);
    }
    xml.push_str("        </Profile>\n");
    Ok(())
}

fn write_logical_nets(xml: &mut String, project: &Project, board: &IpcBoard<'_>) {
    let mut pins_by_net: BTreeMap<String, BTreeSet<(String, String)>> = BTreeMap::new();
    for net in &project.nets {
        pins_by_net.entry(net.name.clone()).or_default();
    }
    for pad in &board.pads {
        let Some(net_id) = pad.net else {
            continue;
        };
        let net_name = project.net_name(net_id).to_owned();
        let des = board.designator(pad.instance);
        let pin = board
            .labels
            .get(&(pad.instance, pad.pad.id))
            .cloned()
            .unwrap_or_else(|| "1".to_owned());
        if !des.is_empty() {
            pins_by_net
                .entry(net_name)
                .or_default()
                .insert((des.to_owned(), pin));
        }
    }
    for (net_name, pins) in pins_by_net {
        if pins.is_empty() {
            let _ = writeln!(
                xml,
                "        <LogicalNet name=\"{}\"/>",
                xml_escape(&net_name)
            );
        } else {
            let _ = writeln!(
                xml,
                "        <LogicalNet name=\"{}\">",
                xml_escape(&net_name)
            );
            for (comp, pin) in pins {
                let _ = writeln!(
                    xml,
                    "          <PinRef componentRef=\"{}\" pin=\"{}\"/>",
                    xml_escape(&comp),
                    xml_escape(&pin),
                );
            }
            xml.push_str("        </LogicalNet>\n");
        }
    }
}

fn write_packages(xml: &mut String, board: &IpcBoard<'_>, rows: &[assembly::PlacementRow]) {
    let mut pkg_pins: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    for row in rows {
        let entry = pkg_pins.entry(row.package.clone()).or_default();
        for pad in board.pads.iter().filter(|p| p.instance == row.instance) {
            if let Some(lbl) = board.labels.get(&(pad.instance, pad.pad.id)) {
                entry.insert(lbl.clone());
            }
        }
    }
    for (pkg, pins) in pkg_pins {
        let _ = writeln!(
            xml,
            "        <Package name=\"{}\" type=\"SURFACE_MOUNT\">",
            xml_escape(&pkg)
        );
        for pin in pins {
            let _ = writeln!(
                xml,
                "          <Pin number=\"{}\" x=\"0.000000\" y=\"0.000000\"/>",
                xml_escape(&pin)
            );
        }
        xml.push_str("        </Package>\n");
    }
}

fn write_components(
    xml: &mut String,
    project: &Project,
    board: &IpcBoard<'_>,
    rows: &[assembly::PlacementRow],
) {
    for row in rows {
        let layer_ref = match row.side {
            Layer::Top => "TOP",
            Layer::Bottom => "BOTTOM",
        };
        let mirror = row.side == Layer::Bottom;
        let has_tht = board
            .pads
            .iter()
            .filter(|p| p.instance == row.instance)
            .any(|p| p.pad.kind == PadKind::PlatedThrough);
        let mount_type = if has_tht { "THMT" } else { "SMT" };
        let mpn = project
            .instance(row.instance)
            .and_then(|inst| completeness::assembly(project, inst).purchase.mpn)
            .unwrap_or_else(|| row.package.clone());
        let _ = writeln!(
            xml,
            "        <Component refDes=\"{}\" packageRef=\"{}\" part=\"{}\" layerRef=\"{layer_ref}\" mountType=\"{mount_type}\" standOff=\"0.000000\">",
            xml_escape(&row.designator),
            xml_escape(&row.package),
            xml_escape(&mpn),
        );
        let _ = writeln!(
            xml,
            "          <Xform rotation=\"{:.3}\" mirror=\"{}\"/>",
            row.rotation_deg,
            if mirror { "true" } else { "false" }
        );
        let _ = writeln!(
            xml,
            "          <Location x=\"{}\" y=\"{}\"/>",
            fmt_mm(row.x),
            fmt_mm(row.y),
        );
        xml.push_str("        </Component>\n");
    }
}

fn write_copper_layer(
    xml: &mut String,
    board: &IpcBoard<'_>,
    layer: CopperLayer,
    layer_name: &str,
) {
    let project = board.project;
    let _ = writeln!(
        xml,
        "        <LayerFeature layerRef=\"{}\">",
        xml_escape(layer_name)
    );

    // 1. Copper pours (filled regions) grouped by net
    let mut by_net: BTreeMap<Option<Id>, Vec<&[FilledRegion]>> = BTreeMap::new();
    for fill in project.fills.iter().filter(|f| f.layer == layer) {
        if let Some(copper) = &fill.computed
            && !copper.regions.is_empty()
        {
            by_net.entry(fill.net).or_default().push(&copper.regions);
        }
    }
    for (net, pours) in by_net {
        let regions = match pours.as_slice() {
            pours if pours.iter().any(|p| !layout::fill::sound(p)) => {
                Cow::Owned(layout::fill::united(pours.iter().flat_map(|p| p.iter())))
            }
            [only] => Cow::Borrowed(*only),
            many => Cow::Owned(layout::fill::copper_union(
                many.iter().flat_map(|pour| pour.iter()),
                &[],
            )),
        };
        let net_name = board.net_name(net);
        open_set(xml, net_name.as_deref());
        for region in regions.iter() {
            xml.push_str("            <Surface>\n");
            write_polygon_ring(xml, "              ", "Polygon", &region.outer_mm());
            for hole in region.holes_mm() {
                write_polygon_ring(xml, "              ", "Cutout", &hole);
            }
            xml.push_str("            </Surface>\n");
        }
        xml.push_str("          </Set>\n");
    }

    // 2. Etched bridges
    let bridges: Vec<_> = board.bridges.iter().filter(|b| b.layer == layer).collect();
    if !bridges.is_empty() {
        open_set(xml, None);
        for bridge in bridges {
            let (start, segs) = artwork::outline_path(&bridge.outline, &Transform2::IDENTITY);
            xml.push_str("            <Surface>\n");
            write_ipc_contour(xml, "              ", "Polygon", start, &segs);
            xml.push_str("            </Surface>\n");
        }
        xml.push_str("          </Set>\n");
    }

    // 3. Tracks grouped by net
    let mut tracks_by_net: BTreeMap<String, Vec<&crate::model::Track>> = BTreeMap::new();
    for track in project.tracks.iter().filter(|t| t.layer == layer) {
        let net_name = project.net_name(track.net).to_owned();
        tracks_by_net.entry(net_name).or_default().push(track);
    }
    for (net_name, tracks) in tracks_by_net {
        open_set(xml, Some(&net_name));
        xml.push_str("            <Features>\n");
        for track in tracks {
            let start = track.start_mm();
            let end = track.end_mm();
            let _ = writeln!(
                xml,
                "              <Line startX=\"{}\" startY=\"{}\" endX=\"{}\" endY=\"{}\">",
                fmt_mm(start[0]),
                fmt_mm(start[1]),
                fmt_mm(end[0]),
                fmt_mm(end[1]),
            );
            let _ = writeln!(
                xml,
                "                <LineDesc lineEnd=\"ROUND\" lineWidth=\"{}\"/>",
                fmt_mm(track.width_mm()),
            );
            xml.push_str("              </Line>\n");
        }
        xml.push_str("            </Features>\n");
        xml.push_str("          </Set>\n");
    }

    // 4. Vias grouped by net
    let stack = project.stackup.layers();
    let mut vias_by_net: BTreeMap<String, Vec<&crate::model::Via>> = BTreeMap::new();
    for via in project.vias.iter().filter(|v| v.on(layer, &stack)) {
        let net_name = project.net_name(via.net).to_owned();
        vias_by_net.entry(net_name).or_default().push(via);
    }
    for (net_name, vias) in vias_by_net {
        open_set(xml, Some(&net_name));
        for via in vias {
            let pos = via.position_mm();
            xml.push_str("            <Pad padstackDefRef=\"VIA\" padUsage=\"VIA\">\n");
            let _ = writeln!(
                xml,
                "              <Location x=\"{}\" y=\"{}\"/>",
                fmt_mm(pos[0]),
                fmt_mm(pos[1]),
            );
            let _ = writeln!(
                xml,
                "              <Circle diameter=\"{}\"/>",
                fmt_mm(via.diameter_mm()),
            );
            xml.push_str("            </Pad>\n");
        }
        xml.push_str("          </Set>\n");
    }

    // 5. Mounting hole washers & component pads
    let lands = layout::physical::lands_of(project, &board.pads);
    let washers: Vec<(Point, f64)> = lands
        .iter()
        .filter(|l| l.on(layer))
        .filter_map(|l| match (l.owner, &l.outline) {
            (LandOwner::Washer { .. }, Shape::Circle { center, radius }) => {
                Some((*center, 2.0 * radius))
            }
            _ => None,
        })
        .collect();
    if !washers.is_empty() {
        open_set(xml, None);
        for (center, dia) in washers {
            xml.push_str("            <Pad padstackDefRef=\"WASHER\" padUsage=\"TOEPRINT\">\n");
            let _ = writeln!(
                xml,
                "              <Location x=\"{}\" y=\"{}\"/>",
                fmt_mm(center[0]),
                fmt_mm(center[1]),
            );
            let _ = writeln!(xml, "              <Circle diameter=\"{}\"/>", fmt_mm(dia));
            xml.push_str("            </Pad>\n");
        }
        xml.push_str("          </Set>\n");
    }

    let placed: BTreeMap<(Id, crate::ids::PadId), &PlacedPad> = board
        .pads
        .iter()
        .map(|p| ((p.instance, p.pad.id), p))
        .collect();
    let mut pads_by_net: BTreeMap<Option<String>, Vec<&PlacedPad>> = BTreeMap::new();
    for copper in lands.iter().filter(|l| l.on(layer)) {
        let LandOwner::Pad { instance, pad } = copper.owner else {
            continue;
        };
        if let Some(p) = placed.get(&(instance, pad)) {
            pads_by_net
                .entry(board.net_name(p.net))
                .or_default()
                .push(p);
        }
    }
    for (net_name, pads) in pads_by_net {
        open_set(xml, net_name.as_deref());
        for pad in pads {
            let Some(shape) = pad.pad.shape.grown(0.0, CHECK_CHORD_MM) else {
                continue;
            };
            let exact = match &pad.pad.shape {
                PadShape::Custom { outline } => Some(outline),
                _ => None,
            };
            let usage = if matches!(pad.pad.kind, PadKind::Smd | PadKind::ExposedThermal) {
                "TOEPRINT"
            } else {
                "NONE"
            };
            write_ipc_pad(xml, &shape, exact, &pad.pad_transform(), usage);
        }
        xml.push_str("          </Set>\n");
    }

    xml.push_str("        </LayerFeature>\n");
}

fn write_mask_layer(xml: &mut String, board: &IpcBoard<'_>, side: Layer, layer_name: &str) {
    let project = board.project;
    let e = board.mask_expansion;
    let _ = writeln!(
        xml,
        "        <LayerFeature layerRef=\"{}\">",
        xml_escape(layer_name)
    );
    open_set(xml, None);
    let stack = project.stackup.layers();
    for via in project
        .vias
        .iter()
        .filter(|v| !v.is_tented_on(side) && v.on(CopperLayer::from(side), &stack))
    {
        let pos = via.position_mm();
        xml.push_str("            <Pad padstackDefRef=\"MASK_VIA\">\n");
        let _ = writeln!(
            xml,
            "              <Location x=\"{}\" y=\"{}\"/>",
            fmt_mm(pos[0]),
            fmt_mm(pos[1]),
        );
        let _ = writeln!(
            xml,
            "              <Circle diameter=\"{}\"/>",
            fmt_mm(via.mask_opening(e)),
        );
        xml.push_str("            </Pad>\n");
    }
    for hole in &project.board().holes {
        let size = if hole.plated {
            hole.pad_diameter_mm().unwrap_or_else(|| hole.drill_mm())
        } else {
            hole.drill_mm()
        };
        let at = hole.at_mm();
        xml.push_str("            <Pad padstackDefRef=\"MASK_HOLE\">\n");
        let _ = writeln!(
            xml,
            "              <Location x=\"{}\" y=\"{}\"/>",
            fmt_mm(at[0]),
            fmt_mm(at[1]),
        );
        let _ = writeln!(
            xml,
            "              <Circle diameter=\"{}\"/>",
            fmt_mm(size + 2.0 * e),
        );
        xml.push_str("            </Pad>\n");
    }
    for pad in &board.pads {
        let on = match pad.pad.kind {
            PadKind::PlatedThrough | PadKind::NonPlatedHole => true,
            _ => pad.layer == side,
        };
        if !on {
            continue;
        }
        let exact = match (&pad.pad.shape, pad.mask_expansion(e)) {
            (PadShape::Custom { outline }, Some(0.0)) => Some(outline),
            _ => None,
        };
        for piece in pad.mask_pieces(e, CHECK_CHORD_MM) {
            write_ipc_opening(xml, &piece, exact, &pad.pad_transform());
        }
    }
    xml.push_str("          </Set>\n");
    xml.push_str("        </LayerFeature>\n");
}

fn paste_pieces(board: &IpcBoard<'_>, pad: &PlacedPad) -> Vec<OffsetPiece> {
    let shrink = |by: f64| pad.pad.shape.offset_pieces(-by, CHECK_CHORD_MM);
    match &pad.pad.paste {
        PasteRule::Inherit => match pad.pad.kind {
            PadKind::Smd | PadKind::ExposedThermal | PadKind::Mechanical
                if pad.pad.hole.is_none() =>
            {
                shrink(board.paste_reduction)
            }
            _ => Vec::new(),
        },
        PasteRule::None => Vec::new(),
        PasteRule::Reduction(r) => shrink(r.to_mm_f64()),
        PasteRule::Windows(windows) => windows
            .iter()
            .map(|win| OffsetPiece {
                outer: win.shape.to_mm(),
                holes: Vec::new(),
            })
            .collect(),
    }
}

fn has_paste_content(board: &IpcBoard<'_>, side: Layer) -> bool {
    board.pads.iter().any(|p| {
        p.layer == side
            && crate::instances::ties::prints_paste(board.project, p.instance, p.terminal)
            && !paste_pieces(board, p).is_empty()
    })
}

fn write_paste_layer(xml: &mut String, board: &IpcBoard<'_>, side: Layer, layer_name: &str) {
    let _ = writeln!(
        xml,
        "        <LayerFeature layerRef=\"{}\">",
        xml_escape(layer_name)
    );
    open_set(xml, None);
    for pad in board.pads.iter().filter(|p| {
        p.layer == side
            && crate::instances::ties::prints_paste(board.project, p.instance, p.terminal)
    }) {
        let t = pad.pad_transform();
        for piece in paste_pieces(board, pad) {
            let exact = match (&pad.pad.shape, &pad.pad.paste) {
                (PadShape::Custom { outline }, PasteRule::Reduction(r)) if r.get() == 0 => {
                    Some(outline)
                }
                (PadShape::Custom { outline }, PasteRule::Inherit)
                    if board.paste_reduction == 0.0 =>
                {
                    Some(outline)
                }
                _ => None,
            };
            write_ipc_opening(xml, &piece, exact, &t);
        }
    }
    xml.push_str("          </Set>\n");
    xml.push_str("        </LayerFeature>\n");
}

fn has_silk_content(board: &IpcBoard<'_>, side: Layer) -> bool {
    let silk = board.project.rules.effective().silkscreen;
    layout::placed_graphics(board.project)
        .into_iter()
        .filter(|g| g.layer == BoardDrawing::Silkscreen(side))
        .any(|g| match &g.item {
            PlacedItem::Shape {
                shape,
                width,
                filled,
            } => (*filled || *width > 0.0) && !artwork::shape_paths(shape).is_empty(),
            PlacedItem::Text(text) => !layout::legend::text_strokes(text, &silk).strokes.is_empty(),
        })
}

fn write_silkscreen_layer(xml: &mut String, board: &IpcBoard<'_>, side: Layer, layer_name: &str) {
    let silk = board.project.rules.effective().silkscreen;
    let _ = writeln!(
        xml,
        "        <LayerFeature layerRef=\"{}\">",
        xml_escape(layer_name)
    );
    open_set(xml, None);
    xml.push_str("            <Features>\n");
    for graphic in layout::placed_graphics(board.project) {
        if graphic.layer != BoardDrawing::Silkscreen(side) {
            continue;
        }
        match &graphic.item {
            PlacedItem::Shape {
                shape,
                width,
                filled,
            } => {
                for (start, segs, closed) in artwork::shape_paths(shape) {
                    if *filled && closed {
                        write_ipc_contour(xml, "              ", "Polygon", start, &segs);
                    }
                    if *width > 0.0 {
                        write_ipc_stroke(xml, *width, start, &segs);
                    }
                }
            }
            PlacedItem::Text(text) => {
                let strokes = layout::legend::text_strokes(text, &silk);
                for stroke in &strokes.strokes {
                    let Some((first, rest)) = stroke.split_first() else {
                        continue;
                    };
                    if rest.is_empty() {
                        let _ = writeln!(
                            xml,
                            "              <Line startX=\"{}\" startY=\"{}\" endX=\"{}\" endY=\"{}\">",
                            fmt_mm(first[0]),
                            fmt_mm(first[1]),
                            fmt_mm(first[0]),
                            fmt_mm(first[1]),
                        );
                        let _ = writeln!(
                            xml,
                            "                <LineDesc lineEnd=\"ROUND\" lineWidth=\"{}\"/>",
                            fmt_mm(strokes.width),
                        );
                        xml.push_str("              </Line>\n");
                    } else {
                        let mut cur = *first;
                        for p in rest {
                            let _ = writeln!(
                                xml,
                                "              <Line startX=\"{}\" startY=\"{}\" endX=\"{}\" endY=\"{}\">",
                                fmt_mm(cur[0]),
                                fmt_mm(cur[1]),
                                fmt_mm(p[0]),
                                fmt_mm(p[1]),
                            );
                            let _ = writeln!(
                                xml,
                                "                <LineDesc lineEnd=\"ROUND\" lineWidth=\"{}\"/>",
                                fmt_mm(strokes.width),
                            );
                            xml.push_str("              </Line>\n");
                            cur = *p;
                        }
                    }
                }
            }
        }
    }
    xml.push_str("            </Features>\n");
    xml.push_str("          </Set>\n");
    xml.push_str("        </LayerFeature>\n");
}

fn write_drill_layer(
    xml: &mut String,
    project: &Project,
    holes: &[DrillHole],
    plated: bool,
    layer_name: &str,
) {
    let drill_files = project.rules.profile.as_ref().map(|p| &p.drill_files);
    let file_size = |d: f64| drill_files.map_or(d, |f| f.file_size(d, plated));
    let plating_status = if plated { "PLATED" } else { "NONPLATED" };
    let _ = writeln!(
        xml,
        "        <LayerFeature layerRef=\"{}\">",
        xml_escape(layer_name)
    );
    open_set(xml, None);
    let mut hole_idx = 0usize;
    let mut slot_idx = 0usize;
    for hole in holes.iter().filter(|h| h.plated == plated) {
        let dia = file_size(hole.feature.diameter());
        let htype = match hole.function {
            HoleFunction::Via => "VIA",
            HoleFunction::ComponentPin => "COMPONENT",
            HoleFunction::Mechanical => "MECHANICAL",
        };
        match hole.feature {
            HoleFeature::Round { at, .. } => {
                hole_idx += 1;
                let _ = writeln!(
                    xml,
                    "            <Hole name=\"H{hole_idx}\" type=\"{htype}\" diameter=\"{}\" x=\"{}\" y=\"{}\" platingStatus=\"{plating_status}\" plusTol=\"0.050000\" minusTol=\"0.050000\"/>",
                    fmt_mm(dia),
                    fmt_mm(at[0]),
                    fmt_mm(at[1]),
                );
            }
            HoleFeature::Slot { from, to, .. } => {
                slot_idx += 1;
                let _ = writeln!(
                    xml,
                    "            <SlotCavity name=\"S{slot_idx}\" diameter=\"{}\" startX=\"{}\" startY=\"{}\" endX=\"{}\" endY=\"{}\" platingStatus=\"{plating_status}\"/>",
                    fmt_mm(dia),
                    fmt_mm(from[0]),
                    fmt_mm(from[1]),
                    fmt_mm(to[0]),
                    fmt_mm(to[1]),
                );
            }
            HoleFeature::Rect {
                at,
                size,
                rotation_deg,
            } => {
                let corners = HoleFeature::rect_corners(at, size, rotation_deg);
                xml.push_str("            <Features>\n");
                xml.push_str("              <Contour>\n");
                write_polygon_ring(xml, "                ", "Polygon", &corners);
                xml.push_str("              </Contour>\n");
                xml.push_str("            </Features>\n");
            }
        }
    }
    xml.push_str("          </Set>\n");
    xml.push_str("        </LayerFeature>\n");
}

// ---------------------------------------------------------------------------
// Primitive geometry helpers
// ---------------------------------------------------------------------------

fn open_set(xml: &mut String, net: Option<&str>) {
    match net {
        Some(n) if !n.is_empty() => {
            let _ = writeln!(
                xml,
                "          <Set net=\"{}\" polarity=\"POSITIVE\">",
                xml_escape(n)
            );
        }
        _ => {
            xml.push_str("          <Set polarity=\"POSITIVE\">\n");
        }
    }
}

fn write_ipc_opening(
    xml: &mut String,
    piece: &OffsetPiece,
    exact: Option<&Outline>,
    t: &Transform2,
) {
    if piece.holes.is_empty() {
        write_ipc_pad(xml, &piece.outer, exact, t, "NONE");
        return;
    }
    let outer = piece.outer.transformed(t).flatten(CHECK_CHORD_MM);
    xml.push_str("            <Surface>\n");
    write_polygon_ring(xml, "              ", "Polygon", &outer);
    for hole in &piece.holes {
        let pts: Vec<Point> = hole.iter().map(|p| t.apply(*p)).collect();
        write_polygon_ring(xml, "              ", "Cutout", &pts);
    }
    xml.push_str("            </Surface>\n");
}

fn write_ipc_pad(
    xml: &mut String,
    shape: &Shape,
    exact: Option<&Outline>,
    t: &Transform2,
    usage: &str,
) {
    if let Some(outline) = exact {
        let (start, segs) = artwork::outline_path(outline, t);
        let _ = writeln!(
            xml,
            "            <Pad padstackDefRef=\"CUSTOM\" padUsage=\"{usage}\">"
        );
        let _ = writeln!(
            xml,
            "              <Location x=\"{}\" y=\"{}\"/>",
            fmt_mm(t.translate[0]),
            fmt_mm(t.translate[1]),
        );
        xml.push_str("              <Contour>\n");
        write_ipc_contour(xml, "                ", "Polygon", start, &segs);
        xml.push_str("              </Contour>\n");
        xml.push_str("            </Pad>\n");
        return;
    }
    if let Shape::Circle { center, radius } = shape {
        let at = t.apply(*center);
        let _ = writeln!(
            xml,
            "            <Pad padstackDefRef=\"ROUND\" padUsage=\"{usage}\">"
        );
        let _ = writeln!(
            xml,
            "              <Location x=\"{}\" y=\"{}\"/>",
            fmt_mm(at[0]),
            fmt_mm(at[1]),
        );
        let _ = writeln!(
            xml,
            "              <Circle diameter=\"{}\"/>",
            fmt_mm(2.0 * radius),
        );
        xml.push_str("            </Pad>\n");
        return;
    }
    if let Shape::Polygon { points, radii } = shape
        && let Some([bw, bh]) = centered_box_size(points)
    {
        let rot = t.rotation_deg.rem_euclid(360.0);
        let mut corners = [0.0; 4];
        for (c, v) in corners.iter_mut().zip(radii) {
            *c = *v;
        }
        let max_r = corners.iter().copied().fold(0.0, f64::max);
        let tol = 1e-9;
        let half_short = bw.min(bh) * 0.5;
        if max_r <= tol {
            let _ = writeln!(
                xml,
                "            <Pad padstackDefRef=\"RECT\" padUsage=\"{usage}\">"
            );
            let _ = writeln!(xml, "              <Xform rotation=\"{rot:.3}\"/>");
            let _ = writeln!(
                xml,
                "              <Location x=\"{}\" y=\"{}\"/>",
                fmt_mm(t.translate[0]),
                fmt_mm(t.translate[1]),
            );
            let _ = writeln!(
                xml,
                "              <RectCenter width=\"{}\" height=\"{}\"/>",
                fmt_mm(bw),
                fmt_mm(bh),
            );
            xml.push_str("            </Pad>\n");
            return;
        }
        if corners.iter().all(|v| (*v - half_short).abs() <= tol) {
            let _ = writeln!(
                xml,
                "            <Pad padstackDefRef=\"OVAL\" padUsage=\"{usage}\">"
            );
            let _ = writeln!(xml, "              <Xform rotation=\"{rot:.3}\"/>");
            let _ = writeln!(
                xml,
                "              <Location x=\"{}\" y=\"{}\"/>",
                fmt_mm(t.translate[0]),
                fmt_mm(t.translate[1]),
            );
            let _ = writeln!(
                xml,
                "              <Oval width=\"{}\" height=\"{}\"/>",
                fmt_mm(bw),
                fmt_mm(bh),
            );
            xml.push_str("            </Pad>\n");
            return;
        }
    }
    for (start, segs, _) in artwork::shape_paths(&shape.transformed(t)) {
        let _ = writeln!(
            xml,
            "            <Pad padstackDefRef=\"POLY\" padUsage=\"{usage}\">"
        );
        let _ = writeln!(
            xml,
            "              <Location x=\"{}\" y=\"{}\"/>",
            fmt_mm(t.translate[0]),
            fmt_mm(t.translate[1]),
        );
        xml.push_str("              <Contour>\n");
        write_ipc_contour(xml, "                ", "Polygon", start, &segs);
        xml.push_str("              </Contour>\n");
        xml.push_str("            </Pad>\n");
    }
}

fn write_ipc_stroke(xml: &mut String, width: f64, start: Point, segs: &[Seg]) {
    let mut cur = start;
    for seg in segs {
        match *seg {
            Seg::Line(to) => {
                let _ = writeln!(
                    xml,
                    "              <Line startX=\"{}\" startY=\"{}\" endX=\"{}\" endY=\"{}\">",
                    fmt_mm(cur[0]),
                    fmt_mm(cur[1]),
                    fmt_mm(to[0]),
                    fmt_mm(to[1]),
                );
                let _ = writeln!(
                    xml,
                    "                <LineDesc lineEnd=\"ROUND\" lineWidth=\"{}\"/>",
                    fmt_mm(width),
                );
                xml.push_str("              </Line>\n");
                cur = to;
            }
            Seg::Arc {
                to,
                center,
                ccw,
                full: _,
            } => {
                let cw = if ccw { "false" } else { "true" };
                let _ = writeln!(
                    xml,
                    "              <Arc startX=\"{}\" startY=\"{}\" endX=\"{}\" endY=\"{}\" centerX=\"{}\" centerY=\"{}\" clockwise=\"{cw}\">",
                    fmt_mm(cur[0]),
                    fmt_mm(cur[1]),
                    fmt_mm(to[0]),
                    fmt_mm(to[1]),
                    fmt_mm(center[0]),
                    fmt_mm(center[1]),
                );
                let _ = writeln!(
                    xml,
                    "                <LineDesc lineEnd=\"ROUND\" lineWidth=\"{}\"/>",
                    fmt_mm(width),
                );
                xml.push_str("              </Arc>\n");
                cur = to;
            }
        }
    }
}

fn write_ipc_contour(xml: &mut String, indent: &str, tag: &str, start: Point, segs: &[Seg]) {
    let _ = writeln!(xml, "{indent}<{tag}>");
    let _ = writeln!(
        xml,
        "{indent}  <PolyBegin x=\"{}\" y=\"{}\"/>",
        fmt_mm(start[0]),
        fmt_mm(start[1]),
    );
    for seg in segs {
        match *seg {
            Seg::Line(to) => {
                let _ = writeln!(
                    xml,
                    "{indent}  <PolyStepSegment x=\"{}\" y=\"{}\"/>",
                    fmt_mm(to[0]),
                    fmt_mm(to[1]),
                );
            }
            Seg::Arc {
                to,
                center,
                ccw,
                full: _,
            } => {
                let cw = if ccw { "false" } else { "true" };
                let _ = writeln!(
                    xml,
                    "{indent}  <PolyStepCurve x=\"{}\" y=\"{}\" centerX=\"{}\" centerY=\"{}\" clockwise=\"{cw}\"/>",
                    fmt_mm(to[0]),
                    fmt_mm(to[1]),
                    fmt_mm(center[0]),
                    fmt_mm(center[1]),
                );
            }
        }
    }
    let _ = writeln!(xml, "{indent}</{tag}>");
}

fn write_polygon_ring(xml: &mut String, indent: &str, tag: &str, ring: &[Point]) {
    let Some((first, rest)) = ring.split_first() else {
        return;
    };
    if rest.len() < 2 {
        return;
    }
    let _ = writeln!(xml, "{indent}<{tag}>");
    let _ = writeln!(
        xml,
        "{indent}  <PolyBegin x=\"{}\" y=\"{}\"/>",
        fmt_mm(first[0]),
        fmt_mm(first[1]),
    );
    for p in rest {
        let _ = writeln!(
            xml,
            "{indent}  <PolyStepSegment x=\"{}\" y=\"{}\"/>",
            fmt_mm(p[0]),
            fmt_mm(p[1]),
        );
    }
    let _ = writeln!(
        xml,
        "{indent}  <PolyStepSegment x=\"{}\" y=\"{}\"/>",
        fmt_mm(first[0]),
        fmt_mm(first[1]),
    );
    let _ = writeln!(xml, "{indent}</{tag}>");
}

fn centered_box_size(points: &[Point]) -> Option<Point> {
    let [a, b, c, d] = points else {
        return None;
    };
    let (x, y) = (c[0], c[1]);
    let close = |p: &Point, q: [f64; 2]| (p[0] - q[0]).abs() < 1e-9 && (p[1] - q[1]).abs() < 1e-9;
    (x > 0.0 && y > 0.0 && close(a, [-x, -y]) && close(b, [x, -y]) && close(d, [-x, y]))
        .then_some([2.0 * x, 2.0 * y])
}

fn fmt_mm(v: f64) -> String {
    let s = format!("{v:.6}");
    if s == "-0.000000" {
        "0.000000".into()
    } else {
        s
    }
}

/// Escape XML special characters for attribute values and text content.
pub fn xml_escape(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for ch in input.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            c if c.is_control() && !matches!(c, '\t' | '\n' | '\r') => {}
            c => out.push(c),
        }
    }
    out
}
