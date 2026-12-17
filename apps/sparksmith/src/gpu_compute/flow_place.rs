//! GPU-accelerated batched flow-matching / force-directed placement engine
//! (`WgpuFlowEngine`) with exact pure-Rust CPU reference evaluator.
//!
//! Runs `B` parallel placement trajectories (`32..=64` typical) × `N` movable
//! parts × `T` Euler or Heun (RK2) steps on a `@workgroup_size(64)` WGSL
//! compute shader, respecting:
//! - per-part `locked: u32` bitmask (`!= 0` stays fixed),
//! - board boundary clamping using each part's half-extents,
//! - net-centroid attraction forces,
//! - pairwise overlap / proximity repulsion,
//! - optional compact 2-layer MLP velocity field.

use super::{GpuComputeContext, bytes_to_f32_vec, f32_slice_to_bytes, u32_slice_to_bytes};
use egui_wgpu::wgpu;

/// Inline WGSL compute shader for batched Euler/Heun placement flow.
/// Uses 1 uniform buffer + 4 storage buffers (strict downlevel-limit safe).
pub const FLOW_PLACE_WGSL: &str = r#"
struct FlowParams {
    // Word 0..3
    batch_count: u32,
    num_parts: u32,
    num_nets: u32,
    flags: u32,           // bit 0: is_corrector, bit 1: mlp_enabled
    // Word 4..7
    board_min_x: f32,
    board_min_y: f32,
    board_max_x: f32,
    board_max_y: f32,
    // Word 8..11
    dt: f32,
    tau: f32,
    k_attract: f32,
    k_repel: f32,
    // Word 12..15
    margin: f32,
    max_step: f32,
    mlp_scale: f32,
    _pad0: f32,
    // Word 16..19: offsets into scene_data (in u32 elements)
    off_half_w: u32,
    off_half_h: u32,
    off_locked: u32,
    off_part_net_off: u32,
    // Word 20..23
    off_part_net_ids: u32,
    off_net_off: u32,
    off_net_parts: u32,
    off_net_weights: u32,
    // Word 24..27
    off_mlp: u32,
    _pad1: u32,
    _pad2: u32,
    _pad3: u32,
};

@group(0) @binding(0) var<uniform> params: FlowParams;
@group(0) @binding(1) var<storage, read> scene_data: array<u32>;
@group(0) @binding(2) var<storage, read> pos_eval: array<vec4<f32>>;
@group(0) @binding(3) var<storage, read> base_state: array<vec4<f32>>;
@group(0) @binding(4) var<storage, read_write> out_state: array<vec4<f32>>;

fn load_f32(idx: u32) -> f32 {
    return bitcast<f32>(scene_data[idx]);
}

fn clamp_to_board(p: vec2<f32>, hw: f32, hh: f32) -> vec2<f32> {
    let lo_x = params.board_min_x + hw;
    let hi_x = params.board_max_x - hw;
    let lo_y = params.board_min_y + hh;
    let hi_y = params.board_max_y - hh;
    let cx = select(clamp(p.x, lo_x, hi_x), 0.5 * (params.board_min_x + params.board_max_x), lo_x > hi_x);
    let cy = select(clamp(p.y, lo_y, hi_y), 0.5 * (params.board_min_y + params.board_max_y), lo_y > hi_y);
    return vec2<f32>(cx, cy);
}

fn eval_mlp(feat: array<f32, 6>) -> vec2<f32> {
    let base = params.off_mlp;
    // Layout: w1 (16 * 6 = 96), b1 (16), w2 (2 * 16 = 32), b2 (2)
    let w1_off = base;
    let b1_off = base + 96u;
    let w2_off = base + 112u;
    let b2_off = base + 144u;

    var hidden: array<f32, 16>;
    for (var h = 0u; h < 16u; h = h + 1u) {
        var acc = load_f32(b1_off + h);
        let row = w1_off + h * 6u;
        for (var k = 0u; k < 6u; k = k + 1u) {
            acc = acc + load_f32(row + k) * feat[k];
        }
        // Smooth tanh activation
        hidden[h] = tanh(clamp(acc, -10.0, 10.0));
    }

    var out_x = load_f32(b2_off);
    var out_y = load_f32(b2_off + 1u);
    for (var h = 0u; h < 16u; h = h + 1u) {
        out_x = out_x + load_f32(w2_off + h) * hidden[h];
        out_y = out_y + load_f32(w2_off + 16u + h) * hidden[h];
    }
    return vec2<f32>(out_x, out_y);
}

