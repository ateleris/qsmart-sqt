// SPDX-FileCopyrightText: 2026 Ateleris GmbH
// SPDX-License-Identifier: ESA-PL-permissive-2.4

//! Test specifications and their results: what each ML-L requirement is
//! checked against (SRS-FUNC-003), and what a run found.

pub mod loader;

use std::{collections::HashMap, sync::Arc};

use crate::constraint::{Constraint, ConstraintOutcome};
use crate::metrics::Target;
use sqt_types::{Instrumentation, WorkloadType};

/// One test specification: an ML-L requirement, the workload that exercises
/// it and the constraints its measurements must meet.
#[derive(Debug, Clone, Default)]
pub struct TestSpec {
    /// UID of the ML-L requirement verified.
    pub requirement_uid: String,
    /// Workload type the job runs (SRS-FUNC-019).
    pub workload_type: WorkloadType,
    /// `true` when the specification file declared no workload type and the
    /// loader expanded it into one specification per workload type of the ML
    /// Space Profile (SRS-FUNC-019). Every expanded specification keeps the
    /// requirement UID of the file.
    pub fan_out: bool,
    /// Input and timeout of the job.
    pub target: Target,
    /// How often and how the Runner runs the binary (SRS-IF-002).
    pub measurement: Measurement,
    /// Constraints, with thresholds in the metric's unit.
    pub constraints: Vec<Constraint>,
    /// Constraints whose value unit does not reduce to the metric's unit. Each
    /// is reported as a failing outcome (SRS-FUNC-004).
    pub unreconcilable: Vec<UnreconcilableConstraint>,
    /// Reference outputs for client-side ml.* accuracy evaluation (T-054).
    /// Shared via `Arc` so cloning a specification for a result does not
    /// duplicate potentially large reference data (#156).
    pub reference_outputs: Option<Arc<Vec<serde_json::Value>>>,
    /// Reference outputs for numerical precision comparison (SRS-FUNC-016),
    /// shared via `Arc` like `reference_outputs` (#156).
    pub precision_reference: Option<Arc<Vec<serde_json::Value>>>,
    /// Absolute tolerance for `ml.output_within_tolerance` (SRS-FUNC-016).
    pub precision_tolerance: Option<f64>,
    /// Instrumentations to run in a tooling job of their own even without a
    /// constraint on what they measure, e.g. `gprof` for its profile as
    /// evidence (#103). Each gets an outcome of its own.
    pub instrumentation: Vec<Instrumentation>,
    /// API-profile element ids this specification exercises (SRS-FUNC-021).
    /// Opaque names, validated against the configured API profile at load.
    pub exercises: Vec<String>,
}

/// How the Runner is asked to run the binary for a specification: the
/// `repetitions`, `warmup_repetitions` and `mode` of the job request
/// (SRS-IF-002). Specifications that differ here run as separate jobs.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Measurement {
    /// Measured runs, at least 1. The Runner reports metrics across all of them.
    pub repetitions: u32,
    /// Runs before measurement starts, whose results the Runner discards.
    pub warmup_repetitions: u32,
    /// Latency or throughput measurement.
    pub mode: sqt_types::MeasurementMode,
}

impl Default for Measurement {
    /// One measured run, no warm-up, latency mode: the contract defaults.
    fn default() -> Self {
        Self { repetitions: 1, warmup_repetitions: 0, mode: sqt_types::MeasurementMode::Latency }
    }
}

/// A constraint that was declared but cannot be evaluated because its value's
/// unit does not reduce to the unit of its metric.
#[derive(Debug, Clone)]
pub struct UnreconcilableConstraint {
    /// Wire name of the metric.
    pub metric: String,
    /// Display form of the operator, e.g. `<=`.
    pub operator: String,
    /// Why the unit does not reduce.
    pub reason: String,
}

