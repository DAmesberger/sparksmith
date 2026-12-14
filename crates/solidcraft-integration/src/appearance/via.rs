//! A board via's display layers: a tented side's mask dome, and the dark
//! bore an open side shows. An open side's finished ring and mask opening
//! are an ordinary [`super::Land`] ([`super::ViaMark::lands`]).
use super::{
    BORE_GAP_MM, BORE_SHADOW_MM, Board, DOME_STEPS, Region, VIA_SEGMENTS, ViaMark, circle, push,
    slab,
};
use crate::Result;
use crate::geom::prelude::*;
use crate::geom::{Mesh, Vec3};
use crate::material::BodyKind;
use crate::scene::Geometry;
use crate::stack::PROUD_MM;
use sparksmith_core::{CopperLayer, Layer};

/// Maximum depth the open-via dark bore plug is recessed below the laminate
/// face (mm), exposing the upper plated barrel throat to reflections and GTAO.
const THROAT_RECESS_MAX_MM: f64 = 0.16;
/// Thickness of the recessed dark bore shadow disc inside an open via (mm).
const BORE_DISC_THICK_MM: f64 = 0.005;
/// Width and height of the 45° plated annular chamfer at an open via lip (mm).
const VIA_LIP_CHAMFER_MM: f64 = 0.022;
/// Maximum plated throat sleeve thickness (mm), keeping the open drill throat
/// well within finished-drill clearance even on thick HASL finishes.
const VIA_THROAT_SLEEVE_MAX_MM: f64 = 0.0055;

/// How far below the laminate face an open via's dark bore plug is recessed on
/// `side`, staying safely clear of the first inner copper plane so inner tracks
/// ending at the via centre remain behind the dark bore.
pub(super) fn throat_recess(board: &Board, side: Layer) -> f64 {
    let laminate = (board.z(Layer::Top, 0.0) - board.z(Layer::Bottom, 0.0)).abs();
    let outer_dielectric = board
        .stack
        .outer_dielectric(side)
        .and_then(|idx| board.stack.dielectrics().get(idx))
        .map(|([lo, hi], _)| (hi - lo).abs())
        .unwrap_or(laminate);
    THROAT_RECESS_MAX_MM
        .min(outer_dielectric * 0.55)
        .min(laminate * 0.35)
        .max(0.015)
}

