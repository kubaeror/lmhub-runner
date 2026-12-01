//! `lmhub-runner arena <command>` CLI surface.
//!
//! `worker` is the container entrypoint. `serve` starts the API and internal
//! LLM proxy (the queue dispatcher is a later slice). The remaining commands
//! are thin HTTP clients: they read `ARENA_URL` + `ARENA_TOKEN` and never open
//! a database connection, a Docker socket or an S3 client.
//!
//! `export` is deliberately honest about what the HTTP API can do: worker
//! artifacts are published by the backend at the end of a run and are not
//! retained for a remote re-upload, so the command returns a clear non-zero
//! error instead of pretending to succeed. `reindex` is implemented as an
//! admin API extension that rebuilds the public index/stats server-side.

use crate::api::client::{ArenaClient, ClientConfig, ClientError};
use crate::api::routes::{ArenaDetail, CreateArenaModel, CreateArenaRequest};
use crate::types::ArenaStatus;
use clap::{Args, Parser, Subcommand};
use std::time::Duration;

/// How often `status --watch` polls the API.
const STATUS_POLL_INTERVAL: Duration = Duration::from_secs(2);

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
    /// Run the HTTP API and internal LLM proxy (queue dispatch is a later slice)
    Serve,
    /// Execute exactly one run from a worker spec file
    Worker {
        /// Path to the backend-written spec JSON (mode 0600)
        #[arg(long, value_name = "PATH")]
        spec: std::path::PathBuf,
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
        /// Print machine-readable JSON (one object per poll)
        #[arg(long)]
        json: bool,
    },
    /// Cancel a queued or running arena
    Cancel {
        /// Arena id
        id: String,
    },
    /// Retry failed or cancelled runs in an arena (new attempts)
    Retry {
        /// Arena id
        id: String,
    },
    /// Re-upload a run's local artifacts (deferred: use `reindex` instead)
    ///
    /// The HTTP API has no artifact-upload endpoint, so this command returns a
    /// clear non-zero error. It exists for CLI-surface compatibility until an
    /// artifact-retention/upload design lands.
    Export {
        /// Arena id
        id: String,
    },
    /// Rebuild arena/index.json from public result.json files
    Reindex {
        /// Replace a non-empty index even when no public results are listed
        #[arg(long)]
        force: bool,
    },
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
            Self::Reindex { .. } => "reindex",
        }
    }
}

/// CLI failures. Every variant maps to a non-zero process exit via `main`.
#[derive(Debug, Clone, thiserror::Error, PartialEq, Eq)]
pub enum CliError {
    #[error("arena worker failed: {0}")]
    Worker(String),
    #[error("arena serve failed: {0}")]
    Serve(String),
    #[error("arena client configuration error: {0}")]
    Config(String),
    #[error("arena API error: {0}")]
    Api(String),
    #[error("invalid arguments: {0}")]
    Usage(String),
    #[error("{0}")]
    Unsupported(String),
}

/// Dispatch a parsed command.
pub fn run(command: ArenaCommand) -> Result<(), CliError> {
    match command {
        ArenaCommand::Worker { spec } => {
            // The CLI is synchronous (the no-args TUI path stays untouched);
            // worker mode gets its own runtime for the async agent pipeline.
            lmhub_core::redact::init();
            let runtime = build_runtime()?;
            runtime
                .block_on(crate::worker::run_worker(&spec))
                .map_err(|e| CliError::Worker(e.to_string()))
        }
        ArenaCommand::Serve => {
            #[cfg(unix)]
            {
                let runtime = build_runtime()?;
                runtime
                    .block_on(crate::api::serve::run_from_env())
                    .map_err(|error| CliError::Serve(error.to_string()))
            }
            #[cfg(not(unix))]
            {
                Err(CliError::Unsupported(
                    "arena serve requires a Unix target (the LLM proxy uses a Unix socket)".into(),
                ))
            }
        }
        ArenaCommand::Export { id } => Err(CliError::Unsupported(format!(
            "arena export {id} is not available over the HTTP API: worker artifacts are \
             published by the backend at the end of a run and are not retained for a remote \
             re-upload. Run `arena reindex` to rebuild the public index after a backend publish."
        ))),
        other => {
            let config =
                ClientConfig::from_env().map_err(|error| CliError::Config(error.to_string()))?;
            let runtime = build_runtime()?;
            runtime.block_on(run_api_command(other, config))
        }
    }
}

