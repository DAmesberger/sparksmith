//! A designer's sourced current table. No curve or formula ships in the program.
use crate::diagnostics::{Error, Result};
use crate::units::Nm;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

/// Result of querying a designer's [`CurrentRule`] for the minimum copper trace
/// width required to carry a branch current without fabricating builtin tables
/// (`no-builtin-data`).
#[derive(Clone, Debug, PartialEq)]
pub enum ThermalWidthLookup {
    /// Verified strictly against a tabulated point in the user/profile
    /// [`CurrentTable`] at the declared temperature rise (never interpolated or
    /// extrapolated).
    Verified {
        required_width_nm: Nm,
        required_area_um2: u64,
        rise_c: f64,
        source: String,
    },
    /// No user or profile [`CurrentTable`] is configured.
    UnverifiedMissingTable,
    /// A [`CurrentTable`] is configured, but no allowed temperature rise
    /// (`rise_c`) is selected.
    UnverifiedMissingRise,
    /// The requested current exceeds the highest tabulated point at `rise_c`
    /// (or no rows exist at `rise_c`).
    UnverifiedExceedsTable {
        rise_c: f64,
        max_table_amperes: Option<f64>,
    },
    /// Non-positive or non-finite current, or non-positive copper foil thickness.
    InvalidInput,
}

impl ThermalWidthLookup {
    /// Minimum verified trace width in nanometres, when the table covers the
    /// requested current.
    pub fn verified_width_nm(&self) -> Option<Nm> {
        match self {
            Self::Verified {
                required_width_nm, ..
            } => Some(*required_width_nm),
            _ => None,
        }
    }

