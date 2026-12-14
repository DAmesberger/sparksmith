//! What the update check remembers between starts, kept with the user's
//! settings (never in a design): when to check next, GitHub's rate limit,
//! and the person's Skip and Remind me later. Times are Unix seconds.

use crate::net::FetchError;
use crate::release::{Release, is_newer};
use serde::{Deserialize, Serialize};

/// While the app stays open, a check a day.
pub const CHECK_INTERVAL_S: f64 = 24.0 * 3600.0;
/// After a failed check, the next one an hour later.
pub const RETRY_AFTER_FAILURE_S: f64 = 3600.0;
/// Remind me later: the offer comes back three days later.
pub const REMIND_DELAY_S: f64 = 3.0 * 24.0 * 3600.0;

/// The check's bookkeeping.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Memo {
    /// When the last check finished, successfully or not.
    pub last_check: f64,
    /// The next automatic check while the app stays open: a day after a
    /// successful one, an hour after a failed one. A new start doesn't wait
    /// for it.
    pub next_check: f64,
    /// GitHub's rate limit was reached: no request before this, Check now
    /// included.
    pub rate_limited_until: f64,
    /// Skip this version: it is never offered again (a later one is).
    pub skipped: String,
    /// Remind me later: nothing is offered before this.
    pub remind_after: f64,
}

impl Memo {
    /// An automatic check is due. `launch`: none has run since the app
    /// started, so one is due whatever the daily schedule says. GitHub's rate
    /// limit always holds; a clock set back by more than a day counts as due.
    pub fn due(&self, now: f64, launch: bool) -> bool {
        let limited = self.rate_limited(now);
        !limited && (launch || now >= self.next_check || self.next_check - now > CHECK_INTERVAL_S)
    }

    /// GitHub asked to wait, and the wait isn't over (a wait longer than a
    /// day is a clock set back, and ignored).
    pub fn rate_limited(&self, now: f64) -> bool {
        now < self.rate_limited_until && self.rate_limited_until - now <= CHECK_INTERVAL_S
    }

    /// `release` is offered to a build at `current` now: newer, not skipped,
    /// and not put off.
    pub fn offers(&self, release: &Release, current: &str, now: f64) -> bool {
        is_newer(&release.tag, current)
            && !same_version(&self.skipped, &release.tag)
            && now >= self.remind_after
    }

    pub fn skip(&mut self, release: &Release) {
        self.skipped = release.version_text();
    }

    pub fn remind_later(&mut self, now: f64) {
        self.remind_after = now + REMIND_DELAY_S;
    }

    /// Check now found a newer release: it is offered even if it was
    /// skipped or put off.
    pub fn asked(&mut self) {
        self.skipped.clear();
        self.remind_after = 0.0;
    }

    /// A check finished: the next one a day later after a success, an hour
    /// after a failure, and after a rate limit as long as GitHub said (at
    /// least a minute, at most a day).
    pub fn checked<T>(&mut self, now: f64, result: &Result<T, FetchError>) {
        self.last_check = now;
        self.next_check = now
            + match result {
                Ok(_) => CHECK_INTERVAL_S,
                Err(FetchError::Failed(_)) => RETRY_AFTER_FAILURE_S,
                Err(FetchError::RateLimited { retry_after_s }) => {
                    (*retry_after_s as f64).clamp(60.0, CHECK_INTERVAL_S)
                }
            };
        if let Err(FetchError::RateLimited { .. }) = result {
            self.rate_limited_until = self.next_check;
        }
    }
}

fn same_version(a: &str, b: &str) -> bool {
    !a.is_empty() && a.trim_start_matches('v') == b.trim_start_matches('v')
}

/// Now, in Unix seconds.
pub fn unix_now() -> f64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0.0, |d| d.as_secs_f64())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::release::parse_version;

    fn release(tag: &str) -> Release {
        Release {
            tag: tag.into(),
            version: parse_version(tag).unwrap_or_else(|| semver::Version::new(0, 0, 0)),
            prerelease: true,
            name: String::new(),
            notes: String::new(),
            published_at: None,
            page: String::new(),
            assets: Vec::new(),
        }
    }

    #[test]
    fn a_check_is_due_at_each_start_then_daily_and_an_hour_after_a_failure() {
        let mut memo = Memo::default();
        let now = 1_000_000.0;
        assert!(memo.due(now, true));
        memo.checked(now, &Ok::<(), FetchError>(()));
        assert!(!memo.due(now + 60.0, false), "a day after a success");
        assert!(memo.due(now + 60.0, true), "but every start checks");
        assert!(memo.due(now + CHECK_INTERVAL_S, false));
        memo.checked(now, &Err::<(), _>(FetchError::Failed("offline".into())));
        assert!(!memo.due(now + 60.0, false));
        assert!(memo.due(now + RETRY_AFTER_FAILURE_S, false));
        // A clock set back by more than a day: due.
        memo.checked(now, &Ok::<(), FetchError>(()));
        assert!(memo.due(now - 2.0 * CHECK_INTERVAL_S, false));
    }

    #[test]
    fn github_s_rate_limit_holds_even_at_a_start() {
        let mut memo = Memo::default();
        let now = 1_000_000.0;
        memo.checked(
            now,
            &Err::<(), _>(FetchError::RateLimited { retry_after_s: 600 }),
        );
        assert!(memo.rate_limited(now + 10.0));
        assert!(!memo.due(now + 10.0, true));
        assert!(memo.due(now + 600.0, true));
        // GitHub's wait is bounded: at least a minute, at most a day.
        memo.checked(
            now,
            &Err::<(), _>(FetchError::RateLimited { retry_after_s: 1 }),
        );
        assert_eq!(memo.next_check, now + 60.0);
        memo.checked(
            now,
            &Err::<(), _>(FetchError::RateLimited {
                retry_after_s: 10_000_000,
            }),
        );
        assert_eq!(memo.next_check, now + CHECK_INTERVAL_S);
    }

    #[test]
    fn skip_and_remind_hide_the_offer_until_a_newer_release_or_the_time() {
        let mut memo = Memo::default();
        let now = 1_000_000.0;
        let alpha3 = release("v0.1.0-alpha.3");
        assert!(memo.offers(&alpha3, "0.1.0-alpha.2", now));
        memo.skip(&alpha3);
        assert!(!memo.offers(&alpha3, "0.1.0-alpha.2", now));
        assert!(memo.offers(&release("v0.1.0-alpha.4"), "0.1.0-alpha.2", now));
        memo.asked();
        assert!(memo.offers(&alpha3, "0.1.0-alpha.2", now));
        memo.remind_later(now);
        assert!(!memo.offers(&alpha3, "0.1.0-alpha.2", now + 60.0));
        assert!(memo.offers(&alpha3, "0.1.0-alpha.2", now + REMIND_DELAY_S));
        assert!(!memo.offers(&alpha3, "0.1.0-alpha.3", now + REMIND_DELAY_S));
    }

    #[test]
    fn a_memo_from_an_older_settings_file_reads_with_defaults() -> Result<(), serde_json::Error> {
        let memo: Memo = serde_json::from_str(r#"{"skipped": "0.1.0-alpha.3"}"#)?;
        assert_eq!(memo.skipped, "0.1.0-alpha.3");
        assert_eq!(memo.next_check, 0.0);
        Ok(())
    }
}
