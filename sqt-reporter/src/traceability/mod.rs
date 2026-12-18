// SPDX-FileCopyrightText: 2026 Ateleris GmbH
// SPDX-License-Identifier: ESA-PL-permissive-2.4

//! Traceability matrix builder (T-053).
//!
//! Builds a traceability matrix from the run report and the declared
//! `RequirementSet`, then writes it as both `traceability.json` and
//! `traceability.txt` from one model (SRS-FUNC-010, SRS-DATA-002, SRS-DATA-003).
//! When the Runner declares no requirement documents, the matrix is still
//! written: its rows are the project's specifications, marked
//! `project_declared`, with a note that no requirement baseline was available
//! (#158).

use std::collections::BTreeMap;
use std::path::Path;

use anyhow::Result;
use serde::Serialize;

use crate::baseline::{Requirement, RequirementSet};
use crate::report::{OutcomeKind, Report, RunProvenance, SpecReport};

/// Version of the traceability matrix format.
///
/// 2.0 was the previous schema. 3.0 is the major bump #158 forces: the
/// `status` enum gains `unclassified` and `project_declared` (non-additive
/// for a closed-enum consumer, the same rule that made the report 2.0), the
/// matrix carries the run provenance (SRS-DATA-003), per-requirement
/// constraint values (SRS-FUNC-010) and the per-specification measurement
/// settings. The two representations are rendered from the same facts.
/// 3.1 adds the optional `provenance.api_profile` record (SRS-FUNC-021) in
/// step with the report schema.
/// 3.2 adds the optional `api_coverage` section (SRS-FUNC-023) in step with
/// the report schema.
pub const SCHEMA_VERSION: &str = "3.2";

/// Note carried by a matrix built without a Runner-declared requirement
/// baseline (#158): the project's specifications are listed as
/// `project_declared` rows and coverage against a baseline cannot be checked.
pub const NO_BASELINE_NOTE: &str = "No requirement baseline was available from the Runner, so \
coverage against a baseline could not be checked; the matrix lists the project's specifications \
as project-declared rows.";

/// How a requirement is covered in a run.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum TraceStatus {
    /// Covered by spec + job — outcome recorded.
    Tested,
    /// Non-Test verification method; no job needed. A specification the
    /// project ran for the UID is shown too: `outcome`, evidence and
    /// constraints are filled when results exist.
    CompliantByDeclaration,
    /// Testable but no spec matched.
    Uncovered,
    /// Declared without a verification method (SRS-FUNC-018); listed, not
    /// dropped, and filled when the project has a specification for it.
    Unclassified,
    /// A UID with results that the Runner did not declare: a project-declared
    /// specification only (#158).
    ProjectDeclared,
}

/// One evaluated constraint value of a requirement (SRS-FUNC-010).
#[derive(Debug, Clone, Serialize)]
pub struct TraceConstraint {
    /// Wire name of the metric, e.g. `time.avg_ms`.
    pub metric: String,
    /// Comparison operator, e.g. `<=`.
    pub operator: String,
    /// Threshold of the constraint; `null` in JSON when nothing was measured.
    pub expected: f64,
    /// Measured value; `null` in JSON when nothing was measured.
    pub actual: f64,
    /// Unit of `actual` and `expected`, e.g. `ms`; empty for counts.
    pub unit: String,
    /// Outcome kind: `PASS`, `FAIL`, `INFRA_ERROR`, `NOT_SUPPORTED` or
    /// `CANCELLED`.
    pub outcome: String,
    /// Human-readable result message.
    pub message: String,
}

/// Measurement settings of one specification result of a requirement
/// (SRS-IF-002, SRS-DATA-003).
#[derive(Debug, Clone, Serialize)]
pub struct TraceMeasurement {
    /// Workload type the job ran.
    pub workload_type: String,
    /// Measured runs requested.
    pub repetitions: u32,
    /// Warm-up runs requested.
    pub warmup_repetitions: u32,
    /// `latency` or `throughput`.
    pub mode: String,
    /// Outcome kind of this specification result.
    pub outcome: String,
    /// Evidence ids of this specification result.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub evidence_paths: Vec<String>,
}

/// One row of the traceability matrix (SRS-FUNC-010).
#[derive(Debug, Clone, Serialize)]
pub struct TraceEntry {
    /// Requirement UID.
    pub uid: String,
    /// Requirement title.
    pub title: String,
    /// How the requirement is covered.
    pub status: TraceStatus,
    /// Verification methods from the requirement.
    pub verification_methods: Vec<String>,
    /// Combined outcome: `"PASS"`, `"FAIL"`, `"CANCELLED"`, `"NOT_SUPPORTED"`,
    /// `"INFRA_ERROR"`, or `None` when no result exists.
    pub outcome: Option<String>,
    /// Evidence ids of the matching results: paths relative to the run
    /// directory, listed in `evidence/manifest.json`.
    pub evidence_paths: Vec<String>,
    /// Values of the constraints evaluated for this requirement
    /// (SRS-FUNC-010).
    pub constraints: Vec<TraceConstraint>,
    /// Measurement settings of each specification result of this requirement
    /// (SRS-DATA-003).
    pub measurements: Vec<TraceMeasurement>,
}

/// The traceability matrix of a run, written as JSON and text (SRS-DATA-002).
#[derive(Debug, Serialize)]
pub struct TraceabilityMatrix {
    /// Version of the matrix format.
    pub schema_version: &'static str,
    /// Generation time, RFC 3339 UTC.
    pub generated_at: String,
    /// Provenance: the same record as the report (SRS-DATA-003).
    pub provenance: RunProvenance,
    /// Present when the Runner declared no requirement baseline: the matrix
    /// is built from the project's specifications only (#158). Optional and
    /// additive within schema 3.0.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
    /// Counts by coverage and outcome.
    pub summary: TraceSummary,
    /// One row per requirement or project-declared result UID.
    pub entries: Vec<TraceEntry>,
    /// API-profile coverage (SRS-FUNC-023), in step with the report's
    /// `api_coverage` section. Omitted from the JSON when no API profile is
    /// configured. Schema 3.2.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub api_coverage: Option<crate::coverage::ApiCoverage>,
}

