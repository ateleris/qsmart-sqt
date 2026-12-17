// SPDX-FileCopyrightText: 2026 Ateleris GmbH
// SPDX-License-Identifier: ESA-PL-permissive-2.4

//! End-to-end: the Orchestrator against the real reference Runner, which runs
//! the binary under test in Docker (SRS-QUAL-003, SRS-VAL-001, SRS-INST-001).
//!
//! Needs Docker, so it is ignored by default:
//!
//! ```text
//! cargo test -p sqt-runner --test e2e_test -- --ignored
//! ```
//!
//! The Runner bind-mounts the binary and its workspace at the same path inside
//! the tool container, so every file the test creates must be visible to the
//! Docker daemon under the same path. Locally that holds for a temp dir; in CI
//! (Docker-in-Docker) set `SQT_E2E_WORKDIR` to a directory under the shared
//! job checkout.

use std::{
    net::TcpListener,
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    time::{Duration, Instant},
};

use sqt_reporter::{
    api::{ApiClient, client::ClientOptions},
    config, evidence, orchestrator, outputs,
    report::{OutcomeKind, Report},
    specs,
};
use sqt_types::{
    Instrumentation, JobErrorCode, JobRequest, JobStatus, JobStatusResponse, MeasurementMode,
    WorkloadType,
};
use tokio_util::sync::CancellationToken;

/// The tool image: only `/bin/sh` is needed, so a pinned busybox will do.
const RUN_IMAGE: &str =
    "busybox:1.37@sha256:bdf57e528e45e4433820e045b29b4597825a1c9e38353532d90a01445013f82e";

/// The binary under test. A shell script, so it runs in any image regardless
/// of the host's C library. With input `slow` it outlives its job timeout.
const BINARY: &str = "#!/bin/sh\nread -r mode || true\n\
if [ \"$mode\" = slow ]; then sleep 30; fi\n\
if [ \"$mode\" = flood ]; then i=0; while [ \"$i\" -lt 300 ]; do printf '%1024s' ''; i=$((i+1)); done; fi\n\
echo '[0.1, 0.9]'\n";

const BASELINE_SDOC: &str = "[DOCUMENT]\nTITLE: E2E requirements\n\n\
[REQUIREMENT]\nUID: REQ-E2E-PASS\nTITLE: Exits cleanly\nVERIFICATION_METHOD: Test\n\n\
[REQUIREMENT]\nUID: REQ-E2E-FAIL\nTITLE: Exits with 1\nVERIFICATION_METHOD: Test\n\n\
[REQUIREMENT]\nUID: REQ-E2E-SLOW\nTITLE: Finishes in time\nVERIFICATION_METHOD: Test\n\n\
[REQUIREMENT]\nUID: REQ-E2E-PROCESS\nTITLE: Developed per ECSS\nVERIFICATION_METHOD: Inspection\n\n\
[REQUIREMENT]\nUID: REQ-E2E-DELETED\nTITLE: Withdrawn\nSTATUS: Deleted\nVERIFICATION_METHOD: Test\n";

/// Kills the Runner when the test ends, however it ends.
struct RunnerProcess(Child);

impl Drop for RunnerProcess {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn workdir() -> (Option<tempfile::TempDir>, PathBuf) {
    if let Ok(dir) = std::env::var("SQT_E2E_WORKDIR") {
        let path = PathBuf::from(dir).join(format!("e2e-{}", std::process::id()));
        std::fs::create_dir_all(&path).unwrap();
        (None, path)
    } else {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().to_path_buf();
        (Some(tmp), path)
    }
}

fn write(path: &Path, content: &str) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, content).unwrap();
}

fn free_port() -> u16 {
    TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port()
}

/// Write the Runner's configuration, docs and binary into `dir`, start it and
/// wait until it answers. With `valgrind_image` set, the Runner accepts
/// `instrumentation: valgrind` and runs it in that image.
fn start_runner(dir: &Path, valgrind_image: Option<&str>) -> (RunnerProcess, String) {
    let status = Command::new("docker").args(["pull", "-q", RUN_IMAGE]).status().unwrap();
    assert!(status.success(), "cannot pull {RUN_IMAGE}");
    start_runner_with(dir, RUN_IMAGE, valgrind_image)
}

/// As [`start_runner`], with `run_image` as the image the binary runs in; the
/// image must already be present locally.
fn start_runner_with(
    dir: &Path,
    run_image: &str,
    valgrind_image: Option<&str>,
) -> (RunnerProcess, String) {
    start_runner_with_extra(dir, run_image, valgrind_image, "")
}

