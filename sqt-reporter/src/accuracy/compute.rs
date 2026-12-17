// SPDX-FileCopyrightText: 2026 Ateleris GmbH
// SPDX-License-Identifier: ESA-PL-permissive-2.4

//! Computation of the `ml.*` metrics from a job's outputs and the reference
//! outputs of its specification.

use std::collections::{BTreeMap, HashMap};

use sqt_types::WorkloadType;

/// Computed accuracy metrics for ml.* constraints.
/// Keys match constraint metric names: `"ml.accuracy"`, `"ml.f1_score"`, etc.
pub type AccuracyMetrics = HashMap<String, f64>;

/// Compute accuracy metrics by comparing inference `outputs` against `reference`.
/// Returns a map of `metric_name` → value (empty map if not computable for this
/// workload type, or when the inputs are empty or the reference is malformed).
///
/// For classification workloads, `ml.precision`, `ml.recall` and `ml.f1_score`
/// are **macro-averaged** over the per-class confusion matrix (SRS-FUNC-017).
pub fn compute(
    outputs: &[serde_json::Value],
    reference: &[serde_json::Value],
    workload: &WorkloadType,
) -> AccuracyMetrics {
    if outputs.is_empty() || reference.is_empty() {
        return HashMap::new();
    }
    match workload {
        WorkloadType::ImageClassification | WorkloadType::Classification => {
            classification_metrics(outputs, reference)
        }
        WorkloadType::Regression | WorkloadType::TimeSeriesForecasting => {
            regression_metrics(outputs, reference)
        }
        WorkloadType::ObjectDetection | WorkloadType::PixelSegmentation => {
            // Basic placeholder: returns empty (complex mAP deferred)
            HashMap::new()
        }
    }
}

/// Precision comparison (SRS-FUNC-016): check whether outputs are within tolerance of reference.
///
/// Nested arrays are compared element-wise to any depth; a shape mismatch is
/// not within tolerance. Empty inputs return an empty map (no metric), never
/// `1.0`.
///
/// Returns `("ml.output_within_tolerance", 1.0)` if all elements are within tolerance,
/// `("ml.output_within_tolerance", 0.0)` otherwise.
pub fn precision_compare(
    outputs: &[serde_json::Value],
    reference: &[serde_json::Value],
    tolerance: f64,
) -> AccuracyMetrics {
    let mut map = HashMap::new();
    if outputs.is_empty() || reference.is_empty() {
        return map;
    }
    if outputs.len() != reference.len() {
        map.insert("ml.output_within_tolerance".into(), 0.0);
        return map;
    }
    let all_within = outputs.iter().zip(reference).all(|(o, r)| within_tolerance(o, r, tolerance));
    map.insert("ml.output_within_tolerance".into(), if all_within { 1.0 } else { 0.0 });
    map
}

/// Whether `output` is within `tolerance` of `reference`, recursing into
/// nested arrays of any depth.
fn within_tolerance(
    output: &serde_json::Value,
    reference: &serde_json::Value,
    tolerance: f64,
) -> bool {
    match (output.as_f64(), reference.as_f64()) {
        (Some(o), Some(r)) => (o - r).abs() <= tolerance,
        _ => match (output.as_array(), reference.as_array()) {
            (Some(oa), Some(ra)) => {
                oa.len() == ra.len()
                    && oa.iter().zip(ra).all(|(o, r)| within_tolerance(o, r, tolerance))
            }
            _ => false,
        },
    }
}

/// Per-class counts of the classification confusion matrix.
#[derive(Default)]
struct ClassCounts {
    tp: u64,
    fp: u64,
    fn_: u64,
}

