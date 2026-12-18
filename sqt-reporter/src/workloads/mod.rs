// SPDX-FileCopyrightText: 2026 Ateleris GmbH
// SPDX-License-Identifier: ESA-PL-permissive-2.4

//! Representative workloads (SRS-FUNC-022): a small synthetic workload per
//! workload type of the ML Space Profile, delivered with the SQT, which a
//! project narrows or extends through its configuration.
//!
//! The built-in workload files live in the repository's top-level
//! `workloads/` directory and are embedded into the `sqt-reporter` binary at
//! build time: the release tarball ships the binary (plus licence, notice and
//! README), so embedding is what makes "delivered with the SQT" hold for an
//! installed binary. A project adds its own workload files with
//! `workloads.extra` (same format, paths relative to the configuration file).
//!
//! A workload is not a requirement: it carries a `workload_id`
//! (`sqt.builtin.<type>` for the built-ins) instead of a `requirement_uid`, so
//! it never appears as a requirement row in the traceability matrix. Its
//! constraints are evaluated like a specification's, and additionally the run
//! records whether the binary loaded the workload, executed it (exit code 0)
//! and returned a valid result in the workload type's output shape.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{Context, bail};
use schemars::JsonSchema;
use serde::Deserialize;
use sqt_types::WorkloadType;

use crate::api_profile::ApiProfile;
use crate::config::{BuiltinWorkloads, WorkloadsConfig};
use crate::constraint::{Constraint, ConstraintOutcome};
use crate::metrics::Target;
use crate::specs::loader::{
    MAX_SPEC_FILE_BYTES, ML_SPACE_PROFILE, RawConstraint, RawInput, RawTestSpec, UseCaseKey,
    convert_spec,
};
use crate::specs::{Measurement, UnreconcilableConstraint};

/// The built-in workload of a workload type, embedded from `workloads/`.
fn builtin_yaml(workload_type: &WorkloadType) -> &'static str {
    match workload_type {
        WorkloadType::ObjectDetection => include_str!("../../../workloads/object_detection.yaml"),
        WorkloadType::ImageClassification => {
            include_str!("../../../workloads/image_classification.yaml")
        }
        WorkloadType::PixelSegmentation => {
            include_str!("../../../workloads/pixel_segmentation.yaml")
        }
        WorkloadType::Classification => include_str!("../../../workloads/classification.yaml"),
        WorkloadType::Regression => include_str!("../../../workloads/regression.yaml"),
        WorkloadType::TimeSeriesForecasting => {
            include_str!("../../../workloads/time_series_forecasting.yaml")
        }
    }
}

/// One representative workload: the workload type it covers, its inline
/// input, the measurement settings, its constraints and the reference output
/// entries its result is validated and scored against.
#[derive(Debug, Clone)]
pub struct Workload {
    /// Identifier of the workload, e.g. `sqt.builtin.regression`; unique
    /// within a run. Not a requirement UID and never a traceability row.
    pub workload_id: String,
    /// Workload type of the ML Space Profile the workload covers.
    pub workload_type: WorkloadType,
    /// Inline input and timeout of the job.
    pub target: Target,
    /// Measured runs and how the Runner measures them.
    pub measurement: Measurement,
    /// Constraints the measurements and output must meet.
    pub constraints: Vec<Constraint>,
    /// Constraints whose unit does not reduce to the metric's unit; each is a
    /// failing outcome.
    pub unreconcilable: Vec<UnreconcilableConstraint>,
    /// Reference output entries, one per input entry, in the output shape of
    /// the workload's type.
    pub reference_outputs: Arc<Vec<serde_json::Value>>,
    /// API-profile element ids the workload exercises (SRS-FUNC-021); the
    /// built-in workloads declare none (the profile is project-specific).
    pub exercises: Vec<String>,
}

