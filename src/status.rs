//! The detailed, on-demand view.

use std::fmt::Write;

use crate::report::{Item, Outcome};
use crate::rules::{Evaluated, Reason, critical_reboot, long_age};

const RED: &str = "\x1b[1;31m";
const RESET: &str = "\x1b[0m";

/// Every source in detail. A critical item is marked with `!` and says why
/// (`critical: watchlist "openssl*"`), in red when `colour` is on.
pub fn render(entries: &[Evaluated], now: u64, colour: bool) -> String {
    let paint = |text: &str| {
        if colour {
            format!("{RED}{text}{RESET}")
        } else {
            text.to_string()
        }
    };
    if entries.is_empty() {
        return "No update information yet. Run `tazaa refresh` to check.\n".to_string();
    }
    let mut out = String::new();
    for (i, evaluated) in entries.iter().enumerate() {
        let entry = &evaluated.entry;
        let source = clean(&entry.source);
        if i > 0 {
            out.push('\n');
        }
        let age = age(now.saturating_sub(entry.checked_at));
        match &entry.outcome {
            Outcome::Error { message } => {
                let _ = writeln!(out, "{source}: check failed {age}");
                let _ = writeln!(out, "  {}", clean(message));
            }
            Outcome::Ok { report } => {
                let summary = match report.items.len() {
                    0 => "up to date".to_string(),
                    1 => "1 update".to_string(),
                    n => format!("{n} updates"),
                };
                let critical = match evaluated.reasons.iter().flatten().count() {
                    0 => String::new(),
                    n => format!(", {}", paint(&format!("{n} critical"))),
                };
                let reboot = match (&evaluated.reboot, report.reboot_required) {
                    (_, false) => String::new(),
                    (None, true) => ", reboot needed".to_string(),
                    (Some(why), true) => format!(", {}", paint(&clean(&critical_reboot(why)))),
                };
                let _ = writeln!(out, "{source}: {summary}{critical}{reboot} (checked {age})");
                let width = report.items.iter().map(|i| i.name.len()).max().unwrap_or(0);
                let ages = evaluated.ages.iter().chain(std::iter::repeat(&None));
                for ((item, reason), age) in evaluated.items().zip(ages) {
                    let line = clean(&item_line(item, width));
                    let line = line.trim_end();
                    let _ = match reason {
                        // With an age rule on, say how long anything older
                        // than a day has been waiting, so the user sees
                        // what is getting close.
                        None => match age.filter(|a| a.as_secs() >= 86_400) {
                            Some(age) => writeln!(out, "  {line}  pending {}", long_age(age)),
                            None => writeln!(out, "  {line}"),
                        },
                        Some(reason) => {
                            let mut why = match reason {
                                Reason::Source => format!("marked by {source}"),
                                other => clean(&other.to_string()),
                            };
                            let old = age.filter(|a| a.as_secs() >= 86_400);
                            if let (Some(age), false) = (old, matches!(reason, Reason::Pending(_)))
                            {
                                let _ = write!(why, ", pending {}", long_age(age));
                            }
                            writeln!(
                                out,
                                "{} {line}  {}",
                                paint("!"),
                                paint(&format!("critical: {why}"))
                            )
                        }
                    };
                }
                for note in &report.notes {
                    let _ = writeln!(out, "  note: {}", clean(note));
                }
                if let (Some(hint), false) = (&report.apply_hint, report.items.is_empty()) {
                    let _ = writeln!(out, "  apply: {}", clean(hint));
                }
            }
        }
    }
    out
}

/// Text that came from another program (plugins included), with control
/// characters removed so terminal escape sequences in it never reach the
/// user's terminal. Applied to each piece rather than the finished output,
/// which carries our own colour codes.
fn clean(text: &str) -> String {
    text.chars().filter(|c| !c.is_control()).collect()
}

fn item_line(item: &Item, width: usize) -> String {
    let versions = match (&item.current, &item.available) {
        (Some(from), Some(to)) => format!("{from} -> {to}"),
        (None, Some(to)) => to.clone(),
        (Some(from), None) => format!("{from} -> newer build"),
        (None, None) => String::new(),
    };
    let detail = item
        .detail
        .as_ref()
        .map(|d| format!("({d})"))
        .unwrap_or_default();
    [format!("{:width$}", item.name), versions, detail]
        .into_iter()
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join("  ")
}

