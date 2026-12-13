//! The Realistic look's default studios: Solidcraft's starter lighting rigs
//! (`STU-*`, MIT OR Apache-2.0; see ATTRIBUTION.md) bound in real time.
//!
//! A rig's rectangular area lights are placed in multiples of the subject's
//! extent B about the subject, inside a finite room sized to the scene.
//! Around the lights runs a cyclorama.

use std::f64::consts::{FRAC_1_SQRT_2, PI};

use super::{Rgb, add, cross, dot, mix, smoothstep, unit};

/// Most lights a rig binds (the uniform's slots).
pub(crate) const MAX_LIGHTS: usize = 4;

/// One rectangular area light of a rig, in subject extents B about the
/// subject's centre (+Z up, −Y front, +X right).
#[derive(Clone, Copy, Debug)]
pub(crate) struct RigLight {
    pub(crate) centre: Rgb,
    pub(crate) width_axis: Rgb,
    pub(crate) height_axis: Rgb,
    pub(crate) half_width: f64,
    pub(crate) half_height: f64,
    pub(crate) radiance: Rgb,
    pub(crate) grade: f64,
}

impl RigLight {
    pub(crate) fn normal(&self) -> Rgb {
        unit(cross(self.width_axis, self.height_axis))
    }

    pub(crate) fn corners(&self) -> [Rgb; 4] {
        let (u, v) = (self.width_axis, self.height_axis);
        let at = |a: f64, b: f64| -> Rgb {
            std::array::from_fn(|k| {
                self.centre[k] + u[k] * a * self.half_width + v[k] * b * self.half_height
            })
        };
        [at(-1.0, -1.0), at(1.0, -1.0), at(1.0, 1.0), at(-1.0, 1.0)]
    }

    pub(crate) fn profile(&self, x: f64, y: f64) -> f64 {
        let g = self.grade.clamp(0.0, 1.0);
        let edge = |t: f64| 1.0 - smoothstep(1.0 - g, 1.0, t.abs());
        let mean = (1.0 - 0.5 * g) * (1.0 - 0.5 * g);
        edge(x) * edge(y) / mean
    }

    fn seen_from_centre(&self, d: Rgb) -> Option<(f64, Rgb)> {
        let n = self.normal();
        let facing = dot(d, n);
        if facing >= 0.0 {
            return None;
        }
        let t = dot(self.centre, n) / facing;
        if t <= 0.0 {
            return None;
        }
        let hit = d.map(|c| c * t);
        let offset: Rgb = std::array::from_fn(|k| hit[k] - self.centre[k]);
        let (x, y) = (
            dot(offset, self.width_axis) / self.half_width,
            dot(offset, self.height_axis) / self.half_height,
        );
        if x.abs() > 1.0 || y.abs() > 1.0 {
            return None;
        }
        let p = self.profile(x, y);
        Some((t, self.radiance.map(|c| c * p)))
    }
}

/// The finite room reflections are projected against, in subject extents B.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct Room {
    pub(crate) half: f64,
    pub(crate) floor: f64,
    pub(crate) ceiling: f64,
}

pub(crate) const ROOM: Room = Room {
    half: 2.0,
    floor: -0.5,
    ceiling: 2.5,
};

impl Room {
    pub(crate) fn exit(&self, p: Rgb, r: Rgb) -> Rgb {
        let lo = [-self.half, -self.half, self.floor];
        let hi = [self.half, self.half, self.ceiling];
        let p: Rgb = std::array::from_fn(|k| p[k].clamp(lo[k], hi[k]));
        let mut t = f64::INFINITY;
        for k in 0..3 {
            let s = if r[k].abs() < 1e-9 { 1e-9 } else { r[k] };
            let far = if s > 0.0 { hi[k] } else { lo[k] };
            t = t.min((far - p[k]) / s);
        }
        let t = t.max(0.0);
        std::array::from_fn(|k| p[k] + t * r[k])
    }

