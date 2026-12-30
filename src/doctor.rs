//! `tazaa doctor`: why am I not seeing what I expect?
//!
//! It looks at the config, the cache and the machine (which tools are
//! present, whether the background timer and the shell hook are installed)
//! and explains what it finds, each known problem with the command that
//! fixes it. Every source is detected, as a refresh would, but no check runs
//! and nothing is written: doctor only reads.
//!
//! The exit status is non-zero when a source is in an error state (its last
//! check failed, or its detection hung) or the config is invalid. A missing
//! timer or hook is only a warning: tazaa still works on demand without them.

use std::fmt::Write as _;
use std::io::IsTerminal;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

use crate::cache::Cache;
use crate::config::{self, Config, Enabled, Settings};
use crate::due::{self, Next, Why};
use crate::hook::Shell;
use crate::install::HookRuns;
use crate::report::{CacheEntry, Outcome};
use crate::source::{self, Source, process};

/// The systemd user units `tazaa install` writes.
// Keep in step with the names `tazaa install` uses (`src/install.rs`).
pub const TIMER_UNIT: &str = "tazaa-refresh.timer";
pub const SERVICE_UNIT: &str = "tazaa-refresh.service";
/// Text whose presence in a shell rc file means a hook added by hand is
/// there: the `eval "$(tazaa init bash)"` line, or the pasted snippet's own
/// call, by name or by quoted path (not just any mention of `tazaa banner`,
/// such as an alias). The block `tazaa install` writes is recognised first.
// Keep in step with `tazaa init bash` (`src/hook.rs`).
const HOOK_MARKERS: [&str; 4] = [
    "tazaa init",
    "command tazaa banner",
    "tazaa' init",
    "tazaa' banner",
];
/// Rc files bash reads at startup, relative to the home directory.
const RC_FILES: [&str; 3] = [".bashrc", ".bash_profile", ".profile"];

/// The longest a single detection may take before doctor gives up on it.
const DETECT_LIMIT: Duration = Duration::from_secs(10);
/// The longest a `systemctl` query may take.
const SYSTEMCTL_LIMIT: Duration = Duration::from_secs(3);
/// A source not checked for this many intervals suggests the timer is not
/// running.
const OVERDUE_INTERVALS: u64 = 3;

const BOLD: &str = "\x1b[1m";
const RED: &str = "\x1b[1;31m";
const YELLOW: &str = "\x1b[33m";
const DIM: &str = "\x1b[2m";
const RESET: &str = "\x1b[0m";

/// Gather everything, print it, and say whether all is well.
pub fn run(cache: &Cache) -> ExitCode {
    let diagnosis = diagnose(cache);
    let colour = std::io::stdout().is_terminal()
        && std::env::var_os("NO_COLOR").is_none_or(|v| v.is_empty());
    print!("{}", render(&diagnosis, crate::now(), colour));
    if diagnosis.healthy() {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    }
}

/// Everything doctor found, ready to render.
pub struct Diagnosis {
    pub sources: Vec<SourceState>,
    /// Cache entries no current source owns (a removed plugin, an older or
    /// newer tazaa); `tazaa status` still shows them.
    pub orphans: Vec<String>,
    pub config: ConfigState,
    pub cache_dir: PathBuf,
    pub timer: TimerState,
    /// One per shell worth showing: the login shell's, and any other that
    /// has a hook.
    pub hooks: Vec<ShellHook>,
    /// The running binary, and whether `tazaa` is on PATH (the hook needs it).
    pub binary: Option<PathBuf>,
    pub on_path: bool,
    pub version: &'static str,
    /// `KillUserProcesses=yes` in logind's config and the stale kick would
    /// spawn the refresh in the login session (no user bus or no
    /// `systemd-run`), so logging out ends it.
    pub logind_kills_kick: bool,
    /// When the machine booted, if known: a source checked before it is due.
    pub boot: Option<due::Boot>,
}

pub struct SourceState {
    pub id: String,
    pub settings: Settings,
    /// `None` when detection did not finish in time.
    pub detected: Option<bool>,
    pub entry: Option<CacheEntry>,
}

pub enum ConfigState {
    Missing(PathBuf),
    Valid(PathBuf),
    /// The path (when known) and the parser's message.
    Invalid(Option<PathBuf>, String),
}

pub enum TimerState {
    /// No unit file at the path given.
    NotInstalled(PathBuf),
    /// The unit file exists; what systemd says about it, when it can be asked.
    Installed {
        path: PathBuf,
        /// Whether the service the timer starts is there too.
        service: bool,
        systemd: Option<UnitStatus>,
    },
}

pub struct UnitStatus {
    pub enabled: String,
    pub active: String,
}

pub struct ShellHook {
    pub shell: Shell,
    pub state: HookState,
    /// Whether this is the user's login shell (`$SHELL`), the one a missing
    /// hook is worth a warning for.
    pub login: bool,
    /// Where doctor looked, for "not installed".
    pub looked_in: String,
}

impl ShellHook {
    /// How findings name this hook: bash's as before zsh and fish had one.
    fn name(&self) -> String {
        match self.shell {
            Shell::Bash => "shell hook".into(),
            shell => format!("{} hook", shell.name()),
        }
    }
}

pub enum HookState {
    Installed(PathBuf),
    /// The block `tazaa install` writes, in this file, and what it runs.
    Block(PathBuf, HookRuns),
    NotInstalled,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Level {
    Error,
    Warning,
    Info,
}

/// A known problem, and the command (or step) that fixes it.
#[derive(Debug, PartialEq, Eq)]
pub struct Finding {
    pub level: Level,
    pub problem: String,
    pub fix: String,
}

/// What a source amounts to, given its config and detection.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Status {
    Active,
    NotApplicable,
    Disabled,
    ForcedOn,
    /// Detection did not finish in time.
    Unknown,
}

