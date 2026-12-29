//! The user's config file: which sources run, how often, and for how long.
//!
//! It lives at `$XDG_CONFIG_HOME/tazaa/config.toml`, falling back to
//! `~/.config/tazaa/config.toml`. Every key is optional and a missing file
//! means "all defaults": every source is auto-detected.
//!
//! ```toml
//! [sources.flatpak]
//! enabled = "auto"   # true, false, or "auto" (the default: run if detected)
//! interval = "6h"    # re-check at most this often ("90s", "30m", "1d", "1h30m")
//! timeout = "2m"     # stop a check that takes longer than this
//!
//! [sources.brew]
//! update_first = true  # any other key is an option of the source itself
//! ```
//!
//! # How a source picks up its own options
//!
//! Keys in `[sources.<id>]` other than `enabled`, `interval` and `timeout`
//! belong to the source, so this module never needs to know them. A source
//! with options derives `Default` and `Deserialize`, marks itself
//! `#[serde(default, deny_unknown_fields)]` so a typo is reported rather than
//! ignored, and is listed in `source::all()` as `configured::<MySource>(config)?`.
//! Each public field is then an option with the same name in the file. A
//! source without options does the same with an empty braced struct.
//!
//! # Rules for what is critical
//!
//! ```toml
//! [rules]
//! watchlist = ["openssl*", "kernel*", "brew:git", "flatpak:org.mozilla.firefox"]
//! pending_longer_than = "14d"
//! reboot_pending_longer_than = "3d"
//! ```
//!
//! Names on the watchlist are critical whenever they have a pending update,
//! in any source or, with a `<source>:` prefix, in that source only. An
//! update pending longer than `pending_longer_than`, and a reboot needed for
//! longer than `reboot_pending_longer_than`, are critical too; both are off
//! unless set. Rules are applied when the cache is read, so a change needs
//! no refresh. See [`crate::rules`] for how entries are matched and how long
//! something has been pending is measured.
//!
//! # Readers that must never fail
//!
//! Only `status` and `refresh` load the config, and they fail loudly when it
//! is invalid. Cache-only readers (the shell banner) must not depend on it:
//! [`crate::cache::Cache::read_all`] needs no config at all, and
//! [`load_lenient`] gives such a reader the config when it is valid and the
//! defaults otherwise, without printing anything.

use std::collections::BTreeMap;
use std::fmt;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use serde::Deserialize;
use serde::de::{self, DeserializeOwned, Deserializer, Visitor};

/// How often a source is re-checked unless it says otherwise.
pub const DEFAULT_INTERVAL: Duration = Duration::from_secs(6 * 3600);
/// How long a check may run unless the source says otherwise.
pub const DEFAULT_TIMEOUT: Duration = Duration::from_secs(120);

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    #[serde(default)]
    pub sources: BTreeMap<String, SourceConfig>,
    /// The `[rules]` table; see [`crate::rules`].
    #[serde(default)]
    pub rules: crate::rules::Rules,
    /// Where this was read from, for error messages.
    #[serde(skip)]
    path: Option<PathBuf>,
}

/// One `[sources.<id>]` table.
#[derive(Debug, Default, Deserialize)]
pub struct SourceConfig {
    #[serde(default)]
    pub enabled: Enabled,
    #[serde(default, deserialize_with = "optional_duration")]
    pub interval: Option<Duration>,
    #[serde(default, deserialize_with = "optional_duration")]
    pub timeout: Option<Duration>,
    /// Everything else: the source's own options.
    #[serde(flatten)]
    pub options: toml::Table,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Enabled {
    /// Run the source if it detects that it applies to this machine.
    #[default]
    Auto,
    /// Run it without detecting; a missing tool shows up as a failed check.
    Always,
    /// Never run or show it.
    Never,
}

/// The common settings of one source, with defaults filled in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Settings {
    pub enabled: Enabled,
    pub interval: Duration,
    pub timeout: Duration,
}

/// `$XDG_CONFIG_HOME/tazaa/config.toml`, falling back to
/// `~/.config/tazaa/config.toml`.
pub fn path() -> Result<PathBuf> {
    let base = match std::env::var_os("XDG_CONFIG_HOME").filter(|v| !v.is_empty()) {
        Some(dir) => PathBuf::from(dir),
        None => PathBuf::from(std::env::var_os("HOME").context("HOME is not set")?).join(".config"),
    };
    Ok(base.join("tazaa").join("config.toml"))
}

