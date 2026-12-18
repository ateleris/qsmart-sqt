// SPDX-FileCopyrightText: 2026 Ateleris GmbH
// SPDX-License-Identifier: ESA-PL-permissive-2.4

//! Operator progress signals (SRS-FUNC-012): one progress line per process
//! step naming the step, its outcome and the next action or required
//! intervention, a line per job as it finishes, and the whole output set from
//! one `sqt-reporter run` (SRS-FUNC-011).

use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    process::{Child, Command, Output, Stdio},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

use axum::{
    Json, Router,
    extract::{Path as AxPath, State},
    routing::{get, post},
};
use sqt_types::{
    AcceptedStatus, DocsResponse, JobAccepted, JobError, JobErrorCode, JobMetrics, JobRequest,
    JobStatus, JobStatusResponse, StrictdocDocument, VersionResponse,
};

// ---------------------------------------------------------------------------
// Mock Runner
// ---------------------------------------------------------------------------

/// What the mock Runner answers: the documents it declares, whether its jobs
/// fail, and whether one job is held until the test releases it.
#[derive(Clone)]
struct Mock {
    docs: DocsResponse,
    /// The jobs end `failed` with a Runner error.
    jobs_fail: bool,
    /// While `Some`, a job whose id ends in `"2"` stays `running` until the
    /// flag is set, so the test can observe the other job's finish line
    /// before this one completes.
    hold_gate: Option<Arc<AtomicBool>>,
    /// Submitted job requests, by job id.
    jobs: Arc<Mutex<HashMap<String, JobRequest>>>,
    /// Submission order, to number the job ids.
    order: Arc<Mutex<Vec<String>>>,
}

impl Mock {
    fn new(docs: DocsResponse) -> Self {
        Self {
            docs,
            jobs_fail: false,
            hold_gate: None,
            jobs: Arc::default(),
            order: Arc::default(),
        }
    }
}

async fn mock_version() -> Json<VersionResponse> {
    Json(VersionResponse {
        api_version: "3.0".into(),
        runner_version: "0.1.0-test".into(),
        target_id: "test-x86".into(),
        os: "linux".into(),
        toolchain_versions: HashMap::new(),
        max_concurrent_jobs: Some(4),
        max_input_bytes: 64 * 1024 * 1024,
    })
}

async fn mock_docs(State(mock): State<Mock>) -> Json<DocsResponse> {
    Json(mock.docs.clone())
}

async fn mock_submit(
    State(mock): State<Mock>,
    Json(request): Json<JobRequest>,
) -> Json<JobAccepted> {
    let mut order = mock.order.lock().unwrap();
    let job_id = format!("job-{}", order.len() + 1);
    order.push(job_id.clone());
    mock.jobs.lock().unwrap().insert(job_id.clone(), request);
    Json(JobAccepted {
        job_id,
        status: AcceptedStatus::Accepted,
        queue_position: 0,
        created_at: "2026-01-01T00:00:00Z".into(),
    })
}

