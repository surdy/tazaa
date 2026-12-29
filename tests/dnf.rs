//! End-to-end runs of the binary against fake `dnf`/`dnf5` and `rpm` on PATH.
//!
//! The source is forced on through the sandbox config so these run the same
//! on image-based hosts; real dnf is exercised in `tests/container/dnf.sh`.

mod common;

use common::{Sandbox, fixture, stdout};

fn fake_rpm(sandbox: &Sandbox) {
    sandbox.fake(
        "rpm",
        &format!("/bin/cat \"{}\"; exit 1", fixture("dnf-rpm-query.txt")),
    );
}

/// What `needs-restarting` answers: a captured fixture, the stream it is
/// printed on and the exit code (the same text on dnf4 and dnf5).
type Restarting = (&'static str, &'static str, i32);
const NO_REBOOT: Restarting = ("dnf-needs-restarting-clean.txt", "", 0);
const REBOOT: Restarting = ("dnf-needs-restarting-reboot.txt", "", 1);
/// dnf4 without dnf-plugins-core, as Rocky Linux 9 prints it.
const NO_PLUGIN: Restarting = ("dnf4-needs-restarting-missing.txt", ">&2", 1);
/// dnf4 with the plugin, failing on an unreadable rpm database.
const FAILED: Restarting = ("dnf4-needs-restarting-failed.txt", ">&2", 1);

/// dnf4: check-upgrade exits 100 with updates, progress goes to stderr.
/// `needs-restarting` only answers when called with `-r`.
fn fake_dnf4(sandbox: &Sandbox, restarting: Restarting) {
    fake_dnf4_with(sandbox, &fixture("dnf4-check-upgrade.txt"), 100, restarting);
}

/// [`fake_dnf4`] with another `check-upgrade` answer: the file it prints
/// and its exit code.
fn fake_dnf4_with(
    sandbox: &Sandbox,
    upgrades: &str,
    upgrades_code: i32,
    (restarting, stream, code): Restarting,
) {
    sandbox.fake(
        "dnf",
        &format!(
            r#"case "$1" in
  check-upgrade) /bin/cat "{stderr}" >&2; /bin/cat "{upgrades}"; exit {upgrades_code} ;;
  updateinfo) /bin/cat "{info}" ;;
  needs-restarting) [ "$2" = -r ] || exit 3; /bin/cat "{restarting}" {stream}; exit {code} ;;
  *) exit 1 ;;
esac"#,
            stderr = fixture("dnf4-check-upgrade-stderr.txt"),
            info = fixture("dnf4-updateinfo-list.txt"),
            restarting = fixture(restarting),
        ),
    );
    fake_rpm(sandbox);
}

/// This development host may itself be image-based, where dnf is switched
/// off by default; force it on so these tests run the same everywhere.
fn force_dnf(sandbox: &Sandbox) {
    sandbox.config("[sources.dnf]\nforce_on_image_based = true\n");
}

