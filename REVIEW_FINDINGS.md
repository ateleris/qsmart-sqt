# SQT Review Findings & TODO

**Review date**: 2026-07-03
**Basis**: workspace code vs. `ARCHITECTURE.md`, `IMPLEMENTATION.md`, and the SRS
of the time (71 requirements).
**State at review**: 279 tests passing, `cargo clippy --workspace` clean.
**Status update**: 2026-10-15, against `main` at `b4ed836` and the SRS
SQT-SP-0001-ATS Issue 1 Rev 2 in
[`qsmart-sqt-documentation`](https://github.com/ateleris/qsmart-sqt-documentation)
(74 requirements; SRS-IF-004, -005 and -009 moved to SRS-FUNC-018, -019 and -020).
Fixed items are marked **Fixed** with the commit and pull request; everything not
marked is still open.
**Status update**: 2026-11-19, after the release of `v0.1.0` (SQT-SW-0) at
`6c5b2bb`. Items fixed for the release are marked; the follow-ups the release
left are in "SQT-SW-0 release follow-ups" below.

This is the actionable backlog from the review. Each item has an ID, severity,
location, the SRS/contract reference it touches, and a fix direction. Items are
ordered by severity. The doc-drift items were **fixed in this pass** (see the last
section); everything above that is outstanding code work or a decision.

Related: `ARCHITECTURE.md` (target design, refreshed), `IMPLEMENTATION.md`
(current state). The older U-001…U-009 list (`TO_UPDATE.md`) was superseded by
this file and removed on 2026-10-15; its remainders are D-3 below.

---

## Critical — fix before SQT can gate a qualification

### F-C1 — Unauthenticated command injection via `input` (security)
**Fixed** in `847f4e5` (#8): every shell element and the stdin target are single-quoted.

`sqt-runner/src/tools/run_binary.rs:119` interpolates the client-supplied
`JobRequest.input` into a shell command run via `sh -c`
(`format!("{} < {inp}", …)`). `shell_join` (`:131-143`) only quotes on space/quote,
so `;`, `|`, `$`, backticks pass through; `Arg` mode is likewise vulnerable. The
input's parent dir is bind-mounted read-write into the container
(`run_binary.rs:53-57`), and no route enforces auth. A POST with
`{"input":"/tmp/x; touch /tmp/pwned"}` runs arbitrary commands.
**Fix**: use the correct `shell_quote` already present at `executor/docker.rs:385`
(or pass argv without a shell); validate/normalise `input` to a real path under an
allowed root. Pairs with F-C2.

### F-C2 — Runner enforces no bearer auth (security, SRS-IF-006)
**Fixed** in `847f4e5` (#8): optional `auth.token_env`; bearer middleware on every route except `/health`, 401 on failure.

No auth middleware on any route; `sqt-runner/src/handlers.rs:146` has an explicit
`TODO(auth)`. The OpenAPI declares `bearerAuth` globally and 401s; the runner never
returns 401. The reporter sends and redacts a token correctly — only the server
side is missing. This also makes the reporter's preflight auth check vacuous.
**Fix**: add token config to `ServerConfig`, an axum middleware that checks
`Authorization: Bearer` on all routes except `/health`, and 401 `ErrorResponse` on
failure.

### F-C3 — `time.avg_ms` measures Docker overhead, not the binary (SRS-FUNC-005)
**Fixed** in `64d4576` (#10): `time.avg_ms` from the inner GNU time elapsed line; overhead reported as `harness.docker_overhead_ms`.

`run_binary.rs:96` reports `output.wall_time` (the whole `docker run` duration).
`/usr/bin/time -v` runs inside the container and its "Elapsed (wall clock) time"
line is captured but discarded (only Max RSS / CPU% parsed at `:89-90`). The
primary latency metric is inflated by container create/start/teardown.
**Fix** (also review item C3, "report both"): parse the inner elapsed line for
`time.avg_ms`; add an additive `JobMetrics` diagnostic field for
harness/Docker overhead = outer wall-clock − inner elapsed, plus a matching
reporter constraint name. `JobMetrics` has `deny_unknown_fields`, so this is a
deliberate schema addition (SRS-DATA-001 additive change).

### F-C4 — All-INFRA_ERROR run exits 0 (SRS-OPS-001, SRS-OPS-006)
**Fixed** in `1dc6a1d` (#9): `Summary::is_gate_failure()` covers infra errors.

`sqt-reporter/src/main.rs:170` exits non-zero only when `summary.failed > 0`, but
`report.rs:148` computes `failed = total − passed − infra_errors`. A run where
every spec is INFRA_ERROR (none FAIL) exits 0 — a broken CI gate.
**Fix**: exit non-zero when `failed > 0 || infra_errors > 0` (one line).

---

## High — SRS / contract conformance

### F-H1 — Runner never returns `output`; ML features dead end-to-end
**Fixed** in `cad966f` (#14): stdout captured as the job output with checksum and `result_consistent`.

`sqt-runner/src/handlers.rs:232` hardcodes `output: None`; the executor captures no
inference outputs. The reporter-side precision (SRS-FUNC-016), accuracy
(SRS-FUNC-017, marked **Active** in the SRS), and `result_consistent`
(SRS-REL-004) logic is implemented and tested but can never fire against the
shipped runner. When `precision_reference` is set, the fall-through failure message
is even misleading ("reference_outputs not provided", `orchestrator/mod.rs:388`).
**Fix**: have the Docker backend capture the binary's stdout/declared output file
into `JobOutput.outputs` (+ checksum + `result_consistent` across repetitions);
correct the reporter's fall-through message.

### F-H2 — OpenAPI `model` vs code `use_case` (SRS-IF-001)
**Mostly fixed** in `2e0fc77` (#12): `use_case` throughout, `batch_size` removed, drift test `sqt-types/tests/openapi_contract.rs`. Still open: the `JobInput` union versus the free-form `input` the code accepts is documented as a pending contract decision.

`job-api.openapi.yaml` requires `model` on `JobRequest`/`JobStatusResponse`; all
code (sqt-types, runner, reporter) and `ARCHITECTURE.md` use `use_case`. `input`
is a further mismatch (contract discriminated union vs. bare path string on both
sides); `batch_size` is in the contract but not in `JobRequest`.
**Fix**: regenerate the OpenAPI file from the real DTOs (or vice-versa) and add a
contract test that fails on drift.

### F-H3 — Concurrency unimplemented (SRS-PERF-001/002/003)
**Fixed** in `fa71128` (#15): permits held across submit → poll, concurrent polling, poll-interval config wired, wall-clock envelope test.

`orchestrator/mod.rs:213-215` acquires and immediately drops the semaphore permit
around each single submit inside a sequential loop → `max_concurrent_jobs` bounds
nothing; polling is also sequential. `poll_interval_initial_secs` /
`poll_interval_max_secs` are parsed (`config/schema.rs:37-40`) but never passed to
`ApiClient` (cadence hardcoded 1s→30s, `api/client.rs:260-263`). Harmless today
only because the runner runs jobs serially.
**Fix**: submit all jobs holding permits across their lifetime, poll concurrently
(one task per job), and wire the poll-interval config. Add a test for the
wall-clock envelope.

### F-H4 — Closed metric/constraint vocabulary vs SRS-FUNC-006 (decision)
**Decided** at the ADD review for PDR: SRS-FUNC-006 stands and the ADD designs an open namespace (C-ORC-05, LLR-019). Implementation in SQT-SW-1, issue #17. See D-1.
**Partly fixed** (#153, #167): `output.result_consistent` can be declared as a constraint, and the reference Runner has a collector extension point (`sqt-runner/EXTENDING.md`); the open namespace itself is still #17.

`JobMetrics` `deny_unknown_fields` + `Constraint::from_name` hardcoded list means a
new project metric requires editing `sqt-types` **and** `sqt-reporter`. Also
`ml.mse`/`ml.mae` are computed but have no constraint variant, and
`output.result_consistent` cannot be declared as a constraint (SRS-REL-004).
**Decision needed** — see Decisions section.

### F-H5 — No LICENSE / attribution (SRS-DES-002)
**Fixed** in `25be6ca` (#13): ESA-PL Permissive v2.4 `LICENSE`, workspace licence and authors metadata, root README.

No `LICENSE` file, no `license`/`authors` in any `Cargo.toml`, no README at the
workspace root. SOW requires ESA Software Community Licence Permissive v2.4.
**Fix**: add LICENSE + license metadata + attribution + a root README.

---

## Medium — robustness & fidelity

- **F-M1** Silent zero-metrics: valgrind exit code ignored, well-formed XML with no
  leak records → `memory.leaks_bytes = 0` (`tools/valgrind.rs:49-73`); cppcheck on a
  binary dir with no source → `static.warnings = 0` (`tools/static_analysis.rs`).
  Both read as passing when nothing was measured. Fix: check tool exit codes;
  distinguish "clean" from "did not run". **Fixed** in the runner-robustness
  PR: valgrind runs with `--leak-check=full` (without it the XML had no leak
  records at all) and its report must show a finished run; cppcheck must exit 0
  and find source files; lcov must exit 0. Otherwise the tool's metric is
  `null`, which fails a constraint on it (SRS-REL-002), and the Runner log
  says why. The contract has no per-metric diagnostics field to carry the
  reason to the client, but #65 puts the failing tool's name in
  `JobError.details` (`details.tool`) when the job fails on it; a tool that
  fails after an already-failed run still leaves a bare `null` (no job error).
- **F-M2** Submit-path failure aborts the whole session (`orchestrator/mod.rs:214`
  `?`), and a non-conformant submit response does the same — should be per-job
  INFRA_ERROR (SRS-IF-007/FUNC-020). **Fixed** in `fa71128` (#15): a submit
  failure is now an INFRA_ERROR of that job only.
- **F-M3** Server job failures mislabeled: `wait_for_job` bails on `Failed`
  (`client.rs:269`), so the `RUNNER_JOB_FAILED` branch is unreachable and failures
  surface as `TRANSPORT_ERROR`; the structured `details` field is dropped
  (SRS-IF-003/REL-003). **Fixed** in #35: `wait_for_job` returns the failed job,
  which is recorded as `RUNNER_JOB_FAILED` with the Runner's error message;
  #65 carries the Runner's own error `code` and `details` into the outcome, not
  only its text, and #117 keeps them for a NOT_SUPPORTED outcome too.
- **F-M4** Evidence not run-scoped; JSON report only written with `--output`
  (`main.rs:133`) though SRS-FUNC-009 says "shall produce"; successive runs
  overwrite `report.pdf`/`qdp.zip`/`traceability.*` (SRS-OPS-004). Fix: per-run
  timestamped subdir; always write the JSON report. **Fixed** in #22 (landed via
  #28): every run writes into `runs/<run_id>/`, the JSON report always, with an
  evidence manifest.
- **F-M5** Runner resource leaks: per-job workspace dirs never cleaned up; job
  store grows unbounded with no eviction / queue-depth cap (`handlers.rs`,
  `store.rs`). **Fixed** in #44: a job's working
  directory is removed when it finishes (`keep_job_workspaces: true` keeps
  it), and only the newest `max_finished_jobs` finished jobs (default 1000)
  stay in the store; an evicted job answers 404 `NOT_FOUND`. Waiting jobs
  are not capped.
- **F-M6** Runner ignores `repetitions` / `warmup_repetitions` / `mode` — binary
  runs once, `mode` always echoed `latency` (`handlers.rs:221`). `time.avg_ms` is a
  single sample despite the name. **Fixed** in #45, together with
  IF-002 on the Orchestrator side: a spec's `repetitions`, `warmup_repetitions`
  and `mode` are sent; the Runner runs the warm-up runs, then the measured runs
  (the runs are bounded by the job timeout, the measurement tools have their own
  bounds), and reports the mean, the p50/p95/p99 latencies, the
  throughput (throughput mode), the highest peak RSS and `result_consistent`
  across the runs; the status echoes the mode.
- **F-M7** No default use-case fan-out (SRS-FUNC-019): `use_case` is required, so an
  undeclared workload is a hard error rather than one-job-per-type. **Fixed** in
  the `fanout-workloads` PR: a spec without `use_case` runs once per workload type;
  the requirement passes only if every workload type passed.
- **F-M8** Traceability matrix lacks provenance (SRS-DATA-003 wants it on *every*
  output) and omits actual constraint values; `evidence_paths` holds evidence-map
  values, not artefact paths. **Fixed** (#158): the matrix carries the report's
  provenance and the evaluated constraint values.
- **F-M9** Unit reconciliation is load-time only and aborts the run on an
  irreconcilable unit (`specs/loader.rs:137,146`) instead of failing that
  constraint with a message (SRS-FUNC-004); the evaluator itself is unit-blind.
  **Fixed** in #21 (landed via #28): an irreconcilable unit fails that constraint
  only.
- **F-M10** `cpu.avg_normalized_pct` is raw GNU-time "Percent of CPU" (can exceed
  100%), not normalised as the field name and AD-015 promise
  (`run_binary.rs:90` → `executor/docker.rs:358`). **Fixed** in the
  runner-robustness PR: divided by the core count and clamped to 0..100, as
  the contract defines it. Since C-5 the count is the configured
  `hardware.cores` if set (the count the Runner reports), else the CPUs of the
  Docker host that measured, else the Runner's own.
- **F-M11** `GET /api/v1/docs` drops `attachments` and raw `.sdoc` text after
  parsing — verbatim baseline evidence never reaches the report/QDP (SRS-FUNC-018);
  a docs-fetch failure silently degrades to "empty" rather than being distinguished.
  **Fixed** in #24: documents and attachments are kept verbatim under
  `evidence/discovery/`; a failed fetch aborts the run before any job is submitted.

---

## Low

- rustfmt CI gate is advisory (`continue-on-error: true`) — contradicts
  SRS-QUAL-002 / SRS-CDR-003 "any gate blocks". Make it blocking. **Fixed** in
  #19; `main` is protected with rustfmt, clippy, supply-chain and test required.
- No release tags exist; SRS-CDR-001 (tagged immutable releases) and the
  tag-traceable version in SRS-DATA-003 are currently unsatisfiable. **Fixed**:
  `v0.1.0`, annotated and signed, released 2026-11-19.
- No infrastructure-failure end-to-end test (SRS-VAL-001); INFRA_ERROR is only
  unit-tested. **Fixed** in #26: `sqt-runner/tests/e2e_test.rs` runs pass, fail and
  infrastructure error against the real reference Runner, in CI and at every tag.
- No bounded-memory strategy for large payloads (SRS-RES-003) — everything is
  buffered whole.
- SIGTERM handler does not stop the submission loop or cancel in-flight jobs
  server-side (SRS-OPS-008 partial); no cancel operation exists in the API.
  **Fixed** in #63: a second signal cancels every in-flight job on the Runner and
  waits for its acknowledgement, and the API has
  `POST /api/v1/jobs/{job_id}/cancel` (the first signal still drains; see C-3).
- `sqt-reporter/src/metrics/` legacy collector tree is unwired dead code — delete
  to keep the qualification surface honest (relevant to SRS-PORT-002). **Fixed**
  in #20 (landed via #28); only the target descriptor remains in `metrics/`.
- `queue_position` hardcoded to 1 (`handlers.rs:148,215`) though jobs genuinely
  queue behind the runner's `Semaphore(1)`. **Fixed** in the runner-robustness
  PR: the place among the waiting jobs, in order of submission.

---

## Work merged after `v0.1.0` — FIXED

Work merged on `dev` after the `v0.1.0` tag that had no entry here. Each item
names the SRS requirement it serves and what landed it.

- **#54** (PR #89) — `instrumentation` selects the tools: Valgrind runs only for
  `instrumentation: valgrind`, and a value the Runner cannot provide (Valgrind
  without an image, `asan`/`gprof`/`coverage` without a build step) is refused at
  submission with 400 `VALIDATION_ERROR` (SRS-FUNC-005, SRS-INST-001).
- **#82** (PR #82) — `ErrorResponse.code` is the contract's closed set: the
  Runner's `JOB_NOT_FOUND` becomes 404 `NOT_FOUND` and `DOCS_READ_ERROR` becomes
  500 `INTERNAL_ERROR`, and a body with a code outside the set no longer parses
  as an `ErrorResponse` on the client (SRS-IF-001, SRS-REL-003).
- **#83** (PR #83) — `outputs_checksum` is SHA-256 over the canonical JSON of
  `outputs` (RFC 8785), so a client recomputes it exactly (SRS-REL-004,
  SRS-IF-001).
- **#86, #57** (PR #86) — a finished job always has an `output` block; empty
  stdout gives `outputs: []`, the checksum of `[]` and `result_consistent: true`
  (SRS-REL-004, SRS-INST-001).
- **#88, #89, #100** (PRs #88/#89/#100) — every refused job submission answers an
  `ErrorResponse`: an unknown enum value, a missing field, malformed JSON or a
  wrong content type is 400 `VALIDATION_ERROR`, an oversized body is 413
  `PAYLOAD_TOO_LARGE`, and `timeout_secs: 0`, an out-of-range `repetitions` and a
  `check_request` refusal are 400 (SRS-IF-002, SRS-REL-003).
- **#90** (PR #107) — leaks are measured in a Valgrind job of its own after the
  primary job, only when the spec asks for it (SRS-FUNC-005).
- **#94** (PR #94) — a Runner may declare `max_concurrent_jobs` in `/version`; the
  Orchestrator lowers its in-flight bound to it, and a declared 0 is refused as a
  non-conformant response (SRS-PERF-002).
- **#104** (PR #107) — the response carries `asan_findings` and `profile` for the
  `asan` and `gprof` instrumentations (SRS-FUNC-005).
- **#91, #93** (PRs #91/#93) — the Orchestrator reads `VERIFICATION_METHOD`
  (falling back to `VERIFICATION`), and the `/docs` contract text names only what
  a Runner provides (SRS-FUNC-018, SRS-IF-001).
- **#61, #74** (PR #113) — `sqt-runner/METRICS.md` documents how the reference
  Runner measures each `JobMetrics` field and marks the ones it never fills
  (`time.startup_ms`, `time.first_inference_ms`, `memory.avg_rss_kb`,
  `memory.heap_allocations`, `memory.stack_kb`, the power and temperature fields)
  as not measured; those fields stay in the contract for target Runners (draft
  SRS-FUNC-025).
- **#65** (PR #113) — a failed job reports the Runner's own error `code`,
  `message` and `details` (`details.tool` names the failing tool), surfaced in the
  terminal summary and the evidence (SRS-REL-003).
- **#68** (PR #113) — a job that does not complete carries a code: `TIMEOUT`
  (status `timed_out`), `EXECUTION_ERROR`, `TOOL_ERROR` or `INFRASTRUCTURE_ERROR`
  (SRS-REL-003, SRS-PERF-004).
- **#103** (PR #113) — a spec's `instrumentation: [...]` selects the tooling jobs
  that run; an instrumentation the Runner refuses becomes a `NOT_SUPPORTED`
  outcome (SRS-FUNC-005, SRS-FUNC-007).
- **#105** (PR #113) — static analysis and SonarQube run once per analysed file
  and are reused in every later job that analyses it (SRS-FUNC-005).

## SQT-SW-1 stack (2026-12) — FIXED

The stack that closes the issues #115–#127 (except #121 and #122, which are the
test-gap and documentation tasks of their own branches).

- **#115** — a job that outlives the Reporter's safety bound
  (`runner.job_safety_timeout_secs`, default 4 h) or its queue bound
  (`runner.queue_timeout_secs`) is cancelled on the Runner and recorded as an
  infrastructure error (`SAFETY_TIMEOUT` / `QUEUE_TIMEOUT`), so none is left
  queued or running there (SRS-OPS-008, SRS-PERF-004).
- **#116, #127** — the version gate is exact: the Orchestrator accepts only the
  contract minor it was built for (2.1), matching strict response validation, and
  refuses anything else before submitting a job (SRS-IF-008, SRS-IF-007).
- **#117** — a `NOT_SUPPORTED` outcome keeps the Runner's `error_code`,
  `error_message` and `error_details`, so the operator sees why the Runner refused
  (SRS-REL-003). See F-M1, F-M3.
- **#118** — a job the first termination signal skipped (primary or tooling) is
  reported BLOCKED (`RUN_ABORTED`), not as a transport error (SRS-OPS-008).
- **#119, #120** — the run report and traceability schema are 2.0: the `CANCELLED`
  outcome and its counts, and the effective/configured/Runner-declared concurrency
  bounds, are breaking changes under SRS-DATA-001's additive rule (SRS-OPS-008,
  SRS-DATA-001).
- **#123** — plain HTTP is refused to any host but the loopback, on both sides and
  whether or not a token is configured; the reference Runner refuses to serve
  plain HTTP on a non-loopback bind (SRS-IF-010). See C-4, R-10.
- **#124** — a requirement with `STATUS: Deleted` in the Runner's baseline is
  skipped before the partition, so a withdrawn, testable requirement is never
  UNCOVERED and the run is not failed for it (SRS-FUNC-018).
- **#125** — queued jobs start in submission order; `queue_position` is the real
  place in the line (draft SRS-PERF-005; the test is cited under SRS-INST-001
  until the SRS revision adds it).
- **#126** — the report's concurrency bound is the effective one (configured,
  lowered to the Runner's declared value), with the configured and declared values
  recorded beside it, and a declared 0 is refused (SRS-PERF-002, SRS-DATA-003).

## Contract 3.0 stack (2026-12-18) — FIXED

The review issues that needed a decision, decided by the project on
2026-12-18 (recorded as issue comments) and implemented in one stack:

- #159: contract 3.0: OpenAPI 3.1 nullability (no `nullable`), closed objects,
  `required` lists, bounds and formats, validated by the Reporter; deeper drift
  guard.
- #58: job input inline only (`{encoding, data}`), path inputs and
  `job_input.allowed_dirs` removed, `job_input.max_bytes` declared as
  `max_input_bytes` in `/version`.
- #144: a non-zero or missing `return_code` fails a spec that does not
  constrain it (own outcome row).
- #158: traceability matrix written from the specs when the Runner declares no
  documents.
- #161: declared API profile (`api_profile:`, `exercises:`, `sha256:` id) in
  evidence, report and QDP (SRS-FUNC-021).
- #53: `output.type` a closed enum derived from the workload type.
- #160: full queue 429 `QUEUE_FULL` + `Retry-After`; tool failures as null
  metrics with `tool_errors` (`TOOL_ERROR` removed); missing docs 503
  `DOCS_UNAVAILABLE`; contract text completed.
- #151: accuracy metrics per workload type as the ADD lists them, every 3.0
  output shape parsed (SRS-FUNC-017).
- #162: six synthetic built-in workloads with the loaded/executed/valid record
  (SRS-FUNC-022).
- #163: API coverage section in report and traceability (SRS-FUNC-023).

Report schema went 3.0 → 3.4 and traceability 3.0 → 3.2 in additive steps
within this stack; the optional traceability `note` of #158 landed without its
own bump and is covered by 3.1 (#161).

## End-to-end review stack (2026-12) — FIXED

The end-to-end review of 2026-12-17 (`dev` at `f8276c3`) filed #144–#168; this
stack fixes the ones that needed no decision. Details per issue are in
`IMPLEMENTATION.md`.

- **Runner:** a binary that never ran fails the job (#144, Runner side); hardened
  tool containers and allow-listed, read-only job input (#145); bounded output,
  queue, timeouts and idle connections (#146); strict configuration and
  constant-time auth on the real router (#147); no hangs, orphans or lost
  cancellations, graceful shutdown and startup sweep (#148); measurement
  accuracy — Valgrind input and exit, exact wall clock, content-keyed caches
  (#149); a metric-collector extension point (#167).
- **Reporter:** macro-averaged precision/recall/F1 (#150); specs that cannot be
  evaluated are refused at load (#152); `output.result_consistent` constraint
  (#153); JSON Schemas for config and spec (#164); Runner-side cancellation fails
  the gate, poll and signal errors kept (#154); credentials redacted from every
  output (#155); bounded memory (#156); atomic outputs and a `COMPLETE` marker
  (#157); traceability matrix content and provenance, schema 3.0 (#158, partly);
  operator progress per process step (#168).
- **Verification and release:** the fulfilment matrix counts only tests that ran
  and passed (#165); the binaries name their commit (#166, code part).

Still open, waiting for a decision: #144 (Reporter exit-code gate), #151, #158
(matrix without declared documents), #159, #160, #161–#163, #166 (GitHub
settings).

---

## Decisions needed (not obviously code-vs-doc)

### D-1 — Metric/constraint extensibility (SRS-FUNC-006 vs. F-H4)
**Decided: option 2.** The ADD review for PDR kept SRS-FUNC-006 and the open-namespace
design; implementation in SQT-SW-1 (issue #17). The options are kept below for the
record.

The code deliberately uses a closed vocabulary (`deny_unknown_fields` +
`Constraint::from_name`). Options:
1. **Accept & reword SRS-FUNC-006** to "extensible by recompiling the open-source
   workspace" (matches AD-012's compile-time-only stance). Cheapest.
2. **Add an open extension namespace**: a `custom.*` metric map on `JobMetrics`
   (kept separate from the strict known fields) plus a generic constraint kind, so
   a project can add a metric without editing the core enums.
Recommendation: decide with the SRS owner; (1) if extensibility is genuinely
out-of-scope for v1, (2) if third-party metrics are a real near-term need.

### D-2 — Runner-side concurrency (SRS-PERF-001)
The reporter must submit+poll concurrently (F-H3) regardless. Separately decide
whether the reference runner stays single-job (`Semaphore(1)`, valid per the SRS)
or gains bounded parallelism; document the chosen bound.

### D-3 — Config key naming remnants (from `TO_UPDATE.md`)
`SqtConfig` was never renamed to `ReporterConfig`, and `token_env` is flat rather
than nested under `runner.auth`. The architecture now documents the flat form as
the target, so this is cosmetic — close U-001's remainder and U-008 (`api/` →
`runner_api/`) as "won't do" unless there's a reason.

### D-4 — Level-C objectives for SRS-GEN-002
SRS-GEN-002 asks the SQT to enable qualification of the ML-L to ECSS level C.
At SQT-SW-0 it is inspected as "partly fulfilled, as planned", because no list
of the level-C objectives the SQT must cover exists yet. Derive that list from
SoW Annex A R06 and negotiation minutes Annex 1 Item 5, so later releases can
verify GEN-002 against it instead of by judgement.

---

## SQT-SW-0 release follow-ups (2026-11-19)

Left open by the `v0.1.0` release. The documents named here are in
[`qsmart-sqt-documentation`](https://github.com/ateleris/qsmart-sqt-documentation).

- **R-1** Sign-offs for SQT-SW-0. The TRR record
  (`doc/reviews/SQT-SW-0_TRR.md`) needs its date, participants, go/no-go and
  signature. The inspection and analysis notes (docs PR #6) need sign-off by a
  non-author: someone other than Manuel Stutz for CDR-001, DES-001, DES-002,
  DES-003 and PORT-002; someone other than Laszlo Etesi for GEN-001 and GEN-002.
- **R-2** The document cover still says "All rights reserved. Proprietary and
  confidential.", although the SoW (Appendix 1, §3.4) distributes SQT-SW-N
  including its documentation under ESA-PL Permissive v2.4 (SRS-DES-002). The
  fix is docs PR #7; merge it after the PDR and reissue the documents at their
  next issue. **Fixed** in docs #7 (merged 2026-11-19); the documents carry the
  new line from their next issue.
- **R-3** The CIDL does not list the software release. It is generated from
  `project_config.yml`, and `external_cis` has no field for a tag or commit.
  Either add SQT-SW-0 there with the tag and commit in the title, or extend the
  generator in `baseline`. SQT-TN-AP records source as "commit identifier;
  release tag" in the CIDL. **Fixed** in docs #8: SQT-SW-0 is an external CI
  with tag and commit in its title. Its section heading reads "SW - SW" until
  `SW` is added to `DOC_TYPE_REGISTRY` in the baseline.
- **R-4** `ci/release-notes.py` says each image must load with the ID in
  `IMAGES.txt`. That only holds on Docker's containerd image store; the classic
  store shows the config digest. The SRelD I1R1 lists both IDs. Fix the wording,
  or write both IDs into `IMAGES.txt`. **Fixed** in #34:
  `IMAGES.txt` records both digests and the notes explain which one applies.
- **R-5** `IMAGES.txt` of `v0.1.0` does not record the Docker Engine version of
  the build. The line that adds it is in PR #31, which is not merged. Take it
  over independently of GHCR. **Fixed** in #34, with the
  image store of the build.
- **R-6** Publishing the images to GHCR. The old PR #31 was closed: it was
  based on `main` from before the 2026-11-19 rewrite. Its workflow is carried
  over, adapted to the three-field `IMAGES.txt`, in #36 (merged). Still
  needed before it can push: an org admin grants `ateleris/qsmart-sqt` write
  access to container packages (GHCR answered `denied` on 2026-10-30 although
  the login succeeded), and the packages are made public. Not needed for
  delivery: the images are release assets.
- **R-7** cargo-audit warnings at `v0.1.0`, allowed by policy: `chrono`
  unmaintained (RUSTSEC-2026-0543) and `unsafe-libyaml` unmaintained
  (RUSTSEC-2024-0449), both in the delivered binaries; `rustix` unsound in
  `xattr` (RUSTSEC-2026-0486), test dependency only through `tempfile`. Look for
  maintained replacements before SQT-SW-1. **Fixed** in #49: `chrono`
  is replaced by `jiff` (UTC only), `serde_yaml_ng` and its `unsafe-libyaml` by
  the pure-Rust `serde-saphyr`, and `rustix` is updated to 1.1.6, which fixes
  RUSTSEC-2026-0486. cargo-audit reports no warning.
- **R-8** The SRS defines the `Generic` allocation as "constrains the
  Orchestrator-Runner API contract itself" (SRS-GEN-001 and the attribute
  table), but 13 of the 21 `Generic` requirements constrain the SQT or the
  project as a whole: GEN-001, GEN-002, FUNC-005, FUNC-022, DES-002, DES-003,
  QUAL-001, QUAL-002, QUAL-003, CDR-003, CDR-004, DATA-002, VAL-001. Proposal:
  widen the definition to "the Runner API contract, or the SQT and its delivery
  as a whole". This is an SRS change, so it goes to the ESA Technical Officer
  and the ML-L role at the SQT-SW-1 release planning (SQT-TN-AP, change
  control). Raise N-3 (SRS-PORT-002 to `Generic`) in the same change.
- **R-9** Known limitations of `v0.1.0` carried into SQT-SW-1, as recorded in the
  SRelD: FUNC-019 fan-out (F-M7), `repetitions` not sent (IF-002, F-M6), OpenAPI
  range and pattern validation (IF-007), Runner-declared metrics (FUNC-006,
  issue #17, D-1).
- **R-10** SRS-IF-010 (encrypted transport) is in the SRS but in no release of
  the SQT-TN-AP release plan, which predates it. It is also not implemented:
  the Orchestrator verifies TLS certificates (rustls), but it would send the
  bearer token over plain `http://` to any host, where IF-010 allows that only
  for the local host. Assign it at the SW-1 release planning; the fix is a
  configuration check that rejects a token with a non-loopback `http://` URL.
  **Implemented** in #42: a token with a plain
  `http://` URL to any host other than localhost is refused, in the
  configuration check and in `ApiClient::new`. #97 states the rule and its
  loopback exception in the contract, and #123 extends the refusal to a plain
  HTTP URL with or without a token and to the Runner's own bind address (a
  non-loopback plain bind is refused at startup). Still open: assigning IF-010
  to a release in the SQT-TN-AP plan (then `ci/requirements.csv`).

### Review of the SQT-SW-0 notes (docs PR #6, 2026-11-26)

From gewlar's review of the inspection and analysis notes. N-1 and N-2 are
code changes **required for SQT-SW-1 (`v0.2.0`)**; N-3 is an SRS change.

- **N-1, the binaries do not name their commit** (SRS-CDR-001). `--version`
  prints `sqt 0.1.0` / `sqt-runner 0.1.0`; the commit is found only through
  the tag. CDR-001 is fulfilled indirectly, but the hash is the more robust
  reference. Fix: embed the commit at build time and print it, e.g.
  `sqt 0.2.0 (6c5b2bb)`, in both binaries and in `/version` of the Runner;
  the build must still work from the source archive, which has no `.git`,
  so take the hash from the release build environment and fall
  back to `unknown` only outside a release build. Required for `v0.2.0`.
  Follow-ups in the documents: the SUM installation check (it quotes the
  `--version` output), the SRelD of `v0.2.0`, and the CDR-001 note of
  SQT-SW-1, which can then say "directly".
- **N-2, `hardware.type` is not checked against the contract** (SRS-IF-007).
  The contract allows `cpu`, `gpu`, `fpga`, `npu`, `other`. In
  `sqt-types`, `HardwareInfo::hw_type` is a `String` and
  `HardwareInfo::default()` sets `"unknown"`; all three example Runner configs
  set `type: x86_64`. The reference Runner therefore sends values the contract
  does not allow, and the Orchestrator accepts them, so its schema validation
  misses this field. Fix: make it an enum in `sqt-types`, so the Orchestrator
  rejects other values (IF-007, job recorded as infrastructure-failed) and the
  Runner rejects them when loading its configuration; set the examples to
  `type: cpu`; decide the value when the configuration has no `hardware`
  section (`other`, or make it required). Add a test that a response with an
  undeclared value is rejected. Check the other contract enums for the same
  gap. Required for `v0.2.0`. Follow-up: record it in the SRelD of `v0.2.0`
  as an anomaly of `v0.1.0`, fixed. **Fixed** in #87 (issue #56): an enum in
  `sqt-types`, `other` without a `hardware` section, examples set to `cpu`.
  The same gap in `JobAccepted.status` is closed too; `output.type` is left
  to #53.
- **N-3, SRS-PORT-002 is allocated to the Runner** but constrains the whole
  SQT distribution ("Target-hardware-specific behaviour shall not appear in
  the SQT distribution"): Orchestrator, shared types and reference Runner.
  Proposal: allocate it `Generic`, which fits once R-8 widens the definition.
  SRS change, raised together with R-8.

---

## SQT-SW-1 plan (2026-11-19)

SQT-SW-1 is `v0.2.0`, reviewed at the project-level CDR (about T0+8M, date to
be agreed with ESA after the PDR). Its SRS group per SQT-TN-AP: FUNC-005, 006,
010..015, 021..023; PERF-001..004; REL-001..004; OPS-001..008; HF-001, 002;
DATA-001..003; RES-001..003; MAINT-001, 002 (37 requirements). Delivery focus:
metric collectors, traceability matrix, verification-activity triggering,
operator guidance, performance and reliability; the fulfilment matrix becomes
authoritative.

State on `dev` at `f9c5639` (2026-11-20, after #38 to #47), from the test
metadata against SRS I1R2 (a requirement "has tests" when a test names it):

| State | Requirements |
|---|---|
| Has tests (23 of the 32 Test requirements) | FUNC-005, 010; PERF-001..004; REL-001..004; OPS-001, 002, 003, 005, 006, 007, 008; DATA-001..003; RES-001, 002; HF-001 |
| Feature work | FUNC-006 (Runner-declared metrics, issue #17, D-1); FUNC-011, 012, 013 (configuration-driven run, operator guidance, no manual steps); FUNC-014, 015 (verification activities through the Runner API, needs a contract change); FUNC-021..023 (API profile, representative workloads, profile coverage); RES-003 (bounded memory); HF-002 (end-user operability) |
| Verified by a note | Analysis: FUNC-006, MAINT-001, MAINT-002. Inspection: FUNC-015, OPS-004 |

Correction: an earlier version of this table listed FUNC-012 and FUNC-016 as
having no verification method. Both are Test in the SRS; the matrix script
misread them (a statement line starting with `[LINK:` ended the requirement
block early). Fixed together with P-2.

Steps, in this order:

- **P-1** Quick wins: write or tag the tests for OPS-002, OPS-003, OPS-007,
  RES-002 and HF-001.
- **P-2** Make the fulfilment matrix authoritative: run `ci/fulfilment-matrix.py`
  with `--srs` in CI, against the SRS of the docs repository at a pinned tag,
  so every requirement without a passing test shows up on each push.
  **Done** in #39, with a requirement list instead of
  the SRS: the docs repository is private, and a release must build from a
  clean clone without secrets (SRS-CDR-002). `ci/requirements.csv` holds UID,
  title, verification method and planned release, generated from the SRS and
  the SQT-TN-AP release plan by `ci/requirements-from-srs.py`; regenerate it at
  every new SRS or plan issue. Every push reports per release in the job
  summary; a release tag fails unless every Test requirement planned up to that
  release has a passing test or CI gate.
- **P-3** Carry-overs and robustness: IF-002 `repetitions` together with the
  Runner repetition loop (F-M6); FUNC-019 fan-out (F-M7); F-M1, F-M5, F-M10;
  SIGTERM cancelling in-flight jobs (OPS-008); `queue_position`; R-7.
  **Done**: #43 (fan-out), #44 (F-M1, F-M5, F-M10, `queue_position`),
  #45 (repetitions), with the review fixes #46 and #47. The SIGTERM item is
  replaced by C-3 below: SRS-OPS-008 does not require cancellation, so no
  contract change is needed; C-3 and the findings of #44 (C-5) are fixed in
  #48. R-7 is done in #49. #63 later added the cancel operation the second
  signal now uses (#119).
- **P-4** Features, after the PDR outcome and the release planning: FUNC-006
  (#17); FUNC-014/015 with the contract change; FUNC-021..023; FUNC-011, 013;
  RES-003; HF-002; N-1 and N-2 (review of the SQT-SW-0 notes), required for
  `v0.2.0` and independent of the planning.
- **P-5** Notes for the analysis and inspection requirements above, signed off
  by a non-author.

### Conformance check against the SRS and the ADD (2026-11-20)

The changes of #38 to #47 were checked against SRS I1R2 and the ADD (SQT-ADD,
docs tag `pdr`), which are authoritative. They conform: OPS-002, OPS-003 (the
part covering completed runs), OPS-007 (the part covering requirements,
reachability and authentication), RES-002, HF-001, IF-002, IF-010 (the
Orchestrator side), FUNC-019, REL-002, REL-004, PERF-004 and DATA-001, and the
ADD components C-ORC-03 and C-ORC-04 that carry them. REL-004 holds as the ADD
designs it: the Runner compares the runs' outputs, the Orchestrator only
records the Runner's `result_consistent`. The check found these deviations,
none caused by the recent changes:

- **C-1, pre-flight does not negotiate the contract version.** ADD LLR-017:
  pre-flight "validates the configuration, negotiates the contract version,
  fetches the Runner-declared requirements and confirms endpoint reachability
  and authentication". `preflight::preflight` fetches `/version` but does not
  apply the major-version check (SRS-IF-008) that a full run applies. Fix: run
  the same check in pre-flight. **Fixed** in #48: pre-flight reports
  "[FAIL] incompatible contract version" and fails.
- **C-2, no summary after an aborted run.** SRS-OPS-003 and ADD LLR-031: a
  summary of each specification's pass, fail or blocked state, the counts and
  the evidence location "at the conclusion of every run regardless of
  outcome". A run that stops before evaluation (contract version mismatch,
  failed requirement discovery) prints only "Run failed; evidence in …". Fix:
  print the summary with every specification as blocked. **Fixed** in #48: such
  a run writes its report and prints the summary with every specification
  BLOCKED, one outcome per declared constraint, the counts, the evidence
  location and the reason; the exit status stays 1.
- **C-3, a termination signal abandons the running jobs.** SRS-OPS-008 and the
  ADD (C-ORC-04): stop submitting, then "await completion or acknowledged
  cancellation of in-flight jobs". On a signal the Orchestrator stops polling
  and records the in-flight jobs as interrupted while the Runner keeps
  running them, which is neither. Fix: on the first signal stop submitting
  and keep polling the in-flight jobs to completion (each bounded by its job
  timeout, SRS-PERF-004); a second signal stops at once. This needs no contract
  change; a cancel operation stays optional. **Fixed** in #48: the first signal
  stops submissions and awaits the running jobs, which are evaluated; a second
  signal stops waiting; the run exits 2. The cancel operation #63 later added
  gives the second signal more: it cancels the in-flight jobs on the Runner and
  records them CANCELLED (#119), so none is left running there.
- **C-4, the reference Runner serves plain HTTP.** SRS-IF-010 (allocation
  Generic) and the ADD: the Runner API contract "shall be carried over TLS".
  The Orchestrator verifies certificates and keeps the token to HTTPS or the
  local host (#42, #46), but `sqt-runner` has no TLS listener, so a remote
  reference Runner can only be reached securely through a TLS-terminating
  proxy. Fix: a TLS listener in `sqt-runner` (certificate and key from its
  configuration), or document the proxy as the supported deployment.

  **Fixed** in #48: with a `tls:` section (certificate chain and key, PEM) the
  reference Runner serves HTTPS only, through rustls with the ring provider
  (no OpenSSL); certificate and key are loaded and checked at start-up.
  Without it, the Runner serves plain HTTP and logs a warning when bound to a
  non-loopback address. On the Orchestrator side, the optional
  `runner.ca_cert` lets it verify a Runner certificate issued by a private CA;
  certificates are always verified. #97 states the rule and its loopback
  exception in the contract, and #123 enforces it on both sides: the
  Orchestrator refuses a remote plain-HTTP URL, and the reference Runner
  refuses to serve plain HTTP on a non-loopback bind. Still open: assigning
  IF-010 to a release (R-10).
- **C-5, open review findings of #44** (reference Runner): job workspaces
  written by root-owned tool containers cannot be removed by the Runner, so
  F-M5's cleanup fails in a real Docker set-up (important); CPU normalisation
  divides by the configured target `hardware.cores` instead of the CPUs of the
  host that measured; `max_finished_jobs: 0` makes every job vanish on
  completion; the valgrind collector drops the leak figure when the binary
  under test itself exits with 125 to 127; the cppcheck "nothing checked"
  test depends on English message text; the workspace is removed on an async
  worker thread; `queue_position` can be off under simultaneous submissions.

  **Fixed:** a refused workspace removal falls back to deleting the content
  through a short-lived container of the configured run image (tool
  containers keep running as root), and a missing directory counts as
  removed; the removal runs on a blocking thread after the job's result is
  stored and its permit released; `max_finished_jobs: 0` is rejected at load;
  the CPU figure is divided by the configured `hardware.cores` if set (the
  count the Runner also reports), else by the CPU count of the Docker host
  that measured (`docker info`), else by the Runner's own, and a figure above
  what they can produce is logged before it is capped at 100; the
  valgrind collector relies on its XML report, not the exit code; the
  container counts the source files before cppcheck runs, so "nothing
  checked" no longer depends on cppcheck's wording; the queue order is
  assigned under the store's write lock, and `queue_position` is documented
  as the position in submission order, a close estimate of the start order.

Process for SQT-SW-1, not code:

- Release planning with ESA and the ML-L role (SQT-TN-AP rolling outlook).
  SRS change requests to raise there: R-8 (`Generic` allocation) with N-3
  (SRS-PORT-002 to `Generic`). Also assign
  SRS-IF-010 to a release (R-10).
- TRR at the start and the end of the release; lightweight CDR.
- ADD and SUM kept current with each feature (Definition of Done).
- Branching: work now goes to `dev` and reaches `main` at a release, with the
  release tag on `main`. SQT-TN-AP describes trunk-based development (feature
  branches into `main`), so describe the `dev` branch at its next issue.
  Protect `dev` like `main` if PRs into it should require green checks.

Afterwards, SQT-SW-2 (`v1.0.0`, QR): FUNC-016, 017 (implemented, tested),
CDR-004 (complete SUM and documentation), VAL-001, 002, and end-to-end QDP
generation on GR740 and GR765/NOEL-V emulation through target Runners.

---

## Documentation drift — FIXED in the 2026-07-03 pass

These were the doc/code mismatches found in the review; they were corrected while
producing this file:

- `ARCHITECTURE.md` §3 configs rewritten to the real `backend:`/`docker:` runner
  schema and the minimal reporter schema (removed the three fictional runner
  shapes and the nonexistent `ecss_level`/`reports.formats`/`ci_integration`/
  `logging` reporter sections); §3.2 validation rewritten to the real behaviour.
- §8 rewritten from the fictional `Target` trait to the real
  `ExecutionBackend`/`LifecycleBackend` abstraction + `backend:` factory; §8.5
  Docker section corrected to the per-tool-image model.
- §9 report section corrected: JSON/PDF(`printpdf`)/terminal/traceability/QDP are
  the real outputs; HTML marked deferred; Typst template code removed.
- §10 metric-extensibility rewritten (real Docker tool pipeline + backend seam);
  the closed-vocabulary tension is now documented as §10.2.
- §11 tech stack + project structure replaced with the real 3-crate workspace and
  actual dependencies; decision log AD-006/AD-010/AD-023 annotated.
- `IMPLEMENTATION.md` rewritten from the stale reporter-only plan to a current
  three-crate state description.

The OpenAPI `model`/`use_case` mismatch (F-H2) has since been fixed in the
contract file itself (`2e0fc77`).

## Documentation update — 2026-10-15

`ARCHITECTURE.md`, `IMPLEMENTATION.md` and this file were aligned with the PDR
documents: the moved requirement IDs, the term *workload type* (AD-025), the
API-profile qualification of SRS-FUNC-021 to SRS-FUNC-023 (`ARCHITECTURE.md` §4.7,
AD-028), the open-metric-namespace decision (§10.2, AD-029), and the status of the
findings above. `TO_UPDATE.md`, superseded since 2026-07-03, was removed.
