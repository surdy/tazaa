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
//! # Adding a rule kind
//!
//! A rule kind is a field of [`Rules`] (a key of `[rules]`), checked in
//! [`evaluate`], and a variant of [`Reason`] saying why it fired.

use std::fmt;

use anyhow::{Result, bail};
use serde::Deserialize;

use crate::report::{CacheEntry, Item, Outcome, Severity};

/// The `[rules]` table of the config file.
#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Rules {
    /// Names that are critical whenever they have a pending update.
    #[serde(default)]
    pub watchlist: Vec<Watch>,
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
}

/// A cache entry with the rules applied: item severities are the effective
/// ones, and each item's reason for being critical is kept alongside.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Evaluated {
    pub entry: CacheEntry,
    /// One per item of the entry's report, in order; empty for a failed check.
    pub reasons: Vec<Option<Reason>>,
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

/// Apply the rules to entries read from the cache. A rule only ever raises
/// an item to critical; one the source already marked keeps
/// [`Reason::Source`] as its reason.
pub fn evaluate(entries: Vec<CacheEntry>, rules: &Rules) -> Vec<Evaluated> {
    entries
        .into_iter()
        .map(|mut entry| {
            let mut reasons = Vec::new();
            if let Outcome::Ok { report } = &mut entry.outcome {
                for item in &mut report.items {
                    let reason = if item.severity == Severity::Critical {
                        Some(Reason::Source)
                    } else {
                        rules
                            .watching(&entry.source, &item.name)
                            .map(|w| Reason::Watchlist(w.text.clone()))
                    };
                    if reason.is_some() {
                        item.severity = Severity::Critical;
                    }
                    reasons.push(reason);
                }
            }
            Evaluated { entry, reasons }
        })
        .collect()
}

impl Rules {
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
        }
    }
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
        }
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
        let out = evaluate(entries, &rules(&["*firefox*", "openssl*"]));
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
        let out = evaluate(entries, &rules(&["brew:git"]));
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
        let out = evaluate(entries.clone(), &Rules::default());
        assert_eq!(out[0].entry, entries[0]);
        assert_eq!(out[0].reasons, vec![Some(Reason::Source), None]);
    }

    #[test]
    fn failed_checks_have_no_items() {
        let failed = CacheEntry {
            source: "brew".into(),
            checked_at: 1,
            duration_ms: 1,
            outcome: Outcome::Error {
                message: "x".into(),
            },
        };
        let out = evaluate(vec![failed], &rules(&["*"]));
        assert_eq!(out[0].items().count(), 0);
    }

    impl Evaluated {
        fn entry_severities(&self) -> Vec<Severity> {
            self.items().map(|(i, _)| i.severity).collect()
        }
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