#[test]
fn dnf4_updates_with_critical_and_pending_kernel() {
    let sandbox = Sandbox::new("dnf4");
    force_dnf(&sandbox);
    fake_dnf4(&sandbox, NO_REBOOT);

    let refresh = sandbox.tazaa(&["refresh"]);
    assert!(refresh.status.success(), "{refresh:?}");
    let text = stdout(&sandbox.tazaa(&["status"]));
    // A kernel upgrade is pending, but nothing is installed yet.
    assert!(
        text.contains("dnf: 34 updates, 19 critical (checked just now)"),
        "{text}"
    );
    assert!(
        text.contains("5.14.0-741.24.1.el9_9 -> 5.14.0-741.38.1.el9_9  (critical RLSA-"),
        "{text}"
    );
    let kernel = text.lines().find(|l| l.contains("kernel-core")).unwrap();
    assert!(kernel.contains(", reboots to apply)"), "{kernel}");
    assert!(
        text.contains("1:3.5.9-1.el9_9 -> 1:3.5.10-1.el9_9  (i686, important RLSA-2026:111466)"),
        "{text}"
    );
    assert!(text.contains("apply: sudo dnf upgrade"), "{text}");
    let cached = std::fs::read_to_string(sandbox.cache_file("dnf")).unwrap();
    assert!(cached.contains(r#""severity": "critical""#), "{cached}");
}

#[test]
fn dnf4_installed_updates_waiting_for_reboot() {
    let sandbox = Sandbox::new("dnf4-reboot");
    force_dnf(&sandbox);
    fake_dnf4(&sandbox, REBOOT);

    assert!(sandbox.tazaa(&["refresh"]).status.success());
    let text = stdout(&sandbox.tazaa(&["status"]));
    assert!(
        text.contains("dnf: 34 updates, 19 critical, reboot needed (checked just now)"),
        "{text}"
    );
    assert!(text.contains("  note: updated since boot: glibc"), "{text}");
}

#[test]
fn dnf4_without_needs_restarting_says_reboot_state_is_unknown() {
    let sandbox = Sandbox::new("dnf4-no-plugin");
    force_dnf(&sandbox);
    fake_dnf4(&sandbox, NO_PLUGIN);

    let refresh = sandbox.tazaa(&["refresh"]);
    assert!(refresh.status.success(), "{refresh:?}");
    let text = stdout(&sandbox.tazaa(&["status"]));
    // Upgrades are still reported, no reboot is claimed, and the gap is said.
    assert!(
        text.contains("dnf: 34 updates, 19 critical (checked just now)"),
        "{text}"
    );
    assert!(
        text.contains(
            "  note: reboot state unknown: needs-restarting is not installed; \
             run `sudo dnf install dnf-plugins-core` to check for a pending reboot\n"
        ),
        "{text}"
    );

    // doctor lists it with its fix.
    let doctor = stdout(&sandbox.tazaa(&["doctor"]));
    assert!(
        doctor.contains("dnf: reboot state unknown: needs-restarting is not installed"),
        "{doctor}"
    );
    assert!(
        doctor.contains("fix: sudo dnf install dnf-plugins-core"),
        "{doctor}"
    );
}

#[test]
fn a_note_alone_keeps_the_banner_silent() {
    let sandbox = Sandbox::new("dnf4-no-plugin-clean");
    force_dnf(&sandbox);
    fake_dnf4_with(&sandbox, "/dev/null", 0, NO_PLUGIN);

    assert!(sandbox.tazaa(&["refresh"]).status.success());
    let text = stdout(&sandbox.tazaa(&["status"]));
    assert!(
        text.starts_with("dnf: up to date (checked just now)\n  note: reboot state unknown"),
        "{text}"
    );
    let banner = sandbox.tazaa(&["banner"]);
    assert!(banner.status.success(), "{banner:?}");
    assert!(
        banner.stdout.is_empty() && banner.stderr.is_empty(),
        "{banner:?}"
    );
}

#[test]
fn dnf4_failing_needs_restarting_says_why() {
    let sandbox = Sandbox::new("dnf4-restarting-failed");
    force_dnf(&sandbox);
    fake_dnf4(&sandbox, FAILED);

    let refresh = sandbox.tazaa(&["refresh"]);
    assert!(refresh.status.success(), "{refresh:?}");
    let text = stdout(&sandbox.tazaa(&["status"]));
    assert!(
        text.contains("dnf: 34 updates, 19 critical (checked just now)"),
        "{text}"
    );
    assert!(
        text.contains(
            "  note: reboot state unknown: needs-restarting failed: \
             exit 1: Error: Error: rpmdb open failed; run `dnf needs-restarting -r` to see why\n"
        ),
        "{text}"
    );

    // doctor lists it too.
    let doctor = stdout(&sandbox.tazaa(&["doctor"]));
    assert!(
        doctor.contains(
            "dnf: reboot state unknown: needs-restarting failed: \
             exit 1: Error: Error: rpmdb open failed"
        ),
        "{doctor}"
    );
    assert!(doctor.contains("fix: dnf needs-restarting -r"), "{doctor}");
}

#[test]
fn dnf5_json_is_preferred() {
    let sandbox = Sandbox::new("dnf5");
    force_dnf(&sandbox);
    sandbox.fake(
        "dnf5",
        &format!(
            r#"if [ "$*" = needs-restarting ]; then /bin/cat "{restarting}"; exit 1; fi
for a in "$@"; do [ "$a" = --json ] && json=1; done
[ -n "$json" ] || {{ echo "text output requested: $*" >&2; exit 2; }}
case "$1" in
  check-upgrade) /bin/cat "{upgrades}" ;;
  advisory) /bin/cat "{advisories}" ;;
esac"#,
            upgrades = fixture("dnf5-check-upgrade.json"),
            advisories = fixture("dnf5-advisory-list.json"),
            restarting = fixture(REBOOT.0),
        ),
    );
    sandbox.fake("dnf", "exit 3");
    fake_rpm(&sandbox);

    let refresh = sandbox.tazaa(&["refresh"]);
    assert!(refresh.status.success(), "{refresh:?}");
    let text = stdout(&sandbox.tazaa(&["status"]));
    // Installed updates are waiting (dnf5's plain needs-restarting says so).
    assert!(
        text.contains("dnf: 20 updates, 3 critical, reboot needed"),
        "{text}"
    );
    assert!(text.contains("  note: updated since boot: glibc"), "{text}");
    assert!(
        text.contains("zstd                    1.6.0-1.fc45  (important FEDORA-2026-679c43d99e)"),
        "{text}"
    );
}

