// SPDX-FileCopyrightText: 2026 Ateleris GmbH
// SPDX-License-Identifier: ESA-PL-permissive-2.4

//! Cancelling jobs on a second termination signal (SRS-OPS-008, #63): the
//! Orchestrator no longer abandons a job running on the Runner but cancels
//! it and waits for the Runner to acknowledge, and the specification is
//! reported as cancelled, not as a failure.

use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};

use axum::{
    Json, Router,
    extract::Path,
    routing::{get, post},
};
use sqt_reporter::{api, config, evidence, orchestrator, report, specs};
use sqt_types::{
    DocsResponse, JobAccepted, JobError, JobErrorCode, JobMetrics, JobStatus, JobStatusResponse,
    MeasurementMode, VersionResponse,
};
use tokio_util::sync::CancellationToken;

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
                    api_version: "2.1".into(),
                    runner_version: "0.1.0-test".into(),
                    target_id: "test-x86".into(),
                    os: "linux".into(),
                    toolchain_versions: std::collections::HashMap::new(),
                    max_concurrent_jobs: Some(1),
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
                async move { (axum::http::StatusCode::ACCEPTED, Json(job_status(job_id, false))) }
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
    let loaded =
        specs::loader::load_specs(&cfg.test_specs.files, cfg.runner.job_timeout_secs).unwrap();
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
    assert_eq!(spec.outcome, specs::OutcomeKind::InfraError, "no result, not a FAIL");
    assert_eq!(spec.outcomes[0].evidence["error_code"], "CANCELLED");

    let report = report::Report::from_run_result(&result, provenance);
    let text = report::render_terminal(&report, dir.path());
    let line = text.lines().find(|l| l.starts_with("REQ-CANCEL")).unwrap();
    assert!(line.ends_with("CANCELLED"), "{line}");
}