/// Read the config file; a missing file is the default config.
pub fn load() -> Result<Config> {
    load_from(&path()?)
}

/// The config if it is present and valid, the defaults otherwise. Never
/// fails and never prints, so it is safe in a shell startup path.
pub fn load_lenient() -> Config {
    load().unwrap_or_default()
}

pub fn load_from(path: &Path) -> Result<Config> {
    let text = match std::fs::read_to_string(path) {
        Ok(text) => text,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(Config::default()),
        Err(err) => return Err(err).with_context(|| format!("reading {}", path.display())),
    };
    let mut config = parse(&text).with_context(|| invalid(Some(path)))?;
    config.path = Some(path.to_path_buf());
    Ok(config)
}

fn parse(text: &str) -> Result<Config> {
    let config: Config =
        toml::from_str(text).map_err(|e| anyhow!("{}", e.to_string().trim_end()))?;
    for (id, source) in &config.sources {
        if source.timeout == Some(Duration::ZERO) {
            bail!("[sources.{id}] timeout must be greater than zero");
        }
    }
    for (key, value) in [
        ("pending_longer_than", config.rules.pending_longer_than),
        (
            "reboot_pending_longer_than",
            config.rules.reboot_pending_longer_than,
        ),
    ] {
        if value == Some(Duration::ZERO) {
            bail!("[rules] {key} must be greater than zero");
        }
    }
    Ok(config)
}

fn invalid(path: Option<&Path>) -> String {
    match path {
        Some(path) => format!("invalid config file {}", path.display()),
        None => "invalid config".to_string(),
    }
}

impl Config {
    /// The common settings for a source, given its own defaults.
    pub fn settings(&self, id: &str, interval: Duration, timeout: Duration) -> Settings {
        let source = self.sources.get(id);
        Settings {
            enabled: source.map_or(Enabled::Auto, |s| s.enabled),
            interval: source.and_then(|s| s.interval).unwrap_or(interval),
            timeout: source.and_then(|s| s.timeout).unwrap_or(timeout),
        }
    }

    /// Whether a source's results should be shown at all.
    pub fn shows(&self, id: &str) -> bool {
        self.sources
            .get(id)
            .is_none_or(|s| s.enabled != Enabled::Never)
    }

    /// A source built from the extra keys of its table; see the module docs.
    pub fn options<S: Default + DeserializeOwned>(&self, id: &str) -> Result<S> {
        let Some(source) = self.sources.get(id) else {
            return Ok(S::default());
        };
        toml::Value::Table(source.options.clone())
            .try_into()
            .map_err(|e| anyhow!("[sources.{id}] {}", e.to_string().trim_end()))
            .with_context(|| invalid(self.path.as_deref()))
    }

    /// Reject tables for sources that do not exist, so a misspelt name is not
    /// silently ignored.
    pub fn check_known(&self, known: &[&str]) -> Result<()> {
        for id in self.sources.keys() {
            if !known.contains(&id.as_str()) {
                return Err(anyhow!(
                    "[sources.{id}] is not a known source (known: {})",
                    known.join(", ")
                ))
                .with_context(|| invalid(self.path.as_deref()));
            }
        }
        for (id, entry) in self.rules.sources() {
            if !known.contains(&id) {
                return Err(anyhow!(
                    "[rules] watchlist entry {entry:?}: {id:?} is not a known source (known: {})",
                    known.join(", ")
                ))
                .with_context(|| invalid(self.path.as_deref()));
            }
        }
        Ok(())
    }
}

impl<'de> Deserialize<'de> for Enabled {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct EnabledVisitor;
        impl Visitor<'_> for EnabledVisitor {
            type Value = Enabled;
            fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
                f.write_str(r#"true, false or "auto""#)
            }
            fn visit_bool<E: de::Error>(self, v: bool) -> Result<Enabled, E> {
                Ok(if v { Enabled::Always } else { Enabled::Never })
            }
            fn visit_str<E: de::Error>(self, v: &str) -> Result<Enabled, E> {
                match v {
                    "auto" => Ok(Enabled::Auto),
                    _ => Err(E::invalid_value(de::Unexpected::Str(v), &self)),
                }
            }
        }
        deserializer.deserialize_any(EnabledVisitor)
    }
}

pub(crate) fn optional_duration<'de, D: Deserializer<'de>>(
    d: D,
) -> Result<Option<Duration>, D::Error> {
    duration(d).map(Some)
}

