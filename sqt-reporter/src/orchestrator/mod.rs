// SPDX-FileCopyrightText: 2026 Ateleris GmbH
// SPDX-License-Identifier: ESA-PL-permissive-2.4

//! A qualification session: checks the Runner's contract version
//! (SRS-IF-008), discovers its declared requirements (SRS-FUNC-018), groups
//! the specifications into jobs, submits and polls them concurrently within
//! the configured limit (SRS-PERF-001, SRS-PERF-002), and evaluates each
//! specification's constraints against the returned metrics (SRS-FUNC-007).

use std::{collections::HashMap, sync::Arc, time::Instant};

use anyhow::Result;
use sqt_types::{Instrumentation, JobInput, JobRequest, JobStatus, VersionResponse, WorkloadType};
use tokio::sync::Semaphore;
use tokio_util::sync::CancellationToken;

use crate::{
    accuracy::{AccuracyMetrics, MetricComputation, compute as accuracy_compute},
    api::{ApiClient, client::strip_url_credentials},
    baseline,
    config::SqtConfig,
    constraint::{Constraint, ConstraintOutcome, Op, evaluator::evaluate},
    evidence::{EvidenceMeta, EvidenceStore},
    progress::{self, JobTracker, Step},
    report::{ConfigSummary, RunProvenance},
    signals::CANCEL_WAIT,
    specs::{Measurement, OutcomeKind, RunResult, SpecResult, TestSpec},
    workloads::{Workload, WorkloadResult},
};

/// The API contract version (major, minor) the Reporter was compiled against.
/// The gate accepts exactly this version: the Orchestrator validates every
/// Runner response strictly (`deny_unknown_fields`, closed enums, SRS-IF-007),
/// so a newer minor that adds a field or an enum value would fail every job,
/// and an older minor lacks the cancel operation the Orchestrator relies on.
const SUPPORTED_API: (u32, u32) = (3, 0);

type GroupKey = (WorkloadType, Option<JobInput>, Measurement);

/// Build the grouping key for a spec: (`workload_type`, inline `input`,
/// measurement settings). Specs share a job only when all three match.
fn group_key(spec: &TestSpec) -> GroupKey {
    (
        spec.workload_type.clone(),
        spec.target.input.as_ref().map(|input| input.wire.clone()),
        spec.measurement.clone(),
    )
}

/// Group `specs` into jobs, in the order each group's first specification
/// appears in the list (#157). The map is only used for lookup, never
/// iterated, so the job submission order, evidence numbering and report rows
/// are deterministic for the same inputs.
#[cfg(test)]
fn grouped_specs(specs: &[TestSpec]) -> Vec<(GroupKey, Vec<&TestSpec>)> {
    let mut index: HashMap<GroupKey, usize> = HashMap::new();
    let mut groups: Vec<(GroupKey, Vec<&TestSpec>)> = Vec::new();
    for spec in specs {
        let key = group_key(spec);
        if let Some(&at) = index.get(&key) {
            groups[at].1.push(spec);
        } else {
            index.insert(key.clone(), groups.len());
            groups.push((key, vec![spec]));
        }
    }
    groups
}

/// Build a `JobRequest` for a group of specs that share the same
/// (`workload_type`, `input`, measurement). It carries every parameter the
/// contract defines for running the job (SRS-IF-002). The input travels
/// inline (contract 3.0).
#[cfg(test)]
fn build_job_request(
    workload_type: &WorkloadType,
    input: Option<&JobInput>,
    measurement: &Measurement,
    specs: &[&TestSpec],
) -> JobRequest {
    let max_timeout = specs.iter().map(|s| s.target.timeout.as_secs()).max().unwrap_or(30);
    build_job_request_with_timeout(workload_type, input, measurement, max_timeout)
}

/// Build a job request with the timeout already computed over every
/// participant of the job (specifications and workloads).
fn build_job_request_with_timeout(
    workload_type: &WorkloadType,
    input: Option<&JobInput>,
    measurement: &Measurement,
    max_timeout: u64,
) -> JobRequest {
    JobRequest {
        use_case: workload_type.clone(),
        input: input.cloned(),
        repetitions: measurement.repetitions,
        instrumentation: Instrumentation::default(),
        mode: measurement.mode.clone(),
        warmup_repetitions: Some(measurement.warmup_repetitions),
        timeout_secs: Some(max_timeout),
        tags: None,
    }
}

/// Build the grouping key for a workload: the same
/// (`workload_type`, inline `input`, measurement settings) key as a
/// specification, so a workload and a specification of the same job share it.
fn workload_key(workload: &Workload) -> GroupKey {
    (
        workload.workload_type.clone(),
        workload.target.input.as_ref().map(|input| input.wire.clone()),
        workload.measurement.clone(),
    )
}

/// One job's participants: the specifications and the representative
/// workloads sharing a (`workload_type`, `input`, measurement) key.
struct JobGroup<'a> {
    key: GroupKey,
    specs: Vec<&'a TestSpec>,
    workloads: Vec<&'a Workload>,
}

/// Group `specs` and `workloads` into jobs, in the order each group's first
/// participant appears in the lists (specifications first). The map is only
/// used for lookup, never iterated, so the job submission order, evidence
/// numbering and report rows are deterministic for the same inputs.
fn grouped_all<'a>(specs: &'a [TestSpec], workloads: &'a [Workload]) -> Vec<JobGroup<'a>> {
    let mut index: HashMap<GroupKey, usize> = HashMap::new();
    let mut groups: Vec<JobGroup<'a>> = Vec::new();
    for spec in specs {
        let key = group_key(spec);
        if let Some(&at) = index.get(&key) {
            groups[at].specs.push(spec);
        } else {
            index.insert(key.clone(), groups.len());
            groups.push(JobGroup { key, specs: vec![spec], workloads: Vec::new() });
        }
    }
    for workload in workloads {
        let key = workload_key(workload);
        if let Some(&at) = index.get(&key) {
            groups[at].workloads.push(workload);
        } else {
            index.insert(key.clone(), groups.len());
            groups.push(JobGroup { key, specs: Vec::new(), workloads: vec![workload] });
        }
    }
    groups
}

/// Build a synthetic failing outcome for a metric that could not be evaluated.
/// Explain why a client-side (`ml.*`) metric could not be computed, so the
/// outcome message names the real cause instead of always blaming a missing
/// `reference_outputs` (F-H1). The most common historic cause was the runner
/// returning no `output` block at all.
fn client_side_metric_unavailable_reason(
    has_output: bool,
    has_reference_outputs: bool,
    has_precision_reference: bool,
) -> &'static str {
    if !has_output {
        "runner returned no output block, so client-side metrics cannot be computed"
    } else if !has_reference_outputs && !has_precision_reference {
        "spec provides neither reference_outputs nor precision_reference"
    } else {
        "client-side metric could not be computed from the runner output"
    }
}

fn failing_outcome(metric_name: &str, reason: &str) -> ConstraintOutcome {
    ConstraintOutcome {
        passed: false,
        actual: f64::NAN,
        expected: f64::NAN,
        message: format!("{metric_name}: {reason}: FAIL"),
        evidence: HashMap::new(),
    }
}

/// Whether the specification itself declares a constraint on `return_code`
/// (including one whose unit could not be reconciled): then that constraint
/// alone decides about the exit code (#144).
fn constrains_return_code(spec: &TestSpec) -> bool {
    spec.constraints.iter().any(|c| c.metric_name() == "return_code")
        || spec.unreconcilable.iter().any(|u| u.metric == "return_code")
}

/// The implicit exit-code gate of a specification that does not constrain
/// `return_code` itself (#144): a completed primary job must have reported
/// exit code 0, and a missing exit code fails too (SRS-REL-002). It is
/// reported as its own `return_code == 0` outcome, so the report, PDF and
/// traceability matrix carry the evidence instead of the spec silently
/// flipping. `None` when the spec constrains `return_code` (that constraint
/// decides), and the gate applies to the primary job only: tooling jobs run
/// after a primary job that exited 0, and their own exit codes already have
/// their own failure modes (`INFRA_ERROR`, `NOT_SUPPORTED`, timeout).
#[expect(
    clippy::cast_precision_loss,
    reason = "process exit codes are small integers, exactly representable in f64"
)]
fn implicit_return_code_outcome(
    spec: &TestSpec,
    response: &sqt_types::JobStatusResponse,
    job_id: Option<&str>,
    timed_out: Option<&str>,
) -> Option<ConstraintOutcome> {
    if constrains_return_code(spec) {
        return None;
    }
    let constraint = Constraint::return_code(Op::Eq, 0);
    let mut outcome = if let Some(code) = response.metrics.return_code {
        let mut outcome = evaluate(code as f64, &constraint);
        outcome.message = format!(
            "the binary exited with code {code}; a spec that does not constrain \
             return_code requires 0: {}",
            if outcome.passed { "PASS" } else { "FAIL" }
        );
        outcome
    } else {
        let reason = timed_out.unwrap_or("the job reported no return_code");
        let mut outcome = failing_outcome(
            "return_code",
            &format!(
                "{reason}; a spec that does not constrain return_code requires 0 \
                 (SRS-REL-002: a missing measurement does not pass)"
            ),
        );
        outcome.expected = 0.0;
        outcome
    };
    if let Some(id) = job_id {
        outcome.evidence.insert("job_id".into(), id.to_owned());
    }
    Some(outcome)
}

/// Evidence kind of a raw Runner response.
const RUNNER_RESPONSE: &str = "runner_response";

/// Persist the Runner responses the client recorded since the last call, as
/// received, under `evidence/runner/` in arrival order (SRS-FUNC-008): the
/// submit and cancel responses, every non-2xx/error response, and each job's
/// final status response. Intermediate queued/running polls are not recorded
/// by the client (#156).
///
/// Returns, per job id, the evidence id of the latest response for that job:
/// its final status, or the submission response if it was never polled.
pub fn persist_runner_responses(
    client: &ApiClient,
    store: &mut EvidenceStore,
) -> HashMap<String, String> {
    let mut latest = HashMap::new();
    // Count once and increment; counting the manifest per response was
    // O(R^2) in the number of polls (#156).
    let mut seq = store.manifest().iter().filter(|e| e.kind == RUNNER_RESPONSE).count();
    for resp in client.take_recorded() {
        seq += 1;
        // The extension comes from the response Content-Type, chosen when the
        // body was read (#156), not from parsing the body a second time.
        let ext = if resp.is_json { "json" } else { "txt" };
        let name = match &resp.job_id {
            Some(job_id) => format!("{seq:04}-{}-{job_id}.{ext}", resp.operation),
            None => format!("{seq:04}-{}.{ext}", resp.operation),
        };
        let details = [
            ("operation", resp.operation.to_owned()),
            ("url", resp.url),
            ("http_status", resp.status.to_string()),
            ("received_at", resp.received_at),
        ]
        .into_iter()
        .map(|(k, v)| (k.to_owned(), v))
        .collect();
        let meta = EvidenceMeta {
            kind: RUNNER_RESPONSE,
            job_id: resp.job_id.clone(),
            requirement_uid: None,
            details,
        };
        match store.store("runner", &name, &resp.body, meta) {
            Ok(id) => {
                if let Some(job_id) = resp.job_id {
                    latest.insert(job_id, id);
                }
            }
            Err(e) => {
                // A missing Runner response is lost evidence: the run fails
                // the gate, it is not a warning (#157, SRS-FUNC-008).
                let message = format!("cannot persist Runner response {name}: {e:#}");
                tracing::error!(error = %e, "{message}");
                store.record_failure(message);
            }
        }
    }
    latest
}

/// Build the evidence map for an `INFRA_ERROR` from a plain error message.
fn infra_error_evidence(message: &str, job_id: Option<&str>) -> HashMap<String, String> {
    let mut evidence = HashMap::new();
    evidence.insert("error_message".to_string(), message.to_string());
    if let Some(id) = job_id {
        evidence.insert("job_id".to_string(), id.to_string());
    }
    evidence
}

/// A job that was not submitted because a termination signal had already
/// arrived: the run was interrupted, nothing broke (#118).
///
/// [`Failure::of_request`] reports it with the [`RUN_ABORTED`] code, which
/// the terminal summary renders as BLOCKED (SRS-OPS-003, SRS-OPS-008), never
/// as a transport error. The field names the tool the job would have run,
/// for the message.
#[derive(Debug)]
struct JobSkipped(&'static str);

impl std::fmt::Display for JobSkipped {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "the run was interrupted before the {} job was submitted", self.0)
    }
}

impl std::error::Error for JobSkipped {}

/// The error of a job not submitted because the run was interrupted (#118).
fn skipped_job(tool: &'static str) -> anyhow::Error {
    anyhow::Error::new(JobSkipped(tool))
}

/// Error code of a job the Orchestrator cancelled because it did not finish
/// within `runner.job_safety_timeout_secs` (#115).
const SAFETY_TIMEOUT: &str = "SAFETY_TIMEOUT";

/// Error code of a job the Orchestrator cancelled while it stayed queued past
/// `runner.queue_timeout_secs` (#115).
const QUEUE_TIMEOUT: &str = "QUEUE_TIMEOUT";

/// The error code of a job cancelled on the Runner (`JobErrorCode::Cancelled`
/// on the wire).
const CANCELLED: &str = "CANCELLED";

/// A job cancelled on a termination signal — a second signal, or a submit
/// that came back after the first — whose cancellation the Runner did not
/// acknowledge or could not be sent (#154, SRS-OPS-008). Reported as
/// `CANCELLED`, never `INFRA_ERROR`: the operator stopped the run, and the
/// cancel error is kept in the evidence.
#[derive(Debug)]
struct CancelledJob {
    message: String,
    /// The error of the cancel request, when it failed.
    cancel_error: Option<String>,
}

