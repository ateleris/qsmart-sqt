// SPDX-FileCopyrightText: 2026 Ateleris GmbH
// SPDX-License-Identifier: ESA-PL-permissive-2.4

//! The default backend: builds the binary when configured, runs it and the
//! measurement tools in Docker containers and assembles the job metrics.

use std::{
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

use anyhow::{Context, Result};
use sqt_types::{HardwareInfo, Instrumentation, JobRequest};

use super::{
    BackendDescriptor, BuildFailed, ExecutionOutcome, JobContext, LifecycleBackend, TimedOut,
};
use crate::{
    collectors::{self, Collected, Evidence},
    config::{BinaryConfig, BuildConfig, ToolConfig},
    docker::{self, DockerRun, Mount, shell_quote},
    tools::{
        analysis_cache::{self, AnalysisCache, FileKeyCache},
        asan, build_cache, output_capture, repetition, run_binary,
    },
};

/// Default job executor: compiles (when configured) and runs workloads in
/// Docker containers, then collects metrics via the configured tool chain.
///
/// # Customisation
///
/// Fork `sqt-runner` and replace `DockerExecutor` with your own
/// [`LifecycleBackend`] implementation in `main.rs` to integrate a different
/// ML-L framework, compiler, or target architecture. Implementing
/// `LifecycleBackend` yields an [`super::ExecutionBackend`] via the blanket
/// impl, so `main.rs` can store it as `Arc<dyn ExecutionBackend>` unchanged.
pub struct DockerExecutor {
    binary_config: BinaryConfig,
    build_config: Option<BuildConfig>,
    tool_config: ToolConfig,
    /// Largest inline job input the Runner accepts, in decoded bytes
    /// (`job_input.max_bytes`, declared as `max_input_bytes` in
    /// `GET /api/v1/version`, #58).
    max_input_bytes: u64,
    hardware: HardwareInfo,
    target_id: String,
    toolchain_versions: std::collections::HashMap<String, String>,
    /// `static.warnings` per binary: analysed once, reused by every job (#105).
    static_cache: AnalysisCache<i64>,
    /// `SonarQube`'s `(critical, major)` counts per binary (#105).
    sonar_cache: AnalysisCache<(i64, i64)>,
    /// Last Docker readiness check of `/health`, with the time it ran (#148).
    health_cache: std::sync::Mutex<Option<(Instant, std::result::Result<(), String>)>>,
    /// File content hashes remembered per `(path, size, mtime)`, so neither a
    /// binary nor an unchanged source is re-read every job (#149).
    file_keys: FileKeyCache,
}

/// How long `/health` reuses a Docker readiness check before asking the
/// daemon again (#148).
const HEALTH_CHECK_TTL: Duration = Duration::from_secs(10);

/// How long the `/health` Docker check may take before Docker counts as
/// unreachable (#148).
const HEALTH_CHECK_TIMEOUT: Duration = Duration::from_secs(3);

/// Per-job state produced by `prepare` and consumed by the `run`/`teardown`
/// phases. Exposed as `<DockerExecutor as LifecycleBackend>::Prepared`.
pub struct Prepared {
    /// Binary config with `path` resolved to the actual executable (the
    /// pre-built binary, or the freshly compiled one in build mode).
    binary_config: BinaryConfig,
    /// Path of the file inside the job workspace that holds the job's decoded
    /// inline input, if it has one. The container sees the same path (the
    /// workspace is bind-mounted at the same path and the input directory is
    /// mounted read-only).
    input: Option<String>,
}

/// Raw measurements gathered by `run`, mapped into `JobMetrics` by `collect`.
/// Keeping the IO (`run`) separate from the pure mapping (`collect`) makes the
/// latter trivially testable. Exposed as
/// `<DockerExecutor as LifecycleBackend>::RawRun`.
pub struct RawRun {
    /// Values and evidence returned by the registered collectors that ran.
    collected: Vec<Collected>,
    /// Tools that could not measure, with the reason their metrics are `null`.
    tool_errors: Vec<sqt_types::ToolError>,
}

impl DockerExecutor {
    /// A backend for the configured binary, build, tools and target description.
    pub fn new(
        binary_config: BinaryConfig,
        build_config: Option<BuildConfig>,
        tool_config: ToolConfig,
        hardware: HardwareInfo,
        target_id: String,
        toolchain_versions: std::collections::HashMap<String, String>,
    ) -> Self {
        Self {
            binary_config,
            build_config,
            tool_config,
            max_input_bytes: crate::config::JobInputConfig::default().max_bytes,
            hardware,
            target_id,
            toolchain_versions,
            static_cache: AnalysisCache::default(),
            sonar_cache: AnalysisCache::default(),
            health_cache: std::sync::Mutex::new(None),
            file_keys: FileKeyCache::default(),
        }
    }

    /// Set the largest inline job input this backend accepts, in decoded
    /// bytes (`job_input.max_bytes`, #58).
    pub fn with_max_input_bytes(mut self, max_input_bytes: u64) -> Self {
        self.max_input_bytes = max_input_bytes;
        self
    }

    /// The file whose directory static analysis checks, and whose content
    /// keys the per-binary analyses: the main program's source in build mode,
    /// else the pre-built binary (its directory holds the sources).
    fn analysed_file(&self) -> &str {
        self.build_config.as_ref().map_or(&self.binary_config.path, |b| &b.source)
    }

    /// What this Runner can provide for the instrumentations.
    fn tools(&self) -> RunnerTools {
        RunnerTools {
            build_mode: self.build_config.is_some(),
            valgrind: self.tool_config.valgrind_image.is_some(),
            coverage: self.tool_config.coverage_image.is_some(),
        }
    }

    /// Compile the main program source against the ML-L engine shared library.
    ///
    /// Produces `<workspace>/binary` and copies the engine `.so` into
    /// `<workspace>/` so that `LD_LIBRARY_PATH=<workspace>` is sufficient for
    /// the binary to find it at runtime.
    fn compile(&self, request: &JobRequest, workspace: &Path) -> Result<PathBuf> {
        let build = self.build_config.as_ref().expect("compile called without build_config");

        let source_path = Path::new(&build.source);
        let source_dir = source_path.parent().unwrap_or(Path::new("/"));
        let engine_lib_path = Path::new(&build.engine_lib);
        let engine_lib_dir = engine_lib_path.parent().unwrap_or(Path::new("/"));
        let output = workspace.join("binary");

        let flags = instrumentation_flags(&request.instrumentation);

        // Build the compiler invocation - every argument is individually
        // shell-quoted so paths or flags containing spaces or special
        // characters are handled safely.
        let mut compile_args: Vec<String> = vec![shell_quote(&build.compiler)];
        compile_args.extend(flags.iter().map(|s| shell_quote(s)));
        compile_args.extend(build.extra_flags.iter().map(|s| shell_quote(s)));
        for inc in &build.include_dirs {
            compile_args.push(format!("-I{}", shell_quote(inc)));
        }
        compile_args.extend([
            "-o".to_string(),
            shell_quote(&output.display().to_string()),
            shell_quote(&build.source),
            shell_quote(&build.engine_lib),
        ]);

        // Compile then copy engine lib into workspace so it is reachable at
        // runtime via LD_LIBRARY_PATH=<workspace>.
        let shell_cmd = format!(
            "{} && cp {} {}",
            compile_args.join(" "),
            shell_quote(&build.engine_lib),
            shell_quote(&workspace.display().to_string()),
        );

        let compile_timeout = Duration::from_secs(build.compile_timeout_secs.unwrap_or(300));

        // Collect the volume mounts: the sources and include directories are
        // the host's and mounted read-only; only the job workspace is writable
        // (#145). `docker_args` merges a path mounted twice.
        let volumes: Vec<Mount> = vec![
            Mount::read_only(source_dir),
            Mount::read_only(engine_lib_dir),
            Mount::writable(workspace),
        ]
        .into_iter()
        .chain(build.include_dirs.iter().map(|inc| Mount::read_only(Path::new(inc))))
        .collect();

        let spec = DockerRun {
            image: build.image.clone(),
            command: vec!["sh".into(), "-c".into(), shell_cmd],
            volumes,
            working_dir: Some(source_dir.display().to_string()),
            timeout: compile_timeout,
            env: vec![],
            ulimit_nofile: None,
        };

        let out =
            docker::run_container(&spec).map_err(|e| classify_compile_error(e, compile_timeout))?;
        if out.exit_code != 0 {
            return Err(BuildFailed(format!(
                "compilation failed (exit {}): {}",
                out.exit_code,
                String::from_utf8_lossy(&out.stderr)
            ))
            .into());
        }

        Ok(output)
    }
}

/// Turn a failed compile container into the job error (#149): a compile
/// that outlasts `compile_timeout_secs` is a build failure of the binary under
/// test (`EXECUTION_ERROR`), every other docker failure keeps its own kind
/// (`INFRASTRUCTURE_ERROR`, `OutputLimitExceeded`, `Cancelled`).
fn classify_compile_error(error: anyhow::Error, compile_timeout: Duration) -> anyhow::Error {
    if super::is_container_timeout(&error) {
        BuildFailed(format!("compilation timed out after {}s", compile_timeout.as_secs())).into()
    } else {
        error.context("compile step: docker execution failed")
    }
}

impl LifecycleBackend for DockerExecutor {
    type Prepared = Prepared;
    type RawRun = RawRun;

    fn preflight(&self) -> Result<()> {
        tracing::info!("running Docker backend preflight checks...");

        docker::check_docker().context("Docker check failed")?;

        let images: Vec<(&str, &str)> = [
            (self.tool_config.run_image.as_deref(), "run"),
            (self.tool_config.valgrind_image.as_deref(), "valgrind"),
            (self.tool_config.coverage_image.as_deref(), "coverage"),
            (self.tool_config.static_image.as_deref(), "static_analysis"),
            (self.build_config.as_ref().map(|b| b.image.as_str()), "build"),
        ]
        .into_iter()
        .filter_map(|(img, name)| img.map(|i| (i, name)))
        .collect();

        for (image, name) in &images {
            docker::check_image(image).with_context(|| format!("{name} image check failed"))?;
            tracing::info!("{name} image OK: {image}");
        }

        // When building per-job there is no pre-built binary to probe; the
        // compile step validates the source instead.
        if self.build_config.is_none()
            && let Some(ref run_image) = self.tool_config.run_image
        {
            docker::check_binary_in_image(run_image, &self.binary_config.path)
                .context("binary check failed")?;
            tracing::info!("binary OK: {} (in {})", self.binary_config.path, run_image);
        }

        tracing::info!("Docker backend preflight passed");
        Ok(())
    }

    fn describe(&self) -> BackendDescriptor {
        BackendDescriptor {
            hardware: self.hardware.clone(),
            target_id: self.target_id.clone(),
            toolchain_versions: self.toolchain_versions.clone(),
        }
    }

    fn check_request(&self, request: &JobRequest) -> Result<()> {
        // A Runner without a run image cannot run any job: refuse it at
        // submission with 400 VALIDATION_ERROR instead of accepting a job
        // that can only fail later (#148). `/health` reports such a Runner
        // `degraded`.
        if self.tool_config.run_image.is_none() {
            anyhow::bail!(
                "no run image is configured (docker.tools.run.image): this Runner cannot run jobs"
            );
        }
        instrumentation_plan(&request.instrumentation, self.tools())?;
        // Inline input is validated at submission, so a refused job is never
        // queued: the data must decode, and its decoded size must fit the
        // Runner's `job_input.max_bytes` limit (#58).
        if let Some(input) = request.input.as_ref() {
            super::decode_input_within(input, self.max_input_bytes)?;
        }
        Ok(())
    }

    /// Backend readiness for `GET /api/v1/health` (#148): a run image must be
    /// configured and the Docker daemon must answer. The daemon is asked again
    /// once the cached answer is older than [`HEALTH_CHECK_TTL`], so a daemon
    /// that goes away (or comes back) shows up without a restart.
    fn health(&self) -> Result<()> {
        if self.tool_config.run_image.is_none() {
            anyhow::bail!(
                "no run image is configured (docker.tools.run.image): this Runner cannot run jobs"
            );
        }
        let now = Instant::now();
        {
            let cache = self.health_cache.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            if let Some((at, result)) = cache.as_ref()
                && now.saturating_duration_since(*at) < HEALTH_CHECK_TTL
            {
                return result.clone().map_err(anyhow::Error::msg);
            }
        }
        let result =
            crate::docker::check_docker_timeout(HEALTH_CHECK_TIMEOUT).map_err(|e| format!("{e:#}"));
        let mut cache = self.health_cache.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        *cache = Some((now, result.clone()));
        result.map_err(anyhow::Error::msg)
    }

    /// The host paths of the Runner's configuration, which must not appear in
    /// an error message the client sees (#145).
    fn host_paths(&self) -> Vec<String> {
        let mut paths = vec![self.binary_config.path.clone()];
        let push_dir = |paths: &mut Vec<String>, file: &str| {
            if let Some(dir) = Path::new(file).parent() {
                paths.push(dir.display().to_string());
            }
        };
        push_dir(&mut paths, &self.binary_config.path);
        if let Some(ref build) = self.build_config {
            paths.push(build.source.clone());
            push_dir(&mut paths, &build.source);
            paths.push(build.engine_lib.clone());
            push_dir(&mut paths, &build.engine_lib);
            paths.extend(build.include_dirs.iter().cloned());
        }
        paths
    }

    /// Phase 1: resolve the binary to run (compile in build mode, else use the
    /// pre-built one) and, when the request carries inline input, decode it
    /// into a file in the job workspace (#58).
    fn prepare(&self, ctx: &JobContext) -> Result<Self::Prepared> {
        let binary_config = if let Some(build) = self.build_config.as_ref() {
            let output = ctx.workspace.join("binary");
            let lib_name = Path::new(&build.engine_lib)
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("libengine.so");
            let flags = instrumentation_flags(&ctx.request.instrumentation);
            let key = match build_cache::key(&self.file_keys, build, flags) {
                Ok(key) => Some(key),
                Err(e) => {
                    tracing::warn!(
                        error = %format!("{e:#}"),
                        "cannot key the build cache, compiling uncached"
                    );
                    None
                }
            };
            let cache_root =
                ctx.workspace.parent().map(|root| root.join(build_cache::CACHE_DIR_NAME));
            let reused = match (key.as_deref(), cache_root.as_deref()) {
                (Some(key), Some(root)) => build_cache::restore(root, key, ctx.workspace, lib_name),
                _ => false,
            };
            let binary_path = if reused {
                output
            } else {
                let output = self.compile(ctx.request, ctx.workspace)?;
                if let (Some(key), Some(root)) = (key.as_deref(), cache_root.as_deref()) {
                    build_cache::store(root, key, ctx.workspace, lib_name);
                }
                output
            };
            let mut bc = self.binary_config.clone();
            bc.path = binary_path.display().to_string();
            // Ensure the engine lib (copied to workspace) is findable at runtime.
            bc.env
                .entry("LD_LIBRARY_PATH".to_string())
                .or_insert_with(|| ctx.workspace.display().to_string());
            if ctx.request.instrumentation == Instrumentation::Asan {
                // Keep running after an error and write the reports to the
                // workspace, where `run` reads them.
                bc.env.insert("ASAN_OPTIONS".to_string(), asan::options(ctx.workspace));
            }
            bc
        } else {
            self.binary_config.clone()
        };

        // Decode the inline input into a file inside the job workspace; the
        // binary receives that path (or its bytes on stdin, per input_mode).
        // Checked again here so the limit holds for a backend used without
        // the HTTP submission check.
        let input = match ctx.request.input.as_ref() {
            Some(raw) => {
                let bytes = super::decode_input_within(raw, self.max_input_bytes)?;
                let dir = ctx.workspace.join("input");
                let file = dir.join("input.bin");
                std::fs::create_dir_all(&dir).with_context(|| {
                    format!("cannot create the input directory {}", dir.display())
                })?;
                std::fs::write(&file, &bytes)
                    .with_context(|| format!("cannot write the job input {}", file.display()))?;
                Some(file.display().to_string())
            }
            None => None,
        };

        Ok(Prepared { binary_config, input })
    }

    /// Phase 2: execute the binary and run every registered collector that
    /// applies to this job, gathering their raw values. Optional collectors
    /// fail soft (warn + `null`), as their [`collectors::FailureMode`] says.
    fn run(&self, ctx: &JobContext, prepared: &Prepared) -> Result<RawRun> {
        // An instrumentation this Runner cannot provide is refused here too,
        // as before (`instrumentation_plan` is the documented one-place table);
        // the collectors that serve it come from the registry below.
        let _plan = instrumentation_plan(&ctx.request.instrumentation, self.tools())?;
        // `timeout_secs` bounds the binary's runs, warm-up included (#68);
        // each run gets what is left. The tools after them have their own
        // bound, `TOOL_TIMEOUT`. Checked arithmetic, so a huge timeout can
        // never panic on `Instant + Duration` (#146).
        let deadline = deadline_after(ctx.timeout)?;
        let cpus = cpu_count(self.hardware.cores, docker::daemon_cpu_count(), local_cpu_count());
        let analysed_file = self.analysed_file();
        let context = collectors::CollectorContext {
            request: ctx.request,
            workspace: ctx.workspace,
            job_timeout: ctx.timeout,
            binary_config: &prepared.binary_config,
            input: prepared.input.as_deref(),
            tool_config: &self.tool_config,
            build_config: self.build_config.as_ref(),
            analysed_file,
            configured_binary: &self.binary_config.path,
            cpus,
            deadline,
            static_cache: &self.static_cache,
            sonar_cache: &self.sonar_cache,
            file_keys: &self.file_keys,
        };
        let (collected, tool_errors) = collectors::run_collectors(collectors::builtin(), &context)?;
        Ok(RawRun { collected, tool_errors })
    }

    /// Phase 3: map the collectors' values into the `JobMetrics` DTO and
    /// capture the binary's stdout as the job's [`sqt_types::JobOutput`].
    /// Pure, no IO.
    /// Consumes `RawRun` by value as the terminal owner of the run's output.
    fn collect(&self, ctx: &JobContext, raw: Self::RawRun) -> Result<ExecutionOutcome> {
        let metrics = collectors::metrics_from_collected(&raw.collected)?;
        let tool_errors = raw.tool_errors;
        let mut asan_findings = None;
        let mut profile = None;
        let mut run_output = None;
        for collected in raw.collected {
            match collected.evidence {
                Some(Evidence::AsanFindings(findings)) => asan_findings = Some(findings),
                Some(Evidence::Profile(p)) => profile = Some(p),
                Some(Evidence::RunOutput { stdout, result_consistent }) => {
                    run_output = Some((stdout, result_consistent));
                }
                None => {}
            }
        }
        let (stdout, result_consistent) = run_output.unwrap_or_default();

        // The output type is the workload type's mapped semantic type
        // (contract 3.0, #53).
        let output_type = ctx.request.use_case.output_type();
        let output =
            Some(output_capture::build_job_output(output_type, &stdout, result_consistent));

        Ok(ExecutionOutcome { metrics, output, asan_findings, profile, tool_errors })
    }

    /// Tool containers run as root and leave root-owned files in the job's
    /// workspace, which the Runner, running as an ordinary user, may not
    /// delete. When a plain removal is refused, the content is deleted through
    /// a short-lived container of the configured run image (already present,
    /// nothing is pulled); the now empty directory, created by the Runner, is
    /// then removed as usual. The tool containers keep running as root, so no
    /// tool image needs to work as another user.
    fn remove_workspace(&self, workspace: &Path) -> Result<()> {
        super::remove_workspace_with(workspace, |dir| {
            let image = self
                .tool_config
                .run_image
                .as_deref()
                .context("no run image configured to clear the workspace with")?;
            let quoted = shell_quote(&dir.display().to_string());
            let spec = DockerRun {
                image: image.to_string(),
                command: vec![
                    "sh".to_string(),
                    "-c".to_string(),
                    format!("rm -rf -- {quoted}/* {quoted}/.[!.]* {quoted}/..?*"),
                ],
                volumes: vec![Mount::writable(dir)],
                working_dir: None,
                timeout: Duration::from_mins(1),
                env: vec![],
                ulimit_nofile: None,
            };
            let out = docker::run_container(&spec).context("clearing the workspace")?;
            anyhow::ensure!(out.exit_code == 0, "rm exited with code {}", out.exit_code);
            Ok(())
        })
    }

    // Phase 4 (teardown): the default no-op suffices — `docker run --rm` removes
    // containers and the workspace is owned by the caller. Other backends
    // override it to release boards, power, etc.
}

/// The `SonarQube` project key the issue counts are queried for (#149): the
/// configured key when there is one, else a stable key hashed from the source
/// path in build mode (so two projects built by the same Runner do not all
/// write to the literal `binary`), else the pre-built binary's file name.
pub(crate) fn sonar_project_key(
    configured: Option<&str>,
    build_source: Option<&str>,
    binary_path: &str,
) -> String {
    if let Some(key) = configured.map(str::trim).filter(|key| !key.is_empty()) {
        return key.to_string();
    }
    if let Some(source) = build_source {
        return format!("sqt-{}", analysis_cache::short_hash(source));
    }
    Path::new(binary_path).file_name().and_then(|n| n.to_str()).unwrap_or(binary_path).to_string()
}

/// Time left until `deadline`; zero once it has passed.
fn time_left(deadline: Instant) -> Duration {
    deadline.saturating_duration_since(Instant::now())
}

/// `Instant::now() + timeout`, without panicking when `timeout` is too large
/// for the monotonic clock (#146). Submission already refuses a `timeout_secs`
/// above the Runner's maximum; this is the last line of defence.
pub(crate) fn deadline_after(timeout: Duration) -> Result<Instant> {
    Instant::now().checked_add(timeout).ok_or_else(|| {
        anyhow::anyhow!("timeout of {}s is too large for the monotonic clock", timeout.as_secs())
    })
}

/// Run the binary `warmup_repetitions` times unmeasured, then `repetitions`
/// times measured, and combine the measured runs (`repetitions`, `mode` and
/// `warmup_repetitions` of the request).
///
/// All runs stay within the job's `deadline`; each run gets what is left of
/// it. The deadline passing, before a run or during one, ends the job with
/// [`TimedOut`], an ordinary run outcome (#68); a run that fails to execute
/// fails the whole job. Either way no figure is reported even when earlier
/// runs completed: the job asked for a number of runs, and a figure over
/// fewer would not be the one requested. Only the first
/// run's output is kept; every later one is compared with it on the spot, so
/// memory does not grow with the number of runs.
pub(crate) fn run_repeated(
    ctx: &JobContext,
    deadline: Instant,
    mut run_once: impl FnMut(Duration) -> Result<run_binary::RunBinaryOutput>,
) -> Result<repetition::Repeated> {
    let request = ctx.request;
    let warmup = request.warmup_repetitions.unwrap_or(0);
    let repetitions = request.repetitions.max(1);
    let budget = |what: &str, i: u32, of: u32| {
        let left = time_left(deadline);
        if left.is_zero() {
            return Err(anyhow::Error::new(TimedOut(format!(
                "timeout of {}s exceeded before {what} run {i} of {of}",
                ctx.timeout.as_secs()
            ))));
        }
        Ok(left)
    };
    // Only a container the time bound stopped is a timeout; a failure that
    // happens after the deadline is classified by what actually happened
    // (#149).
    let timed_out = |e: anyhow::Error, what: &str, i: u32, of: u32| {
        if super::is_container_timeout(&e) {
            anyhow::Error::new(TimedOut(format!(
                "timeout of {}s exceeded during {what} run {i} of {of}: {e:#}",
                ctx.timeout.as_secs()
            )))
        } else {
            e.context(format!("{what} run {i} of {of}"))
        }
    };
    for i in 1..=warmup {
        run_once(budget("warm-up", i, warmup)?).map_err(|e| timed_out(e, "warm-up", i, warmup))?;
    }
    let mut runs: Vec<run_binary::RunBinaryOutput> = Vec::new();
    let mut items_per_run: Vec<usize> = Vec::new();
    let mut outputs_identical = true;
    for i in 1..=repetitions {
        let mut run = run_once(budget("measured", i, repetitions)?)
            .map_err(|e| timed_out(e, "measured", i, repetitions))?;
        items_per_run.push(output_capture::output_count(&run.stdout));
        if let Some(first) = runs.first() {
            outputs_identical &= run.stdout == first.stdout;
            run.stdout = Vec::new();
        }
        runs.push(run);
    }
    Ok(repetition::combine(&runs, &request.mode, &items_per_run, outputs_identical))
}

/// The number of CPUs `cpu.avg_normalized_pct` is normalised by, in this
/// order:
///
/// 1. the configured `hardware.cores`, which the Runner also reports to the
///    client in `hardware.cores`, so the divisor and the reported count agree
///    (`hardware.cores: 0` is refused when the configuration is loaded, #147;
///    the `> 0` filter here is a guard for a directly built configuration);
/// 2. else the CPU count of the Docker daemon's host, where the tool
///    container that measured ran (`docker info`);
/// 3. else the CPUs available to the Runner process.
///
/// The Runner's own count comes last because the Runner may itself run in a
/// CPU-limited container (as in CI) while the tool containers it starts on the
/// same daemon are not limited.
pub(crate) fn cpu_count(configured: Option<u32>, daemon: Option<u32>, local: u32) -> u32 {
    configured.filter(|&c| c > 0).or(daemon.filter(|&c| c > 0)).unwrap_or(local).max(1)
}

/// The CPUs available to the Runner process; the last fallback of [`cpu_count`].
pub(crate) fn local_cpu_count() -> u32 {
    std::thread::available_parallelism().map_or(1, |n| u32::try_from(n.get()).unwrap_or(u32::MAX))
}

/// GNU time's "Percent of CPU" divided by the CPU count, so that 100 means
/// every CPU was busy for the whole run, as the contract defines
/// `cpu.avg_normalized_pct` (backlog F-M10). A raw figure above what `cpus`
/// CPUs can produce means the count is wrong; it is logged as a warning and the
/// result is capped at 100.
pub(crate) fn normalize_cpu_pct(raw_pct: Option<f64>, cpus: u32) -> Option<f64> {
    let cpus = f64::from(cpus.max(1));
    raw_pct.map(|pct| {
        if pct > cpus * 100.0 {
            tracing::warn!(
                raw_pct = pct,
                cpus,
                "CPU figure above what the host's CPUs can produce; capped at 100 %"
            );
        }
        (pct / cpus).clamp(0.0, 100.0)
    })
}

/// What this Runner has for the instrumentations.
#[derive(Debug, Clone, Copy)]
pub struct RunnerTools {
    /// It builds the binary per job, so it can build it instrumented.
    pub build_mode: bool,
    /// It has a Valgrind image.
    pub valgrind: bool,
    /// It has a coverage (lcov) image.
    pub coverage: bool,
}

/// What the reference Runner runs or reads after the timed runs, for one
/// `instrumentation` value.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InstrumentationPlan {
    /// Nothing: only the timed runs.
    TimedRuns,
    /// Run the binary under Valgrind memcheck and report `memory.leaks_bytes`.
    Valgrind,
    /// Read the `ASan` reports of the runs and report `memory.asan_errors`
    /// and `asan_findings`.
    AsanReports,
    /// Read the gprof profile of the last run and report it as `profile`.
    GprofProfile,
    /// Collect the gcov data of the runs with lcov and report `coverage.*`.
    Coverage,
}

