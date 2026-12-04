// SPDX-FileCopyrightText: 2026 Ateleris GmbH
// SPDX-License-Identifier: ESA-PL-permissive-2.4

//! JSON Canonicalization Scheme (JCS, RFC 8785) and the `outputs_checksum`
//! of the Job API built on it.
//!
//! The contract defines `JobOutput.outputs_checksum` as the SHA-256 of the
//! canonical JSON of `outputs`. Canonical JSON per RFC 8785:
//! - no whitespace;
//! - object members sorted by their names as UTF-16 code units;
//! - strings escaped as ECMAScript's `JSON.stringify` does;
//! - numbers as IEEE 754 doubles, written as ECMAScript writes a `Number`.
//!
//! Both the Runner, which reports the checksum, and a client, which recomputes
//! it from the received `outputs`, use these functions.

use std::fmt::Write as _;

use serde_json::Value;
use sha2::{Digest, Sha256};

/// The canonical JSON text of `value` (RFC 8785).
pub fn canonical_json(value: &Value) -> String {
    let mut out = String::new();
    write_value(&mut out, value);
    out
}

/// Lower-case hex SHA-256 of the canonical JSON of `outputs`: the contract's
/// `JobOutput.outputs_checksum`.
pub fn outputs_checksum(outputs: &[Value]) -> String {
    let mut out = String::from("[");
    for (i, item) in outputs.iter().enumerate() {
        if i > 0 {
            out.push(',');
        }
        write_value(&mut out, item);
    }
    out.push(']');
    Sha256::digest(out.as_bytes()).iter().fold(String::with_capacity(64), |mut hex, b| {
        let _ = write!(hex, "{b:02x}");
        hex
    })
}

fn write_value(out: &mut String, value: &Value) {
    match value {
        Value::Null => out.push_str("null"),
        Value::Bool(b) => out.push_str(if *b { "true" } else { "false" }),
        Value::Number(n) => {
            // RFC 8785 3.2.2.3: every number is an IEEE 754 double. serde_json
            // keeps every number it parses as u64, i64 or f64; each converts.
            out.push_str(&es_number(n.as_f64().unwrap_or(f64::NAN)));
        }
        Value::String(s) => write_string(out, s),
        Value::Array(items) => {
            out.push('[');
            for (i, item) in items.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                write_value(out, item);
            }
            out.push(']');
        }
        Value::Object(map) => {
            let mut members: Vec<_> = map.iter().collect();
            members.sort_by(|(a, _), (b, _)| a.encode_utf16().cmp(b.encode_utf16()));
            out.push('{');
            for (i, (name, item)) in members.into_iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                write_string(out, name);
                out.push(':');
                write_value(out, item);
            }
            out.push('}');
        }
    }
}

/// RFC 8785 3.2.2.2: `"` and `\` escaped, the control characters below U+0020
/// as `\b`, `\t`, `\n`, `\f`, `\r` or `\u00xx` (lower-case hex); everything
/// else as is.
fn write_string(out: &mut String, s: &str) {
    out.push('"');
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\u{8}' => out.push_str("\\b"),
            '\t' => out.push_str("\\t"),
            '\n' => out.push_str("\\n"),
            '\u{c}' => out.push_str("\\f"),
            '\r' => out.push_str("\\r"),
            c if c < ' ' => {
                let _ = write!(out, "\\u{:04x}", u32::from(c));
            }
            c => out.push(c),
        }
    }
    out.push('"');
}

/// ECMAScript `Number::toString` of a finite double (ECMA-262, as required by
/// RFC 8785 3.2.2.3). Rust's `{:e}` yields the shortest digits that round-trip,
/// the same digits ECMAScript chooses; only the layout differs.
fn es_number(x: f64) -> String {
    if x == 0.0 {
        return "0".to_string(); // also -0
    }
    if !x.is_finite() {
        // serde_json cannot hold NaN or infinity; RFC 8785 rejects them.
        return "null".to_string();
    }
    let (digits, n) = shortest_digits(x.abs());
    let k = i32::try_from(digits.len()).unwrap_or(i32::MAX);

    let mut out = String::new();
    if x < 0.0 {
        out.push('-');
    }
    if k <= n && n <= 21 {
        out.push_str(&digits);
        out.extend(std::iter::repeat_n('0', usize::try_from(n - k).unwrap_or(0)));
    } else if 0 < n && n <= 21 {
        let (int, frac) = digits.split_at(usize::try_from(n).unwrap_or(0));
        out.push_str(int);
        out.push('.');
        out.push_str(frac);
    } else if -6 < n && n <= 0 {
        out.push_str("0.");
        out.extend(std::iter::repeat_n('0', usize::try_from(-n).unwrap_or(0)));
        out.push_str(&digits);
    } else {
        let (first, rest) = digits.split_at(1);
        out.push_str(first);
        if !rest.is_empty() {
            out.push('.');
            out.push_str(rest);
        }
        let e = n - 1;
        let _ = write!(out, "e{}{}", if e < 0 { '-' } else { '+' }, e.abs());
    }
    out
}

