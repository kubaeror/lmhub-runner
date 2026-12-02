//! Production run dispatcher: turn claimed queue rows into worker containers,
//! publish their exports and terminalize the run.
//!
//! The dispatcher is deliberately orchestration-only. Claiming, container
//! lifecycle, export download, publication and database transitions live in
//! [`crate::queue`], [`crate::docker`], [`crate::publish`] and [`crate::db`].
//! This module wires them together and owns the failure taxonomy:
//!
//! - **benchmark result** — a valid export exists. The run is marked
//!   `finished` with the result's `agentStatus`/`buildStatus`, then published.
//!   Agent and build failures are results, never retries.
//! - **infrastructure failure** — spec construction, container start/download
//!   or export parsing failed. The run is marked `failed` with a stable kind
//!   and may be retried with bounded backoff.
//! - **cancellation** — an API cancel stops the container and proxy; the
//!   dispatcher downloads whatever terminal artifacts exist but never rewrites
//!   the cancelled row or retries it.
//!
//! Publish failure after a valid export is not a benchmark failure: the run
//! stays `finished` with `exportState=failed`, which recovery/reindex can
//! repair.

use crate::api::catalog::CatalogProvider;
use crate::api::events::{ApiEvent, EventHub, SseTotals};
use crate::config::ArenaConfig;
use crate::db::{run_token_ttl, ArenaRepository, DbError, RunFinish, RunToken};
use crate::docker::{ContainerHandle, DockerError, DockerRuntime};
use crate::export::{ExportReport, LoadedExport};
use crate::publish::{
    publish_export, ExportStateWriter, IndexLock, PublishError, PublishReport, PublishRequest,
};
use crate::queue::{self, FinishedExport, QueueError, RecoveredArtifacts, RecoveryReport};
use crate::s3::ArenaStores;
use crate::tasks::load_task;
use crate::types::{
    AgentStatus, Arena, ExportState, PreviewStatus, ResultTokenUsage, ResultV2, Run, RunSpecFile,
    RunSpecLimits, RunSpecProxy, RunSpecSandbox, RunSpecTask, RunStatus, RUN_SPEC_SCHEMA_VERSION,
};
use async_trait::async_trait;
use futures::StreamExt;
use lmhub_core::pricing::PricingContext;
use lmhub_core::DEFAULT_SYSTEM_PROMPT;
use rust_decimal::prelude::FromPrimitive;
use rust_decimal::Decimal;
use serde_json::json;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;
use time::format_description::well_known::Rfc3339;
use time::OffsetDateTime;
use tokio::task::JoinHandle;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

/// Backoff after each infrastructure-failed attempt. A run gets at most three
/// automatic retries (attempts 1→2→3→4); agent/build failures never consume
/// these.
pub const INFRA_RETRY_BACKOFFS: &[Duration] = &[
    Duration::from_secs(30),
    Duration::from_secs(2 * 60),
    Duration::from_secs(5 * 60),
];

/// Highest attempt number that may be automatically retried. Attempt 4 has
/// exhausted the three backoffs above.
pub const MAX_INFRA_ATTEMPT: u32 = 4;

/// Error kinds that represent retryable infrastructure, not benchmark results.
///
/// Agent/build failure kinds are deliberately absent; they must never be
/// requeued by the startup sweep.
pub const INFRA_RETRY_ERROR_KINDS: &[&str] = &[
    "arena_id",
    "container_missing",
    "container_start",
    "database",
    "docker",
    "docker_unavailable",
    "executor",
    "export_download",
    "export_invalid",
    "mark_finished",
    "run_id",
    "run_state",
    "run_token",
    "spec_build",
    "spec_copy",
    "worker_exit",
    "worker_running",
];

/// How long the dispatcher waits for a stopped worker to write/download its
/// terminal artifacts during shutdown.
pub const SHUTDOWN_JOIN_TIMEOUT: Duration = Duration::from_secs(90);

/// Grace between SIGTERM and SIGKILL when the dispatcher stops a container.
pub const DISPATCHER_STOP_GRACE: Duration = queue::RECOVERY_STOP_GRACE;

/// How often the dispatcher polls an empty queue.
pub const CLAIM_POLL_INTERVAL: Duration = Duration::from_secs(1);

/// Maximum characters of a worker log line forwarded over SSE. Worker stdout is
/// JSONL and a single malformed line must not bloat the hub.
pub const MAX_RUN_LOG_CHARS: usize = 8_192;

/// Spec construction failures. Every variant is an infrastructure failure: the
/// run is never started with a guessed task, model or identity.
#[derive(Debug, thiserror::Error)]
pub enum SpecError {
    #[error("run {run_id} belongs to arena {actual}, expected {expected}")]
    ArenaMismatch {
        run_id: String,
        expected: String,
        actual: String,
    },
    #[error("task {task} version {actual} does not match arena version {expected}")]
    TaskVersionMismatch {
        task: String,
        expected: u32,
        actual: u32,
    },
    #[error("task {task} prompt hash {actual} does not match arena hash {expected}")]
    PromptHashMismatch {
        task: String,
        expected: String,
        actual: String,
    },
    #[error("task {task} prompt does not match the arena benchmark prompt")]
    PromptMismatch { task: String },
    #[error("unknown model {provider}/{model}")]
    UnknownModel { provider: String, model: String },
    #[error("agent uid/gid must not be 0 (refusing to run as root)")]
    ZeroAgentIdentity,
    #[error("run token must not be empty")]
    EmptyToken,
    #[error("task load failed: {0}")]
    Task(#[from] crate::tasks::TaskError),
    #[error("worker spec is invalid: {0}")]
    InvalidSpec(#[from] crate::types::RunSpecError),
    #[error("worker spec serialization failed: {0}")]
    Json(#[from] serde_json::Error),
}

/// Build the worker spec from the persisted arena/run row and the task files.
///
/// The task version and rendered prompt hash are checked against the arena row
/// before any container exists: a task file edited after arena creation is an
/// infrastructure failure, not a different benchmark result.
#[allow(clippy::too_many_arguments)]
pub fn build_run_spec(
    arena: &Arena,
    run: &Run,
    tasks_dir: &Path,
    catalog: &dyn CatalogProvider,
    config: &ArenaConfig,
    token: &str,
) -> Result<RunSpecFile, SpecError> {
    if run.arena_id != arena.id {
        return Err(SpecError::ArenaMismatch {
            run_id: run.id.clone(),
            expected: arena.id.clone(),
            actual: run.arena_id.clone(),
        });
    }
    let task = load_task(tasks_dir, &arena.task_id)?;
    if task.spec.version != arena.task_version {
        return Err(SpecError::TaskVersionMismatch {
            task: arena.task_id.clone(),
            expected: arena.task_version,
            actual: task.spec.version,
        });
    }
    if task.prompt_sha256 != arena.prompt_sha256 {
        return Err(SpecError::PromptHashMismatch {
            task: arena.task_id.clone(),
            expected: arena.prompt_sha256.clone(),
            actual: task.prompt_sha256.clone(),
        });
    }
    if task.prompt != arena.task_prompt {
        return Err(SpecError::PromptMismatch {
            task: arena.task_id.clone(),
        });
    }
    let resolved = catalog
        .resolve(&run.provider_id, &run.model_id)
        .ok_or_else(|| SpecError::UnknownModel {
            provider: run.provider_id.clone(),
            model: run.model_id.clone(),
        })?;
    if config.agent_uid == 0 || config.agent_gid == 0 {
        return Err(SpecError::ZeroAgentIdentity);
    }
    if token.is_empty() {
        return Err(SpecError::EmptyToken);
    }

    // Pricing provenance comes from the catalog. `fetched_at` is genuinely
    // unknown here, so it stays null instead of being invented.
    let pricing = resolved
        .pricing
        .as_ref()
        .map(|pricing| {
            serde_json::to_value(PricingContext {
                pricing: pricing.clone(),
                source: "models.dev".to_string(),
                fetched_at: None,
                snapshot_version: catalog.version().or_else(|| arena.catalog_version.clone()),
            })
        })
        .transpose()?;

    let spec = RunSpecFile {
        schema_version: RUN_SPEC_SCHEMA_VERSION,
        internal_run_id: run.id.clone(),
        export_run_id: run.export_run_id.clone(),
        arena_id: arena.id.clone(),
        provider_id: run.provider_id.clone(),
        model: serde_json::to_value(&resolved.model)?,
        reasoning: run.reasoning.clone(),
        task: RunSpecTask {
            id: task.spec.id.clone(),
            version: task.spec.version,
            system_prompt: DEFAULT_SYSTEM_PROMPT.to_string(),
            prompt: task.prompt.clone(),
            prompt_sha256: task.prompt_sha256.clone(),
            dependencies: task.spec.dependencies.clone(),
            dev_dependencies: task.spec.dev_dependencies.clone(),
            source_max_bytes: Some(task.spec.source_max_bytes),
        },
        proxy: RunSpecProxy {
            socket: config.llm_socket.to_string_lossy().into_owned(),
            token: token.to_string(),
        },
        limits: RunSpecLimits {
            max_turns: 30,
            max_output_tokens: u64::from(run.max_output_tokens),
            max_history_tokens: None,
            tool_result_max_bytes: 8_192,
            run_deadline_secs: config.run_timeout_secs,
            command_timeout_secs: 90,
            build_timeout_secs: config.build_timeout_secs,
            screenshot_timeout_secs: 120,
            work_max_bytes: config.work_max_bytes,
        },
        sandbox: RunSpecSandbox {
            allowed_commands: vec![
                "node".to_string(),
                "pnpm".to_string(),
                "python3".to_string(),
                "git".to_string(),
            ],
            read_file_max_bytes: 48_000,
            write_file_max_bytes: 1_000_000,
            walk_max_depth: 12,
            walk_max_entries: 10_000,
        },
        pricing,
        agent_uid: config.agent_uid,
        agent_gid: config.agent_gid,
    };
    spec.validate()?;
    Ok(spec)
}

/// Serialize and re-validate a spec immediately before it reaches Docker.
pub fn serialize_run_spec(spec: &RunSpecFile) -> Result<Vec<u8>, SpecError> {
    spec.validate()?;
    Ok(serde_json::to_vec(spec)?)
}

/// Errors raised by an executor abstraction. Infrastructure only; benchmark
/// failures are represented by a valid export.
#[derive(Debug, thiserror::Error)]
pub enum DispatchError {
    #[error("queue error: {0}")]
    Queue(#[from] QueueError),
    #[error("docker error: {0}")]
    Docker(#[from] DockerError),
    #[error("executor error: {0}")]
    Executor(String),
}

/// How `wait` ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WaitOutcome {
    /// Container exited (code is inspected by `finish`).
    Exited,
    /// The configured run deadline elapsed; the executor sent SIGTERM.
    TimedOut,
    /// Shutdown was requested; the executor sent SIGTERM.
    Shutdown,
}

/// Container lifecycle seam. Production uses Docker; tests use a fake that
/// writes a fixture export.
#[async_trait]
pub trait RunExecutor: Send + Sync {
    /// Create/start the container and copy the spec. On success the run row is
    /// `running` with its container identity recorded.
    async fn launch(&self, run: &Run, spec_bytes: &[u8]) -> Result<ContainerHandle, DispatchError>;

    /// Follow logs and wait for exit, timeout or shutdown.
    async fn wait(
        &self,
        handle: &ContainerHandle,
        timeout: Duration,
        shutdown: &CancellationToken,
        log: &(dyn Fn(String) + Send + Sync),
    ) -> Result<WaitOutcome, DispatchError>;

    /// Download the export tree (and remove the container) without deciding the
    /// benchmark outcome.
    async fn finish(&self, run: &Run, export_root: &Path) -> Result<FinishedExport, DispatchError>;
}

/// Everything needed to publish one already-finished export.
pub struct PublishJob<'a> {
    pub report: &'a ExportReport,
    pub run: &'a Run,
    pub arena: &'a Arena,
    pub result: &'a ResultV2,
    pub preview_manifest: Option<&'a crate::types::PreviewManifest>,
    pub preview_max_bytes: u64,
}

/// Publication seam. Production writes to the three buckets and the index.
#[async_trait]
pub trait ExportPublisher: Send + Sync {
    async fn publish(&self, job: PublishJob<'_>) -> Result<PublishReport, PublishError>;
}

/// Startup recovery seam. Production scans Docker + Postgres.
#[async_trait]
pub trait RecoveryDriver: Send + Sync {
    async fn recover(&self, export_root: &Path) -> Result<RecoveryReport, QueueError>;
}

/// Repository surface the dispatcher needs. Production delegates to
/// [`ArenaRepository`]; tests use a deterministic in-memory implementation.
#[async_trait]
pub trait DispatcherRepository: Send + Sync {
    async fn claim_run(&self) -> Result<Option<Run>, DbError>;
    async fn release_claim(&self, run_id: Uuid) -> Result<Run, DbError>;
    async fn failed_runs_for_retry(
        &self,
        max_attempt: u32,
        error_kinds: &[String],
    ) -> Result<Vec<Run>, DbError>;
    async fn get_arena(&self, arena_id: Uuid) -> Result<Arena, DbError>;
    async fn get_run(&self, run_id: Uuid) -> Result<Run, DbError>;
    async fn runs_for_arena(&self, arena_id: Uuid) -> Result<Vec<Run>, DbError>;
    async fn create_run_token(&self, run_id: Uuid, ttl: Duration) -> Result<RunToken, DbError>;
    async fn mark_running(
        &self,
        run_id: Uuid,
        container_id: &str,
        volume_name: &str,
    ) -> Result<Run, DbError>;
    async fn mark_finished(&self, run_id: Uuid, finish: RunFinish) -> Result<Run, DbError>;
    async fn mark_failed(&self, run_id: Uuid, kind: &str, message: &str) -> Result<Run, DbError>;
    async fn retry_run(&self, run_id: Uuid) -> Result<Run, DbError>;
    async fn set_export_state(&self, run_id: Uuid, state: ExportState) -> Result<Run, DbError>;
}

#[async_trait]
impl DispatcherRepository for ArenaRepository {
    async fn claim_run(&self) -> Result<Option<Run>, DbError> {
        ArenaRepository::claim_run(self).await
    }

    async fn release_claim(&self, run_id: Uuid) -> Result<Run, DbError> {
        ArenaRepository::release_claim(self, run_id).await
    }

    async fn failed_runs_for_retry(
        &self,
        max_attempt: u32,
        error_kinds: &[String],
    ) -> Result<Vec<Run>, DbError> {
        ArenaRepository::retryable_failed_runs(self, max_attempt, error_kinds).await
    }

    async fn get_arena(&self, arena_id: Uuid) -> Result<Arena, DbError> {
        ArenaRepository::get_arena(self, arena_id).await
    }

    async fn get_run(&self, run_id: Uuid) -> Result<Run, DbError> {
        ArenaRepository::get_run(self, run_id).await
    }

    async fn runs_for_arena(&self, arena_id: Uuid) -> Result<Vec<Run>, DbError> {
        ArenaRepository::runs_for_arena(self, arena_id).await
    }

    async fn create_run_token(&self, run_id: Uuid, ttl: Duration) -> Result<RunToken, DbError> {
        ArenaRepository::create_run_token(self, run_id, ttl).await
    }

    async fn mark_running(
        &self,
        run_id: Uuid,
        container_id: &str,
        volume_name: &str,
    ) -> Result<Run, DbError> {
        ArenaRepository::mark_running(
            self,
            run_id,
            crate::db::RunContainerRef {
                container_id,
                volume_name,
            },
        )
        .await
    }

    async fn mark_finished(&self, run_id: Uuid, finish: RunFinish) -> Result<Run, DbError> {
        ArenaRepository::mark_finished(self, run_id, finish).await
    }

    async fn mark_failed(&self, run_id: Uuid, kind: &str, message: &str) -> Result<Run, DbError> {
        ArenaRepository::mark_failed(self, run_id, kind, message).await
    }

    async fn retry_run(&self, run_id: Uuid) -> Result<Run, DbError> {
        ArenaRepository::retry_run(self, run_id).await
    }

    async fn set_export_state(&self, run_id: Uuid, state: ExportState) -> Result<Run, DbError> {
        ArenaRepository::set_export_state(self, run_id, state).await
    }
}

/// Production executor backed by Docker and the queue module.
pub struct DockerRunExecutor {
    repo: Arc<ArenaRepository>,
    docker: DockerRuntime,
}

impl DockerRunExecutor {
    pub fn new(repo: Arc<ArenaRepository>, docker: DockerRuntime) -> Self {
        Self { repo, docker }
    }
}

#[async_trait]
impl RunExecutor for DockerRunExecutor {
    async fn launch(&self, run: &Run, spec_bytes: &[u8]) -> Result<ContainerHandle, DispatchError> {
        Ok(queue::launch_claimed(&self.repo, &self.docker, run, spec_bytes).await?)
    }

    async fn wait(
        &self,
        handle: &ContainerHandle,
        timeout: Duration,
        shutdown: &CancellationToken,
        log: &(dyn Fn(String) + Send + Sync),
    ) -> Result<WaitOutcome, DispatchError> {
        let started = Instant::now();
        let mut ticker = tokio::time::interval(Duration::from_secs(1));
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        let mut stream = self.docker.logs(handle, true);
        let mut stream_open = true;

        loop {
            tokio::select! {
                _ = shutdown.cancelled() => {
                    if let Err(error) = self.docker.stop(handle, DISPATCHER_STOP_GRACE).await {
                        tracing::warn!(
                            run_id = %handle.run_id,
                            %error,
                            "could not stop the worker after shutdown; leaving it for recovery"
                        );
                    }
                    return Ok(WaitOutcome::Shutdown);
                }
                _ = ticker.tick() => {
                    if started.elapsed() >= timeout {
                        tracing::warn!(
                            run_id = %handle.run_id,
                            timeout_secs = timeout.as_secs(),
                            "worker exceeded the backend run timeout; sending SIGTERM"
                        );
                        if let Err(error) = self.docker.stop(handle, DISPATCHER_STOP_GRACE).await {
                            tracing::warn!(
                                run_id = %handle.run_id,
                                %error,
                                "could not stop the timed-out worker; finish/recovery will decide"
                            );
                        }
                        return Ok(WaitOutcome::TimedOut);
                    }
                    match self.docker.inspect(handle).await {
                        Ok(info) if !info.running => return Ok(WaitOutcome::Exited),
                        Ok(_) => {}
                        Err(DockerError::ContainerNotFound(_)) => return Ok(WaitOutcome::Exited),
                        Err(error) => return Err(error.into()),
                    }
                }
                item = stream.next(), if stream_open => {
                    match item {
                        Some(Ok(chunk)) => log(chunk),
                        Some(Err(error)) => {
                            tracing::warn!(
                                run_id = %handle.run_id,
                                %error,
                                "worker log stream failed; continuing to poll the container"
                            );
                            stream_open = false;
                        }
                        None => stream_open = false,
                    }
                }
            }
        }
    }

    async fn finish(&self, run: &Run, export_root: &Path) -> Result<FinishedExport, DispatchError> {
        Ok(queue::finish_claimed_export(&self.repo, &self.docker, run, export_root).await?)
    }
}

/// Production publisher over the three arena stores.
pub struct ArenaPublisher {
    stores: ArenaStores,
    locker: Arc<dyn IndexLock>,
    writer: Arc<dyn ExportStateWriter>,
}

impl ArenaPublisher {
    pub fn new(
        stores: ArenaStores,
        locker: Arc<dyn IndexLock>,
        writer: Arc<dyn ExportStateWriter>,
    ) -> Self {
        Self {
            stores,
            locker,
            writer,
        }
    }
}

#[async_trait]
impl ExportPublisher for ArenaPublisher {
    async fn publish(&self, job: PublishJob<'_>) -> Result<PublishReport, PublishError> {
        publish_export(&PublishRequest {
            stores: &self.stores,
            report: job.report,
            run: job.run,
            arena: job.arena,
            result: job.result,
            preview_manifest: job.preview_manifest,
            preview_max_bytes: job.preview_max_bytes,
            locker: self.locker.as_ref(),
            repo: Some(self.writer.as_ref()),
        })
        .await
    }
}

/// Production recovery driver.
pub struct DockerRecovery {
    repo: ArenaRepository,
    docker: DockerRuntime,
}

impl DockerRecovery {
    pub fn new(repo: ArenaRepository, docker: DockerRuntime) -> Self {
        Self { repo, docker }
    }
}

#[async_trait]
impl RecoveryDriver for DockerRecovery {
    async fn recover(&self, export_root: &Path) -> Result<RecoveryReport, QueueError> {
        queue::recover(&self.repo, &self.docker, export_root).await
    }
}

/// One claimed run's terminal outcome.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RunExecution {
    /// Valid export published (or publish failed after the run was finished).
    Finished { published: bool },
    /// The run was cancelled while in flight; no benchmark result is published.
    Cancelled,
}

/// Infrastructure failure details before retry classification.
#[derive(Debug, Clone)]
struct DispatchFailure {
    kind: &'static str,
    message: String,
}

impl DispatchFailure {
    fn new(kind: &'static str, message: impl Into<String>) -> Self {
        let message = lmhub_core::redact::scrub(&message.into());
        Self {
            kind,
            message: message.chars().take(4_000).collect(),
        }
    }

    fn queue(error: &QueueError) -> Self {
        let kind = match error {
            QueueError::Db(_) => "database",
            QueueError::Docker(_) => "docker",
            QueueError::NotStarting(_) => "run_state",
            QueueError::MissingContainer(_) => "container_missing",
            QueueError::InvalidRunId(_) => "run_id",
            QueueError::WorkerExit(_) => "worker_exit",
            QueueError::WorkerStillRunning(_) => "worker_running",
        };
        Self::new(kind, error.to_string())
    }
}

impl std::fmt::Display for DispatchFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.kind, self.message)
    }
}

