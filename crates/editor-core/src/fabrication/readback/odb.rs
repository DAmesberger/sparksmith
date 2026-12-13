//! Mandatory ODB++ v8.1 read-back parity check: unpacks `{stem}-odb.tgz` via
//! `sparksmith_fabcheck::odb`, parses the ODB++ tree, and verifies 100% parity
//! for copper, solder mask, solder paste, silkscreen, board profile, drills,
//! EDA nets, components, and (when panelized) native Step-and-Repeat `panel`
//! step against the design snapshot.
use super::oracle::{self, DesignHole};
use super::{Fallible, MOST, Reading, image};
use crate::fabrication::assembly::{self, PlacementConvention};
use crate::fabrication::odb as writer;
use crate::fabrication::panel::{ResolvedPanel, VScoreLine};
use crate::geometry::Point;
use crate::model::Layer;
use i_overlay::core::overlay_rule::OverlayRule;
use sparksmith_fabcheck::drills::{self, DrillHit, Feature as DrillFeature};
use sparksmith_fabcheck::odb::{self, OdbArchive, OdbFeature, OdbLayer, OdbStep};
use sparksmith_fabcheck::{outline, polygons};
use std::collections::{BTreeMap, BTreeSet};

const PROFILE_MM: f64 = 0.0005;
const HIT_MM: f64 = 0.001;
const COMP_MM: f64 = 0.002;
const COMP_DEG: f64 = 0.01;

pub(super) fn check(r: &mut Reading<'_, '_>) -> Fallible<()> {
    let name = r.name("odb.tgz");
    let Some(bytes) = r.bytes(&name, true) else {
        return Ok(());
    };
    let archive = match odb::parse_tgz(bytes) {
        Ok(a) => a,
        Err(e) => {
            r.unreadable(&name, &e.to_string());
            return Ok(());
        }
    };
    check_archive(r, &name, &archive)
}

/// Verify a parsed [`OdbArchive`] against `r.project` and `r.identity`.
pub(super) fn check_archive(
    r: &mut Reading<'_, '_>,
    name: &str,
    archive: &OdbArchive,
) -> Fallible<()> {
    // 1. Version, units & release identity
    if archive.info.version_major != 8 || archive.info.version_minor != 1 {
        r.say(
            name,
            None,
            &format!(
                "ODB++ version {}.{}",
                archive.info.version_major, archive.info.version_minor
            ),
            "ODB++ version 8.1",
        );
    }
    if archive.info.units != "MM" {
        r.say(name, None, &format!("units {}", archive.info.units), "MM");
    }
    if archive.info.project_name != r.identity.name
        || archive.info.project_guid != r.identity.guid
        || archive.info.project_revision != r.identity.revision
    {
        r.say(
            name,
            None,
            &format!(
                "project {},{},{}",
                archive.info.project_name, archive.info.project_guid, archive.info.project_revision
            ),
            &format!(
                "{},{},{}",
                r.identity.name, r.identity.guid, r.identity.revision
            ),
        );
    }

    // 2. Unit `pcb` step
    let Some(pcb) = archive.steps.get("pcb") else {
        r.say(name, None, "no pcb step", "step pcb");
        return Ok(());
    };
    check_unit_profile(r, name, pcb);
    check_unit_copper(r, name, pcb)?;
    check_unit_mask_paste_silk(r, name, pcb)?;
    check_unit_drills(r, name, pcb)?;
    check_unit_eda_and_components(r, name, pcb)?;

    // 3. Optional `panel` Step-and-Repeat verification
    if let Some(panel_spec) = &r.project.production.panel {
        let resolved = ResolvedPanel::resolve(r.project, panel_spec)
            .map_err(|e| format!("panel resolve: {e}"))?;
        let Some(panel_step) = archive.steps.get("panel") else {
            r.say(name, None, "no panel step", "step panel with STEP-REPEAT");
            return Ok(());
        };
        check_panel_step(r, name, panel_step, &resolved)?;
    }
    Ok(())
}

fn check_unit_profile(r: &mut Reading<'_, '_>, name: &str, pcb: &OdbStep) {
    let drawn = odb::profile_contours(pcb);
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
        r.say(name, None, "no ODB++ profile contour", "a board outline");
    }
}

