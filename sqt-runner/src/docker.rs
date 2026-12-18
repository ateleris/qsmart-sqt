// SPDX-FileCopyrightText: 2026 Ateleris GmbH
// SPDX-License-Identifier: ESA-PL-permissive-2.4

//! Running a container with `docker run --rm`: a timeout, cancellation,
//! captured output, shell quoting of arguments, and the isolation and resource
//! limits every tool container runs under (#145).

use std::{
    cell::RefCell,
    collections::VecDeque,
    fmt::Write as _,
    io::Read,
    path::{Path, PathBuf},
    process::{Command, ExitStatus, Output, Stdio},
    sync::{
        Arc, OnceLock,
        atomic::{AtomicBool, Ordering},
    },
    thread,
    time::{Duration, Instant},
};

use anyhow::{Context, Result, bail};
use uuid::Uuid;

/// The Docker label that identifies the Runner a container belongs to (#148):
/// the Runner writes its workspace path as the value, and the startup sweep
/// removes only containers of this Runner, never another Runner's on the same
/// host.
pub const RUNNER_LABEL_KEY: &str = "sqt.runner";

/// How long a `docker info`, `docker image inspect` or `docker ps` may take
/// (#148).
const DOCKER_QUERY_TIMEOUT: Duration = Duration::from_secs(10);

/// How long `docker kill` or `docker rm -f` may take (#148).
const DOCKER_STOP_TIMEOUT: Duration = Duration::from_secs(5);

/// How many times `docker rm -f` is retried after a cancel or timeout, in case
/// the daemon was still creating the container when its CLI was killed (#148).
const REMOVE_ATTEMPTS: u32 = 3;

/// Pause between the retries of `docker rm -f` (#148).
const REMOVE_RETRY_DELAY: Duration = Duration::from_millis(200);

/// How often the wait for a container checks the job's cancellation flag.
/// The container's own exit wakes the wait at once (a channel, not a poll), so
/// this interval adds no latency to the measured wall clock (#149).
const CANCEL_POLL: Duration = Duration::from_millis(50);

/// The job a blocking thread is executing: its cancellation flag and the
/// deterministic prefix of the names of its containers (#63, #148).
struct JobScope {
    /// Set to cancel the job; its steps and its containers watch it.
    cancel: Arc<AtomicBool>,
    /// The part of a container name that identifies the job.
    container_prefix: String,
    /// The sequence number of the next container of this job.
    next_container: u32,
}

thread_local! {
    /// The job running on this thread, if any.
    static SCOPE: RefCell<Option<JobScope>> = const { RefCell::new(None) };
}

/// The job was cancelled (#63): [`run_container`] killed its container, or
/// refused to start one, because the job's cancellation flag was set.
#[derive(Debug)]
pub struct Cancelled;

impl std::fmt::Display for Cancelled {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("cancelled by the client")
    }
}

impl std::error::Error for Cancelled {}

/// A container outlived the time bound of its run and was killed (#149). The
/// error is typed so callers classify it by what happened: a job run that
/// outlasts `timeout_secs` ends `timed_out`, a compile that outlasts
/// `compile_timeout_secs` fails as `EXECUTION_ERROR`, and a measurement tool
/// that outlasts its own bound reports its metric as `null` (contract,
/// `timeout_secs`).
#[derive(Debug)]
pub struct ContainerTimedOut {
    /// The container that was killed.
    pub container: String,
    /// The bound it outlasted.
    pub timeout: Duration,
}

impl std::fmt::Display for ContainerTimedOut {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "docker container '{}' timed out after {:.1}s",
            self.container,
            self.timeout.as_secs_f64()
        )
    }
}

impl std::error::Error for ContainerTimedOut {}

/// Run `f` with `flag` as the cancellation flag of every [`run_container`]
/// call it makes on this thread, and `job_id` naming the containers this job
/// starts, so the names are deterministic per job (#148) and a container
/// created while a cancel arrives can be removed by name. Setting the flag
/// kills the container running and refuses to start another, so a job stops
/// within a poll interval wherever it is, without every step taking the flag
/// as an argument. A job runs all its steps on one blocking thread. The scope
/// ends when `f` returns, also on a panic.
pub fn with_job<T>(flag: Arc<AtomicBool>, job_id: &str, f: impl FnOnce() -> T) -> T {
    /// Clears the scope on the way out, also on a panic.
    struct Reset;
    impl Drop for Reset {
        fn drop(&mut self) {
            SCOPE.with(|s| s.borrow_mut().take());
        }
    }
    SCOPE.with(|s| {
        *s.borrow_mut() = Some(JobScope {
            cancel: flag,
            container_prefix: container_name_part(job_id),
            next_container: 1,
        });
    });
    let _reset = Reset;
    f()
}

/// Whether the job running on this thread has been cancelled.
pub(crate) fn cancelled() -> bool {
    SCOPE.with(|s| s.borrow().as_ref().is_some_and(|scope| scope.cancel.load(Ordering::SeqCst)))
}

/// Whether `error` stopped a job because its cancellation flag was set (#148):
/// [`Cancelled`] is in its error chain, or the job on this thread has been
/// cancelled. Callers that fail softly (an optional tool, the static analyses)
/// must not swallow such an error.
pub(crate) fn is_cancelled_error(error: &anyhow::Error) -> bool {
    cancelled() || error.chain().any(is_cancelled_cause)
}

/// Whether `cause` is a [`Cancelled`] error.
fn is_cancelled_cause(cause: &(dyn std::error::Error + 'static)) -> bool {
    cause.is::<Cancelled>()
}

/// The next container name: `sqt-<job id>-<n>` for the job on this thread,
/// else a one-off `sqt-<uuid>` (e.g. a preflight check).
fn next_container_name() -> String {
    SCOPE.with(|s| {
        let mut s = s.borrow_mut();
        if let Some(scope) = s.as_mut() {
            let n = scope.next_container;
            scope.next_container = scope.next_container.saturating_add(1);
            format!("sqt-{}-{n}", scope.container_prefix)
        } else {
            format!("sqt-{}", Uuid::new_v4().simple())
        }
    })
}

/// The part of a container name that identifies a job: its id with every
/// character Docker does not allow in a name replaced by `_`.
fn container_name_part(job_id: &str) -> String {
    let sanitized: String = job_id
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() || c == '-' || c == '_' { c } else { '_' })
        .take(64)
        .collect();
    if sanitized.is_empty() { "job".to_string() } else { sanitized }
}

/// The isolation and resource limits of every tool container (#145).
///
/// A binary under test is untrusted code: it must not reach the network, gain
/// capabilities, fork-bomb the host or exhaust its memory. The `docker run`
/// invocation built by [`DockerRun::docker_args`] therefore always drops all
/// capabilities, forbids privilege escalation, runs as a non-root user and
/// bounds memory and processes. Configured from `docker.container:` in
/// `sqt-runner.yaml`; [`ContainerSettings::default`] applies when nothing is
/// configured.
#[derive(Debug, Clone, PartialEq)]
pub struct ContainerSettings {
    /// `--network` value. `none` by default: no network interface at all.
    pub network: String,
    /// `--user` value (`uid:gid`); `None` → the Runner's own uid and gid.
    pub user: Option<String>,
    /// `--memory` limit in MiB.
    pub memory_mb: u64,
    /// `--pids-limit`.
    pub pids_limit: u64,
    /// `--cpus` quota; `None` → no quota (the host's CPUs are the bound).
    pub cpus: Option<f64>,
    /// The value of the `sqt.runner` label every container carries: the
    /// Runner's workspace path, which identifies this Runner instance so the
    /// startup sweep removes only its own leftover containers (#148).
    pub runner_label: String,
}

