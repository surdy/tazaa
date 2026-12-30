//! When a source is due for another check: the one rule the refresh (which
//! skips fresh sources), the banner's stale kick and `tazaa doctor` share.
//!
//! A source is due when its interval has passed since the last check (a
//! failed check sooner, after [`ERROR_RETRY`]), when that check is stamped
//! in the future (the clock was changed), or when it was made before the
//! current boot. The last is what makes firmware and image updates applied
//! by a reboot stop being reported within moments of logging in, instead of
//! after up to a day.
//!
//! # Boot time and the clock
//!
//! The boot time is `btime` in `/proc/stat`, in wall-clock seconds like the
//! cache's `checked_at`. The kernel derives it from the current wall clock
//! (now minus time since boot), so when the clock is stepped it moves with
//! it and stays comparable to timestamps taken after the step:
//!
//! - Clock behind at boot, then stepped forward: a check made before the
//!   step is stamped earlier than the new `btime`.
//! - Clock ahead at boot, then stepped back: the check is stamped in the
//!   future and is redone by the future-stamp rule, as before.
//!
//! So that the first case does not redo a check that was made in this boot,
//! each check also records the boot it was made in (the kernel's boot id,
//! [`CacheEntry::boot_id`]), and a check from this boot is never before it,
//! whatever the clock did. Once a source has been rechecked in this boot,
//! successfully or not, it is not due again for this reason; a failed
//! recheck keeps its 15-minute retry. A check without a boot id (an older
//! tazaa, no `/proc`) falls back to the time alone, which a clock step can
//! make due once more, and then it has one.
//!
//! A boot time that cannot be read, is zero, or lies in the future is not
//! used, and the rule is skipped.
//!
//! `TAZAA_BOOT_TIME`, when set, replaces what the kernel says: the boot time
//! in unix seconds, or anything else (say, empty) for "unknown", and no boot
//! id either way. It is for tests, which must not depend on when or whether
//! the host booted.

use std::time::Duration;

use crate::report::{CacheEntry, Outcome};

/// A failed check is retried after this long, or after its interval if that
/// is shorter: a flaky network should not hide updates for a whole interval,
/// and retrying on every shell start would be noise.
pub const ERROR_RETRY: Duration = Duration::from_secs(15 * 60);

const PROC_STAT: &str = "/proc/stat";

/// The current boot, as far as the kernel says.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Boot {
    /// When it started, in unix seconds.
    pub time: u64,
    /// The kernel's id for it, if known.
    pub id: Option<String>,
}

/// When a cached source will next be checked.
#[derive(Debug, PartialEq, Eq, Clone, Copy)]
pub enum Next {
    /// At this time (unix seconds), once its interval has passed.
    At(u64),
    /// Now, and why.
    Now(Why),
}

#[derive(Debug, PartialEq, Eq, Clone, Copy)]
pub enum Why {
    /// Its interval (or the retry after a failure) has passed.
    Interval,
    /// It was checked in the future: the clock was changed since.
    Future,
    /// It was checked before the current boot.
    BeforeBoot,
}

/// When `entry`, a source due every `interval`, will next be checked, given
/// the current time and boot (if known).
pub fn next_check(entry: &CacheEntry, interval: Duration, now: u64, boot: Option<&Boot>) -> Next {
    let wait = match entry.outcome {
        Outcome::Ok { .. } => interval,
        Outcome::Error { .. } => interval.min(ERROR_RETRY),
    };
    if entry.checked_at > now {
        return Next::Now(Why::Future);
    }
    if checked_before(entry, boot) {
        return Next::Now(Why::BeforeBoot);
    }
    let at = entry.checked_at.saturating_add(wait.as_secs());
    if at <= now {
        Next::Now(Why::Interval)
    } else {
        Next::At(at)
    }
}

/// Whether a cached result is recent enough to skip a new check.
pub fn is_fresh(entry: &CacheEntry, interval: Duration, now: u64, boot: Option<&Boot>) -> bool {
    matches!(next_check(entry, interval, now, boot), Next::At(_))
}

