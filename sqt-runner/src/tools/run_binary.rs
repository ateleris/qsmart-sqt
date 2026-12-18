// SPDX-FileCopyrightText: 2026 Ateleris GmbH
// SPDX-License-Identifier: ESA-PL-permissive-2.4

//! Running the binary under test: exit code, execution time, memory and CPU
//! use, and its standard output.

use std::{path::Path, time::Duration};

use anyhow::{Context, Result};

use crate::config::{BinaryConfig, InputMode};
use crate::executor::BinaryNotRun;

/// Execution metrics produced by running the binary in a container.
pub struct RunBinaryOutput {
    /// Exit code; `None` if the container did not report one.
    pub return_code: Option<i64>,
    /// The binary's own execution time. When GNU time is available inside the
    /// container this is its "Elapsed (wall clock) time"; otherwise it falls
    /// back to the outer `docker run` wall clock.
    pub time_execution_ms: Option<f64>,
    /// Peak resident set size in kilobytes, from GNU time.
    pub memory_peak_rss_kb: Option<f64>,
    /// Average resident set size in kilobytes, from GNU time.
    pub memory_avg_rss_kb: Option<f64>,
    /// CPU use as GNU time reports it ("Percent of CPU"); can exceed 100 % on
    /// several cores. The executor divides it by the core count before
    /// reporting it as `cpu.avg_normalized_pct`.
    pub cpu_pct: Option<f64>,
    /// Harness/Docker overhead = outer `docker run` wall clock − inner elapsed
    /// time. `None` when GNU time was unavailable (no inner measurement to
    /// subtract). Diagnostic only.
    pub docker_overhead_ms: Option<f64>,
    /// The binary's own stdout (its inference output). GNU time writes its
    /// report to stderr, so stdout is the clean workload output (F-H1).
    pub stdout: Vec<u8>,
}
use crate::docker::{self, DockerRun, Mount};