/// A duration option, for a source's own fields:
/// `#[serde(deserialize_with = "crate::config::duration")]`.
pub fn duration<'de, D: Deserializer<'de>>(d: D) -> Result<Duration, D::Error> {
    struct DurationVisitor;
    impl Visitor<'_> for DurationVisitor {
        type Value = Duration;
        fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
            f.write_str(r#"a duration such as "90s", "30m", "6h" or "1d", or a number of seconds"#)
        }
        fn visit_i64<E: de::Error>(self, v: i64) -> Result<Duration, E> {
            u64::try_from(v)
                .map(Duration::from_secs)
                .map_err(|_| E::invalid_value(de::Unexpected::Signed(v), &self))
        }
        fn visit_u64<E: de::Error>(self, v: u64) -> Result<Duration, E> {
            Ok(Duration::from_secs(v))
        }
        fn visit_str<E: de::Error>(self, v: &str) -> Result<Duration, E> {
            parse_duration(v).ok_or_else(|| E::invalid_value(de::Unexpected::Str(v), &self))
        }
    }
    d.deserialize_any(DurationVisitor)
}

/// `"90s"`, `"30m"`, `"6h"`, `"1d"`, `"1w"`, or several together (`"1h30m"`).
pub fn parse_duration(text: &str) -> Option<Duration> {
    let text = text.trim();
    if text.is_empty() {
        return None;
    }
    let mut total: u64 = 0;
    let mut rest = text;
    while !rest.is_empty() {
        let digits = rest
            .find(|c: char| !c.is_ascii_digit())
            .unwrap_or(rest.len());
        if digits == 0 {
            return None;
        }
        let number: u64 = rest[..digits].parse().ok()?;
        let unit = rest[digits..].chars().next()?;
        let scale = match unit {
            's' => 1,
            'm' => 60,
            'h' => 3600,
            'd' => 86_400,
            'w' => 7 * 86_400,
            _ => return None,
        };
        total = total.checked_add(number.checked_mul(scale)?)?;
        rest = rest[digits + 1..].trim_start();
    }
    Some(Duration::from_secs(total))
}

