// SPDX-FileCopyrightText: 2026 Ateleris GmbH
// SPDX-License-Identifier: ESA-PL-permissive-2.4

//! Running a container with `docker run --rm`: a timeout, cancellation,
//! captured output, shell quoting of arguments, and the isolation and resource
//! limits every tool container runs under (#145).

use std::{
    cell::RefCell,
    io::Read,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::{
        Arc, OnceLock,
        atomic::{AtomicBool, Ordering},
    },
    thread,
    time::{Duration, Instant},
};

use anyhow::{Context, Result, bail};
use uuid::Uuid;

thread_local! {
    /// The cancellation flag of the job running on this thread, if any.
    static CANCEL: RefCell<Option<Arc<AtomicBool>>> = const { RefCell::new(None) };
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

/// Run `f` with `flag` as the cancellation flag of every [`run_container`]
/// call it makes on this thread. Setting the flag kills the container running
/// and refuses to start another, so a job stops within a poll interval
/// wherever it is, without every step taking the flag as an argument. A job
/// runs all its steps on one blocking thread.
pub fn with_cancel<T>(flag: Arc<AtomicBool>, f: impl FnOnce() -> T) -> T {
    /// Clears the flag on the way out, also on a panic.
    struct Reset;
    impl Drop for Reset {
        fn drop(&mut self) {
            CANCEL.with(|c| c.borrow_mut().take());
        }
    }
    CANCEL.with(|c| *c.borrow_mut() = Some(flag));
    let _reset = Reset;
    f()
}

/// Whether the job running on this thread has been cancelled.
pub(crate) fn cancelled() -> bool {
    CANCEL.with(|c| c.borrow().as_ref().is_some_and(|f| f.load(Ordering::SeqCst)))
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
}

impl Default for ContainerSettings {
    fn default() -> Self {
        Self { network: "none".into(), user: None, memory_mb: 8192, pids_limit: 1024, cpus: None }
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
        }
    }
}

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
/// Enforces the timeout by polling with `try_wait` and sending `docker kill`
/// followed by `SIGKILL` to the CLI process when the deadline is exceeded.
/// The same happens when the job is cancelled (see [`with_cancel`]); the error
/// is then [`Cancelled`].
pub fn run_container(spec: &DockerRun) -> Result<DockerOutput> {
    if cancelled() {
        return Err(Cancelled.into());
    }
    // Stable name so we can kill the container by name on timeout.
    let container_name = format!("sqt-{}", Uuid::new_v4().simple());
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
    let mut child = cmd
        .spawn()
        .context("failed to execute docker command — is Docker installed and running?")?;

    // Drain stdout/stderr on separate threads. Pipe buffers are finite:
    // if we don't read, the child blocks on write and try_wait never fires.
    let out_thread = drain(child.stdout.take().expect("stdout was piped"));
    let err_thread = drain(child.stderr.take().expect("stderr was piped"));

    // Poll for exit, enforcing the hard timeout.
    let exit_code = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status.code().unwrap_or(-1),
            Ok(None) => {}
            Err(e) => {
                kill_container(&container_name, &mut child);
                let _ = out_thread.join();
                let _ = err_thread.join();
                return Err(e.into());
            }
        }
        if cancelled() {
            tracing::info!(container = %container_name, "job cancelled, killing its container");
            kill_container(&container_name, &mut child);
            let _ = out_thread.join();
            let _ = err_thread.join();
            return Err(Cancelled.into());
        }
        if start.elapsed() >= spec.timeout {
            tracing::warn!(
                container = %container_name,
                timeout_secs = spec.timeout.as_secs_f64(),
                "container exceeded timeout, killing"
            );
            kill_container(&container_name, &mut child);
            let _ = out_thread.join();
            let _ = err_thread.join();
            bail!(
                "docker container '{}' timed out after {:.1}s",
                container_name,
                spec.timeout.as_secs_f64()
            );
        }
        thread::sleep(Duration::from_millis(100));
    };
    let wall_time = start.elapsed();

    let stdout = out_thread.join().unwrap_or_default();
    let stderr = err_thread.join().unwrap_or_default();

    let stdout_text = String::from_utf8_lossy(&stdout);
    let stderr_text = String::from_utf8_lossy(&stderr);

    if exit_code != 0 {
        tracing::warn!(
            image = %spec.image,
            container = %container_name,
            exit_code,
            wall_ms = wall_time.as_secs_f64() * 1000.0,
            stdout = %stdout_text,
            stderr = %stderr_text,
            "docker container exited with non-zero status"
        );
    } else {
        tracing::info!(
            image = %spec.image,
            container = %container_name,
            exit_code,
            wall_ms = wall_time.as_secs_f64() * 1000.0,
            stdout = %stdout_text,
            stderr = %stderr_text,
            "docker container finished"
        );
    }

    Ok(DockerOutput { exit_code, stdout, stderr, wall_time })
}

/// Send `docker kill` to stop the container, then kill the CLI process.
/// Read `pipe` to its end on a thread of its own.
fn drain(mut pipe: impl Read + Send + 'static) -> thread::JoinHandle<Vec<u8>> {
    thread::spawn(move || {
        let mut buf = Vec::new();
        let _ = pipe.read_to_end(&mut buf);
        buf
    })
}

fn kill_container(container_name: &str, child: &mut std::process::Child) {
    let _ = Command::new("docker")
        .args(["kill", container_name])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .output();
    child.kill().ok();
    child.wait().ok();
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
            Command::new("docker").args(["info", "--format", "{{.NCPU}}"]).output().ok()?;
        if !output.status.success() {
            return None;
        }
        String::from_utf8_lossy(&output.stdout).trim().parse::<u32>().ok().filter(|&n| n > 0)
    })
}

/// Check that Docker is available and responding.
pub fn check_docker() -> Result<()> {
    let output = Command::new("docker")
        .args(["info", "--format", "{{.ServerVersion}}"])
        .output()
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
    let output = Command::new("docker")
        .args(["image", "inspect", image])
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .output()
        .context("failed to run `docker image inspect`")?;

    if !output.status.success() {
        bail!("Docker image '{image}' not found locally - build or pull it first");
    }
    Ok(())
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
        };
        let flag = Arc::new(AtomicBool::new(true));
        let err = with_cancel(flag, || run_container(&spec)).err().expect("refused");
        assert!(err.is::<Cancelled>(), "{err:#}");
        assert!(!cancelled(), "the flag belongs to the scope only");
        let running = Arc::new(AtomicBool::new(false));
        assert!(!with_cancel(running, cancelled));
    }

    fn spec_with(volumes: Vec<Mount>) -> DockerRun {
        DockerRun {
            image: "sqt-run:latest".into(),
            command: vec!["/opt/bin/app".into()],
            volumes,
            working_dir: Some("/opt/bin".into()),
            timeout: Duration::from_mins(1),
            env: vec![],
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
}
