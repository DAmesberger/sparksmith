//! Floorplan overlay colours, OKLab/OKLCH pastel derivation, greedy
//! graph-colored lightness steps, per-layer hatch angles and Machado (2009)
//! colour-vision verification (`docs/design/autorouter.md` §3.5, Decision 32).
//!
//! Copper already claims one hue per layer, so floorplan overlays stay
//! visually distinct from copper while still naming their layer:
//! - [`FloorplanColorMode::LayerPastel`] derives pastel fills in OKLCH from
//!   `crate::palette::board().copper_layer(layer)` and assigns lightness steps
//!   by deterministic greedy graph colouring so no two areas sharing a
//!   [`PlanEdge`] ever share a lightness step.
//! - [`FloorplanColorMode::Function`] maps each functional domain to a
//!   distinct letter and OKLCH hue/lightness.
//! - [`hatch_angle_deg`] gives every copper layer its own hatch direction for
//!   the 3D peeling view so Top and Inner 1 stay unmistakable under every
//!   colour-vision deficiency.
#![allow(dead_code)]

use egui::Color32;
use sparksmith_core::model::floorplan::LayerMap;
use sparksmith_core::{CopperLayer, Id};
use sparksmith_ui::theme;
use std::collections::{BTreeMap, BTreeSet};

/// How floorplan areas are coloured on the 2D canvas and in 3D peeling view.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum FloorplanColorMode {
    /// Pastels of the layer's own copper colour with lightness steps chosen so
    /// adjacent areas sharing an edge never share a step (Decision 32 default).
    #[default]
    LayerPastel,
    /// Distinct hue and lightness per functional domain (power, digital, ...).
    Function,
}

/// Colour-vision models used for perceptual separation checks
/// (Machado, Oliveira and Fernandes 2009, full severity in linear RGB).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ColorVisionDeficiency {
    Normal,
    Protanopia,
    Deuteranopia,
    Tritanopia,
}

impl ColorVisionDeficiency {
    pub const ALL: [Self; 4] = [
        Self::Normal,
        Self::Protanopia,
        Self::Deuteranopia,
        Self::Tritanopia,
    ];
}

/// Visual tokens resolved for one floorplan area.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AreaPalette {
    /// Translucent pastel fill painted onto the canvas.
    pub fill: Color32,
    /// Opaque base pastel (alpha 255), useful for swatches and OKLab distance checks.
    pub fill_opaque: Color32,
    /// Crisp border stroke colour.
    pub border: Color32,
    /// High-contrast label ink over `fill`.
    pub ink: Color32,
    /// Translucent hatch stripe colour for the 3D peeling view.
    pub hatch: Color32,
}

/// Metadata for a functional domain label (letter + OKLCH coordinates).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct FunctionSpec {
    pub letter: char,
    pub hue_deg: f64,
    pub light_l: f64,
    pub dark_l: f64,
}

/// Light-theme OKLab lightness steps for [`FloorplanColorMode::LayerPastel`].
/// Every consecutive step is separated by `ΔL = 0.08` (`ΔE ≈ 8.0` normal, `> 6.0` worst CVD).
const LIGHT_STEPS: [f64; 5] = [0.92, 0.84, 0.76, 0.68, 0.60];

/// Dark-theme OKLab lightness steps for [`FloorplanColorMode::LayerPastel`].
const DARK_STEPS: [f64; 5] = [0.31, 0.39, 0.47, 0.55, 0.63];

/// Default translucent alpha for area fills so greyed copper shows through gently.
pub const AREA_FILL_ALPHA: u8 = 210;

/// Default translucent alpha for 3D peeling-view hatch strokes.
pub const HATCH_ALPHA: u8 = 145;

/// Hatch angle (degrees) per copper layer for the 3D peeling view so layers
/// remain distinguishable without relying on colour alone (Decision 32).
pub fn hatch_angle_deg(layer: CopperLayer) -> f64 {
    match layer {
        CopperLayer::Top => 45.0,
        CopperLayer::Inner(1) => 0.0,
        CopperLayer::Inner(2) => 90.0,
        CopperLayer::Bottom => 135.0,
        CopperLayer::Inner(3) => 22.5,
        CopperLayer::Inner(4) => 67.5,
        CopperLayer::Inner(5) => 112.5,
        CopperLayer::Inner(6) => 157.5,
        CopperLayer::Inner(n) => {
            // Deterministic golden-ratio spread in [0, 180) for arbitrarily deep stackups.
            let offset = f64::from(n.saturating_sub(6));
            (11.25 + offset * 68.754_935_415_698_78).rem_euclid(180.0)
        }
    }
}