/// Whether this check was made before the current boot. False when the
/// boot is unknown, or the check names this very boot.
fn checked_before(entry: &CacheEntry, boot: Option<&Boot>) -> bool {
    let Some(boot) = boot else {
        return false;
    };
    let this_boot = entry.boot_id.is_some() && entry.boot_id == boot.id;
    !this_boot && before_boot(entry.checked_at, Some(boot))
}

/// Whether something stamped `at` (wall-clock time alone) happened before
/// the current boot. False when the boot is unknown.
pub fn before_boot(at: u64, boot: Option<&Boot>) -> bool {
    boot.is_some_and(|boot| at < boot.time)
}

/// The current boot, if its time can be read and trusted: see the module
/// docs. Two small reads under `/proc`.
pub fn current_boot() -> Option<Boot> {
    if let Some(value) = std::env::var_os("TAZAA_BOOT_TIME") {
        let time = value.to_str()?.trim().parse().ok();
        return trusted(time, crate::now()).map(|time| Boot { time, id: None });
    }
    let time = btime(&std::fs::read_to_string(PROC_STAT).ok()?);
    let time = trusted(time, crate::now())?;
    Some(Boot {
        time,
        id: crate::seen::boot_id(),
    })
}

/// The `btime` line of `/proc/stat`.
fn btime(stat: &str) -> Option<u64> {
    stat.lines()
        .find_map(|line| line.strip_prefix("btime "))?
        .trim()
        .parse()
        .ok()
}

