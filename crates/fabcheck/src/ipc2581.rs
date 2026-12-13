//! Independent IPC-2581 (Rev B/C) XML reader and structural verifier for
//! fabrication readback (`sparksmith_core::fabrication::readback::ipc2581`).
//!
//! Written independently from the public IPC-2581B/C specification with zero
//! external XML crate dependencies. Never panics on malformed or adversarial
//! input: every syntax, nesting, attribute, or numeric error returns `Err`.
use crate::drills::{DrillHit, Feature as DrillFeature};
use crate::outline::{Contour, Edge};
use crate::{Fallible, Point};
use std::collections::BTreeMap;

/// Maximum XML nesting depth accepted by the parser.
const MAX_DEPTH: usize = 64;
/// Maximum XML element nodes accepted in one document.
const MAX_NODES: usize = 2_000_000;

/// Parsed IPC-2581 document.
#[derive(Clone, Debug, PartialEq)]
pub struct Ipc2581Document {
    pub revision: String,
    pub content: IpcContent,
    pub history: IpcHistory,
    pub bom: Vec<IpcBomItem>,
    pub units: String,
    pub layers: Vec<IpcLayer>,
    pub stackup: Option<IpcStackup>,
    pub steps: BTreeMap<String, IpcStep>,
}

/// `<Content>` header summary.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct IpcContent {
    pub role_ref: String,
    pub function_mode: String,
    pub step_refs: Vec<String>,
    pub layer_refs: Vec<String>,
    pub bom_refs: Vec<String>,
}

/// `<HistoryRecord>` metadata.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct IpcHistory {
    pub origination: String,
    pub last_change: String,
    pub software: String,
    pub software_version: String,
    pub comment: String,
    pub file_revision: String,
}

/// One `<RefDes>` entry inside a `<BomItem>`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct IpcBomRefDes {
    pub name: String,
    pub package_ref: String,
    pub populate: bool,
    pub layer_ref: String,
}

/// One `<BomItem>` entry inside `<Bom>`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct IpcBomItem {
    pub oem_design_number: String,
    pub quantity: usize,
    pub description: String,
    pub value: String,
    pub mpn: String,
    pub manufacturer: String,
    pub package: String,
    pub ref_des: Vec<IpcBomRefDes>,
}

/// One `<Layer>` declaration inside `<CadData>`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct IpcLayer {
    pub name: String,
    pub layer_function: String,
    pub side: String,
    pub polarity: String,
    pub span: Option<String>,
}

/// One `<StackupLayer>` entry inside `<Stackup>`.
#[derive(Clone, Debug, PartialEq)]
pub struct IpcStackupLayer {
    pub layer_ref: String,
    pub thickness: f64,
    pub material: String,
    pub copper_weight: Option<String>,
    pub sequence: usize,
}

/// `<Stackup>` summary.
#[derive(Clone, Debug, PartialEq)]
pub struct IpcStackup {
    pub name: String,
    pub overall_thickness: f64,
    pub layers: Vec<IpcStackupLayer>,
}

/// One segment of an IPC-2581 `<Polygon>` or `<Cutout>`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum IpcPolyStep {
    Segment {
        to: Point,
    },
    Curve {
        to: Point,
        center: Point,
        clockwise: bool,
    },
}

/// One closed polygon/cutout contour.
#[derive(Clone, Debug, PartialEq)]
pub struct IpcContour {
    pub start: Point,
    pub steps: Vec<IpcPolyStep>,
}

/// One placed `<Component>` inside `<Step>`.
#[derive(Clone, Debug, PartialEq)]
pub struct IpcComponent {
    pub ref_des: String,
    pub package_ref: String,
    pub part: String,
    pub layer_ref: String,
    pub mount_type: String,
    pub x: f64,
    pub y: f64,
    pub rotation: f64,
    pub mirror: bool,
}

/// One `<Line>` feature inside `<LayerFeature>`.
#[derive(Clone, Debug, PartialEq)]
pub struct IpcLine {
    pub start: Point,
    pub end: Point,
    pub width: f64,
    pub net: Option<String>,
}

/// One `<Arc>` feature inside `<LayerFeature>`.
#[derive(Clone, Debug, PartialEq)]
pub struct IpcArc {
    pub start: Point,
    pub end: Point,
    pub center: Point,
    pub clockwise: bool,
    pub width: f64,
    pub net: Option<String>,
}

/// Primitive geometry of one `<Pad>`.
#[derive(Clone, Debug, PartialEq)]
pub enum IpcPadShape {
    Circle { diameter: f64 },
    Rect { width: f64, height: f64 },
    Oval { width: f64, height: f64 },
    Contour(IpcContour),
    Other(String),
}

/// One `<Pad>` feature inside `<LayerFeature>`.
#[derive(Clone, Debug, PartialEq)]
pub struct IpcPad {
    pub at: Point,
    pub rotation: f64,
    pub pad_usage: String,
    pub net: Option<String>,
    pub shape: IpcPadShape,
}