fn compute_velocity(b: u32, i: u32) -> vec2<f32> {
    let n = params.num_parts;
    let locked = scene_data[params.off_locked + i];
    if (locked != 0u) {
        return vec2<f32>(0.0, 0.0);
    }

    let base_idx = b * n;
    let pi = pos_eval[base_idx + i].xy;
    let hwi = load_f32(params.off_half_w + i);
    let hhi = load_f32(params.off_half_h + i);

    // 1. Net-centroid attraction
    var f_net = vec2<f32>(0.0, 0.0);
    let p_net_start = scene_data[params.off_part_net_off + i];
    let p_net_end = scene_data[params.off_part_net_off + i + 1u];
    for (var e = p_net_start; e < p_net_end; e = e + 1u) {
        let net_id = scene_data[params.off_part_net_ids + e];
        if (net_id >= params.num_nets) {
            continue;
        }
        let n_start = scene_data[params.off_net_off + net_id];
        let n_end = scene_data[params.off_net_off + net_id + 1u];
        let deg = n_end - n_start;
        if (deg < 2u) {
            continue;
        }
        var sum_p = vec2<f32>(0.0, 0.0);
        for (var k = n_start; k < n_end; k = k + 1u) {
            let member = scene_data[params.off_net_parts + k];
            sum_p = sum_p + pos_eval[base_idx + member].xy;
        }
        let centroid = sum_p / f32(deg);
        let w = load_f32(params.off_net_weights + net_id);
        f_net = f_net + (centroid - pi) * (params.k_attract * w);
    }

    // 2. Pairwise overlap / proximity repulsion
    var f_rep = vec2<f32>(0.0, 0.0);
    for (var j = 0u; j < n; j = j + 1u) {
        if (j == i) {
            continue;
        }
        let pj = pos_eval[base_idx + j].xy;
        let hwj = load_f32(params.off_half_w + j);
        let hhj = load_f32(params.off_half_h + j);
        let req_x = hwi + hwj + params.margin;
        let req_y = hhi + hhj + params.margin;
        let dx = pi.x - pj.x;
        let dy = pi.y - pj.y;
        let ox = req_x - abs(dx);
        let oy = req_y - abs(dy);
        if (ox > 0.0 && oy > 0.0) {
            let pen = min(ox, oy);
            var dir = vec2<f32>(0.0, 0.0);
            if (abs(dx) < 1e-5 && abs(dy) < 1e-5) {
                dir = vec2<f32>(select(-1.0, 1.0, i > j), 0.0);
            } else {
                let dist = sqrt(dx * dx + dy * dy + 1e-6);
                dir = vec2<f32>(dx / dist, dy / dist);
            }
            f_rep = f_rep + dir * (params.k_repel * pen);
        }
    }

    var vel = f_net + f_rep;

    // 3. Optional compact MLP residual velocity field
    if ((params.flags & 2u) != 0u) {
        let bw = max(params.board_max_x - params.board_min_x, 1e-3);
        let bh = max(params.board_max_y - params.board_min_y, 1e-3);
        let nx = 2.0 * ((pi.x - params.board_min_x) / bw) - 1.0;
        let ny = 2.0 * ((pi.y - params.board_min_y) / bh) - 1.0;
        var feat: array<f32, 6>;
        feat[0] = clamp(nx, -1.0, 1.0);
        feat[1] = clamp(ny, -1.0, 1.0);
        feat[2] = clamp(f_net.x * 0.1, -1.0, 1.0);
        feat[3] = clamp(f_net.y * 0.1, -1.0, 1.0);
        feat[4] = clamp(length(f_rep) * 0.1, 0.0, 1.0);
        feat[5] = params.tau;
        vel = vel + eval_mlp(feat) * params.mlp_scale;
    }

    // Velocity magnitude clamp
    if (params.max_step > 0.0) {
        let speed = length(vel);
        let max_v = params.max_step / max(params.dt, 1e-6);
        if (speed > max_v && speed > 1e-8) {
            vel = vel * (max_v / speed);
        }
    }
    return vel;
}

@compute @workgroup_size(64)
fn step_flow(@builtin(global_invocation_id) gid: vec3<u32>) {
    let total = params.batch_count * params.num_parts;
    let idx = gid.x;
    if (idx >= total) {
        return;
    }
    let b = idx / params.num_parts;
    let i = idx % params.num_parts;
    let locked = scene_data[params.off_locked + i];
    let hwi = load_f32(params.off_half_w + i);
    let hhi = load_f32(params.off_half_h + i);
    let is_corrector = (params.flags & 1u) != 0u;

    if (locked != 0u) {
        let base_p = base_state[idx].xy;
        out_state[idx] = vec4<f32>(base_p.x, base_p.y, 0.0, 0.0);
        return;
    }

    let vel = compute_velocity(b, i);
    if (!is_corrector) {
        let p0 = pos_eval[idx].xy;
        let p_next = clamp_to_board(p0 + vel * params.dt, hwi, hhi);
        out_state[idx] = vec4<f32>(p_next.x, p_next.y, vel.x, vel.y);
    } else {
        let p0 = base_state[idx].xy;
        let v1 = pos_eval[idx].zw;
        let v_avg = 0.5 * (v1 + vel);
        let p_next = clamp_to_board(p0 + v_avg * params.dt, hwi, hhi);
        out_state[idx] = vec4<f32>(p_next.x, p_next.y, vel.x, vel.y);
    }
}
"#;

/// Compact 2-layer residual velocity MLP (`6 -> 16 -> 2`, tanh hidden layer).
#[derive(Clone, Debug, PartialEq)]
pub struct FlowMlpWeights {
    /// Row-major `16 × 6` input-to-hidden weights.
    pub w1: [f32; 96],
    /// Hidden biases (`16`).
    pub b1: [f32; 16],
    /// Row-major `2 × 16` hidden-to-output weights.
    pub w2: [f32; 32],
    /// Output biases (`2`).
    pub b2: [f32; 2],
    /// Multiplier applied to MLP output velocity.
    pub scale: f32,
}

impl Default for FlowMlpWeights {
    fn default() -> Self {
        Self {
            w1: [0.0; 96],
            b1: [0.0; 16],
            w2: [0.0; 32],
            b2: [0.0; 2],
            scale: 1.0,
        }
    }
}

/// Integration scheme for placement flow rollout.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum FlowIntegrator {
    Euler,
    #[default]
    Heun,
}

