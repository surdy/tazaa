//! End-to-end runs of the binary against a fake `brew` on PATH.

mod common;

use std::fs;

use common::{Sandbox, fixture, stdout};

/// A fake brew that logs each invocation, with the environment that keeps it
/// quiet, and answers `outdated` from a fixture.
fn brew_with(sandbox: &Sandbox, outdated: &str) {
    let log = sandbox.root.join("brew.log");
    sandbox.fake(
        "brew",
        &format!(
            r#"echo "$* auto=$HOMEBREW_NO_AUTO_UPDATE hints=$HOMEBREW_NO_ENV_HINTS" >> "{log}"
case "$1" in
  outdated) /bin/cat "{outdated}" ;;
esac"#,
            log = log.display(),
            outdated = fixture(outdated),
        ),
    );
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
