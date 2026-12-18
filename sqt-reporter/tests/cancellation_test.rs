// SPDX-FileCopyrightText: 2026 Ateleris GmbH
// SPDX-License-Identifier: ESA-PL-permissive-2.4

//! Cancelling jobs on a second termination signal (SRS-OPS-008, #63): the
//! Orchestrator no longer abandons a job running on the Runner but cancels
//! it and waits for the Runner to acknowledge, and the specification is
//! reported as cancelled, not as a failure.

use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, Ordering},
};

use axum::{
    Json, Router,
    extract::Path,
    routing::{get, post},
};
use sqt_reporter::{api, config, evidence, orchestrator, report, specs};
use sqt_types::{
    DocsResponse, Instrumentation, JobAccepted, JobError, JobErrorCode, JobMetrics, JobRequest,
    JobStatus, JobStatusResponse, MeasurementMode, VersionResponse,
};
use tokio_util::sync::CancellationToken;

/// The instrumentations the mock Runner was asked to run, in submission order.
type Submitted = Arc<Mutex<Vec<Instrumentation>>>;

/// The wire name of an instrumentation, e.g. `none` for the primary job.
fn instrumentation_name(instrumentation: &Instrumentation) -> String {
    serde_json::to_value(instrumentation).unwrap().as_str().unwrap().to_owned()
}

/// The status of the one job: `running` until cancelled, then `cancelled`.
fn job_status(job_id: String, cancelled: bool) -> JobStatusResponse {
    JobStatusResponse {
        job_id,
        use_case: sqt_types::WorkloadType::Regression,
        mode: MeasurementMode::Latency,
        repetitions: 1,
        status: if cancelled { JobStatus::Cancelled } else { JobStatus::Running },
        queue_position: None,
        created_at: "2026-01-01T00:00:00Z".into(),
        started_at: Some("2026-01-01T00:00:01Z".into()),
        completed_at: cancelled.then(|| "2026-01-01T00:00:02Z".into()),
        error: cancelled.then(|| JobError::new(JobErrorCode::Cancelled, "cancelled while running")),
        tags: None,
        hardware: None,
        metrics: JobMetrics::default(),
        output: None,
        asan_findings: None,
        profile: None,
        tool_errors: Vec::new(),
    }
}

/// A mock Runner whose job runs until it is cancelled. The cancel request
/// answers 202 with the job still `running`, as for a job being stopped;
/// the next poll sees it `cancelled`.
async fn spawn_runner(cancel_requested: Arc<AtomicBool>) -> String {
    let polled = cancel_requested.clone();
    let app = Router::new()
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
            post(|| async {
                (
                    axum::http::StatusCode::ACCEPTED,
                    Json(JobAccepted {
                        job_id: "j1".into(),
                        status: sqt_types::AcceptedStatus::Accepted,
                        queue_position: 1,
                        created_at: "2026-01-01T00:00:00Z".into(),
                    }),
                )
            }),
        )
        .route(
            "/api/v1/jobs/{job_id}",
            get(move |Path(job_id): Path<String>| {
                let cancelled = polled.load(Ordering::SeqCst);
                async move { Json(job_status(job_id, cancelled)) }
            }),
        )
        .route(
            "/api/v1/jobs/{job_id}/cancel",
            post(move |Path(job_id): Path<String>| {
                cancel_requested.store(true, Ordering::SeqCst);
                // The job acknowledges its cancellation at once as `cancelled`,
                // so the settle path does not depend on the poll interval.
                async move { (axum::http::StatusCode::ACCEPTED, Json(job_status(job_id, true))) }
            }),
        );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    format!("http://{addr}")
}

const SPEC: &str = "requirement_uid: REQ-CANCEL\nuse_case: regression\nconstraints:\n  - metric: return_code\n    operator: eq\n    value: 0\n";

