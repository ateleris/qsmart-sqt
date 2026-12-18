// SPDX-FileCopyrightText: 2026 Ateleris GmbH
// SPDX-License-Identifier: ESA-PL-permissive-2.4

//! Output and evidence integrity (#157): evidence write failures fail the
//! gate, the COMPLETE marker is written last and only on success, a bad `-o`
//! target is refused before any job runs, QDP contains every file, the
//! per-outcome evidence carries its schema version, a closed stdout does not
//! change the exit code, and two runs with the same inputs submit their jobs
//! in the same order.

use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    process::{Command, Output, Stdio},
    sync::{Arc, Mutex},
};

use axum::{
    Json, Router,
    extract::{Path as AxPath, State},
    routing::{get, post},
};
use sqt_reporter::{
    constraint::{Constraint, ConstraintOutcome, Op},
    evidence::{COMPLETE_MARKER, EvidenceStore, RunDir},
    metrics::Target,
    outputs,
    report::{self, ConfigSummary, SCHEMA_VERSION},
    specs::{RunResult, SpecResult, TestSpec},
};
use sqt_types::{
    AcceptedStatus, DocsResponse, JobAccepted, JobMetrics, JobRequest, JobStatus,
    JobStatusResponse, VersionResponse, WorkloadType,
};

// ---------------------------------------------------------------------------
// Mock Runner
// ---------------------------------------------------------------------------

/// A Runner that accepts every job, records the submissions in order and
/// completes each job with `return_code = 0`.
#[derive(Clone, Default)]
struct MockRunner {
    /// `(job_id, request)` in submission order.
    jobs: Arc<Mutex<Vec<(String, JobRequest)>>>,
}

impl MockRunner {
    /// `(use_case, input)` of every submission, in submission order.
    fn submissions(&self) -> Vec<(String, Option<String>)> {
        self.jobs
            .lock()
            .unwrap()
            .iter()
            .map(|(_, req)| {
                let use_case = serde_json::to_value(&req.use_case)
                    .ok()
                    .and_then(|v| v.as_str().map(str::to_owned))
                    .unwrap_or_default();
                let input = req.input.as_ref().map(|i| i.data.clone());
                (use_case, input)
            })
            .collect()
    }

    /// Forget the recorded submissions, to compare a second run against the
    /// first.
    fn clear(&self) {
        self.jobs.lock().unwrap().clear();
    }
}

async fn mock_version() -> Json<VersionResponse> {
    Json(VersionResponse {
        api_version: "3.0".into(),
        runner_version: "0.1.0-test".into(),
        target_id: "test-x86".into(),
        os: "linux".into(),
        toolchain_versions: HashMap::new(),
        max_concurrent_jobs: Some(1),
        max_input_bytes: 64 * 1024 * 1024,
    })
}

async fn mock_docs() -> Json<DocsResponse> {
    Json(DocsResponse { documents: vec![], attachments: vec![] })
}

async fn mock_submit(
    State(mock): State<MockRunner>,
    Json(request): Json<JobRequest>,
) -> Json<JobAccepted> {
    let mut jobs = mock.jobs.lock().unwrap();
    let job_id = format!("job-{}", jobs.len() + 1);
    jobs.push((job_id.clone(), request));
    Json(JobAccepted {
        job_id,
        status: AcceptedStatus::Accepted,
        queue_position: 0,
        created_at: "2026-01-01T00:00:00Z".into(),
    })
}

async fn mock_status(
    State(mock): State<MockRunner>,
    AxPath(job_id): AxPath<String>,
) -> Json<JobStatusResponse> {
    let request = mock
        .jobs
        .lock()
        .unwrap()
        .iter()
        .find(|(id, _)| *id == job_id)
        .map(|(_, req)| req.clone())
        .expect("a submitted job");
    Json(JobStatusResponse {
        job_id,
        use_case: request.use_case,
        mode: request.mode,
        repetitions: request.repetitions,
        status: JobStatus::Complete,
        queue_position: None,
        created_at: "2026-01-01T00:00:00Z".into(),
        started_at: Some("2026-01-01T00:00:01Z".into()),
        completed_at: Some("2026-01-01T00:00:02Z".into()),
        error: None,
        tags: None,
        hardware: None,
        metrics: JobMetrics {
            return_code: Some(0),
            time_avg_ms: Some(50.0),
            memory_peak_rss_kb: Some(1024.0),
            ..Default::default()
        },
        output: None,
        asan_findings: None,
        profile: None,
        tool_errors: Vec::new(),
    })
}

