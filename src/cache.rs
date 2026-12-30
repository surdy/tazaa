//! Per-user cache: one JSON file per source, replaced atomically.

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard, PoisonError};

use anyhow::{Context, Result};

use crate::report::CacheEntry;

pub struct Cache {
    dir: PathBuf,
}

impl Cache {
    /// `$XDG_CACHE_HOME/tazaa`, falling back to `~/.cache/tazaa`.
    pub fn default_location() -> Result<Self> {
        let base = match std::env::var_os("XDG_CACHE_HOME").filter(|v| !v.is_empty()) {
            Some(dir) => PathBuf::from(dir),
            None => {
                PathBuf::from(std::env::var_os("HOME").context("HOME is not set")?).join(".cache")
            }
        };
        Ok(Self::at(base.join("tazaa")))
    }

    pub fn at(dir: impl Into<PathBuf>) -> Self {
        Self { dir: dir.into() }
    }

    /// Where the entries live.
    pub fn dir(&self) -> &Path {
        &self.dir
    }

    fn path_for(&self, source: &str) -> PathBuf {
        self.dir.join(format!("{source}.json"))
    }

    /// Write to a temporary file in the same directory, then rename over the
    /// target, so a reader sees either the old entry or the new one.
    pub fn write(&self, entry: &CacheEntry) -> Result<()> {
        let mut bytes = serde_json::to_vec_pretty(entry)?;
        bytes.push(b'\n');
        write_atomic(&self.dir, &format!("{}.json", entry.source), &bytes)
    }

    /// Forget a source, e.g. because it no longer applies to this machine.
    pub fn remove(&self, source: &str) {
        let _ = fs::remove_file(self.path_for(source));
    }

    /// Every readable entry, sorted by source. Unreadable or half-foreign
    /// files are skipped: the cache is disposable and must never fail a reader.
    /// Only regular files are opened, so a stray FIFO cannot hang the banner.
    /// Needs no config, so cache-only readers (the banner) keep working when
    /// the config file is broken; see [`crate::config::load_lenient`].
    pub fn read_all(&self) -> Vec<CacheEntry> {
        let Ok(dir) = fs::read_dir(&self.dir) else {
            return Vec::new();
        };
        let mut entries: Vec<CacheEntry> = dir
            .filter_map(|e| e.ok())
            .map(|e| e.path())
            .filter(|p| is_entry_file(p) && p.is_file())
            .filter_map(|p| fs::read(p).ok())
            .filter_map(|bytes| serde_json::from_slice(&bytes).ok())
            .collect();
        entries.sort_by(|a, b| a.source.cmp(&b.source));
        entries
    }
}

/// Replace `dir/name` atomically: write a temporary file beside it, then
/// rename it over the target, so a reader sees the old bytes or the new.
pub fn write_atomic(dir: &Path, name: &str, bytes: &[u8]) -> Result<()> {
    let _writing = writing();
    fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
    let target = dir.join(name);
    let tmp = dir.join(format!(".{name}.{}.tmp", std::process::id()));
    let result = (|| -> Result<()> {
        let mut file = fs::File::create(&tmp)?;
        file.write_all(bytes)?;
        file.sync_all()?;
        fs::rename(&tmp, &target)?;
        Ok(())
    })();
    if result.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    result.with_context(|| format!("writing {}", target.display()))
}

static WRITING: Mutex<()> = Mutex::new(());

/// Held while [`write_atomic`] runs, so a refresh that is told to stop can
/// wait for a write under way rather than leave its temporary file behind.
pub(crate) fn writing() -> MutexGuard<'static, ()> {
    WRITING.lock().unwrap_or_else(PoisonError::into_inner)
}

fn is_entry_file(path: &Path) -> bool {
    let hidden = path
        .file_name()
        .and_then(|n| n.to_str())
        .is_none_or(|n| n.starts_with('.'));
    !hidden && path.extension().is_some_and(|e| e == "json")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::report::{Outcome, Report};

    fn temp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("tazaa-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        dir
    }

    fn entry(source: &str) -> CacheEntry {
        CacheEntry {
            source: source.into(),
            checked_at: 1,
            duration_ms: 2,
            boot_id: None,
            outcome: Outcome::Ok {
                report: Report::default(),
            },
        }
    }

    #[test]
    fn round_trips_and_sorts() {
        let dir = temp_dir("roundtrip");
        let cache = Cache::at(&dir);
        cache.write(&entry("flatpak")).unwrap();
        cache.write(&entry("brew")).unwrap();
        let all = cache.read_all();
        assert_eq!(all, vec![entry("brew"), entry("flatpak")]);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn ignores_partial_and_corrupt_files() {
        let dir = temp_dir("corrupt");
        let cache = Cache::at(&dir);
        cache.write(&entry("flatpak")).unwrap();
        // A writer that died midway leaves only its temporary file behind.
        fs::write(dir.join(".brew.json.123.tmp"), b"{\"source\": \"br").unwrap();
        fs::write(dir.join("junk.json"), b"not json").unwrap();
        assert_eq!(cache.read_all(), vec![entry("flatpak")]);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn missing_directory_reads_as_empty() {
        assert!(Cache::at(temp_dir("missing")).read_all().is_empty());
    }
}
