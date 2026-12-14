//! Display-only stackup bands at the routed board edge: mask lips, each
//! copper foil as a thin bright line and each dielectric as a band with its
//! glass weave, per `Project::stackup`, so the board reads as a sectioned
//! real board. Never saved; the native substrate stays one physical body.
//!
//! Each band is a thin frame standing [`PROUD_MM`] proud of the
//! routed faces (foils and mask lips also as far inside them, where the
//! laminate hides it; dielectric bands start at the face, so none lies on
//! the laminate's top or bottom):
//! the four sides of a rectangular board, or a sketched board's solved
//! outline and every cutout and slot. The
//! dielectric bands are split around the inner foils, so no two bands share
//! a face. An outer foil's line sits on the laminate face with its mask
//! lip over it, as a section through a plane under the mask shows them.
use crate::Result;
use crate::appearance::{self, Board, Region, slab};
use crate::geom::Mesh;
use crate::material::{BodyKind, Detail, Pattern};
use crate::scene::Geometry;
use crate::stack::PROUD_MM;
use sparksmith_core::library::offset_polygon;
use sparksmith_core::{CopperLayer, DielectricKind, GlassStyle, Layer, Point, Stackup};

/// Copper lines stand a little prouder than the dielectric beside them.
const COPPER_PROUD_SHARE: f64 = 1.5;
/// Thinner band pieces than this are left out.
const MIN_BAND_MM: f64 = 1e-4;
/// Width and height of the 45° display-only chamfer along top and bottom PCB
/// perimeter edges, mm.
pub const EDGE_CHAMFER_MM: f64 = 0.06;
/// The perimeter chamfer's outer toe stands just proud of the stackup edge
/// bands (`COPPER_PROUD_SHARE * PROUD_MM`) so it cleanly breaks the sharp 90°
/// corner without z-fighting.
const CHAMFER_PROUD_MM: f64 = 2.0 * PROUD_MM;

/// How strongly a glass style's weave shows at the edge (est.): the
/// coarse, heavy 7628 yarns most, the fine 106 least; prepreg's resin-rich
/// plies show their fabric fainter than a core's. 2313 and 3313 lie between
/// 1080 and 2116; glass no source names shows no weave.
pub fn weave_strength(kind: DielectricKind, glass: GlassStyle) -> f64 {
    let style = match glass {
        GlassStyle::Style7628 => 1.0,
        GlassStyle::Style2116 => 0.8,
        GlassStyle::Style2313 | GlassStyle::Style3313 => 0.7,
        GlassStyle::Style1080 => 0.6,
        GlassStyle::Style106 => 0.45,
        GlassStyle::Unspecified => 0.0,
    };
    match kind {
        DielectricKind::Core | DielectricKind::Stiffener => style,
        DielectricKind::Prepreg => 0.75 * style,
        DielectricKind::FlexCore | DielectricKind::Coverlay | DielectricKind::Adhesive => 0.0,
    }
}

/// The glass weave a dielectric of `kind` and `glass` shows, on its
/// slab's faces and its band at the edge alike ([`weave_strength`]).
pub fn laminate_detail(kind: DielectricKind, glass: GlassStyle) -> Detail {
    Detail {
        pattern: Pattern::Weave,
        strength: weave_strength(kind, glass),
    }
}

/// One band of the edge: what it shows and its z range.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Band {
    Dielectric(usize),
    Copper(CopperLayer),
    Mask(Layer),
}

/// The edge bands of `stackup` around `board`'s outline:
/// [`crate::material::BodyKind::EdgeDielectric`] and
/// [`crate::material::BodyKind::EdgeCopper`] geometries, the copper lines
/// carrying their `layer`, and the mask lips as mask caps on their side.
pub fn bands(stackup: &Stackup, board: &Board) -> Result<Vec<Geometry>> {
    let mut out = Vec::new();
    for (band, z0, z1) in layout(stackup, board) {
        if z1 - z0 < MIN_BAND_MM {
            continue;
        }
        let (kind, layer, proud) = match band {
            Band::Dielectric(_) => (BodyKind::EdgeDielectric, None, PROUD_MM),
            Band::Copper(layer) => (
                BodyKind::EdgeCopper,
                Some(layer),
                COPPER_PROUD_SHARE * PROUD_MM,
            ),
            Band::Mask(side) => (BodyKind::MaskCap, Some(CopperLayer::from(side)), PROUD_MM),
        };
        // A dielectric band starts at the routed face rather than inside
        // it: a strip inside would lie on the laminate's top or bottom
        // face, facing the same way, and flicker against it (z-fighting).
        // Foils and mask lips stand off those faces and keep their inner
        // strip.
        let inside = match band {
            Band::Dielectric(_) => 0.0,
            _ => proud,
        };
        let mut mesh = Mesh::default();
        for region in frames(board, proud, inside) {
            append(&mut mesh, slab(&region, z0, z1, f64::MAX));
        }
        let before = out.len();
        appearance::push(&mut out, Some(board), kind, None, layer, mesh)?;
        let Some(geometry) = out.get_mut(before) else {
            continue;
        };
        // A band and a foil's line go with the dielectric they lie in, so
        // peeling it takes its slice of the edge with it.
        match band {
            Band::Dielectric(index) => {
                geometry.dielectric = Some(index);
                if let Some(d) = stackup.dielectrics.get(index) {
                    geometry.detail = laminate_detail(d.kind, d.glass);
                }
            }
            Band::Copper(layer) => geometry.dielectric = board.stack.dielectric_of(layer),
            Band::Mask(_) => {}
        }
    }
    Ok(out)
}

