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
use sqt_types::canonical::outputs_checksum;

/// Build a [`JobOutput`] from the binary's captured stdout.
///
/// Returns `None` when the binary produced no stdout (nothing to report).
/// `output_type` is a caller-supplied semantic label (the workload type).
///
/// `result_consistent` says whether every measured run of the job wrote the
/// same output (see [`super::repetition::combine`]).
pub fn build_job_output(
    output_type: &str,
    stdout: &[u8],
    result_consistent: bool,
) -> Option<JobOutput> {
    if stdout.iter().all(u8::is_ascii_whitespace) {
        return None;
    }
    let outputs = parse_outputs(&String::from_utf8_lossy(stdout))?;
    Some(JobOutput {
        output_type: output_type.to_string(),
        result_consistent,
        outputs_checksum: Some(outputs_checksum(&outputs)),
        outputs: Some(outputs),
    })
}

/// The number of inference results in one run's stdout, for the throughput:
/// the length of a JSON array, else 1.
pub fn output_count(stdout: &[u8]) -> usize {
    parse_outputs(&String::from_utf8_lossy(stdout)).map_or(1, |v| v.len().max(1))
}

/// Interpret the binary's stdout as a list of per-inference outputs.
///
/// - A JSON array becomes the outputs vector as-is.
/// - Any other single JSON value becomes a one-element vector.
/// - Non-JSON text becomes a one-element vector holding the trimmed text as a
///   JSON string, so the reporter always has something to compare/record.
///
/// Returns `None` only for effectively empty input.
fn parse_outputs(text: &str) -> Option<Vec<serde_json::Value>> {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return None;
    }
    match serde_json::from_str::<serde_json::Value>(trimmed) {
        Ok(serde_json::Value::Array(items)) => Some(items),
        Ok(value) => Some(vec![value]),
        Err(_) => Some(vec![serde_json::Value::String(trimmed.to_string())]),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Verifies: SRS-INST-001
    #[test]
    fn json_array_stdout_becomes_outputs_vector() {
        let out = build_job_output("classification", br#"[{"label":"cat"},{"label":"dog"}]"#, true)
            .expect("output present");
        let outputs = out.outputs.expect("outputs present");
        assert_eq!(outputs.len(), 2);
        assert_eq!(outputs[0]["label"], "cat");
        assert!(out.result_consistent);
        assert_eq!(out.output_type, "classification");
    }

    /// Verifies: SRS-INST-001
    #[test]
    fn single_json_object_becomes_one_element_vector() {
        let out = build_job_output("regression", br#"{"prediction":0.87}"#, true).unwrap();
        let outputs = out.outputs.unwrap();
        assert_eq!(outputs.len(), 1);
        assert_eq!(outputs[0]["prediction"], 0.87);
    }

    /// Verifies: SRS-INST-001
    #[test]
    fn non_json_stdout_is_wrapped_as_string() {
        let out = build_job_output("raw", b"hello world\n", true).unwrap();
        let outputs = out.outputs.unwrap();
        assert_eq!(outputs, vec![serde_json::Value::String("hello world".to_string())]);
    }

    /// Verifies: SRS-INST-001
    #[test]
    fn empty_or_whitespace_stdout_yields_no_output() {
        assert!(build_job_output("raw", b"", true).is_none());
        assert!(build_job_output("raw", b"   \n\t ", true).is_none());
    }

    /// The checksum is the contract's: SHA-256 over the canonical JSON of
    /// `outputs`, so a client recomputes it from the response alone. Runs are
    /// compared for `result_consistent` on their raw output, not on it.
    /// Verifies: SRS-IF-001, SRS-REL-004
    #[test]
    fn checksum_is_recomputable_from_the_response() {
        let out =
            build_job_output("x", b"[{\"label\":\"cat\",\"confidence\":0.983}]\n", true).unwrap();
        let wire = serde_json::to_string(&out).unwrap();
        let received: JobOutput = serde_json::from_str(&wire).unwrap();
        let checksum = received.outputs_checksum.as_deref().unwrap();
        assert_eq!(checksum.len(), 64);
        assert_eq!(checksum, outputs_checksum(received.outputs.as_deref().unwrap()));
        // The canonical JSON is [{"confidence":0.983,"label":"cat"}].
        assert_eq!(checksum, "5b165c22ccb96ef5523a2be70faf115cb4f49fccc665246f2e1a1624bd6b853f");
    }

    /// Verifies: SRS-INST-001, SRS-REL-004
    #[test]
    fn identical_bytes_share_a_checksum() {
        let a = build_job_output("x", b"same output", true).unwrap();
        let b = build_job_output("x", b"same output", true).unwrap();
        assert_eq!(a.outputs_checksum, b.outputs_checksum);
    }
}
