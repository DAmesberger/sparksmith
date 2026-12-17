//! Incremental `CopperJournal`, lightweight `CopperCheckpoint`, dirty-box
//! spatial clearance checker (`SpatialDirtyBoxDrc`), and `IncrementalCopperState`
//! for SparkRoute (`v0.3.0` Track 1).
//!
//! Eliminates repeated whole-board `Project::clone()`, redundant
//! `CopperGraph::of()`, and full-board `layout::checks()` inside inner rip-up,
//! reroute, and Gloss loops:
//! - Reversible typed undo journal (`CopperJournal::mark` / `rollback`) restores
//!   `project.tracks`, `project.vias`, and `project.next_id` byte-identically
//!   in `O(delta)` time.
//! - Lightweight `CopperCheckpoint` snapshots ONLY `tracks`, `vias`, and
//!   `next_id` (sharing `Shared<Vec<_>>` CoW storage, never cloning `library`,
//!   `fills`, `sheets`, or `instances`).
//! - `SpatialDirtyBoxDrc` maintains a static spatial grid for fixed pads and an
//!   incrementally updated per-layer grid for dynamic tracks and vias, checking
//!   foreign clearance (`other_net != item_net`) and board-edge clearance in
//!   `O(k)` per modified segment/via.
//! - All same-net connectivity queries delegate strictly to authoritative
//!   [`CopperGraph`] (zero duplicate connectivity logic).

use super::unroute::{self, UnrouteRequest};
use crate::diagnostics::Result;
use crate::geometry::Bounds;
use crate::ids::Id;
use crate::layout::board_edge::{BoardEdges, EdgeVerdict};
use crate::layout::connectivity::CopperGraph;
use crate::layout::copper::CopperRing;
use crate::layout::limits::BoardRules;
use crate::layout::{self, RouteEditSet, WorldPad, apply_routes};
use crate::model::{CopperLayer, Project, Track, Via, ViaSpan};
use crate::rules::CopperObject;
use crate::shared::Shared;
use std::collections::{BTreeMap, BTreeSet};

/// Cell width of the deterministic uniform spatial hash grid, in mm.
const GRID_CELL_MM: f64 = 2.0;

/// Undo mark into a [`CopperJournal`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct JournalMark {
    batch_index: usize,
    saved_next_id: Id,
}

/// One atomic reversible copper mutation batch recorded by [`CopperJournal`].
///
/// Storing each mutation as a self-contained batch guarantees that multi-batch
/// rollbacks undo batches in strict LIFO order, keeping Vec indices and
/// intermediate track/via lifecycles 100% exact.
#[derive(Clone, Debug, Default)]
struct JournalBatch {
    added_tracks: Vec<Id>,
    removed_tracks: Vec<(usize, Track)>,
    replaced_tracks: Vec<(usize, Track)>,
    added_vias: Vec<Id>,
    removed_vias: Vec<(usize, Via)>,
}

/// Summary of copper modified by a journaled operation.
#[derive(Clone, Debug, Default)]
pub struct DirtyBoxDelta {
    pub added_tracks: Vec<Id>,
    pub replaced_tracks: Vec<Id>,
    pub removed_tracks: Vec<Id>,
    pub added_vias: Vec<Id>,
    pub removed_vias: Vec<Id>,
    pub touched_nets: BTreeSet<Id>,
    pub dirty_bounds: Option<Bounds>,
}

impl DirtyBoxDelta {
    pub fn is_empty(&self) -> bool {
        self.added_tracks.is_empty()
            && self.replaced_tracks.is_empty()
            && self.removed_tracks.is_empty()
            && self.added_vias.is_empty()
            && self.removed_vias.is_empty()
    }

    fn expand_bounds(&mut self, b: Bounds) {
        self.dirty_bounds = Some(match self.dirty_bounds {
            Some(cur) => Bounds {
                min: [cur.min[0].min(b.min[0]), cur.min[1].min(b.min[1])],
                max: [cur.max[0].max(b.max[0]), cur.max[1].max(b.max[1])],
            },
            None => b,
        });
    }

    /// All track IDs currently present in `project` that were added or replaced.
    pub fn dirty_track_ids(&self) -> Vec<Id> {
        let mut out = Vec::with_capacity(self.added_tracks.len() + self.replaced_tracks.len());
        out.extend_from_slice(&self.added_tracks);
        out.extend_from_slice(&self.replaced_tracks);
        out
    }
}

/// Typed undoable copper mutation journal on `Project` (`tracks`, `vias`,
/// `next_id`). Replaces full-board `Project::clone()` in speculative trials.
#[derive(Clone, Debug, Default)]
pub struct CopperJournal {
    batches: Vec<JournalBatch>,
}

impl CopperJournal {
    #[inline]
    pub fn new() -> Self {
        Self::default()
    }

    /// Record a rollback point at the current journal depth.
    #[inline]
    pub fn mark(&self, project: &Project) -> JournalMark {
        JournalMark {
            batch_index: self.batches.len(),
            saved_next_id: project.next_id,
        }
    }

    /// Commit all mutations permanently, clearing the undo log.
    #[inline]
    pub fn commit(&mut self) {
        self.batches.clear();
    }

