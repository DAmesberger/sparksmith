//! Studio image-based lighting for Sparksmith's PCB product look, ported from
//! Solidcraft's MIT/Apache `viewport-gpu` IBL implementation (see
//! ATTRIBUTION.md): a prefiltered cube map baked on the CPU, nine spherical
//! harmonic irradiance terms of the cyclorama, and the starter rig's lights.

mod rig;

use egui_wgpu::wgpu;
use std::f64::consts::PI;
use std::sync::{Arc, OnceLock};

/// Side of the prefiltered cube map's sharpest level, in texels (`256³`).
pub const ENV_SIZE: u32 = 256;
/// Levels of the prefiltered cube map: level `m` holds perceptual roughness `m / (ENV_MIPS - 1)`.
pub const ENV_MIPS: u32 = 7;
/// GGX samples per texel of each rough level.
const SPECULAR_SAMPLES: u32 = 96;
/// Irradiance projection mip level (`256 >> 3 = 32` texels a face).
const SH_LEVEL: usize = 3;
/// Environment uniform byte size.
const ENV_UNIFORM_SIZE: usize = (11 + 4 * rig::MAX_LIGHTS) * 16;

/// Size of the PCB material uniform buffer (`array<vec4<f32>, 1024>` = 16 KiB).
pub(crate) const MATERIAL_BUF_BYTES: u64 = 16 * 1024;

/// A studio the product look lights with.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum StudioPreset {
    /// `STU-002`, three-point product studio.
    #[default]
    Product,
    /// `STU-004`, two broad side panels over a bright cyclorama.
    Soft,
    /// `STU-005`, two tall strips, a low front fill and a soft overhead scrim.
    Contrast,
    /// High-key studio macro light-tent: broad overhead diffuser, warm key
    /// softbox, cool fill panel, rear rim, and bright cyclorama bounce.
    MacroTent,
}

impl StudioPreset {
    pub const ALL: [StudioPreset; 4] = [
        StudioPreset::MacroTent,
        StudioPreset::Contrast,
        StudioPreset::Product,
        StudioPreset::Soft,
    ];

    pub fn id(self) -> u32 {
        match self {
            StudioPreset::Product => 0,
            StudioPreset::Soft => 1,
            StudioPreset::Contrast => 2,
            StudioPreset::MacroTent => 3,
        }
    }

    pub fn from_id(id: u32) -> Option<Self> {
        Self::ALL.into_iter().find(|p| p.id() == id)
    }

    pub fn label(self) -> &'static str {
        match self {
            StudioPreset::MacroTent => "Macro Tent",
            StudioPreset::Contrast => "Contrast",
            StudioPreset::Product => "Product",
            StudioPreset::Soft => "Soft",
        }
    }

    pub fn slug(self) -> &'static str {
        match self {
            StudioPreset::MacroTent => "macro_tent",
            StudioPreset::Contrast => "contrast",
            StudioPreset::Product => "product",
            StudioPreset::Soft => "soft",
        }
    }

    pub fn from_slug(s: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|p| p.slug() == s)
    }
}

/// Optional finite room sized to the subject for box-projected reflections.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct StudioRoom {
    pub origin: [f32; 3],
    pub extent: f32,
    pub footprint: [f32; 2],
}

impl StudioRoom {
    pub const MAX_SIZE: f32 = 1e12;
    pub const MIN_EXTENT: f32 = 1e-6;

    pub fn sanitized(self) -> Option<Self> {
        let bounded = self
            .origin
            .iter()
            .chain(&self.footprint)
            .all(|v| v.is_finite() && v.abs() <= Self::MAX_SIZE);
        let extent = (Self::MIN_EXTENT..=Self::MAX_SIZE).contains(&self.extent);
        (bounded && extent && self.footprint.iter().all(|f| *f >= 0.0)).then_some(self)
    }
}

/// Product look parameters for a realistic PCB frame.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ProductLook {
    pub exposure: f32,
    pub studio: StudioPreset,
    pub rotation: f32,
    pub intensity: f32,
    pub room: Option<StudioRoom>,
}

