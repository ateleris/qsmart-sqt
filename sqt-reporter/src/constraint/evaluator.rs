// SPDX-FileCopyrightText: 2026 Ateleris GmbH
// SPDX-License-Identifier: ESA-PL-permissive-2.4

//! Evaluation of one constraint against a measured value.

use std::collections::HashMap;

use super::{Constraint, Op};

/// Result of checking one constraint.
#[derive(Debug, Clone)]
pub struct ConstraintOutcome {
    /// Whether the measured value satisfies the constraint.
    pub passed: bool,
    /// Measured value; NaN when nothing could be measured.
    pub actual: f64,
    /// Threshold of the constraint; NaN for an infrastructure error.
    pub expected: f64,
    /// Human-readable result, e.g. `0 == 0: PASS`.
    pub message: String,
    /// Facts behind the result, e.g. the job id or an error code.
    pub evidence: HashMap<String, String>,
}

/// Evidence key and value that mark an outcome as not supported (#103).
const OUTCOME_KEY: &str = "outcome";
const NOT_SUPPORTED: &str = "NOT_SUPPORTED";

impl ConstraintOutcome {
    /// An outcome for something this Runner cannot measure: it refused, at
    /// submission, the instrumentation the measurement needs (#103). Neither
    /// a pass nor a failure of the ML-L, nor an infrastructure error: the
    /// requirement is not verified on this Runner.
    pub fn not_supported(subject: &str, reason: &str) -> Self {
        Self {
            passed: false,
            actual: f64::NAN,
            expected: f64::NAN,
            message: format!("{subject}: not supported by this Runner: {reason}"),
            evidence: HashMap::from([(OUTCOME_KEY.to_string(), NOT_SUPPORTED.to_string())]),
        }
    }

    /// Whether this outcome is [`ConstraintOutcome::not_supported`].
    pub fn is_not_supported(&self) -> bool {
        self.evidence.get(OUTCOME_KEY).is_some_and(|v| v == NOT_SUPPORTED)
    }
}

/// Relative tolerance for `eq` and `ne`: two values whose magnitudes are
/// `M` are equal when they differ by at most `1e-9 * M`.
const EQ_RELATIVE_TOLERANCE: f64 = 1e-9;

/// Absolute floor for `eq` and `ne` near zero, where the relative tolerance
/// would shrink to nothing.
const EQ_ABSOLUTE_TOLERANCE: f64 = 1e-12;

/// Whether two measured/threshold values are equal for `eq`/`ne`.
///
/// `eq`/`ne` use a relative tolerance of `1e-9` of the larger magnitude with a
/// small absolute floor (`1e-12`) for values near zero, instead of an exact
/// comparison or an absolute `f64::EPSILON` check: those are meaningless for
/// values like `1500 ms`, where the representable precision is far smaller
/// than the number. NaN is never equal to anything.
fn approximately_equal(a: f64, b: f64) -> bool {
    if a.is_nan() || b.is_nan() {
        return false;
    }
    let difference = (a - b).abs();
    difference <= EQ_ABSOLUTE_TOLERANCE.max(EQ_RELATIVE_TOLERANCE * a.abs().max(b.abs()))
}

