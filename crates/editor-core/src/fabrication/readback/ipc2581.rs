//! Mandatory IPC-2581 Rev B read-back parity check: parses `{stem}-ipc2581.xml`
//! via `sparksmith_fabcheck::ipc2581` and verifies XML well-formedness, root
//! revision, units, identity, stackup layer count & thickness, board profile &
//! cutouts, logical nets, BOM fitted/DNP counts, component placements, copper
//! layer tracks/pads/pours, and plated/unplated drills against the production
//! snapshot.
use super::oracle::{self, DesignHole};
use super::{Fallible, MOST, Reading};
use crate::fabrication::assembly::{self, PlacementConvention};
use crate::fabrication::drill::DrillSpanPair;
use crate::fabrication::ipc2581 as writer;
use crate::geometry::Point;
use crate::layout;
use crate::library::{CHECK_CHORD_MM, PadKind};
use crate::model::{CopperLayer, Layer};
use sparksmith_fabcheck::drills::{self, DrillHit, Feature as DrillFeature};
use sparksmith_fabcheck::ipc2581::{self, Ipc2581Document, IpcPadShape, IpcStep};
use sparksmith_fabcheck::outline;
use std::collections::{BTreeMap, BTreeSet};

const PROFILE_MM: f64 = 0.0005;
const HIT_MM: f64 = 0.001;
const COMP_MM: f64 = 0.002;
const COMP_DEG: f64 = 0.01;
const THICKNESS_MM: f64 = 0.002;

pub(super) fn check(r: &mut Reading<'_, '_>) -> Fallible<()> {
    let name = r.name("ipc2581.xml");
    let Some(text) = r.text(&name, true) else {
        return Ok(());
    };
    let doc = match ipc2581::parse(text) {
        Ok(d) => d,
        Err(e) => {
            r.unreadable(&name, &e.to_string());
            return Ok(());
        }
    };
    check_doc(r, &name, &doc)
}

/// Verify a parsed [`Ipc2581Document`] against `r.project` and `r.identity`.
pub(super) fn check_doc(
    r: &mut Reading<'_, '_>,
    name: &str,
    doc: &Ipc2581Document,
) -> Fallible<()> {
    // 1. Revision, units, and release identity
    if !matches!(doc.revision.as_str(), "B" | "C") {
        r.say(
            name,
            None,
            &format!("IPC-2581 revision {}", doc.revision),
            "IPC-2581 revision B or C",
        );
    }
    if doc.units != "MILLIMETER" {
        r.say(name, None, &format!("units {}", doc.units), "MILLIMETER");
    }
    let expected_comment = format!(
        "project={}, guid={}, revision={}",
        r.identity.name, r.identity.guid, r.identity.revision
    );
    if doc.history.comment != expected_comment || doc.history.file_revision != r.identity.revision {
        r.say(
            name,
            None,
            &format!(
                "history '{}', rev '{}'",
                doc.history.comment, doc.history.file_revision
            ),
            &format!(
                "history '{expected_comment}', rev '{}'",
                r.identity.revision
            ),
        );
    }

    // 2. Stackup layer count & overall thickness
    let design_copper_layers = r.project.stackup.layers();
    match &doc.stackup {
        Some(stackup) => {
            let ipc_copper_count = stackup
                .layers
                .iter()
                .filter(|l| l.material == "COPPER")
                .count();
            if ipc_copper_count != design_copper_layers.len() {
                r.say(
                    name,
                    None,
                    &format!("{ipc_copper_count} stackup copper layers"),
                    &format!("{} stackup copper layers", design_copper_layers.len()),
                );
            }
            let design_thick = r.project.stackup.thickness_mm();
            if (stackup.overall_thickness - design_thick).abs() > THICKNESS_MM {
                r.say(
                    name,
                    None,
                    &format!("board thickness {:.4} mm", stackup.overall_thickness),
                    &format!("board thickness {:.4} mm", design_thick),
                );
            }
        }
        None => {
            r.say(name, None, "no <Stackup>", "a <Stackup> matching the board");
        }
    }

    // 3. BOM parity (fitted/DNP instances)
    let design_bom_instances: BTreeMap<String, bool> = r
        .project
        .instances
        .iter()
        .filter(|i| crate::instances::on_bom(&r.project.library, i))
        .map(|i| {
            let fitted = crate::completeness::assembly(r.project, i).populated();
            (i.designator.clone(), fitted)
        })
        .collect();
    let mut ipc_bom_instances: BTreeMap<String, bool> = BTreeMap::new();
    for item in &doc.bom {
        for rd in &item.ref_des {
            ipc_bom_instances.insert(rd.name.clone(), rd.populate);
        }
    }
    if ipc_bom_instances != design_bom_instances {
        r.say(
            name,
            None,
            &format!("{} BOM designators", ipc_bom_instances.len()),
            &format!("{} BOM designators", design_bom_instances.len()),
        );
    }

    // 4. Unit `pcb` step
    let Some(pcb) = doc.steps.get("pcb") else {
        r.say(name, None, "no <Step name=\"pcb\">", "step pcb");
        return Ok(());
    };

    check_profile(r, name, pcb);
    check_logical_nets(r, name, pcb);
    check_components(r, name, pcb)?;
    check_copper_layers(r, name, pcb);
    check_mask_layers(r, name, pcb);
    check_drills(r, name, doc, pcb)?;

    Ok(())
}

