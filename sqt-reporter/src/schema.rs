// SPDX-FileCopyrightText: 2026 Ateleris GmbH
// SPDX-License-Identifier: ESA-PL-permissive-2.4

//! Self-describing JSON Schemas (draft 2020-12) for the Reporter configuration
//! (`sqt-reporter.yaml`), the test specification format (`*.sqt.yaml`), the
//! declared API profile (SRS-FUNC-021) and the workload format
//! (SRS-FUNC-022), generated from the Rust types the loaders deserialise
//! (SRS-FUNC-013).
//!
//! The committed copies under `schemas/` are compared against this output by
//! the test suite; `sqt schema <config|spec|api-profile|workload>` prints them.

use schemars::JsonSchema;
use schemars::generate::SchemaSettings;
use serde_json::{Value, json};
use sqt_types::{Instrumentation, MeasurementMode};

use crate::api_profile::ApiProfile;
use crate::config::SqtConfig;
use crate::constraint::{METRICS, MetricKind, OP_NAMES};
use crate::specs::loader::{ML_SPACE_PROFILE, RawTestSpec};
use crate::workloads::RawWorkload;

/// The JSON Schema of `sqt-reporter.yaml`.
///
/// # Panics
///
/// Panics if the generated schema does not have the expected structure, an
/// internal consistency check.
pub fn config_schema() -> Value {
    let mut schema = root_schema::<SqtConfig>();
    schema["title"] = json!("SQT Reporter configuration");
    // Optional settings have no default value; do not suggest `null`.
    for field in ["token_env", "ca_cert"] {
        remove_null_default(pointer(
            &mut schema,
            &format!("/$defs/RunnerConfig/properties/{field}"),
        ));
    }
    remove_null_default(pointer(&mut schema, "/properties/api_profile"));
    schema
}

/// The JSON Schema of a declared API profile (SRS-FUNC-021).
///
/// # Panics
///
/// Panics if the generated schema does not have the expected structure, an
/// internal consistency check.
pub fn api_profile_schema() -> Value {
    let mut schema = root_schema::<ApiProfile>();
    schema["title"] = json!("SQT API profile");
    remove_null_default(pointer(&mut schema, "/$defs/ApiElement/properties/description"));
    schema
}

/// The JSON Schema of a `*.sqt.yaml` test specification.
///
/// # Panics
///
/// Panics if the generated schema does not have the expected structure, an
/// internal consistency check.
pub fn spec_schema() -> Value {
    let mut schema = root_schema::<RawTestSpec>();
    schema["title"] = json!("SQT test specification");

    // Rename the internal raw types to the names an author sees.
    rename_definition(&mut schema, "RawConstraint", "Constraint");
    rename_definition(&mut schema, "RawValue", "ConstraintValue");
    rename_definition(&mut schema, "RawInput", "Input");
    pointer(&mut schema, "/properties/constraints/items")["$ref"] = json!("#/$defs/Constraint");
    pointer(&mut schema, "/$defs/Constraint/properties/value")["$ref"] =
        json!("#/$defs/ConstraintValue");
    pointer(&mut schema, "/properties/input/anyOf/0")["$ref"] = json!("#/$defs/Input");

    let properties =
        pointer(&mut schema, "/properties").as_object_mut().expect("properties object");
    for property in properties.values_mut() {
        remove_null_default(property);
    }

    // `use_case`: exactly the ML Space Profile workload types; null is refused
    // by the loader. Omission is allowed (fan-out).
    let use_case = &mut properties["use_case"];
    use_case["type"] = json!("string");
    use_case["enum"] = json!(ML_SPACE_PROFILE.iter().map(enum_name).collect::<Vec<String>>());

    // `mode`: latency (default) or throughput.
    let modes: Vec<String> =
        [MeasurementMode::Latency, MeasurementMode::Throughput].iter().map(enum_name).collect();
    let mode = &mut properties["mode"];
    mode["type"] = json!("string");
    mode["enum"] = json!(modes);
    mode["default"] = json!("latency");

    // Loader defaults for the optional measurement fields.
    properties["repetitions"]["default"] = json!(1);
    properties["warmup_repetitions"]["default"] = json!(0);

    // `instrumentation`: tooling instrumentations only; `none` is the primary
    // job, which always runs, and is refused by the loader.
    let instrumentations: Vec<String> = [
        Instrumentation::Valgrind,
        Instrumentation::Asan,
        Instrumentation::Gprof,
        Instrumentation::Coverage,
    ]
    .iter()
    .map(enum_name)
    .collect();
    properties["instrumentation"]["items"] = json!({
        "type": "string",
        "enum": instrumentations,
    });

    let constraints = pointer(&mut schema, "/$defs/Constraint/properties");
    constraints["metric"] = metric_schema();
    constraints["operator"]["enum"] = json!(OP_NAMES);
    pointer(&mut schema, "/$defs/Constraint")["allOf"] = json!([{
        "if": {
            "properties": {"metric": {"const": "output.result_consistent"}},
            "required": ["metric"],
        },
        "then": {
            "properties": {
                "operator": {"enum": ["eq", "ne"]},
                "value": {"type": "boolean"},
            },
        },
        "else": {
            "properties": {"value": {"not": {"type": "boolean"}}},
        },
    }]);

    schema
}

