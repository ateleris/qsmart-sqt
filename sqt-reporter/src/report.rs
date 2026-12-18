// SPDX-FileCopyrightText: 2026 Ateleris GmbH
// SPDX-License-Identifier: ESA-PL-permissive-2.4

//! The run report: its JSON form (versioned schema, SRS-DATA-001), the PDF,
//! the end-of-run terminal summary (SRS-OPS-003) and the QDP archive.

use std::{collections::HashMap, path::Path};

use anyhow::Result;
use serde::Serialize;

use crate::specs::{RunResult, SpecResult};
use sqt_types::WorkloadType;

/// Schema version for the JSON report format.
///
/// Increment the minor component when new fields are added in a backward-compatible
/// way. Increment the major component for breaking changes (SRS-DATA-001).
///
/// 1.1 adds `run_id`, `evidence_manifest`, per-spec `evidence_ids` and `discovery`.
/// 1.2 adds `target.workload_type` and `target.workload_fan_out` to each result
/// (SRS-FUNC-019).
/// 1.3 adds the requirement-level counts `summary.requirements_total`,
/// `requirements_passed`, `requirements_failed` and `requirements_infra_errors`.
/// 1.4 adds the outcome `NOT_SUPPORTED` (#103) with the counts
/// `summary.not_supported` and `summary.requirements_not_supported`.
/// 2.0 is the major bump the 1.x additive rule forced (SRS-DATA-001, #120): it
/// adds the `CANCELLED` outcome and the `summary.cancelled` /
/// `summary.requirements_cancelled` counts (#119), and the provenance's
/// effective, configured and Runner-declared concurrency bounds (SRS-PERF-002,
/// #126), which a consumer with a closed enum or a fixed summary shape would
/// break on.
/// 2.1 adds `summary.output_errors`: the writes that failed, when a run could
/// not save all its evidence or outputs (#157).
/// 3.0 is the major bump #158 forced: the always-empty `target.binary` field
/// is removed because the contract carries no binary identifier
/// (SRS-DATA-001), and an `INFRA_ERROR` or `CANCELLED` specification now
/// reports one outcome per declared constraint (SRS-FUNC-009) instead of a
/// synthetic `metric: "infra"` row. It also adds the project identity and the
/// per-specification measurement settings (`repetitions`,
/// `warmup_repetitions`, `mode`), the discovery duplicate list, the extended
/// config summary (SRS-DATA-003) and the optional `note` field recording that
/// no requirement baseline was available (#158).
/// 3.1 adds the optional `provenance.api_profile` record (SRS-FUNC-021): the
/// declared API profile's name, version, stable id and element count.
/// 3.2 adds the optional per-specification `tool_errors` list (#160): the
/// measurement tools that could not measure the spec's jobs, with the reason
/// their metrics are null.
/// 3.3 adds the `workloads` section and the `summary.workloads_total`,
/// `workloads_passed` and `workloads_failed` counts (SRS-FUNC-022): the
/// representative workloads run, with whether the binary loaded, executed and
/// returned a valid result for each and its constraint outcomes.
/// 3.4 adds the optional `api_coverage` section (SRS-FUNC-023): per element
/// of the declared API profile, whether it was exercised, by which
/// specifications and workloads with which outcomes, or why not.
///
/// The per-specification evidence files (`evidence/outcomes/*.json`) carry the
/// same version in their own `schema_version` field (#157).
pub const SCHEMA_VERSION: &str = "3.4";

// ---------------------------------------------------------------------------
// Provenance
// ---------------------------------------------------------------------------

/// Sanitised summary of the config that is safe to include in reports.
///
/// Token values are never recorded — only the env-var *name* (if configured)
/// so that operators can see which secret was in use without leaking it.
#[derive(Debug, Clone, Serialize)]
pub struct ConfigSummary {
    /// `project.name` from the configuration (SRS-DATA-003).
    pub project_name: String,
    /// `project.version` from the configuration (SRS-DATA-003).
    pub project_version: String,
    /// Runner URL from the configuration.
    pub runner_url: String,
    /// Name of the bearer-token env var, or `null` when unauthenticated.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub token_env: Option<String>,
    /// Concurrency bound the run actually used: the configured bound, lowered
    /// to the Runner's declared `max_concurrent_jobs` (SRS-PERF-002).
    pub max_concurrent_jobs: u32,
    /// The configured bound (`runner.max_concurrent_jobs`), before the
    /// Runner's declaration lowered it.
    pub max_concurrent_jobs_configured: u32,
    /// The bound the Runner declared in `GET /api/v1/version`, or absent when
    /// it made no statement.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub runner_max_concurrent_jobs: Option<u32>,
}

/// The declared API profile recorded in the provenance of every run
/// (SRS-FUNC-021): its name, version, stable content identifier and number of
/// elements. The elements themselves are copied into the evidence; the report
/// names the profile, not its API.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct ApiProfileSummary {
    /// `name` of the declared API profile.
    pub name: String,
    /// `version` of the declared API profile.
    pub version: String,
    /// Stable identifier: `sha256:<hex>` of the canonical JSON of the profile.
    pub id: String,
    /// Number of elements the profile enumerates.
    pub element_count: usize,
}

impl From<&crate::api_profile::LoadedApiProfile> for ApiProfileSummary {
    fn from(loaded: &crate::api_profile::LoadedApiProfile) -> Self {
        Self {
            name: loaded.profile.name.clone(),
            version: loaded.profile.version.clone(),
            id: loaded.id.clone(),
            element_count: loaded.profile.elements.len(),
        }
    }
}

/// Provenance information recorded at the start of every qualification run.
///
/// Fields are populated from the `VersionResponse` returned by the Runner's
/// `GET /api/v1/version` endpoint, plus the reporter's own build stamp: crate
/// version, `git describe` and commit (SRS-DATA-003, SRS-CDR-001).
#[derive(Debug, Clone, Serialize)]
pub struct RunProvenance {
    /// Version of the `sqt-reporter` binary that produced this report: crate
    /// version, `git describe` and commit (SRS-CDR-001), so the report names
    /// the exact build (SRS-DATA-003).
    pub sqt_version: String,
    /// Version of the SQT Runner binary (from `VersionResponse.runner_version`).
    pub runner_version: String,
    /// Hardware target identifier on the Runner (e.g. `"gr740-leon4"`).
    pub runner_target_id: String,
    /// OS name reported by the Runner (e.g. `"linux"`).
    pub runner_os: String,
    /// Key toolchain versions available on the Runner (e.g. `{"onnxruntime": "1.17"}`).
    pub runner_toolchain_versions: HashMap<String, String>,
    /// Sanitised config summary — no token values.
    pub config_summary: ConfigSummary,
    /// Declared API profile, when the configuration names one (SRS-FUNC-021).
    /// Omitted from the JSON when no profile is configured.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub api_profile: Option<ApiProfileSummary>,
}

// ---------------------------------------------------------------------------
// Outcome kind
// ---------------------------------------------------------------------------

/// Outcome category for a single constraint check or a whole specification.
///
/// * `Pass` — constraint satisfied.
/// * `Fail` — constraint violated (binary-under-test did not meet the requirement).
/// * `NotSupported` — the Runner refused the instrumentation the measurement
///   needs, so it cannot be verified on this Runner (#103).
/// * `InfraError` — the Runner could not execute the job (network failure, internal
///   server error). Distinct from a constraint `Fail`.
/// * `Cancelled` — the job was cancelled on the Runner: on a second
///   termination signal (#63, #119), or by the Runner's operator, another
///   client or the Runner's own bounds (#154). Distinct from `InfraError`:
///   nothing broke. Without a signal it still fails the gate (SRS-OPS-001).
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum OutcomeKind {
    /// Constraint satisfied.
    Pass,
    /// Constraint violated.
    Fail,
    /// Not measurable on this Runner.
    NotSupported,
    /// The Runner could not execute the job.
    InfraError,
    /// The job was cancelled on the Runner (second termination signal, or a
    /// Runner-side cancellation; #63, #119, #154).
    Cancelled,
}

// ---------------------------------------------------------------------------
// Report DTO
// ---------------------------------------------------------------------------

/// The JSON report of one run (SRS-FUNC-009).
#[derive(Serialize)]
pub struct Report {
    /// JSON schema version. Always the first field in the serialized output.
    pub schema_version: &'static str,
    /// Identifier of the run; also the name of its directory under `runs/`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub run_id: Option<String>,
    /// Id of the evidence manifest, relative to the run directory.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub evidence_manifest: Option<String>,
    /// When the run's results were assembled, RFC 3339 UTC.
    pub timestamp: String,
    /// `project.version` from the configuration.
    pub config_version: String,
    /// `true` when the run was cut short by SIGTERM or Ctrl-C.
    pub interrupted: bool,
    /// Versions and configuration the run used (SRS-DATA-003).
    pub provenance: RunProvenance,
    /// The Runner-declared requirements and their preserved documents
    /// (SRS-FUNC-018).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub discovery: Option<crate::baseline::DiscoveryRecord>,
    /// Present when the Runner declared no requirement baseline: the
    /// traceability matrix was built from the project's specifications only
    /// (#158). Omitted from the JSON when absent.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
    /// Counts of specifications by outcome.
    pub summary: Summary,
    /// One entry per specification.
    pub results: Vec<SpecReport>,
    /// Representative workloads run (SRS-FUNC-022), one entry per workload.
    /// Omitted from the JSON when no workload is configured. Schema 3.3.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub workloads: Vec<WorkloadReport>,
    /// API-profile coverage (SRS-FUNC-023): every element of the declared
    /// profile in profile order, with the items that exercised it and their
    /// outcomes, or why it was not exercised. Omitted from the JSON when no
    /// API profile is configured. Schema 3.4.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub api_coverage: Option<crate::coverage::ApiCoverage>,
}

/// Counts of specifications and of requirements by outcome.
#[derive(Serialize, Default)]
pub struct Summary {
    /// Specifications run. A specification without a declared workload type
    /// counts once per workload type it was run for (SRS-FUNC-019).
    pub total: usize,
    /// Specifications whose constraints all passed.
    pub passed: usize,
    /// Specifications with a failed constraint.
    pub failed: usize,
    /// Specifications without a failed constraint but with one this Runner
    /// cannot measure (#103).
    pub not_supported: usize,
    /// Specifications whose job hit an infrastructure error.
    pub infra_errors: usize,
    /// Specifications whose job was cancelled on the Runner — on a second
    /// termination signal, or by the Runner operator, another client or the
    /// Runner's own bounds (#119, #154).
    pub cancelled: usize,
    /// Distinct ML-L requirements run.
    pub requirements_total: usize,
    /// Requirements every specification of which passed.
    pub requirements_passed: usize,
    /// Requirements with a failed specification.
    pub requirements_failed: usize,
    /// Requirements with no failed specification but at least one
    /// infrastructure error.
    pub requirements_infra_errors: usize,
    /// Requirements with neither a failure nor an infrastructure error, but a
    /// specification this Runner cannot measure.
    pub requirements_not_supported: usize,
    /// Requirements with no failure and no infrastructure error, but at least
    /// one specification whose job was cancelled (#119).
    pub requirements_cancelled: usize,
    /// Writes that failed during the run, each naming its file (#157):
    /// evidence, manifest, report, PDF, traceability, QDP or the `-o` copy.
    /// Non-empty means the run could not save all its evidence and outputs,
    /// so it fails the gate — a PASS verdict is never reported with evidence
    /// missing. Omitted from the JSON when empty. Schema 2.1.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub output_errors: Vec<String>,
    /// Representative workloads run (SRS-FUNC-022). Schema 3.3.
    pub workloads_total: usize,
    /// Workloads that loaded, executed, returned a valid result and passed
    /// every constraint.
    pub workloads_passed: usize,
    /// Workloads whose load/execute/valid triple was not all true or whose
    /// constraints failed.
    pub workloads_failed: usize,
}

impl Summary {
    /// Whether the run should fail the CI gate (exit 1).
    ///
    /// A spec that failed a constraint, infra-errored, could not be measured
    /// on this Runner *or* was cancelled is a gate failure (SRS-OPS-001,
    /// SRS-OPS-006): only verified requirements let the run pass. Checking
    /// only `failed` would let a run where every spec is an `INFRA_ERROR` —
    /// `failed == 0` — exit 0 (F-C4).
    ///
    /// A cancelled spec in a run a termination signal interrupted is the
    /// operator stopping the run: the run exits 2 (SRS-OPS-008), so it is not
    /// a gate failure there. Without a signal the same `CANCELLED` comes from
    /// a Runner-side cancellation (operator, another client, the Runner's
    /// queue timeout) and leaves requirements unverified, so it must fail the
    /// gate (#154).
    ///
    /// A failed output write ([`Self::output_errors`]) is always an
    /// infrastructure failure (#157): missing evidence or a missing report
    /// must never be reported as a PASS, whatever the specs' outcomes.
    pub fn is_gate_failure(&self, interrupted: bool) -> bool {
        self.failed > 0
            || self.infra_errors > 0
            || self.not_supported > 0
            || (self.cancelled > 0 && !interrupted)
            || self.workloads_failed > 0
            || !self.output_errors.is_empty()
    }
}

