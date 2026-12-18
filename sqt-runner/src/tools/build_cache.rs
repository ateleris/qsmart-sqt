// SPDX-FileCopyrightText: 2026 Ateleris GmbH
// SPDX-License-Identifier: ESA-PL-permissive-2.4

//! Reuse of an instrumented build across jobs (#149).
//!
//! The Runner compiles the main program once per job in the reference
//! configuration; identical sources and build settings (instrumentation flags
//! included) are rebuilt unnecessarily. A successful build is kept in a cache
//! directory under the workspace root, keyed by a content hash of everything
//! the compiler reads plus the build configuration, and copied into the next
//! job's workspace when nothing changed. Any change — source edit, new
//! header, changed flags, rebuilt engine library, another instrumentation —
//! gives a new key and a fresh compile.

use std::{
    fmt::Write as _,
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
};

use anyhow::{Context, Result};
use sha2::{Digest, Sha256};

use crate::config::BuildConfig;
use crate::tools::analysis_cache::{FileKeyCache, directory_key};

/// Name of the cache directory under the Runner's workspace root. The leading
/// dot keeps it out of the startup sweep of stale job workspaces.
pub const CACHE_DIR_NAME: &str = ".build-cache";

/// Distinguishes the temporary directories of concurrent stores.
static NEXT_TMP: AtomicU64 = AtomicU64::new(1);

/// The content key of a build: the build configuration (image, compiler, flags,
/// include and source directories) and the content of the source directory,
/// every include directory, the source file and the engine library.
///
/// # Errors
///
/// Returns an error when one of the inputs cannot be read; the caller then
/// compiles without the cache.
pub fn key(files: &FileKeyCache, build: &BuildConfig, flags: &[&str]) -> Result<String> {
    let mut hasher = Sha256::new();
    let mut field = |text: &str| {
        hasher.update(text.as_bytes());
        hasher.update([0]);
    };
    field("image");
    field(&build.image);
    field("compiler");
    field(&build.compiler);
    field("flags");
    for flag in flags {
        field(flag);
    }
    field("extra_flags");
    for flag in &build.extra_flags {
        field(flag);
    }
    field("source");
    field(&build.source);
    let source_path = Path::new(&build.source);
    field(&files.key(source_path)?);
    let source_dir = source_path.parent().unwrap_or(Path::new("/"));
    field("source_dir");
    field(&directory_key(files, source_dir)?);
    field("include_dirs");
    for dir in &build.include_dirs {
        field(dir);
        field(&directory_key(files, Path::new(dir))?);
    }
    field("engine_lib");
    field(&build.engine_lib);
    field(&files.key(Path::new(&build.engine_lib))?);
    let digest = hasher.finalize();
    Ok(digest.iter().fold(String::with_capacity(64), |mut hex, b| {
        // Writing to a String cannot fail.
        let _ = write!(hex, "{b:02x}");
        hex
    }))
}

/// The cache entry directory of `key` under `cache_root`.
fn entry_dir(cache_root: &Path, key: &str) -> PathBuf {
    cache_root.join(key)
}

/// Copy a cached build of `key` into `workspace`, if one is present: the
/// executable as `binary` and the engine library under its own file name.
/// Returns `true` when both were copied.
pub fn restore(cache_root: &Path, key: &str, workspace: &Path, engine_lib_name: &str) -> bool {
    let entry = entry_dir(cache_root, key);
    let (cached_binary, cached_lib) = (entry.join("binary"), entry.join(engine_lib_name));
    if !cached_binary.is_file() || !cached_lib.is_file() {
        return false;
    }
    let restored = std::fs::copy(&cached_binary, workspace.join("binary"))
        .and_then(|_| std::fs::copy(&cached_lib, workspace.join(engine_lib_name)));
    match restored {
        Ok(_) => {
            tracing::info!(key, "reusing the cached build");
            true
        }
        Err(e) => {
            tracing::warn!(key, error = %e, "could not copy the cached build; compiling instead");
            let _ = std::fs::remove_file(workspace.join("binary"));
            let _ = std::fs::remove_file(workspace.join(engine_lib_name));
            false
        }
    }
}

/// Keep the build in `workspace` (its `binary` and its engine library) in the
/// cache under `key`, for later jobs. Errors are logged and not fatal: the
/// job's own compile succeeded.
pub fn store(cache_root: &Path, key: &str, workspace: &Path, engine_lib_name: &str) {
    if let Err(e) = try_store(cache_root, key, workspace, engine_lib_name) {
        tracing::warn!(key, error = %format!("{e:#}"), "could not cache the build");
    }
}

