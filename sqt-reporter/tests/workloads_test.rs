// SPDX-FileCopyrightText: 2026 Ateleris GmbH
// SPDX-License-Identifier: ESA-PL-permissive-2.4

//! Representative workloads (SRS-FUNC-022) against an in-process mock Runner:
//! the load/execute/valid triple for each failure mode, the report section,
//! the exit code and the fact that workloads are not requirement rows in the
//! traceability matrix.

use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
};

use axum::{
    Json, Router,
    extract::{Path, State},
    routing::{get, post},
};
use sqt_reporter::{api, config, evidence, orchestrator, outputs, report, specs};
use sqt_types::{
    AcceptedStatus, DocsResponse, JobAccepted, JobError, JobErrorCode, JobMetrics, JobOutput,
    JobRequest, JobStatus, JobStatusResponse, VersionResponse,
};
use tokio_util::sync::CancellationToken;

/// What the mock Runner knows about a submitted job.
#[derive(Clone, Default)]
struct Mock {
    /// `job_id -> (request)`.
    jobs: Arc<Mutex<HashMap<String, JobRequest>>>,
    /// Job ids in submission order.
    order: Arc<Mutex<Vec<String>>>,
}

/// Spawn the mock Runner: its answer depends on the job's inline input.
async fn spawn_runner() -> String {
    let mock = Mock::default();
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
            get(|| async { Json(DocsResponse { documents: vec![], attachments: vec![] }) }),
        )
        .route(
            "/api/v1/jobs",
            post(|State(mock): State<Mock>, Json(request): Json<JobRequest>| async move {
                let mut jobs = mock.jobs.lock().unwrap();
                let id = format!("job-{}", jobs.len() + 1);
                jobs.insert(id.clone(), request);
                mock.order.lock().unwrap().push(id.clone());
                Json(JobAccepted {
                    job_id: id,
                    status: AcceptedStatus::Accepted,
                    queue_position: 0,
                    created_at: "2026-01-01T00:00:00Z".into(),
                })
            }),
        )
        .route(
            "/api/v1/jobs/{job_id}",
            get(|State(mock): State<Mock>, Path(job_id): Path<String>| async move {
                let request =
                    mock.jobs.lock().unwrap().get(&job_id).cloned().expect("the job was submitted");
                Json(response_for(&job_id, &request))
            }),
        )
        .with_state(mock);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    format!("http://{addr}")
}

/// The Runner's answer for a job, chosen by its inline input.
fn response_for(job_id: &str, request: &JobRequest) -> JobStatusResponse {
    let input = request.input.as_ref().map_or("", |i| i.data.as_str());
    let base = JobStatusResponse {
        job_id: job_id.to_string(),
        use_case: request.use_case.clone(),
        mode: request.mode.clone(),
        repetitions: request.repetitions,
        status: JobStatus::Complete,
        queue_position: None,
        created_at: "2026-01-01T00:00:00Z".into(),
        started_at: Some("2026-01-01T00:00:01Z".into()),
        completed_at: Some("2026-01-01T00:00:02Z".into()),
        error: None,
        tags: None,
        hardware: None,
        metrics: JobMetrics { return_code: Some(0), time_avg_ms: Some(5.0), ..Default::default() },
        output: Some(JobOutput {
            output_type: request.use_case.output_type(),
            result_consistent: true,
            outputs: Some(vec![serde_json::json!(1.0)]),
            outputs_checksum: None,
        }),
        asan_findings: None,
        profile: None,
        tool_errors: Vec::new(),
    };
    match input {
        // The binary never ran (#144): the Runner fails the job with
        // EXECUTION_ERROR and no measurement.
        "never-ran" => JobStatusResponse {
            status: JobStatus::Failed,
            error: Some(JobError::new(JobErrorCode::ExecutionError, "the binary never ran")),
            metrics: JobMetrics::default(),
            output: None,
            ..base
        },
        // Non-zero exit code but a valid output block.
        "rc-nonzero" => JobStatusResponse {
            metrics: JobMetrics {
                return_code: Some(1),
                time_avg_ms: Some(5.0),
                ..Default::default()
            },
            ..base
        },
        // Exit code 0 but outputs in the wrong shape.
        "bad-shape" => JobStatusResponse {
            output: Some(JobOutput {
                output_type: request.use_case.output_type(),
                result_consistent: true,
                outputs: Some(vec![serde_json::json!({"not": "a number"})]),
                outputs_checksum: None,
            }),
            ..base
        },
        // Valid output and triple, but a constraint the measurement violates.
        "constraint-fail" => JobStatusResponse {
            metrics: JobMetrics {
                return_code: Some(0),
                time_avg_ms: Some(50.0),
                ..Default::default()
            },
            ..base
        },
        // Passing workload ("pass") and the passing specification (no input).
        _ => base,
    }
}