/// The digits `d1 d2 ... dk` and the exponent `n` with `x = 0.d1 d2 ... dk * 10^n`,
/// for a positive finite `x`, as ECMA-262 `Number::toString` chooses them:
/// as few digits as round-trip, and of two candidates equally close to `x`
/// the even one.
fn shortest_digits(x: f64) -> (String, i32) {
    let (digits, n) = split_sci(&format!("{x:e}"));
    // Rust also picks the candidate closest to x, but breaks an exact tie
    // differently. A tie means x is exactly the midpoint `digits[..k] + "5"`:
    // compare with the exact decimal expansion of x (at most 767 digits).
    let (exact, exact_n) = split_sci(&format!("{x:.800e}"));
    let exact = exact.trim_end_matches('0');
    if exact_n == n && exact.len() == digits.len() + 1 && exact.ends_with('5') {
        let low = &exact[..digits.len()];
        let low_is_even = low.bytes().last().is_some_and(|d| (d - b'0').is_multiple_of(2));
        return if low_is_even { normalize(low, n) } else { increment(low, n) };
    }
    (digits, n)
}

/// Digits without the point, and `n`, from Rust's `{:e}` text `d.ddde±x`.
fn split_sci(sci: &str) -> (String, i32) {
    let (mantissa, exp) = sci.split_once('e').unwrap_or((sci, "0"));
    let digits = mantissa.chars().filter(char::is_ascii_digit).collect();
    (digits, exp.parse::<i32>().unwrap_or(0) + 1)
}

/// `digits + 1` in the last place, keeping `x = 0.digits * 10^n`.
fn increment(digits: &str, n: i32) -> (String, i32) {
    let mut bytes = digits.as_bytes().to_vec();
    for d in bytes.iter_mut().rev() {
        if *d == b'9' {
            *d = b'0';
        } else {
            *d += 1;
            return normalize(&String::from_utf8_lossy(&bytes), n);
        }
    }
    // All nines: 0.99..9 + one unit = 0.1 * 10^(n + 1).
    ("1".to_string(), n + 1)
}