impl Default for ProductLook {
    fn default() -> Self {
        ProductLook {
            exposure: 1.0,
            studio: StudioPreset::default(),
            rotation: 0.0,
            intensity: 1.0,
            room: None,
        }
    }
}

impl ProductLook {
    pub const MAX_SCALE: f32 = 1024.0;

    pub(crate) fn uniform(&self) -> [f32; 4] {
        let look = self.sanitized();
        [look.exposure, look.intensity, look.rotation, 1.0]
    }

    pub(crate) fn room_uniform(&self) -> [f32; 8] {
        match self.room.and_then(StudioRoom::sanitized) {
            Some(r) => [
                r.origin[0],
                r.origin[1],
                r.origin[2],
                r.extent,
                r.footprint[0],
                r.footprint[1],
                0.0,
                0.0,
            ],
            None => [0.0; 8],
        }
    }

    pub fn sanitized(self) -> Self {
        let scale = |x: f32| {
            if x.is_finite() {
                x.clamp(0.0, Self::MAX_SCALE)
            } else {
                1.0
            }
        };
        let rotation = if self.rotation.is_finite() {
            self.rotation.rem_euclid(std::f32::consts::TAU)
        } else {
            0.0
        };
        ProductLook {
            exposure: scale(self.exposure),
            studio: self.studio,
            rotation,
            intensity: scale(self.intensity),
            room: self.room.and_then(StudioRoom::sanitized),
        }
    }
}

pub(crate) type Rgb = [f64; 3];

pub(crate) fn dot(a: Rgb, b: Rgb) -> f64 {
    a[0] * b[0] + a[1] * b[1] + a[2] * b[2]
}

pub(crate) fn cross(a: Rgb, b: Rgb) -> Rgb {
    [
        a[1] * b[2] - a[2] * b[1],
        a[2] * b[0] - a[0] * b[2],
        a[0] * b[1] - a[1] * b[0],
    ]
}

pub(crate) fn unit(a: Rgb) -> Rgb {
    let l = dot(a, a).sqrt();
    if l > 0.0 {
        [a[0] / l, a[1] / l, a[2] / l]
    } else {
        [0.0, 0.0, 1.0]
    }
}

pub(crate) fn smoothstep(e0: f64, e1: f64, x: f64) -> f64 {
    let t = ((x - e0) / (e1 - e0)).clamp(0.0, 1.0);
    t * t * (3.0 - 2.0 * t)
}

pub(crate) fn add(acc: &mut Rgb, c: Rgb, w: f64) {
    for (a, c) in acc.iter_mut().zip(c) {
        *a += c * w;
    }
}

pub(crate) fn mix(a: Rgb, b: Rgb, t: f64) -> Rgb {
    [
        a[0] + (b[0] - a[0]) * t,
        a[1] + (b[1] - a[1]) * t,
        a[2] + (b[2] - a[2]) * t,
    ]
}

fn studio(preset: StudioPreset) -> &'static rig::Rig {
    match preset {
        StudioPreset::Product => &rig::PRODUCT,
        StudioPreset::Soft => &rig::SOFT,
        StudioPreset::Contrast => &rig::CONTRAST,
        StudioPreset::MacroTent => &rig::MACRO_TENT,
    }
}

fn face_direction(face: usize, s: f64, t: f64) -> Rgb {
    unit(match face {
        0 => [1.0, -t, -s],
        1 => [-1.0, -t, s],
        2 => [s, 1.0, t],
        3 => [s, -1.0, -t],
        4 => [s, -t, 1.0],
        _ => [-s, -t, -1.0],
    })
}

fn direction_face(d: Rgb) -> (usize, f64, f64) {
    let [x, y, z] = d;
    let (ax, ay, az) = (x.abs(), y.abs(), z.abs());
    let (face, sc, tc, ma) = if ax >= ay && ax >= az {
        if x >= 0.0 {
            (0, -z, -y, ax)
        } else {
            (1, z, -y, ax)
        }
    } else if ay >= az {
        if y >= 0.0 {
            (2, x, z, ay)
        } else {
            (3, x, -z, ay)
        }
    } else if z >= 0.0 {
        (4, x, -y, az)
    } else {
        (5, -x, -y, az)
    };
    let ma = ma.max(1e-12);
    (face, (sc / ma).clamp(-1.0, 1.0), (tc / ma).clamp(-1.0, 1.0))
}