fn check_unit_copper(r: &mut Reading<'_, '_>, name: &str, pcb: &OdbStep) -> Fallible<()> {
    for layer in r.project.stackup.layers() {
        let lyr_name = writer::copper_layer_name(r.project, layer);
        let label = format!("{name}:{lyr_name}");
        let Some(odb_layer) = pcb.layers.get(&lyr_name) else {
            r.say(&label, None, "missing copper layer", &lyr_name);
            continue;
        };
        if !r.going(&label) {
            return Ok(());
        }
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
        let written = match odb::render_layer_polygons(odb_layer) {
            Ok(s) => s,
            Err(e) => {
                r.unreadable(&label, &e.to_string());
                continue;
            }
        };
        let what = |p: Point| {
            prims
                .iter()
                .find(|prim| prim.excess(p) <= 0.0)
                .map_or_else(|| "a fill".to_owned(), |prim| prim.what.clone())
        };
        let wrong = image::compare(&written, &design, what, MOST)?;
        r.wrong(&label, wrong, "ODB++ copper");
    }
    Ok(())
}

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

fn check_unit_mask_paste_silk(r: &mut Reading<'_, '_>, name: &str, pcb: &OdbStep) -> Fallible<()> {
    let stack = &r.project.stackup;
    for (side, mask_name, paste_name, silk_name, masked, printed) in [
        (
            Layer::Top,
            "smt",
            "spt",
            "sst",
            stack.mask_top,
            stack.silkscreen_top,
        ),
        (
            Layer::Bottom,
            "smb",
            "spb",
            "ssb",
            stack.mask_bottom,
            stack.silkscreen_bottom,
        ),
    ] {
        if masked {
            let label = format!("{name}:{mask_name}");
            let design_prims = oracle::mask(r.project, side);
            let design = prims_to_shapes(&design_prims)?;
            match pcb.layers.get(mask_name) {
                Some(odb_layer) => {
                    let written = odb::render_layer_polygons(odb_layer)?;
                    let wrong = image::compare(&written, &design, |_| "mask opening".into(), MOST)?;
                    r.wrong(&label, wrong, "ODB++ mask opening");
                }
                None => r.say(&label, None, "missing mask layer", mask_name),
            }
        }
        // Solder paste
        let paste_prims = oracle::paste(r.project, side)?;
        let paste_design = prims_to_shapes(&paste_prims)?;
        let paste_label = format!("{name}:{paste_name}");
        match pcb.layers.get(paste_name) {
            Some(odb_layer) => {
                let written = odb::render_layer_polygons(odb_layer)?;
                let wrong = image::compare(&written, &paste_design, |_| "paste".into(), MOST)?;
                r.wrong(&paste_label, wrong, "ODB++ paste");
            }
            None if !paste_design.is_empty() => {
                r.say(&paste_label, None, "missing paste layer", paste_name);
            }
            None => {}
        }
        // Silkscreen
        if printed {
            let mut inks = oracle::silkscreen(r.project, side)?;
            inks.extend(oracle::lettering(r.project, side));
            let mut silk_design = polygons::Shapes::new();
            for ink in &inks {
                silk_design.extend(image::ink(ink)?);
            }
            let silk_label = format!("{name}:{silk_name}");
            match pcb.layers.get(silk_name) {
                Some(odb_layer) => {
                    let written = odb::render_layer_polygons(odb_layer)?;
                    let wrong = image::compare(&written, &silk_design, |_| "silk".into(), MOST)?;
                    r.wrong(&silk_label, wrong, "ODB++ silkscreen");
                }
                None if !silk_design.is_empty() => {
                    r.say(&silk_label, None, "missing silkscreen layer", silk_name);
                }
                None => {}
            }
        }
    }
    Ok(())
}

