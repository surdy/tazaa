//! End-to-end runs of `tazaa doctor` against fake programs, hand-written
//! cache files and a sandboxed home directory.

mod common;

use std::fs;

use common::{Sandbox, stdout};

fn write_cache(sandbox: &Sandbox, source: &str, json: &str) {
    let path = sandbox.cache_file(source);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, json).unwrap();
}

fn now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs()
}

fn ok_entry(source: &str, ago: u64, report: &str) -> String {
    format!(
        r#"{{"source": "{source}", "checked_at": {}, "duration_ms": 2500, "status": "ok", "report": {report}}}"#,
        now() - ago
    )
}

fn error_entry(source: &str, message: &str) -> String {
    format!(
        r#"{{"source": "{source}", "checked_at": {}, "duration_ms": 40, "status": "error", "message": "{message}"}}"#,
        now() - 120
    )
}

/// The line for one source in the Sources section.
fn line<'a>(text: &'a str, source: &str) -> &'a str {
    text.lines()
        .find(|l| l.trim_start().starts_with(&format!("{source} ")))
        .unwrap_or_else(|| panic!("no line for {source} in:\n{text}"))
}

/// Install the timer, service and hook as `tazaa install` would.
fn install(sandbox: &Sandbox) {
    let units = sandbox.root.join("config/systemd/user");
    fs::create_dir_all(&units).unwrap();
    fs::write(units.join("tazaa-refresh.timer"), "[Timer]\n").unwrap();
    fs::write(units.join("tazaa-refresh.service"), "[Service]\n").unwrap();
    let home = sandbox.root.join("home");
    fs::create_dir_all(&home).unwrap();
    fs::write(
        home.join(".bashrc"),
        "# tazaa: show pending updates\neval \"$(tazaa init bash)\"\n",
    )
    .unwrap();
}

#[test]
fn every_source_state_is_shown() {
    let sandbox = Sandbox::new("doctor-states");
    sandbox.fake("flatpak", "exit 0");
    sandbox.fake("brew", "exit 0");
    sandbox.config(
        "[sources.brew]\nenabled = false\n\n[sources.fwupd]\nenabled = true\ninterval = \"1d\"\n",
    );
    write_cache(
        &sandbox,
        "flatpak",
        &ok_entry("flatpak", 2 * 3600, r#"{"items": []}"#),
    );

    let out = sandbox.tazaa(&["doctor"]);
    let text = stdout(&out);
    assert!(out.status.success(), "{out:?}");
    assert!(
        line(&text, "flatpak").contains("active")
            && line(&text, "flatpak")
                .contains("checked 2h ago, took 2.5s, next due in 4h (every 6h)"),
        "{text}"
    );
    assert!(line(&text, "brew").contains("disabled"), "{text}");
    assert!(line(&text, "fwupd").contains("forced on"), "{text}");
    assert!(
        line(&text, "fwupd").contains("never checked (every 1d)"),
        "{text}"
    );
    assert!(line(&text, "apt").contains("not applicable"), "{text}");
    assert!(line(&text, "image").contains("not applicable"), "{text}");
    // The config overrides are explained.
    assert!(
        text.contains("brew: disabled in the config, but detected on this machine"),
        "{text}"
    );
    assert!(
        text.contains("fwupd: `enabled = true` in the config, but its tool was not found"),
        "{text}"
    );
    assert!(text.contains("(valid)"), "{text}");
    assert!(text.contains(env!("CARGO_PKG_VERSION")), "{text}");
    assert!(!text.contains('\x1b'), "no colour off a terminal");
}

#[test]
fn failed_check_gives_its_error_and_a_non_zero_exit() {
    let sandbox = Sandbox::new("doctor-error");
    sandbox.fake("flatpak", "exit 0");
    write_cache(&sandbox, "flatpak", &error_entry("flatpak", "no network"));

    let out = sandbox.tazaa(&["doctor"]);
    let text = stdout(&out);
    assert_eq!(out.status.code(), Some(1), "{out:?}");
    assert!(text.contains("last error: no network"), "{text}");
    assert!(
        text.contains("error  flatpak: last check failed: no network"),
        "{text}"
    );
    assert!(text.contains("fix: tazaa refresh --force"), "{text}");

    // A failure recorded for a source that is now disabled is not an error.
    sandbox.config("[sources.flatpak]\nenabled = false\n");
    let out = sandbox.tazaa(&["doctor"]);
    assert!(out.status.success(), "{out:?}");
}

#[test]
fn broken_config_is_reported_not_fatal() {
    let sandbox = Sandbox::new("doctor-bad-config");
    sandbox.fake("flatpak", "exit 0");
    for (config, expected) in [
        ("[sources.flatpak\n", "line 1"),
        ("[sources.flatpack]\n", "flatpack"),
        ("[sources.brew]\nupdate_frist = true\n", "update_frist"),
    ] {
        sandbox.config(config);
        let out = sandbox.tazaa(&["doctor"]);
        let text = stdout(&out);
        assert_eq!(out.status.code(), Some(1), "{config}: {out:?}");
        assert!(text.contains("(invalid)"), "{config}: {text}");
        assert!(
            text.contains("error  invalid config:") && text.contains(expected),
            "{config}: {text}"
        );
        // The sources are still listed.
        assert!(line(&text, "flatpak").contains("active"), "{text}");
    }
}

#[test]
fn missing_timer_and_hook_are_warnings_with_the_fix() {
    let sandbox = Sandbox::new("doctor-not-installed");
    let out = sandbox.tazaa(&["doctor"]);
    let text = stdout(&out);
    assert!(out.status.success(), "{out:?}");
    assert!(text.contains("timer   not installed"), "{text}");
    assert!(text.contains("hook    not installed"), "{text}");
    assert!(
        text.contains("warn   background timer not installed"),
        "{text}"
    );
    assert!(text.contains("warn   shell hook not installed"), "{text}");
    assert!(text.contains("fix: tazaa install"), "{text}");
}

#[test]
fn installed_timer_and_hook_are_detected() {
    let sandbox = Sandbox::new("doctor-installed");
    install(&sandbox);
    // Only the timer's own queries are answered.
    sandbox.fake(
        "systemctl",
        r#"case "$*" in
  "--user is-enabled tazaa-refresh.timer") echo enabled-runtime ;;
  "--user is-active tazaa-refresh.timer") echo active ;;
  *) echo "unexpected: $*" >&2; exit 1 ;;
