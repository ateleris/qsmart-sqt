// SPDX-FileCopyrightText: 2026 Ateleris GmbH
// SPDX-License-Identifier: ESA-PL-permissive-2.4

//! Run-lifecycle behaviour the SRS and the ADD require, against a mock Runner:
//! pre-flight checks the contract version (SRS-OPS-007, ADD LLR-017), a run
//! that stops before evaluation still reports every specification (SRS-OPS-003,
//! ADD LLR-031), and a termination signal awaits the jobs already running
//! (SRS-OPS-008).

use std::{
    collections::{HashMap, HashSet},
    fmt::Write as _,
    io::Write as _,
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};

use axum::{
    Json, Router,
    extract::Path,
    routing::{get, post},
};
use sqt_reporter::{api, config, evidence, orchestrator, outputs, preflight, report, specs};
use sqt_types::{
    DocsResponse, JobAccepted, JobMetrics, JobStatus, JobStatusResponse, MeasurementMode,
    VersionResponse, WorkloadType,
};
use tokio_util::sync::CancellationToken;

/// What the mock Runner saw and how it behaves.
struct Mock {
    api_version: &'static str,
    /// What `/version` declares for `max_concurrent_jobs` (SRS-PERF-002).
    max_concurrent_jobs: Option<u32>,
    /// What `/version` declares for `max_input_bytes` (#58).
    max_input_bytes: u64,
    /// Polls of a job before it reports `complete`; `usize::MAX` never does.
    complete_after: usize,
    /// How long a status poll takes before it answers, so that overlapping
    /// jobs are observable in `max_in_flight`.
    poll_delay: Duration,
    submitted: AtomicUsize,
    polls: Mutex<HashMap<String, usize>>,
    /// Jobs submitted but not yet terminal, and the most ever at once.
    in_flight: Mutex<HashSet<String>>,
    max_in_flight: AtomicUsize,
}