/// Write one workload file into `dir`.
fn write_workload(
    dir: &std::path::Path,
    file: &str,
    id: &str,
    use_case: &str,
    input: &str,
    constraints: &str,
) {
    let reference = match use_case {
        "classification" => "{label: cat, confidence: 0.9}",
        "object_detection" => "[{label: car, x: 1.0, y: 2.0, w: 3.0, h: 4.0}]",
        _ => "1.0",
    };
    std::fs::write(
        dir.join(file),
        format!(
            "workload_id: {id}\nuse_case: {use_case}\ninput:\n  text: \"{input}\"\n\
             constraints:\n{constraints}reference_outputs:\n  - {reference}\n"
        ),
    )
    .unwrap();
}

/// Write the reporter configuration listing `extra` workload files.
fn write_config(
    dir: &std::path::Path,
    url: &str,
    spec_file: &std::path::Path,
    extra: &[&str],
) -> std::path::PathBuf {
    use std::fmt::Write as _;
    let extra_lines = extra.iter().fold(String::new(), |mut out, file| {
        let _ = writeln!(out, "    - ./{file}");
        out
    });
    let path = dir.join("sqt-reporter.yaml");
    std::fs::write(
        &path,
        format!(
            "project:\n  name: Workloads\n  version: \"1.0\"\ntest_specs:\n  files:\n    - {}\n\
             workloads:\n  extra:\n{extra_lines}runner:\n  url: {url}\n  retry_max: 0\n  \
             retry_backoff_initial_secs: 0\nreport:\n  output_dir: {}\n",
            spec_file.display(),
            dir.join("out").display()
        ),
    )
    .unwrap();
    path
}

/// Run a session from the reporter config at `config_path` and write outputs.
async fn run(
    url: &str,
    dir: &std::path::Path,
    extra: &[&str],
) -> (report::Report, outputs::RunOutputs, specs::RunResult) {
    let spec_file = dir.join("spec.sqt.yaml");
    std::fs::write(
        &spec_file,
        "requirement_uid: REQ-W-001\nuse_case: regression\nconstraints:\n  \
         - metric: return_code\n    operator: eq\n    value: 0\n  \
         - metric: time.avg_ms\n    operator: lte\n    value: \"60s\"\n",
    )
    .unwrap();
    let config_path = write_config(dir, url, &spec_file, extra);
    let cfg = config::load_config(&config_path).unwrap();
    let loaded = specs::loader::load_specs(
        &cfg.test_specs.files,
        cfg.runner.job_timeout_secs,
        cfg.runner.job_safety_timeout_secs,
    )
    .unwrap();
    let client = api::ApiClient::new(&cfg.runner.url, None, (&cfg.runner).into()).unwrap();
    let mut store =
        evidence::EvidenceStore::new(evidence::RunDir::create(&cfg.report.output_dir).unwrap())
            .unwrap();
    let (mut result, provenance) =
        orchestrator::run(&loaded, &client, &cfg, CancellationToken::new(), &mut store)
            .await
            .unwrap();
    orchestrator::persist_runner_responses(&client, &mut store);
    let (report, written) = outputs::write_run_outputs(&mut result, provenance, &mut store, None);
    (report, written, result)
}

