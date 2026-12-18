// SPDX-FileCopyrightText: 2026 Ateleris GmbH
// SPDX-License-Identifier: ESA-PL-permissive-2.4

//! Data types of the Runner API contract (`job-api.openapi.yaml`), shared by
//! the Orchestrator (`sqt-reporter`) and the reference Runner (`sqt-runner`).
//!
//! Field names and wire names follow the contract exactly. Response types
//! reject unknown fields (`deny_unknown_fields`), so a Runner response that
//! does not conform to the contract fails to deserialise (SRS-IF-007).

use std::collections::HashMap;

pub mod build_info;
pub mod canonical;

use serde::{Deserialize, Serialize};

// ---------------------------------------------------------------------------
// Enumerations
// ---------------------------------------------------------------------------

/// The kind of ML workload a job runs. It tells the Runner how to interpret
/// the job input and what output to produce (SRS-FUNC-019).
#[derive(Debug, Clone, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WorkloadType {
    /// Images in, bounding boxes and class labels out.
    ObjectDetection,
    /// Images in, a class label and confidence out.
    #[default]
    ImageClassification,
    /// Images in, a per-pixel mask out.
    PixelSegmentation,
    /// Feature vectors in, a class label out.
    Classification,
    /// Feature vectors in, a scalar value out.
    Regression,
    /// A time series in, a forecast sequence out.
    TimeSeriesForecasting,
}

impl WorkloadType {
    /// The `output.type` of a job of this workload type: the contract's fixed
    /// mapping, which the Runner applies so the field is derived, not free
    /// (contract 3.0, #53, SRS-FUNC-019).
    pub fn output_type(&self) -> OutputType {
        match self {
            Self::ImageClassification | Self::Classification => OutputType::ClassificationLabels,
            Self::ObjectDetection => OutputType::BoundingBoxes,
            Self::PixelSegmentation => OutputType::SegmentationMasks,
            Self::Regression => OutputType::RegressionValues,
            Self::TimeSeriesForecasting => OutputType::TimeseriesPredictions,
        }
    }
}

/// Semantic type of a job's model outputs, derived from its
/// [`WorkloadType`] by the contract's fixed mapping (#53). A closed enum: a
/// value outside it fails to deserialise (SRS-IF-007).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OutputType {
    /// One `{label, confidence}` per input item (`image_classification`,
    /// `classification`).
    ClassificationLabels,
    /// One array of `{label, confidence, x, y, w, h}` per input item
    /// (`object_detection`).
    BoundingBoxes,
    /// One base64-encoded PNG mask per input item (`pixel_segmentation`).
    SegmentationMasks,
    /// One number per input item (`regression`).
    RegressionValues,
    /// One array of numbers per input item (`time_series_forecasting`).
    TimeseriesPredictions,
}

/// Instrumentation the Runner attaches to the binary under test; one per job.
/// Instrumented runs are slower, so their timing is not comparable with
/// uninstrumented runs.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Instrumentation {
    /// No instrumentation (default).
    #[default]
    None,
    /// `AddressSanitizer`: memory errors such as overflows and use-after-free.
    Asan,
    /// Valgrind memcheck: reports `memory.leaks_bytes`.
    Valgrind,
    /// GNU gprof call-graph profile; no effect on memory metrics.
    Gprof,
    /// gcov: the binary is built for coverage and the job reports
    /// `coverage.*`, which no other value reports (#103).
    Coverage,
}

/// How the Runner schedules repetitions and which timing metrics it fills.
#[derive(Debug, Clone, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum MeasurementMode {
    /// Each inference call is timed on its own: `time.avg_ms` and the latency
    /// percentiles (default).
    #[default]
    Latency,
    /// The Runner maximises pipeline utilisation and reports `time.throughput_fps`.
    Throughput,
}

/// State of a job on the Runner. `Complete`, `TimedOut`, `Failed` and
/// `Cancelled` are terminal.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum JobStatus {
    /// Queued behind the job that is running.
    Accepted,
    /// Executing its repetitions.
    Running,
    /// All repetitions finished; metrics and outputs are final.
    Complete,
    /// The binary's runs exceeded `timeout_secs` and were stopped: an
    /// ordinary run outcome, not an infrastructure failure (#68). `error`
    /// says what timed out; metrics hold what was measured before.
    TimedOut,
    /// Infrastructure failure: the job could not run. `error` says why.
    Failed,
    /// Stopped on the client's request before it finished, queued or
    /// running (`POST /api/v1/jobs/{job_id}/cancel`, SRS-OPS-008, #63).
    /// Nothing measured is reported.
    Cancelled,
}

impl JobStatus {
    /// Whether the job has reached a final state, so polling can stop (SRS-IF-003).
    pub fn is_terminal(&self) -> bool {
        matches!(self, Self::Complete | Self::TimedOut | Self::Failed | Self::Cancelled)
    }
}

// ---------------------------------------------------------------------------
// Request types
// ---------------------------------------------------------------------------

/// Encoding of [`JobInput::data`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum InputEncoding {
    /// `data` is the input itself as a UTF-8 string.
    Utf8,
    /// `data` is standard base64 (RFC 4648, with padding) of arbitrary bytes.
    Base64,
}

/// Inline input of a job (contract 3.0).
///
/// The bytes travel with the request: there is no Runner-side input state,
/// no dataset reference and no path on the Runner host. The Runner decodes
/// the data, writes it to a file in the job workspace and hands that file to
/// the binary as its configuration says. The Runner's `max_input_bytes` limit
/// applies to the decoded bytes.
///
/// `deny_unknown_fields` implements SRS-IF-007.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct JobInput {
    /// How [`data`](Self::data) encodes the input bytes.
    pub encoding: InputEncoding,
    /// The input, encoded as `encoding` says.
    pub data: String,
}

/// Body for `POST /api/v1/jobs`.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct JobRequest {
    /// Workload type of the job.
    pub use_case: WorkloadType,
    /// Inline input data; `None` when the job has no input.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub input: Option<JobInput>,
    /// How often the binary is run on the same input; metrics are aggregated
    /// over all repetitions. Defaults to 1.
    #[serde(default = "default_repetitions")]
    pub repetitions: u32,
    /// Instrumentation to attach (default: none).
    #[serde(default)]
    pub instrumentation: Instrumentation,
    /// Measurement mode (default: latency).
    #[serde(default)]
    pub mode: MeasurementMode,
    /// Calls made before measurement starts; their results are discarded.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub warmup_repetitions: Option<u32>,
    /// Upper bound in seconds for the binary's runs, warm-up included; when
    /// it is exceeded the job ends `timed_out`. Building the binary and the
    /// measurement tools have bounds of the Runner's own. `None` lets the
    /// Runner choose.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub timeout_secs: Option<u64>,
    /// Free key-value metadata, echoed back in the job status.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tags: Option<HashMap<String, String>>,
}

fn default_repetitions() -> u32 {
    1
}

// ---------------------------------------------------------------------------
// Accepted response
// ---------------------------------------------------------------------------

/// Response body for `POST /api/v1/jobs` (202 Accepted).
///
/// `JobAccepted.status`: the contract allows only `accepted`, so any other
/// value fails to parse (SRS-IF-007).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum AcceptedStatus {
    /// The job is queued.
    #[default]
    Accepted,
}

/// `deny_unknown_fields` implements SRS-IF-007: unknown fields in a Runner
/// response are rejected as a schema violation rather than silently ignored.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct JobAccepted {
    /// Identifier for polling the job.
    pub job_id: String,
    /// Always `accepted`.
    pub status: AcceptedStatus,
    /// Position in the execution queue; 1 means next.
    pub queue_position: u32,
    /// Submission time, RFC 3339.
    pub created_at: String,
}

