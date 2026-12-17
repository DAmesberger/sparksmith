//! Sparksmith v0.3.0 Track 1 — Full Topological Sketch Kernel (`Opus B1`).
//!
//! Stores routed wires as reduced [`HomotopyWord`]s with coupled differential-pair
//! [`RibbonToken`]s on a static integer-nm Constrained Delaunay Triangulation
//! ([`StaticCdt`]):
//! - Exact integer `i64`/`i128` Maley cut verification ([`maley`]) + Lagrangian
//!   cut congestion duals ([`CutCongestionDuals`], `λ_e`) exported cleanly for
//!   Track 3's Benders/Lagrangian outer placement co-optimization loop.
//! - Implicit collision-free global push-shove via rubber-band shortest-path
//!   tightening ([`rubber_band`]).
//! - Zero-rip-up homotopy-preserving component moves ([`Sketch::transport_words`]).
//! - Octilinear (45°/90°) materialization, closed-form concentric parallel bundle
//!   chamfers (`b = a + (2 - √2) · p ≈ a + 0.585786 · p`), and deterministic
//!   Bland's-rule Octilinear Compaction LP ([`realize_lp`]).
//! - Type-safe exclusive reference plane enforcement (`SigLayer` has no variant
//!   for `LayerRole::Reference { exclusive: true }`, e.g. L2 GND).

pub mod homotopy;
pub mod maley;
pub mod realize_lp;
pub mod rubber_band;
pub mod static_cdt;

pub use homotopy::{
    EdgeOccupancy, HomotopyStep, HomotopyWord, RibbonToken, SketchJournal, SketchJournalMark,
    SketchJournalOp, chord_is_planar_in_triangle,
};
pub use maley::{
    CutCongestionDuals, CutEdgeId, CutForceSensitivity, DUAL_MICRO_SCALE, MaleyCutReport,
    evaluate_cdt_cut, evaluate_extra_cut, exact_tokens_demand_nm,
};
pub use realize_lp::{
    BISECTOR_SHOVE_NANO, BundleChamferResult, CompactionLpStatus, CompactionResult,
    MaterializedPolyline, OctilinearAudit, OctilinearCompactor, SQRT2_NANO, TWO_MINUS_SQRT2_NANO,
    audit_octilinear_polyline, bisector_shove_shortfall_nm, bundle_chamfer_leg_nm,
    chamfer_all_sharp_corners_nm, chamfer_parallel_bundle_90, materialize_tightened_chain,
    octilinearize_polyline_nm, offset_octilinear_polyline_nm, polyline_length_nm,
};
pub use rubber_band::{
    TightenedChain, TightenedWire, TransportResult, edge_slot_anchor_nm, tighten_wire_rubber_band,
    transport_words_across_move,
};
pub use static_cdt::{
    CdtEdge, CdtTri, CdtVertex, EdgeId, NmCoord, ObstacleId, ObstacleKind, OctDir, PointI64,
    SigLayer, StaticCdt, StaticObstacle, TriId, VertexId, ViaActivationError, ViaSiteId,
    ViaSiteNode, WireId, isqrt_i128, point_in_triangle_inclusive, point_segment_dist_nm,
    segments_cross_strict,
};

use crate::model::Project;
use std::cmp::Reverse;
use std::collections::{BTreeMap, BTreeSet, BinaryHeap};

/// Full Opus B1 Topological Sketch state for a board placement pose.
#[derive(Clone, Debug)]
pub struct Sketch {
    pub cdt: StaticCdt,
    pub occ: BTreeMap<(EdgeId, SigLayer), EdgeOccupancy>,
    pub wires: BTreeMap<WireId, HomotopyWord>,
    /// Lazily generated non-Delaunay Maley extra cuts `(obs_a, obs_b, layer) -> ordered tokens`.
    pub extra_cuts: BTreeMap<(ObstacleId, ObstacleId, SigLayer), Vec<RibbonToken>>,
    pub duals: CutCongestionDuals,
    pub journal: SketchJournal,
    next_wire_id: u32,
}

impl Sketch {
    /// Construct an empty [`Sketch`] over a prebuilt [`StaticCdt`].
    pub fn new(cdt: StaticCdt) -> Self {
        Self {
            cdt,
            occ: BTreeMap::new(),
            wires: BTreeMap::new(),
            extra_cuts: BTreeMap::new(),
            duals: CutCongestionDuals::default(),
            journal: SketchJournal::default(),
            next_wire_id: 1,
        }
    }

