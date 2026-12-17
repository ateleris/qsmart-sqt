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

use clap::Parser;
use tokio::sync::Semaphore;

mod auth;
mod build_info;
mod collectors;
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
use sqt_types::HardwareInfo;

/// How many jobs the reference Runner executes at the same time. One, so
/// that the measurements of one job are not disturbed by another; further
/// jobs queue in submission order. Declared in `GET /api/v1/version`.
const JOBS_AT_A_TIME: u32 = 1;

#[derive(Parser)]
#[command(
    name = "sqt-runner",
    // Crate version, git describe and commit (SRS-CDR-001).
    version = build_info::VERSION,
    about = "Local job runner for SQT development (executes tools in Docker containers)"
)]
struct Cli {
    /// Path to the YAML configuration file
    #[arg(short, long)]
    config: PathBuf,

    /// TCP port to listen on (default: 3000); the address is `--host` and
    /// this port — the configuration file has no address of its own
    #[arg(short, long, default_value = "3000")]
    port: u16,

    /// IP address to bind to (default: 127.0.0.1): an IPv4 address such as
    /// 127.0.0.1, or an IPv6 address such as `::1`. A plain-HTTP bind to any
    /// address but a loopback one is refused without a `tls:` section
    #[arg(long, default_value = "127.0.0.1")]
    host: IpAddr,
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
/// environment variable is unset or holds nothing but whitespace — a
/// misconfiguration that would otherwise silently leave every endpoint open.
///
/// Surrounding whitespace is trimmed off the token, so a trailing newline from
/// the file the variable was read from does not turn every request into a
/// `401` (#147).
fn resolve_auth_token(auth: Option<&AuthConfig>) -> Option<String> {
    let Some(cfg) = auth else {
        tracing::warn!(
            "bearer authentication DISABLED — no `auth:` section in config; \
             all endpoints except /health are unauthenticated (SRS-IF-006)"
        );
        return None;
    };

    let token = expected_token(cfg);
    tracing::info!("bearer authentication enabled (token from ${})", cfg.token_env);
    Some(token)
}

/// The bearer token from the environment variable `cfg.token_env`, trimmed of
/// surrounding whitespace (#147).
///
/// # Panics
///
/// Panics when the variable is unset, or holds no token once its surrounding
/// whitespace — a trailing newline, say — is trimmed off: a Runner that
/// requires a token it cannot know would reject every request, so it does not
/// start at all.
fn expected_token(cfg: &AuthConfig) -> String {
    let raw = std::env::var(&cfg.token_env).unwrap_or_default();
    let token = raw.trim();
    assert!(
        !token.is_empty(),
        "auth is configured (auth.token_env = {}) but that environment variable is unset or \
         empty — set it to the bearer token (whitespace around it is ignored) or remove the \
         auth section",
        cfg.token_env
    );
    token.to_string()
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
    // The workspace path identifies this Runner instance in the `sqt.runner`
    // label of every container, so the startup sweep removes only this
    // Runner's leftover containers (#148).
    let runner_label = server_config.workspace.display().to_string();
    let mut container_settings = docker::ContainerSettings::from(&server_config.docker.container);
    container_settings.runner_label.clone_from(&runner_label);
    docker::configure_container(container_settings);
    docker::configure_output_limits(docker::OutputLimits::from(&server_config.output_limits));

    let auth_token = resolve_auth_token(server_config.auth.as_ref());

    // Load and check the certificate before anything else starts (SRS-IF-010):
    // an unreadable, mismatched or expired certificate stops the Runner here.
    let tls_config = server_config.tls.clone();
    let certs = tls_config
        .as_ref()
        .map(|t| tls::ServerCerts::load(t).expect("failed to load the TLS certificate or key"));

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

    // Startup sweep (#148): a previous run that crashed or was killed left
    // containers and per-job workspace directories behind. Only containers
    // carrying this Runner's label are removed, so another Runner on the same
    // host is not touched.
    let removed_containers = docker::sweep_containers(&runner_label);
    if removed_containers > 0 {
        tracing::info!(
            removed_containers,
            "startup sweep: removed leftover containers of this Runner"
        );
    }
    let removed_workspaces = executor::sweep_stale_workspaces(&server_config.workspace, |dir| {
        executor.remove_workspace(dir)
    });
    if removed_workspaces > 0 {
        tracing::info!(removed_workspaces, "startup sweep: removed stale job workspaces");
    }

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
        runner_version: build_info::VERSION.to_owned(),
        os: std::env::consts::OS.to_string(),
    };