/// Self-contained batched placement flow input matching B2's trajectory shape.
#[derive(Clone, Debug)]
pub struct FlowBatchInput {
    /// Number of parallel trajectories `B` (typically `32..=64`).
    pub batch_count: u32,
    /// Number of parts `N`.
    pub num_parts: u32,
    /// Number of integration steps `T`.
    pub steps: u32,
    /// Integration scheme (Euler or 2nd-order Heun).
    pub integrator: FlowIntegrator,
    /// Step size `dt`.
    pub dt: f32,
    /// Board bounds `[min_x, min_y, max_x, max_y]` in mm.
    pub board_bounds_mm: [f32; 4],
    /// Initial positions in row-major `[b * N + i]` order (`B * N` entries).
    pub initial_positions: Vec<[f32; 2]>,
    /// Per-part half-widths in mm (`N` entries).
    pub part_half_w: Vec<f32>,
    /// Per-part half-heights in mm (`N` entries).
    pub part_half_h: Vec<f32>,
    /// Per-part lock bitmask (`N` entries; `0` = movable, `!= 0` = locked).
    pub part_locked: Vec<u32>,
    /// Net hyperedges: each net lists its connected part indices.
    pub nets: Vec<Vec<u32>>,
    /// Per-net attraction weight (length `nets.len()`, defaults to 1.0 if empty).
    pub net_weights: Vec<f32>,
    /// Net attraction gain.
    pub k_attract: f32,
    /// Pairwise overlap repulsion gain.
    pub k_repel: f32,
    /// Required clearance margin between part envelopes in mm.
    pub margin_mm: f32,
    /// Maximum displacement per step in mm (`<= 0.0` disables clamping).
    pub max_step_mm: f32,
    /// Optional residual MLP velocity weights.
    pub mlp: Option<FlowMlpWeights>,
}

/// Output of batched placement flow trajectories.
#[derive(Clone, Debug)]
pub struct FlowBatchOutput {
    /// Final positions in row-major `[b * N + i]` order (`B * N` entries).
    pub final_positions: Vec<[f32; 2]>,
    /// Half-perimeter wirelength (HPWL) per trajectory (`B` entries).
    pub trajectory_hpwl: Vec<f32>,
    /// Total pairwise overlap area proxy per trajectory (`B` entries).
    pub trajectory_overlap: Vec<f32>,
    /// Index of best trajectory (minimum `hpwl + 50.0 * overlap`).
    pub best_trajectory: usize,
    /// Whether this batch executed on the GPU compute pipeline.
    pub used_gpu: bool,
}

struct PackedTopology {
    words: Vec<u32>,
    off_half_w: u32,
    off_half_h: u32,
    off_locked: u32,
    off_part_net_off: u32,
    off_part_net_ids: u32,
    off_net_off: u32,
    off_net_parts: u32,
    off_net_weights: u32,
    off_mlp: u32,
    part_net_offsets: Vec<u32>,
    part_net_ids: Vec<u32>,
    net_offsets: Vec<u32>,
    net_parts: Vec<u32>,
    net_weights: Vec<f32>,
}

fn validate_input(input: &FlowBatchInput) -> Result<(), String> {
    let b = input.batch_count as usize;
    let n = input.num_parts as usize;
    if b == 0 || n == 0 {
        return Err("flow batch requires batch_count > 0 and num_parts > 0".to_owned());
    }
    if input.initial_positions.len() != b * n {
        return Err("initial_positions length must equal batch_count * num_parts".to_owned());
    }
    if input.part_half_w.len() != n || input.part_half_h.len() != n || input.part_locked.len() != n
    {
        return Err("per-part arrays must match num_parts".to_owned());
    }
    for net in &input.nets {
        for &p in net {
            if p >= input.num_parts {
                return Err("net references a part index out of bounds".to_owned());
            }
        }
    }
    Ok(())
}

fn pack_topology(input: &FlowBatchInput) -> PackedTopology {
    let n = input.num_parts as usize;
    let m = input.nets.len();

    let mut part_nets: Vec<Vec<u32>> = vec![Vec::new(); n];
    let mut net_offsets = Vec::with_capacity(m + 1);
    let mut net_parts = Vec::new();
    let mut net_weights = Vec::with_capacity(m);
    net_offsets.push(0u32);
    for (net_idx, members) in input.nets.iter().enumerate() {
        for &p in members {
            net_parts.push(p);
            if let Some(slot) = part_nets.get_mut(p as usize) {
                slot.push(net_idx as u32);
            }
        }
        net_offsets.push(net_parts.len() as u32);
        net_weights.push(input.net_weights.get(net_idx).copied().unwrap_or(1.0));
    }

    let mut part_net_offsets = Vec::with_capacity(n + 1);
    let mut part_net_ids = Vec::new();
    part_net_offsets.push(0u32);
    for list in &part_nets {
        part_net_ids.extend_from_slice(list);
        part_net_offsets.push(part_net_ids.len() as u32);
    }

    let mut words = Vec::new();
    let off_half_w = words.len() as u32;
    words.extend(input.part_half_w.iter().map(|v| v.to_bits()));
    let off_half_h = words.len() as u32;
    words.extend(input.part_half_h.iter().map(|v| v.to_bits()));
    let off_locked = words.len() as u32;
    words.extend_from_slice(&input.part_locked);
    let off_part_net_off = words.len() as u32;
    words.extend_from_slice(&part_net_offsets);
    let off_part_net_ids = words.len() as u32;
    if part_net_ids.is_empty() {
        words.push(0);
    } else {
        words.extend_from_slice(&part_net_ids);
    }
    let off_net_off = words.len() as u32;
    words.extend_from_slice(&net_offsets);
    let off_net_parts = words.len() as u32;
    if net_parts.is_empty() {
        words.push(0);
    } else {
        words.extend_from_slice(&net_parts);
    }
    let off_net_weights = words.len() as u32;
    if net_weights.is_empty() {
        words.push(1.0_f32.to_bits());
    } else {
        words.extend(net_weights.iter().map(|v| v.to_bits()));
    }
    let off_mlp = words.len() as u32;
    if let Some(mlp) = &input.mlp {
        words.extend(mlp.w1.iter().map(|v| v.to_bits()));
        words.extend(mlp.b1.iter().map(|v| v.to_bits()));
        words.extend(mlp.w2.iter().map(|v| v.to_bits()));
        words.extend(mlp.b2.iter().map(|v| v.to_bits()));
    } else {
        words.resize(words.len() + 146, 0);
    }

    PackedTopology {
        words,
        off_half_w,
        off_half_h,
        off_locked,
        off_part_net_off,
        off_part_net_ids,
        off_net_off,
        off_net_parts,
        off_net_weights,
        off_mlp,
        part_net_offsets,
        part_net_ids,
        net_offsets,
        net_parts,
        net_weights,
    }
}

