// SPDX-FileCopyrightText: 2026 Ateleris GmbH
// SPDX-License-Identifier: ESA-PL-permissive-2.4

//! The operator interface of the `sqt` command (SRS-HF-001, SRS-OPS-002).
//!
//! `sqt --help` and `sqt <command> --help` describe every command, option and
//! exit code, so the interface needs no external documentation to be used.

use std::path::PathBuf;

use clap::{ArgAction, Parser, Subcommand, ValueEnum};

const RUN_AFTER_HELP: &str = "\
Exit codes:
  0  every specification passed and every output was written
  1  a specification failed, hit an infrastructure error, needed an
     instrumentation the Runner could not provide (NOT_SUPPORTED), or was
     cancelled on the Runner in a run this process was not asked to stop
     (CANCELLED), or an evidence or output file could not be written
  2  the run was interrupted (Ctrl-C or SIGTERM)

Each run writes its report, PDF, traceability matrix, QDP archive and evidence
into <report.output_dir>/runs/<run_id>/ and prints that location at the end.
The directory is complete only when its COMPLETE marker exists; a directory
without it is incomplete (the run was interrupted or a write failed).";

/// Command line of the `sqt` binary.
#[derive(Debug, Parser)]
#[command(
    name = "sqt",
    // Crate version, git describe and commit (SRS-CDR-001).
    version = crate::build_info::VERSION,
    about = "Software Qualification Toolkit: qualifies an ML library against its requirements \
             through a Runner"
)]
pub struct Cli {
    /// Log more: -v adds debug messages, -vv also every request and response
    /// payload exchanged with the Runner. Both add to a `RUST_LOG` filter.
    #[arg(short, long, action = ArgAction::Count, global = true)]
    pub verbose: u8,

    /// Log only warnings and errors.
    #[arg(short, long, global = true, conflicts_with = "verbose")]
    pub quiet: bool,

    /// The command to run.
    #[command(subcommand)]
    pub command: Commands,
}

/// The commands of `sqt`.
#[derive(Debug, Subcommand)]
pub enum Commands {
    /// Run a full qualification session against the SQT Runner.
    #[command(after_help = RUN_AFTER_HELP)]
    Run {
        /// Path to the configuration file (sqt-reporter.yaml).
        #[arg(short, long, env = "SQT_CONFIG")]
        config: PathBuf,
        /// Also copy the JSON report to this path (it is always written into the
        /// run directory). The target must not be a directory, and its parent
        /// directory must exist and be writable; checked before any job runs.
        #[arg(short, long)]
        output: Option<PathBuf>,
        /// Validate config and Runner connectivity; exit without submitting jobs.
        #[arg(long)]
        preflight: bool,
    },
    // The pre-flight mode of SRS-OPS-007.
    /// Validate config, check Runner connectivity and auth, load spec files —
    /// without submitting any jobs.
    ///
    /// Equivalent to `sqt run --preflight` but available as a first-class
    /// subcommand for CI pipelines that want a dedicated pre-flight step.
    /// Exits 0 when every check passes, 1 otherwise.
    Preflight {
        /// Path to the configuration file (sqt-reporter.yaml).
        #[arg(short, long, env = "SQT_CONFIG")]
        config: PathBuf,
    },
    /// Print the JSON Schema (draft 2020-12) for the Reporter configuration,
    /// the test specification format, the declared API profile or a workload
    /// file, for editor completion and validation (SRS-FUNC-013).
    Schema {
        /// Which schema to print: `config` for sqt-reporter.yaml, `spec` for
        /// a `*.sqt.yaml` test specification, `api-profile` for an API
        /// profile file (SRS-FUNC-021), `workload` for a workload file
        /// (SRS-FUNC-022).
        #[arg(value_enum)]
        schema: SchemaKind,
    },
}

/// The schema `sqt schema` prints.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum SchemaKind {
    /// The Reporter configuration file (`sqt-reporter.yaml`).
    Config,
    /// A test specification file (`*.sqt.yaml`).
    Spec,
    /// A declared API profile file (SRS-FUNC-021).
    ApiProfile,
    /// A workload file (SRS-FUNC-022).
    Workload,
}

impl Cli {
    /// The log filter for this command line (SRS-OPS-002).
    ///
    /// `-q` logs warnings and errors only. Otherwise the base filter is
    /// `RUST_LOG` (`rust_log`), or `info` when that is unset, empty or not a
    /// valid filter; `-v` adds the SQT's debug messages to it and `-vv` its
    /// trace messages, which carry every request and response payload of the
    /// Runner contract.
    pub fn log_filter(&self, rust_log: Option<&str>) -> String {
        if self.quiet {
            return "warn".to_owned();
        }
        let base = rust_log
            .map(str::trim)
            .filter(|f| !f.is_empty() && tracing_subscriber::EnvFilter::try_new(f).is_ok())
            .unwrap_or("info");
        match self.verbose {
            0 => base.to_owned(),
            1 => format!("{base},sqt_reporter=debug"),
            _ => format!("{base},sqt_reporter=trace"),
        }
    }
}

