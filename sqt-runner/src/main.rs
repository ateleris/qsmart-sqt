// SPDX-FileCopyrightText: 2026 Ateleris GmbH
// SPDX-License-Identifier: ESA-PL-permissive-2.4

//! The reference SQT Runner: an HTTP server implementing the Runner API
//! contract (`job-api.openapi.yaml`) for development and end-to-end testing of
//! the SQT without target hardware (SRS-INST-001).
//!
//! It runs the binary under test and the measurement tools in Docker
//! containers, one job at a time, and serves the documents of a configured
//! directory as the Runner's declared requirements. Its timing and memory
//! figures are functional evidence, not normative for a target platform.

use std::{net::IpAddr, net::SocketAddr, path::PathBuf, sync::Arc};

use axum::{
    Router,
    routing::{get, post},
};
use clap::Parser;
use tokio::sync::Semaphore;

mod auth;
mod config;
mod docker;
mod executor;
mod handlers;
mod store;
mod tls;
mod tools;

use config::{
    AuthConfig, Backend, BinaryConfig, DockerBackendConfig, DocsConfig, HardwareConfig,
    ServerConfig, ToolConfig,
};
use executor::{ExecutionBackend, docker::DockerExecutor};
use handlers::get_version;
use sqt_types::HardwareInfo;

/// How many jobs the reference Runner executes at the same time. One, so
/// that the measurements of one job are not disturbed by another; further
/// jobs queue in submission order. Declared in `GET /api/v1/version`.
const JOBS_AT_A_TIME: u32 = 1;

#[derive(Parser)]
#[command(
    name = "sqt-runner",
    version,
    about = "Local job runner for SQT development (executes tools in Docker containers)"
)]
struct Cli {
    /// Path to the YAML configuration file
    #[arg(short, long)]
    config: PathBuf,

    /// Port to listen on (overrides config)
    #[arg(short, long, default_value = "3000")]
    port: u16,

    /// Host to bind to (overrides config)
    #[arg(long, default_value = "127.0.0.1")]
    host: String,
}

fn now_iso() -> String {
    // RFC 3339 in UTC, e.g. `2026-11-20T15:36:17.123456789Z`.
    jiff::Timestamp::now().to_string()
}

/// Whether `ip` is the local machine: a loopback address, the IPv4-mapped
/// IPv6 loopback included, so it matches the Reporter's transport rule
/// (`check_transport`, SRS-IF-010).
fn is_loopback_bind(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => v4.is_loopback(),
        IpAddr::V6(v6) => {
            v6.is_loopback() || v6.to_ipv4_mapped().is_some_and(|v4| v4.is_loopback())
        }
    }
}

/// Refuse to serve plain HTTP on a bind address other machines can reach. The
/// contract is carried over TLS (SRS-IF-010); a non-loopback bind therefore
/// needs a `tls:` section. A TLS-terminating proxy works with a Runner bound
/// to a loopback address. `0.0.0.0` and `::` are non-loopback.
///
/// Returns the operator-facing error when plain HTTP would be exposed on
/// `addr`, and `None` when `addr` is a loopback address.
fn plain_http_bind_error(addr: SocketAddr) -> Option<String> {
    if is_loopback_bind(addr.ip()) {
        return None;
    }
    Some(format!(
        "refusing to serve plain HTTP on {addr}, which other machines can reach: the Runner \
         API contract requires TLS (SRS-IF-010) — add a `tls:` section to the configuration, \
         or bind a loopback address (behind a TLS-terminating proxy if other machines need \
         the Runner)"
    ))
}

/// Refuse to start when plain HTTP would be exposed on `addr` (SRS-IF-010),
/// before any socket is bound.
fn refuse_plain_http_exposure(addr: SocketAddr, has_tls: bool) {
    if !has_tls && let Some(err) = plain_http_bind_error(addr) {
        eprintln!("{err}");
        std::process::exit(1);
    }
}

/// Run startup readiness checks: the execution backend's own preflight (Docker
/// daemon, images, binary) plus the core's docs-directory check, which is
/// backend-independent.
fn run_preflight_checks(executor: &dyn ExecutionBackend, docs: Option<&DocsConfig>) {
    tracing::info!("running preflight checks...");

    executor.preflight().expect("preflight: backend check failed");

    if let Some(docs) = docs {
        assert!(
            docs.directory.is_dir(),
            "preflight: docs directory not found or not a directory: {} — \
             ensure the ML-L Provider has pre-placed documents there",
            docs.directory.display()
        );
        let n = std::fs::read_dir(&docs.directory)
            .expect("preflight: cannot read docs directory")
            .filter_map(std::result::Result::ok)
            .filter(|e| e.file_type().is_ok_and(|t| t.is_file()))
            .count();
        tracing::info!("docs directory OK: {} ({n} file(s))", docs.directory.display());
    }

    tracing::info!("preflight checks passed");
}