impl Default for ContainerSettings {
    fn default() -> Self {
        Self {
            network: "none".into(),
            user: None,
            memory_mb: 8192,
            pids_limit: 1024,
            cpus: None,
            runner_label: "default".into(),
        }
    }
}

/// The settings every container runs under: what `configure_container` was
/// given at startup, else [`ContainerSettings::default`].
static CONTAINER: OnceLock<ContainerSettings> = OnceLock::new();

/// Apply the container limits of the configuration to every container the
/// Runner starts from now on. Called once at startup; later calls are ignored.
pub fn configure_container(settings: ContainerSettings) {
    let user = settings.user.clone().unwrap_or_else(current_user);
    if user == "0:0" {
        tracing::warn!(
            user = %user,
            "the tool containers run as root: the Runner itself does, and \
             docker.container.user is not set (#145)"
        );
    }
    tracing::info!(
        network = %settings.network,
        user = %user,
        memory_mb = settings.memory_mb,
        pids_limit = settings.pids_limit,
        cpus = ?settings.cpus,
        runner_label = %settings.runner_label,
        "container isolation and resource limits"
    );
    let _ = CONTAINER.set(settings);
}

/// The settings [`run_container`] applies.
fn container_settings() -> ContainerSettings {
    CONTAINER.get().cloned().unwrap_or_default()
}

impl From<&crate::config::ContainerConfig> for ContainerSettings {
    fn from(config: &crate::config::ContainerConfig) -> Self {
        Self {
            network: config.network.clone(),
            user: config.user.clone(),
            memory_mb: config.memory_mb,
            pids_limit: config.pids_limit,
            cpus: config.cpus,
            runner_label: "default".into(),
        }
    }
}

/// How much of a container's output the Runner keeps in memory (#146).
///
/// A binary under test is untrusted and may write gigabytes to its pipes: the
/// Runner drains them so the child never blocks, but keeps at most these
/// amounts. Stdout over its cap fails the job with `EXECUTION_ERROR` (an
/// inference payload larger than the cap cannot be delivered); stderr is
/// diagnostic text and is truncated to its first and last half with a marker,
/// so GNU time's report at its end is still parsed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OutputLimits {
    /// Most bytes of stdout kept. Default: 64 MiB.
    pub max_stdout_bytes: usize,
    /// Most bytes of stderr kept (first and last half). Default: 16 MiB.
    pub max_stderr_bytes: usize,
}

impl Default for OutputLimits {
    fn default() -> Self {
        Self { max_stdout_bytes: 64 * 1024 * 1024, max_stderr_bytes: 16 * 1024 * 1024 }
    }
}

impl From<&crate::config::OutputLimitsConfig> for OutputLimits {
    fn from(config: &crate::config::OutputLimitsConfig) -> Self {
        Self {
            max_stdout_bytes: usize::try_from(config.max_stdout_bytes).unwrap_or(usize::MAX),
            max_stderr_bytes: usize::try_from(config.max_stderr_bytes).unwrap_or(usize::MAX),
        }
    }
}

/// The output limits every container run applies: what `configure_output_limits`
/// was given at startup, else [`OutputLimits::default`].
static OUTPUT_LIMITS: OnceLock<OutputLimits> = OnceLock::new();

/// Apply the output limits of the configuration to every container the Runner
/// starts from now on. Called once at startup; later calls are ignored.
pub fn configure_output_limits(limits: OutputLimits) {
    tracing::info!(
        max_stdout_bytes = limits.max_stdout_bytes,
        max_stderr_bytes = limits.max_stderr_bytes,
        "container output capture limits"
    );
    let _ = OUTPUT_LIMITS.set(limits);
}

/// The output limits [`run_container`] applies.
fn output_limits() -> OutputLimits {
    OUTPUT_LIMITS.get().copied().unwrap_or_default()
}

/// A container wrote more to its standard output than the capture limit
/// (#146). The job ends `failed` with `EXECUTION_ERROR`; the message names
/// the limit.
#[derive(Debug)]
pub struct OutputLimitExceeded {
    /// The container whose stdout overflowed.
    pub container: String,
    /// The configured stdout cap in bytes.
    pub limit: usize,
}

impl std::fmt::Display for OutputLimitExceeded {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "docker container '{}' wrote more than the {} byte stdout capture limit \
             (output_limits.max_stdout_bytes); the job fails rather than keeping an oversized output",
            self.container, self.limit
        )
    }
}

impl std::error::Error for OutputLimitExceeded {}

/// A bind mount of a host path into a tool container.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Mount {
    /// Path on the Runner host.
    pub host: PathBuf,
    /// Path inside the container.
    pub container: String,
    /// Mounted read-only (`:ro`). Only the per-job workspace is writable
    /// (#145): the binary's directory, the input's directory and the build
    /// sources are all the host's own files.
    pub read_only: bool,
}

impl Mount {
    /// The host path mounted at the same path inside the container,
    /// **read-only** — the right mount for every host directory except the
    /// job workspace.
    pub fn read_only(path: &Path) -> Self {
        Self { host: path.to_path_buf(), container: path.display().to_string(), read_only: true }
    }

    /// The host path mounted at the same path inside the container,
    /// **writable** — only for the per-job workspace.
    pub fn writable(path: &Path) -> Self {
        Self { read_only: false, ..Self::read_only(path) }
    }

    /// The mounts with duplicates merged: a container path is mounted once, in
    /// the position of its first appearance, and is writable when any of its
    /// mounts was writable. Docker refuses a container path mounted twice with
    /// different read-only modes, and a path is easily mounted twice in build
    /// mode, where the binary lives in the job workspace.
    fn merged(volumes: &[Self]) -> Vec<Self> {
        let mut merged: Vec<Self> = Vec::with_capacity(volumes.len());
        for mount in volumes {
            match merged.iter_mut().find(|m| m.container == mount.container) {
                Some(existing) => existing.read_only &= mount.read_only,
                None => merged.push(mount.clone()),
            }
        }
        merged
    }
}

/// Specification for a Docker container run.
pub struct DockerRun {
    /// Image to run.
    pub image: String,
    /// Command and arguments inside the container.
    pub command: Vec<String>,
    /// Bind mounts.
    pub volumes: Vec<Mount>,
    /// Working directory inside the container.
    pub working_dir: Option<String>,
    /// When this elapses the container is killed and the run fails with an
    /// error.
    pub timeout: Duration,
    /// Environment variables passed to the container via `-e`.
    pub env: Vec<(String, String)>,
    /// When set, the file-descriptor limit (`--ulimit nofile=N:N`) of the
    /// container. Valgrind aborts with a `Private file creation failed` error
    /// when Docker's default limit is absurdly high (#149).
    pub ulimit_nofile: Option<u64>,
}

