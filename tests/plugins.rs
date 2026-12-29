//! End-to-end runs of external plugins in the sandbox's `providers.d`.

mod common;

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use common::{Sandbox, fixture, stdout};

fn stderr(output: &std::process::Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

fn providers(sandbox: &Sandbox) -> PathBuf {
    let dir = sandbox.root.join("config/tazaa/providers.d");
    fs::create_dir_all(&dir).unwrap();
    dir
}

/// Install a plugin whose body is the given shell script.
fn plugin(sandbox: &Sandbox, file: &str, script: &str) -> PathBuf {
    let path = providers(sandbox).join(file);
    fs::write(&path, format!("#!/bin/sh\n{script}\n")).unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
    path
}

fn cache(sandbox: &Sandbox, id: &str) -> String {
    fs::read_to_string(sandbox.cache_file(id)).unwrap_or_default()
}

#[test]
fn example_plugin_shows_in_status_and_banner() {
    let sandbox = Sandbox::new("plugin-example");
    // Like the real rustup: exit 100 when an update is available.
    sandbox.fake(
        "rustup",
        &format!("/bin/cat {}\nexit 100", fixture("rustup-check.txt")),
    );
    let example = Path::new(env!("CARGO_MANIFEST_DIR")).join("examples/rustup.sh");
    let installed = providers(&sandbox).join("rustup.sh");
    fs::copy(example, &installed).unwrap();

    let refresh = sandbox.tazaa(&["refresh"]);
    assert!(refresh.status.success(), "{refresh:?}");

    let status = stdout(&sandbox.tazaa(&["status"]));
    assert!(
        status.contains("rustup: 2 updates (checked just now)"),
        "{status}"
    );
    assert!(
        status
            .contains("stable-x86_64-unknown-linux-gnu   1.99.1 -> 1.101.0  (released 2026-12-22)"),
        "{status}"
    );
    assert!(status.contains("apply: rustup update"), "{status}");
    let banner = stdout(&sandbox.tazaa(&["banner"]));
    assert!(banner.contains("rustup  2 updates"), "{banner}");

    // Its own option reaches it: only the nightly channel.
    sandbox.config("[sources.rustup]\nchannels = \"nightly\"\n");
    assert!(sandbox.tazaa(&["refresh", "--force"]).status.success());
    let status = stdout(&sandbox.tazaa(&["status"]));
    assert!(status.contains("rustup: 1 update "), "{status}");
    assert!(status.contains("nightly-x86_64"), "{status}");

    // A removed plugin is forgotten at the next refresh.
    fs::remove_file(installed).unwrap();
    sandbox.config("");
    sandbox.tazaa(&["refresh"]);
    assert!(!sandbox.cache_file("rustup").exists());
    assert!(stdout(&sandbox.tazaa(&["banner"])).is_empty());
}

#[test]
fn failing_plugins_are_recorded_and_others_still_succeed() {
    let sandbox = Sandbox::new("plugin-failures");
    plugin(&sandbox, "good", r#"echo '{"items": [{"name": "pkg"}]}'"#);
    plugin(&sandbox, "crash.sh", "echo 'boom: no network' >&2\nexit 3");
    plugin(&sandbox, "junk.sh", "echo 'this is not json'");
    plugin(&sandbox, "wrong.sh", r#"echo '{"items": [{"name": 7}]}'"#);
    plugin(&sandbox, "sleepy.sh", "exec /bin/sleep 30");
    sandbox.config("[sources.sleepy]\ntimeout = \"1s\"\n");

    let started = Instant::now();
    let refresh = sandbox.tazaa(&["refresh"]);
    assert!(started.elapsed() < Duration::from_secs(10));
    assert!(!refresh.status.success());

    assert!(cache(&sandbox, "good").contains(r#""status": "ok""#));
    for (id, expected) in [
        ("crash", "boom: no network"),
        ("junk", "did not print a JSON report"),
        ("wrong", "`items[0].name` must be a string"),
        ("sleepy", "timed out after 1s"),
    ] {
        let entry = cache(&sandbox, id);
        assert!(entry.contains(r#""status": "error""#), "{id}: {entry}");
        assert!(entry.contains(expected), "{id}: {entry}");
    }
    let status = stdout(&sandbox.tazaa(&["status"]));
    assert!(status.contains("good: 1 update"), "{status}");
    assert!(status.contains("crash: check failed"), "{status}");
    let banner = stdout(&sandbox.tazaa(&["banner"]));
    assert!(
        banner.contains("good") && !banner.contains("crash"),
        "{banner}"
    );
}

#[test]
fn plugins_are_configured_like_built_in_sources() {
    let sandbox = Sandbox::new("plugin-config");
    let runs = sandbox.root.join("runs");
    plugin(
        &sandbox,
        "counted",
        &format!(
            "echo run >> {}\necho '{{\"items\": [{{\"name\": \"'\"$TAZAA_OPT_GREETING\"'\"}}]}}'",
            runs.display()
        ),
    );
    plugin(&sandbox, "off", r#"echo '{"items": [{"name": "x"}]}'"#);
    sandbox.config(
        "[sources.counted]\ninterval = \"1h\"\ngreeting = \"hello there\"\n\n\
         [sources.off]\nenabled = false\n",
    );

    assert!(sandbox.tazaa(&["refresh"]).status.success());
    assert!(sandbox.tazaa(&["refresh"]).status.success());
    assert_eq!(fs::read_to_string(&runs).unwrap().lines().count(), 1);
    assert!(sandbox.tazaa(&["refresh", "--force"]).status.success());
    assert_eq!(fs::read_to_string(&runs).unwrap().lines().count(), 2);

    let status = stdout(&sandbox.tazaa(&["status"]));
    assert!(status.contains("counted: 1 update"), "{status}");
    assert!(status.contains("hello there"), "{status}");
    assert!(!sandbox.cache_file("off").exists());
    assert!(!status.contains("off"), "{status}");

    // A table for something that is neither built in nor installed is still a typo.
    sandbox.config("[sources.countd]\n");
    let refresh = sandbox.tazaa(&["refresh"]);
    assert!(!refresh.status.success());
    assert!(stderr(&refresh).contains("[sources.countd] is not a known source"));
}

#[test]
fn unusable_files_are_skipped_with_a_reason_in_refresh_only() {
    let sandbox = Sandbox::new("plugin-skipped");
    plugin(&sandbox, "good", r#"echo '{}'"#);
    let plain = plugin(&sandbox, "plain.sh", r#"echo '{}'"#);
    fs::set_permissions(plain, fs::Permissions::from_mode(0o644)).unwrap();
    plugin(
        &sandbox,
        "flatpak.sh",
        r#"echo '{"items": [{"name": "fake"}]}'"#,
    );
    plugin(&sandbox, "twin.sh", r#"echo '{}'"#);
    plugin(&sandbox, "twin.py", r#"echo '{}'"#);
    plugin(&sandbox, "Bad Name", r#"echo '{}'"#);
    plugin(&sandbox, "good~", "exit 1");
    plugin(&sandbox, ".hidden", "exit 1");

    let refresh = sandbox.tazaa(&["refresh"]);
    assert!(refresh.status.success(), "{refresh:?}");
    let err = stderr(&refresh);
    for expected in [
        "plugin plain.sh skipped: not executable",
        "plugin flatpak.sh skipped: `flatpak` is the name of a built-in source",
        "plugins twin.py, twin.sh skipped: they share the id `twin`",
        "plugin Bad Name skipped: the name must be",
    ] {
        assert!(err.contains(expected), "{err}");
    }
    assert!(err.contains("plugin .hidden skipped: hidden"), "{err}");
    assert!(
        err.contains("plugin good~ skipped: looks like a backup"),
        "{err}"
    );
    assert!(sandbox.cache_file("good").exists());
    for id in ["plain", "flatpak", "twin"] {
        assert!(!sandbox.cache_file(id).exists(), "{id}");
    }
    assert!(stdout(&sandbox.tazaa(&["banner"])).is_empty());

    // A config table for a plugin that cannot run is not a typo, and does
    // not stop the other sources.
    sandbox.config("[sources.plain]\nenabled = false\n\n[sources.twin]\ninterval = \"1h\"\n");
    let refresh = sandbox.tazaa(&["refresh", "--force"]);
    assert!(refresh.status.success(), "{refresh:?}");
    assert!(stderr(&refresh).contains("plain.sh skipped: not executable"));
    assert!(sandbox.cache_file("good").exists());

    // A directory anyone can write to is not trusted at all.
    fs::set_permissions(providers(&sandbox), fs::Permissions::from_mode(0o777)).unwrap();
    let refresh = sandbox.tazaa(&["refresh", "--force"]);
    assert!(stderr(&refresh).contains("the directory is writable by everyone"));
    assert!(!sandbox.cache_file("good").exists());
}

#[test]
fn hostile_output_is_cleaned_and_capped() {
    let sandbox = Sandbox::new("plugin-hostile");
    // JSON escapes decode to real ESC and BEL characters.
    plugin(
        &sandbox,
        "evil",
        r#"printf '%s\n' '{"items": [{"name": "a\u001b]0;owned\u0007b\u001b[2J", "detail": "d\r\u001b[31m"}], "notes": ["n\u001b[1A"], "apply_hint": "run\u001b[K me"}'"#,
    );
    // Its failure message comes from stderr, which is just as untrusted.
    plugin(
        &sandbox,
        "loud",
        r#"printf '\033]0;owned\007\033[2Jbroken\n' >&2; exit 1"#,
    );
    // 2 MiB of output, built with shell builtins only.
    plugin(
        &sandbox,
        "flood",
        "s=x; i=0; while [ $i -lt 21 ]; do s=$s$s; i=$((i+1)); done; echo \"$s\"",
    );

    let refresh = sandbox.tazaa(&["refresh"]);
    let err = stderr(&refresh);
    assert!(err.contains("loud: `"), "{err}");
    assert!(err.contains("]0;owned[2Jbroken"), "{err}");
    let status = stdout(&sandbox.tazaa(&["status"]));
    let banner = stdout(&sandbox.tazaa(&["banner"]));
    for text in [
        &status,
        &banner,
        &err,
        &cache(&sandbox, "evil"),
        &cache(&sandbox, "loud"),
    ] {
        assert!(
            !text.contains('\u{1b}') && !text.contains('\u{7}'),
            "{text:?}"
        );
        assert!(!text.contains("\\u001b"), "{text:?}");
    }
    assert!(status.contains("a]0;ownedb[2J"), "{status}");
    assert!(status.contains("apply: run[K me"), "{status}");
    assert!(cache(&sandbox, "flood").contains("printed more than 1024 KiB"));
    assert!(fs::metadata(sandbox.cache_file("flood")).unwrap().len() < 4096);
}