/// One `<Surface>` feature (outer contour + optional cutout holes).
#[derive(Clone, Debug, PartialEq)]
pub struct IpcSurface {
    pub outer: IpcContour,
    pub holes: Vec<IpcContour>,
    pub net: Option<String>,
}

/// One `<Hole>` drill feature.
#[derive(Clone, Debug, PartialEq)]
pub struct IpcHole {
    pub name: String,
    pub hole_type: String,
    pub diameter: f64,
    pub at: Point,
    pub plated: bool,
}

/// One `<SlotCavity>` drill slot feature.
#[derive(Clone, Debug, PartialEq)]
pub struct IpcSlot {
    pub name: String,
    pub diameter: f64,
    pub start: Point,
    pub end: Point,
    pub plated: bool,
}

/// All parsed features on a single `<LayerFeature>`.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct IpcLayerFeatures {
    pub lines: Vec<IpcLine>,
    pub arcs: Vec<IpcArc>,
    pub pads: Vec<IpcPad>,
    pub surfaces: Vec<IpcSurface>,
    pub holes: Vec<IpcHole>,
    pub slots: Vec<IpcSlot>,
}

impl IpcLayerFeatures {
    pub fn total_count(&self) -> usize {
        self.lines.len()
            + self.arcs.len()
            + self.pads.len()
            + self.surfaces.len()
            + self.holes.len()
            + self.slots.len()
    }
}

/// One `<Step>` inside `<CadData>`.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct IpcStep {
    pub name: String,
    pub profile_outer: Vec<IpcContour>,
    pub profile_cutouts: Vec<IpcContour>,
    pub logical_nets: BTreeMap<String, Vec<(String, String)>>,
    pub packages: BTreeMap<String, Vec<String>>,
    pub components: BTreeMap<String, IpcComponent>,
    pub layer_features: BTreeMap<String, IpcLayerFeatures>,
}

/// Parse and structurally validate an IPC-2581 XML string.
pub fn parse(xml: &str) -> Fallible<Ipc2581Document> {
    let root = parse_xml_document(xml)?;
    if root.name != "IPC-2581" {
        return Err(format!("expected <IPC-2581> root element, got <{}>", root.name).into());
    }
    let revision = root
        .attr("revision")
        .ok_or("missing revision attribute on <IPC-2581>")?
        .to_owned();
    if !matches!(revision.as_str(), "A" | "B" | "C") {
        return Err(format!("unsupported IPC-2581 revision '{revision}'").into());
    }

    let content = parse_content(
        root.child("Content")
            .ok_or("missing <Content> in <IPC-2581>")?,
    );
    let _logistic = root
        .child("LogisticHeader")
        .ok_or("missing <LogisticHeader> in <IPC-2581>")?;
    let history = parse_history(
        root.child("HistoryRecord")
            .ok_or("missing <HistoryRecord> in <IPC-2581>")?,
    );
    let bom = match root.child("Bom") {
        Some(bom_el) => parse_bom(bom_el)?,
        None => Vec::new(),
    };

    let ecad = root.child("Ecad").ok_or("missing <Ecad> in <IPC-2581>")?;
    let cad_header = ecad
        .child("CadHeader")
        .ok_or("missing <CadHeader> in <Ecad>")?;
    let units = cad_header
        .attr("units")
        .ok_or("missing units attribute on <CadHeader>")?
        .to_owned();
    let cad_data = ecad.child("CadData").ok_or("missing <CadData> in <Ecad>")?;

    let mut layers = Vec::new();
    for el in cad_data.children_named("Layer") {
        layers.push(IpcLayer {
            name: el.req_attr("name")?.to_owned(),
            layer_function: el.req_attr("layerFunction")?.to_owned(),
            side: el.attr("side").unwrap_or("").to_owned(),
            polarity: el.attr("polarity").unwrap_or("POSITIVE").to_owned(),
            span: el.attr("span").map(ToOwned::to_owned),
        });
    }

    let stackup = match cad_data.child("Stackup") {
        Some(el) => Some(parse_stackup(el)?),
        None => None,
    };

    let mut steps = BTreeMap::new();
    for el in cad_data.children_named("Step") {
        let step = parse_step(el)?;
        if steps.insert(step.name.clone(), step).is_some() {
            return Err("duplicate <Step> name in <CadData>".into());
        }
    }
    if steps.is_empty() {
        return Err("IPC-2581 <CadData> must contain at least one <Step>".into());
    }

    Ok(Ipc2581Document {
        revision,
        content,
        history,
        bom,
        units,
        layers,
        stackup,
        steps,
    })
}

/// Convert `<Profile>` contours (outer + cutouts) into [`Contour`]s for
/// `crate::outline::compare`.
pub fn profile_contours(step: &IpcStep) -> Vec<Contour> {
    let mut out = Vec::new();
    for c in step.profile_outer.iter().chain(&step.profile_cutouts) {
        if let Some(contour) = to_outline_contour(c) {
            out.push(contour);
        }
    }
    out
}