/// Outcome of a spec: pass, fail, not supported, cancelled, or
/// infrastructure error.
///
/// `InfraError` means the Runner failed to execute the job (network failure,
/// internal server error). It is distinct from a constraint `Fail`, which
/// means the binary-under-test did not meet its requirement, and from
/// `NotSupported`, which means this Runner cannot measure what the spec needs
/// (#103). `Cancelled` means the job was cancelled on the Runner: on a second
/// termination signal (#63, #119), or by the Runner's operator, another client
/// or the Runner's own bounds (#154): nothing broke. Without a signal it still
/// fails the gate (SRS-OPS-001).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OutcomeKind {
    /// Every constraint passed.
    Pass,
    /// A constraint failed, or there was nothing to evaluate.
    Fail,
    /// No constraint failed, but at least one could not be measured: the
    /// Runner refused the instrumentation it needs. Not verified.
    NotSupported,
    /// The Runner could not execute the job.
    InfraError,
    /// The job was cancelled on the Runner (second termination signal, or a
    /// Runner-side cancellation; #63, #119, #154). Distinct from an
    /// infrastructure error: nothing broke.
    Cancelled,
}

/// Result of one specification.
#[derive(Debug, Clone)]
pub struct SpecResult {
    /// The specification.
    pub spec: TestSpec,
    /// One outcome per constraint.
    pub outcomes: Vec<ConstraintOutcome>,
    /// Outcome of the specification.
    pub outcome: OutcomeKind,
    /// Backward-compat helper: `true` only for `OutcomeKind::Pass`.
    pub passed: bool,
    /// Ids of the evidence artefacts behind this result (SRS-FUNC-009): the
    /// Runner's final response for the job, then the persisted outcomes.
    pub evidence: Vec<String>,
    /// The Runner's reproducibility indicator for this specification's primary
    /// job: `output.result_consistent` of its job-status response (SRS-REL-004).
    /// `None` when the response carried no `output` block, or when the job was
    /// never answered (infrastructure error, cancellation). The SQT records the
    /// indicator; it never compares the outputs itself.
    pub result_consistent: Option<bool>,
    /// `true` when `outcomes` ends with the implicit exit-code gate (#144): the
    /// specification does not constrain `return_code` itself, so the
    /// Orchestrator added a `return_code == 0` outcome for the primary job's
    /// binary run. The report renders that last outcome with its metric and
    /// operator. `false` when the specification constrains `return_code` (that
    /// constraint alone decides) or when no job ran (infrastructure error,
    /// cancellation, blocked run).
    pub implicit_return_code_gate: bool,
    /// The measurement tools that could not measure this specification's jobs
    /// (primary and its tooling jobs), with the reason their metrics are
    /// `null` (#160). Empty when every tool worked; shown per specification in
    /// report.json and the PDF.
    pub tool_errors: Vec<sqt_types::ToolError>,
}

impl SpecResult {
    /// Construct a `SpecResult` from evaluated constraint outcomes.
    ///
    /// An empty `outcomes` slice always produces `OutcomeKind::Fail` (vacuous
    /// pass prevention). Any failure → `Fail`, even next to an outcome that
    /// is not supported: a failure is a result. Else any not supported →
    /// `NotSupported`. All outcomes passing → `Pass`.
    pub fn new(spec: TestSpec, outcomes: Vec<ConstraintOutcome>) -> Self {
        let kind =
            if outcomes.is_empty() || outcomes.iter().any(|o| !o.passed && !o.is_not_supported()) {
                OutcomeKind::Fail
            } else if outcomes.iter().any(ConstraintOutcome::is_not_supported) {
                OutcomeKind::NotSupported
            } else {
                OutcomeKind::Pass
            };
        let passed = kind == OutcomeKind::Pass;
        Self {
            spec,
            outcomes,
            outcome: kind,
            passed,
            evidence: Vec::new(),
            result_consistent: None,
            implicit_return_code_gate: false,
            tool_errors: Vec::new(),
        }
    }

