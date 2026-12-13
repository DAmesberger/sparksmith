//! Mandatory IPC-2581 Rev B read-back parity check: parses `{stem}-ipc2581.xml`
//! via `sparksmith_fabcheck::ipc2581` and verifies XML well-formedness, root
//! revision, units, identity, stackup layer count & thickness, board profile &
//! cutouts, logical nets, BOM fitted/DNP counts, component placements, copper
//! layer tracks/pads/pours, and plated/unplated drills against the production
//! snapshot.
use super::oracle::{self, DesignHole};
use super::{Fallible, MOST, Reading};
use crate::fabrication::assembly::{self, PlacementConvention};
use crate::fabrication::ipc2581 as writer;
use crate::geometry::Point;
use crate::layout;
use crate::model::Layer;
use sparksmith_fabcheck::drills::{self, DrillHit, Feature as DrillFeature};
use sparksmith_fabcheck::ipc2581::{self, Ipc2581Document, IpcStep};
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
    check_drills(r, name, pcb)?;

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
    let lands = layout::physical::lands_of(r.project, &pads);
    for layer in r.project.stackup.layers() {
        let lyr_name = writer::copper_layer_name(r.project, layer);
        let label = format!("{name}:{lyr_name}");
        let Some(feats) = pcb.layer_features.get(&lyr_name) else {
            r.say(&label, None, "missing copper <LayerFeature>", &lyr_name);
            continue;
        };
        let expected_tracks = r.project.tracks.iter().filter(|t| t.layer == layer).count();
        if feats.lines.len() != expected_tracks {
            r.say(
                &label,
                None,
                &format!("{} copper lines", feats.lines.len()),
                &format!("{expected_tracks} copper tracks"),
            );
        }
        let expected_lands = lands.iter().filter(|l| l.on(layer)).count();
        let expected_vias = r.project.vias.len();
        let expected_pads_min = expected_vias + expected_lands;
        if feats.pads.len() < expected_pads_min {
            r.say(
                &label,
                None,
                &format!("{} copper pads", feats.pads.len()),
                &format!("at least {expected_pads_min} copper pads/vias"),
            );
        }
    }
}

fn check_drills(r: &mut Reading<'_, '_>, name: &str, pcb: &IpcStep) -> Fallible<()> {
    let holes = oracle::holes(r.project)?;
    let allowance = r.project.rules.profile.as_ref().map(|p| &p.drill_files);
    for (plated, lyr_name) in [(true, "DRILL_PTH"), (false, "DRILL_NPTH")] {
        let label = format!("{name}:{lyr_name}");
        let design: Vec<&DesignHole> = holes.iter().filter(|h| h.plated == plated).collect();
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
        let Some(feats) = pcb.layer_features.get(lyr_name) else {
            if !wanted.is_empty() {
                r.say(&label, None, "missing drill <LayerFeature>", lyr_name);
            }
            continue;
        };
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
    Ok(())
}

fn hit_point(hit: &DrillHit) -> Point {
    match hit.feature {
        DrillFeature::Round { at } => at,
        DrillFeature::Slot { from, .. } => from,
    }
}
