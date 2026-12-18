// SPDX-FileCopyrightText: 2026 Ateleris GmbH
// SPDX-License-Identifier: ESA-PL-permissive-2.4

//! The Orchestrator against an in-process mock Runner: full runs on the pass,
//! fail and infrastructure-error paths.

use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
};

use axum::{
    Router,
    extract::Path,
    response::{IntoResponse as _, Json as AJson},
    routing::{get, post},
};
use sqt_reporter::{api, config, evidence, orchestrator, outputs, specs};
use sqt_types::{
    JobAccepted, JobMetrics, JobRequest, JobStatus, JobStatusResponse, MeasurementMode,
    VersionResponse, WorkloadType,
};
use tokio_util::sync::CancellationToken;

// ---------------------------------------------------------------------------
// Mock runner helpers
// ---------------------------------------------------------------------------

/// Spawn a mock Runner on an ephemeral port. Returns the base URL.
async fn spawn_mock_runner() -> String {
    spawn_mock_runner_with("3.0", Arc::new(AtomicUsize::new(0))).await
}

/// Like [`spawn_mock_runner`], but reporting `api_version` and counting job
/// submissions in `submitted`.
async fn spawn_mock_runner_with(api_version: &'static str, submitted: Arc<AtomicUsize>) -> String {
    let no_docs = sqt_types::DocsResponse { documents: vec![], attachments: vec![] };
    spawn_mock_runner_full(api_version, submitted, Some(no_docs)).await
}

/// The full mock: `docs` is what `GET /api/v1/docs` serves, `None` for a 500.
async fn spawn_mock_runner_full(
    api_version: &'static str,
    submitted: Arc<AtomicUsize>,
    docs: Option<sqt_types::DocsResponse>,
) -> String {
    spawn_mock_runner_job(api_version, submitted, docs, completed_job()).await
}

/// The job status every poll of the default mock returns: complete, passing metrics.
fn completed_job() -> JobStatusResponse {
    JobStatusResponse {
        job_id: "test-job-1".into(),
        use_case: WorkloadType::Regression,
        mode: MeasurementMode::Latency,
        repetitions: 1,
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
    }
}

/// A mock Runner whose job-status operation always returns `job`.
async fn spawn_mock_runner_job(
    api_version: &'static str,
    submitted: Arc<AtomicUsize>,
    docs: Option<sqt_types::DocsResponse>,
    job: JobStatusResponse,
) -> String {
    let job_response_clone = Arc::new(job);

    let app = Router::new()
        .route(
            "/api/v1/version",
            get(move || async move {
                AJson(VersionResponse {
                    api_version: api_version.into(),
                    runner_version: "0.1.0-test".into(),
                    target_id: "test-x86".into(),
                    os: "linux".into(),
                    toolchain_versions: std::collections::HashMap::new(),
                    max_concurrent_jobs: None,
                    max_input_bytes: 64 * 1024 * 1024,
                })
            }),
        )
        .route(
            "/api/v1/jobs",
            post(move || async move {
                submitted.fetch_add(1, Ordering::SeqCst);
                AJson(JobAccepted {
                    job_id: "test-job-1".into(),
                    status: sqt_types::AcceptedStatus::Accepted,
                    queue_position: 0,
                    created_at: "2026-01-01T00:00:00Z".into(),
                })
            }),
        )
        .route(
            "/api/v1/jobs/{job_id}",
            get(move || {
                let resp = job_response_clone.clone();
                async move { AJson((*resp).clone()) }
            }),
        )
        .route(
            "/api/v1/docs",
            get(move || {
                let docs = docs.clone();
                async move {
                    match docs {
                        Some(docs) => AJson(docs).into_response(),
                        None => (
                            axum::http::StatusCode::SERVICE_UNAVAILABLE,
                            r#"{"error":{"code":"DOCS_UNAVAILABLE","message":"the Runner's requirement documents are unavailable","timestamp":"2026-01-01T00:00:00Z"}}"#,
                        )
                            .into_response(),
                    }
                }
            }),
        );

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    format!("http://{addr}")
}

fn make_test_config(
    url: &str,
    spec_file: &std::path::Path,
    output_dir: &std::path::Path,
) -> config::SqtConfig {
    make_test_config_files(url, &[spec_file], output_dir)
}

