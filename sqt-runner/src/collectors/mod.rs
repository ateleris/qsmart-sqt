// SPDX-FileCopyrightText: 2026 Ateleris GmbH
// SPDX-License-Identifier: ESA-PL-permissive-2.4

//! Metric collectors: the extension point for adding a metric to the
//! reference Runner (SRS-FUNC-006(b), SRS-MAINT-001).
//!
//! A collector lives in one file under `collectors/` and is registered by one
//! entry in [`builtin`] below. The executor iterates over that registry
//! instead of calling each tool and mapping each of its fields by hand: a
//! collector declares which jobs it serves and what image or configuration it
//! needs, returns its values keyed by `JobMetrics` wire name, and
//! [`metrics_from_collected`] maps those names into `JobMetrics` in one place.
//!
//! Adding a collector that reports an existing `JobMetrics` name therefore
//! needs only a new file and one registration line. A genuinely new metric
//! name still needs a `JobMetrics` field in `sqt-types` (and the contract);
//! that last step is the limit until the open metric namespace of #17 lands.
//! See `sqt-runner/EXTENDING.md` for both extension paths.

use std::{
    collections::BTreeMap,
    path::Path,
    sync::LazyLock,
    time::{Duration, Instant},
};

use anyhow::{Context, Result};
use sqt_types::{AsanFinding, Instrumentation, JobMetrics, JobRequest, Profile, ToolError};

use crate::{
    config::{BinaryConfig, BuildConfig, ToolConfig},
    tools::analysis_cache::{AnalysisCache, FileKeyCache},
};

/// Declare a collector's module and register its collector type in
/// [`builtin`]: one line per built-in collector in the single registration
/// list below (SRS-FUNC-006(b), SRS-MAINT-001).
macro_rules! collectors {
    ($($module:ident :: $kind:ident),* $(,)?) => {
        $(pub mod $module;)*

        /// The built-in collectors, in execution order (SRS-FUNC-006(b),
        /// SRS-MAINT-001). This is the collector extension point: adding a
        /// collector means one new file in this module and one entry in this
        /// list.
        #[must_use]
        pub fn builtin() -> &'static [Box<dyn Collector>] {
            static BUILTIN: LazyLock<Vec<Box<dyn Collector>>> = LazyLock::new(|| {
                vec![$(Box::new($module::$kind)),*]
            });
            &BUILTIN
        }
    };
}

collectors! {
    timed_runs::TimedRuns,
    valgrind::Valgrind,
    asan::Asan,
    gprof::Gprof,
    coverage::Coverage,
    binary_size::BinarySize,
    sonarqube::SonarQube,
    static_analysis::StaticAnalysis,
}

/// Bound on each measurement collector's tool container: Valgrind, coverage,
/// the `ASan` reports, gprof and static analysis. A job's `timeout_secs`
/// bounds only the binary's runs (#68), so that a slow tool cannot make the
/// ML-L look too slow; static analysis runs once per binary anyway (#105).
pub const TOOL_TIMEOUT: Duration = Duration::from_mins(10);

/// Which jobs a collector runs for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Scope {
    /// Every job.
    Always,
    /// Only a job whose `instrumentation` is this value.
    Instrumentation(Instrumentation),
}

/// What a collector needs from the Runner's configuration; it runs only when
/// every need is configured.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Need {
    /// A build step (`docker.build`), so the binary is compiled per job and
    /// can carry the instrumentation.
    BuildMode,
    /// Valgrind image (`docker.tools.valgrind.image`).
    ValgrindImage,
    /// Coverage image (`docker.tools.coverage.image`).
    CoverageImage,
    /// Static-analysis image (`docker.tools.static_analysis.image`).
    StaticImage,
    /// A `SonarQube` server (`docker.tools.sonarqube`, token included).
    SonarQube,
}

