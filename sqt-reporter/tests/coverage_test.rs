// SPDX-FileCopyrightText: 2026 Ateleris GmbH
// SPDX-License-Identifier: ESA-PL-permissive-2.4

//! API-profile coverage (SRS-FUNC-023) against an in-process mock Runner:
//! every profile element in profile order, exercised by a passing spec and a
//! failing workload or not exercised, in report.json, traceability.json/txt,
//! the terminal summary and the PDF; absent without a profile; present in a
//! blocked run; and never a gate.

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
    /// `job_id -> request`.
    jobs: Arc<Mutex<HashMap<String, JobRequest>>>,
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

/// The Runner's answer for a job, chosen by its inline input: `fail` takes
/// 50 ms (over the failing workload's 10 ms budget), `cancel` is cancelled on
/// the Runner, anything else completes in 5 ms.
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
        metrics: JobMetrics {
            return_code: Some(0),
            time_avg_ms: Some(if input == "fail" { 50.0 } else { 5.0 }),
            ..Default::default()
        },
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
    if input == "cancel" {
        return JobStatusResponse {
            status: JobStatus::Cancelled,
            completed_at: Some("2026-01-01T00:00:02Z".into()),
            error: Some(JobError::new(JobErrorCode::Cancelled, "cancelled while running")),
            metrics: JobMetrics::default(),
            output: None,
            ..base
        };
    }
    base
}

/// The declared profile: four elements, one never declared, one declared by
/// a cancelled specification, one exercised by the passing spec and one by
/// the failing workload.
const PROFILE: &str = "name: Example ML Inference API\nversion: \"1.0.0\"\nelements:\n  \
                       - id: load_model\n    description: Load a model\n  - id: run_inference\n  \
                       - id: get_output\n  - id: free_model\n";

const PASS_SPEC: &str = "requirement_uid: REQ-COV-PASS\nuse_case: regression\ninput:\n  \
                         text: \"pass\"\nexercises: [load_model]\nconstraints:\n  \
                         - metric: return_code\n    operator: eq\n    value: 0\n";

const CANCEL_SPEC: &str = "requirement_uid: REQ-COV-CANCEL\nuse_case: regression\ninput:\n  \
                           text: \"cancel\"\nexercises: [get_output]\nconstraints:\n  \
                           - metric: return_code\n    operator: eq\n    value: 0\n";

const FAIL_WORKLOAD: &str = "workload_id: proj.failing_workload\nuse_case: regression\ninput:\n  \
                             text: \"fail\"\nexercises: [run_inference]\nconstraints:\n  \
                             - metric: time.avg_ms\n    operator: lte\n    value: 10\n\
                             reference_outputs:\n  - 1.0\n";

/// Write the fixture files and a reporter configuration; with `profile`,
/// the configuration declares the API profile and the specs/workload declare
/// elements.
fn write_fixture(dir: &std::path::Path, url: &str, profile: bool) -> std::path::PathBuf {
    std::fs::write(dir.join("api-profile.yaml"), PROFILE).unwrap();
    let pass = if profile {
        PASS_SPEC.to_owned()
    } else {
        PASS_SPEC.replace("exercises: [load_model]\n", "")
    };
    let cancel = if profile {
        CANCEL_SPEC.to_owned()
    } else {
        CANCEL_SPEC.replace("exercises: [get_output]\n", "")
    };
    let workload = if profile {
        FAIL_WORKLOAD.to_owned()
    } else {
        FAIL_WORKLOAD.replace("exercises: [run_inference]\n", "")
    };
    std::fs::write(dir.join("pass.sqt.yaml"), pass).unwrap();
    std::fs::write(dir.join("cancel.sqt.yaml"), cancel).unwrap();
    std::fs::write(dir.join("fail-workload.yaml"), workload).unwrap();
    let profile_line = if profile { "api_profile: ./api-profile.yaml\n" } else { "" };
    let path = dir.join("sqt-reporter.yaml");
    std::fs::write(
        &path,
        format!(
            "project:\n  name: Coverage\n  version: \"1.0\"\n{profile_line}test_specs:\n  files:\n    \
             - ./pass.sqt.yaml\n    - ./cancel.sqt.yaml\nworkloads:\n  extra:\n    - \
             ./fail-workload.yaml\nrunner:\n  url: {url}\n  retry_max: 0\n  \
             retry_backoff_initial_secs: 0\nreport:\n  output_dir: {}\n",
            dir.join("out").display()
        ),
    )
    .unwrap();
    path
}

