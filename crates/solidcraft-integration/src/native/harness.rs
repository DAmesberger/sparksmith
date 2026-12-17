//! Native SolidCraft `CableRoute` + `CableBody` wire-harness emitters.
//!
//! Accepts plain [`WireHarnessScSpec`] structs (zero dependency on
//! `sparksmith-assembly`) and emits first-class parametric SolidCraft
//! `route.create` + `route.body` features in the root assembly of a `.sc`
//! document.

use super::{Native, id};
use crate::{Error, Result};
use serde_json::{Value, json};

/// Plain wire-harness specification in assembly-frame millimetres (Z-up) for
/// emitting native SolidCraft `CableRoute` + `CableBody` features.
#[derive(Clone, Debug, PartialEq)]
pub struct WireHarnessScSpec {
    pub id: String,
    pub label: String,
    /// Ordered 3D centreline waypoints in assembly millimetres (at least 2).
    pub waypoints_mm: Vec<[f64; 3]>,
    /// Cable bundle outside diameter in millimetres (`> 0`).
    pub bundle_diameter_mm: f64,
}

/// Identifiers of one native SolidCraft wire harness created by
/// [`add_wire_harnesses_to_doc`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WireHarnessScCreated {
    pub id: String,
    pub route_id: u64,
    pub feature_id: u64,
    pub body_name: String,
}

/// Minimum spacing (mm) between consecutive waypoints; closer duplicates are
/// merged before building SolidCraft route anchors.
const MIN_SPAN_MM: f64 = 1e-3;

/// Maximum anchors SolidCraft's `route.create` accepts per route.
const MAX_ROUTE_ANCHORS: usize = 64;

/// Emit native SolidCraft `CableRoute` + `CableBody` features into `native`'s
/// root assembly for each wire harness in `harnesses`.
pub fn add_wire_harnesses_to_doc(
    native: &mut Native,
    harnesses: &[WireHarnessScSpec],
) -> Result<Vec<WireHarnessScCreated>> {
    if harnesses.is_empty() {
        return Ok(Vec::new());
    }
    native.activate_root()?;
    let mut created = Vec::with_capacity(harnesses.len());

    for (idx, harness) in harnesses.iter().enumerate() {
        if !harness.bundle_diameter_mm.is_finite() || harness.bundle_diameter_mm <= 0.0 {
            return Err(Error::Invalid(format!(
                "wire harness `{}` bundle_diameter_mm must be finite and > 0",
                harness.id
            )));
        }

        let pts = clean_waypoints(&harness.waypoints_mm)?;
        let anchors = build_anchors(&pts, harness.bundle_diameter_mm);

        let route_name = if harness.label.trim().is_empty() {
            format!("Harness {}", idx + 1)
        } else {
            harness.label.trim().to_owned()
        };
        let create_reply = native.call(
            "route.create",
            json!({
                "name": route_name,
                "od": harness.bundle_diameter_mm,
                "anchors": anchors,
            }),
        )?;
        let route_id = id(&create_reply, "route")?;

        let body_name = sanitize_body_name(&harness.id, &route_name, idx);
        let feature_name = format!("Cable {body_name}");
        let body_reply = native.call(
            "route.body",
            json!({
                "route": route_id,
                "name": feature_name,
                "body_name": body_name,
            }),
        )?;
        let feature_id = id(&body_reply, "feature")?;

        created.push(WireHarnessScCreated {
            id: harness.id.clone(),
            route_id,
            feature_id,
            body_name,
        });
    }

    Ok(created)
}

/// Build a standalone native SolidCraft `.sc` document containing native
/// `CableRoute` + `CableBody` features for `harnesses`, verifying clean
/// SolidCraft kernel evaluation.
pub fn export_wire_harness_sc(name: &str, harnesses: &[WireHarnessScSpec]) -> Result<Native> {
    let mut native = Native::new(name)?;
    let _ = add_wire_harnesses_to_doc(&mut native, harnesses)?;
    if let Some(error) = native.evaluation_error() {
        return Err(Error::Verification(format!(
            "wire harness .sc evaluation failed: {error}"
        )));
    }
    Ok(native)
}

