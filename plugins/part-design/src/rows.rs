//! Rows judged one at a time over a model's answers. A row that holds is
//! kept, whatever its neighbours do; a row that does not goes back to the
//! model with why, alone, and has attempts of its own; once they are
//! spent it is given up, alone. One bad row never refuses its good
//! neighbours. The device modes ([`crate::devmodes`]) and the pin rules
//! ([`crate::rules`]) judge their rows this way.

use alloc::collections::BTreeMap;
use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;
use sparksmith_generator_sdk::step::serde::{Deserialize, Serialize};

/// What becomes of a row sent back that the next answer leaves out.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LeftOut {
    /// It has had an attempt, with a word on why: it stays sent back until
    /// its attempts are spent (a device mode: its id, pin and mode, holds
    /// whatever the model corrects).
    Counted,
    /// The model withdrew it: no rule is claimed, and nothing is kept (a
    /// rule corrected into another pin or function is a row of its own).
    Withdrawn,
}

/// The rows of the chunk in hand, as judged so far.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(crate = "sparksmith_generator_sdk::step::serde")]
#[serde(bound(serialize = "T: Serialize", deserialize = "T: Deserialize<'de>"))]
pub struct Judged<T> {
    /// The rows that hold.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub kept: Vec<T>,
    /// The rows sent back to the model, each with why.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub pending: Vec<(T, String)>,
    /// The rows whose attempts are spent, each with why.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub dropped: Vec<(T, String)>,
    /// The answers each row has had, by its id.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub tries: BTreeMap<String, u32>,
    /// The rows sent back that the next answer left out, under
    /// [`LeftOut::Withdrawn`], each with why it was sent back: for the
    /// caller to record, then [`Judged::take_withdrawn`].
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub withdrawn: Vec<(T, String)>,
}

impl<T> Default for Judged<T> {
    fn default() -> Self {
        Self {
            kept: Vec::new(),
            pending: Vec::new(),
            dropped: Vec::new(),
            tries: BTreeMap::new(),
            withdrawn: Vec::new(),
        }
    }
}

impl<T: Clone> Judged<T> {
    pub fn is_empty(&self) -> bool {
        self.kept.is_empty()
            && self.pending.is_empty()
            && self.dropped.is_empty()
            && self.tries.is_empty()
            && self.withdrawn.is_empty()
    }

    /// A new chunk: nothing judged.
    pub fn clear(&mut self) {
        *self = Self::default();
    }

    /// The ids of the rows settled either way (kept or given up): an
    /// answer that gives them again is not read for them.
    pub fn settled(&self, id: impl Fn(&T) -> String) -> Vec<String> {
        self.kept
            .iter()
            .chain(self.dropped.iter().map(|(row, _)| row))
            .map(id)
            .collect()
    }

    /// Judge the rows of an answer, each on its own: `why` gives why one
    /// does not hold (given the rows kept and those before it in the
    /// answer), None when it does. Each row has `limit` answers in all.
    /// The rows sent back before that this answer leaves out go as
    /// `left_out` says.
    pub fn judge(
        &mut self,
        rows: Vec<T>,
        id: impl Fn(&T) -> String,
        limit: u32,
        left_out: LeftOut,
        mut why: impl FnMut(&T, &[&T]) -> Option<String>,
    ) {
        let mut sent_back: Vec<(T, String)> = Vec::new();
        let given: Vec<String> = rows.iter().map(&id).collect();
        for (at, row) in rows.iter().enumerate() {
            let earlier: Vec<&T> = self.kept.iter().chain(rows[..at].iter()).collect();
            match why(row, &earlier) {
                None => self.kept.push(row.clone()),
                Some(why) => sent_back.push((row.clone(), why)),
            }
        }
        for (row, why) in core::mem::take(&mut self.pending) {
            if given.contains(&id(&row)) {
                continue;
            }
            if left_out == LeftOut::Withdrawn {
                self.withdrawn.push((row, why));
                continue;
            }
            sent_back.push((
                row,
                format!("{why} It was not given again: give it, or leave it out only if the pages do not bear it out."),
            ));
        }
        for (row, why) in sent_back {
            let tries = self.tries.entry(id(&row)).or_insert(1);
            *tries = tries.saturating_add(1);
            if *tries > limit.max(1) {
                self.dropped.push((row, why));
            } else {
                self.pending.push((row, why));
            }
        }
    }

