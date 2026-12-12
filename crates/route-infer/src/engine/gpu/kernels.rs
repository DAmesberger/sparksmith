//! WGSL compute kernels. `T` is the storage type of activations and weights
//! (f16 with `SHADER_F16`, else f32); arithmetic and accumulation are f32.
//! At most 6 storage buffers + 1 uniform per kernel (downlevel limit is 8).

pub const PRELUDE_F32: &str = "alias T = f32;\n";
pub const PRELUDE_F16: &str = "enable f16;\nalias T = f16;\n";

/// Common 1-D index helper: 256-thread groups laid out on a 2-D grid.
const GID: &str = r#"
fn gid(wg: vec3<u32>, nwg: vec3<u32>, li: u32) -> u32 {
    return (wg.y * nwg.x + wg.x) * 256u + li;
}
"#;

pub const LOAD_U8: &str = r#"
struct P { n: u32, _a: u32, _b: u32, _c: u32 }
@group(0) @binding(0) var<uniform> p: P;
@group(0) @binding(1) var<storage, read> src: array<u32>;
@group(0) @binding(2) var<storage, read_write> dst: array<T>;
@compute @workgroup_size(256)
fn main(@builtin(workgroup_id) wg: vec3<u32>, @builtin(num_workgroups) nwg: vec3<u32>, @builtin(local_invocation_index) li: u32) {
    let i = gid(wg, nwg, li);
    if (i >= p.n) { return; }
    let v = (src[i / 4u] >> ((i % 4u) * 8u)) & 255u;
    dst[i] = T(f32(v) / 255.0);
}
"#;

pub const LOAD_F32: &str = r#"
struct P { n: u32, _a: u32, _b: u32, _c: u32 }
@group(0) @binding(0) var<uniform> p: P;
@group(0) @binding(1) var<storage, read> src: array<f32>;
@group(0) @binding(2) var<storage, read_write> dst: array<T>;
@compute @workgroup_size(256)
fn main(@builtin(workgroup_id) wg: vec3<u32>, @builtin(num_workgroups) nwg: vec3<u32>, @builtin(local_invocation_index) li: u32) {
    let i = gid(wg, nwg, li);
    if (i >= p.n) { return; }
    dst[i] = T(src[i]);
}
"#;

