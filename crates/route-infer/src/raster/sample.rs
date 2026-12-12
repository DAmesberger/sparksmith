//! One sample of the input contract (v2, or v1 with `Spec::contract = 1`).
use std::fmt;

use crate::board::model::{LayerMask, Pt, Shape, bbox_of};
use crate::board::semantics::{NO_PARTNER, NetRole, NetRules, PinClass, net_rules};
use half::f16;

use crate::raster::classify::{Category, categorize};
use crate::raster::draw::{Grid, PolyScratch};
use crate::raster::prepared::Prepared;
use crate::raster::rng::Rng;

/// How other nets' zones (pours) enter `obstacle` and context `copper`.
///
/// KiCad stores zone fills with clearance cut-outs around every other net,
/// so drawing them shows exactly where the removed target tracks ran (a
/// label leak). The default therefore leaves zones out; `Fill` is the
/// literal contract behaviour, `Outline` draws the zone boundary as drawn.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ZoneMode {
    None,
    Fill,
    Outline,
}

/// Where a sampled tile is centred.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TileCenter {
    /// A random point on the target's tracks (or a via): the contract default.
    Copper,
    /// A uniform point in the target's pad bounding box grown by 2 mm; the tile
    /// may hold little or no target copper.
    Ratsnest,
    /// A random pad of a fine-pitch footprint (SMD pitch ≤ 0.65 mm) that has a
    /// target pad, else the nearest one within 10 mm of a target pad; else `Copper`.
    FinePitch,
}

impl TileCenter {
    pub const ALL: [TileCenter; 3] = [
        TileCenter::Copper,
        TileCenter::Ratsnest,
        TileCenter::FinePitch,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            TileCenter::Copper => "copper",
            TileCenter::Ratsnest => "ratsnest",
            TileCenter::FinePitch => "fine_pitch",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|m| m.as_str() == s)
    }
}

/// Sample parameters (`spec` in the contract).
#[derive(Clone, Debug, PartialEq)]
pub struct Spec {
    pub pitch_mm: f64,
    pub tile_px: usize,
    pub context_px: usize,
    pub augment: bool,
    pub keep_other_copper: f64,
    pub target_net: Option<String>,
    pub zones: ZoneMode,
    /// Placement mode when `tile_center_mix` and `tile_origin_mm` are unset.
    pub tile_center: TileCenter,
    /// Weights for copper / ratsnest / fine_pitch, sampled per call; overrides `tile_center`.
    pub tile_center_mix: Option<[f64; 3]>,
    /// Explicit tile placement: board coordinates (model frame, mm) of the
    /// tile's top-left corner before rotation; scale jitter is off and no clamping.
    pub tile_origin_mm: Option<(f64, f64)>,
    /// Inference: `target_net` required and may have no copper; nothing is
    /// removed (every other net keeps its copper). Existing target copper,
    /// if any, still goes to the target arrays only.
    pub inference: bool,
    /// Contract version to render: 2 (default) or 1 (for contract-1 checkpoints).
    pub contract: u32,
    /// Contract 2: per sample, the probability of blanking each of pin
    /// classes, net roles and rules to unknown (three independent draws).
    pub drop_meta: f64,
}

impl Default for Spec {
    fn default() -> Self {
        Spec {
            pitch_mm: 0.1,
            tile_px: 256,
            context_px: 128,
            augment: true,
            keep_other_copper: 0.7,
            target_net: None,
            zones: ZoneMode::None,
            tile_center: TileCenter::Copper,
            tile_center_mix: None,
            tile_origin_mm: None,
            inference: false,
            contract: crate::raster::CONTRACT_VERSION,
            drop_meta: 0.0,
        }
    }
}

impl Spec {
    pub fn validate(&self) -> Result<(), RenderError> {
        let bad = |m: &str| Err(RenderError::BadSpec(m.to_owned()));
        if !(self.pitch_mm.is_finite() && self.pitch_mm >= 0.005 && self.pitch_mm <= 10.0) {
            return bad("pitch_mm must be in [0.005, 10]");
        }
        if !(8..=4096).contains(&self.tile_px) {
            return bad("tile_px must be in [8, 4096]");
        }
        if !(8..=2048).contains(&self.context_px) {
            return bad("context_px must be in [8, 2048]");
        }
        if !(self.keep_other_copper.is_finite() && (0.0..=1.0).contains(&self.keep_other_copper)) {
            return bad("keep_other_copper must be in [0, 1]");
        }
        if let Some(w) = self.tile_center_mix
            && (!w.iter().all(|x| x.is_finite() && *x >= 0.0) || w.iter().sum::<f64>() <= 0.0)
        {
            return bad("tile_center_mix weights must be finite, >= 0 and not all 0");
        }
        if let Some((x, y)) = self.tile_origin_mm
            && !(x.is_finite() && y.is_finite() && x.abs() <= 2000.0 && y.abs() <= 2000.0)
        {
            return bad("tile_origin_mm must be finite and within ±2000 mm");
        }
        if self.inference && self.target_net.is_none() {
            return bad("inference needs target_net");
        }
        if !crate::raster::CONTRACT_VERSIONS.contains(&self.contract) {
            return bad("contract must be 1 or 2");
        }
        if !(self.drop_meta.is_finite() && (0.0..=1.0).contains(&self.drop_meta)) {
            return bad("drop_meta must be in [0, 1]");
        }
        if self.contract == 1 && self.drop_meta > 0.0 {
            return bad("drop_meta needs contract 2");
        }
        Ok(())
    }
}