/// Result of one workload: the load/execute/valid triple, its constraint
/// outcomes and the evidence behind it (SRS-FUNC-022).
#[derive(Debug, Clone)]
#[expect(
    clippy::struct_excessive_bools,
    reason = "the load/execute/valid triple, passed and whether the run executed the workload are the separate facts SRS-FUNC-022 and SRS-FUNC-023 record"
)]
pub struct WorkloadResult {
    /// The workload.
    pub workload: Workload,
    /// The binary started: the job completed or timed out on the Runner (it
    /// did not fail with `EXECUTION_ERROR`, including the never-ran case of
    /// #144, nor end without a response).
    pub loaded: bool,
    /// The job completed with return code 0.
    pub executed: bool,
    /// The job's outputs parse as the output shape of the workload's type,
    /// with one entry per input entry.
    pub valid: bool,
    /// One outcome per declared constraint, then one per unreconcilable
    /// constraint.
    pub outcomes: Vec<ConstraintOutcome>,
    /// Ids of the evidence artefacts behind this result.
    pub evidence: Vec<String>,
    /// Why the triple is not all true, or the Runner's error, when there is
    /// one.
    pub message: Option<String>,
    /// Outcome class of the workload (SRS-FUNC-023): `Pass`, `Fail`,
    /// `NotSupported`, `InfraError` or `Cancelled`.
    pub outcome_kind: crate::report::OutcomeKind,
    /// `true` when the run executed the workload (its job was submitted and
    /// evaluated), even if the binary, the Runner or a constraint failed.
    /// `false` when the run stopped before evaluation (blocked), a
    /// termination signal skipped its job, or its job was cancelled on the
    /// Runner: such a workload declares API-profile elements without
    /// exercising them (SRS-FUNC-023).
    pub executed_by_run: bool,
}

impl WorkloadResult {
    /// Whether the workload passed: loaded, executed and valid, and every
    /// declared constraint passed.
    #[must_use]
    pub fn passed(&self) -> bool {
        self.loaded
            && self.executed
            && self.valid
            && !self.outcomes.is_empty()
            && self.outcomes.iter().all(|o| o.passed)
    }
}

/// A workload as written in a workload file: the specification fields, with
/// `workload_id` in place of `requirement_uid` and a mandatory `use_case`
/// (one workload covers one workload type; there is no fan-out).
#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct RawWorkload {
    /// Identifier of the workload, e.g. `sqt.builtin.regression`; must not be
    /// empty and must be unique within a run. Not a requirement UID.
    #[schemars(length(min = 1), pattern(r"\S"))]
    workload_id: String,
    /// Workload type of the ML Space Profile the workload covers; required
    /// (a workload covers exactly one workload type).
    #[schemars(with = "String")]
    use_case: String,
    /// Optional inline input delivered to the binary with the job request:
    /// `{ file: <path relative to the workload file> }` or `{ text: "..." }`.
    #[serde(default)]
    input: Option<RawInput>,
    /// Measured runs of the binary; 1 to 10000, default 1.
    #[serde(default)]
    #[schemars(range(min = 1, max = 10_000), extend("x-unit" = "runs"))]
    repetitions: Option<u32>,
    /// Runs before measurement starts, whose results are discarded; 0 to
    /// 10000, default 0.
    #[serde(default)]
    #[schemars(range(min = 0, max = 10_000), extend("x-unit" = "runs"))]
    warmup_repetitions: Option<u32>,
    /// Measurement mode: `latency` (default) or `throughput`.
    #[serde(default)]
    #[schemars(with = "Option<String>")]
    mode: Option<sqt_types::MeasurementMode>,
    /// Upper bound in seconds for the binary's runs, warm-up included; at
    /// least 1. Defaults to `runner.job_timeout_secs`.
    #[serde(default)]
    #[schemars(range(min = 1), extend("x-unit" = "s"))]
    timeout_secs: Option<u64>,
    /// One or more constraints the measurements and output must meet; at
    /// least one is required.
    #[schemars(length(min = 1))]
    constraints: Vec<RawConstraint>,
    /// Reference outputs for client-side `ml.*` evaluation and for the
    /// `valid` check: one entry per input entry, with the same per-entry
    /// shape as `output.outputs` for the workload's output type. Required and
    /// non-empty.
    #[schemars(length(min = 1))]
    reference_outputs: Vec<serde_json::Value>,
    /// API-profile element ids the workload exercises (SRS-FUNC-021), each
    /// naming an element of the configured `api_profile`. Optional; refused
    /// when no profile is configured or an id is not in the profile. The
    /// built-in workloads declare none.
    #[serde(default)]
    exercises: Vec<String>,
}

