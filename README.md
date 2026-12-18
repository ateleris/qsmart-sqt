# SQT — Software Qualification Toolkit

SQT qualifies a Machine Learning Library (ML-L) for use on space hardware. It
runs a binary-under-test, measures it (execution time, memory, CPU, leaks,
coverage, static analysis, …), checks the results against
requirement-derived constraints, and produces a qualification report and
evidence bundle.

Developed by Ateleris GmbH in the context of the ESA Q-SMART project.

## Workspace layout

A Cargo workspace (Rust, edition 2024) of three crates:

| Crate | Role |
|-------|------|
| [`sqt-types`](sqt-types) | Shared DTOs — the `job-api.openapi.yaml` HTTP contract expressed in Rust. |
| [`sqt-runner`](sqt-runner) | Reference **SQT Runner**: an `axum` HTTP server that executes the binary-under-test in Docker tool containers and measures it. |
| [`sqt-reporter`](sqt-reporter) | The client CLI (the **Orchestrator**): loads config + specs, submits/polls jobs, evaluates constraints, and writes the report + traceability + evidence bundle. |

The two components communicate over the HTTP contract defined in
[`job-api.openapi.yaml`](job-api.openapi.yaml). `sqt-runner` is a *reference*
implementation; a real qualification may target another runner (e.g. actual
flight hardware) that speaks the same API.

## Requirements

Two distinct layers:

1. **Requirements on SQT itself** (`SRS-*`) — defined in the project SRS
   (StrictDoc). Compliance is tracked in [`REVIEW_FINDINGS.md`](REVIEW_FINDINGS.md).
2. **Requirements the ML-L must satisfy** (`REQ-ML-L-*`) — defined per run as
   **test specs**: YAML files (see [`examples/specs`](examples/specs)) mapping a
   requirement UID to a workload `use_case` and a list of metric constraints
   (e.g. `time.avg_ms <= 5s`).

## Quickstart

Build and test:

```
cargo build --workspace
cargo test --workspace
```

The toolchain is pinned in `rust-toolchain.toml`; rustup installs it on first
use. TLS is pure Rust (rustls), so no OpenSSL or other system library is needed.

Static release binaries (self-contained, no runtime dependencies) are built for
musl. The only package needed besides rustup is a musl C compiler, used by
`ring` (on Debian/Ubuntu: `apt install musl-tools`):

```
cargo build --locked --release --target x86_64-unknown-linux-musl
```

Run a qualification (the runner needs Docker):

```
# 1. Start the reference runner against a config describing the binary + images
cargo run -p sqt-runner -- -c examples/sqt-runner.example.yaml

# 2. (optional) Validate config, connectivity, auth, specs and requirement coverage without running jobs
cargo run -p sqt-reporter -- preflight -c examples/sqt-reporter.example.yaml

# 3. Run the session; writes report.json, report.pdf, traceability.*, qdp.zip and
#    the evidence into examples/reports/runs/<run_id>/ (-o also copies the report
#    into an existing, writable directory)
cargo run -p sqt-reporter -- run -c examples/sqt-reporter.example.yaml -o report.json
```

`docs:` is optional in the Runner configuration; without it `GET /api/v1/docs`
returns no documents. A run still writes `traceability.json` and
`traceability.txt`: with no Runner-declared requirement baseline, the matrix has
one `project_declared` row per requirement UID of the project's test specs with
that spec's outcome, and a `note` that no requirement baseline was available so
coverage against it could not be checked (the report JSON, the PDF and the
terminal summary carry the same note, and preflight warns about it). Configure
`docs.directory` on the Runner to serve StrictDoc requirements; the matrix then
also lists the declared baseline and checks coverage against it. If
`docs.directory` is configured but missing or unreadable, `GET /api/v1/docs`
answers 503 `DOCS_UNAVAILABLE` (different from the valid empty 200): the
reporter and preflight stop before submitting any job with the message that the
Runner's requirement documents are unavailable, the run writes its blocked-run
report and exits 1, and `/api/v1/health` reports `degraded`.

