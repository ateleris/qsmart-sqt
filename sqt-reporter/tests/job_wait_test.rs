// SPDX-FileCopyrightText: 2026 Ateleris GmbH
// SPDX-License-Identifier: ESA-PL-permissive-2.4

//! Waiting for a job (#68): time in the Runner's queue is counted apart from
//! the job's execution, each with its own bound, and `timed_out` ends the
//! wait like `complete` and `failed` do.

use std::sync::{
    Arc,
    atomic::{AtomicU32, Ordering},
};

use axum::{Json, Router, extract::Path, routing::get};
use sqt_reporter::api::{ApiClient, client::ClientOptions};
use sqt_types::{JobMetrics, JobStatus, JobStatusResponse, MeasurementMode};

/// A mock Runner whose job answers with `statuses`, one per poll; the last
/// one repeats. Returns its URL.
async fn spawn_runner(statuses: Vec<JobStatus>) -> String {
    let polls = Arc::new(AtomicU32::new(0));
    let app = Router::new().route(
        "/api/v1/jobs/{job_id}",
        get(move |Path(job_id): Path<String>| {
            let n = polls.fetch_add(1, Ordering::SeqCst) as usize;
            let status = statuses[n.min(statuses.len() - 1)].clone();
            async move {
                Json(JobStatusResponse {
                    job_id,
                    use_case: sqt_types::WorkloadType::Regression,
                    mode: MeasurementMode::Latency,
                    repetitions: 1,
                    queue_position: (status == JobStatus::Accepted).then_some(1),
                    created_at: "2026-01-01T00:00:00Z".into(),
                    started_at: None,
                    completed_at: None,
                    error: (status == JobStatus::TimedOut).then(|| {
                        sqt_types::JobError::new(
                            sqt_types::JobErrorCode::Timeout,
                            "timeout of 1s exceeded",
                        )
                    }),
                    tags: None,
                    hardware: None,
                    metrics: JobMetrics::default(),
                    output: None,
                    asan_findings: None,
                    profile: None,
                    status,
                    tool_errors: Vec::new(),
                })
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    format!("http://{addr}")
}

/// A client polling every second, with `queue_timeout_secs`.
fn client(url: &str, queue_timeout_secs: u64) -> ApiClient {
    let options = ClientOptions {
        retry_max: 0,
        poll_interval_initial_secs: 1,
        poll_interval_max_secs: 1,
        queue_timeout_secs,
        ..ClientOptions::default()
    };
    ApiClient::new(url, None, options).unwrap()
}

/// Verifies: SRS-PERF-004, SRS-IF-003
#[tokio::test]
async fn time_in_the_queue_does_not_count_against_the_execution_bound() {
    use JobStatus::{Accepted, Complete};
    // Two polls (~2 s) in the queue, far beyond the 100 ms execution bound,
    // then the job is complete at its first poll after starting.
    let url = spawn_runner(vec![Accepted, Accepted, Complete]).await;
    let resp = client(&url, 60).wait_for_job("j", std::time::Duration::from_millis(100)).await;
    assert_eq!(resp.unwrap().status, Complete);
}

/// Verifies: SRS-PERF-004, SRS-IF-003
#[tokio::test]
async fn a_job_queued_too_long_or_running_too_long_ends_the_wait() {
    use JobStatus::{Accepted, Running};
    let url = spawn_runner(vec![Accepted]).await;
    let err = client(&url, 1).wait_for_job("j", std::time::Duration::from_mins(1)).await;
    assert!(format!("{:#}", err.unwrap_err()).contains("still queued"));

    let url = spawn_runner(vec![Running]).await;
    let err = client(&url, 60).wait_for_job("j", std::time::Duration::from_millis(500)).await;
    assert!(format!("{:#}", err.unwrap_err()).contains("did not finish within"));
}

/// Verifies: SRS-PERF-004, SRS-IF-003
#[tokio::test]
async fn timed_out_is_a_final_state() {
    let url = spawn_runner(vec![JobStatus::Running, JobStatus::TimedOut]).await;
    let resp = client(&url, 60).wait_for_job("j", std::time::Duration::from_mins(1)).await;
    let resp = resp.expect("a timed-out job is returned, not an error");
    assert_eq!(resp.status, JobStatus::TimedOut);
    assert_eq!(resp.error.unwrap().message, "timeout of 1s exceeded");
}

/// The poll interval grows monotonically from `poll_interval_initial_secs`,
/// doubling each poll, up to `poll_interval_max_secs` (SRS-PERF-003). Time is
/// paused, so the schedule is deterministic and the test proves the waits are
/// the configured back-off and not a busy poll: elapsed virtual time is
/// exactly the sum of the sleeps.
/// Verifies: SRS-PERF-003
#[tokio::test(start_paused = true)]
async fn poll_interval_grows_monotonically_up_to_the_configured_maximum() {
    use tokio::time::{Duration, Instant};
    let polled: Arc<std::sync::Mutex<Vec<Instant>>> = Arc::new(std::sync::Mutex::new(Vec::new()));
    let seen = polled.clone();
    let count = Arc::new(AtomicU32::new(0));
    let app = Router::new().route(
        "/api/v1/jobs/{job_id}",
        get(move |Path(job_id): Path<String>| {
            let seen = seen.clone();
            let n = count.fetch_add(1, Ordering::SeqCst);
            async move {
                seen.lock().unwrap().push(Instant::now());
                let status = if n < 4 { JobStatus::Running } else { JobStatus::Complete };
                Json(JobStatusResponse {
                    job_id,
                    use_case: sqt_types::WorkloadType::Regression,
                    mode: MeasurementMode::Latency,
                    repetitions: 1,
                    status,
                    queue_position: None,
                    created_at: "2026-01-01T00:00:00Z".into(),
                    started_at: Some("2026-01-01T00:00:01Z".into()),
                    completed_at: None,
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
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let options = ClientOptions {
        retry_max: 0,
        poll_interval_initial_secs: 1,
        poll_interval_max_secs: 4,
        queue_timeout_secs: 3600,
        ..ClientOptions::default()
    };
    let client = ApiClient::new(&format!("http://{addr}"), None, options).unwrap();
    let start = Instant::now();
    let resp = client.wait_for_job("j", Duration::from_mins(5)).await.unwrap();
    let total = start.elapsed();

    assert_eq!(resp.status, JobStatus::Complete);
    let times = polled.lock().unwrap().clone();
    assert_eq!(times.len(), 5, "a poll every interval: {times:?}");
    let gaps: Vec<Duration> =
        times.windows(2).map(|w| w[1].saturating_duration_since(w[0])).collect();
    assert_eq!(
        gaps,
        [
            Duration::from_secs(1),
            Duration::from_secs(2),
            Duration::from_secs(4),
            Duration::from_secs(4),
        ],
        "the interval doubles up to the configured maximum"
    );
    assert!(gaps.windows(2).all(|w| w[1] >= w[0]), "monotonically growing: {gaps:?}");
    assert!(gaps.iter().all(|g| *g <= Duration::from_secs(4)), "capped at the maximum: {gaps:?}");
    // No CPU is spent between polls: the virtual clock advanced only by the
    // four sleeps, not by spinning between them.
    assert_eq!(total, Duration::from_secs(11), "sleeping, not busy-polling");
}