/// The one place that maps `instrumentation` to what the reference Runner
/// runs and reports (#54). Static analysis and `SonarQube` are not
/// instrumentations of the measured binary; they run whenever their tool is
/// configured, whatever the value.
///
/// | Value | Needs | Runs | Reports beyond the timed runs |
/// |---|---|---|---|
/// | `none` | - | timed runs of the binary as built with `-O2` | - |
/// | `valgrind` | a Valgrind image | timed runs, then one run under memcheck | `memory.leaks_bytes` |
/// | `asan` | build mode (compiled with `-fsanitize=address`) | timed runs of the `ASan` binary | `memory.asan_errors`, `asan_findings` |
/// | `gprof` | build mode (compiled with `-pg`) | timed runs of the profiled binary | `profile` (of the last run) |
/// | `coverage` | build mode (compiled with `--coverage`) and a coverage image | timed runs of the gcov binary, then lcov | `coverage.*` |
///
/// # Errors
///
/// Returns an error when this Runner cannot provide the value: `asan`,
/// `gprof` or `coverage` without a build step (a pre-built binary cannot be
/// instrumented here), `valgrind` without a Valgrind image, `coverage`
/// without a coverage image. The job is then refused at submission with 400
/// `VALIDATION_ERROR`.
pub fn instrumentation_plan(
    instrumentation: &Instrumentation,
    tools: RunnerTools,
) -> Result<InstrumentationPlan> {
    match instrumentation {
        Instrumentation::None => Ok(InstrumentationPlan::TimedRuns),
        Instrumentation::Valgrind if tools.valgrind => Ok(InstrumentationPlan::Valgrind),
        Instrumentation::Valgrind => anyhow::bail!(
            "instrumentation 'valgrind' is not available: this Runner has no Valgrind image \
             (tools.valgrind.image)"
        ),
        Instrumentation::Coverage if tools.build_mode && !tools.coverage => anyhow::bail!(
            "instrumentation 'coverage' is not available: this Runner has no coverage image \
             (tools.coverage.image)"
        ),
        Instrumentation::Asan if tools.build_mode => Ok(InstrumentationPlan::AsanReports),
        Instrumentation::Gprof if tools.build_mode => Ok(InstrumentationPlan::GprofProfile),
        Instrumentation::Coverage if tools.build_mode => Ok(InstrumentationPlan::Coverage),
        Instrumentation::Asan | Instrumentation::Gprof | Instrumentation::Coverage => {
            anyhow::bail!(
                "instrumentation '{}' is not available: this Runner runs a pre-built binary and has \
             no build step to compile it with that instrumentation",
                serde_json::to_value(instrumentation)
                    .ok()
                    .and_then(|v| v.as_str().map(str::to_string))
                    .unwrap_or_default()
            )
        }
    }
}