// ---------------------------------------------------------------------------
// Hardware descriptor
// ---------------------------------------------------------------------------

/// Primary compute element of the hardware that executed a job
/// (`HardwareInfo.type`). The contract closes the set; any other value fails
/// to parse (SRS-IF-007).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum HardwareType {
    /// General-purpose processor.
    Cpu,
    /// Graphics processor.
    Gpu,
    /// Field-programmable gate array.
    Fpga,
    /// Neural processing unit.
    Npu,
    /// Anything else, and the value when the Runner does not describe its
    /// hardware.
    #[default]
    Other,
}

/// Hardware descriptor embedded in `JobStatusResponse`.
///
/// `deny_unknown_fields` implements SRS-IF-007.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HardwareInfo {
    /// Primary compute element; `other` when the Runner does not describe
    /// its hardware.
    #[serde(rename = "type")]
    pub hw_type: HardwareType,
    /// Human-readable hardware model.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    /// Number of compute units; the basis of `cpu.avg_normalized_pct`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cores: Option<u32>,
    /// Total available memory in kilobytes.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub memory_total_kb: Option<u64>,
    /// Attached accelerator, if inference does not run on the primary element.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub accelerator_model: Option<String>,
    /// Clock of the primary compute element in MHz.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub clock_mhz: Option<f64>,
    /// Operating system or runtime on the target, e.g. `RTEMS 6`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub os: Option<String>,
}

impl Default for HardwareInfo {
    fn default() -> Self {
        Self {
            hw_type: HardwareType::Other,
            model: None,
            cores: None,
            memory_total_kb: None,
            accelerator_model: None,
            clock_mhz: None,
            os: None,
        }
    }
}

// ---------------------------------------------------------------------------
// Unified metrics (all fields nullable; null = tool unavailable)
// ---------------------------------------------------------------------------

/// Deserialize an `Option` field that must be present on the wire: a missing
/// key is a schema violation (the contract's `required` lists every
/// `JobMetrics` key), while an explicit `null` becomes `None` (SRS-IF-007).
fn deserialize_required_nullable<'de, D, T>(deserializer: D) -> Result<Option<T>, D::Error>
where
    D: serde::Deserializer<'de>,
    T: Deserialize<'de>,
{
    Option::<T>::deserialize(deserializer)
}

/// Aggregated metrics returned in `JobStatusResponse`.
///
/// `deny_unknown_fields` implements SRS-IF-007: an unrecognised metric key in
/// a Runner response is treated as a schema violation (the affected job is
/// recorded as infrastructure-failed) rather than silently dropped.
///
/// Note: this means adding a new metric field to the Runner without a
/// corresponding update to this struct will fail deserialization. This is
/// intentional — it enforces that both sides of the API contract are kept
/// in sync.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct JobMetrics {
    /// Exit code of the last repetition; 0 is success.
    #[serde(deserialize_with = "deserialize_required_nullable")]
    pub return_code: Option<i64>,

    /// Average execution time per repetition in milliseconds: the binary's own
    /// elapsed time, without container overhead.
    #[serde(rename = "time.avg_ms", deserialize_with = "deserialize_required_nullable")]
    pub time_avg_ms: Option<f64>,
    /// Median latency in milliseconds; needs at least 2 repetitions in latency mode.
    #[serde(rename = "time.latency_p50_ms", deserialize_with = "deserialize_required_nullable")]
    pub time_latency_p50_ms: Option<f64>,
    /// 95th-percentile latency in milliseconds; needs at least 20 repetitions.
    #[serde(rename = "time.latency_p95_ms", deserialize_with = "deserialize_required_nullable")]
    pub time_latency_p95_ms: Option<f64>,
    /// 99th-percentile latency in milliseconds; needs at least 100 repetitions.
    #[serde(rename = "time.latency_p99_ms", deserialize_with = "deserialize_required_nullable")]
    pub time_latency_p99_ms: Option<f64>,
    /// Inferences per second; throughput mode only.
    #[serde(rename = "time.throughput_fps", deserialize_with = "deserialize_required_nullable")]
    pub time_throughput_fps: Option<f64>,
    /// Time from process start to the first inference call in milliseconds.
    #[serde(rename = "time.startup_ms", deserialize_with = "deserialize_required_nullable")]
    pub time_startup_ms: Option<f64>,
    /// Duration of the first (cold) inference call in milliseconds.
    #[serde(
        rename = "time.first_inference_ms",
        deserialize_with = "deserialize_required_nullable"
    )]
    pub time_first_inference_ms: Option<f64>,

    /// Average resident set size across repetitions in kilobytes.
    #[serde(rename = "memory.avg_rss_kb", deserialize_with = "deserialize_required_nullable")]
    pub memory_avg_rss_kb: Option<f64>,
    /// Peak resident set size across repetitions in kilobytes.
    #[serde(rename = "memory.peak_rss_kb", deserialize_with = "deserialize_required_nullable")]
    pub memory_peak_rss_kb: Option<f64>,
    /// Bytes leaked according to Valgrind memcheck; `null` unless the job ran
    /// with `instrumentation: valgrind`.
    #[serde(rename = "memory.leaks_bytes", deserialize_with = "deserialize_required_nullable")]
    pub memory_leaks_bytes: Option<i64>,
    /// Distinct errors `AddressSanitizer` reported (memory leaks found by
    /// `LeakSanitizer` included); 0 = none. `null` unless the job ran with
    /// `instrumentation: asan`. The errors are listed in
    /// [`JobStatusResponse::asan_findings`].
    #[serde(rename = "memory.asan_errors", deserialize_with = "deserialize_required_nullable")]
    pub memory_asan_errors: Option<i64>,
    /// Peak stack usage in kilobytes.
    #[serde(rename = "memory.stack_kb", deserialize_with = "deserialize_required_nullable")]
    pub memory_stack_kb: Option<f64>,
    /// Heap allocation calls across all repetitions.
    #[serde(
        rename = "memory.heap_allocations",
        deserialize_with = "deserialize_required_nullable"
    )]
    pub memory_heap_allocations: Option<i64>,

    /// Average CPU use as a share of all cores, 0 to 100 %.
    #[serde(rename = "cpu.avg_normalized_pct", deserialize_with = "deserialize_required_nullable")]
    pub cpu_avg_normalized_pct: Option<f64>,

    /// Line coverage, 0 to 100 %; only for `instrumentation: coverage`.
    #[serde(rename = "coverage.line_pct", deserialize_with = "deserialize_required_nullable")]
    pub coverage_line_pct: Option<f64>,
    /// Branch coverage, 0 to 100 %; only for `instrumentation: coverage`.
    #[serde(rename = "coverage.branch_pct", deserialize_with = "deserialize_required_nullable")]
    pub coverage_branch_pct: Option<f64>,
    /// Function coverage, 0 to 100 %; only for `instrumentation: coverage`.
    #[serde(rename = "coverage.function_pct", deserialize_with = "deserialize_required_nullable")]
    pub coverage_function_pct: Option<f64>,
    /// Source lines executed; only for `instrumentation: coverage`.
    #[serde(rename = "coverage.lines_covered", deserialize_with = "deserialize_required_nullable")]
    pub coverage_lines_covered: Option<i64>,
    /// Instrumented source lines; only for `instrumentation: coverage`.
    #[serde(rename = "coverage.lines_total", deserialize_with = "deserialize_required_nullable")]
    pub coverage_lines_total: Option<i64>,

    /// Warnings from static analysers such as cppcheck.
    #[serde(rename = "static.warnings", deserialize_with = "deserialize_required_nullable")]
    pub static_warnings: Option<i64>,
    /// CRITICAL-severity `SonarQube` issues.
    #[serde(rename = "static.critical_issues", deserialize_with = "deserialize_required_nullable")]
    pub static_critical_issues: Option<i64>,
    /// MAJOR-severity `SonarQube` issues.
    #[serde(rename = "static.major_issues", deserialize_with = "deserialize_required_nullable")]
    pub static_major_issues: Option<i64>,

    /// Size of the binary on disk in kilobytes.
    #[serde(rename = "binary.size_kb", deserialize_with = "deserialize_required_nullable")]
    pub binary_size_kb: Option<f64>,

    /// Harness/Docker overhead (outer `docker run` wall clock − the binary's
    /// own elapsed time), in milliseconds. Diagnostic: lets the reporter see
    /// how much of a naive wall-clock measurement is container lifecycle rather
    /// than the workload (SRS-FUNC-005). `null` when it could not be measured.
    #[serde(
        rename = "harness.docker_overhead_ms",
        deserialize_with = "deserialize_required_nullable"
    )]
    pub harness_docker_overhead_ms: Option<f64>,

    /// Average power draw during inference in watts.
    #[serde(rename = "power.avg_watts", deserialize_with = "deserialize_required_nullable")]
    pub power_avg_watts: Option<f64>,
    /// Peak power draw across repetitions in watts.
    #[serde(rename = "power.peak_watts", deserialize_with = "deserialize_required_nullable")]
    pub power_peak_watts: Option<f64>,

    /// Average die or board temperature in degrees Celsius.
    #[serde(
        rename = "hardware.temperature_celsius",
        deserialize_with = "deserialize_required_nullable"
    )]
    pub hardware_temperature_celsius: Option<f64>,
}

