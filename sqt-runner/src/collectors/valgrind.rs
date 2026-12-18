// SPDX-FileCopyrightText: 2026 Ateleris GmbH
// SPDX-License-Identifier: ESA-PL-permissive-2.4

//! `memory.leaks_bytes`: bytes leaked according to Valgrind memcheck
//! (`instrumentation: valgrind`).

use anyhow::Result;
use sqt_types::Instrumentation;

use crate::{
    collectors::{Collected, Collector, CollectorContext, FailureMode, Need, Scope, TOOL_TIMEOUT},
    tools::valgrind as valgrind_tool,
};

/// Runs the binary under Valgrind memcheck and reports the leaked bytes.
pub struct Valgrind;

impl Collector for Valgrind {
    fn name(&self) -> &'static str {
        "valgrind"
    }

    fn scope(&self) -> Scope {
        Scope::Instrumentation(Instrumentation::Valgrind)
    }

    fn needs(&self) -> &'static [Need] {
        &[Need::ValgrindImage]
    }

    fn failure(&self) -> FailureMode {
        FailureMode::Instrumentation
    }

    fn collect(&self, ctx: &CollectorContext<'_>) -> Result<Collected> {
        let Some(image) = ctx.tool_config.valgrind_image.as_deref() else {
            return Ok(Collected::new());
        };
        tracing::info!(image = %image, "running valgrind");
        let leaks = valgrind_tool::collect(
            image,
            ctx.binary_config,
            ctx.input,
            ctx.workspace,
            TOOL_TIMEOUT,
            ctx.tool_config.valgrind_nofile_limit,
        )?;
        let Some(leaks) = leaks else {
            return Ok(Collected::new());
        };
        tracing::info!(leaked_bytes = leaks, "valgrind complete");
        #[expect(
            clippy::cast_possible_truncation,
            reason = "leaked bytes are a whole number parsed from valgrind output"
        )]
        let leaks = leaks as i64;
        Ok(Collected::new().int("memory.leaks_bytes", Some(leaks)))
    }
}
