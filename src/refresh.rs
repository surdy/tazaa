//! Checking sources in parallel, each under its own timeout and interval.

use std::collections::HashMap;
use std::panic::{self, AssertUnwindSafe};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Result, anyhow};

use crate::cache::Cache;
use crate::config::{self, Config, Enabled, Settings};
use crate::report::{CacheEntry, Outcome, Report};
use crate::seen::{self, Seen};
use crate::source::{self, Source, process};

/// A failed check is retried after this long, or after its interval if that
/// is shorter: a flaky network should not hide updates for a whole interval,
/// and retrying on every shell start would be noise.
pub const ERROR_RETRY: Duration = Duration::from_secs(15 * 60);

/// How long past its timeout a check that is stuck outside a command (where
/// it cannot be killed) gets before it is recorded as timed out and left.
const GRACE: Duration = Duration::from_secs(5);

/// Refresh every configured source. Returns whether all checks succeeded.
pub fn refresh(cache: &Cache, config: &Config, force: bool) -> Result<bool> {
    let (sources, skipped) = source::with_plugins(config)?;
    for reason in skipped.messages {
        eprintln!("tazaa: {reason}");
    }
    // A plugin that was removed leaves no source behind to clean up after it.
    for entry in cache.read_all() {
        if !sources.iter().any(|s| s.id() == entry.source) {
            cache.remove(&entry.source);
        }
    }
    let jobs = sources
        .into_iter()
        .map(|source| {
            let settings = config.settings(
                source.id(),
                source.default_interval(),
                source.default_timeout(),
            );
            (source, settings)
        })
        .collect();
    check_all(cache, jobs, force, GRACE)
}

/// Whether a cached result is recent enough to skip a new check.
pub(crate) fn is_fresh(entry: &CacheEntry, interval: Duration, now: u64) -> bool {
    let wait = match entry.outcome {
        Outcome::Ok { .. } => interval,
        Outcome::Error { .. } => interval.min(ERROR_RETRY),
    };
    // A timestamp from the future (clock change) is not trusted.
    entry.checked_at <= now && now - entry.checked_at < wait.as_secs()
}

struct Done {
    index: usize,
    step: Step,
    elapsed: Duration,
}

enum Step {
    /// Detection found the source does not apply here.
    NotApplicable,
    /// Checked within its interval; nothing to do.
    Fresh,
    Checked {
        result: Result<Report>,
        timed_out: bool,
    },
}

