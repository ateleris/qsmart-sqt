// SPDX-FileCopyrightText: 2026 Ateleris GmbH
// SPDX-License-Identifier: ESA-PL-permissive-2.4

//! API-profile coverage reporting (SRS-FUNC-023): for every element of the
//! declared API profile, which executed specifications and workloads exercised
//! it and with which outcome, and which elements were not exercised.
//!
//! The section is built from the run's results and the declared profile. An
//! item (a specification identified by its requirement UID, or a workload by
//! its `workload_id`) exercises an element when it declares the element in
//! `exercises` and the run executed it. An item that declares the element but
//! was blocked, cancelled or skipped declares it without exercising it.
//!
//! Coverage is reported, never gated: it does not contribute to the run's
//! exit code (AD-028).

use std::collections::BTreeMap;

use serde::Serialize;

use crate::api_profile::ApiProfile;
use crate::report::OutcomeKind;
use crate::specs::{OutcomeKind as SpecOutcomeKind, SpecResult};
use crate::workloads::WorkloadResult;

/// What kind of item exercised or declared an API-profile element.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum CoverageItemKind {
    /// A specification, identified by its requirement UID.
    Spec,
    /// A workload, identified by its `workload_id`.
    Workload,
}

impl CoverageItemKind {
    /// Wire name of the kind, as the JSON carries it.
    #[must_use]
    pub fn name(self) -> &'static str {
        match self {
            Self::Spec => "spec",
            Self::Workload => "workload",
        }
    }
}

/// One specification or workload that declares a profile element.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct CoverageItem {
    /// Whether the item is a specification or a workload.
    pub kind: CoverageItemKind,
    /// Requirement UID of the specification, or the workload's `workload_id`.
    pub id: String,
    /// The item's outcome: `PASS`, `FAIL`, `INFRA_ERROR`, `NOT_SUPPORTED` or
    /// `CANCELLED`.
    pub outcome: OutcomeKind,
}

/// Why a profile element was not exercised.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum NotExercisedReason {
    /// No specification or workload declares the element in `exercises`.
    NotDeclared,
    /// One or more specifications or workloads declare the element, but none
    /// of them was executed: all were blocked, cancelled or skipped.
    DeclaredNotExecuted,
}

impl NotExercisedReason {
    /// Wire name of the reason, as the JSON carries it.
    #[must_use]
    pub fn name(self) -> &'static str {
        match self {
            Self::NotDeclared => "not_declared",
            Self::DeclaredNotExecuted => "declared_not_executed",
        }
    }

    /// Human-readable phrase of the reason, used in the terminal summary and
    /// the PDF.
    #[must_use]
    pub fn phrase(self) -> &'static str {
        match self {
            Self::NotDeclared => "not declared by any specification or workload",
            Self::DeclaredNotExecuted => "declared but not executed (blocked/cancelled/skipped)",
        }
    }
}

/// Coverage of one API-profile element.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct ApiElementCoverage {
    /// Element id, as the profile declares it.
    pub id: String,
    /// Description of the element from the profile, when it carries one.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// `true` when at least one executed item declares the element.
    pub exercised: bool,
    /// Aggregate outcome of the exercising items, when the element is
    /// exercised; absent otherwise. The ranking is the traceability
    /// matrix's: `FAIL` > `INFRA_ERROR` > `NOT_SUPPORTED` > `CANCELLED` >
    /// `PASS`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub outcome: Option<OutcomeKind>,
    /// The specifications and workloads that declare the element and were
    /// executed, each with its outcome.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub exercised_by: Vec<CoverageItem>,
    /// Why the element was not exercised; absent when it is exercised.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub not_exercised_reason: Option<NotExercisedReason>,
    /// The specifications and workloads that declare the element but were
    /// not executed (blocked, cancelled or skipped), each with its outcome.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub declared_by: Vec<CoverageItem>,
}