impl SourceState {
    pub fn status(&self) -> Status {
        match (self.settings.enabled, self.detected) {
            (Enabled::Never, _) => Status::Disabled,
            (Enabled::Always, _) => Status::ForcedOn,
            (Enabled::Auto, Some(true)) => Status::Active,
            (Enabled::Auto, Some(false)) => Status::NotApplicable,
            (Enabled::Auto, None) => Status::Unknown,
        }
    }

    /// Whether a refresh checks this source.
    fn runs(&self) -> bool {
        matches!(self.status(), Status::Active | Status::ForcedOn)
    }

    fn failed(&self) -> Option<&str> {
        match &self.entry {
            Some(CacheEntry {
                outcome: Outcome::Error { message },
                ..
            }) if self.runs() => Some(message),
            _ => None,
        }
    }
}

impl Diagnosis {
    /// No source in an error state and a valid config.
    pub fn healthy(&self) -> bool {
        !self
            .findings(crate::now())
            .iter()
            .any(|f| f.level == Level::Error)
    }

    /// Known problems, most severe first.
    pub fn findings(&self, now: u64) -> Vec<Finding> {
        let mut found = Vec::new();
        let mut add = |level, problem: String, fix: &str| {
            found.push(Finding {
                level,
                problem,
                fix: fix.to_string(),
            })
        };
        if let ConfigState::Invalid(path, message) = &self.config {
            let path = path
                .as_ref()
                .map_or("config file".to_string(), |p| p.display().to_string());
            add(
                Level::Error,
                format!("invalid config: {}", one_line(message)),
                &format!("edit {path}; until then every source uses its defaults"),
            );
        }
        for source in &self.sources {
            let id = clean(&source.id);
            match (source.status(), source.detected) {
                (Status::Unknown, _) => add(
                    Level::Error,
                    format!("{id}: detection did not finish in time"),
                    &format!("set `enabled = true` or `false` in [sources.{id}] to skip detection"),
                ),
                (Status::Disabled, Some(true)) => add(
                    Level::Info,
                    format!("{id}: disabled in the config, but detected on this machine"),
                    &format!("remove `enabled = false` from [sources.{id}] to see its updates"),
                ),
                (Status::ForcedOn, Some(false)) => add(
                    Level::Warning,
                    format!("{id}: `enabled = true` in the config, but its tool was not found"),
                    &format!("install it, or set `enabled = \"auto\"` in [sources.{id}]"),
                ),
                _ => {}
            }
            if !source.runs() {
                continue;
            }
            let Some(entry) = &source.entry else {
                add(
                    Level::Warning,
                    format!("{id}: never checked"),
                    "tazaa refresh",
                );
                continue;
            };
            if let Some(message) = source.failed() {
                add(
                    Level::Error,
                    format!("{id}: last check failed: {}", one_line(message)),
                    "tazaa refresh --force",
                );
            }
            let interval = source.settings.interval.as_secs();
            let age = now.saturating_sub(entry.checked_at);
            if interval > 0 && age > interval.saturating_mul(OVERDUE_INTERVALS) {
                add(
                    Level::Warning,
                    format!(
                        "{id}: last checked {} ago, but due every {}",
                        span(age),
                        config::human(source.settings.interval)
                    ),
                    &format!(
                        "tazaa refresh; is the timer running? `systemctl --user status {TIMER_UNIT}`"
                    ),
                );
            }
            if let Outcome::Ok { report } = &entry.outcome {
                for note in &report.notes {
                    if let Some((problem, fix)) = actionable(note) {
                        add(
                            Level::Warning,
                            format!("{id}: {}", clean(problem)),
                            &clean(fix),
                        );
                    }
                }
            }
        }
        match &self.timer {
            TimerState::NotInstalled(_) => add(
                Level::Warning,
                // As `tazaa install` puts it when it skips the timer.
                "background timer not installed: a refresh starts only when a new shell finds \
                 the cache stale"
                    .into(),
                "tazaa install",
            ),
            TimerState::Installed {
                systemd: Some(unit),
                ..
            } if !unit.enabled.starts_with("enabled") || unit.active != "active" => add(
                Level::Warning,
                format!(
                    "background timer installed but {} and {}",
                    unit.enabled, unit.active
                ),
                &format!("systemctl --user enable --now {TIMER_UNIT}"),
            ),
            TimerState::Installed { .. } => {}
        }
        if self.logind_kills_kick && matches!(self.timer, TimerState::NotInstalled(_)) {
            add(
                Level::Warning,
                "logind has KillUserProcesses=yes: a refresh the banner starts ends at logout"
                    .into(),
                "tazaa install, so the timer refreshes outside the login session",
            );
        }
        if let TimerState::Installed { service: false, .. } = self.timer {
            add(
                Level::Warning,
                format!("background timer installed without {SERVICE_UNIT}"),
                "tazaa install",
            );
        }
        for id in &self.orphans {
            let file = self.cache_dir.join(format!("{id}.json"));
            add(
                Level::Info,
                format!("{}: cached by a source tazaa does not have", clean(id)),
                &format!("rm {}", clean(&file.display().to_string())),
            );
        }
        for hook in &self.hooks {
            match (&hook.state, hook.shell) {
                (HookState::NotInstalled, Shell::Bash) if hook.login => add(
                    Level::Warning,
                    "shell hook not installed: no banner when a shell starts".into(),
                    "tazaa install (or add `eval \"$(tazaa init bash)\"` to ~/.bashrc)",
                ),
                (HookState::NotInstalled, shell) if hook.login => add(
                    Level::Warning,
                    format!(
                        "{} not installed: no banner when {} starts",
                        hook.name(),
                        shell.name()
                    ),
                    "tazaa install",
                ),
                (HookState::Block(_, HookRuns::Binary(exe)), _)
                    if !crate::install::is_executable(exe) =>
                {
                    add(
                        Level::Warning,
                        format!(
                            "the {} runs {}, which is not there any more: no banner when a shell starts",
                            hook.name(),
                            clean(&exe.display().to_string())
                        ),
                        "tazaa install (run from where the binary is now)",
                    )
                }
                (HookState::Block(_, HookRuns::ByName), _) => add(
                    Level::Info,
                    "the shell hook runs `tazaa` by name, which a login shell (ssh) on Debian or Ubuntu \
                     does not find yet; reinstall it to run the binary by its full path"
                        .into(),
                    "tazaa install",
                ),
                _ => {}
            }
        }
        // The hooks `tazaa install` writes run the binary by its path.
        let by_path = self
            .hooks
            .iter()
            .all(|h| matches!(h.state, HookState::Block(_, HookRuns::Binary(_))));
        if !self.on_path && !by_path {
            add(
                Level::Warning,
                "`tazaa` is not on PATH, so the shell hook stays silent".into(),
                "put the tazaa binary in a directory on PATH, e.g. ~/.local/bin",
            );
        }
        found.sort_by_key(|f| f.level);
        found
    }
}