    /// Apply a [`RouteEditSet`] directly to `project` while logging an exact
    /// atomic inverse batch so [`Self::rollback`] restores byte-identical state.
    pub fn apply_route_edits(
        &mut self,
        project: &mut Project,
        edits: RouteEditSet,
    ) -> Result<DirtyBoxDelta> {
        let mut delta = DirtyBoxDelta::default();
        let mut batch = JournalBatch::default();

        // Snapshot tracks that will be removed or replaced before `apply_routes` mutates them.
        let remove_set: BTreeSet<Id> = edits.remove.iter().copied().collect();
        let replace_set: BTreeSet<Id> = edits.replace.iter().map(|t| t.id).collect();
        for (idx, t) in project.tracks.iter().enumerate() {
            if remove_set.contains(&t.id) {
                batch.removed_tracks.push((idx, t.clone()));
                delta.removed_tracks.push(t.id);
                delta.touched_nets.insert(t.net);
                if let Some(b) = track_bounds(t) {
                    delta.expand_bounds(b);
                }
            } else if replace_set.contains(&t.id) {
                batch.replaced_tracks.push((idx, t.clone()));
                delta.replaced_tracks.push(t.id);
                delta.touched_nets.insert(t.net);
                if let Some(b) = track_bounds(t) {
                    delta.expand_bounds(b);
                }
            }
        }

        let prev_track_ids: BTreeSet<Id> = project.tracks.iter().map(|t| t.id).collect();
        let prev_via_ids: BTreeSet<Id> = project.vias.iter().map(|v| v.id).collect();
        let err_guard = CopperCheckpoint::capture(project);

        if let Err(err) = apply_routes(project, edits) {
            err_guard.restore(project);
            return Err(err);
        }

        // Record every newly added track & via.
        for t in project.tracks.iter() {
            if !prev_track_ids.contains(&t.id) {
                batch.added_tracks.push(t.id);
                delta.added_tracks.push(t.id);
                delta.touched_nets.insert(t.net);
                if let Some(b) = track_bounds(t) {
                    delta.expand_bounds(b);
                }
            }
        }
        let replaced_ids = delta.replaced_tracks.clone();
        for id in replaced_ids {
            if let Some(t) = project.tracks.iter().find(|t| t.id == id)
                && let Some(b) = track_bounds(t)
            {
                delta.expand_bounds(b);
            }
        }
        for v in project.vias.iter() {
            if !prev_via_ids.contains(&v.id) {
                batch.added_vias.push(v.id);
                delta.added_vias.push(v.id);
                delta.touched_nets.insert(v.net);
                delta.expand_bounds(via_bounds(v));
            }
        }

        self.batches.push(batch);
        Ok(delta)
    }

    /// Remove unlocked copper on `nets` (preserving stitching vias) in-place,
    /// recording an exact atomic inverse batch for instant rollback.
    pub fn unroute_nets_preserving_stitching(
        &mut self,
        project: &mut Project,
        nets: &[Id],
    ) -> DirtyBoxDelta {
        let mut delta = DirtyBoxDelta::default();
        if nets.is_empty() {
            return delta;
        }
        let prev_tracks: Vec<(usize, Track)> = project
            .tracks
            .iter()
            .enumerate()
            .map(|(i, t)| (i, t.clone()))
            .collect();
        let prev_vias: Vec<(usize, Via)> = project
            .vias
            .iter()
            .enumerate()
            .map(|(i, v)| (i, v.clone()))
            .collect();

        let _ = unroute::apply_preserving_stitching(
            project,
            &UnrouteRequest {
                nets: nets.to_vec(),
                ..Default::default()
            },
        );

        let after_t: BTreeSet<Id> = project.tracks.iter().map(|t| t.id).collect();
        let after_v: BTreeSet<Id> = project.vias.iter().map(|v| v.id).collect();
        let mut batch = JournalBatch::default();

        for (idx, t) in prev_tracks {
            if !after_t.contains(&t.id) {
                delta.removed_tracks.push(t.id);
                delta.touched_nets.insert(t.net);
                if let Some(b) = track_bounds(&t) {
                    delta.expand_bounds(b);
                }
                batch.removed_tracks.push((idx, t));
            }
        }
        for (idx, v) in prev_vias {
            if !after_v.contains(&v.id) {
                delta.removed_vias.push(v.id);
                delta.touched_nets.insert(v.net);
                delta.expand_bounds(via_bounds(&v));
                batch.removed_vias.push((idx, v));
            }
        }
        self.batches.push(batch);
        delta
    }

    /// Push a single track directly with undo tracking.
    pub fn push_track(&mut self, project: &mut Project, track: Track) -> DirtyBoxDelta {
        let mut delta = DirtyBoxDelta::default();
        delta.added_tracks.push(track.id);
        delta.touched_nets.insert(track.net);
        if let Some(b) = track_bounds(&track) {
            delta.expand_bounds(b);
        }
        self.batches.push(JournalBatch {
            added_tracks: vec![track.id],
            ..Default::default()
        });
        project.tracks.push(track);
        delta
    }

    /// Push a single via directly with undo tracking.
    pub fn push_via(&mut self, project: &mut Project, via: Via) -> DirtyBoxDelta {
        let mut delta = DirtyBoxDelta::default();
        delta.added_vias.push(via.id);
        delta.touched_nets.insert(via.net);
        delta.expand_bounds(via_bounds(&via));
        self.batches.push(JournalBatch {
            added_vias: vec![via.id],
            ..Default::default()
        });
        project.vias.push(via);
        delta
    }