/// The process exit code of a finished run (SRS-OPS-001, SRS-OPS-008, #154):
/// `2` when a termination signal interrupted the run, else `1` when the gate
/// failed, else `0`.
///
/// The single 0/1/2 mapping `main.rs` exits with.
pub fn exit_code(interrupted: bool, summary: &Summary) -> i32 {
    if interrupted { 2 } else { i32::from(summary.is_gate_failure(interrupted)) }
}

/// Result of one specification.
#[derive(Serialize)]
pub struct SpecReport {
    /// The ML-L requirement the specification verifies.
    pub requirement_uid: String,
    /// `true` only when the outcome is `Pass`.
    pub passed: bool,
    /// Outcome of the specification.
    pub outcome_kind: OutcomeKind,
    /// What was run.
    pub target: TargetReport,
    /// One entry per constraint.
    pub outcomes: Vec<OutcomeReport>,
    /// Ids of the evidence artefacts behind this result, listed in the manifest.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub evidence_ids: Vec<String>,
    /// Measurement tools that could not measure this specification's jobs,
    /// each with the reason its metrics are null (#160). Omitted when every
    /// tool worked. Schema 3.2.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub tool_errors: Vec<sqt_types::ToolError>,
}

/// Result of one representative workload (SRS-FUNC-022). Schema 3.3.
#[derive(Debug, Serialize)]
#[expect(
    clippy::struct_excessive_bools,
    reason = "the load/execute/valid triple and the overall passed are the four separate facts SRS-FUNC-022 records per workload"
)]
pub struct WorkloadReport {
    /// Identifier of the workload, e.g. `sqt.builtin.regression`.
    pub workload_id: String,
    /// Workload type of the ML Space Profile it covers.
    pub workload_type: WorkloadType,
    /// The binary started: the job completed or timed out on the Runner (no
    /// `EXECUTION_ERROR`, including the never-ran case of #144).
    pub loaded: bool,
    /// The job completed with return code 0.
    pub executed: bool,
    /// The outputs parse as the output shape of the workload's type, with
    /// one entry per input entry.
    pub valid: bool,
    /// `true` only when loaded, executed and valid and every constraint
    /// passed.
    pub passed: bool,
    /// One entry per constraint of the workload.
    pub outcomes: Vec<OutcomeReport>,
    /// Why the load/execute/valid triple or the constraints did not pass.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
    /// Ids of the evidence artefacts behind this result, listed in the
    /// manifest.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub evidence_ids: Vec<String>,
}

/// What a specification ran.
#[derive(Serialize)]
pub struct TargetReport {
    /// Workload type of the job (SRS-FUNC-019); schema 1.2.
    pub workload_type: WorkloadType,
    /// `true` when the specification declared no workload type and this is one
    /// of the jobs it was expanded into (SRS-FUNC-019); omitted when `false`.
    /// Schema 1.2.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub workload_fan_out: bool,
    /// Origin of the specification's inline input: the input file as written
    /// in the specification (`{ file: <path> }`) or `inline text`
    /// (`{ text: "..." }`). The input bytes themselves travel in the job
    /// request and are not copied into the report.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub input: Option<String>,
    /// Timeout of the job in seconds.
    pub timeout_secs: u64,
    /// Measured runs of the job (SRS-IF-002, SRS-DATA-003).
    pub repetitions: u32,
    /// Runs before measurement starts, whose results are discarded
    /// (SRS-IF-002, SRS-DATA-003).
    pub warmup_repetitions: u32,
    /// Latency or throughput measurement (SRS-IF-002, SRS-DATA-003).
    pub mode: sqt_types::MeasurementMode,
    /// Whether all repetitions of the job produced bit-identical outputs, as the
    /// Runner reported it in `output.result_consistent` (SRS-REL-004).
    ///
    /// Aggregated over every job its requirement ran (one per specification
    /// with that UID, one per workload type when a specification declared
    /// none): `true` when every job reported bit-identical outputs, `false`
    /// when one reported non-identical outputs. `null` (omitted from JSON) when
    /// a job reported no indicator — the Runner sent no `output` block, or the
    /// response never arrived (infrastructure error, cancellation).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub result_consistent: Option<bool>,
}

/// Result of one constraint.
#[derive(Debug, Serialize)]
pub struct OutcomeReport {
    /// Wire name of the metric, e.g. `time.avg_ms`.
    pub metric: String,
    /// Comparison operator, e.g. `<=`.
    pub operator: String,
    /// Outcome of the constraint.
    pub outcome_kind: OutcomeKind,
    /// `true` only when the outcome is `Pass`.
    pub passed: bool,
    /// Measured value; NaN when nothing could be measured.
    pub actual: f64,
    /// Threshold.
    pub expected: f64,
    /// Unit of `actual` and `expected`, e.g. `ms`; empty for counts.
    pub unit: String,
    /// Human-readable result.
    pub message: String,
    /// Facts behind the result, e.g. the job id or an error code.
    #[serde(skip_serializing_if = "HashMap::is_empty")]
    pub evidence: HashMap<String, String>,
}

// ---------------------------------------------------------------------------
// Conversion
// ---------------------------------------------------------------------------

impl Report {
    /// Build a `Report` from a completed `RunResult`.
    ///
    /// Provenance must be provided by the caller — it is assembled from the
    /// `VersionResponse` obtained at session start and the active config.
    pub fn from_run_result(result: &RunResult, provenance: RunProvenance) -> Self {
        let combined_consistent = combined_result_consistent(&result.results);
        let results: Vec<SpecReport> = result
            .results
            .iter()
            .zip(combined_consistent)
            .map(|(sr, consistent)| spec_report(sr, consistent))
            .collect();
        let total = results.len();
        let passed = results.iter().filter(|r| r.passed).count();
        let infra_errors =
            results.iter().filter(|r| r.outcome_kind == OutcomeKind::InfraError).count();
        let not_supported =
            results.iter().filter(|r| r.outcome_kind == OutcomeKind::NotSupported).count();
        let cancelled = results.iter().filter(|r| r.outcome_kind == OutcomeKind::Cancelled).count();
        let failed = total - passed - infra_errors - not_supported - cancelled;
        let workloads: Vec<WorkloadReport> = result.workloads.iter().map(workload_report).collect();
        let workloads_total = workloads.len();
        let workloads_passed = workloads.iter().filter(|w| w.passed).count();
        let workloads_failed = workloads_total - workloads_passed;
        let api_coverage = result
            .api_profile
            .as_ref()
            .map(|profile| crate::coverage::build(profile, &result.results, &result.workloads));

        // One outcome per requirement, combined over its specifications as the
        // traceability matrix combines them
        // (FAIL > INFRA_ERROR > NOT_SUPPORTED > PASS).
        let mut uids: Vec<&str> = Vec::new();
        for r in &result.results {
            if !uids.contains(&r.spec.requirement_uid.as_str()) {
                uids.push(&r.spec.requirement_uid);
            }
        }
        let (mut req_passed, mut req_failed, mut req_infra, mut req_unsupported, mut req_cancelled) =
            (0, 0, 0, 0, 0);
        for uid in &uids {
            let of_uid: Vec<_> =
                result.results.iter().filter(|r| r.spec.requirement_uid == *uid).collect();
            match crate::traceability::combined_outcome(&of_uid) {
                Some("PASS") => req_passed += 1,
                Some("FAIL") => req_failed += 1,
                Some("CANCELLED") => req_cancelled += 1,
                Some("NOT_SUPPORTED") => req_unsupported += 1,
                Some(_) => req_infra += 1,
                None => {}
            }
        }
        Self {
            schema_version: SCHEMA_VERSION,
            run_id: None,
            evidence_manifest: None,
            timestamp: result.timestamp.clone(),
            config_version: result.config_version.clone(),
            interrupted: result.interrupted,
            provenance,
            discovery: result.discovery.clone(),
            note: result
                .discovery
                .as_ref()
                .filter(|d| d.status == "empty")
                .map(|_| crate::traceability::NO_BASELINE_NOTE.to_owned()),
            summary: Summary {
                total,
                passed,
                failed,
                not_supported,
                infra_errors,
                cancelled,
                requirements_total: uids.len(),
                requirements_passed: req_passed,
                requirements_failed: req_failed,
                requirements_infra_errors: req_infra,
                requirements_not_supported: req_unsupported,
                requirements_cancelled: req_cancelled,
                output_errors: Vec::new(),
                workloads_total,
                workloads_passed,
                workloads_failed,
            },
            results,
            workloads,
            api_coverage,
        }
    }
}

/// Per-specification evidence file (`evidence/outcomes/*.json`): the
/// [`SpecReport`] with its own `schema_version` first (SRS-DATA-001, #157).
#[derive(Serialize)]
pub struct OutcomeEvidence<'a> {
    /// Report schema version, [`SCHEMA_VERSION`].
    pub schema_version: &'static str,
    /// The specification's report entry.
    #[serde(flatten)]
    pub report: &'a SpecReport,
}

/// Per-workload evidence file (`evidence/outcomes/*workload*.json`): the
/// [`WorkloadReport`] with its own `schema_version` first (SRS-FUNC-022).
#[derive(Serialize)]
pub struct WorkloadOutcomeEvidence<'a> {
    /// Report schema version, [`SCHEMA_VERSION`].
    pub schema_version: &'static str,
    /// The workload's report entry.
    #[serde(flatten)]
    pub report: &'a WorkloadReport,
}

/// The report kind of an evaluated outcome.
fn kind_of(outcome: &crate::constraint::ConstraintOutcome) -> OutcomeKind {
    if outcome.passed {
        OutcomeKind::Pass
    } else if outcome.is_not_supported() {
        OutcomeKind::NotSupported
    } else {
        OutcomeKind::Fail
    }
}

/// The wire name of an instrumentation, e.g. `gprof`.
pub(crate) fn instrumentation_name(instrumentation: &sqt_types::Instrumentation) -> String {
    serde_json::to_value(instrumentation)
        .ok()
        .and_then(|v| v.as_str().map(str::to_string))
        .unwrap_or_default()
}

/// One outcome per declared constraint for a specification the run did not
/// evaluate normally: an infrastructure error, or a job cancelled on the Runner
/// (SRS-FUNC-009, #158). Each outcome keeps the declared constraint's metric,
/// operator and threshold, and carries the failure message and evidence.
fn unevaluated_outcomes(sr: &SpecResult, kind: &OutcomeKind) -> Vec<OutcomeReport> {
    use crate::specs::OutcomeKind as SpecOutcomeKind;

    let mut outcomes = Vec::new();
    let declared = sr.spec.constraints.len() + sr.spec.unreconcilable.len();
    if declared == 0 {
        // A specification without declared constraints still gets the
        // recorded outcomes (or one synthetic row, if it has none).
        let fallback_metric = match sr.outcome {
            SpecOutcomeKind::Cancelled => "cancelled",
            _ => "infra",
        };
        let recorded: Vec<_> = sr
            .outcomes
            .iter()
            .map(|o| OutcomeReport {
                metric: fallback_metric.to_owned(),
                operator: "n/a".to_owned(),
                outcome_kind: kind.clone(),
                passed: false,
                actual: o.actual,
                expected: o.expected,
                unit: String::new(),
                message: o.message.clone(),
                evidence: o.evidence.clone(),
            })
            .collect();
        return if recorded.is_empty() {
            vec![OutcomeReport {
                metric: fallback_metric.to_owned(),
                operator: "n/a".to_owned(),
                outcome_kind: kind.clone(),
                passed: false,
                actual: f64::NAN,
                expected: f64::NAN,
                unit: String::new(),
                message: String::new(),
                evidence: HashMap::new(),
            }]
        } else {
            recorded
        };
    }

    let fallback = sr.outcomes.first();
    let mut at = 0usize;
    for constraint in &sr.spec.constraints {
        let recorded = sr.outcomes.get(at).or(fallback);
        at += 1;
        outcomes.push(OutcomeReport {
            metric: constraint.metric_name().to_owned(),
            operator: constraint.op().to_string(),
            outcome_kind: kind.clone(),
            passed: false,
            actual: recorded.map_or(f64::NAN, |o| o.actual),
            expected: constraint.expected(),
            unit: constraint.unit().to_owned(),
            message: recorded.map_or_else(String::new, |o| o.message.clone()),
            evidence: recorded.map_or_else(HashMap::new, |o| o.evidence.clone()),
        });
    }
    for unreconcilable in &sr.spec.unreconcilable {
        let recorded = sr.outcomes.get(at).or(fallback);
        at += 1;
        outcomes.push(OutcomeReport {
            metric: unreconcilable.metric.clone(),
            operator: unreconcilable.operator.clone(),
            outcome_kind: kind.clone(),
            passed: false,
            actual: recorded.map_or(f64::NAN, |o| o.actual),
            expected: f64::NAN,
            unit: String::new(),
            message: recorded.map_or_else(String::new, |o| o.message.clone()),
            evidence: recorded.map_or_else(HashMap::new, |o| o.evidence.clone()),
        });
    }
    outcomes
}