#[derive(Clone, Debug, PartialEq)]
pub enum RenderError {
    BadSpec(String),
    /// No net with track copper (callers skip such boards).
    NoRoutableNet,
    /// `target_net` names no net, or a net without copper.
    BadTargetNet(String),
}

impl fmt::Display for RenderError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            RenderError::BadSpec(m) => write!(f, "bad spec: {m}"),
            RenderError::NoRoutableNet => write!(f, "the board has no routable net with copper"),
            RenderError::BadTargetNet(n) => write!(
                f,
                "target_net {n:?} does not exist or has no tracks or vias"
            ),
        }
    }
}

impl std::error::Error for RenderError {}

/// Sample metadata.
#[derive(Clone, Debug, PartialEq)]
pub struct Meta {
    pub target_net: String,
    /// Board coordinates (mm, model frame) of the tile's top-left pixel corner.
    pub tile_origin_mm: (f64, f64),
    /// Board coordinates of the tile centre.
    pub tile_center_mm: (f64, f64),
    /// Counter-clockwise rotation as displayed, degrees (0/90/180/270).
    pub rotation: u32,
    pub mirrored: bool,
    pub scale: f64,
    /// Placement used: `copper`, `ratsnest`, `fine_pitch`, `origin` (explicit) or `board` (nothing to centre on).
    pub tile_center: &'static str,
    /// Contract version rendered.
    pub contract: u32,
    /// Target net role (as used for `cond`; `unknown` when roles were dropped).
    pub target_role: &'static str,
    /// Differential-pair partner of the target, if any (and roles not dropped).
    pub partner_net: Option<String>,
    /// `drop_meta` outcome: pin classes, net roles, rules blanked.
    pub dropped: [bool; 3],
}

/// One rendered sample; arrays are row-major `[channel][row][col]`.
pub struct Sample {
    pub tile_px: usize,
    pub context_px: usize,
    /// Channels in `input`: 37 (contract 2) or 16 (contract 1).
    pub input_channels: usize,
    /// `[input_channels, H, W]`, 0/255.
    pub input: Vec<u8>,
    /// `[7, C, C]`, 0/255.
    pub context: Vec<u8>,
    /// 33 (contract 2) or 12 (contract 1) features.
    pub cond: Vec<f32>,
    /// `[4, H, W]`, 0/1.
    pub target_occ: Vec<u8>,
    /// `[8, H, W]` IEEE half bits; channel `2l` = cos 2θ, `2l+1` = sin 2θ of slot `l`.
    pub target_dir: Vec<u16>,
    /// `[1, H, W]`, 0/1.
    pub target_via: Vec<u8>,
    pub meta: Meta,
}

/// Board mm → pixel: `px = k·B·p + t`, `B` an orthogonal integer matrix.
#[derive(Clone, Copy, Debug)]
struct Affine {
    b: [f64; 4],
    k: f64,
    t: (f64, f64),
}

impl Affine {
    fn new(
        quarter_turns: u32,
        mirror: bool,
        k: f64,
        center_mm: (f64, f64),
        center_px: (f64, f64),
    ) -> Self {
        // Mirror x, then rotate counter-clockwise as displayed (y down): (x, y) → (y, −x).
        let mut b = if mirror {
            [-1.0, 0.0, 0.0, 1.0]
        } else {
            [1.0, 0.0, 0.0, 1.0]
        };
        for _ in 0..quarter_turns % 4 {
            b = [b[2], b[3], -b[0], -b[1]];
        }
        let c = (
            k * (b[0] * center_mm.0 + b[1] * center_mm.1),
            k * (b[2] * center_mm.0 + b[3] * center_mm.1),
        );
        Affine {
            b,
            k,
            t: (center_px.0 - c.0, center_px.1 - c.1),
        }
    }

    #[inline]
    fn mm(&self, x: f64, y: f64) -> (f64, f64) {
        (
            self.k * (self.b[0] * x + self.b[1] * y) + self.t.0,
            self.k * (self.b[2] * x + self.b[3] * y) + self.t.1,
        )
    }

    #[inline]
    fn pt(&self, p: Pt) -> (f64, f64) {
        self.mm(f64::from(p.x) * 1e-6, f64::from(p.y) * 1e-6)
    }

    #[inline]
    fn len(&self, nm: i32) -> f64 {
        f64::from(nm) * 1e-6 * self.k
    }

    /// Pixel → board mm.
    fn inverse(&self, px: (f64, f64)) -> (f64, f64) {
        let (x, y) = ((px.0 - self.t.0) / self.k, (px.1 - self.t.1) / self.k);
        // B is orthogonal: B⁻¹ = Bᵀ.
        (self.b[0] * x + self.b[2] * y, self.b[1] * x + self.b[3] * y)
    }
}