/// Verifies: SRS-OPS-008
#[tokio::test]
async fn a_second_signal_cancels_the_running_job_and_reports_it_cancelled() {
    let cancel_requested = Arc::new(AtomicBool::new(false));
    let url = spawn_runner(cancel_requested.clone()).await;
    let dir = tempfile::tempdir().unwrap();
    let spec = dir.path().join("spec.sqt.yaml");
    std::fs::write(&spec, SPEC).unwrap();
    let cfg_path = dir.path().join("sqt-reporter.yaml");
    std::fs::write(
        &cfg_path,
        format!(
            "project:\n  name: Cancel\n  version: \"1.0\"\ntest_specs:\n  files:\n    - \"{}\"\nrunner:\n  url: \"{url}\"\n  retry_max: 0\n  retry_backoff_initial_secs: 0\n  poll_interval_initial_secs: 1\n  poll_interval_max_secs: 1\nreport:\n  output_dir: \"{}\"\n",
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

    // Both signals arrive while the job runs.
    let (shutdown, abort) = (CancellationToken::new(), CancellationToken::new());
    let signals = {
        let (shutdown, abort) = (shutdown.clone(), abort.clone());
        tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_millis(300)).await;
            shutdown.cancel();
            abort.cancel();
        })
    };
    let (result, provenance) =
        orchestrator::run_with_abort(&loaded, &client, &cfg, shutdown, abort, &mut store)
            .await
            .unwrap();
    signals.await.unwrap();

    assert!(cancel_requested.load(Ordering::SeqCst), "the job was cancelled on the Runner");
    assert!(result.interrupted);
    let spec = &result.results[0];
    assert_eq!(
        spec.outcome,
        specs::OutcomeKind::Cancelled,
        "a cancelled job is CANCELLED, not an INFRA_ERROR and not a FAIL"
    );
    assert_eq!(spec.outcomes[0].evidence["error_code"], "CANCELLED");

    let report = report::Report::from_run_result(&result, provenance);
    // #119: a cancelled spec is counted apart from infrastructure errors.
    assert_eq!(report.summary.cancelled, 1, "counted as cancelled");
    assert_eq!(report.summary.infra_errors, 0, "not an infrastructure error");
    assert_eq!(report.summary.failed, 0, "not a qualification failure");
    assert!(
        !report.summary.is_gate_failure(true),
        "an interrupted run exits 2 (SRS-OPS-008), not 1"
    );
    let json = serde_json::to_value(&report).unwrap();
    assert_eq!(json["schema_version"], report::SCHEMA_VERSION);
    assert_eq!(json["results"][0]["outcome_kind"], "CANCELLED");
    assert_eq!(json["summary"]["cancelled"], 1);
    assert_eq!(json["summary"]["infra_errors"], 0);
    assert_eq!(json["summary"]["requirements_cancelled"], 1);
    assert_eq!(json["schema_version"], report::SCHEMA_VERSION);

    let text = report::render_terminal(&report, dir.path());
    let line = text.lines().find(|l| l.starts_with("REQ-CANCEL")).unwrap();
    assert!(line.ends_with("CANCELLED"), "{line}");
    assert!(
        text.contains("0/1 specs passed, 0 failed, 0 not supported, 1 cancelled, 0 infra errors"),
        "{text}"
    );
}

/// The status of the mock's primary job: `running` until `primary_done`, then
/// `complete` with return code 0, so a tooling job is started next.
fn tooling_job_status(job_id: String, primary_done: bool) -> JobStatusResponse {
    let primary = job_id == "none";
    let running = primary && !primary_done;
    JobStatusResponse {
        job_id,
        use_case: sqt_types::WorkloadType::Regression,
        mode: MeasurementMode::Latency,
        repetitions: 1,
        status: if running { JobStatus::Running } else { JobStatus::Complete },
        queue_position: None,
        created_at: "2026-01-01T00:00:00Z".into(),
        started_at: Some("2026-01-01T00:00:01Z".into()),
        completed_at: (!running).then(|| "2026-01-01T00:00:02Z".into()),
        error: None,
        tags: None,
        hardware: None,
        metrics: if primary && !running {
            JobMetrics { return_code: Some(0), ..Default::default() }
        } else {
            JobMetrics::default()
        },
        output: None,
        asan_findings: None,
        profile: None,
        tool_errors: Vec::new(),
    }
}