/// The inverse of [`parse_duration`], in the largest whole unit.
pub fn human(duration: Duration) -> String {
    let secs = duration.as_secs();
    match secs {
        0 => format!("{}ms", duration.as_millis()),
        _ if secs.is_multiple_of(86_400) => format!("{}d", secs / 86_400),
        _ if secs.is_multiple_of(3600) => format!("{}h", secs / 3600),
        _ if secs.is_multiple_of(60) => format!("{}m", secs / 60),
        _ => format!("{secs}s"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const HOUR: Duration = Duration::from_secs(3600);

    #[test]
    fn empty_file_is_all_defaults() {
        let config = parse("").unwrap();
        assert_eq!(
            config.settings("flatpak", DEFAULT_INTERVAL, DEFAULT_TIMEOUT),
            Settings {
                enabled: Enabled::Auto,
                interval: DEFAULT_INTERVAL,
                timeout: DEFAULT_TIMEOUT,
            }
        );
        assert!(config.shows("flatpak"));
    }

    #[test]
    fn reads_common_settings() {
        let config = parse(
            r#"
            [sources.flatpak]
            enabled = false
            interval = "1h30m"
            timeout = 45

            [sources.brew]
            enabled = "auto"
            "#,
        )
        .unwrap();
        let flatpak = config.settings("flatpak", DEFAULT_INTERVAL, DEFAULT_TIMEOUT);
        assert_eq!(flatpak.enabled, Enabled::Never);
        assert_eq!(flatpak.interval, Duration::from_secs(5400));
        assert_eq!(flatpak.timeout, Duration::from_secs(45));
        assert!(!config.shows("flatpak"));
        // A source's own default interval applies when the file has none.
        assert_eq!(
            config.settings("brew", 24 * HOUR, DEFAULT_TIMEOUT).interval,
            24 * HOUR
        );
    }

    #[derive(Debug, Default, Deserialize, PartialEq)]
    #[serde(default, deny_unknown_fields)]
    struct Fake {
        update_first: bool,
        stale_after: u64,
    }

    #[test]
    fn hands_extra_keys_to_the_source() {
        let config = parse(
            r#"
            [sources.fake]
            interval = "2h"
            update_first = true
            "#,
        )
        .unwrap();
        assert_eq!(
            config.options::<Fake>("fake").unwrap(),
            Fake {
                update_first: true,
                stale_after: 0
            }
        );
        assert_eq!(config.options::<Fake>("absent").unwrap(), Fake::default());
    }

    #[test]
    fn unknown_source_option_names_the_key() {
        let config = parse("[sources.fake]\nupdate_frist = true\n").unwrap();
        let err = format!("{:#}", config.options::<Fake>("fake").unwrap_err());
        assert!(err.contains("[sources.fake]"), "{err}");
        assert!(err.contains("update_frist"), "{err}");
    }

    #[test]
    fn bad_values_are_explained_with_their_line() {
        for (text, expected) in [
            ("[sources.flatpak]\n\ninterval = \"soon\"\n", "line 3"),
            (
                "[sources.flatpak]\nenabled = \"yes\"\n",
                r#"true, false or "auto""#,
            ),
            ("[sources.flatpak]\ntimeout = \"0s\"\n", "greater than zero"),
            ("[sorces.flatpak]\n", "sorces"),
            ("[sources.flatpak\n", "line 1"),
        ] {
            let err = format!("{:#}", parse(text).unwrap_err());
            assert!(err.contains(expected), "{text:?} gave: {err}");
        }
    }

    #[test]
    fn unknown_source_table_is_rejected() {
        let config = parse("[sources.flatpack]\n").unwrap();
        let err = format!("{:#}", config.check_known(&["flatpak"]).unwrap_err());
        assert!(err.contains("flatpack"), "{err}");
        assert!(config.check_known(&["flatpack"]).is_ok());
    }

    #[test]
    fn reads_the_watchlist() {
        let config = parse("[rules]\nwatchlist = [\"openssl*\", \"brew:git\"]\n").unwrap();
        assert_eq!(config.rules.watchlist.len(), 2);
        assert!(config.check_known(&["brew"]).is_ok());
        let err = format!("{:#}", config.check_known(&["apt"]).unwrap_err());
        assert!(err.contains(r#""brew:git""#), "{err}");
        assert!(err.contains("not a known source (known: apt)"), "{err}");
    }

    #[test]
    fn reads_the_age_rules() {
        let config =
            parse("[rules]\npending_longer_than = \"14d\"\nreboot_pending_longer_than = \"36h\"\n")
                .unwrap();
        assert_eq!(config.rules.pending_longer_than, Some(14 * 24 * HOUR));
        assert_eq!(config.rules.reboot_pending_longer_than, Some(36 * HOUR));
        let config = parse("[rules]\n").unwrap();
        assert_eq!(config.rules.pending_longer_than, None);
        assert_eq!(config.rules.reboot_pending_longer_than, None);
        assert!(!config.rules.need_ages());
    }

    #[test]
    fn bad_rules_are_explained_with_their_line() {
        for (text, expected) in [
            ("[rules]\n\nwatchlist = [\"brew:\"]\n", "line 3"),
            ("[rules]\nwatchlist = [\"brew:\"]\n", "no pattern after ':'"),
            ("[rules]\nwatchlist = [\"\"]\n", "must not be empty"),
            ("[rules]\nwatchlist = \"git\"\n", "sequence"),
            ("[rules]\nwatchlist = [1]\n", "string"),
            ("[rules]\nwatchlst = []\n", "watchlst"),
            ("[rules]\n\npending_longer_than = \"2 weeks\"\n", "line 3"),
            (
                "[rules]\npending_longer_than = \"0d\"\n",
                "greater than zero",
            ),
            (
                "[rules]\nreboot_pending_longer_than = \"0s\"\n",
                "reboot_pending_longer_than must be greater than zero",
            ),
            ("[rules]\npending_longer = \"14d\"\n", "pending_longer"),
        ] {
            let err = format!("{:#}", parse(text).unwrap_err());
            assert!(err.contains(expected), "{text:?} gave: {err}");
        }
    }

    #[test]
    fn durations() {
        assert_eq!(parse_duration("90s"), Some(Duration::from_secs(90)));
        assert_eq!(parse_duration("6h"), Some(6 * HOUR));
        assert_eq!(parse_duration("1d"), Some(24 * HOUR));
        assert_eq!(parse_duration("1h 30m"), Some(Duration::from_secs(5400)));
        assert_eq!(parse_duration("0s"), Some(Duration::ZERO));
        for bad in ["", "6", "h", "6x", "-1h", "1.5h"] {
            assert_eq!(parse_duration(bad), None, "{bad}");
        }
        assert_eq!(human(Duration::from_secs(90)), "90s");
        assert_eq!(human(Duration::from_secs(120)), "2m");
        assert_eq!(human(6 * HOUR), "6h");
        assert_eq!(human(Duration::from_millis(300)), "300ms");
    }
}