async fn mock_status(
    State(mock): State<Mock>,
    AxPath(job_id): AxPath<String>,
) -> Json<JobStatusResponse> {
    let request = mock.jobs.lock().unwrap().get(&job_id).cloned().expect("a submitted job");
    let held = mock
        .hold_gate
        .as_ref()
        .is_some_and(|gate| job_id.ends_with('2') && !gate.load(Ordering::SeqCst));
    let status = if held {
        JobStatus::Running
    } else if mock.jobs_fail {
        JobStatus::Failed
    } else {
        JobStatus::Complete
    };
    Json(JobStatusResponse {
        job_id,
        use_case: request.use_case.clone(),
        mode: request.mode,
        repetitions: request.repetitions,
        status,
        queue_position: None,
        created_at: "2026-01-01T00:00:00Z".into(),
        started_at: Some("2026-01-01T00:00:01Z".into()),
        completed_at: None,
        error: mock.jobs_fail.then(|| {
            JobError::new(JobErrorCode::InfrastructureError, "container runtime unavailable")
        }),
        tags: None,
        hardware: None,
        metrics: if held {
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
    })
}

/// Spawn the mock Runner on an ephemeral port; returns its base URL.
async fn spawn_runner(mock: Mock) -> String {
    let app = Router::new()
        .route("/api/v1/version", get(mock_version))
        .route("/api/v1/docs", get(mock_docs))
        .route("/api/v1/jobs", post(mock_submit))
        .route("/api/v1/jobs/{job_id}", get(mock_status))
        .with_state(mock);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    format!("http://{addr}")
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

/// A `StrictDoc` document declaring `uids` as testable requirements.
fn docs_with(uids: &[&str]) -> DocsResponse {
    let requirements = uids.iter().fold(String::new(), |mut text, uid| {
        use std::fmt::Write as _;
        let _ = write!(
            text,
            "[REQUIREMENT]\nUID: {uid}\nTITLE: Requirement {uid}\nSTATUS: Active\n\
             VERIFICATION: Test\n\n"
        );
        text
    });
    DocsResponse {
        documents: vec![StrictdocDocument {
            filename: "srs.sdoc".into(),
            title: Some("Progress test".into()),
            content: format!(
                "[DOCUMENT]\nTITLE: Progress test\n\n[SECTION]\nTITLE: One\n\n{requirements}"
            ),
        }],
        attachments: vec![],
    }
}

/// A configuration whose `test_specs.files` are `specs`, writing to `out`.
fn write_config(dir: &Path, url: &str, specs: &[&Path], out: &Path) -> PathBuf {
    use std::fmt::Write as _;
    let files = specs.iter().fold(String::new(), |mut s, p| {
        let _ = writeln!(s, "    - \"{}\"", p.display());
        s
    });
    let path = dir.join("config.yaml");
    write_file(
        &path,
        &format!(
            "project:\n  name: Progress\n  version: \"1.0.0\"\ntest_specs:\n  files:\n{files}\
             runner:\n  url: \"{url}\"\n  retry_max: 0\n  retry_backoff_initial_secs: 0\n  \
             max_concurrent_jobs: 4\n  poll_interval_initial_secs: 1\n  poll_interval_max_secs: 1\n\
             report:\n  output_dir: \"{}\"\n",
            out.display()
        ),
    );
    path
}

/// A spec file that runs one job and asserts `return_code == 0`.
fn write_spec(dir: &Path, name: &str, uid: &str, input: &str) -> PathBuf {
    let path = dir.join(name);
    write_file(
        &path,
        &format!(
            "requirement_uid: {uid}\nuse_case: regression\ninput:\n  text: \"{input}\"\nconstraints:\n  \
             - metric: return_code\n    operator: eq\n    value: 0\n"
        ),
    );
    path
}

fn run_binary(args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_sqt-reporter"))
        .args(args)
        .output()
        .expect("the sqt-reporter binary runs")
}

/// The reporter's tracing output: the operator progress lines go where every
/// other log line of the reporter already goes (stdout, the `tracing`
/// subscriber's default writer).
fn log_of(output: &Output) -> String {
    plain(&String::from_utf8_lossy(&output.stdout))
}

/// `text` without the ANSI colour escapes the tracing subscriber writes.
fn plain(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars();
    while let Some(c) = chars.next() {
        if c == '\u{1b}' {
            for escape in chars.by_ref() {
                if escape.is_ascii_alphabetic() {
                    break;
                }
            }
        } else {
            out.push(c);
        }
    }
    out
}

/// The one progress line of the step `step` (for example `"step 4/9"`) — the
/// line that carries the step's outcome, not a detail line of the step.
fn step_line<'a>(log: &'a str, step: &str) -> Option<&'a str> {
    const STATUSES: [&str; 4] = ["OK", "FAILED", "BLOCKED", "NOT PERFORMED"];
    log.lines().find(|line| {
        line.split_once("sqt_reporter::progress: ").is_some_and(|(_, message)| {
            message.starts_with(&format!("{step} "))
                && STATUSES.iter().any(|status| message.contains(&format!(": {status} — ")))
        })
    })
}

/// Assert every `needle` occurs in `log`, and in the given order.
fn assert_in_order(log: &str, needles: &[&str]) {
    let mut at = 0;
    for needle in needles {
        let found = log[at..]
            .find(needle)
            .unwrap_or_else(|| panic!("{needle:?} not found after byte {at} of:\n{log}"));
        at += found + needle.len();
    }
}

/// The only run directory under `<out>/runs/`.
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

