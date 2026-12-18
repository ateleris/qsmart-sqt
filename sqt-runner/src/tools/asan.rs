// SPDX-FileCopyrightText: 2026 Ateleris GmbH
// SPDX-License-Identifier: ESA-PL-permissive-2.4

//! `memory.asan_errors` and `asan_findings`: the errors `AddressSanitizer`
//! reported for a job with `instrumentation: asan` (#104).
//!
//! The binary is built with `-fsanitize=address -fsanitize-recover=address`
//! and run with `ASAN_OPTIONS=halt_on_error=0:log_path=<workspace>/asan`, so it
//! keeps running after an error and `ASan` writes each process's report to
//! `<workspace>/asan.<pid>`. `LeakSanitizer`, part of `ASan` on Linux, reports
//! the leaks at exit in the same file. A process without errors writes no file.
//!
//! The run container writes the reports as root with mode 640, so the Runner,
//! an ordinary user, cannot read them; a container of the run image reads
//! them instead. `-static-libasan` links the `ASan` runtime into the binary, so
//! the run image needs no `libasan`.

use std::{collections::HashSet, path::Path, time::Duration};

use anyhow::{Context, Result, bail};
use sqt_types::AsanFinding;

use crate::docker::{self, DockerRun, Mount};

/// Prefix of the report files, as given in `log_path`.
pub const LOG_PREFIX: &str = "asan";

/// The `ASAN_OPTIONS` for a run whose reports go to `workspace`: continue
/// after an error, so that every error is reported, not only the first.
pub fn options(workspace: &Path) -> String {
    format!("halt_on_error=0:log_path={}", workspace.join(LOG_PREFIX).display())
}

