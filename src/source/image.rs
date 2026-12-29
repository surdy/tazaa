//! The system image on image-based systems (Fedora Atomic and derivatives).
//!
//! rpm-ostree downloads a new image in the background and stages it; it takes
//! effect at the next boot. So the pending update here is "a staged image is
//! waiting for a reboot". Everything comes from `rpm-ostree status --json`,
//! which works without root and without the network: the deployments say
//! what is booted and what is staged, and the cached update (rpm-ostree's
//! record of its last update check) carries the staged image's security
//! advisories and package diff. `bootc status` would need root, so it is not
//! used.

use anyhow::{Context, Result};
use serde::Deserialize;

use super::{Source, find_program, is_image_based, run};
use crate::report::{Item, Report, Severity};

/// No user options; the one field is a test seam and never read from config.
#[derive(Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Image {
    /// Whether this machine boots from an image. Swappable so tests can
    /// pretend to be on a non-image system.
    #[serde(skip)]
    pub image_based: fn() -> bool,
}

impl Default for Image {
    fn default() -> Self {
        Self {
            image_based: is_image_based,
        }
    }
}

impl Source for Image {
    fn id(&self) -> &'static str {
        "image"
    }

    fn detect(&self) -> bool {
        (self.image_based)() && find_program("rpm-ostree").is_some()
    }

    fn check(&self) -> Result<Report> {
        parse(&run("rpm-ostree", &["status", "--json"])?)
    }
}

#[derive(Deserialize)]
struct Status {
    #[serde(default)]
    deployments: Vec<Deployment>,
    #[serde(rename = "cached-update")]
    cached_update: Option<CachedUpdate>,
}

#[derive(Deserialize)]
struct Deployment {
    #[serde(default)]
    id: String,
    #[serde(default)]
    booted: bool,
    #[serde(default)]
    staged: bool,
    version: Option<String>,
    checksum: Option<String>,
    /// The base image's commit; differs from `checksum` only when packages
    /// are layered on top, and absent on a pure image.
    #[serde(rename = "base-checksum")]
    base_checksum: Option<String>,
    #[serde(rename = "container-image-reference")]
    image_reference: Option<String>,
    origin: Option<String>,
}

#[derive(Deserialize)]
struct CachedUpdate {
    deployment: Option<String>,
    checksum: Option<String>,
    /// `[id, kind, severity, packages, references]` tuples.
    #[serde(default)]
    advisories: Vec<(String, u32, u32, serde_json::Value, serde_json::Value)>,
    #[serde(rename = "rpm-diff")]
    rpm_diff: Option<RpmDiff>,
}

/// Only the counts matter; the entries are left unparsed.
#[derive(Deserialize)]
struct RpmDiff {
    #[serde(default)]
    upgraded: Vec<serde_json::Value>,
    #[serde(default)]
    downgraded: Vec<serde_json::Value>,
    #[serde(default)]
    removed: Vec<serde_json::Value>,
    #[serde(default)]
    added: Vec<serde_json::Value>,
}

/// libdnf's advisory kind for security fixes; rpm-ostree reports only these
/// today, but the field says so explicitly.
const KIND_SECURITY: u32 = 1;

/// libdnf's advisory severities, in order: none, low, moderate, important,
/// critical.
const SEVERITIES: [&str; 5] = ["unspecified", "low", "moderate", "important", "critical"];
const IMPORTANT: u32 = 3;

