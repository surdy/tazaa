//! Debian and Ubuntu packages, via apt.
//!
//! Refreshing the package lists (`apt update`) needs root, so this source
//! never does it: it simulates an upgrade against whatever the system last
//! fetched and says so when that is old or has never happened.

use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use anyhow::Result;

use super::{Source, find_program, run};
use crate::report::{Item, Report, Severity};

/// `stale_after` comes from `[sources.apt]` in the config file; the paths
/// are fixed and only swapped by tests.
#[derive(serde::Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Apt {
    /// Package lists older than this get a note in the detailed view.
    #[serde(deserialize_with = "crate::config::duration")]
    pub stale_after: Duration,
    /// Where apt keeps the lists it fetched.
    #[serde(skip)]
    pub lists_dir: PathBuf,
    /// Touched after every successful `apt update` on Ubuntu (an
    /// update-notifier hook) and by the daily apt timer on both distros.
    #[serde(skip)]
    pub update_stamp: PathBuf,
    /// Written by package hooks when an installed update wants a reboot.
    #[serde(skip)]
    pub reboot_marker: PathBuf,
}

impl Default for Apt {
    fn default() -> Self {
        Self {
            stale_after: Duration::from_secs(7 * 86_400),
            lists_dir: "/var/lib/apt/lists".into(),
            update_stamp: "/var/lib/apt/periodic/update-success-stamp".into(),
            reboot_marker: "/var/run/reboot-required".into(),
        }
    }
}

/// `apt-get upgrade --with-new-pkgs` is exactly what `apt upgrade` does:
/// upgrade what can be upgraded, installing new dependencies but never
/// removing anything. That is the command we tell the user to run, so the
/// list matches what they would get. Packages that would need a removal
/// (or are held, or phased) are only counted, from the summary line.
/// `apt-get`'s output is meant for scripts; `apt list --upgradable` warns
/// that its interface is unstable.
const SIMULATE: [&str; 5] = [
    "-s",
    "-o",
    "Debug::NoLocking=true",
    "--with-new-pkgs",
    "upgrade",
];

impl Source for Apt {
    fn id(&self) -> &'static str {
        "apt"
    }

    fn detect(&self) -> bool {
        find_program("apt-get").is_some()
    }

    fn check(&self) -> Result<Report> {
        let output = run("apt-get", &SIMULATE)?;
        Ok(self.report(&output, SystemTime::now()))
    }
}

impl Apt {
    /// Everything `check` does apart from running apt-get.
    fn report(&self, simulation: &str, now: SystemTime) -> Report {
        let simulation = parse_simulation(simulation);
        let lists = lists_age(&self.lists_dir, &self.update_stamp, now);
        let notes = [
            lists_note(lists, self.stale_after),
            kept_back_note(simulation.not_upgraded),
        ]
        .into_iter()
        .flatten()
        .collect();
        Report {
            items: simulation.items,
            reboot_required: self.reboot_marker.exists(),
            apply_hint: Some("sudo apt upgrade".into()),
            notes,
        }
    }
}

#[derive(Debug, Default, PartialEq, Eq)]
struct Simulation {
    items: Vec<Item>,
    /// The "N not upgraded" count: held, kept back or phased packages.
    not_upgraded: usize,
}

/// Read the `Inst` lines and the summary line of a simulated upgrade.
fn parse_simulation(output: &str) -> Simulation {
    let mut sim = Simulation::default();
    for line in output.lines() {
        if let Some(rest) = line.strip_prefix("Inst ") {
            sim.items.extend(parse_inst(rest));
        } else if let Some(count) = not_upgraded(line) {
            sim.not_upgraded = count;
        }
    }
    sim
}

