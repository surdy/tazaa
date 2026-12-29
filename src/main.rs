mod cache;
mod report;
mod source;
mod status;

use std::process::ExitCode;
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use anyhow::Result;
use clap::{Parser, Subcommand};

use cache::Cache;
use report::{CacheEntry, Outcome};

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
    /// Check every source and update the cache
    Refresh,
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
    let cache = Cache::default_location()?;
    match cli.command.unwrap_or(Command::Status { refresh: false }) {
        Command::Refresh => refresh(&cache),
        Command::Status { refresh: live } => {
            if live {
                // A failed check is recorded in the cache and shown below, so
                // the status view itself still succeeds.
                let _ = refresh(&cache)?;
            }
            print!("{}", status::render(&cache.read_all(), now()));
            Ok(ExitCode::SUCCESS)
        }
    }
}

/// Check each applicable source and record what it found, or why it failed.
/// A failing source is recorded, reported on stderr and reflected in the exit
/// status, but does not stop the others.
fn refresh(cache: &Cache) -> Result<ExitCode> {
    let mut code = ExitCode::SUCCESS;
    for source in source::all() {
        if !source.detect() {
            cache.remove(source.id());
            continue;
        }
        let started = Instant::now();
        let outcome = match source.check() {
            Ok(report) => Outcome::Ok { report },
            Err(err) => {
                eprintln!("tazaa: {}: {err:#}", source.id());
                code = ExitCode::FAILURE;
                Outcome::Error {
                    message: format!("{err:#}"),
                }
            }
        };
        cache.write(&CacheEntry {
            source: source.id().to_string(),
            checked_at: now(),
            duration_ms: started.elapsed().as_millis() as u64,
            outcome,
        })?;
    }
    Ok(code)
}

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}
