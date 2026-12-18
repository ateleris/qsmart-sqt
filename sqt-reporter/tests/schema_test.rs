// SPDX-FileCopyrightText: 2026 Ateleris GmbH
// SPDX-License-Identifier: ESA-PL-permissive-2.4

//! The published JSON Schemas are self-describing, agree with the committed
//! copies, validate every example and list the loader's metric vocabulary
//! (SRS-FUNC-013).

use std::path::Path;

use serde_json::Value;
use sqt_reporter::constraint::{Constraint, METRICS, Op};
use sqt_reporter::schema;

fn repo_root() -> &'static Path {
    Path::new(concat!(env!("CARGO_MANIFEST_DIR"), "/.."))
}

fn read_committed(name: &str) -> String {
    let path = repo_root().join("schemas").join(name);
    std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("{}: {e}", path.display()))
}

fn yaml_to_json(path: &Path) -> Value {
    let text = std::fs::read_to_string(path).unwrap_or_else(|e| panic!("{}: {e}", path.display()));
    serde_saphyr::from_str(&text)
        .unwrap_or_else(|e| panic!("{}: invalid YAML: {e}", path.display()))
}

fn validator(schema: &Value) -> jsonschema::Validator {
    jsonschema::validator_for(schema).expect("the generated schema is a valid JSON Schema")
}

fn assert_valid(validator: &jsonschema::Validator, instance: &Value, what: &str) {
    if !validator.is_valid(instance) {
        let errors: Vec<String> = validator
            .iter_errors(instance)
            .map(|e| format!("{e} at {}", e.instance_path()))
            .collect();
        panic!("{what} does not match the schema:\n{}", errors.join("\n"));
    }
}

/// Verifies: SRS-FUNC-013
#[test]
fn committed_schemas_match_the_generated_output() {
    for (name, generated, command) in [
        (
            "sqt-reporter.schema.json",
            schema::config_schema_json(),
            "cargo run -p sqt-reporter -- schema config > schemas/sqt-reporter.schema.json",
        ),
        (
            "sqt-spec.schema.json",
            schema::spec_schema_json(),
            "cargo run -p sqt-reporter -- schema spec > schemas/sqt-spec.schema.json",
        ),
    ] {
        let committed = read_committed(name);
        assert_eq!(
            committed, generated,
            "schemas/{name} is stale; regenerate it with:\n  {command}"
        );
    }
}

/// Verifies: SRS-FUNC-013
#[test]
fn every_example_validates_against_its_schema() {
    let config_schema = schema::config_schema();
    let spec_schema = schema::spec_schema();
    let config_validator = validator(&config_schema);
    let spec_validator = validator(&spec_schema);

    // The reporter configuration example(s).
    let mut configs = 0;
    for entry in std::fs::read_dir(repo_root().join("examples")).unwrap() {
        let path = entry.unwrap().path();
        let file_name = path.file_name().and_then(|n| n.to_str()).unwrap_or_default();
        if path.extension().is_some_and(|e| e == "yaml") && file_name.starts_with("sqt-reporter") {
            configs += 1;
            assert_valid(
                &config_validator,
                &yaml_to_json(&path),
                &format!("{} (config schema)", path.display()),
            );
        }
    }
    assert!(configs >= 1, "no example reporter configuration found");

    // Every test specification example.
    let mut specs = 0;
    for entry in std::fs::read_dir(repo_root().join("examples/specs")).unwrap() {
        let path = entry.unwrap().path();
        if path.extension().is_some_and(|e| e == "yaml") {
            specs += 1;
            assert_valid(
                &spec_validator,
                &yaml_to_json(&path),
                &format!("{} (spec schema)", path.display()),
            );
        }
    }
    assert!(specs >= 1, "no example spec found");
}