/// The JSON Schema of a workload file (`workloads.extra`, SRS-FUNC-022).
///
/// # Panics
///
/// Panics if the generated schema does not have the expected structure, an
/// internal consistency check.
pub fn workload_schema() -> Value {
    let mut schema = root_schema::<RawWorkload>();
    schema["title"] = json!("SQT workload");

    rename_definition(&mut schema, "RawConstraint", "Constraint");
    rename_definition(&mut schema, "RawValue", "ConstraintValue");
    rename_definition(&mut schema, "RawInput", "Input");
    pointer(&mut schema, "/properties/constraints/items")["$ref"] = json!("#/$defs/Constraint");
    pointer(&mut schema, "/$defs/Constraint/properties/value")["$ref"] =
        json!("#/$defs/ConstraintValue");
    pointer(&mut schema, "/properties/input/anyOf/0")["$ref"] = json!("#/$defs/Input");

    let properties =
        pointer(&mut schema, "/properties").as_object_mut().expect("properties object");
    for property in properties.values_mut() {
        remove_null_default(property);
    }

    let use_case = &mut properties["use_case"];
    use_case["type"] = json!("string");
    use_case["enum"] = json!(ML_SPACE_PROFILE.iter().map(enum_name).collect::<Vec<String>>());

    let modes: Vec<String> =
        [MeasurementMode::Latency, MeasurementMode::Throughput].iter().map(enum_name).collect();
    let mode = &mut properties["mode"];
    mode["type"] = json!("string");
    mode["enum"] = json!(modes);
    mode["default"] = json!("latency");

    properties["repetitions"]["default"] = json!(1);
    properties["warmup_repetitions"]["default"] = json!(0);

    let constraints = pointer(&mut schema, "/$defs/Constraint/properties");
    constraints["metric"] = metric_schema();
    constraints["operator"]["enum"] = json!(OP_NAMES);
    pointer(&mut schema, "/$defs/Constraint")["allOf"] = json!([{
        "if": {
            "properties": {"metric": {"const": "output.result_consistent"}},
            "required": ["metric"],
        },
        "then": {
            "properties": {
                "operator": {"enum": ["eq", "ne"]},
                "value": {"type": "boolean"},
            },
        },
        "else": {
            "properties": {"value": {"not": {"type": "boolean"}}},
        },
    }]);

    schema
}

/// The workload schema serialised the way the committed file stores it.
///
/// # Panics
///
/// Panics if the generated schema does not have the expected structure, an
/// internal consistency check.
pub fn workload_schema_json() -> String {
    pretty(&workload_schema())
}

/// The config schema serialised the way the committed file stores it.
///
/// # Panics
///
/// Panics if the generated schema does not have the expected structure, an
/// internal consistency check.
pub fn config_schema_json() -> String {
    pretty(&config_schema())
}

/// The spec schema serialised the way the committed file stores it.
///
/// # Panics
///
/// Panics if the generated schema does not have the expected structure, an
/// internal consistency check.
pub fn spec_schema_json() -> String {
    pretty(&spec_schema())
}

/// The API profile schema serialised the way the committed file stores it.
///
/// # Panics
///
/// Panics if the generated schema does not have the expected structure, an
/// internal consistency check.
pub fn api_profile_schema_json() -> String {
    pretty(&api_profile_schema())
}

fn root_schema<T: JsonSchema>() -> Value {
    SchemaSettings::draft2020_12().into_generator().into_root_schema_for::<T>().to_value()
}

fn pretty(value: &Value) -> String {
    let mut text = serde_json::to_string_pretty(value).expect("schemas serialise");
    text.push('\n');
    text
}

/// Mutable access to a JSON pointer of the generated schema.
fn pointer<'a>(value: &'a mut Value, pointer: &str) -> &'a mut Value {
    value.pointer_mut(pointer).unwrap_or_else(|| panic!("generated schema lacks {pointer}"))
}

fn remove_null_default(property: &mut Value) {
    if let Some(object) = property.as_object_mut()
        && object.get("default") == Some(&Value::Null)
    {
        object.remove("default");
    }
}

fn rename_definition(schema: &mut Value, from: &str, to: &str) {
    let defs = pointer(schema, "/$defs").as_object_mut().expect("$defs object");
    if let Some(definition) = defs.remove(from) {
        defs.insert(to.to_owned(), definition);
    }
}

/// The metric property: an enum of the closed vocabulary from
/// [`crate::constraint::METRICS`], with the kind, canonical unit and
/// description of each metric alongside it.
fn metric_schema() -> Value {
    let names: Vec<&str> = METRICS.iter().map(|metric| metric.name).collect();
    let described: Vec<Value> = METRICS
        .iter()
        .map(|metric| {
            json!({
                "const": metric.name,
                "description": metric.description,
                "x-kind": match metric.kind {
                    MetricKind::Integer => "integer",
                    MetricKind::Real => "real",
                    MetricKind::Boolean => "boolean",
                },
                "x-unit": metric.unit,
            })
        })
        .collect();
    json!({
        "type": "string",
        "description": "Metric to constrain, by wire name from the closed metric vocabulary. \
                        The threshold value must suit the metric's kind (integer, real or \
                        boolean); the canonical unit and meaning of each metric are listed \
                        under oneOf.",
        "enum": names,
        "oneOf": described,
    })
}

fn enum_name<T: serde::Serialize>(value: &T) -> String {
    serde_json::to_value(value)
        .expect("enum serialises")
        .as_str()
        .expect("wire name is a string")
        .to_owned()
}