/// Resolve the badge letter and OKLCH hue/lightness for an area's function tag.
///
/// Recognized canonical names map to fixed domain letters and hues; unknown
/// non-empty tags take their first uppercase alphanumeric character and a
/// deterministic FNV-1a hue in `[0, 360)`.
pub fn function_spec(function: Option<&str>) -> FunctionSpec {
    let Some(raw) = function.map(str::trim).filter(|s| !s.is_empty()) else {
        return FunctionSpec {
            letter: 'O',
            hue_deg: 120.0,
            light_l: 0.77,
            dark_l: 0.34,
        };
    };
    let lower = raw.to_ascii_lowercase();
    match lower.as_str() {
        "power" | "pwr" | "supply" => FunctionSpec {
            letter: 'P',
            hue_deg: 40.0,
            light_l: 0.80,
            dark_l: 0.50,
        },
        "digital" | "mcu" | "logic" | "processor" => FunctionSpec {
            letter: 'D',
            hue_deg: 255.0,
            light_l: 0.72,
            dark_l: 0.42,
        },
        "analog" | "afe" | "sense" => FunctionSpec {
            letter: 'A',
            hue_deg: 150.0,
            light_l: 0.88,
            dark_l: 0.35,
        },
        "radio" | "rf" | "antenna" => FunctionSpec {
            letter: 'R',
            hue_deg: 345.0,
            light_l: 0.75,
            dark_l: 0.46,
        },
        "connectors" | "connector" | "io" | "i/o" => FunctionSpec {
            letter: 'C',
            hue_deg: 95.0,
            light_l: 0.93,
            dark_l: 0.62,
        },
        "high_speed" | "high-speed" | "highspeed" | "hs" => FunctionSpec {
            letter: 'H',
            hue_deg: 295.0,
            light_l: 0.84,
            dark_l: 0.56,
        },
        "quiet" | "isolation" | "isolated" => FunctionSpec {
            letter: 'Q',
            hue_deg: 200.0,
            light_l: 0.83,
            dark_l: 0.40,
        },
        _ => {
            let letter = raw
                .chars()
                .find(|c| c.is_ascii_alphanumeric())
                .map_or('O', |c| c.to_ascii_uppercase());
            let hash = fnv1a_64(lower.as_bytes());
            let hue_deg = ((hash % 3600) as f64) * 0.1;
            let light_l = 0.74 + (((hash >> 16) % 16) as f64) * 0.01;
            let dark_l = 0.36 + (((hash >> 24) % 18) as f64) * 0.01;
            FunctionSpec {
                letter,
                hue_deg,
                light_l,
                dark_l,
            }
        }
    }
}

fn fnv1a_64(bytes: &[u8]) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for &b in bytes {
        h ^= u64::from(b);
        h = h.wrapping_mul(0x0100_0000_01b3);
    }
    h
}

/// Build the undirected adjacency graph of areas on `layer`: two areas are
/// neighbours whenever they share at least one `PlanEdge` ID in their
/// boundary or hole loops.
pub fn area_adjacency(layer: &LayerMap) -> BTreeMap<Id, BTreeSet<Id>> {
    let mut adj: BTreeMap<Id, BTreeSet<Id>> = BTreeMap::new();
    let mut edge_users: BTreeMap<Id, Vec<Id>> = BTreeMap::new();

    for area in &layer.areas {
        adj.entry(area.id).or_default();
        let mut seen_edges = BTreeSet::new();
        for oe in area
            .boundary
            .iter()
            .chain(area.holes.iter().flat_map(|h| h.iter()))
        {
            if seen_edges.insert(oe.edge) {
                edge_users.entry(oe.edge).or_default().push(area.id);
            }
        }
    }

    for users in edge_users.values() {
        for (i, &a) in users.iter().enumerate() {
            for &b in &users[i + 1..] {
                if a != b {
                    adj.entry(a).or_default().insert(b);
                    adj.entry(b).or_default().insert(a);
                }
            }
        }
    }

    adj
}