fn make_test_config_files(
    url: &str,
    spec_files: &[&std::path::Path],
    output_dir: &std::path::Path,
) -> config::SqtConfig {
    use std::{fmt::Write as _, io::Write as _};

    let specs = spec_files.iter().fold(String::new(), |mut out, f| {
        let _ = writeln!(out, "    - \"{}\"", f.display());
        out
    });
    let yaml = format!(
        r#"
project:
  name: "Integration Test"
  version: "1.0.0"
test_specs:
  files:
{specs}runner:
  url: "{url}"
  retry_max: 0
  retry_backoff_initial_secs: 0
report:
  output_dir: "{out}"
"#,
        url = url,
        out = output_dir.display()
    );

    let mut tmp = tempfile::NamedTempFile::new().unwrap();
    write!(tmp, "{yaml}").unwrap();
    config::load_config(tmp.path()).unwrap()
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

/// Verifies: SRS-FUNC-007, SRS-OPS-001
#[tokio::test]
async fn full_run_pass_path() {
    let url = spawn_mock_runner().await;
    let dir = tempfile::tempdir().unwrap();

    // Write a minimal spec file
    let spec_path = dir.path().join("test.spec.yaml");
    std::fs::write(
        &spec_path,
        r#"
requirement_uid: REQ-INTEGRATION-001
use_case: regression
constraints:
  - metric: return_code
    operator: eq
    value: 0
  - metric: time.avg_ms
    operator: lte
    value: "200ms"
"#,
    )
    .unwrap();

    let cfg = make_test_config(&url, &spec_path, dir.path());

    let loaded_specs = specs::loader::load_specs(
        &cfg.test_specs.files,
        cfg.runner.job_timeout_secs,
        cfg.runner.job_safety_timeout_secs,
    )
    .unwrap();
    assert_eq!(loaded_specs.len(), 1);

    let client = api::ApiClient::new(&cfg.runner.url, None, (&cfg.runner).into()).unwrap();
    let mut ev_store =
        evidence::EvidenceStore::new(evidence::RunDir::create(dir.path()).unwrap()).unwrap();
    let shutdown = CancellationToken::new();

    let (result, _provenance) =
        orchestrator::run(&loaded_specs, &client, &cfg, shutdown, &mut ev_store).await.unwrap();

    assert!(!result.interrupted);
    assert_eq!(result.results.len(), 1);
    assert_eq!(
        result.results[0].outcome,
        specs::OutcomeKind::Pass,
        "Expected PASS but got {:?}: {:?}",
        result.results[0].outcome,
        result.results[0].outcomes
    );
}

/// Verifies: SRS-FUNC-007, SRS-OPS-001
#[tokio::test]
async fn run_fails_when_constraint_violated() {
    let url = spawn_mock_runner().await;
    let dir = tempfile::tempdir().unwrap();

    let spec_path = dir.path().join("fail.spec.yaml");
    std::fs::write(
        &spec_path,
        r#"
requirement_uid: REQ-INTEGRATION-002
use_case: regression
constraints:
  - metric: time.avg_ms
    operator: lte
    value: "10ms"
"#,
    )
    .unwrap();

    let cfg = make_test_config(&url, &spec_path, dir.path());
    let loaded_specs = specs::loader::load_specs(
        &cfg.test_specs.files,
        cfg.runner.job_timeout_secs,
        cfg.runner.job_safety_timeout_secs,
    )
    .unwrap();
    let client = api::ApiClient::new(&cfg.runner.url, None, (&cfg.runner).into()).unwrap();
    let mut ev_store =
        evidence::EvidenceStore::new(evidence::RunDir::create(dir.path()).unwrap()).unwrap();
    let shutdown = CancellationToken::new();

    let (result, _) =
        orchestrator::run(&loaded_specs, &client, &cfg, shutdown, &mut ev_store).await.unwrap();

    assert_eq!(result.results[0].outcome, specs::OutcomeKind::Fail);
}

/// Verifies: SRS-IF-003, SRS-OPS-006, SRS-REL-003
#[tokio::test]
async fn runner_side_job_failure_is_recorded_with_the_runners_error() {
    let mut job = completed_job();
    job.status = JobStatus::Failed;
    let mut error = sqt_types::JobError::new(
        sqt_types::JobErrorCode::InfrastructureError,
        "binary exited before the first inference",
    );
    error.details = Some(serde_json::from_str(r#"{"stage":"run"}"#).unwrap());
    job.error = Some(error);
    job.metrics = JobMetrics::default();
    let no_docs = sqt_types::DocsResponse { documents: vec![], attachments: vec![] };
    let url = spawn_mock_runner_job("3.0", Arc::new(AtomicUsize::new(0)), Some(no_docs), job).await;
    let dir = tempfile::tempdir().unwrap();

    let spec_path = dir.path().join("failed.spec.yaml");
    std::fs::write(
        &spec_path,
        r"
requirement_uid: REQ-INTEGRATION-FAILED
use_case: regression
constraints:
  - metric: return_code
    operator: eq
    value: 0
",
    )
    .unwrap();

    let cfg = make_test_config(&url, &spec_path, dir.path());
    let loaded_specs = specs::loader::load_specs(
        &cfg.test_specs.files,
        cfg.runner.job_timeout_secs,
        cfg.runner.job_safety_timeout_secs,
    )
    .unwrap();
    let client = api::ApiClient::new(&cfg.runner.url, None, (&cfg.runner).into()).unwrap();
    let mut ev_store =
        evidence::EvidenceStore::new(evidence::RunDir::create(dir.path()).unwrap()).unwrap();

    let (result, _) =
        orchestrator::run(&loaded_specs, &client, &cfg, CancellationToken::new(), &mut ev_store)
            .await
            .unwrap();

    // Before the fix, wait_for_job turned the failed job into an error, so the
    // outcome carried TRANSPORT_ERROR and lost the Runner's message.
    let spec = &result.results[0];
    assert_eq!(spec.outcome, specs::OutcomeKind::InfraError);
    let evidence = &spec.outcomes[0].evidence;
    // The Runner's own code and details, not a generic one (#65).
    assert_eq!(evidence.get("error_code").map(String::as_str), Some("INFRASTRUCTURE_ERROR"));
    assert_eq!(evidence.get("error_details").map(String::as_str), Some(r#"{"stage":"run"}"#));
    assert!(
        spec.outcomes[0].message.starts_with("INFRASTRUCTURE_ERROR: "),
        "{}",
        spec.outcomes[0].message
    );
    assert_eq!(
        evidence.get("error_message").map(String::as_str),
        Some("binary exited before the first inference"),
    );
    assert_eq!(evidence.get("job_id").map(String::as_str), Some("test-job-1"));
}

/// A null metric caused by a tool error fails its constraint with a message
/// naming the tool and the reason (SRS-REL-002); the tool errors are shown
/// per specification in report.json and the PDF (#160).
/// Verifies: SRS-REL-002, SRS-REL-003
#[tokio::test]
async fn a_null_metric_from_a_tool_error_names_the_tool_and_reason() {
    let mut job = completed_job();
    job.tool_errors = vec![sqt_types::ToolError {
        tool: "static_analysis".into(),
        reason: "cppcheck exited with code 1".into(),
    }];
    let no_docs = sqt_types::DocsResponse { documents: vec![], attachments: vec![] };
    let url = spawn_mock_runner_job("3.0", Arc::new(AtomicUsize::new(0)), Some(no_docs), job).await;
    let dir = tempfile::tempdir().unwrap();
    let spec_path = dir.path().join("tool-error.spec.yaml");
    std::fs::write(
        &spec_path,
        "requirement_uid: REQ-TOOL-ERR\nuse_case: regression\nconstraints:\n  \
         - metric: static.warnings\n    operator: eq\n    value: 0\n",
    )
    .unwrap();

    let (report, written) = run_and_write(&url, &spec_path, &dir.path().join("out"), None).await;
    assert_eq!(report.results[0].outcome_kind, sqt_reporter::report::OutcomeKind::Fail);
    let message = &report.results[0].outcomes[0].message;
    assert!(message.contains("static_analysis"), "names the tool: {message}");
    assert!(message.contains("cppcheck exited with code 1"), "names the reason: {message}");
    assert!(!report.results[0].outcomes[0].passed);

    let json: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&written.report_json).unwrap()).unwrap();
    assert_eq!(json["results"][0]["tool_errors"][0]["tool"], "static_analysis");
    assert_eq!(json["results"][0]["tool_errors"][0]["reason"], "cppcheck exited with code 1");
}

/// Verifies: SRS-IF-008, SRS-FUNC-008
#[tokio::test]
async fn run_rejects_incompatible_runner_api_version_before_submitting() {
    let submitted = Arc::new(AtomicUsize::new(0));
    let url = spawn_mock_runner_with("2.1", submitted.clone()).await;
    let dir = tempfile::tempdir().unwrap();

    let spec_path = dir.path().join("version.spec.yaml");
    std::fs::write(
        &spec_path,
        r"
requirement_uid: REQ-INTEGRATION-003
use_case: regression
constraints:
  - metric: return_code
    operator: eq
    value: 0
",
    )
    .unwrap();

    let cfg = make_test_config(&url, &spec_path, dir.path());
    let loaded_specs = specs::loader::load_specs(
        &cfg.test_specs.files,
        cfg.runner.job_timeout_secs,
        cfg.runner.job_safety_timeout_secs,
    )
    .unwrap();
    let client = api::ApiClient::new(&cfg.runner.url, None, (&cfg.runner).into()).unwrap();
    let mut ev_store =
        evidence::EvidenceStore::new(evidence::RunDir::create(dir.path()).unwrap()).unwrap();

    let err =
        orchestrator::run(&loaded_specs, &client, &cfg, CancellationToken::new(), &mut ev_store)
            .await
            .expect_err("a Runner with an incompatible API version must be rejected");

    assert!(err.to_string().contains("incompatible"), "unexpected error: {err}");
    assert_eq!(submitted.load(Ordering::SeqCst), 0, "no job may be submitted");

    // The version response that stopped the run is still kept as evidence.
    orchestrator::persist_runner_responses(&client, &mut ev_store);
    let ids: Vec<&str> = ev_store.manifest().iter().map(|e| e.id.as_str()).collect();
    assert_eq!(ids, ["evidence/runner/0001-get_version.json"]);
}

/// Verifies: SRS-FUNC-004, SRS-OPS-006
#[tokio::test]
async fn unreconcilable_unit_fails_only_its_constraint() {
    let url = spawn_mock_runner().await;
    let dir = tempfile::tempdir().unwrap();

    let good = dir.path().join("good.spec.yaml");
    std::fs::write(
        &good,
        "requirement_uid: REQ-UNIT-OK\nuse_case: regression\nconstraints:\n  \
         - metric: time.avg_ms\n    operator: lte\n    value: \"1s\"\n",
    )
    .unwrap();
    // The mock reports 1024 KB peak RSS; "5ms" cannot be a memory size.
    let bad = dir.path().join("bad.spec.yaml");
    std::fs::write(
        &bad,
        "requirement_uid: REQ-UNIT-BAD\nuse_case: classification\nconstraints:\n  \
         - metric: return_code\n    operator: eq\n    value: 0\n  \
         - metric: memory.peak_rss_kb\n    operator: lte\n    value: \"5ms\"\n",
    )
    .unwrap();

    let cfg = make_test_config_files(&url, &[good.as_path(), bad.as_path()], dir.path());
    let loaded_specs = specs::loader::load_specs(
        &cfg.test_specs.files,
        cfg.runner.job_timeout_secs,
        cfg.runner.job_safety_timeout_secs,
    )
    .unwrap();
    let client = api::ApiClient::new(&cfg.runner.url, None, (&cfg.runner).into()).unwrap();
    let mut ev_store =
        evidence::EvidenceStore::new(evidence::RunDir::create(dir.path()).unwrap()).unwrap();

    let (result, _) =
        orchestrator::run(&loaded_specs, &client, &cfg, CancellationToken::new(), &mut ev_store)
            .await
            .unwrap();

    let by_uid = |uid: &str| result.results.iter().find(|r| r.spec.requirement_uid == uid).unwrap();
    assert_eq!(by_uid("REQ-UNIT-OK").outcome, specs::OutcomeKind::Pass);

    let bad = by_uid("REQ-UNIT-BAD");
    assert_eq!(bad.outcome, specs::OutcomeKind::Fail);
    assert_eq!(bad.outcomes.len(), 2, "both constraints are reported");
    assert!(bad.outcomes[0].passed, "return_code still evaluates: {:?}", bad.outcomes[0]);
    let unit = &bad.outcomes[1];
    assert!(!unit.passed);
    assert!(unit.message.contains("memory.peak_rss_kb"), "{}", unit.message);
    assert!(unit.message.contains("does not reduce"), "{}", unit.message);
}

/// Run one spec against the mock Runner and write all run outputs into
/// `out`. Returns the report and where it was written.
async fn run_and_write(
    url: &str,
    spec_path: &std::path::Path,
    out: &std::path::Path,
    report_copy: Option<&std::path::Path>,
) -> (sqt_reporter::report::Report, outputs::RunOutputs) {
    let cfg = make_test_config(url, spec_path, out);
    let loaded_specs = specs::loader::load_specs(
        &cfg.test_specs.files,
        cfg.runner.job_timeout_secs,
        cfg.runner.job_safety_timeout_secs,
    )
    .unwrap();
    let client = api::ApiClient::new(&cfg.runner.url, None, (&cfg.runner).into()).unwrap();
    let run_dir = evidence::RunDir::create(&cfg.report.output_dir).unwrap();
    let mut ev_store = evidence::EvidenceStore::new(run_dir).unwrap();
    let (mut result, provenance) =
        orchestrator::run(&loaded_specs, &client, &cfg, CancellationToken::new(), &mut ev_store)
            .await
            .unwrap();
    orchestrator::persist_runner_responses(&client, &mut ev_store);
    outputs::write_run_outputs(&mut result, provenance, &mut ev_store, report_copy)
}

/// Run several spec files against the mock Runner and write all run outputs
/// into `out`. Returns the report and where it was written.
async fn run_and_write_files(
    url: &str,
    spec_paths: &[&std::path::Path],
    out: &std::path::Path,
    report_copy: Option<&std::path::Path>,
) -> (sqt_reporter::report::Report, outputs::RunOutputs) {
    let cfg = make_test_config_files(url, spec_paths, out);
    let loaded_specs = specs::loader::load_specs(
        &cfg.test_specs.files,
        cfg.runner.job_timeout_secs,
        cfg.runner.job_safety_timeout_secs,
    )
    .unwrap();
    let client = api::ApiClient::new(&cfg.runner.url, None, (&cfg.runner).into()).unwrap();
    let run_dir = evidence::RunDir::create(&cfg.report.output_dir).unwrap();
    let mut ev_store = evidence::EvidenceStore::new(run_dir).unwrap();
    let (mut result, provenance) =
        orchestrator::run(&loaded_specs, &client, &cfg, CancellationToken::new(), &mut ev_store)
            .await
            .unwrap();
    orchestrator::persist_runner_responses(&client, &mut ev_store);
    outputs::write_run_outputs(&mut result, provenance, &mut ev_store, report_copy)
}

fn sha256_hex(data: &[u8]) -> String {
    use sha2::Digest as _;
    use std::fmt::Write as _;
    sha2::Sha256::digest(data).iter().fold(String::new(), |mut hex, b| {
        let _ = write!(hex, "{b:02x}");
        hex
    })
}

/// Verifies: SRS-FUNC-008, SRS-FUNC-009, SRS-OPS-004
#[tokio::test]
async fn run_writes_report_and_evidence_into_its_own_directory() {
    let url = spawn_mock_runner().await;
    let dir = tempfile::tempdir().unwrap();
    let spec_path = dir.path().join("pass.spec.yaml");
    std::fs::write(
        &spec_path,
        "requirement_uid: REQ-EVIDENCE-001\nuse_case: regression\nconstraints:\n  \
         - metric: return_code\n    operator: eq\n    value: 0\n",
    )
    .unwrap();
    let out = dir.path().join("out");
    let copy = dir.path().join("copy/report.json");

    let (report, written) = run_and_write(&url, &spec_path, &out, Some(&copy)).await;
    let run_id = report.run_id.clone().expect("report names its run");
    assert_eq!(written.run_dir, out.join("runs").join(&run_id));
    assert_eq!(written.report_json, written.run_dir.join("report.json"));

    // The raw Runner responses, in arrival order, byte for byte.
    let runner_dir = written.run_dir.join("evidence/runner");
    let mut raw: Vec<String> = std::fs::read_dir(&runner_dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().into_string().unwrap())
        .collect();
    raw.sort();
    assert_eq!(
        raw,
        [
            "0001-get_version.json",
            "0002-get_docs.json",
            "0003-submit_job-test-job-1.json",
            "0004-get_job_status-test-job-1.json",
        ]
    );
    let served = reqwest::get(format!("{url}/api/v1/jobs/test-job-1")).await.unwrap();
    let served = served.bytes().await.unwrap();
    assert_eq!(std::fs::read(runner_dir.join(&raw[3])).unwrap(), served.as_ref());

    // The manifest lists every evidence file with its SHA-256.
    let manifest: serde_json::Value = serde_json::from_slice(
        &std::fs::read(written.run_dir.join("evidence/manifest.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(manifest["run_id"], run_id.as_str());
    let entries = manifest["entries"].as_array().unwrap();
    assert_eq!(entries.len(), 5, "four responses and one outcomes file");
    for entry in entries {
        let id = entry["id"].as_str().unwrap();
        let data = std::fs::read(written.run_dir.join(id)).unwrap();
        assert_eq!(entry["sha256"], sha256_hex(&data).as_str(), "{id}");
    }

    // The report references its evidence by those ids.
    let json: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&written.report_json).unwrap()).unwrap();
    assert_eq!(json["schema_version"], sqt_reporter::report::SCHEMA_VERSION);
    assert_eq!(json["run_id"], run_id.as_str());
    assert_eq!(json["evidence_manifest"], "evidence/manifest.json");
    assert_eq!(json["discovery"]["status"], "empty", "the mock declares no requirements");
    let ids: Vec<&str> = json["results"][0]["evidence_ids"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap())
        .collect();
    assert_eq!(
        ids,
        [
            "evidence/runner/0004-get_job_status-test-job-1.json",
            "evidence/outcomes/001-REQ-EVIDENCE-001.json"
        ]
    );
    for id in &ids {
        assert!(entries.iter().any(|e| e["id"] == *id), "{id} must be in the manifest");
    }
    let outcomes: serde_json::Value =
        serde_json::from_slice(&std::fs::read(written.run_dir.join(ids[1])).unwrap()).unwrap();
    assert_eq!(outcomes["outcomes"][0]["metric"], "return_code");
    assert_eq!(outcomes["outcomes"][0]["passed"], true);

    // The copy is identical, and the QDP holds the whole run directory.
    assert_eq!(std::fs::read(&copy).unwrap(), std::fs::read(&written.report_json).unwrap());
    let mut qdp = zip::ZipArchive::new(std::fs::File::open(&written.qdp).unwrap()).unwrap();
    for name in ["report.json", "report.pdf", "evidence/manifest.json", ids[0], ids[1]] {
        assert!(qdp.by_name(name).is_ok(), "qdp.zip must contain {name}");
    }

    // A second run gets its own, later directory; the first is untouched.
    let (second, _) = run_and_write(&url, &spec_path, &out, None).await;
    let second_id = second.run_id.unwrap();
    assert!(second_id > run_id, "{second_id} must sort after {run_id}");
    assert!(out.join("runs").join(&run_id).join("report.json").is_file());
}

const BASELINE_SDOC: &str = "[DOCUMENT]\nTITLE: ML-L SRS\n\n[REQUIREMENT]\nUID: REQ-DISC-001\n\
TITLE: Exit code\nVERIFICATION_METHOD: Test\n\n[REQUIREMENT]\nUID: REQ-DISC-002\nTITLE: ECSS process\n\
VERIFICATION_METHOD: Inspection, Review\n";

/// Verifies: SRS-FUNC-018, SRS-FUNC-008
#[tokio::test]
async fn discovered_documents_and_attachments_are_preserved_verbatim() {
    use base64::Engine as _;
    let pdf: &[u8] = b"%PDF-1.4 attestation \x00\xff";
    let docs = sqt_types::DocsResponse {
        documents: vec![sqt_types::StrictdocDocument {
            filename: "ml-l.sdoc".into(),
            title: Some("ML-L SRS".into()),
            content: BASELINE_SDOC.into(),
        }],
        attachments: vec![
            sqt_types::Attachment {
                filename: "attestation.pdf".into(),
                content_type: "application/pdf".into(),
                data: base64::engine::general_purpose::STANDARD.encode(pdf),
            },
            sqt_types::Attachment {
                filename: "broken.bin".into(),
                content_type: "application/octet-stream".into(),
                data: "not base64!".into(),
            },
        ],
    };
    let url = spawn_mock_runner_full("3.0", Arc::new(AtomicUsize::new(0)), Some(docs)).await;
    let dir = tempfile::tempdir().unwrap();
    let spec_path = dir.path().join("disc.spec.yaml");
    std::fs::write(
        &spec_path,
        "requirement_uid: REQ-DISC-001\nuse_case: regression\nconstraints:\n  \
         - metric: return_code\n    operator: eq\n    value: 0\n",
    )
    .unwrap();

    let (report, written) = run_and_write(&url, &spec_path, &dir.path().join("out"), None).await;
    let run = &written.run_dir;

    let d = report.discovery.as_ref().expect("report records the discovery");
    assert_eq!(d.status, "obtained");
    assert_eq!((d.testable, d.compliant_by_declaration), (1, 1));
    assert_eq!(d.response_evidence_id.as_deref(), Some("evidence/runner/0002-get_docs.json"));
    assert_eq!(
        std::fs::read_to_string(run.join(d.documents[0].evidence_id.as_ref().unwrap())).unwrap(),
        BASELINE_SDOC
    );
    assert_eq!(d.documents[0].title.as_deref(), Some("ML-L SRS"));
    assert_eq!(
        std::fs::read(run.join(d.attachments[0].evidence_id.as_ref().unwrap())).unwrap(),
        pdf
    );
    assert!(d.attachments[0].note.is_none());
    assert_eq!(
        std::fs::read(run.join(d.attachments[1].evidence_id.as_ref().unwrap())).unwrap(),
        b"not base64!"
    );
    assert!(d.attachments[1].note.as_deref().unwrap().contains("not valid base64"));

    // The report JSON carries the same record, and the traceability matrix
    // marks the Inspection/Review requirement compliant by declaration.
    let json: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&written.report_json).unwrap()).unwrap();
    assert_eq!(
        json["discovery"]["attachments"][0]["evidence_id"],
        "evidence/discovery/attachments/attestation.pdf"
    );
    let trace: serde_json::Value =
        serde_json::from_slice(&std::fs::read(run.join("traceability.json")).unwrap()).unwrap();
    let declared = trace["entries"].as_array().unwrap().iter().find(|e| e["uid"] == "REQ-DISC-002");
    assert_eq!(declared.unwrap()["status"], "compliant_by_declaration");
}

/// A deleted, testable requirement next to a live one, as SRS-IF-004 has it.
const BASELINE_SDOC_WITH_DELETED: &str = "[DOCUMENT]\nTITLE: SRS\n\n[REQUIREMENT]\n\
UID: REQ-DISC-LIVE\nTITLE: Exit code\nVERIFICATION_METHOD: Test\n\n[REQUIREMENT]\n\
UID: REQ-DISC-DELETED\nTITLE: Withdrawn\nSTATUS: Deleted\nVERIFICATION_METHOD: Test\n";

/// Verifies: SRS-FUNC-018, SRS-OPS-001
#[tokio::test]
async fn deleted_requirement_does_not_make_the_run_uncovered() {
    let docs = sqt_types::DocsResponse {
        documents: vec![sqt_types::StrictdocDocument {
            filename: "srs.sdoc".into(),
            title: None,
            content: BASELINE_SDOC_WITH_DELETED.into(),
        }],
        attachments: vec![],
    };
    let url = spawn_mock_runner_full("3.0", Arc::new(AtomicUsize::new(0)), Some(docs)).await;
    let dir = tempfile::tempdir().unwrap();
    // A spec for the live requirement only: the deleted one has none.
    let spec_path = dir.path().join("del.spec.yaml");
    std::fs::write(
        &spec_path,
        "requirement_uid: REQ-DISC-LIVE\nuse_case: regression\nconstraints:\n  \
         - metric: return_code\n    operator: eq\n    value: 0\n",
    )
    .unwrap();

    // `run_and_write` unwraps the session, which fails with UNCOVERED when a
    // declared testable requirement has no spec; the deleted requirement must
    // not trigger that.
    let (report, written) = run_and_write(&url, &spec_path, &dir.path().join("out"), None).await;
    let d = report.discovery.as_ref().expect("report records the discovery");
    assert_eq!((d.testable, d.compliant_by_declaration), (1, 0), "deleted is not testable");

    // The matrix keeps the live requirement and leaves the deleted one out.
    let trace: serde_json::Value =
        serde_json::from_slice(&std::fs::read(written.run_dir.join("traceability.json")).unwrap())
            .unwrap();
    let entries = trace["entries"].as_array().unwrap();
    assert!(entries.iter().any(|e| e["uid"] == "REQ-DISC-LIVE"));
    assert!(
        !entries.iter().any(|e| e["uid"] == "REQ-DISC-DELETED"),
        "a deleted requirement must not appear in the matrix: {entries:?}"
    );
}

/// A 503 `DOCS_UNAVAILABLE` from `/docs` stops the run before any job is
/// submitted with a clear message, and the blocked-run report still lists the
/// specification as an infrastructure error (#160, SRS-FUNC-018).
/// Verifies: SRS-FUNC-018, SRS-OPS-006
#[tokio::test]
async fn unavailable_documents_stop_the_run_before_any_submission() {
    let submitted = Arc::new(AtomicUsize::new(0));
    let url = spawn_mock_runner_full("3.0", submitted.clone(), None).await;
    let dir = tempfile::tempdir().unwrap();
    let spec_path = dir.path().join("disc.spec.yaml");
    std::fs::write(
        &spec_path,
        "requirement_uid: REQ-DISC-003\nuse_case: regression\nconstraints:\n  \
         - metric: return_code\n    operator: eq\n    value: 0\n",
    )
    .unwrap();
    let cfg = make_test_config(&url, &spec_path, dir.path());
    let loaded_specs = specs::loader::load_specs(
        &cfg.test_specs.files,
        cfg.runner.job_timeout_secs,
        cfg.runner.job_safety_timeout_secs,
    )
    .unwrap();
    let client = api::ApiClient::new(&cfg.runner.url, None, (&cfg.runner).into()).unwrap();
    let mut ev_store =
        evidence::EvidenceStore::new(evidence::RunDir::create(dir.path()).unwrap()).unwrap();

    let stopped = orchestrator::run_with_abort(
        &loaded_specs,
        &client,
        &cfg,
        CancellationToken::new(),
        CancellationToken::new(),
        &mut ev_store,
    )
    .await
    .expect_err("unavailable documents must not count as an empty discovery");

    let reason = stopped.to_string();
    assert!(
        reason.contains("the Runner's requirement documents are unavailable"),
        "the message must say the documents are unavailable: {reason}"
    );
    assert!(reason.contains("DOCS_UNAVAILABLE"), "the Runner's code is kept: {reason}");
    assert_eq!(submitted.load(Ordering::SeqCst), 0, "no job may be submitted");

    // main.rs writes the blocked-run report; it records the spec as an
    // infrastructure error and fails the gate (exit code 1).
    let (mut result, provenance) = orchestrator::blocked_run(
        &loaded_specs,
        &cfg,
        &reason,
        stopped.version.as_ref(),
        stopped.interrupted,
        stopped.requirement_set,
        stopped.discovery,
    );
    assert_eq!(result.results[0].outcome, specs::OutcomeKind::InfraError);
    assert!(
        result.results[0].outcomes[0].message.contains("requirement documents are unavailable")
    );
    orchestrator::persist_runner_responses(&client, &mut ev_store);
    let (report, written) =
        outputs::write_run_outputs(&mut result, provenance, &mut ev_store, None);
    assert_eq!(
        sqt_reporter::report::exit_code(report.interrupted, &report.summary),
        1,
        "a run blocked at the start fails the gate"
    );
    let report_json: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&written.report_json).unwrap()).unwrap();
    assert_eq!(report_json["results"][0]["outcome_kind"], "INFRA_ERROR");
    assert!(
        report_json["results"][0]["outcomes"][0]["message"]
            .as_str()
            .unwrap()
            .contains("requirement documents are unavailable"),
        "{report_json}"
    );
    // The failing response itself is evidence (persisted as main.rs does).
    let docs = ev_store.manifest().iter().find(|e| e.id.contains("get_docs")).unwrap();
    assert_eq!(docs.details["http_status"], "503");
}

