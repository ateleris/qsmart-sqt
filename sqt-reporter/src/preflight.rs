// SPDX-FileCopyrightText: 2026 Ateleris GmbH
// SPDX-License-Identifier: ESA-PL-permissive-2.4

//! Pre-flight check for `sqt run --preflight` (SRS-OPS-007).
//!
//! Validates config, checks Runner connectivity, and verifies spec files
//! without submitting any jobs. The steps it performs are the first four
//! steps of the qualification process, so it emits the same operator progress
//! lines as a run does (SRS-FUNC-012).

use anyhow::anyhow;

use crate::config::SqtConfig;
use crate::progress::{self, Step};
use crate::specs::TestSpec;
use crate::specs::loader::load_specs;
use crate::{api::ApiClient, console};
use sqt_types::DocsResponse;

/// Run all pre-flight checks.
///
/// Checks performed (in order, matching the first steps of a run's process):
/// 1. Load spec files from `config.test_specs.files`
/// 2. `GET /api/v1/version` — Runner connectivity and auth, and the contract
///    version (SRS-IF-008, ADD LLR-017)
/// 3. `GET /api/v1/docs`   — Document discovery (warns if empty)
/// 4. Requirement coverage against the discovered requirement set
///    (SRS-FUNC-018, SRS-OPS-007), and warnings for constraints whose unit
///    does not reduce to the metric's unit (SRS-FUNC-004)
///
/// Step 4 makes pre-flight fail exactly when a `run` would be blocked before
/// any job is submitted (an uncovered testable requirement or invalid
/// specification); an unreconcilable unit is a warning, as in a run, which
/// still submits and reports that constraint as failed.
///
/// Each check is attempted independently; failures are reported inline, and
/// each one emits the operator progress line of its process step so the
/// operator is told what to do about it (SRS-FUNC-012).
/// Returns `Ok(())` only when every check passes, `Err(...)` if any check
/// failed.
///
/// # Errors
///
/// Returns an error summarising which checks failed.
pub async fn preflight(config: &SqtConfig, client: &ApiClient) -> anyhow::Result<()> {
    console::line(format_args!("Pre-flight check starting..."));

    let specs = check_specs(config);
    let version_ok = check_version(client).await;
    let docs = check_docs(client).await;
    let coverage_ok = match (&specs, &docs) {
        (Some(specs), Some(docs)) => check_coverage(specs, docs),
        _ => false,
    };

    if specs.is_some() && version_ok && docs.is_some() && coverage_ok {
        console::line(format_args!("Pre-flight OK"));
        Ok(())
    } else {
        console::line(format_args!("Pre-flight FAILED — see above"));
        Err(anyhow!("one or more pre-flight checks failed"))
    }
}

/// Step 1: load the spec files (SRS-FUNC-002, SRS-FUNC-013).
fn check_specs(config: &SqtConfig) -> Option<Vec<TestSpec>> {
    match load_specs(
        &config.test_specs.files,
        config.runner.job_timeout_secs,
        config.runner.job_safety_timeout_secs,
    ) {
        Ok(specs) => {
            console::line(format_args!(
                "  [OK]   Loaded {} spec(s) from test_specs.files",
                specs.len()
            ));
            progress::ok(
                Step::ConfigAndSpecs,
                format!(
                    "pre-flight: project {} {} is valid and {} specification(s) were loaded \
                     from test_specs.files",
                    config.project.name,
                    config.project.version,
                    specs.len()
                ),
            );
            for warning in unit_reconciliation_warnings(&specs) {
                console::line(format_args!("  [WARN] {warning}"));
            }
            Some(specs)
        }
        Err(e) => {
            console::line(format_args!("  [FAIL] Spec loading failed: {e:#}"));
            progress::failed(
                Step::ConfigAndSpecs,
                format!("pre-flight: the specification files could not be loaded: {e:#}"),
                "fix the specification files named above, then re-run the pre-flight check",
            );
            None
        }
    }
}

/// Step 2: `GET /api/v1/version` — connectivity, auth and the contract
/// version (SRS-IF-008).
async fn check_version(client: &ApiClient) -> bool {
    let version = match client.get_version().await {
        Ok(version) => version,
        Err(e) => {
            console::line(format_args!("  [FAIL] Runner version check failed: {e:#}"));
            progress::failed(
                Step::RunnerVersionCheck,
                format!("pre-flight: the Runner's contract version could not be read: {e:#}"),
                "check runner.url, the network path to the Runner, the token in runner.token_env \
                 and the Runner's own logs",
            );
            return false;
        }
    };
    if let Err(e) = crate::orchestrator::check_api_version(&version) {
        console::line(format_args!("  [FAIL] incompatible contract version: {e:#}"));
        progress::failed(
            Step::RunnerVersionCheck,
            format!(
                "pre-flight: Runner {} reports API contract {}",
                version.runner_version, version.api_version
            ),
            "use a Runner whose API contract version the SQT supports, or a matching SQT release",
        );
        return false;
    }
    console::line(format_args!(
        "  [OK]   Runner version: {} (api_version: {}, target_id: {})",
        version.runner_version, version.api_version, version.target_id
    ));
    progress::ok(
        Step::RunnerVersionCheck,
        format!(
            "pre-flight: Runner {} reports API contract {}",
            version.runner_version, version.api_version
        ),
    );
    true
}

