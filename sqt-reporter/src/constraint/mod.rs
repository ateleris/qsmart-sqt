// SPDX-FileCopyrightText: 2026 Ateleris GmbH
// SPDX-License-Identifier: ESA-PL-permissive-2.4

//! Constraints of a test specification: a metric, a comparison operator and a
//! threshold, with units reconciled at load time (SRS-FUNC-004).

use std::fmt;

use sqt_types::WorkloadType;

pub use evaluator::ConstraintOutcome;
pub(crate) mod evaluator;

/// Comparison operator of a constraint: the measured value is compared with
/// the threshold as `measured <op> threshold`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Op {
    /// `<=`
    Lte,
    /// `>=`
    Gte,
    /// `<`
    Lt,
    /// `>`
    Gt,
    /// `==`
    Eq,
    /// `!=`
    Ne,
}

/// The wire names of the comparison operators, in the order the loader's
/// error message lists them.
pub const OP_NAMES: [&str; 6] = ["lte", "gte", "lt", "gt", "eq", "ne"];

impl fmt::Display for Op {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Op::Lte => write!(f, "<="),
            Op::Gte => write!(f, ">="),
            Op::Lt => write!(f, "<"),
            Op::Gt => write!(f, ">"),
            Op::Eq => write!(f, "=="),
            Op::Ne => write!(f, "!="),
        }
    }
}

/// How the value of a metric is typed, and therefore what thresholds its
/// constraints accept.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MetricKind {
    /// An integer count or exit code: a threshold must be a whole number, never
    /// a fraction that would be silently truncated.
    Integer,
    /// A continuous value (time, size, percentage, score).
    Real,
    /// A true/false value (`true` or `false`, never a number). The only
    /// boolean metric is `output.result_consistent` (SRS-REL-004).
    Boolean,
}

impl fmt::Display for MetricKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Integer => write!(f, "an integer count"),
            Self::Real => write!(f, "a real number"),
            Self::Boolean => write!(f, "a boolean"),
        }
    }
}

/// One metric of the closed constraint vocabulary: its wire name, threshold
/// kind, canonical unit and a description for the generated JSON Schema.
#[derive(Debug, Clone, Copy)]
pub struct MetricInfo {
    /// Wire name used in a spec's `constraints[].metric` and in `JobMetrics`.
    pub name: &'static str,
    /// Kind of threshold the metric accepts.
    pub kind: MetricKind,
    /// Canonical unit of the metric (`""` when it has none).
    pub unit: &'static str,
    /// One-line description of what the metric measures and what it needs.
    pub description: &'static str,
}

/// The closed metric vocabulary: every metric name a constraint may use.
///
/// This is the single list the JSON Schema is generated from
/// (`sqt-reporter schema spec`). [`Constraint::from_name`] accepts every name
/// here; a test keeps the two in step.
pub const METRICS: &[MetricInfo] = &[
    MetricInfo {
        name: "return_code",
        kind: MetricKind::Integer,
        unit: "",
        description: "Process exit code of the binary under test; 0 is success.",
    },
    MetricInfo {
        name: "time.avg_ms",
        kind: MetricKind::Real,
        unit: "ms",
        description: "Average wall-clock execution time of the binary's measured runs, without container overhead.",
    },
    MetricInfo {
        name: "time.latency_p50_ms",
        kind: MetricKind::Real,
        unit: "ms",
        description: "Median (50th percentile) latency in milliseconds; needs mode: latency and at least 2 repetitions.",
    },
    MetricInfo {
        name: "time.latency_p95_ms",
        kind: MetricKind::Real,
        unit: "ms",
        description: "95th-percentile latency in milliseconds; needs mode: latency and at least 20 repetitions.",
    },
    MetricInfo {
        name: "time.latency_p99_ms",
        kind: MetricKind::Real,
        unit: "ms",
        description: "99th-percentile latency in milliseconds; needs mode: latency and at least 100 repetitions.",
    },
    MetricInfo {
        name: "time.throughput_fps",
        kind: MetricKind::Real,
        unit: "fps",
        description: "Inferences (frames) per second; needs mode: throughput.",
    },
    MetricInfo {
        name: "memory.peak_rss_kb",
        kind: MetricKind::Real,
        unit: "KB",
        description: "Peak resident set size across the measured runs, in kilobytes.",
    },
    MetricInfo {
        name: "memory.avg_rss_kb",
        kind: MetricKind::Real,
        unit: "KB",
        description: "Average resident set size across the measured runs, in kilobytes.",
    },
    MetricInfo {
        name: "memory.leaks_bytes",
        kind: MetricKind::Real,
        unit: "bytes",
        description: "Bytes leaked according to Valgrind memcheck; needs instrumentation: valgrind.",
    },
    MetricInfo {
        name: "memory.stack_kb",
        kind: MetricKind::Real,
        unit: "KB",
        description: "Peak stack usage in kilobytes.",
    },
    MetricInfo {
        name: "memory.heap_allocations",
        kind: MetricKind::Integer,
        unit: "",
        description: "Number of heap allocation calls across all repetitions.",
    },
    MetricInfo {
        name: "memory.asan_errors",
        kind: MetricKind::Integer,
        unit: "",
        description: "Distinct errors AddressSanitizer found; needs instrumentation: asan.",
    },
    MetricInfo {
        name: "cpu.avg_normalized_pct",
        kind: MetricKind::Real,
        unit: "%",
        description: "Average CPU utilisation as a share of all cores, 0 to 100 (100 means every CPU was busy).",
    },
    MetricInfo {
        name: "coverage.line_pct",
        kind: MetricKind::Real,
        unit: "%",
        description: "Line coverage, 0 to 100; needs instrumentation: coverage and a Runner build step.",
    },
    MetricInfo {
        name: "coverage.branch_pct",
        kind: MetricKind::Real,
        unit: "%",
        description: "Branch coverage, 0 to 100; needs instrumentation: coverage and a Runner build step.",
    },
    MetricInfo {
        name: "coverage.function_pct",
        kind: MetricKind::Real,
        unit: "%",
        description: "Function coverage, 0 to 100; needs instrumentation: coverage and a Runner build step.",
    },
    MetricInfo {
        name: "static.warnings",
        kind: MetricKind::Integer,
        unit: "",
        description: "Static-analysis warnings reported by cppcheck.",
    },
    MetricInfo {
        name: "static.critical_issues",
        kind: MetricKind::Integer,
        unit: "",
        description: "Critical static-analysis issues reported by cppcheck.",
    },
    MetricInfo {
        name: "static.major_issues",
        kind: MetricKind::Integer,
        unit: "",
        description: "Major static-analysis issues reported by cppcheck.",
    },
    MetricInfo {
        name: "binary.size_kb",
        kind: MetricKind::Real,
        unit: "KB",
        description: "Size of the binary under test in kilobytes.",
    },
    MetricInfo {
        name: "harness.docker_overhead_ms",
        kind: MetricKind::Real,
        unit: "ms",
        description: "Container start and teardown overhead of the measured job, in milliseconds (diagnostic).",
    },
    MetricInfo {
        name: "ml.accuracy",
        kind: MetricKind::Real,
        unit: "",
        description: "Classification accuracy as a fraction 0 to 1, computed client-side from the job output; needs reference_outputs.",
    },
    MetricInfo {
        name: "ml.f1_score",
        kind: MetricKind::Real,
        unit: "",
        description: "Macro-averaged F1 score as a fraction 0 to 1, computed client-side from the job output; needs reference_outputs.",
    },
    MetricInfo {
        name: "ml.recall",
        kind: MetricKind::Real,
        unit: "",
        description: "Macro-averaged recall as a fraction 0 to 1, computed client-side from the job output; needs reference_outputs.",
    },
    MetricInfo {
        name: "ml.precision",
        kind: MetricKind::Real,
        unit: "",
        description: "Macro-averaged precision as a fraction 0 to 1, computed client-side from the job output; needs reference_outputs.",
    },
    MetricInfo {
        name: "ml.mse",
        kind: MetricKind::Real,
        unit: "",
        description: "Mean squared error, computed client-side from the job output; needs reference_outputs (regression and time_series_forecasting).",
    },
    MetricInfo {
        name: "ml.mae",
        kind: MetricKind::Real,
        unit: "",
        description: "Mean absolute error, computed client-side from the job output; needs reference_outputs (regression and time_series_forecasting).",
    },
    MetricInfo {
        name: "ml.r2",
        kind: MetricKind::Real,
        unit: "",
        description: "Coefficient of determination R², computed client-side from the job output; needs reference_outputs (regression).",
    },
    MetricInfo {
        name: "ml.mape",
        kind: MetricKind::Real,
        unit: "",
        description: "Mean absolute percentage error as a fraction (0.05 = 5 %), computed client-side from the job output; needs reference_outputs (time_series_forecasting).",
    },
    MetricInfo {
        name: "ml.map",
        kind: MetricKind::Real,
        unit: "",
        description: "Mean average precision at IoU 0.5 with all-point precision-recall interpolation, computed client-side from the job output; needs reference_outputs (object_detection).",
    },
    MetricInfo {
        name: "ml.iou",
        kind: MetricKind::Real,
        unit: "",
        description: "Mean intersection-over-union, computed client-side from the job output; needs reference_outputs (object_detection boxes: mean best-IoU per reference box; pixel_segmentation masks: mean per-mask class IoU).",
    },
    MetricInfo {
        name: "ml.output_within_tolerance",
        kind: MetricKind::Real,
        unit: "",
        description: "1 when every output is within precision_tolerance of precision_reference, 0 otherwise; needs both fields.",
    },
    MetricInfo {
        name: "output.result_consistent",
        kind: MetricKind::Boolean,
        unit: "",
        description: "Whether every measured repetition wrote bit-identical outputs, as the Runner reports it; the threshold is true or false, and only eq and ne are accepted.",
    },
];

