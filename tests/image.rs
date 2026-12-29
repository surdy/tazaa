//! End-to-end runs of the binary against a fake `rpm-ostree` on PATH.
//!
//! Whether the image source applies also depends on the real
//! `/run/ostree-booted` marker, which a test cannot fake. So these tests
//! assert whichever behaviour the host calls for: reported on an image-based
//! host, not applicable anywhere else.

mod common;

use std::path::Path;

use common::{Sandbox, fixture, stdout};

fn image_based_host() -> bool {
    Path::new("/run/ostree-booted").exists()
}

fn fake_rpm_ostree(sandbox: &Sandbox, fixture_name: &str) {
    sandbox.fake(
        "rpm-ostree",
        &format!(
            r#"[ "$1 $2" = "status --json" ] || exit 2
/bin/cat "{}""#,
            fixture(fixture_name)
        ),
    );
}

#[test]
fn staged_image_shows_as_reboot_needed() {
    let sandbox = Sandbox::new("image-staged");
    fake_rpm_ostree(&sandbox, "rpm-ostree-status-staged.json");

    let refresh = sandbox.tazaa(&["refresh"]);
    assert!(refresh.status.success(), "{refresh:?}");

    if !image_based_host() {
        assert!(!sandbox.cache_file("image").exists());
        return;
    }
    let text = stdout(&sandbox.tazaa(&["status"]));
    assert!(
        text.contains("image: 1 update, reboot needed (checked just now)"),
        "{text}"
    );
    assert!(
        text.contains(
            "ghcr.io/ublue-os/aurora-dx-nvidia-open:stable  45.20261222.1 -> 45.20261229.1  \
             (security advisories: 2 low, 2 moderate)"
        ),
        "{text}"
    );
    assert!(
        text.contains("note: packages: 155 upgraded, 1 removed"),
        "{text}"
    );
    assert!(text.contains("apply: systemctl reboot"), "{text}");

    let cached = std::fs::read_to_string(sandbox.cache_file("image")).unwrap();
    assert!(cached.contains("\"reboot_required\": true"), "{cached}");
}

#[test]
fn critical_advisory_is_cached_as_critical() {
    let sandbox = Sandbox::new("image-critical");
    fake_rpm_ostree(&sandbox, "rpm-ostree-status-staged-critical.json");
    assert!(sandbox.tazaa(&["refresh"]).status.success());
    if !image_based_host() {
        return;
    }
    let cached = std::fs::read_to_string(sandbox.cache_file("image")).unwrap();
    assert!(cached.contains("\"severity\": \"critical\""), "{cached}");
}

#[test]
fn nothing_staged_is_up_to_date() {
    let sandbox = Sandbox::new("image-clean");
    fake_rpm_ostree(&sandbox, "rpm-ostree-status-clean.json");
    assert!(sandbox.tazaa(&["refresh"]).status.success());
    if !image_based_host() {
        return;
    }
    let text = stdout(&sandbox.tazaa(&["status"]));
    assert!(text.contains("image: up to date"), "{text}");
    assert!(!text.contains("reboot"), "{text}");
}

#[test]
fn without_rpm_ostree_the_source_does_not_apply() {
    let sandbox = Sandbox::new("image-absent");
    let refresh = sandbox.tazaa(&["refresh"]);
    assert!(refresh.status.success());
    assert!(!sandbox.cache_file("image").exists());
}

#[test]
fn rpm_ostree_failure_is_recorded() {
    let sandbox = Sandbox::new("image-fail");
    sandbox.fake("rpm-ostree", "echo 'error: daemon unreachable' >&2; exit 1");
    let refresh = sandbox.tazaa(&["refresh"]);
    if !image_based_host() {
        assert!(refresh.status.success());
        return;
    }
    assert!(!refresh.status.success());
    let text = stdout(&sandbox.tazaa(&["status"]));
    assert!(text.contains("image: check failed"), "{text}");
    assert!(text.contains("daemon unreachable"), "{text}");
}