#[test]
fn dnf5_without_json_falls_back_to_text() {
    let sandbox = Sandbox::new("dnf5-text");
    force_dnf(&sandbox);
    sandbox.fake(
        "dnf5",
        &format!(
            r#"for a in "$@"; do [ "$a" = --json ] && {{ echo "Unknown argument \"--json\"" >&2; exit 2; }}; done
case "$1" in
  check-upgrade) /bin/cat "{upgrades}"; exit 100 ;;
  advisory) /bin/cat "{advisories}" ;;
  needs-restarting) echo "Error: something went wrong" >&2; exit 2 ;;
esac"#,
            upgrades = fixture("dnf5-check-upgrade.txt"),
            advisories = fixture("dnf5-advisory-list.txt"),
        ),
    );

    let refresh = sandbox.tazaa(&["refresh"]);
    assert!(refresh.status.success(), "{refresh:?}");
    let text = stdout(&sandbox.tazaa(&["status"]));
    // A failing needs-restarting neither fails the source nor claims a
    // reboot, but says the reboot state is unknown.
    assert!(
        text.contains("dnf: 20 updates, 3 critical (checked just now)"),
        "{text}"
    );
    assert!(
        text.contains("  note: reboot state unknown: needs-restarting failed: "),
        "{text}"
    );
    assert!(text.contains("something went wrong"), "{text}");
    assert!(text.contains("important FEDORA-2026-679c43d99e"), "{text}");
}

#[test]
fn dnf_errors_are_recorded() {
    let sandbox = Sandbox::new("dnf-error");
    force_dnf(&sandbox);
    sandbox.fake(
        "dnf",
        "echo 'Error: Failed to download metadata for repo' >&2; exit 1",
    );

    let refresh = sandbox.tazaa(&["refresh"]);
    assert!(!refresh.status.success());
    let text = stdout(&sandbox.tazaa(&["status"]));
    assert!(text.contains("dnf: check failed"), "{text}");
    assert!(text.contains("Failed to download metadata"), "{text}");
}

#[test]
fn up_to_date_but_reboot_pending() {
    let sandbox = Sandbox::new("dnf-clean-reboot");
    force_dnf(&sandbox);
    sandbox.fake(
        "dnf",
        &format!(
            r#"[ "$1" = needs-restarting ] && {{ /bin/cat "{}"; exit 1; }}; exit 0"#,
            fixture(REBOOT.0)
        ),
    );

    assert!(sandbox.tazaa(&["refresh"]).status.success());
    let text = stdout(&sandbox.tazaa(&["status"]));
    assert!(
        text.starts_with("dnf: up to date, reboot needed (checked just now)\n"),
        "{text}"
    );
    assert!(sandbox.tazaa(&["banner"]).status.success());
}

#[test]
fn nothing_pending() {
    let sandbox = Sandbox::new("dnf-clean");
    force_dnf(&sandbox);
    sandbox.fake("dnf", "exit 0");

    assert!(sandbox.tazaa(&["refresh"]).status.success());
    assert_eq!(
        stdout(&sandbox.tazaa(&["status"])),
        "dnf: up to date (checked just now)\n"
    );
}