    /// Remove specific track and via IDs in-place with exact undo tracking.
    pub fn remove_ids(
        &mut self,
        project: &mut Project,
        track_ids: &BTreeSet<Id>,
        via_ids: &BTreeSet<Id>,
    ) -> DirtyBoxDelta {
        let mut delta = DirtyBoxDelta::default();
        let mut batch = JournalBatch::default();
        if !track_ids.is_empty() {
            for (idx, t) in project.tracks.iter().enumerate() {
                if track_ids.contains(&t.id) {
                    delta.removed_tracks.push(t.id);
                    delta.touched_nets.insert(t.net);
                    if let Some(b) = track_bounds(t) {
                        delta.expand_bounds(b);
                    }
                    batch.removed_tracks.push((idx, t.clone()));
                }
            }
            project.tracks.retain(|t| !track_ids.contains(&t.id));
        }
        if !via_ids.is_empty() {
            for (idx, v) in project.vias.iter().enumerate() {
                if via_ids.contains(&v.id) {
                    delta.removed_vias.push(v.id);
                    delta.touched_nets.insert(v.net);
                    delta.expand_bounds(via_bounds(v));
                    batch.removed_vias.push((idx, v.clone()));
                }
            }
            project.vias.retain(|v| !via_ids.contains(&v.id));
        }
        self.batches.push(batch);
        delta
    }

    /// Roll back every journaled copper batch back to `mark` in strict LIFO
    /// order, restoring `project.tracks`, `project.vias`, and `project.next_id`
    /// byte-identically.
    pub fn rollback(&mut self, project: &mut Project, mark: JournalMark) -> DirtyBoxDelta {
        let mut delta = DirtyBoxDelta::default();
        if mark.batch_index >= self.batches.len() {
            project.next_id = mark.saved_next_id;
            return delta;
        }
        let drained: Vec<JournalBatch> = self.batches.drain(mark.batch_index..).collect();
        for mut batch in drained.into_iter().rev() {
            // 1. Remove tracks added in this batch.
            if !batch.added_tracks.is_empty() {
                let added_set: BTreeSet<Id> = batch.added_tracks.iter().copied().collect();
                for t in project.tracks.iter() {
                    if added_set.contains(&t.id) {
                        delta.removed_tracks.push(t.id);
                        delta.touched_nets.insert(t.net);
                        if let Some(b) = track_bounds(t) {
                            delta.expand_bounds(b);
                        }
                    }
                }
                project.tracks.retain(|t| !added_set.contains(&t.id));
            }
            // 2. Restore tracks replaced in this batch.
            for (index, prev) in batch.replaced_tracks {
                let net = prev.net;
                let id = prev.id;
                if let Some(b) = track_bounds(&prev) {
                    delta.expand_bounds(b);
                }
                let target_idx = project
                    .tracks
                    .iter()
                    .position(|t| t.id == id)
                    .unwrap_or(index);
                if let Some(slot) = project.tracks.get_mut(target_idx) {
                    if let Some(b) = track_bounds(slot) {
                        delta.expand_bounds(b);
                    }
                    *slot = prev;
                }
                delta.replaced_tracks.push(id);
                delta.touched_nets.insert(net);
            }
            // 3. Re-insert tracks removed in this batch in ascending original index order.
            batch.removed_tracks.sort_by_key(|(idx, _)| *idx);
            for (idx, track) in batch.removed_tracks {
                delta.added_tracks.push(track.id);
                delta.touched_nets.insert(track.net);
                if let Some(b) = track_bounds(&track) {
                    delta.expand_bounds(b);
                }
                let pos = idx.min(project.tracks.len());
                project.tracks.insert(pos, track);
            }
            // 4. Remove vias added in this batch.
            if !batch.added_vias.is_empty() {
                let added_set: BTreeSet<Id> = batch.added_vias.iter().copied().collect();
                for v in project.vias.iter() {
                    if added_set.contains(&v.id) {
                        delta.removed_vias.push(v.id);
                        delta.touched_nets.insert(v.net);
                        delta.expand_bounds(via_bounds(v));
                    }
                }
                project.vias.retain(|v| !added_set.contains(&v.id));
            }
            // 5. Re-insert vias removed in this batch in ascending original index order.
            batch.removed_vias.sort_by_key(|(idx, _)| *idx);
            for (idx, via) in batch.removed_vias {
                delta.added_vias.push(via.id);
                delta.touched_nets.insert(via.net);
                delta.expand_bounds(via_bounds(&via));
                let pos = idx.min(project.vias.len());
                project.vias.insert(pos, via);
            }
        }
        project.next_id = mark.saved_next_id;
        delta
    }
}

/// Lightweight O(1)-CoW checkpoint of ONLY `project.tracks`, `project.vias`,
/// and `project.next_id`.
///
/// Replaces `Project::clone()` when calling opaque sub-routers (`connect_pad_pair`,
/// `reroute_victims`, `route_pair_connect_with_context`) that mutate `tracks` and
/// `vias` directly: avoids cloning `library`, `fills`, `instances`, `sheets`,
/// `wires`, and `rules` on every speculative trial!
#[derive(Clone, Debug)]
pub struct CopperCheckpoint {
    tracks: Shared<Vec<Track>>,
    vias: Shared<Vec<Via>>,
    next_id: Id,
}