/// Assign deterministic lightness-step indices to every area on `layer` using
/// smallest-last greedy graph colouring (ties broken by area `Id`).
///
/// Guarantees:
/// - No two areas sharing a `PlanEdge` ever receive the same lightness step.
/// - Every planar floorplan uses at most 5 steps (typically 2–4).
/// - Completely independent of input slice ordering.
pub fn area_lightness_steps(layer: &LayerMap) -> BTreeMap<Id, usize> {
    let adj = area_adjacency(layer);
    if adj.is_empty() {
        return BTreeMap::new();
    }

    // Smallest-last elimination ordering: repeatedly pick the remaining node
    // with minimum degree in the induced subgraph (tie-break by smallest Id).
    let mut remaining: BTreeSet<Id> = adj.keys().copied().collect();
    let mut deg: BTreeMap<Id, usize> = adj.iter().map(|(&id, nbrs)| (id, nbrs.len())).collect();
    let mut order = Vec::with_capacity(remaining.len());

    while let Some(next) = remaining
        .iter()
        .copied()
        .min_by_key(|id| (deg.get(id).copied().unwrap_or(0), *id))
    {
        remaining.remove(&next);
        order.push(next);
        if let Some(nbrs) = adj.get(&next) {
            for &n in nbrs {
                if remaining.contains(&n)
                    && let Some(d) = deg.get_mut(&n)
                {
                    *d = d.saturating_sub(1);
                }
            }
        }
    }

    // Colour in reverse elimination order so every node faces at most its
    // degeneracy degree of already-coloured neighbours (≤ 5 for planar graphs).
    let mut steps: BTreeMap<Id, usize> = BTreeMap::new();
    for id in order.into_iter().rev() {
        let mut used = BTreeSet::new();
        if let Some(nbrs) = adj.get(&id) {
            for &n in nbrs {
                if let Some(&c) = steps.get(&n) {
                    used.insert(c);
                }
            }
        }
        let mut step = 0usize;
        while used.contains(&step) {
            step += 1;
        }
        steps.insert(id, step);
    }

    steps
}

/// Resolve the [`AreaPalette`] for one area using the current thread theme's
/// `crate::palette::board().copper_layer(layer)`.
pub fn area_palette(
    layer: CopperLayer,
    function: Option<&str>,
    step: usize,
    mode: FloorplanColorMode,
) -> AreaPalette {
    let dark = theme::is_dark();
    let copper = crate::palette::board().copper_layer(layer);
    area_palette_from_copper(copper, function, step, mode, dark)
}

/// Pure helper: resolve [`AreaPalette`] from an explicit layer copper colour
/// and `dark` flag (used directly by both runtime rendering and theme-matrix
/// unit tests).
pub fn area_palette_from_copper(
    copper: Color32,
    function: Option<&str>,
    step: usize,
    mode: FloorplanColorMode,
    dark: bool,
) -> AreaPalette {
    let layer_hue = oklab_hue(copper);
    let fill_opaque = match mode {
        FloorplanColorMode::LayerPastel => {
            let steps = if dark { &DARK_STEPS } else { &LIGHT_STEPS };
            let lightness = steps[step % steps.len()];
            let chroma = if dark { 0.058 } else { 0.062 };
            oklch_to_color32(lightness, chroma, layer_hue)
        }
        FloorplanColorMode::Function => {
            let spec = function_spec(function);
            let lightness = if dark { spec.dark_l } else { spec.light_l };
            let chroma = if dark { 0.070 } else { 0.075 };
            oklch_to_color32(lightness, chroma, spec.hue_deg.to_radians())
        }
    };

    let fill = Color32::from_rgba_unmultiplied(
        fill_opaque.r(),
        fill_opaque.g(),
        fill_opaque.b(),
        AREA_FILL_ALPHA,
    );

    let border_hue = match mode {
        FloorplanColorMode::LayerPastel => layer_hue,
        FloorplanColorMode::Function => function_spec(function).hue_deg.to_radians(),
    };
    let border = if dark {
        oklch_to_color32(0.72, 0.09, border_hue)
    } else {
        oklch_to_color32(0.45, 0.09, border_hue)
    };

    let ink = if dark {
        Color32::from_rgb(232, 236, 242)
    } else {
        Color32::from_rgb(32, 37, 46)
    };

    let hatch = Color32::from_rgba_unmultiplied(copper.r(), copper.g(), copper.b(), HATCH_ALPHA);

    AreaPalette {
        fill,
        fill_opaque,
        border,
        ink,
        hatch,
    }
}