impl std::fmt::Display for CancelledJob {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for CancelledJob {}

/// The [`CancelledJob`] of an error, if it is one.
fn cancelled_job(error: &anyhow::Error) -> Option<&CancelledJob> {
    error.chain().find_map(|e| e.downcast_ref::<CancelledJob>())
}

/// A job the Orchestrator gave up waiting for and cancelled on the Runner
/// because it stayed non-terminal past its bound (#115, SRS-OPS-008):
/// reported as an infrastructure error, with `code` naming the bound
/// ([`SAFETY_TIMEOUT`] or [`QUEUE_TIMEOUT`]).
#[derive(Debug)]
struct AbandonedJob {
    code: &'static str,
    message: String,
}

impl std::fmt::Display for AbandonedJob {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for AbandonedJob {}

/// Why a job broke, as the Runner identified it (SRS-REL-003): its error
/// code, message and structured details, shown in the terminal summary and
/// persisted in the report.
struct Failure {
    /// The Runner's code (`VALIDATION_ERROR`, `QUEUE_FULL`, `UNAUTHORIZED`,
    /// ...), or the Orchestrator's own (`TRANSPORT_ERROR`,
    /// `RUNNER_JOB_FAILED`, `SAFETY_TIMEOUT`, or `RUN_ABORTED` for a job a
    /// termination signal skipped) when the Runner gave none.
    code: String,
    /// The message.
    message: String,
    /// The details as JSON, when there are any.
    details: Option<String>,
}

impl Failure {
    /// A failure to submit or poll: the Runner's `ErrorResponse` when it sent
    /// one, else a transport error (unreachable, non-conformant body, ...).
    /// A job a termination signal skipped is not a transport error: it is
    /// reported with the `RUN_ABORTED` code, as a blocked run is (#118).
    fn of_request(error: &anyhow::Error) -> Self {
        if let Some(skip) = error.chain().find_map(|e| e.downcast_ref::<JobSkipped>()) {
            return Self {
                code: RUN_ABORTED.to_string(),
                message: skip.to_string(),
                details: None,
            };
        }
        if let Some(abandoned) = error.chain().find_map(|e| e.downcast_ref::<AbandonedJob>()) {
            return Self {
                code: abandoned.code.to_string(),
                message: abandoned.message.clone(),
                details: None,
            };
        }
        if let Some(cancelled) = error.chain().find_map(|e| e.downcast_ref::<CancelledJob>()) {
            return Self {
                code: CANCELLED.to_string(),
                message: cancelled.message.clone(),
                details: cancelled
                    .cancel_error
                    .as_ref()
                    .map(|e| serde_json::json!({ "cancel_error": e }).to_string()),
            };
        }
        match error.chain().find_map(|e| e.downcast_ref::<crate::api::client::RunnerError>()) {
            Some(r) => Self {
                code: r.code.to_string(),
                message: format!("{error:#}"),
                details: r
                    .details
                    .as_ref()
                    .map(|d| serde_json::Value::Object(d.clone()).to_string()),
            },
            None => Self {
                code: "TRANSPORT_ERROR".to_string(),
                message: format!("{error:#}"),
                details: None,
            },
        }
    }

    /// A job the Runner ended `failed`, by its `error` object.
    fn of_job(response: &sqt_types::JobStatusResponse) -> Self {
        match &response.error {
            Some(e) => Self {
                code: e.code.to_string(),
                message: e.message.clone(),
                details: e
                    .details
                    .as_ref()
                    .map(|d| serde_json::Value::Object(d.clone()).to_string()),
            },
            None => Self {
                code: "RUNNER_JOB_FAILED".to_string(),
                message: "job failed with no error details".to_string(),
                details: None,
            },
        }
    }

    /// The outcome evidence: `error_code`, `error_message`, `error_details`
    /// and the job id.
    fn evidence(&self, job_id: Option<&str>) -> HashMap<String, String> {
        let mut evidence = infra_error_evidence(&self.message, job_id);
        evidence.insert("error_code".to_string(), self.code.clone());
        if let Some(details) = &self.details {
            evidence.insert("error_details".to_string(), details.clone());
        }
        evidence
    }
}

impl std::fmt::Display for Failure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.code, self.message)?;
        if let Some(details) = &self.details {
            write!(f, " {details}")?;
        }
        Ok(())
    }
}

/// Build a `RunProvenance` from the runner version response and config.
fn build_provenance(version: &VersionResponse, config: &SqtConfig) -> RunProvenance {
    RunProvenance {
        sqt_version: crate::build_info::version(),
        runner_version: version.runner_version.clone(),
        runner_target_id: version.target_id.clone(),
        runner_os: version.os.clone(),
        runner_toolchain_versions: version.toolchain_versions.clone(),
        config_summary: ConfigSummary {
            project_name: config.project.name.clone(),
            project_version: config.project.version.clone(),
            runner_url: strip_url_credentials(&config.runner.url),
            token_env: config.runner.token_env.clone(),
            // The bound the run uses: the configured one, lowered to what the
            // Runner declares it executes at once (SRS-PERF-002).
            max_concurrent_jobs: jobs_in_flight(
                config.runner.max_concurrent_jobs,
                version.max_concurrent_jobs,
            ),
            max_concurrent_jobs_configured: config.runner.max_concurrent_jobs,
            runner_max_concurrent_jobs: version.max_concurrent_jobs,
        },
        api_profile: config.api_profile_loaded.as_ref().map(Into::into),
    }
}

/// One group's execution outcome, produced by [`submit_and_poll_all`].
struct JobOutcome {
    key: GroupKey,
    /// `Some` once the Runner accepted the job (a `job_id` was returned).
    job_id: Option<String>,
    /// Per-group server timeout (seconds), threaded back for evidence/reporting.
    timeout_secs: u64,
    result: Result<sqt_types::JobStatusResponse>,
    /// The group's tooling jobs that were started, in order (#90, #103).
    tooling: Vec<ToolingJob>,
}

/// A job that measures the group's workload with an instrumentation, after
/// its primary job (#90, #103): the primary job measures only the
/// uninstrumented binary, since an instrumented run is never representative.
struct ToolingJob {
    instrumentation: Instrumentation,
    /// `Some` once the Runner accepted the job.
    job_id: Option<String>,
    result: Result<sqt_types::JobStatusResponse>,
}

/// One group's work for [`submit_and_poll_all`]: the key, the primary job
/// request, its timeout in seconds, and the tooling job requests its specs
/// need, in the order they run.
type GroupItem = (GroupKey, JobRequest, u64, Vec<JobRequest>);

/// The tooling instrumentations, in the order their jobs run.
const TOOLING: [Instrumentation; 4] = [
    Instrumentation::Valgrind,
    Instrumentation::Asan,
    Instrumentation::Gprof,
    Instrumentation::Coverage,
];

/// The instrumentation whose job alone reports `metric` (contract:
/// `Instrumentation`), or `None` for a metric of the primary job.
fn instrumentation_of(metric: &str) -> Option<Instrumentation> {
    match metric {
        "memory.leaks_bytes" => Some(Instrumentation::Valgrind),
        "memory.asan_errors" => Some(Instrumentation::Asan),
        m if m.starts_with("coverage.") => Some(Instrumentation::Coverage),
        _ => None,
    }
}

/// How the tooling job of `instrumentation` is named in messages.
fn tool_name(instrumentation: &Instrumentation) -> &'static str {
    match instrumentation {
        Instrumentation::None => "primary",
        Instrumentation::Valgrind => "Valgrind",
        Instrumentation::Asan => "ASan",
        Instrumentation::Gprof => "gprof",
        Instrumentation::Coverage => "coverage",
    }
}

/// The reference Runner's tool names (`ToolError.tool`) that report `metric`
/// (#160), used to match a `tool_errors` entry to a null metric. Unknown
/// metrics have none.
fn tool_names_for_metric(metric: &str) -> &'static [&'static str] {
    match metric {
        "memory.leaks_bytes" => &["valgrind"],
        "memory.asan_errors" => &["asan"],
        m if m.starts_with("coverage.") => &["lcov", "coverage", "gcov"],
        "static.warnings" => &["static_analysis", "cppcheck"],
        "static.critical_issues" | "static.major_issues" => &["sonarqube"],
        "binary.size_kb" => &["binary_size"],
        _ => &[],
    }
}

/// The tool names a tooling job of `instrumentation` reports its measurement
/// under (#160).
fn instrumentation_tool_names(instrumentation: &Instrumentation) -> &'static [&'static str] {
    match instrumentation {
        Instrumentation::None => &[],
        Instrumentation::Valgrind => &["valgrind"],
        Instrumentation::Asan => &["asan"],
        Instrumentation::Gprof => &["gprof"],
        Instrumentation::Coverage => &["lcov", "coverage", "gcov"],
    }
}

/// `tool: reason`, joined with `; `, for tool errors that left a metric null
/// (#160).
fn format_tool_errors<'a>(errors: impl IntoIterator<Item = &'a sqt_types::ToolError>) -> String {
    errors.into_iter().map(|e| format!("{}: {}", e.tool, e.reason)).collect::<Vec<_>>().join("; ")
}

/// The tool error(s) that explain why `metric` is null in `response` (#160):
/// a `tool: reason` string naming the tool and reason. Matches the tool names
/// known for the metric; when none matches, names every tool error the
/// response carries (the only reason it gives).
fn tool_error_for_metric(response: &sqt_types::JobStatusResponse, metric: &str) -> Option<String> {
    if response.tool_errors.is_empty() {
        return None;
    }
    let candidates = tool_names_for_metric(metric);
    let matched: Vec<&sqt_types::ToolError> = response
        .tool_errors
        .iter()
        .filter(|e| candidates.iter().any(|c| e.tool.eq_ignore_ascii_case(c)))
        .collect();
    if !matched.is_empty() {
        return Some(format_tool_errors(matched));
    }
    Some(format_tool_errors(&response.tool_errors))
}

/// The tool error(s) explaining why the instrumentation's own measurement is
/// missing from a completed tooling job, if its tool failed (#160).
fn tool_error_for_instrumentation(
    response: &sqt_types::JobStatusResponse,
    instrumentation: &Instrumentation,
) -> Option<String> {
    let candidates = instrumentation_tool_names(instrumentation);
    if candidates.is_empty() || response.tool_errors.is_empty() {
        return None;
    }
    let matched: Vec<&sqt_types::ToolError> = response
        .tool_errors
        .iter()
        .filter(|e| candidates.iter().any(|c| e.tool.eq_ignore_ascii_case(c)))
        .collect();
    (!matched.is_empty()).then(|| format_tool_errors(matched))
}

/// Every `tool_errors` entry behind a specification: the primary job's and
/// those of the tooling jobs the specification uses, deduplicated in order
/// (#160).
fn spec_tool_errors(
    response: &sqt_types::JobStatusResponse,
    spec: &TestSpec,
    tooling: Option<&Vec<ToolingJob>>,
) -> Vec<sqt_types::ToolError> {
    let mut all = response.tool_errors.clone();
    if let Some(jobs) = tooling {
        for instrumentation in spec_instrumentations(spec) {
            if let Some(job) = jobs.iter().find(|j| j.instrumentation == instrumentation)
                && let Ok(resp) = &job.result
            {
                all.extend(resp.tool_errors.iter().cloned());
            }
        }
    }
    let mut unique = Vec::new();
    for error in all {
        if !unique.contains(&error) {
            unique.push(error);
        }
    }
    unique
}

/// The tooling instrumentations `spec` needs: those its constraints' metrics
/// come from and those it requests, in [`TOOLING`] order.
fn spec_instrumentations(spec: &TestSpec) -> Vec<Instrumentation> {
    TOOLING
        .into_iter()
        .filter(|i| {
            spec.instrumentation.contains(i)
                || spec
                    .constraints
                    .iter()
                    .any(|c| instrumentation_of(c.metric_name()).as_ref() == Some(i))
        })
        .collect()
}

/// The tooling instrumentations any spec of a group needs, in [`TOOLING`] order.
fn group_instrumentations(specs: &[&TestSpec]) -> Vec<Instrumentation> {
    let needed: Vec<Instrumentation> =
        specs.iter().flat_map(|s| spec_instrumentations(s)).collect();
    TOOLING.into_iter().filter(|i| needed.contains(i)).collect()
}

/// A tooling job: the primary request with `instrumentation`, run once. Its
/// timing is never evaluated, so no warm-up and a single repetition suffice.
fn tooling_job_request(primary: &JobRequest, instrumentation: Instrumentation) -> JobRequest {
    JobRequest { instrumentation, repetitions: 1, warmup_repetitions: Some(0), ..primary.clone() }
}

/// The tooling jobs run only after the primary job ran successfully: it
/// completed and the binary exited with 0. Otherwise the binary does not
/// work, an instrumented figure would mean nothing, and the spec fails on the
/// primary job already.
fn primary_succeeded(result: &Result<sqt_types::JobStatusResponse>) -> bool {
    matches!(result, Ok(r) if r.status == JobStatus::Complete && r.metrics.return_code == Some(0))
}

/// Submit a job unless a termination signal has already arrived (#118). A
/// signal that arrives while the submission is in flight does not lose the
/// job: once the Runner answers with a job id, the job is cancelled on the
/// Runner and reported `CANCELLED` (#154, SRS-OPS-008). Returns the accepted
/// job id, or the error along with the job id when one was accepted.
async fn submit_or_cancel(
    client: &ApiClient,
    request: &JobRequest,
    shutdown: &CancellationToken,
) -> std::result::Result<String, SubmitFailure> {
    if shutdown.is_cancelled() {
        return Err(SubmitFailure {
            job_id: None,
            error: skipped_job(tool_name(&request.instrumentation)),
        });
    }
    let job_id =
        client.submit_job(request).await.map_err(|error| SubmitFailure { job_id: None, error })?;
    if shutdown.is_cancelled() {
        tracing::warn!(
            job_id = %job_id,
            "shutdown signal arrived while the job was being submitted; cancelling it on the Runner"
        );
        let reason = "the job was submitted while the run was interrupted";
        let error = cancel_after_signal(client, &job_id, reason).await;
        return Err(SubmitFailure { job_id: Some(job_id), error });
    }
    Ok(job_id)
}

/// A submission that did not yield a job to poll: the error, and the job id
/// when the Runner accepted the job before the interruption cancelled it.
struct SubmitFailure {
    job_id: Option<String>,
    error: anyhow::Error,
}

