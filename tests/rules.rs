//! End-to-end runs of the `[rules]` watchlist against cache files written by
//! hand, through both readers: the banner and `tazaa status`.

mod common;

use std::fs;

use common::{Sandbox, stdout};

fn write_cache(sandbox: &Sandbox, source: &str, report: &str) {
    let path = sandbox.cache_file(source);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(
        path,
        format!(
            r#"{{"source": "{source}", "checked_at": 1, "duration_ms": 1, "status": "ok", "report": {report}}}"#
        ),
    )
    .unwrap();
}

/// Sources with and without native signals, and names of every awkward shape.
fn cache(sandbox: &Sandbox) {
    write_cache(
        sandbox,
        "flatpak",
        r#"{"items": [{"name": "org.mozilla.firefox", "available": "2.0"}, {"name": "org.gnome.Platform"}]}"#,
    );
    write_cache(
        sandbox,
        "brew",
        r#"{"items": [{"name": "git"}, {"name": "user/tap/tool"}]}"#,
    );
    write_cache(
        sandbox,
        "apt",
        r#"{"items": [{"name": "git"}, {"name": "libc6:i386"}, {"name": "openssl", "severity": "critical"}]}"#,
    );
    write_cache(
        sandbox,
        "fwupd",
        r#"{"items": [{"name": "System Firmware"}, {"name": "UEFI dbx", "severity": "critical"}]}"#,
    );
    write_cache(
        sandbox,
        "image",
        r#"{"items": [{"name": "ghcr.io/ublue-os/aurora:stable"}], "reboot_required": true}"#,
    );
}

fn banner(sandbox: &Sandbox) -> String {
    let out = sandbox.tazaa(&["banner"]);
    assert!(out.status.success(), "{out:?}");
    assert!(out.stderr.is_empty(), "{out:?}");
    stdout(&out)
}

fn status(sandbox: &Sandbox) -> String {
    let out = sandbox.tazaa(&["status"]);
    assert!(out.status.success(), "{out:?}");
    stdout(&out)
}

/// The banner line of one source.
fn line<'a>(text: &'a str, source: &str) -> &'a str {
    text.lines()
        .find(|l| l.trim_start().starts_with(&format!("{source} ")))
        .unwrap_or_else(|| panic!("no {source} line in {text}"))
}

#[test]
fn watchlist_raises_items_in_sources_without_native_signals() {
    let sandbox = Sandbox::new("rules-flatpak");
    cache(&sandbox);
    sandbox.config("[rules]\nwatchlist = [\"*firefox*\"]\n");

    let text = banner(&sandbox);
    assert_eq!(
        line(&text, "flatpak"),
        "  flatpak  2 updates, 1 critical: org.mozilla.firefox"
    );

    let text = status(&sandbox);
    assert!(
        text.contains("flatpak: 2 updates, 1 critical (checked"),
        "{text}"
    );
    assert!(
        text.contains("! org.mozilla.firefox  2.0  critical: watchlist \"*firefox*\"\n"),
        "{text}"
    );
    assert!(text.contains("\n  org.gnome.Platform\n"), "{text}");
    // The source's own verdicts are told apart from the rule's.
    assert!(
        text.contains("! openssl  critical: marked by apt\n"),
        "{text}"
    );
}

#[test]
fn source_prefix_limits_an_entry_to_that_source() {
    let sandbox = Sandbox::new("rules-prefix");
    cache(&sandbox);
    sandbox.config("[rules]\nwatchlist = [\"brew:git\"]\n");

    let text = banner(&sandbox);
    assert_eq!(line(&text, "brew"), "  brew     2 updates, 1 critical: git");
    // apt's git is untouched; only its own critical openssl is named.
    assert_eq!(
        line(&text, "apt"),
        "  apt      3 updates, 1 critical: openssl"
    );

    let text = status(&sandbox);
    assert!(
        text.contains("! git  critical: watchlist \"brew:git\""),
        "{text}"
    );
    assert!(text.contains("\n  git\n"), "{text}");
}

#[test]
fn a_config_change_applies_without_a_refresh() {
    let sandbox = Sandbox::new("rules-no-refresh");
    cache(&sandbox);
    let before = fs::read(sandbox.cache_file("brew")).unwrap();

    assert_eq!(line(&banner(&sandbox), "brew"), "  brew     2 updates");
    sandbox.config("[rules]\nwatchlist = [\"git\"]\n");
    let text = banner(&sandbox);
    assert_eq!(line(&text, "brew"), "  brew     2 updates, 1 critical: git");
    assert_eq!(
        line(&text, "apt"),
        "  apt      3 updates, 2 critical: git, openssl"
    );
    sandbox.config("");
    assert_eq!(line(&banner(&sandbox), "brew"), "  brew     2 updates");

    // Nothing was baked into the cache.
    assert_eq!(fs::read(sandbox.cache_file("brew")).unwrap(), before);
}