    /// For the model, when rows were sent back: why each, and that the
    /// others are kept. None when none is.
    pub fn note(&self) -> Option<String> {
        (!self.pending.is_empty()).then(|| {
            let whys: Vec<&str> = self.pending.iter().map(|(_, why)| why.as_str()).collect();
            format!(
                "{} The other rows hold and are kept: give these rows again, corrected.",
                whys.join(" ")
            )
        })
    }

    /// The rows withdrawn since last taken, each with why it was sent back.
    pub fn take_withdrawn(&mut self) -> Vec<(T, String)> {
        core::mem::take(&mut self.withdrawn)
    }

    /// None sent back: the rows kept and those given up, each with why;
    /// the chunk's judging is over.
    pub fn done(&mut self) -> (Vec<T>, Vec<(T, String)>) {
        let kept = core::mem::take(&mut self.kept);
        let dropped = core::mem::take(&mut self.dropped);
        self.clear();
        (kept, dropped)
    }
}

/// The one word to the model about rows it gave outside the chunk asked
/// for, rows `from` to `to` of the pin table, named in `names`: they are
/// another chunk's, so they are dropped, not judged, sent back or counted.
/// None when there are none.
pub fn ignored(from: u32, to: u32, names: &[String]) -> Option<String> {
    (!names.is_empty()).then(|| {
        format!(
            "Rows outside rows {from} to {to} are ignored: {}.",
            names.join("; ")
        )
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::string::ToString;
    use alloc::vec;

    fn bad_when_odd(row: &u32, _: &[&u32]) -> Option<String> {
        (row % 2 == 1).then(|| format!("{row} is odd."))
    }

    #[test]
    fn a_row_that_holds_is_kept_and_only_bad_rows_go_back_each_with_its_attempts() {
        let id = |n: &u32| n.to_string();
        let mut judged = Judged::default();
        judged.judge(vec![2, 3, 4], id, 2, LeftOut::Counted, bad_when_odd);
        assert_eq!(judged.kept, vec![2, 4]);
        assert_eq!(judged.pending, vec![(3, "3 is odd.".to_string())]);
        assert!(
            judged
                .note()
                .is_some_and(|n| n.starts_with("3 is odd. The other rows hold"))
        );
        // The answer gives only the row sent back, still bad: its attempts
        // are spent, and it alone is given up.
        judged.judge(vec![3], id, 2, LeftOut::Counted, bad_when_odd);
        assert!(judged.note().is_none());
        let (kept, dropped) = judged.done();
        assert_eq!(
            (kept, dropped),
            (vec![2, 4], vec![(3, "3 is odd.".to_string())])
        );
        assert!(judged.is_empty());
    }

    #[test]
    fn a_row_left_out_is_counted_or_withdrawn() {
        let id = |n: &u32| n.to_string();
        let mut counted = Judged::default();
        counted.judge(vec![2, 3], id, 3, LeftOut::Counted, bad_when_odd);
        counted.judge(vec![], id, 3, LeftOut::Counted, bad_when_odd);
        assert_eq!(counted.pending.len(), 1);
        assert!(counted.pending[0].1.contains("It was not given again"));
        assert_eq!(counted.tries.get("3"), Some(&3));

        let mut withdrawn = Judged::default();
        withdrawn.judge(vec![2, 3], id, 3, LeftOut::Withdrawn, bad_when_odd);
        withdrawn.judge(
            vec![5 - 1],
            id,
            3,
            LeftOut::Withdrawn,
            |_: &u32, _: &[&u32]| None,
        );
        assert!(withdrawn.pending.is_empty());
        assert_eq!(
            withdrawn.take_withdrawn(),
            vec![(3, "3 is odd.".to_string())]
        );
        assert_eq!(withdrawn.done(), (vec![2, 4], Vec::new()));
    }
}
