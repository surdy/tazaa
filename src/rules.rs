//! The user's rules for what counts as critical, on top of what each source
//! says itself.
//!
//! Sources mark items critical from their own signals (a security pocket, a
//! firmware urgency, an image's advisories). Rules add the user's judgement,
//! which is the only way a source without security metadata (flatpak, brew)
//! can raise anything. They are applied when the cache is read, by the
//! banner and by `tazaa status`, and are never written into cache files, so
//! editing them takes effect without a refresh.
//!
//! # The watchlist
//!
//! ```toml
//! [rules]
//! watchlist = [
//!     "openssl*",                     # any source
//!     "kernel*",
//!     "brew:git",                     # only in the brew source
//!     "flatpak:org.mozilla.firefox",
//! ]
//! ```
//!
//! An entry is a pattern, optionally prefixed by a source id and `:`. Any
//! pending update whose name matches is critical. The text before the first
//! `:` is read as a source id when it is a plain word (letters, digits, `-`
//! and `_`); anything else, such as `*:foo` or an image reference like
//! `ghcr.io/ublue-os/aurora:stable`, is a pattern for every source. So a
//! pattern that itself starts with a plain word and `:` needs its source in
//! front: write an apt multiarch name as `apt:libc6:i386` (or just `libc6`,
//! see below) and an image tag as `image:aurora:stable` (or just `aurora`).
//! `libc6:i386` or `aurora:stable` alone is rejected as naming an unknown
//! source.
//!
//! Patterns are globs, matched against the whole name and ignoring case:
//! `*` matches any run of characters (including none), `?` exactly one, and
//! every other character itself. A name matches when the pattern matches
//! any of these forms of it:
//!
//! - the name as the source reports it: `org.mozilla.firefox`,
//!   `UEFI dbx` (fwupd device names may contain spaces), `libc6:i386`;
//! - its last `/`-separated part, so `image:aurora:stable` matches the image
//!   `ghcr.io/ublue-os/aurora:stable` and `foo` a brew tap's `user/tap/foo`;
//! - either of those without a trailing `:suffix`, so `libc6` matches apt's
//!   `libc6:i386` and `aurora` the image above.
//!
//! Flatpak names are full application ids: `org.mozilla.firefox`, or a
//! pattern such as `*firefox*` or `org.mozilla.*`; plain `firefox` does not
//! match.
//!
//! # Age rules
//!
//! ```toml
//! [rules]
//! pending_longer_than = "14d"        # an update waiting this long is critical
//! reboot_pending_longer_than = "3d"  # so is a reboot needed for this long
//! ```
//!
//! Both are off unless set, and take a duration like the source intervals
//! ("36h", "14d", "2w"). An update pending longer than `pending_longer_than`
//! is critical, and `tazaa status` says for how long (`critical: pending 21
//! days`). A reboot needed for longer than `reboot_pending_longer_than` makes
//! that source's "reboot needed" critical, in the banner and in status.
//!
//! The clock starts when a refresh first sees the item (or the reboot), not
//! when the update was published, so right after the first refresh nothing
//! is old. It keeps running while the item stays pending, even as newer
//! versions of it arrive, and starts again once it has been applied (or
//! its installed version changes, an update short of the newest); see
//! [`crate::seen`] for the details.
//!
//! # Adding a rule kind
//!
//! A rule kind is a field of [`Rules`] (a key of `[rules]`), checked in
//! [`evaluate`], and a variant of [`Reason`] saying why it fired.

use std::fmt;
use std::time::Duration;

use anyhow::{Result, bail};
use serde::Deserialize;

use crate::report::{CacheEntry, Item, Outcome, Severity};
use crate::seen::Seen;

/// The `[rules]` table of the config file.
#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Rules {
    /// Names that are critical whenever they have a pending update.
    #[serde(default)]
    pub watchlist: Vec<Watch>,
    /// An update pending longer than this is critical.
    #[serde(default, deserialize_with = "crate::config::optional_duration")]
    pub pending_longer_than: Option<Duration>,
    /// A reboot needed for longer than this is critical.
    #[serde(default, deserialize_with = "crate::config::optional_duration")]
    pub reboot_pending_longer_than: Option<Duration>,
}

