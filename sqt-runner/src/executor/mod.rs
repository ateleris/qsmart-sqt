// SPDX-FileCopyrightText: 2026 Ateleris GmbH
// SPDX-License-Identifier: ESA-PL-permissive-2.4

//! Execution backends: how the Runner runs one job and describes its target.

use std::{collections::HashMap, path::Path, time::Duration};

use anyhow::{Context, Result};
use base64::Engine as _;
use sqt_types::{
    AsanFinding, HardwareInfo, InputEncoding, JobError, JobErrorCode, JobInput, JobMetrics,
    JobOutput, JobRequest, Profile,
};

pub mod docker;

/// Decode a job's inline input into the bytes the binary reads.
///
/// `utf8` data is used as it stands; `base64` data is decoded as standard
/// base64 (RFC 4648, with padding). The error names the encoding problem, not
/// the data.
///
/// # Errors
///
/// Returns an error when `base64` data is not valid base64.
pub fn decode_input(input: &JobInput) -> Result<Vec<u8>> {
    match input.encoding {
        InputEncoding::Utf8 => Ok(input.data.as_bytes().to_vec()),
        InputEncoding::Base64 => base64::engine::general_purpose::STANDARD
            .decode(&input.data)
            .context("job input data is not valid base64"),
    }
}

/// Decode `input` and refuse it when its decoded bytes exceed `max_bytes`
/// (`job_input.max_bytes`, declared as `max_input_bytes` in
/// `GET /api/v1/version`). The size limit applies to the decoded bytes, not
/// to the encoded `data` string.
///
/// # Errors
///
/// Returns an error when the data is not valid base64 or when the decoded
/// input is larger than `max_bytes`; the message names the size and the
/// limit.
pub fn decode_input_within(input: &JobInput, max_bytes: u64) -> Result<Vec<u8>> {
    let bytes = decode_input(input)?;
    let size = u64::try_from(bytes.len()).unwrap_or(u64::MAX);
    anyhow::ensure!(
        size <= max_bytes,
        "job input is {size} bytes (decoded), over the Runner's limit of {max_bytes} bytes \
         (job_input.max_bytes)"
    );
    Ok(bytes)
}

/// Result of executing one job: the collected metrics plus the binary's
/// captured inference output (if any).
pub struct ExecutionOutcome {
    /// Metrics collected for the job.
    pub metrics: JobMetrics,
    /// The binary's inference output, if it produced any.
    pub output: Option<JobOutput>,
    /// The distinct `ASan` errors of an `asan` job.
    pub asan_findings: Option<Vec<AsanFinding>>,
    /// The profile of a `gprof` job.
    pub profile: Option<Profile>,
}

/// Bound on the binary's runs when the request gives no `timeout_secs`.
pub const DEFAULT_TIMEOUT: Duration = Duration::from_mins(1);

/// The binary's runs exceeded the job's `timeout_secs` (#68). A backend
/// returns it, possibly wrapped in context, from `run`; the job then ends
/// `timed_out`, an ordinary run outcome, instead of `failed`.
#[derive(Debug)]
pub struct TimedOut(pub String);