/// Spawn the mock Runner on an ephemeral port; returns its URL and state.
async fn spawn_mock_runner() -> (String, MockRunner) {
    let mock = MockRunner::default();
    let app = Router::new()
        .route("/api/v1/version", get(mock_version))
        .route("/api/v1/docs", get(mock_docs))
        .route("/api/v1/jobs", post(mock_submit))
        .route("/api/v1/jobs/{job_id}", get(mock_status))
        .with_state(mock.clone());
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

/// A one-spec configuration pointing at `url`, writing to `out`.
fn write_config(dir: &Path, name: &str, url: &str, specs: &[&Path], out: &Path) -> PathBuf {
    use std::fmt::Write as _;
    let files = specs.iter().fold(String::new(), |mut s, p| {
        let _ = writeln!(s, "    - \"{}\"", p.display());
        s
    });
    let path = dir.join(name);
    write_file(
        &path,
        &format!(
            "project:\n  name: Integrity\n  version: \"1.0.0\"\ntest_specs:\n  files:\n{files}\
             runner:\n  url: \"{url}\"\n  retry_max: 0\n  retry_backoff_initial_secs: 0\n  \
             max_concurrent_jobs: 1\n\
             report:\n  output_dir: \"{}\"\n",
            out.display()
        ),
    );
    path
}

/// A spec file whose `return_code == 0` constraint passes against the mock.
fn write_spec(dir: &Path, name: &str, uid: &str, use_case: &str, input: &str) -> PathBuf {
    let path = dir.join(name);
    write_file(
        &path,
        &format!(
            "requirement_uid: {uid}\nuse_case: {use_case}\ninput:\n  text: \"{input}\"\nconstraints:\n  \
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

/// Run the binary with a stdout pipe whose read end is closed immediately:
/// every write to stdout fails with `EPIPE`.
fn run_binary_closed_stdout(args: &[&str]) -> Output {
    let mut child = Command::new(env!("CARGO_BIN_EXE_sqt-reporter"))
        .args(args)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("the sqt-reporter binary runs");
    // Close the read end of the child's stdout before it writes anything.
    drop(child.stdout.take());
    child.wait_with_output().expect("the binary ends")
}

/// The only run directory under `<out>/runs/`.
fn only_run_dir(out: &Path) -> PathBuf {
    let mut dirs: Vec<PathBuf> =
        std::fs::read_dir(out.join("runs")).unwrap().map(|e| e.unwrap().path()).collect();
    dirs.retain(|p| p.is_dir());
    assert_eq!(dirs.len(), 1, "exactly one run directory expected: {dirs:?}");
    dirs.remove(0)
}

fn sha256_hex(data: &[u8]) -> String {
    use sha2::Digest as _;
    use std::fmt::Write as _;
    sha2::Sha256::digest(data).iter().fold(String::new(), |mut hex, b| {
        let _ = write!(hex, "{b:02x}");
        hex
    })
}

fn provenance() -> report::RunProvenance {
    report::RunProvenance {
        sqt_version: env!("CARGO_PKG_VERSION").to_owned(),
        runner_version: "0.1.0-test".into(),
        runner_target_id: "test-x86".into(),
        runner_os: "linux".into(),
        runner_toolchain_versions: HashMap::new(),
        config_summary: ConfigSummary {
            project_name: "test".into(),
            project_version: "1.0.0".into(),
            runner_url: "http://127.0.0.1:1".into(),
            token_env: None,
            max_concurrent_jobs: 1,
            max_concurrent_jobs_configured: 1,
            runner_max_concurrent_jobs: None,
        },
        api_profile: None,
    }
}

fn passing_run(uid: &str) -> RunResult {
    let mut spec = TestSpec {
        requirement_uid: uid.to_owned(),
        workload_type: WorkloadType::Regression,
        constraints: vec![Constraint::return_code(Op::Eq, 0)],
        ..TestSpec::default()
    };
    spec.target = Target::default();
    let outcome = ConstraintOutcome {
        passed: true,
        actual: 0.0,
        expected: 0.0,
        message: "0 == 0: PASS".into(),
        evidence: HashMap::new(),
    };
    RunResult {
        results: vec![SpecResult::new(spec, vec![outcome])],
        timestamp: "2026-01-01T00:00:00Z".into(),
        config_version: "1.0.0".into(),
        interrupted: false,
        requirement_set: None,
        discovery: None,
        workloads: Vec::new(),
        api_profile: None,
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

/// Verifies: SRS-FUNC-002, SRS-RES-001, SRS-FUNC-008
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn invalid_output_target_is_refused_before_any_job_is_submitted() {
    let (url, mock) = spawn_mock_runner().await;
    let dir = tempfile::tempdir().unwrap();
    let spec = write_spec(dir.path(), "pass.yaml", "REQ-OUT-1", "regression", "in.bin");
    let out = dir.path().join("out");
    let config = write_config(dir.path(), "config.yaml", &url, &[&spec], &out);
    let bad_target = dir.path().join("missing-dir/report.json");

    let output =
        run_binary(&["run", "-c", config.to_str().unwrap(), "-o", bad_target.to_str().unwrap()]);

    assert_eq!(output.status.code(), Some(1), "a bad -o target exits 1");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("missing-dir"), "the message must name the target: {stderr}");
    assert!(mock.submissions().is_empty(), "no job may be submitted");
    assert!(!out.join("runs").exists(), "no run directory may be created");
}

/// Verifies: SRS-FUNC-008, SRS-OPS-001
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_unwritable_run_directory_exits_nonzero_with_a_message() {
    let (url, mock) = spawn_mock_runner().await;
    let dir = tempfile::tempdir().unwrap();
    let spec = write_spec(dir.path(), "pass.yaml", "REQ-WRITE-1", "regression", "in.bin");
    let out = dir.path().join("out");
    // A regular file where the `runs/` directory must go makes the run fail
    // before any job is submitted.
    write_file(&out.join("runs"), "not a directory");
    let config = write_config(dir.path(), "config.yaml", &url, &[&spec], &out);

    let output = run_binary(&["run", "-c", config.to_str().unwrap()]);

    assert_eq!(output.status.code(), Some(1), "a failed output write exits 1");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("runs"), "the message must name the path: {stderr}");
    assert!(mock.submissions().is_empty(), "no job may be submitted");
}

/// Verifies: SRS-OPS-001
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn closed_stdout_keeps_the_normal_exit_code() {
    let (url, _mock) = spawn_mock_runner().await;
    let dir = tempfile::tempdir().unwrap();
    let pass = write_spec(dir.path(), "pass.yaml", "REQ-PIPE-1", "regression", "in.bin");
    let fail_spec = dir.path().join("fail.yaml");
    write_file(
        &fail_spec,
        "requirement_uid: REQ-PIPE-2\nuse_case: regression\ninput:\n  text: \"in.bin\"\nconstraints:\n  \
         - metric: return_code\n    operator: eq\n    value: 1\n",
    );

    // A passing run exits 0 even though its stdout is a closed pipe.
    let out_ok = dir.path().join("out-ok");
    let config_ok = write_config(dir.path(), "ok.yaml", &url, &[&pass], &out_ok);
    let output = run_binary_closed_stdout(&["run", "-c", config_ok.to_str().unwrap()]);
    assert_eq!(output.status.code(), Some(0), "closed stdout must not turn exit 0 into 101");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(!stderr.contains("panicked"), "the binary must not panic: {stderr}");

    // A failing run exits 1, not 101.
    let out_fail = dir.path().join("out-fail");
    let config_fail = write_config(dir.path(), "fail.yaml", &url, &[&fail_spec], &out_fail);
    let output = run_binary_closed_stdout(&["run", "-c", config_fail.to_str().unwrap()]);
    assert_eq!(output.status.code(), Some(1), "closed stdout must not turn exit 1 into 101");
}

/// Verifies: SRS-FUNC-008, SRS-FUNC-009, SRS-DATA-001, SRS-OPS-001
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_successful_run_writes_the_complete_marker_and_schema_versions() {
    let (url, _mock) = spawn_mock_runner().await;
    let dir = tempfile::tempdir().unwrap();
    let spec = write_spec(dir.path(), "pass.yaml", "REQ-MARK-1", "regression", "in.bin");
    let out = dir.path().join("out");
    let config = write_config(dir.path(), "config.yaml", &url, &[&spec], &out);

    let output = run_binary(&["run", "-c", config.to_str().unwrap()]);
    assert!(output.status.success(), "the run passes: {}", String::from_utf8_lossy(&output.stderr));

    let run = only_run_dir(&out);
    let marker_path = run.join(COMPLETE_MARKER);
    let marker: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&marker_path).expect("COMPLETE marker exists"))
            .unwrap();
    let manifest = std::fs::read(run.join("evidence/manifest.json")).unwrap();
    assert_eq!(marker["manifest_sha256"], sha256_hex(&manifest));
    assert_eq!(marker["run_id"], run.file_name().unwrap().to_string_lossy().as_ref());

    let report: serde_json::Value =
        serde_json::from_slice(&std::fs::read(run.join("report.json")).unwrap()).unwrap();
    assert_eq!(report["schema_version"], SCHEMA_VERSION);
    assert!(report["summary"].get("output_errors").is_none());

    let outcome_path = run.join("evidence/outcomes/001-REQ-MARK-1.json");
    let outcome: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&outcome_path).unwrap()).unwrap();
    assert_eq!(outcome["schema_version"], SCHEMA_VERSION);
    assert_eq!(outcome["requirement_uid"], "REQ-MARK-1");

    // The QDP holds every output of the run directory, and not COMPLETE (it
    // is written after the archive).
    let mut archive =
        zip::ZipArchive::new(std::fs::File::open(run.join("qdp.zip")).unwrap()).unwrap();
    let mut names: Vec<String> = (0..archive.len())
        .map(|i| archive.by_index(i).unwrap().name().unwrap().into_owned())
        .collect();
    names.sort();
    assert!(names.contains(&"report.json".to_owned()), "{names:?}");
    assert!(names.contains(&"report.pdf".to_owned()), "{names:?}");
    assert!(names.contains(&"evidence/manifest.json".to_owned()), "{names:?}");
    assert!(names.contains(&"evidence/outcomes/001-REQ-MARK-1.json".to_owned()), "{names:?}");
    assert!(!names.contains(&COMPLETE_MARKER.to_owned()), "{names:?}");
}

