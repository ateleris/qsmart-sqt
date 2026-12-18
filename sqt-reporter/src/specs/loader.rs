// SPDX-FileCopyrightText: 2026 Ateleris GmbH
// SPDX-License-Identifier: ESA-PL-permissive-2.4

//! YAML-based spec loader.
//!
//! Reads spec files listed explicitly in `config.test_specs.files`.
//! Auto-discovery from the filesystem is prohibited (SRS-MAINT-002).
//!
//! A specification that declares no `use_case` is expanded into one
//! specification per workload type of the ML Space Profile
//! ([`ML_SPACE_PROFILE`]), so the Orchestrator submits one job per type
//! (SRS-FUNC-019).

use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, bail};
use base64::Engine as _;
use schemars::JsonSchema;
use serde::Deserialize;
use sqt_types::{InputEncoding, JobInput, MeasurementMode, WorkloadType};

use crate::api_profile::{ApiProfile, profile_id};
use crate::constraint::{Constraint, MetricKind, Op, metric_kind};
use crate::metrics::{SpecInput, Target};
use crate::specs::{Measurement, TestSpec, UnreconcilableConstraint};

/// Maximum size of one spec file: 64 MiB (room for inline reference data). The loader reads a spec only after
/// checking the file's metadata against this budget, so an accidentally
/// oversized file is refused before it is read whole.
pub const MAX_SPEC_FILE_BYTES: u64 = 64 * 1_048_576;

/// The contract's range for `repetitions` (`job-api.openapi.yaml`, 1..=10000).
const REPETITIONS_MIN: u32 = 1;
const REPETITIONS_MAX: u32 = 10_000;
/// The contract's upper bound for `warmup_repetitions` (0..=10000).
const WARMUP_REPETITIONS_MAX: u32 = 10_000;

// ---------------------------------------------------------------------------
// Raw deserialization types
// ---------------------------------------------------------------------------

/// A constraint value as written in the spec file: a plain number (in the
/// metric's canonical unit), a boolean (only for `output.result_consistent`),
/// or a string that may carry a unit suffix (`"100ms"`, `"2MB"`, `"30fps"`).
#[derive(Deserialize, JsonSchema)]
#[serde(untagged)]
pub(crate) enum RawValue {
    /// Threshold as a number, in the metric's canonical unit.
    Number(f64),
    /// Threshold as a boolean; only for the boolean metric `output.result_consistent`.
    Bool(bool),
    /// Threshold as a string, either a bare number or a number with a unit
    /// suffix (`ms`/`s`/`min`/`h`, `B`/`KB`/`MB`/`GB`, `%`, `fps`).
    String(String),
}

impl fmt::Display for RawValue {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Number(n) => write!(f, "{n}"),
            Self::Bool(b) => write!(f, "{b}"),
            Self::String(s) => write!(f, "\"{s}\""),
        }
    }
}

/// One constraint as written in the spec file: a metric, a comparison
/// operator and a threshold.
#[derive(Deserialize, JsonSchema)]
pub(crate) struct RawConstraint {
    /// Metric to constrain, by wire name from the closed metric vocabulary.
    /// The threshold value must be suitable for the metric's kind (integer,
    /// real or boolean).
    metric: String,
    /// Comparison operator: `lte` (<=), `gte` (>=), `lt` (<), `gt` (>),
    /// `eq` (==) or `ne` (!=). A boolean metric (`output.result_consistent`)
    /// accepts only `eq` and `ne`.
    operator: String,
    /// Threshold to compare the measured value against. A plain number is in
    /// the metric's canonical unit; a string may carry a unit suffix
    /// (`"100ms"`, `"2 MB"`, `"30fps"`); a boolean is accepted only for
    /// `output.result_consistent`.
    value: RawValue,
}

/// The `input` of a specification as written in the file.
///
/// Since contract 3.0 the job input travels inline with the request: the
/// specification names its data either as a file next to the specification
/// (`input: { file: <path> }`) or as literal text (`input: { text: "..." }`).
/// A plain string, which 2.x sent as a Runner-side input path, is refused
/// with a message explaining the change.
#[derive(Debug, JsonSchema)]
#[serde(untagged, deny_unknown_fields)]
pub(crate) enum RawInput {
    /// Input read from a file, relative to the specification file's directory;
    /// sent as `utf8` if the bytes are valid UTF-8, else as `base64`.
    File {
        /// Path to the input file, relative to the specification file's
        /// directory (an absolute path is used as it is).
        file: String,
    },
    /// Literal text input, sent as `utf8`.
    Text {
        /// The text itself.
        text: String,
    },
}

/// Length of `s` for an error message about a plain-string `input` path.
fn shortened(s: &str) -> String {
    const MAX: usize = 80;
    match s.char_indices().nth(MAX) {
        Some((end, _)) => format!("{}…", &s[..end]),
        None => s.to_string(),
    }
}

impl<'de> Deserialize<'de> for RawInput {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let value = serde_json::Value::deserialize(deserializer)?;
        match value {
            serde_json::Value::String(path) => {
                let shown = shortened(&path);
                Err(serde::de::Error::custom(format!(
                    "`input: \"{shown}\"` is a plain string; contract 3.0 carries job input inline \
                     and dropped path inputs. Write `input: {{ file: \"{shown}\" }}` (read relative \
                     to the specification file) or `input: {{ text: \"...\" }}`"
                )))
            }
            serde_json::Value::Object(mut map) => {
                if map.len() != 1 {
                    return Err(serde::de::Error::custom(
                        "`input` must have exactly one key: `file` (a path relative to the \
                         specification file) or `text` (inline text)",
                    ));
                }
                if let Some(value) = map.remove("file") {
                    let file = value.as_str().ok_or_else(|| {
                        serde::de::Error::custom("`input.file` must be a string path")
                    })?;
                    Ok(Self::File { file: file.to_string() })
                } else if let Some(value) = map.remove("text") {
                    let text = value
                        .as_str()
                        .ok_or_else(|| serde::de::Error::custom("`input.text` must be a string"))?;
                    Ok(Self::Text { text: text.to_string() })
                } else {
                    let key = map.keys().next().map_or("", String::as_str);
                    Err(serde::de::Error::custom(format!(
                        "unknown `input` key '{key}'; write `input: {{ file: <path> }}` or \
                         `input: {{ text: \"...\" }}`"
                    )))
                }
            }
            other => Err(serde::de::Error::custom(format!(
                "`input` must be `{{ file: <path> }}` or `{{ text: \"...\" }}`, got {other}"
            ))),
        }
    }
}

/// A declarative qualification specification (`*.sqt.yaml`): one ML-L
/// requirement, the workload that exercises it, how the Runner measures it,
/// and the constraints its measurements must meet. Unknown keys are refused,
/// so a misspelt key (`use-case:`) is an error instead of being ignored: a
/// missing `use_case` would otherwise silently fan the specification out.
#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct RawTestSpec {
    /// UID of the ML-L requirement verified; must not be empty.
    #[schemars(length(min = 1), pattern(r"\S"))]
    pub(crate) requirement_uid: String,
    /// Workload type of the ML Space Profile. Omit this key to expand the
    /// specification into one job per workload type (SRS-FUNC-019); an
    /// explicit null is refused. Specs that set `reference_outputs`,
    /// `precision_reference` or `precision_tolerance` must declare it.
    #[serde(default, deserialize_with = "use_case_key")]
    #[schemars(with = "Option<String>")]
    pub(crate) use_case: UseCaseKey,
    /// Optional inline input delivered to the binary with the job request:
    /// `{ file: <path relative to the specification file> }` (read as bytes;
    /// sent as `utf8` if valid UTF-8, else `base64`) or `{ text: "..." }`
    /// (sent as `utf8`). A plain string path is refused since contract 3.0.
    #[serde(default)]
    pub(crate) input: Option<RawInput>,
    /// Measured runs of the binary; 1 to 10000, default 1. Some metrics need
    /// a minimum (`time.latency_p50_ms` 2, `p95` 20, `p99` 100).
    #[serde(default)]
    #[schemars(range(min = REPETITIONS_MIN, max = REPETITIONS_MAX), extend("x-unit" = "runs"))]
    pub(crate) repetitions: Option<u32>,
    /// Runs before measurement starts, whose results are discarded; 0 to
    /// 10000, default 0.
    #[serde(default)]
    #[schemars(range(min = 0, max = WARMUP_REPETITIONS_MAX), extend("x-unit" = "runs"))]
    pub(crate) warmup_repetitions: Option<u32>,
    /// Measurement mode: `latency` (default) or `throughput`. Some metrics
    /// require a mode (`time.latency_*` latency, `time.throughput_fps`
    /// throughput).
    #[serde(default)]
    #[schemars(with = "Option<String>")]
    pub(crate) mode: Option<sqt_types::MeasurementMode>,
    /// Upper bound in seconds for the binary's runs, warm-up included; at
    /// least 1. Defaults to `runner.job_timeout_secs`. Its value plus a 10 %
    /// margin (at least 1 s) must stay below `runner.job_safety_timeout_secs`.
    #[serde(default)]
    #[schemars(range(min = 1), extend("x-unit" = "s"))]
    pub(crate) timeout_secs: Option<u64>,
    /// One or more constraints the measurements must meet; at least one is
    /// required.
    #[schemars(length(min = 1))]
    pub(crate) constraints: Vec<RawConstraint>,
    /// Reference outputs for client-side `ml.*` accuracy evaluation
    /// (SRS-FUNC-017): one entry per input item, with the same per-entry shape
    /// as `output.outputs` for the workload's output type —
    /// `classification_labels` `{label, confidence}`, `bounding_boxes` an
    /// array of `{label, confidence, x, y, w, h}`, `segmentation_masks` a
    /// base64-encoded PNG, `regression_values` a number,
    /// `timeseries_predictions` an array of numbers. In a reference entry
    /// `confidence` is ignored and may be omitted. Must be non-empty when
    /// given, requires a declared `use_case`, and is validated against that
    /// shape at load time.
    #[serde(default)]
    #[schemars(length(min = 1))]
    pub(crate) reference_outputs: Option<Vec<serde_json::Value>>,
    /// Reference outputs for numerical precision comparison
    /// (`ml.output_within_tolerance`, SRS-FUNC-016): a list of JSON values
    /// compared with `output.outputs` element-wise within `precision_tolerance`
    /// (nested arrays to any depth). Must be non-empty when given, requires
    /// `precision_tolerance`, and requires a declared `use_case`.
    #[serde(default)]
    #[schemars(length(min = 1))]
    pub(crate) precision_reference: Option<Vec<serde_json::Value>>,
    /// Absolute tolerance for `ml.output_within_tolerance` (SRS-FUNC-016);
    /// a finite number of at least 0. Requires `precision_reference`, and
    /// requires a declared `use_case`.
    #[serde(default)]
    #[schemars(range(min = 0))]
    pub(crate) precision_tolerance: Option<f64>,
    /// Instrumentation tooling jobs to run for their evidence, in addition to
    /// the primary uninstrumented job (#103). Allowed values: `valgrind`,
    /// `asan`, `gprof`, `coverage` (`none` is refused: the primary job
    /// already runs uninstrumented). Default empty.
    #[serde(default)]
    #[schemars(with = "Vec<String>")]
    pub(crate) instrumentation: Vec<sqt_types::Instrumentation>,
    /// API-profile element ids this workload exercises (SRS-FUNC-021), each
    /// naming an element of the configured `api_profile`. Opaque names: the
    /// Reporter neither selects nor interprets them. Refused when no profile
    /// is configured or an id is not in the profile.
    #[serde(default)]
    pub(crate) exercises: Vec<String>,
}

