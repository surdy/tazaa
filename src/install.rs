//! `tazaa install` and `tazaa uninstall`: a systemd user timer that keeps the
//! cache fresh, and the shell hook in `~/.bashrc`, `~/.zshrc` or fish's
//! `conf.d`.
//!
//! Everything is per-user and nothing needs root. The units go in
//! `$XDG_CONFIG_HOME/systemd/user` (falling back to `~/.config/systemd/user`)
//! and run this binary by its absolute path, as it was when `install` ran.
//! If that file later disappears the service's `ConditionFileIsExecutable`
//! makes systemd skip the runs quietly instead of failing them every hour,
//! and the banner's stale kick, which compares the unit with its own path,
//! falls back to spawning the refresh itself. Running `install` again from
//! the new location rewrites the units.
//!
//! With `--no-timer`, or without a systemd user instance to enable the timer
//! in (a container, WSL without systemd), only the hook is added and
//! `install` still succeeds: the banner's stale kick, spawned directly, then
//! keeps the cache fresh. Only a failure with systemd present is an error.
//!
//! The hook is one line between marker comments, so re-running `install`
//! updates it in place and `uninstall` removes exactly those lines. It too
//! runs the binary by its absolute path (see [`crate::hook::self_path`] for
//! which one), since a login shell on Debian and Ubuntu reads `~/.bashrc`
//! before `~/.local/bin` is on PATH, and checks first that the file is
//! there, so a moved or deleted binary leaves shells silent. Blocks written
//! by older versions, which ran `tazaa` by name, are replaced the same way.
//!
//! zsh gets the same block in `${ZDOTDIR:-$HOME}/.zshrc`. fish gets a file
//! of its own, `$XDG_CONFIG_HOME/fish/conf.d/tazaa.fish`, which fish reads
//! at every start: nothing in `config.fish` is touched, and `uninstall`
//! deletes the file, but only if its first line says `install` wrote it.
//! The fish file holds the hook itself rather than running `init fish`, so
//! a fish start costs no extra process.
//!
//! `install` sets up the login shell (`$SHELL`, bash if it is none of the
//! three) and refreshes any other shell's hook it wrote before, so that
//! running it again after moving the binary fixes every hook; `--shell`
//! names the shells instead. `uninstall` removes the hooks of all three.

use std::fs;
use std::io::Write as _;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode};

use anyhow::{Context, Result, bail};

use crate::hook::Shell;

pub const SERVICE: &str = "tazaa-refresh.service";
pub const TIMER: &str = "tazaa-refresh.timer";

/// `tazaa refresh` exits with this when it ran but a source's check failed.
/// The failure is recorded in the cache and shown by `tazaa status`, so the
/// service treats it as success; any other failure (a broken config, an
/// unwritable cache) still fails the unit and shows in `systemctl --user
/// status`.
pub const SOURCE_FAILED: u8 = 3;

const BEGIN: &str =
    "# >>> tazaa: show pending updates at shell start (added by `tazaa install`) >>>";
const END: &str = "# <<< tazaa <<<";
/// The line older versions put in the block: `tazaa` by name.
const OLD_HOOK: &str = r#"eval "$(tazaa init bash 2>/dev/null)""#;

