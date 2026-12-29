//! Firmware updates known to the fwupd daemon. Asking it needs no root:
//! `fwupdmgr` reads from the daemon over D-Bus, and the metadata it compares
//! against is refreshed by the distro's own timer, never by us.

use anyhow::{Context, Result, bail};
use serde_json::Value;

use super::{Source, find_program, run_allowing};
use crate::report::{Item, Report, Severity};

pub struct Fwupd;

/// `--json` turns off every interactive prompt (metadata age, unreported
/// history, reboot); the `--no-*` flags say the same thing explicitly for
/// versions where `--json` alone did not.
const ARGS: [&str; 4] = [
    "get-updates",
    "--json",
    "--no-unreported-check",
    "--no-metadata-check",
];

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

    fn check(&self) -> Result<Report> {
        // Accept every ordinary exit code so a failure's JSON `Error` (which
        // goes to stdout, not stderr) can be reported.
        let finished = run_allowing("fwupdmgr", &ARGS, &[1, 2, 3, 101])?;
        interpret(finished.code, &finished.stdout, &finished.stderr)
    }
}

/// Turn one `fwupdmgr get-updates --json` run into a report.
fn interpret(code: i32, stdout: &str, stderr: &str) -> Result<Report> {
    let (items, reboot_required) = match code {
        0 => parse(stdout)?,
        EXIT_NOTHING_TO_DO => (Vec::new(), false),
        _ => bail!(
            "`fwupdmgr {}` failed (exit status: {code}): {}",
            ARGS.join(" "),
            error_message(stdout, stderr)
        ),
    };
    Ok(Report {
        items,
        reboot_required,
        apply_hint: Some("fwupdmgr update".into()),
        notes: Vec::new(),
    })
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

/// Parse `get-updates --json`: one item per device that has releases, plus
/// whether any of them (or an earlier update) needs a reboot.
///
/// fwupd lists every supported device, with a `Releases` array only when
/// there is something newer, and sorts releases newest first.
fn parse(stdout: &str) -> Result<(Vec<Item>, bool)> {
    let json: Value = serde_json::from_str(stdout).context("parsing fwupdmgr JSON output")?;
    if let Some(message) = json.pointer("/Error/Message").and_then(Value::as_str) {
        bail!("fwupdmgr: {message}");
    }
    let devices = match json.get("Devices") {
        Some(Value::Array(devices)) => devices.as_slice(),
        None => &[],
        Some(_) => bail!("fwupdmgr JSON output: `Devices` is not a list"),
    };

    let mut items = Vec::new();
    let mut reboot = false;
    for device in devices {
        if update_state_needs_reboot(device) {
            reboot = true;
        }
        let releases = match device.get("Releases") {
            Some(Value::Array(releases)) if !releases.is_empty() => releases,
            _ => continue,
        };
        if has_flag(device, "needs-reboot") || has_flag(device, "needs-shutdown") {
            reboot = true;
        }
        // A critical fix in a skipped intermediate release still arrives
        // with the newest one, so any release's urgency counts.
        let critical = releases.iter().any(|release| {
            matches!(
                text(release, "Urgency")
                    .map(str::to_ascii_lowercase)
                    .as_deref(),
                Some("high" | "critical")
            )
        });
        let newest = &releases[0];
        items.push(Item {
            name: text(device, "Name")
                .or_else(|| text(device, "Summary"))
                .or_else(|| text(device, "DeviceId"))
                .unwrap_or("unknown device")
                .to_string(),
            current: text(device, "Version").map(str::to_string),
            available: text(newest, "Version").map(str::to_string),
            severity: if critical {
                Severity::Critical
            } else {
                Severity::Normal
            },
            detail: text(newest, "Urgency")
                .filter(|urgency| *urgency != "unknown")
                .map(|urgency| format!("{urgency} urgency")),
        });
    }
    Ok((items, reboot))
}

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

    #[test]
    fn captured_output_lists_each_device_with_newest_release() {
        let report = interpret(0, REAL, "").unwrap();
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
        assert_eq!(report.items[0].detail.as_deref(), Some("low urgency"));
        // UEFI capsule and Secure Boot database updates apply at boot.
        assert!(report.reboot_required);
        assert_eq!(report.apply_hint.as_deref(), Some("fwupdmgr update"));
    }

    #[test]
    fn critical_urgency_and_devices_without_releases() {
        let report = interpret(0, TWO, "").unwrap();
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
    fn device_needing_reboot_sets_the_flag() {
        let report = interpret(0, REBOOT, "").unwrap();
        assert_eq!(report.items.len(), 1);
        assert_eq!(report.items[0].severity, Severity::Normal);
        assert!(report.reboot_required);
    }

    #[test]
    fn needs_reboot_flag_on_device_without_update_is_ignored() {
        let json = r#"{"Devices": [{"Name": "TPM", "Flags": ["updatable", "needs-reboot"]}]}"#;
        let report = interpret(0, json, "").unwrap();
        assert!(report.items.is_empty());
        assert!(!report.reboot_required);
    }

    #[test]
    fn deployed_update_waiting_for_reboot_sets_the_flag() {
        for state in ["4", r#""needs-reboot""#] {
            let json = format!(r#"{{"Devices": [{{"Name": "TPM", "UpdateState": {state}}}]}}"#);
            let report = interpret(0, &json, "").unwrap();
            assert!(report.items.is_empty());
            assert!(report.reboot_required, "{state}");
        }
    }

    #[test]
    fn nothing_pending_cases() {
        for (code, stdout) in [
            (0, EMPTY),
            (0, r#"{"Devices": []}"#),
            (2, NO_UPDATES),
            (2, ""),
        ] {
            let report = interpret(code, stdout, "No updates available").unwrap();
            assert!(report.items.is_empty(), "{code} {stdout}");
            assert!(!report.reboot_required);
        }
    }

    #[test]
    fn failure_reports_json_error_message() {
        let stdout = r#"{"Error": {"Domain": "FwupdError", "Code": 0, "Message": "Failed to connect to daemon"}}"#;
        let err = interpret(1, stdout, "").unwrap_err().to_string();
        assert!(err.contains("Failed to connect to daemon"), "{err}");
        assert!(err.contains("exit status: 1"), "{err}");

        let err = interpret(1, "", "Permission denied\n")
            .unwrap_err()
            .to_string();
        assert!(err.contains("Permission denied"), "{err}");
    }

    #[test]
    fn malformed_output_is_an_error() {
        assert!(interpret(0, "Idle…", "").is_err());
        assert!(interpret(0, r#"{"Devices": 3}"#, "").is_err());
    }
}
