// SPDX-FileCopyrightText: 2026 Ateleris GmbH
// SPDX-License-Identifier: ESA-PL-permissive-2.4

//! The build stamp of this binary: the `git describe`, the commit and the
//! version string a run is reported with (SRS-CDR-001, SRS-DATA-003).
//!
//! `build.rs` stamps the values; see [`sqt_types::build_info`].

/// The `git describe --tags --always --dirty` of the build, or `unknown`
/// when the build had neither git nor an override.
pub const DESCRIBE: &str = env!("SQT_BUILD_DESCRIBE");

/// The full commit SHA of the build, or `unknown` when the build had neither
/// git nor an override.
pub const COMMIT: &str = env!("SQT_BUILD_COMMIT");

/// The version string of this binary: the crate version, [`DESCRIBE`] and
/// [`COMMIT`] (SRS-CDR-001).
///
/// `sqt --version` prints it and the report's `provenance.sqt_version`
/// records it, so the report names the exact build that produced it
/// (SRS-DATA-003).
pub const VERSION: &str = sqt_types::build_version!();

/// [`VERSION`] as an owned string, for the report and the logs.
pub fn version() -> String {
    VERSION.to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Verifies: SRS-CDR-001
    #[test]
    fn the_build_carries_a_describe_and_a_commit() {
        assert!(!DESCRIBE.trim().is_empty(), "the describe stamp is empty");
        assert!(!COMMIT.trim().is_empty(), "the commit stamp is empty");
    }

    /// Verifies: SRS-CDR-001
    #[test]
    fn the_version_string_names_the_version_the_describe_and_the_commit() {
        assert_eq!(
            version(),
            format!("{} ({DESCRIBE}, commit {COMMIT})", env!("CARGO_PKG_VERSION"))
        );
    }
}
