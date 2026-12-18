// SPDX-FileCopyrightText: 2026 Ateleris GmbH
// SPDX-License-Identifier: ESA-PL-permissive-2.4

//! Contract drift guard.
//!
//! Fails when `job-api.openapi.yaml` and the Rust DTOs in `sqt-types` disagree
//! on a schema's property names, `required` list, JSON types, nullability,
//! closed-object rule (`additionalProperties: false`) or the values of a
//! closed enum. The historic break this guards: the contract used `model`
//! where the code (and `ARCHITECTURE.md`) use `use_case`, so a conformant
//! client generated from the `OpenAPI` file could not talk to the runner.
//!
//! Both sides are derived, not written out twice: the contract side is read
//! from the YAML, the DTO side from serialising a fully populated value (every
//! `skip_serializing_if` field non-empty), by removing or nulling one field at
//! a time to see what deserialisation accepts, or by trying every enum
//! variant. Property sets are compared as sets of wire names, so field order
//! in either file is free.

use std::collections::{BTreeSet, HashMap};

use serde::{Serialize, de::DeserializeOwned};
use serde_json::Value;
use sqt_types::{
    AcceptedStatus, ApiError, AsanFinding, Attachment, DocsResponse, ErrorCode, ErrorResponse,
    HardwareInfo, HardwareType, HealthCheckValue, HealthChecks, HealthResponse, HealthStatus,
    InputEncoding, Instrumentation, JobAccepted, JobError, JobErrorCode, JobInput, JobMetrics,
    JobOutput, JobRequest, JobStatus, JobStatusResponse, MeasurementMode, OutputType, Profile,
    StrictdocDocument, ToolError, VersionResponse, WorkloadType,
};

fn openapi() -> Value {
    let path = concat!(env!("CARGO_MANIFEST_DIR"), "/../job-api.openapi.yaml");
    let text = std::fs::read_to_string(path).unwrap_or_else(|e| panic!("cannot read {path}: {e}"));
    serde_saphyr::from_str(&text).expect("job-api.openapi.yaml is not valid YAML")
}

/// The value the contract holds at `path`, e.g.
/// `["components", "schemas", "JobError", "properties", "code"]`.
fn node_at<'a>(doc: &'a Value, path: &[&str]) -> &'a Value {
    let mut node = doc;
    for key in path {
        node = node.get(*key).unwrap_or_else(|| panic!("the contract has no `{}`", path.join(".")));
    }
    node
}

/// The property names declared at `path` in the contract.
fn contract_properties(doc: &Value, path: &[&str]) -> BTreeSet<String> {
    node_at(doc, path)["properties"]
        .as_object()
        .unwrap_or_else(|| panic!("`{}` in the contract has no `properties` map", path.join(".")))
        .keys()
        .cloned()
        .collect()
}

/// Resolve a local `$ref` (`#/...`) against the whole contract document.
fn resolve<'a>(doc: &'a Value, node: &'a Value) -> &'a Value {
    let Some(reference) = node.get("$ref").and_then(Value::as_str) else {
        return node;
    };
    let pointer = reference
        .strip_prefix('#')
        .unwrap_or_else(|| panic!("only local $refs are supported, got {reference:?}"));
    let mut target = doc;
    for segment in pointer.trim_start_matches('/').split('/') {
        target = target
            .get(segment)
            .unwrap_or_else(|| panic!("the contract has no schema at `{reference}`"));
    }
    target
}

/// What a contract schema node says about a value's JSON type and nullability.
#[derive(Debug, Default)]
struct ContractType {
    /// Non-null JSON types the schema accepts; empty means unconstrained.
    types: BTreeSet<String>,
    /// Whether the schema accepts `null`.
    nullable: bool,
    /// Whether the schema has no type restriction at all (any JSON value).
    unconstrained: bool,
}

