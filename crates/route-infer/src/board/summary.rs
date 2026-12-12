//! Fine-pitch footprint statistics the rasteriser's tile placement reads.
use crate::board::model::Board;

/// `v` printed with `places` decimals and read back (the training rasteriser's rounding).
fn round_to(v: f64, places: usize) -> f64 {
    format!("{v:.places$}").parse().unwrap_or(v)
}

/// Footprints whose smallest SMD pad-centre spacing is at most this are fine-pitch.
pub const FINE_PITCH_MM: f64 = 0.65;
/// Pads considered per footprint for the spacing (O(n²)).
const MAX_PITCH_PADS: usize = 2048;

/// Smallest centre-to-centre spacing between SMD pads (copper, no drill) of
/// each footprint, mm; `None` with fewer than two SMD pads. Pads closer than
/// 10 µm (stacked) are ignored.
pub fn footprint_smd_pitch(b: &Board) -> Vec<Option<f64>> {
    let mut centers: Vec<Vec<(f64, f64)>> = vec![Vec::new(); b.footprints.len()];
    for p in &b.pads {
        if p.drill.is_some() || p.layers == 0 {
            continue;
        }
        if let Some(c) = centers.get_mut(p.footprint as usize)
            && c.len() < MAX_PITCH_PADS
        {
            c.push((f64::from(p.at.x) * 1e-6, f64::from(p.at.y) * 1e-6));
        }
    }
    centers
        .iter()
        .map(|c| {
            let mut best: Option<f64> = None;
            for (i, a) in c.iter().enumerate() {
                for q in &c[i + 1..] {
                    let d = (a.0 - q.0).hypot(a.1 - q.1);
                    if d >= 0.01 && best.is_none_or(|b| d < b) {
                        best = Some(d);
                    }
                }
            }
            best
        })
        .collect()
}

/// `(pads in fine-pitch footprints, smallest SMD pitch on the board)`.
pub fn fine_pitch(b: &Board) -> (u32, Option<f64>) {
    let pitch = footprint_smd_pitch(b);
    let min = pitch.iter().flatten().copied().reduce(f64::min);
    let n = b
        .pads
        .iter()
        .filter(|p| {
            pitch
                .get(p.footprint as usize)
                .copied()
                .flatten()
                .is_some_and(|d| d <= FINE_PITCH_MM)
        })
        .count();
    (
        u32::try_from(n).unwrap_or(u32::MAX),
        min.map(|m| round_to(m, 4)),
    )
}
