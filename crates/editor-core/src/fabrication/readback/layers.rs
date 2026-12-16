//! The Gerber layers: copper, mask, paste, legend and profile.
use super::oracle::{self, Image};
use super::{Fallible, MOST, Reading, distance, image, nm};
use crate::geometry::{Point, Transform2};
use crate::model::{CopperLayer, Layer, Project};
use i_overlay::core::fill_rule::FillRule;
use i_overlay::core::overlay_rule::OverlayRule;
use sparksmith_fabcheck::gerber::{GerberFile, Kind, Object, Template};
use sparksmith_fabcheck::{outline, polygons};
use std::collections::BTreeMap;

/// How far apart the profile's contours may lie, mm.
const PROFILE_MM: f64 = 0.0005;
/// How far a pad's flash may lie from its centre, mm: the format's step.
const FLASH_MM: f64 = 5e-6;

pub(super) fn check(r: &mut Reading<'_, '_>) -> Fallible<()> {
    if let Some(panel_spec) = &r.project.production.panel {
        return check_panel_gerbers(r, panel_spec);
    }
    for (k, layer) in r.project.stackup.layers().into_iter().enumerate() {
        let n = k + 1;
        let (suffix, side) = match layer {
            CopperLayer::Top => (format!("copper-l{n}-top.gbr"), "Top"),
            CopperLayer::Bottom => (format!("copper-l{n}-bottom.gbr"), "Bot"),
            CopperLayer::Inner(i) => (format!("copper-l{n}-inner{i}.gbr"), "Inr"),
        };
        let function = format!("Copper,L{n},{side}");
        if let Some((name, file)) = r.gerber(&suffix, &function, "Positive", true) {
            copper(r, &name, &file, layer)?;
            objects(r, &name, &file, layer);
        }
    }
    let project = r.project;
    let stack = &project.stackup;
    for (side, word, code, masked, printed) in [
        (
            Layer::Top,
            "top",
            "Top",
            stack.mask_top,
            stack.silkscreen_top,
        ),
        (
            Layer::Bottom,
            "bottom",
            "Bot",
            stack.mask_bottom,
            stack.silkscreen_bottom,
        ),
    ] {
        if masked {
            let function = format!("Soldermask,{code}");
            let file = r.gerber(&format!("mask-{word}.gbr"), &function, "Negative", true);
            if let Some((name, file)) = file {
                let design = oracle::mask(r.project, side);
                openings(r, &name, &file, &design, "mask opening")?;
            }
        }
        // A side without paste or ink has no file: its file must be missing
        // only when there is nothing to print.
        let design = oracle::paste(r.project, side)?;
        let suffix = format!("paste-{word}.gbr");
        let file = r.gerber(&suffix, &format!("Paste,{code}"), "Positive", false);
        let (name, file) = file.unwrap_or_else(|| (r.name(&suffix), GerberFile::default()));
        openings(r, &name, &file, &design, "paste")?;
        if printed {
            legend(r, side, word, code)?;
        }
    }
    profile(r)
}

/// The image of a copper layer, every point of it.
fn copper(
    r: &mut Reading<'_, '_>,
    name: &str,
    file: &GerberFile,
    layer: CopperLayer,
) -> Fallible<()> {
    let prims = oracle::copper_but_fills(r.project, layer);
    let mut design = polygons::Shapes::new();
    for fill in r.project.fills.iter().filter(|f| f.layer == layer) {
        for region in fill.computed.iter().flat_map(|c| &c.regions) {
            design.extend(image::region(region)?);
        }
    }
    for prim in &prims {
        design.extend(image::solid(prim)?);
    }
    if !r.going(name) {
        return Ok(());
    }
    let written = match polygons::render(file, |_| true) {
        Ok(shapes) => shapes,
        Err(e) => {
            r.unreadable(name, &e.to_string());
            return Ok(());
        }
    };
    if !r.going(name) {
        return Ok(());
    }
    let what = |p: Point| {
        prims
            .iter()
            .find(|prim| prim.excess(p) <= 0.0)
            .map_or_else(|| "a fill".to_owned(), |prim| prim.what.clone())
    };
    let wrong = image::compare(&written, &design, what, MOST)?;
    r.wrong(name, wrong, "copper");
    Ok(())
}