/// Verifies: SRS-FUNC-022
#[tokio::test]
#[expect(
    clippy::too_many_lines,
    reason = "one scenario sets up every failure mode and asserts the report, evidence, exit code and traceability"
)]
async fn every_load_execute_valid_failure_mode_is_recorded_and_fails_the_run() {
    let url = spawn_runner().await;
    let dir = tempfile::tempdir().unwrap();
    let ml_ok = "  - metric: ml.accuracy\n    operator: gte\n    value: 0.5\n";
    let mse_ok = "  - metric: ml.mse\n    operator: lte\n    value: 1.0\n";
    let time_ok = "  - metric: time.avg_ms\n    operator: lte\n    value: \"60s\"\n";
    write_workload(
        dir.path(),
        "never-ran.yaml",
        "proj.never_ran",
        "classification",
        "never-ran",
        ml_ok,
    );
    write_workload(
        dir.path(),
        "rc-nonzero.yaml",
        "proj.rc_nonzero",
        "regression",
        "rc-nonzero",
        mse_ok,
    );
    write_workload(
        dir.path(),
        "bad-shape.yaml",
        "proj.bad_shape",
        "regression",
        "bad-shape",
        time_ok,
    );
    write_workload(
        dir.path(),
        "constraint-fail.yaml",
        "proj.constraint_fail",
        "regression",
        "constraint-fail",
        "  - metric: time.avg_ms\n    operator: lte\n    value: \"1ms\"\n",
    );
    write_workload(
        dir.path(),
        "pass.yaml",
        "proj.pass",
        "regression",
        "pass",
        &format!("{mse_ok}{time_ok}"),
    );

    let extra = [
        "never-ran.yaml",
        "rc-nonzero.yaml",
        "bad-shape.yaml",
        "constraint-fail.yaml",
        "pass.yaml",
    ];
    let (report, written, _) = run(&url, dir.path(), &extra).await;

    let by_id = |id: &str| {
        report.workloads.iter().find(|w| w.workload_id == id).expect("the workload is reported")
    };

    // The binary never ran: the job failed with EXECUTION_ERROR, so the
    // workload did not load.
    let never_ran = by_id("proj.never_ran");
    assert!(!never_ran.loaded && !never_ran.executed && !never_ran.valid, "{never_ran:?}");
    assert!(!never_ran.passed);
    assert!(never_ran.message.is_some());

    // Non-zero exit code: the binary loaded and its output was valid, but it
    // did not execute successfully.
    let rc = by_id("proj.rc_nonzero");
    assert!(rc.loaded, "a completed job means the binary started");
    assert!(!rc.executed, "return code 1 is not a successful execution");
    assert!(rc.valid);
    assert!(!rc.passed);

    // Exit code 0 with outputs in the wrong shape: not a valid result.
    let shape = by_id("proj.bad_shape");
    assert!(shape.loaded && shape.executed, "{shape:?}");
    assert!(!shape.valid);
    assert!(!shape.passed);
    assert!(
        shape.message.as_deref().is_some_and(|m| m.contains("expected number")),
        "{:?}",
        shape.message
    );

    // Valid triple, failing constraint: still fails the workload.
    let constraint = by_id("proj.constraint_fail");
    assert!(constraint.loaded && constraint.executed && constraint.valid, "{constraint:?}");
    assert!(!constraint.passed);
    assert!(constraint.outcomes.iter().any(|o| !o.passed));

    // Passing workload: triple all true and constraints pass.
    let pass = by_id("proj.pass");
    assert!(pass.loaded && pass.executed && pass.valid && pass.passed, "{pass:?}");

    // The summary counts the workloads apart from the passing specification,
    // and a failed workload fails the gate (exit 1).
    assert_eq!(report.summary.total, 1);
    assert_eq!(report.summary.passed, 1);
    assert_eq!(report.summary.workloads_total, 5);
    assert_eq!(report.summary.workloads_passed, 1);
    assert_eq!(report.summary.workloads_failed, 4);
    assert!(report.summary.is_gate_failure(false));
    assert_eq!(report::exit_code(false, &report.summary), 1);

    // The report JSON carries the workloads section with the triple and the
    // outcomes, and the terminal summary shows each workload's triple.
    let json: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&written.report_json).unwrap()).unwrap();
    assert_eq!(json["schema_version"], report::SCHEMA_VERSION);
    let reported = json["workloads"].as_array().expect("workloads section");
    assert_eq!(reported.len(), 5);
    let never = reported.iter().find(|w| w["workload_id"] == "proj.never_ran").unwrap();
    assert_eq!(never["workload_type"], "classification");
    assert_eq!(never["loaded"], false);
    assert_eq!(never["executed"], false);
    assert_eq!(never["valid"], false);
    assert_eq!(never["passed"], false);
    assert!(never["outcomes"].as_array().is_some_and(|o| !o.is_empty()));
    assert!(never["evidence_ids"].as_array().is_some_and(|e| !e.is_empty()));

    let terminal = report::render_terminal(&report, &written.run_dir);
    assert!(terminal.contains("proj.never_ran"), "{terminal}");
    assert!(terminal.contains("loaded=false executed=false valid=false"), "{terminal}");
    assert!(terminal.contains("1/5 workloads passed, 4 failed"), "{terminal}");

    // Each workload has its own outcome evidence file in the manifest.
    let manifest: serde_json::Value = serde_json::from_slice(
        &std::fs::read(written.run_dir.join("evidence/manifest.json")).unwrap(),
    )
    .unwrap();
    let workload_entries: Vec<&serde_json::Value> = manifest["entries"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|e| e["kind"] == "workload_outcome")
        .collect();
    assert_eq!(workload_entries.len(), 5);
    for entry in &workload_entries {
        let id = entry["id"].as_str().unwrap();
        let file: serde_json::Value =
            serde_json::from_slice(&std::fs::read(written.run_dir.join(id)).unwrap()).unwrap();
        assert_eq!(file["schema_version"], report::SCHEMA_VERSION);
        assert!(file["loaded"].is_boolean(), "{id}");
    }

    // Workloads are not requirements: the traceability matrix has only the
    // specification's row.
    let trace: serde_json::Value =
        serde_json::from_slice(&std::fs::read(written.run_dir.join("traceability.json")).unwrap())
            .unwrap();
    let uids: Vec<&str> =
        trace["entries"].as_array().unwrap().iter().map(|e| e["uid"].as_str().unwrap()).collect();
    assert_eq!(uids, ["REQ-W-001"]);
}

