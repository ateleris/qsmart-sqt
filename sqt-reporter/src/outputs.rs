// SPDX-FileCopyrightText: 2026 Ateleris GmbH
// SPDX-License-Identifier: ESA-PL-permissive-2.4

//! Everything a qualification run writes after its jobs are evaluated: the
//! persisted outcomes, the evidence manifest, the run report, the PDF, the
//! traceability matrix and the QDP archive, all inside the run's directory
//! (SRS-FUNC-008, SRS-FUNC-009).
//!
//! Every output is written atomically ([`crate::atomic`]) and each write is
//! attempted even when an earlier one failed, so whatever can still be
//! written is written (#157). A failed write is an infrastructure failure,
//! not a warning: its message (naming the file) goes into the report's
//! `summary.output_errors`, which fails the gate ([`crate::report::Summary::is_gate_failure`])
//! and makes the process exit 1 (or 2 when the run was interrupted). The
//! completion marker `COMPLETE` is written as the very last step, and only
//! when every write succeeded; a run directory without it is incomplete.

use std::{
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
};

use anyhow::{Context, Result, bail};
use serde::Serialize;

use crate::{
    evidence::{COMPLETE_MARKER, EvidenceMeta, EvidenceStore, MANIFEST_ID},
    report::{self, OutcomeEvidence, Report, RunProvenance},
    specs::RunResult,
    traceability,
};

/// File name of the `n`-th specification's outcomes, e.g. `001-REQ-X.json`.
/// A specification expanded per workload type (SRS-FUNC-019) also names its
/// workload type, `001-REQ-X-regression.json`, so the six files of one
/// requirement can be told apart without opening them.
fn outcome_file_name(n: usize, uid: &str, fan_out_workload: Option<&str>) -> String {
    match fan_out_workload {
        Some(workload) => format!("{n:03}-{uid}-{workload}.json"),
        None => format!("{n:03}-{uid}.json"),
    }
}

/// Where the outputs of a run were written.
#[derive(Debug)]
pub struct RunOutputs {
    /// The run directory.
    pub run_dir: PathBuf,
    /// The JSON report in the run directory.
    pub report_json: PathBuf,
    /// The QDP archive of the run.
    pub qdp: PathBuf,
    /// The completion marker, present only when every output was written.
    pub complete: Option<PathBuf>,
}

/// Sequence for the write-check probe file names.
static PROBE_SEQ: AtomicU64 = AtomicU64::new(0);

/// Content of the `COMPLETE` marker in a run directory (#157): the run id and
/// the SHA-256 of `evidence/manifest.json`.
#[derive(Serialize)]
struct CompleteMarker<'a> {
    run_id: &'a str,
    manifest_sha256: String,
}

/// Validate an `-o` target at startup, before any job is submitted (#157):
/// the target must not be a directory, and its parent directory must exist
/// and be writable. The parent directory is probed with a temporary file so
/// the check is what the later copy will actually be allowed to do.
///
/// # Errors
///
/// Returns an error naming the target or its parent if any check fails.
pub fn validate_report_copy(path: &Path) -> Result<()> {
    if path.is_dir() {
        bail!("report copy target is a directory: {}", path.display());
    }
    let parent =
        path.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or_else(|| Path::new("."));
    let metadata = std::fs::metadata(parent).with_context(|| {
        format!("report copy parent directory does not exist: {}", parent.display())
    })?;
    if !metadata.is_dir() {
        bail!("report copy parent is not a directory: {}", parent.display());
    }
    let probe = parent.join(format!(
        ".sqt-write-check-{}-{}",
        std::process::id(),
        PROBE_SEQ.fetch_add(1, Ordering::Relaxed)
    ));
    match std::fs::OpenOptions::new().write(true).create_new(true).open(&probe) {
        Ok(file) => {
            drop(file);
            let _ = std::fs::remove_file(&probe);
            Ok(())
        }
        Err(e) => {
            bail!("report copy parent directory is not writable: {}: {e}", parent.display())
        }
    }
}

