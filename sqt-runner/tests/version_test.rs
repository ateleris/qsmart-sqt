// SPDX-FileCopyrightText: 2026 Ateleris GmbH
// SPDX-License-Identifier: ESA-PL-permissive-2.4

//! The Runner binary names the commit it was built from (SRS-CDR-001): its
//! `--version` and, through the same stamp, the `runner_version` of its
//! responses (SRS-DATA-003).

use std::process::Command;

/// Verifies: SRS-CDR-001
#[test]
fn version_output_names_the_crate_version_describe_and_commit() {
    let out = Command::new(env!("CARGO_BIN_EXE_sqt-runner"))
        .arg("--version")
        .output()
        .expect("the sqt-runner binary runs");
    assert!(out.status.success(), "`sqt-runner --version` exits 0");
    let text = String::from_utf8_lossy(&out.stdout);
    for expected in
        [env!("CARGO_PKG_VERSION"), env!("SQT_BUILD_DESCRIBE"), env!("SQT_BUILD_COMMIT")]
    {
        assert!(
            text.contains(expected),
            "`sqt-runner --version` prints {text:?}, which does not name {expected:?}"
        );
    }
}