/// Return compiler flags for the requested instrumentation mode.
fn instrumentation_flags(instrumentation: &Instrumentation) -> &'static [&'static str] {
    match instrumentation {
        Instrumentation::None => &["-O2"],
        // Recoverable, so that with `halt_on_error=0` a run reports every
        // error, not only the first; `-static-libasan` links the runtime in,
        // so the run image needs no libasan (GCC, the default compiler).
        Instrumentation::Asan => {
            &["-fsanitize=address", "-fsanitize-recover=address", "-static-libasan", "-g", "-O1"]
        }
        Instrumentation::Valgrind => &["-g", "-O1"],
        Instrumentation::Gprof => &["-pg", "-g", "-O2"],
        // gcov counts per source line; optimisation would merge lines.
        Instrumentation::Coverage => &["--coverage", "-g", "-O0"],
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::collectors::{ToolResult, instrumentation_tool};
    use sqt_types::MeasurementMode;

    /// Whether the job `err` ends is a timeout (`TIMEOUT`, status `timed_out`).
    fn is_timeout(err: &anyhow::Error) -> bool {
        super::super::job_error(err).code == sqt_types::JobErrorCode::Timeout
    }

    // --- Inline job input (#58) ---------------------------------------------

    /// A valid inline input passes the submission check, and one whose
    /// decoded bytes exceed the Runner's `max_input_bytes` is refused there
    /// with a message naming the size and the limit.
    /// Verifies: SRS-RES-003, SRS-IF-002
    #[test]
    fn check_request_refuses_an_input_over_the_size_limit() {
        let executor = DockerExecutor::new(
            make_config("/opt/bin/app", &[], crate::config::InputMode::Stdin),
            None,
            ToolConfig {
                run_image: Some("sqt-run:latest".into()),
                valgrind_image: None,
                valgrind_nofile_limit: None,
                coverage_image: None,
                sonar_url: None,
                sonar_token: None,
                sonar_connect_timeout: Duration::from_secs(5),
                sonar_request_timeout: Duration::from_secs(10),
                sonar_project_key: None,
                static_image: None,
            },
            sqt_types::HardwareInfo::default(),
            "test".into(),
            std::collections::HashMap::new(),
        )
        .with_max_input_bytes(8);

        let with_input = |input: sqt_types::JobInput| {
            let mut req = request(1, None, MeasurementMode::Latency);
            req.input = Some(input);
            req
        };
        assert!(executor.check_request(&request(1, None, MeasurementMode::Latency)).is_ok());
        assert!(
            executor
                .check_request(&with_input(sqt_types::JobInput {
                    encoding: sqt_types::InputEncoding::Utf8,
                    data: "12345678".into(),
                }))
                .is_ok(),
            "exactly the limit fits"
        );
        let utf8_err = executor
            .check_request(&with_input(sqt_types::JobInput {
                encoding: sqt_types::InputEncoding::Utf8,
                data: "123456789".into(),
            }))
            .expect_err("9 bytes over a limit of 8 must be refused");
        let message = format!("{utf8_err:#}");
        assert!(message.contains("9 bytes"), "{message}");
        assert!(message.contains("limit of 8 bytes"), "{message}");

        // The limit applies to the decoded bytes, not to the base64 string:
        // "MTIzNDU2Nzg5" is 9 bytes in 12 characters.
        let b64_err = executor
            .check_request(&with_input(sqt_types::JobInput {
                encoding: sqt_types::InputEncoding::Base64,
                data: "MTIzNDU2Nzg5".into(),
            }))
            .expect_err("decoded 9 bytes over a limit of 8");
        assert!(format!("{b64_err:#}").contains("9 bytes"), "{b64_err:#}");
        executor
            .check_request(&with_input(sqt_types::JobInput {
                encoding: sqt_types::InputEncoding::Base64,
                data: "MTIzNDU2Nzg=".into(),
            }))
            .expect("decode to 8 bytes");
        // Invalid base64 is refused at submission too.
        let err = executor
            .check_request(&with_input(sqt_types::JobInput {
                encoding: sqt_types::InputEncoding::Base64,
                data: "not base64!".into(),
            }))
            .expect_err("invalid base64");
        assert!(format!("{err:#}").contains("base64"), "{err:#}");
    }

    /// `prepare` decodes the inline input into a file inside the job
    /// workspace: UTF-8 text as it stands, base64 to its bytes. That file is
    /// what the binary receives (via stdin or the path per `input_mode`).
    /// Verifies: SRS-IF-002, SRS-RES-003
    #[test]
    fn prepare_writes_the_decoded_inline_input_into_the_workspace() {
        let executor = DockerExecutor::new(
            make_config("/opt/bin/app", &[], crate::config::InputMode::Stdin),
            None,
            ToolConfig {
                run_image: Some("sqt-run:latest".into()),
                valgrind_image: None,
                valgrind_nofile_limit: None,
                coverage_image: None,
                sonar_url: None,
                sonar_token: None,
                sonar_connect_timeout: Duration::from_secs(5),
                sonar_request_timeout: Duration::from_secs(10),
                sonar_project_key: None,
                static_image: None,
            },
            sqt_types::HardwareInfo::default(),
            "test".into(),
            std::collections::HashMap::new(),
        );
        let dir = tempfile::tempdir().unwrap();
        let workspace = dir.path();
        let mut request = request(1, None, MeasurementMode::Latency);
        request.input = Some(sqt_types::JobInput {
            encoding: sqt_types::InputEncoding::Utf8,
            data: "hello\n".into(),
        });
        let ctx = JobContext { request: &request, workspace, timeout: Duration::from_mins(1) };
        let prepared = executor.prepare(&ctx).unwrap();
        let path = prepared.input.expect("prepared input path");
        assert_eq!(
            Path::new(&path),
            workspace.join("input").join("input.bin"),
            "the input lives in the workspace"
        );
        assert_eq!(std::fs::read(&path).unwrap(), b"hello\n");

        request.input = Some(sqt_types::JobInput {
            encoding: sqt_types::InputEncoding::Base64,
            data: "AAEC/w==".into(),
        });
        let ctx = JobContext { request: &request, workspace, timeout: Duration::from_mins(1) };
        let prepared = executor.prepare(&ctx).unwrap();
        let path = prepared.input.expect("prepared input path");
        assert_eq!(std::fs::read(&path).unwrap(), [0, 1, 2, 255]);

        // No input: no file and no path.
        request.input = None;
        let ctx = JobContext { request: &request, workspace, timeout: Duration::from_mins(1) };
        assert!(executor.prepare(&ctx).unwrap().input.is_none());
    }

    /// The Runner labels a finished job's output with the output type the
    /// workload type maps to (#53).
    /// Verifies: SRS-FUNC-019, SRS-IF-001
    #[test]
    fn collect_sets_the_output_type_mapped_from_the_workload_type() {
        let executor = DockerExecutor::new(
            make_config("/opt/bin/app", &[], crate::config::InputMode::Stdin),
            None,
            ToolConfig {
                run_image: Some("sqt-run:latest".into()),
                valgrind_image: None,
                valgrind_nofile_limit: None,
                coverage_image: None,
                sonar_url: None,
                sonar_token: None,
                sonar_connect_timeout: Duration::from_secs(5),
                sonar_request_timeout: Duration::from_secs(10),
                sonar_project_key: None,
                static_image: None,
            },
            sqt_types::HardwareInfo::default(),
            "test".into(),
            std::collections::HashMap::new(),
        );
        let workspace = std::env::temp_dir();
        for use_case in [
            sqt_types::WorkloadType::ObjectDetection,
            sqt_types::WorkloadType::ImageClassification,
            sqt_types::WorkloadType::PixelSegmentation,
            sqt_types::WorkloadType::Classification,
            sqt_types::WorkloadType::Regression,
            sqt_types::WorkloadType::TimeSeriesForecasting,
        ] {
            let mut req = request(1, None, MeasurementMode::Latency);
            req.use_case = use_case.clone();
            let ctx = JobContext {
                request: &req,
                workspace: &workspace,
                timeout: Duration::from_mins(1),
            };
            let raw = RawRun {
                collected: vec![crate::collectors::Collected {
                    metrics: std::collections::BTreeMap::new(),
                    evidence: Some(Evidence::RunOutput {
                        stdout: b"[1]".to_vec(),
                        result_consistent: true,
                    }),
                }],
                tool_errors: Vec::new(),
            };
            let outcome = executor.collect(&ctx, raw).unwrap();
            let output = outcome.output.expect("a finished job has an output block");
            assert_eq!(output.output_type, use_case.output_type(), "{use_case:?}");
        }
    }

    fn make_config(
        path: &str,
        args: &[&str],
        input_mode: crate::config::InputMode,
    ) -> BinaryConfig {
        BinaryConfig {
            path: path.to_string(),
            args: args.iter().map(|s| (*s).to_string()).collect(),
            env: std::collections::HashMap::new(),
            input_mode,
        }
    }

    /// A broken tool leaves its metric null with a reason, whether the binary
    /// ran cleanly or not; it no longer fails the job with `TOOL_ERROR`
    /// (#160).
    /// Verifies: SRS-REL-002, SRS-REL-003
    #[test]
    fn a_broken_tool_is_a_null_metric_with_a_reason_not_a_job_failure() {
        let broken = || -> Result<u64> { anyhow::bail!("no leak summary") };
        let reason = match instrumentation_tool(true, "valgrind", broken()).unwrap() {
            ToolResult::Unavailable(reason) => reason,
            other @ ToolResult::Measured(_) => {
                panic!("expected an unavailable metric, got {other:?}")
            }
        };
        assert!(reason.contains("no leak summary"), "{reason}");
        assert!(matches!(
            instrumentation_tool(false, "valgrind", broken()).unwrap(),
            ToolResult::Unavailable(_)
        ));
        assert_eq!(instrumentation_tool(true, "valgrind", Ok(3)).unwrap(), ToolResult::Measured(3));
    }

    /// A tool that exceeds its own time bound reports its metric as null with
    /// a reason; it does not fail the job (contract, `timeout_secs`, #149,
    /// #160).
    /// Verifies: SRS-REL-002, SRS-REL-003
    #[test]
    fn a_tool_timeout_is_a_null_metric_with_a_reason() {
        let timed_out = || -> Result<u64> {
            Err(anyhow::Error::new(crate::docker::ContainerTimedOut {
                container: "sqt-1".into(),
                timeout: Duration::from_mins(10),
            }))
        };
        for ran_ok in [true, false] {
            match instrumentation_tool(ran_ok, "valgrind", timed_out()).unwrap() {
                ToolResult::Unavailable(reason) => {
                    assert!(reason.contains("timed out"), "{reason}");
                }
                other @ ToolResult::Measured(_) => {
                    panic!("expected an unavailable metric, got {other:?}");
                }
            }
        }
    }

    /// The `SonarQube` project key is per-project in build mode (#149): the
    /// configured key when given, else a stable hash of the source path, so
    /// two projects built by the same Runner do not both use `binary`.
    /// Verifies: SRS-FUNC-005
    #[test]
    fn sonar_project_key_is_stable_per_project() {
        assert_eq!(
            sonar_project_key(Some(" my-project "), Some("/src/a.cpp"), "/w/binary"),
            "my-project"
        );
        let a = sonar_project_key(None, Some("/src/a.cpp"), "/w/binary");
        let b = sonar_project_key(None, Some("/src/b.cpp"), "/w/binary");
        assert_ne!(a, "binary");
        assert_eq!(a, sonar_project_key(None, Some("/src/a.cpp"), "/other/binary"));
        assert_ne!(a, b, "different sources are different projects");
        assert!(a.starts_with("sqt-"), "{a}");
        // A pre-built binary keeps its own file name as project key.
        assert_eq!(sonar_project_key(None, None, "/opt/bin/my-app"), "my-app");
        // A blank configured key falls back to the derived one.
        assert_eq!(sonar_project_key(Some("  "), None, "/opt/bin/app"), "app");
    }

    fn request(repetitions: u32, warmup: Option<u32>, mode: MeasurementMode) -> JobRequest {
        JobRequest {
            use_case: sqt_types::WorkloadType::Regression,
            input: None,
            repetitions,
            instrumentation: Instrumentation::default(),
            mode,
            warmup_repetitions: warmup,
            timeout_secs: None,
            tags: None,
        }
    }

    fn fake_run(ms: f64, stdout: &str) -> run_binary::RunBinaryOutput {
        run_binary::RunBinaryOutput {
            return_code: Some(0),
            time_execution_ms: Some(ms),
            memory_peak_rss_kb: Some(1.0),
            memory_avg_rss_kb: None,
            cpu_pct: Some(50.0),
            docker_overhead_ms: None,
            stdout: stdout.as_bytes().to_vec(),
        }
    }

    /// Verifies: SRS-FUNC-005
    #[test]
    fn warm_up_runs_are_made_but_not_measured() {
        let req = request(3, Some(2), MeasurementMode::Latency);
        let workspace = std::env::temp_dir();
        let ctx =
            JobContext { request: &req, workspace: &workspace, timeout: Duration::from_mins(1) };
        // Warm-up runs take 1000 ms, measured runs 10, 20, 30 ms.
        let mut times = vec![1000.0, 1000.0, 10.0, 20.0, 30.0].into_iter();
        let mut calls = 0;
        let r = run_repeated(&ctx, deadline_after(ctx.timeout).unwrap(), |_| {
            calls += 1;
            Ok(fake_run(times.next().unwrap(), "[1]"))
        })
        .unwrap();
        assert_eq!(calls, 5, "2 warm-up and 3 measured runs");
        assert_eq!(r.time_avg_ms, Some(20.0), "warm-up times are discarded");
    }

    /// Verifies: SRS-FUNC-005
    #[test]
    fn throughput_mode_reports_items_per_second() {
        let req = request(2, None, MeasurementMode::Throughput);
        let workspace = std::env::temp_dir();
        let ctx =
            JobContext { request: &req, workspace: &workspace, timeout: Duration::from_mins(1) };
        // 2 runs of 500 ms, 3 items each: 6 items in 1 s.
        let r = run_repeated(&ctx, deadline_after(ctx.timeout).unwrap(), |_| {
            Ok(fake_run(500.0, "[1,2,3]"))
        })
        .unwrap();
        assert_eq!(r.throughput_fps, Some(6.0));
    }

    /// Verifies: SRS-PERF-004
    #[test]
    fn all_runs_share_the_job_time_budget() {
        let req = request(5, Some(1), MeasurementMode::Latency);
        let workspace = std::env::temp_dir();
        let ctx =
            JobContext { request: &req, workspace: &workspace, timeout: Duration::from_millis(50) };
        let mut budgets = Vec::new();
        let err = run_repeated(&ctx, deadline_after(ctx.timeout).unwrap(), |budget| {
            budgets.push(budget);
            std::thread::sleep(Duration::from_millis(20));
            Ok(fake_run(20.0, ""))
        })
        .expect_err("five 20 ms runs cannot fit in 50 ms");
        assert!(is_timeout(&err), "a timeout, not a failure: {err:#}");
        assert!(format!("{err:#}").contains("timeout of 0s exceeded"), "{err:#}");
        assert!(budgets.windows(2).all(|w| w[1] < w[0]), "each run gets what is left");
        assert!(budgets.len() < 6, "the job stops once the budget is spent");
    }

    /// Verifies: SRS-REL-004
    #[test]
    fn result_consistent_compares_every_measured_run() {
        let req = request(3, Some(1), MeasurementMode::Latency);
        let workspace = std::env::temp_dir();
        let ctx =
            JobContext { request: &req, workspace: &workspace, timeout: Duration::from_mins(1) };
        // The warm-up run's different output does not count.
        let mut outputs = vec!["[9]", "[1]", "[1]", "[1]"].into_iter();
        let r = run_repeated(&ctx, deadline_after(ctx.timeout).unwrap(), |_| {
            Ok(fake_run(1.0, outputs.next().unwrap()))
        })
        .unwrap();
        assert!(r.result_consistent);
        assert_eq!(r.stdout, b"[1]");

        let mut outputs = vec!["[1]", "[1]", "[2]"].into_iter();
        let req = request(3, None, MeasurementMode::Latency);
        let ctx =
            JobContext { request: &req, workspace: &workspace, timeout: Duration::from_mins(1) };
        let r = run_repeated(&ctx, deadline_after(ctx.timeout).unwrap(), |_| {
            Ok(fake_run(1.0, outputs.next().unwrap()))
        })
        .unwrap();
        assert!(!r.result_consistent, "the third run wrote a different output");
        assert_eq!(r.stdout, b"[1]", "the output reported is the first measured run's");
    }

    /// Verifies: SRS-FUNC-005
    #[test]
    fn a_failing_run_fails_the_job() {
        let req = request(3, None, MeasurementMode::Latency);
        let workspace = std::env::temp_dir();
        let ctx =
            JobContext { request: &req, workspace: &workspace, timeout: Duration::from_mins(1) };
        let mut n = 0;
        let err = run_repeated(&ctx, deadline_after(ctx.timeout).unwrap(), |_| {
            n += 1;
            if n == 2 {
                anyhow::bail!("docker failed");
            }
            Ok(fake_run(1.0, ""))
        })
        .expect_err("a run that cannot execute fails the job");
        assert!(format!("{err:#}").contains("measured run 2 of 3"), "{err:#}");
        assert!(!is_timeout(&err), "a failure, not a timeout");
    }

    /// Verifies: SRS-PERF-004
    #[test]
    fn a_run_stopped_by_the_deadline_is_a_timeout() {
        let req = request(2, None, MeasurementMode::Latency);
        let workspace = std::env::temp_dir();
        let ctx =
            JobContext { request: &req, workspace: &workspace, timeout: Duration::from_millis(30) };
        let err = run_repeated(&ctx, deadline_after(ctx.timeout).unwrap(), |budget| {
            // As run_container does: the container is killed when its budget ends.
            std::thread::sleep(budget);
            Err(anyhow::Error::new(crate::docker::ContainerTimedOut {
                container: "sqt-1".into(),
                timeout: budget,
            }))
        })
        .expect_err("the first run outlasts the timeout");
        assert!(is_timeout(&err), "{err:#}");
        assert!(format!("{err:#}").contains("during measured run 1 of 2"), "{err:#}");
    }

    /// A failure that happens only after the deadline is classified by what
    /// actually happened, not turned into a timeout (#149).
    /// Verifies: SRS-PERF-004, SRS-REL-003
    #[test]
    fn a_failure_after_the_deadline_is_not_a_timeout() {
        let req = request(2, None, MeasurementMode::Latency);
        let workspace = std::env::temp_dir();
        let ctx =
            JobContext { request: &req, workspace: &workspace, timeout: Duration::from_millis(10) };
        let err = run_repeated(&ctx, deadline_after(ctx.timeout).unwrap(), |_| {
            std::thread::sleep(Duration::from_millis(20));
            anyhow::bail!("docker run failed: no such image")
        })
        .expect_err("the run fails");
        assert!(!is_timeout(&err), "not a timeout: {err:#}");
        assert!(format!("{err:#}").contains("no such image"), "{err:#}");
    }

    /// Throughput counts the items of every measured run, not the first
    /// run's count scaled to all runs (#149).
    /// Verifies: SRS-FUNC-005
    #[test]
    fn throughput_uses_every_measured_runs_item_count() {
        let req = request(2, None, MeasurementMode::Throughput);
        let workspace = std::env::temp_dir();
        let ctx =
            JobContext { request: &req, workspace: &workspace, timeout: Duration::from_mins(1) };
        let mut outputs = vec!["[1,2]", "[1,2,3,4]"].into_iter();
        let r = run_repeated(&ctx, deadline_after(ctx.timeout).unwrap(), |_| {
            Ok(fake_run(500.0, outputs.next().unwrap()))
        })
        .unwrap();
        // 2 + 4 items in 500 + 500 ms.
        assert_eq!(r.throughput_fps, Some(6.0));
    }

    /// Verifies: SRS-FUNC-005
    #[test]
    fn each_instrumentation_runs_and_reads_only_its_own_tool() {
        use InstrumentationPlan as P;
        let all = |build_mode| RunnerTools { build_mode, valgrind: true, coverage: true };
        let plan = |i, tools| instrumentation_plan(&i, tools).ok();
        for build in [false, true] {
            assert_eq!(plan(Instrumentation::None, all(build)), Some(P::TimedRuns), "{build}");
            assert_eq!(plan(Instrumentation::Valgrind, all(build)), Some(P::Valgrind), "{build}");
        }
        assert_eq!(plan(Instrumentation::Asan, all(true)), Some(P::AsanReports));
        assert_eq!(plan(Instrumentation::Gprof, all(true)), Some(P::GprofProfile));
        assert_eq!(plan(Instrumentation::Coverage, all(true)), Some(P::Coverage));
    }

    /// Verifies: SRS-FUNC-005
    #[test]
    fn instrumentation_this_runner_cannot_provide_is_refused() {
        let all = RunnerTools { build_mode: true, valgrind: true, coverage: true };
        let err = |i, tools| format!("{:#}", instrumentation_plan(&i, tools).expect_err("refused"));
        let prebuilt = RunnerTools { build_mode: false, ..all };
        assert!(
            err(Instrumentation::Valgrind, RunnerTools { valgrind: false, ..all })
                .contains("no Valgrind image")
        );
        assert!(err(Instrumentation::Asan, prebuilt).contains("'asan'"));
        assert!(err(Instrumentation::Gprof, prebuilt).contains("'gprof'"));
        assert!(err(Instrumentation::Coverage, prebuilt).contains("'coverage'"));
        assert!(
            err(Instrumentation::Coverage, RunnerTools { coverage: false, ..all })
                .contains("no coverage image")
        );
    }

    /// Verifies: SRS-FUNC-005
    #[test]
    fn cpu_percentage_is_divided_by_the_core_count() {
        // GNU time reports 350 % for a run that kept 3.5 of 4 cores busy.
        assert_eq!(normalize_cpu_pct(Some(350.0), 4), Some(87.5));
        assert_eq!(normalize_cpu_pct(Some(50.0), 1), Some(50.0));
        assert_eq!(normalize_cpu_pct(None, 4), None);
    }

    /// Verifies: SRS-FUNC-005
    #[test]
    fn cpu_percentage_stays_within_0_and_100() {
        assert_eq!(normalize_cpu_pct(Some(900.0), 4), Some(100.0));
        assert_eq!(normalize_cpu_pct(Some(-1.0), 4), Some(0.0));
        assert_eq!(normalize_cpu_pct(Some(80.0), 0), Some(80.0));
    }

    /// Verifies: SRS-FUNC-005
    #[test]
    fn cpu_count_prefers_configured_then_docker_host_then_local() {
        assert_eq!(cpu_count(Some(4), Some(16), 2), 4, "the configured count is reported too");
        assert_eq!(cpu_count(None, Some(16), 2), 16, "the Docker host measured");
        // A configured 0 never reaches here (it is refused at load, #147); the
        // guard still treats it as "no configured count".
        assert_eq!(cpu_count(Some(0), Some(16), 2), 16, "a zero configuration is ignored");
        assert_eq!(cpu_count(None, None, 2), 2);
        assert_eq!(cpu_count(None, Some(0), 0), 1);
        assert!(local_cpu_count() >= 1);
    }

    /// A timeout too large for the monotonic clock is an error, never a panic
    /// on `Instant + Duration` (#146).
    /// Verifies: SRS-RES-003
    #[test]
    fn a_huge_timeout_is_an_error_not_a_panic() {
        let err = deadline_after(Duration::from_secs(u64::MAX)).expect_err("too large");
        assert!(format!("{err:#}").contains("too large"), "{err:#}");
        assert!(deadline_after(Duration::from_mins(1)).is_ok());
    }

    // --- Lifecycle: cancel propagation, health, missing run image (#148) ----

    /// A cancel is never swallowed by the soft-fail path of an instrumentation
    /// tool after a failed primary run (#148): the error stays `Cancelled` so
    /// the job ends `cancelled`.
    /// Verifies: SRS-OPS-008
    #[test]
    fn a_cancel_in_an_instrumentation_tool_after_a_failed_run_is_not_swallowed() {
        let cancelled: Result<u64> = Err(crate::docker::Cancelled.into());
        let err = instrumentation_tool(false, "valgrind", cancelled)
            .expect_err("a cancelled tool must not be turned into a missing figure");
        assert!(
            super::super::job_error(&err).code == sqt_types::JobErrorCode::Cancelled,
            "{err:#}"
        );
        // Without a cancel, a tool failing after a failed run leaves a null
        // metric with its reason.
        let broken = || -> Result<u64> { anyhow::bail!("no leak summary") };
        assert!(matches!(
            instrumentation_tool(false, "valgrind", broken()).unwrap(),
            ToolResult::Unavailable(_)
        ));
    }

    /// A Runner without a run image refuses jobs at submission with
    /// `VALIDATION_ERROR` and reports itself not ready on `/health` (#148).
    /// Verifies: SRS-REL-003, SRS-OPS-008
    #[test]
    fn a_missing_run_image_refuses_jobs_and_reports_not_ready() {
        let executor = DockerExecutor::new(
            make_config("/opt/bin/app", &[], crate::config::InputMode::Stdin),
            None,
            ToolConfig {
                run_image: None,
                valgrind_image: None,
                valgrind_nofile_limit: None,
                coverage_image: None,
                sonar_url: None,
                sonar_token: None,
                sonar_connect_timeout: Duration::from_secs(5),
                sonar_request_timeout: Duration::from_secs(10),
                sonar_project_key: None,
                static_image: None,
            },
            sqt_types::HardwareInfo::default(),
            "test".into(),
            std::collections::HashMap::new(),
        );
        let err = executor
            .check_request(&request(1, None, MeasurementMode::Latency))
            .expect_err("no run image: no job can run");
        assert!(format!("{err:#}").contains("no run image"), "{err:#}");
        let err = LifecycleBackend::health(&executor).expect_err("not ready without a run image");
        assert!(format!("{err:#}").contains("no run image"), "{err:#}");
    }
    /// A compile that outlasts `compile_timeout_secs` fails the job with
    /// `EXECUTION_ERROR`, not `INFRASTRUCTURE_ERROR` (#149).
    /// Verifies: SRS-FUNC-005, SRS-REL-003
    #[test]
    fn a_compile_timeout_is_an_execution_error() {
        let timeout_error = anyhow::Error::new(crate::docker::ContainerTimedOut {
            container: "sqt-1".into(),
            timeout: Duration::from_mins(5),
        });
        let err = classify_compile_error(timeout_error, Duration::from_mins(5));
        let job_error = super::super::job_error(&err);
        assert_eq!(job_error.code, sqt_types::JobErrorCode::ExecutionError, "{job_error:?}");
        assert!(job_error.message.contains("timed out"), "{}", job_error.message);
        // A compile that simply failed is still an execution error too, while
        // an unrelated infrastructure failure keeps its own code.
        let failed = anyhow::Error::new(BuildFailed("compilation failed (exit 1)".into()));
        assert_eq!(super::super::job_error(&failed).code, sqt_types::JobErrorCode::ExecutionError);
        let infra =
            classify_compile_error(anyhow::anyhow!("daemon unreachable"), Duration::from_mins(5));
        assert_eq!(
            super::super::job_error(&infra).code,
            sqt_types::JobErrorCode::InfrastructureError
        );
    }
}