/// Convert `<Hole>` and `<SlotCavity>` drill records on a drill layer into
/// [`DrillHit`]s for `crate::drills::pair`.
pub fn drill_hits(features: &IpcLayerFeatures) -> Vec<DrillHit> {
    let mut hits = Vec::with_capacity(features.holes.len() + features.slots.len());
    for hole in &features.holes {
        hits.push(DrillHit {
            feature: DrillFeature::Round { at: hole.at },
            diameter: hole.diameter,
        });
    }
    for slot in &features.slots {
        hits.push(DrillHit {
            feature: DrillFeature::Slot {
                from: slot.start,
                to: slot.end,
            },
            diameter: slot.diameter,
        });
    }
    hits
}

fn to_outline_contour(c: &IpcContour) -> Option<Contour> {
    let mut edges = Vec::new();
    let mut cur = c.start;
    for step in &c.steps {
        match *step {
            IpcPolyStep::Segment { to } => {
                let d = ((to[0] - cur[0]).powi(2) + (to[1] - cur[1]).powi(2)).sqrt();
                if d > 1e-9 {
                    edges.push(Edge::Line { from: cur, to });
                }
                cur = to;
            }
            IpcPolyStep::Curve {
                to,
                center,
                clockwise,
            } => {
                let at = |p: Point| (p[1] - center[1]).atan2(p[0] - center[0]);
                let tau = std::f64::consts::TAU;
                let turn = if clockwise {
                    at(cur) - at(to)
                } else {
                    at(to) - at(cur)
                }
                .rem_euclid(tau);
                let dist = (to[0] - cur[0]).hypot(to[1] - cur[1]);
                let turn = if dist < 1e-9 { tau } else { turn };
                edges.push(Edge::Arc {
                    from: cur,
                    to,
                    center,
                    sweep: if clockwise { -turn } else { turn },
                });
                cur = to;
            }
        }
    }
    if edges.is_empty() {
        return None;
    }
    Some(Contour { edges })
}

// ---------------------------------------------------------------------------
// IPC-2581 section extractors
// ---------------------------------------------------------------------------

fn parse_content(el: &XmlElement) -> IpcContent {
    let role_ref = el.attr("roleRef").unwrap_or("").to_owned();
    let function_mode = el
        .child("FunctionMode")
        .and_then(|f| f.attr("mode"))
        .unwrap_or("")
        .to_owned();
    let step_refs = el
        .children_named("StepRef")
        .filter_map(|c| c.attr("name").map(ToOwned::to_owned))
        .collect();
    let layer_refs = el
        .children_named("LayerRef")
        .filter_map(|c| c.attr("name").map(ToOwned::to_owned))
        .collect();
    let bom_refs = el
        .children_named("BomRef")
        .filter_map(|c| c.attr("name").map(ToOwned::to_owned))
        .collect();
    IpcContent {
        role_ref,
        function_mode,
        step_refs,
        layer_refs,
        bom_refs,
    }
}

fn parse_history(el: &XmlElement) -> IpcHistory {
    let file_revision = el
        .child("FileRevision")
        .and_then(|f| f.attr("fileRevisionId"))
        .unwrap_or("")
        .to_owned();
    IpcHistory {
        origination: el.attr("origination").unwrap_or("").to_owned(),
        last_change: el.attr("lastChange").unwrap_or("").to_owned(),
        software: el.attr("software").unwrap_or("").to_owned(),
        software_version: el.attr("softwareVersion").unwrap_or("").to_owned(),
        comment: el.attr("comment").unwrap_or("").to_owned(),
        file_revision,
    }
}

fn parse_bom(el: &XmlElement) -> Fallible<Vec<IpcBomItem>> {
    let mut items = Vec::new();
    for item in el.children_named("BomItem") {
        let oem_design_number = item.attr("OEMDesignNumberRef").unwrap_or("").to_owned();
        let quantity = match item.attr("quantity") {
            Some(q) => q
                .parse::<usize>()
                .map_err(|_| format!("invalid BomItem quantity '{q}'"))?,
            None => 0,
        };
        let description = item.attr("description").unwrap_or("").to_owned();
        let mut ref_des = Vec::new();
        for rd in item.children_named("RefDes") {
            ref_des.push(IpcBomRefDes {
                name: rd.req_attr("name")?.to_owned(),
                package_ref: rd.attr("packageRef").unwrap_or("").to_owned(),
                populate: rd.attr("populate").unwrap_or("true") == "true",
                layer_ref: rd.attr("layerRef").unwrap_or("").to_owned(),
            });
        }
        let mut value = String::new();
        let mut mpn = String::new();
        let mut manufacturer = String::new();
        let mut package = String::new();
        for ch in item.children_named("Characteristics") {
            for t in ch.children_named("Textual") {
                let k = t.attr("textualCharacteristicName").unwrap_or("");
                let v = t.attr("textualCharacteristicValue").unwrap_or("");
                match k {
                    "VALUE" => value = v.to_owned(),
                    "MPN" => mpn = v.to_owned(),
                    "MANUFACTURER" => manufacturer = v.to_owned(),
                    "PACKAGE" => package = v.to_owned(),
                    _ => {}
                }
            }
        }
        items.push(IpcBomItem {
            oem_design_number,
            quantity,
            description,
            value,
            mpn,
            manufacturer,
            package,
            ref_des,
        });
    }
    Ok(items)
}