/// Build the report entry of one workload (SRS-FUNC-022).
pub(crate) fn workload_report(wr: &crate::workloads::WorkloadResult) -> WorkloadReport {
    let evaluated = &wr.outcomes;
    let outcomes = wr
        .workload
        .constraints
        .iter()
        .zip(evaluated)
        .map(|(constraint, outcome)| OutcomeReport {
            metric: constraint.metric_name().to_owned(),
            operator: constraint.op().to_string(),
            outcome_kind: kind_of(outcome),
            passed: outcome.passed,
            actual: outcome.actual,
            expected: outcome.expected,
            unit: constraint.unit().to_owned(),
            message: outcome.message.clone(),
            evidence: outcome.evidence.clone(),
        })
        .chain(
            wr.workload
                .unreconcilable
                .iter()
                .zip(evaluated.iter().skip(wr.workload.constraints.len()))
                .map(|(u, outcome)| OutcomeReport {
                    metric: u.metric.clone(),
                    operator: u.operator.clone(),
                    outcome_kind: OutcomeKind::Fail,
                    passed: false,
                    actual: outcome.actual,
                    expected: outcome.expected,
                    unit: String::new(),
                    message: outcome.message.clone(),
                    evidence: outcome.evidence.clone(),
                }),
        )
        .collect();
    WorkloadReport {
        workload_id: wr.workload.workload_id.clone(),
        workload_type: wr.workload.workload_type.clone(),
        loaded: wr.loaded,
        executed: wr.executed,
        valid: wr.valid,
        passed: wr.passed(),
        outcomes,
        message: wr.message.clone(),
        evidence_ids: wr.evidence.clone(),
    }
}

#[expect(
    clippy::too_many_lines,
    reason = "the SpecResult -> report mapping is kept in one place so the rows and the JSON stay in step"
)]
pub(crate) fn spec_report(sr: &SpecResult, result_consistent: Option<bool>) -> SpecReport {
    use crate::specs::OutcomeKind as SpecOutcomeKind;

    let report_outcome_kind = match sr.outcome {
        SpecOutcomeKind::Pass => OutcomeKind::Pass,
        SpecOutcomeKind::Fail => OutcomeKind::Fail,
        SpecOutcomeKind::NotSupported => OutcomeKind::NotSupported,
        SpecOutcomeKind::InfraError => OutcomeKind::InfraError,
        SpecOutcomeKind::Cancelled => OutcomeKind::Cancelled,
    };

    // For normal Pass/Fail results, zip constraints with outcomes so the
    // metric name and operator are available. For InfraError and Cancelled
    // results, emit one outcome per declared constraint with its metric,
    // operator and threshold (SRS-FUNC-009, #158).
    let outcomes: Vec<OutcomeReport> =
        if matches!(sr.outcome, SpecOutcomeKind::InfraError | SpecOutcomeKind::Cancelled) {
            unevaluated_outcomes(sr, &report_outcome_kind)
        } else {
            // One outcome per constraint, followed by one per unreconcilable
            // constraint (SRS-FUNC-004), one per requested instrumentation
            // (#103), and — for a spec that does not constrain `return_code` —
            // the implicit exit-code gate (#144).
            debug_assert_eq!(
                sr.spec.constraints.len()
                    + sr.spec.unreconcilable.len()
                    + sr.spec.instrumentation.len()
                    + usize::from(sr.implicit_return_code_gate),
                sr.outcomes.len(),
                "constraint and outcome counts must match — orchestrator bug"
            );
            let (evaluated, rest) =
                sr.outcomes.split_at(sr.spec.constraints.len().min(sr.outcomes.len()));
            let (unreconcilable, rest) =
                rest.split_at(sr.spec.unreconcilable.len().min(rest.len()));
            let (requested, gate) = rest.split_at(sr.spec.instrumentation.len().min(rest.len()));
            let mut reported: Vec<OutcomeReport> = sr
                .spec
                .constraints
                .iter()
                .zip(evaluated)
                .map(|(constraint, outcome)| OutcomeReport {
                    metric: constraint.metric_name().to_owned(),
                    operator: constraint.op().to_string(),
                    outcome_kind: kind_of(outcome),
                    passed: outcome.passed,
                    actual: outcome.actual,
                    expected: outcome.expected,
                    unit: constraint.unit().to_owned(),
                    message: outcome.message.clone(),
                    evidence: outcome.evidence.clone(),
                })
                .chain(sr.spec.unreconcilable.iter().zip(unreconcilable).map(|(u, outcome)| {
                    OutcomeReport {
                        metric: u.metric.clone(),
                        operator: u.operator.clone(),
                        outcome_kind: OutcomeKind::Fail,
                        passed: false,
                        actual: outcome.actual,
                        expected: outcome.expected,
                        unit: String::new(),
                        message: outcome.message.clone(),
                        evidence: outcome.evidence.clone(),
                    }
                }))
                .chain(sr.spec.instrumentation.iter().zip(requested).map(|(i, outcome)| {
                    OutcomeReport {
                        metric: format!("instrumentation.{}", instrumentation_name(i)),
                        operator: "n/a".to_owned(),
                        outcome_kind: kind_of(outcome),
                        passed: outcome.passed,
                        actual: outcome.actual,
                        expected: outcome.expected,
                        unit: String::new(),
                        message: outcome.message.clone(),
                        evidence: outcome.evidence.clone(),
                    }
                }))
                .collect();
            if let Some(outcome) = gate.first() {
                reported.push(OutcomeReport {
                    metric: "return_code".to_owned(),
                    operator: crate::constraint::Op::Eq.to_string(),
                    outcome_kind: kind_of(outcome),
                    passed: outcome.passed,
                    actual: outcome.actual,
                    expected: outcome.expected,
                    unit: String::new(),
                    message: outcome.message.clone(),
                    evidence: outcome.evidence.clone(),
                });
            }
            reported
        };

    SpecReport {
        requirement_uid: sr.spec.requirement_uid.clone(),
        passed: sr.passed,
        outcome_kind: report_outcome_kind,
        target: TargetReport {
            workload_type: sr.spec.workload_type.clone(),
            workload_fan_out: sr.spec.fan_out,
            input: sr.spec.target.input.as_ref().map(|i| i.label.clone()),
            timeout_secs: sr.spec.target.timeout.as_secs(),
            repetitions: sr.spec.measurement.repetitions,
            warmup_repetitions: sr.spec.measurement.warmup_repetitions,
            mode: sr.spec.measurement.mode.clone(),
            result_consistent,
        },
        outcomes,
        evidence_ids: sr.evidence.clone(),
        tool_errors: sr.tool_errors.clone(),
    }
}

/// The `result_consistent` of every specification in `results`, in order, each
/// combined over the specifications of its requirement (SRS-REL-004).
///
/// A requirement's jobs are the specifications that carry its UID: one per
/// workload type when the spec declared none (SRS-FUNC-019), plus every
/// further spec file for the same UID. The indicator is combined as
/// all-`true` → `true`, any `false` → `false`, otherwise `None`.
///
/// Each specification's value comes from its primary job's response
/// (`SpecResult::result_consistent`), never from an outcome's evidence: a
/// constraint on a tooling metric or an unavailable metric must not hide it.
pub(crate) fn combined_result_consistent(results: &[SpecResult]) -> Vec<Option<bool>> {
    results
        .iter()
        .map(|sr| {
            let of_uid = results
                .iter()
                .filter(|r| r.spec.requirement_uid == sr.spec.requirement_uid)
                .map(|r| r.result_consistent);
            combine_result_consistent(of_uid)
        })
        .collect()
}

/// All `true` → `true`; any `false` → `false`; otherwise (a job that reported
/// nothing among them) → `None`.
fn combine_result_consistent(values: impl Iterator<Item = Option<bool>>) -> Option<bool> {
    let values: Vec<Option<bool>> = values.collect();
    if values.contains(&Some(false)) {
        return Some(false);
    }
    (!values.is_empty() && values.iter().all(|v| *v == Some(true))).then_some(true)
}

// ---------------------------------------------------------------------------
// Output
// ---------------------------------------------------------------------------

/// Wire name of a workload type, e.g. `time_series_forecasting`.
pub fn workload_name(workload: &WorkloadType) -> &'static str {
    match workload {
        WorkloadType::ObjectDetection => "object_detection",
        WorkloadType::ImageClassification => "image_classification",
        WorkloadType::PixelSegmentation => "pixel_segmentation",
        WorkloadType::Classification => "classification",
        WorkloadType::Regression => "regression",
        WorkloadType::TimeSeriesForecasting => "time_series_forecasting",
    }
}

/// The wire name of an output type, as contract 3.0 spells it.
pub fn output_type_name(output_type: sqt_types::OutputType) -> &'static str {
    match output_type {
        sqt_types::OutputType::ClassificationLabels => "classification_labels",
        sqt_types::OutputType::BoundingBoxes => "bounding_boxes",
        sqt_types::OutputType::SegmentationMasks => "segmentation_masks",
        sqt_types::OutputType::RegressionValues => "regression_values",
        sqt_types::OutputType::TimeseriesPredictions => "timeseries_predictions",
    }
}

/// Wire-style label of an outcome kind, as the terminal summary prints it.
fn outcome_label(kind: &OutcomeKind) -> &'static str {
    match kind {
        OutcomeKind::Pass => "PASS",
        OutcomeKind::Fail => "FAIL",
        OutcomeKind::NotSupported => "NOT SUPPORTED",
        OutcomeKind::Cancelled => "CANCELLED",
        OutcomeKind::InfraError => "[INFRA]",
    }
}

/// How a specification is named in the terminal summary and the PDF: its
/// requirement UID, followed by the workload type when the specification was
/// expanded from one without a declared workload type (SRS-FUNC-019).
fn spec_label(spec: &SpecReport) -> String {
    if spec.target.workload_fan_out {
        format!("{} [{}]", spec.requirement_uid, workload_name(&spec.target.workload_type))
    } else {
        spec.requirement_uid.clone()
    }
}

/// Print the end-of-run summary to stdout (SRS-OPS-003).
///
/// A closed stdout (`EPIPE`, e.g. `| head`) is ignored so the process still
/// exits with its normal 0/1/2 code (#157).
pub fn print_terminal(report: &Report, run_dir: &Path) {
    crate::console::text(format_args!("{}", render_terminal(report, run_dir)));
}