fn status(job_id: &str, status: JobStatus) -> JobStatusResponse {
    let done = status == JobStatus::Complete;
    JobStatusResponse {
        job_id: job_id.into(),
        use_case: WorkloadType::Regression,
        mode: MeasurementMode::Latency,
        repetitions: 1,
        status,
        queue_position: None,
        created_at: "2026-01-01T00:00:00Z".into(),
        started_at: Some("2026-01-01T00:00:01Z".into()),
        completed_at: done.then(|| "2026-01-01T00:00:02Z".into()),
        error: None,
        tags: None,
        hardware: None,
        metrics: if done {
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

async fn spawn(mock: Arc<Mock>) -> String {
    let (m1, m2, m3) = (mock.clone(), mock.clone(), mock.clone());
    let api_version = m1.api_version;
    let declared = m1.max_concurrent_jobs;
    let max_input_bytes = m1.max_input_bytes;
    let app = Router::new()
        .route(
            "/api/v1/version",
            get(move || async move {
                Json(VersionResponse {
                    api_version: api_version.into(),
                    runner_version: "0.1.0-test".into(),
                    target_id: "test-x86".into(),
                    os: "linux".into(),
                    toolchain_versions: HashMap::new(),
                    max_concurrent_jobs: declared,
                    max_input_bytes,
                })
            }),
        )
        .route(
            "/api/v1/docs",
            get(|| async { Json(DocsResponse { documents: vec![], attachments: vec![] }) }),
        )
        .route(
            "/api/v1/jobs",
            post(move || async move {
                let n = m2.submitted.fetch_add(1, Ordering::SeqCst) + 1;
                let job_id = format!("job-{n}");
                {
                    let mut live = m2.in_flight.lock().unwrap();
                    live.insert(job_id.clone());
                    m2.max_in_flight.fetch_max(live.len(), Ordering::SeqCst);
                }
                Json(JobAccepted {
                    job_id,
                    status: sqt_types::AcceptedStatus::Accepted,
                    queue_position: 0,
                    created_at: "2026-01-01T00:00:00Z".into(),
                })
            }),
        )
        .route(
            "/api/v1/jobs/{job_id}",
            get(move |Path(job_id): Path<String>| async move {
                if !m3.poll_delay.is_zero() {
                    tokio::time::sleep(m3.poll_delay).await;
                }
                let polls = {
                    let mut p = m3.polls.lock().unwrap();
                    let n = p.entry(job_id.clone()).or_default();
                    *n += 1;
                    *n
                };
                let s = if polls > m3.complete_after {
                    JobStatus::Complete
                } else {
                    JobStatus::Running
                };
                if s.is_terminal() {
                    m3.in_flight.lock().unwrap().remove(&job_id);
                }
                Json(status(&job_id, s))
            }),
        );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    format!("http://{addr}")
}

fn mock_with(
    api_version: &'static str,
    max_concurrent_jobs: Option<u32>,
    complete_after: usize,
    poll_delay: Duration,
) -> Arc<Mock> {
    Arc::new(Mock {
        api_version,
        max_concurrent_jobs,
        max_input_bytes: 64 * 1024 * 1024,
        complete_after,
        poll_delay,
        submitted: AtomicUsize::new(0),
        polls: Mutex::new(HashMap::new()),
        in_flight: Mutex::new(HashSet::new()),
        max_in_flight: AtomicUsize::new(0),
    })
}

fn mock(api_version: &'static str, complete_after: usize) -> Arc<Mock> {
    mock_with(api_version, None, complete_after, Duration::ZERO)
}

/// A mock Runner that declares it runs `max_concurrent_jobs` jobs at once
/// (SRS-PERF-002), completes each job on its first poll, and counts how many
/// jobs were in flight at once.
fn mock_declaring(api_version: &'static str, max_concurrent_jobs: u32) -> Arc<Mock> {
    mock_with(api_version, Some(max_concurrent_jobs), 0, Duration::from_millis(100))
}

/// A configuration with one spec per workload type in `workloads`, each with
/// two constraints; one job in flight at a time, polled every second.
fn config_for(url: &str, dir: &std::path::Path, workloads: &[&str]) -> config::SqtConfig {
    let mut files = String::new();
    for (i, w) in workloads.iter().enumerate() {
        let spec = dir.join(format!("s{i}.spec.yaml"));
        std::fs::write(
            &spec,
            format!(
                "requirement_uid: REQ-C-{i}\nuse_case: {w}\nconstraints:\n  - metric: return_code\n    operator: eq\n    value: 0\n  - metric: return_code\n    operator: lte\n    value: 0\n"
            ),
        )
        .unwrap();
        let _ = writeln!(files, "    - \"{}\"", spec.display());
    }
    let cfg = dir.join("sqt-reporter.yaml");
    let mut f = std::fs::File::create(&cfg).unwrap();
    write!(
        f,
        "project:\n  name: C\n  version: \"1.0\"\ntest_specs:\n  files:\n{files}runner:\n  url: \"{url}\"\n  max_concurrent_jobs: 1\n  retry_max: 0\n  retry_backoff_initial_secs: 0\n  poll_interval_initial_secs: 1\n  poll_interval_max_secs: 1\nreport:\n  output_dir: \"{}\"\n",
        dir.join("out").display()
    )
    .unwrap();
    config::load_config(&cfg).unwrap()
}

fn client_for(cfg: &config::SqtConfig) -> api::ApiClient {
    api::ApiClient::new(&cfg.runner.url, None, (&cfg.runner).into()).unwrap()
}

/// A configuration with `jobs` distinct jobs (one specification per distinct
/// input) and the given `max_concurrent_jobs`.
fn config_with_jobs(
    url: &str,
    dir: &std::path::Path,
    jobs: usize,
    max_concurrent_jobs: u32,
) -> config::SqtConfig {
    let mut files = String::new();
    for i in 0..jobs {
        let spec = dir.join(format!("j{i}.spec.yaml"));
        std::fs::write(
            &spec,
            format!(
                "requirement_uid: REQ-J-{i}\nuse_case: regression\ninput:\n  text: \"in-{i}.bin\"\nconstraints:\n  - metric: return_code\n    operator: eq\n    value: 0\n"
            ),
        )
        .unwrap();
        let _ = writeln!(files, "    - \"{}\"", spec.display());
    }
    let cfg = dir.join("sqt-reporter.yaml");
    let mut f = std::fs::File::create(&cfg).unwrap();
    write!(
        f,
        "project:\n  name: C\n  version: \"1.0\"\ntest_specs:\n  files:\n{files}runner:\n  url: \"{url}\"\n  max_concurrent_jobs: {max_concurrent_jobs}\n  retry_max: 0\n  retry_backoff_initial_secs: 0\n  poll_interval_initial_secs: 1\n  poll_interval_max_secs: 1\nreport:\n  output_dir: \"{}\"\n",
        dir.join("out").display()
    )
    .unwrap();
    config::load_config(&cfg).unwrap()
}

fn load(cfg: &config::SqtConfig) -> Vec<specs::TestSpec> {
    specs::loader::load_specs(
        &cfg.test_specs.files,
        cfg.runner.job_timeout_secs,
        cfg.runner.job_safety_timeout_secs,
    )
    .unwrap()
}

/// Verifies: SRS-OPS-007, SRS-IF-008
#[tokio::test]
async fn preflight_refuses_an_incompatible_contract_version() {
    let m = mock("2.1", 0);
    let url = spawn(m.clone()).await;
    let dir = tempfile::tempdir().unwrap();
    let cfg = config_for(&url, dir.path(), &["regression"]);

    let result = preflight::preflight(&cfg, &client_for(&cfg)).await;

    assert!(result.is_err(), "pre-flight must fail on an incompatible contract version");
    assert_eq!(m.submitted.load(Ordering::SeqCst), 0);
}

/// Verifies: SRS-IF-007
#[tokio::test]
async fn a_run_refuses_a_runner_that_declares_zero_concurrency() {
    // The contract says `minimum: 1`, so a declared 0 is a non-conformant
    // `/version` response and must stop the run before any job is submitted.
    let m = mock_with("3.0", Some(0), 0, Duration::ZERO);
    let url = spawn(m.clone()).await;
    let dir = tempfile::tempdir().unwrap();
    let cfg = config_for(&url, dir.path(), &["regression"]);
    let specs = load(&cfg);
    let client = client_for(&cfg);
    let mut store =
        evidence::EvidenceStore::new(evidence::RunDir::create(&cfg.report.output_dir).unwrap())
            .unwrap();

    let err = orchestrator::run(&specs, &client, &cfg, CancellationToken::new(), &mut store)
        .await
        .expect_err("a declared 0 is non-conformant");
    assert!(format!("{err:#}").contains("max_concurrent_jobs"), "{err:#}");
    assert_eq!(m.submitted.load(Ordering::SeqCst), 0, "no job is submitted");
}

/// Verifies: SRS-IF-007, SRS-OPS-007
#[tokio::test]
async fn preflight_refuses_a_runner_that_declares_zero_concurrency() {
    let m = mock_with("3.0", Some(0), 0, Duration::ZERO);
    let url = spawn(m.clone()).await;
    let dir = tempfile::tempdir().unwrap();
    let cfg = config_for(&url, dir.path(), &["regression"]);

    let result = preflight::preflight(&cfg, &client_for(&cfg)).await;

    assert!(result.is_err(), "pre-flight must fail on a non-conformant /version");
    assert_eq!(m.submitted.load(Ordering::SeqCst), 0);
}

/// Verifies: SRS-PERF-002
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_session_holds_the_bound_the_runner_declares() {
    // Eight jobs are configured, but the Runner says it runs one at a time.
    let m = mock_declaring("3.0", 1);
    let url = spawn(m.clone()).await;
    let dir = tempfile::tempdir().unwrap();
    let cfg = config_with_jobs(&url, dir.path(), 8, 8);
    let specs = load(&cfg);
    let client = client_for(&cfg);
    let mut store =
        evidence::EvidenceStore::new(evidence::RunDir::create(&cfg.report.output_dir).unwrap())
            .unwrap();

    let (result, provenance) =
        orchestrator::run(&specs, &client, &cfg, CancellationToken::new(), &mut store)
            .await
            .unwrap();

    assert_eq!(result.results.len(), 8, "every configured job ran");
    assert!(result.results.iter().all(|r| r.passed), "every job completed");
    assert_eq!(
        m.max_in_flight.load(Ordering::SeqCst),
        1,
        "the declared bound of 1 must keep the jobs from overlapping on the Runner"
    );

    // The report records the effective bound actually used, the configured one
    // and the Runner's declaration.
    let report = report::Report::from_run_result(&result, provenance);
    let json = serde_json::to_value(&report).unwrap();
    let summary = &json["provenance"]["config_summary"];
    assert_eq!(summary["max_concurrent_jobs"], 1, "the bound the run used");
    assert_eq!(summary["max_concurrent_jobs_configured"], 8, "the configured bound");
    assert_eq!(summary["runner_max_concurrent_jobs"], 1, "the Runner-declared bound");
}

/// Verifies: SRS-PERF-001, SRS-PERF-002
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_concurrency_probe_sees_jobs_overlap_when_the_bound_allows_it() {
    // The control for the test above: with a bound of 8 the same probe must see
    // the jobs overlap, so a probe that always reads 1 cannot pass it.
    let m = mock_declaring("3.0", 8);
    let url = spawn(m.clone()).await;
    let dir = tempfile::tempdir().unwrap();
    let cfg = config_with_jobs(&url, dir.path(), 8, 8);
    let specs = load(&cfg);
    let client = client_for(&cfg);
    let mut store =
        evidence::EvidenceStore::new(evidence::RunDir::create(&cfg.report.output_dir).unwrap())
            .unwrap();

    let (result, _) =
        orchestrator::run(&specs, &client, &cfg, CancellationToken::new(), &mut store)
            .await
            .unwrap();

    assert_eq!(result.results.len(), 8);
    assert!(
        m.max_in_flight.load(Ordering::SeqCst) > 1,
        "with a bound of 8 the probe must observe overlapping jobs"
    );
}

/// Verifies: SRS-OPS-003, SRS-FUNC-009
#[tokio::test]
async fn a_run_that_stops_before_evaluation_still_reports_every_spec() {
    let m = mock("2.1", 0);
    let url = spawn(m.clone()).await;
    let dir = tempfile::tempdir().unwrap();
    let cfg = config_for(&url, dir.path(), &["regression", "classification"]);
    let specs = load(&cfg);
    let client = client_for(&cfg);
    let mut store =
        evidence::EvidenceStore::new(evidence::RunDir::create(&cfg.report.output_dir).unwrap())
            .unwrap();

    let err = orchestrator::run(&specs, &client, &cfg, CancellationToken::new(), &mut store)
        .await
        .expect_err("an incompatible contract version stops the run");
    let reason = format!("{err:#}");
    let (mut result, provenance) =
        orchestrator::blocked_run(&specs, &cfg, &reason, None, false, None, None);
    let (rep, written) = outputs::write_run_outputs(&mut result, provenance, &mut store, None);
    let text = report::render_terminal(&rep, &written.run_dir);

    assert_eq!(m.submitted.load(Ordering::SeqCst), 0);
    assert!(written.report_json.exists(), "the report is written for the aborted run");
    for uid in ["REQ-C-0", "REQ-C-1"] {
        let line =
            text.lines().find(|l| l.starts_with(uid)).unwrap_or_else(|| panic!("{uid}: {text}"));
        assert!(line.ends_with("BLOCKED"), "{line}");
    }
    assert!(text.contains("0/2 specs passed"), "{text}");
    assert!(
        text.contains("0/4 constraints passed"),
        "every declared constraint is counted: {text}"
    );
    assert!(text.contains(&written.run_dir.display().to_string()), "evidence location: {text}");
    assert!(text.contains("incompatible"), "the reason is shown: {text}");
}

/// Verifies: SRS-OPS-003, SRS-DATA-003, SRS-OPS-008
#[tokio::test]
async fn a_stopped_run_keeps_the_runner_version_and_the_signal() {
    let m = mock("2.1", 0);
    let url = spawn(m.clone()).await;
    let dir = tempfile::tempdir().unwrap();
    let cfg = config_for(&url, dir.path(), &["regression"]);
    let specs = load(&cfg);
    let client = client_for(&cfg);
    let mut store =
        evidence::EvidenceStore::new(evidence::RunDir::create(&cfg.report.output_dir).unwrap())
            .unwrap();
    // A termination signal arrived before the version check stops the run.
    let shutdown = CancellationToken::new();
    shutdown.cancel();

    let stopped = orchestrator::run_with_abort(
        &specs,
        &client,
        &cfg,
        shutdown,
        CancellationToken::new(),
        &mut store,
    )
    .await
    .expect_err("an incompatible contract version stops the run");
    assert!(stopped.interrupted, "the signal is reported with the stop");
    let version = stopped.version.as_ref().expect("/version answered before the stop");
    assert_eq!(version.api_version, "2.1");

    let (result, provenance) = orchestrator::blocked_run(
        &specs,
        &cfg,
        &stopped.to_string(),
        stopped.version.as_ref(),
        stopped.interrupted,
        stopped.requirement_set,
        stopped.discovery,
    );
    assert!(result.interrupted, "a signalled stop exits as interrupted");
    assert_eq!(provenance.runner_version, "0.1.0-test", "the Runner that refused is named");
    assert_eq!(provenance.runner_target_id, "test-x86");
}

/// Wait until the Reporter has polled `n` jobs, then cancel `tokens` in order.
///
/// Waiting for the poll, not the submission, makes sure the Reporter holds
/// the job id when the signal arrives. A signal while the submit response is
/// still on its way makes the Reporter cancel that job on arrival, which is a
/// different path (`cancellation_test`).
fn cancel_after_polled(m: &Arc<Mock>, n: usize, tokens: &[&CancellationToken]) {
    let m = m.clone();
    let tokens: Vec<CancellationToken> = tokens.iter().map(|t| (*t).clone()).collect();
    tokio::spawn(async move {
        while m.polls.lock().unwrap().len() < n {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        for token in tokens {
            token.cancel();
        }
    });
}

/// Verifies: SRS-OPS-008, SRS-PERF-002
#[tokio::test]
async fn a_termination_signal_awaits_the_running_jobs_and_submits_no_more() {
    // The job completes on its third poll, so it is still running when the
    // signal arrives right after its submission.
    let m = mock("3.0", 2);
    let url = spawn(m.clone()).await;
    let dir = tempfile::tempdir().unwrap();
    let cfg = config_for(&url, dir.path(), &["regression", "classification"]);
    let specs = load(&cfg);
    let client = client_for(&cfg);
    let mut store =
        evidence::EvidenceStore::new(evidence::RunDir::create(&cfg.report.output_dir).unwrap())
            .unwrap();
    let shutdown = CancellationToken::new();
    cancel_after_polled(&m, 1, &[&shutdown]);

    let (result, _) = orchestrator::run(&specs, &client, &cfg, shutdown, &mut store).await.unwrap();

    assert!(result.interrupted, "the run is marked interrupted");
    assert_eq!(m.submitted.load(Ordering::SeqCst), 1, "no job is submitted after the signal");
    let passed: Vec<_> = result.results.iter().filter(|r| r.passed).collect();
    assert_eq!(passed.len(), 1, "the running job was awaited and evaluated");
    let other = result.results.iter().find(|r| !r.passed).unwrap();
    assert_eq!(other.outcome, specs::OutcomeKind::InfraError);
    // #118: a job the signal skipped is an interrupted run, reported BLOCKED
    // (RUN_ABORTED), not a transport error.
    assert_eq!(other.outcomes[0].evidence["error_code"], "RUN_ABORTED");
    assert!(other.outcomes[0].message.contains("interrupted"), "{}", other.outcomes[0].message);
}

/// Verifies: SRS-OPS-008
#[tokio::test]
async fn a_second_signal_stops_waiting_for_running_jobs() {
    // The mock has no cancel route, so the cancel request fails (#154): the
    // spec is still CANCELLED, with the cancel error in its evidence, never
    // an INFRA_ERROR.
    let m = mock("3.0", usize::MAX);
    let url = spawn(m.clone()).await;
    let dir = tempfile::tempdir().unwrap();
    let cfg = config_for(&url, dir.path(), &["regression"]);
    let specs = load(&cfg);
    let client = client_for(&cfg);
    let mut store =
        evidence::EvidenceStore::new(evidence::RunDir::create(&cfg.report.output_dir).unwrap())
            .unwrap();
    let (shutdown, abort) = (CancellationToken::new(), CancellationToken::new());
    cancel_after_polled(&m, 1, &[&shutdown, &abort]);

    let run = orchestrator::run_with_abort(&specs, &client, &cfg, shutdown, abort, &mut store);
    let (result, provenance) = tokio::time::timeout(Duration::from_secs(20), run)
        .await
        .expect("the second signal ends the wait for a job that never completes")
        .unwrap();

    assert!(result.interrupted);
    let r = &result.results[0];
    assert_eq!(r.outcome, specs::OutcomeKind::Cancelled, "a failed cancel is still cancelled");
    assert_eq!(r.outcomes[0].evidence["error_code"], "CANCELLED");
    let msg = &r.outcomes[0].message;
    assert!(msg.contains("second shutdown signal"), "{msg}");
    assert!(msg.contains("cancelling job") && msg.contains("404"), "{msg}");
    let details = r.outcomes[0]
        .evidence
        .get("error_details")
        .expect("the cancel error is recorded as evidence");
    assert!(details.contains("cancel_error"), "{details}");
    let report = report::Report::from_run_result(&result, provenance);
    assert_eq!(report.summary.cancelled, 1);
    assert_eq!(report.summary.infra_errors, 0);
    assert!(!report.summary.is_gate_failure(true));
}

/// A specification input that exceeds the Runner's declared `max_input_bytes`
/// is refused before any job is submitted — by `run` and by pre-flight — with
/// a message naming the spec, the decoded size and the limit (#58).
/// Verifies: SRS-RES-003, SRS-FUNC-002
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_oversized_spec_input_is_refused_before_any_job_is_submitted() {
    let mut m = mock("3.0", 0);
    Arc::get_mut(&mut m).unwrap().max_input_bytes = 8;
    let url = spawn(m.clone()).await;
    let dir = tempfile::tempdir().unwrap();
    let spec = dir.path().join("big.spec.yaml");
    std::fs::write(
        &spec,
        "requirement_uid: REQ-BIG-INPUT\nuse_case: regression\ninput:\n  text: \"123456789\"\n\
         constraints:\n  - metric: return_code\n    operator: eq\n    value: 0\n",
    )
    .unwrap();
    let cfg_path = dir.path().join("sqt-reporter.yaml");
    std::fs::write(
        &cfg_path,
        format!(
            "project:\n  name: C\n  version: \"1.0\"\ntest_specs:\n  files:\n    - \"{}\"\n\
             runner:\n  url: \"{url}\"\n  retry_max: 0\n  retry_backoff_initial_secs: 0\n\
             report:\n  output_dir: \"{}\"\n",
            spec.display(),
            dir.path().join("out").display()
        ),
    )
    .unwrap();

    let run = std::process::Command::new(env!("CARGO_BIN_EXE_sqt-reporter"))
        .args(["run", "-c", cfg_path.to_str().unwrap()])
        .output()
        .unwrap();
    assert_eq!(run.status.code(), Some(1), "the run stops before evaluation");
    let text =
        format!("{}{}", String::from_utf8_lossy(&run.stdout), String::from_utf8_lossy(&run.stderr));
    for expected in ["REQ-BIG-INPUT", "9 bytes", "max_input_bytes of 8 bytes"] {
        assert!(text.contains(expected), "run output lacks {expected:?}:\n{text}");
    }
    assert_eq!(m.submitted.load(Ordering::SeqCst), 0, "no job was submitted");

    let preflight = std::process::Command::new(env!("CARGO_BIN_EXE_sqt-reporter"))
        .args(["preflight", "-c", cfg_path.to_str().unwrap()])
        .output()
        .unwrap();
    assert_eq!(preflight.status.code(), Some(1), "pre-flight fails");
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&preflight.stdout),
        String::from_utf8_lossy(&preflight.stderr)
    );
    for expected in ["REQ-BIG-INPUT", "9 bytes", "max_input_bytes of 8 bytes"] {
        assert!(text.contains(expected), "pre-flight output lacks {expected:?}:\n{text}");
    }
    assert_eq!(m.submitted.load(Ordering::SeqCst), 0, "no job was submitted");
}

#[expect(
    clippy::too_many_lines,
    reason = "one CLI end-to-end test covers run, its blocked report and preflight together"
)]
/// A 503 `DOCS_UNAVAILABLE` stops both `run` and `preflight` before any job is
/// submitted: the message says the Runner's requirement documents are
/// unavailable, the exit code is 1 (the blocked-run rule), and the blocked-run
/// report lists the specification as an infrastructure error (#160).
/// Verifies: SRS-FUNC-018, SRS-OPS-007, SRS-OPS-006
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn unavailable_documents_stop_run_and_preflight_with_exit_one() {
    let submitted = Arc::new(AtomicUsize::new(0));
    let counter = submitted.clone();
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
                    max_concurrent_jobs: None,
                    max_input_bytes: 64 * 1024 * 1024,
                })
            }),
        )
        .route(
            "/api/v1/docs",
            get(|| async {
                (
                    axum::http::StatusCode::SERVICE_UNAVAILABLE,
                    Json(serde_json::json!({
                        "error": {
                            "code": "DOCS_UNAVAILABLE",
                            "message": "the Runner's requirement documents are unavailable",
                            "timestamp": "2026-01-01T00:00:00Z"
                        }
                    })),
                )
            }),
        )
        .route(
            "/api/v1/jobs",
            post(move || {
                let counter = counter.clone();
                async move {
                    counter.fetch_add(1, Ordering::SeqCst);
                    Json(JobAccepted {
                        job_id: "should-not-exist".into(),
                        status: sqt_types::AcceptedStatus::Accepted,
                        queue_position: 1,
                        created_at: "2026-01-01T00:00:00Z".into(),
                    })
                }
            }),
        );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

    let dir = tempfile::tempdir().unwrap();
    let spec = dir.path().join("a.spec.yaml");
    std::fs::write(
        &spec,
        "requirement_uid: REQ-DOCS-503\nuse_case: regression\nconstraints:\n  \
         - metric: return_code\n    operator: eq\n    value: 0\n",
    )
    .unwrap();
    let cfg_path = dir.path().join("sqt-reporter.yaml");
    let out = dir.path().join("out");
    std::fs::write(
        &cfg_path,
        format!(
            "project:\n  name: C\n  version: \"1.0\"\ntest_specs:\n  files:\n    - \"{}\"\n\
             runner:\n  url: \"{url}\"\n  retry_max: 0\n  retry_backoff_initial_secs: 0\n\
             report:\n  output_dir: \"{}\"\n",
            spec.display(),
            out.display()
        ),
    )
    .unwrap();

    let run = std::process::Command::new(env!("CARGO_BIN_EXE_sqt-reporter"))
        .args(["run", "-c", cfg_path.to_str().unwrap()])
        .output()
        .unwrap();
    assert_eq!(run.status.code(), Some(1), "a run blocked at the start exits 1");
    let text =
        format!("{}{}", String::from_utf8_lossy(&run.stdout), String::from_utf8_lossy(&run.stderr));
    assert!(
        text.contains("the Runner's requirement documents are unavailable"),
        "run output lacks the clear message:\n{text}"
    );
    assert_eq!(submitted.load(Ordering::SeqCst), 0, "no job was submitted");

    // The blocked-run report was written with the spec as an infrastructure error.
    let runs_root = out.join("runs");
    let run_dir = std::fs::read_dir(&runs_root)
        .unwrap()
        .next()
        .expect("a run directory was created")
        .unwrap()
        .path();
    let report: serde_json::Value =
        serde_json::from_slice(&std::fs::read(run_dir.join("report.json")).unwrap()).unwrap();
    assert_eq!(report["results"][0]["outcome_kind"], "INFRA_ERROR", "{report}");
    assert!(
        report["results"][0]["outcomes"][0]["message"]
            .as_str()
            .unwrap()
            .contains("requirement documents are unavailable"),
        "{report}"
    );

    let preflight = std::process::Command::new(env!("CARGO_BIN_EXE_sqt-reporter"))
        .args(["preflight", "-c", cfg_path.to_str().unwrap()])
        .output()
        .unwrap();
    assert_eq!(preflight.status.code(), Some(1), "pre-flight fails");
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&preflight.stdout),
        String::from_utf8_lossy(&preflight.stderr)
    );
    assert!(
        text.contains("the Runner's requirement documents are unavailable"),
        "pre-flight output lacks the clear message:\n{text}"
    );
    assert_eq!(submitted.load(Ordering::SeqCst), 0, "no job was submitted");
}