fn parse_stackup(el: &XmlElement) -> Fallible<IpcStackup> {
    let name = el.attr("name").unwrap_or("").to_owned();
    let overall_thickness = parse_f64_attr(el, "overallThickness")?;
    let mut layers = Vec::new();
    for group in el.children_named("StackupGroup") {
        for sl in group.children_named("StackupLayer") {
            layers.push(IpcStackupLayer {
                layer_ref: sl.req_attr("layerOrGroupRef")?.to_owned(),
                thickness: parse_f64_attr(sl, "thickness")?,
                material: sl.attr("material").unwrap_or("").to_owned(),
                copper_weight: sl.attr("copperWeight").map(ToOwned::to_owned),
                sequence: sl
                    .attr("sequence")
                    .and_then(|s| s.parse::<usize>().ok())
                    .unwrap_or(layers.len() + 1),
            });
        }
    }
    Ok(IpcStackup {
        name,
        overall_thickness,
        layers,
    })
}

fn parse_step(el: &XmlElement) -> Fallible<IpcStep> {
    let name = el.req_attr("name")?.to_owned();
    let mut step = IpcStep {
        name,
        ..Default::default()
    };

    if let Some(profile) = el.child("Profile") {
        for poly in profile.children_named("Polygon") {
            step.profile_outer.push(parse_contour(poly)?);
        }
        for cut in profile.children_named("Cutout") {
            step.profile_cutouts.push(parse_contour(cut)?);
        }
    }

    for net in el.children_named("LogicalNet") {
        let net_name = net.req_attr("name")?.to_owned();
        let entry = step.logical_nets.entry(net_name).or_default();
        for pin in net.children_named("PinRef") {
            let comp = pin.attr("componentRef").unwrap_or("").to_owned();
            let p = pin.attr("pin").unwrap_or("").to_owned();
            entry.push((comp, p));
        }
    }

    for pkg in el.children_named("Package") {
        let pkg_name = pkg.req_attr("name")?.to_owned();
        let pins: Vec<String> = pkg
            .children_named("Pin")
            .filter_map(|p| p.attr("number").map(ToOwned::to_owned))
            .collect();
        step.packages.insert(pkg_name, pins);
    }

    for comp in el.children_named("Component") {
        let ref_des = comp.req_attr("refDes")?.to_owned();
        let package_ref = comp.attr("packageRef").unwrap_or("").to_owned();
        let part = comp.attr("part").unwrap_or("").to_owned();
        let layer_ref = comp.attr("layerRef").unwrap_or("").to_owned();
        let mount_type = comp.attr("mountType").unwrap_or("").to_owned();
        let loc = comp
            .child("Location")
            .ok_or_else(|| format!("Component '{ref_des}' missing <Location>"))?;
        let x = parse_f64_attr(loc, "x")?;
        let y = parse_f64_attr(loc, "y")?;
        let (rotation, mirror) = match comp.child("Xform") {
            Some(xf) => (
                xf.attr("rotation")
                    .map(parse_f64_str)
                    .transpose()?
                    .unwrap_or(0.0),
                xf.attr("mirror").unwrap_or("false") == "true",
            ),
            None => (0.0, false),
        };
        step.components.insert(
            ref_des.clone(),
            IpcComponent {
                ref_des,
                package_ref,
                part,
                layer_ref,
                mount_type,
                x,
                y,
                rotation,
                mirror,
            },
        );
    }

    for lf in el.children_named("LayerFeature") {
        let layer_ref = lf.req_attr("layerRef")?.to_owned();
        let features = step.layer_features.entry(layer_ref).or_default();
        for set in lf.children_named("Set") {
            let net = set.attr("net").map(ToOwned::to_owned);
            parse_feature_set(set, net.as_deref(), features)?;
        }
    }

    Ok(step)
}

