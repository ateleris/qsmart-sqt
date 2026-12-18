# Q-SMART SQT Architecture Overview

**Project**: Qualified Software Machine Learning Toolkit for Space Hardware
**Components**: SQT Runner + SQT Reporter (both Ateleris responsibility)
**Technology**: Rust applications
**Version**: 1.3
**Date**: 2026-10-15

> **Authority**: the Architectural Design Document (ADD, SQT-DD-0001-ATS) is the
> authoritative design; this document is the developers' working view of it and
> follows it wherever the two differ. §2.4 maps the sections and crate modules
> here to the ADD component identifiers (C-ORC-nn, C-RNR-nn, C-SHR-01). The ADD
> calls the SQT Reporter the **Orchestrator** and the `sqt-runner` crate the
> **reference Runner**; its design is normative for the Orchestrator and the
> Runner API contract, and non-normative for third-party Runners.
>
> **v1.3 revision note**: aligned with the PDR documents (SRS SQT-SP-0001-ATS
> Issue 1 Rev 2, ADD, SQT-TN-AP): component mapping (§2.4), external interfaces
> (§6.4), run lifecycle and exit status (§7.3), target emulation (§8.3), decided
> open questions (§13), and the SQT-SW-0..3 release plan (§14).
>
> **v1.2 revision note**: Sections 3 (configuration), 8 (Runner internals), 9
> (report generation), 10 (metric extensibility), and 11 (technology stack /
> project layout) were rewritten to describe the **target architecture that the
> implemented workspace realises** — the three-crate layout (`sqt-types`,
> `sqt-reporter`, `sqt-runner`), the `backend:`/`docker:` runner config, and the
> `ExecutionBackend`/`LifecycleBackend` abstraction. Behavioural sections (2, 5,
> 7) describe SRS-mandated behaviour and remain the target even where the current
> implementation does not yet fully meet it; those deltas are tracked in
> `REVIEW_FINDINGS.md` and reflected in `IMPLEMENTATION.md`, not softened here.

---

## Table of Contents

