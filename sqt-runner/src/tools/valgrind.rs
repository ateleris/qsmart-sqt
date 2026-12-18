// SPDX-FileCopyrightText: 2026 Ateleris GmbH
// SPDX-License-Identifier: ESA-PL-permissive-2.4

//! `memory.leaks_bytes`: bytes leaked according to Valgrind memcheck.

use std::path::Path;
use std::time::Duration;

use anyhow::{Context, Result, bail};

use crate::config::BinaryConfig;
use crate::docker::{self, DockerRun};
use crate::tools::run_binary;

/// Default file-descriptor limit of the Valgrind container (`--ulimit
/// nofile=N:N`). Docker gives containers `RLIMIT_NOFILE` far above what Valgrind
/// accepts, and Valgrind then aborts with `FATAL: Private file creation
/// failed`; 1024 is plenty for a workload (#149).
pub const DEFAULT_NOFILE_LIMIT: u64 = 1024;

/// What a Valgrind run says about the leaks of the binary.
#[derive(Debug, PartialEq)]
pub(crate) enum LeakOutcome {
    /// The binary exited normally under Valgrind and the report finished:
    /// the summed `leakedbytes` are trustworthy.
    Measured(f64),
    /// The report finished, but the binary exited non-zero or died on a fatal
    /// signal under Valgrind. The leaked-byte sum is not trustworthy, so the
    /// metric is `null` with this reason (#149).
    Untrustworthy(String),
}

/// Run valgrind memcheck on the binary and return the total number of
/// leaked bytes.
///
/// The binary is invoked exactly as in a normal run (#149): the same
/// arguments, input delivery (`stdin`, `arg` or `env:VAR`), environment and
/// read-only mounts, shared with [`run_binary`]. The Valgrind container gets
/// `nofile_limit` (default [`DEFAULT_NOFILE_LIMIT`]) as its descriptor limit.
///
/// # Errors
///
/// Returns an error, so the metric is reported as `null` instead of `0`
/// (backlog F-M1, SRS-REL-002) and the error's reason becomes a `tool_errors`
/// entry (#160), when the container cannot run valgrind, when its XML report
/// is missing or does not show a finished run, or when the measurement is not
/// trustworthy (the binary exited non-zero or died on a fatal signal under
/// Valgrind).
pub fn collect(
    image: &str,
    binary_config: &BinaryConfig,
    input: Option<&str>,
    workspace: &Path,
    timeout: Duration,
    nofile_limit: Option<u64>,
) -> Result<f64> {
    let spec = valgrind_spec(image, binary_config, input, workspace, timeout, nofile_limit);

    // The binary's exit code under Valgrind is checked too (#149): Valgrind
    // passes it through, so a non-zero code means the workload did not run to
    // a clean exit and its leak figure says nothing about a passing run.
    // Docker's own 125 to 127 (valgrind missing, image gone) leave no XML
    // report, which is the error path below.
    let output = docker::run_container(&spec).context("valgrind: docker execution failed")?;

    let xml_path = workspace.join("valgrind.xml");
    let xml = std::fs::read_to_string(&xml_path).context("valgrind: failed to read XML output")?;

    match leak_outcome(output.exit_code, &xml)? {
        LeakOutcome::Measured(bytes) => Ok(bytes),
        LeakOutcome::Untrustworthy(reason) => {
            tracing::warn!(
                reason = %reason,
                exit_code = output.exit_code,
                "valgrind: the leak measurement is not trustworthy; memory.leaks_bytes is null"
            );
            Err(anyhow::anyhow!("valgrind: {reason}"))
        }
    }
}

/// The container spec of a Valgrind run: the binary is invoked through the
/// shell with the same arguments, input redirection and `-e` variables as
/// [`run_binary::collect`], under `valgrind --tool=memcheck --leak-check=full`
/// writing its XML into the job workspace. The binary's directory and the
/// directory of the job's input file in the workspace are mounted read-only;
/// the rest of the workspace is writable.
fn valgrind_spec(
    image: &str,
    binary_config: &BinaryConfig,
    input: Option<&str>,
    workspace: &Path,
    timeout: Duration,
    nofile_limit: Option<u64>,
) -> DockerRun {
    let binary = &binary_config.path;
    let xml_path = workspace.join("valgrind.xml");
    let binary_dir = Path::new(binary).parent().unwrap_or(Path::new("/"));

    let invocation = run_binary::binary_invocation(binary_config, input);
    let shell_cmd = format!(
        "valgrind --tool=memcheck --leak-check=full --xml=yes --xml-file={} {}",
        docker::shell_quote(&xml_path.display().to_string()),
        invocation
    );
    let command = vec!["sh".to_string(), "-c".to_string(), shell_cmd];

    DockerRun {
        image: image.to_string(),
        command,
        volumes: run_binary::input_volumes(binary, input, workspace),
        working_dir: Some(binary_dir.display().to_string()),
        timeout,
        env: run_binary::container_env(binary_config, input),
        ulimit_nofile: Some(nofile_limit.unwrap_or(DEFAULT_NOFILE_LIMIT)),
    }
}