    /// Whether thermal capacity could not be verified from a sourced table.
    pub fn is_unverified(&self) -> bool {
        matches!(
            self,
            Self::UnverifiedMissingTable
                | Self::UnverifiedMissingRise
                | Self::UnverifiedExceedsTable { .. }
        )
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct CurrentTable {
    pub edition: String,
    pub figure: String,
    pub source: String,
    pub rows: Vec<CurrentPoint>,
}

#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct CurrentPoint {
    pub rise_c: f64,
    /// Cross-sectional copper area in square micrometres (1 mm² = 1_000_000 µm²).
    pub area_um2: u64,
    pub amperes: f64,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct CurrentRule {
    pub rise_c: Option<f64>,
    pub table: Option<CurrentTable>,
}

impl CurrentRule {
    pub fn validate(&self) -> Result<()> {
        let positive = |v: f64| v.is_finite() && v > 0.0;
        if self.rise_c.is_some_and(|v| !positive(v)) {
            return Err(Error::Invalid(
                "Choose a positive allowed temperature rise.".into(),
            ));
        }
        if let Some(t) = &self.table {
            t.validate()?;
        }
        Ok(())
    }
    pub fn capacity(&self, area_mm2: f64) -> Option<f64> {
        self.table.as_ref()?.capacity(self.rise_c?, area_mm2)
    }

    /// Smallest tabulated copper cross-sectional area (`µm²`) at `self.rise_c`
    /// whose tabulated ampacity is at least `amperes`. Never interpolates or
    /// extrapolates beyond the sourced table.
    pub fn required_area_um2(&self, amperes: f64) -> Option<u64> {
        self.table
            .as_ref()?
            .required_area_um2(self.rise_c?, amperes)
    }

    /// Minimum trace width (`Nm`) whose cross-sectional area at
    /// `foil_thickness_nm` meets or exceeds the tabulated area for `amperes`.
    pub fn required_width_nm(&self, amperes: f64, foil_thickness_nm: Nm) -> Option<Nm> {
        let area_um2 = self.required_area_um2(amperes)?;
        area_um2_to_width_nm(area_um2, foil_thickness_nm)
    }

    /// Structured lookup returning either the verified minimum trace width or
    /// an explicit `Unverified*` reason (strict `no-builtin-data` policy).
    pub fn lookup_width_status(&self, amperes: f64, foil_thickness_nm: Nm) -> ThermalWidthLookup {
        if !amperes.is_finite() || amperes <= 0.0 || foil_thickness_nm <= Nm::ZERO {
            return ThermalWidthLookup::InvalidInput;
        }
        let Some(table) = &self.table else {
            return ThermalWidthLookup::UnverifiedMissingTable;
        };
        let Some(rise_c) = self.rise_c else {
            return ThermalWidthLookup::UnverifiedMissingRise;
        };
        let Some(area_um2) = table.required_area_um2(rise_c, amperes) else {
            return ThermalWidthLookup::UnverifiedExceedsTable {
                rise_c,
                max_table_amperes: table.max_amperes(rise_c),
            };
        };
        let Some(required_width_nm) = area_um2_to_width_nm(area_um2, foil_thickness_nm) else {
            return ThermalWidthLookup::InvalidInput;
        };
        ThermalWidthLookup::Verified {
            required_width_nm,
            required_area_um2: area_um2,
            rise_c,
            source: format!("{} ({}, {})", table.source, table.edition, table.figure),
        }
    }
}

/// Exact integer ceiling conversion from cross-sectional copper area (`µm²`)
/// and copper foil thickness (`Nm`) to trace width (`Nm`).
///
/// `1 µm² = 1_000_000 nm²`, so `width_nm = ceil(area_um2 * 1_000_000 / foil_thickness_nm)`.
pub fn area_um2_to_width_nm(area_um2: u64, foil_thickness_nm: Nm) -> Option<Nm> {
    let t = foil_thickness_nm.get();
    if area_um2 == 0 || t <= 0 {
        return None;
    }
    let area_nm2 = u128::from(area_um2).checked_mul(1_000_000)?;
    let t_u128 = t as u128;
    let width_u128 = area_nm2.div_ceil(t_u128);
    let width_i64 = i64::try_from(width_u128).ok()?;
    Nm::try_new(width_i64)
}

/// Resolve the active [`CurrentRule`] for a project: prefers the project's
/// explicit rule (`project_rule`), falling back to a profile-supplied table
/// paired with the project's declared `rise_c` when present.
pub fn resolve_effective_current_rule(
    project_rule: Option<&CurrentRule>,
    profile_table: Option<&CurrentTable>,
) -> Option<CurrentRule> {
    match project_rule {
        Some(rule) if rule.table.is_some() => Some(rule.clone()),
        Some(rule) => Some(CurrentRule {
            rise_c: rule.rise_c,
            table: profile_table.cloned(),
        }),
        None => profile_table.map(|t| CurrentRule {
            rise_c: None,
            table: Some(t.clone()),
        }),
    }
}

impl CurrentTable {
    pub fn validate(&self) -> Result<()> {
        let positive = |v: f64| v.is_finite() && v > 0.0;
        if [&self.edition, &self.figure, &self.source]
            .iter()
            .any(|s| s.trim().is_empty() || s.len() > super::MAX_PROFILE_NOTES)
        {
            return Err(Error::Invalid(
                "Cite the source, edition and figure of the current table.".into(),
            ));
        }
        if self.rows.is_empty() || self.rows.len() > 4096 {
            return Err(Error::Limit(
                "A current table needs between 1 and 4096 sourced points.".into(),
            ));
        }
        for p in &self.rows {
            if !positive(p.rise_c) || p.area_um2 == 0 || !positive(p.amperes) {
                return Err(Error::Invalid(
                    "A current table needs positive finite values.".into(),
                ));
            }
        }
        let mut sorted = self.rows.clone();
        sorted.sort_by(|a, b| {
            a.rise_c
                .total_cmp(&b.rise_c)
                .then(a.area_um2.cmp(&b.area_um2))
        });
        if sorted.windows(2).any(|w| {
            w[0].rise_c == w[1].rise_c
                && (w[0].area_um2 == w[1].area_um2 || w[0].amperes > w[1].amperes)
        }) {
            return Err(Error::Invalid("At each temperature rise, areas must be distinct and current must increase or stay constant.".into()));
        }
        Ok(())
    }

    /// Use the highest tabulated cross section no larger than the bridge
    /// at the chosen rise. Never interpolate or extrapolate a current.
    pub fn capacity(&self, rise: f64, area_mm2: f64) -> Option<f64> {
        if !area_mm2.is_finite() || area_mm2 < 0.0 {
            return None;
        }
        let area_um2 = (area_mm2 * 1_000_000.0).floor() as u64;
        self.rows
            .iter()
            .filter(|p| p.rise_c == rise && p.area_um2 <= area_um2)
            .max_by_key(|p| p.area_um2)
            .map(|p| p.amperes)
    }

    /// Smallest tabulated cross-sectional area (`µm²`) at `rise` whose
    /// tabulated ampacity is at least `amperes`. Never interpolates or
    /// extrapolates beyond the sourced table.
    pub fn required_area_um2(&self, rise: f64, amperes: f64) -> Option<u64> {
        if !rise.is_finite() || rise <= 0.0 || !amperes.is_finite() || amperes <= 0.0 {
            return None;
        }
        self.rows
            .iter()
            .filter(|p| p.rise_c == rise && p.amperes >= amperes)
            .min_by_key(|p| p.area_um2)
            .map(|p| p.area_um2)
    }

    /// Highest tabulated current rating (Amperes) available at `rise`.
    pub fn max_amperes(&self, rise: f64) -> Option<f64> {
        if !rise.is_finite() || rise <= 0.0 {
            return None;
        }
        self.rows
            .iter()
            .filter(|p| p.rise_c == rise)
            .map(|p| p.amperes)
            .max_by(f64::total_cmp)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn a_private_table_is_required_and_only_its_points_are_used() -> Result<()> {
        let mut r = CurrentRule {
            rise_c: Some(7.0),
            table: None,
        };
        assert_eq!(r.capacity(0.2), None);
        assert_eq!(
            r.lookup_width_status(0.5, Nm::const_new(35_000)),
            ThermalWidthLookup::UnverifiedMissingTable
        );
        r.table = Some(CurrentTable {
            source: "Synthetic test fixture".into(),
            edition: "test".into(),
            figure: "A".into(),
            rows: vec![
                CurrentPoint {
                    rise_c: 7.0,
                    area_um2: 100_000,
                    amperes: 0.5,
                },
                CurrentPoint {
                    rise_c: 7.0,
                    area_um2: 200_000,
                    amperes: 0.8,
                },
            ],
        });
        r.validate()?;
        assert_eq!(r.capacity(0.19), Some(0.5));
        assert_eq!(r.capacity(0.09), None);
        assert_eq!(r.required_area_um2(0.5), Some(100_000));
        // 0.6 A must step up to 200_000 um^2 without interpolating.
        assert_eq!(r.required_area_um2(0.6), Some(200_000));
        // Exceeding max tabulated current returns None / UnverifiedExceedsTable.
        assert_eq!(r.required_area_um2(1.0), None);
        // 35 um foil (35_000 nm): ceil(100_000 * 1_000_000 / 35_000) = 2_857_143 nm (~2.857 mm).
        let w = r.required_width_nm(0.5, Nm::const_new(35_000));
        assert_eq!(w, Some(Nm::const_new(2_857_143)));
        assert!(matches!(
            r.lookup_width_status(0.5, Nm::const_new(35_000)),
            ThermalWidthLookup::Verified {
                required_width_nm,
                required_area_um2: 100_000,
                ..
            } if required_width_nm == Nm::const_new(2_857_143)
        ));
        assert!(matches!(
            r.lookup_width_status(1.0, Nm::const_new(35_000)),
            ThermalWidthLookup::UnverifiedExceedsTable {
                max_table_amperes: Some(max_a),
                ..
            } if (max_a - 0.8).abs() < 1e-12
        ));
        r.rise_c = Some(9.0);
        assert_eq!(r.capacity(0.2), None);
        assert!(matches!(
            r.lookup_width_status(0.5, Nm::const_new(35_000)),
            ThermalWidthLookup::UnverifiedExceedsTable {
                max_table_amperes: None,
                ..
            }
        ));
        r.rise_c = None;
        assert_eq!(
            r.lookup_width_status(0.5, Nm::const_new(35_000)),
            ThermalWidthLookup::UnverifiedMissingRise
        );
        Ok(())
    }
}
