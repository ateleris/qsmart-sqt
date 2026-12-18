// SPDX-FileCopyrightText: 2026 Ateleris GmbH
// SPDX-License-Identifier: ESA-PL-permissive-2.4

//! The structure of `sqt-reporter.yaml` and its validation.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use schemars::JsonSchema;
use serde::Deserialize;

/// The whole configuration of a qualification run (SRS-FUNC-001).
///
/// Unknown keys are refused at every level: a misspelt key is a load error
/// naming the key, never silently ignored.
#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SqtConfig {
    /// Project identity, stamped into the report.
    pub project: ProjectConfig,
    /// The test specification files to load.
    pub test_specs: TestSpecsConfig,
    /// Optional declared API profile (SRS-FUNC-021): path to the profile YAML
    /// file, relative to the configuration file like the spec files. Without
    /// it no profile is recorded and specifications must not use `exercises`.
    #[serde(default)]
    pub api_profile: Option<PathBuf>,
    /// The loaded API profile, filled by validation from `api_profile`.
    #[serde(skip)]
    #[schemars(skip)]
    pub api_profile_loaded: Option<crate::api_profile::LoadedApiProfile>,
    /// Runner endpoint, authentication, concurrency, timeouts and retry.
    pub runner: RunnerConfig,
    /// Representative workloads of the ML Space Profile the run executes
    /// (SRS-FUNC-022): the built-in set, narrowed or turned off, plus the
    /// project's own workload files. Absent means no workloads.
    #[serde(default)]
    pub workloads: WorkloadsConfig,
    /// The workloads selected by `workloads`, loaded and validated by
    /// `validate`.
    #[serde(skip)]
    #[schemars(skip)]
    pub workloads_loaded: Vec<crate::workloads::Workload>,
    /// Where the run outputs go.
    pub report: ReportConfig,
}

/// The `workloads:` block of the Reporter configuration (SRS-FUNC-022).
///
/// When the key is absent, no workload runs: existing configurations and runs
/// stay unchanged. `builtin: all` runs the representative workload delivered
/// with the SQT for every workload type of the ML Space Profile; a list of
/// workload types narrows it; `none` turns it off. `extra` adds project
/// workload files in the same format.
#[derive(Debug, Clone, Default, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct WorkloadsConfig {
    /// Built-in representative workloads: `all`, `none` (default), or a list
    /// of workload types (a subset of the ML Space Profile); an unknown
    /// workload type is refused.
    #[serde(default)]
    #[schemars(with = "BuiltinWorkloadsSchema")]
    pub builtin: BuiltinWorkloads,
    /// Project workload files, same format as the built-in ones (a workload
    /// file carries `workload_id`, not `requirement_uid`). Relative paths
    /// resolve against the configuration file's directory.
    #[serde(default)]
    pub extra: Vec<PathBuf>,
}

/// Which built-in representative workloads run (SRS-FUNC-022).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum BuiltinWorkloads {
    /// No built-in workload (the default when `workloads` or `builtin` is
    /// absent).
    #[default]
    None,
    /// Every workload type of the ML Space Profile.
    All,
    /// Only the listed workload types.
    Types(Vec<sqt_types::WorkloadType>),
}

impl<'de> Deserialize<'de> for BuiltinWorkloads {
    fn deserialize<D>(deserializer: D) -> std::result::Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let value = serde_json::Value::deserialize(deserializer)?;
        match value {
            serde_json::Value::String(mode) => match mode.as_str() {
                "all" => Ok(Self::All),
                "none" => Ok(Self::None),
                other => Err(serde::de::Error::custom(format!(
                    "unknown workloads.builtin value '{other}'; write `all`, `none` or a list of \
                     workload types (object_detection, image_classification, \
                     pixel_segmentation, classification, regression, time_series_forecasting)"
                ))),
            },
            serde_json::Value::Array(items) => {
                let mut types = Vec::with_capacity(items.len());
                for item in items {
                    let name = item.as_str().ok_or_else(|| {
                        serde::de::Error::custom(
                            "workloads.builtin list must hold workload type names",
                        )
                    })?;
                    let workload_type: sqt_types::WorkloadType =
                        serde_json::from_value(serde_json::Value::String(name.to_owned()))
                            .map_err(|e| {
                                serde::de::Error::custom(format!(
                                    "unknown workload type '{name}' in workloads.builtin: {e}"
                                ))
                            })?;
                    if !types.contains(&workload_type) {
                        types.push(workload_type);
                    }
                }
                Ok(Self::Types(types))
            }
            other => Err(serde::de::Error::custom(format!(
                "workloads.builtin must be `all`, `none` or a list of workload types, got {other}"
            ))),
        }
    }
}

/// JSON Schema shape of [`BuiltinWorkloads`]: the string `all` or `none`, or
/// an array of workload types.
#[derive(JsonSchema)]
#[serde(untagged)]
#[expect(dead_code, reason = "schema-only shape, never constructed")]
enum BuiltinWorkloadsSchema {
    /// `all` or `none`.
    Mode(BuiltinModeSchema),
    /// A list of workload types.
    Types(Vec<WorkloadTypeSchema>),
}

/// JSON Schema shape of one workload type name.
#[derive(JsonSchema)]
#[serde(rename_all = "snake_case")]
#[expect(dead_code, reason = "schema-only shape, never constructed")]
enum WorkloadTypeSchema {
    /// Object detection.
    ObjectDetection,
    /// Image classification.
    ImageClassification,
    /// Pixel segmentation.
    PixelSegmentation,
    /// Classification.
    Classification,
    /// Regression.
    Regression,
    /// Time-series forecasting.
    TimeSeriesForecasting,
}

/// JSON Schema shape of the `all` / `none` values of [`BuiltinWorkloads`].
#[derive(JsonSchema)]
#[serde(rename_all = "lowercase")]
#[expect(dead_code, reason = "schema-only shape, never constructed")]
enum BuiltinModeSchema {
    /// Every workload type of the ML Space Profile.
    All,
    /// No built-in workload.
    None,
}

/// Project identity, stamped into the report (SRS-DATA-003).
#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ProjectConfig {
    /// Project name; must not be empty.
    #[schemars(length(min = 1))]
    pub name: String,
    /// Project version string; must not be empty.
    #[schemars(length(min = 1))]
    pub version: String,
}

/// The test specification files to load, in order (SRS-MAINT-002).
#[derive(Debug, Clone, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct TestSpecsConfig {
    /// One or more spec files (`*.sqt.yaml`). Relative paths resolve against
    /// the configuration file's directory. Each file is loaded explicitly;
    /// there is no directory scan.
    #[schemars(length(min = 1))]
    pub files: Vec<PathBuf>,
}

