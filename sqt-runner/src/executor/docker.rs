// SPDX-FileCopyrightText: 2026 Ateleris GmbH
// SPDX-License-Identifier: ESA-PL-permissive-2.4

//! The default backend: builds the binary when configured, runs it and the
//! measurement tools in Docker containers and assembles the job metrics.

use std::{
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

use anyhow::{Context, Result};
use sqt_types::{AsanFinding, HardwareInfo, Instrumentation, JobMetrics, JobRequest, Profile};

use super::{
    BackendDescriptor, BuildFailed, ExecutionOutcome, JobContext, LifecycleBackend, TimedOut,
    ToolFailed,
};
use crate::{
    config::{BinaryConfig, BuildConfig, ToolConfig},
    docker::{self, DockerRun, shell_quote},
    tools::{
        analysis_cache::{self, AnalysisCache},
        asan, binary_size, coverage, gprof, output_capture, repetition, run_binary, sonarqube,
        static_analysis, valgrind,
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
    hardware: HardwareInfo,
    target_id: String,
    toolchain_versions: std::collections::HashMap<String, String>,
    /// `static.warnings` per binary: analysed once, reused by every job (#105).
    static_cache: AnalysisCache<i64>,
    /// `SonarQube`'s `(critical, major)` counts per binary (#105).
    sonar_cache: AnalysisCache<(i64, i64)>,
}

/// Bound on each measurement tool: Valgrind, coverage, the `ASan` reports,
/// gprof and static analysis. A job's `timeout_secs` bounds only the
/// binary's runs (#68), so that a slow tool cannot make the ML-L look too
/// slow; static analysis runs once per binary anyway (#105).
const TOOL_TIMEOUT: Duration = Duration::from_mins(10);

/// Per-job state produced by `prepare` and consumed by the `run`/`teardown`
/// phases. Exposed as `<DockerExecutor as LifecycleBackend>::Prepared`.
pub struct Prepared {
    /// Binary config with `path` resolved to the actual executable (the
    /// pre-built binary, or the freshly compiled one in build mode).
    binary_config: BinaryConfig,
    /// Resolved input path for this job, if any.
    input: Option<String>,
}

/// Raw measurements gathered by `run`, mapped into `JobMetrics` by `collect`.
/// Keeping the IO (`run`) separate from the pure mapping (`collect`) makes the
/// latter trivially testable. Exposed as
/// `<DockerExecutor as LifecycleBackend>::RawRun`.
pub struct RawRun {
    /// The binary's measured runs, combined.
    primary: repetition::Repeated,
    leaks_bytes: Option<i64>,
    coverage: Option<coverage::Coverage>,
    binary_size_kb: Option<f64>,
    /// `(critical, major)` issue counts from `SonarQube`, if queried.
    sonar_issues: Option<(i64, i64)>,
    static_warnings: Option<i64>,
    /// The distinct `ASan` errors, for an `asan` job whose reports were read.
    asan_findings: Option<Vec<AsanFinding>>,
    /// The gprof profile of a `gprof` job.
    profile: Option<Profile>,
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
            hardware,
            target_id,
            toolchain_versions,
            static_cache: AnalysisCache::default(),
            sonar_cache: AnalysisCache::default(),
        }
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

        // Collect unique volume mounts
        let mut volumes: Vec<(PathBuf, String)> = vec![
            docker::identity_mount(source_dir),
            docker::identity_mount(engine_lib_dir),
            docker::identity_mount(workspace),
        ];
        for inc in &build.include_dirs {
            let inc_path = Path::new(inc);
            volumes.push(docker::identity_mount(inc_path));
        }
        dedup_volumes(&mut volumes);

        let spec = DockerRun {
            image: build.image.clone(),
            command: vec!["sh".into(), "-c".into(), shell_cmd],
            volumes,
            working_dir: Some(source_dir.display().to_string()),
            timeout: compile_timeout,
            env: vec![],
        };

        let out = docker::run_container(&spec).context("compile step: docker execution failed")?;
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
        instrumentation_plan(&request.instrumentation, self.tools()).map(|_| ())
    }

    /// Phase 1: resolve the binary to run (compile in build mode, else use the
    /// pre-built one) and the input path for this job.
    fn prepare(&self, ctx: &JobContext) -> Result<Self::Prepared> {
        let binary_config = if self.build_config.is_some() {
            let binary_path = self.compile(ctx.request, ctx.workspace)?;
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

        let input = ctx.request.input.as_ref().and_then(|v| v.as_str()).map(str::to_string);

        Ok(Prepared { binary_config, input })
    }

    /// Phase 2: execute the binary and run every configured analysis tool,
    /// gathering their raw results. Optional tools fail soft (warn + `None`).
    //
    // A flat sequence of independent tool invocations; splitting it would only
    // scatter the soft-fail handling without aiding readability.
    #[expect(
        clippy::too_many_lines,
        reason = "one step per metric collector, run in sequence against the same container set-up"
    )]
    fn run(&self, ctx: &JobContext, prepared: &Prepared) -> Result<RawRun> {
        let config = &self.tool_config;
        let binary_config = &prepared.binary_config;
        let input = prepared.input.as_deref();
        let workspace = ctx.workspace;
        // `timeout_secs` bounds the binary's runs, warm-up included (#68);
        // each run gets what is left. The tools after them have their own
        // bound, `TOOL_TIMEOUT`.
        let deadline = Instant::now() + ctx.timeout;

        // --- Execution metrics -----------------------------------------------
        let run_image = config
            .run_image
            .as_deref()
            .ok_or_else(|| anyhow::anyhow!("no run image configured (tools.run.image)"))?;

        tracing::info!(
            binary = %binary_config.path,
            input = ?input,
            image = %run_image,
            "running binary"
        );
        let primary = run_repeated(ctx, deadline, |budget| {
            run_binary::collect(run_image, binary_config, input, workspace, budget)
        })?;
        tracing::info!(
            return_code = ?primary.return_code,
            time_avg_ms = ?primary.time_avg_ms,
            peak_rss_kb = ?primary.memory_peak_rss_kb,
            cpu_pct = ?primary.cpu_pct,
            result_consistent = primary.result_consistent,
            "run_binary complete"
        );

        // --- The instrumentation's own tool, only when the job asks for it ---
        // It fails the job (TOOL_ERROR) when it fails after the binary ran
        // successfully; the job was asked for its figure (#65).
        let plan = instrumentation_plan(&ctx.request.instrumentation, self.tools())?;
        let ran_ok = primary.return_code == Some(0);
        let leaks_bytes = if plan == InstrumentationPlan::Valgrind
            && let Some(ref image) = config.valgrind_image
        {
            tracing::info!(image = %image, "running valgrind");
            instrumentation_tool(
                ran_ok,
                "valgrind",
                valgrind::collect(image, binary_config, workspace, TOOL_TIMEOUT),
            )?
            .map(|leaks| {
                tracing::info!(leaked_bytes = leaks, "valgrind complete");
                #[expect(
                    clippy::cast_possible_truncation,
                    reason = "leaked bytes are a whole number parsed from valgrind output"
                )]
                let leaks = leaks as i64;
                leaks
            })
        } else {
            None
        };

        // --- ASan reports and gprof profile, for those instrumentations ------
        let asan_findings = if plan == InstrumentationPlan::AsanReports {
            instrumentation_tool(ran_ok, "asan", asan::collect(run_image, workspace, TOOL_TIMEOUT))?
                .inspect(|findings| tracing::info!(errors = findings.len(), "ASan reports read"))
        } else {
            None
        };
        let profile = if plan == InstrumentationPlan::GprofProfile
            && let Some(ref build) = self.build_config
        {
            tracing::info!(image = %build.image, "reading the gprof profile");
            instrumentation_tool(
                ran_ok,
                "gprof",
                gprof::collect(&build.image, &binary_config.path, workspace, TOOL_TIMEOUT),
            )?
        } else {
            None
        };

        // --- Coverage of the gcov-built binary --------------------------------
        let coverage = if plan == InstrumentationPlan::Coverage
            && let Some(ref image) = config.coverage_image
        {
            tracing::info!(image = %image, "running lcov coverage");
            instrumentation_tool(
                ran_ok,
                "lcov",
                coverage::collect(
                    image,
                    &binary_config.path,
                    self.build_config.as_ref().and_then(|b| Path::new(&b.source).parent()),
                    workspace,
                    TOOL_TIMEOUT,
                ),
            )?
            .inspect(|c| tracing::info!(line_pct = c.line_pct, "coverage complete"))
        } else {
            None
        };

        // --- Binary size (no Docker needed) ----------------------------------
        tracing::info!(binary = %binary_config.path, "collecting binary size");
        let binary_size_kb = match binary_size::collect(&binary_config.path) {
            Ok(size_kb) => {
                tracing::info!(size_kb, "binary_size complete");
                Some(size_kb)
            }
            Err(e) => {
                tracing::warn!("binary_size failed: {e:#}");
                None
            }
        };

        // --- Per-binary analyses: once per binary, then reused (#105) -------
        let analysed_file = self.analysed_file();
        let analysis_key = match analysis_cache::file_key(Path::new(analysed_file)) {
            Ok(key) => Some(key),
            Err(e) => {
                tracing::warn!("cannot key the per-binary analyses, running them uncached: {e:#}");
                None
            }
        };

        // --- Optional: SonarQube ---------------------------------------------
        let sonar_issues =
            if let (Some(url), Some(token)) = (&config.sonar_url, &config.sonar_token) {
                let project_key = Path::new(&binary_config.path)
                    .file_name()
                    .and_then(|n| n.to_str())
                    .unwrap_or(&binary_config.path);

                match self.sonar_cache.get_or_run(analysis_key.as_deref(), || {
                    tracing::info!(url = %url, project_key = %project_key, "querying sonarqube");
                    sonarqube::collect(url, token, project_key)
                }) {
                    Ok((critical, major)) => {
                        tracing::info!(critical, major, "sonarqube complete");
                        Some((critical, major))
                    }
                    Err(e) => {
                        tracing::warn!("sonarqube failed, skipping static metrics: {e:#}");
                        None
                    }
                }
            } else {
                None
            };

        // --- Optional: static analysis ---------------------------------------
        let static_warnings = if let Some(ref image) = config.static_image {
            match self.static_cache.get_or_run(analysis_key.as_deref(), || {
                tracing::info!(image = %image, file = %analysed_file, "running static analysis");
                static_analysis::collect(image, analysed_file, workspace, TOOL_TIMEOUT)
            }) {
                Ok(warnings) => {
                    tracing::info!(warnings, "static_analysis complete");
                    Some(warnings)
                }
                Err(e) => {
                    tracing::warn!("static analysis failed: {e:#}");
                    None
                }
            }
        } else {
            None
        };

        Ok(RawRun {
            primary,
            leaks_bytes,
            coverage,
            binary_size_kb,
            sonar_issues,
            static_warnings,
            asan_findings,
            profile,
        })
    }

    /// Phase 3: map raw measurements into the `JobMetrics` DTO and capture the
    /// binary's stdout as the job's [`sqt_types::JobOutput`]. Pure, no IO.
    /// Consumes `RawRun` by value as the terminal owner of the run's output.
    fn collect(&self, ctx: &JobContext, raw: Self::RawRun) -> Result<ExecutionOutcome> {
        let (static_critical_issues, static_major_issues) = match raw.sonar_issues {
            Some((critical, major)) => (Some(critical), Some(major)),
            None => (None, None),
        };

        // Label the output with the workload's wire name (e.g. "regression").
        let output_type = serde_json::to_value(&ctx.request.use_case)
            .ok()
            .and_then(|v| v.as_str().map(str::to_string))
            .unwrap_or_else(|| "output".to_string());
        let output = Some(output_capture::build_job_output(
            &output_type,
            &raw.primary.stdout,
            raw.primary.result_consistent,
        ));
        let metrics = JobMetrics {
            return_code: raw.primary.return_code,
            time_avg_ms: raw.primary.time_avg_ms,
            time_latency_p50_ms: raw.primary.latency_p50_ms,
            time_latency_p95_ms: raw.primary.latency_p95_ms,
            time_latency_p99_ms: raw.primary.latency_p99_ms,
            time_throughput_fps: raw.primary.throughput_fps,
            memory_peak_rss_kb: raw.primary.memory_peak_rss_kb,
            memory_avg_rss_kb: raw.primary.memory_avg_rss_kb,
            cpu_avg_normalized_pct: normalize_cpu_pct(
                raw.primary.cpu_pct,
                cpu_count(self.hardware.cores, docker::daemon_cpu_count(), local_cpu_count()),
            ),
            memory_leaks_bytes: raw.leaks_bytes,
            memory_asan_errors: raw
                .asan_findings
                .as_ref()
                .map(|f| i64::try_from(f.len()).unwrap_or(i64::MAX)),
            coverage_line_pct: raw.coverage.map(|c| c.line_pct),
            coverage_lines_covered: raw.coverage.map(|c| c.lines_covered),
            coverage_lines_total: raw.coverage.map(|c| c.lines_total),
            coverage_function_pct: raw.coverage.and_then(|c| c.function_pct),
            coverage_branch_pct: raw.coverage.and_then(|c| c.branch_pct),
            binary_size_kb: raw.binary_size_kb,
            harness_docker_overhead_ms: raw.primary.docker_overhead_ms,
            static_critical_issues,
            static_major_issues,
            static_warnings: raw.static_warnings,
            ..Default::default()
        };

        Ok(ExecutionOutcome {
            metrics,
            output,
            asan_findings: raw.asan_findings,
            profile: raw.profile,
        })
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
                volumes: vec![docker::identity_mount(dir)],
                working_dir: None,
                timeout: Duration::from_mins(1),
                env: vec![],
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

/// The result of the job's instrumentation tool. After a successful run of
/// the binary its failure fails the job as [`ToolFailed`]: the job was asked
/// for that figure and nothing explains its absence (#65). After a failed
/// run the binary may well have left nothing to read, so the figure is just
/// missing and the job reports the run's `return_code`.
fn instrumentation_tool<T>(
    ran_ok: bool,
    tool: &'static str,
    result: Result<T>,
) -> Result<Option<T>> {
    match result {
        Ok(value) => Ok(Some(value)),
        Err(e) if ran_ok => Err(ToolFailed { tool, message: format!("{e:#}") }.into()),
        Err(e) => {
            tracing::warn!("{tool} failed after a failed run, the job reports no figure: {e:#}");
            Ok(None)
        }
    }
}

/// Time left until `deadline`; zero once it has passed.
fn time_left(deadline: Instant) -> Duration {
    deadline.saturating_duration_since(Instant::now())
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
fn run_repeated(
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
    // A run that fails once the deadline has passed was stopped by it.
    let timed_out = |e: anyhow::Error, what: &str, i: u32, of: u32| {
        if time_left(deadline).is_zero() {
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
    let mut outputs_identical = true;
    for i in 1..=repetitions {
        let mut run = run_once(budget("measured", i, repetitions)?)
            .map_err(|e| timed_out(e, "measured", i, repetitions))?;
        if let Some(first) = runs.first() {
            outputs_identical &= run.stdout == first.stdout;
            run.stdout = Vec::new();
        }
        runs.push(run);
    }
    let items = runs.first().map_or(1, |r| output_capture::output_count(&r.stdout));
    Ok(repetition::combine(&runs, &request.mode, items, outputs_identical))
}

/// The number of CPUs `cpu.avg_normalized_pct` is normalised by, in this
/// order:
///
/// 1. the configured `hardware.cores`, which the Runner also reports to the
///    client in `hardware.cores`, so the divisor and the reported count agree;
/// 2. else the CPU count of the Docker daemon's host, where the tool
///    container that measured ran (`docker info`);
/// 3. else the CPUs available to the Runner process.
///
/// The Runner's own count comes last because the Runner may itself run in a
/// CPU-limited container (as in CI) while the tool containers it starts on the
/// same daemon are not limited.
fn cpu_count(configured: Option<u32>, daemon: Option<u32>, local: u32) -> u32 {
    configured.filter(|&c| c > 0).or(daemon.filter(|&c| c > 0)).unwrap_or(local).max(1)
}

/// The CPUs available to the Runner process; the last fallback of [`cpu_count`].
fn local_cpu_count() -> u32 {
    std::thread::available_parallelism().map_or(1, |n| u32::try_from(n.get()).unwrap_or(u32::MAX))
}

/// GNU time's "Percent of CPU" divided by the CPU count, so that 100 means
/// every CPU was busy for the whole run, as the contract defines
/// `cpu.avg_normalized_pct` (backlog F-M10). A raw figure above what `cpus`
/// CPUs can produce means the count is wrong; it is logged as a warning and the
/// result is capped at 100.
fn normalize_cpu_pct(raw_pct: Option<f64>, cpus: u32) -> Option<f64> {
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
/// | `coverage` | build mode (compiled with `--coverage`) and a coverage image | timed runs of the gcov binary, then lcov | `coverage.line_pct` |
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

/// Remove duplicate volume mounts (same host path), keeping the first entry.
fn dedup_volumes(volumes: &mut Vec<(PathBuf, String)>) {
    let mut seen = std::collections::HashSet::new();
    volumes.retain(|(host, _)| seen.insert(host.clone()));
}

#[cfg(test)]
mod tests {
    use super::*;
    use sqt_types::MeasurementMode;

    /// Whether the job `err` ends is a timeout (`TIMEOUT`, status `timed_out`).
    fn is_timeout(err: &anyhow::Error) -> bool {
        super::super::job_error(err).code == sqt_types::JobErrorCode::Timeout
    }

    /// Verifies: SRS-REL-003
    #[test]
    fn a_tool_failing_after_a_clean_run_fails_the_job_and_after_a_failed_run_does_not() {
        let broken = || -> Result<u64> { anyhow::bail!("no leak summary") };
        let err = instrumentation_tool(true, "valgrind", broken()).unwrap_err();
        let error = super::super::job_error(&err);
        assert_eq!(error.code, sqt_types::JobErrorCode::ToolError);
        assert_eq!(error.details.unwrap()["tool"], "valgrind");
        assert!(instrumentation_tool(false, "valgrind", broken()).unwrap().is_none());
        assert_eq!(instrumentation_tool(true, "valgrind", Ok(3)).unwrap(), Some(3));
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

    /// Verifies: SRS-INST-001, SRS-FUNC-005
    #[test]
    fn warm_up_runs_are_made_but_not_measured() {
        let req = request(3, Some(2), MeasurementMode::Latency);
        let workspace = std::env::temp_dir();
        let ctx =
            JobContext { request: &req, workspace: &workspace, timeout: Duration::from_mins(1) };
        // Warm-up runs take 1000 ms, measured runs 10, 20, 30 ms.
        let mut times = vec![1000.0, 1000.0, 10.0, 20.0, 30.0].into_iter();
        let mut calls = 0;
        let r = run_repeated(&ctx, Instant::now() + ctx.timeout, |_| {
            calls += 1;
            Ok(fake_run(times.next().unwrap(), "[1]"))
        })
        .unwrap();
        assert_eq!(calls, 5, "2 warm-up and 3 measured runs");
        assert_eq!(r.time_avg_ms, Some(20.0), "warm-up times are discarded");
    }

    /// Verifies: SRS-INST-001, SRS-FUNC-005
    #[test]
    fn throughput_mode_reports_items_per_second() {
        let req = request(2, None, MeasurementMode::Throughput);
        let workspace = std::env::temp_dir();
        let ctx =
            JobContext { request: &req, workspace: &workspace, timeout: Duration::from_mins(1) };
        // 2 runs of 500 ms, 3 items each: 6 items in 1 s.
        let r =
            run_repeated(&ctx, Instant::now() + ctx.timeout, |_| Ok(fake_run(500.0, "[1,2,3]")))
                .unwrap();
        assert_eq!(r.throughput_fps, Some(6.0));
    }

    /// Verifies: SRS-PERF-004, SRS-INST-001
    #[test]
    fn all_runs_share_the_job_time_budget() {
        let req = request(5, Some(1), MeasurementMode::Latency);
        let workspace = std::env::temp_dir();
        let ctx =
            JobContext { request: &req, workspace: &workspace, timeout: Duration::from_millis(50) };
        let mut budgets = Vec::new();
        let err = run_repeated(&ctx, Instant::now() + ctx.timeout, |budget| {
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

    /// Verifies: SRS-REL-004, SRS-INST-001
    #[test]
    fn result_consistent_compares_every_measured_run() {
        let req = request(3, Some(1), MeasurementMode::Latency);
        let workspace = std::env::temp_dir();
        let ctx =
            JobContext { request: &req, workspace: &workspace, timeout: Duration::from_mins(1) };
        // The warm-up run's different output does not count.
        let mut outputs = vec!["[9]", "[1]", "[1]", "[1]"].into_iter();
        let r = run_repeated(&ctx, Instant::now() + ctx.timeout, |_| {
            Ok(fake_run(1.0, outputs.next().unwrap()))
        })
        .unwrap();
        assert!(r.result_consistent);
        assert_eq!(r.stdout, b"[1]");

        let mut outputs = vec!["[1]", "[1]", "[2]"].into_iter();
        let req = request(3, None, MeasurementMode::Latency);
        let ctx =
            JobContext { request: &req, workspace: &workspace, timeout: Duration::from_mins(1) };
        let r = run_repeated(&ctx, Instant::now() + ctx.timeout, |_| {
            Ok(fake_run(1.0, outputs.next().unwrap()))
        })
        .unwrap();
        assert!(!r.result_consistent, "the third run wrote a different output");
        assert_eq!(r.stdout, b"[1]", "the output reported is the first measured run's");
    }

    /// Verifies: SRS-INST-001
    #[test]
    fn a_failing_run_fails_the_job() {
        let req = request(3, None, MeasurementMode::Latency);
        let workspace = std::env::temp_dir();
        let ctx =
            JobContext { request: &req, workspace: &workspace, timeout: Duration::from_mins(1) };
        let mut n = 0;
        let err = run_repeated(&ctx, Instant::now() + ctx.timeout, |_| {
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

    /// Verifies: SRS-PERF-004, SRS-INST-001
    #[test]
    fn a_run_stopped_by_the_deadline_is_a_timeout() {
        let req = request(2, None, MeasurementMode::Latency);
        let workspace = std::env::temp_dir();
        let ctx =
            JobContext { request: &req, workspace: &workspace, timeout: Duration::from_millis(30) };
        let err = run_repeated(&ctx, Instant::now() + ctx.timeout, |budget| {
            // As run_container does: the container is killed when its budget ends.
            std::thread::sleep(budget);
            anyhow::bail!("docker container 'sqt-1' timed out after {:.1}s", budget.as_secs_f64())
        })
        .expect_err("the first run outlasts the timeout");
        assert!(is_timeout(&err), "{err:#}");
        assert!(format!("{err:#}").contains("during measured run 1 of 2"), "{err:#}");
    }

    /// Verifies: SRS-FUNC-005, SRS-INST-001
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

    /// Verifies: SRS-FUNC-005, SRS-INST-001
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

    /// Verifies: SRS-FUNC-005, SRS-INST-001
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
        assert_eq!(cpu_count(Some(0), Some(16), 2), 16, "a zero configuration is ignored");
        assert_eq!(cpu_count(None, None, 2), 2);
        assert_eq!(cpu_count(None, Some(0), 0), 1);
        assert!(local_cpu_count() >= 1);
    }
}