/// Verifies: SRS-FUNC-013
#[test]
fn schema_metric_enum_matches_the_constraint_vocabulary() {
    let spec = schema::spec_schema();
    let metric = &spec["$defs"]["Constraint"]["properties"]["metric"];
    let listed: Vec<&str> =
        metric["enum"].as_array().expect("metric enum").iter().filter_map(Value::as_str).collect();
    let expected: Vec<&str> = METRICS.iter().map(|m| m.name).collect();
    assert_eq!(listed, expected, "schema metric enum differs from constraint::METRICS");

    let described: Vec<&str> = metric["oneOf"]
        .as_array()
        .expect("metric oneOf")
        .iter()
        .map(|entry| {
            assert!(
                entry["description"].as_str().is_some_and(|d| !d.is_empty()),
                "metric {} has no description",
                entry["const"]
            );
            assert!(entry["x-kind"].as_str().is_some_and(|k| !k.is_empty()));
            assert!(entry["x-unit"].is_string());
            entry["const"].as_str().expect("const metric name")
        })
        .collect();
    assert_eq!(described, expected);

    // Every listed metric is accepted by Constraint::from_name, under its own
    // wire name.
    for info in METRICS {
        let constraint = Constraint::from_name(info.name, Op::Eq, 1.0)
            .unwrap_or_else(|| panic!("Constraint::from_name rejects {}", info.name));
        assert_eq!(constraint.metric_name(), info.name);
    }
    let mut unique = expected.clone();
    unique.sort_unstable();
    unique.dedup();
    assert_eq!(unique.len(), expected.len(), "duplicate metric names in METRICS");
}

fn assert_described(schema: &Value, path: &str) {
    if let Some(props) = schema.get("properties").and_then(Value::as_object) {
        for (name, property) in props {
            assert!(
                property["description"].as_str().is_some_and(|d| !d.is_empty()),
                "{path}.{name} has no description"
            );
        }
    }
    if let Some(defs) = schema.get("$defs").and_then(Value::as_object) {
        for (name, definition) in defs {
            assert_described(definition, &format!("{path}.{name}"));
        }
    }
}

/// Verifies: SRS-FUNC-013
#[test]
fn schemas_document_descriptions_defaults_units_enums_and_bounds() {
    let config = schema::config_schema();
    let spec = schema::spec_schema();

    // Every property of every object in both schemas carries a description.
    assert_described(&config, "config");
    assert_described(&spec, "spec");

    let runner = &config["$defs"]["RunnerConfig"]["properties"];
    assert_eq!(runner["max_concurrent_jobs"]["default"], 8);
    assert_eq!(runner["max_concurrent_jobs"]["minimum"], 1);
    assert_eq!(runner["retry_max"]["default"], 3);
    assert_eq!(runner["retry_max"]["maximum"], 10);
    assert_eq!(runner["retry_backoff_initial_secs"]["maximum"], 60);
    assert_eq!(runner["request_timeout_secs"]["minimum"], 1);
    assert_eq!(runner["request_timeout_secs"]["maximum"], 600);
    assert_eq!(runner["job_timeout_secs"]["x-unit"], "s");
    assert!(runner["url"]["pattern"].is_string());

    let spec_props = &spec["properties"];
    assert_eq!(spec_props["repetitions"]["default"], 1);
    assert_eq!(spec_props["repetitions"]["minimum"], 1);
    assert_eq!(spec_props["repetitions"]["maximum"], 10000);
    assert_eq!(spec_props["warmup_repetitions"]["default"], 0);
    assert_eq!(spec_props["warmup_repetitions"]["maximum"], 10000);
    assert_eq!(spec_props["timeout_secs"]["minimum"], 1);
    assert_eq!(spec_props["precision_tolerance"]["minimum"], 0);
    assert_eq!(spec_props["mode"]["default"], "latency");
    assert_eq!(spec_props["mode"]["enum"], serde_json::json!(["latency", "throughput"]));
    assert_eq!(
        spec_props["use_case"]["enum"],
        serde_json::json!([
            "object_detection",
            "image_classification",
            "pixel_segmentation",
            "classification",
            "regression",
            "time_series_forecasting"
        ])
    );
    assert_eq!(
        spec_props["instrumentation"]["items"]["enum"],
        serde_json::json!(["valgrind", "asan", "gprof", "coverage"])
    );
    assert_eq!(
        spec["$defs"]["Constraint"]["properties"]["operator"]["enum"],
        serde_json::json!(["lte", "gte", "lt", "gt", "eq", "ne"])
    );
    assert_eq!(spec_props["constraints"]["minItems"], 1);
}

