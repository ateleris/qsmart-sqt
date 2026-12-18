// SPDX-FileCopyrightText: 2026 Ateleris GmbH
// SPDX-License-Identifier: ESA-PL-permissive-2.4

//! Client-side ML metrics computed from the outputs a Runner returns:
//! classification (accuracy and macro-averaged F1, precision and recall),
//! object detection (mAP at `IoU` 0.5 and mean localisation `IoU`), regression
//! (MSE, MAE, R²), time-series forecasting (MSE, MAE, MAPE) and pixel
//! segmentation (mean mask `IoU`) — SRS-FUNC-017 — plus the output-precision
//! comparison against reference values (SRS-FUNC-016).
//!
//! The metrics are keyed on the contract's `output.type` (#151); the per-entry
//! shapes of contract 3.0 are parsed strictly and a shape that does not parse
//! fails the `ml.*` constraints with an explanation (SRS-REL-002).

mod detection;
mod parse;
mod segmentation;

/// The metric computations.
pub mod compute;

pub use compute::{AccuracyMetrics, MetricComputation, compute, precision_compare};
pub use parse::{validate_outputs, validate_reference_outputs};
