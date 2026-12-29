//! End-to-end runs of the binary against a fake `apt-get` on PATH.
//!
//! The package-list age and reboot marker come from the host's /var, so
//! these tests assert only on what the simulation output decides; the unit
//! tests in `src/source/apt.rs` cover the rest against temp dirs.

mod common;

use std::fs;

use common::{Sandbox, fixture, stdout};

/// Answers only a read-only simulation, so a regression that drops `-s`
/// fails loudly instead of pretending to upgrade.
fn apt_get(fixture_name: &str) -> String {
    format!(
        r#"case " $* " in
  *" -s "*" upgrade "*) /bin/cat "{}" ;;
  *) echo "E: unexpected call: $*" >&2; exit 100 ;;
esac"#,
        fixture(fixture_name)
    )
}

#[test]
fn ubuntu_upgrades_are_listed_with_security_marked_critical() {
    let sandbox = Sandbox::new("apt-ubuntu");
    sandbox.fake("apt-get", &apt_get("apt-get-upgrade-ubuntu.txt"));

    let refresh = sandbox.tazaa(&["refresh"]);
    assert!(refresh.status.success(), "{refresh:?}");

    let cached = fs::read_to_string(sandbox.cache_file("apt")).unwrap();
    assert!(cached.contains(r#""severity": "critical""#), "{cached}");

    sandbox.fake("apt-get", "exit 1");
    let text = stdout(&sandbox.tazaa(&["status"]));
    assert!(text.contains("apt: 58 updates"), "{text}");
    assert!(
        text.contains("2.35-0ubuntu3.6 -> 2.35-0ubuntu3.20  (jammy-security)"),
        "{text}"
    );
    assert!(text.contains("(jammy-updates)"), "{text}");
    assert!(text.contains("note: 1 package kept back"), "{text}");
    assert!(text.contains("apply: sudo apt upgrade"), "{text}");
}

#[test]
fn debian_security_pocket_is_critical() {
    let sandbox = Sandbox::new("apt-debian");
    sandbox.fake("apt-get", &apt_get("apt-get-upgrade-debian.txt"));

    assert!(sandbox.tazaa(&["refresh"]).status.success());
    let text = stdout(&sandbox.tazaa(&["status"]));
    assert!(text.contains("apt: 47 updates"), "{text}");
    assert!(text.contains("(oldstable-security)"), "{text}");
    let cached = fs::read_to_string(sandbox.cache_file("apt")).unwrap();
    assert!(cached.contains(r#""severity": "critical""#), "{cached}");
}

#[test]
fn failing_apt_get_is_recorded() {
    let sandbox = Sandbox::new("apt-failure");
    sandbox.fake(
        "apt-get",
        "echo 'E: The package cache file is corrupted' >&2; exit 100",
    );

    assert!(!sandbox.tazaa(&["refresh"]).status.success());
    let text = stdout(&sandbox.tazaa(&["status"]));
    assert!(text.contains("apt: check failed"), "{text}");
    assert!(text.contains("package cache file is corrupted"), "{text}");
}
