// SPDX-FileCopyrightText: 2026 Ateleris GmbH
// SPDX-License-Identifier: ESA-PL-permissive-2.4

//! Contract drift guard.
//!
//! Fails when `job-api.openapi.yaml` and the Rust DTOs in `sqt-types` disagree
//! on a schema's property names or on the values of a closed enum. The historic
//! break this guards: the contract used `model` where the code (and
//! `ARCHITECTURE.md`) use `use_case`, so a conformant client generated from the
//! `OpenAPI` file could not talk to the runner.
//!
//! Both sides are derived, not written out twice: the contract side is read
//! from the YAML, the DTO side from serialising a fully populated value (every
//! `skip_serializing_if` field non-empty) or every enum variant. Property sets
//! are compared as sets of wire names, so field order in either file is free.

use std::collections::{BTreeSet, HashMap};

use serde::{Serialize, de::DeserializeOwned};
use serde_json::Value;
use sqt_types::{
    AcceptedStatus, ApiError, AsanFinding, ErrorCode, ErrorResponse, HardwareInfo, HardwareType,
    HealthCheckValue, HealthStatus, Instrumentation, JobAccepted, JobError, JobErrorCode,
    JobMetrics, JobOutput, JobRequest, JobStatus, JobStatusResponse, MeasurementMode, Profile,
    VersionResponse, WorkloadType,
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

/// Assert the contract's properties at `path` are exactly what `value`
/// serialises to.
fn assert_properties<T: Serialize>(doc: &Value, path: &[&str], value: &T) {
    let contract = contract_properties(doc, path);
    let dto = dto_properties(value);
    assert_eq!(
        contract,
        dto,
        "{} drifts between the contract and the DTO.\n  only in contract: {:?}\n  only in DTO: {:?}",
        path.join("."),
        contract.difference(&dto).collect::<Vec<_>>(),
        dto.difference(&contract).collect::<Vec<_>>(),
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
        api_version: "2.1".to_string(),
        runner_version: "0.1.0".to_string(),
        target_id: "x86_64-linux".to_string(),
        os: "linux".to_string(),
        toolchain_versions: HashMap::from([("gcc".to_string(), "12.3.0".to_string())]),
        max_concurrent_jobs: Some(1),
    }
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
        output_type: "regression".to_string(),
        result_consistent: true,
        outputs: Some(vec![serde_json::json!(0.5)]),
        outputs_checksum: Some("ab".repeat(32)),
    }
}

fn full_job_error() -> JobError {
    let mut details = sqt_types::ErrorDetails::new();
    details.insert("tool".to_string(), serde_json::json!("valgrind"));
    JobError {
        code: JobErrorCode::ToolError,
        message: "valgrind failed: no leak summary".to_string(),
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
        metrics: JobMetrics::default(),
        output: Some(full_job_output()),
        asan_findings: Some(vec![full_asan_finding()]),
        profile: Some(full_profile()),
    }
}

fn full_job_request() -> JobRequest {
    JobRequest {
        use_case: WorkloadType::Regression,
        input: Some(Value::String("datasets/sample".to_string())),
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

/// Verifies: SRS-IF-007
#[test]
fn response_and_request_properties_match_the_dtos() {
    let doc = openapi();
    macro_rules! props {
        ($schema:literal) => {
            &["components", "schemas", $schema]
        };
    }

    assert_properties(&doc, props!("VersionResponse"), &full_version_response());
    assert_properties(&doc, props!("JobStatusResponse"), &full_job_status_response());
    assert_properties(&doc, props!("JobRequest"), &full_job_request());
    assert_properties(&doc, props!("JobError"), &full_job_error());
    assert_properties(&doc, props!("AsanFinding"), &full_asan_finding());
    assert_properties(&doc, props!("Profile"), &full_profile());
    assert_properties(&doc, props!("ErrorResponse"), &full_error_response());
    assert_properties(&doc, props!("JobAccepted"), &full_job_accepted());
    assert_properties(&doc, props!("HardwareInfo"), &full_hardware_info());
    assert_properties(&doc, props!("JobOutput"), &full_job_output());
    // JobMetrics has no `skip_serializing_if`, so a default value yields every
    // wire name the DTO knows — the authoritative key set.
    assert_properties(&doc, props!("JobMetrics"), &JobMetrics::default());

    // The error envelope is an inline object in the contract, not a named
    // schema, so its detail block is compared by path.
    assert_properties(
        &doc,
        &["components", "schemas", "ErrorResponse", "properties", "error"],
        &full_error_response().error,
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
            ErrorCode::InternalError,
        ],
    );
    assert_enum(
        &doc,
        &["components", "schemas", "JobError", "properties", "code"],
        &[
            JobErrorCode::Timeout,
            JobErrorCode::ExecutionError,
            JobErrorCode::ToolError,
            JobErrorCode::InfrastructureError,
            JobErrorCode::Cancelled,
        ],
    );

    // The codes' `as_str` and `Display` must agree with what serde writes.
    for code in [ErrorCode::ValidationError, ErrorCode::InternalError] {
        assert_eq!(wire_name(&code), code.as_str());
        assert_eq!(code.to_string(), code.as_str());
    }
    for code in [JobErrorCode::Timeout, JobErrorCode::InfrastructureError] {
        assert_eq!(wire_name(&code), code.as_str());
        assert_eq!(code.to_string(), code.as_str());
    }
}
