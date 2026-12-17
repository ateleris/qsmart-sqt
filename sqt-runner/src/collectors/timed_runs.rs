// SPDX-FileCopyrightText: 2026 Ateleris GmbH
// SPDX-License-Identifier: ESA-PL-permissive-2.4

//! The timed runs of the binary: `return_code`, the `time.*` figures,
//! `memory.peak_rss_kb`, `memory.avg_rss_kb`, `cpu.avg_normalized_pct`,
//! `harness.docker_overhead_ms` and the captured output.
//!
//! This collector comes first in the registry; every job runs it, and its
//! `return_code` tells the instrumentation collectors whether the binary ran
//! cleanly (#65).

use anyhow::Result;

use crate::{
    collectors::{Collected, Collector, CollectorContext, Evidence, FailureMode, Need, Scope},
    executor::{
        JobContext,
        docker::{normalize_cpu_pct, run_repeated},
    },
    tools::run_binary,
};

/// Runs the binary `warmup_repetitions` times unmeasured and `repetitions`
/// times measured, and combines the measured runs into the job's metrics.
pub struct TimedRuns;

impl Collector for TimedRuns {
    fn name(&self) -> &'static str {
        "run_binary"
    }

    fn scope(&self) -> Scope {
        Scope::Always
    }

    fn needs(&self) -> &'static [Need] {
        &[]
    }

    fn failure(&self) -> FailureMode {
        FailureMode::FailJob
    }

    fn collect(&self, ctx: &CollectorContext<'_>) -> Result<Collected> {
        let run_image = ctx
            .tool_config
            .run_image
            .as_deref()
            .ok_or_else(|| anyhow::anyhow!("no run image configured (tools.run.image)"))?;

        tracing::info!(
            binary = %ctx.binary_config.path,
            input = ?ctx.input,
            image = %run_image,
            "running binary"
        );
        let job =
            JobContext { request: ctx.request, workspace: ctx.workspace, timeout: ctx.job_timeout };
        let primary = run_repeated(&job, ctx.deadline, |budget| {
            run_binary::collect(run_image, ctx.binary_config, ctx.input, ctx.workspace, budget)
        })?;
        tracing::info!(
            return_code = ?primary.return_code,
            time_avg_ms = ?primary.time_avg_ms,
            peak_rss_kb = ?primary.memory_peak_rss_kb,
            cpu_pct = ?primary.cpu_pct,
            result_consistent = primary.result_consistent,
            "run_binary complete"
        );

        Ok(Collected::new()
            .int("return_code", primary.return_code)
            .float("time.avg_ms", primary.time_avg_ms)
            .float("time.latency_p50_ms", primary.latency_p50_ms)
            .float("time.latency_p95_ms", primary.latency_p95_ms)
            .float("time.latency_p99_ms", primary.latency_p99_ms)
            .float("time.throughput_fps", primary.throughput_fps)
            .float("memory.peak_rss_kb", primary.memory_peak_rss_kb)
            .float("memory.avg_rss_kb", primary.memory_avg_rss_kb)
            .float("cpu.avg_normalized_pct", normalize_cpu_pct(primary.cpu_pct, ctx.cpus))
            .float("harness.docker_overhead_ms", primary.docker_overhead_ms)
            .evidence(Evidence::RunOutput {
                stdout: primary.stdout,
                result_consistent: primary.result_consistent,
            }))
    }
}