    /// Construct a [`Sketch`] directly from a [`Project`]'s static geometry.
    pub fn from_project(project: &Project) -> Self {
        Self::new(StaticCdt::from_project(project))
    }

    /// Allocate the next deterministic [`WireId`].
    pub fn alloc_wire_id(&mut self) -> WireId {
        let id = WireId(self.next_wire_id);
        self.next_wire_id = self.next_wire_id.saturating_add(1);
        id
    }

    /// Capture an undo mark for $O(\text{path length})$ speculative rollback.
    #[inline]
    pub fn mark(&self) -> SketchJournalMark {
        self.journal.mark()
    }

    /// Commit a [`HomotopyWord`] into the sketch in $O(\text{path length})$ time:
    /// splices its [`RibbonToken`] into every crossed edge's [`EdgeOccupancy`],
    /// activates any via sites (enforcing antipad copper-web minimums), and logs
    /// reversible undo operations in [`SketchJournal`].
    pub fn commit_word(&mut self, mut word: HomotopyWord) -> Result<WireId, ViaActivationError> {
        word.reduce_backtracks();
        let mark = self.journal.mark();
        let wid = word.wire_id;
        if wid.0 >= self.next_wire_id {
            self.next_wire_id = wid.0.saturating_add(1);
        }

        // 1. Activate any via sites referenced by this word.
        let net = word.ribbon.primary_net();
        for site in word.used_via_sites() {
            let already_active = self
                .cdt
                .via_sites
                .get(site.0 as usize)
                .and_then(|s| s.active_net);
            if already_active.is_none() {
                if let Err(err) = self.cdt.activate_via_site(site, net) {
                    self.rollback(mark);
                    return Err(err);
                }
                self.journal.push(SketchJournalOp::ActivatedVia(site));
            }
        }

        // 2. Splice ribbon token into every crossed edge's ordered slot list.
        for step in &mut word.steps {
            if let HomotopyStep::Cross {
                edge, layer, slot, ..
            } = step
            {
                let eo = self.occ.entry((*edge, *layer)).or_default();
                let inserted = eo.insert_at(*slot as usize, word.ribbon.clone());
                *slot = inserted;
            }
        }

        self.wires.insert(wid, word);
        self.journal.push(SketchJournalOp::AddedWire(wid));
        Ok(wid)
    }

    /// Rip up a single wire in $O(\text{path length})$ time, preserving relative
    /// sibling slot order on every edge and deactivating unreferenced via sites.
    pub fn remove_word(&mut self, wire_id: WireId) -> Option<HomotopyWord> {
        let word = self.wires.remove(&wire_id)?;
        for (edge, layer) in word.crossed_edges() {
            if let Some(eo) = self.occ.get_mut(&(edge, layer)) {
                eo.remove_wire(wire_id);
                if eo.is_empty() {
                    self.occ.remove(&(edge, layer));
                }
            }
        }
        // Deactivate any via site no longer referenced by any remaining wire.
        for site in word.used_via_sites() {
            let still_used = self
                .wires
                .values()
                .any(|w| w.used_via_sites().contains(&site));
            if !still_used
                && let Some(prev_net) = self
                    .cdt
                    .via_sites
                    .get(site.0 as usize)
                    .and_then(|s| s.active_net)
            {
                self.cdt.deactivate_via_site(site);
                self.journal
                    .push(SketchJournalOp::DeactivatedVia { site, prev_net });
            }
        }
        self.journal
            .push(SketchJournalOp::RemovedWire(word.clone()));
        Some(word)
    }

    /// Undo every sketch mutation back to `mark` in $O(\text{delta})$ time.
    pub fn rollback(&mut self, mark: SketchJournalMark) {
        let ops = self.journal.drain_since(mark);
        for op in ops {
            match op {
                SketchJournalOp::AddedWire(wid) => {
                    if let Some(word) = self.wires.remove(&wid) {
                        for (edge, layer) in word.crossed_edges() {
                            if let Some(eo) = self.occ.get_mut(&(edge, layer)) {
                                eo.remove_wire(wid);
                                if eo.is_empty() {
                                    self.occ.remove(&(edge, layer));
                                }
                            }
                        }
                    }
                }
                SketchJournalOp::RemovedWire(word) => {
                    let wid = word.wire_id;
                    for step in &word.steps {
                        if let HomotopyStep::Cross {
                            edge, layer, slot, ..
                        } = *step
                        {
                            let eo = self.occ.entry((edge, layer)).or_default();
                            eo.insert_at(slot as usize, word.ribbon.clone());
                        }
                    }
                    self.wires.insert(wid, word);
                }
                SketchJournalOp::ActivatedVia(site) => {
                    self.cdt.deactivate_via_site(site);
                }
                SketchJournalOp::DeactivatedVia { site, prev_net } => {
                    let _ = self.cdt.activate_via_site(site, prev_net);
                }
            }
        }
    }

