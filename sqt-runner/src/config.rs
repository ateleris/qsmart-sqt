// SPDX-FileCopyrightText: 2026 Ateleris GmbH
// SPDX-License-Identifier: ESA-PL-permissive-2.4

//! The Runner's configuration file (`sqt-runner.yaml`).

use std::{
    collections::HashMap,
    path::{Path, PathBuf},
};

use anyhow::{Context, Result};
use serde::Deserialize;

/// How input files are passed to the binary under test.
#[derive(Debug, Clone, Default)]
pub enum InputMode {
    /// Pipe input file contents to stdin (default).
    #[default]
    Stdin,
    /// Pass input file path as the last CLI argument.
    Arg,
    /// Set an environment variable to the input file path.
    Env(String),
}

impl<'de> Deserialize<'de> for InputMode {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let s = String::deserialize(deserializer)?;
        match s.as_str() {
            "stdin" => Ok(Self::Stdin),
            "arg" => Ok(Self::Arg),
            other if other.starts_with("env:") => {
                let var = other.strip_prefix("env:").unwrap().to_string();
                if var.is_empty() {
                    return Err(serde::de::Error::custom(
                        "env: requires a variable name (e.g. env:INPUT_FILE)",
                    ));
                }
                Ok(Self::Env(var))
            }
            _ => Err(serde::de::Error::custom(format!(
                "unknown input_mode: {s} (expected: stdin, arg, env:VAR_NAME)"
            ))),
        }
    }
}

/// Configuration for the binary under test.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BinaryConfig {
    /// Path to the binary.
    pub path: String,

    /// Extra arguments always passed to the binary.
    #[serde(default)]
    pub args: Vec<String>,

    /// Environment variables set for every run.
    #[serde(default)]
    pub env: HashMap<String, String>,

    /// How input files are delivered to the binary.
    #[serde(default)]
    pub input_mode: InputMode,
}

impl BinaryConfig {
    /// The names of the configured environment variables, in a stable order,
    /// for logging. The values are never logged: they may hold credentials
    /// (SRS-OPS-005, #145).
    pub fn env_keys(&self) -> Vec<&str> {
        let mut keys: Vec<&str> = self.env.keys().map(String::as_str).collect();
        keys.sort_unstable();
        keys
    }
}

/// Top-level tool configuration section.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ToolsConfig {
    /// Docker image for running the binary (required for run jobs).
    pub run: Option<RunToolConfig>,

    /// Valgrind configuration (optional; enables `memory.leaks_bytes`).
    pub valgrind: Option<ValgrindToolConfig>,

    /// Coverage configuration (optional; with a build step, enables
    /// `instrumentation: coverage`, which reports every `coverage.*` figure,
    /// in build mode only).
    pub coverage: Option<CoverageToolConfig>,

    /// `SonarQube` configuration (optional; enables `static.critical_issues`
    /// and `static.major_issues`).
    pub sonarqube: Option<SonarQubeToolConfig>,

    /// Static analysis configuration (optional; enables `static.warnings`).
    pub static_analysis: Option<StaticAnalysisToolConfig>,
}

/// Container image for running the binary under test.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RunToolConfig {
    /// Image name, with tag or digest.
    pub image: String,
}

/// Container image for Valgrind memcheck (`memory.leaks_bytes`).
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ValgrindToolConfig {
    /// Image name, with tag or digest.
    pub image: String,

    /// File-descriptor limit of the Valgrind container (`--ulimit
    /// nofile=N:N`). Default: 1024. Docker's default limit is far higher than
    /// Valgrind accepts, and Valgrind aborts with `FATAL: Private file
    /// creation failed` (#149).
    #[serde(default)]
    pub nofile_limit: Option<u64>,
}

/// Container image for coverage collection (`coverage.*`, build mode only).
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CoverageToolConfig {
    /// Image name, with tag or digest.
    pub image: String,
}

/// Connection to a `SonarQube` server (`static.critical_issues`,
/// `static.major_issues`).
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SonarQubeToolConfig {
    /// `SonarQube` server URL.
    pub url: String,

    /// Name of the environment variable holding the authentication token.
    #[serde(default = "default_sonar_token_env")]
    pub token_env: String,

    /// Connection timeout of a `SonarQube` API call, in seconds (default: 5).
    /// A hung server cannot hold a job slot beyond this and the request
    /// timeout below (#148).
    #[serde(default = "default_sonar_connect_timeout_secs")]
    pub connect_timeout_secs: u64,

    /// Overall timeout of one `SonarQube` API request, in seconds (default:
    /// 10); capped further by the job's own deadline (#148).
    #[serde(default = "default_sonar_request_timeout_secs")]
    pub request_timeout_secs: u64,

    /// `SonarQube` project key the issue counts are queried for. When absent
    /// it is derived: the binary's file name for a pre-built binary, or a
    /// stable key hashed from the source path in build mode, so two projects
    /// built by the same Runner do not overwrite each other under the literal
    /// `binary` (#149).
    #[serde(default)]
    pub project_key: Option<String>,
}

fn default_sonar_token_env() -> String {
    "SONAR_TOKEN".into()
}

fn default_sonar_connect_timeout_secs() -> u64 {
    5
}

fn default_sonar_request_timeout_secs() -> u64 {
    10
}

/// Container image for static analysis (`static.warnings`).
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StaticAnalysisToolConfig {
    /// Image name, with tag or digest.
    pub image: String,
}

/// Build configuration for compiling the main program source against the ML-L
/// engine shared library.
///
/// When present, the runner compiles the source file before each job run.
/// Omit entirely when using a pre-built binary (the common case during
/// development).
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BuildConfig {
    /// Docker image that provides the compiler and toolchain (e.g.
    /// `gcc:14-bookworm`).
    pub image: String,

    /// Absolute path to the main program source file (.cpp / .c).
    pub source: String,

    /// Absolute path to the ML-L engine shared library (.so) to link against.
    /// The library is also copied into the workspace so the binary can find it
    /// at runtime via `LD_LIBRARY_PATH`.
    pub engine_lib: String,

    /// Compiler executable (default: `g++`).
    #[serde(default = "default_compiler")]
    pub compiler: String,

    /// Extra compiler/linker flags appended after instrumentation flags.
    #[serde(default)]
    pub extra_flags: Vec<String>,

    /// Additional directories added as `-I` include paths.
    #[serde(default)]
    pub include_dirs: Vec<String>,

    /// Maximum time allowed for the compile step in seconds (default: 300).
    #[serde(default)]
    pub compile_timeout_secs: Option<u64>,
}

fn default_compiler() -> String {
    "g++".into()
}

/// Configuration for the `GET /api/v1/docs` endpoint.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DocsConfig {
    /// Directory containing qualification documents pre-placed by the ML-L Provider.
    ///
    /// The runner scans this directory (non-recursively) at request time:
    /// - `*.sdoc` files, in any letter case → `documents[]` (served as raw UTF-8 text)
    /// - all other files → `attachments[]` (served as base64-encoded blobs)
    ///
    /// Symbolic links to files are followed (#147); a link that cannot be
    /// resolved is logged and skipped.
    pub directory: PathBuf,
}

