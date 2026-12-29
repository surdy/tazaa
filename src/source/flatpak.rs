//! Flatpak apps and runtimes, for both the per-user and system installations.

use std::collections::HashMap;

use anyhow::Result;
use serde::Deserialize;

use super::{Source, find_program, run};
use crate::report::{Item, Report, Severity};

/// No options of its own; braced so it can be read from `[sources.flatpak]`.
#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Flatpak {}

const INSTALLATIONS: [(&str, &str); 2] = [("--user", "user"), ("--system", "system")];

impl Source for Flatpak {
    fn id(&self) -> &'static str {
        "flatpak"
    }

    fn detect(&self) -> bool {
        find_program("flatpak").is_some()
    }

    fn check(&self) -> Result<Report> {
        let mut items = Vec::new();
        for (flag, label) in INSTALLATIONS {
            let updates = run(
                "flatpak",
                &[
                    "remote-ls",
                    flag,
                    "--updates",
                    "--columns=application,version,branch",
                ],
            )?;
            let installed = run(
                "flatpak",
                &["list", flag, "--columns=application,version,branch"],
            )?;
            items.extend(pending(&updates, &installed, label));
        }
        Ok(Report {
            items,
            reboot_required: false,
            apply_hint: Some("flatpak update".into()),
            notes: Vec::new(),
        })
    }
}

/// A row of `--columns=application,version,branch`: tab-separated, version
/// possibly empty (runtimes rarely carry one).
fn parse_rows(output: &str) -> Vec<(&str, Option<&str>, &str)> {
    output
        .lines()
        .filter_map(|line| {
            let mut cols = line.split('\t').map(str::trim);
            let app = cols.next().filter(|a| !a.is_empty())?;
            let version = cols.next().filter(|v| !v.is_empty());
            let branch = cols.next().unwrap_or("");
            Some((app, version, branch))
        })
        .collect()
}

/// Join the update listing with the installed listing for one installation.
fn pending(updates: &str, installed: &str, installation: &str) -> Vec<Item> {
    let current: HashMap<(&str, &str), Option<&str>> = parse_rows(installed)
        .into_iter()
        .map(|(app, version, branch)| ((app, branch), version))
        .collect();
    parse_rows(updates)
        .into_iter()
        .map(|(app, version, branch)| Item {
            name: app.to_string(),
            current: current
                .get(&(app, branch))
                .copied()
                .flatten()
                .map(str::to_string),
            available: version.map(str::to_string),
            severity: Severity::Normal,
            detail: Some(if branch.is_empty() {
                installation.to_string()
            } else {
                format!("{installation}, {branch}")
            }),
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    const UPDATES: &str = include_str!("../../tests/fixtures/flatpak-remote-ls-updates.txt");
    const INSTALLED: &str = include_str!("../../tests/fixtures/flatpak-list.txt");

    #[test]
    fn joins_updates_with_installed_versions() {
        let items = pending(UPDATES, INSTALLED, "system");
        assert_eq!(items.len(), 3);

        assert_eq!(items[0].name, "com.github.tchx84.Flatseal");
        assert_eq!(items[0].current.as_deref(), Some("2.4.1"));
        assert_eq!(items[0].available.as_deref(), Some("2.5.0"));
        assert_eq!(items[0].detail.as_deref(), Some("system, stable"));
    }

    #[test]
    fn runtime_without_version_and_matching_branch() {
        let items = pending(UPDATES, INSTALLED, "system");
        // Two branches of the same runtime are installed; only 25.08 has an update.
        let runtime = &items[2];
        assert_eq!(runtime.name, "org.freedesktop.Platform");
        assert_eq!(runtime.detail.as_deref(), Some("system, 25.08"));
        assert_eq!(runtime.current.as_deref(), Some("freedesktop-sdk-25.08.4"));
        assert_eq!(
            runtime.available.as_deref(),
            Some("freedesktop-sdk-25.08.6")
        );

        let no_version = &items[1];
        assert_eq!(no_version.name, "org.kde.Platform");
        assert_eq!(no_version.current, None);
        assert_eq!(no_version.available, None);
    }

    #[test]
    fn empty_listing_means_nothing_pending() {
        assert!(pending("", INSTALLED, "user").is_empty());
        assert!(pending("\n", "", "user").is_empty());
    }
}