/// Step 3: `GET /api/v1/docs` — the requirement baseline (SRS-FUNC-018).
async fn check_docs(client: &ApiClient) -> Option<DocsResponse> {
    match client.get_docs().await {
        Ok(docs) => {
            let count = docs.documents.len();
            if count == 0 {
                console::line(format_args!(
                    "  [WARN] Docs endpoint returned 0 documents — no StrictDoc sources found"
                ));
                progress::ok(
                    Step::RequirementsDiscovery,
                    "pre-flight: the Runner declared no requirement documents; a run would use the \
                     project's qualification specifications only",
                );
            } else {
                console::line(format_args!("  [OK]   Docs endpoint returned {count} document(s)"));
                progress::ok(
                    Step::RequirementsDiscovery,
                    format!("pre-flight: the Runner declared {count} requirement document(s)"),
                );
            }
            Some(docs)
        }
        Err(e) => {
            console::line(format_args!("  [FAIL] Docs endpoint check failed: {e:#}"));
            progress::failed(
                Step::RequirementsDiscovery,
                format!("pre-flight: the Runner's declared requirements could not be read: {e:#}"),
                "check that the Runner's docs endpoint answers and serves the requirement baseline",
            );
            None
        }
    }
}

/// Step 4: requirement coverage against the discovered requirement set
/// (SRS-FUNC-018, SRS-OPS-007), the same gate a run applies before it submits
/// any job. Pre-flight ends here: it submits no job.
fn check_coverage(specs: &[TestSpec], docs: &DocsResponse) -> bool {
    const END: &str = "end of pre-flight — no job was submitted";
    let req_set = crate::baseline::parse_requirements(docs);
    if req_set.is_empty() {
        progress::ok_end(
            Step::CoverageCheck,
            "pre-flight: the Runner declared no requirements, so there is nothing to cover",
            END,
        );
        return true;
    }
    let spec_uids: Vec<String> = specs.iter().map(|spec| spec.requirement_uid.clone()).collect();
    match crate::baseline::check_coverage(&req_set, &spec_uids) {
        Ok(()) => {
            console::line(format_args!(
                "  [OK]   Requirements coverage: every testable requirement has a spec"
            ));
            progress::ok_end(
                Step::CoverageCheck,
                "pre-flight: every testable requirement has a specification",
                END,
            );
            true
        }
        Err(e) => {
            console::line(format_args!("  [FAIL] Requirements coverage: {e:#}"));
            progress::halted(
                Step::CoverageCheck,
                format!("pre-flight: a run would be blocked: {e:#}"),
                "add a specification for each uncovered requirement named above to \
                 test_specs.files, then re-run the pre-flight check",
            );
            false
        }
    }
}

/// One warning per distinct constraint whose unit does not reduce to its
/// metric's unit (SRS-FUNC-004). A run reports each as a failing outcome; the
/// same warning is shown in pre-flight without failing it, since the run
/// itself is not blocked.
fn unit_reconciliation_warnings(specs: &[TestSpec]) -> Vec<String> {
    let mut warnings = Vec::new();
    for spec in specs {
        for constraint in &spec.unreconcilable {
            let message = format!(
                "spec '{}' constraint {} {} cannot be evaluated: {}",
                spec.requirement_uid, constraint.metric, constraint.operator, constraint.reason
            );
            if !warnings.contains(&message) {
                warnings.push(message);
            }
        }
    }
    warnings
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::specs::UnreconcilableConstraint;

    /// Verifies: SRS-OPS-007, SRS-FUNC-004
    #[test]
    fn preflight_reports_unreconcilable_constraints_as_warnings() {
        let spec = TestSpec {
            requirement_uid: "REQ-UNRECONCILED".to_string(),
            unreconcilable: vec![UnreconcilableConstraint {
                metric: "memory.peak_rss_kb".to_string(),
                operator: "<=".to_string(),
                reason: "unit 'ms' does not reduce to KB".to_string(),
            }],
            ..TestSpec::default()
        };
        let warnings = unit_reconciliation_warnings(std::slice::from_ref(&spec));
        assert_eq!(warnings.len(), 1);
        assert!(warnings[0].contains("REQ-UNRECONCILED"), "{}", warnings[0]);
        assert!(warnings[0].contains("memory.peak_rss_kb"), "{}", warnings[0]);
        assert!(warnings[0].contains("does not reduce"), "{}", warnings[0]);
    }
}
