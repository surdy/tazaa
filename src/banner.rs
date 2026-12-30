//! The compact view printed at shell start.
//!
//! It runs inside every interactive shell the user opens, so it reads the
//! cache and nothing else: no subprocesses, no network, no config. It never
//! prints errors and always succeeds; a failed check is `tazaa status`'s
//! business, not something to shout about in a fresh terminal.

use std::fmt::Write as _;
use std::io::{IsTerminal, Write as _};

use crate::cache::Cache;
use crate::report::{Outcome, Report, Severity};
use crate::rules::{Evaluated, Reason};

/// How many critical items to name on one line before summarising the rest.
const MAX_NAMED: usize = 5;

const BOLD: &str = "\x1b[1m";
const RED: &str = "\x1b[1;31m";
const YELLOW: &str = "\x1b[33m";
const DIM: &str = "\x1b[2m";
const RESET: &str = "\x1b[0m";

/// Print the banner for the user's cache, swallowing every failure.
pub fn print() {
    let Ok(cache) = Cache::default_location() else {
        return;
    };
    let mut stdout = std::io::stdout();
    // A source disabled in the config stays hidden even before the next
    // refresh drops its cache file. A broken config falls back to defaults.
    let config = crate::config::load_lenient();
    let mut entries = cache.read_all();
    entries.retain(|entry| config.shows(&entry.source));
    // The user's rules decide what else is critical; see `crate::rules`.
    // The first-seen record is read only when an age rule needs it.
    let seen = crate::seen::Seen::load_for(&cache, &config.rules);
    let entries = crate::rules::evaluate(entries, &config.rules, &seen, crate::now());
    let text = render(&entries, use_colour(stdout.is_terminal()));
    // A closed stdout (e.g. `tazaa banner | head -0`) must not panic.
    let _ = stdout.write_all(text.as_bytes());
    let _ = stdout.flush();
}

/// Colour only on a terminal, and never when NO_COLOR is set to anything
/// (<https://no-color.org>: present and non-empty).
pub(crate) fn use_colour(is_terminal: bool) -> bool {
    is_terminal && std::env::var_os("NO_COLOR").is_none_or(|v| v.is_empty())
}

/// One header line, then one line per source with something pending.
/// Empty when nothing is pending, the cache is empty, or every check failed.
/// Item severities are the evaluated ones, rules applied.
pub fn render(entries: &[Evaluated], colour: bool) -> String {
    let pending: Vec<(&str, &Report, Option<&Reason>)> = entries
        .iter()
        .filter_map(|evaluated| match &evaluated.entry.outcome {
            Outcome::Ok { report } if !report.items.is_empty() || report.reboot_required => Some((
                evaluated.entry.source.as_str(),
                report,
                evaluated.reboot.as_ref(),
            )),
            _ => None,
        })
        .collect();
    if pending.is_empty() {
        return String::new();
    }
    let paint = |code: &str, text: &str| {
        if colour {
            format!("{code}{text}{RESET}")
        } else {
            text.to_string()
        }
    };
    let width = pending
        .iter()
        .map(|(s, _, _)| clean(s).chars().count())
        .max()
        .unwrap_or(0);
    let mut out = String::new();
    let _ = writeln!(
        out,
        "{}",
        paint(DIM, "Updates pending (run `tazaa` for details):")
    );
    for (source, report, reboot) in pending {
        let source = clean(source);
        let pad = " ".repeat(width - source.chars().count());
        let mut parts = Vec::new();
        match report.items.len() {
            0 => {}
            1 => parts.push("1 update".to_string()),
            n => parts.push(format!("{n} updates")),
        }
        let critical: Vec<String> = report
            .items
            .iter()
            .filter(|i| i.severity == Severity::Critical)
            .map(|i| clean(&i.name))
            .collect();
        if !critical.is_empty() {
            let mut names = critical
                .iter()
                .take(MAX_NAMED)
                .cloned()
                .collect::<Vec<_>>()
                .join(", ");
            if critical.len() > MAX_NAMED {
                let _ = write!(names, " and {} more", critical.len() - MAX_NAMED);
            }
            let text = format!("{} critical: {names}", critical.len());
            parts.push(paint(RED, &text));
        }
        match reboot {
            _ if !report.reboot_required => {}
            None => parts.push(paint(YELLOW, "reboot needed")),
            Some(why) => parts.push(paint(RED, &clean(&crate::rules::critical_reboot(why)))),
        }
        let _ = writeln!(out, "  {}{pad}  {}", paint(BOLD, &source), parts.join(", "));
    }
    out
}