/// A mock Runner whose primary job runs until `primary_done` is set, then
/// completes with return code 0, so its Valgrind tooling job would be next.
async fn spawn_tooling_runner(submitted: Submitted, primary_done: Arc<AtomicBool>) -> String {
    let app = Router::new()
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
                async move {
                    let id = instrumentation_name(&request.instrumentation);
                    submitted.lock().unwrap().push(request.instrumentation.clone());
                    (
                        axum::http::StatusCode::ACCEPTED,
                        Json(JobAccepted {
                            job_id: id,
                            status: sqt_types::AcceptedStatus::Accepted,
                            queue_position: 1,
                            created_at: "2026-01-01T00:00:00Z".into(),
                        }),
                    )
                }
            }),
        )
        .route(
            "/api/v1/jobs/{job_id}",
            get(move |Path(job_id): Path<String>| {
                let done = primary_done.load(Ordering::SeqCst);
                async move { Json(tooling_job_status(job_id, done)) }
            }),
        );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    format!("http://{addr}")
}

const SKIP_SPEC: &str = "requirement_uid: REQ-SKIP\nuse_case: regression\nconstraints:\n  - metric: return_code\n    operator: eq\n    value: 0\n  - metric: memory.leaks_bytes\n    operator: lte\n    value: 0\n";

/// The primary job's status: complete at once with return code 0, so the spec's
/// Valgrind tooling job is submitted next.
fn primary_complete_status(job_id: String) -> JobStatusResponse {
    let mut s = job_status(job_id, false);
    s.status = JobStatus::Complete;
    s.completed_at = Some("2026-01-01T00:00:02Z".into());
    s.metrics = JobMetrics { return_code: Some(0), ..Default::default() };
    s
}

/// A mock Runner whose primary job completes at once with return code 0 and
/// whose Valgrind tooling job runs until it is cancelled, then reports
/// `cancelled`.
async fn spawn_tooling_cancel_runner(
    submitted: Submitted,
    cancel_requested: Arc<AtomicBool>,
) -> String {
    let polled = cancel_requested.clone();
    let app = Router::new()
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
                async move {
                    let id = instrumentation_name(&request.instrumentation);
                    submitted.lock().unwrap().push(request.instrumentation.clone());
                    (
                        axum::http::StatusCode::ACCEPTED,
                        Json(JobAccepted {
                            job_id: id,
                            status: sqt_types::AcceptedStatus::Accepted,
                            queue_position: 1,
                            created_at: "2026-01-01T00:00:00Z".into(),
                        }),
                    )
                }
            }),
        )
        .route(
            "/api/v1/jobs/{job_id}",
            get(move |Path(job_id): Path<String>| {
                let cancelled = polled.load(Ordering::SeqCst);
                async move {
                    if job_id == "none" {
                        Json(primary_complete_status(job_id))
                    } else {
                        Json(job_status(job_id, cancelled))
                    }
                }
            }),
        )
        .route(
            "/api/v1/jobs/{job_id}/cancel",
            post(move |Path(job_id): Path<String>| {
                cancel_requested.store(true, Ordering::SeqCst);
                async move { (axum::http::StatusCode::ACCEPTED, Json(job_status(job_id, true))) }
            }),
        );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    format!("http://{addr}")
}