fn parse(json: &str) -> Result<Report> {
    let status: Status =
        serde_json::from_str(json).context("parsing `rpm-ostree status --json`")?;
    let mut report = Report {
        apply_hint: Some("systemctl reboot".into()),
        ..Report::default()
    };
    let Some(staged) = status.deployments.iter().find(|d| d.staged) else {
        return Ok(report);
    };
    let booted = status.deployments.iter().find(|d| d.booted);

    // The cached update may describe a newer image that has not been
    // downloaded yet; its advisories belong to the staged image only if it
    // points at it. The deployment id is authoritative when present: two
    // staged deployments can share a base image yet differ in layering.
    let update = status
        .cached_update
        .as_ref()
        .filter(|u| match &u.deployment {
            Some(id) => *id == staged.id,
            None => {
                let base = staged.base_checksum.as_ref().or(staged.checksum.as_ref());
                u.checksum.is_some() && u.checksum.as_ref() == base
            }
        });

    let mut counts = [0usize; SEVERITIES.len()];
    let mut critical = false;
    for (_, kind, severity, _, _) in update.iter().flat_map(|u| &u.advisories) {
        if *kind != KIND_SECURITY {
            continue;
        }
        counts[(*severity as usize).min(SEVERITIES.len() - 1)] += 1;
        critical |= *severity >= IMPORTANT;
    }
    let advisories: Vec<String> = counts
        .iter()
        .zip(SEVERITIES)
        .filter(|(n, _)| **n > 0)
        .map(|(n, name)| format!("{n} {name}"))
        .collect();

    report.items.push(Item {
        name: image_name(staged),
        current: booted.map(version_of),
        available: Some(version_of(staged)),
        severity: if critical {
            Severity::Critical
        } else {
            Severity::Normal
        },
        detail: (!advisories.is_empty())
            .then(|| format!("security advisories: {}", advisories.join(", "))),
    });
    report.reboot_required = true;
    if let Some(diff) = update.and_then(|u| u.rpm_diff.as_ref()) {
        let parts: Vec<String> = [
            (diff.upgraded.len(), "upgraded"),
            (diff.downgraded.len(), "downgraded"),
            (diff.removed.len(), "removed"),
            (diff.added.len(), "added"),
        ]
        .into_iter()
        .filter(|(n, _)| *n > 0)
        .map(|(n, what)| format!("{n} {what}"))
        .collect();
        if !parts.is_empty() {
            report.notes.push(format!("packages: {}", parts.join(", ")));
        }
    }
    Ok(report)
}

/// The image reference without its transport prefix, e.g.
/// `ghcr.io/ublue-os/aurora:stable`; for classic ostree, the origin ref.
fn image_name(deployment: &Deployment) -> String {
    match (&deployment.image_reference, &deployment.origin) {
        (Some(image), _) => image
            .rsplit_once("://")
            .map_or(image.as_str(), |(_, name)| name)
            .to_string(),
        (None, Some(origin)) => origin.clone(),
        (None, None) => "system image".to_string(),
    }
}