impl From<DbError> for DispatchFailure {
    fn from(error: DbError) -> Self {
        Self::new("database", error.to_string())
    }
}

impl From<SpecError> for DispatchFailure {
    fn from(error: SpecError) -> Self {
        Self::new("spec_build", error.to_string())
    }
}

impl From<DispatchError> for DispatchFailure {
    fn from(error: DispatchError) -> Self {
        match error {
            DispatchError::Queue(error) => Self::queue(&error),
            DispatchError::Docker(error) => Self::new("docker", error.to_string()),
            DispatchError::Executor(message) => Self::new("executor", message),
        }
    }
}

/// The dispatcher runtime.
pub struct Dispatcher {
    repo: Arc<dyn DispatcherRepository>,
    executor: Arc<dyn RunExecutor>,
    publisher: Arc<dyn ExportPublisher>,
    recovery: Arc<dyn RecoveryDriver>,
    catalog: Arc<dyn CatalogProvider>,
    config: Arc<ArenaConfig>,
    tasks_dir: PathBuf,
    events: EventHub,
    export_root: PathBuf,
    retry_backoffs: Vec<Duration>,
    claim_poll_interval: Duration,
}

impl Dispatcher {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        repo: Arc<dyn DispatcherRepository>,
        executor: Arc<dyn RunExecutor>,
        publisher: Arc<dyn ExportPublisher>,
        recovery: Arc<dyn RecoveryDriver>,
        catalog: Arc<dyn CatalogProvider>,
        config: Arc<ArenaConfig>,
        tasks_dir: PathBuf,
        events: EventHub,
        export_root: PathBuf,
    ) -> Self {
        Self {
            repo,
            executor,
            publisher,
            recovery,
            catalog,
            config,
            tasks_dir,
            events,
            export_root,
            retry_backoffs: INFRA_RETRY_BACKOFFS.to_vec(),
            claim_poll_interval: CLAIM_POLL_INTERVAL,
        }
    }

    /// Test seam: shorten the retry backoff so retry tests do not sleep.
    #[doc(hidden)]
    pub fn with_retry_backoffs(mut self, backoffs: Vec<Duration>) -> Self {
        self.retry_backoffs = backoffs;
        self
    }

    /// Test seam: shorten the empty-queue poll interval.
    #[doc(hidden)]
    pub fn with_claim_poll_interval(mut self, interval: Duration) -> Self {
        self.claim_poll_interval = interval;
        self
    }

    /// Run startup recovery, then `max_concurrent_runs` claim loops until
    /// `shutdown` is cancelled. Every worker stops claiming immediately and
    /// gives an in-flight container a bounded chance to write its artifacts.
    pub async fn run(self: Arc<Self>, shutdown: CancellationToken) {
        let mut tasks = Vec::new();
        if !shutdown.is_cancelled() {
            tasks = Arc::clone(&self).recover_startup(&shutdown).await;
            self.requeue_failed_after_restart(&shutdown).await;
        }
        for index in 0..self.config.max_concurrent_runs {
            let dispatcher = Arc::clone(&self);
            let token = shutdown.clone();
            tasks.push(tokio::spawn(async move {
                dispatcher.worker_loop(index, token).await;
            }));
        }

        shutdown.cancelled().await;
        shutdown.cancel();
        for (index, task) in tasks.into_iter().enumerate() {
            match tokio::time::timeout(SHUTDOWN_JOIN_TIMEOUT, task).await {
                Ok(Ok(())) => {}
                Ok(Err(error)) => {
                    tracing::error!(worker = index, %error, "dispatcher worker task failed");
                }
                Err(_) => {
                    tracing::warn!(
                        worker = index,
                        timeout_secs = SHUTDOWN_JOIN_TIMEOUT.as_secs(),
                        "dispatcher worker did not stop in time; container recovery will adopt it"
                    );
                }
            }
        }
        tracing::info!("arena dispatcher stopped");
    }

    async fn worker_loop(self: Arc<Self>, worker: usize, shutdown: CancellationToken) {
        tracing::info!(worker, "arena dispatcher worker started");
        loop {
            if shutdown.is_cancelled() {
                break;
            }
            match self.repo.claim_run().await {
                Ok(Some(run)) => {
                    if shutdown.is_cancelled() {
                        // The claim won the race with shutdown. Release it so a
                        // fresh process can execute it; never launch a container
                        // after the service has begun draining.
                        match parse_run_id(&run.id) {
                            Ok(run_id) => match self.repo.release_claim(run_id).await {
                                Ok(released) => {
                                    tracing::info!(
                                        worker,
                                        run_id = %released.id,
                                        "released a claim that raced with shutdown"
                                    );
                                    self.emit_run_updated(&released);
                                }
                                Err(error) => tracing::warn!(
                                    worker,
                                    run_id = %run.id,
                                    %error,
                                    "could not release a shutdown-raced claim"
                                ),
                            },
                            Err(error) => tracing::warn!(
                                worker,
                                run_id = %run.id,
                                %error,
                                "could not release a claim with an invalid id"
                            ),
                        }
                        break;
                    }
                    tracing::info!(
                        worker,
                        run_id = %run.id,
                        arena_id = %run.arena_id,
                        attempt = run.attempt,
                        "claimed queued run"
                    );
                    self.emit_run_updated(&run);
                    self.execute_claimed(run, &shutdown).await;
                }
                Ok(None) => {
                    tokio::select! {
                        _ = shutdown.cancelled() => break,
                        _ = tokio::time::sleep(self.claim_poll_interval) => {}
                    }
                }
                Err(error) => {
                    tracing::warn!(worker, %error, "could not claim a queued run");
                    tokio::select! {
                        _ = shutdown.cancelled() => break,
                        _ = tokio::time::sleep(self.claim_poll_interval) => {}
                    }
                }
            }
        }
        tracing::info!(worker, "arena dispatcher worker stopped claiming");
    }

    /// Execute one claimed run and apply the retry policy on infrastructure
    /// failures. Agent/build failures arrive here as a valid export and are
    /// therefore never retried.
    async fn execute_claimed(&self, claimed: Run, shutdown: &CancellationToken) {
        match self.execute_run(&claimed, shutdown).await {
            Ok(RunExecution::Finished { published }) => {
                tracing::info!(
                    run_id = %claimed.id,
                    arena_id = %claimed.arena_id,
                    published,
                    "run finished"
                );
            }
            Ok(RunExecution::Cancelled) => {
                tracing::info!(
                    run_id = %claimed.id,
                    arena_id = %claimed.arena_id,
                    "run was cancelled while in flight"
                );
            }
            Err(failure) => {
                self.handle_infrastructure_failure(&claimed, failure, shutdown)
                    .await;
            }
        }
    }

    async fn execute_run(
        &self,
        claimed: &Run,
        shutdown: &CancellationToken,
    ) -> Result<RunExecution, DispatchFailure> {
        let run_id = parse_run_id(&claimed.id)?;
        let arena_id = parse_arena_id(&claimed.arena_id)?;
        let arena = self.repo.get_arena(arena_id).await?;
        let ttl = run_token_ttl(Duration::from_secs(self.config.run_timeout_secs));
        let token = self.repo.create_run_token(run_id, ttl).await?;
        let spec = build_run_spec(
            &arena,
            claimed,
            &self.tasks_dir,
            self.catalog.as_ref(),
            &self.config,
            &token.token,
        )?;
        let spec_bytes = serialize_run_spec(&spec)?;

        let handle = self
            .executor
            .launch(claimed, &spec_bytes)
            .await
            .map_err(DispatchFailure::from)?;

        // `queue::launch_claimed` records the container identity. A fake/test
        // executor may not, so reconcile a still-starting row exactly once.
        let running = self.repo.get_run(run_id).await?;
        let running = if running.status == RunStatus::Starting {
            let volume = handle.volume_name.clone().unwrap_or_default();
            self.repo
                .mark_running(run_id, &handle.container_id, &volume)
                .await?
        } else {
            running
        };
        self.emit_run_updated(&running);

        let log = |chunk: String| self.emit_log(&running, &chunk);
        let wait = self
            .executor
            .wait(
                &handle,
                Duration::from_secs(self.config.run_timeout_secs),
                shutdown,
                &log,
            )
            .await;
        let wait = match wait {
            Ok(outcome) => outcome,
            Err(error) => {
                if let Ok(current) = self.repo.get_run(run_id).await {
                    if current.status == RunStatus::Cancelled {
                        self.emit_run_finished(&current);
                        return Ok(RunExecution::Cancelled);
                    }
                }
                return Err(error.into());
            }
        };
        tracing::debug!(
            run_id = %claimed.id,
            ?wait,
            "worker wait completed"
        );

        // A cancel race must win over normal terminalization: the API already
        // wrote the cancelled state and revoked the run token.
        let current = self.repo.get_run(run_id).await?;
        if current.status == RunStatus::Cancelled {
            let _ = self.executor.finish(&current, &self.export_root).await;
            self.emit_run_finished(&current);
            return Ok(RunExecution::Cancelled);
        }

        let finished_export = match self.executor.finish(&current, &self.export_root).await {
            Ok(finished) => finished,
            Err(error) => {
                let current = self.repo.get_run(run_id).await?;
                if current.status == RunStatus::Cancelled {
                    self.emit_run_finished(&current);
                    return Ok(RunExecution::Cancelled);
                }
                return Err(DispatchFailure::from(error));
            }
        };

        let loaded = load_export_dir(&finished_export.path)?;
        let current = self.repo.get_run(run_id).await?;
        if current.status == RunStatus::Cancelled {
            let _ = finished_export;
            self.emit_run_finished(&current);
            return Ok(RunExecution::Cancelled);
        }
        if loaded.report.result.run_id != current.export_run_id {
            return Err(DispatchFailure::new(
                "export_invalid",
                format!(
                    "result runId {:?} does not match run {:?}",
                    loaded.report.result.run_id, current.export_run_id
                ),
            ));
        }
        validate_result_identity(&loaded.report.result, &current, &arena)?;
        let preview_present = loaded.preview_manifest.is_some();
        require_preview_marker(&loaded.report.result, preview_present)?;

        let finish = run_finish_from_result(&loaded.report.result, preview_present)?;
        let finished = match self.repo.mark_finished(run_id, finish).await {
            Ok(run) => run,
            Err(DbError::InvalidTransition { .. }) => {
                let current = self.repo.get_run(run_id).await?;
                if current.status == RunStatus::Cancelled {
                    self.emit_run_finished(&current);
                    return Ok(RunExecution::Cancelled);
                }
                return Err(DispatchFailure::new(
                    "mark_finished",
                    format!("run {} could not be marked finished", current.id),
                ));
            }
            Err(error) => return Err(error.into()),
        };
        self.emit_run_finished(&finished);
        self.emit_arena_updated(arena_id).await;

        match self
            .publisher
            .publish(PublishJob {
                report: &loaded.report,
                run: &finished,
                arena: &arena,
                result: &loaded.report.result,
                preview_manifest: loaded.preview_manifest.as_ref(),
                preview_max_bytes: self.config.preview_max_bytes,
            })
            .await
        {
            Ok(report) => {
                tracing::info!(
                    run_id = %finished.id,
                    export_run_id = %finished.export_run_id,
                    index_runs = report.index_runs,
                    "worker export published"
                );
                self.emit_arena_updated(arena_id).await;
                Ok(RunExecution::Finished { published: true })
            }
            Err(error) => {
                tracing::error!(
                    run_id = %finished.id,
                    export_run_id = %finished.export_run_id,
                    %error,
                    "run finished but publication failed; exportState=failed for recovery/reindex"
                );
                if let Err(state_error) = self
                    .repo
                    .set_export_state(run_id, ExportState::Failed)
                    .await
                {
                    tracing::warn!(
                        run_id = %finished.id,
                        %state_error,
                        "could not record failed export state"
                    );
                }
                self.emit_arena_updated(arena_id).await;
                Ok(RunExecution::Finished { published: false })
            }
        }
    }

    async fn handle_infrastructure_failure(
        &self,
        claimed: &Run,
        failure: DispatchFailure,
        shutdown: &CancellationToken,
    ) {
        let Ok(run_id) = Uuid::parse_str(&claimed.id) else {
            tracing::error!(run_id = %claimed.id, "infrastructure failure for an invalid run id");
            return;
        };
        let current = match self.repo.get_run(run_id).await {
            Ok(run) => run,
            Err(error) => {
                tracing::error!(run_id = %claimed.id, %error, "could not re-read a failed run");
                return;
            }
        };
        if current.status == RunStatus::Cancelled || current.status == RunStatus::Finished {
            return;
        }
        tracing::warn!(
            run_id = %current.id,
            arena_id = %current.arena_id,
            kind = failure.kind,
            error = %failure.message,
            attempt = current.attempt,
            "infrastructure failure; marking the run failed"
        );
        let failed = match self
            .repo
            .mark_failed(run_id, failure.kind, &failure.message)
            .await
        {
            Ok(run) => run,
            Err(DbError::InvalidTransition { .. }) => match self.repo.get_run(run_id).await {
                Ok(run) => run,
                Err(error) => {
                    tracing::error!(%run_id, %error, "could not read the failed run");
                    return;
                }
            },
            Err(error) => {
                tracing::error!(%run_id, %error, "could not mark the run failed");
                return;
            }
        };
        self.emit_run_finished(&failed);
        if let Ok(arena_id) = Uuid::parse_str(&failed.arena_id) {
            self.emit_arena_updated(arena_id).await;
        }

        let Some(delay) = self.retry_delay(failed.attempt) else {
            tracing::error!(
                run_id = %failed.id,
                attempt = failed.attempt,
                "infrastructure retries exhausted"
            );
            return;
        };
        if self.sleep_or_shutdown(delay, shutdown).await {
            tracing::warn!(
                run_id = %failed.id,
                delay_secs = delay.as_secs(),
                "shutdown during infrastructure backoff; not retrying"
            );
            return;
        }
        // A cancel can land during the backoff. Never `retry_run` a cancelled
        // arena: the SQL method intentionally reopens terminal arenas for an
        // explicit admin retry, which is not what an automatic retry means.
        let arena_id = match Uuid::parse_str(&failed.arena_id) {
            Ok(arena_id) => arena_id,
            Err(_) => {
                tracing::error!(run_id = %failed.id, "failed run has an invalid arena id");
                return;
            }
        };
        match self.repo.get_arena(arena_id).await {
            Ok(arena) if arena.status == crate::types::ArenaStatus::Cancelled => {
                tracing::warn!(
                    run_id = %failed.id,
                    %arena_id,
                    "arena was cancelled during infrastructure backoff; not retrying"
                );
                return;
            }
            Ok(_) => {}
            Err(error) => {
                tracing::error!(%arena_id, %error, "could not re-read the arena before retry");
                return;
            }
        }
        match self.repo.get_run(run_id).await {
            Ok(current) if current.status == RunStatus::Failed => {}
            Ok(current) => {
                tracing::warn!(
                    run_id = %failed.id,
                    status = current.status.as_str(),
                    "run changed state during infrastructure backoff; not retrying"
                );
                return;
            }
            Err(error) => {
                tracing::error!(%run_id, %error, "could not re-read the run before retry");
                return;
            }
        }
        match self.repo.retry_run(run_id).await {
            Ok(retried) => {
                tracing::warn!(
                    run_id = %failed.id,
                    new_run_id = %retried.id,
                    attempt = retried.attempt,
                    delay_secs = delay.as_secs(),
                    "retrying run after infrastructure failure"
                );
                self.emit_run_updated(&retried);
                self.emit_arena_updated(Uuid::parse_str(&retried.arena_id).unwrap_or(Uuid::nil()))
                    .await;
            }
            Err(error) => {
                tracing::error!(
                    run_id = %failed.id,
                    %error,
                    "could not queue an infrastructure retry"
                );
            }
        }
    }

    fn retry_delay(&self, attempt: u32) -> Option<Duration> {
        let index = usize::try_from(attempt.checked_sub(1)?).ok()?;
        self.retry_backoffs.get(index).copied()
    }

    /// Sleep, returning `true` when shutdown wins.
    async fn sleep_or_shutdown(&self, delay: Duration, shutdown: &CancellationToken) -> bool {
        tokio::select! {
            _ = shutdown.cancelled() => true,
            _ = tokio::time::sleep(delay) => false,
        }
    }

    async fn recover_startup(self: Arc<Self>, shutdown: &CancellationToken) -> Vec<JoinHandle<()>> {
        let report = match self.recovery.recover(&self.export_root).await {
            Ok(report) => report,
            Err(error) => {
                tracing::error!(%error, "startup queue recovery failed; claiming will continue");
                return Vec::new();
            }
        };
        tracing::info!(
            adopted = report.adopted.len(),
            recovered = report.recovered.len(),
            failed = report.failed.len(),
            errors = report.errors.len(),
            removed_containers = report.removed_containers.len(),
            removed_volumes = report.removed_volumes.len(),
            "startup recovery complete"
        );
        for run_id in &report.failed {
            tracing::warn!(run_id = %run_id, "recovery marked a run failed (no container/volume)");
        }
        for issue in &report.errors {
            tracing::warn!(
                run_id = %issue.run_id,
                permanent = issue.permanent,
                error = %issue.message,
                "recovery artifact issue"
            );
        }

        let mut tasks = Vec::new();
        for handle in report.adopted {
            let run_id = match Uuid::parse_str(&handle.run_id) {
                Ok(run_id) => run_id,
                Err(_) => continue,
            };
            let run = match self.repo.get_run(run_id).await {
                Ok(run) => run,
                Err(error) => {
                    tracing::warn!(run_id = %handle.run_id, %error, "cannot adopt a missing run");
                    continue;
                }
            };
            if run.status != RunStatus::Running && run.status != RunStatus::Starting {
                tracing::warn!(
                    run_id = %run.id,
                    status = run.status.as_str(),
                    "ignoring an adopted container for a terminal run"
                );
                continue;
            }
            let dispatcher = Arc::clone(&self);
            let token = shutdown.clone();
            tasks.push(tokio::spawn(async move {
                let log = |chunk: String| dispatcher.emit_log(&run, &chunk);
                let wait = dispatcher
                    .executor
                    .wait(
                        &handle,
                        Duration::from_secs(dispatcher.config.run_timeout_secs),
                        &token,
                        &log,
                    )
                    .await;
                match wait {
                    Ok(outcome) => {
                        tracing::info!(
                            run_id = %run.id,
                            ?outcome,
                            "adopted worker finished waiting"
                        );
                        if let Err(error) = dispatcher.complete_adopted(run.clone(), outcome).await
                        {
                            tracing::warn!(
                                run_id = %run.id,
                                %error,
                                "adopted run completion failed; entering infrastructure retry"
                            );
                            dispatcher
                                .handle_infrastructure_failure(&run, error, &token)
                                .await;
                        }
                    }
                    Err(error) => {
                        let failure = DispatchFailure::from(error);
                        tracing::warn!(
                            run_id = %run.id,
                            %failure,
                            "adopted worker wait failed; entering infrastructure retry"
                        );
                        dispatcher
                            .handle_infrastructure_failure(&run, failure, &token)
                            .await;
                    }
                }
            }));
        }

        for artifact in report.recovered {
            if shutdown.is_cancelled() {
                break;
            }
            let run_id = Uuid::parse_str(&artifact.run_id).ok();
            if let Err(error) = self.recover_artifact(artifact).await {
                tracing::warn!(%error, "could not finish a recovered artifact");
                if let Some(run_id) = run_id {
                    if let Ok(run) = self.repo.get_run(run_id).await {
                        if matches!(run.status, RunStatus::Starting | RunStatus::Running) {
                            self.handle_infrastructure_failure(&run, error, shutdown)
                                .await;
                        }
                    }
                }
            }
        }
        self.recover_local_exports(shutdown).await;
        tasks
    }

    /// Resume automatic infrastructure retries after a process restart.
    ///
    /// The in-memory backoff loop cannot survive a crash/shutdown, so a failed
    /// run with attempts remaining would otherwise stay failed forever. The
    /// repository filters agent/build error kinds out and excludes cancelled
    /// arenas; we still re-read each run before requeueing.
    async fn requeue_failed_after_restart(&self, shutdown: &CancellationToken) {
        let kinds: Vec<String> = INFRA_RETRY_ERROR_KINDS
            .iter()
            .map(|kind| (*kind).to_string())
            .collect();
        let runs = match self
            .repo
            .failed_runs_for_retry(MAX_INFRA_ATTEMPT, &kinds)
            .await
        {
            Ok(runs) => runs,
            Err(error) => {
                tracing::error!(%error, "could not scan failed runs for restart retries");
                return;
            }
        };
        for run in runs {
            if shutdown.is_cancelled() {
                return;
            }
            let run_id = match Uuid::parse_str(&run.id) {
                Ok(run_id) => run_id,
                Err(_) => continue,
            };
            let current = match self.repo.get_run(run_id).await {
                Ok(current) => current,
                Err(_) => continue,
            };
            if current.status != RunStatus::Failed {
                continue;
            }
            if let Ok(arena_id) = Uuid::parse_str(&current.arena_id) {
                if let Ok(arena) = self.repo.get_arena(arena_id).await {
                    if arena.status == crate::types::ArenaStatus::Cancelled {
                        continue;
                    }
                }
            }
            match self.repo.retry_run(run_id).await {
                Ok(retried) => {
                    tracing::warn!(
                        run_id = %current.id,
                        new_run_id = %retried.id,
                        attempt = retried.attempt,
                        error_kind = current.error_kind.as_deref().unwrap_or("unknown"),
                        "requeued an infrastructure failure after restart"
                    );
                    self.emit_run_updated(&retried);
                    if let Ok(arena_id) = Uuid::parse_str(&retried.arena_id) {
                        self.emit_arena_updated(arena_id).await;
                    }
                }
                Err(error) => {
                    tracing::warn!(
                        run_id = %current.id,
                        %error,
                        "could not requeue an infrastructure failure after restart"
                    );
                }
            }
        }
    }

    /// Repair finished runs whose export is already on disk but whose upload
    /// failed. `queue::recover` only sees Docker/volume sources; the local
    /// `{run_id}-export` tree is the durable fallback for publish failures.
    async fn recover_local_exports(&self, shutdown: &CancellationToken) {
        let entries = match std::fs::read_dir(&self.export_root) {
            Ok(entries) => entries,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return,
            Err(error) => {
                tracing::warn!(%error, "could not scan the local export directory");
                return;
            }
        };
        for entry in entries.flatten() {
            if shutdown.is_cancelled() {
                return;
            }
            let Ok(file_type) = entry.file_type() else {
                continue;
            };
            if !file_type.is_dir() {
                continue;
            }
            let name = entry.file_name();
            let Some(name) = name.to_str() else {
                continue;
            };
            let Some(run_id) = name.strip_suffix("-export") else {
                continue;
            };
            let Ok(run_id) = Uuid::parse_str(run_id) else {
                continue;
            };
            let run = match self.repo.get_run(run_id).await {
                Ok(run) => run,
                Err(_) => continue,
            };
            if run.status != RunStatus::Finished
                || matches!(
                    run.export_state,
                    ExportState::Uploaded | ExportState::Indexed
                )
            {
                continue;
            }
            tracing::warn!(
                run_id = %run.id,
                path = %entry.path().display(),
                "republishing a finished run from its local export"
            );
            let artifact = RecoveredArtifacts {
                run_id: run.id.clone(),
                arena_id: run.arena_id.clone(),
                path: entry.path(),
                from_volume: false,
            };
            if let Err(error) = self.recover_artifact(artifact).await {
                tracing::warn!(%error, run_id = %run.id, "local export repair failed");
            }
        }
    }

    async fn complete_adopted(&self, run: Run, wait: WaitOutcome) -> Result<(), DispatchFailure> {
        let run_id = parse_run_id(&run.id)?;
        let current = self.repo.get_run(run_id).await?;
        if current.status == RunStatus::Cancelled {
            let _ = self.executor.finish(&current, &self.export_root).await;
            self.emit_run_finished(&current);
            return Ok(());
        }
        let finished_export = self
            .executor
            .finish(&current, &self.export_root)
            .await
            .map_err(DispatchFailure::from)?;
        if wait == WaitOutcome::Shutdown {
            tracing::warn!(run_id = %run.id, "adopted run stopped by shutdown");
        }
        let loaded = load_export_dir(&finished_export.path)?;
        self.finish_loaded(&current, loaded).await?;
        Ok(())
    }

    async fn recover_artifact(&self, artifact: RecoveredArtifacts) -> Result<(), DispatchFailure> {
        let run_id = Uuid::parse_str(&artifact.run_id)
            .map_err(|_| DispatchFailure::new("run_id", "recovered run id is not a UUID"))?;
        let run = self.repo.get_run(run_id).await?;
        if run.status == RunStatus::Cancelled || run.status == RunStatus::Failed {
            tracing::warn!(
                run_id = %run.id,
                status = run.status.as_str(),
                path = %artifact.path.display(),
                "recovered artifacts for a terminal run are left for diagnostics/reindex"
            );
            return Ok(());
        }
        let loaded = load_export_dir(&artifact.path)?;
        if loaded.report.result.run_id != run.export_run_id {
            return Err(DispatchFailure::new(
                "export_invalid",
                format!(
                    "recovered result runId {:?} does not match run {:?}",
                    loaded.report.result.run_id, run.export_run_id
                ),
            ));
        }
        if run.status == RunStatus::Finished {
            // Publication repair: the result is durable but the upload failed.
            if matches!(
                run.export_state,
                ExportState::Uploaded | ExportState::Indexed
            ) {
                tracing::info!(
                    run_id = %run.id,
                    "recovered export is already published; nothing to repair"
                );
                return Ok(());
            }
            let arena = self.repo.get_arena(parse_arena_id(&run.arena_id)?).await?;
            validate_result_identity(&loaded.report.result, &run, &arena)?;
            if let Err(error) =
                require_preview_marker(&loaded.report.result, loaded.preview_manifest.is_some())
            {
                let _ = self
                    .repo
                    .set_export_state(parse_run_id(&run.id)?, ExportState::Failed)
                    .await;
                return Err(error);
            }
            self.publish_loaded(&run, &arena, loaded).await;
            return Ok(());
        }
        self.finish_loaded(&run, loaded).await?;
        Ok(())
    }

    async fn finish_loaded(&self, run: &Run, loaded: LoadedExport) -> Result<(), DispatchFailure> {
        let run_id = parse_run_id(&run.id)?;
        let arena_id = parse_arena_id(&run.arena_id)?;
        if loaded.report.result.run_id != run.export_run_id {
            return Err(DispatchFailure::new(
                "export_invalid",
                format!(
                    "result runId {:?} does not match run {:?}",
                    loaded.report.result.run_id, run.export_run_id
                ),
            ));
        }
        let arena = self.repo.get_arena(arena_id).await?;
        validate_result_identity(&loaded.report.result, run, &arena)?;
        let preview_present = loaded.preview_manifest.is_some();
        require_preview_marker(&loaded.report.result, preview_present)?;
        let finish = run_finish_from_result(&loaded.report.result, preview_present)?;
        let finished = self.repo.mark_finished(run_id, finish).await?;
        self.emit_run_finished(&finished);
        self.emit_arena_updated(arena_id).await;
        self.publish_loaded(&finished, &arena, loaded).await;
        Ok(())
    }

    async fn publish_loaded(&self, run: &Run, arena: &Arena, loaded: LoadedExport) {
        match self
            .publisher
            .publish(PublishJob {
                report: &loaded.report,
                run,
                arena,
                result: &loaded.report.result,
                preview_manifest: loaded.preview_manifest.as_ref(),
                preview_max_bytes: self.config.preview_max_bytes,
            })
            .await
        {
            Ok(report) => {
                tracing::info!(
                    run_id = %run.id,
                    index_runs = report.index_runs,
                    "recovered export published"
                );
                if let Ok(arena_id) = Uuid::parse_str(&run.arena_id) {
                    self.emit_arena_updated(arena_id).await;
                }
            }
            Err(error) => {
                tracing::error!(
                    run_id = %run.id,
                    %error,
                    "recovered export publication failed; leaving exportState for recovery"
                );
                if let Ok(run_id) = Uuid::parse_str(&run.id) {
                    let _ = self
                        .repo
                        .set_export_state(run_id, ExportState::Failed)
                        .await;
                }
            }
        }
    }

    fn emit_log(&self, run: &Run, chunk: &str) {
        for line in chunk.lines() {
            if line.trim().is_empty() {
                continue;
            }
            let line = lmhub_core::redact::scrub(line);
            let line: String = line.chars().take(MAX_RUN_LOG_CHARS).collect();
            self.events.publish(ApiEvent::RunLog {
                run_id: run.id.clone(),
                line,
                arena_id: Some(run.arena_id.clone()),
            });
        }
    }

    fn emit_run_updated(&self, run: &Run) {
        self.events.publish(ApiEvent::RunUpdated {
            run_id: run.id.clone(),
            arena_id: run.arena_id.clone(),
            status: run.status,
            agent_status: run.agent_status,
            build_status: run.build_status,
            preview_available: run.preview_available,
        });
    }

    fn emit_run_finished(&self, run: &Run) {
        self.events.publish(ApiEvent::RunFinished {
            run_id: run.id.clone(),
            status: run.status,
            arena_id: Some(run.arena_id.clone()),
        });
    }

    async fn emit_arena_updated(&self, arena_id: Uuid) {
        let Ok(arena) = self.repo.get_arena(arena_id).await else {
            return;
        };
        let runs = match self.repo.runs_for_arena(arena_id).await {
            Ok(runs) => runs,
            Err(error) => {
                tracing::warn!(%arena_id, %error, "could not load arena totals for SSE");
                return;
            }
        };
        let finished = runs
            .iter()
            .filter(|run| run.status == RunStatus::Finished)
            .count() as u64;
        self.events.publish(ApiEvent::ArenaUpdated {
            arena_id: arena.id,
            status: arena.status,
            totals: SseTotals {
                runs: runs.len() as u64,
                finished,
            },
        });
    }
}

