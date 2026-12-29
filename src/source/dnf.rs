//! Package upgrades on dnf-based distributions (Fedora, RHEL and its
//! rebuilds), for both dnf4 and dnf5, checked without root.
//!
//! dnf exists on image-based Fedora (Atomic desktops, CoreOS) too, but there
//! the system is updated as a whole image and `dnf check-upgrade` describes a
//! package set nobody will ever install, so the source stays out of the way
//! unless forced.
//!
//! "Reboot needed" means installed updates are waiting for a reboot, which
//! dnf's own `needs-restarting` check reports; a pending kernel upgrade only
//! says in its detail that it will need one.

use std::cmp::Ordering;
use std::collections::{HashMap, HashSet};

use anyhow::{Context, Result};
use serde::Deserialize;

use super::{Source, find_program, is_image_based, run, run_accepting, run_allowing};
use crate::report::{Item, Report, Severity};

/// Options come from `[sources.dnf]` in the config file.
#[derive(Debug, Clone, Default, serde::Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Dnf {
    /// Check even on an image-based system, where dnf is not how the
    /// system updates.
    pub force_on_image_based: bool,
}

/// Packages whose upgrade only takes effect after a reboot.
const KERNEL_PACKAGES: [&str; 2] = ["kernel", "kernel-core"];

/// `needs-restarting` exits 1 when a reboot is required and 0 when not; 1
/// is also dnf4's exit code for an unknown command (plugin not installed)
/// and for errors, so the output decides, not the code alone.
const NEEDS_RESTARTING_OK: [i32; 2] = [0, 1];

/// `dnf check-upgrade` exits 100 when upgrades are pending and 0 when not.
const CHECK_UPGRADE_OK: [i32; 2] = [0, 100];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Generation {
    Dnf4,
    Dnf5,
}

impl Dnf {
    /// Which dnf to talk to. Fedora 41+ ships dnf5 under both names; where
    /// only `dnf` exists it is dnf4 (RHEL 9 and its rebuilds, older Fedora).
    fn generation() -> Option<Generation> {
        if find_program("dnf5").is_some() {
            Some(Generation::Dnf5)
        } else if find_program("dnf").is_some() {
            Some(Generation::Dnf4)
        } else {
            None
        }
    }
}

/// Whether the source should run, given what the machine looks like.
fn applies(has_dnf: bool, image_based: bool, force_on_image_based: bool) -> bool {
    has_dnf && (!image_based || force_on_image_based)
}

impl Source for Dnf {
    fn id(&self) -> &'static str {
        "dnf"
    }

    fn detect(&self) -> bool {
        applies(
            Self::generation().is_some(),
            is_image_based(),
            self.force_on_image_based,
        )
    }

    fn check(&self) -> Result<Report> {
        let generation = Self::generation().context("dnf is no longer on PATH")?;
        let (upgrades, advisories) = match generation {
            Generation::Dnf5 => (dnf5_upgrades()?, dnf5_advisories()?),
            Generation::Dnf4 => {
                let (_, out) = run_accepting("dnf", &["check-upgrade"], &CHECK_UPGRADE_OK)?;
                let info = run("dnf", &["updateinfo", "list", "--updates", "--security"])?;
                (parse_check_upgrade(&out), parse_dnf4_updateinfo(&info))
            }
        };
        let installed = installed_versions(&upgrades)?;
        let mut report = report(&upgrades, &advisories, &installed);
        match reboot_check(generation) {
            RebootCheck::Clear => {}
            RebootCheck::Pending(packages) => {
                report.reboot_required = true;
                if !packages.is_empty() {
                    report
                        .notes
                        .push(format!("updated since boot: {}", packages.join(", ")));
                }
            }
            RebootCheck::Unavailable => report.notes.push(NO_PLUGIN_NOTE.into()),
            // In the `; run \`...\`` form, so `tazaa doctor` lists it too.
            RebootCheck::Failed(reason) => {
                let (program, args) = restarting_command(generation);
                report.notes.push(format!(
                    "reboot state unknown: needs-restarting failed: {reason}; \
                     run `{program} {}` to see why",
                    args.join(" ")
                ));
            }
        }
        Ok(report)
    }
}

/// Said when dnf4 has no `needs-restarting`. The `; run \`...\`` form makes
/// `tazaa doctor` list it with the command as its fix.
const NO_PLUGIN_NOTE: &str = "reboot state unknown: needs-restarting is not installed; \
     run `sudo dnf install dnf-plugins-core` to check for a pending reboot";

/// What `needs-restarting` said about a pending reboot.
#[derive(Debug, Clone, PartialEq, Eq)]
enum RebootCheck {
    /// Nothing updated since boot.
    Clear,
    /// Core packages (kernel, glibc, systemd, ...) were updated since boot;
    /// their names, when listed.
    Pending(Vec<String>),
    /// dnf4 without dnf-plugins-core: there is no such command.
    Unavailable,
    /// The check ran and failed; the reason, in one line.
    Failed(String),
}