    /// Construct a synthetic `SpecResult` representing a Runner infrastructure
    /// error (e.g. network failure, job timeout, internal server error).
    ///
    /// One outcome per declared constraint (SRS-FUNC-009): each carries the
    /// constraint's threshold as `expected`, and the structured error fields
    /// from the Runner's `ErrorResponse` as `evidence`, so the report and the
    /// terminal summary show the constraints that could not be evaluated. A
    /// specification without declared constraints still carries one outcome.
    #[expect(
        clippy::needless_pass_by_value,
        reason = "the constructors keep their owned-value API; every caller already owns the message and evidence"
    )]
    pub fn infra_error(spec: TestSpec, message: String, evidence: HashMap<String, String>) -> Self {
        let outcomes = declared_constraint_outcomes(&spec, &message, &evidence);
        Self {
            spec,
            outcomes,
            outcome: OutcomeKind::InfraError,
            passed: false,
            evidence: Vec::new(),
            result_consistent: None,
            implicit_return_code_gate: false,
            tool_errors: Vec::new(),
        }
    }

    /// Construct a synthetic `SpecResult` for a specification whose job was
    /// cancelled on the Runner (second termination signal, or a Runner-side
    /// cancellation; Runner error code `CANCELLED`; #63, #119, #154).
    ///
    /// Distinct from [`SpecResult::infra_error`]: nothing broke, the operator
    /// stopped the run. One outcome per declared constraint carries the
    /// Runner's structured error fields as evidence (SRS-FUNC-009).
    #[expect(
        clippy::needless_pass_by_value,
        reason = "the constructors keep their owned-value API; every caller already owns the message and evidence"
    )]
    pub fn cancelled(spec: TestSpec, message: String, evidence: HashMap<String, String>) -> Self {
        let outcomes = declared_constraint_outcomes(&spec, &message, &evidence);
        Self {
            spec,
            outcomes,
            outcome: OutcomeKind::Cancelled,
            passed: false,
            evidence: Vec::new(),
            result_consistent: None,
            implicit_return_code_gate: false,
            tool_errors: Vec::new(),
        }
    }
}

/// One synthetic outcome per declared constraint (constraints plus the
/// constraints whose value could not be reconciled), or one outcome when the
/// specification declares none: the shape the report needs to list every
/// constraint the run could not evaluate (SRS-FUNC-009).
fn declared_constraint_outcomes(
    spec: &TestSpec,
    message: &str,
    evidence: &HashMap<String, String>,
) -> Vec<ConstraintOutcome> {
    let mut outcomes: Vec<ConstraintOutcome> = spec
        .constraints
        .iter()
        .map(|constraint| ConstraintOutcome {
            passed: false,
            actual: f64::NAN,
            expected: constraint.expected(),
            message: message.to_string(),
            evidence: evidence.clone(),
        })
        .collect();
    outcomes.extend(spec.unreconcilable.iter().map(|_| ConstraintOutcome {
        passed: false,
        actual: f64::NAN,
        expected: f64::NAN,
        message: message.to_string(),
        evidence: evidence.clone(),
    }));
    if outcomes.is_empty() {
        outcomes.push(ConstraintOutcome {
            passed: false,
            actual: f64::NAN,
            expected: f64::NAN,
            message: message.to_string(),
            evidence: evidence.clone(),
        });
    }
    outcomes
}

/// Results of a whole run.
#[derive(Debug, Clone)]
pub struct RunResult {
    /// One result per specification.
    pub results: Vec<SpecResult>,
    /// When the results were assembled, RFC 3339 UTC.
    pub timestamp: String,
    /// `project.version` from the configuration.
    pub config_version: String,
    /// `true` if the run was cut short by SIGTERM or Ctrl-C.
    pub interrupted: bool,
    /// Baseline requirement set parsed during this run, if available.
    pub requirement_set: Option<crate::baseline::RequirementSet>,
    /// What the Runner's discovery operation returned (SRS-FUNC-018).
    pub discovery: Option<crate::baseline::DiscoveryRecord>,
    /// Results of the representative workloads the run executed
    /// (SRS-FUNC-022). Empty when no workload is configured; workloads are
    /// not requirements and never appear in the traceability matrix.
    pub workloads: Vec<crate::workloads::WorkloadResult>,
    /// The declared API profile of the run, when the configuration names one
    /// (SRS-FUNC-021). The API-coverage section is built from it
    /// (SRS-FUNC-023).
    pub api_profile: Option<crate::api_profile::ApiProfile>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::constraint::{Constraint, ConstraintOutcome, Op};

    fn passing_outcome() -> ConstraintOutcome {
        ConstraintOutcome {
            passed: true,
            actual: 87.3,
            expected: 100.0,
            message: "87.3 ms <= 100 ms: PASS".to_string(),
            evidence: std::collections::HashMap::new(),
        }
    }