/// Construct the execution backend selected by `backend:`. Adding a backend is
/// a new match arm here (plus a `Backend` variant and its config section).
fn build_executor(
    backend: Backend,
    binary: BinaryConfig,
    docker: DockerBackendConfig,
    hardware: HardwareInfo,
    runner_hardware: HardwareConfig,
    allowed_input_dirs: Vec<std::path::PathBuf>,
) -> Arc<dyn ExecutionBackend> {
    match backend {
        Backend::Docker => {
            let tool_config = ToolConfig::from_tools(&docker.tools);
            Arc::new(
                DockerExecutor::new(
                    binary,
                    docker.build,
                    tool_config,
                    hardware,
                    runner_hardware.target_id,
                    runner_hardware.toolchain_versions,
                )
                .with_allowed_input_dirs(allowed_input_dirs),
            )
        }
    }
}

/// Resolve the expected bearer token from the auth config (SRS-IF-006).
///
/// Returns `None` when authentication is disabled (no `auth:` section), logging
/// a prominent warning. Aborts startup if auth is configured but the named
/// environment variable is unset or empty — a misconfiguration that would
/// otherwise silently leave every endpoint open.
fn resolve_auth_token(auth: Option<&AuthConfig>) -> Option<String> {
    let Some(cfg) = auth else {
        tracing::warn!(
            "bearer authentication DISABLED — no `auth:` section in config; \
             all endpoints except /health are unauthenticated (SRS-IF-006)"
        );
        return None;
    };

    let token = std::env::var(&cfg.token_env).ok().filter(|t| !t.is_empty()).unwrap_or_else(|| {
        panic!(
            "auth is configured (auth.token_env = {}) but that environment \
                 variable is unset or empty — set it or remove the auth section",
            cfg.token_env
        )
    });
    tracing::info!("bearer authentication enabled (token from ${})", cfg.token_env);
    Some(token)
}

/// Log the loaded configuration at startup. Only the *names* of the configured
/// environment variables are logged: a value may be a credential
/// (SRS-OPS-005, #145).
fn log_config(config: &ServerConfig, allowed_input_dirs: &[std::path::PathBuf]) {
    tracing::info!("backend: {:?}", config.backend);
    tracing::info!("binary under test: {}", config.binary.path);
    if !config.binary.args.is_empty() {
        tracing::info!("binary args: {:?}", config.binary.args);
    }
    if !config.binary.env.is_empty() {
        tracing::info!("binary env keys: {:?}", config.binary.env_keys());
    }
    tracing::info!("input mode: {:?}", config.binary.input_mode);
    tracing::info!("allowed job input directories: {allowed_input_dirs:?}");

    if let Some(ref build) = config.docker.build {
        tracing::info!("build image: {}", build.image);
        tracing::info!("build source: {}", build.source);
        tracing::info!("build engine_lib: {}", build.engine_lib);
    }

    if let Some(ref docs) = config.docs {
        tracing::info!("docs directory: {}", docs.directory.display());
    } else {
        tracing::info!(
            "docs directory: not configured (GET /api/v1/docs returns empty document and \
             attachment lists)"
        );
    }

    let tools = &config.docker.tools;
    if let Some(ref t) = tools.run {
        tracing::info!("run image: {}", t.image);
    }
    if let Some(ref t) = tools.valgrind {
        tracing::info!("valgrind image: {}", t.image);
    }
    if let Some(ref t) = tools.coverage {
        tracing::info!("coverage image: {}", t.image);
    }
    if let Some(ref t) = tools.sonarqube {
        tracing::info!("sonarqube URL: {}", t.url);
    }
    if let Some(ref t) = tools.static_analysis {
        tracing::info!("static analysis image: {}", t.image);
    }
}

