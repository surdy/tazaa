mod apt_helper;
mod background;
mod banner;
mod cache;
mod config;
mod doctor;
mod due;
mod hook;
mod install;
mod refresh;
mod report;
mod rules;
mod seen;
mod source;
mod status;

use std::io::IsTerminal;
use std::process::ExitCode;
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::Result;
use clap::{Parser, Subcommand};

use cache::Cache;

/// Tells you which updates your machine is waiting on.
#[derive(Parser)]
#[command(version, about)]
struct Cli {
    #[command(subcommand)]
    command: Option<Command>,
}

#[derive(Subcommand)]
enum Command {
    /// Show pending updates in detail, from the cache (the default)
    Status {
        /// Check every source now before showing
        #[arg(long)]
        refresh: bool,
    },
    /// Check every source that is due and update the cache
    Refresh {
        /// Check every source, even those checked within their interval
        #[arg(long)]
        force: bool,
    },
    /// Print the compact login banner from the cache; silent when clean
    Banner,
    /// Print the shell hook that shows the banner, e.g. `eval "$(tazaa init bash)"`
    /// or `tazaa init fish | source`
    Init {
        #[arg(value_enum)]
        shell: hook::Shell,
    },
    /// Explain what tazaa sees: each source's state, the config, the timer and the hook
    Doctor,
    /// apt-specific helpers
    Apt {
        #[command(subcommand)]
        command: apt_helper::AptCommand,
    },
    /// Refresh in the background with a systemd user timer, and add the
    /// shell hook for your shell (~/.bashrc, ~/.zshrc or fish's conf.d)
    Install {
        /// Only add the shell hook; shells then refresh a stale cache
        /// themselves. Implied when there is no systemd user instance.
        #[arg(long)]
        no_timer: bool,
        /// Add the hook for this shell; repeat for more than one. Default:
        /// the shell in $SHELL (bash if it is none of these), and any shell
        /// whose hook an earlier `install` added.
        #[arg(long = "shell", value_enum, value_name = "SHELL")]
        shells: Vec<hook::Shell>,
    },
    /// Remove the timer, its service and the shell hooks added by `install`
    Uninstall,
}

fn main() -> ExitCode {
    match run(Cli::parse()) {
        Ok(code) => code,
        Err(err) => {
            eprintln!("tazaa: {err:#}");
            ExitCode::FAILURE
        }
    }
}

fn run(cli: Cli) -> Result<ExitCode> {
    let command = cli.command.unwrap_or(Command::Status { refresh: false });
    // These two must work, and stay quiet, even without a usable cache location.
    let command = match command {
        Command::Apt { command } => return apt_helper::run_command(command),
        command => command,
    };
    match command {
        Command::Banner => {
            banner::print();
            background::kick_if_stale();
            return Ok(ExitCode::SUCCESS);
        }
        Command::Init { shell } => {
            print!("{}", hook::snippet(shell, hook::self_path().as_deref()));
            return Ok(ExitCode::SUCCESS);
        }
        Command::Install { no_timer, shells } => return install::install(no_timer, &shells),
        Command::Uninstall => return install::uninstall(),
        _ => {}
    }
    let cache = Cache::default_location()?;
    match command {
        Command::Refresh { force } => refresh(&cache, force),
        Command::Doctor => Ok(doctor::run(&cache)),
        Command::Status { refresh: live } => {
            let config = load_config()?;
            // A failed check is recorded in the cache and shown below, so
            // the status view itself still succeeds.
            if live && !background::refresh_for_status(&cache, &config)? {
                eprintln!(
                    "tazaa: a background refresh is still running; showing the cache as it is"
                );
            }
            let mut entries = cache.read_all();
            entries.retain(|e| config.shows(&e.source));
            let seen = seen::Seen::load_for(&cache, &config.rules);
            let entries = rules::evaluate(entries, &config.rules, &seen, now());
            let colour = banner::use_colour(std::io::stdout().is_terminal());
            print!("{}", status::render(&entries, now(), colour));
            Ok(ExitCode::SUCCESS)
        }
        Command::Banner
        | Command::Init { .. }
        | Command::Apt { .. }
        | Command::Install { .. }
        | Command::Uninstall => {
            unreachable!("handled above")
        }
    }
}

/// Check each applicable source that is due and record what it found, or
/// why it failed. A failing source is recorded, reported on stderr and
/// reflected in the exit status ([`install::SOURCE_FAILED`]), but does not
/// stop the others. Does nothing if another refresh is already running.
fn refresh(cache: &Cache, force: bool) -> Result<ExitCode> {
    let config = load_config()?;
    Ok(if background::refresh(cache, &config, force)? {
        ExitCode::SUCCESS
    } else {
        ExitCode::from(install::SOURCE_FAILED)
    })
}

/// The config, checked in full (unknown sources, every source's options) so
/// a mistake is reported up front by `status` and `refresh` alike.
fn load_config() -> Result<config::Config> {
    let config = config::load()?;
    let (sources, skipped) = source::with_plugins(&config)?;
    let mut known: Vec<&str> = sources.iter().map(|s| s.id()).collect();
    known.extend(skipped.ids.iter().map(String::as_str));
    config.check_known(&known)?;
    Ok(config)
}

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}