/// The `instrumentation` list of a specification, without duplicates. `none`
/// is the primary job, not a tooling job, so it is refused.
fn requested_instrumentation(
    listed: Vec<sqt_types::Instrumentation>,
    uid: &str,
) -> anyhow::Result<Vec<sqt_types::Instrumentation>> {
    let mut requested = Vec::new();
    for instrumentation in listed {
        if instrumentation == sqt_types::Instrumentation::None {
            bail!(
                "instrumentation in spec '{uid}' lists none; list only tooling instrumentations \
                 (valgrind, asan, gprof, coverage), the uninstrumented job always runs"
            );
        }
        if !requested.contains(&instrumentation) {
            requested.push(instrumentation);
        }
    }
    Ok(requested)
}

/// The `use_case` key of a specification file.
#[derive(Default)]
pub(crate) enum UseCaseKey {
    /// Not in the file: the specification is run for every workload type.
    #[default]
    Absent,
    /// In the file with a null value: refused.
    Null,
    /// The declared workload type, by its wire name.
    Named(String),
}

/// Deserialize a `use_case` key that is present; an absent key never reaches
/// here and becomes [`UseCaseKey::Absent`] through `#[serde(default)]`.
fn use_case_key<'de, D>(d: D) -> Result<UseCaseKey, D::Error>
where
    D: serde::Deserializer<'de>,
{
    Ok(Option::<String>::deserialize(d)?.map_or(UseCaseKey::Null, UseCaseKey::Named))
}

// ---------------------------------------------------------------------------
// WorkloadType parsing
// ---------------------------------------------------------------------------

/// The workload types of the ML Space Profile, in the order the jobs of a
/// fanned-out specification are listed (SRS-FUNC-019, `ARCHITECTURE.md` §5.2).
pub const ML_SPACE_PROFILE: [WorkloadType; 6] = [
    WorkloadType::ObjectDetection,
    WorkloadType::ImageClassification,
    WorkloadType::PixelSegmentation,
    WorkloadType::Classification,
    WorkloadType::Regression,
    WorkloadType::TimeSeriesForecasting,
];

fn parse_use_case(s: &str) -> anyhow::Result<WorkloadType> {
    match s {
        "object_detection" => Ok(WorkloadType::ObjectDetection),
        "image_classification" => Ok(WorkloadType::ImageClassification),
        "pixel_segmentation" => Ok(WorkloadType::PixelSegmentation),
        "classification" => Ok(WorkloadType::Classification),
        "regression" => Ok(WorkloadType::Regression),
        "time_series_forecasting" => Ok(WorkloadType::TimeSeriesForecasting),
        _ => bail!(
            "unknown use_case '{s}'; valid values: object_detection, image_classification, \
             pixel_segmentation, classification, regression, time_series_forecasting"
        ),
    }
}

/// The wire names of a list of workload types, comma-separated.
fn workload_list(workloads: &[WorkloadType]) -> String {
    workloads.iter().map(crate::report::workload_name).collect::<Vec<_>>().join(", ")
}

// ---------------------------------------------------------------------------
// Operator parsing
// ---------------------------------------------------------------------------

fn parse_operator(s: &str) -> anyhow::Result<Op> {
    match s {
        "lte" => Ok(Op::Lte),
        "gte" => Ok(Op::Gte),
        "lt" => Ok(Op::Lt),
        "gt" => Ok(Op::Gt),
        "eq" => Ok(Op::Eq),
        "ne" => Ok(Op::Ne),
        _ => bail!(
            "unknown operator '{s}'; valid values: {}",
            crate::constraint::OP_NAMES.join(", ")
        ),
    }
}

// ---------------------------------------------------------------------------
// Unit-aware value parsing
// ---------------------------------------------------------------------------

/// Why a constraint value could not be turned into the metric's canonical unit.
#[derive(Debug)]
enum ValueError {
    /// The value is malformed; the spec itself is invalid.
    Malformed(anyhow::Error),
    /// The value is well formed but its unit does not reduce to the metric's
    /// unit. The constraint is reported as failing, not the run (SRS-FUNC-004).
    Unreconcilable(String),
}

impl From<anyhow::Error> for ValueError {
    fn from(e: anyhow::Error) -> Self {
        Self::Malformed(e)
    }
}

const BYTE: &[&str] = &["b", "byte", "bytes"];
const KILOBYTE: &[&str] = &["kb", "kib", "kilobyte", "kilobytes"];
const MEGABYTE: &[&str] = &["mb", "mib", "megabyte", "megabytes"];
const GIGABYTE: &[&str] = &["gb", "gib", "gigabyte", "gigabytes"];

/// For each canonical unit (`Constraint::unit`): the accepted spellings of a
/// unit of the same dimension (lower case) and the factor converting a value
/// in that unit into the canonical one. 1 KB = 1024 bytes.
const UNIT_FACTORS: &[(&str, &[&str], f64)] = &[
    ("ms", &["us", "µs", "microsecond", "microseconds"], 0.001),
    ("ms", &["ms", "millisecond", "milliseconds"], 1.0),
    ("ms", &["s", "sec", "second", "seconds"], 1_000.0),
    ("ms", &["min", "minute", "minutes"], 60_000.0),
    ("ms", &["h", "hour", "hours"], 3_600_000.0),
    ("KB", BYTE, 1.0 / 1_024.0),
    ("KB", KILOBYTE, 1.0),
    ("KB", MEGABYTE, 1_024.0),
    ("KB", GIGABYTE, 1_048_576.0),
    ("bytes", BYTE, 1.0),
    ("bytes", KILOBYTE, 1_024.0),
    ("bytes", MEGABYTE, 1_048_576.0),
    ("bytes", GIGABYTE, 1_073_741_824.0),
    ("%", &["%", "pct", "percent"], 1.0),
    ("fps", &["fps"], 1.0),
];

/// The canonical unit a metric is reported in (`Constraint::unit`), or `None`
/// for an unknown metric.
fn canonical_unit(metric: &str) -> Option<&'static str> {
    Constraint::from_name(metric, Op::Eq, 0.0).map(|c| c.unit())
}

/// Parse a YAML value (string, number or boolean) into the canonical unit of
/// `metric`. A bare number is taken to be in the canonical unit already.
///
/// A boolean threshold is accepted only for a boolean metric
/// (`output.result_consistent`); for a numeric metric `true`/`false` is
/// refused, and a numeric threshold is refused for a boolean metric.
fn parse_value(raw: &RawValue, metric: &str, kind: MetricKind) -> Result<f64, ValueError> {
    match (raw, kind) {
        (RawValue::Bool(b), MetricKind::Boolean) => Ok(if *b { 1.0 } else { 0.0 }),
        (RawValue::Bool(_), _) => Err(ValueError::Malformed(anyhow::anyhow!(
            "a boolean threshold is only accepted for boolean metrics; '{metric}' is {kind}"
        ))),
        (RawValue::Number(_) | RawValue::String(_), MetricKind::Boolean) => {
            Err(ValueError::Malformed(anyhow::anyhow!(
                "metric '{metric}' is a boolean; its threshold must be true or false"
            )))
        }
        (RawValue::Number(n), _) => Ok(*n),
        (RawValue::String(s), _) => parse_unit_value(s.trim(), metric),
    }
}

/// Parse a string like `"100ms"`, `"1.5s"`, `"512KB"`, `"2 MB"`, `"30fps"` or
/// `"0"` into the canonical unit of `metric`.
///
/// Time converts to ms, data to KB or bytes (1 KB = 1024 bytes), and `%` and
/// `fps` must match. A unit suffix on a unitless metric (counts, return code,
/// ML scores) is unreconcilable, never silently ignored.
fn parse_unit_value(s: &str, metric: &str) -> Result<f64, ValueError> {
    let canonical =
        canonical_unit(metric).ok_or_else(|| anyhow::anyhow!("unknown metric '{metric}'"))?;

    // Bare number: already in the canonical unit.
    if let Ok(v) = s.parse::<f64>() {
        return Ok(v);
    }

    let (num_part, unit_part) = split_number_and_unit(s)?;
    let num: f64 = num_part
        .parse()
        .with_context(|| format!("invalid numeric part '{num_part}' in value '{s}'"))?;

    if canonical.is_empty() {
        return Err(ValueError::Unreconcilable(format!(
            "'{s}' carries the unit '{unit_part}', but {metric} has no unit"
        )));
    }
    let unit = unit_part.to_ascii_lowercase();
    let factor = UNIT_FACTORS
        .iter()
        .find(|(c, spellings, _)| *c == canonical && spellings.contains(&unit.as_str()))
        .map(|(_, _, factor)| *factor)
        .ok_or_else(|| {
            ValueError::Unreconcilable(format!(
                "unit '{unit_part}' in '{s}' does not reduce to {canonical}, the unit of {metric}"
            ))
        })?;
    Ok(num * factor)
}

/// Split a string like `"100ms"` or `"512 KB"` into `("100", "ms")`.
///
/// Trims whitespace between number and unit. The numeric part may carry a
/// decimal point and an exponent (`1e400 MB`).
fn split_number_and_unit(s: &str) -> anyhow::Result<(&str, &str)> {
    let bytes = s.as_bytes();
    let mut i = 0;
    if i < bytes.len() && (bytes[i] == b'+' || bytes[i] == b'-') {
        i += 1;
    }
    while i < bytes.len() && bytes[i].is_ascii_digit() {
        i += 1;
    }
    if i < bytes.len() && bytes[i] == b'.' {
        i += 1;
        while i < bytes.len() && bytes[i].is_ascii_digit() {
            i += 1;
        }
    }
    if !bytes[..i].iter().any(u8::is_ascii_digit) {
        bail!("missing numeric part in value '{s}'");
    }
    if i < bytes.len() && (bytes[i] == b'e' || bytes[i] == b'E') {
        let mut j = i + 1;
        if j < bytes.len() && (bytes[j] == b'+' || bytes[j] == b'-') {
            j += 1;
        }
        if j < bytes.len() && bytes[j].is_ascii_digit() {
            while j < bytes.len() && bytes[j].is_ascii_digit() {
                j += 1;
            }
            i = j;
        }
    }

    let num_part = s[..i].trim();
    let unit_part = s[i..].trim();

    if num_part.is_empty() {
        bail!("missing numeric part in value '{s}'");
    }
    if unit_part.is_empty() {
        bail!("no unit suffix found in '{s}'; expected e.g. '100ms' or '512KB'");
    }

    Ok((num_part, unit_part))
}

// ---------------------------------------------------------------------------
// Conversion: RawTestSpec → TestSpec
// ---------------------------------------------------------------------------

/// Margin added to a specification's timeout before checking it against
/// `runner.job_safety_timeout_secs`: 10 % of the timeout, at least 1 s. The
/// Runner's `timeout_secs` bounds only the binary's runs, so the margin leaves
/// room for enforcing that timeout, building the binary and running the
/// measurement tools before the Reporter's safety net cancels the job.
fn safety_timeout_margin_secs(timeout_secs: u64) -> u64 {
    (timeout_secs / 10).max(1)
}

/// Whether `value` is a whole number, as an integer metric's threshold must be.
fn is_whole(value: f64) -> bool {
    value.fract() == 0.0
}

/// The measurement mode a metric is reported in, and the fewest measured
/// repetitions it needs; `None` for metrics measured in either mode.
///
/// From the contract (`job-api.openapi.yaml`, `JobMetrics`) and
/// `sqt-runner/METRICS.md`: the latency percentiles are null in `throughput`
/// mode and need at least 2 / 20 / 100 measured runs for p50 / p95 / p99;
/// `time.throughput_fps` is populated in `throughput` mode only.
fn measurement_requirement(metric: &str) -> Option<(MeasurementMode, u32)> {
    Some(match metric {
        "time.latency_p50_ms" => (MeasurementMode::Latency, 2),
        "time.latency_p95_ms" => (MeasurementMode::Latency, 20),
        "time.latency_p99_ms" => (MeasurementMode::Latency, 100),
        "time.throughput_fps" => (MeasurementMode::Throughput, 1),
        _ => return None,
    })
}