fn parse_feature_set(
    set: &XmlElement,
    net: Option<&str>,
    out: &mut IpcLayerFeatures,
) -> Fallible<()> {
    for child in &set.children {
        match child.name.as_str() {
            "Features" => {
                for feat in &child.children {
                    match feat.name.as_str() {
                        "Line" => {
                            let width = feat
                                .child("LineDesc")
                                .map(|ld| parse_f64_attr(ld, "lineWidth"))
                                .transpose()?
                                .unwrap_or(0.0);
                            out.lines.push(IpcLine {
                                start: [
                                    parse_f64_attr(feat, "startX")?,
                                    parse_f64_attr(feat, "startY")?,
                                ],
                                end: [parse_f64_attr(feat, "endX")?, parse_f64_attr(feat, "endY")?],
                                width,
                                net: net.map(ToOwned::to_owned),
                            });
                        }
                        "Arc" => {
                            let width = feat
                                .child("LineDesc")
                                .map(|ld| parse_f64_attr(ld, "lineWidth"))
                                .transpose()?
                                .unwrap_or(0.0);
                            out.arcs.push(IpcArc {
                                start: [
                                    parse_f64_attr(feat, "startX")?,
                                    parse_f64_attr(feat, "startY")?,
                                ],
                                end: [parse_f64_attr(feat, "endX")?, parse_f64_attr(feat, "endY")?],
                                center: [
                                    parse_f64_attr(feat, "centerX")?,
                                    parse_f64_attr(feat, "centerY")?,
                                ],
                                clockwise: feat.attr("clockwise").unwrap_or("false") == "true",
                                width,
                                net: net.map(ToOwned::to_owned),
                            });
                        }
                        "Polygon" => {
                            let outer = parse_contour(feat)?;
                            out.surfaces.push(IpcSurface {
                                outer,
                                holes: Vec::new(),
                                net: net.map(ToOwned::to_owned),
                            });
                        }
                        "Contour" => {
                            let outer = feat
                                .child("Polygon")
                                .map(parse_contour)
                                .transpose()?
                                .ok_or("<Contour> missing <Polygon>")?;
                            let mut holes = Vec::new();
                            for h in feat.children_named("Cutout") {
                                holes.push(parse_contour(h)?);
                            }
                            out.surfaces.push(IpcSurface {
                                outer,
                                holes,
                                net: net.map(ToOwned::to_owned),
                            });
                        }
                        _ => {}
                    }
                }
            }
            "Pad" => {
                let loc = child.child("Location").ok_or("<Pad> missing <Location>")?;
                let at = [parse_f64_attr(loc, "x")?, parse_f64_attr(loc, "y")?];
                let rotation = child
                    .child("Xform")
                    .and_then(|xf| xf.attr("rotation"))
                    .map(parse_f64_str)
                    .transpose()?
                    .unwrap_or(0.0);
                let pad_usage = child
                    .attr("padstackDefRef")
                    .or_else(|| child.attr("padUsage"))
                    .unwrap_or("")
                    .to_owned();
                let shape = if let Some(c) = child.child("Circle") {
                    IpcPadShape::Circle {
                        diameter: parse_f64_attr(c, "diameter")?,
                    }
                } else if let Some(r) = child.child("RectCenter") {
                    IpcPadShape::Rect {
                        width: parse_f64_attr(r, "width")?,
                        height: parse_f64_attr(r, "height")?,
                    }
                } else if let Some(o) = child.child("Oval") {
                    IpcPadShape::Oval {
                        width: parse_f64_attr(o, "width")?,
                        height: parse_f64_attr(o, "height")?,
                    }
                } else if let Some(c) = child.child("Contour") {
                    let poly = c
                        .child("Polygon")
                        .ok_or("<Pad><Contour> missing <Polygon>")?;
                    IpcPadShape::Contour(parse_contour(poly)?)
                } else if let Some(p) = child.child("Polygon") {
                    IpcPadShape::Contour(parse_contour(p)?)
                } else {
                    IpcPadShape::Other(pad_usage.clone())
                };
                out.pads.push(IpcPad {
                    at,
                    rotation,
                    pad_usage,
                    net: net.map(ToOwned::to_owned),
                    shape,
                });
            }
            "Surface" => {
                let outer = child
                    .child("Polygon")
                    .map(parse_contour)
                    .transpose()?
                    .ok_or("<Surface> missing <Polygon>")?;
                let mut holes = Vec::new();
                for h in child.children_named("Cutout") {
                    holes.push(parse_contour(h)?);
                }
                out.surfaces.push(IpcSurface {
                    outer,
                    holes,
                    net: net.map(ToOwned::to_owned),
                });
            }
            "Hole" => {
                out.holes.push(IpcHole {
                    name: child.attr("name").unwrap_or("").to_owned(),
                    hole_type: child.attr("type").unwrap_or("").to_owned(),
                    diameter: parse_f64_attr(child, "diameter")?,
                    at: [parse_f64_attr(child, "x")?, parse_f64_attr(child, "y")?],
                    plated: child.attr("platingStatus").unwrap_or("PLATED") == "PLATED",
                });
            }
            "SlotCavity" => {
                out.slots.push(IpcSlot {
                    name: child.attr("name").unwrap_or("").to_owned(),
                    diameter: parse_f64_attr(child, "diameter")?,
                    start: [
                        parse_f64_attr(child, "startX")?,
                        parse_f64_attr(child, "startY")?,
                    ],
                    end: [
                        parse_f64_attr(child, "endX")?,
                        parse_f64_attr(child, "endY")?,
                    ],
                    plated: child.attr("platingStatus").unwrap_or("PLATED") == "PLATED",
                });
            }
            _ => {}
        }
    }
    Ok(())
}

fn parse_contour(el: &XmlElement) -> Fallible<IpcContour> {
    let begin = el
        .child("PolyBegin")
        .ok_or("polygon contour missing <PolyBegin>")?;
    let start = [parse_f64_attr(begin, "x")?, parse_f64_attr(begin, "y")?];
    let mut steps = Vec::new();
    for ch in &el.children {
        match ch.name.as_str() {
            "PolyBegin" => {}
            "PolyStepSegment" => {
                steps.push(IpcPolyStep::Segment {
                    to: [parse_f64_attr(ch, "x")?, parse_f64_attr(ch, "y")?],
                });
            }
            "PolyStepCurve" => {
                steps.push(IpcPolyStep::Curve {
                    to: [parse_f64_attr(ch, "x")?, parse_f64_attr(ch, "y")?],
                    center: [
                        parse_f64_attr(ch, "centerX")?,
                        parse_f64_attr(ch, "centerY")?,
                    ],
                    clockwise: ch.attr("clockwise").unwrap_or("false") == "true",
                });
            }
            _ => {}
        }
    }
    Ok(IpcContour { start, steps })
}

