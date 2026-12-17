// SPDX-FileCopyrightText: 2026 Ateleris GmbH
// SPDX-License-Identifier: ESA-PL-permissive-2.4

//! Pre-flight check for `sqt run --preflight` (SRS-OPS-007).
//!
//! Validates config, checks Runner connectivity, and verifies spec files
//! without submitting any jobs.

use anyhow::anyhow;

use crate::config::SqtConfig;
use crate::specs::TestSpec;
use crate::specs::loader::load_specs;
use crate::{api::ApiClient, console};

/// Run all pre-flight checks.
///
/// Checks performed (in order):
/// 1. `GET /api/v1/version` — Runner connectivity and auth, and the contract
///    version (SRS-IF-008, ADD LLR-017)
/// 2. `GET /api/v1/docs`   — Document discovery (warns if empty)
/// 3. Load and validate spec files from `config.test_specs.files`
///    (SRS-FUNC-002, SRS-FUNC-003)
/// 4. Requirement coverage against the discovered requirement set
///    (SRS-FUNC-018, SRS-OPS-007), and warnings for constraints whose unit
///    does not reduce to the metric's unit (SRS-FUNC-004)
///
/// Step 4 makes pre-flight fail exactly when a `run` would be blocked before
/// any job is submitted (an uncovered testable requirement or invalid
/// specification); an unreconcilable unit is a warning, as in a run, which
/// still submits and reports that constraint as failed.
///
/// Each step is attempted independently; failures are reported inline.
/// Returns `Ok(())` only when every step passes, `Err(...)` if any step failed.
///
/// # Errors
///
/// Returns an error summarising which steps failed.
pub async fn preflight(config: &SqtConfig, client: &ApiClient) -> anyhow::Result<()> {
    console::line(format_args!("Pre-flight check starting..."));

    let mut failed = false;

    // ------------------------------------------------------------------
    // Step 1: GET /api/v1/version
    // ------------------------------------------------------------------
    match client.get_version().await {
        Ok(v) => match crate::orchestrator::check_api_version(&v) {
            Ok(()) => console::line(format_args!(
                "  [OK]   Runner version: {} (api_version: {}, target_id: {})",
                v.runner_version, v.api_version, v.target_id
            )),
            Err(e) => {
                console::line(format_args!("  [FAIL] incompatible contract version: {e:#}"));
                failed = true;
            }
        },
        Err(e) => {
            console::line(format_args!("  [FAIL] Runner version check failed: {e:#}"));
            failed = true;
        }
    }

    // ------------------------------------------------------------------
    // Step 2: GET /api/v1/docs
    // ------------------------------------------------------------------
    let docs = match client.get_docs().await {
        Ok(docs) => {
            let count = docs.documents.len();
            if count == 0 {
                console::line(format_args!(
                    "  [WARN] Docs endpoint returned 0 documents — no StrictDoc sources found"
                ));
            } else {
                console::line(format_args!("  [OK]   Docs endpoint returned {count} document(s)"));
            }
            Some(docs)
        }
        Err(e) => {
            console::line(format_args!("  [FAIL] Docs endpoint check failed: {e:#}"));
            failed = true;
            None
        }
    };

    // ------------------------------------------------------------------
    // Step 3: Load spec files
    // ------------------------------------------------------------------
    let default_timeout = config.runner.job_timeout_secs;
    let specs = match load_specs(
        &config.test_specs.files,
        default_timeout,
        config.runner.job_safety_timeout_secs,
    ) {
        Ok(specs) => {
            console::line(format_args!(
                "  [OK]   Loaded {} spec(s) from test_specs.files",
                specs.len()
            ));
            Some(specs)
        }
        Err(e) => {
            console::line(format_args!("  [FAIL] Spec loading failed: {e:#}"));
            failed = true;
            None
        }
    };

    // ------------------------------------------------------------------
    // Step 4: Requirement coverage and unit-reconciliation warnings
    // ------------------------------------------------------------------
    if let Some(specs) = &specs {
        for warning in unit_reconciliation_warnings(specs) {
            console::line(format_args!("  [WARN] {warning}"));
        }
    }
    if let (Some(docs), Some(specs)) = (&docs, &specs)
        && !docs.documents.is_empty()
    {
        let req_set = crate::baseline::parse_requirements(docs);
        let spec_uids: Vec<String> =
            specs.iter().map(|spec| spec.requirement_uid.clone()).collect();
        match crate::baseline::check_coverage(&req_set, &spec_uids) {
            Ok(()) => {
                console::line(format_args!(
                    "  [OK]   Requirements coverage: every testable requirement has a spec"
                ));
            }
            Err(e) => {
                console::line(format_args!("  [FAIL] Requirements coverage: {e:#}"));
                failed = true;
            }
        }
    }

    // ------------------------------------------------------------------
    // Summary
    // ------------------------------------------------------------------
    if failed {
        console::line(format_args!("Pre-flight FAILED — see above"));
        Err(anyhow!("one or more pre-flight checks failed"))
    } else {
        console::line(format_args!("Pre-flight OK"));
        Ok(())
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