impl CopperCheckpoint {
    /// Capture an O(1) CoW handle to current copper state.
    #[inline]
    pub fn capture(project: &Project) -> Self {
        Self {
            tracks: project.tracks.clone(),
            vias: project.vias.clone(),
            next_id: project.next_id,
        }
    }

    /// Restore `project`'s copper state in O(1) pointer swap without allocating.
    #[inline]
    pub fn restore(self, project: &mut Project) {
        project.tracks = self.tracks;
        project.vias = self.vias;
        project.next_id = self.next_id;
    }

    /// Compute exact added/modified track and via IDs introduced since `self`
    /// was captured (for feeding directly into [`SpatialDirtyBoxDrc`]).
    pub fn diff_dirty_ids(&self, project: &Project) -> (Vec<Id>, Vec<Id>) {
        let old_tracks: BTreeMap<Id, &Track> = self.tracks.iter().map(|t| (t.id, t)).collect();
        let old_vias: BTreeMap<Id, &Via> = self.vias.iter().map(|v| (v.id, v)).collect();
        let mut dirty_tracks = Vec::new();
        for t in project.tracks.iter() {
            if old_tracks.get(&t.id).is_none_or(|old| *old != t) {
                dirty_tracks.push(t.id);
            }
        }
        let mut dirty_vias = Vec::new();
        for v in project.vias.iter() {
            if old_vias.get(&v.id).is_none_or(|old| *old != v) {
                dirty_vias.push(v.id);
            }
        }
        (dirty_tracks, dirty_vias)
    }
}

// =============================================================================
// SpatialDirtyBoxDrc — O(k) Incremental Dirty-Box Foreign Clearance Index
// =============================================================================

/// One clearance or board-edge violation detected inside a dirty box.
#[derive(Clone, Debug, PartialEq)]
pub struct DirtyViolation {
    pub object_id: Id,
    pub object_kind: CopperObject,
    pub other_kind: CopperObject,
    pub required_clearance_mm: f64,
    pub reason: String,
}

/// Result of an incremental dirty-box clearance query.
#[derive(Clone, Debug, Default)]
pub struct DirtyDrcOutcome {
    pub clean: bool,
    pub violations: Vec<DirtyViolation>,
    pub pairs_checked: usize,
}

#[derive(Clone)]
struct IndexedPad {
    net: Id,
    layers: Vec<CopperLayer>,
    ring: CopperRing,
    bounds: Bounds,
}

#[derive(Clone)]
struct IndexedTrack {
    net: Id,
    layer: CopperLayer,
    ring: CopperRing,
    bounds: Bounds,
    cells: Vec<(CopperLayer, i32, i32)>,
}

#[derive(Clone)]
struct IndexedVia {
    net: Id,
    layers: Vec<CopperLayer>,
    ring: CopperRing,
    bounds: Bounds,
    cells: Vec<(CopperLayer, i32, i32)>,
}

/// Deterministic uniform-grid spatial index for O(1)-bucket dirty-box foreign
/// clearance checking (`other_net != item_net`) and board-edge verification.
///
/// Built once from static pads + board edges, then maintained incrementally
/// across track/via additions, replacements, removals, and rollbacks.
pub struct SpatialDirtyBoxDrc {
    board_edges: BoardEdges,
    stack_layers: Vec<CopperLayer>,
    max_clearance_mm: f64,
    pads: Vec<IndexedPad>,
    pad_grid: BTreeMap<(CopperLayer, i32, i32), Vec<usize>>,
    tracks: BTreeMap<Id, IndexedTrack>,
    track_grid: BTreeMap<(CopperLayer, i32, i32), BTreeSet<Id>>,
    vias: BTreeMap<Id, IndexedVia>,
    via_grid: BTreeMap<(CopperLayer, i32, i32), BTreeSet<Id>>,
}

impl SpatialDirtyBoxDrc {
    /// Build the static pad index + initial dynamic track/via index from `project`.
    pub fn build(project: &Project) -> Self {
        let board_edges = BoardEdges::of(project);
        let stack_layers = project.stackup.layers();
        let rules = BoardRules::of(project);
        let mut max_clr = rules
            .clearance(CopperObject::Track, None, CopperObject::Track, None)
            .max(rules.clearance(CopperObject::Pad, None, CopperObject::Track, None))
            .max(rules.clearance(CopperObject::Via, None, CopperObject::Track, None))
            .max(rules.clearance(CopperObject::Track, None, CopperObject::BoardEdge, None));
        for nc in &project.rules.net_classes {
            if let Some(c) = nc.clearance_nm {
                max_clr = max_clr.max(c.to_mm_f64());
            }
        }
        for cc in &project.rules.class_clearances {
            max_clr = max_clr.max(cc.nm.to_mm_f64());
        }

        let world_pads: Vec<WorldPad> = layout::pads(project);
        let mut pads = Vec::with_capacity(world_pads.len());
        let mut pad_grid: BTreeMap<(CopperLayer, i32, i32), Vec<usize>> = BTreeMap::new();

        for wp in &world_pads {
            let ring = CopperRing::of_pad(wp);
            let Some(bounds) = ring.bounds else {
                continue;
            };
            let layers: Vec<CopperLayer> =
                stack_layers.iter().copied().filter(|&l| wp.on(l)).collect();
            let pidx = pads.len();
            for &l in &layers {
                for (cx, cy) in grid_cells_for(&bounds) {
                    pad_grid.entry((l, cx, cy)).or_default().push(pidx);
                }
            }
            pads.push(IndexedPad {
                net: wp.net,
                layers,
                ring,
                bounds,
            });
        }

        let mut index = Self {
            board_edges,
            stack_layers,
            max_clearance_mm: max_clr.max(0.1),
            pads,
            pad_grid,
            tracks: BTreeMap::new(),
            track_grid: BTreeMap::new(),
            vias: BTreeMap::new(),
            via_grid: BTreeMap::new(),
        };

        for t in project.tracks.iter() {
            index.upsert_track(project, t);
        }
        for v in project.vias.iter() {
            index.upsert_via(project, v);
        }
        index
    }

