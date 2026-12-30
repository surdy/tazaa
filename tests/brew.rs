//! End-to-end runs of the binary against a fake `brew` on PATH.

mod common;

use std::fs;

use common::{Sandbox, fixture, stdout};

/// A fake brew that logs each invocation, with the environment that keeps it
/// quiet, and answers `outdated` from a fixture. Its `vulns` is that of a
/// brew before 6.0.11: an unknown command.
fn brew_with(sandbox: &Sandbox, outdated: &str) {
    fake_brew(
        sandbox,
        outdated,
        r#"echo "Error: Invalid usage: Unknown command: brew vulns" >&2; exit 1"#,
    );
}

fn fake_brew(sandbox: &Sandbox, outdated: &str, vulns: &str) {
    let log = sandbox.root.join("brew.log");
    sandbox.fake(
        "brew",
        &format!(
            r#"echo "$* auto=$HOMEBREW_NO_AUTO_UPDATE hints=$HOMEBREW_NO_ENV_HINTS" >> "{log}"
case "$1" in
  outdated) /bin/cat "{outdated}" ;;
  vulns) {vulns} ;;
esac"#,
            log = log.display(),
            outdated = fixture(outdated),
        ),
    );
}

/// Homebrew 7.0.10 and later: `brew vulns --json` prints its findings and
/// exits 1 because it found some.
fn vulnerable_brew(sandbox: &Sandbox) {
    let vulns = format!(r#"/bin/cat "{}"; exit 1"#, fixture("brew-vulns.json"));
    fake_brew(sandbox, "brew-outdated-vulnerable.json", &vulns);
}

#[test]
fn outdated_formulae_and_casks_are_shown() {
    let sandbox = Sandbox::new("brew-outdated");
    brew_with(&sandbox, "brew-outdated.json");

    let refresh = sandbox.tazaa(&["refresh"]);
    assert!(refresh.status.success(), "{refresh:?}");

    let log = fs::read_to_string(sandbox.root.join("brew.log")).unwrap();
    assert_eq!(
        log,
        "update --quiet auto=1 hints=1\noutdated --json=v2 auto=1 hints=1\n"
    );

    let text = stdout(&sandbox.tazaa(&["status"]));
    assert!(
        text.contains("brew: 5 updates (checked just now)"),
        "{text}"
    );
    assert!(!text.contains("critical"), "{text}");
    assert!(!text.contains("note:"), "{text}");
    assert!(text.contains("2.83.1 -> 2.84.0  (formula)"), "{text}");
    assert!(text.contains("6.2 -> 6.3  (cask)"), "{text}");
    assert!(text.contains("(formula, pinned at 3.13.8)"), "{text}");
    assert!(text.contains("apply: brew upgrade"), "{text}");
}

#[test]
fn nothing_outdated_is_up_to_date() {
    let sandbox = Sandbox::new("brew-clean");
    brew_with(&sandbox, "brew-outdated-empty.json");

    assert!(sandbox.tazaa(&["refresh"]).status.success());
    let text = stdout(&sandbox.tazaa(&["status"]));
    assert!(text.contains("brew: up to date"), "{text}");
}

#[test]
fn without_brew_the_source_does_not_apply() {
    let sandbox = Sandbox::new("brew-absent");
    brew_with(&sandbox, "brew-outdated.json");
    assert!(sandbox.tazaa(&["refresh"]).status.success());
    assert!(sandbox.cache_file("brew").exists());

    // Brew uninstalled: its stale entry goes away too.
    sandbox.remove("brew");
    assert!(sandbox.tazaa(&["refresh"]).status.success());
    assert!(!sandbox.cache_file("brew").exists());
    assert!(!stdout(&sandbox.tazaa(&["status"])).contains("brew"));
}

#[test]
fn vulnerable_formulae_are_critical() {
    let sandbox = Sandbox::new("brew-vulnerable");
    vulnerable_brew(&sandbox);
    sandbox.config("[sources.brew]\ncheck_vulnerabilities = true\n");

    let refresh = sandbox.tazaa(&["refresh"]);
    assert!(refresh.status.success(), "{refresh:?}");

    let text = stdout(&sandbox.tazaa(&["status"]));
    assert!(
        text.contains("brew: 6 updates, 3 critical (checked just now)"),
        "{text}"
    );
    assert!(
        text.contains(
            "! expat           2.11.0 -> 2.11.1  \
             (formula, vulnerable: CVE-2026-137992 (high), +5 more)  critical: marked by brew"
        ),
        "{text}"
    );
    assert!(
        text.contains("  sqlite          3.55.0 -> 3.55.1  (formula)\n"),
        "{text}"
    );
    assert!(
        text.contains("  font-fira-code  6.2 -> 6.3  (cask)\n"),
        "{text}"
    );
}

#[test]
fn a_brew_without_vulns_reports_as_before() {
    let sandbox = Sandbox::new("brew-no-vulns");
    brew_with(&sandbox, "brew-outdated.json");
    sandbox.config("[sources.brew]\ncheck_vulnerabilities = true\n");

    assert!(sandbox.tazaa(&["refresh"]).status.success());
    let log = fs::read_to_string(sandbox.root.join("brew.log")).unwrap();
    assert!(
        log.contains("vulns --json gh node python@3.13 someone/tap/tool"),
        "{log}"
    );
    // Nothing critical, no error, no note.
    let text = stdout(&sandbox.tazaa(&["status"]));
    assert!(
        text.contains("brew: 5 updates (checked just now)"),
        "{text}"
    );
    assert!(!text.contains("note:"), "{text}");
}

#[test]
fn vulnerability_check_is_off_by_default() {
    let sandbox = Sandbox::new("brew-vulnerable-off");
    vulnerable_brew(&sandbox);

    assert!(sandbox.tazaa(&["refresh"]).status.success());
    let log = fs::read_to_string(sandbox.root.join("brew.log")).unwrap();
    assert!(!log.contains("vulns"), "{log}");
    let text = stdout(&sandbox.tazaa(&["status"]));
    assert!(
        text.contains("brew: 6 updates (checked just now)"),
        "{text}"
    );
}

#[test]
fn a_slow_vulnerability_scan_still_reports_the_updates() {
    let sandbox = Sandbox::new("brew-vulnerable-slow");
    fake_brew(&sandbox, "brew-outdated-vulnerable.json", "/bin/sleep 30");
    sandbox.config("[sources.brew]\ntimeout = \"3s\"\ncheck_vulnerabilities = true\n");

    let started = std::time::Instant::now();
    let refresh = sandbox.tazaa(&["refresh"]);
    assert!(refresh.status.success(), "{refresh:?}");
    assert!(started.elapsed() < std::time::Duration::from_secs(10));
    let text = stdout(&sandbox.tazaa(&["status"]));
    assert!(
        text.contains("brew: 6 updates (checked just now)"),
        "{text}"
    );
}