/// The Runner's configuration, as far as a collector's [`Need`]s ask about it.
pub struct Configured<'a> {
    tool_config: &'a ToolConfig,
    build_config: Option<&'a BuildConfig>,
}

impl<'a> Configured<'a> {
    /// The configured tools and optional build step of this Runner.
    pub fn new(tool_config: &'a ToolConfig, build_config: Option<&'a BuildConfig>) -> Self {
        Self { tool_config, build_config }
    }

    /// Whether the configuration provides `need`.
    fn satisfies(&self, need: Need) -> bool {
        match need {
            Need::BuildMode => self.build_config.is_some(),
            Need::ValgrindImage => self.tool_config.valgrind_image.is_some(),
            Need::CoverageImage => self.tool_config.coverage_image.is_some(),
            Need::StaticImage => self.tool_config.static_image.is_some(),
            Need::SonarQube => {
                self.tool_config.sonar_url.is_some() && self.tool_config.sonar_token.is_some()
            }
        }
    }
}

/// How a collector's failure maps onto the job.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FailureMode {
    /// A failure leaves the collector's metrics `null`, logs `what` as a
    /// warning and records a `tool_errors` entry naming the collector and the
    /// reason (#160). A cancelled job still ends `cancelled`.
    NullMetric {
        /// Warning prefix, e.g. `"binary_size failed"`.
        what: &'static str,
    },
    /// A tool of the job's own instrumentation: its failure leaves the
    /// metrics it reports `null` and records a `tool_errors` entry naming the
    /// collector and the reason; the job still completes (#65, #149, #160).
    /// A cancellation propagates, even after a failed primary run.
    Instrumentation,
    /// A failure fails the job: used by the timed runs the job consists of.
    FailJob,
}

/// Inline evidence a collector returns beside its metric values.
#[derive(Debug, Clone, PartialEq)]
pub enum Evidence {
    /// The timed runs' output: stdout of the first measured run and whether
    /// every measured run wrote the same bytes.
    RunOutput {
        /// Standard output of the first measured run.
        stdout: Vec<u8>,
        /// Whether every measured run wrote identical bytes.
        result_consistent: bool,
    },
    /// The distinct `ASan` errors of an `asan` job.
    AsanFindings(Vec<AsanFinding>),
    /// The gprof profile of a `gprof` job.
    Profile(Profile),
}

/// A metric value: a whole number (`Option<i64>` fields of `JobMetrics`) or a
/// float (`Option<f64>` fields), inserted by wire name.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum MetricValue {
    /// Value for a `JobMetrics` field of type `Option<i64>`.
    Int(i64),
    /// Value for a `JobMetrics` field of type `Option<f64>`.
    Float(f64),
}

/// What a collector returns: its metric values keyed by the `JobMetrics` wire
/// name (`"memory.leaks_bytes"`, ...), and optional inline evidence.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Collected {
    /// Metric values keyed by the `JobMetrics` wire name.
    pub metrics: BTreeMap<&'static str, MetricValue>,
    /// Evidence that is not a metric (`asan_findings`, `profile`, output).
    pub evidence: Option<Evidence>,
}

impl Collected {
    /// No metrics and no evidence yet.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Add an integer metric under its `JobMetrics` wire `name`; a `None`
    /// value leaves the field `null`.
    #[must_use]
    pub fn int(mut self, name: &'static str, value: Option<i64>) -> Self {
        if let Some(value) = value {
            self.metrics.insert(name, MetricValue::Int(value));
        }
        self
    }

    /// Add a float metric under its `JobMetrics` wire `name`; a `None` value
    /// leaves the field `null`.
    #[must_use]
    pub fn float(mut self, name: &'static str, value: Option<f64>) -> Self {
        if let Some(value) = value {
            self.metrics.insert(name, MetricValue::Float(value));
        }
        self
    }

    /// Attach the collector's inline evidence.
    #[must_use]
    pub fn evidence(mut self, evidence: Evidence) -> Self {
        self.evidence = Some(evidence);
        self
    }
}