The runner treats the binary under test as untrusted: its tool containers have
no network (`--network none`), no capabilities and no way to gain privileges,
run as the runner's own user and are bounded by `--memory` and `--pids-limit`;
only the per-job workspace is mounted writable. A job's `input` travels inline
with the request (`JobInput`: `encoding` + `data`, contract 3.0); the Runner
decodes it into the job workspace and hands it to the binary as configured
(`input_mode`), and refuses an input over its configured `job_input.max_bytes`
(default 64 MiB, declared as `max_input_bytes` in `GET /api/v1/version`) at
submission. The Runner is bounded against runaway input: captured
container output is capped (`output_limits`, default 64 MiB stdout / 16 MiB
stderr, excess drained and discarded; stdout over its cap fails the job),
`max_queued_jobs` (default 64) bounds the waiting queue: a submission while it
is full is refused with 429 `QUEUE_FULL` and a `Retry-After` header and creates
no job, and the reporter waits and resubmits (outside `retry_max`, bounded by
`runner.job_safety_timeout_secs`); `max_timeout_secs`
(default 24 h) bounds a job's `timeout_secs`, every outbound Docker and
SonarQube call has a timeout, and HTTP connections have header, handshake and
idle timeouts. A broken or timed-out measurement tool does not fail the job:
the affected metrics are `null` and the job response's `tool_errors` names the
tool and reason (a constraint on such a metric fails, naming it). On
SIGTERM/SIGINT the Runner stops accepting jobs, cancels the
running and queued jobs, removes their containers and workspaces and exits
within a 30 s grace period; at startup it sweeps its own leftover `sqt-*`
containers and stale workspace directories. `/api/v1/health` reports `degraded`
when Docker is unreachable or no run image is configured.

The configuration is checked strictly: an unknown key stops the Runner from
starting (a typo in the `auth:` section cannot silently turn authentication
off), and so does the same check on `runner_hardware.target_id` (blank) and
`hardware.cores` (0). The bearer token from `auth.token_env` is trimmed of
surrounding whitespace, a variable with no token in it stops the Runner, and the
token is compared in constant time. With a `tls:` section the certificate is
checked at startup — expired refuses to start, expiring within 30 days logs a
warning — and `SIGHUP` reloads the certificate and key without a restart. See
`ARCHITECTURE.md` §3.1 and `sqt-runner/METRICS.md`.

A run directory is complete only when its `COMPLETE` marker exists; it is
written last, and only when every evidence and output file was written. A failed
write fails the run rather than losing evidence silently.

The reporter's exit code gates CI: `0` all-pass with every output written, `1`
any failed, infrastructure-errored, not-supported or un-signalled cancelled spec
or a failed output write, `2` interrupted.

A spec that does not constrain `return_code` still fails when the binary exits
with a non-zero status or reports no return code: the reporter adds an implicit
`return_code == 0` outcome (metric `return_code`, operator `==`, threshold 0) to
the spec's outcomes, visible in the report, PDF and traceability matrix. A spec
that constrains `return_code` itself is judged by that constraint alone (for
example `return_code eq 3` passes on exit code 3). With repetitions,
`return_code` is the last measured run's code.

A qualification may declare an **API profile** (SRS-FUNC-021): a
version-controllable YAML file `{name, version, elements: [{id, description}]}`
naming the API elements inside the qualification boundary, referenced from
`sqt-reporter.yaml` as `api_profile: <path>` (relative to the configuration file,
like the spec files). Its elements are opaque names — the SQT neither selects
the API nor interprets them. A specification may declare `exercises: [element
ids]`; an unknown element id, or `exercises` without a configured profile, is
refused at load. The profile's stable identifier is `sha256:<hex>` of the
canonical JSON (RFC 8785) of the parsed profile, so formatting and comment
changes do not change it. Every run copies the profile file into the evidence
(hashed in the manifest), records `provenance.api_profile` (`name`, `version`,
`id`, `element_count`) in `report.json` and the traceability matrix, prints it
in the PDF and terminal summary, and bundles it in the QDP; pre-flight prints
the profile's name, version and id. `examples/api-profile.yaml` is a generic
example, not the APCO profile.

