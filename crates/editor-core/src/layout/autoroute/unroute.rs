//! `layout.unroute`: remove unlocked routed copper (tracks and vias) for named
//! nets, a differential pair, explicit ids, or the whole board, keeping locked
//! copper intact, as one undo step.
use crate::diagnostics::{Error, Result};
use crate::ids::Id;
use crate::layout::several::Objects;
use crate::model::{CopperLayer, Project, Via};
use crate::rules::signal::DiffPairId;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;

/// `layout.unroute`: remove unlocked routed tracks and vias cleanly as one undo
/// step, leaving locked copper untouched.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct UnrouteRequest {
    /// Nets whose unlocked tracks and vias to remove.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub nets: Vec<Id>,
    /// Differential pair whose unlocked tracks and vias to remove.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pair: Option<DiffPairId>,
    /// Specific unlocked track ids to remove.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tracks: Vec<Id>,
    /// Specific unlocked via ids to remove.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub vias: Vec<Id>,
    /// Remove all unlocked tracks and vias on the board.
    #[serde(default)]
    pub all: bool,
}

/// Summary returned by `layout.unroute`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct UnrouteReport {
    pub tracks_removed: usize,
    pub vias_removed: usize,
    pub locked_kept: usize,
}

/// True when `via` is a standalone plane-to-plane stitching via: its span
/// joins at least two distinct copper layers on which `via.net` owns a
/// plane/pour fill geometrically covering `via.position`, and no track of
/// `via.net` starts or ends at `via.position`.
pub fn is_plane_stitching_via(project: &Project, via: &Via) -> bool {
    let stack_layers = project.stackup.layers();
    let mut covered: BTreeSet<CopperLayer> = BTreeSet::new();
    let via_pos = via.position_mm();
    for fill in &project.fills {
        if fill.net == Some(via.net)
            && via.on(fill.layer, &stack_layers)
            && super::connect::fill_covers_point(project, fill, via_pos)
        {
            covered.insert(fill.layer);
        }
    }
    if covered.len() < 2 {
        return false;
    }
    let tol = (via.diameter_mm() * 0.5).max(0.05) + 0.05;
    !project.tracks.iter().any(|t| {
        t.net == via.net
            && (crate::geometry::distance(t.start_mm(), via_pos) <= tol
                || crate::geometry::distance(t.end_mm(), via_pos) <= tol)
    })
}

/// Pure planning form of `layout.unroute`: returns the unlocked tracks and vias
/// to delete via `layout.delete_objects` (one undo step) and the summary report.
pub fn plan(project: &Project, request: &UnrouteRequest) -> Result<(Objects, UnrouteReport)> {
    plan_inner(project, request, false)
}

/// Like [`plan`], but preserves standalone plane-to-plane stitching vias
/// (identified by [`is_plane_stitching_via`]) unless explicitly named in
/// `request.vias`. Used by whole-board reroutes (`rip_up_existing`) so
/// intentional perimeter/pour GND stitching rings are never stripped.
pub fn plan_preserving_stitching(
    project: &Project,
    request: &UnrouteRequest,
) -> Result<(Objects, UnrouteReport)> {
    plan_inner(project, request, true)
}

fn plan_inner(
    project: &Project,
    request: &UnrouteRequest,
    preserve_stitching: bool,
) -> Result<(Objects, UnrouteReport)> {
    if !request.all
        && request.nets.is_empty()
        && request.pair.is_none()
        && request.tracks.is_empty()
        && request.vias.is_empty()
    {
        return Err(Error::Invalid(
            "layout.unroute: specify nets, pair, tracks, vias, or all=true".into(),
        ));
    }

    let mut target_nets: BTreeSet<Id> = BTreeSet::new();
    for &net in &request.nets {
        if project.net(net).is_none() {
            return Err(Error::NotFound(format!(
                "layout.unroute: unknown net {net}"
            )));
        }
        target_nets.insert(net);
    }
    if let Some(pair_id) = request.pair {
        let pair = project.rules.diff_pair(pair_id).ok_or_else(|| {
            Error::NotFound("diff_pair.missing: that pair no longer exists".into())
        })?;
        target_nets.insert(pair.positive);
        target_nets.insert(pair.negative);
    }

    let target_tracks: BTreeSet<Id> = request.tracks.iter().copied().collect();
    let target_vias: BTreeSet<Id> = request.vias.iter().copied().collect();

    let mut objects = Objects::default();
    let mut locked_kept = 0usize;

    for t in &project.tracks {
        let selected = request.all || target_nets.contains(&t.net) || target_tracks.contains(&t.id);
        if !selected {
            continue;
        }
        if t.locked {
            locked_kept += 1;
        } else {
            objects.tracks.push(t.id);
        }
    }

    for v in &project.vias {
        let explicit = target_vias.contains(&v.id);
        let selected = request.all || target_nets.contains(&v.net) || explicit;
        if !selected {
            continue;
        }
        if v.locked {
            locked_kept += 1;
        } else if preserve_stitching && !explicit && is_plane_stitching_via(project, v) {
            continue;
        } else {
            objects.vias.push(v.id);
        }
    }

    let report = UnrouteReport {
        tracks_removed: objects.tracks.len(),
        vias_removed: objects.vias.len(),
        locked_kept,
    };
    Ok((objects, report))
}

pub fn apply(project: &mut Project, request: &UnrouteRequest) -> Result<UnrouteReport> {
    let (objects, report) = plan(project, request)?;
    if !objects.tracks.is_empty() || !objects.vias.is_empty() {
        crate::layout::several::delete(project, &objects)?;
    }
    Ok(report)
}