/// The block's line for the binary at `exe`, in bash's or zsh's rc file.
pub fn hook_line(shell: Shell, exe: &str) -> String {
    let exe = crate::hook::quote(exe);
    let shell = shell.name();
    format!(r#"if [ -x {exe} ]; then eval "$({exe} init {shell} 2>/dev/null)"; fi"#)
}

/// The first line of the fish file `install` writes: how `uninstall` tells
/// it from a file of the user's own.
const FISH_HEADER: &str = "# Written by `tazaa install`; `tazaa uninstall` removes this file.";

/// The whole fish hook file for the binary at `exe`.
pub fn fish_file_text(exe: &str) -> String {
    format!(
        "{FISH_HEADER}\n{}",
        crate::hook::snippet(Shell::Fish, Some(Path::new(exe)))
    )
}

/// What the fish file `text` runs, or `None` if `install` did not write it.
pub fn fish_runs(text: &str) -> Option<HookRuns> {
    if text.lines().next() != Some(FISH_HEADER) {
        return None;
    }
    let binary = text.lines().find_map(|line| {
        let (_, rest) = line.split_once("; and test -x ")?;
        let (exe, _) = crate::hook::fish_unquote(rest)?;
        (fish_file_text(&exe) == text).then(|| PathBuf::from(exe))
    });
    Some(binary.map_or(HookRuns::Other, HookRuns::Binary))
}

/// What the hook block in an rc file runs.
#[derive(Debug, PartialEq, Eq)]
pub enum HookRuns {
    /// The binary at this path, as [`hook_line`] writes it.
    Binary(PathBuf),
    /// `tazaa` by name: the block an older version wrote.
    ByName,
    /// Something else: the block was edited by hand.
    Other,
}

/// What the hook block in `text` runs, or `None` without a (whole) block.
pub fn hook_runs(text: &str) -> Option<HookRuns> {
    let (start, end) = find_block(text).ok()??;
    let lines: Vec<&str> = text.lines().collect();
    let inner = &lines[start + 1..end];
    if inner.iter().any(|l| l.trim() == OLD_HOOK) {
        return Some(HookRuns::ByName);
    }
    let binary = inner.iter().find_map(|line| {
        let rest = line.trim().strip_prefix("if [ -x ")?;
        let (exe, _) = crate::hook::unquote(rest)?;
        [Shell::Bash, Shell::Zsh]
            .iter()
            .any(|&shell| hook_line(shell, &exe) == line.trim())
            .then(|| PathBuf::from(exe))
    });
    Some(binary.map_or(HookRuns::Other, HookRuns::Binary))
}

/// Whether `path` is a file that can be run.
pub fn is_executable(path: &Path) -> bool {
    fs::metadata(path).is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
}

/// `$XDG_CONFIG_HOME/systemd/user`, falling back to `~/.config/systemd/user`:
/// where systemd looks for a user's own units.
pub fn unit_dir() -> Result<PathBuf> {
    let base = match std::env::var_os("XDG_CONFIG_HOME").filter(|v| !v.is_empty()) {
        Some(dir) => PathBuf::from(dir),
        None => home()?.join(".config"),
    };
    Ok(base.join("systemd").join("user"))
}

fn home() -> Result<PathBuf> {
    Ok(PathBuf::from(
        std::env::var_os("HOME")
            .filter(|v| !v.is_empty())
            .context("HOME is not set")?,
    ))
}

/// Where `install` puts the hook for `shell`: the rc file holding the
/// block for bash and zsh, the hook's own file for fish.
pub fn hook_file(shell: Shell) -> Result<PathBuf> {
    Ok(match shell {
        Shell::Bash => home()?.join(".bashrc"),
        Shell::Zsh => match std::env::var_os("ZDOTDIR").filter(|v| !v.is_empty()) {
            Some(dir) => PathBuf::from(dir),
            None => match zdotdir_from_zsh() {
                Some(dir) => dir.clone(),
                None => home()?,
            },
        }
        .join(".zshrc"),
        Shell::Fish => config_dir()?.join("fish/conf.d/tazaa.fish"),
    })
}

/// `ZDOTDIR` as zsh sets it for itself, when this process was started
/// without it (from bash, say, while `~/.zshenv` sets it): zsh reads
/// `.zshenv` for every shell, so `zsh -c` tells. Asked once, with a time
/// limit; `None` without zsh on PATH or without a `ZDOTDIR`.
fn zdotdir_from_zsh() -> Option<&'static PathBuf> {
    static DIR: std::sync::OnceLock<Option<PathBuf>> = std::sync::OnceLock::new();
    DIR.get_or_init(|| {
        let zsh = crate::source::find_program("zsh")?;
        let mut command = Command::new(zsh);
        command
            .args(["-c", r#"printf '\n%s' "${ZDOTDIR-}""#])
            .env_remove("ZDOTDIR");
        let limit = std::time::Instant::now() + std::time::Duration::from_secs(3);
        let (out, _) = crate::source::process::with_deadline(limit, || {
            crate::source::process::capture(command, "zsh -c")
        });
        let out = out.ok().filter(|out| out.status.success())?;
        // After whatever `.zshenv` itself printed.
        let text = String::from_utf8(out.stdout).ok()?;
        let dir = PathBuf::from(text.rsplit('\n').next()?);
        dir.is_absolute().then_some(dir)
    })
    .as_ref()
}

/// Every file a hook of `shell` from `install` may be in, the one
/// [`hook_file`] names first. For zsh that is also `~/.zshrc` when
/// `ZDOTDIR` points elsewhere now but did not when `install` ran.
pub fn hook_files(shell: Shell) -> Result<Vec<PathBuf>> {
    let mut files = vec![hook_file(shell)?];
    if shell == Shell::Zsh {
        let home = home()?.join(".zshrc");
        if !files.contains(&home) {
            files.push(home);
        }
    }
    Ok(files)
}

/// `$XDG_CONFIG_HOME`, falling back to `~/.config`.
fn config_dir() -> Result<PathBuf> {
    match std::env::var_os("XDG_CONFIG_HOME").filter(|v| !v.is_empty()) {
        Some(dir) => Ok(PathBuf::from(dir)),
        None => Ok(home()?.join(".config")),
    }
}

/// fish's own startup file, where a hook added by hand would be.
pub fn fish_config() -> Result<PathBuf> {
    Ok(config_dir()?.join("fish/config.fish"))
}

/// [`runs_tazaa`] for `config.fish`, ignoring trailing comments as well
/// (`set -gx TAZAA_NO_KICK 1  # quieter tazaa banner`). `~/.bashrc` keeps
/// the check it had before fish was supported.
fn fish_runs_tazaa(text: &str) -> bool {
    text.lines()
        .any(|line| runs_tazaa(line.split('#').next().unwrap_or("")))
}

/// Whether `text` runs tazaa's hook outside a block of ours: not in a
/// comment, and not merely a mention (`alias up='tazaa banner'`).
fn runs_tazaa(text: &str) -> bool {
    text.lines().any(|line| {
        let line = line.trim_start();
        !line.starts_with('#')
            && !line.starts_with("alias ")
            && ["tazaa init", "tazaa banner", "tazaa' init", "tazaa' banner"]
                .iter()
                .any(|call| line.contains(call))
    })
}

/// A file's text, or `None` if it does not exist.
fn read_optional(path: &Path) -> Result<Option<String>> {
    match fs::read_to_string(path) {
        Ok(text) => Ok(Some(text)),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(err) => Err(err).with_context(|| format!("reading {}", path.display())),
    }
}

/// Whether `install` has put a hook in place for `shell` before.
fn has_our_hook(shell: Shell) -> bool {
    hook_files(shell).unwrap_or_default().iter().any(|path| {
        let Ok(Some(text)) = read_optional(path) else {
            return false;
        };
        match shell {
            Shell::Fish => fish_runs(&text).is_some(),
            Shell::Bash | Shell::Zsh => hook_runs(&text).is_some(),
        }
    })
}

/// The shells `install` sets up when none are named: the login shell, and
/// every other one that already has a hook from an earlier `install`.
fn default_shells() -> Vec<Shell> {
    let login = Shell::login();
    Shell::ALL
        .into_iter()
        .filter(|&shell| shell == login || has_our_hook(shell))
        .collect()
}

/// The service file, if `tazaa install` has written one.
pub fn installed_service() -> Option<PathBuf> {
    let path = unit_dir().ok()?.join(SERVICE);
    path.is_file().then_some(path)
}

/// The service's `ExecStart=` line for this binary. systemd unquotes it,
/// expands `%` specifiers and `$` variables, so all of those are escaped.
pub fn exec_start(exe: &Path) -> String {
    format!("ExecStart={} refresh", quote(&exe.to_string_lossy(), true))
}

fn quote(text: &str, dollar: bool) -> String {
    let mut out = String::from("\"");
    for c in text.chars() {
        match c {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '%' => out.push_str("%%"),
            '$' if dollar => out.push_str("$$"),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

/// Variables the refresh needs to see as the installing shell did: PATH to
/// find the same tools, and the XDG dirs so it writes the cache the banner
/// reads, with the config the user edits.
const KEPT_ENV: [&str; 3] = ["PATH", "XDG_CACHE_HOME", "XDG_CONFIG_HOME"];

/// The [`KEPT_ENV`] variables that are set, from this process.
fn kept_env() -> Vec<(&'static str, String)> {
    KEPT_ENV
        .iter()
        .filter_map(|&key| {
            let value = std::env::var(key).ok().filter(|v| !v.is_empty())?;
            Some((key, value))
        })
        .collect()
}

pub fn service_unit(exe: &Path, env: &[(&str, String)]) -> String {
    let exe_text = exe.to_string_lossy();
    format!(
        "# Written by `tazaa install`; `tazaa uninstall` removes it.
[Unit]
Description=Check for pending updates (tazaa)
Documentation=https://github.com/surdy/tazaa
# Moved or deleted binary: skip the run quietly instead of failing it.
ConditionFileIsExecutable={condition}

[Service]
Type=oneshot
{exec_start}
# {code}: a source's check failed. That is recorded in the cache and shown by
# `tazaa status`, so it does not fail the unit; other errors still do.
SuccessExitStatus={code}
# As in the shell that ran `tazaa install`: the same tools (brew, flatpak,
# ...) on PATH, and the same cache and config directories.
{env}Nice=19
IOSchedulingClass=idle
TimeoutStartSec=30min
",
        condition = exe_text.replace('%', "%%"),
        exec_start = exec_start(exe),
        code = SOURCE_FAILED,
        env = env
            .iter()
            .map(|(key, value)| format!(
                "Environment={}\n",
                quote(&format!("{key}={value}"), false)
            ))
            .collect::<String>(),
    )
}

/// Each refresh skips sources checked within their own interval, so the
/// timer can simply fire often: soon after the user manager starts (login
/// or boot), then hourly, with a missed run made up after sleep or power off.
pub fn timer_unit() -> String {
    "# Written by `tazaa install`; `tazaa uninstall` removes it.
[Unit]
Description=Check for pending updates regularly (tazaa)
Documentation=https://github.com/surdy/tazaa

[Timer]
# Soon after login, then hourly. Each run only checks sources that are due.
OnStartupSec=2min
OnCalendar=hourly
# Catch up on a run missed while the machine was off or asleep.
Persistent=true
RandomizedDelaySec=10min

[Install]
WantedBy=timers.target
"
    .to_string()
}

/// What adding the hook did to the rc file.
#[derive(Debug, PartialEq, Eq)]
pub enum HookChange {
    Added,
    Updated,
    Unchanged,
    /// The file already runs the hook outside our block; nothing added.
    Manual,
    /// fish: a `tazaa.fish` of the user's own is in the way; left alone.
    NotOurs,
}

/// The rc file text with the hook block, holding the line `hook`, added or
/// brought up to date.
pub fn add_hook(text: &str, hook: &str) -> Result<(String, HookChange)> {
    let block = format!("{BEGIN}\n{hook}\n{END}\n");
    if let Some((start, end)) = find_block(text)? {
        let lines: Vec<&str> = text.split_inclusive('\n').collect();
        let current: String = lines[start..=end].concat();
        if current.trim_end() == block.trim_end() {
            return Ok((text.to_string(), HookChange::Unchanged));
        }
        let mut out: String = lines[..start].concat();
        out.push_str(&block);
        out.push_str(&lines[end + 1..].concat());
        return Ok((out, HookChange::Updated));
    }
    if runs_tazaa(text) {
        return Ok((text.to_string(), HookChange::Manual));
    }
    let mut out = text.to_string();
    if !out.is_empty() {
        if !out.ends_with('\n') {
            out.push('\n');
        }
        out.push('\n');
    }
    out.push_str(&block);
    Ok((out, HookChange::Added))
}

/// The rc file text without the hook block (and the blank line `add_hook`
/// put before it), or `None` when there is no block.
pub fn remove_hook(text: &str) -> Result<Option<String>> {
    let Some((mut start, end)) = find_block(text)? else {
        return Ok(None);
    };
    let lines: Vec<&str> = text.split_inclusive('\n').collect();
    if start > 0 && lines[start - 1].trim().is_empty() {
        start -= 1;
    }
    let mut out: String = lines[..start].concat();
    out.push_str(&lines[end + 1..].concat());
    Ok(Some(out))
}

/// Line indices of the begin and end markers.
fn find_block(text: &str) -> Result<Option<(usize, usize)>> {
    let is_begin = |l: &str| l.trim_end().starts_with("# >>> tazaa");
    let is_end = |l: &str| l.trim_end().starts_with("# <<< tazaa");
    let lines: Vec<&str> = text.lines().collect();
    let Some(start) = lines.iter().position(|l| is_begin(l)) else {
        if lines.iter().any(|l| is_end(l)) {
            bail!("found the end marker `{END}` without its begin marker; fix the file by hand");
        }
        return Ok(None);
    };
    match lines[start..].iter().position(|l| is_end(l)) {
        Some(offset) => Ok(Some((start, start + offset))),
        None => {
            bail!("found the begin marker of the tazaa block without `{END}`; fix the file by hand")
        }
    }
}

/// Write a file through a temporary file and a rename, so a crash never
/// leaves it half-written. A symlink (dotfile managers) is followed so the
/// link stays a link, and the file keeps its permissions.
fn write_atomic(path: &Path, text: &str, mode: u32) -> Result<()> {
    let target = fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    let mode = fs::metadata(&target).map_or(mode, |m| m.permissions().mode());
    let dir = target.parent().context("file has no directory")?;
    fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
    let name = target
        .file_name()
        .context("file has no name")?
        .to_string_lossy();
    let tmp = dir.join(format!(".{name}.tazaa.{}.tmp", std::process::id()));
    let result = (|| -> Result<()> {
        let mut file = fs::File::create(&tmp)?;
        file.write_all(text.as_bytes())?;
        file.set_permissions(fs::Permissions::from_mode(mode))?;
        file.sync_all()?;
        fs::rename(&tmp, &target)?;
        Ok(())
    })();
    if result.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    result.with_context(|| format!("writing {}", target.display()))
}

/// Write a unit file, saying whether it changed.
fn write_unit(path: &Path, text: &str) -> Result<&'static str> {
    match fs::read_to_string(path) {
        Ok(old) if old == text => Ok("Unchanged"),
        Ok(_) => {
            write_atomic(path, text, 0o644)?;
            Ok("Updated")
        }
        Err(_) => {
            write_atomic(path, text, 0o644)?;
            Ok("Wrote")
        }
    }
}

/// Run `systemctl --user ...`, failing with its own message.
fn systemctl(args: &[&str]) -> Result<()> {
    let program = crate::source::find_program("systemctl").context("systemctl is not on PATH")?;
    let shown = format!("systemctl --user {}", args.join(" "));
    let run = || {
        Command::new(&program)
            .arg("--user")
            .args(args)
            .stdin(std::process::Stdio::null())
            .output()
    };
    // ETXTBSY: the file was being written as we started it (a package
    // update replacing systemctl, or a test writing its fake). Brief.
    let mut out = run();
    for _ in 0..5 {
        match &out {
            Err(err) if err.raw_os_error() == Some(26) => {
                std::thread::sleep(std::time::Duration::from_millis(50));
                out = run();
            }
            _ => break,
        }
    }
    let out = out.with_context(|| format!("running `{shown}`"))?;
    if !out.status.success() {
        let err = String::from_utf8_lossy(&out.stderr);
        bail!("`{shown}` failed ({}): {}", out.status, err.trim());
    }
    Ok(())
}

/// Collects failures so every step is tried and reported.
struct Steps {
    failed: bool,
}

impl Steps {
    fn run(&mut self, what: &str, result: Result<()>) {
        match result {
            Ok(()) => println!("{what}"),
            Err(err) => {
                self.failed = true;
                eprintln!("tazaa: {err:#}");
            }
        }
    }

    fn code(&self) -> ExitCode {
        if self.failed {
            ExitCode::FAILURE
        } else {
            ExitCode::SUCCESS
        }
    }
}

/// Whether there is a user bus to reach a systemd user instance through.
fn user_bus() -> bool {
    std::env::var_os("XDG_RUNTIME_DIR").is_some_and(|dir| Path::new(&dir).join("bus").exists())
}

/// Whether a failed `systemctl --user` means only that no user manager is
/// running for this session, rather than a real failure: `systemctl` is
/// there, but not the private socket every running user manager creates in
/// `$XDG_RUNTIME_DIR/systemd/`. That is WSL without systemd, a container
/// with `systemctl` (or D-Bus) but no systemd, or `su -` on a systemd
/// machine, where `XDG_RUNTIME_DIR` is not set.
fn no_manager_running() -> bool {
    let private = std::env::var_os("XDG_RUNTIME_DIR")
        .is_some_and(|dir| Path::new(&dir).join("systemd/private").exists());
    !private && crate::source::find_program("systemctl").is_some()
}

/// Why there is no systemd user instance to give the timer to, if there is
/// none: no `systemctl` and no user bus (a container, say).
fn no_user_manager() -> Option<&'static str> {
    (!user_bus() && crate::source::find_program("systemctl").is_none())
        .then_some("no systemd user instance is reachable (no systemctl and no user bus)")
}

/// What runs the refresh when there is no timer: the banner's stale kick.
const WITHOUT_TIMER: &str = "Without the timer, each new shell starts a refresh in the \
    background when the cache is stale; `tazaa refresh` runs one now.";

/// What happened to the timer.
enum TimerOutcome {
    Enabled,
    Skipped,
    Failed,
}

/// Write the units and enable the timer, unless `no_timer` or there is no
/// systemd user instance to enable it in; both of those are fine.
fn install_timer(exe: &Path, no_timer: bool, steps: &mut Steps) -> Result<TimerOutcome> {
    let dir = unit_dir()?;
    let service = dir.join(SERVICE);
    let timer = dir.join(TIMER);
    let skip = |why: Option<&str>| {
        match why {
            Some(why) => eprintln!("tazaa: skipped the background timer: {why}"),
            None => println!("Skipped the background timer (--no-timer)"),
        }
        println!("{WITHOUT_TIMER}");
        if timer.exists() || service.exists() {
            println!(
                "The units from an earlier `tazaa install` are still in {}; `tazaa uninstall` removes them.",
                dir.display()
            );
        }
        Ok(TimerOutcome::Skipped)
    };
    if no_timer {
        return skip(None);
    }
    if let Some(why) = no_user_manager() {
        return skip(Some(why));
    }

    let env = kept_env();
    let mut written = Vec::new();
    for (path, text) in [(&service, service_unit(exe, &env)), (&timer, timer_unit())] {
        match write_unit(path, &text) {
            Ok(what) => {
                if what == "Wrote" {
                    written.push(path);
                }
                println!("{what} {}", path.display());
            }
            Err(err) => {
                steps.run("", Err(err));
                return Ok(TimerOutcome::Failed);
            }
        }
    }
    let enabled = systemctl(&["daemon-reload"])
        .and_then(|()| systemctl(&["enable", "--now", TIMER]))
        .and_then(|()| systemctl(&["start", "--no-block", SERVICE]));
    match enabled {
        Ok(()) => {
            println!("Enabled {TIMER} (soon after login, then hourly) and started a first refresh");
            Ok(TimerOutcome::Enabled)
        }
        // systemctl is there, but no user manager for it to talk to: the
        // same as having no systemctl. The units just written are of no
        // use to anything.
        Err(err) if no_manager_running() => {
            for path in written {
                let _ = fs::remove_file(path);
                println!("Removed {} again", path.display());
            }
            skip(Some(&format!(
                "no systemd user instance is reachable (none is running for this session: {err:#})"
            )))
        }
        Err(err) => {
            steps.run("", Err(err));
            eprintln!(
                "tazaa: the timer is not running; shells still start a refresh when the cache is stale"
            );
            Ok(TimerOutcome::Failed)
        }
    }
}

/// Add or update the hook for `shell` that runs `exe`. Returns the file the
/// outcome is about.
fn add_shell_hook(shell: Shell, exe: &str) -> Result<(PathBuf, HookChange)> {
    let path = hook_file(shell)?;
    if shell != Shell::Fish {
        let text = read_optional(&path)?.unwrap_or_default();
        let (new, change) = add_hook(&text, &hook_line(shell, exe))
            .with_context(|| format!("in {}", path.display()))?;
        if new != text {
            write_atomic(&path, &new, 0o644)?;
        }
        return Ok((path, change));
    }
    let new = fish_file_text(exe);
    let change = match read_optional(&path)? {
        Some(text) if text == new => HookChange::Unchanged,
        Some(text) if fish_runs(&text).is_some() => HookChange::Updated,
        Some(_) => return Ok((path, HookChange::NotOurs)),
        None => {
            let config = fish_config()?;
            if read_optional(&config)?.is_some_and(|text| fish_runs_tazaa(&text)) {
                return Ok((config, HookChange::Manual));
            }
            HookChange::Added
        }
    };
    if change != HookChange::Unchanged {
        write_atomic(&path, &new, 0o644)?;
    }
    Ok((path, change))
}

/// Remove the hook `install` added for `shell`; what to say about it, if
/// anything (an rc file of a shell the user does not have is not worth a
/// line, except `~/.bashrc`, as before zsh and fish were supported).
fn remove_shell_hook(shell: Shell, path: &Path) -> Result<Option<String>> {
    let shown = path.display();
    let Some(text) = read_optional(path)? else {
        return Ok((shell == Shell::Bash).then(|| format!("No tazaa block in {shown}")));
    };
    if shell == Shell::Fish {
        if fish_runs(&text).is_none() {
            return Ok(Some(format!(
                "Left {shown} as it is: `tazaa install` did not write it"
            )));
        }
        fs::remove_file(path).with_context(|| format!("removing {shown}"))?;
        return Ok(Some(format!("Removed {shown}")));
    }
    match remove_hook(&text).with_context(|| format!("in {shown}"))? {
        Some(new) => {
            write_atomic(path, &new, 0o644)?;
            Ok(Some(format!("Removed the shell hook from {shown}")))
        }
        None => Ok(Some(format!("No tazaa block in {shown}"))),
    }
}

/// `tazaa install`; `no_timer` leaves out the systemd timer. `shells` are
/// the shells to add the hook for; none means the default (see the module
/// docs).
pub fn install(no_timer: bool, shells: &[Shell]) -> Result<ExitCode> {
    let exe = std::env::current_exe().context("finding this binary")?;
    let exe = fs::canonicalize(&exe).unwrap_or(exe);
    // The hook keeps a symlink to this binary as it is, so that upgrading
    // what the link points at needs no new `install`.
    let hook_exe = crate::hook::self_path().unwrap_or_else(|| exe.clone());
    for path in [&exe, &hook_exe] {
        match path.to_str() {
            Some(text) if !text.contains('\n') => {}
            _ => bail!(
                "cannot install from a path with a newline in it, or that is not UTF-8: {}",
                path.display()
            ),
        }
    }
    let hook_text = hook_exe.to_str().unwrap_or_default();
    let mut shells = shells.to_vec();
    if shells.is_empty() {
        shells = default_shells();
    }
    let mut steps = Steps { failed: false };
    let timer = install_timer(&exe, no_timer, &mut steps)?;

    for (i, &shell) in shells.iter().enumerate() {
        if shells[..i].contains(&shell) {
            continue;
        }
        match add_shell_hook(shell, hook_text) {
            Ok((path, change)) => {
                let shown = path.display();
                match change {
                    HookChange::Added => println!("Added the shell hook to {shown}"),
                    HookChange::Updated => println!("Updated the shell hook in {shown}"),
                    HookChange::Unchanged => println!("The shell hook is already in {shown}"),
                    HookChange::Manual => println!(
                        "{shown} already runs tazaa outside a tazaa block; left it as it is \
                         (`tazaa uninstall` will not remove that line)"
                    ),
                    HookChange::NotOurs => println!(
                        "{shown} was not written by `tazaa install`; left it as it is, \
                         so fish gets no hook from `tazaa install`"
                    ),
                }
            }
            Err(err) => steps.run("", Err(err)),
        }
    }

    let skipped = matches!(timer, TimerOutcome::Skipped);
    if skipped {
        println!(
            "The shell hook runs this binary by its full path: {}\n\
             If you move or delete it, shells start silently; run `tazaa install` again from the new place.",
            hook_exe.display()
        );
    } else if hook_exe == exe {
        println!(
            "The timer and the shell hook run this binary by its full path: {}",
            exe.display()
        );
    } else {
        println!(
            "The shell hook runs this binary by its full path, {}, and the timer runs {}, where that leads.",
            hook_exe.display(),
            exe.display()
        );
    }
    if !skipped {
        println!(
            "If you move or delete it, both skip their runs quietly; run `tazaa install` again from the new place."
        );
    }
    match crate::source::find_program("tazaa") {
        None => println!(
            "Note: `tazaa` is not on your PATH. The banner works anyway; to type `tazaa`, \
             put {} in a directory on PATH, e.g. ~/.local/bin.",
            exe.display()
        ),
        Some(found) if fs::canonicalize(&found).unwrap_or(found.clone()) != exe => println!(
            "Note: `tazaa` on your PATH is {}, a different binary; typing `tazaa` runs that one.",
            found.display()
        ),
        Some(_) => {}
    }
    Ok(steps.code())
}

pub fn uninstall() -> Result<ExitCode> {
    let dir = unit_dir()?;
    let mut steps = Steps { failed: false };
    let service = dir.join(SERVICE);
    let timer = dir.join(TIMER);
    let had_units = service.exists() || timer.exists();
    // Without systemctl and without a user bus there is no user manager
    // that could have loaded the units (a container, say), so there is
    // nothing to stop. With a bus, a missing systemctl is still an error:
    // the timer may be running.
    let mut systemd = no_user_manager().is_none();
    if had_units && !systemd {
        println!("No systemctl and no user bus, so there is no timer to stop");
    }

    // A failure because no user manager runs for this session (WSL without
    // systemd) means there is no timer to stop here either. Returns
    // whether systemd is still worth asking.
    let stop = |what: &str, args: &[&str], steps: &mut Steps| match systemctl(args) {
        Err(_) if no_manager_running() => {
            println!(
                "No systemd user manager is running for this session, so there is no timer to stop"
            );
            false
        }
        result => {
            steps.run(what, result);
            true
        }
    };
    if systemd && timer.exists() {
        systemd = stop(
            &format!("Disabled and stopped {TIMER}"),
            &["disable", "--now", TIMER],
            &mut steps,
        );
    }
    if systemd && service.exists() {
        // A refresh it started may still be running.
        systemd = stop(
            &format!("Stopped {SERVICE}"),
            &["stop", SERVICE],
            &mut steps,
        );
    }
    // `disable` removes the timer's link; without systemd, do it here, or
    // a user manager started later would find it dangling.
    let wants = dir.join("timers.target.wants").join(TIMER);
    if wants.is_symlink() && fs::remove_file(&wants).is_ok() {
        println!("Removed {}", wants.display());
    }
    for path in [&timer, &service] {
        match fs::remove_file(path) {
            Ok(()) => println!("Removed {}", path.display()),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
            Err(err) => steps.run(
                "",
                Err(err).with_context(|| format!("removing {}", path.display())),
            ),
        }
    }
    if had_units {
        if systemd {
            // Not worth failing over: the units are gone either way.
            let _ = systemctl(&["daemon-reload"]);
        }
    } else {
        println!("No tazaa units in {}", dir.display());
    }

    for shell in Shell::ALL {
        let files = match hook_files(shell) {
            Ok(files) => files,
            Err(err) => {
                steps.run("", Err(err));
                continue;
            }
        };
        for (i, path) in files.iter().enumerate() {
            match remove_shell_hook(shell, path) {
                // A second place only matters when a hook was there.
                Ok(Some(what)) if i == 0 || what.starts_with("Removed") => println!("{what}"),
                Ok(_) => {}
                Err(err) => steps.run("", Err(err)),
            }
        }
    }
    if let Ok(cache) = crate::cache::Cache::default_location() {
        println!(
            "Left the cache in {} (safe to delete)",
            cache.dir().display()
        );
    }
    Ok(steps.code())
}

#[cfg(test)]
mod tests {
    use super::*;

    const EXE: &str = "/home/u/.local/bin/tazaa";

    #[test]
    fn hook_round_trips() {
        let hook = hook_line(Shell::Bash, EXE);
        for original in ["", "alias ll='ls -l'\n", "export A=1"] {
            let (added, change) = add_hook(original, &hook).unwrap();
            assert_eq!(change, HookChange::Added);
            assert!(added.contains(&hook), "{added}");
            assert_eq!(hook_runs(&added), Some(HookRuns::Binary(EXE.into())));
            let (again, change) = add_hook(&added, &hook).unwrap();
            assert_eq!(change, HookChange::Unchanged);
            assert_eq!(again, added);
            let removed = remove_hook(&added).unwrap().unwrap();
            let expected = if original.is_empty() || original.ends_with('\n') {
                original.to_string()
            } else {
                format!("{original}\n")
            };
            assert_eq!(removed, expected);
            assert_eq!(hook_runs(&removed), None);
        }
    }

    #[test]
    fn hook_line_quotes_the_path() {
        let exe = "/opt/my tools/it's/$x/tazaa";
        let line = hook_line(Shell::Bash, exe);
        assert_eq!(
            line,
            r#"if [ -x '/opt/my tools/it'\''s/$x/tazaa' ]; then eval "$('/opt/my tools/it'\''s/$x/tazaa' init bash 2>/dev/null)"; fi"#
        );
        let text = format!("{BEGIN}\n{line}\n{END}\n");
        assert_eq!(hook_runs(&text), Some(HookRuns::Binary(exe.into())));
    }

    #[test]
    fn hook_block_is_updated_in_place() {
        let hook = hook_line(Shell::Bash, EXE);
        let text = format!("a\n{BEGIN}\nold line\n{END}\nb\n");
        assert_eq!(hook_runs(&text), Some(HookRuns::Other));
        let (new, change) = add_hook(&text, &hook).unwrap();
        assert_eq!(change, HookChange::Updated);
        assert_eq!(new, format!("a\n{BEGIN}\n{hook}\n{END}\nb\n"));
        assert_eq!(remove_hook(&new).unwrap().unwrap(), "a\nb\n");
    }

    #[test]
    fn an_old_by_name_block_is_recognised_and_replaced() {
        let old = format!("export A=1\n\n{BEGIN}\n{OLD_HOOK}\n{END}\n");
        assert_eq!(hook_runs(&old), Some(HookRuns::ByName));
        assert_eq!(remove_hook(&old).unwrap().unwrap(), "export A=1\n");
        let (new, change) = add_hook(&old, &hook_line(Shell::Bash, EXE)).unwrap();
        assert_eq!(change, HookChange::Updated);
        assert_eq!(hook_runs(&new), Some(HookRuns::Binary(EXE.into())));
        assert!(!new.contains(OLD_HOOK), "{new}");
        assert_eq!(remove_hook(&new).unwrap().unwrap(), "export A=1\n");
    }

    #[test]
    fn a_hand_written_hook_is_left_alone() {
        let hook = hook_line(Shell::Bash, EXE);
        let text = "eval \"$(tazaa init bash)\"\n";
        assert_eq!(add_hook(text, &hook).unwrap().1, HookChange::Manual);
        assert_eq!(hook_runs(text), None);
        // A commented-out one does not count.
        assert_eq!(
            add_hook("# tazaa banner\n", &hook).unwrap().1,
            HookChange::Added
        );
        assert_eq!(
            add_hook("alias up='tazaa banner'\n", &hook).unwrap().1,
            HookChange::Added
        );
        assert_eq!(remove_hook(text).unwrap(), None);
        // Nor is `tazaa init bash >> ~/.bashrc`, by full path, or a
        // hand-written line that runs it so.
        let pasted = crate::hook::snippet(crate::hook::Shell::Bash, Some(Path::new(EXE)));
        assert_eq!(add_hook(&pasted, &hook).unwrap().1, HookChange::Manual);
        let by_path = format!("eval \"$('{EXE}' init bash)\"\n");
        assert_eq!(add_hook(&by_path, &hook).unwrap().1, HookChange::Manual);
    }

    #[test]
    fn a_broken_block_is_refused() {
        let hook = hook_line(Shell::Bash, EXE);
        assert!(add_hook(&format!("{BEGIN}\n{hook}\n"), &hook).is_err());
        assert!(remove_hook(&format!("{hook}\n{END}\n")).is_err());
        assert_eq!(hook_runs(&format!("{BEGIN}\n{hook}\n")), None);
    }

    #[test]
    fn zsh_block_runs_init_zsh_and_is_recognised() {
        let hook = hook_line(Shell::Zsh, EXE);
        assert_eq!(
            hook,
            format!(r#"if [ -x '{EXE}' ]; then eval "$('{EXE}' init zsh 2>/dev/null)"; fi"#)
        );
        let (added, change) = add_hook("PROMPT='%% '\n", &hook).unwrap();
        assert_eq!(change, HookChange::Added);
        assert_eq!(hook_runs(&added), Some(HookRuns::Binary(EXE.into())));
        assert_eq!(remove_hook(&added).unwrap().unwrap(), "PROMPT='%% '\n");
    }

    #[test]
    fn fish_file_is_recognised_only_when_ours() {
        for exe in [EXE, r"/opt/it's \ here/tazaa"] {
            let text = fish_file_text(exe);
            assert!(text.starts_with(FISH_HEADER), "{text}");
            assert_eq!(fish_runs(&text), Some(HookRuns::Binary(exe.into())));
        }
        let edited = fish_file_text(EXE).replace("banner", "banner --x");
        assert_eq!(fish_runs(&edited), Some(HookRuns::Other));
        let own = crate::hook::snippet(Shell::Fish, Some(Path::new(EXE)));
        assert_eq!(fish_runs(&own), None);
        assert_eq!(fish_runs(""), None);
    }

    #[test]
    fn unit_escapes_the_binary_path() {
        let exe = Path::new("/opt/my tools/50%/$x/ta\"zaa");
        let unit = service_unit(exe, &[("PATH", "/usr/bin:/bin".into())]);
        assert!(
            unit.contains(r#"ExecStart="/opt/my tools/50%%/$$x/ta\"zaa" refresh"#),
            "{unit}"
        );
        assert!(
            unit.contains("ConditionFileIsExecutable=/opt/my tools/50%%/$x/ta\"zaa\n"),
            "{unit}"
        );
        assert!(
            unit.contains("Environment=\"PATH=/usr/bin:/bin\"\n"),
            "{unit}"
        );
        assert!(unit.lines().any(|l| l == exec_start(exe)));
    }
}
