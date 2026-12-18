//! A package's shape as the reserved filters `pins:`, `pitch:` and `body:`
//! test it, read from the package's own data: its lead contacts (else its
//! terminals) and its envelope.
use super::Term;
use super::query::{BODY_TOLERANCE_MM, PITCH_TOLERANCE_MM};
use crate::library::PackageDefinition;
use crate::units::NM_PER_MM;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

/// A package's shape: what `pins:`, `pitch:` and `body:` test.
#[derive(Clone, Copy, Debug, Serialize, Deserialize, JsonSchema, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct PackageShape {
    /// Lead contacts, else terminals.
    pub pins: u32,
    /// The least distance between two lead contacts, in mm; `None` for a
    /// package with fewer than two.
    #[serde(default)]
    pub pitch: Option<f64>,
    /// The envelope's length, width and height in mm.
    #[serde(default)]
    pub body: Option<[f64; 3]>,
}

impl PackageShape {
    /// The shape of `package`; `None` for a package with no terminals.
    pub fn of(package: &PackageDefinition) -> Option<Self> {
        let count = if package.leads.is_empty() {
            package.terminals.len()
        } else {
            package.leads.len()
        };
        let pins = u32::try_from(count).ok().filter(|n| *n > 0)?;
        let leads = &package.leads;
        let mut min_nm: Option<u128> = None;
        for (k, a) in leads.iter().enumerate() {
            for b in &leads[k + 1..] {
                let dx = i128::from(a.contact.x_nm.get()) - i128::from(b.contact.x_nm.get());
                let dy = i128::from(a.contact.y_nm.get()) - i128::from(b.contact.y_nm.get());
                if dx == 0 && dy == 0 {
                    continue;
                }
                let dist_nm = if dx == 0 || dy == 0 {
                    dx.unsigned_abs().max(dy.unsigned_abs())
                } else {
                    (dx as f64).hypot(dy as f64).round() as u128
                };
                if dist_nm > 0 && min_nm.is_none_or(|p| dist_nm < p) {
                    min_nm = Some(dist_nm);
                }
            }
        }
        let pitch = min_nm.map(|nm| (nm as f64) / (NM_PER_MM as f64));
        let body = package.envelope_valid().then(|| package.envelope());
        Some(Self { pins, pitch, body })
    }

    /// Whether the shape meets a `pins:`, `pitch:` or `body:` term; other
    /// terms are not shape terms and are met.
    pub fn meets(&self, term: &Term) -> bool {
        match term {
            Term::Pins { op, count } => {
                op.holds_within(f64::from(self.pins), f64::from(*count), 0.0)
            }
            Term::Pitch { op, mm } => self
                .pitch
                .is_some_and(|p| op.holds_within(p, *mm, PITCH_TOLERANCE_MM)),
            Term::Body { size } => self.body.is_some_and(|[l, w, h]| {
                let near = |a: f64, b: f64| (a - b).abs() <= BODY_TOLERANCE_MM;
                let plane = match size.as_slice() {
                    [a, b, ..] => (near(l, *a) && near(w, *b)) || (near(l, *b) && near(w, *a)),
                    _ => false,
                };
                plane && size.get(2).is_none_or(|z| near(h, *z))
            }),
            _ => true,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ids::PackageTerminalId;
    use crate::library::{PackageLead, PackageTerminal};
    use crate::units::{Nm, PointNm};

    fn package_with_leads(coords_nm: &[(i64, i64)]) -> PackageDefinition {
        let mut package = PackageDefinition::default();
        for (i, &(x, y)) in coords_nm.iter().enumerate() {
            let id = PackageTerminalId((i + 1) as u32);
            package.terminals.push(PackageTerminal {
                id,
                designation: (i + 1).to_string(),
            });
            package.leads.push(PackageLead {
                terminal: id,
                contact: PointNm::new(Nm::const_new(x), Nm::const_new(y)),
            });
        }
        package
    }

    #[test]
    fn centered_1x10_header_pitch_is_exact_2_54_mm() {
        // Centered 1x10 2.54 mm pin header: -11.43 mm .. +11.43 mm in 2.54 mm steps.
        // Previously, converting to f64 before subtracting yielded
        // 11.43_f64 - 8.89_f64 = 2.5399999999999991 < 2.54.
        let coords: Vec<(i64, i64)> = (0..10).map(|i| (-11_430_000 + i * 2_540_000, 0)).collect();
        assert_eq!(coords.first().copied(), Some((-11_430_000, 0)));
        assert_eq!(coords.last().copied(), Some((11_430_000, 0)));

        let package = package_with_leads(&coords);
        let shape = PackageShape::of(&package);
        assert_eq!(
            shape,
            Some(PackageShape {
                pins: 10,
                pitch: Some(2.54),
                body: None,
            })
        );
    }

    #[test]
    fn coincident_leads_are_skipped_and_diagonal_pitch_rounds_in_nm() {
        // Duplicate lead at origin is ignored; 3-4-5 diagonal is exact 0.5 mm.
        let package = package_with_leads(&[(0, 0), (0, 0), (300_000, 400_000)]);
        let shape = PackageShape::of(&package);
        assert_eq!(shape.and_then(|s| s.pitch), Some(0.5));
    }
}