/// What an object of a copper file is: kind, where and how large in nm, net.
type Piece = (&'static str, [i64; 4], i64, String);

fn track(a: Point, b: Point, width: f64, net: &str) -> Piece {
    let (a, b) = ([nm(a[0]), nm(a[1])], [nm(b[0]), nm(b[1])]);
    let (a, b) = (a.min(b), a.max(b));
    ("track", [a[0], a[1], b[0], b[1]], nm(width), net.to_owned())
}

fn round(kind: &'static str, at: Point, diameter: f64, net: &str) -> Piece {
    (
        kind,
        [nm(at[0]), nm(at[1]), 0, 0],
        nm(diameter),
        net.to_owned(),
    )
}

/// A pad in the file or the design: part, label and net.
type PadName = (String, String, String);

/// Every track, via, washer and pad of a copper layer once, on its net, and
/// no other object.
fn objects(r: &mut Reading<'_, '_>, name: &str, file: &GerberFile, layer: CopperLayer) {
    let project = r.project;
    let mut left: BTreeMap<Piece, i64> = BTreeMap::new();
    let mut count = |piece: Piece, by: i64| *left.entry(piece).or_default() += by;
    for t in project.tracks.iter().filter(|t| t.layer == layer) {
        count(
            track(
                t.start_mm(),
                t.end_mm(),
                t.width_mm(),
                project.net_name(t.net),
            ),
            1,
        );
    }
    let stack = project.stackup.layers();
    for v in project.vias.iter().filter(|v| v.on(layer, &stack)) {
        count(
            round(
                "via",
                v.position_mm(),
                v.diameter_mm(),
                project.net_name(v.net),
            ),
            1,
        );
    }
    for h in &project.board().holes {
        if let (true, Some(d)) = (h.plated, h.pad_diameter_mm()) {
            count(round("washer", h.at_mm(), d, ""), 1);
        }
    }
    let labels = crate::layout::pad_labels(project);
    let nets: BTreeMap<_, _> = crate::layout::placed_pads(project)
        .into_iter()
        .map(|p| ((p.instance, p.pad.id), p.net))
        .collect();
    let mut pads: BTreeMap<PadName, Vec<Point>> = BTreeMap::new();
    for pad in oracle::pads(project) {
        if !oracle::has_copper(&pad, layer) {
            continue;
        }
        let key = (pad.instance, pad.pad.id);
        let net = nets.get(&key).copied().flatten();
        let part = project
            .instance(pad.instance)
            .map_or_else(String::new, |i| i.designator.clone());
        pads.entry((
            part,
            labels.get(&key).cloned().unwrap_or_default(),
            net.map_or_else(String::new, |n| project.net_name(n).to_owned()),
        ))
        .or_default()
        .push(pad.frame.to_board([0.0; 2]));
    }
    let fills: Vec<&str> = project
        .fills
        .iter()
        .filter(|f| f.layer == layer)
        .map(|f| f.net.map_or("", |n| project.net_name(n)))
        .collect();
    let mut wrong: Vec<(Option<Point>, String, String)> = Vec::new();
    let mut regions: Vec<PadName> = Vec::new();
    for object in file.objects.iter().filter(|o| o.dark) {
        let first = |k: &str| {
            object
                .object_attributes
                .get(k)
                .and_then(|v| v.first())
                .map_or("", String::as_str)
        };
        let net = object
            .object_attributes
            .get(".N")
            .map(|v| v.join(","))
            .unwrap_or_default();
        let function = object
            .aperture_attributes
            .get(".AperFunction")
            .and_then(|v| v.first())
            .map_or("", String::as_str);
        let diameter = || diameter(file, object);
        match (function, &object.kind) {
            ("Conductor", Kind::Region { contour }) => {
                if !fills.contains(&net.as_str()) {
                    let what = format!("fill copper on net “{net}”");
                    wrong.push((Some(contour.start), what, "no fill on that net".into()));
                }
            }
            ("EtchedComponent", Kind::Region { .. }) => {}
            ("Conductor", Kind::Draw { from, to }) => {
                count(track(*from, *to, diameter(), &net), -1);
            }
            // A track shorter than the format is a dot.
            ("Conductor", Kind::Flash { at }) => count(track(*at, *at, diameter(), &net), -1),
            ("ViaPad", Kind::Flash { at }) => count(round("via", *at, diameter(), &net), -1),
            ("WasherPad", Kind::Flash { at }) => {
                count(round("washer", *at, diameter(), ""), -1);
            }
            (_, kind) if object.object_attributes.contains_key(".C") => {
                let label = object
                    .object_attributes
                    .get(".P")
                    .and_then(|v| v.get(1))
                    .cloned()
                    .unwrap_or_default();
                let key = (first(".C").to_owned(), label, net);
                match kind {
                    Kind::Flash { at } => {
                        let at = *at;
                        let nearest = pads.get_mut(&key).and_then(|l| {
                            let k = l.iter().position(|p| distance(*p, at) <= FLASH_MM)?;
                            Some(l.swap_remove(k))
                        });
                        if nearest.is_none() {
                            let (part, label, net) = key;
                            wrong.push((
                                Some(at),
                                format!("{part} pad {label} on net “{net}”"),
                                "no such pad there".into(),
                            ));
                        }
                    }
                    _ => regions.push(key),
                }
            }
            (other, _) => wrong.push((
                None,
                format!("an object of the function “{other}”"),
                "none".into(),
            )),
        }
    }
    // A land drawn as a region has no centre of its own: the image tells
    // where it is, this that it is there.
    for key in regions {
        if pads.get_mut(&key).and_then(Vec::pop).is_none() {
            let (part, label, net) = key;
            wrong.push((
                None,
                format!("{part} pad {label} on net “{net}”"),
                "no such pad".into(),
            ));
        }
    }
    for ((part, label, net), at) in &pads {
        for p in at {
            wrong.push((
                Some(*p),
                "no such pad".into(),
                format!("{part} pad {label} on net “{net}”"),
            ));
        }
    }
    for ((kind, at, size, net), n) in &left {
        let words = format!("a {kind} of {} mm on net “{net}”", *size as f64 / 1e6);
        let at = Some([at[0] as f64 / 1e6, at[1] as f64 / 1e6]);
        match n {
            0 => {}
            n if *n > 0 => wrong.push((at, format!("no such {kind}"), words)),
            _ => wrong.push((at, words, format!("no such {kind}"))),
        }
    }
    for (at, written, design) in wrong.into_iter().take(2 * MOST) {
        r.say(name, at, &written, &design);
    }
}

/// The size of an object's round aperture (none reads as nothing).
fn diameter(file: &GerberFile, object: &Object) -> f64 {
    match object
        .aperture
        .and_then(|a| file.apertures.get(&a))
        .map(|a| &a.template)
    {
        Some(Template::Circle {
            diameter,
            hole: None,
        }) => *diameter,
        _ => -1.0,
    }
}

/// Mask and paste: points either side of every edge.
fn openings(
    r: &mut Reading<'_, '_>,
    name: &str,
    file: &GerberFile,
    design: &[oracle::Prim],
    material: &str,
) -> Fallible<()> {
    let image = match Image::of(file) {
        Ok(image) => image,
        Err(e) => {
            r.unreadable(name, &e.to_string());
            return Ok(());
        }
    };
    let wrong = oracle::openings(&image, design, MOST, &mut || (r.go)(name))?;
    r.wrong(name, wrong, material);
    Ok(())
}

/// The legend: every shape and every stroke of every text, and nothing else.
fn legend(r: &mut Reading<'_, '_>, side: Layer, word: &str, code: &str) -> Fallible<()> {
    let mut inks = oracle::silkscreen(r.project, side)?;
    inks.extend(oracle::lettering(r.project, side));
    let mut design = polygons::Shapes::new();
    for ink in &inks {
        design.extend(image::ink(ink)?);
    }
    let suffix = format!("legend-{word}.gbr");
    let function = format!("Legend,{code}");
    let file = r.gerber(&suffix, &function, "Positive", !design.is_empty());
    let Some((name, file)) = file else {
        return Ok(());
    };
    let written = match polygons::render(&file, |_| true) {
        Ok(shapes) => shapes,
        Err(e) => {
            r.unreadable(&name, &e.to_string());
            return Ok(());
        }
    };
    let what = |p: Point| {
        inks.iter()
            .find(|ink| {
                let q = ink.frame.to_pad(p);
                ink.edges.iter().any(|e| e.distance(q) <= ink.half)
            })
            .map_or_else(String::new, |ink| ink.what.clone())
    };
    let wrong = image::compare(&written, &design, what, MOST)?;
    r.wrong(&name, wrong, "ink");
    Ok(())
}

/// Every contour of the profile, both ways.
fn profile(r: &mut Reading<'_, '_>) -> Fallible<()> {
    let Some((name, file)) = r.gerber("profile.gbr", "Profile,NP", "Positive", true) else {
        return Ok(());
    };
    let drawn = match outline::contours(&file) {
        Ok(drawn) => drawn,
        Err(e) => {
            r.unreadable(&name, &e.to_string());
            return Ok(());
        }
    };
    let diff = outline::compare(&drawn, &oracle::profile(r.project), PROFILE_MM);
    let start = |c: &outline::Contour| c.edges.first().map(outline::Edge::from);
    let length = |c: &outline::Contour| format!("a contour {:.3} mm long", c.length());
    for c in diff.only_a.iter().take(MOST) {
        r.say(&name, start(c), &length(c), "no such contour");
    }
    for c in diff.only_b.iter().take(MOST) {
        r.say(&name, start(c), "no such contour", &length(c));
    }
    if diff.matched == 0 && diff.only_a.is_empty() && diff.only_b.is_empty() {
        r.say(&name, None, "no contour", "a board outline");
    }
    Ok(())
}

/// Read back panelized Gerber X2 layers (copper, mask, paste, legend, panel
/// profile and optional V-score file), verifying X2 headers, release identity
/// and V-score line count/geometry.
fn check_panel_gerbers(
    r: &mut Reading<'_, '_>,
    spec: &crate::model::panel::PanelSpec,
) -> Fallible<()> {
    let resolved = crate::fabrication::panel::ResolvedPanel::resolve(r.project, spec)
        .map_err(|e| format!("panel resolve: {e}"))?;
    for (k, layer) in r.project.stackup.layers().into_iter().enumerate() {
        let n = k + 1;
        let (suffix, side) = match layer {
            CopperLayer::Top => (format!("copper-l{n}-top.gbr"), "Top"),
            CopperLayer::Bottom => (format!("copper-l{n}-bottom.gbr"), "Bot"),
            CopperLayer::Inner(i) => (format!("copper-l{n}-inner{i}.gbr"), "Inr"),
        };
        let function = format!("Copper,L{n},{side}");
        let _ = r.gerber(&suffix, &function, "Positive", true);
    }
    let stack = &r.project.stackup;
    for (word, code, masked, printed) in [
        ("top", "Top", stack.mask_top, stack.silkscreen_top),
        ("bottom", "Bot", stack.mask_bottom, stack.silkscreen_bottom),
    ] {
        if masked {
            let _ = r.gerber(
                &format!("mask-{word}.gbr"),
                &format!("Soldermask,{code}"),
                "Negative",
                true,
            );
        }
        let _ = r.gerber(
            &format!("paste-{word}.gbr"),
            &format!("Paste,{code}"),
            "Positive",
            false,
        );
        if printed {
            let _ = r.gerber(
                &format!("legend-{word}.gbr"),
                &format!("Legend,{code}"),
                "Positive",
                false,
            );
        }
    }
    let _ = r.gerber("profile.gbr", "Profile,NP", "Positive", true);
    if !resolved.vscores.is_empty()
        && let Some((name, file)) = r.gerber("vscore.gbr", "Other,VScore", "Positive", true)
    {
        let expected: Vec<(Point, Point)> =
            resolved.vscores.iter().map(|v| (v.from, v.to)).collect();
        check_gerber_lines(r, &name, &file, &expected, "V-score line");
    }
    Ok(())
}

/// Transform integer-nanometre polygons by a rigid slot [`Transform2`].
fn transform_shapes(shapes: &polygons::Shapes, t: &Transform2) -> Fallible<polygons::Shapes> {
    let mut out = polygons::Shapes::with_capacity(shapes.len());
    for shape in shapes {
        let mut rings = Vec::with_capacity(shape.len());
        for ring in shape {
            let mut pts = Vec::with_capacity(ring.len());
            for p in ring {
                let mm = [f64::from(p.x) / 1e6, f64::from(p.y) / 1e6];
                pts.push(polygons::nm(t.apply(mm))?);
            }
            rings.push(pts);
        }
        out.extend(polygons::normalise(&rings, FillRule::EvenOdd));
    }
    Ok(out)
}

/// Convert oracle primitives (possibly offset by `prim.by`) to polygons.
fn prims_to_shapes(prims: &[oracle::Prim]) -> Fallible<polygons::Shapes> {
    let mut out = polygons::Shapes::new();
    for prim in prims {
        let base = image::solid(prim)?;
        let by = (prim.by * 1e6).round() as i32;
        let grown = if by == 0 {
            base
        } else {
            polygons::offset(&base, by)?
        };
        if out.is_empty() {
            out = grown;
        } else if !grown.is_empty() {
            out = polygons::boolean(&out, &grown, OverlayRule::Union);
        }
    }
    Ok(out)
}

/// Transform a closed outline contour by a rigid rotation+translation [`Transform2`].
fn transform_contour(contour: &outline::Contour, t: &Transform2) -> outline::Contour {
    outline::Contour {
        edges: contour
            .edges
            .iter()
            .map(|e| match *e {
                outline::Edge::Line { from, to } => outline::Edge::Line {
                    from: t.apply(from),
                    to: t.apply(to),
                },
                outline::Edge::Arc {
                    from,
                    to,
                    center,
                    sweep,
                } => outline::Edge::Arc {
                    from: t.apply(from),
                    to: t.apply(to),
                    center: t.apply(center),
                    sweep,
                },
            })
            .collect(),
    }
}

/// Verify drawn Gerber line segments against expected `(from, to)` endpoints
/// (undirected, within 0.01 mm).
fn check_gerber_lines(
    r: &mut Reading<'_, '_>,
    name: &str,
    file: &GerberFile,
    expected: &[(Point, Point)],
    what: &str,
) {
    let written: Vec<(Point, Point)> = file
        .objects
        .iter()
        .filter_map(|o| match o.kind {
            Kind::Draw { from, to } => Some((from, to)),
            _ => None,
        })
        .collect();
    if written.len() != expected.len() {
        r.say(
            name,
            None,
            &format!("{} {what}s", written.len()),
            &format!("{} {what}s", expected.len()),
        );
        return;
    }
    let mut used = vec![false; written.len()];
    for &(ea, eb) in expected {
        let found = written.iter().enumerate().find(|(i, (wa, wb))| {
            !used[*i]
                && ((distance(*wa, ea) < 0.01 && distance(*wb, eb) < 0.01)
                    || (distance(*wa, eb) < 0.01 && distance(*wb, ea) < 0.01))
        });
        match found {
            Some((i, _)) => used[i] = true,
            None => r.say(
                name,
                Some(ea),
                &format!("missing {what}"),
                &format!(
                    "{what} ({:.3}, {:.3})->({:.3}, {:.3})",
                    ea[0], ea[1], eb[0], eb[1]
                ),
            ),
        }
    }
}

/// Full geometric readback of all mixed-board panel Gerber X2 layers:
/// transformed copper (tracks, pads, vias, fills, fiducials), solder mask,
/// solder paste, legend/silkscreen, profile (perimeter + unit outlines/cutouts),
/// V-score lines, and routed separation slots.
pub(super) fn check_mixed_panel_gerbers(
    r: &mut Reading<'_, '_>,
    stackup: &crate::fabrication::mixed_panel::ResolvedMixedPanelStackup,
    boards: &BTreeMap<String, &Project>,
    resolved: &crate::fabrication::mixed_panel::ResolvedMixedPanel,
) -> Fallible<()> {
    // 1. Copper layers
    for (k, &layer) in stackup.copper_layers.iter().enumerate() {
        let n = k + 1;
        let (suffix, side) = match layer {
            CopperLayer::Top => (format!("copper-l{n}-top.gbr"), "Top"),
            CopperLayer::Bottom => (format!("copper-l{n}-bottom.gbr"), "Bot"),
            CopperLayer::Inner(i) => (format!("copper-l{n}-inner{i}.gbr"), "Inr"),
        };
        let function = format!("Copper,L{n},{side}");
        let Some((name, file)) = r.gerber(&suffix, &function, "Positive", true) else {
            continue;
        };
        if !r.going(&name) {
            return Ok(());
        }
        let mut unit_copper: BTreeMap<&str, polygons::Shapes> = BTreeMap::new();
        for (bid, &proj) in boards {
            let prims = oracle::copper_but_fills(proj, layer);
            let mut shapes = polygons::Shapes::new();
            for fill in proj.fills.iter().filter(|f| f.layer == layer) {
                for region in fill.computed.iter().flat_map(|c| &c.regions) {
                    shapes.extend(image::region(region)?);
                }
            }
            for prim in &prims {
                shapes.extend(image::solid(prim)?);
            }
            unit_copper.insert(bid.as_str(), shapes);
        }
        let mut design = polygons::Shapes::new();
        for slot in &resolved.slots {
            if let Some(unit) = unit_copper.get(slot.board_id.as_str()) {
                design.extend(transform_shapes(unit, &slot.transform)?);
            }
        }
        let fid_side = match layer {
            CopperLayer::Top => Some(Layer::Top),
            CopperLayer::Bottom => Some(Layer::Bottom),
            CopperLayer::Inner(_) => None,
        };
        if let Some(side) = fid_side {
            for fid in resolved.fiducials.iter().filter(|f| f.side == side) {
                let area = oracle::Area::disc([0.0; 2], fid.pad_dia_mm / 2.0);
                let prim = oracle::Prim::new(area, oracle::Frame::still(fid.at), 0.0, "fiducial");
                design.extend(image::solid(&prim)?);
            }
        }
        if !r.going(&name) {
            return Ok(());
        }
        let written = match polygons::render(&file, |_| true) {
            Ok(shapes) => shapes,
            Err(e) => {
                r.unreadable(&name, &e.to_string());
                continue;
            }
        };
        let wrong = image::compare(&written, &design, |_| "mixed-panel copper".into(), MOST)?;
        r.wrong(&name, wrong, "copper");
    }

    // 2. Mask, paste, and legend layers (driven by order-independent stackup)
    for (side, word, code, masked, printed) in [
        (
            Layer::Top,
            "top",
            "Top",
            stackup.mask_top,
            stackup.silkscreen_top,
        ),
        (
            Layer::Bottom,
            "bottom",
            "Bot",
            stackup.mask_bottom,
            stackup.silkscreen_bottom,
        ),
    ] {
        // Solder mask
        if masked
            && let Some((name, file)) = r.gerber(
                &format!("mask-{word}.gbr"),
                &format!("Soldermask,{code}"),
                "Negative",
                true,
            )
        {
            if !r.going(&name) {
                return Ok(());
            }
            let mut unit_mask: BTreeMap<&str, polygons::Shapes> = BTreeMap::new();
            for (bid, &proj) in boards {
                let prims = oracle::mask(proj, side);
                unit_mask.insert(bid.as_str(), prims_to_shapes(&prims)?);
            }
            let mut design = polygons::Shapes::new();
            for slot in &resolved.slots {
                if let Some(unit) = unit_mask.get(slot.board_id.as_str()) {
                    design.extend(transform_shapes(unit, &slot.transform)?);
                }
            }
            for fid in resolved.fiducials.iter().filter(|f| f.side == side) {
                let area = oracle::Area::disc([0.0; 2], fid.mask_dia_mm / 2.0);
                let prim =
                    oracle::Prim::new(area, oracle::Frame::still(fid.at), 0.0, "fiducial mask");
                design.extend(image::solid(&prim)?);
            }
            let written = match polygons::render(&file, |_| true) {
                Ok(shapes) => shapes,
                Err(e) => {
                    r.unreadable(&name, &e.to_string());
                    continue;
                }
            };
            let wrong = image::compare(&written, &design, |_| "mask opening".into(), MOST)?;
            r.wrong(&name, wrong, "mask opening");
        }

        // Solder paste
        {
            let mut unit_paste: BTreeMap<&str, polygons::Shapes> = BTreeMap::new();
            for (bid, &proj) in boards {
                let prims = oracle::paste(proj, side)?;
                unit_paste.insert(bid.as_str(), prims_to_shapes(&prims)?);
            }
            let mut design = polygons::Shapes::new();
            for slot in &resolved.slots {
                if let Some(unit) = unit_paste.get(slot.board_id.as_str()) {
                    design.extend(transform_shapes(unit, &slot.transform)?);
                }
            }
            let suffix = format!("paste-{word}.gbr");
            let file = r.gerber(
                &suffix,
                &format!("Paste,{code}"),
                "Positive",
                !design.is_empty(),
            );
            if let Some((name, file)) = file {
                if !r.going(&name) {
                    return Ok(());
                }
                let written = match polygons::render(&file, |_| true) {
                    Ok(shapes) => shapes,
                    Err(e) => {
                        r.unreadable(&name, &e.to_string());
                        continue;
                    }
                };
                let wrong = image::compare(&written, &design, |_| "paste".into(), MOST)?;
                r.wrong(&name, wrong, "paste");
            }
        }

        // Legend / silkscreen
        if printed {
            let mut unit_silk: BTreeMap<&str, polygons::Shapes> = BTreeMap::new();
            for (bid, &proj) in boards {
                let mut inks = oracle::silkscreen(proj, side)?;
                inks.extend(oracle::lettering(proj, side));
                let mut shapes = polygons::Shapes::new();
                for ink in &inks {
                    shapes.extend(image::ink(ink)?);
                }
                unit_silk.insert(bid.as_str(), shapes);
            }
            let mut design = polygons::Shapes::new();
            for slot in &resolved.slots {
                if let Some(unit) = unit_silk.get(slot.board_id.as_str()) {
                    design.extend(transform_shapes(unit, &slot.transform)?);
                }
            }
            let suffix = format!("legend-{word}.gbr");
            let file = r.gerber(
                &suffix,
                &format!("Legend,{code}"),
                "Positive",
                !design.is_empty(),
            );
            if let Some((name, file)) = file {
                if !r.going(&name) {
                    return Ok(());
                }
                let written = match polygons::render(&file, |_| true) {
                    Ok(shapes) => shapes,
                    Err(e) => {
                        r.unreadable(&name, &e.to_string());
                        continue;
                    }
                };
                let wrong = image::compare(&written, &design, |_| "ink".into(), MOST)?;
                r.wrong(&name, wrong, "ink");
            }
        }
    }

    // 3. Profile (panel perimeter + every slot's transformed board outline & cutouts)
    if let Some((name, file)) = r.gerber("profile.gbr", "Profile,NP", "Positive", true) {
        let drawn = match outline::contours(&file) {
            Ok(c) => c,
            Err(e) => {
                r.unreadable(&name, &e.to_string());
                Vec::new()
            }
        };
        let pb = resolved.panel_bounds;
        let mut expected = vec![outline::Contour {
            edges: vec![
                outline::Edge::Line {
                    from: [pb.min[0], pb.min[1]],
                    to: [pb.max[0], pb.min[1]],
                },
                outline::Edge::Line {
                    from: [pb.max[0], pb.min[1]],
                    to: [pb.max[0], pb.max[1]],
                },
                outline::Edge::Line {
                    from: [pb.max[0], pb.max[1]],
                    to: [pb.min[0], pb.max[1]],
                },
                outline::Edge::Line {
                    from: [pb.min[0], pb.max[1]],
                    to: [pb.min[0], pb.min[1]],
                },
            ],
        }];
        let mut unit_profiles: BTreeMap<&str, Vec<outline::Contour>> = BTreeMap::new();
        for (bid, &proj) in boards {
            unit_profiles.insert(bid.as_str(), oracle::profile(proj));
        }
        for slot in &resolved.slots {
            if let Some(contours) = unit_profiles.get(slot.board_id.as_str()) {
                for c in contours {
                    expected.push(transform_contour(c, &slot.transform));
                }
            }
        }
        let diff = outline::compare(&drawn, &expected, PROFILE_MM);
        let start = |c: &outline::Contour| c.edges.first().map(outline::Edge::from);
        let length = |c: &outline::Contour| format!("a contour {:.3} mm long", c.length());
        for c in diff.only_a.iter().take(MOST) {
            r.say(&name, start(c), &length(c), "no such contour");
        }
        for c in diff.only_b.iter().take(MOST) {
            r.say(&name, start(c), "no such contour", &length(c));
        }
    }

    // 4. V-score & routed separation channels (exact endpoint geometry)
    if !resolved.vscores.is_empty()
        && let Some((name, file)) = r.gerber("vscore.gbr", "Other,VScore", "Positive", true)
    {
        let expected: Vec<(Point, Point)> =
            resolved.vscores.iter().map(|v| (v.from, v.to)).collect();
        check_gerber_lines(r, &name, &file, &expected, "V-score line");
    }
    if !resolved.routed_slots.is_empty()
        && let Some((name, file)) = r.gerber("rout.gbr", "Other,Routing", "Positive", true)
    {
        let expected: Vec<(Point, Point)> = resolved
            .routed_slots
            .iter()
            .map(|s| (s.from, s.to))
            .collect();
        check_gerber_lines(r, &name, &file, &expected, "routed slot line");
    }
    Ok(())
}