/// Ask dnf whether core packages were updated since boot. dnf4 needs `-r`
/// (from dnf-plugins-core); dnf5 has the command built in, where plain
/// `needs-restarting` is the reboot hint and `-r` is a no-op only some
/// releases accept. A missing plugin or a failed check never fails the
/// source or claims a reboot; it only adds a note.
fn reboot_check(generation: Generation) -> RebootCheck {
    let (program, args) = restarting_command(generation);
    match run_allowing(program, args, &NEEDS_RESTARTING_OK) {
        Ok(finished) => parse_needs_restarting(finished.code, &finished.stdout, &finished.stderr),
        Err(err) => RebootCheck::Failed(format!("{err:#}")),
    }
}

/// The reboot check's program and arguments.
fn restarting_command(generation: Generation) -> (&'static str, &'static [&'static str]) {
    match generation {
        Generation::Dnf5 => ("dnf5", &["needs-restarting"]),
        Generation::Dnf4 => ("dnf", &["needs-restarting", "-r"]),
    }
}

/// Read `needs-restarting` (identical text on dnf4 and dnf5). Exit 0 is no
/// reboot. Exit 1 is three different things: "Reboot is required" on
/// stdout, listing the updated core packages as `  * name` lines; dnf4's
/// "No such command: needs-restarting" on stderr when the plugin is not
/// installed; or any other error (an unreadable rpm database, an unwritable
/// home for dnf5), whose last stderr line is the most specific (dnf5 prints
/// repository progress there first).
fn parse_needs_restarting(code: i32, stdout: &str, stderr: &str) -> RebootCheck {
    if code == 0 {
        return RebootCheck::Clear;
    }
    if stdout.contains("Reboot is required") {
        return RebootCheck::Pending(
            stdout
                .lines()
                .filter_map(|line| line.trim_start().strip_prefix("* "))
                .map(|name| name.trim().to_string())
                .filter(|name| !name.is_empty())
                .collect(),
        );
    }
    if stderr.contains("No such command: needs-restarting") {
        return RebootCheck::Unavailable;
    }
    let reason = stderr
        .lines()
        .rev()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .unwrap_or("no output");
    RebootCheck::Failed(format!("exit {code}: {reason}"))
}

/// Prefer dnf5's JSON; fall back to its text output on releases whose
/// `check-upgrade` predates `--json`.
fn dnf5_upgrades() -> Result<Vec<Upgrade>> {
    match run_accepting("dnf5", &["check-upgrade", "--json"], &CHECK_UPGRADE_OK)
        .and_then(|(_, out)| parse_dnf5_check_upgrade_json(&out))
    {
        Ok(upgrades) => Ok(upgrades),
        Err(_) => {
            let (_, out) = run_accepting("dnf5", &["check-upgrade"], &CHECK_UPGRADE_OK)?;
            Ok(parse_check_upgrade(&out))
        }
    }
}

fn dnf5_advisories() -> Result<Vec<Advisory>> {
    let args = ["advisory", "list", "--updates", "--security"];
    let json = [&args[..], &["--json"]].concat();
    match run("dnf5", &json).and_then(|out| parse_dnf5_advisories_json(&out)) {
        Ok(advisories) => Ok(advisories),
        Err(_) => Ok(parse_dnf5_advisories_text(&run("dnf5", &args)?)),
    }
}

/// One installed package, `name.arch` → newest installed EVR. Several
/// versions of a package (kernels) can be installed at once.
fn installed_versions(upgrades: &[Upgrade]) -> Result<HashMap<String, String>> {
    if upgrades.is_empty() || find_program("rpm").is_none() {
        return Ok(HashMap::new());
    }
    let mut names: Vec<&str> = upgrades.iter().map(|u| u.name.as_str()).collect();
    names.sort_unstable();
    names.dedup();
    let mut args = vec![
        "-q",
        "--qf",
        "%{NAME}.%{ARCH} %{EPOCH}:%{VERSION}-%{RELEASE}\\n",
    ];
    args.extend(names);
    // rpm exits non-zero if any name is not installed (e.g. an obsoleter),
    // while still printing the rest.
    let (_, out) = run_accepting("rpm", &args, &[0, 1])?;
    Ok(parse_rpm_query(&out))
}

/// A pending upgrade, as dnf lists it.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Upgrade {
    name: String,
    arch: String,
    /// `[epoch:]version-release`, epoch only when non-zero.
    evr: String,
    /// For a package that replaces a differently named installed one
    /// (dnf's "Obsoleting packages"): that package's name and EVR.
    replaces: Option<(String, String)>,
}

