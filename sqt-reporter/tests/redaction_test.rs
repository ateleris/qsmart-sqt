// SPDX-FileCopyrightText: 2026 Ateleris GmbH
// SPDX-License-Identifier: ESA-PL-permissive-2.4

//! Credential redaction end to end (SRS-OPS-005): a mock Runner that echoes
//! the bearer token in `/health`, `/version`, `/docs`, a job response and an
//! error body must leave no trace of it in any file of the run directory,
//! including inside `qdp.zip`, or in the terminal summary.

use std::{io::Read as _, path::Path};

use axum::{
    Json, Router,
    extract::Path as AxPath,
    http::StatusCode,
    response::{IntoResponse as _, Response},
    routing::{get, post},
};
use sqt_reporter::{api, config, evidence, orchestrator, outputs, report, specs};
use sqt_types::{
    AcceptedStatus, ApiError, DocsResponse, ErrorCode, Instrumentation, JobAccepted, JobMetrics,
    JobOutput, JobRequest, JobStatus, JobStatusResponse, MeasurementMode, StrictdocDocument,
    VersionResponse, WorkloadType,
};
use tokio_util::sync::CancellationToken;

const TOKEN: &str = "s3cret-bearer-token-155";

/// A mock Runner that requires the bearer token and echoes it everywhere it
/// can: the version fields, the served requirement document, the health
/// answer, a job status response and the refusal of an instrumentation it
/// does not support.
async fn spawn_echoing_runner() -> String {
    let app = Router::new()
        .route("/api/v1/health", get(|| async { (StatusCode::OK, format!("ok {TOKEN}")) }))
        .route(
            "/api/v1/version",
            get(|| async {
                let mut toolchain = std::collections::HashMap::new();
                toolchain.insert("cc".to_owned(), format!("gcc {TOKEN}"));
                Json(VersionResponse {
                    api_version: "3.0".into(),
                    runner_version: format!("0.1.0-{TOKEN}"),
                    target_id: format!("target-{TOKEN}"),
                    os: format!("linux {TOKEN}"),
                    toolchain_versions: toolchain,
                    max_concurrent_jobs: Some(1),
                    max_input_bytes: 64 * 1024 * 1024,
                })
            }),
        )
        .route(
            "/api/v1/docs",
            get(|| async {
                Json(DocsResponse {
                    documents: vec![StrictdocDocument {
                        filename: "requirements.sdoc".into(),
                        title: Some(format!("Requirement document {TOKEN}")),
                        content: format!(
                            "[DOCUMENT]\nTITLE: Requirements {TOKEN}\n\n\
                             [REQUIREMENT]\nUID: REQ-REDACT-001\n\
                             TITLE: Redacted requirement {TOKEN}\n\
                             STATUS: Approved\nVERIFICATION_METHOD: Test\n"
                        ),
                    }],
                    attachments: vec![],
                })
            }),
        )
        .route("/api/v1/jobs", post(handle_submit))
        .route("/api/v1/jobs/{job_id}", get(handle_status));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    format!("http://{addr}")
}

async fn handle_submit(Json(request): Json<JobRequest>) -> Response {
    if request.instrumentation == Instrumentation::None {
        return Json(JobAccepted {
            job_id: "job-1".into(),
            status: AcceptedStatus::Accepted,
            queue_position: 0,
            created_at: "2026-01-01T00:00:00Z".into(),
        })
        .into_response();
    }
    let body = sqt_types::ErrorResponse {
        error: ApiError {
            code: ErrorCode::ValidationError,
            message: format!("instrumentation not available; request carried {TOKEN}"),
            details: Some(
                serde_json::from_value(serde_json::json!({
                    "token": TOKEN,
                    "instrumentation": "asan",
                }))
                .unwrap(),
            ),
            timestamp: "2026-01-01T00:00:00Z".into(),
        },
    };
    (StatusCode::BAD_REQUEST, Json(body)).into_response()
}

async fn handle_status(AxPath(job_id): AxPath<String>) -> Json<JobStatusResponse> {
    let mut tags = std::collections::HashMap::new();
    tags.insert("auth".to_owned(), format!("Bearer {TOKEN}"));
    Json(JobStatusResponse {
        job_id,
        use_case: WorkloadType::Regression,
        mode: MeasurementMode::Latency,
        repetitions: 1,
        status: JobStatus::Complete,
        queue_position: None,
        created_at: "2026-01-01T00:00:00Z".into(),
        started_at: Some("2026-01-01T00:00:01Z".into()),
        completed_at: Some("2026-01-01T00:00:02Z".into()),
        error: None,
        tags: Some(tags),
        hardware: None,
        metrics: JobMetrics { return_code: Some(0), time_avg_ms: Some(50.0), ..Default::default() },
        output: Some(JobOutput {
            output_type: sqt_types::OutputType::RegressionValues,
            result_consistent: true,
            outputs: Some(vec![serde_json::json!({"label": TOKEN})]),
            outputs_checksum: None,
        }),
        asan_findings: None,
        profile: None,
        tool_errors: Vec::new(),
    })
}

