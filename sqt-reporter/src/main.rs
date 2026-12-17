// SPDX-FileCopyrightText: 2026 Ateleris GmbH
// SPDX-License-Identifier: ESA-PL-permissive-2.4

//! The `sqt` command: runs a qualification session or its pre-flight check
//! against a Runner. See `sqt --help` and [`sqt_reporter::cli`].

use anyhow::Result;
use clap::Parser;
use sqt_reporter::cli::{Cli, Commands, SchemaKind};
use sqt_reporter::{
    api, config, console, evidence, orchestrator, outputs, preflight, report, schema, signals,
    specs,
};
use tokio_util::sync::CancellationToken;

/// Print the JSON Schema of the configuration or specification format
/// (SRS-FUNC-013).
fn print_schema(kind: SchemaKind) {
    let json = match kind {
        SchemaKind::Config => schema::config_schema_json(),
        SchemaKind::Spec => schema::spec_schema_json(),
    };
    console::text(format_args!("{json}"));
}

#[tokio::main]
async fn main() -> Result<()> {
    let cli = Cli::parse();

    // RUST_LOG (or info), raised by -v / -vv, or warn with -q (SRS-OPS-002).
    let rust_log = std::env::var("RUST_LOG").ok();
    tracing_subscriber::fmt()
        .with_env_filter(tracing_subscriber::EnvFilter::new(cli.log_filter(rust_log.as_deref())))
        .init();

    match cli.command {
        Commands::Schema { schema: kind } => print_schema(kind),

        Commands::Preflight { config } => {
            let cfg = config::load_config(&config)?;
            cfg.print_summary();

            let client = build_client(&cfg)?;

            match preflight::preflight(&cfg, &client).await {
                Ok(()) => {
                    tracing::info!("Pre-flight OK");
                }
                Err(e) => {
                    console::error(format_args!("Pre-flight FAILED: {e}"));
                    std::process::exit(1);
                }
            }
        }

        Commands::Run { config, output, preflight: do_preflight } => {
            let cfg = config::load_config(&config)?;
            // Refuse a bad `-o` target at startup, before any job is
            // submitted (#157).
            if let Some(path) = output.as_deref() {
                outputs::validate_report_copy(path)?;
            }
            cfg.print_summary();

            let specs = specs::loader::load_specs(
                &cfg.test_specs.files,
                cfg.runner.job_timeout_secs,
                cfg.runner.job_safety_timeout_secs,
            )?;
            if specs.is_empty() {
                tracing::warn!("No specs defined - nothing to run");
                return Ok(());
            }

            // ---------------------------------------------------------------
            // Graceful shutdown: SIGTERM + Ctrl-C (SRS-OPS-008)
            // ---------------------------------------------------------------
            let (token, abort) = spawn_signal_handler();

            let client = build_client(&cfg)?;

            if do_preflight {
                match preflight::preflight(&cfg, &client).await {
                    Ok(()) => {
                        tracing::info!("Pre-flight OK");
                        return Ok(());
                    }
                    Err(e) => {
                        console::error(format_args!("Pre-flight FAILED: {e}"));
                        std::process::exit(1);
                    }
                }
            }

            // Everything this run writes goes into its own directory (SRS-FUNC-008).
            let run_dir = evidence::RunDir::create(&cfg.report.output_dir)?;
            let mut ev_store = evidence::EvidenceStore::new(run_dir)?;

            let run =
                orchestrator::run_with_abort(&specs, &client, &cfg, token, abort, &mut ev_store)
                    .await;
            let (mut result, provenance, stopped) = match run {
                Ok((result, provenance)) => (result, provenance, None),
                Err(stopped) => {
                    // The run stopped before any specification was evaluated.
                    // The report and the summary still list every specification,
                    // as blocked (SRS-OPS-003, SRS-FUNC-009).
                    let reason = stopped.to_string();
                    let (result, provenance) = orchestrator::blocked_run(
                        &specs,
                        &cfg,
                        &reason,
                        stopped.version.as_ref(),
                        stopped.interrupted,
                        stopped.requirement_set,
                        stopped.discovery,
                    );
                    (result, provenance, Some(reason))
                }
            };
            orchestrator::persist_runner_responses(&client, &mut ev_store);

            let (rep, written) = outputs::write_run_outputs(
                &mut result,
                provenance,
                &mut ev_store,
                output.as_deref(),
            );
            report::print_terminal(&rep, &written.run_dir);
            let code = report::exit_code(result.interrupted, &rep.summary);
            if let Some(reason) = &stopped {
                console::line(format_args!("Run stopped before evaluation: {reason}"));
                // A run a termination signal stopped exits like any interrupted
                // run (SRS-OPS-008).
                std::process::exit(code);
            }
            tracing::info!("Report: {}", written.report_json.display());
            if let Some(ref path) = output {
                tracing::info!("Report copied to {}", path.display());
            }
            tracing::info!("QDP bundle: {}", written.qdp.display());

            // Exit code 2 for interrupted, 1 for any failed, infra-errored,
            // not-supported or un-signalled-cancelled spec, or an evidence or
            // output write failure (#157), and 0 only when everything passed
            // and every output was written (SRS-OPS-001/006).
            if code != 0 {
                std::process::exit(code);
            }
        }
    }

    Ok(())
}

/// The Runner client for `cfg`: the bearer token from the environment variable
/// the configuration names (already checked by validation) and the configured
/// CA certificate (SRS-IF-006, SRS-IF-010).
fn build_client(cfg: &config::SqtConfig) -> Result<api::ApiClient> {
    let token = cfg.runner.token_env.as_ref().and_then(|var| std::env::var(var).ok());
    let ca_cert = cfg.runner.ca_cert_pem()?;
    api::ApiClient::with_ca_cert(
        &cfg.runner.url,
        token.as_deref(),
        (&cfg.runner).into(),
        ca_cert.as_deref(),
    )
}

/// Handle Ctrl-C and SIGTERM (SRS-OPS-008): the first signal cancels the first
/// token, which stops submitting and lets the jobs already on the Runner
/// finish; a second signal cancels the second, which cancels them on the
/// Runner (#63) and waits only for the Runner to acknowledge that; a third
/// ends the process at once with exit code 2 (#154).
fn spawn_signal_handler() -> (CancellationToken, CancellationToken) {
    signals::spawn_signal_handler(signals::termination_signals(), |code| {
        std::process::exit(code);
    })
}