/// Everything a collector needs to collect one job's metrics.
pub struct CollectorContext<'a> {
    /// The submitted job request.
    pub request: &'a JobRequest,
    /// Per-job workspace directory.
    pub workspace: &'a Path,
    /// Wall-clock budget for the binary's runs; the tools have [`TOOL_TIMEOUT`].
    pub job_timeout: Duration,
    /// The binary to run (in build mode, the compiled one).
    pub binary_config: &'a BinaryConfig,
    /// Path (inside the job workspace) of the file holding the job's decoded
    /// inline input, if it has one (#58).
    pub input: Option<&'a str>,
    /// Configured tools and images.
    pub tool_config: &'a ToolConfig,
    /// Build-step configuration; `None` for a pre-built binary.
    pub build_config: Option<&'a BuildConfig>,
    /// File whose directory static analysis analyses and whose content keys
    /// the cached analyses (the source in build mode, else the binary).
    pub analysed_file: &'a str,
    /// The configured `binary.path`, before build-mode resolution (the
    /// `SonarQube` project key falls back to it, #149).
    pub configured_binary: &'a str,
    /// CPUs `cpu.avg_normalized_pct` is normalised by.
    pub cpus: u32,
    /// The job's deadline, shared with the `SonarQube` calls.
    pub deadline: Instant,
    /// Per-content cache of the static-analysis result.
    pub static_cache: &'a AnalysisCache<i64>,
    /// Per-content cache of the `SonarQube` issue counts.
    pub sonar_cache: &'a AnalysisCache<(i64, i64)>,
    /// Remembers file content hashes per `(path, size, mtime)`.
    pub file_keys: &'a FileKeyCache,
}

/// The metric-collector interface (SRS-FUNC-006(b), SRS-MAINT-001).
///
/// Implement it in a new file under `sqt-runner/src/collectors/` and register
/// it once in [`builtin`]; nothing else in the Runner changes for a collector
/// that reports existing `JobMetrics` names. See `sqt-runner/EXTENDING.md`.
pub trait Collector: Send + Sync {
    /// Unique name, logged and recorded as `ToolError.tool` when the
    /// collector fails and leaves its metrics `null` (#160).
    fn name(&self) -> &'static str;

    /// Which jobs the collector runs for.
    fn scope(&self) -> Scope;

    /// Which images and configuration the collector needs; it runs only when
    /// all of them are configured.
    fn needs(&self) -> &'static [Need];

    /// How a failure of this collector maps onto the job.
    fn failure(&self) -> FailureMode;