// ---------------------------------------------------------------------------
// Reproducibility constraint (SRS-REL-004)
// ---------------------------------------------------------------------------

/// A job-status response whose `output` block reports `result_consistent`, or
/// no `output` block at all for `None`.
fn job_with_output(result_consistent: Option<bool>) -> JobStatusResponse {
    let mut job = completed_job();
    job.output = result_consistent.map(|consistent| sqt_types::JobOutput {
        output_type: sqt_types::OutputType::RegressionValues,
        result_consistent: consistent,
        outputs: None,
        outputs_checksum: None,
    });
    job
}

/// A specification that declares a reproducibility constraint on the Runner's
/// `output.result_consistent` indicator.
const REPRODUCIBILITY_SPEC: &str = "requirement_uid: REQ-REL-004\nuse_case: regression\n\
    constraints:\n  - metric: output.result_consistent\n    operator: eq\n    value: true\n";

/// Run [`REPRODUCIBILITY_SPEC`] against a mock Runner whose job reports
/// `result_consistent` (or no `output` block for `None`), write the run
/// outputs, and return the report JSON.
async fn run_reproducibility(
    dir: &std::path::Path,
    result_consistent: Option<bool>,
) -> (outputs::RunOutputs, serde_json::Value) {
    let no_docs = sqt_types::DocsResponse { documents: vec![], attachments: vec![] };
    let url = spawn_mock_runner_job(
        "3.0",
        Arc::new(AtomicUsize::new(0)),
        Some(no_docs),
        job_with_output(result_consistent),
    )
    .await;
    let spec_path = dir.join("reproducibility.spec.yaml");
    std::fs::write(&spec_path, REPRODUCIBILITY_SPEC).unwrap();
    let (_, written) = run_and_write(&url, &spec_path, &dir.join("out"), None).await;
    let json: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&written.report_json).unwrap()).unwrap();
    (written, json)
}