fn load_export_dir(root: &Path) -> Result<LoadedExport, DispatchFailure> {
    LoadedExport::load_from_dir(
        &root.join("private"),
        &root.join("public"),
        &root.join("preview"),
    )
    .map_err(|error| DispatchFailure::new("export_invalid", error.to_string()))
}

fn parse_run_id(value: &str) -> Result<Uuid, DispatchFailure> {
    Uuid::parse_str(value).map_err(|_| DispatchFailure::new("run_id", "invalid run UUID"))
}

fn parse_arena_id(value: &str) -> Result<Uuid, DispatchFailure> {
    Uuid::parse_str(value).map_err(|_| DispatchFailure::new("arena_id", "invalid arena UUID"))
}

/// Reject a result that belongs to a different model or task. A mislabeled
/// export is corruption, not a benchmark result for this row.
fn validate_result_identity(
    result: &ResultV2,
    run: &Run,
    arena: &Arena,
) -> Result<(), DispatchFailure> {
    if result.model_id != run.model_id {
        return Err(DispatchFailure::new(
            "export_invalid",
            format!(
                "result modelId {:?} does not match run modelId {:?}",
                result.model_id, run.model_id
            ),
        ));
    }
    if result.scenario != arena.task_id {
        return Err(DispatchFailure::new(
            "export_invalid",
            format!(
                "result scenario {:?} does not match arena task {:?}",
                result.scenario, arena.task_id
            ),
        ));
    }
    Ok(())
}