/// Run the due checks on threads of their own and record each result as it
/// arrives, so one slow source never holds back another. Detection runs on
/// the source's thread too, under the same timeout, in case it is slow.
/// Results are recorded on this thread alone, so the first-seen record
/// ([`crate::seen`]) has a single writer.
fn check_all(
    cache: &Cache,
    jobs: Vec<(Box<dyn Source>, Settings)>,
    force: bool,
    grace: Duration,
) -> Result<bool> {
    let cached: HashMap<String, CacheEntry> = cache
        .read_all()
        .into_iter()
        .map(|e| (e.source.clone(), e))
        .collect();
    let mut seen = Seen::load(cache);
    let boot = seen::boot_id();
    let mut recorder = Recorder {
        cache,
        seen: &mut seen,
        boot: boot.as_deref(),
    };
    let (tx, rx) = mpsc::channel::<Done>();
    // index -> (id, timeout, when it started)
    let mut running: HashMap<usize, (&'static str, Duration, Instant)> = HashMap::new();

    for (index, (source, settings)) in jobs.into_iter().enumerate() {
        let id = source.id();
        if settings.enabled == Enabled::Never {
            cache.remove(id);
            continue;
        }
        let fresh = !force
            && cached
                .get(id)
                .is_some_and(|e| is_fresh(e, settings.interval, crate::now()));
        let started = Instant::now();
        let tx = tx.clone();
        let deadline = started + settings.timeout;
        thread::Builder::new()
            .name(format!("check-{id}"))
            .spawn(move || {
                let (step, timed_out) = process::with_deadline(deadline, || {
                    panic::catch_unwind(AssertUnwindSafe(|| {
                        // Detect even when fresh, so a source that stopped
                        // applying is forgotten promptly.
                        if settings.enabled == Enabled::Auto && !source.detect() {
                            Step::NotApplicable
                        } else if fresh {
                            Step::Fresh
                        } else {
                            Step::Checked {
                                result: source.check(),
                                timed_out: false,
                            }
                        }
                    }))
                    .unwrap_or_else(|_| Step::Checked {
                        result: Err(anyhow!("the check crashed")),
                        timed_out: false,
                    })
                });
                let elapsed = started.elapsed();
                let step = match step {
                    Step::Checked { result, .. } => Step::Checked {
                        result,
                        // Late counts as timed out even if no command had to
                        // be stopped, e.g. slow parsing after the last one.
                        timed_out: timed_out || elapsed > settings.timeout,
                    },
                    other => other,
                };
                let _ = tx.send(Done {
                    index,
                    step,
                    elapsed,
                });
            })?;
        running.insert(index, (id, settings.timeout, started));
    }
    drop(tx);

    let mut all_ok = true;
    while !running.is_empty() {
        let watchdog = running
            .values()
            .map(|(_, timeout, started)| *started + *timeout + grace)
            .min()
            .expect("running is not empty");
        let done = match rx.recv_timeout(watchdog.saturating_duration_since(Instant::now())) {
            Ok(done) => done,
            Err(mpsc::RecvTimeoutError::Timeout) => {
                // Stuck somewhere a kill cannot reach: record it and move on;
                // the thread dies with the process.
                let now = Instant::now();
                let overdue: Vec<usize> = running
                    .iter()
                    .filter(|(_, (_, timeout, started))| *started + *timeout + grace <= now)
                    .map(|(index, _)| *index)
                    .collect();
                for index in overdue {
                    let (id, timeout, started) = running.remove(&index).expect("listed above");
                    let message = format!("timed out after {}", config::human(timeout));
                    all_ok &= recorder.record(id, started.elapsed(), Err(anyhow!(message)))?;
                }
                continue;
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
        };
        let Some((id, timeout, _)) = running.remove(&done.index) else {
            continue;
        };
        let (result, timed_out) = match done.step {
            Step::NotApplicable => {
                cache.remove(id);
                continue;
            }
            Step::Fresh => continue,
            Step::Checked { result, timed_out } => (result, timed_out),
        };
        let result = match (timed_out, result) {
            (false, result) => result,
            (true, Err(err)) => Err(anyhow!(
                "timed out after {}: {err:#}",
                config::human(timeout)
            )),
            (true, Ok(_)) => Err(anyhow!("timed out after {}", config::human(timeout))),
        };
        all_ok &= recorder.record(id, done.elapsed, result)?;
    }
    // Sources whose cache files are gone (not detected, disabled, removed
    // plugins) are forgotten here too.
    let cached: Vec<String> = cache.read_all().into_iter().map(|e| e.source).collect();
    if seen.retain(|id| cached.iter().any(|c| c == id)) {
        save_seen(&seen, cache);
    }
    Ok(all_ok)
}

struct Recorder<'a> {
    cache: &'a Cache,
    seen: &'a mut Seen,
    boot: Option<&'a str>,
}

impl Recorder<'_> {
    /// Cache one result, reporting a failure on stderr, and note when the
    /// items of a successful one were first seen. Returns whether it passed.
    fn record(&mut self, id: &str, elapsed: Duration, result: Result<Report>) -> Result<bool> {
        let checked_at = crate::now();
        let ok = result.is_ok();
        let outcome = match result {
            Ok(report) => {
                self.seen.observe(id, &report, checked_at, self.boot);
                Outcome::Ok { report }
            }
            Err(err) => {
                eprintln!("tazaa: {id}: {err:#}");
                Outcome::Error {
                    message: format!("{err:#}"),
                }
            }
        };
        self.cache.write(&CacheEntry {
            source: id.to_string(),
            checked_at,
            duration_ms: elapsed.as_millis() as u64,
            outcome,
        })?;
        if ok {
            save_seen(self.seen, self.cache);
        }
        Ok(ok)
    }
}