impl Upgrade {
    fn new(name: &str, arch: &str, evr: &str) -> Self {
        Self {
            name: name.to_string(),
            arch: arch.to_string(),
            evr: evr.to_string(),
            replaces: None,
        }
    }

    fn key(&self) -> String {
        format!("{}.{}", self.name, self.arch)
    }
}

/// Add a package from the obsoleting section. Such a package may also be an
/// ordinary upgrade already listed; it is only new when it replaces
/// something under another name.
fn add_obsoleter(upgrades: &mut Vec<Upgrade>, obsoleter: Upgrade) -> usize {
    match upgrades.iter().position(|u| u.key() == obsoleter.key()) {
        Some(index) => index,
        None => {
            upgrades.push(obsoleter);
            upgrades.len() - 1
        }
    }
}

/// Record what an obsoleter replaces, unless it is the same package name
/// (then it is an ordinary upgrade).
fn set_replaces(upgrade: &mut Upgrade, name: &str, evr: &str) {
    if upgrade.replaces.is_none() && upgrade.name != name {
        upgrade.replaces = Some((name.to_string(), evr.to_string()));
    }
}

/// A security advisory covering a package, keyed like [`Upgrade::key`].
#[derive(Debug, Clone, PartialEq, Eq)]
struct Advisory {
    id: String,
    severity: String,
    package: String,
}

impl Advisory {
    /// Only these get a package flagged critical.
    fn is_critical(&self) -> bool {
        self.severity.eq_ignore_ascii_case("important")
            || self.severity.eq_ignore_ascii_case("critical")
    }

    fn rank(&self) -> u8 {
        u8::from(self.severity.eq_ignore_ascii_case("critical"))
    }
}

/// Split `name.arch`. The arch is everything after the last dot, which must
/// look like an rpm arch (e.g. `x86_64`, `noarch`, `i686`).
fn split_name_arch(token: &str) -> Option<(&str, &str)> {
    let (name, arch) = token.rsplit_once('.')?;
    let arch_ok = !arch.is_empty()
        && arch
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_');
    (!name.is_empty() && arch_ok).then_some((name, arch))
}

/// `[epoch:]version-release` with a version that starts with a digit, as
/// opposed to a column of progress noise.
fn looks_like_evr(token: &str) -> bool {
    let version = token.split_once(':').map_or(token, |(_, v)| v);
    version.contains('-') && version.starts_with(|c: char| c.is_ascii_alphanumeric())
}

/// Parse the text of `dnf check-upgrade` (dnf4 and dnf5): rows of
/// `name.arch  evr  repo`, where dnf4 moves `evr repo` onto the next line
/// when the name is too wide for its column. Anything else (metadata
/// progress, "Last metadata expiration check", headers) is skipped.
///
/// After an "Obsoleting Packages" heading, each unindented row is a
/// replacing package and the indented rows under it are the installed
/// packages it replaces. A replacement under a new name is listed only
/// there, so it is a pending update in its own right.
fn parse_check_upgrade(output: &str) -> Vec<Upgrade> {
    let mut upgrades = Vec::new();
    let mut obsoleting = false;
    let mut last_obsoleter: Option<usize> = None;
    let mut pending_name: Option<(bool, &str)> = None;
    for line in output.lines() {
        if line
            .trim_start()
            .to_ascii_lowercase()
            .starts_with("obsoleting")
        {
            obsoleting = true;
            pending_name = None;
            continue;
        }
        let indented = line.starts_with(char::is_whitespace);
        let cols: Vec<&str> = line.split_whitespace().collect();
        let row = match (pending_name.take(), cols.as_slice()) {
            (_, [name_arch, evr, _repo]) => Some((indented, *name_arch, *evr)),
            (Some((was_indented, name_arch)), [evr, _repo]) if indented => {
                Some((was_indented, name_arch, *evr))
            }
            (_, [name_arch]) if split_name_arch(name_arch).is_some() => {
                pending_name = Some((indented, name_arch));
                None
            }
            _ => None,
        };
        let Some((indented, name_arch, evr)) = row else {
            continue;
        };
        let (Some((name, arch)), true) = (split_name_arch(name_arch), looks_like_evr(evr)) else {
            continue;
        };
        if !obsoleting {
            upgrades.push(Upgrade::new(name, arch, evr));
        } else if !indented {
            last_obsoleter = Some(add_obsoleter(&mut upgrades, Upgrade::new(name, arch, evr)));
        } else if let Some(index) = last_obsoleter {
            set_replaces(&mut upgrades[index], name, evr);
        }
    }
    upgrades
}

#[derive(Deserialize)]
struct Dnf5CheckUpgrade {
    #[serde(default)]
    upgrades: Vec<Dnf5Package>,
    #[serde(default)]
    obsoleting_packages: Vec<Dnf5Package>,
}