    fn wall(&self, d: Rgb) -> Rgb {
        self.exit([0.0; 3], d)
    }
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct Cyclorama {
    pub(crate) floor: Rgb,
    pub(crate) wall: Rgb,
    pub(crate) band: Rgb,
    pub(crate) ceiling: Rgb,
    pub(crate) spill: f64,
}

impl Cyclorama {
    pub(crate) fn at(&self, d: Rgb, key: Rgb) -> Rgb {
        let e = d[2].clamp(-1.0, 1.0).asin().to_degrees();
        let pool = 1.0 + 0.6 * (1.0 - smoothstep(-42.0, -10.0, e));
        let floor = self.floor.map(|v| v * pool);
        let mut c = if e < 0.0 {
            mix(floor, self.wall, smoothstep(-30.0, -6.0, e))
        } else {
            mix(self.wall, self.ceiling, smoothstep(0.0, 75.0, e))
        };
        let band = (-((e - 8.0) / 12.0).powi(2)).exp();
        add(&mut c, self.band, band);
        let k = (key[0] * key[0] + key[1] * key[1]).sqrt();
        let toward = if k > 1e-9 {
            (d[0] * key[0] + d[1] * key[1]) / k
        } else {
            0.0
        };
        let spill = self.spill * (1.0 - 0.67 * (1.0 - smoothstep(-25.0, 0.0, e)));
        c.map(|v| v * (1.0 + spill * toward))
    }
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct Rig {
    pub(crate) lights: &'static [RigLight],
    pub(crate) cyclorama: Cyclorama,
}

const fn grey(v: f64) -> Rgb {
    [v, v, v]
}

const fn tint(c: Rgb, s: f64) -> Rgb {
    [c[0] * s, c[1] * s, c[2] * s]
}

const WARM: Rgb = [1.0, 0.985, 0.96];
const COOL: Rgb = [0.96, 0.98, 1.0];

/// `STU-002`, three-point product studio.
pub(crate) const PRODUCT: Rig = Rig {
    lights: &[
        RigLight {
            centre: [-1.2, -1.2, 1.0],
            width_axis: [-FRAC_1_SQRT_2, FRAC_1_SQRT_2, 0.0],
            height_axis: [0.358979079309, 0.358979079309, 0.861549790341],
            half_width: 0.4,
            half_height: 0.5,
            radiance: grey(357.289685146),
            grade: 0.5,
        },
        RigLight {
            centre: [1.2, -1.0, 0.6],
            width_axis: [-0.640184399664, -0.768221279597, -2.77555756156e-17],
            height_axis: [-0.275460015502, 0.229550012919, 0.933503385869],
            half_width: 0.6,
            half_height: 0.5,
            radiance: grey(45.1401839419),
            grade: 0.35,
        },
        RigLight {
            centre: [0.7, 1.1, 1.0],
            width_axis: [0.843661487732, -0.536875492193, 2.77555756156e-17],
            height_axis: [-0.326732019607, -0.51343603081, 0.793492047616],
            half_width: 0.125,
            half_height: 0.6,
            radiance: grey(475.065381914),
            grade: 0.3,
        },
    ],
    cyclorama: Cyclorama {
        floor: tint(WARM, 0.9),
        wall: grey(1.05),
        band: grey(0.8),
        ceiling: tint(COOL, 0.6),
        spill: 0.4,
    },
};

/// `STU-004`, broad side panels over a bright cyclorama.
pub(crate) const SOFT: Rig = Rig {
    lights: &[
        RigLight {
            centre: [-1.5, -0.4, 0.7],
            width_axis: [-0.25766265056, 0.966234939601, -1.38777878078e-17],
            height_axis: [0.397174885335, 0.105913302756, 0.911610927292],
            half_width: 0.75,
            half_height: 0.75,
            radiance: grey(106.904574216),
            grade: 0.5,
        },
        RigLight {
            centre: [1.5, -0.4, 0.7],
            width_axis: [-0.25766265056, -0.966234939601, 1.38777878078e-17],
            height_axis: [-0.397174885335, 0.105913302756, 0.911610927292],
            half_width: 0.75,
            half_height: 0.75,
            radiance: grey(75.5929493679),
            grade: 0.5,
        },
    ],
    cyclorama: Cyclorama {
        floor: tint(WARM, 1.35),
        wall: grey(1.9),
        band: grey(0.6),
        ceiling: tint(COOL, 1.4),
        spill: 0.15,
    },
};

/// `STU-005`, mirror-metal vertical strips with a soft overhead scrim.
pub(crate) const CONTRAST: Rig = Rig {
    lights: &[
        RigLight {
            centre: [-1.1, -0.3, 0.2],
            width_axis: [-0.263117405792, 0.964763821238, 0.0],
            height_axis: [0.166685800662, 0.0454597638169, 0.984961549367],
            half_width: 0.06,
            half_height: 0.8,
            radiance: grey(592.738980244),
            grade: 0.3,
        },
        RigLight {
            centre: [1.1, -0.3, 0.2],
            width_axis: [-0.263117405792, -0.964763821238, 0.0],
            height_axis: [-0.166685800662, 0.0454597638169, 0.984961549367],
            half_width: 0.06,
            half_height: 0.8,
            radiance: grey(296.369490122),
            grade: 0.3,
        },
        RigLight {
            centre: [0.0, -1.8, 0.8],
            width_axis: [-1.0, 0.0, 0.0],
            height_axis: [0.0, 0.406138466053, 0.91381154862],
            half_width: 0.55,
            half_height: 0.4,
            radiance: grey(40.6801806776),
            grade: 0.4,
        },
        TOP_SCRIM,
    ],
    cyclorama: Cyclorama {
        floor: tint(WARM, 0.9),
        wall: grey(0.9),
        band: grey(0.75),
        ceiling: tint(COOL, 0.6),
        spill: 0.2,
    },
};

const TOP_SCRIM: RigLight = RigLight {
    centre: [0.0, 0.0, 1.3],
    width_axis: [1.0, 0.0, 0.0],
    height_axis: [0.0, -1.0, 0.0],
    half_width: 1.95,
    half_height: 1.95,
    radiance: grey(14.0),
    grade: 0.7,
};

/// High-key studio product light-tent (`MacroTent`): sculpted warm-neutral
/// key softbox (creating a soft lacquer sheen across the solder mask), broad
/// cool fill panel, soft overhead scrim, and rear rim softbox over a bright
/// seamless cyclorama floor for natural upward bounce onto stainless steel,
/// gold pins, and curved solder fillets.
pub(crate) const MACRO_TENT: Rig = Rig {
    lights: &[
        // Sculpted warm-neutral key softbox (upper left-rear) casting a lush
        // studio sheen across the PCB solder mask & curved metallic bevels.
        RigLight {
            centre: [-1.25, -0.85, 1.45],
            width_axis: [-0.562310291408, 0.826926899129, 0.0],
            height_axis: [0.572434971110, 0.389255780355, 0.721661860662],
            half_width: 0.48,
            half_height: 0.62,
            radiance: tint(WARM, 235.0),
            grade: 0.55,
        },
        // Broad cool-white fill panel (right-front).
        RigLight {
            centre: [1.45, -0.60, 0.90],
            width_axis: [-0.382351971515, -0.924016758440, 0.0],
            height_axis: [-0.459708602660, 0.190224249377, 0.867456896150],
            half_width: 0.78,
            half_height: 0.68,
            radiance: tint(COOL, 78.0),
            grade: 0.55,
        },
        // Soft overhead studio lightbox scrim (keeps flat gold bright from above
        // while preserving specular sheen contrast across the solder mask).
        RigLight {
            centre: [0.0, 0.0, 1.80],
            width_axis: [1.0, 0.0, 0.0],
            height_axis: [0.0, -1.0, 0.0],
            half_width: 1.45,
            half_height: 1.45,
            radiance: grey(15.5),
            grade: 0.70,
        },
        // Rear grazing rim softbox reaching down to the tabletop so both
        // dark IC/header silhouettes and low-angle solder-mask views pick up
        // a broad, softly feathered studio sheen.
        RigLight {
            centre: [0.55, 1.45, 0.55],
            width_axis: [0.934997526318, -0.354654234121, 0.0],
            height_axis: [-0.118545099628, -0.312527989928, 0.942482527618],
            half_width: 0.52,
            half_height: 0.62,
            radiance: tint(COOL, 260.0),
            grade: 0.62,
        },
    ],
    cyclorama: Cyclorama {
        floor: tint(WARM, 1.35),
        wall: grey(1.15),
        band: grey(0.50),
        ceiling: tint(COOL, 0.85),
        spill: 0.22,
    },
};

impl Rig {
    pub(crate) fn key_white(&self) -> f64 {
        let Some(key) = self.lights.first() else {
            return 1.0;
        };
        let [r, g, b] = key
            .radiance
            .map(|c| c * polygon_irradiance([0.0; 3], unit(key.centre), &key.corners()) / PI);
        0.2126 * r + 0.7152 * g + 0.0722 * b
    }