#[test]
fn broken_rules_leave_the_banner_quiet_and_status_loud() {
    for (config, error) in [
        ("[rules]\nwatchlist = [\"brew:\"]\n", "no pattern after ':'"),
        ("[rules]\nwatchlist = \"git\"\n", "invalid config file"),
        ("[rules]\nwatchlst = [\"git\"]\n", "watchlst"),
        ("not toml [", "invalid config file"),
    ] {
        let sandbox = Sandbox::new("rules-broken");
        cache(&sandbox);
        sandbox.config(config);

        // No rules apply, but the sources' own criticals still show.
        let text = banner(&sandbox);
        assert_eq!(line(&text, "brew"), "  brew     2 updates", "{config}");
        assert!(text.contains("1 critical: openssl"), "{text}");
        assert!(text.contains("1 critical: UEFI dbx"), "{text}");

        let out = sandbox.tazaa(&["status"]);
        assert!(!out.status.success(), "{config}: {out:?}");
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(stderr.contains(error), "{config}: {stderr}");
    }
}

#[test]
fn unknown_source_in_the_watchlist_is_rejected_by_status() {
    let sandbox = Sandbox::new("rules-unknown");
    cache(&sandbox);
    sandbox.config("[rules]\nwatchlist = [\"brw:git\", \"openssl*\"]\n");

    let out = sandbox.tazaa(&["status"]);
    assert!(!out.status.success());
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains(r#"watchlist entry "brw:git": "brw" is not a known source"#),
        "{stderr}"
    );
    // A multiarch name without its source reads as an unknown source too,
    // and the message shows the entry as written.
    for entry in ["libc6:i386", "aurora:stable"] {
        sandbox.config(&format!("[rules]\nwatchlist = [{entry:?}]\n"));
        let stderr = String::from_utf8_lossy(&sandbox.tazaa(&["status"]).stderr).into_owned();
        assert!(stderr.contains(&format!("{entry:?}")), "{stderr}");
    }

    // The banner cannot check source ids; such an entry simply never matches.
    sandbox.config("[rules]\nwatchlist = [\"brw:git\", \"*firefox*\"]\n");
    let text = banner(&sandbox);
    assert_eq!(line(&text, "brew"), "  brew     2 updates");
    assert!(text.contains("1 critical: org.mozilla.firefox"), "{text}");
}

#[test]
fn patterns_fit_each_sources_names() {
    let sandbox = Sandbox::new("rules-patterns");
    cache(&sandbox);
    sandbox.config(
        r#"
        [rules]
        watchlist = [
            "libc6",              # apt multiarch, arch ignored
            "SYSTEM firmware",    # fwupd name with a space, any case
            "image:aurora:stable", # last part of the image reference, with its tag
            "brew:tool",          # a tap formula by its short name
            "org.gnome.Platfor?", # one-character wildcard
        ]
        "#,
    );
    let text = banner(&sandbox);
    assert_eq!(
        line(&text, "apt"),
        "  apt      3 updates, 2 critical: libc6:i386, openssl"
    );
    assert_eq!(
        line(&text, "fwupd"),
        "  fwupd    2 updates, 2 critical: System Firmware, UEFI dbx"
    );
    assert_eq!(
        line(&text, "image"),
        "  image    1 update, 1 critical: ghcr.io/ublue-os/aurora:stable, reboot needed"
    );
    assert_eq!(
        line(&text, "brew"),
        "  brew     2 updates, 1 critical: user/tap/tool"
    );
    assert_eq!(
        line(&text, "flatpak"),
        "  flatpak  2 updates, 1 critical: org.gnome.Platform"
    );

    // The image's short name without its tag works too.
    sandbox.config("[rules]\nwatchlist = [\"aurora\"]\n");
    assert!(banner(&sandbox).contains("1 critical: ghcr.io/ublue-os/aurora:stable"));

    // Near misses do not match.
    sandbox.config("[rules]\nwatchlist = [\"firefox\", \"ublue-os\", \"libc\", \"tap\"]\n");
    let text = banner(&sandbox);
    assert!(!text.contains("firefox"), "{text}");
    assert_eq!(line(&text, "image"), "  image    1 update, reboot needed");
    assert_eq!(line(&text, "brew"), "  brew     2 updates");
    assert_eq!(
        line(&text, "apt"),
        "  apt      3 updates, 1 critical: openssl"
    );
}