    /// Incrementally insert or replace a single track in the dynamic spatial grid.
    pub fn upsert_track(&mut self, _project: &Project, track: &Track) {
        self.remove_track(track.id);
        let ring = CopperRing::of_track(track);
        let Some(bounds) = ring.bounds else {
            return;
        };
        let mut cells = Vec::new();
        for (cx, cy) in grid_cells_for(&bounds) {
            let key = (track.layer, cx, cy);
            self.track_grid.entry(key).or_default().insert(track.id);
            cells.push(key);
        }
        self.tracks.insert(
            track.id,
            IndexedTrack {
                net: track.net,
                layer: track.layer,
                ring,
                bounds,
                cells,
            },
        );
    }

    /// Incrementally remove a track from the dynamic spatial grid.
    pub fn remove_track(&mut self, id: Id) {
        if let Some(old) = self.tracks.remove(&id) {
            for key in old.cells {
                if let Some(bucket) = self.track_grid.get_mut(&key) {
                    bucket.remove(&id);
                    if bucket.is_empty() {
                        self.track_grid.remove(&key);
                    }
                }
            }
        }
    }

    /// Incrementally insert or replace a single via in the dynamic spatial grid.
    pub fn upsert_via(&mut self, _project: &Project, via: &Via) {
        self.remove_via(via.id);
        let ring = CopperRing::of_via(via);
        let Some(bounds) = ring.bounds else {
            return;
        };
        let layers: Vec<CopperLayer> = self
            .stack_layers
            .iter()
            .copied()
            .filter(|&l| via_span_touches(via.span, l, &self.stack_layers))
            .collect();
        let mut cells = Vec::new();
        for &l in &layers {
            for (cx, cy) in grid_cells_for(&bounds) {
                let key = (l, cx, cy);
                self.via_grid.entry(key).or_default().insert(via.id);
                cells.push(key);
            }
        }
        self.vias.insert(
            via.id,
            IndexedVia {
                net: via.net,
                layers,
                ring,
                bounds,
                cells,
            },
        );
    }

    /// Incrementally remove a via from the dynamic spatial grid.
    pub fn remove_via(&mut self, id: Id) {
        if let Some(old) = self.vias.remove(&id) {
            for key in old.cells {
                if let Some(bucket) = self.via_grid.get_mut(&key) {
                    bucket.remove(&id);
                    if bucket.is_empty() {
                        self.via_grid.remove(&key);
                    }
                }
            }
        }
    }

    /// Synchronize the spatial index with a [`DirtyBoxDelta`] applied to `project`.
    pub fn apply_delta(&mut self, project: &Project, delta: &DirtyBoxDelta) {
        for &id in &delta.removed_tracks {
            self.remove_track(id);
        }
        for &id in &delta.removed_vias {
            self.remove_via(id);
        }
        let upsert_t: BTreeSet<Id> = delta
            .added_tracks
            .iter()
            .chain(delta.replaced_tracks.iter())
            .copied()
            .collect();
        if !upsert_t.is_empty() {
            for t in project.tracks.iter() {
                if upsert_t.contains(&t.id) {
                    self.upsert_track(project, t);
                }
            }
        }
        let upsert_v: BTreeSet<Id> = delta.added_vias.iter().copied().collect();
        if !upsert_v.is_empty() {
            for v in project.vias.iter() {
                if upsert_v.contains(&v.id) {
                    self.upsert_via(project, v);
                }
            }
        }
    }

    /// Synchronize the dynamic grid against `project` in O(N_changed) when an
    /// external helper mutated `project.tracks` / `project.vias`.
    pub fn sync_from_project(&mut self, project: &Project) {
        let live_t: BTreeSet<Id> = project.tracks.iter().map(|t| t.id).collect();
        let stale_t: Vec<Id> = self
            .tracks
            .keys()
            .copied()
            .filter(|id| !live_t.contains(id))
            .collect();
        for id in stale_t {
            self.remove_track(id);
        }
        for t in project.tracks.iter() {
            let needs_update = match self.tracks.get(&t.id) {
                None => true,
                Some(it) => {
                    it.layer != t.layer
                        || it.net != t.net
                        || track_bounds(t).is_some_and(|b| b != it.bounds)
                }
            };
            if needs_update {
                self.upsert_track(project, t);
            }
        }

        let live_v: BTreeSet<Id> = project.vias.iter().map(|v| v.id).collect();
        let stale_v: Vec<Id> = self
            .vias
            .keys()
            .copied()
            .filter(|id| !live_v.contains(id))
            .collect();
        for id in stale_v {
            self.remove_via(id);
        }
        for v in project.vias.iter() {
            let needs_update = match self.vias.get(&v.id) {
                None => true,
                Some(iv) => iv.net != v.net || via_bounds(v) != iv.bounds,
            };
            if needs_update {
                self.upsert_via(project, v);
            }
        }
    }