/// `name [old] (new Origin:Release/suite, Origin:Release/suite [arch]) [...]`.
/// A package without `[old]` is newly installed as a dependency of an
/// upgrade, not an update in itself, so it is skipped.
fn parse_inst(rest: &str) -> Option<Item> {
    let (name, rest) = rest.split_once(' ')?;
    let old = rest.strip_prefix('[')?.split_once(']')?;
    let (current, rest) = (old.0, old.1.trim_start());
    let inner = rest.strip_prefix('(')?.split_once(')')?.0;
    // Drop the trailing ` [arch]`.
    let inner = inner.rsplit_once(" [").map_or(inner, |(head, _)| head);
    let (available, origins) = inner.split_once(' ').unwrap_or((inner, ""));
    let suites: Vec<&str> = origins
        .split(", ")
        .filter_map(|origin| origin.trim().rsplit_once('/').map(|(_, suite)| suite))
        .collect();
    let security = suites.iter().find(|s| is_security(s));
    Some(Item {
        name: name.to_string(),
        current: Some(current.to_string()),
        available: Some(available.to_string()),
        severity: if security.is_some() {
            Severity::Critical
        } else {
            Severity::Normal
        },
        detail: security.or(suites.first()).map(|s| s.to_string()),
    })
}

/// The security pocket: Debian's `bookworm-security` (shown by suite, e.g.
/// `stable-security`) and Ubuntu's `noble-security`. Ubuntu Pro's ESM
/// pockets (`jammy-infra-security`, `jammy-apps-security`) carry security
/// fixes too and count; `jammy-infra-updates` does not.
fn is_security(suite: &str) -> bool {
    suite.ends_with("-security")
}

/// `47 upgraded, 0 newly installed, 0 to remove and 1 not upgraded.`
fn not_upgraded(line: &str) -> Option<usize> {
    let head = line.strip_suffix(" not upgraded.")?;
    head.rsplit_once(' ')?.1.parse().ok()
}

fn kept_back_note(count: usize) -> Option<String> {
    match count {
        0 => None,
        1 => {
            Some("1 package kept back (held, phased, or needs `sudo apt full-upgrade`)".to_string())
        }
        n => Some(format!(
            "{n} packages kept back (held, phased, or needs `sudo apt full-upgrade`)"
        )),
    }
}

/// When the package lists were last fetched, or `None` if they never were.
///
/// The list files themselves are no help: apt stamps them with the server's
/// Last-Modified time, which can be months old for a quiet suite. What does
/// move on every `apt update`, even when nothing changed, is the `partial`
/// download directory; the lists directory moves whenever a file in it is
/// replaced; and the success stamp is written where the hook exists. Take
/// the newest of these.
fn lists_age(lists_dir: &Path, stamp: &Path, now: SystemTime) -> Option<Duration> {
    if !has_lists(lists_dir) {
        return None;
    }
    let fetched = [
        lists_dir.to_path_buf(),
        lists_dir.join("partial"),
        stamp.into(),
    ]
    .iter()
    .filter_map(|p| fs::metadata(p).and_then(|m| m.modified()).ok())
    .max()?;
    Some(now.duration_since(fetched).unwrap_or_default())
}

/// Whether anything was ever fetched: any file besides apt's lock and
/// working directories.
fn has_lists(lists_dir: &Path) -> bool {
    let Ok(dir) = fs::read_dir(lists_dir) else {
        return false;
    };
    dir.filter_map(|e| e.ok())
        .any(|e| e.file_name() != "lock" && e.file_type().is_ok_and(|t| t.is_file()))
}