impl DockerRun {
    /// The arguments of the `docker run` invocation for this spec — everything
    /// after `docker run`, the image and command included — with the isolation
    /// and resource limits of `settings` applied.
    ///
    /// Every container gets `--network <settings.network>` (default `none`),
    /// `--cap-drop ALL`, `--security-opt no-new-privileges`, `--user` (the
    /// Runner's uid:gid by default), `--memory` and `--pids-limit`, and
    /// `--cpus` when one is configured (#145).
    pub fn docker_args(&self, name: &str, settings: &ContainerSettings) -> Vec<String> {
        let mut args: Vec<String> = vec!["run".into(), "--rm".into(), "--name".into(), name.into()];
        args.push("--label".into());
        args.push(format!("{RUNNER_LABEL_KEY}={}", settings.runner_label));
        args.push("--network".into());
        args.push(settings.network.clone());
        args.push("--cap-drop".into());
        args.push("ALL".into());
        args.push("--security-opt".into());
        args.push("no-new-privileges".into());
        args.push("--user".into());
        args.push(settings.user.clone().unwrap_or_else(current_user));
        args.push("--memory".into());
        args.push(format!("{}m", settings.memory_mb));
        args.push("--pids-limit".into());
        args.push(settings.pids_limit.to_string());
        if let Some(cpus) = settings.cpus {
            args.push("--cpus".into());
            args.push(cpus.to_string());
        }
        if let Some(nofile) = self.ulimit_nofile {
            args.push("--ulimit".into());
            args.push(format!("nofile={nofile}:{nofile}"));
        }
        for mount in Mount::merged(&self.volumes) {
            let mode = if mount.read_only { ":ro" } else { "" };
            args.push("-v".into());
            args.push(format!("{}:{}{mode}", mount.host.display(), mount.container));
        }
        for (key, val) in &self.env {
            args.push("-e".into());
            args.push(format!("{key}={val}"));
        }
        if let Some(ref wd) = self.working_dir {
            args.push("-w".into());
            args.push(wd.clone());
        }
        args.push(self.image.clone());
        args.extend(self.command.iter().cloned());
        args
    }
}

/// The `uid:gid` of the Runner process, the user every container runs as
/// unless `docker.container.user` says otherwise. Asked once and remembered.
pub fn current_user() -> String {
    static USER: OnceLock<String> = OnceLock::new();
    USER.get_or_init(|| {
        // SAFETY: `getuid`/`getgid` take no arguments, touch no memory and
        // cannot fail.
        let (uid, gid) = unsafe { (libc::getuid(), libc::getgid()) };
        format!("{uid}:{gid}")
    })
    .clone()
}

/// Output captured from a Docker container run.
pub struct DockerOutput {
    /// Exit code of the container; -1 if the process ended without one.
    pub exit_code: i32,
    /// Captured standard output.
    pub stdout: Vec<u8>,
    /// Captured standard error.
    pub stderr: Vec<u8>,
    /// Wall-clock time of the `docker run` call.
    pub wall_time: Duration,
}

/// Execute `docker run --rm` with the given spec and capture output.
///
/// The `docker run` process is waited on by a thread and its exit wakes the
/// wait at once over a channel, so the wall clock of a run is exact — not a
/// poll tick's resolution (#149). The timeout is still enforced: at the
/// deadline the container is killed (`docker kill`, then `SIGKILL` to the CLI
/// process) and [`ContainerTimedOut`] returned, unless the CLI had already
/// exited before the kill — an exit status known before the kill is the run's
/// own result, not a timeout. The same happens when the job is cancelled (see
/// [`with_job`]); the error is then [`Cancelled`].
///
/// The deadline starts when the `docker run` call starts, so container
/// creation and start-up before the binary runs are charged to `timeout`;
/// Docker's attached `docker run` gives no signal when the container's process
/// begins (`METRICS.md`).
pub fn run_container(spec: &DockerRun) -> Result<DockerOutput> {
    if cancelled() {
        return Err(Cancelled.into());
    }
    // Deterministic per job, so a container created while a cancel arrives
    // can be removed by name (#148).
    let container_name = next_container_name();
    let settings = container_settings();
    let args = spec.docker_args(&container_name, &settings);

    let mut cmd = Command::new("docker");
    cmd.args(&args);
    cmd.stdout(Stdio::piped()).stderr(Stdio::piped());

    tracing::info!(
        image = %spec.image,
        container = %container_name,
        cmd = ?spec.command,
        // Only the names: a value may be a credential (SRS-OPS-005, #145).
        env_keys = ?env_key_names(&spec.env),
        volumes = ?spec
            .volumes
            .iter()
            .map(|m| format!(
                "{}:{}{}",
                m.host.display(),
                m.container,
                if m.read_only { ":ro" } else { "" }
            ))
            .collect::<Vec<_>>(),
        "starting docker container"
    );

    let start = Instant::now();
    let deadline = start.checked_add(spec.timeout);
    let limits = output_limits();
    let mut child = cmd
        .spawn()
        .context("failed to execute docker command — is Docker installed and running?")?;
    let pid = child.id();

    // Drain stdout/stderr on separate threads. Pipe buffers are finite:
    // if we don't read, the child blocks on write and its exit never comes.
    // Past the capture limits the pipes are still drained, but the excess is
    // discarded (#146).
    let out_thread =
        drain(child.stdout.take().expect("stdout was piped"), limits.max_stdout_bytes, false);
    let err_thread =
        drain(child.stderr.take().expect("stderr was piped"), limits.max_stderr_bytes, true);

    let outcome = wait_for_container_process(child, deadline, cancelled, || {
        stop_container(&container_name, pid);
    });
    let out = out_thread.join().unwrap_or_default();
    let err = err_thread.join().unwrap_or_default();
    match outcome {
        WaitOutcome::Exited { code, finished_at } => {
            let wall_time = finished_at.saturating_duration_since(start);
            finish_run(spec, &container_name, code, wall_time, out, err, limits)
        }
        WaitOutcome::Failed(e) => Err(e.into()),
        WaitOutcome::Cancelled => Err(Cancelled.into()),
        WaitOutcome::TimedOut => {
            tracing::warn!(
                container = %container_name,
                timeout_secs = spec.timeout.as_secs_f64(),
                "container exceeded timeout, killing"
            );
            Err(ContainerTimedOut { container: container_name, timeout: spec.timeout }.into())
        }
    }
}

/// How the wait for a `docker run` CLI process ended.
enum WaitOutcome {
    /// The CLI exited on its own: its exit code and the instant `wait()` returned.
    Exited {
        /// Exit code, or -1 when it ended without one.
        code: i32,
        /// When the process was reaped; the wall clock ends here.
        finished_at: Instant,
    },
    /// The deadline passed first; `kill` stopped the container and the CLI.
    TimedOut,
    /// The job was cancelled first; `kill` stopped the container and the CLI.
    Cancelled,
    /// Waiting on the child failed.
    Failed(std::io::Error),
}