impl JobMetrics {
    /// Check the numeric bounds of the contract on every non-null metric
    /// (SRS-IF-007): counts, durations and sizes are non-negative and
    /// percentages lie in 0..=100. `null` means "not measured" and is always
    /// accepted. The first violation is returned as a message naming the
    /// metric and its value.
    ///
    /// # Errors
    ///
    /// Returns a message naming the metric and its value when a non-null
    /// metric lies outside its contract bound.
    pub fn validate_bounds(&self) -> Result<(), String> {
        fn non_negative_f64(name: &str, value: Option<f64>) -> Result<(), String> {
            match value {
                Some(v) if !v.is_finite() || v < 0.0 => {
                    Err(format!("metric `{name}` must be at least 0, got {v}"))
                }
                _ => Ok(()),
            }
        }
        fn non_negative_i64(name: &str, value: Option<i64>) -> Result<(), String> {
            match value {
                Some(v) if v < 0 => Err(format!("metric `{name}` must be at least 0, got {v}")),
                _ => Ok(()),
            }
        }
        fn percentage(name: &str, value: Option<f64>) -> Result<(), String> {
            match value {
                Some(v) if !(0.0..=100.0).contains(&v) => {
                    Err(format!("metric `{name}` must be between 0 and 100, got {v}"))
                }
                _ => Ok(()),
            }
        }

        for (name, value) in [
            ("time.avg_ms", self.time_avg_ms),
            ("time.latency_p50_ms", self.time_latency_p50_ms),
            ("time.latency_p95_ms", self.time_latency_p95_ms),
            ("time.latency_p99_ms", self.time_latency_p99_ms),
            ("time.throughput_fps", self.time_throughput_fps),
            ("time.startup_ms", self.time_startup_ms),
            ("time.first_inference_ms", self.time_first_inference_ms),
            ("memory.avg_rss_kb", self.memory_avg_rss_kb),
            ("memory.peak_rss_kb", self.memory_peak_rss_kb),
            ("memory.stack_kb", self.memory_stack_kb),
            ("binary.size_kb", self.binary_size_kb),
            ("harness.docker_overhead_ms", self.harness_docker_overhead_ms),
            ("power.avg_watts", self.power_avg_watts),
            ("power.peak_watts", self.power_peak_watts),
        ] {
            non_negative_f64(name, value)?;
        }
        for (name, value) in [
            ("memory.leaks_bytes", self.memory_leaks_bytes),
            ("memory.asan_errors", self.memory_asan_errors),
            ("memory.heap_allocations", self.memory_heap_allocations),
            ("coverage.lines_covered", self.coverage_lines_covered),
            ("coverage.lines_total", self.coverage_lines_total),
            ("static.warnings", self.static_warnings),
            ("static.critical_issues", self.static_critical_issues),
            ("static.major_issues", self.static_major_issues),
        ] {
            non_negative_i64(name, value)?;
        }
        for (name, value) in [
            ("cpu.avg_normalized_pct", self.cpu_avg_normalized_pct),
            ("coverage.line_pct", self.coverage_line_pct),
            ("coverage.branch_pct", self.coverage_branch_pct),
            ("coverage.function_pct", self.coverage_function_pct),
        ] {
            percentage(name, value)?;
        }
        Ok(())
    }
    /// Look up a metric value by its wire name. Returns `None` when the field
    /// is absent or the name is unknown.
    #[expect(
        clippy::cast_precision_loss,
        reason = "integer metrics (return code, counts) are far below 2^52 and convert exactly"
    )]
    pub fn get(&self, name: &str) -> Option<f64> {
        match name {
            "return_code" => self.return_code.map(|v| v as f64),
            "time.avg_ms" => self.time_avg_ms,
            "time.latency_p50_ms" => self.time_latency_p50_ms,
            "time.latency_p95_ms" => self.time_latency_p95_ms,
            "time.latency_p99_ms" => self.time_latency_p99_ms,
            "time.throughput_fps" => self.time_throughput_fps,
            "time.startup_ms" => self.time_startup_ms,
            "time.first_inference_ms" => self.time_first_inference_ms,
            "memory.avg_rss_kb" => self.memory_avg_rss_kb,
            "memory.peak_rss_kb" => self.memory_peak_rss_kb,
            "memory.leaks_bytes" => self.memory_leaks_bytes.map(|v| v as f64),
            "memory.asan_errors" => self.memory_asan_errors.map(|v| v as f64),
            "memory.stack_kb" => self.memory_stack_kb,
            "memory.heap_allocations" => self.memory_heap_allocations.map(|v| v as f64),
            "cpu.avg_normalized_pct" => self.cpu_avg_normalized_pct,
            "coverage.line_pct" => self.coverage_line_pct,
            "coverage.branch_pct" => self.coverage_branch_pct,
            "coverage.function_pct" => self.coverage_function_pct,
            "coverage.lines_covered" => self.coverage_lines_covered.map(|v| v as f64),
            "coverage.lines_total" => self.coverage_lines_total.map(|v| v as f64),
            "static.warnings" => self.static_warnings.map(|v| v as f64),
            "static.critical_issues" => self.static_critical_issues.map(|v| v as f64),
            "static.major_issues" => self.static_major_issues.map(|v| v as f64),
            "binary.size_kb" => self.binary_size_kb,
            "harness.docker_overhead_ms" => self.harness_docker_overhead_ms,
            "power.avg_watts" => self.power_avg_watts,
            "power.peak_watts" => self.power_peak_watts,
            "hardware.temperature_celsius" => self.hardware_temperature_celsius,
            _ => None,
        }
    }
}