    // All routes require bearer auth (SRS-IF-006) except /health, the
    // unauthenticated liveness probe. `handlers::router` builds that router,
    // so the tests exercise the routes the server actually serves (#147).
    // `state` stays for the graceful shutdown (#148).
    let app = handlers::router(state.clone(), auth_token);

    // Parsed, not formatted and re-parsed: an IPv6 address such as `::1`
    // needs the brackets `SocketAddr` adds (#147).
    let addr = SocketAddr::new(cli.host, cli.port);

    // Plain HTTP may only reach a loopback bind (SRS-IF-010).
    refuse_plain_http_exposure(addr, certs.is_some());

    let listener = tokio::net::TcpListener::bind(addr).await.unwrap();
    // Serve until SIGINT or SIGTERM; dropping the serving future stops
    // accepting connections, then the running and queued jobs are cancelled
    // and cleaned up, bounded by the grace period (#148, SRS-OPS-008).
    let mut terminate = Box::pin(termination_signal());
    let serve = async {
        if let (Some(certs), Some(tls_config)) = (certs, tls_config) {
            tracing::info!(
                "sqt-runner listening on https://{addr} (SIGHUP reloads the certificate)"
            );
            tokio::spawn(watch_certificate_reload(tls_config, certs.clone()));
            tls::serve(listener, app, certs).await;
        } else {
            tracing::info!("sqt-runner listening on http://{addr}");
            tls::serve_plain(listener, app).await;
        }
    };
    tokio::select! {
        () = serve => {}
        () = &mut terminate => {
            tracing::info!("termination signal received: shutting down gracefully");
        }
    }
    handlers::shutdown(&state, handlers::SHUTDOWN_GRACE).await;
    // Exit explicitly: the runtime might otherwise wait for a blocking job
    // thread the grace period already gave up on. Everything that is left is
    // removed by the startup sweep of the next start (#148).
    std::process::exit(0);
}

/// Resolve on `SIGINT` (Ctrl-C) or `SIGTERM` (#148).
async fn termination_signal() {
    let ctrl_c = async {
        if let Err(e) = tokio::signal::ctrl_c().await {
            tracing::warn!(error = %e, "cannot listen for Ctrl-C");
            std::future::pending::<()>().await;
        }
    };
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        match signal(SignalKind::terminate()) {
            Ok(mut term) => {
                tokio::select! {
                    () = ctrl_c => {}
                    _ = term.recv() => {}
                }
            }
            Err(e) => {
                tracing::warn!(error = %e, "cannot listen for SIGTERM");
                ctrl_c.await;
            }
        }
    }
    #[cfg(not(unix))]
    ctrl_c.await;
}

