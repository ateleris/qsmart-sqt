// SPDX-FileCopyrightText: 2026 Ateleris GmbH
// SPDX-License-Identifier: ESA-PL-permissive-2.4

//! Computation of the `ml.*` metrics from a job's outputs and the reference
//! outputs of its specification (SRS-FUNC-016, SRS-FUNC-017).
//!
//! The parser is keyed on the contract's `output.type` (`OutputType`), not
//! on the workload type string (#151): every per-entry shape the 3.0 contract
//! documents is parsed, and a shape that does not parse makes the metrics of
//! that output type unavailable with an explanatory reason (SRS-REL-002).

use std::collections::{BTreeMap, HashMap};

use serde_json::Value;
use sqt_types::OutputType;

use super::detection;
use super::parse;
use super::segmentation;

/// Computed accuracy metrics for `ml.*` constraints.
/// Keys match constraint metric names: `"ml.accuracy"`, `"ml.f1_score"`, etc.
pub type AccuracyMetrics = HashMap<String, f64>;

/// Result of one client-side metric computation: the metrics that could be
/// computed and, per metric that could not, the reason. A constraint whose
/// metric is missing is evaluated as FAIL naming this reason (SRS-REL-002).
#[derive(Debug, Default)]
pub struct MetricComputation {
    /// Computed metric values by constraint metric name.
    pub metrics: AccuracyMetrics,
    /// Why a metric is unavailable, by constraint metric name.
    pub errors: HashMap<String, String>,
}

/// The `ml.*` metrics applicable to each output type (#151).
pub fn metrics_for_output_type(output_type: OutputType) -> &'static [&'static str] {
    match output_type {
        OutputType::ClassificationLabels => {
            &["ml.accuracy", "ml.f1_score", "ml.precision", "ml.recall"]
        }
        OutputType::BoundingBoxes => &["ml.map", "ml.iou"],
        OutputType::SegmentationMasks => &["ml.iou"],
        OutputType::RegressionValues => &["ml.mse", "ml.mae", "ml.r2"],
        OutputType::TimeseriesPredictions => &["ml.mse", "ml.mae", "ml.mape"],
    }
}

/// A computation where every metric of `output_type` is unavailable for
/// `reason`.
fn fail_all(output_type: OutputType, reason: &str) -> MetricComputation {
    let errors = metrics_for_output_type(output_type)
        .iter()
        .map(|name| ((*name).to_owned(), reason.to_owned()))
        .collect();
    MetricComputation { metrics: HashMap::new(), errors }
}

