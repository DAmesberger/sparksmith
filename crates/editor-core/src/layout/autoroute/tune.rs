//! Slice A6: `layout.tune_pairs` — automated intra-pair skew matching and
//! inter-net `LengthGroup` tuning, prioritizing floorplan `AreaUse::Reserve`
//! polygons and accounting for `HalfPath::total()` (including `PinDelay`).
//!
//! Pure and deterministic (`BTreeMap`/`BTreeSet`, exact DRC verification on a
//! forked candidate before committing any edit).
use super::connect::diff_route_edits;
use super::floorplan::{expand_area_members, loop_polygon_mm};
use crate::diagnostics::{Error, Result};
use crate::geometry::{Point, distance, polygon_contains};
use crate::ids::Id;
use crate::layout::connectivity::CopperGraph;
use crate::layout::length::{self, path};
use crate::layout::meander::{self, ConstrainedStyle, LENGTH_TOLERANCE_MM};
use crate::layout::obstacles::Obstacles;
use crate::layout::{self, RouteEditSet, apply_routes};
use crate::model::floorplan::AreaUse;
use crate::model::{CopperLayer, Project, Track};
use crate::rules::signal::{DiffPairId, LengthGroupId};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

/// Default intra-pair skew tolerance when neither the request nor the net
/// class sets one, mm.
const DEFAULT_PAIR_SKEW_MM: f64 = 0.05;

/// Request payload for `layout.tune_pairs`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct TunePairsRequest {
    /// Specific differential pairs to skew-match. When both `pairs` and
    /// `length_groups` are empty, all pairs and all length groups on the board
    /// are tuned.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub pairs: Vec<DiffPairId>,
    /// Specific length groups to match (including member diff pairs and
    /// single-ended nets).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub length_groups: Vec<LengthGroupId>,
    /// Prioritize meandering inside floorplan `AreaUse::Reserve` polygons
    /// before using general open stretches (default `true`).
    #[serde(default = "yes")]
    pub prefer_reserve_areas: bool,
    /// When `true`, strictly restrict meanders to `AreaUse::Reserve` polygons
    /// and report `missing_room_mm` if reserve space is exhausted.
    #[serde(default)]
    pub strict_reserve_areas: bool,
    /// Optional intra-pair skew ceiling override, mm.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_skew_mm: Option<f64>,
    /// Optional meander amplitude cap, mm.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub amplitude_mm: Option<f64>,
    /// Optional meander leg spacing, mm.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub spacing_mm: Option<f64>,
    /// When `true`, compute and verify the tuning plan without mutating copper.
    #[serde(default)]
    pub dry_run: bool,
}

fn yes() -> bool {
    true
}

impl Default for TunePairsRequest {
    fn default() -> Self {
        Self {
            pairs: Vec::new(),
            length_groups: Vec::new(),
            prefer_reserve_areas: true,
            strict_reserve_areas: false,
            max_skew_mm: None,
            amplitude_mm: None,
            spacing_mm: None,
            dry_run: false,
        }
    }
}

/// Tuning outcome for one differential pair.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct TunedPairResult {
    pub pair: DiffPairId,
    pub name: String,
    pub pos_before_mm: f64,
    pub neg_before_mm: f64,
    pub pos_after_mm: f64,
    pub neg_after_mm: f64,
    pub skew_before_mm: f64,
    pub skew_after_mm: f64,
    pub target_skew_mm: f64,
    pub added_mm: f64,
    pub missing_room_mm: f64,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub used_reserve_area: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reserve_area_name: Option<String>,
    pub satisfied: bool,
}

/// Tuning outcome for one length group.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct TunedGroupResult {
    pub group: LengthGroupId,
    pub name: String,
    pub target_mm: f64,
    pub tolerance_mm: f64,
    pub max_deviation_before_mm: f64,
    pub max_deviation_after_mm: f64,
    pub missing_room_mm: f64,
    pub satisfied: bool,
}

/// Per-net stretch summary produced by `layout.tune_pairs`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct TunedNetResult {
    pub net: Id,
    pub name: String,
    pub before_mm: f64,
    pub after_mm: f64,
    pub target_mm: f64,
    pub added_mm: f64,
    pub missing_room_mm: f64,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub used_reserve_area: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reserve_area_name: Option<String>,
}

/// Structured report returned by `layout.tune_pairs`.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct TunePairsReport {
    pub tuned: bool,
    pub all_satisfied: bool,
    pub tracks_added: usize,
    pub tracks_replaced: usize,
    pub total_added_mm: f64,
    pub missing_room_mm: f64,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub pairs: Vec<TunedPairResult>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub groups: Vec<TunedGroupResult>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub nets: Vec<TunedNetResult>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub findings_new: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub summary_lines: Vec<String>,
}

/// Pure planned edit + report for `layout.tune_pairs`.
#[derive(Clone, Debug)]
pub struct TunePairsPlan {
    pub edits: RouteEditSet,
    pub report: TunePairsReport,
}

/// One resolved floorplan `AreaUse::Reserve` polygon on a copper layer.
#[derive(Clone, Debug)]
struct ReserveZone {
    layer: CopperLayer,
    area_id: Id,
    name: String,
    polygon: Vec<Point>,
    members: BTreeSet<Id>,
}

/// Resolve all floorplan `AreaUse::Reserve` polygons across all layers in
/// deterministic `(layer, area_id)` order.
fn collect_reserve_zones(project: &Project) -> Vec<ReserveZone> {
    let board = project.board();
    let mut zones = Vec::new();
    let mut layers: Vec<&crate::model::floorplan::LayerMap> =
        project.floorplan.layers.iter().collect();
    layers.sort_by_key(|m| m.layer);
    for lm in layers {
        let mut areas: Vec<&crate::model::floorplan::PlanArea> = lm.areas.iter().collect();
        areas.sort_by_key(|a| a.id);
        for area in areas {
            if !area.uses.contains(&AreaUse::Reserve) {
                continue;
            }
            if let Some(poly) = loop_polygon_mm(&board, lm, &area.boundary)
                && poly.len() >= 3
            {
                zones.push(ReserveZone {
                    layer: lm.layer,
                    area_id: area.id,
                    name: area.name.clone(),
                    polygon: poly,
                    members: expand_area_members(project, area),
                });
            }
        }
    }
    zones.sort_by(|a, b| a.layer.cmp(&b.layer).then(a.area_id.cmp(&b.area_id)));
    zones
}