/// Verifies: SRS-FUNC-022
#[tokio::test]
async fn passing_workloads_leave_the_exit_code_at_zero() {
    let url = spawn_runner().await;
    let dir = tempfile::tempdir().unwrap();
    write_workload(
        dir.path(),
        "pass.yaml",
        "proj.pass",
        "regression",
        "pass",
        "  - metric: ml.mse\n    operator: lte\n    value: 1.0\n",
    );
    let (report, written, result) = run(&url, dir.path(), &["pass.yaml"]).await;
    assert_eq!(report.workloads.len(), 1);
    assert!(report.workloads[0].passed);
    assert!(report.summary.workloads_total == 1 && report.summary.workloads_passed == 1);
    assert!(!report.summary.is_gate_failure(false));
    assert_eq!(report::exit_code(false, &report.summary), 0);
    assert_eq!(result.workloads.len(), 1);
    assert!(written.complete.is_some(), "the run directory is complete");
}

/// Verifies: SRS-FUNC-022
#[tokio::test]
async fn blocked_runs_record_every_workload_as_not_loaded() {
    let dir = tempfile::tempdir().unwrap();
    write_workload(
        dir.path(),
        "pass.yaml",
        "proj.pass",
        "regression",
        "pass",
        "  - metric: time.avg_ms\n    operator: lte\n    value: \"60s\"\n",
    );
    let spec_file = dir.path().join("spec.sqt.yaml");
    std::fs::write(
        &spec_file,
        "requirement_uid: REQ-W-001\nuse_case: regression\nconstraints:\n  \
         - metric: return_code\n    operator: eq\n    value: 0\n",
    )
    .unwrap();
    let config_path = write_config(dir.path(), "http://127.0.0.1:1", &spec_file, &["pass.yaml"]);
    let cfg = config::load_config(&config_path).unwrap();
    assert_eq!(cfg.workloads_loaded.len(), 1);
    let (result, _) =
        orchestrator::blocked_run(&[], &cfg, "incompatible contract", None, false, None, None);
    assert_eq!(result.workloads.len(), 1);
    let workload = &result.workloads[0];
    assert!(!workload.loaded && !workload.executed && !workload.valid && !workload.passed());
    assert!(workload.message.as_deref().is_some_and(|m| m.contains("blocked")));
}

/// Verifies: SRS-FUNC-022
#[tokio::test]
async fn workloads_never_appear_as_specification_results() {
    let url = spawn_runner().await;
    let dir = tempfile::tempdir().unwrap();
    write_workload(
        dir.path(),
        "pass.yaml",
        "proj.pass",
        "regression",
        "pass",
        "  - metric: time.avg_ms\n    operator: lte\n    value: \"60s\"\n",
    );
    let (report, _, result) = run(&url, dir.path(), &["pass.yaml"]).await;
    assert_eq!(result.results.len(), 1, "only the specification is a result");
    assert_eq!(report.results.len(), 1);
    assert_eq!(report.results[0].requirement_uid, "REQ-W-001");
    assert!(
        report.results.iter().all(|r| r.requirement_uid != "proj.pass"),
        "a workload must not be a requirement result"
    );
    let matrix = sqt_reporter::traceability::build(
        &report,
        &result.requirement_set.clone().expect("the session keeps an empty requirement set"),
    );
    assert!(matrix.entries.iter().all(|e| e.uid != "proj.pass"));
}