/// Hardware identity configuration for the `GET /api/v1/version` endpoint.
///
/// Distinct from `sqt_types::HardwareInfo` (which describes hardware for
/// `JobStatusResponse`). This section carries identity and toolchain metadata
/// that the runner reports via the version endpoint.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HardwareConfig {
    /// Short identifier for the target hardware, e.g. `"gr740-leon4"`.
    /// Used in `VersionResponse.target_id`.
    ///
    /// The configuration must name one: it is the target hardware identifier
    /// the report records (SRS-DATA-003), so a blank value is refused at load
    /// (#147).
    #[serde(default)]
    pub target_id: String,

    /// Versions of key tools/runtimes available on the runner,
    /// e.g. `{"onnxruntime": "1.17"}`. Used in `VersionResponse.toolchain_versions`.
    #[serde(default)]
    pub toolchain_versions: std::collections::HashMap<String, String>,
}

/// Bearer-token authentication configuration (SRS-IF-006).
///
/// When present, the runner requires `Authorization: Bearer <token>` on every
/// route except `GET /api/v1/health`. The expected token is read from the
/// environment variable named here at startup. When absent, authentication is
/// disabled (the runner logs a prominent warning).
///
/// Surrounding whitespace is trimmed off the token (a trailing newline, say),
/// and a variable that is unset or blank after trimming stops the Runner from
/// starting (#147).
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AuthConfig {
    /// Name of the environment variable holding the expected bearer token.
    pub token_env: String,
}

/// Which execution backend the runner drives.
///
/// Selected by the top-level `backend:` key. Backend-specific settings live in
/// a section named after the variant (currently only `docker:`). Adding a new
/// backend is a new variant here plus a match arm in `main.rs`'s factory.
#[derive(Debug, Clone, Copy, Default, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Backend {
    /// Run workloads in Docker containers (the default).
    #[default]
    Docker,
}

/// Isolation and resource limits applied to every tool container (the
/// `docker.container:` section, #145).
///
/// A hostile or runaway binary under test must not be able to reach the
/// network, fork-bomb the host or exhaust its memory. The defaults bound it
/// without distorting the measurements; see `sqt-runner/METRICS.md`.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ContainerConfig {
    /// Docker `--network` of every tool container. Default: `none` — the
    /// container has no network interface at all (SRS-RES-002). Set e.g.
    /// `bridge` only when a binary under test genuinely needs the network.
    #[serde(default = "default_network")]
    pub network: String,

    /// Docker `--user` (`uid:gid`) the containers run as. Default: the uid
    /// and gid of the Runner process. The binary, its input and the job
    /// workspace must be readable (and the workspace writable) by that user.
    #[serde(default)]
    pub user: Option<String>,

    /// Docker `--memory` limit in MiB. Default: 8192. Generous for an ML-L
    /// workload; raise it for a larger model. A binary that exceeds it is
    /// killed by the kernel and the job fails — the limit therefore bounds
    /// the measurement environment as well (`METRICS.md`).
    #[serde(default = "default_memory_mb")]
    pub memory_mb: u64,

    /// Docker `--pids-limit`. Default: 1024 — bounds a fork bomb while leaving
    /// room for the threads of a parallel inference engine.
    #[serde(default = "default_pids_limit")]
    pub pids_limit: u64,

    /// Docker `--cpus` quota. Default: unset — no quota, so the container may
    /// use every CPU of the host, which is the count `cpu.avg_normalized_pct`
    /// is normalised by. A quota below the core count would distort both the
    /// timing and the CPU figures of the measurements.
    #[serde(default)]
    pub cpus: Option<f64>,
}

impl Default for ContainerConfig {
    fn default() -> Self {
        Self {
            network: default_network(),
            user: None,
            memory_mb: default_memory_mb(),
            pids_limit: default_pids_limit(),
            cpus: None,
        }
    }
}

fn default_network() -> String {
    "none".into()
}

fn default_memory_mb() -> u64 {
    8192
}

fn default_pids_limit() -> u64 {
    1024
}

/// Which host directories a client-supplied job `input` path may come from
/// (the `job_input:` section, #145).
///
/// A job's `input` is untrusted: it is bind-mounted into the tool container,
/// so it must be a file under a directory the operator allows. When no
/// directory is configured, the directory of the configured binary is the
/// only one allowed — the directory of `build.source` when the Runner builds
/// the binary per job, as `binary.path` is unused then. `"/"` is never
/// allowed.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct JobInputConfig {
    /// Directories whose files a job may name as its `input`. Relative paths
    /// are resolved to absolute against the working directory at load time.
    #[serde(default)]
    pub allowed_dirs: Vec<PathBuf>,
}

/// Settings specific to the Docker execution backend (the `docker:` section).
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DockerBackendConfig {
    /// Per-tool Docker image configuration.
    #[serde(default)]
    pub tools: ToolsConfig,

    /// Isolation and resource limits of every tool container (#145).
    #[serde(default)]
    pub container: ContainerConfig,

    /// Build configuration for compiling the main program source.
    ///
    /// When set, the runner compiles the source before each job and links it
    /// against the ML-L engine shared library. When absent, `binary.path`
    /// must point to a pre-built executable.
    #[serde(default)]
    pub build: Option<BuildConfig>,
}

/// How much of a container run's output the Runner keeps in memory (the
/// `output_limits:` section, #146).
///
/// The pipes are always drained to their end, so the child never blocks; the
/// excess is discarded. Stdout over its cap fails the job with
/// `EXECUTION_ERROR` and a message naming the cap; stderr over its cap is
/// truncated to its first and last half with a `[truncated N bytes]` marker.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OutputLimitsConfig {
    /// Most bytes of a container run's stdout kept. Default: 64 MiB
    /// (67108864). A run that writes more fails the job with
    /// `EXECUTION_ERROR`.
    #[serde(default = "default_max_stdout_bytes")]
    pub max_stdout_bytes: u64,
    /// Most bytes of a container run's stderr kept: the first and the last
    /// half of this, with a marker between them. Default: 16 MiB (16777216).
    #[serde(default = "default_max_stderr_bytes")]
    pub max_stderr_bytes: u64,
}

impl Default for OutputLimitsConfig {
    fn default() -> Self {
        Self {
            max_stdout_bytes: default_max_stdout_bytes(),
            max_stderr_bytes: default_max_stderr_bytes(),
        }
    }
}

fn default_max_stdout_bytes() -> u64 {
    64 * 1024 * 1024
}

fn default_max_stderr_bytes() -> u64 {
    16 * 1024 * 1024
}