fn require_preview_marker(
    result: &ResultV2,
    preview_manifest_present: bool,
) -> Result<(), DispatchFailure> {
    match (result.preview_available, preview_manifest_present) {
        (true, false) => Err(DispatchFailure::new(
            "export_invalid",
            "result claims a preview but preview.json is missing",
        )),
        (false, true) => Err(DispatchFailure::new(
            "export_invalid",
            "preview.json exists but result.previewAvailable is false",
        )),
        _ => Ok(()),
    }
}

/// Map a public result document to the database terminal columns.
///
/// Unknown costs stay `None`; the raw token block mirrors `statistics.tokens`
/// so admin responses keep the same shape as a worker-written row.
fn run_finish_from_result(
    result: &ResultV2,
    preview_manifest_present: bool,
) -> Result<RunFinish, DispatchFailure> {
    let finished_at = OffsetDateTime::parse(&result.finished_at, &Rfc3339).map_err(|error| {
        DispatchFailure::new(
            "export_invalid",
            format!("result finishedAt is not RFC3339: {error}"),
        )
    })?;
    let tokens = tokens_json(&result.token_usage);
    let tool_stats = serde_json::to_value(&result.tool_stats).ok();
    let error_kind = match result.agent_status {
        AgentStatus::Completed => None,
        AgentStatus::Error => Some("agent_error".to_string()),
        AgentStatus::Timeout => Some("agent_timeout".to_string()),
        AgentStatus::Cancelled => Some("agent_cancelled".to_string()),
        AgentStatus::LimitExceeded => Some("agent_limit_exceeded".to_string()),
    };
    let error_message = error_kind.as_ref().map(|_| {
        result.errors.first().cloned().unwrap_or_else(|| {
            format!(
                "agent finished with status {}",
                result.agent_status.as_str()
            )
        })
    });
    let preview_available = result.preview_available && preview_manifest_present;
    let preview_status = if preview_available {
        PreviewStatus::Success
    } else {
        PreviewStatus::Unavailable
    };
    Ok(RunFinish {
        agent_status: result.agent_status,
        build_status: result.build_status,
        preview_status,
        preview_available,
        finished_at,
        // The worker cannot know queue wait; `mark_finished` keeps the DB
        // value when this is `None`.
        queue_ms: None,
        agent_ms: Some(result.phases.agent_ms),
        install_ms: Some(result.phases.install_ms),
        build_ms: Some(result.phases.build_ms),
        screenshot_ms: Some(result.phases.screenshot_ms),
        tokens: Some(tokens),
        cost_usd: result.cost_usd.and_then(Decimal::from_f64),
        tool_stats,
        error_kind,
        error_message,
    })
}