/// The distinct errors in every report file `ASan` wrote to `workspace`,
/// read in a container of `image`. No file means no error.
///
/// # Errors
///
/// Returns an error if the reports cannot be read. The job was asked for
/// `memory.asan_errors`, so the error leaves the metrics `null` and is
/// recorded in `JobStatusResponse.tool_errors` under `asan` (#65, #160); it
/// does not report an absent figure, and the job still completes.
pub fn collect(image: &str, workspace: &Path, timeout: Duration) -> Result<Vec<AsanFinding>> {
    let spec = DockerRun {
        image: image.to_string(),
        command: vec!["sh".into(), "-c".into(), read_reports_script(workspace)],
        volumes: vec![Mount::read_only(workspace)],
        working_dir: None,
        timeout,
        env: vec![],
        ulimit_nofile: None,
    };
    let out = docker::run_container(&spec).context("ASan: docker execution failed")?;
    if out.exit_code != 0 {
        bail!(
            "ASan: reading the reports failed (exit {}): {}",
            out.exit_code,
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    Ok(parse(&String::from_utf8_lossy(&out.stdout)))
}

/// Shell script that prints every report file in `workspace`, each followed
/// by a blank line, and nothing when there is none. It fails if a file
/// cannot be read.
fn read_reports_script(workspace: &Path) -> String {
    let prefix = docker::shell_quote(&workspace.join(LOG_PREFIX).display().to_string());
    format!("for f in {prefix}.*; do if [ -f \"$f\" ]; then cat \"$f\" || exit 1; echo; fi; done")
}

/// The distinct errors in `ASan` report text. An error reported again (by a
/// later repetition, or a second time in one run) counts once: two findings
/// are the same when type, access and location agree.
pub fn parse(text: &str) -> Vec<AsanFinding> {
    let mut findings = Vec::new();
    let mut seen = HashSet::new();
    let mut keep = |f: AsanFinding| {
        if seen.insert((f.kind.clone(), f.access.clone(), f.location.clone())) {
            findings.push(f);
        }
    };
    let lines: Vec<&str> = text.lines().collect();
    let mut i = 0;
    while i < lines.len() {
        let line = lines[i];
        if line.contains("ERROR: LeakSanitizer:") {
            i = parse_leaks(&lines, i + 1, &mut keep);
        } else if let Some(rest) = after(line, "ERROR: AddressSanitizer: ") {
            i = parse_error(&lines, i + 1, rest, &mut keep);
        } else {
            i += 1;
        }
    }
    findings
}

/// One `ASan` error, from the line after its `ERROR:` line to its `SUMMARY:`
/// line. Returns the index after the error.
fn parse_error(
    lines: &[&str],
    mut i: usize,
    error_line: &str,
    keep: &mut impl FnMut(AsanFinding),
) -> usize {
    let mut access = None;
    // The first program frame of the error's own stack, the first stack of
    // the report; the stacks after it are those of the allocation or free.
    let mut frame = None;
    let mut stack = Stack::NotYet;
    while i < lines.len() && !is_report_start(lines[i]) {
        let line = lines[i].trim();
        stack = match (stack, line.starts_with('#')) {
            (Stack::NotYet | Stack::Inside, true) => Stack::Inside,
            (Stack::NotYet, false) => Stack::NotYet,
            _ => Stack::Past,
        };
        if stack == Stack::Inside && frame.is_none() {
            frame = program_frame(line);
        }
        if access.is_none()
            && (line.starts_with("READ of size") || line.starts_with("WRITE of size"))
        {
            // "READ of size 4 at 0x602000000014 thread T0" → "READ of size 4"
            access = Some(line.split(" at ").next().unwrap_or(line).to_owned());
        }
        if let Some(summary) = after(line, "SUMMARY: AddressSanitizer: ") {
            // The summary names the top frame, which for a double free is the
            // runtime's own `free`; the program frame says more.
            let (kind, location) = summary.split_once(' ').unwrap_or((summary, ""));
            keep(AsanFinding {
                kind: kind.to_owned(),
                access,
                location: frame.or_else(|| (!location.is_empty()).then(|| location.to_owned())),
                summary: line.to_owned(),
            });
            return i + 1;
        }
        i += 1;
    }
    // A report cut off before its summary: the type is the first word of the
    // ERROR line ("attempting double-free on …" names it second).
    let mut words = error_line.split_whitespace();
    let first = words.next().unwrap_or("unknown");
    let kind = if first == "attempting" { words.next().unwrap_or(first) } else { first };
    keep(AsanFinding {
        kind: kind.to_owned(),
        access,
        location: frame,
        summary: format!("AddressSanitizer: {error_line}"),
    });
    i
}

/// Where [`parse_error`] is relative to the first stack of an error report.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Stack {
    NotYet,
    Inside,
    Past,
}

/// The leaks of one `LeakSanitizer` report: one finding per "Direct leak" or
/// "Indirect leak" entry. Returns the index after the report.
fn parse_leaks(lines: &[&str], mut i: usize, keep: &mut impl FnMut(AsanFinding)) -> usize {
    while i < lines.len() && !is_report_start(lines[i]) {
        let line = lines[i].trim();
        if line.starts_with("SUMMARY: ") {
            return i + 1;
        }
        if line.starts_with("Direct leak of") || line.starts_with("Indirect leak of") {
            let summary = line.trim_end_matches(" allocated from:").to_owned();
            i += 1;
            let mut location = None;
            while i < lines.len() && lines[i].trim().starts_with('#') {
                if location.is_none() {
                    location = program_frame(lines[i]);
                }
                i += 1;
            }
            keep(AsanFinding { kind: "memory-leak".to_owned(), access: None, location, summary });
            continue;
        }
        i += 1;
    }
    i
}

/// The place of a stack frame in the program, as `file:line in function`
/// like `ASan`'s own summaries, or `None` for a frame in the allocator or the
/// sanitizer runtime. A frame reads `#1 0x55d0c1a2 in main /src/main.c:5`,
/// or without symbols `#0 0x7f… in malloc (/lib/x86_64-linux-gnu/libasan.so.8+0xd9)`.
/// With the runtime linked statically (`-static-libasan`) its functions
/// appear under the binary's name and may carry a compiler suffix, as
/// `free.part.0`; the C library's start-up frames are not the program's
/// either.
fn program_frame(frame: &str) -> Option<String> {
    let (_, rest) = frame.split_once(" in ")?;
    let rest = rest.split(" (BuildId:").next().unwrap_or(rest);
    let (function, place) = rest.rsplit_once(' ').unwrap_or((rest, ""));
    let base = function.split('.').next().unwrap_or(function);
    let runtime = [
        "__interceptor_",
        "__asan",
        "__sanitizer",
        "__libc_start",
        "_start",
        "operator new",
        "operator delete",
    ]
    .iter()
    .any(|p| function.starts_with(p))
        || ["malloc", "calloc", "realloc", "free", "strdup", "strndup", "aligned_alloc"]
            .contains(&base)
        || place.contains("libasan")
        || place.contains("libsanitizer")
        || place.contains("sanitizer_common");
    (!runtime).then(|| {
        if place.is_empty() { function.to_owned() } else { format!("{place} in {function}") }
    })
}

/// True for the first line of a new report.
fn is_report_start(line: &str) -> bool {
    line.contains("ERROR: AddressSanitizer: ") || line.contains("ERROR: LeakSanitizer:")
}

/// The text after `marker` in `line`, if it contains it.
fn after<'a>(line: &'a str, marker: &str) -> Option<&'a str> {
    line.find(marker).map(|at| line[at + marker.len()..].trim())
}

