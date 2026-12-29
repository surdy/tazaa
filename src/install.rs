//! `tazaa install` and `tazaa uninstall`: a systemd user timer that keeps the
//! cache fresh, and the shell hook in `~/.bashrc`.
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
//! The hook is one `eval` line between marker comments, so re-running
//! `install` updates it in place and `uninstall` removes exactly those lines.

use std::fs;
use std::io::Write as _;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode};

use anyhow::{Context, Result, bail};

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
const HOOK: &str = r#"eval "$(tazaa init bash 2>/dev/null)""#;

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

fn rc_file() -> Result<PathBuf> {
    Ok(home()?.join(".bashrc"))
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
}

/// The rc file text with the hook block added or brought up to date.
pub fn add_hook(text: &str) -> Result<(String, HookChange)> {
    let block = format!("{BEGIN}\n{HOOK}\n{END}\n");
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
    let manual = text.lines().any(|line| {
        let line = line.trim_start();
        // Not a comment, and not merely a mention (`alias up='tazaa banner'`).
        !line.starts_with('#')
            && !line.starts_with("alias ")
            && (line.contains("tazaa init") || line.contains("tazaa banner"))
    });
    if manual {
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

pub fn install() -> Result<ExitCode> {
    let exe = std::env::current_exe().context("finding this binary")?;
    let exe = fs::canonicalize(&exe).unwrap_or(exe);
    if exe.to_string_lossy().contains('\n') {
        bail!(
            "cannot install from a path with a newline in it: {}",
            exe.display()
        );
    }
    let dir = unit_dir()?;
    let rc = rc_file()?;
    let env = kept_env();
    let mut steps = Steps { failed: false };

    let service = dir.join(SERVICE);
    let timer = dir.join(TIMER);
    let mut units_ok = true;
    for (path, text) in [(&service, service_unit(&exe, &env)), (&timer, timer_unit())] {
        match write_unit(path, &text) {
            Ok(what) => println!("{what} {}", path.display()),
            Err(err) => {
                units_ok = false;
                steps.run("", Err(err));
            }
        }
    }
    if units_ok {
        let enabled = systemctl(&["daemon-reload"])
            .and_then(|()| systemctl(&["enable", "--now", TIMER]))
            .and_then(|()| systemctl(&["start", "--no-block", SERVICE]));
        let warn = enabled.is_err();
        steps.run(
            &format!("Enabled {TIMER} (soon after login, then hourly) and started a first refresh"),
            enabled,
        );
        if warn {
            eprintln!(
                "tazaa: the timer is not running; shells still start a refresh when the cache is stale"
            );
        }
    }
    println!(
        "The service runs this binary by its full path: {}\n\
         If you move or delete it, the timer skips its runs; run `tazaa install` again from the new place.",
        exe.display()
    );

    let hook = (|| -> Result<HookChange> {
        let text = match fs::read_to_string(&rc) {
            Ok(text) => text,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => String::new(),
            Err(err) => return Err(err).with_context(|| format!("reading {}", rc.display())),
        };
        let (new, change) = add_hook(&text).with_context(|| format!("in {}", rc.display()))?;
        if new != text {
            write_atomic(&rc, &new, 0o644)?;
        }
        Ok(change)
    })();
    let rc_shown = rc.display();
    match hook {
        Ok(HookChange::Added) => println!("Added the shell hook to {rc_shown}"),
        Ok(HookChange::Updated) => println!("Updated the shell hook in {rc_shown}"),
        Ok(HookChange::Unchanged) => println!("The shell hook is already in {rc_shown}"),
        Ok(HookChange::Manual) => println!(
            "{rc_shown} already runs tazaa outside a tazaa block; left it as it is \
             (`tazaa uninstall` will not remove that line)"
        ),
        Err(err) => steps.run("", Err(err)),
    }

    match crate::source::find_program("tazaa") {
        None => println!(
            "Note: `tazaa` is not on your PATH, so the hook stays silent until it is \
             (it runs `tazaa` by name). Link {} into a directory on PATH, e.g. ~/.local/bin.",
            exe.display()
        ),
        Some(found) if fs::canonicalize(&found).unwrap_or(found.clone()) != exe => println!(
            "Note: `tazaa` on your PATH is {}, not {}; the hook runs that one.",
            found.display(),
            exe.display()
        ),
        Some(_) => {}
    }
    Ok(steps.code())
}

pub fn uninstall() -> Result<ExitCode> {
    let dir = unit_dir()?;
    let rc = rc_file()?;
    let mut steps = Steps { failed: false };
    let service = dir.join(SERVICE);
    let timer = dir.join(TIMER);
    let had_units = service.exists() || timer.exists();
    // Without systemctl and without a user bus there is no user manager
    // that could have loaded the units (a container, say), so there is
    // nothing to stop. With a bus, a missing systemctl is still an error:
    // the timer may be running.
    let bus =
        std::env::var_os("XDG_RUNTIME_DIR").is_some_and(|dir| Path::new(&dir).join("bus").exists());
    let systemd = bus || crate::source::find_program("systemctl").is_some();
    if had_units && !systemd {
        println!("No systemctl and no user bus, so there is no timer to stop");
    }

    if systemd && timer.exists() {
        steps.run(
            &format!("Disabled and stopped {TIMER}"),
            systemctl(&["disable", "--now", TIMER]),
        );
    }
    if systemd && service.exists() {
        // A refresh it started may still be running.
        steps.run(&format!("Stopped {SERVICE}"), systemctl(&["stop", SERVICE]));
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

    let hook = (|| -> Result<bool> {
        let text = match fs::read_to_string(&rc) {
            Ok(text) => text,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(false),
            Err(err) => return Err(err).with_context(|| format!("reading {}", rc.display())),
        };
        match remove_hook(&text).with_context(|| format!("in {}", rc.display()))? {
            Some(new) => {
                write_atomic(&rc, &new, 0o644)?;
                Ok(true)
            }
            None => Ok(false),
        }
    })();
    match hook {
        Ok(true) => println!("Removed the shell hook from {}", rc.display()),
        Ok(false) => println!("No tazaa block in {}", rc.display()),
        Err(err) => steps.run("", Err(err)),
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

    #[test]
    fn hook_round_trips() {
        for original in ["", "alias ll='ls -l'\n", "export A=1"] {
            let (added, change) = add_hook(original).unwrap();
            assert_eq!(change, HookChange::Added);
            assert!(added.contains(HOOK), "{added}");
            let (again, change) = add_hook(&added).unwrap();
            assert_eq!(change, HookChange::Unchanged);
            assert_eq!(again, added);
            let removed = remove_hook(&added).unwrap().unwrap();
            let expected = if original.is_empty() || original.ends_with('\n') {
                original.to_string()
            } else {
                format!("{original}\n")
            };
            assert_eq!(removed, expected);
        }
    }

    #[test]
    fn hook_block_is_updated_in_place() {
        let text = format!("a\n{BEGIN}\nold line\n{END}\nb\n");
        let (new, change) = add_hook(&text).unwrap();
        assert_eq!(change, HookChange::Updated);
        assert_eq!(new, format!("a\n{BEGIN}\n{HOOK}\n{END}\nb\n"));
        assert_eq!(remove_hook(&new).unwrap().unwrap(), "a\nb\n");
    }

    #[test]
    fn a_hand_written_hook_is_left_alone() {
        let text = "eval \"$(tazaa init bash)\"\n";
        assert_eq!(add_hook(text).unwrap().1, HookChange::Manual);
        // A commented-out one does not count.
        assert_eq!(add_hook("# tazaa banner\n").unwrap().1, HookChange::Added);
        assert_eq!(
            add_hook("alias up='tazaa banner'\n").unwrap().1,
            HookChange::Added
        );
        assert_eq!(remove_hook(text).unwrap(), None);
    }

    #[test]
    fn a_broken_block_is_refused() {
        assert!(add_hook(&format!("{BEGIN}\n{HOOK}\n")).is_err());
        assert!(remove_hook(&format!("{HOOK}\n{END}\n")).is_err());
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