/// Convert one workload file's text into a validated [`Workload`].
fn convert_workload(
    yaml: &str,
    source: &str,
    dir: &Path,
    default_timeout_secs: u64,
    job_safety_timeout_secs: u64,
    api_profile: Option<&ApiProfile>,
) -> anyhow::Result<Workload> {
    let raw: RawWorkload =
        serde_saphyr::from_str(yaml).with_context(|| format!("parsing YAML in '{source}'"))?;
    let id = raw.workload_id.trim().to_string();
    let label = if id.is_empty() { "<empty workload_id>".to_string() } else { id.clone() };
    if id.is_empty() {
        bail!("workload_id in workload '{source}' must not be empty");
    }
    if raw.reference_outputs.is_empty() {
        bail!(
            "workload '{label}' in '{source}' declares no reference_outputs; a workload needs one \
             reference entry per input entry to validate its result"
        );
    }
    // A workload is validated by the specification rules, so constraints,
    // units, reference shapes, timeout, repetitions and `exercises` follow
    // exactly the same rules (SRS-FUNC-003, SRS-FUNC-021).
    let spec_raw = RawTestSpec {
        requirement_uid: raw.workload_id,
        use_case: UseCaseKey::Named(raw.use_case),
        input: raw.input,
        repetitions: raw.repetitions,
        warmup_repetitions: raw.warmup_repetitions,
        mode: raw.mode,
        timeout_secs: raw.timeout_secs,
        constraints: raw.constraints,
        reference_outputs: Some(raw.reference_outputs),
        precision_reference: None,
        precision_tolerance: None,
        instrumentation: Vec::new(),
        exercises: raw.exercises,
    };
    let mut specs =
        convert_spec(spec_raw, dir, default_timeout_secs, job_safety_timeout_secs, api_profile)
            .with_context(|| format!("invalid workload in '{source}'"))?;
    let spec = specs
        .pop()
        .ok_or_else(|| anyhow::anyhow!("workload '{label}' in '{source}' produced no workload"))?;
    let reference_outputs = spec.reference_outputs.ok_or_else(|| {
        anyhow::anyhow!("workload '{label}' in '{source}' has no reference outputs")
    })?;
    Ok(Workload {
        workload_id: spec.requirement_uid,
        workload_type: spec.workload_type,
        target: spec.target,
        measurement: spec.measurement,
        constraints: spec.constraints,
        unreconcilable: spec.unreconcilable,
        reference_outputs,
        exercises: spec.exercises,
    })
}

/// The built-in workload types selected by `builtin`, in ML Space Profile
/// order, each with the source name and YAML embedded in the binary.
fn builtin_sources(builtin: &BuiltinWorkloads) -> Vec<(String, &'static str)> {
    let selected: Vec<&WorkloadType> = match builtin {
        BuiltinWorkloads::None => Vec::new(),
        BuiltinWorkloads::All => ML_SPACE_PROFILE.iter().collect(),
        BuiltinWorkloads::Types(types) => {
            ML_SPACE_PROFILE.iter().filter(|profile_type| types.contains(profile_type)).collect()
        }
    };
    selected
        .into_iter()
        .map(|workload_type| {
            let name = crate::report::workload_name(workload_type);
            (format!("builtin:{name}"), builtin_yaml(workload_type))
        })
        .collect()
}

/// Load the workloads selected by `config`: the built-in set (`builtin`) and
/// the project's own files (`extra`, paths already resolved against the
/// configuration file's directory). Every file is validated with the
/// specification rules and all errors are reported together. A duplicate
/// `workload_id` is refused.
///
/// # Errors
///
/// Returns an error naming every workload file that could not be read,
/// exceeded the size budget, failed YAML deserialization or failed validation,
/// and any duplicate `workload_id`.
pub fn load_configured(
    config: &WorkloadsConfig,
    default_timeout_secs: u64,
    job_safety_timeout_secs: u64,
    api_profile: Option<&ApiProfile>,
) -> anyhow::Result<Vec<Workload>> {
    let mut errors: Vec<String> = Vec::new();
    let mut workloads: Vec<Workload> = Vec::new();
    let mut seen: Vec<String> = Vec::new();
    for (source, yaml) in builtin_sources(&config.builtin) {
        match convert_workload(
            yaml,
            &source,
            Path::new("."),
            default_timeout_secs,
            job_safety_timeout_secs,
            api_profile,
        ) {
            Ok(workload) => push_unique(workload, &source, &mut workloads, &mut seen, &mut errors),
            Err(e) => errors.push(format!("failed to load workload '{source}': {e:#}")),
        }
    }
    for path in &config.extra {
        let source = path.display().to_string();
        let dir = path.parent().unwrap_or_else(|| Path::new("."));
        match load_extra_file(path, dir, default_timeout_secs, job_safety_timeout_secs, api_profile)
        {
            Ok(workload) => push_unique(workload, &source, &mut workloads, &mut seen, &mut errors),
            Err(e) => errors.push(format!("failed to load workload file '{source}': {e:#}")),
        }
    }
    if !errors.is_empty() {
        bail!("failed to load {} workload(s):\n{}", errors.len(), errors.join("\n"));
    }
    Ok(workloads)
}