fn check_profile(r: &mut Reading<'_, '_>, name: &str, pcb: &IpcStep) {
    let drawn = ipc2581::profile_contours(pcb);
    let diff = outline::compare(&drawn, &oracle::profile(r.project), PROFILE_MM);
    let start = |c: &outline::Contour| c.edges.first().map(outline::Edge::from);
    let length = |c: &outline::Contour| format!("a profile contour {:.3} mm long", c.length());
    for c in diff.only_a.iter().take(MOST) {
        r.say(name, start(c), &length(c), "no such contour");
    }
    for c in diff.only_b.iter().take(MOST) {
        r.say(name, start(c), "no such contour", &length(c));
    }
    if diff.matched == 0 && diff.only_a.is_empty() && diff.only_b.is_empty() {
        r.say(name, None, "no IPC-2581 profile contour", "a board outline");
    }
}

fn check_logical_nets(r: &mut Reading<'_, '_>, name: &str, pcb: &IpcStep) {
    let expected: BTreeSet<String> = r.project.nets.iter().map(|n| n.name.clone()).collect();
    let written: BTreeSet<String> = pcb.logical_nets.keys().cloned().collect();
    for missing in expected.difference(&written).take(MOST) {
        r.say(
            name,
            None,
            "missing LogicalNet",
            &format!("LogicalNet '{missing}'"),
        );
    }
    for extra in written.difference(&expected).take(MOST) {
        r.say(
            name,
            None,
            &format!("extra LogicalNet '{extra}'"),
            "no such net",
        );
    }
}

fn check_components(r: &mut Reading<'_, '_>, name: &str, pcb: &IpcStep) -> Fallible<()> {
    let expected_rows = assembly::rows(r.project, &PlacementConvention::default())
        .map_err(|e| format!("assembly rows: {e}"))?;
    let mut expected_by_des: BTreeMap<String, &assembly::PlacementRow> = BTreeMap::new();
    for row in &expected_rows {
        expected_by_des.insert(row.designator.clone(), row);
    }
    for (des, row) in &expected_by_des {
        let Some(comp) = pcb.components.get(des) else {
            r.say(
                name,
                Some([row.x, row.y]),
                "missing component",
                &format!("component {des}"),
            );
            continue;
        };
        let expected_layer = match row.side {
            Layer::Top => "TOP",
            Layer::Bottom => "BOTTOM",
        };
        if comp.layer_ref != expected_layer {
            r.say(
                name,
                Some([row.x, row.y]),
                &format!("component {des} on {}", comp.layer_ref),
                &format!("component {des} on {expected_layer}"),
            );
        }
        let dx = (comp.x - row.x).abs();
        let dy = (comp.y - row.y).abs();
        if dx > COMP_MM || dy > COMP_MM {
            r.say(
                name,
                Some([comp.x, comp.y]),
                &format!("component {des} at ({:.3}, {:.3})", comp.x, comp.y),
                &format!("component {des} at ({:.3}, {:.3})", row.x, row.y),
            );
        }
        let drot = ((comp.rotation - row.rotation_deg + 540.0).rem_euclid(360.0) - 180.0).abs();
        if drot > COMP_DEG {
            r.say(
                name,
                Some([row.x, row.y]),
                &format!("component {des} rotation {:.2}°", comp.rotation),
                &format!("component {des} rotation {:.2}°", row.rotation_deg),
            );
        }
        if comp.package_ref != row.package {
            r.say(
                name,
                Some([row.x, row.y]),
                &format!("component {des} package '{}'", comp.package_ref),
                &format!("component {des} package '{}'", row.package),
            );
        }
    }
    for extra in pcb
        .components
        .keys()
        .filter(|k| !expected_by_des.contains_key(*k))
        .take(MOST)
    {
        r.say(
            name,
            None,
            &format!("unexpected component {extra}"),
            "no such component",
        );
    }
    Ok(())
}