/// Implicit-GEMM convolution: M = Cout, N = B·Ho·Wo, K = Cin·k·k.
/// 256 threads as `ty_n × tx_n`; each owns `rb × cb` blocks of 4×4 outputs,
/// blocks spaced one thread-row/column span apart so workgroup-memory reads
/// are contiguous; output tile `bm = 4·rb·ty_n` × `bn = 4·cb·tx_n`, `bk`-deep K slices. Prologue (GroupNorm affine
/// [+ SiLU]) applied on load with zero padding after it; nearest-2×
/// upsampling by index; epilogue bias + residual. Generated unrolled.
pub fn conv_source(
    rb: usize,
    cb: usize,
    ty_n: usize,
    tx_n: usize,
    bk: usize,
    half: bool,
) -> String {
    // f16 mode: f16 workgroup tiles and f16 FMAs within one K slice, summed
    // into f32 accumulators after every slice (bounded f16 partial sums).
    let sh = if half { "f16" } else { "f32" };
    let (bm, bn) = (rb * ty_n * 4, cb * tx_n * 4);
    let mut acc_decl = String::new();
    let mut fma = String::new();
    let mut put = String::new();
    let mut part_decl = String::new();
    let mut flush = String::new();
    for r in 0..rb {
        fma += &format!(
            "            let a{r} = As[kk * {q}u + {o}u + ty];\n",
            q = bm / 4,
            o = r * ty_n
        );
    }
    for c in 0..cb {
        fma += &format!(
            "            let b{c} = Bs[kk * {q}u + {o}u + tx];\n",
            q = bn / 4,
            o = c * tx_n
        );
    }
    for r in 0..rb {
        for i in 0..4 {
            for c in 0..cb {
                acc_decl += &format!("    var acc_{r}_{i}_{c} = vec4<f32>(0.0);\n");
                let comp = ["x", "y", "z", "w"][i];
                if half {
                    part_decl += &format!("        var s_{r}_{i}_{c} = vec4<f16>(0.0);\n");
                    fma += &format!(
                        "            s_{r}_{i}_{c} = fma(vec4<f16>(a{r}.{comp}), b{c}, s_{r}_{i}_{c});\n"
                    );
                    flush += &format!("        acc_{r}_{i}_{c} += vec4<f32>(s_{r}_{i}_{c});\n");
                } else {
                    fma += &format!(
                        "            acc_{r}_{i}_{c} = fma(vec4<f32>(a{r}.{comp}), b{c}, acc_{r}_{i}_{c});\n"
                    );
                }
                put += &format!(
                    "    put(m0 + {ro}u + ty * 4u + {i}u, n0 + {co}u + tx * 4u, acc_{r}_{i}_{c});\n",
                    ro = r * ty_n * 4,
                    co = c * tx_n * 4
                );
            }
        }
    }
    format!(
        r#"
struct P {{
    cin: u32, h: u32, w: u32, cout: u32,
    ho: u32, wo: u32, k: u32, stride: u32,
    pad: u32, up: u32, pro: u32, res: u32,
    ktot: u32, n: u32, fast: u32, _b: u32,
}}
@group(0) @binding(0) var<uniform> p: P;
@group(0) @binding(1) var<storage, read> x: array<T>;
@group(0) @binding(2) var<storage, read> wt: array<T>;
@group(0) @binding(3) var<storage, read> bias: array<T>;
@group(0) @binding(4) var<storage, read> aff: array<f32>;
@group(0) @binding(5) var<storage, read> resb: array<T>;
@group(0) @binding(6) var<storage, read_write> dst: array<T>;

var<workgroup> As: array<vec4<{sh}>, {as_len}>;
var<workgroup> Bs: array<vec4<{sh}>, {bs_len}>;

fn put(row: u32, col0: u32, v: vec4<f32>) {{
    if (row >= p.cout) {{ return; }}
    let bv = f32(bias[row]);
    let hwo = p.ho * p.wo;
    for (var j = 0u; j < 4u; j++) {{
        let n = col0 + j;
        if (n >= p.n) {{ return; }}
        let nb = n / hwo;
        let pix = n - nb * hwo;
        let idx = (nb * p.cout + row) * hwo + pix;
        var o = v[j] + bv;
        if (p.res == 1u) {{ o += f32(resb[idx]); }}
        dst[idx] = T(o);
    }}
}}

@compute @workgroup_size(256)
fn main(@builtin(workgroup_id) wg: vec3<u32>, @builtin(local_invocation_index) li: u32) {{
    let tx = li % {tx_n}u;
    let ty = li / {tx_n}u;
    let m0 = wg.y * {bm}u;
    let n0 = wg.x * {bn}u;
    let hwo = p.ho * p.wo;
    let kk2 = p.k * p.k;
    var hl = p.h;
    var wl = p.w;
    if (p.up == 1u) {{ hl = p.h * 2u; wl = p.w * 2u; }}
    let nn = li % {bn}u;
    let kb = li / {bn}u;
    let n = n0 + nn;
    let nvalid = n < p.n;
    let nbt = n / hwo;
    let pix = n - nbt * hwo;
    let oy = pix / p.wo;
    let ox = pix - oy * p.wo;
    let iy0 = i32(oy * p.stride) - i32(p.pad);
    let ix0 = i32(ox * p.stride) - i32(p.pad);
    let xbase = nbt * p.cin;
    let ak = li % {bk}u;
    let am = li / {bk}u;
{acc_decl}
    for (var k0 = 0u; k0 < p.ktot; k0 += {bk}u) {{
        for (var i = 0u; i < {a_iters}u; i++) {{
            let mm = am + {a_step}u * i;
            let m = m0 + mm;
            let k = k0 + ak;
            var v = 0.0;
            if (m < p.cout && k < p.ktot) {{ v = f32(wt[m * p.ktot + k]); }}
            As[ak * {bmq}u + mm / 4u][mm % 4u] = {sh}(v);
        }}
        // fast path: weights stored (ky, kx, ci)-major and Cin % 16 == 0, so a
        // K slice has one (ky, kx): bounds and address computed once per slice
        var fky = 0u;
        var fkx = 0u;
        var fci = 0u;
        if (p.fast == 1u) {{
            let pos = k0 / p.cin;
            fky = pos / p.k;
            fkx = pos - fky * p.k;
            fci = k0 - pos * p.cin;
        }}
        let fiy = iy0 + i32(fky);
        let fix = ix0 + i32(fkx);
        let fin = nvalid && fiy >= 0 && fiy < i32(hl) && fix >= 0 && fix < i32(wl);
        var fsy = u32(max(fiy, 0));
        var fsx = u32(max(fix, 0));
        if (p.up == 1u) {{ fsy = fsy / 2u; fsx = fsx / 2u; }}
        let fpix = fsy * p.w + fsx;
        let hw = p.h * p.w;
        for (var i = 0u; i < {b_iters}u; i++) {{
            let kk = kb + {b_step}u * i;
            let k = k0 + kk;
            var v = 0.0;
            if (p.fast == 1u) {{
                if (fin) {{
                    let bc = xbase + fci + kk;
                    v = f32(x[bc * hw + fpix]);
                    if (p.pro > 0u) {{
                        v = v * aff[2u * bc] + aff[2u * bc + 1u];
                        if (p.pro == 2u) {{ v = v / (1.0 + exp(-v)); }}
                    }}
                }}
            }} else if (nvalid && k < p.ktot) {{
                let ci = k / kk2;
                let r = k - ci * kk2;
                let ky = r / p.k;
                let kx = r - ky * p.k;
                let iy = iy0 + i32(ky);
                let ix = ix0 + i32(kx);
                if (iy >= 0 && iy < i32(hl) && ix >= 0 && ix < i32(wl)) {{
                    var sy = u32(iy);
                    var sx = u32(ix);
                    if (p.up == 1u) {{ sy = sy / 2u; sx = sx / 2u; }}
                    let bc = xbase + ci;
                    v = f32(x[(bc * p.h + sy) * p.w + sx]);
                    if (p.pro > 0u) {{
                        v = v * aff[2u * bc] + aff[2u * bc + 1u];
                        if (p.pro == 2u) {{ v = v / (1.0 + exp(-v)); }}
                    }}
                }}
            }}
            Bs[kk * {bnq}u + nn / 4u][nn % 4u] = {sh}(v);
        }}
        workgroupBarrier();
{part_decl}        for (var kk = 0u; kk < {bk}u; kk++) {{
{fma}        }}
{flush}        workgroupBarrier();
    }}
{put}}}
"#,
        as_len = bm * bk / 4,
        bs_len = bn * bk / 4,
        bmq = bm / 4,
        bnq = bn / 4,
        a_iters = bm * bk / 256,
        a_step = 256 / bk,
        b_iters = bn * bk / 256,
        b_step = 256 / bn,
    )
}

