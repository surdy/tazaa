//! Firmware updates known to the fwupd daemon. Asking it needs no root:
//! `fwupdmgr` reads from the daemon over D-Bus, and the metadata it compares
//! against is refreshed by the distro's own timer, never by us.

use anyhow::{Context, Result, bail};
use serde::Deserialize;
use serde_json::Value;

use super::{Source, find_program, run_allowing};
use crate::report::{Item, Report, Severity};

/// No options of its own; braced so it can be read from `[sources.fwupd]`.
#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Fwupd {}

/// `--json` turns off every interactive prompt (metadata age, unreported
/// history, reboot); the `--no-*` flags say the same thing explicitly for
/// versions where `--json` alone did not.
const UPDATES: [&str; 4] = [
    "get-updates",
    "--json",
    "--no-unreported-check",
    "--no-metadata-check",
];

/// `get-updates` leaves out a device whose update is already deployed and
/// waiting for a reboot, so ask for all devices to see that state.
const DEVICES: [&str; 3] = ["get-devices", "--json", "--no-unreported-check"];

/// fwupdmgr's exit code for "nothing to do", e.g. "No updatable devices" or
/// "No updates available". Recent versions print `{"Devices": []}` and exit
/// 0 instead, but older ones and some edge cases still use this.
const EXIT_NOTHING_TO_DO: i32 = 2;

/// Value of a device's `UpdateState` once an update has been deployed and is
/// waiting for a reboot (`FWUPD_UPDATE_STATE_NEEDS_REBOOT`).
const UPDATE_STATE_NEEDS_REBOOT: u64 = 4;

impl Source for Fwupd {
    fn id(&self) -> &'static str {
        "fwupd"
    }

    fn detect(&self) -> bool {
        find_program("fwupdmgr").is_some()
    }

    /// Firmware releases are rare; once a day is plenty.
    fn default_interval(&self) -> std::time::Duration {
        std::time::Duration::from_secs(24 * 60 * 60)
    }

    fn check(&self) -> Result<Report> {
        let updates = query(&UPDATES)?;
        let all = query(&DEVICES)?;
        Ok(report(&updates, &all))
    }
}

/// Run one fwupdmgr JSON query and return its device list.
fn query(args: &[&str]) -> Result<Vec<Value>> {
    // Accept fwupdmgr's ordinary failure codes too, so a failure's JSON
    // `Error` (which goes to stdout, not stderr) can be reported.
    let finished = run_allowing("fwupdmgr", args, &[1, 2, 3, 101])?;
    devices(args, finished.code, &finished.stdout, &finished.stderr)
}

/// Interpret one run of `fwupdmgr <args>`: its devices, none when it says
/// there is nothing to do, or an error explaining why it failed.
fn devices(args: &[&str], code: i32, stdout: &str, stderr: &str) -> Result<Vec<Value>> {
    match code {
        0 => parse(stdout),
        EXIT_NOTHING_TO_DO => Ok(Vec::new()),
        _ => bail!(
            "`fwupdmgr {}` failed (exit status: {code}): {}",
            args.join(" "),
            error_message(stdout, stderr)
        ),
    }
}

/// The best explanation of a failure: the JSON `Error.Message` if fwupdmgr
/// printed one, otherwise the first line of stderr or stdout.
fn error_message(stdout: &str, stderr: &str) -> String {
    if let Ok(json) = serde_json::from_str::<Value>(stdout)
        && let Some(message) = json.pointer("/Error/Message").and_then(Value::as_str)
    {
        return message.to_string();
    }
    [stderr, stdout]
        .iter()
        .flat_map(|text| text.lines())
        .map(str::trim)
        .find(|line| !line.is_empty())
        .unwrap_or("")
        .to_string()
}

/// The `Devices` array of a fwupdmgr JSON document.
fn parse(stdout: &str) -> Result<Vec<Value>> {
    let mut json: Value = serde_json::from_str(stdout).context("parsing fwupdmgr JSON output")?;
    if let Some(message) = json.pointer("/Error/Message").and_then(Value::as_str) {
        bail!("fwupdmgr: {message}");
    }
    match json.get_mut("Devices").map(Value::take) {
        Some(Value::Array(devices)) => Ok(devices),
        None => Ok(Vec::new()),
        Some(_) => bail!("fwupdmgr JSON output: `Devices` is not a list"),
    }
}