/// Plan automated intra-pair skew matching and inter-net `LengthGroup` tuning
/// on a forked candidate without mutating `project`.
pub fn plan_tune_pairs(project: &Project, request: &TunePairsRequest) -> Result<TunePairsPlan> {
    project.rules.require()?;
    if let Some(skew) = request.max_skew_mm
        && (!skew.is_finite() || !(0.0..=100.0).contains(&skew))
    {
        return Err(Error::Invalid(
            "layout.tune_pairs: max_skew_mm must be between 0 and 100 mm".into(),
        ));
    }

    let tune_all = request.pairs.is_empty() && request.length_groups.is_empty();
    let target_pairs: Vec<DiffPairId> = if tune_all {
        let mut ids: Vec<DiffPairId> = project.rules.diff_pairs.iter().map(|p| p.id).collect();
        ids.sort_unstable();
        ids
    } else {
        for &pid in &request.pairs {
            if project.rules.diff_pair(pid).is_none() {
                return Err(Error::NotFound(format!(
                    "layout.tune_pairs: unknown differential pair {}",
                    pid.0
                )));
            }
        }
        let mut ids = request.pairs.clone();
        ids.sort_unstable();
        ids.dedup();
        ids
    };

    let target_groups: Vec<LengthGroupId> = if tune_all {
        let mut ids: Vec<LengthGroupId> =
            project.rules.length_groups.iter().map(|g| g.id).collect();
        ids.sort_unstable();
        ids
    } else {
        for &gid in &request.length_groups {
            if project.rules.length_group(gid).is_none() {
                return Err(Error::NotFound(format!(
                    "layout.tune_pairs: unknown length group {}",
                    gid.0
                )));
            }
        }
        let mut ids = request.length_groups.clone();
        ids.sort_unstable();
        ids.dedup();
        ids
    };

    let reserve_zones = collect_reserve_zones(project);
    let baseline_drc = tune_drc_keys(project);
    let mut work = project.clone();

    let mut pair_results: Vec<TunedPairResult> = Vec::new();
    let mut group_results: Vec<TunedGroupResult> = Vec::new();
    let mut net_results: BTreeMap<Id, TunedNetResult> = BTreeMap::new();
    let mut summary_lines: Vec<String> = Vec::new();
    let mut total_added_mm = 0.0_f64;
    let mut total_missing_mm = 0.0_f64;

    // Collect all pairs that also appear inside targeted length groups so we
    // skew-match them before tandem group matching.
    let mut pairs_to_skew_match: BTreeSet<DiffPairId> = target_pairs.iter().copied().collect();
    for &gid in &target_groups {
        if let Some(g) = work.rules.length_group(gid) {
            for &pid in &g.pairs {
                pairs_to_skew_match.insert(pid);
            }
        }
    }

    // Pass 1: Intra-pair skew matching (`HalfPath::total()` includes `PinDelay`).
    for pid in pairs_to_skew_match {
        let Some(dp) = work.rules.diff_pair(pid).cloned() else {
            continue;
        };
        let (pos_before, neg_before, pos_path_tracks, neg_path_tracks) =
            measure_pair_lengths(&work, &dp);
        let skew_before = (pos_before - neg_before).abs();
        let target_skew = pair_skew_tolerance(&work, &dp, request.max_skew_mm);

        let mut added_mm = 0.0_f64;
        let mut used_reserve = false;
        let mut reserve_name: Option<String> = None;

        if skew_before > target_skew + LENGTH_TOLERANCE_MM && pos_before > 0.0 && neg_before > 0.0 {
            let (shorter_net, partner_net, preferred_tracks, want) = if pos_before < neg_before {
                (
                    dp.positive,
                    dp.negative,
                    pos_path_tracks,
                    neg_before - pos_before,
                )
            } else {
                (
                    dp.negative,
                    dp.positive,
                    neg_path_tracks,
                    pos_before - neg_before,
                )
            };
            let stretch = stretch_net_with_reserve(
                &mut work,
                shorter_net,
                Some(partner_net),
                &preferred_tracks,
                want,
                request,
                &reserve_zones,
                &baseline_drc,
            );
            added_mm = stretch.added_mm;
            used_reserve = stretch.used_reserve;
            reserve_name = stretch.reserve_name;
            total_added_mm += added_mm;
        }

        let (pos_after, neg_after, _, _) = measure_pair_lengths(&work, &dp);
        let skew_after = (pos_after - neg_after).abs();
        let missing = (skew_after - target_skew).max(0.0);
        let satisfied = skew_after <= target_skew + 2.0 * LENGTH_TOLERANCE_MM;
        if !satisfied {
            total_missing_mm += missing;
        }
        summary_lines.push(format!(
            "pair {}: skew {:.3} -> {:.3} mm (target <= {:.3} mm, added {:.3} mm{})",
            dp.name,
            skew_before,
            skew_after,
            target_skew,
            added_mm,
            if missing > LENGTH_TOLERANCE_MM {
                format!(", missing room {:.3} mm", missing)
            } else if used_reserve {
                format!(", reserve {}", reserve_name.as_deref().unwrap_or("area"))
            } else {
                String::new()
            }
        ));
        pair_results.push(TunedPairResult {
            pair: pid,
            name: dp.name,
            pos_before_mm: round4(pos_before),
            neg_before_mm: round4(neg_before),
            pos_after_mm: round4(pos_after),
            neg_after_mm: round4(neg_after),
            skew_before_mm: round4(skew_before),
            skew_after_mm: round4(skew_after),
            target_skew_mm: round4(target_skew),
            added_mm: round4(added_mm),
            missing_room_mm: round4(missing),
            used_reserve_area: used_reserve,
            reserve_area_name: reserve_name,
            satisfied,
        });
    }

    // Pass 2: Inter-net `LengthGroup` tuning (using `HalfPath::total()` / `signal_length_with`,
    // both including `PinDelay`).
    for gid in target_groups {
        let Some(group) = work.rules.length_group(gid).cloned() else {
            continue;
        };
        let members = group.member_nets(&work.rules);
        if members.is_empty() {
            continue;
        }

        let initial_lengths = measure_group_lengths(&work, &members);
        let max_initial = initial_lengths.values().copied().fold(0.0_f64, f64::max);
        let group_tol = group.tolerance_nm.to_mm_f64();
        let target_mm = group
            .target_nm
            .map(crate::units::Nm::to_mm_f64)
            .unwrap_or(max_initial)
            .max(max_initial);
        let max_dev_before = initial_lengths
            .values()
            .map(|&l| (target_mm - l).abs())
            .fold(0.0_f64, f64::max);

        // 2a. Tune member differential pairs in tandem first!
        let mut pair_handled_nets: BTreeSet<Id> = BTreeSet::new();
        for &pid in &group.pairs {
            let Some(dp) = work.rules.diff_pair(pid).cloned() else {
                continue;
            };
            pair_handled_nets.insert(dp.positive);
            pair_handled_nets.insert(dp.negative);

            let (lp, ln, pos_tracks, neg_tracks) = measure_pair_lengths(&work, &dp);
            let pair_avg = 0.5 * (lp + ln);
            let want = target_mm - pair_avg;
            if want <= group_tol + LENGTH_TOLERANCE_MM || lp <= 0.0 || ln <= 0.0 {
                continue;
            }
            let tandem = stretch_pair_tandem_with_reserve(
                &mut work,
                &dp,
                &pos_tracks,
                &neg_tracks,
                want,
                request,
                &reserve_zones,
                &baseline_drc,
            );
            total_added_mm += tandem.added_mm * 2.0;

            // If tandem couldn't supply the full stretch, top up each half independently
            // while preserving intra-pair skew.
            let (lp2, ln2, pt2, nt2) = measure_pair_lengths(&work, &dp);
            let mut rem_p = target_mm - lp2;
            let mut rem_n = target_mm - ln2;
            let mut used_res = tandem.used_reserve;
            let mut res_name = tandem.reserve_name.clone();
            if rem_p > group_tol + LENGTH_TOLERANCE_MM && rem_n > group_tol + LENGTH_TOLERANCE_MM {
                let common = rem_p.min(rem_n);
                let sp = stretch_net_with_reserve(
                    &mut work,
                    dp.positive,
                    Some(dp.negative),
                    &pt2,
                    common,
                    request,
                    &reserve_zones,
                    &baseline_drc,
                );
                let sn = stretch_net_with_reserve(
                    &mut work,
                    dp.negative,
                    Some(dp.positive),
                    &nt2,
                    sp.added_mm.max(0.0),
                    request,
                    &reserve_zones,
                    &baseline_drc,
                );
                total_added_mm += sp.added_mm + sn.added_mm;
                used_res |= sp.used_reserve || sn.used_reserve;
                if res_name.is_none() {
                    res_name = sp.reserve_name.or(sn.reserve_name);
                }
                let (lp3, ln3, _, _) = measure_pair_lengths(&work, &dp);
                rem_p = (target_mm - lp3).max(0.0);
                rem_n = (target_mm - ln3).max(0.0);
            }

            let (lp_final, ln_final, _, _) = measure_pair_lengths(&work, &dp);
            for (nid, before_l, after_l) in
                [(dp.positive, lp, lp_final), (dp.negative, ln, ln_final)]
            {
                let short = (target_mm - after_l - group_tol).max(0.0);
                net_results.insert(
                    nid,
                    TunedNetResult {
                        net: nid,
                        name: work.net_name(nid).to_owned(),
                        before_mm: round4(before_l),
                        after_mm: round4(after_l),
                        target_mm: round4(target_mm),
                        added_mm: round4((after_l - before_l).max(0.0)),
                        missing_room_mm: round4(short),
                        used_reserve_area: used_res,
                        reserve_area_name: res_name.clone(),
                    },
                );
            }
            let _ = (rem_p, rem_n);
        }

        // 2b. Tune single-ended member nets.
        for &net in &members {
            if pair_handled_nets.contains(&net) {
                continue;
            }
            let before_l = initial_lengths.get(&net).copied().unwrap_or(0.0);
            let want = target_mm - before_l;
            let mut used_res = false;
            let mut res_name = None;
            if want > group_tol + LENGTH_TOLERANCE_MM && before_l > 0.0 {
                let partner = work.rules.pair_of(net).and_then(|p| p.partner(net));
                let stretch = stretch_net_with_reserve(
                    &mut work,
                    net,
                    partner,
                    &[],
                    want,
                    request,
                    &reserve_zones,
                    &baseline_drc,
                );
                total_added_mm += stretch.added_mm;
                used_res = stretch.used_reserve;
                res_name = stretch.reserve_name;
            }
            let after_l = length::signal_length(&work, net);
            let short = (target_mm - after_l - group_tol).max(0.0);
            net_results.insert(
                net,
                TunedNetResult {
                    net,
                    name: work.net_name(net).to_owned(),
                    before_mm: round4(before_l),
                    after_mm: round4(after_l),
                    target_mm: round4(target_mm),
                    added_mm: round4((after_l - before_l).max(0.0)),
                    missing_room_mm: round4(short),
                    used_reserve_area: used_res,
                    reserve_area_name: res_name,
                },
            );
        }

        // Refresh pair skew records if a pair was modified during group tuning.
        for pr in &mut pair_results {
            if let Some(dp) = work.rules.diff_pair(pr.pair) {
                let (lp, ln, _, _) = measure_pair_lengths(&work, dp);
                pr.pos_after_mm = round4(lp);
                pr.neg_after_mm = round4(ln);
                pr.skew_after_mm = round4((lp - ln).abs());
                pr.satisfied = pr.skew_after_mm <= pr.target_skew_mm + 2.0 * LENGTH_TOLERANCE_MM;
            }
        }

        let final_lengths = measure_group_lengths(&work, &members);
        let max_dev_after = final_lengths
            .values()
            .map(|&l| (target_mm - l).abs())
            .fold(0.0_f64, f64::max);
        let missing = (max_dev_after - group_tol).max(0.0);
        let satisfied = max_dev_after <= group_tol + 2.0 * LENGTH_TOLERANCE_MM;
        if !satisfied {
            total_missing_mm += missing;
        }
        summary_lines.push(format!(
            "group {}: target {:.3} mm (+/- {:.3} mm), max deviation {:.3} -> {:.3} mm{}",
            group.name,
            target_mm,
            group_tol,
            max_dev_before,
            max_dev_after,
            if missing > LENGTH_TOLERANCE_MM {
                format!(" (missing room {:.3} mm)", missing)
            } else {
                " (matched)".into()
            }
        ));
        group_results.push(TunedGroupResult {
            group: gid,
            name: group.name,
            target_mm: round4(target_mm),
            tolerance_mm: round4(group_tol),
            max_deviation_before_mm: round4(max_dev_before),
            max_deviation_after_mm: round4(max_dev_after),
            missing_room_mm: round4(missing),
            satisfied,
        });
    }

    let edits = diff_route_edits(project, &work);
    let after_drc = tune_drc_keys(&work);
    let findings_new: Vec<String> = after_drc
        .iter()
        .filter(|(k, _)| !baseline_drc.contains_key(*k))
        .map(|(_, msg)| msg.clone())
        .collect();
    if !findings_new.is_empty() {
        return Err(Error::Conflict(format!(
            "layout.tune_pairs: tuning would introduce DRC finding: {}",
            findings_new[0]
        )));
    }

    let all_satisfied = pair_results.iter().all(|p| p.satisfied)
        && group_results.iter().all(|g| g.satisfied)
        && findings_new.is_empty();
    let tuned = !edits.add.is_empty() || !edits.replace.is_empty() || !edits.remove.is_empty();

    Ok(TunePairsPlan {
        report: TunePairsReport {
            tuned,
            all_satisfied,
            tracks_added: edits.add.len(),
            tracks_replaced: edits.replace.len(),
            total_added_mm: round4(total_added_mm),
            missing_room_mm: round4(total_missing_mm),
            pairs: pair_results,
            groups: group_results,
            nets: net_results.into_values().collect(),
            findings_new,
            summary_lines,
        },
        edits,
    })
}