/// GroupNorm statistics (two-pass, f32) → per-(tile, channel) affine,
/// FiLM (scale already +1) folded in. One workgroup per (group, tile).
pub const NORM: &str = r#"
struct P { c: u32, hw: u32, cg: u32, film: u32, eps: f32, _a: u32, _b: u32, _c: u32 }
@group(0) @binding(0) var<uniform> p: P;
@group(0) @binding(1) var<storage, read> x: array<T>;
@group(0) @binding(2) var<storage, read> gamma: array<T>;
@group(0) @binding(3) var<storage, read> beta: array<T>;
@group(0) @binding(4) var<storage, read> film: array<T>;
@group(0) @binding(5) var<storage, read_write> aff: array<f32>;
var<workgroup> red: array<f32, 256>;

fn reduce(li: u32, v: f32) -> f32 {
    red[li] = v;
    workgroupBarrier();
    for (var s = 128u; s > 0u; s = s >> 1u) {
        if (li < s) { red[li] = red[li] + red[li + s]; }
        workgroupBarrier();
    }
    let r = red[0];
    workgroupBarrier();
    return r;
}

@compute @workgroup_size(256)
fn main(@builtin(workgroup_id) wg: vec3<u32>, @builtin(local_invocation_index) li: u32) {
    let g = wg.x;
    let b = wg.y;
    let n = p.cg * p.hw;
    let base = (b * p.c + g * p.cg) * p.hw;
    var s = 0.0;
    for (var i = li; i < n; i += 256u) { s += f32(x[base + i]); }
    let mean = reduce(li, s) / f32(n);
    var q = 0.0;
    for (var i = li; i < n; i += 256u) { let d = f32(x[base + i]) - mean; q += d * d; }
    let var_ = reduce(li, q) / f32(n);
    let rstd = inverseSqrt(var_ + p.eps);
    for (var c = li; c < p.cg; c += 256u) {
        let ch = g * p.cg + c;
        var sc = 1.0;
        var sh = 0.0;
        if (p.film == 1u) {
            sc = f32(film[b * 2u * p.c + ch]);
            sh = f32(film[b * 2u * p.c + p.c + ch]);
        }
        let a = rstd * f32(gamma[ch]);
        aff[2u * (b * p.c + ch)] = a * sc;
        aff[2u * (b * p.c + ch) + 1u] = (f32(beta[ch]) - mean * a) * sc + sh;
    }
}
"#;