/// Wait for the spawned `docker run` process to exit.
///
/// The wait is exact: the child is reaped on its own thread and its exit wakes
/// the channel at once, so the recorded wall clock has no poll quantisation
/// (#149). `CANCEL_POLL` only bounds how long a cancellation waits to be
/// noticed. When the deadline passes or the job is cancelled, `kill` stops the
/// container and the CLI and the waiter is joined. An exit status that was
/// already available before the kill is the run's own result, not a timeout.
fn wait_for_container_process(
    mut child: std::process::Child,
    deadline: Option<Instant>,
    is_cancelled: impl Fn() -> bool,
    kill: impl FnOnce(),
) -> WaitOutcome {
    let (tx, rx) = std::sync::mpsc::sync_channel::<(std::io::Result<ExitStatus>, Instant)>(1);
    let waiter = thread::spawn(move || {
        let status = child.wait();
        let finished_at = Instant::now();
        let _ = tx.send((status, finished_at));
    });
    loop {
        let slice = deadline
            .map_or(CANCEL_POLL, |d| d.saturating_duration_since(Instant::now()).min(CANCEL_POLL));
        match rx.recv_timeout(slice) {
            Ok((Ok(status), finished_at)) => {
                let _ = waiter.join();
                return WaitOutcome::Exited { code: status.code().unwrap_or(-1), finished_at };
            }
            Ok((Err(e), _)) => {
                kill();
                let _ = waiter.join();
                return WaitOutcome::Failed(e);
            }
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                if is_cancelled() {
                    tracing::info!("job cancelled, killing its container");
                    kill();
                    let _ = waiter.join();
                    return WaitOutcome::Cancelled;
                }
                if deadline.is_some_and(|d| Instant::now() >= d) {
                    // An exit that happened before the kill is the run's own
                    // result, not a timeout (#149).
                    if let Ok((Ok(status), finished_at)) = rx.try_recv() {
                        let _ = waiter.join();
                        return WaitOutcome::Exited {
                            code: status.code().unwrap_or(-1),
                            finished_at,
                        };
                    }
                    tracing::warn!("container exceeded timeout, killing");
                    kill();
                    let _ = waiter.join();
                    return WaitOutcome::TimedOut;
                }
            }
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                kill();
                let _ = waiter.join();
                return WaitOutcome::Failed(std::io::Error::other(
                    "the waiting thread ended without an exit status",
                ));
            }
        }
    }
}

/// Check the captured streams against `limits` and log their size and digest
/// (never their content at INFO, #146), then build the [`DockerOutput`].
fn finish_run(
    spec: &DockerRun,
    container_name: &str,
    exit_code: i32,
    wall_time: Duration,
    out: Captured,
    err: Captured,
    limits: OutputLimits,
) -> Result<DockerOutput> {
    if out.truncated_bytes > 0 {
        tracing::warn!(
            image = %spec.image,
            container = %container_name,
            exit_code,
            stdout_bytes = out.bytes.len(),
            discarded_bytes = out.truncated_bytes,
            limit = limits.max_stdout_bytes,
            "docker container exceeded the stdout capture limit"
        );
        return Err(OutputLimitExceeded {
            container: container_name.to_string(),
            limit: limits.max_stdout_bytes,
        }
        .into());
    }
    if err.truncated_bytes > 0 {
        tracing::warn!(
            image = %spec.image,
            container = %container_name,
            stderr_bytes = err.bytes.len(),
            discarded_bytes = err.truncated_bytes,
            limit = limits.max_stderr_bytes,
            "docker container stderr truncated to its head and tail"
        );
    }

    let stdout_sha256 = sha256_hex(&out.bytes);
    let stderr_sha256 = sha256_hex(&err.bytes);
    if exit_code != 0 {
        tracing::warn!(
            image = %spec.image,
            container = %container_name,
            exit_code,
            wall_ms = wall_time.as_secs_f64() * 1000.0,
            stdout_bytes = out.bytes.len(),
            stdout_sha256 = %stdout_sha256,
            stderr_bytes = err.bytes.len(),
            stderr_sha256 = %stderr_sha256,
            "docker container exited with non-zero status"
        );
    } else {
        tracing::info!(
            image = %spec.image,
            container = %container_name,
            exit_code,
            wall_ms = wall_time.as_secs_f64() * 1000.0,
            stdout_bytes = out.bytes.len(),
            stdout_sha256 = %stdout_sha256,
            stderr_bytes = err.bytes.len(),
            stderr_sha256 = %stderr_sha256,
            "docker container finished"
        );
    }
    if tracing::enabled!(tracing::Level::DEBUG) {
        tracing::debug!(
            container = %container_name,
            stdout_prefix = %preview(&out.bytes, 512),
            stderr_prefix = %preview(&err.bytes, 512),
            "docker container output (bounded prefix)"
        );
    }

    Ok(DockerOutput { exit_code, stdout: out.bytes, stderr: err.bytes, wall_time })
}

/// Send `docker kill` to stop the container, then kill the `docker run` CLI
/// process (`pid`), whose exit the waiter thread reaps, and remove the
/// container. A process that had already exited is left alone (`kill` on a
/// reaped pid fails harmlessly).
/// Read `pipe` to its end on a thread of its own, keeping at most `cap` bytes:
/// the head only, or (with `keep_tail`) the first and last half so that the
/// end of the stream — where GNU time writes its report — is kept too.
fn drain(
    pipe: impl Read + Send + 'static,
    cap: usize,
    keep_tail: bool,
) -> thread::JoinHandle<Captured> {
    thread::spawn(move || capture(pipe, cap, keep_tail))
}

/// What draining one pipe kept, and how much was read and discarded.
#[derive(Default)]
pub(crate) struct Captured {
    /// The kept bytes.
    pub(crate) bytes: Vec<u8>,
    /// Bytes read past the cap and discarded.
    pub(crate) truncated_bytes: u64,
}

/// Drain `pipe` to its end, keeping at most `cap` content bytes. Without
/// `keep_tail` that is the first `cap` bytes; with it, the first and last
/// half of `cap` separated by a `[truncated N bytes]` marker. Everything is
/// still read, so the writer never blocks on a full pipe (#146).
pub(crate) fn capture(mut pipe: impl Read, cap: usize, keep_tail: bool) -> Captured {
    let head_cap = if keep_tail { cap / 2 } else { cap };
    let tail_cap = if keep_tail { cap - head_cap } else { 0 };
    let mut head: Vec<u8> = Vec::with_capacity(head_cap.min(64 * 1024));
    let mut tail: VecDeque<u8> = VecDeque::new();
    let mut dropped: u64 = 0;
    let mut buf = vec![0u8; 64 * 1024];
    loop {
        let n = match pipe.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => n,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            // The pipe broke: whatever was read so far is what there is.
            Err(_) => break,
        };
        let mut chunk = &buf[..n];
        if head.len() < head_cap {
            let take = (head_cap - head.len()).min(chunk.len());
            head.extend_from_slice(&chunk[..take]);
            chunk = &chunk[take..];
        }
        if chunk.is_empty() {
            continue;
        }
        if !keep_tail {
            dropped = dropped.saturating_add(u64::try_from(chunk.len()).unwrap_or(u64::MAX));
            continue;
        }
        if tail_cap == 0 {
            dropped = dropped.saturating_add(u64::try_from(chunk.len()).unwrap_or(u64::MAX));
            continue;
        }
        tail.extend(chunk);
        let excess = tail.len().saturating_sub(tail_cap);
        if excess > 0 {
            tail.drain(..excess);
            dropped = dropped.saturating_add(u64::try_from(excess).unwrap_or(u64::MAX));
        }
    }
    let mut bytes = head;
    if dropped > 0 && keep_tail {
        bytes.extend_from_slice(format!("\n[truncated {dropped} bytes]\n").as_bytes());
    }
    if keep_tail {
        bytes.extend(tail);
    }
    Captured { bytes, truncated_bytes: dropped }
}