/// The end-of-run summary (SRS-OPS-003): every specification with its state
/// and its constraints, the counts of specifications and constraints, and
/// where the run's report and evidence are.
#[expect(
    clippy::too_many_lines,
    reason = "the end-of-run summary is one top-to-bottom rendering of every reported fact"
)]
pub fn render_terminal(report: &Report, run_dir: &Path) -> String {
    use std::fmt::Write as _;
    let mut out = String::new();
    for spec in &report.results {
        // A specification the run never got to evaluate is blocked (SRS-OPS-003).
        // A specification without outcomes is an infrastructure error, not
        // blocked: `all` alone would hold for an empty list.
        let all_coded = |code: &str| {
            spec.outcome_kind == OutcomeKind::InfraError
                && !spec.outcomes.is_empty()
                && spec
                    .outcomes
                    .iter()
                    .all(|o| o.evidence.get("error_code").is_some_and(|c| c == code))
        };
        let blocked = all_coded(crate::orchestrator::RUN_ABORTED);
        let status = match spec.outcome_kind {
            _ if blocked => "BLOCKED",
            OutcomeKind::Pass => "PASS",
            OutcomeKind::Fail => "FAIL",
            OutcomeKind::NotSupported => "NOT SUPPORTED",
            OutcomeKind::Cancelled => "CANCELLED",
            OutcomeKind::InfraError => "[INFRA]",
        };
        let _ = writeln!(out, "{:<60} {status}", spec_label(spec));
        for outcome in &spec.outcomes {
            let outcome_label = match outcome.outcome_kind {
                OutcomeKind::Pass => "PASS",
                OutcomeKind::Fail => "FAIL",
                OutcomeKind::NotSupported => "NOT SUPPORTED",
                OutcomeKind::Cancelled => "CANCELLED",
                OutcomeKind::InfraError => "[INFRA]",
            };
            let _ =
                writeln!(out, "    {:<20} {} {}", outcome.metric, outcome_label, outcome.message);

            // Surface what the Runner said beneath an [INFRA] outcome, and
            // beneath a NOT SUPPORTED one its refusal produced (SRS-REL-003,
            // #117): the error code, message and structured details.
            let runner_error = outcome.outcome_kind == OutcomeKind::InfraError
                || (outcome.outcome_kind == OutcomeKind::NotSupported
                    && outcome.evidence.contains_key("error_code"));
            if runner_error {
                let error_code =
                    outcome.evidence.get("error_code").map_or("UNKNOWN", String::as_str);
                let error_message =
                    outcome.evidence.get("error_message").map_or("", String::as_str);
                let _ =
                    writeln!(out, "        error_code={error_code} error_message={error_message}");
                if let Some(details) = outcome.evidence.get("error_details") {
                    let _ = writeln!(out, "        error_details={details}");
                }
            }
        }
        // Show result_consistent in the evidence section.
        if let Some(rc) = spec.target.result_consistent {
            let _ = writeln!(out, "    result_consistent: {rc}");
        }
    }
    for workload in &report.workloads {
        let status = if workload.passed { "PASS" } else { "FAIL" };
        let _ = writeln!(out, "workload {:<51} {status}", workload.workload_id);
        let _ = writeln!(
            out,
            "    loaded={} executed={} valid={} ({})",
            workload.loaded,
            workload.executed,
            workload.valid,
            workload_name(&workload.workload_type),
        );
        if let Some(message) = &workload.message {
            let _ = writeln!(out, "    {message}");
        }
        for outcome in &workload.outcomes {
            let outcome_label = match outcome.outcome_kind {
                OutcomeKind::Pass => "PASS",
                OutcomeKind::Fail => "FAIL",
                OutcomeKind::NotSupported => "NOT SUPPORTED",
                OutcomeKind::Cancelled => "CANCELLED",
                OutcomeKind::InfraError => "[INFRA]",
            };
            let _ =
                writeln!(out, "    {:<20} {} {}", outcome.metric, outcome_label, outcome.message);
        }
    }
    if let Some(coverage) = &report.api_coverage {
        let _ = writeln!(
            out,
            "API coverage: {}/{} elements exercised, {} not exercised",
            coverage.exercised, coverage.elements_total, coverage.not_exercised
        );
        for element in &coverage.elements {
            let status = match (&element.exercised, &element.outcome, &element.not_exercised_reason)
            {
                (true, Some(outcome), _) => {
                    let items: Vec<String> = element
                        .exercised_by
                        .iter()
                        .map(|i| {
                            format!("{} {} ({})", i.kind.name(), i.id, outcome_label(&i.outcome))
                        })
                        .collect();
                    format!("EXERCISED {} by {}", outcome_label(outcome), items.join(", "))
                }
                (false, _, Some(reason)) => {
                    let mut line = format!("NOT EXERCISED — {}", reason.phrase());
                    if !element.declared_by.is_empty() {
                        let items: Vec<String> = element
                            .declared_by
                            .iter()
                            .map(|i| {
                                format!(
                                    "{} {} ({})",
                                    i.kind.name(),
                                    i.id,
                                    outcome_label(&i.outcome)
                                )
                            })
                            .collect();
                        let _ = write!(line, " [declared by {}]", items.join(", "));
                    }
                    line
                }
                _ => "NOT EXERCISED".to_owned(),
            };
            let _ = writeln!(out, "    {:<30} {status}", element.id);
        }
    }
    let _ = writeln!(out, "{}", "─".repeat(50));
    match &report.discovery {
        Some(d) if d.status == "empty" => {
            let _ = writeln!(out, "Runner-declared requirements: none obtained (empty discovery)");
        }
        Some(d) => {
            let _ = writeln!(
                out,
                "Runner-declared requirements: {} testable, {} compliant by declaration \
                 ({} documents, {} attachments preserved)",
                d.testable,
                d.compliant_by_declaration,
                d.documents.len(),
                d.attachments.len()
            );
        }
        None => {}
    }
    if let Some(note) = &report.note {
        let _ = writeln!(out, "Note: {note}");
    }
    if let Some(profile) = &report.provenance.api_profile {
        let _ = writeln!(
            out,
            "API profile: {} {} ({}, {} element(s))",
            profile.name, profile.version, profile.id, profile.element_count
        );
    }
    render_counts(&mut out, report);
    if !report.summary.output_errors.is_empty() {
        let _ = writeln!(
            out,
            "OUTPUT FAILURE — the run is an infrastructure failure ({} write(s) failed):",
            report.summary.output_errors.len()
        );
        for error in &report.summary.output_errors {
            let _ = writeln!(out, "  {error}");
        }
    }
    match report.run_id.as_deref() {
        Some(run) => {
            let _ = writeln!(out, "Run {run} — report and evidence in {}", run_dir.display());
        }
        None => {
            let _ = writeln!(out, "Report and evidence in {}", run_dir.display());
        }
    }
    out
}

/// The count lines of the end-of-run summary: specifications, requirements
/// and constraints by outcome.
fn render_counts(out: &mut String, report: &Report) {
    use std::fmt::Write as _;
    let interrupted_note = if report.interrupted { " [INTERRUPTED]" } else { "" };
    let _ = writeln!(
        out,
        "{}/{} specs passed, {} failed, {} not supported, {} cancelled, {} infra errors{interrupted_note}",
        report.summary.passed,
        report.summary.total,
        report.summary.failed,
        report.summary.not_supported,
        report.summary.cancelled,
        report.summary.infra_errors,
    );
    let s = &report.summary;
    let _ = writeln!(
        out,
        "{}/{} requirements passed, {} failed, {} not supported, {} cancelled, {} infra errors",
        s.requirements_passed,
        s.requirements_total,
        s.requirements_failed,
        s.requirements_not_supported,
        s.requirements_cancelled,
        s.requirements_infra_errors,
    );
    let (mut passed, mut failed, mut unsupported, mut cancelled, mut infra) =
        (0usize, 0usize, 0usize, 0usize, 0usize);
    for outcome in report.results.iter().flat_map(|spec| &spec.outcomes) {
        match outcome.outcome_kind {
            OutcomeKind::Pass => passed += 1,
            OutcomeKind::Fail => failed += 1,
            OutcomeKind::NotSupported => unsupported += 1,
            OutcomeKind::Cancelled => cancelled += 1,
            OutcomeKind::InfraError => infra += 1,
        }
    }
    let _ = writeln!(
        out,
        "{passed}/{} constraints passed, {failed} failed, {unsupported} not supported, \
         {cancelled} cancelled, {infra} infra errors",
        passed + failed + unsupported + cancelled + infra,
    );
    if s.workloads_total > 0 {
        let _ = writeln!(
            out,
            "{}/{} workloads passed, {} failed",
            s.workloads_passed, s.workloads_total, s.workloads_failed
        );
    }
}

/// Bundle a run directory into `<run_dir>/qdp.zip`: the report, PDF,
/// traceability files and the whole `evidence/` tree, under their paths
/// relative to the run directory.
///
/// Files are streamed entry by entry into the archive (never read whole into
/// memory), entries allow ZIP64 (`large_file`) for files over 4 GiB, and any
/// entry that cannot be read fails the archive instead of being left out
/// (#157). The archive is written atomically: a failure leaves no partial
/// `qdp.zip`.
///
/// # Errors
///
/// Returns an error naming the archive or the entry if the directory cannot
/// be walked, an entry cannot be read or the archive cannot be written.
pub fn write_qdp(run_dir: &Path) -> anyhow::Result<std::path::PathBuf> {
    let qdp_path = run_dir.join("qdp.zip");
    let files = collect_qdp_files(run_dir, &qdp_path)?;
    write_qdp_archive(run_dir, &qdp_path, &files)?;
    Ok(qdp_path)
}

/// Every file of `run_dir` to bundle, sorted, excluding `qdp_path` itself.
/// A walk error is returned, not skipped (#157).
fn collect_qdp_files(run_dir: &Path, qdp_path: &Path) -> anyhow::Result<Vec<std::path::PathBuf>> {
    use anyhow::Context as _;

    let mut files = Vec::new();
    for entry in walkdir::WalkDir::new(run_dir).min_depth(1) {
        let entry =
            entry.with_context(|| format!("cannot walk run directory {}", run_dir.display()))?;
        if entry.file_type().is_file() && entry.path() != qdp_path {
            files.push(entry.into_path());
        }
    }
    files.sort();
    Ok(files)
}

/// Stream `files` (relative to `run_dir`) into `qdp_path` atomically.
fn write_qdp_archive(
    run_dir: &Path,
    qdp_path: &Path,
    files: &[std::path::PathBuf],
) -> anyhow::Result<()> {
    use anyhow::Context as _;
    use zip::write::SimpleFileOptions;

    crate::atomic::write_with(qdp_path, |file| {
        let mut zip = zip::ZipWriter::new(file);
        let options = SimpleFileOptions::default()
            .compression_method(zip::CompressionMethod::Deflated)
            .large_file(true);
        for path in files {
            let rel = path.strip_prefix(run_dir).map_err(|e| {
                std::io::Error::other(format!("cannot archive {}: {e}", path.display()))
            })?;
            let mut input = std::fs::File::open(path).map_err(|e| {
                std::io::Error::new(e.kind(), format!("cannot read {}: {e}", path.display()))
            })?;
            zip.start_file(rel.to_string_lossy(), options).map_err(|e| {
                std::io::Error::other(format!("cannot add {} to QDP: {e}", rel.display()))
            })?;
            std::io::copy(&mut input, &mut zip).map_err(|e| {
                std::io::Error::new(e.kind(), format!("cannot read {}: {e}", path.display()))
            })?;
        }
        zip.finish()
            .map_err(|e| std::io::Error::other(format!("cannot finish QDP archive: {e}")))?;
        Ok(())
    })
    .with_context(|| format!("cannot write QDP archive {}", qdp_path.display()))?;
    tracing::info!("QDP archive written to {}", qdp_path.display());
    Ok(())
}

/// Serialize the report as pretty-printed JSON to `path` atomically.
///
/// # Errors
///
/// Returns an error naming `path` if serialization fails or the file cannot
/// be written.
pub fn write_json(report: &Report, path: &Path) -> Result<()> {
    use anyhow::Context as _;

    let json = serde_json::to_vec_pretty(report).context("cannot serialise report to JSON")?;
    crate::atomic::write(path, &json)
        .with_context(|| format!("cannot write report JSON: {}", path.display()))
}

// ---------------------------------------------------------------------------
// PDF report (simple, unstyled — a richer typst/template engine comes later)
// ---------------------------------------------------------------------------

/// One pre-laid-out text line for the PDF renderer.
struct PdfLine {
    text: String,
    size: f32,
    bold: bool,
}

impl PdfLine {
    fn normal(text: impl Into<String>) -> Self {
        Self { text: text.into(), size: 10.0, bold: false }
    }
    fn bold(text: impl Into<String>, size: f32) -> Self {
        Self { text: text.into(), size, bold: true }
    }
    fn blank() -> Self {
        Self { text: String::new(), size: 10.0, bold: false }
    }
}

/// Printable width of an A4 page with 15 mm margins, in millimetres.
const PAGE_TEXT_WIDTH_MM: f32 = 180.0;

/// The most characters of Helvetica at `size` pt that fit the page width.
///
/// Helvetica's average glyph advance is well under 0.6 em, so 0.6 em per
/// character is a safe upper bound and nothing runs off the page.
fn max_chars_for(size: f32) -> usize {
    let char_mm = size * 0.6 * 25.4 / 72.0;
    #[expect(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "the page width and font size are small positive constants"
    )]
    let max = (PAGE_TEXT_WIDTH_MM / char_mm).floor().max(1.0) as usize;
    max
}

/// Word-wrap `text` to lines of at most `max` characters (#157). Words break
/// at whitespace; a single word longer than `max` is split at `max`. Nothing
/// is clipped: every character (except the whitespace at a break) survives.
fn wrap_text(text: &str, max: usize) -> Vec<String> {
    let max = max.max(1);
    if text.chars().count() <= max {
        return vec![text.to_string()];
    }
    let mut lines = Vec::new();
    let mut rest = text;
    while rest.chars().count() > max {
        let split_at = rest.char_indices().nth(max).map_or(rest.len(), |(i, _)| i);
        let head = &rest[..split_at];
        match head.rfind(char::is_whitespace) {
            Some(at) if at > 0 => {
                lines.push(rest[..at].to_string());
                rest = rest[at..].trim_start();
            }
            _ => {
                lines.push(head.to_string());
                rest = &rest[split_at..];
            }
        }
    }
    if !rest.is_empty() {
        lines.push(rest.to_string());
    }
    lines
}