/// Persist each specification's constraint outcomes as evidence, write the
/// manifest, then write the report and the derived artefacts into the run
/// directory. `report_copy`, when given, receives a copy of `report.json` as
/// the last output.
///
/// A failed write does not stop the remaining outputs: every failure is
/// collected in `summary.output_errors`, which fails the gate, and the
/// `COMPLETE` marker is omitted. Evidence write failures recorded earlier in
/// `store` (Runner responses, discovered files) are included too.
#[expect(
    clippy::too_many_lines,
    reason = "one linear sequence of independent writes, each attempted even after an earlier failure (#157)"
)]
pub fn write_run_outputs(
    result: &mut RunResult,
    provenance: RunProvenance,
    store: &mut EvidenceStore,
    report_copy: Option<&Path>,
) -> (Report, RunOutputs) {
    let mut errors = store.take_failures();

    // The reproducibility indicator of each specification, combined over the
    // requirement's jobs exactly as the report has it (SRS-REL-004).
    let consistent = report::combined_result_consistent(&result.results);
    for (i, spec_result) in result.results.iter_mut().enumerate() {
        let uid = spec_result.spec.requirement_uid.clone();
        let workload = report::workload_name(&spec_result.spec.workload_type);
        let outcomes = report::spec_report(spec_result, consistent[i]);
        let evidence =
            OutcomeEvidence { schema_version: report::SCHEMA_VERSION, report: &outcomes };
        let mut details = std::collections::BTreeMap::new();
        details.insert("workload_type".to_owned(), workload.to_owned());
        let name = outcome_file_name(i + 1, &uid, spec_result.spec.fan_out.then_some(workload));
        match store.store_json(
            "outcomes",
            &name,
            &evidence,
            EvidenceMeta {
                kind: "constraint_outcomes",
                requirement_uid: Some(uid),
                details,
                ..EvidenceMeta::default()
            },
        ) {
            Ok(id) => spec_result.evidence.push(id),
            Err(e) => {
                let message = format!("cannot write outcomes evidence {name}: {e:#}");
                tracing::error!("{message}");
                errors.push(message);
            }
        }
    }
    // Representative workloads (SRS-FUNC-022): one outcome evidence file per
    // workload, like the per-specification outcomes.
    for (i, workload) in result.workloads.iter_mut().enumerate() {
        let report = report::workload_report(workload);
        let evidence = report::WorkloadOutcomeEvidence {
            schema_version: report::SCHEMA_VERSION,
            report: &report,
        };
        let mut details = std::collections::BTreeMap::new();
        details.insert(
            "workload_type".to_owned(),
            report::workload_name(&workload.workload.workload_type).to_owned(),
        );
        details.insert("workload_id".to_owned(), workload.workload.workload_id.clone());
        let name = format!("{:03}-workload-{}.json", i + 1, workload.workload.workload_id);
        match store.store_json(
            "outcomes",
            &name,
            &evidence,
            EvidenceMeta { kind: "workload_outcome", details, ..EvidenceMeta::default() },
        ) {
            Ok(id) => workload.evidence.push(id),
            Err(e) => {
                let message = format!("cannot write workload outcomes evidence {name}: {e:#}");
                tracing::error!("{message}");
                errors.push(message);
            }
        }
    }
    let manifest = match store.write_manifest() {
        Ok(id) => Some(id),
        Err(e) => {
            let message = format!("{e:#}");
            tracing::error!("{message}");
            errors.push(message);
            None
        }
    };

    let run_dir = store.run().path.clone();
    let mut rep = Report::from_run_result(result, provenance);
    rep.run_id = Some(store.run().id.clone());
    rep.evidence_manifest = manifest.map(str::to_owned);

    // The PDF and the traceability matrix are independent outputs: a failure
    // in one leaves the others attempted.
    let pdf_path = run_dir.join("report.pdf");
    if let Err(e) = report::write_pdf(&rep, &pdf_path) {
        let message = format!("{e:#}");
        tracing::error!("{message}");
        errors.push(message);
    }
    if let Some(ref req_set) = result.requirement_set {
        let matrix = traceability::build(&rep, req_set);
        if let Err(e) = traceability::write_json(&matrix, &run_dir.join("traceability.json")) {
            let message = format!("{e:#}");
            tracing::error!("{message}");
            errors.push(message);
        }
        if let Err(e) = traceability::write_text(&matrix, &run_dir.join("traceability.txt")) {
            let message = format!("{e:#}");
            tracing::error!("{message}");
            errors.push(message);
        }
    }

    // The report JSON carries the failures known so far (evidence, manifest,
    // PDF, traceability); failures of the remaining writes are still in the
    // terminal summary and the exit code.
    rep.summary.output_errors.clone_from(&errors);
    let report_json = run_dir.join("report.json");
    if let Err(e) = report::write_json(&rep, &report_json) {
        let message = format!("{e:#}");
        tracing::error!("{message}");
        errors.push(message);
    }

    let qdp = run_dir.join("qdp.zip");
    if let Err(e) = report::write_qdp(&run_dir) {
        let message = format!("{e:#}");
        tracing::error!("{message}");
        errors.push(message);
    }

    // The `-o` copy is done last: a failed copy never prevents any artefact
    // in the run directory from being written (#157).
    if let Some(copy) = report_copy
        && let Err(e) = copy_report(&report_json, copy)
    {
        let message = format!("{e:#}");
        tracing::error!("{message}");
        errors.push(message);
    }

    // The completion marker is the very last step, and only when every output
    // was written: a run directory without it is incomplete (#157).
    let complete = if errors.is_empty() {
        match write_complete_marker(store, &run_dir) {
            Ok(path) => Some(path),
            Err(e) => {
                let message = format!("{e:#}");
                tracing::error!("{message}");
                errors.push(message);
                None
            }
        }
    } else {
        None
    };

    rep.summary.output_errors = errors;
    (rep, RunOutputs { run_dir, report_json, qdp, complete })
}