/// One watchlist entry, parsed and ready to match.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(try_from = "String")]
pub struct Watch {
    /// The entry as written, for saying which rule fired.
    text: String,
    /// The source it is limited to, if any.
    source: Option<String>,
    /// The pattern, lowercased.
    pattern: Vec<char>,
}

/// Why an item is critical.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Reason {
    /// The source marked it critical itself.
    Source,
    /// It matched this watchlist entry (as written in the config).
    Watchlist(String),
    /// It has been pending this long, past `pending_longer_than`.
    Pending(Duration),
    /// A reboot has been needed this long, past `reboot_pending_longer_than`.
    RebootPending(Duration),
}

/// A cache entry with the rules applied: item severities are the effective
/// ones, and each item's reason for being critical is kept alongside.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Evaluated {
    pub entry: CacheEntry,
    /// One per item of the entry's report, in order; empty for a failed check.
    pub reasons: Vec<Option<Reason>>,
    /// Why the reboot this source needs is critical, if it is.
    pub reboot: Option<Reason>,
    /// How long each item has been pending, in the order of `reasons`, when
    /// `pending_longer_than` is set and the item's first sighting is known.
    pub ages: Vec<Option<Duration>>,
}

impl Evaluated {
    /// Each item with the reason it is critical, or `None` when it is not.
    pub fn items(&self) -> impl Iterator<Item = (&Item, Option<&Reason>)> {
        let items = match &self.entry.outcome {
            Outcome::Ok { report } => report.items.as_slice(),
            Outcome::Error { .. } => &[],
        };
        items.iter().zip(self.reasons.iter().map(Option::as_ref))
    }
}

/// Apply the rules to entries read from the cache, with `seen` saying when
/// each pending item and reboot was first seen and `now` the current time
/// (seconds since the Unix epoch). A rule only ever raises an item to
/// critical; one the source already marked keeps [`Reason::Source`] as its
/// reason, and one on the watchlist keeps that.
pub fn evaluate(entries: Vec<CacheEntry>, rules: &Rules, seen: &Seen, now: u64) -> Vec<Evaluated> {
    let age =
        |since: Option<u64>| since.map(|since| Duration::from_secs(now.saturating_sub(since)));
    entries
        .into_iter()
        .map(|mut entry| {
            let mut reasons = Vec::new();
            let mut ages = Vec::new();
            let mut reboot = None;
            if let Outcome::Ok { report } = &mut entry.outcome {
                for item in &mut report.items {
                    let pending = rules
                        .pending_longer_than
                        .and_then(|_| age(seen.item_since(&entry.source, item)));
                    let reason = if item.severity == Severity::Critical {
                        Some(Reason::Source)
                    } else if let Some(w) = rules.watching(&entry.source, &item.name) {
                        Some(Reason::Watchlist(w.text.clone()))
                    } else {
                        match (pending, rules.pending_longer_than) {
                            (Some(age), Some(limit)) if age > limit => Some(Reason::Pending(age)),
                            _ => None,
                        }
                    };
                    if reason.is_some() {
                        item.severity = Severity::Critical;
                    }
                    reasons.push(reason);
                    ages.push(pending);
                }
                if report.reboot_required
                    && let Some(limit) = rules.reboot_pending_longer_than
                {
                    reboot = age(seen.reboot_since(&entry.source))
                        .filter(|&a| a > limit)
                        .map(Reason::RebootPending);
                }
            }
            Evaluated {
                entry,
                reasons,
                reboot,
                ages,
            }
        })
        .collect()
}

impl Rules {
    /// Whether a rule needs to know when items were first seen, so readers
    /// can skip loading that record when none does.
    pub fn need_ages(&self) -> bool {
        self.pending_longer_than.is_some() || self.reboot_pending_longer_than.is_some()
    }

    /// The first watchlist entry that covers this item, if any.
    fn watching(&self, source: &str, name: &str) -> Option<&Watch> {
        if self.watchlist.is_empty() {
            return None;
        }
        let forms = forms(name);
        self.watchlist.iter().find(|w| {
            w.source.as_deref().is_none_or(|s| s == source)
                && forms.iter().any(|form| glob(&w.pattern, form))
        })
    }

    /// Every source id a rule is limited to, so the config check can reject
    /// a misspelt one.
    pub fn sources(&self) -> impl Iterator<Item = (&str, &str)> {
        self.watchlist
            .iter()
            .filter_map(|w| w.source.as_deref().map(|s| (s, w.text.as_str())))
    }
}