/// Plated annular ring for an open, uncapped via on `side` (built at origin for
/// instancing): top annular land, 45° annular bore-lip chamfer catching rim
/// highlights, and an upper plated cylindrical throat sleeve descending to the
/// recessed dark bore plug.
pub(super) fn finish_ring(board: &Board, via: &ViaMark, side: Layer) -> Option<Mesh> {
    if via.capped || via.covered(board, side) {
        return None;
    }
    let finish = board.stack.finish_mm();
    let copper = board.copper(side);
    let r_bore = via.bore();
    let sleeve_t = finish.min(VIA_THROAT_SLEEVE_MAX_MM);
    let r_inner = r_bore - sleeve_t;
    let r_outer_sleeve = r_bore - BORE_GAP_MM * 0.5;
    let ring_out = via.diameter / 2.0 + finish;
    if r_inner <= 0.01 || r_outer_sleeve <= r_inner + 1e-5 || ring_out <= r_bore + 0.015 {
        return None;
    }
    let chamfer = VIA_LIP_CHAMFER_MM
        .min((ring_out - r_bore) * 0.35)
        .min(copper + finish * 0.5)
        .max(0.004);
    let r_chamfer_out = (r_bore + chamfer).min(ring_out - 0.005);
    let recess = throat_recess(board, side);
    let h_top = copper + finish;
    let h_chamfer_low = h_top - chamfer;
    let h_bottom_ring = finish;
    let h_throat_end = -recess + BORE_GAP_MM;

    // Closed CCW profile in (r, h) — each segment gets sharp per-face normals
    // for crisp flat/cylindrical/45°-bevel specular response.
    let segs: [([f64; 2], [f64; 2], [f64; 2]); 7] = [
        // 1. Top annular ring (+z)
        ([r_chamfer_out, h_top], [ring_out, h_top], [0.0, 1.0]),
        // 2. Outer cylindrical wall (+r)
        ([ring_out, h_top], [ring_out, h_bottom_ring], [1.0, 0.0]),
        // 3. Underside of ring (-z, strictly above laminate/copper bottom)
        (
            [ring_out, h_bottom_ring],
            [r_outer_sleeve, h_bottom_ring],
            [0.0, -1.0],
        ),
        // 4. Outer backing wall of plated throat (+r, hidden inside copper barrel)
        (
            [r_outer_sleeve, h_bottom_ring],
            [r_outer_sleeve, h_throat_end],
            [1.0, 0.0],
        ),
        // 5. Lower lip of plated throat (-z, clear of recessed ViaBore plug)
        (
            [r_outer_sleeve, h_throat_end],
            [r_inner, h_throat_end],
            [0.0, -1.0],
        ),
        // 6. Visible inner plated barrel throat wall (-r)
        (
            [r_inner, h_throat_end],
            [r_inner, h_chamfer_low],
            [-1.0, 0.0],
        ),
        // 7. 45° annular opening chamfer (-r, +z)
        (
            [r_inner, h_chamfer_low],
            [r_chamfer_out, h_top],
            [
                -std::f64::consts::FRAC_1_SQRT_2,
                std::f64::consts::FRAC_1_SQRT_2,
            ],
        ),
    ];

    let down = side == Layer::Bottom;
    let sz = if down { -1.0 } else { 1.0 };
    let z = |h: f64| board.z(side, h);
    let mut mesh = Mesh::default();
    let dir = |k: usize| {
        let a = std::f64::consts::TAU * (k % VIA_SEGMENTS) as f64 / VIA_SEGMENTS as f64;
        (a.cos(), a.sin())
    };
    let n_seg = u32::try_from(VIA_SEGMENTS).unwrap_or(u32::MAX);
    for (face_id, (a, b, nr)) in segs.into_iter().enumerate() {
        let base = u32::try_from(mesh.positions.len()).unwrap_or(u32::MAX);
        for [r, h] in [a, b] {
            for k in 0..VIA_SEGMENTS {
                let (c, s) = dir(k);
                let norm = Vec3::new(nr[0] * c, nr[0] * s, nr[1] * sz)
                    .normalized()
                    .unwrap_or(Vec3::new(0.0, 0.0, sz));
                mesh.positions
                    .push(Vec3::new(via.at[0] + r * c, via.at[1] + r * s, z(h)));
                mesh.normals.push(norm);
            }
        }
        let face = u32::try_from(face_id).unwrap_or(0);
        for k in 0..n_seg {
            let k1 = (k + 1) % n_seg;
            let a0 = base + k;
            let a1 = base + k1;
            let b0 = base + n_seg + k;
            let b1 = base + n_seg + k1;
            // Winding so normals point outward along (nr[0]*radial, nr[1]*sz).
            let (t0, t1) = if down {
                ([a0, b1, b0], [a0, a1, b1])
            } else {
                ([a0, b0, b1], [a0, b1, a1])
            };
            mesh.triangles.push(t0);
            mesh.tri_face.push(face);
            mesh.triangles.push(t1);
            mesh.tri_face.push(face);
        }
    }
    Some(mesh)
}