fn try_store(cache_root: &Path, key: &str, workspace: &Path, engine_lib_name: &str) -> Result<()> {
    let entry = entry_dir(cache_root, key);
    if entry.is_dir() {
        return Ok(());
    }
    std::fs::create_dir_all(cache_root)
        .with_context(|| format!("creating {}", cache_root.display()))?;
    let tmp = cache_root.join(format!(".tmp-{key}-{}", NEXT_TMP.fetch_add(1, Ordering::Relaxed)));
    let copied = std::fs::create_dir_all(&tmp)
        .with_context(|| format!("creating {}", tmp.display()))
        .and_then(|()| {
            std::fs::copy(workspace.join("binary"), tmp.join("binary"))
                .with_context(|| "copying the built binary into the cache")?;
            std::fs::copy(workspace.join(engine_lib_name), tmp.join(engine_lib_name))
                .with_context(|| "copying the engine library into the cache")?;
            Ok(())
        });
    if let Err(e) = copied {
        let _ = std::fs::remove_dir_all(&tmp);
        return Err(e);
    }
    match std::fs::rename(&tmp, &entry) {
        Ok(()) => {
            tracing::info!(key, "cached the build");
            Ok(())
        }
        Err(_) if entry.is_dir() => {
            // Another job cached the same build first; that entry is as good.
            let _ = std::fs::remove_dir_all(&tmp);
            Ok(())
        }
        Err(e) => {
            let _ = std::fs::remove_dir_all(&tmp);
            Err(e).with_context(|| format!("moving the build into {}", entry.display()))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn build_config(source: &Path, engine_lib: &Path) -> BuildConfig {
        BuildConfig {
            image: "gcc:14".into(),
            source: source.display().to_string(),
            engine_lib: engine_lib.display().to_string(),
            compiler: "g++".into(),
            extra_flags: vec!["-DFOO=1".into()],
            include_dirs: vec![],
            compile_timeout_secs: None,
        }
    }

    fn fixture() -> (tempfile::TempDir, BuildConfig) {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("src")).unwrap();
        std::fs::write(dir.path().join("src/main.cpp"), "int main() { return 0; }\n").unwrap();
        std::fs::write(dir.path().join("libengine.so"), b"engine-v1").unwrap();
        let build =
            build_config(&dir.path().join("src/main.cpp"), &dir.path().join("libengine.so"));
        (dir, build)
    }

    /// The build key follows the source content and the build configuration,
    /// and includes the instrumentation flags (#149).
    /// Verifies: SRS-FUNC-005
    #[test]
    fn the_build_key_follows_sources_flags_and_configuration() {
        let (dir, build) = fixture();
        let files = FileKeyCache::default();
        let base = key(&files, &build, &["-O2"]).unwrap();
        assert_eq!(base.len(), 64);
        assert_eq!(key(&files, &build, &["-O2"]).unwrap(), base, "stable while unchanged");

        // Another instrumentation (other flags) is another build.
        assert_ne!(key(&files, &build, &["-g", "-O1"]).unwrap(), base);

        // Editing the source invalidates it.
        std::thread::sleep(std::time::Duration::from_millis(20));
        std::fs::write(dir.path().join("src/main.cpp"), "int main() { return 1; }\n").unwrap();
        let edited = key(&files, &build, &["-O2"]).unwrap();
        assert_ne!(edited, base);
        // A new header next to the source invalidates it too.
        std::fs::write(dir.path().join("src/extra.h"), "#define X 1\n").unwrap();
        assert_ne!(key(&files, &build, &["-O2"]).unwrap(), edited);

        // A changed compiler flag or rebuilt engine library invalidates it.
        let before_flags = key(&files, &build, &["-O2"]).unwrap();
        let mut other_flags = build.clone();
        other_flags.extra_flags.push("-O3".into());
        assert_ne!(key(&files, &other_flags, &["-O2"]).unwrap(), before_flags);
        std::thread::sleep(std::time::Duration::from_millis(20));
        std::fs::write(dir.path().join("libengine.so"), b"engine-v2").unwrap();
        assert_ne!(key(&files, &build, &["-O2"]).unwrap(), before_flags);
    }

    /// A cached build is restored into the next job's workspace: the binary
    /// and the engine library, with the executable bit (#149).
    /// Verifies: SRS-FUNC-005, SRS-INST-001
    #[test]
    fn a_cached_build_is_stored_and_restored() {
        use std::os::unix::fs::PermissionsExt as _;
        let dir = tempfile::tempdir().unwrap();
        let cache = dir.path().join(CACHE_DIR_NAME);
        let first = dir.path().join("job-1");
        std::fs::create_dir(&first).unwrap();
        let binary = first.join("binary");
        std::fs::write(&binary, b"\x7fELF fake binary").unwrap();
        std::fs::set_permissions(&binary, std::fs::Permissions::from_mode(0o755)).unwrap();
        std::fs::write(first.join("libengine.so"), b"engine").unwrap();

        assert!(!restore(&cache, "k", &first, "libengine.so"), "nothing cached yet");
        store(&cache, "k", &first, "libengine.so");
        let second = dir.path().join("job-2");
        std::fs::create_dir(&second).unwrap();
        assert!(restore(&cache, "k", &second, "libengine.so"));
        assert_eq!(std::fs::read(second.join("binary")).unwrap(), b"\x7fELF fake binary");
        assert_eq!(std::fs::read(second.join("libengine.so")).unwrap(), b"engine");
        let mode = std::fs::metadata(second.join("binary")).unwrap().permissions().mode();
        assert!(mode & 0o111 != 0, "the executable bit is kept: {mode:o}");
        // Another key has no entry.
        assert!(!restore(&cache, "other", &second, "libengine.so"));
    }
}