/// A note of the form "<problem>; run `<command>` ...", as the apt source
/// writes about stale package lists, split into problem and fix.
fn actionable(note: &str) -> Option<(&str, &str)> {
    let (problem, rest) = note.split_once("; run `")?;
    let (fix, _) = rest.split_once('`')?;
    Some((problem, fix))
}

/// Read everything doctor needs. Runs detection, never a check, and writes
/// nothing.
pub fn diagnose(cache: &Cache) -> Diagnosis {
    let (config, config_state) = load_config();
    // A source whose own options are invalid cannot be built; the defaults
    // still show the user what doctor knows.
    let sources = source::with_plugins(&config)
        .or_else(|_| source::with_plugins(&Config::default()))
        .map(|(sources, _skipped)| sources)
        .unwrap_or_default();
    let jobs: Vec<(Box<dyn Source>, Settings)> = sources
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
    let cached = cache.read_all();
    let sources = detect_all(jobs, DETECT_LIMIT)
        .into_iter()
        .map(|(id, settings, detected)| SourceState {
            entry: cached.iter().find(|e| e.source == id).cloned(),
            id: id.to_string(),
            settings,
            detected,
        })
        .collect::<Vec<SourceState>>();
    let orphans = cached
        .iter()
        .filter(|e| !sources.iter().any(|s| s.id == e.source))
        .map(|e| e.source.clone())
        .collect();
    let home = std::env::var_os("HOME").map(PathBuf::from);
    Diagnosis {
        sources,
        orphans,
        config: config_state,
        cache_dir: cache.dir().to_path_buf(),
        timer: timer_state(&unit_dir(home.as_deref())),
        hooks: shell_hooks(home.as_deref()),
        binary: std::env::current_exe().ok(),
        on_path: source::find_program("tazaa").is_some(),
        version: env!("CARGO_PKG_VERSION"),
        logind_kills_kick: std::env::current_exe()
            .is_ok_and(|exe| crate::background::launch(&exe) == crate::background::Launch::Direct)
            && kill_user_processes(Path::new("/")) == Some(true),
        boot: due::current_boot(),
    }
}

/// logind's `KillUserProcesses=`, from its config files under `root`, in
/// systemd's order: the first main file found, then drop-ins by name (for
/// a name in several directories, the first directory wins). `None` when
/// none sets it: the compiled-in default varies by distribution.
fn kill_user_processes(root: &Path) -> Option<bool> {
    const DIRS: [&str; 4] = [
        "etc/systemd",
        "run/systemd",
        "usr/local/lib/systemd",
        "usr/lib/systemd",
    ];
    let mut texts: Vec<String> = DIRS
        .iter()
        .find_map(|dir| std::fs::read_to_string(root.join(dir).join("logind.conf")).ok())
        .into_iter()
        .collect();
    let mut drop_ins: std::collections::BTreeMap<std::ffi::OsString, PathBuf> =
        std::collections::BTreeMap::new();
    for dir in DIRS.iter().rev() {
        let Ok(entries) = std::fs::read_dir(root.join(dir).join("logind.conf.d")) else {
            continue;
        };
        for entry in entries.flatten() {
            let name = entry.file_name();
            if Path::new(&name).extension().is_some_and(|e| e == "conf") {
                drop_ins.insert(name, entry.path());
            }
        }
    }
    texts.extend(
        drop_ins
            .values()
            .filter_map(|path| std::fs::read_to_string(path).ok()),
    );
    logind_kill_user_processes(&texts)
}

/// The last `KillUserProcesses=` in a `[Login]` section of `texts`.
fn logind_kill_user_processes(texts: &[String]) -> Option<bool> {
    let mut value = None;
    for text in texts {
        let mut login = false;
        for line in text.lines().map(str::trim) {
            if line.starts_with('[') {
                login = line == "[Login]";
            } else if let Some((key, v)) = line.split_once('=')
                && login
                && key.trim() == "KillUserProcesses"
            {
                value = match v.trim().to_ascii_lowercase().as_str() {
                    "1" | "yes" | "y" | "true" | "t" | "on" => Some(true),
                    "0" | "no" | "n" | "false" | "f" | "off" => Some(false),
                    _ => value,
                };
            }
        }
    }
    value
}