#[derive(Clone)]
struct Level {
    size: usize,
    texels: Vec<[f32; 3]>,
}

impl Level {
    fn texel(&self, face: usize, x: usize, y: usize) -> Rgb {
        let i = (face * self.size + y.min(self.size - 1)) * self.size + x.min(self.size - 1);
        self.texels.get(i).map_or([0.0; 3], |c| c.map(f64::from))
    }

    fn bilinear(&self, d: Rgb) -> Rgb {
        let (face, s, t) = direction_face(d);
        let n = self.size as f64;
        let x = ((s + 1.0) * 0.5 * n - 0.5).clamp(0.0, n - 1.0);
        let y = ((t + 1.0) * 0.5 * n - 0.5).clamp(0.0, n - 1.0);
        let (x0, y0) = (x.floor() as usize, y.floor() as usize);
        let (fx, fy) = (x - x0 as f64, y - y0 as f64);
        let a = mix(self.texel(face, x0, y0), self.texel(face, x0 + 1, y0), fx);
        let b = mix(
            self.texel(face, x0, y0 + 1),
            self.texel(face, x0 + 1, y0 + 1),
            fx,
        );
        mix(a, b, fy)
    }

    fn halved(&self) -> Level {
        let size = (self.size / 2).max(1);
        let mut texels = Vec::with_capacity(6 * size * size);
        for face in 0..6 {
            for y in 0..size {
                for x in 0..size {
                    let mut c = [0.0; 3];
                    for (dx, dy) in [(0, 0), (1, 0), (0, 1), (1, 1)] {
                        let t = self.texel(face, 2 * x + dx, 2 * y + dy);
                        add(&mut c, t, 0.25);
                    }
                    texels.push(c.map(|v| v as f32));
                }
            }
        }
        Level { size, texels }
    }
}

fn sample(levels: &[Level], d: Rgb, lod: f64) -> Rgb {
    let top = levels.len().saturating_sub(1) as f64;
    let lod = lod.clamp(0.0, top);
    let l0 = lod.floor() as usize;
    let l1 = (l0 + 1).min(levels.len().saturating_sub(1));
    let (Some(a), Some(b)) = (levels.get(l0), levels.get(l1)) else {
        return [0.0; 3];
    };
    mix(a.bilinear(d), b.bilinear(d), lod - l0 as f64)
}

fn hammersley(i: u32, n: u32) -> (f64, f64) {
    (
        (f64::from(i) + 0.5) / f64::from(n),
        f64::from(i.reverse_bits()) / 4_294_967_296.0,
    )
}

/// A studio baked on the CPU for the PCB product look.
#[derive(Clone)]
pub struct StudioEnvironment {
    preset: StudioPreset,
    levels: Vec<Level>,
    lights: &'static [rig::RigLight],
    irradiance: [Rgb; 9],
    calibration: f64,
}

fn specular_samples(m: usize) -> Vec<(f64, f64, f64)> {
    let top = (ENV_MIPS - 1) as f64;
    let n = ENV_SIZE as f64;
    let texel_angle = 4.0 * PI / (6.0 * n * n);
    let roughness = m as f64 / top;
    let a2 = roughness.powi(4);
    (0..SPECULAR_SAMPLES)
        .map(|i| {
            let (u1, u2) = hammersley(i, SPECULAR_SAMPLES);
            let cos_t = ((1.0 - u1) / (1.0 + (a2 - 1.0) * u1)).sqrt();
            let denominator = cos_t * cos_t * (a2 - 1.0) + 1.0;
            let pdf = a2 / (PI * denominator * denominator) / 4.0;
            let lod = 0.5
                * (1.0 / (f64::from(SPECULAR_SAMPLES) * pdf.max(1e-12) * texel_angle)).log2()
                + 1.0;
            (cos_t, 2.0 * PI * u2, lod)
        })
        .collect()
}

