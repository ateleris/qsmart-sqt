# How the reference Runner measures each metric

For each `JobMetrics` field of `job-api.openapi.yaml`, this page lists how the
reference Runner (`sqt-runner`, Docker backend) measures it: the tool, the
instrumentation, the point of measurement, and when the field is `null`
(draft SRS-FUNC-025, #74). The contract fixes each metric's name and unit;
this page fixes the method. Other Runners, e.g. on target hardware, document
their own. To add a metric collector to the reference Runner, see
[`EXTENDING.md`](EXTENDING.md).

## General rules

- **Runs.** A job runs the binary `warmup_repetitions` times unmeasured, then
  `repetitions` times measured, each run in a fresh container of the run
  image (`docker.tools.run.image`). The figures of the timed runs are
  combined over the measured runs only.
- **All runs or none.** A figure is reported only when every measured run
  produced it. One run without it makes the field `null`, so a constraint on
  it fails instead of resting on part of the runs (SRS-REL-002).
- **A broken or timed-out tool is `null` plus a `tool_errors` entry, never
  `0` and never a failed job.** A tool that cannot measure — non-zero exit,
  missing report, no source to check, a tool that exceeds its own time bound,
  or an untrustworthy measurement (e.g. the binary exited non-zero under
  Valgrind) — leaves the metrics it reports `null` and records a
  `tool_errors` entry on the `JobStatusResponse` with the tool's name and the
  reason (#160). The job still completes. The reference Runner's tool names
  are `valgrind` (`memory.leaks_bytes`), `asan` (`memory.asan_errors`,
  `asan_findings`), `gprof` (`profile`), `lcov` (`coverage.*`),
  `static_analysis` (`static.warnings`), `sonarqube`
  (`static.critical_issues`, `static.major_issues`) and `binary_size`
  (`binary.size_kb`). A constraint on such a null metric fails
  (SRS-REL-002); the Reporter's message names the tool and reason, and the
  entry appears per specification in `report.json` and the PDF. Only the
  timed runs fail a job (`TIMEOUT`, `EXECUTION_ERROR`, `INFRASTRUCTURE_ERROR`,
  `CANCELLED`).
- **`return_code` is the last measured run's.** The contract reports the exit
  code of the last repetition only; earlier repetitions' codes are neither
  compared nor reported (contract decision, #149). `result_consistent`
  compares their outputs, not their exit codes.
- **Instrumented figures come from instrumented jobs only.** The timed runs of
  a job with `instrumentation: none` use the binary as built with `-O2`. Leak,
  ASan and coverage figures are reported only by a job with that
  instrumentation, and timing figures of such a job are those of the
  instrumented binary.
- **`timed_out`, `failed`, `cancelled`.** A job that does not complete reports
  no figures at all.
- **A binary that never ran fails the job.** The `return_code` is the
  binary's own exit code, never docker's. When the `docker run` call ends with
  docker's failure codes 125 to 127 and its stderr says docker, the
  container's shell or GNU time could not start the binary (missing or
  non-executable binary, missing or bad image, `exec format error`), the job
  ends `failed` with `EXECUTION_ERROR` and reports no figure — no exit code,
  no time, no memory — instead of measuring the failed start (#144). The exit
  code alone does not decide this, as the binary under test may exit with 125
  to 127 itself; the evidence on stderr is required. GNU time cannot exec the
  binary and still prints its report, with exit 127: its
  `/usr/bin/time: cannot run ./app: …` line marks that run the same way.
- **A compile timeout is `EXECUTION_ERROR`.** When the build step outlasts
  `build.compile_timeout_secs`, the binary could not be built; the job ends
  `failed` with `EXECUTION_ERROR`, not `INFRASTRUCTURE_ERROR` (#149).
- **A timeout is the container being stopped, not the clock passing.** Each run
  gets the job time left, and its container is stopped at that bound. A failure
  whose exit status was already known before the stop is the run's own result,
  not a timeout; a failure that happens just after the deadline is classified
  by what actually happened (#149). The bound starts when `docker run` starts,
  so container creation and start-up before the binary's process begins are
  charged to `timeout_secs`: Docker's attached `docker run` gives no signal
  when the container's process starts (remaining bias).
- **The measurement environment is bounded (#145).** Every container runs with
  `--cap-drop ALL`, `--security-opt no-new-privileges`, as a non-root user and
  under `docker.container`'s limits: `memory_mb` (default 8192), `pids_limit`
  (default 1024) and, when configured, `cpus`. These limits bound what is
  measured as much as the hardware does:
  - `--memory` is the ceiling of `memory.peak_rss_kb`. A binary whose peak RSS
    needs more is killed by the kernel and the job fails — it does not report a
    truncated figure. Raise `memory_mb` for a model that needs more.
  - `--pids-limit` bounds threads and processes. A parallel inference engine
    needs one thread per worker, so 1024 leaves room; a binary that needs more
    is limited to it and fails.
  - `--cpus` is unset by default, so the container may use every CPU of the
    host — the count `cpu.avg_normalized_pct` is normalised by. A quota below
    that count throttles the container and distorts both the timing figures and
    `cpu.avg_normalized_pct`; set it only when the qualification is meant to
    measure the workload under that quota, and record the value with the run.
  - `--network none` (the default) removes the network interface; a binary that
    needs the network under test fails instead of silently reaching it, and
    `docker.container.network` has to be set to allow it.
  Only the per-job workspace is mounted writable; the binary's directory and the
  workspace's `input/` directory (the job's inline input, written there by the
  Runner, #58) are read-only. A binary that writes next to itself outside the
  workspace fails rather than modifying the Runner host.

## Execution

| Metric | Method | `null` when |
|---|---|---|
| `return_code` | Exit code of the last measured run only, as the run container reports it — never the `docker run` call's own failure code, which fails the job (#144). Earlier runs' codes are not compared (contract decision, #149). | The container reported no exit code. |
| `time.avg_ms` | Mean over the measured runs of GNU time's (`/usr/bin/time -v`, inside the run container) "Elapsed (wall clock) time" of the binary, so container start-up is excluded. Resolution 10 ms. Without GNU time in the image, the outer `docker run` wall clock is used instead; it is measured by waiting on the `docker run` process itself (no poll quantisation, #149), and still includes container start-up. | Never for a completed job. |
| `time.latency_p50_ms` / `_p95_ms` / `_p99_ms` | **Nearest-rank** percentiles of the ascending sorted elapsed times of the measured runs (as for `time.avg_ms`): `rank = ceil(p / 100 * n)`, clamped to `1..=n`, value = `sorted[rank - 1]`; no interpolation. `n` is the number of measured runs that all reported a time (all runs or none). | `mode: throughput`, or fewer than 2 / 20 / 100 measured runs. |
| `time.throughput_fps` | Inference results of all measured runs divided by their total elapsed time: the sum of the item counts of every measured run divided by the sum of their elapsed times (#149). The item count of a run is the length of the JSON array it writes to stdout, else 1. | `mode: latency`. |
| `time.startup_ms` | Not measured. The Runner sees the process from outside; telling start-up from inference needs a boundary the main program reports, which the contract does not define yet. | Always. |
| `time.first_inference_ms` | Not measured, for the same reason. | Always. |
| `harness.docker_overhead_ms` | Mean over the runs of the outer `docker run` wall clock minus the binary's own elapsed time. Diagnostic only. | GNU time is missing from the run image. |

## Memory and CPU

| Metric | Method | `null` when |
|---|---|---|
| `memory.peak_rss_kb` | Highest GNU time "Maximum resident set size" of any measured run. | GNU time is missing from the run image. |
| `memory.avg_rss_kb` | Not measured. GNU time's "Average resident set size" is always 0 on Linux, where the kernel does not account it, so it would be a false figure. | Always. |
| `cpu.avg_normalized_pct` | Mean over the runs of GNU time's "Percent of CPU this job got", divided by the CPU count, capped at 100. The CPU count is `hardware.cores` from the configuration — which must be at least 1, so the count reported in `hardware.cores` is the divisor, never 0 (#147) — else that of the Docker daemon's host, else the CPUs available to the Runner. | GNU time is missing from the run image. |
| `memory.leaks_bytes` | `instrumentation: valgrind` only. After the timed runs, one run of the binary under Valgrind memcheck (`--leak-check=full`, XML report) in the Valgrind image; the sum of `leakedbytes` over the report's leak records. Bytes still reachable at exit are not leaks. The binary is invoked exactly as in a normal run — same arguments, same input (`stdin`, `arg` or `env:VAR`), same environment and the same read-only input mount (#149). The container gets `--ulimit nofile=N:N` (default 1024, `docker.tools.valgrind.nofile_limit`), because Docker's default descriptor limit makes Valgrind abort with `FATAL: Private file creation failed`. The binary's exit code under Valgrind is checked: a non-zero exit or a `<fatal_signal>` in the XML report makes the figure untrustworthy, so the metric is `null` and the reason is recorded in `tool_errors`. | Another instrumentation; the binary exited non-zero or died on a fatal signal under Valgrind; the report is missing or shows no finished run; Valgrind exceeded its time bound. All are `null` with a `tool_errors` entry under `valgrind`. |
| `memory.asan_errors` | `instrumentation: asan` only (build mode). The binary is built with `-fsanitize=address -fsanitize-recover=address` and runs with `halt_on_error=0`; the number of distinct errors in the ASan and LeakSanitizer reports of all runs, listed in `asan_findings`. The reports name a path in the job workspace, the one mount the run container has writable; ASan needs no capability beyond that. | Another instrumentation. |
| `memory.heap_allocations` | Not measured. Valgrind's XML report, which the leak figure comes from, does not include the heap summary; measuring it would take a second Valgrind run. | Always. |
| `memory.stack_kb` | Not measured. It needs a stack tool (Valgrind massif with `--stacks=yes`) or static stack analysis; meaningful mostly on targets with fixed stacks. | Always. |

## Coverage

All `instrumentation: coverage` only, which needs build mode and a coverage
image (`docker.tools.coverage.image`). The binary is built with
`--coverage -g -O0`; after the timed runs, lcov (`--capture`, with branch data)
reads the gcov data of all runs and `lcov --summary` gives the figures. gcov
writes the `.gcda` files next to the binary, which in build mode is the job
workspace — the one writable mount — so the coverage image needs no write
access to the source directory; lcov writes its tracefile into the workspace
as well, and receives both paths as positional parameters of `sh -c`.

| Metric | Method | `null` when |
|---|---|---|
| `coverage.line_pct` | `lines` rate of the summary. | Another instrumentation. |
| `coverage.lines_covered` / `coverage.lines_total` | `N of M lines` of the same summary line. | Another instrumentation. |
| `coverage.function_pct` | `functions` rate of the summary. | Another instrumentation, or lcov found no function data. |
| `coverage.branch_pct` | `branches` rate of the summary. | Another instrumentation, or the program has no branches. |

## Static analysis and the binary

These depend on the binary, not on the job: each is measured once per
analysed content (the source directory in build mode, else the binary's
directory) and reported in every job with it, whatever the instrumentation.
The cache key is computed only when the corresponding analysis is configured;
file hashes are remembered per path, size and modification time, so an
unchanged binary or source is not read again on every job (#149).

| Metric | Method | `null` when |
|---|---|---|
| `static.warnings` | Findings of `cppcheck --enable=warning` over the source directory (build mode) or the binary's directory, in the static-analysis image. The result is cached on a content hash of the whole directory tree (relative paths and file contents) plus the image, not on the main file alone, so a changed, added or removed source re-runs cppcheck (#149). | No static-analysis image is configured, or cppcheck found no source to check or failed; a cppcheck failure or timeout reports `null` with a `tool_errors` entry under `static_analysis`. |
| `static.critical_issues` / `static.major_issues` | Unresolved `CRITICAL` / `MAJOR` issues of the Runner's SonarQube project key, from the SonarQube API (`api/issues/search`). The analysis itself is not run by the Runner. The key is `docker.tools.sonarqube.project_key` when configured, else a stable key hashed from the source path in build mode (so two projects do not share the literal `binary`), else the pre-built binary's file name (#149). The result is cached on the project key and the analysed file's content hash. | SonarQube is not configured or not reachable. |
| `binary.size_kb` | Size of the binary file on disk, in KiB. | The file cannot be read. |

## Builds

With `docker.build`, the Runner compiles the main program per job with the
flags of the job's instrumentation. A successful build is cached under
`<workspace>/.build-cache/<key>/` and copied into the next job's workspace when
nothing changed (#149). The key covers the build image, compiler, extra and
instrumentation flags, the source directory and include directories (relative
paths and contents), and the source file and engine library contents; any
change gives a new key and a fresh compile.

## Target hardware only

| Metric | Method | `null` when |
|---|---|---|
| `power.avg_watts` / `power.peak_watts` | Not measured: a container on an x86 host has no power monitor of the target. | Always. |
| `hardware.temperature_celsius` | Not measured: no target sensor. | Always. |

These fields stay in the contract for Runners on target hardware, where they
can be measured.

## Response fields that are not metrics

| Field | Method | Absent or `null` when |
|---|---|---|
| `asan_findings` | `instrumentation: asan` only. The distinct errors AddressSanitizer (and LeakSanitizer) reported, one per type/access/location; an error a later repetition repeats counts once. Its length is `memory.asan_errors`. | Another instrumentation, or before the job has run. An `asan` job that reported nothing has an empty list, not an absent one. |
| `profile` | `instrumentation: gprof` only. `gprof -b -p` over the `gmon.out` the last measured run left, so the flat profile of that run; `format` is `gprof-flat`. | Another instrumentation, or when the run left no `gmon.out` (the binary did not exit normally) or gprof failed. |
| `output.result_consistent` | Whether every measured run wrote bit-identical stdout; compared on the raw bytes, not on the parsed output. | A job that did not complete has no output block. |