/// Copy `src` to `dst` atomically, streaming the bytes.
fn copy_report(src: &Path, dst: &Path) -> Result<()> {
    crate::atomic::write_with(dst, |file| {
        let mut input = std::fs::File::open(src).map_err(|e| {
            std::io::Error::new(e.kind(), format!("cannot read {}: {e}", src.display()))
        })?;
        std::io::copy(&mut input, file).map(|_| ())
    })
    .with_context(|| format!("cannot copy report to {}", dst.display()))?;
    tracing::info!("Report copied to {}", dst.display());
    Ok(())
}

/// Write the `COMPLETE` completion marker into `run_dir` with the run id and
/// the SHA-256 of the evidence manifest (#157).
fn write_complete_marker(store: &EvidenceStore, run_dir: &Path) -> Result<PathBuf> {
    let manifest_path = run_dir.join(MANIFEST_ID);
    let manifest = std::fs::read(&manifest_path).with_context(|| {
        format!(
            "cannot read evidence manifest {} to write the completion marker",
            manifest_path.display()
        )
    })?;
    let marker = CompleteMarker { run_id: &store.run().id, manifest_sha256: sha256_hex(&manifest) };
    let json = serde_json::to_vec_pretty(&marker).context("cannot serialise completion marker")?;
    let path = run_dir.join(COMPLETE_MARKER);
    crate::atomic::write(&path, &json)
        .with_context(|| format!("cannot write completion marker {}", path.display()))?;
    Ok(path)
}

/// Lower-case hex SHA-256 of `data`.
fn sha256_hex(data: &[u8]) -> String {
    use sha2::Digest as _;
    use std::fmt::Write as _;
    sha2::Sha256::digest(data).iter().fold(String::with_capacity(64), |mut hex, b| {
        let _ = write!(hex, "{b:02x}");
        hex
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Verifies: SRS-FUNC-008, SRS-FUNC-019
    #[test]
    fn fanned_out_outcome_files_name_their_workload_type() {
        assert_eq!(outcome_file_name(1, "REQ-X", None), "001-REQ-X.json");
        assert_eq!(outcome_file_name(4, "REQ-X", Some("regression")), "004-REQ-X-regression.json");
    }

    /// Verifies: SRS-RES-001, SRS-FUNC-002
    #[test]
    fn report_copy_target_is_validated_against_its_parent_directory() {
        let dir = tempfile::tempdir().unwrap();
        let good = dir.path().join("report.json");
        assert!(validate_report_copy(&good).is_ok());

        let missing = dir.path().join("missing/report.json");
        let err = validate_report_copy(&missing).expect_err("a missing parent is refused");
        assert!(format!("{err:#}").contains("missing"), "{err:#}");

        let as_dir = dir.path().join("directory.json");
        std::fs::create_dir(&as_dir).unwrap();
        let err = validate_report_copy(&as_dir).expect_err("a directory target is refused");
        assert!(format!("{err:#}").contains("directory"), "{err:#}");

        let parent_file = dir.path().join("a-file");
        std::fs::write(&parent_file, b"x").unwrap();
        let err = validate_report_copy(&parent_file.join("report.json"))
            .expect_err("a file as parent is refused");
        assert!(format!("{err:#}").contains("not a directory"), "{err:#}");
    }
}