/// Counts of the matrix rows.
#[derive(Debug, Serialize)]
pub struct TraceSummary {
    /// Requirements in the matrix.
    pub total: usize,
    /// Requirements covered by a specification with results.
    pub tested: usize,
    /// Requirements compliant by declaration.
    pub compliant_by_declaration: usize,
    /// Testable requirements without a specification.
    pub uncovered: usize,
    /// Requirements declared without a verification method.
    pub unclassified: usize,
    /// Result UIDs the Runner did not declare (project-declared only).
    pub project_declared: usize,
    /// Rows whose combined outcome is `PASS`.
    pub pass: usize,
    /// Rows whose combined outcome is `FAIL`.
    pub fail: usize,
    /// Rows whose combined outcome is `INFRA_ERROR`.
    pub infra_error: usize,
    /// Rows this Runner cannot measure (#103).
    pub not_supported: usize,
    /// Rows whose job was cancelled on the Runner (#119).
    pub cancelled: usize,
}

/// One label/value fact of the matrix (SRS-DATA-002). `path` is the dotted
/// JSON field path, `label` the human-readable line label, and `value` the
/// exact text both representations carry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TraceFact {
    /// Dotted JSON field path, e.g. `entries[0].constraints[0].metric`.
    pub path: String,
    /// Label in the text representation.
    pub label: String,
    /// Value carried by both representations.
    pub value: String,
}

/// The outcome of a requirement from all its specification results: `FAIL`
/// if any failed, else `INFRA_ERROR` if any hit an infrastructure error, else
/// `NOT_SUPPORTED` if this Runner cannot measure any of them (#103), else
/// `CANCELLED` if any job was cancelled on the Runner (#119), else `PASS`.
/// The gate failures rank first, so a problem found before the run was
/// stopped stays visible; `None` without results. A requirement passes only if every
/// workload type it was run for passed (SRS-FUNC-019).
pub fn combined_outcome(results: &[&crate::specs::SpecResult]) -> Option<&'static str> {
    if results.is_empty() {
        return None;
    }
    let kinds: Vec<OutcomeKind> =
        results.iter().map(|r| crate::coverage::spec_outcome(r)).collect();
    crate::coverage::aggregate_outcome(&kinds).map(|k| crate::coverage::outcome_name(&k))
}

/// Combined outcome of the report entries of one requirement, in the same
/// ranking as [`combined_outcome`].
fn combined_report_outcome(results: &[&SpecReport]) -> Option<String> {
    let kinds: Vec<OutcomeKind> = results.iter().map(|r| r.outcome_kind.clone()).collect();
    crate::coverage::aggregate_outcome(&kinds).map(|k| crate::coverage::outcome_name(&k).to_owned())
}

/// Wire name of an outcome kind.
fn outcome_name(kind: &OutcomeKind) -> String {
    crate::coverage::outcome_name(kind).to_owned()
}

/// Wire name of a measurement mode.
fn mode_name(mode: &sqt_types::MeasurementMode) -> String {
    match mode {
        sqt_types::MeasurementMode::Latency => "latency",
        sqt_types::MeasurementMode::Throughput => "throughput",
    }
    .to_owned()
}

/// Build one entry from its declared part and the report results for its UID.
fn entry_for(
    uid: String,
    title: String,
    status: TraceStatus,
    verification_methods: Vec<String>,
    results: &[&SpecReport],
) -> TraceEntry {
    let outcome = combined_report_outcome(results);
    let evidence_paths = results.iter().flat_map(|r| r.evidence_ids.clone()).collect();
    let constraints = results
        .iter()
        .flat_map(|r| {
            r.outcomes.iter().map(|o| TraceConstraint {
                metric: o.metric.clone(),
                operator: o.operator.clone(),
                expected: o.expected,
                actual: o.actual,
                unit: o.unit.clone(),
                outcome: outcome_name(&o.outcome_kind),
                message: o.message.clone(),
            })
        })
        .collect();
    let measurements = results
        .iter()
        .map(|r| TraceMeasurement {
            workload_type: crate::report::workload_name(&r.target.workload_type).to_owned(),
            repetitions: r.target.repetitions,
            warmup_repetitions: r.target.warmup_repetitions,
            mode: mode_name(&r.target.mode),
            outcome: outcome_name(&r.outcome_kind),
            evidence_paths: r.evidence_ids.clone(),
        })
        .collect();
    TraceEntry {
        uid,
        title,
        status,
        verification_methods,
        outcome,
        evidence_paths,
        constraints,
        measurements,
    }
}