impl std::fmt::Display for TimedOut {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for TimedOut {}

/// The binary-under-test could not be built (#65): the job ends `failed`
/// with `EXECUTION_ERROR`.
#[derive(Debug)]
pub struct BuildFailed(pub String);

impl std::fmt::Display for BuildFailed {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for BuildFailed {}

/// The binary under test never ran (#144): `docker run`, the container's
/// shell or GNU time could not start it, so the exit code is not the binary's
/// and there are no figures to report. The job ends `failed` with
/// `EXECUTION_ERROR`.
#[derive(Debug)]
pub struct BinaryNotRun(pub String);

impl std::fmt::Display for BinaryNotRun {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for BinaryNotRun {}

/// The tool of the job's instrumentation failed after the binary ran (#65):
/// the job ends `failed` with `TOOL_ERROR`, `details.tool` naming the tool.
#[derive(Debug)]
pub struct ToolFailed {
    /// The tool, e.g. `valgrind`.
    pub tool: &'static str,
    /// What went wrong.
    pub message: String,
}

impl std::fmt::Display for ToolFailed {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} failed: {}", self.tool, self.message)
    }
}

impl std::error::Error for ToolFailed {}

/// Whether `error` is a container that outlasted its time bound (#149): a
/// job run then ends `timed_out`, a compile fails as `EXECUTION_ERROR`, and a
/// measurement tool reports its metric as `null`.
pub fn is_container_timeout(error: &anyhow::Error) -> bool {
    error.chain().any(|cause| cause.downcast_ref::<crate::docker::ContainerTimedOut>().is_some())
}

/// The contract's `JobError` for a job `error` ended (SRS-REL-003, #65): the
/// code after the kind of failure in its chain, the whole chain as message.
/// A failure of no known kind is the Runner's own: `INFRASTRUCTURE_ERROR`.
pub fn job_error(error: &anyhow::Error) -> JobError {
    let message = format!("{error:#}");
    for cause in error.chain() {
        if cause.is::<crate::docker::Cancelled>() {
            return JobError::new(JobErrorCode::Cancelled, message);
        }
        if cause.is::<TimedOut>() {
            return JobError::new(JobErrorCode::Timeout, message);
        }
        if cause.is::<BuildFailed>()
            || cause.is::<BinaryNotRun>()
            || cause.is::<crate::docker::OutputLimitExceeded>()
        {
            return JobError::new(JobErrorCode::ExecutionError, message);
        }
        if let Some(tool) = cause.downcast_ref::<ToolFailed>() {
            let mut details = sqt_types::ErrorDetails::new();
            details.insert("tool".into(), tool.tool.into());
            return JobError { code: JobErrorCode::ToolError, message, details: Some(details) };
        }
    }
    JobError::new(JobErrorCode::InfrastructureError, message)
}

/// Backend-agnostic bundle of everything a backend needs to run one job.
///
/// Constructed by the caller (the runner core) and passed to every per-job
/// lifecycle phase, so backends never re-derive timeout policy or reach for
/// the workspace path on their own.
pub struct JobContext<'a> {
    /// The submitted job request.
    pub request: &'a JobRequest,
    /// Per-job scratch directory, already created by the caller.
    pub workspace: &'a Path,
    /// Wall-clock budget for the binary's runs, warm-up included
    /// (`timeout_secs`, else [`DEFAULT_TIMEOUT`]). Building the binary and
    /// the measurement tools have bounds of their own.
    pub timeout: Duration,
}

/// Static description of an execution backend, surfaced on `GET /api/v1/version`
/// and in `JobStatusResponse.hardware`.
///
/// Sourcing this from the backend (rather than from scattered config fields)
/// keeps the version/hardware reporting correct for whichever backend is wired
/// in, without the HTTP layer knowing which one it is.
#[derive(Clone)]
pub struct BackendDescriptor {
    /// Hardware descriptor returned verbatim in `JobStatusResponse.hardware`.
    pub hardware: HardwareInfo,
    /// Short identifier for the target, e.g. `"gr740-leon4"`.
    pub target_id: String,
    /// Versions of key tools/runtimes available on this backend.
    pub toolchain_versions: HashMap<String, String>,
}

/// Pluggable job execution backend.
///
/// The default implementation is [`docker::DockerExecutor`], which compiles
/// (when `BuildConfig` is present) and executes workloads inside Docker
/// containers. Customers who need to target specific hardware or ML-L
/// frameworks implement this trait in their own fork and wire it into
/// `main.rs`.
///
/// # Execution model
///
/// A job runs in up to two phases:
///
/// 1. **Compile** - triggered when the runner is configured with a
///    [`crate::config::BuildConfig`]. The executor compiles the
///    customer-supplied main program source file and links it against the
///    ML-L engine shared library. Instrumentation flags are chosen per
///    `JobRequest.instrumentation`:
///    - `none`     → `-O2`
///    - `asan`     → `-fsanitize=address -g -O1`
///    - `valgrind` → `-g -O1`
///    - `gprof`    → `-pg -g -O2`
///
/// 2. **Execute** - the binary (pre-built or freshly compiled) is invoked and
///    metrics are collected through the configured tool chain (Valgrind,
///    lcov, cppcheck, `SonarQube`, ...). Valgrind runs only for
///    `instrumentation: valgrind`; see [`docker::instrumentation_plan`].
///
/// The trait is intentionally backend-agnostic: the HTTP/queue/store layer
/// only ever calls these methods, so a non-Docker backend (e.g. an on-target
/// GRMON or `LabGrid` runner) can be dropped in by implementing this trait. The
/// startup readiness check is part of the contract via [`preflight`], so the
/// core never reaches around the trait to probe Docker directly.
///
/// [`preflight`]: ExecutionBackend::preflight
pub trait ExecutionBackend: Send + Sync {
    /// One-time readiness check, run once at startup before the server binds.
    ///
    /// Implementations validate everything they need to execute jobs (for the
    /// Docker backend: the daemon is up, configured images exist, the binary
    /// is executable inside the run image). Returning `Err` aborts startup.
    fn preflight(&self) -> Result<()>;