/// The kind of the metric with wire name `name`, or `None` for an unknown
/// metric. The metric list lives in [`METRICS`]; [`Constraint::from_name`]
/// accepts the same names.
pub fn metric_kind(name: &str) -> Option<MetricKind> {
    METRICS.iter().find(|metric| metric.name == name).map(|metric| metric.kind)
}

/// A type-safe constraint on a specific metric.
///
/// Each variant encodes the metric identity together with the comparison
/// operator and threshold. Wire names match `JobMetrics` field keys in the
/// `OpenAPI` spec exactly — the orchestrator uses `metric_name()` to look up
/// the value in `JobMetrics::get()`.
#[derive(Debug, Clone)]
pub enum Constraint {
    // -- Execution ------------------------------------------------------------
    /// Exit code of the binary under test. Wire name: `return_code`.
    ReturnCode {
        /// Comparison operator.
        op: Op,
        /// Expected exit code.
        value: i64,
    },
    /// Wall-clock execution time (wire name: `time.avg_ms`).
    ExecutionTime {
        /// Comparison operator.
        op: Op,
        /// Threshold in milliseconds.
        ms: f64,
    },
    /// Median (50th percentile) inference latency. Wire name: `time.latency_p50_ms`.
    TimeLatencyP50Ms {
        /// Comparison operator.
        op: Op,
        /// Threshold in milliseconds.
        ms: f64,
    },
    /// 95th-percentile inference latency. Wire name: `time.latency_p95_ms`.
    TimeLatencyP95Ms {
        /// Comparison operator.
        op: Op,
        /// Threshold in milliseconds.
        ms: f64,
    },
    /// 99th-percentile inference latency. Wire name: `time.latency_p99_ms`.
    TimeLatencyP99Ms {
        /// Comparison operator.
        op: Op,
        /// Threshold in milliseconds.
        ms: f64,
    },
    /// Inference throughput. Wire name: `time.throughput_fps`.
    TimeThroughputFps {
        /// Comparison operator.
        op: Op,
        /// Threshold in inferences (frames) per second.
        fps: f64,
    },

    // -- Memory ---------------------------------------------------------------
    /// Peak resident set size. Wire name: `memory.peak_rss_kb`.
    MemoryPeakRss {
        /// Comparison operator.
        op: Op,
        /// Threshold in kilobytes.
        kb: f64,
    },
    /// Average resident set size. Wire name: `memory.avg_rss_kb`.
    MemoryAvgRss {
        /// Comparison operator.
        op: Op,
        /// Threshold in kilobytes.
        kb: f64,
    },
    /// Valgrind memcheck leak bytes (wire name: `memory.leaks_bytes`).
    MemoryLeaks {
        /// Comparison operator.
        op: Op,
        /// Threshold in bytes.
        bytes: f64,
    },
    /// Peak stack usage. Wire name: `memory.stack_kb`.
    MemoryStackKb {
        /// Comparison operator.
        op: Op,
        /// Threshold in kilobytes.
        kb: f64,
    },
    /// Number of heap allocations. Wire name: `memory.heap_allocations`.
    MemoryHeapAllocations {
        /// Comparison operator.
        op: Op,
        /// Threshold as a count.
        count: i64,
    },
    /// Distinct errors `AddressSanitizer` found; measured by an `asan` job.
    /// Wire name: `memory.asan_errors`.
    MemoryAsanErrors {
        /// Comparison operator.
        op: Op,
        /// Threshold as a count.
        count: i64,
    },

    // -- CPU ------------------------------------------------------------------
    /// Normalised CPU utilisation 0–100 % (wire name: `cpu.avg_normalized_pct`).
    CpuAvgNormalizedPct {
        /// Comparison operator.
        op: Op,
        /// Threshold in percent.
        pct: f64,
    },

    // -- Coverage -------------------------------------------------------------
    /// Line coverage of the binary under test. Wire name: `coverage.line_pct`.
    CoverageLinePct {
        /// Comparison operator.
        op: Op,
        /// Threshold in percent.
        pct: f64,
    },
    /// Branch coverage of the binary under test. Wire name: `coverage.branch_pct`.
    CoverageBranchPct {
        /// Comparison operator.
        op: Op,
        /// Threshold in percent.
        pct: f64,
    },
    /// Function coverage of the binary under test. Wire name: `coverage.function_pct`.
    CoverageFunctionPct {
        /// Comparison operator.
        op: Op,
        /// Threshold in percent.
        pct: f64,
    },

    // -- Static analysis / binary ---------------------------------------------
    /// Static-analysis warnings. Wire name: `static.warnings`.
    StaticWarnings {
        /// Comparison operator.
        op: Op,
        /// Threshold as a count.
        value: i64,
    },
    /// Critical static-analysis issues. Wire name: `static.critical_issues`.
    StaticCriticalIssues {
        /// Comparison operator.
        op: Op,
        /// Threshold as a count.
        value: i64,
    },
    /// Major static-analysis issues. Wire name: `static.major_issues`.
    StaticMajorIssues {
        /// Comparison operator.
        op: Op,
        /// Threshold as a count.
        value: i64,
    },
    /// Size of the binary under test. Wire name: `binary.size_kb`.
    BinarySizeKb {
        /// Comparison operator.
        op: Op,
        /// Threshold in kilobytes.
        kb: f64,
    },