/// Cached text comes from other programs' output; keep terminal control
/// sequences in it from reaching the user's shell.
fn clean(text: &str) -> String {
    text.chars().filter(|c| !c.is_control()).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::report::{CacheEntry, Item};
    use crate::rules::{Rules, evaluate};
    use crate::seen::Seen;

    /// The banner for entries as cached, with no rules but the sources' own.
    fn render(entries: &[CacheEntry], colour: bool) -> String {
        let evaluated = evaluate(entries.to_vec(), &Rules::default(), &Seen::default(), 0);
        super::render(&evaluated, colour)
    }

    fn item(name: &str, severity: Severity) -> Item {
        Item {
            name: name.into(),
            current: None,
            available: None,
            severity,
            detail: None,
        }
    }

    fn entry(source: &str, items: Vec<Item>, reboot_required: bool) -> CacheEntry {
        CacheEntry {
            source: source.into(),
            checked_at: 1,
            duration_ms: 1,
            boot_id: None,
            outcome: Outcome::Ok {
                report: Report {
                    items,
                    reboot_required,
                    apply_hint: None,
                    notes: Vec::new(),
                },
            },
        }
    }

    fn failed(source: &str) -> CacheEntry {
        CacheEntry {
            source: source.into(),
            checked_at: 1,
            duration_ms: 1,
            boot_id: None,
            outcome: Outcome::Error {
                message: "no network".into(),
            },
        }
    }

    #[test]
    fn one_line_per_pending_source() {
        let entries = [
            entry("brew", vec![item("git", Severity::Normal)], false),
            entry("dnf", Vec::new(), false),
            entry(
                "flatpak",
                vec![item("a", Severity::Normal), item("b", Severity::Normal)],
                false,
            ),
        ];
        assert_eq!(
            render(&entries, false),
            "Updates pending (run `tazaa` for details):\n\
             \x20 brew     1 update\n\
             \x20 flatpak  2 updates\n"
        );
    }

    #[test]
    fn names_critical_items_and_reboot() {
        let entries = [
            entry(
                "fwupd",
                vec![
                    item("UEFI dbx", Severity::Critical),
                    item("Touchpad", Severity::Normal),
                ],
                false,
            ),
            entry("rpm-ostree", Vec::new(), true),
            entry("dnf", vec![item("kernel", Severity::Critical)], true),
        ];
        assert_eq!(
            render(&entries, false),
            "Updates pending (run `tazaa` for details):\n\
             \x20 fwupd       2 updates, 1 critical: UEFI dbx\n\
             \x20 rpm-ostree  reboot needed\n\
             \x20 dnf         1 update, 1 critical: kernel, reboot needed\n"
        );
    }

    #[test]
    fn long_critical_lists_are_summarised() {
        let items = (1..=7)
            .map(|n| item(&format!("pkg{n}"), Severity::Critical))
            .collect();
        let text = render(&[entry("dnf", items, false)], false);
        assert!(
            text.contains("7 critical: pkg1, pkg2, pkg3, pkg4, pkg5 and 2 more"),
            "{text}"
        );
    }

    #[test]
    fn silent_when_clean_empty_or_failed() {
        assert_eq!(render(&[], false), "");
        assert_eq!(render(&[entry("flatpak", Vec::new(), false)], false), "");
        assert_eq!(render(&[failed("flatpak")], false), "");
    }

    #[test]
    fn colour_highlights_critical_and_reboot() {
        let text = render(
            &[entry("dnf", vec![item("kernel", Severity::Critical)], true)],
            true,
        );
        assert!(
            text.contains("\x1b[1;31m1 critical: kernel\x1b[0m"),
            "{text}"
        );
        assert!(text.contains("\x1b[33mreboot needed\x1b[0m"), "{text}");
        assert!(!render(&[entry("dnf", vec![], true)], false).contains('\x1b'));
    }

    #[test]
    fn a_reboot_pending_too_long_is_critical() {
        let entries = vec![entry("image", Vec::new(), true)];
        let mut seen = Seen::default();
        if let Outcome::Ok { report } = &entries[0].outcome {
            seen.observe("image", report, 0, None);
        }
        let rules = Rules {
            reboot_pending_longer_than: Some(std::time::Duration::from_secs(3 * 86_400)),
            ..Rules::default()
        };
        let evaluated = evaluate(entries, &rules, &seen, 5 * 86_400);
        assert_eq!(
            super::render(&evaluated, false),
            "Updates pending (run `tazaa` for details):\n\
             \x20 image  reboot needed (critical: pending 5 days)\n"
        );
        let text = super::render(&evaluated, true);
        assert!(
            text.contains("\x1b[1;31mreboot needed (critical: pending 5 days)\x1b[0m"),
            "{text}"
        );
    }

    #[test]
    fn strips_control_characters_from_cached_text() {
        let text = render(
            &[entry(
                "ext\x1b]0;x\x07",
                vec![item("evil\x1b[2J", Severity::Critical)],
                false,
            )],
            false,
        );
        assert!(!text.contains('\x1b') && !text.contains('\x07'), "{text:?}");
    }
}
