// SPDX-FileCopyrightText: 2026 Ateleris GmbH
// SPDX-License-Identifier: ESA-PL-permissive-2.4

//! The `profile` evidence of a `gprof` job.

use anyhow::Result;
use sqt_types::Instrumentation;

use crate::{
    collectors::{
        Collected, Collector, CollectorContext, Evidence, FailureMode, Need, Scope, TOOL_TIMEOUT,
    },
    tools::gprof as gprof_tool,
};

/// Reads the flat gprof profile from the `gmon.out` the last run left.
pub struct Gprof;

impl Collector for Gprof {
    fn name(&self) -> &'static str {
        "gprof"
    }

    fn scope(&self) -> Scope {
        Scope::Instrumentation(Instrumentation::Gprof)
    }

    fn needs(&self) -> &'static [Need] {
        &[Need::BuildMode]
    }

    fn failure(&self) -> FailureMode {
        FailureMode::Instrumentation
    }

    fn collect(&self, ctx: &CollectorContext<'_>) -> Result<Collected> {
        let Some(build) = ctx.build_config else {
            return Ok(Collected::new());
        };
        tracing::info!(image = %build.image, "reading the gprof profile");
        let profile = gprof_tool::collect(
            &build.image,
            &ctx.binary_config.path,
            ctx.workspace,
            TOOL_TIMEOUT,
        )?;
        Ok(Collected::new().evidence(Evidence::Profile(profile)))
    }
}
