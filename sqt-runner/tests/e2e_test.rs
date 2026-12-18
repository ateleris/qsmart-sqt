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
    InputEncoding, Instrumentation, JobErrorCode, JobInput, JobRequest, JobStatus,
    JobStatusResponse, MeasurementMode, WorkloadType,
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

impl RunnerProcess {
    fn pid(&self) -> u32 {
        self.0.id()
    }

    /// Send SIGTERM to the Runner. Uses `kill(2)` directly: the CI image has
    /// no `kill` binary.
    fn terminate(&self) {
        let pid = libc::pid_t::try_from(self.pid()).expect("pid fits in pid_t");
        // SAFETY: kill(2) only signals the given process; the pid is our own
        // child, which is not yet reaped.
        let rc = unsafe { libc::kill(pid, libc::SIGTERM) };
        assert_eq!(rc, 0, "send SIGTERM: {}", std::io::Error::last_os_error());
    }

    /// Wait up to `within` for the Runner process to exit, returning its exit
    /// status if it did.
    fn wait_exit(&mut self, within: Duration) -> Option<std::process::ExitStatus> {
        let deadline = Instant::now() + within;
        loop {
            if let Ok(Some(status)) = self.0.try_wait() {
                return Some(status);
            }
            if Instant::now() >= deadline {
                return None;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
    }
}

impl Drop for RunnerProcess {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// A container the test creates, removed when it drops, however the test ends.
struct Container(String);

impl Drop for Container {
    fn drop(&mut self) {
        let _ = Command::new("docker").args(["rm", "-f", &self.0]).output();
    }
}

fn docker_stdout(args: &[&str]) -> String {
    let out = Command::new("docker").args(args).output().expect("run docker");
    assert!(
        out.status.success(),
        "docker {args:?} failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

/// The IDs of containers whose name belongs to job `job_id`
/// (`sqt-<job id>-<n>`, #148). Empty once the job's container is gone.
fn containers_of_job(job_id: &str) -> Vec<String> {
    let filter = format!("name=^/sqt-{job_id}-");
    let out = Command::new("docker")
        .args(["ps", "-aq", "--filter", &filter])
        .output()
        .expect("run docker ps");
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .map(str::to_string)
        .collect()
}

/// Wait until job `job_id` has a container (the running binary's container or
/// a tool's), up to `within`.
async fn wait_for_job_container(job_id: &str, within: Duration) -> bool {
    let deadline = Instant::now() + within;
    loop {
        if !containers_of_job(job_id).is_empty() {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

/// Wait until job `job_id` is `running`, up to `within`.
async fn wait_until_running(
    client: &ApiClient,
    job_id: &str,
    within: Duration,
) -> JobStatusResponse {
    let deadline = Instant::now() + within;
    loop {
        let status = client.get_job_status(job_id).await.expect("job status");
        if status.status == JobStatus::Running {
            return status;
        }
        assert!(Instant::now() < deadline, "job never started: {status:?}");
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

/// A fresh directory for one test. Tests run in parallel, each with its own
/// Runner and workspace root, so a directory per test keeps their files,
/// workspace sweeps and `sqt.runner` labels apart.
fn workdir() -> (Option<tempfile::TempDir>, PathBuf) {
    static NEXT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
    let n = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    if let Ok(dir) = std::env::var("SQT_E2E_WORKDIR") {
        let path = PathBuf::from(dir).join(format!("e2e-{}-{n}", std::process::id()));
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

/// An inline UTF-8 job input carrying `text` (contract 3.0).
fn utf8_input(text: &str) -> JobInput {
    JobInput { encoding: InputEncoding::Utf8, data: text.to_string() }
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
    start_runner_with_extra_and_binary(dir, run_image, valgrind_image, extra_config, BINARY)
}

/// As [`start_runner_with_extra`], with `binary_content` as the binary under
/// test.
fn start_runner_with_extra_and_binary(
    dir: &Path,
    run_image: &str,
    valgrind_image: Option<&str>,
    extra_config: &str,
    binary_content: &str,
) -> (RunnerProcess, String) {
    start_runner_with_input_mode(
        dir,
        run_image,
        valgrind_image,
        extra_config,
        binary_content,
        "stdin",
    )
}

/// As [`start_runner_with_extra_and_binary`], with `binary.input_mode` set to
/// `input_mode` (`stdin` or `arg`).
fn start_runner_with_input_mode(
    dir: &Path,
    run_image: &str,
    valgrind_image: Option<&str>,
    extra_config: &str,
    binary_content: &str,
    input_mode: &str,
) -> (RunnerProcess, String) {
    let binary = dir.join("bin/fake-ml.sh");
    write(&binary, binary_content);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(&binary, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    write(&dir.join("docs/e2e.sdoc"), BASELINE_SDOC);
    write(&dir.join("docs/attestation.txt"), "signed off\n");
    // An image that exists (so preflight passes) but has no valgrind in it:
    // the tooling job then completes with `tool_errors` and a null metric,
    // exactly what the broken-tool case below needs.
    let valgrind_tool = valgrind_image
        .map(|image| format!("    valgrind:\n      image: {image}\n"))
        .unwrap_or_default();
    let config = dir.join("sqt-runner.yaml");
    write(
        &config,
        &format!(
            "backend: docker\nbinary:\n  path: {binary}\n  input_mode: {input_mode}\n\
             workspace: {workspace}\n\
             docker:\n  tools:\n    run:\n      image: {run_image}\n\
             {valgrind_tool}\
             {extra_config}\
             docs:\n  directory: {docs}\nhardware:\n  type: cpu\n  os: busybox\n\
             runner_hardware:\n  target_id: e2e\n  toolchain_versions: {{e2e-workdir: \"{marker}\"}}\n",
            binary = binary.display(),
            input_mode = input_mode,
            workspace = dir.join("runner-workspace").display(),
            docs = dir.join("docs").display(),
            marker = dir.display(),
        ),
    );

    // `free_port` releases the port before the Runner binds it, so another
    // test's Runner may take it first. Only a Runner that reports this test's
    // work dir in `/api/v1/version` counts as started; if ours exits (it
    // could not bind), start it again on another port.
    let marker = dir.display().to_string();
    for _ in 0..5 {
        let port = free_port();
        let child = Command::new(env!("CARGO_BIN_EXE_sqt-runner"))
            .arg("-c")
            .arg(&config)
            .args(["--port", &port.to_string()])
            .stdout(Stdio::null())
            .stderr(Stdio::inherit())
            .spawn()
            .unwrap();
        let mut runner = RunnerProcess(child);
        let deadline = Instant::now() + Duration::from_mins(1);
        loop {
            if version_mentions(port, &marker) {
                return (runner, format!("http://127.0.0.1:{port}"));
            }
            if runner.0.try_wait().ok().flatten().is_some() {
                break;
            }
            assert!(Instant::now() < deadline, "sqt-runner did not start");
            std::thread::sleep(Duration::from_millis(200));
        }
    }
    panic!("sqt-runner did not start on any of five ports");
}

/// Whether the server on `port` answers `GET /api/v1/version` with a body
/// containing `marker`.
fn version_mentions(port: u16, marker: &str) -> bool {
    use std::io::{Read as _, Write as _};
    let Ok(mut stream) = std::net::TcpStream::connect(("127.0.0.1", port)) else {
        return false;
    };
    let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
    if stream.write_all(b"GET /api/v1/version HTTP/1.0\r\nHost: 127.0.0.1\r\n\r\n").is_err() {
        return false;
    }
    let mut response = String::new();
    let _ = stream.read_to_string(&mut response);
    response.contains(marker)
}

/// Write the reporter's config listing `specs`, run a session against `url`
/// and write all outputs, as `sqt-reporter run` does.
async fn run_session(
    url: &str,
    dir: &Path,
    specs: &[&Path],
) -> anyhow::Result<(Report, outputs::RunOutputs)> {
    run_session_with_config(url, dir, specs, "").await
}

/// As [`run_session`], with `extra_config` added to the reporter config
/// (e.g. a `workloads:` block).
async fn run_session_with_config(
    url: &str,
    dir: &Path,
    specs: &[&Path],
    extra_config: &str,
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
             {extra_config}\
             runner:\n  url: {url}\n  retry_max: 1\n  poll_interval_max_secs: 2\n\
             report:\n  output_dir: {out}\n",
            out = dir.join("reports").display(),
        ),
    );
    let cfg = config::load_config(&config_path).unwrap();
    let loaded = specs::loader::load_specs(
        &cfg.test_specs.files,
        cfg.runner.job_timeout_secs,
        cfg.runner.job_safety_timeout_secs,
    )
    .unwrap();
    let client = ApiClient::new(&cfg.runner.url, None, (&cfg.runner).into()).unwrap();
    let mut store =
        evidence::EvidenceStore::new(evidence::RunDir::create(&cfg.report.output_dir).unwrap())
            .unwrap();
    let (mut result, provenance) =
        orchestrator::run(&loaded, &client, &cfg, CancellationToken::new(), &mut store).await?;
    orchestrator::persist_runner_responses(&client, &mut store);
    Ok(outputs::write_run_outputs(&mut result, provenance, &mut store, None))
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

    let slow_extra = "input:\n  text: \"slow\\n\"\ntimeout_secs: 3\n";
    let pass = spec(&dir, "pass.sqt.yaml", "REQ-E2E-PASS", "", 0);
    let fail = spec(&dir, "fail.sqt.yaml", "REQ-E2E-FAIL", "", 1);
    let slow = spec(&dir, "slow.sqt.yaml", "REQ-E2E-SLOW", slow_extra, 0);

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
    assert!(report.summary.is_gate_failure(false), "a failing spec must fail the gate");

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
    assert!(!report.summary.is_gate_failure(false), "an all-pass run must pass the gate");

    // The broken-tool path (#160): against a second Runner that answers
    // `instrumentation: valgrind` but has no valgrind in its image, the
    // Valgrind tooling job still completes with `memory.leaks_bytes` null and
    // a `tool_errors` entry naming valgrind and the reason. A spec that
    // requested that instrumentation cannot get its evidence, so it fails
    // (not an infrastructure error); the tool errors are in report.json.
    let broken_dir = dir.join("broken-tool-runner");
    std::fs::create_dir_all(&broken_dir).unwrap();
    let (_broken_runner, broken_url) = start_runner(&broken_dir, Some(RUN_IMAGE));
    let broken_spec =
        spec(&dir, "broken-tool.sqt.yaml", "REQ-E2E-SLOW", "instrumentation:\n  - valgrind\n", 0);
    let (report, written) =
        run_session(&broken_url, &dir, &[&pass, &fail, &broken_spec]).await.unwrap();
    let broken_result = report
        .results
        .iter()
        .find(|r| r.requirement_uid == "REQ-E2E-SLOW")
        .expect("the broken-tool spec is in the report");
    assert_eq!(
        broken_result.outcome_kind,
        OutcomeKind::Fail,
        "a broken tooling job completes with a tool error and the unavailable instrumentation fails: {:?}",
        report.results.iter().map(|r| (&r.requirement_uid, &r.outcome_kind)).collect::<Vec<_>>()
    );
    assert_eq!(report.summary.infra_errors, 0, "a broken tool is not an infrastructure error");
    let messages: String =
        broken_result.outcomes.iter().map(|o| o.message.as_str()).collect::<Vec<_>>().join("\n");
    assert!(
        messages.contains("valgrind") && messages.contains("failed to read XML output"),
        "the outcome names the tool and reason: {messages}"
    );
    assert_eq!(broken_result.tool_errors.len(), 1, "{:?}", broken_result.tool_errors);
    assert_eq!(broken_result.tool_errors[0].tool, "valgrind");
    assert!(
        broken_result.tool_errors[0].reason.contains("failed to read XML output"),
        "{}",
        broken_result.tool_errors[0].reason
    );
    let report_json: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&written.report_json).unwrap()).unwrap();
    let spec_json = report_json["results"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["requirement_uid"] == "REQ-E2E-SLOW")
        .unwrap();
    assert_eq!(spec_json["tool_errors"][0]["tool"], "valgrind", "{spec_json}");
    assert_eq!(*outcome_of(&report, "REQ-E2E-PASS"), OutcomeKind::Pass);
    assert!(report.summary.is_gate_failure(false), "the failed specs fail the gate");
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
    let request = |input: &str| JobRequest {
        use_case: WorkloadType::Regression,
        input: Some(utf8_input(input)),
        repetitions: 1,
        instrumentation: Instrumentation::None,
        mode: MeasurementMode::Latency,
        warmup_repetitions: None,
        timeout_secs: Some(60),
        tags: None,
    };

    let id = client.submit_job(&request("flood\n")).await.expect("job accepted");
    let status = client.wait_for_job(&id, Duration::from_mins(2)).await.expect("job ends");
    assert_eq!(status.status, JobStatus::Failed, "{status:?}");
    let error = status.error.as_ref().expect("a failed job says why");
    assert_eq!(error.code, JobErrorCode::ExecutionError, "{error:?}");
    assert!(error.message.contains("65536"), "message names the cap: {}", error.message);
    assert!(error.message.contains("stdout"), "{}", error.message);

    // The Runner still accepts and completes the next job.
    let id = client.submit_job(&request("normal\n")).await.expect("the Runner accepts another job");
    let status = client.wait_for_job(&id, Duration::from_mins(2)).await.expect("job ends");
    assert_eq!(status.status, JobStatus::Complete, "{status:?}");
}

/// A job whose inline input decodes to more than the Runner's configured
/// `job_input.max_bytes` is refused at submission with 400
/// `VALIDATION_ERROR`, the message names the size and the limit, and
/// `GET /api/v1/version` declares the limit as `max_input_bytes` (#58).
///
/// Verifies: SRS-RES-003, SRS-IF-002
#[tokio::test]
#[ignore = "needs Docker; run with --ignored"]
async fn an_oversized_input_is_refused_and_the_limit_is_declared() {
    let (_tmp, dir) = workdir();
    let (_runner, url) =
        start_runner_with_extra(&dir, RUN_IMAGE, None, "job_input:\n  max_bytes: 8\n");
    let client = ApiClient::new(&url, None, ClientOptions::default()).unwrap();

    let version = client.get_version().await.expect("version answers");
    assert_eq!(version.max_input_bytes, 8, "the configured limit is declared");

    let request = |input: &str| JobRequest {
        use_case: WorkloadType::Regression,
        input: Some(utf8_input(input)),
        repetitions: 1,
        instrumentation: Instrumentation::None,
        mode: MeasurementMode::Latency,
        warmup_repetitions: None,
        timeout_secs: Some(60),
        tags: None,
    };

    let err = client.submit_job(&request("123456789")).await.expect_err("9 bytes over 8");
    let message = format!("{err:#}");
    assert!(message.contains("VALIDATION_ERROR"), "{message}");
    assert!(message.contains("9 bytes"), "{message}");
    assert!(message.contains("limit of 8 bytes"), "{message}");

    // At the limit the job is accepted and completes: only the size was wrong.
    let id = client.submit_job(&request("12345678")).await.expect("8 bytes is accepted");
    let status = client.wait_for_job(&id, Duration::from_mins(2)).await.expect("job ends");
    assert_eq!(status.status, JobStatus::Complete, "{status:?}");
}

/// Cancelling a running job kills and removes its container and its workspace,
/// and the job ends `cancelled` (#148, SRS-OPS-008).
/// Verifies: SRS-OPS-008
#[tokio::test]
#[ignore = "needs Docker; run with --ignored"]
async fn cancelling_a_running_job_removes_its_container_and_workspace() {
    let (_tmp, dir) = workdir();
    let (_runner, url) = start_runner(&dir, None);
    let client = ApiClient::new(&url, None, ClientOptions::default()).unwrap();
    let request = JobRequest {
        use_case: WorkloadType::Regression,
        input: Some(utf8_input("slow\n")),
        repetitions: 1,
        instrumentation: Instrumentation::None,
        mode: MeasurementMode::Latency,
        warmup_repetitions: None,
        timeout_secs: Some(60),
        tags: None,
    };
    let id = client.submit_job(&request).await.expect("job accepted");
    wait_until_running(&client, &id, Duration::from_mins(1)).await;
    assert!(wait_for_job_container(&id, Duration::from_secs(30)).await, "container never started");

    let cancelled = client.cancel_and_settle(&id, Duration::from_mins(1)).await.expect("cancelled");
    assert_eq!(cancelled.status, JobStatus::Cancelled, "{cancelled:?}");
    assert_eq!(cancelled.error.as_ref().unwrap().code, JobErrorCode::Cancelled);

    // The container and workspace are removed once the job ended.
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        let container_left = !containers_of_job(&id).is_empty();
        let workspace_left = dir.join("runner-workspace").join(&id).exists();
        if !container_left && !workspace_left {
            break;
        }
        assert!(Instant::now() < deadline, "leftover container or workspace for {id}");
        tokio::time::sleep(Duration::from_millis(100)).await;
    }

    // The Runner still serves the next job after the cancel.
    let next = JobRequest { input: Some(utf8_input("normal\n")), ..request };
    let id = client.submit_job(&next).await.expect("next job accepted");
    let status = client.wait_for_job(&id, Duration::from_mins(2)).await.expect("next job ends");
    assert_eq!(status.status, JobStatus::Complete, "{status:?}");
}

/// On SIGTERM the Runner stops accepting jobs, cancels the running job and the
/// queued jobs, removes the running job's container and workspace, and exits
/// within the grace period (#148, SRS-OPS-008).
/// Verifies: SRS-OPS-008
#[tokio::test]
#[ignore = "needs Docker; run with --ignored"]
async fn graceful_shutdown_cancels_running_and_queued_jobs() {
    let (_tmp, dir) = workdir();
    let (mut runner, url) = start_runner(&dir, None);
    let client = ApiClient::new(&url, None, ClientOptions::default()).unwrap();
    let request = JobRequest {
        use_case: WorkloadType::Regression,
        input: Some(utf8_input("slow\n")),
        repetitions: 1,
        instrumentation: Instrumentation::None,
        mode: MeasurementMode::Latency,
        warmup_repetitions: None,
        timeout_secs: Some(60),
        tags: None,
    };
    let running = client.submit_job(&request).await.expect("job accepted");
    wait_until_running(&client, &running, Duration::from_mins(1)).await;
    assert!(
        wait_for_job_container(&running, Duration::from_secs(30)).await,
        "container never started"
    );
    let queued = client.submit_job(&request).await.expect("queued job accepted");

    runner.terminate();
    let status = runner.wait_exit(Duration::from_secs(35)).expect("the Runner exits after SIGTERM");
    assert!(status.success(), "a graceful shutdown exits 0: {status:?}");

    // The running job's container and workspace are gone; the queued job never
    // started a container. The workspace root holds no leftover directory.
    assert!(containers_of_job(&running).is_empty(), "the running job's container remains");
    assert!(containers_of_job(&queued).is_empty(), "the queued job never ran");
    assert!(!dir.join("runner-workspace").join(&running).exists());
    assert!(!dir.join("runner-workspace").join(&queued).exists());
    let left: Vec<_> = std::fs::read_dir(dir.join("runner-workspace"))
        .expect("workspace root exists")
        .filter_map(Result::ok)
        .collect();
    assert!(left.is_empty(), "leftover workspace entries: {left:?}");
}

/// At startup the Runner removes the leftover `sqt-*` containers carrying its
/// own `sqt.runner` label and stale workspace directories, and leaves another
/// Runner's containers alone (#148).
/// Verifies: SRS-OPS-008
#[tokio::test]
#[ignore = "needs Docker; run with --ignored"]
async fn startup_sweep_removes_only_this_runners_leftovers() {
    let (_tmp, dir) = workdir();
    let pulled = Command::new("docker").args(["pull", "-q", RUN_IMAGE]).status().unwrap();
    assert!(pulled.success(), "cannot pull {RUN_IMAGE}");
    let workspace = dir.join("runner-workspace");
    let runner_label = workspace.display().to_string();
    let stale_name = format!("sqt-stale-{}", std::process::id());
    let foreign_name = format!("sqt-foreign-{}", std::process::id());
    let label = format!("sqt.runner={runner_label}");
    let foreign_label = format!("sqt.runner=/some/other/runner-{}", std::process::id());

    // A leftover container of this Runner (its label is this Runner's
    // workspace) and one of a different Runner on the same host.
    docker_stdout(&[
        "run",
        "-d",
        "--name",
        &stale_name,
        "--label",
        &label,
        RUN_IMAGE,
        "sleep",
        "300",
    ]);
    let _stale_guard = Container(stale_name.clone());
    docker_stdout(&[
        "run",
        "-d",
        "--name",
        &foreign_name,
        "--label",
        &foreign_label,
        RUN_IMAGE,
        "sleep",
        "300",
    ]);
    let _foreign_guard = Container(foreign_name.clone());
    // And a stale workspace directory from the crashed run.
    write(&workspace.join("stale-job/evidence.txt"), "x");

    let (_runner, _url) = start_runner_with(&dir, RUN_IMAGE, None);

    // The startup sweep ran before the Runner served; stale leftovers are gone,
    // the other Runner's container is untouched.
    assert!(docker_stdout(&["ps", "-aq", "--filter", &format!("name=^/{stale_name}$")]).is_empty());
    assert!(
        !docker_stdout(&["ps", "-aq", "--filter", &format!("name=^/{foreign_name}$")]).is_empty()
    );
    assert!(!workspace.join("stale-job").exists(), "the stale workspace directory is gone");
}

/// A Valgrind job gets the job `input` exactly as a normal run does (#149):
/// the binary fails unless its stdin carries the expected input, and the
/// Valgrind leak measurement is only produced when the binary exits cleanly
/// under Valgrind. Needs a Valgrind image locally; skipped when none exists.
///
/// Verifies: SRS-FUNC-005, SRS-INST-001, SRS-REL-002
#[tokio::test]
#[ignore = "needs Docker; run with --ignored"]
async fn valgrind_job_gets_the_job_input() {
    let image = ["sqt-e2e-valgrind:latest", "sqt-valgrind:latest"].into_iter().find(|name| {
        Command::new("docker")
            .args(["image", "inspect", name])
            .output()
            .is_ok_and(|out| out.status.success())
    });
    let Some(image) = image else {
        eprintln!("skipping: no local Valgrind image (sqt-e2e-valgrind / sqt-valgrind)");
        return;
    };

    let binary = "#!/bin/sh\nread -r mode || true\n\
                  if [ \"$mode\" != ok ]; then echo 'missing input' >&2; exit 4; fi\n\
                  echo '[0.1, 0.9]'\n";
    let (_tmp, dir) = workdir();
    let (_runner, url) =
        start_runner_with_extra_and_binary(&dir, RUN_IMAGE, Some(image), "", binary);
    let client = ApiClient::new(&url, None, ClientOptions::default()).unwrap();

    let request = JobRequest {
        use_case: WorkloadType::Regression,
        input: Some(utf8_input("ok\n")),
        repetitions: 1,
        instrumentation: Instrumentation::Valgrind,
        mode: MeasurementMode::Latency,
        warmup_repetitions: None,
        timeout_secs: Some(60),
        tags: None,
    };
    let id = client.submit_job(&request).await.expect("job accepted");
    let status = client.wait_for_job(&id, Duration::from_mins(3)).await.expect("job ends");
    assert_eq!(status.status, JobStatus::Complete, "{status:?}");
    assert_eq!(status.metrics.return_code, Some(0));
    assert!(
        status.metrics.memory_leaks_bytes.is_some(),
        "valgrind measured the binary with its input: {:?}",
        status.metrics
    );
}

/// Inline job input reaches the binary decoded, whatever its encoding: a
/// `utf8` input and a `base64` input are both handed to the binary, via stdin
/// (`input_mode: stdin`) and via the workspace file path
/// (`input_mode: arg`). The binary exits non-zero unless its input is the
/// decoded text, so a wrong encoding or a missing file fails the job (#58).
///
/// Verifies: SRS-IF-002, SRS-RES-003, SRS-INST-001
#[tokio::test]
#[ignore = "needs Docker; run with --ignored"]
async fn inline_utf8_and_base64_inputs_reach_the_binary_via_stdin_and_the_path_mode() {
    use base64::Engine as _;
    let check = "case \"$got\" in\n  utf8-ok|base64-ok) echo ok; exit 0 ;;\n  *) echo \"unexpected input: $got\" >&2; exit 5 ;;\nesac\n";
    let stdin_binary = format!("#!/bin/sh\ngot=$(cat)\n{check}");
    let arg_binary = format!("#!/bin/sh\ngot=$(cat \"$1\")\n{check}");
    let base64_ok = base64::engine::general_purpose::STANDARD.encode("base64-ok");

    for (mode, binary) in [("stdin", stdin_binary), ("arg", arg_binary)] {
        let (_tmp, dir) = workdir();
        let (_runner, url) = start_runner_with_input_mode(&dir, RUN_IMAGE, None, "", &binary, mode);
        let client = ApiClient::new(&url, None, ClientOptions::default()).unwrap();
        for job_input in [
            utf8_input("utf8-ok"),
            JobInput { encoding: InputEncoding::Base64, data: base64_ok.clone() },
        ] {
            let request = JobRequest {
                use_case: WorkloadType::Regression,
                input: Some(job_input.clone()),
                repetitions: 1,
                instrumentation: Instrumentation::None,
                mode: MeasurementMode::Latency,
                warmup_repetitions: None,
                timeout_secs: Some(60),
                tags: None,
            };
            let id = client.submit_job(&request).await.expect("job accepted");
            let status = client.wait_for_job(&id, Duration::from_mins(2)).await.expect("job ends");
            assert_eq!(
                status.status,
                JobStatus::Complete,
                "input_mode {mode}, {job_input:?}: {status:?}"
            );
            assert_eq!(
                status.metrics.return_code,
                Some(0),
                "the binary read the decoded input (input_mode {mode}, {job_input:?}): {:?}",
                status.error
            );
        }
    }
}

/// Start a Runner whose binary under test is `binary` (the `sqt-test-binary`
/// fixture), run with `args` and `env` in `run_image`.
fn start_runner_for_binary(
    dir: &Path,
    binary: &Path,
    run_image: &str,
    args: &[&str],
    env: &[(String, String)],
) -> (RunnerProcess, String) {
    write(
        &dir.join("docs/e2e.sdoc"),
        "[DOCUMENT]\nTITLE: E2E workload requirements\n\n\
         [REQUIREMENT]\nUID: REQ-E2E-WORKLOAD\nTITLE: Runs the workloads\n\
         VERIFICATION_METHOD: Test\n",
    );
    let env_yaml: String = if env.is_empty() {
        String::new()
    } else {
        use std::fmt::Write as _;
        let mut out = "  env:\n".to_string();
        for (key, value) in env {
            let _ = writeln!(out, "    {key}: \"{value}\"");
        }
        out
    };
    let args_yaml = serde_json::to_string(args).unwrap();
    let config = dir.join("sqt-runner.yaml");
    write(
        &config,
        &format!(
            "backend: docker\nbinary:\n  path: {}\n  args: {args_yaml}\n  input_mode: stdin\n\
             {env_yaml}\
             workspace: {}\n\
             docker:\n  tools:\n    run:\n      image: {run_image}\n\
             docs:\n  directory: {}\nhardware:\n  type: cpu\n  os: busybox\n\
             runner_hardware:\n  target_id: e2e\n  toolchain_versions: {{e2e-workdir: \"{}\"}}\n",
            binary.display(),
            dir.join("runner-workspace").display(),
            dir.join("docs").display(),
            dir.display(),
        ),
    );
    let marker = dir.display().to_string();
    for _ in 0..5 {
        let port = free_port();
        let child = Command::new(env!("CARGO_BIN_EXE_sqt-runner"))
            .arg("-c")
            .arg(&config)
            .args(["--port", &port.to_string()])
            .stdout(Stdio::null())
            .stderr(Stdio::inherit())
            .spawn()
            .unwrap();
        let mut runner = RunnerProcess(child);
        let deadline = Instant::now() + Duration::from_mins(1);
        loop {
            if version_mentions(port, &marker) {
                return (runner, format!("http://127.0.0.1:{port}"));
            }
            if runner.0.try_wait().ok().flatten().is_some() {
                break;
            }
            assert!(Instant::now() < deadline, "sqt-runner did not start");
            std::thread::sleep(Duration::from_millis(200));
        }
    }
    panic!("sqt-runner did not start on any of five ports");
}

/// The built-in representative workload set (SRS-FUNC-022) runs end to end
/// through the Docker Runner with the `sqt-test-binary` fixture: one job per
/// workload type, and every workload reports loaded, executed and valid, plus
/// passing constraint outcomes.
///
/// Verifies: SRS-FUNC-022
#[tokio::test]
#[ignore = "needs Docker; run with --ignored"]
async fn builtin_workloads_run_through_the_runner() {
    let (_tmp, dir) = workdir();
    let status = Command::new("docker").args(["pull", "-q", RUN_IMAGE]).status().unwrap();
    assert!(status.success(), "cannot pull {RUN_IMAGE}");

    // The container sees the host paths as they are, so the fixture binary
    // and the C runtime it needs are copied into the test's work directory.
    let bin_dir = dir.join("bin");
    std::fs::create_dir_all(&bin_dir).unwrap();
    let binary = bin_dir.join("sqt-test-binary");
    std::fs::copy(env!("CARGO_BIN_EXE_sqt-test-binary"), &binary).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(&binary, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    // The Rust fixture dynamically links libgcc_s; the minimal run image has
    // glibc but not libgcc_s, so copy it next to the binary and point
    // LD_LIBRARY_PATH at that directory.
    let mut env = Vec::new();
    for compiler in ["gcc", "cc"] {
        if let Ok(out) = Command::new(compiler).args(["-print-file-name=libgcc_s.so.1"]).output()
            && out.status.success()
        {
            let path = PathBuf::from(String::from_utf8_lossy(&out.stdout).trim());
            if path.is_file() && std::fs::copy(&path, bin_dir.join("libgcc_s.so.1")).is_ok() {
                env.push(("LD_LIBRARY_PATH".to_string(), bin_dir.display().to_string()));
                break;
            }
        }
    }

    let (_runner, url) = start_runner_for_binary(&dir, &binary, RUN_IMAGE, &["--read-input"], &env);
    let spec = spec(&dir, "pass.sqt.yaml", "REQ-E2E-WORKLOAD", "", 0);
    let (report, written) =
        run_session_with_config(&url, &dir, &[&spec], "workloads:\n  builtin: all\n")
            .await
            .unwrap();

    assert_eq!(report.workloads.len(), 6, "one built-in workload per workload type");
    let mut ids: Vec<&str> = report.workloads.iter().map(|w| w.workload_id.as_str()).collect();
    ids.sort_unstable();
    assert_eq!(
        ids,
        [
            "sqt.builtin.classification",
            "sqt.builtin.image_classification",
            "sqt.builtin.object_detection",
            "sqt.builtin.pixel_segmentation",
            "sqt.builtin.regression",
            "sqt.builtin.time_series_forecasting",
        ]
    );
    for workload in &report.workloads {
        assert!(
            workload.loaded && workload.executed && workload.valid,
            "{}: loaded={} executed={} valid={} message={:?}",
            workload.workload_id,
            workload.loaded,
            workload.executed,
            workload.valid,
            workload.message
        );
        let failed: Vec<String> = workload
            .outcomes
            .iter()
            .filter(|o| !o.passed)
            .map(|o| format!("{}: {}", o.metric, o.message))
            .collect();
        assert!(workload.passed, "{}: {failed:?}", workload.workload_id);
        assert!(failed.is_empty(), "{}: {failed:?}", workload.workload_id);
    }
    assert_eq!(report.summary.workloads_total, 6);
    assert_eq!(report.summary.workloads_passed, 6);
    assert_eq!(report.summary.workloads_failed, 0);
    assert!(!report.summary.is_gate_failure(false), "the run must pass the gate");
    assert_eq!(report.results.len(), 1, "workloads are not specification results");

    // Workloads never appear as requirement rows in the traceability matrix.
    let trace: serde_json::Value =
        serde_json::from_slice(&std::fs::read(written.run_dir.join("traceability.json")).unwrap())
            .unwrap();
    for entry in trace["entries"].as_array().unwrap() {
        let uid = entry["uid"].as_str().unwrap_or_default();
        assert!(!uid.starts_with("sqt.builtin."), "workload row in matrix: {uid}");
    }
}
