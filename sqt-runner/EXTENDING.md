# Extending the metrics of the SQT

SRS-FUNC-006 gives two extension paths for project-specific metrics; SRS-MAINT-001
requires each to be a localised, published extension point. This page documents
both for the reference Runner (`sqt-runner`).

| Path | Status | Where the change goes |
|---|---|---|
| (a) Runner-declared metric over the API | **Not available yet** — tracked in issue #17 | — |
| (b) Local collector in the reference Runner | Implemented | One new file + one registration line in `sqt-runner/src/collectors/` |

## (b) Adding a local collector to the reference Runner

The collector extension point is the module
[`sqt-runner/src/collectors/mod.rs`](src/collectors/mod.rs). The `Collector` trait
defines what a measurement tool provides, the `collectors!` list in that file is
the single registration list, and `DockerExecutor::run` iterates over it. The
executor never calls a tool or fills a `JobMetrics` field by hand: each collector
returns its values keyed by the `JobMetrics` wire name, and `metrics_from_collected`
maps all of them into `JobMetrics` in one place.

A collector that reports an **existing** `JobMetrics` metric needs:

1. **One new file** `sqt-runner/src/collectors/<name>.rs`. It starts with the
   licence header and a module doc comment (`//!`), and implements `Collector`:

   ```rust
   // SPDX-FileCopyrightText: 2026 Ateleris GmbH
   // SPDX-License-Identifier: ESA-PL-permissive-2.4

   //! `example.metric`: what it measures and how.

   use anyhow::Result;
   use sqt_types::Instrumentation;

   use crate::collectors::{
       Collected, Collector, CollectorContext, FailureMode, Need, Scope, TOOL_TIMEOUT,
   };

   /// One or two sentences on the measurement.
   pub struct Example;

   impl Collector for Example {
       fn name(&self) -> &'static str {
           "example" // logged; also `tool_errors[].tool` when it fails
       }

       fn scope(&self) -> Scope {
           // Every job, or only one instrumentation value.
           Scope::Instrumentation(Instrumentation::Valgrind)
       }

       fn needs(&self) -> &'static [Need] {
           // Runs only when all of these are configured.
           &[Need::ValgrindImage]
       }

       fn failure(&self) -> FailureMode {
           // How a failed `collect` maps onto the job (see below).
           FailureMode::Instrumentation
       }

       fn collect(&self, ctx: &CollectorContext<'_>) -> Result<Collected> {
           let Some(image) = ctx.tool_config.valgrind_image.as_deref() else {
               return Ok(Collected::new());
           };
           let value = my_tool::collect(image, &ctx.binary_config.path, ctx.workspace, TOOL_TIMEOUT)?;
           Ok(Collected::new()
               .float("memory.peak_rss_kb", Some(value)) // a JobMetrics wire name
               .int("memory.asan_errors", None)) // None leaves the field null
       }
   }
   ```

   The trait shape is derived from the built-in tools:

   - **`name`** — unique; used in logs and as `tool_errors[].tool` when the
     collector fails and leaves its metrics `null` (#160).
   - **`scope`** — `Scope::Always` (like `binary_size`, `sonarqube`,
     `static_analysis` and the timed runs) or
     `Scope::Instrumentation(Instrumentation::<value>)` (like `valgrind`, `asan`,
     `gprof`, `coverage`).
   - **`needs`** — the images/configuration the collector requires:
     `BuildMode`, `ValgrindImage`, `CoverageImage`, `StaticImage`, `SonarQube`.
     The collector is skipped when a need is missing. A new kind of need is a new
     `Need` variant and a match arm in `Configured::satisfies`.
   - **`collect`** — returns `Collected`: metric values keyed by the `JobMetrics`
     wire name (`"memory.leaks_bytes"`, `"coverage.line_pct"`, …) with
     `MetricValue::Int` for `Option<i64>` fields and `MetricValue::Float` for
     `Option<f64>` fields, plus optional inline `Evidence` (`RunOutput`,
     `AsanFindings`, `Profile`). `CollectorContext` carries the request, workspace,
     resolved binary/input, tool and build configuration, the analysed file, CPU
     count, job deadline, the analysis caches and file-hash cache.
   - **`failure`** — how an `Err` from `collect` maps onto the job:
     - `FailureMode::NullMetric { what }` — log `what`, leave the collector's
       metrics `null` and record a `tool_errors` entry with `name` and the reason
       (used by `binary_size`, `sonarqube`, `static_analysis`);
     - `FailureMode::Instrumentation` — the job's own instrumentation tool: a
       failure (after a successful or a failed run, or a container timeout) leaves
       its metrics `null` and records a `tool_errors` entry with `name` and the
       reason; the job still completes (used by `valgrind`, `asan`, `gprof`,
       `lcov`; #160);
     - `FailureMode::FailJob` — any failure fails the job (the timed runs).
     A cancellation always ends the job `cancelled`, whichever mode is set.

2. **One registration line** in the `collectors! { … }` list in
   `sqt-runner/src/collectors/mod.rs`:

   ```rust
   collectors! {
       timed_runs::TimedRuns,
       valgrind::Valgrind,
       // ...
       example::Example,   // <-- the new line
   }
   ```

   The macro declares the module and adds the collector to `builtin()` in one
   entry; the executor iterates that list in order. The timed-runs collector comes
   first because its `return_code` tells instrumentation collectors whether the
   binary ran cleanly.

3. **Nothing else in the Runner changes** when the metric is an existing
   `JobMetrics` name: the metric name is mapped in one place
   (`collectors::metrics_from_collected`) by deserialising the wire names into
   `JobMetrics` (which carries the contract `rename`s and `deny_unknown_fields`).
   An unknown name fails that mapping with an error rather than being dropped.

### If the metric name is new to the contract

Reusing an existing `JobMetrics` field (for example reporting another source of
`memory.peak_rss_kb`) is purely local. A **new metric name** additionally needs,
today:

1. a new field in `sqt_types::JobMetrics` (`sqt-types/src/lib.rs`) with the wire
   `#[serde(rename = "...")]`, its `JobMetrics::get` arm, and the matching field
   in `job-api.openapi.yaml` (a contract change: additive within a major version,
   see SRS-DATA-001);
2. a constraint name for the Reporter (`Constraint::from_name`) and the report
   vocabulary.

This is the remaining limit of SRS-FUNC-006(a): every Runner-visible metric is
still part of the closed, typed contract. Issue #17 lifts it with an open metric
namespace (below); then only the Runner-local collector file and registration
line are needed for a new metric name as well.

### Tests

Add a `/// Verifies: SRS-FUNC-006` (or SRS-MAINT-001) doc comment to the unit test
of the collector and run the Docker end-to-end test when Docker is available:

```bash
cargo test --locked -p sqt-runner --bin sqt-runner
SQT_E2E_WORKDIR=$HOME/.cache/sqt-e2e cargo test --locked -p sqt-runner --test e2e_test -- --ignored
```

`collectors::tests::the_builtin_registry_lists_every_collector_once` checks that
no name is registered twice and that every built-in collector is present;
`collectors::tests::a_registered_collector_lands_its_value_in_job_metrics` shows a
dummy collector in a test registry landing in `JobMetrics`.

## (a) Runner-declared metrics over the API

**Not available yet.** SRS-FUNC-006(a) asks that a project can declare a new
metric in its own Runner implementation and reference it by name in a TestSpec
constraint, with no Orchestrator source change. Today the metric vocabulary is
closed: `JobMetrics` in `sqt-types` uses `deny_unknown_fields` (SRS-IF-007), and
the Reporter's `Constraint::from_name` accepts only a hardcoded set of names.

The design decision is recorded in `ARCHITECTURE.md` §10.2 (AD-029, LLR-019):
known metrics stay typed, an open extension map carries Runner-declared numeric
metrics, and a generic numeric constraint evaluates any other name (with the
unit declared in the spec; a missing referenced metric fails the constraint per
SRS-REL-002). Implementing it needs a contract minor bump (2.2, `job-api.openapi.yaml`
and the Reporter's `SUPPORTED_API`) and is tracked in **issue #17**. Until that
lands, a new metric name follows the contract steps above; a project that needs
one sooner can use path (b) inside its own fork of the reference Runner.