/// Push `workload` unless its `workload_id` was already loaded, in which case
/// `errors` names the duplicate.
fn push_unique(
    workload: Workload,
    source: &str,
    workloads: &mut Vec<Workload>,
    seen: &mut Vec<String>,
    errors: &mut Vec<String>,
) {
    if seen.contains(&workload.workload_id) {
        errors.push(format!(
            "duplicate workload_id '{}' in '{source}'; workload ids must be unique within a run",
            workload.workload_id
        ));
        return;
    }
    seen.push(workload.workload_id.clone());
    workloads.push(workload);
}

/// Read and validate one extra workload file.
fn load_extra_file(
    path: &Path,
    dir: &Path,
    default_timeout_secs: u64,
    job_safety_timeout_secs: u64,
    api_profile: Option<&ApiProfile>,
) -> anyhow::Result<Workload> {
    let metadata = std::fs::metadata(path)
        .with_context(|| format!("reading metadata of '{}'", path.display()))?;
    if metadata.len() > MAX_SPEC_FILE_BYTES {
        bail!(
            "workload file '{}' is {} bytes, over the {MAX_SPEC_FILE_BYTES} byte size budget",
            path.display(),
            metadata.len()
        );
    }
    let content =
        std::fs::read_to_string(path).with_context(|| format!("reading '{}'", path.display()))?;
    convert_workload(
        &content,
        &path.display().to_string(),
        dir,
        default_timeout_secs,
        job_safety_timeout_secs,
        api_profile,
    )
}

/// Load one workload from YAML text (used by the tests and the built-in
/// set).
///
/// # Errors
///
/// As [`load_configured`]: returns a message when the YAML is invalid or the
/// workload fails validation.
pub fn parse_workload(
    yaml: &str,
    dir: &Path,
    default_timeout_secs: u64,
    job_safety_timeout_secs: u64,
    api_profile: Option<&ApiProfile>,
) -> anyhow::Result<Workload> {
    convert_workload(
        yaml,
        "<workload>",
        dir,
        default_timeout_secs,
        job_safety_timeout_secs,
        api_profile,
    )
}