/// A boot time of zero or in the future would make every check look like
/// it came before the boot, and so be redone on every refresh.
fn trusted(boot: Option<u64>, now: u64) -> Option<u64> {
    boot.filter(|&boot| boot > 0 && boot <= now)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::report::Report;

    const HOUR: Duration = Duration::from_secs(3600);

    fn entry(ok: bool, checked_at: u64) -> CacheEntry {
        CacheEntry {
            source: "x".into(),
            checked_at,
            duration_ms: 0,
            boot_id: None,
            outcome: if ok {
                Outcome::Ok {
                    report: Report::default(),
                }
            } else {
                Outcome::Error {
                    message: "no network".into(),
                }
            },
        }
    }

    #[test]
    fn freshness() {
        let ok = entry(true, 10_000);
        let err = entry(false, 10_000);
        assert!(is_fresh(&ok, HOUR, 10_000 + 3599, None));
        assert!(!is_fresh(&ok, HOUR, 10_000 + 3600, None));
        // Errors are retried sooner.
        assert!(is_fresh(&err, HOUR, 10_000 + 899, None));
        assert!(!is_fresh(&err, HOUR, 10_000 + 900, None));
        assert!(!is_fresh(&err, Duration::from_secs(60), 10_000 + 60, None));
        // A check stamped in the future is redone.
        assert!(!is_fresh(&entry(true, 20_000), HOUR, 10_000, None));
        assert!(!is_fresh(&ok, Duration::ZERO, 10_000, None));
    }

    /// A boot at `time` whose id is "this".
    fn booted(time: u64) -> Boot {
        Boot {
            time,
            id: Some("this".into()),
        }
    }

    fn in_boot(mut entry: CacheEntry, id: &str) -> CacheEntry {
        entry.boot_id = Some(id.into());
        entry
    }

    #[test]
    fn next_check_says_when_and_why() {
        let ok = entry(true, 10_000);
        assert_eq!(next_check(&ok, HOUR, 10_060, None), Next::At(13_600));
        assert_eq!(
            next_check(&ok, HOUR, 13_600, None),
            Next::Now(Why::Interval)
        );
        assert_eq!(next_check(&ok, HOUR, 9_000, None), Next::Now(Why::Future));
        assert_eq!(
            next_check(&ok, HOUR, 10_060, Some(&booted(10_030))),
            Next::Now(Why::BeforeBoot)
        );
        assert_eq!(
            next_check(&entry(false, 10_000), HOUR, 10_060, None),
            Next::At(10_900)
        );
    }

    #[test]
    fn a_check_before_the_boot_is_due_whatever_its_interval() {
        let day = 24 * HOUR;
        let now = 100_000;
        let boot = booted(now - 1800);
        let boot = Some(&boot);
        // Checked an hour ago, booted half an hour ago; with or without the
        // id of the boot it was made in.
        assert!(!is_fresh(&entry(true, now - 3600), day, now, boot));
        let earlier = in_boot(entry(true, now - 3600), "earlier");
        assert!(!is_fresh(&earlier, day, now, boot));
        // Checked after the boot: the interval decides, as before.
        assert!(is_fresh(&entry(true, now - 600), day, now, boot));
        // A check in the very second of the boot is not before it.
        assert!(is_fresh(&entry(true, now - 1800), day, now, boot));
        // Unknown boot time: as before.
        assert!(is_fresh(&entry(true, now - 3600), day, now, None));
    }

    #[test]
    fn a_recheck_in_this_boot_is_not_due_again_for_the_boot() {
        let now = 100_000;
        let boot = booted(now - 1800);
        let boot = Some(&boot);
        // Failed on the recheck: the 15-minute retry applies, not the boot.
        let failed = entry(false, now - 60);
        assert_eq!(next_check(&failed, HOUR, now, boot), Next::At(now + 840));
        let passed = entry(true, now - 60);
        assert_eq!(
            next_check(&passed, HOUR, now, boot),
            Next::At(now - 60 + 3600)
        );
    }

    #[test]
    fn clock_stepped_after_the_boot() {
        let day = 24 * HOUR;
        // Booted with the clock 5h behind; a check at "boot + 5m"; then the
        // clock is stepped forward 5h, and btime with it.
        let (boot, step) = (50_000, 5 * 3600);
        let checked = boot + 300;
        let now = boot + 600 + step;
        let after_step = booted(boot + step);
        let after_step = Some(&after_step);
        // A check that names this boot is not before it, passed or failed.
        for ok in [true, false] {
            let this = in_boot(entry(ok, checked), "this");
            assert!(!checked_before(&this, after_step), "ok: {ok}");
        }
        assert!(is_fresh(
            &in_boot(entry(true, checked), "this"),
            day,
            now,
            after_step
        ));
        // Without a boot id (an older tazaa) it is redone once, stamped
        // after the step, and then not due again.
        assert!(!is_fresh(&entry(true, checked), day, now, after_step));
        assert!(is_fresh(&entry(true, now), day, now + 60, after_step));

        // Booted with the clock ahead; the check is in the future once the
        // clock is stepped back, and redone by that rule; then fresh.
        let checked = 90_000;
        let now = 80_000;
        let boot = booted(79_000);
        assert_eq!(
            next_check(&entry(true, checked), day, now, Some(&boot)),
            Next::Now(Why::Future)
        );
        assert!(is_fresh(&entry(true, now), day, now + 60, Some(&boot)));
    }

    #[test]
    fn btime_is_read_from_proc_stat() {
        let stat = "cpu  1 2 3\ncpu0 1 2 3\nintr 5 0 0\nctxt 9\nbtime 1700000000\nprocesses 4\n";
        assert_eq!(btime(stat), Some(1_700_000_000));
        assert_eq!(btime("cpu 1\n"), None);
        assert_eq!(btime("btime soon\n"), None);
    }

    #[test]
    fn an_untrustworthy_boot_time_is_not_used() {
        assert_eq!(trusted(Some(500), 1000), Some(500));
        assert_eq!(trusted(Some(1000), 1000), Some(1000));
        assert_eq!(trusted(Some(1001), 1000), None);
        assert_eq!(trusted(Some(0), 1000), None);
        assert_eq!(trusted(None, 1000), None);
    }
}
