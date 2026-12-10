// SPDX-FileCopyrightText: 2026 Ateleris GmbH
// SPDX-License-Identifier: ESA-PL-permissive-2.4

//! `coverage.*`: line, function and branch coverage of a gcov-instrumented
//! binary, via lcov.

use std::path::Path;
use std::time::Duration;

use anyhow::{Context, Result, bail};

use crate::docker::{self, DockerRun};

/// The coverage figures of one lcov summary.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Coverage {
    /// `coverage.line_pct`.
    pub line_pct: f64,
    /// `coverage.lines_covered`.
    pub lines_covered: i64,
    /// `coverage.lines_total`.
    pub lines_total: i64,
    /// `coverage.function_pct`; `None` when lcov found no function data.
    pub function_pct: Option<f64>,
    /// `coverage.branch_pct`; `None` when lcov found no branch data, e.g.
    /// in a program without branches.
    pub branch_pct: Option<f64>,
}

/// Run lcov to collect the coverage of the binary's runs.
///
/// Expects the binary to have been built with `--coverage` (gcov) and the
/// coverage data files (`.gcda`, `.gcno`) to exist alongside the binary.
/// `source_dir`, the directory of the program's source, is mounted too, so
/// that lcov can read the source it reports on.
///
/// # Errors
///
/// Returns an error, so the metrics are reported as `null` (backlog F-M1,
/// SRS-REL-002), when lcov fails or its summary has no line figure.
pub fn collect(
    image: &str,
    binary: &str,
    source_dir: Option<&Path>,
    workspace: &Path,
    timeout: Duration,
) -> Result<Coverage> {
    let binary_path = Path::new(binary);
    let binary_dir = binary_path.parent().unwrap_or(Path::new("/"));
    let lcov_output = workspace.join("coverage.info");

    // Step 1: capture coverage data
    let spec = DockerRun {
        image: image.to_string(),
        command: vec![
            "sh".to_string(),
            "-c".to_string(),
            // Branch data is collected only on request (lcov 1.x key;
            // lcov 2 still accepts it).
            format!(
                "lcov --rc lcov_branch_coverage=1 --capture --directory {} --output-file {} \
                 --quiet 2>&1 && lcov --rc lcov_branch_coverage=1 --summary {} 2>&1",
                binary_dir.display(),
                lcov_output.display(),
                lcov_output.display(),
            ),
        ],
        volumes: [Some(binary_dir), Some(workspace), source_dir]
            .into_iter()
            .flatten()
            .map(docker::identity_mount)
            .collect(),
        working_dir: Some(binary_dir.display().to_string()),
        timeout,
        env: vec![],
    };

    let output = docker::run_container(&spec).context("coverage: docker execution failed")?;
    let stdout_text = String::from_utf8_lossy(&output.stdout);
    let stderr_text = String::from_utf8_lossy(&output.stderr);
    let combined = format!("{stdout_text}\n{stderr_text}");
    if output.exit_code != 0 {
        bail!("coverage: lcov exited with code {}: {}", output.exit_code, combined.trim());
    }
    parse_summary(&combined)
}

/// The figures of an `lcov --summary` output:
///
/// ```text
///   lines......: 85.5% (171 of 200 lines)
///   functions..: 90.0% (9 of 10 functions)
///   branches...: no data found
/// ```
fn parse_summary(text: &str) -> Result<Coverage> {
    let Some((line_pct, lines_covered, lines_total)) = rate(text, "lines") else {
        bail!("coverage: could not parse line coverage from lcov output");
    };
    Ok(Coverage {
        line_pct,
        lines_covered,
        lines_total,
        function_pct: rate(text, "functions").map(|(pct, ..)| pct),
        branch_pct: rate(text, "branches").map(|(pct, ..)| pct),
    })
}

/// The percentage and the `N of M` counts of the summary line for `what`
/// (`lines`, `functions`, `branches`); `None` when the line is missing or
/// says `no data found`.
fn rate(text: &str, what: &str) -> Option<(f64, i64, i64)> {
    let line = text.lines().map(str::trim).find(|l| {
        l.strip_prefix(what).is_some_and(|rest| rest.starts_with('.') || rest.starts_with(':'))
    })?;
    let value = line.split_once(':')?.1.trim();
    let (pct, counts) = value.split_once('%')?;
    let counts = counts.trim().strip_prefix('(')?;
    let (covered, rest) = counts.split_once(" of ")?;
    let total = rest.split_whitespace().next()?;
    Some((pct.trim().parse().ok()?, covered.trim().parse().ok()?, total.parse().ok()?))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Verifies: SRS-INST-001
    #[test]
    fn the_summary_gives_every_coverage_figure() {
        let text = "Reading tracefile coverage.info\n\
                     Summary coverage rate:\n\
                       lines......: 85.5% (171 of 200 lines)\n\
                       functions..: 90.0% (9 of 10 functions)\n\
                       branches...: 62.5% (5 of 8 branches)\n";
        let coverage = parse_summary(text).unwrap();
        assert_eq!(
            coverage,
            Coverage {
                line_pct: 85.5,
                lines_covered: 171,
                lines_total: 200,
                function_pct: Some(90.0),
                branch_pct: Some(62.5),
            }
        );
    }

    /// Verifies: SRS-INST-001, SRS-REL-002
    #[test]
    fn a_figure_without_data_is_absent_and_no_line_figure_is_an_error() {
        let text = "  lines......: 100.0% (4 of 4 lines)\n  functions..: 100.0% (1 of 1 function)\n  branches...: no data found\n";
        let coverage = parse_summary(text).unwrap();
        assert_eq!(coverage.function_pct, Some(100.0));
        assert_eq!(coverage.branch_pct, None);
        assert!(parse_summary("no coverage here").is_err());
    }
}
