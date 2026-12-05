//! A ceiling as a ledger: the first measurement, then every raise and
//! every lowering as a step that names what it is for. The ceiling is the
//! sum of the steps, so it cannot move without a step, and a step without
//! its reason does not read (band-aid audit finding 13: ceilings were
//! raised to each new measurement, which recorded the size instead of
//! limiting it). A raise names the feature that pays for the bytes; growth
//! nobody can name is a regression to fix, not a step.
use serde::{Deserialize, Serialize};

/// The fewest characters a reason has: a commit and what it changed.
const REASON_CHARS: usize = 20;

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Step {
    /// Added to the ceiling (negative: lowered).
    pub change: i64,
    /// What pays for a raise or saved a lowering, with its commit; for the
    /// first step, where and how it was measured.
    pub paid_by: String,
}

/// One ceiling's steps, oldest first.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(transparent)]
pub(crate) struct Ledger(pub Vec<Step>);

impl Ledger {
    /// The ceiling: the sum of the steps. Refused when the ledger is empty,
    /// does not start with a measurement, has a step without its reason or
    /// of no change, or sums to nothing.
    pub(crate) fn limit(&self, name: &str) -> Result<u64, String> {
        let Some(first) = self.0.first() else {
            return Err(format!("{name}: the ledger has no measurement"));
        };
        if first.change <= 0 {
            return Err(format!(
                "{name}: the ledger starts with {}, not a measurement",
                first.change
            ));
        }
        let mut sum: i64 = 0;
        for (k, step) in self.0.iter().enumerate() {
            if step.paid_by.trim().chars().count() < REASON_CHARS {
                return Err(format!(
                    "{name}: step {} ({:+}) does not name what pays for it (paid_by: {:?})",
                    k + 1,
                    step.change,
                    step.paid_by
                ));
            }
            if step.change == 0 {
                return Err(format!("{name}: step {} changes nothing", k + 1));
            }
            sum = sum
                .checked_add(step.change)
                .ok_or_else(|| format!("{name}: the ledger overflows"))?;
        }
        u64::try_from(sum)
            .ok()
            .filter(|limit| *limit > 0)
            .ok_or_else(|| format!("{name}: the ledger sums to {sum}"))
    }
}

/// What the ledger needs for `measured`: nothing, a lowering it may take,
/// or the raise it must name.
pub(crate) fn proposal(name: &str, measured: u64, ledger: &Ledger) -> Result<String, String> {
    let limit = ledger.limit(name)?;
    let difference = i128::from(measured) - i128::from(limit);
    Ok(match difference {
        0 => format!("{name}: {measured}, at its ceiling"),
        d if d < 0 => format!(
            "{name}: {measured}, {} under its ceiling {limit}: lower it with a step of {d} naming what saved the bytes",
            -d
        ),
        d => format!(
            "{name}: {measured}, over its ceiling {limit}: a step of +{d} must name the feature that pays for the bytes; unexplained growth is a regression to fix"
        ),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn step(change: i64, paid_by: &str) -> Step {
        Step {
            change,
            paid_by: paid_by.to_owned(),
        }
    }

    const MEASURED: &str = "measured on integ-1 (7d3f42c9), scripted model";

    #[test]
    fn a_ceiling_is_its_steps_summed() {
        let ledger = Ledger(vec![
            step(1000, MEASURED),
            step(
                36,
                "8ff8cee6: rules.fab_profiles lists the Standard profile",
            ),
            step(-10, "abcdef12: a shorter line card for find"),
        ]);
        assert_eq!(ledger.limit("bytes"), Ok(1026));
    }

    #[test]
    fn a_step_that_does_not_say_what_pays_for_it_is_refused() {
        for reason in ["", "   ", "re-measured"] {
            let ledger = Ledger(vec![step(1000, MEASURED), step(40, reason)]);
            let refused = ledger.limit("bytes");
            assert!(
                refused
                    .as_ref()
                    .is_err_and(|why| why.contains("step 2 (+40) does not name")),
                "{refused:?}"
            );
        }
    }

    #[test]
    fn a_ledger_starts_with_a_measurement_and_sums_to_a_ceiling() {
        assert!(Ledger(vec![]).limit("bytes").is_err());
        assert!(Ledger(vec![step(-5, MEASURED)]).limit("bytes").is_err());
        assert!(
            Ledger(vec![step(5, MEASURED), step(0, MEASURED)])
                .limit("bytes")
                .is_err()
        );
        let gone = Ledger(vec![step(5, MEASURED), step(-5, MEASURED)]);
        assert!(gone.limit("bytes").is_err());
    }

    #[test]
    fn a_measurement_says_what_the_ledger_needs() -> Result<(), String> {
        let ledger = Ledger(vec![step(100, MEASURED)]);
        assert!(proposal("bytes", 100, &ledger)?.contains("at its ceiling"));
        assert!(proposal("bytes", 90, &ledger)?.contains("a step of -10"));
        assert!(proposal("bytes", 140, &ledger)?.contains("a step of +40 must name the feature"));
        Ok(())
    }
}
