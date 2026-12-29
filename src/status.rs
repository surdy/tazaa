//! The detailed, on-demand view.

use std::fmt::Write;

use crate::report::{CacheEntry, Item, Outcome};

pub fn render(entries: &[CacheEntry], now: u64) -> String {
    if entries.is_empty() {
        return "No update information yet. Run `tazaa refresh` to check.\n".to_string();
    }
    let mut out = String::new();
    for (i, entry) in entries.iter().enumerate() {
        if i > 0 {
            out.push('\n');
        }
        let age = age(now.saturating_sub(entry.checked_at));
        match &entry.outcome {
            Outcome::Error { message } => {
                let _ = writeln!(out, "{}: check failed {age}", entry.source);
                let _ = writeln!(out, "  {message}");
            }
            Outcome::Ok { report } => {
                let summary = match report.items.len() {
                    0 => "up to date".to_string(),
                    1 => "1 update".to_string(),
                    n => format!("{n} updates"),
                };
                let reboot = if report.reboot_required {
                    ", reboot needed"
                } else {
                    ""
                };
                let _ = writeln!(out, "{}: {summary}{reboot} (checked {age})", entry.source);
                let width = report.items.iter().map(|i| i.name.len()).max().unwrap_or(0);
                for item in &report.items {
                    let _ = writeln!(out, "  {}", item_line(item, width).trim_end());
                }
                for note in &report.notes {
                    let _ = writeln!(out, "  note: {note}");
                }
                if let (Some(hint), false) = (&report.apply_hint, report.items.is_empty()) {
                    let _ = writeln!(out, "  apply: {hint}");
                }
            }
        }
    }
    // Everything above came from other programs (plugins included); keep
    // terminal control sequences in it from reaching the user's terminal.
    out.chars()
        .filter(|c| *c == '\n' || !c.is_control())
        .collect()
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
    use crate::report::{Report, Severity};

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
            render(&[entry], 1_000 + 7_200),
            "flatpak: 2 updates (checked 2h ago)\n\
             \x20 org.example.App      1.0 -> 1.1  (system, stable)\n\
             \x20 org.example.Runtime  (system, stable)\n\
             \x20 apply: flatpak update\n"
        );
    }

    #[test]
    fn up_to_date_has_no_apply_hint() {
        assert_eq!(
            render(&[ok(Vec::new())], 1_030),
            "flatpak: up to date (checked just now)\n"
        );
    }

    #[test]
    fn shows_failures() {
        let entry = CacheEntry {
            source: "flatpak".into(),
            checked_at: 1_000,
            duration_ms: 5,
            outcome: Outcome::Error {
                message: "no network".into(),
            },
        };
        assert_eq!(
            render(&[entry], 1_300),
            "flatpak: check failed 5m ago\n  no network\n"
        );
    }

    #[test]
    fn control_characters_never_reach_the_terminal() {
        let mut entry = ok(vec![item("evil\u{1b}[2J", Some("1\r"), Some("2\u{7}"))]);
        entry.source = "plug\u{1b}]0;x\u{7}in".into();
        let text = render(&[entry], 1_000);
        assert!(
            !text.chars().any(|c| c != '\n' && c.is_control()),
            "{text:?}"
        );
        assert!(text.contains("evil[2J"), "{text}");
    }

    #[test]
    fn empty_cache_says_how_to_start() {
        assert!(render(&[], 0).contains("tazaa refresh"));
    }
}