fn tokens_json(usage: &ResultTokenUsage) -> serde_json::Value {
    json!({
        "input": usage.prompt,
        "output": usage.completion,
        "reasoning": serde_json::Value::Null,
        "cacheRead": usage.cache_read_tokens,
        "cacheWrite": usage.cache_write_tokens,
        "total": usage.total,
        "cacheHitRatio": usage.cache_hit_rate,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::catalog::StaticCatalog;
    use crate::publish::PublishReport;
    use crate::types::{
        BuildStatus, DependencyCheck, ResultBuild, ResultPhases, ResultTokenUsage, ResultV2,
        ToolStat, RESULT_SCHEMA_VERSION,
    };
    use lmhub_core::pricing::ModelPricing;
    use lmhub_core::Capabilities;
    use lmhub_core::ModelInfo;
    use std::collections::BTreeMap;
    use std::sync::Mutex;

    const TOKEN: &str = "run-token-value";

    fn task_dir(dir: &Path) -> (String, String) {
        std::fs::create_dir_all(dir).unwrap();
        std::fs::write(
            dir.join("website.toml"),
            r#"
id = "website"
version = 3
build_command = ["pnpm", "build"]
preview_entry = "out/index.html"
source_max_bytes = 104857600

[dependencies]
next = "16.4.6"

[dev_dependencies]
typescript = "5.9.3"
"#,
        )
        .unwrap();
        std::fs::write(dir.join("website.md"), "Build it.\n\n{{package_json}}\n").unwrap();
        let task = load_task(dir, "website").unwrap();
        (task.prompt.clone(), task.prompt_sha256.clone())
    }

    fn config() -> ArenaConfig {
        ArenaConfig::from_map(&BTreeMap::from([
            ("ARENA_AGENT_UID".into(), "1001".into()),
            ("ARENA_AGENT_GID".into(), "1001".into()),
            ("RUN_TIMEOUT_SECS".into(), "900".into()),
            ("BUILD_TIMEOUT_SECS".into(), "600".into()),
            ("WORK_MAX_BYTES".into(), "5368709120".into()),
            ("ARENA_LLM_SOCKET".into(), "/run/arena/llm.sock".into()),
        ]))
    }

    fn arena(prompt: &str, hash: &str) -> Arena {
        Arena {
            id: "5a4b3c2d-1e0f-4a5b-8c7d-9e0f1a2b3c4d".into(),
            name: "test".into(),
            task_id: "website".into(),
            task_version: 3,
            task_prompt: prompt.into(),
            prompt_sha256: hash.into(),
            catalog_version: Some("snapshot-1".into()),
            config: serde_json::json!({}),
            status: crate::types::ArenaStatus::Running,
            created_at: "2026-12-01T12:00:00.000Z".into(),
            started_at: Some("2026-12-01T12:00:00.000Z".into()),
            finished_at: None,
            total_cost_usd: None,
            error: None,
        }
    }

    fn run(arena_id: &str) -> Run {
        Run {
            id: "0f1e2d3c-4b5a-6978-8796-a5b4c3d2e1f0".into(),
            arena_id: arena_id.into(),
            export_run_id: "website_2026-12-01T12-00-00-000Z".into(),
            provider_id: "openai".into(),
            model_id: "gpt-5.5".into(),
            reasoning: "high".into(),
            max_output_tokens: 16_384,
            repetition: 1,
            attempt: 1,
            status: RunStatus::Queued,
            agent_status: None,
            build_status: None,
            preview_status: None,
            created_at: "2026-12-01T12:00:00.000Z".into(),
            started_at: None,
            finished_at: None,
            queue_ms: None,
            agent_ms: None,
            install_ms: None,
            build_ms: None,
            screenshot_ms: None,
            tokens: None,
            cost_usd: None,
            tool_stats: None,
            error_kind: None,
            error_message: None,
            container_id: None,
            volume_name: None,
            export_state: ExportState::Pending,
            preview_available: false,
            retry_of: None,
        }
    }

    fn catalog() -> StaticCatalog {
        let model = ModelInfo {
            id: "gpt-5.5".into(),
            name: "GPT 5.5".into(),
            family: Some("GPT".into()),
            context_window: Some(400_000),
            max_output: Some(128_000),
            capabilities: Capabilities {
                tool_call: true,
                reasoning: true,
                ..Capabilities::default()
            },
        };
        StaticCatalog::new(vec![crate::api::catalog::ProviderInfo {
            id: "openai".into(),
            name: "OpenAI".into(),
            models: vec![model],
        }])
        .with_version("snapshot-1")
        .with_pricing(
            "openai",
            "gpt-5.5",
            ModelPricing {
                input_per_million_usd: 1.1,
                output_per_million_usd: 4.4,
                cache_read_per_million_usd: None,
                cache_write_per_million_usd: None,
            },
        )
    }

    fn spec_test_setup() -> (tempfile::TempDir, Arena, Run, StaticCatalog, ArenaConfig) {
        let dir = tempfile::tempdir().unwrap();
        let (prompt, hash) = task_dir(dir.path());
        let arena = arena(&prompt, &hash);
        let run = run(&arena.id);
        (dir, arena, run, catalog(), config())
    }

    #[test]
    fn spec_builder_sets_every_field_exactly() {
        let (dir, arena, run, catalog, config) = spec_test_setup();
        let spec = build_run_spec(&arena, &run, dir.path(), &catalog, &config, TOKEN).unwrap();
        assert_eq!(spec.schema_version, RUN_SPEC_SCHEMA_VERSION);
        assert_eq!(spec.internal_run_id, run.id);
        assert_eq!(spec.export_run_id, run.export_run_id);
        assert_eq!(spec.arena_id, arena.id);
        assert_eq!(spec.provider_id, "openai");
        assert_eq!(spec.model["id"], "gpt-5.5");
        assert_eq!(spec.reasoning, "high");
        assert_eq!(spec.task.id, "website");
        assert_eq!(spec.task.version, 3);
        assert_eq!(spec.task.system_prompt, DEFAULT_SYSTEM_PROMPT);
        assert_eq!(spec.task.prompt, arena.task_prompt);
        assert_eq!(spec.task.prompt_sha256, arena.prompt_sha256);
        assert_eq!(spec.task.dependencies["next"], "16.4.6");
        assert_eq!(spec.task.dev_dependencies["typescript"], "5.9.3");
        assert_eq!(spec.task.source_max_bytes, Some(104_857_600));
        assert_eq!(spec.proxy.socket, "/run/arena/llm.sock");
        assert_eq!(spec.proxy.token, TOKEN);
        assert_eq!(spec.limits.max_turns, 30);
        assert_eq!(spec.limits.max_output_tokens, 16_384);
        assert_eq!(spec.limits.max_history_tokens, None);
        assert_eq!(spec.limits.tool_result_max_bytes, 8_192);
        assert_eq!(spec.limits.run_deadline_secs, 900);
        assert_eq!(spec.limits.command_timeout_secs, 90);
        assert_eq!(spec.limits.build_timeout_secs, 600);
        assert_eq!(spec.limits.screenshot_timeout_secs, 120);
        assert_eq!(spec.limits.work_max_bytes, 5 * 1024 * 1024 * 1024);
        assert_eq!(
            spec.sandbox.allowed_commands,
            ["node", "pnpm", "python3", "git"]
        );
        assert_eq!(spec.sandbox.read_file_max_bytes, 48_000);
        assert_eq!(spec.sandbox.write_file_max_bytes, 1_000_000);
        assert_eq!(spec.sandbox.walk_max_depth, 12);
        assert_eq!(spec.sandbox.walk_max_entries, 10_000);
        assert_eq!(spec.agent_uid, 1001);
        assert_eq!(spec.agent_gid, 1001);
        let pricing = spec.pricing.unwrap();
        assert_eq!(pricing["source"], "models.dev");
        assert_eq!(pricing["snapshot_version"], "snapshot-1");
        assert_eq!(pricing["pricing"]["input_per_million_usd"], 1.1);
        assert!(pricing["fetched_at"].is_null());
    }

    #[test]
    fn spec_builder_rejects_bad_task_model_and_identity() {
        let (dir, arena, run, catalog, config) = spec_test_setup();

        let mut bad_hash = arena.clone();
        bad_hash.prompt_sha256 = "f".repeat(64);
        assert!(matches!(
            build_run_spec(&bad_hash, &run, dir.path(), &catalog, &config, TOKEN),
            Err(SpecError::PromptHashMismatch { .. })
        ));

        let mut bad_version = arena.clone();
        bad_version.task_version = 4;
        assert!(matches!(
            build_run_spec(&bad_version, &run, dir.path(), &catalog, &config, TOKEN),
            Err(SpecError::TaskVersionMismatch { .. })
        ));

        let mut unknown = run.clone();
        unknown.model_id = "does-not-exist".into();
        assert!(matches!(
            build_run_spec(&arena, &unknown, dir.path(), &catalog, &config, TOKEN),
            Err(SpecError::UnknownModel { .. })
        ));

        let mut zero = config.clone();
        zero.agent_uid = 0;
        assert!(matches!(
            build_run_spec(&arena, &run, dir.path(), &catalog, &zero, TOKEN),
            Err(SpecError::ZeroAgentIdentity)
        ));

        assert!(matches!(
            build_run_spec(&arena, &run, dir.path(), &catalog, &config, ""),
            Err(SpecError::EmptyToken)
        ));
    }

    #[test]
    fn spec_json_never_contains_provider_or_store_secrets() {
        let (dir, arena, run, catalog, mut config) = spec_test_setup();
        config.provider_keys.openai = Some(crate::config::SecretString::new("sk-provider-secret"));
        config.public_s3.secret_access_key =
            Some(crate::config::SecretString::new("s3-secret-value"));
        config.minio.secret_access_key =
            Some(crate::config::SecretString::new("minio-secret-value"));
        config.database_url = Some(crate::config::SecretString::new(
            "postgres://arena:pw-secret@db/arena",
        ));
        let spec = build_run_spec(&arena, &run, dir.path(), &catalog, &config, TOKEN).unwrap();
        let text = String::from_utf8(serialize_run_spec(&spec).unwrap()).unwrap();
        for secret in [
            "sk-provider-secret",
            "s3-secret-value",
            "minio-secret-value",
            "pw-secret",
        ] {
            assert!(!text.contains(secret), "spec leaked {secret}");
        }
        assert!(text.contains(TOKEN), "the scoped run token is in the spec");
    }

    // ---- fake runtime ----------------------------------------------------

    #[derive(Default)]
    struct MemoryState {
        arena: Option<Arena>,
        runs: BTreeMap<String, Run>,
        order: Vec<String>,
        next_run: Option<Run>,
        claim_barrier: Option<CancellationToken>,
    }

    #[derive(Default)]
    struct MemoryDispatcherRepository {
        state: Mutex<MemoryState>,
    }

    impl MemoryDispatcherRepository {
        fn new(arena: Arena, runs: Vec<Run>) -> Self {
            let mut map = BTreeMap::new();
            for run in runs {
                map.insert(run.id.clone(), run);
            }
            Self {
                state: Mutex::new(MemoryState {
                    arena: Some(arena),
                    runs: map,
                    ..MemoryState::default()
                }),
            }
        }

        fn lock(&self) -> std::sync::MutexGuard<'_, MemoryState> {
            self.state.lock().unwrap()
        }

        fn run(&self, id: &str) -> Run {
            self.lock().runs.get(id).cloned().unwrap()
        }

        fn order(&self) -> Vec<String> {
            self.lock().order.clone()
        }

        fn push_order(&self, value: impl Into<String>) {
            self.lock().order.push(value.into());
        }

        fn cancel_after_claim(&self, token: CancellationToken) {
            self.lock().claim_barrier = Some(token);
        }
    }

    #[async_trait]
    impl DispatcherRepository for MemoryDispatcherRepository {
        async fn claim_run(&self) -> Result<Option<Run>, DbError> {
            let mut state = self.lock();
            if let Some(next) = state.next_run.take() {
                return Ok(Some(next));
            }
            let id = state
                .runs
                .values()
                .find(|run| run.status == RunStatus::Queued)
                .map(|run| run.id.clone());
            let Some(id) = id else {
                return Ok(None);
            };
            let mut run = state.runs.get(&id).cloned().unwrap();
            run.status = RunStatus::Starting;
            state.runs.insert(id, run.clone());
            if let Some(arena) = &mut state.arena {
                arena.status = crate::types::ArenaStatus::Running;
            }
            state.order.push("claim".into());
            if let Some(token) = state.claim_barrier.take() {
                token.cancel();
            }
            Ok(Some(run))
        }

        async fn release_claim(&self, run_id: Uuid) -> Result<Run, DbError> {
            let mut state = self.lock();
            let updated = {
                let run = state
                    .runs
                    .get_mut(&run_id.to_string())
                    .ok_or(DbError::RunNotFound(run_id))?;
                if run.status != RunStatus::Starting {
                    return Err(DbError::InvalidTransition {
                        entity: "run",
                        id: run_id,
                        from: run.status.as_str().into(),
                        to: "queued",
                    });
                }
                run.status = RunStatus::Queued;
                run.queue_ms = None;
                run.started_at = None;
                run.container_id = None;
                run.volume_name = None;
                run.clone()
            };
            state.order.push("release".into());
            Ok(updated)
        }

        async fn failed_runs_for_retry(
            &self,
            max_attempt: u32,
            error_kinds: &[String],
        ) -> Result<Vec<Run>, DbError> {
            let state = self.lock();
            let arena_cancelled = state
                .arena
                .as_ref()
                .is_some_and(|arena| arena.status == crate::types::ArenaStatus::Cancelled);
            if arena_cancelled {
                return Ok(Vec::new());
            }
            Ok(state
                .runs
                .values()
                .filter(|run| {
                    run.status == RunStatus::Failed
                        && run.attempt < max_attempt
                        && run
                            .error_kind
                            .as_ref()
                            .is_some_and(|kind| error_kinds.contains(kind))
                })
                .cloned()
                .collect())
        }

        async fn get_arena(&self, _arena_id: Uuid) -> Result<Arena, DbError> {
            self.lock()
                .arena
                .clone()
                .ok_or(DbError::ArenaNotFound(_arena_id))
        }

        async fn get_run(&self, run_id: Uuid) -> Result<Run, DbError> {
            self.lock()
                .runs
                .get(&run_id.to_string())
                .cloned()
                .ok_or(DbError::RunNotFound(run_id))
        }

        async fn runs_for_arena(&self, arena_id: Uuid) -> Result<Vec<Run>, DbError> {
            Ok(self
                .lock()
                .runs
                .values()
                .filter(|run| run.arena_id == arena_id.to_string())
                .cloned()
                .collect())
        }

        async fn create_run_token(
            &self,
            run_id: Uuid,
            _ttl: Duration,
        ) -> Result<RunToken, DbError> {
            if !self.lock().runs.contains_key(&run_id.to_string()) {
                return Err(DbError::RunNotFound(run_id));
            }
            Ok(RunToken {
                token: TOKEN.into(),
                expires_at: OffsetDateTime::now_utc() + time::Duration::hours(1),
            })
        }

        async fn mark_running(
            &self,
            run_id: Uuid,
            container_id: &str,
            volume_name: &str,
        ) -> Result<Run, DbError> {
            let mut state = self.lock();
            let updated = {
                let run = state
                    .runs
                    .get_mut(&run_id.to_string())
                    .ok_or(DbError::RunNotFound(run_id))?;
                run.status = RunStatus::Running;
                run.container_id = Some(container_id.to_string());
                run.volume_name = Some(volume_name.to_string());
                run.clone()
            };
            state.order.push("running".into());
            Ok(updated)
        }

        async fn mark_finished(&self, run_id: Uuid, finish: RunFinish) -> Result<Run, DbError> {
            let mut state = self.lock();
            let updated = {
                let run = state
                    .runs
                    .get_mut(&run_id.to_string())
                    .ok_or(DbError::RunNotFound(run_id))?;
                if run.status != RunStatus::Running {
                    return Err(DbError::InvalidTransition {
                        entity: "run",
                        id: run_id,
                        from: run.status.as_str().into(),
                        to: "finished",
                    });
                }
                run.status = RunStatus::Finished;
                run.agent_status = Some(finish.agent_status);
                run.build_status = Some(finish.build_status);
                run.preview_status = Some(finish.preview_status);
                run.preview_available = finish.preview_available;
                run.agent_ms = finish.agent_ms;
                run.install_ms = finish.install_ms;
                run.build_ms = finish.build_ms;
                run.screenshot_ms = finish.screenshot_ms;
                run.queue_ms = finish.queue_ms;
                run.tokens = finish.tokens;
                run.cost_usd = finish.cost_usd.and_then(|d| d.to_string().parse().ok());
                run.tool_stats = finish.tool_stats;
                run.error_kind = finish.error_kind;
                run.error_message = finish.error_message;
                run.clone()
            };
            if let Some(arena) = &mut state.arena {
                arena.status = crate::types::ArenaStatus::Finished;
            }
            state.order.push("finished".into());
            Ok(updated)
        }

        async fn mark_failed(
            &self,
            run_id: Uuid,
            kind: &str,
            message: &str,
        ) -> Result<Run, DbError> {
            let mut state = self.lock();
            let updated = {
                let run = state
                    .runs
                    .get_mut(&run_id.to_string())
                    .ok_or(DbError::RunNotFound(run_id))?;
                if !matches!(run.status, RunStatus::Starting | RunStatus::Running) {
                    return Err(DbError::InvalidTransition {
                        entity: "run",
                        id: run_id,
                        from: run.status.as_str().into(),
                        to: "failed",
                    });
                }
                run.status = RunStatus::Failed;
                run.error_kind = Some(kind.into());
                run.error_message = Some(message.into());
                run.clone()
            };
            state.order.push("failed".into());
            Ok(updated)
        }

        async fn retry_run(&self, run_id: Uuid) -> Result<Run, DbError> {
            let mut state = self.lock();
            let previous = state
                .runs
                .get(&run_id.to_string())
                .cloned()
                .ok_or(DbError::RunNotFound(run_id))?;
            if previous.status != RunStatus::Failed && previous.status != RunStatus::Cancelled {
                return Err(DbError::InvalidTransition {
                    entity: "run",
                    id: run_id,
                    from: previous.status.as_str().into(),
                    to: "queued(retry)",
                });
            }
            let mut retried = previous.clone();
            retried.id = "11111111-2222-4333-8444-555555555555".into();
            retried.status = RunStatus::Queued;
            retried.attempt += 1;
            retried.retry_of = Some(previous.id.clone());
            retried.export_run_id = "website_2026-12-01T12-05-00-000Z".into();
            retried.container_id = None;
            retried.volume_name = None;
            retried.error_kind = None;
            retried.error_message = None;
            state.runs.insert(retried.id.clone(), retried.clone());
            if let Some(arena) = &mut state.arena {
                arena.status = crate::types::ArenaStatus::Running;
                arena.finished_at = None;
                arena.error = None;
            }
            state.order.push("retry".into());
            Ok(retried)
        }

        async fn set_export_state(
            &self,
            run_id: Uuid,
            state_value: ExportState,
        ) -> Result<Run, DbError> {
            let mut state = self.lock();
            let updated = {
                let run = state
                    .runs
                    .get_mut(&run_id.to_string())
                    .ok_or(DbError::RunNotFound(run_id))?;
                run.export_state = state_value;
                run.clone()
            };
            state.order.push(format!("export:{state_value:?}"));
            Ok(updated)
        }
    }

    struct FakeExecutor {
        repo: Arc<MemoryDispatcherRepository>,
        export: Mutex<Option<ResultV2>>,
        launch_failures: Mutex<usize>,
        wait_outcome: Mutex<WaitOutcome>,
        wait_cancel: Mutex<bool>,
        corrupt_finish: Mutex<bool>,
    }

    impl FakeExecutor {
        fn new(repo: Arc<MemoryDispatcherRepository>, result: ResultV2) -> Self {
            Self {
                repo,
                export: Mutex::new(Some(result)),
                launch_failures: Mutex::new(0),
                wait_outcome: Mutex::new(WaitOutcome::Exited),
                wait_cancel: Mutex::new(false),
                corrupt_finish: Mutex::new(false),
            }
        }

        fn fail_launches(&self, count: usize) {
            *self.launch_failures.lock().unwrap() = count;
        }

        fn set_wait_outcome(&self, outcome: WaitOutcome) {
            *self.wait_outcome.lock().unwrap() = outcome;
        }

        fn cancel_on_wait(&self) {
            *self.wait_cancel.lock().unwrap() = true;
        }

        fn corrupt_finish(&self) {
            *self.corrupt_finish.lock().unwrap() = true;
        }
    }

    #[async_trait]
    impl RunExecutor for FakeExecutor {
        async fn launch(
            &self,
            run: &Run,
            _spec_bytes: &[u8],
        ) -> Result<ContainerHandle, DispatchError> {
            let mut failures = self.launch_failures.lock().unwrap();
            if *failures > 0 {
                *failures -= 1;
                return Err(DispatchError::Executor(
                    "injected container start failure".into(),
                ));
            }
            self.repo.push_order("launch");
            Ok(ContainerHandle {
                container_id: format!("container-{}", run.id),
                container_name: format!("arena-run-{}", run.id),
                run_id: run.id.clone(),
                arena_id: run.arena_id.clone(),
                volume_name: Some(format!("volume-{}", run.id)),
            })
        }

        async fn wait(
            &self,
            _handle: &ContainerHandle,
            _timeout: Duration,
            _shutdown: &CancellationToken,
            log: &(dyn Fn(String) + Send + Sync),
        ) -> Result<WaitOutcome, DispatchError> {
            log("worker log line\n".to_string());
            if *self.wait_cancel.lock().unwrap() {
                let run_id = _handle.run_id.clone();
                let mut state = self.repo.state.lock().unwrap();
                if let Some(run) = state.runs.get_mut(&run_id) {
                    run.status = RunStatus::Cancelled;
                    run.agent_status = Some(AgentStatus::Cancelled);
                }
            }
            Ok(*self.wait_outcome.lock().unwrap())
        }

        async fn finish(
            &self,
            run: &Run,
            export_root: &Path,
        ) -> Result<FinishedExport, DispatchError> {
            self.repo.push_order("finish");
            let result = self.export.lock().unwrap().clone().unwrap();
            let root = export_root.join(format!("{}-export", run.id));
            let private = root.join("private");
            let public = root.join("public");
            let preview = root.join("preview");
            std::fs::create_dir_all(&private).unwrap();
            std::fs::create_dir_all(&public).unwrap();
            std::fs::create_dir_all(&preview).unwrap();
            std::fs::write(
                private.join("artifact-manifest.json"),
                serde_json::to_vec(&crate::export::ArtifactManifest {
                    run_id: result.run_id.clone(),
                    model: result.model_id.clone(),
                    generated_at: "2026-12-01T12:06:00.000Z".into(),
                    entries: vec![],
                })
                .unwrap(),
            )
            .unwrap();
            if *self.corrupt_finish.lock().unwrap() {
                std::fs::write(public.join("result.json"), b"{corrupt").unwrap();
            } else {
                std::fs::write(
                    public.join("result.json"),
                    serde_json::to_vec(&result).unwrap(),
                )
                .unwrap();
            }
            std::fs::write(private.join("source.tar.gz"), b"tar").unwrap();
            std::fs::write(private.join("statistics.json"), b"{}").unwrap();
            std::fs::write(private.join("events.jsonl"), b"").unwrap();
            std::fs::write(private.join("conversation.json"), b"{}").unwrap();
            std::fs::write(private.join("build.log"), b"").unwrap();
            std::fs::write(private.join("install.log"), b"").unwrap();
            std::fs::write(private.join("dependency-check.json"), b"{}").unwrap();
            Ok(FinishedExport {
                path: root,
                exit_code: Some(0),
            })
        }
    }

    struct RecordingPublisher {
        repo: Arc<MemoryDispatcherRepository>,
        fail: Mutex<bool>,
    }

    #[async_trait]
    impl ExportPublisher for RecordingPublisher {
        async fn publish(&self, job: PublishJob<'_>) -> Result<PublishReport, PublishError> {
            self.repo.push_order("publish");
            if *self.fail.lock().unwrap() {
                return Err(PublishError::Refused("injected publish failure".into()));
            }
            let states = [ExportState::Uploaded, ExportState::Indexed];
            for state in states {
                self.repo
                    .set_export_state(Uuid::parse_str(&job.run.id).unwrap(), state)
                    .await
                    .unwrap();
            }
            Ok(PublishReport {
                run_id: job.run.export_run_id.clone(),
                dir: format!("{}/{}", job.run.provider_id, job.run.model_id),
                generated_at: "2026-12-01T12:06:00.000Z".into(),
                private_keys: vec![],
                preview_keys: vec![],
                public_keys: vec![],
                index_key: "arena/index.json".into(),
                stats_key: "arena/stats.json".into(),
                index_runs: 1,
                stats_models: 1,
                uploaded: true,
                indexed: true,
            })
        }
    }

    struct FakeRecovery {
        report: Mutex<Option<RecoveryReport>>,
    }

    #[async_trait]
    impl RecoveryDriver for FakeRecovery {
        async fn recover(&self, _export_root: &Path) -> Result<RecoveryReport, QueueError> {
            Ok(self.report.lock().unwrap().take().unwrap_or_default())
        }
    }

    fn result(run: &Run) -> ResultV2 {
        ResultV2 {
            schema_version: RESULT_SCHEMA_VERSION,
            model: "gpt-5.5".into(),
            model_id: "gpt-5.5".into(),
            scenario: "website".into(),
            run_id: run.export_run_id.clone(),
            started_at: "2026-12-01T12:00:00.000Z".into(),
            finished_at: "2026-12-01T12:06:00.000Z".into(),
            duration_ms: 360_000,
            turns_used: 18,
            max_turns: 30,
            total_tool_calls: 0,
            tools_called: vec![],
            token_usage: ResultTokenUsage {
                prompt: 120_000,
                completion: 18_000,
                total: 138_000,
                cache_read_tokens: Some(40_000),
                cache_write_tokens: None,
                cache_hit_rate: Some(0.3333),
            },
            cost_usd: Some(0.42),
            stop_reason: Some("end_turn".into()),
            success: true,
            status: AgentStatus::Completed,
            errors: vec![],
            warnings_count: 0,
            agent_status: AgentStatus::Completed,
            build_status: BuildStatus::Success,
            preview_available: false,
            build: ResultBuild {
                install_ms: 42_000,
                build_ms: 51_000,
                exit_code: Some(0),
            },
            phases: ResultPhases {
                queue_ms: 1_200,
                agent_ms: 259_000,
                install_ms: 42_000,
                build_ms: 51_000,
                screenshot_ms: 8_000,
                total_ms: 360_000,
            },
            tool_stats: vec![ToolStat {
                name: "write_file".into(),
                calls: 10,
                ok: 9,
                failed: 1,
                duration_ms_total: 1_200,
                duration_ms_max: 300,
                errors: vec![],
            }],
            dependency_check: DependencyCheck::default(),
        }
    }

    struct Harness {
        _dir: tempfile::TempDir,
        repo: Arc<MemoryDispatcherRepository>,
        publisher: Arc<RecordingPublisher>,
        dispatcher: Arc<Dispatcher>,
    }

    fn harness(result: ResultV2, backoffs: Vec<Duration>) -> Harness {
        let dir = tempfile::tempdir().unwrap();
        let (prompt, hash) = task_dir(&dir.path().join("tasks"));
        let arena = arena(&prompt, &hash);
        let run = run(&arena.id);
        let mut result = result;
        result.run_id = run.export_run_id.clone();
        let repo = Arc::new(MemoryDispatcherRepository::new(arena, vec![run]));
        let executor = Arc::new(FakeExecutor::new(Arc::clone(&repo), result));
        let publisher = Arc::new(RecordingPublisher {
            repo: Arc::clone(&repo),
            fail: Mutex::new(false),
        });
        let config = Arc::new(config());
        let dispatcher = Arc::new(
            Dispatcher::new(
                repo.clone(),
                executor,
                publisher.clone(),
                Arc::new(FakeRecovery {
                    report: Mutex::new(None),
                }),
                Arc::new(catalog()),
                config,
                dir.path().join("tasks"),
                EventHub::default(),
                dir.path().join("exports"),
            )
            .with_retry_backoffs(backoffs),
        );
        std::fs::create_dir_all(dir.path().join("exports")).unwrap();
        Harness {
            _dir: dir,
            repo,
            publisher,
            dispatcher,
        }
    }

    async fn execute_once(dispatcher: &Dispatcher) -> RunExecution {
        let claimed = dispatcher.repo.claim_run().await.unwrap().unwrap();
        dispatcher
            .execute_run(&claimed, &CancellationToken::new())
            .await
            .unwrap()
    }

    #[tokio::test]
    async fn happy_path_claims_launches_finishes_publishes_and_emits() {
        let task_run = run("5a4b3c2d-1e0f-4a5b-8c7d-9e0f1a2b3c4d");
        let harness = harness(result(&task_run), vec![Duration::ZERO]);
        let events = harness.dispatcher.events.subscribe();
        let outcome = execute_once(&harness.dispatcher).await;
        assert_eq!(outcome, RunExecution::Finished { published: true });
        assert_eq!(
            harness.repo.order(),
            [
                "claim",
                "launch",
                "running",
                "finish",
                "finished",
                "publish",
                "export:Uploaded",
                "export:Indexed"
            ]
        );
        let run = harness.repo.run("0f1e2d3c-4b5a-6978-8796-a5b4c3d2e1f0");
        assert_eq!(run.status, RunStatus::Finished);
        assert_eq!(run.agent_status, Some(AgentStatus::Completed));
        assert_eq!(run.build_status, Some(BuildStatus::Success));
        assert_eq!(run.export_state, ExportState::Indexed);
        assert_eq!(run.cost_usd, Some(0.42));
        assert!(run.container_id.is_some());

        // Every run event carries the arena id (the hub filters by it).
        let mut names = Vec::new();
        let mut receiver = events;
        while let Ok(event) = receiver.try_recv() {
            names.push(event.name());
            assert_eq!(
                event.arena_id(),
                Some("5a4b3c2d-1e0f-4a5b-8c7d-9e0f1a2b3c4d")
            );
        }
        assert!(names.contains(&"run.updated"));
        assert!(names.contains(&"run.log"));
        assert!(names.contains(&"run.finished"));
        assert!(names.contains(&"arena.updated"));
    }

    #[tokio::test]
    async fn agent_failure_is_finished_and_published_without_retry() {
        let task_run = run("5a4b3c2d-1e0f-4a5b-8c7d-9e0f1a2b3c4d");
        let mut failed = result(&task_run);
        failed.agent_status = AgentStatus::Error;
        failed.status = AgentStatus::Error;
        failed.success = false;
        failed.errors = vec!["model returned an error".into()];
        let harness = harness(failed, vec![Duration::ZERO]);
        let outcome = execute_once(&harness.dispatcher).await;
        assert_eq!(outcome, RunExecution::Finished { published: true });
        let run = harness.repo.run("0f1e2d3c-4b5a-6978-8796-a5b4c3d2e1f0");
        assert_eq!(run.status, RunStatus::Finished);
        assert_eq!(run.agent_status, Some(AgentStatus::Error));
        assert_eq!(run.error_kind.as_deref(), Some("agent_error"));
        assert!(!harness.repo.order().contains(&"retry".to_string()));
    }

    #[tokio::test]
    async fn infrastructure_failure_marks_failed_and_retries_with_backoff() {
        let task_run = run("5a4b3c2d-1e0f-4a5b-8c7d-9e0f1a2b3c4d");
        let harness = harness(result(&task_run), vec![Duration::ZERO, Duration::ZERO]);
        // Locate the fake executor through a fresh run of the same shape: the
        // harness owns it as a trait object, so use launch failure injection
        // via a dedicated dispatcher below.
        let repo = Arc::clone(&harness.repo);
        let executor = Arc::new(FakeExecutor::new(Arc::clone(&repo), result(&task_run)));
        executor.fail_launches(1);
        let dispatcher = Arc::new(
            Dispatcher::new(
                repo.clone(),
                executor,
                harness.publisher.clone(),
                Arc::new(FakeRecovery {
                    report: Mutex::new(None),
                }),
                Arc::new(catalog()),
                Arc::new(config()),
                harness.dispatcher.tasks_dir.clone(),
                EventHub::default(),
                harness.dispatcher.export_root.clone(),
            )
            .with_retry_backoffs(vec![Duration::ZERO, Duration::ZERO]),
        );
        let claimed = dispatcher.repo.claim_run().await.unwrap().unwrap();
        let failure = dispatcher
            .execute_run(&claimed, &CancellationToken::new())
            .await
            .unwrap_err();
        dispatcher
            .handle_infrastructure_failure(&claimed, failure, &CancellationToken::new())
            .await;
        let failed = repo.run(&claimed.id);
        assert_eq!(failed.status, RunStatus::Failed);
        assert_eq!(failed.attempt, 1);
        let retried = repo.run("11111111-2222-4333-8444-555555555555");
        assert_eq!(retried.status, RunStatus::Queued);
        assert_eq!(retried.attempt, 2);
        assert!(repo.order().contains(&"retry".to_string()));
    }

    #[tokio::test]
    async fn publish_failure_keeps_the_finished_result_and_records_failed_export() {
        let task_run = run("5a4b3c2d-1e0f-4a5b-8c7d-9e0f1a2b3c4d");
        let harness = harness(result(&task_run), vec![Duration::ZERO]);
        *harness.publisher.fail.lock().unwrap() = true;
        let outcome = execute_once(&harness.dispatcher).await;
        assert_eq!(outcome, RunExecution::Finished { published: false });
        let run = harness.repo.run("0f1e2d3c-4b5a-6978-8796-a5b4c3d2e1f0");
        assert_eq!(run.status, RunStatus::Finished);
        assert_eq!(run.agent_status, Some(AgentStatus::Completed));
        assert_eq!(run.export_state, ExportState::Failed);
        assert!(!harness.repo.order().contains(&"retry".to_string()));

        // Startup/local recovery republishes from the durable export without
        // re-running the worker or fabricating a result.
        *harness.publisher.fail.lock().unwrap() = false;
        harness
            .dispatcher
            .recover_local_exports(&CancellationToken::new())
            .await;
        let repaired = harness.repo.run("0f1e2d3c-4b5a-6978-8796-a5b4c3d2e1f0");
        assert_eq!(repaired.status, RunStatus::Finished);
        assert_eq!(repaired.export_state, ExportState::Indexed);
    }

    #[tokio::test]
    async fn cancel_during_run_downloads_artifacts_but_does_not_publish_or_retry() {
        let task_run = run("5a4b3c2d-1e0f-4a5b-8c7d-9e0f1a2b3c4d");
        let harness = harness(result(&task_run), vec![Duration::ZERO]);
        let repo = Arc::clone(&harness.repo);
        let executor = Arc::new(FakeExecutor::new(Arc::clone(&repo), result(&task_run)));
        executor.cancel_on_wait();
        let dispatcher = Arc::new(Dispatcher::new(
            repo.clone(),
            executor,
            harness.publisher.clone(),
            Arc::new(FakeRecovery {
                report: Mutex::new(None),
            }),
            Arc::new(catalog()),
            Arc::new(config()),
            harness.dispatcher.tasks_dir.clone(),
            EventHub::default(),
            harness.dispatcher.export_root.clone(),
        ));
        let claimed = dispatcher.repo.claim_run().await.unwrap().unwrap();
        let outcome = dispatcher
            .execute_run(&claimed, &CancellationToken::new())
            .await
            .unwrap();
        assert_eq!(outcome, RunExecution::Cancelled);
        let run = repo.run(&claimed.id);
        assert_eq!(run.status, RunStatus::Cancelled);
        assert!(!repo.order().contains(&"publish".to_string()));
        assert!(!repo.order().contains(&"retry".to_string()));
    }

    #[tokio::test]
    async fn shutdown_wait_outcome_still_finishes_and_publishes_available_artifacts() {
        let task_run = run("5a4b3c2d-1e0f-4a5b-8c7d-9e0f1a2b3c4d");
        let harness = harness(result(&task_run), vec![Duration::ZERO]);
        let repo = Arc::clone(&harness.repo);
        let executor = Arc::new(FakeExecutor::new(Arc::clone(&repo), result(&task_run)));
        executor.set_wait_outcome(WaitOutcome::Shutdown);
        let dispatcher = Arc::new(Dispatcher::new(
            repo.clone(),
            executor,
            harness.publisher.clone(),
            Arc::new(FakeRecovery {
                report: Mutex::new(None),
            }),
            Arc::new(catalog()),
            Arc::new(config()),
            harness.dispatcher.tasks_dir.clone(),
            EventHub::default(),
            harness.dispatcher.export_root.clone(),
        ));
        let claimed = dispatcher.repo.claim_run().await.unwrap().unwrap();
        let outcome = dispatcher
            .execute_run(&claimed, &CancellationToken::new())
            .await
            .unwrap();
        assert_eq!(outcome, RunExecution::Finished { published: true });
        let run = repo.run(&claimed.id);
        assert_eq!(run.status, RunStatus::Finished);
    }

    #[tokio::test]
    async fn recovery_finishes_and_publishes_a_running_run_artifact() {
        let task_run = run("5a4b3c2d-1e0f-4a5b-8c7d-9e0f1a2b3c4d");
        let result = result(&task_run);
        let dir = tempfile::tempdir().unwrap();
        let (prompt, hash) = task_dir(&dir.path().join("tasks"));
        let arena = arena(&prompt, &hash);
        let mut running = run(&arena.id);
        running.status = RunStatus::Running;
        running.container_id = Some("container".into());
        running.volume_name = Some("volume".into());
        let repo = Arc::new(MemoryDispatcherRepository::new(
            arena.clone(),
            vec![running.clone()],
        ));
        let export_root = dir.path().join("exports");
        let export_dir = export_root.join(format!("{}-export", running.id));
        let private = export_dir.join("private");
        let public = export_dir.join("public");
        let preview = export_dir.join("preview");
        std::fs::create_dir_all(&private).unwrap();
        std::fs::create_dir_all(&public).unwrap();
        std::fs::create_dir_all(&preview).unwrap();
        std::fs::write(
            private.join("artifact-manifest.json"),
            serde_json::to_vec(&crate::export::ArtifactManifest {
                run_id: result.run_id.clone(),
                model: result.model_id.clone(),
                generated_at: "2026-12-01T12:06:00.000Z".into(),
                entries: vec![],
            })
            .unwrap(),
        )
        .unwrap();
        std::fs::write(
            public.join("result.json"),
            serde_json::to_vec(&result).unwrap(),
        )
        .unwrap();
        let publisher = Arc::new(RecordingPublisher {
            repo: Arc::clone(&repo),
            fail: Mutex::new(false),
        });
        let dispatcher = Arc::new(Dispatcher::new(
            repo.clone(),
            Arc::new(FakeExecutor::new(Arc::clone(&repo), result.clone())),
            publisher,
            Arc::new(FakeRecovery {
                report: Mutex::new(Some(RecoveryReport {
                    recovered: vec![RecoveredArtifacts {
                        run_id: running.id.clone(),
                        arena_id: arena.id.clone(),
                        path: export_dir,
                        from_volume: false,
                    }],
                    ..RecoveryReport::default()
                })),
            }),
            Arc::new(catalog()),
            Arc::new(config()),
            dir.path().join("tasks"),
            EventHub::default(),
            export_root,
        ));
        // Drive the real startup path: recovery must run before the claim
        // loops and publish the recovered export.
        let token = CancellationToken::new();
        let worker_token = token.clone();
        let task = tokio::spawn(async move { dispatcher.run(worker_token).await });
        for _ in 0..50 {
            let run = repo.run(&running.id);
            if run.status == RunStatus::Finished && run.export_state == ExportState::Indexed {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        token.cancel();
        tokio::time::timeout(Duration::from_secs(2), task)
            .await
            .expect("dispatcher stops")
            .unwrap();
        let run = repo.run(&running.id);
        assert_eq!(run.status, RunStatus::Finished);
        assert_eq!(run.export_state, ExportState::Indexed);
        assert!(repo.order().contains(&"publish".to_string()));
    }

    #[tokio::test]
    async fn shutdown_stops_claiming_and_joins_workers() {
        let task_run = run("5a4b3c2d-1e0f-4a5b-8c7d-9e0f1a2b3c4d");
        let harness = harness(result(&task_run), vec![Duration::ZERO]);
        let dispatcher = Arc::clone(&harness.dispatcher);
        let token = CancellationToken::new();
        let worker_token = token.clone();
        let task = tokio::spawn(async move { dispatcher.run(worker_token).await });
        tokio::time::sleep(Duration::from_millis(20)).await;
        token.cancel();
        tokio::time::timeout(Duration::from_secs(2), task)
            .await
            .expect("dispatcher stops on shutdown")
            .unwrap();
    }

    #[test]
    fn infrastructure_backoff_schedule_is_exact_and_exhausts() {
        assert_eq!(
            INFRA_RETRY_BACKOFFS,
            &[
                Duration::from_secs(30),
                Duration::from_secs(120),
                Duration::from_secs(300)
            ]
        );
        let task_run = run("5a4b3c2d-1e0f-4a5b-8c7d-9e0f1a2b3c4d");
        let harness = harness(result(&task_run), INFRA_RETRY_BACKOFFS.to_vec());
        assert_eq!(
            harness.dispatcher.retry_delay(1),
            Some(Duration::from_secs(30))
        );
        assert_eq!(
            harness.dispatcher.retry_delay(2),
            Some(Duration::from_secs(120))
        );
        assert_eq!(
            harness.dispatcher.retry_delay(3),
            Some(Duration::from_secs(300))
        );
        assert_eq!(harness.dispatcher.retry_delay(4), None);
        assert_eq!(harness.dispatcher.retry_delay(0), None);
    }

    #[test]
    fn preview_availability_requires_a_manifest_marker() {
        let task_run = run("5a4b3c2d-1e0f-4a5b-8c7d-9e0f1a2b3c4d");
        let mut claimed_result = result(&task_run);
        claimed_result.preview_available = true;
        let with_marker = run_finish_from_result(&claimed_result, true).unwrap();
        assert!(with_marker.preview_available);
        assert_eq!(with_marker.preview_status, PreviewStatus::Success);
        let without_marker = run_finish_from_result(&claimed_result, false).unwrap();
        assert!(!without_marker.preview_available);
        assert_eq!(without_marker.preview_status, PreviewStatus::Unavailable);
    }

    #[tokio::test]
    async fn adopted_worker_with_a_corrupt_export_is_failed_and_retried() {
        let task_run = run("5a4b3c2d-1e0f-4a5b-8c7d-9e0f1a2b3c4d");
        let result = result(&task_run);
        let dir = tempfile::tempdir().unwrap();
        let (prompt, hash) = task_dir(&dir.path().join("tasks"));
        let arena = arena(&prompt, &hash);
        let mut running = run(&arena.id);
        running.status = RunStatus::Running;
        running.container_id = Some("container".into());
        running.volume_name = Some("volume".into());
        let repo = Arc::new(MemoryDispatcherRepository::new(
            arena,
            vec![running.clone()],
        ));
        let executor = Arc::new(FakeExecutor::new(Arc::clone(&repo), result));
        executor.corrupt_finish();
        let dispatcher = Arc::new(
            Dispatcher::new(
                repo.clone(),
                executor,
                Arc::new(RecordingPublisher {
                    repo: Arc::clone(&repo),
                    fail: Mutex::new(false),
                }),
                Arc::new(FakeRecovery {
                    report: Mutex::new(Some(RecoveryReport {
                        adopted: vec![ContainerHandle {
                            container_id: "container".into(),
                            container_name: format!("arena-run-{}", running.id),
                            run_id: running.id.clone(),
                            arena_id: running.arena_id.clone(),
                            volume_name: Some("volume".into()),
                        }],
                        ..RecoveryReport::default()
                    })),
                }),
                Arc::new(catalog()),
                Arc::new(config()),
                dir.path().join("tasks"),
                EventHub::default(),
                dir.path().join("exports"),
            )
            .with_retry_backoffs(vec![Duration::ZERO]),
        );
        let token = CancellationToken::new();
        let tasks = Arc::clone(&dispatcher).recover_startup(&token).await;
        for task in tasks {
            task.await.unwrap();
        }
        let failed = repo.run(&running.id);
        assert_eq!(failed.status, RunStatus::Failed);
        assert_eq!(failed.error_kind.as_deref(), Some("export_invalid"));
        let retried = repo.run("11111111-2222-4333-8444-555555555555");
        assert_eq!(retried.status, RunStatus::Queued);
        assert_eq!(retried.attempt, 2);
    }

    #[tokio::test]
    async fn restart_requeues_infrastructure_failures_only() {
        let task_run = run("5a4b3c2d-1e0f-4a5b-8c7d-9e0f1a2b3c4d");
        let result = result(&task_run);
        let dir = tempfile::tempdir().unwrap();
        let (prompt, hash) = task_dir(&dir.path().join("tasks"));
        let mut arena = arena(&prompt, &hash);
        arena.status = crate::types::ArenaStatus::Failed;
        let mut infra = run(&arena.id);
        infra.status = RunStatus::Failed;
        infra.attempt = 1;
        infra.error_kind = Some("spec_build".into());
        infra.error_message = Some("stale task".into());
        let mut agent = run(&arena.id);
        agent.id = "22222222-3333-4444-8555-666666666666".into();
        agent.status = RunStatus::Failed;
        agent.attempt = 1;
        agent.error_kind = Some("agent_error".into());
        let repo = Arc::new(MemoryDispatcherRepository::new(
            arena,
            vec![infra.clone(), agent.clone()],
        ));
        let dispatcher = Arc::new(
            Dispatcher::new(
                repo.clone(),
                Arc::new(FakeExecutor::new(Arc::clone(&repo), result)),
                Arc::new(RecordingPublisher {
                    repo: Arc::clone(&repo),
                    fail: Mutex::new(false),
                }),
                Arc::new(FakeRecovery {
                    report: Mutex::new(None),
                }),
                Arc::new(catalog()),
                Arc::new(config()),
                dir.path().join("tasks"),
                EventHub::default(),
                dir.path().join("exports"),
            )
            .with_retry_backoffs(vec![Duration::ZERO]),
        );
        dispatcher
            .requeue_failed_after_restart(&CancellationToken::new())
            .await;
        let retried = repo.run("11111111-2222-4333-8444-555555555555");
        assert_eq!(retried.status, RunStatus::Queued);
        assert_eq!(retried.attempt, 2);
        assert_eq!(repo.run(&agent.id).status, RunStatus::Failed);
        assert_eq!(
            repo.lock().arena.as_ref().unwrap().status,
            crate::types::ArenaStatus::Running,
            "the arena is reopened by the queued retry"
        );
    }

    #[tokio::test]
    async fn result_claiming_a_missing_preview_is_rejected_before_mark_finished() {
        let task_run = run("5a4b3c2d-1e0f-4a5b-8c7d-9e0f1a2b3c4d");
        let mut claimed_result = result(&task_run);
        claimed_result.preview_available = true;
        let harness = harness(claimed_result, vec![Duration::ZERO]);
        let claimed = harness.dispatcher.repo.claim_run().await.unwrap().unwrap();
        let error = harness
            .dispatcher
            .execute_run(&claimed, &CancellationToken::new())
            .await
            .unwrap_err();
        assert_eq!(error.kind, "export_invalid");
        assert!(error.message.contains("preview"), "{}", error.message);
        assert_eq!(
            harness.repo.run(&claimed.id).status,
            RunStatus::Running,
            "mark_finished must not run for a rejected export"
        );
    }

    #[tokio::test]
    async fn mislabeled_exports_are_rejected() {
        let task_run = run("5a4b3c2d-1e0f-4a5b-8c7d-9e0f1a2b3c4d");
        for mutate in [
            |result: &mut ResultV2| result.model_id = "other-model".into(),
            |result: &mut ResultV2| result.scenario = "other-task".into(),
        ] {
            let mut result = result(&task_run);
            mutate(&mut result);
            let harness = harness(result, vec![Duration::ZERO]);
            let claimed = harness.dispatcher.repo.claim_run().await.unwrap().unwrap();
            let error = harness
                .dispatcher
                .execute_run(&claimed, &CancellationToken::new())
                .await
                .unwrap_err();
            assert_eq!(error.kind, "export_invalid");
        }
    }

    #[tokio::test]
    async fn shutdown_after_claim_releases_instead_of_launching() {
        let task_run = run("5a4b3c2d-1e0f-4a5b-8c7d-9e0f1a2b3c4d");
        let harness = harness(result(&task_run), vec![Duration::ZERO]);
        let token = CancellationToken::new();
        harness.repo.cancel_after_claim(token.clone());
        let dispatcher = Arc::clone(&harness.dispatcher);
        let worker_token = token.clone();
        let task = tokio::spawn(async move { dispatcher.run(worker_token).await });
        tokio::time::timeout(Duration::from_secs(2), task)
            .await
            .expect("dispatcher stops")
            .unwrap();
        let run = harness.repo.run("0f1e2d3c-4b5a-6978-8796-a5b4c3d2e1f0");
        assert_eq!(run.status, RunStatus::Queued);
        assert!(harness.repo.order().contains(&"release".to_string()));
        assert!(!harness.repo.order().contains(&"launch".to_string()));
    }
}