/// Cancel `job_id` on the Runner after a termination signal and return the
/// `CANCELLED` error to record: a cancel that cannot be sent or acknowledged
/// is still a cancellation, with the cancel error in the evidence (#154).
async fn cancel_after_signal(client: &ApiClient, job_id: &str, reason: &str) -> anyhow::Error {
    match client.cancel_and_settle(job_id, CANCEL_WAIT).await {
        Ok(settled) => {
            tracing::warn!(
                job_id,
                status = ?settled.status,
                "{reason}; cancelled it on the Runner (it reports {:?})",
                settled.status
            );
            anyhow::Error::new(CancelledJob {
                message: format!(
                    "{reason}; cancelled it on the Runner (it reports {:?})",
                    settled.status
                ),
                cancel_error: None,
            })
        }
        Err(cancel_error) => {
            tracing::warn!(job_id, error = %cancel_error, "{reason}; cancelling it on the Runner failed");
            anyhow::Error::new(CancelledJob {
                message: format!("{reason}; cancelling it on the Runner failed: {cancel_error:#}"),
                cancel_error: Some(format!("{cancel_error:#}")),
            })
        }
    }
}

/// Submit and poll one tooling job. A termination signal before the
/// submission skips it; one during the submission cancels the accepted job;
/// a second signal stops the polling.
async fn run_tooling_job(
    client: &ApiClient,
    request: &JobRequest,
    shutdown: &CancellationToken,
    abort: &CancellationToken,
) -> ToolingJob {
    let instrumentation = request.instrumentation.clone();
    let tool = tool_name(&instrumentation);
    let job_id = match submit_or_cancel(client, request, shutdown).await {
        Ok(id) => id,
        Err(SubmitFailure { job_id, error }) => {
            return ToolingJob { instrumentation, job_id, result: Err(error) };
        }
    };
    progress::detail(
        progress::Step::JobExecution,
        format!(
            "submitted {tool} job {job_id} ({})",
            crate::report::workload_name(&request.use_case)
        ),
    );
    let result = wait_or_cancel(client, &job_id, abort, |_| {}).await;
    match &result {
        Ok(resp) => progress::detail(
            progress::Step::JobExecution,
            format!("{tool} job {job_id} finished: {}", job_status_name(&resp.status)),
        ),
        Err(e) => progress::detail_warn(
            progress::Step::JobExecution,
            format!("{tool} job {job_id} failed: {e:#}"),
        ),
    }
    ToolingJob { instrumentation, job_id: Some(job_id), result }
}

/// Poll job `job_id` to a terminal state. A second termination signal
/// (`abort`) stops the waiting and cancels the job on the Runner instead, so
/// that no job is left running there (SRS-OPS-008, #63); the job's response
/// is then its `cancelled` status, or its final one if it finished first.
///
/// A job that stays non-terminal past its bound — its queue wait, or the
/// Reporter's safety bound for a running job ([`ApiClient::job_safety_timeout`])
/// — is cancelled on the Runner too, so none is left behind (#115,
/// SRS-OPS-008): the job is no longer awaited, and one still queued or running
/// there would go on without a result.
async fn wait_or_cancel(
    client: &ApiClient,
    job_id: &str,
    abort: &CancellationToken,
    on_status: impl FnMut(&sqt_types::JobStatusResponse),
) -> Result<sqt_types::JobStatusResponse> {
    tokio::select! {
        res = client.wait_for_job_observed(job_id, client.job_safety_timeout(), on_status) => match res {
            Ok(resp) => Ok(resp),
            Err(e) => Err(handle_poll_error(client, job_id, e).await),
        },
        () = abort.cancelled() => {
            tracing::warn!(job_id, "second shutdown signal: cancelling the job on the Runner");
            match client.cancel_and_settle(job_id, CANCEL_WAIT).await {
                Ok(resp) => Ok(resp),
                Err(cancel_error) => {
                    tracing::warn!(job_id, error = %cancel_error, "cancelling the job on the Runner failed");
                    // A failed cancel is still a cancellation, not an
                    // infrastructure error (#154): keep the cancel error.
                    Err(anyhow::Error::new(CancelledJob {
                        message: format!(
                            "second shutdown signal received; cancelling job {job_id} on the \
                             Runner failed: {cancel_error:#}"
                        ),
                        cancel_error: Some(format!("{cancel_error:#}")),
                    }))
                }
            }
        }
    }
}

/// Turn a [`ApiClient::wait_for_job`] error into the error to record (#115,
/// SRS-OPS-008):
///
/// * a job that stayed non-terminal past its bound is cancelled and settled on
///   the Runner and returned as an [`AbandonedJob`] naming the bound;
/// * any other poll failure (the Runner answered an error, or could not be
///   reached) attempts to cancel the job on the Runner, bounded, so it is not
///   left running there, and returns the original error — with the Runner's
///   error code preserved (SRS-REL-003, #154) — with the cancel attempt as
///   context.
async fn handle_poll_error(
    client: &ApiClient,
    job_id: &str,
    error: anyhow::Error,
) -> anyhow::Error {
    let Some(expired) = crate::api::client::job_wait_expired(&error) else {
        let note = match client.cancel_and_settle(job_id, CANCEL_WAIT).await {
            Ok(settled) => {
                tracing::warn!(
                    job_id,
                    error = %error,
                    "polling the job failed; cancelled it on the Runner"
                );
                format!(
                    "cancelled it on the Runner after the poll failure (it reports {:?})",
                    settled.status
                )
            }
            Err(cancel_error) => {
                tracing::warn!(
                    job_id,
                    error = %error,
                    cancel_error = %cancel_error,
                    "polling the job failed; cancelling it on the Runner failed"
                );
                format!(
                    "cancelling it on the Runner after the poll failure failed: {cancel_error:#}"
                )
            }
        };
        return error.context(note);
    };
    let code = match expired.phase {
        crate::api::client::WaitPhase::Queue => QUEUE_TIMEOUT,
        crate::api::client::WaitPhase::Run => SAFETY_TIMEOUT,
    };
    let reason = expired.to_string();
    match client.cancel_and_settle(job_id, CANCEL_WAIT).await {
        Ok(settled) => {
            tracing::warn!(job_id, "{reason}; cancelled the job on the Runner");
            anyhow::Error::new(AbandonedJob {
                code,
                message: format!(
                    "{reason}; cancelled it on the Runner (it reports {:?})",
                    settled.status
                ),
            })
        }
        Err(cancel_error) => anyhow::Error::new(AbandonedJob {
            code,
            message: format!("{reason}; cancelling it on the Runner failed: {cancel_error:#}"),
        }),
    }
}

/// A tooling job that broke: its submission or polling failed for another
/// reason than the Runner refusing the instrumentation, or it ended `failed`.
/// The spec is then an `INFRA_ERROR`, as for the primary job.
fn tooling_failure(job: &ToolingJob) -> Option<Failure> {
    match &job.result {
        Err(e) if crate::api::client::validation_refusal(e).is_some() => None,
        Err(e) if cancelled_job(e).is_some() => None,
        Err(e) => Some(Failure::of_request(e)),
        Ok(r) if matches!(r.status, JobStatus::Failed | JobStatus::Cancelled) => {
            Some(Failure::of_job(r))
        }
        Ok(_) => None,
    }
}

/// The Runner's error of a job that did not complete, for a message.
fn job_error_text(response: &sqt_types::JobStatusResponse) -> String {
    response.error.as_ref().map_or_else(|| "no details".to_string(), ToString::to_string)
}

/// A `NOT_SUPPORTED` outcome for a tooling job the Runner refused at
/// submission (#103), built from its whole `ErrorResponse` (SRS-REL-003,
/// #117): the message names the tool and the Runner's own message, and the
/// evidence keeps its `error_code`, `error_message` and `error_details`, as
/// every other Runner failure does through [`Failure::evidence`].
fn not_supported_outcome(
    subject: &str,
    tool: &str,
    refusal: &crate::api::client::RunnerError,
) -> ConstraintOutcome {
    let mut outcome = ConstraintOutcome::not_supported(
        subject,
        &format!("the Runner refused the {tool} job: {}", refusal.message),
    );
    outcome.evidence.insert("error_code".to_string(), refusal.code.to_string());
    outcome.evidence.insert("error_message".to_string(), refusal.message.clone());
    if let Some(details) = &refusal.details {
        outcome.evidence.insert(
            "error_details".to_string(),
            serde_json::Value::Object(details.clone()).to_string(),
        );
    }
    outcome
}

/// The outcome of `constraint`, whose metric only the tooling job of
/// `instrumentation` reports. `job` is `None` when the job never ran.
fn tooling_outcome(
    constraint: &crate::constraint::Constraint,
    instrumentation: &Instrumentation,
    job: Option<&ToolingJob>,
) -> ConstraintOutcome {
    let name = constraint.metric_name();
    let tool = tool_name(instrumentation);
    let Some(job) = job else {
        return failing_outcome(
            name,
            &format!(
                "not measured: the {tool} job runs only after the primary job succeeded \
                 (completed with return code 0)"
            ),
        );
    };
    let response = match &job.result {
        Ok(r) => r,
        Err(e) => {
            return match crate::api::client::validation_refusal(e) {
                Some(refusal) => not_supported_outcome(name, tool, refusal),
                None => failing_outcome(name, &e.to_string()),
            };
        }
    };
    match response.metrics.get(name) {
        Some(value) => {
            let mut outcome = evaluate(value, constraint);
            if let Some(id) = &job.job_id {
                outcome.evidence.insert("job_id".into(), id.clone());
            }
            outcome.evidence.insert(
                "instrumentation".into(),
                crate::report::instrumentation_name(instrumentation),
            );
            outcome
        }
        None if response.status == JobStatus::TimedOut => failing_outcome(
            name,
            &format!(
                "not measured: the {tool} job timed out on the Runner ({})",
                job_error_text(response)
            ),
        ),
        None => {
            if let Some(tool_error) = tool_error_for_metric(response, name) {
                failing_outcome(name, &format!("not measured: {tool_error}"))
            } else {
                failing_outcome(name, &format!("metric unavailable from the {tool} job"))
            }
        }
    }
}

/// The outcome of an instrumentation a spec requests for its evidence (#103):
/// passed once its job completed, whose response is then evidence.
fn requested_outcome(
    instrumentation: &Instrumentation,
    job: Option<&ToolingJob>,
) -> ConstraintOutcome {
    let name = format!("instrumentation.{}", crate::report::instrumentation_name(instrumentation));
    let tool = tool_name(instrumentation);
    let Some(job) = job else {
        return failing_outcome(
            &name,
            &format!(
                "not run: the {tool} job runs only after the primary job succeeded \
                 (completed with return code 0)"
            ),
        );
    };
    match &job.result {
        Err(e) => match crate::api::client::validation_refusal(e) {
            Some(refusal) => not_supported_outcome(&name, tool, refusal),
            None => failing_outcome(&name, &e.to_string()),
        },
        Ok(r) if r.status == JobStatus::Complete => {
            if let Some(tool_error) = tool_error_for_instrumentation(r, instrumentation) {
                return failing_outcome(
                    &name,
                    &format!("not obtained: the {tool} measurement tool failed: {tool_error}"),
                );
            }
            ConstraintOutcome {
                passed: true,
                actual: f64::NAN,
                expected: f64::NAN,
                message: format!(
                    "{name}: the {tool} job completed; its response is evidence: PASS"
                ),
                evidence: job.job_id.iter().map(|id| ("job_id".to_string(), id.clone())).collect(),
            }
        }
        Ok(r) => failing_outcome(
            &name,
            &format!("the {tool} job ended {:?} ({})", r.status, job_error_text(r)),
        ),
    }
}

/// How many jobs to keep in flight: the configured bound (SRS-PERF-002),
/// lowered to what the Runner declares it executes at the same time. More
/// would only queue on the Runner, and queued time counts against the
/// client-side poll timeout. A Runner that declares 0 is a non-conformant
/// `/version` response, refused by [`crate::api::client`] before this point
/// (SRS-IF-007), so a `Some(0)` cannot reach here; the configured bound is
/// the fallback.
fn jobs_in_flight(configured: u32, runner_declares: Option<u32>) -> u32 {
    match runner_declares {
        Some(n) if n >= 1 => configured.min(n),
        _ => configured,
    }
}

/// Parse a Runner `api_version` (`major.minor`) into its two numbers. A value
/// that is not exactly two dot-separated numbers is refused, so a malformed
/// version cannot slip past the gate.
fn parse_api_version(api_version: &str) -> Option<(u32, u32)> {
    let (major, minor) = api_version.split_once('.')?;
    if minor.contains('.') {
        return None;
    }
    Some((major.parse().ok()?, minor.parse().ok()?))
}

/// Refuse a Runner whose contract version is not the one this Orchestrator
/// supports (SRS-IF-008). Used at the start of a run and by pre-flight. The
/// Orchestrator accepts exactly `SUPPORTED_API` (major 3, minor 0): any other
/// contract version may differ in a field, enum value or bound the strict client
/// validation (SRS-IF-007) would reject.
///
/// # Errors
///
/// Returns an error naming both versions when they differ, and naming the
/// malformed value when `api_version` is not a `major.minor` version.
pub fn check_api_version(version: &VersionResponse) -> Result<()> {
    let Some((major, minor)) = parse_api_version(&version.api_version) else {
        anyhow::bail!(
            "Runner API version {:?} is not a major.minor version; the Orchestrator \
             supports exactly {}.{} (SRS-IF-008)",
            version.api_version,
            SUPPORTED_API.0,
            SUPPORTED_API.1,
        );
    };
    if (major, minor) != SUPPORTED_API {
        anyhow::bail!(
            "Runner API version {} incompatible with the supported {}.{}: the Orchestrator \
             accepts exactly the contract version it knows, because it validates responses \
             strictly (SRS-IF-008)",
            version.api_version,
            SUPPORTED_API.0,
            SUPPORTED_API.1,
        );
    }
    Ok(())
}

