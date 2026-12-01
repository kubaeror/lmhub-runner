//! `lmhub-runner arena <command>` CLI surface.
//!
//! Batch 1 defines the complete clap surface. `worker` is live since Batch 2
//! (the Phase 0 container entrypoint); every other command returns a clear,
//! non-zero "not implemented yet" error until its service lands in a later
//! batch. The default `lmhub-runner` invocation (no arguments) remains the
//! interactive TUI and never enters this module.

use clap::{Args, Parser, Subcommand};
use std::path::PathBuf;

/// Top-level `arena` parser. Embedded by `lmhub-runner` as the `arena`
/// subcommand; also usable standalone from tests and internal tooling.
#[derive(Debug, Parser)]
#[command(
    name = "arena",
    about = "Run, inspect and export lmhub arena benchmarks",
    disable_help_subcommand = true
)]
pub struct ArenaCli {
    #[command(subcommand)]
    pub command: ArenaCommand,
}

/// Every arena command. Keep this list in sync with the plan's CLI contract;
/// `arena --help` is part of the operator interface.
#[derive(Debug, Clone, Subcommand)]
pub enum ArenaCommand {
    /// Run the HTTP API, queue and Docker orchestration
    Serve,
    /// Execute exactly one run from a worker spec file
    Worker {
        /// Path to the backend-written spec JSON (mode 0600)
        #[arg(long, value_name = "PATH")]
        spec: PathBuf,
    },
    /// Create an arena from a task and one or more models
    Create(CreateArgs),
    /// Show an arena's status
    Status {
        /// Arena id
        id: String,
        /// Poll until the arena reaches a terminal state
        #[arg(long)]
        watch: bool,
        /// Print machine-readable JSON
        #[arg(long)]
        json: bool,
    },
    /// Cancel a queued or running arena
    Cancel {
        /// Arena id
        id: String,
    },
    /// Retry failed runs in an arena (new attempts)
    Retry {
        /// Arena id
        id: String,
    },
    /// Re-upload a run's local artifacts and update the public index
    Export {
        /// Arena id
        id: String,
    },
    /// Rebuild arena/index.json from public result.json files
    Reindex,
}

/// Arguments for `arena create`.
#[derive(Debug, Clone, Args)]
pub struct CreateArgs {
    /// Task id, e.g. `website` or `website-3d`
    #[arg(long)]
    pub task: String,
    /// One or more `provider/model` entries; repeat `--model`
    #[arg(long = "model", value_name = "PROVIDER/MODEL", required = true)]
    pub models: Vec<String>,
    /// Repetitions per model
    #[arg(long, default_value_t = 1)]
    pub reps: u32,
    /// Total budget in USD (optional; null means no explicit cap)
    #[arg(long)]
    pub budget: Option<f64>,
    /// Arena name; defaults to `<task>-<UTC timestamp>` when omitted
    #[arg(long)]
    pub name: Option<String>,
}

impl ArenaCommand {
    /// Stable command name used in errors and logs.
    pub fn name(&self) -> &'static str {
        match self {
            Self::Serve => "serve",
            Self::Worker { .. } => "worker",
            Self::Create(_) => "create",
            Self::Status { .. } => "status",
            Self::Cancel { .. } => "cancel",
            Self::Retry { .. } => "retry",
            Self::Export { .. } => "export",
            Self::Reindex => "reindex",
        }
    }
}