    /// Check ONLY the specified `dirty_tracks` and `dirty_vias` against nearby
    /// foreign copper (pads, tracks, vias) and board edges using the spatial grid.
    ///
    /// Runs in `O(dirty_count × local_bucket_density)` instead of `O(board²)`.
    pub fn check_dirty(
        &self,
        project: &Project,
        dirty_tracks: &[Id],
        dirty_vias: &[Id],
    ) -> DirtyDrcOutcome {
        let rules = BoardRules::of(project);
        let mut violations = Vec::new();
        let mut pairs_checked = 0usize;
        let reach = self.max_clearance_mm + 0.05;

        // 1. Check dirty tracks.
        for &tid in dirty_tracks {
            let Some(tr) = self.tracks.get(&tid) else {
                continue;
            };
            // Board edge clearance.
            let edge_lim = rules.clearance(
                CopperObject::Track,
                Some(tr.net),
                CopperObject::BoardEdge,
                None,
            );
            if !matches!(
                self.board_edges.verdict(&tr.ring, edge_lim),
                EdgeVerdict::Clear
            ) {
                violations.push(DirtyViolation {
                    object_id: tid,
                    object_kind: CopperObject::Track,
                    other_kind: CopperObject::BoardEdge,
                    required_clearance_mm: edge_lim,
                    reason: "track violates board-edge clearance".into(),
                });
            }

            let query_box = expand_bounds(&tr.bounds, reach);
            let mut seen_pads = BTreeSet::new();
            let mut seen_tracks = BTreeSet::new();
            let mut seen_vias = BTreeSet::new();

            for (cx, cy) in grid_cells_for(&query_box) {
                let key = (tr.layer, cx, cy);
                if let Some(p_list) = self.pad_grid.get(&key) {
                    for &pi in p_list {
                        if !seen_pads.insert(pi) {
                            continue;
                        }
                        let pad = &self.pads[pi];
                        if pad.net == tr.net {
                            continue;
                        }
                        if !pad.layers.contains(&tr.layer) {
                            continue;
                        }
                        let lim = rules.clearance(
                            CopperObject::Track,
                            Some(tr.net),
                            CopperObject::Pad,
                            Some(pad.net),
                        );
                        if !expand_bounds(&tr.bounds, lim + 0.02).intersects(&pad.bounds) {
                            continue;
                        }
                        pairs_checked += 1;
                        if tr.ring.closer_than(&pad.ring, lim) {
                            violations.push(DirtyViolation {
                                object_id: tid,
                                object_kind: CopperObject::Track,
                                other_kind: CopperObject::Pad,
                                required_clearance_mm: lim,
                                reason: "track violates pad clearance".into(),
                            });
                        }
                    }
                }
                if let Some(t_list) = self.track_grid.get(&key) {
                    for &other_id in t_list {
                        if other_id == tid || !seen_tracks.insert(other_id) {
                            continue;
                        }
                        let Some(other) = self.tracks.get(&other_id) else {
                            continue;
                        };
                        if other.net == tr.net {
                            continue;
                        }
                        let lim = rules.clearance(
                            CopperObject::Track,
                            Some(tr.net),
                            CopperObject::Track,
                            Some(other.net),
                        );
                        if !expand_bounds(&tr.bounds, lim + 0.02).intersects(&other.bounds) {
                            continue;
                        }
                        pairs_checked += 1;
                        if tr.ring.closer_than(&other.ring, lim) {
                            violations.push(DirtyViolation {
                                object_id: tid,
                                object_kind: CopperObject::Track,
                                other_kind: CopperObject::Track,
                                required_clearance_mm: lim,
                                reason: "track violates track clearance".into(),
                            });
                        }
                    }
                }
                if let Some(v_list) = self.via_grid.get(&key) {
                    for &vid in v_list {
                        if !seen_vias.insert(vid) {
                            continue;
                        }
                        let Some(via) = self.vias.get(&vid) else {
                            continue;
                        };
                        if via.net == tr.net {
                            continue;
                        }
                        let lim = rules.clearance(
                            CopperObject::Track,
                            Some(tr.net),
                            CopperObject::Via,
                            Some(via.net),
                        );
                        if !expand_bounds(&tr.bounds, lim + 0.02).intersects(&via.bounds) {
                            continue;
                        }
                        pairs_checked += 1;
                        if tr.ring.closer_than(&via.ring, lim) {
                            violations.push(DirtyViolation {
                                object_id: tid,
                                object_kind: CopperObject::Track,
                                other_kind: CopperObject::Via,
                                required_clearance_mm: lim,
                                reason: "track violates via clearance".into(),
                            });
                        }
                    }
                }
            }
        }

        // 2. Check dirty vias.
        for &vid in dirty_vias {
            let Some(via) = self.vias.get(&vid) else {
                continue;
            };
            let edge_lim = rules.clearance(
                CopperObject::Via,
                Some(via.net),
                CopperObject::BoardEdge,
                None,
            );
            if !matches!(
                self.board_edges.verdict(&via.ring, edge_lim),
                EdgeVerdict::Clear
            ) {
                violations.push(DirtyViolation {
                    object_id: vid,
                    object_kind: CopperObject::Via,
                    other_kind: CopperObject::BoardEdge,
                    required_clearance_mm: edge_lim,
                    reason: "via violates board-edge clearance".into(),
                });
            }

            let query_box = expand_bounds(&via.bounds, reach);
            let mut seen_pads = BTreeSet::new();
            let mut seen_tracks = BTreeSet::new();
            let mut seen_vias = BTreeSet::new();

            for &layer in &via.layers {
                for (cx, cy) in grid_cells_for(&query_box) {
                    let key = (layer, cx, cy);
                    if let Some(p_list) = self.pad_grid.get(&key) {
                        for &pi in p_list {
                            if !seen_pads.insert(pi) {
                                continue;
                            }
                            let pad = &self.pads[pi];
                            if pad.net == via.net {
                                continue;
                            }
                            let lim = rules.clearance(
                                CopperObject::Via,
                                Some(via.net),
                                CopperObject::Pad,
                                Some(pad.net),
                            );
                            if !expand_bounds(&via.bounds, lim + 0.02).intersects(&pad.bounds) {
                                continue;
                            }
                            pairs_checked += 1;
                            if via.ring.closer_than(&pad.ring, lim) {
                                violations.push(DirtyViolation {
                                    object_id: vid,
                                    object_kind: CopperObject::Via,
                                    other_kind: CopperObject::Pad,
                                    required_clearance_mm: lim,
                                    reason: "via violates pad clearance".into(),
                                });
                            }
                        }
                    }
                    if let Some(t_list) = self.track_grid.get(&key) {
                        for &tid in t_list {
                            if !seen_tracks.insert(tid) {
                                continue;
                            }
                            let Some(tr) = self.tracks.get(&tid) else {
                                continue;
                            };
                            if tr.net == via.net {
                                continue;
                            }
                            let lim = rules.clearance(
                                CopperObject::Via,
                                Some(via.net),
                                CopperObject::Track,
                                Some(tr.net),
                            );
                            if !expand_bounds(&via.bounds, lim + 0.02).intersects(&tr.bounds) {
                                continue;
                            }
                            pairs_checked += 1;
                            if via.ring.closer_than(&tr.ring, lim) {
                                violations.push(DirtyViolation {
                                    object_id: vid,
                                    object_kind: CopperObject::Via,
                                    other_kind: CopperObject::Track,
                                    required_clearance_mm: lim,
                                    reason: "via violates track clearance".into(),
                                });
                            }
                        }
                    }
                    if let Some(v_list) = self.via_grid.get(&key) {
                        for &other_vid in v_list {
                            if other_vid == vid || !seen_vias.insert(other_vid) {
                                continue;
                            }
                            let Some(other) = self.vias.get(&other_vid) else {
                                continue;
                            };
                            if other.net == via.net {
                                continue;
                            }
                            let lim = rules.clearance(
                                CopperObject::Via,
                                Some(via.net),
                                CopperObject::Via,
                                Some(other.net),
                            );
                            if !expand_bounds(&via.bounds, lim + 0.02).intersects(&other.bounds) {
                                continue;
                            }
                            pairs_checked += 1;
                            if via.ring.closer_than(&other.ring, lim) {
                                violations.push(DirtyViolation {
                                    object_id: vid,
                                    object_kind: CopperObject::Via,
                                    other_kind: CopperObject::Via,
                                    required_clearance_mm: lim,
                                    reason: "via violates via clearance".into(),
                                });
                            }
                        }
                    }
                }
            }
        }

        DirtyDrcOutcome {
            clean: violations.is_empty(),
            violations,
            pairs_checked,
        }
    }
}