/// The API-coverage section of the report and the traceability matrix:
/// every element of the declared profile, in profile order, with how many
/// were exercised and how many were not (SRS-FUNC-023).
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct ApiCoverage {
    /// Number of elements the declared profile enumerates.
    pub elements_total: usize,
    /// Elements exercised by at least one executed specification or workload.
    pub exercised: usize,
    /// Elements not exercised by any executed specification or workload.
    pub not_exercised: usize,
    /// Coverage of each element, in profile order.
    pub elements: Vec<ApiElementCoverage>,
}

/// Wire name of an outcome kind, as the report and traceability JSON carry it.
#[must_use]
pub fn outcome_name(kind: &OutcomeKind) -> &'static str {
    match kind {
        OutcomeKind::Pass => "PASS",
        OutcomeKind::Fail => "FAIL",
        OutcomeKind::NotSupported => "NOT_SUPPORTED",
        OutcomeKind::InfraError => "INFRA_ERROR",
        OutcomeKind::Cancelled => "CANCELLED",
    }
}

/// Aggregate outcome of the given outcomes, in the ranking the traceability
/// matrix uses (`FAIL` > `INFRA_ERROR` > `NOT_SUPPORTED` > `CANCELLED` >
/// `PASS`): a failure outranks everything, an infrastructure error outranks a
/// metering limitation, which outranks a cancellation, which outranks a pass.
/// `None` for an empty list.
#[must_use]
pub fn aggregate_outcome(outcomes: &[OutcomeKind]) -> Option<OutcomeKind> {
    let rank = |kind: &OutcomeKind| -> Option<usize> {
        match kind {
            OutcomeKind::Fail => Some(0),
            OutcomeKind::InfraError => Some(1),
            OutcomeKind::NotSupported => Some(2),
            OutcomeKind::Cancelled => Some(3),
            OutcomeKind::Pass => Some(4),
        }
    };
    outcomes.iter().min_by_key(|kind| rank(kind)).cloned()
}

/// The report outcome of a specification result.
#[must_use]
pub(crate) fn spec_outcome(sr: &SpecResult) -> OutcomeKind {
    match sr.outcome {
        SpecOutcomeKind::Pass => OutcomeKind::Pass,
        SpecOutcomeKind::Fail => OutcomeKind::Fail,
        SpecOutcomeKind::NotSupported => OutcomeKind::NotSupported,
        SpecOutcomeKind::InfraError => OutcomeKind::InfraError,
        SpecOutcomeKind::Cancelled => OutcomeKind::Cancelled,
    }
}

/// Whether a specification was blocked before evaluation: an infrastructure
/// error whose every outcome carries the orchestrator's `RUN_ABORTED` code
/// (the same rule the terminal summary uses for `BLOCKED`).
fn is_blocked(sr: &SpecResult) -> bool {
    sr.outcome == SpecOutcomeKind::InfraError
        && !sr.outcomes.is_empty()
        && sr.outcomes.iter().all(|o| {
            o.evidence
                .get("error_code")
                .is_some_and(|code| code == crate::orchestrator::RUN_ABORTED)
        })
}

/// Whether a specification result was executed: not blocked before
/// evaluation and not cancelled on the Runner.
fn spec_executed(sr: &SpecResult) -> bool {
    !matches!(sr.outcome, SpecOutcomeKind::Cancelled) && !is_blocked(sr)
}

