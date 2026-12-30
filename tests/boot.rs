//! A check made before the current boot is due whatever its interval: the
//! refresh and `tazaa doctor`, with the boot time given by
//! `TAZAA_BOOT_TIME` rather than read from the host. The stale kick's side
//! is in `tests/background.rs`.

mod common;

use std::fs;

use common::{Sandbox, fixture, stdout};

fn now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs()
}

/// A sandbox whose fake flatpak logs each check.
fn flatpak(name: &str) -> Sandbox {
    let sandbox = Sandbox::new(name);
    let log = sandbox.root.join("flatpak.log").display().to_string();
    sandbox.fake(
        "flatpak",
        &format!(
            r#"case "$1 $2" in
  "remote-ls --system") echo run >> "{log}"; /bin/cat "{updates}" ;;
  "list --system") /bin/cat "{installed}" ;;
esac"#,
            updates = fixture("flatpak-remote-ls-updates.txt"),
            installed = fixture("flatpak-list.txt"),
        ),
    );
    sandbox
}

fn runs(sandbox: &Sandbox) -> usize {
    fs::read_to_string(sandbox.root.join("flatpak.log"))
        .unwrap_or_default()
        .lines()
        .count()
}

fn checked_at(sandbox: &Sandbox) -> u64 {
    let text = fs::read_to_string(sandbox.cache_file("flatpak")).unwrap();
    let entry: serde_json::Value = serde_json::from_str(&text).unwrap();
    entry["checked_at"].as_u64().unwrap()
}

/// Move the cached check back in time.
fn set_checked_at(sandbox: &Sandbox, value: u64) {
    let path = sandbox.cache_file("flatpak");
    let mut entry: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
    entry["checked_at"] = value.into();
    fs::write(path, entry.to_string()).unwrap();
}

fn refresh_booted_at(sandbox: &Sandbox, boot: &str) {
    let out = sandbox.tazaa_with(&["refresh"], &[("TAZAA_BOOT_TIME", boot)]);
    assert!(out.status.success(), "{out:?}");
}

#[test]
fn refresh_rechecks_what_was_checked_before_the_boot() {
    let sandbox = flatpak("boot-refresh");
    refresh_booted_at(&sandbox, "");
    assert_eq!(runs(&sandbox), 1);

    // Checked an hour ago (well inside its 6h interval), booted since.
    let now = now();
    set_checked_at(&sandbox, now - 3600);
    let boot = (now - 1800).to_string();
    refresh_booted_at(&sandbox, &boot);
    assert_eq!(runs(&sandbox), 2);
    assert!(checked_at(&sandbox) >= now);

    // Rechecked in this boot: not again.
    refresh_booted_at(&sandbox, &boot);
    assert_eq!(runs(&sandbox), 2);

    // Checked after the boot: the interval decides, as before.
    set_checked_at(&sandbox, now - 600);
    refresh_booted_at(&sandbox, &boot);
    assert_eq!(runs(&sandbox), 2);
}

#[test]
fn an_unknown_or_untrusted_boot_time_changes_nothing() {
    let sandbox = flatpak("boot-unknown");
    refresh_booted_at(&sandbox, "");
    let now = now();
    set_checked_at(&sandbox, now - 3600);
    // Unreadable, zero, or in the future (which would make every check look
    // older than the boot).
    for boot in ["", "unreadable", "0", &(now + 3600).to_string()] {
        refresh_booted_at(&sandbox, boot);
        assert_eq!(runs(&sandbox), 1, "boot time {boot:?}");
    }
    let doctor = sandbox.tazaa_with(&["doctor"], &[("TAZAA_BOOT_TIME", "unreadable")]);
    let text = stdout(&doctor);
    assert!(text.contains("checked 1h ago"), "{text}");
    assert!(text.contains("next due in 5h"), "{text}");
}

#[test]
fn doctor_shows_a_source_checked_before_the_boot_as_due() {
    let sandbox = flatpak("boot-doctor");
    refresh_booted_at(&sandbox, "");
    let now = now();
    set_checked_at(&sandbox, now - 3600);

    let doctor = sandbox.tazaa_with(
        &["doctor"],
        &[("TAZAA_BOOT_TIME", &(now - 1800).to_string())],
    );
    let text = stdout(&doctor);
    let line = text
        .lines()
        .find(|l| l.trim_start().starts_with("flatpak "))
        .unwrap_or_else(|| panic!("{text}"));
    assert!(
        line.contains("checked 1h ago, took")
            && line.contains("due now (checked before this boot)"),
        "{line}"
    );
    // Doctor only looks.
    assert_eq!(runs(&sandbox), 1);
}
