//! Whole-board priors: tile a net's region, render each tile with the
//! rasteriser in inference mode, run the model, blend with a tapered window
//! (the same scheme the training evaluation uses).
use crate::board::model::Pt;
use crate::raster::{Prepared, Spec, TileCenter, ZoneMode};
use rayon::prelude::*;

use crate::engine::error::{InferError, Result};
use crate::engine::{TensorInferBackend, TileInput};

/// Largest region side, pixels, and region area.
pub const MAX_REGION_SIDE_PX: usize = 16384;
pub const MAX_REGION_PX: usize = 1 << 26;
/// Largest number of tiles per call.
pub const MAX_TILES: usize = 100_000;

#[derive(Clone, Debug)]
pub struct PriorOptions {
    /// Tile overlap fraction (stride = tile · (1 − overlap)).
    pub overlap: f64,
    /// Margin around the net's pads, mm.
    pub margin_mm: f64,
    /// Seed passed to the rasteriser (no randomness is used in inference mode).
    pub seed: u64,
    /// Tiles rendered ahead of the device (multiple of the backend batch).
    pub render_ahead: usize,
}

impl Default for PriorOptions {
    fn default() -> Self {
        PriorOptions {
            overlap: 0.25,
            margin_mm: 5.0,
            seed: 0,
            render_ahead: 4,
        }
    }
}

/// Prior for one net on the board grid. Pixel `(r, c)` has its centre at
/// `origin_mm + ((c + 0.5)·pitch, (r + 0.5)·pitch)` (model frame, y down).
#[derive(Clone, Debug, PartialEq)]
pub struct NetPrior {
    pub net: String,
    pub origin_mm: (f64, f64),
    pub pitch_mm: f64,
    pub h: usize,
    pub w: usize,
    /// `[4, h, w]` P(track or via copper of the net) per layer slot (0 top, 1 In1, 2 In2, 3 bottom).
    pub occ: Vec<f32>,
    /// `[4, 2, h, w]` unit `(cos 2θ, sin 2θ)` per slot, θ in board x-right / y-down frame.
    pub dir: Vec<f32>,
    /// `[h, w]` P(via).
    pub via: Vec<f32>,
    /// Copper slots present on the board (`cond.layer_present`).
    pub layers_present: [bool; 4],
    pub tiles: usize,
}

struct Plan {
    net: String,
    /// grid origin (mm) and size (px), ≥ tile
    grid_origin: (f64, f64),
    gh: usize,
    gw: usize,
    /// region inside the grid
    off: (usize, usize),
    h: usize,
    w: usize,
    origins: Vec<(usize, usize)>,
}

fn axis_positions(n: usize, t: usize, stride: usize) -> Vec<usize> {
    let mut v: Vec<usize> = (0..=n.saturating_sub(t)).step_by(stride.max(1)).collect();
    if !(n - t).is_multiple_of(stride.max(1)) {
        v.push(n - t);
    }
    v
}