/// One item per device in `updates` that has releases. A reboot is needed
/// only when a device already has an update deployed and waiting for one;
/// an update that will need a reboot once installed just says so in its
/// detail, because nothing is waiting on the user to reboot yet.
///
/// fwupd lists every supported device, with a `Releases` array only when
/// there is something newer, and sorts releases newest first.
fn report(updates: &[Value], all: &[Value]) -> Report {
    let mut items = Vec::new();
    let reboot = updates.iter().chain(all).any(update_state_needs_reboot);
    for device in updates {
        let releases = match device.get("Releases") {
            Some(Value::Array(releases)) if !releases.is_empty() => releases,
            _ => continue,
        };
        let restarts = has_flag(device, "needs-reboot") || has_flag(device, "needs-shutdown");
        // A fix in a skipped intermediate release still arrives with the
        // newest one, so the most urgent release decides.
        let urgency = releases
            .iter()
            .filter_map(|release| text(release, "Urgency"))
            .filter_map(|urgency| {
                let rank = URGENCIES
                    .iter()
                    .position(|u| urgency.eq_ignore_ascii_case(u))?;
                Some((rank, URGENCIES[rank]))
            })
            .max();
        items.push(Item {
            name: text(device, "Name")
                .or_else(|| text(device, "Summary"))
                .or_else(|| text(device, "DeviceId"))
                .unwrap_or("unknown device")
                .to_string(),
            current: text(device, "Version").map(str::to_string),
            available: text(&releases[0], "Version").map(str::to_string),
            severity: match urgency {
                Some((_, "high" | "critical")) => Severity::Critical,
                _ => Severity::Normal,
            },
            detail: match (urgency, restarts) {
                (Some((_, urgency)), true) => Some(format!("{urgency} urgency, reboots to apply")),
                (Some((_, urgency)), false) => Some(format!("{urgency} urgency")),
                (None, true) => Some("reboots to apply".to_string()),
                (None, false) => None,
            },
        });
    }
    Report {
        items,
        reboot_required: reboot,
        apply_hint: Some("fwupdmgr update".into()),
        notes: Vec::new(),
    }
}

/// fwupd's release urgencies, least urgent first.
const URGENCIES: [&str; 4] = ["low", "medium", "high", "critical"];

/// A non-empty string field.
fn text<'a>(value: &'a Value, key: &str) -> Option<&'a str> {
    value
        .get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

fn has_flag(device: &Value, flag: &str) -> bool {
    device
        .get("Flags")
        .and_then(Value::as_array)
        .is_some_and(|flags| flags.iter().any(|f| f.as_str() == Some(flag)))
}