struct StretchOutcome {
    added_mm: f64,
    used_reserve: bool,
    reserve_name: Option<String>,
}

/// Stretch `net` by up to `want_mm`, prioritizing unlocked segments inside
/// floorplan `AreaUse::Reserve` polygons first (member reserves, then shared
/// reserves), then open straight stretches (unless `strict_reserve_areas`).
#[allow(clippy::too_many_arguments)]
fn stretch_net_with_reserve(
    work: &mut Project,
    net: Id,
    partner_net: Option<Id>,
    preferred_path_tracks: &[Id],
    want_mm: f64,
    request: &TunePairsRequest,
    reserve_zones: &[ReserveZone],
    baseline_drc: &BTreeMap<String, String>,
) -> StretchOutcome {
    let mut remaining = want_mm;
    let mut total_added = 0.0_f64;
    let mut used_reserve = false;
    let mut reserve_name: Option<String> = None;
    let mut touched_tracks: BTreeSet<Id> = BTreeSet::new();

    // Build prioritized candidate passes:
    // Pass A: Reserve zones explicitly naming `net` (if prefer_reserve_areas)
    // Pass B: Any Reserve zone on the track's layer (if prefer_reserve_areas)
    // Pass C: Unconstrained stretches (unless strict_reserve_areas)
    let mut passes: Vec<(Option<&ReserveZone>, bool)> = Vec::new();
    if request.prefer_reserve_areas || request.strict_reserve_areas {
        for z in reserve_zones {
            if z.members.contains(&net) {
                passes.push((Some(z), true));
            }
        }
        for z in reserve_zones {
            if !z.members.contains(&net) {
                passes.push((Some(z), true));
            }
        }
    }
    if !request.strict_reserve_areas {
        passes.push((None, false));
    }

    for (zone_opt, is_res) in passes {
        if remaining <= LENGTH_TOLERANCE_MM {
            break;
        }
        // Rank candidate unlocked tracks on `net` deterministically:
        // signal-path tracks first, then longest straight segment first, tie by track id.
        let mut candidates: Vec<(bool, f64, Id)> = work
            .tracks
            .iter()
            .filter(|t| t.net == net && !t.locked && !touched_tracks.contains(&t.id))
            .filter(|t| {
                if let Some(z) = zone_opt {
                    t.layer == z.layer && track_intersects_polygon(t, &z.polygon)
                } else {
                    true
                }
            })
            .map(|t| {
                let on_path =
                    preferred_path_tracks.is_empty() || preferred_path_tracks.contains(&t.id);
                (on_path, distance(t.start_mm(), t.end_mm()), t.id)
            })
            .collect();
        candidates.sort_by(|a, b| b.0.cmp(&a.0).then(b.1.total_cmp(&a.1)).then(a.2.cmp(&b.2)));

        for (_, _, tid) in candidates {
            if remaining <= LENGTH_TOLERANCE_MM {
                break;
            }
            let poly = zone_opt.map(|z| z.polygon.as_slice());
            if let Some(added) = try_apply_best_meander_on_track(
                work,
                tid,
                partner_net,
                remaining,
                request.amplitude_mm,
                request.spacing_mm,
                poly,
                baseline_drc,
            ) {
                remaining = (remaining - added).max(0.0);
                total_added += added;
                touched_tracks.insert(tid);
                if is_res {
                    used_reserve = true;
                    if reserve_name.is_none() {
                        reserve_name = zone_opt.map(|z| z.name.clone());
                    }
                }
            }
        }
    }

    StretchOutcome {
        added_mm: total_added,
        used_reserve,
        reserve_name,
    }
}