    // -- Harness diagnostics --------------------------------------------------
    /// Harness/Docker overhead in ms (wire name: `harness.docker_overhead_ms`).
    HarnessDockerOverheadMs {
        /// Comparison operator.
        op: Op,
        /// Threshold in milliseconds.
        ms: f64,
    },

    // -- ML accuracy (computed client-side, T-054) ----------------------------
    /// Classification accuracy, computed client-side from the job output (SRS-FUNC-017). Wire name: `ml.accuracy`.
    MlAccuracy {
        /// Comparison operator.
        op: Op,
        /// Threshold as a fraction (0 to 1).
        value: f64,
    },
    /// Macro-averaged F1 score over the per-class confusion matrix, computed client-side from the job output (SRS-FUNC-017). Wire name: `ml.f1_score`.
    MlF1Score {
        /// Comparison operator.
        op: Op,
        /// Threshold as a fraction (0 to 1).
        value: f64,
    },
    /// Macro-averaged recall over the per-class confusion matrix, computed client-side from the job output (SRS-FUNC-017). Wire name: `ml.recall`.
    MlRecall {
        /// Comparison operator.
        op: Op,
        /// Threshold as a fraction (0 to 1).
        value: f64,
    },
    /// Macro-averaged precision over the per-class confusion matrix, computed client-side from the job output (SRS-FUNC-017). Wire name: `ml.precision`.
    MlPrecision {
        /// Comparison operator.
        op: Op,
        /// Threshold as a fraction (0 to 1).
        value: f64,
    },
    /// Mean squared error, computed client-side from the job output (SRS-FUNC-017). Wire name: `ml.mse`.
    MlMse {
        /// Comparison operator.
        op: Op,
        /// Threshold in squared units of the prediction.
        value: f64,
    },
    /// Mean absolute error, computed client-side from the job output (SRS-FUNC-017). Wire name: `ml.mae`.
    MlMae {
        /// Comparison operator.
        op: Op,
        /// Threshold in the prediction's units.
        value: f64,
    },
    /// Coefficient of determination R², computed client-side from the job output (SRS-FUNC-017). Wire name: `ml.r2`.
    MlR2 {
        /// Comparison operator.
        op: Op,
        /// Threshold as a fraction (1 is a perfect fit).
        value: f64,
    },
    /// Mean absolute percentage error as a fraction (0.05 = 5 %) (SRS-FUNC-017). Wire name: `ml.mape`.
    MlMape {
        /// Comparison operator.
        op: Op,
        /// Threshold as a fraction (0.05 = 5 %).
        value: f64,
    },
    /// Mean average precision at `IoU` 0.5, computed client-side from the job output (SRS-FUNC-017). Wire name: `ml.map`.
    MlMap {
        /// Comparison operator.
        op: Op,
        /// Threshold as a fraction (0 to 1).
        value: f64,
    },
    /// Mean intersection-over-union, computed client-side from the job output (SRS-FUNC-017). Wire name: `ml.iou`.
    MlIou {
        /// Comparison operator.
        op: Op,
        /// Threshold as a fraction (0 to 1).
        value: f64,
    },
    /// Numerical precision comparison within tolerance (SRS-FUNC-016).
    MlOutputWithinTolerance {
        /// Comparison operator.
        op: Op,
        /// Threshold; the measured value is 1 when every output is within
        /// tolerance of the reference and 0 otherwise.
        value: f64,
    },

    // -- Reproducibility (SRS-REL-004) ----------------------------------------
    /// Whether every measured repetition of the job wrote bit-identical
    /// outputs, as the Runner reports it in `output.result_consistent`. Wire
    /// name: `output.result_consistent`.
    ///
    /// The value is the Runner's own indicator; the SQT never compares
    /// outputs itself (SRS-REL-004). It is a boolean, so only `eq` and `ne`
    /// compare it, and it is not a `JobMetrics` key: the orchestrator reads it
    /// from the job response's `output` block.
    OutputResultConsistent {
        /// Comparison operator; `eq` or `ne` only.
        op: Op,
        /// Expected indicator: `true` for bit-identical repetitions.
        value: bool,
    },
}

// -- Named constructors -------------------------------------------------------

impl Constraint {
    /// A [`Constraint::ReturnCode`].
    pub fn return_code(op: Op, value: i64) -> Self {
        Self::ReturnCode { op, value }
    }
    /// A [`Constraint::ExecutionTime`].
    pub fn execution_time(op: Op, ms: f64) -> Self {
        Self::ExecutionTime { op, ms }
    }
    /// A [`Constraint::TimeLatencyP50Ms`].
    pub fn time_latency_p50_ms(op: Op, ms: f64) -> Self {
        Self::TimeLatencyP50Ms { op, ms }
    }
    /// A [`Constraint::TimeLatencyP95Ms`].
    pub fn time_latency_p95_ms(op: Op, ms: f64) -> Self {
        Self::TimeLatencyP95Ms { op, ms }
    }
    /// A [`Constraint::TimeLatencyP99Ms`].
    pub fn time_latency_p99_ms(op: Op, ms: f64) -> Self {
        Self::TimeLatencyP99Ms { op, ms }
    }
    /// A [`Constraint::TimeThroughputFps`].
    pub fn time_throughput_fps(op: Op, fps: f64) -> Self {
        Self::TimeThroughputFps { op, fps }
    }
    /// A [`Constraint::MemoryPeakRss`].
    pub fn memory_peak_rss(op: Op, kb: f64) -> Self {
        Self::MemoryPeakRss { op, kb }
    }
    /// A [`Constraint::MemoryAvgRss`].
    pub fn memory_avg_rss(op: Op, kb: f64) -> Self {
        Self::MemoryAvgRss { op, kb }
    }
    /// A [`Constraint::MemoryLeaks`].
    pub fn memory_leaks(op: Op, bytes: f64) -> Self {
        Self::MemoryLeaks { op, bytes }
    }
    /// A [`Constraint::MemoryStackKb`].
    pub fn memory_stack_kb(op: Op, kb: f64) -> Self {
        Self::MemoryStackKb { op, kb }
    }
    /// A [`Constraint::MemoryHeapAllocations`].
    pub fn memory_heap_allocations(op: Op, count: i64) -> Self {
        Self::MemoryHeapAllocations { op, count }
    }
    /// A [`Constraint::CpuAvgNormalizedPct`].
    pub fn cpu_avg_normalized_pct(op: Op, pct: f64) -> Self {
        Self::CpuAvgNormalizedPct { op, pct }
    }
    /// A [`Constraint::CoverageLinePct`].
    pub fn coverage_line_pct(op: Op, pct: f64) -> Self {
        Self::CoverageLinePct { op, pct }
    }
    /// A [`Constraint::CoverageBranchPct`].
    pub fn coverage_branch_pct(op: Op, pct: f64) -> Self {
        Self::CoverageBranchPct { op, pct }
    }
    /// A [`Constraint::CoverageFunctionPct`].
    pub fn coverage_function_pct(op: Op, pct: f64) -> Self {
        Self::CoverageFunctionPct { op, pct }
    }
    /// A [`Constraint::StaticWarnings`].
    pub fn static_warnings(op: Op, value: i64) -> Self {
        Self::StaticWarnings { op, value }
    }
    /// A [`Constraint::StaticCriticalIssues`].
    pub fn static_critical_issues(op: Op, value: i64) -> Self {
        Self::StaticCriticalIssues { op, value }
    }
    /// A [`Constraint::StaticMajorIssues`].
    pub fn static_major_issues(op: Op, value: i64) -> Self {
        Self::StaticMajorIssues { op, value }
    }
    /// A [`Constraint::BinarySizeKb`].
    pub fn binary_size_kb(op: Op, kb: f64) -> Self {
        Self::BinarySizeKb { op, kb }
    }
    /// A [`Constraint::HarnessDockerOverheadMs`].
    pub fn harness_docker_overhead_ms(op: Op, ms: f64) -> Self {
        Self::HarnessDockerOverheadMs { op, ms }
    }
    /// A [`Constraint::MlAccuracy`].
    pub fn ml_accuracy(op: Op, value: f64) -> Self {
        Self::MlAccuracy { op, value }
    }
    /// A [`Constraint::MlF1Score`].
    pub fn ml_f1_score(op: Op, value: f64) -> Self {
        Self::MlF1Score { op, value }
    }
    /// A [`Constraint::MlRecall`].
    pub fn ml_recall(op: Op, value: f64) -> Self {
        Self::MlRecall { op, value }
    }
    /// A [`Constraint::MlPrecision`].
    pub fn ml_precision(op: Op, value: f64) -> Self {
        Self::MlPrecision { op, value }
    }
    /// A [`Constraint::MlMse`].
    pub fn ml_mse(op: Op, value: f64) -> Self {
        Self::MlMse { op, value }
    }
    /// A [`Constraint::MlMae`].
    pub fn ml_mae(op: Op, value: f64) -> Self {
        Self::MlMae { op, value }
    }
    /// A [`Constraint::MlR2`].
    pub fn ml_r2(op: Op, value: f64) -> Self {
        Self::MlR2 { op, value }
    }
    /// A [`Constraint::MlMape`].
    pub fn ml_mape(op: Op, value: f64) -> Self {
        Self::MlMape { op, value }
    }
    /// A [`Constraint::MlMap`].
    pub fn ml_map(op: Op, value: f64) -> Self {
        Self::MlMap { op, value }
    }
    /// A [`Constraint::MlIou`].
    pub fn ml_iou(op: Op, value: f64) -> Self {
        Self::MlIou { op, value }
    }
    /// A [`Constraint::MlOutputWithinTolerance`].
    pub fn ml_output_within_tolerance(op: Op, value: f64) -> Self {
        Self::MlOutputWithinTolerance { op, value }
    }
    /// A [`Constraint::OutputResultConsistent`].
    pub fn output_result_consistent(op: Op, value: bool) -> Self {
        Self::OutputResultConsistent { op, value }
    }
}

