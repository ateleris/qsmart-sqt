// SPDX-FileCopyrightText: 2026 Ateleris GmbH
// SPDX-License-Identifier: ESA-PL-permissive-2.4

//! The built `sqt-reporter` binary against a mock Runner: its process exit
//! code reflects the run outcome (0 when every specification passes, 1 for a
//! failing constraint, 2 when a termination signal interrupted the run), and
//! it runs against a Runner of the operator's choice with no credentials or
//! external infrastructure (SRS-OPS-001, SRS-OPS-008, SRS-HF-002).

use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    process::{Command, Output, Stdio},
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    time::Duration,
};

use axum::{
    Json, Router,
    extract::Path as AxPath,
    routing::{get, post},
};
use sqt_types::{
    AcceptedStatus, DocsResponse, JobAccepted, JobMetrics, JobStatus, JobStatusResponse,
    MeasurementMode, VersionResponse, WorkloadType,
};

// ---------------------------------------------------------------------------
// Mock Runner
// ---------------------------------------------------------------------------

/// A mock Runner that completes every job with `return_code = 0` and
/// `time.avg_ms = 50`, or (when `running` is set) keeps every job `running`
/// until it is cancelled.
struct Mock {
    submitted: AtomicUsize,
    running: bool,
    cancel_requested: AtomicBool,
}

fn job_status(job_id: String, status: JobStatus, failed: bool) -> JobStatusResponse {
    let terminal = status.is_terminal();
    JobStatusResponse {
        job_id,
        use_case: WorkloadType::Regression,
        mode: MeasurementMode::Latency,
        repetitions: 1,
        status,
        queue_position: None,
        created_at: "2026-01-01T00:00:00Z".into(),
        started_at: Some("2026-01-01T00:00:01Z".into()),
        completed_at: terminal.then(|| "2026-01-01T00:00:02Z".into()),
        error: None,
        tags: None,
        hardware: None,
        metrics: if failed {
            JobMetrics::default()
        } else {
            JobMetrics {
                return_code: Some(0),
                time_avg_ms: Some(50.0),
                memory_peak_rss_kb: Some(1024.0),
                ..Default::default()
            }
        },
        output: None,
        asan_findings: None,
        profile: None,
        tool_errors: Vec::new(),
    }
}