/// Compute accuracy metrics by comparing inference `outputs` against
/// `reference`, parsing both with the per-entry shape of `output_type`.
///
/// For classification workloads, `ml.precision`, `ml.recall` and
/// `ml.f1_score` are **macro-averaged** over the per-class confusion matrix
/// (SRS-FUNC-017, #150).
pub fn compute(
    outputs: &[Value],
    reference: &[Value],
    output_type: OutputType,
) -> MetricComputation {
    if outputs.is_empty() {
        return fail_all(output_type, "outputs is empty, so no accuracy metric can be computed");
    }
    if reference.is_empty() {
        return fail_all(
            output_type,
            "reference_outputs is empty, so no accuracy metric can be computed",
        );
    }
    match output_type {
        OutputType::ClassificationLabels => classification_computation(outputs, reference),
        OutputType::BoundingBoxes => detection_computation(outputs, reference),
        OutputType::SegmentationMasks => segmentation_computation(outputs, reference),
        OutputType::RegressionValues => regression_computation(outputs, reference),
        OutputType::TimeseriesPredictions => timeseries_computation(outputs, reference),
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
    outputs: &[Value],
    reference: &[Value],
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
fn within_tolerance(output: &Value, reference: &Value, tolerance: f64) -> bool {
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
fn classification_computation(outputs: &[Value], reference: &[Value]) -> MetricComputation {
    let output_type = OutputType::ClassificationLabels;
    let predictions = match parse::parse_classification(outputs, "output", false) {
        Ok(predictions) => predictions,
        Err(reason) => return fail_all(output_type, &reason),
    };
    let truth = match parse::parse_classification(reference, "reference_outputs", true) {
        Ok(truth) => truth,
        Err(reason) => return fail_all(output_type, &reason),
    };
    if predictions.len() > truth.len() {
        return fail_all(
            output_type,
            &format!(
                "output has {} entries but reference_outputs has {}; extra predictions have no \
                 reference",
                predictions.len(),
                truth.len()
            ),
        );
    }

    let mut classes: BTreeMap<String, ClassCounts> = BTreeMap::new();
    let mut correct = 0usize;
    let mut total = 0usize;

    for (index, true_label) in truth.iter().enumerate() {
        total += 1;
        match predictions.get(index) {
            Some(predicted) if predicted == true_label => {
                correct += 1;
                classes.entry(true_label.clone()).or_default().tp += 1;
            }
            Some(predicted) => {
                classes.entry(predicted.clone()).or_default().fp += 1;
                classes.entry(true_label.clone()).or_default().fn_ += 1;
            }
            None => {
                classes.entry(true_label.clone()).or_default().fn_ += 1;
            }
        }
    }

    if total == 0 || classes.is_empty() {
        return fail_all(output_type, "no classification labels to compare");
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

    let mut metrics = HashMap::new();
    metrics.insert("ml.accuracy".into(), accuracy);
    metrics.insert("ml.f1_score".into(), f1_sum / n_classes);
    metrics.insert("ml.precision".into(), precision_sum / n_classes);
    metrics.insert("ml.recall".into(), recall_sum / n_classes);
    MetricComputation { metrics, errors: HashMap::new() }
}

#[expect(
    clippy::cast_precision_loss,
    reason = "sample counts are far below 2^52 and convert exactly"
)]
fn regression_computation(outputs: &[Value], reference: &[Value]) -> MetricComputation {
    let output_type = OutputType::RegressionValues;
    let predictions = match parse::parse_regression(outputs, "output") {
        Ok(predictions) => predictions,
        Err(reason) => return fail_all(output_type, &reason),
    };
    let truth = match parse::parse_regression(reference, "reference_outputs") {
        Ok(truth) => truth,
        Err(reason) => return fail_all(output_type, &reason),
    };
    if predictions.len() != truth.len() {
        return fail_all(
            output_type,
            &format!(
                "output has {} entries but reference_outputs has {}; one value per entry is \
                 required",
                predictions.len(),
                truth.len()
            ),
        );
    }
    let n = predictions.len();
    if n == 0 {
        return fail_all(output_type, "no regression values to compare");
    }
    let mut squared_error = 0.0;
    let mut absolute_error = 0.0;
    for (predicted, expected) in predictions.iter().zip(&truth) {
        let diff = predicted - expected;
        squared_error += diff * diff;
        absolute_error += diff.abs();
    }
    let n_f = n as f64;
    let mean_truth = truth.iter().sum::<f64>() / n_f;
    let total_sum_of_squares: f64 = truth.iter().map(|v| (v - mean_truth) * (v - mean_truth)).sum();
    // With every reference value equal, SS_tot is 0 and R² is undefined:
    // 1.0 for a perfect prediction, 0.0 otherwise (documented in
    // ARCHITECTURE.md §5.6).
    let r2 = if total_sum_of_squares == 0.0 {
        if squared_error == 0.0 { 1.0 } else { 0.0 }
    } else {
        1.0 - squared_error / total_sum_of_squares
    };
    let metrics = HashMap::from([
        ("ml.mse".to_owned(), squared_error / n_f),
        ("ml.mae".to_owned(), absolute_error / n_f),
        ("ml.r2".to_owned(), r2),
    ]);
    MetricComputation { metrics, errors: HashMap::new() }
}

#[expect(
    clippy::cast_precision_loss,
    reason = "sample counts are far below 2^52 and convert exactly"
)]
fn timeseries_computation(outputs: &[Value], reference: &[Value]) -> MetricComputation {
    let output_type = OutputType::TimeseriesPredictions;
    let predictions = match parse::parse_timeseries(outputs, "output") {
        Ok(predictions) => predictions,
        Err(reason) => return fail_all(output_type, &reason),
    };
    let truth = match parse::parse_timeseries(reference, "reference_outputs") {
        Ok(truth) => truth,
        Err(reason) => return fail_all(output_type, &reason),
    };
    if predictions.len() != truth.len() {
        return fail_all(
            output_type,
            &format!(
                "output has {} entries but reference_outputs has {}; one sequence per entry is \
                 required",
                predictions.len(),
                truth.len()
            ),
        );
    }
    let mut pairs: Vec<(f64, f64)> = Vec::new();
    for (index, (predicted, expected)) in predictions.iter().zip(&truth).enumerate() {
        if predicted.len() != expected.len() {
            return fail_all(
                output_type,
                &format!(
                    "output[{index}] has {} values but reference_outputs[{index}] has {}; the \
                     sequences must have the same length",
                    predicted.len(),
                    expected.len()
                ),
            );
        }
        pairs.extend(predicted.iter().copied().zip(expected.iter().copied()));
    }
    if pairs.is_empty() {
        return fail_all(output_type, "no time-series values to compare");
    }
    let n = pairs.len() as f64;
    let squared_error: f64 = pairs.iter().map(|(p, t)| (p - t) * (p - t)).sum();
    let absolute_error: f64 = pairs.iter().map(|(p, t)| (p - t).abs()).sum();
    let mut metrics = HashMap::from([
        ("ml.mse".to_owned(), squared_error / n),
        ("ml.mae".to_owned(), absolute_error / n),
    ]);
    let mut errors = HashMap::new();
    if truth.iter().flatten().any(|value| *value == 0.0) {
        errors.insert(
            "ml.mape".to_owned(),
            "reference_outputs contains 0, so MAPE is undefined".to_owned(),
        );
    } else {
        let percentage_error: f64 = pairs.iter().map(|(p, t)| ((p - t) / t).abs()).sum::<f64>() / n;
        metrics.insert("ml.mape".to_owned(), percentage_error);
    }
    MetricComputation { metrics, errors }
}