/// Evaluate a constraint against an actual metric value.
///
/// The metric name and unit are derived from the constraint variant itself,
/// so the caller only needs to supply the raw `f64` from the API response.
///
/// `eq`/`ne` compare with [`approximately_equal`] (a `1e-9` relative tolerance
/// with a `1e-12` absolute floor); `lte`, `gte`, `lt` and `gt` compare
/// exactly.
pub fn evaluate(actual: f64, constraint: &Constraint) -> ConstraintOutcome {
    let expected = constraint.expected();
    let op = constraint.op();
    let unit = constraint.unit();

    let passed = match op {
        Op::Lte => actual <= expected,
        Op::Gte => actual >= expected,
        Op::Lt => actual < expected,
        Op::Gt => actual > expected,
        Op::Eq => approximately_equal(actual, expected),
        Op::Ne => !actual.is_nan() && !approximately_equal(actual, expected),
    };

    let status = if passed { "PASS" } else { "FAIL" };
    let message = if unit.is_empty() {
        format!("{actual} {op} {expected}: {status}")
    } else {
        format!("{actual} {unit} {op} {expected} {unit}: {status}")
    };

    ConstraintOutcome { passed, actual, expected, message, evidence: HashMap::new() }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::constraint::{Constraint, Op};

    /// Verifies: SRS-FUNC-004
    #[test]
    fn lte_pass_when_less() {
        let outcome = evaluate(87.3, &Constraint::execution_time(Op::Lte, 100.0));
        assert!(outcome.passed);
    }

    /// Verifies: SRS-FUNC-004
    #[test]
    fn lte_pass_when_equal() {
        let outcome = evaluate(100.0, &Constraint::execution_time(Op::Lte, 100.0));
        assert!(outcome.passed);
    }

    /// Verifies: SRS-FUNC-004
    #[test]
    fn lte_fail_when_greater() {
        let outcome = evaluate(101.0, &Constraint::execution_time(Op::Lte, 100.0));
        assert!(!outcome.passed);
    }

    /// Verifies: SRS-FUNC-004
    #[test]
    fn gte_pass_when_greater() {
        let outcome = evaluate(110.0, &Constraint::execution_time(Op::Gte, 100.0));
        assert!(outcome.passed);
    }

    /// Verifies: SRS-FUNC-004
    #[test]
    fn gte_pass_when_equal() {
        let outcome = evaluate(100.0, &Constraint::execution_time(Op::Gte, 100.0));
        assert!(outcome.passed);
    }

    /// Verifies: SRS-FUNC-004
    #[test]
    fn gte_fail_when_less() {
        let outcome = evaluate(90.0, &Constraint::execution_time(Op::Gte, 100.0));
        assert!(!outcome.passed);
    }

    /// Verifies: SRS-FUNC-004
    #[test]
    fn lt_pass_when_less() {
        let outcome = evaluate(99.0, &Constraint::execution_time(Op::Lt, 100.0));
        assert!(outcome.passed);
    }

    /// Verifies: SRS-FUNC-004
    #[test]
    fn lt_fail_when_equal() {
        let outcome = evaluate(100.0, &Constraint::execution_time(Op::Lt, 100.0));
        assert!(!outcome.passed);
    }

    /// Verifies: SRS-FUNC-004
    #[test]
    fn lt_fail_when_greater() {
        let outcome = evaluate(101.0, &Constraint::execution_time(Op::Lt, 100.0));
        assert!(!outcome.passed);
    }

    /// Verifies: SRS-FUNC-004
    #[test]
    fn gt_pass_when_greater() {
        let outcome = evaluate(101.0, &Constraint::execution_time(Op::Gt, 100.0));
        assert!(outcome.passed);
    }

    /// Verifies: SRS-FUNC-004
    #[test]
    fn gt_fail_when_equal() {
        let outcome = evaluate(100.0, &Constraint::execution_time(Op::Gt, 100.0));
        assert!(!outcome.passed);
    }

    /// Verifies: SRS-FUNC-004
    #[test]
    fn gt_fail_when_less() {
        let outcome = evaluate(99.0, &Constraint::execution_time(Op::Gt, 100.0));
        assert!(!outcome.passed);
    }

    /// Verifies: SRS-FUNC-004
    #[test]
    fn eq_pass_when_equal() {
        let outcome = evaluate(0.0, &Constraint::return_code(Op::Eq, 0));
        assert!(outcome.passed);
    }

    /// Verifies: SRS-FUNC-004
    #[test]
    fn eq_fail_when_not_equal() {
        let outcome = evaluate(1.0, &Constraint::return_code(Op::Eq, 0));
        assert!(!outcome.passed);
    }

    /// Verifies: SRS-FUNC-004
    #[test]
    fn ne_pass_when_different() {
        let outcome = evaluate(1.0, &Constraint::return_code(Op::Ne, 0));
        assert!(outcome.passed);
    }

    /// Verifies: SRS-FUNC-004
    #[test]
    fn ne_fail_when_equal() {
        let outcome = evaluate(0.0, &Constraint::return_code(Op::Ne, 0));
        assert!(!outcome.passed);
    }

    /// Verifies: SRS-FUNC-004
    #[test]
    fn eq_uses_a_relative_tolerance() {
        // 1e-9 of 1500 ms is 1.5e-6 ms: a rounding difference passes, a real
        // difference does not.
        assert!(evaluate(1_500.000_000_5, &Constraint::execution_time(Op::Eq, 1500.0)).passed);
        assert!(!evaluate(1500.01, &Constraint::execution_time(Op::Eq, 1500.0)).passed);
        assert!(evaluate(1500.01, &Constraint::execution_time(Op::Ne, 1500.0)).passed);
        assert!(!evaluate(1_500.000_000_5, &Constraint::execution_time(Op::Ne, 1500.0)).passed);
    }

    /// Verifies: SRS-FUNC-004
    #[test]
    fn eq_uses_an_absolute_floor_near_zero() {
        assert!(evaluate(1e-13, &Constraint::ml_accuracy(Op::Eq, 0.0)).passed);
        assert!(!evaluate(1e-9, &Constraint::ml_accuracy(Op::Eq, 0.0)).passed);
        assert!(evaluate(1e-9, &Constraint::ml_accuracy(Op::Ne, 0.0)).passed);
    }

    /// Verifies: SRS-FUNC-004
    #[test]
    fn eq_and_ne_never_pass_on_nan() {
        assert!(!evaluate(f64::NAN, &Constraint::execution_time(Op::Eq, 1.0)).passed);
        assert!(!evaluate(f64::NAN, &Constraint::execution_time(Op::Ne, 1.0)).passed);
    }

    /// Verifies: SRS-FUNC-004
    #[test]
    fn message_contains_pass_on_pass() {
        let outcome = evaluate(87.3, &Constraint::execution_time(Op::Lte, 100.0));
        assert!(outcome.message.contains("PASS"));
    }

    /// Verifies: SRS-FUNC-004
    #[test]
    fn message_contains_fail_on_fail() {
        let outcome = evaluate(101.0, &Constraint::execution_time(Op::Lte, 100.0));
        assert!(outcome.message.contains("FAIL"));
    }

    /// Verifies: SRS-FUNC-004
    #[test]
    fn message_contains_unit() {
        let outcome = evaluate(87.3, &Constraint::execution_time(Op::Lte, 100.0));
        assert!(outcome.message.contains("ms"));
    }

    /// Verifies: SRS-FUNC-004
    #[test]
    fn unitless_message_has_no_unit() {
        let outcome = evaluate(0.0, &Constraint::return_code(Op::Eq, 0));
        assert!(!outcome.message.contains("ms"));
        assert!(outcome.message.contains("0 == 0: PASS"));
    }

    /// Verifies: SRS-FUNC-004
    #[test]
    fn kb_constraint_message() {
        let outcome = evaluate(512.0, &Constraint::memory_peak_rss(Op::Lte, 1024.0));
        assert!(outcome.passed);
        assert!(outcome.message.contains("KB"));
    }
}