/// Draws model shapes through an affine into index lists.
struct Painter {
    grid: Grid,
    aff: Affine,
    poly: PolyScratch,
    rings: Vec<Vec<(f64, f64)>>,
    cover: Vec<usize>,
    /// Culling box, nm (inclusive), `None` = draw everything.
    cull: Option<(Pt, Pt)>,
}

impl Painter {
    fn new(size: usize, aff: Affine, cull: Option<(Pt, Pt)>) -> Self {
        Painter {
            grid: Grid { w: size, h: size },
            aff,
            poly: PolyScratch::default(),
            rings: Vec::new(),
            cover: Vec::new(),
            cull,
        }
    }

    fn visible(&self, lo: Pt, hi: Pt) -> bool {
        match self.cull {
            None => true,
            Some((a, b)) => hi.x >= a.x && lo.x <= b.x && hi.y >= a.y && lo.y <= b.y,
        }
    }

    fn shape(&mut self, s: &Shape) -> &[usize] {
        self.cover.clear();
        let Some((lo, hi)) = s.bbox() else {
            return &self.cover;
        };
        if !self.visible(lo, hi) {
            return &self.cover;
        }
        let cover = &mut self.cover;
        let mut put = |i: usize| cover.push(i);
        let aff = self.aff;
        match s {
            Shape::Circle { c, r } => {
                let (x, y) = aff.pt(*c);
                self.grid.disc(x, y, aff.len(*r), &mut put);
            }
            Shape::Capsule { a, b, r } => {
                self.grid
                    .capsule(aff.pt(*a), aff.pt(*b), aff.len(*r), &mut put);
            }
            Shape::Polygon { rings } => return self.rings_fill(rings),
        }
        &self.cover
    }

    /// Even-odd fill of model rings.
    fn rings_fill(&mut self, rings: &[Vec<Pt>]) -> &[usize] {
        self.cover.clear();
        let Some((lo, hi)) = crate::board::model::bbox_of(rings.iter().flatten().copied()) else {
            return &self.cover;
        };
        if !self.visible(lo, hi) {
            return &self.cover;
        }
        let cover = &mut self.cover;
        let mut put = |i: usize| cover.push(i);
        let aff = self.aff;
        self.rings
            .resize_with(rings.len().max(self.rings.len()), Vec::new);
        for (dst, src) in self.rings.iter_mut().zip(rings) {
            dst.clear();
            dst.extend(src.iter().map(|&p| aff.pt(p)));
        }
        let n = self
            .grid
            .polygon(&self.rings[..rings.len()], &mut self.poly, &mut put);
        if n == 0 {
            // Smaller than a pixel: keep one pixel so it does not vanish.
            let (cx, cy) = aff.mm(
                (f64::from(lo.x) + f64::from(hi.x)) * 0.5e-6,
                (f64::from(lo.y) + f64::from(hi.y)) * 0.5e-6,
            );
            if let Some(i) = self.grid.index_of(cx, cy) {
                put(i);
            }
        }
        &self.cover
    }

    fn capsule(&mut self, a: Pt, b: Pt, r: i32) -> &[usize] {
        self.shape(&Shape::Capsule { a, b, r })
    }

    fn disc(&mut self, c: Pt, r: i32) -> &[usize] {
        self.shape(&Shape::Circle { c, r })
    }

    fn line(&mut self, a: Pt, b: Pt) -> &[usize] {
        self.cover.clear();
        let cover = &mut self.cover;
        self.grid
            .line(self.aff.pt(a), self.aff.pt(b), &mut |i| cover.push(i));
        &self.cover
    }
}

fn set(plane: &mut [u8], idx: &[usize], v: u8) {
    for &i in idx {
        if let Some(p) = plane.get_mut(i) {
            *p = v;
        }
    }
}

/// Mutable view of channel `c` of a `[n, hw]` buffer.
fn ch(buf: &mut [u8], c: usize, hw: usize) -> &mut [u8] {
    buf.get_mut(c * hw..(c + 1) * hw).unwrap_or_default()
}

/// Euclidean minimum spanning tree (Prim, O(n²)) over at most `cap` points.
fn mst(points: &[Pt]) -> Vec<(usize, usize)> {
    let n = points.len();
    if n < 2 {
        return Vec::new();
    }
    let d = |a: Pt, b: Pt| {
        let (dx, dy) = (
            f64::from(a.x) - f64::from(b.x),
            f64::from(a.y) - f64::from(b.y),
        );
        dx * dx + dy * dy
    };
    let mut in_tree = vec![false; n];
    let mut best = vec![f64::INFINITY; n];
    let mut parent = vec![0usize; n];
    let mut edges = Vec::with_capacity(n - 1);
    let mut cur = 0;
    in_tree[0] = true;
    for _ in 1..n {
        let mut next = usize::MAX;
        let mut next_d = f64::INFINITY;
        for j in 0..n {
            if in_tree[j] {
                continue;
            }
            let dj = d(points[cur], points[j]);
            if dj < best[j] {
                best[j] = dj;
                parent[j] = cur;
            }
            if best[j] < next_d {
                next_d = best[j];
                next = j;
            }
        }
        if next == usize::MAX {
            break;
        }
        in_tree[next] = true;
        edges.push((parent[next], next));
        cur = next;
    }
    edges
}