/// Whether the binary under test exited cleanly under Valgrind.
///
/// Valgrind passes on the exit code of the binary under test, which may be any
/// value, 125 to 127 included, so the exit code alone says nothing about
/// whether valgrind ran. The report does: a missing report, or one without a
/// finished run, is an error. With a finished report, a non-zero exit code or a
/// `<fatal_signal>` element means the binary did not run cleanly and the leak
/// figure is not trustworthy (#149).
fn leak_outcome(exit_code: i32, xml: &str) -> Result<LeakOutcome> {
    let leaked = leaked_bytes_of_finished_run(xml)?;
    if xml.contains("<fatal_signal") {
        return Ok(LeakOutcome::Untrustworthy(
            "the binary died on a fatal signal under valgrind".to_string(),
        ));
    }
    if exit_code != 0 {
        return Ok(LeakOutcome::Untrustworthy(format!(
            "the binary exited with status {exit_code} under valgrind"
        )));
    }
    Ok(LeakOutcome::Measured(leaked))
}

/// Total leaked bytes of a valgrind XML report, if the report shows a run
/// that finished. A report without a finished run says nothing about leaks,
/// so it is an error rather than zero (backlog F-M1).
fn leaked_bytes_of_finished_run(xml: &str) -> Result<f64> {
    if !xml.contains("<valgrindoutput") {
        bail!("valgrind: the XML output is not a valgrind report");
    }
    if !xml.contains("<state>FINISHED</state>") {
        bail!("valgrind: the report shows no finished run of the binary");
    }
    Ok(parse_leaked_bytes(xml))
}

/// Sum of all `<leakedbytes>N</leakedbytes>` values in a valgrind XML report;
/// zero when it lists no leak.
fn parse_leaked_bytes(xml: &str) -> f64 {
    // Simple approach: sum all <leakedbytes>N</leakedbytes> values
    let mut total: f64 = 0.0;
    for segment in xml.split("<leakedbytes>").skip(1) {
        if let Some(end) = segment.find("</leakedbytes>")
            && let Ok(val) = segment[..end].trim().parse::<f64>()
        {
            total += val;
        }
    }
    total
}

#[cfg(test)]
#[expect(
    clippy::float_cmp,
    reason = "values are parsed or converted exactly; tests assert exact results"
)]
mod tests {
    use std::collections::HashMap;

    use crate::config::InputMode;

    use super::*;

    fn config(path: &str, args: &[&str], input_mode: InputMode) -> BinaryConfig {
        BinaryConfig {
            path: path.to_string(),
            args: args.iter().map(std::string::ToString::to_string).collect(),
            env: HashMap::new(),
            input_mode,
        }
    }

    /// Verifies: SRS-FUNC-005
    #[test]
    fn parse_leaked_bytes_sums_entries() {
        let xml = r#"<?xml version="1.0"?>
<valgrindoutput>
  <error><leakedbytes>100</leakedbytes></error>
  <error><leakedbytes>200</leakedbytes></error>
</valgrindoutput>"#;
        assert_eq!(parse_leaked_bytes(xml), 300.0);
    }

    /// Verifies: SRS-FUNC-005
    #[test]
    fn parse_leaked_bytes_no_leaks() {
        let xml = r#"<?xml version="1.0"?>
<valgrindoutput></valgrindoutput>"#;
        assert_eq!(parse_leaked_bytes(xml), 0.0);
    }

    /// Verifies: SRS-FUNC-005
    #[test]
    fn parse_leaked_bytes_single_entry() {
        let xml = "<error><leakedbytes>512</leakedbytes></error>";
        assert_eq!(parse_leaked_bytes(xml), 512.0);
    }

    /// Verifies: SRS-FUNC-005
    #[test]
    fn parse_leaked_bytes_ignores_malformed_values() {
        let xml = "<leakedbytes>not-a-number</leakedbytes><leakedbytes>100</leakedbytes>";
        assert_eq!(parse_leaked_bytes(xml), 100.0);
    }

    /// Verifies: SRS-FUNC-005
    #[test]
    fn parse_leaked_bytes_empty_string() {
        assert_eq!(parse_leaked_bytes(""), 0.0);
    }

    /// Verifies: SRS-REL-002
    #[test]
    fn finished_run_without_leaks_is_zero() {
        let xml = "<valgrindoutput><status><state>RUNNING</state></status>\
                   <status><state>FINISHED</state></status></valgrindoutput>";
        assert_eq!(leaked_bytes_of_finished_run(xml).unwrap(), 0.0);
    }

    /// Verifies: SRS-REL-002
    #[test]
    fn finished_run_sums_its_leaks() {
        let xml = "<valgrindoutput><status><state>FINISHED</state></status>\
                   <error><kind>Leak_DefinitelyLost</kind><xwhat><leakedbytes>64</leakedbytes></xwhat></error>\
                   </valgrindoutput>";
        assert_eq!(leaked_bytes_of_finished_run(xml).unwrap(), 64.0);
    }