#[tokio::main]
async fn main() {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .init();

    let cli = Cli::parse();

    let server_config = ServerConfig::load(&cli.config).expect("failed to load configuration file");

    // The directories a client-supplied job input may come from (#145), and
    // the isolation and resource limits of every tool container (#145).
    let allowed_input_dirs = server_config
        .allowed_input_dirs()
        .expect("invalid job_input.allowed_dirs; check the configuration");
    log_config(&server_config, &allowed_input_dirs);
    docker::configure_container(docker::ContainerSettings::from(&server_config.docker.container));
    docker::configure_output_limits(docker::OutputLimits::from(&server_config.output_limits));

    let auth_token = resolve_auth_token(server_config.auth.as_ref());

    // Load and check the certificate before anything else starts (SRS-IF-010).
    let tls_config = server_config
        .tls
        .as_ref()
        .map(|t| tls::load_server_config(t).expect("failed to load the TLS certificate or key"));

    let executor = build_executor(
        server_config.backend,
        server_config.binary,
        server_config.docker,
        server_config.hardware,
        server_config.runner_hardware,
        allowed_input_dirs,
    );

    run_preflight_checks(executor.as_ref(), server_config.docs.as_ref());

    // Create workspace root directory (per-job subdirs are created at job start)
    std::fs::create_dir_all(&server_config.workspace)
        .expect("failed to create workspace directory");

    let state = handlers::AppState {
        store: store::new_store(),
        workspace: server_config.workspace,
        keep_job_workspaces: server_config.keep_job_workspaces,
        max_finished_jobs: server_config.max_finished_jobs,
        max_queued_jobs: server_config.max_queued_jobs,
        max_timeout_secs: server_config.max_timeout_secs,
        executor,
        // One job at a time, so that measurements do not disturb each other.
        job_semaphore: Arc::new(Semaphore::new(JOBS_AT_A_TIME as usize)),
        max_concurrent_jobs: JOBS_AT_A_TIME,
        job_queue: Arc::new(handlers::JobQueue::new(server_config.max_queued_jobs)),
        docs_dir: server_config.docs.map(|d| d.directory),
        docs_cache: Arc::new(std::sync::Mutex::new(handlers::DocsCache::default())),
        runner_version: env!("CARGO_PKG_VERSION").to_string(),
        os: std::env::consts::OS.to_string(),
    };

    // All routes require bearer auth (SRS-IF-006) except /health, the
    // unauthenticated liveness probe. When no token is configured the auth
    // layer is omitted (a warning was already logged by resolve_auth_token).
    let mut protected = Router::new()
        .route("/api/v1/jobs", post(handlers::create_job))
        .route("/api/v1/jobs/{job_id}", get(handlers::get_job))
        .route("/api/v1/jobs/{job_id}/cancel", post(handlers::cancel_job))
        .route("/api/v1/docs", get(handlers::get_docs))
        .route("/api/v1/version", get(get_version));
    if let Some(token) = auth_token {
        protected = protected.route_layer(axum::middleware::from_fn_with_state(
            Arc::new(token),
            auth::require_bearer,
        ));
    }

    let app = Router::new()
        .route("/api/v1/health", get(handlers::get_health))
        .merge(protected)
        .with_state(state);

    let addr: SocketAddr = format!("{}:{}", cli.host, cli.port).parse().expect("invalid host:port");

    // Plain HTTP may only reach a loopback bind (SRS-IF-010).
    refuse_plain_http_exposure(addr, tls_config.is_some());

    let listener = tokio::net::TcpListener::bind(addr).await.unwrap();
    if let Some(tls_config) = tls_config {
        tracing::info!("sqt-runner listening on https://{addr}");
        tls::serve(listener, app, tls_config).await;
    } else {
        tracing::info!("sqt-runner listening on http://{addr}");
        tls::serve_plain(listener, app).await;
    }
}

#[cfg(test)]
mod tests {
    use std::net::SocketAddr;

    use super::plain_http_bind_error;

    /// Verifies: SRS-IF-010
    #[test]
    fn plain_http_is_refused_on_a_non_loopback_bind() {
        for addr in ["0.0.0.0:3000", "[::]:3000", "192.168.1.10:3000", "[2001:db8::1]:3000"] {
            let addr: SocketAddr = addr.parse().unwrap();
            assert!(plain_http_bind_error(addr).is_some(), "{addr} must be refused");
        }
        for addr in ["127.0.0.1:3000", "127.5.6.7:3000", "[::1]:3000", "[::ffff:127.0.0.1]:3000"] {
            let addr: SocketAddr = addr.parse().unwrap();
            assert!(plain_http_bind_error(addr).is_none(), "{addr} must be allowed");
        }
    }
}
