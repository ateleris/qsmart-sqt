// SPDX-FileCopyrightText: 2026 Ateleris GmbH
// SPDX-License-Identifier: ESA-PL-permissive-2.4

//! The build stamp of this binary: the `git describe`, the commit and the
//! version string the Runner reports as `runner_version` (SRS-CDR-001,
//! SRS-DATA-003).
//!
//! `build.rs` stamps the values (`SQT_BUILD_DESCRIBE`, `SQT_BUILD_COMMIT`);
//! see [`sqt_types::build_info`].

/// The version string of this binary: the crate version, the `git describe`
/// and the commit (SRS-CDR-001).
///
/// `sqt-runner --version` prints it and `GET /api/v1/version` reports it as
/// `runner_version`, which the Orchestrator stamps into the report's
/// provenance (SRS-DATA-003).
pub const VERSION: &str = sqt_types::build_version!();

#[cfg(test)]
mod tests {
    use super::*;

    /// Verifies: SRS-CDR-001
    #[test]
    fn the_build_carries_a_stamped_describe_and_commit() {
        assert!(!env!("SQT_BUILD_DESCRIBE").trim().is_empty(), "the describe stamp is empty");
        assert!(!env!("SQT_BUILD_COMMIT").trim().is_empty(), "the commit stamp is empty");
    }

    /// Verifies: SRS-CDR-001
    #[test]
    fn the_version_string_names_the_version_the_describe_and_the_commit() {
        assert_eq!(
            VERSION,
            format!(
                "{} ({}, commit {})",
                env!("CARGO_PKG_VERSION"),
                env!("SQT_BUILD_DESCRIBE"),
                env!("SQT_BUILD_COMMIT")
            )
        );
    }
}