fn mode_name(mode: &MeasurementMode) -> &'static str {
    match mode {
        MeasurementMode::Latency => "latency",
        MeasurementMode::Throughput => "throughput",
    }
}

/// Convert one specification file into the specifications it stands for: one
/// when it declares a `use_case`, one per workload type of
/// [`ML_SPACE_PROFILE`] when it declares none (SRS-FUNC-019). The expanded
/// specifications share the requirement UID, constraints and input.
///
/// Every validation rule is checked and all violations are reported together.
#[expect(
    clippy::too_many_lines,
    reason = "one linear sequence of load-time validation rules, kept together so every error is reported at once"
)]
pub(crate) fn convert_spec(
    raw: RawTestSpec,
    spec_dir: &Path,
    default_timeout_secs: u64,
    job_safety_timeout_secs: u64,
    api_profile: Option<&ApiProfile>,
) -> anyhow::Result<Vec<TestSpec>> {
    let mut errors: Vec<String> = Vec::new();

    let trimmed_uid = raw.requirement_uid.trim().to_string();
    if trimmed_uid.is_empty() {
        errors.push("requirement_uid in a spec must not be empty".to_string());
    }
    let uid = if trimmed_uid.is_empty() { "<empty requirement_uid>" } else { trimmed_uid.as_str() };

    let mut declared = None;
    match &raw.use_case {
        UseCaseKey::Named(name) => match parse_use_case(name) {
            Ok(workload) => declared = Some(workload),
            Err(e) => errors.push(format!("invalid use_case in spec '{uid}': {e:#}")),
        },
        UseCaseKey::Null => errors.push(format!(
            "use_case in spec '{uid}' is empty; name a workload type, or omit the key to run \
             every workload type of the ML Space Profile"
        )),
        UseCaseKey::Absent => {}
    }
    // Reference outputs fit one workload type; a specification run for all
    // of them would score every workload type against the same reference.
    if matches!(raw.use_case, UseCaseKey::Absent) {
        let given = [
            ("reference_outputs", raw.reference_outputs.is_some()),
            ("precision_reference", raw.precision_reference.is_some()),
            ("precision_tolerance", raw.precision_tolerance.is_some()),
        ];
        for (key, set) in given {
            if set {
                errors.push(format!(
                    "spec '{uid}' sets {key} but no use_case; reference outputs fit one workload \
                     type, so declare the use_case they belong to"
                ));
            }
        }
    }

    let timeout_secs = raw.timeout_secs.unwrap_or(default_timeout_secs);
    if timeout_secs == 0 {
        if raw.timeout_secs.is_some() {
            errors.push(format!("timeout_secs in spec '{uid}' must be at least 1, got 0"));
        } else {
            errors.push(format!(
                "default timeout_secs ({default_timeout_secs}) for spec '{uid}' must be at least 1"
            ));
        }
    } else {
        let margin = safety_timeout_margin_secs(timeout_secs);
        let required = timeout_secs.saturating_add(margin);
        if required >= job_safety_timeout_secs {
            errors.push(format!(
                "spec '{uid}' timeout_secs ({timeout_secs}) plus a {margin} s margin (10 %, \
                 at least 1 s) needs runner.job_safety_timeout_secs above {required}, but it is \
                 {job_safety_timeout_secs}; lower timeout_secs in the spec or raise \
                 runner.job_safety_timeout_secs"
            ));
        }
    }

    let repetitions = raw.repetitions.unwrap_or(1);
    if !(REPETITIONS_MIN..=REPETITIONS_MAX).contains(&repetitions) {
        errors.push(format!(
            "repetitions in spec '{uid}' must be between {REPETITIONS_MIN} and \
             {REPETITIONS_MAX}, got {repetitions}"
        ));
    }
    let warmup_repetitions = raw.warmup_repetitions.unwrap_or(0);
    if warmup_repetitions > WARMUP_REPETITIONS_MAX {
        errors.push(format!(
            "warmup_repetitions in spec '{uid}' must be between 0 and \
             {WARMUP_REPETITIONS_MAX}, got {warmup_repetitions}"
        ));
    }
    let mode = raw.mode.clone().unwrap_or_default();

    if raw.reference_outputs.as_ref().is_some_and(Vec::is_empty) {
        errors.push(format!("reference_outputs in spec '{uid}' must not be empty"));
    }
    if let Some(workload) = &declared
        && let Some(reference) = raw.reference_outputs.as_ref()
        && !reference.is_empty()
        && let Err(reason) =
            crate::accuracy::validate_reference_outputs(workload.output_type(), reference)
    {
        errors.push(format!("reference_outputs in spec '{uid}': {reason}"));
    }
    if raw.precision_reference.as_ref().is_some_and(Vec::is_empty) {
        errors.push(format!("precision_reference in spec '{uid}' must not be empty"));
    }
    if let Some(tolerance) = raw.precision_tolerance {
        if !tolerance.is_finite() {
            errors.push(format!(
                "precision_tolerance in spec '{uid}' must be a finite number, got {tolerance}"
            ));
        } else if tolerance < 0.0 {
            errors.push(format!(
                "precision_tolerance in spec '{uid}' must not be negative, got {tolerance}"
            ));
        }
    }
    if raw.precision_reference.is_some() && raw.precision_tolerance.is_none() {
        errors.push(format!(
            "spec '{uid}' sets precision_reference without precision_tolerance; an absolute \
             tolerance is required to compare outputs with it"
        ));
    }
    if raw.precision_tolerance.is_some() && raw.precision_reference.is_none() {
        errors.push(format!(
            "spec '{uid}' sets precision_tolerance without precision_reference; the tolerance \
             has nothing to compare"
        ));
    }

    // A spec without constraints could only ever pass vacuously (SRS-FUNC-003,
    // SRS-REL-001).
    if raw.constraints.is_empty() {
        errors.push(format!("spec '{uid}' has no constraints; at least one is required"));
    }

    let mut constraints = Vec::with_capacity(raw.constraints.len());
    let mut unreconcilable = Vec::new();
    for (i, rc) in raw.constraints.iter().enumerate() {
        let op = match parse_operator(&rc.operator) {
            Ok(op) => op,
            Err(e) => {
                errors.push(format!("constraint[{i}].operator in spec '{uid}': {e:#}"));
                continue;
            }
        };

        let metric = &rc.metric;
        let Some(kind) = metric_kind(metric) else {
            errors.push(format!("unknown metric '{metric}' in constraint[{i}] of spec '{uid}'"));
            continue;
        };

        // A boolean is compared for equality only: an ordering operator on
        // `output.result_consistent` has no meaning (SRS-REL-004).
        if kind == MetricKind::Boolean && !matches!(op, Op::Eq | Op::Ne) {
            errors.push(format!(
                "constraint[{i}].operator '{}' in spec '{uid}': metric '{metric}' is a boolean, \
                 so only eq and ne are accepted",
                rc.operator
            ));
            continue;
        }

        let value = match parse_value(&rc.value, metric, kind) {
            Ok(v) => v,
            Err(ValueError::Malformed(e)) => {
                errors.push(format!("constraint[{i}].value {} in spec '{uid}': {e:#}", rc.value));
                continue;
            }
            Err(ValueError::Unreconcilable(reason)) => {
                tracing::warn!("spec '{uid}' constraint[{i}]: {reason}");
                unreconcilable.push(UnreconcilableConstraint {
                    metric: metric.clone(),
                    operator: op.to_string(),
                    reason,
                });
                continue;
            }
        };

        if !value.is_finite() {
            errors.push(format!(
                "constraint[{i}].value {} in spec '{uid}': threshold must be a finite number",
                rc.value
            ));
            continue;
        }
        if kind == MetricKind::Integer {
            if !is_whole(value) {
                errors.push(format!(
                    "constraint[{i}].value {} in spec '{uid}': metric '{metric}' is an integer \
                     count, so a fractional threshold would be truncated; use a whole number",
                    rc.value
                ));
                continue;
            }
            if !(-9_223_372_036_854_775_808.0..9_223_372_036_854_775_808.0).contains(&value) {
                errors.push(format!(
                    "constraint[{i}].value {} in spec '{uid}': threshold for integer metric \
                     '{metric}' is out of range",
                    rc.value
                ));
                continue;
            }
        }

        match Constraint::from_name(metric, op, value) {
            Some(constraint) => {
                let name = constraint.metric_name();
                match (&declared, constraint.applicable_workloads()) {
                    (Some(workload), Some(workloads)) if !workloads.contains(workload) => {
                        errors.push(format!(
                            "constraint[{i}] in spec '{uid}' constrains '{name}', which does not \
                             apply to workload type {}; it applies to {}",
                            crate::report::workload_name(workload),
                            workload_list(workloads)
                        ));
                    }
                    (None, Some(workloads)) => {
                        errors.push(format!(
                            "constraint[{i}] in spec '{uid}' constrains '{name}', which applies \
                             only to {}; declare the use_case it belongs to",
                            workload_list(workloads)
                        ));
                    }
                    _ => constraints.push(constraint),
                }
            }
            None => {
                errors
                    .push(format!("unknown metric '{metric}' in constraint[{i}] of spec '{uid}'"));
            }
        }
    }

    let has_reference_outputs = raw.reference_outputs.as_ref().is_some_and(|v| !v.is_empty());
    let has_precision_reference = raw.precision_reference.as_ref().is_some_and(|v| !v.is_empty());
    for constraint in &constraints {
        let name = constraint.metric_name();
        // SRS-FUNC-017: an accuracy constraint without reference labels is
        // not refused here; the run records it as failing with an
        // explanatory message ("reference_outputs required").
        if constraint.needs_reference_outputs() && !has_reference_outputs {
            tracing::warn!(
                "spec '{uid}' has a constraint on '{name}' but no reference_outputs; it will be \
                 recorded as failing (SRS-FUNC-017)"
            );
        }
        if constraint.needs_precision_reference() {
            if !has_precision_reference {
                errors.push(format!(
                    "spec '{uid}' has a constraint on '{name}', which needs precision_reference \
                     (non-empty) to be evaluated"
                ));
            }
            if raw.precision_tolerance.is_none() {
                errors.push(format!(
                    "spec '{uid}' has a constraint on '{name}', which needs precision_tolerance \
                     to be evaluated"
                ));
            }
        }
        if let Some((required_mode, min_repetitions)) = measurement_requirement(name) {
            if mode != required_mode {
                errors.push(format!(
                    "spec '{uid}' has a constraint on '{name}', which is measured in {} mode \
                     only, but mode is {}",
                    mode_name(&required_mode),
                    mode_name(&mode)
                ));
            } else if repetitions < min_repetitions {
                errors.push(format!(
                    "spec '{uid}' has a constraint on '{name}', which needs at least \
                     {min_repetitions} repetitions in {} mode, but repetitions is {repetitions}",
                    mode_name(&mode)
                ));
            }
        }
    }

    let instrumentation = match requested_instrumentation(raw.instrumentation.clone(), uid) {
        Ok(requested) => requested,
        Err(e) => {
            errors.push(format!("{e:#}"));
            Vec::new()
        }
    };

    let input = match raw.input.as_ref() {
        Some(raw_input) => match load_spec_input(raw_input, spec_dir) {
            Ok(input) => Some(input),
            Err(e) => {
                errors.push(format!("input in spec '{uid}': {e:#}"));
                None
            }
        },
        None => None,
    };

    // SRS-FUNC-021: a specification may only exercise elements of the
    // declared API profile, and only when one is configured.
    if !raw.exercises.is_empty() && api_profile.is_none() {
        errors.push(format!(
            "spec '{uid}' declares exercises {:?} but no api_profile is configured in \
             sqt-reporter.yaml; set api_profile to the declared profile or remove exercises",
            raw.exercises
        ));
    }
    for (i, element) in raw.exercises.iter().enumerate() {
        if element.trim().is_empty() {
            errors.push(format!("exercises[{i}] in spec '{uid}' must not be empty"));
            continue;
        }
        if let Some(profile) = api_profile
            && !profile.elements.iter().any(|declared| declared.id == *element)
        {
            errors.push(format!(
                "spec '{uid}' exercises unknown API profile element '{element}'; the configured \
                 profile '{}' {} ({}) declares no such element",
                profile.name,
                profile.version,
                profile_id(profile)
            ));
        }
    }

    if !errors.is_empty() {
        bail!("invalid specification:\n{}", errors.join("\n"));
    }

    let target = Target { input, timeout: Duration::from_secs(timeout_secs), ..Target::default() };
    let measurement = Measurement { repetitions, warmup_repetitions, mode };
    let spec = TestSpec {
        requirement_uid: trimmed_uid,
        workload_type: declared.clone().unwrap_or_default(),
        fan_out: declared.is_none(),
        target,
        measurement,
        constraints,
        unreconcilable,
        reference_outputs: raw.reference_outputs.map(Arc::new),
        precision_reference: raw.precision_reference.map(Arc::new),
        precision_tolerance: raw.precision_tolerance,
        instrumentation,
        exercises: raw.exercises,
    };
    if declared.is_some() {
        return Ok(vec![spec]);
    }
    Ok(ML_SPACE_PROFILE
        .iter()
        .map(|workload| TestSpec { workload_type: workload.clone(), ..spec.clone() })
        .collect())
}

