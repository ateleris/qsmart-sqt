// SPDX-FileCopyrightText: 2026 Ateleris GmbH
// SPDX-License-Identifier: ESA-PL-permissive-2.4

//! The declared API profile (SRS-FUNC-021): a version-controllable artefact
//! enumerating the API elements inside the qualification boundary, with a
//! stable content-based identifier.
//!
//! The profile is an input of the qualification, not a description of the
//! SQT's capabilities: its element ids are opaque names. The Reporter neither
//! selects the API nor interprets the elements; it validates that specs only
//! exercise declared elements and records the profile, with its identifier, in
//! the evidence of every run.

use std::{
    collections::{BTreeMap, HashSet},
    path::{Path, PathBuf},
};

use anyhow::{Context, Result, bail};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::evidence::{EvidenceMeta, EvidenceStore};

/// The evidence kind of the copied API profile file.
pub const EVIDENCE_KIND: &str = "api_profile";

/// A declared API profile: its name, version and the API elements inside the
/// qualification boundary.
///
/// Unknown keys are refused, so a misspelt key (`element:` instead of
/// `elements:`) is a load error rather than an empty profile.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ApiProfile {
    /// Name of the API profile; must not be empty.
    #[schemars(length(min = 1), pattern(r"\S"))]
    pub name: String,
    /// Version of the API profile; must not be empty.
    #[schemars(length(min = 1), pattern(r"\S"))]
    pub version: String,
    /// API elements inside the qualification boundary; at least one, with
    /// unique, non-empty ids.
    #[schemars(length(min = 1))]
    pub elements: Vec<ApiElement>,
}

/// One API element of a declared profile. Its `id` is an opaque name the
/// Reporter compares with the `exercises` lists of the specifications.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ApiElement {
    /// Opaque element identifier; must not be empty and must be unique within
    /// the profile.
    #[schemars(length(min = 1), pattern(r"\S"))]
    pub id: String,
    /// Optional human-readable description of the element.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
}

/// An API profile loaded from a file, with its stable identifier and the exact
/// bytes read (the file copied into the run's evidence).
#[derive(Debug, Clone)]
pub struct LoadedApiProfile {
    /// The validated profile.
    pub profile: ApiProfile,
    /// Stable identifier: `sha256:<hex>` of the canonical JSON of the profile.
    pub id: String,
    /// The file the profile was loaded from.
    pub path: PathBuf,
    /// The file's exact bytes, as copied into the evidence.
    pub raw: Vec<u8>,
}

/// Validate a parsed API profile: non-empty name and version, at least one
/// element, and non-empty, unique element ids.
///
/// # Errors
///
/// Returns an error listing every violation.
pub fn validate_api_profile(profile: &ApiProfile) -> Result<()> {
    let mut errors = Vec::new();
    if profile.name.trim().is_empty() {
        errors.push("name in an API profile must not be empty".to_string());
    }
    if profile.version.trim().is_empty() {
        errors.push("version in an API profile must not be empty".to_string());
    }
    if profile.elements.is_empty() {
        errors.push("an API profile must declare at least one element".to_string());
    }
    let mut seen: HashSet<&str> = HashSet::new();
    for (i, element) in profile.elements.iter().enumerate() {
        if element.id.trim().is_empty() {
            errors.push(format!("elements[{i}].id in an API profile must not be empty"));
            continue;
        }
        if !seen.insert(element.id.as_str()) {
            errors.push(format!(
                "elements[{i}].id '{}' is a duplicate; element ids must be unique",
                element.id
            ));
        }
    }
    if !errors.is_empty() {
        bail!("invalid API profile:\n{}", errors.join("\n"));
    }
    Ok(())
}

/// Parse and validate an API profile from YAML text.
///
/// # Errors
///
/// Returns an error if the YAML is invalid, carries an unknown key, or fails
/// [`validate_api_profile`].
pub fn parse_api_profile(yaml: &str) -> Result<ApiProfile> {
    let profile: ApiProfile = serde_saphyr::from_str(yaml).context("parsing API profile YAML")?;
    validate_api_profile(&profile)?;
    Ok(profile)
}

/// Load and validate an API profile from a YAML file.
///
/// # Errors
///
/// Returns an error naming the file if it cannot be read, is not UTF-8, is not
/// valid YAML, or fails validation.
pub fn load_api_profile(path: &Path) -> Result<LoadedApiProfile> {
    let raw = std::fs::read(path)
        .with_context(|| format!("cannot read API profile '{}'", path.display()))?;
    let text = std::str::from_utf8(&raw)
        .with_context(|| format!("API profile '{}' is not UTF-8 text", path.display()))?;
    let profile = parse_api_profile(text)
        .with_context(|| format!("invalid API profile '{}'", path.display()))?;
    let id = profile_id(&profile);
    Ok(LoadedApiProfile { profile, id, path: path.to_path_buf(), raw })
}

/// The stable identifier of `profile`: `sha256:<hex>` of the canonical JSON
/// (RFC 8785) of the parsed profile, so formatting and comment changes do not
/// change it while any change to its content does.
pub fn profile_id(profile: &ApiProfile) -> String {
    let elements: Vec<serde_json::Value> = profile
        .elements
        .iter()
        .map(|element| {
            let mut object = serde_json::Map::new();
            object.insert("id".to_owned(), serde_json::Value::String(element.id.clone()));
            if let Some(description) = &element.description {
                object.insert(
                    "description".to_owned(),
                    serde_json::Value::String(description.clone()),
                );
            }
            serde_json::Value::Object(object)
        })
        .collect();
    let value = serde_json::json!({
        "name": profile.name,
        "version": profile.version,
        "elements": elements,
    });
    let canonical = sqt_types::canonical::canonical_json(&value);
    let digest = Sha256::digest(canonical.as_bytes());
    let hex = digest.iter().fold(String::with_capacity(64), |mut hex, byte| {
        use std::fmt::Write as _;
        let _ = write!(hex, "{byte:02x}");
        hex
    });
    format!("sha256:{hex}")
}