// -- String-based factory -----------------------------------------------------

impl Constraint {
    /// Create a constraint from its wire name, operator, and threshold.
    ///
    /// Returns `None` if `name` is not a known metric, or if the metric is
    /// boolean and `op` is neither `eq` nor `ne`.
    ///
    /// A boolean metric takes its threshold as `1.0` for `true` and `0.0` for
    /// `false`, the form the spec loader converts the YAML boolean to.
    #[expect(
        clippy::cast_possible_truncation,
        reason = "thresholds of integer metrics (return code, counts) are whole numbers"
    )]
    pub fn from_name(name: &str, op: Op, value: f64) -> Option<Self> {
        Some(match name {
            "return_code" => Self::ReturnCode { op, value: value as i64 },
            "time.avg_ms" => Self::ExecutionTime { op, ms: value },
            "time.latency_p50_ms" => Self::TimeLatencyP50Ms { op, ms: value },
            "time.latency_p95_ms" => Self::TimeLatencyP95Ms { op, ms: value },
            "time.latency_p99_ms" => Self::TimeLatencyP99Ms { op, ms: value },
            "time.throughput_fps" => Self::TimeThroughputFps { op, fps: value },
            "memory.peak_rss_kb" => Self::MemoryPeakRss { op, kb: value },
            "memory.avg_rss_kb" => Self::MemoryAvgRss { op, kb: value },
            "memory.leaks_bytes" => Self::MemoryLeaks { op, bytes: value },
            "memory.stack_kb" => Self::MemoryStackKb { op, kb: value },
            "memory.heap_allocations" => Self::MemoryHeapAllocations { op, count: value as i64 },
            "memory.asan_errors" => Self::MemoryAsanErrors { op, count: value as i64 },
            "cpu.avg_normalized_pct" => Self::CpuAvgNormalizedPct { op, pct: value },
            "coverage.line_pct" => Self::CoverageLinePct { op, pct: value },
            "coverage.branch_pct" => Self::CoverageBranchPct { op, pct: value },
            "coverage.function_pct" => Self::CoverageFunctionPct { op, pct: value },
            "static.warnings" => Self::StaticWarnings { op, value: value as i64 },
            "static.critical_issues" => Self::StaticCriticalIssues { op, value: value as i64 },
            "static.major_issues" => Self::StaticMajorIssues { op, value: value as i64 },
            "binary.size_kb" => Self::BinarySizeKb { op, kb: value },
            "harness.docker_overhead_ms" => Self::HarnessDockerOverheadMs { op, ms: value },
            "ml.accuracy" => Self::MlAccuracy { op, value },
            "ml.f1_score" => Self::MlF1Score { op, value },
            "ml.recall" => Self::MlRecall { op, value },
            "ml.precision" => Self::MlPrecision { op, value },
            "ml.mse" => Self::MlMse { op, value },
            "ml.mae" => Self::MlMae { op, value },
            "ml.r2" => Self::MlR2 { op, value },
            "ml.mape" => Self::MlMape { op, value },
            "ml.map" => Self::MlMap { op, value },
            "ml.iou" => Self::MlIou { op, value },
            "ml.output_within_tolerance" => Self::MlOutputWithinTolerance { op, value },
            "output.result_consistent" if matches!(op, Op::Eq | Op::Ne) => {
                Self::OutputResultConsistent { op, value: value > 0.0 }
            }
            _ => return None,
        })
    }
}

// -- Derived properties -------------------------------------------------------