/// Stretch a differential pair in tandem (coupled parallel segments) by up to
/// `want_mm`, prioritizing floorplan `AreaUse::Reserve` polygons first.
#[allow(clippy::too_many_arguments)]
fn stretch_pair_tandem_with_reserve(
    work: &mut Project,
    dp: &crate::rules::signal::DiffPair,
    pos_path_tracks: &[Id],
    neg_path_tracks: &[Id],
    want_mm: f64,
    request: &TunePairsRequest,
    reserve_zones: &[ReserveZone],
    baseline_drc: &BTreeMap<String, String>,
) -> StretchOutcome {
    let mut remaining = want_mm;
    let mut total_added = 0.0_f64;
    let mut used_reserve = false;
    let mut reserve_name: Option<String> = None;

    let mut passes: Vec<(Option<&ReserveZone>, bool)> = Vec::new();
    if request.prefer_reserve_areas || request.strict_reserve_areas {
        for z in reserve_zones {
            if z.members.contains(&dp.positive) || z.members.contains(&dp.negative) {
                passes.push((Some(z), true));
            }
        }
        for z in reserve_zones {
            if !z.members.contains(&dp.positive) && !z.members.contains(&dp.negative) {
                passes.push((Some(z), true));
            }
        }
    }
    if !request.strict_reserve_areas {
        passes.push((None, false));
    }

    for (zone_opt, is_res) in passes {
        if remaining <= LENGTH_TOLERANCE_MM {
            break;
        }
        let coupled_pairs =
            find_coupled_track_pairs(work, dp, pos_path_tracks, neg_path_tracks, zone_opt);
        for (pos_id, neg_id) in coupled_pairs {
            if remaining <= LENGTH_TOLERANCE_MM {
                break;
            }
            let poly = zone_opt.map(|z| z.polygon.as_slice());
            if let Some(added) = try_apply_tandem_on_pair(
                work,
                pos_id,
                neg_id,
                remaining,
                request.amplitude_mm,
                request.spacing_mm,
                poly,
                baseline_drc,
            ) {
                remaining = (remaining - added).max(0.0);
                total_added += added;
                if is_res {
                    used_reserve = true;
                    if reserve_name.is_none() {
                        reserve_name = zone_opt.map(|z| z.name.clone());
                    }
                }
            }
        }
    }

    StretchOutcome {
        added_mm: total_added,
        used_reserve,
        reserve_name,
    }
}

