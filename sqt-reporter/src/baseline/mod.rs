// SPDX-FileCopyrightText: 2026 Ateleris GmbH
// SPDX-License-Identifier: ESA-PL-permissive-2.4

//! `StrictDoc` requirement baseline checker (T-043).
//!
//! Fetches qualification documents from the Runner, parses ECSS `[REQUIREMENT]`
//! blocks, and matches them against the loaded test specs. Testable requirements
//! without a matching spec are UNCOVERED → non-zero exit before any jobs run.
//!
//! Requirements with `STATUS: Deleted` (case-insensitive, surrounding
//! whitespace ignored) are not part of the baseline any more: they are dropped
//! entirely, so they neither need a test specification nor appear in the
//! traceability matrix. The raw document stays preserved as evidence.

use std::collections::HashSet;

use anyhow::{Result, bail};
use base64::Engine as _;
use serde::Serialize;
use sqt_types::DocsResponse;

use crate::evidence::{EvidenceMeta, EvidenceStore};

/// One `[REQUIREMENT]` block from a Runner-declared `StrictDoc` document.
#[derive(Debug, Clone)]
pub struct Requirement {
    /// Requirement identifier (`UID:`).
    pub uid: String,
    /// Requirement title (`TITLE:`).
    pub title: String,
    /// Requirement status (`STATUS:`), as written in the document. A
    /// requirement whose status is `Deleted` is skipped by
    /// [`parse_requirements`].
    pub status: String,
    /// Verification methods from the `VERIFICATION_METHOD:` field (the
    /// project's `StrictDoc` grammar) or the older `VERIFICATION:` field.
    /// When a block has both, `VERIFICATION_METHOD` wins.
    pub verification_methods: Vec<String>,
}

impl Requirement {
    /// True if the verification methods include "Test" (case-insensitive).
    pub fn is_testable(&self) -> bool {
        self.verification_methods.iter().any(|m| m.trim().eq_ignore_ascii_case("test"))
    }

    /// True if the status is `Deleted` (case-insensitive, trimmed).
    ///
    /// A deleted requirement is withdrawn from the baseline, so
    /// [`parse_requirements`] drops it and it never reaches the coverage
    /// check or the traceability matrix.
    pub fn is_deleted(&self) -> bool {
        self.status.trim().eq_ignore_ascii_case("deleted")
    }
}

/// The Runner-declared requirements, split by how they are verified.
#[derive(Debug, Clone)]
pub struct RequirementSet {
    /// Requirements verified by test: each needs a test specification.
    pub testable: Vec<Requirement>,
    /// Requirements with another verification method, recorded as compliant by
    /// declaration.
    pub compliant_by_declaration: Vec<Requirement>,
    /// Requirements without a verification method.
    pub unclassified: Vec<Requirement>,
    /// UIDs declared more than once across the documents. Each duplicate is
    /// kept once in the classification above and recorded here, with a warning.
    pub duplicate_uids: Vec<String>,
}

impl RequirementSet {
    /// Number of distinct requirements in the set (duplicates counted once).
    pub fn total(&self) -> usize {
        self.testable.len() + self.compliant_by_declaration.len() + self.unclassified.len()
    }

    /// Whether the Runner declared no requirements at all. Empty discovery is
    /// decided by the requirement count, not by the document count: a
    /// document without `[REQUIREMENT]` blocks is an empty set too.
    pub fn is_empty(&self) -> bool {
        self.total() == 0
    }
}

/// What a run obtained from the Runner's discovery operation (SRS-FUNC-018),
/// as recorded in the report.
#[derive(Debug, Clone, Serialize)]
pub struct DiscoveryRecord {
    /// `obtained`, or `empty` when the Runner declared no requirement documents.
    pub status: &'static str,
    /// Evidence id of the raw `GET /api/v1/docs` response.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub response_evidence_id: Option<String>,
    /// The requirement documents served, each preserved as evidence.
    pub documents: Vec<DiscoveredFile>,
    /// The attachments served, each preserved as evidence.
    pub attachments: Vec<DiscoveredFile>,
    /// Number of requirements verified by test.
    pub testable: usize,
    /// Number of requirements with another verification method.
    pub compliant_by_declaration: usize,
    /// Number of requirements without a verification method.
    pub unclassified: usize,
    /// Requirement UIDs declared more than once across the documents; each
    /// kept as one requirement in the baseline and the matrix.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub duplicate_uids: Vec<String>,
}