/// Most pads joined by the ratsnest.
const MAX_RATSNEST_PADS: usize = 4096;

/// A random point on the target's tracks (length-weighted), else a random via; nm.
fn center_copper(pb: &Prepared, target: u32, rng: &mut Rng) -> Option<(f64, f64)> {
    let b = &pb.board;
    let tracks = pb.net_tracks(target);
    if !tracks.is_empty() {
        let total: f64 = tracks
            .iter()
            .map(|&i| b.tracks[i as usize].length_mm())
            .sum();
        let mut x = rng.f64() * total;
        let mut pick = tracks[tracks.len() - 1];
        for &i in tracks {
            x -= b.tracks[i as usize].length_mm();
            if x < 0.0 {
                pick = i;
                break;
            }
        }
        let t = &b.tracks[pick as usize];
        let u = rng.f64();
        return Some((
            f64::from(t.a.x) + u * f64::from(t.b.x - t.a.x),
            f64::from(t.a.y) + u * f64::from(t.b.y - t.a.y),
        ));
    }
    let vias = pb.net_vias(target);
    if vias.is_empty() {
        return None;
    }
    let v = &b.vias[vias[rng.below(vias.len() as u64) as usize] as usize];
    Some((f64::from(v.at.x), f64::from(v.at.y)))
}

/// Uniform point in the target's pad bounding box grown by 2 mm; nm.
fn center_ratsnest(pb: &Prepared, target: u32, rng: &mut Rng) -> Option<(f64, f64)> {
    if target == 0 {
        return None;
    }
    let (lo, hi) = bbox_of(
        pb.net_pads(target)
            .iter()
            .map(|&i| pb.board.pads[i as usize].at),
    )?;
    let m = 2e6;
    let (x0, y0, x1, y1) = (
        f64::from(lo.x) - m,
        f64::from(lo.y) - m,
        f64::from(hi.x) + m,
        f64::from(hi.y) + m,
    );
    Some((x0 + rng.f64() * (x1 - x0), y0 + rng.f64() * (y1 - y0)))
}

/// A random pad of a fine-pitch footprint holding a target pad, else of the
/// fine-pitch footprint nearest to a target pad (≤ 10 mm); nm.
fn center_fine_pitch(pb: &Prepared, target: u32, rng: &mut Rng) -> Option<(f64, f64)> {
    let b = &pb.board;
    if target == 0 || pb.fine_footprints.is_empty() {
        return None;
    }
    let tpads = pb.net_pads(target);
    let mut cands: Vec<u32> = pb
        .fine_footprints
        .iter()
        .copied()
        .filter(|&f| {
            pb.footprint_pads(f)
                .iter()
                .any(|&p| b.pads[p as usize].net == target)
        })
        .collect();
    if cands.is_empty() {
        let d2 = |a: Pt, c: Pt| {
            let (dx, dy) = (
                f64::from(a.x) - f64::from(c.x),
                f64::from(a.y) - f64::from(c.y),
            );
            dx * dx + dy * dy
        };
        let near = pb
            .fine_footprints
            .iter()
            .filter_map(|&f| {
                let fp = pb.footprint_pads(f);
                let d = fp
                    .iter()
                    .flat_map(|&p| tpads.iter().map(move |&t| (p, t)))
                    .map(|(p, t)| d2(b.pads[p as usize].at, b.pads[t as usize].at))
                    .fold(f64::INFINITY, f64::min);
                (d <= 1e14).then_some((d, f))
            })
            .min_by(|a, c| a.0.total_cmp(&c.0));
        cands.extend(near.map(|(_, f)| f));
    }
    if cands.is_empty() {
        return None;
    }
    let f = cands[rng.below(cands.len() as u64) as usize];
    let pads = pb.footprint_pads(f);
    let p = &b.pads[pads.get(rng.below(pads.len() as u64) as usize).copied()? as usize];
    Some((f64::from(p.at.x), f64::from(p.at.y)))
}

/// `input` channel indices of one contract version.
struct Layout {
    channels: usize,
    /// Obstacle base channel by role group: ground, supply, signal (+ slot).
    obstacle: [usize; 3],
    target_pads: usize,
    keepout: usize,
    board: usize,
    ratsnest: usize,
    courtyard: usize,
    drill: usize,
    /// Contract 2 only.
    v2: Option<LayoutV2>,
}

struct LayoutV2 {
    plane: usize,
    partner_pads: usize,
    partner_copper: usize,
    /// power, drive, input, passive/unknown
    pins: usize,
}

const LAYOUT_V1: Layout = Layout {
    channels: 16,
    obstacle: [0, 0, 0],
    target_pads: 4,
    keepout: 8,
    board: 12,
    ratsnest: 13,
    courtyard: 14,
    drill: 15,
    v2: None,
};
const LAYOUT_V2: Layout = Layout {
    channels: 37,
    obstacle: [0, 4, 8],
    target_pads: 12,
    keepout: 16,
    board: 20,
    ratsnest: 21,
    courtyard: 22,
    drill: 23,
    v2: Some(LayoutV2 {
        plane: 24,
        partner_pads: 28,
        partner_copper: 29,
        pins: 33,
    }),
};