/// Top-level server configuration loaded from a YAML file.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ServerConfig {
    /// Which execution backend to use.
    #[serde(default)]
    pub backend: Backend,

    /// Bearer-token authentication (SRS-IF-006). When absent, auth is disabled.
    #[serde(default)]
    pub auth: Option<AuthConfig>,

    /// TLS for the Runner API (SRS-IF-010). When present, the Runner serves
    /// HTTPS only, with this certificate and key. When absent, it serves plain
    /// HTTP, which the contract allows only behind a TLS-terminating proxy or
    /// on the local host.
    #[serde(default)]
    pub tls: Option<TlsConfig>,

    /// Binary under test configuration.
    pub binary: BinaryConfig,

    /// Workspace directory for evidence and tool output. Each job works in
    /// its own subdirectory, removed when the job finishes unless
    /// `keep_job_workspaces` is set.
    #[serde(default = "default_workspace")]
    pub workspace: PathBuf,

    /// Keep each job's working directory (tool output such as the valgrind
    /// XML) after the job has finished, e.g. to debug a tool. Default: removed.
    #[serde(default)]
    pub keep_job_workspaces: bool,

    /// How many finished jobs stay queryable through `GET /api/v1/jobs/{id}`;
    /// older ones are dropped and answer 404 (backlog F-M5). Waiting and
    /// running jobs are always kept. Default: 1000; at least 1, or a finished
    /// job would vanish before its client could fetch the result.
    #[serde(default = "default_max_finished_jobs")]
    pub max_finished_jobs: usize,

    /// How many accepted jobs may wait in the queue for the next execution
    /// slot; a submission beyond that is refused (#146). Bounds the memory the
    /// queue and the job store can take. Default: 64; at least 1.
    #[serde(default = "default_max_queued_jobs")]
    pub max_queued_jobs: usize,

    /// Largest `timeout_secs` a job may ask for, in seconds; a submission above
    /// it is refused with 400 `VALIDATION_ERROR` (#146). Default: 86400 (24 h).
    #[serde(default = "default_max_timeout_secs")]
    pub max_timeout_secs: u64,

    /// How much of a container run's stdout and stderr is kept in memory
    /// (#146); the pipes are always drained. Defaults: 64 MiB / 16 MiB.
    #[serde(default)]
    pub output_limits: OutputLimitsConfig,

    /// Docker backend settings (tools, build step, container limits).
    #[serde(default)]
    pub docker: DockerBackendConfig,

    /// Which host directories a client-supplied job `input` path may come
    /// from (#145). An empty section means only the directory of
    /// `binary.path` (of `docker.build.source` in build mode).
    #[serde(default)]
    pub job_input: JobInputConfig,

    /// Description of the target hardware.
    ///
    /// Returned verbatim in `JobStatusResponse.hardware` so the reporter can
    /// record which device produced each result.
    #[serde(default)]
    pub hardware: sqt_types::HardwareInfo,

    /// Runner identity and toolchain metadata for `GET /api/v1/version`.
    #[serde(default)]
    pub runner_hardware: HardwareConfig,

    /// Qualification documents served via `GET /api/v1/docs`.
    ///
    /// When absent the endpoint serves an empty set (200, no documents), so
    /// the Runner declares no requirements. Configure this to point to the
    /// directory the ML-L Provider fills before a qualification session.
    #[serde(default)]
    pub docs: Option<DocsConfig>,
}

/// The `tls:` section: PEM files of the Runner's certificate chain and private
/// key (SRS-IF-010). Relative paths are resolved against the working directory.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TlsConfig {
    /// Certificate chain, PEM, leaf certificate first.
    pub cert: PathBuf,
    /// Private key of the leaf certificate, PEM (PKCS#8, PKCS#1 or SEC1).
    pub key: PathBuf,
}

fn default_max_finished_jobs() -> usize {
    1000
}

fn default_max_queued_jobs() -> usize {
    64
}

fn default_max_timeout_secs() -> u64 {
    86_400
}

fn default_workspace() -> PathBuf {
    PathBuf::from("/tmp/sqt-dev-server")
}

impl ServerConfig {
    /// The host directories a client-supplied job `input` path may lie under:
    /// `job_input.allowed_dirs` when configured, else the directory of the
    /// configured binary — of `build.source` in build mode, where `binary.path`
    /// is unused. `"/"` is refused, as it would allow every file on the
    /// Runner host (#145).
    ///
    /// # Errors
    ///
    /// Returns an error when one of the directories is `"/"`.
    pub fn allowed_input_dirs(&self) -> Result<Vec<PathBuf>> {
        let configured = &self.job_input.allowed_dirs;
        let dirs: Vec<PathBuf> = if configured.is_empty() {
            let file =
                self.docker.build.as_ref().map_or(self.binary.path.as_str(), |b| b.source.as_str());
            let dir = Path::new(file).parent().unwrap_or_else(|| Path::new("/"));
            vec![dir.to_path_buf()]
        } else {
            configured.clone()
        };
        if let Some(root) = dirs.iter().find(|d| d.as_os_str() == "/" || d.as_os_str().is_empty()) {
            anyhow::bail!(
                "job_input.allowed_dirs must not contain \"{}\": every file on the Runner host \
                 would be a valid job input; name the directory the inputs are kept in",
                root.display()
            );
        }
        Ok(dirs)
    }