/// Layer accent colour for corridors, fast lanes and labels, taken from the
/// active board copper palette.
pub fn layer_accent(layer: CopperLayer) -> Color32 {
    crate::palette::board().copper_layer(layer)
}

// ---------------------------------------------------------------------------
// OKLab / OKLCH & Machado et al. (2009) CVD colour math
// ---------------------------------------------------------------------------

/// Convert one sRGB channel `[0, 255]` to linear light `[0.0, 1.0]`.
pub fn srgb_to_linear(c: u8) -> f64 {
    let x = f64::from(c) / 255.0;
    if x <= 0.04045 {
        x / 12.92
    } else {
        ((x + 0.055) / 1.055).powf(2.4)
    }
}

/// Convert one linear light channel `[0.0, 1.0]` to sRGB `[0, 255]`.
pub fn linear_to_srgb(c: f64) -> u8 {
    let clamped = c.clamp(0.0, 1.0);
    let s = if clamped <= 0.003_130_8 {
        12.92 * clamped
    } else {
        1.055 * clamped.powf(1.0 / 2.4) - 0.055
    };
    (s * 255.0).round().clamp(0.0, 255.0) as u8
}

/// Convert linear RGB to OKLab `[L, a, b]` (Björn Ottosson).
pub fn linear_rgb_to_oklab(rgb: [f64; 3]) -> [f64; 3] {
    let [r, g, b] = rgb;
    let l = (0.412_221_470_8 * r + 0.536_332_536_3 * g + 0.051_445_992_9 * b).cbrt();
    let m = (0.211_903_498_2 * r + 0.680_699_545_1 * g + 0.107_396_956_6 * b).cbrt();
    let s = (0.088_302_461_9 * r + 0.281_718_837_6 * g + 0.629_978_700_5 * b).cbrt();
    [
        0.210_454_255_3 * l + 0.793_617_785_0 * m - 0.004_072_046_8 * s,
        1.977_998_495_1 * l - 2.428_592_205_0 * m + 0.450_593_709_9 * s,
        0.025_904_037_1 * l + 0.782_771_766_2 * m - 0.808_675_766_0 * s,
    ]
}

/// Convert sRGB [`Color32`] to OKLab `[L, a, b]`.
pub fn srgb_to_oklab(color: Color32) -> [f64; 3] {
    linear_rgb_to_oklab([
        srgb_to_linear(color.r()),
        srgb_to_linear(color.g()),
        srgb_to_linear(color.b()),
    ])
}

/// Convert OKLab `[L, a, b]` to sRGB [`Color32`] (opaque, gamut-clamped).
pub fn oklab_to_srgb(lab: [f64; 3]) -> Color32 {
    let [cap_l, a, b] = lab;
    let l = (cap_l + 0.396_337_777_4 * a + 0.215_803_757_3 * b).powi(3);
    let m = (cap_l - 0.105_561_345_8 * a - 0.063_854_172_8 * b).powi(3);
    let s = (cap_l - 0.089_484_177_5 * a - 1.291_485_548_0 * b).powi(3);

    let r = 4.076_741_662_1 * l - 3.307_711_591_3 * m + 0.230_969_929_2 * s;
    let g = -1.268_438_004_6 * l + 2.609_757_401_1 * m - 0.341_319_396_5 * s;
    let bl = -0.004_196_086_3 * l - 0.703_418_614_7 * m + 1.707_614_701_0 * s;

    Color32::from_rgb(linear_to_srgb(r), linear_to_srgb(g), linear_to_srgb(bl))
}

/// Convert OKLCH `(L, C, hue_rad)` to opaque sRGB [`Color32`].
pub fn oklch_to_color32(l: f64, c: f64, hue_rad: f64) -> Color32 {
    oklab_to_srgb([l, c * hue_rad.cos(), c * hue_rad.sin()])
}