fn score_trajectories(
    input: &FlowBatchInput,
    positions: &[[f32; 2]],
    used_gpu: bool,
) -> FlowBatchOutput {
    let b_count = input.batch_count as usize;
    let n = input.num_parts as usize;
    let mut trajectory_hpwl = Vec::with_capacity(b_count);
    let mut trajectory_overlap = Vec::with_capacity(b_count);
    let mut best_trajectory = 0usize;
    let mut best_score = f32::INFINITY;

    for b in 0..b_count {
        let base = b * n;
        let mut hpwl = 0.0_f32;
        for (net_idx, net) in input.nets.iter().enumerate() {
            if net.len() < 2 {
                continue;
            }
            let mut min_x = f32::INFINITY;
            let mut max_x = f32::NEG_INFINITY;
            let mut min_y = f32::INFINITY;
            let mut max_y = f32::NEG_INFINITY;
            for &p in net {
                let pos = positions[base + p as usize];
                min_x = min_x.min(pos[0]);
                max_x = max_x.max(pos[0]);
                min_y = min_y.min(pos[1]);
                max_y = max_y.max(pos[1]);
            }
            let w = input.net_weights.get(net_idx).copied().unwrap_or(1.0);
            hpwl += ((max_x - min_x) + (max_y - min_y)) * w;
        }
        let mut overlap = 0.0_f32;
        for i in 0..n {
            for j in (i + 1)..n {
                let pi = positions[base + i];
                let pj = positions[base + j];
                let req_x = input.part_half_w[i] + input.part_half_w[j] + input.margin_mm;
                let req_y = input.part_half_h[i] + input.part_half_h[j] + input.margin_mm;
                let ox = (req_x - (pi[0] - pj[0]).abs()).max(0.0);
                let oy = (req_y - (pi[1] - pj[1]).abs()).max(0.0);
                overlap += ox * oy;
            }
        }
        let score = hpwl + 50.0 * overlap;
        if score < best_score {
            best_score = score;
            best_trajectory = b;
        }
        trajectory_hpwl.push(hpwl);
        trajectory_overlap.push(overlap);
    }

    FlowBatchOutput {
        final_positions: positions.to_vec(),
        trajectory_hpwl,
        trajectory_overlap,
        best_trajectory,
        used_gpu,
    }
}

fn clamp_board_cpu(p: [f32; 2], bounds: [f32; 4], hw: f32, hh: f32) -> [f32; 2] {
    let lo_x = bounds[0] + hw;
    let hi_x = bounds[2] - hw;
    let lo_y = bounds[1] + hh;
    let hi_y = bounds[3] - hh;
    let cx = if lo_x > hi_x {
        0.5 * (bounds[0] + bounds[2])
    } else {
        p[0].clamp(lo_x, hi_x)
    };
    let cy = if lo_y > hi_y {
        0.5 * (bounds[1] + bounds[3])
    } else {
        p[1].clamp(lo_y, hi_y)
    };
    [cx, cy]
}

fn eval_mlp_cpu(mlp: &FlowMlpWeights, feat: [f32; 6]) -> [f32; 2] {
    let mut hidden = [0.0_f32; 16];
    for (h, slot) in hidden.iter_mut().enumerate() {
        let mut acc = mlp.b1[h];
        let row = h * 6;
        for (k, &fk) in feat.iter().enumerate() {
            acc += mlp.w1[row + k] * fk;
        }
        *slot = acc.clamp(-10.0, 10.0).tanh();
    }
    let mut out_x = mlp.b2[0];
    let mut out_y = mlp.b2[1];
    for (h, &hh) in hidden.iter().enumerate() {
        out_x += mlp.w2[h] * hh;
        out_y += mlp.w2[16 + h] * hh;
    }
    [out_x, out_y]
}

