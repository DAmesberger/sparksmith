//! A board plus the per-net indices every sample needs, computed once at load.
use crate::board::Board;
use crate::board::model::{Pt, bbox_of};
use crate::board::semantics::Semantics;

/// Per-net item lists (CSR layout).
#[derive(Default)]
struct Csr {
    offsets: Vec<u32>,
    items: Vec<u32>,
}

impl Csr {
    fn build(nets: usize, keys: impl Iterator<Item = u32> + Clone) -> Self {
        let mut counts = vec![0u32; nets + 1];
        for k in keys.clone() {
            if let Some(c) = counts.get_mut(k as usize + 1) {
                *c += 1;
            }
        }
        for i in 1..counts.len() {
            counts[i] += counts[i - 1];
        }
        let mut fill = counts.clone();
        let mut items = vec![0u32; counts.last().copied().unwrap_or(0) as usize];
        for (idx, k) in keys.enumerate() {
            if let Some(slot) = fill.get_mut(k as usize) {
                if let Some(it) = items.get_mut(*slot as usize) {
                    *it = idx as u32;
                }
                *slot += 1;
            }
        }
        Csr {
            offsets: counts,
            items,
        }
    }

    fn get(&self, net: u32) -> &[u32] {
        let n = net as usize;
        match (self.offsets.get(n), self.offsets.get(n + 1)) {
            (Some(&a), Some(&b)) => self.items.get(a as usize..b as usize).unwrap_or_default(),
            _ => &[],
        }
    }
}

/// A board ready for sampling. Immutable and `Sync`; share it between threads.
pub struct Prepared {
    pub board: Board,
    tracks: Csr,
    vias: Csr,
    pads: Csr,
    /// Track length per net, mm.
    pub track_len: Vec<f64>,
    /// Length-weighted most common track width per net, mm.
    pub dominant_width: Vec<f64>,
    /// Board extent (outline, else all copper), nm.
    pub extent: (Pt, Pt),
    /// Nets ≥ 1 with track length > 0 (sampling candidates).
    pub routable: Vec<u32>,
    /// Pads per footprint.
    fp_pads: Csr,
    /// Footprints with SMD pitch ≤ 0.65 mm.
    pub fine_footprints: Vec<u32>,
    /// Pads in fine-pitch footprints.
    pub fine_pitch_pads: u32,
    /// Smallest SMD pitch on the board, mm.
    pub min_smd_pitch_mm: Option<f64>,
    /// Pin classes, net roles, diff-pair partners (contract v2).
    pub sem: Semantics,
}

impl Prepared {
    pub fn new(board: Board) -> Self {
        let n = board.nets.len();
        let tracks = Csr::build(n, board.tracks.iter().map(|t| t.net));
        let vias = Csr::build(n, board.vias.iter().map(|v| v.net));
        let pads = Csr::build(n, board.pads.iter().map(|p| p.net));
        let mut track_len = vec![0.0f64; n];
        let mut widths: Vec<std::collections::HashMap<i32, f64>> = vec![Default::default(); n];
        for t in &board.tracks {
            let l = t.length_mm();
            if let Some(v) = track_len.get_mut(t.net as usize) {
                *v += l;
            }
            if let Some(w) = widths.get_mut(t.net as usize) {
                *w.entry(t.width).or_default() += l;
            }
        }
        let dominant_width = widths
            .iter()
            .map(|w| {
                w.iter()
                    .max_by(|a, b| a.1.total_cmp(b.1).then(b.0.cmp(a.0)))
                    .map_or(0.0, |(&w, _)| f64::from(w) * 1e-6)
            })
            .collect();
        let routable = (1..n as u32)
            .filter(|&i| track_len.get(i as usize).is_some_and(|&l| l > 0.0))
            .collect();
        let extent = board
            .outline_bbox()
            .or_else(|| {
                bbox_of(
                    board
                        .tracks
                        .iter()
                        .flat_map(|t| [t.a, t.b])
                        .chain(board.pads.iter().map(|p| p.at)),
                )
            })
            .unwrap_or((Pt::default(), Pt::new(1_000_000, 1_000_000)));
        let fp_pads = Csr::build(
            board.footprints.len(),
            board.pads.iter().map(|p| p.footprint),
        );
        let pitch = crate::board::summary::footprint_smd_pitch(&board);
        let fine_footprints = (0..pitch.len() as u32)
            .filter(|&f| {
                pitch
                    .get(f as usize)
                    .copied()
                    .flatten()
                    .is_some_and(|d| d <= crate::board::summary::FINE_PITCH_MM)
            })
            .collect();
        let (fine_pitch_pads, min_smd_pitch_mm) = crate::board::summary::fine_pitch(&board);
        let sem = Semantics::new(&board);
        Prepared {
            board,
            tracks,
            vias,
            pads,
            track_len,
            dominant_width,
            extent,
            routable,
            fp_pads,
            fine_footprints,
            fine_pitch_pads,
            min_smd_pitch_mm,
            sem,
        }
    }

    pub fn net_tracks(&self, net: u32) -> &[u32] {
        self.tracks.get(net)
    }

    pub fn net_vias(&self, net: u32) -> &[u32] {
        self.vias.get(net)
    }

    pub fn net_pads(&self, net: u32) -> &[u32] {
        self.pads.get(net)
    }

    pub fn footprint_pads(&self, fp: u32) -> &[u32] {
        self.fp_pads.get(fp)
    }

    /// Nets with at least two pads.
    pub fn nets_with_pads(&self) -> usize {
        (1..self.board.nets.len() as u32)
            .filter(|&n| self.pads.get(n).len() >= 2)
            .count()
    }

    pub fn width_mm(&self) -> f64 {
        f64::from(self.extent.1.x - self.extent.0.x) * 1e-6
    }

    pub fn height_mm(&self) -> f64 {
        f64::from(self.extent.1.y - self.extent.0.y) * 1e-6
    }
}