fn check_unit_drills(r: &mut Reading<'_, '_>, name: &str, pcb: &OdbStep) -> Fallible<()> {
    let holes = oracle::holes(r.project)?;
    let allowance = r.project.rules.profile.as_ref().map(|p| &p.drill_files);
    let has_non_through = crate::fabrication::drill::has_non_through_vias(r.project);
    let stack = r.project.stackup.layers();
    let layer_count = stack.len();
    let mut groups: Vec<(bool, String, Vec<&DesignHole>)> = Vec::new();
    if !has_non_through {
        groups.push((
            true,
            "drill_pth".into(),
            holes.iter().filter(|h| h.plated).collect(),
        ));
        groups.push((
            false,
            "drill_npth".into(),
            holes.iter().filter(|h| !h.plated).collect(),
        ));
    } else {
        use crate::fabrication::drill::DrillSpanPair;
        let mut pth = Vec::new();
        let mut npth = Vec::new();
        let mut by_pair: BTreeMap<DrillSpanPair, Vec<&DesignHole>> = BTreeMap::new();
        for h in &holes {
            if !h.plated {
                npth.push(h);
                continue;
            }
            let pair = DrillSpanPair::of(h.span, &stack).unwrap_or(DrillSpanPair {
                lo: 0,
                hi: layer_count.saturating_sub(1),
                microvia: false,
            });
            if pair.is_through(layer_count) {
                pth.push(h);
            } else {
                by_pair.entry(pair).or_default().push(h);
            }
        }
        groups.push((true, "drill_pth".into(), pth));
        groups.push((false, "drill_npth".into(), npth));
        for (pair, pair_holes) in by_pair {
            groups.push((true, pair.odb_layer_name(layer_count), pair_holes));
        }
    }
    for (plated, lyr_name, design) in groups {
        let label = format!("{name}:{lyr_name}");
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
        let Some(odb_layer) = pcb.layers.get(&lyr_name) else {
            if !wanted.is_empty() {
                r.say(&label, None, "missing drill layer", &lyr_name);
            }
            continue;
        };
        let written = odb::drill_hits(odb_layer)?;
        let diff = drills::pair(&written, &wanted, HIT_MM);
        for hit in diff.unmatched_a.iter().take(MOST) {
            r.say(
                &label,
                Some(hit_point(hit)),
                &format!("ODB++ drill {:.3} mm", hit.diameter),
                "no such hole",
            );
        }
        for hit in diff.unmatched_b.iter().take(MOST) {
            r.say(
                &label,
                Some(hit_point(hit)),
                "no such hole",
                &format!("ODB++ drill {:.3} mm", hit.diameter),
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

fn sanitize_token(s: &str) -> String {
    let cleaned: String = s
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.' | '+' | '/') {
                c
            } else {
                '_'
            }
        })
        .collect();
    if cleaned.is_empty() {
        "UNNAMED".into()
    } else {
        cleaned
    }
}

fn check_unit_eda_and_components(
    r: &mut Reading<'_, '_>,
    name: &str,
    pcb: &OdbStep,
) -> Fallible<()> {
    // EDA nets parity
    let eda_label = format!("{name}:eda/data");
    match &pcb.eda {
        None => r.say(
            &eda_label,
            None,
            "missing eda/data",
            "EDA netlist and packages",
        ),
        Some(eda) => {
            let written_nets: BTreeSet<&str> = eda.nets.iter().map(|n| n.name.as_str()).collect();
            for net in &r.project.nets {
                let expected = sanitize_token(&net.name);
                if !written_nets.contains(expected.as_str()) {
                    r.say(
                        &eda_label,
                        None,
                        "missing net",
                        &format!("net '{expected}'"),
                    );
                }
            }
        }
    }

    // Components parity
    let rows = assembly::rows(r.project, &PlacementConvention::default())
        .map_err(|e| format!("assembly rows: {e}"))?;
    let mut written_by_key: BTreeMap<(Layer, String), (Point, f64)> = BTreeMap::new();
    for c in &pcb.components_top {
        written_by_key.insert((Layer::Top, c.name.clone()), ([c.x, c.y], c.rotation));
    }
    for c in &pcb.components_bot {
        written_by_key.insert((Layer::Bottom, c.name.clone()), ([c.x, c.y], c.rotation));
    }
    let comp_label = format!("{name}:components");
    let mut matched = BTreeSet::new();
    for row in &rows {
        let key = (row.side, sanitize_token(&row.designator));
        match written_by_key.get(&key) {
            None => r.say(
                &comp_label,
                Some([row.x, row.y]),
                "no such component",
                &format!(
                    "{} ({})",
                    key.1,
                    match row.side {
                        Layer::Top => "top",
                        Layer::Bottom => "bottom",
                    }
                ),
            ),
            Some(&(pos, rot)) => {
                matched.insert(key.clone());
                let dist = (pos[0] - row.x).hypot(pos[1] - row.y);
                let drot = ((rot - row.rotation_deg + 540.0).rem_euclid(360.0) - 180.0).abs();
                if dist > COMP_MM || drot > COMP_DEG {
                    r.say(
                        &comp_label,
                        Some(pos),
                        &format!("{} at ({:.3}, {:.3}) rot {:.2}", key.1, pos[0], pos[1], rot),
                        &format!(
                            "{} at ({:.3}, {:.3}) rot {:.2}",
                            key.1, row.x, row.y, row.rotation_deg
                        ),
                    );
                }
            }
        }
    }
    for (key, (pos, _)) in &written_by_key {
        if !matched.contains(key) {
            r.say(
                &comp_label,
                Some(*pos),
                &format!("extra component {}", key.1),
                "no such component",
            );
        }
    }
    Ok(())
}

fn check_panel_step(
    r: &mut Reading<'_, '_>,
    name: &str,
    panel_step: &OdbStep,
    resolved: &ResolvedPanel,
) -> Fallible<()> {
    let label = format!("{name}:panel");

    // 1. Expand STEP-REPEAT entries and verify exact parity with `resolved.slots`.
    let mut expanded: Vec<(Point, u16)> = Vec::new();
    for sr in &panel_step.header.step_repeats {
        if sr.name != "pcb" {
            r.say(
                &label,
                None,
                &format!("STEP-REPEAT referencing '{}'", sr.name),
                "STEP-REPEAT referencing 'pcb'",
            );
            continue;
        }
        let ccw_rot = ((360.0 - sr.angle).rem_euclid(360.0).round() as u16) % 360;
        for ry in 0..sr.ny {
            for rx in 0..sr.nx {
                expanded.push((
                    [sr.x + f64::from(rx) * sr.dx, sr.y + f64::from(ry) * sr.dy],
                    ccw_rot,
                ));
            }
        }
    }
    if expanded.len() != resolved.slots.len() {
        r.say(
            &label,
            None,
            &format!("{} STEP-REPEAT instances", expanded.len()),
            &format!("{} panel slots", resolved.slots.len()),
        );
    } else {
        let mut used = vec![false; expanded.len()];
        for slot in &resolved.slots {
            let found = expanded.iter().enumerate().find(|(i, (pos, rot))| {
                !used[*i]
                    && *rot == slot.rotation_deg % 360
                    && (pos[0] - slot.transform.translate[0])
                        .hypot(pos[1] - slot.transform.translate[1])
                        < 0.005
            });
            match found {
                Some((i, _)) => used[i] = true,
                None => r.say(
                    &label,
                    Some(slot.transform.translate),
                    "missing STEP-REPEAT slot",
                    &format!("slot {} at rot {}", slot.label, slot.rotation_deg),
                ),
            }
        }
    }

    // 2. Panel NPTH drills (tooling + mouse-bite)
    let mut expected_npth = Vec::new();
    for h in resolved
        .tooling_holes
        .iter()
        .chain(resolved.mouse_bite_holes.iter())
    {
        if let crate::fabrication::HoleFeature::Round { at, diameter } = h.feature {
            expected_npth.push(DrillHit {
                feature: DrillFeature::Round { at },
                diameter,
            });
        }
    }
    if !expected_npth.is_empty() {
        match panel_step.layers.get("drill_npth") {
            None => r.say(
                &label,
                None,
                "missing panel drill_npth",
                "panel NPTH drills",
            ),
            Some(lyr) => {
                let written = odb::drill_hits(lyr)?;
                let diff = drills::pair(&written, &expected_npth, HIT_MM);
                if !diff.passes() {
                    r.say(
                        &label,
                        None,
                        &format!(
                            "{} panel NPTH drills ({} matched)",
                            diff.hits_a, diff.matched
                        ),
                        &format!("{} expected panel NPTH drills", diff.hits_b),
                    );
                }
            }
        }
    }

    // 3. Panel V-score lines
    if !resolved.vscores.is_empty() {
        match panel_step.layers.get("vscore") {
            None => r.say(&label, None, "missing panel vscore layer", "V-score lines"),
            Some(lyr) => check_vscore_layer(r, &label, lyr, &resolved.vscores),
        }
    }

    Ok(())
}

fn check_vscore_layer(
    r: &mut Reading<'_, '_>,
    label: &str,
    lyr: &OdbLayer,
    expected: &[VScoreLine],
) {
    let written: Vec<(Point, Point)> = lyr
        .features
        .iter()
        .filter_map(|f| match *f {
            OdbFeature::Line { from, to, .. } => Some((from, to)),
            _ => None,
        })
        .collect();
    if written.len() != expected.len() {
        r.say(
            label,
            None,
            &format!("{} V-score lines", written.len()),
            &format!("{} V-score lines", expected.len()),
        );
        return;
    }
    for exp in expected {
        let matched = written.iter().any(|(a, b)| {
            let fwd = (a[0] - exp.from[0]).hypot(a[1] - exp.from[1]) < 0.01
                && (b[0] - exp.to[0]).hypot(b[1] - exp.to[1]) < 0.01;
            let rev = (a[0] - exp.to[0]).hypot(a[1] - exp.to[1]) < 0.01
                && (b[0] - exp.from[0]).hypot(b[1] - exp.from[1]) < 0.01;
            fwd || rev
        });
        if !matched {
            r.say(
                label,
                Some(exp.from),
                "missing V-score line",
                "expected panel V-score line",
            );
        }
    }
}
