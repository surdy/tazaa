//! End-to-end runs of the binary against fake `dnf`/`dnf5` and `rpm` on PATH.
//!
//! On an image-based host (one with /run/ostree-booted) the dnf source must
//! stay out of the way, so these tests assert that instead; the full path is
//! exercised on ordinary hosts (CI) and in `tests/container/dnf.sh`.

mod common;

use std::path::Path;

use common::{Sandbox, fixture, stdout};

fn image_based() -> bool {
    Path::new("/run/ostree-booted").exists()
}

fn fake_rpm(sandbox: &Sandbox) {
    sandbox.fake(
        "rpm",
        &format!("/bin/cat \"{}\"; exit 1", fixture("dnf-rpm-query.txt")),
    );
}

/// dnf4: check-upgrade exits 100 with updates, progress goes to stderr.
fn fake_dnf4(sandbox: &Sandbox) {
    sandbox.fake(
        "dnf",
        &format!(
            r#"case "$1" in
  check-upgrade) /bin/cat "{stderr}" >&2; /bin/cat "{upgrades}"; exit 100 ;;
  updateinfo) /bin/cat "{info}" ;;
  *) exit 1 ;;
esac"#,
            stderr = fixture("dnf4-check-upgrade-stderr.txt"),
            upgrades = fixture("dnf4-check-upgrade.txt"),
            info = fixture("dnf4-updateinfo-list.txt"),
        ),
    );
    fake_rpm(sandbox);
}

#[test]
fn dnf4_updates_with_critical_and_reboot() {
    let sandbox = Sandbox::new("dnf4");
    fake_dnf4(&sandbox);

    let refresh = sandbox.tazaa(&["refresh"]);
    assert!(refresh.status.success(), "{refresh:?}");
    let text = stdout(&sandbox.tazaa(&["status"]));
    if image_based() {
        assert!(!sandbox.cache_file("dnf").exists(), "{text}");
        return;
    }
    assert!(
        text.contains("dnf: 34 updates, reboot needed (checked just now)"),
        "{text}"
    );
    assert!(
        text.contains("5.14.0-741.24.1.el9_9 -> 5.14.0-741.38.1.el9_9  (critical RLSA-"),
        "{text}"
    );
    assert!(
        text.contains("1:3.5.9-1.el9_9 -> 1:3.5.10-1.el9_9  (i686, important RLSA-2026:111466)"),
        "{text}"
    );
    assert!(text.contains("apply: sudo dnf upgrade"), "{text}");
    let cached = std::fs::read_to_string(sandbox.cache_file("dnf")).unwrap();
    assert!(cached.contains(r#""severity": "critical""#), "{cached}");
}

#[test]
fn dnf5_json_is_preferred() {
    let sandbox = Sandbox::new("dnf5");
    sandbox.fake(
        "dnf5",
        &format!(
            r#"for a in "$@"; do [ "$a" = --json ] && json=1; done
[ -n "$json" ] || {{ echo "text output requested: $*" >&2; exit 2; }}
case "$1" in
  check-upgrade) /bin/cat "{upgrades}" ;;
  advisory) /bin/cat "{advisories}" ;;
esac"#,
            upgrades = fixture("dnf5-check-upgrade.json"),
            advisories = fixture("dnf5-advisory-list.json"),
        ),
    );
    sandbox.fake("dnf", "exit 3");
    fake_rpm(&sandbox);

    let refresh = sandbox.tazaa(&["refresh"]);
    assert!(refresh.status.success(), "{refresh:?}");
    if image_based() {
        assert!(!sandbox.cache_file("dnf").exists());
        return;
    }
    let text = stdout(&sandbox.tazaa(&["status"]));
    assert!(text.contains("dnf: 20 updates, reboot needed"), "{text}");
    assert!(
        text.contains("zstd                    1.6.0-1.fc45  (important FEDORA-2026-679c43d99e)"),
        "{text}"
    );
}

#[test]
fn dnf5_without_json_falls_back_to_text() {
    let sandbox = Sandbox::new("dnf5-text");
    sandbox.fake(
        "dnf5",
        &format!(
            r#"for a in "$@"; do [ "$a" = --json ] && {{ echo "Unknown argument \"--json\"" >&2; exit 2; }}; done
case "$1" in
  check-upgrade) /bin/cat "{upgrades}"; exit 100 ;;
  advisory) /bin/cat "{advisories}" ;;
esac"#,
            upgrades = fixture("dnf5-check-upgrade.txt"),
            advisories = fixture("dnf5-advisory-list.txt"),
        ),
    );

    let refresh = sandbox.tazaa(&["refresh"]);
    assert!(refresh.status.success(), "{refresh:?}");
    if image_based() {
        assert!(!sandbox.cache_file("dnf").exists());
        return;
    }
    let text = stdout(&sandbox.tazaa(&["status"]));
    assert!(text.contains("dnf: 20 updates, reboot needed"), "{text}");
    assert!(text.contains("important FEDORA-2026-679c43d99e"), "{text}");
}

#[test]
fn dnf_errors_are_recorded() {
    let sandbox = Sandbox::new("dnf-error");
    sandbox.fake(
        "dnf",
        "echo 'Error: Failed to download metadata for repo' >&2; exit 1",
    );

    let refresh = sandbox.tazaa(&["refresh"]);
    if image_based() {
        assert!(refresh.status.success());
        assert!(!sandbox.cache_file("dnf").exists());
        return;
    }
    assert!(!refresh.status.success());
    let text = stdout(&sandbox.tazaa(&["status"]));
    assert!(text.contains("dnf: check failed"), "{text}");
    assert!(text.contains("Failed to download metadata"), "{text}");
}

#[test]
fn nothing_pending() {
    let sandbox = Sandbox::new("dnf-clean");
    sandbox.fake("dnf", "exit 0");

    assert!(sandbox.tazaa(&["refresh"]).status.success());
    if image_based() {
        assert!(!sandbox.cache_file("dnf").exists());
        return;
    }
    assert_eq!(
        stdout(&sandbox.tazaa(&["status"])),
        "dnf: up to date (checked just now)\n"
    );
}
