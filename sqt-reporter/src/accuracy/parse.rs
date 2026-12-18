// SPDX-FileCopyrightText: 2026 Ateleris GmbH
// SPDX-License-Identifier: ESA-PL-permissive-2.4

//! Parsing of the per-entry output shapes of contract 3.0 (`output.type`,
//! #53) and of the `reference_outputs` of a specification (#151).
//!
//! Every parser is keyed on the [`OutputType`] and returns the entry index and
//! the expected shape in its error message, so a malformed output or reference
//! fails the `ml.*` constraints with an explanation instead of a silent pass
//! (SRS-REL-002).

use std::io::Cursor;

use base64::Engine as _;
use serde_json::Value;
use sqt_types::OutputType;

/// Expected per-entry shape of `classification_labels`.
pub(crate) const CLASSIFICATION_SHAPE: &str = "{label: string, confidence: number}";
/// Expected per-entry shape of `bounding_boxes`.
pub(crate) const BOUNDING_BOX_SHAPE: &str =
    "{label: string, confidence: number, x: number, y: number, w: number, h: number}";
/// Expected per-entry shape of `segmentation_masks`.
pub(crate) const MASK_SHAPE: &str = "base64-encoded PNG string";
/// Expected per-entry shape of `regression_values`.
pub(crate) const REGRESSION_SHAPE: &str = "number";
/// Expected per-entry shape of `timeseries_predictions`.
pub(crate) const TIMESERIES_SHAPE: &str = "array of numbers";

/// One predicted bounding box (`bounding_boxes` entry).
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct BoundingBox {
    /// Class label of the box.
    pub label: String,
    /// Confidence score; ignored for reference boxes.
    pub confidence: f64,
    /// Left edge in pixels (or model units).
    pub x: f64,
    /// Top edge in pixels (or model units).
    pub y: f64,
    /// Width of the box.
    pub w: f64,
    /// Height of the box.
    pub h: f64,
}

/// One decoded segmentation mask (`segmentation_masks` entry) as RGBA8 pixels.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Mask {
    /// Width in pixels.
    pub width: u32,
    /// Height in pixels.
    pub height: u32,
    /// Row-major pixels, each `[R, G, B, A]`.
    pub pixels: Vec<[u8; 4]>,
}

/// Human-readable JSON kind of a value for error messages.
fn json_kind(value: &Value) -> &'static str {
    match value {
        Value::Null => "null",
        Value::Bool(_) => "a boolean",
        Value::Number(_) => "a number",
        Value::String(_) => "a string",
        Value::Array(_) => "an array",
        Value::Object(_) => "an object",
    }
}

fn finite_number(value: &Value) -> Option<f64> {
    value.as_f64().filter(|v| v.is_finite())
}

fn object<'a>(
    value: &'a Value,
    what: &str,
    index: usize,
    shape: &str,
) -> Result<&'a serde_json::Map<String, Value>, String> {
    value
        .as_object()
        .ok_or_else(|| format!("{what}[{index}] is {}, expected {shape}", json_kind(value)))
}

fn string_field(
    object: &serde_json::Map<String, Value>,
    field: &str,
    what: &str,
    index: usize,
    shape: &str,
) -> Result<String, String> {
    object
        .get(field)
        .and_then(Value::as_str)
        .map(str::to_owned)
        .ok_or_else(|| format!("{what}[{index}] has no string `{field}`, expected {shape}"))
}

fn number_field(
    object: &serde_json::Map<String, Value>,
    field: &str,
    what: &str,
    index: usize,
    shape: &str,
) -> Result<f64, String> {
    object
        .get(field)
        .and_then(finite_number)
        .ok_or_else(|| format!("{what}[{index}] has no finite number `{field}`, expected {shape}"))
}

/// Parse `classification_labels` entries: `{label, confidence}`. In a
/// reference entry `confidence` is ignored and may be omitted.
pub(crate) fn parse_classification(
    entries: &[Value],
    what: &str,
    reference: bool,
) -> Result<Vec<String>, String> {
    entries
        .iter()
        .enumerate()
        .map(|(index, entry)| {
            let object = object(entry, what, index, CLASSIFICATION_SHAPE)?;
            let label = string_field(object, "label", what, index, CLASSIFICATION_SHAPE)?;
            if reference {
                if let Some(confidence) = object.get("confidence")
                    && finite_number(confidence).is_none()
                {
                    return Err(format!(
                        "{what}[{index}] has a non-numeric `confidence`, expected \
                         {CLASSIFICATION_SHAPE}"
                    ));
                }
            } else {
                number_field(object, "confidence", what, index, CLASSIFICATION_SHAPE)?;
            }
            Ok(label)
        })
        .collect()
}

