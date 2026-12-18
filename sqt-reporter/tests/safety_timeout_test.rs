// SPDX-FileCopyrightText: 2026 Ateleris GmbH
// SPDX-License-Identifier: ESA-PL-permissive-2.4

//! The Reporter's safety bound for a job that has started (#115): the Runner
//! bounds every phase itself and ends an overlong job `timed_out`, so the
//! Reporter keeps only a generous safety net for a Runner that stops
//! progressing — and cancels the job on the Runner when it is reached,
//! instead of walking away and leaving the job behind (SRS-OPS-008).

use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};

use axum::{
    Json, Router,
    extract::Path,
    routing::{get, post},
};
use sqt_reporter::{api, config, evidence, orchestrator, specs};
use sqt_types::{
    DocsResponse, Instrumentation, JobAccepted, JobError, JobErrorCode, JobMetrics, JobRequest,
    JobStatus, JobStatusResponse, MeasurementMode, VersionResponse,
};
use tokio_util::sync::CancellationToken;

/// The wire name of an instrumentation, e.g. `none` for the primary job.
fn instrumentation_name(instrumentation: &Instrumentation) -> String {
    serde_json::to_value(instrumentation).unwrap().as_str().unwrap().to_owned()
}

/// The status of `job_id`: `running` until cancelled for the job whose
/// instrumentation is `hang`, `complete` (return code 0) for every other.
fn job_status(job_id: &str, hang: &Instrumentation, cancelled: bool) -> JobStatusResponse {
    let stuck = job_id == instrumentation_name(hang);
    let status = match (stuck, cancelled) {
        (true, false) => JobStatus::Running,
        (true, true) => JobStatus::Cancelled,
        (false, _) => JobStatus::Complete,
    };
    JobStatusResponse {
        job_id: job_id.to_owned(),
        use_case: sqt_types::WorkloadType::Regression,
        mode: MeasurementMode::Latency,
        repetitions: 1,
        status: status.clone(),
        queue_position: None,
        created_at: "2026-01-01T00:00:00Z".into(),
        started_at: Some("2026-01-01T00:00:01Z".into()),
        completed_at: status.is_terminal().then(|| "2026-01-01T00:00:02Z".into()),
        error: (status == JobStatus::Cancelled)
            .then(|| JobError::new(JobErrorCode::Cancelled, "cancelled while running")),
        tags: None,
        hardware: None,
        metrics: if status == JobStatus::Complete {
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

/// A mock Runner whose job with the `hang` instrumentation never finishes
/// until it is cancelled; `cancel_requested` records the cancellation.
async fn spawn_runner(hang: Instrumentation, cancel_requested: Arc<AtomicBool>) -> String {
    let status_hang = hang.clone();
    let cancel_hang = hang;
    let cancel_status = cancel_requested.clone();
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
            post(move |Json(request): Json<JobRequest>| async move {
                let id = instrumentation_name(&request.instrumentation);
                (
                    axum::http::StatusCode::ACCEPTED,
                    Json(JobAccepted {
                        job_id: id,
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
                let cancelled = cancel_status.load(Ordering::SeqCst);
                let hang = status_hang.clone();
                async move { Json(job_status(&job_id, &hang, cancelled)) }
            }),
        )
        .route(
            "/api/v1/jobs/{job_id}/cancel",
            post(move |Path(job_id): Path<String>| {
                cancel_requested.store(true, Ordering::SeqCst);
                // The job acknowledges its cancellation at once as `cancelled`,
                // so the settle path does not depend on the poll interval.
                async move {
                    (
                        axum::http::StatusCode::ACCEPTED,
                        Json(job_status(&job_id, &cancel_hang, true)),
                    )
                }
            }),
        );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    format!("http://{addr}")
}

/// Load `spec_yaml` with a config pointing at `url` and a one-second safety
/// bound, run the session and return the one spec result.
async fn run(url: &str, spec_yaml: &str) -> specs::SpecResult {
    let dir = tempfile::tempdir().unwrap();
    let spec = dir.path().join("spec.sqt.yaml");
    std::fs::write(&spec, spec_yaml).unwrap();
    let cfg_path = dir.path().join("sqt-reporter.yaml");
    std::fs::write(
        &cfg_path,
        format!(
            "project:\n  name: Safety\n  version: \"1.0\"\ntest_specs:\n  files:\n    - \"{}\"\nrunner:\n  url: \"{url}\"\n  retry_max: 0\n  retry_backoff_initial_secs: 0\n  poll_interval_initial_secs: 1\n  poll_interval_max_secs: 1\n  job_timeout_secs: 1\n  job_safety_timeout_secs: 3\nreport:\n  output_dir: \"{}\"\n",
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

const RETURN_CODE_SPEC: &str = "requirement_uid: REQ-SAFETY\nuse_case: regression\nconstraints:\n  - metric: return_code\n    operator: eq\n    value: 0\n";

const LEAK_SPEC: &str = "requirement_uid: REQ-SAFETY-TOOL\nuse_case: regression\nconstraints:\n  - metric: memory.leaks_bytes\n    operator: lte\n    value: 0\n";

/// Verifies: SRS-OPS-008, SRS-PERF-004
#[tokio::test]
async fn a_running_primary_job_is_cancelled_when_the_safety_bound_is_reached() {
    let cancel_requested = Arc::new(AtomicBool::new(false));
    let url = spawn_runner(Instrumentation::None, cancel_requested.clone()).await;

    let result = run(&url, RETURN_CODE_SPEC).await;

    assert!(
        cancel_requested.load(Ordering::SeqCst),
        "the job that outlived the safety bound must be cancelled on the Runner"
    );
    assert_eq!(result.outcome, specs::OutcomeKind::InfraError, "an infrastructure error");
    let outcome = &result.outcomes[0];
    assert_eq!(outcome.evidence["error_code"], "SAFETY_TIMEOUT");
    assert!(outcome.message.contains("did not finish within"), "{}", outcome.message);
    assert!(outcome.message.contains("cancelled it on the Runner"), "{}", outcome.message);
}

/// Verifies: SRS-OPS-008, SRS-PERF-004
#[tokio::test]
async fn a_running_tooling_job_is_cancelled_when_the_safety_bound_is_reached() {
    let cancel_requested = Arc::new(AtomicBool::new(false));
    let url = spawn_runner(Instrumentation::Valgrind, cancel_requested.clone()).await;

    let result = run(&url, LEAK_SPEC).await;

    assert!(
        cancel_requested.load(Ordering::SeqCst),
        "the Valgrind job that outlived the safety bound must be cancelled on the Runner"
    );
    assert_eq!(result.outcome, specs::OutcomeKind::InfraError, "an infrastructure error");
    let outcome = &result.outcomes[0];
    assert_eq!(outcome.evidence["error_code"], "SAFETY_TIMEOUT");
    assert_eq!(outcome.evidence["instrumentation"], "valgrind");
    assert!(outcome.message.contains("Valgrind job"), "{}", outcome.message);
    assert!(outcome.message.contains("cancelled it on the Runner"), "{}", outcome.message);
}