/// Find unlocked parallel coupled `(pos_track_id, neg_track_id)` pairs ordered
/// longest overlap first.
fn find_coupled_track_pairs(
    project: &Project,
    dp: &crate::rules::signal::DiffPair,
    pos_path_tracks: &[Id],
    neg_path_tracks: &[Id],
    zone_opt: Option<&ReserveZone>,
) -> Vec<(Id, Id)> {
    let mut pairs: Vec<(f64, Id, Id)> = Vec::new();
    for pt in &project.tracks {
        if pt.net != dp.positive || pt.locked {
            continue;
        }
        if !pos_path_tracks.is_empty() && !pos_path_tracks.contains(&pt.id) {
            continue;
        }
        if let Some(z) = zone_opt
            && (pt.layer != z.layer || !track_intersects_polygon(pt, &z.polygon))
        {
            continue;
        }
        let pt_start = pt.start_mm();
        let pt_end = pt.end_mm();
        let plen = distance(pt_start, pt_end);
        if plen < 1.0 {
            continue;
        }
        let pux = (pt_end[0] - pt_start[0]) / plen;
        let puy = (pt_end[1] - pt_start[1]) / plen;
        for nt in &project.tracks {
            if nt.net != dp.negative || nt.locked || nt.layer != pt.layer {
                continue;
            }
            if !neg_path_tracks.is_empty() && !neg_path_tracks.contains(&nt.id) {
                continue;
            }
            if let Some(z) = zone_opt
                && !track_intersects_polygon(nt, &z.polygon)
            {
                continue;
            }
            let nt_start = nt.start_mm();
            let nt_end = nt.end_mm();
            let nlen = distance(nt_start, nt_end);
            if nlen < 1.0 {
                continue;
            }
            let nux = (nt_end[0] - nt_start[0]) / nlen;
            let nuy = (nt_end[1] - nt_start[1]) / nlen;
            if (pux * nuy - puy * nux).abs() > 0.03 {
                continue;
            }
            let gap = crate::geometry::segments_gap(pt_start, pt_end, nt_start, nt_end);
            if gap > 0.05 && gap < 3.0 {
                pairs.push((plen.min(nlen), pt.id, nt.id));
            }
        }
    }
    pairs.sort_by(|a, b| b.0.total_cmp(&a.0).then(a.1.cmp(&b.1)).then(a.2.cmp(&b.2)));
    pairs.into_iter().map(|(_, p, n)| (p, n)).collect()
}

/// Try applying `want_mm` on `track_id` (falling back via binary search to the
/// largest feasible stretch if the full `want_mm` does not fit in one segment),
/// strictly gated by `apply_routes` + exact DRC check + connectivity check.
#[allow(clippy::too_many_arguments)]
fn try_apply_best_meander_on_track(
    work: &mut Project,
    track_id: Id,
    partner_net: Option<Id>,
    want_mm: f64,
    amplitude: Option<f64>,
    spacing: Option<f64>,
    region: Option<&[Point]>,
    baseline_drc: &BTreeMap<String, String>,
) -> Option<f64> {
    let obstacles = Obstacles::of(work);
    let graph = CopperGraph::of(work);
    let open_before = graph.airwires().len();

    let try_amount = |amt: f64| -> Option<(Project, f64)> {
        let plan = if let Some(partner) = partner_net {
            meander::plan_pair_phase_bump(
                work, &obstacles, &graph, track_id, partner, amt, amplitude, spacing, region,
            )
            .ok()?
        } else {
            meander::plan_in_region(
                work,
                &obstacles,
                &graph,
                track_id,
                amt,
                ConstrainedStyle::Trombone,
                amplitude,
                spacing,
                None,
                region,
            )
            .or_else(|_| {
                meander::plan_in_region(
                    work,
                    &obstacles,
                    &graph,
                    track_id,
                    amt,
                    ConstrainedStyle::Accordion,
                    amplitude,
                    spacing,
                    None,
                    region,
                )
            })
            .or_else(|_| {
                meander::plan_in_region(
                    work,
                    &obstacles,
                    &graph,
                    track_id,
                    amt,
                    ConstrainedStyle::Sawtooth,
                    amplitude,
                    spacing,
                    None,
                    region,
                )
            })
            .ok()?
        };
        let mut trial = work.clone();
        apply_routes(&mut trial, plan.edits).ok()?;
        if !candidate_clean(&trial, open_before, baseline_drc) {
            return None;
        }
        Some((trial, plan.added))
    };

    if let Some((trial, added)) = try_amount(want_mm) {
        *work = trial;
        return Some(added);
    }

    // Bisect largest feasible stretch on this segment (deterministic 10 steps).
    let mut lo = 0.0_f64;
    let mut hi = want_mm;
    let mut best: Option<(Project, f64)> = None;
    for _ in 0..10 {
        let mid = 0.5 * (lo + hi);
        if mid <= 0.02 {
            break;
        }
        if let Some((trial, added)) = try_amount(mid) {
            best = Some((trial, added));
            lo = mid;
        } else {
            hi = mid;
        }
    }
    if let Some((trial, added)) = best {
        *work = trial;
        Some(added)
    } else {
        None
    }
}

