//! When each pending update was first seen, so the age rules in
//! [`crate::rules`] can tell how long it has been waiting.
//!
//! A cache file holds only a source's latest report, so it cannot say how
//! long an item has been pending. This file can: `.first-seen.json` in the
//! cache directory (hidden, so [`Cache::read_all`] skips it), one record per
//! source with the time each pending item was first seen and the time a
//! reboot was first seen to be needed.
//!
//! # Who writes it
//!
//! Only a refresh, under its lock, from the thread that records results, so
//! there is one writer at a time. The banner and `tazaa status` only read it.
//! It is replaced atomically like a cache file, and a missing or corrupt file
//! reads as empty: every clock starts again, which is the safe direction
//! (nothing becomes critical early).
//!
//! # When a clock starts and stops
//!
//! - A successful check updates its source's record: an item seen for the
//!   first time gets the current time, an item still pending keeps its time,
//!   and an item no longer pending is dropped. So an item that goes away (it
//!   was applied) and later comes back starts a fresh clock.
//! - Items are keyed by name and installed (`current`) version, not by the
//!   version on offer: a package that stays pending while its available
//!   version moves on keeps its first-seen time. The rule is there to say
//!   "you have not updated this in N days"; an app that ships every week
//!   would never trip it if each release restarted the clock, and those are
//!   exactly the updates that pile up unnoticed. When the installed version
//!   changes, the user did update (just not to the newest), so the clock
//!   starts again; the installed version also tells apart two items of one
//!   name, such as a flatpak in two installations at different versions.
//! - A failed or timed-out check leaves the record alone: the items are
//!   most likely still pending.
//! - A source that is gone (no longer detected, disabled, plugin removed)
//!   loses its record along with its cache file.
//! - The reboot clock starts when a source first reports a reboot is needed
//!   and stops when a check reports it is not. It also restarts when the
//!   machine has booted since (the kernel's boot id changed): the user did
//!   reboot, and the reboot now needed is for something newer.

use std::collections::BTreeMap;
use std::path::PathBuf;

use anyhow::Result;
use serde::{Deserialize, Serialize};

use crate::cache::{self, Cache};
use crate::report::{Item, Report};

const FILE: &str = ".first-seen.json";

/// Where the kernel publishes an id that changes on every boot.
const BOOT_ID: &str = "/proc/sys/kernel/random/boot_id";

/// Every source's first-seen record.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Seen {
    #[serde(default)]
    sources: BTreeMap<String, SourceSeen>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