/// The SHA-256 of `bytes`, hex-encoded, for the log.
fn sha256_hex(bytes: &[u8]) -> String {
    use sha2::{Digest as _, Sha256};
    Sha256::digest(bytes).iter().fold(String::with_capacity(64), |mut hex, b| {
        // Writing to a String cannot fail.
        let _ = write!(hex, "{b:02x}");
        hex
    })
}

/// The first `max` bytes of `bytes`, lossily decoded, for a bounded DEBUG log.
fn preview(bytes: &[u8], max: usize) -> String {
    let mut text = String::from_utf8_lossy(&bytes[..bytes.len().min(max)]).into_owned();
    if bytes.len() > max {
        text.push('…');
    }
    text
}

/// Stop the container of a cancelled, timed-out or failed run and release its
/// CLI process. `docker kill` and `docker rm -f` are each bounded by a timeout
/// and their errors are logged, not ignored (#148).
///
/// A cancel that arrives while `docker run` is still creating the container
/// may find no container yet; `docker rm -f` is retried briefly so the
/// container the daemon goes on to create is removed once it exists, leaving
/// no orphan behind.
fn stop_container(container_name: &str, pid: u32) {
    match docker_command(&["kill", container_name], DOCKER_STOP_TIMEOUT) {
        Ok(out) if out.status.success() => {
            tracing::info!(container = %container_name, "killed container");
        }
        Ok(out) => tracing::warn!(
            container = %container_name,
            error = %String::from_utf8_lossy(&out.stderr).trim(),
            "docker kill failed"
        ),
        Err(e) => tracing::warn!(
            container = %container_name,
            error = %format!("{e:#}"),
            "docker kill failed"
        ),
    }
    // SAFETY: `kill(2)` takes the pid of the child this Runner spawned; the
    // waiter thread reaps it right after. A pid that already ended fails with
    // ESRCH and is ignored.
    let _ = unsafe { libc::kill(pid.cast_signed(), libc::SIGKILL) };
    remove_container(container_name);
}

/// `docker rm -f <name>`, bounded by a timeout, with a short retry loop for a
/// container the daemon may still be creating (#148). Every failure is logged.
fn remove_container(container_name: &str) {
    for attempt in 1..=REMOVE_ATTEMPTS {
        match docker_command(&["rm", "-f", container_name], DOCKER_STOP_TIMEOUT) {
            Ok(out) if out.status.success() => {
                tracing::info!(container = %container_name, attempt, "removed container");
                return;
            }
            Ok(out) => {
                let stderr = String::from_utf8_lossy(&out.stderr);
                if stderr.contains("No such container") {
                    if attempt == REMOVE_ATTEMPTS {
                        tracing::debug!(container = %container_name, "no container left to remove");
                        return;
                    }
                    // The daemon may still be creating it: retry shortly.
                    tracing::debug!(
                        container = %container_name,
                        attempt,
                        "docker rm -f: no such container yet"
                    );
                } else {
                    tracing::warn!(
                        container = %container_name,
                        attempt,
                        error = %stderr.trim(),
                        "docker rm -f failed"
                    );
                }
            }
            Err(e) => tracing::warn!(
                container = %container_name,
                attempt,
                error = %format!("{e:#}"),
                "docker rm -f failed"
            ),
        }
        thread::sleep(REMOVE_RETRY_DELAY);
    }
}

/// Run `docker <args>` with a time bound (#148): the output is drained on
/// threads so the child never blocks on a full pipe; if it is still running
/// when `timeout` elapses it is killed and an error is returned. Every Docker
/// call the Runner makes goes through here or [`run_container`], so a hung
/// daemon cannot hold a job slot or a startup check forever.
fn docker_command(args: &[&str], timeout: Duration) -> Result<Output> {
    command_with_timeout("docker", args, timeout)
}

/// Run `program <args>` with the bounds and output capture of
/// [`docker_command`].
fn command_with_timeout(program: &str, args: &[&str], timeout: Duration) -> Result<Output> {
    let mut child = Command::new(program)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .with_context(|| format!("failed to run `{program} {}`", args.join(" ")))?;
    let out_pipe = child.stdout.take().expect("stdout was piped");
    let err_pipe = child.stderr.take().expect("stderr was piped");
    let out_thread = thread::spawn(move || read_all(out_pipe));
    let err_thread = thread::spawn(move || read_all(err_pipe));
    let deadline = Instant::now().checked_add(timeout);
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) => {}
            Err(e) => {
                let _ = child.kill();
                let _ = child.wait();
                // Do not wait for the reader threads: a descendant may still
                // hold the pipe open, and this call must stay bounded (#148).
                drop(out_thread);
                drop(err_thread);
                return Err(e)
                    .with_context(|| format!("waiting for `{program} {}`", args.join(" ")));
            }
        }
        if deadline.is_none_or(|d| Instant::now() >= d) {
            let _ = child.kill();
            let _ = child.wait();
            // Bound the call even if a descendant keeps the pipe open: the
            // readers end when it does and their output is not needed here.
            drop(out_thread);
            drop(err_thread);
            bail!(
                "`{program} {}` did not finish within {:.1}s",
                args.join(" "),
                timeout.as_secs_f64()
            );
        }
        thread::sleep(Duration::from_millis(50));
    };
    let stdout = out_thread.join().unwrap_or_default();
    let stderr = err_thread.join().unwrap_or_default();
    Ok(Output { status, stdout, stderr })
}

/// Read `pipe` to its end into a vector (a bounded Docker command's output).
fn read_all(mut pipe: impl Read) -> Vec<u8> {
    let mut bytes = Vec::new();
    let _ = pipe.read_to_end(&mut bytes);
    bytes
}

/// The names of the environment variables of a container, for logging. The
/// values are never logged: they may hold credentials (SRS-OPS-005, #145).
pub fn env_key_names(env: &[(String, String)]) -> Vec<&str> {
    let mut keys: Vec<&str> = env.iter().map(|(k, _)| k.as_str()).collect();
    keys.sort_unstable();
    keys
}

/// Single-quote a string for safe use as one `sh` word.
///
/// Wrapping in single quotes disables all shell interpretation (word splitting,
/// globbing, command substitution, redirection); an embedded single quote is
/// closed, escaped as `\'`, and reopened. This is the canonical POSIX-safe
/// quoting used for every argument interpolated into a `sh -c` command,
/// including untrusted, client-supplied values (SRS security, F-C1).
pub fn shell_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\\''"))
}

/// The number of CPUs of the Docker daemon's host (`docker info` `NCPU`),
/// asked once and remembered. `None` if Docker does not answer or the answer
/// is not a positive number.
pub fn daemon_cpu_count() -> Option<u32> {
    static NCPU: std::sync::OnceLock<Option<u32>> = std::sync::OnceLock::new();
    *NCPU.get_or_init(|| {
        let output =
            docker_command(&["info", "--format", "{{.NCPU}}"], DOCKER_QUERY_TIMEOUT).ok()?;
        if !output.status.success() {
            return None;
        }
        String::from_utf8_lossy(&output.stdout).trim().parse::<u32>().ok().filter(|&n| n > 0)
    })
}