#[allow(clippy::too_many_arguments)]
fn try_apply_tandem_on_pair(
    work: &mut Project,
    pos_id: Id,
    neg_id: Id,
    want_mm: f64,
    amplitude: Option<f64>,
    spacing: Option<f64>,
    region: Option<&[Point]>,
    baseline_drc: &BTreeMap<String, String>,
) -> Option<f64> {
    let obstacles = Obstacles::of(work);
    let graph = CopperGraph::of(work);
    let open_before = graph.airwires().len();

    let try_amount = |amt: f64| -> Option<(Project, f64)> {
        let (edits, added) = meander::plan_pair_tandem_meander(
            work, &obstacles, &graph, pos_id, neg_id, amt, amplitude, spacing, region,
        )
        .ok()?;
        let mut trial = work.clone();
        apply_routes(&mut trial, edits).ok()?;
        if !candidate_clean(&trial, open_before, baseline_drc) {
            return None;
        }
        Some((trial, added))
    };

    if let Some((trial, added)) = try_amount(want_mm) {
        *work = trial;
        return Some(added);
    }

    let mut lo = 0.0_f64;
    let mut hi = want_mm;
    let mut best: Option<(Project, f64)> = None;
    for _ in 0..10 {
        let mid = 0.5 * (lo + hi);
        if mid <= 0.05 {
            break;
        }
        if let Some((trial, added)) = try_amount(mid) {
            best = Some((trial, added));
            lo = mid;
        } else {
            hi = mid;
        }
    }
    if let Some((trial, added)) = best {
        *work = trial;
        Some(added)
    } else {
        None
    }
}

fn candidate_clean(
    trial: &Project,
    open_before: usize,
    baseline_drc: &BTreeMap<String, String>,
) -> bool {
    let g = CopperGraph::of(trial);
    if g.airwires().len() > open_before {
        return false;
    }
    let after = tune_drc_keys(trial);
    after.keys().all(|k| baseline_drc.contains_key(k))
}

fn track_intersects_polygon(track: &Track, poly: &[Point]) -> bool {
    if poly.len() < 3 {
        return false;
    }
    let t_start = track.start_mm();
    let t_end = track.end_mm();
    let len = distance(t_start, t_end);
    let steps = ((len / 0.25).ceil() as usize).clamp(4, 64);
    for i in 0..=steps {
        let t = i as f64 / steps as f64;
        let pt = [
            t_start[0] + (t_end[0] - t_start[0]) * t,
            t_start[1] + (t_end[1] - t_start[1]) * t,
        ];
        if polygon_contains(poly, pt) {
            return true;
        }
    }
    false
}

/// Measure `(pos_total_mm, neg_total_mm, pos_path_tracks, neg_path_tracks)`
/// using `HalfPath::total()` (including `PinDelay`), falling back to
/// `signal_length_with` if a pair is not yet fully connected.
fn measure_pair_lengths(
    project: &Project,
    dp: &crate::rules::signal::DiffPair,
) -> (f64, f64, Vec<Id>, Vec<Id>) {
    let graph = CopperGraph::of(project);
    let pm = path::measure(project, &graph, dp);
    if let Some([hp, hn]) = pm.halves {
        (
            hp.total(),
            hn.total(),
            hp.spans.keys().copied().collect(),
            hn.spans.keys().copied().collect(),
        )
    } else {
        (
            length::signal_length_with(project, &graph, dp.positive),
            length::signal_length_with(project, &graph, dp.negative),
            Vec::new(),
            Vec::new(),
        )
    }
}

fn measure_group_lengths(project: &Project, members: &[Id]) -> BTreeMap<Id, f64> {
    let graph = CopperGraph::of(project);
    let mut out = BTreeMap::new();
    for &net in members {
        out.insert(net, length::signal_length_with(project, &graph, net));
    }
    out
}

fn pair_skew_tolerance(
    project: &Project,
    dp: &crate::rules::signal::DiffPair,
    override_mm: Option<f64>,
) -> f64 {
    if let Some(v) = override_mm {
        return v;
    }
    let class = layout::net_class(project, dp.positive).and_then(|c| project.rules.class(c));
    class
        .and_then(|c| c.signal.pair_max_skew_nm.map(crate::units::Nm::to_mm_f64))
        .unwrap_or(DEFAULT_PAIR_SKEW_MM)
}

fn tune_drc_keys(project: &Project) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    for f in layout::checks(project, &Default::default()) {
        if matches!(
            f.code.as_str(),
            "board.clearance"
                | "board.overlap"
                | "board.outside_outline"
                | "board.edge_clearance"
                | "keepout.track"
                | "keepout.via"
                | "pair.gap"
        ) {
            let key = format!("{}:{}", f.code.as_str(), f.message);
            out.insert(key, format!("{}: {}", f.code.as_str(), f.message));
        }
    }
    out
}