#[cfg(test)]
mod tests {
    use super::*;

    const OVERFLOW: &str = "\
=================================================================
==4242==ERROR: AddressSanitizer: heap-buffer-overflow on address 0x602000000014 at pc 0x55d0c1a2 bp 0x7ffc sp 0x7ffc
READ of size 4 at 0x602000000014 thread T0
    #0 0x55d0c1a2 in read_input /src/main.c:10
    #1 0x55d0c1b3 in main /src/main.c:20

0x602000000014 is located 0 bytes after 4-byte region [0x602000000010,0x602000000014)
SUMMARY: AddressSanitizer: heap-buffer-overflow /src/main.c:10 in read_input
Shadow bytes around the buggy address:
";

    // As a binary with the runtime linked statically (`-static-libasan`)
    // reports it: the summary names the runtime's `free`.
    const DOUBLE_FREE: &str = "\
==4242==ERROR: AddressSanitizer: attempting double-free on 0x602000000030 in thread T0:
    #0 0x4c2fe8 in free.part.0 (/work/job-1/binary+0x4c2fe8)
    #1 0x51c54d in cleanup /src/main.c:31
    #2 0x79d698a90249  (/lib/x86_64-linux-gnu/libc.so.6+0x27249) (BuildId: 79005c16)

0x602000000030 is located 0 bytes inside of 16-byte region
freed by thread T0 here:
    #0 0x4c2fe8 in free.part.0 (/work/job-1/binary+0x4c2fe8)
    #1 0x51c545 in shutdown /src/main.c:28

SUMMARY: AddressSanitizer: double-free (/work/job-1/binary+0x4c2fe8) in free.part.0
";

    const LEAKS: &str = "\
=================================================================
==4242==ERROR: LeakSanitizer: detected memory leaks

Direct leak of 7 byte(s) in 1 object(s) allocated from:
    #0 0x7f01 in malloc (/lib/x86_64-linux-gnu/libasan.so.8+0xd9)
    #1 0x55d0c1d5 in load_model /src/model.c:42
    #2 0x55d0c1b3 in main /src/main.c:18

Indirect leak of 64 byte(s) in 2 object(s) allocated from:
    #0 0x7f02 in __interceptor_calloc ../../src/libsanitizer/asan/asan_malloc_linux.cpp:77
    #1 0x55d0c1e6 in make_tensor /src/tensor.c:9

SUMMARY: AddressSanitizer: 71 byte(s) leaked in 3 allocation(s).
";

