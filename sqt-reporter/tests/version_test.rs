// SPDX-FileCopyrightText: 2026 Ateleris GmbH
// SPDX-License-Identifier: ESA-PL-permissive-2.4

//! The delivered binaries name the commit they were built from (SRS-CDR-001),
//! and the report proves a run with that same build (SRS-DATA-003).

use std::path::Path;
use std::process::Command;

use sqt_reporter::{build_info, config, orchestrator, report, specs};

/// A minimal configuration and one specification, enough for a run that stops
/// before any job is submitted.
fn config_and_specs(dir: &Path) -> (config::SqtConfig, Vec<specs::TestSpec>) {
    let spec = dir.join("one.spec.yaml");
    std::fs::write(
        &spec,
        "requirement_uid: REQ-V-1\nuse_case: regression\nconstraints:\n  - metric: return_code\n    \
         operator: eq\n    value: 0\n",
    )
    .unwrap();
    let path = dir.join("sqt-reporter.yaml");
    std::fs::write(
        &path,
        format!(
            "project:\n  name: V\n  version: \"1.0\"\ntest_specs:\n  files:\n    - \"{}\"\n\
             runner:\n  url: \"http://127.0.0.1:9\"\nreport:\n  output_dir: \"{}\"\n",
            spec.display(),
            dir.join("out").display()
        ),
    )
    .unwrap();
    let cfg = config::load_config(&path).unwrap();
    let specs = specs::loader::load_specs(
        &cfg.test_specs.files,
        cfg.runner.job_timeout_secs,
        cfg.runner.job_safety_timeout_secs,
    )
    .unwrap();
    (cfg, specs)
}

/// Verifies: SRS-CDR-001
#[test]
fn version_output_names_the_crate_version_describe_and_commit() {
    let out = Command::new(env!("CARGO_BIN_EXE_sqt-reporter"))
        .arg("--version")
        .output()
        .expect("the sqt-reporter binary runs");
    assert!(out.status.success(), "`sqt-reporter --version` exits 0");
    let text = String::from_utf8_lossy(&out.stdout);
    for expected in [env!("CARGO_PKG_VERSION"), build_info::DESCRIBE, build_info::COMMIT] {
        assert!(
            text.contains(expected),
            "`sqt-reporter --version` prints {text:?}, which does not name {expected:?}"
        );
    }
}

/// Verifies: SRS-DATA-003, SRS-CDR-001
#[test]
fn the_report_provenance_names_the_build_commit() {
    let dir = tempfile::tempdir().unwrap();
    let (cfg, specs) = config_and_specs(dir.path());
    let (result, provenance) =
        orchestrator::blocked_run(&specs, &cfg, "stopped", None, false, None, None);

    assert!(
        provenance.sqt_version.starts_with(env!("CARGO_PKG_VERSION")),
        "the report names the crate version: {}",
        provenance.sqt_version
    );
    assert!(
        provenance.sqt_version.contains(build_info::DESCRIBE),
        "the report names the git describe: {}",
        provenance.sqt_version
    );
    assert!(
        provenance.sqt_version.contains(build_info::COMMIT),
        "the report names the commit: {}",
        provenance.sqt_version
    );

    // The provenance reaches the report JSON unchanged.
    let written =
        serde_json::to_value(report::Report::from_run_result(&result, provenance)).unwrap();
    let recorded = written["provenance"]["sqt_version"].as_str().expect("sqt_version in the JSON");
    assert!(recorded.contains(build_info::COMMIT), "report.json's sqt_version: {recorded}");
}