/// The `runner:` block: how to reach the Runner and how to pace the jobs.
#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct RunnerConfig {
    /// Base URL of the Runner; `http://` only to a Runner on the local host,
    /// `https://` otherwise (SRS-IF-010). Must start with `http://` or
    /// `https://`.
    #[schemars(pattern(r"^[Hh][Tt][Tt][Pp][Ss]?://"))]
    pub url: String,
    /// Name of the environment variable holding the bearer token (SRS-IF-006);
    /// omit to run unauthenticated. The variable must be set and non-empty at
    /// load time.
    #[schemars(length(min = 1))]
    pub token_env: Option<String>,
    /// Upper bound on jobs in flight at once (SRS-PERF-002); at least 1,
    /// default 8. The Reporter never keeps more jobs in flight than the bound
    /// the Runner declares in `/version`, so a serial Runner gets one job at a
    /// time even when more are configured.
    #[serde(default = "default_max_concurrent_jobs")]
    #[schemars(range(min = 1), extend("x-unit" = "jobs"))]
    pub max_concurrent_jobs: u32,
    /// Default per-job timeout in seconds, for specifications that set none
    /// (SRS-PERF-004); `1..=31_536_000`, default 300.
    #[serde(default = "default_job_timeout_secs")]
    #[schemars(range(min = 1, max = LONG_DURATION_LIMIT_SECS), extend("x-unit" = "s"))]
    pub job_timeout_secs: u64,
    /// Retries after a transient Runner error (SRS-FUNC-020); 0 to 10,
    /// default 3.
    #[serde(default = "default_retry_max")]
    #[schemars(range(min = 0, max = RETRY_MAX_LIMIT), extend("x-unit" = "retries"))]
    pub retry_max: u32,
    /// Back-off in seconds before the first retry, doubling for each further
    /// retry; 0 to 60, default 1.
    #[serde(default = "default_retry_backoff_initial_secs")]
    #[schemars(range(min = 0, max = RETRY_BACKOFF_INITIAL_LIMIT_SECS), extend("x-unit" = "s"))]
    pub retry_backoff_initial_secs: u64,
    /// Delay in seconds before the first job-status poll, doubling each poll
    /// (SRS-PERF-003); 1..=3600, default 1.
    #[serde(default = "default_poll_interval_initial_secs")]
    #[schemars(range(min = 1, max = POLL_INTERVAL_LIMIT_SECS), extend("x-unit" = "s"))]
    pub poll_interval_initial_secs: u64,
    /// Upper bound in seconds for the delay between polls; at most 3600,
    /// default 30. Must be at least `poll_interval_initial_secs`.
    #[serde(default = "default_poll_interval_max_secs")]
    #[schemars(range(min = 1, max = POLL_INTERVAL_LIMIT_SECS), extend("x-unit" = "s"))]
    pub poll_interval_max_secs: u64,
    /// Idle timeout in seconds for one HTTP request to the Runner: the
    /// longest the client waits for the response headers and between body
    /// chunks (#156). Not a bound on the whole body, so a large but steadily
    /// streaming response succeeds. `1..=600`, default 30.
    #[serde(default = "default_request_timeout_secs")]
    #[schemars(range(min = 1, max = REQUEST_TIMEOUT_LIMIT_SECS), extend("x-unit" = "s"))]
    pub request_timeout_secs: u64,
    /// Upper bound in bytes on any Runner response body the Reporter reads
    /// (#156). A larger body fails the request with an infrastructure error
    /// naming the limit instead of being buffered without bound.
    /// `1..=4294967296`, default 268435456 (256 MiB).
    #[serde(default = "default_max_response_bytes")]
    #[schemars(range(min = 1, max = MAX_RESPONSE_BYTES_LIMIT), extend("x-unit" = "bytes"))]
    pub max_response_bytes: u64,
    /// Upper bound in seconds on the time a job may wait in the Runner's
    /// queue before it starts; counted apart from its execution, which the
    /// job's timeout bounds (#68). `1..=31_536_000`, default 3600.
    #[serde(default = "default_queue_timeout_secs")]
    #[schemars(range(min = 1, max = LONG_DURATION_LIMIT_SECS), extend("x-unit" = "s"))]
    pub queue_timeout_secs: u64,
    /// Upper bound in seconds on the Reporter's own wait for a job that has
    /// started (#115): a safety net for a Runner that stops progressing, not a
    /// run bound. The Runner bounds every phase itself (the binary's runs by
    /// `timeout_secs`, build by `compile_timeout_secs`, each tool by its own
    /// timeout) and ends an overlong job `timed_out`; when this is reached the
    /// Reporter cancels the job on the Runner instead of walking away. Set it
    /// generously above the sum of those bounds; `1..=31_536_000`, default
    /// 14400 (4 h).
    #[serde(default = "default_job_safety_timeout_secs")]
    #[schemars(range(min = 1, max = LONG_DURATION_LIMIT_SECS), extend("x-unit" = "s"))]
    pub job_safety_timeout_secs: u64,
    /// PEM file with the CA certificate(s) to trust, in addition to the
    /// public roots, when verifying an `https://` Runner's certificate: for a
    /// Runner whose certificate comes from a private CA (SRS-IF-010). Relative
    /// to the configuration file. Certificates are always verified. Only
    /// valid together with an `https://` `runner.url`.
    #[serde(default)]
    pub ca_cert: Option<PathBuf>,
}

fn default_max_concurrent_jobs() -> u32 {
    8
}
fn default_job_timeout_secs() -> u64 {
    300
}
fn default_retry_max() -> u32 {
    3
}
fn default_retry_backoff_initial_secs() -> u64 {
    1
}
fn default_poll_interval_initial_secs() -> u64 {
    1
}
fn default_poll_interval_max_secs() -> u64 {
    30
}
fn default_request_timeout_secs() -> u64 {
    30
}
fn default_max_response_bytes() -> u64 {
    256 * 1024 * 1024
}
fn default_queue_timeout_secs() -> u64 {
    3600
}
fn default_job_safety_timeout_secs() -> u64 {
    14_400
}

/// Upper bound on `runner.retry_max`: bounded retry (SRS-FUNC-020).
const RETRY_MAX_LIMIT: u32 = 10;
/// Upper bound on `runner.retry_backoff_initial_secs`.
const RETRY_BACKOFF_INITIAL_LIMIT_SECS: u64 = 60;
/// Upper bound on `runner.request_timeout_secs`.
const REQUEST_TIMEOUT_LIMIT_SECS: u64 = 600;
/// Upper bound on `runner.max_response_bytes`: four GiB.
const MAX_RESPONSE_BYTES_LIMIT: u64 = 4 * 1024 * 1024 * 1024;
/// Upper bound on the poll interval settings (`poll_interval_initial_secs`,
/// `poll_interval_max_secs`): one hour between polls.
const POLL_INTERVAL_LIMIT_SECS: u64 = 3600;
/// Upper bound on the long duration settings (`job_timeout_secs`,
/// `queue_timeout_secs`, `job_safety_timeout_secs`): one year. Absurd values
/// are refused at validation (SRS-FUNC-002); the client also guards its
/// deadlines with `checked_add` (#154).
const LONG_DURATION_LIMIT_SECS: u64 = 365 * 24 * 3600;

