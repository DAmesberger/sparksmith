//! `layout.unroute`: remove unlocked routed copper (tracks and vias) for named
//! nets, a differential pair, explicit ids, or the whole board, keeping locked
//! copper intact, as one undo step.
use crate::diagnostics::{Error, Result};
use crate::ids::Id;
use crate::layout::several::Objects;
use crate::model::Project;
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

/// Pure planning form of `layout.unroute`: returns the unlocked tracks and vias
/// to delete via `layout.delete_objects` (one undo step) and the summary report.
pub fn plan(project: &Project, request: &UnrouteRequest) -> Result<(Objects, UnrouteReport)> {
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
        let selected = request.all || target_nets.contains(&v.net) || target_vias.contains(&v.id);
        if !selected {
            continue;
        }
        if v.locked {
            locked_kept += 1;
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