    /// Register a lazily discovered non-Delaunay extra Maley cut between two
    /// static obstacles `(obs_a, obs_b)` on `layer`.
    pub fn register_extra_cut(
        &mut self,
        obs_a: ObstacleId,
        obs_b: ObstacleId,
        layer: SigLayer,
        crossing_tokens: Vec<RibbonToken>,
    ) {
        let (lo, hi) = if obs_a.0 <= obs_b.0 {
            (obs_a, obs_b)
        } else {
            (obs_b, obs_a)
        };
        self.extra_cuts.insert((lo, hi, layer), crossing_tokens);
    }

    /// Evaluate exact integer `i64`/`i128` Maley cut feasibility across every
    /// occupied CDT edge AND every lazily registered non-Delaunay extra cut.
    pub fn verify_all_maley_cuts(&self) -> Vec<MaleyCutReport> {
        let mut reports = Vec::new();
        for (&(eid, layer), eo) in &self.occ {
            if let Some(rep) = evaluate_cdt_cut(&self.cdt, eid, layer, Some(eo)) {
                reports.push(rep);
            }
        }
        for (&(oa, ob, layer), tokens) in &self.extra_cuts {
            if let Some(rep) = evaluate_extra_cut(&self.cdt, oa, ob, layer, tokens) {
                reports.push(rep);
            }
        }
        reports
    }

    /// Return only violated Maley cuts (`overflow_nm > 0`).
    pub fn violated_maley_cuts(&self) -> Vec<MaleyCutReport> {
        self.verify_all_maley_cuts()
            .into_iter()
            .filter(|r| !r.is_feasible())
            .collect()
    }

    /// Update Lagrangian cut congestion duals `λ_e` from current exact Maley
    /// cut capacities and return a reference to [`CutCongestionDuals`].
    pub fn update_congestion_duals(
        &mut self,
        present_step_micro: i64,
        history_inc_micro: i64,
        reference_pitch_nm: NmCoord,
    ) -> &CutCongestionDuals {
        let reports = self.verify_all_maley_cuts();
        self.duals.subgradient_update(
            &reports,
            present_step_micro,
            history_inc_micro,
            reference_pitch_nm,
        );
        &self.duals
    }

    /// Export exact Benders placement force sensitivities (`λ_e / pitch_e`) for
    /// Track 3's outer co-optimization loop.
    pub fn export_force_sensitivities(&self) -> Vec<CutForceSensitivity> {
        self.duals.export_force_sensitivities(&self.cdt)
    }

    /// Tighten every committed wire in the sketch into its shortest-path
    /// rubber-band geometry (implicit global collision-free push-shove) and
    /// automatically record any lazily discovered non-Delaunay pinch cuts.
    pub fn tighten_all(&mut self) -> BTreeMap<WireId, TightenedWire> {
        let mut out = BTreeMap::new();
        let mut new_extras: Vec<(ObstacleId, ObstacleId, SigLayer, RibbonToken)> = Vec::new();
        for (&wid, word) in &self.wires {
            let tw = tighten_wire_rubber_band(&self.cdt, word, &self.occ);
            for &(oa, ob, layer) in &tw.lazy_pinch_cuts {
                new_extras.push((oa, ob, layer, word.ribbon.clone()));
            }
            out.insert(wid, tw);
        }
        for (oa, ob, layer, tok) in new_extras {
            let entry = self.extra_cuts.entry((oa, ob, layer)).or_default();
            if !entry.iter().any(|t| t.wire_id() == tok.wire_id()) {
                entry.push(tok);
            }
        }
        out
    }