- [1. Executive Summary](#1-executive-summary)
- [2. System Architecture](#2-system-architecture)
  - [2.4 Mapping to ADD Components](#24-mapping-to-add-components)
- [3. Configuration Management](#3-configuration-management)
- [4. Requirements Management](#4-requirements-management)
  - [4.5 Declarative Test Specifications](#45-declarative-test-specifications)
  - [4.6 Compliant Requirements (Non-Testable)](#46-compliant-requirements-non-testable)
  - [4.7 API-Profile Qualification](#47-api-profile-qualification)
- [5. REST API Interface (SQT Runner)](#5-rest-api-interface-sqt-runner)
  - [5.2 Workload Types](#52-workload-types)
  - [5.5 API Endpoints](#55-api-endpoints)
  - [5.5.3 Health Check](#553-health-check)
  - [5.10 Requirements Documents Endpoint](#510-requirements-documents-endpoint)
- [6. Scope Definition](#6-scope-definition)
  - [6.4 Interface Contract](#64-interface-contract)
- [7. Qualification Workflow](#7-qualification-workflow)
  - [7.3 Run Lifecycle and Exit Status](#73-run-lifecycle-and-exit-status)
- [8. SQT Runner Target Architecture](#8-sqt-runner-target-architecture)
- [9. Report Generation](#9-report-generation)
- [10. Metric Extensibility](#10-metric-extensibility)
- [11. Technology Stack](#11-technology-stack)
- [12. Key Architectural Decisions](#12-key-architectural-decisions)
- [13. Open Questions](#13-open-questions)
- [14. Next Steps](#14-next-steps)
  - [14.1 Release Plan](#141-release-plan)
- [Appendices](#appendices)

---

## 1. Executive Summary

The Software Qualification Toolkit (SQT) is the Ateleris-developed component of the Q-SMART qualification infrastructure. It qualifies Machine Learning Libraries (ML-L) targeting space-grade hardware and consists of **two distinct Rust applications**:

### SQT Runner

The SQT Runner is a REST API server deployed on **customer-provided hardware**. It is the component that actually executes tests against the AI system under qualification. It:

- **Assembles the AI system** from the ML-L Provider's artifacts (inference engine, trained model, main program) into a fully runnable task
- **Executes workload tests** (representative workloads per workload type: does the ML-L load each one, execute it and return a valid result) and **Performance tests** (timing, memory, throughput) against the assembled system
- **Serves static qualification artifacts** (ECSS documentation baseline, unit test results, validation test results) pre-placed on its filesystem by the ML-L Provider
- **Exposes a REST API** (`job-api.openapi.yaml`) that the SQT Reporter calls to trigger and monitor test jobs
- **Supports multiple execution targets** via a pluggable execution backend (x86\_64/Linux via Docker today; the GR740 and GR765/NOEL-V through emulation behind the Runner in SQT-SW-2, §8.3)

### SQT Reporter

The SQT Reporter is a CLI application that **orchestrates the full qualification session**. It:

- **Fetches the Runner-declared requirements** and their compliance evidence (ECSS documentation baseline, static test results) from the SQT Runner
- **Partitions them by verification method** before any job is submitted: non-Test requirements are recorded as compliant by Runner declaration, Test requirements must be covered by a registered specification (SRS-FUNC-018)
- **Submits all test jobs concurrently** to the SQT Runner via REST API (receives job IDs immediately; a configurable concurrency bound, lowered to the Runner's declared `max_concurrent_jobs`, limits in-flight submissions) and polls all outstanding jobs concurrently until completion
- **Evaluates metric constraints** against returned results (declarative test specifications), with unit-aware comparison
- **Reports API-profile coverage**: relates the workload outcomes to the declared API profile and reports which of its elements were exercised and which were not (SRS-FUNC-021 to SRS-FUNC-023, from SQT-SW-1)
- **Generates the qualification record**: per-run evidence, a machine-readable JSON report, a PDF summary, the dual-audience traceability matrix and the QDP (Quality Data Package) bundle (§9)

### Key Principles

1. **Separation of concerns**: The SQT Runner handles test execution and artifact serving; the SQT Reporter handles orchestration, requirements checking, and reporting
2. **Deployment flexibility**: The SQT Runner deploys on the customer's hardware (where access to the target systems exists); the SQT Reporter runs on any commodity x86-64 Linux host (SRS-PORT-001; other hosts are permitted but not a normative property), needs no inbound connectivity, and contacts only the configured Runner (SRS-RES-002)
3. **Contract-first, target-agnostic Reporter**: the Reporter is designed against the versioned Runner API contract (`job-api.openapi.yaml`), not against a Runner; all target-specific behaviour lives on the Runner side (SRS-PORT-002, ADD LLR-032). New execution targets (GR740, GR765) are added behind the Runner's execution backend without changing the Reporter or the contract
4. **Configuration-driven**: All aspects configurable via YAML; test specifications registered by explicit declaration (no auto-discovery)
5. **Qualification capability, not qualified tool**: the SQT enables qualification of the ML-L to ECSS-E-ST-40C / ECSS-Q-ST-80C criticality level C (SRS-GEN-002); the SQT itself is assigned no criticality category (SRS-DES-005). Workload types and the declared API profile follow the ML Space Profile (ML-TN-T1/T2)
6. **Evidence-based**: Comprehensive traceability from requirements to test results
7. **Concurrent orchestration**: The Reporter submits all jobs and polls all outcomes concurrently, bounded by a configurable concurrency limit; the Runner queues and executes jobs sequentially (initial implementation: one at a time)

---

## 2. System Architecture

### 2.1 High-Level Architecture

The overall qualification process follows a three-tier swimlane model:

```
╔══════════════════════════════════════════════════════════════════════════════╗
║              ML-L Provider  (e.g. Klepsydra)  [Out of Scope]                ║
║                                                                              ║
║  Prepares and supplies (pre-placed on Runner filesystem before session):     ║
║    • ECSS Documentation Baseline (Strictdoc)                                ║
║    • Unit Test Results (static)                                              ║
║    • Validation Test Results (static)                                        ║
║    • Inference Engine binary/library                                         ║
║    • Trained Model (e.g. ONNX)                                               ║
║    • Main Program (host application)                                         ║
║    • Input / Output reference data                                           ║
╚═════════════════════════════╤════════════════════════════════════════════════╝
                              │  Artifacts pre-placed on Runner filesystem
                              │  (configurable paths; zero network transfer
                              │   from Provider at qualification time)
                              ▼
╔══════════════════════════════════════════════════════════════════════════════╗
║        SQT Runner  (Ateleris - Rust)  [Customer-provided hardware]          ║
╠══════════════════════════════════════════════════════════════════════════════╣
║                                                                              ║
║  ┌──────────────────────┐    ┌──────────────────────────────────────────┐   ║
║  │  Document Store      │    │  AI System Assembly                      │   ║
║  │  (configurable paths)│    │  • Links inference engine, trained model │   ║
║  │                      │    │    and main program into a runnable task │   ║
║  │  • ECSS baseline     │    │  • Exact mechanism TBD (depends on       │   ║
║  │  • Unit test results │    │    ML-L Provider's delivery format)      │   ║
║  │  • Validation results│    └────────────────┬─────────────────────────┘   ║
║  └─────────┬────────────┘                     │                             ║
║            │ GET /api/v1/docs           ┌─────▼───────────────────────┐     ║
║            │                            │  Test Execution Engine      │     ║
║  ┌─────────▼────────────────────────┐   │                             │     ║
║  │  REST API Server                 │   │  ┌─────────────────────┐    │     ║
║  │  (implements job-api.openapi)    │◄──┤  │ Workload Tests       │    │     ║
║  │                                  │   │  │ (representative,     │    │     ║
║  │  GET  /api/v1/version → compat   │   │  │  workload types)     │    │     ║
║  │  GET  /api/v1/health → liveness  │   │  └─────────────────────┘    │     ║
║  │  POST /api/v1/jobs  → enqueue    │   │  ┌─────────────────────┐    │     ║
║  │  GET  /api/v1/jobs/{id} → poll   │   │  │ Performance Tests    │    │     ║
║  │  GET  /api/v1/docs  → serve docs │   │  │ (timing, memory,     │    │     ║
║  └──────────────────────────────────┘   │  │  throughput)         │    │     ║
║                                         │  └─────────────────────┘    │     ║
║                                         └─────────────┬───────────────┘     ║
║                                                       │                     ║
║  ┌────────────────────────────────────────────────────▼─────────────────┐   ║
║  │                  Execution Backend Abstraction (TAL)                  │   ║
║  │                                                                       │   ║
║  │   ┌──────────────────┐   ┌─────────────────────┐  ┌───────────────┐  │   ║
║  │   │ x86_64 / Linux   │   │ GR740 (LEON4)       │  │ GR765/NOEL-V  │  │   ║
║  │   │ Docker backend   │   │ Emulated: QEMU,     │  │ Emulated      │  │   ║
║  │   │ [shipped]        │   │ Renode, SIS [SW-2]  │  │ [SQT-SW-2]    │  │   ║
║  │   └──────────────────┘   └─────────────────────┘  └───────────────┘  │   ║
║  └───────────────────────────────────────────────────────────────────────┘   ║
╚══════════════════════════════════════════════════════════════════════════════╝
                               │
         REST API  (job-api.openapi.yaml)
         • GET  /api/v1/version   - contract version (session start)
         • GET  /api/v1/health    - liveness probe (not used by the Reporter)
         • POST /api/v1/jobs      - submit test request
         • GET  /api/v1/jobs/{id} - poll for results + metrics
         • GET  /api/v1/docs      - fetch document baseline
                               │
                               ▼
╔══════════════════════════════════════════════════════════════════════════════╗
║        SQT Reporter  (Ateleris - Rust)  [x86-64 Linux host]                 ║
╠══════════════════════════════════════════════════════════════════════════════╣
║                                                                              ║
║  ┌──────────────────┐  ┌──────────────────────┐  ┌────────────────────────┐ ║
║  │ Baseline Checker │  │  Session Control     │  │  Report Generator      │ ║
║  │                  │  │                      │  │                        │ ║
║  │ • GET /api/v1/   │  │ • Submit test jobs   │  │ • System Test Report   │ ║
║  │   docs           │  │   via POST           │  │ • QDP                  │ ║
║  │ • Partition by   │  │ • Poll until done    │  │ • JSON report + PDF    │ ║
║  │   verification   │  │ • Evaluate metric    │  │ • Traceability matrix  │ ║
║  │   (FUNC-018)     │  │   constraints        │  │                        │ ║
║  │ • Halt if a Test │  │ • Collect evidence   │  │                        │ ║
║  │   req has no spec│  └──────────────────────┘  └────────────────────────┘ ║
║  └──────────────────┘                                                        ║
║  ┌──────────────────────────────────────────────────────────────────────┐    ║
║  │  Requirements Manager + Traceability                                 │    ║
║  │  • Parses Strictdoc requirements from fetched docs                   │    ║
║  │  • Maps requirements to declarative test specs (.sqt.yaml)           │    ║
║  │  • Builds traceability matrix (requirements ↔ evidence)              │    ║
║  └──────────────────────────────────────────────────────────────────────┘    ║
╚══════════════════════════════════════════════════════════════════════════════╝
                               │
                               ▼
                      QDP + System Test Report
```

### 2.2 Process Flow

The qualification session follows this sequence:

```
SQT Reporter                            SQT Runner
────────────────────────────────────────────────────────────────────
0. [Pre-flight mode only] Validate config, GET /api/v1/docs, verify
   endpoint reachability and auth. Exit without submitting any job.

1. GET /api/v1/version  ──────────────────────────────────────────►
                            ◄── { api_version, runner_version, ... }
   Verify API version compatibility; exit non-zero if mismatched.

2. GET /api/v1/docs  ─────────────────────────────────────────────►
                            ◄── ECSS baseline + static test results
   If empty → proceed with project-declared specs + emit diagnostic.

3. Parse Strictdoc requirements from fetched docs; drop `STATUS: Deleted`,
   then partition by VERIFICATION_METHOD (SRS-FUNC-018): non-Test →
   compliant by Runner declaration, no further evaluation; Test → needs a
   registered spec

4. Match registered specs to Test requirements by UID (SRS-MAINT-002)
   Gate: Test requirement without a spec → UNCOVERED → non-zero exit
   before any job is submitted (see §13.2 item 9)

5. Submit ALL jobs concurrently (up to max_concurrent_jobs in flight, or the
   Runner's declared `max_concurrent_jobs` when that is lower):
   POST /api/v1/jobs  ─────────────────────────────────────────────►
                            ◄── 202 Accepted { job_id, queue_position }
   (Repeat for each spec; Runner queues them, executes one at a time)

6. Poll ALL outstanding job IDs concurrently with exponential backoff:
   GET /api/v1/jobs/{id}  ─────────────────────────────────────────►
                            ◄── status: "accepted" (queue_position: N)
                            ◄── status: "running"
                            ◄── status: "complete" | "failed"
                                 + metrics, outputs, hardware descriptor

7. Evaluate metric constraints against results (unit-aware)

8. Persist evidence, then render report + traceability matrix + QDP
   (persisting precedes rendering: ADD LLR-025)
```

The ordering is normative in the ADD ("Static, dynamic and behavioural
architecture"): configuration is validated before any contract operation, the
contract version is negotiated before any job is submitted, requirement discovery
precedes submission, and evidence is persisted before reports are rendered.

### 2.3 Component Responsibilities

#### SQT Runner (Ateleris - new, generic implementation)

| Responsibility | Detail |
|---|---|
| REST API server | Implements `job-api.openapi.yaml`; accepts jobs, returns metrics |
| Document store | Serves pre-placed ML-L Provider artifacts via `GET /api/v1/docs` |
| AI system assembly | Links inference engine + model + main program into runnable task |
| Workload test execution | representative workloads per workload type: load, execute, valid result (SRS-FUNC-022) |
| Performance test execution | Timing, memory, throughput benchmarks |
| Target abstraction | Pluggable execution backend: Docker on x86\_64/Linux (shipped); GR740 and GR765/NOEL-V through emulation (SQT-SW-2, §8.3) |
| Configuration | All artifact paths and target settings configurable via a config file; minimal changes needed to deploy |

#### SQT Reporter (Ateleris - formerly "SQT Generic")

| Responsibility | Detail |
|---|---|
| Configuration management | Parse and validate YAML config |
| Requirement discovery | Fetch the Runner-declared requirements and evidence; partition by verification method (SRS-FUNC-018) |
| Requirements management | Parse Strictdoc from fetched docs; match Test requirements to registered specs |
| Job orchestration | Submit test jobs; poll for results; evaluate metric constraints |
| Evidence collection | Persist raw responses and outcomes per run |
| Report generation | JSON report, PDF summary, traceability matrix, QDP |

#### ML-L Provider (e.g. Klepsydra - out of scope / stubs during development)

The ML-L Provider is responsible for producing the artifacts that are pre-placed on the SQT Runner's filesystem. No active API interaction occurs between the Reporter and the ML-L Provider; the Runner is the single point of contact for the Reporter.

| Artifact | Description |
|---|---|
| ECSS Documentation Baseline | Requirements specification in Strictdoc format |
| Unit Test Results (static) | Pre-existing unit test evidence |
| Validation Test Results (static) | Pre-existing validation evidence |
| Inference Engine | The ML-L binary/library (e.g. Klepsydra AI inference engine) |
| Trained Model | The AI model to qualify (e.g. ONNX file) |
| Main Program | The host application that drives the inference engine |
| Input / Output Data | Reference datasets for test execution (configurable; Ateleris-supplied during development) |

#### Separation of Concerns

```
SQT Reporter                    │  SQT Runner
────────────────────────────────┼────────────────────────────────────────
YAML config parsing             │  REST API server
Requirements parsing            │  Document store (pre-placed artifacts)
Baseline compliance check       │  AI system assembly
Job submission + polling        │  Workload test execution
Metric constraint evaluation    │  Performance test execution
Evidence collection             │  Target abstraction (x64, GR740, GR765)
Report generation (JSON/PDF)    │  Job queue + sequential execution
QDP production                  │  Metric collection and reporting
```

### 2.4 Mapping to ADD Components

The ADD decomposes the Orchestrator (SQT Reporter) into nine components arranged
as a four-stage pipeline (Input → Execution → Assessment → Output), the reference
Runner into five, and the contract data types into one shared unit. The ADD keeps
the component-to-implementation mapping in the source repository rather than in
the ADD (ADD "Component references"); this table is that mapping for the current
workspace.

| ADD component | Stage | Realised by (crate module) | Sections here |
|---|---|---|---|
| C-ORC-01 Configuration | Input | `sqt-reporter/src/config/` (`SqtConfig`, `load_config`, `validate`) | §3 |
| C-ORC-02 Specification Model | Input | `sqt-reporter/src/specs/` (`TestSpec`, `loader.rs`); constraint types in `constraint/mod.rs` | §4.3, §4.5, §4.7 |
| C-ORC-03 Runner Contract Client | Execution | `sqt-reporter/src/api/client.rs` (`ApiClient`, retry, response validation, `Redacted` token) | §5 |
| C-ORC-04 Session Control | Execution | `sqt-reporter/src/orchestrator/mod.rs` (version check, discovery, semaphore, polling, drain); `baseline/` (requirement partition, coverage gate); `preflight.rs` | §2.2, §4.6, §7 |
| C-ORC-05 Measurement Collection | Assessment | No module of its own yet: metrics are looked up by name in `sqt-types::JobMetrics` inside `orchestrator/mod.rs` (open namespace in SQT-SW-1, §10.2) | §4.5.3, §10 |
| C-ORC-06 Constraint Evaluation | Assessment | `sqt-reporter/src/constraint/` (`evaluator.rs`), `accuracy/` (accuracy and precision) | §4.5, §5.6 |
| C-ORC-07 Evidence Store | Output | `sqt-reporter/src/evidence/` (`EvidenceStore`) | §9 |
| C-ORC-08 Reporting & Traceability | Output | `sqt-reporter/src/report.rs`, `traceability/` | §4.4, §9 |
| C-ORC-09 Operator Interface | Input/Output | `sqt-reporter/src/main.rs` (CLI, signal handling, exit status); terminal summary in `report::print_terminal` | §7.3 |
| C-RNR-01 Contract Server | Runner | `sqt-runner/src/main.rs` (router), `handlers.rs`, `auth.rs` | §5 |
| C-RNR-02 Job Store & Queue | Runner | `sqt-runner/src/store.rs`; one-job execution semaphore in `main.rs` | §5.9 |
| C-RNR-03 Execution Backend Abstraction | Runner | `sqt-runner/src/executor/` (`ExecutionBackend`, `LifecycleBackend`, `docker.rs`); `Backend` in `config.rs` | §8.1–§8.3 |
| C-RNR-04 Measurement Tool Pipeline | Runner | `sqt-runner/src/tools/`, `docker.rs` | §8.5, §10 |
| C-RNR-05 Document & Evidence Store | Runner | `get_docs` in `sqt-runner/src/handlers.rs` (scans `docs.directory`) | §5.10 |
| C-SHR-01 Contract Data Types | Shared | `sqt-types/src/lib.rs`; drift test `sqt-types/tests/openapi_contract.rs` | §5, §11.3 |

Where the code departs from the ADD's allocation: the bearer token is read in
`main.rs` and wrapped in `Redacted` by `ApiClient`, not inside C-ORC-01 (ADD
LLR-003 places credential resolution there). The ADD's reference-Runner components are
non-normative: a third-party Runner only has to implement the contract.

---

## 3. Configuration Management

### 3.1 Configuration File Format

Primary configuration format: **YAML** (human-readable, widely supported)

Two separate configuration files exist: one for the **SQT Reporter** and one for the **SQT Runner**.

#### SQT Reporter Configuration: `sqt-reporter.yaml`

The schema is deliberately minimal: the four sections below are the complete set
of keys the Reporter reads. Unknown keys are refused at every level
(`deny_unknown_fields`), so a misspelt key is a load error naming it instead of
being silently ignored.

```yaml
# Project identity — stamped into report provenance (SRS-DATA-003)
project:
  name: "AI ML-L Qualification"
  version: "1.0.0"

# Test specifications — explicit list of declarative spec files.
# Registered by explicit declaration; no directory scanning (SRS-MAINT-002).
# Relative paths resolve against this config file's directory.
test_specs:
  files:
    - "./specs/REQ-ML-L-001.sqt.yaml"
    - "./specs/REQ-ML-L-003.sqt.yaml"
    - "./specs/REQ-ML-L-004.sqt.yaml"

# Optional declared API profile (SRS-FUNC-021): version-controllable YAML file
# enumerating the API elements inside the qualification boundary. Relative path
# resolves against this config file's directory. Without it no profile is
# recorded and specs must not use `exercises`.
# api_profile: "./api-profile.yaml"

# SQT Runner connection + operational tuning
runner:
  url: "https://runner-host:8080"   # https:// for any remote Runner; plain http:// only
                                     # to the local host (validated at load, SRS-IF-010);
                                     # no user name or password in the URL (SRS-OPS-005)
  token_env: "SQT_RUNNER_TOKEN"      # optional: env var holding the bearer token;
                                     # value is redacted from all output (SRS-OPS-005).
                                     # If set, the var must be present and non-empty
                                     # at startup or the Reporter exits non-zero (SRS-IF-006).
  # ca_cert: "./certs/runner-ca.pem" # optional: PEM CA certificate of an https://
                                     # Runner whose certificate comes from a private CA

  # Operational tuning (defaults shown):
  max_concurrent_jobs: 8             # in-flight submission bound (SRS-PERF-002);
                                     # the Reporter never exceeds the bound the
                                     # Runner declares in /version either
  job_timeout_secs: 300              # project-default per-job timeout; overridable per spec (SRS-PERF-004)
  retry_max: 3                       # transient-error retry ceiling (SRS-FUNC-020); a full
                                     # queue (429 QUEUE_FULL) is waited out and resubmitted
                                     # outside this ceiling, bounded by job_safety_timeout_secs
  retry_backoff_initial_secs: 1      # initial retry backoff, doubling, capped at 60 s (SRS-FUNC-020)
  request_timeout_secs: 30           # idle timeout per request: wait for headers and between
                                     # body chunks (#156); not a bound on the whole body
  max_response_bytes: 268435456      # cap on any response body read (#156); 256 MiB
  queue_timeout_secs: 3600           # bound on a job's wait in the Runner's queue
  job_safety_timeout_secs: 14400      # safety bound for a running job (#115); the Runner's own bounds end a job first
  poll_interval_initial_secs: 1      # first polling interval (SRS-PERF-003)
  poll_interval_max_secs: 30         # polling backoff cap (SRS-PERF-003)

# Report generation
report:
  output_dir: "./reports"            # relative paths resolve against this config file
```

Every run gets its own directory, `report.output_dir/runs/<run_id>/`, holding the
machine-readable JSON report, a PDF summary, the traceability matrix (`.json` +
`.txt`), the run's evidence under `evidence/`, and the QDP bundle (`qdp.zip`). Report *format selection* (choosing
which of these to emit, alternate PDF engines, HTML) is not a config surface today
— all outputs are always produced. See §9.

**Self-describing schemas (SRS-FUNC-013).** The configuration format, the
`*.sqt.yaml` specification format and the declared API profile (SRS-FUNC-021)
are published as JSON Schemas (draft 2020-12) under
`schemas/sqt-reporter.schema.json`, `schemas/sqt-spec.schema.json` and
`schemas/sqt-api-profile.schema.json` and `schemas/sqt-workload.schema.json`.
They are generated (`schemars`) from the Rust types the loaders deserialise
(`sqt-reporter/src/config/schema.rs`, `sqt-reporter/src/specs/loader.rs`,
`sqt-reporter/src/api_profile.rs`, `sqt-reporter/src/workloads/mod.rs`) and
carry a description for every field, units (`x-unit`), loader defaults and
bounds, and the allowed values of every enumeration: workload types, measurement
modes, instrumentation, operators and the closed metric vocabulary (including
`ml.*` and `output.result_consistent`, from the single metric list in
`constraint/mod.rs`). `sqt schema config`, `sqt schema spec` and
`sqt schema api-profile` and `sqt schema workload` print them, tests keep the committed copies equal to
the generated output, and the example files point editors at them with
`# yaml-language-server: $schema=...` comments. `sqt-reporter.yaml`, spec files
and the API profile remain the authoring format; the schemas are the reference.

> **Diagnostic verbosity** (SRS-OPS-002) is currently driven by the `RUST_LOG`
> environment variable (`tracing` env-filter), not a config key or CLI flag.

#### SQT Runner Configuration: `sqt-runner.yaml`

The runner config is organised around a top-level **`backend:`** discriminant.
Backend-specific settings live in a section named after the variant. Today the
only backend is `docker`, whose settings (per-tool images and an optional build
step) live under `docker:`. Adding a new backend (e.g. on-target hardware) is a
new `Backend` enum variant plus its own config section — see §8.

```yaml
backend: docker                       # execution backend (default: docker)

# Bearer-token authentication (SRS-IF-006). Optional: when present, every route
# except GET /api/v1/health requires `Authorization: Bearer <token>` (401
# UNAUTHORIZED otherwise); the scheme name is matched case-insensitively and the
# tokens are compared in constant time (#147). Startup aborts if the variable is
# unset or holds only whitespace; surrounding whitespace (a trailing newline) is
# trimmed off the token. When absent, auth is disabled and the runner logs a
# warning.
auth:
  token_env: SQT_RUNNER_TOKEN         # env var holding the expected token

# TLS (SRS-IF-010). Optional: when present the Runner serves HTTPS only, with
# this certificate chain and private key (PEM; relative paths resolved against
# the working directory), both checked at startup: an expired certificate stops
# the Runner from starting and one that expires within 30 days is warned about.
# SIGHUP reloads the files, so a renewed certificate needs no restart (#147).
# When absent it serves plain HTTP, which is allowed only on a loopback bind; a
# non-loopback plain bind is refused at startup.
# tls:
#   cert: /etc/sqt-runner/cert.pem
#   key: /etc/sqt-runner/key.pem

# Binary under test (pre-built, or compiled per job when [docker.build] is present)
binary:
  path: ./artifacts/ml_l_inference    # relative paths resolved to absolute at load
  args: []                            # optional: fixed args always appended
  env:                                # optional: env vars set for every run
    LD_LIBRARY_PATH: /opt/libs
  input_mode: stdin                   # stdin | arg | env:VAR_NAME  (default: stdin)

# Per-job scratch directory for tool output (valgrind XML, coverage data, etc.)
workspace: /var/sqt/workspace         # default: /tmp/sqt-dev-server

# Resource bounds (#146). Every default is shown; all are optional.
max_finished_jobs: 1000               # finished jobs kept for GET /api/v1/jobs/{id}
max_queued_jobs: 64                   # accepted jobs allowed to wait; a further POST is 429 QUEUE_FULL + Retry-After
max_timeout_secs: 86400               # largest timeout_secs a job may ask for (24 h)
output_limits:                        # captured container output; the pipes are always drained
  max_stdout_bytes: 67108864          # 64 MiB; more stdout fails the job with EXECUTION_ERROR
  max_stderr_bytes: 16777216          # 16 MiB; kept as first + last half with a "[truncated N bytes]" marker

# Largest inline job input the Runner accepts, in decoded bytes (#58).
# Default: 64 MiB; 0 refuses every non-empty input. Declared as
# `max_input_bytes` in GET /api/v1/version; a larger input is refused at
# submission with 400 VALIDATION_ERROR naming its size and this limit. Path
# inputs were dropped in contract 3.0: `job_input.allowed_dirs` no longer
# exists and a config naming it is refused at load.
job_input:
  max_bytes: 67108864

# Docker-backend-specific settings
docker:
  # Isolation and resource limits of every tool container (#145). The defaults
  # are shown; every container always drops all capabilities and forbids
  # privilege escalation.
  container:
    network: none                     # docker --network; default none (SRS-RES-002)
    user: "1000:1000"                 # docker --user; default: the Runner's own uid:gid
    memory_mb: 8192                   # docker --memory, MiB (SRS-RES-003)
    pids_limit: 1024                  # docker --pids-limit
    cpus: 4                           # docker --cpus; unset by default (no quota)
  # Per-tool Docker image configuration
  tools:
    run:
      image: sqt-run:latest           # required for run jobs; image used to execute the binary
    valgrind:
      image: sqt-valgrind:latest      # optional; enables instrumentation: valgrind (memory.leaks_bytes)
      nofile_limit: 1024              # container --ulimit nofile=N:N (default 1024; valgrind aborts above it)
    coverage:
      image: sqt-coverage:latest      # optional; with build:, enables instrumentation: coverage
    sonarqube:
      url: "http://sonar.local:9000"  # optional; enables static.critical_issues / major_issues
      token_env: SONAR_TOKEN          # env var holding the auth token (default: SONAR_TOKEN)
      connect_timeout_secs: 5         # connect timeout of a query (default: 5)
      request_timeout_secs: 10        # overall timeout of one request (default: 10), capped by the job deadline
      project_key: my-project         # optional; default: binary file name, or a hash of the source path in build mode
    static_analysis:
      image: sqt-static:latest        # optional; enables static.warnings

  # Build step (optional; omit when using a pre-built binary).
  # When present the runner compiles [build.source] against [build.engine_lib]
  # before each job, choosing compiler flags from the job's instrumentation.
  build:
    image: gcc:14-bookworm            # Docker image providing the compiler
    source: ./src/main.cpp            # main program source file
    engine_lib: ./artifacts/libengine.so  # ML-L engine shared library (linked + copied to workspace)
    compiler: g++                     # default: g++
    extra_flags: ["-std=c++17"]
    include_dirs: ["./include"]
    compile_timeout_secs: 300

# Target hardware descriptor (returned verbatim in JobStatusResponse.hardware).
# The sub-fields are optional; omit the section to report type: other. `cores`,
# when set, must be at least 1: it is reported verbatim and is the divisor of
# `cpu.avg_normalized_pct` (#147).
hardware:
  type: cpu   # cpu, gpu, fpga, npu or other
  model: Intel Core i7-12700
  cores: 20
  memory_total_kb: 32768000
  clock_mhz: null
  os: Ubuntu 24.04 LTS

# Runner identity + toolchain reported via GET /api/v1/version (SRS-DATA-003).
# `target_id` is required: it is the target hardware identifier the report
# records, so a blank one is refused at load (#147).
runner_hardware:
  target_id: x86_64-linux
  toolchain_versions:
    inference_engine: "2.1.0"
    gcc: "13.2"

# Qualification documents served via GET /api/v1/docs (optional).
# When absent the endpoint serves an empty set (200, empty arrays): the
# Runner declares no requirements. The runner scans this directory
# (non-recursively) and caches the encoded response until a file's size or
# mtime or the directory listing changes (#146). Symbolic links to files are
# followed (a broken link is logged and skipped) and the extension is matched
# in any letter case (#147):
#   *.sdoc (any case) -> documents[]   (raw UTF-8 text, parsed client-side by the Reporter)
#   *.*               -> attachments[] (base64 blobs)
docs:
  directory: ./docs
```

The binary and artifacts are configured at Runner startup, not per job (AD-018).
To qualify a different version, restart the Runner with an updated config file.

**Untrusted inline input (#58, replacing the path allow-list of #145).** A
job's `input` travels inline with the request (`JobInput`: `encoding` + `data`)
and is untrusted data, not a host path: the Runner has no Runner-side input
state, no dataset reference and no input allow-list. At submission the Runner
decodes it (invalid base64 is 400 `VALIDATION_ERROR`) and refuses decoded bytes
above `job_input.max_bytes` (default 64 MiB, declared as `max_input_bytes` in
`GET /api/v1/version`) with 400 `VALIDATION_ERROR` naming the size and limit.
The HTTP body limit is sized to admit a base64-encoded input up to that limit
plus JSON framing; a larger body is 413 `PAYLOAD_TOO_LARGE`. In `prepare` the
Runner writes the decoded bytes to `<workspace>/input/input.bin` and hands
that file to the binary per `binary.input_mode` (stdin redirection, path
argument or env variable), including the Valgrind tooling job. The workspace's
`input/` directory is bind-mounted **read-only** inside the tool containers;
the rest of the per-job workspace is writable, and the binary's directory,
build sources and include directories are read-only, so nothing next to the
binary can be modified from inside a container. Tools that write next to the
binary redirect their output into the workspace instead: gcov writes its
`.gcda` files there (the coverage binary is built there), `gmon.out` is written
to the container's working directory, the Valgrind XML and the ASan reports
name workspace paths.

**Container hardening (#145).** Every `docker run` — the timed runs, the
instrumentation tools, the build step and the preflight binary check — drops
all capabilities (`--cap-drop ALL`), forbids privilege escalation
(`--security-opt no-new-privileges`), runs as a non-root user (`--user`, the
Runner's uid:gid unless `docker.container.user` says otherwise) and is bounded
by `--memory` and `--pids-limit` (and `--cpus` when configured). The network is
`--network none` unless `docker.container.network` says otherwise, so a binary
under test has no network interface at all (SRS-RES-002). No tool needs a
capability beyond these: Valgrind memcheck runs unprivileged, ASan needs none
and lcov/cppcheck only read the mounted host directories. The Valgrind
container additionally lowers its file-descriptor limit (`--ulimit nofile=N:N`,
default 1024; #149). The limits are recorded in `sqt-runner/METRICS.md`
because they bound the measurement environment.

**Runner resource bounds (#146).** The Runner must not be exhausted by a
runaway binary or a flood of requests:
- **Output capture.** `run_container` drains stdout and stderr to their end so
  the child never blocks on a full pipe, but keeps at most
  `output_limits.max_stdout_bytes` (64 MiB) and
  `output_limits.max_stderr_bytes` (16 MiB) in memory. Stdout beyond its cap
  fails the job with `EXECUTION_ERROR` and a message naming the cap (no
  truncation field in the contract); stderr beyond its cap keeps the first and
  last half of the cap with a `[truncated N bytes]` marker between them, so
  GNU time's report at the end is still parsed. Logs carry the byte size and
  SHA-256 of the streams, never their text at INFO (DEBUG logs a bounded
  prefix).
- **Job queue and store.** The queue is bounded (`max_queued_jobs`, default
  64, counted under the store lock): a submission while 64 jobs already wait is
  refused with **429 `QUEUE_FULL`** and a `Retry-After` header in seconds (1 s
  on the reference Runner); no job is created (#160). SQT Reporter waits the
  `Retry-After` (capped at 60 s, falling back to its back-off when absent) and
  resubmits, outside `retry_max`, bounded by `runner.job_safety_timeout_secs`;
  past that the spec is `INFRA_ERROR` saying the queue stayed full. Finished
  jobs are evicted per `max_finished_jobs`, so neither the queue nor the store
  grows without bound.
- **Job timeouts.** `timeout_secs` must be at most `max_timeout_secs` (default
  86400, 24 h): above it is 400 `VALIDATION_ERROR`. The deadline is computed
  with checked arithmetic, so even a huge `timeout_secs` never panics on
  `Instant + Duration`. Every outbound call is bounded (#148): the Docker
  query, kill, remove and run calls and the SonarQube HTTP calls (connect
  timeout 5 s, request timeout 10 s by default, both configurable, and capped
  by the job's deadline); a hung SonarQube or Docker daemon cannot hold a job
  slot beyond the job's deadline or hang a startup check.
- **Job lifecycle and shutdown (#148).** One job at a time (`JOBS_AT_A_TIME =
  1`); its execution slot is released only after its workspace is cleaned up.
  Every container is labelled `sqt.runner=<workspace path>` and named
  deterministically `sqt-<job id>-<n>`, so a cancel during container create
  removes the container by name (kill and rm are bounded, with errors logged)
  and a startup sweep removes only this Runner's leftover `sqt-*` containers
  (by label) and stale workspace directories under the workspace root. On
  SIGTERM/SIGINT the Runner stops accepting jobs, stops its dispatcher (a
  submission after that is refused with 500 `INTERNAL_ERROR`), marks queued jobs
  `cancelled`, sets the cancel flag of the running job (its container and
  workspace are removed), waits at most 30 s for cleanup, and exits 0. The
  cancellation windows all end `cancelled` (cancel during workspace creation,
  during an instrumentation tool after a failed primary run, or with a failure
  before the result is stored), except that a job whose execution already
  produced a complete result keeps `complete`: a cancel after completion is too
  late, consistent with the contract leaving a finished job as it is.
- **Server timeouts.** Both the HTTPS and the plain-HTTP listener cap the
  connection count (256), the TLS handshake (10 s) and HTTP/1 header reading
  (30 s); a connection idle for 60 s (no byte read or written, HTTP/1
  keep-alive and HTTP/2 alike) is closed, releasing its slot; HTTP/2
  connections are pinged every 30 s with a 10 s answer window. Idle clients
  therefore cannot hold every connection slot forever.
- **`/docs` cache.** The scanned, base64-encoded and serialized `DocsResponse`
  is cached by the file listing with each file's size and mtime; unchanged
  directories are served from memory, and any added/removed/resized/modified
  file rebuilds it. Symbolic links to files are followed and `.sdoc` is matched
  in any letter case (#147).

### 3.2 Configuration Validation

Both components validate on startup, before doing any real work.

**Reporter** (`SqtConfig::validate`, `sqt-reporter/src/config/schema.rs`): runs
before the API client is constructed or any network call is made (SRS-FUNC-002).
It rejects an empty `project.name`/`project.version`, a `runner.url` whose scheme
is not `http`/`https` (case-insensitive), a `runner.url` that carries a user name
or password (credentials belong in `runner.token_env`; the URL is saved in the
report, SRS-OPS-005), a plain-HTTP `runner.url` to a host
other than the local host, whether or not a token is configured (SRS-IF-010), an
optional `runner.ca_cert` that is not a parseable PEM X.509 certificate or that
is set with a plain-`http://` URL, and
an empty `test_specs.files`; when
`runner.token_env` is set, the named environment variable must be present and
non-empty (SRS-IF-006). Relative `test_specs.files` and `report.output_dir` paths
are resolved against the config file's directory. Each error names the offending
field so the operator can fix it without reading logs. Validation currently stops
at the first invalid field; the ADD (C-ORC-01, LLR-002) asks for every invalid
field to be reported in one diagnostic. Deeper checks (endpoint
reachability, auth, docs) are performed by pre-flight mode (§6.2, SRS-OPS-007),
not by config validation.

**Runner** (`ServerConfig::load` + `run_preflight_checks`, `sqt-runner/src/`):
`load` parses the YAML with `deny_unknown_fields` on every config struct — a
misspelt key, a typo in `auth:` above all, is a startup error instead of a
silently ignored line (#147) — and resolves `binary.path`, `workspace`,
`docs.directory` and any `docker.build.*` paths to absolute (Docker bind mounts
require absolute paths); it refuses a configuration whose
`runner_hardware.target_id` is blank (the report's target hardware identifier,
SRS-DATA-003), whose `hardware.cores` is 0, or that still names the dropped
`job_input.allowed_dirs` (contract 3.0, #58), or whose
`hardware.cores` is 0 (reported verbatim in `hardware.cores`, and the divisor of
`cpu.avg_normalized_pct`). The bearer token from `auth.token_env` has its
surrounding whitespace trimmed and an unset or blank variable stops startup; the
token is compared in constant time and the `Bearer` scheme is matched
case-insensitively (#147). Startup readiness is then delegated to the
execution backend's own
`preflight()` (for the Docker backend: daemon up, configured images present, the
binary executable inside the run image) plus a backend-independent check that the
configured `docs.directory`, if any, exists and is readable. A failing check
aborts startup before the server binds. The server also refuses to serve plain
HTTP on a non-loopback bind address without a `tls:` section (SRS-IF-010); a
loopback bind needs no TLS.

---

## 4. Requirements Management

### 4.1 Strictdoc Format Support

**Strictdoc** (https://github.com/strictdoc-project/strictdoc) is a requirements management tool that uses a text-based format.

#### Example Strictdoc File

```strictdoc
[DOCUMENT]
TITLE: ML-L Software Requirements Specification
VERSION: 1.0.0

[SECTION]
TITLE: Functional Requirements

[REQUIREMENT]
UID: REQ-ML-L-001
STATUS: Active
TITLE: Multi-core inference support
STATEMENT: >>>
The ML-L shall support inference execution on multi-core processors
with configurable parallelization strategies.
<<<
RATIONALE: >>>
Space processors like GR740 (quad-core Leon4) require efficient
utilization of all available cores to meet performance requirements.
<<<
VERIFICATION_METHOD: Test
RELATIONS:
- TYPE: Parent
  VALUE: SYS-REQ-001

[REQUIREMENT]
UID: REQ-ML-L-002
STATUS: Active
TITLE: Model format support
STATEMENT: The ML-L shall load and execute models in the model format of its declared API profile.
RATIONALE: The API and the model format are selected in the ML Space Profile, not by the SQT.
VERIFICATION_METHOD: Test, Inspection
RELATIONS:
- TYPE: Parent
  VALUE: SYS-REQ-002

[REQUIREMENT]
UID: REQ-ML-L-003
STATUS: Active
TITLE: Inference latency requirement
STATEMENT: >>>
The ML-L shall execute inference on a ResNet-50 model with input size 224x224
in less than 100ms on GR740 @ 250MHz.
<<<
VERIFICATION_METHOD: Test
COMMENT: >>>
This requirement is verified through performance benchmarking on target hardware.
<<<

[REQUIREMENT]
UID: REQ-ML-L-004
STATUS: Active
TITLE: Memory footprint
STATEMENT: The ML-L runtime shall consume no more than 2MB of RAM during inference execution.
VERIFICATION_METHOD: Test, Analysis
RELATIONS:
- TYPE: Parent
  VALUE: SYS-REQ-005

[SECTION]
TITLE: Non-Functional Requirements

[REQUIREMENT]
UID: REQ-ML-L-NFR-001
STATUS: Active
TITLE: ECSS compliance
STATEMENT: The ML-L shall be developed and qualified according to ECSS-E-ST-40C and ECSS-Q-ST-80C.
VERIFICATION_METHOD: Review_of_Design, Inspection

[REQUIREMENT]
UID: REQ-ML-L-NFR-002
STATUS: Active
TITLE: Code coverage
STATEMENT: Unit test coverage shall achieve minimum 80% line coverage and 75% function coverage.
VERIFICATION_METHOD: Test
```

### 4.2 Requirements Parsing Strategy

The Reporter parses StrictDoc with its own small Rust parser
(`sqt-reporter/src/baseline/mod.rs`); no Python StrictDoc installation is needed
at run time (§13.2, item 5). It is line-based and reads only what the partition
of SRS-FUNC-018 needs:

```rust
// sqt-reporter/src/baseline/mod.rs
pub struct Requirement {
    pub uid: String,
    pub title: String,
    pub status: String,                      // "Deleted" → the block is skipped
    pub verification_methods: Vec<String>,   // from VERIFICATION_METHOD (or the older VERIFICATION) field
}

pub struct RequirementSet {
    pub testable: Vec<Requirement>,                 // verification method includes "Test"
    pub compliant_by_declaration: Vec<Requirement>, // other methods only
    pub unclassified: Vec<Requirement>,             // no verification method field
}
```

`[REQUIREMENT]` and `[COMPOSITE_REQUIREMENT]` blocks are recognised; any other
`[...]` block ends the current requirement. A requirement whose `STATUS` is
`Deleted` (case-insensitive, surrounding whitespace ignored) is withdrawn: it is
dropped before the partition, so it needs no test specification and stays out of
the traceability matrix - a deleted, testable requirement can never be
UNCOVERED. Only single-line
`UID`, `TITLE`, `STATUS` and the verification method are read: the field is
`VERIFICATION_METHOD` (the project's grammar), falling back to the older
`VERIFICATION` when a block uses it. Multi-line fields (`STATEMENT: >>>`) and
relations are not interpreted. The raw `.sdoc` text and the attachments are
preserved verbatim as evidence (§5.10).

### 4.3 Requirements-to-Tests Mapping

Qualification specifications are registered by **explicit declaration** in
`sqt-reporter.yaml` (SRS-MAINT-002). Auto-discovery from filesystem state
(directory scanning, naming conventions) is not performed.

Each `.sqt.yaml` file is listed explicitly in the config:

```yaml
# sqt-reporter.yaml
test_specs:
  files:
    - "./specs/REQ-ML-L-001.sqt.yaml"
    - "./specs/REQ-ML-L-003.sqt.yaml"
```

Each spec file names the requirement it covers:

```yaml
# specs/REQ-ML-L-001.sqt.yaml
requirement_uid: REQ-ML-L-001
use_case: image_classification      # workload type (SRS-FUNC-019)
exercises: [load_model, run_inference]   # optional: API-profile elements (SRS-FUNC-021)
constraints:
  - metric: return_code
    operator: eq
    value: 0
  - metric: time.avg_ms
    operator: lte
    value: 100ms                    # unit-aware: ms accepted, compared to ms from Runner
```

Testable requirements not covered by any listed spec are reported as UNCOVERED
and cause a non-zero exit.

### 4.4 Traceability Matrix Generation

Generate comprehensive traceability matrix:

```
┌──────────────┬─────────────────────────────┬─────────────┬────────────┐
│ Requirement  │ Test Cases                  │ Status      │ Coverage   │
├──────────────┼─────────────────────────────┼─────────────┼────────────┤
│ REQ-ML-L-001 │ • Job job-12340             │ ✓ Passed    │ N/A        │
│              │   return_code=0, t=74ms     │             │            │
├──────────────┼─────────────────────────────┼─────────────┼────────────┤
│ REQ-ML-L-002 │ • Job job-12341             │ ✓ Passed    │ N/A        │
│              │   return_code=0             │             │            │
├──────────────┼─────────────────────────────┼─────────────┼────────────┤
│ REQ-ML-L-003 │ • Job job-12342             │ ✓ Passed    │ N/A        │
│              │   time.avg_ms=87 ≤ 100ms   │             │            │
├──────────────┼─────────────────────────────┼─────────────┼────────────┤
│ REQ-ML-L-004 │ • Job job-12343             │ ✓ Passed    │ N/A        │
│              │   memory.peak_rss_kb=1843   │             │            │
│              │   ≤ 2 MB                   │             │            │
└──────────────┴─────────────────────────────┴─────────────┴────────────┘
```

### 4.5 Declarative Test Specifications

Rather than mapping requirements to hand-written test code for every case, SQT Reporter supports a **declarative test specification** approach: testable traits (metrics/properties) are defined as built-in or plugin-provided capabilities, and requirements directly specify which constraints must hold - no boilerplate test code required.

#### 4.5.1 Concept

Instead of:
```
Requirement → Manual test code → Execute → Results
```

The declarative approach is:
```
Requirement + Constraint spec → Auto-executed metric collection → Results
```

This is similar to property-based testing and contract testing. Specs are sidecar YAML files today; embedding them in `.sdoc` files through Strictdoc's custom grammar feature (see Notes section) is an idea, not implemented. Regardless of location, each spec file must be explicitly listed in `sqt-reporter.yaml` — no auto-discovery from filesystem state is performed (SRS-MAINT-002, ADD LLR-005).

#### 4.5.2 Spec YAML Format

Test spec files are listed explicitly in the Reporter config (see §3.1):

```yaml
# specs/REQ-ML-L-003.sqt.yaml
requirement_uid: REQ-ML-L-003
use_case: image_classification        # workload type (SRS-FUNC-019)
exercises: [run_inference]            # optional; API-profile elements (SRS-FUNC-021)
input:                                # optional inline input (contract 3.0):
  file: datasets/reference_mnist.bin  #   read relative to this spec file; or `text: "..."` (sent as utf8)
timeout_secs: 120                     # optional; overrides project-default (SRS-PERF-004)

constraints:
  - metric: time.avg_ms
    operator: lte
    value: 100ms                      # unit-aware: "100ms" or bare 100 (unit inferred from metric)

  - metric: memory.peak_rss_kb
    operator: lte
    value: 2 MB                       # reconciled to KB automatically (SRS-FUNC-004)

  - metric: memory.leaks_bytes
    operator: eq
    value: 0

  - metric: ml.accuracy                # client-side, needs reference_outputs
    operator: gte
    value: 0.9

# Optional: reference outputs for the client-side ml.* accuracy metrics
# (SRS-FUNC-017). One entry per input item, in the same per-entry shape as the
# output type of the use_case (`image_classification` -> classification_labels
# `{label, confidence}`; confidence is ignored and may be omitted in references).
reference_outputs:
  - {label: "spacecraft", confidence: 1.0}
  - {label: "solar_panel", confidence: 1.0}

# Optional: numerical output precision comparison (SRS-FUNC-016).
# Compares raw inference outputs element-wise against the reference values
# within the absolute tolerance. Distinct from accuracy metric computation
# (SRS-FUNC-017).
precision_reference: [0.983, 0.971]
precision_tolerance: 1e-4
```

`reference_outputs` holds the expected per-entry output shape of the declared
`use_case`'s output type (contract 3.0, `JobOutput`), one entry per input item:

| Output type | Workload type(s) | `reference_outputs` entry | `ml.*` metrics |
|---|---|---|---|
| `classification_labels` | `classification`, `image_classification` | `{label: string, confidence: number}` | `ml.accuracy`, `ml.precision`, `ml.recall`, `ml.f1_score` |
| `bounding_boxes` | `object_detection` | array of `{label, confidence, x, y, w, h}` | `ml.map`, `ml.iou` |
| `segmentation_masks` | `pixel_segmentation` | base64-encoded PNG mask string | `ml.iou` |
| `regression_values` | `regression` | number | `ml.mse`, `ml.mae`, `ml.r2` |
| `timeseries_predictions` | `time_series_forecasting` | array of numbers | `ml.mse`, `ml.mae`, `ml.mape` |

In a reference entry `confidence` is ignored and may be omitted (`{label: ...}`
for classification, a box without `confidence` for detection). A reference list
must not be empty, requires a declared `use_case`, and is validated against the
output type's per-entry shape at load time. `precision_reference` is a list of
JSON values compared element-wise (nested arrays to any depth) with
`output.outputs` within `precision_tolerance`; it is independent of the output
type and of `reference_outputs`.

The `value` field accepts `<number><unit>` strings. The evaluator reconciles
compatible units (ms↔s, KB↔MB↔bytes, etc.) before comparison (SRS-FUNC-004).
Irreconcilable units (e.g. ms vs bytes) cause the constraint to fail with an
explanatory message; the rest of the spec and the run are evaluated as usual.
A spec with zero constraints at evaluation time is recorded as FAIL — vacuous
passes are rejected (SRS-REL-001). The ADD enforces this at both ends (C-ORC-02,
LLR-006): a spec file with an empty `constraints` list is also rejected when it
is loaded.

A spec that does not constrain `return_code` itself is held to an implicit exit
code of 0 (#144): a completed primary job whose `return_code` is non-zero fails
the spec, and a missing `return_code` fails it too (SRS-REL-002), even when
every declared constraint passed. The gate is its own outcome in the report,
PDF and traceability matrix (`metric: return_code`, operator `==`, threshold 0,
the measured code, and a message naming the exit code), so the failure is
evidence rather than a silent flip. A spec that constrains `return_code` is
decided by that constraint alone (e.g. `return_code eq 3` passes on 3). The
gate applies to the primary job's binary run only: tooling jobs run after a
primary job that exited 0 and carry their own failure modes. With repetitions,
`return_code` is the last measured run's code.

Constraints are validated when the spec is loaded, and all errors over all listed
files are reported at once: thresholds must be finite (no `inf`, `NaN` or
unit-conversion overflow); an integer-count metric refuses a fractional
threshold instead of truncating it; boolean thresholds are accepted only for
boolean metrics (none today); `timeout_secs`,
`repetitions` and `warmup_repetitions` are bounded by the contract; a spec
timeout plus a 10 % margin (at least 1 s) must stay below
`runner.job_safety_timeout_secs`; `precision_tolerance` must be finite and not
negative; `ml.*` constraints need their reference data and tolerance (an
accuracy constraint without `reference_outputs` is a warning and fails at run
time), reference lists must not be empty and `reference_outputs` must match the
output type's per-entry shape; a metric that does not apply to the declared
`use_case` is refused (a workload-specific metric in a fan-out spec must declare
`use_case`); `requirement_uid` must not be blank (it is
trimmed); and the latency percentiles need latency mode with at least 2 / 20 /
100 measured repetitions for p50 / p95 / p99 while `time.throughput_fps` needs
throughput mode. A spec file's metadata is checked against a 64 MiB size budget
before it is read whole. `eq` and `ne` compare with a 1e-9 relative tolerance
and a 1e-12 absolute floor near zero; the ordering operators compare exactly.

#### 4.5.3 Core Metric Catalogue

These names correspond directly to keys in the `JobStatusResponse.metrics` object returned by the Runner (see `job-api.openapi.yaml`). The Runner collects and fills them; the Reporter evaluates constraints by looking up each key in the returned map.

How the reference Runner measures each one, and when it reports `null`, is in
[`sqt-runner/METRICS.md`](sqt-runner/METRICS.md) (draft SRS-FUNC-025, #74). It does not
measure `time.startup_ms`, `time.first_inference_ms`, `memory.avg_rss_kb`,
`memory.heap_allocations`, `memory.stack_kb`, `power.*` and `hardware.temperature_celsius`;
they stay in the contract for Runners that can (#61).

**Memory Metrics**

| Metric key | Unit | Description |
|------------|------|-------------|
| `memory.peak_rss_kb` | KB | Peak resident set size |
| `memory.avg_rss_kb` | KB | Average resident set size across repetitions |
| `memory.leaks_bytes` | bytes | Leaked bytes (Valgrind memcheck, `instrumentation: valgrind` only); 0 = no leaks |
| `memory.asan_errors` | count | Distinct errors AddressSanitizer reported, leaks included (`instrumentation: asan` only); listed in `asan_findings` |
| `memory.stack_kb` | KB | Peak stack usage; critical on RTEMS/baremetal fixed-stack targets |
| `memory.heap_allocations` | count | Total heap allocation calls; 0 required for post-init safety-critical code |

**Timing Metrics**

| Metric key | Unit | Description |
|------------|------|-------------|
| `time.avg_ms` | ms | Average wall-clock execution time per repetition |
| `time.latency_p50_ms` | ms | 50th percentile latency |
| `time.latency_p95_ms` | ms | 95th percentile latency |
| `time.latency_p99_ms` | ms | 99th percentile latency |
| `time.throughput_fps` | fps | Throughput mode only; null in latency mode |
| `time.startup_ms` | ms | Model load + runtime init time |
| `time.first_inference_ms` | ms | Time to first inference result |

**Correctness Metrics**

| Metric key | Unit | Description |
|------------|------|-------------|
| `return_code` | int | Process exit code (0 = success) |

**ML Accuracy Metrics** (computed client-side by the Reporter from
`output.outputs` against the spec's `reference_outputs`, SRS-FUNC-017 — not
`JobMetrics` keys; each needs `reference_outputs`)

| Metric key | Unit | Workload type(s) | Description |
|------------|------|------------------|-------------|
| `ml.accuracy` | fraction | `classification`, `image_classification` | Fraction of correctly classified entries |
| `ml.precision` | fraction | `classification`, `image_classification` | Macro-averaged precision over true and predicted labels |
| `ml.recall` | fraction | `classification`, `image_classification` | Macro-averaged recall |
| `ml.f1_score` | fraction | `classification`, `image_classification` | Macro-averaged F1 score |
| `ml.map` | fraction | `object_detection` | Mean average precision at IoU 0.5 (all-point interpolation) |
| `ml.iou` | fraction | `object_detection`, `pixel_segmentation` | Mean localisation IoU (boxes) / mean mask IoU (segmentation) |
| `ml.mse` | squared units | `regression`, `time_series_forecasting` | Mean squared error |
| `ml.mae` | prediction units | `regression`, `time_series_forecasting` | Mean absolute error |
| `ml.r2` | fraction | `regression` | Coefficient of determination R² |
| `ml.mape` | fraction | `time_series_forecasting` | Mean absolute percentage error (0.05 = 5 %) |
| `ml.output_within_tolerance` | fraction | all | 1 when every output is within `precision_tolerance` of `precision_reference`, else 0 (SRS-FUNC-016) |

**Code Quality Metrics**

| Metric key | Unit | Description |
|------------|------|-------------|
| `static.critical_issues` | count | CRITICAL-severity SonarQube issues |
| `static.major_issues` | count | MAJOR-severity SonarQube issues |
| `static.warnings` | count | Total static analyser warnings |
| `coverage.line_pct` | % | Line coverage percentage |
| `coverage.branch_pct` | % | Branch coverage percentage |
| `coverage.function_pct` | % | Function coverage percentage |
| `coverage.lines_covered` | count | Absolute covered source lines |
| `coverage.lines_total` | count | Total instrumented source lines |

**CPU / Binary Metrics**

| Metric key | Unit | Description |
|------------|------|-------------|
| `cpu.avg_normalized_pct` | % | CPU utilisation normalised to all available compute |
| `binary.size_kb` | KB | On-disk binary size |
| `harness.docker_overhead_ms` | ms | Docker-backend diagnostic: container wall-clock minus the binary's own elapsed time |

**Power / Thermal Metrics**

| Metric key | Unit | Description |
|------------|------|-------------|
| `power.avg_watts` | W | Average power draw during inference |
| `power.peak_watts` | W | Peak power draw across all repetitions |
| `hardware.temperature_celsius` | °C | Average die/board temperature during the run |

The reference Runner's built-in collectors must cover at least the SRS-FUNC-005 set: execution outcome (`return_code`), execution time (`time.avg_ms`), peak memory (`memory.peak_rss_kb`), memory-leak absence (`memory.leaks_bytes`), line coverage (`coverage.line_pct`), and severity-graded static-analysis findings (`static.critical_issues`, `static.major_issues`). The other keys are populated where a backend can measure them and are otherwise `null`.

#### 4.5.4 Execution Flow

```rust
// Pseudo-code: API-driven orchestration

// Submit one job per testable requirement
let job_id = api_client.submit_job(&JobRequest {
    use_case: spec.use_case,           // workload type (SRS-FUNC-019)
    input: spec.input.clone(),
    repetitions: spec.repetitions,
    instrumentation: Instrumentation::None, // tooling jobs follow (§ below)
    mode: spec.mode,
    timeout_secs: spec.timeout_secs.unwrap_or(config.runner.job_timeout_secs),
    tags: [("requirement_uid", &spec.requirement_uid)].into(),
    ..Default::default()
}).await?;

// Poll until complete (exponential backoff)
let job = api_client.wait_for_completion(&job_id).await?;

// Evaluate constraints against returned metrics (flat map)
for constraint in &spec.constraints {
    let actual = job.metrics.get(&constraint.metric);  // e.g. "time.avg_ms"
    let outcome = evaluate(actual, constraint);
    results.push(outcome);
}
```

The orchestrator never runs tools directly — all measurement happens server-side
in the Runner (the Docker tool pipeline, §8.5). The orchestrator submits jobs and
reads the flat `JobMetrics` response. See §10 for how metrics are produced and how
the Runner is extended.

### 4.6 Compliant Requirements (Non-Testable)

Not all requirements can be verified by automated testing. Requirements verified
by **inspection**, **review**, **analysis**, or **demonstration** cannot be
expressed as SQT metric constraints - yet they must appear in the qualification
report as verified.

#### 4.6.1 The Problem

An `.sdoc` file may contain:

```strictdoc
[REQUIREMENT]
UID: REQ-ML-L-NFR-001
TITLE: ECSS compliance
STATEMENT: The ML-L shall be developed according to ECSS-E-ST-40C.
VERIFICATION_METHOD: Inspection, Review
```

There is no automated test that can check "was this standard followed?". The
verification evidence consists of documents, design reviews, and audits -
artefacts pre-placed on the Runner by the ML-L Provider. SQT Reporter has no way to
evaluate these directly.

#### 4.6.2 Solution: Server-Provided Requirements via `GET /api/v1/docs`

The server exposes its StrictDoc requirements documents through
`GET /api/v1/docs`. SQT Reporter fetches these once at session start and applies
the following rule:

| Requirement `VERIFICATION_METHOD` field | SQT treatment |
|---|---|
| Includes `Test` | Must be covered by a `.sqt.yaml` spec; evaluated normally |
| Does **not** include `Test` | Marked **compliant** on the server's authority |
| `STATUS: Deleted` | Dropped as withdrawn: not evaluated, not in the matrix (SRS-FUNC-018) |
| Requirement absent from server docs | Not applicable (not owned by server) |

Requirements in the second row - inspection-only, review-only, or
analysis-only - are recorded in the report with:

- `status: compliant`
- `evidence_source: server_declaration` (as opposed to `sqt_test`)
- The requirement's UID and title from the parsed `.sdoc`
- The list of declared verification methods

#### 4.6.3 Qualification Report Impact

The report's traceability matrix separates requirements by verification path:

```
Requirements Coverage
─────────────────────────────────────────────────────
Tested (via SQT specs):       REQ-ML-L-001 ✅  REQ-ML-L-003 ✅
Compliant by declaration:     REQ-ML-L-NFR-001 ✅  REQ-ML-L-NFR-002 ✅
Not covered:                  (none)
```

This gives auditors a complete picture without conflating two fundamentally
different verification modes.

---

### 4.7 API-Profile Qualification

*Design for SQT-SW-1 (SRS-FUNC-021 to SRS-FUNC-023; ADD components C-ORC-02,
C-ORC-04, C-ORC-07, C-ORC-08 and LLR-035). SRS-FUNC-021 (the declared API
profile, #161), SRS-FUNC-022 (the generic workload set, #162) and SRS-FUNC-023
(the API-profile coverage report, #163) are implemented.*

The SQT qualifies the ML-L against a **declared API profile**: the API elements
inside the qualification boundary. The SQT does not select the API or its elements
and is not tied to a particular API or model format; the selection is made and
justified in the ML Space Profile and the API and ML-L analysis (ML-TN-T1/T2,
APCO, WP100).

- **Declared API profile** (SRS-FUNC-021): a version-controllable YAML artefact
  `{name, version, elements: [{id, description}]}` referenced from
  `sqt-reporter.yaml` as `api_profile: <path>` (relative to the config file,
  like the spec files). Element ids are non-empty and unique; at least one
  element is required; unknown keys are refused. Its stable identifier is
  `sha256:<hex>` of the canonical JSON (RFC 8785) of the parsed profile, so
  formatting and comment changes do not change it. Specifications may declare
  `exercises: [element ids]`; an unknown id, or `exercises` without a declared
  profile, is refused at load. The Reporter treats the elements as opaque names
  and records the profile, with its identifier, in the evidence of every run:
  the profile file is copied into `evidence/api_profile/` and hashed in the
  manifest, and `provenance.api_profile` (`name`, `version`, `id`,
  `element_count`) is in the report and the traceability matrix, the PDF and
  terminal summary, and the QDP archive. Pre-flight prints the profile's name,
  version and id. `sqt schema api-profile` prints its JSON Schema.
- **Workload set** (SRS-FUNC-022): the SQT is delivered with a generic,
  representative workload set covering the workload types of the ML Space Profile
  (§5.2): one small synthetic workload per type in the top-level `workloads/`
  directory, embedded into the `sqt-reporter` binary (`include_str!`) because
  the release tarballs ship only the binary. A workload file has the
  specification format with `workload_id` (e.g. `sqt.builtin.regression`) in
  place of `requirement_uid` and a mandatory `use_case`, plus inline `input`,
  `reference_outputs` and `constraints`; workloads are not requirements and
  never become traceability rows. The configuration selects the set with
  `workloads: { builtin: all | none | [workload types], extra: [files] }`
  (absent = `none`; `extra` paths resolve against the configuration file,
  unknown workload types are refused, duplicate `workload_id`s are refused).
  Each workload is one job (sharing a job with a specification of the same
  workload type, input and measurement settings); the Reporter records per
  workload in `report.json`'s `workloads` section (PDF, terminal summary and
  per-workload evidence too): `loaded` (the binary started — the job did not
  fail with the never-ran `EXECUTION_ERROR` case of #144), `executed` (job
  complete with return code 0), `valid` (the outputs parse as the output shape
  of the workload's type, one entry per input entry, via the #151 parser) and
  its constraint outcomes. A workload whose triple is not all true, or whose
  constraints fail, fails the run (exit 1) like a failing specification.
  `sqt schema workload` / `schemas/sqt-workload.schema.json` publish the format.
- **Declared elements**: a workload file (in `workloads.extra`) may list the
  profile elements it exercises, validated like a specification's `exercises`;
  the built-in workloads declare none because the profile is project-specific.
- **Coverage report** (SRS-FUNC-023): the Reporter relates the run's results to
  the declared profile and reports every element, in profile order, in an
  `api_coverage` section of `report.json` (schema 3.4) and of
  `traceability.json`/`traceability.txt` (schema 3.2), and in the PDF and the
  terminal summary: `elements_total`, `exercised` and `not_exercised` counts,
  and per element `exercised: true` with an aggregate `outcome` and the
  `exercised_by` items — each specification (requirement UID) or workload
  (`workload_id`) that declares the element in `exercises` and was executed,
  with its outcome (`PASS`, `FAIL`, `INFRA_ERROR`, `NOT_SUPPORTED`,
  `CANCELLED`) — or `exercised: false` with `not_exercised_reason`
  `not_declared` ("not declared by any specification or workload") or
  `declared_not_executed` ("declared but not executed
  (blocked/cancelled/skipped)") and the `declared_by` items. An item was
  executed unless it was cancelled, blocked or skipped; a requirement UID with
  several specification results is one item. The aggregate outcome uses the
  traceability ranking: `FAIL` > `INFRA_ERROR` > `NOT_SUPPORTED` > `CANCELLED`
  > `PASS`. Without a configured profile the section is absent; a blocked run
  (version gate, pre-flight, docs unavailable) still writes it. A coverage gap
  is reported, not failed: the exit code stays governed by the specification,
  workload and output outcomes (SRS-OPS-001, AD-028).

---

## 5. REST API Interface (SQT Runner)

### 5.1 API Contract (OpenAPI Specification)

The full interface contract is defined in **`job-api.openapi.yaml`** at the root of
the repository. The spec is implemented by the **SQT Runner** (the `sqt-runner`
crate is the reference implementation); the **SQT Reporter** is the API client.

The contract is the ADD's applicable document AD-4 and its interface EI-1: it is
normative for the Reporter and for every Runner, and `sqt-types` (ADD C-SHR-01)
holds its data types once for both sides. `sqt-types/tests/openapi_contract.rs`
fails the build when the OpenAPI field names and the DTOs drift apart.

In contract 3.0 the orphan `JobInput` union was replaced by the inline form
`{ encoding: "utf8" | "base64", data: string }` and `JobRequest.input` points
at it (optional, `null` = no input); path inputs and dataset references were
dropped (#58). `VersionResponse` declares `max_input_bytes`, the Runner's
configured limit in decoded bytes. The workload field is `use_case` on both
sides.

#### Base URL
```
http://localhost:8080
```

#### Authentication
```http
Authorization: Bearer <token>
Content-Type: application/json
```

Bearer-token authentication on every contract operation (SRS-IF-006; decided,
§13.2 item 6). The Reporter reads the token from the environment variable named
by `runner.token_env` and never from the config file itself (ADD EI-5, LLR-003);
the Runner enforces it when `auth.token_env` is configured (§3.1), on the router
`main.rs` serves (one `handlers::router` function, which the tests exercise
route by route). Only `GET /api/v1/health` is unauthenticated. The Runner
compares the token in constant time and accepts the `Bearer` scheme in any
letter case with one or more spaces after it, as RFC 9110 defines the
credentials syntax (#147).

#### Design Principles

The Runner is configured at startup (via `sqt-runner.yaml`; `--host` and
`--port` only choose the bind address) with the hardware target, inference
engine, trained model, and main program. These are
**not** transmitted per job. The client (SQT Reporter) specifies only the workload type
(§5.2) and measurement parameters; the Runner returns everything it can measure.

A single job type covers all qualification activities: execution runs, instrumented
runs (valgrind/asan/gprof/coverage), and static analysis. In the reference
Runner, static analysis runs once per binary when its tool is configured (§8.5);
coverage is an instrumentation like the others, measured in a job of its own. The ADD lists *verification-activity invocation*
as a separate EI-1 operation class (SRS-FUNC-014, SRS-FUNC-015, SQT-SW-1): the
Reporter triggers project-declared activities and persists their outputs
verbatim. The contract has no such operation yet; how it is expressed is open
(§13.2 item 8).

**Session start protocol (SRS-IF-008):** Before submitting any job, the Reporter
calls `GET /api/v1/version` to verify the Runner's API contract version is
exactly the one declared by the Reporter binary (major 3, minor 0). An
incompatible version causes an immediate non-zero exit with a clear mismatch
message.

**Response schema validation (SRS-IF-007):** Every Runner response is validated
against the published contract schema before consumption: closed objects,
required fields, types and nullability, enumerations, numeric bounds and
timestamp formats. A non-conformant response causes the affected job to be
recorded as infrastructure-failed.

**Transient error retry (SRS-FUNC-020):** transient failures are retried up to
`runner.retry_max` more times, with back-off doubling from
`runner.retry_backoff_initial_secs` and capped at 60 s per retry (#156). After
the last retry the affected job is recorded as infrastructure-failed.
Connection set-up is bounded by 10 s, and `runner.request_timeout_secs` is an
idle timeout: the longest the client waits for the response headers and
between body chunks, so a large but steadily streaming response does not fail
(#156). An overall deadline derived from the configuration bounds a body that
trickles forever: `runner.request_timeout_secs` plus the time
`runner.max_response_bytes` may take at a conservative 64 KiB/s, and at least
twice the idle timeout. Any response body over `runner.max_response_bytes`
(default 256 MiB) fails the request with a non-retryable infrastructure error
naming the limit instead of being buffered further; it is not parsed (#156).
What counts as transient depends on whether the request may be sent twice:

| Failure | `GET` (version, docs, job status) | `POST /jobs` |
|---|---|---|
| Connection not established (refused, DNS, connect timeout) | retry | retry |
| Timeout, or connection reset before or during the response | retry | not retried |
| 502, 503, 504, 429 | retry | 503 only |
| 429 `QUEUE_FULL` | retried as transient | waited `Retry-After` and resubmitted, outside `retry_max` |
| 500 and 4xx | not retried | not retried |

The contract has no idempotency key, so a submission is sent again only when
the Runner cannot have created the job: the connection never came up, or the
Runner answered that it did not accept the request. Anything else could
duplicate the job. A response that triggered a retry is kept as run evidence
like any other. This is distinct from the steady-state polling backoff in §5.9.

**Queue full (429 `QUEUE_FULL`, contract 3.0, #160):** a full Runner queue
creates no job, so the Reporter waits the `Retry-After` seconds the Runner
sent (or its own retry back-off when the header is absent), caps the wait at
60 s, logs each wait at info level and resubmits. These waits do not count
against `runner.retry_max`; they are bounded by
`runner.job_safety_timeout_secs` from the first submission. Past that bound the
specification becomes an `INFRA_ERROR` whose message says the Runner's job
queue stayed full (keeping the Runner's `QUEUE_FULL` code).

**Credential redaction (SRS-OPS-005):** Bearer tokens are redacted from all
operational output (log lines, terminal summary, persisted evidence, verbose
request/response traces) at every verbosity level without exception. The token is
carried in a `Redacted` newtype whose `Debug`/`Display` print `[REDACTED]`
(`sqt-reporter/src/api/client.rs`), the ADD's "credential carrier" (LLR-003).
Every Runner response body is redacted as soon as it is read — before it is
recorded as evidence, parsed, or quoted in an error — so a token a Runner echoes
in a job response, an error body or a free-text field (`runner_os`, toolchain
versions, document text) reaches no file and no message. A URL that has a user
name or password is refused by configuration validation and stripped from every
URL the Reporter persists or prints (report config summary, provenance, evidence
metadata, logs, error messages).

**Single network egress (SRS-RES-002, ADD LLR-007):** `ApiClient` is the only
Reporter component that opens connections, and only to `runner.url`; it must not
follow URLs from responses. Current state: the `reqwest` client is built with its
default redirect policy, so an HTTP redirect from the Runner would be followed —
to be disabled.

### 5.2 Workload Types

The workload types are taken from the **ML Space Profile** (RD-5 / ML-TN-T1) and
enumerated once, in `sqt-types::WorkloadType`, so Reporter and Runner reason over
the same closed set; the Runner maps each workload type to the appropriate binary
invocation, input handling, and output interpretation (SRS-FUNC-019). On the wire
the field is named `use_case`, as published in `job-api.openapi.yaml`; the SRS, the
ADD and this document call it the *workload type* (AD-025).

| Workload type | Domain | Typical Input | Typical Output | `output.type` |
|---|---|---|---|---|
| `object_detection` | Computer vision | Images | Bounding boxes + class labels | `bounding_boxes` |
| `image_classification` | Computer vision | Images | Class label + confidence score | `classification_labels` |
| `pixel_segmentation` | Computer vision | Images | Per-pixel class mask | `segmentation_masks` |
| `classification` | Tabular ML | Feature vectors | Class label | `classification_labels` |
| `regression` | Tabular ML | Feature vectors | Scalar prediction | `regression_values` |
| `time_series_forecasting` | Sequential ML | Time series sequences | Forecast sequence | `timeseries_predictions` |

`OutputType` is a closed enum in `sqt-types` (`classification_labels`,
`bounding_boxes`, `segmentation_masks`, `regression_values`,
`timeseries_predictions`; `text` was dropped in contract 3.0). `output.type` in
the job response is not chosen by the Runner or the client: it is derived from
the job's workload type by this fixed mapping (`WorkloadType::output_type()` in
`sqt-types`), the Runner sets it from there, and the Reporter treats an unknown
value or one that contradicts the mapping for `use_case` as a contract violation
(`INFRA_ERROR`, SRS-IF-007, #53).

**Default session**: when a spec does not declare a workload type, the SQT Reporter
submits one job per supported workload type (SRS-FUNC-019). Jobs are queued on the Runner
side and polled concurrently by the Reporter. The loader expands such a spec into one
spec per workload type with the same requirement UID; the report marks each with
`workload_fan_out` and its `workload_type`, and the requirement passes only if every
workload type passed (traceability: a failed constraint outranks an infrastructure
error).

### 5.3 Measurement Modes

Each job runs in one of two modes, set by the `mode` field. The workload type is set by the `use_case` field (§5.2):

| Mode | Behaviour | Populated metrics |
|---|---|---|
| `latency` (default) | Each inference measured independently | `time.avg_ms`, `time.latency_p50/p95/p99_ms` |
| `throughput` | Backend maximises pipeline utilisation | `time.throughput_fps` |

The latency percentiles use the **nearest-rank** estimator over the ascending
sorted per-run times: `rank = ceil(p / 100 * n)`, clamped to `1..=n`, value =
`sorted[rank - 1]`; no interpolation. p50/p95/p99 need at least 2/20/100
measured runs. Tooling jobs (a job of their own for an instrumentation other
than `none`) run only after the primary job completed with `return_code` 0.

### 5.4 Instrumentation Options

| Value | Tool | Effect |
|---|---|---|
| `none` (default) | - | No overhead; use for benchmarks and accuracy runs |
| `asan` | AddressSanitizer | Memory error detection (buffer overflows, UAF, leaks); build mode only; populates `memory.asan_errors` and `asan_findings` (type, access, location, summary of each distinct error) |
| `valgrind` | Valgrind memcheck | Leak detection; the only value that populates `memory.leaks_bytes` |
| `gprof` | GNU profiler | Profiling; build mode only; returns the flat profile of the last measured run in `profile`; does not affect memory metrics |
| `coverage` | gcov + lcov | Built with `--coverage -O0`; build mode and a coverage image only; the only value that populates `coverage.*` |

Only one instrumentation option may be active per job. Timing metrics may reflect
instrumented execution when active and should not be compared to bare baselines.

The reference Runner maps each value to its tools in one place,
`executor::docker::instrumentation_plan`. A value it cannot provide (`valgrind`
without a Valgrind image; `asan`, `gprof` or `coverage` without a build step;
`coverage` without a coverage image) is refused at submission with 400
`VALIDATION_ERROR`. Static analysis and SonarQube run whenever they are
configured, whatever the value. The coverage image's `gcov` must match the build
image's compiler, since it reads the `.gcno`/`.gcda` files that compiler wrote.
The lcov invocation passes the directory and the tracefile as positional
parameters of `sh -c` (`"$1"`, `"$2"`), never as text spliced into the script.

**Error messages and the client (#145).** A `JobError` or `ErrorResponse`
returned to a client states the reason without the Runner's own host paths:
the Runner logs the message in full and replaces its configured paths (binary,
build paths, the job workspace) with `<runner-path>`. Environment variable
values of `binary.env` are never logged, only their names (SRS-OPS-005). The
job input is logged by encoding and size, never by content.

Static analysis and SonarQube depend only on the binary and its source, so the
reference Runner runs them once per analysed content and reuses the result in
every later job (`tools::analysis_cache`). The static-analysis key is the
SHA-256 of the whole directory tree the tool reads (relative paths and file
contents) plus the image, so an edited, added or removed source re-runs
cppcheck and a failed analysis is retried by the next job; the SonarQube key is
the project key plus the content hash of the analysed file. A key is computed
only when the analysis is configured, and file hashes are remembered per path,
size and modification time (#149). The SonarQube project key is
`docker.tools.sonarqube.project_key` when configured, else a stable key hashed
from the source path in build mode (two projects no longer share the literal
`binary`), else the pre-built binary's file name. Static analysis checks the
directory of the analysed file.

A job's `timeout_secs` bounds only the binary's runs, warm-up included (#68);
without it the reference Runner uses 60 s, and a value above `max_timeout_secs`
(default 24 h) is refused at submission with 400 `VALIDATION_ERROR` (#146).
Building the binary has its own
bound (`build.compile_timeout_secs`); a compile that outlasts it fails the job
with `EXECUTION_ERROR` (#149). Every measurement tool (Valgrind, coverage, the
ASan reports, gprof, static analysis) has a bound of 10 min, so a slow tool
cannot make the ML-L look too slow; a tool that exceeds its bound reports its
metric as `null`, not a failed job (contract, `timeout_secs`; #149). A
SonarQube query is bounded by the configured connect and request timeouts (5 s
and 10 s by default, #148) and by the job's own deadline, and it checks the
job's cancel flag while it waits, so a hung server cannot hold the slot beyond
the job's deadline. When the runs exceed the bound, the container is killed
and the job ends `timed_out` with no figures of the runs: a number of runs was
asked for, and a figure over fewer would not be the one requested. The wait for
a `docker run` process is exact (its exit wakes the wait; no poll tick in the
wall clock, #149), and a failure whose exit status was known before the kill
is the run's own result, not a timeout. The bound starts when `docker run`
starts, so container create/start-up is charged to it: Docker's attached
`docker run` gives no signal when the container's process begins
(`sqt-runner/METRICS.md`). The Reporter's `runner.job_safety_timeout_secs`
(default 4 h) sits only as a safety net above all of these and cancels a job
that reaches it (#115).

In build mode a successful compile is cached under
`<workspace>/.build-cache/<key>/` and copied into the next job's workspace when
sources, headers, include directories, engine library and build configuration
(instrumentation flags included) are unchanged (#149); any change gives a new
key and a fresh compile. The startup sweep leaves the hidden `.build-cache`
directory alone.

For `valgrind` the reference Runner runs the binary under memcheck with the
same arguments, the same input (`stdin`, `arg` or `env:VAR`), environment and
read-only mounts as a normal run (#149), in a container whose descriptor limit
is lowered with `--ulimit nofile=N:N` (default 1024,
`docker.tools.valgrind.nofile_limit`; Docker's default makes Valgrind abort
with `FATAL: Private file creation failed`). The binary's exit code under
Valgrind is checked as well: a non-zero exit or a `<fatal_signal>` in the XML
report leaves `memory.leaks_bytes` `null` (with the reason logged) rather than
reporting a leak figure of a run that did not finish cleanly.

For `asan` the reference Runner compiles with `-fsanitize-recover=address
-static-libasan` (the run image needs no libasan) and runs with
`ASAN_OPTIONS=halt_on_error=0:log_path=<workspace>/asan`, so a run continues
after an error and every error is reported, not only the first. It reads the
report files afterwards through a container of the run image (they are written
as root, mode 640); an error reported again (by a later repetition) counts
once. An error's location is the first frame of its stack outside the
sanitizer runtime and allocator; LeakSanitizer's leaks count as errors of type
`memory-leak`, located the same way in their allocation stack. For `gprof` the
binary writes `gmon.out` to the workspace; each run overwrites it, and the
Runner runs `gprof -b -p` on the last one in the build image. gprof profiles
only code compiled with `-pg`, i.e. `build.source`, not the pre-built engine
library it links.

For `asan` and `gprof` the response also carries `asan_findings` (the distinct
errors, with type, access and location) and `profile` (the flat profile). Neither
is a metric, so the Reporter has no constraint on them: a spec constrains
`memory.asan_errors` (the count), and the findings and the profile are kept only
in the run's raw Runner-response evidence.

### 5.5 API Endpoints

Three endpoints for qualification work, plus a version/health endpoint called once
at session start.

#### 5.5.0 Version / Health Check

**Endpoint**: `GET /api/v1/version`

Called before any job submission to verify API contract compatibility (SRS-IF-008).

**Response** (200 OK):
```json
{
  "api_version": "3.0",
  "runner_version": "1.2.3",
  "target_id": "x86_64-linux",
  "os": "Ubuntu 22.04",
  "toolchain_versions": {
    "gcc": "12.3.0",
    "valgrind": "3.21.0",
    "lcov": "1.16"
  },
  "max_concurrent_jobs": 1
}
```

The Reporter declares the one contract version it supports at compile time: the
`api_version` must be exactly major 3, minor 0. A mismatch causes immediate
non-zero exit before any job is submitted. The gate is strict because response
validation is strict (SRS-IF-007): response objects and enums are closed, so a
new field or enum value would be refused, and any other change — a removed or
renamed field, a changed type or bound — needs a new contract version that the
client must adopt. The Runner-supplied
fields (`runner_version`, `target_id`, `os`, `toolchain_versions`) are stamped
into every report for provenance (SRS-DATA-003). `runner_version` is the
Runner's crate version with its build stamp (`git describe` and commit), so the
report names the exact Runner build (SRS-CDR-001); the Reporter records it
verbatim.

#### 5.5.1 Submit Job

**Endpoint**: `POST /api/v1/jobs`

**Request Body**:
```json
{
  "use_case": "image_classification",
  "input": { "encoding": "base64", "data": "<base64-bytes>" },
  "repetitions": 10,
  "warmup_repetitions": 3,
  "instrumentation": "none",
  "mode": "latency",
  "timeout_secs": 60,
  "tags": { "requirement_uid": "REQ-ML-L-003", "git_sha": "a1b2c3d" }
}
```

The Runner uses the model, inference engine, and main program configured at startup.
The Reporter does not transmit the model — it only specifies the workload type
and measurement parameters.

The input is inline (`encoding` + `data`) or absent. The Runner decodes it and
writes it to `<workspace>/input/input.bin` in the job workspace, mounted
read-only into the tool containers; `binary.input_mode` decides whether the
binary reads it on stdin, from the path argument or from an environment
variable. The decoded bytes are bounded by the Runner's `max_input_bytes`
(`job_input.max_bytes`, default 64 MiB), declared in `GET /api/v1/version`; a
larger input is refused with 400 `VALIDATION_ERROR` naming the size and the
limit, and SQT Reporter refuses it before submitting any job. SQT Reporter
holds spec inputs inline (shared once per spec, not copied per result) and the
Runner's HTTP body limit is sized to admit an input up to `max_input_bytes`
base64-encoded plus JSON framing (`PAYLOAD_TOO_LARGE` above that, #156).

**Response** (202 Accepted):
```json
{ "job_id": "job-abc123", "status": "accepted", "created_at": "2026-03-06T10:00:00Z" }
```

**Response** (429 Too Many Requests — queue full, #160): `ErrorResponse` with
code `QUEUE_FULL` and a `Retry-After` header in seconds; no job is created.
The Reporter waits and resubmits as described in §5.1.

#### 5.5.2 Get Job Status

**Endpoint**: `GET /api/v1/jobs/{job_id}`

**Response** (terminal - job complete):
```json
{
  "job_id": "job-abc123",
  "use_case": "image_classification",
  "mode": "latency",
  "repetitions": 10,
  "status": "complete",
  "created_at": "2026-03-06T10:00:00Z",
  "started_at": "2026-03-06T10:00:01Z",
  "completed_at": "2026-03-06T10:00:05Z",
  "hardware": {
    "type": "cpu",
    "model": "GR740 Leon4",
    "cores": 4,
    "memory_total_kb": 131072,
    "accelerator_model": null,
    "clock_mhz": 250.0,
    "os": "RTEMS 6"
  },
  "metrics": {
    "return_code":               0,
    "time.startup_ms":           312.5,
    "time.first_inference_ms":   145.2,
    "time.avg_ms":               87.3,
    "time.latency_p50_ms":       85.1,
    "time.latency_p95_ms":       99.2,
    "time.latency_p99_ms":       103.4,
    "time.throughput_fps":       null,
    "memory.avg_rss_kb":         3200.0,
    "memory.peak_rss_kb":        4096.0,
    "memory.stack_kb":           48.0,
    "memory.heap_allocations":   0,
    "memory.leaks_bytes":        null,
    "memory.asan_errors":        null,
    "cpu.avg_normalized_pct":    24.3,
    "power.avg_watts":           4.2,
    "power.peak_watts":          5.8,
    "hardware.temperature_celsius": 52.3,
    "coverage.line_pct":         87.2,
    "coverage.branch_pct":       72.1,
    "coverage.function_pct":     95.0,
    "coverage.lines_covered":    1234,
    "coverage.lines_total":      1416,
    "static.warnings":           1,
    "static.critical_issues":    0,
    "static.major_issues":       3,
    "binary.size_kb":            412.0
  },
  "output": {
    "type": "classification_labels",
    "result_consistent": true,
    "outputs": [
      { "label": "spacecraft", "confidence": 0.983 },
      { "label": "solar_panel", "confidence": 0.971 }
    ],
    "outputs_checksum": "a3f1c2d4e5b6..."
  }
}
```

**Status values**: `accepted` | `running` | `complete` | `timed_out` | `failed` | `cancelled`

**Terminal states**: `complete`, `timed_out`, `failed` and `cancelled`. SQT stops polling when the job
reaches a terminal state. A `complete` job may have `null` metric fields - those indicate
unavailable tools, not infrastructure failure, and a broken or timed-out measurement tool
is encoded only as null metrics plus a `tool_errors` entry (contract 3.0, #160):

```json
"tool_errors": [{ "tool": "valgrind", "reason": "valgrind: failed to read XML output" }]
```

`tool_errors` is a required array on every `JobStatusResponse` (empty when every tool
worked). The reference Runner names its tools `valgrind`, `asan`, `gprof`, `lcov`
(coverage), `static_analysis`, `sonarqube` and `binary_size`. A constraint on a metric that
is null because of a tool error fails (SRS-REL-002) and its message names the tool and
reason; the tool errors are shown per specification in `report.json` (report schema 3.2)
and the PDF. A `timed_out` job's runs exceeded `timeout_secs`: an ordinary run outcome
(ADD SDD-SEC-004), which SQT records as FAIL of every constraint without a figure, not as
INFRA_ERROR. A `failed` status means the job could not run to the end; SQT records it as
INFRA_ERROR. Both carry `error`, a `JobError`:

```json
{ "code": "EXECUTION_ERROR", "message": "compilation failed (exit 1)", "details": { "stage": "compile" } }
```

| `error.code` | Status | Meaning |
|---|---|---|
| `TIMEOUT` | `timed_out` | The binary's runs outlasted `timeout_secs` |
| `EXECUTION_ERROR` | `failed` | The binary-under-test could not be built or started |
| `INFRASTRUCTURE_ERROR` | `failed` | The Runner's own infrastructure failed (container engine, workspace, configuration) |
| `CANCELLED` | `cancelled` | The client cancelled the job (contract 3.0, #63) |

A measurement tool that fails — after a successful or a failed run, or because it exceeded
its own time bound — never fails the job: its metrics are `null` and `tool_errors` says why.
Static analysis and SonarQube are not instrumentations; their failure likewise leaves their
figures null with a `tool_errors` entry.

A binary that never started is not a measurement either (#144). When `docker run` ends with
docker's failure code (125 to 127) and docker, the container's shell or GNU time says on
stderr that it could not start the binary — a missing or non-executable binary, a missing or
bad image, `exec format error` — the job ends `failed` with `EXECUTION_ERROR` and reports no
metric, instead of the exit code and wall clock of the failed start. A binary that exits
with 125 to 127 itself is an ordinary run: the evidence on stderr, never the code alone,
decides.

**Cancellation** (`POST /api/v1/jobs/{job_id}/cancel`, contract 3.0, SRS-OPS-008): a queued
job leaves the queue at once (200, `cancelled`); a running one is stopped (202, still
`running`) and ends `cancelled` within moments; a finished one is left as it is (200). The
request is idempotent. A cancelled job reports no metrics or output. The reference Runner
stops a running job by killing its container: every step of a job runs on one thread, whose
`docker run` calls watch the job's cancellation flag (`docker::with_job`), so a container
running is killed and none is started after it; the container's deterministic name
(`sqt-<job id>-<n>`) lets `docker rm -f` remove it even when the cancel arrives while it is
still being created (#148). Every cancellation window ends `cancelled` — during workspace
creation, in an instrumentation tool after a failed primary run, or on a failure before the
result is stored — except that an execution that already produced a complete result keeps
`complete`: the cancel arrived too late, and a finished job is left as it is. The execution
slot is released only after the job's workspace has been cleaned up (#148).

SQT counts a job's time in the Runner's queue apart from its execution: it waits up to
`runner.queue_timeout_secs` (default 3600) while the job is `accepted`, and once the job
has started, up to `runner.job_safety_timeout_secs` (default 14400, 4 h). That is a safety
net for a Runner that stops progressing, not a run bound: the Runner bounds every phase
itself (the binary's runs by `timeout_secs`, build by `compile_timeout_secs`, each tool by
its own timeout) and ends an overlong job `timed_out` (#115). At load a spec's
`timeout_secs` plus a 10 % margin (at least 1 s) is refused if it reaches
`runner.job_safety_timeout_secs`, so the safety net never cancels a job the
Runner was still allowed to finish (#152). When either bound is reached,
the Reporter cancels the job on the Runner and records it as INFRA_ERROR (`SAFETY_TIMEOUT`
for the run bound, `QUEUE_TIMEOUT` for the queue), so no job is left queued or running
there (SRS-OPS-008).

#### 5.5.3 Health Check

**Endpoint**: `GET /api/v1/health`

A lightweight liveness and readiness probe intended for load balancers, Docker
health checks, Kubernetes probes, and CI scripts that need to confirm the Runner
process is up and accepting requests before submitting jobs.

Unlike `GET /api/v1/version` (which is part of the session-start protocol and
performs API-version compatibility verification), `/health` is a pure operational
probe: it does not carry version semantics and must never be used to gate API
compatibility. Its contract is deliberately minimal so that monitoring
infrastructure can call it without understanding the SQT API.

**What "healthy" means** (all conditions must hold):

| Condition | Check |
|---|---|
| Process is alive and the HTTP server is accepting connections | The endpoint is reachable at all |
| Job queue is operational | In-memory `JobStore` is readable without error |
| Execution semaphore is available | Semaphore has not been permanently closed |
| Workspace directory exists | The configured `workspace` path is present on the filesystem |
| Execution backend ready (#148) | Docker answers and a run image is configured |

If the docs directory is configured, the health check additionally verifies that
it exists and is readable. A missing docs directory is reported as `degraded`
rather than `unhealthy` because it does not prevent job execution; `GET
/api/v1/docs` answers 503 `DOCS_UNAVAILABLE` in that case (§5.10, #160). A
Runner with no docs directory configured is also `degraded` (`docs_dir:
not_configured`) but `/docs` answers 200 with an empty list: it declares no
documents.

The execution backend is re-checked on every probe (#148): the Docker daemon
(`docker info`, 3 s bound) is asked again when the cached answer is older than
10 s, and a Runner without a configured run image is not ready. An unreachable
Docker daemon or a missing run image reports `degraded` (200), never
`unhealthy`, and the contract's checks object is left unchanged. A job
submitted to a Runner without a run image is refused at submission with 400
`VALIDATION_ERROR`.

**Response** (200 OK — healthy):
```json
{
  "status": "healthy",
  "runner_version": "1.2.3",
  "target_id": "x86_64-linux",
  "checks": {
    "job_store": "ok",
    "workspace": "ok",
    "docs_dir": "ok"
  }
}
```

**Response** (200 OK — degraded, docs directory missing or unreadable):
```json
{
  "status": "degraded",
  "runner_version": "1.2.3",
  "target_id": "x86_64-linux",
  "checks": {
    "job_store": "ok",
    "workspace": "ok",
    "docs_dir": "missing"
  }
}
```

**Response** (503 Service Unavailable — unhealthy, workspace missing):
```json
{
  "status": "unhealthy",
  "runner_version": "1.2.3",
  "target_id": "x86_64-linux",
  "checks": {
    "job_store": "ok",
    "workspace": "missing",
    "docs_dir": "ok"
  }
}
```

**Status semantics:**

| `status` | HTTP code | Meaning |
|---|---|---|
| `healthy` | 200 | All checks passed; ready to accept jobs |
| `degraded` | 200 | Core functionality operational; non-critical check failed (e.g. docs directory missing) |
| `unhealthy` | 503 | Critical check failed; do not submit jobs |

**SQT Reporter behaviour:** The Reporter does **not** call `/health` during a
qualification session. The session-start protocol uses `GET /api/v1/version`
(SRS-IF-008). The `/health` endpoint is for infrastructure tooling only.

**Authentication:** The `/health` endpoint does **not** require a Bearer token. It
must be reachable by monitoring probes that have no knowledge of qualification
credentials. Operators who wish to restrict access should do so at the network
layer (e.g. allow-list the monitoring subnet in a firewall or reverse proxy).

### 5.6 Output Handling and Accuracy Metrics

The server returns model outputs directly in the job response. `output.outputs`
always contains **one entry per input item** - never one per repetition.
Repetitions exist for statistical measurement only. `output.type` is the
`OutputType` the job's workload type maps to (§5.2).

In the reference Runner the binary's **stdout** is its inference output, and the
whole stdout is parsed as one JSON document (it is not split into lines): a JSON
array yields its elements as the `outputs` entries (one per input item in the
batch), any other single JSON value yields one entry, empty or whitespace-only
stdout yields an empty `outputs`, and stdout that is not valid JSON is wrapped
as one JSON string entry (which matches no per-entry schema). Each entry follows
the schema of `output.type`: `classification_labels` `{label, confidence}`,
`bounding_boxes` an array of `{label, confidence, x, y, w, h}`,
`segmentation_masks` a base64-encoded PNG, `regression_values` a number,
`timeseries_predictions` an array of numbers.

For all workload types (including `pixel_segmentation`), the server executes all
`repetitions` and transfers the output batch once. `result_consistent` records
whether every repetition produced bit-identical results:

```
output.result_consistent = true   → all N repetitions agreed
output.result_consistent = false  → non-determinism detected (possible hardware fault)
```

SQT Reporter computes the `ml.*` metrics client-side by parsing
`output.outputs` and the spec's `reference_outputs` with the per-entry shape of
`output.type` (#151) and comparing them (SRS-FUNC-017). A shape that does not
parse, an unparseable reference, an empty output and an extra prediction all
fail the `ml.*` constraints with a message naming the entry and expected shape
— never a silent pass (SRS-REL-002). A missing prediction (shorter output list
than reference) counts as wrong and stays in the denominator.

- **`classification_labels`** (`classification`, `image_classification`):
  `ml.accuracy` is the fraction of correctly predicted labels, and
  `ml.precision`, `ml.recall` and `ml.f1_score` are **macro-averaged** over a
  per-class confusion matrix built over the union of true and predicted labels
  (classes with no support and no predictions are excluded, and a class with a
  zero denominator contributes 0; #150).
- **`bounding_boxes`** (`object_detection`): `ml.map` is the mean average
  precision at IoU 0.5 over the labels of the reference boxes. Detections of a
  label are ordered by confidence descending and matched greedily (highest IoU
  first) one-to-one to unmatched reference boxes of the same label and image;
  a match needs IoU ≥ 0.5. AP is the area under the all-point interpolated
  precision-recall envelope (VOC2010+/COCO style). `ml.iou` is the mean
  localisation IoU: for every reference box, the highest IoU with a prediction
  of the same label in the same image (0 if none), averaged over reference
  boxes.
- **`segmentation_masks`** (`pixel_segmentation`): the approved ADD lists no
  metric for this workload; `ml.iou` is defined as the mean mask IoU (#151). For
  each mask pair (decoded from base64 PNG, same dimensions required), IoU is
  computed per non-background pixel label (a label is the pixel's RGB(A) value;
  a black pixel or a fully transparent pixel is background), and the per-pair
  values are averaged over the masks of the batch.
- **`regression_values`** (`regression`): `ml.mse`, `ml.mae` and `ml.r2`. R² is
  `1 - SS_res / SS_tot`; when every reference value is equal (`SS_tot = 0`), R²
  is 1.0 for a perfect prediction and 0.0 otherwise.
- **`timeseries_predictions`** (`time_series_forecasting`): `ml.mse`, `ml.mae`
  and `ml.mape` over the flattened sequences (same length per entry required).
  `ml.mape` is a fraction (`0.05 = 5 %`) and is unavailable when a reference
  value is 0.

Precision compare (`ml.output_within_tolerance`) recurses into nested arrays to
any depth, and a shape mismatch is not within tolerance. Empty inputs produce no
metric (absent), never `1.0`. An
`outputs_checksum` (SHA-256 of the canonical JSON of the outputs array, RFC 8785;
`sqt_types::canonical`) enables cross-session
reproducibility verification without re-transferring the data.

**Reproducibility evidence (SRS-REL-004):** The Reporter records `result_consistent` in
the per-run evidence for every job regardless of whether a reproducibility constraint is
declared. A spec may include a reproducibility constraint:

```yaml
- metric: output.result_consistent
  operator: eq      # eq or ne only; an ordering operator is refused at load
  value: true       # a YAML boolean, never a number
```

`output.result_consistent` is the Runner's own reproducibility indicator, read from the
job response's `output` block (it is not a `JobMetrics` key). The SQT never compares
outputs itself (SRS-REL-004, last sentence). A response without an `output` block
therefore leaves the metric unavailable and the constraint fails (SRS-REL-002).
Non-identical outputs are recorded neutrally — without root-cause attribution — as
non-determinism evidence.

In the report, `target.result_consistent` of a specification is combined over every job
of its requirement (all workload types of a fan-out specification, and any further spec
for the same UID): `true` when every job reported bit-identical outputs, `false` when
one reported non-identical outputs, and `null` (omitted from the JSON) when a job
reported no indicator at all.

### 5.7 CPU Utilisation Normalisation

**Decision**: normalise server-side (see AD-013).

`cpu.avg_normalized_pct` is computed by the server as:

```
cpu.avg_normalized_pct = (average CPU used across all cores) / (core_count * 100) * 100
```

- 100 % means all available compute was fully saturated throughout the run.
- This formula is unambiguous regardless of hardware type (CPU, GPU, FPGA, NPU).
- The `hardware` descriptor in the response provides `cores` and `type` for users
  who need to reconstruct the per-core percentage.

### 5.8 Error Handling

**Standard Error Response**:
```json
{
  "error": {
    "code": "VALIDATION_ERROR",
    "message": "timeout_secs must be at least 1, got 0",
    "timestamp": "2026-03-06T10:00:00Z"
  }
}
```

**Error Codes**:
- `VALIDATION_ERROR`: Invalid request parameters (e.g., unknown workload type, an inline job `input` that is not valid base64 or whose decoded bytes exceed `max_input_bytes`, §5)
- `NOT_FOUND`: Job not found
- `TIMEOUT`: Reserved; no route returns it (a job that outlasts its timeout ends `timed_out` with `error.code` `TIMEOUT`, not an `ErrorResponse`)
- `UNAUTHORIZED`: Missing or invalid Bearer token
- `PAYLOAD_TOO_LARGE`: The request body exceeds the Runner's HTTP body limit (413). The reference Runner sizes it to admit `max_input_bytes` decoded bytes base64-encoded plus 64 KiB of JSON framing (`ceil(max_input_bytes / 3) * 4 + 65536`); an input over `max_input_bytes` is 400 `VALIDATION_ERROR`
- `QUEUE_FULL`: The Runner's job queue is full (429, #160); no job was created. The response carries `Retry-After` in seconds; the Reporter waits and resubmits
- `DOCS_UNAVAILABLE`: The Runner's configured requirement documents directory is missing or cannot be read (503, #160); distinct from a 200 with an empty `documents` list
- `INTERNAL_ERROR`: Internal server error

`details` is an optional object with free-form keys (contract 2.0; a string before).
The reference Runner fills it where it has structured context; a broken measurement tool is
not an error, it is a `tool_errors` entry on the job response. The validation errors above
carry a message alone.

**SQT Reporter behaviour on error responses (SRS-REL-003):** The Reporter surfaces the
Runner-supplied `error.code`, `error.message`, and `error.details` in both the terminal
summary and the persisted run evidence (`error_code`, `error_message`, `error_details` of
the INFRA_ERROR outcome, and — since #117 — of a NOT_SUPPORTED outcome the Runner's
refusal produced), for an `ErrorResponse` and for a failed job's `JobError` alike;
`TRANSPORT_ERROR` marks a request the Runner never answered. The three operationally distinct error classes —
endpoint unreachable (connection error), authentication failure (`UNAUTHORIZED`), and
request validation failure (`VALIDATION_ERROR`) — shall be distinguishable to the operator
in the terminal output without requiring inspection of raw logs.

### 5.9 Polling Strategy

SQT Reporter implements exponential backoff for all polling (SRS-PERF-003).
Results are embedded in the GET response — no separate fetch is needed.

```
initial delay: 1 s
backoff factor: x2 per poll
maximum delay: 30 s (configurable: runner.poll_interval_max_secs)
```

**Concurrent polling (SRS-PERF-001):** The Reporter submits all jobs first
(receiving job IDs via 202 Accepted), then polls all outstanding IDs
concurrently — one async task per job. When the total number of in-flight jobs
exceeds `max_concurrent_jobs` (SRS-PERF-002), further submissions queue until
in-flight slots free up. The effective bound is the configured one (default **8**),
lowered to whatever the Runner declares in its `/version` response
(`max_concurrent_jobs`), so a serial Runner gets one job at a time; when the
Runner declares no concurrency, the configured bound (default 8) applies; a
declared 0 is refused as a non-conformant response before any job is submitted
(SRS-IF-007). A submission answered 429 `QUEUE_FULL` is waited out
(`Retry-After`, capped at 60 s, outside `retry_max`, bounded by
`job_safety_timeout_secs`) and resubmitted (§5.1). The per-job polling tasks
run independently; a job completing early does not delay evaluation of
subsequent specs.

**Runner-side execution:** The Runner currently executes one job at a time
(concurrency limit = 1 on the Runner). This is a valid initial implementation:
the SRS allows any concurrency bound ≥ 1 on the Runner side. Wall-clock at the
Reporter is therefore the sum of all job execution durations in the current
configuration; this will improve as Runner concurrency increases.

### 5.10 Requirements Documents Endpoint

**Endpoint**: `GET /api/v1/docs`

Returns the StrictDoc requirements documents managed by the server. Called
once per qualification session before any jobs are submitted.

**Response** (200 OK):
```json
{
  "documents": [
    {
      "filename": "ml-l-requirements.sdoc",
      "title": "ML-L Software Requirements Specification",
      "content": "[DOCUMENT]\nTITLE: ML-L Software Requirements Specification\n..."
    }
  ]
}
```

- `documents` may be an empty array if the server has no requirements documents configured:
  a valid "the Runner declares no documents" answer. It is different from **503
  `DOCS_UNAVAILABLE`** (contract 3.0, #160), which the reference Runner answers when a
  configured docs directory is missing or cannot be read; `/health` reports that as
  `degraded`.
- The reference Runner caches the encoded response and rebuilds it only when a
  file's size or mtime or the directory listing changes (#146).
- `content` is the full raw StrictDoc text, UTF-8 encoded with LF line endings.
- `title` is provided as a convenience; SQT Reporter parses `content` authoritatively.

**SQT Reporter behaviour**:

1. Fetch `GET /api/v1/docs`. If the fetch fails after retries (transport error,
   401, 500, 503 `DOCS_UNAVAILABLE`, unparsable body), the run stops before any
   job is submitted with the clear message "the Runner's requirement documents
   are unavailable: …" and exit code 1 (the blocked-run rule: every spec is
   reported BLOCKED in the blocked-run report), as pre-flight fails too: a
   failed discovery is not an empty one (#160). An empty `documents` array
   proceeds with the project's specs only: the terminal summary and report
   (`discovery.status: empty`) say that no Runner-declared requirements were
   obtained, pre-flight warns that the matrix will be built from the specs only,
   and the traceability matrix is still written with one `project_declared` row
   per project spec requirement UID and a note that no requirement baseline was
   available so coverage against it could not be checked (report JSON and PDF
   carry the same note) (SRS-FUNC-018, SRS-FUNC-010).
2. Parse each `content` string as StrictDoc; extract all `[REQUIREMENT]` blocks.
3. For each requirement, inspect the verification method (`VERIFICATION_METHOD`, or the older `VERIFICATION`):
   - Contains `Test` → schedule for normal constraint evaluation (requires a listed spec in config).
   - No `Test` → record as `compliant` with `evidence_source: server_declaration`.
4. Include all requirements in the report traceability matrix, grouped by verification path.
5. Preserve every document and attachment verbatim in the run's evidence
   (`evidence/discovery/documents/`, `evidence/discovery/attachments/`,
   attachments base64-decoded; the raw response stays under `evidence/runner/`).
   The report's `discovery` block lists each with its evidence id and the
   requirement counts.

See **Section 4.6** for the full rationale and report output format.

---

## 6. Scope Definition

### 6.1 SQT Runner Scope (Ateleris)

#### ✅ IN SCOPE

1. **REST API Server**
   - Implement `job-api.openapi.yaml` endpoints (`GET /api/v1/health`, `GET /api/v1/version`, `POST /api/v1/jobs`, `GET /api/v1/jobs/{id}`, `GET /api/v1/docs`)
   - Job queue and sequential job execution (one job at a time)
   - Configuration via YAML (artifact paths, target selection, etc.)

2. **Document Store**
   - Serve pre-placed ML-L Provider artifacts via `GET /api/v1/docs`
   - Configurable paths so users need not modify source code

3. **AI System Assembly**
   - Assemble inference engine + trained model + main program into a runnable task
   - Exact mechanism TBD (depends on ML-L Provider delivery format; see Section 8)

4. **Workload Test Execution**
   - Execute each representative workload against the assembled AI system: load, execute, return a valid result (SRS-FUNC-022)
   - Collect and return results as job metrics

5. **Performance Test Execution**
   - Execute timing, memory, and throughput benchmarks
   - Collect and return metrics in the standard job response schema

6. **Target Abstraction Layer** (execution backend, ADD C-RNR-03)
   - x86\_64 / Linux via the Docker backend **[shipped]**
   - GR740 (LEON4) and GR765/NOEL-V through functional emulation (QEMU, Renode, SIS) behind the Runner **[planned, SQT-SW-2]** — per SQT-TN-AP; no backend for it exists yet
   - On-target runs on Gaisler-hosted boards (SSH, GRMON) **[opportunistic]** — automation TBC in SQT-TN-AP
   - Architecture designed to add new targets without changing the Reporter or API contract

#### ❌ OUT OF SCOPE for SQT Runner

1. **Report Generation** - the Reporter produces all reports and the QDP
2. **Requirements Management** - requirements are parsed and evaluated by the Reporter
3. **ML model conversion / quantization** - the ML-L Provider supplies the model as-is
4. **Cross-compilation of ML-L binaries** - the ML-L Provider supplies pre-built binaries
5. **Procured target hardware** - none: TSIM is not procured and the SB740 board is not provided (SQT-TN-AP); emulated timing and memory figures are observations, not normative for the SQT

### 6.2 SQT Reporter Scope (Ateleris)

The SQT Reporter is what the SRS calls the **Orchestrator**.

#### ✅ IN SCOPE

1. **Configuration Management**
   - Parse YAML configuration files; validate before any job submission (SRS-FUNC-002)
   - Explicitly registered test specs — no auto-discovery from filesystem (SRS-MAINT-002)
   - Exit non-zero with the offending field identified on invalid config

2. **Session Start Protocol**
   - API version compatibility check via `GET /api/v1/version` (SRS-IF-008)
   - Bearer-token validation: configured-but-empty token → non-zero exit before any job (SRS-IF-006)
   - Credential redaction from all output at all verbosity levels (SRS-OPS-005)

3. **Pre-flight Validation Mode (SRS-OPS-007)**
   - `--preflight` flag: validate config, fetch docs, verify reachability and auth, validate spec files, report unit-reconciliation warnings, and run the requirement-coverage gate
   - Exits without submitting any job; reports outcome in same channels as a full run
   - The ADD (LLR-017) includes contract-version negotiation; pre-flight now applies the same check as a full run

4. **Requirement Discovery** (ADD C-ORC-04, LLR-018)
   - Fetch the Runner-declared requirements and compliance evidence via `GET /api/v1/docs`
   - If empty document set → proceed with project-declared specs + emit diagnostic (SRS-FUNC-018)
   - Preserve the returned evidence verbatim (not yet: F-M11)
   - No separate "ECSS compliance" judgement of the documents: non-Test requirements are accepted on the Runner's declaration; the only gate is the UNCOVERED check of item 5

5. **Requirements Management**
   - Parse Strictdoc requirements from fetched documents
   - Classify by verification method: Test-verifiable vs compliant-by-Runner-declaration (SRS-FUNC-018)
   - Test requirement without a registered spec → UNCOVERED → non-zero exit before any job (§13.2 item 9)
   - Build requirements database and traceability matrix

6. **REST API Client (to SQT Runner)**
   - Concurrent job submission: submit all jobs, receive job IDs (202 Accepted) (SRS-PERF-001)
   - Bounded concurrency: `max_concurrent_jobs` semaphore, lowered to the Runner's declared
     `max_concurrent_jobs` (SRS-PERF-002)
   - Concurrent polling of all outstanding IDs with exponential backoff (SRS-PERF-003)
   - Per-job timeout enforcement; project-default applied when spec omits one (SRS-PERF-004)
   - Response schema validation before consuming (SRS-IF-007)
   - Transient error retry with bounded back-off (SRS-FUNC-020)

7. **Metric Constraint Evaluation**
   - Unit-aware evaluation: reconcile compatible units (ms↔s, KB↔bytes) (SRS-FUNC-004)
   - Map null/absent metrics to failed constraints (SRS-REL-002)
   - Reject vacuous passes: zero-constraint specs recorded as FAIL (SRS-REL-001)
   - Implicit exit-code gate (#144): a spec that does not constrain `return_code` fails when the primary job's binary exited non-zero or reported no `return_code`; reported as its own `return_code == 0` outcome. A spec that constrains `return_code` is decided by that constraint alone (SRS-OPS-001, SRS-REL-002)
   - Numerical output precision comparison against reference values (SRS-FUNC-016)
   - Client-side accuracy metric computation per workload type (SRS-FUNC-017), keyed on `output.type`:
     - `image_classification` / `classification`: accuracy, macro-averaged F1, precision, recall
     - `object_detection`: mAP@0.5 (all-point interpolation), mean localisation IoU
     - `regression`: MSE, MAE, R²
     - `time_series_forecasting`: MSE, MAE, MAPE
     - `pixel_segmentation`: mean mask IoU (ADD lists no metric; decision #151)

8. **Partial-Failure Semantics (SRS-OPS-006)**
   - Infrastructure-failed jobs do not abort the run
   - Remaining specs continue to be evaluated
   - `INFRA_ERROR` outcome is distinct from `PASS` / `FAIL` in reports and exit code
   - `NOT_SUPPORTED` (an instrumentation the Runner refuses) is distinct from `FAIL` and `INFRA_ERROR` in reports; it exits 1
   - `CANCELLED` (a job cancelled on the Runner: on a second signal, or by the Runner operator, another client or the Runner's bounds) is distinct from `INFRA_ERROR` and is counted in `summary.cancelled` separately; in a run a termination signal interrupted the run exits 2, otherwise an un-signalled `CANCELLED` fails the gate (exit 1) because the requirement was not verified (#119, #154, SRS-OPS-001)

9. **Graceful Shutdown (SRS-OPS-008)**
   - On SIGTERM: stop submitting new jobs, await in-flight polls, persist partial run result;
     a job the signal skipped (primary or tooling) is reported BLOCKED (`RUN_ABORTED`), not as
     an infrastructure error (#118)
   - On a second signal: cancel every job still in flight on the Runner and wait up to 30 s for
     each to be acknowledged (`cancelled`, or its final status if it finished first), so no job
     is left running there; the HTTP calls of the cancel and its polls are bounded by that
     window too; a cancelled spec is shown as CANCELLED (its own outcome kind, counted in
     `summary.cancelled`), not as FAIL or INFRA_ERROR, and a failed cancel stays CANCELLED with
     the cancel error in the evidence (#119, #154)
   - A third signal — or the settle window passing without the run ending — ends the process at
     once with exit code 2; both signal handlers are installed once for the run, so the second
     signal is never lost (#154)
   - A submission in flight when the first signal arrives is cancelled on the Runner as soon as
     the Runner accepts it, and never left running (#154)
   - Exit code 2 (interrupted) — distinct from 0 (all-pass) and 1 (any-fail/infra-error)
   - A Runner-side cancellation without a signal is a gate failure (exit 1) (#154)

10. **Evidence Collection**
    - Aggregate all job results and static documents
    - Build requirements traceability matrix (machine-readable + human-readable)
    - Organize qualification artifacts per run under a timestamped, uniquely identified location (SRS-OPS-004, ADD LLR-024; not yet: F-M4)
    - Persist raw Runner responses and outcomes before rendering any report (ADD LLR-025)

11. **Report Generation** (ADD C-ORC-08)
    - JSON machine-readable report and a PDF summary, all rendered from one report data model (ADD LLR-026); HTML deferred (§9.1)
    - Every output carries `schema_version` field; within major version: additive changes only (SRS-DATA-001)
    - Every output stamped with: SQT binary version, Runner-supplied identifiers (version, hardware, OS, toolchain), loaded project configuration — tokens redacted (SRS-DATA-003)
    - Traceability matrix in machine-readable and human-readable representations (SRS-FUNC-010)
    - Produce QDP (Quality Data Package)

12. **Per-step Progress Signals (SRS-FUNC-012)**
    - At each qualification workflow step emit a signal sufficient for the operator to
      determine: the current step, the outcome of the previous step, and any required
      intervention — without consulting an external runbook
    - The process steps are an enum, in the order a run performs them, each mapped to the
      SRS-SEC-003 activity it implements: configuration and specifications (activity 2),
      Runner contract version check (SRS-IF-008), requirements discovery and baseline
      (activity 1), specification coverage check, job execution and measurement
      (activity 3), external verification-activity triggering (activity 4), API-profile
      qualification (activity 5), constraint evaluation (activities 6 and 7), report,
      evidence, traceability and QDP (activity 8)
    - Activities the SQT does not perform yet stay in the step list and emit a
      `NOT PERFORMED` line where the run reaches them, naming where they are tracked —
      never silently skipped (#62, #161–#163)
    - One progress line per step at INFO (the default level): the step
      (`step N/total`, name, SRS-SEC-003 activity), its outcome, and the next step with
      `no action needed`, the required `intervention` (uncovered UIDs and the spec file to
      add on a blocked coverage check; Runner health and logs on an `INFRA_ERROR`; the
      evidence directory on a failed write), or `the run stops here` for a step that
      blocked the run
    - While the jobs run: a line per job as it finishes (not after all have finished) and
      a periodic count (`N of M job(s) done, K running, Q queued`) every 30 s
    - `preflight` emits the same lines for the steps it performs (configuration and
      specifications, version check, requirements discovery, coverage check) and ends with
      `next: end of pre-flight — no job was submitted`
    - The lines go on the Reporter's existing tracing output (the `tracing` subscriber's
      writer, stdout), plain text; `-q` silences them with the rest of INFO

13. **CI/CD Integration**
    - Single CLI entry point; self-discoverable options without external documentation (SRS-HF-001)
    - Exit 0 = all pass; exit 1 = any fail, infra-error, not-supported or un-signalled cancelled spec; exit 2 = interrupted (SRS-OPS-001)
    - End-of-run terminal summary: per-spec and per-requirement pass/fail/blocked counts, evidence location (SRS-OPS-003)
    - Operator-configurable diagnostic verbosity; full request/response trace at max verbosity (SRS-OPS-002)
    - No implicit network access beyond the configured Runner endpoint (SRS-RES-002)

14. **API-Profile Qualification (SQT-SW-1; §4.7)**
    - Accept the declared API profile and record it with its identifier in the evidence of every run (SRS-FUNC-021)
    - Run the workload set — the generic set delivered with the SQT, narrowed or extended by the project — and record per workload whether the ML-L loaded it, executed it and returned a valid result (SRS-FUNC-022)
    - Report each profile element as exercised (with the outcomes of the workloads exercising it) or not exercised; coverage does not change the exit code (SRS-FUNC-023)

15. **Verification-Activity Triggering (SQT-SW-1)**
    - Trigger the project-declared verification activities (e.g. static analysis, structural coverage, coding-standard conformance) through the contract and persist their outputs verbatim with the test results (SRS-FUNC-014, SRS-FUNC-015); no fixed tool inventory is assumed. Contract operation still to be defined (§13.2 item 8)

#### ❌ OUT OF SCOPE for SQT Reporter

1. **Test execution** — the Runner handles all test execution
2. **Hardware access** — the Runner abstracts all target hardware; no target-, OS-, engine- or model-format-specific behaviour in the Reporter (SRS-PORT-002, ADD LLR-032)
3. **ML-L artifact management** — the Reporter consumes artifacts already served by the Runner
4. **REST API server** — the Reporter is a client only
5. **Ateleris/Klepsydra runtime dependency** — the Reporter binary shall be operable
   against any conformant Runner endpoint without credentials, network access, or
   configuration issued by Ateleris or Klepsydra; no call-home, telemetry, or
   licence-check to either organisation's infrastructure (SRS-HF-002)

### 6.3 ML-L Provider Responsibilities (Out of Scope / Stubs)

The ML-L Provider (e.g. Klepsydra) is responsible for producing the qualification artifacts. From the SQT perspective, this side is out of scope and represented by stubs during development.

#### ✅ ML-L Provider DOES

1. **Prepare ECSS Documentation Baseline** - Strictdoc requirements specification
2. **Provide Static Test Evidence** - unit test results, validation test results
3. **Supply Inference Engine** - compiled binary/library for the target
4. **Supply Trained Model** - e.g. ONNX file
5. **Supply Main Program** - host application driving the inference engine
6. **Pre-place artifacts on the Runner filesystem** - before a qualification session begins

The ADD's context diagram names a second external role, the **Use Case
Provider**, who defines the use-case requirements; mission use cases extend the
workload set through configuration (§4.7). Each SQT release is handed to the ML-L
role, and each new ML-L version is re-run against the current SQT release — a
configuration change and a run, not a code change (SQT-TN-AP release plan).

### 6.4 Interface Contract

```
SQT Reporter                    SQT Runner
────────────────────────────────────────────────────────────────────
"Fetch the document baseline"   → ECSS docs + static test results

"Are documents compliant?"      Gate in Reporter: proceed or halt

"Execute workload: image_classification"
                                → Assemble AI system
                                  Run workload + Performance tests
                                  Return metrics

"What's the status?"            → "accepted" (queue_position) | "running"

"Done - give me results"        → Metrics + hardware descriptor

"Here is the qualification      (Runner does not generate reports)
 report and QDP"
```

The Reporter is always the initiator: the Runner never calls back, so every
state change is discovered by polling (SRS-IF-003). The ADD fixes exactly five
external interfaces for the Orchestrator; there are no others (SRS-RES-002):

| ADD interface | Realisation | ADD owner |
|---|---|---|
| EI-1 Runner API contract | `job-api.openapi.yaml` over REST: version enquiry (`GET /api/v1/version`), requirement discovery (`GET /api/v1/docs`), job submission (`POST /api/v1/jobs`), status polling (`GET /api/v1/jobs/{id}`), cancellation (`POST /api/v1/jobs/{id}/cancel`); verification-activity invocation not yet in the contract (§13.2 item 8). `GET /api/v1/health` is a Runner operations probe, not used by the Reporter | C-ORC-03 |
| EI-2 Configuration and specification input | `sqt-reporter.yaml` and the spec files it lists (§3.1, §4.3) | C-ORC-01, C-ORC-02 |
| EI-3 Evidence and report output | `report.output_dir` (§9) | C-ORC-07, C-ORC-08 |
| EI-4 Operator interface | CLI `run` / `preflight`, `RUST_LOG` verbosity, terminal summary, exit status (§7.3) | C-ORC-09 |
| EI-5 Credential source | Environment variable named by `runner.token_env` | C-ORC-01 |

---

## 7. Qualification Workflow

### 7.1 Complete Workflow

```
┌──────────────────────────────────────────────────────────────────┐
│ [Pre-flight mode: --preflight flag]  [SQT Reporter]              │
│                                                                  │
│    Validate config, GET /api/v1/version, GET /api/v1/docs,       │
│    verify endpoint reachability and bearer-token auth.           │
│    Exit here — no jobs submitted. (SRS-OPS-007)                  │
└──────────────────────────────────────────────────────────────────┘

┌──────────────────────────────────────────────────────────────────┐
│ 1. Session Start  [SQT Reporter → SQT Runner]                    │
│                                                                  │
│    GET /api/v1/version                                           │
│    ← { api_version, runner_version, target_id, os, toolchain }  │
│    Verify API version compatible; exit non-zero if not.          │
│    (SRS-IF-008)                                                  │
└────────────────────────────┬─────────────────────────────────────┘
                             │
                             ▼
┌──────────────────────────────────────────────────────────────────┐
│ 2. Fetch Document Baseline  [SQT Reporter → SQT Runner]          │
│                                                                  │
│    GET /api/v1/docs                                              │
│    ← ECSS documentation baseline (.sdoc)                        │
│    ← Unit test results (static, .sdoc)                          │
│    ← Validation test results (static, .sdoc)                    │
│    If empty → proceed with project-declared specs + WARN         │
│    (SRS-FUNC-018)                                                │
└────────────────────────────┬─────────────────────────────────────┘
                             │
                             ▼
┌──────────────────────────────────────────────────────────────────┐
│ 3. Parse Requirements  [SQT Reporter]                            │
│                                                                  │
│    No compliance judgement of the documents themselves: the      │
│    Runner's declaration is authoritative for non-Test            │
│    requirements (SRS-FUNC-018, ADD LLR-018).                     │
│                                                                  │
│    Parse Strictdoc from fetched documents.                       │
│    For each [REQUIREMENT]:                                       │
│      • VERIFICATION_METHOD has Test → must have a listed spec    │
│      • else non-Test → compliant by server declaration           │
│                                                                  │
│    REQ-ML-L-001       VERIFICATION_METHOD: Test   → needs spec   │
│    REQ-ML-L-NFR-001   VERIFICATION_METHOD: Review → compliant    │
└────────────────────────────┬─────────────────────────────────────┘
                             │
                             ▼
┌──────────────────────────────────────────────────────────────────┐
│ 4. Load Test Specs  [SQT Reporter]                               │
│                                                                  │
│    Load specs listed explicitly in sqt-reporter.yaml.            │
│    Match each spec to a requirement by uid. (SRS-MAINT-002)      │
│    Unmatched testable requirements → UNCOVERED → halt            │
│                                                                  │
│    # specs/REQ-ML-L-001.sqt.yaml                                 │
│    requirement_uid: REQ-ML-L-001                                 │
│    use_case: image_classification                                │
│    constraints:                                                  │
│      - metric: return_code    operator: eq   value: 0            │
│      - metric: time.avg_ms    operator: lte  value: 100ms        │
└────────────────────────────┬─────────────────────────────────────┘
                             │
                             ▼
┌──────────────────────────────────────────────────────────────────┐
│ 5. Submit ALL Jobs Concurrently  [SQT Reporter → SQT Runner]     │
│                                                                  │
│    Submit all specs concurrently, bounded by max_concurrent_jobs │
│    (SRS-PERF-001, SRS-PERF-002). Receive job IDs immediately.   │
│                                                                  │
│    POST /api/v1/jobs  { use_case: "image_classification",        │
│                         repetitions: 10, mode: "latency" }      │
│    ← { job_id: "job-abc123", status: "accepted",                │
│        queue_position: 1 }                                       │
└────────────────────────────┬─────────────────────────────────────┘
                             │
                             ▼
┌──────────────────────────────────────────────────────────────────┐
│ 6. Execute & Poll Concurrently  [Runner + Reporter polling]      │
│                                                                  │
│  Runner (one job at a time in current implementation):           │
│    • Assemble AI system (inference engine + model + main prog)   │
│    • Execute workload tests (one job per workload)               │
│    • Execute Performance tests (timing, memory, throughput)      │
│    • Collect all metrics; update job status → complete           │
│                                                                  │
│  Reporter polls ALL outstanding IDs concurrently:                │
│    GET /api/v1/jobs/{id}  (exponential backoff per job)          │
│    ← status: "accepted" (queue_position: 1)                      │
│    ← status: "running"                                           │
│    ← status: "complete"  { metrics: { ... }, output: { ... } }  │
│    ← status: "timed_out" → FAIL the constraints; continue        │
│    ← status: "cancelled" → record as CANCELLED; continue         │
│    ← status: "failed"    → record as INFRA_ERROR; continue       │
│    (SRS-OPS-006: infrastructure failures do not abort the run)   │
└────────────────────────────┬─────────────────────────────────────┘
                             │
                             ▼
┌──────────────────────────────────────────────────────────────────┐
│ 7. Evaluate Metric Constraints  [SQT Reporter]                   │
│                                                                  │
│    Unit-aware: reconcile compatible units before comparison.     │
│    null metric → FAILED with missing-measurement message.        │
│    Zero-constraint spec → FAILED (vacuous pass rejected).        │
│    Unconstrained return_code ≠ 0 (or null) → its own FAIL row.   │
│    (SRS-FUNC-004, SRS-REL-001, SRS-REL-002, SRS-OPS-001, #144)   │
│                                                                  │
│    REQ-ML-L-001:                                                 │
│      return_code = 0   == 0    → ✓ PASS                         │
│      time.avg_ms = 87.3 ≤ 100ms → ✓ PASS                       │
│    REQ-ML-L-002:                                                 │
│      return_code = 1   == 0    → ✗ FAIL                         │
└────────────────────────────┬─────────────────────────────────────┘
                             │
                             ▼
┌──────────────────────────────────────────────────────────────────┐
│ 8. Build Traceability Matrix  [SQT Reporter]                     │
│                                                                  │
│    REQ-ML-L-001  PASS  return_code=0 ✓  time=87ms ✓             │
│    REQ-ML-L-002  FAIL  return_code=1 ✗                          │
│    REQ-ML-L-NFR-001  COMPLIANT (Review - server declaration)     │
└────────────────────────────┬─────────────────────────────────────┘
                             │
                             ▼
┌──────────────────────────────────────────────────────────────────┐
│ 9. Generate System Test Report + QDP  [SQT Reporter]             │
│                                                                  │
│    • Stamp SQT version + Runner provenance in every output       │
│    • Include schema_version in machine-readable output           │
│    • Render JSON report and PDF summary (printpdf)               │
│    • Persist evidence first; then produce QDP (qdp.zip)          │
│    (SRS-DATA-001, SRS-DATA-003)                                  │
│                                                                  │
│    Output: report.json, report.pdf, traceability.*, qdp.zip      │
└──────────────────────────────────────────────────────────────────┘
```

### 7.2 Example: End-to-End Trace

**Requirement** (from fetched ECSS baseline):
```strictdoc
[REQUIREMENT]
UID: REQ-ML-L-003
STATEMENT: Inference latency shall be < 100ms for the configured model on the target.
VERIFICATION_METHOD: Test
```

**Test Spec** (`specs/REQ-ML-L-003.sqt.yaml`):
```yaml
requirement_uid: REQ-ML-L-003
use_case: image_classification         # workload type (SRS-FUNC-019)
constraints:
  - metric: time.avg_ms
    operator: lte
    value: 100ms                       # unit-aware
  - metric: return_code
    operator: eq
    value: 0
```

**Execution**:
1. Reporter submits `POST /api/v1/jobs` (with all other jobs concurrently) — Runner queues it, returns `job-12345`
2. Runner executes the model on the configured target; measures latency
3. Reporter polls; receives `complete` with `time.avg_ms: 87.3`, `return_code: 0`
4. Reporter evaluates: `87.3 <= 100` ✓, `0 == 0` ✓ → **PASS**

**Traceability Matrix Entry**:
```
REQ-ML-L-003 | job-12345 | ✓ PASS | time.avg_ms=87.3ms ≤ 100ms
```

**Report Section**:
```
Requirement REQ-ML-L-003: VERIFIED
  Statement: Inference latency shall be < 100ms
  Evidence: job-12345 (x86_64-linux, model: model.onnx)
  Result: PASS (time.avg_ms = 87.3ms, threshold ≤ 100ms)
```

### 7.3 Run Lifecycle and Exit Status

The ADD ("Static, dynamic and behavioural architecture") models a run as a state
machine — Configuring, Handshaking, Discovering, Submitting, Polling, Draining,
Evaluating, Reporting — with one entry and seven terminal states. The exit status
is derived at a single point, in `main.rs` (C-ORC-09, LLR-029):

| ADD terminal state | Reached when | Exit code today |
|---|---|---|
| ConfigRejected | A configuration field is invalid (SRS-FUNC-002) | 1 |
| VersionRejected | Runner API contract version unsupported (SRS-IF-008) | 1 |
| AuthRejected | `runner.token_env` set but the variable is absent or empty (SRS-IF-006) | 1 |
| PreflightComplete | Pre-flight finished, no job submitted (SRS-OPS-007) | 0, or 1 if a check failed |
| RunPassed | Every specification passed (SRS-OPS-001) | 0 |
| RunFailed | Any constraint failed or was not supported by the Runner, any job infrastructure-failed, or a spec was cancelled without a termination signal (SRS-OPS-001, SRS-OPS-006, #154) | 1 |
| RunInterrupted | Run drained on SIGTERM / Ctrl-C (SRS-OPS-008) | 2 |

ConfigRejected, VersionRejected and AuthRejected end before any job is submitted
and before Reporting, so no report is written. The current code adds one path
the ADD does not list: an UNCOVERED Test requirement ends the run with exit 1
before submission (§13.2 item 9). Every path that reaches Reporting persists
evidence and prints the terminal summary, including the drained one (SRS-OPS-003).

---

## 8. SQT Runner Target Architecture

The SQT Runner is built around a pluggable **execution backend**. All
target-specific logic (how a job is provisioned, run, and measured) sits behind a
trait, so a new target — different hardware, a different ML-L framework — can be
added without touching the HTTP layer, the job store, or the SQT Reporter. This is
the concrete realisation of the Target Abstraction Layer (AD-023; ADD C-RNR-03,
LLR-DER-002, LLR-DER-003). Like every reference-Runner component in the ADD, it is
a record of one conformant implementation, not a design a third-party Runner has
to follow.

### 8.1 Execution Backend Abstraction

The HTTP/queue/store layer only ever holds an `Arc<dyn ExecutionBackend>` — an
object-safe trait with three methods (`sqt-runner/src/executor/mod.rs`):

```rust
pub trait ExecutionBackend: Send + Sync {
    /// One-time readiness check, run at startup before the server binds.
    fn preflight(&self) -> anyhow::Result<()>;

    /// Run one job in the caller-owned per-job workspace; return its metrics.
    fn execute(&self, request: &JobRequest, workspace: &Path) -> anyhow::Result<JobMetrics>;

    /// Target hardware, identity, and toolchain versions —
    /// feeds JobStatusResponse.hardware and GET /api/v1/version.
    fn describe(&self) -> BackendDescriptor;
}
```

New backends do **not** implement `ExecutionBackend` directly. They implement the
ergonomic, lifecycle-oriented `LifecycleBackend` trait, and a blanket
`impl<T: LifecycleBackend> ExecutionBackend for T` supplies the `execute`
orchestration for free (prepare → run → collect, with teardown always run
afterwards, even on failure):

```rust
pub trait LifecycleBackend: Send + Sync {
    type Prepared;   // backend-private handle (compiled binary, container spec, board session)
    type RawRun;     // backend-private raw output, mapped to metrics by `collect`

    fn preflight(&self) -> anyhow::Result<()>;
    fn describe(&self) -> BackendDescriptor;

    fn prepare(&self, ctx: &JobContext) -> anyhow::Result<Self::Prepared>;               // provision (compile/flash/stage)
    fn run(&self, ctx: &JobContext, prepared: &Self::Prepared) -> anyhow::Result<Self::RawRun>;  // run under measurement
    fn collect(&self, ctx: &JobContext, raw: Self::RawRun) -> anyhow::Result<JobMetrics>;         // map raw → JobMetrics
    fn teardown(&self, ctx: &JobContext, prepared: Self::Prepared) -> anyhow::Result<()> { Ok(()) }
}
```

`JobContext` bundles the `JobRequest`, the per-job workspace path, and the
resolved timeout, so backends never re-derive timeout policy. `Prepared`/`RawRun`
stay private to the backend; only `JobContext` in and `JobMetrics` /
`BackendDescriptor` out cross the boundary.

**Backend selection.** The active backend is chosen by the top-level `backend:`
config key (§3.1). `main.rs` has a small `build_executor()` factory that maps each
`Backend` enum variant to its constructor. Adding a backend is therefore three
localised edits — a new `Backend` variant, its config section, and a match arm —
with no change to handlers, the store, `AppState`, or the trait boundary.

```yaml
# sqt-runner.yaml (see §3.1 for the full schema)
backend: docker        # the shipped backend; future: an on-target hardware backend
```

The shipped backend is `DockerExecutor` (`sqt-runner/src/executor/docker.rs`),
which compiles the workload when a `docker.build` section is present and executes
it inside per-tool Docker containers.

### 8.2 AI System Assembly

Before test execution the Runner assembles the AI system. The exact mechanism depends on the ML-L Provider's delivery format, which is not yet fully defined. The assembly step may involve:

- Copying artifacts into a working directory
- Setting environment variables (paths to inference engine, model file, etc.)
- Linking or composing components into a single runnable process
- Compiling a thin wrapper that binds the engine and model (if required by the delivery format)

The backend's `prepare()` lifecycle phase (§8.1) encapsulates this step. For the
Docker backend with a `docker.build` section, "assembly" is compiling the
customer-supplied main program against the ML-L engine shared library; the
instrumentation flags come from the job request. When a pre-built binary is
configured instead, `prepare()` simply stages it.

### 8.3 Supported and Planned Backends

| Backend | Status | Execution Method | Notes |
|--------|--------|-----------------|-------|
| `docker` (x86_64/Linux) | **Shipped** (SQT-SW-0) | Compile/execute inside Docker containers on the host | Development and CI baseline; the only shipped `Backend` variant |
| GR740 (LEON4, SPARC V8), emulated | **Planned, SQT-SW-2** | New backend driving functional emulation (QEMU mainline with the LEON3 SMP model, Renode, SIS) | End-to-end ML-L-QDP generation on emulation is in the SQT-SW-2 scope (SQT-TN-AP release plan) |
| GR765/NOEL-V, emulated | **Planned, SQT-SW-2** | Same emulation route | Assumes RTEMS 6 SMP POSIX support for the GR765/NOEL-V in time; the LEON5 configuration was excluded at negotiation (SQT-TN-AP) |
| GR740 / GR765 boards | **Opportunistic** | Gaisler-hosted boards over SSH and GRMON | No board is procured; automation still TBC in SQT-TN-AP |

**Design constraint for GR740/GR765**: Ateleris has no target hardware; TSIM is
not procured and the SB740 board is not provided (SQT-TN-AP). Target execution is
therefore emulated behind the Runner: a new `Backend` variant implementing
`LifecycleBackend` stages the assembled AI system for the emulator in `prepare`,
starts it in `run`, and gathers the results in `collect`. How the backend drives
the emulators is not designed yet (§13.1 item 3). The backend abstraction (§8.1)
ensures this can be added without touching the API, handlers, or store, and the
Reporter is unaffected (SRS-PORT-002).

**Limits of emulation** (SQT-TN-AP, risk R-01): emulation is representative at the
functional and interface level, not in timing. Cycle-level figures do not transfer
from an emulated target to silicon, so timing and memory figures measured under
emulation are recorded as observations and are non-normative for the SQT;
opportunistic hardware-in-the-loop is the route to authoritative on-target figures.

### 8.4 Workload Tests and Performance Tests

Both test types are executed by the Runner's Test Execution Engine for each job:

**Workload tests** (SRS-FUNC-022):
- One job per representative workload, from the generic set delivered with the SQT, narrowed or extended by the project
- Verify that the ML-L loads the workload, executes it and returns a valid result on the target
- Each workload specification declares which elements of the declared API profile it exercises, which is what API-profile coverage is computed from (§4.7)
- Results reported as standard job metrics

**Performance Tests**:
- Timing benchmarks (latency, throughput)
- Memory benchmarks (peak RSS, stack usage, heap allocations)
- Power and temperature metrics (where the target exposes them)
- Results reported as standard job metrics

Both test types use the same job submission flow; the workload type in the job request (`use_case`, §5.2) determines how the Runner invokes the binary and interprets its output.

### 8.5 Docker Containerization

The shipped `docker` backend does not run the SQT Runner *itself* in a container;
it runs each **measurement tool** in its own purpose-built container, so the
toolchain is isolated and reproducible without polluting the host. Images are
configured per tool under `docker.tools` (§3.1); the repository ships Dockerfiles
for them under `docker/` (`Dockerfile.run`, `.valgrind`, `.coverage`, `.static`,
`.sonar`) built by `docker/build-all.sh`.

For each job the backend creates a per-job workspace directory and bind-mounts it
(writable), with the workspace's `input/` directory (the job's inline input
written by the Runner) read-only, plus the binary's directory (read-only) into
the relevant tool container. Every container runs unprivileged, without
capabilities, without privileges to gain and without a network (§5, “Untrusted
input”, “Container hardening”):

```yaml
docker:
  tools:
    run:      { image: sqt-run:latest }        # required — executes the binary, measures time/RSS/CPU
    valgrind: { image: sqt-valgrind:latest }   # optional — memory.leaks_bytes
    coverage: { image: sqt-coverage:latest }   # optional — instrumentation: coverage (build mode)
    static_analysis: { image: sqt-static:latest }  # optional — static.warnings
    sonarqube:                                 # optional — static.critical_issues / major_issues
      url: http://sonar.local:9000
      token_env: SONAR_TOKEN
```

**Benefits**: reproducible tool environment, toolchain isolation per tool
(valgrind, lcov, cppcheck, …), and easy CI/CD integration on x86_64. A tool whose
image is not configured is simply skipped, and its metrics are reported as `null`
rather than failing the job (ADD C-RNR-04, LLR-DER-004); the Reporter then fails
any constraint on that metric (SRS-REL-002).

---

## 9. Report Generation

### 9.1 Report Outputs

Evidence persistence is ADD component C-ORC-07 and rendering is C-ORC-08; the ADD
keeps them apart so that adding a rendering never touches the persistence path,
and evidence is always persisted before any report is rendered (LLR-025). Every
rendering is derived from one report data model (LLR-026), every machine-readable
output declares its schema version (LLR-027), and every report and traceability
matrix is stamped from one provenance record (LLR-028).

Every `sqt run` writes into a directory reserved for that run (SRS-FUNC-008,
SRS-OPS-004, ADD LLR-024). All outputs are produced on every run — there is no
per-format on/off switch. `-o <path>` additionally copies `report.json` elsewhere;
the target is validated at startup (not a directory, parent exists and is
writable) before any job is submitted, and the copy is done last so a failed
copy never prevents the artefacts in the run directory from being written (#157).

```text
<report.output_dir>/runs/<run_id>/       run_id = UTC timestamp, e.g. 20261022T101530123Z
    report.json                          run report, schema 3.4 (SRS-FUNC-009)
    report.pdf
    traceability.json, traceability.txt  always: union of the Runner baseline and
                                         project results, or project_declared
                                         rows with a note without a baseline
    qdp.zip                              the whole run directory
    COMPLETE                             completion marker: run_id + manifest SHA-256,
                                         written as the very last step (#157)
    evidence/
        manifest.json                    every artefact: id, kind, SHA-256, size, job/spec
        runner/NNNN-<operation>[-<job_id>].{json,txt}   Runner responses kept as evidence:
                                         submit and cancel responses, non-2xx/error responses,
                                         and each job's final status, in arrival order (#156)
        outcomes/NNN-<requirement_uid>[-<workload>].json   constraint outcomes per spec
                                         (carrying `schema_version`); the workload type is
                                         named for a fanned-out spec
        api_profile/<profile-file>.yaml  the declared API profile file copied verbatim
                                         (SRS-FUNC-021), when one is configured
```

Every output file is written atomically: temporary file in the same directory,
`fsync`, rename (`sqt-reporter/src/atomic.rs`, #157). A run directory without
`COMPLETE` is incomplete — the run was interrupted or a write failed — and
`COMPLETE` is written only when every output succeeded. A failed evidence or
output write is an infrastructure failure, not a warning: every message names
the file, the writes that can still succeed are still attempted, the messages
are listed in `summary.output_errors`, and `Summary::is_gate_failure` fails the
gate, so the run exits 1 (or 2 if interrupted) and never reports a PASS with
evidence missing (#157). Sanitised evidence names that collide get a numeric
suffix, so the manifest never carries a duplicate id. Job grouping, submission
order, evidence numbering and report rows follow the specification list's first
occurrence, not `HashMap` iteration order, so two runs with the same inputs are
ordered identically (#157).

An evidence artefact's stable identifier is its path relative to the run
directory. The report names the manifest (`evidence_manifest`) and, per spec,
the ids of its evidence (`evidence_ids`): the Runner's final response for the
job and the persisted outcomes. Intermediate `queued`/`running` poll responses
are not persisted, so evidence volume does not grow with the number of polls
(#156); the file extension is `.json` when the response declared a JSON
Content-Type and `.txt` otherwise. Responses are stored byte for byte as
received, except that any occurrence of the bearer token is replaced by
`[REDACTED]` (SRS-OPS-005); `runner.url` is stored without a user name or
password. Request headers are never recorded. The manifest SHA-256 and size are
computed over the stored (redacted) bytes. When a run stops early, the
responses received so far and the manifest are still written.

#### JSON Report (Machine-Readable) — the primary artefact
- **Target audience**: CI/CD, automation, downstream tooling
- **Contents**: one entry per spec with each constraint outcome and measured value,
  the workload type and measurement settings it ran (`repetitions`,
  `warmup_repetitions`, `mode`), counts per specification and per requirement
  (a requirement run for several workload types passes only if all
  passed, and a cancelled or not-supported one is counted apart), the
  Runner-declared requirements and their discovery record (`discovery`,
  including `duplicate_uids` when the Runner declares a UID twice),
  plus run metadata: `schema_version` (SRS-DATA-001), provenance (SQT version —
  crate version, `git describe` and commit, SRS-CDR-001; Runner
  version/target/OS/toolchain; project name/version; the
  effective/configured/Runner-declared concurrency bound; the declared API
  profile's `name`, `version`, `id` and `element_count` when one is configured —
  SRS-DATA-003, SRS-FUNC-021), the
  `interrupted` flag (SRS-OPS-008), `summary.output_errors` when a write
  failed (#157), per-spec `tool_errors` when a measurement tool could not
  measure (#160), the workload results when workloads are configured
  (SRS-FUNC-022), and the API-profile coverage section when an API profile is
  configured (SRS-FUNC-023). An `INFRA_ERROR` or `CANCELLED` specification reports one
  outcome per declared constraint (metric, operator, threshold, outcome kind,
  message) instead of a synthetic `infra` row (SRS-FUNC-009, #158). The
  always-empty `target.binary` field is gone: the contract carries no binary
  identifier (SRS-DATA-001, #158).
- **Requirement**: SRS-FUNC-009 mandates a single machine-readable report be
  produced for every run
- **Version**: schema 2.0 is the major bump the 1.x additive rule forced
  (SRS-DATA-001, #120): the `CANCELLED` outcome and its counts (#119), and the
  three concurrency-bound fields (#126), all break a consumer with a closed
  enum or a fixed summary shape. 2.1 adds the optional `summary.output_errors`
  list (#157). 3.0 is the major bump #158 forces: removing `target.binary` and
  changing the outcome rows of an unevaluated specification are not additive;
  the new optional fields (project identity, measurement settings, discovery
  duplicates, and `note` when no requirement baseline was available) are
  included. 3.1 adds the optional `provenance.api_profile` record
  (SRS-FUNC-021). 3.2 adds the optional per-spec `tool_errors` list (#160).
  3.3 adds the optional `workloads` section and the `summary.workloads_*`
  counts (SRS-FUNC-022). 3.4 adds the optional `api_coverage` section
  (SRS-FUNC-023). The
  per-spec outcome evidence files carry the same
  version

#### PDF Report (ECSS-oriented summary)
- **Target audience**: ESA, customers, certification
- **Engine**: rendered with `printpdf` (decided, AD-006); any other engine would be
  a substitution behind `write_pdf` and the same report data model
- The ADD does not require a PDF; it is an additional rendering of the same model
- **Sections**: executive summary, requirements traceability, test-results
  summary, per-requirement detail

#### Traceability Matrix (dual-audience)
- Emitted as both `traceability.json` and `traceability.txt` from one fact set
  (SRS-FUNC-010, SRS-DATA-002) on every run, including a run where the Runner
  declared no requirement documents. Both representations carry the same facts:
  status, methods, outcome, evidence ids, constraint values, measurement settings
  and provenance.
- Rows are the union of the declared requirements (`testable`,
  `compliant_by_declaration`, `unclassified`) and the UIDs that have results
  (#158). A requirement the Runner declares compliant by declaration that also
  has project specifications shows their outcome, evidence and constraint
  values, and a `FAIL` is counted in the matrix summary. An unclassified
  requirement is listed as `unclassified`, not dropped; a result UID the Runner
  did not declare gets a `project_declared` row. A UID declared in two
  documents is one row, logged as a warning and recorded in
  `discovery.duplicate_uids`.
- Without a Runner-declared baseline every row is `project_declared`, one per
  requirement UID of the project specifications, with the outcome from that
  spec's result, and the matrix carries a `note` that no requirement baseline
  was available so coverage against a baseline could not be checked (#158).
- Each row carries the values of its evaluated constraints (`metric`,
  `operator`, `expected`, `actual`, `unit`, `outcome`, `message`), the
  measurement settings of its specifications (`repetitions`,
  `warmup_repetitions`, `mode`), and the provenance record of the report
  (SRS-DATA-002, SRS-DATA-003).
- `traceability.json` carries its own `schema_version` (3.0, #158: the new
  `unclassified` and `project_declared` status values are not additive to a
  closed enum, so it is a major bump; 3.1 adds the optional
  `provenance.api_profile` record, SRS-FUNC-021; 3.2 adds the optional
  `api_coverage` section, SRS-FUNC-023); the summary counts a cancelled,
  not-supported, unclassified or project-declared requirement apart. Both
  representations carry the coverage facts, rendered from the same fact set.

#### Terminal Summary
- Printed at the end of every run: per-spec PASS / FAIL / NOT_SUPPORTED / CANCELLED / INFRA_ERROR with counts
  and evidence location (SRS-OPS-003); the declared API profile and its id are
  shown when one is configured (SRS-FUNC-021); the workload results
  (SRS-FUNC-022) and the API-coverage section (SRS-FUNC-023) follow when
  configured; failed output writes are listed
  below the counts, and writing to a closed stdout (`EPIPE`, e.g. `| head`) is
  ignored so the exit code stays 0/1/2 (#157)

#### QDP (Quality Data Package)
- `qdp.zip` bundling the whole run directory (report, PDF, traceability and
  evidence) — the ECSS qualification output artefact; files are streamed into
  the archive with ZIP64 entries allowed, any entry that cannot be read fails
  the archive (never silently skipped), and the archive is written atomically
  (#157)

#### API-profile coverage (SQT-SW-1)
- Per declared profile element, in profile order: `exercised: true` with the
  aggregate outcome and the `exercised_by` specifications and workloads with
  their outcomes, or `exercised: false` with `not_exercised_reason`
  (`not_declared` or `declared_not_executed`) and the `declared_by` items
  (SRS-FUNC-023, ADD LLR-035, §4.7). Carried in `report.json`'s
  `api_coverage` section (schema 3.4), in `traceability.json`/`traceability.txt`
  (schema 3.2) and in the PDF and terminal summary; absent without a configured
  profile; present in a blocked run; never changes the exit code.

> **HTML report**: not implemented. It is a possible future developer-facing
> output; it is not an SRS requirement and no code path emits it today. Earlier
> drafts of this document listed it as a first-class format (AD-010) — treat that
> as deferred, not current.

### 9.2 Report Structure Principles

The report is **requirement-centric**: the outer loop is requirements, not runs.

A single qualification session may test the binary with multiple inputs
(e.g. `reference.bin`, `edge_case.bin`, `stress.bin`). Each input produces one
execution run. Each requirement's `TestSpec` references the input relevant to it.
The orchestrator groups specs by (workload type, input), submits one job per
group, and fans results back to each spec. The Runner uses the model and inference engine
configured at startup for all jobs in the session.

The primary job of a group runs with `instrumentation: none`, so its timing is
never that of an instrumented binary. Some metrics are reported only by an
instrumented job: `memory.leaks_bytes` by `valgrind`, `memory.asan_errors` by
`asan`, `coverage.*` by `coverage`. A spec may also list instrumentations it
wants run for their evidence alone, such as a `gprof` profile:

```yaml
instrumentation: [gprof]   # optional; never `none`, the primary job always runs
```

For each instrumentation a spec of the group needs, the orchestrator submits a
**tooling job** with that instrumentation, one repetition and no warm-up, after
the primary job, one after another, in the order valgrind, asan, gprof,
coverage. It does so only if the primary job completed with return code 0;
otherwise those constraints fail as "not measured", since a binary that does
not run has no meaningful figure. A constraint on such a metric is evaluated on
its tooling job alone; a requested instrumentation becomes an outcome row of
its own (`instrumentation.<name>`) that passes when its job completed. Every
job's response is evidence. A tooling job that fails on the Runner makes the
spec an `INFRA_ERROR`, as the primary job's failure would; one that times out
fails its constraints.

A Runner that cannot provide an instrumentation (no Valgrind image, no build
mode, no coverage image) refuses the job at submission with 400
`VALIDATION_ERROR`. The constraints and requested rows that needed it are then
`NOT_SUPPORTED`: the evidence was not produced, but nothing broke, and the outcome keeps
the Runner's `error_code`, `error_message` and `error_details` (#117). A spec is
FAIL if any outcome failed, else CANCELLED if any job was cancelled on the
Runner (#119), else NOT_SUPPORTED if any was not supported, else
PASS; a requirement ranks FAIL > INFRA_ERROR > NOT_SUPPORTED > CANCELLED > PASS, so a gate failure found before the run was stopped stays visible. A
NOT_SUPPORTED spec fails the gate (exit 1) — qualification evidence is missing —
but is reported apart from a failure, so the operator knows to configure the
Runner rather than fix the library. A CANCELLED spec is counted apart too: on
an interrupted run the gate is not consulted (the run exits 2), while an
un-signalled cancellation (Runner operator, another client, the Runner's queue
timeout) fails the gate with exit 1 (SRS-OPS-001, #154).

The report table shows one row per requirement, citing its evidence source:

```
REQ-ML-L-001  PASS  return_code=0 ✓  time=87ms ✓    [ml_l_inference + reference.bin]
REQ-ML-L-002  FAIL  return_code=1 ✗                  [ml_l_inference + edge_case.bin]
REQ-ML-L-003  PASS  peak_rss=3.9MB ✓                 [ml_l_inference + reference.bin]
REQ-STATIC-001 PASS sonar.critical=0 ✓               [ml_l_inference, static analysis]
```

The run is evidence *for* the requirement - not the unit of reporting. Multiple
requirements can share the same run without re-executing the binary.

### 9.3 Report Content Structure

Illustrative target content; the current `printpdf` summary renders a subset of
it (§9.1, §9.4).

```
Validation Report - Klepsydra AI ML-L v1.0.0
schema_version: 3.4
═══════════════════════════════════════════════════════════════

Provenance (SRS-DATA-003):
   • Generated by: SQT v1.0.0 (commit: a1b2c3d)
   • Runner version: 1.2.3 | Target: x86_64-linux | OS: Ubuntu 22.04
   • Toolchain: gcc 12.3.0, valgrind 3.21.0, lcov 1.16
   • Configuration: sqt-reporter.yaml (token: [REDACTED])

1. Executive Summary
   • Project: Klepsydra AI ML-L Qualification
   • ECSS Level: D
   • Target TRL: 6
   • Status: ✓ PASSED
   • Coverage: 87.5% (threshold: 80%)
   • Requirements: 45/45 verified

2. Test Results Overview
   ┌──────────────────────┬────────┬────────┬─────────┐
   │ Test Category        │ Total  │ Passed │ Failed  │
   ├──────────────────────┼────────┼────────┼─────────┤
   │ Unit Tests           │ 150    │ 148    │ 2       │
   │ Integration Tests    │ 45     │ 45     │ 0       │
   │ Hardware Tests       │ 12     │ 12     │ 0       │
   │ Performance Tests    │ 8      │ 8      │ 0       │
   └──────────────────────┴────────┴────────┴─────────┘

3. Requirements Traceability Matrix
   [See Section 3 for full matrix]

4. Static Analysis Results
   • SonarQube Quality Gate: PASSED
   • Bugs: 0
   • Vulnerabilities: 0
   • Code Smells: 12 (acceptable)
   • Technical Debt: 2h 30m

5. Coverage Analysis
   • Line Coverage: 87.5%
   • Function Coverage: 91.2%
   • Branch Coverage: 78.3%

6. Performance Metrics (GR740 @ 250MHz)
   • Inference Latency (ResNet50): 87.3ms (threshold: <100ms) ✓
   • Throughput: 11.5 FPS
   • Memory Usage: 1.8 MB (threshold: <2MB) ✓

7. Artifacts
   • Binary: ml-l-gr740-v1.0.0.elf (2048 KB)
   • Test Reports: test-report.html
   • Coverage Reports: coverage/index.html
   • Source Archive: ml-l-src-v1.0.0.tar.gz

8. Conclusion
   The ML-L v1.0.0 has successfully passed all qualification
   criteria for ECSS Level D with TRL 6.

   Recommendation: APPROVED for space mission integration.

═══════════════════════════════════════════════════════════════
Generated by: SQT v1.0.0
Date: 2026-02-13 14:30:00 UTC
═══════════════════════════════════════════════════════════════
```

### 9.4 Report Generation Implementation

Report generation lives in `sqt-reporter/src/report.rs` and
`sqt-reporter/src/traceability/`. A single `Report` data model is built from the
`RunResult` plus the `VersionResponse` provenance gathered at session start, then
rendered to each output:

- `write_json` — the machine-readable report (`schema_version` first field)
- `write_pdf` — the PDF summary via `printpdf`; long lines word-wrap to the page
  width instead of being clipped (#157)
- `print_terminal` — the end-of-run terminal summary
- `traceability::write_json` / `write_text` — the dual-audience matrix; both
  come from one matrix model built from the `Report` and the requirement set,
  rendered from one shared fact set (`TraceabilityMatrix::facts`) so the JSON
  and text cannot drift, and stamped with the report's provenance (SRS-DATA-002,
  SRS-DATA-003, #158)
- `write_qdp` — streams the run directory into `qdp.zip` (ZIP64, atomic rename)
- `outputs::write_run_outputs` — persists outcomes, writes the manifest, then all of the above
  atomically, continues past a failed write, collects every failure into
  `summary.output_errors`, and writes `COMPLETE` last only when all succeeded (#157)

There is no template-engine layer: the PDF is emitted directly by `printpdf`
(AD-006). Substituting another engine would be a change behind `write_pdf` only;
the `Report` data model and every other output are unaffected. The ADD foresees
splitting C-ORC-08 at CDR into report-model construction and per-format rendering,
which is the shape this code already has.

---

## 10. Metric Extensibility

### 10.0 Where Metrics Come From

**All measurement happens in the SQT Runner.** For the shipped Docker backend, each
metric is produced by a tool step in `sqt-runner/src/tools/` (`run_binary`,
`valgrind`, `coverage`, `static_analysis`, `sonarqube`, `binary_size`), wrapped by
the registered `Collector`s in `sqt-runner/src/collectors/` (the extension point
of §10.1(b)), run inside its configured container and mapped by wire name into
the flat `JobMetrics` DTO (`sqt-types::JobMetrics`). The **SQT Reporter never runs tools**; it reads
`JobMetrics` off the job response and evaluates constraints against it.

```
SQT Runner                              SQT Reporter
──────────────────────────────────────────────────────────────
tools/*.rs run inside containers        deserialize JobMetrics
map raw tool output → JobMetrics        evaluate Constraint vs. JobMetrics field
describe() → hardware/version           format metric → report row / traceability
```

### 10.1 Two Extension Axes

**(a) A new *target* (hardware or ML-L framework)** → implement a new
`LifecycleBackend` (§8.1). This is the supported, first-class extension seam:
clone the runner, add a `Backend` variant + config section + a `build_executor`
match arm, implement `prepare/run/collect/describe`, recompile. The HTTP/store
layer and the Reporter are untouched.

**(b) A new *metric* from a new tool** on the existing Docker backend → the
collector extension point in the reference Runner
(`sqt-runner/src/collectors/mod.rs`: the `Collector` trait and the single
`collectors!` registration list; SRS-FUNC-006(b), SRS-MAINT-001). A collector is
one new file under `sqt-runner/src/collectors/` plus one registration line; it
declares its scope (always or an `instrumentation` value), the images/config it
needs, its failure mode (null metric vs job error), and returns its values keyed
by `JobMetrics` wire name (plus optional evidence). The executor iterates over
the registry instead of calling each tool, and `collectors::metrics_from_collected`
maps the values into `JobMetrics` in one place, by name. A collector that reuses
an existing metric name needs nothing else. A genuinely new metric name still
needs a `JobMetrics` field in `sqt-types` (the contract) and a Reporter
constraint name until the open namespace of §10.2 lands (#17); both paths are
documented step by step in `sqt-runner/EXTENDING.md`. There is no
runtime plugin protocol, no dynamic loading, and no external process bridge — the
Runner is a single auditable statically-linked binary, which suits a qualification
tool, and the ADD rules out run-time plug-in discovery in the Orchestrator. (The
reporter-side `MetricCollector` collector tree of the pre-workspace single-crate
era was removed on 2026-10-22, and so were the `inventory`-based `SpecFactory` /
`all_specs()` and the Rust-coded example specs in `sqt-reporter/src/specs/`, which
`main.rs` never called: the ADD ("Deactivated code") commits the SQT to shipping no
deactivated code. `sqt-reporter/src/metrics/` now holds only the specification
`Target` descriptor, and specifications are registered only by listing YAML files
in the configuration.)

### 10.2 The Closed-Vocabulary Constraint (decided: open namespace in SQT-SW-1)

The current implementation fixes the metric vocabulary on **both** sides:

- `sqt-types::JobMetrics` uses `#[serde(deny_unknown_fields)]` — a Runner that
  returns a metric the DTO does not know fails deserialization by design (this is
  the SRS-IF-007 strictness guarantee).
- The Reporter's `Constraint::from_name` recognises only a hardcoded set of metric
  names; the spec loader rejects unknown metric names.

**Consequence**: axis (b) is *not* purely local today — a genuinely new metric name
requires editing `sqt-types` (add the field) **and** `sqt-reporter`'s constraint
vocabulary, then recompiling both, which falls short of **SRS-FUNC-006(a)** ("no
Orchestrator source file requires modification").

**Decision** (ADD review for PDR): SRS-FUNC-006 stands and the ADD designs the
namespace as open (component C-ORC-05, LLR-019). The implementation follows in
SQT-SW-1 (issue #17): known metrics stay typed, an open extension map carries
Runner-declared metrics, and a generic numeric constraint evaluates names that are
not built in. See AD-029.

### 10.3 The Core Metric Catalogue

The canonical list of metric keys the Runner may populate and the Reporter may
constrain is §4.5.3. Keys map 1:1 to `JobMetrics` fields and to
`JobStatusResponse.metrics` in `job-api.openapi.yaml`.

---

## 11. Technology Stack

### 11.1 Workspace and Dependencies

The project is a **Cargo workspace** (`edition = "2024"`, resolver 2) with three
member crates and a shared `[workspace.dependencies]` table. Key dependencies:

```toml
# Shared
serde, serde_json
serde-saphyr          # YAML deserialisation, pure Rust (no unsafe-libyaml)
tokio                 # rt-multi-thread, macros, sync, signal
reqwest = "0.12"      # json, rustls-tls, blocking
jiff                  # UTC timestamps (no time-zone database)
tracing, tracing-subscriber (env-filter)
clap = "4"            # derive, env
anyhow

# sqt-reporter (client)
tokio-util, futures   # concurrency + graceful shutdown
zip, walkdir          # QDP bundling
printpdf              # PDF report rendering

# sqt-runner (server)
axum = "0.8"          # HTTP server
uuid                  # job IDs (v4)
base64                # docs attachments

# dev
tempfile, axum/tower/http-body-util (handler tests)
```

Notably **not** present (contrary to earlier drafts): `typst`, `tera`,
`tinytemplate`, `quick-xml`, `lcov`, `glob`, `config`, `thiserror`, `mockito`,
`assert_cmd`. PDF is `printpdf`; XML/coverage/lcov parsing is done by the Runner's
tool containers, not by a Reporter-side crate.

Clippy is configured per crate: `pedantic = warn` with `module_name_repetitions`
and `must_use_candidate` allowed (SRS-QUAL-001).

**Quality gates (CI, `.github/workflows/rust.yml` and `release.yml`;
SRS-CDR-003)**: `cargo fmt --all -- --check` against `rustfmt.toml` (code-style
gate, SRS-QUAL-002) — every option there is stable (`edition`, `max_width`,
`tab_spaces`, `use_small_heuristics`), so no nightly rustfmt is needed;
`cargo clippy --locked --workspace --all-targets -- -D warnings` and
`cargo doc --locked --workspace --no-deps --document-private-items` with
`RUSTDOCFLAGS="-D warnings"` (static-analysis gate, SRS-QUAL-001); the test
suite under `cargo llvm-cov` with nextest (`ci/run-tests.sh`, SRS-QUAL-003)
and the end-to-end run against the reference Runner; and `ci/supply-chain.sh`,
which runs `cargo deny --locked check licenses bans sources` (`deny.toml`: a
licence allow-list that excludes copyleft, wildcard requirements banned but
wildcard path dependencies allowed, multiple versions allowed, the crates.io
registry as the only source), `cargo audit` against the RustSec advisories, a
check that every Rust source carries the SPDX header, and a CycloneDX SBOM per
delivered binary. `rust-toolchain.toml` pins the toolchain (`1.96.0`, the same
as the CI image `ci/Dockerfile`; SRS-CDR-002). The requirements
fulfilment matrix (`ci/fulfilment-matrix.py`) reads the tests' `/// Verifies:`
lines and the nextest JUnit report: a requirement is `verified` only when a test
carrying its UID ran and passed in the gated job; `#[ignore]`d tests count in a
separate `verified by a separate job` category, which the release gate accepts
only when the report of the job that ran them is supplied (`--extra-junit`; the
release workflow runs the end-to-end job first and passes `EXTRA_JUNIT`).

**Build stamp (SRS-CDR-001)**: `sqt-reporter/build.rs` and `sqt-runner/build.rs`
stamp the commit and `git describe --tags --always --dirty` into the binaries
through `sqt_types::build_info`. The values come from `SQT_BUILD_DESCRIBE` and
`SQT_BUILD_COMMIT` when set — the CI build image has no git, so
`.github/workflows/release.yml` passes the tag and commit — else from git in the
checkout, else `unknown` (a source archive). `--version` prints `crate version
(describe, commit …)`; the Runner reports the same string as `runner_version`
in `GET /api/v1/version` and the Reporter stamps it into the report's
`provenance.sqt_version`. `ci/release-build.sh` refuses a binary whose
`--version` does not name the released commit and tag.

The language choice answers SRS-DES-001 (statically typed, memory-safe without a
managed runtime, single self-contained executable); the ADD ("Portability and
lifetime design") relies on it so that a run years later needs no interpreter,
package index or shared-library set.

### 11.2 External Tools

Tools the **Runner** orchestrates (packaged as Docker images under `docker/`, so
they need not be installed on the host):

| Tool | Purpose | Metric |
|------|---------|--------|
| `/usr/bin/time -v` | Execution time, peak RSS, CPU | `time.*`, `memory.peak_rss_kb`, `cpu.*` |
| **Valgrind** | Leak detection | `memory.leaks_bytes` |
| **lcov / gcov** | Line coverage | `coverage.line_pct` |
| **cppcheck** | Static analysis | `static.warnings` |
| **SonarQube Scanner** | Severity-graded issues | `static.critical_issues`, `static.major_issues` |
| **Docker** | Container runtime for all of the above | — |

### 11.3 Project Structure

```
qsmart-sqt/                       # Cargo workspace root (ADD ids: §2.4)
├── Cargo.toml                    # [workspace] + [workspace.dependencies]
├── Cargo.lock
├── LICENSE                       # ESA-PL Permissive v2.4 (SRS-DES-002)
├── rustfmt.toml                  # code-style ruleset (SRS-QUAL-002), stable options only
├── deny.toml                     # dependency licence, ban and source gate (SRS-CDR-003)
├── rust-toolchain.toml           # pinned toolchain, as in ci/Dockerfile (SRS-CDR-002)
├── .github/workflows/rust.yml    # CI gates: clippy + doc, rustfmt, supply-chain, tests, e2e
├── ARCHITECTURE.md               # This document
├── IMPLEMENTATION.md             # Current implementation state
├── REVIEW_FINDINGS.md            # Gaps / decisions from the 2026-07-03 review
├── job-api.openapi.yaml          # Runner API contract
├── docker/                       # Tool images (Dockerfile.run/.valgrind/.coverage/.static/.sonar)
├── examples/                     # Example reporter/runner configs + specs
├── ci/                           # CI Dockerfile, test, supply-chain and release scripts
│
├── sqt-types/                    # Shared DTOs (the API contract in Rust)
│   ├── src/lib.rs                # JobRequest, JobStatusResponse, JobMetrics,
│   │                             #   JobOutput, HardwareInfo, VersionResponse,
│   │                             #   DocsResponse, HealthResponse, ErrorResponse
│   └── src/build_info.rs         # build stamp: resolve git describe + commit (SRS-CDR-001)
│
├── sqt-reporter/                 # Client CLI (orchestration + evaluation + reporting)
│   ├── build.rs                  # stamps the commit into the binary (SRS-CDR-001)
│   └── src/
│       ├── main.rs               # clap CLI: `run` / `preflight` / `schema`
│       ├── config/               # SqtConfig schema + loader/validator
│       ├── api_profile.rs        # declared API profile + canonical id (SRS-FUNC-021)
│       ├── workloads/            # built-in workload set + loader (SRS-FUNC-022)
│       ├── specs/                # spec model + loader.rs (explicit-file YAML spec loading)
│       ├── constraint/           # Constraint, Op, Value, evaluator
│       ├── orchestrator/         # session protocol → submit → poll → evaluate
│       ├── api/                  # ApiClient (REST client for the Runner)
│       ├── accuracy/             # client-side accuracy + precision computation
│       ├── baseline/             # baseline-doc parsing + coverage gate
│       ├── evidence/             # per-run EvidenceStore
│       ├── traceability/         # dual-audience matrix
│       ├── report.rs             # Report model, JSON/PDF/terminal/QDP output
│       ├── preflight.rs          # SRS-OPS-007 pre-flight mode
│       └── metrics/              # specification Target descriptor
│
└── sqt-runner/                   # Server (axum) — the reference SQT Runner
    ├── build.rs                  # stamps the commit into the binary (SRS-CDR-001)
    └── src/
        ├── main.rs               # router, backend factory, startup preflight
        ├── handlers.rs           # jobs / version / docs / health handlers
        ├── config.rs             # ServerConfig (backend/docker/hardware/docs)
        ├── store.rs              # in-memory job store
        ├── executor/             # ExecutionBackend + LifecycleBackend + docker.rs
        ├── tools/                # run_binary, valgrind, coverage, static_analysis, sonarqube, binary_size
        ├── docker.rs             # container run/kill helpers
        └── bin/test_binary.rs    # configurable fixture binary-under-test
                                  # (--read-input: valid outputs per workload type)
```

---

## 12. Key Architectural Decisions

### Decision Log

| ID | Decision | Rationale | Alternatives Considered | Status |
|----|----------|-----------|------------------------|--------|
| **AD-001** | Use Rust for implementation | Memory safety, performance, modern tooling | Python (slower), C++ (less safe) | ✅ Accepted |
| **AD-002** | YAML as the config format | Human-readable, widely supported; one structured, version-controllable artefact per project (SRS-FUNC-001, ADD LLR-001) | JSON (verbose), TOML (less known) | ✅ Accepted |
| **AD-003** | REST API for ML-L interface | Language-agnostic, clear decoupling | gRPC (complex), direct linking (coupling) | ✅ Accepted |
| **AD-004** | Strictdoc for requirements | Klepsydra's proposal, text-based; `GET /api/v1/docs` serves StrictDoc in the contract; parsed by the Reporter's own Rust parser (§4.2) | ReqIF (complex), Excel (not traceable) | ✅ Accepted |
| **AD-005** | Ateleris builds generic SQT Runner (not delegated to ML-L Provider) | ML-L Provider focuses on delivering artifacts; Ateleris controls the test execution layer, enabling a generic and open implementation | Delegate to ML-L Provider (Klepsydra) - rejected: closes the runner to third parties and ties test execution to a single vendor | ✅ Accepted |
| **AD-006** | `printpdf` for the PDF summary | Pure-Rust crate inside the Reporter binary: no external typesetting toolchain at run time, consistent with the single self-contained executable (SRS-DES-001); the PDF is one rendering of the report model (§9.4) | Typst, LaTeX/Tectonic (template engines; would be a substitution behind `write_pdf`), Pandoc (limited) | ✅ Accepted |
| **AD-007** | ~~Convention-based req-to-test mapping~~ | Superseded by AD-024; SRS-MAINT-002 requires explicit listing | See AD-024 | ❌ Rejected |
| **AD-008** | Docker containerization | Reproducibility, isolation | VM (heavy), native (env issues) | ✅ Accepted |
| **AD-009** | Exponential backoff for polling | Efficient, respectful of API | Fixed interval (wasteful) | ✅ Accepted |
| **AD-010** | PDF + JSON + terminal + traceability + QDP outputs | ECSS compliance + machine-readability + CI UX | — | ✅ Accepted — **HTML report deferred** (not implemented, not SRS-required; §9.1) |
| **AD-011** | Declarative test specs (metric constraints) | No boilerplate test code; requirements directly encode what must hold; uniform traceability; the ADD's specification model (C-ORC-02) | Manual test code per requirement (verbose, hard to maintain) | ✅ Accepted |
| **AD-012** | ~~Compile-time metric extensibility via `inventory` crate~~ | Superseded: the ADD routes Runner-declared metrics by name through an open namespace (AD-029, LLR-019) and puts the collector extension point in the reference Runner (§10.1); the Reporter-side `inventory` collectors were never wired | External process/JSON stdio, dynamic `.so`, WASM (still rejected: the ADD allows no run-time plug-in discovery) | ❌ Superseded by AD-029 |
| **AD-013** | Single job endpoint (`/api/v1/jobs`) | Eliminates implicit metric-routing convention; one job covers execution + instrumentation + coverage + static analysis; simpler orchestrator logic | Two endpoints `/runs` + `/analysis` (implemented in an earlier iteration, reverted - routing via name-prefix convention was fragile and implicitly coupled) | ✅ Accepted — the ADD's verification-activity invocation (SRS-FUNC-015) is still to be fitted into the contract (§13.2 item 8) |
| **AD-014** | Workload types as a closed enum | The workload types (object_detection, image_classification, etc.) are taken from the ML Space Profile (RD-5); both Reporter and Runner reason over the same closed set; no open-ended task dispatch needed | Open task-name dispatch (Runner accepts arbitrary strings — fragile, hard to validate, not traceable to APCO) | ✅ Accepted |
| **AD-015** | CPU utilisation normalised Runner-side | Runner knows hardware topology (core count, type); `cpu.avg_normalized_pct` is unambiguous across CPU/GPU/FPGA; hardware descriptor provides raw context | Normalise client-side (Runner would need to expose raw per-core counters, each hardware type differently structured) | ✅ Accepted |
| **AD-016** | ML accuracy metrics computed Reporter-side | Runner returns raw outputs; SQT Reporter computes accuracy/F1/IoU/L2 etc. against reference labels; keeps Runner hardware-agnostic and reference-data-free | Runner computes accuracy (requires Runner-side reference dataset per workload - complex, leaks qualification logic into the Runner) | ✅ Accepted |
| **AD-017** | Unified `outputs` field: one entry per input item, transferred once | Repetitions are for statistics only; outputs are per-input-item, not per-repetition. `result_consistent` captures determinism evidence. Applies uniformly to all workload types including pixel_segmentation. | Split `sample_output` / `all_outputs` per workload type (added complexity, inconsistent semantics) | ✅ Accepted |
| **AD-018** | Model and artifacts configured on Runner at startup, not per job | No per-job model transfer; ONNX models can be hundreds of MB; re-sending per job is impractical. Runner is purpose-configured for one model version. To qualify a different version, restart Runner with updated config or CLI flags. | Per-job `model_zip` field (removed: inconsistent with session assembly model, impractical at production model sizes) | ✅ Accepted |
| **AD-019** | ML-L Provider artifacts pre-placed on Runner filesystem | No network transfer from Provider at qualification time; configurable paths in `sqt-runner.yaml`; simplest possible delivery model | Pull artifacts from Provider API at session start (adds Provider-side API requirement, network dependency, latency) | ✅ Accepted |
| **AD-020** | SQT Reporter fetches docs from Runner (not directly from ML-L Provider) | Runner is the single point of contact; Reporter need not know the Provider's delivery mechanism; consistent with Runner-as-data-source model | Reporter contacts Provider directly for docs (couples Reporter to Provider, breaks single-interface design) | ✅ Accepted |
| **AD-021** | 1:1 Reporter:Runner deployment model | Simplest correct model for the current use case; no concurrent client complexity; job queue is sufficient | Multi-client with session isolation (deferred; revisit if needed) | ✅ Accepted |
| **AD-022** | Runner executes one job at a time (initial); Reporter submits+polls concurrently | SRS-PERF-001 requires concurrent submission with wall-clock ≤ longest job + 10%; the SRS permits any Runner-side concurrency bound ≥ 1. Reporter submits all jobs and polls all IDs concurrently (SRS compliant); Runner queues and runs sequentially for v1 (valid: wall-clock bounded by queue depth per SRS-PERF-001). | Fully parallel Runner execution (deferred; adds resource management complexity on space hardware) | ✅ Accepted (reference Runner; ADD C-RNR-02) |
| **AD-023** | SQT Runner execution-backend abstraction (TAL) | Isolates target-specific code behind the object-safe `ExecutionBackend` trait, with an ergonomic `LifecycleBackend` (prepare/run/collect/teardown) that new backends implement; backend chosen by the `backend:` config key + `build_executor` factory; new targets (GR740/GR765) added without touching handlers, store, or the Reporter (§8.1; ADD C-RNR-03, LLR-DER-002, LLR-DER-003) | Inline target-specific logic in the job handler (simpler now, unextensible later) | ✅ Accepted |
| **AD-024** | Explicit spec registration (no auto-discovery) | SRS-MAINT-002 forbids auto-discovery from filesystem state; explicit listing in config makes the active spec set deterministic, auditable, and source-controllable (ADD LLR-005) | Directory scanning (rejected: environment-dependent, invisible in source history, incompatible with reproducible qualification) | ✅ Accepted |
| **AD-025** | Term *workload type*; the wire field keeps the name `use_case` | The SRS (SRS-FUNC-019), the ADD and the OpenAPI schema (`WorkloadType`) say workload type; renaming the field would change the published contract for no functional gain | APCO "workload types" as the term (superseded: the SRS and ADD use workload type); renaming the field to `workload_type` (rejected: contract change) | ✅ Accepted |
| **AD-026** | Pre-flight mode (`--preflight`) | SRS-OPS-007 requires a mode that validates config + endpoint + auth without submitting jobs; shortens CI feedback loop on configuration changes (ADD LLR-017) | No pre-flight (operator must run a full qualification to detect config errors) | ✅ Accepted |
| **AD-027** | Exit code 2 for interrupted runs | SRS-OPS-008 requires SIGTERM exit distinguishable from completed-pass (0) and completed-fail (1); exit 2 = interrupted (ADD LLR-016, LLR-029; §7.3) | Single non-zero code for all non-pass outcomes (rejected: loses diagnostic information) | ✅ Accepted |
| **AD-028** | API-profile coverage from the elements each workload spec declares; coverage never changes the exit code | Keeps coverage independent of any API, model format or Runner — the Reporter compares names it was given (SRS-FUNC-021 to SRS-FUNC-023; ADD LLR-035). Separates "did the workloads pass" from "how much of the profile do they reach" | Runner reports exercised elements (ties the Runner to the API); coverage gaps fail the run (masks a passing run) | 🟡 Proposed — SQT-SW-1 |
| **AD-029** | Open metric namespace for Runner-declared metrics | SRS-FUNC-006(a): a new metric needs no Orchestrator source change; known metrics stay typed for SRS-IF-007 (§10.2; ADD LLR-019) | Keep the closed vocabulary and reword SRS-FUNC-006 (rejected at the ADD review) | 🟡 Proposed — SQT-SW-1 (#17) |
| **AD-030** | Contract data types in a shared crate (`sqt-types`) that depends on no other workspace crate | Both sides agree on the contract by construction; a third-party Runner can be built against the contract alone (ADD C-SHR-01, LLR-DER-001); `sqt-types/tests/openapi_contract.rs` guards against drift from `job-api.openapi.yaml` | — | ✅ Accepted |

### Trade-offs

#### Configuration: Code vs Files

**Decision**: Configuration files (YAML) only

| Aspect | Files (YAML) | Code (Rust) |
|--------|--------------|-------------|
| **Flexibility** | ⭐⭐⭐⭐⭐ Easy to change without recompilation | ⭐⭐ Requires recompilation |
| **Type Safety** | ⭐⭐ Runtime validation | ⭐⭐⭐⭐⭐ Compile-time checks |
| **Version Control** | ⭐⭐⭐⭐⭐ Easy to track changes | ⭐⭐⭐⭐ Mixed with code |
| **User-Friendliness** | ⭐⭐⭐⭐⭐ Non-developers can edit | ⭐⭐ Requires Rust knowledge |

**Conclusion**: YAML only. The ADD (LLR-001) allows no configuration channel other than the single artefact and the credential reference, so there is no programmatic override (the unwired Rust `SpecFactory` was removed, §10.1)

---

## 13. Open Questions

### 13.0 Deployment Model - Decided

**1:1 Client:Runner** - The current design targets exactly one SQT Reporter talking to one SQT Runner at a time. Concurrent clients are not supported and not planned. The Runner's job queue ensures that multiple jobs submitted by a single Reporter session are executed sequentially; this is by design and not a limitation to work around. If multi-client support is ever needed, the session concept should be revisited first (see review notes on session isolation).

---

### 13.1 SQT Runner - Technical Questions

1. **AI System Assembly Mechanism**
   - **Question**: How exactly does the ML-L Provider package the inference engine, model, and main program? What does "linking them together" concretely mean?
   - **Concern**: The `prepare()` step in the TAL cannot be fully specified until the ML-L Provider's delivery format is known
   - **Action**: Obtain a sample delivery bundle from Klepsydra; define the assembly interface based on it

2. **Workload Set and API Profile** — *decided*
   - The SQT ships a generic, representative workload set per workload type; a project narrows or extends it (SRS-FUNC-022)
   - The API and the API profile are selected outside the SQT, in ML-TN-T1/T2 (APCO, WP100); the SQT takes the profile as a declared input (SRS-FUNC-021)
   - Mission use cases (WP420, APCO) extend the workload set as they become available

3. **GR740/GR765 Emulation Backend** — *route decided, design open*
   - Decided in SQT-TN-AP: target execution is emulated behind the Runner (QEMU, Renode, SIS) for SQT-SW-2; no hardware is procured; Gaisler-hosted boards over SSH/GRMON are opportunistic (§8.3)
   - **Question**: How does the backend drive the emulators — staging the assembled AI system, starting it, and getting outputs and measurements back — and which measurements are meaningful under emulation (SQT-TN-AP proposes deterministic instruction counts)?
   - **Action**: Design the backend within SQT-SW-2 (§14.1)

4. **Input/Output Data Format**
   - **Question**: What is the format of the reference input/output datasets? How are they structured on the Runner filesystem?
   - **Action**: Align with Klepsydra on dataset conventions; document in Runner config schema. Tied to the open `input` contract decision (§5.1, F-H2) and to the data shipped with the generic workload set (SRS-FUNC-022)

### 13.2 SQT Reporter - Technical Questions

5. **Strictdoc Parser Implementation** — *decided: own Rust parser*
   - The Reporter parses StrictDoc itself (`sqt-reporter/src/baseline/mod.rs`, §4.2); no Python StrictDoc CLI at run time, which keeps the Reporter a single self-contained executable (SRS-DES-001)
   - Scope is deliberately small: UID, TITLE, STATUS and the verification method (`VERIFICATION_METHOD`, or the older `VERIFICATION`) of `[REQUIREMENT]` / `[COMPOSITE_REQUIREMENT]` blocks. STATUS is used to drop `Deleted` requirements; extend the parser only if requirement discovery needs more fields

6. **REST API Authentication** — *decided: bearer token*
   - Bearer token on every contract operation, when the Runner has authentication
     configured (SRS-IF-006; `bearerAuth` in `job-api.openapi.yaml`). Reporter: token from the variable named by `runner.token_env`, redacted in all output (`api/client.rs`). Runner: optional `auth.token_env`, middleware in `sqt-runner/src/auth.rs` on every route except `/health`, `401 UNAUTHORIZED` otherwise (§3.1, §5.1)
   - Transport security is `https://` to the configured endpoint, or plain `http://` only to a Runner on the local host; a remote Runner refuses a non-loopback plain bind. mTLS is not part of the contract

7. **Report Template Engine** — *decided: `printpdf`*
   - The PDF summary is rendered with `printpdf` (AD-006, §9.4). Typst and LaTeX/Tectonic were not adopted; either would be a substitution behind `write_pdf` if a richer layout is needed

8. **Verification-Activity Invocation** (SRS-FUNC-014, SRS-FUNC-015; SQT-SW-1)
   - **Question**: How does the contract let the Reporter trigger project-declared verification activities and retrieve their outputs verbatim — a dedicated operation, or a field of the job request?
   - **Concern**: The ADD lists it as an EI-1 operation class; today coverage and static analysis run implicitly inside every job of the reference Runner and return only metrics (§5.1, AD-013)

9. **UNCOVERED Test Requirements**
   - **Question**: What is the lifecycle outcome of a Test requirement without a registered spec?
   - **Concern**: The contract text of `GET /api/v1/docs` treats it as a failed qualification with status `uncovered` and a non-zero exit; the code exits 1 before submitting any job and writes no report; the ADD's run lifecycle has no matching terminal state (§7.3). Still to be reconciled

### 13.3 Clarifications Needed from ML-L Provider (Klepsydra)

- [ ] Delivery format for inference engine, model, and main program (ZIP structure? directory layout?)
- [ ] Definition of "Prepare AI System" - what does linking/assembling require from the Runner?
- [ ] Sample Strictdoc requirements file for the ECSS documentation baseline
- [ ] Example unit test results and validation test results (format, content)
- [ ] Declared API profile in a machine-readable form (ML-TN-T1/T2, APCO; needed for SQT-SW-1, §4.7)
- [ ] Agreement on the Runner API contract at PDR (an SQT-TN-AP assumption: Orchestrator and Runner are developed contract-first from then on)
- [x] ~~Connection protocol to GR740/GR765~~ — answered by SQT-TN-AP: emulation behind the Runner, opportunistic access to Gaisler-hosted boards (§8.3, §13.1 item 3)

---

## 14. Next Steps

### 14.1 Release Plan

The releases are those of SQT-TN-AP ("Release plan and alignment with ML-L"),
which holds the authoritative scope, the per-release activities and data package,
and the release log; the Product Owner adjusts the grouping at each release
planning with ESA and the ML-L role. Each release is a tag on this repository
(SRS-CDR-001); `v0.1.0` is tagged.

| Release | Tag | Window | SRS requirement groups | Delivery focus | State in this repository |
|---|---|---|---|---|---|
| SQT-SW-0 | `v0.1.0` | Sprint 0 to PDR (planned 2026-11-04) | FUNC-001..004, 007..009, 018..020; IF-001..003, 006..008; QUAL-001..003; CDR-001..003; DES-001..005; GEN-001, 002; PORT-001, 002; INST-001 | MVP: Orchestrator core, reference Runner, CI gates, minimal evidence package | Implemented, with the open deltas in `REVIEW_FINDINGS.md` (e.g. default fan-out F-M7, verbatim discovery evidence F-M11; the binaries did not name their commit before #166); tagged `v0.1.0` on 2026-11-19 |
| SQT-SW-1 | `v0.2.0` | PDR to project-level CDR | FUNC-005, 006, 010..015, 021..023; PERF-001..004; REL-001..004; OPS-001..008; HF-001, 002; DATA-001..003; RES-001..003; MAINT-001, 002 | Metric collectors, traceability matrix, verification-activity triggering, operator guidance, performance and reliability; fulfilment matrix becomes authoritative | Partly ahead of plan (concurrency and polling, per-job timeouts PERF-004, cancellation OPS-008, error codes REL-003, metric collectors FUNC-005, exit codes, pre-flight, partial-failure handling, schema version, dual-audience traceability exist). Open: API-profile coverage report (§4.7), open metric namespace (§10.2, #17), verification-activity invocation (§13.2 item 8), per-run evidence location (F-M4) |
| SQT-SW-2 | `v1.0.0` | Project-level CDR to QR | FUNC-016, 017; CDR-004; VAL-001, 002; full non-regression; end-to-end ML-L-QDP generation on GR740 and GR765/NOEL-V emulation | Final release: complete SUM, SRF, SRelD; ISVV-ready artefacts | Accuracy and precision computation exist (`accuracy/`); emulation backend not started (§8.3) |
| SQT-SW-3 (optional) | `v1.x` | QR to FR | Defect fixes and Task 3 (use case) feedback | Consolidation for the FR data package | — |

### 14.2 Immediate Actions (to PDR)

1. **Close SQT-SW-0**: work off the SQT-SW-0 items in `REVIEW_FINDINGS.md` and
   tag `v0.1.0`.
2. **Agree the Runner API contract with the ML-L role** (SQT-TN-AP assumption),
   including the shape of verification-activity invocation (§13.2 item 8); the
   `input` decision is settled (inline `JobInput` with `max_input_bytes`,
   contract 3.0, §5.1, #58).
3. **Align on the ML-L Provider delivery format**: obtain a sample artifact bundle
   (inference engine + model + main program) and pin down the "Prepare AI System"
   step (§8.2, §13.1 item 1).
4. **Prepare SQT-SW-1**: obtain the declared API profile from ML-TN-T1/T2 (APCO) in
   machine-readable form, and plan the generic workload set and coverage report
   (§4.7).

---

## Appendices

### Appendix A: Glossary

| Term | Definition |
|------|------------|
| **ECSS** | European Cooperation for Space Standardization |
| **ML-L** | Machine Learning Library (inference engine) |
| **SQT** | Software Qualification Toolkit (collectively: SQT Runner + SQT Reporter) |
| **SQT Runner** | Ateleris-developed REST API server that executes tests on the target hardware |
| **SQT Reporter** | Ateleris-developed CLI that orchestrates qualification sessions and generates reports; the **Orchestrator** of the SRS and ADD |
| **Reference Runner** | The ADD's name for `sqt-runner`: the conformant Runner delivered with the SQT (SRS-INST-001); its internals are non-normative for third-party Runners |
| **Runner API contract** | `job-api.openapi.yaml`; the single, versioned integration boundary, normative for both sides (ADD AD-4, EI-1) |
| **TAL** | Target Abstraction Layer - pluggable backend in the SQT Runner for different execution targets |
| **QDP** | Quality Data Package - the ECSS-compliant qualification output artifact |
| **API profile** | The API elements inside the qualification boundary, declared per ML Space Profile (ML-TN-T1/T2); an SQT input (SRS-FUNC-021) |
| **Workload type** | The kind of AI workload a job runs (`use_case` on the wire), from the ML Space Profile (SRS-FUNC-019) |
| **Workload tests** | Representative workloads the SQT Runner executes to check that the ML-L loads, executes and returns a valid result (SRS-FUNC-022) |
| **PBF** | Performance Benchmark Framework (Klepsydra's internal tool - not used by SQT Runner) |
| **TRL** | Technology Readiness Level (1-9 scale) |
| **Strictdoc** | Requirements management tool (text-based format) |
| **ONNX** | Open Neural Network Exchange (model format) |
| **GR740** | Quad-core LEON4 space-grade processor (Cobham Gaisler) |
| **GR765** | Octa-core space-grade processor (Cobham Gaisler); targeted in its NOEL-V configuration, the LEON5 configuration being excluded (SQT-TN-AP) |
| **NOEL-V** | Cobham Gaisler RISC-V processor core of the GR765 |
| **QEMU, Renode, SIS** | Emulators used behind the Runner for the GR740 and GR765/NOEL-V targets (SQT-TN-AP) |
| **RTEMS** | Real-Time Executive for Multiprocessor Systems (RTOS) |

### Appendix B: References

Project documents (`qsmart-sqt-documentation` repository):

1. SQT Software Requirements Specification (SRS), SQT-SP-0001-ATS, Issue 1 Rev 2
2. SQT Architectural Design Document (ADD), SQT-DD-0001-ATS — the authoritative design
3. SQT-TN-AP — Agile Process, Development, Verification and Validation Plan, SQT-PL-0002-ATS (release plan, emulation environment, quality gates)
4. SQT Tools Identification Technical Note, SQT-TN-0002-ATS
5. Project Glossary, SQT-TN-0001-ATS
6. Runner API contract: `job-api.openapi.yaml` (this repository)

External and customer documents:

7. ML-TN-T1 — APCO Space Profile Technical Note (APCO, WP100): ML Space Profile, workload types
8. ML-TN-T2 — API and ML-L Analysis Report (APCO, WP100): API selection and the API profile
9. ESA Statement of Work (Q-SMART), ESA-GSTP-TECEDS-SOW-2025-001877
10. Q-SMART Proposal, Volume 1, KPSR-2024-13-QSMART-Vol1
11. ECSS-E-ST-40C Rev.1: Software engineering
12. ECSS-Q-ST-80C: Software product assurance
13. ESA Software Community Licence Permissive v2.4 (Type 3)
14. Strictdoc Documentation: https://strictdoc.readthedocs.io/
15. RTEMS Quality Delivery Process: https://docs.rtems.org/


# Notes
Strictdoc supports custom grammars / fields -> We could inject our definitions there

See https://strictdoc.readthedocs.io/en/stable/?a=SDOC-SRS-21 and https://strictdoc.readthedocs.io/en/stable/?a=SDOC-SSS-62 

However, do we really want do provide a set of things that can be done? Or do we want to define that in code?