/// Verifies: SRS-REL-004
#[tokio::test]
async fn reproducibility_constraint_passes_when_the_runner_reports_identical_outputs() {
    let dir = tempfile::tempdir().unwrap();
    let (_, json) = run_reproducibility(dir.path(), Some(true)).await;

    assert_eq!(json["results"][0]["outcome_kind"], "PASS", "{json}");
    assert_eq!(json["results"][0]["outcomes"][0]["metric"], "output.result_consistent");
    assert_eq!(json["results"][0]["outcomes"][0]["operator"], "==");
    assert_eq!(json["results"][0]["outcomes"][0]["passed"], true);
    assert_eq!(json["results"][0]["target"]["result_consistent"], true);
}

/// Verifies: SRS-REL-004
#[tokio::test]
async fn reproducibility_constraint_fails_when_the_runner_reports_different_outputs() {
    let dir = tempfile::tempdir().unwrap();
    let (written, json) = run_reproducibility(dir.path(), Some(false)).await;

    assert_eq!(json["results"][0]["outcome_kind"], "FAIL", "{json}");
    let outcome = &json["results"][0]["outcomes"][0];
    assert_eq!(outcome["metric"], "output.result_consistent");
    assert_eq!(outcome["passed"], false);
    assert!(outcome["message"].as_str().unwrap().contains("FAIL"), "{outcome}");
    // The Runner's false indicator is shown in the report, not hidden.
    assert_eq!(json["results"][0]["target"]["result_consistent"], false);
    let report = std::fs::read_to_string(&written.report_json).unwrap();
    assert!(report.contains("\"result_consistent\": false"), "{report}");
}

/// Verifies: SRS-REL-002, SRS-REL-004
#[tokio::test]
async fn reproducibility_constraint_fails_without_an_output_block() {
    let dir = tempfile::tempdir().unwrap();
    let (_, json) = run_reproducibility(dir.path(), None).await;

    assert_eq!(json["results"][0]["outcome_kind"], "FAIL", "{json}");
    let outcome = &json["results"][0]["outcomes"][0];
    assert_eq!(outcome["metric"], "output.result_consistent");
    assert_eq!(outcome["passed"], false);
    assert!(outcome["message"].as_str().unwrap().contains("metric unavailable"), "{outcome}");
    // No job reported an indicator, so the report states none.
    assert!(
        json["results"][0]["target"].get("result_consistent").is_none()
            || json["results"][0]["target"]["result_consistent"].is_null(),
        "{json}"
    );
}

/// Two testable requirements in the Runner's documents: one has a spec, the
/// other has none, so coverage stops the run.
const BASELINE_SDOC_UNCOVERED: &str = "[DOCUMENT]\nTITLE: SRS\n\n[REQUIREMENT]\n\
UID: REQ-DISC-COVERED\nTITLE: Covered\nVERIFICATION_METHOD: Test\n\n[REQUIREMENT]\n\
UID: REQ-DISC-UNCOVERED\nTITLE: Uncovered\nVERIFICATION_METHOD: Test\n";

/// Verifies: SRS-FUNC-018, SRS-FUNC-010, SRS-DATA-003
#[tokio::test]
async fn uncovered_run_after_discovery_keeps_discovery_and_writes_uncovered_matrix() {
    let docs = sqt_types::DocsResponse {
        documents: vec![sqt_types::StrictdocDocument {
            filename: "srs.sdoc".into(),
            title: Some("SRS".into()),
            content: BASELINE_SDOC_UNCOVERED.into(),
        }],
        attachments: vec![],
    };
    let url = spawn_mock_runner_full("3.0", Arc::new(AtomicUsize::new(0)), Some(docs)).await;
    let dir = tempfile::tempdir().unwrap();
    let spec_path = dir.path().join("covered.spec.yaml");
    std::fs::write(
        &spec_path,
        "requirement_uid: REQ-DISC-COVERED\nuse_case: regression\nrepetitions: 4\n\
         warmup_repetitions: 1\nconstraints:\n  - metric: return_code\n    operator: eq\n    value: 0\n",
    )
    .unwrap();
    let cfg = make_test_config(&url, &spec_path, dir.path());
    let loaded_specs = specs::loader::load_specs(
        &cfg.test_specs.files,
        cfg.runner.job_timeout_secs,
        cfg.runner.job_safety_timeout_secs,
    )
    .unwrap();
    let client = api::ApiClient::new(&cfg.runner.url, None, (&cfg.runner).into()).unwrap();
    let mut ev_store =
        evidence::EvidenceStore::new(evidence::RunDir::create(dir.path()).unwrap()).unwrap();

    let stopped = orchestrator::run_with_abort(
        &loaded_specs,
        &client,
        &cfg,
        CancellationToken::new(),
        CancellationToken::new(),
        &mut ev_store,
    )
    .await
    .expect_err("an uncovered testable requirement stops the run");
    assert_eq!(
        stopped.discovery.as_ref().expect("discovery is carried through RunStopped").testable,
        2
    );
    assert_eq!(
        stopped
            .requirement_set
            .as_ref()
            .expect("the requirement set is carried through RunStopped")
            .testable
            .len(),
        2
    );

    let reason = stopped.to_string();
    let (mut result, provenance) = orchestrator::blocked_run(
        &loaded_specs,
        &cfg,
        &reason,
        stopped.version.as_ref(),
        stopped.interrupted,
        stopped.requirement_set,
        stopped.discovery,
    );
    orchestrator::persist_runner_responses(&client, &mut ev_store);
    let (report, written) =
        outputs::write_run_outputs(&mut result, provenance, &mut ev_store, None);

    let report_json: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&written.report_json).unwrap()).unwrap();
    assert_eq!(report_json["discovery"]["status"], "obtained");
    assert_eq!(report_json["discovery"]["testable"], 2);
    assert!(report.discovery.is_some(), "the blocked report keeps its discovery block");

    let trace: serde_json::Value =
        serde_json::from_slice(&std::fs::read(written.run_dir.join("traceability.json")).unwrap())
            .unwrap();
    assert_eq!(
        trace["provenance"]["config_summary"]["project_name"], "Integration Test",
        "the matrix carries the report's provenance (SRS-DATA-003)"
    );
    let entries = trace["entries"].as_array().unwrap();
    let uncovered = entries
        .iter()
        .find(|e| e["uid"] == "REQ-DISC-UNCOVERED")
        .expect("the Uncovered row is written");
    assert_eq!(uncovered["status"], "uncovered");
    assert!(uncovered["outcome"].is_null());
    let covered = entries
        .iter()
        .find(|e| e["uid"] == "REQ-DISC-COVERED")
        .expect("the covered requirement has a row");
    assert_eq!(covered["status"], "tested");
    assert_eq!(covered["outcome"], "INFRA_ERROR", "the blocked spec is visible");
    assert_eq!(covered["constraints"][0]["metric"], "return_code");
    assert_eq!(covered["constraints"][0]["operator"], "==");
    assert_eq!(covered["constraints"][0]["expected"], 0.0);
    assert_eq!(covered["measurements"][0]["repetitions"], 4);
    assert_eq!(covered["measurements"][0]["warmup_repetitions"], 1);
    assert_eq!(covered["measurements"][0]["mode"], "latency");

    let text = std::fs::read_to_string(written.run_dir.join("traceability.txt")).unwrap();
    assert!(text.contains("REQ-DISC-UNCOVERED"), "{text}");
    assert!(text.contains("uncovered"), "{text}");
}