/// Turn the specification's `input` (`{ file }` or `{ text }`) into the
/// inline `JobInput` sent with the job request (contract 3.0). A file is read
/// relative to `spec_dir`, the directory of the specification file; its bytes
/// go as `utf8` when they are valid UTF-8, else as `base64`. Text goes as
/// `utf8`.
fn load_spec_input(raw: &RawInput, spec_dir: &Path) -> anyhow::Result<SpecInput> {
    match raw {
        RawInput::Text { text } => Ok(SpecInput {
            wire: JobInput { encoding: InputEncoding::Utf8, data: text.clone() },
            label: "inline text".to_string(),
        }),
        RawInput::File { file } => {
            let given = Path::new(file);
            let path = if given.is_absolute() { given.to_path_buf() } else { spec_dir.join(given) };
            let bytes = std::fs::read(&path).with_context(|| {
                format!(
                    "cannot read input file '{}' (resolved from '{file}' against the \
                     specification file's directory)",
                    path.display()
                )
            })?;
            let wire = match String::from_utf8(bytes) {
                Ok(text) => JobInput { encoding: InputEncoding::Utf8, data: text },
                Err(e) => JobInput {
                    encoding: InputEncoding::Base64,
                    data: base64::engine::general_purpose::STANDARD.encode(e.into_bytes()),
                },
            };
            Ok(SpecInput { wire, label: file.clone() })
        }
    }
}

// ---------------------------------------------------------------------------
// Public API
// ---------------------------------------------------------------------------

/// Load test specs from an explicit list of YAML files.
///
/// For each file:
/// - Check the file's metadata against [`MAX_SPEC_FILE_BYTES`] before reading
///   it whole.
/// - Read and deserialise as `RawTestSpec`.
/// - Convert and validate to [`TestSpec`], applying `default_timeout_secs`
///   when the spec does not set its own `timeout_secs`, and checking the
///   timeout (plus a margin) against `job_safety_timeout_secs`.
///
/// All files are loaded and all errors are collected, so one run reports every
/// invalid file and every validation error at once; the call returns an `Err`
/// listing them all if any file failed. A file without `use_case` contributes
/// one spec per workload type (SRS-FUNC-019), so the list can be longer than
/// `files`.
///
/// # Errors
///
/// Returns an error listing every file that could not be read, exceeded the
/// size budget, failed YAML deserialization, or failed a validation rule:
/// unknown `use_case`, operator or metric, malformed or non-finite threshold,
/// fractional threshold on an integer metric, boolean threshold on a numeric
/// metric, numeric threshold or a non-equality operator on a boolean metric,
/// out-of-range `timeout_secs`/`repetitions`/`warmup_repetitions`,
/// timeout at or above `runner.job_safety_timeout_secs`, negative tolerance,
/// missing reference data for an `ml.*` constraint, empty reference list,
/// empty `requirement_uid`, or an infeasible percentile/mode combination.
pub fn load_specs(
    files: &[PathBuf],
    default_timeout_secs: u64,
    job_safety_timeout_secs: u64,
) -> anyhow::Result<Vec<TestSpec>> {
    load_specs_with_profile(files, default_timeout_secs, job_safety_timeout_secs, None)
}

/// Load test specs with the declared API profile `api_profile` (SRS-FUNC-021):
/// every `exercises` element id of a specification must name an element of the
/// profile, and `exercises` is refused when no profile is configured.
///
/// # Errors
///
/// As [`load_specs`], plus an `exercises` list that names an element the
/// profile does not declare, or that is given without a profile.
pub fn load_specs_with_profile(
    files: &[PathBuf],
    default_timeout_secs: u64,
    job_safety_timeout_secs: u64,
    api_profile: Option<&ApiProfile>,
) -> anyhow::Result<Vec<TestSpec>> {
    let mut specs = Vec::with_capacity(files.len());
    let mut errors = Vec::new();
    for path in files {
        match load_one_spec(path, default_timeout_secs, job_safety_timeout_secs, api_profile) {
            Ok(loaded) => specs.extend(loaded),
            Err(e) => {
                errors.push(format!("failed to load spec file '{}': {e:#}", path.display()));
            }
        }
    }
    if !errors.is_empty() {
        bail!("failed to load {} spec file(s):\n{}", errors.len(), errors.join("\n"));
    }
    Ok(specs)
}

fn load_one_spec(
    path: &Path,
    default_timeout_secs: u64,
    job_safety_timeout_secs: u64,
    api_profile: Option<&ApiProfile>,
) -> anyhow::Result<Vec<TestSpec>> {
    let metadata = std::fs::metadata(path)
        .with_context(|| format!("reading metadata of '{}'", path.display()))?;
    if metadata.len() > MAX_SPEC_FILE_BYTES {
        bail!(
            "spec file '{}' is {} bytes, over the {MAX_SPEC_FILE_BYTES} byte size budget",
            path.display(),
            metadata.len()
        );
    }
    let content =
        std::fs::read_to_string(path).with_context(|| format!("reading '{}'", path.display()))?;
    let raw: RawTestSpec = serde_saphyr::from_str(&content)
        .with_context(|| format!("parsing YAML in '{}'", path.display()))?;
    convert_spec(
        raw,
        path.parent().unwrap_or_else(|| Path::new(".")),
        default_timeout_secs,
        job_safety_timeout_secs,
        api_profile,
    )
}

// ---------------------------------------------------------------------------
// Unit tests
// ---------------------------------------------------------------------------

#[cfg(test)]
#[expect(clippy::float_cmp, reason = "unit conversions here are exact; tests assert exact results")]
mod tests {
    use super::*;
    use crate::constraint::Op;

    /// Deserialise a YAML string directly (without file I/O) and convert it.
    fn parse_yaml_all(yaml: &str) -> anyhow::Result<Vec<TestSpec>> {
        parse_yaml_limits(yaml, 300, 14_400)
    }

    fn parse_yaml_limits(
        yaml: &str,
        default_timeout_secs: u64,
        job_safety_timeout_secs: u64,
    ) -> anyhow::Result<Vec<TestSpec>> {
        let raw: RawTestSpec = serde_saphyr::from_str(yaml).with_context(|| "parsing test YAML")?;
        convert_spec(raw, Path::new("."), default_timeout_secs, job_safety_timeout_secs, None)
    }

    fn parse_yaml_with_profile(yaml: &str, profile: &ApiProfile) -> anyhow::Result<Vec<TestSpec>> {
        let raw: RawTestSpec = serde_saphyr::from_str(yaml).with_context(|| "parsing test YAML")?;
        convert_spec(raw, Path::new("."), 300, 14_400, Some(profile))
    }

    /// The first specification of a YAML string; for files that declare a `use_case`.
    fn parse_yaml(yaml: &str) -> anyhow::Result<TestSpec> {
        Ok(parse_yaml_all(yaml)?.remove(0))
    }

    /// Verifies: SRS-FUNC-003
    #[test]
    fn parse_minimal_spec() {
        let yaml = r"
requirement_uid: REQ-ML-001
use_case: image_classification
constraints:
  - metric: return_code
    operator: eq
    value: 0
";
        let spec = parse_yaml(yaml).expect("minimal spec should parse");
        assert_eq!(spec.requirement_uid, "REQ-ML-001");
        assert_eq!(spec.workload_type, WorkloadType::ImageClassification);
        assert!(spec.target.input.is_none());
        assert_eq!(spec.target.timeout, Duration::from_mins(5));
        assert_eq!(spec.constraints.len(), 1);
    }

    /// Verifies: SRS-FUNC-003, SRS-IF-002
    #[test]
    fn parse_full_spec_with_all_fields() {
        let yaml = r#"
requirement_uid: REQ-ML-002
use_case: regression
input:
  text: "sample input\n"
repetitions: 5
timeout_secs: 120
constraints:
  - metric: time.avg_ms
    operator: lte
    value: "100ms"
  - metric: memory.peak_rss_kb
    operator: lte
    value: "512 KB"
  - metric: return_code
    operator: eq
    value: 0
"#;
        let spec = parse_yaml(yaml).expect("full spec should parse");
        assert_eq!(spec.requirement_uid, "REQ-ML-002");
        assert_eq!(spec.workload_type, WorkloadType::Regression);
        let input = spec.target.input.expect("the text input is loaded");
        assert_eq!(
            input.wire,
            JobInput { encoding: InputEncoding::Utf8, data: "sample input\n".into() }
        );
        assert_eq!(input.label, "inline text");
        assert_eq!(input.byte_len(), 13);
        assert_eq!(spec.target.timeout, Duration::from_mins(2));
        assert_eq!(spec.constraints.len(), 3);
    }

    /// A specification's `input: { text }` is sent as UTF-8 data inline with
    /// the job request, and a plain string path — the 2.x Runner-side path
    /// that contract 3.0 dropped — is refused with a message naming the new
    /// forms.
    /// Verifies: SRS-FUNC-003, SRS-IF-002
    #[test]
    fn a_plain_string_input_is_refused_with_the_3_0_explanation() {
        let yaml = r"
requirement_uid: REQ-OLD-INPUT
use_case: regression
input: datasets/sample.bin
constraints:
  - metric: return_code
    operator: eq
    value: 0
";
        let err = parse_yaml(yaml).expect_err("a plain string input must be refused");
        let message = format!("{err:#}");
        assert!(message.contains("plain string"), "{message}");
        assert!(message.contains("3.0"), "{message}");
        assert!(message.contains("input: { file:"), "{message}");
        assert!(message.contains("input: { text:"), "{message}");
    }

