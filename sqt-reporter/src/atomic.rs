// SPDX-FileCopyrightText: 2026 Ateleris GmbH
// SPDX-License-Identifier: ESA-PL-permissive-2.4

//! Atomic output writes (#157).
//!
//! Every file a run writes is written to a temporary file in the same
//! directory, flushed to storage (`fsync`) and renamed over its target. A
//! reader therefore never sees a half-written file, an interrupted run leaves
//! no partial output behind, and a failed write leaves the previous state (or
//! no file) rather than a truncated one.

use std::{
    io::{self, Write as _},
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
};

use anyhow::{Context as _, Result};

/// Sequence for temporary file names, so two writes in the same directory
/// never pick the same temporary name.
static TEMP_SEQ: AtomicU64 = AtomicU64::new(0);

/// Write `bytes` to `path` atomically: temporary file in the same directory,
/// `fsync`, then rename.
///
/// Parent directories are created when missing.
///
/// # Errors
///
/// Returns an error naming `path` if the directory, temporary file, write,
/// `fsync` or rename fails.
pub fn write(path: &Path, bytes: &[u8]) -> Result<()> {
    write_with(path, |file| file.write_all(bytes))
}

/// Write `path` atomically with a closure that streams the content into the
/// temporary file (for outputs too large to hold in memory, e.g. the QDP
/// archive).
///
/// Parent directories are created when missing. The closure runs on a file in
/// the directory of `path`; its content is `fsync`ed and renamed over `path`
/// when it returns `Ok(())`. A failure removes the temporary file and leaves
/// `path` untouched.
///
/// # Errors
///
/// Returns an error naming `path` if the directory, temporary file, write,
/// `fsync` or rename fails.
pub fn write_with<F>(path: &Path, writer: F) -> Result<()>
where
    F: FnOnce(&mut std::fs::File) -> io::Result<()>,
{
    let parent = parent_dir(path);
    std::fs::create_dir_all(parent)
        .with_context(|| format!("cannot create directory {}", parent.display()))?;
    let tmp = temp_path(path);
    let result = (|| -> Result<()> {
        let mut file = std::fs::File::create(&tmp)
            .with_context(|| format!("cannot create temporary file {}", tmp.display()))?;
        writer(&mut file).with_context(|| format!("cannot write {}", path.display()))?;
        file.sync_all().with_context(|| format!("cannot fsync {}", tmp.display()))?;
        drop(file);
        std::fs::rename(&tmp, path)
            .with_context(|| format!("cannot replace {}", path.display()))?;
        Ok(())
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&tmp);
    } else if let Ok(dir) = std::fs::File::open(parent) {
        // Best effort: persist the rename in the directory entry.
        let _ = dir.sync_all();
    }
    result
}

/// The directory that must hold the temporary file: `path`'s parent, or the
/// current directory for a bare relative file name.
fn parent_dir(path: &Path) -> &Path {
    match path.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent,
        _ => Path::new("."),
    }
}

/// A unique temporary path beside `path`, hidden and clearly temporary.
fn temp_path(path: &Path) -> PathBuf {
    let seq = TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let name =
        path.file_name().map_or_else(|| "output".to_owned(), |n| n.to_string_lossy().into_owned());
    path.with_file_name(format!(".{name}.{}-{seq}.tmp", std::process::id()))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Verifies: SRS-FUNC-008
    #[test]
    fn write_replaces_the_target_and_leaves_no_temporary_file() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("sub/report.json");
        write(&target, b"first").unwrap();
        write(&target, b"second").unwrap();

        assert_eq!(std::fs::read(&target).unwrap(), b"second");
        let left: Vec<String> = std::fs::read_dir(target.parent().unwrap())
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        assert_eq!(left, ["report.json"], "no temporary file may remain");
    }

    /// Verifies: SRS-FUNC-008
    #[test]
    fn a_failed_write_leaves_no_partial_file_and_names_the_target() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("out.bin");
        // A directory at the target path makes the rename fail.
        std::fs::create_dir(&target).unwrap();

        let err = write(&target, b"content").expect_err("renaming over a directory must fail");

        let message = format!("{err:#}");
        assert!(message.contains("out.bin"), "the message must name the target: {message}");
        assert!(target.is_dir(), "the target must be untouched");
        let left: Vec<String> = std::fs::read_dir(dir.path())
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        assert_eq!(left, ["out.bin"], "the temporary file must be removed: {left:?}");
    }
}
