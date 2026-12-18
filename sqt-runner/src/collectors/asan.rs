// SPDX-FileCopyrightText: 2026 Ateleris GmbH
// SPDX-License-Identifier: ESA-PL-permissive-2.4

//! `memory.asan_errors` and the `asan_findings` evidence of an `asan` job.

use anyhow::Result;
use sqt_types::Instrumentation;

use crate::{
    collectors::{
        Collected, Collector, CollectorContext, Evidence, FailureMode, Need, Scope, TOOL_TIMEOUT,
    },
    tools::asan as asan_tool,
};

/// Reads the `ASan` reports the instrumented binary left in the workspace.
pub struct Asan;

impl Collector for Asan {
    fn name(&self) -> &'static str {
        "asan"
    }

    fn scope(&self) -> Scope {
        Scope::Instrumentation(Instrumentation::Asan)
    }

    fn needs(&self) -> &'static [Need] {
        &[]
    }

    fn failure(&self) -> FailureMode {
        FailureMode::Instrumentation
    }

    fn collect(&self, ctx: &CollectorContext<'_>) -> Result<Collected> {
        let Some(run_image) = ctx.tool_config.run_image.as_deref() else {
            return Ok(Collected::new());
        };
        let findings = asan_tool::collect(run_image, ctx.workspace, TOOL_TIMEOUT)?;
        tracing::info!(errors = findings.len(), "ASan reports read");
        let count = i64::try_from(findings.len()).unwrap_or(i64::MAX);
        Ok(Collected::new()
            .int("memory.asan_errors", Some(count))
            .evidence(Evidence::AsanFindings(findings)))
    }
}
