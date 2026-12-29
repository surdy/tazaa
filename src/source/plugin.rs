//! External plugins: executables in `providers.d` next to the config file
//! that print a report as JSON. See `docs/plugins.md` for the contract.
//!
//! A plugin is the user's own program, run as the user, so it is trusted to
//! run; its output is not trusted to be well-formed or polite. Discovery
//! therefore refuses files another user could have changed, and parsing
//! strips control characters and caps sizes before anything reaches the
//! cache or a terminal.

use std::collections::BTreeMap;
use std::fs;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};

use anyhow::{Result, anyhow, bail};
use serde_json::{Map, Value};

use super::Source;
use crate::config::Config;
use crate::report::{Item, Report, Severity};

/// Where plugins live, next to the config file.
pub fn dir() -> Result<PathBuf> {
    let config = crate::config::path()?;
    Ok(config
        .parent()
        .expect("the config path has a directory")
        .join("providers.d"))
}

/// Longest stdout accepted from a plugin; a report this large is broken.
const MAX_OUTPUT: usize = 1024 * 1024;
/// Most items kept from one report; the rest are counted in a note.
const MAX_ITEMS: usize = 500;
/// Most notes kept from one report.
const MAX_NOTES: usize = 20;
/// Longest name, version, detail or hint kept, in characters.
const MAX_FIELD: usize = 200;
/// Longest note kept, in characters.
const MAX_NOTE: usize = 500;
/// Longest plugin id, which is also a file name.
const MAX_ID: usize = 64;

pub struct Plugin {
    /// Leaked once per process so the id fits [`Source::id`]'s `&'static str`.
    id: &'static str,
    path: String,
    /// `TAZAA_OPT_<KEY>` variables from the plugin's config table.
    env: Vec<(String, String)>,
}

impl Source for Plugin {
    fn id(&self) -> &'static str {
        self.id
    }

    /// Being installed is what makes a plugin apply.
    fn detect(&self) -> bool {
        true
    }

    fn check(&self) -> Result<Report> {
        let env: Vec<(&str, &str)> = self
            .env
            .iter()
            .map(|(k, v)| (k.as_str(), v.as_str()))
            .collect();
        // Run directly, never through a shell, under the refresh's deadline.
        // Its stderr becomes the message, which is printed and cached.
        let stdout = super::run_with_env(&self.path, &[], &env)
            .map_err(|e| anyhow!("{}", clean(&format!("{e:#}"), MAX_NOTE)))?;
        parse(&stdout)
    }
}

/// The plugins found, and why any other files in the directory were skipped.
#[derive(Default)]
pub struct Discovery {
    pub plugins: Vec<Plugin>,
    pub skipped: Skipped,
}

#[derive(Default)]
pub struct Skipped {
    /// One line per file (or the directory) that was not run, saying why.
    pub messages: Vec<String>,
    /// Ids of plugin files that were not run, so that their config tables are
    /// not mistaken for typos (which would stop every source).
    pub ids: Vec<String>,
}

/// Every runnable plugin in [`dir`], configured from its `[sources.<id>]`
/// table. `taken` are the built-in ids, which a plugin may not reuse.
pub fn discover(config: &Config, taken: &[&str]) -> Result<Discovery> {
    discover_in(&dir()?, config, taken, current_uid())
}