async fn spawn_mock(running: bool) -> (String, Arc<Mock>) {
    let mock = Arc::new(Mock {
        submitted: AtomicUsize::new(0),
        running,
        cancel_requested: AtomicBool::new(false),
    });
    let app = Router::new()
        .route(
            "/api/v1/version",
            get(|| async {
                Json(VersionResponse {
                    api_version: "3.0".into(),
                    runner_version: "0.1.0-test".into(),
                    target_id: "test-x86".into(),
                    os: "linux".into(),
                    toolchain_versions: HashMap::new(),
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
            post({
                let mock = mock.clone();
                move || {
                    let mock = mock.clone();
                    async move {
                        mock.submitted.fetch_add(1, Ordering::SeqCst);
                        (
                            axum::http::StatusCode::ACCEPTED,
                            Json(JobAccepted {
                                job_id: "j1".into(),
                                status: AcceptedStatus::Accepted,
                                queue_position: 1,
                                created_at: "2026-01-01T00:00:00Z".into(),
                            }),
                        )
                    }
                }
            }),
        )
        .route(
            "/api/v1/jobs/{job_id}",
            get({
                let mock = mock.clone();
                move |AxPath(job_id): AxPath<String>| {
                    let mock = mock.clone();
                    async move {
                        if mock.running {
                            let cancelled = mock.cancel_requested.load(Ordering::SeqCst);
                            let status =
                                if cancelled { JobStatus::Cancelled } else { JobStatus::Running };
                            Json(job_status(job_id, status, cancelled))
                        } else {
                            Json(job_status(job_id, JobStatus::Complete, false))
                        }
                    }
                }
            }),
        )
        .route(
            "/api/v1/jobs/{job_id}/cancel",
            post({
                let mock = mock.clone();
                move |AxPath(job_id): AxPath<String>| {
                    let mock = mock.clone();
                    async move {
                        mock.cancel_requested.store(true, Ordering::SeqCst);
                        (
                            axum::http::StatusCode::ACCEPTED,
                            Json(job_status(job_id, JobStatus::Cancelled, true)),
                        )
                    }
                }
            }),
        );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (format!("http://{addr}"), mock)
}

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

fn write_file(path: &Path, content: &str) {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).unwrap();
    }
    std::fs::write(path, content).unwrap();
}

/// A configuration pointing at `url`, writing to `out`. `token_env` and
/// `ca_cert` stay unset: a user-supplied loopback Runner needs no credentials.
fn write_config(dir: &Path, url: &str, spec: &Path, out: &Path, poll_secs: u64) -> PathBuf {
    let path = dir.join("config.yaml");
    write_file(
        &path,
        &format!(
            "project:\n  name: ExitCode\n  version: \"1.0.0\"\ntest_specs:\n  files:\n    - \"{}\"\n\
             runner:\n  url: \"{url}\"\n  retry_max: 0\n  retry_backoff_initial_secs: 0\n  \
             max_concurrent_jobs: 1\n  poll_interval_initial_secs: {poll_secs}\n  \
             poll_interval_max_secs: {poll_secs}\n\
             report:\n  output_dir: \"{}\"\n",
            spec.display(),
            out.display()
        ),
    );
    path
}

fn write_spec(dir: &Path, constraint: &str) -> PathBuf {
    let path = dir.join("spec.sqt.yaml");
    write_file(
        &path,
        &format!("requirement_uid: REQ-EXIT\nuse_case: regression\nconstraints:\n  {constraint}\n"),
    );
    path
}

/// Run the built binary and capture its output. Runs the process on its own
/// thread so the mock Runner on this runtime keeps answering.
async fn run_binary(args: &[&str], clear_env: bool) -> Output {
    let mut command = Command::new(env!("CARGO_BIN_EXE_sqt-reporter"));
    command.args(args).stdout(Stdio::piped()).stderr(Stdio::piped());
    if clear_env {
        command.env_clear();
    }
    let (tx, rx) = tokio::sync::oneshot::channel();
    std::thread::spawn(move || {
        let _ = tx.send(command.output().expect("the sqt-reporter binary runs"));
    });
    tokio::time::timeout(Duration::from_mins(1), rx)
        .await
        .expect("the binary finishes")
        .expect("the runner thread sends its result")
}

fn only_run_dir(out: &Path) -> PathBuf {
    let mut dirs: Vec<PathBuf> =
        std::fs::read_dir(out.join("runs")).unwrap().map(|e| e.unwrap().path()).collect();
    dirs.retain(|p| p.is_dir());
    assert_eq!(dirs.len(), 1, "exactly one run directory expected: {dirs:?}");
    dirs.remove(0)
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

/// The built binary exits 0 when every constraint passes and 1 when a
/// constraint fails (SRS-OPS-001).
/// Verifies: SRS-OPS-001
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_pass_exits_0_and_a_failed_constraint_exits_1() {
    let (url, _mock) = spawn_mock(false).await;

    // Passing run: the mock reports return_code 0 and 50 ms.
    let pass_dir = tempfile::tempdir().unwrap();
    let pass_spec =
        write_spec(pass_dir.path(), "- metric: return_code\n    operator: eq\n    value: 0");
    let pass_out = pass_dir.path().join("out");
    let pass_config = write_config(pass_dir.path(), &url, &pass_spec, &pass_out, 1);
    let output = run_binary(&["run", "-c", pass_config.to_str().unwrap()], false).await;
    assert_eq!(
        output.status.code(),
        Some(0),
        "a passing run exits 0: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let run = only_run_dir(&pass_out);
    let report: serde_json::Value =
        serde_json::from_slice(&std::fs::read(run.join("report.json")).unwrap()).unwrap();
    assert_eq!(report["results"][0]["outcome_kind"], "PASS", "{report}");

    // Failing run: 50 ms does not meet a 10 ms bound.
    let fail_dir = tempfile::tempdir().unwrap();
    let fail_spec = write_spec(
        fail_dir.path(),
        "- metric: time.avg_ms\n    operator: lte\n    value: \"10ms\"",
    );
    let fail_out = fail_dir.path().join("out");
    let fail_config = write_config(fail_dir.path(), &url, &fail_spec, &fail_out, 1);
    let output = run_binary(&["run", "-c", fail_config.to_str().unwrap()], false).await;
    assert_eq!(
        output.status.code(),
        Some(1),
        "a failing constraint exits 1: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let run = only_run_dir(&fail_out);
    let report: serde_json::Value =
        serde_json::from_slice(&std::fs::read(run.join("report.json")).unwrap()).unwrap();
    assert_eq!(report["results"][0]["outcome_kind"], "FAIL", "{report}");
}

/// On termination signals the built binary stops, cancels the job in flight
/// on the Runner, persists the partial run report and evidence, and exits 2
/// — distinguishable from 0 (pass) and 1 (fail) (SRS-OPS-008, SRS-OPS-001).
/// Verifies: SRS-OPS-008, SRS-OPS-001
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_termination_signal_exits_2_and_persists_the_partial_run() {
    let (url, mock) = spawn_mock(true).await;
    let dir = tempfile::tempdir().unwrap();
    let spec = write_spec(dir.path(), "- metric: return_code\n    operator: eq\n    value: 0");
    let out = dir.path().join("out");
    // A long poll interval: the binary is waiting between polls when the
    // signals arrive, and the second signal cancels the job on the Runner.
    let config = write_config(dir.path(), &url, &spec, &out, 60);

    let child = Command::new(env!("CARGO_BIN_EXE_sqt-reporter"))
        .args(["run", "-c", config.to_str().unwrap()])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("the sqt-reporter binary runs");
    let pid = child.id();
    let (tx, rx) = tokio::sync::oneshot::channel();
    std::thread::spawn(move || {
        let _ = tx.send(child.wait_with_output().expect("the binary ends"));
    });

    // Wait until the job is on the Runner and being polled.
    tokio::time::timeout(Duration::from_secs(20), async {
        while mock.submitted.load(Ordering::SeqCst) == 0 {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("the job was submitted");
    tokio::time::sleep(Duration::from_millis(200)).await;

    // Two SIGTERMs: the first stops new submissions, the second cancels the
    // job in flight on the Runner (SRS-OPS-008).
    for _ in 0..2 {
        let pid = libc::pid_t::try_from(pid).expect("pid fits in pid_t");
        // SAFETY: kill(2) only signals the given process; the pid is our own
        // child, which is not yet reaped.
        let rc = unsafe { libc::kill(pid, libc::SIGTERM) };
        assert_eq!(rc, 0, "SIGTERM delivered: {}", std::io::Error::last_os_error());
        tokio::time::sleep(Duration::from_millis(100)).await;
    }

    let output = tokio::time::timeout(Duration::from_secs(30), rx)
        .await
        .expect("the binary exits after the signals")
        .expect("the waiter sends the output");
    assert_eq!(
        output.status.code(),
        Some(2),
        "an interrupted run exits 2: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(mock.cancel_requested.load(Ordering::SeqCst), "the job was cancelled on the Runner");

    // The partial run result and its evidence are on disk.
    let run = only_run_dir(&out);
    let report: serde_json::Value =
        serde_json::from_slice(&std::fs::read(run.join("report.json")).unwrap()).unwrap();
    assert_eq!(report["interrupted"], true, "{report}");
    assert_eq!(report["results"][0]["outcome_kind"], "CANCELLED", "{report}");
    assert!(run.join("evidence/manifest.json").is_file(), "the evidence manifest is written");
    assert!(
        run.join("evidence/runner/0001-get_version.json").is_file(),
        "the accumulated evidence is persisted"
    );
}

/// The built binary is operable by an end-user against a Runner of their
/// choice: with a clean environment (no credentials, no Ateleris or Klepsydra
/// configuration or network access), a config naming only the user's Runner
/// and its reports directory runs to completion and exits 0 (SRS-HF-002).
/// Verifies: SRS-HF-002
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn runs_against_a_user_supplied_runner_with_a_clean_environment() {
    let (url, _mock) = spawn_mock(false).await;
    let dir = tempfile::tempdir().unwrap();
    let spec = write_spec(dir.path(), "- metric: return_code\n    operator: eq\n    value: 0");
    let out = dir.path().join("out");
    let config = write_config(dir.path(), &url, &spec, &out, 1);

    // `env_clear`: no token, no proxy, no Ateleris or Klepsydra variable.
    let output = run_binary(&["run", "-c", config.to_str().unwrap()], true).await;
    assert_eq!(
        output.status.code(),
        Some(0),
        "the binary runs with a clean environment: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let run = only_run_dir(&out);
    let report: serde_json::Value =
        serde_json::from_slice(&std::fs::read(run.join("report.json")).unwrap()).unwrap();
    assert_eq!(report["results"][0]["outcome_kind"], "PASS", "{report}");
    assert!(run.join("qdp.zip").is_file(), "the evidence bundle is written");
}