fn age(seconds: u64) -> String {
    match seconds {
        0..60 => "just now".to_string(),
        60..3600 => format!("{}m ago", seconds / 60),
        3600..86400 => format!("{}h ago", seconds / 3600),
        _ => format!("{}d ago", seconds / 86400),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::report::{CacheEntry, Report, Severity};
    use crate::rules::{Rules, evaluate};
    use crate::seen::Seen;

    /// The plain-text view with no rules but the sources' own.
    fn plain(entries: Vec<CacheEntry>, now: u64) -> String {
        render(
            &evaluate(entries, &Rules::default(), &Seen::default(), now),
            now,
            false,
        )
    }

    fn item(name: &str, current: Option<&str>, available: Option<&str>) -> Item {
        Item {
            name: name.into(),
            current: current.map(Into::into),
            available: available.map(Into::into),
            severity: Severity::Normal,
            detail: Some("system, stable".into()),
        }
    }

    fn ok(items: Vec<Item>) -> CacheEntry {
        CacheEntry {
            source: "flatpak".into(),
            checked_at: 1_000,
            duration_ms: 5,
            boot_id: None,
            outcome: Outcome::Ok {
                report: Report {
                    items,
                    reboot_required: false,
                    apply_hint: Some("flatpak update".into()),
                    notes: Vec::new(),
                },
            },
        }
    }

    #[test]
    fn lists_items_age_and_apply_hint() {
        let entry = ok(vec![
            item("org.example.App", Some("1.0"), Some("1.1")),
            item("org.example.Runtime", None, None),
        ]);
        assert_eq!(
            plain(vec![entry], 1_000 + 7_200),
            "flatpak: 2 updates (checked 2h ago)\n\
             \x20 org.example.App      1.0 -> 1.1  (system, stable)\n\
             \x20 org.example.Runtime  (system, stable)\n\
             \x20 apply: flatpak update\n"
        );
    }

    #[test]
    fn up_to_date_has_no_apply_hint() {
        assert_eq!(
            plain(vec![ok(Vec::new())], 1_030),
            "flatpak: up to date (checked just now)\n"
        );
    }

    #[test]
    fn shows_failures() {
        let entry = CacheEntry {
            source: "flatpak".into(),
            checked_at: 1_000,
            duration_ms: 5,
            boot_id: None,
            outcome: Outcome::Error {
                message: "no network".into(),
            },
        };
        assert_eq!(
            plain(vec![entry], 1_300),
            "flatpak: check failed 5m ago\n  no network\n"
        );
    }

    #[test]
    fn control_characters_never_reach_the_terminal() {
        let mut entry = ok(vec![item("evil\u{1b}[2J", Some("1\r"), Some("2\u{7}"))]);
        entry.source = "plug\u{1b}]0;x\u{7}in".into();
        let text = plain(vec![entry], 1_000);
        assert!(
            !text.chars().any(|c| c != '\n' && c.is_control()),
            "{text:?}"
        );
        assert!(text.contains("evil[2J"), "{text}");
    }

    #[test]
    fn marks_critical_items_and_says_why() {
        let mut security = item("openssl", Some("3.0"), Some("3.1"));
        security.severity = Severity::Critical;
        let entry = ok(vec![
            security,
            item("org.mozilla.firefox", None, Some("2.0")),
            item("org.example.App", None, None),
        ]);
        let rules = Rules {
            watchlist: vec![crate::rules::Watch::parse("*firefox*").unwrap()],
            ..Rules::default()
        };
        let evaluated = evaluate(vec![entry], &rules, &Seen::default(), 1_000);
        assert_eq!(
            render(&evaluated, 1_000, false),
            "flatpak: 3 updates, 2 critical (checked just now)\n\
             ! openssl              3.0 -> 3.1  (system, stable)  critical: marked by flatpak\n\
             ! org.mozilla.firefox  2.0  (system, stable)  critical: watchlist \"*firefox*\"\n\
             \x20 org.example.App      (system, stable)\n\
             \x20 apply: flatpak update\n"
        );
        let coloured = render(&evaluated, 1_000, true);
        assert!(
            coloured.contains("\x1b[1;31m2 critical\x1b[0m"),
            "{coloured}"
        );
        assert!(
            coloured.contains("\x1b[1;31mcritical: watchlist \"*firefox*\"\x1b[0m"),
            "{coloured}"
        );
        assert!(!render(&evaluated, 1_000, false).contains('\x1b'));
    }

    #[test]
    fn shows_age_rules_and_how_long_items_have_waited() {
        const DAY: u64 = 86_400;
        let mut entry = ok(vec![
            item("org.example.Old", Some("1.0"), Some("1.1")),
            item("org.example.Week", None, Some("2.0")),
            item("org.example.New", None, Some("3.0")),
        ]);
        let now = 30 * DAY;
        let mut seen = Seen::default();
        let Outcome::Ok { report } = &mut entry.outcome else {
            unreachable!()
        };
        report.reboot_required = true;
        let mut sighting = report.clone();
        sighting.items.truncate(1);
        seen.observe("flatpak", &sighting, now - 21 * DAY, None);
        sighting.items = report.items[..2].to_vec();
        seen.observe("flatpak", &sighting, now - 7 * DAY - 5, None);
        seen.observe("flatpak", report, now - 3600, None);
        let rules = Rules {
            pending_longer_than: Some(std::time::Duration::from_secs(14 * DAY)),
            reboot_pending_longer_than: Some(std::time::Duration::from_secs(3 * DAY)),
            ..Rules::default()
        };
        let evaluated = evaluate(vec![entry], &rules, &seen, now);
        assert_eq!(
            render(&evaluated, now, false),
            "flatpak: 3 updates, 1 critical, reboot needed (critical: pending 21 days) (checked 29d ago)\n\
             ! org.example.Old   1.0 -> 1.1  (system, stable)  critical: pending 21 days\n\
             \x20 org.example.Week  2.0  (system, stable)  pending 7 days\n\
             \x20 org.example.New   3.0  (system, stable)\n\
             \x20 apply: flatpak update\n"
        );
        let coloured = render(&evaluated, now, true);
        assert!(
            coloured.contains("\x1b[1;31mreboot needed (critical: pending 21 days)\x1b[0m"),
            "{coloured}"
        );
    }

    #[test]
    fn empty_cache_says_how_to_start() {
        assert!(plain(vec![], 0).contains("tazaa refresh"));
    }
}