/// Flatten a [`Report`] into a top-to-bottom sequence of text lines.
#[expect(
    clippy::too_many_lines,
    reason = "the PDF is one top-to-bottom rendering of every reported fact, like the terminal summary"
)]
fn report_lines(report: &Report) -> Vec<PdfLine> {
    let s = &report.summary;
    let p = &report.provenance;
    let interrupted = if report.interrupted { "  [INTERRUPTED]" } else { "" };

    let mut lines = vec![
        PdfLine::bold("SQT Qualification Report", 16.0),
        PdfLine::normal(format!("Generated: {}", report.timestamp)),
        PdfLine::normal(format!("Config version: {}", report.config_version)),
        PdfLine::normal(format!(
            "Reporter {} — Runner {} ({}, {})",
            p.sqt_version, p.runner_version, p.runner_target_id, p.runner_os
        )),
        PdfLine::normal(format!("Runner URL: {}", p.config_summary.runner_url)),
    ];
    if let Some(profile) = &p.api_profile {
        lines.push(PdfLine::normal(format!(
            "API profile: {} {} ({}, {} element(s))",
            profile.name, profile.version, profile.id, profile.element_count
        )));
    }
    lines.extend([
        PdfLine::blank(),
        PdfLine::bold(
            format!(
                "Summary: {}/{} requirements passed, {} failed, {} not supported, \
                 {} cancelled, {} infra errors{interrupted}",
                s.requirements_passed,
                s.requirements_total,
                s.requirements_failed,
                s.requirements_not_supported,
                s.requirements_cancelled,
                s.requirements_infra_errors
            ),
            12.0,
        ),
        PdfLine::normal(format!(
            "Specifications: {}/{} passed, {} failed, {} not supported, {} cancelled, \
             {} infra errors",
            s.passed, s.total, s.failed, s.not_supported, s.cancelled, s.infra_errors
        )),
        PdfLine::blank(),
    ]);
    if let Some(note) = &report.note {
        lines.push(PdfLine::normal(format!("Note: {note}")));
        lines.push(PdfLine::blank());
    }

    for spec in &report.results {
        let status = match spec.outcome_kind {
            OutcomeKind::Pass => "PASS",
            OutcomeKind::Fail => "FAIL",
            OutcomeKind::NotSupported => "NOT SUPPORTED",
            OutcomeKind::Cancelled => "CANCELLED",
            OutcomeKind::InfraError => "INFRA",
        };
        lines.push(PdfLine::bold(format!("{}  [{status}]", spec_label(spec)), 11.0));
        for outcome in &spec.outcomes {
            lines.push(PdfLine::normal(format!("    {}  {}", outcome.metric, outcome.message)));
        }
        for tool_error in &spec.tool_errors {
            lines.push(PdfLine::normal(format!(
                "    tool error: {}: {}",
                tool_error.tool, tool_error.reason
            )));
        }
        if let Some(rc) = spec.target.result_consistent {
            lines.push(PdfLine::normal(format!("    result_consistent: {rc}")));
        }
        lines.push(PdfLine::blank());
    }

    if !report.workloads.is_empty() {
        lines.push(PdfLine::bold("Workloads", 12.0));
        for workload in &report.workloads {
            let status = if workload.passed { "PASS" } else { "FAIL" };
            lines.push(PdfLine::normal(format!(
                "{}  [{status}]  loaded={} executed={} valid={}",
                workload.workload_id, workload.loaded, workload.executed, workload.valid
            )));
            if let Some(message) = &workload.message {
                lines.push(PdfLine::normal(format!("    {message}")));
            }
            for outcome in &workload.outcomes {
                lines.push(PdfLine::normal(format!("    {}  {}", outcome.metric, outcome.message)));
            }
        }
        lines.push(PdfLine::blank());
    }

    if let Some(coverage) = &report.api_coverage {
        lines.push(PdfLine::bold("API Coverage", 12.0));
        lines.push(PdfLine::normal(format!(
            "{}/{} elements exercised, {} not exercised",
            coverage.exercised, coverage.elements_total, coverage.not_exercised
        )));
        for element in &coverage.elements {
            let status = match (&element.outcome, &element.not_exercised_reason) {
                (Some(outcome), _) => {
                    let items: Vec<String> = element
                        .exercised_by
                        .iter()
                        .map(|i| {
                            format!("{} {} ({})", i.kind.name(), i.id, outcome_label(&i.outcome))
                        })
                        .collect();
                    format!("EXERCISED {} by {}", outcome_label(outcome), items.join(", "))
                }
                (None, Some(reason)) => format!("NOT EXERCISED — {}", reason.phrase()),
                _ => "NOT EXERCISED".to_owned(),
            };
            lines.push(PdfLine::normal(format!("    {}  {status}", element.id)));
        }
        lines.push(PdfLine::blank());
    }

    lines
}

/// Render the report as a simple, unstyled PDF at `path`.
///
/// Uses built-in (non-embedded) Helvetica so no font files are required. Layout
/// is plain top-to-bottom text with naive pagination — styling, tables, and a
/// proper template engine are deferred.
///
/// # Errors
///
/// Returns an error if the document cannot be built or the file cannot be written.
pub fn write_pdf(report: &Report, path: &Path) -> Result<()> {
    use anyhow::Context as _;
    use printpdf::{
        BuiltinFont, Mm, Op, PdfDocument, PdfFontHandle, PdfPage, PdfSaveOptions, Point, Pt,
        TextItem,
    };

    // A4 portrait. Margins and cursor are in millimetres (printpdf uses f32).
    const PAGE_W: f32 = 210.0;
    const PAGE_H: f32 = 297.0;
    const LEFT: f32 = 15.0;
    const TOP: f32 = 280.0;
    const BOTTOM: f32 = 15.0;

    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }

    let mut pages = Vec::new();
    let mut ops = Vec::new();
    let mut y = TOP;

    for line in report_lines(report) {
        let line_height = line.size * 0.5; // ~mm per pt, generous leading
        for wrapped in wrap_text(&line.text, max_chars_for(line.size)) {
            if y - line_height < BOTTOM {
                pages.push(PdfPage::new(Mm(PAGE_W), Mm(PAGE_H), std::mem::take(&mut ops)));
                y = TOP;
            }
            if !wrapped.is_empty() {
                let font =
                    if line.bold { BuiltinFont::HelveticaBold } else { BuiltinFont::Helvetica };
                ops.extend([
                    Op::StartTextSection,
                    Op::SetTextCursor { pos: Point::new(Mm(LEFT), Mm(y)) },
                    Op::SetFont { font: PdfFontHandle::Builtin(font), size: Pt(line.size) },
                    Op::ShowText { items: vec![TextItem::Text(wrapped)] },
                    Op::EndTextSection,
                ]);
            }
            y -= line_height;
        }
    }
    pages.push(PdfPage::new(Mm(PAGE_W), Mm(PAGE_H), ops));

    let mut warnings = Vec::new();
    let bytes = PdfDocument::new("SQT Qualification Report")
        .with_pages(pages)
        .save(&PdfSaveOptions::default(), &mut warnings);
    for w in &warnings {
        tracing::debug!("PDF writer: {w:?}");
    }
    crate::atomic::write(path, &bytes)
        .with_context(|| format!("cannot write PDF report: {}", path.display()))?;
    tracing::info!("PDF report written to {}", path.display());
    Ok(())
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
#[expect(clippy::float_cmp, reason = "constraint thresholds and measured test values are exact")]
mod tests {
    use std::{path::PathBuf, time::Duration};

    use super::*;
    use crate::{
        constraint::{Constraint, ConstraintOutcome, Op},
        metrics::{Platform, Target},
        specs::{RunResult, SpecResult, TestSpec},
    };

    fn make_target(_binary: &str) -> Target {
        Target {
            input: None,
            platform: Platform::Local,
            working_dir: PathBuf::from("."),
            timeout: Duration::from_secs(30),
        }
    }

    fn make_spec(uid: &str, binary: &str) -> TestSpec {
        TestSpec {
            requirement_uid: uid.to_string(),
            target: make_target(binary),
            constraints: vec![Constraint::return_code(Op::Eq, 0)],
            ..Default::default()
        }
    }

    fn make_provenance() -> RunProvenance {
        RunProvenance {
            sqt_version: "0.1.0".to_string(),
            runner_version: "0.2.0".to_string(),
            runner_target_id: "gr740-leon4".to_string(),
            runner_os: "linux".to_string(),
            runner_toolchain_versions: HashMap::new(),
            config_summary: ConfigSummary {
                project_name: "SQT Test".to_string(),
                project_version: "1.0.0".to_string(),
                runner_url: "http://localhost:8080".to_string(),
                token_env: None,
                max_concurrent_jobs: 8,
                max_concurrent_jobs_configured: 8,
                runner_max_concurrent_jobs: None,
            },
            api_profile: None,
        }
    }

    fn passing_spec_result(uid: &str, binary: &str) -> SpecResult {
        let spec = make_spec(uid, binary);
        let outcome = ConstraintOutcome {
            passed: true,
            actual: 0.0,
            expected: 0.0,
            message: "0 == 0: PASS".to_string(),
            evidence: HashMap::new(),
        };
        SpecResult::new(spec, vec![outcome])
    }

    fn failing_spec_result(uid: &str, binary: &str) -> SpecResult {
        let spec = make_spec(uid, binary);
        let outcome = ConstraintOutcome {
            passed: false,
            actual: 1.0,
            expected: 0.0,
            message: "1 == 0: FAIL".to_string(),
            evidence: HashMap::new(),
        };
        SpecResult::new(spec, vec![outcome])
    }

    fn make_run_result(results: Vec<SpecResult>) -> RunResult {
        RunResult {
            results,
            timestamp: "2026-01-01T00:00:00Z".to_string(),
            config_version: "1.0.0".to_string(),
            interrupted: false,
            requirement_set: None,
            discovery: None,
            workloads: Vec::new(),
            api_profile: None,
        }
    }

    /// Verifies: SRS-FUNC-004, SRS-FUNC-009
    #[test]
    fn unreconcilable_constraint_appears_as_failing_outcome() {
        let mut spec = make_spec("REQ-UNIT", "build/app");
        spec.unreconcilable.push(crate::specs::UnreconcilableConstraint {
            metric: "memory.peak_rss_kb".to_string(),
            operator: "<=".to_string(),
            reason: "unit 'ms' in '5ms' does not reduce to KB".to_string(),
        });
        let outcomes = vec![
            ConstraintOutcome {
                passed: true,
                actual: 0.0,
                expected: 0.0,
                message: "0 == 0: PASS".to_string(),
                evidence: HashMap::new(),
            },
            ConstraintOutcome {
                passed: false,
                actual: f64::NAN,
                expected: f64::NAN,
                message: "memory.peak_rss_kb: unit 'ms' in '5ms' does not reduce to KB: FAIL"
                    .to_string(),
                evidence: HashMap::new(),
            },
        ];
        let result = make_run_result(vec![SpecResult::new(spec, outcomes)]);
        let report = Report::from_run_result(&result, make_provenance());

        let spec = &report.results[0];
        assert_eq!(spec.outcome_kind, OutcomeKind::Fail);
        assert_eq!(spec.outcomes.len(), 2);
        assert_eq!(spec.outcomes[0].metric, "return_code");
        assert_eq!(spec.outcomes[1].metric, "memory.peak_rss_kb");
        assert_eq!(spec.outcomes[1].operator, "<=");
        assert_eq!(spec.outcomes[1].outcome_kind, OutcomeKind::Fail);
        assert!(spec.outcomes[1].message.contains("does not reduce"));
    }

