// SPDX-FileCopyrightText: 2026 Ateleris GmbH
// SPDX-License-Identifier: ESA-PL-permissive-2.4

//! Minimal test binary used as a binary-under-test for the dev server and the
//! end-to-end suite.
//!
//! Usage:
//!   sqt-test-binary                 # prints "hello world", exits 0
//!   sqt-test-binary --leak N        # leaks N bytes (for valgrind testing)
//!   sqt-test-binary --exit CODE     # exits with CODE
//!   sqt-test-binary --busy MS       # busy-loops for ~MS milliseconds
//!   sqt-test-binary --read-input    # reads a JSON job input from stdin
//!
//! With `--read-input`, an input of the form
//! `{"workload_type": "<type>", "items": [ ... ]}` makes the binary print a
//! valid output array for that workload type, one entry per item, matching the
//! built-in workloads (`workloads/`): `classification` and
//! `image_classification` `{label, confidence}`, `object_detection`
//! bounding-box arrays, `pixel_segmentation` a base64 PNG mask, `regression` a
//! number and `time_series_forecasting` an array of numbers. Any other input keeps the
//! plain "hello world" output.

use serde_json::{Value, json};

/// The 2x2 mask the `pixel_segmentation` built-in workload expects (base64 PNG).
const MASK_PNG: &str = "iVBORw0KGgoAAAANSUhEUgAAAAIAAAACCAYAAABytg0kAAAAE0lEQVR4nGP4z8AARGAMIv7/BwAw4QX7GntZDwAAAABJRU5ErkJggg==";

/// The valid output array for `workload_type` with `items` input entries.
fn workload_output(workload_type: &str, items: usize) -> Option<Value> {
    let n = items.max(1);
    match workload_type {
        "classification" | "image_classification" => Some(Value::Array(
            (0..n)
                .map(|i| {
                    if i % 2 == 0 {
                        json!({"label": "cat", "confidence": 0.9})
                    } else {
                        json!({"label": "dog", "confidence": 0.8})
                    }
                })
                .collect(),
        )),
        "object_detection" => Some(Value::Array(
            (0..n)
                .map(|_| {
                    json!([{
                        "label": "car",
                        "confidence": 0.9,
                        "x": 1.0,
                        "y": 2.0,
                        "w": 3.0,
                        "h": 4.0
                    }])
                })
                .collect(),
        )),
        "pixel_segmentation" => Some(Value::Array((0..n).map(|_| json!(MASK_PNG)).collect())),
        "regression" => Some(Value::Array(
            (0..n).map(|i| if i % 2 == 0 { json!(1.0) } else { json!(2.5) }).collect(),
        )),
        "time_series_forecasting" => Some(Value::Array(
            (0..n)
                .map(|i| if i % 2 == 0 { json!([0.1, 0.2, 0.3]) } else { json!([0.4, 0.5, 0.6]) })
                .collect(),
        )),
        _ => None,
    }
}

/// The structured output for a JSON job input, or `None` when the input does
/// not name a workload type.
fn output_for_input(input: &str) -> Result<Option<Value>, String> {
    let trimmed = input.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    let Ok(value) = serde_json::from_str::<Value>(trimmed) else {
        return Ok(None);
    };
    let Some(workload_type) = value.get("workload_type").and_then(Value::as_str) else {
        return Ok(None);
    };
    let items = value.get("items").and_then(Value::as_array).map_or(0, Vec::len);
    workload_output(workload_type, items)
        .map(Some)
        .ok_or_else(|| format!("unknown workload_type '{workload_type}'"))
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let mut exit_code: i32 = 0;
    let mut leak_bytes: usize = 0;
    let mut busy_ms: u64 = 0;
    let mut read_input = false;

    let mut i = 1;
    while i < args.len() {
        match args[i].as_str() {
            "--exit" => {
                i += 1;
                exit_code = args[i].parse().expect("--exit requires an integer");
            }
            "--leak" => {
                i += 1;
                leak_bytes = args[i].parse().expect("--leak requires an integer");
            }
            "--busy" => {
                i += 1;
                busy_ms = args[i].parse().expect("--busy requires an integer");
            }
            "--read-input" => read_input = true,
            other => {
                eprintln!("unknown flag: {other}");
                std::process::exit(2);
            }
        }
        i += 1;
    }

    let mut printed_workload_output = false;
    if read_input {
        let mut input = String::new();
        std::io::Read::read_to_string(&mut std::io::stdin(), &mut input).expect("reading stdin");
        match output_for_input(&input) {
            Ok(Some(output)) => {
                println!("{output}");
                printed_workload_output = true;
            }
            Ok(None) => {}
            Err(e) => {
                eprintln!("{e}");
                std::process::exit(2);
            }
        }
    }

    if !printed_workload_output {
        println!("hello world");
    }

    // Optionally leak memory (detectable by valgrind)
    if leak_bytes > 0 {
        let leaked = vec![0u8; leak_bytes].into_boxed_slice();
        std::mem::forget(leaked);
        eprintln!("leaked {leak_bytes} bytes");
    }

    // Optionally burn CPU for a while
    if busy_ms > 0 {
        let start = std::time::Instant::now();
        let duration = std::time::Duration::from_millis(busy_ms);
        while start.elapsed() < duration {
            std::hint::spin_loop();
        }
        eprintln!("busy-looped for {busy_ms}ms");
    }

    std::process::exit(exit_code);
}