/// Read the accepted JSON types and nullability of a schema node, following
/// `$ref` and `anyOf`/`oneOf` (the `OpenAPI` 3.1 forms this contract uses).
fn schema_type(doc: &Value, node: &Value) -> ContractType {
    let node = resolve(doc, node);
    if let Some(branches) =
        node.get("anyOf").or_else(|| node.get("oneOf")).and_then(Value::as_array)
    {
        let mut out = ContractType::default();
        for branch in branches {
            let branch = schema_type(doc, branch);
            out.types.extend(branch.types);
            out.nullable |= branch.nullable;
            out.unconstrained |= branch.unconstrained;
        }
        if out.unconstrained {
            out.nullable = true;
        }
        return out;
    }
    if let Some(ty) = node.get("type") {
        let mut out = ContractType::default();
        match ty {
            Value::String(name) => {
                if name == "null" {
                    out.nullable = true;
                } else {
                    out.types.insert(name.clone());
                }
            }
            Value::Array(names) => {
                for item in names {
                    let name =
                        item.as_str().expect("`type` entries in the contract must be strings");
                    if name == "null" {
                        out.nullable = true;
                    } else {
                        out.types.insert(name.to_string());
                    }
                }
            }
            other => panic!("unsupported `type` in the contract: {other:?}"),
        }
        return out;
    }
    // No `type`, `$ref`, `anyOf` or `oneOf`: any JSON value is accepted.
    ContractType { types: BTreeSet::new(), nullable: true, unconstrained: true }
}

/// The JSON type name of a serialized value.
fn json_type(value: &Value) -> &'static str {
    match value {
        Value::Null => "null",
        Value::Bool(_) => "boolean",
        Value::Number(number) if number.is_i64() || number.is_u64() => "integer",
        Value::Number(_) => "number",
        Value::String(_) => "string",
        Value::Array(_) => "array",
        Value::Object(_) => "object",
    }
}

/// The wire names a fully populated DTO serialises to.
fn dto_properties<T: Serialize>(value: &T) -> BTreeSet<String> {
    serde_json::to_value(value)
        .expect("a DTO serialises")
        .as_object()
        .expect("a DTO serialises to a JSON object")
        .keys()
        .cloned()
        .collect()
}

/// The properties a DTO requires: removing one from its fully populated JSON
/// makes deserialisation fail.
fn dto_required<T: DeserializeOwned>(full: &Value) -> BTreeSet<String> {
    let object = full.as_object().expect("a DTO serialises to a JSON object");
    let mut required = BTreeSet::new();
    for name in object.keys() {
        let mut probe = object.clone();
        probe.remove(name);
        if serde_json::from_value::<T>(Value::Object(probe)).is_err() {
            required.insert(name.clone());
        }
    }
    required
}