/// The dome a tented side shows and the bore shadow of an open one.
pub(super) fn via_layers(out: &mut Vec<Geometry>, board: &Board, via: &ViaMark) -> Result<()> {
    for side in [Layer::Top, Layer::Bottom] {
        if via.covered(board, side) {
            push(
                out,
                Some(board),
                BodyKind::MaskCap,
                Some(via.pick),
                Some(CopperLayer::from(side)),
                dome(board, via, side),
            )?;
        }
    }
    let open = |side| !via.covered(board, side);
    if !(open(Layer::Top) || open(Layer::Bottom)) || via.bore() <= BORE_GAP_MM + BORE_SHADOW_MM {
        return Ok(());
    }
    // Recess the dark bore tube below each open face by `throat_recess`,
    // leaving the upper plated barrel throat exposed to GTAO and reflections;
    // a tented side's dome closes the drill at its board face.
    let reach = |side: Layer| {
        if open(side) {
            board.z(side, -throat_recess(board, side))
        } else {
            board.z(side, 0.0)
        }
    };
    let z_low = reach(Layer::Bottom);
    let z_high = reach(Layer::Top);
    let outer = via.bore() - BORE_GAP_MM;
    let region = Region {
        fills: vec![circle(via.at, outer)],
        cuts: vec![circle(via.at, outer - BORE_SHADOW_MM)],
    };
    push(
        out,
        Some(board),
        BodyKind::ViaBore,
        Some(via.pick),
        None,
        slab(&region, z_low.min(z_high), z_low.max(z_high), f64::MAX),
    )?;
    // Seen into an open side, the deeper drill is dark: a recessed shadow disc
    // `throat_recess` below the laminate face blocks bright inner copper at
    // the via centre while letting studio light and GTAO reveal the plated
    // barrel depth above it.
    for side in [Layer::Top, Layer::Bottom].into_iter().filter(|s| open(*s)) {
        let recess = throat_recess(board, side);
        let (z0, z1) = board.span(side, -recess - BORE_DISC_THICK_MM, -recess);
        push(
            out,
            Some(board),
            BodyKind::ViaBore,
            Some(via.pick),
            None,
            slab(
                &Region {
                    fills: vec![circle(via.at, via.bore() - BORE_GAP_MM)],
                    cuts: vec![],
                },
                z0,
                z1,
                f64::MAX,
            ),
        )?;
    }
    Ok(())
}

/// The mask's height above a side's board face at radius `r` from a tented
/// via's centre: sagging a little over the drill, standing over the ring as
/// a mask cap over copper does, and sloping smoothly down into the flat
/// mask beyond it.
fn tent_height(board: &Board, via: &ViaMark, side: Layer, r: f64) -> f64 {
    let crown = board.crown(side);
    let sizes = &board.stack.looks().appearance;
    let sag = sizes
        .tent_sag_mm
        .value
        .min(board.stack.mask_mm() - PROUD_MM);
    let ring = via.diameter / 2.0;
    let bore = via.bore().max(0.0);
    if r < bore && bore > 0.0 {
        let t = r / bore;
        crown - sag * (1.0 - t * t)
    } else if r <= ring {
        crown
    } else {
        // Ends just under the mask's top, so the dome rises out of it.
        let foot = board.stack.mask_laminate_mm() - PROUD_MM;
        let t = ((r - ring) / sizes.tent_skirt_mm.value).clamp(0.0, 1.0);
        let ease = 0.5 + 0.5 * (std::f64::consts::PI * t).cos();
        foot + (crown - foot) * ease
    }
}