pub const APPLY: &str = r#"
struct P { n: u32, hw: u32, silu: u32, _a: u32 }
@group(0) @binding(0) var<uniform> p: P;
@group(0) @binding(1) var<storage, read> x: array<T>;
@group(0) @binding(2) var<storage, read> aff: array<f32>;
@group(0) @binding(3) var<storage, read_write> dst: array<T>;
@compute @workgroup_size(256)
fn main(@builtin(workgroup_id) wg: vec3<u32>, @builtin(num_workgroups) nwg: vec3<u32>, @builtin(local_invocation_index) li: u32) {
    let i = gid(wg, nwg, li);
    if (i >= p.n) { return; }
    let bc = i / p.hw;
    var v = f32(x[i]) * aff[2u * bc] + aff[2u * bc + 1u];
    if (p.silu == 1u) { v = v / (1.0 + exp(-v)); }
    dst[i] = T(v);
}
"#;

pub const LINEAR: &str = r#"
struct P { n: u32, cin: u32, cout: u32, in_silu: u32, add: u32, out_silu: u32, _a: u32, _b: u32 }
@group(0) @binding(0) var<uniform> p: P;
@group(0) @binding(1) var<storage, read> x: array<T>;
@group(0) @binding(2) var<storage, read> wt: array<T>;
@group(0) @binding(3) var<storage, read> bias: array<T>;
@group(0) @binding(4) var<storage, read> addb: array<T>;
@group(0) @binding(5) var<storage, read_write> dst: array<T>;
@compute @workgroup_size(256)
fn main(@builtin(workgroup_id) wg: vec3<u32>, @builtin(num_workgroups) nwg: vec3<u32>, @builtin(local_invocation_index) li: u32) {
    let i = gid(wg, nwg, li);
    if (i >= p.n) { return; }
    let b = i / p.cout;
    let o = i - b * p.cout;
    var acc = f32(bias[o]);
    for (var k = 0u; k < p.cin; k++) {
        var v = f32(x[b * p.cin + k]);
        if (p.in_silu == 1u) { v = v / (1.0 + exp(-v)); }
        acc += f32(wt[o * p.cin + k]) * v;
    }
    if (p.add == 1u) { acc += f32(addb[i]); }
    if (p.out_silu == 1u) { acc = acc / (1.0 + exp(-acc)); }
    dst[i] = T(acc);
}
"#;

/// Adaptive average pool (PyTorch bin edges: floor(i·in/out) .. ceil((i+1)·in/out)).
pub const POOL: &str = r#"
struct P { n: u32, h: u32, w: u32, oh: u32, ow: u32, _a: u32, _b: u32, _c: u32 }
@group(0) @binding(0) var<uniform> p: P;
@group(0) @binding(1) var<storage, read> x: array<T>;
@group(0) @binding(2) var<storage, read_write> dst: array<T>;
@compute @workgroup_size(256)
fn main(@builtin(workgroup_id) wg: vec3<u32>, @builtin(num_workgroups) nwg: vec3<u32>, @builtin(local_invocation_index) li: u32) {
    let i = gid(wg, nwg, li);
    if (i >= p.n) { return; }
    let ohw = p.oh * p.ow;
    let bc = i / ohw;
    let r = i - bc * ohw;
    let oy = r / p.ow;
    let ox = r - oy * p.ow;
    let y0 = (oy * p.h) / p.oh;
    let y1 = ((oy + 1u) * p.h + p.oh - 1u) / p.oh;
    let x0 = (ox * p.w) / p.ow;
    let x1 = ((ox + 1u) * p.w + p.ow - 1u) / p.ow;
    var s = 0.0;
    for (var yy = y0; yy < y1; yy++) {
        for (var xx = x0; xx < x1; xx++) { s += f32(x[(bc * p.h + yy) * p.w + xx]); }
    }
    dst[i] = T(s / f32((y1 - y0) * (x1 - x0)));
}
"#;

/// Lanes per query for head dim `d`: smallest `l ≤ 4` with `d % l == 0` and `d / l ≤ 32`.
pub fn attn_lanes(d: usize) -> Option<usize> {
    (1..=4).find(|&l| d.is_multiple_of(l) && d / l <= 32 && d > 0)
}