/// Run the binary inside a Docker container and collect execution metrics.
///
/// If GNU time (`/usr/bin/time`) is available in the container, it is used to
/// collect peak RSS and CPU%.  Otherwise, those metrics are returned as `None`
/// and only return code and wall time (measured on the host side) are reported.
///
/// Respects `BinaryConfig` for extra arguments, environment variables, and
/// input delivery mode.
///
/// # Errors
///
/// Returns an error when the container could not run at all, and a
/// [`BinaryNotRun`] — so the job ends `failed` with `EXECUTION_ERROR` instead
/// of reporting the exit code as a measurement — when docker, the container's
/// shell or GNU time could not start the binary under test (#144).
pub fn collect(
    image: &str,
    binary_config: &BinaryConfig,
    input: Option<&str>,
    workspace: &Path,
    timeout: Duration,
) -> Result<RunBinaryOutput> {
    let binary = &binary_config.path;

    // Build the invocation fragment (binary + args + input handling).
    let binary_with_args = binary_invocation(binary_config, input);

    // Use GNU time if available, otherwise fall back to plain execution.
    // The shell snippet checks for /usr/bin/time at runtime so we work with
    // any container image.
    //
    // GNU time writes its `-v` report to stderr; we deliberately do NOT merge
    // it into stdout (no `2>&1`). That keeps the binary's stdout clean so it
    // can be captured as the inference output (F-H1); the time report is
    // parsed out of stderr below.
    let shell_cmd = format!(
        "if [ -x /usr/bin/time ]; then /usr/bin/time -v {binary_with_args}; \
         else {binary_with_args}; fi"
    );
    let command = vec!["sh".to_string(), "-c".to_string(), shell_cmd];

    let binary_path = Path::new(binary);
    let binary_dir = binary_path.parent().unwrap_or(Path::new("/"));

    let volumes = input_volumes(binary, input, workspace);
    let env = container_env(binary_config, input);

    let spec = DockerRun {
        image: image.to_string(),
        command,
        volumes,
        working_dir: Some(binary_dir.display().to_string()),
        timeout,
        env,
        ulimit_nofile: None,
    };

    let output = docker::run_container(&spec).context("run_binary: docker execution failed")?;

    // GNU time's `-v` report is on stderr (alongside any binary stderr); the
    // binary's own inference output is on stdout, captured separately. Parse
    // the time metrics by their distinctive labels out of stderr.
    let report = String::from_utf8_lossy(&output.stderr);

    // Before any figure is read: a run whose binary never started measured
    // nothing (#144). Docker's exit code alone does not say so — the binary
    // under test may exit with any code — so the classification also needs
    // docker's, the shell's or GNU time's own words on stderr.
    if let Some(never_ran) = never_ran(output.exit_code, &report) {
        return Err(BinaryNotRun(format!(
            "the binary '{binary}' never ran: {never_ran} (docker exit {}, stderr: {})",
            output.exit_code,
            stderr_summary(&report)
        ))
        .into());
    }

    let memory_peak_rss = parse_time_field(&report, "Maximum resident set size (kbytes):");
    let cpu_pct = parse_time_field(&report, "Percent of CPU this job got:");

    if memory_peak_rss.is_none() {
        tracing::info!("/usr/bin/time not found in container - peak RSS and CPU% unavailable");
    }

    // The outer wall clock covers the whole `docker run`, including container
    // create/start/teardown. The primary latency metric must reflect the
    // binary's own execution (SRS-FUNC-005), so prefer GNU time's inner
    // "Elapsed (wall clock) time" when present and record the difference as
    // harness/Docker overhead. Without GNU time there is no inner measurement,
    // so fall back to the outer wall clock and report no overhead.
    let outer_wall_ms = output.wall_time.as_secs_f64() * 1000.0;
    let (time_execution_ms, docker_overhead_ms) = if let Some(inner_ms) = parse_elapsed_ms(&report)
    {
        (Some(inner_ms), Some((outer_wall_ms - inner_ms).max(0.0)))
    } else {
        tracing::info!(
            "/usr/bin/time elapsed line unavailable - reporting outer docker wall clock \
                 as time.avg_ms (includes container overhead)"
        );
        (Some(outer_wall_ms), None)
    };

    Ok(RunBinaryOutput {
        return_code: Some(i64::from(output.exit_code)),
        time_execution_ms,
        memory_peak_rss_kb: memory_peak_rss,
        memory_avg_rss_kb: None,
        cpu_pct,
        docker_overhead_ms,
        stdout: output.stdout,
    })
}

/// The bind mounts of a container that runs the binary: the binary's
/// directory belongs to the host and is mounted read-only; the job's
/// workspace is writable, except the directory holding the job's inline input
/// (`<workspace>/input`, #58) which is mounted read-only so the binary cannot
/// change its own input (#145).
pub(crate) fn input_volumes(binary: &str, input: Option<&str>, workspace: &Path) -> Vec<Mount> {
    let binary_path = Path::new(binary);
    let binary_dir = binary_path.parent().unwrap_or(Path::new("/"));
    let mut volumes = vec![Mount::read_only(binary_dir)];
    if let Some(inp) = input {
        let inp_dir = Path::new(inp).parent().unwrap_or(Path::new("/"));
        if inp_dir != binary_dir {
            volumes.push(Mount::read_only(inp_dir));
        }
    }
    // Mount workspace for any output (gmon.out, gcov data, ASan reports,
    // the valgrind XML report).
    volumes.push(Mount::writable(workspace));
    volumes
}

/// The environment of a container that runs the binary: the configured
/// `binary.env`, plus the input path variable for `input_mode: env:VAR`.
pub(crate) fn container_env(config: &BinaryConfig, input: Option<&str>) -> Vec<(String, String)> {
    let mut env: Vec<(String, String)> =
        config.env.iter().map(|(k, v)| (k.clone(), v.clone())).collect();
    if let InputMode::Env(ref var) = config.input_mode
        && let Some(inp) = input
    {
        env.push((var.clone(), inp.to_string()));
    }
    env
}

