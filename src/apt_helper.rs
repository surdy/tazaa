//! `tazaa apt enable-refresh`: the one place tazaa asks for a privileged
//! change, so it is kept small and explicit.
//!
//! tazaa reads the apt package lists but never refreshes them (that needs
//! root). Debian and Ubuntu already ship a daily refresh: `apt-daily.timer`
//! runs `/usr/lib/apt/apt.systemd.daily update`, which runs `apt-get update`
//! when `APT::Periodic::Update-Package-Lists` is a non-zero interval (on
//! systems without systemd, `/etc/cron.daily/apt-compat` runs the same job).
//! Stock Debian leaves that setting unset, which means off; Ubuntu and
//! Debian's `unattended-upgrades` set it in `10periodic` / `20auto-upgrades`.
//!
//! This command turns on only that one setting, in a file of its own whose
//! path and contents are fixed here, and enables the timer if it is not.
//! It shows what it will do, asks first, and runs the change through `sudo`
//! as fixed argument lists (never through a shell). The file's contents go
//! to `sudo install` on stdin rather than through a staged temp file, so no
//! other user can swap them while sudo waits for a password. It never touches
//! `APT::Periodic::Unattended-Upgrade`, so nothing gets installed
//! automatically.

use std::io::{BufRead, IsTerminal, Write};
use std::process::{Command, ExitCode, Stdio};

use anyhow::{Context, Result, bail};

use crate::source::{find_program, run, run_allowing};

#[derive(clap::Subcommand)]
pub enum AptCommand {
    /// Turn on apt's own daily package-list refresh (asks first, uses sudo)
    EnableRefresh {
        /// Apply without asking
        #[arg(long, short = 'y')]
        yes: bool,
        /// Only show what would change
        #[arg(long, conflicts_with = "yes")]
        dry_run: bool,
    },
}

/// Sorts after the distro's own `10periodic` and `20auto-upgrades`, so the
/// setting takes effect even where those turn it off.
pub const CONF_FILE: &str = "/etc/apt/apt.conf.d/99tazaa-periodic";

pub const CONF_CONTENTS: &str = "\
// Written by `tazaa apt enable-refresh`: refresh the package lists once a
// day, via apt-daily.timer. This only downloads the lists; it does not
// install anything (that is APT::Periodic::Unattended-Upgrade, left alone).
// Delete this file to undo.
APT::Periodic::Update-Package-Lists \"1\";
";

const UPDATE_KEY: &str = "APT::Periodic::Update-Package-Lists";
const ENABLE_KEY: &str = "APT::Periodic::Enable";
const TIMER: &str = "apt-daily.timer";

pub fn run_command(command: AptCommand) -> Result<ExitCode> {
    match command {
        AptCommand::EnableRefresh { yes, dry_run } => enable_refresh(yes, dry_run),
    }
}

fn enable_refresh(yes: bool, dry_run: bool) -> Result<ExitCode> {
    if find_program("apt-get").is_none() || find_program("apt-config").is_none() {
        bail!(
            "this is not an apt-based system (no apt-get or apt-config on PATH); nothing to enable"
        );
    }
    let periodic = Periodic::read()?;
    if periodic.enable.as_deref() == Some("0") {
        bail!(
            "{ENABLE_KEY} is \"0\" here, which switches off all of apt's daily jobs; \
             tazaa leaves that choice alone (`apt-config dump APT::Periodic` shows it, \
             look for the file that sets it under /etc/apt/apt.conf.d/)"
        );
    }
    let timer = timer_state();
    match timer {
        Timer::Masked => bail!(
            "{TIMER} is masked, so apt's daily refresh is deliberately off; \
             tazaa leaves that alone (`sudo systemctl unmask {TIMER}` undoes it)"
        ),
        Timer::Missing => bail!(
            "systemd has no {TIMER} here, so nothing would run the daily refresh; \
             it ships with the apt package"
        ),
        _ => {}
    }

    let write_conf = !periodic.refreshes();
    let enable_timer = timer == Timer::Off;
    if !write_conf && !enable_timer {
        println!(
            "apt's daily package-list refresh is already enabled \
             ({UPDATE_KEY} is \"{}\"); nothing to do.",
            periodic.update.as_deref().unwrap_or_default()
        );
        if timer == Timer::Unknown {
            println!("{}", no_systemd_note());
        }
        return Ok(ExitCode::SUCCESS);
    }

    let mut steps: Vec<Step> = Vec::new();
    println!("This turns on apt's own daily package-list refresh ({TIMER}).");
    println!("It does not install upgrades: APT::Periodic::Unattended-Upgrade is left as it is.");
    println!();
    if write_conf {
        match &periodic.update {
            None => println!("{UPDATE_KEY} is not set (off)."),
            Some(value) if interval_secs(value).is_some_and(|s| s > 0) => {
                println!("{UPDATE_KEY} is \"{value}\" (less often than daily).")
            }
            Some(value) => println!("{UPDATE_KEY} is \"{value}\" (off)."),
        }
        println!("Write {CONF_FILE} (owner root:root, mode 0644):");
        for line in CONF_CONTENTS.lines() {
            println!("    {line}");
        }
        steps.push(INSTALL);
    }
    if enable_timer {
        println!("{TIMER} is not enabled and running.");
        steps.push(ENABLE_TIMER);
    }
    println!();
    println!("Commands to run:");
    for step in &steps {
        println!("    {}", step.shown());
    }
    if timer == Timer::Unknown {
        println!();
        println!("{}", no_systemd_note());
    }

    if dry_run {
        println!();
        println!("Dry run: nothing changed.");
        return Ok(ExitCode::SUCCESS);
    }
    if find_program("sudo").is_none() {
        bail!("sudo is not on PATH; run the commands above as root instead");
    }
    if !yes {
        let stdin = std::io::stdin();
        if !stdin.is_terminal() {
            bail!(
                "not changing anything without confirmation, and stdin is not a terminal \
                 to ask on; re-run with --yes to apply, or --dry-run to only show the plan"
            );
        }
        print!("\nApply these changes? [y/N] ");
        std::io::stdout().flush()?;
        if !confirmed(&mut stdin.lock())? {
            println!("Nothing changed.");
            return Ok(ExitCode::FAILURE);
        }
    }

    println!();
    for step in &steps {
        step.run()?;
    }

    if !Periodic::read()?.refreshes() {
        bail!(
            "wrote {CONF_FILE}, but {UPDATE_KEY} is still off: a file under \
             /etc/apt/apt.conf.d/ sorting after it must set it \
             (`apt-config dump APT::Periodic` shows the effective value)"
        );
    }
    if timer == Timer::Unknown {
        println!("Done: the daily package-list refresh is switched on in apt's configuration.");
        println!("{}", no_systemd_note());
    } else {
        println!("Done: {TIMER} will refresh the package lists daily.");
    }
    Ok(ExitCode::SUCCESS)
}

