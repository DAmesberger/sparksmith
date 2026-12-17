//! Homotopy words, coupled differential-pair ribbon tokens, per-edge slot
//! ordering (`EdgeOccupancy`), planar triangle chord verification, and
//! undoable sketch journaling.

use super::static_cdt::{
    CdtTri, EdgeId, NmCoord, ObstacleId, PointI64, SigLayer, StaticCdt, TriId, VertexId, ViaSiteId,
    WireId,
};
use crate::ids::Id;
use crate::rules::signal::DiffPairId;
use std::collections::{BTreeMap, BTreeSet};

/// A topological conductor crossing a CDT cut edge.
///
/// Differential pairs are represented as a single atomic [`RibbonToken::DiffPairRibbon`]
/// whose effective width is `width_pos_nm + gap_nm + width_neg_nm`, guaranteeing
/// that coupled pairs NEVER split around an obstacle during topological push-shove,
/// slot splicing, rubber-band tightening, or homotopy transport.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum RibbonToken {
    SingleEnded {
        wire_id: WireId,
        net: Id,
        width_nm: NmCoord,
        clearance_nm: NmCoord,
    },
    DiffPairRibbon {
        wire_id: WireId,
        pair_id: DiffPairId,
        pos_net: Id,
        neg_net: Id,
        width_pos_nm: NmCoord,
        gap_nm: NmCoord,
        width_neg_nm: NmCoord,
        clearance_nm: NmCoord,
        /// `false`: `(pos, neg)` ordered from edge `u -> v`; `true`: `(neg, pos)`.
        swapped_polarity: bool,
    },
}

impl RibbonToken {
    #[inline]
    pub const fn wire_id(&self) -> WireId {
        match self {
            Self::SingleEnded { wire_id, .. } | Self::DiffPairRibbon { wire_id, .. } => *wire_id,
        }
    }

    /// Total copper+internal-gap span of this token across a cut edge, in nm.
    #[inline]
    pub const fn effective_width_nm(&self) -> NmCoord {
        match self {
            Self::SingleEnded { width_nm, .. } => *width_nm,
            Self::DiffPairRibbon {
                width_pos_nm,
                gap_nm,
                width_neg_nm,
                ..
            } => width_pos_nm
                .saturating_add(*gap_nm)
                .saturating_add(*width_neg_nm),
        }
    }

    /// Required outer clearance to foreign copper on each side of this ribbon, nm.
    #[inline]
    pub const fn clearance_nm(&self) -> NmCoord {
        match self {
            Self::SingleEnded { clearance_nm, .. } | Self::DiffPairRibbon { clearance_nm, .. } => {
                *clearance_nm
            }
        }
    }

    #[inline]
    pub const fn is_diff_pair(&self) -> bool {
        matches!(self, Self::DiffPairRibbon { .. })
    }

    #[inline]
    pub const fn primary_net(&self) -> Id {
        match self {
            Self::SingleEnded { net, .. } => *net,
            Self::DiffPairRibbon { pos_net, .. } => *pos_net,
        }
    }

    #[inline]
    pub const fn contains_net(&self, net: Id) -> bool {
        match self {
            Self::SingleEnded { net: n, .. } => *n == net,
            Self::DiffPairRibbon {
                pos_net, neg_net, ..
            } => *pos_net == net || *neg_net == net,
        }
    }

    /// Pairwise clearance required between two adjacent tokens crossing the same
    /// cut edge on the same layer, in nm.
    #[inline]
    pub fn pairwise_clearance_nm(&self, other: &Self) -> NmCoord {
        if self.primary_net() == other.primary_net()
            && !self.is_diff_pair()
            && !other.is_diff_pair()
        {
            // Same-net branches do not pay inter-net clearance (unless merged).
            0
        } else {
            self.clearance_nm().max(other.clearance_nm())
        }
    }
}

/// One topological step in a [`HomotopyWord`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum HomotopyStep {
    /// Entry or exit terminal access point on a layer.
    Access {
        obstacle: Option<ObstacleId>,
        point_nm: PointI64,
        layer: SigLayer,
    },
    /// Crossing a triangulation cut edge `edge` on `layer` at `slot` (indexed
    /// `0..len` from `edge.u` toward `edge.v`). `u_on_left` records the crossing
    /// orientation so rubber-band tightening knows which vertex is on each side.
    Cross {
        edge: EdgeId,
        layer: SigLayer,
        slot: u16,
        u_on_left: bool,
    },
    /// Layer transition through an activated pre-seeded via site.
    Via {
        site: ViaSiteId,
        from_layer: SigLayer,
        to_layer: SigLayer,
    },
}

/// Complete topological representation of one routed single-ended net branch or
/// coupled differential-pair ribbon.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HomotopyWord {
    pub wire_id: WireId,
    pub ribbon: RibbonToken,
    pub start_obstacle: Option<ObstacleId>,
    pub end_obstacle: Option<ObstacleId>,
    pub start_nm: PointI64,
    pub end_nm: PointI64,
    pub steps: Vec<HomotopyStep>,
}

