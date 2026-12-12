//! Static op graph for `CondUNet`, built once from the manifest + weights and
//! executed unchanged by every backend.
//!
//! Tensors are per-tile `[C, H, W]` (batch-major in memory: `[B, C, H, W]`).
//! Fusions (exact up to float rounding): GroupNorm (+FiLM) becomes a per-(tile,
//! channel) affine `y = a·x + b` that the next conv applies while loading its
//! input (with SiLU and zero padding after activation, as in PyTorch); nearest
//! 2× upsampling is folded into the following conv's input indexing; the
//! residual add is the conv epilogue; attention projections are 1×1 convs.
use std::collections::{BTreeSet, HashMap};

use crate::engine::error::{InferError, Result};
use crate::engine::manifest::Architecture;

pub type TensorId = usize;
pub type ParamId = usize;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TensorKind {
    /// Activation in the backend's storage precision.
    Act,
    /// Per-(tile, channel) affine `(a, b)` pairs, always f32: `[C, 2]`.
    Affine,
    /// Final probabilities, always f32.
    Out,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TensorInfo {
    pub c: usize,
    pub h: usize,
    pub w: usize,
    pub kind: TensorKind,
}

impl TensorInfo {
    pub fn per_tile(&self) -> usize {
        match self.kind {
            TensorKind::Affine => self.c * 2,
            _ => self.c * self.h * self.w,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InputSlot {
    /// `input` u8 [16, T, T] → ·input_scale
    Input,
    /// `context` u8 [7, C, C] → ·context_scale
    Context,
    /// `cond` f32 [12]
    Cond,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Prologue {
    None,
    /// `a·x + b`
    Affine(TensorId),
    /// `silu(a·x + b)`
    AffineSilu(TensorId),
}

#[derive(Clone, Debug, PartialEq)]
pub enum Op {
    Load {
        slot: InputSlot,
        out: TensorId,
    },
    Conv {
        x: TensorId,
        w: ParamId,
        b: ParamId,
        cin: usize,
        cout: usize,
        k: usize,
        stride: usize,
        pad: usize,
        up: bool,
        pro: Prologue,
        res: Option<TensorId>,
        out: TensorId,
    },
    /// GroupNorm statistics → affine; with FiLM `film` = linear output `[2C]` (scale already +1).
    Norm {
        x: TensorId,
        groups: usize,
        eps: f32,
        gamma: ParamId,
        beta: ParamId,
        film: Option<TensorId>,
        out: TensorId,
    },
    Apply {
        x: TensorId,
        aff: TensorId,
        silu: bool,
        out: TensorId,
    },
    Linear {
        x: TensorId,
        w: ParamId,
        b: ParamId,
        cin: usize,
        cout: usize,
        in_silu: bool,
        add: Option<TensorId>,
        out_silu: bool,
        out: TensorId,
    },
    /// Adaptive average pool to `[oh, ow]`.
    Pool {
        x: TensorId,
        out: TensorId,
    },
    /// Scaled dot-product attention; `q` [C, Nq], `kv` [2C, Nk] (k then v), heads split C.
    Attn {
        q: TensorId,
        kv: TensorId,
        heads: usize,
        out: TensorId,
    },
    Concat {
        a: TensorId,
        b: TensorId,
        out: TensorId,
    },
    /// 13 logits → sigmoid occ / l2-normalised dir pairs / sigmoid via.
    HeadPost {
        x: TensorId,
        out: TensorId,
    },
}

impl Op {
    pub fn inputs(&self) -> Vec<TensorId> {
        match self {
            Op::Load { .. } => vec![],
            Op::Conv { x, pro, res, .. } => {
                let mut v = vec![*x];
                if let Prologue::Affine(a) | Prologue::AffineSilu(a) = pro {
                    v.push(*a);
                }
                v.extend(res);
                v
            }
            Op::Norm { x, film, .. } => {
                let mut v = vec![*x];
                v.extend(film);
                v
            }
            Op::Apply { x, aff, .. } => vec![*x, *aff],
            Op::Linear { x, add, .. } => {
                let mut v = vec![*x];
                v.extend(add);
                v
            }
            Op::Pool { x, .. } | Op::HeadPost { x, .. } => vec![*x],
            Op::Attn { q, kv, .. } => vec![*q, *kv],
            Op::Concat { a, b, .. } => vec![*a, *b],
        }
    }

    pub fn output(&self) -> TensorId {
        match self {
            Op::Load { out, .. }
            | Op::Conv { out, .. }
            | Op::Norm { out, .. }
            | Op::Apply { out, .. }
            | Op::Linear { out, .. }
            | Op::Pool { out, .. }
            | Op::Attn { out, .. }
            | Op::Concat { out, .. }
            | Op::HeadPost { out, .. } => *out,
        }
    }
}

/// A named f32 parameter.
#[derive(Clone, Debug, PartialEq)]
pub struct Param {
    pub name: String,
    pub shape: Vec<usize>,
    pub data: Vec<f32>,
}

/// (name, shape, is GroupNorm parameter) found by shape discovery.
pub type Discovered = (String, Vec<usize>, bool);

/// Raw weights by name (shape, data).
pub type WeightMap = HashMap<String, (Vec<usize>, Vec<f32>)>;

#[derive(Clone, Debug)]
pub struct Graph {
    pub tensors: Vec<TensorInfo>,
    pub ops: Vec<Op>,
    pub params: Vec<Param>,
    pub output: TensorId,
    pub tile_px: usize,
    pub context_px: usize,
}

pub fn gn_groups(ch: usize) -> usize {
    let mut g = 32;
    while !ch.is_multiple_of(g) {
        g /= 2;
    }
    g
}

struct Builder<'a> {
    tensors: Vec<TensorInfo>,
    ops: Vec<Op>,
    params: Vec<Param>,
    weights: &'a mut WeightMap,
    eps: f32,
    /// Shape discovery: record (name, shape, is_norm) instead of taking weights.
    discover: Option<Vec<Discovered>>,
    norm_param: bool,
}

impl Builder<'_> {
    fn tensor(&mut self, c: usize, h: usize, w: usize, kind: TensorKind) -> TensorId {
        self.tensors.push(TensorInfo { c, h, w, kind });
        self.tensors.len() - 1
    }

    fn info(&self, t: TensorId) -> TensorInfo {
        self.tensors.get(t).copied().unwrap_or(TensorInfo {
            c: 0,
            h: 0,
            w: 0,
            kind: TensorKind::Act,
        })
    }

    fn param(&mut self, name: &str, shape: &[usize]) -> Result<ParamId> {
        if let Some(d) = self.discover.as_mut() {
            d.push((name.to_owned(), shape.to_vec(), self.norm_param));
            self.params.push(Param {
                name: name.to_owned(),
                shape: shape.to_vec(),
                data: vec![],
            });
            return Ok(self.params.len() - 1);
        }
        let (s, data) = self
            .weights
            .remove(name)
            .ok_or_else(|| InferError::MissingTensor(name.to_owned()))?;
        if s != shape {
            return Err(InferError::TensorShape {
                name: name.to_owned(),
                expected: shape.to_vec(),
                actual: s,
            });
        }
        self.params.push(Param {
            name: name.to_owned(),
            shape: s,
            data,
        });
        Ok(self.params.len() - 1)
    }

    /// Linear weight `[out, in]` used as a 1×1 conv.
    fn linear_param(
        &mut self,
        prefix: &str,
        cin: usize,
        cout: usize,
    ) -> Result<(ParamId, ParamId)> {
        Ok((
            self.param(&format!("{prefix}.weight"), &[cout, cin])?,
            self.param(&format!("{prefix}.bias"), &[cout])?,
        ))
    }

    #[allow(clippy::too_many_arguments)]
    fn conv(
        &mut self,
        x: TensorId,
        prefix: &str,
        cout: usize,
        k: usize,
        stride: usize,
        up: bool,
        pro: Prologue,
        res: Option<TensorId>,
        linear_weight: bool,
    ) -> Result<TensorId> {
        let xi = self.info(x);
        let cin = xi.c;
        let (w, b) = if linear_weight {
            self.linear_param(prefix, cin, cout)?
        } else {
            (
                self.param(&format!("{prefix}.weight"), &[cout, cin, k, k])?,
                self.param(&format!("{prefix}.bias"), &[cout])?,
            )
        };
        let pad = k / 2;
        let (hl, wl) = if up {
            (xi.h * 2, xi.w * 2)
        } else {
            (xi.h, xi.w)
        };
        let ho = (hl + 2 * pad - k) / stride + 1;
        let wo = (wl + 2 * pad - k) / stride + 1;
        let out = self.tensor(cout, ho, wo, TensorKind::Act);
        self.ops.push(Op::Conv {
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
            out,
        });
        Ok(out)
    }

    fn norm(&mut self, x: TensorId, prefix: &str, film: Option<TensorId>) -> Result<TensorId> {
        let c = self.info(x).c;
        self.norm_param = true;
        let gamma = self.param(&format!("{prefix}.weight"), &[c]);
        let beta = self.param(&format!("{prefix}.bias"), &[c]);
        self.norm_param = false;
        let (gamma, beta) = (gamma?, beta?);
        let out = self.tensor(c, 1, 1, TensorKind::Affine);
        self.ops.push(Op::Norm {
            x,
            groups: gn_groups(c),
            eps: self.eps,
            gamma,
            beta,
            film,
            out,
        });
        Ok(out)
    }

    fn linear(
        &mut self,
        x: TensorId,
        prefix: &str,
        cout: usize,
        in_silu: bool,
        add: Option<TensorId>,
        out_silu: bool,
    ) -> Result<TensorId> {
        let cin = self.info(x).c;
        let (w, b) = self.linear_param(prefix, cin, cout)?;
        let out = self.tensor(cout, 1, 1, TensorKind::Act);
        self.ops.push(Op::Linear {
            x,
            w,
            b,
            cin,
            cout,
            in_silu,
            add,
            out_silu,
            out,
        });
        Ok(out)
    }

    fn resblock(
        &mut self,
        x: TensorId,
        prefix: &str,
        cout: usize,
        e: TensorId,
    ) -> Result<TensorId> {
        let cin = self.info(x).c;
        let a1 = self.norm(x, &format!("{prefix}.n1"), None)?;
        let h = self.conv(
            x,
            &format!("{prefix}.c1"),
            cout,
            3,
            1,
            false,
            Prologue::AffineSilu(a1),
            None,
            false,
        )?;
        let film = self.linear(e, &format!("{prefix}.film"), 2 * cout, false, None, false)?;
        let a2 = self.norm(h, &format!("{prefix}.n2"), Some(film))?;
        let skip = if cin != cout {
            self.conv(
                x,
                &format!("{prefix}.skip"),
                cout,
                1,
                1,
                false,
                Prologue::None,
                None,
                false,
            )?
        } else {
            x
        };
        self.conv(
            h,
            &format!("{prefix}.c2"),
            cout,
            3,
            1,
            false,
            Prologue::AffineSilu(a2),
            Some(skip),
            false,
        )
    }

    fn attention(
        &mut self,
        x: TensorId,
        prefix: &str,
        heads: usize,
        ctx: Option<TensorId>,
    ) -> Result<TensorId> {
        let xi = self.info(x);
        let c = xi.c;
        let a = self.norm(x, &format!("{prefix}.norm"), None)?;
        let q = self.conv(
            x,
            &format!("{prefix}.q"),
            c,
            1,
            1,
            false,
            Prologue::Affine(a),
            None,
            true,
        )?;
        let kv = match ctx {
            None => self.conv(
                x,
                &format!("{prefix}.kv"),
                2 * c,
                1,
                1,
                false,
                Prologue::Affine(a),
                None,
                true,
            )?,
            Some(t) => self.conv(
                t,
                &format!("{prefix}.kv"),
                2 * c,
                1,
                1,
                false,
                Prologue::None,
                None,
                true,
            )?,
        };
        let o = self.tensor(c, xi.h, xi.w, TensorKind::Act);
        self.ops.push(Op::Attn {
            q,
            kv,
            heads,
            out: o,
        });
        self.conv(
            o,
            &format!("{prefix}.out"),
            c,
            1,
            1,
            false,
            Prologue::None,
            Some(x),
            true,
        )
    }
}

impl Graph {
    /// Build the `CondUNet` graph. Consumes the tensors it uses from `weights`
    /// and fails if any tensor is missing, mis-shaped or left over.
    pub fn build(
        arch: &Architecture,
        tile_px: usize,
        context_px: usize,
        weights: WeightMap,
    ) -> Result<Graph> {
        Self::build_inner(arch, tile_px, context_px, weights, false).map(|(g, _)| g)
    }

    fn build_inner(
        arch: &Architecture,
        tile_px: usize,
        context_px: usize,
        mut weights: WeightMap,
        discover: bool,
    ) -> Result<(Graph, Vec<Discovered>)> {
        arch.validate()?;
        let mut b = Builder {
            tensors: vec![],
            ops: vec![],
            params: vec![],
            weights: &mut weights,
            eps: arch.gn_eps as f32,
            discover: discover.then(Vec::new),
            norm_param: false,
        };
        let x = b.tensor(arch.in_ch, tile_px, tile_px, TensorKind::Act);
        b.ops.push(Op::Load {
            slot: InputSlot::Input,
            out: x,
        });
        let ctx = b.tensor(arch.ctx_in, context_px, context_px, TensorKind::Act);
        b.ops.push(Op::Load {
            slot: InputSlot::Context,
            out: ctx,
        });
        let cond = b.tensor(arch.cond_in, 1, 1, TensorKind::Act);
        b.ops.push(Op::Load {
            slot: InputSlot::Cond,
            out: cond,
        });

        // context encoder: 4 × (conv s2, GN, SiLU); each GN+SiLU is applied by the next conv's prologue
        let ch = arch.ctx_ch;
        let mut f = ctx;
        let mut pro = Prologue::None;
        for (i, w) in [ch / 4, ch / 2, ch, ch].into_iter().enumerate() {
            f = b.conv(
                f,
                &format!("ctx.net.{}", 3 * i),
                w,
                3,
                2,
                false,
                pro,
                None,
                false,
            )?;
            let a = b.norm(f, &format!("ctx.net.{}", 3 * i + 1), None)?;
            pro = Prologue::AffineSilu(a);
        }
        let fa = match pro {
            Prologue::AffineSilu(a) => {
                let fi = b.info(f);
                let out = b.tensor(fi.c, fi.h, fi.w, TensorKind::Act);
                b.ops.push(Op::Apply {
                    x: f,
                    aff: a,
                    silu: true,
                    out,
                });
                out
            }
            _ => f,
        };
        let th = arch.ctx_tokens;
        let tokens = b.tensor(ch, th, th, TensorKind::Act);
        b.ops.push(Op::Pool { x: fa, out: tokens });
        let tmean = b.tensor(ch, 1, 1, TensorKind::Act);
        b.ops.push(Op::Pool {
            x: tokens,
            out: tmean,
        });
        let ctx_vec = b.linear(tmean, "ctx.to_emb", arch.emb, false, None, false)?;
        let h1 = b.linear(cond, "cond_mlp.0", arch.emb, false, None, false)?;
        let e = b.linear(h1, "cond_mlp.2", arch.emb, true, Some(ctx_vec), true)?;

        let chs: Vec<usize> = arch.mults.iter().map(|m| arch.base * m).collect();
        let mut h = b.conv(x, "stem", chs[0], 3, 1, false, Prologue::None, None, false)?;
        let mut skips = vec![];
        let n = chs.len();
        for (i, &c) in chs.iter().enumerate() {
            for j in 0..arch.blocks {
                h = b.resblock(h, &format!("down.{i}.{j}"), c, e)?;
            }
            skips.push(h);
            if i + 1 < n {
                let hc = b.info(h).c;
                h = b.conv(
                    h,
                    &format!("downsample.{i}"),
                    hc,
                    3,
                    2,
                    false,
                    Prologue::None,
                    None,
                    false,
                )?;
            }
        }
        let c = b.info(h).c;
        h = b.resblock(h, "mid1", c, e)?;
        for i in 0..arch.bottleneck_attn {
            h = b.attention(h, &format!("mid_attn.{i}.0"), arch.attn_heads, None)?;
            h = b.attention(h, &format!("mid_attn.{i}.1"), arch.attn_heads, Some(tokens))?;
        }
        h = b.resblock(h, "mid2", c, e)?;
        for (ui, i) in (0..n).rev().enumerate() {
            let s = skips
                .pop()
                .ok_or_else(|| InferError::BadArchitecture("skip stack underflow".into()))?;
            let (hi, si) = (b.info(h), b.info(s));
            if (hi.h, hi.w) != (si.h, si.w) {
                return Err(InferError::BadArchitecture(format!(
                    "skip size mismatch at level {i}: {hi:?} vs {si:?}"
                )));
            }
            let cat = b.tensor(hi.c + si.c, hi.h, hi.w, TensorKind::Act);
            b.ops.push(Op::Concat {
                a: h,
                b: s,
                out: cat,
            });
            h = cat;
            for j in 0..arch.blocks {
                h = b.resblock(h, &format!("up.{ui}.{j}"), chs[i], e)?;
            }
            if i > 0 {
                h = b.conv(
                    h,
                    &format!("upsample.{ui}"),
                    chs[i - 1],
                    3,
                    1,
                    true,
                    Prologue::None,
                    None,
                    false,
                )?;
            }
        }
        let a = b.norm(h, "out_norm", None)?;
        let logits = b.conv(
            h,
            "head",
            3 * arch.max_layers + 1,
            3,
            1,
            false,
            Prologue::AffineSilu(a),
            None,
            false,
        )?;
        let li = b.info(logits);
        let out = b.tensor(li.c, li.h, li.w, TensorKind::Out);
        b.ops.push(Op::HeadPost { x: logits, out });
        let (tensors, ops, params, found) =
            (b.tensors, b.ops, b.params, b.discover.unwrap_or_default());
        if let Some(k) = weights.keys().collect::<BTreeSet<_>>().into_iter().next() {
            return Err(InferError::UnexpectedTensor(k.clone()));
        }
        if (li.h, li.w) != (tile_px, tile_px) {
            return Err(InferError::BadArchitecture(format!(
                "output {}x{} != tile {tile_px}",
                li.h, li.w
            )));
        }
        Ok((
            Graph {
                tensors,
                ops,
                params,
                output: out,
                tile_px,
                context_px,
            },
            found,
        ))
    }

    /// Multiply-adds ×2 per tile.
    pub fn flops_per_tile(&self) -> f64 {
        let mut f = 0.0;
        for op in &self.ops {
            match op {
                Op::Conv {
                    cin, cout, k, out, ..
                } => {
                    let o = self.tensors[*out];
                    f += 2.0 * (*cin * *cout * k * k) as f64 * (o.h * o.w) as f64;
                }
                Op::Linear { cin, cout, .. } => f += 2.0 * (*cin * *cout) as f64,
                Op::Attn { q, kv, .. } => {
                    let (qi, ki) = (self.tensors[*q], self.tensors[*kv]);
                    f += 4.0 * (qi.c * qi.h * qi.w) as f64 * (ki.h * ki.w) as f64;
                }
                _ => {}
            }
        }
        f
    }

    pub fn param_count(&self) -> usize {
        self.params.iter().map(|p| p.data.len()).sum()
    }

    /// For every tensor, the index of the last op reading it (`ops.len()` for the output).
    pub fn last_use(&self) -> Vec<usize> {
        let mut last = vec![0usize; self.tensors.len()];
        for (i, op) in self.ops.iter().enumerate() {
            last[op.output()] = last[op.output()].max(i);
            for t in op.inputs() {
                last[t] = i;
            }
        }
        if let Some(l) = last.get_mut(self.output) {
            *l = self.ops.len();
        }
        last
    }
}

/// Names, shapes and "is GroupNorm" of every tensor of the architecture, in build order.
pub fn expected_shapes(
    arch: &Architecture,
    tile_px: usize,
    context_px: usize,
) -> Result<Vec<Discovered>> {
    Graph::build_inner(arch, tile_px, context_px, WeightMap::new(), true).map(|(_, f)| f)
}

/// Deterministic random weights with the shapes `CondUNet` exports (fan-in
/// scaled uniform, GroupNorm γ≈1, β≈0, FiLM scale fold applied). For benches.
pub fn random_weights(
    arch: &Architecture,
    tile_px: usize,
    context_px: usize,
    seed: u64,
) -> Result<WeightMap> {
    let mut rng = seed ^ 0x9E37_79B9_7F4A_7C15;
    let mut next = move || {
        rng ^= rng << 13;
        rng ^= rng >> 7;
        rng ^= rng << 17;
        ((rng >> 11) as f64 / (1u64 << 53) as f64) as f32 * 2.0 - 1.0
    };
    let mut m = WeightMap::new();
    for (name, shape, is_norm) in expected_shapes(arch, tile_px, context_px)? {
        let n: usize = shape.iter().product();
        let mut data: Vec<f32> = if is_norm {
            let base = if name.ends_with(".weight") { 1.0 } else { 0.0 };
            (0..n).map(|_| base + 0.2 * next()).collect()
        } else {
            let fan_in = m
                .get(&name.replace(".bias", ".weight"))
                .map_or(1, |(s, _): &(Vec<usize>, Vec<f32>)| {
                    s.iter().skip(1).product::<usize>()
                });
            let fan_in = if name.ends_with(".weight") {
                shape.iter().skip(1).product::<usize>()
            } else {
                fan_in
            };
            let bound = 0.7 / (fan_in.max(1) as f32).sqrt();
            (0..n).map(|_| bound * next()).collect()
        };
        if name.ends_with(".film.bias") {
            for v in data.iter_mut().take(n / 2) {
                *v += 1.0;
            }
        }
        m.insert(name, (shape, data));
    }
    Ok(m)
}