    /// Check at submission that this backend can run the job as requested,
    /// e.g. that it can provide the requested `instrumentation`. An error is
    /// returned to the client as 400 `VALIDATION_ERROR` and the job is not
    /// queued, so a run never silently lacks a requested measurement (#54).
    fn check_request(&self, request: &JobRequest) -> Result<()>;

    /// Operational readiness for `GET /api/v1/health` (#148): `Ok` when the
    /// backend can run a job now, an error with the reason otherwise. A
    /// failing backend check makes `/health` report `degraded`, never
    /// `unhealthy`: the Runner itself is alive and answers. The Docker
    /// backend re-checks the daemon, cached for a short while, and checks that
    /// a run image is configured.
    fn health(&self) -> Result<()> {
        Ok(())
    }

    /// Run a single job and return the collected metrics plus captured output.
    ///
    /// `workspace` is a per-job scratch directory owned by the caller. The
    /// executor may write intermediate files there (Valgrind XML, coverage
    /// data, ...). The caller creates and owns the directory.
    fn execute(&self, request: &JobRequest, workspace: &Path) -> Result<ExecutionOutcome>;

    /// Describe the backend: target hardware, identity, and toolchain versions.
    ///
    /// `hardware` is returned verbatim in `JobStatusResponse.hardware`;
    /// `target_id` and `toolchain_versions` feed `GET /api/v1/version`.
    fn describe(&self) -> BackendDescriptor;

    /// Host paths of the Runner's own configuration that must not reach a
    /// client in an error message (#145). The Runner logs the message in full
    /// and replaces these paths in what it stores for the client.
    fn host_paths(&self) -> Vec<String> {
        Vec::new()
    }

    /// Remove a finished job's workspace directory (backlog F-M5).
    ///
    /// A directory that no longer exists counts as removed. Backends whose
    /// tools write files the Runner may not delete override this.
    fn remove_workspace(&self, workspace: &Path) -> Result<()>;
}

/// Remove `workspace` with `std::fs::remove_dir_all`. If that is refused
/// (`PermissionDenied`), let `make_removable` clear what the Runner may not
/// delete, then remove the directory again. A directory that does not exist
/// counts as removed. Pure apart from the file system, so the decision is
/// tested without Docker.
///
/// # Errors
///
/// Returns an error if the directory cannot be removed, or if
/// `make_removable` fails.
pub fn remove_workspace_with(
    workspace: &Path,
    make_removable: impl FnOnce(&Path) -> Result<()>,
) -> Result<()> {
    use std::io::ErrorKind;
    match std::fs::remove_dir_all(workspace) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(()),
        Err(e) if e.kind() == ErrorKind::PermissionDenied => {
            make_removable(workspace).with_context(|| {
                format!("{} could not be removed ({e}) nor made removable", workspace.display())
            })?;
            match std::fs::remove_dir_all(workspace) {
                Err(e) if e.kind() != ErrorKind::NotFound => Err(e)
                    .with_context(|| format!("{} is still not removable", workspace.display())),
                _ => Ok(()),
            }
        }
        Err(e) => Err(e).with_context(|| format!("removing {}", workspace.display())),
    }
}

/// Remove every leftover job workspace under `root` at startup (#148): a
/// previous run that was killed before it could clean up leaves its per-job
/// directories behind. Each entry that is a directory is removed through
/// `remove` (the backend's own removal, which knows how to clear root-owned
/// tool output); failures are logged, not fatal. Returns how many directories
/// were removed. Stray files are left alone; the Runner only creates
/// directories directly under the workspace root.
pub fn sweep_stale_workspaces(root: &Path, mut remove: impl FnMut(&Path) -> Result<()>) -> usize {
    let entries = match std::fs::read_dir(root) {
        Ok(entries) => entries,
        Err(e) => {
            tracing::warn!(
                error = %e,
                "startup sweep: cannot read the workspace directory; stale workspaces are left"
            );
            return 0;
        }
    };
    let mut removed = 0;
    for entry in entries.flatten() {
        let path = entry.path();
        // Hidden directories (`.build-cache`) are the Runner's own state, not
        // job workspaces to sweep (#149).
        if entry.file_name().to_string_lossy().starts_with('.') {
            continue;
        }
        if !path.is_dir() {
            continue;
        }
        match remove(&path) {
            Ok(()) => {
                tracing::info!(workspace = %path.display(), "startup sweep: removed stale workspace");
                removed += 1;
            }
            Err(e) => tracing::warn!(
                workspace = %path.display(),
                error = %format!("{e:#}"),
                "startup sweep: could not remove a stale workspace"
            ),
        }
    }
    removed
}

