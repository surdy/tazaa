//! End-to-end runs of `tazaa banner` and the bash hook against cache files
//! written by hand, so every kind of source report can be exercised.

mod common;

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

use common::{Sandbox, stdout};

fn write_cache(sandbox: &Sandbox, source: &str, json: &str) {
    let path = sandbox.cache_file(source);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, json).unwrap();
}

fn ok(source: &str, report: &str) -> String {
    format!(
        r#"{{"source": "{source}", "checked_at": 1, "duration_ms": 1, "status": "ok", "report": {report}}}"#
    )
}

/// A cache with something of every kind: plain updates, critical updates,
/// a reboot, a clean source and a failed check.
fn mixed_cache(sandbox: &Sandbox) {
    write_cache(
        sandbox,
        "flatpak",
        &ok(
            "flatpak",
            r#"{"items": [{"name": "org.example.App"}, {"name": "org.example.Tool"}]}"#,
        ),
    );
    write_cache(
        sandbox,
        "fwupd",
        &ok(
            "fwupd",
            r#"{"items": [{"name": "UEFI dbx", "severity": "critical"}, {"name": "Touchpad"}]}"#,
        ),
    );
    write_cache(
        sandbox,
        "rpm-ostree",
        &ok("rpm-ostree", r#"{"items": [], "reboot_required": true}"#),
    );
    write_cache(sandbox, "brew", &ok("brew", r#"{"items": []}"#));
    write_cache(
        sandbox,
        "dnf",
        r#"{"source": "dnf", "checked_at": 1, "duration_ms": 1, "status": "error", "message": "no network"}"#,
    );
}

#[test]
fn banner_lists_pending_sources() {
    let sandbox = Sandbox::new("banner-mixed");
    mixed_cache(&sandbox);

    let out = sandbox.tazaa(&["banner"]);
    assert!(out.status.success());
    assert!(out.stderr.is_empty(), "{out:?}");
    assert_eq!(
        stdout(&out),
        "Updates pending (run `tazaa` for details):\n\
         \x20 flatpak     2 updates\n\
         \x20 fwupd       2 updates, 1 critical: UEFI dbx\n\
         \x20 rpm-ostree  reboot needed\n"
    );
}

#[test]
fn banner_hides_sources_disabled_in_the_config() {
    let sandbox = Sandbox::new("banner-disabled");
    mixed_cache(&sandbox);
    sandbox.config("[sources.flatpak]\nenabled = false\n");

    let text = stdout(&sandbox.tazaa(&["banner"]));
    assert!(!text.contains("flatpak"), "{text}");
    assert!(text.contains("fwupd"), "{text}");
}

#[test]
fn banner_ignores_a_broken_config() {
    let sandbox = Sandbox::new("banner-bad-config");
    mixed_cache(&sandbox);
    sandbox.config("this is not toml [");

    let banner = sandbox.tazaa(&["banner"]);
    assert!(banner.status.success());
    assert!(banner.stderr.is_empty());
    assert!(stdout(&banner).contains("flatpak"));
}

#[test]
fn banner_is_silent_when_nothing_is_pending() {
    let sandbox = Sandbox::new("banner-clean");

    // Missing cache directory.
    let out = sandbox.tazaa(&["banner"]);
    assert!(out.status.success());
    assert!(out.stdout.is_empty() && out.stderr.is_empty(), "{out:?}");

    // Empty directory, then only clean, failed and corrupt entries.
    fs::create_dir_all(sandbox.root.join("cache/tazaa")).unwrap();
    let out = sandbox.tazaa(&["banner"]);
    assert!(out.status.success() && out.stdout.is_empty());

    write_cache(&sandbox, "brew", &ok("brew", r#"{"items": []}"#));
    write_cache(
        &sandbox,
        "dnf",
        r#"{"source": "dnf", "checked_at": 1, "duration_ms": 1, "status": "error", "message": "x"}"#,
    );
    write_cache(&sandbox, "junk", "{not json");
    let out = sandbox.tazaa(&["banner"]);
    assert!(out.status.success());
    assert!(out.stdout.is_empty() && out.stderr.is_empty(), "{out:?}");
}

#[test]
fn banner_does_not_hang_on_a_fifo_in_the_cache() {
    let sandbox = Sandbox::new("banner-fifo");
    mixed_cache(&sandbox);
    let fifo = sandbox.cache_file("stuck");
    let made = Command::new("mkfifo").arg(&fifo).status();
    if !made.is_ok_and(|s| s.success()) {
        eprintln!("skipping: no mkfifo");
        return;
    }
    let mut child = Command::new(env!("CARGO_BIN_EXE_tazaa"))
        .arg("banner")
        .env("XDG_CACHE_HOME", sandbox.root.join("cache"))
        .env("TAZAA_NO_KICK", "1")
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while child.try_wait().unwrap().is_none() {
        if std::time::Instant::now() > deadline {
            child.kill().unwrap();
            panic!("banner blocked on a FIFO in the cache");
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    let out = child.wait_with_output().unwrap();
    assert!(out.status.success());
    assert!(stdout(&out).contains("UEFI dbx"));
}

#[test]
fn hook_survives_a_failing_binary_under_set_e() {
    let shell = Shell::new("hook-failing");
    let rc = shell.rc().display().to_string();
    let hook = shell.init();
    fs::write(&rc, format!("set -e\n{hook}echo survived\n")).unwrap();
    shell.sandbox.remove("tazaa");
    shell.sandbox.fake("tazaa", "echo oops >&2; exit 2");

    let Some(out) = shell.in_terminal(&format!("--rcfile {rc} -i -c true"), &[]) else {
        eprintln!("skipping: no `script` to provide a terminal");
        return;
    };
    assert!(out.status.success(), "{out:?}");
    assert_eq!(text(&out), "survived\n");
}

#[test]
fn banner_succeeds_silently_without_a_home() {
    let out = Command::new(env!("CARGO_BIN_EXE_tazaa"))
        .arg("banner")
        .env_clear()
        .output()
        .unwrap();
    assert!(out.status.success());
    assert!(out.stdout.is_empty() && out.stderr.is_empty(), "{out:?}");
}

#[test]
fn banner_has_no_colour_when_piped() {
    let sandbox = Sandbox::new("banner-pipe");
    mixed_cache(&sandbox);
    assert!(!stdout(&sandbox.tazaa(&["banner"])).contains('\x1b'));
}

#[test]
fn init_prints_a_bash_hook() {
    let sandbox = Sandbox::new("init");
    let out = sandbox.tazaa(&["init", "bash"]);
    assert!(out.status.success());
    let text = stdout(&out);
    // By its full path, which a login shell finds before PATH is set up.
    let exe = std::fs::canonicalize(env!("CARGO_BIN_EXE_tazaa")).unwrap();
    assert!(
        text.contains(&format!("'{}' banner", exe.display())),
        "{text}"
    );
    let check = Command::new(bash())
        .args(["-n", "-c", &text])
        .status()
        .unwrap();
    assert!(check.success(), "hook is not valid bash: {text}");
}

// --- the hook, run by real bash ---------------------------------------------

/// A home directory whose `.bashrc` installs the hook the documented way,
/// with the tazaa binary on PATH and a cache that has something to show.
struct Shell {
    sandbox: Sandbox,
}

impl Shell {
    fn new(name: &str) -> Self {
        let sandbox = Sandbox::new(name);
        mixed_cache(&sandbox);
        std::os::unix::fs::symlink(env!("CARGO_BIN_EXE_tazaa"), sandbox.root.join("bin/tazaa"))
            .unwrap();
        fs::create_dir_all(sandbox.root.join("home")).unwrap();
        fs::write(
            sandbox.root.join("home/.bashrc"),
            "eval \"$(tazaa init bash 2>/dev/null)\"\n",
        )
        .unwrap();
        Self { sandbox }
    }

    /// `tazaa init bash`, run as `<sandbox>/bin/tazaa`, the symlink on PATH.
    fn init(&self) -> String {
        let link = self.sandbox.root.join("bin/tazaa");
        let out = self
            .command(&link, &["init", "bash"], &[])
            .output()
            .unwrap();
        assert!(out.status.success(), "{out:?}");
        let hook = text(&out);
        // The link as it was run, not the file it leads to, so that
        // re-pointing the link upgrades what the hook runs.
        assert!(
            hook.contains(&format!("'{}' banner", link.display())),
            "{hook}"
        );
        hook
    }

    fn rc(&self) -> PathBuf {
        self.sandbox.root.join("home/.bashrc")
    }

    /// Bash with this home, PATH and cache, plus any extra environment.
    fn command(&self, program: &Path, args: &[&str], env: &[(&str, &str)]) -> Command {
        let mut cmd = Command::new(program);
        cmd.args(args)
            .env_clear()
            .env("HOME", self.sandbox.root.join("home"))
            .env("PATH", self.sandbox.root.join("bin"))
            .env("XDG_CACHE_HOME", self.sandbox.root.join("cache"))
            .env("SHELL", bash())
            .env("TERM", "dumb")
            .env("TAZAA_NO_KICK", "1")
            .envs(env.iter().copied())
            .stdin(Stdio::null());
        cmd
    }

    /// Run a bash command line inside a pseudo-terminal, or `None` when
    /// util-linux `script` is not available to provide one.
    fn in_terminal(&self, bash_args: &str, env: &[(&str, &str)]) -> Option<Output> {
        // Looked up on the test runner's own PATH, not the sandbox's.
        let path = std::env::var_os("PATH")?;
        let script = std::env::split_paths(&path)
            .map(|dir| dir.join("script"))
            .find(|p| p.is_file())?;
        let line = format!("{} {bash_args}", bash().display());
        Some(
            self.command(&script, &["-q", "-e", "-c", &line, "/dev/null"], env)
                .output()
                .unwrap(),
        )
    }
}

fn bash() -> PathBuf {
    ["/usr/bin/bash", "/bin/bash"]
        .into_iter()
        .map(PathBuf::from)
        .find(|p| p.is_file())
        .expect("bash is needed for the hook tests")
}

fn text(output: &Output) -> String {
    String::from_utf8_lossy(&output.stdout).replace('\r', "")
}

#[test]
fn hook_shows_banner_in_interactive_terminal() {
    let shell = Shell::new("hook-tty");
    let rc = shell.rc().display().to_string();
    let Some(out) = shell.in_terminal(&format!("--rcfile {rc} -i -c true"), &[]) else {
        eprintln!("skipping: no `script` to provide a terminal");
        return;
    };
    assert!(out.status.success(), "{out:?}");
    let shown = text(&out);
    assert!(shown.contains("Updates pending"), "{shown:?}");
    assert!(shown.contains("UEFI dbx"), "{shown:?}");
    // On a terminal the critical part is coloured...
    assert!(
        shown.contains("\x1b[1;31m1 critical: UEFI dbx"),
        "{shown:?}"
    );

    // ...unless NO_COLOR is set.
    let out = shell
        .in_terminal(&format!("--rcfile {rc} -i -c true"), &[("NO_COLOR", "1")])
        .unwrap();
    let shown = text(&out);
    assert!(shown.contains("1 critical: UEFI dbx"), "{shown:?}");
    assert!(!shown.contains('\x1b'), "{shown:?}");
}

#[test]
fn hook_is_silent_in_non_interactive_shells() {
    let shell = Shell::new("hook-script");
    let rc = shell.rc().display().to_string();

    // A script: bash only reads the rc file through BASH_ENV, and is not
    // interactive, even when it has a terminal.
    if let Some(out) = shell.in_terminal("-c true", &[("BASH_ENV", &rc)]) {
        assert!(out.status.success(), "{out:?}");
        assert_eq!(text(&out), "");
    }

    // scp and `ssh host cmd`: sshd runs `bash -c` with pipes, and bash
    // sources ~/.bashrc for it. Emulated here with BASH_ENV.
    let out = shell
        .command(&bash(), &["-c", "echo -n payload"], &[("BASH_ENV", &rc)])
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    assert_eq!(text(&out), "payload");
    assert!(out.stderr.is_empty(), "{out:?}");

    // Interactive, but without a terminal (e.g. `bash -i` fed by a pipe).
    let out = shell
        .command(&bash(), &["--rcfile", &rc, "-i", "-c", "true"], &[])
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    assert_eq!(text(&out), "");
}

#[test]
fn hook_is_harmless_without_the_binary() {
    let shell = Shell::new("hook-missing");
    let rc = shell.rc().display().to_string();
    // Keep the rc file's hook, but delete the binary it runs.
    let hook = shell.init();
    fs::write(&rc, hook).unwrap();
    shell.sandbox.remove("tazaa");

    let Some(out) = shell.in_terminal(&format!("--rcfile {rc} -i -c true"), &[]) else {
        eprintln!("skipping: no `script` to provide a terminal");
        return;
    };
    assert!(out.status.success(), "{out:?}");
    assert_eq!(text(&out), "");
}