impl Constraint {
    /// Wire name matching `JobMetrics::get()`.
    pub fn metric_name(&self) -> &'static str {
        match self {
            Self::ReturnCode { .. } => "return_code",
            Self::ExecutionTime { .. } => "time.avg_ms",
            Self::TimeLatencyP50Ms { .. } => "time.latency_p50_ms",
            Self::TimeLatencyP95Ms { .. } => "time.latency_p95_ms",
            Self::TimeLatencyP99Ms { .. } => "time.latency_p99_ms",
            Self::TimeThroughputFps { .. } => "time.throughput_fps",
            Self::MemoryPeakRss { .. } => "memory.peak_rss_kb",
            Self::MemoryAvgRss { .. } => "memory.avg_rss_kb",
            Self::MemoryLeaks { .. } => "memory.leaks_bytes",
            Self::MemoryStackKb { .. } => "memory.stack_kb",
            Self::MemoryHeapAllocations { .. } => "memory.heap_allocations",
            Self::MemoryAsanErrors { .. } => "memory.asan_errors",
            Self::CpuAvgNormalizedPct { .. } => "cpu.avg_normalized_pct",
            Self::CoverageLinePct { .. } => "coverage.line_pct",
            Self::CoverageBranchPct { .. } => "coverage.branch_pct",
            Self::CoverageFunctionPct { .. } => "coverage.function_pct",
            Self::StaticWarnings { .. } => "static.warnings",
            Self::StaticCriticalIssues { .. } => "static.critical_issues",
            Self::StaticMajorIssues { .. } => "static.major_issues",
            Self::BinarySizeKb { .. } => "binary.size_kb",
            Self::HarnessDockerOverheadMs { .. } => "harness.docker_overhead_ms",
            Self::MlAccuracy { .. } => "ml.accuracy",
            Self::MlF1Score { .. } => "ml.f1_score",
            Self::MlRecall { .. } => "ml.recall",
            Self::MlPrecision { .. } => "ml.precision",
            Self::MlMse { .. } => "ml.mse",
            Self::MlMae { .. } => "ml.mae",
            Self::MlR2 { .. } => "ml.r2",
            Self::MlMape { .. } => "ml.mape",
            Self::MlMap { .. } => "ml.map",
            Self::MlIou { .. } => "ml.iou",
            Self::MlOutputWithinTolerance { .. } => "ml.output_within_tolerance",
            Self::OutputResultConsistent { .. } => "output.result_consistent",
        }
    }

    /// `true` for the client-side accuracy metrics that are computed from
    /// `reference_outputs` (SRS-FUNC-017): `ml.accuracy`, `ml.f1_score`,
    /// `ml.recall`, `ml.precision`, `ml.mse`, `ml.mae`, `ml.r2`, `ml.mape`,
    /// `ml.map` and `ml.iou`. Without reference outputs they can never be
    /// evaluated.
    pub fn needs_reference_outputs(&self) -> bool {
        matches!(
            self,
            Self::MlAccuracy { .. }
                | Self::MlF1Score { .. }
                | Self::MlRecall { .. }
                | Self::MlPrecision { .. }
                | Self::MlMse { .. }
                | Self::MlMae { .. }
                | Self::MlR2 { .. }
                | Self::MlMape { .. }
                | Self::MlMap { .. }
                | Self::MlIou { .. }
        )
    }

    /// The workload types this constraint applies to, or `None` when it
    /// applies to every workload type. A workload-specific metric on another
    /// workload type is refused when the specification is loaded (#151).
    pub fn applicable_workloads(&self) -> Option<&'static [WorkloadType]> {
        const CLASSIFICATION: &[WorkloadType] =
            &[WorkloadType::Classification, WorkloadType::ImageClassification];
        const REGRESSION_AND_TIMESERIES: &[WorkloadType] =
            &[WorkloadType::Regression, WorkloadType::TimeSeriesForecasting];
        const OBJECT_DETECTION: &[WorkloadType] = &[WorkloadType::ObjectDetection];
        const DETECTION_AND_SEGMENTATION: &[WorkloadType] =
            &[WorkloadType::ObjectDetection, WorkloadType::PixelSegmentation];
        const REGRESSION: &[WorkloadType] = &[WorkloadType::Regression];
        const TIMESERIES: &[WorkloadType] = &[WorkloadType::TimeSeriesForecasting];
        match self {
            Self::MlAccuracy { .. }
            | Self::MlF1Score { .. }
            | Self::MlRecall { .. }
            | Self::MlPrecision { .. } => Some(CLASSIFICATION),
            Self::MlMse { .. } | Self::MlMae { .. } => Some(REGRESSION_AND_TIMESERIES),
            Self::MlR2 { .. } => Some(REGRESSION),
            Self::MlMape { .. } => Some(TIMESERIES),
            Self::MlMap { .. } => Some(OBJECT_DETECTION),
            Self::MlIou { .. } => Some(DETECTION_AND_SEGMENTATION),
            _ => None,
        }
    }

    /// Whether this constraint applies to `workload`.
    pub fn applies_to_workload(&self, workload: &WorkloadType) -> bool {
        self.applicable_workloads().is_none_or(|workloads| workloads.contains(workload))
    }

    /// `true` for `ml.output_within_tolerance`, which needs both
    /// `precision_reference` and `precision_tolerance` (SRS-FUNC-016).
    pub fn needs_precision_reference(&self) -> bool {
        matches!(self, Self::MlOutputWithinTolerance { .. })
    }

    /// `true` for `output.result_consistent`, the Runner's reproducibility
    /// indicator (SRS-REL-004). It is measured by the Runner but lives in the
    /// job response's `output` block, not in `JobMetrics`, so the orchestrator
    /// reads it from that block rather than through `JobMetrics::get`.
    pub fn is_output_indicator(&self) -> bool {
        matches!(self, Self::OutputResultConsistent { .. })
    }

    /// Returns `false` for metrics computed client-side (T-054).
    ///
    /// Client-side metrics (`ml.*`) are derived from `output.all_outputs` after the
    /// job completes and are not present in `JobMetrics`. Until T-054 is implemented
    /// these constraints always produce a failing outcome.
    pub fn is_server_side(&self) -> bool {
        !matches!(
            self,
            Self::MlAccuracy { .. }
                | Self::MlF1Score { .. }
                | Self::MlRecall { .. }
                | Self::MlPrecision { .. }
                | Self::MlMse { .. }
                | Self::MlMae { .. }
                | Self::MlR2 { .. }
                | Self::MlMape { .. }
                | Self::MlMap { .. }
                | Self::MlIou { .. }
                | Self::MlOutputWithinTolerance { .. }
        )
    }

    /// Display unit for the metric value.
    pub fn unit(&self) -> &'static str {
        match self {
            Self::ExecutionTime { .. }
            | Self::TimeLatencyP50Ms { .. }
            | Self::TimeLatencyP95Ms { .. }
            | Self::TimeLatencyP99Ms { .. }
            | Self::HarnessDockerOverheadMs { .. } => "ms",
            Self::MemoryPeakRss { .. }
            | Self::MemoryAvgRss { .. }
            | Self::MemoryStackKb { .. }
            | Self::BinarySizeKb { .. } => "KB",
            Self::MemoryLeaks { .. } => "bytes",
            Self::CpuAvgNormalizedPct { .. }
            | Self::CoverageLinePct { .. }
            | Self::CoverageBranchPct { .. }
            | Self::CoverageFunctionPct { .. } => "%",
            Self::TimeThroughputFps { .. } => "fps",
            _ => "",
        }
    }

    /// Comparison operator.
    pub fn op(&self) -> Op {
        match self {
            Self::ReturnCode { op, .. }
            | Self::ExecutionTime { op, .. }
            | Self::TimeLatencyP50Ms { op, .. }
            | Self::TimeLatencyP95Ms { op, .. }
            | Self::TimeLatencyP99Ms { op, .. }
            | Self::TimeThroughputFps { op, .. }
            | Self::MemoryPeakRss { op, .. }
            | Self::MemoryAvgRss { op, .. }
            | Self::MemoryLeaks { op, .. }
            | Self::MemoryStackKb { op, .. }
            | Self::MemoryHeapAllocations { op, .. }
            | Self::MemoryAsanErrors { op, .. }
            | Self::CpuAvgNormalizedPct { op, .. }
            | Self::CoverageLinePct { op, .. }
            | Self::CoverageBranchPct { op, .. }
            | Self::CoverageFunctionPct { op, .. }
            | Self::StaticWarnings { op, .. }
            | Self::StaticCriticalIssues { op, .. }
            | Self::StaticMajorIssues { op, .. }
            | Self::BinarySizeKb { op, .. }
            | Self::HarnessDockerOverheadMs { op, .. }
            | Self::MlAccuracy { op, .. }
            | Self::MlF1Score { op, .. }
            | Self::MlRecall { op, .. }
            | Self::MlPrecision { op, .. }
            | Self::MlMse { op, .. }
            | Self::MlMae { op, .. }
            | Self::MlR2 { op, .. }
            | Self::MlMape { op, .. }
            | Self::MlMap { op, .. }
            | Self::MlIou { op, .. }
            | Self::MlOutputWithinTolerance { op, .. }
            | Self::OutputResultConsistent { op, .. } => *op,
        }
    }

    /// Expected threshold as `f64`.
    #[expect(
        clippy::cast_precision_loss,
        reason = "integer thresholds (return code, counts) are far below 2^52 and convert exactly"
    )]
    pub fn expected(&self) -> f64 {
        match self {
            Self::ReturnCode { value, .. }
            | Self::StaticWarnings { value, .. }
            | Self::StaticCriticalIssues { value, .. }
            | Self::StaticMajorIssues { value, .. } => *value as f64,
            Self::MemoryHeapAllocations { count, .. } | Self::MemoryAsanErrors { count, .. } => {
                *count as f64
            }
            Self::ExecutionTime { ms, .. }
            | Self::TimeLatencyP50Ms { ms, .. }
            | Self::TimeLatencyP95Ms { ms, .. }
            | Self::TimeLatencyP99Ms { ms, .. }
            | Self::HarnessDockerOverheadMs { ms, .. } => *ms,
            Self::TimeThroughputFps { fps, .. } => *fps,
            Self::MemoryPeakRss { kb, .. }
            | Self::MemoryAvgRss { kb, .. }
            | Self::MemoryStackKb { kb, .. }
            | Self::BinarySizeKb { kb, .. } => *kb,
            Self::MemoryLeaks { bytes, .. } => *bytes,
            Self::CpuAvgNormalizedPct { pct, .. }
            | Self::CoverageLinePct { pct, .. }
            | Self::CoverageBranchPct { pct, .. }
            | Self::CoverageFunctionPct { pct, .. } => *pct,
            Self::MlAccuracy { value, .. }
            | Self::MlF1Score { value, .. }
            | Self::MlRecall { value, .. }
            | Self::MlPrecision { value, .. }
            | Self::MlMse { value, .. }
            | Self::MlMae { value, .. }
            | Self::MlR2 { value, .. }
            | Self::MlMape { value, .. }
            | Self::MlMap { value, .. }
            | Self::MlIou { value, .. }
            | Self::MlOutputWithinTolerance { value, .. } => *value,
            Self::OutputResultConsistent { value, .. } => {
                if *value {
                    1.0
                } else {
                    0.0
                }
            }
        }
    }
}