/// Build a traceability matrix from the run report and the declared
/// requirement set.
///
/// The rows are the union of the declared requirements (`testable`,
/// `compliant_by_declaration`, `unclassified`) and the UIDs that have results
/// in the report (#158):
///
/// - a declared testable requirement with results → `Tested`, else `Uncovered`
/// - a compliant-by-declaration requirement → `CompliantByDeclaration`, with
///   its results, outcome and constraints shown when it has any
/// - an unclassified requirement → `Unclassified`, with results shown when it
///   has any (SRS-FUNC-018)
/// - a result UID the Runner did not declare → `ProjectDeclared`
///
/// Without a declared requirement set every result UID is `ProjectDeclared`
/// and the matrix carries [`NO_BASELINE_NOTE`] (#158).
///
/// A requirement with several results (a specification expanded per workload
/// type, SRS-FUNC-019) gets the combined outcome of [`combined_outcome`], the
/// evidence of all of them and all their constraint values.
pub fn build(report: &Report, req_set: &RequirementSet) -> TraceabilityMatrix {
    let mut entries = Vec::new();
    let mut declared: Vec<String> = Vec::new();

    let mut push_declared = |req: &Requirement, base: TraceStatus, testable: bool| {
        if declared.contains(&req.uid) {
            return;
        }
        declared.push(req.uid.clone());
        let results: Vec<&SpecReport> =
            report.results.iter().filter(|r| r.requirement_uid == req.uid).collect();
        let status = if testable && results.is_empty() { TraceStatus::Uncovered } else { base };
        entries.push(entry_for(
            req.uid.clone(),
            req.title.clone(),
            status,
            req.verification_methods.clone(),
            &results,
        ));
    };

    for req in &req_set.testable {
        push_declared(req, TraceStatus::Tested, true);
    }
    for req in &req_set.compliant_by_declaration {
        push_declared(req, TraceStatus::CompliantByDeclaration, false);
    }
    for req in &req_set.unclassified {
        push_declared(req, TraceStatus::Unclassified, false);
    }

    // Result UIDs not declared by the Runner: project-declared specifications
    // only (#158). One row per UID, in report order.
    let mut seen_results: Vec<String> = Vec::new();
    for r in &report.results {
        let uid = r.requirement_uid.as_str();
        if declared.iter().any(|d| d == uid) || seen_results.iter().any(|d| d == uid) {
            continue;
        }
        seen_results.push(uid.to_owned());
        let results: Vec<&SpecReport> =
            report.results.iter().filter(|r| r.requirement_uid == uid).collect();
        entries.push(entry_for(
            uid.to_owned(),
            String::new(),
            TraceStatus::ProjectDeclared,
            Vec::new(),
            &results,
        ));
    }

    let count_status =
        |status: &TraceStatus| entries.iter().filter(|e| &e.status == status).count();
    let count_outcome =
        |outcome: &str| entries.iter().filter(|e| e.outcome.as_deref() == Some(outcome)).count();

    TraceabilityMatrix {
        schema_version: SCHEMA_VERSION,
        generated_at: report.timestamp.clone(),
        provenance: report.provenance.clone(),
        note: req_set.is_empty().then(|| NO_BASELINE_NOTE.to_owned()),
        summary: TraceSummary {
            total: entries.len(),
            tested: count_status(&TraceStatus::Tested),
            compliant_by_declaration: count_status(&TraceStatus::CompliantByDeclaration),
            uncovered: count_status(&TraceStatus::Uncovered),
            unclassified: count_status(&TraceStatus::Unclassified),
            project_declared: count_status(&TraceStatus::ProjectDeclared),
            pass: count_outcome("PASS"),
            fail: count_outcome("FAIL"),
            infra_error: count_outcome("INFRA_ERROR"),
            not_supported: count_outcome("NOT_SUPPORTED"),
            cancelled: count_outcome("CANCELLED"),
        },
        entries,
        api_coverage: report.api_coverage.clone(),
    }
}

/// Render an `f64` the way JSON does, so the text and JSON representations
/// carry the same facts: `null` for NaN, otherwise the JSON number.
fn number_fact(value: f64) -> String {
    if value.is_nan() {
        "null".to_owned()
    } else {
        serde_json::to_string(&value).unwrap_or_else(|_| value.to_string())
    }
}