/// Run a session from the fixture in `dir` and write its outputs.
async fn run(
    url: &str,
    dir: &std::path::Path,
    profile: bool,
) -> (report::Report, outputs::RunOutputs) {
    let config_path = write_fixture(dir, url, profile);
    let cfg = config::load_config(&config_path).unwrap();
    let loaded = specs::loader::load_specs_with_profile(
        &cfg.test_specs.files,
        cfg.runner.job_timeout_secs,
        cfg.runner.job_safety_timeout_secs,
        cfg.api_profile_loaded.as_ref().map(|p| &p.profile),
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
    outputs::write_run_outputs(&mut result, provenance, &mut store, None)
}

/// Verifies: SRS-FUNC-023
#[tokio::test]
async fn a_mixed_run_reports_every_element_as_exercised_or_not() {
    let url = spawn_runner().await;
    let dir = tempfile::tempdir().unwrap();
    let (rep, written) = run(&url, dir.path(), true).await;

    let json: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&written.report_json).unwrap()).unwrap();
    assert_eq!(json["schema_version"], "3.4");
    let coverage = &json["api_coverage"];
    assert_eq!(coverage["elements_total"], 4);
    assert_eq!(coverage["exercised"], 2);
    assert_eq!(coverage["not_exercised"], 2);
    let elements = coverage["elements"].as_array().unwrap();
    assert_eq!(elements.len(), 4);
    let ids: Vec<&str> = elements.iter().map(|e| e["id"].as_str().unwrap()).collect();
    assert_eq!(ids, ["load_model", "run_inference", "get_output", "free_model"]);

    // Excercised by the passing specification.
    let load_model = &elements[0];
    assert_eq!(load_model["description"], "Load a model");
    assert_eq!(load_model["exercised"], true);
    assert_eq!(load_model["outcome"], "PASS");
    assert_eq!(
        load_model["exercised_by"],
        serde_json::json!([{"kind": "spec", "id": "REQ-COV-PASS", "outcome": "PASS"}])
    );
    assert!(load_model.get("not_exercised_reason").is_none());

    // Excercised by the failing workload.
    let run_inference = &elements[1];
    assert_eq!(run_inference["exercised"], true);
    assert_eq!(run_inference["outcome"], "FAIL");
    assert_eq!(
        run_inference["exercised_by"],
        serde_json::json!([{"kind": "workload", "id": "proj.failing_workload", "outcome": "FAIL"}])
    );

    // Declared by the cancelled specification, not exercised.
    let get_output = &elements[2];
    assert_eq!(get_output["exercised"], false);
    assert_eq!(get_output["not_exercised_reason"], "declared_not_executed");
    assert!(get_output.get("outcome").is_none());
    assert_eq!(
        get_output["declared_by"],
        serde_json::json!([{"kind": "spec", "id": "REQ-COV-CANCEL", "outcome": "CANCELLED"}])
    );

    // Declared by nobody.
    let free_model = &elements[3];
    assert_eq!(free_model["exercised"], false);
    assert_eq!(free_model["not_exercised_reason"], "not_declared");
    assert!(free_model.get("exercised_by").is_none());
    assert!(free_model.get("declared_by").is_none());

    // The traceability output carries the same section.
    let trace_json: serde_json::Value = serde_json::from_str(
        &std::fs::read_to_string(written.run_dir.join("traceability.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(trace_json["schema_version"], "3.2");
    assert_eq!(trace_json["api_coverage"], *coverage);
    let trace_text = std::fs::read_to_string(written.run_dir.join("traceability.txt")).unwrap();
    assert!(trace_text.contains("API coverage elements total: 4"), "{trace_text}");
    assert!(trace_text.contains("API coverage exercised: 2"), "{trace_text}");
    assert!(trace_text.contains("API coverage not exercised: 2"), "{trace_text}");
    assert!(
        trace_text.contains("API coverage element 1 (load_model) exercised by 1 id: REQ-COV-PASS"),
        "{trace_text}"
    );
    assert!(
        trace_text.contains(
            "API coverage element 3 (get_output) not exercised reason: declared_not_executed"
        ),
        "{trace_text}"
    );
    assert!(
        trace_text
            .contains("API coverage element 4 (free_model) not exercised reason: not_declared"),
        "{trace_text}"
    );

    // The terminal summary lists the section and the counts.
    let terminal = report::render_terminal(&rep, &written.run_dir);
    assert!(
        terminal.contains("API coverage: 2/4 elements exercised, 2 not exercised"),
        "{terminal}"
    );
    assert!(
        terminal.contains("load_model") && terminal.contains("EXERCISED PASS by spec REQ-COV-PASS"),
        "{terminal}"
    );
    assert!(terminal.contains("EXERCISED FAIL by workload proj.failing_workload"), "{terminal}");
    assert!(
        terminal.contains("declared but not executed (blocked/cancelled/skipped)"),
        "{terminal}"
    );
    assert!(terminal.contains("not declared by any specification or workload"), "{terminal}");

    // The PDF carries the section heading (covered by the report unit tests).
    let pdf = std::fs::read(written.run_dir.join("report.pdf")).unwrap();
    assert!(pdf.starts_with(b"%PDF"), "report.pdf was written");
}

/// Verifies: SRS-FUNC-023
#[tokio::test]
async fn without_a_profile_the_section_is_absent() {
    let url = spawn_runner().await;
    let dir = tempfile::tempdir().unwrap();
    let (rep, written) = run(&url, dir.path(), false).await;
    assert!(rep.api_coverage.is_none());
    let json: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&written.report_json).unwrap()).unwrap();
    assert!(json.get("api_coverage").is_none(), "no profile, no section: {json}");
    let trace_json: serde_json::Value = serde_json::from_str(
        &std::fs::read_to_string(written.run_dir.join("traceability.json")).unwrap(),
    )
    .unwrap();
    assert!(trace_json.get("api_coverage").is_none(), "{trace_json}");
    let trace_text = std::fs::read_to_string(written.run_dir.join("traceability.txt")).unwrap();
    assert!(!trace_text.contains("API coverage"), "{trace_text}");
    let terminal = report::render_terminal(&rep, &written.run_dir);
    assert!(!terminal.contains("API coverage"), "{terminal}");
}