/// fwupd writes `UpdateState` as its enum number; accept the string form too.
fn update_state_needs_reboot(device: &Value) -> bool {
    match device.get("UpdateState") {
        Some(Value::Number(n)) => n.as_u64() == Some(UPDATE_STATE_NEEDS_REBOOT),
        Some(Value::String(s)) => s == "needs-reboot",
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const REAL: &str = include_str!("../../tests/fixtures/fwupd-get-updates.json");
    const TWO: &str = include_str!("../../tests/fixtures/fwupd-two-devices-critical.json");
    const REBOOT: &str = include_str!("../../tests/fixtures/fwupd-reboot.json");
    const EMPTY: &str = include_str!("../../tests/fixtures/fwupd-empty.json");
    const NO_UPDATES: &str = include_str!("../../tests/fixtures/fwupd-no-updates.txt");

    /// The report for a successful `get-updates` and no other devices.
    fn updates_report(stdout: &str) -> Report {
        report(&devices(&UPDATES, 0, stdout, "").unwrap(), &[])
    }

    #[test]
    fn captured_output_lists_each_device_with_newest_release() {
        let report = updates_report(REAL);
        let summary: Vec<_> = report
            .items
            .iter()
            .map(|i| {
                (
                    i.name.as_str(),
                    i.current.as_deref(),
                    i.available.as_deref(),
                    i.severity,
                )
            })
            .collect();
        assert_eq!(
            summary,
            [
                (
                    "System Firmware",
                    Some("1.33.1"),
                    Some("1.36.0"),
                    Severity::Normal
                ),
                ("UEFI CA", Some("2011"), Some("2023"), Severity::Critical),
                (
                    "UEFI dbx",
                    Some("20230501"),
                    Some("20250507"),
                    Severity::Critical
                ),
            ]
        );
        // UEFI capsule and Secure Boot database updates apply at boot, but
        // nothing is installed yet, so no reboot is pending.
        assert!(!report.reboot_required);
        assert_eq!(report.apply_hint.as_deref(), Some("fwupdmgr update"));
    }

    #[test]
    fn critical_urgency_and_devices_without_releases() {
        let report = updates_report(TWO);
        assert_eq!(report.items.len(), 2, "keyboard has no releases");
        assert_eq!(report.items[0].name, "USB Hub");
        assert_eq!(report.items[0].severity, Severity::Normal);
        assert_eq!(report.items[0].detail.as_deref(), Some("medium urgency"));
        let dock = &report.items[1];
        assert_eq!(dock.name, "Thunderbolt Dock");
        assert_eq!(dock.current.as_deref(), Some("58.00"));
        assert_eq!(dock.available.as_deref(), Some("60.00"));
        assert_eq!(dock.severity, Severity::Critical);
        assert!(!report.reboot_required);
    }

    #[test]
    fn most_urgent_release_decides_even_if_not_newest() {
        let json = r#"{"Devices": [{"Name": "Dock", "Version": "1", "Releases": [
            {"Version": "3", "Urgency": "low"},
            {"Version": "2", "Urgency": "High"},
            {"Version": "1.5"}
        ]}]}"#;
        let item = &updates_report(json).items[0];
        assert_eq!(item.available.as_deref(), Some("3"));
        assert_eq!(item.severity, Severity::Critical);
        assert_eq!(item.detail.as_deref(), Some("high urgency"));
    }

    #[test]
    fn release_without_urgency_is_normal_without_detail() {
        let json = r#"{"Devices": [{"Name": "Dock", "Releases": [{"Version": "2"}]}]}"#;
        let item = &updates_report(json).items[0];
        assert_eq!(item.severity, Severity::Normal);
        assert_eq!(item.detail, None);
    }

    #[test]
    fn update_that_reboots_to_apply_says_so_without_flagging_a_reboot() {
        let report = updates_report(REBOOT);
        assert_eq!(report.items.len(), 1);
        assert_eq!(report.items[0].severity, Severity::Normal);
        assert!(
            report.items[0]
                .detail
                .as_deref()
                .unwrap()
                .ends_with("reboots to apply")
        );
        assert!(!report.reboot_required);
    }

    #[test]
    fn needs_reboot_flag_on_device_without_update_is_ignored() {
        let json = r#"{"Devices": [{"Name": "TPM", "Flags": ["updatable", "needs-reboot"]}]}"#;
        let report = updates_report(json);
        assert!(report.items.is_empty());
        assert!(!report.reboot_required);
    }

    #[test]
    fn deployed_update_waiting_for_reboot_sets_the_flag() {
        for state in ["4", r#""needs-reboot""#] {
            let json = format!(r#"{{"Devices": [{{"Name": "TPM", "UpdateState": {state}}}]}}"#);
            let all = devices(&DEVICES, 0, &json, "").unwrap();
            let report = report(&[], &all);
            assert!(report.items.is_empty());
            assert!(report.reboot_required, "{state}");
        }
        let all = devices(&DEVICES, 0, r#"{"Devices": [{"UpdateState": 2}]}"#, "").unwrap();
        assert!(!report(&[], &all).reboot_required);
    }

    #[test]
    fn nothing_pending_cases() {
        for (code, stdout) in [
            (0, EMPTY),
            (0, r#"{"Devices": []}"#),
            (0, "{}"),
            (2, NO_UPDATES),
            (2, ""),
        ] {
            let found = devices(&UPDATES, code, stdout, "No updates available").unwrap();
            let report = report(&found, &found);
            assert!(report.items.is_empty(), "{code} {stdout}");
            assert!(!report.reboot_required);
        }
    }

    #[test]
    fn failure_reports_json_error_message() {
        let stdout = r#"{"Error": {"Domain": "FwupdError", "Code": 0, "Message": "Failed to connect to daemon"}}"#;
        let err = devices(&UPDATES, 1, stdout, "").unwrap_err().to_string();
        assert!(err.contains("Failed to connect to daemon"), "{err}");
        assert!(err.contains("exit status: 1"), "{err}");

        let err = devices(&UPDATES, 1, "", "Permission denied\n")
            .unwrap_err()
            .to_string();
        assert!(err.contains("Permission denied"), "{err}");

        let err = devices(&UPDATES, 0, stdout, "").unwrap_err().to_string();
        assert!(err.contains("Failed to connect to daemon"), "{err}");
    }

    #[test]
    fn malformed_output_is_an_error() {
        assert!(devices(&UPDATES, 0, "Idle…", "").is_err());
        assert!(devices(&UPDATES, 0, r#"{"Devices": 3}"#, "").is_err());
    }
}