fn round4(v: f64) -> f64 {
    (v * 10_000.0).round() / 10_000.0
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Engine;
    use crate::ids::{Endpoint, PackageTerminalId, PadId, TerminalId};
    use crate::layout::{LayoutCommand, RouteRequest, apply};
    use crate::library::{PinDelay, TerminalMap};
    use crate::model::floorplan::{
        AreaMembers, AreaUse, CornerPosition, Floorplan, LayerMap, OrientedEdge, PlanArea,
        PlanCorner, PlanEdge, PlanEdgeKind,
    };
    use crate::model::{Layer, Net, Placement, Stackup};
    use crate::rules::signal::{DiffPair, LengthGroup};
    use crate::units::{Nm, PointNm};

    type Fallible<T = ()> = std::result::Result<T, Box<dyn std::error::Error>>;

    #[allow(clippy::too_many_arguments)]
    fn add_reserve_rect(
        project: &mut Project,
        layer: CopperLayer,
        name: &str,
        x0: f64,
        y0: f64,
        x1: f64,
        y1: f64,
        members: Vec<Id>,
    ) -> Fallible {
        let c1 = project.allocate()?;
        let c2 = project.allocate()?;
        let c3 = project.allocate()?;
        let c4 = project.allocate()?;
        let e1 = project.allocate()?;
        let e2 = project.allocate()?;
        let e3 = project.allocate()?;
        let e4 = project.allocate()?;
        let aid = project.allocate()?;
        let lm = LayerMap {
            layer,
            corners: vec![
                PlanCorner {
                    id: c1,
                    position: CornerPosition::Free {
                        at: PointNm::from_mm_f64_rounded([x0, y0])?,
                    },
                },
                PlanCorner {
                    id: c2,
                    position: CornerPosition::Free {
                        at: PointNm::from_mm_f64_rounded([x1, y0])?,
                    },
                },
                PlanCorner {
                    id: c3,
                    position: CornerPosition::Free {
                        at: PointNm::from_mm_f64_rounded([x1, y1])?,
                    },
                },
                PlanCorner {
                    id: c4,
                    position: CornerPosition::Free {
                        at: PointNm::from_mm_f64_rounded([x0, y1])?,
                    },
                },
            ],
            edges: vec![
                PlanEdge {
                    id: e1,
                    start: c1,
                    end: c2,
                    bends: Vec::new(),
                    locked: false,
                    kind: PlanEdgeKind::Interior,
                },
                PlanEdge {
                    id: e2,
                    start: c2,
                    end: c3,
                    bends: Vec::new(),
                    locked: false,
                    kind: PlanEdgeKind::Interior,
                },
                PlanEdge {
                    id: e3,
                    start: c3,
                    end: c4,
                    bends: Vec::new(),
                    locked: false,
                    kind: PlanEdgeKind::Interior,
                },
                PlanEdge {
                    id: e4,
                    start: c4,
                    end: c1,
                    bends: Vec::new(),
                    locked: false,
                    kind: PlanEdgeKind::Interior,
                },
            ],
            areas: vec![PlanArea {
                id: aid,
                name: name.into(),
                boundary: vec![
                    OrientedEdge {
                        edge: e1,
                        reversed: false,
                    },
                    OrientedEdge {
                        edge: e2,
                        reversed: false,
                    },
                    OrientedEdge {
                        edge: e3,
                        reversed: false,
                    },
                    OrientedEdge {
                        edge: e4,
                        reversed: false,
                    },
                ],
                holes: Vec::new(),
                uses: vec![AreaUse::Reserve],
                function: None,
                members: AreaMembers {
                    nets: members,
                    ..Default::default()
                },
                pour_net: None,
                purpose: String::new(),
                rationale: None,
            }],
            corridors: Vec::new(),
        };
        let mut fp = Floorplan::default();
        fp.layers.push(lm);
        project.floorplan = crate::shared::Shared::new(fp);
        Ok(())
    }

    #[test]
    fn tune_pairs_matches_skewed_diff_pair_and_length_group_strictly_inside_reserve() -> Fallible {
        let engine = Engine::demo()?;
        let mut project = engine.project().clone();
        project.tracks.clear();
        project.vias.clear();
        project.fills.clear();
        project.board_size = PointNm::from_mm_f64_rounded([70.0, 50.0])?;
        project.stackup = Stackup::preset(4)?;

        // Build two 3-pin headers (pos, neg, single-ended clk) facing each other.
        let base_inst = project.instances[0].clone();
        let base_phys = base_inst.physical.ok_or("no physical")?;
        let fp = project
            .library
            .footprints
            .iter_mut()
            .find(|f| f.id == base_phys.footprint)
            .ok_or("no footprint")?;
        let tpl = fp.definition.pads[0].clone();
        fp.definition.pads = (1..=3u32)
            .map(|i| {
                let mut p = tpl.clone();
                p.id = PadId(i);
                p.number = format!("{i}");
                p.terminal = Some(PackageTerminalId(i));
                p.position =
                    PointNm::from_mm_f64_rounded([0.0, (i as f64 - 1.0) * 5.0]).unwrap_or_default();
                p
            })
            .collect();
        if let Some(comp) = project
            .library
            .components
            .iter_mut()
            .find(|c| c.id == base_inst.component.id)
            && let Some(tpl_t) = comp.definition.terminals.first().cloned()
            && !comp
                .definition
                .terminals
                .iter()
                .any(|t| t.id == TerminalId(3))
        {
            let mut t3 = tpl_t;
            t3.id = TerminalId(3);
            t3.name = "3".into();
            comp.definition.terminals.push(t3);
        }
        if let Some(pkg) = project.library.packages.iter_mut().find(|p| {
            project
                .library
                .bindings
                .iter()
                .any(|b| b.id == base_phys.binding && b.definition.package.id == p.id)
        }) && let Some(tpl_pt) = pkg.definition.terminals.first().cloned()
            && !pkg
                .definition
                .terminals
                .iter()
                .any(|t| t.id == PackageTerminalId(3))
        {
            let mut pt3 = tpl_pt;
            pt3.id = PackageTerminalId(3);
            pt3.designation = "3".into();
            pkg.definition.terminals.push(pt3);
        }
        if let Some(b) = project
            .library
            .bindings
            .iter_mut()
            .find(|b| b.id == base_phys.binding)
        {
            // Declare a 1.0 mm package PinDelay on terminal 1 (USB_P) so HalfPath::total()
            // accounts for package delay too!
            b.definition.mappings = (1..=3u32)
                .map(|i| TerminalMap {
                    package_terminal: PackageTerminalId(i),
                    terminal: TerminalId(i),
                    pin_delay: if i == 1 {
                        Some(PinDelay::LengthNm {
                            length_nm: Nm::from_mm_f64_rounded(0.5).unwrap_or_default(),
                        })
                    } else {
                        None
                    },
                })
                .collect();
        }

        let mut src = base_inst.clone();
        src.id = 801;
        src.designator = "U_SRC".into();
        let mut dst = base_inst;
        dst.id = 802;
        dst.designator = "U_DST".into();
        *project.instances = vec![src, dst];
        *project.placements = vec![
            Placement {
                instance: 801,
                position: PointNm::from_mm_f64_rounded([10.0, 15.0])?,
                rotation_mdeg: crate::units::Angle::ZERO,
                layer: Layer::Top,
                locked: false,
                fill_override: Default::default(),
                pad_fill_overrides: Default::default(),
            },
            Placement {
                instance: 802,
                position: PointNm::from_mm_f64_rounded([55.0, 15.0])?,
                rotation_mdeg: crate::units::Angle::ZERO,
                layer: Layer::Top,
                locked: false,
                fill_override: Default::default(),
                pad_fill_overrides: Default::default(),
            },
        ];
        *project.nets = vec![
            Net {
                id: 901,
                name: "HS_P".into(),
                terminals: vec![
                    Endpoint {
                        instance: 801,
                        terminal: TerminalId(1),
                    },
                    Endpoint {
                        instance: 802,
                        terminal: TerminalId(1),
                    },
                ],
            },
            Net {
                id: 902,
                name: "HS_N".into(),
                terminals: vec![
                    Endpoint {
                        instance: 801,
                        terminal: TerminalId(2),
                    },
                    Endpoint {
                        instance: 802,
                        terminal: TerminalId(2),
                    },
                ],
            },
            Net {
                id: 903,
                name: "HS_CLK".into(),
                terminals: vec![
                    Endpoint {
                        instance: 801,
                        terminal: TerminalId(3),
                    },
                    Endpoint {
                        instance: 802,
                        terminal: TerminalId(3),
                    },
                ],
            },
        ];

        // Route HS_P straight (45 mm copper + 1.0 mm pin delay = 46.0 mm),
        // HS_N straight (45 mm copper -> skewed by 1.0 mm from pin delay!),
        // HS_CLK with a longer jog (49.0 mm) so the LengthGroup requires tuning HS_P/HS_N too.
        apply(
            &mut project,
            LayoutCommand::Route {
                request: RouteRequest {
                    net: 901,
                    start: [10.0, 15.0],
                    end: [55.0, 15.0],
                    width: 0.2,
                    layer: CopperLayer::Top,
                },
            },
        )?;
        apply(
            &mut project,
            LayoutCommand::Route {
                request: RouteRequest {
                    net: 902,
                    start: [10.0, 20.0],
                    end: [55.0, 20.0],
                    width: 0.2,
                    layer: CopperLayer::Top,
                },
            },
        )?;
        // Route HS_CLK as a 3-segment longer path (45 + 4 = 49 mm).
        apply(
            &mut project,
            LayoutCommand::Route {
                request: RouteRequest {
                    net: 903,
                    start: [10.0, 25.0],
                    end: [10.0, 27.0],
                    width: 0.2,
                    layer: CopperLayer::Top,
                },
            },
        )?;
        apply(
            &mut project,
            LayoutCommand::Route {
                request: RouteRequest {
                    net: 903,
                    start: [10.0, 27.0],
                    end: [55.0, 27.0],
                    width: 0.2,
                    layer: CopperLayer::Top,
                },
            },
        )?;
        apply(
            &mut project,
            LayoutCommand::Route {
                request: RouteRequest {
                    net: 903,
                    start: [55.0, 27.0],
                    end: [55.0, 25.0],
                    width: 0.2,
                    layer: CopperLayer::Top,
                },
            },
        )?;

        // Place an AreaUse::Reserve tuning box in x=[20..45], y=[10..30].
        add_reserve_rect(
            &mut project,
            CopperLayer::Top,
            "TUNE_BOX",
            20.0,
            10.0,
            45.0,
            30.0,
            vec![901, 902, 903],
        )?;

        // Register DiffPair (HS: 901/902) and LengthGroup (HS_BUS: 903 + HS).
        let pair_id = DiffPairId(project.rules.next_pair);
        project.rules.next_pair += 1;
        project.rules.diff_pairs.push(DiffPair {
            id: pair_id,
            name: "HS".into(),
            positive: 901,
            negative: 902,
            target: None,
            endpoints: None,
        });
        let group_id = LengthGroupId(project.rules.next_group);
        project.rules.next_group += 1;
        project.rules.length_groups.push(LengthGroup {
            id: group_id,
            name: "HS_BUS".into(),
            nets: vec![903],
            pairs: vec![pair_id],
            target_nm: None,
            tolerance_nm: Nm::from_mm_f64_rounded(0.15)?,
        });

        // Dry run first: verifies report without mutating tracks.
        let tracks_before = project.tracks.len();
        let req = TunePairsRequest {
            strict_reserve_areas: true,
            max_skew_mm: Some(0.1),
            amplitude_mm: Some(1.6),
            ..Default::default()
        };
        let planned = plan_tune_pairs(&project, &req)?;
        assert!(
            planned.report.tuned,
            "expected meanders generated: {:?}",
            planned.report
        );
        assert!(
            planned.report.all_satisfied,
            "expected pair skew + length group satisfied strictly inside reserve: {:?}",
            planned.report
        );
        assert!(
            planned.report.pairs[0].used_reserve_area,
            "expected tuning strictly inside TUNE_BOX reserve area"
        );
        assert!(planned.report.pairs[0].skew_after_mm <= 0.101);
        assert!(planned.report.groups[0].satisfied);
        assert!(planned.report.findings_new.is_empty());

        // Dry run through LayoutCommand::TunePairs leaves board untouched.
        let mut dry_req = req.clone();
        dry_req.dry_run = true;
        apply(&mut project, LayoutCommand::TunePairs { request: dry_req })?;
        assert_eq!(project.tracks.len(), tracks_before);

        // Apply via atomic LayoutCommand::TunePairs and check 0 DRC errors!
        apply(&mut project, LayoutCommand::TunePairs { request: req })?;
        assert!(project.tracks.len() > tracks_before);

        // Verify every bumped track segment lies strictly inside x=[20..45], y=[10..30].
        for t in &project.tracks {
            if t.net == 901 || t.net == 902 {
                let baseline_y = if t.net == 901 { 15.0 } else { 20.0 };
                let ts = t.start_mm();
                let te = t.end_mm();
                let bumped = (ts[1] - baseline_y).abs() > 1e-3 || (te[1] - baseline_y).abs() > 1e-3;
                if bumped {
                    for pt in [ts, te] {
                        assert!(
                            pt[0] >= 20.0 && pt[0] <= 45.0 && pt[1] >= 10.0 && pt[1] <= 30.0,
                            "meander vertex {pt:?} left TUNE_BOX reserve area!"
                        );
                    }
                }
            }
        }

        // Exact DRC verification: 0 clearance/overlap/edge/keepout/pair.gap errors.
        let drc = tune_drc_keys(&project);
        assert!(
            drc.is_empty(),
            "unexpected DRC findings after tune_pairs: {drc:?}"
        );
        Ok(())
    }
}