/// Refuse a specification whose inline input exceeds the Runner's declared
/// `max_input_bytes` (the limit applies to the decoded bytes). Called after
/// the version check and before any job is submitted or any other work: an
/// oversized input would be refused by the Runner, so the run stops here
/// with a message naming each offending spec, its size and the limit.
///
/// # Errors
///
/// Returns an error naming every oversized specification, its decoded input
/// size and the Runner's limit.
pub fn check_input_sizes(specs: &[TestSpec], max_input_bytes: u64) -> Result<()> {
    let oversized: Vec<String> = specs
        .iter()
        .filter_map(|spec| {
            let input = spec.target.input.as_ref()?;
            let size = input.byte_len();
            (size > max_input_bytes).then(|| {
                format!(
                    "spec '{}' input is {size} bytes, over the Runner's max_input_bytes of \
                     {max_input_bytes} bytes",
                    spec.requirement_uid
                )
            })
        })
        .collect();
    if oversized.is_empty() {
        return Ok(());
    }
    anyhow::bail!(
        "the Runner's maximum input size is {max_input_bytes} bytes (decoded); \
         {} specification(s) have a larger input:\n{}",
        oversized.len(),
        oversized.join("\n")
    )
}

/// Error code of a specification blocked because the run stopped before it
/// could be evaluated (see [`blocked_run`]).
pub const RUN_ABORTED: &str = "RUN_ABORTED";

/// Why a run stopped before any specification was evaluated, with what was
/// already known at that point.
#[derive(Debug)]
pub struct RunStopped {
    /// The cause, e.g. an incompatible contract version or a failed discovery.
    pub error: anyhow::Error,
    /// The Runner's version reply, if `/version` answered before the stop;
    /// the provenance of the blocked run is built from it (SRS-DATA-003).
    pub version: Option<VersionResponse>,
    /// The Runner-declared requirement set, once discovery succeeded (possibly
    /// empty when the Runner declared no requirement documents). A stop after
    /// discovery still carries it so the matrix is written with its Uncovered
    /// or project-declared rows (#158).
    pub requirement_set: Option<crate::baseline::RequirementSet>,
    /// What discovery returned, once it succeeded, so the blocked run's report
    /// keeps its discovery block (#158).
    pub discovery: Option<crate::baseline::DiscoveryRecord>,
    /// `true` if a termination signal had arrived by then (SRS-OPS-008).
    pub interrupted: bool,
}

impl std::fmt::Display for RunStopped {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{:#}", self.error)
    }
}

/// The workloads of a run that stopped before evaluation: every workload
/// blocked (loaded, executed and valid false) with one failing outcome per
/// constraint, so the report still lists the workload set (SRS-FUNC-022).
pub fn blocked_workloads(workloads: &[Workload], reason: &str) -> Vec<WorkloadResult> {
    workloads
        .iter()
        .map(|workload| {
            let message = format!("blocked: the run stopped before evaluation: {reason}");
            WorkloadResult {
                workload: workload.clone(),
                loaded: false,
                executed: false,
                valid: false,
                outcomes: workload_unevaluated_outcomes(workload, &message),
                evidence: Vec::new(),
                message: Some(message),
                outcome_kind: crate::report::OutcomeKind::InfraError,
                executed_by_run: false,
            }
        })
        .collect()
}

/// The result of a run that stopped before any specification was evaluated,
/// for example on an incompatible contract version or a failed requirement
/// discovery: every specification is blocked, with one outcome per declared
/// constraint, so the report and the end-of-run summary still list each one
/// with the counts (SRS-OPS-003, SRS-FUNC-009). The provenance carries the
/// Runner's `version` reply when there was one, and `interrupted` marks a run
/// a termination signal stopped, so it exits like an interrupted run.
pub fn blocked_run(
    specs: &[TestSpec],
    config: &SqtConfig,
    reason: &str,
    version: Option<&VersionResponse>,
    interrupted: bool,
    requirement_set: Option<crate::baseline::RequirementSet>,
    discovery: Option<crate::baseline::DiscoveryRecord>,
) -> (RunResult, RunProvenance) {
    let results = specs
        .iter()
        .map(|spec| {
            let mut evidence = HashMap::new();
            evidence.insert("error_code".to_string(), RUN_ABORTED.to_string());
            evidence.insert("error_message".to_string(), reason.to_string());
            let message = format!("blocked: the run stopped before evaluation: {reason}");
            SpecResult::infra_error(spec.clone(), message, evidence)
        })
        .collect();
    let unknown = VersionResponse {
        api_version: "unknown".to_string(),
        runner_version: "unknown".to_string(),
        target_id: "unknown".to_string(),
        os: "unknown".to_string(),
        toolchain_versions: HashMap::new(),
        max_concurrent_jobs: None,
        max_input_bytes: 0,
    };
    (
        RunResult {
            results,
            workloads: blocked_workloads(&config.workloads_loaded, reason),
            timestamp: now_iso8601(),
            config_version: config.project.version.clone(),
            interrupted,
            requirement_set,
            discovery,
            api_profile: config.api_profile_loaded.as_ref().map(|loaded| loaded.profile.clone()),
        },
        build_provenance(version.unwrap_or(&unknown), config),
    )
}

/// Submit every grouped job and poll each to completion **concurrently**, each
/// job holding a semaphore permit for its whole lifetime (submit → complete)
/// so at most `max_concurrent_jobs` are in flight at once (SRS-PERF-001/002).
///
/// On a termination signal (SRS-OPS-008) `shutdown` stops further submissions,
/// while jobs already submitted are still polled to completion, bounded by the
/// Reporter's safety bound rather than by the job's own timeout, which bounds
/// only the binary's runs (SRS-PERF-004, #115). `abort` (a second signal) also
/// cancels each job on the Runner and settles it as `cancelled` rather than
/// waiting for it ([`wait_or_cancel`]).
///
/// A group's tooling jobs run one after the other after its primary job,
/// under the same permit, and only if the primary job succeeded (#90, #103):
/// a pipeline, so a binary that does not run costs no instrumented run.
///
/// Returns one [`JobOutcome`] per group; individual submit/poll failures are
/// carried in `result` rather than aborting the whole session.
///
/// While the jobs run, every job reports a progress line as it finishes — as
/// it finishes, not once all of them have — and a periodic count of the jobs
/// done, running and queued goes out every [`progress::JOB_PROGRESS_INTERVAL`]
/// (SRS-FUNC-012).
async fn submit_and_poll_all(
    client: &ApiClient,
    semaphore: &Arc<Semaphore>,
    shutdown: &CancellationToken,
    abort: &CancellationToken,
    group_items: &[GroupItem],
) -> Vec<JobOutcome> {
    let total = group_items.len();
    let tracker = Arc::new(JobTracker::new(total));
    tracker.open();
    let ticker =
        progress::spawn_job_progress(Arc::clone(&tracker), progress::JOB_PROGRESS_INTERVAL);
    let tasks = group_items.iter().enumerate().map(
        |(index, (key, request, timeout_secs, tooling_requests))| {
            let semaphore = Arc::clone(semaphore);
            let tracker = Arc::clone(&tracker);
            let timeout_secs = *timeout_secs;
            async move {
                // Hold a permit for the whole submit+poll lifetime (SRS-PERF-002).
                let Ok(_permit) = semaphore.acquire_owned().await else {
                    tracker.finished(index);
                    return JobOutcome {
                        key: key.clone(),
                        job_id: None,
                        timeout_secs,
                        result: Err(anyhow::anyhow!("concurrency semaphore closed")),
                        tooling: Vec::new(),
                    };
                };
                let job_id = match submit_or_cancel(client, request, shutdown).await {
                    Ok(id) => id,
                    Err(SubmitFailure { job_id, error }) => {
                        tracker.finished(index);
                        progress::detail_warn(
                            progress::Step::JobExecution,
                            format!(
                                "job {} of {total} could not be submitted ({}): {error:#}",
                                index + 1,
                                crate::report::workload_name(&key.0),
                            ),
                        );
                        return JobOutcome {
                            key: key.clone(),
                            job_id,
                            timeout_secs,
                            result: Err(error),
                            tooling: Vec::new(),
                        };
                    }
                };
                tracker.queued(index);
                progress::detail(
                    progress::Step::JobExecution,
                    format!(
                        "submitted job {job_id} ({}), job {} of {total}",
                        crate::report::workload_name(&key.0),
                        index + 1,
                    ),
                );

                let tracker_for_poll = Arc::clone(&tracker);
                let result = wait_or_cancel(client, &job_id, abort, |status| {
                    if status.status == JobStatus::Running {
                        tracker_for_poll.running(index);
                    }
                })
                .await;
                tracker.finished(index);
                report_job_finished(index, total, &job_id, &key.0, &result);
                let mut tooling = Vec::new();
                if primary_succeeded(&result) {
                    for tooling_request in tooling_requests {
                        tooling
                            .push(run_tooling_job(client, tooling_request, shutdown, abort).await);
                    }
                }
                JobOutcome { key: key.clone(), job_id: Some(job_id), timeout_secs, result, tooling }
            }
        },
    );
    let outcomes = futures::future::join_all(tasks).await;
    ticker.abort();
    outcomes
}

/// The operator progress line of one job that has just finished — emitted as
/// it finishes, while the other jobs are still running (SRS-FUNC-012).
fn report_job_finished(
    index: usize,
    total: usize,
    job_id: &str,
    workload: &WorkloadType,
    result: &Result<sqt_types::JobStatusResponse>,
) {
    let workload = crate::report::workload_name(workload);
    match result {
        Ok(resp) if resp.status == JobStatus::Complete => progress::detail(
            progress::Step::JobExecution,
            format!("job {} of {total} finished: job {job_id} ({workload}) is complete", index + 1),
        ),
        Ok(resp) => progress::detail_warn(
            progress::Step::JobExecution,
            format!(
                "job {} of {total} finished: job {job_id} ({workload}) {}: {}",
                index + 1,
                job_status_name(&resp.status),
                job_error_text(resp),
            ),
        ),
        Err(e) => progress::detail_warn(
            progress::Step::JobExecution,
            format!(
                "job {} of {total} finished: job {job_id} ({workload}) failed: {e:#}",
                index + 1,
            ),
        ),
    }
}

/// The Runner's job status as the operator reads it in a progress line.
fn job_status_name(status: &JobStatus) -> &'static str {
    match status {
        JobStatus::Accepted => "queued",
        JobStatus::Running => "running",
        JobStatus::Complete => "complete",
        JobStatus::TimedOut => "timed out",
        JobStatus::Failed => "failed",
        JobStatus::Cancelled => "cancelled",
    }
}

/// Run all specs against the single-endpoint API.
///
/// Groups specs by (`workload_type`, input), submits one job per group,
/// waits for all results, then evaluates each spec's constraints.
///
/// On SIGTERM / Ctrl-C the `shutdown` token is cancelled: no further job is
/// submitted, the jobs already submitted are awaited to completion and
/// evaluated, and the returned `RunResult` has `interrupted: true`
/// (SRS-OPS-008). Polling cannot be stopped early here; use
/// [`run_with_abort`] for a second signal that does.
///
/// Returns `(RunResult, RunProvenance)` so the caller can build a report
/// with full provenance information.
///
/// # Errors
///
/// Returns an error only for unrecoverable setup failures (version check,
/// job submission I/O).  Individual job failures are recorded as
/// `OutcomeKind::InfraError` in the spec results rather than propagated.
pub async fn run(
    specs: &[TestSpec],
    client: &ApiClient,
    config: &SqtConfig,
    shutdown: CancellationToken,
    evidence_store: &mut EvidenceStore,
) -> Result<(RunResult, RunProvenance)> {
    run_with_abort(specs, client, config, shutdown, CancellationToken::new(), evidence_store)
        .await
        .map_err(|stopped| stopped.error)
}

/// [`run`] with a second token: cancelling `abort` (a second termination
/// signal) also stops polling the jobs already submitted; they are recorded
/// as interrupted.
///
/// # Errors
///
/// As [`run`], as a [`RunStopped`] that also carries the Runner's version
/// reply, if one arrived, and whether a termination signal had been received.
pub async fn run_with_abort(
    specs: &[TestSpec],
    client: &ApiClient,
    config: &SqtConfig,
    shutdown: CancellationToken,
    abort: CancellationToken,
    evidence_store: &mut EvidenceStore,
) -> std::result::Result<(RunResult, RunProvenance), RunStopped> {
    let mut state = SessionState::default();
    let signalled = (shutdown.clone(), abort.clone());
    session(specs, client, config, shutdown, abort, evidence_store, &mut state).await.map_err(
        |error| RunStopped {
            error,
            version: state.version,
            requirement_set: state.requirement_set,
            discovery: state.discovery,
            interrupted: signalled.0.is_cancelled() || signalled.1.is_cancelled(),
        },
    )
}

/// What the session learned before it stopped, so [`RunStopped`] can still
/// carry it into the blocked run's report and matrix (#158).
#[derive(Default)]
struct SessionState {
    version: Option<VersionResponse>,
    requirement_set: Option<crate::baseline::RequirementSet>,
    discovery: Option<crate::baseline::DiscoveryRecord>,
}

