//! Update sources. Each one knows how to tell whether it applies to this
//! machine and how to produce a [`Report`].

use std::path::PathBuf;
use std::process::Command;
use std::time::Duration;

use anyhow::{Result, bail};
use serde::de::DeserializeOwned;

use crate::config::{self, Config};
use crate::report::Report;

pub mod apt;
pub mod brew;
pub mod dnf;
pub mod flatpak;
pub mod fwupd;
pub mod image;
pub mod plugin;
pub(crate) mod process;

/// `Send` because each check runs on a thread of its own.
pub trait Source: Send {
    /// Stable identifier; also the cache file name.
    fn id(&self) -> &'static str;
    /// Whether this source applies to this machine at all.
    fn detect(&self) -> bool;
    /// Look for pending updates. May be slow and may touch the network.
    fn check(&self) -> Result<Report>;
    /// How often to re-check when the config does not say.
    fn default_interval(&self) -> Duration {
        config::DEFAULT_INTERVAL
    }
    /// How long a check may take when the config does not say.
    fn default_timeout(&self) -> Duration {
        config::DEFAULT_TIMEOUT
    }
}

/// Every built-in source, each built with its options from the config (see
/// [`crate::config`] for how a source declares them). One line per source.
pub fn all(config: &Config) -> Result<Vec<Box<dyn Source>>> {
    Ok(vec![
        configured::<flatpak::Flatpak>(config)?,
        configured::<brew::Brew>(config)?,
        configured::<image::Image>(config)?,
        configured::<fwupd::Fwupd>(config)?,
        configured::<apt::Apt>(config)?,
        configured::<dnf::Dnf>(config)?,
    ])
}

/// [`all`] followed by the user's plugins, and why any plugin files were
/// skipped (for `refresh` to report; never for the banner).
pub fn with_plugins(config: &Config) -> Result<(Vec<Box<dyn Source>>, plugin::Skipped)> {
    let mut sources = all(config)?;
    let builtin: Vec<&str> = sources.iter().map(|s| s.id()).collect();
    let found = plugin::discover(config, &builtin)?;
    sources.extend(
        found
            .plugins
            .into_iter()
            .map(|p| Box::new(p) as Box<dyn Source>),
    );
    Ok((sources, found.skipped))
}

/// A source built from its `[sources.<id>]` table, or its defaults.
fn configured<S: Source + Default + DeserializeOwned + 'static>(
    config: &Config,
) -> Result<Box<dyn Source>> {
    let id = S::default().id();
    Ok(Box::new(config.options::<S>(id)?))
}

/// Locate an executable on `PATH`.
pub(crate) fn find_program(name: &str) -> Option<PathBuf> {
    let path = std::env::var_os("PATH")?;
    std::env::split_paths(&path)
        .map(|dir| dir.join(name))
        .find(|candidate| candidate.is_file())
}

/// Whether this machine boots from an ostree/bootc image (Fedora Atomic and
/// derivatives). ostree writes this marker at boot; it is the conventional
/// check and needs no privileges.
pub(crate) fn is_image_based() -> bool {
    std::path::Path::new("/run/ostree-booted").exists()
}

/// Run a command in the C locale and return its stdout, failing with the
/// command's own stderr when it exits non-zero. During a refresh the command
/// is killed when the source's timeout expires (see [`process`]).
pub(crate) fn run(program: &str, args: &[&str]) -> Result<String> {
    run_with_env(program, args, &[])
}

/// [`run`], with extra environment variables set for the child.
pub(crate) fn run_with_env(program: &str, args: &[&str], env: &[(&str, &str)]) -> Result<String> {
    execute(program, args, env, &[]).map(|finished| finished.stdout)
}

/// What a command printed, and the exit code it finished with.
pub(crate) struct Finished {
    pub code: i32,
    pub stdout: String,
    pub stderr: String,
}

/// Like [`run`], but also accept the given non-zero exit codes and leave them
/// for the caller to interpret, for tools that use exit codes to say
/// "nothing to do".
pub(crate) fn run_allowing(program: &str, args: &[&str], ok: &[i32]) -> Result<Finished> {
    execute(program, args, &[], ok)
}

/// [`run_allowing`], with extra environment variables set for the child.
pub(crate) fn run_allowing_with_env(
    program: &str,
    args: &[&str],
    env: &[(&str, &str)],
    ok: &[i32],
) -> Result<Finished> {
    execute(program, args, env, ok)
}

/// [`run_allowing`] for callers that only need the exit code and stdout.
pub(crate) fn run_accepting(program: &str, args: &[&str], ok: &[i32]) -> Result<(i32, String)> {
    run_allowing(program, args, ok).map(|finished| (finished.code, finished.stdout))
}

fn execute(program: &str, args: &[&str], env: &[(&str, &str)], ok: &[i32]) -> Result<Finished> {
    let shown = format!("{program} {}", args.join(" "));
    let mut command = Command::new(program);
    command
        .args(args)
        .env("LC_ALL", "C")
        .envs(env.iter().copied());
    let output = process::capture(command, &shown)?;
    let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
    let code = match output.status.code() {
        Some(code) if output.status.success() || ok.contains(&code) => code,
        _ => {
            let reason = stderr.lines().find(|l| !l.trim().is_empty()).unwrap_or("");
            bail!("`{shown}` failed ({}): {}", output.status, reason.trim());
        }
    };
    Ok(Finished {
        code,
        stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
        stderr,
    })
}