/// Parse `bounding_boxes` entries: each entry is an array of
/// `{label, confidence, x, y, w, h}`. In a reference entry `confidence` is
/// ignored and may be omitted.
pub(crate) fn parse_boxes(
    entries: &[Value],
    what: &str,
    reference: bool,
) -> Result<Vec<Vec<BoundingBox>>, String> {
    entries
        .iter()
        .enumerate()
        .map(|(index, entry)| {
            let boxes = entry.as_array().ok_or_else(|| {
                format!(
                    "{what}[{index}] is {}, expected an array of {BOUNDING_BOX_SHAPE}",
                    json_kind(entry)
                )
            })?;
            boxes
                .iter()
                .enumerate()
                .map(|(box_index, value)| {
                    let context = format!("{what}[{index}][{box_index}]");
                    let object = value.as_object().ok_or_else(|| {
                        format!("{context} is {}, expected {BOUNDING_BOX_SHAPE}", json_kind(value))
                    })?;
                    let label =
                        object.get("label").and_then(Value::as_str).map(str::to_owned).ok_or_else(
                            || {
                                format!(
                                    "{context} has no string `label`, expected {BOUNDING_BOX_SHAPE}"
                                )
                            },
                        )?;
                    let confidence = if reference {
                        object.get("confidence").map_or(Ok(0.0), |v| {
                            finite_number(v).ok_or_else(|| {
                                format!(
                                    "{context} has a non-numeric `confidence`, expected \
                                         {BOUNDING_BOX_SHAPE}"
                                )
                            })
                        })?
                    } else {
                        object.get("confidence").and_then(finite_number).ok_or_else(|| {
                            format!(
                                "{context} has no finite number `confidence`, expected \
                                 {BOUNDING_BOX_SHAPE}"
                            )
                        })?
                    };
                    let coordinate = |field: &str| -> Result<f64, String> {
                        object.get(field).and_then(finite_number).ok_or_else(|| {
                            format!(
                                "{context} has no finite number `{field}`, expected \
                                 {BOUNDING_BOX_SHAPE}"
                            )
                        })
                    };
                    let x = coordinate("x")?;
                    let y = coordinate("y")?;
                    let w = coordinate("w")?;
                    let h = coordinate("h")?;
                    if w < 0.0 || h < 0.0 {
                        return Err(format!(
                            "{context} has a negative width or height (w={w}, h={h}), expected \
                             {BOUNDING_BOX_SHAPE}"
                        ));
                    }
                    Ok(BoundingBox { label, confidence, x, y, w, h })
                })
                .collect()
        })
        .collect()
}

/// Parse `regression_values` entries: one finite number per entry.
pub(crate) fn parse_regression(entries: &[Value], what: &str) -> Result<Vec<f64>, String> {
    entries
        .iter()
        .enumerate()
        .map(|(index, entry)| {
            finite_number(entry).ok_or_else(|| {
                format!("{what}[{index}] is {}, expected {REGRESSION_SHAPE}", json_kind(entry))
            })
        })
        .collect()
}

/// Parse `timeseries_predictions` entries: one array of finite numbers per
/// entry (arrays of arrays on the wire).
pub(crate) fn parse_timeseries(entries: &[Value], what: &str) -> Result<Vec<Vec<f64>>, String> {
    entries
        .iter()
        .enumerate()
        .map(|(index, entry)| {
            let values = entry.as_array().ok_or_else(|| {
                format!("{what}[{index}] is {}, expected {TIMESERIES_SHAPE}", json_kind(entry))
            })?;
            values
                .iter()
                .enumerate()
                .map(|(value_index, value)| {
                    finite_number(value).ok_or_else(|| {
                        format!(
                            "{what}[{index}][{value_index}] is {}, expected a finite number \
                             ({TIMESERIES_SHAPE})",
                            json_kind(value)
                        )
                    })
                })
                .collect()
        })
        .collect()
}

/// Parse `segmentation_masks` entries: a base64-encoded PNG mask per entry.
pub(crate) fn parse_masks(entries: &[Value], what: &str) -> Result<Vec<Mask>, String> {
    entries
        .iter()
        .enumerate()
        .map(|(index, entry)| {
            let encoded = entry.as_str().ok_or_else(|| {
                format!("{what}[{index}] is {}, expected {MASK_SHAPE}", json_kind(entry))
            })?;
            let bytes = base64::engine::general_purpose::STANDARD.decode(encoded).map_err(|e| {
                format!("{what}[{index}] is not valid base64 ({e}), expected {MASK_SHAPE}")
            })?;
            decode_png(&bytes).map_err(|e| format!("{what}[{index}] {e}"))
        })
        .collect()
}