fn plan(board: &Prepared, net: &str, tile: usize, pitch: f64, opts: &PriorOptions) -> Result<Plan> {
    if !((0.0..0.95).contains(&opts.overlap)
        && opts.margin_mm.is_finite()
        && (0.0..=100.0).contains(&opts.margin_mm))
    {
        return Err(InferError::BadInput(
            "overlap must be in [0, 0.95), margin_mm in [0, 100]".into(),
        ));
    }
    let b = &board.board;
    let id = (1..b.nets.len())
        .find(|&i| b.nets[i].name == net)
        .ok_or_else(|| InferError::BadNet(format!("{net:?} does not exist")))? as u32;
    let mut lo = Pt::new(i32::MAX, i32::MAX);
    let mut hi = Pt::new(i32::MIN, i32::MIN);
    for &pi in board.net_pads(id) {
        let Some(pad) = b.pads.get(pi as usize) else {
            continue;
        };
        for (a, z) in pad
            .shapes
            .iter()
            .filter_map(|s| s.bbox())
            .chain(std::iter::once((pad.at, pad.at)))
        {
            lo = Pt::new(lo.x.min(a.x), lo.y.min(a.y));
            hi = Pt::new(hi.x.max(z.x), hi.y.max(z.y));
        }
    }
    if lo.x > hi.x {
        return Err(InferError::BadNet(format!("{net:?} has no pads")));
    }
    let m = opts.margin_mm;
    let (elo, ehi) = board.extent;
    let mm = |v: i32| f64::from(v) * 1e-6;
    let x0 = (mm(lo.x) - m).max(mm(elo.x));
    let y0 = (mm(lo.y) - m).max(mm(elo.y));
    let x1 = (mm(hi.x) + m).min(mm(ehi.x)).max(x0 + pitch);
    let y1 = (mm(hi.y) + m).min(mm(ehi.y)).max(y0 + pitch);
    let w = ((x1 - x0) / pitch).ceil() as usize;
    let h = ((y1 - y0) / pitch).ceil() as usize;
    if w > MAX_REGION_SIDE_PX || h > MAX_REGION_SIDE_PX || w * h > MAX_REGION_PX {
        return Err(InferError::TooLarge(format!(
            "net {net:?} region {w}x{h} px"
        )));
    }
    let (gh, gw) = (h.max(tile), w.max(tile));
    let off = ((gh - h) / 2, (gw - w) / 2);
    let grid_origin = (x0 - off.1 as f64 * pitch, y0 - off.0 as f64 * pitch);
    let stride = ((tile as f64 * (1.0 - opts.overlap)) as usize).max(1);
    let rs = axis_positions(gh, tile, stride);
    let cs = axis_positions(gw, tile, stride);
    let origins: Vec<(usize, usize)> = rs
        .iter()
        .flat_map(|&r| cs.iter().map(move |&c| (r, c)))
        .collect();
    Ok(Plan {
        net: net.to_owned(),
        grid_origin,
        gh,
        gw,
        off,
        h,
        w,
        origins,
    })
}

struct Acc {
    occ: Vec<f32>,
    dir: Vec<f32>,
    via: Vec<f32>,
    wsum: Vec<f32>,
    layers: [bool; 4],
}

/// Taper window: min(i+1, T−i) per axis, min of both, / max.
fn taper(t: usize) -> Vec<f32> {
    let ramp: Vec<f32> = (0..t).map(|i| (i + 1).min(t - i) as f32).collect();
    let mx = ramp.iter().copied().fold(1.0f32, f32::max);
    let mut w = vec![0f32; t * t];
    for r in 0..t {
        for c in 0..t {
            w[r * t + c] = ramp[r].min(ramp[c]) / mx;
        }
    }
    w
}

/// Prior for one net.
pub fn net_prior(
    backend: &dyn TensorInferBackend,
    board: &Prepared,
    net: &str,
    opts: &PriorOptions,
) -> Result<NetPrior> {
    board_prior(backend, board, &[net], opts)?
        .pop()
        .ok_or_else(|| InferError::BadNet(net.to_owned()))
}

