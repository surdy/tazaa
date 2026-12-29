//! End-to-end runs of the binary against a fake `flatpak` on PATH.

mod common;

use std::fs;

use common::{Sandbox, fixture, stdout};

/// Updates and installed apps exist only in the system installation.
fn flatpak_with_updates() -> String {
    format!(
        r#"case "$1 $2" in
  "remote-ls --system") /bin/cat "{updates}" ;;
  "list --system") /bin/cat "{installed}" ;;
esac"#,
        updates = fixture("flatpak-remote-ls-updates.txt"),
        installed = fixture("flatpak-list.txt"),
    )
}

#[test]
fn refresh_then_status_shows_pending_updates() {
    let sandbox = Sandbox::new("updates");
    sandbox.fake("flatpak", &flatpak_with_updates());

    let refresh = sandbox.tazaa(&["refresh"]);
    assert!(refresh.status.success(), "{refresh:?}");
    assert!(stdout(&refresh).is_empty());

    // Status must come from the cache alone: break flatpak before asking.
    sandbox.fake("flatpak", "exit 1");
    for args in [&["status"][..], &[]] {
        let status = sandbox.tazaa(args);
        assert!(status.status.success());
        let text = stdout(&status);
        assert!(
            text.contains("flatpak: 3 updates (checked just now)"),
            "{text}"
        );
        assert!(text.contains("com.github.tchx84.Flatseal"), "{text}");
        assert!(text.contains("2.4.1 -> 2.5.0  (system, stable)"), "{text}");
        assert!(text.contains("apply: flatpak update"), "{text}");
    }
}

#[test]
fn status_refresh_checks_live() {
    let sandbox = Sandbox::new("live");
    sandbox.fake("flatpak", &flatpak_with_updates());

    let status = sandbox.tazaa(&["status", "--refresh"]);
    assert!(status.status.success());
    assert!(stdout(&status).contains("flatpak: 3 updates"));
}

#[test]
fn failed_check_is_recorded_and_shown() {
    let sandbox = Sandbox::new("failure");
    sandbox.fake(
        "flatpak",
        "echo 'error: Unable to load summary' >&2; exit 1",
    );

    let refresh = sandbox.tazaa(&["refresh"]);
    assert!(!refresh.status.success());
    let cached = fs::read_to_string(sandbox.cache_file("flatpak")).unwrap();
    assert!(cached.contains(r#""status": "error""#), "{cached}");

    let text = stdout(&sandbox.tazaa(&["status"]));
    assert!(text.contains("flatpak: check failed"), "{text}");
    assert!(text.contains("Unable to load summary"), "{text}");
}

#[test]
fn up_to_date_is_reported_as_such() {
    let sandbox = Sandbox::new("clean");
    sandbox.fake("flatpak", "exit 0");

    assert!(sandbox.tazaa(&["refresh"]).status.success());
    assert_eq!(
        stdout(&sandbox.tazaa(&["status"])),
        "flatpak: up to date (checked just now)\n"
    );
}

#[test]
fn machine_without_flatpak_is_not_an_error() {
    let sandbox = Sandbox::new("absent");

    let refresh = sandbox.tazaa(&["refresh"]);
    assert!(refresh.status.success(), "{refresh:?}");
    assert!(!sandbox.cache_file("flatpak").exists());

    let status = sandbox.tazaa(&["status"]);
    assert!(status.status.success());
    assert!(stdout(&status).contains("No update information yet"));
}

#[test]
fn source_that_stops_applying_is_forgotten() {
    let sandbox = Sandbox::new("removed");
    sandbox.fake("flatpak", &flatpak_with_updates());
    assert!(sandbox.tazaa(&["refresh"]).status.success());
    assert!(sandbox.cache_file("flatpak").exists());

    sandbox.remove("flatpak");
    assert!(sandbox.tazaa(&["refresh"]).status.success());
    assert!(!sandbox.cache_file("flatpak").exists());
}