/// Scaled dot-product attention. A workgroup serves 64 queries of one
/// (tile, head) with `L` threads per query, each owning `d/L ≤ 32` dims of q
/// and of the output accumulator (kept in registers). Keys/values stream
/// through workgroup memory in blocks of 8; partial dot products are summed
/// across lanes through workgroup memory; online softmax in f32.
/// Workgroup memory: (2·8·d + 8·64·L)·4 bytes ≤ 16 KiB.
pub fn attn_source(d: usize) -> String {
    let l = attn_lanes(d).unwrap_or(1);
    let dl = d / l;
    format!(
        r#"
struct P {{ c: u32, nq: u32, nk: u32, d: u32, scale: f32, _a: u32, _b: u32, _c: u32 }}
@group(0) @binding(0) var<uniform> p: P;
@group(0) @binding(1) var<storage, read> q: array<T>;
@group(0) @binding(2) var<storage, read> kv: array<T>;
@group(0) @binding(3) var<storage, read_write> dst: array<T>;
const D: u32 = {d}u;
const L: u32 = {l}u;
const DL: u32 = {dl}u;
const KB: u32 = 8u;
const NT: u32 = {nt}u;
var<workgroup> Ks: array<f32, {kvl}>;
var<workgroup> Vs: array<f32, {kvl}>;
var<workgroup> Ps: array<f32, {pl}>;

@compute @workgroup_size({nt})
fn main(@builtin(workgroup_id) wg: vec3<u32>, @builtin(local_invocation_index) li: u32) {{
    let b = wg.z;
    let h = wg.y;
    let qi = li / L;
    let lane = li - qi * L;
    let i = wg.x * 64u + qi;
    let qok = i < p.nq;
    let d0 = lane * DL;
    let qbase = (b * p.c + h * D) * p.nq;
    let kbase = (b * 2u * p.c + h * D) * p.nk;
    let vbase = (b * 2u * p.c + p.c + h * D) * p.nk;
    var qv: array<f32, DL>;
    var acc: array<f32, DL>;
    for (var j = 0u; j < DL; j++) {{
        acc[j] = 0.0;
        qv[j] = 0.0;
        if (qok) {{ qv[j] = f32(q[qbase + (d0 + j) * p.nq + i]) * p.scale; }}
    }}
    var mx = -3.0e38;
    var lsum = 0.0;
    for (var t0 = 0u; t0 < p.nk; t0 += KB) {{
        for (var e = li; e < KB * D; e += NT) {{
            let j = e / KB;
            let tt = e - j * KB;
            let t = t0 + tt;
            var kvv = 0.0;
            var vvv = 0.0;
            if (t < p.nk) {{
                kvv = f32(kv[kbase + j * p.nk + t]);
                vvv = f32(kv[vbase + j * p.nk + t]);
            }}
            Ks[tt * D + j] = kvv;
            Vs[tt * D + j] = vvv;
        }}
        workgroupBarrier();
        for (var tt = 0u; tt < KB; tt++) {{
            var a = 0.0;
            for (var j = 0u; j < DL; j++) {{ a += qv[j] * Ks[tt * D + d0 + j]; }}
            Ps[tt * NT + li] = a;
        }}
        workgroupBarrier();
        let nt = min(KB, p.nk - t0);
        var s: array<f32, KB>;
        var bm = mx;
        for (var tt = 0u; tt < KB; tt++) {{
            var a = 0.0;
            for (var r = 0u; r < L; r++) {{ a += Ps[tt * NT + qi * L + r]; }}
            if (tt >= nt) {{ a = -3.0e38; }}
            s[tt] = a;
            bm = max(bm, a);
        }}
        let corr = exp(mx - bm);
        lsum = lsum * corr;
        for (var j = 0u; j < DL; j++) {{ acc[j] = acc[j] * corr; }}
        for (var tt = 0u; tt < KB; tt++) {{
            let pr = select(0.0, exp(s[tt] - bm), tt < nt);
            lsum += pr;
            for (var j = 0u; j < DL; j++) {{ acc[j] += pr * Vs[tt * D + d0 + j]; }}
        }}
        mx = bm;
        workgroupBarrier();
    }}
    if (qok) {{
        for (var j = 0u; j < DL; j++) {{ dst[qbase + (d0 + j) * p.nq + i] = T(acc[j] / lsum); }}
    }}
}}
"#,
        nt = 64 * l,
        kvl = 8 * d,
        pl = 8 * 64 * l,
    )
}

