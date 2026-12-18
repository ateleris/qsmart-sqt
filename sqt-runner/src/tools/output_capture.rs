// SPDX-FileCopyrightText: 2026 Ateleris GmbH
// SPDX-License-Identifier: ESA-PL-permissive-2.4

//! Capture the binary-under-test's inference output into a `JobOutput`
//! (F-H1, SRS-FUNC-016/017, SRS-REL-004).
//!
//! The reference runner treats the binary's **stdout** as its inference
//! output. Whatever the binary prints is surfaced to the reporter so it can
//! compute precision/accuracy against a reference and record output
//! consistency — logic that was previously dead because the runner always
//! returned `output: null`.

use sqt_types::JobOutput;
use sqt_types::OutputType;
use sqt_types::canonical::outputs_checksum;

/// Build a [`JobOutput`] from the binary's captured stdout.
///
/// A finished job always has an output block: stdout that is empty or only
/// whitespace gives `outputs: []` with the checksum of `[]`, so "the binary
/// returned nothing" is a result, not a missing field (#57).
/// `output_type` is the job workload's mapped output type (contract 3.0,
/// #53).
///
/// `result_consistent` says whether every measured run of the job wrote the
/// same output (see [`super::repetition::combine`]).
pub fn build_job_output(
    output_type: OutputType,
    stdout: &[u8],
    result_consistent: bool,
) -> JobOutput {
    let outputs = parse_outputs(&String::from_utf8_lossy(stdout));
    JobOutput {
        output_type,
        result_consistent,
        outputs_checksum: Some(outputs_checksum(&outputs)),
        outputs: Some(outputs),
    }
}

/// The number of inference results in one run's stdout, for the throughput:
/// the length of a JSON array, else 1 (also for no output).
pub fn output_count(stdout: &[u8]) -> usize {
    parse_outputs(&String::from_utf8_lossy(stdout)).len().max(1)
}

/// Interpret the binary's stdout as a list of per-inference outputs.
///
/// - A JSON array becomes the outputs vector as-is.
/// - Any other single JSON value becomes a one-element vector.
/// - Non-JSON text becomes a one-element vector holding the trimmed text as a
///   JSON string, so the reporter always has something to compare/record.
///
/// - Empty or whitespace-only input becomes an empty vector.
fn parse_outputs(text: &str) -> Vec<serde_json::Value> {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return Vec::new();
    }
    match serde_json::from_str::<serde_json::Value>(trimmed) {
        Ok(serde_json::Value::Array(items)) => items,
        Ok(value) => vec![value],
        Err(_) => vec![serde_json::Value::String(trimmed.to_string())],
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Verifies: SRS-REL-004, SRS-FUNC-019
    #[test]
    fn json_array_stdout_becomes_outputs_vector() {
        let out = build_job_output(
            OutputType::ClassificationLabels,
            br#"[{"label":"cat"},{"label":"dog"}]"#,
            true,
        );
        let outputs = out.outputs.expect("outputs present");
        assert_eq!(outputs.len(), 2);
        assert_eq!(outputs[0]["label"], "cat");
        assert!(out.result_consistent);
        assert_eq!(out.output_type, OutputType::ClassificationLabels);
    }

    /// Verifies: SRS-REL-004, SRS-FUNC-019
    #[test]
    fn single_json_object_becomes_one_element_vector() {
        let out = build_job_output(OutputType::RegressionValues, br#"{"prediction":0.87}"#, true);
        let outputs = out.outputs.unwrap();
        assert_eq!(outputs.len(), 1);
        assert_eq!(outputs[0]["prediction"], 0.87);
        assert_eq!(out.output_type, OutputType::RegressionValues);
    }

    /// Verifies: SRS-REL-004
    #[test]
    fn non_json_stdout_is_wrapped_as_string() {
        let out = build_job_output(OutputType::RegressionValues, b"hello world\n", true);
        let outputs = out.outputs.unwrap();
        assert_eq!(outputs, vec![serde_json::Value::String("hello world".to_string())]);
    }

    /// A binary that prints nothing still yields an output block: an empty
    /// `outputs`, the checksum of `[]` and `result_consistent` (#57).
    /// Verifies: SRS-REL-004
    #[test]
    fn empty_or_whitespace_stdout_yields_an_empty_output() {
        for stdout in [&b""[..], b"   \n\t "] {
            let out = build_job_output(OutputType::RegressionValues, stdout, true);
            assert_eq!(out.outputs, Some(Vec::new()));
            assert_eq!(out.outputs_checksum.as_deref(), Some(outputs_checksum(&[]).as_str()));
            assert!(out.result_consistent);
            let wire = serde_json::to_value(&out).unwrap();
            assert_eq!(wire["outputs"], serde_json::json!([]), "{wire}");
        }
    }

    /// No output still counts as one result for the throughput, so that it
    /// is never divided by zero.
    /// Verifies: SRS-FUNC-005
    #[test]
    fn no_output_counts_as_one_result() {
        assert_eq!(output_count(b""), 1);
        assert_eq!(output_count(b"[1,2,3]"), 3);
    }

    /// The checksum is the contract's: SHA-256 over the canonical JSON of
    /// `outputs`, so a client recomputes it from the response alone. Runs are
    /// compared for `result_consistent` on their raw output, not on it.
    /// Verifies: SRS-IF-001, SRS-REL-004
    #[test]
    fn checksum_is_recomputable_from_the_response() {
        let out = build_job_output(
            OutputType::ClassificationLabels,
            b"[{\"label\":\"cat\",\"confidence\":0.983}]\n",
            true,
        );
        let wire = serde_json::to_string(&out).unwrap();
        let received: JobOutput = serde_json::from_str(&wire).unwrap();
        let checksum = received.outputs_checksum.as_deref().unwrap();
        assert_eq!(checksum.len(), 64);
        assert_eq!(checksum, outputs_checksum(received.outputs.as_deref().unwrap()));
        // The canonical JSON is [{"confidence":0.983,"label":"cat"}].
        assert_eq!(checksum, "5b165c22ccb96ef5523a2be70faf115cb4f49fccc665246f2e1a1624bd6b853f");
    }

    /// Verifies: SRS-REL-004
    #[test]
    fn identical_bytes_share_a_checksum() {
        let a = build_job_output(OutputType::RegressionValues, b"same output", true);
        let b = build_job_output(OutputType::RegressionValues, b"same output", true);
        assert_eq!(a.outputs_checksum, b.outputs_checksum);
    }
}