/// Verifies: SRS-FUNC-018
#[tokio::test]
async fn a_document_without_requirements_is_an_empty_discovery_not_a_coverage_failure() {
    let docs = sqt_types::DocsResponse {
        documents: vec![sqt_types::StrictdocDocument {
            filename: "empty.sdoc".into(),
            title: Some("Empty".into()),
            content: "[DOCUMENT]\nTITLE: Empty\n".into(),
        }],
        attachments: vec![],
    };
    let url = spawn_mock_runner_full("3.0", Arc::new(AtomicUsize::new(0)), Some(docs)).await;
    let dir = tempfile::tempdir().unwrap();
    let spec_path = dir.path().join("project.spec.yaml");
    std::fs::write(
        &spec_path,
        "requirement_uid: REQ-PROJECT-ONLY\nuse_case: regression\nconstraints:\n  \
         - metric: return_code\n    operator: eq\n    value: 0\n",
    )
    .unwrap();
    let (report, written) = run_and_write(&url, &spec_path, &dir.path().join("out"), None).await;
    let discovery = report.discovery.as_ref().expect("discovery is recorded");
    assert_eq!(discovery.status, "empty", "no requirement blocks means empty set");
    assert_eq!(discovery.testable, 0);
    assert!(report.results[0].passed, "the project spec still ran");
    let json: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&written.report_json).unwrap()).unwrap();
    assert_eq!(json["discovery"]["status"], "empty");
}

/// Verifies: SRS-FUNC-010, SRS-FUNC-018, SRS-DATA-002
#[tokio::test]
async fn a_run_without_runner_docs_writes_the_matrix_from_the_specs_with_a_note() {
    let no_docs = sqt_types::DocsResponse { documents: vec![], attachments: vec![] };
    let url = spawn_mock_runner_full("3.0", Arc::new(AtomicUsize::new(0)), Some(no_docs)).await;
    let dir = tempfile::tempdir().unwrap();
    let pass_spec = dir.path().join("pass.spec.yaml");
    std::fs::write(
        &pass_spec,
        "requirement_uid: REQ-NODOCS-PASS\nuse_case: regression\nconstraints:\n  \
         - metric: return_code\n    operator: eq\n    value: 0\n",
    )
    .unwrap();
    let fail_spec = dir.path().join("fail.spec.yaml");
    std::fs::write(
        &fail_spec,
        "requirement_uid: REQ-NODOCS-FAIL\nuse_case: regression\nconstraints:\n  \
         - metric: time.avg_ms\n    operator: lte\n    value: \"10ms\"\n",
    )
    .unwrap();

    let (report, written) =
        run_and_write_files(&url, &[&pass_spec, &fail_spec], &dir.path().join("out"), None).await;

    let note = sqt_reporter::traceability::NO_BASELINE_NOTE;
    let trace: serde_json::Value = serde_json::from_slice(
        &std::fs::read(written.run_dir.join("traceability.json")).expect("traceability.json"),
    )
    .unwrap();
    assert_eq!(trace["schema_version"], sqt_reporter::traceability::SCHEMA_VERSION);
    assert_eq!(trace["note"], note);
    assert_eq!(trace["summary"]["project_declared"], 2);
    let entries = trace["entries"].as_array().unwrap();
    assert_eq!(entries.len(), 2, "one row per spec requirement UID: {entries:?}");
    let row = |uid: &str| {
        entries
            .iter()
            .find(|e| e["uid"] == uid)
            .unwrap_or_else(|| panic!("no matrix row for {uid}: {entries:?}"))
    };
    assert_eq!(row("REQ-NODOCS-PASS")["status"], "project_declared");
    assert_eq!(row("REQ-NODOCS-PASS")["outcome"], "PASS");
    assert_eq!(row("REQ-NODOCS-FAIL")["status"], "project_declared");
    assert_eq!(row("REQ-NODOCS-FAIL")["outcome"], "FAIL");

    let text = std::fs::read_to_string(written.run_dir.join("traceability.txt"))
        .expect("traceability.txt");
    assert!(text.contains(&format!("Note: {note}")), "{text}");
    assert!(text.contains("Entry REQ-NODOCS-PASS UID: REQ-NODOCS-PASS"), "{text}");
    assert!(text.contains("Entry REQ-NODOCS-PASS status: project_declared"), "{text}");
    assert!(text.contains("Entry REQ-NODOCS-PASS outcome: PASS"), "{text}");
    assert!(text.contains("Entry REQ-NODOCS-FAIL status: project_declared"), "{text}");
    assert!(text.contains("Entry REQ-NODOCS-FAIL outcome: FAIL"), "{text}");

    let report_json: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&written.report_json).unwrap()).unwrap();
    assert_eq!(report_json["discovery"]["status"], "empty");
    assert_eq!(report_json["note"], note, "report.json carries the same note");
    assert_eq!(report.note.as_deref(), Some(note));

    let mut qdp = zip::ZipArchive::new(std::fs::File::open(&written.qdp).unwrap()).unwrap();
    assert!(qdp.by_name("traceability.json").is_ok(), "qdp.zip includes traceability.json");
    assert!(qdp.by_name("traceability.txt").is_ok(), "qdp.zip includes traceability.txt");
}

/// Verifies: SRS-FUNC-018, SRS-FUNC-010
#[tokio::test]
async fn a_duplicate_requirement_uid_is_one_matrix_row_and_recorded_in_discovery() {
    let req = "[REQUIREMENT]\nUID: REQ-DISC-DUP\nTITLE: Duplicate\nVERIFICATION_METHOD: Test\n";
    let docs = sqt_types::DocsResponse {
        documents: vec![
            sqt_types::StrictdocDocument {
                filename: "a.sdoc".into(),
                title: None,
                content: req.into(),
            },
            sqt_types::StrictdocDocument {
                filename: "b.sdoc".into(),
                title: None,
                content: req.into(),
            },
        ],
        attachments: vec![],
    };
    let url = spawn_mock_runner_full("3.0", Arc::new(AtomicUsize::new(0)), Some(docs)).await;
    let dir = tempfile::tempdir().unwrap();
    let spec_path = dir.path().join("dup.spec.yaml");
    std::fs::write(
        &spec_path,
        "requirement_uid: REQ-DISC-DUP\nuse_case: regression\nconstraints:\n  \
         - metric: return_code\n    operator: eq\n    value: 0\n",
    )
    .unwrap();
    let (report, written) = run_and_write(&url, &spec_path, &dir.path().join("out"), None).await;
    let discovery = report.discovery.as_ref().expect("discovery is recorded");
    assert_eq!(discovery.duplicate_uids, ["REQ-DISC-DUP"]);
    assert_eq!(discovery.testable, 1, "the duplicate is not counted twice");
    let trace: serde_json::Value =
        serde_json::from_slice(&std::fs::read(written.run_dir.join("traceability.json")).unwrap())
            .unwrap();
    let entries = trace["entries"].as_array().unwrap();
    assert_eq!(
        entries.iter().filter(|e| e["uid"] == "REQ-DISC-DUP").count(),
        1,
        "one row for the duplicate UID: {entries:?}"
    );
}

// ---------------------------------------------------------------------------
// Missing measurements, missing reference data and per-job schema validation
// ---------------------------------------------------------------------------

/// A null metric in a `complete` job response is a failing constraint
/// (SRS-REL-002): the spec is a FAIL naming the missing measurement, never an
/// `INFRA_ERROR` and never a pass.
/// Verifies: SRS-REL-002, SRS-FUNC-005
#[tokio::test]
async fn a_null_constrained_metric_fails_the_spec_end_to_end() {
    let mut job = completed_job();
    job.metrics = JobMetrics { return_code: Some(0), time_avg_ms: None, ..Default::default() };
    let no_docs = sqt_types::DocsResponse { documents: vec![], attachments: vec![] };
    let url = spawn_mock_runner_job("3.0", Arc::new(AtomicUsize::new(0)), Some(no_docs), job).await;
    let dir = tempfile::tempdir().unwrap();
    let spec_path = dir.path().join("null-metric.spec.yaml");
    std::fs::write(
        &spec_path,
        "requirement_uid: REQ-NULL-METRIC\nuse_case: regression\nconstraints:\n  \
         - metric: return_code\n    operator: eq\n    value: 0\n  \
         - metric: time.avg_ms\n    operator: lte\n    value: \"200ms\"\n",
    )
    .unwrap();

    let (_report, written) = run_and_write(&url, &spec_path, &dir.path().join("out"), None).await;
    let json: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&written.report_json).unwrap()).unwrap();
    assert_eq!(json["results"][0]["outcome_kind"], "FAIL", "{json}");
    let outcomes = json["results"][0]["outcomes"].as_array().unwrap();
    assert_eq!(outcomes[1]["metric"], "time.avg_ms");
    assert_eq!(outcomes[1]["passed"], false);
    let message = outcomes[1]["message"].as_str().unwrap();
    assert!(message.contains("time.avg_ms"), "{message}");
    assert!(message.contains("metric unavailable"), "{message}");
    assert!(message.ends_with("FAIL"), "{message}");
    assert!(outcomes[0]["passed"].as_bool().unwrap(), "the measured constraint still passes");
}

/// A specification that declares an `ml.*` accuracy constraint without
/// reference labels evaluates to a failing constraint with an explanatory
/// message (SRS-FUNC-017), not an infrastructure error and not a silent skip.
/// The loader rejects such a spec before it runs (see `ml_constraints_require_their_reference_data`),
/// so the specification is built directly to exercise the orchestrator's path
/// through a full session against the mock Runner.
/// Verifies: SRS-FUNC-017, SRS-REL-002
#[tokio::test]
async fn an_accuracy_constraint_without_reference_labels_fails_with_a_reason() {
    let mut job = completed_job();
    job.use_case = WorkloadType::Classification;
    job.output = Some(sqt_types::JobOutput {
        output_type: sqt_types::OutputType::ClassificationLabels,
        result_consistent: true,
        outputs: Some(vec![serde_json::json!("cat")]),
        outputs_checksum: None,
    });
    let no_docs = sqt_types::DocsResponse { documents: vec![], attachments: vec![] };
    let url = spawn_mock_runner_job("3.0", Arc::new(AtomicUsize::new(0)), Some(no_docs), job).await;
    let dir = tempfile::tempdir().unwrap();
    // The spec is loaded from YAML: the loader accepts an accuracy constraint
    // without reference labels, and the run records it as failing (SRS-FUNC-017).
    let spec_path = dir.path().join("accuracy.spec.yaml");
    std::fs::write(
        &spec_path,
        "requirement_uid: REQ-ACCURACY-REF\nuse_case: classification\nconstraints:\n  \
         - metric: return_code\n    operator: eq\n    value: 0\n  \
         - metric: ml.accuracy\n    operator: gte\n    value: 0.9\n",
    )
    .unwrap();
    let cfg = make_test_config(&url, &spec_path, &dir.path().join("out"));
    let spec = specs::loader::load_specs(
        &cfg.test_specs.files,
        cfg.runner.job_timeout_secs,
        cfg.runner.job_safety_timeout_secs,
    )
    .unwrap()
    .remove(0);
    assert!(spec.reference_outputs.is_none());
    let client = api::ApiClient::new(&cfg.runner.url, None, (&cfg.runner).into()).unwrap();
    let out = dir.path().join("out");
    let mut ev_store =
        evidence::EvidenceStore::new(evidence::RunDir::create(&out).unwrap()).unwrap();
    let (mut result, provenance) =
        orchestrator::run(&[spec], &client, &cfg, CancellationToken::new(), &mut ev_store)
            .await
            .unwrap();
    let (_, written) = outputs::write_run_outputs(&mut result, provenance, &mut ev_store, None);

    let json: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&written.report_json).unwrap()).unwrap();
    assert_eq!(json["results"][0]["outcome_kind"], "FAIL", "{json}");
    let outcomes = json["results"][0]["outcomes"].as_array().unwrap();
    assert_eq!(outcomes[1]["metric"], "ml.accuracy");
    assert_eq!(outcomes[1]["passed"], false);
    let message = outcomes[1]["message"].as_str().unwrap();
    assert!(message.contains("ml.accuracy"), "{message}");
    assert!(message.contains("reference_outputs"), "{message}");
    assert!(message.ends_with("FAIL"), "{message}");
}