#[expect(
    clippy::cast_precision_loss,
    reason = "sample counts are far below 2^52 and convert exactly"
)]
fn classification_metrics(
    outputs: &[serde_json::Value],
    reference: &[serde_json::Value],
) -> AccuracyMetrics {
    // Each output is a class index (i64) or a probability array (argmax → class).
    // Reference is the true class index.
    //
    // Extra outputs with no reference entry make the alignment ambiguous, so
    // no metric is reported. A missing output (shorter output list, unparseable
    // element, or an all-`null` probability array) is a wrong prediction: it
    // stays in the denominator. A reference that is not a class index is a
    // spec/data error, so no metric is reported.
    if outputs.len() > reference.len() {
        return HashMap::new();
    }

    let mut classes: BTreeMap<i64, ClassCounts> = BTreeMap::new();
    let mut correct = 0usize;
    let mut total = 0usize;

    for (index, truth) in reference.iter().enumerate() {
        let Some(true_class) = scalar_label(truth) else {
            return HashMap::new();
        };
        total += 1;
        match outputs.get(index).and_then(predicted_class) {
            Some(pred) if pred == true_class => {
                correct += 1;
                classes.entry(true_class).or_default().tp += 1;
            }
            Some(pred) => {
                classes.entry(pred).or_default().fp += 1;
                classes.entry(true_class).or_default().fn_ += 1;
            }
            None => {
                classes.entry(true_class).or_default().fn_ += 1;
            }
        }
    }

    if total == 0 || classes.is_empty() {
        return HashMap::new();
    }

    // Macro average over the union of true and predicted labels; every class
    // in `classes` has support or predictions. A class with a zero denominator
    // contributes 0. F1 is computed from the counts (2tp / (2tp + fp + fn)) so
    // an unrounded precision/recall product does not introduce float drift.
    let mut precision_sum = 0.0;
    let mut recall_sum = 0.0;
    let mut f1_sum = 0.0;
    for counts in classes.values() {
        let tp = counts.tp as f64;
        let fp = counts.fp as f64;
        let fn_ = counts.fn_ as f64;
        let precision = if counts.tp + counts.fp > 0 { tp / (tp + fp) } else { 0.0 };
        let recall = if counts.tp + counts.fn_ > 0 { tp / (tp + fn_) } else { 0.0 };
        let f1_denom = 2.0 * tp + fp + fn_;
        let f1 = if f1_denom > 0.0 { 2.0 * tp / f1_denom } else { 0.0 };
        precision_sum += precision;
        recall_sum += recall;
        f1_sum += f1;
    }
    let n_classes = classes.len() as f64;
    let accuracy = correct as f64 / total as f64;

    let mut m = HashMap::new();
    m.insert("ml.accuracy".into(), accuracy);
    m.insert("ml.f1_score".into(), f1_sum / n_classes);
    m.insert("ml.precision".into(), precision_sum / n_classes);
    m.insert("ml.recall".into(), recall_sum / n_classes);
    m
}

/// Parse a scalar class label, truncating a fractional label by design.
#[expect(
    clippy::cast_possible_truncation,
    reason = "class labels are small integers; a fractional label is truncated by design"
)]
fn scalar_label(v: &serde_json::Value) -> Option<i64> {
    v.as_i64().or_else(|| v.as_f64().map(|f| f as i64))
}

#[expect(
    clippy::cast_possible_wrap,
    reason = "class indices and argmax positions are small non-negative integers"
)]
fn predicted_class(v: &serde_json::Value) -> Option<i64> {
    if let Some(i) = scalar_label(v) {
        return Some(i);
    }
    // If value is a probability array, take the argmax over its numeric
    // elements. An empty or all-`null` array has no predicted class.
    let arr = v.as_array()?;
    let mut best: Option<(usize, f64)> = None;
    for (i, elem) in arr.iter().enumerate() {
        let Some(val) = elem.as_f64() else { continue };
        if best.is_none_or(|(_, best_val)| val >= best_val) {
            best = Some((i, val));
        }
    }
    best.map(|(i, _)| i as i64)
}

#[expect(
    clippy::cast_precision_loss,
    reason = "sample counts are far below 2^52 and convert exactly"
)]
fn regression_metrics(
    outputs: &[serde_json::Value],
    reference: &[serde_json::Value],
) -> AccuracyMetrics {
    // A non-numeric or missing prediction/reference makes the regression
    // metrics unavailable rather than silently leaving the sample out of the
    // denominator. Computed in one pass without copying the pairs.
    if outputs.len() != reference.len() {
        return HashMap::new();
    }
    let mut n = 0usize;
    let mut squared_error = 0.0;
    let mut absolute_error = 0.0;
    for (o, r) in outputs.iter().zip(reference) {
        let (Some(ov), Some(rv)) = (o.as_f64(), r.as_f64()) else {
            return HashMap::new();
        };
        let diff = ov - rv;
        squared_error += diff * diff;
        absolute_error += diff.abs();
        n += 1;
    }
    if n == 0 {
        return HashMap::new();
    }
    let n = n as f64;
    let mut m = HashMap::new();
    m.insert("ml.mse".into(), squared_error / n);
    m.insert("ml.mae".into(), absolute_error / n);
    m
}