fn prefilter(
    source: &[Level],
    samples: &[(f64, f64, f64)],
    face: usize,
    x: usize,
    y: usize,
    size: usize,
) -> [f32; 3] {
    let s = 2.0 * (x as f64 + 0.5) / size as f64 - 1.0;
    let t = 2.0 * (y as f64 + 0.5) / size as f64 - 1.0;
    let normal = face_direction(face, s, t);
    let helper = if normal[2].abs() < 0.999 {
        [0.0, 0.0, 1.0]
    } else {
        [1.0, 0.0, 0.0]
    };
    let tx = unit(cross(helper, normal));
    let ty = cross(normal, tx);
    let (mut sum, mut weight) = ([0.0; 3], 0.0);
    for &(cos_t, phi, lod) in samples {
        let sin_t = (1.0 - cos_t * cos_t).max(0.0).sqrt();
        let (sp, cp) = phi.sin_cos();
        let h = [
            tx[0] * sin_t * cp + ty[0] * sin_t * sp + normal[0] * cos_t,
            tx[1] * sin_t * cp + ty[1] * sin_t * sp + normal[1] * cos_t,
            tx[2] * sin_t * cp + ty[2] * sin_t * sp + normal[2] * cos_t,
        ];
        let nh = dot(normal, h);
        let l = [
            2.0 * nh * h[0] - normal[0],
            2.0 * nh * h[1] - normal[1],
            2.0 * nh * h[2] - normal[2],
        ];
        let nl = dot(normal, l);
        if nl <= 0.0 {
            continue;
        }
        let c = sample(source, unit(l), lod);
        add(&mut sum, c, nl);
        weight += nl;
    }
    let w = if weight > 0.0 { 1.0 / weight } else { 0.0 };
    sum.map(|v| (v * w) as f32)
}

impl StudioEnvironment {
    /// Return a process-cached baked [`StudioEnvironment`] for `preset`,
    /// baking on the CPU on first access.
    pub fn cached(preset: StudioPreset) -> Arc<Self> {
        static PRODUCT: OnceLock<Arc<StudioEnvironment>> = OnceLock::new();
        static SOFT: OnceLock<Arc<StudioEnvironment>> = OnceLock::new();
        static CONTRAST: OnceLock<Arc<StudioEnvironment>> = OnceLock::new();
        static MACRO_TENT: OnceLock<Arc<StudioEnvironment>> = OnceLock::new();
        let slot = match preset {
            StudioPreset::Product => &PRODUCT,
            StudioPreset::Soft => &SOFT,
            StudioPreset::Contrast => &CONTRAST,
            StudioPreset::MacroTent => &MACRO_TENT,
        };
        Arc::clone(slot.get_or_init(|| Arc::new(Self::bake(preset))))
    }

