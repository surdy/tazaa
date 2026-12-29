//! End-to-end runs of the binary against a fake `fwupdmgr` on PATH.

mod common;

use std::fs;

use common::{Sandbox, fixture, stdout};

/// A fake fwupdmgr that only answers the exact read-only queries tazaa
/// makes: `updates` runs for `get-updates`, and `get-devices` lists one
/// device in the given `UpdateState`.
fn fwupdmgr_with_state(updates: &str, state: u32) -> String {
    format!(
        r#"case "$*" in
  "get-updates --json --no-unreported-check --no-metadata-check") {updates} ;;
  "get-devices --json --no-unreported-check") echo '{{"Devices": [{{"Name": "TPM", "UpdateState": {state}}}]}}' ;;
  *) echo "unexpected: $*" >&2; exit 1 ;;
esac"#
    )
}

/// As above, with nothing waiting for a reboot (`UpdateState` success).
fn fwupdmgr(updates: &str) -> String {
    fwupdmgr_with_state(updates, 2)
}

#[test]
fn firmware_updates_are_listed_per_device() {
    let sandbox = Sandbox::new("fwupd-updates");
    sandbox.fake(
        "fwupdmgr",
        &fwupdmgr(&format!(
            "/bin/cat '{}'",
            fixture("fwupd-two-devices-critical.json")
        )),
    );

    let refresh = sandbox.tazaa(&["refresh"]);
    assert!(refresh.status.success(), "{refresh:?}");

    let cached = fs::read_to_string(sandbox.cache_file("fwupd")).unwrap();
    assert!(cached.contains(r#""severity": "critical""#), "{cached}");

    let text = stdout(&sandbox.tazaa(&["status"]));
    assert!(
        text.contains("fwupd: 2 updates, 1 critical (checked just now)"),
        "{text}"
    );
    assert!(
        text.contains("USB Hub           75.63 -> 75.70  (medium urgency)"),
        "{text}"
    );
    assert!(
        text.contains(
            "! Thunderbolt Dock  58.00 -> 60.00  (critical urgency)  critical: marked by fwupd"
        ),
        "{text}"
    );
    assert!(text.contains("apply: fwupdmgr update"), "{text}");
}

#[test]
fn update_that_reboots_to_apply_is_not_a_pending_reboot() {
    let sandbox = Sandbox::new("fwupd-reboot");
    sandbox.fake(
        "fwupdmgr",
        &fwupdmgr(&format!("/bin/cat '{}'", fixture("fwupd-reboot.json"))),
    );

    assert!(sandbox.tazaa(&["refresh"]).status.success());
    let text = stdout(&sandbox.tazaa(&["status"]));
    assert!(text.contains("fwupd: 1 update (checked"), "{text}");
    assert!(text.contains("reboots to apply"), "{text}");
}

#[test]
fn deployed_update_waiting_for_reboot_is_flagged() {
    let sandbox = Sandbox::new("fwupd-deployed");
    sandbox.fake(
        "fwupdmgr",
        &fwupdmgr_with_state(&format!("/bin/cat '{}'", fixture("fwupd-empty.json")), 4),
    );

    assert!(sandbox.tazaa(&["refresh"]).status.success());
    let text = stdout(&sandbox.tazaa(&["status"]));
    assert!(text.contains("fwupd: up to date, reboot needed"), "{text}");
}

#[test]
fn no_updates_is_not_an_error() {
    let sandbox = Sandbox::new("fwupd-clean");
    for script in [
        // Recent fwupd: an empty device list and success.
        format!("/bin/cat '{}'", fixture("fwupd-empty.json")),
        // Older fwupd, or nothing updatable: exit code 2 and plain text.
        format!(
            "/bin/cat '{}'; echo 'No updates available' >&2; exit 2",
            fixture("fwupd-no-updates.txt")
        ),
    ] {
        sandbox.fake("fwupdmgr", &fwupdmgr(&script));
        let refresh = sandbox.tazaa(&["refresh"]);
        assert!(refresh.status.success(), "{script}: {refresh:?}");
        assert_eq!(
            stdout(&sandbox.tazaa(&["status"])),
            "fwupd: up to date (checked just now)\n",
            "{script}"
        );
    }
}

#[test]
fn daemon_failure_is_recorded_with_its_message() {
    let sandbox = Sandbox::new("fwupd-failure");
    sandbox.fake(
        "fwupdmgr",
        &fwupdmgr(
            r#"echo '{"Error": {"Domain": "FwupdError", "Code": 0, "Message": "Failed to connect to daemon"}}'; exit 1"#,
        ),
    );

    assert!(!sandbox.tazaa(&["refresh"]).status.success());
    let text = stdout(&sandbox.tazaa(&["status"]));
    assert!(text.contains("fwupd: check failed"), "{text}");
    assert!(text.contains("Failed to connect to daemon"), "{text}");
}

#[test]
fn machine_without_fwupd_has_no_fwupd_entry() {
    let sandbox = Sandbox::new("fwupd-absent");
    assert!(sandbox.tazaa(&["refresh"]).status.success());
    assert!(!sandbox.cache_file("fwupd").exists());
}