    fn failing_outcome() -> ConstraintOutcome {
        ConstraintOutcome {
            passed: false,
            actual: 110.0,
            expected: 100.0,
            message: "110 ms <= 100 ms: FAIL".to_string(),
            evidence: std::collections::HashMap::new(),
        }
    }

    fn make_spec() -> TestSpec {
        TestSpec {
            requirement_uid: "REQ-001".to_string(),
            constraints: vec![Constraint::cpu_avg_normalized_pct(Op::Lte, 80.0)],
            ..Default::default()
        }
    }

    /// Verifies: SRS-REL-001
    #[test]
    fn spec_result_fails_if_no_outcomes() {
        let result = SpecResult::new(make_spec(), vec![]);
        assert!(!result.passed);
    }

    /// Verifies: SRS-FUNC-007
    #[test]
    fn spec_result_derives_passed_from_outcomes() {
        let result = SpecResult::new(make_spec(), vec![passing_outcome(), passing_outcome()]);
        assert!(result.passed);
        assert_eq!(result.outcome, OutcomeKind::Pass);
    }

    /// Verifies: SRS-FUNC-007
    #[test]
    fn spec_result_fails_if_any_outcome_fails() {
        let result = SpecResult::new(make_spec(), vec![passing_outcome(), failing_outcome()]);
        assert!(!result.passed);
        assert_eq!(result.outcome, OutcomeKind::Fail);
    }

    /// Verifies: SRS-FUNC-007
    #[test]
    fn a_failure_outranks_not_supported_which_outranks_a_pass() {
        let unsupported =
            || ConstraintOutcome::not_supported("memory.asan_errors", "no build step");
        let kind = |outcomes| SpecResult::new(make_spec(), outcomes).outcome;
        assert_eq!(kind(vec![passing_outcome(), unsupported()]), OutcomeKind::NotSupported);
        assert_eq!(kind(vec![failing_outcome(), unsupported()]), OutcomeKind::Fail);
        assert_eq!(kind(vec![unsupported()]), OutcomeKind::NotSupported);
        assert!(!SpecResult::new(make_spec(), vec![unsupported()]).passed);
    }

    /// Verifies: SRS-OPS-006
    #[test]
    fn spec_result_infra_error_is_not_passed() {
        let result = SpecResult::infra_error(
            make_spec(),
            "runner crashed".to_string(),
            std::collections::HashMap::new(),
        );
        assert!(!result.passed);
        assert_eq!(result.outcome, OutcomeKind::InfraError);
        assert_eq!(result.outcomes.len(), 1);
        assert!(result.outcomes[0].message.contains("runner crashed"));
    }

    /// Verifies: SRS-OPS-006, SRS-FUNC-008
    #[test]
    fn spec_result_infra_error_carries_evidence() {
        let mut evidence = std::collections::HashMap::new();
        evidence.insert("error_code".to_string(), "RUNNER_TIMEOUT".to_string());
        evidence.insert("error_message".to_string(), "job timed out".to_string());
        let result = SpecResult::infra_error(make_spec(), "job timed out".to_string(), evidence);
        assert_eq!(result.outcome, OutcomeKind::InfraError);
        assert_eq!(
            result.outcomes[0].evidence.get("error_code").map(String::as_str),
            Some("RUNNER_TIMEOUT")
        );
    }

    /// Verifies: SRS-OPS-008
    #[test]
    fn cancelled_spec_is_not_an_infrastructure_error() {
        let mut evidence = std::collections::HashMap::new();
        evidence.insert("error_code".to_string(), "CANCELLED".to_string());
        let result = SpecResult::cancelled(make_spec(), "CANCELLED: stopped".to_string(), evidence);
        assert!(!result.passed);
        assert_eq!(result.outcome, OutcomeKind::Cancelled);
        assert_eq!(result.outcomes.len(), 1);
        assert_eq!(
            result.outcomes[0].evidence.get("error_code").map(String::as_str),
            Some("CANCELLED")
        );
    }

    /// Verifies: SRS-FUNC-003
    #[test]
    fn test_spec_with_default_target() {
        use std::time::Duration;
        let spec = TestSpec { requirement_uid: "REQ-TEST".to_string(), ..Default::default() };
        assert_eq!(spec.requirement_uid, "REQ-TEST");
        assert_eq!(spec.target.timeout, Duration::from_secs(30));
    }
}