/// As [`start_runner_with`], with `extra_config` appended to the top-level
/// `sqt-runner.yaml` (e.g. `output_limits:`).
fn start_runner_with_extra(
    dir: &Path,
    run_image: &str,
    valgrind_image: Option<&str>,
    extra_config: &str,
) -> (RunnerProcess, String) {
    let binary = dir.join("bin/fake-ml.sh");
    write(&binary, BINARY);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(&binary, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    write(&dir.join("docs/e2e.sdoc"), BASELINE_SDOC);
    write(&dir.join("docs/attestation.txt"), "signed off\n");
    // The job inputs the specs name: a client-supplied input path must lie
    // under an allowed input directory (#145).
    write(&dir.join("inputs/slow.txt"), "slow\n");
    // An image that exists (so preflight passes) but has no valgrind in it:
    // the tooling job then fails to measure, exactly what the infra-error case
    // below needs.
    let valgrind_tool = valgrind_image
        .map(|image| format!("    valgrind:\n      image: {image}\n"))
        .unwrap_or_default();
    let config = dir.join("sqt-runner.yaml");
    write(
        &config,
        &format!(
            "backend: docker\nbinary:\n  path: {binary}\n  input_mode: stdin\n\
             workspace: {workspace}\n\
             job_input:\n  allowed_dirs:\n    - {inputs}\n\
             docker:\n  tools:\n    run:\n      image: {run_image}\n\
             {valgrind_tool}\
             {extra_config}\
             docs:\n  directory: {docs}\nhardware:\n  type: cpu\n  os: busybox\n\
             runner_hardware:\n  target_id: e2e\n  toolchain_versions: {{}}\n",
            binary = binary.display(),
            workspace = dir.join("runner-workspace").display(),
            inputs = dir.join("inputs").display(),
            docs = dir.join("docs").display(),
        ),
    );

    let port = free_port();
    let child = Command::new(env!("CARGO_BIN_EXE_sqt-runner"))
        .arg("-c")
        .arg(&config)
        .args(["--port", &port.to_string()])
        .stdout(Stdio::null())
        .stderr(Stdio::inherit())
        .spawn()
        .unwrap();
    let runner = RunnerProcess(child);
    let url = format!("http://127.0.0.1:{port}");

    let deadline = Instant::now() + Duration::from_mins(1);
    while std::net::TcpStream::connect(("127.0.0.1", port)).is_err() {
        assert!(Instant::now() < deadline, "sqt-runner did not start");
        std::thread::sleep(Duration::from_millis(200));
    }
    (runner, url)
}

/// Write the reporter's config listing `specs`, run a session against `url`
/// and write all outputs, as `sqt-reporter run` does.
async fn run_session(
    url: &str,
    dir: &Path,
    specs: &[&Path],
) -> anyhow::Result<(Report, outputs::RunOutputs)> {
    let files = specs.iter().fold(String::new(), |mut out, s| {
        use std::fmt::Write as _;
        let _ = writeln!(out, "    - {}", s.display());
        out
    });
    let config_path = dir.join("sqt-reporter.yaml");
    write(
        &config_path,
        &format!(
            "project:\n  name: e2e\n  version: \"1.0.0\"\ntest_specs:\n  files:\n{files}\
             runner:\n  url: {url}\n  retry_max: 1\n  poll_interval_max_secs: 2\n\
             report:\n  output_dir: {out}\n",
            out = dir.join("reports").display(),
        ),
    );
    let cfg = config::load_config(&config_path).unwrap();
    let loaded =
        specs::loader::load_specs(&cfg.test_specs.files, cfg.runner.job_timeout_secs).unwrap();
    let client = ApiClient::new(&cfg.runner.url, None, (&cfg.runner).into()).unwrap();
    let mut store =
        evidence::EvidenceStore::new(evidence::RunDir::create(&cfg.report.output_dir).unwrap())
            .unwrap();
    let (mut result, provenance) =
        orchestrator::run(&loaded, &client, &cfg, CancellationToken::new(), &mut store).await?;
    orchestrator::persist_runner_responses(&client, &mut store);
    outputs::write_run_outputs(&mut result, provenance, &mut store, None)
}

fn spec(dir: &Path, name: &str, uid: &str, extra: &str, return_code: i32) -> PathBuf {
    let path = dir.join("specs").join(name);
    write(
        &path,
        &format!(
            "requirement_uid: {uid}\nuse_case: regression\n{extra}constraints:\n  \
             - metric: return_code\n    operator: eq\n    value: {return_code}\n  \
             - metric: time.avg_ms\n    operator: lte\n    value: \"60s\"\n"
        ),
    );
    path
}

fn outcome_of<'a>(report: &'a Report, uid: &str) -> &'a OutcomeKind {
    &report.results.iter().find(|r| r.requirement_uid == uid).unwrap().outcome_kind
}