fn discover_in(dir: &Path, config: &Config, taken: &[&str], uid: u32) -> Result<Discovery> {
    let mut found = Discovery::default();
    let (Ok(meta), Ok(entries)) = (fs::metadata(dir), fs::read_dir(dir)) else {
        return Ok(found);
    };
    let mut names: Vec<_> = entries
        .filter_map(|e| e.ok())
        .map(|e| e.file_name())
        .collect();
    names.sort();
    let dir_problem = untrusted(&meta, uid);
    if let Some(reason) = &dir_problem {
        found.skipped.messages.push(format!(
            "plugins in {} skipped: the directory {reason}",
            clean(&dir.to_string_lossy(), MAX_NOTE)
        ));
    }

    // id -> paths claiming it, so every party to a collision is skipped.
    let mut candidates: BTreeMap<String, Vec<PathBuf>> = BTreeMap::new();
    for name in names {
        let path = dir.join(&name);
        // File names are untrusted text too.
        let shown = clean(&name.to_string_lossy(), MAX_FIELD);
        let mut skip = |reason: &str| {
            found
                .skipped
                .messages
                .push(format!("plugin {shown} skipped: {reason}"))
        };
        let Some(name) = name.to_str() else {
            skip("the name is not UTF-8");
            continue;
        };
        if name.starts_with('.') {
            skip("hidden");
            continue;
        }
        if is_backup(name) {
            skip("looks like a backup or leftover file");
            continue;
        }
        let Some(id) = id_for(name) else {
            skip(&format!(
                "the name must be lowercase letters, digits, `-` and `_` \
                 (at most {MAX_ID}), with one optional extension"
            ));
            continue;
        };
        if taken.contains(&id.as_str()) {
            skip(&format!("`{id}` is the name of a built-in source"));
            continue;
        }
        if dir_problem.is_some() {
            found.skipped.ids.push(id);
            continue;
        }
        // Follows a symlink: what runs is the target, so the target is checked.
        let problem = match fs::metadata(&path) {
            Err(err) => Some(err.to_string()),
            Ok(meta) if !meta.is_file() => Some("not a regular file".into()),
            Ok(meta) if meta.permissions().mode() & 0o111 == 0 => Some("not executable".into()),
            Ok(meta) => untrusted(&meta, uid).map(|reason| format!("the file {reason}")),
        };
        if let Some(problem) = problem {
            skip(&problem);
            found.skipped.ids.push(id);
            continue;
        }
        candidates.entry(id).or_default().push(path);
    }

    for (id, paths) in candidates {
        let path = match <[PathBuf; 1]>::try_from(paths) {
            Ok([path]) => path,
            Err(paths) => {
                let files: Vec<_> = paths
                    .iter()
                    .filter_map(|p| p.file_name())
                    .map(|n| n.to_string_lossy().into_owned())
                    .collect();
                found.skipped.messages.push(format!(
                    "plugins {} skipped: they share the id `{id}`",
                    files.join(", ")
                ));
                found.skipped.ids.push(id);
                continue;
            }
        };
        let env = options_env(config, &id)?;
        found.plugins.push(Plugin {
            id: Box::leak(id.into_boxed_str()),
            path: path.to_str().expect("checked UTF-8 above").to_string(),
            env,
        });
    }
    Ok(found)
}

/// Why a file or directory another user could have written must not be run.
fn untrusted(meta: &fs::Metadata, uid: u32) -> Option<String> {
    if meta.uid() != uid {
        Some("is not owned by you".into())
    } else if meta.mode() & 0o002 != 0 {
        Some("is writable by everyone".into())
    } else {
        None
    }
}

/// Leftovers of editors and package managers, never meant to run.
fn is_backup(name: &str) -> bool {
    const SUFFIXES: [&str; 9] = [
        "~", ".bak", ".old", ".orig", ".rej", ".swp", ".tmp", ".rpmnew", ".rpmsave",
    ];
    SUFFIXES.iter().any(|s| name.ends_with(s))
        || (name.starts_with('#') && name.ends_with('#'))
        || name.contains(".dpkg-")
}

/// The id for a file name: the name without one extension, restricted to a
/// charset that is safe as a file name and a TOML table name.
fn id_for(name: &str) -> Option<String> {
    let stem = match name.rsplit_once('.') {
        Some((stem, ext)) if !stem.is_empty() && !ext.is_empty() => stem,
        _ => name,
    };
    let valid = !stem.is_empty()
        && stem.len() <= MAX_ID
        && stem
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-' || c == '_');
    valid.then(|| stem.to_string())
}