/// Priors for several nets; tiles of all nets share device batches.
pub fn board_prior(
    backend: &dyn TensorInferBackend,
    board: &Prepared,
    nets: &[&str],
    opts: &PriorOptions,
) -> Result<Vec<NetPrior>> {
    let model = backend.model();
    let (tile, ctx) = (model.tile_px(), model.context_px());
    let pitch = model.manifest.input.pitch_mm;
    let zones = match model.manifest.input.zones.as_str() {
        "fill" => ZoneMode::Fill,
        "outline" => ZoneMode::Outline,
        _ => ZoneMode::None,
    };
    let plans: Vec<Plan> = nets
        .iter()
        .map(|n| plan(board, n, tile, pitch, opts))
        .collect::<Result<_>>()?;
    let jobs: Vec<(usize, usize)> = plans
        .iter()
        .enumerate()
        .flat_map(|(pi, p)| (0..p.origins.len()).map(move |oi| (pi, oi)))
        .collect();
    if jobs.len() > MAX_TILES {
        return Err(InferError::TooLarge(format!("{} tiles", jobs.len())));
    }
    let mut accs: Vec<Acc> = plans
        .iter()
        .map(|p| {
            let n = p.gh * p.gw;
            Acc {
                occ: vec![0.0; 4 * n],
                dir: vec![0.0; 8 * n],
                via: vec![0.0; n],
                wsum: vec![0.0; n],
                layers: [false; 4],
            }
        })
        .collect();
    let wt = taper(tile);
    let hw = tile * tile;
    let chunk = backend.max_batch().max(1) * opts.render_ahead.max(1);
    for part in jobs.chunks(chunk) {
        let samples: Vec<crate::raster::Sample> = part
            .par_iter()
            .map(|&(pi, oi)| {
                let p = &plans[pi];
                let (r, c) = p.origins[oi];
                let spec = Spec {
                    pitch_mm: pitch,
                    tile_px: tile,
                    context_px: ctx,
                    augment: false,
                    keep_other_copper: 1.0,
                    target_net: Some(p.net.clone()),
                    zones,
                    tile_center: TileCenter::Copper,
                    tile_center_mix: None,
                    tile_origin_mm: Some((
                        p.grid_origin.0 + c as f64 * pitch,
                        p.grid_origin.1 + r as f64 * pitch,
                    )),
                    inference: true,
                    contract: model.manifest.contract(),
                    drop_meta: 0.0,
                };
                crate::raster::render(board, &spec, opts.seed)
                    .map_err(|e| InferError::Render(e.to_string()))
            })
            .collect::<Result<_>>()?;
        let inputs: Vec<TileInput<'_>> = samples
            .iter()
            .map(|s| TileInput {
                input: &s.input,
                context: &s.context,
                cond: &s.cond,
            })
            .collect();
        let outs = backend.infer(&inputs)?;
        for ((&(pi, oi), out), s) in part.iter().zip(&outs).zip(&samples) {
            let p = &plans[pi];
            let a = &mut accs[pi];
            for l in 0..4 {
                a.layers[l] |= s.cond[l] > 0.5;
            }
            let (r0, c0) = p.origins[oi];
            let (occ, dir, via) = (out.occ(), out.dir(), out.via());
            let n = p.gh * p.gw;
            for tr in 0..tile {
                let row = (r0 + tr) * p.gw + c0;
                for tc in 0..tile {
                    let ti = tr * tile + tc;
                    let gi = row + tc;
                    let w = wt[ti];
                    a.wsum[gi] += w;
                    a.via[gi] += via[ti] * w;
                    for l in 0..4 {
                        let o = occ[l * hw + ti];
                        a.occ[l * n + gi] += o * w;
                        a.dir[(2 * l) * n + gi] += dir[(2 * l) * hw + ti] * w * o;
                        a.dir[(2 * l + 1) * n + gi] += dir[(2 * l + 1) * hw + ti] * w * o;
                    }
                }
            }
        }
    }
    Ok(plans
        .into_iter()
        .zip(accs)
        .map(|(p, a)| {
            let n = p.gh * p.gw;
            let m = p.h * p.w;
            let mut occ = vec![0f32; 4 * m];
            let mut dir = vec![0f32; 8 * m];
            let mut via = vec![0f32; m];
            for r in 0..p.h {
                for c in 0..p.w {
                    let gi = (r + p.off.0) * p.gw + c + p.off.1;
                    let oi = r * p.w + c;
                    let ws = a.wsum[gi].max(1e-6);
                    via[oi] = a.via[gi] / ws;
                    for l in 0..4 {
                        occ[l * m + oi] = a.occ[l * n + gi] / ws;
                        let (dx, dy) = (a.dir[(2 * l) * n + gi], a.dir[(2 * l + 1) * n + gi]);
                        let nrm = (dx * dx + dy * dy).sqrt().max(1e-6);
                        dir[(2 * l) * m + oi] = dx / nrm;
                        dir[(2 * l + 1) * m + oi] = dy / nrm;
                    }
                }
            }
            let pitch_off = (p.off.1 as f64 * pitch, p.off.0 as f64 * pitch);
            NetPrior {
                net: p.net,
                origin_mm: (p.grid_origin.0 + pitch_off.0, p.grid_origin.1 + pitch_off.1),
                pitch_mm: pitch,
                h: p.h,
                w: p.w,
                occ,
                dir,
                via,
                layers_present: a.layers,
                tiles: p.origins.len(),
            }
        })
        .collect())
}