/// Verifies: SRS-QUAL-003, SRS-VAL-001, SRS-INST-001, SRS-FUNC-007, SRS-FUNC-018, SRS-OPS-001, SRS-OPS-006
#[tokio::test]
#[ignore = "needs Docker; run with --ignored"]
async fn orchestrator_against_the_reference_runner() {
    let (_tmp, dir) = workdir();
    let (_runner, url) = start_runner(&dir, None);

    let slow_input = dir.join("inputs/slow.txt");
    let slow_extra = format!("input: {}\ntimeout_secs: 3\n", slow_input.display());
    let pass = spec(&dir, "pass.sqt.yaml", "REQ-E2E-PASS", "", 0);
    let fail = spec(&dir, "fail.sqt.yaml", "REQ-E2E-FAIL", "", 1);
    let slow = spec(&dir, "slow.sqt.yaml", "REQ-E2E-SLOW", &slow_extra, 0);

    // Pass, fail and a job that outlasts its timeout in one session. The
    // timeout is a qualification outcome, FAIL, not an infrastructure error
    // (#68), and it does not stop the other specs (SRS-OPS-006).
    let (report, written) = run_session(&url, &dir, &[&pass, &fail, &slow]).await.unwrap();
    assert_eq!(*outcome_of(&report, "REQ-E2E-PASS"), OutcomeKind::Pass);
    assert_eq!(*outcome_of(&report, "REQ-E2E-FAIL"), OutcomeKind::Fail);
    assert_eq!(*outcome_of(&report, "REQ-E2E-SLOW"), OutcomeKind::Fail);
    let slow_result = report.results.iter().find(|r| r.requirement_uid == "REQ-E2E-SLOW").unwrap();
    assert!(
        slow_result.outcomes.iter().all(|o| o.message.contains("timed out on the Runner")),
        "{:?}",
        slow_result.outcomes.iter().map(|o| &o.message).collect::<Vec<_>>()
    );
    assert!(report.summary.is_gate_failure(), "a failing spec must fail the gate");

    // The Runner's declared requirements were discovered and preserved.
    // REQ-E2E-DELETED is deleted, so it is neither testable nor compliant by
    // declaration: it needs no spec and the session above still passed.
    let discovery = report.discovery.as_ref().unwrap();
    assert_eq!(discovery.status, "obtained");
    assert_eq!((discovery.testable, discovery.compliant_by_declaration), (3, 1));
    let sdoc = written.run_dir.join(discovery.documents[0].evidence_id.as_ref().unwrap());
    assert_eq!(std::fs::read_to_string(sdoc).unwrap(), BASELINE_SDOC);
    assert_eq!(discovery.attachments[0].filename, "attestation.txt");

    // The real Runner's responses are the run's evidence.
    let report_json: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&written.report_json).unwrap()).unwrap();
    assert_eq!(report_json["provenance"]["runner_target_id"], "e2e");
    let pass_ids = report.results.iter().find(|r| r.requirement_uid == "REQ-E2E-PASS").unwrap();
    let raw = written.run_dir.join(&pass_ids.evidence_ids[0]);
    let raw: serde_json::Value = serde_json::from_slice(&std::fs::read(raw).unwrap()).unwrap();
    assert_eq!(raw["status"], "complete");
    assert_eq!(raw["metrics"]["return_code"], 0);

    // A session that leaves Runner-declared testable requirements without a
    // spec is a failed qualification before any job runs.
    let Err(err) = run_session(&url, &dir, &[&pass]).await else {
        panic!("a session leaving declared requirements uncovered must fail");
    };
    assert!(format!("{err:#}").contains("UNCOVERED"), "{err:#}");

    // All-pass session covering every declared requirement: the gate opens.
    let fail_ok = spec(&dir, "fail-ok.sqt.yaml", "REQ-E2E-FAIL", "", 0);
    let slow_ok = spec(&dir, "slow-ok.sqt.yaml", "REQ-E2E-SLOW", "", 0);
    let (report, _) = run_session(&url, &dir, &[&pass, &fail_ok, &slow_ok]).await.unwrap();
    assert!(report.results.iter().all(|r| r.outcome_kind == OutcomeKind::Pass));
    assert!(!report.summary.is_gate_failure(), "an all-pass run must pass the gate");

    // The infrastructure-error path (SRS-VAL-001). Against a second Runner
    // that answers `instrumentation: valgrind` but has no valgrind in its
    // image, the Valgrind tooling job fails: the spec is an INFRA_ERROR, not a
    // constraint failure, and the run still completes the other specs
    // (SRS-OPS-006).
    let infra_dir = dir.join("infra-runner");
    std::fs::create_dir_all(&infra_dir).unwrap();
    let (_infra_runner, infra_url) = start_runner(&infra_dir, Some(RUN_IMAGE));
    let infra = spec(&dir, "infra.sqt.yaml", "REQ-E2E-SLOW", "instrumentation:\n  - valgrind\n", 0);
    let (report, _) = run_session(&infra_url, &dir, &[&pass, &fail, &infra]).await.unwrap();
    assert_eq!(
        *outcome_of(&report, "REQ-E2E-SLOW"),
        OutcomeKind::InfraError,
        "a tooling job that cannot measure is an infrastructure error: {:?}",
        report.results.iter().map(|r| (&r.requirement_uid, &r.outcome_kind)).collect::<Vec<_>>()
    );
    assert_eq!(report.summary.infra_errors, 1, "one infrastructure-failed spec");
    let infra_result = report.results.iter().find(|r| r.requirement_uid == "REQ-E2E-SLOW");
    let message = &infra_result.unwrap().outcomes[0].message;
    assert!(
        message.contains("Valgrind job") && message.contains("TOOL_ERROR"),
        "the infrastructure error is the Valgrind tool, not the primary job: {message}"
    );
    assert_eq!(*outcome_of(&report, "REQ-E2E-PASS"), OutcomeKind::Pass);
    assert!(report.summary.is_gate_failure(), "an infrastructure error fails the gate");
}