/// Build the shell command fragment for invoking the binary with its
/// configured arguments and input delivery mode.
///
/// Returns a string like: `./app --flag1 val1 < input.bin`
/// or: `./app --flag1 val1 input.bin` (for `input_mode: arg`)
pub(crate) fn binary_invocation(config: &BinaryConfig, input: Option<&str>) -> String {
    let mut parts = vec![config.path.clone()];
    parts.extend(config.args.iter().cloned());

    match (&config.input_mode, input) {
        (InputMode::Stdin, Some(inp)) => {
            // `inp` is the untrusted client-supplied path; quote it so shell
            // metacharacters (`;`, `|`, `$`, backticks, …) cannot break out of
            // the redirection into a second command (F-C1).
            format!("{} < {}", shell_join(&parts), docker::shell_quote(inp))
        }
        (InputMode::Arg, Some(inp)) => {
            parts.push(inp.to_string());
            shell_join(&parts)
        }
        // InputMode::Env is handled via Docker -e flag, no command change needed
        _ => shell_join(&parts),
    }
}

/// Join parts into a single `sh` command line, single-quoting every part so
/// that no element — trusted binary/args or untrusted input — can be
/// interpreted as shell syntax.
fn shell_join(parts: &[String]) -> String {
    parts.iter().map(|p| docker::shell_quote(p)).collect::<Vec<_>>().join(" ")
}

/// Who says, on stderr, that the binary under test never ran.
///
/// Docker's own exit codes 125 to 127 mean the container process never
/// started — 125: `docker run` itself failed (no such image, daemon error,
/// container create failure), 126: the command is not executable, 127: the
/// command was not found. A binary under test may exit with any of those
/// codes too, and valgrind passes the binary's code through in the same way
/// (`tools/valgrind.rs`), so the code alone says nothing. It is docker's own
/// failure only together with the words docker, the container's shell or GNU
/// time writes to stderr when they cannot start the command.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum NeverRan {
    /// `docker run` itself failed: no such image, daemon unreachable,
    /// container create or start error.
    Docker,
    /// The container runtime could not start the process: `executable file
    /// not found`, `exec format error`.
    ContainerStart,
    /// GNU time could not execute the binary (`/usr/bin/time: cannot run
    /// ./app: No such file or directory`) and printed its report anyway.
    GnuTime,
    /// The shell of the run container could not start the binary (`sh: ./app:
    /// not found`, `sh: ./app: Permission denied`).
    Shell,
}

impl std::fmt::Display for NeverRan {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Docker => "docker run failed",
            Self::ContainerStart => "the container runtime could not start the command",
            Self::GnuTime => "GNU time could not execute the binary",
            Self::Shell => "the container's shell could not execute the binary",
        })
    }
}

/// Whether `stderr` says the binary under test never ran, and who says so.
///
/// `exit_code` is the exit code of the `docker run` call. Without evidence on
/// stderr a 125, 126 or 127 is the binary's own exit code: the run produced a
/// measurement and must be reported as one.
fn never_ran(exit_code: i32, stderr: &str) -> Option<NeverRan> {
    if !matches!(exit_code, 125..=127) {
        return None;
    }
    for line in stderr.to_lowercase().lines().map(str::trim) {
        // GNU time's own failure to exec the binary, printed before its
        // report, which it writes all the same.
        if line.starts_with("/usr/bin/time: cannot run") {
            return Some(NeverRan::GnuTime);
        }
        // The run container's shell could not start the command: no GNU time
        // in the image, or the interpreter of a script is missing.
        if shell_could_not_run(line) {
            return Some(NeverRan::Shell);
        }
        // The docker CLI or its daemon refused the run.
        if line.starts_with("docker:") || line.contains("error response from daemon") {
            return Some(NeverRan::Docker);
        }
        // runc could not start the container process.
        if line.contains("oci runtime")
            || line.contains("executable file not found")
            || line.contains("exec format error")
        {
            return Some(NeverRan::ContainerStart);
        }
    }
    None
}

/// Whether a lower-cased stderr line is the shell of the run container
/// reporting that it could not start the command, e.g. `sh: 1: ./app: not
/// found` (dash) or `sh: ./app: Permission denied` (busybox).
fn shell_could_not_run(lowered_line: &str) -> bool {
    let from_the_shell = lowered_line.starts_with("sh:")
        || lowered_line.starts_with("/bin/sh:")
        || lowered_line.starts_with("bash:");
    from_the_shell
        && [
            "not found",
            "no such file or directory",
            "permission denied",
            "exec format error",
            "cannot execute",
        ]
        .iter()
        .any(|failure| lowered_line.contains(failure))
}