/// Assert one object schema of the contract matches the DTO `value`:
/// property names, `required` list, JSON types and nullability of every
/// property, and the closed-object rule (`additionalProperties: false`).
fn assert_schema<T: Serialize + DeserializeOwned>(doc: &Value, path: &[&str], value: &T) {
    let schema = node_at(doc, path);
    let where_ = path.join(".");
    assert_eq!(
        schema.get("type").and_then(Value::as_str),
        Some("object"),
        "`{where_}` in the contract is not an object schema",
    );
    assert_eq!(
        schema.get("additionalProperties"),
        Some(&Value::Bool(false)),
        "`{where_}` in the contract is not a closed object (`additionalProperties: false`)",
    );

    let full = serde_json::to_value(value).expect("a DTO serialises");
    let object = full.as_object().expect("a DTO serialises to a JSON object");

    // Property names.
    let contract = contract_properties(doc, path);
    let dto = dto_properties(value);
    assert_eq!(
        contract,
        dto,
        "`{where_}` properties drift between the contract and {}.\n  only in contract: {:?}\n  only in DTO: {:?}",
        std::any::type_name::<T>(),
        contract.difference(&dto).collect::<Vec<_>>(),
        dto.difference(&contract).collect::<Vec<_>>(),
    );

    // `required` list.
    let contract_required: BTreeSet<String> = schema
        .get("required")
        .and_then(Value::as_array)
        .map(|list| {
            list.iter()
                .map(|item| item.as_str().expect("`required` entries must be strings").to_string())
                .collect()
        })
        .unwrap_or_default();
    let dto_required: BTreeSet<String> = dto_required::<T>(&full);
    assert_eq!(
        contract_required,
        dto_required,
        "`{where_}` required list drifts between the contract and {}.\n  required in contract: {:?}\n  required by DTO: {:?}",
        std::any::type_name::<T>(),
        contract_required,
        dto_required,
    );

    let properties = schema["properties"].as_object().expect("a schema has properties");
    for (name, dto_value) in object {
        let property = properties.get(name).unwrap_or_else(|| {
            panic!("`{where_}` has no property `{name}` in the contract");
        });
        let contract_type = schema_type(doc, property);

        // JSON type.
        let actual_type = json_type(dto_value);
        if !contract_type.unconstrained {
            assert!(
                contract_type.types.contains(actual_type),
                "`{where_}.{name}` type drifts: contract accepts {:?}, DTO serialises {actual_type} ({dto_value})",
                contract_type.types,
            );
        }

        // Nullability: the DTO accepts `null` exactly when the contract says
        // the property is nullable.
        let mut nulled = object.clone();
        nulled.insert(name.clone(), Value::Null);
        let dto_accepts_null = serde_json::from_value::<T>(Value::Object(nulled)).is_ok();
        assert_eq!(
            contract_type.nullable, dto_accepts_null,
            "`{where_}.{name}` nullability drifts: contract nullable={}, DTO accepts null={dto_accepts_null}",
            contract_type.nullable,
        );
    }

    // Closed-object rule on the DTO side: an unknown field is rejected.
    let mut with_unknown = object.clone();
    with_unknown.insert("__unknown_contract_field".to_string(), Value::Null);
    assert!(
        serde_json::from_value::<T>(Value::Object(with_unknown)).is_err(),
        "{} accepts an unknown field, but `{where_}` is closed in the contract",
        std::any::type_name::<T>(),
    );
}

/// The wire name of an enum variant.
fn wire_name<T: Serialize>(value: &T) -> String {
    serde_json::to_value(value)
        .expect("an enum variant serialises")
        .as_str()
        .expect("an enum variant serialises to a JSON string")
        .to_string()
}

/// The values declared for the closed enum at `path` in the contract.
fn contract_enum(doc: &Value, path: &[&str]) -> BTreeSet<String> {
    node_at(doc, path)["enum"]
        .as_array()
        .unwrap_or_else(|| panic!("`{}` in the contract is not an enum", path.join(".")))
        .iter()
        .map(|value| {
            value.as_str().unwrap_or_else(|| {
                panic!("`{}` has an enum value that is not a string", path.join("."))
            })
        })
        .map(str::to_string)
        .collect()
}

/// Assert the contract's enum values at `path` are exactly the variants of
/// `T`, and that every contract value round-trips through the DTO.
fn assert_enum<T>(doc: &Value, path: &[&str], variants: &[T])
where
    T: Serialize + DeserializeOwned + PartialEq + std::fmt::Debug,
{
    let contract = contract_enum(doc, path);
    let dto: BTreeSet<String> = variants.iter().map(|variant| wire_name(variant)).collect();
    assert_eq!(
        contract,
        dto,
        "{} drifts between the contract and {}.\n  only in contract: {:?}\n  only in DTO: {:?}",
        path.join("."),
        std::any::type_name::<T>(),
        contract.difference(&dto).collect::<Vec<_>>(),
        dto.difference(&contract).collect::<Vec<_>>(),
    );
    for value in &contract {
        let json = format!("\"{value}\"");
        let parsed: T = serde_json::from_str(&json).unwrap_or_else(|e| {
            panic!("the contract's `{value}` is not a {}: {e}", std::any::type_name::<T>())
        });
        assert_eq!(&wire_name(&parsed), value, "`{value}` does not round-trip through the DTO");
    }
}