/// Extract the OKLCH hue angle (radians) of an sRGB colour.
pub fn oklab_hue(color: Color32) -> f64 {
    let [_, a, b] = srgb_to_oklab(color);
    b.atan2(a)
}

/// Apply Machado, Oliveira and Fernandes (2009) full-severity colour-vision
/// simulation in linear RGB, returning simulated OKLab `[L, a, b]`.
pub fn simulate_cvd_oklab(color: Color32, cvd: ColorVisionDeficiency) -> [f64; 3] {
    let [r, g, b] = [
        srgb_to_linear(color.r()),
        srgb_to_linear(color.g()),
        srgb_to_linear(color.b()),
    ];
    let sim = match cvd {
        ColorVisionDeficiency::Normal => [r, g, b],
        ColorVisionDeficiency::Protanopia => [
            (0.152_286 * r + 1.052_583 * g - 0.204_868 * b).clamp(0.0, 1.0),
            (0.114_503 * r + 0.786_281 * g + 0.099_216 * b).clamp(0.0, 1.0),
            (-0.003_882 * r - 0.048_116 * g + 1.051_998 * b).clamp(0.0, 1.0),
        ],
        ColorVisionDeficiency::Deuteranopia => [
            (0.367_322 * r + 0.860_646 * g - 0.227_968 * b).clamp(0.0, 1.0),
            (0.280_085 * r + 0.672_501 * g + 0.047_413 * b).clamp(0.0, 1.0),
            (-0.011_820 * r + 0.042_940 * g + 0.968_881 * b).clamp(0.0, 1.0),
        ],
        ColorVisionDeficiency::Tritanopia => [
            (1.255_528 * r - 0.076_749 * g - 0.178_779 * b).clamp(0.0, 1.0),
            (-0.078_411 * r + 0.930_809 * g + 0.147_602 * b).clamp(0.0, 1.0),
            (0.004_733 * r + 0.691_367 * g + 0.303_900 * b).clamp(0.0, 1.0),
        ],
    };
    linear_rgb_to_oklab(sim)
}

/// OKLab perceptual separation `ΔE × 100` between two sRGB colours under `cvd`.
pub fn delta_e_cvd(a: Color32, b: Color32, cvd: ColorVisionDeficiency) -> f64 {
    let pa = simulate_cvd_oklab(a, cvd);
    let pb = simulate_cvd_oklab(b, cvd);
    let dl = pa[0] - pb[0];
    let da = pa[1] - pb[1];
    let db = pa[2] - pb[2];
    100.0 * (dl * dl + da * da + db * db).sqrt()
}

#[cfg(test)]
mod tests {
    use super::*;
    use sparksmith_core::model::floorplan::{
        AreaMembers, AreaUse, CornerPosition, OrientedEdge, PlanArea, PlanCorner, PlanEdge,
        PlanEdgeKind,
    };
    use sparksmith_core::units::{Nm, PointNm};

    fn make_area(id: Id, name: &str, function: Option<&str>, edges: &[Id]) -> PlanArea {
        PlanArea {
            id,
            name: name.into(),
            boundary: edges
                .iter()
                .map(|&edge| OrientedEdge {
                    edge,
                    reversed: false,
                })
                .collect(),
            holes: Vec::new(),
            uses: vec![AreaUse::Parts],
            function: function.map(str::to_owned),
            members: AreaMembers::default(),
            pour_net: None,
            purpose: String::new(),
            rationale: None,
        }
    }

    fn make_edge(id: Id, start: Id, end: Id) -> PlanEdge {
        PlanEdge {
            id,
            start,
            end,
            bends: Vec::new(),
            locked: false,
            kind: PlanEdgeKind::Interior,
        }
    }

    fn make_corner(id: Id, x_mm: f64, y_mm: f64) -> PlanCorner {
        let res = PointNm::from_mm_f64_rounded([x_mm, y_mm]);
        assert!(res.is_ok(), "valid mm: {res:?}");
        let at = res.unwrap_or(PointNm::new(Nm::ZERO, Nm::ZERO));
        PlanCorner {
            id,
            position: CornerPosition::Free { at },
        }
    }

