// SPDX-FileCopyrightText: 2026 Ateleris GmbH
// SPDX-License-Identifier: ESA-PL-permissive-2.4

//! Traceability matrix builder (T-053).
//!
//! Builds a traceability matrix from the baseline `RequirementSet` and `RunResult`,
//! then writes it as both `traceability.json` and `traceability.txt`.

use std::path::Path;

use anyhow::Result;
use serde::Serialize;

/// How a Runner-declared requirement is covered in a run.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum TraceStatus {
    /// Covered by spec + job — outcome recorded.
    Tested,
    /// Non-Test verification method; no job needed.
    CompliantByDeclaration,
    /// Testable but no spec matched.
    Uncovered,
}

/// One row of the traceability matrix (SRS-FUNC-010).
#[derive(Debug, Clone, Serialize)]
pub struct TraceEntry {
    /// Requirement UID.
    pub uid: String,
    /// Requirement title.
    pub title: String,
    /// How the requirement is covered.
    pub status: TraceStatus,
    /// Verification methods from the requirement.
    pub verification_methods: Vec<String>,
    /// `"PASS"`, `"FAIL"`, `"CANCELLED"`, `"NOT_SUPPORTED"`,
    /// `"INFRA_ERROR"`, or `None` when no result exists.
    pub outcome: Option<String>,
    /// Evidence ids of the matching result: paths relative to the run
    /// directory, listed in `evidence/manifest.json`.
    pub evidence_paths: Vec<String>,
}

/// The traceability matrix of a run, written as JSON and text (SRS-DATA-002).
#[derive(Debug, Serialize)]
pub struct TraceabilityMatrix {
    /// Version of the matrix format.
    pub schema_version: &'static str,
    /// Generation time, RFC 3339 UTC.
    pub generated_at: String,
    /// Counts by coverage and outcome.
    pub summary: TraceSummary,
    /// One row per requirement.
    pub entries: Vec<TraceEntry>,
}

/// Counts of the matrix rows.
#[derive(Debug, Serialize)]
pub struct TraceSummary {
    /// Requirements in the matrix.
    pub total: usize,
    /// Requirements covered by a specification.
    pub tested: usize,
    /// Requirements compliant by declaration.
    pub compliant_by_declaration: usize,
    /// Testable requirements without a specification.
    pub uncovered: usize,
    /// Tested requirements that passed.
    pub pass: usize,
    /// Tested requirements that failed.
    pub fail: usize,
    /// Tested requirements whose job hit an infrastructure error.
    pub infra_error: usize,
    /// Tested requirements this Runner cannot measure (#103).
    pub not_supported: usize,
    /// Tested requirements whose job was cancelled on the Runner (#119).
    pub cancelled: usize,
}

/// The outcome of a requirement from all its specification results: `FAIL`
/// if any failed, else `INFRA_ERROR` if any hit an infrastructure error, else
/// `NOT_SUPPORTED` if this Runner cannot measure any of them (#103), else
/// `CANCELLED` if any job was cancelled on the Runner (#119), else `PASS`.
/// The gate failures rank first, so a problem found before the run was
/// stopped stays visible; `None` without results. A requirement passes only if every
/// workload type it was run for passed (SRS-FUNC-019).
pub fn combined_outcome(results: &[&crate::specs::SpecResult]) -> Option<&'static str> {
    use crate::specs::OutcomeKind;
    if results.is_empty() {
        None
    } else if results.iter().any(|r| r.outcome == OutcomeKind::Fail) {
        Some("FAIL")
    } else if results.iter().any(|r| r.outcome == OutcomeKind::InfraError) {
        Some("INFRA_ERROR")
    } else if results.iter().any(|r| r.outcome == OutcomeKind::NotSupported) {
        Some("NOT_SUPPORTED")
    } else if results.iter().any(|r| r.outcome == OutcomeKind::Cancelled) {
        Some("CANCELLED")
    } else {
        Some("PASS")
    }
}