impl RunnerConfig {
    /// The PEM bytes of `ca_cert`, if one is configured.
    ///
    /// # Errors
    ///
    /// Returns an error naming `runner.ca_cert` if the file cannot be read or
    /// holds no certificate the TLS client accepts as a trust anchor.
    pub fn ca_cert_pem(&self) -> Result<Option<Vec<u8>>> {
        let Some(path) = &self.ca_cert else { return Ok(None) };
        let pem = std::fs::read(path)
            .with_context(|| format!("runner.ca_cert: cannot read {}", path.display()))?;
        check_pem_certificate(&pem).with_context(|| {
            format!("runner.ca_cert: {} is not a PEM certificate", path.display())
        })?;
        Ok(Some(pem))
    }

    fn validate_ranges(&self) -> Result<()> {
        if self.max_concurrent_jobs == 0 {
            bail!("runner.max_concurrent_jobs must be at least 1");
        }
        if !(1..=LONG_DURATION_LIMIT_SECS).contains(&self.job_timeout_secs) {
            bail!(
                "runner.job_timeout_secs must be between 1 and {LONG_DURATION_LIMIT_SECS}, got {}",
                self.job_timeout_secs
            );
        }
        if !(1..=POLL_INTERVAL_LIMIT_SECS).contains(&self.poll_interval_initial_secs) {
            bail!(
                "runner.poll_interval_initial_secs must be between 1 and {POLL_INTERVAL_LIMIT_SECS}, got {}",
                self.poll_interval_initial_secs
            );
        }
        if !(1..=POLL_INTERVAL_LIMIT_SECS).contains(&self.poll_interval_max_secs) {
            bail!(
                "runner.poll_interval_max_secs must be between 1 and {POLL_INTERVAL_LIMIT_SECS}, got {}",
                self.poll_interval_max_secs
            );
        }
        if !(1..=LONG_DURATION_LIMIT_SECS).contains(&self.queue_timeout_secs) {
            bail!(
                "runner.queue_timeout_secs must be between 1 and {LONG_DURATION_LIMIT_SECS}, got {}",
                self.queue_timeout_secs
            );
        }
        if !(1..=LONG_DURATION_LIMIT_SECS).contains(&self.job_safety_timeout_secs) {
            bail!(
                "runner.job_safety_timeout_secs must be between 1 and {LONG_DURATION_LIMIT_SECS}, got {}",
                self.job_safety_timeout_secs
            );
        }
        if self.poll_interval_max_secs < self.poll_interval_initial_secs {
            bail!(
                "runner.poll_interval_max_secs ({}) must not be less than runner.poll_interval_initial_secs ({})",
                self.poll_interval_max_secs,
                self.poll_interval_initial_secs
            );
        }
        if !(1..=REQUEST_TIMEOUT_LIMIT_SECS).contains(&self.request_timeout_secs) {
            bail!(
                "runner.request_timeout_secs must be between 1 and {REQUEST_TIMEOUT_LIMIT_SECS}, got {}",
                self.request_timeout_secs
            );
        }
        if !(1..=MAX_RESPONSE_BYTES_LIMIT).contains(&self.max_response_bytes) {
            bail!(
                "runner.max_response_bytes must be between 1 and {MAX_RESPONSE_BYTES_LIMIT}, got {}",
                self.max_response_bytes
            );
        }
        if self.retry_max > RETRY_MAX_LIMIT {
            bail!("runner.retry_max must be at most {RETRY_MAX_LIMIT}, got {}", self.retry_max);
        }
        if self.retry_backoff_initial_secs > RETRY_BACKOFF_INITIAL_LIMIT_SECS {
            bail!(
                "runner.retry_backoff_initial_secs must be at most {RETRY_BACKOFF_INITIAL_LIMIT_SECS}, got {}",
                self.retry_backoff_initial_secs
            );
        }
        Ok(())
    }
}

/// The `report:` block: where the run outputs go.
#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ReportConfig {
    /// Directory for the per-run output directory `runs/<run_id>/`; must not
    /// be empty. Relative paths resolve against the configuration file's
    /// directory.
    #[schemars(length(min = 1))]
    pub output_dir: PathBuf,
}

impl SqtConfig {
    /// Validate the configuration and resolve relative paths against `config_dir`.
    ///
    /// # Errors
    ///
    /// Returns an error naming the offending field (SRS-FUNC-002) if a required field is
    /// empty, `runner.url` has an invalid scheme, `runner.url` carries a
    /// user name or password (SRS-OPS-005), `runner.url` uses plain `http://`
    /// to a host other than the local one, `test_specs.files` is empty, a
    /// runner setting is out of range, or the bearer token env var is
    /// missing/empty (SRS-IF-010).
    pub fn validate(&mut self, config_dir: &Path) -> Result<()> {
        self.api_profile_loaded = None;
        self.workloads_loaded = Vec::new();
        if self.project.name.is_empty() {
            bail!("project.name must not be empty");
        }
        if self.project.version.is_empty() {
            bail!("project.version must not be empty");
        }
        let url_lower = self.runner.url.to_ascii_lowercase();
        if !url_lower.starts_with("http://") && !url_lower.starts_with("https://") {
            bail!("runner.url must start with http:// or https://");
        }
        if self.test_specs.files.is_empty() {
            bail!("test_specs.files must not be empty");
        }
        if self.report.output_dir.as_os_str().is_empty() {
            bail!("report.output_dir must not be empty");
        }
        self.runner.validate_ranges()?;
        // Credentials belong in the environment variable named by
        // `token_env`, never in the URL that is saved in the report
        // (SRS-OPS-005).
        crate::api::client::check_url_has_no_credentials(&self.runner.url)
            .map_err(|e| anyhow::anyhow!("runner.url: {e:#}"))?;
        // The transport rule holds whether or not a token is configured
        // (SRS-IF-010): plain HTTP may only reach a Runner on the local host.
        crate::api::client::check_transport(&self.runner.url)
            .map_err(|e| anyhow::anyhow!("runner.url: {e:#}"))?;
        // Validate bearer token env var if configured.
        if let Some(ref var_name) = self.runner.token_env {
            if var_name.is_empty() {
                bail!("runner.token_env must not be empty; omit it to run unauthenticated");
            }
            match std::env::var(var_name) {
                Ok(val) if !val.is_empty() => {}
                _ => {
                    bail!(
                        "bearer token env var '{var_name}' is set but empty or unset — check your environment"
                    );
                }
            }
        }
        // Resolve relative paths.
        for path in &mut self.test_specs.files {
            if path.is_relative() {
                *path = config_dir.join(&*path);
            }
        }
        if self.report.output_dir.is_relative() {
            self.report.output_dir = config_dir.join(&self.report.output_dir);
        }
        if let Some(path) = &mut self.api_profile {
            if path.as_os_str().is_empty() {
                bail!(
                    "api_profile must not be empty; omit it to run without a declared API profile"
                );
            }
            if path.is_relative() {
                *path = config_dir.join(&*path);
            }
            let loaded = crate::api_profile::load_api_profile(path)
                .map_err(|e| anyhow::anyhow!("api_profile: {e:#}"))?;
            self.api_profile_loaded = Some(loaded);
        }
        for path in &mut self.workloads.extra {
            if path.as_os_str().is_empty() {
                bail!("workloads.extra must not contain an empty path");
            }
            if path.is_relative() {
                *path = config_dir.join(&*path);
            }
        }
        self.workloads_loaded = crate::workloads::load_configured(
            &self.workloads,
            self.runner.job_timeout_secs,
            self.runner.job_safety_timeout_secs,
            self.api_profile_loaded.as_ref().map(|loaded| &loaded.profile),
        )
        .map_err(|e| anyhow::anyhow!("workloads: {e:#}"))?;
        if let Some(path) = &mut self.runner.ca_cert
            && path.is_relative()
        {
            *path = config_dir.join(&*path);
        }
        if self.runner.ca_cert.is_some() && !url_lower.starts_with("https://") {
            bail!(
                "runner.ca_cert is set, but runner.url is not https://: the CA certificate only \
                 verifies an HTTPS Runner, so it would have no effect"
            );
        }
        self.runner.ca_cert_pem()?;
        Ok(())
    }