    /// Verifies: SRS-REL-003
    #[test]
    fn a_not_supported_outcome_keeps_the_runners_code_message_and_details() {
        // #117: the Runner's refusal of a tooling job must survive into the
        // persisted report and the terminal summary, exactly as it does for
        // an INFRA_ERROR.
        let spec = make_spec("REQ-REL", "/bin/app");
        let mut evidence = HashMap::new();
        evidence.insert("outcome".to_string(), "NOT_SUPPORTED".to_string());
        evidence.insert("error_code".to_string(), "VALIDATION_ERROR".to_string());
        evidence.insert(
            "error_message".to_string(),
            "instrumentation 'asan' is not available".to_string(),
        );
        evidence.insert("error_details".to_string(), r#"{"instrumentation":"asan"}"#.to_string());
        let outcome = ConstraintOutcome {
            passed: false,
            actual: f64::NAN,
            expected: f64::NAN,
            message: "memory.asan_errors: not supported by this Runner: the Runner refused \
                      the ASan job: instrumentation 'asan' is not available"
                .to_string(),
            evidence,
        };
        let result = make_run_result(vec![SpecResult::new(spec, vec![outcome])]);
        let report = Report::from_run_result(&result, make_provenance());

        assert_eq!(report.results[0].outcome_kind, OutcomeKind::NotSupported);
        // The persisted report keeps the Runner's error.
        let json = serde_json::to_string(&report).expect("serialize");
        let parsed: serde_json::Value = serde_json::from_str(&json).expect("parse");
        assert_eq!(
            parsed["results"][0]["outcomes"][0]["evidence"]["error_code"],
            "VALIDATION_ERROR"
        );
        // The terminal summary surfaces it, since #117.
        let text = render_terminal(&report, Path::new("/out"));
        assert!(!text.contains("[INFRA]"), "still NOT SUPPORTED, not INFRA: {text}");
        assert!(
            text.contains(
                "error_code=VALIDATION_ERROR \
                           error_message=instrumentation 'asan' is not available"
            ),
            "{text}"
        );
        assert!(text.contains(r#"error_details={"instrumentation":"asan"}"#), "{text}");
    }

    /// Verifies: SRS-OPS-001
    #[test]
    fn gate_failure_when_a_spec_failed() {
        let s = Summary { total: 2, passed: 1, failed: 1, infra_errors: 0, ..Summary::default() };
        assert!(s.is_gate_failure(false));
    }

    /// Verifies: SRS-OPS-001, SRS-OPS-006
    #[test]
    fn gate_failure_when_all_infra_errors_even_with_zero_failed() {
        // The regression this guards (F-C4): a run where every spec is an
        // INFRA_ERROR has failed == 0, but it must still fail the CI gate.
        let s = Summary { total: 3, passed: 0, failed: 0, infra_errors: 3, ..Summary::default() };
        assert!(s.is_gate_failure(false));
    }

    /// Verifies: SRS-OPS-001, SRS-OPS-006
    #[test]
    fn gate_failure_when_all_not_supported_even_with_zero_failed() {
        // #121: a run where every spec is NOT_SUPPORTED has failed == 0, but
        // nothing was verified, so it must still fail the CI gate — the same
        // trap the all-INFRA_ERROR case guards against.
        let s = Summary { total: 2, passed: 0, failed: 0, not_supported: 2, ..Summary::default() };
        assert!(s.is_gate_failure(false));
    }

    /// Verifies: SRS-OPS-001, SRS-OPS-008
    #[test]
    fn a_cancelled_spec_fails_the_gate_without_a_signal_but_exits_2_with_one() {
        // #154: a Runner-side cancellation without a signal leaves the
        // requirement unverified; it must exit 1, not 0, while an interrupted
        // run still exits 2.
        let s = Summary { total: 1, passed: 0, cancelled: 1, ..Summary::default() };
        assert!(s.is_gate_failure(false), "un-signalled cancellation fails the gate");
        assert!(!s.is_gate_failure(true), "an interrupted run exits 2, not 1");
        assert_eq!(exit_code(false, &s), 1);
        assert_eq!(exit_code(true, &s), 2);
        let passing = Summary { total: 1, passed: 1, ..Summary::default() };
        assert_eq!(exit_code(false, &passing), 0);
    }

    /// Verifies: SRS-OPS-001
    #[test]
    fn no_gate_failure_when_all_pass() {
        let s = Summary { total: 2, passed: 2, failed: 0, infra_errors: 0, ..Summary::default() };
        assert!(!s.is_gate_failure(false));
    }

    /// Verifies: SRS-OPS-001
    #[test]
    fn no_gate_failure_for_empty_run() {
        let s = Summary { total: 0, passed: 0, failed: 0, infra_errors: 0, ..Summary::default() };
        assert!(!s.is_gate_failure(false));
    }

    /// Verifies: SRS-FUNC-009
    #[test]
    fn report_from_run_result_computes_summary() {
        let run_result = make_run_result(vec![
            passing_spec_result("REQ-001", "/bin/app"),
            failing_spec_result("REQ-002", "/bin/app"),
        ]);
        let report = Report::from_run_result(&run_result, make_provenance());
        assert_eq!(report.summary.total, 2);
        assert_eq!(report.summary.passed, 1);
        assert_eq!(report.summary.failed, 1);
        assert_eq!(report.summary.infra_errors, 0);
    }

    /// Verifies: SRS-FUNC-009, SRS-FUNC-008
    #[test]
    fn report_outcome_carries_evidence() {
        let spec = make_spec("REQ-001", "/bin/app");
        let mut evidence = HashMap::new();
        evidence.insert("run_id".to_string(), "abc-123".to_string());
        let outcome = ConstraintOutcome {
            passed: true,
            actual: 0.0,
            expected: 0.0,
            message: "0 == 0: PASS".to_string(),
            evidence,
        };
        let sr = SpecResult::new(spec, vec![outcome]);
        let run_result = make_run_result(vec![sr]);
        let report = Report::from_run_result(&run_result, make_provenance());
        let ev = &report.results[0].outcomes[0].evidence;
        assert_eq!(ev.get("run_id").map(String::as_str), Some("abc-123"));
    }

    /// Verifies: SRS-FUNC-009
    #[test]
    fn report_serializes_to_json() {
        let run_result = make_run_result(vec![passing_spec_result("REQ-001", "/bin/app")]);
        let report = Report::from_run_result(&run_result, make_provenance());
        let json = serde_json::to_string(&report).expect("serialize");
        let parsed: serde_json::Value = serde_json::from_str(&json).expect("parse");
        assert_eq!(parsed["summary"]["total"], 1);
        assert_eq!(parsed["summary"]["passed"], 1);
        assert_eq!(parsed["config_version"], "1.0.0");
        assert_eq!(parsed["results"][0]["requirement_uid"], "REQ-001");
    }

    /// Verifies: SRS-FUNC-009, SRS-RES-001
    #[test]
    fn write_json_creates_parent_directory() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("nested/subdir/report.json");
        let run_result = make_run_result(vec![passing_spec_result("REQ-001", "/bin/app")]);
        let report = Report::from_run_result(&run_result, make_provenance());
        write_json(&report, &path).expect("write_json must create parent dirs");
        assert!(path.exists(), "report file must be created");
    }

    /// Verifies: SRS-FUNC-009
    #[test]
    fn report_empty_results() {
        let run_result = make_run_result(vec![]);
        let report = Report::from_run_result(&run_result, make_provenance());
        assert_eq!(report.summary.total, 0);
        assert_eq!(report.summary.passed, 0);
        assert_eq!(report.summary.failed, 0);
        assert_eq!(report.summary.infra_errors, 0);
        assert!(report.results.is_empty());
    }

    // -------------------------------------------------------------------------
    // New hardening tests (T-075)
    // -------------------------------------------------------------------------

    /// Verifies: SRS-DATA-001
    #[test]
    fn report_schema_version_is_present_in_json() {
        let run_result = make_run_result(vec![passing_spec_result("REQ-001", "/bin/app")]);
        let report = Report::from_run_result(&run_result, make_provenance());
        let json = serde_json::to_string(&report).expect("serialize");
        let parsed: serde_json::Value = serde_json::from_str(&json).expect("parse");
        assert_eq!(
            parsed["schema_version"], SCHEMA_VERSION,
            "schema_version must be present and correct"
        );
    }

    /// Verifies: SRS-DATA-001
    #[test]
    fn report_schema_version_is_first_json_field() {
        let run_result = make_run_result(vec![passing_spec_result("REQ-001", "/bin/app")]);
        let report = Report::from_run_result(&run_result, make_provenance());
        let json = serde_json::to_string(&report).expect("serialize");
        // The first key in the JSON object must be "schema_version".
        let first_key = json
            .trim_start_matches('{')
            .trim_start()
            .split(':')
            .next()
            .map(|s| s.trim().trim_matches('"'));
        assert_eq!(
            first_key,
            Some("schema_version"),
            "schema_version must be the first JSON field"
        );
    }

    /// Verifies: SRS-OPS-006
    #[test]
    fn infra_error_serializes_with_infra_error_outcome_kind() {
        use crate::specs::SpecResult;
        let spec = make_spec("REQ-INFRA", "/bin/app");
        let mut evidence = HashMap::new();
        evidence.insert("error_code".to_string(), "RUNNER_TIMEOUT".to_string());
        evidence.insert("error_message".to_string(), "job timed out".to_string());
        let sr = SpecResult::infra_error(spec, "job timed out".to_string(), evidence);
        let run_result = make_run_result(vec![sr]);
        let report = Report::from_run_result(&run_result, make_provenance());
        let json = serde_json::to_string(&report).expect("serialize");
        let parsed: serde_json::Value = serde_json::from_str(&json).expect("parse");
        assert_eq!(
            parsed["results"][0]["outcome_kind"], "INFRA_ERROR",
            "InfraError spec must serialize as INFRA_ERROR"
        );
        assert_eq!(
            parsed["results"][0]["outcomes"][0]["outcome_kind"], "INFRA_ERROR",
            "InfraError outcome must also have INFRA_ERROR kind"
        );
        assert_eq!(parsed["summary"]["infra_errors"], 1);
        assert_eq!(parsed["summary"]["failed"], 0);
    }

    /// Verifies: SRS-FUNC-009
    #[test]
    fn infra_error_and_cancelled_report_one_outcome_per_declared_constraint() {
        let mut spec = make_spec("REQ-INFRA", "/bin/app");
        spec.constraints =
            vec![Constraint::return_code(Op::Eq, 0), Constraint::execution_time(Op::Lte, 100.0)];
        let mut evidence = HashMap::new();
        evidence.insert("error_code".to_string(), "RUNNER_TIMEOUT".to_string());
        let infra =
            SpecResult::infra_error(spec.clone(), "job timed out".to_string(), evidence.clone());
        let cancelled = SpecResult::cancelled(spec, "CANCELLED: stopped".to_string(), evidence);
        for (sr, kind, outcome_name) in [
            (infra, OutcomeKind::InfraError, "INFRA_ERROR"),
            (cancelled, OutcomeKind::Cancelled, "CANCELLED"),
        ] {
            let report = Report::from_run_result(&make_run_result(vec![sr]), make_provenance());
            let outcomes = &report.results[0].outcomes;
            assert_eq!(outcomes.len(), 2, "one outcome per declared constraint");
            assert_eq!(outcomes[0].metric, "return_code");
            assert_eq!(outcomes[0].operator, "==");
            assert_eq!(outcomes[0].expected, 0.0);
            assert_eq!(outcomes[0].outcome_kind, kind);
            assert!(!outcomes[0].passed);
            assert!(
                outcomes[0].message.contains("timed out")
                    || outcomes[0].message.contains("stopped")
            );
            assert_eq!(outcomes[1].metric, "time.avg_ms");
            assert_eq!(outcomes[1].operator, "<=");
            assert_eq!(outcomes[1].expected, 100.0);
            assert_eq!(outcomes[1].unit, "ms");
            assert_eq!(outcomes[1].outcome_kind, kind);
            let json = serde_json::to_value(&report).unwrap();
            assert_eq!(json["results"][0]["outcomes"][1]["outcome_kind"], outcome_name);
            assert!(
                outcomes.iter().all(|o| o.metric != "infra" && o.metric != "cancelled"),
                "no single synthetic infra row"
            );
        }
    }

    /// Verifies: SRS-DATA-003
    #[test]
    fn target_carries_the_measurement_settings_and_no_binary_field() {
        let mut spec = make_spec("REQ-MEASURE", "/bin/app");
        spec.measurement = crate::specs::Measurement {
            repetitions: 5,
            warmup_repetitions: 2,
            mode: sqt_types::MeasurementMode::Throughput,
        };
        let sr = SpecResult::new(
            spec,
            vec![ConstraintOutcome {
                passed: true,
                actual: 0.0,
                expected: 0.0,
                message: "0 == 0: PASS".to_string(),
                evidence: HashMap::new(),
            }],
        );
        let report = Report::from_run_result(&make_run_result(vec![sr]), make_provenance());
        let json = serde_json::to_value(&report).unwrap();
        let target = &json["results"][0]["target"];
        assert!(target.get("binary").is_none(), "the always-empty binary field is gone: {target}");
        assert_eq!(target["repetitions"], 5);
        assert_eq!(target["warmup_repetitions"], 2);
        assert_eq!(target["mode"], "throughput");
    }

    /// Verifies: SRS-DATA-003
    #[test]
    fn config_summary_carries_the_project_identity() {
        let report = Report::from_run_result(
            &make_run_result(vec![passing_spec_result("REQ-001", "/bin/app")]),
            make_provenance(),
        );
        let json = serde_json::to_value(&report).unwrap();
        let cfg = &json["provenance"]["config_summary"];
        assert_eq!(cfg["project_name"], "SQT Test");
        assert_eq!(cfg["project_version"], "1.0.0");
    }

    /// Verifies: SRS-OPS-003, SRS-OPS-006, SRS-DATA-001
    #[test]
    fn cancelled_spec_is_counted_apart_from_infra_errors() {
        use crate::specs::SpecResult;
        let spec = make_spec("REQ-CANCELLED", "/bin/app");
        let mut evidence = HashMap::new();
        evidence.insert("error_code".to_string(), "CANCELLED".to_string());
        evidence.insert("error_message".to_string(), "cancelled while running".to_string());
        let sr =
            SpecResult::cancelled(spec, "CANCELLED: cancelled while running".to_string(), evidence);
        let mut run_result = make_run_result(vec![sr]);
        run_result.interrupted = true;
        let report = Report::from_run_result(&run_result, make_provenance());

        let s = &report.summary;
        assert_eq!((s.total, s.cancelled, s.infra_errors, s.failed), (1, 1, 0, 0));
        assert_eq!(s.requirements_cancelled, 1, "the requirement is counted cancelled");
        assert!(!s.is_gate_failure(true), "an interrupted run exits 2 (SRS-OPS-008), not 1");

        let json = serde_json::to_value(&report).expect("serialize");
        assert_eq!(json["schema_version"], SCHEMA_VERSION);
        assert_eq!(json["results"][0]["outcome_kind"], "CANCELLED");
        assert_eq!(json["results"][0]["outcomes"][0]["outcome_kind"], "CANCELLED");
        assert_eq!(json["summary"]["cancelled"], 1);
        assert_eq!(json["summary"]["infra_errors"], 0);
        assert_eq!(json["summary"]["requirements_cancelled"], 1);

        let text = render_terminal(&report, Path::new("/out"));
        let line = text.lines().find(|l| l.starts_with("REQ-CANCELLED")).unwrap();
        assert!(line.ends_with("CANCELLED"), "{line}");
        assert!(
            text.contains(
                "0/1 specs passed, 0 failed, 0 not supported, 1 cancelled, 0 infra errors"
            ),
            "{text}"
        );
        assert!(
            text.contains(
                "0/1 requirements passed, 0 failed, 0 not supported, 1 cancelled, 0 infra errors"
            ),
            "{text}"
        );
    }

    /// Verifies: SRS-REL-004
    #[test]
    fn result_consistent_propagates_from_the_job_response() {
        let spec = make_spec("REQ-001", "/bin/app");
        let mut evidence = HashMap::new();
        evidence.insert("job_id".to_string(), "job-123".to_string());
        let outcome = ConstraintOutcome {
            passed: true,
            actual: 0.0,
            expected: 0.0,
            message: "0 == 0: PASS".to_string(),
            evidence,
        };
        let mut sr = SpecResult::new(spec, vec![outcome]);
        sr.result_consistent = Some(true);
        let run_result = make_run_result(vec![sr]);
        let report = Report::from_run_result(&run_result, make_provenance());
        assert_eq!(
            report.results[0].target.result_consistent,
            Some(true),
            "result_consistent must come from the job response, not from outcome evidence"
        );
        let json = serde_json::to_string(&report).expect("serialize");
        let parsed: serde_json::Value = serde_json::from_str(&json).expect("parse");
        assert_eq!(
            parsed["results"][0]["target"]["result_consistent"], true,
            "result_consistent must appear in JSON"
        );
    }

    /// Verifies: SRS-REL-004
    #[test]
    fn result_consistent_is_shown_as_false_in_the_report_json() {
        let mut sr = passing_spec_result("REQ-001", "/bin/app");
        sr.result_consistent = Some(false);
        let report = Report::from_run_result(&make_run_result(vec![sr]), make_provenance());
        assert_eq!(report.results[0].target.result_consistent, Some(false));
        let json = serde_json::to_string(&report).expect("serialize");
        let parsed: serde_json::Value = serde_json::from_str(&json).expect("parse");
        assert_eq!(parsed["results"][0]["target"]["result_consistent"], false);
        let text = render_terminal(&report, Path::new("/out"));
        assert!(text.contains("result_consistent: false"), "{text}");
    }

    /// Verifies: SRS-FUNC-008
    #[test]
    fn write_qdp_bundles_artefacts() {
        let dir = tempfile::tempdir().unwrap();
        let run = dir.path();
        std::fs::write(run.join("report.json"), b"{}").unwrap();
        std::fs::write(run.join("traceability.txt"), b"ok").unwrap();
        std::fs::create_dir_all(run.join("evidence/runner")).unwrap();
        std::fs::write(run.join("evidence/runner/0001-get_version.json"), b"{}").unwrap();
        // A stale archive from an earlier attempt must not end up inside itself.
        std::fs::write(run.join("qdp.zip"), b"stale").unwrap();

        let qdp = write_qdp(run).expect("write_qdp must succeed");

        let mut archive = zip::ZipArchive::new(std::fs::File::open(&qdp).unwrap()).unwrap();
        let names: Vec<String> = (0..archive.len())
            .map(|i| archive.by_index(i).unwrap().name().unwrap().into_owned())
            .collect();
        assert_eq!(
            names,
            ["evidence/runner/0001-get_version.json", "report.json", "traceability.txt"],
            "archive must hold the run directory, minus itself"
        );
    }

    /// Verifies: SRS-FUNC-008
    #[test]
    fn write_qdp_fails_on_an_entry_it_cannot_read() {
        let dir = tempfile::tempdir().unwrap();
        let run = dir.path();
        let entry = run.join("evidence/runner/0001-get_version.json");
        std::fs::create_dir_all(entry.parent().unwrap()).unwrap();
        std::fs::write(&entry, b"{}").unwrap();
        let qdp_path = run.join("qdp.zip");
        let files = collect_qdp_files(run, &qdp_path).unwrap();
        assert_eq!(files.as_slice(), std::slice::from_ref(&entry));

        // Replace the file with a directory: opening succeeds, reading fails.
        std::fs::remove_file(&entry).unwrap();
        std::fs::create_dir(&entry).unwrap();
        let err = write_qdp_archive(run, &qdp_path, &files)
            .expect_err("an unreadable entry must fail the archive");

        let message = format!("{err:#}");
        assert!(message.contains("0001-get_version.json"), "{message}");
        assert!(!qdp_path.exists(), "a failed archive must leave no partial qdp.zip");
    }

    /// Verifies: SRS-FUNC-018, SRS-FUNC-009
    #[test]
    fn a_report_without_a_requirement_baseline_carries_the_note() {
        let mut result = make_run_result(vec![passing_spec_result("REQ-001", "build/app")]);
        result.discovery = Some(crate::baseline::DiscoveryRecord {
            status: "empty",
            response_evidence_id: None,
            documents: vec![],
            attachments: vec![],
            testable: 0,
            compliant_by_declaration: 0,
            unclassified: 0,
            duplicate_uids: vec![],
        });
        let report = Report::from_run_result(&result, make_provenance());
        assert_eq!(report.note.as_deref(), Some(crate::traceability::NO_BASELINE_NOTE));
        let json = serde_json::to_value(&report).unwrap();
        assert_eq!(json["note"], crate::traceability::NO_BASELINE_NOTE);
        assert!(
            report_lines(&report)
                .iter()
                .any(|line| line.text.contains(crate::traceability::NO_BASELINE_NOTE)),
            "the PDF lines carry the report's note"
        );
        let dir = tempfile::tempdir().unwrap();
        assert!(
            render_terminal(&report, dir.path()).contains(crate::traceability::NO_BASELINE_NOTE)
        );
    }

    /// Verifies: SRS-FUNC-009
    #[test]
    fn write_pdf_produces_a_valid_pdf_file() {
        let result = make_run_result(vec![
            passing_spec_result("REQ-001", "build/app"),
            failing_spec_result("REQ-002", "build/app"),
        ]);
        let report = Report::from_run_result(&result, make_provenance());

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("report.pdf");
        write_pdf(&report, &path).expect("write_pdf must succeed");

        assert!(path.exists(), "report.pdf must be created");
        let bytes = std::fs::read(&path).unwrap();
        assert!(bytes.len() > 200, "PDF should be non-trivial; got {} bytes", bytes.len());
        assert!(bytes.starts_with(b"%PDF-"), "file must start with the PDF magic header");
    }

    /// Verifies: SRS-FUNC-009
    #[test]
    fn pdf_wraps_long_lines_instead_of_clipping_them() {
        let max = max_chars_for(10.0);
        let long_token = "x".repeat(max * 2 + 5);
        let text = format!("start {} {long_token} end", "word ".repeat(80));
        let lines = wrap_text(&text, max);

        assert!(lines.len() > 2, "a long line must wrap over several lines");
        for line in &lines {
            assert!(
                line.chars().count() <= max,
                "wrapped line of {} chars overflows the {max}-char width: {line}",
                line.chars().count()
            );
        }
        let stripped = |s: &str| s.chars().filter(|c| !c.is_whitespace()).collect::<String>();
        assert_eq!(
            stripped(&text),
            stripped(&lines.join("")),
            "wrapping must not clip any character"
        );

        // The PDF writer accepts a report whose message needs wrapping.
        let mut sr = passing_spec_result("REQ-LONG", "build/app");
        sr.outcomes[0].message = text;
        let report = Report::from_run_result(&make_run_result(vec![sr]), make_provenance());
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("report.pdf");
        write_pdf(&report, &path).expect("write_pdf must wrap instead of failing");
        assert!(std::fs::read(&path).unwrap().starts_with(b"%PDF-"));
    }

    /// Verifies: SRS-OPS-001, SRS-FUNC-008
    #[test]
    fn output_errors_fail_the_gate_and_are_shown_in_the_terminal() {
        let result = make_run_result(vec![passing_spec_result("REQ-001", "build/app")]);
        let mut report = Report::from_run_result(&result, make_provenance());
        assert!(!report.summary.is_gate_failure(false));
        assert_eq!(exit_code(false, &report.summary), 0);
        let json = serde_json::to_value(&report).unwrap();
        assert!(
            json["summary"].get("output_errors").is_none(),
            "an empty output_errors list is omitted from the JSON"
        );

        report.summary.output_errors = vec!["cannot write report.pdf: disk full".into()];
        assert!(report.summary.is_gate_failure(false), "a write failure fails the gate");
        assert_eq!(exit_code(false, &report.summary), 1);
        assert_eq!(exit_code(true, &report.summary), 2, "an interrupted run still exits 2");
        let json = serde_json::to_value(&report).unwrap();
        assert_eq!(json["summary"]["output_errors"][0], "cannot write report.pdf: disk full");
        let text = render_terminal(&report, Path::new("/run"));
        assert!(text.contains("OUTPUT FAILURE"), "{text}");
        assert!(text.contains("cannot write report.pdf"), "{text}");
    }

    /// Verifies: SRS-DATA-001
    #[test]
    fn outcome_evidence_carries_the_schema_version_first() {
        let sr = spec_report(&passing_spec_result("REQ-001", "build/app"), None);
        let evidence = OutcomeEvidence { schema_version: SCHEMA_VERSION, report: &sr };
        let json = serde_json::to_string(&evidence).expect("serialize");
        let parsed: serde_json::Value = serde_json::from_str(&json).expect("parse");
        assert_eq!(parsed["schema_version"], SCHEMA_VERSION);
        assert_eq!(parsed["requirement_uid"], "REQ-001");
        assert!(
            json.starts_with("{\"schema_version\""),
            "schema_version must be the first field: {json}"
        );
    }

    /// Verifies: SRS-REL-004
    #[test]
    fn result_consistent_null_when_the_runner_reported_none() {
        let run_result = make_run_result(vec![passing_spec_result("REQ-001", "/bin/app")]);
        let report = Report::from_run_result(&run_result, make_provenance());
        assert_eq!(
            report.results[0].target.result_consistent, None,
            "result_consistent must be None when the job response carried no output block"
        );
        let json = serde_json::to_string(&report).expect("serialize");
        let parsed: serde_json::Value = serde_json::from_str(&json).expect("parse");
        // With skip_serializing_if = "Option::is_none", the field is absent when None.
        assert!(
            parsed["results"][0]["target"]["result_consistent"].is_null()
                || parsed["results"][0]["target"].get("result_consistent").is_none(),
            "result_consistent must be null or absent when None"
        );
    }

    /// Verifies: SRS-REL-004
    #[test]
    fn result_consistent_is_combined_over_the_jobs_of_a_requirement() {
        // All true → true (two workload fan-out jobs of one requirement).
        let mut first = passing_spec_result("REQ-COMB", "/bin/app");
        first.result_consistent = Some(true);
        first.spec.fan_out = true;
        let mut second = passing_spec_result("REQ-COMB", "/bin/app");
        second.result_consistent = Some(true);
        second.spec.fan_out = true;
        let report = Report::from_run_result(
            &make_run_result(vec![first.clone(), second.clone()]),
            make_provenance(),
        );
        assert_eq!(report.results[0].target.result_consistent, Some(true));
        assert_eq!(report.results[1].target.result_consistent, Some(true));

        // Any false → false for every spec of the requirement.
        second.result_consistent = Some(false);
        let report =
            Report::from_run_result(&make_run_result(vec![first, second]), make_provenance());
        assert_eq!(report.results[0].target.result_consistent, Some(false));
        assert_eq!(report.results[1].target.result_consistent, Some(false));

        // A job that reported nothing → null, neither true nor false.
        let mut silent = passing_spec_result("REQ-COMB", "/bin/app");
        silent.result_consistent = Some(true);
        let quiet = passing_spec_result("REQ-COMB", "/bin/app");
        let report =
            Report::from_run_result(&make_run_result(vec![silent, quiet]), make_provenance());
        assert_eq!(report.results[0].target.result_consistent, None);

        // Another requirement's jobs do not bleed into this one.
        let mut other = passing_spec_result("REQ-OTHER", "/bin/app");
        other.result_consistent = Some(false);
        let mut mine = passing_spec_result("REQ-COMB", "/bin/app");
        mine.result_consistent = Some(true);
        let report =
            Report::from_run_result(&make_run_result(vec![other, mine]), make_provenance());
        assert_eq!(report.results[0].target.result_consistent, Some(false));
        assert_eq!(report.results[1].target.result_consistent, Some(true));
    }

    /// Verifies: SRS-REL-004
    #[test]
    fn a_tooling_outcome_does_not_hide_result_consistent() {
        // The first outcome of the spec is a tooling metric: it carries no
        // `result_consistent` evidence, and must not blank the report's field.
        let spec = TestSpec {
            requirement_uid: "REQ-TOOL".to_string(),
            target: make_target("/bin/app"),
            constraints: vec![Constraint::memory_leaks(Op::Lte, 0.0)],
            ..Default::default()
        };
        let mut evidence = HashMap::new();
        evidence.insert("job_id".to_string(), "valgrind".to_string());
        let tooling = ConstraintOutcome {
            passed: true,
            actual: 0.0,
            expected: 0.0,
            message: "0 bytes <= 0 bytes: PASS".to_string(),
            evidence,
        };
        let mut sr = SpecResult::new(spec, vec![tooling]);
        assert!(!sr.outcomes[0].evidence.contains_key("result_consistent"));
        sr.result_consistent = Some(false);
        let report = Report::from_run_result(&make_run_result(vec![sr]), make_provenance());
        assert_eq!(report.results[0].target.result_consistent, Some(false));
    }

    /// Verifies: SRS-OPS-008
    #[test]
    fn interrupted_flag_propagates_to_report() {
        let mut run_result = make_run_result(vec![passing_spec_result("REQ-001", "/bin/app")]);
        run_result.interrupted = true;
        let report = Report::from_run_result(&run_result, make_provenance());
        assert!(report.interrupted, "interrupted flag must propagate to Report");
        let json = serde_json::to_string(&report).expect("serialize");
        let parsed: serde_json::Value = serde_json::from_str(&json).expect("parse");
        assert_eq!(parsed["interrupted"], true);
    }

    /// Verifies: SRS-DATA-003
    #[test]
    fn provenance_fields_appear_in_json() {
        let run_result = make_run_result(vec![passing_spec_result("REQ-001", "/bin/app")]);
        let mut provenance = make_provenance();
        provenance.sqt_version = "0.5.0".to_string();
        provenance.runner_version = "1.2.3".to_string();
        provenance.runner_target_id = "test-target".to_string();
        let report = Report::from_run_result(&run_result, provenance);
        let json = serde_json::to_string(&report).expect("serialize");
        let parsed: serde_json::Value = serde_json::from_str(&json).expect("parse");
        assert_eq!(parsed["provenance"]["sqt_version"], "0.5.0");
        assert_eq!(parsed["provenance"]["runner_version"], "1.2.3");
        assert_eq!(parsed["provenance"]["runner_target_id"], "test-target");
    }

    /// Verifies: SRS-PERF-002, SRS-DATA-003
    #[test]
    fn config_summary_records_effective_configured_and_declared_concurrency() {
        let run_result = make_run_result(vec![passing_spec_result("REQ-001", "/bin/app")]);
        let mut provenance = make_provenance();
        provenance.config_summary.max_concurrent_jobs = 1;
        provenance.config_summary.max_concurrent_jobs_configured = 8;
        provenance.config_summary.runner_max_concurrent_jobs = Some(1);
        let report = Report::from_run_result(&run_result, provenance);
        let json = serde_json::to_value(&report).expect("serialize");
        let cfg = &json["provenance"]["config_summary"];
        assert_eq!(cfg["max_concurrent_jobs"], 1, "the bound the run used");
        assert_eq!(cfg["max_concurrent_jobs_configured"], 8, "the configured bound");
        assert_eq!(cfg["runner_max_concurrent_jobs"], 1, "the Runner-declared bound");
    }

    /// Verifies: SRS-FUNC-009
    #[test]
    fn outcome_kind_pass_fail_serialize_correctly() {
        let run_result = make_run_result(vec![
            passing_spec_result("REQ-001", "/bin/app"),
            failing_spec_result("REQ-002", "/bin/app"),
        ]);
        let report = Report::from_run_result(&run_result, make_provenance());
        let json = serde_json::to_string(&report).expect("serialize");
        let parsed: serde_json::Value = serde_json::from_str(&json).expect("parse");
        assert_eq!(parsed["results"][0]["outcome_kind"], "PASS");
        assert_eq!(parsed["results"][1]["outcome_kind"], "FAIL");
        assert_eq!(parsed["results"][0]["outcomes"][0]["outcome_kind"], "PASS");
        assert_eq!(parsed["results"][1]["outcomes"][0]["outcome_kind"], "FAIL");
    }

    /// Verifies: SRS-OPS-003
    #[test]
    fn an_infra_error_without_outcomes_is_not_shown_as_blocked() {
        let infra = SpecResult {
            spec: make_spec("REQ-EMPTY", "build/e"),
            outcomes: vec![],
            outcome: crate::specs::OutcomeKind::InfraError,
            passed: false,
            evidence: Vec::new(),
            result_consistent: None,
            implicit_return_code_gate: false,
            tool_errors: Vec::new(),
        };
        let report = Report::from_run_result(&make_run_result(vec![infra]), make_provenance());
        let text = render_terminal(&report, Path::new("/out"));
        let line = text.lines().find(|l| l.starts_with("REQ-EMPTY")).unwrap();
        assert!(line.ends_with("[INFRA]"), "{line}");
    }

    /// Verifies: SRS-OPS-003
    #[test]
    fn terminal_summary_lists_states_counts_and_evidence_location() {
        let infra = SpecResult::infra_error(
            make_spec("REQ-C", "build/c"),
            "RUNNER_JOB_FAILED: boom".to_string(),
            HashMap::new(),
        );
        let result = make_run_result(vec![
            passing_spec_result("REQ-A", "build/a"),
            failing_spec_result("REQ-B", "build/b"),
            infra,
        ]);
        let mut report = Report::from_run_result(&result, make_provenance());
        report.run_id = Some("20260101T000000.000Z".to_string());

        let text = render_terminal(&report, Path::new("/out/runs/20260101T000000.000Z"));

        for (uid, state) in [("REQ-A", "PASS"), ("REQ-B", "FAIL"), ("REQ-C", "[INFRA]")] {
            let line = text.lines().find(|l| l.starts_with(uid)).unwrap();
            assert!(line.ends_with(state), "{uid}: {line}");
        }
        assert!(
            text.contains(
                "1/3 specs passed, 1 failed, 0 not supported, 0 cancelled, 1 infra errors"
            ),
            "{text}"
        );
        assert!(
            text.contains(
                "1/3 constraints passed, 1 failed, 0 not supported, 0 cancelled, 1 infra errors"
            ),
            "{text}"
        );
        assert!(
            text.contains(
                "Run 20260101T000000.000Z — report and evidence in /out/runs/20260101T000000.000Z"
            ),
            "{text}"
        );
    }

    /// A fanned-out requirement: six specifications sharing one UID, one per
    /// workload type, with `failing` of them failing.
    fn fanned_out(uid: &str, failing: usize) -> Vec<SpecResult> {
        crate::specs::loader::ML_SPACE_PROFILE
            .iter()
            .enumerate()
            .map(|(i, workload)| {
                let mut r = if i < failing {
                    failing_spec_result(uid, "build/app")
                } else {
                    passing_spec_result(uid, "build/app")
                };
                r.spec.workload_type = workload.clone();
                r.spec.fan_out = true;
                r
            })
            .collect()
    }

    /// Verifies: SRS-FUNC-019, SRS-OPS-003, SRS-DATA-001
    #[test]
    fn summary_counts_requirements_as_well_as_specifications() {
        let result = make_run_result(fanned_out("REQ-FAN", 1));
        let report = Report::from_run_result(&result, make_provenance());
        let s = &report.summary;
        assert_eq!((s.total, s.passed, s.failed), (6, 5, 1), "per specification");
        assert_eq!(
            (s.requirements_total, s.requirements_passed, s.requirements_failed),
            (1, 0, 1),
            "the requirement fails when one workload type failed"
        );
        assert_eq!(s.requirements_infra_errors, 0);

        let text = render_terminal(&report, Path::new("/out"));
        assert!(text.contains("5/6 specs passed, 1 failed"), "{text}");
        assert!(
            text.contains(
                "0/1 requirements passed, 1 failed, 0 not supported, 0 cancelled, 0 infra errors"
            ),
            "{text}"
        );

        let json = serde_json::to_value(&report).unwrap();
        assert_eq!(json["schema_version"], SCHEMA_VERSION);
        assert_eq!(json["summary"]["requirements_total"], 1);
        assert_eq!(json["summary"]["requirements_failed"], 1);
    }

    /// Verifies: SRS-OPS-003, SRS-DATA-001
    #[test]
    fn requirements_with_one_specification_count_once_each() {
        let mut results = fanned_out("REQ-FAN", 0);
        results.push(passing_spec_result("REQ-A", "build/a"));
        results.push(SpecResult::infra_error(
            make_spec("REQ-B", "build/b"),
            "boom".to_string(),
            HashMap::new(),
        ));
        let report = Report::from_run_result(&make_run_result(results), make_provenance());
        let s = &report.summary;
        assert_eq!(s.total, 8);
        assert_eq!(
            (
                s.requirements_total,
                s.requirements_passed,
                s.requirements_failed,
                s.requirements_infra_errors
            ),
            (3, 2, 0, 1)
        );
    }

    /// Verifies: SRS-FUNC-019
    #[test]
    fn workload_names_are_the_wire_names() {
        for workload in crate::specs::loader::ML_SPACE_PROFILE {
            let wire = serde_json::to_value(&workload).unwrap();
            assert_eq!(wire.as_str(), Some(workload_name(&workload)));
        }
    }

    /// Verifies: SRS-FUNC-021, SRS-DATA-003
    #[test]
    fn declared_api_profile_is_in_provenance_terminal_and_pdf_lines() {
        let mut provenance = make_provenance();
        provenance.api_profile = Some(ApiProfileSummary {
            name: "Example ML Inference API".to_string(),
            version: "1.0.0".to_string(),
            id: "sha256:0123456789abcdef".to_string(),
            element_count: 4,
        });
        let report = Report::from_run_result(
            &make_run_result(vec![passing_spec_result("REQ-001", "/bin/app")]),
            provenance,
        );
        let json = serde_json::to_value(&report).unwrap();
        let profile = &json["provenance"]["api_profile"];
        assert_eq!(profile["name"], "Example ML Inference API");
        assert_eq!(profile["version"], "1.0.0");
        assert_eq!(profile["id"], "sha256:0123456789abcdef");
        assert_eq!(profile["element_count"], 4);

        let expected = "API profile: Example ML Inference API 1.0.0 \
                        (sha256:0123456789abcdef, 4 element(s))";
        let terminal = render_terminal(&report, Path::new("/out"));
        assert!(terminal.contains(expected), "{terminal}");
        let pdf_lines: String =
            report_lines(&report).into_iter().map(|l| l.text).collect::<Vec<_>>().join("\n");
        assert!(pdf_lines.contains(expected), "{pdf_lines}");

        // Without a declared profile the field is omitted from the JSON.
        let without = Report::from_run_result(
            &make_run_result(vec![passing_spec_result("REQ-001", "/bin/app")]),
            make_provenance(),
        );
        assert!(serde_json::to_value(&without).unwrap()["provenance"].get("api_profile").is_none());
    }
    /// The API-coverage section is rendered in the terminal summary and the
    /// PDF lines, and omitted without a profile.
    /// Verifies: SRS-FUNC-023
    #[test]
    fn api_coverage_is_rendered_in_terminal_and_pdf_lines() {
        let profile = crate::api_profile::parse_api_profile(
            "name: P\nversion: '1'\nelements:\n  - id: load_model\n  - id: free_model\n",
        )
        .unwrap();
        let mut sr = passing_spec_result("REQ-COV", "/bin/app");
        sr.spec.exercises = vec!["load_model".to_string()];
        let mut run_result = make_run_result(vec![sr]);
        run_result.api_profile = Some(profile);
        let report = Report::from_run_result(&run_result, make_provenance());
        let json = serde_json::to_value(&report).unwrap();
        assert_eq!(json["api_coverage"]["elements_total"], 2);
        assert_eq!(json["api_coverage"]["exercised"], 1);

        let terminal = render_terminal(&report, Path::new("/out"));
        assert!(
            terminal.contains("API coverage: 1/2 elements exercised, 1 not exercised"),
            "{terminal}"
        );
        assert!(terminal.contains("EXERCISED PASS by spec REQ-COV (PASS)"), "{terminal}");
        assert!(terminal.contains("not declared by any specification or workload"), "{terminal}");
        let pdf_lines: String =
            report_lines(&report).into_iter().map(|l| l.text).collect::<Vec<_>>().join("\n");
        assert!(pdf_lines.contains("API Coverage"), "{pdf_lines}");
        assert!(pdf_lines.contains("1/2 elements exercised, 1 not exercised"), "{pdf_lines}");
        assert!(
            pdf_lines.contains("load_model  EXERCISED PASS by spec REQ-COV (PASS)"),
            "{pdf_lines}"
        );
        assert!(pdf_lines.contains("not declared by any specification or workload"), "{pdf_lines}");
    }

    /// Per-spec tool errors are serialized in report.json and appear in the
    /// PDF lines (#160).
    /// Verifies: SRS-REL-002, SRS-REL-003
    #[test]
    fn tool_errors_appear_per_spec_in_json_and_pdf_lines() {
        let mut sr = passing_spec_result("REQ-TOOL", "/bin/app");
        sr.tool_errors = vec![sqt_types::ToolError {
            tool: "valgrind".to_string(),
            reason: "valgrind: failed to read XML output".to_string(),
        }];
        let report = Report::from_run_result(&make_run_result(vec![sr]), make_provenance());
        let json = serde_json::to_value(&report).expect("serialize");
        assert_eq!(json["results"][0]["tool_errors"][0]["tool"], "valgrind");
        assert_eq!(
            json["results"][0]["tool_errors"][0]["reason"],
            "valgrind: failed to read XML output"
        );
        let lines: String =
            report_lines(&report).into_iter().map(|l| l.text).collect::<Vec<_>>().join("\n");
        assert!(
            lines.contains("tool error: valgrind: valgrind: failed to read XML output"),
            "{lines}"
        );
    }
}