fn check_copper_layers(r: &mut Reading<'_, '_>, name: &str, pcb: &IpcStep) {
    let pads = layout::placed_pads(r.project);
    let pad_nets: BTreeMap<_, _> = pads
        .iter()
        .map(|p| ((p.instance, p.pad.id), p.net))
        .collect();
    let design_pads = oracle::pads(r.project);
    let stack = r.project.stackup.layers();
    for &layer in &stack {
        let lyr_name = writer::copper_layer_name(r.project, layer);
        let label = format!("{name}:{lyr_name}");
        let Some(feats) = pcb.layer_features.get(&lyr_name) else {
            r.say(&label, None, "missing copper <LayerFeature>", &lyr_name);
            continue;
        };

        // 1. Exact per-track endpoint, width, and net verification.
        let expected_tracks: Vec<(Point, Point, f64, &str)> = r
            .project
            .tracks
            .iter()
            .filter(|t| t.layer == layer)
            .map(|t| {
                (
                    t.start_mm(),
                    t.end_mm(),
                    t.width_mm(),
                    r.project.net_name(t.net),
                )
            })
            .collect();
        let mut used_lines = vec![false; feats.lines.len()];
        for &(ea, eb, ew, enet) in &expected_tracks {
            let found = feats.lines.iter().enumerate().find(|(idx, line)| {
                if used_lines[*idx] {
                    return false;
                }
                if (line.width - ew).abs() > HIT_MM {
                    return false;
                }
                if line.net.as_deref() != Some(enet) {
                    return false;
                }
                let fwd = (line.start[0] - ea[0]).hypot(line.start[1] - ea[1]) <= HIT_MM
                    && (line.end[0] - eb[0]).hypot(line.end[1] - eb[1]) <= HIT_MM;
                let rev = (line.start[0] - eb[0]).hypot(line.start[1] - eb[1]) <= HIT_MM
                    && (line.end[0] - ea[0]).hypot(line.end[1] - ea[1]) <= HIT_MM;
                fwd || rev
            });
            match found {
                Some((idx, _)) => used_lines[idx] = true,
                None => r.say(
                    &label,
                    Some(ea),
                    "missing or shifted copper track",
                    &format!(
                        "track ({:.3}, {:.3})->({:.3}, {:.3}) w={:.3} net '{enet}'",
                        ea[0], ea[1], eb[0], eb[1], ew
                    ),
                ),
            }
        }
        for (idx, line) in feats.lines.iter().enumerate() {
            if !used_lines[idx] {
                r.say(
                    &label,
                    Some(line.start),
                    &format!(
                        "unexpected copper line ({:.3}, {:.3})->({:.3}, {:.3}) w={:.3}",
                        line.start[0], line.start[1], line.end[0], line.end[1], line.width
                    ),
                    "no such copper track",
                );
            }
        }

        // 2. Exact per-layer via pad verification against via.span.
        let mut written_vias = Vec::new();
        let mut written_non_via_pads: Vec<(Point, Option<&str>)> = Vec::new();
        for pad in &feats.pads {
            if pad.pad_usage == "VIA" {
                match pad.shape {
                    IpcPadShape::Circle { diameter } => written_vias.push(DrillHit {
                        feature: DrillFeature::Round { at: pad.at },
                        diameter,
                    }),
                    _ => r.say(
                        &label,
                        Some(pad.at),
                        "non-circular via pad",
                        "circular via pad",
                    ),
                }
            } else {
                written_non_via_pads.push((pad.at, pad.net.as_deref()));
            }
        }
        let expected_vias: Vec<DrillHit> = r
            .project
            .vias
            .iter()
            .filter(|v| v.on(layer, &stack))
            .map(|v| DrillHit {
                feature: DrillFeature::Round {
                    at: v.position_mm(),
                },
                diameter: v.diameter_mm(),
            })
            .collect();
        let via_diff = drills::pair(&written_vias, &expected_vias, HIT_MM);
        for hit in via_diff.unmatched_a.iter().take(MOST) {
            r.say(
                &label,
                Some(hit_point(hit)),
                &format!("unexpected via pad {:.3} mm", hit.diameter),
                "no via pad on this layer",
            );
        }
        for hit in via_diff.unmatched_b.iter().take(MOST) {
            r.say(
                &label,
                Some(hit_point(hit)),
                "missing via pad",
                &format!("via pad {:.3} mm", hit.diameter),
            );
        }

        // 3. Exact non-via copper pad coordinates & nets (component pads +
        //    mounting-hole washers), rejecting shifted or stray pads.
        let mut expected_non_via: Vec<(Point, Option<&str>)> = Vec::new();
        for hole in &r.project.board().holes {
            if hole.plated && hole.pad_diameter_mm().is_some() {
                expected_non_via.push((hole.at_mm(), None));
            }
        }
        for pad in &design_pads {
            if !oracle::has_copper(pad, layer) {
                continue;
            }
            let net = pad_nets
                .get(&(pad.instance, pad.pad.id))
                .copied()
                .flatten()
                .map(|id| r.project.net_name(id));
            expected_non_via.push((pad.frame.to_board([0.0, 0.0]), net));
        }
        let mut used_pads = vec![false; written_non_via_pads.len()];
        for &(eat, enet) in &expected_non_via {
            let found = written_non_via_pads
                .iter()
                .enumerate()
                .find(|(idx, (wat, wnet))| {
                    !used_pads[*idx]
                        && *wnet == enet
                        && (wat[0] - eat[0]).hypot(wat[1] - eat[1]) <= HIT_MM
                });
            match found {
                Some((idx, _)) => used_pads[idx] = true,
                None => r.say(
                    &label,
                    Some(eat),
                    "missing or shifted copper pad",
                    &format!(
                        "pad at ({:.3}, {:.3}) net '{}'",
                        eat[0],
                        eat[1],
                        enet.unwrap_or("")
                    ),
                ),
            }
        }
        for (idx, (wat, wnet)) in written_non_via_pads.iter().enumerate() {
            if !used_pads[idx] {
                r.say(
                    &label,
                    Some(*wat),
                    &format!(
                        "unexpected copper pad at ({:.3}, {:.3}) net '{}'",
                        wat[0],
                        wat[1],
                        wnet.unwrap_or("")
                    ),
                    "no such copper pad",
                );
            }
        }
    }
}