    /// **Homotopy-Preserving Zero-Rip-Up Component Move (`transport_words`):**
    /// Move unlocked obstacles according to `moved_obstacles` (`ObstacleId -> new_pos_nm`),
    /// rebuild the static triangulation once, and transport every un-swept
    /// wire's homotopy word into the new triangulation with **zero rip-up**.
    ///
    /// Locked obstacles are structurally immutable (`locked_drift_nm == 0`).
    /// Only wires physically swept across by a moved obstacle are listed in
    /// `TransportResult::swept_wires`.
    pub fn transport_words(
        &self,
        moved_obstacles: &BTreeMap<ObstacleId, PointI64>,
    ) -> (Self, TransportResult) {
        let new_cdt = self.cdt.with_moved_obstacles(moved_obstacles);
        let (new_wires, new_occ, result) = transport_words_across_move(
            &self.cdt,
            &self.wires,
            &self.occ,
            moved_obstacles,
            &new_cdt,
        );
        let mut next = Self {
            cdt: new_cdt,
            occ: new_occ,
            wires: new_wires,
            extra_cuts: BTreeMap::new(),
            duals: self.duals.clone(),
            journal: SketchJournal::default(),
            next_wire_id: self.next_wire_id,
        };
        // Re-activate via sites referenced by preserved wires.
        let wire_vias: Vec<(ViaSiteId, crate::ids::Id)> = next
            .wires
            .values()
            .flat_map(|w| {
                let net = w.ribbon.primary_net();
                w.used_via_sites().into_iter().map(move |s| (s, net))
            })
            .collect();
        for (site, net) in wire_vias {
            let _ = next.cdt.activate_via_site(site, net);
        }
        (next, result)
    }

    /// Convenience wrapper for Track 3: translate a set of unlocked obstacles
    /// by a uniform integer displacement `delta_nm = (dx_nm, dy_nm)`.
    pub fn transport_obstacles_by_delta(
        &self,
        moved_obstacles: &BTreeSet<ObstacleId>,
        delta_nm: (NmCoord, NmCoord),
    ) -> (Self, TransportResult) {
        let mut map = BTreeMap::new();
        for &oid in moved_obstacles {
            if let Some(obs) = self.cdt.obstacles.get(&oid)
                && !obs.locked
            {
                map.insert(oid, obs.center.add(delta_nm.0, delta_nm.1));
            }
        }
        self.transport_words(&map)
    }