#[cfg(test)]
#[expect(
    clippy::float_cmp,
    reason = "values are parsed or converted exactly; tests assert exact results"
)]
mod tests {
    use super::*;

    /// Verifies: SRS-FUNC-005
    #[test]
    fn return_code_properties() {
        let c = Constraint::return_code(Op::Eq, 0);
        assert_eq!(c.metric_name(), "return_code");
        assert_eq!(c.unit(), "");
        assert_eq!(c.op(), Op::Eq);
        assert_eq!(c.expected(), 0.0);
    }

    /// Verifies: SRS-FUNC-005
    #[test]
    fn execution_time_wire_name() {
        let c = Constraint::execution_time(Op::Lte, 500.0);
        assert_eq!(c.metric_name(), "time.avg_ms");
        assert_eq!(c.unit(), "ms");
        assert_eq!(c.expected(), 500.0);
    }

    /// Verifies: SRS-FUNC-005
    #[test]
    fn memory_peak_rss_wire_name() {
        let c = Constraint::memory_peak_rss(Op::Lte, 4096.0);
        assert_eq!(c.metric_name(), "memory.peak_rss_kb");
        assert_eq!(c.unit(), "KB");
        assert_eq!(c.expected(), 4096.0);
    }

    /// Verifies: SRS-FUNC-005
    #[test]
    fn memory_leaks_wire_name() {
        let c = Constraint::memory_leaks(Op::Eq, 0.0);
        assert_eq!(c.metric_name(), "memory.leaks_bytes");
        assert_eq!(c.unit(), "bytes");
    }

    /// Verifies: SRS-FUNC-005
    #[test]
    fn cpu_avg_normalized_pct_properties() {
        let c = Constraint::cpu_avg_normalized_pct(Op::Lte, 80.0);
        assert_eq!(c.metric_name(), "cpu.avg_normalized_pct");
        assert_eq!(c.unit(), "%");
        assert_eq!(c.expected(), 80.0);
    }

    /// Verifies: SRS-FUNC-005
    #[test]
    fn coverage_line_pct_properties() {
        let c = Constraint::coverage_line_pct(Op::Gte, 80.0);
        assert_eq!(c.metric_name(), "coverage.line_pct");
        assert_eq!(c.unit(), "%");
    }

    /// Verifies: SRS-FUNC-005
    #[test]
    fn static_critical_issues_wire_name() {
        let c = Constraint::static_critical_issues(Op::Eq, 0);
        assert_eq!(c.metric_name(), "static.critical_issues");
    }

    /// Verifies: SRS-FUNC-005
    #[test]
    fn static_major_issues_wire_name() {
        let c = Constraint::static_major_issues(Op::Eq, 0);
        assert_eq!(c.metric_name(), "static.major_issues");
    }

    /// Verifies: SRS-FUNC-005
    #[test]
    fn binary_size_properties() {
        let c = Constraint::binary_size_kb(Op::Lte, 1024.0);
        assert_eq!(c.metric_name(), "binary.size_kb");
        assert_eq!(c.unit(), "KB");
    }

    /// Verifies: SRS-FUNC-005
    #[test]
    fn static_warnings_properties() {
        let c = Constraint::static_warnings(Op::Lte, 5);
        assert_eq!(c.metric_name(), "static.warnings");
    }

    /// Verifies: SRS-FUNC-004, SRS-FUNC-017
    #[test]
    fn ml_metrics_are_unitless() {
        assert_eq!(Constraint::ml_accuracy(Op::Gte, 0.9).unit(), "");
        assert_eq!(Constraint::ml_f1_score(Op::Gte, 0.9).unit(), "");
        assert_eq!(Constraint::ml_recall(Op::Gte, 0.9).unit(), "");
        assert_eq!(Constraint::ml_precision(Op::Gte, 0.9).unit(), "");
        assert_eq!(Constraint::ml_mse(Op::Lte, 1.0).unit(), "");
        assert_eq!(Constraint::ml_mae(Op::Lte, 1.0).unit(), "");
        assert_eq!(Constraint::ml_r2(Op::Gte, 0.9).unit(), "");
        assert_eq!(Constraint::ml_mape(Op::Lte, 0.05).unit(), "");
        assert_eq!(Constraint::ml_map(Op::Gte, 0.9).unit(), "");
        assert_eq!(Constraint::ml_iou(Op::Gte, 0.9).unit(), "");
    }

    /// Verifies: SRS-FUNC-017
    #[test]
    fn ml_constraints_are_not_server_side() {
        // T-054: ml.* metrics are computed client-side — the orchestrator must not
        // look them up in JobMetrics or it will always get "metric unavailable".
        for c in [
            Constraint::ml_accuracy(Op::Gte, 0.9),
            Constraint::ml_f1_score(Op::Gte, 0.9),
            Constraint::ml_recall(Op::Gte, 0.9),
            Constraint::ml_precision(Op::Gte, 0.9),
            Constraint::ml_mse(Op::Lte, 1.0),
            Constraint::ml_mae(Op::Lte, 1.0),
            Constraint::ml_r2(Op::Gte, 0.9),
            Constraint::ml_mape(Op::Lte, 0.05),
            Constraint::ml_map(Op::Gte, 0.9),
            Constraint::ml_iou(Op::Gte, 0.9),
        ] {
            assert!(!c.is_server_side(), "{} must be client-side", c.metric_name());
        }
    }