    pub(crate) fn ambient_in(&self, d: Rgb, key_white: f64) -> Rgb {
        let key = self
            .lights
            .first()
            .map_or([0.0, 0.0, 1.0], |k| unit(k.centre));
        self.cyclorama.at(d, key).map(|c| c * key_white)
    }

    pub(crate) fn radiance_in(&self, d: Rgb, key_white: f64) -> Rgb {
        let wall = ROOM.wall(d);
        let far = dot(wall, wall).sqrt();
        let mut c = self.ambient_in(d, key_white);
        for (_, light) in self
            .lights
            .iter()
            .filter_map(|light| light.seen_from_centre(d))
            .filter(|(t, _)| *t <= far + 1e-9)
        {
            add(&mut c, light, 1.0);
        }
        c
    }

    pub(crate) fn direct_irradiance(&self, p: Rgb, n: Rgb) -> Rgb {
        let mut e = [0.0; 3];
        for light in self.lights {
            let side: Rgb = std::array::from_fn(|k| p[k] - light.centre[k]);
            if dot(side, light.normal()) <= 0.0 {
                continue;
            }
            add(
                &mut e,
                light.radiance,
                polygon_irradiance(p, n, &light.corners()),
            );
        }
        e
    }

    pub(crate) fn ambient_irradiance(&self, n: Rgb) -> Rgb {
        let (steps_t, steps_p) = (96, 192);
        let key_white = self.key_white();
        let mut e = [0.0; 3];
        for i in 0..steps_t {
            let theta = PI * (f64::from(i) + 0.5) / f64::from(steps_t);
            for j in 0..steps_p {
                let phi = 2.0 * PI * (f64::from(j) + 0.5) / f64::from(steps_p);
                let d = [
                    theta.sin() * phi.cos(),
                    theta.sin() * phi.sin(),
                    theta.cos(),
                ];
                let cosine = dot(n, d);
                if cosine > 0.0 {
                    let w = theta.sin()
                        * (PI / f64::from(steps_t))
                        * (2.0 * PI / f64::from(steps_p))
                        * cosine;
                    add(&mut e, self.ambient_in(d, key_white), w);
                }
            }
        }
        e
    }