esac"#,
    );
    let text = stdout(&sandbox.tazaa(&["doctor"]));
    assert!(text.contains("timer   enabled-runtime, active"), "{text}");
    assert!(text.contains("hook    installed in"), "{text}");
    assert!(text.contains(".bashrc"), "{text}");
    assert!(!text.contains("tazaa install"), "{text}");

    // Installed but switched off.
    sandbox.fake(
        "systemctl",
        r#"case "$2" in is-enabled) echo disabled; exit 1 ;; *) echo inactive; exit 3 ;; esac"#,
    );
    let text = stdout(&sandbox.tazaa(&["doctor"]));
    assert!(text.contains("timer   disabled, inactive"), "{text}");
    assert!(
        text.contains("fix: systemctl --user enable --now tazaa-refresh.timer"),
        "{text}"
    );

    // No user manager to ask (a container, or ssh without lingering).
    sandbox.fake(
        "systemctl",
        "echo 'Failed to connect to bus: No medium found' >&2; exit 1",
    );
    let out = sandbox.tazaa(&["doctor"]);
    assert!(out.status.success(), "{out:?}");
    assert!(
        stdout(&out).contains("(systemd not reachable)"),
        "{}",
        stdout(&out)
    );

    // Comments and passing mentions do not count; the pasted snippet does.
    for (rc, installed) in [
        ("# eval \"$(tazaa init bash)\"\n", false),
        ("alias up='tazaa banner'  # tazaa init later\n", false),
        ("      command tazaa banner 2>/dev/null || :\n", true),
    ] {
        fs::write(sandbox.root.join("home/.bashrc"), rc).unwrap();
        let text = stdout(&sandbox.tazaa(&["doctor"]));
        assert_eq!(
            text.contains("hook    installed in"),
            installed,
            "{rc}: {text}"
        );
    }
}

/// The block `tazaa install` writes around `line`.
fn hook_block(line: &str) -> String {
    format!(
        "# >>> tazaa: show pending updates at shell start (added by `tazaa install`) >>>\n{line}\n# <<< tazaa <<<\n"
    )
}