/// Submit one plain job to `client` and wait for it to end.
async fn run_one_job(client: &ApiClient) -> JobStatusResponse {
    let request = JobRequest {
        use_case: WorkloadType::Regression,
        input: None,
        repetitions: 1,
        instrumentation: Instrumentation::None,
        mode: MeasurementMode::Latency,
        warmup_repetitions: None,
        timeout_secs: Some(60),
        tags: None,
    };
    let id = client.submit_job(&request).await.expect("job accepted");
    client.wait_for_job(&id, Duration::from_mins(2)).await.expect("job ends")
}

/// A job whose binary never ran is `failed` with `EXECUTION_ERROR`, reports no
/// figure at all, and says on its message what stopped the binary.
fn assert_never_ran(status: &JobStatusResponse, evidence: &str) {
    assert_eq!(status.status, JobStatus::Failed, "{status:?}");
    let error = status.error.as_ref().expect("a failed job says why");
    assert_eq!(error.code, JobErrorCode::ExecutionError, "{error:?}");
    assert!(error.message.contains("never ran"), "{}", error.message);
    assert!(error.message.contains(evidence), "message {:?} names {evidence}", error.message);
    assert_eq!(status.metrics.return_code, None, "no exit code is the binary's");
    assert_eq!(status.metrics.time_avg_ms, None, "nothing was measured");
    assert_eq!(status.metrics.memory_peak_rss_kb, None, "nothing was measured");
    assert!(status.output.is_none(), "a job that never ran has no output");
}

/// Runner side of #144: a binary that never ran fails the job with
/// `EXECUTION_ERROR` instead of completing with metrics — a non-executable
/// binary, a missing binary, and an image that is gone when the job runs. No
/// one of them may report a `return_code`, a time or a memory figure, since
/// those would let a timing- or memory-only spec PASS.
///
/// Verifies: SRS-FUNC-005, SRS-REL-002, SRS-OPS-001
#[tokio::test]
#[ignore = "needs Docker; run with --ignored"]
async fn a_binary_that_never_ran_fails_the_job() {
    use std::os::unix::fs::PermissionsExt as _;

    let (_tmp, dir) = workdir();
    let binary_dir = dir.join("never-ran");
    let (_runner, url) = start_runner(&binary_dir, None);
    let client = ApiClient::new(&url, None, ClientOptions::default()).unwrap();
    let binary = binary_dir.join("bin/fake-ml.sh");

    // Not executable: the shell of the run container cannot start it. The run
    // image has no GNU time, so the shell itself reports the failure.
    std::fs::set_permissions(&binary, std::fs::Permissions::from_mode(0o644)).unwrap();
    let status = run_one_job(&client).await;
    assert_never_ran(&status, "Permission denied");

    // Gone: the shell reports the command as not found.
    std::fs::remove_file(&binary).unwrap();
    let status = run_one_job(&client).await;
    assert_never_ran(&status, "not found");

    // An image the Runner accepted at preflight that is gone when the job
    // runs: `docker run` fails before any container exists. A tag of its own
    // names the image, so removing it leaves the other tests' image in place.
    let gone_dir = dir.join("gone-image");
    std::fs::create_dir_all(&gone_dir).unwrap();
    let gone_image = "sqt-e2e-gone:latest";
    let tag = Command::new("docker").args(["tag", RUN_IMAGE, gone_image]).status().unwrap();
    assert!(tag.success(), "cannot tag {RUN_IMAGE} as {gone_image}");
    let (_gone_runner, gone_url) = start_runner_with(&gone_dir, gone_image, None);
    let gone_client = ApiClient::new(&gone_url, None, ClientOptions::default()).unwrap();
    let removed = Command::new("docker").args(["rmi", gone_image]).status().unwrap();
    assert!(removed.success(), "cannot remove the tag {gone_image}");
    let status = run_one_job(&gone_client).await;
    assert_never_ran(&status, "docker run failed");
}