struct SourceSeen {
    #[serde(default)]
    items: Vec<ItemSeen>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    reboot: Option<RebootSeen>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct ItemSeen {
    name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    current: Option<String>,
    /// Seconds since the Unix epoch it was first seen pending.
    since: u64,
}

impl ItemSeen {
    fn is(&self, item: &Item) -> bool {
        self.name == item.name && self.current == item.current
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct RebootSeen {
    since: u64,
    /// The boot it was seen in, when known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    boot_id: Option<String>,
}

impl Seen {
    fn path(cache: &Cache) -> PathBuf {
        cache.dir().join(FILE)
    }

    /// The record beside this cache; empty if it is missing or unreadable.
    pub fn load(cache: &Cache) -> Self {
        let path = Self::path(cache);
        if !path.is_file() {
            return Self::default();
        }
        std::fs::read(path)
            .ok()
            .and_then(|bytes| serde_json::from_slice(&bytes).ok())
            .unwrap_or_default()
    }

    /// The record if a rule needs it, otherwise empty without touching the
    /// disk, so the banner pays nothing for age rules it does not use.
    pub fn load_for(cache: &Cache, rules: &crate::rules::Rules) -> Self {
        if rules.need_ages() {
            Self::load(cache)
        } else {
            Self::default()
        }
    }

    pub fn save(&self, cache: &Cache) -> Result<()> {
        let mut bytes = serde_json::to_vec_pretty(self)?;
        bytes.push(b'\n');
        cache::write_atomic(cache.dir(), FILE, &bytes)
    }

    /// Take in a successful check of `source` made at `now`.
    pub fn observe(&mut self, source: &str, report: &Report, now: u64, boot_id: Option<&str>) {
        let old = self.sources.remove(source).unwrap_or_default();
        let mut items: Vec<ItemSeen> = Vec::new();
        for item in &report.items {
            // Items alike in name and installed version cannot be told
            // apart, so they share one clock.
            if items.iter().any(|seen| seen.is(item)) {
                continue;
            }
            let since = old
                .items
                .iter()
                .find(|seen| seen.is(item))
                .map_or(now, |seen| seen.since);
            items.push(ItemSeen {
                name: item.name.clone(),
                current: item.current.clone(),
                since,
            });
        }
        let reboot = report.reboot_required.then(|| match old.reboot {
            Some(seen) if !rebooted_since(&seen, boot_id) => seen,
            _ => RebootSeen {
                since: now,
                boot_id: boot_id.map(str::to_string),
            },
        });
        if !items.is_empty() || reboot.is_some() {
            self.sources
                .insert(source.to_string(), SourceSeen { items, reboot });
        }
    }

    /// Drop the records of sources `keep` says are gone. Returns whether
    /// anything was dropped.
    pub fn retain(&mut self, keep: impl Fn(&str) -> bool) -> bool {
        let before = self.sources.len();
        self.sources.retain(|id, _| keep(id));
        self.sources.len() != before
    }

    /// When this item of this source was first seen pending.
    pub fn item_since(&self, source: &str, item: &Item) -> Option<u64> {
        let items = &self.sources.get(source)?.items;
        items
            .iter()
            .find(|seen| seen.is(item))
            .map(|seen| seen.since)
    }

    /// When the item of this name was first seen, whatever its version.
    #[cfg(test)]
    pub fn named_since(&self, source: &str, name: &str) -> Option<u64> {
        let items = &self.sources.get(source)?.items;
        items
            .iter()
            .find(|seen| seen.name == name)
            .map(|seen| seen.since)
    }

    /// When this source was first seen needing a reboot.
    pub fn reboot_since(&self, source: &str) -> Option<u64> {
        Some(self.sources.get(source)?.reboot.as_ref()?.since)
    }
}

/// Whether the machine has booted since this was seen. Unknown boot ids
/// (no `/proc`, or a record from before they were kept) say no.
fn rebooted_since(seen: &RebootSeen, boot_id: Option<&str>) -> bool {
    matches!((seen.boot_id.as_deref(), boot_id), (Some(then), Some(now)) if then != now)
}

/// The current boot's id, if the kernel says.
pub fn boot_id() -> Option<String> {
    let id = std::fs::read_to_string(BOOT_ID).ok()?;
    let id = id.trim();
    (!id.is_empty()).then(|| id.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::report::Item;

    fn report(names: &[&str], reboot_required: bool) -> Report {
        Report {
            items: names
                .iter()
                .map(|n| Item {
                    name: n.to_string(),
                    current: None,
                    available: Some("1".into()),
                    severity: Default::default(),
                    detail: None,
                })
                .collect(),
            reboot_required,
            ..Report::default()
        }
    }

    #[test]
    fn first_sight_is_recorded_and_kept_while_pending() {
        let mut seen = Seen::default();
        seen.observe("brew", &report(&["git"], false), 100, None);
        assert_eq!(seen.named_since("brew", "git"), Some(100));
        seen.observe("brew", &report(&["git", "jq"], false), 200, None);
        assert_eq!(seen.named_since("brew", "git"), Some(100));
        assert_eq!(seen.named_since("brew", "jq"), Some(200));
        assert_eq!(seen.named_since("apt", "git"), None);
    }

    #[test]
    fn an_item_that_goes_away_and_returns_starts_again() {
        let mut seen = Seen::default();
        seen.observe("brew", &report(&["git", "jq"], false), 100, None);
        seen.observe("brew", &report(&["jq"], false), 200, None);
        assert_eq!(seen.named_since("brew", "git"), None);
        seen.observe("brew", &report(&["git", "jq"], false), 300, None);
        assert_eq!(seen.named_since("brew", "git"), Some(300));
        assert_eq!(seen.named_since("brew", "jq"), Some(100));
    }

    #[test]
    fn a_new_version_of_a_still_pending_item_keeps_its_clock() {
        let mut seen = Seen::default();
        seen.observe("flatpak", &report(&["org.example.App"], false), 100, None);
        let mut newer = report(&["org.example.App"], false);
        newer.items[0].available = Some("2".into());
        seen.observe("flatpak", &newer, 200, None);
        assert_eq!(seen.named_since("flatpak", "org.example.App"), Some(100));
    }

    /// One item, installed at `current`.
    fn at(name: &str, current: &str) -> Report {
        let mut report = report(&[name], false);
        report.items[0].current = Some(current.into());
        report
    }

    #[test]
    fn a_new_installed_version_starts_again() {
        // 1 installed, 2 on offer; then 2 installed (an update was applied)
        // but 3 is out already.
        let mut seen = Seen::default();
        seen.observe("dnf", &at("kernel", "1"), 100, None);
        seen.observe("dnf", &at("kernel", "1"), 200, None);
        assert_eq!(
            seen.item_since("dnf", &at("kernel", "1").items[0]),
            Some(100)
        );
        seen.observe("dnf", &at("kernel", "2"), 300, None);
        assert_eq!(
            seen.item_since("dnf", &at("kernel", "2").items[0]),
            Some(300)
        );
        assert_eq!(seen.item_since("dnf", &at("kernel", "1").items[0]), None);
    }

    #[test]
    fn items_of_one_name_have_a_clock_each_unless_alike() {
        let mut both = at("org.example.App", "1");
        both.items.extend(at("org.example.App", "2").items);
        let mut seen = Seen::default();
        seen.observe("flatpak", &at("org.example.App", "1"), 100, None);
        seen.observe("flatpak", &both, 200, None);
        assert_eq!(seen.item_since("flatpak", &both.items[0]), Some(100));
        assert_eq!(seen.item_since("flatpak", &both.items[1]), Some(200));
        // Alike in every way that is kept: one clock.
        let mut twins = report(&["a", "a"], false);
        seen.observe("brew", &report(&["a"], false), 100, None);
        seen.observe("brew", &twins, 200, None);
        twins.items.pop();
        assert_eq!(seen.item_since("brew", &twins.items[0]), Some(100));
        assert_eq!(seen.sources["brew"].items.len(), 1);
    }

    #[test]
    fn reboot_clock_runs_until_cleared_or_rebooted() {
        let mut seen = Seen::default();
        seen.observe("image", &report(&[], true), 100, Some("boot-1"));
        seen.observe("image", &report(&[], true), 200, Some("boot-1"));
        assert_eq!(seen.reboot_since("image"), Some(100));
        // Rebooted, and something newer is staged already.
        seen.observe("image", &report(&[], true), 300, Some("boot-2"));
        assert_eq!(seen.reboot_since("image"), Some(300));
        // No boot id to compare: keep the clock.
        seen.observe("image", &report(&[], true), 400, None);
        assert_eq!(seen.reboot_since("image"), Some(300));
        seen.observe("image", &report(&[], false), 500, Some("boot-2"));
        assert_eq!(seen.reboot_since("image"), None);
        seen.observe("image", &report(&[], true), 600, Some("boot-2"));
        assert_eq!(seen.reboot_since("image"), Some(600));
    }

    #[test]
    fn a_clean_source_leaves_no_record() {
        let mut seen = Seen::default();
        seen.observe("brew", &report(&["git"], true), 100, None);
        seen.observe("brew", &report(&[], false), 200, None);
        assert_eq!(seen, Seen::default());
    }

    #[test]
    fn retain_drops_gone_sources() {
        let mut seen = Seen::default();
        seen.observe("brew", &report(&["git"], false), 100, None);
        seen.observe("apt", &report(&["git"], false), 100, None);
        assert!(!seen.retain(|_| true));
        assert!(seen.retain(|id| id == "apt"));
        assert_eq!(seen.named_since("brew", "git"), None);
        assert_eq!(seen.named_since("apt", "git"), Some(100));
    }

    fn temp_cache(name: &str) -> (Cache, PathBuf) {
        let dir = std::env::temp_dir().join(format!("tazaa-seen-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        (Cache::at(&dir), dir)
    }

    #[test]
    fn round_trips_and_is_not_a_cache_entry() {
        let (cache, dir) = temp_cache("roundtrip");
        assert_eq!(Seen::load(&cache), Seen::default());
        let mut seen = Seen::default();
        seen.observe("image", &report(&["img"], true), 100, Some("b"));
        seen.save(&cache).unwrap();
        assert_eq!(Seen::load(&cache), seen);
        assert!(cache.read_all().is_empty());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn corrupt_or_foreign_files_read_as_empty() {
        let (cache, dir) = temp_cache("corrupt");
        std::fs::create_dir_all(&dir).unwrap();
        for junk in [
            "{\"sources\": {\"br",
            "not json",
            "[1, 2]",
            "{\"sources\": 3}",
        ] {
            std::fs::write(dir.join(FILE), junk).unwrap();
            assert_eq!(Seen::load(&cache), Seen::default(), "{junk}");
        }
        // A directory in its place is not opened.
        std::fs::remove_file(dir.join(FILE)).unwrap();
        std::fs::create_dir(dir.join(FILE)).unwrap();
        assert_eq!(Seen::load(&cache), Seen::default());
        std::fs::remove_dir_all(dir).unwrap();
    }
}
