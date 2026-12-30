//! Keeping the cache fresh behind the user's back: one refresh at a time,
//! and a "stale kick" from the banner that starts one without waiting.
//!
//! # Files in the cache directory
//!
//! All hidden, so [`Cache::read_all`] never mistakes them for entries.
//!
//! - `.refresh.lock`: an advisory `flock` held for the whole of a refresh, so
//!   two refreshes started together (timer, kick, `tazaa refresh`) never both
//!   run. The kernel drops it when the process ends, however it ends, so a
//!   crashed refresh never leaves a stale lock behind.
//! - `.last-refresh`: touched when a refresh completes. Missing means "never
//!   refreshed", which is how the banner notices sources that have never been
//!   checked without running any source's `detect()`.
//! - `.last-attempt`: touched when a refresh starts and when the banner kicks
//!   one. The banner does not kick again within [`KICK_BACKOFF`] of it, so a
//!   refresh that is still running, or that keeps failing before it gets
//!   anywhere (say, a broken config), costs one spawn per back-off rather
//!   than one per shell.
//! - `.first-seen.json`: when each pending item and reboot was first seen,
//!   for the age rules; written by a refresh, read by the readers only when
//!   an age rule is set. See [`crate::seen`].
//!
//! # The kick
//!
//! The banner decides staleness from the cache, the stamps and the boot
//! alone: no subprocess, no `detect()`, lenient config. When a kick is due it starts
//! the refresh and returns at once, never waiting for it:
//!
//! - through `systemctl --user start --no-block` when the unit installed by
//!   `tazaa install` runs this very binary and a user bus is reachable, so the
//!   refresh runs in the service's low-priority cgroup and is logged to the
//!   journal (a oneshot service that is already running is not started twice);
//! - otherwise, when a user bus is reachable and `systemd-run` is on PATH,
//!   as a transient user service (`systemd-run --user --collect`), so the
//!   refresh runs under the user manager rather than in the login session
//!   and survives the session ending even with `KillUserProcesses=yes` in
//!   `logind.conf` (the user manager itself still stops once the user's
//!   last session is gone, unless lingering is enabled). The banner never
//!   waits for `systemd-run`: a detached `/bin/sh` runs it and, if it fails
//!   (an old systemd, a bus that does not answer), runs the refresh itself;
//! - otherwise by spawning `tazaa refresh` itself in a session of its own,
//!   with stdio on `/dev/null`, so closing the terminal (SIGHUP to its
//!   session) does not stop it. `tazaa doctor` says when logind would kill
//!   it at logout.
//!
//! Choosing among these only looks at files and PATH ([`launch`]); nothing
//! is run until the detached spawn.
//!
//! `TAZAA_NO_KICK` set to anything non-empty turns the kick off, for scripts
//! and tests that run `tazaa banner` against a hand-made cache.

use std::cell::LazyCell;
use std::collections::HashMap;
use std::ffi::OsString;
use std::fs::{self, File, OpenOptions};
use std::io::IsTerminal;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result};

use crate::cache::Cache;
use crate::config::{Config, Enabled};
use crate::due::Boot;
use crate::report::CacheEntry;

const LOCK: &str = ".refresh.lock";
const LAST_REFRESH: &str = ".last-refresh";
const LAST_ATTEMPT: &str = ".last-attempt";

/// The banner does not start another refresh within this long of the last
/// one starting.
pub const KICK_BACKOFF: Duration = Duration::from_secs(5 * 60);

/// How long `tazaa status --refresh` waits for a background refresh to
/// finish before showing the cache as it is.
pub const STATUS_WAIT: Duration = Duration::from_secs(30);

/// Held for the duration of a refresh; released when dropped.
pub struct RefreshLock {
    _file: File,
    dir: PathBuf,
}

impl RefreshLock {
    /// Take the lock, or `None` when another refresh holds it.
    pub fn try_acquire(cache: &Cache) -> Result<Option<Self>> {
        let dir = cache.dir().to_path_buf();
        fs::create_dir_all(&dir).with_context(|| format!("creating {}", dir.display()))?;
        let path = dir.join(LOCK);
        let file = OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(&path)
            .with_context(|| format!("opening {}", path.display()))?;
        match file.try_lock() {
            Ok(()) => {
                touch(&dir.join(LAST_ATTEMPT));
                Ok(Some(Self { _file: file, dir }))
            }
            Err(fs::TryLockError::WouldBlock) => Ok(None),
            Err(fs::TryLockError::Error(err)) => {
                Err(err).with_context(|| format!("locking {}", path.display()))
            }
        }
    }