    /// `input: { file: <path> }` is read as bytes relative to the
    /// specification file: valid UTF-8 goes as `utf8`, binary bytes as
    /// `base64`. Unknown input keys are refused.
    /// Verifies: SRS-FUNC-003, SRS-IF-002
    #[test]
    fn a_file_input_is_read_relative_to_the_spec_and_encoded_by_content() {
        let dir = tempfile::tempdir().unwrap();
        let specs = dir.path().join("specs");
        std::fs::create_dir(&specs).unwrap();
        std::fs::write(specs.join("text.txt"), "héllo\n").unwrap();
        std::fs::write(specs.join("bytes.bin"), [0u8, 1, 2, 255]).unwrap();
        let text_spec = specs.join("text.sqt.yaml");
        std::fs::write(
            &text_spec,
            "requirement_uid: REQ-FILE-TEXT\nuse_case: regression\ninput:\n  file: text.txt\n\
             constraints:\n  - metric: return_code\n    operator: eq\n    value: 0\n",
        )
        .unwrap();
        let binary_spec = specs.join("bytes.sqt.yaml");
        std::fs::write(
            &binary_spec,
            "requirement_uid: REQ-FILE-BIN\nuse_case: regression\ninput:\n  file: bytes.bin\n\
             constraints:\n  - metric: return_code\n    operator: eq\n    value: 0\n",
        )
        .unwrap();

        let loaded = load_specs(&[text_spec, binary_spec], 300, 14_400).unwrap();
        assert_eq!(loaded.len(), 2);
        let text = loaded[0].target.input.as_ref().unwrap();
        assert_eq!(text.wire, JobInput { encoding: InputEncoding::Utf8, data: "héllo\n".into() });
        assert_eq!(text.label, "text.txt");
        assert_eq!(text.byte_len(), 7);
        let binary = loaded[1].target.input.as_ref().unwrap();
        assert_eq!(
            binary.wire,
            JobInput {
                encoding: InputEncoding::Base64,
                data: base64::engine::general_purpose::STANDARD.encode([0u8, 1, 2, 255]),
            }
        );
        assert_eq!(binary.label, "bytes.bin");
        assert_eq!(binary.byte_len(), 4);

        // A missing input file is a load error naming the path.
        let missing = specs.join("missing.sqt.yaml");
        std::fs::write(
            &missing,
            "requirement_uid: REQ-FILE-MISSING\nuse_case: regression\ninput:\n  file: nope.bin\n\
             constraints:\n  - metric: return_code\n    operator: eq\n    value: 0\n",
        )
        .unwrap();
        let err = load_specs(&[missing], 300, 14_400).unwrap_err();
        assert!(format!("{err:#}").contains("nope.bin"), "{err:#}");

        // Unknown or multiple input keys are refused.
        for input in ["{ path: data.bin }", "{ file: a, text: b }", "{ file: 1 }"] {
            let yaml = format!(
                "requirement_uid: REQ-INPUT-KEY\nuse_case: regression\ninput: {input}\n\
                 constraints:\n  - metric: return_code\n    operator: eq\n    value: 0\n"
            );
            assert!(parse_yaml_all(&yaml).is_err(), "{input} must be refused");
        }
    }

    /// Verifies: SRS-FUNC-003
    #[test]
    fn requested_instrumentations_are_read_once_each() {
        let yaml = "requirement_uid: REQ-I\nuse_case: regression\ninstrumentation: [gprof, asan, gprof]\nconstraints:\n  - metric: return_code\n    operator: eq\n    value: 0\n";
        let spec = parse_yaml(yaml).unwrap();
        assert_eq!(
            spec.instrumentation,
            [sqt_types::Instrumentation::Gprof, sqt_types::Instrumentation::Asan]
        );
        let without = parse_yaml(&yaml.replace("instrumentation: [gprof, asan, gprof]\n", ""));
        assert!(without.unwrap().instrumentation.is_empty());
    }

    /// Verifies: SRS-FUNC-003
    #[test]
    fn requesting_no_instrumentation_is_refused() {
        let yaml = "requirement_uid: REQ-I\nuse_case: regression\ninstrumentation: [none]\nconstraints:\n  - metric: return_code\n    operator: eq\n    value: 0\n";
        let err = parse_yaml(yaml).unwrap_err();
        assert!(format!("{err:#}").contains("lists none"), "{err:#}");
    }

    /// Verifies: SRS-IF-002
    #[test]
    fn measurement_settings_are_read_from_the_spec() {
        let yaml = r"
requirement_uid: REQ-REP-001
use_case: regression
repetitions: 10
warmup_repetitions: 3
mode: throughput
constraints:
  - metric: return_code
    operator: eq
    value: 0
";
        let spec = parse_yaml(yaml).expect("should parse");
        assert_eq!(
            spec.measurement,
            Measurement {
                repetitions: 10,
                warmup_repetitions: 3,
                mode: sqt_types::MeasurementMode::Throughput,
            }
        );
    }

    /// Verifies: SRS-IF-002
    #[test]
    fn measurement_settings_default_to_the_contract_defaults() {
        let yaml = r"
requirement_uid: REQ-REP-002
use_case: regression
constraints:
  - metric: return_code
    operator: eq
    value: 0
";
        let spec = parse_yaml(yaml).expect("should parse");
        assert_eq!(spec.measurement, Measurement::default());
        assert_eq!(spec.measurement.repetitions, 1);
        assert_eq!(spec.measurement.warmup_repetitions, 0);
        assert_eq!(spec.measurement.mode, sqt_types::MeasurementMode::Latency);
    }

    /// Verifies: SRS-IF-002, SRS-FUNC-003
    #[test]
    fn zero_repetitions_rejected() {
        let yaml = r"
requirement_uid: REQ-REP-003
use_case: regression
repetitions: 0
constraints:
  - metric: return_code
    operator: eq
    value: 0
";
        let err = parse_yaml(yaml).expect_err("zero repetitions must be rejected");
        assert!(format!("{err:#}").contains("repetitions"), "{err:#}");
    }

    /// Verifies: SRS-IF-002
    #[test]
    fn unknown_mode_rejected() {
        let yaml = r"
requirement_uid: REQ-REP-004
use_case: regression
mode: fastest
constraints:
  - metric: return_code
    operator: eq
    value: 0
";
        assert!(parse_yaml(yaml).is_err(), "an unknown mode must be rejected");
    }

    /// Verifies: SRS-FUNC-004
    #[test]
    fn parse_unit_suffixed_ms_value() {
        let yaml = r#"
requirement_uid: REQ-T-001
use_case: classification
constraints:
  - metric: time.avg_ms
    operator: lte
    value: "100ms"
"#;
        let spec = parse_yaml(yaml).expect("should parse");
        let c = &spec.constraints[0];
        assert_eq!(c.metric_name(), "time.avg_ms");
        // "100ms" → 100.0 ms (no conversion needed)
        assert!((c.expected() - 100.0).abs() < f64::EPSILON);
    }

    /// Verifies: SRS-FUNC-004
    #[test]
    fn parse_unit_suffixed_s_value() {
        let yaml = r#"
requirement_uid: REQ-T-002
use_case: classification
constraints:
  - metric: time.avg_ms
    operator: lte
    value: "1.5s"
"#;
        let spec = parse_yaml(yaml).expect("should parse");
        let c = &spec.constraints[0];
        // "1.5s" → 1500.0 ms
        assert!((c.expected() - 1_500.0).abs() < f64::EPSILON);
    }

    /// Verifies: SRS-FUNC-004
    #[test]
    fn parse_unit_suffixed_kb_value() {
        let yaml = r#"
requirement_uid: REQ-M-001
use_case: classification
constraints:
  - metric: memory.peak_rss_kb
    operator: lte
    value: "512 KB"
"#;
        let spec = parse_yaml(yaml).expect("should parse");
        let c = &spec.constraints[0];
        // "512 KB" → 512.0 KB (no conversion needed)
        assert!((c.expected() - 512.0).abs() < f64::EPSILON);
    }

    /// Verifies: SRS-FUNC-004
    #[test]
    fn parse_unit_suffixed_mb_value() {
        let yaml = r#"
requirement_uid: REQ-M-002
use_case: classification
constraints:
  - metric: memory.peak_rss_kb
    operator: lte
    value: "2 MB"
"#;
        let spec = parse_yaml(yaml).expect("should parse");
        let c = &spec.constraints[0];
        // "2 MB" → 2048.0 KB
        assert!((c.expected() - 2_048.0).abs() < f64::EPSILON);
    }

    /// Verifies: SRS-FUNC-003
    #[test]
    fn missing_required_field_returns_error() {
        // Missing `requirement_uid` — serde should reject this.
        let yaml = r"
use_case: regression
constraints:
  - metric: return_code
    operator: eq
    value: 0
";
        let result = parse_yaml_all(yaml);
        assert!(result.is_err(), "missing requirement_uid must be an error");
    }

    /// Verifies: SRS-FUNC-019
    #[test]
    fn spec_without_use_case_expands_to_every_workload_type() {
        let yaml = r#"
requirement_uid: REQ-ALL
input:
  text: "sample"
constraints:
  - metric: return_code
    operator: eq
    value: 0
"#;
        let specs = parse_yaml_all(yaml).expect("a spec without use_case loads");
        let workloads: Vec<_> = specs.iter().map(|s| s.workload_type.clone()).collect();
        assert_eq!(workloads, ML_SPACE_PROFILE.to_vec());
        for spec in &specs {
            assert_eq!(spec.requirement_uid, "REQ-ALL");
            assert!(spec.fan_out);
            assert_eq!(spec.constraints.len(), 1);
            let input = spec.target.input.as_ref().expect("input is kept in the fan-out");
            assert_eq!(input.wire.data, "sample");
            assert_eq!(input.wire.encoding, InputEncoding::Utf8);
        }
    }

    /// Verifies: SRS-FUNC-019
    #[test]
    fn spec_with_use_case_is_not_expanded() {
        let yaml = r"
requirement_uid: REQ-ONE
use_case: regression
constraints:
  - metric: return_code
    operator: eq
    value: 0
";
        let specs = parse_yaml_all(yaml).unwrap();
        assert_eq!(specs.len(), 1);
        assert_eq!(specs[0].workload_type, WorkloadType::Regression);
        assert!(!specs[0].fan_out);
    }

    /// Verifies: SRS-FUNC-003, SRS-FUNC-019
    #[test]
    fn misspelt_use_case_key_is_an_error_not_a_fan_out() {
        let yaml = r"
requirement_uid: REQ-TYPO
use-case: regression
constraints:
  - metric: return_code
    operator: eq
    value: 0
";
        let err = parse_yaml_all(yaml).expect_err("an unknown key must be refused");
        assert!(format!("{err:#}").contains("use-case"), "error should name the key: {err:#}");
    }

    /// Verifies: SRS-FUNC-003, SRS-FUNC-019
    #[test]
    fn null_use_case_is_an_error() {
        let yaml = r"
requirement_uid: REQ-NULL
use_case: ~
constraints:
  - metric: return_code
    operator: eq
    value: 0
";
        let err = parse_yaml_all(yaml).expect_err("an explicit null use_case must be refused");
        assert!(format!("{err:#}").contains("use_case"), "{err:#}");
    }

    /// Verifies: SRS-FUNC-019, SRS-FUNC-016
    #[test]
    fn reference_outputs_need_a_declared_use_case() {
        for key in
            ["reference_outputs: [1.0]", "precision_reference: [1.0]", "precision_tolerance: 0.01"]
        {
            let yaml = format!(
                "requirement_uid: REQ-REF\n{key}\nconstraints:\n  - metric: return_code\n    \
                 operator: eq\n    value: 0\n"
            );
            let err = parse_yaml_all(&yaml).expect_err("a fan-out spec with references must fail");
            let name = key.split(':').next().unwrap();
            assert!(format!("{err:#}").contains(name), "{key}: {err:#}");
        }
    }