/// The effective `APT::Periodic` values that decide the daily refresh,
/// `None` when unset.
#[derive(Debug, Default, PartialEq, Eq)]
struct Periodic {
    update: Option<String>,
    enable: Option<String>,
}

impl Periodic {
    /// `apt-config shell` is the interface apt's own daily script uses.
    fn read() -> Result<Self> {
        let out = run("apt-config", &["shell", "U", UPDATE_KEY, "E", ENABLE_KEY])
            .context("reading the apt configuration")?;
        Ok(parse_shell(&out))
    }

    /// Whether the lists are refreshed at least daily: "always", or a
    /// non-zero interval of at most a day.
    fn refreshes(&self) -> bool {
        match self.update.as_deref() {
            Some("always") => true,
            Some(value) => interval_secs(value).is_some_and(|s| s > 0 && s <= 86_400),
            None => false,
        }
    }
}

/// Mirrors `check_stamp` in `apt.systemd.daily`: a number with an optional
/// s/m/h/d suffix, days when there is none; 0 means never.
fn interval_secs(value: &str) -> Option<u64> {
    let (number, unit) = match value.char_indices().last()? {
        (i, 's') => (&value[..i], 1),
        (i, 'm') => (&value[..i], 60),
        (i, 'h') => (&value[..i], 3600),
        (i, 'd') => (&value[..i], 86_400),
        _ => (value, 86_400),
    };
    number.parse::<u64>().ok()?.checked_mul(unit)
}

/// `U='1'` lines; a key that is unset prints no line at all.
fn parse_shell(output: &str) -> Periodic {
    let mut periodic = Periodic::default();
    for line in output.lines() {
        if let Some(value) = line.strip_prefix("U=") {
            periodic.update = Some(unquote(value));
        } else if let Some(value) = line.strip_prefix("E=") {
            periodic.enable = Some(unquote(value));
        }
    }
    periodic
}

/// Undo apt-config's shell quoting: single-quoted runs, with `\'` between
/// them for a literal quote.
fn unquote(value: &str) -> String {
    let mut out = String::new();
    let mut quoted = false;
    let mut chars = value.chars();
    while let Some(c) = chars.next() {
        match c {
            '\'' => quoted = !quoted,
            '\\' if !quoted => out.extend(chars.next()),
            c => out.push(c),
        }
    }
    out
}

#[derive(Debug, PartialEq, Eq)]
enum Timer {
    /// Enabled and active.
    On,
    /// Can be enabled.
    Off,
    Masked,
    /// systemd is running but has no such unit.
    Missing,
    /// systemd is not running (a container, or another init), so there is no
    /// timer to check.
    Unknown,
}