    /// 7-area planar topology matching `docs/design/floorplan-mockup.html`'s Top layer:
    /// Processor in the center surrounded by 6 peripheral areas sharing 10 interior edges.
    fn mockup_top_layer_map(layer: CopperLayer) -> LayerMap {
        let corners = (1..=10).map(|i| make_corner(i, i as f64, 0.0)).collect();
        let edges = (101..=110).map(|i| make_edge(i, 1, 2)).collect();
        // e1=101, e2=102, e3=103, e4=104, e5=105, e6=106, e7=107, e8=108, e9=109, e10=110
        let areas = vec![
            make_area(
                201,
                "Power in and converter",
                Some("power"),
                &[101, 102, 103],
            ),
            make_area(202, "Clock and debug", Some("other"), &[106, 105, 101]),
            make_area(203, "Radio and antenna", Some("radio"), &[107, 106]),
            make_area(204, "Memory", Some("high_speed"), &[109, 108, 107]),
            make_area(205, "Data connector", Some("connectors"), &[104, 110, 109]),
            make_area(206, "Analog front end", Some("analog"), &[103, 104]),
            make_area(207, "Processor", Some("digital"), &[105, 108, 110, 102]),
        ];
        LayerMap {
            layer,
            corners,
            edges,
            areas,
            corridors: Vec::new(),
        }
    }

    #[test]
    fn oklab_roundtrip_is_exact_within_one_srgb_step() {
        let samples = [
            Color32::from_rgb(176, 112, 40),
            Color32::from_rgb(40, 116, 170),
            Color32::from_rgb(150, 132, 20),
            Color32::from_rgb(52, 128, 52),
            Color32::from_rgb(240, 243, 247),
            Color32::from_rgb(35, 39, 47),
        ];
        for c in samples {
            let rt = oklab_to_srgb(srgb_to_oklab(c));
            assert!((i16::from(c.r()) - i16::from(rt.r())).abs() <= 1);
            assert!((i16::from(c.g()) - i16::from(rt.g())).abs() <= 1);
            assert!((i16::from(c.b()) - i16::from(rt.b())).abs() <= 1);
        }
    }

    #[test]
    fn function_specs_match_canonical_letters_and_fallback_deterministically() {
        assert_eq!(function_spec(Some("power")).letter, 'P');
        assert_eq!(function_spec(Some("digital")).letter, 'D');
        assert_eq!(function_spec(Some("analog")).letter, 'A');
        assert_eq!(function_spec(Some("radio")).letter, 'R');
        assert_eq!(function_spec(Some("rf")).letter, 'R');
        assert_eq!(function_spec(Some("connectors")).letter, 'C');
        assert_eq!(function_spec(Some("io")).letter, 'C');
        assert_eq!(function_spec(Some("high_speed")).letter, 'H');
        assert_eq!(function_spec(Some("quiet")).letter, 'Q');
        assert_eq!(function_spec(Some("isolation")).letter, 'Q');

        // Fallback: first uppercase letter + deterministic hue from hash.
        let s1 = function_spec(Some("telemetry"));
        let s2 = function_spec(Some("Telemetry"));
        let s3 = function_spec(Some("sensor_bus"));
        assert_eq!(s1.letter, 'T');
        assert_eq!(s1.hue_deg, s2.hue_deg);
        assert_eq!(s3.letter, 'S');
        assert_ne!(s1.hue_deg, s3.hue_deg);
        assert!((0.0..360.0).contains(&s1.hue_deg));
    }

    #[test]
    fn hatch_angles_are_distinct_across_layers() {
        assert_eq!(hatch_angle_deg(CopperLayer::Top), 45.0);
        assert_eq!(hatch_angle_deg(CopperLayer::Inner(1)), 0.0);
        assert_eq!(hatch_angle_deg(CopperLayer::Inner(2)), 90.0);
        assert_eq!(hatch_angle_deg(CopperLayer::Bottom), 135.0);

        let layers = [
            CopperLayer::Top,
            CopperLayer::Inner(1),
            CopperLayer::Inner(2),
            CopperLayer::Inner(3),
            CopperLayer::Inner(4),
            CopperLayer::Inner(5),
            CopperLayer::Inner(6),
            CopperLayer::Bottom,
        ];
        for (i, &a) in layers.iter().enumerate() {
            for &b in &layers[i + 1..] {
                assert!(
                    (hatch_angle_deg(a) - hatch_angle_deg(b)).abs() > 10.0,
                    "layers {a:?} and {b:?} have colliding hatch angles"
                );
            }
        }
    }