    /// Load configuration from a YAML file.
    ///
    /// Relative paths in `binary.path`, `workspace`, `job_input.allowed_dirs`,
    /// and any `build.*` paths are resolved against the current working
    /// directory. Docker requires absolute paths for all volume mounts and
    /// working directories.
    pub fn load(path: &Path) -> Result<Self> {
        let contents = std::fs::read_to_string(path)
            .with_context(|| format!("failed to read config file: {}", path.display()))?;
        let mut config: Self = serde_saphyr::from_str(&contents)
            .with_context(|| format!("failed to parse config file: {}", path.display()))?;

        if config.max_finished_jobs == 0 {
            anyhow::bail!(
                "max_finished_jobs must be at least 1: with 0 every job is dropped the moment \
                 it finishes, before its client can fetch the result"
            );
        }
        if config.max_queued_jobs == 0 {
            anyhow::bail!(
                "max_queued_jobs must be at least 1: with 0 no job would be accepted at all"
            );
        }
        if config.max_timeout_secs == 0 {
            anyhow::bail!("max_timeout_secs must be at least 1: a job asks for at least 1 s");
        }
        if let Some(ref sonar) = config.docker.tools.sonarqube
            && (sonar.connect_timeout_secs == 0 || sonar.request_timeout_secs == 0)
        {
            anyhow::bail!(
                "docker.tools.sonarqube.connect_timeout_secs and request_timeout_secs must be \
                 at least 1: a zero timeout would fail every query"
            );
        }
        if let Some(ref valgrind) = config.docker.tools.valgrind
            && valgrind.nofile_limit == Some(0)
        {
            anyhow::bail!(
                "docker.tools.valgrind.nofile_limit must be at least 1: valgrind cannot open \
                 its own files with no descriptors"
            );
        }
        if config.output_limits.max_stdout_bytes == 0 || config.output_limits.max_stderr_bytes == 0
        {
            anyhow::bail!(
                "output_limits.max_stdout_bytes and output_limits.max_stderr_bytes must be at \
                 least 1"
            );
        }
        if config.runner_hardware.target_id.trim().is_empty() {
            anyhow::bail!(
                "runner_hardware.target_id must not be empty: it is the target hardware \
                 identifier that GET /api/v1/version reports and the report records \
                 (SRS-DATA-003)"
            );
        }
        if config.hardware.cores == Some(0) {
            anyhow::bail!(
                "hardware.cores must be at least 1 when set: it is reported as hardware.cores \
                 and divides cpu.avg_normalized_pct, so 0 would report a core count the CPU \
                 figure was not normalised by — omit cores to use the Docker host's count"
            );
        }

        let cwd = std::env::current_dir().context("failed to determine current directory")?;

        // Resolve TLS file paths to absolute.
        if let Some(ref mut tls) = config.tls {
            if tls.cert.is_relative() {
                tls.cert = cwd.join(&tls.cert);
            }
            if tls.key.is_relative() {
                tls.key = cwd.join(&tls.key);
            }
        }

        // Resolve binary path to absolute.
        let binary_path = PathBuf::from(&config.binary.path);
        if binary_path.is_relative() {
            config.binary.path = cwd.join(&binary_path).display().to_string();
        }

        // Resolve workspace to absolute.
        if config.workspace.is_relative() {
            config.workspace = cwd.join(&config.workspace);
        }

        // Resolve docs directory path to absolute.
        if let Some(ref mut docs) = config.docs
            && docs.directory.is_relative()
        {
            docs.directory = cwd.join(&docs.directory);
        }

        // Resolve build paths to absolute (Docker bind mounts require absolute paths).
        if let Some(ref mut build) = config.docker.build {
            let source = PathBuf::from(&build.source);
            if source.is_relative() {
                build.source = cwd.join(&source).display().to_string();
            }

            let engine_lib = PathBuf::from(&build.engine_lib);
            if engine_lib.is_relative() {
                build.engine_lib = cwd.join(&engine_lib).display().to_string();
            }

            for inc in &mut build.include_dirs {
                let p = PathBuf::from(&*inc);
                if p.is_relative() {
                    *inc = cwd.join(&p).display().to_string();
                }
            }
        }

        // Resolve the allowed job input directories to absolute, then refuse
        // a configuration that would allow any path on the host (#145).
        for dir in &mut config.job_input.allowed_dirs {
            if dir.is_relative() {
                *dir = cwd.join(&*dir);
            }
        }
        config.allowed_input_dirs()?;

        Ok(config)
    }
}

/// Flattened tool configuration used by job executors.
///
/// Built from `ServerConfig` at startup - this is the internal representation
/// that `run_job` and `analysis_job` consume.
#[derive(Clone)]
pub struct ToolConfig {
    /// Image for running the binary; `None` if not configured.
    pub run_image: Option<String>,
    /// Valgrind image; `None` disables leak measurement.
    pub valgrind_image: Option<String>,
    /// Valgrind container file-descriptor limit (`docker.tools.valgrind.
    /// nofile_limit`); `None` uses [`crate::tools::valgrind::DEFAULT_NOFILE_LIMIT`].
    pub valgrind_nofile_limit: Option<u64>,
    /// Coverage image; `None` disables the `coverage.*` figures.
    pub coverage_image: Option<String>,
    /// `SonarQube` URL; `None` disables the issue query.
    pub sonar_url: Option<String>,
    /// `SonarQube` token, read from the configured environment variable at
    /// startup.
    pub sonar_token: Option<String>,
    /// `SonarQube` connection timeout (default 5 s, #148).
    pub sonar_connect_timeout: std::time::Duration,
    /// `SonarQube` overall request timeout (default 10 s, #148).
    pub sonar_request_timeout: std::time::Duration,
    /// Configured `SonarQube` project key; `None` derives one (#149).
    pub sonar_project_key: Option<String>,
    /// Static-analysis image; `None` disables static analysis.
    pub static_image: Option<String>,
}

