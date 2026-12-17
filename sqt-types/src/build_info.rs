// SPDX-FileCopyrightText: 2026 Ateleris GmbH
// SPDX-License-Identifier: ESA-PL-permissive-2.4

//! The build stamp: the commit and the `git describe` a binary was built from
//! (SRS-CDR-001, SRS-DATA-003).
//!
//! The release identifier and the delivered artefact must identify the same
//! commit unambiguously (SRS-CDR-001), and every report records the build that
//! produced it (SRS-DATA-003). `sqt-reporter/build.rs` and
//! `sqt-runner/build.rs` call [`emit_build_stamp`]; each crate's `build_info`
//! module reads what rustc was told. What the stamp is when there is no git —
//! a source archive, the CI build image — is decided by [`resolve`], a plain
//! function so that the fallback is tested without git.

use std::path::{Path, PathBuf};
use std::process::Command;

/// The value used when neither the build environment nor git names the commit.
///
/// A source archive has no `.git` and the CI build image has no git; a build
/// there without an override says so instead of inventing a commit.
pub const UNKNOWN: &str = "unknown";

/// Pick one stamped value.
///
/// The override from the build environment (`override_value`) wins over the
/// value read from git (`git_value`), because the release build passes tag
/// and commit explicitly: it runs in an image without git. Surrounding
/// whitespace is trimmed off, an unset or blank value falls through to the
/// other source, and two unusable values give [`UNKNOWN`].
pub fn resolve(override_value: Option<&str>, git_value: Option<&str>) -> String {
    override_value
        .into_iter()
        .chain(git_value)
        .map(str::trim)
        .find(|value| !value.is_empty())
        .map_or_else(|| UNKNOWN.to_owned(), str::to_owned)
}

/// The version string that names a build completely: the crate version, the
/// `git describe` and the full commit stamped by the crate's `build.rs`
/// (SRS-CDR-001).
///
/// For example `0.2.0 (v0.2.0-3-g4f2a1b3, commit 4f2a1b3c…)`. Both binaries
/// print it (`--version`) and record it in the report's provenance
/// (SRS-DATA-003); a build without git and without an override reads
/// `0.2.0 (unknown, commit unknown)`.
///
/// A macro, not a function, so that the value is a `&'static str`: clap takes
/// the version of a command as a constant, and the format has one definition
/// for both crates.
#[macro_export]
macro_rules! build_version {
    () => {
        concat!(
            env!("CARGO_PKG_VERSION"),
            " (",
            env!("SQT_BUILD_DESCRIBE"),
            ", commit ",
            env!("SQT_BUILD_COMMIT"),
            ")"
        )
    };
}

/// Pass the build stamp to rustc (SRS-CDR-001).
///
/// Called from the build scripts of `sqt-reporter` and `sqt-runner`. The
/// stamp comes from the environment when set — `SQT_BUILD_DESCRIBE` and
/// `SQT_BUILD_COMMIT` — else from git in the checkout, else [`UNKNOWN`]. The
/// override wins because the release build sets it: the CI build image has no
/// git.
///
/// Cargo re-runs the build script only when an override changes, or when
/// HEAD, the branch HEAD points at or the tags change, so a rebuilt binary
/// keeps a current stamp without rebuilding on every unrelated change.
///
/// # Panics
///
/// Panics only when stdout is closed: cargo is gone and the build fails.
pub fn emit_build_stamp() {
    let manifest = std::env::var("CARGO_MANIFEST_DIR").ok();
    let dir = manifest.as_deref().map(Path::new);
    let describe = resolve(
        std::env::var("SQT_BUILD_DESCRIBE").ok().as_deref(),
        git(dir, &["describe", "--tags", "--always", "--dirty"]).as_deref(),
    );
    let commit = resolve(
        std::env::var("SQT_BUILD_COMMIT").ok().as_deref(),
        git(dir, &["rev-parse", "HEAD"]).as_deref(),
    );
    println!("cargo:rustc-env=SQT_BUILD_DESCRIBE={describe}");
    println!("cargo:rustc-env=SQT_BUILD_COMMIT={commit}");
    println!("cargo:rerun-if-env-changed=SQT_BUILD_DESCRIBE");
    println!("cargo:rerun-if-env-changed=SQT_BUILD_COMMIT");
    for path in watched_refs(dir) {
        println!("cargo:rerun-if-changed={}", path.display());
    }
}