fn timer_state() -> Timer {
    if find_program("systemctl").is_none() {
        return Timer::Unknown;
    }
    // "offline" (or a failure) when systemd is not PID 1.
    let running = run_allowing("systemctl", &["is-system-running"], &[1, 2, 3, 4])
        .map(|f| f.stdout.trim().to_string())
        .unwrap_or_default();
    let booted = [
        "initializing",
        "starting",
        "running",
        "degraded",
        "maintenance",
        "stopping",
    ];
    if !booted.contains(&running.as_str()) {
        return Timer::Unknown;
    }
    let query = |verb: &str| {
        run_allowing("systemctl", &[verb, TIMER], &[1, 2, 3, 4])
            .map(|f| f.stdout.trim().to_string())
            .unwrap_or_default()
    };
    let enabled = query("is-enabled");
    if enabled.starts_with("masked") {
        return Timer::Masked;
    }
    if enabled.is_empty() || enabled == "not-found" {
        return Timer::Missing;
    }
    if enabled == "enabled" && query("is-active") == "active" {
        Timer::On
    } else {
        Timer::Off
    }
}

fn no_systemd_note() -> String {
    format!(
        "systemd is not running here, so {TIMER} could not be checked or enabled, and \
         the setting only takes effect where something runs apt's daily job: without \
         systemd that is /etc/cron.daily/apt-compat, if cron is installed and running."
    )
}

/// One privileged command: fixed arguments for `sudo`, and optionally fixed
/// bytes for its stdin.
struct Step {
    args: &'static [&'static str],
    stdin: Option<&'static str>,
}

/// GNU `install` reads `/dev/stdin` like any file and sets owner and mode
/// whether or not the target exists.
const INSTALL: Step = Step {
    args: &[
        "install",
        "-m",
        "0644",
        "-o",
        "root",
        "-g",
        "root",
        "/dev/stdin",
        CONF_FILE,
    ],
    stdin: Some(CONF_CONTENTS),
};

const ENABLE_TIMER: Step = Step {
    args: &["systemctl", "enable", "--now", TIMER],
    stdin: None,
};

impl Step {
    fn shown(&self) -> String {
        let command = format!("sudo {}", self.args.join(" "));
        match self.stdin {
            Some(_) => format!("{command}   (the file above on stdin)"),
            None => command,
        }
    }

    /// Run on the user's terminal, so sudo can ask for a password (it reads
    /// that from the terminal, not from stdin).
    fn run(&self) -> Result<()> {
        let shown = self.shown();
        println!("+ {shown}");
        let mut command = Command::new("sudo");
        command.args(self.args);
        if self.stdin.is_some() {
            command.stdin(Stdio::piped());
        }
        let mut child = command
            .spawn()
            .with_context(|| format!("running `{shown}`"))?;
        if let Some(bytes) = self.stdin {
            // Dropped at the end of this block, closing the pipe so install
            // sees the end of the file. A failed write shows up as the
            // command failing below.
            let mut pipe = child.stdin.take().expect("stdin is piped");
            let _ = pipe.write_all(bytes.as_bytes());
        }
        let status = child.wait().with_context(|| format!("running `{shown}`"))?;
        if !status.success() {
            bail!("`{shown}` failed ({status})");
        }
        Ok(())
    }
}

/// Only an explicit yes counts; anything else, end of input included, is no.
fn confirmed(input: &mut impl BufRead) -> Result<bool> {
    let mut answer = String::new();
    input.read_line(&mut answer)?;
    Ok(matches!(
        answer.trim().to_ascii_lowercase().as_str(),
        "y" | "yes"
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_apt_config_shell_output() {
        assert_eq!(parse_shell(""), Periodic::default());
        let p = parse_shell("U='1'\nE='0'\n");
        assert_eq!(p.update.as_deref(), Some("1"));
        assert_eq!(p.enable.as_deref(), Some("0"));
        // Captured from apt-config with a value containing a quote.
        assert_eq!(unquote(r"'it'\''s'"), "it's");
    }

    #[test]
    fn interval_values_match_apt_systemd_daily() {
        let with = |v: &str| Periodic {
            update: Some(v.into()),
            enable: None,
        };
        for on in ["1", "always", "12h", "1d", "30m", "86400s"] {
            assert!(with(on).refreshes(), "{on}");
        }
        // Weekly is not daily; 0 is never.
        for off in ["0", "0d", "7", "2d", "25h", "", "no", "d"] {
            assert!(!with(off).refreshes(), "{off}");
        }
        assert!(!Periodic::default().refreshes());
    }

    #[test]
    fn only_an_explicit_yes_confirms() {
        for (input, expected) in [
            ("y\n", true),
            ("YES\n", true),
            (" yes \n", true),
            ("\n", false),
            ("", false),
            ("n\n", false),
            ("yep\n", false),
        ] {
            assert_eq!(
                confirmed(&mut input.as_bytes()).unwrap(),
                expected,
                "{input:?}"
            );
        }
    }

    #[test]
    fn fixed_file_sets_only_the_list_refresh() {
        let settings: Vec<&str> = CONF_CONTENTS
            .lines()
            .filter(|l| !l.starts_with("//"))
            .collect();
        assert_eq!(settings, ["APT::Periodic::Update-Package-Lists \"1\";"]);
        assert!(CONF_FILE.starts_with("/etc/apt/apt.conf.d/"));
    }
}