/// Display-only `0.06 mm` 45° perimeter edge chamfers along the board's top
/// and bottom outer edges, catching a subtle continuous rim highlight without
/// altering the physical `.solidcraft` board body or stackup band layout.
pub fn perimeter_chamfers(stackup: &Stackup, board: &Board) -> Result<Vec<Geometry>> {
    let mut out = Vec::new();
    let laminate = (board.z(Layer::Top, 0.0) - board.z(Layer::Bottom, 0.0)).abs();
    let chamfer = EDGE_CHAMFER_MM.min(laminate * 0.25);
    if chamfer < MIN_BAND_MM {
        return Ok(out);
    }
    let outer: Vec<Point> = match &board.shape {
        Some(shape) => shape.outer.clone(),
        None => vec![
            [0.0, 0.0],
            [board.width, 0.0],
            [board.width, board.depth],
            [0.0, board.depth],
        ],
    };
    let (Some(outer_lip), Some(inner_lip)) = (
        offset_polygon(&outer, CHAMFER_PROUD_MM),
        offset_polygon(&outer, -chamfer),
    ) else {
        return Ok(out);
    };
    if outer_lip.len() < 3 || outer_lip.len() != inner_lip.len() {
        return Ok(out);
    }
    for side in [Layer::Bottom, Layer::Top] {
        let masked = board.mask(side);
        let rim_h = if masked { board.crown(side) } else { 0.0 };
        let z_high = board.z(side, rim_h);
        let z_low = board.z(side, rim_h - chamfer);
        let mesh = chamfer_ribbon(&inner_lip, &outer_lip, z_high, z_low, side == Layer::Bottom);
        if mesh.triangles.is_empty() {
            continue;
        }
        let (kind, layer) = if masked {
            (BodyKind::MaskCap, Some(CopperLayer::from(side)))
        } else {
            (BodyKind::EdgeDielectric, None)
        };
        let before = out.len();
        appearance::push(&mut out, Some(board), kind, None, layer, mesh)?;
        if !masked
            && let Some(geometry) = out.get_mut(before)
            && let Some(idx) = board.stack.outer_dielectric(side)
        {
            geometry.dielectric = Some(idx);
            if let Some(d) = stackup.dielectrics.get(idx) {
                geometry.detail = laminate_detail(d.kind, d.glass);
            }
        }
    }
    Ok(out)
}

/// Merge each side's `0.06 mm` 45° perimeter chamfer ribbon into its matching
/// edge lip band in `edge_bands` (keeping one `MaskCap` lip per masked side
/// and avoiding extra display geometry objects per board).
pub fn merge_perimeter_chamfers(
    stackup: &Stackup,
    board: &Board,
    edge_bands: &mut Vec<Geometry>,
) -> Result<()> {
    for chamfer in perimeter_chamfers(stackup, board)? {
        if let Some(target) = edge_bands.iter_mut().find(|g| {
            g.kind == chamfer.kind && g.layer == chamfer.layer && g.dielectric == chamfer.dielectric
        }) {
            let mut merged = (*target.mesh).clone();
            append(&mut merged, std::sync::Arc::unwrap_or_clone(chamfer.mesh));
            target.mesh = std::sync::Arc::new(merged);
            for k in 0..3 {
                target.min[k] = target.min[k].min(chamfer.min[k]);
                target.max[k] = target.max[k].max(chamfer.max[k]);
            }
        } else {
            edge_bands.push(chamfer);
        }
    }
    Ok(())
}