/// One document or attachment served by the Runner, preserved verbatim.
#[derive(Debug, Clone, Serialize)]
pub struct DiscoveredFile {
    /// File name as served by the Runner.
    pub filename: String,
    /// Document title the Runner extracted, if any.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    /// MIME type of an attachment; `None` for a requirement document.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub content_type: Option<String>,
    /// Evidence id of the preserved file; `None` if it could not be written.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub evidence_id: Option<String>,
    /// Set when the file could not be preserved as served, e.g. invalid base64.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
}

/// Preserve every document and attachment of `docs` verbatim under
/// `evidence/discovery/` (attachments base64-decoded), and summarise the
/// discovery for the report. `response_evidence_id` is the raw response,
/// already persisted with the other Runner responses.
///
/// A file that cannot be written is an infrastructure failure, not a warning
/// (#157): its error is recorded in the store
/// ([`EvidenceStore::record_failure`]), the file is marked with a `note` in
/// the record, and the run continues so the remaining files are still kept.
pub fn record_discovery(
    docs: &DocsResponse,
    req_set: &RequirementSet,
    response_evidence_id: Option<String>,
    store: &mut EvidenceStore,
) -> DiscoveryRecord {
    let keep = |store: &mut EvidenceStore,
                folder: &str,
                name: &str,
                content: &[u8],
                kind: &'static str|
     -> std::result::Result<String, String> {
        store
            .store(folder, name, content, EvidenceMeta { kind, ..EvidenceMeta::default() })
            .map_err(|e| {
                let message = format!("cannot preserve discovered file {name}: {e:#}");
                tracing::error!("{message}");
                store.record_failure(message.clone());
                message
            })
    };

    let documents = docs
        .documents
        .iter()
        .map(|doc| {
            let (evidence_id, note) = match keep(
                store,
                "discovery/documents",
                &doc.filename,
                doc.content.as_bytes(),
                "discovery_document",
            ) {
                Ok(id) => (Some(id), None),
                Err(message) => (None, Some(message)),
            };
            DiscoveredFile {
                filename: doc.filename.clone(),
                title: doc.title.clone(),
                content_type: None,
                evidence_id,
                note,
            }
        })
        .collect();

    let attachments = docs
        .attachments
        .iter()
        .map(|att| {
            let (content, mut note) =
                match base64::engine::general_purpose::STANDARD.decode(&att.data) {
                    Ok(bytes) => (bytes, None),
                    Err(e) => (
                        att.data.clone().into_bytes(),
                        Some(format!("not valid base64 ({e}); kept as served")),
                    ),
                };
            let evidence_id = match keep(
                store,
                "discovery/attachments",
                &att.filename,
                &content,
                "discovery_attachment",
            ) {
                Ok(id) => Some(id),
                Err(message) => {
                    note = Some(match note {
                        Some(existing) => format!("{existing}; {message}"),
                        None => message,
                    });
                    None
                }
            };
            DiscoveredFile {
                filename: att.filename.clone(),
                title: None,
                content_type: Some(att.content_type.clone()),
                evidence_id,
                note,
            }
        })
        .collect();

    DiscoveryRecord {
        status: if req_set.is_empty() { "empty" } else { "obtained" },
        response_evidence_id,
        documents,
        attachments,
        testable: req_set.testable.len(),
        compliant_by_declaration: req_set.compliant_by_declaration.len(),
        unclassified: req_set.unclassified.len(),
        duplicate_uids: req_set.duplicate_uids.clone(),
    }
}