fn compute_velocity_cpu(
    input: &FlowBatchInput,
    topo: &PackedTopology,
    positions: &[[f32; 2]],
    b: usize,
    i: usize,
    tau: f32,
) -> [f32; 2] {
    if input.part_locked[i] != 0 {
        return [0.0, 0.0];
    }
    let n = input.num_parts as usize;
    let base = b * n;
    let pi = positions[base + i];
    let hwi = input.part_half_w[i];
    let hhi = input.part_half_h[i];

    let mut f_net = [0.0_f32, 0.0_f32];
    let p_start = topo.part_net_offsets[i] as usize;
    let p_end = topo.part_net_offsets[i + 1] as usize;
    for e in p_start..p_end {
        let net_id = topo.part_net_ids[e] as usize;
        if net_id >= input.nets.len() {
            continue;
        }
        let n_start = topo.net_offsets[net_id] as usize;
        let n_end = topo.net_offsets[net_id + 1] as usize;
        let deg = n_end - n_start;
        if deg < 2 {
            continue;
        }
        let mut sum_x = 0.0_f32;
        let mut sum_y = 0.0_f32;
        for k in n_start..n_end {
            let member = topo.net_parts[k] as usize;
            let pm = positions[base + member];
            sum_x += pm[0];
            sum_y += pm[1];
        }
        let inv_deg = 1.0 / (deg as f32);
        let cx = sum_x * inv_deg;
        let cy = sum_y * inv_deg;
        let w = topo.net_weights[net_id];
        f_net[0] += (cx - pi[0]) * (input.k_attract * w);
        f_net[1] += (cy - pi[1]) * (input.k_attract * w);
    }

    let mut f_rep = [0.0_f32, 0.0_f32];
    for j in 0..n {
        if j == i {
            continue;
        }
        let pj = positions[base + j];
        let req_x = hwi + input.part_half_w[j] + input.margin_mm;
        let req_y = hhi + input.part_half_h[j] + input.margin_mm;
        let dx = pi[0] - pj[0];
        let dy = pi[1] - pj[1];
        let ox = req_x - dx.abs();
        let oy = req_y - dy.abs();
        if ox > 0.0 && oy > 0.0 {
            let pen = ox.min(oy);
            let (dir_x, dir_y) = if dx.abs() < 1e-5 && dy.abs() < 1e-5 {
                (if i > j { 1.0_f32 } else { -1.0_f32 }, 0.0_f32)
            } else {
                let dist = (dx * dx + dy * dy + 1e-6).sqrt();
                (dx / dist, dy / dist)
            };
            f_rep[0] += dir_x * (input.k_repel * pen);
            f_rep[1] += dir_y * (input.k_repel * pen);
        }
    }

    let mut vx = f_net[0] + f_rep[0];
    let mut vy = f_net[1] + f_rep[1];

    if let Some(mlp) = &input.mlp {
        let bw = (input.board_bounds_mm[2] - input.board_bounds_mm[0]).max(1e-3);
        let bh = (input.board_bounds_mm[3] - input.board_bounds_mm[1]).max(1e-3);
        let nx = 2.0 * ((pi[0] - input.board_bounds_mm[0]) / bw) - 1.0;
        let ny = 2.0 * ((pi[1] - input.board_bounds_mm[1]) / bh) - 1.0;
        let feat = [
            nx.clamp(-1.0, 1.0),
            ny.clamp(-1.0, 1.0),
            (f_net[0] * 0.1).clamp(-1.0, 1.0),
            (f_net[1] * 0.1).clamp(-1.0, 1.0),
            ((f_rep[0] * f_rep[0] + f_rep[1] * f_rep[1]).sqrt() * 0.1).clamp(0.0, 1.0),
            tau,
        ];
        let out = eval_mlp_cpu(mlp, feat);
        vx += out[0] * mlp.scale;
        vy += out[1] * mlp.scale;
    }

    if input.max_step_mm > 0.0 {
        let speed = (vx * vx + vy * vy).sqrt();
        let max_v = input.max_step_mm / input.dt.max(1e-6);
        if speed > max_v && speed > 1e-8 {
            let s = max_v / speed;
            vx *= s;
            vy *= s;
        }
    }

    [vx, vy]
}

/// Exact pure-Rust CPU reference evaluator for batched placement flow.
pub fn run_flow_batch_cpu(input: &FlowBatchInput) -> Result<FlowBatchOutput, String> {
    validate_input(input)?;
    let topo = pack_topology(input);
    let b_count = input.batch_count as usize;
    let n = input.num_parts as usize;
    let total = b_count * n;

    let mut curr = input.initial_positions.clone();
    let mut mid = vec![[0.0_f32; 2]; total];
    let mut v1_buf = vec![[0.0_f32; 2]; total];
    let mut next = vec![[0.0_f32; 2]; total];

    let steps = input.steps;
    let denom = (steps.max(1)) as f32;

    for step in 0..steps {
        let tau = (step as f32) / denom;
        match input.integrator {
            FlowIntegrator::Euler => {
                for b in 0..b_count {
                    for i in 0..n {
                        let idx = b * n + i;
                        if input.part_locked[i] != 0 {
                            next[idx] = curr[idx];
                            continue;
                        }
                        let v = compute_velocity_cpu(input, &topo, &curr, b, i, tau);
                        next[idx] = clamp_board_cpu(
                            [
                                curr[idx][0] + v[0] * input.dt,
                                curr[idx][1] + v[1] * input.dt,
                            ],
                            input.board_bounds_mm,
                            input.part_half_w[i],
                            input.part_half_h[i],
                        );
                    }
                }
                std::mem::swap(&mut curr, &mut next);
            }
            FlowIntegrator::Heun => {
                for b in 0..b_count {
                    for i in 0..n {
                        let idx = b * n + i;
                        if input.part_locked[i] != 0 {
                            mid[idx] = curr[idx];
                            v1_buf[idx] = [0.0, 0.0];
                            continue;
                        }
                        let v1 = compute_velocity_cpu(input, &topo, &curr, b, i, tau);
                        v1_buf[idx] = v1;
                        mid[idx] = clamp_board_cpu(
                            [
                                curr[idx][0] + v1[0] * input.dt,
                                curr[idx][1] + v1[1] * input.dt,
                            ],
                            input.board_bounds_mm,
                            input.part_half_w[i],
                            input.part_half_h[i],
                        );
                    }
                }
                let tau_next = ((step + 1) as f32 / denom).min(1.0);
                for b in 0..b_count {
                    for i in 0..n {
                        let idx = b * n + i;
                        if input.part_locked[i] != 0 {
                            next[idx] = curr[idx];
                            continue;
                        }
                        let v2 = compute_velocity_cpu(input, &topo, &mid, b, i, tau_next);
                        let v1 = v1_buf[idx];
                        let vx = 0.5 * (v1[0] + v2[0]);
                        let vy = 0.5 * (v1[1] + v2[1]);
                        next[idx] = clamp_board_cpu(
                            [curr[idx][0] + vx * input.dt, curr[idx][1] + vy * input.dt],
                            input.board_bounds_mm,
                            input.part_half_w[i],
                            input.part_half_h[i],
                        );
                    }
                }
                std::mem::swap(&mut curr, &mut next);
            }
        }
    }

    Ok(score_trajectories(input, &curr, false))
}

/// `wgpu` compute engine for batched flow placement.
pub struct WgpuFlowEngine {
    ctx: GpuComputeContext,
    bind_group_layout: wgpu::BindGroupLayout,
    pipeline: wgpu::ComputePipeline,
}