    /// Deterministic topological A* over the [`StaticCdt`] dual triangle graph
    /// priced by [`CutCongestionDuals`] (`λ_e`), finding a reduced, planar
    /// [`HomotopyWord`] connecting `start_nm` on `start_layer` to `end_nm` on
    /// `end_layer`.
    #[allow(clippy::too_many_arguments)]
    pub fn find_planar_homotopy_word(
        &self,
        wire_id: WireId,
        ribbon: RibbonToken,
        start_obstacle: Option<ObstacleId>,
        end_obstacle: Option<ObstacleId>,
        start_nm: PointI64,
        end_nm: PointI64,
        start_layer: SigLayer,
        end_layer: SigLayer,
        via_cost_nm: NmCoord,
    ) -> Option<HomotopyWord> {
        let start_tri = self.cdt.locate_triangle(start_nm)?;
        let end_tri = self.cdt.locate_triangle(end_nm)?;

        // Direct same-triangle connection (zero edge crossings needed).
        if start_tri == end_tri && start_layer == end_layer {
            return Some(HomotopyWord {
                wire_id,
                ribbon,
                start_obstacle,
                end_obstacle,
                start_nm,
                end_nm,
                steps: vec![
                    HomotopyStep::Access {
                        obstacle: start_obstacle,
                        point_nm: start_nm,
                        layer: start_layer,
                    },
                    HomotopyStep::Access {
                        obstacle: end_obstacle,
                        point_nm: end_nm,
                        layer: end_layer,
                    },
                ],
            });
        }

        // State: (TriId, SigLayer). Deterministic min-heap keyed by (f_score, g_score, tri, layer).
        #[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
        struct StateKey {
            tri: TriId,
            layer: SigLayer,
        }

        #[derive(Clone, Copy)]
        struct ParentLink {
            prev: StateKey,
            via_edge: Option<EdgeId>,
            via_site: Option<ViaSiteId>,
        }

        let tri_center = |tid: TriId| -> PointI64 {
            let Some(t) = self.cdt.tris.get(tid.0 as usize) else {
                return PointI64::ZERO;
            };
            let p0 = self.cdt.vertices[t.verts[0].0 as usize].pos;
            let p1 = self.cdt.vertices[t.verts[1].0 as usize].pos;
            let p2 = self.cdt.vertices[t.verts[2].0 as usize].pos;
            PointI64::new(
                ((p0.x as i128 + p1.x as i128 + p2.x as i128) / 3) as i64,
                ((p0.y as i128 + p1.y as i128 + p2.y as i128) / 3) as i64,
            )
        };

        let start_key = StateKey {
            tri: start_tri,
            layer: start_layer,
        };
        let goal_key = StateKey {
            tri: end_tri,
            layer: end_layer,
        };

        let mut dist: BTreeMap<StateKey, i64> = BTreeMap::new();
        let mut parent: BTreeMap<StateKey, ParentLink> = BTreeMap::new();
        let mut heap: BinaryHeap<Reverse<(i64, i64, StateKey)>> = BinaryHeap::new();

        dist.insert(start_key, 0);
        heap.push(Reverse((start_nm.dist_nm(end_nm), 0, start_key)));

        let mut expanded = 0usize;
        const MAX_EXPAND: usize = 16_384;
        let mut found = false;

        while let Some(Reverse((_, g, cur))) = heap.pop() {
            if cur == goal_key {
                found = true;
                break;
            }
            if g > dist.get(&cur).copied().unwrap_or(i64::MAX) {
                continue;
            }
            expanded += 1;
            if expanded > MAX_EXPAND {
                break;
            }

            let cur_pos = tri_center(cur.tri);
            let Some(tri) = self.cdt.tris.get(cur.tri.0 as usize) else {
                continue;
            };

            // 1. Same-layer neighbor triangles across non-constraint edges.
            for &eid in &tri.edges {
                let Some(edge) = self.cdt.edges.get(eid.0 as usize) else {
                    continue;
                };
                if edge.is_constraint {
                    continue;
                }
                let next_tri = match edge.tris {
                    [Some(a), Some(b)] if a == cur.tri => b,
                    [Some(a), Some(b)] if b == cur.tri => a,
                    _ => continue,
                };
                let next_pos = tri_center(next_tri);
                let step_len = cur_pos.dist_nm(next_pos).max(1);
                // Add Lagrangian congestion price λ_e and overflow penalty.
                let lam = self.duals.price(CutEdgeId::CdtEdge {
                    edge: eid,
                    layer: cur.layer,
                });
                let cut_pen = (lam * (ribbon.effective_width_nm().max(150_000) as f64)) as i64;
                let cap_nm = self.cdt.edge_clear_span_nm(eid);
                let cur_dem = self.occ.get(&(eid, cur.layer)).map_or(0, |o| {
                    exact_tokens_demand_nm(&self.cdt, edge.u, edge.v, &o.order)
                });
                let add_dem = ribbon
                    .effective_width_nm()
                    .saturating_add(ribbon.clearance_nm());
                let overflow_pen = if cur_dem.saturating_add(add_dem) > cap_nm {
                    ribbon.effective_width_nm().saturating_mul(8)
                } else {
                    0
                };
                let next_g = g
                    .saturating_add(step_len)
                    .saturating_add(cut_pen.max(0))
                    .saturating_add(overflow_pen);
                let next_key = StateKey {
                    tri: next_tri,
                    layer: cur.layer,
                };
                if next_g < dist.get(&next_key).copied().unwrap_or(i64::MAX) {
                    dist.insert(next_key, next_g);
                    parent.insert(
                        next_key,
                        ParentLink {
                            prev: cur,
                            via_edge: Some(eid),
                            via_site: None,
                        },
                    );
                    let h = next_pos.dist_nm(end_nm);
                    heap.push(Reverse((next_g.saturating_add(h), next_g, next_key)));
                }
            }

            // 2. Layer change at any candidate via site located at a vertex of `cur.tri`.
            for &vid in &tri.verts {
                let Some(site_id) = self
                    .cdt
                    .vertices
                    .get(vid.0 as usize)
                    .and_then(|v| v.via_site)
                else {
                    continue;
                };
                let Some(site) = self.cdt.via_sites.get(site_id.0 as usize) else {
                    continue;
                };
                if site.active_net.is_some_and(|n| n != ribbon.primary_net()) {
                    continue;
                }
                if !site.layers.contains(&cur.layer) {
                    continue;
                }
                for &other_layer in &site.layers {
                    if other_layer == cur.layer {
                        continue;
                    }
                    let next_key = StateKey {
                        tri: cur.tri,
                        layer: other_layer,
                    };
                    let next_g = g.saturating_add(via_cost_nm.max(100_000));
                    if next_g < dist.get(&next_key).copied().unwrap_or(i64::MAX) {
                        dist.insert(next_key, next_g);
                        parent.insert(
                            next_key,
                            ParentLink {
                                prev: cur,
                                via_edge: None,
                                via_site: Some(site_id),
                            },
                        );
                        let h = cur_pos.dist_nm(end_nm);
                        heap.push(Reverse((next_g.saturating_add(h), next_g, next_key)));
                    }
                }
            }
        }

        if !found {
            return None;
        }

        // Reconstruct steps from goal_key back to start_key.
        let mut rev_links: Vec<(StateKey, ParentLink)> = Vec::new();
        let mut cur = goal_key;
        while cur != start_key {
            let link = *parent.get(&cur)?;
            rev_links.push((cur, link));
            cur = link.prev;
        }
        rev_links.reverse();

        let mut steps = Vec::with_capacity(rev_links.len() + 2);
        steps.push(HomotopyStep::Access {
            obstacle: start_obstacle,
            point_nm: start_nm,
            layer: start_layer,
        });

        let mut prev_entry: Option<(EdgeId, usize)> = None;
        for (next_state, link) in rev_links {
            if let Some(eid) = link.via_edge {
                let eo_len = self
                    .occ
                    .get(&(eid, next_state.layer))
                    .map_or(0, EdgeOccupancy::len);
                // Pick a planar non-interleaving slot inside `link.prev.tri`.
                let chosen_slot = if let Some((pe, ps)) = prev_entry {
                    (0..=eo_len)
                        .find(|&cand| {
                            chord_is_planar_in_triangle(
                                &self.cdt,
                                link.prev.tri,
                                next_state.layer,
                                pe,
                                ps,
                                eid,
                                cand,
                                &self.occ,
                                &self.wires,
                            )
                        })
                        .unwrap_or(eo_len)
                } else {
                    eo_len
                };
                let p_prev = tri_center(link.prev.tri);
                let p_next = tri_center(next_state.tri);
                let u_on_left = self
                    .cdt
                    .edges
                    .get(eid.0 as usize)
                    .and_then(|e| self.cdt.vertices.get(e.u.0 as usize))
                    .is_none_or(|vu| PointI64::orient2d(p_prev, p_next, vu.pos) >= 0);
                steps.push(HomotopyStep::Cross {
                    edge: eid,
                    layer: next_state.layer,
                    slot: u16::try_from(chosen_slot).unwrap_or(u16::MAX),
                    u_on_left,
                });
                prev_entry = Some((eid, chosen_slot));
            } else if let Some(site) = link.via_site {
                steps.push(HomotopyStep::Via {
                    site,
                    from_layer: link.prev.layer,
                    to_layer: next_state.layer,
                });
                prev_entry = None;
            }
        }

        steps.push(HomotopyStep::Access {
            obstacle: end_obstacle,
            point_nm: end_nm,
            layer: end_layer,
        });

        let mut word = HomotopyWord {
            wire_id,
            ribbon,
            start_obstacle,
            end_obstacle,
            start_nm,
            end_nm,
            steps,
        };
        word.reduce_backtracks();
        Some(word)
    }