/// Build the API-coverage section for `profile` from the run's specification
/// results and workloads (SRS-FUNC-023).
///
/// Elements are listed in profile order. Within an element, specifications
/// come first in report order, one item per requirement UID (combined over
/// the results of that UID that declare the element, in the ranking of
/// [`aggregate_outcome`]), then workloads in report order.
#[must_use]
pub fn build(
    profile: &ApiProfile,
    specs: &[SpecResult],
    workloads: &[WorkloadResult],
) -> ApiCoverage {
    let mut elements = Vec::with_capacity(profile.elements.len());
    for element in &profile.elements {
        let mut exercised_by: Vec<CoverageItem> = Vec::new();
        let mut declared_by: Vec<CoverageItem> = Vec::new();

        // Specifications that declare this element, grouped by requirement
        // UID in first-seen order so a fan-out specification is one item.
        let mut per_uid: BTreeMap<&str, Vec<&SpecResult>> = BTreeMap::new();
        let mut uid_order: Vec<&str> = Vec::new();
        for sr in specs {
            if !sr.spec.exercises.iter().any(|id| id == &element.id) {
                continue;
            }
            let uid = sr.spec.requirement_uid.as_str();
            if !per_uid.contains_key(uid) {
                uid_order.push(uid);
            }
            per_uid.entry(uid).or_default().push(sr);
        }
        for uid in uid_order {
            let results = per_uid.remove(uid).unwrap_or_default();
            let executed: Vec<&SpecResult> =
                results.iter().copied().filter(|sr| spec_executed(sr)).collect();
            if executed.is_empty() {
                let outcome = aggregate_outcome(
                    &results.iter().map(|sr| spec_outcome(sr)).collect::<Vec<_>>(),
                )
                .unwrap_or(OutcomeKind::InfraError);
                declared_by.push(CoverageItem {
                    kind: CoverageItemKind::Spec,
                    id: uid.to_owned(),
                    outcome,
                });
            } else {
                let outcome = aggregate_outcome(
                    &executed.iter().map(|sr| spec_outcome(sr)).collect::<Vec<_>>(),
                )
                .unwrap_or(OutcomeKind::Fail);
                exercised_by.push(CoverageItem {
                    kind: CoverageItemKind::Spec,
                    id: uid.to_owned(),
                    outcome,
                });
            }
        }

        for wr in workloads {
            if !wr.workload.exercises.iter().any(|id| id == &element.id) {
                continue;
            }
            let item = CoverageItem {
                kind: CoverageItemKind::Workload,
                id: wr.workload.workload_id.clone(),
                outcome: wr.outcome_kind.clone(),
            };
            if wr.executed_by_run {
                exercised_by.push(item);
            } else {
                declared_by.push(item);
            }
        }

        let exercised = !exercised_by.is_empty();
        let outcome = if exercised {
            Some(
                aggregate_outcome(
                    &exercised_by.iter().map(|i| i.outcome.clone()).collect::<Vec<_>>(),
                )
                .unwrap_or(OutcomeKind::Pass),
            )
        } else {
            None
        };
        let not_exercised_reason = if exercised {
            None
        } else if declared_by.is_empty() {
            Some(NotExercisedReason::NotDeclared)
        } else {
            Some(NotExercisedReason::DeclaredNotExecuted)
        };
        elements.push(ApiElementCoverage {
            id: element.id.clone(),
            description: element.description.clone(),
            exercised,
            outcome,
            exercised_by,
            not_exercised_reason,
            declared_by,
        });
    }
    let exercised = elements.iter().filter(|e| e.exercised).count();
    let elements_total = elements.len();
    ApiCoverage { elements_total, exercised, not_exercised: elements_total - exercised, elements }
}

#[cfg(test)]
mod tests {
    use std::{collections::HashMap, path::Path};

    use super::*;
    use crate::api_profile::parse_api_profile;
    use crate::constraint::ConstraintOutcome;
    use crate::specs::TestSpec;
    use crate::workloads::{Workload, parse_workload};

    fn profile() -> ApiProfile {
        parse_api_profile(
            "name: P\nversion: '1'\nelements:\n  - id: a\n    description: Element A\n  - id: b\n  - id: c\n  - id: d\n  - id: e\n",
        )
        .unwrap()
    }

