// SPDX-FileCopyrightText: 2026 Ateleris GmbH
// SPDX-License-Identifier: ESA-PL-permissive-2.4

//! Pixel-segmentation metric (`ml.iou`, SRS-FUNC-017; #151).
//!
//! The approved ADD lists no metric for `pixel_segmentation`. This module
//! defines `ml.iou` as the mean mask `IoU`: for each mask pair, the mean `IoU`
//! over the non-background pixel labels (a label is the pixel's RGBA value;
//! a black pixel — zero red, green and blue — or a fully transparent pixel is
//! background) of the reference or the output, averaged over the masks of the
//! batch.

use std::collections::BTreeMap;

use super::parse::Mask;

/// Whether a pixel is background: zero red, green and blue (grayscale 0
/// decodes to opaque black `[0, 0, 0, 255]`), or fully transparent
/// (`[0, 0, 0, 0]` and any other alpha-0 pixel).
fn is_background(pixel: [u8; 4]) -> bool {
    pixel[3] == 0 || (pixel[0] == 0 && pixel[1] == 0 && pixel[2] == 0)
}

/// Mean class-wise `IoU` over the mask pairs of the batch.
///
/// Returns an error when the masks differ in number or dimensions: comparing
/// masks of different sizes cannot yield a pixel `IoU`.
#[expect(
    clippy::cast_precision_loss,
    reason = "mask counts are far below 2^52 and convert exactly"
)]
pub(crate) fn mean_mask_iou(outputs: &[Mask], reference: &[Mask]) -> Result<f64, String> {
    if outputs.len() != reference.len() {
        return Err(format!(
            "output has {} mask(s) but reference_outputs has {}; one mask per entry is required",
            outputs.len(),
            reference.len()
        ));
    }
    if reference.is_empty() {
        return Err("no segmentation masks to compare".to_owned());
    }
    let mut sum = 0.0;
    for (index, (output, reference)) in outputs.iter().zip(reference).enumerate() {
        if output.width != reference.width || output.height != reference.height {
            return Err(format!(
                "output[{index}] mask is {}x{} but reference_outputs[{index}] is {}x{}; masks \
                 must have the same dimensions",
                output.width, output.height, reference.width, reference.height
            ));
        }
        sum += mask_iou(output, reference);
    }
    let count = reference.len() as f64;
    Ok(sum / count)
}

/// Class-wise mean `IoU` of one mask pair over non-background labels.
#[expect(
    clippy::cast_precision_loss,
    reason = "pixel and label counts are far below 2^52 and convert exactly"
)]
fn mask_iou(output: &Mask, reference: &Mask) -> f64 {
    // label -> (intersection, union) in pixels.
    let mut counts: BTreeMap<[u8; 4], (u64, u64)> = BTreeMap::new();
    for (predicted, truth) in output.pixels.iter().zip(&reference.pixels) {
        if predicted == truth {
            if !is_background(*predicted) {
                let entry = counts.entry(*predicted).or_insert((0, 0));
                entry.0 += 1;
                entry.1 += 1;
            }
        } else {
            if !is_background(*predicted) {
                counts.entry(*predicted).or_insert((0, 0)).1 += 1;
            }
            if !is_background(*truth) {
                counts.entry(*truth).or_insert((0, 0)).1 += 1;
            }
        }
    }
    if counts.is_empty() {
        // Both masks are entirely background: identical empty masks.
        return 1.0;
    }
    let mut sum = 0.0;
    for (intersection, union) in counts.values() {
        sum += *intersection as f64 / *union as f64;
    }
    let count = counts.len() as f64;
    sum / count
}