// ---------------------------------------------------------------------------
// Model output
// ---------------------------------------------------------------------------

/// One distinct error `AddressSanitizer` reported (`instrumentation: asan`).
///
/// `deny_unknown_fields` implements SRS-IF-007.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AsanFinding {
    /// `ASan`'s error type, e.g. `heap-buffer-overflow`, `heap-use-after-free`,
    /// `double-free`; `memory-leak` for a leak `LeakSanitizer` found.
    #[serde(rename = "type")]
    pub kind: String,
    /// The faulting access, e.g. `READ of size 4`, where `ASan` reports one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub access: Option<String>,
    /// Where it happened: the function and `file:line` of the first frame
    /// in the program, if symbols are available.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub location: Option<String>,
    /// `ASan`'s one-line summary of the error, verbatim.
    pub summary: String,
}

/// A profile of the binary's run (`instrumentation: gprof`).
///
/// `deny_unknown_fields` implements SRS-IF-007.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Profile {
    /// Format of `content`; `gprof-flat` is gprof's flat profile as text.
    pub format: String,
    /// The profile itself.
    pub content: String,
}

/// Model output block embedded in `JobStatusResponse`.
///
/// `deny_unknown_fields` implements SRS-IF-007.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct JobOutput {
    /// Semantic type of the outputs, derived from the job's `use_case`.
    #[serde(rename = "type")]
    pub output_type: OutputType,
    /// Whether all repetitions produced bit-identical outputs (SRS-REL-004).
    pub result_consistent: bool,
    /// One output per input item, not per repetition.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub outputs: Option<Vec<serde_json::Value>>,
    /// SHA-256 of the canonical JSON (RFC 8785) of `outputs`; see
    /// [`canonical::outputs_checksum`].
    #[serde(skip_serializing_if = "Option::is_none")]
    pub outputs_checksum: Option<String>,
}

/// Why a measurement tool left its metrics `null` (contract 3.0, #160): the
/// tool's name and a human-readable reason. `JobStatusResponse.tool_errors` is
/// the list of them; a job that completes with every tool working has none.
///
/// `deny_unknown_fields` implements SRS-IF-007.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ToolError {
    /// The tool that could not measure. The reference Runner uses its
    /// collector names: `valgrind`, `asan`, `gprof`, `lcov` (coverage),
    /// `static_analysis`, `sonarqube`, `binary_size`. A Runner may use names
    /// of its own.
    pub tool: String,
    /// What went wrong, e.g. a tool that was missing, failed or exceeded its
    /// time bound.
    pub reason: String,
}

// ---------------------------------------------------------------------------
// Status response
// ---------------------------------------------------------------------------

/// Response body for `GET /api/v1/jobs/{job_id}`.
///
/// `deny_unknown_fields` implements SRS-IF-007: unknown fields from the Runner
/// cause deserialization to fail, which the API client maps to an
/// infrastructure-failed outcome for the affected job.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct JobStatusResponse {
    /// Identifier from the submission.
    pub job_id: String,
    /// Workload type of the job.
    pub use_case: WorkloadType,
    /// Measurement mode of the job.
    pub mode: MeasurementMode,
    /// Repetitions requested.
    pub repetitions: u32,
    /// Current state.
    pub status: JobStatus,
    /// Non-null only while `status == "accepted"` (queued, not yet running).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub queue_position: Option<u32>,
    /// Submission time, RFC 3339.
    pub created_at: String,
    /// Start of execution; absent while queued.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub started_at: Option<String>,
    /// End of execution; present only in terminal states.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub completed_at: Option<String>,
    /// Why the job did not complete; present only when it `failed` or
    /// `timed_out` (SRS-REL-003, #65).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<JobError>,
    /// Metadata from the request, echoed unchanged.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tags: Option<HashMap<String, String>>,
    /// Hardware that executed the job; absent while queued.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hardware: Option<HardwareInfo>,
    /// Aggregated metrics; all `None` until the job has run.
    #[serde(default)]
    pub metrics: JobMetrics,
    /// Model outputs; absent while the job is running.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub output: Option<JobOutput>,
    /// The errors `AddressSanitizer` reported, one per distinct error; only
    /// for `instrumentation: asan`, once the job has run.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub asan_findings: Option<Vec<AsanFinding>>,
    /// The binary's profile; only for `instrumentation: gprof`, once the job
    /// has run and when the profile could be produced.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub profile: Option<Profile>,
    /// The measurement tools that could not measure this job (#160, contract
    /// 3.0): each entry names the tool and why its metrics are `null`. Always
    /// present; empty when every tool worked.
    pub tool_errors: Vec<ToolError>,
}

// ---------------------------------------------------------------------------
// Version response
// ---------------------------------------------------------------------------

/// Response body for `GET /api/v1/version`.
///
/// `deny_unknown_fields` implements SRS-IF-007.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct VersionResponse {
    /// API major.minor version string, e.g. `"3.0"`.
    pub api_version: String,
    /// Crate version of the runner binary (from `CARGO_PKG_VERSION`), with
    /// the build stamp — `git describe` and commit — where the binary carries
    /// one (SRS-CDR-001).
    pub runner_version: String,
    /// Identifier of the target hardware the binary under test runs on, as
    /// configured in the runner, e.g. `"gr740-leon4"`. The report's target
    /// hardware identifier (SRS-DATA-003).
    pub target_id: String,
    /// Operating system of the target the binary under test runs on, e.g.
    /// `"linux"` or `"RTEMS 6"`. The report's target OS identifier
    /// (SRS-DATA-003); for the reference Runner, the host OS.
    pub os: String,
    /// Versions of key tools available on the runner, e.g. `{"onnxruntime": "1.17"}`.
    pub toolchain_versions: std::collections::HashMap<String, String>,
    /// How many jobs the Runner executes at the same time, if it declares
    /// it. The Orchestrator then keeps no more jobs than this in flight
    /// (SRS-PERF-002). Absent: the Runner makes no statement.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_concurrent_jobs: Option<u32>,
    /// Largest job input the Runner accepts, in decoded bytes (the size of
    /// [`JobInput::data`] after UTF-8 encoding or base64 decoding). A larger
    /// input is refused with 400 `VALIDATION_ERROR`; SQT Reporter refuses it
    /// before submitting any job.
    pub max_input_bytes: u64,
}

// ---------------------------------------------------------------------------
// GET /api/v1/health
// ---------------------------------------------------------------------------

/// Overall runner health (`GET /api/v1/health`).
///
/// `healthy` (200): all checks passed. `degraded` (200): core functionality
/// operational but a non-critical check (docs) failed. `unhealthy` (503): a
/// critical check failed — do not submit jobs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HealthStatus {
    /// All checks passed (HTTP 200).
    Healthy,
    /// Operational, but a non-critical check failed (HTTP 200).
    Degraded,
    /// A critical check failed; do not submit jobs (HTTP 503).
    Unhealthy,
}

/// Result of an individual health check.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HealthCheckValue {
    /// Check passed.
    Ok,
    /// The checked resource (directory, etc.) is absent.
    Missing,
    /// The resource is optional and not configured on this runner.
    NotConfigured,
    /// Check could not be completed (unexpected error).
    Error,
}

/// Per-subsystem check results for `GET /api/v1/health`.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HealthChecks {
    /// In-memory job store is accessible. Critical.
    pub job_store: HealthCheckValue,
    /// Configured workspace directory exists. Critical.
    pub workspace: HealthCheckValue,
    /// Configured docs directory exists; `not_configured` when unset. Non-critical.
    pub docs_dir: HealthCheckValue,
}