/// A response with every optional field set, so no `skip_serializing_if` hides
/// a property from the comparison.
fn full_version_response() -> VersionResponse {
    VersionResponse {
        api_version: "3.0".to_string(),
        runner_version: "0.1.0".to_string(),
        target_id: "x86_64-linux".to_string(),
        os: "linux".to_string(),
        toolchain_versions: HashMap::from([("gcc".to_string(), "12.3.0".to_string())]),
        max_concurrent_jobs: Some(1),
        max_input_bytes: 67_108_864,
    }
}

fn full_job_input() -> JobInput {
    JobInput { encoding: InputEncoding::Utf8, data: "sample-1\n".to_string() }
}

fn full_hardware_info() -> HardwareInfo {
    HardwareInfo {
        hw_type: HardwareType::Cpu,
        model: Some("GR740 Leon4".to_string()),
        cores: Some(4),
        memory_total_kb: Some(131_072),
        accelerator_model: Some("Myriad X".to_string()),
        clock_mhz: Some(250.0),
        os: Some("RTEMS 6".to_string()),
    }
}

fn full_asan_finding() -> AsanFinding {
    AsanFinding {
        kind: "heap-buffer-overflow".to_string(),
        access: Some("READ of size 4".to_string()),
        location: Some("/src/main.c:10 in read_input".to_string()),
        summary: "SUMMARY: AddressSanitizer: heap-buffer-overflow".to_string(),
    }
}

fn full_profile() -> Profile {
    Profile { format: "gprof-flat".to_string(), content: "flat profile".to_string() }
}

fn full_job_output() -> JobOutput {
    JobOutput {
        output_type: OutputType::RegressionValues,
        result_consistent: true,
        outputs: Some(vec![serde_json::json!(0.5)]),
        outputs_checksum: Some("ab".repeat(32)),
    }
}

fn full_job_metrics() -> JobMetrics {
    JobMetrics {
        return_code: Some(0),
        time_avg_ms: Some(87.3),
        time_latency_p50_ms: Some(85.1),
        time_latency_p95_ms: Some(99.2),
        time_latency_p99_ms: Some(103.4),
        time_throughput_fps: Some(12.5),
        time_startup_ms: Some(10.0),
        time_first_inference_ms: Some(12.0),
        memory_avg_rss_kb: Some(3200.0),
        memory_peak_rss_kb: Some(4096.0),
        memory_leaks_bytes: Some(0),
        memory_asan_errors: Some(0),
        memory_stack_kb: Some(48.0),
        memory_heap_allocations: Some(0),
        cpu_avg_normalized_pct: Some(24.3),
        coverage_line_pct: Some(87.2),
        coverage_branch_pct: Some(72.1),
        coverage_function_pct: Some(95.0),
        coverage_lines_covered: Some(1234),
        coverage_lines_total: Some(1416),
        static_warnings: Some(1),
        static_critical_issues: Some(0),
        static_major_issues: Some(3),
        binary_size_kb: Some(412.0),
        harness_docker_overhead_ms: Some(180.0),
        power_avg_watts: Some(4.2),
        power_peak_watts: Some(5.8),
        hardware_temperature_celsius: Some(52.3),
    }
}

fn full_tool_error() -> ToolError {
    ToolError {
        tool: "valgrind".to_string(),
        reason: "valgrind: failed to read XML output".to_string(),
    }
}

fn full_job_error() -> JobError {
    let mut details = sqt_types::ErrorDetails::new();
    details.insert("stage".to_string(), serde_json::json!("compile"));
    JobError {
        code: JobErrorCode::ExecutionError,
        message: "compilation failed (exit 1)".to_string(),
        details: Some(details),
    }
}