/// Verifies: SRS-FUNC-008, SRS-OPS-001
#[test]
fn a_failed_evidence_write_fails_the_gate_and_is_reported() {
    let dir = tempfile::tempdir().unwrap();
    let run_dir = RunDir::create(dir.path()).unwrap();
    let mut store = EvidenceStore::new(run_dir).unwrap();
    // A directory where the outcome file must go makes the write fail.
    std::fs::create_dir_all(store.run().path.join("evidence/outcomes/001-REQ-WRITE.json")).unwrap();
    let mut result = passing_run("REQ-WRITE");

    let (rep, written) = outputs::write_run_outputs(&mut result, provenance(), &mut store, None);

    let errors = rep.summary.output_errors.join("\n");
    assert!(errors.contains("001-REQ-WRITE.json"), "the message must name the file: {errors}");
    assert!(rep.summary.is_gate_failure(false), "a write failure must fail the gate");
    assert_eq!(report::exit_code(false, &rep.summary), 1);
    assert_eq!(report::exit_code(true, &rep.summary), 2);
    assert!(written.complete.is_none(), "no COMPLETE marker after a failed write");
    assert!(!written.run_dir.join(COMPLETE_MARKER).exists());
    // Everything that could still be written was written.
    assert!(written.report_json.is_file(), "report.json is still written");
    assert!(written.run_dir.join("report.pdf").is_file(), "report.pdf is still written");
    assert!(written.qdp.is_file(), "qdp.zip is still written");
    let text = report::render_terminal(&rep, &written.run_dir);
    assert!(text.contains("OUTPUT FAILURE"), "{text}");
    assert!(text.contains("001-REQ-WRITE.json"), "{text}");
}