    /// Tighten every wire and materialize all chains into DRC-clean, compacted
    /// octilinear polylines (unbundling coupled differential pairs symmetrically
    /// and running [`OctilinearCompactor::compact`] with `min_seg_nm`).
    pub fn materialize_all(
        &mut self,
        chamfer_leg_nm: NmCoord,
        min_seg_nm: NmCoord,
    ) -> Vec<MaterializedPolyline> {
        let tightened = self.tighten_all();
        let mut out = Vec::new();
        for tw in tightened.values() {
            for chain in &tw.chains {
                let mut polys = materialize_tightened_chain(chain, chamfer_leg_nm);
                for poly in &mut polys {
                    // Gather nearby static obstacles on this layer for LP clearance.
                    let obs: Vec<(PointI64, NmCoord)> = self
                        .cdt
                        .obstacles
                        .values()
                        .filter(|o| o.layers.contains(&poly.layer))
                        .filter(|o| match o.kind {
                            ObstacleKind::Pad { net, .. } => net != poly.net,
                            _ => true,
                        })
                        .map(|o| {
                            (
                                o.center,
                                o.radius_nm
                                    .saturating_add(o.clearance_nm)
                                    .saturating_add(poly.width_nm / 2),
                            )
                        })
                        .collect();
                    let compacted = OctilinearCompactor::compact(&poly.points_nm, min_seg_nm, &obs);
                    if compacted.audit.is_clean() {
                        poly.points_nm = compacted.points_nm;
                    }
                }
                out.extend(polys);
            }
        }
        out
    }
}

#[cfg(test)]
mod tests;