/// Ergonomic, lifecycle-oriented backend trait — **implement this**, not
/// [`ExecutionBackend`], when adding a backend.
///
/// A blanket impl turns every `LifecycleBackend` into an `ExecutionBackend`,
/// supplying the `execute` orchestration (prepare → run → collect, with
/// `teardown` always run afterwards) for free. The only types that cross the
/// boundary are [`JobContext`] in and `JobMetrics` / [`BackendDescriptor`]
/// out; `Prepared` and `RawRun` stay private to the implementing backend.
///
/// The trait is *not* object-safe (it has associated types), which is fine:
/// the object-safe [`ExecutionBackend`] is what the HTTP layer stores as
/// `Arc<dyn ExecutionBackend>`.
pub trait LifecycleBackend: Send + Sync {
    /// Backend-private handle produced by `prepare` (e.g. compiled binary path,
    /// container spec, board session).
    type Prepared;
    /// Backend-private raw output produced by `run`, mapped to metrics by
    /// `collect`.
    type RawRun;

    /// See [`ExecutionBackend::preflight`].
    fn preflight(&self) -> Result<()>;

    /// See [`ExecutionBackend::describe`].
    fn describe(&self) -> BackendDescriptor;

    /// See [`ExecutionBackend::host_paths`]. Defaults to none.
    fn host_paths(&self) -> Vec<String> {
        Vec::new()
    }

    /// See [`ExecutionBackend::check_request`]. Defaults to accepting every
    /// request; a backend that cannot provide every instrumentation overrides it.
    fn check_request(&self, _request: &JobRequest) -> Result<()> {
        Ok(())
    }

    /// See [`ExecutionBackend::health`]. Defaults to ready.
    fn health(&self) -> Result<()> {
        Ok(())
    }

    /// Phase 1: provision artifacts for the job (compile, flash, stage input
    /// into the workspace).
    fn prepare(&self, ctx: &JobContext) -> Result<Self::Prepared>;

    /// Phase 2: run the workload under measurement, gathering raw output.
    fn run(&self, ctx: &JobContext, prepared: &Self::Prepared) -> Result<Self::RawRun>;

    /// Phase 3: map raw output into the `JobMetrics` DTO plus the captured
    /// [`JobOutput`].
    fn collect(&self, ctx: &JobContext, raw: Self::RawRun) -> Result<ExecutionOutcome>;

    /// Phase 4: release per-job resources. Runs even when an earlier phase
    /// failed. Defaults to dropping `Prepared` with no extra work.
    fn teardown(&self, _ctx: &JobContext, _prepared: Self::Prepared) -> Result<()> {
        Ok(())
    }

    /// See [`ExecutionBackend::remove_workspace`]. Defaults to a plain removal.
    fn remove_workspace(&self, workspace: &Path) -> Result<()> {
        remove_workspace_with(workspace, |_| {
            anyhow::bail!("this backend cannot remove files the Runner may not delete")
        })
    }
}

impl<T: LifecycleBackend> ExecutionBackend for T {
    fn preflight(&self) -> Result<()> {
        LifecycleBackend::preflight(self)
    }

    fn describe(&self) -> BackendDescriptor {
        LifecycleBackend::describe(self)
    }

    fn host_paths(&self) -> Vec<String> {
        LifecycleBackend::host_paths(self)
    }

    fn check_request(&self, request: &JobRequest) -> Result<()> {
        LifecycleBackend::check_request(self, request)
    }

    fn health(&self) -> Result<()> {
        LifecycleBackend::health(self)
    }

    fn remove_workspace(&self, workspace: &Path) -> Result<()> {
        LifecycleBackend::remove_workspace(self, workspace)
    }

    fn execute(&self, request: &JobRequest, workspace: &Path) -> Result<ExecutionOutcome> {
        let timeout = request.timeout_secs.map_or(DEFAULT_TIMEOUT, Duration::from_secs);
        let ctx = JobContext { request, workspace, timeout };

        let prepared = self.prepare(&ctx)?;
        // run → collect; teardown runs unconditionally afterwards.
        let outcome = self.run(&ctx, &prepared).and_then(|raw| self.collect(&ctx, raw));
        if let Err(e) = self.teardown(&ctx, prepared) {
            tracing::warn!(error = format!("{e:#}"), "teardown failed");
        }
        outcome
    }
}