fn clean_waypoints(raw: &[[f64; 3]]) -> Result<Vec<[f64; 3]>> {
    let mut cleaned: Vec<[f64; 3]> = Vec::with_capacity(raw.len());
    for &p in raw {
        if !p.iter().all(|v| v.is_finite()) {
            return Err(Error::Invalid(
                "wire harness waypoint coordinates must be finite".into(),
            ));
        }
        let keep = cleaned
            .last()
            .is_none_or(|prev| dist3(*prev, p) > MIN_SPAN_MM);
        if keep {
            cleaned.push(p);
        }
    }
    if cleaned.len() < 2 {
        return Err(Error::Invalid(
            "wire harness requires at least 2 distinct waypoints".into(),
        ));
    }
    if cleaned.len() > MAX_ROUTE_ANCHORS {
        // Uniformly decimate interior points while preserving exact endpoints.
        let last_idx = cleaned.len() - 1;
        let mut sampled = Vec::with_capacity(MAX_ROUTE_ANCHORS);
        for k in 0..MAX_ROUTE_ANCHORS {
            let src = (k * last_idx) / (MAX_ROUTE_ANCHORS - 1);
            sampled.push(cleaned[src]);
        }
        return Ok(sampled);
    }
    Ok(cleaned)
}

fn build_anchors(raw_pts: &[[f64; 3]], od_mm: f64) -> Vec<Value> {
    let preferred_r = (od_mm * 1.5).max(1.0);
    // Keep bend radius strictly above half the cable OD so the swept circular
    // section never self-intersects on the inner side of a bend.
    let min_safe_r = (od_mm * 0.55).max(0.05);
    let mut pts: Vec<[f64; 3]> = raw_pts.to_vec();

    // SolidCraft's `route.body` refuses any unrounded interior anchor whose
    // turn exceeds 1e-9 rad, and refuses rounded corners whose tangent trims
    // exceed the span between consecutive anchors. Iteratively prune
    // collinear/hairpin/over-tight interior anchors (always preserving the
    // exact first and last endpoints) until every surviving interior anchor
    // carries a valid `"round": true, "radius": r` that strictly fits all
    // spans and exceeds `min_safe_r`.
    let radii: Vec<Option<f64>> = loop {
        // 1. Drop consecutive near-coincident interior points.
        let mut deduped: Vec<[f64; 3]> = Vec::with_capacity(pts.len());
        for (idx, &p) in pts.iter().enumerate() {
            let is_last = idx + 1 == pts.len();
            if is_last {
                if let Some(prev) = deduped.last()
                    && dist3(*prev, p) <= MIN_SPAN_MM
                    && deduped.len() > 1
                {
                    deduped.pop();
                }
                deduped.push(p);
            } else if deduped
                .last()
                .is_none_or(|prev| dist3(*prev, p) > MIN_SPAN_MM)
            {
                deduped.push(p);
            }
        }
        pts = deduped;
        if pts.len() <= 2 {
            break vec![None; pts.len()];
        }

        // 2. Drop collinear (< 0.06°) or hairpin-reversal (> 164°) interior points.
        let mut pruned_degenerate = false;
        let mut filtered = Vec::with_capacity(pts.len());
        filtered.push(pts[0]);
        for i in 1..pts.len() - 1 {
            let prev = *filtered.last().unwrap_or(&pts[0]);
            let curr = pts[i];
            let next = pts[i + 1];
            let d_prev = dist3(prev, curr);
            let d_next = dist3(curr, next);
            if d_prev <= MIN_SPAN_MM || d_next <= MIN_SPAN_MM {
                pruned_degenerate = true;
                continue;
            }
            let cos_turn = corner_cos_turn(prev, curr, next);
            if !(-0.96..=0.999_999).contains(&cos_turn) {
                pruned_degenerate = true;
                continue;
            }
            filtered.push(curr);
        }
        filtered.push(pts[pts.len() - 1]);
        if pruned_degenerate {
            pts = filtered;
            continue;
        }

        let n = pts.len();
        let mut tan_half = vec![0.0_f64; n];
        let mut corner_r = vec![0.0_f64; n];
        for i in 1..n - 1 {
            let cos_turn = corner_cos_turn(pts[i - 1], pts[i], pts[i + 1]);
            let half_turn = (cos_turn.acos() * 0.5).clamp(1e-6, std::f64::consts::FRAC_PI_2 - 1e-4);
            tan_half[i] = half_turn.tan();
            corner_r[i] = preferred_r;
        }

        // 3. Enforce per-span tangent trim budgets (`trim_a + trim_b <= 0.85 * span_len`)
        //    so SolidCraft never hits `RoundedOutcome::Short` or `UnresolvedSpan`.
        for _ in 0..4 {
            for s in 0..n - 1 {
                let span_len = dist3(pts[s], pts[s + 1]);
                let trim_a = if s == 0 {
                    0.0
                } else {
                    corner_r[s] * tan_half[s]
                };
                let trim_b = if s + 1 == n - 1 {
                    0.0
                } else {
                    corner_r[s + 1] * tan_half[s + 1]
                };
                let total_trim = trim_a + trim_b;
                let budget = span_len * 0.85;
                if total_trim > budget && total_trim > 1e-9 {
                    let scale = budget / total_trim;
                    if s > 0 {
                        corner_r[s] *= scale;
                    }
                    if s + 1 < n - 1 {
                        corner_r[s + 1] *= scale;
                    }
                }
            }
        }

        // 4. If any interior corner cannot accommodate `min_safe_r` (e.g. a 2 mm
        //    connector exit stub with a 4.5 mm bundle OD), drop the tightest
        //    interior waypoint and re-solve while preserving exact endpoints.
        let worst = (1..n - 1)
            .filter(|&i| corner_r[i] < min_safe_r)
            .min_by(|&a, &b| corner_r[a].total_cmp(&corner_r[b]));
        if let Some(drop_idx) = worst {
            pts.remove(drop_idx);
            continue;
        }

        let mut out = vec![None; n];
        for i in 1..n - 1 {
            out[i] = Some(corner_r[i]);
        }
        break out;
    };

    let mut anchors = Vec::with_capacity(pts.len());
    for (i, pt) in pts.iter().enumerate() {
        if let Some(bend_r) = radii.get(i).copied().flatten() {
            anchors.push(json!({
                "occurrence": "root",
                "point": *pt,
                "round": true,
                "radius": bend_r,
            }));
        } else {
            anchors.push(json!({
                "occurrence": "root",
                "point": *pt,
            }));
        }
    }
    anchors
}