/// Build a traceability matrix from baseline requirements and run results.
///
/// - Testable requirements with a matching `SpecResult` → `Tested`
/// - Compliant-by-declaration requirements → `CompliantByDeclaration`
/// - Testable requirements with no matching spec → `Uncovered`
///
/// A requirement with several results (a specification expanded per workload
/// type, SRS-FUNC-019) gets the combined outcome of [`combined_outcome`] and
/// the evidence of all of them.
pub fn build(
    req_set: &crate::baseline::RequirementSet,
    run_result: &crate::specs::RunResult,
    generated_at: &str,
) -> TraceabilityMatrix {
    let mut entries = Vec::new();

    // Testable requirements — either Tested or Uncovered.
    for req in &req_set.testable {
        // A requirement can have several results: a specification expanded
        // into one job per workload type (SRS-FUNC-019), or several files for
        // one UID. The requirement passes only if every result passed; a
        // failed constraint outranks an infrastructure error.
        let results: Vec<_> =
            run_result.results.iter().filter(|r| r.spec.requirement_uid == req.uid).collect();
        let outcome = combined_outcome(&results).map(str::to_string);
        let evidence: Vec<String> = results.iter().flat_map(|r| r.evidence.clone()).collect();
        let status = if results.is_empty() { TraceStatus::Uncovered } else { TraceStatus::Tested };
        entries.push(TraceEntry {
            uid: req.uid.clone(),
            title: req.title.clone(),
            status,
            verification_methods: req.verification_methods.clone(),
            outcome,
            evidence_paths: evidence,
        });
    }

    // Compliant-by-declaration requirements.
    for req in &req_set.compliant_by_declaration {
        entries.push(TraceEntry {
            uid: req.uid.clone(),
            title: req.title.clone(),
            status: TraceStatus::CompliantByDeclaration,
            verification_methods: req.verification_methods.clone(),
            outcome: None,
            evidence_paths: Vec::new(),
        });
    }

    let total = entries.len();
    let tested = entries.iter().filter(|e| e.status == TraceStatus::Tested).count();
    let cbd = entries.iter().filter(|e| e.status == TraceStatus::CompliantByDeclaration).count();
    let uncovered = entries.iter().filter(|e| e.status == TraceStatus::Uncovered).count();
    let pass = entries.iter().filter(|e| e.outcome.as_deref() == Some("PASS")).count();
    let fail = entries.iter().filter(|e| e.outcome.as_deref() == Some("FAIL")).count();
    let infra = entries.iter().filter(|e| e.outcome.as_deref() == Some("INFRA_ERROR")).count();
    let unsupported =
        entries.iter().filter(|e| e.outcome.as_deref() == Some("NOT_SUPPORTED")).count();
    let cancelled = entries.iter().filter(|e| e.outcome.as_deref() == Some("CANCELLED")).count();

    TraceabilityMatrix {
        schema_version: "2.0",
        generated_at: generated_at.to_string(),
        summary: TraceSummary {
            total,
            tested,
            compliant_by_declaration: cbd,
            uncovered,
            pass,
            fail,
            infra_error: infra,
            not_supported: unsupported,
            cancelled,
        },
        entries,
    }
}

/// Write machine-readable traceability matrix as JSON.
///
/// # Errors
///
/// Returns an error if the parent directory cannot be created or the file
/// cannot be written.
pub fn write_json(matrix: &TraceabilityMatrix, path: &Path) -> Result<()> {
    use anyhow::Context as _;
    let json = serde_json::to_string_pretty(matrix)?;
    crate::atomic::write(path, json.as_bytes())
        .with_context(|| format!("cannot write traceability matrix {}", path.display()))?;
    Ok(())
}