/// The path of the built-in workload source directory in the repository.
pub fn builtin_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../workloads")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api_profile::parse_api_profile;
    use crate::config::{BuiltinWorkloads, WorkloadsConfig};

    /// Convert one workload YAML string with the default limits.
    fn parse(yaml: &str) -> anyhow::Result<Workload> {
        parse_workload(yaml, Path::new("."), 300, 14_400, None)
    }

    /// A minimal valid workload file.
    fn workload_yaml(id: &str, extra: &str) -> String {
        format!(
            "workload_id: {id}\nuse_case: regression\ninput:\n  text: \"[1.0]\"\n{extra}\
             constraints:\n  - metric: return_code\n    operator: eq\n    value: 0\n\
             reference_outputs:\n  - 1.0\n"
        )
    }

    /// Verifies: SRS-FUNC-022
    #[test]
    fn builtin_set_covers_every_workload_type_once() {
        let config = WorkloadsConfig { builtin: BuiltinWorkloads::All, extra: Vec::new() };
        let workloads = load_configured(&config, 300, 14_400, None).unwrap();
        assert_eq!(workloads.len(), 6);
        for workload_type in ML_SPACE_PROFILE {
            let matching: Vec<&Workload> =
                workloads.iter().filter(|w| w.workload_type == workload_type).collect();
            assert_eq!(matching.len(), 1, "{workload_type:?}");
            let expected_id =
                format!("sqt.builtin.{}", crate::report::workload_name(&workload_type));
            assert_eq!(matching[0].workload_id, expected_id);
            assert!(matching[0].target.input.is_some(), "built-in workloads carry inline input");
            assert!(matching[0].reference_outputs.len() >= 2);
        }
    }

    /// Verifies: SRS-FUNC-022
    #[test]
    fn workload_requires_a_reference_output_list_and_a_known_use_case() {
        let no_refs = "workload_id: proj.x\nuse_case: regression\nconstraints:\n  \
                       - metric: return_code\n    operator: eq\n    value: 0\n";
        let msg = format!("{:#}", parse(no_refs).unwrap_err());
        assert!(msg.contains("reference_outputs"), "{msg}");

        let empty_refs = format!("{no_refs}reference_outputs: []\n");
        let msg = format!("{:#}", parse(&empty_refs).unwrap_err());
        assert!(msg.contains("reference_outputs"), "{msg}");

        let unknown =
            workload_yaml("proj.x", "").replace("use_case: regression", "use_case: depth");
        let msg = format!("{:#}", parse(&unknown).unwrap_err());
        assert!(msg.contains("depth"), "{msg}");

        let missing = workload_yaml("proj.x", "").replace("use_case: regression\n", "");
        assert!(parse(&missing).is_err(), "use_case is required on a workload");
    }

    /// Verifies: SRS-FUNC-022
    #[test]
    fn workload_id_is_trimmed_and_must_not_be_blank() {
        let padded = workload_yaml("proj.x", "")
            .replace("workload_id: proj.x", "workload_id: \"  proj.x  \"");
        assert_eq!(parse(&padded).unwrap().workload_id, "proj.x");
        let blank =
            workload_yaml("proj.x", "").replace("workload_id: proj.x", "workload_id: \"   \"");
        let msg = format!("{:#}", parse(&blank).unwrap_err());
        assert!(msg.contains("workload_id"), "{msg}");
    }

    /// Verifies: SRS-FUNC-022
    #[test]
    fn workload_fields_are_validated_by_the_spec_rules() {
        // Unknown keys, a bad constraint metric and a wrong reference shape are
        // refused with the same rules as a specification.
        for (yaml, needle) in [
            (workload_yaml("proj.x", "requirement_uid: REQ-1\n"), "requirement_uid"),
            (workload_yaml("proj.x", "").replace("return_code", "no.such"), "no.such"),
            (
                workload_yaml("proj.x", "")
                    .replace("use_case: regression", "use_case: classification")
                    .replace("- 1.0", "- {not: a number}"),
                "reference_outputs[0]",
            ),
            (
                workload_yaml("proj.x", "")
                    .replace("value: 0", "value: 0\ntimeout_secs: 0")
                    .replace("constraints:", "timeout_secs: 0\nconstraints:"),
                "timeout_secs",
            ),
        ] {
            let err = parse(&yaml).expect_err(needle);
            assert!(format!("{err:#}").contains(needle), "{needle}: {err:#}");
        }
    }

    /// Verifies: SRS-FUNC-022
    #[test]
    fn workload_input_file_is_read_relative_to_the_workload_file() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("input.bin"), "data").unwrap();
        let path = dir.path().join("w.yaml");
        std::fs::write(
            &path,
            workload_yaml("proj.file", "").replace("text: \"[1.0]\"", "file: input.bin"),
        )
        .unwrap();
        let workload =
            parse_workload(&std::fs::read_to_string(&path).unwrap(), dir.path(), 300, 14_400, None)
                .unwrap();
        let input = workload.target.input.expect("input loaded");
        assert_eq!(input.wire.data, "data");
        assert_eq!(input.label, "input.bin");
    }

    /// Verifies: SRS-FUNC-022, SRS-FUNC-021
    #[test]
    fn workload_exercises_are_validated_against_the_profile() {
        let profile = parse_api_profile(
            "name: P\nversion: '1'\nelements:\n  - id: load_model\n  - id: run_inference\n",
        )
        .unwrap();
        let yaml = workload_yaml("proj.ex", "exercises: [load_model]\n");
        let workload = parse_workload(&yaml, Path::new("."), 300, 14_400, Some(&profile)).unwrap();
        assert_eq!(workload.exercises, ["load_model"]);
        // Without a profile, exercises are refused.
        let msg = format!("{:#}", parse(&yaml).unwrap_err());
        assert!(msg.contains("api_profile"), "{msg}");
        // An unknown element is refused.
        let bad = workload_yaml("proj.ex", "exercises: [missing]\n");
        let msg = format!(
            "{:#}",
            parse_workload(&bad, Path::new("."), 300, 14_400, Some(&profile)).unwrap_err()
        );
        assert!(msg.contains("missing"), "{msg}");
    }

    /// Verifies: SRS-FUNC-022
    #[test]
    fn a_workload_passes_only_with_the_full_triple_and_passing_constraints() {
        let workload = parse(&workload_yaml("proj.x", "")).unwrap();
        let passing = |loaded, executed, valid| WorkloadResult {
            workload: workload.clone(),
            loaded,
            executed,
            valid,
            outcomes: vec![ConstraintOutcome {
                passed: true,
                actual: 0.0,
                expected: 0.0,
                message: "PASS".into(),
                evidence: std::collections::HashMap::default(),
            }],
            evidence: Vec::new(),
            message: None,
            outcome_kind: crate::report::OutcomeKind::Pass,
            executed_by_run: true,
        };
        assert!(passing(true, true, true).passed());
        assert!(!passing(false, true, true).passed());
        assert!(!passing(true, false, true).passed());
        assert!(!passing(true, true, false).passed());
        let mut failing_constraint = passing(true, true, true);
        failing_constraint.outcomes[0].passed = false;
        assert!(!failing_constraint.passed());
    }
}
