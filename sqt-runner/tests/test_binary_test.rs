// SPDX-FileCopyrightText: 2026 Ateleris GmbH
// SPDX-License-Identifier: ESA-PL-permissive-2.4

//! The `sqt-test-binary` fixture emits a valid output array for every
//! workload type of the built-in workload set (SRS-FUNC-022), one entry per
//! input item, and keeps its plain output for any other input.

use std::process::{Command, Stdio};

/// Run the fixture binary with `--read-input` and `input` on stdin.
fn run(input: &str) -> (bool, String) {
    let mut child = Command::new(env!("CARGO_BIN_EXE_sqt-test-binary"))
        .arg("--read-input")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .expect("spawn sqt-test-binary");
    {
        use std::io::Write as _;
        child.stdin.as_mut().unwrap().write_all(input.as_bytes()).unwrap();
    }
    let output = child.wait_with_output().expect("wait for sqt-test-binary");
    (output.status.success(), String::from_utf8_lossy(&output.stdout).trim().to_string())
}

/// Verifies: SRS-FUNC-022
#[test]
fn every_workload_type_has_a_valid_output() {
    for workload_type in [
        "classification",
        "image_classification",
        "object_detection",
        "pixel_segmentation",
        "regression",
        "time_series_forecasting",
    ] {
        let input =
            format!(r#"{{"workload_type":"{workload_type}","items":[{{"id":0}},{{"id":1}}]}}"#);
        let (ok, stdout) = run(&input);
        assert!(ok, "{workload_type}: exited non-zero: {stdout}");
        let parsed: serde_json::Value = serde_json::from_str(&stdout)
            .unwrap_or_else(|e| panic!("{workload_type}: output is not JSON: {e}: {stdout}"));
        assert_eq!(
            parsed.as_array().map_or(0, Vec::len),
            2,
            "{workload_type}: one entry per input item"
        );
    }
    // The outputs match the built-in workloads' reference shapes.
    let (_, classification) = run(r#"{"workload_type":"classification","items":[{},{}]}"#);
    let parsed: serde_json::Value = serde_json::from_str(&classification).unwrap();
    assert_eq!(parsed[0]["label"], "cat");
    assert!(parsed[0]["confidence"].is_number());

    let (_, boxes) = run(r#"{"workload_type":"object_detection","items":[{}]}"#);
    let parsed: serde_json::Value = serde_json::from_str(&boxes).unwrap();
    assert_eq!(parsed[0][0]["label"], "car");

    let (_, ts) = run(r#"{"workload_type":"time_series_forecasting","items":[{}]}"#);
    let parsed: serde_json::Value = serde_json::from_str(&ts).unwrap();
    assert_eq!(parsed[0].as_array().map_or(0, Vec::len), 3);
}

/// Verifies: SRS-FUNC-022
#[test]
fn unknown_workload_type_is_refused_and_plain_input_keeps_the_plain_output() {
    let (ok, _) = run(r#"{"workload_type":"depth_estimation","items":[]}"#);
    assert!(!ok, "an unknown workload type must fail");
    let (ok, stdout) = run("plain text input");
    assert!(ok);
    assert_eq!(stdout, "hello world");
}
