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
use crate::specs::loader::load_specs_with_profile;
use crate::{api::ApiClient, console};
use sqt_types::DocsResponse;

/// Run all pre-flight checks.
///
/// Checks performed (in order, matching the first steps of a run's process):
/// 1. Load the declared API profile (when configured, SRS-FUNC-021) and the
///    spec files from `config.test_specs.files`
/// 2. `GET /api/v1/version` — Runner connectivity and auth, the contract
///    version (SRS-IF-008, ADD LLR-017), and the Runner's `max_input_bytes`:
///    a specification whose inline input exceeds it is refused here, as a run
///    refuses it before submitting any job (#58)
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
    let version = check_version(client).await;
    let inputs_ok = match (&specs, &version) {
        (Some(specs), Some(version)) => check_input_sizes(specs, version),
        _ => false,
    };
    let docs = check_docs(client).await;
    let coverage_ok = match (&specs, &docs) {
        (Some(specs), Some(docs)) => check_coverage(specs, docs),
        _ => false,
    };

    if specs.is_some() && version.is_some() && inputs_ok && docs.is_some() && coverage_ok {
        console::line(format_args!("Pre-flight OK"));
        Ok(())
    } else {
        console::line(format_args!("Pre-flight FAILED — see above"));
        Err(anyhow!("one or more pre-flight checks failed"))
    }
}

/// Step 1: load the spec files (SRS-FUNC-002, SRS-FUNC-013).
fn check_specs(config: &SqtConfig) -> Option<Vec<TestSpec>> {
    if let Some(profile) = &config.api_profile_loaded {
        console::line(format_args!(
            "  [OK]   API profile: {} {} ({}, {} element(s))",
            profile.profile.name,
            profile.profile.version,
            profile.id,
            profile.profile.elements.len()
        ));
    }
    match load_specs_with_profile(
        &config.test_specs.files,
        config.runner.job_timeout_secs,
        config.runner.job_safety_timeout_secs,
        config.api_profile_loaded.as_ref().map(|loaded| &loaded.profile),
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
/// version (SRS-IF-008). Returns the reply when it is usable, so the input
/// size check can compare against the Runner's `max_input_bytes`.
async fn check_version(client: &ApiClient) -> Option<sqt_types::VersionResponse> {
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
            return None;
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
        return None;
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
    Some(version)
}

/// Every specification's inline input must fit the Runner's declared
/// `max_input_bytes`; a run refuses an oversized input before submitting any
/// job (#58), and pre-flight reports the same error here.
fn check_input_sizes(specs: &[TestSpec], version: &sqt_types::VersionResponse) -> bool {
    match crate::orchestrator::check_input_sizes(specs, version.max_input_bytes) {
        Ok(()) => {
            console::line(format_args!(
                "  [OK]   Input sizes: every specification's input fits the Runner's {} byte limit",
                version.max_input_bytes
            ));
            true
        }
        Err(e) => {
            let message = format!("{e:#}");
            console::line(format_args!("  [FAIL] Input sizes: {message}"));
            progress::failed(
                Step::ConfigAndSpecs,
                format!("pre-flight: {message}"),
                format!(
                    "shrink the input of each specification named above to at most {} bytes \
                     (decoded), or raise job_input.max_bytes on the Runner",
                    version.max_input_bytes
                ),
            );
            false
        }
    }
}

/// Step 3: `GET /api/v1/docs` — the requirement baseline (SRS-FUNC-018).
async fn check_docs(client: &ApiClient) -> Option<DocsResponse> {
    match client.get_docs().await {
        Ok(docs) => {
            let count = docs.documents.len();
            if count == 0 {
                console::line(format_args!(
                    "  [WARN] Docs endpoint returned 0 documents — no StrictDoc sources found; \
                     the traceability matrix will be built from the project's specifications only"
                ));
                progress::ok(
                    Step::RequirementsDiscovery,
                    "pre-flight: the Runner declared no requirement documents; a run would use the \
                     project's qualification specifications only and build the traceability matrix \
                     from them",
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
            console::line(format_args!(
                "  [FAIL] the Runner's requirement documents are unavailable: {e:#}"
            ));
            progress::failed(
                Step::RequirementsDiscovery,
                format!("pre-flight: the Runner's requirement documents are unavailable: {e:#}"),
                "check that the Runner's docs directory exists and is readable (its docs endpoint \
                 answers 200 with its documents, or 503 DOCS_UNAVAILABLE when the directory is \
                 missing or unreadable); no job was submitted",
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
            "pre-flight: the Runner declared no requirements, so there is nothing to cover; the \
             traceability matrix will be built from the project's specifications only",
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