    /// Verifies: SRS-FUNC-005
    #[test]
    fn an_error_is_read_with_its_type_access_and_location() {
        assert_eq!(
            parse(OVERFLOW),
            [AsanFinding {
                kind: "heap-buffer-overflow".into(),
                access: Some("READ of size 4".into()),
                location: Some("/src/main.c:10 in read_input".into()),
                summary:
                    "SUMMARY: AddressSanitizer: heap-buffer-overflow /src/main.c:10 in read_input"
                        .into(),
            }]
        );
    }

    /// Verifies: SRS-FUNC-005
    #[test]
    fn every_error_of_a_report_is_found() {
        let found = parse(&format!("{OVERFLOW}{DOUBLE_FREE}{LEAKS}"));
        let kinds: Vec<_> = found.iter().map(|f| f.kind.as_str()).collect();
        assert_eq!(kinds, ["heap-buffer-overflow", "double-free", "memory-leak", "memory-leak"]);
        assert_eq!(found[1].access, None);
        assert_eq!(
            found[1].location.as_deref(),
            Some("/src/main.c:31 in cleanup"),
            "the error's own stack, past the runtime's free, not the earlier free's"
        );
    }

    /// Verifies: SRS-FUNC-005
    #[test]
    fn a_leak_is_located_in_the_program_not_the_allocator() {
        let found = parse(LEAKS);
        assert_eq!(found[0].location.as_deref(), Some("/src/model.c:42 in load_model"));
        assert_eq!(found[0].summary, "Direct leak of 7 byte(s) in 1 object(s)");
        assert_eq!(found[1].location.as_deref(), Some("/src/tensor.c:9 in make_tensor"));
        assert_eq!(
            program_frame(
                "    #0 0x7f03 in operator new(unsigned long) ../src/libsanitizer/asan/asan_new_delete.cpp:95"
            ),
            None,
            "C++ allocation"
        );
    }

    /// Verifies: SRS-FUNC-005
    #[test]
    fn an_error_reported_again_counts_once() {
        let twice = format!("{OVERFLOW}{OVERFLOW}{LEAKS}{LEAKS}");
        assert_eq!(parse(&twice).len(), 3, "one overflow and two distinct leaks");
    }

    /// Verifies: SRS-FUNC-005
    #[test]
    fn a_report_without_summary_still_counts() {
        let cut = "==1==ERROR: AddressSanitizer: attempting double-free on 0x6020 in thread T0:\n";
        let found = parse(cut);
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].kind, "double-free");
    }

    /// Verifies: SRS-FUNC-005, SRS-REL-002
    #[test]
    fn every_report_file_is_read_and_no_file_means_no_error() {
        // The script the container runs, run here by the local shell.
        let read = |dir: &Path| {
            let out = std::process::Command::new("sh")
                .args(["-c", &read_reports_script(dir)])
                .output()
                .unwrap();
            assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
            parse(&String::from_utf8_lossy(&out.stdout))
        };
        let dir = tempfile::tempdir().unwrap();
        let ws = dir.path().join("job with space");
        std::fs::create_dir(&ws).unwrap();
        assert!(read(&ws).is_empty(), "no report file: no error");
        std::fs::write(ws.join("asan.101"), OVERFLOW).unwrap();
        std::fs::write(ws.join("asan.102"), OVERFLOW).unwrap();
        std::fs::write(ws.join("asan.103"), LEAKS).unwrap();
        std::fs::write(ws.join("valgrind.xml"), "not an ASan report").unwrap();
        assert_eq!(read(&ws).len(), 3);
    }

    /// Verifies: SRS-FUNC-005
    #[test]
    fn options_continue_after_an_error_and_log_to_the_workspace() {
        let opts = options(Path::new("/work/job-1"));
        assert_eq!(opts, "halt_on_error=0:log_path=/work/job-1/asan");
    }
}