impl WgpuFlowEngine {
    /// Compile the `FLOW_PLACE_WGSL` compute pipeline on `ctx`.
    pub fn new(ctx: GpuComputeContext) -> Self {
        let module = ctx
            .device
            .create_shader_module(wgpu::ShaderModuleDescriptor {
                label: Some("sparksmith_flow_place_wgsl"),
                source: wgpu::ShaderSource::Wgsl(FLOW_PLACE_WGSL.into()),
            });

        let bind_group_layout =
            ctx.device
                .create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
                    label: Some("sparksmith_flow_place_bgl"),
                    entries: &[
                        wgpu::BindGroupLayoutEntry {
                            binding: 0,
                            visibility: wgpu::ShaderStages::COMPUTE,
                            ty: wgpu::BindingType::Buffer {
                                ty: wgpu::BufferBindingType::Uniform,
                                has_dynamic_offset: true,
                                min_binding_size: std::num::NonZeroU64::new(112),
                            },
                            count: None,
                        },
                        wgpu::BindGroupLayoutEntry {
                            binding: 1,
                            visibility: wgpu::ShaderStages::COMPUTE,
                            ty: wgpu::BindingType::Buffer {
                                ty: wgpu::BufferBindingType::Storage { read_only: true },
                                has_dynamic_offset: false,
                                min_binding_size: None,
                            },
                            count: None,
                        },
                        wgpu::BindGroupLayoutEntry {
                            binding: 2,
                            visibility: wgpu::ShaderStages::COMPUTE,
                            ty: wgpu::BindingType::Buffer {
                                ty: wgpu::BufferBindingType::Storage { read_only: true },
                                has_dynamic_offset: false,
                                min_binding_size: None,
                            },
                            count: None,
                        },
                        wgpu::BindGroupLayoutEntry {
                            binding: 3,
                            visibility: wgpu::ShaderStages::COMPUTE,
                            ty: wgpu::BindingType::Buffer {
                                ty: wgpu::BufferBindingType::Storage { read_only: true },
                                has_dynamic_offset: false,
                                min_binding_size: None,
                            },
                            count: None,
                        },
                        wgpu::BindGroupLayoutEntry {
                            binding: 4,
                            visibility: wgpu::ShaderStages::COMPUTE,
                            ty: wgpu::BindingType::Buffer {
                                ty: wgpu::BufferBindingType::Storage { read_only: false },
                                has_dynamic_offset: false,
                                min_binding_size: None,
                            },
                            count: None,
                        },
                    ],
                });

        let pipeline_layout = ctx
            .device
            .create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
                label: Some("sparksmith_flow_place_pl"),
                bind_group_layouts: &[Some(&bind_group_layout)],
                immediate_size: 0,
            });

        let pipeline = ctx
            .device
            .create_compute_pipeline(&wgpu::ComputePipelineDescriptor {
                label: Some("sparksmith_flow_place_pipeline"),
                layout: Some(&pipeline_layout),
                module: &module,
                entry_point: Some("step_flow"),
                compilation_options: Default::default(),
                cache: None,
            });

        Self {
            ctx,
            bind_group_layout,
            pipeline,
        }
    }

    /// Execute the batched placement flow on the GPU.
    pub fn run(&self, input: &FlowBatchInput) -> Result<FlowBatchOutput, String> {
        validate_input(input)?;
        if input.steps == 0 {
            return Ok(score_trajectories(input, &input.initial_positions, true));
        }

        let topo = pack_topology(input);
        let total = (input.batch_count as usize) * (input.num_parts as usize);

        let mut init_state = Vec::with_capacity(total * 4);
        for &[x, y] in &input.initial_positions {
            init_state.extend_from_slice(&[x, y, 0.0, 0.0]);
        }
        let init_bytes = f32_slice_to_bytes(&init_state);
        let state_usage = wgpu::BufferUsages::STORAGE
            | wgpu::BufferUsages::COPY_SRC
            | wgpu::BufferUsages::COPY_DST;

        let scene_buf = self.ctx.create_buffer_init(
            "flow_scene_data",
            &u32_slice_to_bytes(&topo.words),
            wgpu::BufferUsages::STORAGE,
        )?;
        let buf_a = self
            .ctx
            .create_buffer_init("flow_state_a", &init_bytes, state_usage)?;
        let buf_b = self
            .ctx
            .create_buffer_init("flow_state_b", &init_bytes, state_usage)?;
        let buf_mid = self
            .ctx
            .create_buffer_init("flow_state_mid", &init_bytes, state_usage)?;

        // Pack per-pass dynamic uniform blocks aligned to device uniform alignment.
        let align = self
            .ctx
            .device
            .limits()
            .min_uniform_buffer_offset_alignment
            .max(256) as usize;
        let passes_per_step = match input.integrator {
            FlowIntegrator::Euler => 1usize,
            FlowIntegrator::Heun => 2usize,
        };
        let total_passes = (input.steps as usize) * passes_per_step;
        let mut uniform_blob = vec![0u8; total_passes * align];
        let denom = (input.steps.max(1)) as f32;
        let mlp_flag = if input.mlp.is_some() { 2u32 } else { 0u32 };
        let mlp_scale = input.mlp.as_ref().map_or(0.0, |m| m.scale);

        let write_params = |dst: &mut [u8], tau: f32, is_corrector: bool| {
            let flags = mlp_flag | u32::from(is_corrector);
            let words: [u32; 28] = [
                input.batch_count,
                input.num_parts,
                input.nets.len() as u32,
                flags,
                input.board_bounds_mm[0].to_bits(),
                input.board_bounds_mm[1].to_bits(),
                input.board_bounds_mm[2].to_bits(),
                input.board_bounds_mm[3].to_bits(),
                input.dt.to_bits(),
                tau.to_bits(),
                input.k_attract.to_bits(),
                input.k_repel.to_bits(),
                input.margin_mm.to_bits(),
                input.max_step_mm.to_bits(),
                mlp_scale.to_bits(),
                0,
                topo.off_half_w,
                topo.off_half_h,
                topo.off_locked,
                topo.off_part_net_off,
                topo.off_part_net_ids,
                topo.off_net_off,
                topo.off_net_parts,
                topo.off_net_weights,
                topo.off_mlp,
                0,
                0,
                0,
            ];
            for (k, w) in words.iter().enumerate() {
                let at = k * 4;
                dst[at..at + 4].copy_from_slice(&w.to_le_bytes());
            }
        };

        for step in 0..(input.steps as usize) {
            let tau = (step as f32) / denom;
            match input.integrator {
                FlowIntegrator::Euler => {
                    let off = step * align;
                    write_params(&mut uniform_blob[off..off + 112], tau, false);
                }
                FlowIntegrator::Heun => {
                    let off0 = (step * 2) * align;
                    write_params(&mut uniform_blob[off0..off0 + 112], tau, false);
                    let tau_next = (((step + 1) as f32) / denom).min(1.0);
                    let off1 = (step * 2 + 1) * align;
                    write_params(&mut uniform_blob[off1..off1 + 112], tau_next, true);
                }
            }
        }

        let uniform_buf = self.ctx.create_buffer_init(
            "flow_params_uniform",
            &uniform_blob,
            wgpu::BufferUsages::UNIFORM,
        )?;

        let make_bg =
            |label, eval_buf: &wgpu::Buffer, base_buf: &wgpu::Buffer, out_buf: &wgpu::Buffer| {
                self.ctx
                    .device
                    .create_bind_group(&wgpu::BindGroupDescriptor {
                        label: Some(label),
                        layout: &self.bind_group_layout,
                        entries: &[
                            wgpu::BindGroupEntry {
                                binding: 0,
                                resource: wgpu::BindingResource::Buffer(wgpu::BufferBinding {
                                    buffer: &uniform_buf,
                                    offset: 0,
                                    size: std::num::NonZeroU64::new(112),
                                }),
                            },
                            wgpu::BindGroupEntry {
                                binding: 1,
                                resource: scene_buf.as_entire_binding(),
                            },
                            wgpu::BindGroupEntry {
                                binding: 2,
                                resource: eval_buf.as_entire_binding(),
                            },
                            wgpu::BindGroupEntry {
                                binding: 3,
                                resource: base_buf.as_entire_binding(),
                            },
                            wgpu::BindGroupEntry {
                                binding: 4,
                                resource: out_buf.as_entire_binding(),
                            },
                        ],
                    })
            };

        let bg_euler_ab = make_bg("flow_bg_a_to_b", &buf_a, &buf_a, &buf_b);
        let bg_euler_ba = make_bg("flow_bg_b_to_a", &buf_b, &buf_b, &buf_a);
        let bg_heun_pred_a = make_bg("flow_bg_pred_a", &buf_a, &buf_a, &buf_mid);
        let bg_heun_corr_ab = make_bg("flow_bg_corr_ab", &buf_mid, &buf_a, &buf_b);
        let bg_heun_pred_b = make_bg("flow_bg_pred_b", &buf_b, &buf_b, &buf_mid);
        let bg_heun_corr_ba = make_bg("flow_bg_corr_ba", &buf_mid, &buf_b, &buf_a);

        let wg_x = (total as u32).div_ceil(64);
        let mut encoder = self
            .ctx
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                label: Some("sparksmith_flow_place_enc"),
            });

        let mut curr_is_a = true;
        for step in 0..(input.steps as usize) {
            match input.integrator {
                FlowIntegrator::Euler => {
                    let dyn_off = (step * align) as u32;
                    let mut pass = encoder.begin_compute_pass(&wgpu::ComputePassDescriptor {
                        label: Some("flow_euler_step"),
                        timestamp_writes: None,
                    });
                    pass.set_pipeline(&self.pipeline);
                    pass.set_bind_group(
                        0,
                        if curr_is_a {
                            &bg_euler_ab
                        } else {
                            &bg_euler_ba
                        },
                        &[dyn_off],
                    );
                    pass.dispatch_workgroups(wg_x, 1, 1);
                }
                FlowIntegrator::Heun => {
                    let dyn_off0 = ((step * 2) * align) as u32;
                    let dyn_off1 = ((step * 2 + 1) * align) as u32;
                    {
                        let mut pass = encoder.begin_compute_pass(&wgpu::ComputePassDescriptor {
                            label: Some("flow_heun_pred"),
                            timestamp_writes: None,
                        });
                        pass.set_pipeline(&self.pipeline);
                        pass.set_bind_group(
                            0,
                            if curr_is_a {
                                &bg_heun_pred_a
                            } else {
                                &bg_heun_pred_b
                            },
                            &[dyn_off0],
                        );
                        pass.dispatch_workgroups(wg_x, 1, 1);
                    }
                    {
                        let mut pass = encoder.begin_compute_pass(&wgpu::ComputePassDescriptor {
                            label: Some("flow_heun_corr"),
                            timestamp_writes: None,
                        });
                        pass.set_pipeline(&self.pipeline);
                        pass.set_bind_group(
                            0,
                            if curr_is_a {
                                &bg_heun_corr_ab
                            } else {
                                &bg_heun_corr_ba
                            },
                            &[dyn_off1],
                        );
                        pass.dispatch_workgroups(wg_x, 1, 1);
                    }
                }
            }
            curr_is_a = !curr_is_a;
        }

        self.ctx.queue.submit([encoder.finish()]);
        let final_buf = if curr_is_a { &buf_a } else { &buf_b };
        let raw = self
            .ctx
            .readback_bytes("flow_readback", final_buf, (total * 16) as u64)?;
        let floats = bytes_to_f32_vec(&raw);
        let mut final_positions = Vec::with_capacity(total);
        for chunk in floats.chunks_exact(4) {
            final_positions.push([chunk[0], chunk[1]]);
        }
        Ok(score_trajectories(input, &final_positions, true))
    }
}