fn build_runtime() -> Result<tokio::runtime::Runtime, CliError> {
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .map_err(|error| CliError::Config(format!("cannot start async runtime: {error}")))
}

async fn run_api_command(command: ArenaCommand, config: ClientConfig) -> Result<(), CliError> {
    let client = ArenaClient::from_config(&config).map_err(client_error)?;
    match command {
        ArenaCommand::Create(args) => {
            let body = create_request(&args)?;
            let response = client
                .create_arena(&body, None)
                .await
                .map_err(client_error)?;
            println!("{}", response.arena_id);
            Ok(())
        }
        ArenaCommand::Status { id, watch, json } => run_status(&client, &id, watch, json).await,
        ArenaCommand::Cancel { id } => {
            let response = client.cancel_arena(&id).await.map_err(client_error)?;
            println!("{} {}", response.arena_id, response.status.as_str());
            Ok(())
        }
        ArenaCommand::Retry { id } => {
            let response = client.retry_arena(&id).await.map_err(client_error)?;
            println!("{}", response.arena_id);
            for run_id in response.run_ids {
                println!("{run_id}");
            }
            Ok(())
        }
        ArenaCommand::Reindex { force } => {
            let report = client.reindex(force).await.map_err(client_error)?;
            println!(
                "reindexed {} public result(s): {} run(s), {} model(s), {} skipped",
                report.result_count,
                report.index_runs,
                report.stats_models,
                report.skipped.len()
            );
            Ok(())
        }
        other => Err(CliError::Unsupported(format!(
            "arena {} is not an API client command",
            other.name()
        ))),
    }
}

fn client_error(error: ClientError) -> CliError {
    CliError::Api(error.to_string())
}

async fn run_status(
    client: &ArenaClient,
    id: &str,
    watch: bool,
    json: bool,
) -> Result<(), CliError> {
    loop {
        let arena = client.arena(id).await.map_err(client_error)?;
        if json {
            let line = serde_json::to_string(&arena)
                .map_err(|error| CliError::Api(format!("cannot encode status JSON: {error}")))?;
            println!("{line}");
        } else {
            print_status(&arena);
        }
        if !watch || is_terminal(arena.status) {
            return Ok(());
        }
        tokio::time::sleep(STATUS_POLL_INTERVAL).await;
    }
}

fn is_terminal(status: ArenaStatus) -> bool {
    matches!(
        status,
        ArenaStatus::Finished | ArenaStatus::Failed | ArenaStatus::Cancelled
    )
}

fn print_status(arena: &ArenaDetail) {
    let cost = arena
        .totals
        .cost_usd
        .map(|cost| format!("${cost:.2}"))
        .unwrap_or_else(|| "cost unknown".to_string());
    println!(
        "{}  {}  {}  runs={} finished={} failed={} {}",
        arena.id,
        arena.name,
        arena.status.as_str(),
        arena.totals.runs,
        arena.totals.finished,
        arena.totals.failed,
        cost
    );
    for run in &arena.runs {
        let duration = run
            .duration_ms
            .map(|ms| format!("{}s", ms / 1000))
            .unwrap_or_else(|| "-".to_string());
        println!(
            "  {}  {}/{}  reasoning={}  rep={} attempt={}  {}  agent={} build={}  {}  toolFails={}",
            run.id,
            run.provider_id,
            run.model_id,
            run.reasoning,
            run.repetition,
            run.attempt,
            run.status.as_str(),
            run.agent_status
                .map(|status| status.as_str())
                .unwrap_or("-"),
            run.build_status
                .map(|status| status.as_str())
                .unwrap_or("-"),
            duration,
            run.tool_calls_failed
                .map(|value| value.to_string())
                .unwrap_or_else(|| "-".to_string()),
        );
    }
}