#[cfg(test)]
mod tests {
    use std::{cell::Cell, os::unix::fs::PermissionsExt};

    use super::*;

    /// A workspace holding a directory the current user may not delete from,
    /// as root-owned tool output is for the Runner. Returns `None` when the
    /// test runs as root, which may delete anything.
    fn locked_workspace(root: &Path) -> Option<std::path::PathBuf> {
        let ws = root.join("job");
        let locked = ws.join("tool-output");
        std::fs::create_dir_all(&locked).unwrap();
        std::fs::write(locked.join("valgrind.xml"), "x").unwrap();
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o500)).unwrap();
        let probe = locked.join("probe");
        if std::fs::write(&probe, "").is_ok() {
            std::fs::remove_file(probe).unwrap();
            return None;
        }
        Some(ws)
    }

    fn unlock(ws: &Path) {
        std::fs::set_permissions(ws.join("tool-output"), std::fs::Permissions::from_mode(0o700))
            .unwrap();
    }

    /// Verifies: none (reference Runner job-workspace clean-up, internal to the Runner)
    #[test]
    fn a_missing_or_ordinary_workspace_is_removed_without_the_fallback() {
        let dir = tempfile::tempdir().unwrap();
        let called = Cell::new(false);
        let fallback = |_: &Path| {
            called.set(true);
            Ok(())
        };
        remove_workspace_with(&dir.path().join("never-created"), fallback).unwrap();
        let ws = dir.path().join("job");
        std::fs::create_dir_all(ws.join("sub")).unwrap();
        std::fs::write(ws.join("sub/file"), "x").unwrap();
        remove_workspace_with(&ws, fallback).unwrap();
        assert!(!ws.exists());
        assert!(!called.get(), "no fallback for a directory the Runner may delete");
    }

    /// Verifies: none (reference Runner job-workspace clean-up, internal to the Runner)
    #[test]
    fn a_refused_removal_falls_back_and_then_removes_the_workspace() {
        let dir = tempfile::tempdir().unwrap();
        let Some(ws) = locked_workspace(dir.path()) else {
            return; // running as root: nothing is refused
        };
        let called = Cell::new(false);
        remove_workspace_with(&ws, |w| {
            called.set(true);
            unlock(w); // what the clean-up container achieves
            Ok(())
        })
        .unwrap();
        assert!(called.get(), "a refused removal must use the fallback");
        assert!(!ws.exists(), "the workspace must be gone afterwards");
    }

    /// Verifies: none (reference Runner job-workspace clean-up, internal to the Runner)
    #[test]
    fn a_failing_fallback_is_reported() {
        let dir = tempfile::tempdir().unwrap();
        let Some(ws) = locked_workspace(dir.path()) else {
            return; // running as root: nothing is refused
        };
        let err = remove_workspace_with(&ws, |_| anyhow::bail!("docker unavailable"))
            .expect_err("a workspace that stays must be reported");
        assert!(format!("{err:#}").contains("docker unavailable"), "{err:#}");
        unlock(&ws);
    }

    /// The startup sweep removes every leftover job workspace directory under
    /// the workspace root and leaves stray files alone (#148).
    /// Verifies: SRS-OPS-008
    #[test]
    fn the_startup_sweep_removes_stale_workspace_directories() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("job-old-1")).unwrap();
        std::fs::write(dir.path().join("job-old-1/evidence"), "x").unwrap();
        std::fs::create_dir(dir.path().join("job-old-2")).unwrap();
        std::fs::write(dir.path().join("not-a-workspace"), "keep me").unwrap();
        // The build cache is hidden Runner state, not a stale job workspace.
        std::fs::create_dir(dir.path().join(".build-cache")).unwrap();
        std::fs::write(dir.path().join(".build-cache/key"), "cached build").unwrap();

        let removed = sweep_stale_workspaces(dir.path(), |path| {
            std::fs::remove_dir_all(path).map_err(Into::into)
        });
        assert_eq!(removed, 2);
        assert!(!dir.path().join("job-old-1").exists());
        assert!(!dir.path().join("job-old-2").exists());
        assert!(dir.path().join("not-a-workspace").exists(), "a stray file is not a workspace");
        assert!(dir.path().join(".build-cache/key").exists(), "the hidden build cache is kept");

        // A failing removal is logged and does not stop the sweep of the rest.
        std::fs::create_dir(dir.path().join("job-old-3")).unwrap();
        let removed = sweep_stale_workspaces(dir.path(), |_| anyhow::bail!("docker unavailable"));
        assert_eq!(removed, 0);
        assert!(dir.path().join("job-old-3").exists());
    }
}
