//! End-to-end runs of the age rules: a plugin reports what the test tells
//! it to, `tazaa refresh --force` records when items were first seen, and
//! time is moved by writing that record by hand with old timestamps.

mod common;

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

use common::{Sandbox, stdout};

const DAY: u64 = 86_400;

const RULES: &str = "[rules]\npending_longer_than = \"14d\"\nreboot_pending_longer_than = \"3d\"\n";

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs()
}

/// A sandbox with a plugin `fake` that prints `report.json`, or fails when
/// that file is missing.
fn sandbox(name: &str, config: &str) -> Sandbox {
    let sandbox = Sandbox::new(name);
    sandbox.config(config);
    let dir = sandbox.root.join("config/tazaa/providers.d");
    fs::create_dir_all(&dir).unwrap();
    let plugin = dir.join("fake");
    let report = sandbox.root.join("report.json");
    fs::write(
        &plugin,
        format!(
            "#!/bin/sh\n/bin/cat {} || {{ echo 'no network' >&2; exit 1; }}\n",
            report.display()
        ),
    )
    .unwrap();
    fs::set_permissions(&plugin, fs::Permissions::from_mode(0o755)).unwrap();
    sandbox
}

/// What the plugin reports next: these names at version `version`.
fn reports(sandbox: &Sandbox, names: &[&str], version: &str, reboot: bool) {
    let items: Vec<String> = names
        .iter()
        .map(|n| format!(r#"{{"name": "{n}", "current": "0", "available": "{version}"}}"#))
        .collect();
    fs::write(
        sandbox.root.join("report.json"),
        format!(
            r#"{{"items": [{}], "reboot_required": {reboot}}}"#,
            items.join(", ")
        ),
    )
    .unwrap();
}

fn fails(sandbox: &Sandbox) {
    let _ = fs::remove_file(sandbox.root.join("report.json"));
}

fn refresh(sandbox: &Sandbox) {
    let out = sandbox.tazaa(&["refresh", "--force"]);
    assert!(out.status.code().is_some(), "{out:?}");
}

fn seen_file(sandbox: &Sandbox) -> PathBuf {
    sandbox.root.join("cache/tazaa/.first-seen.json")
}

fn seen(sandbox: &Sandbox) -> serde_json::Value {
    serde_json::from_slice(&fs::read(seen_file(sandbox)).unwrap()).unwrap()
}

fn item_since(sandbox: &Sandbox, name: &str) -> Option<u64> {
    let seen = seen(sandbox);
    let items = seen["sources"]["fake"]["items"].as_array()?;
    let item = items.iter().find(|i| i["name"] == name)?;
    item["since"].as_u64()
}

/// Write the record by hand: these items (installed at version 0, as
/// [`reports`] says) first seen `days_ago`, and a
/// reboot first seen `reboot_days_ago` (in no known boot).
fn backdate(sandbox: &Sandbox, items: &[(&str, u64)], reboot_days_ago: Option<u64>) {
    let now = now();
    let items: Vec<String> = items
        .iter()
        .map(|(n, days)| {
            format!(
                r#"{{"name": "{n}", "current": "0", "since": {}}}"#,
                now - days * DAY
            )
        })
        .collect();
    let reboot = reboot_days_ago
        .map(|days| format!(r#", "reboot": {{"since": {}}}"#, now - days * DAY))
        .unwrap_or_default();
    fs::write(
        seen_file(sandbox),
        format!(
            r#"{{"sources": {{"fake": {{"items": [{}]{reboot}}}}}}}"#,
            items.join(", ")
        ),
    )
    .unwrap();
}

fn status(sandbox: &Sandbox) -> String {
    let out = sandbox.tazaa(&["status"]);
    assert!(out.status.success(), "{out:?}");
    stdout(&out)
}

fn banner(sandbox: &Sandbox) -> String {
    let out = sandbox.tazaa(&["banner"]);
    assert!(out.status.success(), "{out:?}");
    assert!(out.stderr.is_empty(), "{out:?}");
    stdout(&out)
}

#[test]
fn first_sighting_is_recorded_and_survives_refreshes() {
    let sandbox = sandbox("age-first", RULES);
    reports(&sandbox, &["app"], "1", false);
    let before = now();
    refresh(&sandbox);
    let since = item_since(&sandbox, "app").unwrap();
    assert!(since >= before && since <= now(), "{since}");

    backdate(&sandbox, &[("app", 21)], None);
    let old = item_since(&sandbox, "app").unwrap();
    reports(&sandbox, &["app", "tool"], "1", false);
    refresh(&sandbox);
    assert_eq!(item_since(&sandbox, "app"), Some(old));
    assert!(item_since(&sandbox, "tool").unwrap() >= before);

    let text = status(&sandbox);
    assert!(text.contains("fake: 2 updates, 1 critical"), "{text}");
    assert!(
        text.lines()
            .any(|l| l.starts_with("! app") && l.ends_with("critical: pending 21 days")),
        "{text}"
    );
    assert!(
        text.lines()
            .any(|l| l.trim_start().starts_with("tool") && !l.contains("pending")),
        "{text}"
    );
    assert!(
        banner(&sandbox).contains("fake  2 updates, 1 critical: app"),
        "{}",
        banner(&sandbox)
    );
}

#[test]
fn an_item_that_goes_away_and_returns_starts_a_fresh_clock() {
    let sandbox = sandbox("age-returns", RULES);
    reports(&sandbox, &["app"], "1", false);
    refresh(&sandbox);
    backdate(&sandbox, &[("app", 30)], None);

    // Still pending, now at a newer version: the clock keeps running.
    reports(&sandbox, &["app"], "2", false);
    refresh(&sandbox);
    assert!(status(&sandbox).contains("critical: pending 30 days"));

    // Applied, then a newer version arrives.
    reports(&sandbox, &[], "", false);
    refresh(&sandbox);
    assert_eq!(item_since(&sandbox, "app"), None);
    let before = now();
    reports(&sandbox, &["app"], "3", false);
    refresh(&sandbox);
    assert!(item_since(&sandbox, "app").unwrap() >= before);
    let text = status(&sandbox);
    assert!(text.contains("fake: 1 update (checked"), "{text}");
    assert!(!text.contains("critical"), "{text}");
    assert_eq!(
        banner(&sandbox),
        "Updates pending (run `tazaa` for details):\n  fake  1 update\n"
    );
}

#[test]
fn a_reboot_pending_too_long_is_critical() {
    let sandbox = sandbox("age-reboot", RULES);
    reports(&sandbox, &[], "", true);
    refresh(&sandbox);
    assert!(seen(&sandbox)["sources"]["fake"]["reboot"]["since"].is_u64());
    assert!(banner(&sandbox).contains("fake  reboot needed\n"));

    backdate(&sandbox, &[], Some(5));
    refresh(&sandbox);
    let text = status(&sandbox);
    assert!(
        text.contains("fake: up to date, reboot needed (critical: pending 5 days)"),
        "{text}"
    );
    assert_eq!(
        banner(&sandbox),
        "Updates pending (run `tazaa` for details):\n  \
         fake  reboot needed (critical: pending 5 days)\n"
    );

    // Rebooted: the clock stops.
    reports(&sandbox, &[], "", false);
    refresh(&sandbox);
    assert!(seen(&sandbox)["sources"].get("fake").is_none());
    assert_eq!(banner(&sandbox), "");
}

#[test]
fn both_rules_are_off_unless_configured() {
    let sandbox = sandbox("age-off", "");
    reports(&sandbox, &["app"], "1", true);
    // Sightings are recorded anyway, so turning a rule on later has history.
    refresh(&sandbox);
    assert!(item_since(&sandbox, "app").is_some());
    backdate(&sandbox, &[("app", 400)], Some(400));
    let text = status(&sandbox);
    assert!(
        !text.contains("critical") && !text.contains("pending"),
        "{text}"
    );
    assert_eq!(
        banner(&sandbox),
        "Updates pending (run `tazaa` for details):\n  fake  1 update, reboot needed\n"
    );

    // Only the one configured.
    sandbox.config("[rules]\npending_longer_than = \"1w\"\n");
    assert!(status(&sandbox).contains("critical: pending 400 days"));
    assert!(banner(&sandbox).contains("1 critical: app, reboot needed\n"));
    sandbox.config("[rules]\nreboot_pending_longer_than = \"1w\"\n");
    let text = status(&sandbox);
    assert!(
        text.contains("fake: 1 update, reboot needed (critical"),
        "{text}"
    );
    assert!(!text.contains("! app"), "{text}");
}

#[test]
fn a_failed_check_keeps_the_record() {
    let sandbox = sandbox("age-failed", RULES);
    reports(&sandbox, &["app"], "1", true);
    refresh(&sandbox);
    backdate(&sandbox, &[("app", 20)], Some(20));
    let record = fs::read_to_string(seen_file(&sandbox)).unwrap();
    fails(&sandbox);
    refresh(&sandbox);
    assert!(status(&sandbox).contains("fake: check failed"));
    assert_eq!(fs::read_to_string(seen_file(&sandbox)).unwrap(), record);

    // Back again: the clocks kept running.
    reports(&sandbox, &["app"], "1", true);
    refresh(&sandbox);
    let text = status(&sandbox);
    assert!(text.contains("critical: pending 20 days"), "{text}");
    assert!(
        text.contains("reboot needed (critical: pending 20 days)"),
        "{text}"
    );
}

#[test]
fn critical_items_also_say_how_long_they_have_waited() {
    let sandbox = sandbox("age-overlap", &format!("{RULES}watchlist = [\"tool\"]\n"));
    reports(&sandbox, &["tool"], "1", false);
    refresh(&sandbox);
    backdate(&sandbox, &[("tool", 30)], None);
    let text = status(&sandbox);
    assert!(
        text.contains("critical: watchlist \"tool\", pending 30 days"),
        "{text}"
    );
}

#[test]
fn an_update_applied_short_of_the_newest_starts_a_fresh_clock() {
    let sandbox = sandbox("age-partial", RULES);
    reports(&sandbox, &["app"], "2", false);
    refresh(&sandbox);
    backdate(&sandbox, &[("app", 30)], None);
    assert!(status(&sandbox).contains("critical: pending 30 days"));
    // Version 2 was installed, and 3 is out by the next check.
    fs::write(
        sandbox.root.join("report.json"),
        r#"{"items": [{"name": "app", "current": "2", "available": "3"}]}"#,
    )
    .unwrap();
    refresh(&sandbox);
    assert!(!status(&sandbox).contains("critical"));
}

#[test]
fn a_removed_source_is_forgotten() {
    let sandbox = sandbox("age-removed", RULES);
    reports(&sandbox, &["app"], "1", false);
    refresh(&sandbox);
    assert!(item_since(&sandbox, "app").is_some());
    sandbox.config(&format!("{RULES}\n[sources.fake]\nenabled = false\n"));
    refresh(&sandbox);
    assert!(seen(&sandbox)["sources"].get("fake").is_none());
}

#[test]
fn a_corrupt_record_starts_afresh() {
    let sandbox = sandbox("age-corrupt", RULES);
    reports(&sandbox, &["app"], "1", true);
    refresh(&sandbox);
    fs::write(seen_file(&sandbox), "{\"sources\": {\"fa").unwrap();
    // Readers shrug it off.
    assert!(banner(&sandbox).contains("fake  1 update, reboot needed"));
    assert!(!status(&sandbox).contains("critical"));
    // The next refresh replaces it.
    let before = now();
    refresh(&sandbox);
    assert!(item_since(&sandbox, "app").unwrap() >= before);
}
