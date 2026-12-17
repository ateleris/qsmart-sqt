// SPDX-FileCopyrightText: 2026 Ateleris GmbH
// SPDX-License-Identifier: ESA-PL-permissive-2.4

//! Client-side ML metrics: accuracy and macro-averaged F1, precision and recall
//! over the per-class confusion matrix (SRS-FUNC-017), and the output-precision
//! comparison against reference values (SRS-FUNC-016), computed from the outputs
//! a Runner returns.

pub use compute::AccuracyMetrics;
/// The metric computations.
pub mod compute;