/// The session protocol of [`run_with_abort`]; stores the Runner's version
/// reply in `fetched` as soon as it arrives.
#[expect(
    clippy::too_many_lines,
    reason = "the session protocol (version, discovery, submit, evaluate) reads top to bottom as specified"
)]
async fn session(
    specs: &[TestSpec],
    client: &ApiClient,
    config: &SqtConfig,
    shutdown: CancellationToken,
    abort: CancellationToken,
    evidence_store: &mut EvidenceStore,
    state: &mut SessionState,
) -> Result<(RunResult, RunProvenance)> {
    // -----------------------------------------------------------------------
    // Declared API profile (SRS-FUNC-021): copy the profile file into the
    // evidence of every run, before any job is submitted. A failed write is a
    // recorded evidence failure, not a reason to skip the copy silently.
    // -----------------------------------------------------------------------
    if let Some(profile) = &config.api_profile_loaded {
        tracing::info!(
            profile = %profile.profile.name,
            version = %profile.profile.version,
            id = %profile.id,
            elements = profile.profile.elements.len(),
            "API profile declared"
        );
        if let Err(e) = profile.record_evidence(evidence_store) {
            let message = format!("cannot persist API profile evidence: {e:#}");
            tracing::error!("{message}");
            evidence_store.record_failure(message);
        }
    }

    // -----------------------------------------------------------------------
    // Session start: version check (SRS-IF-008)
    // -----------------------------------------------------------------------
    let runner_url = strip_url_credentials(&config.runner.url);
    let reporter = crate::build_info::version();
    tracing::info!(
        reporter_version = %reporter,
        runner_url = %runner_url,
        "SQT Reporter {reporter} -- checking Runner at {runner_url}",
    );

    let version = match client.get_version().await {
        Ok(version) => version,
        Err(e) => {
            progress::halted(
                progress::Step::RunnerVersionCheck,
                format!("cannot read the contract version from {runner_url}: {e:#}"),
                format!(
                    "check that runner.url ({runner_url}) is the right Runner and that it is \
                     reachable and authorised; see the Runner's own logs; no job was submitted"
                ),
            );
            return Err(e);
        }
    };
    state.version = Some(version.clone());
    tracing::info!(
        runner_version = %version.runner_version,
        api_version = %version.api_version,
        target_id = %version.target_id,
        "Runner connected",
    );

    if let Err(e) = check_api_version(&version) {
        progress::halted(
            progress::Step::RunnerVersionCheck,
            format!(
                "Runner {} at {runner_url} reports API contract {}: {e:#}",
                version.runner_version, version.api_version
            ),
            format!(
                "use a Runner whose API contract version is {}.{}, or an SQT release that \
                 supports the Runner's; no job was submitted",
                SUPPORTED_API.0, SUPPORTED_API.1
            ),
        );
        return Err(e);
    }

    progress::ok(
        progress::Step::RunnerVersionCheck,
        format!(
            "Runner {} at {runner_url} reports API contract {} (supported {}.{})",
            version.runner_version, version.api_version, SUPPORTED_API.0, SUPPORTED_API.1
        ),
    );

    tracing::info!("SQT Reporter {reporter} -- Runner {} at {runner_url}", version.runner_version);

    // The Runner's input limit is known from `/version`: refuse an oversized
    // specification input here, before any job is submitted (#58).
    if let Err(e) = check_input_sizes(specs, version.max_input_bytes) {
        progress::halted(
            Step::ConfigAndSpecs,
            format!("{e:#}"),
            format!(
                "shrink the input of each specification named above to at most {} bytes \
                 (decoded), or raise job_input.max_bytes on the Runner; no job was submitted",
                version.max_input_bytes
            ),
        );
        return Err(e);
    }

    let provenance = build_provenance(&version, config);

    // -----------------------------------------------------------------------
    // Baseline coverage check (T-043)
    // -----------------------------------------------------------------------
    // -----------------------------------------------------------------------
    // Requirements discovery (SRS-FUNC-018)
    //
    // The Runner's documents are the authoritative requirement set. A fetch
    // that fails (after retries) is not an empty set: the run stops before any
    // job is submitted. An empty set proceeds with a diagnostic.
    // -----------------------------------------------------------------------
    let docs = match client.get_docs().await {
        Ok(docs) => docs,
        Err(e) => {
            let reason = format!("the Runner's requirement documents are unavailable: {e:#}");
            progress::halted(
                progress::Step::RequirementsDiscovery,
                reason,
                "check that the Runner's docs directory exists and is readable (its docs \
                 endpoint answers 200 with its documents, or 503 DOCS_UNAVAILABLE when the \
                 directory is missing or unreadable); no job was submitted",
            );
            return Err(e.context("the Runner's requirement documents are unavailable"));
        }
    };
    persist_runner_responses(client, evidence_store);
    let docs_response_id = evidence_store
        .manifest()
        .iter()
        .rev()
        .find(|e| e.details.get("operation").is_some_and(|op| op == "get_docs"))
        .map(|e| e.id.clone());

    let req_set = baseline::parse_requirements(&docs);
    let discovery = baseline::record_discovery(&docs, &req_set, docs_response_id, evidence_store);
    state.discovery = Some(discovery.clone());
    let baseline_req_set: Option<crate::baseline::RequirementSet> = if req_set.is_empty() {
        tracing::warn!(
            "The Runner declared no requirements (empty requirement set); proceeding with the \
             project's qualification specifications only; the traceability matrix is built from \
             those specifications and marked project-declared"
        );
        progress::ok(
            progress::Step::RequirementsDiscovery,
            format!(
                "the Runner declared no requirements ({} document(s), no requirement); the \
                 project's {} qualification specification(s) are run as declared and the \
                 traceability matrix is built from them",
                docs.documents.len(),
                specs.len()
            ),
        );
        progress::ok(
            progress::Step::CoverageCheck,
            "no requirement set was declared, so no coverage check applies; the traceability \
             matrix will list the project's specifications only",
        );
        // Keep even an empty requirement set so the matrix is still written
        // from the project-declared specifications (#158).
        state.requirement_set = Some(req_set.clone());
        Some(req_set)
    } else {
        tracing::info!(
            documents = docs.documents.len(),
            attachments = docs.attachments.len(),
            testable = req_set.testable.len(),
            by_declaration = req_set.compliant_by_declaration.len(),
            unclassified = req_set.unclassified.len(),
            "Runner-declared requirements obtained"
        );
        progress::ok(
            progress::Step::RequirementsDiscovery,
            format!(
                "the Runner declared {} testable requirement(s), {} valid by declaration and {} \
                 unclassified, from {} document(s)",
                req_set.testable.len(),
                req_set.compliant_by_declaration.len(),
                req_set.unclassified.len(),
                docs.documents.len(),
            ),
        );
        // Keep the requirement set for a RunStopped so a blocked run after
        // discovery still writes its discovery block and matrix rows (#158).
        state.requirement_set = Some(req_set.clone());
        let spec_uids: Vec<String> = specs.iter().map(|s| s.requirement_uid.clone()).collect();
        if let Err(e) = baseline::check_coverage(&req_set, &spec_uids) {
            let uncovered = baseline::uncovered(&req_set, &spec_uids);
            progress::halted(
                progress::Step::CoverageCheck,
                format!(
                    "{} of {} testable requirement(s) have no specification: {}",
                    uncovered.len(),
                    req_set.testable.len(),
                    uncovered.join(", "),
                ),
                format!(
                    "add a specification file with requirement_uid set to each uncovered UID \
                     ({}) to test_specs.files, then re-run",
                    uncovered.join(", ")
                ),
            );
            return Err(e);
        }
        progress::ok(
            progress::Step::CoverageCheck,
            format!(
                "all {} testable requirement(s) have a specification ({} specification(s) \
                 loaded)",
                req_set.testable.len(),
                specs.len()
            ),
        );
        Some(req_set)
    };

    if specs.is_empty() {
        return Ok((
            RunResult {
                results: vec![],
                workloads: Vec::new(),
                timestamp: now_iso8601(),
                config_version: config.project.version.clone(),
                interrupted: false,
                requirement_set: baseline_req_set,
                discovery: Some(discovery),
                api_profile: config
                    .api_profile_loaded
                    .as_ref()
                    .map(|loaded| loaded.profile.clone()),
            },
            provenance,
        ));
    }

    tracing::info!(count = specs.len(), "Specs loaded");

    // -----------------------------------------------------------------------
    // Group specs by (workload_type, input, measurement), in the order their
    // first specification appears in the spec list (#157): the job order,
    // evidence numbering and report rows of two runs with the same inputs are
    // identical, instead of following HashMap iteration order.
    // -----------------------------------------------------------------------
    let workloads = &config.workloads_loaded;
    let groups = grouped_all(specs, workloads);

    // -----------------------------------------------------------------------
    // Submit + poll all jobs concurrently, bounded by max_concurrent_jobs.
    //
    // Each job holds a semaphore permit for its whole lifetime (submit through
    // completion), so at most `max_concurrent_jobs` are in flight on the Runner
    // at once (SRS-PERF-002); polling runs concurrently so the session's
    // wall-clock envelope is ~the slowest job, not the sum (SRS-PERF-001).
    // Respects the shutdown token (SRS-OPS-008).
    // -----------------------------------------------------------------------
    let max_in_flight =
        jobs_in_flight(config.runner.max_concurrent_jobs, version.max_concurrent_jobs);
    let semaphore = Arc::new(Semaphore::new(max_in_flight as usize));

    let group_items: Vec<GroupItem> = groups
        .iter()
        .map(|group| {
            let (workload_type, input, measurement) = &group.key;
            let max_timeout = group
                .specs
                .iter()
                .map(|s| s.target.timeout.as_secs())
                .chain(group.workloads.iter().map(|w| w.target.timeout.as_secs()))
                .max()
                .unwrap_or(30);
            let request = build_job_request_with_timeout(
                workload_type,
                input.as_ref(),
                measurement,
                max_timeout,
            );
            let timeout_secs = request.timeout_secs.unwrap_or(30);
            let tooling = group_instrumentations(&group.specs)
                .into_iter()
                .map(|i| tooling_job_request(&request, i))
                .collect();
            (group.key.clone(), request, timeout_secs, tooling)
        })
        .collect();
    tracing::debug!(groups = group_items.len(), "jobs in specification order");

    progress::detail(
        progress::Step::JobExecution,
        format!(
            "submitting {} job(s) to {} (max {} concurrent; configured {}, Runner declares {})",
            group_items.len(),
            strip_url_credentials(&config.runner.url),
            max_in_flight,
            config.runner.max_concurrent_jobs,
            version.max_concurrent_jobs.map_or_else(|| "nothing".to_string(), |n| n.to_string()),
        ),
    );

    let started = Instant::now();
    let outcomes = submit_and_poll_all(client, &semaphore, &shutdown, &abort, &group_items).await;
    let interrupted = shutdown.is_cancelled();
    let elapsed = started.elapsed();
    tracing::info!(
        elapsed_secs = elapsed.as_secs_f64(),
        "All jobs finished in {:.1}s",
        elapsed.as_secs_f64(),
    );
    report_job_execution(&outcomes, elapsed, interrupted);
    progress::not_performed(progress::Step::VerificationActivities);
    progress::not_performed(progress::Step::ApiProfileQualification);

    // Every response received so far, version and docs included, becomes
    // evidence; the per-job final responses are linked from the spec results.
    let response_evidence = persist_runner_responses(client, evidence_store);

    // Fold the concurrent outcomes back into the per-group maps the constraint
    // evaluation below expects.
    let mut job_ids: HashMap<GroupKey, (String, u64)> = HashMap::new();
    let mut job_responses: HashMap<GroupKey, Result<sqt_types::JobStatusResponse>> = HashMap::new();
    let mut tooling_jobs: HashMap<GroupKey, Vec<ToolingJob>> = HashMap::new();
    for mut outcome in outcomes {
        let tooling = std::mem::take(&mut outcome.tooling);
        tooling_jobs.insert(outcome.key.clone(), tooling);
        if let Some(ref job_id) = outcome.job_id {
            job_ids.insert(outcome.key.clone(), (job_id.clone(), outcome.timeout_secs));
        }
        job_responses.insert(outcome.key, outcome.result);
    }

    // -----------------------------------------------------------------------
    // Evaluate constraints for each spec (SRS-OPS-006: INFRA_ERROR)
    // -----------------------------------------------------------------------
    let mut results: Vec<SpecResult> = specs
        .iter()
        .map(|spec| {
            let key = group_key(spec);

            // Check if we even got a response for this group.
            let response_result = job_responses.get(&key);
            let Some(response_result) = response_result else {
                // No response recorded -- the group's job was skipped by a
                // shutdown (#118). That is an interrupted run, reported with
                // the RUN_ABORTED code (BLOCKED), not an infrastructure
                // failure.
                let failure = Failure::of_request(&skipped_job("primary"));
                return SpecResult::infra_error(
                    spec.clone(),
                    failure.to_string(),
                    failure.evidence(None),
                );
            };

            // Handle transport / polling errors.
            let response = match response_result {
                Err(e) => {
                    let failure = Failure::of_request(e);
                    let evidence = failure.evidence(job_ids.get(&key).map(|(id, _)| id.as_str()));
                    if cancelled_job(e).is_some() {
                        return SpecResult::cancelled(spec.clone(), failure.to_string(), evidence);
                    }
                    return SpecResult::infra_error(spec.clone(), failure.to_string(), evidence);
                }
                Ok(r) => r,
            };

            // A job cancelled on the Runner — on a second signal, or by the
            // Runner's operator or another client — is reported as CANCELLED,
            // apart from infrastructure errors (SRS-OPS-008, #119): no result,
            // but nothing broke. Without a signal, the gate still fails
            // (SRS-OPS-001, #154).
            if response.status == JobStatus::Cancelled {
                let failure = Failure::of_job(response);
                let evidence = failure.evidence(job_ids.get(&key).map(|(id, _)| id.as_str()));
                return SpecResult::cancelled(spec.clone(), failure.to_string(), evidence);
            }

            // Handle server-side job failure (SRS-OPS-006, SRS-REL-003).
            if response.status == JobStatus::Failed {
                let failure = Failure::of_job(response);
                let evidence = failure.evidence(job_ids.get(&key).map(|(id, _)| id.as_str()));
                return SpecResult::infra_error(spec.clone(), failure.to_string(), evidence);
            }

            // The tooling jobs of the spec (#90, #103). One that broke makes
            // the spec an INFRA_ERROR, like the primary job would; one the
            // Runner refused makes what it measures NOT_SUPPORTED, below.
            let tooling = tooling_jobs.get(&key);
            let tooling_job = |i: &Instrumentation| {
                tooling.and_then(|jobs| jobs.iter().find(|j| &j.instrumentation == i))
            };
            for instrumentation in spec_instrumentations(spec) {
                let Some(job) = tooling_job(&instrumentation) else { continue };
                let tool = tool_name(&instrumentation);
                // A tooling job cancelled — on a second signal, or by a
                // Runner-side cancellation — makes the spec CANCELLED too
                // (#119, #154), not an infrastructure error. A failed cancel
                // keeps its cancel error in the evidence.
                let cancelled = match &job.result {
                    Ok(response) if response.status == JobStatus::Cancelled => {
                        Some(Failure::of_job(response))
                    }
                    Err(e) if cancelled_job(e).is_some() => Some(Failure::of_request(e)),
                    _ => None,
                };
                if let Some(failure) = cancelled {
                    let mut evidence = failure.evidence(job.job_id.as_deref());
                    evidence.insert(
                        "instrumentation".to_string(),
                        crate::report::instrumentation_name(&instrumentation),
                    );
                    let msg = format!("{} ({tool} job): {}", failure.code, failure.message);
                    return SpecResult::cancelled(spec.clone(), msg, evidence);
                }
                if let Some(failure) = tooling_failure(job) {
                    let mut evidence = failure.evidence(job.job_id.as_deref());
                    evidence.insert(
                        "instrumentation".to_string(),
                        crate::report::instrumentation_name(&instrumentation),
                    );
                    let msg = format!("{} ({tool} job): {}", failure.code, failure.message);
                    return SpecResult::infra_error(spec.clone(), msg, evidence);
                }
            }

            // A job whose binary outlasted its timeout measured nothing of its
            // runs. That is a qualification outcome (#68, ADD SDD-SEC-004):
            // each constraint without a figure fails, naming the timeout,
            // instead of the spec becoming an INFRA_ERROR.
            let timed_out = (response.status == JobStatus::TimedOut).then(|| {
                format!(
                    "not measured: the job timed out on the Runner ({})",
                    job_error_text(response)
                )
            });
            let unavailable = |default: &str| timed_out.clone().unwrap_or_else(|| default.into());

            // Capture result_consistent from the job output (SRS-REL-004).
            // Records true/false when the output block is present, or "null" when absent.
            let result_consistent = response.output.as_ref().map(|o| o.result_consistent);
            let result_consistent_str = match result_consistent {
                Some(rc) => rc.to_string(),
                None => "null".to_string(),
            };

            // Compute client-side ml.* accuracy metrics, keyed on the
            // contract's output.type (#151).
            let computed_accuracy: MetricComputation = match response.output.as_ref() {
                Some(out) => match (out.outputs.as_ref(), spec.reference_outputs.as_ref()) {
                    (Some(outputs), Some(refs)) => {
                        accuracy_compute::compute(outputs, refs, out.output_type)
                    }
                    _ => MetricComputation::default(),
                },
                None => MetricComputation::default(),
            };

            // Precision comparison (SRS-FUNC-016).
            let precision_results: AccuracyMetrics = match (
                response.output.as_ref().and_then(|o| o.outputs.as_ref()),
                spec.precision_reference.as_ref(),
                spec.precision_tolerance,
            ) {
                (Some(outs), Some(prec_ref), Some(tol)) => {
                    accuracy_compute::precision_compare(outs, prec_ref, tol)
                }
                _ => AccuracyMetrics::new(),
            };

            // The implicit exit-code gate (#144) for a spec that does not
            // constrain `return_code`: appended after the declared constraints
            // and requested instrumentations so its outcome is visible as its
            // own report row.
            let gate = implicit_return_code_outcome(
                spec,
                response,
                job_ids.get(&key).map(|(id, _)| id.as_str()),
                timed_out.as_deref(),
            );
            let has_gate = gate.is_some();

            // Normal path: evaluate constraints.
            let outcomes: Vec<ConstraintOutcome> = spec
                .constraints
                .iter()
                .map(|constraint| {
                    let name = constraint.metric_name();
                    tracing::info!(
                        uid = %spec.requirement_uid,
                        "Evaluating {} constraints for {}",
                        spec.constraints.len(),
                        spec.requirement_uid,
                    );
                    if !constraint.is_server_side() {
                        // Look up from client-side accuracy metrics (T-054).
                        let maybe_computed = computed_accuracy
                            .metrics
                            .get(name)
                            .or_else(|| precision_results.get(name));
                        return if let Some(&val) = maybe_computed {
                            let mut outcome = evaluate(val, constraint);
                            if let Some((id, _)) = job_ids.get(&key) {
                                outcome.evidence.insert("job_id".into(), id.clone());
                            }
                            outcome
                                .evidence
                                .insert("result_consistent".into(), result_consistent_str.clone());
                            outcome
                        } else {
                            let reason = match computed_accuracy.errors.get(name) {
                                Some(reason) if timed_out.is_none() => reason.clone(),
                                _ => unavailable(client_side_metric_unavailable_reason(
                                    response.output.is_some(),
                                    spec.reference_outputs.is_some(),
                                    spec.precision_reference.is_some(),
                                )),
                            };
                            failing_outcome(name, &reason)
                        };
                    }
                    // `output.result_consistent` is the Runner's own
                    // reproducibility indicator (SRS-REL-004), in the job
                    // response's `output` block rather than in `JobMetrics`.
                    // The SQT never compares outputs itself; without the
                    // indicator the constraint fails as an unavailable metric
                    // (SRS-REL-002).
                    if constraint.is_output_indicator() {
                        return match result_consistent {
                            Some(consistent) => {
                                let measured = if consistent { 1.0 } else { 0.0 };
                                let mut outcome = evaluate(measured, constraint);
                                if let Some((id, _)) = job_ids.get(&key) {
                                    outcome.evidence.insert("job_id".into(), id.clone());
                                }
                                outcome.evidence.insert(
                                    "result_consistent".into(),
                                    result_consistent_str.clone(),
                                );
                                outcome
                            }
                            None => failing_outcome(name, &unavailable("metric unavailable")),
                        };
                    }
                    // A metric only a tooling job reports comes from that job
                    // (#90, #103); a primary job that did not succeed started
                    // none.
                    if let Some(instrumentation) = instrumentation_of(name) {
                        return tooling_outcome(
                            constraint,
                            &instrumentation,
                            tooling_job(&instrumentation),
                        );
                    }
                    let maybe_value = response.metrics.get(name);
                    match maybe_value {
                        Some(value) => {
                            let mut outcome = evaluate(value, constraint);
                            if let Some((id, _)) = job_ids.get(&key) {
                                outcome.evidence.insert("job_id".into(), id.clone());
                            }
                            // Record result_consistent in every outcome's evidence
                            // (SRS-REL-004): null/absent -> "null", true/false as string.
                            outcome
                                .evidence
                                .insert("result_consistent".into(), result_consistent_str.clone());
                            outcome
                        }
                        None => {
                            // A null metric caused by a tool error names the tool
                            // and reason (#160, SRS-REL-002).
                            if timed_out.is_none()
                                && let Some(tool_error) = tool_error_for_metric(response, name)
                            {
                                failing_outcome(name, &format!("not measured: {tool_error}"))
                            } else {
                                failing_outcome(name, &unavailable("metric unavailable"))
                            }
                        }
                    }
                })
                .chain(spec.unreconcilable.iter().map(|u| failing_outcome(&u.metric, &u.reason)))
                .chain(spec.instrumentation.iter().map(|i| requested_outcome(i, tooling_job(i))))
                .chain(gate)
                .collect();
            let mut spec_result = SpecResult::new(spec.clone(), outcomes);
            // The indicator is recorded on the result directly, from the
            // primary job's response (SRS-REL-004): no evidence lookup, so a
            // tooling or unavailable-metric outcome cannot hide it.
            spec_result.result_consistent = result_consistent;
            spec_result.implicit_return_code_gate = has_gate;
            // The tool errors behind this spec's jobs are report evidence
            // (#160): per spec in report.json and the PDF.
            spec_result.tool_errors = spec_tool_errors(response, spec, tooling);
            spec_result
        })
        .collect();

    for result in &mut results {
        let key = group_key(&result.spec);
        if let Some((job_id, _)) = job_ids.get(&key)
            && let Some(id) = response_evidence.get(job_id)
        {
            result.evidence.push(id.clone());
        }
        let needed = spec_instrumentations(&result.spec);
        for job in tooling_jobs.get(&key).into_iter().flatten() {
            if needed.contains(&job.instrumentation)
                && let Some(job_id) = &job.job_id
                && let Some(id) = response_evidence.get(job_id)
            {
                result.evidence.push(id.clone());
            }
        }
    }

    // -----------------------------------------------------------------------
    // Evaluate the representative workloads (SRS-FUNC-022): the
    // load/execute/valid triple and the declared constraints.
    // -----------------------------------------------------------------------
    let mut workload_results: Vec<WorkloadResult> = workloads
        .iter()
        .map(|workload| evaluate_workload(workload, &job_responses, &job_ids))
        .collect();
    for result in &mut workload_results {
        let key = workload_key(&result.workload);
        if let Some((job_id, _)) = job_ids.get(&key)
            && let Some(id) = response_evidence.get(job_id)
        {
            result.evidence.push(id.clone());
        }
    }

    report_evaluation(&results);
    report_workload_evaluation(&workload_results);

    Ok((
        RunResult {
            results,
            timestamp: now_iso8601(),
            config_version: config.project.version.clone(),
            interrupted,
            requirement_set: baseline_req_set,
            discovery: Some(discovery),
            workloads: workload_results,
            api_profile: config.api_profile_loaded.as_ref().map(|loaded| loaded.profile.clone()),
        },
        provenance,
    ))
}