    /// Bake `preset` on the CPU (pure CPU, no GPU or I/O), parallelized
    /// across the 6 cubemap faces.
    pub fn bake(preset: StudioPreset) -> Self {
        let rig = studio(preset);
        let calibration = rig.calibration();
        let white = rig.key_white();
        let size = ENV_SIZE as usize;
        let n = size as f64;
        let face_len = size * size;
        let mut sharp = vec![[0.0_f32; 3]; 6 * face_len];
        std::thread::scope(|scope| {
            for (face, chunk) in sharp.chunks_exact_mut(face_len).enumerate() {
                scope.spawn(move || {
                    for y in 0..size {
                        for x in 0..size {
                            let mut c = [0.0; 3];
                            for (ox, oy) in [(0.25, 0.25), (0.75, 0.25), (0.25, 0.75), (0.75, 0.75)]
                            {
                                let d = face_direction(
                                    face,
                                    2.0 * (x as f64 + ox) / n - 1.0,
                                    2.0 * (y as f64 + oy) / n - 1.0,
                                );
                                add(
                                    &mut c,
                                    rig.radiance_in(d, white).map(|v| v * calibration),
                                    0.25,
                                );
                            }
                            chunk[y * size + x] = c.map(|v| v as f32);
                        }
                    }
                });
            }
        });
        let mut source = vec![Level {
            size,
            texels: sharp,
        }];
        while source.len() < ENV_MIPS as usize {
            let Some(last) = source.last() else {
                break;
            };
            let next = last.halved();
            source.push(next);
        }
        let ambient_size = (ENV_SIZE as usize >> SH_LEVEL).max(1);
        let an = ambient_size as f64;
        let mut ambient_texels = Vec::with_capacity(6 * ambient_size * ambient_size);
        for face in 0..6 {
            for y in 0..ambient_size {
                for x in 0..ambient_size {
                    let d = face_direction(
                        face,
                        2.0 * (x as f64 + 0.5) / an - 1.0,
                        2.0 * (y as f64 + 0.5) / an - 1.0,
                    );
                    ambient_texels.push(rig.ambient_in(d, white).map(|v| (v * calibration) as f32));
                }
            }
        }
        let ambient_level = Level {
            size: ambient_size,
            texels: ambient_texels,
        };
        let irradiance = Self::project(&ambient_level);

        let mut levels = Vec::with_capacity(source.len());
        if let Some(first) = source.first() {
            levels.push(first.clone());
        }
        let source_ref = &source;
        for (m, src) in source.iter().enumerate().skip(1) {
            let samples = specular_samples(m);
            let samples_ref = &samples;
            let s = src.size;
            let f_len = s * s;
            let mut texels = vec![[0.0_f32; 3]; 6 * f_len];
            std::thread::scope(|scope| {
                for (face, chunk) in texels.chunks_exact_mut(f_len).enumerate() {
                    scope.spawn(move || {
                        for y in 0..s {
                            for x in 0..s {
                                chunk[y * s + x] =
                                    prefilter(source_ref, samples_ref, face, x, y, s);
                            }
                        }
                    });
                }
            });
            levels.push(Level { size: s, texels });
        }
        StudioEnvironment {
            preset,
            levels,
            lights: rig.lights,
            irradiance,
            calibration,
        }
    }

    pub fn preset(&self) -> StudioPreset {
        self.preset
    }

    #[cfg(test)]
    pub(crate) fn base_size(&self) -> usize {
        self.levels.first().map_or(0, |l| l.size)
    }

    #[cfg(test)]
    pub(crate) fn mip_count(&self) -> usize {
        self.levels.len()
    }

    fn project(level: &Level) -> [Rgb; 9] {
        let n = level.size as f64;
        let mut l = [[0.0; 3]; 9];
        let mut total = 0.0;
        for face in 0..6 {
            for y in 0..level.size {
                for x in 0..level.size {
                    let s = 2.0 * (x as f64 + 0.5) / n - 1.0;
                    let t = 2.0 * (y as f64 + 0.5) / n - 1.0;
                    let d = face_direction(face, s, t);
                    let angle = (2.0 / n) * (2.0 / n) / (1.0 + s * s + t * t).powf(1.5);
                    total += angle;
                    let [dx, dy, dz] = d;
                    let basis = [
                        0.282095,
                        0.488603 * dy,
                        0.488603 * dz,
                        0.488603 * dx,
                        1.092548 * dx * dy,
                        1.092548 * dy * dz,
                        0.315392 * (3.0 * dz * dz - 1.0),
                        1.092548 * dx * dz,
                        0.546274 * (dx * dx - dy * dy),
                    ];
                    let c = level.texel(face, x, y);
                    for (term, b) in l.iter_mut().zip(basis) {
                        add(term, c, b * angle);
                    }
                }
            }
        }
        let fix = if total > 0.0 { 4.0 * PI / total } else { 0.0 };
        let l = l.map(|t| t.map(|v| v * fix));
        let (c1, c2, c3, c4, c5) = (0.429043, 0.511664, 0.743125, 0.886227, 0.247708);
        let [l00, l1m1, l10, l11, l2m2, l2m1, l20, l21, l22] = l;
        let term = |f: &dyn Fn(usize) -> f64| [f(0), f(1), f(2)];
        [
            term(&|k| c4 * l00[k] - c5 * l20[k]),
            term(&|k| 2.0 * c2 * l11[k]),
            term(&|k| 2.0 * c2 * l1m1[k]),
            term(&|k| 2.0 * c2 * l10[k]),
            term(&|k| 2.0 * c1 * l2m2[k]),
            term(&|k| 2.0 * c1 * l2m1[k]),
            term(&|k| 2.0 * c1 * l21[k]),
            term(&|k| c3 * l20[k]),
            term(&|k| c1 * l22[k]),
        ]
    }