/// Parse `StrictDoc` documents from `DocsResponse`.
/// Extracts `[REQUIREMENT]` blocks and classifies them.
///
/// A requirement with `STATUS: Deleted` is dropped: it is not testable, not
/// compliant by declaration and not unclassified, so it is never reported as
/// UNCOVERED and never enters the traceability matrix (SRS-FUNC-018).
pub fn parse_requirements(docs: &DocsResponse) -> RequirementSet {
    let mut testable = Vec::new();
    let mut by_declaration = Vec::new();
    let mut unclassified = Vec::new();
    let mut duplicate_uids = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    let mut deleted = 0usize;

    for doc in &docs.documents {
        for req in parse_document(&doc.content) {
            if req.uid.is_empty() {
                continue;
            }
            if req.is_deleted() {
                deleted += 1;
                continue;
            }
            if !seen.insert(req.uid.clone()) {
                if !duplicate_uids.contains(&req.uid) {
                    tracing::warn!(
                        uid = %req.uid,
                        filename = %doc.filename,
                        "duplicate requirement UID; keeping the first definition only"
                    );
                    duplicate_uids.push(req.uid.clone());
                }
                continue;
            }
            if req.is_testable() {
                testable.push(req);
            } else if !req.verification_methods.is_empty() {
                by_declaration.push(req);
            } else {
                unclassified.push(req);
            }
        }
    }

    if deleted > 0 {
        tracing::info!(deleted, "skipped requirements with STATUS: Deleted");
    }

    RequirementSet {
        testable,
        compliant_by_declaration: by_declaration,
        unclassified,
        duplicate_uids,
    }
}

/// Parse `[REQUIREMENT]` blocks from a single `StrictDoc` document string.
fn parse_document(content: &str) -> Vec<Requirement> {
    let mut requirements = Vec::new();
    let mut in_requirement = false;
    // Whether the current block had a VERIFICATION_METHOD field.
    let mut has_method_field = false;
    let mut current = Requirement {
        uid: String::new(),
        title: String::new(),
        status: String::new(),
        verification_methods: Vec::new(),
    };

    for line in content.lines() {
        let trimmed = line.trim();

        if trimmed == "[REQUIREMENT]" || trimmed == "[COMPOSITE_REQUIREMENT]" {
            if in_requirement && !current.uid.is_empty() {
                requirements.push(current.clone());
            }
            current = Requirement {
                uid: String::new(),
                title: String::new(),
                status: String::new(),
                verification_methods: Vec::new(),
            };
            in_requirement = true;
            has_method_field = false;
            continue;
        }

        // Block boundary: start of a non-requirement block ends the current requirement.
        if trimmed.starts_with('[') && trimmed.ends_with(']') && in_requirement {
            if !current.uid.is_empty() {
                requirements.push(current.clone());
            }
            current = Requirement {
                uid: String::new(),
                title: String::new(),
                status: String::new(),
                verification_methods: Vec::new(),
            };
            in_requirement = false;
            continue;
        }

        if !in_requirement {
            continue;
        }

        if let Some(val) = trimmed.strip_prefix("UID:") {
            current.uid = val.trim().to_string();
        } else if let Some(val) = trimmed.strip_prefix("TITLE:") {
            current.title = val.trim().to_string();
        } else if let Some(val) = trimmed.strip_prefix("STATUS:") {
            current.status = val.trim().to_string();
        } else if let Some(val) = trimmed.strip_prefix("VERIFICATION_METHOD:") {
            current.verification_methods = split_methods(val);
            has_method_field = true;
        } else if let Some(val) = trimmed.strip_prefix("VERIFICATION:")
            && !has_method_field
        {
            current.verification_methods = split_methods(val);
        }
    }

    if in_requirement && !current.uid.is_empty() {
        requirements.push(current);
    }

    requirements
}

/// The comma-separated values of a verification field.
fn split_methods(val: &str) -> Vec<String> {
    val.split(',').map(|s| s.trim().to_string()).filter(|s| !s.is_empty()).collect()
}

/// The testable requirements the Runner declared that no specification
/// covers, in the order the Runner declared them (SRS-FUNC-018).
pub fn uncovered<'a>(requirement_set: &'a RequirementSet, spec_uids: &[String]) -> Vec<&'a str> {
    requirement_set
        .testable
        .iter()
        .filter(|r| !spec_uids.contains(&r.uid))
        .map(|r| r.uid.as_str())
        .collect()
}

