//! End-to-end runs of `install`/`uninstall`, the refresh lock and the
//! banner's stale kick, all inside a sandboxed HOME with a fake `systemctl`
//! that only records its arguments.

mod common;

use std::fs;
use std::path::PathBuf;
use std::process::{Command, Output, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use common::{Sandbox, fixture, stdout};

/// A sandbox with its own HOME, runtime dir, and `tazaa` on PATH.
struct Home {
    sandbox: Sandbox,
}

impl Home {
    fn new(name: &str) -> Self {
        let sandbox = Sandbox::new(name);
        for dir in ["home", "run", "config", "cache"] {
            fs::create_dir_all(sandbox.root.join(dir)).unwrap();
        }
        std::os::unix::fs::symlink(env!("CARGO_BIN_EXE_tazaa"), sandbox.root.join("bin/tazaa"))
            .unwrap();
        let log = sandbox.root.join("systemctl.log").display().to_string();
        sandbox.fake("systemctl", &format!(r#"echo "$*" >> "{log}""#));
        Self { sandbox }
    }

    fn path(&self, rel: &str) -> PathBuf {
        self.sandbox.root.join(rel)
    }

    /// Nothing from the real environment: no real HOME, units or cache.
    fn command(&self, program: &str, args: &[&str]) -> Command {
        let mut cmd = Command::new(program);
        cmd.args(args)
            .env_clear()
            .env("HOME", self.path("home"))
            .env("PATH", self.path("bin"))
            .env("XDG_CACHE_HOME", self.path("cache"))
            .env("XDG_CONFIG_HOME", self.path("config"))
            .env("XDG_RUNTIME_DIR", self.path("run"))
            // Not the host's boot time: "unknown", unless a test sets one.
            .env("TAZAA_BOOT_TIME", "")
            .stdin(Stdio::null());
        cmd
    }

    fn tazaa(&self, args: &[&str]) -> Output {
        self.command(env!("CARGO_BIN_EXE_tazaa"), args)
            .output()
            .unwrap()
    }

    fn read(&self, rel: &str) -> String {
        fs::read_to_string(self.path(rel)).unwrap_or_default()
    }

    /// A flatpak that takes `secs` to list updates and logs each listing.
    fn slow_flatpak(&self, secs: u32) {
        let log = self.path("flatpak.log").display().to_string();
        self.sandbox.fake(
            "flatpak",
            &format!(
                r#"case "$1 $2" in
  "remote-ls --system") echo run >> "{log}"; /bin/sleep {secs}; /bin/cat "{updates}" ;;
  "list --system") /bin/cat "{installed}" ;;
esac"#,
                updates = fixture("flatpak-remote-ls-updates.txt"),
                installed = fixture("flatpak-list.txt"),
            ),
        );
    }

    fn flatpak_runs(&self) -> usize {
        self.read("flatpak.log").lines().count()
    }

    /// Wait for a background refresh to finish, so nothing is left running
    /// when the sandbox is removed.
    fn wait_for_refresh(&self, within: Duration) -> bool {
        wait_for(within, || self.path("cache/tazaa/.last-refresh").exists())
    }
}

fn wait_for(within: Duration, mut done: impl FnMut() -> bool) -> bool {
    let deadline = Instant::now() + within;
    while Instant::now() < deadline {
        if done() {
            return true;
        }
        thread::sleep(Duration::from_millis(50));
    }
    done()
}

fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

fn exe() -> PathBuf {
    fs::canonicalize(env!("CARGO_BIN_EXE_tazaa")).unwrap()
}

// --- install and uninstall --------------------------------------------------

#[test]
fn install_adds_timer_and_hook_once_and_uninstall_removes_them() {
    let home = Home::new("install");
    let original = "alias ll='ls -l'\n";
    fs::write(home.path("home/.bashrc"), original).unwrap();

    let out = home.tazaa(&["install"]);
    assert!(out.status.success(), "{out:?}");
    let text = stdout(&out);
    assert!(text.contains(&exe().display().to_string()), "{text}");
    assert!(text.contains("Added the shell hook"), "{text}");
    assert!(!text.contains("not on your PATH"), "{text}");

    let service = home.read("config/systemd/user/tazaa-refresh.service");
    let timer = home.read("config/systemd/user/tazaa-refresh.timer");
    assert!(
        service.contains(&format!("ExecStart=\"{}\" refresh", exe().display())),
        "{service}"
    );
    assert!(service.contains("SuccessExitStatus=3"), "{service}");
    assert!(service.contains("IOSchedulingClass=idle"), "{service}");
    // The service writes the cache the banner reads.
    let cache_env = format!(
        "Environment=\"XDG_CACHE_HOME={}\"",
        home.path("cache").display()
    );
    assert!(service.contains(&cache_env), "{service}");
    assert!(timer.contains("OnCalendar=hourly"), "{timer}");
    assert!(timer.contains("Persistent=true"), "{timer}");
    assert_eq!(
        home.read("systemctl.log"),
        "--user daemon-reload\n\
         --user enable --now tazaa-refresh.timer\n\
         --user start --no-block tazaa-refresh.service\n"
    );
    let rc = home.read("home/.bashrc");
    assert!(rc.starts_with(original), "{rc}");
    // The hook runs the binary by its full path, as invoked.
    let hook = format!(
        r#"if [ -x '{exe}' ]; then eval "$('{exe}' init bash 2>/dev/null)"; fi"#,
        exe = exe().display()
    );
    assert_eq!(rc.matches(&hook).count(), 1, "{rc}");

    // Again: nothing duplicated.
    let out = home.tazaa(&["install"]);
    assert!(out.status.success(), "{out:?}");
    assert!(stdout(&out).contains("already in"), "{}", stdout(&out));
    assert!(stdout(&out).contains("Unchanged"), "{}", stdout(&out));
    assert_eq!(home.read("home/.bashrc"), rc);

    fs::write(home.path("systemctl.log"), "").unwrap();
    let out = home.tazaa(&["uninstall"]);
    assert!(out.status.success(), "{out:?}");
    assert!(stdout(&out).contains("Removed the shell hook"), "{out:?}");
    assert!(
        !home
            .path("config/systemd/user/tazaa-refresh.service")
            .exists()
    );
    assert!(
        !home
            .path("config/systemd/user/tazaa-refresh.timer")
            .exists()
    );
    assert_eq!(home.read("home/.bashrc"), original);
    assert_eq!(
        home.read("systemctl.log"),
        "--user disable --now tazaa-refresh.timer\n\
         --user stop tazaa-refresh.service\n\
         --user daemon-reload\n"
    );

    // Nothing left to remove is not an error.
    let out = home.tazaa(&["uninstall"]);
    assert!(out.status.success(), "{out:?}");
    assert!(stdout(&out).contains("No tazaa block"), "{out:?}");
}

#[test]
fn install_without_systemd_skips_the_timer_and_succeeds() {
    // No systemctl and no user bus, as in a container.
    let home = Home::new("install-nosystemd");
    home.sandbox.remove("systemctl");
    let out = home.tazaa(&["install"]);
    assert!(out.status.success(), "{out:?}");
    assert!(
        stderr(&out).contains("skipped the background timer: no systemd user instance"),
        "{out:?}"
    );
    assert!(
        stdout(&out)
            .contains("each new shell starts a refresh in the background when the cache is stale"),
        "{out:?}"
    );
    assert!(stdout(&out).contains("Added the shell hook"), "{out:?}");
    assert!(home.read("home/.bashrc").contains("' init bash"));
    assert!(!home.path("config/systemd/user").exists());

    let out = home.tazaa(&["uninstall"]);
    assert!(out.status.success(), "{out:?}");
    assert!(stdout(&out).contains("Removed the shell hook"), "{out:?}");
}

#[test]
fn install_no_timer_leaves_systemd_alone() {
    let home = Home::new("install-no-timer");
    fs::write(home.path("run/bus"), "").unwrap();
    let out = home.tazaa(&["install", "--no-timer"]);
    assert!(out.status.success(), "{out:?}");
    assert!(stderr(&out).is_empty(), "{out:?}");
    assert!(
        stdout(&out).contains("Skipped the background timer (--no-timer)"),
        "{out:?}"
    );
    assert!(stdout(&out).contains("Added the shell hook"), "{out:?}");
    assert_eq!(home.read("systemctl.log"), "");
    assert!(!home.path("config/systemd/user").exists());

    // Units from an earlier install are left, and said to be.
    assert!(home.tazaa(&["install"]).status.success());
    let out = home.tazaa(&["install", "--no-timer"]);
    assert!(out.status.success(), "{out:?}");
    assert!(stdout(&out).contains("still in"), "{out:?}");
    assert!(
        home.path("config/systemd/user/tazaa-refresh.timer")
            .exists()
    );
}

#[test]
fn install_fails_when_systemd_is_there_but_enabling_fails() {
    let home = Home::new("install-enable-fails");
    fs::write(home.path("run/bus"), "").unwrap();
    // The socket a running user manager creates.
    fs::create_dir_all(home.path("run/systemd")).unwrap();
    fs::write(home.path("run/systemd/private"), "").unwrap();
    home.sandbox.fake(
        "systemctl",
        "echo 'Failed to enable unit: Access denied' >&2; exit 1",
    );
    let out = home.tazaa(&["install"]);
    assert!(!out.status.success(), "{out:?}");
    assert!(stderr(&out).contains("Access denied"), "{out:?}");
    assert!(stderr(&out).contains("the timer is not running"), "{out:?}");
    // The hook is added all the same.
    assert!(stdout(&out).contains("Added the shell hook"), "{out:?}");
}

#[test]
fn install_and_uninstall_succeed_when_systemctl_finds_no_user_manager() {
    // systemctl is there, but no user manager runs for this session: WSL
    // without systemd, or `su -` on a systemd machine.
    let home = Home::new("install-no-manager");
    let log = home.path("systemctl.log").display().to_string();
    home.sandbox.fake(
        "systemctl",
        &format!(
            r#"echo "$*" >> "{log}"; echo 'Failed to connect to bus: No medium found' >&2; exit 1"#
        ),
    );
    let out = home.tazaa(&["install"]);
    assert!(out.status.success(), "{out:?}");
    assert!(
        stderr(&out)
            .contains("skipped the background timer: no systemd user instance is reachable"),
        "{out:?}"
    );
    assert!(stderr(&out).contains("No medium found"), "{out:?}");
    assert!(stdout(&out).contains("Added the shell hook"), "{out:?}");
    // The units it wrote are gone again.
    assert!(
        !home
            .path("config/systemd/user/tazaa-refresh.service")
            .exists()
    );
    assert!(
        !home
            .path("config/systemd/user/tazaa-refresh.timer")
            .exists()
    );

    // Units left from elsewhere: removed, and not an error.
    let units = home.path("config/systemd/user");
    fs::create_dir_all(&units).unwrap();
    fs::write(units.join("tazaa-refresh.timer"), "").unwrap();
    fs::write(units.join("tazaa-refresh.service"), "").unwrap();
    let out = home.tazaa(&["uninstall"]);
    assert!(out.status.success(), "{out:?}");
    assert!(stdout(&out).contains("no timer to stop"), "{out:?}");
    assert!(!units.join("tazaa-refresh.timer").exists());
    assert!(!units.join("tazaa-refresh.service").exists());
}

#[test]
fn uninstall_without_systemctl_removes_everything_and_succeeds() {
    let home = Home::new("uninstall-nosystemd");
    fs::write(home.path("home/.bashrc"), "export A=1\n").unwrap();
    assert!(home.tazaa(&["install"]).status.success());
    home.sandbox.remove("systemctl");
    let out = home.tazaa(&["uninstall"]);
    assert!(out.status.success(), "{out:?}");
    assert!(stderr(&out).is_empty(), "{out:?}");
    assert!(stdout(&out).contains("no timer to stop"), "{out:?}");
    assert!(stdout(&out).contains("Removed the shell hook"), "{out:?}");
    assert!(
        !home
            .path("config/systemd/user/tazaa-refresh.service")
            .exists()
    );
    assert!(
        !home
            .path("config/systemd/user/tazaa-refresh.timer")
            .exists()
    );
    assert_eq!(home.read("home/.bashrc"), "export A=1\n");
}

#[test]
fn uninstall_without_systemd_removes_the_timers_link() {
    let home = Home::new("uninstall-wants");
    assert!(home.tazaa(&["install"]).status.success());
    // What `systemctl enable` makes.
    let wants = home.path("config/systemd/user/timers.target.wants");
    fs::create_dir_all(&wants).unwrap();
    std::os::unix::fs::symlink("../tazaa-refresh.timer", wants.join("tazaa-refresh.timer"))
        .unwrap();
    home.sandbox.remove("systemctl");
    let out = home.tazaa(&["uninstall"]);
    assert!(out.status.success(), "{out:?}");
    assert!(!wants.join("tazaa-refresh.timer").is_symlink(), "{out:?}");
}

#[test]
fn uninstall_without_systemctl_but_with_a_user_bus_fails() {
    // The timer may still be running; succeeding would hide that.
    let home = Home::new("uninstall-nosystemctl-bus");
    assert!(home.tazaa(&["install"]).status.success());
    fs::write(home.path("run/bus"), "").unwrap();
    home.sandbox.remove("systemctl");
    let out = home.tazaa(&["uninstall"]);
    assert!(!out.status.success(), "{out:?}");
    assert!(stderr(&out).contains("systemctl is not on PATH"), "{out:?}");
    assert!(
        !home
            .path("config/systemd/user/tazaa-refresh.timer")
            .exists()
    );
}

#[test]
fn install_warns_when_tazaa_is_not_on_path() {
    let home = Home::new("install-nopath");
    home.sandbox.remove("tazaa");
    let out = home.tazaa(&["install"]);
    assert!(out.status.success(), "{out:?}");
    assert!(stdout(&out).contains("not on your PATH"), "{out:?}");
}

#[test]
fn install_replaces_an_old_hook_and_runs_the_binary_as_found_on_path() {
    let home = Home::new("install-old-hook");
    let old = "export A=1\n\n\
        # >>> tazaa: show pending updates at shell start (added by `tazaa install`) >>>\n\
        eval \"$(tazaa init bash 2>/dev/null)\"\n\
        # <<< tazaa <<<\n";
    fs::write(home.path("home/.bashrc"), old).unwrap();
    // Typed as `tazaa install`: found on PATH, where it is a symlink.
    let out = home.command("tazaa", &["install"]).output().unwrap();
    assert!(out.status.success(), "{out:?}");
    assert!(stdout(&out).contains("Updated the shell hook"), "{out:?}");
    let link = home.path("bin/tazaa");
    let rc = home.read("home/.bashrc");
    // The hook keeps the link, so re-pointing it needs no new install...
    assert_eq!(
        rc,
        format!(
            "export A=1\n\n\
             # >>> tazaa: show pending updates at shell start (added by `tazaa install`) >>>\n\
             if [ -x '{link}' ]; then eval \"$('{link}' init bash 2>/dev/null)\"; fi\n\
             # <<< tazaa <<<\n",
            link = link.display()
        )
    );
    // ...while the service, which the banner matches against its own
    // resolved path, has the file it leads to.
    let service = home.read("config/systemd/user/tazaa-refresh.service");
    assert!(
        service.contains(&format!("ExecStart=\"{}\" refresh", exe().display())),
        "{service}"
    );
    assert!(
        stdout(&out).contains(&link.display().to_string()),
        "{out:?}"
    );

    assert!(home.tazaa(&["uninstall"]).status.success());
    assert_eq!(home.read("home/.bashrc"), "export A=1\n");
}

#[test]
fn install_follows_a_symlinked_bashrc() {
    let home = Home::new("install-symlink");
    fs::write(home.path("dotfiles-bashrc"), "export A=1\n").unwrap();
    std::os::unix::fs::symlink(home.path("dotfiles-bashrc"), home.path("home/.bashrc")).unwrap();
    assert!(home.tazaa(&["install"]).status.success());
    assert!(home.path("home/.bashrc").is_symlink());
    assert!(home.read("dotfiles-bashrc").contains("' init bash"));
    assert!(home.tazaa(&["uninstall"]).status.success());
    assert_eq!(home.read("dotfiles-bashrc"), "export A=1\n");
}

// --- the lock ---------------------------------------------------------------

#[test]
fn concurrent_refreshes_run_once() {
    let home = Home::new("lock");
    home.slow_flatpak(2);
    let spawn = || {
        home.command(env!("CARGO_BIN_EXE_tazaa"), &["refresh"])
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap()
    };
    let first = spawn();
    // Let the first one take the lock.
    assert!(wait_for(Duration::from_secs(5), || home.flatpak_runs() == 1));
    let started = Instant::now();
    let second = spawn().wait_with_output().unwrap();
    assert!(started.elapsed() < Duration::from_secs(1));
    assert!(second.status.success(), "{second:?}");
    // Quiet when not on a terminal (the timer, the kick).
    assert!(
        second.stdout.is_empty() && second.stderr.is_empty(),
        "{second:?}"
    );

    let first = first.wait_with_output().unwrap();
    assert!(first.status.success(), "{first:?}");
    assert_eq!(home.flatpak_runs(), 1);
    assert!(home.path("cache/tazaa/flatpak.json").exists());
}

#[test]
fn status_refresh_waits_for_a_background_refresh() {
    let home = Home::new("lock-status");
    home.slow_flatpak(1);
    let background = home
        .command(env!("CARGO_BIN_EXE_tazaa"), &["refresh"])
        .spawn()
        .unwrap();
    assert!(wait_for(Duration::from_secs(5), || home.flatpak_runs() == 1));
    let out = home.tazaa(&["status", "--refresh"]);
    assert!(out.status.success(), "{out:?}");
    assert!(
        stderr(&out).contains("waiting for a background refresh"),
        "{out:?}"
    );
    assert!(stdout(&out).contains("flatpak: 3 updates"), "{out:?}");
    // Then it checked again itself, as --refresh asks.
    assert_eq!(home.flatpak_runs(), 2);
    let _ = { background }.wait();
}

#[test]
fn a_failing_source_exits_with_its_own_status() {
    let home = Home::new("exit-code");
    home.sandbox.fake("flatpak", "echo boom >&2; exit 1");
    let out = home.tazaa(&["refresh"]);
    assert_eq!(out.status.code(), Some(3), "{out:?}");
}

// --- the stale kick ---------------------------------------------------------

#[test]
fn stale_kick_runs_detached_and_outlives_the_shell() {
    let home = Home::new("kick-detached");
    home.slow_flatpak(3);
    let started = Instant::now();
    let out = home
        .command("/bin/bash", &["-c", "tazaa banner; echo prompt"])
        .output()
        .unwrap();
    // The shell got its prompt long before the 3s check could finish.
    assert!(
        started.elapsed() < Duration::from_millis(1500),
        "{:?}",
        started.elapsed()
    );
    assert_eq!(stdout(&out), "prompt\n");
    assert!(out.stderr.is_empty(), "{out:?}");
    assert!(!home.path("cache/tazaa/flatpak.json").exists());

    // The shell is gone; the refresh it started finishes anyway.
    assert!(home.wait_for_refresh(Duration::from_secs(15)));
    assert!(home.path("cache/tazaa/flatpak.json").exists());
    // And the next shell sees what it found.
    let out = home.tazaa(&["banner"]);
    assert!(stdout(&out).contains("flatpak  3 updates"), "{out:?}");
}

#[test]
fn stale_kick_survives_the_terminal_closing() {
    let home = Home::new("kick-terminal");
    let Some(script) = std::env::var_os("PATH").and_then(|path| {
        std::env::split_paths(&path)
            .map(|dir| dir.join("script"))
            .find(|p| p.is_file())
    }) else {
        eprintln!("skipping: no `script` to provide a terminal");
        return;
    };
    home.slow_flatpak(3);
    assert!(home.tazaa(&["install"]).status.success());
    // The unit is installed but no user bus: the kick spawns the refresh.
    let rc = home.path("home/.bashrc").display().to_string();
    let line = format!("/bin/bash --rcfile {rc} -i -c true");
    let started = Instant::now();
    let out = home
        .command(
            script.to_str().unwrap(),
            &["-q", "-e", "-c", &line, "/dev/null"],
        )
        .env("TERM", "dumb")
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    assert!(
        started.elapsed() < Duration::from_millis(1500),
        "{:?}",
        started.elapsed()
    );
    // The terminal (and its session) is closed now.
    assert!(!home.path("cache/tazaa/flatpak.json").exists());
    assert!(home.wait_for_refresh(Duration::from_secs(15)));
    assert!(home.path("cache/tazaa/flatpak.json").exists());
}

#[test]
fn concurrent_kicks_start_one_refresh() {
    let home = Home::new("kick-concurrent");
    home.slow_flatpak(2);
    let banners: Vec<_> = (0..4)
        .map(|_| {
            home.command(env!("CARGO_BIN_EXE_tazaa"), &["banner"])
                .spawn()
                .unwrap()
        })
        .collect();
    for mut banner in banners {
        assert!(banner.wait().unwrap().success());
    }
    assert!(home.wait_for_refresh(Duration::from_secs(15)));
    // Give any second refresh time to (wrongly) get going.
    thread::sleep(Duration::from_millis(500));
    assert_eq!(home.flatpak_runs(), 1);
}

#[test]
fn fresh_cache_does_not_kick_and_a_recent_kick_backs_off() {
    let home = Home::new("kick-fresh");
    home.slow_flatpak(0);
    assert!(home.tazaa(&["refresh"]).status.success());
    assert_eq!(home.flatpak_runs(), 1);
    // Everything was just checked.
    assert!(home.tazaa(&["banner"]).status.success());
    thread::sleep(Duration::from_millis(500));
    assert_eq!(home.flatpak_runs(), 1);

    // Stale, but a refresh was attempted moments ago: no new one.
    let entry = home.path("cache/tazaa/flatpak.json");
    let text = fs::read_to_string(&entry).unwrap();
    let old = set_checked_at(&text, 1);
    fs::write(&entry, old).unwrap();
    assert!(home.tazaa(&["banner"]).status.success());
    thread::sleep(Duration::from_millis(500));
    assert_eq!(home.flatpak_runs(), 1);

    // Once the back-off has passed, the stale entry is refreshed.
    fs::remove_file(home.path("cache/tazaa/.last-attempt")).unwrap();
    fs::remove_file(home.path("cache/tazaa/.last-refresh")).unwrap();
    assert!(home.tazaa(&["banner"]).status.success());
    assert!(home.wait_for_refresh(Duration::from_secs(15)));
    assert_eq!(home.flatpak_runs(), 2);
}

#[test]
fn a_check_before_the_boot_kicks_once() {
    let home = Home::new("kick-boot");
    home.slow_flatpak(0);
    assert!(home.tazaa(&["refresh"]).status.success());
    let now = std::time::SystemTime::now();
    let secs = now.duration_since(std::time::UNIX_EPOCH).unwrap().as_secs();
    // Checked, attempted and completed an hour ago, inside the 6h interval;
    // the machine booted half an hour ago.
    let entry = home.path("cache/tazaa/flatpak.json");
    let text = fs::read_to_string(&entry).unwrap();
    fs::write(&entry, set_checked_at(&text, secs - 3600)).unwrap();
    let backdate = |stamp: &str, ago: u64| {
        fs::File::options()
            .write(true)
            .open(home.path(&format!("cache/tazaa/{stamp}")))
            .unwrap()
            .set_modified(now - Duration::from_secs(ago))
            .unwrap();
    };
    backdate(".last-attempt", 3600);
    backdate(".last-refresh", 3600);
    let boot = (secs - 1800).to_string();
    let banner = |boot: &str| {
        let out = home
            .command(env!("CARGO_BIN_EXE_tazaa"), &["banner"])
            .env("TAZAA_BOOT_TIME", boot)
            .output()
            .unwrap();
        assert!(out.status.success() && out.stderr.is_empty(), "{out:?}");
    };

    // Without a boot time, nothing is due.
    banner("");
    thread::sleep(Duration::from_millis(500));
    assert_eq!(home.flatpak_runs(), 1);

    banner(&boot);
    assert!(wait_for(Duration::from_secs(15), || {
        home.flatpak_runs() == 2 && fs::read_to_string(&entry).unwrap() != text
    }));
    // Let the kicked refresh finish (it stamps .last-refresh last).
    assert!(wait_for(Duration::from_secs(15), || {
        fs::metadata(home.path("cache/tazaa/.last-refresh"))
            .and_then(|m| m.modified())
            .is_ok_and(|m| m > now - Duration::from_secs(60))
    }));

    // Rechecked in this boot: no second kick, even past the back-off.
    backdate(".last-attempt", 600);
    banner(&boot);
    thread::sleep(Duration::from_millis(500));
    assert_eq!(home.flatpak_runs(), 2);
}

/// A cache entry with its check moved back in time.
fn set_checked_at(json: &str, value: u64) -> String {
    let mut entry: serde_json::Value = serde_json::from_str(json).unwrap();
    entry["checked_at"] = value.into();
    entry.to_string()
}

#[test]
fn kick_goes_through_the_installed_service() {
    let home = Home::new("kick-systemd");
    home.slow_flatpak(0);
    assert!(home.tazaa(&["install"]).status.success());
    fs::write(home.path("systemctl.log"), "").unwrap();
    // A reachable user bus.
    fs::write(home.path("run/bus"), "").unwrap();

    for _ in 0..3 {
        assert!(home.tazaa(&["banner"]).status.success());
    }
    assert!(wait_for(Duration::from_secs(5), || !home
        .read("systemctl.log")
        .is_empty()));
    thread::sleep(Duration::from_millis(300));
    // Once, thanks to the back-off; and nothing spawned directly.
    assert_eq!(
        home.read("systemctl.log"),
        "--user start --no-block tazaa-refresh.service\n"
    );
    assert_eq!(home.flatpak_runs(), 0);
}

#[test]
fn kick_without_a_matching_unit_spawns_the_refresh_itself() {
    let home = Home::new("kick-moved");
    home.slow_flatpak(0);
    assert!(home.tazaa(&["install"]).status.success());
    fs::write(home.path("systemctl.log"), "").unwrap();
    fs::write(home.path("run/bus"), "").unwrap();
    // The unit points at a binary that is no longer there.
    let unit = home.path("config/systemd/user/tazaa-refresh.service");
    let text = fs::read_to_string(&unit).unwrap();
    fs::write(
        &unit,
        text.replace(&exe().display().to_string(), "/gone/tazaa"),
    )
    .unwrap();

    assert!(home.tazaa(&["banner"]).status.success());
    assert!(home.wait_for_refresh(Duration::from_secs(15)));
    assert_eq!(home.flatpak_runs(), 1);
    assert_eq!(home.read("systemctl.log"), "");
}

#[test]
fn banner_stays_quiet_when_the_kick_cannot_run() {
    let home = Home::new("kick-broken");
    // An unwritable cache directory: no stamps, no lock, no refresh.
    fs::write(home.path("cache/tazaa"), "not a directory").unwrap();
    let out = home.tazaa(&["banner"]);
    assert!(out.status.success(), "{out:?}");
    assert!(out.stdout.is_empty() && out.stderr.is_empty(), "{out:?}");
    // The refresh it may have started fails at once; let it, before the
    // sandbox goes.
    thread::sleep(Duration::from_millis(500));
}

#[test]
fn failed_service_start_falls_back_to_a_direct_refresh() {
    let home = Home::new("kick-systemd-fails");
    home.slow_flatpak(0);
    assert!(home.tazaa(&["install"]).status.success());
    fs::write(home.path("run/bus"), "").unwrap();
    let log = home.path("systemctl.log").display().to_string();
    home.sandbox
        .fake("systemctl", &format!(r#"echo "$*" >> "{log}"; exit 1"#));
    fs::write(home.path("systemctl.log"), "").unwrap();

    assert!(home.tazaa(&["banner"]).status.success());
    assert!(home.wait_for_refresh(Duration::from_secs(15)));
    assert_eq!(home.flatpak_runs(), 1);
    assert_eq!(
        home.read("systemctl.log"),
        "--user start --no-block tazaa-refresh.service\n"
    );
}

#[test]
fn banner_does_not_block_on_a_fifo_stamp() {
    let home = Home::new("kick-fifo");
    fs::create_dir_all(home.path("cache/tazaa")).unwrap();
    let made = Command::new("mkfifo")
        .arg(home.path("cache/tazaa/.last-attempt"))
        .status();
    if !made.is_ok_and(|s| s.success()) {
        eprintln!("skipping: no mkfifo");
        return;
    }
    let mut child = home
        .command(env!("CARGO_BIN_EXE_tazaa"), &["banner"])
        .spawn()
        .unwrap();
    let done = wait_for(Duration::from_secs(5), || {
        child.try_wait().unwrap().is_some()
    });
    if !done {
        child.kill().unwrap();
    }
    assert!(done, "banner blocked on a FIFO stamp");
    // Let the refresh it started finish before the sandbox goes.
    thread::sleep(Duration::from_millis(500));
}

impl Home {
    /// A `systemd-run` that logs its arguments, one per line, then exits
    /// with `code`; on success it runs the command as the user manager
    /// would: detached, with only the environment it was given.
    fn fake_systemd_run(&self, code: u8) {
        let log = self.path("systemd-run.log").display().to_string();
        self.sandbox.fake(
            "systemd-run",
            &format!(
                r#"printf '%s\n' "$@" >> "{log}"
[ {code} -eq 0 ] || exit {code}
exec /bin/bash -c '
env=(); while [[ $1 != -- ]]; do [[ $1 == --setenv=* ]] && env+=("${{1#--setenv=}}"); shift; done; shift
/usr/bin/env -i "${{env[@]}}" "$@" &' bash "$@""#
            ),
        );
    }
}

#[test]
fn kick_without_a_timer_runs_as_a_transient_user_service() {
    let home = Home::new("kick-transient");
    home.slow_flatpak(0);
    home.fake_systemd_run(0);
    fs::write(home.path("run/bus"), "").unwrap();

    // Turned off: nothing started at all.
    let out = home
        .command(env!("CARGO_BIN_EXE_tazaa"), &["banner"])
        .env("TAZAA_NO_KICK", "1")
        .output()
        .unwrap();
    assert!(out.status.success() && out.stderr.is_empty(), "{out:?}");
    thread::sleep(Duration::from_millis(300));
    assert_eq!(home.read("systemd-run.log"), "");

    let out = home.tazaa(&["banner"]);
    assert!(out.status.success() && out.stderr.is_empty(), "{out:?}");
    // The fake runs the refresh with nothing but the variables passed to
    // it, so a fresh cache shows they were the right ones.
    assert!(home.wait_for_refresh(Duration::from_secs(15)));
    assert!(home.path("cache/tazaa/flatpak.json").exists());
    assert_eq!(home.flatpak_runs(), 1);
    let exe = fs::canonicalize(env!("CARGO_BIN_EXE_tazaa")).unwrap();
    let expected = [
        "--user".to_string(),
        "--collect".into(),
        "--quiet".into(),
        "--description=Check for pending updates (tazaa stale kick)".into(),
        "--property=Type=exec".into(),
        "--property=SuccessExitStatus=3".into(),
        "--nice=19".into(),
        "--property=IOSchedulingClass=idle".into(),
        format!("--setenv=HOME={}", home.path("home").display()),
        format!("--setenv=PATH={}", home.path("bin").display()),
        format!("--setenv=XDG_CACHE_HOME={}", home.path("cache").display()),
        format!("--setenv=XDG_CONFIG_HOME={}", home.path("config").display()),
        "--".into(),
        exe.display().to_string(),
        "refresh".into(),
    ];
    assert_eq!(home.read("systemd-run.log"), expected.join("\n") + "\n");
    // Not through systemctl: there is no installed service.
    assert_eq!(home.read("systemctl.log"), "");
}

#[test]
fn failed_systemd_run_falls_back_to_a_direct_refresh() {
    let home = Home::new("kick-transient-fails");
    home.slow_flatpak(0);
    home.fake_systemd_run(1);
    fs::write(home.path("run/bus"), "").unwrap();

    let out = home.tazaa(&["banner"]);
    assert!(out.status.success() && out.stderr.is_empty(), "{out:?}");
    assert!(home.wait_for_refresh(Duration::from_secs(15)));
    assert_eq!(home.flatpak_runs(), 1);
    assert!(home.read("systemd-run.log").contains("--collect"));
}

#[test]
fn kick_without_a_user_bus_spawns_the_refresh_itself() {
    // E.g. no systemd at all: systemd-run is not even tried.
    let home = Home::new("kick-transient-nobus");
    home.slow_flatpak(0);
    home.fake_systemd_run(0);
    assert!(home.tazaa(&["banner"]).status.success());
    assert!(home.wait_for_refresh(Duration::from_secs(15)));
    assert_eq!(home.flatpak_runs(), 1);
    assert_eq!(home.read("systemd-run.log"), "");
}

#[test]
fn installed_service_is_preferred_over_systemd_run() {
    let home = Home::new("kick-service-over-transient");
    home.slow_flatpak(0);
    home.fake_systemd_run(0);
    assert!(home.tazaa(&["install"]).status.success());
    fs::write(home.path("systemctl.log"), "").unwrap();
    fs::write(home.path("run/bus"), "").unwrap();

    assert!(home.tazaa(&["banner"]).status.success());
    assert!(wait_for(Duration::from_secs(5), || !home
        .read("systemctl.log")
        .is_empty()));
    thread::sleep(Duration::from_millis(300));
    assert_eq!(
        home.read("systemctl.log"),
        "--user start --no-block tazaa-refresh.service\n"
    );
    assert_eq!(home.read("systemd-run.log"), "");
}

#[test]
fn transient_service_gets_the_xdg_fallbacks_the_banner_uses() {
    // The user manager may set XDG dirs the shell does not; the refresh
    // must still write where this banner reads.
    let home = Home::new("kick-transient-xdg");
    home.slow_flatpak(0);
    home.fake_systemd_run(0);
    fs::write(home.path("run/bus"), "").unwrap();
    let out = home
        .command(env!("CARGO_BIN_EXE_tazaa"), &["banner"])
        .env_remove("XDG_CACHE_HOME")
        .env_remove("XDG_CONFIG_HOME")
        .output()
        .unwrap();
    assert!(out.status.success() && out.stderr.is_empty(), "{out:?}");
    assert!(wait_for(Duration::from_secs(15), || home
        .path("home/.cache/tazaa/.last-refresh")
        .exists()));
    let log = home.read("systemd-run.log");
    let cache = format!(
        "--setenv=XDG_CACHE_HOME={}",
        home.path("home/.cache").display()
    );
    let config = format!(
        "--setenv=XDG_CONFIG_HOME={}",
        home.path("home/.config").display()
    );
    assert!(log.lines().any(|l| l == cache), "{log}");
    assert!(log.lines().any(|l| l == config), "{log}");
}