impl Watch {
    pub fn parse(text: &str) -> Result<Self> {
        if text.trim().is_empty() {
            bail!("watchlist entries must not be empty");
        }
        if text.trim() != text {
            bail!("watchlist entry {text:?} has spaces around it");
        }
        let (source, pattern) = match text.split_once(':') {
            Some((source, pattern)) if is_source_id(source) => (Some(source), pattern),
            Some(("", _)) => bail!("watchlist entry {text:?} has no source before ':'"),
            _ => (None, text),
        };
        if pattern.is_empty() {
            bail!("watchlist entry {text:?} has no pattern after ':'");
        }
        Ok(Self {
            text: text.to_string(),
            source: source.map(str::to_string),
            pattern: pattern.to_lowercase().chars().collect(),
        })
    }
}

impl TryFrom<String> for Watch {
    type Error = String;
    fn try_from(text: String) -> Result<Self, String> {
        Self::parse(&text).map_err(|e| e.to_string())
    }
}

impl fmt::Display for Reason {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        match self {
            Reason::Source => f.write_str("marked by the source"),
            Reason::Watchlist(text) => write!(f, "watchlist {text:?}"),
            Reason::Pending(age) => write!(f, "pending {}", long_age(*age)),
            Reason::RebootPending(age) => write!(f, "reboot pending {}", long_age(*age)),
        }
    }
}

/// How the reboot a source needs is shown once a rule made it critical:
/// "reboot needed (critical: pending 5 days)".
pub fn critical_reboot(reason: &Reason) -> String {
    match reason {
        Reason::RebootPending(age) => {
            format!("reboot needed (critical: pending {})", long_age(*age))
        }
        other => format!("reboot needed (critical: {other})"),
    }
}

/// "21 days", "1 day", "5 hours", "40 minutes": the largest whole unit.
pub fn long_age(age: Duration) -> String {
    let secs = age.as_secs();
    let (n, unit) = match secs {
        86_400.. => (secs / 86_400, "day"),
        3600.. => (secs / 3600, "hour"),
        _ => (secs / 60, "minute"),
    };
    format!("{n} {unit}{}", if n == 1 { "" } else { "s" })
}

fn is_source_id(text: &str) -> bool {
    !text.is_empty()
        && text
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
}

/// The forms of a name a pattern may match; see the module docs.
fn forms(name: &str) -> Vec<Vec<char>> {
    let lower = name.to_lowercase();
    let last = lower.rsplit('/').next().unwrap_or(&lower);
    let mut forms: Vec<&str> = vec![&lower, last];
    for form in [lower.as_str(), last] {
        // A port (`localhost:5000/foo`) is not a suffix.
        if let Some((head, _)) = form
            .rsplit_once(':')
            .filter(|(head, tail)| !head.is_empty() && !tail.contains('/'))
        {
            forms.push(head);
        }
    }
    forms.sort_unstable();
    forms.dedup();
    forms.into_iter().map(|f| f.chars().collect()).collect()
}