/// Check that Docker is available and responding, within
/// [`DOCKER_QUERY_TIMEOUT`].
pub fn check_docker() -> Result<()> {
    check_docker_timeout(DOCKER_QUERY_TIMEOUT)
}

/// Check that Docker is available and responding, within `timeout` (#148).
/// The `/health` probe uses a short bound; the preflight check a longer one.
pub fn check_docker_timeout(timeout: Duration) -> Result<()> {
    let output = docker_command(&["info", "--format", "{{.ServerVersion}}"], timeout)
        .context("failed to run `docker info` - is Docker installed?")?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        bail!("Docker is not available: {}", stderr.trim());
    }

    let version = String::from_utf8_lossy(&output.stdout);
    tracing::info!("Docker server version: {}", version.trim());
    Ok(())
}

/// Check that a Docker image exists locally.
pub fn check_image(image: &str) -> Result<()> {
    let output = docker_command(&["image", "inspect", image], DOCKER_QUERY_TIMEOUT)
        .context("failed to run `docker image inspect`")?;

    if !output.status.success() {
        bail!("Docker image '{image}' not found locally - build or pull it first");
    }
    Ok(())
}

/// The `docker ps` arguments selecting the leftover `sqt-*` containers of the
/// Runner labelled `runner_label` (#148). The label keeps another Runner's
/// containers on the same host out of the sweep.
fn sweep_list_args(runner_label: &str) -> Vec<String> {
    vec![
        "ps".to_string(),
        "-aq".to_string(),
        "--filter".to_string(),
        format!("label={RUNNER_LABEL_KEY}={runner_label}"),
        "--filter".to_string(),
        "name=^/sqt-".to_string(),
    ]
}

/// Remove the leftover `sqt-*` containers of this Runner at startup, e.g.
/// after a crash or a shutdown whose grace period ran out (#148). Only
/// containers carrying this Runner's `sqt.runner` label are removed, so
/// another Runner on the same host is not touched. Returns how many were
/// removed; Docker errors are logged and not fatal (the Runner still starts).
pub fn sweep_containers(runner_label: &str) -> usize {
    let args = sweep_list_args(runner_label);
    let arg_refs: Vec<&str> = args.iter().map(String::as_str).collect();
    let output = match docker_command(&arg_refs, DOCKER_QUERY_TIMEOUT) {
        Ok(output) if output.status.success() => output,
        Ok(output) => {
            tracing::warn!(
                error = %String::from_utf8_lossy(&output.stderr).trim(),
                "startup sweep: `docker ps` failed"
            );
            return 0;
        }
        Err(e) => {
            tracing::warn!(error = %format!("{e:#}"), "startup sweep: `docker ps` failed");
            return 0;
        }
    };
    let mut removed = 0;
    for id in String::from_utf8_lossy(&output.stdout).lines().map(str::trim) {
        if id.is_empty() {
            continue;
        }
        match docker_command(&["rm", "-f", id], DOCKER_STOP_TIMEOUT) {
            Ok(out) if out.status.success() => {
                tracing::info!(container = %id, "startup sweep: removed leftover container");
                removed += 1;
            }
            Ok(out) => tracing::warn!(
                container = %id,
                error = %String::from_utf8_lossy(&out.stderr).trim(),
                "startup sweep: `docker rm -f` failed"
            ),
            Err(e) => tracing::warn!(
                container = %id,
                error = %format!("{e:#}"),
                "startup sweep: `docker rm -f` failed"
            ),
        }
    }
    removed
}