/// The image's version label, or a short commit id when it has none.
fn version_of(deployment: &Deployment) -> String {
    deployment
        .version
        .clone()
        .or_else(|| {
            let checksum = deployment
                .base_checksum
                .as_ref()
                .or(deployment.checksum.as_ref())?;
            Some(checksum.chars().take(12).collect())
        })
        .unwrap_or_else(|| "unknown".to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    const STAGED: &str = include_str!("../../tests/fixtures/rpm-ostree-status-staged.json");
    const CRITICAL: &str =
        include_str!("../../tests/fixtures/rpm-ostree-status-staged-critical.json");
    const CLEAN: &str = include_str!("../../tests/fixtures/rpm-ostree-status-clean.json");
    const BOOTC: &str = include_str!("../../tests/fixtures/rpm-ostree-status-bootc.json");

    #[test]
    fn staged_image_needs_a_reboot() {
        let report = parse(STAGED).unwrap();
        assert!(report.reboot_required);
        assert_eq!(report.apply_hint.as_deref(), Some("systemctl reboot"));
        assert_eq!(report.items.len(), 1);
        let item = &report.items[0];
        assert_eq!(item.name, "ghcr.io/ublue-os/aurora-dx-nvidia-open:stable");
        assert_eq!(item.current.as_deref(), Some("45.20261222.1"));
        assert_eq!(item.available.as_deref(), Some("45.20261229.1"));
        assert_eq!(
            item.detail.as_deref(),
            Some("security advisories: 2 low, 2 moderate")
        );
        assert_eq!(item.severity, Severity::Normal);
        assert_eq!(report.notes, vec!["packages: 155 upgraded, 1 removed"]);
    }

    #[test]
    fn important_or_critical_advisory_is_critical() {
        let report = parse(CRITICAL).unwrap();
        let item = &report.items[0];
        assert_eq!(item.severity, Severity::Critical);
        assert_eq!(
            item.detail.as_deref(),
            Some("security advisories: 2 low, 2 moderate, 1 important, 1 critical")
        );
    }

    #[test]
    fn no_staged_deployment_means_nothing_pending() {
        let report = parse(CLEAN).unwrap();
        assert!(report.items.is_empty());
        assert!(!report.reboot_required);
        assert!(report.notes.is_empty());
    }

    #[test]
    fn pure_image_without_layering_or_cached_update() {
        let report = parse(BOOTC).unwrap();
        assert!(report.reboot_required);
        let item = &report.items[0];
        assert_eq!(item.available.as_deref(), Some("45.20261229.1"));
        assert_eq!(item.current.as_deref(), Some("45.20261222.1"));
        assert_eq!(item.detail, None);
        assert!(report.notes.is_empty());
    }

    #[test]
    fn advisories_for_an_undownloaded_update_are_not_attributed() {
        let mut json: serde_json::Value = serde_json::from_str(STAGED).unwrap();
        json["cached-update"]["deployment"] = "default-0000.0".into();
        json["cached-update"]["checksum"] = "0000".into();
        let report = parse(&json.to_string()).unwrap();
        assert!(report.reboot_required);
        assert_eq!(report.items[0].detail, None);
        assert_eq!(report.items[0].severity, Severity::Normal);
    }

    #[test]
    fn cached_update_for_another_deployment_of_the_same_base_is_ignored() {
        // Same base image (checksum still matches), but restaged with
        // different layering, so the cached update names another deployment.
        let mut json: serde_json::Value = serde_json::from_str(STAGED).unwrap();
        json["cached-update"]["deployment"] = "default-0000.0".into();
        assert_eq!(parse(&json.to_string()).unwrap().items[0].detail, None);
    }

    #[test]
    fn cached_update_without_deployment_matches_by_base_checksum() {
        let mut json: serde_json::Value = serde_json::from_str(STAGED).unwrap();
        json["cached-update"]
            .as_object_mut()
            .unwrap()
            .remove("deployment");
        let report = parse(&json.to_string()).unwrap();
        assert_eq!(
            report.items[0].detail.as_deref(),
            Some("security advisories: 2 low, 2 moderate")
        );
    }

    #[test]
    fn registered_as_a_source() {
        assert!(
            super::super::all(&crate::config::Config::default())
                .unwrap()
                .iter()
                .any(|s| s.id() == "image")
        );
    }

    #[test]
    fn missing_version_falls_back_to_commit() {
        let json = r#"{"deployments": [
            {"id": "a", "staged": true, "checksum": "0123456789abcdef0123", "origin": "fedora:fedora/x86_64/silverblue"},
            {"id": "b", "booted": true, "checksum": "fedcba9876543210", "version": "41.1"}
        ]}"#;
        let item = &parse(json).unwrap().items[0];
        assert_eq!(item.name, "fedora:fedora/x86_64/silverblue");
        assert_eq!(item.available.as_deref(), Some("0123456789ab"));
        assert_eq!(item.current.as_deref(), Some("41.1"));
    }

    #[test]
    fn not_applicable_on_a_non_image_system() {
        let source = Image {
            image_based: || false,
        };
        assert!(!source.detect());
    }

    #[test]
    fn garbage_is_an_error() {
        assert!(parse("not json").is_err());
    }
}