fn detection_computation(outputs: &[Value], reference: &[Value]) -> MetricComputation {
    let output_type = OutputType::BoundingBoxes;
    let predictions = match parse::parse_boxes(outputs, "output", false) {
        Ok(predictions) => predictions,
        Err(reason) => return fail_all(output_type, &reason),
    };
    let truth = match parse::parse_boxes(reference, "reference_outputs", true) {
        Ok(truth) => truth,
        Err(reason) => return fail_all(output_type, &reason),
    };
    if predictions.len() != truth.len() {
        return fail_all(
            output_type,
            &format!(
                "output has {} entries but reference_outputs has {}; one box array per entry is \
                 required",
                predictions.len(),
                truth.len()
            ),
        );
    }
    let mut computation = MetricComputation::default();
    match detection::mean_average_precision(&predictions, &truth) {
        Ok(value) => {
            computation.metrics.insert("ml.map".to_owned(), value);
        }
        Err(reason) => {
            computation.errors.insert("ml.map".to_owned(), reason);
        }
    }
    match detection::mean_localization_iou(&predictions, &truth) {
        Ok(value) => {
            computation.metrics.insert("ml.iou".to_owned(), value);
        }
        Err(reason) => {
            computation.errors.insert("ml.iou".to_owned(), reason);
        }
    }
    computation
}

fn segmentation_computation(outputs: &[Value], reference: &[Value]) -> MetricComputation {
    let output_type = OutputType::SegmentationMasks;
    let predictions = match parse::parse_masks(outputs, "output") {
        Ok(predictions) => predictions,
        Err(reason) => return fail_all(output_type, &reason),
    };
    let truth = match parse::parse_masks(reference, "reference_outputs") {
        Ok(truth) => truth,
        Err(reason) => return fail_all(output_type, &reason),
    };
    match segmentation::mean_mask_iou(&predictions, &truth) {
        Ok(value) => MetricComputation {
            metrics: HashMap::from([("ml.iou".to_owned(), value)]),
            errors: HashMap::new(),
        },
        Err(reason) => fail_all(output_type, &reason),
    }
}

