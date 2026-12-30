//! Homebrew formulae and casks.
//!
//! Homebrew 7.0.10 and later can say which installed formulae have open
//! vulnerabilities in OSV.dev (`brew vulns`, also behind
//! `brew outdated --vulnerable`). Outdated formulae it reports are marked
//! critical. `brew outdated --vulnerable` itself is not used: it refuses to
//! answer at all when any outdated formula cannot be scanned (formulae
//! without a supported source URL, such as `ncurses` or `sqlite`, are common),
//! whereas `brew vulns --json` reports what it could scan and lists the rest.
//! Older brews have no `vulns` command, or print a JSON shape that does not
//! list `outdated_without_sbom`; either way the check silently reports what
//! it did before.

use std::time::Duration;

use anyhow::{Context, Result};
use serde::Deserialize;

use super::{Source, find_program, process, run_allowing_with_env, run_with_env};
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
    /// Ask `brew vulns` which outdated formulae have open vulnerabilities
    /// and mark those critical. Off unless asked for: brew sends the names
    /// and versions of the outdated formulae to OSV.dev to answer. It is
    /// only run when a formula is outdated, and took about 2 s for a handful
    /// of formulae.
    pub check_vulnerabilities: bool,
}

impl Default for Brew {
    fn default() -> Self {
        Self {
            update_first: true,
            check_vulnerabilities: false,
        }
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
        self.check_with(|args| match args[0] {
            // `brew vulns` exits 1 whenever it finds something; its JSON is
            // on stdout either way. A slow scan is stopped a little before
            // the source's timeout so the updates found are still reported.
            "vulns" => process::optional(Duration::from_secs(1), || {
                run_allowing_with_env("brew", args, &QUIET, &[1]).map(|f| f.stdout)
            }),
            _ => run_with_env("brew", args, &QUIET),
        })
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
        let mut items = parse(&json)?;
        if self.check_vulnerabilities {
            mark_vulnerable(&mut items, &mut brew);
        }
        Ok(Report {
            items,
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

/// Mark the outdated formulae `brew vulns` reports as vulnerable. Any
/// failure (a brew without `vulns`, no network, a formula it cannot
/// resolve) leaves the items as they were: the signal is a bonus, and the
/// list of updates is still right without it.
fn mark_vulnerable(items: &mut [Item], brew: &mut impl FnMut(&[&str]) -> Result<String>) {
    let formulae: Vec<&str> = items
        .iter()
        .filter(|i| i.detail.as_deref().is_some_and(is_formula))
        .map(|i| i.name.as_str())
        .collect();
    if formulae.is_empty() {
        return;
    }
    let args: Vec<&str> = ["vulns", "--json"].into_iter().chain(formulae).collect();
    let Some(found) = brew(&args).ok().and_then(|json| vulnerable(&json)) else {
        return;
    };
    for item in items {
        let Some(why) = found.get(&item.name) else {
            continue;
        };
        if !item.detail.as_deref().is_some_and(is_formula) {
            continue;
        }
        item.severity = Severity::Critical;
        let detail = item.detail.take().unwrap_or_default();
        item.detail = Some(format!("{detail}, {why}"));
    }
}

fn is_formula(detail: &str) -> bool {
    detail == "formula" || detail.starts_with("formula,")
}

/// `brew vulns --json` from Homebrew 7.0.10 on.
#[derive(Deserialize)]
struct Vulns {
    findings: Vec<Finding>,
    /// Outdated formulae installed without an SBOM. Brew can only scan the
    /// version the current formula would install for these, so a finding
    /// says nothing about what is installed. Required: brews before 7.0.10
    /// do not list them, and their findings cannot be told apart.
    outdated_without_sbom: Vec<String>,
}

#[derive(Deserialize)]
struct Finding {
    formula: String,
    /// Open vulnerabilities; ones a formula patch resolves are listed
    /// separately (`patched`) and ignored here, as brew does.
    #[serde(default)]
    vulnerabilities: Vec<Vulnerability>,
}

#[derive(Deserialize)]
struct Vulnerability {
    id: String,
    severity: Option<String>,
}

/// Formula name -> why it is critical, e.g. "vulnerable: CVE-2026-1 (high),
/// +2 more", naming the most severe vulnerability. `None` when the output is
/// not the shape this expects.
fn vulnerable(json: &str) -> Option<std::collections::HashMap<String, String>> {
    let vulns: Vulns = serde_json::from_str(json).ok()?;
    Some(
        vulns
            .findings
            .into_iter()
            .filter(|f| !vulns.outdated_without_sbom.contains(&f.formula))
            .filter_map(|f| {
                let worst = f
                    .vulnerabilities
                    .iter()
                    .enumerate()
                    // Earliest of the most severe, so ties keep brew's order.
                    .max_by_key(|(i, v)| (rank(v.severity.as_deref()), std::cmp::Reverse(*i)))?
                    .1;
                let mut why = format!("vulnerable: {}", worst.id);
                if let Some(severity) = worst.severity.as_deref().filter(|s| rank(Some(s)) > 0) {
                    why.push_str(&format!(" ({})", severity.to_ascii_lowercase()));
                }
                if f.vulnerabilities.len() > 1 {
                    why.push_str(&format!(", +{} more", f.vulnerabilities.len() - 1));
                }
                Some((f.formula, why))
            })
            .collect(),
    )
}

/// Brew's severities, worst highest; "UNKNOWN" and anything new rank 0.
fn rank(severity: Option<&str>) -> u8 {
    match severity.map(str::to_ascii_uppercase).as_deref() {
        Some("CRITICAL") => 4,
        Some("HIGH") => 3,
        Some("MEDIUM") => 2,
        Some("LOW") => 1,
        _ => 0,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const OUTDATED: &str = include_str!("../../tests/fixtures/brew-outdated.json");
    const EMPTY: &str = include_str!("../../tests/fixtures/brew-outdated-empty.json");

    /// A brew source with the vulnerability check switched on.
    fn checking() -> Brew {
        Brew {
            check_vulnerabilities: true,
            ..Brew::default()
        }
    }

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
            ..Brew::default()
        };
        let (seen, _) = commands(&brew, Ok(String::new()));
        assert_eq!(seen[0], "outdated --json=v2");
    }

    const VULNERABLE: &str = include_str!("../../tests/fixtures/brew-outdated-vulnerable.json");
    const VULNS: &str = include_str!("../../tests/fixtures/brew-vulns.json");

    /// A check where `outdated` answers `outdated` and `vulns` answers
    /// `vulns`, returning the commands issued and the items found.
    fn vulns_check(brew: &Brew, outdated: &str, vulns: Result<String>) -> (Vec<String>, Vec<Item>) {
        let mut seen = Vec::new();
        let mut vulns = Some(vulns);
        let report = brew
            .check_with(|args| {
                seen.push(args.join(" "));
                match args[0] {
                    "outdated" => Ok(outdated.to_string()),
                    "vulns" => vulns.take().unwrap(),
                    _ => Ok(String::new()),
                }
            })
            .unwrap();
        (seen, report.items)
    }

    fn critical(items: &[Item]) -> Vec<(&str, &str)> {
        items
            .iter()
            .filter(|i| i.severity == Severity::Critical)
            .map(|i| (i.name.as_str(), i.detail.as_deref().unwrap_or("")))
            .collect()
    }

    #[test]
    fn vulnerable_formulae_are_critical_with_the_worst_advisory() {
        let (seen, items) = vulns_check(&checking(), VULNERABLE, Ok(VULNS.into()));
        assert_eq!(
            seen.last().unwrap(),
            "vulns --json expat libssh2 ncurses openssl@4 sqlite"
        );
        assert_eq!(
            critical(&items),
            [
                (
                    "expat",
                    "formula, vulnerable: CVE-2026-137992 (high), +5 more"
                ),
                ("libssh2", "formula, vulnerable: OSV-2025-433"),
                (
                    "openssl@4",
                    "formula, pinned at 4.1.1, vulnerable: CVE-2026-121481 (medium), +1 more"
                ),
            ]
        );
        // Unscannable formulae (brew's `skipped_formulae`) and casks stay normal.
        assert_eq!(items.len(), 6);
    }

    #[test]
    fn findings_for_formulae_without_an_sbom_are_ignored() {
        let json = r#"{"findings": [
            {"formula": "expat", "vulnerabilities": [{"id": "CVE-1", "severity": "HIGH"}]},
            {"formula": "sqlite", "vulnerabilities": [{"id": "CVE-2", "severity": "LOW"}]}],
            "outdated_without_sbom": ["expat"]}"#;
        let (_, items) = vulns_check(&checking(), VULNERABLE, Ok(json.into()));
        assert_eq!(
            critical(&items),
            [("sqlite", "formula, vulnerable: CVE-2 (low)")]
        );
    }

    #[test]
    fn a_finding_with_only_patched_vulnerabilities_is_not_critical() {
        let json = r#"{"findings": [{"formula": "expat", "vulnerabilities": [],
            "patched": [{"id": "CVE-1", "severity": "HIGH"}]}], "outdated_without_sbom": []}"#;
        let (_, items) = vulns_check(&checking(), VULNERABLE, Ok(json.into()));
        assert!(critical(&items).is_empty());
    }

    #[test]
    fn a_cask_sharing_a_vulnerable_formulas_name_stays_normal() {
        let outdated = r#"{"formulae": [{"name": "sqlite"}], "casks": [{"name": "expat"}]}"#;
        let (seen, items) = vulns_check(&checking(), outdated, Ok(VULNS.into()));
        assert_eq!(seen.last().unwrap(), "vulns --json sqlite");
        assert!(critical(&items).is_empty());
    }

    #[test]
    fn nothing_outdated_skips_brew_vulns() {
        let outdated = r#"{"formulae": [], "casks": [{"name": "font-fira-code"}]}"#;
        let (seen, _) = vulns_check(&checking(), outdated, Ok(VULNS.into()));
        assert_eq!(seen, ["update --quiet", "outdated --json=v2"]);
    }

    #[test]
    fn older_or_failing_brew_behaves_as_before() {
        let before = parse(VULNERABLE).unwrap();
        // No `vulns` command (before 6.0.11), the bare array of 6.0.11 to
        // 6.0.18, the object without `outdated_without_sbom` up to 7.0.9,
        // and a failed run (offline: empty stdout).
        let answers = [
            Err(anyhow::anyhow!("Unknown command: brew vulns")),
            Ok(r#"[{"formula": "expat", "vulnerabilities": [{"id": "CVE-1"}]}]"#.into()),
            Ok(
                r#"{"findings": [{"formula": "expat", "vulnerabilities": [{"id": "CVE-1"}]}]}"#
                    .into(),
            ),
            Ok(String::new()),
        ];
        for answer in answers {
            let (_, items) = vulns_check(&checking(), VULNERABLE, answer);
            assert_eq!(items, before);
        }
    }

    #[test]
    fn brew_vulns_is_not_run_unless_asked_for() {
        let (seen, items) = vulns_check(&Brew::default(), VULNERABLE, Ok(VULNS.into()));
        assert_eq!(seen, ["update --quiet", "outdated --json=v2"]);
        assert!(critical(&items).is_empty());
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
