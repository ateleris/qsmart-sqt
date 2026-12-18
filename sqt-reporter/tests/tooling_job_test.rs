// SPDX-FileCopyrightText: 2026 Ateleris GmbH
// SPDX-License-Identifier: ESA-PL-permissive-2.4

//! Tooling jobs against a mock Runner (#90, #103): a specification with a
//! constraint on a metric only an instrumented job reports (leaks, `asan`
//! errors, coverage), or that requests an instrumentation for its evidence,
//! gets a job with that instrumentation, submitted only after its primary job
//! ran successfully, and the constraint is evaluated on that job alone. An
//! instrumentation the Runner refuses makes the specification `NOT_SUPPORTED`.
//! Also a job that times out on the Runner (#68), which is a failed outcome,
//! not an infrastructure error.

use std::sync::{Arc, Mutex};

use axum::{
    Json, Router,
    extract::Path,
    http::StatusCode,
    response::{IntoResponse, Response},
    routing::{get, post},
};
use sqt_reporter::{api, config, evidence, orchestrator, specs};
use sqt_types::{
    DocsResponse, Instrumentation, JobAccepted, JobMetrics, JobRequest, JobStatus,
    JobStatusResponse, MeasurementMode, VersionResponse,
};
use tokio_util::sync::CancellationToken;

/// The requests the mock Runner received, in submission order.
type Submitted = Arc<Mutex<Vec<JobRequest>>>;

/// How the mock Runner answers.
#[derive(Clone, Copy)]
#[expect(clippy::struct_excessive_bools, reason = "the mock's switches are independent behaviours")]
struct Behaviour {
    /// Return code of the primary job.
    primary_return_code: i64,
    /// The Valgrind job ends as `failed` instead of `complete`.
    valgrind_fails: bool,
    /// `memory.leaks_bytes` reported by the Valgrind job.
    leaked_bytes: i64,
    /// The Valgrind job completes with a `tool_errors` entry and null metric.
    valgrind_tool_error: bool,
    /// The primary job ends as `timed_out`.
    primary_times_out: bool,
    /// The Valgrind job ends as `timed_out`.
    valgrind_times_out: bool,
    /// Instrumentations the Runner refuses at submission (400).
    refused: &'static [Instrumentation],
    /// `memory.asan_errors` reported by the `asan` job.
    asan_errors: i64,
    /// `coverage.line_pct` reported by the coverage job.
    coverage_pct: f64,
}

const OK: Behaviour = Behaviour {
    primary_return_code: 0,
    valgrind_fails: false,
    leaked_bytes: 0,
    valgrind_tool_error: false,
    primary_times_out: false,
    valgrind_times_out: false,
    refused: &[],
    asan_errors: 0,
    coverage_pct: 90.0,
};

/// A mock Runner. The job id is the request's instrumentation (`none` for
/// the primary job). The primary job reports 999 leaked bytes, so a test can
/// tell which job a leak figure came from (a real Runner reports null there).
async fn spawn_runner(submitted: Submitted, behaviour: Behaviour) -> String {
    let app =
        Router::new()
            .route(
                "/api/v1/version",
                get(|| async {
                    Json(VersionResponse {
                        api_version: "3.0".into(),
                        runner_version: "0.1.0-test".into(),
                        target_id: "test-x86".into(),
                        os: "linux".into(),
                        toolchain_versions: std::collections::HashMap::new(),
                        max_concurrent_jobs: Some(1),
                        max_input_bytes: 64 * 1024 * 1024,
                    })
                }),
            )
            .route(
                "/api/v1/docs",
                get(|| async { Json(DocsResponse { documents: vec![], attachments: vec![] }) }),
            )
            .route(
                "/api/v1/jobs",
                post(move |Json(request): Json<JobRequest>| {
                    let submitted = submitted.clone();
                    async move { submit(&submitted, request, behaviour) }
                }),
            )
            .route(
                "/api/v1/jobs/{job_id}",
                get(move |Path(job_id): Path<String>| async move {
                    Json(job_status(job_id, behaviour))
                }),
            );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    format!("http://{addr}")
}