/// Never fetched counts as stale: the simulation can only see what was.
fn lists_note(age: Option<Duration>, stale_after: Duration) -> Option<String> {
    let Some(age) = age else {
        return Some(
            "package lists have never been fetched; run `sudo apt update` to see updates, \
             and `tazaa apt enable-refresh` to have apt refresh them daily"
                .to_string(),
        );
    };
    if age < stale_after {
        return None;
    }
    let days = age.as_secs() / 86_400;
    let age = match days {
        0 => format!("{} hours", age.as_secs() / 3600),
        1 => "1 day".to_string(),
        n => format!("{n} days"),
    };
    Some(format!(
        "package lists are {age} old; run `sudo apt update` to refresh them, \
         and `tazaa apt enable-refresh` to have apt refresh them daily"
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    const DEBIAN: &str = include_str!("../../tests/fixtures/apt-get-upgrade-debian.txt");
    const UBUNTU: &str = include_str!("../../tests/fixtures/apt-get-upgrade-ubuntu.txt");
    const EDGE: &str = include_str!("../../tests/fixtures/apt-get-upgrade-edge-cases.txt");

    fn find<'a>(items: &'a [Item], name: &str) -> &'a Item {
        items.iter().find(|i| i.name == name).unwrap()
    }

    #[test]
    fn debian_upgrades_with_security_pocket() {
        let sim = parse_simulation(DEBIAN);
        // Matches the summary line: 47 upgraded, held `tar` not upgraded.
        assert_eq!(sim.items.len(), 47);
        assert_eq!(sim.not_upgraded, 1);
        assert!(sim.items.iter().all(|i| i.name != "tar"));

        let bash = find(&sim.items, "bash");
        assert_eq!(bash.current.as_deref(), Some("5.2.15-2+b2"));
        assert_eq!(bash.available.as_deref(), Some("5.2.15-2+b13"));
        assert_eq!(bash.severity, Severity::Normal);
        assert_eq!(bash.detail.as_deref(), Some("oldstable"));

        // Epoch kept as part of the version.
        let libc = find(&sim.items, "bsdutils");
        assert_eq!(libc.current.as_deref(), Some("1:2.38.1-5+b1"));
        assert_eq!(libc.available.as_deref(), Some("1:2.38.1-5+deb12u4"));
        assert_eq!(libc.severity, Severity::Critical);
        assert_eq!(libc.detail.as_deref(), Some("oldstable-security"));

        // In both the point release and the security pocket.
        let gcrypt = find(&sim.items, "libgcrypt20");
        assert_eq!(gcrypt.severity, Severity::Critical);
        assert_eq!(gcrypt.detail.as_deref(), Some("oldstable-security"));
    }

    #[test]
    fn ubuntu_upgrades_with_security_pocket() {
        let sim = parse_simulation(UBUNTU);
        assert_eq!(sim.items.len(), 58);
        assert_eq!(sim.not_upgraded, 1);

        let libc = find(&sim.items, "libc6");
        assert_eq!(libc.current.as_deref(), Some("2.35-0ubuntu3.6"));
        assert_eq!(libc.available.as_deref(), Some("2.35-0ubuntu3.20"));
        assert_eq!(libc.severity, Severity::Critical);
        assert_eq!(libc.detail.as_deref(), Some("jammy-security"));

        let base = find(&sim.items, "base-files");
        assert_eq!(base.severity, Severity::Normal);
        assert_eq!(base.detail.as_deref(), Some("jammy-updates"));
    }

    #[test]
    fn edge_cases() {
        let sim = parse_simulation(EDGE);
        let names: Vec<&str> = sim.items.iter().map(|i| i.name.as_str()).collect();
        // New dependency (no old version) and removals are not updates.
        assert_eq!(
            names,
            [
                "libc6:i386",
                "linux-image-generic",
                "libfoo",
                "libbar",
                "libbaz",
                "tazaa-test"
            ]
        );
        assert_eq!(sim.not_upgraded, 12);

        let i386 = &sim.items[0];
        assert_eq!(i386.severity, Severity::Critical);
        assert_eq!(i386.detail.as_deref(), Some("noble-security"));

        assert_eq!(sim.items[2].severity, Severity::Critical);
        assert_eq!(sim.items[2].detail.as_deref(), Some("jammy-infra-security"));
        assert_eq!(sim.items[3].severity, Severity::Critical);
        assert_eq!(sim.items[4].severity, Severity::Normal);
        assert_eq!(sim.items[4].detail.as_deref(), Some("jammy-infra-updates"));

        // A flat repository without a Release file has no suite at all.
        let local = &sim.items[5];
        assert_eq!(local.current.as_deref(), Some("1:1.0"));
        assert_eq!(local.available.as_deref(), Some("1:2.0"));
        assert_eq!(local.detail, None);
        assert_eq!(local.severity, Severity::Normal);
    }

    #[test]
    fn nothing_pending() {
        let out = "Reading package lists...\nCalculating upgrade...\n\
                   0 upgraded, 0 newly installed, 0 to remove and 0 not upgraded.\n";
        assert_eq!(parse_simulation(out), Simulation::default());
        assert_eq!(parse_simulation(""), Simulation::default());
    }

    #[test]
    fn kept_back_wording() {
        assert_eq!(kept_back_note(0), None);
        assert!(
            kept_back_note(1)
                .unwrap()
                .starts_with("1 package kept back")
        );
        assert!(
            kept_back_note(3)
                .unwrap()
                .starts_with("3 packages kept back")
        );
    }

    fn temp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("tazaa-apt-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn empty_or_missing_lists_were_never_fetched() {
        let dir = temp_dir("empty");
        fs::create_dir(dir.join("partial")).unwrap();
        fs::write(dir.join("lock"), "").unwrap();
        let stamp = dir.join("no-stamp");
        assert_eq!(lists_age(&dir, &stamp, SystemTime::now()), None);
        assert_eq!(
            lists_age(&dir.join("missing"), &stamp, SystemTime::now()),
            None
        );
        let note = lists_note(None, Duration::from_secs(1)).unwrap();
        assert!(note.contains("never been fetched"), "{note}");
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn age_comes_from_newest_of_directory_and_stamp() {
        let dir = temp_dir("age");
        fs::write(
            dir.join("deb.debian.org_debian_dists_bookworm_InRelease"),
            "",
        )
        .unwrap();
        let stamp = dir.join("stamp");
        // Lists directory was just written; an old stamp does not make it stale.
        fs::write(&stamp, "").unwrap();
        // Taken after the last write into the directory, which bumps its mtime.
        let now = SystemTime::now();
        fs::File::options()
            .write(true)
            .open(&stamp)
            .unwrap()
            .set_modified(now - Duration::from_secs(30 * 86_400))
            .unwrap();
        let age = lists_age(&dir, &stamp, now + Duration::from_secs(10 * 86_400)).unwrap();
        assert!(age >= Duration::from_secs(10 * 86_400));
        assert!(age < Duration::from_secs(11 * 86_400));
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn stale_note_gives_age() {
        let week = Duration::from_secs(7 * 86_400);
        assert_eq!(lists_note(Some(Duration::from_secs(86_400)), week), None);
        assert_eq!(
            lists_note(Some(Duration::from_secs(9 * 86_400 + 5)), week).unwrap(),
            "package lists are 9 days old; run `sudo apt update` to refresh them, \
             and `tazaa apt enable-refresh` to have apt refresh them daily"
        );
        assert_eq!(
            lists_note(
                Some(Duration::from_secs(5 * 3600)),
                Duration::from_secs(3600)
            )
            .unwrap(),
            "package lists are 5 hours old; run `sudo apt update` to refresh them, \
             and `tazaa apt enable-refresh` to have apt refresh them daily"
        );
    }

    #[test]
    fn report_combines_simulation_lists_and_reboot_marker() {
        let dir = temp_dir("report");
        let apt = Apt {
            lists_dir: dir.join("lists"),
            update_stamp: dir.join("stamp"),
            reboot_marker: dir.join("reboot-required"),
            ..Apt::default()
        };
        let now = SystemTime::now();

        let report = apt.report(DEBIAN, now);
        assert_eq!(report.items.len(), 47);
        assert!(!report.reboot_required);
        assert_eq!(report.apply_hint.as_deref(), Some("sudo apt upgrade"));
        assert_eq!(report.notes.len(), 2, "{:?}", report.notes);
        assert!(report.notes[0].contains("never been fetched"));
        assert!(report.notes[1].contains("1 package kept back"));

        fs::create_dir(&apt.lists_dir).unwrap();
        fs::write(apt.lists_dir.join("x_InRelease"), "").unwrap();
        fs::write(&apt.reboot_marker, "*** System restart required ***\n").unwrap();
        let report = apt.report(DEBIAN, now);
        assert!(report.reboot_required);
        assert_eq!(report.notes.len(), 1, "{:?}", report.notes);

        let later = apt.report(
            DEBIAN,
            SystemTime::now() + Duration::from_secs(8 * 86_400 + 60),
        );
        assert!(later.notes[0].starts_with("package lists are 8 days old"));
        fs::remove_dir_all(dir).unwrap();
    }
}
