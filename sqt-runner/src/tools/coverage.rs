// SPDX-FileCopyrightText: 2026 Ateleris GmbH
// SPDX-License-Identifier: ESA-PL-permissive-2.4

//! `coverage.*`: line, function and branch coverage of a gcov-instrumented
//! binary, via lcov.

use std::path::Path;
use std::time::Duration;

use anyhow::{Context, Result, bail};

use crate::docker::{self, DockerRun, Mount};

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
/// Only the job workspace is mounted writable (#145). In build mode the binary
/// is built into the workspace, so that is where gcov writes the `.gcda` files
/// of the runs and where lcov writes `coverage.info`; the source directory is
/// read-only.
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

    // The job workspace is the only writable mount: lcov writes the tracefile
    // into it, and in build mode it holds the binary and its gcov data. Every
    // host directory is read-only, and a path mounted once stays mounted once.
    let volumes = mounts(binary_dir, source_dir, workspace);

    // Step 1: capture coverage data
    let spec = DockerRun {
        image: image.to_string(),
        command: command(binary_dir, &lcov_output),
        volumes,
        working_dir: Some(binary_dir.display().to_string()),
        timeout,
        env: vec![],
        ulimit_nofile: None,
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

/// The mounts of the lcov container: the job workspace, writable — it holds the
/// tracefile, and in build mode the binary and its gcov data — and the binary
/// and source directories read-only when they are other host directories
/// (#145). Each path is mounted at most once.
fn mounts(binary_dir: &Path, source_dir: Option<&Path>, workspace: &Path) -> Vec<Mount> {
    let mut volumes = vec![Mount::writable(workspace)];
    if binary_dir != workspace {
        volumes.push(Mount::read_only(binary_dir));
    }
    if let Some(dir) = source_dir
        && dir != workspace
        && dir != binary_dir
    {
        volumes.push(Mount::read_only(dir));
    }
    volumes
}

/// The `lcov` invocation: capture the coverage data of the first path into the
/// second, then summarise that tracefile.
///
/// The paths are passed as positional parameters of `sh -c` (`$1`, `$2`), not
/// interpolated into the script, so no path — a directory named with a space,
/// a `$(…)` or a `;` included — can be read as shell syntax (#145).
fn command(dir: &Path, output: &Path) -> Vec<String> {
    vec![
        "sh".to_string(),
        "-c".to_string(),
        LCOV_SCRIPT.to_string(),
        "sqt-lcov".to_string(),
        dir.display().to_string(),
        output.display().to_string(),
    ]
}

/// The shell script [`command`] runs: `$1` is the directory to capture, `$2`
/// the output tracefile. Branch data is collected only on request (lcov 1.x
/// key; lcov 2 still accepts it). Constant — it holds no path.
const LCOV_SCRIPT: &str = "lcov --rc lcov_branch_coverage=1 --capture --directory \"$1\" \
     --output-file \"$2\" --quiet 2>&1 && lcov --rc lcov_branch_coverage=1 --summary \"$2\" 2>&1";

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

    // --- No path is ever interpolated into the shell command (#145) ----------

    /// The script is a constant and the paths travel as positional
    /// parameters, so no character of a path can be read as shell syntax.
    /// Verifies: SRS-INST-001
    #[test]
    fn the_lcov_script_holds_no_path() {
        let dir = Path::new("/var/sqt/workspace/job-1");
        let out = dir.join("coverage.info");
        let cmd = command(dir, &out);
        assert_eq!(cmd[0..4], ["sh", "-c", LCOV_SCRIPT, "sqt-lcov"]);
        assert_eq!(cmd[4], dir.display().to_string(), "the directory is $1");
        assert_eq!(cmd[5], out.display().to_string(), "the output file is $2");
        assert!(LCOV_SCRIPT.contains("\"$1\"") && LCOV_SCRIPT.contains("\"$2\""));
        assert!(!LCOV_SCRIPT.contains("job-1"), "a path reached the script: {LCOV_SCRIPT}");
        assert!(!LCOV_SCRIPT.contains("coverage.info"), "{LCOV_SCRIPT}");
    }

    /// A directory whose name holds a command substitution, a `;` and a space
    /// reaches a stub `lcov` verbatim and runs nothing (#145).
    /// Verifies: SRS-INST-001
    #[test]
    fn the_lcov_command_passes_awkward_paths_through_untouched() {
        use std::os::unix::fs::PermissionsExt as _;

        let root = tempfile::tempdir().unwrap();
        let stub_dir = root.path().join("stub");
        std::fs::create_dir(&stub_dir).unwrap();
        let stub = stub_dir.join("lcov");
        std::fs::write(&stub, "#!/bin/sh\nprintf '%s\\n' \"$@\"\n").unwrap();
        std::fs::set_permissions(&stub, std::fs::Permissions::from_mode(0o755)).unwrap();

        let awkward = root.path().join("job; $(touch pwned) one");
        std::fs::create_dir(&awkward).unwrap();
        let output = awkward.join("coverage.info");

        let cmd = command(&awkward, &output);
        let ran = std::process::Command::new("/bin/sh")
            .args(&cmd[1..])
            .env("PATH", stub_dir.as_os_str())
            .output()
            .unwrap();
        assert!(ran.status.success(), "{}", String::from_utf8_lossy(&ran.stderr));
        let seen = String::from_utf8_lossy(&ran.stdout);
        assert!(
            seen.lines().any(|l| l == awkward.display().to_string()),
            "the directory reached lcov verbatim: {seen}"
        );
        assert!(
            seen.lines().any(|l| l == output.display().to_string()),
            "the output file reached lcov verbatim: {seen}"
        );
        assert!(!Path::new("pwned").exists(), "the name was executed as shell syntax");
    }

    /// Only the job workspace is writable; the source directory is read-only
    /// and mounted once, also when the binary is built into the workspace.
    /// Verifies: SRS-RES-001
    #[test]
    fn the_coverage_mounts_are_read_only_except_the_workspace() {
        let ws = Path::new("/var/sqt/workspace/job-1");
        let src = Path::new("/home/sqt/src");
        let built = mounts(Path::new("/var/sqt/workspace/job-1"), Some(src), ws);
        assert_eq!(
            built,
            [Mount::writable(ws), Mount::read_only(src)],
            "the workspace is mounted once, writable"
        );
        let prebuilt = mounts(Path::new("/opt/sqt/bin"), Some(src), ws);
        assert_eq!(
            prebuilt,
            [
                Mount::writable(ws),
                Mount::read_only(Path::new("/opt/sqt/bin")),
                Mount::read_only(src)
            ],
            "only the workspace is writable"
        );
    }
}
