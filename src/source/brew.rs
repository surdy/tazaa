//! Homebrew formulae and casks.

use anyhow::{Context, Result};
use serde::Deserialize;

use super::{Source, find_program, run_with_env};
use crate::report::{Item, Report, Severity};

/// Options come from `[sources.brew]` in the config file.
#[derive(Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Brew {
    /// Run `brew update` before `brew outdated`. Brew only learns about new
    /// versions when its own metadata is refreshed, so without this the
    /// answer is only as fresh as the last update the user (or something
    /// else) ran.
    pub update_first: bool,
}

impl Default for Brew {
    fn default() -> Self {
        Self { update_first: true }
    }
}

/// Keep brew quiet, colourless and from updating on its own: `update` is
/// run explicitly (or deliberately not at all) and `outdated` must not
/// trigger a second one behind our back.
const QUIET: [(&str, &str); 5] = [
    ("HOMEBREW_NO_AUTO_UPDATE", "1"),
    ("HOMEBREW_NO_ENV_HINTS", "1"),
    ("HOMEBREW_NO_COLOR", "1"),
    ("HOMEBREW_NO_EMOJI", "1"),
    ("NONINTERACTIVE", "1"),
];

impl Source for Brew {
    fn id(&self) -> &'static str {
        "brew"
    }

    fn detect(&self) -> bool {
        find_program("brew").is_some()
    }

    fn check(&self) -> Result<Report> {
        self.check_with(|args| run_with_env("brew", args, &QUIET))
    }
}

impl Brew {
    /// The check, with the way brew is run passed in so tests can see which
    /// commands it issues.
    fn check_with(&self, mut brew: impl FnMut(&[&str]) -> Result<String>) -> Result<Report> {
        let mut notes = Vec::new();
        if self.update_first {
            // A failed metadata refresh (offline, GitHub hiccup) still leaves
            // a useful, if possibly stale, answer: say so rather than fail.
            if let Err(err) = brew(&["update", "--quiet"]) {
                notes.push(format!("{err:#}; versions may be out of date"));
            }
        }
        let json = brew(&["outdated", "--json=v2"])?;
        Ok(Report {
            items: parse(&json)?,
            reboot_required: false,
            apply_hint: Some("brew upgrade".into()),
            notes,
        })
    }
}

/// `brew outdated --json=v2`. Formulae and casks share one entry shape.
#[derive(Deserialize)]
struct Outdated {
    #[serde(default)]
    formulae: Vec<Entry>,
    #[serde(default)]
    casks: Vec<Entry>,
}

#[derive(Deserialize)]
struct Entry {
    name: String,
    /// Every outdated installed version; a formula can have several kegs.
    #[serde(default)]
    installed_versions: Vec<String>,
    current_version: Option<String>,
    #[serde(default)]
    pinned: bool,
    pinned_version: Option<String>,
}

fn parse(json: &str) -> Result<Vec<Item>> {
    let outdated: Outdated =
        serde_json::from_str(json).context("parsing `brew outdated --json=v2`")?;
    let kinds = [("formula", outdated.formulae), ("cask", outdated.casks)];
    Ok(kinds
        .into_iter()
        .flat_map(|(kind, entries)| entries.into_iter().map(move |e| item(kind, e)))
        .collect())
}

fn item(kind: &str, entry: Entry) -> Item {
    let current = Some(entry.installed_versions.join(", ")).filter(|v| !v.is_empty());
    // `brew upgrade` skips pinned packages, so say why one stays outdated.
    let detail = match (entry.pinned, entry.pinned_version) {
        (true, Some(version)) => format!("{kind}, pinned at {version}"),
        (true, None) => format!("{kind}, pinned"),
        (false, _) => kind.to_string(),
    };
    Item {
        name: entry.name,
        current,
        available: entry.current_version.filter(|v| !v.is_empty()),
        severity: Severity::Normal,
        detail: Some(detail),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const OUTDATED: &str = include_str!("../../tests/fixtures/brew-outdated.json");
    const EMPTY: &str = include_str!("../../tests/fixtures/brew-outdated-empty.json");

    #[test]
    fn formulae_then_casks_with_versions() {
        let items = parse(OUTDATED).unwrap();
        let names: Vec<&str> = items.iter().map(|i| i.name.as_str()).collect();
        assert_eq!(
            names,
            [
                "gh",
                "node",
                "python@3.13",
                "someone/tap/tool",
                "font-fira-code"
            ]
        );
        assert_eq!(items[0].current.as_deref(), Some("2.83.1"));
        assert_eq!(items[0].available.as_deref(), Some("2.84.0"));
        assert_eq!(items[0].detail.as_deref(), Some("formula"));
        assert_eq!(items[4].detail.as_deref(), Some("cask"));
        assert!(items.iter().all(|i| i.severity == Severity::Normal));
    }

    #[test]
    fn several_installed_kegs_are_all_shown() {
        let node = &parse(OUTDATED).unwrap()[1];
        assert_eq!(node.current.as_deref(), Some("25.1.0, 25.2.0_1"));
        assert_eq!(node.available.as_deref(), Some("25.2.1"));
    }

    #[test]
    fn pinned_formula_says_so() {
        let python = &parse(OUTDATED).unwrap()[2];
        assert_eq!(python.detail.as_deref(), Some("formula, pinned at 3.13.8"));
    }

    #[test]
    fn empty_listing_means_nothing_pending() {
        assert!(parse(EMPTY).unwrap().is_empty());
        assert!(parse("{}").unwrap().is_empty());
    }

    #[test]
    fn tolerates_missing_and_null_fields() {
        let items = parse(
            r#"{"formulae": [], "casks": [{"name": "x", "current_version": null,
                "installed_versions": [], "pinned_version": null, "extra": 1}]}"#,
        )
        .unwrap();
        assert_eq!(items[0].current, None);
        assert_eq!(items[0].available, None);
        assert_eq!(items[0].detail.as_deref(), Some("cask"));
    }

    /// Run a check against a fake brew, returning the commands it was given.
    fn commands(brew: &Brew, update: Result<String>) -> (Vec<String>, Report) {
        let mut seen = Vec::new();
        let mut update = Some(update);
        let report = brew
            .check_with(|args| {
                seen.push(args.join(" "));
                match args[0] {
                    "update" => update.take().unwrap(),
                    _ => Ok(OUTDATED.to_string()),
                }
            })
            .unwrap();
        (seen, report)
    }

    #[test]
    fn updates_metadata_first_by_default() {
        let (seen, report) = commands(&Brew::default(), Ok(String::new()));
        assert_eq!(seen, ["update --quiet", "outdated --json=v2"]);
        assert_eq!(report.items.len(), 5);
        assert_eq!(report.apply_hint.as_deref(), Some("brew upgrade"));
        assert!(report.notes.is_empty());
    }

    #[test]
    fn switch_off_skips_brew_update() {
        let brew = Brew {
            update_first: false,
        };
        let (seen, _) = commands(&brew, Ok(String::new()));
        assert_eq!(seen, ["outdated --json=v2"]);
    }

    #[test]
    fn failed_update_still_reports_with_a_note() {
        let (_, report) = commands(&Brew::default(), Err(anyhow::anyhow!("offline")));
        assert_eq!(report.items.len(), 5);
        assert_eq!(report.notes, ["offline; versions may be out of date"]);
    }

    #[test]
    fn garbage_is_an_error() {
        assert!(parse("Error: something").is_err());
    }
}