/// The operator progress line of the workload evaluation step
/// (SRS-FUNC-012, SRS-FUNC-022): how many workloads passed and failed.
fn report_workload_evaluation(results: &[WorkloadResult]) {
    if results.is_empty() {
        return;
    }
    let passed = results.iter().filter(|w| w.passed()).count();
    progress::detail(
        progress::Step::ConstraintEvaluation,
        format!(
            "{} workload(s) evaluated: {passed} pass, {} fail",
            results.len(),
            results.len() - passed
        ),
    );
}

/// Failure outcome for a workload without a measurable job.
fn workload_unevaluated_outcomes(workload: &Workload, message: &str) -> Vec<ConstraintOutcome> {
    let mut outcomes: Vec<ConstraintOutcome> = workload
        .constraints
        .iter()
        .map(|constraint| failing_outcome(constraint.metric_name(), message))
        .collect();
    outcomes.extend(workload.unreconcilable.iter().map(|u| failing_outcome(&u.metric, &u.reason)));
    outcomes
}

/// Validate the job's output block against the workload's output type and
/// entry count (SRS-FUNC-022): one entry per input entry (the length of the
/// workload's reference outputs), each in the per-entry shape of the type.
fn workload_output_validity(
    workload: &Workload,
    response: &sqt_types::JobStatusResponse,
) -> Result<(), String> {
    let Some(output) = &response.output else {
        return Err("the Runner returned no output block".to_string());
    };
    let expected = workload.workload_type.output_type();
    if output.output_type != expected {
        return Err(format!(
            "output.type is {}, expected {} for workload type {}",
            crate::report::output_type_name(output.output_type),
            crate::report::output_type_name(expected),
            crate::report::workload_name(&workload.workload_type)
        ));
    }
    let Some(outputs) = &output.outputs else {
        return Err("the output block carries no outputs".to_string());
    };
    crate::accuracy::validate_outputs(expected, outputs, workload.reference_outputs.len())
}

/// Evaluate one workload (SRS-FUNC-022): whether the binary loaded it,
/// executed it and returned a valid result, and its constraint outcomes.
#[expect(
    clippy::too_many_lines,
    reason = "the load/execute/valid triple and the constraint outcomes of one workload are evaluated together so the report facts stay in step"
)]
fn evaluate_workload(
    workload: &Workload,
    job_responses: &HashMap<GroupKey, Result<sqt_types::JobStatusResponse>>,
    job_ids: &HashMap<GroupKey, (String, u64)>,
) -> WorkloadResult {
    let key = workload_key(workload);
    let job_id = job_ids.get(&key).map(|(id, _)| id.as_str());

    let Some(response_result) = job_responses.get(&key) else {
        let message = "the workload's job was not submitted (the run stopped before it ran)";
        return WorkloadResult {
            workload: workload.clone(),
            loaded: false,
            executed: false,
            valid: false,
            outcomes: workload_unevaluated_outcomes(workload, message),
            evidence: Vec::new(),
            message: Some(message.to_string()),
            outcome_kind: crate::report::OutcomeKind::InfraError,
            executed_by_run: false,
        };
    };
    let response = match response_result {
        Err(e) => {
            let failure = Failure::of_request(e);
            let message = format!("the workload's job failed: {failure}");
            let cancelled = cancelled_job(e).is_some();
            return WorkloadResult {
                workload: workload.clone(),
                loaded: false,
                executed: false,
                valid: false,
                outcomes: workload_unevaluated_outcomes(workload, &message),
                evidence: Vec::new(),
                message: Some(message),
                outcome_kind: if cancelled {
                    crate::report::OutcomeKind::Cancelled
                } else {
                    crate::report::OutcomeKind::InfraError
                },
                executed_by_run: !cancelled,
            };
        }
        Ok(response) => response,
    };

    // loaded: the binary started. A job the Runner failed with
    // EXECUTION_ERROR — including the binary-never-ran case of #144 — or that
    // ended cancelled produced no measurement from the binary; a completed or
    // timed-out job did.
    let loaded = matches!(response.status, JobStatus::Complete | JobStatus::TimedOut);
    let executed =
        loaded && response.status == JobStatus::Complete && response.metrics.return_code == Some(0);
    let validity = workload_output_validity(workload, response);
    let valid = validity.is_ok();

    let mut message = match response.status {
        JobStatus::Complete => None,
        JobStatus::TimedOut => {
            Some(format!("the job timed out on the Runner ({})", job_error_text(response)))
        }
        JobStatus::Failed => Some(format!("the job failed: {}", job_error_text(response))),
        JobStatus::Cancelled => {
            Some(format!("the job was cancelled: {}", job_error_text(response)))
        }
        JobStatus::Accepted | JobStatus::Running => {
            Some(format!("the job ended {:?} without reaching a terminal state", response.status))
        }
    };
    if message.is_none() && response.status == JobStatus::Complete {
        if response.metrics.return_code != Some(0) {
            message = Some(match response.metrics.return_code {
                Some(code) => format!("the binary exited with code {code}"),
                None => "the job reported no return code".to_string(),
            });
        } else if let Err(reason) = &validity {
            message = Some(format!("invalid result: {reason}"));
        }
    }

    let output_type = workload.workload_type.output_type();
    let computed =
        response.output.as_ref().map_or_else(MetricComputation::default, |out| {
            match out.outputs.as_ref() {
                Some(outputs) => {
                    accuracy_compute::compute(outputs, &workload.reference_outputs, output_type)
                }
                None => MetricComputation::default(),
            }
        });
    let result_consistent = response.output.as_ref().map(|o| o.result_consistent);

    let constraints = workload.constraints.iter().map(|constraint| {
        let name = constraint.metric_name();
        let mut outcome = if !constraint.is_server_side() {
            if let Some(&value) = computed.metrics.get(name) {
                evaluate(value, constraint)
            } else {
                let reason = computed.errors.get(name).cloned().unwrap_or_else(|| {
                    client_side_metric_unavailable_reason(response.output.is_some(), true, false)
                        .to_string()
                });
                failing_outcome(name, &reason)
            }
        } else if constraint.is_output_indicator() {
            match result_consistent {
                Some(consistent) => evaluate(if consistent { 1.0 } else { 0.0 }, constraint),
                None => failing_outcome(name, "metric unavailable"),
            }
        } else {
            match response.metrics.get(name) {
                Some(value) => evaluate(value, constraint),
                None => {
                    if let Some(tool_error) = tool_error_for_metric(response, name) {
                        failing_outcome(name, &format!("not measured: {tool_error}"))
                    } else {
                        failing_outcome(name, "metric unavailable")
                    }
                }
            }
        };
        if let Some(id) = job_id {
            outcome.evidence.insert("job_id".into(), id.to_owned());
        }
        outcome
    });
    let outcomes: Vec<ConstraintOutcome> = constraints
        .chain(workload.unreconcilable.iter().map(|u| {
            let mut outcome = failing_outcome(&u.metric, &u.reason);
            if let Some(id) = job_id {
                outcome.evidence.insert("job_id".into(), id.to_owned());
            }
            outcome
        }))
        .collect();

    let failed_constraints = outcomes.iter().filter(|o| !o.passed).count();
    if message.is_none() && failed_constraints > 0 {
        message = Some(format!("{failed_constraints} constraint(s) failed"));
    }

    let outcome_kind = if response.status == JobStatus::Cancelled {
        crate::report::OutcomeKind::Cancelled
    } else if response.status == JobStatus::Failed {
        crate::report::OutcomeKind::InfraError
    } else if outcomes.iter().any(|o| !o.passed && !o.is_not_supported()) {
        crate::report::OutcomeKind::Fail
    } else if outcomes.iter().any(ConstraintOutcome::is_not_supported) {
        crate::report::OutcomeKind::NotSupported
    } else if loaded && executed && valid && !outcomes.is_empty() {
        crate::report::OutcomeKind::Pass
    } else {
        crate::report::OutcomeKind::Fail
    };
    let executed_by_run = !matches!(response.status, JobStatus::Cancelled);
    WorkloadResult {
        workload: workload.clone(),
        loaded,
        executed,
        valid,
        outcomes,
        evidence: Vec::new(),
        message,
        outcome_kind,
        executed_by_run,
    }
}