/// A mock Runner for two jobs: the `regression` job's status response carries
/// another job's `job_id` (a contract schema violation, SRS-IF-007); the
/// `classification` job completes normally. Cancel acknowledges `cancelled`.
async fn spawn_schema_violating_runner() -> (String, Arc<AtomicUsize>) {
    let cancels = Arc::new(AtomicUsize::new(0));
    let cancel_count = cancels.clone();
    let mut bad = completed_job();
    bad.job_id = "some-other-job".into();
    let bad = Arc::new(bad);
    let app = Router::new()
        .route(
            "/api/v1/version",
            get(|| async {
                AJson(VersionResponse {
                    api_version: "3.0".into(),
                    runner_version: "0.1.0-test".into(),
                    target_id: "test-x86".into(),
                    os: "linux".into(),
                    toolchain_versions: std::collections::HashMap::new(),
                    max_concurrent_jobs: Some(2),
                    max_input_bytes: 64 * 1024 * 1024,
                })
            }),
        )
        .route(
            "/api/v1/docs",
            get(|| async {
                AJson(sqt_types::DocsResponse { documents: vec![], attachments: vec![] })
            }),
        )
        .route(
            "/api/v1/jobs",
            post(|AJson(req): AJson<JobRequest>| async move {
                let job_id = match req.use_case {
                    WorkloadType::Regression => "job-regression",
                    _ => "job-classification",
                };
                AJson(JobAccepted {
                    job_id: job_id.into(),
                    status: sqt_types::AcceptedStatus::Accepted,
                    queue_position: 0,
                    created_at: "2026-01-01T00:00:00Z".into(),
                })
            }),
        )
        .route(
            "/api/v1/jobs/{job_id}",
            get(move |Path(job_id): Path<String>| {
                let bad = bad.clone();
                async move {
                    if job_id == "job-regression" {
                        AJson((*bad).clone())
                    } else {
                        let mut good = completed_job();
                        good.job_id = job_id;
                        AJson(good)
                    }
                }
            }),
        )
        .route(
            "/api/v1/jobs/{job_id}/cancel",
            post(move |Path(job_id): Path<String>| {
                cancel_count.fetch_add(1, Ordering::SeqCst);
                async move {
                    let mut cancelled = completed_job();
                    cancelled.job_id = job_id;
                    cancelled.status = JobStatus::Cancelled;
                    AJson(cancelled)
                }
            }),
        );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (format!("http://{addr}"), cancels)
}

/// A per-job schema violation (SRS-IF-007) makes that specification an
/// `INFRA_ERROR` with the schema discrepancy in its message, while the other
/// specification of the same run is unaffected and still passes.
/// Verifies: SRS-IF-007, SRS-OPS-006
#[tokio::test]
async fn a_non_conformant_job_response_fails_only_its_spec_with_the_discrepancy() {
    let (url, cancels) = spawn_schema_violating_runner().await;
    let dir = tempfile::tempdir().unwrap();
    let bad = dir.path().join("bad.spec.yaml");
    std::fs::write(
        &bad,
        "requirement_uid: REQ-SCHEMA-BAD\nuse_case: regression\nconstraints:\n  \
         - metric: return_code\n    operator: eq\n    value: 0\n",
    )
    .unwrap();
    let good = dir.path().join("good.spec.yaml");
    std::fs::write(
        &good,
        "requirement_uid: REQ-SCHEMA-GOOD\nuse_case: classification\nconstraints:\n  \
         - metric: return_code\n    operator: eq\n    value: 0\n",
    )
    .unwrap();

    let cfg = make_test_config_files(&url, &[bad.as_path(), good.as_path()], dir.path());
    let loaded_specs = specs::loader::load_specs(
        &cfg.test_specs.files,
        cfg.runner.job_timeout_secs,
        cfg.runner.job_safety_timeout_secs,
    )
    .unwrap();
    let client = api::ApiClient::new(&cfg.runner.url, None, (&cfg.runner).into()).unwrap();
    let mut ev_store =
        evidence::EvidenceStore::new(evidence::RunDir::create(dir.path()).unwrap()).unwrap();
    let (result, _) =
        orchestrator::run(&loaded_specs, &client, &cfg, CancellationToken::new(), &mut ev_store)
            .await
            .unwrap();

    let by_uid = |uid: &str| result.results.iter().find(|r| r.spec.requirement_uid == uid).unwrap();
    let bad = by_uid("REQ-SCHEMA-BAD");
    assert_eq!(bad.outcome, specs::OutcomeKind::InfraError);
    let message = &bad.outcomes[0].message;
    assert!(message.contains("schema:"), "the discrepancy is reported: {message}");
    assert!(message.contains("does not match the requested job"), "{message}");
    assert!(message.contains("job-regression"), "{message}");
    assert!(
        message.contains("cancelled it on the Runner"),
        "the affected job is not left running: {message}"
    );
    assert_eq!(cancels.load(Ordering::SeqCst), 1, "the affected job was cancelled on the Runner");

    let good = by_uid("REQ-SCHEMA-GOOD");
    assert_eq!(
        good.outcome,
        specs::OutcomeKind::Pass,
        "the other spec is unaffected: {:?}",
        good.outcomes
    );
    assert!(result.results.iter().filter(|r| r.outcome == specs::OutcomeKind::Pass).count() == 1);
}

// ---------------------------------------------------------------------------
// Implicit exit-code gate (#144)
// ---------------------------------------------------------------------------

/// A timing-only spec (no constraint on `return_code`) passes when the binary
/// exits 0; the report carries the implicit `return_code == 0` row as its own
/// outcome (SRS-OPS-001).
/// Verifies: SRS-OPS-001
#[tokio::test]
async fn implicit_return_code_gate_passes_on_zero_for_a_timing_only_spec() {
    let url = spawn_mock_runner().await;
    let dir = tempfile::tempdir().unwrap();
    let spec_path = dir.path().join("timing.spec.yaml");
    std::fs::write(
        &spec_path,
        "requirement_uid: REQ-RC-GATE-0\nuse_case: regression\nconstraints:\n  \
         - metric: time.avg_ms\n    operator: lte\n    value: \"200ms\"\n",
    )
    .unwrap();

    let (report, written) = run_and_write(&url, &spec_path, &dir.path().join("out"), None).await;
    assert!(report.results[0].passed, "rc 0 passes a timing-only spec");
    let json: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&written.report_json).unwrap()).unwrap();
    assert_eq!(json["results"][0]["outcome_kind"], "PASS", "{json}");
    let outcomes = json["results"][0]["outcomes"].as_array().unwrap();
    assert_eq!(outcomes.len(), 2, "the timing constraint and the implicit gate: {outcomes:?}");
    assert_eq!(outcomes[0]["metric"], "time.avg_ms");
    assert_eq!(outcomes[0]["passed"], true);
    assert_eq!(outcomes[1]["metric"], "return_code");
    assert_eq!(outcomes[1]["operator"], "==");
    assert_eq!(outcomes[1]["expected"], 0.0);
    assert_eq!(outcomes[1]["actual"], 0.0);
    assert_eq!(outcomes[1]["passed"], true);
    assert_eq!(outcomes[1]["outcome_kind"], "PASS");
    let message = outcomes[1]["message"].as_str().unwrap();
    assert!(message.contains("the binary exited with code 0"), "{message}");
    assert!(message.contains("does not constrain return_code requires 0"), "{message}");
}

/// A non-zero exit fails a spec that does not constrain `return_code`, even
/// when every declared constraint passed, and the report, evidence file and
/// traceability matrix show the implicit `return_code == 0` failure
/// (SRS-OPS-001, SRS-REL-002).
/// Verifies: SRS-OPS-001, SRS-REL-002
#[tokio::test]
async fn non_zero_exit_fails_a_spec_without_a_return_code_constraint() {
    let mut job = completed_job();
    job.metrics.return_code = Some(1);
    let docs = sqt_types::DocsResponse {
        documents: vec![sqt_types::StrictdocDocument {
            filename: "ml-l.sdoc".into(),
            title: Some("ML-L SRS".into()),
            content: "[REQUIREMENT]\nUID: REQ-RC-GATE-1\nTITLE: Exit code\n\
                      VERIFICATION_METHOD: Test\n"
                .into(),
        }],
        attachments: vec![],
    };
    let url = spawn_mock_runner_job("3.0", Arc::new(AtomicUsize::new(0)), Some(docs), job).await;
    let dir = tempfile::tempdir().unwrap();
    let spec_path = dir.path().join("timing.spec.yaml");
    std::fs::write(
        &spec_path,
        "requirement_uid: REQ-RC-GATE-1\nuse_case: regression\nconstraints:\n  \
         - metric: time.avg_ms\n    operator: lte\n    value: \"200ms\"\n",
    )
    .unwrap();

    let (_report, written) = run_and_write(&url, &spec_path, &dir.path().join("out"), None).await;
    let json: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&written.report_json).unwrap()).unwrap();
    assert_eq!(json["results"][0]["outcome_kind"], "FAIL", "{json}");
    let outcomes = json["results"][0]["outcomes"].as_array().unwrap();
    assert_eq!(outcomes.len(), 2, "{outcomes:?}");
    assert_eq!(outcomes[0]["metric"], "time.avg_ms");
    assert_eq!(outcomes[0]["passed"], true, "the timing constraint itself passes");
    let gate = &outcomes[1];
    assert_eq!(gate["metric"], "return_code");
    assert_eq!(gate["operator"], "==");
    assert_eq!(gate["expected"], 0.0);
    assert_eq!(gate["actual"], 1.0);
    assert_eq!(gate["passed"], false);
    assert_eq!(gate["outcome_kind"], "FAIL");
    let message = gate["message"].as_str().unwrap();
    assert!(message.contains("the binary exited with code 1"), "{message}");
    assert!(message.contains("does not constrain return_code requires 0"), "{message}");

    // The failing gate is an outcome in the traceability matrix too.
    let trace: serde_json::Value =
        serde_json::from_slice(&std::fs::read(written.run_dir.join("traceability.json")).unwrap())
            .unwrap();
    let row = trace["entries"]
        .as_array()
        .unwrap()
        .iter()
        .find(|e| e["uid"] == "REQ-RC-GATE-1")
        .expect("the project-declared requirement has a matrix row");
    assert_eq!(row["outcome"], "FAIL");
    let gate_row = row["constraints"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["metric"] == "return_code")
        .expect("the implicit gate is a constraint row in the matrix");
    assert_eq!(gate_row["outcome"], "FAIL");
    assert_eq!(gate_row["actual"], 1.0);
    assert_eq!(gate_row["expected"], 0.0);
}