/// Whether `haystack` contains the bytes of `needle`.
fn contains(haystack: &[u8], needle: &[u8]) -> bool {
    !needle.is_empty() && haystack.windows(needle.len()).any(|w| w == needle)
}

/// Assert `token` appears in no file under `run_dir` and in no entry of
/// `qdp.zip`. Returns the number of bodies inspected.
fn assert_token_absent_from_tree(run_dir: &Path, token: &str) -> usize {
    let needle = token.as_bytes();
    let mut checked = 0;
    for entry in walkdir::WalkDir::new(run_dir).into_iter().filter_map(Result::ok) {
        if !entry.file_type().is_file() {
            continue;
        }
        let path = entry.path();
        let bytes = std::fs::read(path).unwrap();
        assert!(!contains(&bytes, needle), "token leaked into {}", path.display());
        checked += 1;
        if path.file_name().is_some_and(|n| n == "qdp.zip") {
            let mut archive = zip::ZipArchive::new(std::fs::File::open(path).unwrap()).unwrap();
            assert!(!archive.is_empty(), "qdp.zip must contain the run directory");
            for i in 0..archive.len() {
                let mut file = archive.by_index(i).unwrap();
                let name = file.name().map(std::borrow::Cow::into_owned).unwrap_or_default();
                let mut content = Vec::new();
                file.read_to_end(&mut content).unwrap();
                assert!(!contains(&content, needle), "token leaked into qdp.zip entry {name}");
                checked += 1;
            }
        }
    }
    checked
}

/// Verifies: SRS-OPS-005
#[tokio::test]
async fn a_token_echoed_by_the_runner_is_in_no_output_file() {
    let url = spawn_echoing_runner().await;
    let dir = tempfile::tempdir().unwrap();
    let spec_path = dir.path().join("redact.spec.yaml");
    std::fs::write(
        &spec_path,
        "requirement_uid: REQ-REDACT-001\nuse_case: regression\ninstrumentation:\n  - asan\n\
         constraints:\n  - metric: return_code\n    operator: eq\n    value: 0\n",
    )
    .unwrap();
    let config_path = dir.path().join("sqt-reporter.yaml");
    std::fs::write(
        &config_path,
        format!(
            "project:\n  name: Redaction\n  version: \"1.0\"\n\
             test_specs:\n  files:\n    - \"{}\"\n\
             runner:\n  url: \"{url}\"\n  retry_max: 0\n  retry_backoff_initial_secs: 0\n\
             report:\n  output_dir: \"{}\"\n",
            spec_path.display(),
            dir.path().join("out").display()
        ),
    )
    .unwrap();
    let cfg = config::load_config(&config_path).unwrap();
    let loaded = specs::loader::load_specs(
        &cfg.test_specs.files,
        cfg.runner.job_timeout_secs,
        cfg.runner.job_safety_timeout_secs,
    )
    .unwrap();

    let client = api::ApiClient::new(&cfg.runner.url, Some(TOKEN), (&cfg.runner).into()).unwrap();
    let run_dir = evidence::RunDir::create(&cfg.report.output_dir).unwrap();
    let mut store = evidence::EvidenceStore::new(run_dir).unwrap();
    let (mut result, provenance) =
        orchestrator::run(&loaded, &client, &cfg, CancellationToken::new(), &mut store)
            .await
            .unwrap();
    orchestrator::persist_runner_responses(&client, &mut store);
    let (rep, written) = outputs::write_run_outputs(&mut result, provenance, &mut store, None);

    let terminal = report::render_terminal(&rep, &written.run_dir);
    assert!(!terminal.contains(TOKEN), "token leaked into the terminal summary:\n{terminal}");

    let checked = assert_token_absent_from_tree(&written.run_dir, TOKEN);
    assert!(checked > 5, "the whole run directory and the QDP archive were inspected: {checked}");

    // Redaction really happened, not just omission: the provenance carries the
    // redacted runner fields from /version, and the quoted error and job
    // responses show the marker.
    let report_json = std::fs::read_to_string(&written.report_json).unwrap();
    assert!(report_json.contains("[REDACTED]"), "provenance should show redaction");
    let parsed: serde_json::Value = serde_json::from_str(&report_json).unwrap();
    let provenance = &parsed["provenance"];
    assert!(
        provenance["runner_os"].as_str().unwrap().contains("[REDACTED]"),
        "runner OS should be redacted: {provenance}"
    );
    assert!(
        provenance["config_summary"]["runner_url"].as_str().unwrap() == url,
        "the URL stays usable: {provenance}"
    );
    let runner_evidence = walkdir::WalkDir::new(written.run_dir.join("evidence/runner"))
        .into_iter()
        .filter_map(Result::ok)
        .filter(|e| e.file_type().is_file())
        .map(|e| std::fs::read_to_string(e.path()).unwrap_or_default())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        runner_evidence.contains("[REDACTED]"),
        "recorded Runner responses should show redaction"
    );
}