/// The config and what to say about it. An invalid config is reported, not
/// fatal: doctor carries on with the defaults.
fn load_config() -> (Config, ConfigState) {
    let path = match config::path() {
        Ok(path) => path,
        Err(err) => {
            return (
                Config::default(),
                ConfigState::Invalid(None, format!("{err:#}")),
            );
        }
    };
    let checked = config::load().and_then(|config| {
        let (sources, skipped) = source::with_plugins(&config)?;
        let mut known: Vec<&str> = sources.iter().map(|s| s.id()).collect();
        known.extend(skipped.ids.iter().map(String::as_str));
        config.check_known(&known)?;
        Ok(config)
    });
    match checked {
        Ok(config) if path.is_file() => (config, ConfigState::Valid(path)),
        Ok(config) => (config, ConfigState::Missing(path)),
        Err(err) => {
            // The message already names the file; keep only what is wrong.
            let message = format!("{err:#}");
            let prefix = format!("invalid config file {}: ", path.display());
            let message = message
                .strip_prefix(&prefix)
                .unwrap_or(&message)
                .to_string();
            // Fall back to whatever parses, so `enabled = false` still counts
            // when only another table is wrong.
            let config = config::load().unwrap_or_default();
            (config, ConfigState::Invalid(Some(path), message))
        }
    }
}

/// Detect every source on a thread of its own, giving each at most `limit`
/// (or its own timeout, if shorter). Commands a detection runs are killed at
/// the deadline; a detection stuck elsewhere is abandoned and reported as
/// `None`. Results come back in the order given.
fn detect_all(
    jobs: Vec<(Box<dyn Source>, Settings)>,
    limit: Duration,
) -> Vec<(&'static str, Settings, Option<bool>)> {
    let (tx, rx) = mpsc::channel::<(usize, Option<bool>)>();
    let started = Instant::now();
    let mut results: Vec<(&'static str, Settings, Option<bool>)> = Vec::new();
    let mut deadline = started;
    for (index, (source, settings)) in jobs.into_iter().enumerate() {
        results.push((source.id(), settings, None));
        let this_deadline = started + limit.min(settings.timeout);
        deadline = deadline.max(this_deadline);
        let tx = tx.clone();
        let spawned = thread::Builder::new()
            .name(format!("detect-{}", source.id()))
            .spawn(move || {
                let (detected, timed_out) = process::with_deadline(this_deadline, || {
                    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| source.detect()))
                        .unwrap_or(false)
                });
                // A command stopped at the deadline, or an answer that came
                // too late, says nothing about whether the source applies.
                let late = timed_out || Instant::now() > this_deadline;
                let _ = tx.send((index, (!late).then_some(detected)));
            });
        if spawned.is_err() {
            results[index].2 = Some(false);
        }
    }
    drop(tx);
    let mut pending = results.iter().filter(|r| r.2.is_none()).count();
    while pending > 0 {
        match rx.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
            Ok((index, detected)) => {
                results[index].2 = detected;
                pending -= 1;
            }
            Err(_) => break,
        }
    }
    results
}