/// Combined incremental copper workspace: [`CopperJournal`] + [`SpatialDirtyBoxDrc`]
/// + lazily cached authoritative [`CopperGraph`].
///
/// Speculative trials check [`SpatialDirtyBoxDrc`] first in `O(k)` time and
/// immediately reject clearance violations without ever touching `CopperGraph::of`
/// or `layout::checks`!
pub struct IncrementalCopperState {
    pub journal: CopperJournal,
    pub spatial_drc: SpatialDirtyBoxDrc,
    cached_graph: Option<CopperGraph>,
    dirty_nets: BTreeSet<Id>,
}

impl IncrementalCopperState {
    pub fn build(project: &Project) -> Self {
        Self {
            journal: CopperJournal::new(),
            spatial_drc: SpatialDirtyBoxDrc::build(project),
            cached_graph: Some(CopperGraph::of(project)),
            dirty_nets: BTreeSet::new(),
        }
    }

    #[inline]
    pub fn mark(&self, project: &Project) -> JournalMark {
        self.journal.mark(project)
    }

    #[inline]
    pub fn commit(&mut self) {
        self.journal.commit();
    }

    /// Apply edits with journal tracking and incremental spatial DRC update.
    pub fn apply_edits(
        &mut self,
        project: &mut Project,
        edits: RouteEditSet,
    ) -> Result<DirtyBoxDelta> {
        let delta = self.journal.apply_route_edits(project, edits)?;
        if !delta.is_empty() {
            self.spatial_drc.apply_delta(project, &delta);
            self.dirty_nets.extend(delta.touched_nets.iter().copied());
            self.cached_graph = None;
        }
        Ok(delta)
    }