/// Response body for `GET /api/v1/health`.
///
/// `deny_unknown_fields` implements SRS-IF-007.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HealthResponse {
    /// Overall health.
    pub status: HealthStatus,
    /// Crate version of the running runner binary, with the build stamp
    /// (SRS-CDR-001).
    pub runner_version: String,
    /// Hardware target identifier configured in the runner.
    pub target_id: String,
    /// Per-subsystem check results.
    pub checks: HealthChecks,
}

// ---------------------------------------------------------------------------
// GET /api/v1/docs
// ---------------------------------------------------------------------------

/// Response body for `GET /api/v1/docs`.
///
/// `deny_unknown_fields` implements SRS-IF-007.
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub struct DocsResponse {
    /// Requirement documents the Runner declares (SRS-FUNC-018).
    pub documents: Vec<StrictdocDocument>,
    /// Further evidence files, kept verbatim in the QDP.
    pub attachments: Vec<Attachment>,
}

/// A `StrictDoc` `.sdoc` file served as raw text for client-side parsing.
///
/// `deny_unknown_fields` implements SRS-IF-007.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StrictdocDocument {
    /// File name on the Runner.
    pub filename: String,
    /// Title extracted from `[DOCUMENT] TITLE:` as a convenience; `null` if
    /// the server does not pre-parse the document.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    /// Full raw `StrictDoc` text, UTF-8, LF line endings.
    pub content: String,
}

/// A non-StrictDoc evidence file (PDF, spreadsheet, etc.) included verbatim
/// in the QDP. Not parsed by SQT Reporter.
///
/// `deny_unknown_fields` implements SRS-IF-007.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Attachment {
    /// File name on the Runner.
    pub filename: String,
    /// MIME type of the file.
    pub content_type: String,
    /// Base64-encoded file contents (standard encoding, no line breaks).
    pub data: String,
}

// ---------------------------------------------------------------------------
// Error response
// ---------------------------------------------------------------------------

/// Standard error envelope returned by the Runner on 4xx/5xx responses.
///
/// `deny_unknown_fields` implements SRS-IF-007.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ErrorResponse {
    /// Error details.
    pub error: ApiError,
}

/// Error code of an `ErrorResponse`.
///
/// The contract closes the set (`ErrorResponse.error.code`). A body with any
/// other code is not an `ErrorResponse` and fails to parse (SRS-IF-007).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum ErrorCode {
    /// The request is malformed or violates a constraint (HTTP 400).
    ValidationError,
    /// The resource, e.g. a job, does not exist (HTTP 404).
    NotFound,
    /// An operation exceeded its time limit. Reserved: no route returns this
    /// today; a job that outlasts `timeout_secs` ends `timed_out` with
    /// `JobErrorCode::Timeout`, not an `ErrorResponse`.
    Timeout,
    /// Missing or invalid credentials (HTTP 401).
    Unauthorized,
    /// The request body is too large (HTTP 413).
    PayloadTooLarge,
    /// The Runner's job queue is full; no job was created. Retry after the
    /// `Retry-After` header (HTTP 429).
    QueueFull,
    /// The Runner's configured requirement documents directory is missing or
    /// cannot be read (HTTP 503).
    DocsUnavailable,
    /// The Runner failed internally (HTTP 500).
    InternalError,
}

impl ErrorCode {
    /// The code as it appears on the wire.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::ValidationError => "VALIDATION_ERROR",
            Self::NotFound => "NOT_FOUND",
            Self::Timeout => "TIMEOUT",
            Self::Unauthorized => "UNAUTHORIZED",
            Self::PayloadTooLarge => "PAYLOAD_TOO_LARGE",
            Self::QueueFull => "QUEUE_FULL",
            Self::DocsUnavailable => "DOCS_UNAVAILABLE",
            Self::InternalError => "INTERNAL_ERROR",
        }
    }
}

impl std::fmt::Display for ErrorCode {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Detail block inside `ErrorResponse`.
///
/// `deny_unknown_fields` implements SRS-IF-007.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ApiError {
    /// Machine-readable code from the contract's closed set.
    pub code: ErrorCode,
    /// Human-readable description.
    pub message: String,
    /// Optional structured context, e.g. which field a validation error is
    /// about. Free-form keys.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub details: Option<ErrorDetails>,
    /// Time of the error, RFC 3339.
    pub timestamp: String,
}

/// Structured context of an error: free-form keys, JSON values.
pub type ErrorDetails = serde_json::Map<String, serde_json::Value>;

/// Why a job did not complete (`JobStatusResponse.error`): an identifier the
/// Orchestrator can act on without parsing text, a message for the operator
/// and optional structured context (SRS-REL-003, #65).
///
/// `deny_unknown_fields` implements SRS-IF-007.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct JobError {
    /// Machine-readable code from the contract's closed set.
    pub code: JobErrorCode,
    /// Human-readable description.
    pub message: String,
    /// Optional structured context, e.g. the tool that failed.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub details: Option<ErrorDetails>,
}

impl JobError {
    /// An error with `code` and `message` and no details.
    pub fn new(code: JobErrorCode, message: impl Into<String>) -> Self {
        Self { code, message: message.into(), details: None }
    }
}

/// `CODE: message`, then the details as JSON when there are any.
impl std::fmt::Display for JobError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.code, self.message)?;
        if let Some(details) = &self.details {
            write!(f, " {}", serde_json::Value::Object(details.clone()))?;
        }
        Ok(())
    }
}

/// Error code of a job that did not complete.
///
/// The contract closes the set (`JobError.code`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum JobErrorCode {
    /// The binary's runs outlasted `timeout_secs`; the status is
    /// `timed_out`, an ordinary run outcome (#68).
    Timeout,
    /// The binary-under-test could not be built or started.
    ExecutionError,
    /// The Runner's own infrastructure failed (container engine, workspace,
    /// configuration).
    InfrastructureError,
    /// The client cancelled the job; the status is `cancelled` (#63).
    Cancelled,
}

impl JobErrorCode {
    /// The code as it appears on the wire.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Timeout => "TIMEOUT",
            Self::ExecutionError => "EXECUTION_ERROR",
            Self::InfrastructureError => "INFRASTRUCTURE_ERROR",
            Self::Cancelled => "CANCELLED",
        }
    }
}

impl std::fmt::Display for JobErrorCode {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    /// Every `JobMetrics` key present and null, as the Runner sends it;
    /// `overrides` sets specific metric values.
    fn metrics_json(overrides: &[(&str, serde_json::Value)]) -> serde_json::Value {
        let mut metrics = serde_json::to_value(JobMetrics::default()).unwrap();
        for (name, value) in overrides {
            metrics[*name] = value.clone();
        }
        metrics
    }

    /// Verifies: SRS-IF-003
    #[test]
    fn job_status_is_terminal() {
        assert!(JobStatus::Complete.is_terminal());
        assert!(JobStatus::Failed.is_terminal());
        assert!(JobStatus::TimedOut.is_terminal());
        assert!(JobStatus::Cancelled.is_terminal());
        assert!(!JobStatus::Accepted.is_terminal());
        assert!(!JobStatus::Running.is_terminal());
    }

    /// Verifies: SRS-IF-007
    #[test]
    fn job_accepted_deserializes() {
        let json = r#"{"job_id":"job-abc123","status":"accepted","queue_position":0,"created_at":"2026-03-06T10:00:00Z"}"#;
        let accepted: JobAccepted = serde_json::from_str(json).unwrap();
        assert_eq!(accepted.job_id, "job-abc123");
        assert_eq!(accepted.status, AcceptedStatus::Accepted);
        assert_eq!(accepted.queue_position, 0);
    }