fn full_job_status_response() -> JobStatusResponse {
    JobStatusResponse {
        job_id: "job-1".to_string(),
        use_case: WorkloadType::Regression,
        mode: MeasurementMode::Latency,
        repetitions: 1,
        status: JobStatus::Complete,
        queue_position: Some(1),
        created_at: "2026-01-01T00:00:00Z".to_string(),
        started_at: Some("2026-01-01T00:00:01Z".to_string()),
        completed_at: Some("2026-01-01T00:00:02Z".to_string()),
        error: Some(full_job_error()),
        tags: Some(HashMap::from([("requirement_uid".to_string(), "REQ-1".to_string())])),
        hardware: Some(full_hardware_info()),
        metrics: full_job_metrics(),
        output: Some(full_job_output()),
        asan_findings: Some(vec![full_asan_finding()]),
        profile: Some(full_profile()),
        tool_errors: vec![full_tool_error()],
    }
}

fn full_job_request() -> JobRequest {
    JobRequest {
        use_case: WorkloadType::Regression,
        input: Some(full_job_input()),
        repetitions: 1,
        instrumentation: Instrumentation::Gprof,
        mode: MeasurementMode::Latency,
        warmup_repetitions: Some(0),
        timeout_secs: Some(60),
        tags: Some(HashMap::from([("git_sha".to_string(), "a1b2c3d".to_string())])),
    }
}

fn full_error_response() -> ErrorResponse {
    let mut details = sqt_types::ErrorDetails::new();
    details.insert("field".to_string(), serde_json::json!("repetitions"));
    ErrorResponse {
        error: ApiError {
            code: ErrorCode::ValidationError,
            message: "repetitions outside 1..=10000".to_string(),
            details: Some(details),
            timestamp: "2026-01-01T00:00:00Z".to_string(),
        },
    }
}

fn full_job_accepted() -> JobAccepted {
    JobAccepted {
        job_id: "job-1".to_string(),
        status: AcceptedStatus::Accepted,
        queue_position: 1,
        created_at: "2026-01-01T00:00:00Z".to_string(),
    }
}

fn full_health_checks() -> HealthChecks {
    HealthChecks {
        job_store: HealthCheckValue::Ok,
        workspace: HealthCheckValue::Ok,
        docs_dir: HealthCheckValue::Ok,
    }
}

fn full_health_response() -> HealthResponse {
    HealthResponse {
        status: HealthStatus::Healthy,
        runner_version: "0.1.0".to_string(),
        target_id: "x86_64-linux".to_string(),
        checks: full_health_checks(),
    }
}

fn full_strictdoc_document() -> StrictdocDocument {
    StrictdocDocument {
        filename: "baseline.sdoc".to_string(),
        title: Some("Requirements".to_string()),
        content: "[DOCUMENT]\nTITLE: Requirements\n".to_string(),
    }
}

fn full_attachment() -> Attachment {
    Attachment {
        filename: "evidence.pdf".to_string(),
        content_type: "application/pdf".to_string(),
        data: "JVBERi0xLjQK".to_string(),
    }
}

fn full_docs_response() -> DocsResponse {
    DocsResponse {
        documents: vec![full_strictdoc_document()],
        attachments: vec![full_attachment()],
    }
}

/// Verifies: SRS-IF-001
#[test]
fn job_request_uses_use_case_not_model() {
    let props = contract_properties(&openapi(), &["components", "schemas", "JobRequest"]);
    assert!(props.contains("use_case"), "JobRequest must expose `use_case`");
    assert!(!props.contains("model"), "JobRequest must not carry the stale `model` field");
    assert!(
        !props.contains("batch_size"),
        "`batch_size` is not implemented by the DTO and must not be in the contract"
    );
}

/// Verifies: SRS-IF-001
#[test]
fn job_status_response_uses_use_case_not_model() {
    let props = contract_properties(&openapi(), &["components", "schemas", "JobStatusResponse"]);
    assert!(props.contains("use_case"), "JobStatusResponse must expose `use_case`");
    assert!(!props.contains("model"), "JobStatusResponse must not carry the stale `model` field");
}