/// Verifies: SRS-FUNC-013
#[test]
fn schema_rejects_inputs_the_loader_rejects() {
    let spec_validator = validator(&schema::spec_schema());
    let config_validator = validator(&schema::config_schema());

    let base_spec = serde_json::json!({
        "requirement_uid": "REQ-X",
        "use_case": "regression",
        "constraints": [
            {"metric": "return_code", "operator": "eq", "value": 0}
        ]
    });
    assert_valid(&spec_validator, &base_spec, "minimal spec");

    // Contract 3.0 inline input: `{ file }` or `{ text }`.
    for input in [serde_json::json!({"text": "sample\n"}), serde_json::json!({"file": "data.bin"})]
    {
        let mut with_input = base_spec.clone();
        with_input["input"] = input;
        assert_valid(&spec_validator, &with_input, "inline input");
    }

    let mut invalid_specs: Vec<(&str, Value)> = Vec::new();
    for (what, input) in [
        ("plain string input", serde_json::json!("data.bin")),
        ("unknown input key", serde_json::json!({"path": "data.bin"})),
        ("both input keys", serde_json::json!({"file": "a", "text": "b"})),
        ("non-string input file", serde_json::json!({"file": 1})),
    ] {
        let mut bad_input = base_spec.clone();
        bad_input["input"] = input;
        invalid_specs.push((what, bad_input));
    }
    let mut repetitions_zero = base_spec.clone();
    repetitions_zero["repetitions"] = serde_json::json!(0);
    invalid_specs.push(("repetitions 0", repetitions_zero));

    let mut unknown_key = base_spec.clone();
    unknown_key["use-case"] = serde_json::json!("regression");
    invalid_specs.push(("unknown key", unknown_key));

    let mut unknown_metric = base_spec.clone();
    unknown_metric["constraints"][0]["metric"] = serde_json::json!("cpu.made_up");
    invalid_specs.push(("unknown metric", unknown_metric));

    let mut no_constraints = base_spec.clone();
    no_constraints["constraints"] = serde_json::json!([]);
    invalid_specs.push(("empty constraints", no_constraints));

    let mut instrumentation_none = base_spec.clone();
    instrumentation_none["instrumentation"] = serde_json::json!(["none"]);
    invalid_specs.push(("instrumentation none", instrumentation_none));

    let mut boolean_metric_bad_operator = base_spec.clone();
    boolean_metric_bad_operator["constraints"][0] = serde_json::json!({
        "metric": "output.result_consistent", "operator": "gte", "value": true
    });
    invalid_specs.push(("boolean metric with gte", boolean_metric_bad_operator));

    let mut boolean_metric_number = base_spec.clone();
    boolean_metric_number["constraints"][0] = serde_json::json!({
        "metric": "output.result_consistent", "operator": "eq", "value": 1
    });
    invalid_specs.push(("boolean metric with number", boolean_metric_number));

    let mut numeric_metric_boolean = base_spec.clone();
    numeric_metric_boolean["constraints"][0] = serde_json::json!({
        "metric": "return_code", "operator": "eq", "value": true
    });
    invalid_specs.push(("numeric metric with boolean", numeric_metric_boolean));

    let mut negative_tolerance = base_spec.clone();
    negative_tolerance["precision_reference"] = serde_json::json!([1.0]);
    negative_tolerance["precision_tolerance"] = serde_json::json!(-0.1);
    invalid_specs.push(("negative precision_tolerance", negative_tolerance));

    for (what, instance) in &invalid_specs {
        assert!(!spec_validator.is_valid(instance), "spec schema accepted {what}");
    }

    let base_config = serde_json::json!({
        "project": {"name": "P", "version": "1"},
        "test_specs": {"files": ["./spec.sqt.yaml"]},
        "runner": {"url": "https://runner.example"},
        "report": {"output_dir": "./reports"}
    });
    assert_valid(&config_validator, &base_config, "minimal config");

    let mut retry_too_high = base_config.clone();
    retry_too_high["runner"]["retry_max"] = serde_json::json!(11);
    assert!(!config_validator.is_valid(&retry_too_high), "config accepted retry_max 11");

    let mut bad_url = base_config.clone();
    bad_url["runner"]["url"] = serde_json::json!("ftp://runner.example");
    assert!(!config_validator.is_valid(&bad_url), "config accepted ftp:// URL");

    let mut empty_files = base_config.clone();
    empty_files["test_specs"]["files"] = serde_json::json!([]);
    assert!(!config_validator.is_valid(&empty_files), "config accepted empty file list");

    let mut unknown_field = base_config.clone();
    unknown_field["runner"]["retires"] = serde_json::json!(3);
    assert!(!config_validator.is_valid(&unknown_field), "config accepted an unknown key");
}