// ---------------------------------------------------------------------------
// Unit tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use base64::Engine as _;
    use serde_json::json;

    fn label(name: &str, confidence: f64) -> Value {
        json!({ "label": name, "confidence": confidence })
    }

    fn reference_label(name: &str) -> Value {
        json!({ "label": name, "confidence": 1.0 })
    }

    fn classification(outputs: &[Value], reference: &[Value]) -> MetricComputation {
        compute(outputs, reference, OutputType::ClassificationLabels)
    }

    fn box_value(label: &str, confidence: f64, x: f64, y: f64, w: f64, h: f64) -> Value {
        json!({
            "label": label,
            "confidence": confidence,
            "x": x,
            "y": y,
            "w": w,
            "h": h
        })
    }

    /// Encode a grayscale 8-bit PNG from raw pixel bytes, base64-encoded.
    fn png_mask(width: u32, height: u32, pixels: &[u8]) -> String {
        let mut bytes = Vec::new();
        {
            let mut encoder = png::Encoder::new(&mut bytes, width, height);
            encoder.set_color(png::ColorType::Grayscale);
            encoder.set_depth(png::BitDepth::Eight);
            let mut writer = encoder.write_header().unwrap();
            writer.write_image_data(pixels).unwrap();
        }
        base64::engine::general_purpose::STANDARD.encode(bytes)
    }

    /// Verifies: SRS-FUNC-017
    #[test]
    fn classification_all_correct_returns_accuracy_and_macro_metrics_one() {
        let outputs = vec![label("cat", 0.99), label("dog", 0.9), label("bird", 0.8)];
        let reference =
            vec![reference_label("cat"), reference_label("dog"), reference_label("bird")];
        let result = classification(&outputs, &reference);
        assert!((result.metrics["ml.accuracy"] - 1.0).abs() < f64::EPSILON);
        assert!((result.metrics["ml.precision"] - 1.0).abs() < f64::EPSILON);
        assert!((result.metrics["ml.recall"] - 1.0).abs() < f64::EPSILON);
        assert!((result.metrics["ml.f1_score"] - 1.0).abs() < f64::EPSILON);
        assert!(result.errors.is_empty());
    }

    /// Verifies: SRS-FUNC-017
    #[test]
    fn classification_all_wrong_returns_zero_metrics() {
        let outputs = vec![label("dog", 0.9), label("bird", 0.9), label("cat", 0.9)];
        let reference =
            vec![reference_label("cat"), reference_label("dog"), reference_label("bird")];
        let result = classification(&outputs, &reference);
        assert!((result.metrics["ml.accuracy"] - 0.0).abs() < f64::EPSILON);
        assert!((result.metrics["ml.precision"] - 0.0).abs() < f64::EPSILON);
        assert!((result.metrics["ml.recall"] - 0.0).abs() < f64::EPSILON);
        assert!((result.metrics["ml.f1_score"] - 0.0).abs() < f64::EPSILON);
    }

    /// Verifies: SRS-FUNC-017
    #[test]
    fn classification_macro_metrics_use_confusion_matrix_not_accuracy() {
        // Majority class `a` correct 3/3, minority class `b` never predicted:
        //   class a: tp=3 fp=1 fn=0 → precision 3/4, recall 1,     f1 6/7
        //   class b: tp=0 fp=0 fn=1 → precision 0,   recall 0,     f1 0
        // accuracy = 3/4; macro precision = 3/8, recall = 1/2,
        // macro F1 = 3/7 — far below accuracy.
        let outputs = vec![label("a", 0.9), label("a", 0.9), label("a", 0.9), label("a", 0.9)];
        let reference = vec![
            reference_label("a"),
            reference_label("a"),
            reference_label("a"),
            reference_label("b"),
        ];
        let result = classification(&outputs, &reference);
        assert!((result.metrics["ml.accuracy"] - 0.75).abs() < f64::EPSILON);
        assert!((result.metrics["ml.precision"] - 0.375).abs() < f64::EPSILON);
        assert!((result.metrics["ml.recall"] - 0.5).abs() < f64::EPSILON);
        assert!((result.metrics["ml.f1_score"] - 3.0 / 7.0).abs() < 1e-12);
        assert!(result.metrics["ml.f1_score"] < result.metrics["ml.accuracy"]);
    }

    /// Verifies: SRS-FUNC-017
    #[test]
    fn classification_three_class_macro_metrics() {
        // Pairs (pred, true): (a,a) (b,a) (b,b) (c,b) (c,c) (c,c)
        //   class a: tp=1 fp=0 fn=1 → precision 1,   recall 1/2, f1 2/3
        //   class b: tp=1 fp=1 fn=1 → precision 1/2, recall 1/2, f1 1/2
        //   class c: tp=2 fp=1 fn=0 → precision 2/3, recall 1,   f1 4/5
        // accuracy = 4/6; macro precision = 13/18, recall = 2/3,
        // macro F1 = 59/90.
        let outputs = vec![
            label("a", 0.9),
            label("b", 0.9),
            label("b", 0.9),
            label("c", 0.9),
            label("c", 0.9),
            label("c", 0.9),
        ];
        let reference = vec![
            reference_label("a"),
            reference_label("a"),
            reference_label("b"),
            reference_label("b"),
            reference_label("c"),
            reference_label("c"),
        ];
        let result = classification(&outputs, &reference);
        assert!((result.metrics["ml.accuracy"] - 4.0 / 6.0).abs() < 1e-12);
        assert!((result.metrics["ml.precision"] - 13.0 / 18.0).abs() < 1e-12);
        assert!((result.metrics["ml.recall"] - 2.0 / 3.0).abs() < 1e-12);
        assert!((result.metrics["ml.f1_score"] - 59.0 / 90.0).abs() < 1e-12);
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
            outputs.push(label("a", 0.9));
            reference.push(reference_label("a"));
        }
        for _ in 0..2 {
            outputs.push(label("a", 0.9));
            reference.push(reference_label("b"));
        }
        for _ in 0..6 {
            outputs.push(label("b", 0.9));
            reference.push(reference_label("a"));
        }
        for _ in 0..21 {
            outputs.push(label("b", 0.9));
            reference.push(reference_label("b"));
        }
        let result = classification(&outputs, &reference);
        assert_eq!(result.metrics["ml.accuracy"], 0.84);
        assert_eq!(result.metrics["ml.f1_score"], 0.84);
    }

    /// Verifies: SRS-FUNC-017
    #[test]
    fn classification_missing_prediction_counts_as_wrong() {
        // Reference has two samples, output only one: the missing prediction
        // is wrong, not skipped.
        let outputs = vec![label("a", 0.9)];
        let reference = vec![reference_label("a"), reference_label("b")];
        let result = classification(&outputs, &reference);
        assert!(result.metrics.contains_key("ml.accuracy"));
        assert!((result.metrics["ml.accuracy"] - 0.5).abs() < f64::EPSILON);
        assert!((result.metrics["ml.precision"] - 0.5).abs() < f64::EPSILON);
        assert!((result.metrics["ml.recall"] - 0.5).abs() < f64::EPSILON);
        assert!((result.metrics["ml.f1_score"] - 0.5).abs() < f64::EPSILON);
    }

    /// Verifies: SRS-FUNC-017
    #[test]
    fn classification_without_confidence_in_reference_uses_label_only() {
        let outputs = vec![label("cat", 0.6)];
        let reference = vec![json!({ "label": "cat" })];
        let result = classification(&outputs, &reference);
        assert!((result.metrics["ml.accuracy"] - 1.0).abs() < f64::EPSILON);
    }

    /// Verifies: SRS-REL-002, SRS-FUNC-017
    #[test]
    fn classification_unparseable_output_shape_fails_with_a_clear_reason() {
        // The old class-index form is not a classification_labels entry.
        let outputs = vec![json!(0)];
        let reference = vec![reference_label("cat")];
        let result = classification(&outputs, &reference);
        assert!(result.metrics.is_empty());
        let reason = &result.errors["ml.accuracy"];
        assert!(reason.contains("output[0]"), "{reason}");
        assert!(reason.contains("classification_labels") || reason.contains("label"), "{reason}");
        for metric in ["ml.accuracy", "ml.f1_score", "ml.precision", "ml.recall"] {
            assert_eq!(result.errors[metric], *reason, "{metric} carries the same reason");
        }

        // Missing confidence and wrong label type are also parse failures.
        for output in [
            json!({ "label": "cat" }),
            json!({ "label": 3, "confidence": 0.9 }),
            json!({ "label": "cat", "confidence": "high" }),
            json!(null),
        ] {
            let result = classification(&[output], &reference);
            assert!(result.metrics.is_empty());
            assert!(result.errors.contains_key("ml.accuracy"));
        }
    }

    /// Verifies: SRS-FUNC-017, SRS-REL-002
    #[test]
    fn classification_unparseable_reference_fails_with_a_clear_reason() {
        let outputs = vec![label("cat", 0.9)];
        for reference in [vec![json!(0)], vec![json!({ "label": "cat", "confidence": "high" })]] {
            let result = classification(&outputs, &reference);
            assert!(result.metrics.is_empty());
            let reason = &result.errors["ml.accuracy"];
            assert!(reason.contains("reference_outputs[0]"), "{reason}");
        }
    }

    /// Verifies: SRS-FUNC-017, SRS-REL-002
    #[test]
    fn classification_extra_predictions_fail_with_a_clear_reason() {
        let outputs = vec![label("a", 0.9), label("b", 0.9)];
        let reference = vec![reference_label("a")];
        let result = classification(&outputs, &reference);
        assert!(result.metrics.is_empty());
        assert!(result.errors["ml.accuracy"].contains("extra predictions"));
    }

    /// Verifies: SRS-FUNC-017
    #[test]
    fn regression_mse_mae_and_r2_computation() {
        // predictions: [1.5, 2.5, 2.5], truth: [1, 2, 3]
        // MSE = (0.25 + 0.25 + 0.25) / 3 = 0.25
        // MAE = (0.5 + 0.5 + 0.5) / 3 = 0.5
        // SS_res = 0.75; mean truth = 2; SS_tot = 1 + 0 + 1 = 2
        // R² = 1 - 0.75 / 2 = 0.625
        let outputs = vec![json!(1.5), json!(2.5), json!(2.5)];
        let reference = vec![json!(1.0), json!(2.0), json!(3.0)];
        let result = compute(&outputs, &reference, OutputType::RegressionValues);
        assert!((result.metrics["ml.mse"] - 0.25).abs() < 1e-12);
        assert!((result.metrics["ml.mae"] - 0.5).abs() < 1e-12);
        assert!((result.metrics["ml.r2"] - 0.625).abs() < 1e-12);
        assert!(result.errors.is_empty());
    }

    /// Verifies: SRS-FUNC-017
    #[test]
    fn regression_perfect_predictions_zero_error_and_r2_one() {
        let outputs = vec![json!(1.5), json!(2.5), json!(3.5)];
        let reference = vec![json!(1.5), json!(2.5), json!(3.5)];
        let result = compute(&outputs, &reference, OutputType::RegressionValues);
        assert!(result.metrics["ml.mse"].abs() < f64::EPSILON);
        assert!(result.metrics["ml.mae"].abs() < f64::EPSILON);
        assert!((result.metrics["ml.r2"] - 1.0).abs() < f64::EPSILON);
    }

    /// Verifies: SRS-FUNC-017
    #[test]
    fn regression_constant_reference_defines_r2() {
        // SS_tot is 0 when every reference value is equal: R² is 1.0 for a
        // perfect prediction and 0.0 otherwise.
        let perfect = compute(
            &[json!(3.0), json!(3.0)],
            &[json!(3.0), json!(3.0)],
            OutputType::RegressionValues,
        );
        assert!((perfect.metrics["ml.r2"] - 1.0).abs() < f64::EPSILON);
        let wrong = compute(
            &[json!(2.0), json!(4.0)],
            &[json!(3.0), json!(3.0)],
            OutputType::RegressionValues,
        );
        assert!((wrong.metrics["ml.mse"] - 1.0).abs() < f64::EPSILON);
        assert!((wrong.metrics["ml.mae"] - 1.0).abs() < f64::EPSILON);
        assert!((wrong.metrics["ml.r2"] - 0.0).abs() < f64::EPSILON);
    }

    /// Verifies: SRS-FUNC-017, SRS-REL-002
    #[test]
    fn regression_unparseable_or_missing_value_fails_with_a_clear_reason() {
        for (outputs, reference) in [
            (vec![json!(2.0), json!(null)], vec![json!(3.0), json!(3.0)]),
            (vec![json!(2.0)], vec![json!("x")]),
            (vec![json!(2.0)], vec![json!(3.0), json!(3.0)]),
        ] {
            let result = compute(&outputs, &reference, OutputType::RegressionValues);
            assert!(result.metrics.is_empty());
            for metric in ["ml.mse", "ml.mae", "ml.r2"] {
                assert!(result.errors.contains_key(metric), "{metric} has a reason");
            }
        }
        let bad_shape = compute(&[json!([1.0])], &[json!(3.0)], OutputType::RegressionValues);
        let reason = &bad_shape.errors["ml.mse"];
        assert!(reason.contains("output[0]"), "{reason}");
        assert!(reason.contains("expected number"), "{reason}");
    }

    /// Verifies: SRS-FUNC-017
    #[test]
    fn timeseries_mse_mae_and_mape_from_arrays_of_arrays() {
        // predictions: [[1.0, 2.0], [3.0]], truth: [[1.5, 2.0], [2.0]]
        // errors: -0.5, 0.0, 1.0
        // MSE = (0.25 + 0 + 1) / 3 = 1.25 / 3
        // MAE = (0.5 + 0 + 1) / 3 = 0.5
        // MAPE = (|0.5/1.5| + 0 + |1/2|) / 3 = (1/3 + 1/2) / 3 = 5/18
        let outputs = vec![json!([1.0, 2.0]), json!([3.0])];
        let reference = vec![json!([1.5, 2.0]), json!([2.0])];
        let result = compute(&outputs, &reference, OutputType::TimeseriesPredictions);
        assert!((result.metrics["ml.mse"] - 1.25 / 3.0).abs() < 1e-12);
        assert!((result.metrics["ml.mae"] - 0.5).abs() < 1e-12);
        assert!((result.metrics["ml.mape"] - 5.0 / 18.0).abs() < 1e-12);
        assert!(result.errors.is_empty());
    }

    /// Verifies: SRS-FUNC-017
    #[test]
    fn timeseries_perfect_predictions_are_zero() {
        let outputs = vec![json!([1.0, 2.0]), json!([3.0])];
        let reference = vec![json!([1.0, 2.0]), json!([3.0])];
        let result = compute(&outputs, &reference, OutputType::TimeseriesPredictions);
        assert!(result.metrics["ml.mse"].abs() < f64::EPSILON);
        assert!(result.metrics["ml.mae"].abs() < f64::EPSILON);
        assert!(result.metrics["ml.mape"].abs() < f64::EPSILON);
    }

    /// Verifies: SRS-FUNC-017, SRS-REL-002
    #[test]
    fn timeseries_zero_reference_makes_only_mape_unavailable() {
        let outputs = vec![json!([1.0])];
        let reference = vec![json!([0.0])];
        let result = compute(&outputs, &reference, OutputType::TimeseriesPredictions);
        assert!((result.metrics["ml.mse"] - 1.0).abs() < f64::EPSILON);
        assert!((result.metrics["ml.mae"] - 1.0).abs() < f64::EPSILON);
        assert!(!result.metrics.contains_key("ml.mape"));
        assert!(result.errors["ml.mape"].contains('0'), "{:?}", result.errors);
    }

    /// Verifies: SRS-FUNC-017, SRS-REL-002
    #[test]
    fn timeseries_unparseable_shape_or_length_mismatch_fails() {
        // A number is not an array of numbers (arrays of arrays on the wire).
        let result = compute(&[json!(1.0)], &[json!([1.0])], OutputType::TimeseriesPredictions);
        assert!(result.metrics.is_empty());
        let reason = &result.errors["ml.mse"];
        assert!(reason.contains("output[0]"), "{reason}");
        assert!(reason.contains("array of numbers"), "{reason}");

        // A non-numeric element inside the array.
        let result =
            compute(&[json!([1.0, "x"])], &[json!([1.0, 2.0])], OutputType::TimeseriesPredictions);
        assert!(result.metrics.is_empty());
        assert!(result.errors["ml.mae"].contains("output[0][1]"));

        // Different sequence lengths.
        let result =
            compute(&[json!([1.0])], &[json!([1.0, 2.0])], OutputType::TimeseriesPredictions);
        assert!(result.metrics.is_empty());
        assert!(result.errors["ml.mse"].contains("same length"));
    }

    /// Verifies: SRS-FUNC-017
    #[test]
    fn object_detection_perfect_detection_has_map_and_iou_one() {
        let outputs = vec![json!([box_value("car", 0.9, 0.0, 0.0, 10.0, 10.0)])];
        let reference = vec![json!([box_value("car", 1.0, 0.0, 0.0, 10.0, 10.0)])];
        let result = compute(&outputs, &reference, OutputType::BoundingBoxes);
        assert!((result.metrics["ml.map"] - 1.0).abs() < f64::EPSILON);
        assert!((result.metrics["ml.iou"] - 1.0).abs() < f64::EPSILON);
        assert!(result.errors.is_empty());
    }

    /// Verifies: SRS-FUNC-017
    #[test]
    fn object_detection_iou_below_threshold_is_a_miss() {
        // GT (0,0,10,10) area 100; prediction (5,0,10,10) area 100:
        // intersection 5*10 = 50, union 150 → IoU 1/3 < 0.5: no TP, AP 0,
        // mean IoU 1/3.
        let outputs = vec![json!([box_value("car", 0.9, 5.0, 0.0, 10.0, 10.0)])];
        let reference = vec![json!([box_value("car", 1.0, 0.0, 0.0, 10.0, 10.0)])];
        let result = compute(&outputs, &reference, OutputType::BoundingBoxes);
        assert!(result.metrics["ml.map"].abs() < f64::EPSILON);
        assert!((result.metrics["ml.iou"] - 1.0 / 3.0).abs() < 1e-12);
    }

    /// Verifies: SRS-FUNC-017
    #[test]
    fn object_detection_map_uses_all_point_precision_envelope() {
        // One GT box; a high-confidence false positive (far away) ranks above
        // the exact match. Detections: FP (precision 0, recall 0), TP
        // (precision 1/2, recall 1). The precision envelope is 1/2 at both
        // points, so AP = 1/2.
        let outputs = vec![json!([
            box_value("car", 0.95, 100.0, 100.0, 10.0, 10.0),
            box_value("car", 0.8, 0.0, 0.0, 10.0, 10.0),
        ])];
        let reference = vec![json!([box_value("car", 1.0, 0.0, 0.0, 10.0, 10.0)])];
        let result = compute(&outputs, &reference, OutputType::BoundingBoxes);
        assert!((result.metrics["ml.map"] - 0.5).abs() < 1e-12);
        // Mean localisation IoU takes the best same-label prediction: 1.0.
        assert!((result.metrics["ml.iou"] - 1.0).abs() < f64::EPSILON);
    }

    /// Verifies: SRS-FUNC-017
    #[test]
    fn object_detection_map_averages_over_reference_classes() {
        // Two reference classes; only `car` is predicted correctly, so
        // mAP = (1 + 0) / 2, and mean IoU = (1 + 0) / 2.
        let outputs = vec![json!([box_value("car", 0.9, 0.0, 0.0, 10.0, 10.0)])];
        let reference = vec![json!([
            box_value("car", 1.0, 0.0, 0.0, 10.0, 10.0),
            box_value("person", 1.0, 20.0, 20.0, 5.0, 5.0),
        ])];
        let result = compute(&outputs, &reference, OutputType::BoundingBoxes);
        assert!((result.metrics["ml.map"] - 0.5).abs() < 1e-12);
        assert!((result.metrics["ml.iou"] - 0.5).abs() < 1e-12);
    }

    /// Verifies: SRS-FUNC-017, SRS-REL-002
    #[test]
    fn object_detection_unparseable_shape_or_empty_reference_fails() {
        let good_ref = vec![json!([box_value("car", 1.0, 0.0, 0.0, 10.0, 10.0)])];
        // Entry is not an array of boxes.
        let result = compute(&[json!(0)], &good_ref, OutputType::BoundingBoxes);
        assert!(result.metrics.is_empty());
        assert!(result.errors["ml.map"].contains("output[0]"));
        // Box without a finite coordinate.
        let missing_w = json!([{
            "label": "car", "confidence": 0.9, "x": 0.0, "y": 0.0, "w": "wide", "h": 10.0
        }]);
        let result = compute(&[missing_w], &good_ref, OutputType::BoundingBoxes);
        assert!(result.metrics.is_empty());
        assert!(result.errors["ml.map"].contains("output[0][0]"));
        // Negative width.
        let negative = vec![json!([box_value("car", 0.9, 0.0, 0.0, -1.0, 10.0)])];
        let result = compute(&negative, &good_ref, OutputType::BoundingBoxes);
        assert!(result.metrics.is_empty());
        assert!(result.errors["ml.map"].contains("negative"));
        // Reference with no boxes at all: mAP and mean IoU are undefined.
        let result =
            compute(&[json!([]), json!([])], &[json!([]), json!([])], OutputType::BoundingBoxes);
        assert!(result.metrics.is_empty());
        assert!(result.errors["ml.map"].contains("no bounding boxes"));
    }

    /// Verifies: SRS-FUNC-017
    #[test]
    fn pixel_segmentation_identical_masks_have_iou_one() {
        let mask = png_mask(2, 2, &[0, 255, 255, 0]);
        let result = compute(&[json!(mask)], &[json!(mask)], OutputType::SegmentationMasks);
        assert!((result.metrics["ml.iou"] - 1.0).abs() < f64::EPSILON);
        assert!(result.errors.is_empty());
    }

    /// Verifies: SRS-FUNC-017
    #[test]
    fn pixel_segmentation_iou_hand_computed() {
        // 2x2 binary masks: reference foreground at top-left and top-right,
        // output foreground at top-left and bottom-left.
        // Foreground intersection = 1 pixel, union = 3 pixels → IoU 1/3.
        let output = png_mask(2, 2, &[255, 0, 255, 0]);
        let reference = png_mask(2, 2, &[255, 255, 0, 0]);
        let result = compute(&[json!(output)], &[json!(reference)], OutputType::SegmentationMasks);
        assert!((result.metrics["ml.iou"] - 1.0 / 3.0).abs() < 1e-12);
    }

    /// Verifies: SRS-FUNC-017
    #[test]
    fn pixel_segmentation_iou_is_mean_over_masks() {
        // Mask 1 identical (IoU 1), mask 2 disjoint foreground (IoU 0).
        let identical = png_mask(2, 2, &[255, 255, 0, 0]);
        let reference_two = png_mask(2, 2, &[255, 0, 0, 0]);
        let output_two = png_mask(2, 2, &[0, 255, 0, 0]);
        let result = compute(
            &[json!(identical), json!(output_two)],
            &[json!(identical), json!(reference_two)],
            OutputType::SegmentationMasks,
        );
        assert!((result.metrics["ml.iou"] - 0.5).abs() < 1e-12);
    }

    /// Verifies: SRS-FUNC-017, SRS-REL-002
    #[test]
    fn pixel_segmentation_unparseable_or_mismatched_masks_fail() {
        let mask = png_mask(2, 2, &[255, 0, 0, 0]);
        for bad in [
            json!(42),
            json!("not base64!"),
            json!(base64::engine::general_purpose::STANDARD.encode(b"not a png")),
        ] {
            let result = compute(&[bad], &[json!(mask)], OutputType::SegmentationMasks);
            assert!(result.metrics.is_empty());
            let reason = &result.errors["ml.iou"];
            assert!(reason.contains("output[0]"), "{reason}");
        }
        // Different dimensions.
        let different = png_mask(1, 1, &[255]);
        let result = compute(&[json!(different)], &[json!(mask)], OutputType::SegmentationMasks);
        assert!(result.metrics.is_empty());
        assert!(result.errors["ml.iou"].contains("dimensions"));
        // Different number of masks.
        let result =
            compute(&[json!(mask), json!(mask)], &[json!(mask)], OutputType::SegmentationMasks);
        assert!(result.metrics.is_empty());
        assert!(result.errors["ml.iou"].contains("mask(s)"));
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
    fn empty_outputs_or_reference_fail_with_a_reason() {
        let result = compute(&[], &[], OutputType::ClassificationLabels);
        assert!(result.metrics.is_empty());
        assert!(result.errors["ml.accuracy"].contains("outputs is empty"));
        let result = compute(&[label("a", 0.9)], &[], OutputType::ClassificationLabels);
        assert!(result.metrics.is_empty());
        assert!(result.errors["ml.accuracy"].contains("reference_outputs is empty"));
        // Every output type reports the same reason for all of its metrics.
        let result = compute(&[], &[json!(1.0)], OutputType::RegressionValues);
        for metric in metrics_for_output_type(OutputType::RegressionValues) {
            assert!(result.errors.contains_key(*metric));
        }
    }
}