/// Decode a PNG image into RGBA8 pixels.
fn decode_png(bytes: &[u8]) -> Result<Mask, String> {
    let mut decoder = png::Decoder::new(Cursor::new(bytes));
    decoder.set_transformations(png::Transformations::normalize_to_color8());
    let mut reader = decoder.read_info().map_err(|e| format!("is not a valid PNG: {e}"))?;
    let buffer_size = reader
        .output_buffer_size()
        .ok_or_else(|| "PNG dimensions overflow the image buffer".to_owned())?;
    let mut buffer = vec![0u8; buffer_size];
    let info = reader.next_frame(&mut buffer).map_err(|e| format!("is not a valid PNG: {e}"))?;
    if info.bit_depth != png::BitDepth::Eight {
        return Err(format!("is a PNG with unsupported bit depth {:?}", info.bit_depth));
    }
    let width = info.width;
    let height = info.height;
    let pixel_count = usize::try_from(u64::from(width) * u64::from(height))
        .map_err(|_| "PNG dimensions are too large".to_owned())?;
    let expected = match info.color_type {
        png::ColorType::Grayscale => pixel_count,
        png::ColorType::GrayscaleAlpha => pixel_count.saturating_mul(2),
        png::ColorType::Rgb => pixel_count.saturating_mul(3),
        png::ColorType::Rgba => pixel_count.saturating_mul(4),
        png::ColorType::Indexed => {
            return Err("is a PNG whose palette could not be expanded".to_owned());
        }
    };
    let data = &buffer[..info.buffer_size()];
    if data.len() != expected {
        return Err(format!(
            "is a PNG whose pixel data has {} bytes, expected {expected}",
            data.len()
        ));
    }
    let pixels = match info.color_type {
        png::ColorType::Grayscale => data.iter().map(|&g| [g, g, g, 255]).collect(),
        png::ColorType::GrayscaleAlpha => {
            data.chunks_exact(2).map(|p| [p[0], p[0], p[0], p[1]]).collect()
        }
        png::ColorType::Rgb => data.chunks_exact(3).map(|p| [p[0], p[1], p[2], 255]).collect(),
        png::ColorType::Rgba => data.chunks_exact(4).map(|p| [p[0], p[1], p[2], p[3]]).collect(),
        png::ColorType::Indexed => unreachable!("handled above"),
    };
    Ok(Mask { width, height, pixels })
}

/// Validate a job's `outputs` entries against the per-entry shape of the
/// workload's output type and the expected number of entries (one per input
/// entry, the length of the workload's `reference_outputs`). Returns the
/// first entry that does not parse, with its index and expected shape.
///
/// # Errors
///
/// Returns a message naming the entry and the expected shape when an entry
/// does not parse or the entry count differs.
pub fn validate_outputs(
    output_type: OutputType,
    entries: &[Value],
    expected_len: usize,
) -> Result<(), String> {
    if entries.len() != expected_len {
        return Err(format!(
            "outputs has {} entries but the workload's reference_outputs has {}; one entry per \
             input entry is required",
            entries.len(),
            expected_len
        ));
    }
    match output_type {
        OutputType::ClassificationLabels => {
            parse_classification(entries, "outputs", false).map(|_| ())
        }
        OutputType::BoundingBoxes => parse_boxes(entries, "outputs", false).map(|_| ()),
        OutputType::SegmentationMasks => parse_masks(entries, "outputs").map(|_| ()),
        OutputType::RegressionValues => parse_regression(entries, "outputs").map(|_| ()),
        OutputType::TimeseriesPredictions => parse_timeseries(entries, "outputs").map(|_| ()),
    }
}

/// Validate the `reference_outputs` entries of a specification against the
/// per-entry shape of the workload's output type (#151). Returns the first
/// entry that does not parse, with its index and expected shape.
///
/// # Errors
///
/// Returns a message naming the entry and the expected shape when an entry
/// does not parse.
pub fn validate_reference_outputs(
    output_type: OutputType,
    entries: &[Value],
) -> Result<(), String> {
    match output_type {
        OutputType::ClassificationLabels => {
            parse_classification(entries, "reference_outputs", true).map(|_| ())
        }
        OutputType::BoundingBoxes => parse_boxes(entries, "reference_outputs", true).map(|_| ()),
        OutputType::SegmentationMasks => parse_masks(entries, "reference_outputs").map(|_| ()),
        OutputType::RegressionValues => parse_regression(entries, "reference_outputs").map(|_| ()),
        OutputType::TimeseriesPredictions => {
            parse_timeseries(entries, "reference_outputs").map(|_| ())
        }
    }
}