    /// `tool_errors` is required on every response and carries `{tool, reason}`
    /// objects; a missing field is non-conformant, an unknown key is rejected
    /// (#160).
    /// Verifies: SRS-IF-007
    #[test]
    fn job_status_response_tool_errors_are_required_and_closed() {
        let base = serde_json::json!({
            "job_id": "job-tools",
            "use_case": "regression",
            "mode": "latency",
            "repetitions": 1,
            "status": "complete",
            "created_at": "2026-03-06T10:00:00Z",
            "metrics": metrics_json(&[]),
        });
        // Required: without tool_errors the response is non-conformant.
        assert!(serde_json::from_value::<JobStatusResponse>(base.clone()).is_err());
        let mut with = base;
        with["tool_errors"] = serde_json::json!([{"tool": "valgrind", "reason": "no XML"}]);
        let resp: JobStatusResponse = serde_json::from_value(with).unwrap();
        assert_eq!(resp.tool_errors[0].tool, "valgrind");
        assert_eq!(resp.tool_errors[0].reason, "no XML");
        // Closed object: an unknown key in a ToolError is rejected.
        let bad = serde_json::json!([{"tool": "valgrind", "reason": "x", "extra": 1}]);
        assert!(serde_json::from_value::<Vec<ToolError>>(bad).is_err());
    }

    /// Verifies: SRS-IF-007
    #[test]
    fn job_status_response_deserializes() {
        let json = serde_json::json!({
            "job_id": "job-abc123",
            "use_case": "image_classification",
            "mode": "latency",
            "repetitions": 10,
            "status": "complete",
            "created_at": "2026-03-06T10:00:00Z",
            "started_at": "2026-03-06T10:00:01Z",
            "completed_at": "2026-03-06T10:00:05Z",
            "tool_errors": [],
            "metrics": metrics_json(&[
                ("return_code", serde_json::json!(0)),
                ("time.avg_ms", serde_json::json!(87.3)),
                ("memory.peak_rss_kb", serde_json::json!(4096.0)),
            ]),
        });
        let resp: JobStatusResponse = serde_json::from_value(json).unwrap();
        assert_eq!(resp.job_id, "job-abc123");
        assert_eq!(resp.use_case, WorkloadType::ImageClassification);
        assert_eq!(resp.status, JobStatus::Complete);
        assert!(resp.status.is_terminal());
        assert_eq!(resp.metrics.return_code, Some(0));
        assert_eq!(resp.metrics.time_avg_ms, Some(87.3));
        assert_eq!(resp.metrics.memory_peak_rss_kb, Some(4096.0));
        assert!(resp.metrics.memory_leaks_bytes.is_none());
    }

    /// Verifies: SRS-IF-007
    #[test]
    fn job_metrics_all_null_deserializes() {
        let json = serde_json::json!({
            "job_id": "job-xyz",
            "use_case": "regression",
            "mode": "latency",
            "repetitions": 1,
            "status": "running",
            "created_at": "2026-03-06T10:00:00Z",
            "tool_errors": [],
            "metrics": metrics_json(&[]),
        });
        let resp: JobStatusResponse = serde_json::from_value(json).unwrap();
        assert!(resp.metrics.return_code.is_none());
        assert!(resp.metrics.time_avg_ms.is_none());
        assert!(resp.metrics.memory_peak_rss_kb.is_none());
    }

    /// A `JobMetrics` object missing a key is non-conformant (the contract
    /// requires every key: "always present"); a missing key is an error even
    /// though a present key may be null.
    /// Verifies: SRS-IF-007
    #[test]
    fn job_metrics_missing_key_is_rejected() {
        let mut metrics = serde_json::to_value(JobMetrics::default()).unwrap();
        metrics.as_object_mut().unwrap().remove("memory.asan_errors");
        let err = serde_json::from_value::<JobMetrics>(metrics).unwrap_err();
        assert!(err.to_string().contains("memory.asan_errors"), "{err}");
    }

    /// Verifies: SRS-IF-007
    #[test]
    fn job_metrics_bounds_reject_a_negative_count_and_an_out_of_range_percentage() {
        let ok = JobMetrics {
            memory_asan_errors: Some(0),
            cpu_avg_normalized_pct: Some(100.0),
            time_avg_ms: Some(0.0),
            ..Default::default()
        };
        assert!(ok.validate_bounds().is_ok());
        assert!(
            JobMetrics::default().validate_bounds().is_ok(),
            "null is not measured, not invalid"
        );

        let negative_count = JobMetrics { memory_asan_errors: Some(-1), ..Default::default() };
        let msg = negative_count.validate_bounds().unwrap_err();
        assert!(msg.contains("memory.asan_errors") && msg.contains("at least 0"), "{msg}");

        for pct in [-0.1, 100.1] {
            let bad = JobMetrics { cpu_avg_normalized_pct: Some(pct), ..Default::default() };
            let msg = bad.validate_bounds().unwrap_err();
            assert!(msg.contains("cpu.avg_normalized_pct"), "{msg}");
        }
        let negative_duration = JobMetrics { time_avg_ms: Some(-5.0), ..Default::default() };
        let msg = negative_duration.validate_bounds().unwrap_err();
        assert!(msg.contains("time.avg_ms") && msg.contains("at least 0"), "{msg}");
        let negative_size = JobMetrics { memory_leaks_bytes: Some(-1), ..Default::default() };
        assert!(negative_size.validate_bounds().is_err());
    }

    /// Verifies: SRS-FUNC-005
    #[test]
    fn job_metrics_get_returns_correct_field() {
        let m = JobMetrics {
            return_code: Some(0),
            time_avg_ms: Some(87.3),
            memory_peak_rss_kb: Some(4096.0),
            memory_avg_rss_kb: Some(2048.0),
            memory_leaks_bytes: Some(0),
            cpu_avg_normalized_pct: Some(24.3),
            coverage_line_pct: Some(87.2),
            static_critical_issues: Some(0),
            static_major_issues: Some(3),
            static_warnings: Some(1),
            binary_size_kb: Some(412.0),
            ..Default::default()
        };
        assert_eq!(m.get("return_code"), Some(0.0));
        assert_eq!(m.get("time.avg_ms"), Some(87.3));
        assert_eq!(m.get("memory.peak_rss_kb"), Some(4096.0));
        assert_eq!(m.get("memory.avg_rss_kb"), Some(2048.0));
        assert_eq!(m.get("memory.leaks_bytes"), Some(0.0));
        assert_eq!(m.get("cpu.avg_normalized_pct"), Some(24.3));
        assert_eq!(m.get("coverage.line_pct"), Some(87.2));
        assert_eq!(m.get("static.critical_issues"), Some(0.0));
        assert_eq!(m.get("static.major_issues"), Some(3.0));
        assert_eq!(m.get("static.warnings"), Some(1.0));
        assert_eq!(m.get("binary.size_kb"), Some(412.0));
    }

    /// Verifies: SRS-FUNC-005
    #[test]
    fn job_metrics_get_unknown_returns_none() {
        let m = JobMetrics::default();
        assert!(m.get("no_such_metric").is_none());
        assert!(m.get("return_code").is_none());
    }

    /// Verifies: SRS-REL-003
    #[test]
    fn error_response_deserializes() {
        let json = r#"{"error":{"code":"NOT_FOUND","message":"Job not found","timestamp":"2026-03-06T10:00:00Z"}}"#;
        let err: ErrorResponse = serde_json::from_str(json).unwrap();
        assert_eq!(err.error.code, ErrorCode::NotFound);
        assert!(err.error.details.is_none());
    }