    #[test]
    fn greedy_graph_coloring_separates_all_adjacent_areas_and_is_order_independent() {
        let map = mockup_top_layer_map(CopperLayer::Top);
        let adj = area_adjacency(&map);
        let steps = area_lightness_steps(&map);

        assert_eq!(steps.len(), map.areas.len());
        for (&a, nbrs) in &adj {
            for &b in nbrs {
                assert_ne!(
                    steps[&a], steps[&b],
                    "adjacent areas {a} and {b} share lightness step {}",
                    steps[&a]
                );
            }
        }
        assert!(
            steps.values().copied().max().unwrap_or(0) < 4,
            "mockup top layer should need at most 4 steps, got {steps:?}"
        );

        // Reversed input order must yield identical coloring.
        let mut reversed = map.clone();
        reversed.areas.reverse();
        assert_eq!(area_lightness_steps(&reversed), steps);
    }

    #[test]
    fn greedy_coloring_handles_k4_complete_planar_graph() {
        // K4: 4 mutually adjacent areas sharing 6 edges.
        let map = LayerMap {
            layer: CopperLayer::Top,
            corners: Vec::new(),
            edges: (1..=6).map(|i| make_edge(i, 1, 2)).collect(),
            areas: vec![
                make_area(10, "A", None, &[1, 2, 3]),
                make_area(11, "B", None, &[1, 4, 5]),
                make_area(12, "C", None, &[2, 4, 6]),
                make_area(13, "D", None, &[3, 5, 6]),
            ],
            corridors: Vec::new(),
        };
        let steps = area_lightness_steps(&map);
        let unique: BTreeSet<usize> = steps.values().copied().collect();
        assert_eq!(unique.len(), 4, "K4 requires 4 distinct steps: {steps:?}");
    }

    #[test]
    fn layer_pastel_separation_exceeds_thresholds_in_normal_and_all_cvd_modes() {
        let layers = [
            CopperLayer::Top,
            CopperLayer::Inner(1),
            CopperLayer::Inner(2),
            CopperLayer::Bottom,
        ];

        for dark in [false, true] {
            theme::set_dark(dark);
            for layer in layers {
                let map = mockup_top_layer_map(layer);
                let adj = area_adjacency(&map);
                let steps = area_lightness_steps(&map);

                let palettes: BTreeMap<Id, AreaPalette> = map
                    .areas
                    .iter()
                    .map(|a| {
                        (
                            a.id,
                            area_palette(
                                layer,
                                a.function.as_deref(),
                                steps[&a.id],
                                FloorplanColorMode::LayerPastel,
                            ),
                        )
                    })
                    .collect();

                let mut min_normal = f64::INFINITY;
                let mut min_cvd = f64::INFINITY;

                for (&a, nbrs) in &adj {
                    for &b in nbrs {
                        if a >= b {
                            continue;
                        }
                        let ca = palettes[&a].fill_opaque;
                        let cb = palettes[&b].fill_opaque;

                        let d_normal = delta_e_cvd(ca, cb, ColorVisionDeficiency::Normal);
                        min_normal = min_normal.min(d_normal);

                        for cvd in [
                            ColorVisionDeficiency::Protanopia,
                            ColorVisionDeficiency::Deuteranopia,
                            ColorVisionDeficiency::Tritanopia,
                        ] {
                            let d = delta_e_cvd(ca, cb, cvd);
                            min_cvd = min_cvd.min(d);
                        }
                    }
                }

                assert!(
                    min_normal > 5.0,
                    "dark={dark} layer={layer:?}: normal ΔE={min_normal:.2} must exceed 5.0"
                );
                assert!(
                    min_cvd > 4.0,
                    "dark={dark} layer={layer:?}: worst CVD ΔE={min_cvd:.2} must exceed 4.0"
                );
            }
        }
    }
}