/// A spec that constrains `return_code` itself is decided by that constraint
/// alone: exit code 3 passes a `return_code == 3` spec, with no implicit gate
/// row added (SRS-OPS-001).
/// Verifies: SRS-OPS-001
#[tokio::test]
async fn a_return_code_constraint_decides_alone() {
    let mut job = completed_job();
    job.metrics.return_code = Some(3);
    let no_docs = sqt_types::DocsResponse { documents: vec![], attachments: vec![] };
    let url = spawn_mock_runner_job("3.0", Arc::new(AtomicUsize::new(0)), Some(no_docs), job).await;
    let dir = tempfile::tempdir().unwrap();
    let spec_path = dir.path().join("rc3.spec.yaml");
    std::fs::write(
        &spec_path,
        "requirement_uid: REQ-RC-GATE-3\nuse_case: regression\nconstraints:\n  \
         - metric: time.avg_ms\n    operator: lte\n    value: \"200ms\"\n  \
         - metric: return_code\n    operator: eq\n    value: 3\n",
    )
    .unwrap();

    let (_report, written) = run_and_write(&url, &spec_path, &dir.path().join("out"), None).await;
    let json: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&written.report_json).unwrap()).unwrap();
    assert_eq!(json["results"][0]["outcome_kind"], "PASS", "{json}");
    let outcomes = json["results"][0]["outcomes"].as_array().unwrap();
    assert_eq!(
        outcomes.len(),
        2,
        "only the two declared constraints, no implicit gate: {outcomes:?}"
    );
    assert_eq!(outcomes[1]["metric"], "return_code");
    assert_eq!(outcomes[1]["expected"], 3.0);
    assert_eq!(outcomes[1]["actual"], 3.0);
    assert_eq!(outcomes[1]["passed"], true);
    assert_eq!(outcomes[1]["message"], "3 == 3: PASS");
}

/// A completed job that reports no `return_code` fails a spec that does not
/// constrain it: missing data never passes (SRS-REL-002, SRS-OPS-001).
/// Verifies: SRS-REL-002, SRS-OPS-001
#[tokio::test]
async fn a_null_return_code_fails_a_spec_without_a_return_code_constraint() {
    let mut job = completed_job();
    job.metrics.return_code = None;
    let no_docs = sqt_types::DocsResponse { documents: vec![], attachments: vec![] };
    let url = spawn_mock_runner_job("3.0", Arc::new(AtomicUsize::new(0)), Some(no_docs), job).await;
    let dir = tempfile::tempdir().unwrap();
    let spec_path = dir.path().join("timing.spec.yaml");
    std::fs::write(
        &spec_path,
        "requirement_uid: REQ-RC-GATE-NULL\nuse_case: regression\nconstraints:\n  \
         - metric: time.avg_ms\n    operator: lte\n    value: \"200ms\"\n",
    )
    .unwrap();

    let (_report, written) = run_and_write(&url, &spec_path, &dir.path().join("out"), None).await;
    let json: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&written.report_json).unwrap()).unwrap();
    assert_eq!(json["results"][0]["outcome_kind"], "FAIL", "{json}");
    let outcomes = json["results"][0]["outcomes"].as_array().unwrap();
    assert_eq!(outcomes.len(), 2, "{outcomes:?}");
    assert_eq!(outcomes[0]["passed"], true, "the timing constraint itself passes");
    let gate = &outcomes[1];
    assert_eq!(gate["metric"], "return_code");
    assert_eq!(gate["operator"], "==");
    assert_eq!(gate["expected"], 0.0);
    assert!(gate["actual"].is_null(), "nothing was measured: {}", gate["actual"]);
    assert_eq!(gate["passed"], false);
    assert_eq!(gate["outcome_kind"], "FAIL");
    let message = gate["message"].as_str().unwrap();
    assert!(message.contains("the job reported no return_code"), "{message}");
    assert!(message.contains("does not constrain return_code requires 0"), "{message}");
    assert!(message.contains("SRS-REL-002"), "{message}");
}

/// Verifies: SRS-FUNC-021
#[tokio::test]
#[expect(
    clippy::too_many_lines,
    reason = "one end-to-end scenario checking report, evidence manifest, traceability, QDP and terminal output together"
)]
async fn declared_api_profile_is_recorded_in_evidence_report_traceability_and_qdp() {
    let url = spawn_mock_runner().await;
    let dir = tempfile::tempdir().unwrap();

    let profile_text = "# A comment the id does not depend on.\nname: Example ML Inference API\n\
                        version: \"1.0.0\"\nelements:\n  - id: load_model\n    description: Load a \
                        model\n  - id: run_inference\n  - id: get_output\n  - id: free_model\n";
    let profile_path = dir.path().join("api-profile.yaml");
    std::fs::write(&profile_path, profile_text).unwrap();

    let spec_path = dir.path().join("profile.spec.yaml");
    std::fs::write(
        &spec_path,
        "requirement_uid: REQ-PROFILE-001\nuse_case: regression\n\
         exercises: [load_model, get_output]\nconstraints:\n  - metric: return_code\n    \
         operator: eq\n    value: 0\n",
    )
    .unwrap();

    let out = dir.path().join("out");
    let config_path = dir.path().join("sqt-reporter.yaml");
    std::fs::write(
        &config_path,
        format!(
            r#"
project:
  name: "Profile Test"
  version: "1.0.0"
api_profile: ./api-profile.yaml
test_specs:
  files:
    - "{}"
runner:
  url: "{url}"
  retry_max: 0
  retry_backoff_initial_secs: 0
report:
  output_dir: "{}"
"#,
            spec_path.display(),
            out.display()
        ),
    )
    .unwrap();

    let cfg = config::load_config(&config_path).unwrap();
    let loaded = cfg.api_profile_loaded.as_ref().expect("api profile loaded from config");
    let profile_id = loaded.id.clone();
    assert!(profile_id.starts_with("sha256:"));
    assert_eq!(
        profile_id,
        sqt_reporter::api_profile::profile_id(
            &sqt_reporter::api_profile::load_api_profile(&profile_path).unwrap().profile
        )
    );

    let loaded_specs = specs::loader::load_specs_with_profile(
        &cfg.test_specs.files,
        cfg.runner.job_timeout_secs,
        cfg.runner.job_safety_timeout_secs,
        cfg.api_profile_loaded.as_ref().map(|p| &p.profile),
    )
    .unwrap();
    assert_eq!(loaded_specs[0].exercises, ["load_model", "get_output"]);

    let client = api::ApiClient::new(&cfg.runner.url, None, (&cfg.runner).into()).unwrap();
    let run_dir = evidence::RunDir::create(&cfg.report.output_dir).unwrap();
    let mut ev_store = evidence::EvidenceStore::new(run_dir).unwrap();
    let (mut result, provenance) =
        orchestrator::run(&loaded_specs, &client, &cfg, CancellationToken::new(), &mut ev_store)
            .await
            .unwrap();
    orchestrator::persist_runner_responses(&client, &mut ev_store);
    let (report, written) =
        outputs::write_run_outputs(&mut result, provenance, &mut ev_store, None);
    let run = &written.run_dir;

    // report.json provenance carries the profile's name, version, id and size.
    let json: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&written.report_json).unwrap()).unwrap();
    assert_eq!(json["schema_version"], sqt_reporter::report::SCHEMA_VERSION);
    let record = &json["provenance"]["api_profile"];
    assert_eq!(record["name"], "Example ML Inference API");
    assert_eq!(record["version"], "1.0.0");
    assert_eq!(record["id"], profile_id.as_str());
    assert_eq!(record["element_count"], 4);

    // The profile file is copied byte for byte into the evidence and hashed in
    // the manifest like every other artefact.
    let manifest: serde_json::Value =
        serde_json::from_slice(&std::fs::read(run.join("evidence/manifest.json")).unwrap())
            .unwrap();
    let entry = manifest["entries"]
        .as_array()
        .unwrap()
        .iter()
        .find(|entry| entry["kind"] == "api_profile")
        .expect("the profile is listed in the evidence manifest");
    assert_eq!(entry["id"], "evidence/api_profile/api-profile.yaml");
    assert_eq!(entry["sha256"], sha256_hex(profile_text.as_bytes()).as_str());
    assert_eq!(entry["size_bytes"], profile_text.len());
    assert_eq!(entry["details"]["profile_id"], profile_id.as_str());
    assert_eq!(entry["details"]["element_count"], "4");
    assert_eq!(
        std::fs::read(run.join("evidence/api_profile/api-profile.yaml")).unwrap(),
        profile_text.as_bytes()
    );

    // The traceability matrix carries the same provenance record.
    let trace: serde_json::Value =
        serde_json::from_slice(&std::fs::read(run.join("traceability.json")).unwrap()).unwrap();
    assert_eq!(trace["provenance"]["api_profile"]["id"], profile_id.as_str());

    // The QDP bundles the report, the matrix and the copied profile.
    let mut qdp = zip::ZipArchive::new(std::fs::File::open(&written.qdp).unwrap()).unwrap();
    for name in [
        "report.json",
        "traceability.json",
        "evidence/manifest.json",
        "evidence/api_profile/api-profile.yaml",
    ] {
        assert!(qdp.by_name(name).is_ok(), "qdp.zip must contain {name}");
    }

    // The terminal summary names the profile and its identifier.
    let terminal = sqt_reporter::report::render_terminal(&report, run);
    let expected =
        format!("API profile: Example ML Inference API 1.0.0 ({profile_id}, 4 element(s))");
    assert!(terminal.contains(&expected), "{terminal}");
}