    /// Collect the job's metric values and optional evidence.
    ///
    /// # Errors
    ///
    /// Returns an error when the measurement fails; [`FailureMode`] decides
    /// whether that leaves the metrics `null` with a `tool_errors` entry or
    /// fails the job.
    fn collect(&self, ctx: &CollectorContext<'_>) -> Result<Collected>;

    /// Whether the collector applies to this job and all its [`Need`]s are
    /// configured.
    fn applies(&self, instrumentation: &Instrumentation, configured: &Configured<'_>) -> bool {
        let in_scope = match self.scope() {
            Scope::Always => true,
            Scope::Instrumentation(served) => served == *instrumentation,
        };
        in_scope && self.needs().iter().all(|&need| configured.satisfies(need))
    }
}

/// What one collector contributed: its values (when it succeeded) and/or the
/// tool error that explains why its metrics are `null`.
struct Handled {
    collected: Option<Collected>,
    tool_error: Option<ToolError>,
}

/// Run every collector in `registry` that applies to `ctx`, in order, mapping
/// each failure through its [`FailureMode`]. Returns the collected values and
/// the per-tool errors of the tools that could not measure (#160).
///
/// The timed-runs collector must come first: its `return_code` sets whether
/// the binary ran cleanly, which the instrumentation collectors use to report
/// a tool failure after a failed run (#65).
///
/// # Errors
///
/// Returns the error of a collector whose failure fails the job, or one that
/// must never be swallowed because the job was cancelled.
pub fn run_collectors(
    registry: &[Box<dyn Collector>],
    ctx: &CollectorContext<'_>,
) -> Result<(Vec<Collected>, Vec<ToolError>)> {
    let configured = Configured::new(ctx.tool_config, ctx.build_config);
    let mut ran_ok = false;
    let mut collected = Vec::new();
    let mut tool_errors = Vec::new();
    for collector in registry {
        if !collector.applies(&ctx.request.instrumentation, &configured) {
            continue;
        }
        let result = collector.collect(ctx);
        let handled = handle_result(collector.name(), collector.failure(), ran_ok, result)?;
        if let Some(values) = handled.collected {
            if let Some(value) = values.metrics.get("return_code") {
                ran_ok = *value == MetricValue::Int(0);
            }
            collected.push(values);
        }
        if let Some(error) = handled.tool_error {
            tool_errors.push(error);
        }
    }
    Ok((collected, tool_errors))
}

/// Apply the [`FailureMode`] of `collector` to the result of its `collect`.
fn handle_result(
    collector: &'static str,
    failure: FailureMode,
    ran_ok: bool,
    result: Result<Collected>,
) -> Result<Handled> {
    match failure {
        FailureMode::Instrumentation => match instrumentation_tool(ran_ok, collector, result)? {
            ToolResult::Measured(values) => {
                Ok(Handled { collected: Some(values), tool_error: None })
            }
            ToolResult::Unavailable(reason) => Ok(Handled {
                collected: None,
                tool_error: Some(ToolError { tool: collector.to_string(), reason }),
            }),
        },
        FailureMode::FailJob => {
            result.map(|values| Handled { collected: Some(values), tool_error: None })
        }
        FailureMode::NullMetric { what } => match result {
            Ok(values) => Ok(Handled { collected: Some(values), tool_error: None }),
            Err(e) if crate::docker::is_cancelled_error(&e) => Err(e),
            Err(e) => {
                let reason = format!("{e:#}");
                tracing::warn!("{what}: {reason}");
                Ok(Handled {
                    collected: None,
                    tool_error: Some(ToolError { tool: collector.to_string(), reason }),
                })
            }
        },
    }
}

/// What an instrumentation tool produced: a value, or the reason its metric
/// is `null`.
#[derive(Debug, PartialEq)]
pub enum ToolResult<T> {
    /// The tool measured: its value.
    Measured(T),
    /// The tool could not measure: its metric is `null` with this reason,
    /// recorded in `JobStatusResponse.tool_errors` (#160).
    Unavailable(String),
}

/// The result of the job's instrumentation tool. A failure leaves the metric
/// `null` with its reason (#160): after a successful run of the binary the
/// tool was asked for that figure and nothing explains its absence, after a
/// failed run the binary may have left nothing to read, and a tool that
/// outlasted its own time bound has its own bound (contract, `timeout_secs`,
/// #149). The job still completes in every case.
///
/// # Errors
///
/// Returns the error unchanged when the job was cancelled: a cancel that
/// arrived while the tool ran is never swallowed, even after a failed primary
/// run (#148).
pub fn instrumentation_tool<T>(
    ran_ok: bool,
    tool: &'static str,
    result: Result<T>,
) -> Result<ToolResult<T>> {
    match result {
        Ok(value) => Ok(ToolResult::Measured(value)),
        // A cancel that arrived while the tool ran is never swallowed, even
        // after a failed primary run where the tool's own error is only a
        // warning (#148).
        Err(e) if crate::docker::is_cancelled_error(&e) => Err(e),
        // The contract says a measurement tool that exceeds its own time bound
        // reports its metric as null, with the reason (#149, #160).
        Err(e) if crate::executor::is_container_timeout(&e) => {
            let reason = format!("{e:#}");
            tracing::warn!(
                tool,
                error = %reason,
                "the tool exceeded its time bound; its metric is null"
            );
            Ok(ToolResult::Unavailable(reason))
        }
        Err(e) if ran_ok => {
            let reason = format!("{e:#}");
            tracing::warn!(tool, error = %reason, "the tool failed; its metric is null");
            Ok(ToolResult::Unavailable(reason))
        }
        Err(e) => {
            let reason = format!("{e:#}");
            tracing::warn!(
                tool,
                error = %reason,
                "the tool failed after a failed run, the job reports no figure"
            );
            Ok(ToolResult::Unavailable(reason))
        }
    }
}

/// Map every collector's metric values into `JobMetrics` by wire name.
///
/// This is the one place where collector values become `JobMetrics` fields:
/// each key is deserialized into `JobMetrics` (whose fields carry the wire
/// `rename`s and `deny_unknown_fields`), so a collector needs no mapping code
/// of its own. Every metric a collector did not report stays `null` — the
/// contract lists every `JobMetrics` key as required ("always present"). A
/// name that is not a `JobMetrics` field is an error — the documented limit
/// until the open metric namespace of #17.
///
/// # Errors
///
/// Returns an error when two collectors report the same metric name, or when a
/// collector reports a name that is not a `JobMetrics` field (or a value whose
/// type does not match the field).
pub fn metrics_from_collected(collected: &[Collected]) -> Result<JobMetrics> {
    let mut values: BTreeMap<&'static str, MetricValue> = BTreeMap::new();
    for result in collected {
        for (&name, &value) in &result.metrics {
            if values.insert(name, value).is_some() {
                anyhow::bail!("two collectors reported the metric '{name}'");
            }
        }
    }
    // Start from every contract key set to null, then apply what was
    // measured: the contract requires all keys, null meaning "not measured".
    let mut object = serde_json::to_value(JobMetrics::default())
        .expect("JobMetrics serialises")
        .as_object()
        .expect("JobMetrics serialises to a JSON object")
        .clone();
    for (name, value) in values {
        let json = match value {
            MetricValue::Int(v) => serde_json::Value::from(v),
            MetricValue::Float(v) => serde_json::Number::from_f64(v)
                .map_or(serde_json::Value::Null, serde_json::Value::Number),
        };
        object.insert(name.to_string(), json);
    }
    serde_json::from_value(serde_json::Value::Object(object))
        .context("mapping collector metrics into JobMetrics")
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;

    use super::*;
    use crate::config::InputMode;
    use sqt_types::{JobRequest, MeasurementMode};

    /// The built-in registry lists every built-in collector under a unique
    /// name, so a collector is registered once and nothing is shadowed.
    /// Verifies: SRS-MAINT-001
    #[test]
    fn the_builtin_registry_lists_every_collector_once() {
        let names: Vec<&str> = builtin().iter().map(|c| c.name()).collect();
        let unique: HashSet<&str> = names.iter().copied().collect();
        assert_eq!(unique.len(), names.len(), "duplicate collector name in {names:?}");
        for expected in [
            "run_binary",
            "valgrind",
            "asan",
            "gprof",
            "lcov",
            "binary_size",
            "sonarqube",
            "static_analysis",
        ] {
            assert!(
                names.contains(&expected),
                "collector '{expected}' is not registered: {names:?}"
            );
        }
    }

    /// A collector registered in a registry is invoked and its value lands in
    /// the matching `JobMetrics` field by wire name (SRS-FUNC-006(b)).
    /// Verifies: SRS-FUNC-006
    #[test]
    fn a_registered_collector_lands_its_value_in_job_metrics() {
        struct Dummy;

        impl Collector for Dummy {
            fn name(&self) -> &'static str {
                "dummy"
            }
            fn scope(&self) -> Scope {
                Scope::Always
            }
            fn needs(&self) -> &'static [Need] {
                &[]
            }
            fn failure(&self) -> FailureMode {
                FailureMode::NullMetric { what: "dummy failed" }
            }
            fn collect(&self, _ctx: &CollectorContext<'_>) -> Result<Collected> {
                Ok(Collected::new().float("memory.peak_rss_kb", Some(4242.0)))
            }
        }