    /// Log the main configuration values at info level; never the token value.
    pub fn print_summary(&self) {
        tracing::info!("Project: {} v{}", self.project.name, self.project.version);
        tracing::info!(
            "Runner URL: {}",
            crate::api::client::strip_url_credentials(&self.runner.url)
        );
        if let Some(env) = &self.runner.token_env {
            tracing::info!("Runner token env: {env}");
        } else {
            tracing::info!("Runner token env: (none - unauthenticated)");
        }
        tracing::info!(
            "Max concurrent jobs: {}, job timeout: {}s",
            self.runner.max_concurrent_jobs,
            self.runner.job_timeout_secs
        );
        tracing::info!("Job safety timeout: {}s", self.runner.job_safety_timeout_secs);
        tracing::info!("Report output dir: {}", self.report.output_dir.display());
        if let Some(profile) = &self.api_profile_loaded {
            tracing::info!(
                "API profile: {} {} ({}, {} element(s))",
                profile.profile.name,
                profile.profile.version,
                profile.id,
                profile.profile.elements.len()
            );
        }
        if !self.workloads_loaded.is_empty() {
            let ids: Vec<&str> =
                self.workloads_loaded.iter().map(|w| w.workload_id.as_str()).collect();
            tracing::info!("Workloads: {} configured ({})", ids.len(), ids.join(", "));
        }
    }
}