/// Reload the TLS certificate and key whenever the process receives `SIGHUP`,
/// so a renewed certificate takes effect without a restart (#147). A reload
/// that fails — a half-written file, an expired certificate — is logged and
/// leaves the certificate in use in place; the Runner keeps serving.
async fn watch_certificate_reload(tls: config::TlsConfig, certs: tls::ServerCerts) {
    use tokio::signal::unix::{SignalKind, signal};

    let mut hangup = match signal(SignalKind::hangup()) {
        Ok(hangup) => hangup,
        Err(e) => {
            tracing::warn!(
                error = %e,
                "cannot listen for SIGHUP: the certificate is only reloaded by a restart"
            );
            return;
        }
    };
    while hangup.recv().await.is_some() {
        match certs.reload(&tls) {
            Ok(()) => tracing::info!("SIGHUP: TLS certificate and key reloaded"),
            Err(e) => tracing::error!(
                error = %format!("{e:#}"),
                "SIGHUP: TLS reload failed; the certificate in use stays in use"
            ),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::net::SocketAddr;

    use clap::Parser as _;

    use super::{AuthConfig, Cli, expected_token, plain_http_bind_error};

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

    /// `--host` takes an IP address, IPv6 included: the bind address is built
    /// from it and `--port`, not formatted and re-parsed (#147).
    /// Verifies: none (reference Runner command-line options, not an SRS requirement)
    #[test]
    fn cli_parses_an_ipv6_host_and_builds_the_bind_address() {
        let cli =
            Cli::try_parse_from(["sqt-runner", "-c", "sqt-runner.yaml", "--host", "::1"]).unwrap();
        assert_eq!(SocketAddr::new(cli.host, cli.port), "[::1]:3000".parse().unwrap());
        let cli = Cli::try_parse_from([
            "sqt-runner",
            "-c",
            "sqt-runner.yaml",
            "--host",
            "2001:db8::1",
            "--port",
            "8443",
        ])
        .unwrap();
        assert_eq!(SocketAddr::new(cli.host, cli.port), "[2001:db8::1]:8443".parse().unwrap());
        // The defaults: loopback IPv4, port 3000.
        let cli = Cli::try_parse_from(["sqt-runner", "-c", "sqt-runner.yaml"]).unwrap();
        assert_eq!(SocketAddr::new(cli.host, cli.port), "127.0.0.1:3000".parse().unwrap());
        // Something that is not an IP address is refused by the parser.
        assert!(
            Cli::try_parse_from(["sqt-runner", "-c", "sqt-runner.yaml", "--host", "localhost"])
                .is_err()
        );
        assert!(
            Cli::try_parse_from(["sqt-runner", "-c", "sqt-runner.yaml", "--host", "1.2.3"])
                .is_err()
        );
    }

    /// The `--port` and `--host` help says what they do: they are the bind
    /// address, not overrides of a configuration field (the config has none).
    /// Verifies: none (reference Runner command-line options, not an SRS requirement)
    #[test]
    fn cli_help_describes_the_bind_flags_without_claiming_config_overrides() {
        use clap::CommandFactory as _;
        let help = Cli::command().render_long_help().to_string();
        assert!(!help.contains("overrides config"), "{help}");
        assert!(help.contains("TCP port") && help.contains("IP address to bind"), "{help}");
    }

    /// The bearer token is trimmed of surrounding whitespace — a trailing
    /// newline from the file it was read from — and a variable that holds no
    /// token at all stops the Runner from starting (#147).
    /// Verifies: SRS-IF-006
    #[test]
    fn the_expected_token_is_trimmed_and_refused_when_blank() {
        let name = "SQT_TEST_TOKEN_TRIMMED_147";
        let cfg = AuthConfig { token_env: name.to_string() };

        // SAFETY: test-only, unique variable name for this test
        unsafe { std::env::set_var(name, "  s3cr3t-token\n") };
        assert_eq!(expected_token(&cfg), "s3cr3t-token");
        // SAFETY: test-only
        unsafe { std::env::set_var(name, "\ts3cr3t-token \r\n") };
        assert_eq!(expected_token(&cfg), "s3cr3t-token");

        // Whitespace only: refused, as is an unset variable.
        for value in [Some(""), Some("  \n\t"), None] {
            match value {
                // SAFETY: test-only
                Some(v) => unsafe { std::env::set_var(name, v) },
                // SAFETY: test-only
                None => unsafe { std::env::remove_var(name) },
            }
            let panicked = std::panic::catch_unwind(|| expected_token(&cfg)).is_err();
            assert!(panicked, "{value:?} must be refused");
        }
    }
}
