//! Simple f32 reference backend: direct loops, parallel over (tile, channel).
//! Meant for correctness tests and as the semantic definition of every op;
//! not tuned (the product path is [`crate::engine::gpu`]).
use std::sync::Arc;

use rayon::prelude::*;

use crate::engine::error::{InferError, Result};
use crate::engine::graph::{InputSlot, Op, Prologue, TensorInfo};
use crate::engine::{Model, OUT_CH, TensorInferBackend, TileInput, TileOutput, check_tile};

pub struct CpuBackend {
    model: Arc<Model>,
    max_batch: usize,
}

impl CpuBackend {
    pub fn new(model: Arc<Model>) -> Self {
        CpuBackend {
            model,
            max_batch: 8,
        }
    }
}

#[inline]
fn silu(v: f32) -> f32 {
    v / (1.0 + (-v).exp())
}

#[inline]
fn sigmoid(v: f32) -> f32 {
    1.0 / (1.0 + (-v).exp())
}

fn get(t: &[Option<Vec<f32>>], id: usize) -> Result<&[f32]> {
    t.get(id)
        .and_then(|x| x.as_deref())
        .ok_or_else(|| InferError::Gpu(format!("cpu: tensor {id} not computed")))
}

fn info(model: &Model, id: usize) -> TensorInfo {
    model.graph.tensors.get(id).copied().unwrap_or(TensorInfo {
        c: 0,
        h: 0,
        w: 0,
        kind: crate::engine::graph::TensorKind::Act,
    })
}