    /// Verifies: SRS-FUNC-019
    #[test]
    fn ml_space_profile_lists_every_workload_type() {
        // An exhaustive match: a variant added to `WorkloadType` fails to
        // compile here until it is placed in the profile.
        for workload in [
            WorkloadType::ObjectDetection,
            WorkloadType::ImageClassification,
            WorkloadType::PixelSegmentation,
            WorkloadType::Classification,
            WorkloadType::Regression,
            WorkloadType::TimeSeriesForecasting,
        ] {
            let in_profile = match workload {
                WorkloadType::ObjectDetection
                | WorkloadType::ImageClassification
                | WorkloadType::PixelSegmentation
                | WorkloadType::Classification
                | WorkloadType::Regression
                | WorkloadType::TimeSeriesForecasting => ML_SPACE_PROFILE.contains(&workload),
            };
            assert!(in_profile, "{workload:?} is missing from ML_SPACE_PROFILE");
        }
        assert_eq!(ML_SPACE_PROFILE.len(), 6);
    }

    /// Verifies: SRS-FUNC-003, SRS-FUNC-019
    #[test]
    fn unknown_use_case_returns_error() {
        let yaml = r"
requirement_uid: REQ-BAD-UC
use_case: depth_estimation
constraints:
  - metric: return_code
    operator: eq
    value: 0
";
        let result = parse_yaml(yaml);
        assert!(result.is_err(), "unknown use_case must be an error");
        // Use {:#} to get the full error chain (anyhow chained errors).
        let msg = format!("{:#}", result.unwrap_err());
        assert!(msg.contains("depth_estimation"), "error must mention the bad value: {msg}");
    }

    /// Verifies: SRS-FUNC-003
    #[test]
    fn unknown_operator_returns_error() {
        let yaml = r"
requirement_uid: REQ-BAD-OP
use_case: classification
constraints:
  - metric: return_code
    operator: between
    value: 0
";
        let result = parse_yaml(yaml);
        assert!(result.is_err(), "unknown operator must be an error");
    }

    /// Verifies: SRS-FUNC-003
    #[test]
    fn unknown_metric_returns_error() {
        let yaml = r"
requirement_uid: REQ-BAD-METRIC
use_case: classification
constraints:
  - metric: no.such.metric
    operator: eq
    value: 0
";
        let result = parse_yaml(yaml);
        assert!(result.is_err(), "unknown metric must be an error");
        let msg = format!("{:#}", result.unwrap_err());
        assert!(msg.contains("no.such.metric"), "error must mention the bad metric: {msg}");
    }

    /// Verifies: SRS-FUNC-004
    #[test]
    fn bare_number_value_is_accepted() {
        let yaml = r"
requirement_uid: REQ-BARE
use_case: classification
constraints:
  - metric: return_code
    operator: eq
    value: 0
";
        let spec = parse_yaml(yaml).expect("bare number should parse");
        assert!((spec.constraints[0].expected() - 0.0).abs() < f64::EPSILON);
    }

    /// Verifies: SRS-PERF-004
    #[test]
    fn timeout_falls_back_to_default() {
        let yaml = r"
requirement_uid: REQ-TIMEOUT-DEFAULT
use_case: classification
constraints:
  - metric: return_code
    operator: eq
    value: 0
";
        let raw: RawTestSpec = serde_saphyr::from_str(yaml).unwrap();
        let spec = convert_spec(raw, Path::new("."), 600, 14_400, None).unwrap().remove(0);
        assert_eq!(spec.target.timeout, Duration::from_mins(10));
    }

    /// Verifies: SRS-PERF-004
    #[test]
    fn per_spec_timeout_overrides_default() {
        let yaml = r"
requirement_uid: REQ-TIMEOUT-OVERRIDE
use_case: classification
timeout_secs: 30
constraints:
  - metric: return_code
    operator: eq
    value: 0
";
        let spec = parse_yaml(yaml).unwrap();
        assert_eq!(spec.target.timeout, Duration::from_secs(30));
    }

    /// Verifies: SRS-FUNC-019
    #[test]
    fn all_use_case_variants_parse() {
        let cases = [
            ("object_detection", WorkloadType::ObjectDetection),
            ("image_classification", WorkloadType::ImageClassification),
            ("pixel_segmentation", WorkloadType::PixelSegmentation),
            ("classification", WorkloadType::Classification),
            ("regression", WorkloadType::Regression),
            ("time_series_forecasting", WorkloadType::TimeSeriesForecasting),
        ];
        for (s, expected) in &cases {
            let result = parse_use_case(s).unwrap_or_else(|e| panic!("{s}: {e}"));
            assert_eq!(result, *expected, "use_case '{s}' mismatch");
        }
    }

    /// Verifies: SRS-FUNC-003
    #[test]
    fn all_operators_parse() {
        let cases = [
            ("lte", Op::Lte),
            ("gte", Op::Gte),
            ("lt", Op::Lt),
            ("gt", Op::Gt),
            ("eq", Op::Eq),
            ("ne", Op::Ne),
        ];
        for (s, expected) in &cases {
            let result = parse_operator(s).unwrap_or_else(|e| panic!("{s}: {e}"));
            assert_eq!(result, *expected, "operator '{s}' mismatch");
        }
    }

    /// Verifies: SRS-FUNC-004
    #[test]
    fn time_unit_conversions() {
        assert!((parse_unit_value("100ms", "time.avg_ms").unwrap() - 100.0).abs() < f64::EPSILON);
        assert!((parse_unit_value("1.5s", "time.avg_ms").unwrap() - 1_500.0).abs() < f64::EPSILON);
        assert!((parse_unit_value("2s", "time.avg_ms").unwrap() - 2_000.0).abs() < f64::EPSILON);
    }

    /// Verifies: SRS-FUNC-004
    #[test]
    fn memory_unit_conversions() {
        assert!(
            (parse_unit_value("512KB", "memory.peak_rss_kb").unwrap() - 512.0).abs() < f64::EPSILON
        );
        assert!(
            (parse_unit_value("512 KB", "memory.peak_rss_kb").unwrap() - 512.0).abs()
                < f64::EPSILON
        );
        assert!(
            (parse_unit_value("2MB", "memory.peak_rss_kb").unwrap() - 2_048.0).abs() < f64::EPSILON
        );
        assert!(
            (parse_unit_value("1GB", "memory.peak_rss_kb").unwrap() - 1_048_576.0).abs()
                < f64::EPSILON
        );
    }

    /// Verifies: SRS-FUNC-003, SRS-MAINT-002
    #[test]
    fn load_specs_from_temp_files() {
        use std::io::Write;

        let mut f = tempfile::NamedTempFile::new().unwrap();
        write!(
            f,
            r"
requirement_uid: REQ-FILE-001
use_case: image_classification
constraints:
  - metric: return_code
    operator: eq
    value: 0
"
        )
        .unwrap();

        let specs = load_specs(&[f.path().to_path_buf()], 300, 14_400).unwrap();
        assert_eq!(specs.len(), 1);
        assert_eq!(specs[0].requirement_uid, "REQ-FILE-001");
    }

    /// Verifies: SRS-FUNC-003
    #[test]
    fn load_specs_bad_file_returns_error() {
        let result = load_specs(&[PathBuf::from("/nonexistent/path/spec.yaml")], 300, 14_400);
        assert!(result.is_err());
        let msg = result.unwrap_err().to_string();
        assert!(msg.contains("nonexistent"), "error should mention the bad path: {msg}");
    }

    /// A spec with one `metric`/`value` constraint.
    fn spec_with(metric: &str, value: &str) -> String {
        format!(
            "requirement_uid: REQ-UNIT\nuse_case: regression\nconstraints:\n  \
             - metric: {metric}\n    operator: lte\n    value: \"{value}\"\n"
        )
    }

    /// Converts `value` for `metric`, panicking if it is not reconcilable.
    fn canonical(value: &str, metric: &str) -> f64 {
        parse_unit_value(value, metric).unwrap()
    }

    /// Verifies: SRS-FUNC-004
    #[test]
    fn leak_bytes_convert_to_bytes_not_kilobytes() {
        assert_eq!(canonical("1KB", "memory.leaks_bytes"), 1_024.0);
        assert_eq!(canonical("512 bytes", "memory.leaks_bytes"), 512.0);
        assert_eq!(canonical("2MB", "memory.leaks_bytes"), 2_097_152.0);
        assert_eq!(canonical("1024", "memory.leaks_bytes"), 1_024.0);
    }

    /// Verifies: SRS-FUNC-004
    #[test]
    fn throughput_accepts_fps() {
        assert_eq!(canonical("30fps", "time.throughput_fps"), 30.0);
        assert_eq!(canonical("30 FPS", "time.throughput_fps"), 30.0);
    }

    /// Verifies: SRS-FUNC-004
    #[test]
    fn time_units_cover_micro_to_hours() {
        assert_eq!(canonical("500us", "time.avg_ms"), 0.5);
        assert_eq!(canonical("2min", "time.latency_p99_ms"), 120_000.0);
        assert_eq!(canonical("1h", "harness.docker_overhead_ms"), 3_600_000.0);
    }

    /// Verifies: SRS-FUNC-004
    #[test]
    fn percent_and_kilobyte_metrics_accept_their_units() {
        assert_eq!(canonical("80%", "coverage.line_pct"), 80.0);
        assert_eq!(canonical("1MB", "binary.size_kb"), 1_024.0);
        assert_eq!(canonical("2048 bytes", "memory.stack_kb"), 2.0);
    }

    /// Verifies: SRS-FUNC-004
    #[test]
    fn unit_on_unitless_metric_is_unreconcilable() {
        let spec = parse_yaml(&spec_with("return_code", "0ms")).expect("spec must still load");
        assert!(spec.constraints.is_empty());
        assert_eq!(spec.unreconcilable.len(), 1);
        assert_eq!(spec.unreconcilable[0].metric, "return_code");
        assert!(spec.unreconcilable[0].reason.contains("has no unit"));
    }

    /// Verifies: SRS-FUNC-004
    #[test]
    fn unit_of_another_dimension_is_unreconcilable() {
        for (metric, value) in [
            ("memory.peak_rss_kb", "5ms"),
            ("time.avg_ms", "5KB"),
            ("time.throughput_fps", "30ms"),
            ("coverage.line_pct", "80fps"),
            ("time.avg_ms", "3 parsecs"),
        ] {
            let spec = parse_yaml(&spec_with(metric, value)).expect("spec must still load");
            assert_eq!(spec.unreconcilable.len(), 1, "{metric} {value}");
            assert!(spec.unreconcilable[0].reason.contains("does not reduce"), "{metric} {value}");
        }
    }

    /// Verifies: SRS-FUNC-003
    #[test]
    fn malformed_value_is_still_a_load_error() {
        let err = parse_yaml(&spec_with("time.avg_ms", "ms")).unwrap_err();
        assert!(format!("{err:#}").contains("constraint[0].value"), "{err:#}");
    }

    /// Verifies: SRS-FUNC-003, SRS-REL-001
    #[test]
    fn empty_constraint_list_is_rejected() {
        let yaml = "requirement_uid: REQ-EMPTY\nuse_case: regression\nconstraints: []\n";
        let err = parse_yaml(yaml).unwrap_err();
        assert!(format!("{err:#}").contains("has no constraints"), "{err:#}");
    }

    /// Verifies: SRS-FUNC-003, SRS-FUNC-004
    #[test]
    fn shipped_example_specs_load_without_unit_problems() {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../examples/specs");
        let files: Vec<PathBuf> = [
            "example.sqt.yaml",
            "REQ-ML-L-002.sqt.yaml",
            "REQ-ML-L-003.sqt.yaml",
            "REQ-ML-L-004.sqt.yaml",
        ]
        .iter()
        .map(|f| dir.join(f))
        .collect();
        let profile_path =
            Path::new(env!("CARGO_MANIFEST_DIR")).join("../examples/api-profile.yaml");
        let profile = crate::api_profile::load_api_profile(&profile_path).unwrap();
        let specs = load_specs_with_profile(&files, 300, 14_400, Some(&profile.profile)).unwrap();
        assert_eq!(specs.len(), 4);
        for spec in &specs {
            assert!(
                spec.unreconcilable.is_empty(),
                "{}: {:?}",
                spec.requirement_uid,
                spec.unreconcilable
            );
        }
        let size = specs.iter().find(|s| s.requirement_uid == "REQ-ML-L-004").unwrap();
        assert_eq!(size.constraints[0].expected(), 51_200.0);
    }

