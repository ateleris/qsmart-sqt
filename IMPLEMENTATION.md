# SQT — Implementation State

**Status**: Working end-to-end (reporter + reference runner). First release
`v0.1.0` (SQT-SW-0) tagged and published on 2026-11-19; SQT-SW-1 (`v0.2.0`) in
progress on `dev`.
**Date**: 2026-12-18 (`dev` at `daa868b` plus the contract 3.0 stack: the
decided review issues #159, #58, #144, #158, #161, #53, #160, #151, #162 and
#163); checked against the approved SRS (REVISION 3) and the ADD
**Contract**: 3.0 (`job-api.openapi.yaml`); report schema 3.4, traceability
schema 3.2
**Tests**: 819 tests plus 10 Docker end-to-end tests, every one naming the SRS
requirement it verifies (or `none` with a reason); all CI gates green
(rustfmt, clippy, doc, supply-chain, test, e2e)

Every PR that changes behaviour updates this file in the same PR, including
this header.

---

## Scope of This Document

This document describes **what is actually implemented today**, crate by crate,
and how it maps to the target design in `ARCHITECTURE.md`. Where the
implementation diverges from the architecture or the SRS, the divergence is listed
in the "Known Gaps & Deviations" section below and tracked in detail in
`REVIEW_FINDINGS.md`.

> **History note**: earlier revisions of this file were a forward-looking *plan*
> for a single-crate `sqt-reporter` binary (phases T-001…T-076, a "local dev
> server" `sqt-server`, a reporter-side `MetricCollector` extensibility model).
> That plan is essentially complete, but the shape changed: the project is now a
> three-crate workspace, and measurement moved into a real `sqt-runner` server
> rather than the planned `sqt-server` stub. This document has been rewritten to
> describe the resulting system; the old task-by-task plan is preserved in git
> history if needed.

---

## Workspace Layout

Three crates (see `ARCHITECTURE.md` §11.3 for the full tree). How to build,
test, branch, tag tests and release is in `CONTRIBUTING.md`.

| Crate | Role |
|-------|------|
| **`sqt-types`** | Shared DTOs — the `job-api.openapi.yaml` contract expressed in Rust (`JobRequest`, `JobStatusResponse` with required `tool_errors`, `ToolError`, `JobMetrics`, `JobOutput`, `HardwareInfo`, `VersionResponse`, `DocsResponse`, `HealthResponse`, `ErrorResponse` with `QUEUE_FULL`/`DOCS_UNAVAILABLE`). Response DTOs use `#[serde(deny_unknown_fields)]` (SRS-IF-007). |
| **`sqt-reporter`** | The client CLI (the SRS "Orchestrator"): loads config + specs, runs the session protocol, submits/polls jobs, evaluates constraints, computes accuracy/precision client-side, writes reports + traceability + QDP. |
| **`sqt-runner`** | The reference SQT Runner: an `axum` server that executes the binary-under-test in Docker tool containers and measures it. Also ships `bin/test_binary.rs`, a configurable fixture. |

---

## sqt-reporter — Implemented

- **Config** (`config/`): `SqtConfig` (`project`, `test_specs.files`, optional
  `api_profile`, optional `workloads`, `runner`, `report`); validates before any network call;
  resolves relative paths (including the `api_profile` path, loaded and
  validated at config load, SRS-FUNC-021); rejects
  empty required fields, bad URL scheme, a `runner.url` carrying a user name or
  password (credentials belong in `token_env`; SRS-OPS-005), empty spec list,
  and a set-but-empty
  `token_env` (SRS-FUNC-002, SRS-IF-006), out-of-range runner settings
  including `runner.max_response_bytes` (#156), and a plain `http://` Runner
  URL to any host but the local one, whether or not a token is configured
  (SRS-IF-010). Optional
  `runner.ca_cert`: a PEM CA certificate trusted, in addition to the public
  roots, for an `https://` Runner whose certificate comes from a private CA;
  parsed as an X.509 certificate at load, and refused with an `http://` URL.
  Unknown keys are refused at every level (`deny_unknown_fields`), naming the
  key instead of silently ignoring it.
- **Self-describing schemas** (`schema.rs`, `schemas/`): JSON Schemas (draft
  2020-12) for `sqt-reporter.yaml`, `*.sqt.yaml` and the declared API profile,
  generated with `schemars` from the types the loaders deserialise; every field
  has a description, defaults and loader bounds, units, and the allowed values
  of the workload, mode, instrumentation, operator and metric enumerations
  (metrics from the single `constraint::METRICS` list). `sqt schema
  <config|spec|api-profile>` prints them, committed copies under `schemas/`
  (`sqt-reporter`, `sqt-spec`, `sqt-api-profile`, `sqt-workload`) are checked against the
  generated output, and every example validates against its schema
  (SRS-FUNC-013, SRS-FUNC-021).
- **Spec loading** (`specs/loader.rs`): refuses unknown keys, so a misspelt
  `use_case` is an error rather than a fan-out; reads only the files in
  `test_specs.files` — no directory scan (SRS-MAINT-002). A file's metadata is
  checked against the 64 MiB spec-file size budget before it is read whole; all
  listed files are loaded and every file's every validation error is reported
  at once. Parses `use_case`, `input` (contract 3.0 inline input: `{ file:
  <path relative to the spec file> }`, read as bytes and sent as `utf8` if
  valid UTF-8 else `base64`, or `{ text: "..." }` sent as `utf8`; a plain
  string path is refused with a message explaining the 3.0 change), optional
  `repetitions`/`warmup_repetitions`/`mode`/`timeout_secs` (sent with the job,
  SRS-IF-002; specs that differ in them run as separate jobs),
  `instrumentation: [...]` (one tooling job per requested instrumentation,
  #103), `exercises: [...]` (API-profile element ids, validated against the
  configured `api_profile`; an unknown id or `exercises` without a profile is
  refused with the spec file, UID and id, SRS-FUNC-021), `constraints`, and
  `precision_reference`/`precision_tolerance` + `reference_outputs` (one entry
  per input item in the per-entry shape of the workload's output type,
  `confidence` optional in references; validated at load time, #151). Load-time
  validation refuses non-finite thresholds (including unit-conversion overflow),
  fractional thresholds on integer-count metrics, booleans for numeric metrics,
  a numeric threshold or an ordering operator on the boolean metric
  `output.result_consistent` (`eq`/`ne` only), out-of-range `timeout_secs`/`repetitions`/
  `warmup_repetitions` (contract bounds), a spec timeout whose 10 % margin (at
  least 1 s) reaches `runner.job_safety_timeout_secs`, negative or non-finite
  `precision_tolerance`, `precision_reference` without `precision_tolerance`
  (and vice versa), an `ml.output_within_tolerance` constraint without
  `precision_reference` or tolerance, empty reference lists, a blank `requirement_uid` (whitespace is
  trimmed), and infeasible percentile/mode combinations (p50/p95/p99 need 2/20/
  100 latency-mode repetitions; `throughput_fps` needs throughput mode).
  An accuracy constraint (`ml.accuracy`, `ml.f1_score`, `ml.precision`,
  `ml.recall`, `ml.mse`, `ml.mae`, `ml.r2`, `ml.mape`, `ml.map`, `ml.iou`)
  without `reference_outputs` is not refused: the loader warns and the run
  records the constraint as failing with an explanatory message (SRS-FUNC-017).
  A metric that does not apply to the declared `use_case` (or a
  workload-specific `ml.*` metric in a fan-out spec without `use_case`) is
  refused at load time (#151).
  Unit-suffixed
  constraint values (`100ms`, `2MB`, `512 KB`) are normalised at load time
  (partial SRS-FUNC-004 — see gaps). A spec without `use_case` is expanded into
  one spec per workload type of the ML Space Profile, so one job runs per type
  (SRS-FUNC-019).
- **Representative workloads** (`workloads/`): the built-in workload set
  (SRS-FUNC-022): one small synthetic workload per workload type in the
  top-level `workloads/` directory, embedded into the binary with
  `include_str!`. A workload file has the spec format with `workload_id` and a
  mandatory `use_case` instead of `requirement_uid`, and requires
  `reference_outputs`; validation is the specification validation (constraints,
  units, reference shapes, `exercises` against the API profile). Config:
  `workloads: { builtin: all | none | [workload types], extra: [files] }`
  (absent = `none`, extra paths relative to the config, unknown types and
  duplicate `workload_id`s refused). Workload jobs share the session job
  pipeline (a workload and a spec with the same type/input/measurement share a
  job); each is evaluated into `RunResult.workloads` with the triple `loaded`
  (job completed or timed out — not the never-ran `EXECUTION_ERROR` case),
  `executed` (complete with return code 0), `valid` (outputs parse as the
  output type's shape, one entry per input entry) and its constraint outcomes.
  They are reported in `report.json`'s `workloads` section (schema 3.3), the
  PDF, the terminal summary and per-workload outcome evidence, never in the
  results/requirements or the traceability matrix; a failing workload fails the
  gate (exit 1).
- **API-profile coverage** (`coverage.rs`, SRS-FUNC-023): when an API profile
  is configured, the `api_coverage` section of `report.json` (schema 3.4) and
  of `traceability.json`/`traceability.txt` (schema 3.2), the PDF and the
  terminal summary list every profile element in profile order:
  `exercised: true` with an aggregate `outcome` and the `exercised_by` items
  (each specification by requirement UID — combined over its results — or
  workload by `workload_id` that declares the element in `exercises` and was
  executed, with its outcome `PASS`/`FAIL`/`INFRA_ERROR`/`NOT_SUPPORTED`/
  `CANCELLED`), or `exercised: false` with `not_exercised_reason`
  `not_declared` ("not declared by any specification or workload") or
  `declared_not_executed` ("declared but not executed (blocked/cancelled/
  skipped)") and the `declared_by` items. An item was executed unless it was
  cancelled, blocked or skipped. The aggregate outcome ranks `FAIL` >
  `INFRA_ERROR` > `NOT_SUPPORTED` > `CANCELLED` > `PASS` (the traceability
  ranking). The section carries `elements_total`, `exercised` and
  `not_exercised`; it is absent without a profile, present in a blocked run
  (every element `declared_not_executed` or `not_declared`), and never changes
  the exit code: coverage is reported, not gated (AD-028).
- **Declared API profile** (`api_profile.rs`): optional `api_profile: <path>`
  in `sqt-reporter.yaml` pointing at a version-controllable YAML file
  `{name, version, elements: [{id, description}]}` (unknown keys refused,
  non-empty name/version, at least one element, non-empty unique ids). Its
  stable identifier is `sha256:<hex>` of the canonical JSON (RFC 8785) of the
  parsed profile, unchanged by formatting or comments (SRS-FUNC-021). Every
  run copies the profile file byte for byte into `evidence/api_profile/` with
  its SHA-256 in the manifest, records `provenance.api_profile` (`name`,
  `version`, `id`, `element_count`) in the report and traceability matrix and
  prints it in the PDF and terminal summary; pre-flight prints its name,
  version and id. The Reporter treats the elements as opaque names.
- **Constraint evaluation** (`constraint/`): typed `Constraint`/`Op`/`Value`;
  closed metric vocabulary via `Constraint::from_name`. `eq`/`ne` compare with a
  relative tolerance of 1e-9 and an absolute floor of 1e-12 near zero; the other
  operators compare exactly. Missing metric → failing outcome (SRS-REL-002);
  zero-constraint spec → FAIL (SRS-REL-001). A spec that does not constrain
  `return_code` itself gets an implicit exit-code gate on the primary job's
  `return_code`: a non-zero or missing code fails it, reported as its own
  `return_code == 0` outcome in the report, PDF and traceability matrix; a spec
  that constrains `return_code` is decided by that constraint alone (#144).
  `output.result_consistent`
  (SRS-REL-004) is the Runner's own indicator from the job response's `output`
  block, compared as a boolean with `eq` or `ne`; the SQT never compares outputs
  itself, and a response without an `output` block leaves it unavailable.
- **API client** (`api/client.rs`): `submit_job`, `get_job_status`,
  `wait_for_job`, `cancel_job`, `get_version`, `get_docs`; polling cadence from the
  `poll_interval_*` config (SRS-PERF-003); bounded transient-error retry
  distinct from polling backoff, never resending a submission that may have
  reached the Runner, with retry back-off capped at 60 s (SRS-FUNC-020); an
  idle timeout (`runner.request_timeout_secs`) for headers and between body
  chunks plus an overall deadline derived from it and
  `runner.max_response_bytes`, so a large but steadily streaming body
  succeeds while a stalled or endless one ends (#156); every response body is
  read chunk by chunk up to `runner.max_response_bytes` (default 256 MiB) and
  a larger body fails the request with an infrastructure error naming the
  limit, without parsing it (#156); bearer token
  wrapped in a `Redacted`
  newtype (SRS-OPS-005). A job the Runner reports `failed` is returned to the
  caller and recorded with the Runner's error `code`, message and `details`
  (SRS-IF-003, SRS-REL-003). A job that stays non-terminal past its bound (its
  queue wait, or the safety bound for a running job) is returned as a
  `JobWaitExpired`, so the orchestrator can cancel it on the Runner (#115).
  A submission refused with 429 `QUEUE_FULL` (full Runner queue, #160) waits the
  `Retry-After` seconds (or the retry back-off when the header is absent), capped
  at 60 s, logs each wait at info level and resubmits; the waits do not count
  against `retry_max`, and past `runner.job_safety_timeout_secs` the submission
  fails with a message that the Runner's job queue stayed full (keeping the
  Runner's `QUEUE_FULL` code). Redirects are not followed: the client contacts
  only the configured Runner URL (SRS-RES-002). Responses are validated against
  the contract's closed objects and enums (deserialisation), `JobMetrics`
  requires every contract key (a missing key is an error, `null` is "not
  measured"), and `validate_job_status` rejects out-of-range metric counts and
  percentages, a `hardware.clock_mhz` below 0, malformed RFC 3339 timestamps,
  a wrong `job_id` and an `output.type` that differs from the mapping for
  `use_case` (unknown enum values fail deserialisation) as a schema violation
  (SRS-IF-007, #53); the affected job is an
  `INFRA_ERROR` with the discrepancy in its message. At the most verbose log level
  every request and response payload is logged, with the token redacted
  (SRS-OPS-002). Only the submit and cancel responses, every non-2xx/error
  response and each job's final status response are recorded for evidence;
  intermediate `queued`/`running` polls are not persisted (#156). Every Runner
  response body is redacted as soon as it is read
  (`[REDACTED]` in place of the bearer token, and its JSON-escaped form) before
  it is recorded for the evidence store, parsed or quoted in an error
  (SRS-OPS-005); without a token the bytes are unchanged. URL userinfo is
  refused at config validation and stripped defensively wherever a URL is saved
  or printed (provenance, evidence metadata, logs, error messages).
- **Orchestrator** (`orchestrator/mod.rs`): version-compatibility gate at session
  start and in pre-flight (SRS-IF-008): it accepts exactly the contract version it
  was built for (`SUPPORTED_API`, 3.0) and refuses any other major.minor and
  malformed versions (#116, #127); refuses a specification whose inline input
  exceeds the Runner's declared `max_input_bytes` right after the version
  check and before any job is submitted (pre-flight reports it too), with a
  message naming the spec, the decoded size and the limit (#58); groups specs
  by (workload type, inline input, measurement settings) into jobs; submits
  and polls the
  jobs concurrently, holding a permit from submit to completion under a bound
  that is the configured `max_concurrent_jobs` lowered to the Runner's declared
  `max_concurrent_jobs` (default 8, SRS-PERF-001/002), then evaluates; INFRA_ERROR outcome category,
  including a failed submit, that does not abort the run (SRS-OPS-006); a tool
  that failed or timed out leaves its metrics null and a `tool_errors` entry on
  the job response: a constraint on such a null metric fails naming the tool and
  reason and the tool errors are recorded per spec in report.json and the PDF
  (#160); a `GET /api/v1/docs` 503 `DOCS_UNAVAILABLE` stops the run before any
  job with the message "the Runner's requirement documents are unavailable: …"
  and the blocked-run report (exit 1), as pre-flight fails too (#160); after a
  successful primary job, one tooling job per instrumentation a spec needs
  (valgrind, asan, gprof, coverage), and NOT_SUPPORTED for one the Runner
  refuses at submission (400 VALIDATION_ERROR); a spec without a `return_code`
  constraint gets an implicit `return_code == 0` gate on its primary job's
  binary run, appended as its own outcome (a non-zero or null code fails the
  spec, #144), while a spec that constrains `return_code` is decided by that
  constraint alone; a job that runs past the
  Reporter's safety bound (`runner.job_safety_timeout_secs`, default 4 h) or waits past
  `runner.queue_timeout_secs` is cancelled on the Runner and recorded as an
  infrastructure error, since the Runner's own timeouts end a job first (#115);
  on a first SIGTERM/Ctrl-C it stops
  submitting and awaits the jobs already running, which are evaluated, and a job it
  skipped (primary or tooling) is reported BLOCKED, not as an infrastructure error (#118);
  a submission in flight during that signal is cancelled on the Runner as soon as the
  Runner accepts it and reported CANCELLED (#154);
  groups specs into jobs in the order their first specification appears in the
  spec list, so job order, evidence numbering and report rows are deterministic
  for the same inputs (#157);
  a second signal stops waiting and cancels the jobs still in flight on the Runner
  (the cancel and its polls bounded by the 30 s settle window), which are reported as
  CANCELLED, counted apart from infrastructure errors — and a failed cancel is still
  CANCELLED with the cancel error in the evidence (#119, #154);
  the partial run is persisted and the exit status is 2
  (SRS-OPS-008). The signal handlers are installed once for the whole run, so the
  second signal is not lost, and a third signal (or the settle window passing)
  exits at once with code 2 (#154). A Runner-side cancellation in a run that was
  not signalled fails the gate (exit 1): `Summary::is_gate_failure` knows whether
  the run was interrupted and `report::exit_code` is the single 0/1/2 mapping
  (SRS-OPS-001, #154).
  Polling replies are validated against the requested job id (SRS-IF-007, #154); a poll
  failure that is not a bound expiry preserves the Runner's error code and attempts a
  bounded cancel on the Runner before returning it; the reporter config bounds every
  duration setting and deadlines use `checked_add` (#154).
  Pre-flight also validates spec files, reports
  unit-reconciliation warnings and runs the same requirement-coverage gate
  against the discovered requirement set, so it fails exactly when a run would
  be blocked before submitting a job (SRS-OPS-007). With no Runner documents
  pre-flight still passes and prints a warning that the traceability matrix
  will be built from the project's specifications only (#158).
  A run that stops before evaluation (incompatible contract
  version, failed discovery, or an UNCOVERED requirement after discovery) still
  writes its report and prints the summary with every specification BLOCKED
  (SRS-OPS-003); its provenance names the Runner when `/version` answered, and
  if a termination signal had arrived it exits 2 like any interrupted run. A
  stop after discovery carries the requirement set and discovery record
  through `RunStopped`, so the blocked report keeps its `discovery` block and
  the matrix is written with `Uncovered` rows (#158). It emits the operator
  progress signal of every process step it performs (see **Progress** below,
  SRS-FUNC-012).
- **Progress** (`progress.rs`, SRS-FUNC-012): the qualification process of
  SRS-SEC-003 is a `Step` enum in run order — configuration and specifications
  (activity 2), Runner contract version check, requirements discovery and
  baseline (activity 1), specification coverage check, job execution and
  measurement (activity 3), external verification-activity triggering
  (activity 4, `NOT PERFORMED`, #62), API-profile qualification (activity 5,
  `NOT PERFORMED`: its results are reported through the API profile, workload
  and API-coverage sections rather than a separate step, #161-#163),
  constraint evaluation (activities 6 and 7) and
  report/evidence/traceability/QDP (activity 8). The activities with no
  separate action of their own stay in the step list and get a `NOT PERFORMED`
  line where the run reaches them, never silently skipped. Each step emits one line
  at INFO — `step 3/9 Requirements discovery and baseline (SRS-SEC-003
  activity 1): OK — …; next: step 4/9 …; no action needed` — naming the step,
  its outcome and the next step, the required intervention, or (for a step
  that stops the run) the intervention alone: a blocked coverage check names
  the uncovered UIDs and the spec file to add, a failed job names the Runner
  health and logs, a failed output write names the evidence directory. While
  the jobs run, every job emits a line as it finishes (not after all have
  finished) and a periodic line (`N of M job(s) done, K running, Q queued`)
  goes out every 30 s. `preflight` emits the same lines for the steps it
  performs (configuration and specifications, version check, discovery,
  coverage check) and
  ends with `next: end of pre-flight — no job was submitted`.
- **Accuracy/precision** (`accuracy/`): client-side `ml.*` metrics and
  element-wise precision comparison against spec-declared references
  (SRS-FUNC-016, SRS-FUNC-017), keyed on the contract's `output.type`
  (`OutputType`, #151) and parsing every per-entry shape contract 3.0 documents:
  `classification_labels` `{label, confidence}`, `bounding_boxes` arrays of
  `{label, confidence, x, y, w, h}`, `segmentation_masks` base64 PNG,
  `regression_values` numbers and `timeseries_predictions` arrays of numbers
  (arrays of arrays). Classification reports accuracy plus **macro-averaged**
  precision, recall and F1 from a per-class confusion matrix over the union of
  true and predicted labels; a missing prediction counts as wrong and stays in
  the denominator. Object detection reports `ml.map` (mAP at IoU 0.5 over the
  reference labels, greedy best-IoU matching, all-point interpolated
  precision-recall envelope) and `ml.iou` (mean best same-label IoU per
  reference box). Regression reports MSE, MAE and R² (constant reference: 1.0
  when perfect, else 0.0); time-series reports MSE, MAE and MAPE as a fraction
  (unavailable when a reference value is 0); pixel segmentation reports
  `ml.iou` as the mean mask IoU over non-background pixel labels (the ADD lists
  no metric for pixel segmentation — decision #151, `png` decodes the masks).
  An unparseable output or reference, an empty output, a length/shape mismatch
  or an extra prediction fails the output type's `ml.*` constraints with a
  message naming the entry and expected shape (SRS-REL-002), never a silent
  pass. Precision compare recurses into nested arrays to any depth (shape
  mismatch is outside tolerance).
- **Baseline** (`baseline/`): parses the requirement documents the Runner
  declares (`GET /api/v1/docs`), drops requirements with `STATUS: Deleted`
  (withdrawn ones need no specification and are not in the matrix), classifies
  the rest by verification method and keeps the documents and attachments
  verbatim as evidence. A duplicate UID across documents is kept once, logged
  as a warning and recorded in `discovery.duplicate_uids` (#158). A failed
  fetch stops the run before any job is submitted; an empty requirement set
  (decided by the requirement count, not the document count) proceeds with a
  diagnostic and keeps the empty set so the traceability matrix is still
  written from the project-declared specifications (SRS-FUNC-018, #158).
- **Evidence / report / traceability** (`evidence/`, `report.rs`,
  `traceability/`, `outputs.rs`): one directory per run (`runs/<run_id>/`),
  Runner responses kept as evidence — submit and cancel responses, non-2xx/
  error responses and each job's final status, never every intermediate poll
  (#156), with the file extension picked from the response Content-Type, in
  arrival order without the O(R²) manifest recount (stored with the bearer
  token replaced by `[REDACTED]`, the manifest SHA-256 computed over the stored
  bytes) — and per-spec outcomes as evidence (each with `schema_version`) with a
  SHA-256 manifest; every evidence and output file is written atomically
  (temporary file in the same directory, `fsync`, rename, #157), colliding
  sanitised evidence names get a numeric suffix so the manifest has no
  duplicate ids, and a run directory ends with a `COMPLETE` marker (run id +
  manifest SHA-256) written last and only when every output was written;
  `Report` (schema 3.4, #158/#160/#161/#162/#163) with run id, manifest, per-spec evidence ids and
  workload type, specification and requirement counts (cancelled and
  not-supported counted apart), and
  provenance (SRS-DATA-001/003) carrying the SQT build stamp (`sqt_version`:
  crate version, `git describe` and commit, #166), project name/version, the
  sanitised config summary and the declared API profile record when configured
  (`name`, `version`, `id`, `element_count`, SRS-FUNC-021); each spec entry carries its measurement settings
  (`repetitions`, `warmup_repetitions`, `mode`) and the always-empty
  `target.binary` is gone (#158); when the Runner declared no requirement
  baseline the report carries a `note` and the PDF and terminal summary print
  it (#158); an `INFRA_ERROR` or `CANCELLED` spec reports
  one outcome per declared constraint with its metric, operator and threshold
  (SRS-FUNC-009, #158); `target.result_consistent` is taken from the primary job
  response and combined over the requirement's jobs (all true → true, any false →
  false, otherwise null), so a tooling or unavailable-metric outcome cannot hide
  it (SRS-REL-004); per-spec `tool_errors` (the tools that could not measure and
  why, #160) are serialized when present and printed in the PDF; a failed evidence or
  output write is an infrastructure failure collected in
  `summary.output_errors`, which fails the gate (exit 1, or 2 if interrupted)
  while the remaining outputs are still written (#157); the optional
  `api_coverage` section when an API profile is configured (SRS-FUNC-023,
  #163); JSON + PDF (`printpdf`, long lines word-wrapped) + terminal outputs;
  dual-audience traceability
  matrix (schema 3.2) built from the report and the requirement set as the
  union of declared requirements and result UIDs — `unclassified` and
  `project_declared` rows included, a compliant-by-declaration requirement's
  spec results shown and a `FAIL` counted, per-requirement constraint values
  and measurement settings, and the report's provenance — with the JSON and
  text rendered from one shared fact set (#158, SRS-FUNC-010/018,
  SRS-DATA-002/003); without Runner documents the matrix is still written and
  every row is `project_declared`, one per requirement UID of the project
  specs with that spec's outcome, plus a `note` that no requirement baseline
  was available so coverage against it could not be checked (#158); the
  `qdp.zip` includes it as usual (streamed entries, ZIP64, unreadable entry
  fails the archive).
- **Build stamp** (`build.rs`, `build_info.rs`): the commit and `git describe
  --tags --always --dirty` are stamped at build time into `sqt-reporter`, so
  `sqt --version` prints `0.1.0 (v0.2.0-3-g4f2a1b3, commit 4f2a1b3c…)` and the
  report's `provenance.sqt_version` records the same string (SRS-CDR-001,
  SRS-DATA-003). The values come from `SQT_BUILD_DESCRIBE` /
  `SQT_BUILD_COMMIT` when set (the CI build image has no git, so the release
  workflow passes them), else from git, else `unknown` (a source archive); the
  decision is `sqt_types::build_info::resolve`, tested without git, and the
  build script re-runs only when HEAD, its ref or the tags change, or an
  override changes (#166).
- **CLI** (`cli.rs`, `main.rs`, `signals.rs`): `sqt run` and `sqt preflight` (also
  `run --preflight`); exit codes 0/1/2 via `report::exit_code`, stated in
  `sqt run --help` (SRS-HF-001); the `-o` target is validated at startup before
  any job is submitted (parent exists, writable, not a directory; the copy is
  done last) and terminal output goes through a locked-stdout writer that
  ignores `EPIPE`, so a closed stdout never turns 0/1/2 into a panic's 101
  (#157). The signal handler lives in `signals.rs`, takes
  its termination signals from one channel for the whole run, and its exit
  action is injectable so the handlers are tested without real signals. `-v` and `-vv` raise the log level on top of `RUST_LOG`, `-q` logs only
  warnings (SRS-OPS-002). The end-of-run summary lists every specification,
  the specification, requirement and constraint counts and the run directory
  (SRS-OPS-003).

## sqt-runner — Implemented

- **Server** (`main.rs`, `handlers.rs`): axum routes `POST /api/v1/jobs`,
  `POST /api/v1/jobs/{id}/cancel`, `GET /api/v1/jobs/{id}`, `GET /api/v1/docs`,
  `GET /api/v1/version`, `GET /api/v1/health`, built by one `handlers::router`
  that `main.rs` serves and the tests exercise route by route (#147).
  Bearer-token middleware on every route except `/health`
  when `auth.token_env` is configured, 401 otherwise (SRS-IF-006); without a
  token, auth is off with a startup warning. `GET /api/v1/version` (and
  `/api/v1/health`) report `runner_version` as the crate version with the
  binary's build stamp — `0.1.0 (v0.2.0-3-g4f2a1b3, commit 4f2a1b3c…)`, from
  `build.rs` / `build_info.rs` like the reporter's (SRS-CDR-001); the
  Orchestrator records it verbatim (SRS-DATA-003). The token has its surrounding
  whitespace trimmed (a trailing newline), an unset or blank variable stops
  startup, both tokens are compared in constant time (`subtle`) and the
  `Bearer` scheme is matched case-insensitively with one or more spaces after
  it (#147). In-memory job store; accepted jobs
  enter one FIFO queue under the store lock and a single dispatcher starts them
  in submission order (SRS-PERF-005), taking an execution slot before each
  start, so a job's reported `queue_position` is its real place in the line;
  one job at a time (`Semaphore::new(1)`); blocking work runs on
  `spawn_blocking`. A job's working directory is removed when it finishes, and
  only the newest `max_finished_jobs` finished jobs are kept (default 1000).
  The waiting queue is bounded by `max_queued_jobs` (default 64, counted under
  the store lock): a submission beyond it is refused with **429 `QUEUE_FULL`**
  and a `Retry-After` header in seconds (1 s), creating no job (#146, #160).
  `timeout_secs` is validated against `max_timeout_secs`
  (default 86400, 24 h) at submission; job deadlines use checked arithmetic, so
  a huge value cannot panic. `GET /api/v1/docs` caches the scanned, encoded
  response and rebuilds it when a file's size or mtime or the directory listing
  changes (#146); `.sdoc` is matched in any letter case and symbolic links to
  files are followed, a link that cannot be resolved being logged and skipped
  (#147). A configured docs directory that is missing or cannot be read answers
  503 `DOCS_UNAVAILABLE` (distinct from the valid 200 empty set of a Runner with
  no docs directory or an empty one, #158), while `/health` keeps saying
  `degraded` (#160). A refused submission answers an `ErrorResponse`: an unreadable
  or oversized body is 400 `VALIDATION_ERROR` or 413 `PAYLOAD_TOO_LARGE`,
  `timeout_secs: 0` or above the maximum and an out-of-range `repetitions` are
  400, and an instrumentation the backend cannot provide is 400 (SRS-FUNC-005,
  SRS-REL-003).
- **Job lifecycle, shutdown and health (#148).** Every outbound call has a
  timeout: Docker queries, kills and removes (10 s), container runs (their own
  timeout and the job's cancel flag on a 100 ms poll), and SonarQube HTTP
  calls (connect 5 s, request 10 s by default, configurable and capped by the
  job's deadline; the job's cancel flag is checked while waiting). Containers
  are named deterministically per job (`sqt-<job id>-<n>`) and carry the
  `sqt.runner=<workspace path>` label; on cancel, timeout or failure the
  container is killed and `docker rm -f` is retried briefly by name, so a
  cancel during create leaves no orphan, and `docker kill`/`rm` errors are
  logged. The execution permit is released only after workspace cleanup. Every
  cancellation window ends `cancelled` (during workspace creation, in an
  instrumentation tool after a failed primary run, or on a failure before the
  result is stored); a complete result wins over a cancel that arrives after
  completion (the cancel is too late, and a finished job is left as it is).
  SIGTERM/SIGINT stops accepting jobs, stops the dispatcher (further
  submissions are 500 `INTERNAL_ERROR`), marks queued jobs `cancelled`, sets
  the running job's cancel flag, waits at most 30 s for cleanup and exits 0.
  Startup removes this Runner's leftover `sqt-*` containers (by label) and
  stale workspace directories. `GET /api/v1/health` re-checks the backend:
  Docker is asked at most every 10 s (`docker info`, 3 s bound), and a missing
  run image makes it `degraded`; a job submitted without a run image is 400
  `VALIDATION_ERROR`.
- **Config** (`config.rs`): `backend:` discriminant + `docker:` section (tools +
  optional build step + `container` limits), `binary`, `workspace`,
  `max_finished_jobs`, `max_queued_jobs`, `max_timeout_secs`, `output_limits`,
  `job_input.max_bytes` (largest decoded inline input, default 64 MiB,
  declared as `max_input_bytes` in `GET /api/v1/version`; the old
  `job_input.allowed_dirs` path allow-list is gone and a stale config naming
  it is refused at load, #58), `hardware`, `runner_hardware`, optional `docs`,
  optional `auth` and `tls`. Every config struct carries
  `deny_unknown_fields`, so a misspelt key — a typo in `auth:` above all — is a
  startup error rather than a silently ignored line (#147). All
  paths resolved to absolute at load; the numeric bounds must be at least 1
  (`job_input.max_bytes` may be 0, refusing every non-empty input);
  `runner_hardware.target_id` must not be blank (the report's target hardware
  identifier, SRS-DATA-003) and `hardware.cores` must be at least 1 when set
  (it is reported verbatim and divides `cpu.avg_normalized_pct`, #147).
- **Execution backend** (`executor/`): object-safe `ExecutionBackend` +
  ergonomic `LifecycleBackend` (prepare/run/collect/teardown) with a blanket impl;
  `DockerExecutor` is the shipped backend; `build_executor` factory keyed on
  `backend:`.
- **Collector extension point** (`collectors/`, SRS-FUNC-006(b),
  SRS-MAINT-001): the `Collector` trait (name, scope — always or an
  instrumentation, the images/config it needs, failure mode, `collect` returning
  metric values keyed by `JobMetrics` wire name plus optional inline evidence) and
  one registration list in `collectors/mod.rs` (`collectors!`). The executor
  iterates over the registry; `collectors::metrics_from_collected` maps all values
  into `JobMetrics` in one place by wire name (serde with `deny_unknown_fields`).
  A new collector that reuses an existing metric name is one new file plus one
  registration line; a new metric name still needs a `JobMetrics` field and a
  Reporter constraint name until the open namespace of #17. Both extension paths
  are documented in `sqt-runner/EXTENDING.md` (linked from README and
  ARCHITECTURE.md); path (a), Runner-declared metrics over the API, is not
  available yet and tracked in #17.
- **Container hardening and untrusted input** (#145): every `docker run` —
  timed runs, instrumentation tools, build step, preflight binary check and the
  workspace clean-up — carries `--cap-drop ALL`, `--security-opt
  no-new-privileges`, `--user` (the Runner's uid:gid unless
  `docker.container.user`), `--memory` (default 8192 MiB), `--pids-limit`
  (default 1024), `--cpus` when configured, and `--network` (default `none`,
  SRS-RES-002). Only the per-job workspace is mounted writable; the binary's
  directory, build sources, include directories and the workspace's `input/`
  directory (the job's inline input) are mounted `:ro`. A job's `input` arrives
  inline (`JobInput` `encoding` + `data`, contract 3.0): the Runner decodes it
  at submission to check it against `job_input.max_bytes` (400
  `VALIDATION_ERROR` naming the size and limit when too large, and an invalid
  base64 payload is refused there too), then writes the decoded bytes to
  `<workspace>/input/input.bin` and passes it to the binary per
  `binary.input_mode` (stdin, path argument or env variable). There is no
  Runner-side input path and no input allow-list any more. Job error messages
  returned to clients have the Runner's own host paths replaced by
  `<runner-path>` (logged in full), and `binary.env` / container env are logged
  by key only (SRS-OPS-005). lcov receives its paths as positional parameters,
  not spliced into `sh -c`.
- **Tools** (`tools/`): `run_binary` (time/RSS/CPU via `/usr/bin/time -v`;
  `time.avg_ms` is the binary's own elapsed time, the Docker overhead goes to
  `harness.docker_overhead_ms`; arguments and stdin target are shell-quoted;
  a run in which docker, the run container's shell or GNU time could not start
  the binary — docker exit 125 to 127 with that tool's own error on stderr,
  e.g. a missing or non-executable binary or a missing or bad image — fails
  the job with `EXECUTION_ERROR` instead of reporting metrics, while a binary
  that exits 125 to 127 itself is an ordinary run, #144),
  `repetition` (the binary runs `warmup_repetitions` times unmeasured, then
  `repetitions` times; the runs are bounded by the job timeout, the measurement
  tools are not; mean, p50/p95/p99 latency,
  throughput in throughput mode from every measured run's item count, highest
  peak RSS; `return_code` is the last measured run's only, a contract decision),
  `build_cache` (reuses a successful build per content hash of the sources,
  include directories, engine library, build configuration and instrumentation
  flags, under `<workspace>/.build-cache`; any change recompiles, #149),
  `output_capture` (stdout of the first measured run as the job output, labelled
  with the `output.type` mapped from the workload type (#53), with checksum and
  `result_consistent` = every run wrote the same output),
  `valgrind` (runs only for `instrumentation: valgrind`, invoking the binary
  with the same arguments, input, environment and read-only mounts as a normal
  run; the container gets `--ulimit nofile=N:N`, default 1024; a non-zero exit
  or fatal signal under Valgrind makes `memory.leaks_bytes` `null` with the
  reason logged, #149), `asan` (reads the
  reports of an `instrumentation: asan` job), `gprof` (`instrumentation: gprof`),
  `coverage` (`instrumentation: coverage`, build mode only), `static_analysis`
  (cppcheck), `sonarqube`,
  `binary_size` — each run in its configured Docker image; a tool that is not
  configured, or not selected by the job's instrumentation, leaves its metrics
  `null`. A tool that did not complete
  (non-zero exit, no finished valgrind run, no source for cppcheck) also
  reports `null`, never `0`; a tool that exceeds its own time bound or fails
  leaves its metrics `null` and a `tool_errors` entry naming the tool and the
  reason on the job response (the job still completes; `TOOL_ERROR` is gone,
  #149, #160), and a compile timeout is `EXECUTION_ERROR` (#149). Static
  analysis and SonarQube depend only on the analysed content, so
  their result is cached (`tools::analysis_cache`) and reused in every later
  job: cppcheck is keyed on the SHA-256 of the whole directory tree plus the
  image, SonarQube on the project key plus the analysed file's content hash.
  The key is computed only when the analysis is configured, and file hashes are
  remembered per `(path, size, mtime)`. The SonarQube project key is
  `docker.tools.sonarqube.project_key` when set, else a hash of the source path
  in build mode, else the pre-built binary's name (#149).
  `cpu.avg_normalized_pct` is GNU time's figure
  divided by the configured `hardware.cores` (the count the Runner reports),
  else the CPU count of the Docker host that measured, else the Runner's own,
  so 100 means every CPU was busy. The cppcheck source count matches its file
  extensions in any letter case. A finished job's working directory is removed on a blocking thread;
  root-owned tool output is deleted through a short-lived container of the run
  image.
- **TLS and connection limits** (`tls.rs`): with a `tls:` section the Runner
  serves HTTPS only (rustls, ring provider, no OpenSSL), with the configured
  certificate chain and key, checked at start-up (SRS-IF-010). The leaf
  certificate's validity window is read from the DER: an expired certificate
  refuses to start, one expiring within 30 days logs a warning, and `SIGHUP`
  reloads the certificate and key for the connections accepted after it
  (`ServerCerts`; a failed or expired reload is logged and the certificate in
  use stays in use) (#147). Without it,
  plain HTTP, which is allowed only on a loopback bind; a plain-HTTP bind to
  any other address is refused at startup before the socket is opened. Both
  paths share the connection limits (#146): at most 256 connections, a 10 s
  TLS handshake timeout, a 30 s HTTP/1 header-read timeout, a 60 s idle
  timeout (no byte read or written — HTTP/1 keep-alive and HTTP/2 alike) after
  which the connection closes and frees its slot, and HTTP/2 keep-alive pings
  every 30 s with a 10 s answer window.
- **Docker helpers** (`docker.rs`): container run with timeout enforcement and
  kill-on-timeout (the `docker run` process waited on by a thread and woken at
  once on exit, so the wall clock has no 100 ms poll quantisation; a typed
  timeout error so callers classify it — job run `timed_out`, compile
  `EXECUTION_ERROR`, tool metric `null` — and an exit status known before the
  kill taken as the run's own result; optional `--ulimit nofile=N:N`, #149);
  reader threads drain stdout/stderr so the pipes never block,
  keeping at most `output_limits.max_stdout_bytes` (64 MiB) / `max_stderr_bytes`
  (16 MiB) and discarding the rest (#146); stdout over its cap fails the job
  with `EXECUTION_ERROR` naming the cap, stderr over its cap keeps first + last
  half with a `[truncated N bytes]` marker; logs carry size and SHA-256, not the
  text at INFO. `DockerRun::docker_args` builds the hardened `docker run` line
  and `Mount` marks a bind mount read-only or writable.

## sqt-types — Implemented

Single `lib.rs` with all shared DTOs and their tests pinning wire names (e.g. the
six `WorkloadType` values, sent in the `use_case` field, and the five closed
`OutputType` values, which `WorkloadType::output_type()` maps each workload type
to, #53). Contract 3.0 adds `JobStatusResponse.tool_errors` (required; `ToolError
{tool, reason}`, closed) and the `ErrorCode` values `QUEUE_FULL` and
`DOCS_UNAVAILABLE`, and removes `JobErrorCode::TOOL_ERROR` (#160). The DTOs are the single
source of truth shared by both sides; there is intentionally no per-crate
duplication. Every response/request DTO is closed (`deny_unknown_fields`), and
`JobMetrics` requires all contract keys on the wire (an explicit `null` is
allowed; a missing key is an error); `JobMetrics::validate_bounds` checks the
contract's numeric bounds (SRS-IF-007). `tests/openapi_contract.rs` is the
drift guard: it checks every DTO in `job-api.openapi.yaml` (including
`HealthResponse`, `DocsResponse`, `StrictdocDocument`, `Attachment` and
`JobMetrics`) on property names, `required` lists, JSON types and nullability,
and closed objects (`additionalProperties: false`), checks every closed enum's
wire values against the contract (including `OutputType`), and fails on any
OpenAPI 3.0 `nullable` keyword. `build_info.rs` holds what both build
scripts share for the build stamp (SRS-CDR-001): `resolve` (the override /
git / `unknown` decision, tested without git), `emit_build_stamp` (the git
lookups and the `cargo:rerun-if-*` directives, `watched_refs` handling a
worktree's git directory) and the `build_version!` macro that formats `crate
version (describe, commit …)` once for both crates.

---

## Known Gaps & Deviations

The live backlog is the GitHub issues of `ateleris/qsmart-sqt` and
`ateleris/qsmart-sqt-documentation`. `REVIEW_FINDINGS.md` holds the earlier
findings (SW-1 plan P-1 to P-5, release follow-ups R-1 to R-10, conformance
check C-1 to C-5) and what has been fixed since. The SRS and the ADD in the
documentation repository (`main`) are authoritative. Summary of what is *not*
yet aligned with them:

**Deviations from the SRS and the ADD:** the cross-checks of 2026-12-10 found
SRS, ADD, SUM and TN-AP texts that no longer match the implementation. They
are tracked as change proposals in the documentation repository, issues #17
to #23 (for example SRS-IF-008 as an exact contract version, SRS-PERF-001/002
and the Runner-declared concurrency bound, SRS-FUNC-014/015 and the closed
instrumentation set, LLR-DER-004 and instrumentation refusal).

**SQT-SW-1 requirements without a test yet** (the fulfilment matrix lists them on
in every CI run): FUNC-014. Among them:
- API-profile qualification is implemented and tested: SRS-FUNC-021 (declared
  API profile, its stable identifier, spec `exercises` validation,
  evidence/profile copy, report provenance and QDP, #161), SRS-FUNC-022 (the
  representative workload set, config selection, load/execute/valid triple,
  report section and exit code, #162) and SRS-FUNC-023 (the `api_coverage`
  section in `report.json`, the traceability matrix, the PDF and the terminal
  summary, with `not_declared`/`declared_not_executed` reasons, blocked runs
  and no gating, #163).
- Triggering verification activities through the Runner API (SRS-FUNC-014/015):
  needs a contract change.
- Closed metric/constraint vocabulary versus SRS-FUNC-006(a): decided to open the
  namespace, issue #17 (`ARCHITECTURE.md` §10.2). The local collector path
  SRS-FUNC-006(b) / SRS-MAINT-001 is in place: a new collector reusing an existing
  `JobMetrics` name is one file plus one registration line in
  `sqt-runner/src/collectors/mod.rs`; a new metric name still needs the
  `JobMetrics` field (contract) and Reporter constraint until #17. Documented in
  `sqt-runner/EXTENDING.md`; the API path (a) is not available yet.

**Verification evidence (#165).** `ci/fulfilment-matrix.py` counts a requirement
as `verified` only when a test tagged with its `Verifies:` UID ran and passed in
the gated test job (the nextest JUnit report). Tests marked `#[ignore]` (the
Docker end-to-end suite) are listed as `verified by a separate job`, which the
release gate does not accept unless that job's JUnit report is supplied via
`--extra-junit`; the release workflow runs the end-to-end job first and passes
`EXTRA_JUNIT=e2e-junit.xml`. SRS-INST-001 is tagged only on the example-Runner
configuration test and the end-to-end tests; SRS-VAL-001 and SRS-QUAL-003 only
on the end-to-end test against the reference Runner; the Runner tests that
verify no SRS requirement (configuration parsing, job-store and workspace
internals, CLI flags, shell quoting) say `/// Verifies: none (reason)`.
Missing tests added: the poll back-off schedule under paused time (PERF-003), a
binary-level exit-code test of `sqt-reporter` against a mock Runner (0/1 and 2
on SIGTERM, OPS-001/008), a clean-environment run against a user-supplied
Runner (HF-002), a null constrained metric through a session (REL-002), an
accuracy constraint without reference labels end to end (FUNC-017), the
per-job schema-failure path (IF-007), and the SonarQube API tests (issue
counts by severity, auth header, error paths).

**Commit stamp and release gates (#166).** The binaries name their commit
(`sqt --version`, `sqt-runner --version`, the Runner's `runner_version`, the
report's `provenance.sqt_version`), and `ci/release-build.sh` refuses a release
binary that does not print the tag and commit the workflow passed
(`SQT_BUILD_DESCRIBE`, `SQT_BUILD_COMMIT`); a build without git and without an
override says `unknown`, which is what a source-archive build does
(SRS-CDR-001, SRS-CDR-002). Outside the code, as GitHub settings applied on
2026-12-18 (#166): the `rustfmt`, `clippy`, `test`, `supply-chain` and `e2e`
jobs are required on `dev` and `main` (SRS-CDR-003), and the ruleset "Protect
release tags" blocks updating or deleting `v*` tags.

**Runner security (#145).** The container hardening is in place
(`ARCHITECTURE.md` §5); the input path allow-list it introduced was replaced
by inline input with a `job_input.max_bytes` limit in #58. Open point: the
containers run as the Runner's own
uid:gid, so a Runner started as root starts root containers — the configuration
is the operator's. (The Valgrind descriptor limit is set by #149:
`--ulimit nofile=N:N`, default 1024, configurable as
`docker.tools.valgrind.nofile_limit`.)

**Runner measurement accuracy (#149).** Valgrind runs the binary with the job
`input` (same arguments, input delivery, environment and read-only mounts as a
normal run) in a container with `--ulimit nofile`, and checks the binary's exit
code and fatal signals in its XML report; a non-zero exit leaves
`memory.leaks_bytes` `null`. The `docker run` wall clock is exact (no 100 ms
poll), a timeout is the container being stopped (an exit known before the kill
is not a timeout), and container create/start-up remains charged to
`timeout_secs` because Docker gives no start signal (`METRICS.md`). Analysis
caches key on the whole analysed directory / project key, file hashes are
cached per `(path, size, mtime)` and computed only when configured; build
outputs are reused per content hash; throughput sums every run's item count;
a tool failure or timeout is a `null` metric with a `tool_errors` entry (#160);
a compile timeout is `EXECUTION_ERROR`. `return_code` stays the last
repetition's only (contract decision).

**Runner auth and configuration hardening (#147).** Unknown keys are refused,
the token is trimmed and compared in constant time, the real router is tested
route by route, `--host` takes an IPv6 address, a blank `target_id` and
`hardware.cores: 0` are refused, the docs scan follows symlinks and matches
`.SDOC`, and the TLS certificate is checked for expiry and reloaded on `SIGHUP`.

**Runner job lifecycle (#148).** Timeouts on every outbound call, deterministic
container names and a `sqt.runner` label, bounded kill/remove with logged
errors, graceful SIGTERM/SIGINT shutdown with a 30 s grace period, startup
sweep of this Runner's leftover containers and stale workspaces, the permit
released after cleanup, cancellation-window state-machine tests, and `/health`
re-checking Docker (cached 10 s) and the run image. Residual: a job that
outlasts the shutdown grace period (or a `SIGKILL`ed Runner) leaves its
container and workspace for the next start's sweep; the Runner does not
supervise itself.
Open: the Runner reads the bearer token from an environment variable only (there
is no token-file config key); `--host`/`--port` are bind-address flags, not
config fields; only the certificate's expiry (`notAfter`) is checked — a
`notBefore` in the future is left to the TLS client; and a certificate that
expires while the Runner runs is not re-checked until the next reload or
restart.

**Runner resource bounds (#146).** Captured output, the waiting queue, the
largest job timeout and the HTTP connection limits are bounded; logs carry
output digests instead of the text; `/docs` is cached by file listing, size and
mtime. A full queue is refused with 429 `QUEUE_FULL` and `Retry-After` (#160);
the Reporter waits and resubmits under the job safety bound. `sqt-runner` tests
cite SRS-RES-003.

**Known limitations of `v0.1.0`**, recorded in the SRelD and carried into SW-1:
- Runner responses are validated against the contract's closed objects, required
  fields, enumerations, numeric bounds and timestamp formats (SRS-IF-007);
  string patterns beyond `format` are not checked.
- Client-side `ml.*` metrics cover all five contract output types
  (classification / image classification, object detection, pixel segmentation,
  regression, time-series forecasting), #151. The approved ADD lists no metric
  for `pixel_segmentation`; `ml.iou` is defined there as the mean mask IoU
  (decision recorded on #151). Object detection `ml.map` is fixed at IoU 0.5
  with all-point interpolation; there is no separate IoU@75 metric.

**Contract / behaviour:**
- Implicit exit-code gate (#144, end-to-end review 2026-12-17): fixed — a
  completed primary job whose `return_code` is non-zero, or which reports no
  `return_code`, fails the spec unless the spec itself constrains
  `return_code` (then that constraint alone decides, e.g. `return_code eq 3`
  passes on 3). The failure is its own `return_code == 0` outcome in the
  report, PDF and traceability matrix; the gate applies to the primary job's
  binary run only (tooling jobs run after a primary job that exited 0 and carry
  their own failure modes). The Runner half is done too (a binary that never
  ran fails the job with `EXECUTION_ERROR`). No known deviation remains there.
- SRS-IF-010 is implemented on the Orchestrator and the reference Runner: a
  plain-`http://` Runner URL to any host but the local one is refused, with or
  without a bearer token and never through a proxy, and the Runner refuses to
  serve plain HTTP on a non-loopback bind. SQT-TN-AP assigns IF-010 to
  SQT-SW-1.
- Credential redaction (#155, end-to-end review 2026-12-17): fixed — Runner
  response bodies are redacted before they are recorded or parsed, so an echoed
  token reaches no evidence file, report, PDF, traceability output, QDP or
  terminal message; `runner.url` userinfo is refused and stripped; `runner_os`
  and other response text is redacted with the same rule. No known deviation
  remains there.
- Reporter exit codes, job polling and signal handling (#154, end-to-end review
  2026-12-17): fixed — an un-signalled `CANCELLED` fails the gate, a poll
  failure keeps the Runner's error code and cancels the job, replies are
  checked against the requested job id, duration settings are bounded, and the
  signal handler is lossless and bounded. No known deviation remains there.
- Report output integrity (#157, end-to-end review 2026-12-17): fixed — every
  evidence and output write is atomic, a failed write is an infrastructure
  failure in `summary.output_errors` (exit 1, or 2 if interrupted) naming the
  file, and whatever can still be written is written; `COMPLETE` is written
  last and only on success; `-o` is validated before any job and copied last;
  `write_qdp` streams entries with ZIP64 and fails on an unreadable entry;
  sanitised evidence names are unique; closed stdout no longer panics; PDF
  lines word-wrap; job grouping, evidence numbering and report rows follow the
  spec list instead of `HashMap` order; per-outcome evidence carries
  `schema_version` (report schema 2.1). No known deviation remains there.
- Traceability and report content (#158, end-to-end review 2026-12-17): fixed —
  the matrix rows are the union of declared requirements and result UIDs
  (compliant-by-declaration with results, unclassified and project-declared
  rows, duplicate UIDs once and recorded in discovery), each row carries the
  evaluated constraint values, measurement settings and the report's
  provenance, and the JSON and text are rendered from one fact set; the report's
  config summary carries project name/version and per-spec measurement
  settings, `target.binary` is removed (the contract has no binary field), an
  `INFRA_ERROR` or `CANCELLED` spec reports one outcome per declared
  constraint, and a run blocked after discovery keeps its discovery block and
  writes the matrix with `Uncovered` rows; without Runner documents the matrix
  is written from the project specifications with `project_declared` rows and
  a note in the matrix, report JSON, PDF and terminal summary, and pre-flight
  warns instead of skipping it; report and traceability schema 3.0.
  No known deviation remains there (F-M8 closed, #158 closed).
- Reporter memory and evidence volume (#156, end-to-end review 2026-12-17):
  fixed — Runner response bodies are streamed up to `runner.max_response_bytes`
  (default 256 MiB) and an over-limit body is an infrastructure error naming
  the limit; only the final job status, submit/cancel responses and
  non-2xx/error responses are persisted as evidence, with a running sequence
  counter instead of the O(R²) manifest recount and the file extension taken
  from the Content-Type; reference outputs/precision references are shared via
  `Arc` rather than deep-copied per result; `runner.request_timeout_secs` is an
  idle timeout with a derived overall deadline instead of a whole-request
  timeout; retry back-off is capped at 60 s. No known deviation remains there.

**Output type (#53, contract 3.0):** fixed — `output.type` is a closed
`OutputType` enum without `text`, derived from the job's workload type by the
mapping documented next to `WorkloadType`; the Runner sets it with
`WorkloadType::output_type()`, the Reporter rejects an unknown value or one
that contradicts the mapping as a schema violation (`INFRA_ERROR`), the drift
guard checks the enum's wire values, and the contract documents the real stdout
capture rule (the whole stdout is one JSON document; a JSON array is one entry
per item).

**Contract schema hardening (#159, end-to-end review 2026-12-17):** fixed — the
contract moved to 3.0 (`info.version` `3.0.0`, Runner `api_version` `3.0`,
Reporter `SUPPORTED_API` `(3, 0)`, exact-match gate): every `nullable: true` is
replaced with JSON Schema 2020-12 `type: [..., "null"]` (or `anyOf` with
`{type: "null"}` for `$ref`s), no `nullable` remains; every object schema the
DTOs treat as closed carries `additionalProperties: false`; `required` lists
match the DTOs (`JobMetrics` lists every key as always present, null meaning not
measured); counts/durations/sizes have `minimum: 0`, percentages `0..100`,
timestamps `format: date-time`; the Reporter rejects responses outside those
bounds and formats with a schema violation (`INFRA_ERROR`); and the drift guard
checks property names, `required`, types, nullability and closed objects for
every DTO. Inline job input (#58) has since replaced the orphan `JobInput`
union with the inline `encoding` + `data` form, dropped path inputs and added
`max_input_bytes` to `VersionResponse`; #160 completed the 429 `QUEUE_FULL`,
503 `DOCS_UNAVAILABLE` and tool-null (`tool_errors`) behaviour in contract 3.0.

**Contract behaviour (#160, contract 3.0):** fixed — a full Runner queue answers
429 `QUEUE_FULL` with `Retry-After` (no job created) and the Reporter waits and
resubmits outside `retry_max`, bounded by `job_safety_timeout_secs`; a broken or
timed-out measurement tool leaves its metrics `null` and a `tool_errors` entry
(the job completes, `TOOL_ERROR` is removed) and a constraint on such a metric
fails naming the tool and reason, with `tool_errors` per spec in report.json and
the PDF (report schema 3.4); a missing configured docs directory answers 503
`DOCS_UNAVAILABLE` (valid 200 empty list unchanged) and stops run and preflight
with a clear message before any job, writing the blocked-run report (exit 1);
and the contract text now states the Reporter's default 8 jobs in flight, the
4 h safety timeout and what happens at it, body size bounds, the nearest-rank
percentile estimator, tooling jobs only after primary rc 0, the complete RFC
8785 checksum summary and a real example checksum.

**Dependencies:** cargo-audit reports no vulnerability and no warning (R-7
fixed: `chrono` replaced by `jiff`, the YAML parser by the pure-Rust
`serde-saphyr`, `rustix` updated to 1.1.6).

---

## Timing metric: execution vs. Docker overhead (review item C3, resolved)

`/usr/bin/time -v` runs **inside** the container and reports the binary's own
elapsed time ("Elapsed (wall clock) time"). `run_binary` parses that line for
**`time.avg_ms`** and reports the outer `docker run` wall-clock minus the inner
elapsed time — container create/start, image setup, shell spawn, teardown — as the
additive diagnostic **`harness.docker_overhead_ms`**, which can also be declared as
a constraint. Without GNU time in the image, `time.avg_ms` falls back to the outer
wall-clock, now measured by waiting on the `docker run` process itself (#149).

---

## Getting Started

```bash
# Build the whole workspace
cargo build --workspace

# Run the reference runner (Docker required for real tool execution)
cargo run -p sqt-runner -- -c examples/sqt-runner.example.yaml --port 3000

# In another shell: preflight, then a full qualification run
cargo run -p sqt-reporter -- preflight -c examples/sqt-reporter.example.yaml
cargo run -p sqt-reporter -- run       -c examples/sqt-reporter.example.yaml

# Tests, format, lints
cargo test --workspace
cargo fmt --check
cargo clippy --workspace --all-targets -- -D warnings

# End-to-end: the Orchestrator against the real sqt-runner in Docker
# (SRS-QUAL-003, SRS-VAL-001); the `e2e` CI job runs the same
cargo test -p sqt-runner --test e2e_test -- --ignored

# Fulfilment matrix: which SRS requirements the tests cover
python3 ci/fulfilment-matrix.py --requirements ci/requirements.csv
```

The CI gates, the release pipeline and the conventions every change follows are
described in `CONTRIBUTING.md`.