fn corner_cos_turn(prev: [f64; 3], curr: [f64; 3], next: [f64; 3]) -> f64 {
    let d_prev = dist3(prev, curr).max(1e-12);
    let d_next = dist3(curr, next).max(1e-12);
    let v_in = [
        (curr[0] - prev[0]) / d_prev,
        (curr[1] - prev[1]) / d_prev,
        (curr[2] - prev[2]) / d_prev,
    ];
    let v_out = [
        (next[0] - curr[0]) / d_next,
        (next[1] - curr[1]) / d_next,
        (next[2] - curr[2]) / d_next,
    ];
    (v_in[0] * v_out[0] + v_in[1] * v_out[1] + v_in[2] * v_out[2]).clamp(-1.0, 1.0)
}

fn dist3(a: [f64; 3], b: [f64; 3]) -> f64 {
    let dx = b[0] - a[0];
    let dy = b[1] - a[1];
    let dz = b[2] - a[2];
    (dx * dx + dy * dy + dz * dz).sqrt()
}

fn sanitize_body_name(id: &str, label: &str, idx: usize) -> String {
    let raw = if !id.trim().is_empty() { id } else { label };
    let cleaned: String = raw
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '_' || c == '-' {
                c
            } else {
                '_'
            }
        })
        .collect();
    let trimmed = cleaned.trim_matches('_');
    if trimmed.is_empty() {
        format!("harness_{}", idx + 1)
    } else {
        format!("harness_{trimmed}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wire_harness_emits_native_cable_route_and_cable_body_and_round_trips_sc() -> Result<()> {
        let specs = vec![
            WireHarnessScSpec {
                id: "pwr_bus".into(),
                label: "Main Power Harness".into(),
                waypoints_mm: vec![
                    [0.0, 0.0, 2.0],
                    [20.0, 0.0, 2.0],
                    [20.0, 15.0, 12.0],
                    [40.0, 15.0, 12.0],
                ],
                bundle_diameter_mm: 2.4,
            },
            WireHarnessScSpec {
                id: "can_bus".into(),
                label: "CAN Twisted Pair".into(),
                waypoints_mm: vec![[0.0, 10.0, 2.0], [35.0, 10.0, 2.0]],
                bundle_diameter_mm: 1.6,
            },
        ];

        let mut native = Native::new("Wire Harness Assembly")?;
        let created = add_wire_harnesses_to_doc(&mut native, &specs)?;
        assert_eq!(created.len(), 2);
        assert_eq!(native.evaluation_error(), None);
        assert_eq!(native.session().doc.cable_routes.len(), 2);

        // Verify SolidCraft evaluated real swept CableBody solid geometry.
        let world = native.world_state()?;
        for item in &created {
            let _body = world
                .body(&item.body_name)
                .ok_or_else(|| Error::Verification(format!("missing body {}", item.body_name)))?;
        }
        for item in &created {
            let faces = native.face_names(&item.body_name)?;
            assert!(
                !faces.is_empty(),
                "expected swept cable faces for {}",
                item.body_name
            );
        }

        // Verify .sc save + reopen preserves both CableRoute and CableBody cleanly.
        let dir = tempfile::tempdir()?;
        let sc_path = dir.path().join("harnesses.sc");
        let sc_str = sc_path
            .to_str()
            .ok_or_else(|| Error::Invalid("non-UTF8 temp path".into()))?;
        native.save_new(crate::native::files::test_file(sc_str))?;

        let reopened = Native::open(sc_str)?;
        assert_eq!(reopened.evaluation_error(), None);
        assert_eq!(reopened.session().doc.cable_routes.len(), 2);
        assert_eq!(
            reopened.session().doc.cable_routes[0].name,
            "Main Power Harness"
        );
        assert_eq!(reopened.session().doc.cable_routes[0].od, Some(2.4));

        // Verify standalone helper.
        let standalone = export_wire_harness_sc("Standalone Harness", &specs)?;
        assert_eq!(standalone.evaluation_error(), None);
        assert_eq!(standalone.session().doc.cable_routes.len(), 2);
        Ok(())
    }

    /// Arm 5B Bug B1 regression: multi-waypoint harnesses with short connector
    /// exit stubs (2 mm) + thick bundle OD (4.8 mm), shallow ~1.2° bends
    /// (`cos_turn > 0.999`), and tight intermediate waypoints must never emit
    /// unrounded turning anchors and must evaluate with 0 SolidCraft errors.
    #[test]
    fn multi_waypoint_harness_with_short_stubs_and_shallow_bends_evaluates_cleanly() -> Result<()> {
        let specs = vec![
            // Realistic ResolvedHarness polyline: 2 mm vertical exit stubs at both ends
            // plus multi-waypoint 3D trunk with a thick 4.8 mm bundle OD.
            WireHarnessScSpec {
                id: "main_harness".into(),
                label: "Main Connector Stub Harness".into(),
                waypoints_mm: vec![
                    [0.0, 0.0, 2.0],
                    [0.0, 0.0, 4.0], // 2 mm exit stub (smaller than 0.55 * 4.8 = 2.64 mm)
                    [18.0, 0.0, 14.0],
                    [18.0, 22.0, 14.0],
                    [36.0, 22.0, 4.0],
                    [36.0, 22.0, 2.0], // 2 mm entry stub
                ],
                bundle_diameter_mm: 4.8,
            },
            // Shallow ~1.2° bend (`cos_turn ~ 0.99978 > 0.999`) that previously bypassed
            // rounding and triggered SolidCraft `LaidError::Sharp`.
            WireHarnessScSpec {
                id: "shallow_bend".into(),
                label: "Shallow Bend Harness".into(),
                waypoints_mm: vec![
                    [0.0, 30.0, 2.0],
                    [20.0, 30.0, 2.0],
                    [40.0, 30.42, 2.0],
                    [60.0, 45.0, 8.0],
                ],
                bundle_diameter_mm: 2.2,
            },
            // Tight consecutive waypoints + hairpin reversal that must simplify cleanly.
            WireHarnessScSpec {
                id: "tight_zigzag".into(),
                label: "Tight Zigzag Harness".into(),
                waypoints_mm: vec![
                    [0.0, -20.0, 2.0],
                    [10.0, -20.0, 2.0],
                    [10.8, -19.5, 2.0],
                    [10.0, -19.0, 2.0],
                    [25.0, -10.0, 6.0],
                ],
                bundle_diameter_mm: 3.0,
            },
        ];

        let mut native = export_wire_harness_sc("Arm 5B Harness Regression", &specs)?;
        assert_eq!(
            native.evaluation_error(),
            None,
            "SolidCraft must evaluate all multi-waypoint harnesses with 0 errors"
        );
        assert_eq!(native.session().doc.cable_routes.len(), 3);
        let world = native.world_state()?;
        for spec in &specs {
            let body_name = format!("harness_{}", spec.id);
            assert!(
                world.body(&body_name).is_some(),
                "expected evaluated CableBody `{body_name}`"
            );
            let faces = native.face_names(&body_name)?;
            assert!(
                !faces.is_empty(),
                "expected non-empty swept faces for `{body_name}`"
            );
        }
        Ok(())
    }
}