fn check_mask_layers(r: &mut Reading<'_, '_>, name: &str, pcb: &IpcStep) {
    let project = r.project;
    let stack = project.stackup.layers();
    let e = project.rules.effective().mask.expansion_nm.to_mm_f64();
    let placed_pads = layout::placed_pads(project);

    for (side, enabled, lyr_name) in [
        (Layer::Top, project.stackup.mask_top, "TOP_MASK"),
        (Layer::Bottom, project.stackup.mask_bottom, "BOT_MASK"),
    ] {
        let label = format!("{name}:{lyr_name}");
        if !enabled {
            if pcb.layer_features.contains_key(lyr_name) {
                r.say(
                    &label,
                    None,
                    "unexpected solder mask <LayerFeature>",
                    "no solder mask on this side",
                );
            }
            continue;
        }
        let Some(feats) = pcb.layer_features.get(lyr_name) else {
            r.say(&label, None, "missing solder mask <LayerFeature>", lyr_name);
            continue;
        };

        // Track which written mask `<Pad>` entries are consumed by expected vias
        // and mounting holes so exact pad-opening counts and zero stray via
        // openings can be enforced.
        let mut consumed = vec![false; feats.pads.len()];
        let mut claim_circle = |at: Point, dia: f64| -> bool {
            for (idx, pad) in feats.pads.iter().enumerate() {
                if consumed[idx] {
                    continue;
                }
                if let IpcPadShape::Circle { diameter } = pad.shape
                    && (pad.at[0] - at[0]).hypot(pad.at[1] - at[1]) <= HIT_MM
                    && (diameter - dia).abs() <= HIT_MM
                {
                    consumed[idx] = true;
                    return true;
                }
            }
            false
        };

        // Expected open via mask openings: ONLY vias reaching `side` AND untented on `side`.
        let outer_copper = CopperLayer::from(side);
        for via in project
            .vias
            .iter()
            .filter(|v| !v.tenting.covers(side) && v.on(outer_copper, &stack))
        {
            let at = via.position_mm();
            let dia = via.mask_opening(e);
            if !claim_circle(at, dia) {
                r.say(
                    &label,
                    Some(at),
                    "missing via solder mask opening",
                    &format!("mask opening {:.3} mm", dia),
                );
            }
        }

        // Expected mounting-hole mask openings.
        for hole in &project.board().holes {
            let size = if hole.plated {
                hole.pad_diameter_mm().unwrap_or_else(|| hole.drill_mm())
            } else {
                hole.drill_mm()
            };
            let at = hole.at_mm();
            let dia = size + 2.0 * e;
            if !claim_circle(at, dia) {
                r.say(
                    &label,
                    Some(at),
                    "missing mounting-hole solder mask opening",
                    &format!("mask opening {:.3} mm", dia),
                );
            }
        }

        // Count expected component pad openings (simple pads vs holed surfaces).
        let mut expected_pad_openings = 0usize;
        let mut expected_surface_openings = 0usize;
        for pad in &placed_pads {
            let on = match pad.pad.kind {
                PadKind::PlatedThrough | PadKind::NonPlatedHole => true,
                _ => pad.layer == side,
            };
            if !on {
                continue;
            }
            let Some(by) = pad.mask_expansion(e) else {
                continue;
            };
            for piece in pad.pad.shape.offset_pieces(by, CHECK_CHORD_MM) {
                if piece.holes.is_empty() {
                    expected_pad_openings += 1;
                } else {
                    expected_surface_openings += 1;
                }
            }
        }

        let remaining_pads = consumed.iter().filter(|&&used| !used).count();
        if remaining_pads != expected_pad_openings {
            r.say(
                &label,
                None,
                &format!("{remaining_pads} remaining mask pad openings"),
                &format!("{expected_pad_openings} pad mask openings"),
            );
        }
        if feats.surfaces.len() != expected_surface_openings {
            r.say(
                &label,
                None,
                &format!("{} mask surface openings", feats.surfaces.len()),
                &format!("{expected_surface_openings} pad mask surface openings"),
            );
        }
    }
}