/// A tented side's dome: a closed solid of revolution over the via, its
/// top following [`tent_height`], its floor on the board face.
fn dome(board: &Board, via: &ViaMark, side: Layer) -> Mesh {
    let ring = via.diameter / 2.0;
    let bore = via.bore().max(0.0);
    let skirt = board.stack.looks().appearance.tent_skirt_mm.value;
    let outer = ring + skirt;
    // Radii across the dome: through the drill, the ring and the skirt.
    let mut radii: Vec<f64> = Vec::new();
    for k in 1..=DOME_STEPS {
        radii.push(bore * k as f64 / DOME_STEPS as f64);
    }
    radii.push(ring);
    for k in 1..=2 * DOME_STEPS {
        radii.push(ring + skirt * k as f64 / (2 * DOME_STEPS) as f64);
    }
    radii.retain(|r| *r > 1e-6);
    radii.dedup_by(|a, b| (*a - *b).abs() < 1e-6);
    let down = side == Layer::Bottom;
    let z = |h: f64| board.z(side, h);
    let sz = if down { -1.0 } else { 1.0 };
    let mut mesh = Mesh::default();
    let vertex = |mesh: &mut Mesh, p: Vec3, n: Vec3| -> u32 {
        mesh.positions.push(p);
        mesh.normals.push(n);
        u32::try_from(mesh.positions.len() - 1).unwrap_or(u32::MAX)
    };
    // Faces are wound for the top side; the bottom's mirror reverses them.
    let tri = |mesh: &mut Mesh, a: u32, b: u32, c: u32, face: u32| {
        mesh.triangles
            .push(if down { [a, c, b] } else { [a, b, c] });
        mesh.tri_face.push(face);
    };
    let dir = |k: usize| {
        let a = std::f64::consts::TAU * (k % VIA_SEGMENTS) as f64 / VIA_SEGMENTS as f64;
        (a.cos(), a.sin())
    };
    let slope = |r: f64| {
        let e = 1e-5;
        (tent_height(board, via, side, r + e) - tent_height(board, via, side, (r - e).max(0.0)))
            / (r + e - (r - e).max(0.0))
    };
    // Top: a centre vertex and one ring of vertices per radius.
    let centre = vertex(
        &mut mesh,
        Vec3::new(via.at[0], via.at[1], z(tent_height(board, via, side, 0.0))),
        Vec3::new(0.0, 0.0, sz),
    );
    let mut rings: Vec<u32> = Vec::with_capacity(radii.len());
    for &r in &radii {
        let h = tent_height(board, via, side, r);
        let m = slope(r);
        let first = u32::try_from(mesh.positions.len()).unwrap_or(u32::MAX);
        for k in 0..VIA_SEGMENTS {
            let (c, s) = dir(k);
            let n = Vec3::new(-m * c, -m * s, sz)
                .normalized()
                .unwrap_or(Vec3::Z);
            vertex(
                &mut mesh,
                Vec3::new(via.at[0] + r * c, via.at[1] + r * s, z(h)),
                n,
            );
        }
        rings.push(first);
    }
    let segments = u32::try_from(VIA_SEGMENTS).unwrap_or(u32::MAX);
    let at = |first: u32, k: u32| first + k % segments;
    if let Some(&first) = rings.first() {
        for k in 0..segments {
            tri(&mut mesh, centre, at(first, k), at(first, k + 1), 0);
        }
    }
    for w in rings.windows(2) {
        let (a, b) = (w[0], w[1]);
        for k in 0..segments {
            tri(&mut mesh, at(a, k), at(b, k), at(b, k + 1), 0);
            tri(&mut mesh, at(a, k), at(b, k + 1), at(a, k + 1), 0);
        }
    }
    // The outer wall, from the board face up to the skirt's foot.
    let foot = tent_height(board, via, side, outer);
    let (wall_low, wall_high) = (
        u32::try_from(mesh.positions.len()).unwrap_or(u32::MAX),
        u32::try_from(mesh.positions.len() + VIA_SEGMENTS).unwrap_or(u32::MAX),
    );
    for h in [0.0, foot] {
        for k in 0..VIA_SEGMENTS {
            let (c, s) = dir(k);
            vertex(
                &mut mesh,
                Vec3::new(via.at[0] + outer * c, via.at[1] + outer * s, z(h)),
                Vec3::new(c, s, 0.0),
            );
        }
    }
    for k in 0..segments {
        tri(
            &mut mesh,
            at(wall_low, k),
            at(wall_low, k + 1),
            at(wall_high, k + 1),
            1,
        );
        tri(
            &mut mesh,
            at(wall_low, k),
            at(wall_high, k + 1),
            at(wall_high, k),
            1,
        );
    }
    // The floor on the board face.
    let floor_centre = vertex(
        &mut mesh,
        Vec3::new(via.at[0], via.at[1], z(0.0)),
        Vec3::new(0.0, 0.0, -sz),
    );
    let floor = u32::try_from(mesh.positions.len()).unwrap_or(u32::MAX);
    for k in 0..VIA_SEGMENTS {
        let (c, s) = dir(k);
        vertex(
            &mut mesh,
            Vec3::new(via.at[0] + outer * c, via.at[1] + outer * s, z(0.0)),
            Vec3::new(0.0, 0.0, -sz),
        );
    }
    for k in 0..segments {
        tri(&mut mesh, floor_centre, at(floor, k + 1), at(floor, k), 2);
    }
    mesh
}