    /// A spec with one constraint plus arbitrary extra top-level lines.
    fn spec_with_extra(metric: &str, op: &str, value: &str, extra: &str) -> String {
        format!(
            "requirement_uid: REQ-UNIT\nuse_case: regression\n{extra}constraints:\n  \
             - metric: {metric}\n    operator: {op}\n    value: {value}\n"
        )
    }

    /// Verifies: SRS-FUNC-003, SRS-FUNC-004
    #[test]
    fn non_finite_thresholds_are_rejected() {
        for (metric, value) in [
            ("time.avg_ms", "inf"),
            ("time.avg_ms", "NaN"),
            ("time.avg_ms", "1e400"),
            ("memory.peak_rss_kb", "1e400 MB"),
        ] {
            let err = parse_yaml(&spec_with(metric, value)).expect_err(value);
            let msg = format!("{err:#}");
            assert!(msg.contains("REQ-UNIT"), "{value}: {msg}");
            assert!(msg.contains("constraint[0].value"), "{value}: {msg}");
            assert!(msg.contains(value), "{value}: {msg}");
            assert!(msg.contains("finite"), "{value}: {msg}");
        }
    }

    /// Verifies: SRS-FUNC-003, SRS-FUNC-004
    #[test]
    fn fractional_threshold_on_integer_metric_is_rejected() {
        let err = parse_yaml(&spec_with("memory.asan_errors", "0.5")).unwrap_err();
        let msg = format!("{err:#}");
        assert!(msg.contains("REQ-UNIT"), "{msg}");
        assert!(msg.contains("constraint[0].value"), "{msg}");
        assert!(msg.contains("0.5"), "{msg}");
        assert!(msg.contains("memory.asan_errors"), "{msg}");
        assert!(msg.contains("integer"), "{msg}");
        // A whole number (even written with a decimal point) is accepted.
        let spec = parse_yaml(&spec_with("memory.asan_errors", "0")).unwrap();
        assert_eq!(spec.constraints[0].expected(), 0.0);
        let spec = parse_yaml(&spec_with("static.warnings", "5.0")).unwrap();
        assert_eq!(spec.constraints[0].expected(), 5.0);
    }

    /// Verifies: SRS-FUNC-003, SRS-FUNC-004
    #[test]
    fn boolean_threshold_is_rejected_for_every_current_metric() {
        for metric in ["return_code", "time.avg_ms", "ml.accuracy"] {
            let yaml = spec_with_extra(metric, "eq", "true", "");
            let err = parse_yaml(&yaml).expect_err(metric);
            let msg = format!("{err:#}");
            assert!(msg.contains("constraint[0].value"), "{metric}: {msg}");
            assert!(msg.contains("boolean"), "{metric}: {msg}");
            // `ml.accuracy` also reports its missing reference data; both are useful.
            if metric == "return_code" {
                assert!(msg.contains("boolean threshold"), "{metric}: {msg}");
            }
        }
    }

    /// Verifies: SRS-REL-004
    #[test]
    fn reproducibility_constraint_takes_a_boolean_threshold() {
        let spec = parse_yaml(&spec_with_extra("output.result_consistent", "eq", "true", ""))
            .expect("a boolean threshold on output.result_consistent loads");
        let c = &spec.constraints[0];
        assert_eq!(c.metric_name(), "output.result_consistent");
        assert_eq!(c.op(), Op::Eq);
        assert_eq!(c.expected(), 1.0, "true is the threshold 1");

        let differs = parse_yaml(&spec_with_extra("output.result_consistent", "ne", "false", ""))
            .expect("ne false loads");
        assert_eq!(differs.constraints[0].op(), Op::Ne);
        assert_eq!(differs.constraints[0].expected(), 0.0, "false is the threshold 0");
    }

    /// Verifies: SRS-REL-004, SRS-FUNC-003
    #[test]
    fn reproducibility_constraint_refuses_a_numeric_threshold() {
        let err = parse_yaml(&spec_with_extra("output.result_consistent", "eq", "1", ""))
            .expect_err("a boolean metric takes true or false, never a number");
        let msg = format!("{err:#}");
        assert!(msg.contains("output.result_consistent"), "{msg}");
        assert!(msg.contains("true or false"), "{msg}");
    }

    /// Verifies: SRS-REL-004, SRS-FUNC-003
    #[test]
    fn reproducibility_constraint_refuses_ordering_operators() {
        for op in ["lte", "gte", "lt", "gt"] {
            let err = parse_yaml(&spec_with_extra("output.result_consistent", op, "true", ""))
                .expect_err("an ordering operator on a boolean must be refused");
            let msg = format!("{err:#}");
            assert!(msg.contains("output.result_consistent"), "{op}: {msg}");
            assert!(msg.contains("boolean"), "{op}: {msg}");
            assert!(msg.contains("only eq and ne"), "{op}: {msg}");
        }
    }

    /// Verifies: SRS-FUNC-002, SRS-IF-002
    #[test]
    fn timeout_zero_is_rejected() {
        let yaml = spec_with_extra("return_code", "eq", "0", "timeout_secs: 0\n");
        let err = parse_yaml(&yaml).unwrap_err();
        let msg = format!("{err:#}");
        assert!(msg.contains("timeout_secs"), "{msg}");
        assert!(msg.contains("REQ-UNIT"), "{msg}");
        assert!(msg.contains("at least 1"), "{msg}");
    }

    /// Verifies: SRS-FUNC-002, SRS-IF-002
    #[test]
    fn repetitions_and_warmup_are_bounded_by_the_contract() {
        for (extra, field) in [
            ("repetitions: 10001\n", "repetitions"),
            ("warmup_repetitions: 10001\n", "warmup_repetitions"),
        ] {
            let yaml = spec_with_extra("return_code", "eq", "0", extra);
            let err = parse_yaml(&yaml).expect_err(extra);
            let msg = format!("{err:#}");
            assert!(msg.contains(field), "{extra}: {msg}");
            assert!(msg.contains("10000"), "{extra}: {msg}");
        }
        let ok = spec_with_extra(
            "return_code",
            "eq",
            "0",
            "repetitions: 10000\nwarmup_repetitions: 10000\n",
        );
        let spec = parse_yaml(&ok).expect("the contract bounds themselves are accepted");
        assert_eq!(spec.measurement.repetitions, 10_000);
        assert_eq!(spec.measurement.warmup_repetitions, 10_000);
    }

    /// Verifies: SRS-FUNC-002, SRS-FUNC-016
    #[test]
    fn negative_precision_tolerance_is_rejected() {
        let yaml = spec_with_extra(
            "return_code",
            "eq",
            "0",
            "precision_reference: [1.0]\nprecision_tolerance: -0.1\n",
        );
        let err = parse_yaml(&yaml).unwrap_err();
        let msg = format!("{err:#}");
        assert!(msg.contains("precision_tolerance"), "{msg}");
        assert!(msg.contains("negative"), "{msg}");
        assert!(msg.contains("-0.1"), "{msg}");
    }

    /// Verifies: SRS-FUNC-003, SRS-FUNC-016, SRS-FUNC-017
    #[test]
    fn ml_constraints_require_their_reference_data() {
        // An accuracy constraint without reference labels loads: the run
        // records it as failing with an explanatory message (SRS-FUNC-017).
        let accuracy = "requirement_uid: REQ-UNIT\nuse_case: classification\nconstraints:\n  \
             - metric: ml.accuracy\n    operator: gte\n    value: 0.9\n";
        let spec = parse_yaml(accuracy).expect("ml.accuracy without reference_outputs loads");
        assert!(spec.reference_outputs.is_none());

        let tolerance = spec_with_extra("ml.output_within_tolerance", "eq", "1", "");
        let msg = format!("{:#}", parse_yaml(&tolerance).unwrap_err());
        assert!(msg.contains("precision_reference"), "{msg}");
        assert!(msg.contains("precision_tolerance"), "{msg}");

        let no_tolerance = spec_with_extra(
            "ml.output_within_tolerance",
            "eq",
            "1",
            "precision_reference: [1.0]\n",
        );
        let msg = format!("{:#}", parse_yaml(&no_tolerance).unwrap_err());
        assert!(msg.contains("precision_tolerance"), "{msg}");

        let ok_accuracy = "requirement_uid: REQ-UNIT\nuse_case: classification\n\
             reference_outputs:\n  - {label: cat, confidence: 0.9}\n  \
             - {label: dog, confidence: 0.8}\nconstraints:\n  \
             - metric: ml.accuracy\n    operator: gte\n    value: 0.9\n";
        parse_yaml(ok_accuracy).expect("ml.accuracy with reference_outputs loads");
        let ok_tolerance = spec_with_extra(
            "ml.output_within_tolerance",
            "eq",
            "1",
            "precision_reference: [1.0]\nprecision_tolerance: 0.01\n",
        );
        parse_yaml(&ok_tolerance).expect("ml.output_within_tolerance with references loads");
    }

    /// A metric that does not apply to the declared workload type is refused
    /// at load time (#151); every applicable workload accepts it.
    /// Verifies: SRS-FUNC-003, SRS-FUNC-017
    #[test]
    fn metric_not_applicable_to_the_workload_type_is_refused_at_load() {
        let cases = [
            ("regression", "ml.accuracy"),
            ("classification", "ml.mse"),
            ("regression", "ml.mape"),
            ("pixel_segmentation", "ml.map"),
            ("classification", "ml.iou"),
            ("time_series_forecasting", "ml.r2"),
        ];
        for (use_case, metric) in cases {
            let yaml = format!(
                "requirement_uid: REQ-UNIT\nuse_case: {use_case}\nconstraints:\n  \
                 - metric: {metric}\n    operator: gte\n    value: 0.5\n"
            );
            let err = parse_yaml(&yaml).expect_err(metric);
            let msg = format!("{err:#}");
            assert!(msg.contains(metric), "{metric}: {msg}");
            assert!(msg.contains("does not apply"), "{metric}: {msg}");
            assert!(msg.contains(use_case), "{metric}: {msg}");
        }

        // A workload-specific metric in a fan-out spec has no single workload
        // type; it is refused with a message to declare the use_case.
        let fan_out = "requirement_uid: REQ-UNIT\nconstraints:\n  \
                       - metric: ml.accuracy\n    operator: gte\n    value: 0.5\n";
        let msg = format!("{:#}", parse_yaml(fan_out).unwrap_err());
        assert!(msg.contains("declare the use_case"), "{msg}");

        // ml.iou applies to both object detection and pixel segmentation.
        for use_case in ["object_detection", "pixel_segmentation"] {
            let yaml = format!(
                "requirement_uid: REQ-UNIT\nuse_case: {use_case}\nconstraints:\n  \
                 - metric: ml.iou\n    operator: gte\n    value: 0.5\n"
            );
            parse_yaml(&yaml).unwrap_or_else(|e| panic!("{use_case}: {e:#}"));
        }
    }