/// The plugin's own keys of `[sources.<id>]`, as `TAZAA_OPT_<KEY>` variables:
/// key upper-cased with `-` as `_`; strings as they are, other values as JSON.
fn options_env(config: &Config, id: &str) -> Result<Vec<(String, String)>> {
    let Some(table) = config.sources.get(id) else {
        return Ok(Vec::new());
    };
    let mut env = Vec::new();
    for (key, value) in &table.options {
        if key.is_empty()
            || !key
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
        {
            bail!(
                "[sources.{id}] option `{key}` cannot be passed to a plugin: \
                 use letters, digits, `_` and `-`"
            );
        }
        let name = format!("TAZAA_OPT_{}", key.to_ascii_uppercase().replace('-', "_"));
        if env.iter().any(|(n, _)| *n == name) {
            bail!("[sources.{id}] has two options that both become {name}");
        }
        let value = match value {
            toml::Value::String(s) => s.clone(),
            other => serde_json::to_string(other)?,
        };
        env.push((name, value));
    }
    Ok(env)
}

/// A plugin's stdout as a report. Unknown fields are ignored so plugins can
/// be written against newer versions; a wrong type is an error naming the
/// field. Strings lose control characters and are capped, as are lists.
fn parse(stdout: &str) -> Result<Report> {
    if stdout.len() > MAX_OUTPUT {
        bail!("printed more than {} KiB", MAX_OUTPUT / 1024);
    }
    let value: Value =
        serde_json::from_str(stdout).map_err(|e| anyhow!("did not print a JSON report: {e}"))?;
    let Value::Object(top) = value else {
        bail!("did not print a JSON object");
    };
    let mut notes = Vec::new();
    let items = match field(&top, "items") {
        None => Vec::new(),
        Some(Value::Array(list)) => {
            if list.len() > MAX_ITEMS {
                notes.push(format!(
                    "{} more updates not shown: the plugin reported {}",
                    list.len() - MAX_ITEMS,
                    list.len()
                ));
            }
            list.iter()
                .take(MAX_ITEMS)
                .enumerate()
                .map(|(i, v)| item(v, i))
                .collect::<Result<_>>()?
        }
        Some(_) => bail!("`items` must be a list"),
    };
    let reboot_required = match field(&top, "reboot_required") {
        None => false,
        Some(Value::Bool(b)) => *b,
        Some(_) => bail!("`reboot_required` must be true or false"),
    };
    let apply_hint = text(&top, "apply_hint", "apply_hint", MAX_FIELD)?;
    let mut own_notes = match field(&top, "notes") {
        None => Vec::new(),
        Some(Value::Array(list)) => list
            .iter()
            .take(MAX_NOTES)
            .enumerate()
            .map(|(i, v)| match v {
                Value::String(s) => Ok(clean(s, MAX_NOTE)),
                _ => bail!("`notes[{i}]` must be a string"),
            })
            .collect::<Result<Vec<_>>>()?,
        Some(_) => bail!("`notes` must be a list of strings"),
    };
    own_notes.append(&mut notes);
    Ok(Report {
        items,
        reboot_required,
        apply_hint,
        notes: own_notes,
    })
}

fn item(value: &Value, index: usize) -> Result<Item> {
    let Value::Object(obj) = value else {
        bail!("`items[{index}]` must be an object");
    };
    let at = |key: &str| format!("items[{index}].{key}");
    let name = text(obj, "name", &at("name"), MAX_FIELD)?
        .filter(|n| !n.is_empty())
        .ok_or_else(|| anyhow!("`{}` is missing", at("name")))?;
    let severity = match field(obj, "severity") {
        None => Severity::Normal,
        Some(Value::String(s)) if s == "normal" => Severity::Normal,
        Some(Value::String(s)) if s == "critical" => Severity::Critical,
        Some(_) => bail!("`{}` must be \"normal\" or \"critical\"", at("severity")),
    };
    Ok(Item {
        name,
        current: text(obj, "current", &at("current"), MAX_FIELD)?,
        available: text(obj, "available", &at("available"), MAX_FIELD)?,
        severity,
        detail: text(obj, "detail", &at("detail"), MAX_FIELD)?,
    })
}

/// A field, with `null` meaning absent.
fn field<'a>(obj: &'a Map<String, Value>, key: &str) -> Option<&'a Value> {
    obj.get(key).filter(|v| !v.is_null())
}