/// `$XDG_CONFIG_HOME/systemd/user`, falling back to `~/.config/systemd/user`.
fn unit_dir(home: Option<&Path>) -> PathBuf {
    let base = std::env::var_os("XDG_CONFIG_HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .or_else(|| home.map(|h| h.join(".config")))
        .unwrap_or_else(|| PathBuf::from(".config"));
    base.join("systemd/user")
}

fn timer_state(unit_dir: &Path) -> TimerState {
    let path = unit_dir.join(TIMER_UNIT);
    if !path.is_file() {
        return TimerState::NotInstalled(path);
    }
    let systemd = source::find_program("systemctl").and_then(|systemctl| {
        let ask = |verb: &str| systemctl_query(&systemctl, verb);
        Some(UnitStatus {
            enabled: ask("is-enabled")?,
            active: ask("is-active")?,
        })
    });
    TimerState::Installed {
        service: unit_dir.join(SERVICE_UNIT).is_file(),
        path,
        systemd,
    }
}

/// `systemctl --user <verb> <timer>`'s one-word answer. These verbs exit
/// non-zero for "disabled" or "inactive", so only the output counts; `None`
/// when there is no answer (no user manager, e.g. in a container).
fn systemctl_query(systemctl: &Path, verb: &str) -> Option<String> {
    let mut command = Command::new(systemctl);
    command
        .args(["--user", verb, TIMER_UNIT])
        .env("LC_ALL", "C");
    let (output, _) = process::with_deadline(Instant::now() + SYSTEMCTL_LIMIT, || {
        process::capture(command, &format!("systemctl --user {verb}"))
    });
    let stdout = String::from_utf8_lossy(&output.ok()?.stdout).into_owned();
    let word = stdout.lines().next()?.trim();
    // One word such as "enabled", "enabled-runtime" or "inactive"; anything
    // else (an error message) means systemd could not be asked.
    let is_state = !word.is_empty() && word.chars().all(|c| c.is_ascii_lowercase() || c == '-');
    is_state.then(|| word.to_string())
}

/// The hook of each shell worth showing: the login shell's, and any other
/// that has one.
fn shell_hooks(home: Option<&Path>) -> Vec<ShellHook> {
    let login = Shell::login();
    Shell::ALL
        .into_iter()
        .filter_map(|shell| {
            let (state, looked_in) = match shell {
                Shell::Bash => (hook_state(home), format!("~/{}", RC_FILES.join(", ~/"))),
                shell => other_hook_state(shell),
            };
            let login = shell == login;
            (login || !matches!(state, HookState::NotInstalled)).then_some(ShellHook {
                shell,
                state,
                login,
                looked_in,
            })
        })
        .collect()
}

fn hook_state(home: Option<&Path>) -> HookState {
    let Some(home) = home else {
        return HookState::NotInstalled;
    };
    let block = RC_FILES.iter().find_map(|name| {
        let path = home.join(name);
        let text = std::fs::read_to_string(&path).ok()?;
        Some(HookState::Block(path, crate::install::hook_runs(&text)?))
    });
    if let Some(block) = block {
        return block;
    }
    RC_FILES
        .iter()
        .map(|name| home.join(name))
        .find(|path| has_hook_markers(path))
        .map_or(HookState::NotInstalled, HookState::Installed)
}

/// Whether the file at `path` runs a hook added by hand.
fn has_hook_markers(path: &Path) -> bool {
    path.is_file()
        && std::fs::read(path).is_ok_and(|bytes| {
            let text = String::from_utf8_lossy(&bytes);
            text.lines()
                // Ignore comments, whole-line or trailing.
                .map(|line| line.split('#').next().unwrap_or(""))
                .any(|line| HOOK_MARKERS.iter().any(|m| line.contains(m)))
        })
}

/// zsh's or fish's hook, from where `tazaa install` puts it (fish: also a
/// line added by hand to `config.fish`), and where that is.
fn other_hook_state(shell: Shell) -> (HookState, String) {
    let Ok(mut looked_in) = crate::install::hook_files(shell) else {
        return (HookState::NotInstalled, "(no HOME)".into());
    };
    let ours = looked_in.iter().find_map(|path| {
        let text = std::fs::read_to_string(path).ok()?;
        let runs = match shell {
            Shell::Fish => crate::install::fish_runs(&text),
            _ => crate::install::hook_runs(&text),
        }?;
        Some(HookState::Block(path.clone(), runs))
    });
    if let Some(block) = ours {
        return (block, String::new());
    }
    if shell == Shell::Fish {
        looked_in.extend(crate::install::fish_config().ok());
    }
    let shown = looked_in
        .iter()
        .map(|p| p.display().to_string())
        .collect::<Vec<_>>()
        .join(", ");
    let state = looked_in
        .into_iter()
        .find(|p| has_hook_markers(p))
        .map_or(HookState::NotInstalled, HookState::Installed);
    (state, shown)
}

pub fn render(d: &Diagnosis, now: u64, colour: bool) -> String {
    let paint = |code: &str, text: &str| {
        if colour {
            format!("{code}{text}{RESET}")
        } else {
            text.to_string()
        }
    };
    let mut out = String::new();
    let _ = writeln!(out, "{}", paint(BOLD, "Sources"));
    let width = d
        .sources
        .iter()
        .map(|s| &s.id)
        .chain(&d.orphans)
        .map(|id| clean(id).chars().count())
        .max()
        .unwrap_or(0);
    for source in &d.sources {
        let id = clean(&source.id);
        let pad = " ".repeat(width - id.chars().count());
        let (label, detail) = match source.status() {
            Status::Active => ("active", activity(source, now, d.boot.as_ref())),
            Status::ForcedOn => ("forced on", activity(source, now, d.boot.as_ref())),
            Status::NotApplicable => ("not applicable", "not detected on this machine".into()),
            Status::Disabled => ("disabled", "enabled = false in the config".into()),
            Status::Unknown => ("unknown", "detection did not finish".into()),
        };
        let label_pad = " ".repeat(14 - label.len());
        let label = match source.status() {
            Status::Active | Status::ForcedOn if source.failed().is_some() => paint(RED, label),
            Status::Unknown => paint(RED, label),
            Status::NotApplicable | Status::Disabled => paint(DIM, label),
            _ => label.to_string(),
        };
        let _ = writeln!(out, "  {id}{pad}  {label}{label_pad}  {detail}");
        if let Some(message) = source.failed() {
            let indent = " ".repeat(width + 18);
            let _ = writeln!(out, "  {indent}last error: {}", one_line(message));
        }
    }
    for id in &d.orphans {
        let id = clean(id);
        let pad = " ".repeat(width - id.chars().count());
        let label = paint(DIM, "unknown source");
        let _ = writeln!(
            out,
            "  {id}{pad}  {label}  cached result, not from any current source"
        );
    }

    let _ = writeln!(out, "\n{}", paint(BOLD, "Environment"));
    let config = match &d.config {
        ConfigState::Valid(path) => format!("{} (valid)", path.display()),
        ConfigState::Missing(path) => format!("{} (not present; using defaults)", path.display()),
        ConfigState::Invalid(Some(path), _) => {
            format!("{} ({})", path.display(), paint(RED, "invalid"))
        }
        ConfigState::Invalid(None, message) => paint(RED, &one_line(message)),
    };
    let cache = if d.cache_dir.is_dir() {
        format!("{}", d.cache_dir.display())
    } else {
        format!("{} (not created yet)", d.cache_dir.display())
    };
    let timer = match &d.timer {
        TimerState::NotInstalled(path) => format!("not installed (no {})", path.display()),
        TimerState::Installed {
            path,
            systemd: None,
            ..
        } => {
            format!("installed at {} (systemd not reachable)", path.display())
        }
        TimerState::Installed {
            path,
            systemd: Some(unit),
            ..
        } => format!("{}, {} ({})", unit.enabled, unit.active, path.display()),
    };
    let hooks = d.hooks.iter().map(|hook| match &hook.state {
        HookState::Installed(path) | HookState::Block(path, HookRuns::Other) => {
            format!("installed in {}", path.display())
        }
        HookState::Block(path, HookRuns::Binary(exe)) => format!(
            "installed in {}, runs {}{}",
            path.display(),
            exe.display(),
            if crate::install::is_executable(exe) {
                ""
            } else {
                " (missing)"
            }
        ),
        HookState::Block(path, HookRuns::ByName) => format!(
            "installed in {} (older form: runs `tazaa` by name)",
            path.display()
        ),
        HookState::NotInstalled => match hook.shell {
            Shell::Bash => format!("not installed (looked in {})", hook.looked_in),
            shell => format!(
                "not installed for {} (looked in {})",
                shell.name(),
                hook.looked_in
            ),
        },
    });
    let binary = format!(
        "{} {}{}",
        d.binary
            .as_ref()
            .map_or("(unknown)".into(), |p| p.display().to_string()),
        d.version,
        if d.on_path { "" } else { " (not on PATH)" }
    );
    let rows = [("config", config), ("cache", cache), ("timer", timer)]
        .into_iter()
        .chain(hooks.map(|hook| ("hook", hook)))
        .chain([("binary", binary)]);
    for (key, value) in rows {
        let _ = writeln!(out, "  {key:<6}  {value}");
    }

    let findings = d.findings(now);
    let _ = writeln!(out, "\n{}", paint(BOLD, "Problems"));
    if findings.is_empty() {
        let _ = writeln!(out, "  none found");
    }
    for finding in findings {
        let tag = match finding.level {
            Level::Error => paint(RED, "error"),
            Level::Warning => paint(YELLOW, "warn "),
            Level::Info => paint(DIM, "info "),
        };
        let _ = writeln!(out, "  {tag}  {}", finding.problem);
        let _ = writeln!(out, "         fix: {}", finding.fix);
    }
    out
}

/// When an active source was last checked, how long that took, and when the
/// next refresh will check it again ([`crate::due`]).
fn activity(source: &SourceState, now: u64, boot: Option<&due::Boot>) -> String {
    let every = config::human(source.settings.interval);
    let Some(entry) = &source.entry else {
        return format!("never checked (every {every})");
    };
    let checked = if entry.checked_at > now {
        "checked in the future (clock changed?)".to_string()
    } else {
        format!("checked {} ago", span(now - entry.checked_at))
    };
    let due = match due::next_check(entry, source.settings.interval, now, boot) {
        Next::At(at) => format!("next due in {}", span(at - now)),
        Next::Now(Why::BeforeBoot) => "due now (checked before this boot)".to_string(),
        Next::Now(Why::Interval | Why::Future) => "due now".to_string(),
    };
    let failed = if source.failed().is_some() {
        ", failed"
    } else {
        ""
    };
    format!(
        "{checked}{failed}, took {}, {due} (every {every})",
        took(entry.duration_ms)
    )
}

/// A whole number of the largest fitting unit: "45s", "12m", "3h", "2d".
fn span(seconds: u64) -> String {
    match seconds {
        0..60 => format!("{seconds}s"),
        60..3600 => format!("{}m", seconds / 60),
        3600..86400 => format!("{}h", seconds / 3600),
        _ => format!("{}d", seconds / 86400),
    }
}

fn took(ms: u64) -> String {
    match ms {
        0..1000 => format!("{ms}ms"),
        1000..60_000 => format!("{:.1}s", ms as f64 / 1000.0),
        _ => span(ms / 1000),
    }
}

/// Cached text comes from other programs; keep control sequences out of
/// the terminal (as the banner does).
fn clean(text: &str) -> String {
    text.chars().filter(|c| !c.is_control()).collect()
}

/// An error message on one line.
fn one_line(text: &str) -> String {
    clean(&text.split_whitespace().collect::<Vec<_>>().join(" "))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::report::Report;

    fn settings(enabled: Enabled) -> Settings {
        Settings {
            enabled,
            interval: Duration::from_secs(3600),
            timeout: Duration::from_secs(60),
        }
    }

    fn source(
        id: &str,
        enabled: Enabled,
        detected: Option<bool>,
        entry: Option<CacheEntry>,
    ) -> SourceState {
        SourceState {
            id: id.into(),
            settings: settings(enabled),
            detected,
            entry,
        }
    }

    fn entry(id: &str, checked_at: u64, outcome: Outcome) -> CacheEntry {
        CacheEntry {
            source: id.into(),
            checked_at,
            duration_ms: 1500,
            boot_id: None,
            outcome,
        }
    }

    fn ok(notes: &[&str]) -> Outcome {
        Outcome::Ok {
            report: Report {
                notes: notes.iter().map(|n| n.to_string()).collect(),
                ..Report::default()
            },
        }
    }

    fn diagnosis(sources: Vec<SourceState>) -> Diagnosis {
        Diagnosis {
            sources,
            orphans: Vec::new(),
            config: ConfigState::Missing("/c/tazaa/config.toml".into()),
            cache_dir: "/nonexistent/tazaa".into(),
            timer: TimerState::Installed {
                path: "/u/tazaa-refresh.timer".into(),
                service: true,
                systemd: None,
            },
            hooks: vec![ShellHook {
                shell: Shell::Bash,
                state: HookState::Installed("/h/.bashrc".into()),
                login: true,
                looked_in: String::new(),
            }],
            binary: Some("/bin/tazaa".into()),
            on_path: true,
            version: "0.1.0",
            logind_kills_kick: false,
            boot: None,
        }
    }

    #[test]
    fn statuses() {
        assert_eq!(
            source("a", Enabled::Auto, Some(true), None).status(),
            Status::Active
        );
        assert_eq!(
            source("a", Enabled::Auto, Some(false), None).status(),
            Status::NotApplicable
        );
        assert_eq!(
            source("a", Enabled::Auto, None, None).status(),
            Status::Unknown
        );
        assert_eq!(
            source("a", Enabled::Never, Some(true), None).status(),
            Status::Disabled
        );
        assert_eq!(
            source("a", Enabled::Always, Some(false), None).status(),
            Status::ForcedOn
        );
    }

    #[test]
    fn active_source_line_has_age_duration_and_next_due() {
        let now = 10_000;
        let d = diagnosis(vec![
            source(
                "flatpak",
                Enabled::Auto,
                Some(true),
                Some(entry("flatpak", now - 600, ok(&[]))),
            ),
            source("apt", Enabled::Auto, Some(false), None),
        ]);
        let text = render(&d, now, false);
        assert!(
            text.contains("  flatpak  active          checked 10m ago, took 1.5s, next due in 50m (every 1h)\n"),
            "{text}"
        );
        assert!(
            text.contains("  apt      not applicable  not detected on this machine\n"),
            "{text}"
        );
        assert!(text.contains("none found"), "{text}");
        assert!(d.findings(now).is_empty());
    }

    #[test]
    fn a_source_checked_before_the_boot_is_due_now() {
        let now = 10_000;
        let mut d = diagnosis(vec![
            source(
                "fwupd",
                Enabled::Auto,
                Some(true),
                Some(entry("fwupd", now - 600, ok(&[]))),
            ),
            source(
                "flatpak",
                Enabled::Auto,
                Some(true),
                Some(entry("flatpak", now - 60, ok(&[]))),
            ),
        ]);
        d.boot = Some(due::Boot {
            time: now - 300,
            id: None,
        });
        let text = render(&d, now, false);
        assert!(
            text.contains(
                "checked 10m ago, took 1.5s, due now (checked before this boot) (every 1h)\n"
            ),
            "{text}"
        );
        assert!(
            text.contains("checked 1m ago, took 1.5s, next due in 59m (every 1h)\n"),
            "{text}"
        );
        // Unknown boot time: as before.
        d.boot = None;
        let text = render(&d, now, false);
        assert!(
            text.contains("checked 10m ago, took 1.5s, next due in 50m"),
            "{text}"
        );
    }

    #[test]
    fn failed_check_is_an_error_with_its_message() {
        let now = 10_000;
        let failed = Outcome::Error {
            message: "no network\nat all".into(),
        };
        let d = diagnosis(vec![source(
            "brew",
            Enabled::Auto,
            Some(true),
            Some(entry("brew", now - 60, failed)),
        )]);
        let text = render(&d, now, false);
        assert!(
            text.contains("checked 1m ago, failed, took 1.5s, next due in 14m"),
            "{text}"
        );
        assert!(text.contains("last error: no network at all"), "{text}");
        assert_eq!(
            d.findings(now),
            [Finding {
                level: Level::Error,
                problem: "brew: last check failed: no network at all".into(),
                fix: "tazaa refresh --force".into(),
            }]
        );
    }

    #[test]
    fn never_checked_and_overdue_are_warnings() {
        let now = 100_000;
        let d = diagnosis(vec![
            source("a", Enabled::Auto, Some(true), None),
            source(
                "b",
                Enabled::Auto,
                Some(true),
                Some(entry("b", now - 4 * 3600, ok(&[]))),
            ),
            source(
                "c",
                Enabled::Auto,
                Some(true),
                Some(entry("c", now - 2 * 3600, ok(&[]))),
            ),
        ]);
        let findings = d.findings(now);
        assert_eq!(findings.len(), 2, "{findings:?}");
        assert_eq!(findings[0].problem, "a: never checked");
        assert_eq!(
            findings[1].problem,
            "b: last checked 4h ago, but due every 1h"
        );
        assert!(findings.iter().all(|f| f.level == Level::Warning));
        assert!(
            render(&d, now, false)
                .contains("  c  active          checked 2h ago, took 1.5s, due now")
        );
    }

    #[test]
    fn notes_that_name_a_command_become_findings() {
        let d = diagnosis(vec![source(
            "apt",
            Enabled::Auto,
            Some(true),
            Some(entry(
                "apt",
                1,
                ok(&[
                    "package lists are 9 days old; run `sudo apt update` to refresh them",
                    "1 package kept back (held, phased, or needs `sudo apt full-upgrade`)",
                ]),
            )),
        )]);
        assert_eq!(
            d.findings(2),
            [Finding {
                level: Level::Warning,
                problem: "apt: package lists are 9 days old".into(),
                fix: "sudo apt update".into(),
            }]
        );
    }

    #[test]
    fn config_overrides_are_explained() {
        let d = diagnosis(vec![
            source("flatpak", Enabled::Never, Some(true), None),
            source("brew", Enabled::Never, Some(false), None),
            source("apt", Enabled::Always, Some(false), None),
        ]);
        let findings = d.findings(1);
        let problems: Vec<_> = findings
            .iter()
            .map(|f| (f.level, f.problem.as_str()))
            .collect();
        assert_eq!(
            problems,
            [
                (
                    Level::Warning,
                    "apt: `enabled = true` in the config, but its tool was not found"
                ),
                (Level::Warning, "apt: never checked"),
                (
                    Level::Info,
                    "flatpak: disabled in the config, but detected on this machine"
                ),
            ]
        );
        let text = render(&d, 1, false);
        assert!(
            text.contains("brew     disabled        enabled = false in the config"),
            "{text}"
        );
        assert!(
            text.contains("apt      forced on       never checked"),
            "{text}"
        );
        assert!(d.healthy());
    }

    #[test]
    fn invalid_config_and_missing_install_pieces() {
        let mut d = diagnosis(Vec::new());
        d.config = ConfigState::Invalid(
            Some("/c/config.toml".into()),
            "TOML parse error at line 1".into(),
        );
        d.timer = TimerState::NotInstalled("/u/tazaa-refresh.timer".into());
        d.hooks[0].state = HookState::NotInstalled;
        let findings = d.findings(1);
        assert_eq!(findings[0].level, Level::Error);
        assert_eq!(
            findings[0].problem,
            "invalid config: TOML parse error at line 1"
        );
        assert!(findings[0].fix.contains("/c/config.toml"));
        assert!(findings.iter().any(|f| f.fix == "tazaa install"));
        assert!(!d.healthy());

        d.config = ConfigState::Valid("/c/config.toml".into());
        d.timer = TimerState::Installed {
            path: "/u/t".into(),
            service: true,
            systemd: Some(UnitStatus {
                enabled: "disabled".into(),
                active: "inactive".into(),
            }),
        };
        let findings = d.findings(1);
        assert!(
            findings[0].problem.contains("disabled and inactive"),
            "{findings:?}"
        );
        assert!(d.healthy());
    }

    #[test]
    fn logind_killing_the_kick_is_a_warning_only_without_a_timer() {
        let mut d = diagnosis(Vec::new());
        d.logind_kills_kick = true;
        let warned = |d: &Diagnosis| {
            d.findings(1)
                .iter()
                .any(|f| f.problem.contains("KillUserProcesses=yes"))
        };
        assert!(!warned(&d));
        d.timer = TimerState::NotInstalled("/u/tazaa-refresh.timer".into());
        assert!(warned(&d));
        assert!(d.healthy());
        d.logind_kills_kick = false;
        assert!(!warned(&d));
    }

    #[test]
    fn logind_setting_follows_sections_and_the_last_assignment() {
        let texts = |t: &[&str]| t.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert_eq!(logind_kill_user_processes(&texts(&[])), None);
        // The shipped file: commented out.
        assert_eq!(
            logind_kill_user_processes(&texts(&["[Login]\n#KillUserProcesses=no\n"])),
            None
        );
        assert_eq!(
            logind_kill_user_processes(&texts(&["[Login]\nKillUserProcesses = yes\n"])),
            Some(true)
        );
        assert_eq!(
            logind_kill_user_processes(&texts(&[
                "[Login]\nKillUserProcesses=yes\n",
                "[Login]\nKillUserProcesses=no\n"
            ])),
            Some(false)
        );
        assert_eq!(
            logind_kill_user_processes(&texts(&["[Other]\nKillUserProcesses=yes\n"])),
            None
        );
    }

    #[test]
    fn logind_config_files_are_read_in_systemd_order() {
        let root = std::env::temp_dir().join(format!("tazaa-logind-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let write = |rel: &str, text: &str| {
            let path = root.join(rel);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, text).unwrap();
        };
        assert_eq!(kill_user_processes(&root), None);
        write(
            "usr/lib/systemd/logind.conf",
            "[Login]\nKillUserProcesses=yes\n",
        );
        assert_eq!(kill_user_processes(&root), Some(true));
        // /etc replaces the main file in /usr/lib.
        write("etc/systemd/logind.conf", "[Login]\n");
        assert_eq!(kill_user_processes(&root), None);
        // Drop-ins apply after it, by name; /etc wins for the same name.
        write(
            "usr/lib/systemd/logind.conf.d/10-a.conf",
            "[Login]\nKillUserProcesses=yes\n",
        );
        write(
            "usr/lib/systemd/logind.conf.d/20-b.conf",
            "[Login]\nKillUserProcesses=no\n",
        );
        write(
            "etc/systemd/logind.conf.d/20-b.conf",
            "[Login]\nKillUserProcesses=yes\n",
        );
        write(
            "etc/systemd/logind.conf.d/30-c.txt",
            "[Login]\nKillUserProcesses=no\n",
        );
        assert_eq!(kill_user_processes(&root), Some(true));
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn colour_only_when_asked() {
        let d = diagnosis(vec![source("a", Enabled::Auto, None, None)]);
        assert!(!render(&d, 1, false).contains('\x1b'));
        assert!(render(&d, 1, true).contains("\x1b[1;31munknown\x1b[0m"));
    }

    #[test]
    fn actionable_notes() {
        assert_eq!(
            actionable("lists never fetched; run `sudo apt update` to see updates"),
            Some(("lists never fetched", "sudo apt update"))
        );
        assert_eq!(actionable("offline; versions may be out of date"), None);
    }

    /// A source whose detection hangs, or panics.
    struct Stuck(&'static str, Option<Duration>);

    impl Source for Stuck {
        fn id(&self) -> &'static str {
            self.0
        }
        fn detect(&self) -> bool {
            match self.1 {
                Some(spin) => {
                    thread::sleep(spin);
                    true
                }
                None => panic!("detection crashed"),
            }
        }
        fn check(&self) -> anyhow::Result<Report> {
            unreachable!("doctor never checks")
        }
    }

    #[test]
    fn a_late_detection_counts_as_unknown_even_while_others_run() {
        let short = Settings {
            timeout: Duration::from_millis(200),
            ..settings(Enabled::Auto)
        };
        let jobs: Vec<(Box<dyn Source>, Settings)> = vec![
            (
                Box::new(Stuck("late", Some(Duration::from_millis(500)))),
                short,
            ),
            (
                Box::new(Stuck("slow", Some(Duration::from_millis(800)))),
                settings(Enabled::Auto),
            ),
        ];
        let detected: Vec<_> = detect_all(jobs, Duration::from_secs(10))
            .into_iter()
            .map(|(id, _, d)| (id, d))
            .collect();
        assert_eq!(detected, [("late", None), ("slow", Some(true))]);
    }

    #[test]
    fn a_hung_detection_does_not_hang_doctor() {
        let started = Instant::now();
        let jobs: Vec<(Box<dyn Source>, Settings)> = vec![
            (
                Box::new(Stuck("slow", Some(Duration::from_secs(30)))),
                settings(Enabled::Auto),
            ),
            (
                Box::new(Stuck("quick", Some(Duration::ZERO))),
                settings(Enabled::Auto),
            ),
            (Box::new(Stuck("crash", None)), settings(Enabled::Auto)),
        ];
        let results = detect_all(jobs, Duration::from_millis(300));
        assert!(started.elapsed() < Duration::from_secs(5));
        let detected: Vec<_> = results.iter().map(|(id, _, d)| (*id, *d)).collect();
        assert_eq!(
            detected,
            [
                ("slow", None),
                ("quick", Some(true)),
                ("crash", Some(false))
            ]
        );
    }
}