/// The operator progress line of the constraint-evaluation step (SRS-FUNC-012):
/// what the specifications evaluated to, counted by outcome.
fn report_evaluation(results: &[SpecResult]) {
    let count = |kind: OutcomeKind| results.iter().filter(|r| r.outcome == kind).count();
    progress::ok(
        progress::Step::ConstraintEvaluation,
        format!(
            "{} specification(s) evaluated: {} pass, {} fail, {} not-supported, {} \
             infra-error, {} cancelled",
            results.len(),
            count(OutcomeKind::Pass),
            count(OutcomeKind::Fail),
            count(OutcomeKind::NotSupported),
            count(OutcomeKind::InfraError),
            count(OutcomeKind::Cancelled),
        ),
    );
}

/// The operator progress line of the job-execution step (SRS-FUNC-012): what
/// the jobs did and, when one of them broke, the intervention that names the
/// Runner.
fn report_job_execution(outcomes: &[JobOutcome], elapsed: std::time::Duration, interrupted: bool) {
    let total = outcomes.len();
    let failed: Vec<String> = outcomes
        .iter()
        .filter(|outcome| match &outcome.result {
            Ok(resp) => resp.status == JobStatus::Failed,
            Err(e) => {
                // A job a termination signal cancelled or skipped did not
                // break, and an instrumentation the Runner refused is
                // NOT_SUPPORTED; only an infrastructure failure names the
                // Runner.
                let code = Failure::of_request(e).code;
                code != CANCELLED
                    && code != RUN_ABORTED
                    && crate::api::client::validation_refusal(e).is_none()
            }
        })
        .map(|outcome| outcome.job_id.clone().unwrap_or_else(|| "(not accepted)".to_owned()))
        .collect();

    if interrupted {
        progress::failed(
            progress::Step::JobExecution,
            format!(
                "the run was interrupted: {} of {total} job(s) finished in {:.1}s",
                total - failed.len(),
                elapsed.as_secs_f64()
            ),
            "re-run the qualification when the Runner is free; the jobs already submitted \
             finished and were evaluated",
        );
    } else if failed.is_empty() {
        progress::ok(
            progress::Step::JobExecution,
            format!("{total} of {total} job(s) finished in {:.1}s", elapsed.as_secs_f64()),
        );
    } else {
        progress::failed(
            progress::Step::JobExecution,
            format!(
                "{} of {total} job(s) failed in {:.1}s: {}",
                failed.len(),
                elapsed.as_secs_f64(),
                failed.join(", ")
            ),
            "check that the Runner is healthy and inspect its logs; the failed job's error \
             code and message are in the report as INFRA_ERROR",
        );
    }
}