impl HomotopyWord {
    /// Reduce immediate backtrack spikes (`Cross(e, l)` immediately followed by
    /// `Cross(e, l)` in reverse orientation on the same layer) so the homotopy
    /// word is freely reduced (taut) in the punctured-plane fundamental group.
    pub fn reduce_backtracks(&mut self) {
        let mut reduced: Vec<HomotopyStep> = Vec::with_capacity(self.steps.len());
        for &step in &self.steps {
            let cancels = match (reduced.last(), step) {
                (
                    Some(HomotopyStep::Cross {
                        edge: e1,
                        layer: l1,
                        u_on_left: o1,
                        ..
                    }),
                    HomotopyStep::Cross {
                        edge: e2,
                        layer: l2,
                        u_on_left: o2,
                        ..
                    },
                ) => *e1 == e2 && *l1 == l2 && *o1 != o2,
                _ => false,
            };
            if cancels {
                reduced.pop();
            } else {
                reduced.push(step);
            }
        }
        self.steps = reduced;
    }

    /// Return all distinct `(EdgeId, SigLayer)` pairs crossed by this word.
    pub fn crossed_edges(&self) -> Vec<(EdgeId, SigLayer)> {
        self.steps
            .iter()
            .filter_map(|s| match *s {
                HomotopyStep::Cross { edge, layer, .. } => Some((edge, layer)),
                _ => None,
            })
            .collect()
    }

    /// Return all via sites activated by this word.
    pub fn used_via_sites(&self) -> Vec<ViaSiteId> {
        self.steps
            .iter()
            .filter_map(|s| match *s {
                HomotopyStep::Via { site, .. } => Some(site),
                _ => None,
            })
            .collect()
    }
}

/// Ordered ribbon tokens crossing a single `(EdgeId, SigLayer)` from `edge.u`
/// (`slot = 0`) toward `edge.v` (`slot = order.len() - 1`).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct EdgeOccupancy {
    pub order: Vec<RibbonToken>,
}

impl EdgeOccupancy {
    /// Insert `token` at `slot` (clamped to `0..=self.order.len()`), returning
    /// the actual inserted slot index.
    pub fn insert_at(&mut self, slot: usize, token: RibbonToken) -> u16 {
        let idx = slot.min(self.order.len());
        self.order.insert(idx, token);
        u16::try_from(idx).unwrap_or(u16::MAX)
    }

    /// Remove all crossings belonging to `wire_id`, preserving relative order
    /// of every surviving sibling wire.
    pub fn remove_wire(&mut self, wire_id: WireId) -> bool {
        let before = self.order.len();
        self.order.retain(|t| t.wire_id() != wire_id);
        self.order.len() != before
    }

    /// Current slot index of `wire_id` along `u -> v`, if present.
    pub fn slot_of(&self, wire_id: WireId) -> Option<usize> {
        self.order.iter().position(|t| t.wire_id() == wire_id)
    }

    /// Number of tokens currently crossing this edge on this layer.
    #[inline]
    pub fn len(&self) -> usize {
        self.order.len()
    }

    #[inline]
    pub fn is_empty(&self) -> bool {
        self.order.is_empty()
    }
}

/// Exact integer boundary coordinate of a slot on a triangle's perimeter
/// (oriented CCW along edges `e0 -> e1 -> e2`). Used to test planar chord
/// non-interleaving in $O(\text{chords in triangle})$.
fn triangle_boundary_rank(
    tri: &CdtTri,
    cdt: &StaticCdt,
    edge: EdgeId,
    slot: usize,
    edge_len: usize,
) -> Option<usize> {
    // Each edge gets a fixed stride block `STRIDE = 4096` slots so ranks on
    // e0, e1, e2 are strictly disjoint in CCW perimeter order.
    const STRIDE: usize = 4096;
    let side_idx = tri.edges.iter().position(|&e| e == edge)?;
    let v_start: VertexId = tri.verts[side_idx];
    let cdt_edge = cdt.edges.get(edge.0 as usize)?;
    // If edge.u == v_start, increasing slot (u -> v) goes CCW; else it goes CW.
    let ordered_slot = if cdt_edge.u == v_start {
        slot.min(STRIDE - 1)
    } else {
        edge_len.saturating_sub(slot).min(STRIDE - 1)
    };
    Some(side_idx * STRIDE + ordered_slot)
}