pub const CONCAT: &str = r#"
struct P { n: u32, ca: u32, cb: u32, hw: u32 }
@group(0) @binding(0) var<uniform> p: P;
@group(0) @binding(1) var<storage, read> a: array<T>;
@group(0) @binding(2) var<storage, read> b: array<T>;
@group(0) @binding(3) var<storage, read_write> dst: array<T>;
@compute @workgroup_size(256)
fn main(@builtin(workgroup_id) wg: vec3<u32>, @builtin(num_workgroups) nwg: vec3<u32>, @builtin(local_invocation_index) li: u32) {
    let i = gid(wg, nwg, li);
    if (i >= p.n) { return; }
    let per = (p.ca + p.cb) * p.hw;
    let t = i / per;
    let r = i - t * per;
    let c = r / p.hw;
    let px = r - c * p.hw;
    if (c < p.ca) {
        dst[i] = a[(t * p.ca + c) * p.hw + px];
    } else {
        dst[i] = b[(t * p.cb + (c - p.ca)) * p.hw + px];
    }
}
"#;

/// 13 logits → sigmoid occ[4], unit dir pairs[8] (eps 1e-6), sigmoid via; f32 out.
pub const HEAD_POST: &str = r#"
struct P { n: u32, hw: u32, _a: u32, _b: u32 }
@group(0) @binding(0) var<uniform> p: P;
@group(0) @binding(1) var<storage, read> x: array<T>;
@group(0) @binding(2) var<storage, read_write> dst: array<f32>;
@compute @workgroup_size(256)
fn main(@builtin(workgroup_id) wg: vec3<u32>, @builtin(num_workgroups) nwg: vec3<u32>, @builtin(local_invocation_index) li: u32) {
    let i = gid(wg, nwg, li);
    if (i >= p.n) { return; }
    let t = i / p.hw;
    let px = i - t * p.hw;
    let base = t * 13u * p.hw + px;
    for (var l = 0u; l < 4u; l++) {
        let o = f32(x[base + l * p.hw]);
        dst[base + l * p.hw] = 1.0 / (1.0 + exp(-o));
        let cx = f32(x[base + (4u + 2u * l) * p.hw]);
        let sx = f32(x[base + (5u + 2u * l) * p.hw]);
        let nrm = max(sqrt(cx * cx + sx * sx), 1e-6);
        dst[base + (4u + 2u * l) * p.hw] = cx / nrm;
        dst[base + (5u + 2u * l) * p.hw] = sx / nrm;
    }
    let v = f32(x[base + 12u * p.hw]);
    dst[base + 12u * p.hw] = 1.0 / (1.0 + exp(-v));
}
"#;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Kernel {
    LoadU8,
    LoadF32,
    /// 64×64 tile, K slice 16
    Conv,
    /// 128×128 tile, K slice 8
    ConvBig,
    /// 32×128 tile (Cout ≤ 32)
    ConvNarrow,
    /// 16×256 tile (Cout ≤ 16, e.g. the head)
    ConvThin,
    Norm,
    Apply,
    Linear,
    Pool,
    /// head dim
    Attn(u32),
    Concat,
    HeadPost,
}

impl Kernel {
    pub fn source(self, f16: bool) -> String {
        let prelude = if f16 { PRELUDE_F16 } else { PRELUDE_F32 };
        let body = match self {
            Kernel::LoadU8 => LOAD_U8,
            Kernel::LoadF32 => LOAD_F32,
            Kernel::Conv => return format!("{prelude}{GID}{}", conv_source(1, 1, 16, 16, 16, f16)),
            Kernel::ConvBig => {
                return format!("{prelude}{GID}{}", conv_source(2, 2, 16, 16, 8, f16));
            }
            Kernel::ConvNarrow => {
                return format!("{prelude}{GID}{}", conv_source(1, 1, 8, 32, 16, f16));
            }
            Kernel::ConvThin => {
                return format!("{prelude}{GID}{}", conv_source(1, 1, 4, 64, 16, f16));
            }
            Kernel::Attn(d) => return format!("{prelude}{GID}{}", attn_source(d as usize)),
            Kernel::Norm => NORM,
            Kernel::Apply => APPLY,
            Kernel::Linear => LINEAR,
            Kernel::Pool => POOL,
            Kernel::Concat => CONCAT,
            Kernel::HeadPost => HEAD_POST,
        };
        format!("{prelude}{GID}{body}")
    }
}