        let registry: Vec<Box<dyn Collector>> = vec![Box::new(Dummy)];
        let request = JobRequest {
            use_case: sqt_types::WorkloadType::Regression,
            input: None,
            repetitions: 1,
            instrumentation: Instrumentation::None,
            mode: MeasurementMode::Latency,
            warmup_repetitions: None,
            timeout_secs: None,
            tags: None,
        };
        let binary_config = BinaryConfig {
            path: "/opt/bin/app".into(),
            args: Vec::new(),
            env: std::collections::HashMap::new(),
            input_mode: InputMode::Stdin,
        };
        let tool_config = ToolConfig {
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
        };
        let workspace = tempfile::tempdir().unwrap();
        let static_cache = AnalysisCache::default();
        let sonar_cache = AnalysisCache::default();
        let file_keys = FileKeyCache::default();
        let ctx = CollectorContext {
            request: &request,
            workspace: workspace.path(),
            job_timeout: Duration::from_mins(1),
            binary_config: &binary_config,
            input: None,
            tool_config: &tool_config,
            build_config: None,
            analysed_file: &binary_config.path,
            configured_binary: &binary_config.path,
            cpus: 1,
            deadline: Instant::now(),
            static_cache: &static_cache,
            sonar_cache: &sonar_cache,
            file_keys: &file_keys,
        };

