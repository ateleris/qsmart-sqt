// SPDX-FileCopyrightText: 2026 Ateleris GmbH
// SPDX-License-Identifier: ESA-PL-permissive-2.4

//! Job polling and cancellation robustness (#154): the Runner's error code on
//! a poll failure is preserved and the job is cancelled instead of left
//! behind (SRS-REL-003, SRS-OPS-008); a response for another job is refused
//! (SRS-IF-007); `cancel_and_settle` is bounded by `within`, HTTP calls
//! included, without depending on a fixed poll interval (SRS-OPS-008).

use std::{
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::{Duration, Instant},
};

use axum::{
    Json, Router,
    extract::Path,
    routing::{get, post},
};
use sqt_reporter::{api, config, evidence, orchestrator, specs};
use sqt_types::{
    DocsResponse, JobAccepted, JobError, JobErrorCode, JobMetrics, JobStatus, JobStatusResponse,
    MeasurementMode, VersionResponse,
};
use tokio_util::sync::CancellationToken;

fn job_status(job_id: &str, status: JobStatus) -> JobStatusResponse {
    let cancelled = status == JobStatus::Cancelled;
    let terminal = status.is_terminal();
    JobStatusResponse {
        job_id: job_id.to_owned(),
        use_case: sqt_types::WorkloadType::Regression,
        mode: MeasurementMode::Latency,
        repetitions: 1,
        status,
        queue_position: None,
        created_at: "2026-01-01T00:00:00Z".into(),
        started_at: Some("2026-01-01T00:00:01Z".into()),
        completed_at: terminal.then(|| "2026-01-01T00:00:02Z".into()),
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

fn version() -> VersionResponse {
    VersionResponse {
        api_version: "3.0".into(),
        runner_version: "0.1.0-test".into(),
        target_id: "test-x86".into(),
        os: "linux".into(),
        toolchain_versions: std::collections::HashMap::new(),
        max_concurrent_jobs: Some(1),
        max_input_bytes: 64 * 1024 * 1024,
    }
}

/// A mock Runner whose status poll answers 500 `INTERNAL_ERROR`, and whose
/// cancel request records itself and acknowledges `cancelled`.
async fn spawn_poll_error_runner(cancels: Arc<AtomicUsize>) -> String {
    let app = Router::new()
        .route("/api/v1/version", get(|| async { Json(version()) }))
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
            get(|| async {
                (
                    axum::http::StatusCode::INTERNAL_SERVER_ERROR,
                    r#"{"error":{"code":"INTERNAL_ERROR","message":"job store unusable","timestamp":"2026-01-01T00:00:00Z"}}"#,
                )
            }),
        )
        .route(
            "/api/v1/jobs/{job_id}/cancel",
            post(move |Path(job_id): Path<String>| {
                cancels.fetch_add(1, Ordering::SeqCst);
                async move {
                    (
                        axum::http::StatusCode::ACCEPTED,
                        Json(job_status(&job_id, JobStatus::Cancelled)),
                    )
                }
            }),
        );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    format!("http://{addr}")
}

const SPEC: &str = "requirement_uid: REQ-POLL\nuse_case: regression\nconstraints:\n  - metric: return_code\n    operator: eq\n    value: 0\n";

/// Verifies: SRS-REL-003, SRS-OPS-008
#[tokio::test]
async fn a_poll_failure_keeps_the_runners_error_code_and_cancels_the_job() {
    // #154: the poll error used to be flattened to TRANSPORT_ERROR and the
    // job was abandoned on the Runner. It is now cancelled, and the Runner's
    // own code (INTERNAL_ERROR) survives in the evidence.
    let cancels = Arc::new(AtomicUsize::new(0));
    let url = spawn_poll_error_runner(cancels.clone()).await;
    let dir = tempfile::tempdir().unwrap();
    let spec = dir.path().join("spec.sqt.yaml");
    std::fs::write(&spec, SPEC).unwrap();
    let cfg_path = dir.path().join("sqt-reporter.yaml");
    std::fs::write(
        &cfg_path,
        format!(
            "project:\n  name: PollError\n  version: \"1.0\"\ntest_specs:\n  files:\n    - \"{}\"\nrunner:\n  url: \"{url}\"\n  retry_max: 0\n  retry_backoff_initial_secs: 0\n  poll_interval_initial_secs: 1\n  poll_interval_max_secs: 1\nreport:\n  output_dir: \"{}\"\n",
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

    let (result, _) =
        orchestrator::run(&loaded, &client, &cfg, CancellationToken::new(), &mut store)
            .await
            .unwrap();

    assert_eq!(cancels.load(Ordering::SeqCst), 1, "the abandoned job was cancelled on the Runner");
    let spec = &result.results[0];
    assert_eq!(spec.outcome, specs::OutcomeKind::InfraError);
    let outcome = &spec.outcomes[0];
    assert_eq!(
        outcome.evidence["error_code"], "INTERNAL_ERROR",
        "the Runner's error code is preserved, not flattened to TRANSPORT_ERROR"
    );
    assert!(outcome.message.contains("job store unusable"), "{}", outcome.message);
    assert!(
        outcome.message.contains("cancelled it on the Runner after the poll failure"),
        "the cancel attempt is recorded: {}",
        outcome.message
    );
}

/// Verifies: SRS-IF-007
#[tokio::test]
async fn a_status_response_for_another_job_is_refused() {
    let app = Router::new().route(
        "/api/v1/jobs/{job_id}",
        get(|| async { Json(job_status("job-other", JobStatus::Running)) }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let client = api::ApiClient::new(
        &format!("http://{addr}"),
        None,
        api::client::ClientOptions { retry_max: 0, ..api::client::ClientOptions::default() },
    )
    .unwrap();
    let err = client.get_job_status("j1").await.expect_err("mismatched job_id is refused");
    let msg = format!("{err:#}");
    assert!(msg.contains("job-other"), "names the response id: {msg}");
    assert!(msg.contains("j1"), "names the requested id: {msg}");
}

/// A mock Runner whose cancel answers by job id: `terminal` is acknowledged at
/// once as `cancelled`, `running` keeps reporting `running`, and `slow` takes
/// 5 s to answer.
async fn spawn_cancel_runner() -> String {
    let app = Router::new()
        .route(
            "/api/v1/jobs/{job_id}/cancel",
            post(|Path(job_id): Path<String>| async move {
                match job_id.as_str() {
                    "terminal" => (
                        axum::http::StatusCode::ACCEPTED,
                        Json(job_status("terminal", JobStatus::Cancelled)),
                    ),
                    "slow" => {
                        tokio::time::sleep(Duration::from_secs(5)).await;
                        (
                            axum::http::StatusCode::ACCEPTED,
                            Json(job_status("slow", JobStatus::Cancelled)),
                        )
                    }
                    _ => (
                        axum::http::StatusCode::ACCEPTED,
                        Json(job_status(&job_id, JobStatus::Running)),
                    ),
                }
            }),
        )
        .route(
            "/api/v1/jobs/{job_id}",
            get(|Path(job_id): Path<String>| async move {
                Json(job_status(&job_id, JobStatus::Running))
            }),
        );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    format!("http://{addr}")
}

fn cancel_client(url: &str) -> api::ApiClient {
    api::ApiClient::new(
        url,
        None,
        api::client::ClientOptions {
            retry_max: 0,
            retry_backoff_initial_secs: 0,
            ..api::client::ClientOptions::default()
        },
    )
    .unwrap()
}

/// Verifies: SRS-OPS-008
#[tokio::test]
async fn a_terminal_cancel_acknowledgement_returns_at_once() {
    // No dependency on the 500 ms cancel poll interval: a terminal
    // acknowledgement ends the settle immediately.
    let url = spawn_cancel_runner().await;
    let client = cancel_client(&url);
    let start = Instant::now();
    let resp = client
        .cancel_and_settle("terminal", Duration::from_secs(5))
        .await
        .expect("a terminal cancel acknowledgement settles");
    assert_eq!(resp.status, JobStatus::Cancelled);
    assert!(start.elapsed() < Duration::from_secs(1), "took {:?}", start.elapsed());
}

/// Verifies: SRS-OPS-008
#[tokio::test]
async fn cancel_and_settle_is_bounded_by_within_not_by_the_poll_interval() {
    // The job never leaves `running`: the bound `within` ends the wait, and
    // the poll sleep is capped to what remains of it (no full 500 ms poll).
    let url = spawn_cancel_runner().await;
    let client = cancel_client(&url);
    let start = Instant::now();
    let err = client
        .cancel_and_settle("running", Duration::from_millis(80))
        .await
        .expect_err("a job that never settles exceeds within");
    let elapsed = start.elapsed();
    assert!(format!("{err:#}").contains("did not acknowledge"), "{err:#}");
    assert!(elapsed < Duration::from_millis(450), "bounded by within: {elapsed:?}");
}

/// Verifies: SRS-OPS-008
#[tokio::test]
async fn cancel_and_settle_bounds_the_http_call_itself() {
    // The cancel request hangs: `within` bounds the HTTP call too, so the
    // shutdown cannot stall on an unresponsive Runner (#154).
    let url = spawn_cancel_runner().await;
    let client = cancel_client(&url);
    let start = Instant::now();
    let err = client
        .cancel_and_settle("slow", Duration::from_millis(100))
        .await
        .expect_err("a cancel request that hangs exceeds within");
    let elapsed = start.elapsed();
    assert!(format!("{err:#}").contains("within"), "{err:#}");
    assert!(elapsed < Duration::from_secs(1), "the HTTP call is bounded by within: {elapsed:?}");
}

/// Verifies: SRS-OPS-008
#[tokio::test(start_paused = true)]
async fn cancel_and_settle_polls_until_the_job_settles_without_real_sleep() {
    // The Runner acknowledges `running` first and settles `cancelled` on the
    // next poll; with paused time the poll interval costs no wall-clock time.
    use std::sync::atomic::AtomicBool;
    let settled = Arc::new(AtomicBool::new(false));
    let flag = settled.clone();
    let app = Router::new()
        .route(
            "/api/v1/jobs/{job_id}/cancel",
            post(move |Path(job_id): Path<String>| {
                flag.store(true, Ordering::SeqCst);
                async move {
                    (
                        axum::http::StatusCode::ACCEPTED,
                        Json(job_status(&job_id, JobStatus::Running)),
                    )
                }
            }),
        )
        .route(
            "/api/v1/jobs/{job_id}",
            get(move |Path(job_id): Path<String>| {
                let status = if settled.load(Ordering::SeqCst) {
                    JobStatus::Cancelled
                } else {
                    JobStatus::Running
                };
                async move { Json(job_status(&job_id, status)) }
            }),
        );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let client = cancel_client(&format!("http://{addr}"));
    let resp = client
        .cancel_and_settle("running", Duration::from_secs(30))
        .await
        .expect("the next poll sees the cancellation");
    assert_eq!(resp.status, JobStatus::Cancelled);
}