/// A closed triangular-section 45° bevel ribbon running around a CCW loop
/// pair `(inner, outer)` from `z_high` (at `inner`) down to `z_low` (at
/// `outer`), with outward 45° bevel normals on the sloped rim face.
fn chamfer_ribbon(inner: &[Point], outer: &[Point], z_high: f64, z_low: f64, bottom: bool) -> Mesh {
    use crate::geom::Vec3;
    use crate::geom::prelude::*;

    let n = inner.len();
    let mut mesh = Mesh::default();
    if n < 3 || outer.len() != n {
        return mesh;
    }
    let sz = if bottom { -1.0 } else { 1.0 };
    let push_v = |mesh: &mut Mesh, p: Vec3, norm: Vec3| -> u32 {
        mesh.positions.push(p);
        mesh.normals.push(norm);
        u32::try_from(mesh.positions.len() - 1).unwrap_or(u32::MAX)
    };
    let push_tri = |mesh: &mut Mesh, a: u32, b: u32, c: u32, face: u32| {
        mesh.triangles
            .push(if bottom { [a, c, b] } else { [a, b, c] });
        mesh.tri_face.push(face);
    };
    for i in 0..n {
        let j = (i + 1) % n;
        let (ai, bi) = (inner[i], inner[j]);
        let (ao, bo) = (outer[i], outer[j]);
        let dx = bo[0] - ao[0];
        let dy = bo[1] - ao[1];
        let len = dx.hypot(dy);
        if len < 1e-9 {
            continue;
        }
        // CCW loop: outward right-hand normal in XY is (dy, -dx) / len.
        let out_xy = [dy / len, -dx / len];
        let bevel_n = Vec3::new(out_xy[0], out_xy[1], sz)
            .normalized()
            .unwrap_or(Vec3::new(0.0, 0.0, sz));
        let inner_n = Vec3::new(-out_xy[0], -out_xy[1], 0.0);
        let back_n = Vec3::new(0.0, 0.0, -sz);

        let p_ih_a = Vec3::new(ai[0], ai[1], z_high);
        let p_ih_b = Vec3::new(bi[0], bi[1], z_high);
        let p_ol_a = Vec3::new(ao[0], ao[1], z_low);
        let p_ol_b = Vec3::new(bo[0], bo[1], z_low);
        let p_il_a = Vec3::new(ai[0], ai[1], z_low);
        let p_il_b = Vec3::new(bi[0], bi[1], z_low);

        // 1. Sloped 45° chamfer face (inner-high -> outer-low).
        let v0 = push_v(&mut mesh, p_ol_a, bevel_n);
        let v1 = push_v(&mut mesh, p_ol_b, bevel_n);
        let v2 = push_v(&mut mesh, p_ih_b, bevel_n);
        let v3 = push_v(&mut mesh, p_ih_a, bevel_n);
        push_tri(&mut mesh, v0, v1, v2, 0);
        push_tri(&mut mesh, v0, v2, v3, 0);

        // 2. Inner backing wall (inner-high -> inner-low) closing the prism.
        let w0 = push_v(&mut mesh, p_ih_a, inner_n);
        let w1 = push_v(&mut mesh, p_ih_b, inner_n);
        let w2 = push_v(&mut mesh, p_il_b, inner_n);
        let w3 = push_v(&mut mesh, p_il_a, inner_n);
        push_tri(&mut mesh, w0, w1, w2, 1);
        push_tri(&mut mesh, w0, w2, w3, 1);

        // 3. Underside closing face (inner-low -> outer-low).
        let b0 = push_v(&mut mesh, p_il_a, back_n);
        let b1 = push_v(&mut mesh, p_il_b, back_n);
        let b2 = push_v(&mut mesh, p_ol_b, back_n);
        let b3 = push_v(&mut mesh, p_ol_a, back_n);
        push_tri(&mut mesh, b0, b1, b2, 2);
        push_tri(&mut mesh, b0, b2, b3, 2);
    }
    mesh
}

/// Frames from `inside` within each routed edge to `proud` outside it:
/// the board outline (`board_size`'s rectangle, or a sketched board's
/// solved outer outline) and each cutout and slot of a sketched board.
fn frames(board: &Board, proud: f64, inside: f64) -> Vec<Region> {
    let Some(shape) = &board.shape else {
        let rect = |grow: f64| -> Vec<Point> {
            vec![
                [-grow, -grow],
                [board.width + grow, -grow],
                [board.width + grow, board.depth + grow],
                [-grow, board.depth + grow],
            ]
        };
        return vec![Region {
            fills: vec![rect(proud)],
            cuts: vec![rect(-inside)],
        }];
    };
    std::iter::once(&shape.outer)
        .chain(&shape.cutouts)
        .filter_map(|edge| {
            Some(Region {
                fills: vec![offset_polygon(edge, proud)?],
                cuts: vec![if inside > 0.0 {
                    offset_polygon(edge, -inside)?
                } else {
                    edge.clone()
                }],
            })
        })
        .collect()
}