/// Verifies: SRS-FUNC-012
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_passing_run_emits_one_progress_line_per_process_step() {
    let url = spawn_runner(Mock::new(docs_with(&["REQ-PROG-1"]))).await;
    let dir = tempfile::tempdir().unwrap();
    let spec = write_spec(dir.path(), "pass.yaml", "REQ-PROG-1", "in.bin");
    let out = dir.path().join("out");
    let config = write_config(dir.path(), &url, &[&spec], &out);

    let output = run_binary(&["run", "-c", config.to_str().unwrap()]);
    let log = log_of(&output);

    assert_eq!(output.status.code(), Some(0), "a passing run exits 0:\n{log}");
    assert_in_order(
        &log,
        &[
            "step 1/9 Configuration and specifications",
            "step 2/9 Runner contract version check",
            "step 3/9 Requirements discovery and baseline",
            "step 4/9 Specification coverage check",
            "step 5/9 Job execution and measurement",
            "step 6/9 External verification-activity triggering",
            "step 7/9 API-profile qualification",
            "step 8/9 Constraint evaluation",
            "step 9/9 Report, evidence, traceability and QDP",
        ],
    );

    // Each step line names the step, its outcome and what the operator does
    // next; a step the SQT does not perform is named, not skipped.
    let first = step_line(&log, "step 1/9").unwrap();
    assert!(first.contains("OK —"), "{first}");
    assert!(first.contains("next: step 2/9 Runner contract version check"), "{first}");
    let jobs = step_line(&log, "step 5/9").unwrap();
    assert!(jobs.contains("OK — 1 of 1 job(s) finished"), "{jobs}");
    assert!(step_line(&log, "step 6/9").unwrap().contains("NOT PERFORMED"));
    assert!(step_line(&log, "step 7/9").unwrap().contains("NOT PERFORMED"));
    let last = step_line(&log, "step 9/9").unwrap();
    assert!(last.contains("OK —"), "{last}");
    assert!(last.contains("exit code 0"), "{last}");
    assert!(log.contains("job 1 of 1 finished: job job-1 (regression) is complete"), "{log}");
}

/// Verifies: SRS-FUNC-012
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_run_blocked_at_coverage_names_the_uids_that_need_specifications() {
    let url = spawn_runner(Mock::new(docs_with(&["REQ-BLOCK-1", "REQ-BLOCK-2"]))).await;
    let dir = tempfile::tempdir().unwrap();
    // Only the first declared requirement has a specification.
    let spec = write_spec(dir.path(), "covered.yaml", "REQ-BLOCK-1", "in.bin");
    let out = dir.path().join("out");
    let config = write_config(dir.path(), &url, &[&spec], &out);

    let output = run_binary(&["run", "-c", config.to_str().unwrap()]);
    let log = log_of(&output);

    assert_eq!(output.status.code(), Some(1), "a blocked run exits 1:\n{log}");
    let coverage = step_line(&log, "step 4/9").expect("the coverage step line");
    assert!(coverage.contains("BLOCKED —"), "{coverage}");
    assert!(coverage.contains("REQ-BLOCK-2"), "the uncovered UID is named: {coverage}");
    assert!(!coverage.contains("REQ-BLOCK-1"), "a covered UID is not named: {coverage}");
    assert!(coverage.contains("the run stops here"), "{coverage}");
    assert!(coverage.contains("intervention: add a specification"), "{coverage}");
    // The run stopped before any job was submitted.
    assert!(
        step_line(&log, "step 5/9").is_none(),
        "no job step after a blocked coverage check:\n{log}"
    );
}

/// Verifies: SRS-FUNC-012
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_run_with_an_infrastructure_error_names_the_runner_as_the_intervention() {
    let mut mock = Mock::new(docs_with(&["REQ-INFRA-1"]));
    mock.jobs_fail = true;
    let url = spawn_runner(mock).await;
    let dir = tempfile::tempdir().unwrap();
    let spec = write_spec(dir.path(), "infra.yaml", "REQ-INFRA-1", "in.bin");
    let out = dir.path().join("out");
    let config = write_config(dir.path(), &url, &[&spec], &out);

    let output = run_binary(&["run", "-c", config.to_str().unwrap()]);
    let log = log_of(&output);

    assert_eq!(output.status.code(), Some(1), "an INFRA_ERROR run exits 1:\n{log}");
    let jobs = step_line(&log, "step 5/9").expect("the job step line");
    assert!(jobs.contains("FAILED — 1 of 1 job(s) failed"), "{jobs}");
    assert!(jobs.contains("job-1"), "the failed job is named: {jobs}");
    assert!(jobs.contains("intervention: check that the Runner is healthy"), "{jobs}");
    // The run carried on to evaluate and write its report.
    assert!(step_line(&log, "step 8/9").unwrap().contains("1 infra-error"), "{log}");
    assert!(step_line(&log, "step 9/9").is_some(), "{log}");
    // The per-job line named the failure as it happened.
    assert!(
        log.contains("job 1 of 1 finished: job job-1 (regression) failed: INFRASTRUCTURE_ERROR"),
        "{log}"
    );
}