    fn spec(uid: &str, exercises: &[&str]) -> TestSpec {
        TestSpec {
            requirement_uid: uid.to_owned(),
            exercises: exercises.iter().map(|s| (*s).to_owned()).collect(),
            ..TestSpec::default()
        }
    }

    fn outcome(passed: bool) -> ConstraintOutcome {
        ConstraintOutcome {
            passed,
            actual: 0.0,
            expected: 0.0,
            message: if passed { "PASS" } else { "FAIL" }.to_owned(),
            evidence: HashMap::new(),
        }
    }

    fn workload(id: &str, exercises: &[&str]) -> Workload {
        parse_workload(
            &format!(
                "workload_id: {id}\nuse_case: regression\ninput:\n  text: \"[1.0]\"\nexercises: [{}]\n\
                 constraints:\n  - metric: return_code\n    operator: eq\n    value: 0\n\
                 reference_outputs:\n  - 1.0\n",
                exercises.join(", ")
            ),
            Path::new("."),
            300,
            14_400,
            Some(&profile()),
        )
        .unwrap()
    }

    fn workload_result(
        workload: Workload,
        outcome_kind: OutcomeKind,
        executed_by_run: bool,
    ) -> WorkloadResult {
        WorkloadResult {
            loaded: executed_by_run,
            executed: executed_by_run && outcome_kind == OutcomeKind::Pass,
            valid: executed_by_run,
            outcomes: vec![outcome(outcome_kind == OutcomeKind::Pass)],
            evidence: Vec::new(),
            message: None,
            workload,
            outcome_kind,
            executed_by_run,
        }
    }

    /// Verifies: SRS-FUNC-023
    #[test]
    fn covers_every_profile_element_in_profile_order() {
        let profile = profile();
        let specs = vec![
            SpecResult::new(spec("REQ-PASS", &["a", "c"]), vec![outcome(true)]),
            SpecResult::new(spec("REQ-FAIL", &["a"]), vec![outcome(false)]),
            SpecResult::cancelled(
                spec("REQ-CANCEL", &["c", "e"]),
                "stopped".into(),
                HashMap::new(),
            ),
        ];
        let workloads = vec![
            workload_result(workload("proj.pass", &["b"]), OutcomeKind::Pass, true),
            workload_result(workload("proj.fail", &["b"]), OutcomeKind::Fail, true),
        ];
        let coverage = build(&profile, &specs, &workloads);
        assert_eq!(coverage.elements_total, 5);
        assert_eq!(coverage.exercised, 3);
        assert_eq!(coverage.not_exercised, 2);
        let ids: Vec<&str> = coverage.elements.iter().map(|e| e.id.as_str()).collect();
        assert_eq!(ids, ["a", "b", "c", "d", "e"]);

        // a: a passing and a failing spec exercise it; FAIL outranks PASS.
        let el_a = &coverage.elements[0];
        assert_eq!(el_a.description.as_deref(), Some("Element A"));
        assert!(el_a.exercised);
        assert_eq!(el_a.outcome, Some(OutcomeKind::Fail));
        assert_eq!(
            el_a.exercised_by,
            vec![
                CoverageItem {
                    kind: CoverageItemKind::Spec,
                    id: "REQ-PASS".into(),
                    outcome: OutcomeKind::Pass
                },
                CoverageItem {
                    kind: CoverageItemKind::Spec,
                    id: "REQ-FAIL".into(),
                    outcome: OutcomeKind::Fail
                },
            ]
        );

        // b: workloads exercise it, one passing and one failing.
        let el_b = &coverage.elements[1];
        assert!(el_b.exercised);
        assert_eq!(el_b.outcome, Some(OutcomeKind::Fail));
        assert_eq!(el_b.exercised_by.len(), 2);
        assert!(el_b.exercised_by.iter().all(|i| i.kind == CoverageItemKind::Workload));

        // c: exercised by the passing spec; the cancelled one only declared it.
        let el_c = &coverage.elements[2];
        assert!(el_c.exercised);
        assert_eq!(el_c.outcome, Some(OutcomeKind::Pass));
        assert_eq!(el_c.exercised_by.len(), 1);
        assert_eq!(el_c.declared_by.len(), 1);
        assert_eq!(el_c.declared_by[0].id, "REQ-CANCEL");
        assert_eq!(el_c.declared_by[0].outcome, OutcomeKind::Cancelled);
        assert_eq!(el_c.not_exercised_reason, None);

        // d: nobody declares it.
        let el_d = &coverage.elements[3];
        assert!(!el_d.exercised);
        assert_eq!(el_d.outcome, None);
        assert_eq!(el_d.not_exercised_reason, Some(NotExercisedReason::NotDeclared));
        assert!(el_d.exercised_by.is_empty() && el_d.declared_by.is_empty());

        // e: declared only by the cancelled spec.
        let el_e = &coverage.elements[4];
        assert!(!el_e.exercised);
        assert_eq!(el_e.outcome, None);
        assert_eq!(el_e.not_exercised_reason, Some(NotExercisedReason::DeclaredNotExecuted));
        assert_eq!(el_e.declared_by.len(), 1);
        assert_eq!(el_e.declared_by[0].id, "REQ-CANCEL");
    }