/// The mock's answer to a submission: 400 for a refused instrumentation, as
/// the reference Runner answers one it cannot provide.
fn submit(submitted: &Submitted, request: JobRequest, behaviour: Behaviour) -> Response {
    let id = serde_json::to_value(&request.instrumentation).unwrap().as_str().unwrap().to_owned();
    let refused = behaviour.refused.contains(&request.instrumentation);
    submitted.lock().unwrap().push(request);
    if refused {
        let body = sqt_types::ErrorResponse {
            error: sqt_types::ApiError {
                code: sqt_types::ErrorCode::ValidationError,
                message: format!("instrumentation '{id}' is not available"),
                details: Some(
                    serde_json::from_str(&format!(r#"{{"instrumentation":"{id}"}}"#)).unwrap(),
                ),
                timestamp: "2026-01-01T00:00:00Z".into(),
            },
        };
        return (StatusCode::BAD_REQUEST, Json(body)).into_response();
    }
    Json(JobAccepted {
        job_id: id,
        status: sqt_types::AcceptedStatus::Accepted,
        queue_position: 1,
        created_at: "2026-01-01T00:00:00Z".into(),
    })
    .into_response()
}

/// The mock's answer for `job_id`, after `behaviour`.
fn job_status(job_id: String, behaviour: Behaviour) -> JobStatusResponse {
    let valgrind = job_id == "valgrind";
    let failed = valgrind && behaviour.valgrind_fails;
    let timed_out =
        if valgrind { behaviour.valgrind_times_out } else { behaviour.primary_times_out };
    let status = if failed {
        JobStatus::Failed
    } else if timed_out {
        JobStatus::TimedOut
    } else {
        JobStatus::Complete
    };
    let tool_errors = if valgrind && behaviour.valgrind_tool_error {
        vec![sqt_types::ToolError {
            tool: "valgrind".to_string(),
            reason: "valgrind: failed to read XML output".to_string(),
        }]
    } else {
        Vec::new()
    };
    let metrics = if valgrind {
        JobMetrics {
            return_code: Some(0),
            memory_leaks_bytes: if behaviour.valgrind_tool_error {
                None
            } else {
                Some(behaviour.leaked_bytes)
            },
            ..Default::default()
        }
    } else if job_id == "asan" {
        JobMetrics {
            return_code: Some(0),
            memory_asan_errors: Some(behaviour.asan_errors),
            ..Default::default()
        }
    } else if job_id == "coverage" {
        JobMetrics {
            return_code: Some(0),
            coverage_line_pct: Some(behaviour.coverage_pct),
            ..Default::default()
        }
    } else if job_id == "gprof" {
        JobMetrics { return_code: Some(0), ..Default::default() }
    } else {
        JobMetrics {
            return_code: Some(behaviour.primary_return_code),
            memory_leaks_bytes: Some(999),
            ..Default::default()
        }
    };
    JobStatusResponse {
        job_id,
        use_case: sqt_types::WorkloadType::Regression,
        mode: MeasurementMode::Latency,
        repetitions: 1,
        status: status.clone(),
        queue_position: None,
        created_at: "2026-01-01T00:00:00Z".into(),
        started_at: Some("2026-01-01T00:00:01Z".into()),
        completed_at: Some("2026-01-01T00:00:02Z".into()),
        error: match status {
            JobStatus::Failed => {
                let mut error = sqt_types::JobError::new(
                    sqt_types::JobErrorCode::InfrastructureError,
                    "valgrind container exited unexpectedly",
                );
                error.details = Some(serde_json::from_str(r#"{"stage":"valgrind"}"#).unwrap());
                Some(error)
            }
            JobStatus::TimedOut => Some(sqt_types::JobError::new(
                sqt_types::JobErrorCode::Timeout,
                "timeout of 30s exceeded during measured run 1 of 1",
            )),
            _ => None,
        },
        tags: None,
        hardware: None,
        metrics: if status == JobStatus::Complete { metrics } else { JobMetrics::default() },
        output: None,
        asan_findings: None,
        profile: None,
        tool_errors,
    }
}

/// Load `spec_yaml` with a config pointing at `url`, run the session and
/// return the one spec result.
async fn run(url: &str, spec_yaml: &str) -> specs::SpecResult {
    let dir = tempfile::tempdir().unwrap();
    let spec = dir.path().join("spec.sqt.yaml");
    std::fs::write(&spec, spec_yaml).unwrap();
    let cfg_path = dir.path().join("sqt-reporter.yaml");
    std::fs::write(
        &cfg_path,
        format!(
            "project:\n  name: Leaks\n  version: \"1.0\"\ntest_specs:\n  files:\n    - \"{}\"\nrunner:\n  url: \"{url}\"\n  retry_max: 0\n  retry_backoff_initial_secs: 0\nreport:\n  output_dir: \"{}\"\n",
            spec.display(),
            dir.path().join("out").display()
        ),
    )
    .unwrap();
    let cfg = config::load_config(&cfg_path).unwrap();
    let loaded = specs::loader::load_specs(
        &cfg.test_specs.files,
        cfg.runner.job_timeout_secs,
        cfg.runner.job_safety_timeout_secs,
    )
    .unwrap();
    let client = api::ApiClient::new(&cfg.runner.url, None, (&cfg.runner).into()).unwrap();
    let mut store =
        evidence::EvidenceStore::new(evidence::RunDir::create(dir.path()).unwrap()).unwrap();
    let (mut result, _) =
        orchestrator::run(&loaded, &client, &cfg, CancellationToken::new(), &mut store)
            .await
            .unwrap();
    assert_eq!(result.results.len(), 1);
    result.results.remove(0)
}

const LEAK_SPEC: &str = "requirement_uid: REQ-LEAK\nuse_case: regression\nconstraints:\n  - metric: return_code\n    operator: eq\n    value: 0\n  - metric: memory.leaks_bytes\n    operator: lte\n    value: 0\n";

const NO_LEAK_SPEC: &str = "requirement_uid: REQ-RC\nuse_case: regression\nconstraints:\n  - metric: return_code\n    operator: eq\n    value: 0\n";

/// The outcome of the leak constraint: the second constraint of `LEAK_SPEC`.
fn leak_outcome(result: &specs::SpecResult) -> &sqt_reporter::constraint::ConstraintOutcome {
    &result.outcomes[1]
}

fn instrumentations(submitted: &Submitted) -> Vec<Instrumentation> {
    submitted.lock().unwrap().iter().map(|r| r.instrumentation.clone()).collect()
}

/// Verifies: SRS-FUNC-005, SRS-IF-002
#[tokio::test]
async fn leak_constraint_is_evaluated_on_a_valgrind_job_after_the_primary_job() {
    let submitted = Submitted::default();
    let url = spawn_runner(submitted.clone(), OK).await;

    let result = run(&url, LEAK_SPEC).await;

    assert_eq!(
        instrumentations(&submitted),
        [Instrumentation::None, Instrumentation::Valgrind],
        "the primary job first, then the Valgrind job"
    );
    let valgrind = &submitted.lock().unwrap()[1];
    assert_eq!((valgrind.repetitions, valgrind.warmup_repetitions), (1, Some(0)));

    assert_eq!(result.outcome, specs::OutcomeKind::Pass, "{:?}", result.outcomes);
    let leak = leak_outcome(&result);
    assert!(leak.actual.abs() < f64::EPSILON, "the figure comes from the Valgrind job, not 999");
    assert_eq!(leak.evidence["job_id"], "valgrind");
    assert_eq!(result.evidence.len(), 2, "both jobs' responses are evidence");
}

/// Verifies: SRS-FUNC-005, SRS-FUNC-007
#[tokio::test]
async fn leaks_found_by_the_valgrind_job_fail_the_constraint() {
    let submitted = Submitted::default();
    let url = spawn_runner(submitted.clone(), Behaviour { leaked_bytes: 64, ..OK }).await;

    let result = run(&url, LEAK_SPEC).await;

    assert_eq!(result.outcome, specs::OutcomeKind::Fail);
    let leak = leak_outcome(&result);
    assert!(!leak.passed);
    assert!((leak.actual - 64.0).abs() < f64::EPSILON, "{}", leak.actual);
}

/// Verifies: SRS-FUNC-005
#[tokio::test]
async fn no_valgrind_job_after_a_primary_job_that_did_not_succeed() {
    let submitted = Submitted::default();
    let url = spawn_runner(submitted.clone(), Behaviour { primary_return_code: 1, ..OK }).await;

    let result = run(&url, LEAK_SPEC).await;

    assert_eq!(instrumentations(&submitted), [Instrumentation::None], "no Valgrind job");
    assert_eq!(result.outcome, specs::OutcomeKind::Fail);
    let leak = leak_outcome(&result);
    assert!(!leak.passed);
    assert!(leak.message.contains("not measured"), "{}", leak.message);
}

/// Verifies: SRS-OPS-006, SRS-REL-003
#[tokio::test]
async fn a_failed_valgrind_job_is_an_infrastructure_error() {
    let submitted = Submitted::default();
    let url = spawn_runner(submitted.clone(), Behaviour { valgrind_fails: true, ..OK }).await;

    let result = run(&url, LEAK_SPEC).await;

    assert_eq!(result.outcome, specs::OutcomeKind::InfraError);
}

/// A broken measurement tool completes the tooling job with a null metric and
/// a `tool_errors` entry (#160): the constraint on it fails naming the tool
/// and reason (SRS-REL-002), and the spec carries the tool error for the
/// report.
/// Verifies: SRS-REL-002, SRS-REL-003
#[tokio::test]
async fn a_valgrind_tool_error_fails_the_leak_constraint_naming_tool_and_reason() {
    let submitted = Submitted::default();
    let url = spawn_runner(submitted.clone(), Behaviour { valgrind_tool_error: true, ..OK }).await;

    let result = run(&url, LEAK_SPEC).await;

    assert_eq!(result.outcome, specs::OutcomeKind::Fail);
    let leak = leak_outcome(&result);
    assert!(!leak.passed);
    assert!(leak.message.contains("valgrind"), "names the tool: {}", leak.message);
    assert!(
        leak.message.contains("failed to read XML output"),
        "names the reason: {}",
        leak.message
    );
    assert_eq!(result.tool_errors.len(), 1);
    assert_eq!(result.tool_errors[0].tool, "valgrind");
    assert!(result.tool_errors[0].reason.contains("failed to read XML output"));

    // A spec that only requested the instrumentation cannot get its evidence
    // either: it fails, naming the tool and reason.
    let requested = run(
        &url,
        "requirement_uid: REQ-VG\nuse_case: regression\ninstrumentation:\n  - valgrind\n\
         constraints:\n  - metric: return_code\n    operator: eq\n    value: 0\n",
    )
    .await;
    assert_eq!(requested.outcome, specs::OutcomeKind::Fail);
    assert!(
        requested
            .outcomes
            .iter()
            .any(|o| o.message.contains("valgrind")
                && o.message.contains("failed to read XML output")),
        "{:?}",
        requested.outcomes.iter().map(|o| &o.message).collect::<Vec<_>>()
    );
}

/// Verifies: SRS-FUNC-005
#[tokio::test]
async fn spec_without_a_leak_constraint_gets_no_valgrind_job() {
    let submitted = Submitted::default();
    let url = spawn_runner(submitted.clone(), OK).await;

    let result = run(&url, NO_LEAK_SPEC).await;

    assert_eq!(instrumentations(&submitted), [Instrumentation::None]);
    assert_eq!(result.outcome, specs::OutcomeKind::Pass);
}

/// Verifies: SRS-PERF-004, SRS-OPS-006
#[tokio::test]
async fn a_job_that_timed_out_fails_its_constraints_and_is_no_infra_error() {
    let submitted = Submitted::default();
    let url = spawn_runner(submitted.clone(), Behaviour { primary_times_out: true, ..OK }).await;

    let result = run(&url, LEAK_SPEC).await;

    assert_eq!(result.outcome, specs::OutcomeKind::Fail, "a qualification outcome (#68)");
    assert_eq!(
        instrumentations(&submitted),
        [Instrumentation::None],
        "no Valgrind job after a primary job that timed out"
    );
    let rc = &result.outcomes[0];
    assert!(!rc.passed);
    assert!(rc.message.contains("timed out on the Runner"), "{}", rc.message);
    assert!(rc.message.contains("timeout of 30s exceeded"), "the Runner's error: {}", rc.message);
    assert!(!leak_outcome(&result).passed);
}

/// Verifies: SRS-PERF-004, SRS-OPS-006
#[tokio::test]
async fn a_valgrind_job_that_timed_out_fails_the_leak_constraint() {
    let submitted = Submitted::default();
    let url = spawn_runner(submitted.clone(), Behaviour { valgrind_times_out: true, ..OK }).await;

    let result = run(&url, LEAK_SPEC).await;

    assert_eq!(result.outcome, specs::OutcomeKind::Fail);
    assert!(result.outcomes[0].passed, "the primary job's return code is still evaluated");
    let leak = leak_outcome(&result);
    assert!(leak.message.contains("Valgrind job timed out"), "{}", leak.message);
}

/// A spec with an `asan` and a coverage constraint that also requests a gprof
/// profile for its evidence.
const TOOLING_SPEC: &str = "requirement_uid: REQ-TOOLS\nuse_case: regression\ninstrumentation:\n  - gprof\nconstraints:\n  - metric: return_code\n    operator: eq\n    value: 0\n  - metric: memory.asan_errors\n    operator: lte\n    value: 0\n  - metric: coverage.line_pct\n    operator: gte\n    value: 80\n";

/// Verifies: SRS-FUNC-005, SRS-IF-002
#[tokio::test]
async fn every_instrumentation_a_spec_needs_runs_as_a_tooling_job() {
    let submitted = Submitted::default();
    let url = spawn_runner(submitted.clone(), OK).await;

    let result = run(&url, TOOLING_SPEC).await;

    assert_eq!(
        instrumentations(&submitted),
        [
            Instrumentation::None,
            Instrumentation::Asan,
            Instrumentation::Gprof,
            Instrumentation::Coverage
        ],
        "the primary job first, then one job per instrumentation"
    );
    assert_eq!(result.outcome, specs::OutcomeKind::Pass, "{:?}", result.outcomes);
    assert_eq!(result.outcomes.len(), 4, "three constraints and the requested gprof profile");
    assert_eq!(result.outcomes[1].evidence["job_id"], "asan");
    assert!((result.outcomes[2].actual - 90.0).abs() < f64::EPSILON);
    assert_eq!(result.outcomes[2].evidence["job_id"], "coverage");
    assert!(result.outcomes[3].passed, "{}", result.outcomes[3].message);
    assert_eq!(result.evidence.len(), 4, "every job's response is evidence");
}

/// Verifies: SRS-REL-003
#[tokio::test]
async fn a_refusal_keeps_the_runners_code_message_and_details() {
    // #117: the NOT_SUPPORTED outcome must carry the Runner's whole
    // `ErrorResponse`, not only its message.
    let submitted = Submitted::default();
    let refused = &[Instrumentation::Asan];
    let url = spawn_runner(submitted.clone(), Behaviour { refused, ..OK }).await;

    let result = run(&url, TOOLING_SPEC).await;

    assert_eq!(result.outcome, specs::OutcomeKind::NotSupported, "{:?}", result.outcomes);
    let asan = &result.outcomes[1];
    assert!(asan.is_not_supported(), "{}", asan.message);
    assert_eq!(asan.evidence["outcome"], "NOT_SUPPORTED");
    assert_eq!(asan.evidence["error_code"], "VALIDATION_ERROR");
    assert_eq!(asan.evidence["error_message"], "instrumentation 'asan' is not available");
    assert_eq!(asan.evidence["error_details"], r#"{"instrumentation":"asan"}"#);
}

/// Verifies: SRS-REL-002, SRS-OPS-001, SRS-FUNC-007
#[tokio::test]
async fn an_instrumentation_the_runner_refuses_is_not_supported() {
    let submitted = Submitted::default();
    let refused = &[Instrumentation::Asan, Instrumentation::Gprof];
    let url = spawn_runner(submitted.clone(), Behaviour { refused, ..OK }).await;

    let result = run(&url, TOOLING_SPEC).await;

    assert_eq!(result.outcome, specs::OutcomeKind::NotSupported, "{:?}", result.outcomes);
    assert!(result.outcomes[1].is_not_supported(), "{}", result.outcomes[1].message);
    assert!(result.outcomes[3].is_not_supported(), "{}", result.outcomes[3].message);
    assert!(result.outcomes[2].passed, "coverage is still measured");
    assert!(result.outcomes[0].passed);
}

/// Verifies: SRS-FUNC-007
#[tokio::test]
async fn a_failed_constraint_outranks_an_unsupported_instrumentation() {
    let submitted = Submitted::default();
    let behaviour = Behaviour { refused: &[Instrumentation::Asan], coverage_pct: 50.0, ..OK };
    let url = spawn_runner(submitted.clone(), behaviour).await;

    let result = run(&url, TOOLING_SPEC).await;

    assert_eq!(result.outcome, specs::OutcomeKind::Fail);
    assert!(result.outcomes[1].is_not_supported());
    assert!(!result.outcomes[2].passed);
}

/// Verifies: SRS-FUNC-007
#[tokio::test]
async fn asan_errors_found_by_the_asan_job_fail_the_constraint() {
    let submitted = Submitted::default();
    let url = spawn_runner(submitted.clone(), Behaviour { asan_errors: 2, ..OK }).await;

    let result = run(&url, TOOLING_SPEC).await;

    assert_eq!(result.outcome, specs::OutcomeKind::Fail);
    assert!((result.outcomes[1].actual - 2.0).abs() < f64::EPSILON);
}