/// Every DTO the contract defines matches the contract schema: property
/// names, `required` list, JSON types, nullability and closed objects.
/// Verifies: SRS-IF-007
#[test]
fn response_and_request_schemas_match_the_dtos() {
    let doc = openapi();
    macro_rules! schema {
        ($name:literal) => {
            &["components", "schemas", $name]
        };
    }

    assert_schema(&doc, schema!("VersionResponse"), &full_version_response());
    assert_schema(&doc, schema!("JobStatusResponse"), &full_job_status_response());
    assert_schema(&doc, schema!("JobInput"), &full_job_input());
    assert_schema(&doc, schema!("JobRequest"), &full_job_request());
    assert_schema(&doc, schema!("JobError"), &full_job_error());
    assert_schema(&doc, schema!("AsanFinding"), &full_asan_finding());
    assert_schema(&doc, schema!("Profile"), &full_profile());
    assert_schema(&doc, schema!("ToolError"), &full_tool_error());
    assert_schema(&doc, schema!("ErrorResponse"), &full_error_response());
    assert_schema(&doc, schema!("JobAccepted"), &full_job_accepted());
    assert_schema(&doc, schema!("HardwareInfo"), &full_hardware_info());
    assert_schema(&doc, schema!("JobOutput"), &full_job_output());
    assert_schema(&doc, schema!("JobMetrics"), &full_job_metrics());
    assert_schema(&doc, schema!("HealthResponse"), &full_health_response());
    assert_schema(&doc, schema!("DocsResponse"), &full_docs_response());
    assert_schema(&doc, schema!("StrictdocDocument"), &full_strictdoc_document());
    assert_schema(&doc, schema!("Attachment"), &full_attachment());

    // Inline object schemas inside named schemas: the per-subsystem health
    // checks and the error envelope's detail block.
    assert_schema(
        &doc,
        &["components", "schemas", "HealthResponse", "properties", "checks"],
        &full_health_checks(),
    );
    assert_schema(
        &doc,
        &["components", "schemas", "ErrorResponse", "properties", "error"],
        &full_error_response().error,
    );
}

/// The contract uses JSON Schema 2020-12 (`type: [ ..., "null" ]`), never the
/// removed `OpenAPI` 3.0 `nullable` keyword.
/// Verifies: SRS-IF-007
#[test]
fn the_contract_has_no_nullable_keyword() {
    fn walk(node: &Value, path: &str, hits: &mut Vec<String>) {
        match node {
            Value::Object(map) => {
                for (key, value) in map {
                    let child = format!("{path}.{key}");
                    if key == "nullable" {
                        hits.push(child.clone());
                    }
                    walk(value, &child, hits);
                }
            }
            Value::Array(list) => {
                for (index, value) in list.iter().enumerate() {
                    walk(value, &format!("{path}[{index}]"), hits);
                }
            }
            _ => {}
        }
    }
    let doc = openapi();
    let mut hits = Vec::new();
    walk(&doc, "", &mut hits);
    assert!(
        hits.is_empty(),
        "`nullable` is not valid OpenAPI 3.1 (use `type: [..., \"null\"]`): {hits:?}"
    );
}