    /// Take the lock, waiting up to `wait` for another refresh to finish.
    pub fn acquire_within(cache: &Cache, wait: Duration) -> Result<Option<Self>> {
        let deadline = Instant::now() + wait;
        loop {
            if let Some(lock) = Self::try_acquire(cache)? {
                return Ok(Some(lock));
            }
            if Instant::now() >= deadline {
                return Ok(None);
            }
            std::thread::sleep(Duration::from_millis(100));
        }
    }

    /// Record that a refresh ran to the end, so the banner knows every
    /// applicable source has been looked at.
    pub fn completed(&self) {
        touch(&self.dir.join(LAST_REFRESH));
    }
}

/// `tazaa refresh`: check what is due, unless another refresh is already
/// doing so. Returns whether every check passed (true when skipped).
pub fn refresh(cache: &Cache, config: &Config, force: bool) -> Result<bool> {
    crate::source::process::stop_on_signal()?;
    let Some(lock) = RefreshLock::try_acquire(cache)? else {
        // Silent under the timer and the kick; a short note for a person.
        if std::io::stdout().is_terminal() {
            println!("tazaa: a refresh is already running; skipping this one");
        }
        return Ok(true);
    };
    let ok = crate::refresh::refresh(cache, config, force)?;
    lock.completed();
    Ok(ok)
}

/// `tazaa status --refresh`: wait a little for a background refresh to
/// finish, then check everything. Returns false when the wait ran out and
/// nothing was checked, so the caller can say the cache may be behind.
pub fn refresh_for_status(cache: &Cache, config: &Config) -> Result<bool> {
    crate::source::process::stop_on_signal()?;
    let lock = match RefreshLock::try_acquire(cache)? {
        Some(lock) => lock,
        None => {
            eprintln!("tazaa: waiting for a background refresh to finish...");
            match RefreshLock::acquire_within(cache, STATUS_WAIT)? {
                Some(lock) => lock,
                None => return Ok(false),
            }
        }
    };
    // A failed check is recorded in the cache and shown by the status view.
    let _ = crate::refresh::refresh(cache, config, true)?;
    lock.completed();
    Ok(true)
}

/// Start a background refresh if the cache is stale, without waiting for
/// it. Called by the banner after printing, so it never prints, never
/// fails, and never blocks on anything but a fork/exec.
pub fn kick_if_stale() {
    if std::env::var_os("TAZAA_NO_KICK").is_some_and(|v| !v.is_empty()) {
        return;
    }
    let Ok(cache) = Cache::default_location() else {
        return;
    };
    let config = crate::config::load_lenient();
    let dir = cache.dir();
    let now = crate::now();
    if !is_due(
        &cache.read_all(),
        &intervals(&config),
        stamp(&dir.join(LAST_REFRESH)),
        stamp(&dir.join(LAST_ATTEMPT)),
        now,
        crate::due::current_boot,
    ) {
        return;
    }
    let _ = fs::create_dir_all(dir);
    touch(&dir.join(LAST_ATTEMPT));
    let Ok(exe) = std::env::current_exe() else {
        return;
    };
    let started = match launch(&exe) {
        Launch::Service(systemctl) => spawn_detached(
            Command::new("/bin/sh")
                .arg("-c")
                .arg(SERVICE_OR_REFRESH)
                .args([
                    "sh".as_ref(),
                    systemctl.as_os_str(),
                    crate::install::SERVICE.as_ref(),
                    canonical(&exe).as_os_str(),
                ]),
        ),
        Launch::Transient(systemd_run) => spawn_detached(
            Command::new("/bin/sh")
                .arg("-c")
                .arg(TRANSIENT_OR_REFRESH)
                .arg("sh")
                .args(transient_args(&systemd_run, &exe, &transient_env())),
        ),
        Launch::Direct => Err(std::io::ErrorKind::NotFound.into()),
    };
    if started.is_err() {
        let _ = spawn_detached(Command::new(&exe).arg("refresh"));
    }
}

/// How the kick starts the refresh.
#[derive(Debug, PartialEq, Eq)]
pub enum Launch {
    /// `systemctl --user start` the installed service; the systemctl to run.
    Service(PathBuf),
    /// A transient user service through this `systemd-run`.
    Transient(PathBuf),
    /// Spawn `tazaa refresh` directly, in the login session.
    Direct,
}