impl ToolConfig {
    /// Flatten the `tools:` section, reading the `SonarQube` token from its
    /// environment variable.
    pub fn from_tools(tools: &ToolsConfig) -> Self {
        let sonar_token = tools.sonarqube.as_ref().and_then(|s| std::env::var(&s.token_env).ok());

        Self {
            run_image: tools.run.as_ref().map(|r| r.image.clone()),
            valgrind_image: tools.valgrind.as_ref().map(|v| v.image.clone()),
            valgrind_nofile_limit: tools.valgrind.as_ref().and_then(|v| v.nofile_limit),
            coverage_image: tools.coverage.as_ref().map(|c| c.image.clone()),
            sonar_url: tools.sonarqube.as_ref().map(|s| s.url.clone()),
            sonar_token,
            sonar_connect_timeout: std::time::Duration::from_secs(
                tools
                    .sonarqube
                    .as_ref()
                    .map_or_else(default_sonar_connect_timeout_secs, |s| s.connect_timeout_secs),
            ),
            sonar_request_timeout: std::time::Duration::from_secs(
                tools
                    .sonarqube
                    .as_ref()
                    .map_or_else(default_sonar_request_timeout_secs, |s| s.request_timeout_secs),
            ),
            sonar_project_key: tools.sonarqube.as_ref().and_then(|s| s.project_key.clone()),
            static_image: tools.static_analysis.as_ref().map(|s| s.image.clone()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Verifies: SRS-INST-001
    #[test]
    fn every_example_runner_configuration_loads() {
        let dir = Path::new(concat!(env!("CARGO_MANIFEST_DIR"), "/../examples"));
        let mut loaded = 0;
        for entry in std::fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            let name = path.file_name().unwrap().to_string_lossy().into_owned();
            let yaml = path.extension().is_some_and(|e| e.eq_ignore_ascii_case("yaml"));
            if name.starts_with("sqt-runner") && yaml {
                ServerConfig::load(&path).unwrap_or_else(|e| panic!("{name} does not load: {e:#}"));
                loaded += 1;
            }
        }
        assert!(loaded >= 3, "found only {loaded} example Runner configurations");
    }

    /// The Runner refuses a configuration whose hardware type the contract
    /// does not allow, instead of serving a non-conformant response (N-2, #56).
    /// Verifies: SRS-IF-001
    #[test]
    fn hardware_type_outside_the_contract_is_refused() {
        let yaml = r"
binary:
  path: target/debug/my-app
hardware:
  type: x86_64
";
        assert!(serde_saphyr::from_str::<ServerConfig>(yaml).is_err());
        let config: ServerConfig = serde_saphyr::from_str(&yaml.replace("x86_64", "cpu")).unwrap();
        assert_eq!(config.hardware.hw_type, sqt_types::HardwareType::Cpu);
        let config: ServerConfig =
            serde_saphyr::from_str("binary:\n  path: target/debug/my-app\n").unwrap();
        assert_eq!(config.hardware.hw_type, sqt_types::HardwareType::Other);
    }

    /// Verifies: none (reference Runner configuration file; the SRS specifies the Runner API contract, not its configuration schema)
    #[test]
    fn parse_minimal_config() {
        let yaml = r"
binary:
  path: target/debug/my-app
docker:
  tools:
    run:
      image: sqt-run:latest
";
        let config: ServerConfig = serde_saphyr::from_str(yaml).unwrap();
        assert_eq!(config.binary.path, "target/debug/my-app");
        assert!(config.binary.args.is_empty());
        assert!(config.binary.env.is_empty());
        assert!(matches!(config.binary.input_mode, InputMode::Stdin));
        assert!(matches!(config.backend, Backend::Docker));
        assert_eq!(config.workspace, PathBuf::from("/tmp/sqt-dev-server"));
        assert_eq!(config.docker.tools.run.as_ref().unwrap().image, "sqt-run:latest");
        assert!(config.docker.tools.valgrind.is_none());
    }

    /// Verifies: none (reference Runner configuration file; the SRS specifies the Runner API contract, not its configuration schema)
    #[test]
    fn parse_full_config() {
        let yaml = r#"
backend: docker

binary:
  path: target/debug/my-app
  args: ["--model", "resnet50"]
  env:
    LD_LIBRARY_PATH: /opt/libs
    MODEL_DIR: /data/models
  input_mode: arg

workspace: /var/sqt/workspace

docker:
  tools:
    run:
      image: sqt-run:latest
    valgrind:
      image: sqt-valgrind:latest
    coverage:
      image: sqt-coverage:latest
    sonarqube:
      url: http://sonar.local:9000
      token_env: MY_SONAR_TOKEN
    static_analysis:
      image: sqt-static:latest
"#;
        let config: ServerConfig = serde_saphyr::from_str(yaml).unwrap();
        assert_eq!(config.binary.path, "target/debug/my-app");
        assert_eq!(config.binary.args, vec!["--model", "resnet50"]);
        assert_eq!(config.binary.env.get("LD_LIBRARY_PATH").unwrap(), "/opt/libs");
        assert!(matches!(config.binary.input_mode, InputMode::Arg));
        assert_eq!(config.workspace, PathBuf::from("/var/sqt/workspace"));
        assert!(config.docker.tools.valgrind.is_some());
        assert!(config.docker.tools.coverage.is_some());
        assert_eq!(config.docker.tools.sonarqube.as_ref().unwrap().token_env, "MY_SONAR_TOKEN");
    }

    /// Verifies: SRS-IF-006
    #[test]
    fn auth_absent_by_default() {
        let yaml = "binary:\n  path: app\n";
        let config: ServerConfig = serde_saphyr::from_str(yaml).unwrap();
        assert!(config.auth.is_none());
    }

    /// Verifies: SRS-IF-006
    #[test]
    fn auth_parses_token_env() {
        let yaml = "binary:\n  path: app\nauth:\n  token_env: SQT_RUNNER_TOKEN\n";
        let config: ServerConfig = serde_saphyr::from_str(yaml).unwrap();
        assert_eq!(config.auth.as_ref().unwrap().token_env, "SQT_RUNNER_TOKEN");
    }

    /// Verifies: none (reference Runner configuration file; the SRS specifies the Runner API contract, not its configuration schema)
    #[test]
    fn backend_defaults_to_docker_when_absent() {
        let yaml = "binary:\n  path: app\n";
        let config: ServerConfig = serde_saphyr::from_str(yaml).unwrap();
        assert!(matches!(config.backend, Backend::Docker));
    }

    /// Verifies: none (reference Runner configuration file; the SRS specifies the Runner API contract, not its configuration schema)
    #[test]
    fn backend_unknown_value_is_error() {
        let yaml = "backend: labgrid\nbinary:\n  path: app\n";
        let result: Result<ServerConfig, _> = serde_saphyr::from_str(yaml);
        assert!(result.is_err(), "unknown backend should fail to parse until a variant exists");
    }

    /// Verifies: none (reference Runner configuration file; the SRS specifies the Runner API contract, not its configuration schema)
    #[test]
    fn parse_input_mode_stdin() {
        let yaml = r"
binary:
  path: app
  input_mode: stdin
";
        let config: ServerConfig = serde_saphyr::from_str(yaml).unwrap();
        assert!(matches!(config.binary.input_mode, InputMode::Stdin));
    }

    /// Verifies: none (reference Runner configuration file; the SRS specifies the Runner API contract, not its configuration schema)
    #[test]
    fn parse_input_mode_env() {
        let yaml = r#"
binary:
  path: app
  input_mode: "env:INPUT_FILE"
"#;
        let config: ServerConfig = serde_saphyr::from_str(yaml).unwrap();
        match config.binary.input_mode {
            InputMode::Env(ref var) => assert_eq!(var, "INPUT_FILE"),
            other => panic!("expected Env, got {other:?}"),
        }
    }

    /// Verifies: none (reference Runner configuration file; the SRS specifies the Runner API contract, not its configuration schema)
    #[test]
    fn parse_input_mode_invalid() {
        let yaml = r#"
binary:
  path: app
  input_mode: "foobar"
"#;
        let result: Result<ServerConfig, _> = serde_saphyr::from_str(yaml);
        assert!(result.is_err());
    }

    /// Verifies: SRS-FUNC-005
    #[test]
    fn tool_config_from_tools() {
        let yaml = r"
binary:
  path: app
docker:
  tools:
    run:
      image: run:1
    valgrind:
      image: valgrind:1
";
        let config: ServerConfig = serde_saphyr::from_str(yaml).unwrap();
        let tc = ToolConfig::from_tools(&config.docker.tools);
        assert_eq!(tc.run_image.as_deref(), Some("run:1"));
        assert_eq!(tc.valgrind_image.as_deref(), Some("valgrind:1"));
        assert!(tc.coverage_image.is_none());
        assert!(tc.sonar_url.is_none());
        assert!(tc.static_image.is_none());
    }

    /// Verifies: SRS-FUNC-005
    #[test]
    fn tool_config_reads_sonar_token_from_env() {
        let yaml = r"
binary:
  path: app
docker:
  tools:
    run:
      image: run:1
    sonarqube:
      url: http://sonar:9000
      token_env: MY_SONAR_TOKEN
";
        // SAFETY: test-only, single-threaded context
        unsafe { std::env::set_var("MY_SONAR_TOKEN", "secret-token") };
        let config: ServerConfig = serde_saphyr::from_str(yaml).unwrap();
        let tc = ToolConfig::from_tools(&config.docker.tools);
        assert_eq!(tc.sonar_url.as_deref(), Some("http://sonar:9000"));
        assert_eq!(tc.sonar_token.as_deref(), Some("secret-token"));
        unsafe { std::env::remove_var("MY_SONAR_TOKEN") };
    }

    /// `SonarQube` calls get configurable connect and request timeouts with
    /// documented defaults (5 s / 10 s) (#148).
    /// Verifies: SRS-FUNC-005
    #[test]
    fn sonarqube_timeouts_have_defaults_and_can_be_configured() {
        let yaml = r"
binary:
  path: app
docker:
  tools:
    sonarqube:
      url: http://sonar:9000
";
        let config: ServerConfig = serde_saphyr::from_str(yaml).unwrap();
        let sonar = config.docker.tools.sonarqube.as_ref().unwrap();
        assert_eq!((sonar.connect_timeout_secs, sonar.request_timeout_secs), (5, 10));
        let tc = ToolConfig::from_tools(&config.docker.tools);
        assert_eq!(tc.sonar_connect_timeout, std::time::Duration::from_secs(5));
        assert_eq!(tc.sonar_request_timeout, std::time::Duration::from_secs(10));

        let yaml = r"
binary:
  path: app
docker:
  tools:
    sonarqube:
      url: http://sonar:9000
      connect_timeout_secs: 2
      request_timeout_secs: 3
";
        let config: ServerConfig = serde_saphyr::from_str(yaml).unwrap();
        let sonar = config.docker.tools.sonarqube.as_ref().unwrap();
        assert_eq!((sonar.connect_timeout_secs, sonar.request_timeout_secs), (2, 3));
    }

    /// A zero `SonarQube` timeout is refused when the configuration loads, not
    /// left to fail every query at run time (#148).
    /// Verifies: SRS-FUNC-002
    #[test]
    fn a_zero_sonarqube_timeout_is_refused_at_load() {
        for field in ["connect_timeout_secs: 0", "request_timeout_secs: 0"] {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("sqt-runner.yaml");
            std::fs::write(
                &path,
                format!(
                    "binary:\n  path: app\nrunner_hardware:\n  target_id: t\n\
                     docker:\n  tools:\n    sonarqube:\n      url: http://sonar:9000\n      {field}\n"
                ),
            )
            .unwrap();
            let err = ServerConfig::load(&path).expect_err("a zero timeout is refused");
            assert!(format!("{err:#}").contains("timeout"), "{err:#}");
        }
    }

    /// Verifies: SRS-FUNC-005
    #[test]
    fn tool_config_sonar_token_absent_when_env_unset() {
        let yaml = r"
binary:
  path: app
docker:
  tools:
    run:
      image: run:1
    sonarqube:
      url: http://sonar:9000
";
        // SAFETY: test-only, single-threaded context
        unsafe { std::env::remove_var("SONAR_TOKEN") };
        let config: ServerConfig = serde_saphyr::from_str(yaml).unwrap();
        let tc = ToolConfig::from_tools(&config.docker.tools);
        assert!(tc.sonar_token.is_none());
    }

    /// Verifies: none (reference Runner configuration file; the SRS specifies the Runner API contract, not its configuration schema)
    #[test]
    fn parse_env_input_mode_empty_var_name_is_error() {
        let yaml = r#"
binary:
  path: app
  input_mode: "env:"
"#;
        let result: Result<ServerConfig, _> = serde_saphyr::from_str(yaml);
        assert!(result.is_err());
    }

    /// Verifies: none (reference Runner configuration file; the SRS specifies the Runner API contract, not its configuration schema)
    #[test]
    fn server_config_load_resolves_relative_paths() {
        use std::io::Write as _;

        let dir = tempfile::tempdir().unwrap();
        let config_path = dir.path().join("sqt-runner.yaml");
        let mut f = std::fs::File::create(&config_path).unwrap();
        writeln!(
            f,
            r"
binary:
  path: artifacts/ml_l_inference
workspace: workspace
docker:
  tools:
    run:
      image: sqt-run:latest
runner_hardware:
  target_id: test-target
"
        )
        .unwrap();

        let config = ServerConfig::load(&config_path).unwrap();

        assert!(config.binary.path.starts_with('/'), "binary path must be absolute");
        assert!(config.workspace.is_absolute(), "workspace must be absolute");
    }

    /// Verifies: none (reference Runner configuration file; the SRS specifies the Runner API contract, not its configuration schema)
    #[test]
    fn server_config_load_resolves_build_paths() {
        use std::io::Write as _;

        let dir = tempfile::tempdir().unwrap();
        let config_path = dir.path().join("sqt-runner.yaml");
        let mut f = std::fs::File::create(&config_path).unwrap();
        writeln!(
            f,
            r"
binary:
  path: /bin/app
docker:
  tools:
    run:
      image: sqt-run:latest
  build:
    image: gcc:14
    source: src/main.cpp
    engine_lib: lib/libengine.so
    include_dirs:
      - include/
runner_hardware:
  target_id: test-target
"
        )
        .unwrap();

        let config = ServerConfig::load(&config_path).unwrap();
        let build = config.docker.build.unwrap();

        assert!(PathBuf::from(&build.source).is_absolute(), "build.source must be absolute");
        assert!(
            PathBuf::from(&build.engine_lib).is_absolute(),
            "build.engine_lib must be absolute"
        );
        assert!(
            PathBuf::from(&build.include_dirs[0]).is_absolute(),
            "include_dirs[0] must be absolute"
        );
    }

    /// Verifies: none (reference Runner configuration file; the SRS specifies the Runner API contract, not its configuration schema)
    #[test]
    fn server_config_load_resolves_docs_directory() {
        use std::io::Write as _;

        let dir = tempfile::tempdir().unwrap();
        let config_path = dir.path().join("sqt-runner.yaml");
        let mut f = std::fs::File::create(&config_path).unwrap();
        writeln!(
            f,
            r"
binary:
  path: /bin/app
docker:
  tools:
    run:
      image: sqt-run:latest
docs:
  directory: docs/
runner_hardware:
  target_id: test-target
"
        )
        .unwrap();

        let config = ServerConfig::load(&config_path).unwrap();
        let docs = config.docs.unwrap();

        assert!(docs.directory.is_absolute(), "docs.directory must be absolute");
    }

    /// Verifies: none (reference Runner configuration file; the SRS specifies the Runner API contract, not its configuration schema)
    #[test]
    fn server_config_load_keeps_absolute_paths_unchanged() {
        use std::io::Write as _;

        let dir = tempfile::tempdir().unwrap();
        let config_path = dir.path().join("sqt-runner.yaml");
        let mut f = std::fs::File::create(&config_path).unwrap();
        writeln!(
            f,
            r"
binary:
  path: /absolute/path/app
workspace: /absolute/workspace
docker:
  tools:
    run:
      image: sqt-run:latest
runner_hardware:
  target_id: test-target
"
        )
        .unwrap();

        let config = ServerConfig::load(&config_path).unwrap();

        assert_eq!(config.binary.path, "/absolute/path/app");
        assert_eq!(config.workspace, PathBuf::from("/absolute/workspace"));
    }

    /// Load `yaml`, adding the `runner_hardware.target_id` every configuration
    /// must name (SRS-DATA-003); `yaml` supplies everything else.
    fn load_yaml(yaml: &str) -> Result<ServerConfig> {
        load_yaml_verbatim(&format!("{yaml}runner_hardware:\n  target_id: test-target\n"))
    }

    /// Load exactly the YAML given, with nothing added.
    fn load_yaml_verbatim(yaml: &str) -> Result<ServerConfig> {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("runner.yaml");
        std::fs::write(&path, yaml).unwrap();
        ServerConfig::load(&path)
    }

    /// Verifies: none (reference Runner configuration file; the SRS specifies the Runner API contract, not its configuration schema)
    #[test]
    fn zero_max_finished_jobs_rejected() {
        let err = load_yaml("binary:\n  path: /bin/true\nmax_finished_jobs: 0\n")
            .expect_err("max_finished_jobs: 0 must be rejected");
        assert!(format!("{err:#}").contains("max_finished_jobs"), "{err:#}");
        let ok = load_yaml("binary:\n  path: /bin/true\nmax_finished_jobs: 1\n").unwrap();
        assert_eq!(ok.max_finished_jobs, 1);
    }

    // --- Job input allow-list and container limits (#145) -------------------

    /// With no `job_input.allowed_dirs`, the directory of the configured binary
    /// is the only place a job may take its input from.
    /// Verifies: SRS-RES-001
    #[test]
    fn allowed_input_dirs_default_to_the_binaries_directory() {
        let config = load_yaml("binary:\n  path: /opt/sqt/bin/app\n").unwrap();
        assert_eq!(config.allowed_input_dirs().unwrap(), [PathBuf::from("/opt/sqt/bin")]);
        let config = load_yaml(
            "binary:\n  path: /opt/sqt/bin/app\njob_input:\n  allowed_dirs:\n    - /data/inputs\n    - inputs\n",
        )
        .unwrap();
        let dirs = config.allowed_input_dirs().unwrap();
        assert_eq!(dirs.len(), 2);
        assert_eq!(dirs[0], PathBuf::from("/data/inputs"));
        assert!(dirs[1].is_absolute() && dirs[1].ends_with("inputs"), "{dirs:?}");
    }

    /// `"/"` as an allowed input directory would make every file on the Runner
    /// host a valid job input, so the configuration is refused.
    /// Verifies: SRS-RES-001
    #[test]
    fn the_host_root_is_never_an_allowed_input_directory() {
        let err = load_yaml("binary:\n  path: /bin/app\njob_input:\n  allowed_dirs:\n    - /\n")
            .expect_err("`/` must be refused");
        assert!(format!("{err:#}").contains("allowed_dirs"), "{err:#}");
        // A binary directly in `/` leaves `/` as the default allowed directory.
        assert!(load_yaml("binary:\n  path: /app\n").is_err());
    }

    /// The container settings default to no network, no capabilities and
    /// bounded memory and processes, and to the Runner's own user.
    /// Verifies: SRS-RES-002
    #[test]
    fn container_limits_default_to_a_bounded_environment() {
        let config = load_yaml("binary:\n  path: /bin/app\n").unwrap();
        let c = &config.docker.container;
        assert_eq!(c.network, "none");
        assert_eq!(c.memory_mb, 8192);
        assert_eq!(c.pids_limit, 1024);
        assert!(c.cpus.is_none(), "no CPU quota by default: it would distort the CPU figure");
        assert!(c.user.is_none(), "the Runner's own uid:gid by default");
    }

    /// Every limit is configurable for a setup that needs more (or less).
    /// Verifies: SRS-RES-002
    #[test]
    fn container_limits_are_configurable() {
        let yaml = [
            "binary:\n",
            "  path: /bin/app\n",
            "docker:\n",
            "  container:\n",
            "    network: bridge\n",
            "    user: 1000:1000\n",
            "    memory_mb: 16384\n",
            "    pids_limit: 256\n",
            "    cpus: 2.5\n",
        ]
        .concat();
        let config = load_yaml(&yaml).unwrap();
        let c = &config.docker.container;
        assert_eq!(c.network, "bridge");
        assert_eq!(c.user.as_deref(), Some("1000:1000"));
        assert_eq!(c.memory_mb, 16384);
        assert_eq!(c.pids_limit, 256);
        assert_eq!(c.cpus, Some(2.5));
    }

    /// Only the names of `binary.env` may be logged: the values may hold
    /// credentials.
    /// Verifies: SRS-OPS-005
    #[test]
    fn binary_env_keys_never_include_a_value() {
        let yaml = [
            "binary:\n",
            "  path: /bin/app\n",
            "  env:\n",
            "    MODEL_DIR: /data/models\n",
            "    API_TOKEN: s3cr3t\n",
        ]
        .concat();
        let config = load_yaml(&yaml).unwrap();
        assert_eq!(config.binary.env_keys(), ["API_TOKEN", "MODEL_DIR"]);
        let logged = format!("{:?}", config.binary.env_keys());
        assert!(!logged.contains("s3cr3t"), "a value reached the log: {logged}");
    }

    /// Verifies: SRS-IF-010
    #[test]
    fn tls_section_is_optional_and_resolved_to_absolute_paths() {
        let plain = load_yaml("binary:\n  path: /bin/true\n").unwrap();
        assert!(plain.tls.is_none());
        let tls = load_yaml(
            "binary:\n  path: /bin/true\ntls:\n  cert: certs/runner.pem\n  key: /etc/sqt/key.pem\n",
        )
        .unwrap()
        .tls
        .unwrap();
        assert!(tls.cert.is_absolute() && tls.cert.ends_with("certs/runner.pem"));
        assert_eq!(tls.key, PathBuf::from("/etc/sqt/key.pem"));
    }

    // --- Resource bounds (#146) ---------------------------------------------

    /// The queue bound, the largest job timeout and the output capture caps
    /// have documented defaults and are configurable (#146).
    /// Verifies: SRS-RES-003
    #[test]
    fn resource_bounds_have_defaults_and_are_configurable() {
        let config = load_yaml("binary:\n  path: /bin/app\n").unwrap();
        assert_eq!(config.max_queued_jobs, 64);
        assert_eq!(config.max_timeout_secs, 86_400);
        assert_eq!(config.output_limits.max_stdout_bytes, 64 * 1024 * 1024);
        assert_eq!(config.output_limits.max_stderr_bytes, 16 * 1024 * 1024);

        let yaml = [
            "binary:\n",
            "  path: /bin/app\n",
            "max_queued_jobs: 8\n",
            "max_timeout_secs: 3600\n",
            "output_limits:\n",
            "  max_stdout_bytes: 1024\n",
            "  max_stderr_bytes: 512\n",
        ]
        .concat();
        let config = load_yaml(&yaml).unwrap();
        assert_eq!(config.max_queued_jobs, 8);
        assert_eq!(config.max_timeout_secs, 3600);
        assert_eq!(config.output_limits.max_stdout_bytes, 1024);
        assert_eq!(config.output_limits.max_stderr_bytes, 512);
    }

    /// Zero is refused for each bound: it would accept no job, abort every
    /// job, or keep no output at all (#146).
    /// Verifies: SRS-RES-003
    #[test]
    fn zero_resource_bounds_are_refused() {
        for yaml in [
            "binary:\n  path: /bin/app\nmax_queued_jobs: 0\n",
            "binary:\n  path: /bin/app\nmax_timeout_secs: 0\n",
            "binary:\n  path: /bin/app\noutput_limits:\n  max_stdout_bytes: 0\n",
            "binary:\n  path: /bin/app\noutput_limits:\n  max_stderr_bytes: 0\n",
        ] {
            let err = load_yaml(yaml).expect_err("zero must be refused");
            assert!(format!("{err:#}").contains("must be at least 1"), "{yaml}: {err:#}");
        }
    }

    // --- Configuration hardening (#147) -------------------------------------

    /// A misspelt key is a startup error, in every section: silently ignoring
    /// it would leave the Runner less protected than the operator thinks — a
    /// typo in `auth:` would turn authentication off (#147).
    /// Verifies: SRS-OPS-005
    #[test]
    fn unknown_configuration_keys_are_refused() {
        let head = "binary:\n  path: /bin/app\nrunner_hardware:\n  target_id: t\n";
        for extra in [
            // The section itself misspelt: auth would silently be off.
            "aut:\n  token_env: SQT_RUNNER_TOKEN\n",
            // A key inside a section misspelt.
            "auth:\n  token_envs: SQT_RUNNER_TOKEN\n",
            "hardware:\n  type: cpu\n  core_count: 4\n",
            "docker:\n  container:\n    memory: 1024\n",
            "output_limits:\n  max_stdout: 1024\n",
            "job_input:\n  allowed_dirs: []\n  allow: []\n",
            "tls:\n  cert: a.pem\n  key: b.pem\n  ca: c.pem\n",
            "docs:\n  dir: ./docs\n",
            "nonsense: 1\n",
        ] {
            let yaml = format!("{head}{extra}");
            let err = load_yaml_verbatim(&yaml)
                .err()
                .unwrap_or_else(|| panic!("{extra:?} must be refused"));
            assert!(
                format!("{err:#}").contains("unknown field"),
                "{extra:?}: the error must name the unknown field: {err:#}"
            );
        }
        // Keys nested deeper: in a tool section, in `runner_hardware`.
        for extra in [
            "docker:\n  tools:\n    run:\n      image: run:1\n      tag: latest\n",
            "runner_hardware:\n  target_id: t\n  toolchain: {}\n",
        ] {
            let yaml = if extra.starts_with("runner_hardware") {
                format!("binary:\n  path: /bin/app\n{extra}")
            } else {
                format!("{head}{extra}")
            };
            let err = load_yaml_verbatim(&yaml)
                .err()
                .unwrap_or_else(|| panic!("{extra:?} must be refused"));
            assert!(format!("{err:#}").contains("unknown field"), "{extra:?}: {err:#}");
        }
    }

    /// The target hardware identifier is what the report records
    /// (SRS-DATA-003), so a configuration that names none — or names only
    /// whitespace — is refused instead of reporting an empty one (#147).
    /// Verifies: SRS-OPS-005
    #[test]
    fn a_blank_target_id_is_refused() {
        for yaml in [
            "runner_hardware:\n  target_id: \"\"\n",
            "runner_hardware:\n  target_id: \"   \"\n",
            "runner_hardware:\n  toolchain_versions:\n    gcc: \"13\"\n",
            // No `runner_hardware:` section at all.
            "",
        ] {
            let err = load_yaml_verbatim(&format!("binary:\n  path: /bin/app\n{yaml}"))
                .err()
                .unwrap_or_else(|| panic!("{yaml:?} must be refused"));
            assert!(format!("{err:#}").contains("target_id"), "{yaml:?}: {err:#}");
        }
        let ok = load_yaml_verbatim(
            "binary:\n  path: /bin/app\nrunner_hardware:\n  target_id: gr740-leon4\n",
        )
        .unwrap();
        assert_eq!(ok.runner_hardware.target_id, "gr740-leon4");
    }

    /// `hardware.cores: 0` is refused: the Runner reports `hardware.cores`
    /// verbatim in every job response, so it must be the count
    /// `cpu.avg_normalized_pct` was divided by (#147).
    /// Verifies: SRS-OPS-005
    #[test]
    fn zero_hardware_cores_is_refused() {
        let err = load_yaml("binary:\n  path: /bin/app\nhardware:\n  type: cpu\n  cores: 0\n")
            .expect_err("hardware.cores: 0 must be refused");
        assert!(format!("{err:#}").contains("hardware.cores"), "{err:#}");
        let config =
            load_yaml("binary:\n  path: /bin/app\nhardware:\n  type: cpu\n  cores: 4\n").unwrap();
        assert_eq!(config.hardware.cores, Some(4));
        // Absent means "the CPU count of the host that measured".
        let config = load_yaml("binary:\n  path: /bin/app\n").unwrap();
        assert_eq!(config.hardware.cores, None);
    }

    /// The Valgrind container's `--ulimit nofile` limit is configurable under
    /// the Valgrind tool config; the default applies when it is omitted and
    /// zero is refused at load (#149).
    /// Verifies: SRS-FUNC-005
    #[test]
    fn valgrind_nofile_limit_is_configurable_and_zero_is_refused() {
        let config = load_yaml(
            "binary:\n  path: /bin/app\ndocker:\n  tools:\n    valgrind:\n      image: vg:1\n",
        )
        .unwrap();
        assert_eq!(config.docker.tools.valgrind.as_ref().unwrap().nofile_limit, None);
        let tc = ToolConfig::from_tools(&config.docker.tools);
        assert_eq!(tc.valgrind_nofile_limit, None, "the runner uses the 1024 default");

        let config = load_yaml(
            "binary:\n  path: /bin/app\ndocker:\n  tools:\n    valgrind:\n      image: vg:1\n      nofile_limit: 4096\n",
        )
        .unwrap();
        let tc = ToolConfig::from_tools(&config.docker.tools);
        assert_eq!(tc.valgrind_nofile_limit, Some(4096));

        let err = load_yaml(
            "binary:\n  path: /bin/app\ndocker:\n  tools:\n    valgrind:\n      image: vg:1\n      nofile_limit: 0\n",
        )
        .expect_err("zero must be refused");
        assert!(format!("{err:#}").contains("nofile_limit"), "{err:#}");
    }

    /// The `SonarQube` project key can be configured; without it the Runner
    /// derives one (#149).
    /// Verifies: SRS-FUNC-005
    #[test]
    fn sonar_project_key_is_configurable() {
        let config = load_yaml(
            "binary:\n  path: /bin/app\ndocker:\n  tools:\n    sonarqube:\n      url: http://sonar:9000\n      project_key: my-project\n",
        )
        .unwrap();
        let tc = ToolConfig::from_tools(&config.docker.tools);
        assert_eq!(tc.sonar_project_key.as_deref(), Some("my-project"));
    }
}