// ---------------------------------------------------------------------------
// End-to-end accuracy metrics per workload type (#151)
// ---------------------------------------------------------------------------

/// Encode a grayscale 8-bit PNG mask, base64-encoded, for a segmentation test.
fn png_mask(width: u32, height: u32, pixels: &[u8]) -> String {
    use base64::Engine as _;
    let mut bytes = Vec::new();
    {
        let mut encoder = png::Encoder::new(&mut bytes, width, height);
        encoder.set_color(png::ColorType::Grayscale);
        encoder.set_depth(png::BitDepth::Eight);
        let mut writer = encoder.write_header().unwrap();
        writer.write_image_data(pixels).unwrap();
    }
    base64::engine::general_purpose::STANDARD.encode(bytes)
}

/// Run one specification against a mock Runner returning `job` and return the
/// written `report.json`.
async fn run_single_job_and_read_report(
    spec_yaml: &str,
    job: JobStatusResponse,
) -> serde_json::Value {
    let no_docs = sqt_types::DocsResponse { documents: vec![], attachments: vec![] };
    let url = spawn_mock_runner_job("3.0", Arc::new(AtomicUsize::new(0)), Some(no_docs), job).await;
    let dir = tempfile::tempdir().unwrap();
    let spec_path = dir.path().join("accuracy.spec.yaml");
    std::fs::write(&spec_path, spec_yaml).unwrap();
    let out = dir.path().join("out");
    let (_, written) = run_and_write(&url, &spec_path, &out, None).await;
    serde_json::from_slice(&std::fs::read(&written.report_json).unwrap()).unwrap()
}

/// The outcome of `metric` in the first result of a report.
fn metric_outcome<'a>(report: &'a serde_json::Value, metric: &str) -> &'a serde_json::Value {
    report["results"][0]["outcomes"]
        .as_array()
        .unwrap()
        .iter()
        .find(|outcome| outcome["metric"] == metric)
        .unwrap_or_else(|| panic!("no outcome for {metric}: {report}"))
}

/// A classification build with `{label, confidence}` outputs passes every
/// classification metric end to end, for `classification` and
/// `image_classification`.
/// Verifies: SRS-FUNC-017
#[tokio::test]
async fn accuracy_metrics_pass_end_to_end_for_classification_workloads() {
    for (use_case, workload) in [
        ("classification", WorkloadType::Classification),
        ("image_classification", WorkloadType::ImageClassification),
    ] {
        let mut job = completed_job();
        job.use_case = workload;
        job.output = Some(sqt_types::JobOutput {
            output_type: sqt_types::OutputType::ClassificationLabels,
            result_consistent: true,
            outputs: Some(vec![
                serde_json::json!({"label": "cat", "confidence": 0.95}),
                serde_json::json!({"label": "dog", "confidence": 0.9}),
            ]),
            outputs_checksum: None,
        });
        let spec = format!(
            r"
requirement_uid: REQ-ACC-CLS
use_case: {use_case}
reference_outputs:
  - {{label: cat, confidence: 1.0}}
  - {{label: dog, confidence: 1.0}}
constraints:
  - metric: return_code
    operator: eq
    value: 0
  - metric: ml.accuracy
    operator: gte
    value: 1.0
  - metric: ml.f1_score
    operator: gte
    value: 1.0
  - metric: ml.precision
    operator: gte
    value: 1.0
  - metric: ml.recall
    operator: gte
    value: 1.0
"
        );
        let report = run_single_job_and_read_report(&spec, job).await;
        assert_eq!(report["results"][0]["outcome_kind"], "PASS", "{use_case}: {report}");
        for metric in ["ml.accuracy", "ml.f1_score", "ml.precision", "ml.recall"] {
            assert_eq!(metric_outcome(&report, metric)["passed"], true, "{use_case}: {metric}");
        }
    }
}

/// Object detection: mAP at `IoU` 0.5 and mean `IoU` end to end.
/// Verifies: SRS-FUNC-017
#[tokio::test]
async fn accuracy_metrics_pass_end_to_end_for_object_detection() {
    let mut job = completed_job();
    job.use_case = WorkloadType::ObjectDetection;
    job.output = Some(sqt_types::JobOutput {
        output_type: sqt_types::OutputType::BoundingBoxes,
        result_consistent: true,
        outputs: Some(vec![serde_json::json!([
            {"label": "car", "confidence": 0.9, "x": 0.0, "y": 0.0, "w": 10.0, "h": 10.0}
        ])]),
        outputs_checksum: None,
    });
    let spec = r"
requirement_uid: REQ-ACC-DET
use_case: object_detection
reference_outputs: [[{label: car, x: 0, y: 0, w: 10, h: 10}]]
constraints:
  - metric: return_code
    operator: eq
    value: 0
  - metric: ml.map
    operator: gte
    value: 1.0
  - metric: ml.iou
    operator: gte
    value: 1.0
";
    let report = run_single_job_and_read_report(spec, job).await;
    assert_eq!(report["results"][0]["outcome_kind"], "PASS", "{report}");
    assert_eq!(metric_outcome(&report, "ml.map")["passed"], true);
    assert_eq!(metric_outcome(&report, "ml.iou")["passed"], true);
}

/// Regression: MSE, MAE and R² end to end.
/// Verifies: SRS-FUNC-017
#[tokio::test]
async fn accuracy_metrics_pass_end_to_end_for_regression() {
    let mut job = completed_job();
    job.use_case = WorkloadType::Regression;
    job.output = Some(sqt_types::JobOutput {
        output_type: sqt_types::OutputType::RegressionValues,
        result_consistent: true,
        outputs: Some(vec![serde_json::json!(1.5), serde_json::json!(2.5), serde_json::json!(2.5)]),
        outputs_checksum: None,
    });
    let spec = r"
requirement_uid: REQ-ACC-REG
use_case: regression
reference_outputs: [1.0, 2.0, 3.0]
constraints:
  - metric: return_code
    operator: eq
    value: 0
  - metric: ml.mse
    operator: lte
    value: 0.25
  - metric: ml.mae
    operator: lte
    value: 0.5
  - metric: ml.r2
    operator: gte
    value: 0.625
";
    let report = run_single_job_and_read_report(spec, job).await;
    assert_eq!(report["results"][0]["outcome_kind"], "PASS", "{report}");
    for metric in ["ml.mse", "ml.mae", "ml.r2"] {
        assert_eq!(metric_outcome(&report, metric)["passed"], true, "{metric}");
    }
}

/// Time-series forecasting: MSE, MAE and MAPE from arrays of arrays end to
/// end.
/// Verifies: SRS-FUNC-017
#[tokio::test]
async fn accuracy_metrics_pass_end_to_end_for_time_series_forecasting() {
    let mut job = completed_job();
    job.use_case = WorkloadType::TimeSeriesForecasting;
    job.output = Some(sqt_types::JobOutput {
        output_type: sqt_types::OutputType::TimeseriesPredictions,
        result_consistent: true,
        outputs: Some(vec![serde_json::json!([2.0, 4.0])]),
        outputs_checksum: None,
    });
    let spec = r"
requirement_uid: REQ-ACC-TS
use_case: time_series_forecasting
reference_outputs: [[1.0, 3.0]]
constraints:
  - metric: return_code
    operator: eq
    value: 0
  - metric: ml.mse
    operator: lte
    value: 1.0
  - metric: ml.mae
    operator: lte
    value: 1.0
  - metric: ml.mape
    operator: lte
    value: 0.667
";
    let report = run_single_job_and_read_report(spec, job).await;
    assert_eq!(report["results"][0]["outcome_kind"], "PASS", "{report}");
    for metric in ["ml.mse", "ml.mae", "ml.mape"] {
        assert_eq!(metric_outcome(&report, metric)["passed"], true, "{metric}");
    }
}

/// Pixel segmentation: mean mask `IoU` end to end.
/// Verifies: SRS-FUNC-017
#[tokio::test]
async fn accuracy_metrics_pass_end_to_end_for_pixel_segmentation() {
    let mask = png_mask(2, 2, &[255, 0, 0, 0]);
    let mut job = completed_job();
    job.use_case = WorkloadType::PixelSegmentation;
    job.output = Some(sqt_types::JobOutput {
        output_type: sqt_types::OutputType::SegmentationMasks,
        result_consistent: true,
        outputs: Some(vec![serde_json::json!(mask)]),
        outputs_checksum: None,
    });
    let spec = format!(
        r#"
requirement_uid: REQ-ACC-SEG
use_case: pixel_segmentation
reference_outputs: ["{mask}"]
constraints:
  - metric: return_code
    operator: eq
    value: 0
  - metric: ml.iou
    operator: gte
    value: 1.0
"#
    );
    let report = run_single_job_and_read_report(&spec, job).await;
    assert_eq!(report["results"][0]["outcome_kind"], "PASS", "{report}");
    assert_eq!(metric_outcome(&report, "ml.iou")["passed"], true);
}

/// An output entry that does not match the contract's per-entry shape fails
/// the `ml.*` constraint with a message naming the entry and the expected
/// shape, not a silent pass (SRS-REL-002).
/// Verifies: SRS-FUNC-017, SRS-REL-002
#[tokio::test]
async fn unparseable_output_shape_fails_the_ml_constraint_with_a_clear_message() {
    let mut job = completed_job();
    job.use_case = WorkloadType::Classification;
    job.output = Some(sqt_types::JobOutput {
        output_type: sqt_types::OutputType::ClassificationLabels,
        result_consistent: true,
        // A bare class index is not a classification_labels entry.
        outputs: Some(vec![serde_json::json!(0)]),
        outputs_checksum: None,
    });
    let spec = r"
requirement_uid: REQ-ACC-BAD-SHAPE
use_case: classification
reference_outputs:
  - {label: cat, confidence: 1.0}
constraints:
  - metric: return_code
    operator: eq
    value: 0
  - metric: ml.accuracy
    operator: gte
    value: 0.9
";
    let report = run_single_job_and_read_report(spec, job).await;
    assert_eq!(report["results"][0]["outcome_kind"], "FAIL", "{report}");
    let outcome = metric_outcome(&report, "ml.accuracy");
    assert_eq!(outcome["passed"], false);
    let message = outcome["message"].as_str().unwrap();
    assert!(message.contains("ml.accuracy"), "{message}");
    assert!(message.contains("output[0]"), "{message}");
    assert!(message.contains("label"), "{message}");
    assert!(message.ends_with("FAIL"), "{message}");
}