#[derive(Deserialize)]
struct Dnf5Package {
    name: String,
    arch: String,
    evr: String,
    /// Only on entries of `obsoleting_packages`: the installed packages
    /// they replace.
    #[serde(default)]
    obsoletes: Vec<Dnf5Package>,
}

fn parse_dnf5_check_upgrade_json(output: &str) -> Result<Vec<Upgrade>> {
    if output.trim().is_empty() {
        return Ok(Vec::new());
    }
    let parsed: Dnf5CheckUpgrade =
        serde_json::from_str(output).context("parsing `dnf5 check-upgrade --json`")?;
    let mut upgrades: Vec<Upgrade> = parsed
        .upgrades
        .iter()
        .map(|u| Upgrade::new(&u.name, &u.arch, &u.evr))
        .collect();
    for o in &parsed.obsoleting_packages {
        let index = add_obsoleter(&mut upgrades, Upgrade::new(&o.name, &o.arch, &o.evr));
        for replaced in &o.obsoletes {
            set_replaces(&mut upgrades[index], &replaced.name, &replaced.evr);
        }
    }
    Ok(upgrades)
}

/// `name-[epoch:]version-release.arch` → `name.arch`.
fn nevra_key(nevra: &str) -> Option<String> {
    let (rest, arch) = nevra.rsplit_once('.')?;
    let (rest, _release) = rest.rsplit_once('-')?;
    let (name, _version) = rest.rsplit_once('-')?;
    (!name.is_empty()).then(|| format!("{name}.{arch}"))
}

#[derive(Deserialize)]
struct Dnf5Advisory {
    name: String,
    #[serde(rename = "type")]
    kind: String,
    #[serde(default)]
    severity: String,
    nevra: String,
}

fn parse_dnf5_advisories_json(output: &str) -> Result<Vec<Advisory>> {
    if output.trim().is_empty() {
        return Ok(Vec::new());
    }
    let parsed: Vec<Dnf5Advisory> =
        serde_json::from_str(output).context("parsing `dnf5 advisory list --json`")?;
    Ok(parsed
        .into_iter()
        .filter(|a| a.kind == "security")
        .filter_map(|a| {
            Some(Advisory {
                package: nevra_key(&a.nevra)?,
                id: a.name,
                severity: a.severity,
            })
        })
        .collect())
}

/// dnf5's table: `Name  Type  Severity  Package  Issued`.
fn parse_dnf5_advisories_text(output: &str) -> Vec<Advisory> {
    output
        .lines()
        .filter_map(|line| {
            let cols: Vec<&str> = line.split_whitespace().collect();
            match cols.as_slice() {
                [id, "security", severity, nevra, ..] => Some(Advisory {
                    package: nevra_key(nevra)?,
                    id: id.to_string(),
                    severity: severity.to_string(),
                }),
                _ => None,
            }
        })
        .collect()
}

/// dnf4's `updateinfo list`: `ID  Severity/Sec.  nevra`; non-security
/// advisories carry their type (`bugfix`, `enhancement`) instead.
fn parse_dnf4_updateinfo(output: &str) -> Vec<Advisory> {
    output
        .lines()
        .filter_map(|line| {
            let cols: Vec<&str> = line.split_whitespace().collect();
            let [id, kind, nevra] = cols.as_slice() else {
                return None;
            };
            let severity = kind.strip_suffix("/Sec.")?;
            Some(Advisory {
                package: nevra_key(nevra)?,
                id: id.to_string(),
                severity: severity.to_string(),
            })
        })
        .collect()
}

/// `name.arch epoch:version-release` lines from `rpm -q --qf`, where rpm
/// writes an absent epoch as `(none)`. Lines like "package x is not
/// installed" are skipped. The newest version wins when several are
/// installed.
fn parse_rpm_query(output: &str) -> HashMap<String, String> {
    let mut installed: HashMap<String, String> = HashMap::new();
    for line in output.lines() {
        let cols: Vec<&str> = line.split_whitespace().collect();
        let [name_arch, evr] = cols.as_slice() else {
            continue;
        };
        if split_name_arch(name_arch).is_none() {
            continue;
        }
        let evr = match evr.split_once(':') {
            Some(("(none)" | "0", rest)) => rest.to_string(),
            _ => evr.to_string(),
        };
        if !looks_like_evr(&evr) {
            continue;
        }
        match installed.get(*name_arch) {
            Some(existing) if compare_evr(existing, &evr) != Ordering::Less => {}
            _ => {
                installed.insert(name_arch.to_string(), evr);
            }
        }
    }
    installed
}