/// Verifies: SRS-FUNC-012
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_jobs_finish_line_is_emitted_when_the_job_finishes_not_after_all_jobs() {
    // Job 2 stays running until the test has seen job 1's finish line. If the
    // Reporter printed the per-job lines only once every job had returned, the
    // gate would never open and the run would hang until the test gives up.
    let gate = Arc::new(AtomicBool::new(false));
    let mut mock = Mock::new(docs_with(&["REQ-JOB-1", "REQ-JOB-2"]));
    mock.hold_gate = Some(Arc::clone(&gate));
    let url = spawn_runner(mock).await;
    let dir = tempfile::tempdir().unwrap();
    let one = write_spec(dir.path(), "one.yaml", "REQ-JOB-1", "in-1.bin");
    let two = write_spec(dir.path(), "two.yaml", "REQ-JOB-2", "in-2.bin");
    let out = dir.path().join("out");
    let config = write_config(dir.path(), &url, &[&one, &two], &out);

    let mut child = Command::new(env!("CARGO_BIN_EXE_sqt-reporter"))
        .args(["run", "-c", config.to_str().unwrap()])
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .expect("the sqt-reporter binary runs");
    let log_output = child.stdout.take().expect("stdout is piped");
    let seen: Arc<Mutex<String>> = Arc::default();
    let reader = {
        let seen = Arc::clone(&seen);
        std::thread::spawn(move || {
            use std::io::{BufRead as _, BufReader};
            for line in BufReader::new(log_output).lines().map_while(Result::ok) {
                seen.lock().unwrap().push_str(&line);
                seen.lock().unwrap().push('\n');
            }
        })
    };

    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        let log = seen.lock().unwrap().clone();
        if log.contains("job 1 of 2 finished") {
            break;
        }
        assert!(Instant::now() < deadline, "job 1's finish line never arrived:\n{log}");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    gate.store(true, Ordering::SeqCst);
    let status = wait_for(&mut child, Duration::from_secs(20));
    reader.join().unwrap();

    let log = seen.lock().unwrap().clone();
    assert_eq!(status, Some(0), "the run passes once the held job completes:\n{log}");
    assert_in_order(&log, &["job 1 of 2 finished", "job 2 of 2 finished"]);
    assert!(log.contains("2 of 2 job(s) finished"), "{log}");
}