/// How a kick from this binary would start the refresh, from files and PATH
/// alone: no subprocess, nothing that can block.
pub fn launch(exe: &Path) -> Launch {
    // No user bus (e.g. an ssh session without a user manager): systemctl
    // and systemd-run would fail, unseen.
    let bus = std::env::var_os("XDG_RUNTIME_DIR")
        .filter(|d| !d.is_empty())
        .is_some_and(|d| PathBuf::from(d).join("bus").exists());
    if !bus {
        return Launch::Direct;
    }
    choose_launch(
        service_matches(exe),
        crate::source::find_program("systemctl"),
        crate::source::find_program("systemd-run"),
    )
}

/// [`launch`] once a user bus is known to be reachable.
fn choose_launch(
    service_matches: bool,
    systemctl: Option<PathBuf>,
    systemd_run: Option<PathBuf>,
) -> Launch {
    match (service_matches, systemctl, systemd_run) {
        (true, Some(systemctl), _) => Launch::Service(systemctl),
        (_, _, Some(systemd_run)) => Launch::Transient(systemd_run),
        _ => Launch::Direct,
    }
}

/// The interval of every source that may run, by id. Building the sources
/// only reads their options; nothing is detected or run.
fn intervals(config: &Config) -> HashMap<&'static str, Duration> {
    // Plugins included: discovering them only lists a directory.
    let sources = crate::source::with_plugins(config)
        .or_else(|_| crate::source::with_plugins(&Config::default()))
        .map(|(sources, _skipped)| sources)
        .unwrap_or_default();
    sources
        .iter()
        .map(|s| {
            (
                s.id(),
                config.settings(s.id(), s.default_interval(), s.default_timeout()),
            )
        })
        .filter(|(_, settings)| settings.enabled != Enabled::Never)
        .map(|(id, settings)| (id, settings.interval))
        .collect()
}

/// Whether the banner should start a refresh.
///
/// - Not within [`KICK_BACKOFF`] of the last attempt, unless that attempt
///   was stamped before the current boot: nothing from then still runs.
/// - Yes if no refresh has ever completed, or the last one is older than the
///   shortest interval (a source that only now applies, say brew was just
///   installed, has no cache entry to go stale).
/// - Yes if any cached entry of a known, enabled source is due by the same
///   rule the refresh uses ([`crate::due`]): past its interval, failed a
///   while ago, or checked before the boot. Entries of unknown sources are
///   ignored: the refresh would not update them, so they would kick forever.
///
/// A refresh in this boot rechecks every source checked before it and
/// records this boot in each, so the boot alone kicks once, even if the
/// clock is stepped later.
///
/// `boot` reads the current boot ([`crate::due::current_boot`]). It is
/// called only when nothing else decides the answer, so a shell that kicks
/// anyway, or has no source enabled, never reads it.
pub fn is_due(
    entries: &[CacheEntry],
    intervals: &HashMap<&str, Duration>,
    last_refresh: Option<u64>,
    last_attempt: Option<u64>,
    now: u64,
    boot: impl FnOnce() -> Option<Boot>,
) -> bool {
    let boot = LazyCell::new(boot);
    let within = |at: Option<u64>, span: Duration| {
        at.is_some_and(|at| at <= now && now - at < span.as_secs())
    };
    let Some(shortest) = intervals.values().min() else {
        return false;
    };
    if within(last_attempt, KICK_BACKOFF)
        && !last_attempt.is_some_and(|at| crate::due::before_boot(at, boot.as_ref()))
    {
        return false;
    }
    if !within(last_refresh, *shortest) {
        return true;
    }
    let any_due = |boot: Option<&Boot>| {
        entries.iter().any(|entry| {
            intervals
                .get(entry.source.as_str())
                .is_some_and(|interval| !crate::due::is_fresh(entry, *interval, now, boot))
        })
    };
    // The boot is read only if nothing else has decided.
    any_due(None) || any_due(boot.as_ref())
}

/// Whether `tazaa install` wrote a service that runs this very binary. A
/// unit left behind by a binary in another place would run that one, or, if
/// it is gone, skip the run (`ConditionFileIsExecutable`).
fn service_matches(exe: &Path) -> bool {
    let Some(unit) = crate::install::installed_service() else {
        return false;
    };
    let Ok(text) = fs::read_to_string(&unit) else {
        return false;
    };
    text.lines()
        .any(|l| l == crate::install::exec_start(&canonical(exe)))
}

fn canonical(exe: &Path) -> PathBuf {
    fs::canonicalize(exe).unwrap_or_else(|_| exe.to_path_buf())
}