/// Commands are parsed in batch 1 but their services are wired later.
#[derive(Debug, Clone, thiserror::Error, PartialEq, Eq)]
pub enum CliError {
    #[error("arena {command} is not implemented yet; it is wired in a later arena phase")]
    NotImplemented { command: &'static str },
    #[error("arena worker failed: {0}")]
    Worker(String),
}

/// Dispatch a parsed command.
///
/// `worker` is live: it is the Phase 0 container entrypoint. Every other
/// command intentionally fails with a clear non-zero error: returning success
/// without doing the work would silently lie to operators and automation.
pub fn run(command: ArenaCommand) -> Result<(), CliError> {
    match command {
        ArenaCommand::Worker { spec } => {
            // The CLI is synchronous (the no-args TUI path stays untouched);
            // worker mode gets its own runtime for the async agent pipeline.
            lmhub_core::redact::init();
            let runtime = tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .build()
                .map_err(|e| CliError::Worker(format!("cannot start async runtime: {e}")))?;
            runtime
                .block_on(crate::worker::run_worker(&spec))
                .map_err(|e| CliError::Worker(e.to_string()))
        }
        other => {
            let name = other.name();
            Err(CliError::NotImplemented { command: name })
        }
    }
}

/// The standalone `arena` clap command (help/tests).
pub fn command() -> clap::Command {
    <ArenaCli as clap::CommandFactory>::command()
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::CommandFactory;

    const ALL_COMMANDS: [&str; 8] = [
        "serve", "worker", "create", "status", "cancel", "retry", "export", "reindex",
    ];

    #[test]
    fn help_lists_every_command() {
        let help = command().render_help().to_string();
        for name in ALL_COMMANDS {
            assert!(
                help.contains(name),
                "arena --help is missing {name}:\n{help}"
            );
        }
    }

    #[test]
    fn debug_assert_accepts_the_full_surface() {
        ArenaCli::command().debug_assert();
    }

    #[test]
    fn parses_every_command() {
        ArenaCli::try_parse_from(["arena", "serve"]).unwrap();
        ArenaCli::try_parse_from(["arena", "worker", "--spec", "/work/spec.json"]).unwrap();
        ArenaCli::try_parse_from([
            "arena",
            "create",
            "--task",
            "website",
            "--model",
            "openai/gpt-5.5",
            "--model",
            "anthropic/claude-sonnet-4-5",
            "--reps",
            "2",
            "--budget",
            "5",
            "--name",
            "nightly",
        ])
        .unwrap();
        ArenaCli::try_parse_from(["arena", "status", "abc", "--watch", "--json"]).unwrap();
        ArenaCli::try_parse_from(["arena", "cancel", "abc"]).unwrap();
        ArenaCli::try_parse_from(["arena", "retry", "abc"]).unwrap();
        ArenaCli::try_parse_from(["arena", "export", "abc"]).unwrap();
        ArenaCli::try_parse_from(["arena", "reindex"]).unwrap();
    }

    #[test]
    fn create_requires_at_least_one_model_and_accepts_an_optional_name() {
        let parsed = ArenaCli::try_parse_from([
            "arena",
            "create",
            "--task",
            "website",
            "--model",
            "openai/gpt-5.5",
        ])
        .unwrap();
        match parsed.command {
            ArenaCommand::Create(args) => {
                assert_eq!(args.task, "website");
                assert_eq!(args.models, ["openai/gpt-5.5"]);
                assert_eq!(args.reps, 1);
                assert_eq!(args.name, None);
            }
            other => panic!("expected create, got {other:?}"),
        }

        assert!(
            ArenaCli::try_parse_from(["arena", "create", "--task", "website"]).is_err(),
            "--model is required"
        );
    }

    #[test]
    fn commands_report_not_implemented_clearly() {
        for command in [
            ArenaCommand::Serve,
            ArenaCommand::Create(CreateArgs {
                task: "website".into(),
                models: vec!["openai/gpt-5.5".into()],
                reps: 1,
                budget: None,
                name: None,
            }),
            ArenaCommand::Status {
                id: "abc".into(),
                watch: false,
                json: false,
            },
            ArenaCommand::Cancel { id: "abc".into() },
            ArenaCommand::Retry { id: "abc".into() },
            ArenaCommand::Export { id: "abc".into() },
            ArenaCommand::Reindex,
        ] {
            let name = command.name().to_string();
            let err = run(command).unwrap_err();
            assert!(err.to_string().contains(&name));
            assert!(err.to_string().contains("not implemented"));
        }
    }

    #[test]
    fn worker_is_wired_and_reports_a_failure() {
        #[cfg(unix)]
        if unsafe { libc::geteuid() } == 0 {
            // Root would enter the real worker (and wait for /work/spec.json);
            // the fail-closed path is covered by the worker unit test.
            return;
        }
        let err = run(ArenaCommand::Worker {
            spec: PathBuf::from("/definitely/not/a/worker-spec.json"),
        })
        .unwrap_err();
        match err {
            CliError::Worker(message) => {
                assert!(!message.is_empty(), "{message}");
                assert!(!message.contains("not implemented"), "{message}");
            }
            other => panic!("expected worker error, got {other:?}"),
        }
    }
}