#[test]
fn a_hook_whose_binary_is_gone_or_runs_by_name_is_reported() {
    let sandbox = Sandbox::new("doctor-hook-path");
    fs::create_dir_all(sandbox.root.join("home")).unwrap();
    let rc = sandbox.root.join("home/.bashrc");
    let gone = sandbox.root.join("moved away/tazaa");
    let gone = gone.display();
    let line = format!(r#"if [ -x '{gone}' ]; then eval "$('{gone}' init bash 2>/dev/null)"; fi"#);
    fs::write(&rc, hook_block(&line)).unwrap();
    let out = sandbox.tazaa(&["doctor"]);
    let text = stdout(&out);
    assert!(out.status.success(), "{out:?}");
    assert!(text.contains(&format!("runs {gone} (missing)")), "{text}");
    assert!(
        text.contains(&format!(
            "warn   the shell hook runs {gone}, which is not there any more"
        )),
        "{text}"
    );

    // Present again: no problem, and PATH does not matter to this hook.
    let exe = env!("CARGO_BIN_EXE_tazaa");
    let line = format!(r#"if [ -x '{exe}' ]; then eval "$('{exe}' init bash 2>/dev/null)"; fi"#);
    fs::write(&rc, hook_block(&line)).unwrap();
    let text = stdout(&sandbox.tazaa(&["doctor"]));
    assert!(
        text.contains(&format!(
            "hook    installed in {}, runs {exe}\n",
            rc.display()
        )),
        "{text}"
    );
    assert!(!text.contains("shell hook"), "{text}");
    assert!(!text.contains("not on PATH, so"), "{text}");

    // The block older versions wrote: upgradable.
    fs::write(&rc, hook_block(r#"eval "$(tazaa init bash 2>/dev/null)""#)).unwrap();
    let out = sandbox.tazaa(&["doctor"]);
    let text = stdout(&out);
    assert!(out.status.success(), "{out:?}");
    assert!(
        text.contains("(older form: runs `tazaa` by name)"),
        "{text}"
    );
    assert!(
        text.contains("info   the shell hook runs `tazaa` by name"),
        "{text}"
    );
    assert!(text.contains("fix: tazaa install"), "{text}");
}

#[test]
fn stale_apt_lists_and_overdue_sources_come_with_fixes() {
    let sandbox = Sandbox::new("doctor-apt");
    sandbox.fake("apt-get", "exit 1");
    sandbox.fake("flatpak", "exit 0");
    write_cache(
        &sandbox,
        "apt",
        &ok_entry(
            "apt",
            60,
            r#"{"items": [], "notes": ["package lists are 9 days old; run `sudo apt update` to refresh them"]}"#,
        ),
    );
    write_cache(
        &sandbox,
        "flatpak",
        &ok_entry("flatpak", 3 * 86_400, r#"{"items": []}"#),
    );
    let out = sandbox.tazaa(&["doctor"]);
    let text = stdout(&out);
    assert!(out.status.success(), "{out:?}");
    assert!(
        text.contains("warn   apt: package lists are 9 days old\n         fix: sudo apt update"),
        "{text}"
    );
    assert!(
        text.contains("flatpak: last checked 3d ago, but due every 6h"),
        "{text}"
    );
    assert!(line(&text, "flatpak").contains("due now"), "{text}");
}

#[test]
fn cache_entries_without_a_source_are_listed() {
    let sandbox = Sandbox::new("doctor-orphan");
    write_cache(&sandbox, "gone", &error_entry("gone", "plugin removed"));
    let out = sandbox.tazaa(&["doctor"]);
    let text = stdout(&out);
    // Nothing will ever re-check it, so its old failure is not an error.
    assert!(out.status.success(), "{out:?}");
    assert!(line(&text, "gone").contains("unknown source"), "{text}");
    assert!(
        text.contains("info   gone: cached by a source tazaa does not have"),
        "{text}"
    );
    assert!(text.contains("gone.json"), "{text}");
}

#[test]
fn doctor_runs_no_checks_and_writes_nothing() {
    let sandbox = Sandbox::new("doctor-read-only");
    let log = sandbox.root.join("calls");
    sandbox.fake(
        "flatpak",
        &format!(r#"echo "$*" >> "{}"; exit 0"#, log.display()),
    );
    let out = sandbox.tazaa(&["doctor"]);
    assert!(out.status.success(), "{out:?}");
    assert!(stdout(&out).contains("never checked"));
    assert!(!log.exists(), "doctor ran flatpak");
    assert!(
        !sandbox.root.join("cache").exists(),
        "doctor wrote the cache"
    );
}
