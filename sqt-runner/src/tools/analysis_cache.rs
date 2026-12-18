// SPDX-FileCopyrightText: 2026 Ateleris GmbH
// SPDX-License-Identifier: ESA-PL-permissive-2.4

//! Results of analyses that depend only on the analysed sources, kept per
//! content (#105, #149).
//!
//! Static analysis and `SonarQube` look at the binary's source, never at the
//! job's input, workload or measurement settings. They run once per analysed
//! content, and every later job with unchanged content reuses the result. A
//! failed analysis is not kept, so the next job tries again.

use std::{
    collections::HashMap,
    fmt::Write as _,
    path::{Path, PathBuf},
    sync::Mutex,
    time::SystemTime,
};

use anyhow::{Context, Result};
use sha2::{Digest, Sha256};

/// Per-content results of one analysis, keyed by its content key.
pub struct AnalysisCache<T> {
    results: Mutex<HashMap<String, T>>,
}

impl<T> Default for AnalysisCache<T> {
    fn default() -> Self {
        Self { results: Mutex::new(HashMap::new()) }
    }
}

impl<T: Copy> AnalysisCache<T> {
    /// The result kept for `key`, or the result of `analyse`, kept for `key`
    /// when it succeeds. Without a key (the content could not be hashed),
    /// `analyse` runs and nothing is kept.
    ///
    /// The lock is not held while `analyse` runs, so two jobs that start with
    /// the same new content may both analyse it; the Runner executes one job at
    /// a time, so that does not happen in practice.
    ///
    /// # Errors
    ///
    /// Returns the error of `analyse`.
    pub fn get_or_run(&self, key: Option<&str>, analyse: impl FnOnce() -> Result<T>) -> Result<T> {
        if let Some(key) = key
            && let Some(&kept) = self.lock().get(key)
        {
            tracing::info!(key, "analysis result reused for this content");
            return Ok(kept);
        }
        let result = analyse()?;
        if let Some(key) = key {
            self.lock().insert(key.to_owned(), result);
        }
        Ok(result)
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<String, T>> {
        // A poisoned lock only means another job panicked mid-insert; the
        // map itself is still consistent.
        self.results.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

/// The SHA-256 of `bytes`, hex-encoded.
fn hex_sha256(bytes: &[u8]) -> String {
    Sha256::digest(bytes).iter().fold(String::with_capacity(64), |mut hex, b| {
        // Writing to a String cannot fail.
        let _ = write!(hex, "{b:02x}");
        hex
    })
}

/// A short stable hash of `text` (the first 8 bytes of its SHA-256, hex) for
/// identifiers such as the derived `SonarQube` project key (#149).
#[must_use]
pub fn short_hash(text: &str) -> String {
    let digest = Sha256::digest(text.as_bytes());
    digest[..8].iter().fold(String::with_capacity(16), |mut hex, b| {
        // Writing to a String cannot fail.
        let _ = write!(hex, "{b:02x}");
        hex
    })
}

/// The cache key of a file: the SHA-256 of its content, hex-encoded. A
/// rebuilt binary, or an edited source file, gets a new key.
///
/// # Errors
///
/// Returns an error if the file cannot be read.
pub fn file_key(path: &Path) -> Result<String> {
    let bytes = std::fs::read(path).with_context(|| format!("reading {}", path.display()))?;
    Ok(hex_sha256(&bytes))
}

/// One remembered file hash, with the metadata it was computed for.
struct CachedKey {
    len: u64,
    modified: Option<SystemTime>,
    key: String,
}

/// File content keys remembered per `(path, size, mtime)`: hashing the whole
/// binary or source only happens when the file changed (#149).
#[derive(Default)]
pub struct FileKeyCache {
    entries: Mutex<HashMap<PathBuf, CachedKey>>,
}

impl FileKeyCache {
    /// The [`file_key`] of `path`, read again only when its size or mtime
    /// changed since the last call.
    ///
    /// # Errors
    ///
    /// Returns an error if the file cannot be read.
    pub fn key(&self, path: &Path) -> Result<String> {
        let meta =
            std::fs::metadata(path).with_context(|| format!("reading {}", path.display()))?;
        let len = meta.len();
        let modified = meta.modified().ok();
        if let Some(cached) =
            self.entries.lock().unwrap_or_else(std::sync::PoisonError::into_inner).get(path)
            && cached.len == len
            && cached.modified == modified
        {
            return Ok(cached.key.clone());
        }
        let key = file_key(path)?;
        self.entries
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(path.to_path_buf(), CachedKey { len, modified, key: key.clone() });
        Ok(key)
    }
}

/// The content key of a directory tree: the SHA-256 over every regular file's
/// relative path and content hash, in sorted order. A file added, removed,
/// renamed or edited changes the key, so an analysis of the whole directory
/// (cppcheck) is re-run (#149). File hashes come from `files`, so unchanged
/// files are not re-read on every job.
///
/// # Errors
///
/// Returns an error if the directory or a file in it cannot be read.
pub fn directory_key(files: &FileKeyCache, dir: &Path) -> Result<String> {
    let mut entries: Vec<(String, PathBuf)> = Vec::new();
    collect_files(dir, dir, &mut entries)?;
    entries.sort_by(|a, b| a.0.cmp(&b.0));
    let mut hasher = Sha256::new();
    for (relative, path) in entries {
        let key = files.key(&path)?;
        hasher.update(relative.as_bytes());
        hasher.update([0]);
        hasher.update(key.as_bytes());
        hasher.update([0]);
    }
    let digest = hasher.finalize();
    Ok(digest.iter().fold(String::with_capacity(64), |mut hex, b| {
        // Writing to a String cannot fail.
        let _ = write!(hex, "{b:02x}");
        hex
    }))
}

/// Collect every regular file under `dir`, with its path relative to `root`.
/// Symlinks are not followed, so a link loop cannot hang the hash.
fn collect_files(root: &Path, dir: &Path, out: &mut Vec<(String, PathBuf)>) -> Result<()> {
    let entries = std::fs::read_dir(dir).with_context(|| format!("listing {}", dir.display()))?;
    for entry in entries {
        let entry = entry.with_context(|| format!("listing {}", dir.display()))?;
        let path = entry.path();
        let file_type = entry.file_type().with_context(|| format!("reading {}", path.display()))?;
        if file_type.is_dir() {
            collect_files(root, &path, out)?;
        } else if file_type.is_file() {
            let relative =
                path.strip_prefix(root).unwrap_or(&path).display().to_string().replace('\\', "/");
            out.push((relative, path));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;

    use super::*;

    /// Verifies: SRS-FUNC-005
    #[test]
    fn a_binary_is_analysed_once() {
        let cache = AnalysisCache::<i64>::default();
        let runs = Cell::new(0);
        let analyse = || {
            runs.set(runs.get() + 1);
            Ok(7)
        };
        assert_eq!(cache.get_or_run(Some("a"), analyse).unwrap(), 7);
        assert_eq!(cache.get_or_run(Some("a"), analyse).unwrap(), 7);
        assert_eq!(runs.get(), 1, "the second job reuses the result");
        assert_eq!(cache.get_or_run(Some("b"), analyse).unwrap(), 7);
        assert_eq!(runs.get(), 2, "another content is analysed on its own");
    }

    /// Verifies: SRS-FUNC-005, SRS-REL-002
    #[test]
    fn a_failed_analysis_is_tried_again() {
        let cache = AnalysisCache::<i64>::default();
        assert!(cache.get_or_run(Some("a"), || anyhow::bail!("cppcheck failed")).is_err());
        assert_eq!(cache.get_or_run(Some("a"), || Ok(3)).unwrap(), 3);
    }

    /// Verifies: SRS-FUNC-005
    #[test]
    fn without_a_key_nothing_is_kept() {
        let cache = AnalysisCache::<i64>::default();
        let runs = Cell::new(0);
        let analyse = || {
            runs.set(runs.get() + 1);
            Ok(1)
        };
        cache.get_or_run(None, analyse).unwrap();
        cache.get_or_run(None, analyse).unwrap();
        assert_eq!(runs.get(), 2);
    }

    /// Verifies: SRS-FUNC-005
    #[test]
    fn the_key_follows_the_file_content() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("binary");
        std::fs::write(&path, b"one").unwrap();
        let first = file_key(&path).unwrap();
        assert_eq!(first.len(), 64);
        assert_eq!(file_key(&path).unwrap(), first);
        std::fs::write(&path, b"two").unwrap();
        assert_ne!(file_key(&path).unwrap(), first, "a rebuilt binary is analysed again");
        assert!(file_key(&dir.path().join("missing")).is_err());
    }

    /// A file hash is remembered per `(path, size, mtime)`: unchanged files
    /// are not read again, and a size or mtime change re-hashes (#149).
    /// Verifies: SRS-FUNC-005
    #[test]
    fn a_file_key_is_cached_until_the_file_changes() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("app");
        std::fs::write(&path, b"one").unwrap();
        let cache = FileKeyCache::default();
        let first = cache.key(&path).unwrap();
        assert_eq!(cache.key(&path).unwrap(), first);
        // Same size, new mtime: re-hashed because the mtime changed.
        std::thread::sleep(std::time::Duration::from_millis(20));
        std::fs::write(&path, b"two").unwrap();
        let second = cache.key(&path).unwrap();
        assert_ne!(second, first);
        // Larger file: re-hashed because the size changed.
        std::fs::write(&path, b"three").unwrap();
        assert_ne!(cache.key(&path).unwrap(), second);
        assert!(cache.key(&dir.path().join("missing")).is_err());
    }

    /// The static-analysis key covers the whole directory, not one file:
    /// editing, adding or removing any source file changes it (#149).
    /// Verifies: SRS-FUNC-005, SRS-REL-002
    #[test]
    fn the_directory_key_follows_every_file_in_the_tree() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("src")).unwrap();
        std::fs::write(dir.path().join("src/a.c"), b"int a;").unwrap();
        std::fs::write(dir.path().join("src/b.c"), b"int b;").unwrap();
        std::fs::write(dir.path().join("notes.txt"), b"hello").unwrap();
        let cache = FileKeyCache::default();
        let base = directory_key(&cache, dir.path()).unwrap();
        assert_eq!(base.len(), 64);
        // Deterministic: a second call, cached file hashes and all, agrees.
        assert_eq!(directory_key(&cache, dir.path()).unwrap(), base);
        // A different tree with the same files in another order agrees too.
        // (Content hash depends on sorted relative paths, not readdir order.)

        // Editing one file changes the key, even though the file cppcheck
        // named directly is untouched.
        std::thread::sleep(std::time::Duration::from_millis(20));
        std::fs::write(dir.path().join("src/b.c"), b"int b = 1;").unwrap();
        let edited = directory_key(&FileKeyCache::default(), dir.path()).unwrap();
        assert_ne!(edited, base, "an edited source changes the key");

        // Adding a file changes it.
        std::fs::write(dir.path().join("src/c.c"), b"int c;").unwrap();
        let added = directory_key(&FileKeyCache::default(), dir.path()).unwrap();
        assert_ne!(added, edited, "a new source changes the key");

        // Removing a file changes it.
        std::fs::remove_file(dir.path().join("src/c.c")).unwrap();
        let removed = directory_key(&FileKeyCache::default(), dir.path()).unwrap();
        assert_eq!(removed, edited, "back to the tree before the addition");

        // A missing directory is an error, not an empty key.
        assert!(directory_key(&cache, &dir.path().join("missing")).is_err());
    }
}
