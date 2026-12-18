// SPDX-FileCopyrightText: 2026 Ateleris GmbH
// SPDX-License-Identifier: ESA-PL-permissive-2.4

//! The example configuration and specifications under `examples/` load with
//! the current parser, so the files operators start from stay valid.

use std::path::Path;

use sqt_reporter::{config, specs};

fn examples() -> &'static Path {
    Path::new(concat!(env!("CARGO_MANIFEST_DIR"), "/../examples"))
}

/// Verifies: SRS-FUNC-001, SRS-FUNC-003, SRS-FUNC-013
#[test]
fn example_configuration_and_every_example_spec_load() {
    let cfg = config::load_config(&examples().join("sqt-reporter.example.yaml"))
        .expect("examples/sqt-reporter.example.yaml loads");
    let loaded = specs::loader::load_specs_with_profile(
        &cfg.test_specs.files,
        cfg.runner.job_timeout_secs,
        cfg.runner.job_safety_timeout_secs,
        cfg.api_profile_loaded.as_ref().map(|profile| &profile.profile),
    )
    .expect("every spec listed in the example configuration loads");
    assert_eq!(loaded.len(), cfg.test_specs.files.len(), "one specification per file");

    // The example configuration selects every built-in workload.
    assert_eq!(cfg.workloads_loaded.len(), 6, "the example config sets builtin: all");
    for workload in &cfg.workloads_loaded {
        assert!(workload.workload_id.starts_with("sqt.builtin."), "{}", workload.workload_id);
    }

    // Spec files in examples/specs that the configuration does not list load too.
    for entry in std::fs::read_dir(examples().join("specs")).unwrap() {
        let path = entry.unwrap().path();
        if path.extension().is_some_and(|e| e == "yaml") {
            specs::loader::load_specs_with_profile(
                std::slice::from_ref(&path),
                60,
                14_400,
                cfg.api_profile_loaded.as_ref().map(|profile| &profile.profile),
            )
            .unwrap_or_else(|e| panic!("{} does not load: {e:#}", path.display()));
        }
    }
}