/// Whole-string glob match with `*` and `?`. Iterative with a single
/// backtrack point, so it is linear-ish and cannot blow up on many stars.
fn glob(pattern: &[char], text: &[char]) -> bool {
    let (mut p, mut t) = (0, 0);
    let mut star: Option<(usize, usize)> = None;
    while t < text.len() {
        match pattern.get(p) {
            Some('*') => {
                star = Some((p, t));
                p += 1;
            }
            Some(&c) if c == '?' || c == text[t] => {
                p += 1;
                t += 1;
            }
            _ => match star {
                Some((sp, st)) => {
                    star = Some((sp, st + 1));
                    p = sp + 1;
                    t = st + 1;
                }
                None => return false,
            },
        }
    }
    pattern[p..].iter().all(|&c| c == '*')
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::report::Report;

    fn matches(pattern: &str, name: &str) -> bool {
        let p: Vec<char> = pattern.to_lowercase().chars().collect();
        forms(name).iter().any(|f| glob(&p, f))
    }

    #[test]
    fn glob_basics() {
        assert!(matches("openssl", "openssl"));
        assert!(matches("openssl*", "openssl-libs"));
        assert!(matches("openssl*", "openssl"));
        assert!(!matches("openssl", "openssl-libs"));
        assert!(!matches("ssl", "openssl"));
        assert!(matches("*ssl*", "openssl-libs"));
        assert!(matches("kernel-?", "kernel-6"));
        assert!(!matches("kernel-?", "kernel-66"));
        assert!(!matches("kernel-?", "kernel-"));
        assert!(matches("*", "anything at all"));
        assert!(matches("a*b*c", "aXXbYYc"));
        assert!(!matches("a*b*c", "aXXbYY"));
        assert!(matches("*a*a*a*a*a*b", &format!("{}b", "a".repeat(50))));
        assert!(!matches("*a*a*a*a*a*b", &"a".repeat(50)));
    }

    #[test]
    fn ignores_case() {
        assert!(matches("uefi DBX", "UEFI dbx"));
        assert!(matches("ORG.MOZILLA.*", "org.mozilla.firefox"));
    }

    #[test]
    fn matches_the_forms_each_source_uses() {
        // fwupd device names have spaces.
        assert!(matches("UEFI dbx", "UEFI dbx"));
        assert!(matches("*firmware*", "System Firmware"));
        // apt multiarch names, with or without the arch.
        assert!(matches("libc6", "libc6:i386"));
        assert!(matches("libc6:i386", "libc6:i386"));
        assert!(matches("libc6:*", "libc6:i386"));
        assert!(!matches("libc6:amd64", "libc6:i386"));
        // The image reference, whole or by its last part.
        let image = "ghcr.io/ublue-os/aurora:stable";
        for pattern in [
            image,
            "ghcr.io/ublue-os/*",
            "aurora",
            "aurora:stable",
            "*aurora*",
        ] {
            assert!(matches(pattern, image), "{pattern}");
        }
        assert!(!matches("ublue-os", image));
        assert!(!matches("localhost", "localhost:5000/foo"));
        assert!(matches("foo", "localhost:5000/foo"));
        // Brew tap formulae.
        assert!(matches("foo", "user/tap/foo"));
        // Flatpak ids are matched whole.
        assert!(matches("org.mozilla.firefox", "org.mozilla.firefox"));
        assert!(matches("*firefox*", "org.mozilla.firefox"));
        assert!(!matches("firefox", "org.mozilla.firefox"));
    }

    #[test]
    fn parses_entries() {
        let w = Watch::parse("brew:git").unwrap();
        assert_eq!(w.source.as_deref(), Some("brew"));
        assert_eq!(w.pattern, vec!['g', 'i', 't']);
        let w = Watch::parse("image:aurora:stable").unwrap();
        assert_eq!(w.source.as_deref(), Some("image"));
        assert_eq!(w.pattern.iter().collect::<String>(), "aurora:stable");
        assert_eq!(
            Watch::parse("aurora:stable").unwrap().source.as_deref(),
            Some("aurora")
        );
        let w = Watch::parse("apt:libc6:i386").unwrap();
        assert_eq!(w.source.as_deref(), Some("apt"));
        assert_eq!(w.pattern.iter().collect::<String>(), "libc6:i386");
        for any in [
            "openssl*",
            "*:i386",
            "ghcr.io/ublue-os/aurora:stable",
            "UEFI dbx",
        ] {
            assert_eq!(Watch::parse(any).unwrap().source, None, "{any}");
        }
        for (bad, why) in [
            ("", "empty"),
            ("   ", "empty"),
            (" git", "spaces"),
            ("brew:", "no pattern"),
            (":git", "no source"),
        ] {
            let err = Watch::parse(bad).unwrap_err().to_string();
            assert!(err.contains(why), "{bad:?} gave: {err}");
        }
    }

    fn rules(entries: &[&str]) -> Rules {
        Rules {
            watchlist: entries.iter().map(|e| Watch::parse(e).unwrap()).collect(),
            ..Rules::default()
        }
    }

    /// Evaluate with nothing known about when items were first seen.
    fn eval(entries: Vec<CacheEntry>, rules: &Rules) -> Vec<Evaluated> {
        evaluate(entries, rules, &Seen::default(), 0)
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

    fn entry(source: &str, items: Vec<Item>) -> CacheEntry {
        CacheEntry {
            source: source.into(),
            checked_at: 1,
            duration_ms: 1,
            boot_id: None,
            outcome: Outcome::Ok {
                report: Report {
                    items,
                    ..Report::default()
                },
            },
        }
    }

    fn verdicts(evaluated: &Evaluated) -> Vec<(String, Severity, Option<Reason>)> {
        evaluated
            .items()
            .map(|(i, r)| (i.name.clone(), i.severity, r.cloned()))
            .collect()
    }

    #[test]
    fn watchlist_raises_matching_items() {
        let entries = vec![
            entry(
                "flatpak",
                vec![
                    item("org.mozilla.firefox", Severity::Normal),
                    item("org.gnome.Platform", Severity::Normal),
                ],
            ),
            entry("apt", vec![item("openssl", Severity::Critical)]),
        ];
        let out = eval(entries, &rules(&["*firefox*", "openssl*"]));
        assert_eq!(
            verdicts(&out[0]),
            vec![
                (
                    "org.mozilla.firefox".into(),
                    Severity::Critical,
                    Some(Reason::Watchlist("*firefox*".into()))
                ),
                ("org.gnome.Platform".into(), Severity::Normal, None),
            ]
        );
        // The source's own verdict wins as the reason.
        assert_eq!(
            verdicts(&out[1]),
            vec![("openssl".into(), Severity::Critical, Some(Reason::Source))]
        );
    }

    #[test]
    fn source_limited_entries_match_only_there() {
        let entries = vec![
            entry("brew", vec![item("git", Severity::Normal)]),
            entry("apt", vec![item("git", Severity::Normal)]),
        ];
        let out = eval(entries, &rules(&["brew:git"]));
        assert_eq!(out[0].entry_severities(), vec![Severity::Critical]);
        assert_eq!(out[1].entry_severities(), vec![Severity::Normal]);
    }

    #[test]
    fn no_rules_keeps_source_severities() {
        let entries = vec![entry(
            "fwupd",
            vec![
                item("UEFI dbx", Severity::Critical),
                item("Touchpad", Severity::Normal),
            ],
        )];
        let out = eval(entries.clone(), &Rules::default());
        assert_eq!(out[0].entry, entries[0]);
        assert_eq!(out[0].reasons, vec![Some(Reason::Source), None]);
    }

    #[test]
    fn failed_checks_have_no_items() {
        let failed = CacheEntry {
            source: "brew".into(),
            checked_at: 1,
            duration_ms: 1,
            boot_id: None,
            outcome: Outcome::Error {
                message: "x".into(),
            },
        };
        let out = eval(vec![failed], &rules(&["*"]));
        assert_eq!(out[0].items().count(), 0);
    }

    impl Evaluated {
        fn entry_severities(&self) -> Vec<Severity> {
            self.items().map(|(i, _)| i.severity).collect()
        }
    }

    const DAY: u64 = 86_400;

    /// A record where each name of each entry was first seen at `since`
    /// (seconds before `now`), and each reboot likewise.
    fn seen_at(entries: &[CacheEntry], since: u64, boot: Option<&str>) -> Seen {
        let mut seen = Seen::default();
        for entry in entries {
            if let Outcome::Ok { report } = &entry.outcome {
                seen.observe(&entry.source, report, since, boot);
            }
        }
        seen
    }

    fn age_rules(pending: Option<u64>, reboot: Option<u64>) -> Rules {
        Rules {
            pending_longer_than: pending.map(|d| Duration::from_secs(d * DAY)),
            reboot_pending_longer_than: reboot.map(|d| Duration::from_secs(d * DAY)),
            ..Rules::default()
        }
    }

    #[test]
    fn items_pending_too_long_are_critical() {
        let old = item("org.example.Old", Severity::Normal);
        let new = item("org.example.New", Severity::Normal);
        let entries = vec![entry("flatpak", vec![old.clone(), new])];
        let Outcome::Ok { report } = &entries[0].outcome else {
            unreachable!()
        };
        let now = 1_000 + 21 * DAY;
        let mut seen = Seen::default();
        let first = Report {
            items: vec![old],
            ..Report::default()
        };
        seen.observe("flatpak", &first, 1_000, None);
        seen.observe("flatpak", report, now - DAY, None);
        let out = evaluate(entries.clone(), &age_rules(Some(14), None), &seen, now);
        assert_eq!(
            verdicts(&out[0]),
            vec![
                (
                    "org.example.Old".into(),
                    Severity::Critical,
                    Some(Reason::Pending(Duration::from_secs(21 * DAY)))
                ),
                ("org.example.New".into(), Severity::Normal, None),
            ]
        );
        assert_eq!(
            out[0].ages,
            vec![
                Some(Duration::from_secs(21 * DAY)),
                Some(Duration::from_secs(DAY))
            ]
        );
        // Exactly at the limit is not past it.
        let out = evaluate(entries.clone(), &age_rules(Some(21), None), &seen, now);
        assert_eq!(out[0].reasons, vec![None, None]);
        // Off unless configured, and then no ages are looked up.
        let out = evaluate(entries, &Rules::default(), &seen, now);
        assert_eq!(out[0].reasons, vec![None, None]);
        assert_eq!(out[0].ages, vec![None, None]);
    }

    #[test]
    fn earlier_reasons_win_over_age() {
        let entries = vec![entry(
            "apt",
            vec![
                item("openssl", Severity::Critical),
                item("git", Severity::Normal),
                item("unknown", Severity::Normal),
            ],
        )];
        let mut seen = seen_at(&entries, 0, None);
        // An item the record has never seen has no age, so is not critical.
        seen.observe(
            "apt",
            &Report {
                items: vec![
                    item("openssl", Severity::Normal),
                    item("git", Severity::Normal),
                ],
                ..Report::default()
            },
            0,
            None,
        );
        let rules = Rules {
            watchlist: vec![Watch::parse("git").unwrap()],
            ..age_rules(Some(1), None)
        };
        let out = evaluate(entries, &rules, &seen, 30 * DAY);
        assert_eq!(
            out[0].reasons,
            vec![
                Some(Reason::Source),
                Some(Reason::Watchlist("git".into())),
                None
            ]
        );
    }

    #[test]
    fn reboots_pending_too_long_are_critical() {
        let mut image = entry("image", Vec::new());
        if let Outcome::Ok { report } = &mut image.outcome {
            report.reboot_required = true;
        }
        let entries = vec![image, entry("brew", vec![item("git", Severity::Normal)])];
        let seen = seen_at(&entries, 0, Some("boot"));
        let now = 5 * DAY;
        let out = evaluate(entries.clone(), &age_rules(None, Some(3)), &seen, now);
        assert_eq!(
            out[0].reboot,
            Some(Reason::RebootPending(Duration::from_secs(5 * DAY)))
        );
        // A source not needing a reboot never has a critical one.
        assert_eq!(out[1].reboot, None);
        assert_eq!(out[1].reasons, vec![None]);
        let out = evaluate(entries.clone(), &age_rules(None, Some(6)), &seen, now);
        assert_eq!(out[0].reboot, None);
        let out = evaluate(entries, &age_rules(Some(1), None), &seen, now);
        assert_eq!(out[0].reboot, None);
    }

    #[test]
    fn a_clock_in_the_future_is_not_old() {
        let entries = vec![entry("brew", vec![item("git", Severity::Normal)])];
        let seen = seen_at(&entries, 10 * DAY, None);
        let out = evaluate(entries, &age_rules(Some(1), None), &seen, DAY);
        assert_eq!(out[0].reasons, vec![None]);
        assert_eq!(out[0].ages, vec![Some(Duration::ZERO)]);
    }

    #[test]
    fn ages_read_naturally() {
        for (secs, text) in [
            (0, "0 minutes"),
            (60, "1 minute"),
            (3 * 3600, "3 hours"),
            (DAY, "1 day"),
            (21 * DAY + 3600, "21 days"),
        ] {
            assert_eq!(long_age(Duration::from_secs(secs)), text);
        }
        assert_eq!(
            Reason::Pending(Duration::from_secs(21 * DAY)).to_string(),
            "pending 21 days"
        );
        assert_eq!(
            Reason::RebootPending(Duration::from_secs(5 * DAY)).to_string(),
            "reboot pending 5 days"
        );
    }

    #[test]
    fn reasons_read_naturally() {
        assert_eq!(Reason::Source.to_string(), "marked by the source");
        assert_eq!(
            Reason::Watchlist("brew:git".into()).to_string(),
            r#"watchlist "brew:git""#
        );
    }
}