    /// Verifies: SRS-IF-007
    #[test]
    fn error_response_with_a_code_outside_the_contract_is_rejected() {
        let json = r#"{"error":{"code":"JOB_NOT_FOUND","message":"Job not found","timestamp":"2026-03-06T10:00:00Z"}}"#;
        assert!(serde_json::from_str::<ErrorResponse>(json).is_err());
    }

    // ----- Wire-name tests (ARCH §5.2, §5.3, §5.4) --------------------------
    // These pin the exact JSON strings that the SQT Runner API expects.
    // A changed `rename_all` attribute would silently break the contract.

    /// Verifies: SRS-IF-001, SRS-FUNC-019
    #[test]
    fn workload_type_wire_names() {
        // ARCH §5.2 defines these exact snake_case names.
        let cases: &[(WorkloadType, &str)] = &[
            (WorkloadType::ObjectDetection, "object_detection"),
            (WorkloadType::ImageClassification, "image_classification"),
            (WorkloadType::PixelSegmentation, "pixel_segmentation"),
            (WorkloadType::Classification, "classification"),
            (WorkloadType::Regression, "regression"),
            (WorkloadType::TimeSeriesForecasting, "time_series_forecasting"),
        ];
        for (variant, wire) in cases {
            let json = serde_json::to_string(variant).unwrap();
            assert_eq!(json, format!("\"{wire}\""), "{variant:?} wire name wrong");
            let round: WorkloadType = serde_json::from_str(&json).unwrap();
            assert_eq!(&round, variant, "{variant:?} round-trip failed");
        }
    }

    /// Verifies: SRS-IF-001
    #[test]
    fn job_status_wire_names_all_variants() {
        // All four status values must serialize to lowercase (API contract).
        let cases: &[(JobStatus, &str)] = &[
            (JobStatus::Accepted, "\"accepted\""),
            (JobStatus::Running, "\"running\""),
            (JobStatus::Complete, "\"complete\""),
            (JobStatus::Failed, "\"failed\""),
            (JobStatus::TimedOut, "\"timed_out\""),
            (JobStatus::Cancelled, "\"cancelled\""),
        ];
        for (variant, wire) in cases {
            assert_eq!(&serde_json::to_string(variant).unwrap(), wire, "{variant:?}");
            let round: JobStatus = serde_json::from_str(wire).unwrap();
            assert_eq!(&round, variant, "{variant:?} round-trip failed");
        }
    }

    /// Verifies: SRS-IF-001
    #[test]
    fn instrumentation_wire_names() {
        // ARCH §5.4: instrumentation values sent to server must be lowercase.
        let cases: &[(Instrumentation, &str)] = &[
            (Instrumentation::None, "\"none\""),
            (Instrumentation::Asan, "\"asan\""),
            (Instrumentation::Valgrind, "\"valgrind\""),
            (Instrumentation::Gprof, "\"gprof\""),
            (Instrumentation::Coverage, "\"coverage\""),
        ];
        for (variant, wire) in cases {
            assert_eq!(&serde_json::to_string(variant).unwrap(), wire, "{variant:?}");
        }
    }

    /// Verifies: SRS-IF-001
    #[test]
    fn measurement_mode_wire_names() {
        // ARCH §5.3: latency / throughput.
        assert_eq!(serde_json::to_string(&MeasurementMode::Latency).unwrap(), "\"latency\"");
        assert_eq!(serde_json::to_string(&MeasurementMode::Throughput).unwrap(), "\"throughput\"");
    }

    // ----- JobRequest serialization (ARCH §5.5.1) ----------------------------

    /// Verifies: SRS-IF-002
    #[test]
    fn job_request_defaults_are_spec_compliant() {
        // ARCH §5.5.1: when only use_case is given, repetitions=1,
        // instrumentation=none, mode=latency must be assumed.
        let json = r#"{"use_case":"regression"}"#;
        let req: JobRequest = serde_json::from_str(json).unwrap();
        assert_eq!(req.repetitions, 1, "default repetitions must be 1");
        assert_eq!(
            req.instrumentation,
            Instrumentation::None,
            "default instrumentation must be none"
        );
        assert_eq!(req.mode, MeasurementMode::Latency, "default mode must be latency");
        assert!(req.input.is_none());
    }

    /// A job request with a field outside the contract is rejected, as the
    /// contract closes `JobRequest` (`additionalProperties: false`).
    /// Verifies: SRS-IF-001
    #[test]
    fn job_request_rejects_an_unknown_field() {
        let json = r#"{"use_case":"regression","unknown_field":1}"#;
        let err = serde_json::from_str::<JobRequest>(json).unwrap_err();
        assert!(err.to_string().contains("unknown_field"), "{err}");
    }

    // ----- JobStatusResponse edge cases (ARCH §5.5.2) -----------------------

    /// Verifies: SRS-IF-007
    #[test]
    fn job_status_response_with_hardware_deserializes() {
        // ARCH §5.5.2 example: hardware descriptor with GR740 fields.
        let json = serde_json::json!({
            "job_id": "job-hw-test",
            "use_case": "image_classification",
            "mode": "latency",
            "repetitions": 10,
            "status": "complete",
            "created_at": "2026-03-06T10:00:00Z",
            "tool_errors": [],
            "hardware": {
                "type": "cpu",
                "model": "GR740 Leon4",
                "cores": 4,
                "memory_total_kb": 131_072,
                "clock_mhz": 250.0,
                "os": "RTEMS 6"
            },
            "metrics": metrics_json(&[
                ("time.avg_ms", serde_json::json!(87.3)),
                ("cpu.avg_normalized_pct", serde_json::json!(24.3)),
            ]),
        });
        let resp: JobStatusResponse = serde_json::from_value(json).unwrap();
        let hw = resp.hardware.as_ref().expect("hardware block must be present");
        assert_eq!(hw.hw_type, HardwareType::Cpu);
        assert_eq!(hw.model.as_deref(), Some("GR740 Leon4"));
        assert_eq!(hw.cores, Some(4));
        assert_eq!(hw.clock_mhz, Some(250.0));
        assert_eq!(hw.os.as_deref(), Some("RTEMS 6"));
    }

    /// Verifies: SRS-REL-004
    #[test]
    fn job_output_result_consistent_field() {
        // ARCH §5.6 (AD-017): result_consistent records whether every repetition
        // produced bit-identical results.
        let json = serde_json::json!({
            "job_id": "job-out",
            "use_case": "classification",
            "mode": "latency",
            "repetitions": 5,
            "status": "complete",
            "created_at": "2026-03-06T10:00:00Z",
            "tool_errors": [],
            "metrics": metrics_json(&[]),
            "output": {
                "type": "classification_labels",
                "result_consistent": true,
                "outputs_checksum": "a3f1c2d4"
            }
        });
        let resp: JobStatusResponse = serde_json::from_value(json).unwrap();
        let out = resp.output.as_ref().expect("output block must be present");
        assert!(out.result_consistent, "result_consistent must be true");
        assert_eq!(out.outputs_checksum.as_deref(), Some("a3f1c2d4"));
        assert_eq!(out.output_type, OutputType::ClassificationLabels);
    }