    fn uniform_bytes(&self) -> Vec<u8> {
        let mut v: Vec<f32> = self
            .irradiance
            .iter()
            .flat_map(|t| [t[0] as f32, t[1] as f32, t[2] as f32, 0.0])
            .collect();
        let lights = &self.lights[..self.lights.len().min(rig::MAX_LIGHTS)];
        v.extend([
            self.levels.len().saturating_sub(1) as f32,
            lights.len() as f32,
            0.0,
            0.0,
        ]);
        v.extend([rig::ROOM.half, rig::ROOM.floor, rig::ROOM.ceiling, 0.0].map(|x| x as f32));
        for slot in 0..rig::MAX_LIGHTS {
            match lights.get(slot) {
                Some(l) => {
                    let c = l.radiance.map(|x| x * self.calibration);
                    v.extend(
                        [
                            l.centre[0],
                            l.centre[1],
                            l.centre[2],
                            l.half_width,
                            l.width_axis[0],
                            l.width_axis[1],
                            l.width_axis[2],
                            l.half_height,
                            l.height_axis[0],
                            l.height_axis[1],
                            l.height_axis[2],
                            0.0,
                            c[0],
                            c[1],
                            c[2],
                            0.0,
                        ]
                        .map(|x| x as f32),
                    );
                }
                None => v.extend([0.0; 16]),
            }
        }
        v.iter().flat_map(|x| x.to_le_bytes()).collect()
    }
}

fn half(x: f32) -> u16 {
    if x.is_nan() || x <= 0.0 {
        return 0;
    }
    if x >= 65504.0 {
        return 0x7bff;
    }
    let bits = x.to_bits();
    let exponent = ((bits >> 23) & 0xff) as i32 - 127 + 15;
    let mantissa = bits & 0x7f_ffff;
    if exponent <= 0 {
        if exponent < -10 {
            return 0;
        }
        let m = mantissa | 0x80_0000;
        let shift = (14 - exponent) as u32;
        let rounded = (m + (1 << (shift - 1))) >> shift;
        return rounded as u16;
    }
    let rounded = (((exponent as u32) << 10) | (mantissa >> 13)) + ((mantissa >> 12) & 1);
    rounded.min(0x7bff) as u16
}

pub(crate) fn buffer_init(
    device: &wgpu::Device,
    label: &str,
    contents: &[u8],
    usage: wgpu::BufferUsages,
) -> wgpu::Buffer {
    let align = wgpu::COPY_BUFFER_ALIGNMENT as usize;
    let padded = (contents.len().div_ceil(align) * align).max(align);
    let buffer = device.create_buffer(&wgpu::BufferDescriptor {
        label: Some(label),
        size: padded as u64,
        usage,
        mapped_at_creation: true,
    });
    if let Ok(mut range) = buffer.get_mapped_range_mut(..padded as u64) {
        range.slice(..contents.len()).copy_from_slice(contents);
    }
    buffer.unmap();
    buffer
}

fn cube(device: &wgpu::Device, size: u32, mips: u32) -> wgpu::Texture {
    device.create_texture(&wgpu::TextureDescriptor {
        label: Some("pcb_studio"),
        size: wgpu::Extent3d {
            width: size,
            height: size,
            depth_or_array_layers: 6,
        },
        mip_level_count: mips,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format: wgpu::TextureFormat::Rgba16Float,
        usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
        view_formats: &[],
    })
}

pub(crate) struct EnvGpu {
    pub(crate) view: wgpu::TextureView,
    _texture: wgpu::Texture,
    pub(crate) uniform: wgpu::Buffer,
}