/// Write human-readable traceability matrix as plain text.
///
/// # Errors
///
/// Returns an error if the parent directory cannot be created or the file
/// cannot be written.
pub fn write_text(matrix: &TraceabilityMatrix, path: &Path) -> Result<()> {
    use anyhow::Context as _;
    use std::fmt::Write as _;

    let mut out = String::new();
    out.push_str("TRACEABILITY MATRIX\n");
    writeln!(out, "Generated: {}", matrix.generated_at)?;
    writeln!(
        out,
        "Total: {} | Tested: {} | Compliant-by-declaration: {} | Uncovered: {}",
        matrix.summary.total,
        matrix.summary.tested,
        matrix.summary.compliant_by_declaration,
        matrix.summary.uncovered
    )?;
    writeln!(
        out,
        "Results: PASS={} FAIL={} CANCELLED={} NOT_SUPPORTED={} INFRA_ERROR={}\n",
        matrix.summary.pass,
        matrix.summary.fail,
        matrix.summary.cancelled,
        matrix.summary.not_supported,
        matrix.summary.infra_error
    )?;
    for entry in &matrix.entries {
        let status = match entry.status {
            TraceStatus::Tested => entry.outcome.as_deref().unwrap_or("UNTESTED"),
            TraceStatus::CompliantByDeclaration => "COMPLIANT",
            TraceStatus::Uncovered => "UNCOVERED",
        };
        writeln!(out, "[{status:12}] {} \u{2014} {}", entry.uid, entry.title)?;
    }
    crate::atomic::write(path, out.as_bytes())
        .with_context(|| format!("cannot write traceability matrix {}", path.display()))?;
    Ok(())
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::path::PathBuf;
    use std::time::Duration;

    use crate::baseline::{Requirement, RequirementSet};
    use crate::constraint::{Constraint, ConstraintOutcome, Op};
    use crate::metrics::{Platform, Target};
    use crate::specs::{RunResult, SpecResult, TestSpec};

    use super::*;

    fn empty_req_set() -> RequirementSet {
        RequirementSet { testable: vec![], compliant_by_declaration: vec![], unclassified: vec![] }
    }

    fn empty_run_result() -> RunResult {
        RunResult {
            results: vec![],
            timestamp: "2026-01-01T00:00:00Z".to_string(),
            config_version: "1.0.0".to_string(),
            interrupted: false,
            requirement_set: None,
            discovery: None,
        }
    }

    fn make_req(uid: &str, verification: &[&str]) -> Requirement {
        Requirement {
            uid: uid.to_string(),
            title: format!("Title for {uid}"),
            status: "Active".to_string(),
            verification_methods: verification
                .iter()
                .map(std::string::ToString::to_string)
                .collect(),
        }
    }

    fn make_target() -> Target {
        Target {
            binary: PathBuf::from("/bin/app"),
            input: None,
            platform: Platform::Local,
            working_dir: PathBuf::from("."),
            timeout: Duration::from_secs(30),
        }
    }

    fn make_spec(uid: &str) -> TestSpec {
        TestSpec {
            requirement_uid: uid.to_string(),
            target: make_target(),
            constraints: vec![Constraint::return_code(Op::Eq, 0)],
            ..Default::default()
        }
    }

    fn passing_outcome() -> ConstraintOutcome {
        ConstraintOutcome {
            passed: true,
            actual: 0.0,
            expected: 0.0,
            message: "0 == 0: PASS".to_string(),
            evidence: HashMap::new(),
        }
    }

    // -------------------------------------------------------------------------

    /// Verifies: SRS-FUNC-010
    #[test]
    fn build_empty_gives_empty_entries() {
        let req_set = empty_req_set();
        let run_result = empty_run_result();
        let matrix = build(&req_set, &run_result, "2026-01-01T00:00:00Z");
        assert!(matrix.entries.is_empty());
        assert_eq!(matrix.summary.total, 0);
        assert_eq!(matrix.summary.tested, 0);
        assert_eq!(matrix.summary.compliant_by_declaration, 0);
        assert_eq!(matrix.summary.uncovered, 0);
    }

    /// Verifies: SRS-FUNC-010
    #[test]
    fn build_matched_spec_maps_to_tested_with_outcome() {
        let req_set = RequirementSet {
            testable: vec![make_req("REQ-001", &["Test"])],
            compliant_by_declaration: vec![],
            unclassified: vec![],
        };
        let spec_result = SpecResult::new(make_spec("REQ-001"), vec![passing_outcome()]);
        let run_result = RunResult {
            results: vec![spec_result],
            timestamp: "2026-01-01T00:00:00Z".to_string(),
            config_version: "1.0.0".to_string(),
            interrupted: false,
            requirement_set: None,
            discovery: None,
        };
        let matrix = build(&req_set, &run_result, "2026-01-01T00:00:00Z");
        assert_eq!(matrix.entries.len(), 1);
        let entry = &matrix.entries[0];
        assert_eq!(entry.uid, "REQ-001");
        assert_eq!(entry.status, TraceStatus::Tested);
        assert_eq!(entry.outcome.as_deref(), Some("PASS"));
        assert_eq!(matrix.summary.tested, 1);
        assert_eq!(matrix.summary.pass, 1);
    }

    /// Verifies: SRS-FUNC-010
    #[test]
    fn build_unmatched_testable_maps_to_uncovered() {
        let req_set = RequirementSet {
            testable: vec![make_req("REQ-002", &["Test"])],
            compliant_by_declaration: vec![],
            unclassified: vec![],
        };
        let run_result = empty_run_result();
        let matrix = build(&req_set, &run_result, "2026-01-01T00:00:00Z");
        assert_eq!(matrix.entries.len(), 1);
        let entry = &matrix.entries[0];
        assert_eq!(entry.uid, "REQ-002");
        assert_eq!(entry.status, TraceStatus::Uncovered);
        assert!(entry.outcome.is_none());
        assert_eq!(matrix.summary.uncovered, 1);
        assert_eq!(matrix.summary.tested, 0);
    }

    /// Verifies: SRS-FUNC-010
    #[test]
    fn build_compliant_by_declaration_entries() {
        let req_set = RequirementSet {
            testable: vec![],
            compliant_by_declaration: vec![make_req("REQ-003", &["Analysis"])],
            unclassified: vec![],
        };
        let run_result = empty_run_result();
        let matrix = build(&req_set, &run_result, "2026-01-01T00:00:00Z");
        assert_eq!(matrix.entries.len(), 1);
        let entry = &matrix.entries[0];
        assert_eq!(entry.uid, "REQ-003");
        assert_eq!(entry.status, TraceStatus::CompliantByDeclaration);
        assert!(entry.outcome.is_none());
        assert_eq!(matrix.summary.compliant_by_declaration, 1);
    }

    /// Verifies: SRS-FUNC-010, SRS-DATA-002
    #[test]
    fn write_json_creates_valid_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("traceability.json");
        let matrix = build(&empty_req_set(), &empty_run_result(), "2026-01-01T00:00:00Z");
        write_json(&matrix, &path).expect("write_json must succeed");
        assert!(path.exists(), "traceability.json must be created");
        let content = std::fs::read_to_string(&path).unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&content).expect("must be valid JSON");
        assert_eq!(parsed["schema_version"], "2.0");
        assert!(parsed["entries"].is_array());
    }

    /// Verifies: SRS-FUNC-010, SRS-DATA-002
    #[test]
    fn write_text_creates_file_with_expected_header() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("traceability.txt");
        let matrix = build(&empty_req_set(), &empty_run_result(), "2026-06-05T12:00:00Z");
        write_text(&matrix, &path).expect("write_text must succeed");
        assert!(path.exists(), "traceability.txt must be created");
        let content = std::fs::read_to_string(&path).unwrap();
        assert!(content.starts_with("TRACEABILITY MATRIX\n"), "must start with header");
        assert!(content.contains("Generated: 2026-06-05T12:00:00Z"), "must contain timestamp");
        assert!(content.contains("Total:"), "must contain summary line");
    }

    /// Verifies: SRS-FUNC-019
    #[test]
    fn combined_outcome_passes_only_when_every_result_passed() {
        let pass = SpecResult::new(make_spec("REQ-W"), vec![passing_outcome()]);
        let mut failing = passing_outcome();
        failing.passed = false;
        let fail = SpecResult::new(make_spec("REQ-W"), vec![failing]);
        let infra = SpecResult::infra_error(make_spec("REQ-W"), "down".into(), HashMap::new());

        assert_eq!(combined_outcome(&[]), None);
        assert_eq!(combined_outcome(&[&pass, &pass]), Some("PASS"));
        assert_eq!(combined_outcome(&[&pass, &infra]), Some("INFRA_ERROR"));
        let unsupported = SpecResult::new(
            make_spec("REQ-W"),
            vec![crate::constraint::ConstraintOutcome::not_supported("x", "no tool")],
        );
        assert_eq!(combined_outcome(&[&pass, &unsupported]), Some("NOT_SUPPORTED"));
        assert_eq!(combined_outcome(&[&infra, &unsupported]), Some("INFRA_ERROR"));
        assert_eq!(combined_outcome(&[&infra, &fail, &pass]), Some("FAIL"));

        // #119: a cancelled spec ranks below every gate failure (FAIL,
        // INFRA_ERROR, NOT_SUPPORTED): a problem found before the run was
        // stopped stays visible. It still outranks a pass.
        let cancelled = SpecResult::cancelled(make_spec("REQ-W"), "stopped".into(), HashMap::new());
        assert_eq!(combined_outcome(&[&pass, &cancelled]), Some("CANCELLED"));
        assert_eq!(combined_outcome(&[&infra, &cancelled]), Some("INFRA_ERROR"));
        assert_eq!(combined_outcome(&[&unsupported, &cancelled]), Some("NOT_SUPPORTED"));
        assert_eq!(combined_outcome(&[&fail, &cancelled]), Some("FAIL"));
    }
}