fn parse_f64_str(s: &str) -> Fallible<f64> {
    let v: f64 = s
        .trim()
        .parse()
        .map_err(|_| format!("invalid floating-point number '{s}'"))?;
    if !v.is_finite() {
        return Err(format!("non-finite floating-point number '{s}'").into());
    }
    Ok(v)
}

fn parse_f64_attr(el: &XmlElement, attr: &str) -> Fallible<f64> {
    parse_f64_str(el.req_attr(attr)?)
}

// ---------------------------------------------------------------------------
// Minimal, strict, panic-free pure-Rust XML parser
// ---------------------------------------------------------------------------

#[derive(Clone, Debug)]
struct XmlElement {
    name: String,
    attrs: Vec<(String, String)>,
    children: Vec<XmlElement>,
}

impl XmlElement {
    fn attr(&self, key: &str) -> Option<&str> {
        self.attrs
            .iter()
            .find(|(k, _)| k == key)
            .map(|(_, v)| v.as_str())
    }

    fn req_attr(&self, key: &str) -> Fallible<&str> {
        self.attr(key)
            .ok_or_else(|| format!("<{}> missing required attribute '{key}'", self.name).into())
    }

    fn child(&self, name: &str) -> Option<&XmlElement> {
        self.children.iter().find(|c| c.name == name)
    }

    fn children_named<'a>(&'a self, name: &'a str) -> impl Iterator<Item = &'a XmlElement> + 'a {
        self.children.iter().filter(move |c| c.name == name)
    }
}

struct XmlCursor<'a> {
    bytes: &'a [u8],
    pos: usize,
    node_count: usize,
}

impl<'a> XmlCursor<'a> {
    fn new(input: &'a str) -> Self {
        let bytes = input.as_bytes();
        // Strip UTF-8 BOM if present.
        let pos = if bytes.starts_with(&[0xEF, 0xBB, 0xBF]) {
            3
        } else {
            0
        };
        Self {
            bytes,
            pos,
            node_count: 0,
        }
    }

    fn rest(&self) -> &'a str {
        std::str::from_utf8(&self.bytes[self.pos..]).unwrap_or("")
    }

    fn peek(&self) -> Option<u8> {
        self.bytes.get(self.pos).copied()
    }

    fn starts_with(&self, pat: &[u8]) -> bool {
        self.bytes[self.pos..].starts_with(pat)
    }

    fn skip_ws(&mut self) {
        while let Some(b) = self.peek() {
            if matches!(b, b' ' | b'\t' | b'\r' | b'\n') {
                self.pos += 1;
            } else {
                break;
            }
        }
    }

    fn skip_prolog_and_comments(&mut self) -> Fallible<()> {
        loop {
            self.skip_ws();
            if self.starts_with(b"<?") {
                let end = self
                    .rest()
                    .find("?>")
                    .ok_or("unterminated XML processing instruction")?;
                self.pos += end + 2;
            } else if self.starts_with(b"<!--") {
                let end = self.rest().find("-->").ok_or("unterminated XML comment")?;
                self.pos += end + 3;
            } else {
                break;
            }
        }
        Ok(())
    }

    fn read_name(&mut self) -> Fallible<String> {
        let start = self.pos;
        while let Some(b) = self.peek() {
            if b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b':' | b'.') {
                self.pos += 1;
            } else {
                break;
            }
        }
        if self.pos == start {
            return Err(format!("expected XML name at byte {}", self.pos).into());
        }
        let s = std::str::from_utf8(&self.bytes[start..self.pos])
            .map_err(|_| "invalid UTF-8 in XML name")?;
        Ok(s.to_owned())
    }

    fn read_attr_value(&mut self) -> Fallible<String> {
        let quote = self
            .peek()
            .ok_or("unexpected EOF reading attribute value")?;
        if quote != b'"' && quote != b'\'' {
            return Err(format!("expected quote for attribute value at byte {}", self.pos).into());
        }
        self.pos += 1;
        let start = self.pos;
        while let Some(b) = self.peek() {
            if b == quote {
                let raw = std::str::from_utf8(&self.bytes[start..self.pos])
                    .map_err(|_| "invalid UTF-8 in attribute value")?;
                self.pos += 1;
                return unescape_xml(raw);
            }
            if b == b'<' {
                return Err("unescaped '<' inside XML attribute value".into());
            }
            self.pos += 1;
        }
        Err("unterminated XML attribute value".into())
    }

    fn parse_element(&mut self, depth: usize) -> Fallible<XmlElement> {
        if depth > MAX_DEPTH {
            return Err("XML nesting depth exceeds limit".into());
        }
        self.node_count += 1;
        if self.node_count > MAX_NODES {
            return Err("XML element count exceeds limit".into());
        }
        if self.peek() != Some(b'<') {
            return Err(format!("expected '<' at byte {}", self.pos).into());
        }
        self.pos += 1;
        let name = self.read_name()?;
        let mut attrs = Vec::new();
        let self_closing = loop {
            self.skip_ws();
            if self.starts_with(b"/>") {
                self.pos += 2;
                break true;
            }
            if self.peek() == Some(b'>') {
                self.pos += 1;
                break false;
            }
            let key = self.read_name()?;
            self.skip_ws();
            if self.peek() != Some(b'=') {
                return Err(format!("expected '=' after attribute '{key}' in <{name}>").into());
            }
            self.pos += 1;
            self.skip_ws();
            let val = self.read_attr_value()?;
            attrs.push((key, val));
        };
        if self_closing {
            return Ok(XmlElement {
                name,
                attrs,
                children: Vec::new(),
            });
        }

        let mut children = Vec::new();
        loop {
            self.skip_ws();
            if self.starts_with(b"<!--") {
                let end = self.rest().find("-->").ok_or("unterminated XML comment")?;
                self.pos += end + 3;
                continue;
            }
            if self.starts_with(b"</") {
                self.pos += 2;
                let close_name = self.read_name()?;
                self.skip_ws();
                if self.peek() != Some(b'>') {
                    return Err(format!("expected '>' after </{close_name}").into());
                }
                self.pos += 1;
                if close_name != name {
                    return Err(
                        format!("mismatched closing tag </{close_name}> for <{name}>").into(),
                    );
                }
                break;
            }
            if self.peek() == Some(b'<') {
                children.push(self.parse_element(depth + 1)?);
                continue;
            }
            // Text node inside element: scan until next '<' and validate entities.
            let start = self.pos;
            while let Some(b) = self.peek() {
                if b == b'<' {
                    break;
                }
                self.pos += 1;
            }
            if self.pos == start {
                return Err(format!("unclosed XML element <{name}>").into());
            }
            let text = std::str::from_utf8(&self.bytes[start..self.pos])
                .map_err(|_| "invalid UTF-8 in XML text")?;
            let _ = unescape_xml(text)?;
        }

        Ok(XmlElement {
            name,
            attrs,
            children,
        })
    }
}