/// The trimmed stdout of a git command run in `dir`, or `None` when git is
/// not installed or refuses (no checkout, no such ref).
fn git(dir: Option<&Path>, args: &[&str]) -> Option<String> {
    let mut command = Command::new("git");
    command.args(args);
    if let Some(dir) = dir {
        command.current_dir(dir);
    }
    let out = command.output().ok()?;
    if !out.status.success() {
        return None;
    }
    Some(String::from_utf8_lossy(&out.stdout).trim().to_owned())
}

/// The git files whose change can change the stamp: HEAD, the branch HEAD
/// points at (a loose ref, or `packed-refs` once git has packed it) and the
/// tags `git describe` names.
///
/// They are resolved through git, so that a worktree — where `.git` is a file
/// and the refs live in the common directory — is watched as well. Empty when
/// git is unavailable: then only the overrides can change the stamp.
fn watched_refs(dir: Option<&Path>) -> Vec<PathBuf> {
    let Some(head) =
        git(dir, &["rev-parse", "--git-path", "HEAD"]).and_then(|p| absolute(dir, Path::new(&p)))
    else {
        return Vec::new();
    };
    let mut refs = Vec::new();
    if let Some(git_dir) = head.parent()
        && let Some(packed) = absolute(dir, &git_dir.join("packed-refs"))
    {
        refs.push(packed);
    }
    let branch = std::fs::read_to_string(&head)
        .ok()
        .and_then(|text| text.trim().strip_prefix("ref: ").map(str::to_owned));
    if let Some(name) = branch
        && let Some(path) = git(dir, &["rev-parse", "--git-path", &name])
        && let Some(path) = absolute(dir, Path::new(&path))
    {
        refs.push(path);
    }
    if let Some(tags) = git(dir, &["rev-parse", "--git-path", "refs/tags"])
        .and_then(|p| absolute(dir, Path::new(&p)))
    {
        refs.push(tags);
    }
    refs.push(head);
    refs
}

/// The existing file or directory at `path` as an absolute path. A relative
/// path is taken relative to `dir`, the package directory the build script
/// runs in; `None` when nothing is there.
fn absolute(dir: Option<&Path>, path: &Path) -> Option<PathBuf> {
    let path = if path.is_absolute() {
        path.to_path_buf()
    } else {
        dir.unwrap_or(Path::new(".")).join(path)
    };
    std::fs::canonicalize(path).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Verifies: SRS-CDR-001
    #[test]
    fn the_override_wins_over_the_git_value() {
        assert_eq!(resolve(Some("v0.2.0"), Some("v0.2.0-3-g4f2a1b3")), "v0.2.0");
        assert_eq!(resolve(Some(" 4f2a1b3\n"), Some("abc")), "4f2a1b3");
    }

    /// Verifies: SRS-CDR-001
    #[test]
    fn the_git_value_is_used_when_there_is_no_override() {
        assert_eq!(resolve(None, Some(" v0.2.0-3-g4f2a1b3\n")), "v0.2.0-3-g4f2a1b3");
        assert_eq!(resolve(Some("   "), Some("4f2a1b3")), "4f2a1b3");
        assert_eq!(resolve(Some(""), Some("4f2a1b3")), "4f2a1b3");
    }

    /// Verifies: SRS-CDR-001
    #[test]
    fn an_unstamped_build_says_unknown() {
        assert_eq!(resolve(None, None), UNKNOWN);
        assert_eq!(resolve(Some(""), None), UNKNOWN);
        assert_eq!(resolve(Some(" \t"), Some("  ")), UNKNOWN);
    }
}