/// Order two `[epoch:]version-release` strings the way rpm does, closely
/// enough to pick the newest of several installed kernels.
fn compare_evr(a: &str, b: &str) -> Ordering {
    fn split(evr: &str) -> (u64, &str, &str) {
        let (epoch, rest) = match evr.split_once(':') {
            Some((e, rest)) => (e.parse().unwrap_or(0), rest),
            None => (0, evr),
        };
        let (version, release) = rest.rsplit_once('-').unwrap_or((rest, ""));
        (epoch, version, release)
    }
    let (ea, va, ra) = split(a);
    let (eb, vb, rb) = split(b);
    ea.cmp(&eb)
        .then_with(|| rpmvercmp(va, vb))
        .then_with(|| rpmvercmp(ra, rb))
}

/// rpm's segment-wise comparison: digits compare numerically and beat
/// letters, `~` sorts before anything, separators only delimit.
fn rpmvercmp(a: &str, b: &str) -> Ordering {
    let (mut a, mut b) = (a.as_bytes(), b.as_bytes());
    loop {
        let skip = |s: &[u8]| {
            s.iter()
                .position(|c| c.is_ascii_alphanumeric() || *c == b'~')
                .unwrap_or(s.len())
        };
        a = &a[skip(a)..];
        b = &b[skip(b)..];
        match (a.first(), b.first()) {
            (Some(b'~'), Some(b'~')) => {
                a = &a[1..];
                b = &b[1..];
                continue;
            }
            (Some(b'~'), _) => return Ordering::Less,
            (_, Some(b'~')) => return Ordering::Greater,
            (None, None) => return Ordering::Equal,
            (None, Some(_)) => return Ordering::Less,
            (Some(_), None) => return Ordering::Greater,
            _ => {}
        }
        let numeric = a[0].is_ascii_digit();
        let take = |s: &[u8]| {
            s.iter()
                .position(|c| {
                    if numeric {
                        !c.is_ascii_digit()
                    } else {
                        !c.is_ascii_alphabetic()
                    }
                })
                .unwrap_or(s.len())
        };
        let (la, lb) = (take(a), take(b));
        if lb == 0 {
            // b's segment is of the other kind: numbers are newer.
            return if numeric {
                Ordering::Greater
            } else {
                Ordering::Less
            };
        }
        let (sa, sb) = (&a[..la], &b[..lb]);
        let order = if numeric {
            let trim = |s: &[u8]| {
                let start = s.iter().position(|c| *c != b'0').unwrap_or(s.len());
                s[start..].to_vec()
            };
            let (ta, tb) = (trim(sa), trim(sb));
            ta.len().cmp(&tb.len()).then_with(|| ta.cmp(&tb))
        } else {
            sa.cmp(sb)
        };
        if order != Ordering::Equal {
            return order;
        }
        a = &a[la..];
        b = &b[lb..];
    }
}