    pub(crate) fn calibration(&self) -> f64 {
        let Some(key) = self.lights.first() else {
            return 1.0;
        };
        let n = unit(key.centre);
        let [r, g, b] = {
            let mut e = self.direct_irradiance([0.0; 3], n);
            add(&mut e, self.ambient_irradiance(n), 1.0);
            e
        };
        let luminance = 0.2126 * r + 0.7152 * g + 0.0722 * b;
        if luminance > 0.0 {
            WHITE_UNDER_KEY * PI / luminance
        } else {
            1.0
        }
    }
}

pub(crate) const WHITE_UNDER_KEY: f64 = 0.6438;

pub(crate) fn polygon_irradiance(p: Rgb, n: Rgb, corners: &[Rgb; 4]) -> f64 {
    let v: Vec<Rgb> = corners
        .iter()
        .map(|c| std::array::from_fn(|k| c[k] - p[k]))
        .collect();
    let mut clipped: Vec<Rgb> = Vec::with_capacity(5);
    for i in 0..v.len() {
        let (a, b) = (v[i], v[(i + 1) % v.len()]);
        let (da, db) = (dot(a, n), dot(b, n));
        if da >= 0.0 {
            clipped.push(a);
        }
        if (da >= 0.0) != (db >= 0.0) {
            let t = da / (da - db);
            clipped.push(std::array::from_fn(|k| a[k] + (b[k] - a[k]) * t));
        }
    }
    if clipped.len() < 3 {
        return 0.0;
    }
    let mut sum = 0.0;
    for i in 0..clipped.len() {
        let (a, b) = (clipped[i], clipped[(i + 1) % clipped.len()]);
        let (la, lb) = (dot(a, a).sqrt(), dot(b, b).sqrt());
        if la < 1e-12 || lb < 1e-12 {
            continue;
        }
        let (a, b) = (a.map(|c| c / la), b.map(|c| c / lb));
        let c = cross(a, b);
        let lc = dot(c, c).sqrt();
        if lc < 1e-12 {
            continue;
        }
        sum += dot(a, b).clamp(-1.0, 1.0).acos() * dot(n, c) / lc;
    }
    0.5 * sum.abs()
}