/// Docker's and the tools' own words on stderr, trimmed and capped, for the
/// error message of a binary that never ran.
fn stderr_summary(stderr: &str) -> String {
    /// Long enough for docker's error and GNU time's first lines, short enough
    /// for a job's error message.
    const MAX_CHARS: usize = 400;
    let trimmed = stderr.trim();
    if trimmed.is_empty() {
        return "nothing on stderr".to_string();
    }
    match trimmed.char_indices().nth(MAX_CHARS) {
        Some((end, _)) => format!("{}…", &trimmed[..end]),
        None => trimmed.to_string(),
    }
}

/// Parse a numeric value from GNU time `-v` output.
///
/// Lines look like: `\tMaximum resident set size (kbytes): 12345`
fn parse_time_field(text: &str, label: &str) -> Option<f64> {
    for line in text.lines() {
        let trimmed = line.trim();
        if let Some(rest) = trimmed.strip_prefix(label) {
            let val_str = rest.trim().trim_end_matches('%');
            return val_str.parse::<f64>().ok();
        }
    }
    None
}

/// Parse GNU time `-v`'s "Elapsed (wall clock) time" line into milliseconds.
///
/// The value is formatted as `h:mm:ss`, `m:ss`, or `m:ss.ss` (e.g. `1:02:03`
/// or `0:01.23`). Returns `None` when the line is absent or unparseable.
fn parse_elapsed_ms(text: &str) -> Option<f64> {
    let line = text.lines().find(|l| l.trim().starts_with("Elapsed (wall clock) time"))?;
    let value = line.trim().rsplit_once(": ")?.1.trim();
    parse_hms_to_ms(value)
}

