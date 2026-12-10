// SPDX-FileCopyrightText: 2026 Ateleris GmbH
// SPDX-License-Identifier: ESA-PL-permissive-2.4

//! Results of the analyses that depend only on the binary, kept per binary
//! (#105).
//!
//! Static analysis and `SonarQube` look at the binary's source, never at the
//! job's input, workload or measurement settings. They run once per binary,
//! and every later job with the same binary reuses the result. A failed
//! analysis is not kept, so the next job tries again.

use std::{collections::HashMap, fmt::Write as _, path::Path, sync::Mutex};

use anyhow::{Context, Result};
use sha2::{Digest, Sha256};

/// Per-binary results of one analysis, keyed by [`file_key`].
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
    /// when it succeeds. Without a key (the binary could not be read),
    /// `analyse` runs and nothing is kept.
    ///
    /// The lock is not held while `analyse` runs, so two jobs that start with
    /// the same new binary may both analyse it; the Runner executes one job at
    /// a time, so that does not happen in practice.
    ///
    /// # Errors
    ///
    /// Returns the error of `analyse`.
    pub fn get_or_run(&self, key: Option<&str>, analyse: impl FnOnce() -> Result<T>) -> Result<T> {
        if let Some(key) = key
            && let Some(&kept) = self.lock().get(key)
        {
            tracing::info!(key, "analysis result reused for this binary");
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

/// The cache key of a file: the SHA-256 of its content, hex-encoded. A
/// rebuilt binary, or an edited source file, gets a new key.
///
/// # Errors
///
/// Returns an error if the file cannot be read.
pub fn file_key(path: &Path) -> Result<String> {
    let bytes = std::fs::read(path).with_context(|| format!("reading {}", path.display()))?;
    Ok(Sha256::digest(&bytes).iter().fold(String::with_capacity(64), |mut hex, b| {
        // Writing to a String cannot fail.
        let _ = write!(hex, "{b:02x}");
        hex
    }))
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
        assert_eq!(runs.get(), 2, "another binary is analysed on its own");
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
}
