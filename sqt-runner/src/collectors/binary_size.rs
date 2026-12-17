// SPDX-FileCopyrightText: 2026 Ateleris GmbH
// SPDX-License-Identifier: ESA-PL-permissive-2.4

//! `binary.size_kb`: size of the binary on disk.

use anyhow::Result;

use crate::{
    collectors::{Collected, Collector, CollectorContext, FailureMode, Need, Scope},
    tools::binary_size as binary_size_tool,
};

/// Measures the size of the binary file on disk (no container needed).
pub struct BinarySize;

impl Collector for BinarySize {
    fn name(&self) -> &'static str {
        "binary_size"
    }

    fn scope(&self) -> Scope {
        Scope::Always
    }

    fn needs(&self) -> &'static [Need] {
        &[]
    }

    fn failure(&self) -> FailureMode {
        FailureMode::NullMetric { what: "binary_size failed" }
    }

    fn collect(&self, ctx: &CollectorContext<'_>) -> Result<Collected> {
        tracing::info!(binary = %ctx.binary_config.path, "collecting binary size");
        let size_kb = binary_size_tool::collect(&ctx.binary_config.path)?;
        tracing::info!(size_kb, "binary_size complete");
        Ok(Collected::new().float("binary.size_kb", Some(size_kb)))
    }
}