// ---------------------------------------------------------------------------
// Unit tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// Verifies: SRS-FUNC-017
    #[test]
    fn classification_all_correct_returns_accuracy_and_macro_metrics_one() {
        let outputs = vec![json!(0), json!(1), json!(2)];
        let reference = vec![json!(0), json!(1), json!(2)];
        let result = compute(&outputs, &reference, &WorkloadType::Classification);
        assert!((result["ml.accuracy"] - 1.0).abs() < f64::EPSILON);
        assert!((result["ml.precision"] - 1.0).abs() < f64::EPSILON);
        assert!((result["ml.recall"] - 1.0).abs() < f64::EPSILON);
        assert!((result["ml.f1_score"] - 1.0).abs() < f64::EPSILON);
    }

    /// Verifies: SRS-FUNC-017
    #[test]
    fn classification_all_wrong_returns_zero_metrics() {
        let outputs = vec![json!(1), json!(2), json!(0)];
        let reference = vec![json!(0), json!(1), json!(2)];
        let result = compute(&outputs, &reference, &WorkloadType::Classification);
        assert!((result["ml.accuracy"] - 0.0).abs() < f64::EPSILON);
        assert!((result["ml.precision"] - 0.0).abs() < f64::EPSILON);
        assert!((result["ml.recall"] - 0.0).abs() < f64::EPSILON);
        assert!((result["ml.f1_score"] - 0.0).abs() < f64::EPSILON);
    }

    /// Verifies: SRS-FUNC-017
    #[test]
    fn classification_macro_metrics_use_confusion_matrix_not_accuracy() {
        // Majority class 0 correct 3/3, minority class 1 never predicted:
        //   class 0: tp=3 fp=1 fn=0 → precision 3/4, recall 1,     f1 6/7
        //   class 1: tp=0 fp=0 fn=1 → precision 0,   recall 0,     f1 0
        // accuracy = 3/4; macro precision = 3/8, recall = 1/2,
        // macro F1 = 3/7 — far below accuracy.
        let outputs = vec![json!(0), json!(0), json!(0), json!(0)];
        let reference = vec![json!(0), json!(0), json!(0), json!(1)];
        let result = compute(&outputs, &reference, &WorkloadType::Classification);
        assert!((result["ml.accuracy"] - 0.75).abs() < f64::EPSILON);
        assert!((result["ml.precision"] - 0.375).abs() < f64::EPSILON);
        assert!((result["ml.recall"] - 0.5).abs() < f64::EPSILON);
        assert!((result["ml.f1_score"] - 3.0 / 7.0).abs() < 1e-12);
        assert!(result["ml.f1_score"] < result["ml.accuracy"]);
    }

    /// Verifies: SRS-FUNC-017
    #[test]
    fn classification_three_class_macro_metrics() {
        // Pairs (pred, true): (0,0) (1,0) (1,1) (2,1) (2,2) (2,2)
        //   class 0: tp=1 fp=0 fn=1 → precision 1,   recall 1/2, f1 2/3
        //   class 1: tp=1 fp=1 fn=1 → precision 1/2, recall 1/2, f1 1/2
        //   class 2: tp=2 fp=1 fn=0 → precision 2/3, recall 1,   f1 4/5
        // accuracy = 4/6; macro precision = 13/18, recall = 2/3,
        // macro F1 = 59/90.
        let outputs = vec![json!(0), json!(1), json!(1), json!(2), json!(2), json!(2)];
        let reference = vec![json!(0), json!(0), json!(1), json!(1), json!(2), json!(2)];
        let result = compute(&outputs, &reference, &WorkloadType::ImageClassification);
        assert!((result["ml.accuracy"] - 4.0 / 6.0).abs() < 1e-12);
        assert!((result["ml.precision"] - 13.0 / 18.0).abs() < 1e-12);
        assert!((result["ml.recall"] - 2.0 / 3.0).abs() < 1e-12);
        assert!((result["ml.f1_score"] - 59.0 / 90.0).abs() < 1e-12);
    }

    #[expect(
        clippy::float_cmp,
        reason = "the per-class F1 values are exactly 42/50 = 0.84, the point of the test"
    )]
    /// Verifies: SRS-FUNC-017
    #[test]
    fn classification_f1_is_computed_from_counts_without_float_drift() {
        // 42 of 50 correct across two classes, arranged so each class has
        // tp=21 and fp+fn=8: per-class F1 = 2*21/50 = 0.84, so the macro F1 is
        // exactly 0.84 like the accuracy (no 0.8399999999999999 drift).
        let mut outputs = Vec::new();
        let mut reference = Vec::new();
        for _ in 0..21 {
            outputs.push(json!(0));
            reference.push(json!(0));
        }
        for _ in 0..2 {
            outputs.push(json!(0));
            reference.push(json!(1));
        }
        for _ in 0..6 {
            outputs.push(json!(1));
            reference.push(json!(0));
        }
        for _ in 0..21 {
            outputs.push(json!(1));
            reference.push(json!(1));
        }
        let result = compute(&outputs, &reference, &WorkloadType::Classification);
        assert_eq!(result["ml.accuracy"], 0.84);
        assert_eq!(result["ml.f1_score"], 0.84);
    }

    /// Verifies: SRS-FUNC-017
    #[test]
    fn classification_unparseable_output_counts_as_wrong() {
        // The `null` prediction is wrong and stays in the denominator.
        //   class 0: tp=2 fp=0 fn=0 → precision 1, recall 1, f1 1
        //   class 1: tp=0 fp=0 fn=1 → all 0
        // accuracy = 2/3; macro precision/recall/f1 = 1/2.
        let outputs = vec![json!(0), json!(null), json!(0)];
        let reference = vec![json!(0), json!(1), json!(0)];
        let result = compute(&outputs, &reference, &WorkloadType::Classification);
        assert!((result["ml.accuracy"] - 2.0 / 3.0).abs() < 1e-12);
        assert!((result["ml.precision"] - 0.5).abs() < f64::EPSILON);
        assert!((result["ml.recall"] - 0.5).abs() < f64::EPSILON);
        assert!((result["ml.f1_score"] - 0.5).abs() < f64::EPSILON);
    }

    /// Verifies: SRS-FUNC-017
    #[test]
    fn classification_missing_prediction_counts_as_wrong() {
        // Reference has two samples, output only one: the missing prediction
        // is wrong, not skipped.
        let outputs = vec![json!(0)];
        let reference = vec![json!(0), json!(1)];
        let result = compute(&outputs, &reference, &WorkloadType::Classification);
        assert!(!result.is_empty(), "missing prediction must not drop the metric");
        assert!((result["ml.accuracy"] - 0.5).abs() < f64::EPSILON);
        assert!((result["ml.precision"] - 0.5).abs() < f64::EPSILON);
        assert!((result["ml.recall"] - 0.5).abs() < f64::EPSILON);
        assert!((result["ml.f1_score"] - 0.5).abs() < f64::EPSILON);
    }

    /// Verifies: SRS-FUNC-017
    #[test]
    fn classification_all_null_probabilities_counts_as_wrong() {
        // The all-null array has no class, so it counts as a wrong prediction
        // for class 0 instead of argmax-ing to class 0.
        //   class 0: tp=1 fp=0 fn=1 → precision 1, recall 1/2, f1 2/3
        let outputs = vec![json!([null, null]), json!([0.9, 0.1])];
        let reference = vec![json!(0), json!(0)];
        let result = compute(&outputs, &reference, &WorkloadType::Classification);
        assert!((result["ml.accuracy"] - 0.5).abs() < f64::EPSILON);
        assert!((result["ml.precision"] - 1.0).abs() < f64::EPSILON);
        assert!((result["ml.recall"] - 0.5).abs() < f64::EPSILON);
        assert!((result["ml.f1_score"] - 2.0 / 3.0).abs() < 1e-12);
    }

    /// Verifies: SRS-FUNC-017
    #[test]
    fn classification_unparseable_reference_yields_no_metrics() {
        let outputs = vec![json!(0), json!(1)];
        let reference = vec![json!(0), json!("cat")];
        let result = compute(&outputs, &reference, &WorkloadType::Classification);
        assert!(result.is_empty(), "a malformed reference must make the metrics unavailable");
    }

    /// Verifies: SRS-FUNC-017
    #[test]
    fn classification_with_argmax_probabilities() {
        // Probability arrays: [0.1, 0.9, 0.0] → class 1, [0.8, 0.1, 0.1] → class 0
        let outputs = vec![json!([0.1, 0.9, 0.0]), json!([0.8, 0.1, 0.1])];
        let reference = vec![json!(1), json!(0)];
        let result = compute(&outputs, &reference, &WorkloadType::Classification);
        assert!((result["ml.accuracy"] - 1.0).abs() < f64::EPSILON);
    }

    /// Verifies: SRS-FUNC-017
    #[test]
    fn classification_argmax_picks_highest_prob() {
        // [0.3, 0.5, 0.2] → argmax = 1
        let outputs = vec![json!([0.3, 0.5, 0.2])];
        let reference = vec![json!(1)];
        let result = compute(&outputs, &reference, &WorkloadType::Classification);
        assert!((result["ml.accuracy"] - 1.0).abs() < f64::EPSILON);
    }

    /// Verifies: SRS-FUNC-017
    #[test]
    fn classification_argmax_ignores_null_elements() {
        // [null, 0.7, 0.3, null] → argmax among numeric elements = 1
        let outputs = vec![json!([null, 0.7, 0.3, null])];
        let reference = vec![json!(1)];
        let result = compute(&outputs, &reference, &WorkloadType::Classification);
        assert!((result["ml.accuracy"] - 1.0).abs() < f64::EPSILON);
    }

    /// Verifies: SRS-FUNC-017
    #[test]
    fn regression_mse_computation() {
        // predictions: [2.0, 4.0], truth: [3.0, 3.0]
        // MSE = ((2-3)^2 + (4-3)^2) / 2 = (1 + 1) / 2 = 1.0
        let outputs = vec![json!(2.0), json!(4.0)];
        let reference = vec![json!(3.0), json!(3.0)];
        let result = compute(&outputs, &reference, &WorkloadType::Regression);
        assert!((result["ml.mse"] - 1.0).abs() < f64::EPSILON);
        // MAE = (|2-3| + |4-3|) / 2 = 1.0
        assert!((result["ml.mae"] - 1.0).abs() < f64::EPSILON);
    }

    /// Verifies: SRS-FUNC-017
    #[test]
    fn regression_perfect_predictions_zero_mse() {
        let outputs = vec![json!(1.5), json!(2.5), json!(3.5)];
        let reference = vec![json!(1.5), json!(2.5), json!(3.5)];
        let result = compute(&outputs, &reference, &WorkloadType::TimeSeriesForecasting);
        assert!(result["ml.mse"].abs() < f64::EPSILON);
        assert!(result["ml.mae"].abs() < f64::EPSILON);
    }

    /// Verifies: SRS-FUNC-017
    #[test]
    fn regression_unparseable_or_missing_value_yields_no_metrics() {
        // Unparseable output: no metric, never a silently skipped sample.
        let outputs = vec![json!(2.0), json!(null)];
        let reference = vec![json!(3.0), json!(3.0)];
        assert!(
            compute(&outputs, &reference, &WorkloadType::Regression).is_empty(),
            "an unparseable prediction must make the regression metrics unavailable"
        );

        // Unparseable reference: same.
        let outputs = vec![json!(2.0)];
        let reference = vec![json!("x")];
        assert!(
            compute(&outputs, &reference, &WorkloadType::Regression).is_empty(),
            "an unparseable reference must make the regression metrics unavailable"
        );

        // Missing prediction (shorter output list): same.
        let outputs = vec![json!(2.0)];
        let reference = vec![json!(3.0), json!(3.0)];
        assert!(
            compute(&outputs, &reference, &WorkloadType::Regression).is_empty(),
            "a missing prediction must make the regression metrics unavailable"
        );
    }

    /// Verifies: SRS-FUNC-016
    #[test]
    fn precision_compare_within_tolerance() {
        let outputs = vec![json!(1.0), json!(2.0)];
        let reference = vec![json!(1.01), json!(2.005)];
        let result = precision_compare(&outputs, &reference, 0.05);
        assert!((result["ml.output_within_tolerance"] - 1.0).abs() < f64::EPSILON);
    }

    /// Verifies: SRS-FUNC-016
    #[test]
    fn precision_compare_outside_tolerance() {
        let outputs = vec![json!(1.0), json!(2.0)];
        let reference = vec![json!(1.1), json!(2.0)];
        let result = precision_compare(&outputs, &reference, 0.05);
        assert!((result["ml.output_within_tolerance"] - 0.0).abs() < f64::EPSILON);
    }

    /// Verifies: SRS-FUNC-016
    #[test]
    fn precision_compare_array_elements_within_tolerance() {
        let outputs = vec![json!([1.0, 2.0]), json!([3.0, 4.0])];
        let reference = vec![json!([1.01, 2.01]), json!([3.01, 4.01])];
        let result = precision_compare(&outputs, &reference, 0.05);
        assert!((result["ml.output_within_tolerance"] - 1.0).abs() < f64::EPSILON);
    }

    /// Verifies: SRS-FUNC-016
    #[test]
    fn precision_compare_array_elements_outside_tolerance() {
        let outputs = vec![json!([1.0, 2.0])];
        let reference = vec![json!([1.0, 2.5])];
        let result = precision_compare(&outputs, &reference, 0.1);
        assert!((result["ml.output_within_tolerance"] - 0.0).abs() < f64::EPSILON);
    }

    /// Verifies: SRS-FUNC-016
    #[test]
    fn precision_compare_nested_arrays_within_tolerance() {
        // Three levels deep (e.g. segmentation masks): identical nested outputs
        // must be within tolerance.
        let outputs = vec![json!([[[1.0, 2.0]], [[3.0, 4.0]]])];
        let reference = vec![json!([[[1.001, 2.001]], [[3.0, 4.002]]])];
        let result = precision_compare(&outputs, &reference, 0.01);
        assert!((result["ml.output_within_tolerance"] - 1.0).abs() < f64::EPSILON);
    }

    /// Verifies: SRS-FUNC-016
    #[test]
    fn precision_compare_nested_arrays_outside_tolerance() {
        let outputs = vec![json!([[[1.0, 2.0]], [[3.0, 4.0]]])];
        let reference = vec![json!([[[1.0, 2.0]], [[3.0, 4.5]]])];
        let result = precision_compare(&outputs, &reference, 0.1);
        assert!((result["ml.output_within_tolerance"] - 0.0).abs() < f64::EPSILON);
    }

    /// Verifies: SRS-FUNC-016
    #[test]
    fn precision_compare_nested_shape_mismatch_returns_zero() {
        // Different inner lengths.
        let outputs = vec![json!([[[1.0, 2.0]]])];
        let reference = vec![json!([[[1.0, 2.0, 3.0]]])];
        let result = precision_compare(&outputs, &reference, 0.1);
        assert!((result["ml.output_within_tolerance"] - 0.0).abs() < f64::EPSILON);

        // Different nesting depth.
        let outputs = vec![json!([[1.0, 2.0]])];
        let reference = vec![json!([1.0, 2.0])];
        let result = precision_compare(&outputs, &reference, 0.1);
        assert!((result["ml.output_within_tolerance"] - 0.0).abs() < f64::EPSILON);
    }

    /// Verifies: SRS-FUNC-016
    #[test]
    fn precision_compare_empty_inputs_yield_no_metrics() {
        // Empty inputs have no metric (absent), never 1.0.
        assert!(precision_compare(&[], &[], 0.01).is_empty());
        assert!(precision_compare(&[], &[json!(1.0)], 0.01).is_empty());
        assert!(precision_compare(&[json!(1.0)], &[], 0.01).is_empty());
    }

    /// Verifies: SRS-FUNC-017
    #[test]
    fn empty_outputs_returns_empty_map() {
        let result = compute(&[], &[], &WorkloadType::Classification);
        assert!(result.is_empty());
        let result = compute(&[], &[json!(0)], &WorkloadType::Classification);
        assert!(result.is_empty(), "empty outputs must yield no metric, never 1.0");
        let result = compute(&[json!(0)], &[], &WorkloadType::Classification);
        assert!(result.is_empty(), "empty reference must yield no metric");
    }

    /// Verifies: SRS-FUNC-017
    #[test]
    fn mismatched_lengths_with_extra_outputs_returns_empty_map() {
        let outputs = vec![json!(0), json!(1)];
        let reference = vec![json!(0)];
        let result = compute(&outputs, &reference, &WorkloadType::Classification);
        assert!(result.is_empty());
    }

    /// Verifies: SRS-FUNC-016
    #[test]
    fn precision_compare_mismatched_lengths_returns_zero() {
        let outputs = vec![json!(1.0), json!(2.0)];
        let reference = vec![json!(1.0)];
        let result = precision_compare(&outputs, &reference, 0.01);
        assert!((result["ml.output_within_tolerance"] - 0.0).abs() < f64::EPSILON);
    }

    /// Verifies: SRS-FUNC-017
    #[test]
    fn object_detection_returns_empty_map() {
        let outputs = vec![json!(0)];
        let reference = vec![json!(0)];
        let result = compute(&outputs, &reference, &WorkloadType::ObjectDetection);
        assert!(result.is_empty());
    }

    /// Verifies: SRS-FUNC-017
    #[test]
    fn pixel_segmentation_returns_empty_map() {
        let outputs = vec![json!(0)];
        let reference = vec![json!(0)];
        let result = compute(&outputs, &reference, &WorkloadType::PixelSegmentation);
        assert!(result.is_empty());
    }
}