fn upload(device: &wgpu::Device, queue: &wgpu::Queue, env: &StudioEnvironment) -> EnvGpu {
    let mips = env.levels.len().max(1) as u32;
    let size = env.levels.first().map_or(1, |l| l.size.max(1)) as u32;
    let texture = cube(device, size, mips);
    for (mip, level) in env.levels.iter().enumerate() {
        let side = level.size as u32;
        let face_texels = level.size * level.size;
        for face in 0..6 {
            let bytes: Vec<u8> = level
                .texels
                .iter()
                .skip(face * face_texels)
                .take(face_texels)
                .flat_map(|c| [half(c[0]), half(c[1]), half(c[2]), 0x3c00])
                .flat_map(u16::to_le_bytes)
                .collect();
            if bytes.len() != face_texels * 8 {
                continue;
            }
            queue.write_texture(
                wgpu::TexelCopyTextureInfo {
                    texture: &texture,
                    mip_level: mip as u32,
                    origin: wgpu::Origin3d {
                        x: 0,
                        y: 0,
                        z: face as u32,
                    },
                    aspect: wgpu::TextureAspect::All,
                },
                &bytes,
                wgpu::TexelCopyBufferLayout {
                    offset: 0,
                    bytes_per_row: Some(side * 8),
                    rows_per_image: Some(side),
                },
                wgpu::Extent3d {
                    width: side,
                    height: side,
                    depth_or_array_layers: 1,
                },
            );
        }
    }
    let uniform = buffer_init(
        device,
        "pcb_studio_uniform",
        &env.uniform_bytes(),
        wgpu::BufferUsages::UNIFORM,
    );
    let view = texture.create_view(&wgpu::TextureViewDescriptor {
        dimension: Some(wgpu::TextureViewDimension::Cube),
        ..Default::default()
    });
    EnvGpu {
        view,
        _texture: texture,
        uniform,
    }
}

/// Group 3 layout for PCB studio + material table:
/// - binding 0: prefiltered studio cubemap
/// - binding 1: filtering sampler
/// - binding 2: studio uniform (irradiance SH + room + rig lights)
/// - binding 3: PCB material uniform page (16 KiB = up to 341 materials of 3 vec4s)
pub(crate) fn studio_material_layout(device: &wgpu::Device) -> wgpu::BindGroupLayout {
    let visibility = wgpu::ShaderStages::FRAGMENT;
    device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
        label: Some("pcb_studio_material"),
        entries: &[
            wgpu::BindGroupLayoutEntry {
                binding: 0,
                visibility,
                ty: wgpu::BindingType::Texture {
                    sample_type: wgpu::TextureSampleType::Float { filterable: true },
                    view_dimension: wgpu::TextureViewDimension::Cube,
                    multisampled: false,
                },
                count: None,
            },
            wgpu::BindGroupLayoutEntry {
                binding: 1,
                visibility,
                ty: wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Filtering),
                count: None,
            },
            wgpu::BindGroupLayoutEntry {
                binding: 2,
                visibility,
                ty: wgpu::BindingType::Buffer {
                    ty: wgpu::BufferBindingType::Uniform,
                    has_dynamic_offset: false,
                    min_binding_size: None,
                },
                count: None,
            },
            wgpu::BindGroupLayoutEntry {
                binding: 3,
                visibility,
                ty: wgpu::BindingType::Buffer {
                    ty: wgpu::BufferBindingType::Uniform,
                    has_dynamic_offset: false,
                    min_binding_size: std::num::NonZeroU64::new(MATERIAL_BUF_BYTES),
                },
                count: None,
            },
        ],
    })
}

pub(crate) struct Studios {
    pub(crate) layout: wgpu::BindGroupLayout,
    sampler: wgpu::Sampler,
    placeholder: EnvGpu,
    baked: Vec<(StudioPreset, EnvGpu)>,
    generation: u64,
}