fn now_iso8601() -> String {
    jiff::Timestamp::now().strftime("%Y-%m-%dT%H:%M:%SZ").to_string()
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use std::{path::PathBuf, time::Duration};

    use sqt_types::{JobInput, JobMetrics, VersionResponse, WorkloadType};

    use super::{
        Failure, GroupItem, build_job_request, check_api_version, check_input_sizes,
        client_side_metric_unavailable_reason, failing_outcome, group_key, jobs_in_flight,
        submit_and_poll_all, tooling_job_request,
    };
    use crate::{
        constraint::{Constraint, Op, evaluator::evaluate},
        metrics::{Platform, Target},
        specs::{Measurement, OutcomeKind, SpecResult, TestSpec},
    };

    /// Verifies: SRS-REL-003
    #[test]
    fn a_failure_keeps_the_runners_code_message_and_details() {
        let details: sqt_types::ErrorDetails =
            serde_json::from_str(r#"{"field":"repetitions"}"#).unwrap();
        let refused = anyhow::Error::new(crate::api::client::RunnerError {
            status: reqwest::StatusCode::UNAUTHORIZED,
            code: sqt_types::ErrorCode::Unauthorized,
            message: "bad token".into(),
            details: Some(details.clone()),
        });
        let failure = Failure::of_request(&refused);
        assert_eq!(failure.code, "UNAUTHORIZED");
        assert_eq!(failure.details.as_deref(), Some(r#"{"field":"repetitions"}"#));
        let evidence = failure.evidence(Some("j1"));
        assert_eq!(evidence["error_code"], "UNAUTHORIZED");
        assert_eq!(evidence["error_details"], r#"{"field":"repetitions"}"#);

        let unreachable = anyhow::anyhow!("connection refused");
        assert_eq!(Failure::of_request(&unreachable).code, "TRANSPORT_ERROR");

        let mut job: sqt_types::JobStatusResponse = serde_json::from_value(serde_json::json!({
            "job_id": "j1", "use_case": "regression", "mode": "latency", "repetitions": 1,
            "status": "failed", "created_at": "2026-01-01T00:00:00Z",
            "tool_errors": [],
            "metrics": serde_json::to_value(sqt_types::JobMetrics::default()).unwrap(),
            "error": {"code": "INFRASTRUCTURE_ERROR", "message": "docker daemon gone"}
        }))
        .unwrap();
        let failure = Failure::of_job(&job);
        assert_eq!(failure.to_string(), "INFRASTRUCTURE_ERROR: docker daemon gone");
        job.error = None;
        assert_eq!(Failure::of_job(&job).code, "RUNNER_JOB_FAILED");
    }

    /// Verifies: SRS-OPS-008
    #[test]
    fn a_job_skipped_by_a_shutdown_is_interrupted_not_a_transport_error() {
        // #118: a job not submitted because a termination signal arrived is an
        // interrupted run (RUN_ABORTED, rendered BLOCKED), not a failure.
        let failure = Failure::of_request(&super::skipped_job("Valgrind"));
        assert_eq!(failure.code, super::RUN_ABORTED);
        assert!(failure.to_string().contains("interrupted"), "{failure}");
        assert_eq!(failure.evidence(None)["error_code"], super::RUN_ABORTED);
    }

    fn version_reporting(api_version: &str) -> VersionResponse {
        VersionResponse {
            api_version: api_version.into(),
            runner_version: "0.1.0-test".into(),
            target_id: "test-x86".into(),
            os: "linux".into(),
            toolchain_versions: std::collections::HashMap::new(),
            max_concurrent_jobs: None,
            max_input_bytes: 64 * 1024 * 1024,
        }
    }

    /// Verifies: SRS-IF-008
    #[test]
    fn version_gate_accepts_exactly_the_known_contract_minor() {
        // The Orchestrator validates responses strictly, so it accepts only
        // the one contract version it was compiled against.
        assert!(check_api_version(&version_reporting("3.0")).is_ok());
        for refused in ["2.1", "3.1", "4.0", "2.9", "0.1"] {
            assert!(
                check_api_version(&version_reporting(refused)).is_err(),
                "{refused} must be refused"
            );
        }
        // A version that is not a `major.minor` pair is malformed, not a match.
        for malformed in ["3", "3.0.0", "3.x", "", "garbage", "-3.0", "3.", ".0"] {
            assert!(
                check_api_version(&version_reporting(malformed)).is_err(),
                "{malformed:?} must be refused"
            );
        }
    }

    /// An inline UTF-8 input carrying `text`, as the loader builds it.
    fn spec_input(text: &str) -> crate::metrics::SpecInput {
        crate::metrics::SpecInput {
            wire: JobInput { encoding: sqt_types::InputEncoding::Utf8, data: text.to_string() },
            label: format!("inline {text}"),
        }
    }

    fn make_target(input: Option<&str>, timeout_secs: u64) -> Target {
        Target {
            input: input.map(spec_input),
            platform: Platform::Local,
            working_dir: PathBuf::from("."),
            timeout: Duration::from_secs(timeout_secs),
        }
    }

    fn make_spec(workload: WorkloadType, input: Option<&str>, timeout_secs: u64) -> TestSpec {
        TestSpec {
            requirement_uid: format!("REQ-{input:?}"),
            workload_type: workload,
            target: make_target(input, timeout_secs),
            constraints: vec![],
            ..Default::default()
        }
    }

    /// Verifies: SRS-FUNC-007, SRS-REL-004
    #[test]
    fn grouping_keeps_the_order_of_first_occurrence() {
        let a = make_spec(WorkloadType::Regression, Some("a.bin"), 30);
        let b = make_spec(WorkloadType::Classification, Some("b.bin"), 30);
        let a2 = make_spec(WorkloadType::Regression, Some("a.bin"), 60);
        let c = make_spec(WorkloadType::ObjectDetection, None, 30);
        let specs = [a, b, a2, c];

        for _ in 0..8 {
            let groups = super::grouped_specs(&specs);
            let inputs: Vec<Option<JobInput>> =
                groups.iter().map(|(key, _)| key.1.clone()).collect();
            assert_eq!(
                inputs,
                [Some(spec_input("a.bin").wire), Some(spec_input("b.bin").wire), None,],
                "groups must follow the spec list, not HashMap order"
            );
            assert_eq!(groups[0].1.len(), 2, "both a.bin specs share one job");
        }
    }

    /// Verifies: SRS-FUNC-007
    #[test]
    fn grouping_deduplicates_same_input() {
        let t1 = make_spec(WorkloadType::ImageClassification, Some("input.bin"), 30);
        let t2 = make_spec(WorkloadType::ImageClassification, Some("input.bin"), 60);
        assert_eq!(group_key(&t1), group_key(&t2));
    }

    /// Verifies: SRS-FUNC-007
    #[test]
    fn grouping_separates_different_inputs() {
        let t_a = make_spec(WorkloadType::ImageClassification, Some("input_a.bin"), 30);
        let t_b = make_spec(WorkloadType::ImageClassification, Some("input_b.bin"), 30);
        assert_ne!(group_key(&t_a), group_key(&t_b));
    }

    /// Verifies: SRS-FUNC-007
    #[test]
    fn grouping_separates_different_workloads() {
        let t_a = make_spec(WorkloadType::ImageClassification, None, 30);
        let t_b = make_spec(WorkloadType::ObjectDetection, None, 30);
        assert_ne!(group_key(&t_a), group_key(&t_b));
    }

    /// Verifies: SRS-FUNC-007
    #[test]
    fn grouping_none_input() {
        let t = make_spec(WorkloadType::ImageClassification, None, 30);
        assert_eq!(group_key(&t).1, None);
    }

    /// Verifies: SRS-IF-002
    #[test]
    fn job_request_carries_the_measurement_settings() {
        let spec = make_spec(WorkloadType::Regression, None, 30);
        let measurement = Measurement {
            repetitions: 10,
            warmup_repetitions: 3,
            mode: sqt_types::MeasurementMode::Throughput,
        };
        let req = build_job_request(&WorkloadType::Regression, None, &measurement, &[&spec]);
        assert_eq!(req.repetitions, 10);
        assert_eq!(req.warmup_repetitions, Some(3));
        assert_eq!(req.mode, sqt_types::MeasurementMode::Throughput);

        // On the wire, as the contract names the fields.
        let body = serde_json::to_value(&req).unwrap();
        assert_eq!(body["repetitions"], 10);
        assert_eq!(body["warmup_repetitions"], 3);
        assert_eq!(body["mode"], "throughput");
    }

    /// Verifies: SRS-IF-002, SRS-FUNC-007
    #[test]
    fn specs_with_different_measurement_settings_run_as_separate_jobs() {
        let one = make_spec(WorkloadType::Regression, Some("in.bin"), 30);
        let mut ten = make_spec(WorkloadType::Regression, Some("in.bin"), 30);
        ten.measurement.repetitions = 10;
        let mut throughput = make_spec(WorkloadType::Regression, Some("in.bin"), 30);
        throughput.measurement.mode = sqt_types::MeasurementMode::Throughput;
        assert_ne!(group_key(&one), group_key(&ten));
        assert_ne!(group_key(&one), group_key(&throughput));
        assert_eq!(
            group_key(&one),
            group_key(&make_spec(WorkloadType::Regression, Some("in.bin"), 60))
        );
    }

    /// Verifies: SRS-FUNC-007, SRS-PERF-004
    #[test]
    fn grouping_takes_max_timeout() {
        let spec30 = make_spec(WorkloadType::ImageClassification, None, 30);
        let spec60 = make_spec(WorkloadType::ImageClassification, None, 60);
        let spec45 = make_spec(WorkloadType::ImageClassification, None, 45);
        let refs: Vec<&TestSpec> = vec![&spec30, &spec60, &spec45];
        let request = build_job_request(
            &WorkloadType::ImageClassification,
            None,
            &Measurement::default(),
            &refs,
        );
        assert_eq!(request.timeout_secs, Some(60));
    }

    /// Verifies: SRS-FUNC-005, SRS-REL-002
    #[test]
    fn null_metric_maps_to_failing_outcome() {
        // AD-013 / ARCH 5.5.2: null metric -> failing outcome, not an error.
        let outcome = failing_outcome("time.avg_ms", "metric unavailable");
        assert!(!outcome.passed);
        assert!(outcome.actual.is_nan(), "actual must be NaN when metric unavailable");
        assert!(outcome.message.contains("time.avg_ms"));
        assert!(outcome.message.contains("FAIL"));
        assert!(outcome.evidence.is_empty(), "unavailable metric has no evidence");
    }

    /// Verifies: SRS-FUNC-005
    #[test]
    fn present_metric_maps_to_passing_outcome() {
        let constraint = Constraint::execution_time(Op::Lte, 100.0);
        let outcome = evaluate(87.3, &constraint);
        assert!(outcome.passed);
        assert!(outcome.message.contains("PASS"));
    }

    /// Verifies: SRS-FUNC-005
    #[test]
    fn present_metric_maps_to_failing_outcome() {
        let constraint = Constraint::execution_time(Op::Lte, 100.0);
        let outcome = evaluate(150.0, &constraint);
        assert!(!outcome.passed);
        assert!(outcome.message.contains("FAIL"));
    }

    /// Verifies: SRS-FUNC-005
    #[test]
    fn job_metrics_get_works() {
        let m = JobMetrics {
            return_code: Some(0),
            time_avg_ms: Some(87.3),
            memory_peak_rss_kb: Some(4096.0),
            ..Default::default()
        };
        assert_eq!(m.get("return_code"), Some(0.0));
        assert_eq!(m.get("time.avg_ms"), Some(87.3));
        assert_eq!(m.get("memory.peak_rss_kb"), Some(4096.0));
        assert!(m.get("no.such.metric").is_none());
    }

    // --- JobRequest construction (T-042) -------------------------------------

    /// Verifies: SRS-IF-002, SRS-FUNC-019
    #[test]
    fn build_job_request_workload_type_propagates() {
        // The workload type from the group key must appear in the request body.
        let spec = make_spec(WorkloadType::ObjectDetection, None, 30);
        let refs = vec![&spec];
        let req =
            build_job_request(&WorkloadType::ObjectDetection, None, &Measurement::default(), &refs);
        assert_eq!(req.use_case, WorkloadType::ObjectDetection);
    }

    /// Verifies: SRS-IF-002, SRS-RES-003
    #[test]
    fn build_job_request_carries_the_inline_input() {
        // Contract 3.0: the input travels inline in the job request.
        let spec = make_spec(WorkloadType::Regression, Some("data.csv"), 30);
        let refs = vec![&spec];
        let input = spec_input("data.csv");
        let req = build_job_request(
            &WorkloadType::Regression,
            Some(&input.wire),
            &Measurement::default(),
            &refs,
        );
        assert_eq!(req.input, Some(input.wire));
    }

    /// A spec input over the Runner's declared `max_input_bytes` is refused
    /// with a message naming the spec, the decoded size and the limit;
    /// inputs at or below the limit pass.
    /// Verifies: SRS-RES-003, SRS-FUNC-002
    #[test]
    fn check_input_sizes_names_the_spec_size_and_limit() {
        let mut small = make_spec(WorkloadType::Regression, Some("12345"), 30);
        small.requirement_uid = "REQ-SMALL".into();
        let mut big = make_spec(WorkloadType::Regression, Some("123456789"), 30);
        big.requirement_uid = "REQ-BIG".into();
        let specs = [small, big];

        assert!(check_input_sizes(&specs, 9).is_ok(), "at the limit is accepted");
        let err = check_input_sizes(&specs, 8).expect_err("9 bytes over 8");
        let message = format!("{err:#}");
        assert!(message.contains("REQ-BIG"), "{message}");
        assert!(message.contains("9 bytes"), "{message}");
        assert!(message.contains("max_input_bytes of 8 bytes"), "{message}");
        assert!(!message.contains("REQ-SMALL"), "a fitting spec is not blamed: {message}");
    }

    // --- ml.* constraint guard (T-054) ---------------------------------------

    /// Verifies: SRS-FUNC-017, SRS-REL-002
    #[test]
    fn ml_constraint_produces_failing_outcome_without_reference() {
        // T-054: ml.* metrics are client-side. Without reference_outputs, the
        // orchestrator must produce a failing outcome distinguishing
        // "reference not provided" from "metric unavailable" (a server-side tool
        // that was disabled).
        let outcome = failing_outcome("ml.accuracy", "reference_outputs not provided in spec");
        assert!(!outcome.passed);
        assert!(outcome.message.contains("ml.accuracy"));
        assert!(
            outcome.message.contains("reference_outputs"),
            "outcome must mention reference_outputs: {}",
            outcome.message
        );
    }

    /// Verifies: SRS-FUNC-017, SRS-REL-002
    #[test]
    fn client_side_reason_distinguishes_no_output_from_no_reference() {
        // F-H1: when the runner returns no output block, the message must say so
        // rather than misattributing it to a missing reference in the spec.
        let no_output = client_side_metric_unavailable_reason(false, true, true);
        assert!(no_output.contains("no output block"), "got: {no_output}");

        let no_reference = client_side_metric_unavailable_reason(true, false, false);
        assert!(no_reference.contains("reference_outputs"), "got: {no_reference}");

        // Output present and a reference configured, but still uncomputable.
        let uncomputable = client_side_metric_unavailable_reason(true, true, false);
        assert!(uncomputable.contains("could not be computed"), "got: {uncomputable}");
    }

    // --- INFRA_ERROR does not propagate as Err (SRS-OPS-006) -----------------

    /// Verifies: SRS-OPS-006, SRS-OPS-001
    #[test]
    fn infra_error_spec_result_does_not_pass() {
        // T-074: INFRA_ERROR must be recorded as a non-passing SpecResult,
        // not as an Err that aborts the whole run.
        let spec = make_spec(WorkloadType::ImageClassification, None, 30);
        let result = SpecResult::infra_error(
            spec,
            "RUNNER_ERROR: internal server error".to_string(),
            std::collections::HashMap::new(),
        );
        assert!(!result.passed, "INFRA_ERROR must not pass");
        assert_eq!(result.outcome, OutcomeKind::InfraError, "outcome must be InfraError");
        assert_eq!(result.outcomes.len(), 1, "must carry exactly one synthetic outcome");
    }

    /// Verifies: SRS-REL-001
    #[test]
    fn zero_constraint_spec_produces_fail_not_pass() {
        // Vacuous-pass prevention: a spec with no constraints must never PASS.
        let spec = make_spec(WorkloadType::ImageClassification, None, 30);
        let result = SpecResult::new(spec, vec![]);
        assert!(!result.passed, "zero-constraint spec must fail (vacuous pass prevention)");
        assert_eq!(result.outcome, OutcomeKind::Fail);
    }

    // --- Concurrency envelope (SRS-PERF-001/002) -----------------------------

    /// Mock Runner: `POST /jobs` accepts instantly; `GET /jobs/{id}` sleeps
    /// `delay_ms` then reports `complete`. Returns the base URL.
    async fn spawn_mock_runner(delay_ms: u64) -> String {
        use axum::{
            Json, Router,
            extract::{Path as AxPath, State},
            routing::{get, post},
        };

        async fn create() -> Json<sqt_types::JobAccepted> {
            Json(sqt_types::JobAccepted {
                job_id: "job-mock".to_string(),
                status: sqt_types::AcceptedStatus::Accepted,
                queue_position: 1,
                created_at: "2026-01-01T00:00:00Z".to_string(),
            })
        }
        async fn status(
            State(delay_ms): State<u64>,
            AxPath(job_id): AxPath<String>,
        ) -> Json<sqt_types::JobStatusResponse> {
            tokio::time::sleep(Duration::from_millis(delay_ms)).await;
            Json(sqt_types::JobStatusResponse {
                job_id,
                use_case: WorkloadType::Regression,
                mode: sqt_types::MeasurementMode::default(),
                repetitions: 1,
                status: sqt_types::JobStatus::Complete,
                queue_position: None,
                created_at: "2026-01-01T00:00:00Z".to_string(),
                started_at: None,
                completed_at: Some("2026-01-01T00:00:01Z".to_string()),
                error: None,
                tags: None,
                hardware: None,
                metrics: JobMetrics::default(),
                output: None,
                asan_findings: None,
                profile: None,
                tool_errors: Vec::new(),
            })
        }

        let app = Router::new()
            .route("/api/v1/jobs", post(create))
            .route("/api/v1/jobs/{job_id}", get(status))
            .with_state(delay_ms);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        format!("http://{addr}")
    }

    /// Submit+poll `njobs` against a mock runner with `concurrency` permits and
    /// a `delay_ms` per-poll, returning the wall-clock time.
    async fn measure(njobs: usize, concurrency: usize, delay_ms: u64) -> Duration {
        let base = spawn_mock_runner(delay_ms).await;
        let client = crate::api::ApiClient::new(
            &base,
            None,
            crate::api::client::ClientOptions {
                retry_max: 2,
                retry_backoff_initial_secs: 0,
                poll_interval_initial_secs: 1,
                poll_interval_max_secs: 1,
                request_timeout_secs: 30,
                queue_timeout_secs: 3600,
                ..crate::api::client::ClientOptions::default()
            },
        )
        .expect("client builds");
        let semaphore = std::sync::Arc::new(tokio::sync::Semaphore::new(concurrency));
        let shutdown = tokio_util::sync::CancellationToken::new();

        let items: Vec<GroupItem> = (0..njobs)
            .map(|i| {
                let input = Some(spec_input(&format!("in-{i}")).wire);
                let request = sqt_types::JobRequest {
                    use_case: WorkloadType::Regression,
                    input: input.clone(),
                    repetitions: 1,
                    instrumentation: sqt_types::Instrumentation::default(),
                    mode: sqt_types::MeasurementMode::default(),
                    warmup_repetitions: None,
                    timeout_secs: Some(30),
                    tags: None,
                };
                ((WorkloadType::Regression, input, Measurement::default()), request, 30, Vec::new())
            })
            .collect();

        let start = std::time::Instant::now();
        let outcomes = submit_and_poll_all(&client, &semaphore, &shutdown, &shutdown, &items).await;
        let elapsed = start.elapsed();

        assert_eq!(outcomes.len(), njobs);
        assert!(outcomes.iter().all(|o| o.result.is_ok()), "every mock job should complete");
        elapsed
    }

    /// Verifies: SRS-FUNC-005, SRS-IF-002
    #[test]
    fn valgrind_job_repeats_the_primary_job_once_under_valgrind() {
        let primary = sqt_types::JobRequest {
            use_case: WorkloadType::Regression,
            input: Some(JobInput {
                encoding: sqt_types::InputEncoding::Utf8,
                data: "in.csv".into(),
            }),
            repetitions: 50,
            instrumentation: sqt_types::Instrumentation::None,
            mode: sqt_types::MeasurementMode::Latency,
            warmup_repetitions: Some(5),
            timeout_secs: Some(120),
            tags: None,
        };
        let leak = tooling_job_request(&primary, sqt_types::Instrumentation::Valgrind);
        assert_eq!(leak.instrumentation, sqt_types::Instrumentation::Valgrind);
        assert_eq!((leak.repetitions, leak.warmup_repetitions), (1, Some(0)));
        assert_eq!(leak.use_case, primary.use_case);
        assert_eq!(leak.input, primary.input);
        assert_eq!(leak.timeout_secs, primary.timeout_secs);
    }

    /// Verifies: SRS-PERF-002, SRS-IF-001
    #[test]
    fn jobs_in_flight_follow_what_the_runner_declares() {
        assert_eq!(jobs_in_flight(8, None), 8, "no declaration: the configured bound");
        assert_eq!(jobs_in_flight(8, Some(1)), 1, "a serial Runner gets one job at a time");
        assert_eq!(jobs_in_flight(2, Some(4)), 2, "never more than configured");
        // A declared 0 never reaches this function: the client refuses it as a
        // non-conformant /version response (SRS-IF-007). If it did, the
        // configured bound is the fallback.
        assert_eq!(jobs_in_flight(8, Some(0)), 8, "unreachable: 0 is refused earlier (SRS-IF-007)");
    }

    /// Verifies: SRS-PERF-001, SRS-PERF-002
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn concurrent_polling_beats_serialization() {
        let njobs = 5;
        let delay = 200;

        // Enough permits: all jobs poll concurrently -> ~one delay.
        let concurrent = measure(njobs, njobs, delay).await;
        // One permit: the semaphore must serialize jobs -> ~njobs delays.
        let serialized = measure(njobs, 1, delay).await;

        let sequential_bound = Duration::from_millis(delay * njobs as u64);
        assert!(
            concurrent < sequential_bound,
            "concurrent ({concurrent:?}) must beat the sequential bound ({sequential_bound:?})"
        );
        assert!(
            serialized >= Duration::from_millis(delay * (njobs as u64 - 1)),
            "semaphore(1) must hold a permit across each job's lifetime (SRS-PERF-002): {serialized:?}"
        );
        assert!(
            concurrent * 2 < serialized,
            "concurrency must materially beat serialization (SRS-PERF-001): \
             concurrent={concurrent:?} serialized={serialized:?}"
        );
    }
}