/// What the transient service gets from the banner's environment. The user
/// manager has its own, which need not match the shell's: PATH to find the
/// same tools (brew, ...), and HOME and the XDG dirs so the refresh writes
/// the cache the banner reads, with the config the user edits. An XDG dir
/// the shell leaves unset is passed as its fallback under HOME, so one set
/// in the manager's environment cannot send the refresh elsewhere.
fn transient_env() -> Vec<(&'static str, OsString)> {
    let var = |key| std::env::var_os(key).filter(|v| !v.is_empty());
    let home = var("HOME");
    let under_home = |rel: &str| home.as_ref().map(|h| Path::new(h).join(rel).into());
    [
        ("HOME", home.clone()),
        ("PATH", var("PATH")),
        (
            "XDG_CACHE_HOME",
            var("XDG_CACHE_HOME").or_else(|| under_home(".cache")),
        ),
        (
            "XDG_CONFIG_HOME",
            var("XDG_CONFIG_HOME").or_else(|| under_home(".config")),
        ),
    ]
    .into_iter()
    .filter_map(|(key, value)| Some((key, value?)))
    .collect()
}

/// The arguments for [`TRANSIENT_OR_REFRESH`]: this binary (the fallback),
/// then the whole `systemd-run` command line. Priorities and the accepted
/// exit status are those of the installed service.
fn transient_args(systemd_run: &Path, exe: &Path, env: &[(&str, OsString)]) -> Vec<OsString> {
    let mut args: Vec<OsString> = vec![exe.into(), systemd_run.into()];
    for arg in [
        "--user",
        "--collect",
        "--quiet",
        "--description=Check for pending updates (tazaa stale kick)",
        "--property=Type=exec",
    ] {
        args.push(arg.into());
    }
    args.push(
        format!(
            "--property=SuccessExitStatus={}",
            crate::install::SOURCE_FAILED
        )
        .into(),
    );
    args.push("--nice=19".into());
    args.push("--property=IOSchedulingClass=idle".into());
    for (key, value) in env {
        let mut arg = OsString::from(format!("--setenv={key}="));
        arg.push(value);
        args.push(arg);
    }
    args.push("--".into());
    args.push(exe.into());
    args.push("refresh".into());
    args
}

/// `$1` is this binary, the rest the `systemd-run` command line. With
/// `Type=exec`, `systemd-run` returns once the refresh is running; if it
/// cannot start it, the refresh runs here instead.
const TRANSIENT_OR_REFRESH: &str = r#"exe=$1; shift; "$@" >/dev/null 2>&1 || exec "$exe" refresh"#;

/// `$1` is systemctl, `$2` the service, `$3` this binary.
const SERVICE_OR_REFRESH: &str =
    r#""$1" --user start --no-block "$2" >/dev/null 2>&1 || exec "$3" refresh"#;

/// Spawn `command` in a session of its own with stdio on `/dev/null`, at low
/// priority, and do not wait for it. Once this process exits the child is
/// reparented to init (or the nearest subreaper), which reaps it.
pub fn spawn_detached(command: &mut Command) -> std::io::Result<()> {
    unsafe extern "C" {
        fn setsid() -> i32;
        fn nice(inc: i32) -> i32;
    }
    command
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    // SAFETY: setsid and nice are async-signal-safe and touch only the
    // child; their failure is harmless (the child still runs).
    unsafe {
        command.pre_exec(|| {
            setsid();
            nice(10);
            Ok(())
        });
    }
    command.spawn().map(drop)
}

/// Seconds since the epoch of a stamp file's last modification.
fn stamp(path: &Path) -> Option<u64> {
    let modified = fs::metadata(path).ok()?.modified().ok()?;
    modified
        .duration_since(UNIX_EPOCH)
        .ok()
        .map(|d| d.as_secs())
}