impl Studios {
    pub(crate) fn new(device: &wgpu::Device) -> Self {
        let layout = studio_material_layout(device);
        let sampler = device.create_sampler(&wgpu::SamplerDescriptor {
            label: Some("pcb_studio"),
            mag_filter: wgpu::FilterMode::Linear,
            min_filter: wgpu::FilterMode::Linear,
            mipmap_filter: wgpu::MipmapFilterMode::Linear,
            ..Default::default()
        });
        let texture = cube(device, 1, 1);
        let view = texture.create_view(&wgpu::TextureViewDescriptor {
            dimension: Some(wgpu::TextureViewDimension::Cube),
            ..Default::default()
        });
        let uniform = buffer_init(
            device,
            "pcb_studio_placeholder",
            &[0u8; ENV_UNIFORM_SIZE],
            wgpu::BufferUsages::UNIFORM,
        );
        let placeholder = EnvGpu {
            view,
            _texture: texture,
            uniform,
        };
        Self {
            layout,
            sampler,
            placeholder,
            baked: Vec::new(),
            generation: 0,
        }
    }

    pub(crate) fn install(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        env: &StudioEnvironment,
    ) {
        let gpu = upload(device, queue, env);
        self.baked.retain(|(p, _)| *p != env.preset());
        self.baked.push((env.preset(), gpu));
        self.generation = self.generation.wrapping_add(1);
    }

    pub(crate) fn generation(&self) -> u64 {
        self.generation
    }

    pub(crate) fn bind(
        &self,
        device: &wgpu::Device,
        preset: StudioPreset,
        materials: &wgpu::Buffer,
    ) -> wgpu::BindGroup {
        let env = self
            .baked
            .iter()
            .find(|(p, _)| *p == preset)
            .map_or(&self.placeholder, |(_, gpu)| gpu);
        device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("pcb_studio_material"),
            layout: &self.layout,
            entries: &[
                wgpu::BindGroupEntry {
                    binding: 0,
                    resource: wgpu::BindingResource::TextureView(&env.view),
                },
                wgpu::BindGroupEntry {
                    binding: 1,
                    resource: wgpu::BindingResource::Sampler(&self.sampler),
                },
                wgpu::BindGroupEntry {
                    binding: 2,
                    resource: env.uniform.as_entire_binding(),
                },
                wgpu::BindGroupEntry {
                    binding: 3,
                    resource: materials.as_entire_binding(),
                },
            ],
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn all_studio_rigs_have_valid_inward_orthonormal_lights() {
        for preset in StudioPreset::ALL {
            let rig = studio(preset);
            assert!(!rig.lights.is_empty(), "{preset:?} has lights");
            assert!(rig.lights.len() <= rig::MAX_LIGHTS, "{preset:?} light cap");
            for (idx, light) in rig.lights.iter().enumerate() {
                let lw = dot(light.width_axis, light.width_axis).sqrt();
                let lh = dot(light.height_axis, light.height_axis).sqrt();
                assert!(
                    (lw - 1.0).abs() < 1e-4 && (lh - 1.0).abs() < 1e-4,
                    "{preset:?} light {idx} axes not unit: {lw}, {lh}"
                );
                assert!(
                    dot(light.width_axis, light.height_axis).abs() < 1e-4,
                    "{preset:?} light {idx} axes not orthogonal"
                );
                let n = light.normal();
                assert!(
                    dot(light.centre, n) < -0.1,
                    "{preset:?} light {idx} must face origin: dot={}",
                    dot(light.centre, n)
                );
            }
            assert!(rig.key_white() > 0.0, "{preset:?} key_white");
            assert!(rig.calibration() > 0.0 && rig.calibration().is_finite());
        }
    }

    #[test]
    fn macro_tent_bakes_256_cubemap_with_7_mips() {
        let env = StudioEnvironment::cached(StudioPreset::MacroTent);
        assert_eq!(env.preset(), StudioPreset::MacroTent);
        assert_eq!(env.base_size(), 256);
        assert_eq!(env.mip_count(), 7);
        assert!(env.irradiance[0].iter().all(|v| v.is_finite() && *v > 0.0));
        assert_eq!(
            StudioPreset::from_id(StudioPreset::MacroTent.id()),
            Some(StudioPreset::MacroTent)
        );
        assert_eq!(
            StudioPreset::from_slug("macro_tent"),
            Some(StudioPreset::MacroTent)
        );
    }
}