    /// Push a track directly with journal + spatial DRC update.
    pub fn push_track(&mut self, project: &mut Project, track: Track) -> DirtyBoxDelta {
        let delta = self.journal.push_track(project, track);
        if !delta.is_empty() {
            self.spatial_drc.apply_delta(project, &delta);
            self.dirty_nets.extend(delta.touched_nets.iter().copied());
            self.cached_graph = None;
        }
        delta
    }

    /// Unroute unlocked nets in-place with journal + spatial DRC update.
    pub fn unroute_nets(&mut self, project: &mut Project, nets: &[Id]) -> DirtyBoxDelta {
        let delta = self
            .journal
            .unroute_nets_preserving_stitching(project, nets);
        if !delta.is_empty() {
            self.spatial_drc.apply_delta(project, &delta);
            self.dirty_nets.extend(delta.touched_nets.iter().copied());
            self.cached_graph = None;
        }
        delta
    }

    /// Roll back to `mark`, restoring `project` and `spatial_drc` in `O(delta)`.
    pub fn rollback(&mut self, project: &mut Project, mark: JournalMark) -> DirtyBoxDelta {
        let delta = self.journal.rollback(project, mark);
        if !delta.is_empty() {
            self.spatial_drc.apply_delta(project, &delta);
            self.dirty_nets.extend(delta.touched_nets.iter().copied());
            self.cached_graph = None;
        }
        delta
    }

    /// Synchronize after an external mutation to `project.tracks` / `project.vias`.
    pub fn sync_external(&mut self, project: &Project) {
        self.spatial_drc.sync_from_project(project);
        self.cached_graph = None;
    }

    /// Fast dirty-box foreign clearance check for a [`DirtyBoxDelta`].
    pub fn dirty_box_clean(&self, project: &Project, delta: &DirtyBoxDelta) -> bool {
        let dt = delta.dirty_track_ids();
        self.spatial_drc
            .check_dirty(project, &dt, &delta.added_vias)
            .clean
    }

    /// Lazily obtain the authoritative [`CopperGraph`], rebuilding ONLY if a
    /// copper mutation invalidated it since the last query.
    pub fn copper_graph(&mut self, project: &Project) -> &CopperGraph {
        if self.cached_graph.is_none() {
            self.dirty_nets.clear();
        }
        self.cached_graph
            .get_or_insert_with(|| CopperGraph::of(project))
    }

    /// Count open airwires inside `scope` using the lazily cached `CopperGraph`.
    pub fn open_count(&mut self, project: &Project, scope: Option<&BTreeSet<Id>>) -> usize {
        let g = self.copper_graph(project);
        g.airwires()
            .into_iter()
            .filter(|(a, _)| scope.is_none_or(|s| s.contains(&a.net)))
            .count()
    }
}

fn expand_bounds(b: &Bounds, d: f64) -> Bounds {
    Bounds {
        min: [b.min[0] - d, b.min[1] - d],
        max: [b.max[0] + d, b.max[1] + d],
    }
}

fn track_bounds(t: &Track) -> Option<Bounds> {
    let hw = t.width_mm() * 0.5;
    Bounds::of([t.start_mm(), t.end_mm()]).map(|b| expand_bounds(&b, hw))
}

fn via_bounds(v: &Via) -> Bounds {
    let p = v.position_mm();
    let r = v.diameter_mm() * 0.5;
    Bounds {
        min: [p[0] - r, p[1] - r],
        max: [p[0] + r, p[1] + r],
    }
}

fn grid_cells_for(bounds: &Bounds) -> Vec<(i32, i32)> {
    let x0 = (bounds.min[0] / GRID_CELL_MM).floor() as i32;
    let x1 = (bounds.max[0] / GRID_CELL_MM).floor() as i32;
    let y0 = (bounds.min[1] / GRID_CELL_MM).floor() as i32;
    let y1 = (bounds.max[1] / GRID_CELL_MM).floor() as i32;
    let mut cells = Vec::with_capacity(((x1 - x0 + 1).max(1) * (y1 - y0 + 1).max(1)) as usize);
    for x in x0..=x1 {
        for y in y0..=y1 {
            cells.push((x, y));
        }
    }
    cells
}

fn via_span_touches(span: ViaSpan, layer: CopperLayer, stack: &[CopperLayer]) -> bool {
    match span {
        ViaSpan::Through => true,
        ViaSpan::Blind {
            start_layer,
            end_layer,
        }
        | ViaSpan::Buried {
            start_layer,
            end_layer,
        }
        | ViaSpan::Microvia {
            start_layer,
            end_layer,
        } => {
            let (Some(ia), Some(ib), Some(il)) = (
                stack.iter().position(|&l| l == start_layer),
                stack.iter().position(|&l| l == end_layer),
                stack.iter().position(|&l| l == layer),
            ) else {
                return false;
            };
            let (lo, hi) = (ia.min(ib), ia.max(ib));
            il >= lo && il <= hi
        }
    }
}