    /// Verifies: SRS-REL-002
    #[test]
    fn report_without_a_finished_run_is_an_error_not_zero() {
        // Valgrind started but the binary never ran to the end.
        let unfinished = "<valgrindoutput><status><state>RUNNING</state></status></valgrindoutput>";
        assert!(leaked_bytes_of_finished_run(unfinished).is_err());
        // Not a valgrind report at all.
        assert!(leaked_bytes_of_finished_run("").is_err());
        assert!(leaked_bytes_of_finished_run("valgrind: failed to start tool").is_err());
    }

    /// The binary's exit code under Valgrind is checked (#149): a finished
    /// report of a non-zero exit or a fatal signal is not a trustworthy leak
    /// figure, so the metric is null with the reason recorded.
    /// Verifies: SRS-REL-002, SRS-FUNC-005
    #[test]
    fn a_binary_that_failed_under_valgrind_is_untrustworthy_not_measured() {
        let finished = "<valgrindoutput><status><state>FINISHED</state></status>\
                        <error><leakedbytes>0</leakedbytes></error></valgrindoutput>";
        assert_eq!(leak_outcome(0, finished).unwrap(), LeakOutcome::Measured(0.0));
        let failed = leak_outcome(1, finished).unwrap();
        assert!(
            matches!(&failed, LeakOutcome::Untrustworthy(r) if r.contains("status 1")),
            "{failed:?}"
        );
        let crash = "<valgrindoutput><status><state>FINISHED</state></status>\
                     <fatal_signal><sig>11</sig></fatal_signal></valgrindoutput>";
        let outcome = leak_outcome(0, crash).unwrap();
        assert!(
            matches!(&outcome, LeakOutcome::Untrustworthy(r) if r.contains("fatal signal")),
            "{outcome:?}"
        );
        // A report that did not finish is still a tool error, whatever the code.
        assert!(leak_outcome(127, "<valgrindoutput></valgrindoutput>").is_err());
    }

    /// Valgrind runs the binary exactly as a normal run does (#149): the same
    /// arguments, the same input delivery (stdin redirection, arg, or env
    /// variable) and the same read-only mounts.
    /// Verifies: SRS-FUNC-005
    #[test]
    fn valgrind_invokes_the_binary_with_its_input_and_read_only_mounts() {
        let workspace = Path::new("/var/sqt/workspace/job-1");
        let xml = "/var/sqt/workspace/job-1/valgrind.xml";

        let stdin = config("/opt/bin/app", &["--flag"], InputMode::Stdin);
        let spec = valgrind_spec(
            "sqt-valgrind:latest",
            &stdin,
            Some("/data/inputs/in.bin"),
            workspace,
            Duration::from_mins(1),
            None,
        );
        assert_eq!(spec.command[0..2], ["sh", "-c"]);
        let script = &spec.command[2];
        assert!(
            script.starts_with("valgrind --tool=memcheck --leak-check=full --xml=yes"),
            "{script}"
        );
        assert!(script.contains(&format!("--xml-file='{xml}'")), "{script}");
        assert!(
            script.ends_with("'/opt/bin/app' '--flag' < '/data/inputs/in.bin'"),
            "input is redirected like a normal run: {script}"
        );
        let volumes: Vec<String> =
            spec.volumes.iter().map(|m| format!("{}:{}", m.host.display(), m.read_only)).collect();
        assert_eq!(
            volumes,
            [
                "/opt/bin:true".to_string(),
                "/data/inputs:true".to_string(),
                "/var/sqt/workspace/job-1:false".to_string(),
            ]
        );
        assert_eq!(spec.ulimit_nofile, Some(DEFAULT_NOFILE_LIMIT), "valgrind needs a sane nofile");

        let arg = config("/opt/bin/app", &[], InputMode::Arg);
        let spec = valgrind_spec(
            "img",
            &arg,
            Some("/data/in.bin"),
            workspace,
            Duration::from_mins(1),
            Some(4096),
        );
        assert!(spec.command[2].ends_with("'/opt/bin/app' '/data/in.bin'"), "{:?}", spec.command);
        assert_eq!(spec.ulimit_nofile, Some(4096), "the limit is configurable");

        let env = config("/opt/bin/app", &[], InputMode::Env("INPUT_FILE".into()));
        let spec = valgrind_spec(
            "img",
            &env,
            Some("/data/in.bin"),
            workspace,
            Duration::from_mins(1),
            None,
        );
        assert_eq!(
            spec.env,
            vec![("INPUT_FILE".to_string(), "/data/in.bin".to_string())],
            "input_mode env sets the variable as in a normal run"
        );
        assert!(spec.command[2].ends_with("'/opt/bin/app'"), "{:?}", spec.command);
    }

    /// Without an input the invocation is the bare binary, as in a normal run.
    /// Verifies: SRS-FUNC-005
    #[test]
    fn valgrind_invocation_without_input_has_no_redirection() {
        let cfg = config("./app", &["--x"], InputMode::Stdin);
        let spec = valgrind_spec("img", &cfg, None, Path::new("/w"), Duration::from_mins(1), None);
        assert!(spec.command[2].ends_with("'./app' '--x'"), "{}", spec.command[2]);
        assert!(!spec.command[2].contains('<'));
    }
}