impl TraceabilityMatrix {
    /// The complete fact set of the matrix, shared by the JSON fields and the
    /// text rendering (SRS-DATA-002). The JSON serialisation carries every
    /// `path`; [`write_text`] prints every `label: value`.
    #[expect(
        clippy::too_many_lines,
        reason = "one projection lists every field of the matrix so the JSON and text cannot drift"
    )]
    pub fn facts(&self) -> Vec<TraceFact> {
        let mut facts = Vec::new();
        let mut push = |path: &str, label: &str, value: String| {
            facts.push(TraceFact { path: path.to_owned(), label: label.to_owned(), value });
        };

        push("schema_version", "Schema version", self.schema_version.to_owned());
        push("generated_at", "Generated", self.generated_at.clone());
        if let Some(note) = &self.note {
            push("note", "Note", note.clone());
        }

        let p = &self.provenance;
        push("provenance.sqt_version", "SQT version", p.sqt_version.clone());
        push("provenance.runner_version", "Runner version", p.runner_version.clone());
        push("provenance.runner_target_id", "Runner target", p.runner_target_id.clone());
        push("provenance.runner_os", "Runner OS", p.runner_os.clone());
        let toolchain: BTreeMap<_, _> = p.runner_toolchain_versions.iter().collect();
        for (key, value) in toolchain {
            push(
                &format!("provenance.runner_toolchain_versions.{key}"),
                &format!("Toolchain {key}"),
                value.clone(),
            );
        }
        let c = &p.config_summary;
        push("provenance.config_summary.project_name", "Project", c.project_name.clone());
        push(
            "provenance.config_summary.project_version",
            "Project version",
            c.project_version.clone(),
        );
        push("provenance.config_summary.runner_url", "Runner URL", c.runner_url.clone());
        if let Some(token_env) = &c.token_env {
            push("provenance.config_summary.token_env", "Token env", token_env.clone());
        }
        push(
            "provenance.config_summary.max_concurrent_jobs",
            "Max concurrent jobs",
            c.max_concurrent_jobs.to_string(),
        );
        push(
            "provenance.config_summary.max_concurrent_jobs_configured",
            "Max concurrent jobs configured",
            c.max_concurrent_jobs_configured.to_string(),
        );
        if let Some(bound) = c.runner_max_concurrent_jobs {
            push(
                "provenance.config_summary.runner_max_concurrent_jobs",
                "Runner max concurrent jobs",
                bound.to_string(),
            );
        }
        if let Some(profile) = &p.api_profile {
            push("provenance.api_profile.name", "API profile", profile.name.clone());
            push("provenance.api_profile.version", "API profile version", profile.version.clone());
            push("provenance.api_profile.id", "API profile id", profile.id.clone());
            push(
                "provenance.api_profile.element_count",
                "API profile elements",
                profile.element_count.to_string(),
            );
        }

        let s = &self.summary;
        for (path, label, value) in [
            ("total", "Total", s.total),
            ("tested", "Tested", s.tested),
            ("compliant_by_declaration", "Compliant by declaration", s.compliant_by_declaration),
            ("uncovered", "Uncovered", s.uncovered),
            ("unclassified", "Unclassified", s.unclassified),
            ("project_declared", "Project declared", s.project_declared),
            ("pass", "PASS", s.pass),
            ("fail", "FAIL", s.fail),
            ("infra_error", "INFRA_ERROR", s.infra_error),
            ("not_supported", "NOT_SUPPORTED", s.not_supported),
            ("cancelled", "CANCELLED", s.cancelled),
        ] {
            push(&format!("summary.{path}"), label, value.to_string());
        }

        for (i, entry) in self.entries.iter().enumerate() {
            let base = format!("entries[{i}]");
            let prefix = format!("Entry {} ", entry.uid);
            push(&format!("{base}.uid"), &format!("{prefix}UID"), entry.uid.clone());
            push(&format!("{base}.title"), &format!("{prefix}title"), entry.title.clone());
            let status = serde_json::to_value(&entry.status)
                .ok()
                .and_then(|v| v.as_str().map(str::to_owned))
                .unwrap_or_default();
            push(&format!("{base}.status"), &format!("{prefix}status"), status);
            for (j, method) in entry.verification_methods.iter().enumerate() {
                push(
                    &format!("{base}.verification_methods[{j}]"),
                    &format!("{prefix}verification method"),
                    method.clone(),
                );
            }
            if let Some(outcome) = &entry.outcome {
                push(&format!("{base}.outcome"), &format!("{prefix}outcome"), outcome.clone());
            }
            for (j, path) in entry.evidence_paths.iter().enumerate() {
                push(
                    &format!("{base}.evidence_paths[{j}]"),
                    &format!("{prefix}evidence"),
                    path.clone(),
                );
            }
            for (j, m) in entry.measurements.iter().enumerate() {
                let mbase = format!("{base}.measurements[{j}]");
                let mprefix = format!("{prefix}measurement {}", j + 1);
                push(
                    &format!("{mbase}.workload_type"),
                    &format!("{mprefix} workload"),
                    m.workload_type.clone(),
                );
                push(
                    &format!("{mbase}.repetitions"),
                    &format!("{mprefix} repetitions"),
                    m.repetitions.to_string(),
                );
                push(
                    &format!("{mbase}.warmup_repetitions"),
                    &format!("{mprefix} warmup repetitions"),
                    m.warmup_repetitions.to_string(),
                );
                push(&format!("{mbase}.mode"), &format!("{mprefix} mode"), m.mode.clone());
                push(&format!("{mbase}.outcome"), &format!("{mprefix} outcome"), m.outcome.clone());
                for (k, path) in m.evidence_paths.iter().enumerate() {
                    push(
                        &format!("{mbase}.evidence_paths[{k}]"),
                        &format!("{mprefix} evidence"),
                        path.clone(),
                    );
                }
            }
            for (j, c) in entry.constraints.iter().enumerate() {
                let cbase = format!("{base}.constraints[{j}]");
                let cprefix = format!("{prefix}constraint {}", j + 1);
                push(&format!("{cbase}.metric"), &format!("{cprefix} metric"), c.metric.clone());
                push(
                    &format!("{cbase}.operator"),
                    &format!("{cprefix} operator"),
                    c.operator.clone(),
                );
                push(
                    &format!("{cbase}.expected"),
                    &format!("{cprefix} expected"),
                    number_fact(c.expected),
                );
                push(
                    &format!("{cbase}.actual"),
                    &format!("{cprefix} actual"),
                    number_fact(c.actual),
                );
                push(&format!("{cbase}.unit"), &format!("{cprefix} unit"), c.unit.clone());
                push(&format!("{cbase}.outcome"), &format!("{cprefix} outcome"), c.outcome.clone());
                push(&format!("{cbase}.message"), &format!("{cprefix} message"), c.message.clone());
            }
        }

        if let Some(cov) = &self.api_coverage {
            push(
                "api_coverage.elements_total",
                "API coverage elements total",
                cov.elements_total.to_string(),
            );
            push("api_coverage.exercised", "API coverage exercised", cov.exercised.to_string());
            push(
                "api_coverage.not_exercised",
                "API coverage not exercised",
                cov.not_exercised.to_string(),
            );
            for (i, element) in cov.elements.iter().enumerate() {
                let base = format!("api_coverage.elements[{i}]");
                let prefix = format!("API coverage element {} ({})", i + 1, element.id);
                push(&format!("{base}.id"), &format!("{prefix} id"), element.id.clone());
                if let Some(description) = &element.description {
                    push(
                        &format!("{base}.description"),
                        &format!("{prefix} description"),
                        description.clone(),
                    );
                }
                push(
                    &format!("{base}.exercised"),
                    &format!("{prefix} exercised"),
                    element.exercised.to_string(),
                );
                if let Some(outcome) = &element.outcome {
                    push(
                        &format!("{base}.outcome"),
                        &format!("{prefix} outcome"),
                        outcome_name(outcome),
                    );
                }
                for (j, item) in element.exercised_by.iter().enumerate() {
                    let ibase = format!("{base}.exercised_by[{j}]");
                    let iprefix = format!("{prefix} exercised by {}", j + 1);
                    push(
                        &format!("{ibase}.kind"),
                        &format!("{iprefix} kind"),
                        item.kind.name().to_owned(),
                    );
                    push(&format!("{ibase}.id"), &format!("{iprefix} id"), item.id.clone());
                    push(
                        &format!("{ibase}.outcome"),
                        &format!("{iprefix} outcome"),
                        outcome_name(&item.outcome),
                    );
                }
                if let Some(reason) = element.not_exercised_reason {
                    push(
                        &format!("{base}.not_exercised_reason"),
                        &format!("{prefix} not exercised reason"),
                        reason.name().to_owned(),
                    );
                }
                for (j, item) in element.declared_by.iter().enumerate() {
                    let ibase = format!("{base}.declared_by[{j}]");
                    let iprefix = format!("{prefix} declared by {}", j + 1);
                    push(
                        &format!("{ibase}.kind"),
                        &format!("{iprefix} kind"),
                        item.kind.name().to_owned(),
                    );
                    push(&format!("{ibase}.id"), &format!("{iprefix} id"), item.id.clone());
                    push(
                        &format!("{ibase}.outcome"),
                        &format!("{iprefix} outcome"),
                        outcome_name(&item.outcome),
                    );
                }
            }
        }
        facts
    }
}

