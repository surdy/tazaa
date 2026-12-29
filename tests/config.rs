//! End-to-end runs of the config file and the refresh loop it drives.

mod common;

use std::fs;
use std::time::{Duration, Instant};

use common::{Sandbox, stdout};

fn stderr(output: &std::process::Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

/// A flatpak with nothing pending that counts its `remote-ls` calls.
fn counting_flatpak(sandbox: &Sandbox) {
    let log = sandbox.root.join("calls");
    sandbox.fake(
        "flatpak",
        &format!(
            r#"[ "$1" = remote-ls ] && echo call >> "{}"; exit 0"#,
            log.display()
        ),
    );
}

/// How many times flatpak was checked (two `remote-ls` calls per check).
fn checks(sandbox: &Sandbox) -> usize {
    fs::read_to_string(sandbox.root.join("calls")).map_or(0, |log| log.lines().count()) / 2
}

#[test]
fn source_checked_within_its_interval_is_skipped_unless_forced() {
    let sandbox = Sandbox::new("interval");
    counting_flatpak(&sandbox);

    assert!(sandbox.tazaa(&["refresh"]).status.success());
    assert_eq!(checks(&sandbox), 1);
    // The default interval is hours: a second refresh has nothing to do.
    assert!(sandbox.tazaa(&["refresh"]).status.success());
    assert_eq!(checks(&sandbox), 1);

    assert!(sandbox.tazaa(&["refresh", "--force"]).status.success());
    assert_eq!(checks(&sandbox), 2);
    assert!(sandbox.tazaa(&["status", "--refresh"]).status.success());
    assert_eq!(checks(&sandbox), 3);

    // An interval of zero means every refresh checks.
    sandbox.config("[sources.flatpak]\ninterval = \"0s\"\n");
    assert!(sandbox.tazaa(&["refresh"]).status.success());
    assert_eq!(checks(&sandbox), 4);
}

#[test]
fn disabled_source_is_neither_checked_nor_shown() {
    let sandbox = Sandbox::new("disabled");
    counting_flatpak(&sandbox);
    assert!(sandbox.tazaa(&["refresh"]).status.success());
    assert!(sandbox.cache_file("flatpak").exists());

    sandbox.config("[sources.flatpak]\nenabled = false\n");
    // Hidden at once, before any refresh has had the chance to forget it.
    let status = sandbox.tazaa(&["status"]);
    assert!(status.status.success());
    assert!(stdout(&status).contains("No update information yet"));

    let refresh = sandbox.tazaa(&["refresh", "--force"]);
    assert!(refresh.status.success(), "{refresh:?}");
    assert_eq!(checks(&sandbox), 1);
    assert!(!sandbox.cache_file("flatpak").exists());
}

#[test]
fn enabled_source_runs_without_detection() {
    let sandbox = Sandbox::new("forced-on");
    // No flatpak on PATH, but the config insists: that is a failed check.
    sandbox.config("[sources.flatpak]\nenabled = true\n");
    let refresh = sandbox.tazaa(&["refresh"]);
    assert!(!refresh.status.success());
    assert!(stdout(&sandbox.tazaa(&["status"])).contains("flatpak: check failed"));
}

#[test]
fn hung_source_is_killed_at_its_timeout() {
    let sandbox = Sandbox::new("timeout");
    let pidfile = sandbox.root.join("helper.pid");
    // flatpak hangs on a helper of its own, as a stuck network call would.
    sandbox.fake(
        "flatpak",
        &format!("/bin/sleep 60 & echo $! > {}; wait", pidfile.display()),
    );
    sandbox.config("[sources.flatpak]\ntimeout = \"1s\"\n");

    let started = Instant::now();
    let refresh = sandbox.tazaa(&["refresh"]);
    assert!(started.elapsed() < Duration::from_secs(10));
    assert!(!refresh.status.success());
    assert!(
        stderr(&refresh).contains("timed out after 1s"),
        "{refresh:?}"
    );

    let cached = fs::read_to_string(sandbox.cache_file("flatpak")).unwrap();
    assert!(cached.contains(r#""status": "error""#), "{cached}");
    assert!(cached.contains("timed out after 1s"), "{cached}");

    let helper = fs::read_to_string(&pidfile).unwrap();
    let proc = format!("/proc/{}", helper.trim());
    let gone = (0..100).any(|_| {
        std::thread::sleep(Duration::from_millis(20));
        !std::path::Path::new(&proc).exists()
    });
    assert!(gone, "helper {helper} was left running");
}

#[test]
fn invalid_config_is_explained_and_nothing_runs() {
    let sandbox = Sandbox::new("invalid");
    counting_flatpak(&sandbox);
    sandbox.config("[sources.flatpak]\ninterval = \"6 hours\"\n");

    for args in [&["refresh"][..], &["status"], &[]] {
        let output = sandbox.tazaa(args);
        assert!(!output.status.success(), "{args:?}");
        let message = stderr(&output);
        assert!(message.contains("invalid config file"), "{message}");
        assert!(message.contains("config/tazaa/config.toml"), "{message}");
        assert!(message.contains("line 2"), "{message}");
        assert!(message.contains("6 hours"), "{message}");
    }
    assert_eq!(checks(&sandbox), 0);
}

#[test]
fn unknown_keys_and_sources_are_rejected() {
    let sandbox = Sandbox::new("unknown");
    for (config, named) in [
        ("[sources.flatpak]\nupdate_first = true\n", "update_first"),
        ("[sources.flatpack]\n", "flatpack"),
    ] {
        sandbox.config(config);
        let output = sandbox.tazaa(&["refresh"]);
        assert!(!output.status.success());
        let message = stderr(&output);
        assert!(message.contains("invalid config file"), "{message}");
        assert!(message.contains(named), "{message}");
    }
}