/// Create or update a stamp file. Best effort: a missing stamp only means
/// an extra refresh. Anything but a regular file there (a FIFO would block
/// the open, and with it the shell) is left alone.
fn touch(path: &Path) {
    match fs::metadata(path) {
        Ok(meta) if !meta.is_file() => return,
        Err(err) if err.kind() != std::io::ErrorKind::NotFound => return,
        _ => {}
    }
    let _ = File::create(path).and_then(|f| f.set_modified(SystemTime::now()));
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::report::{Outcome, Report};

    const HOUR: Duration = Duration::from_secs(3600);
    const NOW: u64 = 1_000_000;

    fn entry(source: &str, checked_at: u64, ok: bool) -> CacheEntry {
        CacheEntry {
            source: source.into(),
            checked_at,
            duration_ms: 1,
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

    fn intervals() -> HashMap<&'static str, Duration> {
        HashMap::from([("flatpak", 6 * HOUR), ("fwupd", 24 * HOUR)])
    }

    #[test]
    fn never_refreshed_is_due() {
        assert!(is_due(&[], &intervals(), None, None, NOW, || None));
    }

    #[test]
    fn fresh_cache_is_not_due() {
        let entries = [
            entry("flatpak", NOW - 60, true),
            entry("fwupd", NOW - 60, true),
        ];
        assert!(!is_due(
            &entries,
            &intervals(),
            Some(NOW - 60),
            None,
            NOW,
            || None
        ));
    }

    #[test]
    fn an_entry_past_its_interval_is_due() {
        let entries = [
            entry("flatpak", NOW - 60, true),
            entry("fwupd", NOW - 25 * 3600, true),
        ];
        assert!(is_due(
            &entries,
            &intervals(),
            Some(NOW - 60),
            None,
            NOW,
            || None
        ));
    }

    #[test]
    fn a_failed_check_is_retried_sooner() {
        let entries = [entry("flatpak", NOW - 20 * 60, false)];
        assert!(is_due(
            &entries,
            &intervals(),
            Some(NOW - 60),
            None,
            NOW,
            || None
        ));
        let entries = [entry("flatpak", NOW - 5 * 60, false)];
        assert!(!is_due(
            &entries,
            &intervals(),
            Some(NOW - 60),
            None,
            NOW,
            || None
        ));
    }

    #[test]
    fn an_old_last_refresh_is_due_even_without_entries() {
        // E.g. a source that only now applies.
        assert!(is_due(
            &[],
            &intervals(),
            Some(NOW - 7 * 3600),
            None,
            NOW,
            || None
        ));
        assert!(!is_due(
            &[],
            &intervals(),
            Some(NOW - 5 * 3600),
            None,
            NOW,
            || None
        ));
    }

    #[test]
    fn a_recent_attempt_holds_off_the_kick() {
        assert!(!is_due(
            &[],
            &intervals(),
            None,
            Some(NOW - 60),
            NOW,
            || None
        ));
        assert!(is_due(
            &[],
            &intervals(),
            None,
            Some(NOW - 6 * 60),
            NOW,
            || None
        ));
        // An attempt stamped in the future (clock change) is not trusted.
        assert!(is_due(
            &[],
            &intervals(),
            None,
            Some(NOW + 600),
            NOW,
            || None
        ));
    }

    #[test]
    fn unknown_or_disabled_sources_are_ignored() {
        let entries = [entry("gone", 1, true)];
        assert!(!is_due(
            &entries,
            &intervals(),
            Some(NOW - 60),
            None,
            NOW,
            || None
        ));
        assert!(!is_due(&[], &HashMap::new(), None, None, NOW, || None));
    }

    /// Reads a boot at `time` whose id is "this".
    fn booted(time: u64) -> impl Fn() -> Option<Boot> + Copy {
        move || {
            Some(Boot {
                time,
                id: Some("this".into()),
            })
        }
    }

    fn in_this_boot(mut entry: CacheEntry) -> CacheEntry {
        entry.boot_id = Some("this".into());
        entry
    }

    #[test]
    fn a_check_before_the_boot_kicks_once() {
        let boot = booted(NOW - 600);
        // Checked, attempted and refreshed an hour ago, before a boot ten
        // minutes ago.
        let before = [
            entry("flatpak", NOW - 3600, true),
            entry("fwupd", NOW - 3600, true),
        ];
        let hour_ago = Some(NOW - 3600);
        assert!(!is_due(
            &before,
            &intervals(),
            hour_ago,
            hour_ago,
            NOW,
            || None
        ));
        assert!(is_due(&before, &intervals(), hour_ago, hour_ago, NOW, boot));
        // Rechecked in this boot, successfully or not: no second kick, even
        // once the back-off has passed.
        let after = [
            in_this_boot(entry("flatpak", NOW - 400, true)),
            in_this_boot(entry("fwupd", NOW - 400, false)),
        ];
        let then = Some(NOW - 400);
        assert!(!is_due(&after, &intervals(), then, then, NOW, boot));
        // Nor after the clock is stepped forward, taking the boot time past
        // the recheck (and the stamps) with it.
        assert!(!is_due(
            &after,
            &intervals(),
            then,
            then,
            NOW,
            booted(NOW - 300)
        ));
        // A failed recheck is retried after 15 minutes, as before.
        assert!(is_due(&after, &intervals(), then, then, NOW + 600, boot));
    }

    #[test]
    fn an_attempt_before_the_boot_does_not_hold_off_the_kick() {
        let entries = [entry("fwupd", NOW - 240, true)];
        // Attempted 4 minutes ago, then rebooted 2 minutes ago.
        let at = Some(NOW - 240);
        assert!(is_due(
            &entries,
            &intervals(),
            at,
            at,
            NOW,
            booted(NOW - 120)
        ));
        assert!(!is_due(&entries, &intervals(), at, at, NOW, || None));
        // Attempted in this boot: the back-off holds.
        assert!(!is_due(
            &entries,
            &intervals(),
            at,
            at,
            NOW,
            booted(NOW - 300)
        ));
    }

    #[test]
    fn the_boot_is_read_only_when_it_decides() {
        let read = std::cell::Cell::new(0);
        let boot = || {
            read.set(read.get() + 1);
            booted(NOW - 30)()
        };
        // Never refreshed: due without it.
        assert!(is_due(&[], &intervals(), None, None, NOW, boot));
        assert_eq!(read.get(), 0);
        let fresh = [entry("fwupd", NOW - 60, true)];
        assert!(is_due(
            &fresh,
            &intervals(),
            Some(NOW - 60),
            None,
            NOW,
            boot
        ));
        assert_eq!(read.get(), 1);
    }

    #[test]
    fn a_future_last_refresh_is_due() {
        assert!(is_due(
            &[],
            &intervals(),
            Some(NOW + 3600),
            None,
            NOW,
            || None
        ));
    }

    #[test]
    fn launch_prefers_the_service_then_systemd_run_then_a_direct_spawn() {
        let systemctl = || Some(PathBuf::from("/usr/bin/systemctl"));
        let systemd_run = || Some(PathBuf::from("/usr/bin/systemd-run"));
        assert_eq!(
            choose_launch(true, systemctl(), systemd_run()),
            Launch::Service("/usr/bin/systemctl".into())
        );
        // No service of ours (no timer, or one for another binary).
        assert_eq!(
            choose_launch(false, systemctl(), systemd_run()),
            Launch::Transient("/usr/bin/systemd-run".into())
        );
        assert_eq!(
            choose_launch(true, None, systemd_run()),
            Launch::Transient("/usr/bin/systemd-run".into())
        );
        assert_eq!(choose_launch(false, systemctl(), None), Launch::Direct);
        assert_eq!(choose_launch(true, None, None), Launch::Direct);
    }

    #[test]
    fn transient_args_pass_the_environment_and_end_with_the_refresh() {
        let env = [("PATH", OsString::from("/a b:/c")), ("HOME", "/h".into())];
        let args = transient_args(Path::new("/s/systemd-run"), Path::new("/t/tazaa"), &env);
        let args: Vec<&str> = args.iter().map(|a| a.to_str().unwrap()).collect();
        // The fallback binary, then the command line.
        assert_eq!(&args[..3], ["/t/tazaa", "/s/systemd-run", "--user"]);
        assert!(args.contains(&"--collect"));
        assert!(args.contains(&"--setenv=PATH=/a b:/c"));
        assert!(args.contains(&"--setenv=HOME=/h"));
        assert_eq!(&args[args.len() - 3..], ["--", "/t/tazaa", "refresh"]);
    }

    #[test]
    fn lock_admits_one_holder_at_a_time() {
        let dir = std::env::temp_dir().join(format!("tazaa-lock-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let cache = Cache::at(&dir);
        let first = RefreshLock::try_acquire(&cache).unwrap().unwrap();
        assert!(RefreshLock::try_acquire(&cache).unwrap().is_none());
        let started = Instant::now();
        assert!(
            RefreshLock::acquire_within(&cache, Duration::from_millis(300))
                .unwrap()
                .is_none()
        );
        assert!(started.elapsed() >= Duration::from_millis(300));
        assert!(stamp(&dir.join(LAST_ATTEMPT)).is_some());
        assert!(stamp(&dir.join(LAST_REFRESH)).is_none());
        first.completed();
        assert!(stamp(&dir.join(LAST_REFRESH)).is_some());
        drop(first);
        assert!(RefreshLock::try_acquire(&cache).unwrap().is_some());
        fs::remove_dir_all(dir).unwrap();
    }
}