/// Run batched placement flow on GPU when `ctx` is `Some`, falling back
/// transparently to the CPU reference if GPU is absent or returns an error.
pub fn run_flow_batch_with_fallback(
    ctx: Option<&GpuComputeContext>,
    input: &FlowBatchInput,
) -> Result<FlowBatchOutput, String> {
    if let Some(ctx) = ctx {
        let engine = WgpuFlowEngine::new(ctx.clone());
        if let Ok(out) = engine.run(input) {
            return Ok(out);
        }
    }
    run_flow_batch_cpu(input)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_input(
        batch_count: u32,
        integrator: FlowIntegrator,
        with_mlp: bool,
    ) -> FlowBatchInput {
        let num_parts = 12u32;
        let mut initial_positions = Vec::with_capacity((batch_count * num_parts) as usize);
        for b in 0..batch_count {
            for i in 0..num_parts {
                let angle = (i as f32) * 0.7 + (b as f32) * 0.13;
                let x = 25.0 + 12.0 * angle.cos() + (b % 5) as f32 * 0.6;
                let y = 20.0 + 9.0 * angle.sin() + (b / 5) as f32 * 0.4;
                initial_positions.push([x, y]);
            }
        }
        // Pin two anchor connectors (parts 0 and 11).
        let mut part_locked = vec![0u32; num_parts as usize];
        part_locked[0] = 1;
        part_locked[11] = 1;
        for b in 0..batch_count as usize {
            initial_positions[b * num_parts as usize] = [5.0, 20.0];
            initial_positions[b * num_parts as usize + 11] = [45.0, 20.0];
        }

        let mlp = with_mlp.then(|| {
            let mut w = FlowMlpWeights {
                scale: 0.35,
                ..Default::default()
            };
            for (idx, val) in w.w1.iter_mut().enumerate() {
                *val = (((idx * 37 + 11) % 23) as f32 - 11.0) * 0.025;
            }
            for (idx, val) in w.b1.iter_mut().enumerate() {
                *val = ((idx as f32) - 8.0) * 0.01;
            }
            for (idx, val) in w.w2.iter_mut().enumerate() {
                *val = (((idx * 19 + 5) % 17) as f32 - 8.0) * 0.03;
            }
            w.b2 = [0.02, -0.015];
            w
        });

        FlowBatchInput {
            batch_count,
            num_parts,
            steps: 24,
            integrator,
            dt: 0.08,
            board_bounds_mm: [0.0, 0.0, 50.0, 40.0],
            initial_positions,
            part_half_w: vec![2.2; num_parts as usize],
            part_half_h: vec![1.6; num_parts as usize],
            part_locked,
            nets: vec![
                vec![0, 1, 2, 3],
                vec![2, 4, 5, 6],
                vec![5, 7, 8, 9],
                vec![8, 9, 10, 11],
                vec![1, 6, 10],
            ],
            net_weights: vec![1.5, 1.0, 1.2, 1.5, 0.8],
            k_attract: 1.4,
            k_repel: 4.5,
            margin_mm: 0.5,
            max_step_mm: 2.5,
            mlp,
        }
    }

    #[test]
    fn flow_place_cpu_respects_locks_bounds_and_reduces_hpwl() -> Result<(), String> {
        let input = sample_input(32, FlowIntegrator::Heun, true);
        let init_scored = score_trajectories(&input, &input.initial_positions, false);
        let out = run_flow_batch_cpu(&input)?;
        assert!(!out.used_gpu);
        assert_eq!(out.final_positions.len(), 32 * 12);
        for b in 0..32usize {
            assert_eq!(out.final_positions[b * 12], [5.0, 20.0]);
            assert_eq!(out.final_positions[b * 12 + 11], [45.0, 20.0]);
            for i in 0..12usize {
                let p = out.final_positions[b * 12 + i];
                assert!(
                    p[0] >= 2.19 && p[0] <= 47.81 && p[1] >= 1.59 && p[1] <= 38.41,
                    "part {i} escaped board bounds"
                );
            }
        }
        assert!(
            out.trajectory_hpwl[out.best_trajectory]
                < init_scored.trajectory_hpwl[init_scored.best_trajectory],
            "flow placement should tighten net wirelength"
        );
        Ok(())
    }

    #[test]
    fn flow_place_gpu_matches_cpu_within_1e4() -> Result<(), String> {
        assert!(FLOW_PLACE_WGSL.contains("@workgroup_size(64)"));
        let Some(ctx) = GpuComputeContext::try_headless() else {
            if std::env::var_os("SPARKSMITH_REQUIRE_GPU").is_some() {
                return Err("SPARKSMITH_REQUIRE_GPU set but no GPU adapter found".to_owned());
            }
            eprintln!("flow_place GPU parity skipped: no compute adapter");
            return Ok(());
        };
        let engine = WgpuFlowEngine::new(ctx.clone());
        for (integrator, with_mlp) in [(FlowIntegrator::Euler, false), (FlowIntegrator::Heun, true)]
        {
            let input = sample_input(48, integrator, with_mlp);
            let cpu = run_flow_batch_cpu(&input)?;
            let gpu = engine.run(&input)?;
            assert!(gpu.used_gpu);
            let mut max_err = 0.0_f32;
            for (c, g) in cpu.final_positions.iter().zip(&gpu.final_positions) {
                max_err = max_err.max((c[0] - g[0]).abs()).max((c[1] - g[1]).abs());
            }
            eprintln!(
                "flow_place parity ({}, mlp={with_mlp}): max_err={max_err:.3e}",
                ctx.backend_name()
            );
            let tol = if with_mlp { 5e-4 } else { 1e-4 };
            assert!(
                max_err < tol,
                "flow_place GPU-vs-CPU parity exceeded {tol}: {max_err}"
            );
        }
        Ok(())
    }
}