    /// Verifies: SRS-FUNC-017
    #[test]
    fn ml_metrics_declare_the_workload_types_they_apply_to() {
        let classification = [WorkloadType::Classification, WorkloadType::ImageClassification];
        for c in [
            Constraint::ml_accuracy(Op::Gte, 0.9),
            Constraint::ml_f1_score(Op::Gte, 0.9),
            Constraint::ml_recall(Op::Gte, 0.9),
            Constraint::ml_precision(Op::Gte, 0.9),
        ] {
            assert_eq!(c.applicable_workloads(), Some(classification.as_slice()));
        }
        for c in [Constraint::ml_mse(Op::Lte, 1.0), Constraint::ml_mae(Op::Lte, 1.0)] {
            assert!(c.applies_to_workload(&WorkloadType::Regression));
            assert!(c.applies_to_workload(&WorkloadType::TimeSeriesForecasting));
            assert!(!c.applies_to_workload(&WorkloadType::Classification));
        }
        assert!(Constraint::ml_r2(Op::Gte, 0.9).applies_to_workload(&WorkloadType::Regression));
        assert!(
            !Constraint::ml_r2(Op::Gte, 0.9)
                .applies_to_workload(&WorkloadType::TimeSeriesForecasting)
        );
        assert!(
            Constraint::ml_mape(Op::Lte, 0.05)
                .applies_to_workload(&WorkloadType::TimeSeriesForecasting)
        );
        assert!(!Constraint::ml_mape(Op::Lte, 0.05).applies_to_workload(&WorkloadType::Regression));
        assert!(
            Constraint::ml_map(Op::Gte, 0.5).applies_to_workload(&WorkloadType::ObjectDetection)
        );
        assert!(
            !Constraint::ml_map(Op::Gte, 0.5).applies_to_workload(&WorkloadType::PixelSegmentation)
        );
        assert!(
            Constraint::ml_iou(Op::Gte, 0.5).applies_to_workload(&WorkloadType::ObjectDetection)
        );
        assert!(
            Constraint::ml_iou(Op::Gte, 0.5).applies_to_workload(&WorkloadType::PixelSegmentation)
        );
        assert!(
            !Constraint::ml_iou(Op::Gte, 0.5).applies_to_workload(&WorkloadType::Classification)
        );
        assert_eq!(Constraint::return_code(Op::Eq, 0).applicable_workloads(), None);
        assert!(Constraint::return_code(Op::Eq, 0).applies_to_workload(&WorkloadType::Regression));
    }

    /// Verifies: SRS-FUNC-005
    #[test]
    fn all_non_ml_constraints_are_server_side() {
        let server_side = vec![
            Constraint::return_code(Op::Eq, 0),
            Constraint::execution_time(Op::Lte, 100.0),
            Constraint::memory_peak_rss(Op::Lte, 4096.0),
            Constraint::memory_leaks(Op::Eq, 0.0),
            Constraint::cpu_avg_normalized_pct(Op::Lte, 80.0),
            Constraint::coverage_line_pct(Op::Gte, 80.0),
            Constraint::static_critical_issues(Op::Eq, 0),
            Constraint::binary_size_kb(Op::Lte, 1024.0),
        ];
        for c in &server_side {
            assert!(c.is_server_side(), "{} should be server-side", c.metric_name());
        }
    }

    /// Verifies: SRS-FUNC-003
    #[test]
    fn op_display() {
        assert_eq!(Op::Lte.to_string(), "<=");
        assert_eq!(Op::Gte.to_string(), ">=");
        assert_eq!(Op::Lt.to_string(), "<");
        assert_eq!(Op::Gt.to_string(), ">");
        assert_eq!(Op::Eq.to_string(), "==");
        assert_eq!(Op::Ne.to_string(), "!=");
    }

    /// Verifies: SRS-FUNC-005
    #[test]
    fn from_name_roundtrips_all_metrics() {
        let cases: &[(&str, f64)] = &[
            ("return_code", 0.0),
            ("time.avg_ms", 500.0),
            ("time.latency_p50_ms", 50.0),
            ("time.latency_p95_ms", 90.0),
            ("time.latency_p99_ms", 100.0),
            ("time.throughput_fps", 30.0),
            ("memory.peak_rss_kb", 4096.0),
            ("memory.avg_rss_kb", 2048.0),
            ("memory.leaks_bytes", 0.0),
            ("memory.stack_kb", 64.0),
            ("memory.heap_allocations", 0.0),
            ("memory.asan_errors", 0.0),
            ("cpu.avg_normalized_pct", 80.0),
            ("coverage.line_pct", 85.0),
            ("coverage.branch_pct", 70.0),
            ("coverage.function_pct", 90.0),
            ("static.warnings", 10.0),
            ("static.critical_issues", 0.0),
            ("static.major_issues", 5.0),
            ("binary.size_kb", 1024.0),
            ("harness.docker_overhead_ms", 250.0),
            ("ml.accuracy", 0.95),
            ("ml.f1_score", 0.9),
            ("ml.recall", 0.88),
            ("ml.precision", 0.92),
            ("ml.mse", 1.0),
            ("ml.mae", 0.5),
            ("ml.r2", 0.99),
            ("ml.mape", 0.05),
            ("ml.map", 0.8),
            ("ml.iou", 0.75),
        ];
        for &(name, value) in cases {
            let c = Constraint::from_name(name, Op::Lte, value)
                .unwrap_or_else(|| panic!("from_name failed for {name}"));
            assert_eq!(c.metric_name(), name, "metric_name mismatch for {name}");
            assert_eq!(c.op(), Op::Lte);
        }
    }

    /// Verifies: SRS-FUNC-005, SRS-FUNC-004
    #[test]
    fn from_name_unknown_returns_none() {
        assert!(Constraint::from_name("no.such.metric", Op::Eq, 0.0).is_none());
        assert!(metric_kind("no.such.metric").is_none());
    }

    /// Verifies: SRS-REL-004
    #[test]
    fn result_consistent_is_a_boolean_wire_metric() {
        let c = Constraint::output_result_consistent(Op::Eq, true);
        assert_eq!(c.metric_name(), "output.result_consistent");
        assert_eq!(metric_kind(c.metric_name()), Some(MetricKind::Boolean));
        assert_eq!(c.unit(), "");
        assert_eq!(c.op(), Op::Eq);
        assert_eq!(c.expected(), 1.0);
        assert_eq!(Constraint::output_result_consistent(Op::Ne, false).expected(), 0.0);
        assert!(c.is_server_side(), "the Runner measures it, not the SQT");
        assert!(c.is_output_indicator());
        assert!(!Constraint::return_code(Op::Eq, 0).is_output_indicator());
    }

    /// Verifies: SRS-REL-004
    #[test]
    fn result_consistent_accepts_eq_and_ne_only() {
        for op in [Op::Eq, Op::Ne] {
            let c = Constraint::from_name("output.result_consistent", op, 1.0)
                .expect("eq and ne compare a boolean");
            assert_eq!(c.metric_name(), "output.result_consistent");
            assert_eq!(c.expected(), 1.0);
            let c = Constraint::from_name("output.result_consistent", op, 0.0).unwrap();
            assert_eq!(c.expected(), 0.0);
        }
        for op in [Op::Lte, Op::Gte, Op::Lt, Op::Gt] {
            assert!(
                Constraint::from_name("output.result_consistent", op, 1.0).is_none(),
                "{op} does not order booleans"
            );
        }
    }

