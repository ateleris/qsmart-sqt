// SPDX-FileCopyrightText: 2026 Ateleris GmbH
// SPDX-License-Identifier: ESA-PL-permissive-2.4

//! `static.critical_issues` and `static.major_issues`: issue counts from a
//! `SonarQube` server, cached per project content.

use std::path::Path;

use anyhow::Result;

use crate::{
    collectors::{Collected, Collector, CollectorContext, FailureMode, Need, Scope},
    executor::docker::sonar_project_key,
    tools::sonarqube as sonarqube_tool,
};

/// Queries the configured `SonarQube` server for the critical and major issue
/// counts of the project's key.
pub struct SonarQube;

impl Collector for SonarQube {
    fn name(&self) -> &'static str {
        "sonarqube"
    }

    fn scope(&self) -> Scope {
        Scope::Always
    }

    fn needs(&self) -> &'static [Need] {
        &[Need::SonarQube]
    }

    fn failure(&self) -> FailureMode {
        FailureMode::NullMetric { what: "sonarqube failed, skipping static metrics" }
    }

    fn collect(&self, ctx: &CollectorContext<'_>) -> Result<Collected> {
        let (Some(url), Some(token)) =
            (ctx.tool_config.sonar_url.as_deref(), ctx.tool_config.sonar_token.as_deref())
        else {
            return Ok(Collected::new());
        };
        let project_key = sonar_project_key(
            ctx.tool_config.sonar_project_key.as_deref(),
            ctx.build_config.map(|b| b.source.as_str()),
            ctx.configured_binary,
        );
        let key = match ctx.file_keys.key(Path::new(ctx.analysed_file)) {
            Ok(file_key) => Some(format!("{url}\0{project_key}\0{file_key}")),
            Err(e) => {
                tracing::warn!("cannot key the sonarqube result, running it uncached: {e:#}");
                None
            }
        };
        let (critical, major) = ctx.sonar_cache.get_or_run(key.as_deref(), || {
            tracing::info!(url = %url, project_key = %project_key, "querying sonarqube");
            sonarqube_tool::collect(
                url,
                token,
                &project_key,
                ctx.tool_config.sonar_connect_timeout,
                ctx.tool_config.sonar_request_timeout,
                ctx.deadline,
            )
        })?;
        tracing::info!(critical, major, "sonarqube complete");
        Ok(Collected::new()
            .int("static.critical_issues", Some(critical))
            .int("static.major_issues", Some(major)))
    }
}