/// `more` appended to `mesh`, its vertices and faces renumbered after
/// `mesh`'s.
fn append(mesh: &mut Mesh, more: Mesh) {
    let base = u32::try_from(mesh.positions.len()).unwrap_or(u32::MAX);
    let face = mesh.tri_face.iter().copied().max().map_or(0, |f| f + 1);
    mesh.positions.extend(more.positions);
    mesh.normals.extend(more.normals);
    mesh.triangles.extend(
        more.triangles
            .into_iter()
            .map(|t| t.map(|v| v.saturating_add(base))),
    );
    mesh.tri_face
        .extend(more.tri_face.into_iter().map(|f| f.saturating_add(face)));
}

/// The bands bottom to top with their z ranges.
fn layout(stackup: &Stackup, board: &Board) -> Vec<(Band, f64, f64)> {
    let mut out = Vec::new();
    let foils: Vec<(CopperLayer, f64, f64)> = stackup
        .layers()
        .into_iter()
        .filter_map(|l| stackup.copper_span(l).map(|(a, b)| (l, a, b)))
        .collect();
    for side in [Layer::Bottom, Layer::Top] {
        if !board.mask(side) {
            continue;
        }
        let (z0, z1) = board.span(side, board.copper(side), board.crown(side));
        out.push((Band::Mask(side), z0, z1));
    }
    for (layer, z0, z1) in &foils {
        out.push((Band::Copper(*layer), *z0, *z1));
    }
    // Each dielectric, less any foil band inside it (the foils lie between
    // the dielectrics, `Stackup::copper_span`, so none is).
    for index in 0..stackup.dielectrics.len() {
        let Some((low, high)) = stackup.dielectric_span(index) else {
            continue;
        };
        let mut from = low;
        let mut inside: Vec<(f64, f64)> = foils
            .iter()
            .filter(|(l, _, _)| l.side().is_none())
            .map(|(_, a, b)| (a.max(low), b.min(high)))
            .filter(|(a, b)| b > a)
            .collect();
        inside.sort_by(|a, b| a.0.total_cmp(&b.0));
        for (a, b) in inside {
            out.push((Band::Dielectric(index), from, a));
            from = from.max(b);
        }
        out.push((Band::Dielectric(index), from, high));
    }
    out.sort_by(|a, b| a.1.total_cmp(&b.1));
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use sparksmith_core::Fabrication;

    fn board(stackup: &Stackup) -> Result<Board> {
        Ok(Board {
            width: 20.0,
            depth: 10.0,
            shape: None,
            stack: crate::stack::Stack::of(stackup, Fabrication::default().pad_finish)?,
            fabrication: Fabrication::default(),
        })
    }

    #[test]
    fn a_four_layer_edge_shows_every_foil_dielectric_and_mask_lip_without_overlap() -> Result<()> {
        let _context = crate::looks::test_context().map(|c| c.enter());
        let stackup = Stackup::preset(4).map_err(|e| crate::Error::Invalid(e.to_string()))?;
        let board = board(&stackup)?;
        let bands = bands(&stackup, &board)?;
        let copper: Vec<Option<CopperLayer>> = bands
            .iter()
            .filter(|g| g.kind == BodyKind::EdgeCopper)
            .map(|g| g.layer)
            .collect();
        assert_eq!(copper.len(), 4);
        for layer in stackup.layers() {
            assert!(copper.contains(&Some(layer)), "{layer:?}");
        }
        let lips = bands.iter().filter(|g| g.kind == BodyKind::MaskCap).count();
        assert_eq!(lips, 2);
        let dielectric: Vec<&Geometry> = bands
            .iter()
            .filter(|g| g.kind == BodyKind::EdgeDielectric)
            .collect();
        // Two prepregs and the core, the inner foils between them.
        assert!(dielectric.len() >= 3);
        for g in &dielectric {
            assert_eq!(g.detail.pattern, Pattern::Weave);
            assert!(g.layer.is_none());
            assert!(g.detail.strength > 0.0 && g.detail.strength <= 1.0);
        }
        // The bands tile the section from the bottom lip to the top lip,
        // never overlapping.
        let mut spans: Vec<(f64, f64)> = bands.iter().map(|g| (g.min[2], g.max[2])).collect();
        spans.sort_by(|a, b| a.0.total_cmp(&b.0));
        for w in spans.windows(2) {
            assert!(w[1].0 >= w[0].1 - 1e-9, "{w:?}");
            assert!((w[1].0 - w[0].1).abs() < 1e-9, "a gap: {w:?}");
        }
        let low = spans.first().map_or(0.0, |s| s.0);
        let high = spans.last().map_or(0.0, |s| s.1);
        let cap = 0.035 + stackup.mask_nm.to_mm_f64();
        assert!((low + cap).abs() < 1e-9);
        assert!((high - (stackup.laminate_mm() + cap)).abs() < 1e-9);
        // Each band hugs the routed edge, just proud of it.
        for g in &bands {
            assert!(g.min[0] < 0.0 && g.min[0] > -0.01);
            assert!(g.max[1] > 10.0 && g.max[1] < 10.01);
            // A thin frame: far less than the slab it would be if filled.
            let filled = 20.0 * 10.0 * (g.max[2] - g.min[2]);
            assert!(g.volume() < filled / 100.0, "{:?}", g.kind);
        }
        Ok(())
    }

    /// The edge follows any count: every foil of a 24-layer stackup has
    /// its band, and the bands tile the section without gaps.
    #[test]
    fn a_many_layer_edge_shows_every_foil_and_tiles_the_section() -> Result<()> {
        let _context = crate::looks::test_context().map(|c| c.enter());
        let stackup = Stackup::preset(24).map_err(|e| crate::Error::Invalid(e.to_string()))?;
        let bands = bands(&stackup, &board(&stackup)?)?;
        let copper: Vec<Option<CopperLayer>> = bands
            .iter()
            .filter(|g| g.kind == BodyKind::EdgeCopper)
            .map(|g| g.layer)
            .collect();
        assert_eq!(copper.len(), 24);
        for layer in stackup.layers() {
            assert!(copper.contains(&Some(layer)), "{layer:?}");
        }
        let mut spans: Vec<(f64, f64)> = bands.iter().map(|g| (g.min[2], g.max[2])).collect();
        spans.sort_by(|a, b| a.0.total_cmp(&b.0));
        for w in spans.windows(2) {
            assert!((w[1].0 - w[0].1).abs() < 1e-9, "a gap or overlap: {w:?}");
        }
        Ok(())
    }

    #[test]
    fn coarse_core_glass_shows_its_weave_more_than_fine_prepreg() {
        let core = weave_strength(DielectricKind::Core, GlassStyle::Style7628);
        let prepreg = weave_strength(DielectricKind::Prepreg, GlassStyle::Style2116);
        let fine = weave_strength(DielectricKind::Prepreg, GlassStyle::Style106);
        assert!(core > prepreg && prepreg > fine && fine > 0.0);
        assert_eq!(core, 1.0);
    }

    #[test]
    fn a_board_without_mask_shows_no_lips() -> Result<()> {
        let _context = crate::looks::test_context().map(|c| c.enter());
        let stackup = Stackup {
            mask_top: false,
            mask_bottom: false,
            ..Stackup::default()
        };
        let bands = bands(&stackup, &board(&stackup)?)?;
        assert!(bands.iter().all(|g| g.kind != BodyKind::MaskCap));
        assert_eq!(
            bands
                .iter()
                .filter(|g| g.kind == BodyKind::EdgeDielectric)
                .count(),
            1
        );
        Ok(())
    }

    #[test]
    fn perimeter_chamfers_build_beveled_top_and_bottom_rims() -> Result<()> {
        let _context = crate::looks::test_context().map(|c| c.enter());
        let stackup = Stackup::preset(4).map_err(|e| crate::Error::Invalid(e.to_string()))?;
        let board = board(&stackup)?;
        let chamfers = perimeter_chamfers(&stackup, &board)?;
        assert_eq!(chamfers.len(), 2, "bottom and top perimeter chamfers");
        for (g, side) in chamfers.iter().zip([Layer::Bottom, Layer::Top]) {
            assert_eq!(g.kind, BodyKind::MaskCap);
            assert_eq!(g.layer, Some(CopperLayer::from(side)));
            assert!(g.volume() > 0.0, "closed outward chamfer ribbon");
            assert!(
                g.mesh
                    .normals
                    .iter()
                    .any(|n| n.z.abs() > 0.5 && n.z.abs() < 0.85),
                "bevel face carries ~45° rim normals"
            );
            assert!(
                (g.max[2] - g.min[2] - EDGE_CHAMFER_MM).abs() < 1e-6,
                "chamfer height matches EDGE_CHAMFER_MM"
            );
        }
        Ok(())
    }
}
