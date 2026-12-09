//! A body's physical look lowered into a static, typed PCB material record for
//! Sparksmith's PCB studio renderer: base colour, metalness, roughness, IOR,
//! clear coat, and one of the 5 fixed procedural patterns (`Pattern::None`,
//! `Weave`, `MaskPeel`, `MaskPeelOverWeave`, `Silkscreen`). Display only: never
//! saved.
//!
//! Every value is packed into a fixed uniform record so all looks of every
//! pattern shade through precompiled static shaders without runtime node-graph
//! lowering or dynamic shader compilation.
use crate::Result;
use crate::material::{Detail, Pattern};
use solidcraft_viewport::surface::OpaqueSurface;

/// The 5 fixed procedural PCB surface patterns supported by Sparksmith's
/// realistic studio renderer.
pub type PcbMaterialPattern = Pattern;

/// A look lowered for the renderer: its static pattern, clamped strength,
/// packed uniform words, and validated base surface.
#[derive(Clone, Debug, PartialEq)]
pub struct LoweredLook {
    pub pattern: PcbMaterialPattern,
    pub base_color: [f32; 3],
    pub metallic: f32,
    pub roughness: f32,
    pub ior: f32,
    pub coat_weight: f32,
    pub coat_roughness: f32,
    pub coat_ior: f32,
    pub strength: f32,
    pub surface: OpaqueSurface,
}

impl LoweredLook {
    /// Pack into 3 `vec4<f32>`s (48 bytes) for the PCB shader's material table:
    /// - `[0]`: `(base.r, base.g, base.b, metallic)`
    /// - `[1]`: `(roughness, ior, coat_weight, coat_roughness)`
    /// - `[2]`: `(coat_ior, strength, pattern_id as f32, 0.0)`
    pub fn uniform_f32(&self) -> [f32; 12] {
        [
            self.base_color[0],
            self.base_color[1],
            self.base_color[2],
            self.metallic,
            self.roughness,
            self.ior,
            self.coat_weight,
            self.coat_roughness,
            self.coat_ior,
            self.strength,
            f32::from(self.pattern_id()),
            0.0,
        ]
    }

    /// Stable numeric pattern discriminant matching `pcb.wgsl`.
    pub fn pattern_id(&self) -> u8 {
        match self.pattern {
            Pattern::None => 0,
            Pattern::Weave => 1,
            Pattern::MaskPeel => 2,
            Pattern::MaskPeelOverWeave => 3,
            Pattern::Silkscreen => 4,
        }
    }
}

/// A look's identity as exact values: equal keys draw the same.
pub type LookKey = (u8, [u64; 11]);

/// The identity of `surface` with `detail`.
pub fn look_key(surface: OpaqueSurface, detail: Detail) -> LookKey {
    let b = surface.base_color();
    let (cw, cr, ci) = surface
        .clear_coat()
        .map_or((0.0, 1.0, 1.0), |c| (c.weight(), c.roughness(), c.ior()));
    (
        detail.pattern as u8,
        [
            b.x,
            b.y,
            b.z,
            surface.metallic(),
            surface.roughness(),
            surface.dielectric_ior(),
            cw,
            cr,
            ci,
            detail.strength,
            0.0,
        ]
        .map(f64::to_bits),
    )
}

/// The orange peel's relief (mm): a gloss mask's lacquer waves a few
/// tenths of a micrometre over millimetres, so the studio's lights mirror in
/// it with crisp, gently rippled edges.
pub const PEEL_RELIEF_MM: f32 = 0.0015;

/// Silkscreen ink's grain: its albedo swing at full strength and its relief
/// (mm). Printed epoxy ink is a flat, even film at board scale.
pub const SILK_SWING: f32 = 0.12;
pub const SILK_RELIEF_MM: f32 = 0.0005;

/// Lower `surface` and `detail` into a static [`LoweredLook`].
pub fn lower_look(surface: OpaqueSurface, detail: Detail) -> Result<LoweredLook> {
    let strength = if detail.strength.is_finite() {
        detail.strength.clamp(0.0, 1.0)
    } else {
        0.0
    };
    let b = surface.base_color();
    let (cw, cr, ci) = surface
        .clear_coat()
        .map_or((0.0, 1.0, 1.0), |c| (c.weight(), c.roughness(), c.ior()));
    Ok(LoweredLook {
        pattern: detail.pattern,
        base_color: [b.x as f32, b.y as f32, b.z as f32],
        metallic: surface.metallic() as f32,
        roughness: surface.roughness() as f32,
        ior: surface.dielectric_ior() as f32,
        coat_weight: cw as f32,
        coat_roughness: cr as f32,
        coat_ior: ci as f32,
        strength: strength as f32,
        surface,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::material::{BodyKind, Pattern, detail, material};
    use sparksmith_core::Fabrication;
    use std::collections::HashSet;

    #[test]
    fn every_body_kind_s_look_lowers_and_keeps_its_base_response() -> Result<()> {
        let _context = crate::looks::test_context().map(|c| c.enter());
        let fabrication = Fabrication::default();
        for kind in BodyKind::ALL {
            let look = material(kind, &fabrication, &crate::stack::Stack::standard()?).surface()?;
            let d = detail(kind, &fabrication, crate::looks::get()?);
            let lowered = lower_look(look, d)?;
            let got = lowered.surface;
            assert_eq!(got.metallic(), look.metallic(), "{kind:?}");
            assert_eq!(got.roughness(), look.roughness(), "{kind:?}");
            assert_eq!(
                got.clear_coat().map(|c| c.weight()),
                look.clear_coat().map(|c| c.weight()),
                "{kind:?}"
            );
            let (a, b) = (got.base_color(), look.base_color());
            for (x, y) in [(a.x, b.x), (a.y, b.y), (a.z, b.z)] {
                assert!((x - y).abs() < 1e-3, "{kind:?}: base {x} against {y}");
            }
            let packed = lowered.uniform_f32();
            assert!(packed.iter().all(|v| v.is_finite()), "{kind:?}");
        }
        Ok(())
    }

    #[test]
    fn looks_of_one_pattern_share_a_pattern_id() -> Result<()> {
        let _context = crate::looks::test_context().map(|c| c.enter());
        let fabrication = Fabrication::default();
        let mut ids = HashSet::new();
        let mut patterns = HashSet::new();
        for kind in BodyKind::ALL {
            let d = detail(kind, &fabrication, crate::looks::get()?);
            patterns.insert(d.pattern);
            ids.insert(
                lower_look(
                    material(kind, &fabrication, &crate::stack::Stack::standard()?).surface()?,
                    d,
                )?
                .pattern_id(),
            );
        }
        assert!(patterns.contains(&Pattern::None));
        assert_eq!(ids.len(), patterns.len());
        Ok(())
    }
}