/// Combine what dnf and rpm said into the cached report.
fn report(
    upgrades: &[Upgrade],
    advisories: &[Advisory],
    installed: &HashMap<String, String>,
) -> Report {
    // The most severe Important/Critical advisory per package.
    let mut worst: HashMap<&str, &Advisory> = HashMap::new();
    for advisory in advisories.iter().filter(|a| a.is_critical()) {
        let slot = worst.entry(advisory.package.as_str()).or_insert(advisory);
        if advisory.rank() > slot.rank() {
            *slot = advisory;
        }
    }
    let mut arches: HashMap<&str, HashSet<&str>> = HashMap::new();
    for u in upgrades {
        arches.entry(&u.name).or_default().insert(&u.arch);
    }

    let mut seen = HashSet::new();
    let items = upgrades
        .iter()
        .filter(|u| seen.insert(u.key()))
        .map(|u| {
            let key = u.key();
            let advisory = worst.get(key.as_str());
            let mut detail = Vec::new();
            if arches[u.name.as_str()].len() > 1 {
                detail.push(u.arch.clone());
            }
            if let Some((name, _)) = &u.replaces {
                detail.push(format!("replaces {name}"));
            }
            if let Some(a) = advisory {
                detail.push(format!("{} {}", a.severity.to_ascii_lowercase(), a.id));
            }
            if KERNEL_PACKAGES.contains(&u.name.as_str()) {
                detail.push("reboots to apply".to_string());
            }
            Item {
                name: u.name.clone(),
                current: installed
                    .get(&key)
                    .cloned()
                    .or_else(|| u.replaces.as_ref().map(|(_, evr)| evr.clone())),
                available: Some(u.evr.clone()),
                severity: if advisory.is_some() {
                    Severity::Critical
                } else {
                    Severity::Normal
                },
                detail: (!detail.is_empty()).then(|| detail.join(", ")),
            }
        })
        .collect();
    Report {
        items,
        // Set by the caller from `needs-restarting`: pending upgrades are
        // not installed yet, so they never need a reboot by themselves.
        reboot_required: false,
        apply_hint: Some("sudo dnf upgrade".into()),
        notes: Vec::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const DNF5_TEXT: &str = include_str!("../../tests/fixtures/dnf5-check-upgrade.txt");
    const DNF5_STDERR: &str = include_str!("../../tests/fixtures/dnf5-check-upgrade-stderr.txt");
    const DNF5_JSON: &str = include_str!("../../tests/fixtures/dnf5-check-upgrade.json");
    const DNF5_ADV_JSON: &str = include_str!("../../tests/fixtures/dnf5-advisory-list.json");
    const DNF5_ADV_TEXT: &str = include_str!("../../tests/fixtures/dnf5-advisory-list.txt");
    const DNF4_TEXT: &str = include_str!("../../tests/fixtures/dnf4-check-upgrade.txt");
    const DNF4_STDERR: &str = include_str!("../../tests/fixtures/dnf4-check-upgrade-stderr.txt");
    const DNF4_NARROW: &str = include_str!("../../tests/fixtures/dnf4-check-upgrade-narrow.txt");
    const DNF4_OBSOLETES: &str =
        include_str!("../../tests/fixtures/dnf4-check-upgrade-obsoletes.txt");
    const DNF5_OBSOLETES: &str =
        include_str!("../../tests/fixtures/dnf5-check-upgrade-obsoletes.json");
    const DNF5_OBSOLETES_TEXT: &str =
        include_str!("../../tests/fixtures/dnf5-check-upgrade-obsoletes.txt");
    const DNF4_INFO: &str = include_str!("../../tests/fixtures/dnf4-updateinfo-list.txt");
    const RPM_QUERY: &str = include_str!("../../tests/fixtures/dnf-rpm-query.txt");

    fn find<'a>(upgrades: &'a [Upgrade], key: &str) -> &'a Upgrade {
        upgrades.iter().find(|u| u.key() == key).unwrap()
    }

    #[test]
    fn dnf5_text_and_json_agree() {
        let text = parse_check_upgrade(DNF5_TEXT);
        let json = parse_dnf5_check_upgrade_json(DNF5_JSON).unwrap();
        assert_eq!(text.len(), 20);
        assert_eq!(text, json);
        assert_eq!(find(&json, "openssl-libs.x86_64").evr, "1:4.0.4-1.fc45");
        assert_eq!(find(&json, "glibc.i686").evr, "2.44-3.fc45");
        assert_eq!(find(&json, "glibc.x86_64").evr, "2.44-3.fc45");
    }

    #[test]
    fn progress_and_expiration_lines_are_noise() {
        for noise in [DNF5_STDERR, DNF4_STDERR] {
            assert!(parse_check_upgrade(noise).is_empty(), "{noise}");
        }
        let merged = format!("{DNF4_STDERR}{DNF4_TEXT}");
        assert_eq!(parse_check_upgrade(&merged), parse_check_upgrade(DNF4_TEXT));
    }

    #[test]
    fn dnf4_rows_and_wrapped_names() {
        let wide = parse_check_upgrade(DNF4_TEXT);
        assert_eq!(wide.len(), 34);
        let narrow = parse_check_upgrade(DNF4_NARROW);
        assert!(DNF4_NARROW.contains("glibc-minimal-langpack.x86_64\n"));
        assert_eq!(narrow, wide);
        let langpack = find(&narrow, "glibc-minimal-langpack.x86_64");
        assert_eq!(langpack.evr, "2.34-290.el9_9.3");
        assert_eq!(find(&wide, "shadow-utils.x86_64").evr, "2:4.9-17.el9_9.1");
    }

    #[test]
    fn obsoleting_section_adds_only_renamed_replacements() {
        let upgrades = parse_check_upgrade(DNF4_OBSOLETES);
        let names: Vec<String> = upgrades.iter().map(Upgrade::key).collect();
        assert_eq!(
            names,
            [
                "grub2-common.noarch",
                "grub2-tools.x86_64",
                "python-unversioned-command.noarch",
                "grub2-tools-efi.x86_64",
            ]
        );
        // Obsoleting itself is just an upgrade.
        assert_eq!(upgrades[1].replaces, None);
        assert_eq!(
            upgrades[3].replaces,
            Some((
                "grub2-tools-extra".to_string(),
                "1:2.06-94.el9.rocky.0.2".to_string()
            ))
        );
        assert_eq!(upgrades[3].evr, "1:2.06-104.el9_9.rocky.0.1");

        let report = report(&upgrades, &[], &HashMap::new());
        let efi = &report.items[3];
        assert_eq!(efi.current.as_deref(), Some("1:2.06-94.el9.rocky.0.2"));
        assert_eq!(efi.detail.as_deref(), Some("replaces grub2-tools-extra"));
    }

    #[test]
    fn dnf5_json_obsoleting_packages() {
        let upgrades = parse_dnf5_check_upgrade_json(DNF5_OBSOLETES).unwrap();
        assert_eq!(upgrades, parse_check_upgrade(DNF5_OBSOLETES_TEXT));
        let keys: Vec<String> = upgrades.iter().map(Upgrade::key).collect();
        assert_eq!(keys, ["grub2-tools.x86_64", "grub2-tools-efi.x86_64"]);
        assert_eq!(upgrades[0].replaces, None);
        assert_eq!(
            upgrades[1].replaces,
            Some((
                "grub2-tools-extra".to_string(),
                "1:2.12-40.fc45".to_string()
            ))
        );
    }

    #[test]
    fn name_arch_and_nevra_splitting() {
        assert_eq!(
            split_name_arch("python3-dnf-plugin-versionlock.noarch"),
            Some(("python3-dnf-plugin-versionlock", "noarch"))
        );
        assert_eq!(split_name_arch("loaded."), None);
        assert_eq!(split_name_arch("Upgrades"), None);
        assert_eq!(
            nevra_key("openssl-libs-1:3.5.10-1.el9_9.i686").as_deref(),
            Some("openssl-libs.i686")
        );
        assert_eq!(
            nevra_key("kernel-core-5.14.0-741.38.1.el9_9.x86_64").as_deref(),
            Some("kernel-core.x86_64")
        );
    }

    #[test]
    fn dnf5_advisories_json_and_text_agree() {
        let json = parse_dnf5_advisories_json(DNF5_ADV_JSON).unwrap();
        // The text table also lists bugfix advisories; only security ones count.
        let text = parse_dnf5_advisories_text(DNF5_ADV_TEXT);
        assert_eq!(json.len(), 12);
        assert_eq!(text.len(), json.len());
        let sorted = |mut v: Vec<Advisory>| {
            v.sort_by(|a, b| (&a.package, &a.id).cmp(&(&b.package, &b.id)));
            v
        };
        assert_eq!(sorted(json), sorted(text));
    }

    #[test]
    fn dnf4_updateinfo_with_many_advisories_per_package() {
        let advisories = parse_dnf4_updateinfo(DNF4_INFO);
        let kernel: Vec<&Advisory> = advisories
            .iter()
            .filter(|a| a.package == "kernel-core.x86_64")
            .collect();
        assert_eq!(kernel.len(), 13);
        assert!(kernel.iter().any(|a| a.severity == "Critical"));
        let low = advisories.iter().find(|a| a.package == "gnupg2.x86_64");
        assert_eq!(low.unwrap().severity, "Low");
    }

    #[test]
    fn rpm_query_picks_newest_and_drops_none_epoch() {
        let installed = parse_rpm_query(RPM_QUERY);
        assert_eq!(installed["openssl-libs.x86_64"], "1:3.5.9-1.el9_9");
        assert_eq!(installed["openssl-libs.i686"], "1:3.5.9-1.el9_9");
        assert_eq!(installed["kernel-core.x86_64"], "5.14.0-741.24.1.el9_9");
        assert_eq!(installed["vim-minimal.x86_64"], "2:8.2.2637-43.el9_9");
        assert!(!installed.contains_key("package"));
    }

    #[test]
    fn evr_ordering() {
        assert_eq!(
            compare_evr("5.14.0-741.24.1.el9_9", "5.14.0-741.9.1.el9_9"),
            Ordering::Greater
        );
        assert_eq!(compare_evr("1:1.0-1", "2.0-1"), Ordering::Greater);
        assert_eq!(compare_evr("1.0~rc1-1", "1.0-1"), Ordering::Less);
        assert_eq!(compare_evr("1.0a-1", "1.0.1-1"), Ordering::Less);
        assert_eq!(compare_evr("1.01-1", "1.1-1"), Ordering::Equal);
    }

    #[test]
    fn dnf4_report_marks_important_and_critical() {
        let upgrades = parse_check_upgrade(DNF4_TEXT);
        let advisories = parse_dnf4_updateinfo(DNF4_INFO);
        let installed = parse_rpm_query(RPM_QUERY);
        let report = report(&upgrades, &advisories, &installed);

        // A pending kernel is not installed yet: no reboot is waiting.
        assert!(!report.reboot_required);
        assert_eq!(report.apply_hint.as_deref(), Some("sudo dnf upgrade"));
        let item = |name: &str, detail_prefix: &str| {
            report
                .items
                .iter()
                .find(|i| {
                    i.name == name && i.detail.as_deref().unwrap_or("").starts_with(detail_prefix)
                })
                .unwrap_or_else(|| panic!("{name} {detail_prefix}"))
        };

        let kernel = item("kernel-core", "");
        assert_eq!(kernel.severity, Severity::Critical);
        assert_eq!(kernel.current.as_deref(), Some("5.14.0-741.24.1.el9_9"));
        assert_eq!(kernel.available.as_deref(), Some("5.14.0-741.38.1.el9_9"));
        let detail = kernel.detail.as_deref().unwrap();
        assert!(detail.starts_with("critical RLSA-"), "{detail}");
        assert!(detail.ends_with(", reboots to apply"), "{detail}");
        assert!(
            !item("openssl-libs", "x86_64")
                .detail
                .as_deref()
                .unwrap()
                .contains("reboot")
        );

        // Same name on two arches: one item each, told apart by arch.
        let ssl32 = item("openssl-libs", "i686");
        let ssl64 = item("openssl-libs", "x86_64");
        assert_eq!(ssl32.severity, Severity::Critical);
        assert_eq!(ssl64.current.as_deref(), Some("1:3.5.9-1.el9_9"));
        assert_eq!(ssl64.available.as_deref(), Some("1:3.5.10-1.el9_9"));
        assert_eq!(
            ssl64.detail.as_deref(),
            Some("x86_64, important RLSA-2026:111466")
        );

        assert_eq!(item("glib2", "").severity, Severity::Normal); // Moderate
        assert_eq!(item("gnupg2", "").severity, Severity::Normal); // Low
        assert_eq!(item("rocky-release", "").severity, Severity::Normal); // none
        assert_eq!(item("rocky-release", "").detail, None);
    }

    #[test]
    fn dnf5_report_marks_important() {
        let upgrades = parse_dnf5_check_upgrade_json(DNF5_JSON).unwrap();
        let advisories = parse_dnf5_advisories_json(DNF5_ADV_JSON).unwrap();
        let report = report(&upgrades, &advisories, &HashMap::new());
        let critical: Vec<(&str, Option<&str>)> = report
            .items
            .iter()
            .filter(|i| i.severity == Severity::Critical)
            .map(|i| (i.name.as_str(), i.detail.as_deref()))
            .collect();
        assert_eq!(
            critical,
            [
                ("libzstd", Some("i686, important FEDORA-2026-679c43d99e")),
                ("libzstd", Some("x86_64, important FEDORA-2026-679c43d99e")),
                ("zstd", Some("important FEDORA-2026-679c43d99e")),
            ]
        );
        assert!(!report.reboot_required);
    }

    #[test]
    fn needs_restarting_reboot_hint() {
        let clean = include_str!("../../tests/fixtures/dnf-needs-restarting-clean.txt");
        let reboot = include_str!("../../tests/fixtures/dnf-needs-restarting-reboot.txt");
        let missing = include_str!("../../tests/fixtures/dnf4-needs-restarting-missing.txt");
        let failed = include_str!("../../tests/fixtures/dnf4-needs-restarting-failed.txt");
        assert_eq!(parse_needs_restarting(0, clean, ""), RebootCheck::Clear);
        assert_eq!(
            parse_needs_restarting(1, reboot, ""),
            RebootCheck::Pending(vec!["glibc".to_string()])
        );
        // Exit 0 is authoritative, whatever the text.
        assert_eq!(parse_needs_restarting(0, reboot, ""), RebootCheck::Clear);
        // dnf4 without dnf-plugins-core also exits 1, with its error on stderr.
        assert_eq!(
            parse_needs_restarting(1, "", missing),
            RebootCheck::Unavailable
        );
        // So does a real failure: the last line is the specific one.
        assert_eq!(
            parse_needs_restarting(1, "", failed),
            RebootCheck::Failed("exit 1: Error: Error: rpmdb open failed".into())
        );
        assert_eq!(
            parse_needs_restarting(1, "", ""),
            RebootCheck::Failed("exit 1: no output".into())
        );
    }

    #[test]
    fn the_missing_plugin_note_names_its_fix() {
        let (problem, rest) = NO_PLUGIN_NOTE.split_once("; run `").unwrap();
        assert_eq!(
            problem,
            "reboot state unknown: needs-restarting is not installed"
        );
        assert!(
            rest.starts_with("sudo dnf install dnf-plugins-core`"),
            "{rest}"
        );
    }

    #[test]
    fn no_upgrades_no_reboot() {
        let report = report(&[], &parse_dnf4_updateinfo(DNF4_INFO), &HashMap::new());
        assert!(report.items.is_empty());
        assert!(!report.reboot_required);
        assert!(parse_check_upgrade("").is_empty());
        assert!(parse_dnf5_check_upgrade_json("").unwrap().is_empty());
        assert!(
            parse_dnf5_check_upgrade_json("{\"upgrades\":[]}")
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn image_based_systems_need_forcing() {
        assert!(applies(true, false, false));
        assert!(!applies(true, true, false));
        assert!(applies(true, true, true));
        assert!(!applies(false, false, true));
    }
}