#[cfg(test)]
mod tests {
    use super::*;
    use sparksmith_core::Fabrication;

    fn board() -> Result<Board> {
        Ok(Board {
            width: 10.0,
            depth: 10.0,
            shape: None,
            stack: crate::stack::Stack::standard()?,
            fabrication: Fabrication::default(),
        })
    }

    fn via(tented: bool) -> ViaMark {
        ViaMark {
            pick: 7,
            at: [5.0, 5.0],
            drill: 0.3,
            diameter: 0.6,
            tenting: if tented {
                sparksmith_core::ViaTenting::Both
            } else {
                sparksmith_core::ViaTenting::None
            },
            capped: false,
            mask_opening: 0.7,
        }
    }

    /// Red when a capped via still shows a hole: in its finished land, as a
    /// dark bore, or as a sag in its mask dome.
    #[test]
    fn a_capped_via_shows_no_hole() -> Result<()> {
        let _context = crate::looks::test_context().map(|c| c.enter());
        let board = board()?;
        let capped = |tented| ViaMark {
            capped: true,
            ..via(tented)
        };
        let mut out = Vec::new();
        via_layers(&mut out, &board, &capped(false))?;
        assert!(out.is_empty(), "no bore");
        let lands = capped(false).lands(&board);
        assert_eq!(lands.len(), 2);
        assert!(lands.iter().all(|l| l.bore.is_none()));
        let height = |v: &ViaMark| tent_height(&board, v, Layer::Top, 0.0);
        assert!(height(&capped(true)) > height(&via(true)));
        assert_eq!(height(&capped(true)), board.crown(Layer::Top));
        Ok(())
    }

    #[test]
    fn a_tented_via_shows_a_closed_mask_dome_on_each_side() -> Result<()> {
        let _context = crate::looks::test_context().map(|c| c.enter());
        let board = board()?;
        let mut out = Vec::new();
        via_layers(&mut out, &board, &via(true))?;
        assert_eq!(out.len(), 2, "two domes, no bore");
        for (dome, side) in out.iter().zip([Layer::Top, Layer::Bottom]) {
            assert_eq!(dome.kind, BodyKind::MaskCap);
            assert_eq!(dome.layer, Some(CopperLayer::from(side)));
            assert_eq!(dome.item, Some(7));
            // It covers the ring and its skirt, above the copper's crown.
            let crown = 0.035 + sparksmith_core::Stackup::default().mask_nm.to_mm_f64();
            // The shipped tent skirt.
            let r = 0.3 + 0.08;
            assert!((dome.max[0] - dome.min[0] - 2.0 * r).abs() < 1e-6);
            let (top, face) = match side {
                Layer::Top => (
                    dome.max[2],
                    sparksmith_core::Stackup::default().laminate_mm(),
                ),
                Layer::Bottom => (-dome.min[2], 0.0),
            };
            assert!((top - face - crown).abs() < 1e-9, "{side:?}: {top}");
            // A solid of revolution: about the disc's area times its mean
            // height, and outward (positive volume).
            assert!(dome.volume() > 0.0);
            assert!(dome.volume() < std::f64::consts::PI * r * r * crown);
            // Sagging over the drill: lower at the centre than over the ring.
            let h0 = tent_height(&board, &via(true), side, 0.0);
            let h1 = tent_height(&board, &via(true), side, 0.25);
            assert!(h0 < h1 && (h1 - crown).abs() < 1e-12);
            // Its foot sinks into the flat mask.
            assert!(tent_height(&board, &via(true), side, r) < board.stack.mask_laminate_mm());
        }
        Ok(())
    }

