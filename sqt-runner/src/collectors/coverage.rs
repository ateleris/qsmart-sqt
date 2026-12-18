// SPDX-FileCopyrightText: 2026 Ateleris GmbH
// SPDX-License-Identifier: ESA-PL-permissive-2.4

//! The `coverage.*` figures of an `instrumentation: coverage` job, via lcov.

use std::path::Path;

use anyhow::Result;
use sqt_types::Instrumentation;

use crate::{
    collectors::{Collected, Collector, CollectorContext, FailureMode, Need, Scope, TOOL_TIMEOUT},
    tools::coverage as coverage_tool,
};

/// Runs lcov over the gcov data of the runs and reports the coverage figures.
pub struct Coverage;

impl Collector for Coverage {
    fn name(&self) -> &'static str {
        "lcov"
    }

    fn scope(&self) -> Scope {
        Scope::Instrumentation(Instrumentation::Coverage)
    }

    fn needs(&self) -> &'static [Need] {
        &[Need::BuildMode, Need::CoverageImage]
    }

    fn failure(&self) -> FailureMode {
        FailureMode::Instrumentation
    }

    fn collect(&self, ctx: &CollectorContext<'_>) -> Result<Collected> {
        let Some(image) = ctx.tool_config.coverage_image.as_deref() else {
            return Ok(Collected::new());
        };
        tracing::info!(image = %image, "running lcov coverage");
        let figures = coverage_tool::collect(
            image,
            &ctx.binary_config.path,
            ctx.build_config.and_then(|b| Path::new(&b.source).parent()),
            ctx.workspace,
            TOOL_TIMEOUT,
        )?;
        tracing::info!(line_pct = figures.line_pct, "coverage complete");
        Ok(Collected::new()
            .float("coverage.line_pct", Some(figures.line_pct))
            .int("coverage.lines_covered", Some(figures.lines_covered))
            .int("coverage.lines_total", Some(figures.lines_total))
            .float("coverage.function_pct", figures.function_pct)
            .float("coverage.branch_pct", figures.branch_pct))
    }
}