/// Obstacle group of a net role: 0 ground, 1 supply, 2 signal (everything else).
fn group(role: NetRole) -> usize {
    match role {
        NetRole::Ground => 0,
        NetRole::Supply => 1,
        _ => 2,
    }
}

/// `pins_*` channel offset of a pin class.
fn pin_group(c: PinClass) -> usize {
    match c {
        PinClass::PowerIn | PinClass::PowerOut | PinClass::Ground => 0,
        PinClass::Output | PinClass::Bidirectional => 1,
        PinClass::Input => 2,
        PinClass::Passive | PinClass::Unknown => 3,
    }
}

/// Render one sample.
pub fn render(pb: &Prepared, spec: &Spec, seed: u64) -> Result<Sample, RenderError> {
    spec.validate()?;
    let b = &pb.board;
    let mut rng = Rng::new(seed);

    // 1. Target net.
    let target = match &spec.target_net {
        Some(name) => {
            let net = (1..b.nets.len())
                .find(|&i| b.nets[i].name == *name)
                .ok_or_else(|| RenderError::BadTargetNet(name.clone()))?
                as u32;
            if !spec.inference && pb.net_tracks(net).is_empty() && pb.net_vias(net).is_empty() {
                return Err(RenderError::BadTargetNet(name.clone()));
            }
            net
        }
        None => {
            let total: f64 = pb.routable.iter().map(|&n| pb.track_len[n as usize]).sum();
            if pb.routable.is_empty() || total <= 0.0 {
                return Err(RenderError::NoRoutableNet);
            }
            let mut x = rng.f64() * total;
            let mut pick = pb.routable[pb.routable.len() - 1];
            for &n in &pb.routable {
                x -= pb.track_len[n as usize];
                if x < 0.0 {
                    pick = n;
                    break;
                }
            }
            pick
        }
    };

    // 2./3. Which other nets keep their copper.
    let keep: Vec<bool> = if spec.inference {
        vec![true; b.nets.len()]
    } else {
        (0..b.nets.len())
            .map(|n| n == 0 || rng.f64() < spec.keep_other_copper)
            .collect()
    };
    let kept = |net: u32| net != target && keep.get(net as usize).copied().unwrap_or(true);

    // 4. Tile placement.
    let mode = match spec.tile_center_mix {
        Some(w) => {
            let mut x = rng.f64() * w.iter().sum::<f64>();
            let mut pick = TileCenter::FinePitch;
            for (m, wi) in TileCenter::ALL.into_iter().zip(w) {
                x -= wi;
                if x < 0.0 {
                    pick = m;
                    break;
                }
            }
            pick
        }
        None => spec.tile_center,
    };
    let (center_nm, used): ((f64, f64), &'static str) = if spec.tile_origin_mm.is_some() {
        ((0.0, 0.0), "origin")
    } else {
        let tried = match mode {
            TileCenter::Copper => None,
            TileCenter::Ratsnest => center_ratsnest(pb, target, &mut rng).map(|c| (c, "ratsnest")),
            TileCenter::FinePitch => {
                center_fine_pitch(pb, target, &mut rng).map(|c| (c, "fine_pitch"))
            }
        };
        match tried
            .or_else(|| center_copper(pb, target, &mut rng).map(|c| (c, "copper")))
            .or_else(|| center_ratsnest(pb, target, &mut rng).map(|c| (c, "ratsnest")))
        {
            Some(c) => c,
            None => {
                let (lo, hi) = pb.extent;
                (
                    (
                        (f64::from(lo.x) + f64::from(hi.x)) / 2.0,
                        (f64::from(lo.y) + f64::from(hi.y)) / 2.0,
                    ),
                    "board",
                )
            }
        }
    };

    // 5. Augmentation.
    let (quarter, mirror, scale) = if spec.augment {
        (rng.below(4) as u32, rng.f64() < 0.5, 0.9 + 0.2 * rng.f64())
    } else {
        (0, false, 1.0)
    };
    // Explicit placement covers exactly the requested square: no scale jitter.
    let scale = if spec.tile_origin_mm.is_some() {
        1.0
    } else {
        scale
    };
    let tile = spec.tile_px;
    let px_per_mm = scale / spec.pitch_mm;
    let half_mm = tile as f64 / 2.0 / px_per_mm;
    let (lo, hi) = pb.extent;
    let clamp_axis = |c: f64, lo: i32, hi: i32| {
        let (lo, hi) = (f64::from(lo) * 1e-6, f64::from(hi) * 1e-6);
        if hi - lo >= 2.0 * half_mm {
            c.clamp(lo + half_mm, hi - half_mm)
        } else {
            (lo + hi) / 2.0
        }
    };
    let center = match spec.tile_origin_mm {
        Some((x, y)) => (x + half_mm, y + half_mm),
        None => (
            clamp_axis(center_nm.0 * 1e-6, lo.x, hi.x),
            clamp_axis(center_nm.1 * 1e-6, lo.y, hi.y),
        ),
    };
    let aff = Affine::new(
        quarter,
        mirror,
        px_per_mm,
        center,
        (tile as f64 / 2.0, tile as f64 / 2.0),
    );
    let reach = half_mm * 1.01 + 0.05;
    let cull = (
        Pt::new(
            ((center.0 - reach) * 1e6) as i32,
            ((center.1 - reach) * 1e6) as i32,
        ),
        Pt::new(
            ((center.0 + reach) * 1e6) as i32,
            ((center.1 + reach) * 1e6) as i32,
        ),
    );
    let out_slot = |l: u8| -> usize {
        if mirror {
            3 - usize::from(l & 3)
        } else {
            usize::from(l & 3)
        }
    };
    let slots = |m: LayerMask| (0..4u8).filter(move |l| m & (1 << l) != 0);

    // Contract layout and (contract 2) metadata dropout; drawn after every
    // contract-1 draw so contract 1 stays bit-identical.
    let v2 = spec.contract >= 2;
    let lay = if v2 { &LAYOUT_V2 } else { &LAYOUT_V1 };
    let dropped = if v2 && spec.drop_meta > 0.0 {
        [
            rng.f64() < spec.drop_meta,
            rng.f64() < spec.drop_meta,
            rng.f64() < spec.drop_meta,
        ]
    } else {
        [false; 3]
    };
    let [drop_pins, drop_roles, drop_rules] = dropped;
    let sem = &pb.sem;
    let role_of = |net: u32| -> NetRole {
        if drop_roles {
            NetRole::Unknown
        } else {
            let v = if drop_pins {
                &sem.role_no_pins
            } else {
                &sem.role
            };
            v.get(net as usize).copied().unwrap_or(NetRole::Other)
        }
    };
    let obs = |net: u32| -> usize {
        if v2 {
            lay.obstacle[group(role_of(net))]
        } else {
            lay.obstacle[2]
        }
    };
    let pad_class = |i: usize| -> PinClass {
        if drop_pins {
            PinClass::Unknown
        } else {
            sem.pad_class.get(i).copied().unwrap_or(PinClass::Unknown)
        }
    };
    let partner = if !v2 || drop_roles || target == 0 {
        NO_PARTNER
    } else {
        sem.partner
            .get(target as usize)
            .copied()
            .unwrap_or(NO_PARTNER)
    };
    let is_partner = |net: u32| partner != NO_PARTNER && net == partner;

    let hw = tile * tile;
    let mut input = vec![0u8; lay.channels * hw];
    let mut occ = vec![0u8; 4 * hw];
    let mut dir = vec![0u16; 8 * hw];
    let mut via_t = vec![0u8; hw];
    let mut p = Painter::new(tile, aff, Some(cull));

    // Board.
    if !b.outline.is_empty() {
        let idx = p.rings_fill(&b.outline);
        set(ch(&mut input, lay.board, hw), idx, 255);
    }
    // Pads and drills.
    for (pi, pad) in b.pads.iter().enumerate() {
        let is_target = pad.net == target && target != 0;
        let base = if is_target {
            lay.target_pads
        } else {
            obs(pad.net)
        };
        let partner_pad = is_partner(pad.net);
        let pin_ch = lay.v2.as_ref().map(|v| v.pins + pin_group(pad_class(pi)));
        for s in &pad.shapes {
            let idx = p.shape(s);
            if idx.is_empty() {
                continue;
            }
            for l in slots(pad.layers) {
                set(ch(&mut input, base + out_slot(l), hw), idx, 255);
            }
            if let Some(v) = &lay.v2 {
                if partner_pad {
                    set(ch(&mut input, v.partner_pads, hw), idx, 255);
                }
                if let Some(c) = pin_ch
                    && pad.layers != 0
                {
                    set(ch(&mut input, c, hw), idx, 255);
                }
            }
        }
        if let Some(d) = &pad.drill {
            let idx = p.shape(d);
            set(ch(&mut input, lay.drill, hw), idx, 255);
        }
    }
    let partner_copper = lay.v2.as_ref().map(|v| v.partner_copper);
    // Tracks.
    for t in &b.tracks {
        if t.net == target {
            let (a, e) = (aff.pt(t.a), aff.pt(t.b));
            let (dx, dy) = (e.0 - a.0, e.1 - a.1);
            let len = dx.hypot(dy);
            let (c2, s2) = if len > 1e-9 {
                let (ux, uy) = (dx / len, dy / len);
                (ux * ux - uy * uy, 2.0 * ux * uy)
            } else {
                (0.0, 0.0)
            };
            let (c2, s2) = (f16::from_f64(c2).to_bits(), f16::from_f64(s2).to_bits());
            let l = out_slot(t.layer);
            let idx = p.capsule(t.a, t.b, t.width / 2);
            set(ch(&mut occ, l, hw), idx, 1);
            for &i in idx {
                if let Some(v) = dir.get_mut(2 * l * hw + i) {
                    *v = c2;
                }
                if let Some(v) = dir.get_mut((2 * l + 1) * hw + i) {
                    *v = s2;
                }
            }
        } else if kept(t.net) {
            let idx = p.capsule(t.a, t.b, t.width / 2);
            set(ch(&mut input, obs(t.net) + out_slot(t.layer), hw), idx, 255);
            if let Some(pc) = partner_copper
                && is_partner(t.net)
            {
                set(ch(&mut input, pc + out_slot(t.layer), hw), idx, 255);
            }
        }
    }
    // Vias.
    for v in &b.vias {
        if v.net == target {
            let idx = p.disc(v.at, v.diameter / 2);
            for l in slots(v.layers) {
                set(ch(&mut occ, out_slot(l), hw), idx, 1);
            }
            set(&mut via_t, idx, 1);
        } else if kept(v.net) {
            let idx = p.disc(v.at, v.diameter / 2).to_vec();
            let base = obs(v.net);
            for l in slots(v.layers) {
                set(ch(&mut input, base + out_slot(l), hw), &idx, 255);
                if let Some(pc) = partner_copper
                    && is_partner(v.net)
                {
                    set(ch(&mut input, pc + out_slot(l), hw), &idx, 255);
                }
            }
            let idx = p.disc(v.at, v.drill / 2);
            set(ch(&mut input, lay.drill, hw), idx, 255);
        }
    }
    // Zones (see ZoneMode).
    if spec.zones != ZoneMode::None {
        for z in &b.zones {
            if !kept(z.net) {
                continue;
            }
            let shape = match spec.zones {
                ZoneMode::Fill => z.fill.as_ref(),
                _ => Some(&z.outline),
            };
            if let Some(s) = shape {
                let idx = p.shape(s);
                set(ch(&mut input, obs(z.net) + out_slot(z.layer), hw), idx, 255);
            }
        }
    }
    // Planes (contract 2): outlines (never fills) of ground/supply zones, any
    // net including the target, clipped to the board; whole board on layers
    // the source types as power planes.
    if let Some(v) = &lay.v2 {
        for z in &b.zones {
            if role_of(z.net).is_power() {
                let idx = p.shape(&z.outline);
                set(ch(&mut input, v.plane + out_slot(z.layer), hw), idx, 255);
            }
        }
        let board_mask = ch(&mut input, lay.board, hw).to_vec();
        let power = b.layer_power & b.layer_present;
        for l in 0..4u8 {
            let slot = out_slot(l);
            let plane = ch(&mut input, v.plane + slot, hw);
            if power & (1 << l) != 0 {
                plane.copy_from_slice(&board_mask);
            } else if !b.outline.is_empty() {
                for (q, m) in plane.iter_mut().zip(&board_mask) {
                    *q &= *m;
                }
            }
        }
    }
    // Keepouts forbidding tracks.
    for k in b.keepouts.iter().filter(|k| k.no_tracks) {
        for s in &k.area {
            let idx = p.shape(s);
            if idx.is_empty() {
                continue;
            }
            for l in slots(k.layers) {
                set(ch(&mut input, lay.keepout + out_slot(l), hw), idx, 255);
            }
        }
    }
    // Courtyards.
    for f in &b.footprints {
        for s in &f.courtyard {
            let idx = p.shape(s);
            set(ch(&mut input, lay.courtyard, hw), idx, 255);
        }
    }
    // Ratsnest: MST over the target's pads.
    let target_pads: Vec<Pt> = if target == 0 {
        Vec::new()
    } else {
        pb.net_pads(target)
            .iter()
            .take(MAX_RATSNEST_PADS)
            .map(|&i| b.pads[i as usize].at)
            .collect()
    };
    for (i, j) in mst(&target_pads) {
        let idx = p.line(target_pads[i], target_pads[j]);
        set(ch(&mut input, lay.ratsnest, hw), idx, 255);
    }

    // Context: whole board, same rotation/mirror, no scale jitter.
    let cpx = spec.context_px;
    let chw = cpx * cpx;
    let mut ctx = vec![0u8; 7 * chw];
    let ext_mm = (
        (f64::from(hi.x) - f64::from(lo.x)) * 1e-6,
        (f64::from(hi.y) - f64::from(lo.y)) * 1e-6,
    );
    let kc = cpx as f64 / ext_mm.0.max(ext_mm.1).max(1e-3);
    let mid = (
        (f64::from(lo.x) + f64::from(hi.x)) * 0.5e-6,
        (f64::from(lo.y) + f64::from(hi.y)) * 0.5e-6,
    );
    let caff = Affine::new(
        quarter,
        mirror,
        kc,
        mid,
        (cpx as f64 / 2.0, cpx as f64 / 2.0),
    );
    let mut cp = Painter::new(cpx, caff, None);
    if !b.outline.is_empty() {
        let idx = cp.rings_fill(&b.outline);
        set(ch(&mut ctx, 0, chw), idx, 255);
    }
    for pad in &b.pads {
        let is_target = pad.net == target && target != 0;
        for s in &pad.shapes {
            let idx = cp.shape(s);
            for l in slots(pad.layers) {
                set(ch(&mut ctx, 1 + out_slot(l), chw), idx, 255);
            }
            if is_target {
                set(ch(&mut ctx, 5, chw), idx, 255);
            }
        }
    }
    for t in b.tracks.iter().filter(|t| kept(t.net)) {
        let idx = cp.capsule(t.a, t.b, t.width / 2);
        set(ch(&mut ctx, 1 + out_slot(t.layer), chw), idx, 255);
    }
    for v in b.vias.iter().filter(|v| kept(v.net)) {
        let idx = cp.disc(v.at, v.diameter / 2);
        for l in slots(v.layers) {
            set(ch(&mut ctx, 1 + out_slot(l), chw), idx, 255);
        }
    }
    if spec.zones != ZoneMode::None {
        for z in b.zones.iter().filter(|z| kept(z.net)) {
            let shape = if spec.zones == ZoneMode::Fill {
                z.fill.as_ref()
            } else {
                Some(&z.outline)
            };
            if let Some(s) = shape {
                let idx = cp.shape(s);
                set(ch(&mut ctx, 1 + out_slot(z.layer), chw), idx, 255);
            }
        }
    }
    let t = tile as f64;
    let window: Vec<(f64, f64)> = [(0.0, 0.0), (t, 0.0), (t, t), (0.0, t)]
        .iter()
        .map(|&q| aff.inverse(q))
        .map(|(x, y)| caff.mm(x, y))
        .collect();
    {
        let mut idx = Vec::new();
        cp.grid
            .polygon(&[window], &mut cp.poly, &mut |i| idx.push(i));
        set(ch(&mut ctx, 6, chw), &idx, 255);
    }

    // Conditioning.
    let net = &b.nets[target as usize];
    let class = net.class.and_then(|c| b.classes.get(usize::from(c)));
    let mut cond = vec![
        0f32;
        if v2 {
            crate::raster::COND_FEATURES.len()
        } else {
            crate::raster::COND_FEATURES_V1.len()
        }
    ];
    for l in slots(b.layer_present) {
        cond[out_slot(l)] = 1.0;
    }
    let target_role = role_of(target);
    if v2 {
        // Width and clearance from the net's rules, never from its tracks.
        let rules = if drop_rules {
            NetRules::DEFAULT
        } else {
            net_rules(b, target)
        };
        let name = if drop_roles { "" } else { net.name.as_str() };
        let class_name = if drop_rules {
            None
        } else {
            class.map(|c| c.name.as_str())
        };
        cond[4 + category_index(categorize(name, class_name))] = 1.0;
        let width = if partner != NO_PARTNER {
            rules.diff_pair_width
        } else {
            rules.track_width
        };
        cond[8] = (f64::from(width) * 1e-6) as f32;
        cond[9] = (f64::from(rules.clearance) * 1e-6) as f32;
        cond[10] = (spec.pitch_mm / scale) as f32;
        cond[11] = (1.0 + pb.net_pads(target).len() as f64).ln() as f32;
        cond[12 + target_role.index()] = 1.0;
        let pads = pb.net_pads(target);
        if !pads.is_empty() {
            let mut hist = [0u32; 8];
            for &i in pads {
                hist[pad_class(i as usize).index()] += 1;
            }
            for (k, h) in hist.iter().enumerate() {
                cond[22 + k] = (f64::from(*h) / pads.len() as f64) as f32;
            }
        }
        cond[30] = f32::from(u8::from(partner != NO_PARTNER));
        cond[31] = f32::from(u8::from(sem.pin_info && !drop_pins));
        cond[32] = f32::from(u8::from(rules.known));
    } else {
        // Contract 1, unchanged (including its track-width leak: the target's dominant width).
        cond[4 + category_index(categorize(&net.name, class.map(|c| c.name.as_str())))] = 1.0;
        let width = pb
            .dominant_width
            .get(target as usize)
            .copied()
            .unwrap_or(0.0);
        let width = if width > 0.0 {
            width
        } else {
            class
                .and_then(|c| c.track_width)
                .map_or(0.25, |w| f64::from(w) * 1e-6)
        };
        cond[8] = width as f32;
        let clearance = b
            .default_clearance
            .or_else(|| class.and_then(|c| c.clearance))
            .map_or(0.2, |c| f64::from(c) * 1e-6);
        cond[9] = clearance as f32;
        cond[10] = (spec.pitch_mm / scale) as f32;
        cond[11] = (1.0 + pb.net_pads(target).len() as f64).ln() as f32;
    }

    Ok(Sample {
        tile_px: tile,
        context_px: cpx,
        input_channels: lay.channels,
        input,
        context: ctx,
        cond,
        target_occ: occ,
        target_dir: dir,
        target_via: via_t,
        meta: Meta {
            target_net: net.name.clone(),
            tile_origin_mm: aff.inverse((0.0, 0.0)),
            tile_center_mm: center,
            rotation: quarter * 90,
            mirrored: mirror,
            scale,
            tile_center: used,
            contract: spec.contract,
            target_role: target_role.as_str(),
            partner_net: (partner != NO_PARTNER)
                .then(|| b.nets.get(partner as usize).map(|n| n.name.clone()))
                .flatten(),
            dropped,
        },
    })
}

fn category_index(c: Category) -> usize {
    match c {
        Category::Power => 0,
        Category::HighSpeed => 1,
        Category::Analog => 2,
        Category::Default => 3,
    }
}