/// Verifies: SRS-OPS-008, SRS-OPS-006
#[tokio::test]
async fn a_tooling_job_cancelled_on_a_second_signal_is_reported_cancelled() {
    // #119: a spec whose tooling job was cancelled is CANCELLED, not an
    // INFRA_ERROR that hides the cancellation among broken Runners.
    let submitted: Submitted = Arc::new(Mutex::new(Vec::new()));
    let cancel_requested = Arc::new(AtomicBool::new(false));
    let url = spawn_tooling_cancel_runner(submitted.clone(), cancel_requested.clone()).await;
    let dir = tempfile::tempdir().unwrap();
    let spec = dir.path().join("spec.sqt.yaml");
    std::fs::write(&spec, SKIP_SPEC).unwrap();
    let cfg_path = dir.path().join("sqt-reporter.yaml");
    std::fs::write(
        &cfg_path,
        format!(
            "project:\n  name: ToolingCancel\n  version: \"1.0\"\ntest_specs:\n  files:\n    - \"{}\"\nrunner:\n  url: \"{url}\"\n  retry_max: 0\n  retry_backoff_initial_secs: 0\n  poll_interval_initial_secs: 1\n  poll_interval_max_secs: 1\nreport:\n  output_dir: \"{}\"\n",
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

    // Both signals arrive once the Valgrind job has been submitted.
    let (shutdown, abort) = (CancellationToken::new(), CancellationToken::new());
    let signals = {
        let (shutdown, abort) = (shutdown.clone(), abort.clone());
        let submitted = submitted.clone();
        tokio::spawn(async move {
            loop {
                if submitted.lock().unwrap().contains(&Instrumentation::Valgrind) {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
            shutdown.cancel();
            abort.cancel();
        })
    };
    let (result, provenance) =
        orchestrator::run_with_abort(&loaded, &client, &cfg, shutdown, abort, &mut store)
            .await
            .unwrap();
    signals.await.unwrap();

    assert_eq!(
        submitted.lock().unwrap().clone(),
        [Instrumentation::None, Instrumentation::Valgrind],
        "the Valgrind job was submitted before the signal"
    );
    assert!(result.interrupted);
    let spec = &result.results[0];
    assert_eq!(
        spec.outcome,
        specs::OutcomeKind::Cancelled,
        "a cancelled tooling job cancels the spec, it is not an infrastructure error"
    );
    assert_eq!(spec.outcomes[0].evidence["error_code"], "CANCELLED");

    let report = report::Report::from_run_result(&result, provenance);
    assert_eq!(report.summary.cancelled, 1);
    assert_eq!(report.summary.infra_errors, 0);
}

/// Verifies: SRS-OPS-008
#[tokio::test]
async fn a_tooling_job_skipped_by_a_shutdown_is_reported_as_interrupted() {
    // #118: after the first termination signal the primary job is awaited to
    // completion, but a tooling job not yet submitted is not started. That is
    // an interrupted run, reported BLOCKED (RUN_ABORTED), not a TRANSPORT_ERROR.
    let submitted: Submitted = Arc::new(Mutex::new(Vec::new()));
    let primary_done = Arc::new(AtomicBool::new(false));
    let url = spawn_tooling_runner(submitted.clone(), primary_done.clone()).await;
    let dir = tempfile::tempdir().unwrap();
    let spec = dir.path().join("spec.sqt.yaml");
    std::fs::write(&spec, SKIP_SPEC).unwrap();
    let cfg_path = dir.path().join("sqt-reporter.yaml");
    std::fs::write(
        &cfg_path,
        format!(
            "project:\n  name: Skip\n  version: \"1.0\"\ntest_specs:\n  files:\n    - \"{}\"\nrunner:\n  url: \"{url}\"\n  retry_max: 0\n  retry_backoff_initial_secs: 0\n  poll_interval_initial_secs: 1\n  poll_interval_max_secs: 1\nreport:\n  output_dir: \"{}\"\n",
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

    // The first signal arrives while the primary job runs; the primary job is
    // then allowed to finish, so its Valgrind job would be submitted next.
    let (shutdown, abort) = (CancellationToken::new(), CancellationToken::new());
    let signals = {
        let (shutdown, primary_done) = (shutdown.clone(), primary_done.clone());
        tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_millis(400)).await;
            shutdown.cancel();
            primary_done.store(true, Ordering::SeqCst);
        })
    };
    let (result, provenance) =
        orchestrator::run_with_abort(&loaded, &client, &cfg, shutdown, abort, &mut store)
            .await
            .unwrap();
    signals.await.unwrap();

    let submitted = submitted.lock().unwrap().clone();
    assert_eq!(
        submitted,
        [Instrumentation::None],
        "after the signal no Valgrind job may be submitted"
    );
    assert!(result.interrupted);
    let spec = &result.results[0];
    assert_eq!(spec.outcome, specs::OutcomeKind::InfraError, "no result, not a FAIL");
    assert_eq!(spec.outcomes[0].evidence["error_code"], "RUN_ABORTED");

    let report = report::Report::from_run_result(&result, provenance);
    let text = report::render_terminal(&report, dir.path());
    let line = text.lines().find(|l| l.starts_with("REQ-SKIP")).unwrap();
    assert!(line.ends_with("BLOCKED"), "{line}");
    assert!(!text.contains("TRANSPORT_ERROR"), "not a transport error: {text}");
}

/// A mock Runner whose job reports `cancelled` at once, as when the Runner's
/// operator or another client cancels it: no signal from the Reporter.
async fn spawn_cancelled_runner() -> String {
    let app = Router::new()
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
            post(|| async {
                (
                    axum::http::StatusCode::ACCEPTED,
                    Json(JobAccepted {
                        job_id: "j1".into(),
                        status: sqt_types::AcceptedStatus::Accepted,
                        queue_position: 1,
                        created_at: "2026-01-01T00:00:00Z".into(),
                    }),
                )
            }),
        )
        .route(
            "/api/v1/jobs/{job_id}",
            get(|Path(job_id): Path<String>| async move { Json(job_status(job_id, true)) }),
        );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    format!("http://{addr}")
}

/// Verifies: SRS-OPS-001, SRS-OPS-008
#[tokio::test]
async fn a_runner_side_cancellation_without_a_signal_fails_the_gate() {
    // #154: the Runner cancels the job on its own (its operator, another
    // client, its queue timeout). Without a signal the run is not interrupted
    // and exits 0 today; it must fail the gate (exit 1) because the
    // requirement was not verified.
    let url = spawn_cancelled_runner().await;
    let dir = tempfile::tempdir().unwrap();
    let spec = dir.path().join("spec.sqt.yaml");
    std::fs::write(&spec, SPEC).unwrap();
    let cfg_path = dir.path().join("sqt-reporter.yaml");
    std::fs::write(
        &cfg_path,
        format!(
            "project:\n  name: RunnerCancel\n  version: \"1.0\"\ntest_specs:\n  files:\n    - \"{}\"\nrunner:\n  url: \"{url}\"\n  retry_max: 0\n  retry_backoff_initial_secs: 0\n  poll_interval_initial_secs: 1\n  poll_interval_max_secs: 1\nreport:\n  output_dir: \"{}\"\n",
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

    let (result, provenance) = orchestrator::run_with_abort(
        &loaded,
        &client,
        &cfg,
        CancellationToken::new(),
        CancellationToken::new(),
        &mut store,
    )
    .await
    .unwrap();

    assert!(!result.interrupted, "no signal arrived, so the run was not interrupted");
    assert_eq!(result.results[0].outcome, specs::OutcomeKind::Cancelled);
    let report = report::Report::from_run_result(&result, provenance);
    assert_eq!(report.summary.cancelled, 1);
    assert_eq!(report.summary.infra_errors, 0);
    assert!(
        report.summary.is_gate_failure(false),
        "a runner-side cancellation without a signal fails the gate"
    );
    assert_eq!(report::exit_code(false, &report.summary), 1);
    assert_eq!(report::exit_code(true, &report.summary), 2);
}

/// A mock Runner whose submission takes a moment, then accepts the job; the
/// cancel request records itself and acknowledges `cancelled`.
async fn spawn_slow_submit_runner(
    submit_started: Arc<AtomicBool>,
    cancel_requested: Arc<AtomicBool>,
) -> String {
    let polled = cancel_requested.clone();
    let app = Router::new()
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
            post(move || {
                let submit_started = submit_started.clone();
                async move {
                    submit_started.store(true, Ordering::SeqCst);
                    tokio::time::sleep(std::time::Duration::from_millis(200)).await;
                    (
                        axum::http::StatusCode::ACCEPTED,
                        Json(JobAccepted {
                            job_id: "j1".into(),
                            status: sqt_types::AcceptedStatus::Accepted,
                            queue_position: 1,
                            created_at: "2026-01-01T00:00:00Z".into(),
                        }),
                    )
                }
            }),
        )
        .route(
            "/api/v1/jobs/{job_id}",
            get(move |Path(job_id): Path<String>| {
                let cancelled = polled.load(Ordering::SeqCst);
                async move { Json(job_status(job_id, cancelled)) }
            }),
        )
        .route(
            "/api/v1/jobs/{job_id}/cancel",
            post(move |Path(job_id): Path<String>| {
                cancel_requested.store(true, Ordering::SeqCst);
                async move { (axum::http::StatusCode::ACCEPTED, Json(job_status(job_id, true))) }
            }),
        );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    format!("http://{addr}")
}

/// Verifies: SRS-OPS-008
#[tokio::test]
async fn a_submit_in_flight_during_the_first_signal_is_cancelled_on_arrival() {
    // #154: a signal that arrives while a submission is in flight must not
    // leave a job running on the Runner: once the Runner accepts it, the job
    // is cancelled and reported CANCELLED.
    let submit_started = Arc::new(AtomicBool::new(false));
    let cancel_requested = Arc::new(AtomicBool::new(false));
    let url = spawn_slow_submit_runner(submit_started.clone(), cancel_requested.clone()).await;
    let dir = tempfile::tempdir().unwrap();
    let spec = dir.path().join("spec.sqt.yaml");
    std::fs::write(&spec, SPEC).unwrap();
    let cfg_path = dir.path().join("sqt-reporter.yaml");
    std::fs::write(
        &cfg_path,
        format!(
            "project:\n  name: SubmitSignal\n  version: \"1.0\"\ntest_specs:\n  files:\n    - \"{}\"\nrunner:\n  url: \"{url}\"\n  retry_max: 0\n  retry_backoff_initial_secs: 0\n  poll_interval_initial_secs: 1\n  poll_interval_max_secs: 1\nreport:\n  output_dir: \"{}\"\n",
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

    let shutdown = CancellationToken::new();
    let signaller = {
        let shutdown = shutdown.clone();
        let submit_started = submit_started.clone();
        tokio::spawn(async move {
            while !submit_started.load(Ordering::SeqCst) {
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            }
            shutdown.cancel();
        })
    };
    let (result, _) = orchestrator::run_with_abort(
        &loaded,
        &client,
        &cfg,
        shutdown,
        CancellationToken::new(),
        &mut store,
    )
    .await
    .unwrap();
    signaller.await.unwrap();

    assert!(
        cancel_requested.load(Ordering::SeqCst),
        "the job accepted while the run was interrupted is cancelled on the Runner"
    );
    assert!(result.interrupted);
    let spec = &result.results[0];
    assert_eq!(spec.outcome, specs::OutcomeKind::Cancelled);
    assert_eq!(spec.outcomes[0].evidence["error_code"], "CANCELLED");
    assert!(
        spec.outcomes[0].message.contains("while the run was interrupted"),
        "{}",
        spec.outcomes[0].message
    );
}