impl LoadedApiProfile {
    /// Copy the profile file byte for byte into the run's evidence, hashed in
    /// the manifest like every other evidence artefact (SRS-FUNC-021).
    ///
    /// # Errors
    ///
    /// Returns an error if the evidence file cannot be written.
    pub fn record_evidence(&self, store: &mut EvidenceStore) -> Result<String> {
        let file_name = self
            .path
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("api-profile.yaml")
            .to_owned();
        let mut details = BTreeMap::new();
        details.insert("profile_id".to_owned(), self.id.clone());
        details.insert("name".to_owned(), self.profile.name.clone());
        details.insert("version".to_owned(), self.profile.version.clone());
        details.insert("element_count".to_owned(), self.profile.elements.len().to_string());
        store.store(
            "api_profile",
            &file_name,
            &self.raw,
            EvidenceMeta { kind: EVIDENCE_KIND, details, ..EvidenceMeta::default() },
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const PROFILE: &str = r"
name: Example ML Inference API
version: 1.0.0
elements:
  - id: load_model
    description: Load a model
  - id: run_inference
";

    /// Verifies: SRS-FUNC-021
    #[test]
    fn valid_profile_loads_and_has_a_sha256_identifier() {
        let profile = parse_api_profile(PROFILE).expect("valid profile");
        assert_eq!(profile.name, "Example ML Inference API");
        assert_eq!(profile.version, "1.0.0");
        assert_eq!(profile.elements.len(), 2);
        assert_eq!(profile.elements[0].description.as_deref(), Some("Load a model"));
        let id = profile_id(&profile);
        assert!(id.starts_with("sha256:"), "{id}");
        assert_eq!(id.len(), "sha256:".len() + 64, "{id}");
        assert!(
            id["sha256:".len()..].chars().all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase())
        );
    }

    /// Verifies: SRS-FUNC-021
    #[test]
    fn invalid_profiles_are_refused_with_a_clear_message() {
        let cases = [
            (
                "duplicate element id",
                "name: P\nversion: '1'\nelements:\n  - id: a\n  - id: a\n",
                "duplicate",
            ),
            (
                "empty element id",
                "name: P\nversion: '1'\nelements:\n  - id: ''\n",
                "elements[0].id",
            ),
            (
                "blank element id",
                "name: P\nversion: '1'\nelements:\n  - id: '  '\n",
                "elements[0].id",
            ),
            ("no elements", "name: P\nversion: '1'\nelements: []\n", "at least one element"),
            ("empty name", "name: ''\nversion: '1'\nelements:\n  - id: a\n", "name"),
            ("blank version", "name: P\nversion: ' '\nelements:\n  - id: a\n", "version"),
            ("unknown key", "name: P\nversion: '1'\nelement:\n  - id: a\n", "unknown field"),
            (
                "unknown element key",
                "name: P\nversion: '1'\nelements:\n  - id: a\n    label: b\n",
                "unknown field",
            ),
        ];
        for (what, yaml, expected) in cases {
            let err = parse_api_profile(yaml).expect_err(what);
            let message = format!("{err:#}");
            assert!(message.contains(expected), "{what}: expected '{expected}' in {message}");
        }
    }

    /// Verifies: SRS-FUNC-021
    #[test]
    fn identifier_is_stable_under_reformatting_and_comments() {
        let compact = "name: Example ML Inference API\nversion: 1.0.0\nelements:\n  - id: \
                       load_model\n    description: Load a model\n  - id: run_inference\n";
        let reformatted = r#"
# A comment the identifier must not depend on.
elements:
  - description: "Load a model"
    id: "load_model"
  - id: run_inference
version: "1.0.0"
name: "Example ML Inference API"
"#;
        let a = profile_id(&parse_api_profile(compact).unwrap());
        let b = profile_id(&parse_api_profile(reformatted).unwrap());
        assert_eq!(a, b, "formatting, comments and key order must not change the id");
    }

    /// Verifies: SRS-FUNC-021
    #[test]
    fn identifier_changes_when_a_profile_element_changes() {
        let base = profile_id(&parse_api_profile(PROFILE).unwrap());
        let changed_id = profile_id(
            &parse_api_profile(&PROFILE.replace("run_inference", "run_inference_v2")).unwrap(),
        );
        let changed_description = profile_id(
            &parse_api_profile(&PROFILE.replace("Load a model", "Load a model file")).unwrap(),
        );
        let added =
            profile_id(&parse_api_profile(&format!("{PROFILE}  - id: free_model\n")).unwrap());
        for other in [changed_id, changed_description, added] {
            assert_ne!(base, other, "any content change must change the id");
        }
    }

    /// Verifies: SRS-FUNC-021
    #[test]
    fn load_from_a_file_keeps_the_exact_bytes_and_resolves_its_id() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("api-profile.yaml");
        std::fs::write(&path, format!("# header\n{PROFILE}")).unwrap();
        let loaded = load_api_profile(&path).unwrap();
        assert_eq!(loaded.raw, std::fs::read(&path).unwrap());
        assert_eq!(loaded.id, profile_id(&loaded.profile));
        assert_eq!(loaded.path, path);
    }
}