    /// Every workload type maps to its contract output type (#53).
    /// Verifies: SRS-FUNC-019
    #[test]
    fn every_workload_type_maps_to_its_output_type() {
        let mapping = [
            (WorkloadType::ImageClassification, OutputType::ClassificationLabels),
            (WorkloadType::Classification, OutputType::ClassificationLabels),
            (WorkloadType::ObjectDetection, OutputType::BoundingBoxes),
            (WorkloadType::PixelSegmentation, OutputType::SegmentationMasks),
            (WorkloadType::Regression, OutputType::RegressionValues),
            (WorkloadType::TimeSeriesForecasting, OutputType::TimeseriesPredictions),
        ];
        for (workload, expected) in mapping {
            assert_eq!(workload.output_type(), expected, "{workload:?}");
        }
    }

    /// `output.type` is a closed enum: an undeclared value is rejected.
    /// Verifies: SRS-IF-007
    #[test]
    fn job_output_rejects_an_unknown_output_type() {
        let json = serde_json::json!({
            "type": "text",
            "result_consistent": true,
            "outputs_checksum": "a3f1c2d4"
        });
        let err = serde_json::from_value::<JobOutput>(json).unwrap_err();
        assert!(err.to_string().contains("unknown variant"), "{err}");
    }

    /// Verifies: SRS-REL-003
    #[test]
    fn failed_job_carries_error_field() {
        // ARCH §5.5.2: a failed job has an `error` field with a description.
        let json = serde_json::json!({
            "job_id": "job-fail",
            "use_case": "regression",
            "mode": "latency",
            "repetitions": 1,
            "status": "failed",
            "created_at": "2026-03-06T10:00:00Z",
            "tool_errors": [],
            "error": {"code": "EXECUTION_ERROR", "message": "binary not found: /opt/model.onnx"},
            "metrics": metrics_json(&[]),
        });
        let resp: JobStatusResponse = serde_json::from_value(json).unwrap();
        assert_eq!(resp.status, JobStatus::Failed);
        let error = resp.error.unwrap();
        assert_eq!(error.code, JobErrorCode::ExecutionError);
        assert_eq!(error.message, "binary not found: /opt/model.onnx");
    }

    /// Verifies: SRS-FUNC-005, SRS-REL-002
    #[test]
    fn complete_job_null_metric_field_is_none() {
        // ARCH §5.5.2: "A complete job may have null metric fields — those indicate
        // unavailable tools, not infrastructure failure."
        // Explicitly null fields must deserialize to None, not error.
        let json = serde_json::json!({
            "job_id": "job-partial",
            "use_case": "image_classification",
            "mode": "latency",
            "repetitions": 1,
            "status": "complete",
            "created_at": "2026-03-06T10:00:00Z",
            "tool_errors": [],
            "metrics": metrics_json(&[
                ("return_code", serde_json::json!(0)),
                ("time.avg_ms", serde_json::json!(87.3)),
                ("memory.leaks_bytes", serde_json::Value::Null),
                ("coverage.line_pct", serde_json::Value::Null),
            ]),
        });
        let resp: JobStatusResponse = serde_json::from_value(json).unwrap();
        assert_eq!(resp.metrics.return_code, Some(0));
        assert_eq!(resp.metrics.time_avg_ms, Some(87.3));
        assert!(
            resp.metrics.memory_leaks_bytes.is_none(),
            "explicit null must deserialize as None"
        );
        assert!(resp.metrics.coverage_line_pct.is_none());
    }

    /// Verifies: SRS-REL-003
    #[test]
    fn error_response_with_details_deserializes() {
        // ARCH §5.8: details field is optional.
        let json = r#"{
            "error": {
                "code": "VALIDATION_ERROR",
                "message": "unknown model type: 'depth_estimation'",
                "details": {"field": "use_case", "supported": ["object_detection", "image_classification"]},
                "timestamp": "2026-03-06T10:00:00Z"
            }
        }"#;
        let err: ErrorResponse = serde_json::from_str(json).unwrap();
        assert_eq!(err.error.code, ErrorCode::ValidationError);
        let details = err.error.details.unwrap();
        assert_eq!(details["field"], "use_case");
        assert_eq!(details["supported"][0], "object_detection");
    }

    /// Verifies: SRS-REL-003
    #[test]
    fn job_error_carries_a_code_a_message_and_details() {
        let json =
            r#"{"code":"EXECUTION_ERROR","message":"compile failed","details":{"stage":"build"}}"#;
        let err: JobError = serde_json::from_str(json).unwrap();
        assert_eq!(err.code, JobErrorCode::ExecutionError);
        assert_eq!(err.to_string(), r#"EXECUTION_ERROR: compile failed {"stage":"build"}"#);
        let plain = JobError::new(JobErrorCode::Timeout, "timeout of 5s exceeded");
        assert_eq!(plain.to_string(), "TIMEOUT: timeout of 5s exceeded");
        assert!(serde_json::from_str::<JobError>(r#"{"code":"CRASHED","message":"x"}"#).is_err());
    }

    /// Verifies: SRS-IF-003
    #[test]
    fn failed_job_is_terminal_but_not_complete() {
        // wait_for_job branches on Failed vs Complete separately.
        // Complete → return Ok; Failed → bail! with error message.
        assert!(JobStatus::Failed.is_terminal());
        assert!(JobStatus::TimedOut.is_terminal());
        assert!(JobStatus::Complete.is_terminal());
        assert_ne!(JobStatus::Failed, JobStatus::Complete);
        assert!(!JobStatus::Accepted.is_terminal());
        assert!(!JobStatus::Running.is_terminal());
    }

    /// Verifies: SRS-FUNC-019
    #[test]
    fn workload_type_default_is_image_classification() {
        // TestSpec derives Default which falls through to WorkloadType::default().
        // This must be ImageClassification so unset specs have a defined workload.
        assert_eq!(WorkloadType::default(), WorkloadType::ImageClassification);
    }

    /// A hardware type outside the contract's set makes the response
    /// non-conformant (N-2, #56).
    /// Verifies: SRS-IF-007
    #[test]
    fn hardware_type_outside_the_contract_is_rejected() {
        for value in ["x86_64", "unknown", "CPU"] {
            let json = format!(r#"{{"type":"{value}"}}"#);
            assert!(serde_json::from_str::<HardwareInfo>(&json).is_err(), "{value} accepted");
        }
        for (value, expected) in [
            ("cpu", HardwareType::Cpu),
            ("gpu", HardwareType::Gpu),
            ("fpga", HardwareType::Fpga),
            ("npu", HardwareType::Npu),
            ("other", HardwareType::Other),
        ] {
            let json = format!(r#"{{"type":"{value}"}}"#);
            assert_eq!(serde_json::from_str::<HardwareInfo>(&json).unwrap().hw_type, expected);
        }
    }

    /// A Runner that does not describe its hardware reports `other`.
    /// Verifies: SRS-IF-001
    #[test]
    fn undescribed_hardware_is_other() {
        let json = serde_json::to_value(HardwareInfo::default()).unwrap();
        assert_eq!(json["type"], "other");
    }

    /// A submission answer with a status other than `accepted` is
    /// non-conformant.
    /// Verifies: SRS-IF-007
    #[test]
    fn job_accepted_status_outside_the_contract_is_rejected() {
        let ok = r#"{"job_id":"j","status":"accepted","queue_position":1,"created_at":"2026-01-01T00:00:00Z"}"#;
        assert_eq!(
            serde_json::from_str::<JobAccepted>(ok).unwrap().status,
            AcceptedStatus::Accepted
        );
        let bad = ok.replace(r#""accepted""#, r#""queued""#);
        assert!(serde_json::from_str::<JobAccepted>(&bad).is_err());
    }
}