/// Verifies: SRS-IF-007
#[test]
fn enum_values_match_the_contract() {
    let doc = openapi();
    macro_rules! schema_enum {
        ($schema:literal) => {
            &["components", "schemas", $schema]
        };
    }
    macro_rules! inline_enum {
        ($schema:literal, $property:literal) => {
            &["components", "schemas", $schema, "properties", $property]
        };
    }

    assert_enum(
        &doc,
        schema_enum!("WorkloadType"),
        &[
            WorkloadType::ObjectDetection,
            WorkloadType::ImageClassification,
            WorkloadType::PixelSegmentation,
            WorkloadType::Classification,
            WorkloadType::Regression,
            WorkloadType::TimeSeriesForecasting,
        ],
    );
    assert_enum(
        &doc,
        schema_enum!("Instrumentation"),
        &[
            Instrumentation::None,
            Instrumentation::Asan,
            Instrumentation::Valgrind,
            Instrumentation::Gprof,
            Instrumentation::Coverage,
        ],
    );
    assert_enum(
        &doc,
        schema_enum!("MeasurementMode"),
        &[MeasurementMode::Latency, MeasurementMode::Throughput],
    );
    assert_enum(
        &doc,
        schema_enum!("OutputType"),
        &[
            OutputType::ClassificationLabels,
            OutputType::BoundingBoxes,
            OutputType::SegmentationMasks,
            OutputType::RegressionValues,
            OutputType::TimeseriesPredictions,
        ],
    );
    assert_enum(
        &doc,
        schema_enum!("JobStatusEnum"),
        &[
            JobStatus::Accepted,
            JobStatus::Running,
            JobStatus::Complete,
            JobStatus::TimedOut,
            JobStatus::Failed,
            JobStatus::Cancelled,
        ],
    );
    assert_enum(
        &doc,
        schema_enum!("HealthStatus"),
        &[HealthStatus::Healthy, HealthStatus::Degraded, HealthStatus::Unhealthy],
    );
    assert_enum(
        &doc,
        schema_enum!("HealthCheckValue"),
        &[
            HealthCheckValue::Ok,
            HealthCheckValue::Missing,
            HealthCheckValue::NotConfigured,
            HealthCheckValue::Error,
        ],
    );
    assert_enum(
        &doc,
        inline_enum!("HardwareInfo", "type"),
        &[
            HardwareType::Cpu,
            HardwareType::Gpu,
            HardwareType::Fpga,
            HardwareType::Npu,
            HardwareType::Other,
        ],
    );
    assert_enum(&doc, inline_enum!("JobAccepted", "status"), &[AcceptedStatus::Accepted]);
    assert_enum(
        &doc,
        inline_enum!("JobInput", "encoding"),
        &[InputEncoding::Utf8, InputEncoding::Base64],
    );
}

/// The error codes appear as inline `enum` lists in the contract, not as named
/// schemas: the replied code of a 4xx/5xx (`ErrorResponse.error.code`) and the
/// code a job ends with (`JobError.code`).
///
/// Verifies: SRS-IF-007
#[test]
fn error_code_wire_names_match_the_contract() {
    let doc = openapi();
    assert_enum(
        &doc,
        &["components", "schemas", "ErrorResponse", "properties", "error", "properties", "code"],
        &[
            ErrorCode::ValidationError,
            ErrorCode::NotFound,
            ErrorCode::Timeout,
            ErrorCode::Unauthorized,
            ErrorCode::PayloadTooLarge,
            ErrorCode::QueueFull,
            ErrorCode::DocsUnavailable,
            ErrorCode::InternalError,
        ],
    );
    assert_enum(
        &doc,
        &["components", "schemas", "JobError", "properties", "code"],
        &[
            JobErrorCode::Timeout,
            JobErrorCode::ExecutionError,
            JobErrorCode::InfrastructureError,
            JobErrorCode::Cancelled,
        ],
    );

    // The codes' `as_str` and `Display` must agree with what serde writes.
    for code in [
        ErrorCode::ValidationError,
        ErrorCode::QueueFull,
        ErrorCode::DocsUnavailable,
        ErrorCode::InternalError,
    ] {
        assert_eq!(wire_name(&code), code.as_str());
        assert_eq!(code.to_string(), code.as_str());
    }
    for code in [JobErrorCode::Timeout, JobErrorCode::InfrastructureError] {
        assert_eq!(wire_name(&code), code.as_str());
        assert_eq!(code.to_string(), code.as_str());
    }
}
