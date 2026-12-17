// SPDX-FileCopyrightText: 2026 Ateleris GmbH
// SPDX-License-Identifier: ESA-PL-permissive-2.4

//! `static.warnings`: warnings from cppcheck, cached per content.

use std::path::Path;

use anyhow::Result;

use crate::{
    collectors::{Collected, Collector, CollectorContext, FailureMode, Need, Scope, TOOL_TIMEOUT},
    tools::{analysis_cache, static_analysis as static_analysis_tool},
};

/// Runs cppcheck over the analysed file's directory and counts its warnings.
pub struct StaticAnalysis;

impl Collector for StaticAnalysis {
    fn name(&self) -> &'static str {
        "static_analysis"
    }

    fn scope(&self) -> Scope {
        Scope::Always
    }

    fn needs(&self) -> &'static [Need] {
        &[Need::StaticImage]
    }

    fn failure(&self) -> FailureMode {
        FailureMode::NullMetric { what: "static analysis failed" }
    }

    fn collect(&self, ctx: &CollectorContext<'_>) -> Result<Collected> {
        let Some(image) = ctx.tool_config.static_image.as_deref() else {
            return Ok(Collected::new());
        };
        let analysed_dir = Path::new(ctx.analysed_file).parent().unwrap_or(Path::new("/"));
        let key = match analysis_cache::directory_key(ctx.file_keys, analysed_dir) {
            Ok(dir_key) => Some(format!("{image}\0{dir_key}")),
            Err(e) => {
                tracing::warn!("cannot key the static analysis, running it uncached: {e:#}");
                None
            }
        };
        let warnings = ctx.static_cache.get_or_run(key.as_deref(), || {
            tracing::info!(image = %image, file = %ctx.analysed_file, "running static analysis");
            static_analysis_tool::collect(image, ctx.analysed_file, ctx.workspace, TOOL_TIMEOUT)
        })?;
        tracing::info!(warnings, "static_analysis complete");
        Ok(Collected::new().int("static.warnings", Some(warnings)))
    }
}