fn parse_xml_document(xml: &str) -> Fallible<XmlElement> {
    let mut cur = XmlCursor::new(xml);
    cur.skip_prolog_and_comments()?;
    let root = cur.parse_element(0)?;
    cur.skip_prolog_and_comments()?;
    if cur.pos != cur.bytes.len() {
        return Err(format!("trailing content after root element at byte {}", cur.pos).into());
    }
    Ok(root)
}

fn unescape_xml(input: &str) -> Fallible<String> {
    if !input.contains('&') {
        return Ok(input.to_owned());
    }
    let mut out = String::with_capacity(input.len());
    let mut rest = input;
    while let Some(amp) = rest.find('&') {
        out.push_str(&rest[..amp]);
        let after = &rest[amp + 1..];
        let semi = after.find(';').ok_or("unterminated XML entity reference")?;
        let entity = &after[..semi];
        match entity {
            "amp" => out.push('&'),
            "lt" => out.push('<'),
            "gt" => out.push('>'),
            "quot" => out.push('"'),
            "apos" => out.push('\''),
            num if num.starts_with("#x") || num.starts_with("#X") => {
                let code = u32::from_str_radix(&num[2..], 16)
                    .map_err(|_| format!("invalid hex XML entity '&{num};'"))?;
                let ch = char::from_u32(code)
                    .ok_or_else(|| format!("invalid Unicode scalar in XML entity '&{num};'"))?;
                out.push(ch);
            }
            num if num.starts_with('#') => {
                let code = num[1..]
                    .parse::<u32>()
                    .map_err(|_| format!("invalid decimal XML entity '&{num};'"))?;
                let ch = char::from_u32(code)
                    .ok_or_else(|| format!("invalid Unicode scalar in XML entity '&{num};'"))?;
                out.push(ch);
            }
            other => return Err(format!("unknown XML entity '&{other};'").into()),
        }
        rest = &after[semi + 1..];
    }
    out.push_str(rest);
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE: &str = r#"<?xml version="1.0" encoding="UTF-8"?>
<IPC-2581 revision="B" xmlns="http://webstds.ipc.org/2581">
  <Content roleRef="Owner">
    <FunctionMode mode="ASSEMBLY" level="1"/>
    <StepRef name="pcb"/>
    <LayerRef name="L1_TOP"/>
    <LayerRef name="DRILL_PTH"/>
    <BomRef name="BOM"/>
  </Content>
  <LogisticHeader>
    <Role id="Owner" roleFunction="DESIGNER"/>
  </LogisticHeader>
  <HistoryRecord number="1" origination="1970-01-01T00:00:00Z" lastChange="1970-01-01T00:00:00Z" software="Sparksmith" softwareVersion="0.1.0" comment="project=Demo &amp; Co, guid=abc, revision=123">
    <FileRevision fileRevisionId="123"/>
  </HistoryRecord>
  <Bom name="BOM">
    <BomItem OEMDesignNumberRef="R_10K" quantity="1" description="Resistor">
      <RefDes name="R1" packageRef="0603" populate="true" layerRef="TOP"/>
      <Characteristics category="ELECTRICAL">
        <Textual textualCharacteristicName="VALUE" textualCharacteristicValue="10k"/>
        <Textual textualCharacteristicName="MPN" textualCharacteristicValue="RC0603FR-0710KL"/>
      </Characteristics>
    </BomItem>
  </Bom>
  <Ecad name="Demo">
    <CadHeader units="MILLIMETER"/>
    <CadData>
      <Layer name="L1_TOP" layerFunction="SIGNAL" side="TOP" polarity="POSITIVE"/>
      <Layer name="DRILL_PTH" layerFunction="DRILL" side="ALL" polarity="POSITIVE" span="L1_TOP:L2_BOTTOM"/>
      <Stackup name="PRIMARY_STACKUP" overallThickness="1.600000">
        <StackupGroup name="BOARD" thickness="1.600000">
          <StackupLayer layerOrGroupRef="L1_TOP" thickness="0.035000" material="COPPER" sequence="1"/>
        </StackupGroup>
      </Stackup>
      <Step name="pcb">
        <Profile>
          <Polygon>
            <PolyBegin x="0.000000" y="0.000000"/>
            <PolyStepSegment x="50.000000" y="0.000000"/>
            <PolyStepSegment x="50.000000" y="30.000000"/>
            <PolyStepSegment x="0.000000" y="30.000000"/>
            <PolyStepSegment x="0.000000" y="0.000000"/>
          </Polygon>
        </Profile>
        <LogicalNet name="GND">
          <PinRef componentRef="R1" pin="1"/>
        </LogicalNet>
        <Component refDes="R1" packageRef="0603" part="RC0603FR-0710KL" layerRef="TOP" mountType="SMT">
          <Xform rotation="90.000" mirror="false"/>
          <Location x="10.000000" y="12.500000"/>
        </Component>
        <LayerFeature layerRef="L1_TOP">
          <Set net="GND" polarity="POSITIVE">
            <Features>
              <Line startX="1.000000" startY="2.000000" endX="5.000000" endY="2.000000">
                <LineDesc lineEnd="ROUND" lineWidth="0.250000"/>
              </Line>
            </Features>
            <Pad padstackDefRef="VIA">
              <Location x="5.000000" y="2.000000"/>
              <Circle diameter="0.600000"/>
            </Pad>
          </Set>
        </LayerFeature>
        <LayerFeature layerRef="DRILL_PTH">
          <Set polarity="POSITIVE">
            <Hole name="H1" type="VIA" diameter="0.300000" x="5.000000" y="2.000000" platingStatus="PLATED"/>
          </Set>
        </LayerFeature>
      </Step>
    </CadData>
  </Ecad>
</IPC-2581>
"#;

    #[test]
    fn parses_well_formed_ipc2581_document() -> Fallible<()> {
        let doc = parse(SAMPLE)?;
        assert_eq!(doc.revision, "B");
        assert_eq!(doc.units, "MILLIMETER");
        assert_eq!(
            doc.history.comment,
            "project=Demo & Co, guid=abc, revision=123"
        );
        assert_eq!(doc.bom.len(), 1);
        assert_eq!(doc.bom[0].value, "10k");
        assert_eq!(doc.bom[0].mpn, "RC0603FR-0710KL");
        let pcb = doc.steps.get("pcb").ok_or("missing pcb step")?;
        assert_eq!(profile_contours(pcb).len(), 1);
        assert_eq!(pcb.logical_nets.len(), 1);
        let r1 = pcb.components.get("R1").ok_or("missing R1")?;
        assert!((r1.x - 10.0).abs() < 1e-6);
        assert!((r1.rotation - 90.0).abs() < 1e-6);
        let l1 = pcb.layer_features.get("L1_TOP").ok_or("missing L1_TOP")?;
        assert_eq!(l1.lines.len(), 1);
        assert_eq!(l1.pads.len(), 1);
        let pth = pcb
            .layer_features
            .get("DRILL_PTH")
            .ok_or("missing DRILL_PTH")?;
        assert_eq!(drill_hits(pth).len(), 1);
        Ok(())
    }

    #[test]
    fn rejects_malformed_xml_gracefully() {
        assert!(parse("<IPC-2581 revision=\"B\"></Wrong>").is_err());
        assert!(parse("<IPC-2581 revision=\"B\">").is_err());
        assert!(parse("<Other revision=\"B\"/>").is_err());
        assert!(parse("<IPC-2581 revision=\"Z\"/>").is_err());
        assert!(parse("<IPC-2581 revision=\"B\" a=\"x<y\"/>").is_err());
        assert!(parse("<IPC-2581 revision=\"B\" a=\"&bogus;\"/>").is_err());
    }
}