fn text(obj: &Map<String, Value>, key: &str, shown: &str, max: usize) -> Result<Option<String>> {
    match field(obj, key) {
        None => Ok(None),
        Some(Value::String(s)) => Ok(Some(clean(s, max))),
        Some(_) => bail!("`{shown}` must be a string"),
    }
}

/// Without control characters (which could drive the terminal) and at most
/// `max` characters long.
fn clean(text: &str, max: usize) -> String {
    let text: String = text.chars().filter(|c| !c.is_control()).collect();
    let text = text.trim();
    if text.chars().count() <= max {
        return text.to_string();
    }
    let mut short: String = text.chars().take(max - 1).collect();
    short.push('…');
    short
}

fn current_uid() -> u32 {
    unsafe extern "C" {
        fn getuid() -> u32;
    }
    // SAFETY: getuid has no preconditions and cannot fail.
    unsafe { getuid() }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ids_from_file_names() {
        assert_eq!(id_for("rustup.sh").as_deref(), Some("rustup"));
        assert_eq!(id_for("npm-global").as_deref(), Some("npm-global"));
        assert_eq!(id_for("my_tool.py").as_deref(), Some("my_tool"));
        for bad in ["Rustup.sh", "a.b.sh", "with space", "x.", "ünï", ""] {
            assert_eq!(id_for(bad), None, "{bad}");
        }
        assert_eq!(id_for(&"a".repeat(65)), None);
    }

    #[test]
    fn backups_are_recognised() {
        for name in ["x~", "#x#", "x.bak", "x.swp", "x.dpkg-old", "x.rpmnew"] {
            assert!(is_backup(name), "{name}");
        }
        assert!(!is_backup("rustup.sh"));
    }

    #[test]
    fn parses_a_full_report_and_ignores_unknown_fields() {
        let report = parse(
            r#"{"items":[{"name":"stable","current":"1.0","available":"1.1",
                "severity":"critical","detail":"toolchain","future":1}],
               "reboot_required":true,"apply_hint":"rustup update",
               "notes":["hello"],"schema_next":{"x":1}}"#,
        )
        .unwrap();
        assert_eq!(
            report,
            Report {
                items: vec![Item {
                    name: "stable".into(),
                    current: Some("1.0".into()),
                    available: Some("1.1".into()),
                    severity: Severity::Critical,
                    detail: Some("toolchain".into()),
                }],
                reboot_required: true,
                apply_hint: Some("rustup update".into()),
                notes: vec!["hello".into()],
            }
        );
        assert_eq!(parse("{}").unwrap(), Report::default());
        assert_eq!(
            parse(r#"{"items":[{"name":"x","current":null}],"apply_hint":null}"#)
                .unwrap()
                .items[0]
                .current,
            None
        );
    }

    #[test]
    fn wrong_types_name_the_field() {
        for (json, expected) in [
            (r#"{"items":{}}"#, "`items`"),
            (r#"{"items":[{"name":1}]}"#, "`items[0].name`"),
            (r#"{"items":[{}]}"#, "`items[0].name` is missing"),
            (
                r#"{"items":[{"name":"a"},{"name":"b","severity":"high"}]}"#,
                "`items[1].severity`",
            ),
            (
                r#"{"items":[{"name":"a","detail":[]}]}"#,
                "`items[0].detail`",
            ),
            (r#"{"reboot_required":"yes"}"#, "`reboot_required`"),
            (r#"{"notes":["a",2]}"#, "`notes[1]`"),
            (r#"{"apply_hint":3}"#, "`apply_hint`"),
            ("[]", "JSON object"),
            ("not json", "did not print a JSON report"),
            ("", "did not print a JSON report"),
        ] {
            let err = format!("{:#}", parse(json).unwrap_err());
            assert!(err.contains(expected), "{json}: {err}");
        }
    }

    #[test]
    fn strips_control_characters_and_caps_sizes() {
        let evil = "\u{1b}]0;pwned\u{7}\u{1b}[2Jname\r\n";
        let items: Vec<String> = (0..MAX_ITEMS + 5)
            .map(|_| format!(r#"{{"name":{}}}"#, serde_json::to_string(evil).unwrap()))
            .collect();
        let json = format!(
            r#"{{"items":[{}],"notes":[{}],"apply_hint":"{}"}}"#,
            items.join(","),
            vec![r#""n""#; 50].join(","),
            "x".repeat(1000)
        );
        let report = parse(&json).unwrap();
        assert_eq!(report.items.len(), MAX_ITEMS);
        assert_eq!(report.items[0].name, "]0;pwned[2Jname");
        assert_eq!(report.apply_hint.unwrap().chars().count(), MAX_FIELD);
        assert_eq!(report.notes.len(), MAX_NOTES + 1);
        assert!(report.notes.last().unwrap().contains("5 more updates"));
        assert!(format!("{:#}", parse(&" ".repeat(MAX_OUTPUT + 1)).unwrap_err()).contains("KiB"));
    }

    #[test]
    fn options_become_environment_variables() {
        let config: Config = toml::from_str(
            r#"
            [sources.mine]
            interval = "1h"
            channel = "beta"
            max-age = 3
            flags = ["a", "b"]
            "#,
        )
        .unwrap();
        let mut env = options_env(&config, "mine").unwrap();
        env.sort();
        assert_eq!(
            env,
            vec![
                ("TAZAA_OPT_CHANNEL".into(), "beta".into()),
                ("TAZAA_OPT_FLAGS".into(), r#"["a","b"]"#.into()),
                ("TAZAA_OPT_MAX_AGE".into(), "3".into()),
            ]
        );
        assert!(options_env(&config, "absent").unwrap().is_empty());
        let clash: Config = toml::from_str("[sources.mine]\na-b = 1\na_b = 2\n").unwrap();
        assert!(options_env(&clash, "mine").is_err());
        let dotted: Config = toml::from_str("[sources.mine]\n\"a.b\" = 1\n").unwrap();
        assert!(options_env(&dotted, "mine").is_err());
    }

    #[test]
    fn untrusted_directory_and_files_are_skipped() {
        let dir = std::env::temp_dir().join(format!("tazaa-plugin-unit-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let write = |name: &str, mode: u32| {
            let path = dir.join(name);
            fs::write(&path, "#!/bin/sh\necho '{}'\n").unwrap();
            fs::set_permissions(&path, fs::Permissions::from_mode(mode)).unwrap();
        };
        write("good.sh", 0o755);
        write("open.sh", 0o757);
        write("plain.sh", 0o644);
        write("flatpak", 0o755);
        write("twin.sh", 0o755);
        write("twin.py", 0o755);
        write("good.sh~", 0o755);
        write(".hidden", 0o755);
        let config = Config::default();
        let uid = current_uid();

        let found = discover_in(&dir, &config, &["flatpak"], uid).unwrap();
        let ids: Vec<_> = found.plugins.iter().map(|p| p.id).collect();
        assert_eq!(ids, ["good"]);
        let skipped = found.skipped.messages.join("\n");
        for expected in [
            "open.sh skipped: the file is writable by everyone",
            "plain.sh skipped: not executable",
            "flatpak skipped: `flatpak` is the name of a built-in source",
            "twin.py, twin.sh skipped: they share the id `twin`",
        ] {
            assert!(skipped.contains(expected), "{skipped}");
        }
        assert!(skipped.contains(".hidden skipped: hidden"), "{skipped}");
        assert!(
            skipped.contains("good.sh~ skipped: looks like a backup"),
            "{skipped}"
        );
        let mut reserved = found.skipped.ids.clone();
        reserved.sort();
        assert_eq!(reserved, ["open", "plain", "twin"]);

        // Someone else's files are not run.
        let found = discover_in(&dir, &config, &[], uid + 1).unwrap();
        assert!(found.plugins.is_empty());
        assert!(
            found
                .skipped
                .messages
                .join("\n")
                .contains("is not owned by you")
        );

        fs::set_permissions(&dir, fs::Permissions::from_mode(0o777)).unwrap();
        let found = discover_in(&dir, &config, &[], uid).unwrap();
        assert!(found.plugins.is_empty());
        assert!(found.skipped.messages[0].contains("the directory is writable by everyone"));
        assert!(found.skipped.ids.contains(&"good".to_string()));
        fs::remove_dir_all(dir).unwrap();
    }
}