/// Verifies: SRS-FUNC-008, SRS-FUNC-009, SRS-OPS-001
#[test]
fn an_evidence_failure_recorded_during_the_run_reaches_the_report_and_blocks_complete() {
    let dir = tempfile::tempdir().unwrap();
    let run_dir = RunDir::create(dir.path()).unwrap();
    let mut store = EvidenceStore::new(run_dir).unwrap();
    let message = "cannot persist Runner response 0001-get_version.json: disk full".to_owned();
    store.record_failure(message.clone());
    let mut result = passing_run("REQ-LOST");

    let (rep, written) = outputs::write_run_outputs(&mut result, provenance(), &mut store, None);

    assert_eq!(rep.summary.output_errors.as_slice(), std::slice::from_ref(&message));
    assert!(rep.summary.is_gate_failure(false));
    assert_eq!(report::exit_code(false, &rep.summary), 1);
    assert!(written.complete.is_none(), "incomplete evidence must not get a COMPLETE marker");
    let json: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&written.report_json).unwrap()).unwrap();
    assert_eq!(json["summary"]["output_errors"][0], message);
}

/// Verifies: SRS-FUNC-007, SRS-REL-004, SRS-DATA-001
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn two_runs_with_the_same_inputs_job_evidence_and_report_order_match() {
    let (url, mock) = spawn_mock_runner().await;
    let dir = tempfile::tempdir().unwrap();
    let a = write_spec(dir.path(), "a.yaml", "REQ-ORDER-A", "regression", "a.bin");
    let b = write_spec(dir.path(), "b.yaml", "REQ-ORDER-B", "classification", "b.bin");
    let c = write_spec(dir.path(), "c.yaml", "REQ-ORDER-C", "object_detection", "c.bin");

    let mut orders = Vec::new();
    let mut outcome_names = Vec::new();
    let mut report_rows = Vec::new();
    for run in 0..2 {
        mock.clear();
        let out = dir.path().join(format!("out-{run}"));
        let config =
            write_config(dir.path(), &format!("config-{run}.yaml"), &url, &[&a, &b, &c], &out);
        let output = run_binary(&["run", "-c", config.to_str().unwrap()]);
        assert!(
            output.status.success(),
            "run {run} passes: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        orders.push(mock.submissions());

        let run_dir = only_run_dir(&out);
        let mut outcomes: Vec<String> = std::fs::read_dir(run_dir.join("evidence/outcomes"))
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        outcomes.sort();
        outcome_names.push(outcomes);

        let report: serde_json::Value =
            serde_json::from_slice(&std::fs::read(run_dir.join("report.json")).unwrap()).unwrap();
        report_rows.push(
            report["results"]
                .as_array()
                .unwrap()
                .iter()
                .map(|r| r["requirement_uid"].as_str().unwrap().to_owned())
                .collect::<Vec<_>>(),
        );
    }

    assert_eq!(orders[0], orders[1], "job submission order must be identical");
    assert_eq!(
        orders[0],
        [
            ("regression".to_owned(), Some("a.bin".to_owned())),
            ("classification".to_owned(), Some("b.bin".to_owned())),
            ("object_detection".to_owned(), Some("c.bin".to_owned())),
        ],
        "jobs must follow the spec list, not HashMap order"
    );
    assert_eq!(outcome_names[0], outcome_names[1], "evidence numbering must be identical");
    assert_eq!(
        outcome_names[0],
        ["001-REQ-ORDER-A.json", "002-REQ-ORDER-B.json", "003-REQ-ORDER-C.json"]
    );
    assert_eq!(report_rows[0], report_rows[1], "report rows must be identical");
    assert_eq!(report_rows[0], ["REQ-ORDER-A", "REQ-ORDER-B", "REQ-ORDER-C"]);
}
