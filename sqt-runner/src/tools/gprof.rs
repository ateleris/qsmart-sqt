// SPDX-FileCopyrightText: 2026 Ateleris GmbH
// SPDX-License-Identifier: ESA-PL-permissive-2.4

//! `profile`: the gprof flat profile of a job with `instrumentation: gprof`
//! (#104).
//!
//! The binary is built with `-pg` and writes `gmon.out` into its working
//! directory, the job's workspace, when it exits. Each run overwrites the
//! file, so the profile is that of the last measured run. gprof reads it in
//! the build image, which has the toolchain that built the binary.

use std::{path::Path, time::Duration};

use anyhow::{Context, Result, bail};
use sqt_types::Profile;

use crate::docker::{self, DockerRun, Mount};

/// The `Profile.format` of a gprof flat profile (`gprof -b -p`).
pub const FORMAT: &str = "gprof-flat";

/// The flat profile of `binary` from the `gmon.out` its last run left in
/// `workspace`.
///
/// # Errors
///
/// Returns an error when the run left no `gmon.out` (the binary did not exit
/// normally) or gprof fails. The job was asked for the profile, so the error
/// leaves the profile null and is recorded in
/// `JobStatusResponse.tool_errors` under `gprof` (#65, #160); it does not
/// report an absent profile, and the job still completes.
pub fn collect(image: &str, binary: &str, workspace: &Path, timeout: Duration) -> Result<Profile> {
    let gmon = workspace.join("gmon.out");
    if !gmon.is_file() {
        bail!("gprof: the binary left no {} (it did not exit normally)", gmon.display());
    }
    let mut volumes = vec![Mount::read_only(workspace)];
    if let Some(dir) = Path::new(binary).parent()
        && !dir.starts_with(workspace)
    {
        volumes.push(Mount::read_only(dir));
    }
    let spec = DockerRun {
        image: image.to_string(),
        command: command(binary, &gmon),
        volumes,
        working_dir: Some(workspace.display().to_string()),
        timeout,
        env: vec![],
        ulimit_nofile: None,
    };
    let out = docker::run_container(&spec).context("gprof: docker execution failed")?;
    if out.exit_code != 0 {
        bail!(
            "gprof exited with code {}: {}",
            out.exit_code,
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    Ok(Profile { format: FORMAT.to_string(), content: String::from_utf8_lossy(&out.stdout).into() })
}

/// `gprof -b -p <binary> <gmon.out>`: the flat profile without the
/// explanatory text.
fn command(binary: &str, gmon: &Path) -> Vec<String> {
    vec!["gprof".into(), "-b".into(), "-p".into(), binary.into(), gmon.display().to_string()]
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Verifies: SRS-FUNC-005
    #[test]
    fn the_flat_profile_is_read_from_the_runs_gmon_out() {
        assert_eq!(
            command("/work/job-1/binary", Path::new("/work/job-1/gmon.out")),
            ["gprof", "-b", "-p", "/work/job-1/binary", "/work/job-1/gmon.out"]
        );
    }

    /// Verifies: SRS-FUNC-005, SRS-REL-002
    #[test]
    fn a_run_without_gmon_out_fails_the_gprof_tool() {
        // A run that left no gmon.out cannot yield a profile; the error the
        // caller sees becomes a `tool_errors` entry with a null profile
        // (#65, #160), not a job that reports an absent profile.
        let dir = tempfile::tempdir().unwrap();
        let err = collect("unused", "/bin/true", dir.path(), Duration::from_secs(1))
            .expect_err("no gmon.out");
        assert!(format!("{err:#}").contains("gmon.out"), "{err:#}");
    }
}