    #[test]
    fn an_open_via_shows_a_dark_bore_and_lands_with_mask_openings() -> Result<()> {
        let _context = crate::looks::test_context().map(|c| c.enter());
        let board = board()?;
        let open = via(false);
        let mut out = Vec::new();
        via_layers(&mut out, &board, &open)?;
        // The shadow tube, then a dark disc across the drill on each side.
        assert_eq!(out.len(), 3);
        for disc in &out[1..] {
            assert_eq!(disc.kind, BodyKind::ViaBore);
            assert!(disc.max[2] - disc.min[2] < 0.01);
        }
        let bore = &out[0];
        assert_eq!(bore.kind, BodyKind::ViaBore);
        assert!(bore.kind.is_appearance());
        // Recessed inside the barrel below each open copper face, exposing
        // the upper plated barrel throat instead of capping flush at the pad.
        let top_recess = throat_recess(&board, Layer::Top);
        let bot_recess = throat_recess(&board, Layer::Bottom);
        let laminate = sparksmith_core::Stackup::default().laminate_mm();
        assert!(
            (bore.min[2] - bot_recess).abs() < 1e-9
                && (bore.max[2] - (laminate - top_recess)).abs() < 1e-9,
            "bore span [{}, {}] vs recessed [{}, {}]",
            bore.min[2],
            bore.max[2],
            bot_recess,
            laminate - top_recess,
        );
        // Each open-side shadow disc sits recessed below the laminate face.
        let top_disc = &out[1];
        assert!(top_disc.max[2] < laminate - 0.05);
        assert!(bore.max[0] - bore.min[0] < 2.0 * open.bore());
        // Open via finish ring carries a 45° annular chamfer and plated throat.
        let ring = finish_ring(&board, &open, Layer::Top)
            .ok_or_else(|| crate::Error::Invalid("open via finish ring".into()))?;
        let mut ring_geom = Vec::new();
        push(
            &mut ring_geom,
            Some(&board),
            BodyKind::PadFinish,
            None,
            None,
            ring,
        )?;
        assert_eq!(ring_geom.len(), 1);
        assert!(ring_geom[0].volume() > 0.0);
        assert!(
            ring_geom[0]
                .mesh
                .normals
                .iter()
                .any(|n| n.z > 0.5 && n.z < 0.85),
            "open via ring has 45° annular opening chamfer normals"
        );
        assert!(
            ring_geom[0]
                .mesh
                .positions
                .iter()
                .any(|p| p.z < laminate - 0.05),
            "open via ring descends into plated throat"
        );
        let lands = open.lands(&board);
        assert_eq!(lands.len(), 2);
        for land in &lands {
            assert_eq!(land.pick, Some(7));
            assert!(land.copper.is_some() && land.bore.is_some());
            assert_eq!(land.openings.len(), 1);
        }
        // Tented on top only when the bottom has no mask.
        let half = Board {
            stack: crate::stack::Stack::of(
                &sparksmith_core::Stackup {
                    mask_bottom: false,
                    ..sparksmith_core::Stackup::default()
                },
                board.fabrication.pad_finish,
            )?,
            ..board.clone()
        };
        let mut out = Vec::new();
        via_layers(&mut out, &half, &via(true))?;
        let kinds: Vec<_> = out.iter().map(|g| (g.kind, g.layer)).collect();
        assert_eq!(
            kinds,
            [
                (BodyKind::MaskCap, Some(CopperLayer::Top)),
                (BodyKind::ViaBore, None),
                (BodyKind::ViaBore, None)
            ]
        );
        assert!(
            (out[1].max[2] - sparksmith_core::Stackup::default().laminate_mm()).abs() < 1e-9,
            "closed by the dome"
        );
        assert_eq!(via(true).lands(&half).len(), 1);
        Ok(())
    }
}