/// A binary that writes more stdout than the capture limit fails the job with
/// `EXECUTION_ERROR` and a message naming the limit, and the Runner keeps
/// serving the next job (#146).
///
/// Verifies: SRS-RES-003, SRS-INST-001
#[tokio::test]
#[ignore = "needs Docker; run with --ignored"]
async fn oversized_output_fails_the_job_and_the_runner_stays_responsive() {
    let (_tmp, dir) = workdir();
    let (_runner, url) = start_runner_with_extra(
        &dir,
        RUN_IMAGE,
        None,
        "output_limits:\n  max_stdout_bytes: 65536\n  max_stderr_bytes: 65536\n",
    );
    let client = ApiClient::new(&url, None, ClientOptions::default()).unwrap();
    let request = |input: String| JobRequest {
        use_case: WorkloadType::Regression,
        input: Some(serde_json::Value::from(input)),
        repetitions: 1,
        instrumentation: Instrumentation::None,
        mode: MeasurementMode::Latency,
        warmup_repetitions: None,
        timeout_secs: Some(60),
        tags: None,
    };

    let flood = dir.join("inputs/flood.txt");
    write(&flood, "flood\n");
    let id = client.submit_job(&request(flood.display().to_string())).await.expect("job accepted");
    let status = client.wait_for_job(&id, Duration::from_mins(2)).await.expect("job ends");
    assert_eq!(status.status, JobStatus::Failed, "{status:?}");
    let error = status.error.as_ref().expect("a failed job says why");
    assert_eq!(error.code, JobErrorCode::ExecutionError, "{error:?}");
    assert!(error.message.contains("65536"), "message names the cap: {}", error.message);
    assert!(error.message.contains("stdout"), "{}", error.message);

    // The Runner still accepts and completes the next job.
    let normal = dir.join("inputs/normal.txt");
    write(&normal, "normal\n");
    let id = client
        .submit_job(&request(normal.display().to_string()))
        .await
        .expect("the Runner accepts another job");
    let status = client.wait_for_job(&id, Duration::from_mins(2)).await.expect("job ends");
    assert_eq!(status.status, JobStatus::Complete, "{status:?}");
}

/// A job naming an input file outside the Runner's allowed input directories
/// is refused at submission, so no host directory the operator did not allow
/// is ever mounted (#145).
///
/// Verifies: SRS-RES-001, SRS-IF-002
#[tokio::test]
#[ignore = "needs Docker; run with --ignored"]
async fn an_input_outside_the_allowed_directories_is_refused() {
    let (_tmp, dir) = workdir();
    let (_runner, url) = start_runner(&dir, None);
    let client = ApiClient::new(&url, None, ClientOptions::default()).unwrap();

    // A file of the Runner's own configuration, outside `job_input.allowed_dirs`.
    let secret = dir.join("sqt-runner.yaml");
    let request = |input: String| JobRequest {
        use_case: WorkloadType::Regression,
        input: Some(serde_json::Value::from(input)),
        repetitions: 1,
        instrumentation: Instrumentation::None,
        mode: MeasurementMode::Latency,
        warmup_repetitions: None,
        timeout_secs: Some(60),
        tags: None,
    };

    let err = client
        .submit_job(&request(secret.display().to_string()))
        .await
        .expect_err("an input outside the allowed directories must be refused");
    let message = format!("{err:#}");
    assert!(message.contains("VALIDATION_ERROR"), "{message}");
    assert!(message.contains("not an allowed input path"), "{message}");
    // The message names the path the client sent, not a directory of the Runner.
    assert!(!message.contains(&dir.join("inputs").display().to_string()), "{message}");

    assert!(client.submit_job(&request("/".to_string())).await.is_err(), "`/` is no input");
}