pub fn apply_preserving_stitching(
    project: &mut Project,
    request: &UnrouteRequest,
) -> Result<UnrouteReport> {
    let (objects, report) = plan_preserving_stitching(project, request)?;
    if !objects.tracks.is_empty() || !objects.vias.is_empty() {
        crate::layout::several::delete(project, &objects)?;
    }
    Ok(report)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::library::{Outline, Segment};
    use crate::model::fill::{FillRegion, FillSettings};
    use crate::model::{Fill, Track, ViaFill, ViaSpan, ViaTenting};
    use crate::units::{Nm, PointNm};

    fn pt(p: [f64; 2]) -> PointNm {
        PointNm::from_mm_f64_rounded(p).unwrap_or_default()
    }

    fn board_fill(id: Id, net: Id, layer: CopperLayer) -> Fill {
        Fill {
            id,
            name: String::new(),
            net: Some(net),
            layer,
            region: FillRegion::Board,
            outline: Outline {
                start: pt([0.0, 0.0]),
                segments: vec![
                    Segment::Line {
                        to: pt([40.0, 0.0]),
                    },
                    Segment::Line {
                        to: pt([40.0, 40.0]),
                    },
                    Segment::Line {
                        to: pt([0.0, 40.0]),
                    },
                    Segment::Line { to: pt([0.0, 0.0]) },
                ],
            },
            priority: 0,
            settings: FillSettings::default(),
            locked: false,
            computed: None,
        }
    }

    fn via(id: Id, net: Id, position: [f64; 2]) -> Via {
        Via {
            id,
            net,
            position: pt(position),
            drill_nm: Nm::from_mm_f64_rounded(0.3).unwrap_or_default(),
            diameter_nm: Nm::from_mm_f64_rounded(0.6).unwrap_or_default(),
            span: ViaSpan::Through,
            tenting: ViaTenting::Both,
            fill: ViaFill::None,
            backdrill: None,
            locked: false,
        }
    }

    #[test]
    fn preserves_standalone_plane_stitching_vias_on_reroute() -> Result<()> {
        let mut p = crate::Engine::demo()?.project().clone();
        p.tracks.clear();
        p.vias.clear();
        p.fills.clear();
        let gnd = p.nets.first().map_or(1, |n| n.id);
        let sig = p.nets.get(1).map_or(gnd + 1, |n| n.id);
        let alloc = |proj: &mut Project| {
            let id = proj.next_id;
            proj.next_id += 1;
            id
        };
        let f_top = alloc(&mut p);
        let f_bot = alloc(&mut p);
        let v_stitch = alloc(&mut p);
        let v_attached = alloc(&mut p);
        let v_sig = alloc(&mut p);
        let t_gnd = alloc(&mut p);
        // Two board-wide GND pours on Top and Bottom.
        p.fills.push(board_fill(f_top, gnd, CopperLayer::Top));
        p.fills.push(board_fill(f_bot, gnd, CopperLayer::Bottom));
        // 1. Standalone GND stitching via -> MUST be preserved.
        p.vias.push(via(v_stitch, gnd, [2.0, 2.0]));
        // 2. GND via attached to a track -> MUST be removed with the track.
        p.vias.push(via(v_attached, gnd, [10.0, 10.0]));
        p.tracks.push(Track {
            id: t_gnd,
            net: gnd,
            start: pt([10.0, 10.0]),
            end: pt([14.0, 10.0]),
            width_nm: Nm::from_mm_f64_rounded(0.25)?,
            layer: CopperLayer::Top,
            arc: None,
            teardrop: None,
            locked: false,
        });
        // 3. Signal via (no pours on `sig`) -> MUST be removed.
        p.vias.push(via(v_sig, sig, [15.0, 15.0]));

        assert!(is_plane_stitching_via(&p, &p.vias[0]));
        assert!(!is_plane_stitching_via(&p, &p.vias[1]));
        assert!(!is_plane_stitching_via(&p, &p.vias[2]));

        let mut p_keep = p.clone();
        let rep = apply_preserving_stitching(
            &mut p_keep,
            &UnrouteRequest {
                all: true,
                ..Default::default()
            },
        )?;
        assert_eq!(rep.tracks_removed, 1);
        assert_eq!(rep.vias_removed, 2);
        assert_eq!(p_keep.vias.len(), 1);
        assert_eq!(p_keep.vias[0].id, v_stitch);

        // Plain `apply` (explicit `layout.unroute { all: true }`) still removes all unlocked vias.
        let mut p_all = p.clone();
        apply(
            &mut p_all,
            &UnrouteRequest {
                all: true,
                ..Default::default()
            },
        )?;
        assert!(p_all.vias.is_empty());

        // Drawn outer-layer pours (typical 2L KiCad board) ALSO count as
        // plane-to-plane stitching targets when covering the via on >= 2 layers.
        let mut p_drawn = p.clone();
        for f in &mut p_drawn.fills {
            f.region = FillRegion::Drawn;
        }
        assert!(is_plane_stitching_via(&p_drawn, &p_drawn.vias[0]));

        // Single-layer pour net via is NOT a plane-to-plane stitching via.
        p.fills
            .retain(|f| f.layer == CopperLayer::Top && f.region == FillRegion::Board);
        assert!(!is_plane_stitching_via(&p, &p.vias[0]));
        Ok(())
    }
}
