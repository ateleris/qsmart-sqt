// SPDX-FileCopyrightText: 2026 Ateleris GmbH
// SPDX-License-Identifier: ESA-PL-permissive-2.4

//! The target descriptor of a qualification specification (SRS-FUNC-003).
//!
//! Measurement happens on the Runner; the Orchestrator reads measured values
//! from the `JobMetrics` of the job-status response (SRS-FUNC-005).

use std::{path::PathBuf, time::Duration};

use sqt_types::{InputEncoding, JobInput};

/// Where a target is executed. Only `Local` is used; execution happens on
/// the Runner either way.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Platform {
    /// The default.
    Local,
    /// A named remote platform. Not used by the Orchestrator.
    Remote(String),
}

/// Input of a specification: the inline payload sent in the job request and
/// the origin recorded in the report.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct SpecInput {
    /// The payload carried in `JobRequest.input` (`encoding` and `data`).
    pub wire: JobInput,
    /// Short human-readable origin recorded in the report: the file path as
    /// written in the specification, or `inline text`.
    pub label: String,
}

impl SpecInput {
    /// Size of the input in decoded bytes: the number `max_input_bytes` is
    /// compared against. For `utf8` data it is the string's byte length; for
    /// `base64` data the length after decoding (the loader produces standard
    /// padded base64).
    pub fn byte_len(&self) -> u64 {
        match self.wire.encoding {
            InputEncoding::Utf8 => self.wire.data.len() as u64,
            InputEncoding::Base64 => {
                let data = &self.wire.data;
                let padding = data.bytes().rev().take_while(|&b| b == b'=').count() as u64;
                (data.len() as u64).div_ceil(4).saturating_mul(3).saturating_sub(padding)
            }
        }
    }
}

/// What a specification runs and with which limits.
#[derive(Debug, Clone)]
pub struct Target {
    /// Execution platform; always [`Platform::Local`].
    pub platform: Platform,
    /// Inline input of the specification, sent with the job request.
    pub input: Option<SpecInput>,
    /// Working directory; not used by the Orchestrator.
    pub working_dir: PathBuf,
    /// Upper bound for the job, from the specification or the configured
    /// default.
    pub timeout: Duration,
}

impl Default for Target {
    fn default() -> Self {
        Self {
            platform: Platform::Local,
            input: None,
            working_dir: PathBuf::from("."),
            timeout: Duration::from_secs(30),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The decoded size of an inline input is what `max_input_bytes` bounds:
    /// the bytes of `utf8` text and the decoded bytes of base64 data, not its
    /// encoded length.
    /// Verifies: SRS-RES-003
    #[test]
    fn spec_input_byte_len_counts_decoded_bytes() {
        let utf8 = SpecInput {
            wire: JobInput { encoding: InputEncoding::Utf8, data: "héllo".into() },
            label: "inline text".into(),
        };
        assert_eq!(utf8.byte_len(), 6, "UTF-8 bytes, not characters");
        let base64 = SpecInput {
            wire: JobInput { encoding: InputEncoding::Base64, data: "AAEC/w==".into() },
            label: "data.bin".into(),
        };
        assert_eq!(base64.byte_len(), 4);
        let padded = SpecInput {
            wire: JobInput { encoding: InputEncoding::Base64, data: "MTIzNDU2Nzg=".into() },
            label: "data.bin".into(),
        };
        assert_eq!(padded.byte_len(), 8);
    }

    /// Verifies: SRS-PERF-004
    #[test]
    fn target_default_has_30s_timeout() {
        let target = Target::default();
        assert_eq!(target.timeout, Duration::from_secs(30));
    }

    /// Verifies: SRS-FUNC-003
    #[test]
    fn target_default_uses_local_platform() {
        let target = Target::default();
        assert_eq!(target.platform, Platform::Local);
    }
}