A qualification may also run a **representative workload set** (SRS-FUNC-022):
the SQT is delivered with one small synthetic workload per workload type of the
ML Space Profile in the top-level [`workloads/`](workloads/) directory (embedded
into the `sqt-reporter` binary, so every installed binary carries them; real
APCO workloads replace or extend them later). The configuration selects them:
`workloads: { builtin: all | none | [workload types], extra: [files] }` —
absent means `none` (existing configurations are unchanged); `extra` files use
the same format, which carries a `workload_id` (e.g. `sqt.builtin.regression`)
instead of a `requirement_uid`, so workloads never appear as requirement rows
in the traceability matrix. The run records per workload whether the ML-L
**loaded** it (the binary started; the job did not fail with the never-ran
`EXECUTION_ERROR` case), **executed** it (job complete with return code 0) and
returned a **valid** result (outputs parse as the output shape of the
workload's type, one entry per input entry), plus its constraint outcomes, in
the `workloads` section of `report.json`, the PDF, the terminal summary and
per-workload evidence. A workload whose triple is not all true, or whose
constraints fail, fails the run (exit 1) like a failing specification. The
built-in workloads declare no `exercises`; `extra` workloads may declare them
with the same validation as specifications.

When an API profile is configured, the run also reports **API-profile
coverage** (SRS-FUNC-023): an `api_coverage` section in `report.json` (schema
3.4) and in `traceability.json`/`traceability.txt` (schema 3.2), and a section
in the PDF and the terminal summary. It lists every profile element in profile
order with one of:

- `exercised: true`, an aggregate `outcome` and the `exercised_by` items — each
  specification (requirement UID) or workload (`workload_id`) that declares the
  element in `exercises` was executed, with its outcome (`PASS`, `FAIL`,
  `INFRA_ERROR`, `NOT_SUPPORTED` or `CANCELLED`);
- `exercised: false`, with `not_exercised_reason`: `not_declared` ("not declared
  by any specification or workload") or `declared_not_executed` ("declared but
  not executed (blocked/cancelled/skipped)"), and the `declared_by` items that
  named it without running.

The element's aggregate outcome uses the traceability ranking: `FAIL` >
`INFRA_ERROR` > `NOT_SUPPORTED` > `CANCELLED` > `PASS`. The section carries
`elements_total`, `exercised` and `not_exercised` counts. Without a configured
profile the section is absent; a blocked run (version gate, pre-flight, docs
unavailable) still writes it, with every declared element `declared_not_executed`
or `not_declared`. Coverage is reported, never gated: the exit code still
depends only on the specification, workload and output outcomes (AD-028). With
the example configuration (`examples/sqt-reporter.example.yaml`), the example
specifications exercise `load_model`, `run_inference` and `get_output`, while
`free_model` is reported as not declared.

The configuration (`sqt-reporter.yaml`), test specification (`*.sqt.yaml`), API
profile and workload formats have JSON Schemas (draft 2020-12) with
descriptions, units, defaults, allowed values and the loader's bounds
(SRS-FUNC-013, SRS-FUNC-021, SRS-FUNC-022). Committed copies live in
[`schemas/sqt-reporter.schema.json`](schemas/sqt-reporter.schema.json),
[`schemas/sqt-spec.schema.json`](schemas/sqt-spec.schema.json),
[`schemas/sqt-api-profile.schema.json`](schemas/sqt-api-profile.schema.json) and
[`schemas/sqt-workload.schema.json`](schemas/sqt-workload.schema.json);
print them with `sqt-reporter schema config`, `sqt-reporter schema spec`,
`sqt-reporter schema api-profile` or `sqt-reporter schema workload` (for
example for an editor's YAML language server, as the
`# yaml-language-server: $schema=...` hints in the examples do).

**Accuracy constraints (SRS-FUNC-017).** The Reporter computes `ml.*` metrics
client-side from the job's `output.outputs` against `reference_outputs` in the
spec. The spec must declare the `use_case`, and `reference_outputs` has one
entry per input item in the same per-entry shape as that workload's
`output.type` (contract 3.0):

| `use_case` | `reference_outputs` entry | Metrics |
|---|---|---|
| `classification`, `image_classification` | `{label: "cat", confidence: 1.0}` (`confidence` optional and ignored) | `ml.accuracy`, `ml.precision`, `ml.recall`, `ml.f1_score` (macro-averaged) |
| `object_detection` | `[{label: "car", x: 0, y: 0, w: 10, h: 10}]` | `ml.map` (mAP@IoU 0.5, all-point interpolation), `ml.iou` (mean best IoU per reference box) |
| `pixel_segmentation` | base64-encoded PNG mask | `ml.iou` (mean mask IoU) |
| `regression` | number | `ml.mse`, `ml.mae`, `ml.r2` |
| `time_series_forecasting` | `[1.0, 2.0]` (array of numbers) | `ml.mse`, `ml.mae`, `ml.mape` (fraction, 0.05 = 5 %) |

A metric that does not apply to the declared `use_case` — or any
workload-specific `ml.*` metric in a spec without `use_case` — is refused at
load time, as is a `reference_outputs` entry of the wrong shape. An output or
reference that does not parse fails the `ml.*` constraint with a message naming
the entry and the expected shape (never a silent pass). `precision_reference`
with `precision_tolerance` is the separate element-wise output-precision check
of SRS-FUNC-016 (`ml.output_within_tolerance`).

The report and the traceability matrix both carry the run's provenance (SQT
version, Runner version/target/OS/toolchain, project name/version and the
effective config); the matrix lists every declared requirement and every
project-declared result UID, with the constraint values; `traceability.json`
and `traceability.txt` carry the same facts. A duplicate requirement UID declared
by the Runner is kept once and recorded in the report's `discovery` block.
Without Runner documents (`discovery.status: empty`) the matrix is built from
the project's specifications as `project_declared` rows and carries a note that
no requirement baseline was available.

Both binaries name the commit they were built from (SRS-CDR-001):
`sqt-reporter --version` and `sqt-runner --version` print `crate version (git
describe, commit <sha>)`, the Runner reports the same string as `runner_version`
and the report's `provenance.sqt_version` records the Reporter's. A build
outside a git checkout takes the stamp from `SQT_BUILD_DESCRIBE` and
`SQT_BUILD_COMMIT`, or says `unknown`.

Credentials live only in the environment variable named by `runner.token_env`;
a `runner.url` with a user name or password is refused. The bearer token is
redacted from every response the reporter records (even when a Runner echoes
it), and from the report, PDF, traceability files, QDP archive and terminal
output (SRS-OPS-005).

## What the operator sees

The reporter guides the operator through the qualification process itself: each
process step prints one progress line at the default log level, naming the step,
its outcome, and what happens next or what the operator must do:

```
step 4/9 Specification coverage check (SRS-FUNC-018): OK — all 12 testable requirement(s) have a specification (12 specification(s) loaded); next: step 5/9 Job execution and measurement (SRS-SEC-003 activity 3); no action needed
step 5/9 Job execution and measurement (SRS-SEC-003 activity 3): FAILED — 3 of 12 job(s) failed in 41.2s: job-4, job-7, job-9; next: step 6/9 External verification-activity triggering (SRS-SEC-003 activity 4); intervention: check that the Runner is healthy and inspect its logs; the failed job's error code and message are in the report as INFRA_ERROR
```

The steps are the activities of SRS-SEC-003: configuration and specifications,
Runner contract version check, requirements discovery and baseline,
specification coverage check, job execution and measurement, external
verification-activity triggering, API-profile qualification, constraint
evaluation, and report/evidence/traceability/QDP. Triggering verification
activities through the Runner API is not performed yet and is named
`NOT PERFORMED` where a run reaches it. The API-profile work is reported through
its own outputs — the declared profile in the provenance, the workloads in the
`workloads` section and the coverage in the `api_coverage` section — and the
step itself has no separate action to perform, so it is also named
`NOT PERFORMED`.

A blocked step says why the run stopped and names the intervention: a coverage
check lists the requirement UIDs that need a specification; a failed job points
at the Runner's health and logs; a failed output write points at the evidence
directory. While jobs run, every job prints a line as it finishes and a count of
jobs done, running and queued follows every 30 s. `preflight` prints the same
lines for the steps it performs and ends with `end of pre-flight — no job was
submitted`. The lines share the reporter's log output; `-q` silences them.

## Documentation

- [`ARCHITECTURE.md`](ARCHITECTURE.md) — target design.
- [`IMPLEMENTATION.md`](IMPLEMENTATION.md) — current implementation state.
- [`sqt-runner/EXTENDING.md`](sqt-runner/EXTENDING.md) — adding a metric
  collector to the reference Runner (SRS-FUNC-006(b)) and the state of
  Runner-declared metrics over the API (SRS-FUNC-006(a), #17).
- [`CONTRIBUTING.md`](CONTRIBUTING.md) — branches, checks, test tagging and the release procedure.
- [`REVIEW_FINDINGS.md`](REVIEW_FINDINGS.md) — backlog and SRS compliance.
- [`job-api.openapi.yaml`](job-api.openapi.yaml) — the runner ↔ reporter contract.
- [`schemas/`](schemas) — JSON Schemas for the Reporter configuration, test
  specifications and API profile (`sqt-reporter schema config|spec|api-profile`).

Additional strictdoc project at https://github.com/ateleris/qsmart-sqt-documentation.  
Can be linked in:
```bash
cd documentation
git clone git@github.com:ateleris/qsmart-sqt-documentation.git
```

## Licence

Copyright © 2026 Ateleris GmbH. Distributed under the ESA Software Community
Licence Permissive v2.4 (ESA-PL Permissive, Type 3); see [`LICENSE`](LICENSE)
and [`NOTICE`](NOTICE).

Licensed under the **European Space Agency Public License (ESA-PL) Permissive –
v2.4** (SPDX identifier `ESA-PL-permissive-2.4`). See [`LICENSE`](LICENSE) for the
full text.