#[cfg(test)]
mod tests {
    use clap::CommandFactory;

    use super::*;

    fn parse(args: &[&str]) -> Cli {
        Cli::try_parse_from(args).expect("command line parses")
    }

    /// Verifies: SRS-HF-001
    #[test]
    fn command_definition_is_consistent() {
        Cli::command().debug_assert();
    }

    /// Verifies: SRS-HF-001
    #[test]
    fn help_lists_the_commands_and_options() {
        let help = Cli::command().render_long_help().to_string();
        for needle in ["run", "preflight", "schema", "--verbose", "--quiet", "--help", "--version"]
        {
            assert!(help.contains(needle), "`sqt --help` does not mention {needle}:\n{help}");
        }
    }

    /// Verifies: SRS-HF-001
    #[test]
    fn run_help_describes_options_exit_codes_and_outputs() {
        let mut cmd = Cli::command();
        let help = cmd.find_subcommand_mut("run").unwrap().render_long_help().to_string();
        for needle in ["--config", "SQT_CONFIG", "--output", "--preflight", "Exit codes", "runs/"] {
            assert!(help.contains(needle), "`sqt run --help` does not mention {needle}:\n{help}");
        }
    }

    /// Verifies: SRS-HF-001
    #[test]
    fn run_has_no_positional_input() {
        let cmd = Cli::command();
        for sub in ["run", "preflight"] {
            let sub = cmd.find_subcommand(sub).unwrap();
            assert_eq!(sub.get_positionals().count(), 0, "`{}` takes a positional", sub.get_name());
            let config = sub.get_arguments().find(|a| a.get_id() == "config").unwrap();
            assert_eq!(config.get_env().and_then(|e| e.to_str()), Some("SQT_CONFIG"));
        }
    }

    /// Verifies: SRS-OPS-002
    #[test]
    fn verbosity_flags_select_the_log_filter() {
        let cases: [(&[&str], &str); 5] = [
            (&["sqt", "run", "-c", "x.yaml"], "info"),
            (&["sqt", "-q", "run", "-c", "x.yaml"], "warn"),
            (&["sqt", "run", "-c", "x.yaml", "-v"], "info,sqt_reporter=debug"),
            (&["sqt", "-vv", "run", "-c", "x.yaml"], "info,sqt_reporter=trace"),
            (&["sqt", "preflight", "-c", "x.yaml", "-vvv"], "info,sqt_reporter=trace"),
        ];
        for (args, filter) in cases {
            assert_eq!(parse(args).log_filter(None), filter, "{args:?}");
        }
    }

    /// Verifies: SRS-OPS-002
    #[test]
    fn verbosity_flags_add_to_rust_log() {
        let rust_log = Some("info,reqwest=debug");
        assert_eq!(parse(&["sqt", "run", "-c", "x"]).log_filter(rust_log), "info,reqwest=debug");
        assert_eq!(
            parse(&["sqt", "run", "-c", "x", "-vv"]).log_filter(rust_log),
            "info,reqwest=debug,sqt_reporter=trace"
        );
        assert_eq!(parse(&["sqt", "-q", "run", "-c", "x"]).log_filter(rust_log), "warn");
    }

    /// Verifies: SRS-OPS-002
    #[test]
    fn empty_or_invalid_rust_log_falls_back_to_info() {
        for rust_log in ["", "  ", "sqt_reporter=loud"] {
            assert_eq!(parse(&["sqt", "run", "-c", "x"]).log_filter(Some(rust_log)), "info");
            assert_eq!(
                parse(&["sqt", "run", "-c", "x", "-v"]).log_filter(Some(rust_log)),
                "info,sqt_reporter=debug"
            );
        }
    }

    /// Verifies: SRS-OPS-002
    #[test]
    fn verbose_and_quiet_conflict() {
        assert!(Cli::try_parse_from(["sqt", "-q", "-v", "run", "-c", "x"]).is_err());
    }

    /// Verifies: SRS-FUNC-013
    #[test]
    fn schema_subcommand_takes_config_or_spec() {
        assert!(matches!(
            parse(&["sqt", "schema", "config"]).command,
            Commands::Schema { schema: SchemaKind::Config }
        ));
        assert!(matches!(
            parse(&["sqt", "schema", "spec"]).command,
            Commands::Schema { schema: SchemaKind::Spec }
        ));
        assert!(matches!(
            parse(&["sqt", "schema", "api-profile"]).command,
            Commands::Schema { schema: SchemaKind::ApiProfile }
        ));
        assert!(matches!(
            parse(&["sqt", "schema", "workload"]).command,
            Commands::Schema { schema: SchemaKind::Workload }
        ));
        assert!(Cli::try_parse_from(["sqt", "schema", "runner"]).is_err());
        let mut cmd = Cli::command();
        let help = cmd.find_subcommand_mut("schema").unwrap().render_long_help().to_string();
        for needle in ["config", "spec", "api-profile", "workload", "2020-12"] {
            assert!(
                help.contains(needle),
                "`sqt schema --help` does not mention {needle}:\n{help}"
            );
        }
    }
}