        let (collected, tool_errors) = run_collectors(&registry, &ctx).unwrap();
        assert!(tool_errors.is_empty(), "the dummy collector succeeded");
        let metrics = metrics_from_collected(&collected).unwrap();
        assert_eq!(metrics.memory_peak_rss_kb, Some(4242.0));
    }

    /// A failed measurement tool leaves its metric null and records a
    /// `tool_errors` entry naming the tool and reason; it does not fail the
    /// job (#160).
    /// Verifies: SRS-REL-002, SRS-REL-003
    #[test]
    fn a_failed_tool_is_a_null_metric_with_a_tool_error_not_a_job_failure() {
        let broken = || -> Result<Collected> { anyhow::bail!("no leak summary") };
        let handled = handle_result("valgrind", FailureMode::Instrumentation, true, broken())
            .expect("a broken tool must not fail the job");
        assert!(handled.collected.is_none(), "no value from a broken tool");
        let error = handled.tool_error.expect("the tool error explains the null metric");
        assert_eq!(error.tool, "valgrind");
        assert!(error.reason.contains("no leak summary"), "{}", error.reason);

        let handled = handle_result(
            "binary_size",
            FailureMode::NullMetric { what: "binary_size failed" },
            true,
            broken(),
        )
        .unwrap();
        assert_eq!(handled.tool_error.expect("a tool error").tool, "binary_size");

        // A cancelled job is never swallowed, even after a failed primary run.
        let cancelled: Result<Collected> = Err(anyhow::Error::new(crate::docker::Cancelled));
        assert!(handle_result("valgrind", FailureMode::Instrumentation, false, cancelled).is_err());
    }

    /// A metric name that is not a `JobMetrics` field is rejected at the
    /// single mapping point: today's limit until the open metric namespace of
    /// #17, not a silent loss of the value.
    /// Verifies: SRS-FUNC-006
    #[test]
    fn a_metric_name_outside_job_metrics_is_rejected() {
        let collected = vec![Collected::new().float("custom.metric", Some(1.0))];
        let err = metrics_from_collected(&collected).expect_err("unknown metric name");
        assert!(format!("{err:#}").contains("mapping collector metrics"), "{err:#}");
    }
}