    /// `reference_outputs` must match the per-entry shape of the workload
    /// type's output type (#151); a wrong shape is refused at load time.
    /// Verifies: SRS-FUNC-003, SRS-FUNC-017
    #[test]
    fn reference_outputs_must_match_the_workload_output_shape() {
        let valid = [
            ("classification", "reference_outputs: [{label: cat, confidence: 0.9}]\n"),
            ("image_classification", "reference_outputs: [{label: cat}]\n"),
            ("regression", "reference_outputs: [1.0, 2.0]\n"),
            ("time_series_forecasting", "reference_outputs: [[1.0, 2.0], [3.0]]\n"),
            ("object_detection", "reference_outputs: [[{label: car, x: 0, y: 0, w: 1, h: 1}]]\n"),
        ];
        for (use_case, reference) in valid {
            let yaml = format!(
                "requirement_uid: REQ-REF\nuse_case: {use_case}\n{reference}constraints:\n  \
                 - metric: return_code\n    operator: eq\n    value: 0\n"
            );
            parse_yaml(&yaml).unwrap_or_else(|e| panic!("{use_case}: {e:#}"));
        }
        let invalid = [
            ("classification", "reference_outputs: [0, 1]\n"),
            ("regression", "reference_outputs: [{label: cat, confidence: 0.9}]\n"),
            ("time_series_forecasting", "reference_outputs: [1.0]\n"),
            ("object_detection", "reference_outputs: [1]\n"),
        ];
        for (use_case, reference) in invalid {
            let yaml = format!(
                "requirement_uid: REQ-REF\nuse_case: {use_case}\n{reference}constraints:\n  \
                 - metric: return_code\n    operator: eq\n    value: 0\n"
            );
            let err = parse_yaml(&yaml).expect_err(use_case);
            let msg = format!("{err:#}");
            assert!(msg.contains("reference_outputs[0]"), "{use_case}: {msg}");
        }
    }

    /// Verifies: SRS-FUNC-003, SRS-FUNC-016
    #[test]
    fn empty_reference_lists_are_rejected() {
        let yaml = spec_with_extra("return_code", "eq", "0", "reference_outputs: []\n");
        let msg = format!("{:#}", parse_yaml(&yaml).unwrap_err());
        assert!(msg.contains("reference_outputs"), "{msg}");
        assert!(msg.contains("empty"), "{msg}");

        let yaml = spec_with_extra(
            "return_code",
            "eq",
            "0",
            "precision_reference: []\nprecision_tolerance: 0.1\n",
        );
        let msg = format!("{:#}", parse_yaml(&yaml).unwrap_err());
        assert!(msg.contains("precision_reference"), "{msg}");
        assert!(msg.contains("empty"), "{msg}");
    }

    /// Verifies: SRS-FUNC-003
    #[test]
    fn precision_reference_needs_a_tolerance() {
        let yaml = spec_with_extra("return_code", "eq", "0", "precision_reference: [1.0]\n");
        let msg = format!("{:#}", parse_yaml(&yaml).unwrap_err());
        assert!(msg.contains("precision_reference"), "{msg}");
        assert!(msg.contains("precision_tolerance"), "{msg}");
    }

    /// Verifies: SRS-FUNC-003
    #[test]
    fn requirement_uid_is_trimmed_and_must_not_be_blank() {
        let blank = spec_with_extra("return_code", "eq", "0", "")
            .replace("requirement_uid: REQ-UNIT", "requirement_uid: \"   \"");
        let msg = format!("{:#}", parse_yaml(&blank).unwrap_err());
        assert!(msg.contains("requirement_uid"), "{msg}");

        let padded = spec_with_extra("return_code", "eq", "0", "")
            .replace("requirement_uid: REQ-UNIT", "requirement_uid: \"  REQ-TRIM  \"");
        let spec = parse_yaml(&padded).expect("padded requirement_uid loads");
        assert_eq!(spec.requirement_uid, "REQ-TRIM");
    }

    /// Verifies: SRS-FUNC-003, SRS-IF-002
    #[test]
    fn infeasible_percentile_and_mode_combinations_are_rejected() {
        for (metric, reps, ok) in [
            ("time.latency_p50_ms", 1, false),
            ("time.latency_p50_ms", 2, true),
            ("time.latency_p95_ms", 19, false),
            ("time.latency_p95_ms", 20, true),
            ("time.latency_p99_ms", 99, false),
            ("time.latency_p99_ms", 100, true),
        ] {
            let yaml = spec_with_extra(metric, "lte", "100", &format!("repetitions: {reps}\n"));
            let result = parse_yaml(&yaml);
            if ok {
                result.unwrap_or_else(|e| panic!("{metric} with {reps} reps: {e:#}"));
            } else {
                let msg = format!("{:#}", result.unwrap_err());
                assert!(msg.contains(metric), "{metric} {reps}: {msg}");
                assert!(msg.contains("repetitions"), "{metric} {reps}: {msg}");
            }
        }

        let throughput_percentile = spec_with_extra(
            "time.latency_p99_ms",
            "lte",
            "100",
            "mode: throughput\nrepetitions: 100\n",
        );
        let msg = format!("{:#}", parse_yaml(&throughput_percentile).unwrap_err());
        assert!(msg.contains("latency mode only"), "{msg}");

        let latency_fps = spec_with_extra("time.throughput_fps", "gte", "10", "");
        let msg = format!("{:#}", parse_yaml(&latency_fps).unwrap_err());
        assert!(msg.contains("throughput mode only"), "{msg}");

        let throughput_fps =
            spec_with_extra("time.throughput_fps", "gte", "10", "mode: throughput\n");
        parse_yaml(&throughput_fps).expect("throughput_fps in throughput mode loads");
    }

    /// Verifies: SRS-FUNC-002, SRS-IF-002
    #[test]
    fn spec_timeout_must_stay_below_the_safety_timeout_with_a_margin() {
        let yaml = spec_with_extra("return_code", "eq", "0", "timeout_secs: 21600\n");
        let err = parse_yaml(&yaml).unwrap_err();
        let msg = format!("{err:#}");
        assert!(msg.contains("timeout_secs"), "{msg}");
        assert!(msg.contains("21600"), "{msg}");
        assert!(msg.contains("job_safety_timeout_secs"), "{msg}");
        assert!(msg.contains("14400"), "{msg}");
        assert!(msg.contains("raise"), "{msg}");

        // 1000 s timeout has a 100 s margin: the exact boundary is refused.
        let at_boundary = parse_yaml_limits(&yaml.replace("21600", "1000"), 300, 1100);
        assert!(at_boundary.is_err(), "timeout + margin == safety must be refused");
        parse_yaml_limits(&yaml.replace("21600", "1000"), 300, 1101)
            .expect("timeout + margin < safety loads");
    }

    /// Verifies: SRS-FUNC-002, SRS-FUNC-003
    #[test]
    fn all_errors_in_one_spec_are_reported_together() {
        let yaml = spec_with_extra(
            "memory.asan_errors",
            "lte",
            "0.5",
            "timeout_secs: 0\nrepetitions: 20000\n",
        );
        let msg = format!("{:#}", parse_yaml(&yaml).unwrap_err());
        assert!(msg.contains("timeout_secs"), "{msg}");
        assert!(msg.contains("repetitions"), "{msg}");
        assert!(msg.contains("integer"), "{msg}");
    }

    /// Verifies: SRS-FUNC-002, SRS-FUNC-003
    #[test]
    fn all_bad_spec_files_are_reported_together() {
        let dir = tempfile::tempdir().unwrap();
        let first = dir.path().join("first.sqt.yaml");
        let second = dir.path().join("second.sqt.yaml");
        std::fs::write(&first, spec_with_extra("return_code", "eq", "0", "timeout_secs: 0\n"))
            .unwrap();
        std::fs::write(&second, spec_with_extra("return_code", "eq", "0", "repetitions: 20000\n"))
            .unwrap();
        let err = load_specs(&[first.clone(), second.clone()], 300, 14_400).unwrap_err();
        let msg = format!("{err:#}");
        assert!(msg.contains("first.sqt.yaml"), "{msg}");
        assert!(msg.contains("second.sqt.yaml"), "{msg}");
        assert!(msg.contains("timeout_secs"), "{msg}");
        assert!(msg.contains("repetitions"), "{msg}");
    }

    /// Verifies: SRS-FUNC-002, SRS-FUNC-003
    #[test]
    fn oversized_spec_file_is_refused_before_reading() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("huge.sqt.yaml");
        // A sparse file: the size is checked from metadata, never read.
        std::fs::File::create(&path).unwrap().set_len(MAX_SPEC_FILE_BYTES + 1).unwrap();
        let err = load_specs(&[path], 300, 14_400).unwrap_err();
        let msg = format!("{err:#}");
        assert!(msg.contains("size budget"), "{msg}");
        assert!(msg.contains("huge.sqt.yaml"), "{msg}");
    }

    fn test_profile() -> ApiProfile {
        crate::api_profile::parse_api_profile(
            "name: Test API\nversion: '1'\nelements:\n  - id: load_model\n  - id: run_inference\n",
        )
        .unwrap()
    }

    /// Verifies: SRS-FUNC-021
    #[test]
    fn exercises_of_declared_elements_are_kept() {
        let profile = test_profile();
        let yaml = "requirement_uid: REQ-EX\nuse_case: regression\nexercises: [load_model, \
                    run_inference]\nconstraints:\n  - metric: return_code\n    operator: eq\n    \
                    value: 0\n";
        let spec = parse_yaml_with_profile(yaml, &profile).unwrap().remove(0);
        assert_eq!(spec.exercises, ["load_model", "run_inference"]);
        // A spec without exercises is still valid with a profile configured.
        let plain = parse_yaml_with_profile(
            &yaml.replace("exercises: [load_model, run_inference]\n", ""),
            &profile,
        )
        .unwrap()
        .remove(0);
        assert!(plain.exercises.is_empty());
    }

    /// Verifies: SRS-FUNC-021
    #[test]
    fn exercises_without_a_profile_are_refused() {
        let yaml = "requirement_uid: REQ-EX\nuse_case: regression\nexercises: [load_model]\n\
                    constraints:\n  - metric: return_code\n    operator: eq\n    value: 0\n";
        let err = parse_yaml_all(yaml).expect_err("exercises need a configured profile");
        let message = format!("{err:#}");
        assert!(message.contains("REQ-EX"), "{message}");
        assert!(message.contains("api_profile"), "{message}");
        assert!(message.contains("load_model"), "{message}");
    }

    /// Verifies: SRS-FUNC-021
    #[test]
    fn unknown_exercised_element_is_refused_naming_file_and_uid_and_id() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("bad-exercises.sqt.yaml");
        std::fs::write(
            &path,
            "requirement_uid: REQ-EX-BAD\nuse_case: regression\nexercises: [not_an_element]\n\
             constraints:\n  - metric: return_code\n    operator: eq\n    value: 0\n",
        )
        .unwrap();
        let profile = test_profile();
        let err = load_specs_with_profile(std::slice::from_ref(&path), 300, 14_400, Some(&profile))
            .expect_err("an unknown exercised element must be refused");
        let message = format!("{err:#}");
        assert!(message.contains("bad-exercises.sqt.yaml"), "{message}");
        assert!(message.contains("REQ-EX-BAD"), "{message}");
        assert!(message.contains("not_an_element"), "{message}");
    }

    /// Verifies: SRS-FUNC-013
    #[test]
    fn example_req_ml_l_003_threshold_can_actually_fail() {
        let path =
            Path::new(env!("CARGO_MANIFEST_DIR")).join("../examples/specs/REQ-ML-L-003.sqt.yaml");
        let specs = load_specs(&[path], 60, 14_400).unwrap();
        let cpu = specs[0]
            .constraints
            .iter()
            .find(|c| c.metric_name() == "cpu.avg_normalized_pct")
            .expect("example constrains cpu.avg_normalized_pct");
        assert!(
            cpu.expected() <= 100.0,
            "cpu.avg_normalized_pct is capped at 100, so a threshold above it can never fail"
        );
    }
}