impl CpuBackend {
    fn run(&self, tiles: &[TileInput<'_>]) -> Result<Vec<TileOutput>> {
        let m = &*self.model;
        let g = &m.graph;
        let nb = tiles.len();
        let last = g.last_use();
        let mut t: Vec<Option<Vec<f32>>> = vec![None; g.tensors.len()];
        for (oi, op) in g.ops.iter().enumerate() {
            let out_id = op.output();
            let oinf = info(m, out_id);
            let per = oinf.per_tile();
            let mut out = vec![0f32; nb * per];
            match op {
                Op::Load { slot, .. } => {
                    for (b, tile) in tiles.iter().enumerate() {
                        let dst = &mut out[b * per..(b + 1) * per];
                        match slot {
                            InputSlot::Input => dst
                                .iter_mut()
                                .zip(tile.input)
                                .for_each(|(d, &s)| *d = f32::from(s) / 255.0),
                            InputSlot::Context => dst
                                .iter_mut()
                                .zip(tile.context)
                                .for_each(|(d, &s)| *d = f32::from(s) / 255.0),
                            InputSlot::Cond => {
                                dst.iter_mut().zip(tile.cond).for_each(|(d, &s)| *d = s)
                            }
                        }
                    }
                }
                Op::Conv {
                    x,
                    w,
                    b,
                    cin,
                    cout,
                    k,
                    stride,
                    pad,
                    up,
                    pro,
                    res,
                    ..
                } => {
                    let xi = info(m, *x);
                    let xs = get(&t, *x)?;
                    // prologue applied once
                    let xp: Vec<f32> = match pro {
                        Prologue::None => xs.to_vec(),
                        Prologue::Affine(a) | Prologue::AffineSilu(a) => {
                            let aff = get(&t, *a)?;
                            let s = matches!(pro, Prologue::AffineSilu(_));
                            let hw = xi.h * xi.w;
                            xs.iter()
                                .enumerate()
                                .map(|(i, &v)| {
                                    let bc = i / hw;
                                    let y = v * aff[2 * bc] + aff[2 * bc + 1];
                                    if s { silu(y) } else { y }
                                })
                                .collect()
                        }
                    };
                    let wt = &g.params[*w].data;
                    let bias = &g.params[*b].data;
                    let resd = match res {
                        Some(r) => Some(get(&t, *r)?),
                        None => None,
                    };
                    let (hl, wl) = if *up {
                        (xi.h * 2, xi.w * 2)
                    } else {
                        (xi.h, xi.w)
                    };
                    let (ho, wo) = (oinf.h, oinf.w);
                    let (cin, cout, k, stride, pad, up) = (*cin, *cout, *k, *stride, *pad, *up);
                    out.par_chunks_mut(ho * wo)
                        .enumerate()
                        .for_each(|(bc, plane)| {
                            let (bi, co) = (bc / cout, bc % cout);
                            plane.fill(bias[co]);
                            for ci in 0..cin {
                                let src = &xp[(bi * cin + ci) * xi.h * xi.w
                                    ..(bi * cin + ci + 1) * xi.h * xi.w];
                                for ky in 0..k {
                                    for kx in 0..k {
                                        let wv = wt[((co * cin + ci) * k + ky) * k + kx];
                                        for oy in 0..ho {
                                            let iy = (oy * stride + ky) as isize - pad as isize;
                                            if iy < 0 || iy >= hl as isize {
                                                continue;
                                            }
                                            let sy = if up { iy as usize / 2 } else { iy as usize };
                                            let row = &src[sy * xi.w..(sy + 1) * xi.w];
                                            let orow = &mut plane[oy * wo..(oy + 1) * wo];
                                            if stride == 1 && !up {
                                                // contiguous fast path
                                                let lo = pad.saturating_sub(kx);
                                                let hi = (wl + pad).saturating_sub(kx).min(wo);
                                                for ox in lo..hi {
                                                    orow[ox] += wv * row[ox + kx - pad];
                                                }
                                            } else {
                                                for (ox, o) in orow.iter_mut().enumerate() {
                                                    let ix =
                                                        (ox * stride + kx) as isize - pad as isize;
                                                    if ix < 0 || ix >= wl as isize {
                                                        continue;
                                                    }
                                                    let sx = if up {
                                                        ix as usize / 2
                                                    } else {
                                                        ix as usize
                                                    };
                                                    *o += wv * row[sx];
                                                }
                                            }
                                        }
                                    }
                                }
                            }
                            if let Some(r) = resd {
                                let rr = &r[bc * ho * wo..(bc + 1) * ho * wo];
                                plane.iter_mut().zip(rr).for_each(|(o, v)| *o += v);
                            }
                        });
                }
                Op::Norm {
                    x,
                    groups,
                    eps,
                    gamma,
                    beta,
                    film,
                    ..
                } => {
                    let xi = info(m, *x);
                    let xs = get(&t, *x)?;
                    let fl = match film {
                        Some(f) => Some(get(&t, *f)?),
                        None => None,
                    };
                    let (c, hw, gs) = (xi.c, xi.h * xi.w, *groups);
                    let cg = c / gs;
                    let (gm, bt) = (&g.params[*gamma].data, &g.params[*beta].data);
                    for bi in 0..nb {
                        for gi in 0..gs {
                            let s = &xs[(bi * c + gi * cg) * hw..(bi * c + (gi + 1) * cg) * hw];
                            let n = s.len() as f64;
                            let mean = s.iter().map(|&v| f64::from(v)).sum::<f64>() / n;
                            let var = s
                                .iter()
                                .map(|&v| (f64::from(v) - mean).powi(2))
                                .sum::<f64>()
                                / n;
                            let rstd = 1.0 / (var + f64::from(*eps)).sqrt();
                            for cc in 0..cg {
                                let ch = gi * cg + cc;
                                let (sc, sh) = match fl {
                                    Some(f) => (
                                        f64::from(f[bi * 2 * c + ch]),
                                        f64::from(f[bi * 2 * c + c + ch]),
                                    ),
                                    None => (1.0, 0.0),
                                };
                                let a = rstd * f64::from(gm[ch]);
                                out[(bi * c + ch) * 2] = (a * sc) as f32;
                                out[(bi * c + ch) * 2 + 1] =
                                    ((f64::from(bt[ch]) - mean * a) * sc + sh) as f32;
                            }
                        }
                    }
                }
                Op::Apply {
                    x, aff, silu: s, ..
                } => {
                    let xi = info(m, *x);
                    let (xs, af) = (get(&t, *x)?, get(&t, *aff)?);
                    let hw = xi.h * xi.w;
                    for (i, o) in out.iter_mut().enumerate() {
                        let bc = i / hw;
                        let y = xs[i] * af[2 * bc] + af[2 * bc + 1];
                        *o = if *s { silu(y) } else { y };
                    }
                }
                Op::Linear {
                    x,
                    w,
                    b,
                    cin,
                    cout,
                    in_silu,
                    add,
                    out_silu,
                    ..
                } => {
                    let xs = get(&t, *x)?;
                    let ad = match add {
                        Some(a) => Some(get(&t, *a)?),
                        None => None,
                    };
                    let (wt, bias) = (&g.params[*w].data, &g.params[*b].data);
                    for bi in 0..nb {
                        for o in 0..*cout {
                            let mut acc = bias[o];
                            for i in 0..*cin {
                                let v = xs[bi * cin + i];
                                acc += wt[o * cin + i] * if *in_silu { silu(v) } else { v };
                            }
                            if let Some(a) = ad {
                                acc += a[bi * cout + o];
                            }
                            out[bi * cout + o] = if *out_silu { silu(acc) } else { acc };
                        }
                    }
                }
                Op::Pool { x, .. } => {
                    let xi = info(m, *x);
                    let xs = get(&t, *x)?;
                    let (oh, ow) = (oinf.h, oinf.w);
                    for bc in 0..nb * xi.c {
                        for oy in 0..oh {
                            let (y0, y1) = (oy * xi.h / oh, ((oy + 1) * xi.h).div_ceil(oh));
                            for ox in 0..ow {
                                let (x0, x1) = (ox * xi.w / ow, ((ox + 1) * xi.w).div_ceil(ow));
                                let mut s = 0f32;
                                for yy in y0..y1 {
                                    for xx in x0..x1 {
                                        s += xs[(bc * xi.h + yy) * xi.w + xx];
                                    }
                                }
                                out[(bc * oh + oy) * ow + ox] = s / ((y1 - y0) * (x1 - x0)) as f32;
                            }
                        }
                    }
                }
                Op::Attn { q, kv, heads, .. } => {
                    let (qi, ki) = (info(m, *q), info(m, *kv));
                    let (qs, kvs) = (get(&t, *q)?, get(&t, *kv)?);
                    let (c, nq, nk) = (qi.c, qi.h * qi.w, ki.h * ki.w);
                    let d = c / heads;
                    let scale = 1.0 / (d as f32).sqrt();
                    out.par_chunks_mut(c * nq).enumerate().for_each(|(bi, ob)| {
                        let mut s = vec![0f32; nk];
                        for h in 0..*heads {
                            for i in 0..nq {
                                let mut mx = f32::NEG_INFINITY;
                                for (tk, sv) in s.iter_mut().enumerate() {
                                    let mut acc = 0f32;
                                    for j in 0..d {
                                        acc += qs[(bi * c + h * d + j) * nq + i]
                                            * kvs[(bi * 2 * c + h * d + j) * nk + tk];
                                    }
                                    *sv = acc * scale;
                                    mx = mx.max(*sv);
                                }
                                let mut l = 0f32;
                                for sv in s.iter_mut() {
                                    *sv = (*sv - mx).exp();
                                    l += *sv;
                                }
                                for j in 0..d {
                                    let mut acc = 0f32;
                                    for (tk, sv) in s.iter().enumerate() {
                                        acc += sv * kvs[(bi * 2 * c + c + h * d + j) * nk + tk];
                                    }
                                    ob[(h * d + j) * nq + i] = acc / l;
                                }
                            }
                        }
                    });
                }
                Op::Concat { a, b, .. } => {
                    let (ai, bi_) = (info(m, *a), info(m, *b));
                    let (asl, bsl) = (get(&t, *a)?, get(&t, *b)?);
                    let (pa, pb) = (ai.per_tile(), bi_.per_tile());
                    for bi in 0..nb {
                        out[bi * per..bi * per + pa].copy_from_slice(&asl[bi * pa..(bi + 1) * pa]);
                        out[bi * per + pa..(bi + 1) * per]
                            .copy_from_slice(&bsl[bi * pb..(bi + 1) * pb]);
                    }
                }
                Op::HeadPost { x, .. } => {
                    let xs = get(&t, *x)?;
                    let hw = oinf.h * oinf.w;
                    for bi in 0..nb {
                        let base = bi * OUT_CH * hw;
                        for p in 0..hw {
                            let v = |c: usize| xs[base + c * hw + p];
                            for l in 0..4 {
                                out[base + l * hw + p] = sigmoid(v(l));
                                let (cx, sx) = (v(4 + 2 * l), v(5 + 2 * l));
                                let n = (cx * cx + sx * sx).sqrt().max(1e-6);
                                out[base + (4 + 2 * l) * hw + p] = cx / n;
                                out[base + (5 + 2 * l) * hw + p] = sx / n;
                            }
                            out[base + 12 * hw + p] = sigmoid(v(12));
                        }
                    }
                }
            }
            t[out_id] = Some(out);
            for id in op.inputs() {
                if last.get(id).copied() == Some(oi) {
                    t[id] = None;
                }
            }
        }
        let res = t
            .get_mut(g.output)
            .and_then(Option::take)
            .ok_or_else(|| InferError::Gpu("cpu: no output".into()))?;
        let per = OUT_CH * g.tile_px * g.tile_px;
        Ok(res
            .chunks_exact(per)
            .map(|c| TileOutput {
                tile_px: g.tile_px,
                data: c.to_vec(),
            })
            .collect())
    }
}

impl TensorInferBackend for CpuBackend {
    fn describe(&self) -> String {
        format!(
            "cpu-reference f32 ({} threads)",
            rayon::current_num_threads()
        )
    }

    fn max_batch(&self) -> usize {
        self.max_batch
    }

    fn model(&self) -> &Model {
        &self.model
    }

    fn infer(&self, tiles: &[TileInput<'_>]) -> Result<Vec<TileOutput>> {
        for tile in tiles {
            check_tile(&self.model, tile)?;
        }
        let mut out = Vec::with_capacity(tiles.len());
        for chunk in tiles.chunks(self.max_batch.max(1)) {
            out.extend(self.run(chunk)?);
        }
        Ok(out)
    }
}