/// Wait for `child` to end, giving up after `timeout` so a regression fails
/// the test instead of hanging it.
fn wait_for(child: &mut Child, timeout: Duration) -> Option<i32> {
    let deadline = Instant::now() + timeout;
    loop {
        if let Some(status) = child.try_wait().expect("the child can be polled") {
            return status.code();
        }
        assert!(Instant::now() < deadline, "the reporter did not end within {timeout:?}");
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// Verifies: SRS-FUNC-012
#[tokio::test]
async fn the_periodic_line_counts_the_jobs_done_running_and_queued() {
    use sqt_reporter::progress::{JOB_PROGRESS_INTERVAL, JobTracker, spawn_job_progress};

    /// Collects everything the subscriber writes.
    #[derive(Clone, Default)]
    struct Captured(Arc<Mutex<Vec<u8>>>);

    impl std::io::Write for Captured {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(buf);
            Ok(buf.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for Captured {
        type Writer = Captured;
        fn make_writer(&'a self) -> Self::Writer {
            self.clone()
        }
    }

    let captured = Captured::default();
    let subscriber = tracing_subscriber::fmt()
        .with_env_filter(tracing_subscriber::EnvFilter::new("info"))
        .with_writer(captured.clone())
        .with_ansi(false)
        .finish();
    let _guard = tracing::subscriber::set_default(subscriber);

    let tracker = Arc::new(JobTracker::new(3));
    tracker.queued(0);
    tracker.running(0);
    tracker.finished(1);
    tracker.open();
    // A short interval stands in for the 30 s of a real run.
    let ticker = spawn_job_progress(Arc::clone(&tracker), Duration::from_millis(10));
    tokio::time::sleep(Duration::from_millis(60)).await;
    ticker.abort();

    let log = String::from_utf8(captured.0.lock().unwrap().clone()).unwrap();
    assert!(
        log.contains(
            "step 5/9 Job execution and measurement (SRS-SEC-003 activity 3): 1 of 3 job(s) done, \
         1 running, 1 queued"
        ),
        "the periodic line is missing or wrong:\n{log}"
    );
    assert!(JOB_PROGRESS_INTERVAL >= Duration::from_secs(1));
}

/// Verifies: SRS-FUNC-012, SRS-OPS-007
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn preflight_emits_the_step_lines_of_the_steps_it_performs() {
    let url = spawn_runner(Mock::new(docs_with(&["REQ-PRE-1"]))).await;
    let dir = tempfile::tempdir().unwrap();
    let spec = write_spec(dir.path(), "pre.yaml", "REQ-PRE-1", "in.bin");
    let out = dir.path().join("out");
    let config = write_config(dir.path(), &url, &[&spec], &out);

    let output = run_binary(&["preflight", "-c", config.to_str().unwrap()]);
    let log = log_of(&output);

    assert_eq!(output.status.code(), Some(0), "a passing pre-flight exits 0:\n{log}");
    assert_in_order(
        &log,
        &[
            "step 1/9 Configuration and specifications",
            "step 2/9 Runner contract version check",
            "step 3/9 Requirements discovery and baseline",
            "step 4/9 Specification coverage check",
        ],
    );
    let last = step_line(&log, "step 4/9").expect("the coverage step line");
    assert!(last.contains("OK —"), "{last}");
    assert!(last.contains("next: end of pre-flight — no job was submitted"), "{last}");
    // Pre-flight performs no job: the later steps are not reached.
    assert!(step_line(&log, "step 5/9").is_none(), "{log}");
}

/// Verifies: SRS-OPS-007, SRS-FUNC-018
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn preflight_without_docs_passes_and_warns_that_the_matrix_comes_from_the_specs() {
    let url =
        spawn_runner(Mock::new(DocsResponse { documents: vec![], attachments: vec![] })).await;
    let dir = tempfile::tempdir().unwrap();
    let spec = write_spec(dir.path(), "nodocs.yaml", "REQ-PRE-NODOCS", "in.bin");
    let out = dir.path().join("out");
    let config = write_config(dir.path(), &url, &[&spec], &out);

    let output = run_binary(&["preflight", "-c", config.to_str().unwrap()]);
    let log = log_of(&output);

    assert_eq!(output.status.code(), Some(0), "pre-flight passes without docs:\n{log}");
    assert!(
        log.contains(
            "[WARN] Docs endpoint returned 0 documents — no StrictDoc sources found; the \
             traceability matrix will be built from the project's specifications only"
        ),
        "pre-flight must warn that the matrix is built from the specs only:\n{log}"
    );
}

/// Verifies: SRS-FUNC-011, SRS-FUNC-012
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn one_run_command_from_config_and_specs_produces_the_complete_output_set() {
    let url = spawn_runner(Mock::new(docs_with(&["REQ-ONE-1"]))).await;
    let dir = tempfile::tempdir().unwrap();
    let spec = write_spec(dir.path(), "one.yaml", "REQ-ONE-1", "in.bin");
    let out = dir.path().join("out");
    let config = write_config(dir.path(), &url, &[&spec], &out);

    // One command, from the configuration and the specifications alone: no
    // manual step outside the SQT (SRS-FUNC-011).
    let output = Command::new(env!("CARGO_BIN_EXE_sqt-reporter"))
        .args(["run", "-c", config.to_str().unwrap()])
        .env_clear()
        .output()
        .expect("the sqt-reporter binary runs");
    assert_eq!(output.status.code(), Some(0), "one run exits 0:\n{}", log_of(&output));

    let run_dir = only_run_dir(&out);
    for file in [
        "report.json",
        "report.pdf",
        "traceability.json",
        "traceability.txt",
        "evidence/manifest.json",
        "qdp.zip",
        "COMPLETE",
    ] {
        let path = run_dir.join(file);
        assert!(path.is_file(), "{file} missing from {}", run_dir.display());
        assert!(std::fs::metadata(&path).unwrap().len() > 0, "{file} is empty");
    }
    // The evidence of the job the Runner ran is in the run directory too.
    let evidence: Vec<PathBuf> = std::fs::read_dir(run_dir.join("evidence/runner"))
        .expect("the Runner responses are kept as evidence")
        .map(|e| e.unwrap().path())
        .collect();
    assert!(!evidence.is_empty(), "no Runner response was kept as evidence");

    let report: serde_json::Value =
        serde_json::from_slice(&std::fs::read(run_dir.join("report.json")).unwrap()).unwrap();
    assert_eq!(report["summary"]["passed"], 1, "{report}");
    let qdp = std::fs::File::open(run_dir.join("qdp.zip")).unwrap();
    let mut archive = zip::ZipArchive::new(qdp).expect("qdp.zip is a zip archive");
    assert!(
        (0..archive.len())
            .any(|i| archive.by_index(i).unwrap().name().unwrap().as_ref() == "report.json"),
        "qdp.zip does not contain report.json"
    );
}
