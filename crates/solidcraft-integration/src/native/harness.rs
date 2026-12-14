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

fn build_anchors(pts: &[[f64; 3]], od_mm: f64) -> Vec<Value> {
    let n = pts.len();
    let preferred_r = (od_mm * 1.5).max(1.0);
    let min_safe_r = od_mm * 0.55;
    let mut anchors = Vec::with_capacity(n);

    for i in 0..n {
        if i == 0 || i + 1 == n {
            anchors.push(json!({
                "occurrence": "root",
                "point": pts[i],
            }));
            continue;
        }
        let prev = pts[i - 1];
        let curr = pts[i];
        let next = pts[i + 1];
        let d_prev = dist3(prev, curr);
        let d_next = dist3(curr, next);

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
        let cos_turn =
            (v_in[0] * v_out[0] + v_in[1] * v_out[1] + v_in[2] * v_out[2]).clamp(-1.0, 1.0);
        // Round genuine corners (not collinear and not 180° hairpin reversals)
        // with a bend radius that strictly fits both adjacent spans and exceeds
        // the cable's half-diameter so the swept tube never self-intersects.
        let half_turn = (cos_turn.acos() * 0.5).max(1e-6);
        let tan_half = half_turn.tan();
        let max_r_by_span = if tan_half > 1e-4 {
            (d_prev.min(d_next) * 0.42) / tan_half
        } else {
            0.0
        };
        let bend_r = preferred_r.min(max_r_by_span);
        if cos_turn < 0.999 && cos_turn > -0.98 && bend_r > min_safe_r {
            anchors.push(json!({
                "occurrence": "root",
                "point": curr,
                "round": true,
                "radius": bend_r,
            }));
        } else {
            anchors.push(json!({
                "occurrence": "root",
                "point": curr,
            }));
        }
    }
    anchors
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
}
