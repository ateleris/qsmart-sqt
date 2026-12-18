// SPDX-FileCopyrightText: 2026 Ateleris GmbH
// SPDX-License-Identifier: ESA-PL-permissive-2.4

//! Object-detection metrics (`ml.map` and `ml.iou`, SRS-FUNC-017).
//!
//! `ml.map` is the mean average precision at `IoU` 0.5 over the labels that
//! occur in the reference boxes. Detections of a label are ordered by
//! confidence descending and matched greedily (highest `IoU` first) to the
//! still-unmatched reference boxes of the same label and image; a match needs
//! an `IoU` of at least 0.5. Average precision is the area under the all-point
//! interpolated precision-recall envelope (VOC2010+/COCO style): the
//! precision at each recall point is the maximum precision at that recall or
//! higher.
//!
//! `ml.iou` is the mean localisation `IoU`: for every reference box, the highest
//! `IoU` with a prediction of the same label in the same image (0 when there is
//! none), averaged over the reference boxes.

use std::collections::BTreeSet;

use super::parse::BoundingBox;

/// `IoU` threshold of a true-positive match and of `ml.map`.
pub(crate) const IOU_THRESHOLD: f64 = 0.5;

/// Intersection over union of two `x, y, w, h` boxes.
pub(crate) fn box_iou(a: &BoundingBox, b: &BoundingBox) -> f64 {
    let a_area = a.w * a.h;
    let b_area = b.w * b.h;
    let left = a.x.max(b.x);
    let top = a.y.max(b.y);
    let right = (a.x + a.w).min(b.x + b.w);
    let bottom = (a.y + a.h).min(b.y + b.h);
    let intersection = (right - left).max(0.0) * (bottom - top).max(0.0);
    let union = a_area + b_area - intersection;
    if union > 0.0 { intersection / union } else { 0.0 }
}

/// Mean average precision at `IoU` 0.5 over the reference boxes.
///
/// Returns an error when the reference has no boxes at all: mAP would be
/// undefined (never a vacuous 1.0, SRS-REL-001).
#[expect(
    clippy::cast_precision_loss,
    reason = "detection and class counts are far below 2^52 and convert exactly"
)]
pub(crate) fn mean_average_precision(
    outputs: &[Vec<BoundingBox>],
    reference: &[Vec<BoundingBox>],
) -> Result<f64, String> {
    let classes: BTreeSet<&str> =
        reference.iter().flat_map(|image| image.iter().map(|b| b.label.as_str())).collect();
    if classes.is_empty() {
        return Err("reference_outputs contains no bounding boxes, so mAP is undefined".to_owned());
    }

    let mut sum = 0.0;
    for class in &classes {
        let ground_truths = references_of(reference, class);
        let mut detections: Vec<(usize, &BoundingBox)> = outputs
            .iter()
            .enumerate()
            .flat_map(|(image_index, boxes)| {
                boxes.iter().filter(move |b| b.label == *class).map(move |b| (image_index, b))
            })
            .collect();
        // Stable sort: equal confidences keep the reference order, so the
        // computation is reproducible.
        detections.sort_by(|a, b| b.1.confidence.total_cmp(&a.1.confidence));

        let mut matched: Vec<Vec<bool>> =
            reference.iter().map(|image| vec![false; image.len()]).collect();
        let mut true_positives = 0usize;
        let mut false_positives = 0usize;
        let mut precisions = Vec::with_capacity(detections.len());
        let mut recalls = Vec::with_capacity(detections.len());
        for (image_index, detection) in detections {
            let mut best: Option<(usize, f64)> = None;
            for (gt_index, candidate) in reference[image_index].iter().enumerate() {
                if matched[image_index][gt_index] || candidate.label != *class {
                    continue;
                }
                let iou = box_iou(detection, candidate);
                if best.is_none_or(|(_, best_iou)| iou > best_iou) {
                    best = Some((gt_index, iou));
                }
            }
            if let Some((gt_index, iou)) = best
                && iou >= IOU_THRESHOLD
            {
                matched[image_index][gt_index] = true;
                true_positives += 1;
            } else {
                false_positives += 1;
            }
            let counts =
                (true_positives as f64, false_positives as f64, ground_truths.len() as f64);
            precisions.push(counts.0 / (counts.0 + counts.1));
            recalls.push(counts.0 / counts.2);
        }
        sum += average_precision(&precisions, &recalls);
    }
    let count = classes.len() as f64;
    Ok(sum / count)
}

/// Reference boxes of `class`, per image.
fn references_of<'a>(reference: &'a [Vec<BoundingBox>], class: &str) -> Vec<&'a BoundingBox> {
    reference.iter().flat_map(|image| image.iter().filter(move |b| b.label == class)).collect()
}

/// Area under the all-point interpolated precision-recall envelope.
fn average_precision(precisions: &[f64], recalls: &[f64]) -> f64 {
    if precisions.is_empty() {
        return 0.0;
    }
    // Replace each precision with the maximum precision at that recall or
    // higher (the precision envelope).
    let mut envelope = precisions.to_vec();
    for i in (0..envelope.len().saturating_sub(1)).rev() {
        if envelope[i + 1] > envelope[i] {
            envelope[i] = envelope[i + 1];
        }
    }
    let mut ap = 0.0;
    let mut previous_recall = 0.0;
    for (recall, &precision) in recalls.iter().zip(&envelope) {
        if *recall > previous_recall {
            ap += (*recall - previous_recall) * precision;
            previous_recall = *recall;
        }
    }
    ap
}

/// Mean localisation `IoU` over the reference boxes.
///
/// Returns an error when the reference has no boxes: the mean would be
/// undefined (never a vacuous 1.0, SRS-REL-001).
#[expect(clippy::cast_precision_loss, reason = "box counts are far below 2^52 and convert exactly")]
pub(crate) fn mean_localization_iou(
    outputs: &[Vec<BoundingBox>],
    reference: &[Vec<BoundingBox>],
) -> Result<f64, String> {
    let mut sum = 0.0;
    let mut count = 0usize;
    for (image_index, reference_boxes) in reference.iter().enumerate() {
        let predictions: &[BoundingBox] = match outputs.get(image_index) {
            Some(boxes) => boxes.as_slice(),
            None => &[],
        };
        for reference_box in reference_boxes {
            let best = predictions
                .iter()
                .filter(|prediction| prediction.label == reference_box.label)
                .map(|prediction| box_iou(reference_box, prediction))
                .fold(0.0, f64::max);
            sum += best;
            count += 1;
        }
    }
    if count == 0 {
        Err("reference_outputs contains no bounding boxes, so mean `IoU` is undefined".to_owned())
    } else {
        Ok(sum / count as f64)
    }
}