/// Write machine-readable traceability matrix as JSON.
///
/// # Errors
///
/// Returns an error if the parent directory cannot be created or the file
/// cannot be written.
pub fn write_json(matrix: &TraceabilityMatrix, path: &Path) -> Result<()> {
    use anyhow::Context as _;
    let json = serde_json::to_string_pretty(matrix)?;
    crate::atomic::write(path, json.as_bytes())
        .with_context(|| format!("cannot write traceability matrix {}", path.display()))?;
    Ok(())
}

/// Write human-readable traceability matrix as plain text from the same fact
/// set [`TraceabilityMatrix::facts`] the JSON carries (SRS-DATA-002).
///
/// # Errors
///
/// Returns an error if the parent directory cannot be created or the file
/// cannot be written.
pub fn write_text(matrix: &TraceabilityMatrix, path: &Path) -> Result<()> {
    use anyhow::Context as _;
    use std::fmt::Write as _;

    let mut out = String::new();
    out.push_str("TRACEABILITY MATRIX\n");
    for fact in matrix.facts() {
        writeln!(out, "{}: {}", fact.label, fact.value)?;
    }
    crate::atomic::write(path, out.as_bytes())
        .with_context(|| format!("cannot write traceability matrix {}", path.display()))?;
    Ok(())
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
#[expect(clippy::float_cmp, reason = "constraint thresholds and measured test values are exact")]
mod tests {
    use std::collections::HashMap;
    use std::path::PathBuf;
    use std::time::Duration;

    use crate::baseline::{Requirement, RequirementSet};
    use crate::constraint::{Constraint, ConstraintOutcome, Op};
    use crate::metrics::{Platform, Target};
    use crate::report::{ConfigSummary, RunProvenance};
    use crate::specs::{Measurement, RunResult, SpecResult, TestSpec};

    use super::*;

    fn empty_req_set() -> RequirementSet {
        RequirementSet {
            testable: vec![],
            compliant_by_declaration: vec![],
            unclassified: vec![],
            duplicate_uids: vec![],
        }
    }

    fn empty_run_result() -> RunResult {
        RunResult {
            results: vec![],
            timestamp: "2026-01-01T00:00:00Z".to_string(),
            config_version: "1.0.0".to_string(),
            interrupted: false,
            requirement_set: None,
            discovery: None,
            workloads: Vec::new(),
            api_profile: None,
        }
    }

    fn make_req(uid: &str, verification: &[&str]) -> Requirement {
        Requirement {
            uid: uid.to_string(),
            title: format!("Title for {uid}"),
            status: "Active".to_string(),
            verification_methods: verification
                .iter()
                .map(std::string::ToString::to_string)
                .collect(),
        }
    }

    fn make_target() -> Target {
        Target {
            input: None,
            platform: Platform::Local,
            working_dir: PathBuf::from("."),
            timeout: Duration::from_secs(30),
        }
    }

    fn make_spec(uid: &str) -> TestSpec {
        TestSpec {
            requirement_uid: uid.to_string(),
            target: make_target(),
            constraints: vec![Constraint::return_code(Op::Eq, 0)],
            ..Default::default()
        }
    }

    fn passing_outcome() -> ConstraintOutcome {
        ConstraintOutcome {
            passed: true,
            actual: 0.0,
            expected: 0.0,
            message: "0 == 0: PASS".to_string(),
            evidence: HashMap::new(),
        }
    }

    fn make_provenance() -> RunProvenance {
        RunProvenance {
            sqt_version: "0.1.0".to_string(),
            runner_version: "0.2.0".to_string(),
            runner_target_id: "gr740-leon4".to_string(),
            runner_os: "linux".to_string(),
            runner_toolchain_versions: HashMap::from([("gcc".to_string(), "12.3".to_string())]),
            config_summary: ConfigSummary {
                project_name: "SQT Test".to_string(),
                project_version: "1.2.0".to_string(),
                runner_url: "http://localhost:8080".to_string(),
                token_env: Some("SQT_TOKEN".to_string()),
                max_concurrent_jobs: 4,
                max_concurrent_jobs_configured: 8,
                runner_max_concurrent_jobs: Some(4),
            },
            api_profile: None,
        }
    }

    fn report_from(run_result: &RunResult) -> Report {
        Report::from_run_result(run_result, make_provenance())
    }

    fn with_result(uid: &str) -> RunResult {
        let mut result = empty_run_result();
        result.results.push(SpecResult::new(make_spec(uid), vec![passing_outcome()]));
        result
    }

    // -------------------------------------------------------------------------

    /// Verifies: SRS-FUNC-010
    #[test]
    fn build_empty_gives_empty_entries() {
        let req_set = empty_req_set();
        let report = report_from(&empty_run_result());
        let matrix = build(&report, &req_set);
        assert!(matrix.entries.is_empty());
        assert_eq!(matrix.summary.total, 0);
        assert_eq!(matrix.summary.tested, 0);
        assert_eq!(matrix.summary.compliant_by_declaration, 0);
        assert_eq!(matrix.summary.uncovered, 0);
    }

    /// Verifies: SRS-FUNC-010
    #[test]
    fn build_matched_spec_maps_to_tested_with_outcome() {
        let req_set = RequirementSet {
            testable: vec![make_req("REQ-001", &["Test"])],
            compliant_by_declaration: vec![],
            unclassified: vec![],
            duplicate_uids: vec![],
        };
        let report = report_from(&with_result("REQ-001"));
        let matrix = build(&report, &req_set);
        assert_eq!(matrix.entries.len(), 1);
        let entry = &matrix.entries[0];
        assert_eq!(entry.uid, "REQ-001");
        assert_eq!(entry.status, TraceStatus::Tested);
        assert_eq!(entry.outcome.as_deref(), Some("PASS"));
        assert_eq!(matrix.summary.tested, 1);
        assert_eq!(matrix.summary.pass, 1);
    }

    /// Verifies: SRS-FUNC-010
    #[test]
    fn build_unmatched_testable_maps_to_uncovered() {
        let req_set = RequirementSet {
            testable: vec![make_req("REQ-002", &["Test"])],
            compliant_by_declaration: vec![],
            unclassified: vec![],
            duplicate_uids: vec![],
        };
        let report = report_from(&empty_run_result());
        let matrix = build(&report, &req_set);
        assert_eq!(matrix.entries.len(), 1);
        let entry = &matrix.entries[0];
        assert_eq!(entry.uid, "REQ-002");
        assert_eq!(entry.status, TraceStatus::Uncovered);
        assert!(entry.outcome.is_none());
        assert_eq!(matrix.summary.uncovered, 1);
        assert_eq!(matrix.summary.tested, 0);
    }

    /// Verifies: SRS-FUNC-010
    #[test]
    fn build_compliant_by_declaration_entries() {
        let req_set = RequirementSet {
            testable: vec![],
            compliant_by_declaration: vec![make_req("REQ-003", &["Analysis"])],
            unclassified: vec![],
            duplicate_uids: vec![],
        };
        let report = report_from(&empty_run_result());
        let matrix = build(&report, &req_set);
        assert_eq!(matrix.entries.len(), 1);
        let entry = &matrix.entries[0];
        assert_eq!(entry.uid, "REQ-003");
        assert_eq!(entry.status, TraceStatus::CompliantByDeclaration);
        assert!(entry.outcome.is_none());
        assert_eq!(matrix.summary.compliant_by_declaration, 1);
    }

    /// Verifies: SRS-FUNC-010
    #[test]
    fn a_failing_spec_of_a_compliant_by_declaration_requirement_is_visible_and_counted() {
        let req_set = RequirementSet {
            testable: vec![],
            compliant_by_declaration: vec![make_req("REQ-NFR", &["Inspection"])],
            unclassified: vec![],
            duplicate_uids: vec![],
        };
        let mut run_result = empty_run_result();
        let spec = make_spec("REQ-NFR");
        let failing = ConstraintOutcome {
            passed: false,
            actual: 1.0,
            expected: 0.0,
            message: "1 == 0: FAIL".to_string(),
            evidence: HashMap::new(),
        };
        let mut result = SpecResult::new(spec, vec![failing]);
        result.evidence.push("evidence/outcomes/001-REQ-NFR.json".to_string());
        run_result.results.push(result);
        let report = report_from(&run_result);
        let matrix = build(&report, &req_set);
        let entry = &matrix.entries[0];
        assert_eq!(entry.status, TraceStatus::CompliantByDeclaration);
        assert_eq!(entry.outcome.as_deref(), Some("FAIL"));
        assert_eq!(entry.evidence_paths, ["evidence/outcomes/001-REQ-NFR.json"]);
        assert_eq!(entry.constraints.len(), 1);
        assert_eq!(entry.constraints[0].outcome, "FAIL");
        assert_eq!(matrix.summary.compliant_by_declaration, 1);
        assert_eq!(matrix.summary.fail, 1, "the FAIL is counted in the matrix summary");
    }

    /// Verifies: SRS-FUNC-010
    #[test]
    fn an_undeclared_result_uid_gets_a_project_declared_row() {
        let req_set = empty_req_set();
        let report = report_from(&with_result("REQ-PROJECT"));
        let matrix = build(&report, &req_set);
        assert_eq!(matrix.entries.len(), 1);
        let entry = &matrix.entries[0];
        assert_eq!(entry.uid, "REQ-PROJECT");
        assert_eq!(entry.status, TraceStatus::ProjectDeclared);
        assert_eq!(entry.outcome.as_deref(), Some("PASS"));
        assert_eq!(matrix.summary.project_declared, 1);
        assert_eq!(matrix.summary.pass, 1);
    }

    /// Verifies: SRS-FUNC-018
    #[test]
    fn an_unclassified_requirement_is_listed_not_dropped() {
        let req_set = RequirementSet {
            testable: vec![],
            compliant_by_declaration: vec![],
            unclassified: vec![make_req("REQ-UNCLASSIFIED", &[])],
            duplicate_uids: vec![],
        };
        let report = report_from(&empty_run_result());
        let matrix = build(&report, &req_set);
        assert_eq!(matrix.entries.len(), 1);
        assert_eq!(matrix.entries[0].status, TraceStatus::Unclassified);
        assert_eq!(matrix.summary.unclassified, 1);
    }

    /// Verifies: SRS-FUNC-010
    #[test]
    fn matrix_entries_carry_constraint_values() {
        let req_set = RequirementSet {
            testable: vec![make_req("REQ-CV", &["Test"])],
            compliant_by_declaration: vec![],
            unclassified: vec![],
            duplicate_uids: vec![],
        };
        let mut run_result = empty_run_result();
        let mut spec = make_spec("REQ-CV");
        spec.constraints = vec![Constraint::execution_time(Op::Lte, 100.0)];
        spec.measurement = Measurement {
            repetitions: 10,
            warmup_repetitions: 2,
            mode: sqt_types::MeasurementMode::Throughput,
        };
        let outcome = ConstraintOutcome {
            passed: true,
            actual: 87.3,
            expected: 100.0,
            message: "87.3 ms <= 100 ms: PASS".to_string(),
            evidence: HashMap::new(),
        };
        run_result.results.push(SpecResult::new(spec, vec![outcome]));
        let report = report_from(&run_result);
        let matrix = build(&report, &req_set);
        let entry = &matrix.entries[0];
        assert_eq!(entry.constraints.len(), 1);
        let c = &entry.constraints[0];
        assert_eq!(c.metric, "time.avg_ms");
        assert_eq!(c.operator, "<=");
        assert_eq!(c.expected, 100.0);
        assert_eq!(c.actual, 87.3);
        assert_eq!(c.unit, "ms");
        assert_eq!(c.outcome, "PASS");
        assert_eq!(entry.measurements.len(), 1);
        assert_eq!(entry.measurements[0].repetitions, 10);
        assert_eq!(entry.measurements[0].warmup_repetitions, 2);
        assert_eq!(entry.measurements[0].mode, "throughput");
    }

    /// Verifies: SRS-DATA-003
    #[test]
    fn matrix_carries_the_reports_provenance_and_config_summary() {
        let req_set = RequirementSet {
            testable: vec![make_req("REQ-PROV", &["Test"])],
            compliant_by_declaration: vec![],
            unclassified: vec![],
            duplicate_uids: vec![],
        };
        let report = report_from(&with_result("REQ-PROV"));
        let matrix = build(&report, &req_set);
        let json = serde_json::to_value(&matrix).unwrap();
        assert_eq!(json["schema_version"], SCHEMA_VERSION);
        assert_eq!(json["provenance"]["sqt_version"], "0.1.0");
        assert_eq!(json["provenance"]["runner_version"], "0.2.0");
        assert_eq!(json["provenance"]["runner_target_id"], "gr740-leon4");
        assert_eq!(json["provenance"]["runner_os"], "linux");
        assert_eq!(json["provenance"]["runner_toolchain_versions"]["gcc"], "12.3");
        let cfg = &json["provenance"]["config_summary"];
        assert_eq!(cfg["project_name"], "SQT Test");
        assert_eq!(cfg["project_version"], "1.2.0");
        assert_eq!(cfg["runner_url"], "http://localhost:8080");
        assert_eq!(cfg["max_concurrent_jobs"], 4);
        assert_eq!(cfg["runner_max_concurrent_jobs"], 4);
    }

    /// Verifies: SRS-DATA-002
    #[test]
    fn json_and_text_carry_the_same_facts() {
        let req_set = RequirementSet {
            testable: vec![make_req("REQ-1", &["Test"])],
            compliant_by_declaration: vec![make_req("REQ-NFR", &["Inspection"])],
            unclassified: vec![make_req("REQ-U", &[])],
            duplicate_uids: vec![],
        };
        let mut run_result = with_result("REQ-1");
        run_result.results[0].evidence.push("evidence/outcomes/001-REQ-1.json".into());
        run_result.results[0].spec.measurement = Measurement {
            repetitions: 3,
            warmup_repetitions: 1,
            mode: sqt_types::MeasurementMode::Latency,
        };
        run_result.results.push(SpecResult::new(make_spec("REQ-PROJECT"), vec![passing_outcome()]));
        let report = report_from(&run_result);
        let matrix = build(&report, &req_set);

        let dir = tempfile::tempdir().unwrap();
        let json_path = dir.path().join("traceability.json");
        let text_path = dir.path().join("traceability.txt");
        write_json(&matrix, &json_path).expect("write json");
        write_text(&matrix, &text_path).expect("write text");
        let json: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&json_path).unwrap()).unwrap();
        let text = std::fs::read_to_string(&text_path).unwrap();

        assert!(!matrix.facts().is_empty());
        for fact in matrix.facts() {
            let json_value = value_at(&json, &fact.path)
                .unwrap_or_else(|| panic!("JSON has no field {} (fact {})", fact.path, fact.label));
            let rendered = match json_value {
                serde_json::Value::String(s) => s.clone(),
                other => other.to_string(),
            };
            assert_eq!(
                rendered, fact.value,
                "JSON field {} differs from the shared fact",
                fact.path
            );
            assert!(
                text.contains(&format!("{}: {}", fact.label, fact.value)),
                "text lacks fact {} = {}:\n{text}",
                fact.label,
                fact.value
            );
        }
    }

    /// Resolve a dotted path with `[n]` array indices, e.g.
    /// `entries[0].constraints[1].metric`.
    fn value_at<'a>(value: &'a serde_json::Value, path: &str) -> Option<&'a serde_json::Value> {
        let mut current = value;
        for segment in path.split('.') {
            let (name, rest) = segment.split_once('[').unwrap_or((segment, ""));
            if !name.is_empty() {
                current = current.get(name)?;
            }
            if !rest.is_empty() {
                let index: usize = rest.strip_suffix(']')?.parse().ok()?;
                current = current.get(index)?;
            }
        }
        Some(current)
    }

    /// Verifies: SRS-FUNC-018, SRS-FUNC-010, SRS-DATA-002
    #[test]
    fn a_matrix_without_a_runner_baseline_carries_the_project_declared_rows_and_note() {
        let req_set = empty_req_set();
        let report = report_from(&with_result("REQ-PROJECT"));
        let matrix = build(&report, &req_set);
        assert_eq!(matrix.entries.len(), 1);
        assert_eq!(matrix.entries[0].status, TraceStatus::ProjectDeclared);
        assert_eq!(matrix.entries[0].outcome.as_deref(), Some("PASS"));
        assert_eq!(matrix.summary.project_declared, 1);
        assert_eq!(matrix.note.as_deref(), Some(NO_BASELINE_NOTE));
        let facts = matrix.facts();
        assert!(
            facts.iter().any(|f| f.path == "note" && f.value == NO_BASELINE_NOTE),
            "the note is a shared JSON/text fact: {facts:?}"
        );
    }

    /// Verifies: SRS-FUNC-010, SRS-DATA-002
    #[test]
    fn write_json_creates_valid_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("traceability.json");
        let matrix = build(&report_from(&empty_run_result()), &empty_req_set());
        write_json(&matrix, &path).expect("write_json must succeed");
        assert!(path.exists(), "traceability.json must be created");
        let content = std::fs::read_to_string(&path).unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&content).expect("must be valid JSON");
        assert_eq!(parsed["schema_version"], SCHEMA_VERSION);
        assert!(parsed["entries"].is_array());
    }

    /// Verifies: SRS-FUNC-010, SRS-DATA-002
    #[test]
    fn write_text_creates_file_with_expected_header() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("traceability.txt");
        let mut run_result = empty_run_result();
        run_result.timestamp = "2026-06-05T12:00:00Z".to_string();
        let matrix = build(&report_from(&run_result), &empty_req_set());
        write_text(&matrix, &path).expect("write_text must succeed");
        assert!(path.exists(), "traceability.txt must be created");
        let content = std::fs::read_to_string(&path).unwrap();
        assert!(content.starts_with("TRACEABILITY MATRIX\n"), "must start with header");
        assert!(content.contains("Generated: 2026-06-05T12:00:00Z"), "must contain timestamp");
        assert!(content.contains("Total:"), "must contain summary line");
    }

    /// Verifies: SRS-FUNC-023, SRS-DATA-002
    #[test]
    fn api_coverage_facts_are_carried_by_json_and_text() {
        let profile = crate::api_profile::parse_api_profile(
            "name: P\nversion: '1'\nelements:\n  - id: a\n    description: A\n  - id: b\n  - id: c\n",
        )
        .unwrap();
        let req_set = empty_req_set();
        let mut run_result = empty_run_result();
        let mut passing = make_spec("REQ-COV");
        passing.exercises = vec!["a".to_string()];
        run_result.results.push(SpecResult::new(passing, vec![passing_outcome()]));
        let mut cancelled = make_spec("REQ-CANCEL");
        cancelled.exercises = vec!["b".to_string()];
        run_result.results.push(SpecResult::cancelled(cancelled, "stopped".into(), HashMap::new()));
        run_result.api_profile = Some(profile);
        let report = report_from(&run_result);
        let matrix = build(&report, &req_set);
        assert_eq!(matrix.api_coverage.as_ref().unwrap().elements.len(), 3);

        let dir = tempfile::tempdir().unwrap();
        let json_path = dir.path().join("traceability.json");
        let text_path = dir.path().join("traceability.txt");
        write_json(&matrix, &json_path).unwrap();
        write_text(&matrix, &text_path).unwrap();
        let json: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&json_path).unwrap()).unwrap();
        let text = std::fs::read_to_string(&text_path).unwrap();
        let facts: Vec<TraceFact> =
            matrix.facts().into_iter().filter(|f| f.path.starts_with("api_coverage.")).collect();
        assert!(facts.len() >= 10, "coverage facts are present: {facts:?}");
        for fact in facts {
            let json_value = value_at(&json, &fact.path)
                .unwrap_or_else(|| panic!("JSON has no field {} (fact {})", fact.path, fact.label));
            let rendered = match json_value {
                serde_json::Value::String(s) => s.clone(),
                other => other.to_string(),
            };
            assert_eq!(rendered, fact.value, "JSON field {} differs from the fact", fact.path);
            assert!(
                text.contains(&format!("{}: {}", fact.label, fact.value)),
                "text lacks fact {} = {}:\n{text}",
                fact.label,
                fact.value
            );
        }
        assert_eq!(json["api_coverage"]["exercised"], 1);
        assert_eq!(json["api_coverage"]["not_exercised"], 2);
        assert_eq!(
            json["api_coverage"]["elements"][1]["not_exercised_reason"],
            "declared_not_executed"
        );
        assert_eq!(json["api_coverage"]["elements"][2]["not_exercised_reason"], "not_declared");
    }

    /// Verifies: SRS-FUNC-019
    #[test]
    fn combined_outcome_passes_only_when_every_result_passed() {
        let pass = SpecResult::new(make_spec("REQ-W"), vec![passing_outcome()]);
        let mut failing = passing_outcome();
        failing.passed = false;
        let fail = SpecResult::new(make_spec("REQ-W"), vec![failing]);
        let infra = SpecResult::infra_error(make_spec("REQ-W"), "down".into(), HashMap::new());

        assert_eq!(combined_outcome(&[]), None);
        assert_eq!(combined_outcome(&[&pass, &pass]), Some("PASS"));
        assert_eq!(combined_outcome(&[&pass, &infra]), Some("INFRA_ERROR"));
        let unsupported = SpecResult::new(
            make_spec("REQ-W"),
            vec![crate::constraint::ConstraintOutcome::not_supported("x", "no tool")],
        );
        assert_eq!(combined_outcome(&[&pass, &unsupported]), Some("NOT_SUPPORTED"));
        assert_eq!(combined_outcome(&[&infra, &unsupported]), Some("INFRA_ERROR"));
        assert_eq!(combined_outcome(&[&infra, &fail, &pass]), Some("FAIL"));

        // #119: a cancelled spec ranks below every gate failure (FAIL,
        // INFRA_ERROR, NOT_SUPPORTED): a problem found before the run was
        // stopped stays visible. It still outranks a pass.
        let cancelled = SpecResult::cancelled(make_spec("REQ-W"), "stopped".into(), HashMap::new());
        assert_eq!(combined_outcome(&[&pass, &cancelled]), Some("CANCELLED"));
        assert_eq!(combined_outcome(&[&infra, &cancelled]), Some("INFRA_ERROR"));
        assert_eq!(combined_outcome(&[&unsupported, &cancelled]), Some("NOT_SUPPORTED"));
        assert_eq!(combined_outcome(&[&fail, &cancelled]), Some("FAIL"));
    }
}