/// Verifies: SRS-FUNC-023
#[tokio::test]
async fn a_blocked_run_still_writes_the_coverage_section() {
    let dir = tempfile::tempdir().unwrap();
    let config_path = write_fixture(dir.path(), "http://127.0.0.1:1", true);
    let cfg = config::load_config(&config_path).unwrap();
    let loaded = specs::loader::load_specs_with_profile(
        &cfg.test_specs.files,
        cfg.runner.job_timeout_secs,
        cfg.runner.job_safety_timeout_secs,
        cfg.api_profile_loaded.as_ref().map(|p| &p.profile),
    )
    .unwrap();
    let (mut result, provenance) =
        orchestrator::blocked_run(&loaded, &cfg, "incompatible contract", None, false, None, None);
    let mut store =
        evidence::EvidenceStore::new(evidence::RunDir::create(&cfg.report.output_dir).unwrap())
            .unwrap();
    let (rep, written) = outputs::write_run_outputs(&mut result, provenance, &mut store, None);

    let json: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&written.report_json).unwrap()).unwrap();
    let coverage = &json["api_coverage"];
    assert_eq!(coverage["elements_total"], 4);
    assert_eq!(coverage["exercised"], 0);
    assert_eq!(coverage["not_exercised"], 4);
    let elements = coverage["elements"].as_array().unwrap();
    // load_model and run_inference are declared by blocked items; get_output
    // by a blocked spec too; free_model by nobody.
    for (i, element) in elements.iter().enumerate().take(3) {
        assert_eq!(element["exercised"], false, "element {i}: {element}");
        assert_eq!(element["not_exercised_reason"], "declared_not_executed");
        assert_eq!(element["declared_by"].as_array().unwrap().len(), 1);
    }
    assert_eq!(elements[2]["declared_by"][0]["id"], "REQ-COV-CANCEL");
    assert_eq!(elements[3]["not_exercised_reason"], "not_declared");
    let terminal = report::render_terminal(&rep, &written.run_dir);
    assert!(
        terminal.contains("API coverage: 0/4 elements exercised, 4 not exercised"),
        "{terminal}"
    );
}

/// Verifies: SRS-FUNC-023
#[tokio::test]
async fn an_unexercised_element_does_not_change_the_exit_code() {
    let url = spawn_runner().await;
    let dir = tempfile::tempdir().unwrap();
    // One passing specification, no cancelled spec and no workload: three of
    // the four profile elements remain unexercised.
    std::fs::write(dir.path().join("api-profile.yaml"), PROFILE).unwrap();
    std::fs::write(dir.path().join("pass.sqt.yaml"), PASS_SPEC).unwrap();
    let config_path = dir.path().join("sqt-reporter.yaml");
    std::fs::write(
        &config_path,
        format!(
            "project:\n  name: Coverage\n  version: \"1.0\"\napi_profile: ./api-profile.yaml\n\
             test_specs:\n  files:\n    - ./pass.sqt.yaml\nrunner:\n  url: {url}\n  retry_max: 0\n  \
             retry_backoff_initial_secs: 0\nreport:\n  output_dir: {}\n",
            dir.path().join("out").display()
        ),
    )
    .unwrap();
    let cfg = config::load_config(&config_path).unwrap();
    let loaded = specs::loader::load_specs_with_profile(
        &cfg.test_specs.files,
        cfg.runner.job_timeout_secs,
        cfg.runner.job_safety_timeout_secs,
        cfg.api_profile_loaded.as_ref().map(|p| &p.profile),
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
    let (rep, _) = outputs::write_run_outputs(&mut result, provenance, &mut store, None);
    let coverage = rep.api_coverage.as_ref().expect("the profile yields coverage");
    assert_eq!(coverage.exercised, 1);
    assert_eq!(coverage.not_exercised, 3);
    assert_eq!(report::exit_code(false, &rep.summary), 0, "coverage is reported, never gated");
}
