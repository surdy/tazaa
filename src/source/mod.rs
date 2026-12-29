//! Update sources. Each one knows how to tell whether it applies to this
//! machine and how to produce a [`Report`].

use std::path::PathBuf;
use std::process::Command;

use anyhow::{Context, Result, bail};

use crate::report::Report;

pub mod brew;
pub mod flatpak;
pub mod image;

pub trait Source {
    /// Stable identifier; also the cache file name.
    fn id(&self) -> &'static str;
    /// Whether this source applies to this machine at all.
    fn detect(&self) -> bool;
    /// Look for pending updates. May be slow and may touch the network.
    fn check(&self) -> Result<Report>;
}

pub fn all() -> Vec<Box<dyn Source>> {
    vec![
        Box::new(flatpak::Flatpak),
        Box::new(brew::Brew::default()),
        Box::new(image::Image::default()),
    ]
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
/// command's own stderr when it exits non-zero.
pub(crate) fn run(program: &str, args: &[&str]) -> Result<String> {
    run_with_env(program, args, &[])
}

/// [`run`], with extra environment variables set for the child.
pub(crate) fn run_with_env(program: &str, args: &[&str], env: &[(&str, &str)]) -> Result<String> {
    let shown = format!("{program} {}", args.join(" "));
    let output = Command::new(program)
        .args(args)
        .env("LC_ALL", "C")
        .envs(env.iter().copied())
        .output()
        .with_context(|| format!("running `{shown}`"))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let reason = stderr.lines().find(|l| !l.trim().is_empty()).unwrap_or("");
        bail!("`{shown}` failed ({}): {}", output.status, reason.trim());
    }
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}