/// Check that `pem` holds at least one PEM certificate block whose body is
/// valid base64 and a certificate the TLS client accepts as a trust anchor
/// (its DER is parsed), so a wrong file is reported when the configuration is
/// loaded rather than at the first request.
fn check_pem_certificate(pem: &[u8]) -> Result<()> {
    use base64::Engine as _;
    let text = std::str::from_utf8(pem).context("not UTF-8 text")?;
    let mut found = false;
    let mut rest = text;
    while let Some(start) = rest.find("-----BEGIN CERTIFICATE-----") {
        let after = &rest[start + "-----BEGIN CERTIFICATE-----".len()..];
        let end =
            after.find("-----END CERTIFICATE-----").context("unterminated certificate block")?;
        let body: String = after[..end].chars().filter(|c| !c.is_whitespace()).collect();
        base64::engine::general_purpose::STANDARD
            .decode(body.as_bytes())
            .context("certificate block is not valid base64")?;
        found = true;
        rest = &after[end..];
    }
    if !found {
        bail!("no -----BEGIN CERTIFICATE----- block");
    }
    // Parse every certificate as the HTTPS client will: building a client
    // with them as roots fails on one that is not a valid X.509 certificate.
    let mut builder = reqwest::Client::builder();
    for cert in reqwest::Certificate::from_pem_bundle(pem).context("not a PEM certificate")? {
        builder = builder.add_root_certificate(cert);
    }
    builder.build().context("not a valid X.509 certificate")?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::io::Write;

    use tempfile::NamedTempFile;

    use super::*;

    fn write_config(yaml: &str) -> NamedTempFile {
        let mut f = NamedTempFile::new().unwrap();
        write!(f, "{yaml}").unwrap();
        f
    }

    fn load(yaml: &str) -> anyhow::Result<SqtConfig> {
        let f = write_config(yaml);
        super::super::load_config(f.path())
    }

    const MINIMAL_YAML: &str = r#"
project:
  name: "Test Project"
  version: "1.0.0"
test_specs:
  files:
    - "./specs/example.yaml"
runner:
  url: "https://example.com"
report:
  output_dir: "./reports"
"#;

    /// Verifies: SRS-FUNC-001
    #[test]
    fn valid_config_parses() {
        // Set the token env var so validation passes.
        // SAFETY: single-threaded test; no other thread reads this var.
        unsafe { std::env::set_var("SQT_TEST_MY_TOKEN_ZZZZZ", "secret") };
        let cfg = load(
            r#"
project:
  name: "Test Project"
  version: "1.0.0"
test_specs:
  files:
    - "./specs/example.yaml"
runner:
  url: "https://example.com"
  token_env: "SQT_TEST_MY_TOKEN_ZZZZZ"
report:
  output_dir: "./reports"
"#,
        )
        .unwrap();
        unsafe { std::env::remove_var("SQT_TEST_MY_TOKEN_ZZZZZ") };
        assert_eq!(cfg.project.name, "Test Project");
        assert_eq!(cfg.project.version, "1.0.0");
        assert_eq!(cfg.runner.url, "https://example.com");
        assert_eq!(cfg.runner.token_env.as_deref(), Some("SQT_TEST_MY_TOKEN_ZZZZZ"));
    }

    /// Verifies: SRS-FUNC-002
    #[test]
    fn missing_required_field_rejected() {
        // Missing 'runner' section
        let result = load(
            r#"
project:
  name: "Test"
  version: "1.0"
test_specs:
  files:
    - "./specs/example.yaml"
report:
  output_dir: "./reports"
"#,
        );
        assert!(result.is_err());
    }

    /// Verifies: SRS-FUNC-002
    #[test]
    fn empty_project_name_rejected() {
        let result = load(
            r#"
project:
  name: ""
  version: "1.0.0"
test_specs:
  files:
    - "./specs/example.yaml"
runner:
  url: "https://example.com"
report:
  output_dir: "./reports"
"#,
        );
        assert!(result.is_err());
        assert!(result.unwrap_err().to_string().contains("project.name"));
    }

    /// Verifies: SRS-FUNC-002
    #[test]
    fn invalid_url_scheme_rejected() {
        let result = load(
            r#"
project:
  name: "Test"
  version: "1.0.0"
test_specs:
  files:
    - "./specs/example.yaml"
runner:
  url: "ftp://example.com"
report:
  output_dir: "./reports"
"#,
        );
        assert!(result.is_err());
        assert!(result.unwrap_err().to_string().contains("runner.url"));
    }

    /// Verifies: SRS-IF-006
    #[test]
    fn optional_token_env_can_be_omitted() {
        let cfg = load(
            r#"
project:
  name: "Test"
  version: "1.0.0"
test_specs:
  files:
    - "./specs/example.yaml"
runner:
  url: "http://localhost:8080"
report:
  output_dir: "./reports"
"#,
        )
        .unwrap();
        assert!(cfg.runner.token_env.is_none());
    }

    /// Verifies: SRS-FUNC-002
    #[test]
    fn unknown_config_fields_are_rejected_at_every_level() {
        let cases = [
            (
                MINIMAL_YAML.replace("project:", "project:\n  extra_field: \"ignored\""),
                "extra_field",
            ),
            (
                MINIMAL_YAML.replace("test_specs:", "test_specs:\n  extra_field: true"),
                "extra_field",
            ),
            (
                MINIMAL_YAML.replace("runner:", "runner:\n  unknown_future_field: true"),
                "unknown_future_field",
            ),
            (MINIMAL_YAML.replace("report:", "report:\n  extra_field: 1"), "extra_field"),
            (format!("{MINIMAL_YAML}\nunknown_top_level: 42\n"), "unknown_top_level"),
        ];
        for (yaml, key) in cases {
            let err = load(&yaml).expect_err(key);
            let msg = format!("{err:#}");
            assert!(msg.contains(key), "{key}: {msg}");
            assert!(msg.contains("unknown field"), "{key}: {msg}");
        }
    }

    /// Verifies: SRS-RES-001
    #[test]
    fn relative_paths_resolved_against_config_dir() {
        let f = write_config(
            r#"
project:
  name: "Test"
  version: "1.0.0"
test_specs:
  files:
    - "./specs/example.yaml"
runner:
  url: "https://example.com"
report:
  output_dir: "./reports"
"#,
        );
        let config_dir = f.path().parent().unwrap().to_path_buf();
        let cfg = super::super::load_config(f.path()).unwrap();
        assert!(cfg.report.output_dir.is_absolute());
        assert!(cfg.report.output_dir.starts_with(&config_dir));
        // test_specs paths should also be resolved
        for p in &cfg.test_specs.files {
            assert!(p.is_absolute(), "test_specs path should be absolute: {}", p.display());
            assert!(p.starts_with(&config_dir));
        }
    }

    /// Verifies: SRS-FUNC-002
    #[test]
    fn url_scheme_check_is_case_insensitive() {
        // RFC 3986: URI schemes are case-insensitive. HTTPS:// must not be
        // rejected as an unsupported scheme.
        let cfg = load(
            r#"
project:
  name: "Test"
  version: "1.0.0"
test_specs:
  files:
    - "./specs/example.yaml"
runner:
  url: "HTTPS://example.com"
report:
  output_dir: "./reports"
"#,
        );
        assert!(cfg.is_ok(), "uppercase scheme must be accepted");
    }

    /// Verifies: SRS-FUNC-002
    #[test]
    fn empty_test_specs_files_rejected() {
        let result = load(
            r#"
project:
  name: "Test"
  version: "1.0.0"
test_specs:
  files: []
runner:
  url: "https://example.com"
report:
  output_dir: "./reports"
"#,
        );
        assert!(result.is_err());
        assert!(
            result.unwrap_err().to_string().contains("test_specs.files"),
            "error should mention test_specs.files"
        );
    }

    /// Verifies: SRS-FUNC-001, SRS-PERF-002, SRS-PERF-003
    #[test]
    fn runner_operational_defaults_applied() {
        let cfg = load(MINIMAL_YAML).unwrap();
        assert_eq!(cfg.runner.max_concurrent_jobs, 8);
        assert_eq!(cfg.runner.job_timeout_secs, 300);
        assert_eq!(cfg.runner.retry_max, 3);
        assert_eq!(cfg.runner.retry_backoff_initial_secs, 1);
        assert_eq!(cfg.runner.poll_interval_initial_secs, 1);
        assert_eq!(cfg.runner.poll_interval_max_secs, 30);
        assert_eq!(cfg.runner.job_safety_timeout_secs, 14_400);
        assert_eq!(cfg.runner.max_response_bytes, 256 * 1024 * 1024);
    }

    /// Verifies: SRS-FUNC-001, SRS-PERF-002, SRS-PERF-003
    #[test]
    fn runner_operational_fields_can_be_overridden() {
        let cfg = load(
            r#"
project:
  name: "Test"
  version: "1.0.0"
test_specs:
  files:
    - "./specs/example.yaml"
runner:
  url: "https://example.com"
  max_concurrent_jobs: 4
  job_timeout_secs: 600
  retry_max: 5
  retry_backoff_initial_secs: 2
  poll_interval_initial_secs: 3
  poll_interval_max_secs: 60
  max_response_bytes: 1048576
report:
  output_dir: "./reports"
"#,
        )
        .unwrap();
        assert_eq!(cfg.runner.max_concurrent_jobs, 4);
        assert_eq!(cfg.runner.job_timeout_secs, 600);
        assert_eq!(cfg.runner.retry_max, 5);
        assert_eq!(cfg.runner.retry_backoff_initial_secs, 2);
        assert_eq!(cfg.runner.poll_interval_initial_secs, 3);
        assert_eq!(cfg.runner.poll_interval_max_secs, 60);
        assert_eq!(cfg.runner.job_safety_timeout_secs, 14_400);
        assert_eq!(cfg.runner.max_response_bytes, 1_048_576);
    }

    /// Verifies: SRS-IF-006, SRS-FUNC-002
    #[test]
    fn token_env_validation_fires_when_var_missing() {
        // Use an env var name that is guaranteed not to be set.
        let var_name = "SQT_TEST_ABSENT_TOKEN_VAR_ZZZZZ";
        // Ensure it really is absent.
        // SAFETY: single-threaded test; no other thread reads this var.
        unsafe { std::env::remove_var(var_name) };
        let yaml = format!(
            r#"
project:
  name: "Test"
  version: "1.0.0"
test_specs:
  files:
    - "./specs/example.yaml"
runner:
  url: "https://example.com"
  token_env: "{var_name}"
report:
  output_dir: "./reports"
"#
        );
        let result = load(&yaml);
        assert!(result.is_err(), "should fail when token env var is absent");
        let msg = result.unwrap_err().to_string();
        assert!(msg.contains("bearer token env var"), "error should mention bearer token: {msg}");
        assert!(msg.contains(var_name), "error should mention the var name: {msg}");
    }

    /// Verifies: SRS-IF-006, SRS-FUNC-002
    #[test]
    fn token_env_validation_fires_when_var_empty() {
        let var_name = "SQT_TEST_EMPTY_TOKEN_VAR_ZZZZZ";
        // Set it to an empty string.
        // SAFETY: single-threaded test; no other thread reads this var.
        unsafe { std::env::set_var(var_name, "") };
        let yaml = format!(
            r#"
project:
  name: "Test"
  version: "1.0.0"
test_specs:
  files:
    - "./specs/example.yaml"
runner:
  url: "https://example.com"
  token_env: "{var_name}"
report:
  output_dir: "./reports"
"#
        );
        let result = load(&yaml);
        // Clean up regardless.
        // SAFETY: single-threaded test; no other thread reads this var.
        unsafe { std::env::remove_var(var_name) };
        assert!(result.is_err(), "should fail when token env var is empty");
        let msg = result.unwrap_err().to_string();
        assert!(msg.contains("bearer token env var"), "error should mention bearer token: {msg}");
    }

    /// `MINIMAL_YAML` with extra lines under `runner:` and the given `output_dir`.
    fn config_with(runner_extra: &str, output_dir: &str) -> String {
        format!(
            r#"
project:
  name: "Test"
  version: "1.0.0"
test_specs:
  files:
    - "./specs/example.yaml"
runner:
  url: "https://example.com"
{runner_extra}
report:
  output_dir: "{output_dir}"
"#
        )
    }

    /// Verifies: SRS-FUNC-002
    #[test]
    fn out_of_range_runner_settings_are_rejected_naming_the_field() {
        let cases = [
            ("  max_concurrent_jobs: 0", "runner.max_concurrent_jobs"),
            ("  job_timeout_secs: 0", "runner.job_timeout_secs"),
            ("  job_timeout_secs: 31536001", "runner.job_timeout_secs"),
            ("  job_safety_timeout_secs: 0", "runner.job_safety_timeout_secs"),
            ("  job_safety_timeout_secs: 31536001", "runner.job_safety_timeout_secs"),
            ("  queue_timeout_secs: 0", "runner.queue_timeout_secs"),
            ("  queue_timeout_secs: 31536001", "runner.queue_timeout_secs"),
            ("  poll_interval_initial_secs: 0", "runner.poll_interval_initial_secs"),
            (
                "  poll_interval_initial_secs: 3601\n  poll_interval_max_secs: 3601",
                "runner.poll_interval_initial_secs",
            ),
            ("  poll_interval_max_secs: 3601", "runner.poll_interval_max_secs"),
            (
                "  poll_interval_initial_secs: 10\n  poll_interval_max_secs: 5",
                "runner.poll_interval_max_secs",
            ),
            ("  retry_max: 11", "runner.retry_max"),
            ("  request_timeout_secs: 0", "runner.request_timeout_secs"),
            ("  request_timeout_secs: 601", "runner.request_timeout_secs"),
            ("  max_response_bytes: 0", "runner.max_response_bytes"),
            ("  max_response_bytes: 4294967297", "runner.max_response_bytes"),
            ("  retry_backoff_initial_secs: 61", "runner.retry_backoff_initial_secs"),
            ("  token_env: \"\"", "runner.token_env"),
        ];
        for (extra, field) in cases {
            let err = load(&config_with(extra, "./reports")).expect_err(extra);
            assert!(err.to_string().contains(field), "{extra:?}: error must name {field}: {err}");
        }
    }

    /// Verifies: SRS-FUNC-002
    #[test]
    fn boundary_runner_settings_are_accepted() {
        let extra = "  max_concurrent_jobs: 1\n  job_timeout_secs: 1\n  retry_max: 10\n  \
                     retry_backoff_initial_secs: 60\n  poll_interval_initial_secs: 5\n  \
                     poll_interval_max_secs: 5";
        let cfg = load(&config_with(extra, "./reports")).unwrap();
        assert_eq!(cfg.runner.max_concurrent_jobs, 1);
        assert_eq!(cfg.runner.retry_max, 10);
    }

    /// Verifies: SRS-FUNC-002, SRS-RES-001
    #[test]
    fn empty_output_dir_rejected() {
        let err = load(&config_with("", "")).unwrap_err();
        assert!(err.to_string().contains("report.output_dir"), "{err}");
    }

    /// Verifies: SRS-IF-010, SRS-FUNC-002
    #[test]
    fn token_over_plain_http_to_a_remote_runner_rejected() {
        // The transport check comes before the token variable is read, so the
        // variable need not exist.
        let yaml = r#"
project:
  name: "Test"
  version: "1.0.0"
test_specs:
  files:
    - "./specs/example.yaml"
runner:
  url: "http://runner.example:3000"
  token_env: "SQT_TEST_UNUSED_TOKEN_VAR"
report:
  output_dir: "./reports"
"#;
        let msg = format!("{:#}", load(yaml).unwrap_err());
        assert!(msg.contains("runner.url"), "error should name the field: {msg}");
        assert!(msg.contains("https://"), "error should say what to use: {msg}");
    }

    /// Verifies: SRS-IF-010, SRS-FUNC-002
    #[test]
    fn plain_http_to_a_remote_runner_rejected_without_a_token() {
        // The rule is about the transport, not the token: even without
        // token_env, plain http may only reach the local host.
        let yaml = config_with("", "./reports")
            .replace("https://example.com", "http://runner.example:3000");
        let msg = format!("{:#}", load(&yaml).unwrap_err());
        assert!(msg.contains("runner.url"), "error should name the field: {msg}");
        assert!(msg.contains("https://"), "error should say what to use: {msg}");
        // The local host stays allowed over plain http.
        let yaml =
            config_with("", "./reports").replace("https://example.com", "http://127.0.0.1:3000");
        assert!(load(&yaml).is_ok(), "loopback plain http must be accepted");
    }

    fn with_ca_cert(ca_cert: &str) -> String {
        format!(
            r#"
project:
  name: "Test"
  version: "1.0.0"
test_specs:
  files:
    - "./specs/example.yaml"
runner:
  url: "https://runner.example"
  ca_cert: "{ca_cert}"
report:
  output_dir: "./reports"
"#
        )
    }

    /// Verifies: SRS-IF-010, SRS-FUNC-002
    #[test]
    fn ca_cert_that_cannot_be_read_rejected() {
        let msg = format!("{:#}", load(&with_ca_cert("/nonexistent/ca.pem")).unwrap_err());
        assert!(msg.contains("runner.ca_cert"), "error should name the field: {msg}");
    }

    /// Verifies: SRS-IF-010, SRS-FUNC-002
    #[test]
    fn ca_cert_that_is_base64_but_no_certificate_rejected() {
        // Valid base64 (the DER of nothing useful), so only parsing it as a
        // certificate can tell.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("junk.pem");
        std::fs::write(
            &path,
            "-----BEGIN CERTIFICATE-----\nTm90IGEgY2VydGlmaWNhdGUgYXQgYWxs\n-----END CERTIFICATE-----\n",
        )
        .unwrap();
        let msg = format!("{:#}", load(&with_ca_cert(&path.display().to_string())).unwrap_err());
        assert!(msg.contains("runner.ca_cert"), "{msg}");
    }

    /// Verifies: SRS-IF-010, SRS-FUNC-002
    #[test]
    fn ca_cert_with_a_plain_http_runner_rejected() {
        let yaml =
            with_ca_cert("ca.pem").replace("https://runner.example", "http://localhost:3000");
        let msg = format!("{:#}", load(&yaml).unwrap_err());
        assert!(msg.contains("runner.ca_cert"), "error should name the field: {msg}");
        assert!(msg.contains("https://"), "{msg}");
    }

    /// Verifies: SRS-IF-010, SRS-FUNC-002
    #[test]
    fn ca_cert_that_is_not_a_certificate_rejected() {
        let dir = tempfile::tempdir().unwrap();
        for (name, text) in [
            ("empty.pem", ""),
            ("key.pem", "-----BEGIN PRIVATE KEY-----\nAAAA\n-----END PRIVATE KEY-----\n"),
            ("bad.pem", "-----BEGIN CERTIFICATE-----\n!!not base64!!\n-----END CERTIFICATE-----\n"),
        ] {
            let path = dir.path().join(name);
            std::fs::write(&path, text).unwrap();
            let msg =
                format!("{:#}", load(&with_ca_cert(&path.display().to_string())).unwrap_err());
            assert!(msg.contains("runner.ca_cert"), "{name}: {msg}");
        }
    }

    /// Verifies: SRS-IF-010
    #[test]
    fn ca_cert_that_is_a_pem_certificate_accepted() {
        let ca = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/tls/ca.pem");
        let cfg =
            load(&with_ca_cert(&ca.display().to_string())).expect("a PEM CA certificate loads");
        assert_eq!(cfg.runner.ca_cert.as_deref(), Some(ca.as_path()));
        assert!(cfg.runner.ca_cert_pem().unwrap().is_some());
    }

    /// Verifies: SRS-FUNC-021
    #[test]
    fn api_profile_path_is_resolved_and_loaded() {
        let dir = tempfile::tempdir().unwrap();
        let profile_path = dir.path().join("api-profile.yaml");
        std::fs::write(
            &profile_path,
            "name: Test API\nversion: '1.2'\nelements:\n  - id: load_model\n  - id: run_inference\n",
        )
        .unwrap();
        let config_path = dir.path().join("sqt-reporter.yaml");
        std::fs::write(&config_path, format!("{MINIMAL_YAML}api_profile: ./api-profile.yaml\n"))
            .unwrap();
        let cfg = super::super::load_config(&config_path).unwrap();
        assert_eq!(cfg.api_profile.as_deref(), Some(profile_path.as_path()));
        let loaded = cfg.api_profile_loaded.expect("the profile is loaded during validation");
        assert_eq!(loaded.profile.name, "Test API");
        assert_eq!(loaded.profile.version, "1.2");
        assert_eq!(loaded.profile.elements.len(), 2);
        assert_eq!(loaded.id, crate::api_profile::profile_id(&loaded.profile));
        assert!(loaded.id.starts_with("sha256:"));
    }

    /// Verifies: SRS-FUNC-021
    #[test]
    fn missing_or_invalid_api_profile_is_refused_naming_the_field() {
        let dir = tempfile::tempdir().unwrap();
        let missing = format!("{MINIMAL_YAML}api_profile: ./missing-profile.yaml\n");
        let msg = format!("{:#}", load(&missing).unwrap_err());
        assert!(msg.contains("api_profile"), "error must name the field: {msg}");
        assert!(msg.contains("missing-profile.yaml"), "{msg}");

        let bad_profile = dir.path().join("bad-profile.yaml");
        std::fs::write(&bad_profile, "name: P\nversion: '1'\nelements: []\n").unwrap();
        let yaml = format!("{MINIMAL_YAML}api_profile: {}\n", bad_profile.display());
        let msg = format!("{:#}", load(&yaml).unwrap_err());
        assert!(msg.contains("api_profile"), "{msg}");
        assert!(msg.contains("at least one element"), "{msg}");

        let empty = format!("{MINIMAL_YAML}api_profile: \"\"\n");
        let msg = format!("{:#}", load(&empty).unwrap_err());
        assert!(msg.contains("api_profile"), "{msg}");
    }

    /// Verifies: SRS-OPS-005
    #[test]
    fn runner_url_with_credentials_is_refused() {
        let yaml = config_with("", "./reports")
            .replace("https://example.com", "https://svc-user:hunter2@example.com");
        let msg = format!("{:#}", load(&yaml).expect_err("URL credentials must be refused"));
        assert!(msg.contains("runner.url"), "error should name the field: {msg}");
        assert!(msg.contains("token_env"), "error should say where to put the credential: {msg}");
        for secret in ["svc-user", "hunter2"] {
            assert!(!msg.contains(secret), "{secret} leaked into the error: {msg}");
        }
        // A user name alone is credentials in a URL too.
        let yaml = config_with("", "./reports")
            .replace("https://example.com", "https://svc-user@example.com");
        assert!(load(&yaml).is_err(), "a user name alone must be refused");
    }

    /// A workload file for `workloads.extra` with one constraint and one
    /// reference entry.
    fn write_workload(dir: &Path, name: &str, id: &str, extra: &str) -> PathBuf {
        let path = dir.join(name);
        std::fs::write(
            &path,
            format!(
                "workload_id: {id}\nuse_case: regression\ninput:\n  text: \"x\"\n{extra}\
                 constraints:\n  - metric: return_code\n    operator: eq\n    value: 0\n\
                 reference_outputs:\n  - 1.0\n"
            ),
        )
        .unwrap();
        path
    }

    /// Verifies: SRS-FUNC-022
    #[test]
    fn workloads_are_absent_by_default() {
        let cfg = load(MINIMAL_YAML).unwrap();
        assert_eq!(cfg.workloads.builtin, BuiltinWorkloads::None);
        assert!(cfg.workloads.extra.is_empty());
        assert!(cfg.workloads_loaded.is_empty());
    }

    /// Verifies: SRS-FUNC-022
    #[test]
    fn builtin_all_loads_one_workload_per_workload_type() {
        let cfg = load(&format!("{MINIMAL_YAML}workloads:\n  builtin: all\n")).unwrap();
        assert_eq!(cfg.workloads_loaded.len(), 6);
        let ids: Vec<&str> = cfg.workloads_loaded.iter().map(|w| w.workload_id.as_str()).collect();
        assert_eq!(
            ids,
            [
                "sqt.builtin.object_detection",
                "sqt.builtin.image_classification",
                "sqt.builtin.pixel_segmentation",
                "sqt.builtin.classification",
                "sqt.builtin.regression",
                "sqt.builtin.time_series_forecasting",
            ]
        );
        for workload in &cfg.workloads_loaded {
            assert!(!workload.constraints.is_empty(), "{}", workload.workload_id);
            assert!(workload.unreconcilable.is_empty(), "{}", workload.workload_id);
            assert!(!workload.reference_outputs.is_empty(), "{}", workload.workload_id);
            assert!(workload.exercises.is_empty(), "built-in workloads declare no exercises");
        }
    }

    /// Verifies: SRS-FUNC-022
    #[test]
    fn builtin_list_narrows_the_set_and_none_turns_it_off() {
        let cfg =
            load(&format!("{MINIMAL_YAML}workloads:\n  builtin: [regression, classification]\n"))
                .unwrap();
        let ids: Vec<&str> = cfg.workloads_loaded.iter().map(|w| w.workload_id.as_str()).collect();
        assert_eq!(ids, ["sqt.builtin.classification", "sqt.builtin.regression"]);

        let cfg = load(&format!("{MINIMAL_YAML}workloads:\n  builtin: none\n")).unwrap();
        assert_eq!(cfg.workloads.builtin, BuiltinWorkloads::None);
        assert!(cfg.workloads_loaded.is_empty());
    }

    /// Verifies: SRS-FUNC-022
    #[test]
    fn unknown_builtin_value_or_workload_type_is_refused() {
        for (value, needle) in [
            ("everything", "unknown workloads.builtin value"),
            ("[no_such_type]", "unknown workload type"),
            ("[regression, no_such_type]", "no_such_type"),
            ("42", "workloads.builtin must be"),
            ("{a: b}", "workloads.builtin must be"),
        ] {
            let err =
                load(&format!("{MINIMAL_YAML}workloads:\n  builtin: {value}\n")).expect_err(value);
            let msg = format!("{err:#}");
            assert!(msg.contains(needle), "{value}: {msg}");
            assert!(msg.contains("workloads.builtin"), "{value}: {msg}");
        }
    }

    /// Verifies: SRS-FUNC-022
    #[test]
    fn extra_workloads_load_relative_to_the_config_file() {
        let dir = tempfile::tempdir().unwrap();
        let workload = write_workload(dir.path(), "mine.yaml", "proj.extra.regression", "");
        let config_path = dir.path().join("sqt-reporter.yaml");
        std::fs::write(
            &config_path,
            format!("{MINIMAL_YAML}workloads:\n  builtin: none\n  extra:\n    - ./mine.yaml\n"),
        )
        .unwrap();
        let cfg = super::super::load_config(&config_path).unwrap();
        assert_eq!(cfg.workloads.extra, std::slice::from_ref(&workload));
        assert_eq!(cfg.workloads_loaded.len(), 1);
        assert_eq!(cfg.workloads_loaded[0].workload_id, "proj.extra.regression");
        assert_eq!(cfg.workloads_loaded[0].workload_type, sqt_types::WorkloadType::Regression);

        // A missing extra file is refused naming the file.
        std::fs::write(
            &config_path,
            format!("{MINIMAL_YAML}workloads:\n  extra:\n    - ./missing.yaml\n"),
        )
        .unwrap();
        let msg = format!("{:#}", super::super::load_config(&config_path).unwrap_err());
        assert!(msg.contains("missing.yaml"), "{msg}");
        assert!(msg.contains("workloads"), "{msg}");
    }

    /// Verifies: SRS-FUNC-022
    #[test]
    fn duplicate_workload_ids_are_refused() {
        let dir = tempfile::tempdir().unwrap();
        write_workload(dir.path(), "a.yaml", "proj.dup", "");
        write_workload(dir.path(), "b.yaml", "proj.dup", "");
        let config_path = dir.path().join("sqt-reporter.yaml");
        std::fs::write(
            &config_path,
            format!("{MINIMAL_YAML}workloads:\n  extra:\n    - ./a.yaml\n    - ./b.yaml\n"),
        )
        .unwrap();
        let msg = format!("{:#}", super::super::load_config(&config_path).unwrap_err());
        assert!(msg.contains("duplicate workload_id 'proj.dup'"), "{msg}");
    }

    /// Verifies: SRS-FUNC-022, SRS-FUNC-021
    #[test]
    fn extra_workload_exercises_follow_the_profile_rules() {
        let dir = tempfile::tempdir().unwrap();
        write_workload(dir.path(), "ex.yaml", "proj.exercises", "exercises: [load_model]\n");
        let config_path = dir.path().join("sqt-reporter.yaml");
        // Without a profile, exercises are refused.
        std::fs::write(
            &config_path,
            format!("{MINIMAL_YAML}workloads:\n  extra:\n    - ./ex.yaml\n"),
        )
        .unwrap();
        let msg = format!("{:#}", super::super::load_config(&config_path).unwrap_err());
        assert!(msg.contains("exercises"), "{msg}");
        assert!(msg.contains("api_profile"), "{msg}");

        // With a profile that declares the element, the workload loads.
        std::fs::write(
            dir.path().join("profile.yaml"),
            "name: P\nversion: '1'\nelements:\n  - id: load_model\n",
        )
        .unwrap();
        std::fs::write(
            &config_path,
            format!(
                "{MINIMAL_YAML}api_profile: ./profile.yaml\nworkloads:\n  extra:\n    - ./ex.yaml\n"
            ),
        )
        .unwrap();
        let cfg = super::super::load_config(&config_path).unwrap();
        assert_eq!(cfg.workloads_loaded[0].exercises, ["load_model"]);

        // An unknown element is refused.
        write_workload(dir.path(), "ex.yaml", "proj.exercises", "exercises: [not_declared]\n");
        let msg = format!("{:#}", super::super::load_config(&config_path).unwrap_err());
        assert!(msg.contains("not_declared"), "{msg}");
    }
}