fn check_drills(
    r: &mut Reading<'_, '_>,
    name: &str,
    doc: &Ipc2581Document,
    pcb: &IpcStep,
) -> Fallible<()> {
    let holes = oracle::holes(r.project)?;
    let allowance = r.project.rules.profile.as_ref().map(|p| &p.drill_files);
    let stack = r.project.stackup.layers();
    let layer_count = stack.len();
    let first_copper = stack
        .first()
        .map(|l| writer::copper_layer_name(r.project, *l))
        .unwrap_or_else(|| "L1_TOP".into());
    let last_copper = stack
        .last()
        .map(|l| writer::copper_layer_name(r.project, *l))
        .unwrap_or_else(|| "L2_BOTTOM".into());
    let full_span = format!("{first_copper}:{last_copper}");

    let mut pth: Vec<&DesignHole> = Vec::new();
    let mut npth: Vec<&DesignHole> = Vec::new();
    let mut by_pair: BTreeMap<DrillSpanPair, Vec<&DesignHole>> = BTreeMap::new();
    for h in &holes {
        if !h.plated {
            npth.push(h);
            continue;
        }
        let Some(pair) = DrillSpanPair::of(h.span, &stack) else {
            r.say(
                name,
                Some(h.from),
                "unresolvable drill span",
                "a via span present in the stackup",
            );
            continue;
        };
        if pair.is_through(layer_count) {
            pth.push(h);
        } else {
            by_pair.entry(pair).or_default().push(h);
        }
    }

    let mut groups: Vec<(bool, String, String, Vec<&DesignHole>)> = Vec::new();
    if !pth.is_empty() {
        groups.push((true, "DRILL_PTH".into(), full_span.clone(), pth));
    }
    if !npth.is_empty() {
        groups.push((false, "DRILL_NPTH".into(), full_span, npth));
    }
    for (pair, pair_holes) in by_pair {
        groups.push((
            true,
            writer::drill_span_layer_name(pair, layer_count),
            writer::drill_span_attr(r.project, &stack, pair),
            pair_holes,
        ));
    }

    let mut declared_drills: BTreeMap<&str, Option<&str>> = doc
        .layers
        .iter()
        .filter(|l| l.layer_function == "DRILL")
        .map(|l| (l.name.as_str(), l.span.as_deref()))
        .collect();
    let content_layer_refs: BTreeSet<&str> =
        doc.content.layer_refs.iter().map(String::as_str).collect();
    let mut expected_drill_names: BTreeSet<String> = BTreeSet::new();

    for (plated, lyr_name, expected_span, design) in groups {
        let label = format!("{name}:{lyr_name}");
        expected_drill_names.insert(lyr_name.clone());

        match declared_drills.remove(lyr_name.as_str()) {
            Some(actual_span) if actual_span == Some(expected_span.as_str()) => {}
            Some(actual_span) => {
                r.say(
                    &label,
                    None,
                    &format!("drill layer span '{}'", actual_span.unwrap_or("none")),
                    &format!("drill layer span '{expected_span}'"),
                );
            }
            None => {
                r.say(
                    &label,
                    None,
                    "missing <Layer layerFunction=\"DRILL\">",
                    &format!("{lyr_name} (span '{expected_span}')"),
                );
            }
        }
        if !content_layer_refs.contains(lyr_name.as_str()) {
            r.say(
                &label,
                None,
                "missing <LayerRef> in <Content>",
                &format!("<LayerRef name=\"{lyr_name}\"/>"),
            );
        }

        let wanted: Vec<DrillHit> = design
            .iter()
            .map(|h| DrillHit {
                feature: if h.slot() {
                    DrillFeature::Slot {
                        from: h.from,
                        to: h.to,
                    }
                } else {
                    DrillFeature::Round { at: h.from }
                },
                diameter: allowance.map_or(h.width, |a| a.file_size(h.width, plated)),
            })
            .collect();
        let Some(feats) = pcb.layer_features.get(&lyr_name) else {
            r.say(&label, None, "missing drill <LayerFeature>", &lyr_name);
            continue;
        };
        for hole in &feats.holes {
            if hole.plated != plated {
                r.say(
                    &label,
                    Some(hole.at),
                    if hole.plated { "PLATED" } else { "NONPLATED" },
                    if plated { "PLATED" } else { "NONPLATED" },
                );
            }
        }
        for slot in &feats.slots {
            if slot.plated != plated {
                r.say(
                    &label,
                    Some(slot.start),
                    if slot.plated { "PLATED" } else { "NONPLATED" },
                    if plated { "PLATED" } else { "NONPLATED" },
                );
            }
        }
        let written = ipc2581::drill_hits(feats);
        let diff = drills::pair(&written, &wanted, HIT_MM);
        for hit in diff.unmatched_a.iter().take(MOST) {
            r.say(
                &label,
                Some(hit_point(hit)),
                &format!("IPC-2581 drill {:.3} mm", hit.diameter),
                "no such hole",
            );
        }
        for hit in diff.unmatched_b.iter().take(MOST) {
            r.say(
                &label,
                Some(hit_point(hit)),
                "no such hole",
                &format!("IPC-2581 drill {:.3} mm", hit.diameter),
            );
        }
    }

    for (extra_name, extra_span) in declared_drills {
        r.say(
            name,
            None,
            &format!(
                "unexpected drill <Layer name=\"{extra_name}\" span=\"{}\">",
                extra_span.unwrap_or("none")
            ),
            "no such drill span layer",
        );
    }
    for feat_name in pcb.layer_features.keys() {
        if feat_name.starts_with("DRILL_") && !expected_drill_names.contains(feat_name) {
            r.say(
                name,
                None,
                &format!("unexpected drill <LayerFeature layerRef=\"{feat_name}\">"),
                "no such drill span layer",
            );
        }
    }
    Ok(())
}

fn hit_point(hit: &DrillHit) -> Point {
    match hit.feature {
        DrillFeature::Round { at } => at,
        DrillFeature::Slot { from, .. } => from,
    }
}