/// Check that a binary exists on the host and is executable inside the given
/// Docker image.
///
/// The binary must exist on the host filesystem - this is the binary under test,
/// not a system utility. Its parent directory is mounted read-only into the
/// container at the same path, then `test -x` verifies it's executable inside
/// the container — as the container's user, so the check fails when the
/// configured `docker.container.user` may not read the binary.
pub fn check_binary_in_image(image: &str, binary: &str) -> Result<()> {
    let binary_path = Path::new(binary);

    if !binary_path.exists() {
        bail!(
            "binary '{binary}' does not exist on the host \
             - check the 'binary.path' in your config"
        );
    }

    let binary_dir = binary_path.parent().unwrap_or(Path::new("/"));
    let spec = DockerRun {
        image: image.to_string(),
        command: vec!["test".into(), "-x".into(), binary.to_string()],
        volumes: vec![Mount::read_only(binary_dir)],
        working_dir: None,
        timeout: Duration::from_mins(1),
        env: vec![],
        ulimit_nofile: None,
    };

    tracing::info!(image, binary, "preflight binary check");

    let output = run_container(&spec).context("failed to run binary check in container")?;

    if output.exit_code != 0 {
        let stderr = String::from_utf8_lossy(&output.stderr);
        bail!(
            "binary '{binary}' is not executable inside image '{image}' \
             - check that the file has execute permissions and is readable by the \
             container user. stderr: {}",
            stderr.trim()
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Verifies: SRS-OPS-008
    #[test]
    fn a_cancelled_job_starts_no_container_and_the_flag_ends_with_the_scope() {
        let spec = DockerRun {
            image: "never-pulled".into(),
            command: vec![],
            volumes: vec![],
            working_dir: None,
            timeout: Duration::from_secs(1),
            env: vec![],
            ulimit_nofile: None,
        };
        let flag = Arc::new(AtomicBool::new(true));
        let err = with_job(flag, "job-test", || run_container(&spec)).err().expect("refused");
        assert!(err.is::<Cancelled>(), "{err:#}");
        assert!(!cancelled(), "the flag belongs to the scope only");
        let running = Arc::new(AtomicBool::new(false));
        assert!(!with_job(running, "job-test", cancelled));
    }

    fn spec_with(volumes: Vec<Mount>) -> DockerRun {
        DockerRun {
            image: "sqt-run:latest".into(),
            command: vec!["/opt/bin/app".into()],
            volumes,
            working_dir: Some("/opt/bin".into()),
            timeout: Duration::from_mins(1),
            env: vec![],
            ulimit_nofile: None,
        }
    }

    /// Every value that follows `flag` in `args`.
    fn values_of<'a>(args: &'a [String], flag: &str) -> Vec<&'a str> {
        args.iter()
            .enumerate()
            .filter(|(i, a)| *i > 0 && args[i - 1] == flag && *a != flag)
            .map(|(_, a)| a.as_str())
            .collect()
    }

    /// The option and the value that follow `flag` in `args`.
    fn value_of<'a>(args: &'a [String], flag: &str) -> Option<&'a str> {
        args.iter().position(|a| a == flag).and_then(|i| args.get(i + 1)).map(String::as_str)
    }

    /// Every tool container is isolated: no network, no capabilities, no
    /// privilege escalation, a non-root user, and bounded memory and
    /// processes (#145).
    /// Verifies: SRS-RES-002, SRS-INST-001
    #[test]
    fn every_container_is_isolated_and_bounded() {
        let args = spec_with(vec![]).docker_args("sqt-1", &ContainerSettings::default());
        assert_eq!(args[0], "run");
        assert!(args.contains(&"--rm".to_string()));
        assert_eq!(value_of(&args, "--network"), Some("none"), "{args:?}");
        assert_eq!(value_of(&args, "--cap-drop"), Some("ALL"), "{args:?}");
        assert_eq!(value_of(&args, "--security-opt"), Some("no-new-privileges"), "{args:?}");
        assert_eq!(Some(value_of(&args, "--user")), Some(Some(current_user().as_str())));
        assert_eq!(value_of(&args, "--memory"), Some("8192m"), "{args:?}");
        assert_eq!(value_of(&args, "--pids-limit"), Some("1024"), "{args:?}");
        assert!(!args.contains(&"--cpus".to_string()), "no CPU quota by default");
        assert!(current_user().contains(':'), "uid:gid, got {}", current_user());
        // The image and its command come last, after every option.
        let image_at = args.iter().position(|a| a == "sqt-run:latest").expect("image");
        assert_eq!(args[image_at + 1], "/opt/bin/app");
    }

    /// The configured limits reach `docker run`, the network and the user
    /// included (#145).
    /// Verifies: SRS-RES-002, SRS-INST-001
    #[test]
    fn configured_container_limits_reach_docker_run() {
        let settings = ContainerSettings {
            network: "bridge".into(),
            user: Some("1000:1000".into()),
            memory_mb: 16384,
            pids_limit: 256,
            cpus: Some(2.5),
            runner_label: "default".into(),
        };
        let args = spec_with(vec![]).docker_args("sqt-1", &settings);
        assert_eq!(value_of(&args, "--network"), Some("bridge"));
        assert_eq!(value_of(&args, "--user"), Some("1000:1000"));
        assert_eq!(value_of(&args, "--memory"), Some("16384m"));
        assert_eq!(value_of(&args, "--pids-limit"), Some("256"));
        assert_eq!(value_of(&args, "--cpus"), Some("2.5"));
        // The isolation that is not configurable stays on whatever the limits.
        assert_eq!(value_of(&args, "--cap-drop"), Some("ALL"));
        assert_eq!(value_of(&args, "--security-opt"), Some("no-new-privileges"));
    }

    /// The Valgrind container gets its configured file-descriptor limit as
    /// `--ulimit nofile=N:N`; containers without one get no `--ulimit` (#149).
    /// Verifies: SRS-INST-001
    #[test]
    fn ulimit_nofile_reaches_docker_run_when_configured() {
        let mut spec = spec_with(vec![]);
        spec.ulimit_nofile = Some(1024);
        let args = spec.docker_args("sqt-1", &ContainerSettings::default());
        assert_eq!(value_of(&args, "--ulimit"), Some("nofile=1024:1024"), "{args:?}");
        let plain = spec_with(vec![]).docker_args("sqt-1", &ContainerSettings::default());
        assert!(!plain.contains(&"--ulimit".to_string()), "{plain:?}");
    }

    /// Only the job workspace is mounted writable; the binary's directory and
    /// every other host directory are read-only (#145).
    /// Verifies: SRS-RES-001
    #[test]
    fn host_directories_are_mounted_read_only_and_the_workspace_writable() {
        let spec = spec_with(vec![
            Mount::read_only(Path::new("/opt/sqt/bin")),
            Mount::writable(Path::new("/var/sqt/workspace/job-1")),
        ]);
        let args = spec.docker_args("sqt-1", &ContainerSettings::default());
        let volumes = values_of(&args, "-v");
        assert_eq!(
            volumes,
            ["/opt/sqt/bin:/opt/sqt/bin:ro", "/var/sqt/workspace/job-1:/var/sqt/workspace/job-1"],
            "{args:?}"
        );
    }

    /// A path mounted twice is mounted once, writable when either mount was:
    /// Docker refuses the same container path with two different modes, and in
    /// build mode the binary sits in the job workspace.
    /// Verifies: SRS-RES-001
    #[test]
    fn a_duplicate_mount_is_merged_and_writable_if_any_was() {
        let spec = spec_with(vec![
            Mount::read_only(Path::new("/var/sqt/workspace/job-1")),
            Mount::writable(Path::new("/var/sqt/workspace/job-1")),
            Mount::read_only(Path::new("/home/sqt/src")),
            Mount::read_only(Path::new("/home/sqt/src")),
        ]);
        let args = spec.docker_args("sqt-1", &ContainerSettings::default());
        assert_eq!(
            values_of(&args, "-v"),
            ["/var/sqt/workspace/job-1:/var/sqt/workspace/job-1", "/home/sqt/src:/home/sqt/src:ro"],
            "{args:?}"
        );
    }

    /// Environment variable values may hold credentials and must never reach
    /// the log: only the names are kept (#145).
    /// Verifies: SRS-OPS-005
    #[test]
    fn container_env_is_logged_by_key_only() {
        let env = vec![
            ("API_TOKEN".to_string(), "s3cr3t".to_string()),
            ("MODEL_DIR".to_string(), "/data/models".to_string()),
        ];
        let keys = env_key_names(&env);
        assert_eq!(keys, ["API_TOKEN", "MODEL_DIR"]);
        assert!(!format!("{keys:?}").contains("s3cr3t"));
    }

    // --- Bounded output capture (#146) -------------------------------------

    /// Stdout keeps the first `cap` bytes; everything beyond is read and
    /// discarded so the writer never blocks, and the overflow is reported
    /// (#146).
    /// Verifies: SRS-RES-003
    #[test]
    fn stdout_capture_keeps_the_head_and_counts_the_excess() {
        let input: Vec<u8> = (0..200_000u32).map(|i| (i % 251) as u8).collect();
        let captured = capture(std::io::Cursor::new(input.clone()), 1024, false);
        assert_eq!(captured.bytes, input[..1024]);
        assert_eq!(captured.truncated_bytes, 200_000 - 1024);
        // Within the cap nothing is dropped.
        let captured = capture(std::io::Cursor::new(&input[..1024]), 1024, false);
        assert_eq!(captured.bytes, input[..1024]);
        assert_eq!(captured.truncated_bytes, 0);
    }

    /// Stderr over its cap keeps the first and the last half of the cap with a
    /// `[truncated N bytes]` marker between them, so GNU time's report at the
    /// end is kept (#146).
    /// Verifies: SRS-RES-003
    #[test]
    fn stderr_capture_keeps_head_and_tail_with_a_marker() {
        let mut input = Vec::new();
        input.extend(b"START");
        input.extend(std::iter::repeat_n(b'x', 10_000));
        input.extend(b"END\nMaximum resident set size (kbytes): 4242\n");
        let cap = 200;
        let captured = capture(std::io::Cursor::new(input.clone()), cap, true);
        let text = String::from_utf8(captured.bytes).unwrap();
        assert!(text.starts_with("START"), "{text}");
        assert!(text.ends_with("Maximum resident set size (kbytes): 4242\n"), "{text}");
        let expected_dropped = input.len() - cap;
        assert_eq!(captured.truncated_bytes, expected_dropped as u64);
        assert!(text.contains(&format!("[truncated {expected_dropped} bytes]")), "{text}");
        // Within the cap nothing is dropped or marked.
        let small = b"a short diagnostic\n".to_vec();
        let captured = capture(std::io::Cursor::new(small.clone()), cap, true);
        assert_eq!(captured.bytes, small);
        assert_eq!(captured.truncated_bytes, 0);
    }

    /// Output is identified in the log by size and SHA-256, not by its text
    /// (#146).
    /// Verifies: SRS-OPS-005
    #[test]
    fn output_digest_is_the_standard_sha256_hex() {
        assert_eq!(
            sha256_hex(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        let long = b"line of output\n".repeat(1000);
        let shown = preview(&long, 32);
        assert!(shown.ends_with('…'));
        assert!(shown.len() <= 35, "bounded: {shown}");
    }

    /// The message of an overflowing stdout names the cap, so the operator
    /// knows which limit to raise (#146).
    /// Verifies: SRS-RES-003
    #[test]
    fn the_stdout_limit_error_names_the_cap() {
        let err = OutputLimitExceeded { container: "sqt-1".into(), limit: 4096 };
        let message = err.to_string();
        assert!(message.contains("4096"), "{message}");
        assert!(message.contains("stdout"), "{message}");
    }

    // --- Lifecycle: labels, names, bounded commands (#148) ------------------

    /// Every container carries the `sqt.runner` label with this Runner's
    /// identity, so the startup sweep can remove only its own containers and
    /// another Runner on the same host is not touched (#148).
    /// Verifies: SRS-OPS-008
    #[test]
    fn every_container_carries_the_runner_label() {
        let settings = ContainerSettings {
            runner_label: "/var/sqt/workspace".into(),
            ..ContainerSettings::default()
        };
        let args = spec_with(vec![]).docker_args("sqt-job-1-1", &settings);
        assert_eq!(args[0], "run");
        assert_eq!(value_of(&args, "--label"), Some("sqt.runner=/var/sqt/workspace"), "{args:?}");
    }

    /// The startup sweep asks Docker only for `sqt-*` containers carrying this
    /// Runner's label; the name prefix and the label are the only filters
    /// (#148).
    /// Verifies: SRS-OPS-008
    #[test]
    fn the_startup_sweep_selects_only_this_runners_sqt_containers() {
        let args = sweep_list_args("/var/sqt/workspace");
        assert_eq!(args[0], "ps");
        assert!(args.contains(&"-aq".to_string()), "{args:?}");
        let filters: Vec<&str> = args
            .iter()
            .enumerate()
            .filter(|(i, _)| *i > 0 && args[i - 1] == "--filter")
            .map(|(_, a)| a.as_str())
            .collect();
        assert_eq!(filters, ["label=sqt.runner=/var/sqt/workspace", "name=^/sqt-"], "{args:?}");
        // Another Runner's label is not named at all.
        assert!(!args.iter().any(|a| a.contains("other-runner")));
    }

    /// Container names are deterministic per job (`sqt-<job id>-<n>`) and
    /// restart with the sequence for each job, so a cancel during create can
    /// remove the container by name (#148).
    /// Verifies: SRS-OPS-008
    #[test]
    fn container_names_are_deterministic_per_job() {
        let flag = Arc::new(AtomicBool::new(false));
        let names = with_job(flag.clone(), "job-abc-123", || {
            (next_container_name(), next_container_name())
        });
        assert_eq!(names, ("sqt-job-abc-123-1".to_string(), "sqt-job-abc-123-2".to_string()));
        // A new job scope starts again at 1.
        assert_eq!(with_job(flag.clone(), "job-abc-123", next_container_name), "sqt-job-abc-123-1");
        // Outside a job scope (a preflight check) the name is a one-off.
        let one_off = next_container_name();
        assert!(one_off.starts_with("sqt-") && one_off.len() > 8, "{one_off}");
        // Characters Docker does not allow in a name are replaced.
        assert_eq!(container_name_part("a/b c"), "a_b_c");
        assert_eq!(container_name_part(""), "job");
    }

    /// The wait for a spawned process wakes the moment it exits instead of on
    /// a poll tick (#149): a quick command's recorded wall clock is far below
    /// the one-time 100 ms poll interval, and a hung command still times out
    /// and is killed.
    /// Verifies: SRS-FUNC-005, SRS-PERF-004
    #[test]
    fn the_wait_for_a_process_is_exact_and_still_bounded() {
        use std::process::Command as StdCommand;
        let start = Instant::now();
        let child = StdCommand::new("sh")
            .args(["-c", "exit 0"])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn sh");
        let outcome = wait_for_container_process(
            child,
            start.checked_add(Duration::from_secs(5)),
            || false,
            || {},
        );
        let WaitOutcome::Exited { code, finished_at } = outcome else {
            panic!("a quick command exits");
        };
        assert_eq!(code, 0);
        let wall = finished_at.saturating_duration_since(start);
        assert!(wall < Duration::from_millis(50), "no poll quantisation: {wall:?}");

        let start = Instant::now();
        let child = StdCommand::new("sh")
            .args(["-c", "exec sleep 5"])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn sleep");
        let pid = child.id();
        let outcome = wait_for_container_process(
            child,
            start.checked_add(Duration::from_millis(50)),
            || false,
            || {
                // SAFETY: the pid is the child just spawned; the waiter reaps it.
                let _ = unsafe { libc::kill(pid.cast_signed(), libc::SIGKILL) };
            },
        );
        assert!(matches!(outcome, WaitOutcome::TimedOut), "a hung command times out");
        assert!(start.elapsed() < Duration::from_secs(2), "bounded: {:?}", start.elapsed());

        // Cancellation stops the wait promptly too.
        let start = Instant::now();
        let child = StdCommand::new("sh")
            .args(["-c", "exec sleep 5"])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn sleep");
        let pid = child.id();
        let outcome = wait_for_container_process(
            child,
            start.checked_add(Duration::from_secs(30)),
            || start.elapsed() > Duration::from_millis(20),
            || {
                // SAFETY: the pid is the child just spawned; the waiter reaps it.
                let _ = unsafe { libc::kill(pid.cast_signed(), libc::SIGKILL) };
            },
        );
        assert!(matches!(outcome, WaitOutcome::Cancelled));
        assert!(start.elapsed() < Duration::from_secs(2), "bounded: {:?}", start.elapsed());
    }

    /// A Docker command that does not finish is killed at its timeout and the
    /// call returns an error instead of hanging (#148).
    /// Verifies: SRS-RES-003
    #[test]
    fn a_command_that_does_not_finish_is_killed_at_its_timeout() {
        let start = Instant::now();
        let err = command_with_timeout("sh", &["-c", "exec sleep 5"], Duration::from_millis(100))
            .expect_err("a hung command must time out");
        assert!(format!("{err:#}").contains("did not finish within"), "{err:#}");
        assert!(start.elapsed() < Duration::from_secs(2), "bounded, took {:?}", start.elapsed());

        // A command that finishes is returned with its output and status.
        let out = command_with_timeout(
            "sh",
            &["-c", "echo hello; echo oops >&2"],
            Duration::from_secs(5),
        )
        .expect("a quick command finishes");
        assert!(out.status.success());
        assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "hello");
        assert_eq!(String::from_utf8_lossy(&out.stderr).trim(), "oops");
    }
}