/// Check whether a new chord inside `tri` on `layer`, entering `entry_edge` at
/// insertion slot `entry_slot` and exiting `exit_edge` at insertion slot
/// `exit_slot`, stays strictly non-crossing with every existing same-layer
/// chord in `tri`.
#[allow(clippy::too_many_arguments)]
pub fn chord_is_planar_in_triangle(
    cdt: &StaticCdt,
    tri_id: TriId,
    layer: SigLayer,
    entry_edge: EdgeId,
    entry_slot: usize,
    exit_edge: EdgeId,
    exit_slot: usize,
    occ: &BTreeMap<(EdgeId, SigLayer), EdgeOccupancy>,
    wires: &BTreeMap<WireId, HomotopyWord>,
) -> bool {
    if entry_edge == exit_edge {
        return true;
    }
    let Some(tri) = cdt.tris.get(tri_id.0 as usize) else {
        return false;
    };
    let len_of = |eid: EdgeId| occ.get(&(eid, layer)).map_or(0, EdgeOccupancy::len);
    let Some(r_a) =
        triangle_boundary_rank(tri, cdt, entry_edge, entry_slot, len_of(entry_edge) + 1)
    else {
        return false;
    };
    let Some(r_b) = triangle_boundary_rank(tri, cdt, exit_edge, exit_slot, len_of(exit_edge) + 1)
    else {
        return false;
    };
    let (lo, hi) = if r_a < r_b { (r_a, r_b) } else { (r_b, r_a) };

    // Collect every wire that touches at least two edges of `tri` on `layer`.
    let mut candidate_wires: BTreeSet<WireId> = BTreeSet::new();
    for &eid in &tri.edges {
        if let Some(eo) = occ.get(&(eid, layer)) {
            for tok in &eo.order {
                candidate_wires.insert(tok.wire_id());
            }
        }
    }

    for wid in candidate_wires {
        let Some(word) = wires.get(&wid) else {
            continue;
        };
        // Find consecutive crossing steps of `word` that span two edges of `tri`.
        for pair in word.steps.windows(2) {
            if let (
                HomotopyStep::Cross {
                    edge: e1,
                    layer: l1,
                    ..
                },
                HomotopyStep::Cross {
                    edge: e2,
                    layer: l2,
                    ..
                },
            ) = (pair[0], pair[1])
            {
                if l1 != layer || l2 != layer || e1 == e2 {
                    continue;
                }
                if !tri.edges.contains(&e1) || !tri.edges.contains(&e2) {
                    continue;
                }
                let (Some(s1), Some(s2)) = (
                    occ.get(&(e1, layer)).and_then(|o| o.slot_of(wid)),
                    occ.get(&(e2, layer)).and_then(|o| o.slot_of(wid)),
                ) else {
                    continue;
                };
                // Adjust existing slot index to reflect the hypothetical insertion
                // at `entry_slot` / `exit_slot`.
                let adj = |e: EdgeId, s: usize| -> usize {
                    let mut out = s;
                    if e == entry_edge && s >= entry_slot {
                        out += 1;
                    }
                    if e == exit_edge && s >= exit_slot {
                        out += 1;
                    }
                    out
                };
                let (Some(rc), Some(rd)) = (
                    triangle_boundary_rank(tri, cdt, e1, adj(e1, s1), len_of(e1) + 1),
                    triangle_boundary_rank(tri, cdt, e2, adj(e2, s2), len_of(e2) + 1),
                ) else {
                    continue;
                };
                let (clo, chi) = if rc < rd { (rc, rd) } else { (rd, rc) };
                // Strict interleaving means chords cross inside the triangle.
                let interleaves =
                    (lo < clo && clo < hi && hi < chi) || (clo < lo && lo < chi && chi < hi);
                if interleaves {
                    return false;
                }
            }
        }
    }
    true
}

/// Undo mark into a [`SketchJournal`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct SketchJournalMark(pub usize);

/// Reversible mutation recorded by [`SketchJournal`].
#[derive(Clone, Debug)]
pub enum SketchJournalOp {
    AddedWire(WireId),
    RemovedWire(HomotopyWord),
    ActivatedVia(ViaSiteId),
    DeactivatedVia { site: ViaSiteId, prev_net: Id },
}

/// Typed undo log for $O(\text{delta})$ speculative trials inside the sketch
/// kernel (zero full-sketch cloning).
#[derive(Clone, Debug, Default)]
pub struct SketchJournal {
    ops: Vec<SketchJournalOp>,
}

impl SketchJournal {
    #[inline]
    pub fn mark(&self) -> SketchJournalMark {
        SketchJournalMark(self.ops.len())
    }

    #[inline]
    pub fn push(&mut self, op: SketchJournalOp) {
        self.ops.push(op);
    }

    #[inline]
    pub fn len(&self) -> usize {
        self.ops.len()
    }

    #[inline]
    pub fn is_empty(&self) -> bool {
        self.ops.is_empty()
    }

    /// Pop recorded operations back to `mark` in reverse chronological order.
    pub fn drain_since(&mut self, mark: SketchJournalMark) -> Vec<SketchJournalOp> {
        if mark.0 >= self.ops.len() {
            return Vec::new();
        }
        let mut drained: Vec<SketchJournalOp> = self.ops.drain(mark.0..).collect();
        drained.reverse();
        drained
    }

    pub fn clear(&mut self) {
        self.ops.clear();
    }
}