/// Parse an `h:mm:ss` / `m:ss` / `ss[.ss]` duration into milliseconds.
fn parse_hms_to_ms(s: &str) -> Option<f64> {
    let parts: Vec<&str> = s.split(':').collect();
    let (h, m, sec) = match parts.as_slice() {
        [s] => (0.0, 0.0, s.parse::<f64>().ok()?),
        [m, s] => (0.0, m.parse::<f64>().ok()?, s.parse::<f64>().ok()?),
        [h, m, s] => (h.parse::<f64>().ok()?, m.parse::<f64>().ok()?, s.parse::<f64>().ok()?),
        _ => return None,
    };
    Some((h * 3600.0 + m * 60.0 + sec) * 1000.0)
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use super::*;

    fn make_config(path: &str, args: &[&str], input_mode: InputMode) -> BinaryConfig {
        BinaryConfig {
            path: path.to_string(),
            args: args.iter().map(std::string::ToString::to_string).collect(),
            env: HashMap::new(),
            input_mode,
        }
    }

    /// Verifies: SRS-FUNC-005
    #[test]
    fn parse_time_field_extracts_rss() {
        let text = "\tCommand being timed: \"./app\"\n\
                     \tMaximum resident set size (kbytes): 15432\n\
                     \tPercent of CPU this job got: 98%\n";
        assert_eq!(parse_time_field(text, "Maximum resident set size (kbytes):"), Some(15432.0));
        assert_eq!(parse_time_field(text, "Percent of CPU this job got:"), Some(98.0));
    }

    /// Verifies: SRS-FUNC-005
    #[test]
    fn parse_time_field_missing_returns_none() {
        assert_eq!(parse_time_field("no such line", "Maximum resident set size (kbytes):"), None);
    }

    // Every element is single-quoted (safe by construction); quoted trusted
    // args are still passed verbatim to the program by the shell.

    /// Verifies: none (command-line construction and quoting for the binary under test, not an SRS requirement)
    #[test]
    fn invocation_no_args_no_input() {
        let config = make_config("./app", &[], InputMode::Stdin);
        assert_eq!(binary_invocation(&config, None), "'./app'");
    }

    /// Verifies: none (command-line construction and quoting for the binary under test, not an SRS requirement)
    #[test]
    fn invocation_with_args_no_input() {
        let config = make_config("./app", &["--model", "resnet50"], InputMode::Stdin);
        assert_eq!(binary_invocation(&config, None), "'./app' '--model' 'resnet50'");
    }

    /// Verifies: none (command-line construction and quoting for the binary under test, not an SRS requirement)
    #[test]
    fn invocation_stdin_with_input() {
        let config = make_config("./app", &["--flag"], InputMode::Stdin);
        assert_eq!(
            binary_invocation(&config, Some("/data/input.bin")),
            "'./app' '--flag' < '/data/input.bin'"
        );
    }

    /// Verifies: none (command-line construction and quoting for the binary under test, not an SRS requirement)
    #[test]
    fn invocation_arg_with_input() {
        let config = make_config("./app", &["--flag"], InputMode::Arg);
        assert_eq!(
            binary_invocation(&config, Some("/data/input.bin")),
            "'./app' '--flag' '/data/input.bin'"
        );
    }

    /// Verifies: none (command-line construction and quoting for the binary under test, not an SRS requirement)
    #[test]
    fn invocation_env_with_input() {
        let config = make_config("./app", &[], InputMode::Env("INPUT_FILE".into()));
        // Env mode doesn't modify the command - it's handled via Docker -e
        assert_eq!(binary_invocation(&config, Some("/data/input.bin")), "'./app'");
    }

    /// Verifies: none (command-line construction and quoting for the binary under test, not an SRS requirement)
    #[test]
    fn invocation_stdin_no_input() {
        let config = make_config("./app", &["--flag"], InputMode::Stdin);
        assert_eq!(binary_invocation(&config, None), "'./app' '--flag'");
    }

    // --- Security: client-supplied `input` must never break out of the shell ---
    // (F-C1) `input` originates from the untrusted `JobRequest.input`.

    /// Verifies: none (command-line construction and quoting for the binary under test, not an SRS requirement)
    #[test]
    fn invocation_stdin_input_with_metachars_is_neutralised() {
        let config = make_config("./app", &[], InputMode::Stdin);
        let inv = binary_invocation(&config, Some("/tmp/x; touch /tmp/pwned"));
        // The malicious payload must be a single quoted redirection target, not
        // a second command.
        assert_eq!(inv, "'./app' < '/tmp/x; touch /tmp/pwned'");
    }

    /// Verifies: none (command-line construction and quoting for the binary under test, not an SRS requirement)
    #[test]
    fn invocation_arg_input_with_metachars_is_neutralised() {
        let config = make_config("./app", &[], InputMode::Arg);
        let inv = binary_invocation(&config, Some("$(reboot)"));
        assert_eq!(inv, "'./app' '$(reboot)'");
    }

    /// Verifies: none (command-line construction and quoting for the binary under test, not an SRS requirement)
    #[test]
    fn invocation_input_with_single_quote_is_escaped() {
        let config = make_config("./app", &[], InputMode::Stdin);
        let inv = binary_invocation(&config, Some("a'b"));
        assert_eq!(inv, "'./app' < 'a'\\''b'");
    }

    /// Verifies: none (command-line construction and quoting for the binary under test, not an SRS requirement)
    #[test]
    fn shell_join_quotes_spaces() {
        let parts = vec!["/usr/bin/app".to_string(), "arg with space".to_string()];
        let result = shell_join(&parts);
        assert_eq!(result, "'/usr/bin/app' 'arg with space'");
    }

    /// Verifies: none (command-line construction and quoting for the binary under test, not an SRS requirement)
    #[test]
    fn shell_join_escapes_single_quotes() {
        let parts = vec!["./app".to_string(), "it's".to_string()];
        let result = shell_join(&parts);
        assert_eq!(result, "'./app' 'it'\\''s'");
    }

    /// Verifies: none (command-line construction and quoting for the binary under test, not an SRS requirement)
    #[test]
    fn shell_join_quotes_every_part() {
        let parts = vec!["./app".to_string(), "--model".to_string(), "resnet50".to_string()];
        assert_eq!(shell_join(&parts), "'./app' '--model' 'resnet50'");
    }

    /// Verifies: SRS-FUNC-005
    #[test]
    fn parse_time_field_strips_percent() {
        let text = "\tPercent of CPU this job got: 75%\n";
        assert_eq!(parse_time_field(text, "Percent of CPU this job got:"), Some(75.0));
    }

    /// Verifies: SRS-FUNC-005
    #[test]
    fn parse_time_field_returns_none_for_non_numeric() {
        let text = "\tSome field: not-a-number\n";
        assert_eq!(parse_time_field(text, "Some field:"), None);
    }

    // --- Inner elapsed time (F-C3, SRS-FUNC-005) -----------------------------

    /// Verifies: SRS-FUNC-005
    #[test]
    fn parse_elapsed_ms_m_ss_format() {
        let text = "\tElapsed (wall clock) time (h:mm:ss or m:ss): 0:01.23\n";
        assert_eq!(parse_elapsed_ms(text), Some(1230.0));
    }

    /// Verifies: SRS-FUNC-005
    #[test]
    fn parse_elapsed_ms_h_mm_ss_format() {
        let text = "\tElapsed (wall clock) time (h:mm:ss or m:ss): 1:02:03\n";
        assert_eq!(parse_elapsed_ms(text), Some(3_723_000.0));
    }

    /// Verifies: SRS-FUNC-005
    #[test]
    fn parse_elapsed_ms_seconds_only() {
        let text = "\tElapsed (wall clock) time (h:mm:ss or m:ss): 12.50\n";
        assert_eq!(parse_elapsed_ms(text), Some(12_500.0));
    }

    /// Verifies: SRS-FUNC-005
    #[test]
    fn parse_elapsed_ms_absent_returns_none() {
        assert_eq!(parse_elapsed_ms("no time output here"), None);
    }

    // --- A binary that never ran (#144, SRS-REL-002) -------------------------

    /// GNU time's stderr when it cannot exec the binary: it prints its report
    /// all the same, so only its own `cannot run` line tells the run did not
    /// happen.
    const GNU_TIME_NO_BINARY: &str = "/usr/bin/time: cannot run ./app: No such file or directory\n\
         Command exited with non-zero status 127\n\
         \tCommand being timed: \"./app\"\n\
         \tElapsed (wall clock) time (h:mm:ss or m:ss): 0:00.00\n\
         \tMaximum resident set size (kbytes): 968\n\
         \tExit status: 127\n";

    /// Verifies: SRS-FUNC-005, SRS-REL-002
    #[test]
    fn gnu_time_failing_to_exec_the_binary_never_ran() {
        assert_eq!(never_ran(127, GNU_TIME_NO_BINARY), Some(NeverRan::GnuTime));
        let denied = "/usr/bin/time: cannot run ./app: Permission denied\n\
                      Command exited with non-zero status 126\n";
        assert_eq!(never_ran(126, denied), Some(NeverRan::GnuTime));
    }

    /// Verifies: SRS-FUNC-005, SRS-REL-002
    #[test]
    fn a_binary_that_exits_125_to_127_itself_ran() {
        // GNU time prints this for a binary that started and exited 127.
        let report = "Command exited with non-zero status 127\n\
                      \tCommand being timed: \"./app\"\n\
                      \tElapsed (wall clock) time (h:mm:ss or m:ss): 0:00.00\n\
                      \tMaximum resident set size (kbytes): 1752\n\
                      \tExit status: 127\n";
        for exit_code in [125, 126, 127] {
            assert_eq!(never_ran(exit_code, report), None, "exit {exit_code} is the binary's own");
            assert_eq!(never_ran(exit_code, ""), None, "nothing on stderr says otherwise");
        }
    }

    /// Verifies: SRS-FUNC-005, SRS-REL-002
    #[test]
    fn docker_failing_to_run_the_image_never_ran() {
        let missing_image = "Unable to find image 'sqt-nope:latest' locally\n\
             docker: Error response from daemon: pull access denied for sqt-nope, \
             repository does not exist or may require 'docker login'.\n\
             See 'docker run --help'.\n";
        assert_eq!(never_ran(125, missing_image), Some(NeverRan::Docker));
        let daemon_down = "docker: Cannot connect to the Docker daemon at \
             unix:///var/run/docker.sock. Is the docker daemon running?.\n";
        assert_eq!(never_ran(125, daemon_down), Some(NeverRan::Docker));
    }

    /// Verifies: SRS-FUNC-005, SRS-REL-002
    #[test]
    fn a_container_that_cannot_start_the_command_never_ran() {
        assert_eq!(
            never_ran(
                126,
                "OCI runtime create failed: runc create failed: \n\
                          exec: \"./app\": exec format error\n"
            ),
            Some(NeverRan::ContainerStart)
        );
        assert_eq!(
            never_ran(127, "runc: exec: \"sh\": executable file not found in $PATH"),
            Some(NeverRan::ContainerStart)
        );
    }

    /// Verifies: SRS-FUNC-005, SRS-REL-002
    #[test]
    fn a_shell_that_cannot_start_the_binary_never_ran() {
        // busybox sh and dash report a missing command, busybox a
        // non-executable one.
        assert_eq!(never_ran(127, "sh: ./app: not found\n"), Some(NeverRan::Shell));
        assert_eq!(never_ran(127, "sh: 1: ./app: not found\n"), Some(NeverRan::Shell));
        assert_eq!(never_ran(126, "sh: ./app: Permission denied\n"), Some(NeverRan::Shell));
        assert_eq!(
            never_ran(126, "/bin/sh: 1: ./app: cannot execute binary file: Exec format error\n"),
            Some(NeverRan::Shell)
        );
    }

    /// Verifies: SRS-FUNC-005, SRS-REL-002
    #[test]
    fn a_binary_that_ran_is_not_a_binary_that_never_ran() {
        // Only a failed start makes 125 to 127 the container's code; a line
        // that is not docker's, GNU time's or the shell's word says nothing.
        let own_error = "./app: could not open input: No such file or directory\n";
        assert_eq!(never_ran(127, own_error), None);
        assert_eq!(never_ran(126, own_error), None);
        assert_eq!(never_ran(125, own_error), None);
        let sh_out = "sh: ./app: not found\n";
        for exit_code in [0, 1, 124, 128, -1] {
            assert_eq!(never_ran(exit_code, sh_out), None, "exit {exit_code} is not docker's");
        }
    }

    /// Verifies: SRS-FUNC-005, SRS-REL-002
    #[test]
    fn stderr_summary_is_trimmed_and_capped() {
        assert_eq!(stderr_summary("  oops\n"), "oops");
        assert_eq!(stderr_summary(" \n"), "nothing on stderr");
        let long = "x".repeat(1000);
        let summary = stderr_summary(&long);
        assert_eq!(summary.chars().count(), 401, "400 characters and the ellipsis");
        assert!(summary.ends_with('…'));
    }

    /// GNU time's report is at the end of stderr; truncating a verbose
    /// binary's stderr to its head and tail keeps that report parseable
    /// (#146).
    /// Verifies: SRS-RES-003, SRS-FUNC-005
    #[test]
    fn truncated_stderr_still_yields_the_gnu_time_report() {
        let mut stderr = Vec::new();
        stderr.extend_from_slice(b"warning: noisy binary\n");
        stderr.extend(std::iter::repeat_n(b'x', 100_000));
        stderr.extend_from_slice(b"\n");
        stderr.extend_from_slice(
            b"\tElapsed (wall clock) time (h:mm:ss or m:ss): 0:01.50\n\
              \tMaximum resident set size (kbytes): 4242\n\
              \tPercent of CPU this job got: 250%\n",
        );
        let captured = crate::docker::capture(std::io::Cursor::new(stderr), 512, true);
        assert!(captured.truncated_bytes > 0);
        let report = String::from_utf8_lossy(&captured.bytes);
        assert!(report.contains("[truncated"), "{report}");
        assert_eq!(parse_time_field(&report, "Maximum resident set size (kbytes):"), Some(4242.0));
        assert_eq!(parse_time_field(&report, "Percent of CPU this job got:"), Some(250.0));
        assert_eq!(parse_elapsed_ms(&report), Some(1500.0));
    }
}