/// Drop trailing zeros; they do not change `x = 0.digits * 10^n`.
fn normalize(digits: &str, n: i32) -> (String, i32) {
    let trimmed = digits.trim_end_matches('0');
    if trimmed.is_empty() { ("0".to_string(), n) } else { (trimmed.to_string(), n) }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// RFC 8785 Appendix B: IEEE 754 bit patterns and their canonical text.
    /// Verifies: SRS-REL-004
    #[test]
    fn numbers_match_rfc_8785_appendix_b() {
        let cases: [(u64, &str); 24] = [
            (0x0000_0000_0000_0000, "0"),
            (0x8000_0000_0000_0000, "0"),
            (0x0000_0000_0000_0001, "5e-324"),
            (0x8000_0000_0000_0001, "-5e-324"),
            (0x7fef_ffff_ffff_ffff, "1.7976931348623157e+308"),
            (0xffef_ffff_ffff_ffff, "-1.7976931348623157e+308"),
            (0x4340_0000_0000_0000, "9007199254740992"),
            (0xc340_0000_0000_0000, "-9007199254740992"),
            (0x4430_0000_0000_0000, "295147905179352830000"),
            (0x44b5_2d02_c7e1_4af5, "9.999999999999997e+22"),
            (0x44b5_2d02_c7e1_4af6, "1e+23"),
            (0x44b5_2d02_c7e1_4af7, "1.0000000000000001e+23"),
            (0x444b_1ae4_d6e2_ef4e, "999999999999999700000"),
            (0x444b_1ae4_d6e2_ef4f, "999999999999999900000"),
            (0x444b_1ae4_d6e2_ef50, "1e+21"),
            (0x3eb0_c6f7_a0b5_ed8c, "9.999999999999997e-7"),
            (0x3eb0_c6f7_a0b5_ed8d, "0.000001"),
            (0x41b3_de43_5555_5553, "333333333.3333332"),
            (0x41b3_de43_5555_5554, "333333333.33333325"),
            (0x41b3_de43_5555_5555, "333333333.3333333"),
            (0x41b3_de43_5555_5556, "333333333.3333334"),
            (0x41b3_de43_5555_5557, "333333333.33333343"),
            (0xbecb_f647_612f_3696, "-0.0000033333333333333333"),
            (0x4314_3ff3_c1cb_0959, "1424953923781206.2"),
        ];
        for (bits, expected) in cases {
            assert_eq!(es_number(f64::from_bits(bits)), expected, "{bits:#018x}");
        }
    }

    /// Exact ties between two shortest candidates go to the even digit, as in
    /// ECMAScript (1424953923781206.25 lies midway between ...6.2 and ...6.3).
    /// Verifies: SRS-REL-004
    #[test]
    fn ties_go_to_the_even_digit() {
        assert_eq!(es_number(1_424_953_923_781_206.0 + 0.25), "1424953923781206.2");
        assert_eq!(es_number(1_424_953_923_781_206.0 + 0.75), "1424953923781206.8");
        assert_eq!(es_number(0.5), "0.5");
        assert_eq!(es_number(2.5e-7), "2.5e-7");
    }

    /// Every canonical number parses back to the same double, and uses no more
    /// digits than Rust's shortest round-trip form. 20,000 pseudo-random bit
    /// patterns across the whole range.
    /// Verifies: SRS-REL-004
    #[test]
    fn numbers_round_trip() {
        let mut state: u64 = 0x2545_f491_4f6c_dd1d;
        for _ in 0..20_000 {
            // xorshift64
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            let x = f64::from_bits(state);
            if !x.is_finite() {
                continue;
            }
            let text = es_number(x);
            let back: f64 = text.parse().unwrap_or_else(|e| panic!("{text}: {e}"));
            assert_eq!(back.to_bits(), if x == 0.0 { 0 } else { x.to_bits() }, "{x:e} -> {text}");
            let rust_digits = split_sci(&format!("{x:e}")).0.len();
            assert_eq!(shortest_digits(x.abs()).0.len(), rust_digits, "{x:e} -> {text}");
        }
    }

    /// RFC 8785 3.2.3: the worked example of the specification.
    /// Verifies: SRS-REL-004
    #[test]
    fn rfc_8785_example_is_canonicalized() {
        let input = r#"{
            "numbers": [333333333.33333329, 1E30, 4.50, 2e-3, 0.000000000000000000000000001],
            "string": "\u20ac$\u000F\u000aA'\u0042\u0022\u005c\\\"\/",
            "literals": [null, true, false]
        }"#;
        let value: Value = serde_json::from_str(input).unwrap();
        assert_eq!(
            canonical_json(&value),
            r#"{"literals":[null,true,false],"numbers":[333333333.3333333,1e+30,4.5,0.002,1e-27],"string":"€$\u000f\nA'B\"\\\\\"/"}"#
        );
    }

    /// RFC 8785 3.2.3: member names sort by UTF-16 code units, not by code
    /// points or UTF-8 bytes (the emoji sorts before U+FB33).
    /// Verifies: SRS-REL-004
    #[test]
    fn members_sort_by_utf16_code_units() {
        let input = r#"{
            "\u20ac": "Euro Sign",
            "\r": "Carriage Return",
            "\ufb33": "Hebrew Letter Dalet With Dagesh",
            "1": "One",
            "\ud83d\ude00": "Emoji: Grinning Face",
            "\u0080": "Control",
            "\u00f6": "Latin Small Letter O With Diaeresis"
        }"#;
        let value: Value = serde_json::from_str(input).unwrap();
        let canonical = canonical_json(&value);
        let order: Vec<&str> = [
            "Carriage Return",
            "One",
            "Control",
            "Latin Small Letter O With Diaeresis",
            "Euro Sign",
            "Emoji: Grinning Face",
            "Hebrew Letter Dalet With Dagesh",
        ]
        .into_iter()
        .collect();
        let positions: Vec<usize> = order.iter().map(|v| canonical.find(v).unwrap()).collect();
        assert!(positions.is_sorted(), "{canonical}");
    }

    /// Verifies: SRS-REL-004
    #[test]
    fn checksum_is_sha256_of_the_canonical_array() {
        // SHA-256 of the two bytes "[]".
        assert_eq!(
            outputs_checksum(&[]),
            "4f53cda18c2baa0c0354bb5f9a3ecbe5ed12ab4d8e11ba873c2f11161202b945"
        );
        let a: Vec<Value> = serde_json::from_str(r#"[{"b":1,"a":2.50}]"#).unwrap();
        let b: Vec<Value> = serde_json::from_str(r#"[ { "a" : 2.5 , "b" : 1.0 } ]"#).unwrap();
        assert_eq!(outputs_checksum(&a), outputs_checksum(&b));
        assert_eq!(outputs_checksum(&a).len(), 64);
    }
}