/// Check that every testable requirement has a matching spec.
///
/// Returns `Ok(())` if all testable requirements are covered.
///
/// # Errors
///
/// Returns an error listing all UNCOVERED UIDs when any testable requirement
/// has no matching spec.
pub fn check_coverage(requirement_set: &RequirementSet, spec_uids: &[String]) -> Result<()> {
    let uncovered = uncovered(requirement_set, spec_uids);
    if !uncovered.is_empty() {
        bail!("UNCOVERED requirements (testable but no matching spec): {}", uncovered.join(", "));
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use sqt_types::{DocsResponse, StrictdocDocument};

    use super::*;

    fn make_docs(content: &str) -> DocsResponse {
        DocsResponse {
            documents: vec![StrictdocDocument {
                filename: "test.sdoc".to_string(),
                title: None,
                content: content.to_string(),
            }],
            attachments: vec![],
        }
    }

    const MULTI_REQ_DOC: &str = "\
[DOCUMENT]
TITLE: Test Document

[SECTION]
TITLE: Section 1

[REQUIREMENT]
UID: REQ-001
TITLE: First requirement
STATUS: Active
VERIFICATION: Test

[REQUIREMENT]
UID: REQ-002
TITLE: Second requirement
STATUS: Active
VERIFICATION: Analysis

[REQUIREMENT]
UID: REQ-003
TITLE: Third requirement
STATUS: Active
VERIFICATION: Test, Review

[REQUIREMENT]
UID: REQ-004
TITLE: Unclassified requirement
STATUS: Draft
";

    /// Verifies: SRS-FUNC-018
    #[test]
    fn parse_requirements_multi_doc() {
        let docs = make_docs(MULTI_REQ_DOC);
        let set = parse_requirements(&docs);

        // REQ-001 and REQ-003 are testable (contain "Test")
        assert_eq!(set.testable.len(), 2, "expected 2 testable requirements");
        let testable_uids: Vec<&str> = set.testable.iter().map(|r| r.uid.as_str()).collect();
        assert!(testable_uids.contains(&"REQ-001"));
        assert!(testable_uids.contains(&"REQ-003"));

        // REQ-002 is compliant by declaration (Analysis only)
        assert_eq!(set.compliant_by_declaration.len(), 1);
        assert_eq!(set.compliant_by_declaration[0].uid, "REQ-002");

        // REQ-004 has no VERIFICATION — unclassified
        assert_eq!(set.unclassified.len(), 1);
        assert_eq!(set.unclassified[0].uid, "REQ-004");
    }

    /// Verifies: SRS-FUNC-018
    #[test]
    fn verification_method_field_of_the_project_grammar_is_read() {
        let docs = make_docs(
            "[DOCUMENT]
TITLE: SRS

[REQUIREMENT]
UID: SRS-A
VERIFICATION_METHOD: Test

[REQUIREMENT]
UID: SRS-B
VERIFICATION_METHOD: Review_of_Design, Inspection

[REQUIREMENT]
UID: SRS-C
VERIFICATION: Analysis
VERIFICATION_METHOD: Test

[REQUIREMENT]
UID: SRS-D
VERIFICATION_METHOD: Test
VERIFICATION: Analysis
",
        );
        let set = parse_requirements(&docs);
        let uids = |rs: &[Requirement]| rs.iter().map(|r| r.uid.clone()).collect::<Vec<_>>();
        assert_eq!(uids(&set.testable), ["SRS-A", "SRS-C", "SRS-D"], "VERIFICATION_METHOD wins");
        assert_eq!(uids(&set.compliant_by_declaration), ["SRS-B"]);
        assert!(set.unclassified.is_empty());
        assert_eq!(
            set.compliant_by_declaration[0].verification_methods,
            ["Review_of_Design", "Inspection"]
        );
    }

    /// Verifies: SRS-FUNC-018
    #[test]
    fn is_testable_true_for_test_verification() {
        let req = Requirement {
            uid: "REQ-X".to_string(),
            title: String::new(),
            status: String::new(),
            verification_methods: vec!["Test".to_string()],
        };
        assert!(req.is_testable());
    }

    /// Verifies: SRS-FUNC-018
    #[test]
    fn is_testable_case_insensitive() {
        let req = Requirement {
            uid: "REQ-X".to_string(),
            title: String::new(),
            status: String::new(),
            verification_methods: vec!["TEST".to_string()],
        };
        assert!(req.is_testable());
    }

    /// Verifies: SRS-FUNC-018
    #[test]
    fn is_testable_false_for_analysis_verification() {
        let req = Requirement {
            uid: "REQ-X".to_string(),
            title: String::new(),
            status: String::new(),
            verification_methods: vec!["Analysis".to_string()],
        };
        assert!(!req.is_testable());
    }

    /// Verifies: SRS-FUNC-018
    #[test]
    fn check_coverage_passes_when_all_covered() {
        let docs = make_docs(MULTI_REQ_DOC);
        let set = parse_requirements(&docs);
        let spec_uids = vec!["REQ-001".to_string(), "REQ-003".to_string(), "REQ-EXTRA".to_string()];
        assert!(check_coverage(&set, &spec_uids).is_ok());
    }

    /// Verifies: SRS-FUNC-018
    #[test]
    fn check_coverage_fails_with_correct_uids_when_uncovered() {
        let docs = make_docs(MULTI_REQ_DOC);
        let set = parse_requirements(&docs);
        // Only cover REQ-001, leave REQ-003 uncovered
        let spec_uids = vec!["REQ-001".to_string()];
        let err = check_coverage(&set, &spec_uids).unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("UNCOVERED"), "error must mention UNCOVERED: {msg}");
        assert!(msg.contains("REQ-003"), "error must list REQ-003: {msg}");
        assert!(!msg.contains("REQ-001"), "covered UID must not appear in error: {msg}");
    }

    /// Verifies: SRS-FUNC-018
    #[test]
    fn empty_documents_gives_empty_requirement_set() {
        let docs = DocsResponse { documents: vec![], attachments: vec![] };
        let set = parse_requirements(&docs);
        assert!(set.testable.is_empty());
        assert!(set.compliant_by_declaration.is_empty());
        assert!(set.unclassified.is_empty());
    }

    /// Verifies: SRS-FUNC-018
    #[test]
    fn requirement_without_uid_is_skipped() {
        let content = "\
[REQUIREMENT]
TITLE: No UID requirement
STATUS: Active
VERIFICATION: Test
";
        let docs = make_docs(content);
        let set = parse_requirements(&docs);
        assert!(set.testable.is_empty(), "requirement without UID must be skipped");
        assert!(set.unclassified.is_empty());
    }

    /// Fixture of the tests below: a deleted, testable requirement next to a
    /// live one. SRS-IF-004 in the real SRS has exactly this shape.
    const DELETED_REQ_DOC: &str = "\
[DOCUMENT]
TITLE: SRS

[REQUIREMENT]
UID: SRS-IF-003
TITLE: Live requirement
STATUS: Active
VERIFICATION_METHOD: Test

[REQUIREMENT]
UID: SRS-IF-004
TITLE: Withdrawn requirement
STATUS: Deleted
VERIFICATION_METHOD: Test

[REQUIREMENT]
UID: SRS-IF-005
TITLE: Withdrawn, non-testable
STATUS: Deleted
VERIFICATION_METHOD: Inspection

[REQUIREMENT]
UID: SRS-IF-006
TITLE: Withdrawn, unclassified
STATUS: Deleted
";

    /// Verifies: SRS-FUNC-018
    #[test]
    fn deleted_requirement_is_skipped() {
        let set = parse_requirements(&make_docs(DELETED_REQ_DOC));
        let uids = |rs: &[Requirement]| rs.iter().map(|r| r.uid.clone()).collect::<Vec<_>>();
        // A deleted requirement is neither testable, compliant by declaration
        // nor unclassified - it is dropped from every bucket.
        assert_eq!(uids(&set.testable), ["SRS-IF-003"], "only the live requirement is testable");
        assert!(set.compliant_by_declaration.is_empty());
        assert!(set.unclassified.is_empty());
    }

    /// Verifies: SRS-FUNC-018
    #[test]
    fn deleted_status_is_case_insensitive_and_trimmed() {
        for status in ["Deleted", "deleted", "DELETED", "  Deleted  "] {
            let content =
                format!("[REQUIREMENT]\nUID: REQ-DEL\nSTATUS: {status}\nVERIFICATION: Test\n");
            let set = parse_requirements(&make_docs(&content));
            assert!(set.testable.is_empty(), "STATUS: {status:?} must be treated as deleted");
        }
    }

    /// Verifies: SRS-FUNC-018, SRS-OPS-001
    #[test]
    fn check_coverage_passes_despite_uncovered_deleted_requirement() {
        let set = parse_requirements(&make_docs(DELETED_REQ_DOC));
        // No spec exists for SRS-IF-004/005/006; the run must still pass
        // because the deleted requirements are not testable.
        let spec_uids = vec!["SRS-IF-003".to_string()];
        check_coverage(&set, &spec_uids).expect("deleted requirements must not be UNCOVERED");
    }

    /// Verifies: SRS-FUNC-018
    #[test]
    fn is_deleted_matches_deleted_status_only() {
        let with_status = |status: &str| Requirement {
            uid: "REQ-X".to_string(),
            title: String::new(),
            status: status.to_string(),
            verification_methods: vec![],
        };
        assert!(with_status("Deleted").is_deleted());
        assert!(with_status(" Deleted ").is_deleted());
        assert!(!with_status("Active").is_deleted());
        assert!(!with_status("Draft").is_deleted());
        assert!(!with_status("").is_deleted());
    }

    /// Verifies: SRS-FUNC-018
    #[test]
    fn composite_requirement_is_parsed() {
        let content = "\
[COMPOSITE_REQUIREMENT]
UID: CREQ-001
TITLE: Composite
VERIFICATION: Test
";
        let docs = make_docs(content);
        let set = parse_requirements(&docs);
        assert_eq!(set.testable.len(), 1);
        assert_eq!(set.testable[0].uid, "CREQ-001");
    }

    /// Verifies: SRS-FUNC-018
    #[test]
    fn duplicate_requirement_uid_is_kept_once_and_recorded() {
        let docs = DocsResponse {
            documents: vec![
                StrictdocDocument {
                    filename: "srs-a.sdoc".into(),
                    title: None,
                    content: "[REQUIREMENT]\nUID: REQ-DUP\nTITLE: First\nVERIFICATION: Test\n"
                        .into(),
                },
                StrictdocDocument {
                    filename: "srs-b.sdoc".into(),
                    title: None,
                    content: "[REQUIREMENT]\nUID: REQ-DUP\nTITLE: Second\nVERIFICATION: Test\n"
                        .into(),
                },
            ],
            attachments: vec![],
        };
        let set = parse_requirements(&docs);
        assert_eq!(set.total(), 1, "a duplicate UID is one requirement");
        assert_eq!(set.testable.len(), 1);
        assert_eq!(set.testable[0].title, "First", "the first definition wins");
        assert_eq!(set.duplicate_uids, ["REQ-DUP"]);
        let dir = tempfile::tempdir().unwrap();
        let mut store = EvidenceStore::new(crate::evidence::RunDir::create(dir.path()).unwrap())
            .expect("evidence store");
        let discovery = record_discovery(&docs, &set, None, &mut store);
        assert_eq!(discovery.duplicate_uids, ["REQ-DUP"]);
        assert_eq!(discovery.testable, 1);
    }

    /// Verifies: SRS-FUNC-018
    #[test]
    fn a_document_without_requirements_is_an_empty_requirement_set() {
        let docs = make_docs("[DOCUMENT]\nTITLE: Empty\n");
        let set = parse_requirements(&docs);
        assert!(set.is_empty(), "empty set is decided by the requirement count");
        let dir = tempfile::tempdir().unwrap();
        let mut store = EvidenceStore::new(crate::evidence::RunDir::create(dir.path()).unwrap())
            .expect("evidence store");
        let discovery = record_discovery(&docs, &set, None, &mut store);
        assert_eq!(discovery.status, "empty");
    }

    /// Verifies: SRS-FUNC-018
    #[test]
    fn requirement_at_end_of_file_is_captured() {
        // Ensure the final requirement (no trailing block marker) is included.
        let content = "\
[REQUIREMENT]
UID: REQ-LAST
VERIFICATION: Test
";
        let docs = make_docs(content);
        let set = parse_requirements(&docs);
        assert_eq!(set.testable.len(), 1);
        assert_eq!(set.testable[0].uid, "REQ-LAST");
    }
}