    /// Verifies: SRS-FUNC-004
    #[test]
    fn every_known_metric_has_a_kind() {
        assert_eq!(metric_kind("return_code"), Some(MetricKind::Integer));
        assert_eq!(metric_kind("memory.asan_errors"), Some(MetricKind::Integer));
        assert_eq!(metric_kind("time.avg_ms"), Some(MetricKind::Real));
        assert_eq!(metric_kind("ml.accuracy"), Some(MetricKind::Real));
        assert_eq!(metric_kind("output.result_consistent"), Some(MetricKind::Boolean));
        for constraint in [
            Constraint::return_code(Op::Eq, 0),
            Constraint::execution_time(Op::Lte, 1.0),
            Constraint::time_latency_p50_ms(Op::Lte, 1.0),
            Constraint::time_latency_p95_ms(Op::Lte, 1.0),
            Constraint::time_latency_p99_ms(Op::Lte, 1.0),
            Constraint::time_throughput_fps(Op::Gte, 1.0),
            Constraint::memory_peak_rss(Op::Lte, 1.0),
            Constraint::memory_avg_rss(Op::Lte, 1.0),
            Constraint::memory_leaks(Op::Lte, 1.0),
            Constraint::memory_stack_kb(Op::Lte, 1.0),
            Constraint::memory_heap_allocations(Op::Lte, 1),
            Constraint::cpu_avg_normalized_pct(Op::Lte, 1.0),
            Constraint::coverage_line_pct(Op::Gte, 1.0),
            Constraint::coverage_branch_pct(Op::Gte, 1.0),
            Constraint::coverage_function_pct(Op::Gte, 1.0),
            Constraint::static_warnings(Op::Lte, 1),
            Constraint::static_critical_issues(Op::Eq, 0),
            Constraint::static_major_issues(Op::Lte, 1),
            Constraint::binary_size_kb(Op::Lte, 1.0),
            Constraint::harness_docker_overhead_ms(Op::Lte, 1.0),
            Constraint::ml_accuracy(Op::Gte, 0.9),
            Constraint::ml_f1_score(Op::Gte, 0.9),
            Constraint::ml_recall(Op::Gte, 0.9),
            Constraint::ml_precision(Op::Gte, 0.9),
            Constraint::ml_mse(Op::Lte, 1.0),
            Constraint::ml_mae(Op::Lte, 1.0),
            Constraint::ml_r2(Op::Gte, 0.9),
            Constraint::ml_mape(Op::Lte, 0.05),
            Constraint::ml_map(Op::Gte, 0.8),
            Constraint::ml_iou(Op::Gte, 0.75),
            Constraint::ml_output_within_tolerance(Op::Eq, 1.0),
            Constraint::output_result_consistent(Op::Eq, true),
        ] {
            assert!(
                metric_kind(constraint.metric_name()).is_some(),
                "{} has no MetricKind",
                constraint.metric_name()
            );
        }
    }

    /// Verifies: SRS-FUNC-016, SRS-FUNC-017
    #[test]
    fn ml_reference_requirements_are_identified() {
        assert!(Constraint::ml_accuracy(Op::Gte, 0.9).needs_reference_outputs());
        assert!(Constraint::ml_f1_score(Op::Gte, 0.9).needs_reference_outputs());
        assert!(Constraint::ml_recall(Op::Gte, 0.9).needs_reference_outputs());
        assert!(Constraint::ml_precision(Op::Gte, 0.9).needs_reference_outputs());
        assert!(Constraint::ml_mse(Op::Lte, 1.0).needs_reference_outputs());
        assert!(Constraint::ml_mae(Op::Lte, 1.0).needs_reference_outputs());
        assert!(Constraint::ml_r2(Op::Gte, 0.9).needs_reference_outputs());
        assert!(Constraint::ml_mape(Op::Lte, 0.05).needs_reference_outputs());
        assert!(Constraint::ml_map(Op::Gte, 0.8).needs_reference_outputs());
        assert!(Constraint::ml_iou(Op::Gte, 0.75).needs_reference_outputs());
        assert!(!Constraint::ml_output_within_tolerance(Op::Eq, 1.0).needs_reference_outputs());
        assert!(Constraint::ml_output_within_tolerance(Op::Eq, 1.0).needs_precision_reference());
        assert!(!Constraint::ml_accuracy(Op::Gte, 0.9).needs_precision_reference());
    }

    // --- Cross-module contract (AD-013) --------------------------------------

    /// Verifies: SRS-FUNC-005
    #[test]
    fn server_metric_names_recognized_by_job_metrics_get() {
        // Every metric name returned by metric_name() for a server-side constraint
        // must be a key recognized by JobMetrics::get(). If they diverge, the
        // orchestrator silently produces "metric unavailable" failing outcomes for
        // every run — the qualification tool appears to work but measures nothing.
        //
        // ml.* metrics are excluded: they are computed client-side from
        // output.all_outputs (T-054) and are intentionally absent from JobMetrics.
        use sqt_types::JobMetrics;

        let server_side = vec![
            Constraint::return_code(Op::Eq, 0),
            Constraint::execution_time(Op::Lte, 100.0),
            Constraint::time_latency_p50_ms(Op::Lte, 50.0),
            Constraint::time_latency_p95_ms(Op::Lte, 90.0),
            Constraint::time_latency_p99_ms(Op::Lte, 100.0),
            Constraint::time_throughput_fps(Op::Gte, 10.0),
            Constraint::memory_peak_rss(Op::Lte, 4096.0),
            Constraint::memory_avg_rss(Op::Lte, 2048.0),
            Constraint::memory_leaks(Op::Eq, 0.0),
            Constraint::memory_stack_kb(Op::Lte, 64.0),
            Constraint::memory_heap_allocations(Op::Lte, 1000),
            Constraint::cpu_avg_normalized_pct(Op::Lte, 80.0),
            Constraint::coverage_line_pct(Op::Gte, 80.0),
            Constraint::coverage_branch_pct(Op::Gte, 70.0),
            Constraint::coverage_function_pct(Op::Gte, 75.0),
            Constraint::static_warnings(Op::Lte, 10),
            Constraint::static_critical_issues(Op::Eq, 0),
            Constraint::static_major_issues(Op::Lte, 5),
            Constraint::binary_size_kb(Op::Lte, 1024.0),
            Constraint::harness_docker_overhead_ms(Op::Lte, 500.0),
        ];

        // Fully-populated metrics so get() returns Some for every valid name.
        let metrics = JobMetrics {
            return_code: Some(0),
            time_avg_ms: Some(87.3),
            time_latency_p50_ms: Some(50.0),
            time_latency_p95_ms: Some(90.0),
            time_latency_p99_ms: Some(100.0),
            time_throughput_fps: Some(30.0),
            memory_peak_rss_kb: Some(4096.0),
            memory_avg_rss_kb: Some(2048.0),
            memory_leaks_bytes: Some(0),
            memory_stack_kb: Some(48.0),
            memory_heap_allocations: Some(0),
            cpu_avg_normalized_pct: Some(24.3),
            coverage_line_pct: Some(87.2),
            coverage_branch_pct: Some(72.1),
            coverage_function_pct: Some(95.0),
            static_warnings: Some(1),
            static_critical_issues: Some(0),
            static_major_issues: Some(3),
            binary_size_kb: Some(412.0),
            harness_docker_overhead_ms: Some(180.0),
            ..Default::default()
        };

        for constraint in &server_side {
            let name = constraint.metric_name();
            assert!(
                metrics.get(name).is_some(),
                "Constraint::metric_name() returned '{name}' but JobMetrics::get('{name}') \
                 returned None — this constraint can never be evaluated, only silently failed"
            );
        }
    }
}