/// Build the request body from CLI arguments without touching the network.
fn create_request(args: &CreateArgs) -> Result<CreateArenaRequest, CliError> {
    if args.task.trim().is_empty() {
        return Err(CliError::Usage("--task must not be empty".into()));
    }
    if args.reps == 0 {
        return Err(CliError::Usage("--reps must be at least 1".into()));
    }
    if let Some(budget) = args.budget {
        if !budget.is_finite() || budget < 0.0 {
            return Err(CliError::Usage(
                "--budget must be a finite non-negative number".into(),
            ));
        }
    }
    let mut models = Vec::with_capacity(args.models.len());
    for raw in &args.models {
        let (provider, model) = raw
            .split_once('/')
            .ok_or_else(|| CliError::Usage(format!("--model {raw:?} must be PROVIDER/MODEL")))?;
        let provider = provider.trim();
        let model = model.trim();
        if provider.is_empty() || model.is_empty() {
            return Err(CliError::Usage(format!(
                "--model {raw:?} must be PROVIDER/MODEL"
            )));
        }
        models.push(CreateArenaModel {
            provider_id: provider.to_string(),
            model_id: model.to_string(),
            reasoning: "high".to_string(),
        });
    }
    let name = args
        .name
        .clone()
        .filter(|name| !name.trim().is_empty())
        .unwrap_or_else(|| {
            let now = time::OffsetDateTime::now_utc();
            format!(
                "{}-{:04}{:02}{:02}T{:02}{:02}{:02}Z",
                args.task,
                now.year(),
                u8::from(now.month()),
                now.day(),
                now.hour(),
                now.minute(),
                now.second()
            )
        });
    Ok(CreateArenaRequest {
        name,
        task_id: args.task.clone(),
        models,
        repetitions: args.reps,
        max_cost_usd: args.budget,
    })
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

    fn create_args() -> CreateArgs {
        CreateArgs {
            task: "website".into(),
            models: vec![
                "openai/gpt-5.5".into(),
                "anthropic/claude-sonnet-4-5".into(),
            ],
            reps: 2,
            budget: Some(5.0),
            name: Some("nightly".into()),
        }
    }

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
        ArenaCli::try_parse_from(["arena", "reindex", "--force"]).unwrap();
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
    fn create_request_splits_only_on_the_first_slash() {
        let mut args = create_args();
        args.models = vec!["openrouter/anthropic/claude".into()];
        let body = create_request(&args).unwrap();
        assert_eq!(body.models[0].provider_id, "openrouter");
        assert_eq!(body.models[0].model_id, "anthropic/claude");
        assert_eq!(body.models[0].reasoning, "high");
        assert_eq!(body.name, "nightly");
        assert_eq!(body.repetitions, 2);
        assert_eq!(body.max_cost_usd, Some(5.0));
    }

    #[test]
    fn create_request_rejects_malformed_models_and_budgets() {
        let mut args = create_args();
        args.models = vec!["openai".into()];
        assert!(matches!(create_request(&args), Err(CliError::Usage(_))));

        let mut args = create_args();
        args.models = vec!["/gpt".into()];
        assert!(matches!(create_request(&args), Err(CliError::Usage(_))));

        let mut args = create_args();
        args.reps = 0;
        assert!(matches!(create_request(&args), Err(CliError::Usage(_))));

        let mut args = create_args();
        args.budget = Some(-1.0);
        assert!(matches!(create_request(&args), Err(CliError::Usage(_))));
    }

    #[test]
    fn create_request_defaults_a_timestamped_name() {
        let mut args = create_args();
        args.name = None;
        let body = create_request(&args).unwrap();
        assert!(body.name.starts_with("website-"), "{}", body.name);
        assert!(body.name.ends_with('Z'), "{}", body.name);
    }

    #[test]
    fn export_reports_unsupported_instead_of_pretending_to_succeed() {
        let error = run(ArenaCommand::Export { id: "abc".into() }).unwrap_err();
        let text = error.to_string();
        assert!(text.contains("not available over the HTTP API"), "{text}");
        assert!(text.contains("reindex"), "{text}");
    }

    #[test]
    fn status_watch_stops_only_at_terminal_states() {
        assert!(!is_terminal(ArenaStatus::Queued));
        assert!(!is_terminal(ArenaStatus::Running));
        assert!(is_terminal(ArenaStatus::Finished));
        assert!(is_terminal(ArenaStatus::Failed));
        assert!(is_terminal(ArenaStatus::Cancelled));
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
            spec: std::path::PathBuf::from("/definitely/not/a/worker-spec.json"),
        })
        .unwrap_err();
        match err {
            CliError::Worker(message) => {
                assert!(!message.is_empty(), "{message}");
            }
            other => panic!("expected worker error, got {other:?}"),
        }
    }
}