/// The record is a convenience for the age rules: failing to write it is
/// worth a warning, not a failed refresh.
fn save_seen(seen: &Seen, cache: &Cache) {
    if let Err(err) = seen.save(cache) {
        eprintln!("tazaa: {err:#}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::report::Item;
    use std::path::PathBuf;

    /// A test-only source whose check runs a shell script through `run`, and
    /// can be made slow in places no kill reaches.
    #[derive(Default)]
    struct Script {
        id: &'static str,
        script: &'static str,
        /// Before running the script.
        spin: Option<Duration>,
        /// After running the script.
        spin_after: Option<Duration>,
        slow_detect: Option<Duration>,
    }

    impl Source for Script {
        fn id(&self) -> &'static str {
            self.id
        }
        fn detect(&self) -> bool {
            if let Some(spin) = self.slow_detect {
                thread::sleep(spin);
            }
            true
        }
        fn check(&self) -> Result<Report> {
            if let Some(spin) = self.spin {
                thread::sleep(spin);
            }
            let out = source::run("/bin/sh", &["-c", self.script])?;
            if let Some(spin) = self.spin_after {
                thread::sleep(spin);
            }
            Ok(Report {
                items: out
                    .lines()
                    .map(|name| Item {
                        name: name.into(),
                        current: None,
                        available: None,
                        severity: Default::default(),
                        detail: None,
                    })
                    .collect(),
                ..Report::default()
            })
        }
    }

    fn job(id: &'static str, script: &'static str, timeout_ms: u64) -> (Box<dyn Source>, Settings) {
        (
            Box::new(Script {
                id,
                script,
                ..Script::default()
            }),
            Settings {
                enabled: Enabled::Auto,
                interval: Duration::from_secs(3600),
                timeout: Duration::from_millis(timeout_ms),
            },
        )
    }

    fn cache(name: &str) -> (Cache, PathBuf) {
        let dir = std::env::temp_dir().join(format!("tazaa-refresh-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        (Cache::at(&dir), dir)
    }

    fn outcome(cache: &Cache, id: &str) -> Outcome {
        cache
            .read_all()
            .into_iter()
            .find(|e| e.source == id)
            .unwrap()
            .outcome
    }

    #[test]
    fn hung_source_is_stopped_while_others_finish() {
        let (cache, dir) = cache("hung");
        let started = Instant::now();
        let ok = check_all(
            &cache,
            vec![
                job("slow", "exec /bin/sleep 30", 500),
                job("quick", "echo pkg", 10_000),
            ],
            false,
            GRACE,
        )
        .unwrap();
        assert!(!ok);
        assert!(started.elapsed() < Duration::from_secs(5));
        match outcome(&cache, "slow") {
            Outcome::Error { message } => {
                assert!(message.starts_with("timed out after 500ms"), "{message}")
            }
            other => panic!("{other:?}"),
        }
        match outcome(&cache, "quick") {
            Outcome::Ok { report } => assert_eq!(report.items[0].name, "pkg"),
            other => panic!("{other:?}"),
        }
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn watchdog_records_a_check_stuck_outside_any_command() {
        let (cache, dir) = cache("stuck");
        for (name, stuck) in [
            (
                "check",
                Script {
                    id: "stuck",
                    script: "true",
                    spin: Some(Duration::from_secs(30)),
                    ..Script::default()
                },
            ),
            (
                "detect",
                Script {
                    id: "stuck",
                    script: "true",
                    slow_detect: Some(Duration::from_secs(30)),
                    ..Script::default()
                },
            ),
        ] {
            let (_, settings) = job("stuck", "", 200);
            let started = Instant::now();
            let ok = check_all(
                &cache,
                vec![(Box::new(stuck), settings), job("quick", "true", 10_000)],
                true,
                Duration::from_millis(200),
            )
            .unwrap();
            assert!(!ok, "{name}");
            assert!(started.elapsed() < Duration::from_secs(5), "{name}");
            assert_eq!(
                outcome(&cache, "stuck"),
                Outcome::Error {
                    message: "timed out after 200ms".into()
                },
                "{name}"
            );
            assert!(matches!(outcome(&cache, "quick"), Outcome::Ok { .. }));
        }
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn check_that_finishes_late_counts_as_timed_out() {
        let (cache, dir) = cache("late");
        let late = Script {
            id: "late",
            script: "true",
            spin_after: Some(Duration::from_millis(600)),
            ..Script::default()
        };
        let (_, settings) = job("late", "", 300);
        assert!(!check_all(&cache, vec![(Box::new(late), settings)], false, GRACE).unwrap());
        assert_eq!(
            outcome(&cache, "late"),
            Outcome::Error {
                message: "timed out after 300ms".into()
            }
        );
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn first_seen_survives_failures_and_follows_the_cache() {
        let (cache, dir) = cache("seen");
        let run = |jobs| check_all(&cache, jobs, true, GRACE).unwrap();
        assert!(run(vec![
            job("a", "echo pkg", 10_000),
            job("b", "echo x", 10_000)
        ]));
        let first = Seen::load(&cache);
        let since = first.named_since("a", "pkg").unwrap();
        assert!(first.named_since("b", "x").is_some());
        // Backdate it so a later sighting would be told apart.
        let mut backdated = Seen::default();
        backdated.observe("a", &report_of(&cache, "a"), since - 100, None);
        backdated.observe("b", &report_of(&cache, "b"), since - 100, None);
        backdated.save(&cache).unwrap();

        // A failed check keeps the record; a successful one keeps the time.
        assert!(!run(vec![
            job("a", "exit 3", 10_000),
            job("b", "echo x", 10_000)
        ]));
        let seen = Seen::load(&cache);
        assert_eq!(seen.named_since("a", "pkg"), Some(since - 100));
        assert_eq!(seen.named_since("b", "x"), Some(since - 100));

        // A source whose cache file is gone is forgotten.
        cache.remove("b");
        assert!(run(vec![job("a", "echo pkg", 10_000)]));
        let seen = Seen::load(&cache);
        assert_eq!(seen.named_since("a", "pkg"), Some(since - 100));
        assert_eq!(seen.named_since("b", "x"), None);
        std::fs::remove_dir_all(dir).unwrap();
    }

    fn report_of(cache: &Cache, id: &str) -> Report {
        match outcome(cache, id) {
            Outcome::Ok { report } => report,
            other => panic!("{other:?}"),
        }
    }

    fn entry(outcome: Outcome, checked_at: u64) -> CacheEntry {
        CacheEntry {
            source: "x".into(),
            checked_at,
            duration_ms: 0,
            outcome,
        }
    }

    #[test]
    fn freshness() {
        let hour = Duration::from_secs(3600);
        let ok = Outcome::Ok {
            report: Report::default(),
        };
        let err = Outcome::Error {
            message: "no network".into(),
        };
        assert!(is_fresh(&entry(ok.clone(), 10_000), hour, 10_000 + 3599));
        assert!(!is_fresh(&entry(ok.clone(), 10_000), hour, 10_000 + 3600));
        // Errors are retried sooner.
        assert!(is_fresh(&entry(err.clone(), 10_000), hour, 10_000 + 899));
        assert!(!is_fresh(&entry(err.clone(), 10_000), hour, 10_000 + 900));
        assert!(!is_fresh(
            &entry(err, 10_000),
            Duration::from_secs(60),
            10_000 + 60
        ));
        // A check stamped in the future is redone.
        assert!(!is_fresh(&entry(ok.clone(), 20_000), hour, 10_000));
        assert!(!is_fresh(&entry(ok, 10_000), Duration::ZERO, 10_000));
    }
}