    /// Verifies: SRS-FUNC-023
    #[test]
    fn aggregate_ranking_prefers_fail_then_infra_then_not_supported_then_cancelled_then_pass() {
        use OutcomeKind::{Cancelled, Fail, InfraError, NotSupported, Pass};
        assert_eq!(aggregate_outcome(&[]), None);
        assert_eq!(aggregate_outcome(&[Pass]), Some(Pass));
        assert_eq!(aggregate_outcome(&[Pass, Cancelled]), Some(Cancelled));
        assert_eq!(aggregate_outcome(&[Cancelled, NotSupported]), Some(NotSupported));
        assert_eq!(aggregate_outcome(&[NotSupported, InfraError]), Some(InfraError));
        assert_eq!(aggregate_outcome(&[InfraError, Fail]), Some(Fail));
        assert_eq!(
            aggregate_outcome(&[Pass, Cancelled, NotSupported, InfraError, Fail]),
            Some(Fail)
        );
    }

    /// Verifies: SRS-FUNC-023
    #[test]
    fn a_blocked_spec_or_workload_declares_without_exercising() {
        let profile = profile();
        let mut evidence = HashMap::new();
        evidence.insert("error_code".to_owned(), crate::orchestrator::RUN_ABORTED.to_owned());
        let blocked_spec =
            SpecResult::infra_error(spec("REQ-BLOCKED", &["a"]), "blocked".into(), evidence);
        let blocked_workload =
            workload_result(workload("proj.blocked", &["b"]), OutcomeKind::InfraError, false);
        let coverage = build(&profile, &[blocked_spec], &[blocked_workload]);
        assert_eq!(coverage.exercised, 0);
        for element in &coverage.elements[..2] {
            assert!(!element.exercised);
            assert_eq!(element.not_exercised_reason, Some(NotExercisedReason::DeclaredNotExecuted));
            assert_eq!(element.declared_by.len(), 1);
        }
    }

    /// Verifies: SRS-FUNC-023
    #[test]
    fn one_requirement_uid_is_one_item_combined_over_its_results() {
        let profile = profile();
        let specs = vec![
            SpecResult::new(spec("REQ-FAN", &["a"]), vec![outcome(true)]),
            SpecResult::new(spec("REQ-FAN", &["a"]), vec![outcome(false)]),
        ];
        let coverage = build(&profile, &specs, &[]);
        let a = &coverage.elements[0];
        assert_eq!(a.exercised_by.len(), 1, "a fan-out requirement is one item");
        assert_eq!(a.exercised_by[0].id, "REQ-FAN");
        assert_eq!(a.exercised_by[0].outcome, OutcomeKind::Fail);
    }
}
