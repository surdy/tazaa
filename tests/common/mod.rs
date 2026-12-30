//! Shared helpers for end-to-end tests: a sandbox with its own PATH and cache.
#![allow(dead_code)]

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

pub struct Sandbox {
    pub root: PathBuf,
}

impl Sandbox {
    pub fn new(name: &str) -> Self {
        let root = std::env::temp_dir().join(format!("tazaa-test-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(root.join("bin")).unwrap();
        Self { root }
    }

    /// Install a fake program on the sandbox PATH whose body is the given
    /// shell script. PATH holds nothing else, so call other tools by
    /// absolute path (`/bin/cat`).
    pub fn fake(&self, program: &str, script: &str) {
        let path = self.root.join("bin").join(program);
        fs::write(&path, format!("#!/bin/sh\n{script}\n")).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
    }

    /// Remove a fake program again.
    pub fn remove(&self, program: &str) {
        fs::remove_file(self.root.join("bin").join(program)).unwrap();
    }

    /// Write the sandbox's `config.toml`.
    pub fn config(&self, text: &str) {
        let dir = self.root.join("config/tazaa");
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("config.toml"), text).unwrap();
    }

    pub fn cache_file(&self, source: &str) -> PathBuf {
        self.root.join(format!("cache/tazaa/{source}.json"))
    }

    pub fn tazaa(&self, args: &[&str]) -> Output {
        self.tazaa_with(args, &[])
    }

    /// [`Self::tazaa`] with extra environment, e.g. a boot time.
    pub fn tazaa_with(&self, args: &[&str], env: &[(&str, &str)]) -> Output {
        Command::new(env!("CARGO_BIN_EXE_tazaa"))
            .args(args)
            .env("PATH", self.root.join("bin"))
            .env("XDG_CACHE_HOME", self.root.join("cache"))
            .env("XDG_CONFIG_HOME", self.root.join("config"))
            .env("HOME", self.root.join("home"))
            // The login shell decides which hooks doctor and install look at.
            .env_remove("SHELL")
            .env_remove("ZDOTDIR")
            // The banner's stale kick would refresh behind the test's back.
            .env("TAZAA_NO_KICK", "1")
            // Not the host's boot time: "unknown", unless a test sets one.
            .env("TAZAA_BOOT_TIME", "")
            .envs(env.iter().copied())
            .output()
            .unwrap()
    }
}

impl Drop for Sandbox {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

pub fn stdout(output: &Output) -> String {
    String::from_utf8_lossy(&output.stdout).into_owned()
}

/// Absolute path of a file under `tests/fixtures`.
pub fn fixture(name: &str) -> String {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures")
        .join(name)
        .display()
        .to_string()
}
