//! Postgres repository for arenas, runs, schedules, tokens and idempotency.
//!
//! All SQL uses the runtime query API (`sqlx::query` / `sqlx::query_as`), never
//! the compile-time checked macros. The workspace therefore builds with no
//! Postgres available; only the integration tests in `tests/queue.rs` need a
//! live database (`TEST_DATABASE_URL`). The single compile-time piece is
//! `sqlx::migrate!`, which embeds the checked-in migration text.
//!
//! Two deliberate choices keep the invariants from the plan enforceable in one
//! place:
//!
//! - Status transitions are guarded by `WHERE status = ...` in the update and
//!   produce [`DbError::InvalidTransition`] when no row matches. Rows are
//!   locked (`FOR UPDATE`) when a transition also has to inspect the arena.
//! - Money crosses the SQL boundary as [`rust_decimal::Decimal`] (`numeric`);
//!   it is converted to `f64` only for the JSON contract, and only when the
//!   value is representable. Unknown values stay `None`, never `0`.

use base64::Engine as _;
use rust_decimal::prelude::ToPrimitive;
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use sqlx::postgres::{PgPool, PgPoolOptions, Postgres};
use sqlx::{FromRow, Transaction};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;
use time::format_description::FormatItem;
use time::macros::format_description;
use time::{OffsetDateTime, UtcOffset};
use uuid::Uuid;

use crate::types::{
    AgentStatus, Arena, ArenaStatus, BuildStatus, ExportState, PreviewStatus, Run, RunStatus,
};

/// A run token lives until the run deadline plus this grace period, so a slow
/// final provider call cannot fail *after* the worker has already produced its
/// terminal artifacts.
pub const RUN_TOKEN_GRACE_SECS: u64 = 5 * 60;

/// Bounded export-id collision retries. Each retry waits exactly 1 ms (plan
/// Task 1.1); eight attempts survive a whole millisecond of concurrent creates.
pub const MAX_EXPORT_ID_ATTEMPTS: usize = 8;

/// Observable count of export-id collision retries, used by the integration
/// tests to prove the warning/retry path ran. Process-local and monotonic.
static EXPORT_ID_RETRIES: AtomicU64 = AtomicU64::new(0);

/// Number of export-id collisions observed since process start.
#[doc(hidden)]
pub fn export_id_retry_count() -> u64 {
    EXPORT_ID_RETRIES.load(Ordering::Relaxed)
}

/// Reset the observable retry counter. Test-only; production never calls this.
#[doc(hidden)]
pub fn reset_export_id_retry_count() {
    EXPORT_ID_RETRIES.store(0, Ordering::Relaxed);
}

fn note_export_id_retry(attempt: usize, arena_id: Uuid, run_id: Uuid, export_id: &str) {
    EXPORT_ID_RETRIES.fetch_add(1, Ordering::Relaxed);
    tracing::warn!(
        attempt = attempt + 1,
        %arena_id,
        %run_id,
        export_run_id = %export_id,
        "export run id collision; retrying in 1 ms"
    );
}

/// Maximum page size for [`ArenaRepository::list_arenas`].
pub const MAX_LIST_LIMIT: i64 = 200;
/// Fail-safe cap so a malformed request cannot enqueue unbounded rows.
pub const MAX_REPETITIONS: u32 = 1000;
/// Fail-safe cap on distinct models per arena.
pub const MAX_MODELS: usize = 100;

/// RFC3339 UTC with exactly three fractional digits, as used on the wire.
const WIRE_TS: &[FormatItem<'static>] =
    format_description!("[year]-[month]-[day]T[hour]:[minute]:[second].[subsecond digits:3]Z");

/// Public run id timestamp: `YYYY-MM-DDTHH-MM-SS-mmmZ`.
const RUN_ID_TS: &[FormatItem<'static>] =
    format_description!("[year]-[month]-[day]T[hour]-[minute]-[second]-[subsecond digits:3]Z");

// SQL is assembled from compile-time literals only; no user input is ever
// concatenated. `sqlx` 0.9 refuses runtime-built SQL strings by default, so the
// macros below keep every query a `&'static str`.
macro_rules! arena_columns {
    () => {
        "id, name, task_id, task_version, task_prompt, prompt_sha256, catalog_version, \
         config, status, created_at, started_at, finished_at, total_cost_usd, error"
    };
}

macro_rules! run_columns {
    () => {
        "id, arena_id, export_run_id, provider_id, model_id, reasoning, max_output_tokens, \
         repetition, attempt, status, agent_status, build_status, preview_status, created_at, \
         started_at, finished_at, queue_ms, agent_ms, install_ms, build_ms, screenshot_ms, \
         tokens, cost_usd, tool_stats, error_kind, error_message, container_id, volume_name, \
         export_state, preview_available, retry_of"
    };
}

macro_rules! select_arenas {
    ($tail:literal) => {
        concat!("SELECT ", arena_columns!(), " ", $tail)
    };
}

macro_rules! select_runs {
    ($tail:literal) => {
        concat!("SELECT ", run_columns!(), " ", $tail)
    };
}

macro_rules! update_runs_returning {
    ($prefix:literal) => {
        concat!($prefix, " RETURNING ", run_columns!())
    };
}

/// Qualifies every run column with `r.`. Required when a CTE in `FROM` also has
/// an `id` column (`FOR UPDATE SKIP LOCKED` claim).
macro_rules! run_columns_qualified {
    () => {
        "r.id, r.arena_id, r.export_run_id, r.provider_id, r.model_id, r.reasoning, \
         r.max_output_tokens, r.repetition, r.attempt, r.status, r.agent_status, \
         r.build_status, r.preview_status, r.created_at, r.started_at, r.finished_at, \
         r.queue_ms, r.agent_ms, r.install_ms, r.build_ms, r.screenshot_ms, r.tokens, \
         r.cost_usd, r.tool_stats, r.error_kind, r.error_message, r.container_id, \
         r.volume_name, r.export_state, r.preview_available, r.retry_of"
    };
}

/// One provider/model/reasoning combination requested for an arena.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NewRun {
    pub provider_id: String,
    pub model_id: String,
    /// Requested level. `create_arena` persists the effective (clamped) level
    /// in `runs.reasoning`; this value remains part of the idempotency hash.
    pub reasoning: String,
    /// Model-declared reasoning levels resolved by the API from the catalog.
    /// `None` (or an all-unknown list) leaves `reasoning` unchanged.
    #[serde(default)]
    pub reasoning_levels: Option<Vec<String>>,
    /// Per-run completion cap enforced by the LLM proxy.
    #[serde(default = "default_max_output_tokens")]
    pub max_output_tokens: u32,
}

/// Default completion cap used when an API request omits `maxOutputTokens`.
pub const DEFAULT_MAX_OUTPUT_TOKENS: u32 = 16_384;

fn default_max_output_tokens() -> u32 {
    DEFAULT_MAX_OUTPUT_TOKENS
}

/// Input for [`ArenaRepository::create_arena`].
///
/// This is the canonical request body used for the idempotency hash. Field
/// order is part of that hash; do not reorder fields without accepting that
/// existing idempotency keys stop matching.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NewArena {
    pub name: String,
    pub task_id: String,
    pub task_version: u32,
    pub task_prompt: String,
    pub prompt_sha256: String,
    pub catalog_version: Option<String>,
    pub config: serde_json::Value,
    pub models: Vec<NewRun>,
    pub repetitions: u32,
    /// Stored inside `config.maxCostUsd`; there is no dedicated column.
    pub max_cost_usd: Option<Decimal>,
}

/// Result of an idempotent create.
#[derive(Debug, Clone, PartialEq)]
pub enum CreateArenaOutcome {
    /// A new arena (and its runs) was inserted.
    Created { arena: Arena, runs: Vec<Run> },
    /// The same idempotency key and request hash already created this arena.
    Replayed { arena: Arena, runs: Vec<Run> },
}

impl CreateArenaOutcome {
    pub fn arena(&self) -> &Arena {
        match self {
            Self::Created { arena, .. } | Self::Replayed { arena, .. } => arena,
        }
    }

    pub fn runs(&self) -> &[Run] {
        match self {
            Self::Created { runs, .. } | Self::Replayed { runs, .. } => runs,
        }
    }

    pub fn was_replayed(&self) -> bool {
        matches!(self, Self::Replayed { .. })
    }
}

/// Opaque keyset cursor for [`ArenaRepository::list_arenas`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ArenaCursor {
    pub created_at: OffsetDateTime,
    pub id: Uuid,
}

/// Container identity recorded on a running run.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RunContainerRef<'a> {
    pub container_id: &'a str,
    pub volume_name: &'a str,
}

/// Terminal data for [`ArenaRepository::mark_finished`].
///
/// Durations are optional because a worker phase can legitimately be absent
/// (for example when the agent failed before the build started). `None` keeps
/// the previously recorded value rather than writing a fabricated zero.
#[derive(Debug, Clone, PartialEq)]
pub struct RunFinish {
    pub agent_status: AgentStatus,
    pub build_status: BuildStatus,
    pub preview_status: PreviewStatus,
    pub preview_available: bool,
    pub finished_at: OffsetDateTime,
    pub queue_ms: Option<u64>,
    pub agent_ms: Option<u64>,
    pub install_ms: Option<u64>,
    pub build_ms: Option<u64>,
    pub screenshot_ms: Option<u64>,
    pub tokens: Option<serde_json::Value>,
    pub cost_usd: Option<Decimal>,
    pub tool_stats: Option<serde_json::Value>,
    pub error_kind: Option<String>,
    pub error_message: Option<String>,
}

/// Plaintext run token plus its expiry. Only the hash is stored; `Debug` never
/// prints the secret.
#[derive(Clone, PartialEq, Eq)]
pub struct RunToken {
    pub token: String,
    pub expires_at: OffsetDateTime,
}

impl std::fmt::Debug for RunToken {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RunToken")
            .field("token", &"[redacted]")
            .field("expires_at", &self.expires_at)
            .finish()
    }
}

/// Repository failures. These are stable enough for the API layer to map to
/// HTTP status codes, but never carry tokens, request bodies or connection
/// strings.
#[derive(Debug, thiserror::Error)]
pub enum DbError {
    #[error("database error: {0}")]
    Sqlx(#[from] sqlx::Error),
    #[error("database migration failed: {0}")]
    Migrate(#[from] sqlx::migrate::MigrateError),
    #[error("database connection failed: {0}")]
    Connect(String),
    #[error("arena {0} not found")]
    ArenaNotFound(Uuid),
    #[error("run {0} not found")]
    RunNotFound(Uuid),
    #[error("invalid {entity} transition for {id}: {from} -> {to}")]
    InvalidTransition {
        entity: &'static str,
        id: Uuid,
        from: String,
        to: &'static str,
    },
    #[error("idempotency key was already used with a different request body")]
    Conflict,
    #[error("run token is invalid")]
    InvalidToken,
    #[error("run token has expired")]
    TokenExpired,
    #[error("run token was revoked")]
    TokenRevoked,
    #[error("run {0} is already terminal; a run token cannot be used")]
    TokenRunTerminal(Uuid),
    #[error("invalid input: {0}")]
    InvalidInput(String),
    #[error("column {0} contains a value outside the contract range")]
    InvalidRow(&'static str),
    #[error("unknown {0} status in database: {1}")]
    InvalidStatus(&'static str, String),
    #[error("export run id still collided after {0} attempts")]
    ExportIdCollision(usize),
    #[error("operating system entropy is unavailable: {0}")]
    Entropy(getrandom::Error),
    #[error("json error: {0}")]
    Json(#[from] serde_json::Error),
    #[error("timestamp error: {0}")]
    Time(#[from] time::error::Format),
}

impl From<getrandom::Error> for DbError {
    fn from(error: getrandom::Error) -> Self {
        Self::Entropy(error)
    }
}

/// Postgres-backed arena repository.
#[derive(Clone)]
pub struct ArenaRepository {
    pool: PgPool,
}

impl ArenaRepository {
    /// Connect with a bounded pool. The URL may contain a password; it is never
    /// logged by this module.
    pub async fn connect(url: &str) -> Result<Self, DbError> {
        let pool = PgPoolOptions::new()
            .max_connections(16)
            .acquire_timeout(Duration::from_secs(10))
            .connect(url)
            .await
            .map_err(|error| DbError::Connect(redact_connection_url(&error.to_string(), url)))?;
        Ok(Self { pool })
    }

    /// Apply the checked-in migrations. `sqlx` records versions in
    /// `_sqlx_migrations`, so this is safe to call on every startup.
    pub async fn migrate(&self) -> Result<(), DbError> {
        sqlx::migrate!("./migrations").run(&self.pool).await?;
        Ok(())
    }

    /// Exposed for health checks and integration-test fixtures. Callers must not
    /// use it to bypass transition guards.
    pub fn pool(&self) -> &PgPool {
        &self.pool
    }

    /// Cheap liveness probe for `/api/health`.
    ///
    /// `SELECT 1` goes through the pool, so a dead database or an exhausted
    /// pool surfaces here instead of at the next request handler.
    pub async fn ping(&self) -> Result<(), DbError> {
        sqlx::query("SELECT 1").execute(&self.pool).await?;
        Ok(())
    }

    /// Number of runs waiting for the dispatcher.
    ///
    /// Operators can see a growing queue when the dispatcher is stopped or
    /// unhealthy.
    pub async fn queue_depth(&self) -> Result<u64, DbError> {
        let depth: i64 = sqlx::query_scalar("SELECT count(*) FROM runs WHERE status = 'queued'")
            .fetch_one(&self.pool)
            .await?;
        u64::try_from(depth).map_err(|_| DbError::InvalidRow("queue depth"))
    }

    /// Create an arena and all of its runs in one transaction.
    ///
    /// Export ids are generated from the task id plus the current millisecond.
    /// If another transaction owns that id, this waits 1 ms and retries the
    /// entire transaction (a failed `INSERT` aborts a Postgres transaction, so
    /// a per-row retry is not possible without savepoints).
    pub async fn create_arena(
        &self,
        new: NewArena,
        idempotency_key: Option<&str>,
    ) -> Result<CreateArenaOutcome, DbError> {
        self.create_arena_at(new, idempotency_key, OffsetDateTime::now_utc())
            .await
    }

    /// Deterministic-clock variant of [`Self::create_arena`].
    ///
    /// Exposed for the collision/replay tests; production code uses
    /// [`Self::create_arena`].
    #[doc(hidden)]
    pub async fn create_arena_at(
        &self,
        new: NewArena,
        idempotency_key: Option<&str>,
        base_now: OffsetDateTime,
    ) -> Result<CreateArenaOutcome, DbError> {
        new.validate()?;
        let request_hash = new.request_hash()?;
        let config = new.effective_config()?;

        if let Some(key) = idempotency_key {
            if let Some(existing) = self.lookup_idempotency(key).await? {
                return self.finish_replay(existing, &request_hash).await;
            }
        }

        let plans = new.planned_runs();
        let mut now = base_now;
        for attempt in 0..MAX_EXPORT_ID_ATTEMPTS {
            let arena_id = Uuid::new_v4();
            let created_at = truncate_to_millis(now);
            let mut tx = self.pool.begin().await?;

            sqlx::query(
                "INSERT INTO arenas \
                 (id, name, task_id, task_version, task_prompt, prompt_sha256, catalog_version, \
                  config, status, created_at) \
                 VALUES ($1, $2, $3, $4, $5, $6, $7, $8, 'queued', $9)",
            )
            .bind(arena_id)
            .bind(&new.name)
            .bind(&new.task_id)
            .bind(i32::try_from(new.task_version).map_err(|_| {
                DbError::InvalidInput("task_version does not fit a Postgres int".into())
            })?)
            .bind(&new.task_prompt)
            .bind(&new.prompt_sha256)
            .bind(&new.catalog_version)
            .bind(&config)
            .bind(created_at)
            .execute(&mut *tx)
            .await?;

            let mut collision = false;
            for (index, plan) in plans.iter().enumerate() {
                let export_run_id = export_run_id(
                    &new.task_id,
                    created_at + time::Duration::milliseconds(index as i64),
                )?;
                let run_id = Uuid::new_v4();
                let insert = sqlx::query(
                    "INSERT INTO runs \
                     (id, arena_id, export_run_id, provider_id, model_id, reasoning, \
                      max_output_tokens, repetition, attempt, status, created_at, export_state, \
                      preview_available) \
                     VALUES ($1, $2, $3, $4, $5, $6, $7, $8, 1, 'queued', $9, 'pending', false)",
                )
                .bind(run_id)
                .bind(arena_id)
                .bind(&export_run_id)
                .bind(&plan.provider_id)
                .bind(&plan.model_id)
                .bind(&plan.reasoning)
                .bind(i32::try_from(plan.max_output_tokens).map_err(|_| {
                    DbError::InvalidInput("max_output_tokens does not fit a Postgres int".into())
                })?)
                .bind(i32::try_from(plan.repetition).map_err(|_| {
                    DbError::InvalidInput("repetition does not fit a Postgres int".into())
                })?)
                .bind(created_at)
                .execute(&mut *tx)
                .await;
                match insert {
                    Ok(_) => {}
                    Err(error) if is_export_id_conflict(&error) => {
                        note_export_id_retry(attempt, arena_id, run_id, &export_run_id);
                        collision = true;
                        break;
                    }
                    Err(error) => return Err(error.into()),
                }
            }

            if collision {
                tx.rollback().await?;
                tokio::time::sleep(Duration::from_millis(1)).await;
                // The whole attempt batch shared a millisecond range. Skip
                // past the range we just tried so a multi-run arena cannot
                // collide with the previous arena's later runs on every retry.
                let advance = i64::try_from(plans.len()).unwrap_or(1).max(1) + 1;
                now = (now + time::Duration::milliseconds(advance)).max(OffsetDateTime::now_utc());
                continue;
            }

            if let Some(key) = idempotency_key {
                let insert = sqlx::query(
                    "INSERT INTO idempotency_keys (key, request_hash, arena_id, created_at) \
                     VALUES ($1, $2, $3, $4)",
                )
                .bind(key)
                .bind(&request_hash)
                .bind(arena_id)
                .bind(created_at)
                .execute(&mut *tx)
                .await;
                match insert {
                    Ok(_) => {}
                    Err(error) if is_unique_violation(&error) => {
                        // A concurrent request with the same key won. Re-read
                        // it after rollback and resolve replay/conflict.
                        tx.rollback().await?;
                        let existing = self
                            .lookup_idempotency(key)
                            .await?
                            .ok_or(DbError::Conflict)?;
                        return self.finish_replay(existing, &request_hash).await;
                    }
                    Err(error) => return Err(error.into()),
                }
            }

            tx.commit().await?;
            let arena = self.get_arena(arena_id).await?;
            let runs = self.runs_for_arena(arena_id).await?;
            return Ok(CreateArenaOutcome::Created { arena, runs });
        }

        Err(DbError::ExportIdCollision(MAX_EXPORT_ID_ATTEMPTS))
    }

    async fn lookup_idempotency(&self, key: &str) -> Result<Option<(String, Uuid)>, DbError> {
        let row: Option<(String, Uuid)> =
            sqlx::query_as("SELECT request_hash, arena_id FROM idempotency_keys WHERE key = $1")
                .bind(key)
                .fetch_optional(&self.pool)
                .await?;
        Ok(row)
    }

    async fn finish_replay(
        &self,
        (stored_hash, arena_id): (String, Uuid),
        request_hash: &str,
    ) -> Result<CreateArenaOutcome, DbError> {
        if stored_hash != request_hash {
            return Err(DbError::Conflict);
        }
        let arena = self.get_arena(arena_id).await?;
        let runs = self.runs_for_arena(arena_id).await?;
        Ok(CreateArenaOutcome::Replayed { arena, runs })
    }

    pub async fn get_arena(&self, arena_id: Uuid) -> Result<Arena, DbError> {
        let row: Option<DbArena> = sqlx::query_as(select_arenas!("FROM arenas WHERE id = $1"))
            .bind(arena_id)
            .fetch_optional(&self.pool)
            .await?;
        row.ok_or(DbError::ArenaNotFound(arena_id))?.into_contract()
    }

    /// Newest-first keyset pagination. A cursor of the last returned arena is
    /// passed back unchanged; the tuple comparison keeps ordering stable even
    /// when several arenas share a millisecond.
    pub async fn list_arenas(
        &self,
        limit: i64,
        cursor: Option<ArenaCursor>,
    ) -> Result<Vec<Arena>, DbError> {
        if limit <= 0 {
            return Err(DbError::InvalidInput(
                "list limit must be greater than zero".into(),
            ));
        }
        let limit = limit.min(MAX_LIST_LIMIT);
        let rows: Vec<DbArena> = sqlx::query_as(select_arenas!(
            "FROM arenas \
             WHERE ($2::timestamptz IS NULL OR (created_at, id) < ($2, $3::uuid)) \
             ORDER BY created_at DESC, id DESC LIMIT $1"
        ))
        .bind(limit)
        .bind(cursor.map(|c| c.created_at))
        .bind(cursor.map(|c| c.id))
        .fetch_all(&self.pool)
        .await?;
        rows.into_iter().map(DbArena::into_contract).collect()
    }

    pub async fn get_run(&self, run_id: Uuid) -> Result<Run, DbError> {
        let row: Option<DbRun> = sqlx::query_as(select_runs!("FROM runs WHERE id = $1"))
            .bind(run_id)
            .fetch_optional(&self.pool)
            .await?;
        row.ok_or(DbError::RunNotFound(run_id))?.into_contract()
    }

    pub async fn runs_for_arena(&self, arena_id: Uuid) -> Result<Vec<Run>, DbError> {
        let rows: Vec<DbRun> = sqlx::query_as(select_runs!(
            "FROM runs WHERE arena_id = $1 \
             ORDER BY repetition ASC, provider_id ASC, model_id ASC, attempt ASC"
        ))
        .bind(arena_id)
        .fetch_all(&self.pool)
        .await?;
        rows.into_iter().map(DbRun::into_contract).collect()
    }

    /// Claim the oldest queued run with `FOR UPDATE SKIP LOCKED`.
    ///
    /// The update is part of the same transaction as the candidate selection,
    /// so two dispatchers can never claim the same row. `queue_ms` records how
    /// long the run waited before it started.
    pub async fn claim_run(&self) -> Result<Option<Run>, DbError> {
        let mut tx = self.pool.begin().await?;
        let row: Option<DbRun> = sqlx::query_as(concat!(
            "WITH candidate AS ( \
                 SELECT r.id FROM runs AS r \
                 JOIN arenas AS a ON a.id = r.arena_id \
                 WHERE r.status = 'queued' AND a.status IN ('queued', 'running') \
                 ORDER BY r.created_at ASC, r.id ASC \
                 FOR UPDATE OF r SKIP LOCKED LIMIT 1 \
             ) \
             UPDATE runs AS r SET status = 'starting', \
                 queue_ms = GREATEST(0, (EXTRACT(EPOCH FROM (now() - r.created_at)) * 1000)::bigint) \
             FROM candidate WHERE r.id = candidate.id \
             RETURNING ",
            run_columns_qualified!()
        ))
        .fetch_optional(&mut *tx)
        .await?;
        let Some(row) = row else {
            tx.commit().await?;
            return Ok(None);
        };
        let run = row.into_contract()?;
        let arena_id =
            Uuid::parse_str(&run.arena_id).map_err(|_| DbError::InvalidRow("arena_id"))?;
        sqlx::query(
            "UPDATE arenas SET status = 'running', started_at = COALESCE(started_at, now()) \
             WHERE id = $1 AND status = 'queued'",
        )
        .bind(arena_id)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(Some(run))
    }

    /// Promote a `starting` run whose artifacts were recovered from a volume
    /// after its container was already gone. No live container exists, so the
    /// container id stays NULL; `started_at` is still recorded so Batch 5 can
    /// terminalize the run.
    pub async fn mark_running_recovered(
        &self,
        run_id: Uuid,
        volume_name: &str,
    ) -> Result<Run, DbError> {
        if volume_name.trim().is_empty() {
            return Err(DbError::InvalidInput(
                "recovered volume name must not be empty".into(),
            ));
        }
        let row: Option<DbRun> = sqlx::query_as(update_runs_returning!(
            "UPDATE runs SET status = 'running', \
                 started_at = COALESCE(started_at, now()), volume_name = $2 \
             WHERE id = $1 AND status = 'starting'"
        ))
        .bind(run_id)
        .bind(volume_name)
        .fetch_optional(&self.pool)
        .await?;
        match row {
            Some(row) => row.into_contract(),
            None => {
                let from = self.current_run_status(run_id).await?;
                Err(invalid_transition("run", run_id, from, "running"))
            }
        }
    }

    /// `starting -> running`, recording the container identity.
    pub async fn mark_running(
        &self,
        run_id: Uuid,
        container: RunContainerRef<'_>,
    ) -> Result<Run, DbError> {
        let row: Option<DbRun> = sqlx::query_as(update_runs_returning!(
            "UPDATE runs SET status = 'running', \
                 started_at = COALESCE(started_at, now()), \
                 container_id = $2, volume_name = $3 \
             WHERE id = $1 AND status = 'starting'"
        ))
        .bind(run_id)
        .bind(container.container_id)
        .bind(container.volume_name)
        .fetch_optional(&self.pool)
        .await?;
        match row {
            Some(row) => row.into_contract(),
            None => {
                let from = self.current_run_status(run_id).await?;
                Err(invalid_transition("run", run_id, from, "running"))
            }
        }
    }

    /// `running -> finished`. The caller must supply a terminal agent status,
    /// the build result and the preview result; agent/build failures are
    /// benchmark results, not infrastructure failures.
    pub async fn mark_finished(&self, run_id: Uuid, finish: RunFinish) -> Result<Run, DbError> {
        if finish.agent_status == AgentStatus::Completed && finish.error_kind.is_some() {
            return Err(DbError::InvalidInput(
                "a completed run cannot carry an error_kind".into(),
            ));
        }
        let queue_ms = to_i64_opt(finish.queue_ms, "queue_ms")?;
        let agent_ms = to_i64_opt(finish.agent_ms, "agent_ms")?;
        let install_ms = to_i64_opt(finish.install_ms, "install_ms")?;
        let build_ms = to_i64_opt(finish.build_ms, "build_ms")?;
        let screenshot_ms = to_i64_opt(finish.screenshot_ms, "screenshot_ms")?;

        let mut tx = self.pool.begin().await?;
        let row: Option<DbRun> = sqlx::query_as(update_runs_returning!(
            "UPDATE runs SET status = 'finished', agent_status = $2, build_status = $3, \
                 preview_status = $4, finished_at = $5, \
                 queue_ms = COALESCE($6, queue_ms), agent_ms = COALESCE($7, agent_ms), \
                 install_ms = COALESCE($8, install_ms), build_ms = COALESCE($9, build_ms), \
                 screenshot_ms = COALESCE($10, screenshot_ms), \
                 tokens = COALESCE($11, tokens), cost_usd = COALESCE($12, cost_usd), \
                 tool_stats = COALESCE($13, tool_stats), \
                 error_kind = $14, error_message = $15, preview_available = $16 \
             WHERE id = $1 AND status = 'running'"
        ))
        .bind(run_id)
        .bind(agent_status_str(finish.agent_status))
        .bind(build_status_str(finish.build_status))
        .bind(preview_status_str(finish.preview_status))
        .bind(finish.finished_at)
        .bind(queue_ms)
        .bind(agent_ms)
        .bind(install_ms)
        .bind(build_ms)
        .bind(screenshot_ms)
        .bind(finish.tokens)
        .bind(finish.cost_usd)
        .bind(finish.tool_stats)
        .bind(finish.error_kind)
        .bind(finish.error_message)
        .bind(finish.preview_available)
        .fetch_optional(&mut *tx)
        .await?;
        let Some(row) = row else {
            let from = run_status_tx(&mut tx, run_id).await?;
            return Err(invalid_transition("run", run_id, from, "finished"));
        };
        let run = row.into_contract()?;
        let arena_id =
            Uuid::parse_str(&run.arena_id).map_err(|_| DbError::InvalidRow("arena_id"))?;
        revoke_tokens_tx(&mut tx, run_id, finish.finished_at).await?;
        refresh_arena_tx(&mut tx, arena_id).await?;
        tx.commit().await?;
        Ok(run)
    }

    /// `starting|running -> failed`. Infrastructure failures only: container
    /// start, worker crash, exhausted archive/upload retries.
    pub async fn mark_failed(
        &self,
        run_id: Uuid,
        error_kind: &str,
        error_message: &str,
    ) -> Result<Run, DbError> {
        if error_kind.trim().is_empty() {
            return Err(DbError::InvalidInput("error_kind must not be empty".into()));
        }
        let now = OffsetDateTime::now_utc();
        let mut tx = self.pool.begin().await?;
        let row: Option<DbRun> = sqlx::query_as(update_runs_returning!(
            "UPDATE runs SET status = 'failed', error_kind = $2, error_message = $3, \
                 finished_at = $4 \
             WHERE id = $1 AND status IN ('starting', 'running')"
        ))
        .bind(run_id)
        .bind(error_kind)
        .bind(error_message)
        .bind(now)
        .fetch_optional(&mut *tx)
        .await?;
        let Some(row) = row else {
            let from = run_status_tx(&mut tx, run_id).await?;
            return Err(invalid_transition("run", run_id, from, "failed"));
        };
        let run = row.into_contract()?;
        let arena_id =
            Uuid::parse_str(&run.arena_id).map_err(|_| DbError::InvalidRow("arena_id"))?;
        revoke_tokens_tx(&mut tx, run_id, now).await?;
        refresh_arena_tx(&mut tx, arena_id).await?;
        tx.commit().await?;
        Ok(run)
    }

    /// Cancel one queued/starting/running run.
    pub async fn cancel_run(&self, run_id: Uuid) -> Result<Run, DbError> {
        let now = OffsetDateTime::now_utc();
        let mut tx = self.pool.begin().await?;
        let row: Option<DbRun> = sqlx::query_as(update_runs_returning!(
            "UPDATE runs SET status = 'cancelled', \
                 agent_status = COALESCE(agent_status, 'cancelled'), \
                 build_status = COALESCE(build_status, 'not_run'), \
                 preview_status = COALESCE(preview_status, 'not_run'), finished_at = $2 \
             WHERE id = $1 AND status IN ('queued', 'starting', 'running')"
        ))
        .bind(run_id)
        .bind(now)
        .fetch_optional(&mut *tx)
        .await?;
        let Some(row) = row else {
            let from = run_status_tx(&mut tx, run_id).await?;
            return Err(invalid_transition("run", run_id, from, "cancelled"));
        };
        let run = row.into_contract()?;
        let arena_id =
            Uuid::parse_str(&run.arena_id).map_err(|_| DbError::InvalidRow("arena_id"))?;
        revoke_tokens_tx(&mut tx, run_id, now).await?;
        refresh_arena_tx(&mut tx, arena_id).await?;
        tx.commit().await?;
        Ok(run)
    }

    /// Cancel an arena and every run that has not reached a terminal state.
    pub async fn cancel_arena(&self, arena_id: Uuid) -> Result<Arena, DbError> {
        let now = OffsetDateTime::now_utc();
        let mut tx = self.pool.begin().await?;
        // Lock order is run rows first, then the arena row. `mark_finished`,
        // `mark_failed`, `cancel_run`, `claim_run` and `retry_run` all follow
        // the same order, so a concurrent cancel cannot deadlock with them.
        cancel_active_runs_tx(&mut tx, arena_id, now).await?;
        revoke_arena_tokens_tx(&mut tx, arena_id, now).await?;
        let updated = sqlx::query(
            "UPDATE arenas SET status = 'cancelled', finished_at = $2 \
             WHERE id = $1 AND status IN ('queued', 'running')",
        )
        .bind(arena_id)
        .bind(now)
        .execute(&mut *tx)
        .await?;
        if updated.rows_affected() == 0 {
            let status: Option<String> =
                sqlx::query_scalar("SELECT status FROM arenas WHERE id = $1")
                    .bind(arena_id)
                    .fetch_optional(&mut *tx)
                    .await?;
            let Some(status) = status else {
                return Err(DbError::ArenaNotFound(arena_id));
            };
            return Err(invalid_transition("arena", arena_id, status, "cancelled"));
        }
        // A concurrent retry can insert a queued attempt between the first run
        // update and the arena update. The arena row is now locked, so a second
        // pass closes that window; any retry that was already committed before
        // this transaction got the arena lock is cancelled here, and any retry
        // that waits for the lock will see `cancelled` and reopen explicitly.
        cancel_active_runs_tx(&mut tx, arena_id, now).await?;
        revoke_arena_tokens_tx(&mut tx, arena_id, now).await?;
        tx.commit().await?;
        self.get_arena(arena_id).await
    }

    /// Create a new attempt for a failed/cancelled run.
    ///
    /// The new row uses `attempt = previous.attempt + 1`, `retry_of` pointing at
    /// the previous run and a fresh export id.
    ///
    /// A failed, cancelled or finished arena is reopened as `running` because a
    /// new queued attempt exists. This is an explicit admin retry extension,
    /// not a legal first-attempt transition; the terminal -> running reopen is
    /// only reachable through this method.
    pub async fn retry_run(&self, run_id: Uuid) -> Result<Run, DbError> {
        for attempt_index in 0..MAX_EXPORT_ID_ATTEMPTS {
            let mut tx = self.pool.begin().await?;
            let previous: Option<DbRun> =
                sqlx::query_as(select_runs!("FROM runs WHERE id = $1 FOR UPDATE"))
                    .bind(run_id)
                    .fetch_optional(&mut *tx)
                    .await?;
            let Some(previous) = previous else {
                return Err(DbError::RunNotFound(run_id));
            };
            let previous = previous.into_contract()?;
            if previous.status != RunStatus::Failed && previous.status != RunStatus::Cancelled {
                return Err(invalid_transition(
                    "run",
                    run_id,
                    run_status_str(previous.status).to_string(),
                    "queued(retry)",
                ));
            }
            let previous_arena =
                Uuid::parse_str(&previous.arena_id).map_err(|_| DbError::InvalidRow("arena_id"))?;
            let arena_status: Option<String> =
                sqlx::query_scalar("SELECT status FROM arenas WHERE id = $1 FOR UPDATE")
                    .bind(previous_arena)
                    .fetch_optional(&mut *tx)
                    .await?;
            let Some(arena_status) = arena_status else {
                return Err(DbError::ArenaNotFound(previous_arena));
            };

            let scenario = crate::types::scenario_from_run_id(&previous.export_run_id)
                .ok_or_else(|| DbError::InvalidRow("export_run_id"))?;
            let now = truncate_to_millis(OffsetDateTime::now_utc());
            let export_id = export_run_id(scenario, now)?;
            let attempt = previous
                .attempt
                .checked_add(1)
                .ok_or_else(|| DbError::InvalidInput("attempt number overflowed".into()))?;
            let new_id = Uuid::new_v4();
            let insert = sqlx::query(
                "INSERT INTO runs \
                 (id, arena_id, export_run_id, provider_id, model_id, reasoning, \
                  max_output_tokens, repetition, attempt, status, created_at, export_state, \
                  preview_available, retry_of) \
                 VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, 'queued', $10, 'pending', false, \
                  $11)",
            )
            .bind(new_id)
            .bind(previous_arena)
            .bind(&export_id)
            .bind(&previous.provider_id)
            .bind(&previous.model_id)
            .bind(&previous.reasoning)
            .bind(
                i32::try_from(previous.max_output_tokens)
                    .map_err(|_| DbError::InvalidRow("max_output_tokens"))?,
            )
            .bind(
                i32::try_from(previous.repetition)
                    .map_err(|_| DbError::InvalidRow("repetition"))?,
            )
            .bind(i32::try_from(attempt).map_err(|_| DbError::InvalidRow("attempt"))?)
            .bind(now)
            .bind(run_id)
            .execute(&mut *tx)
            .await;
            match insert {
                Ok(_) => {}
                Err(error) if is_export_id_conflict(&error) => {
                    note_export_id_retry(attempt_index, previous_arena, new_id, &export_id);
                    tx.rollback().await?;
                    tokio::time::sleep(Duration::from_millis(1)).await;
                    continue;
                }
                Err(error) if is_retry_conflict(&error) => {
                    tx.rollback().await?;
                    return Err(DbError::Conflict);
                }
                Err(error) => return Err(error.into()),
            }

            if matches!(arena_status.as_str(), "finished" | "failed" | "cancelled") {
                sqlx::query(
                    "UPDATE arenas SET status = 'running', finished_at = NULL, error = NULL \
                     WHERE id = $1",
                )
                .bind(previous_arena)
                .execute(&mut *tx)
                .await?;
            }

            tx.commit().await?;
            return self.get_run(new_id).await;
        }
        Err(DbError::ExportIdCollision(MAX_EXPORT_ID_ATTEMPTS))
    }

    /// Runs that may still have a live container (`starting`/`running`).
    ///
    /// The queue recovery pass uses this list and matches containers by label.
    pub async fn recover(&self) -> Result<Vec<Run>, DbError> {
        let rows: Vec<DbRun> = sqlx::query_as(select_runs!(
            "FROM runs WHERE status IN ('starting', 'running') \
             ORDER BY created_at ASC, id ASC"
        ))
        .fetch_all(&self.pool)
        .await?;
        rows.into_iter().map(DbRun::into_contract).collect()
    }

    /// Failed runs eligible for an automatic infrastructure retry.
    ///
    /// Only explicitly infrastructure error kinds are returned; agent/build
    /// failures are benchmark results and must never be retried. A cancelled
    /// arena is excluded even if a run failed before the cancel landed.
    pub async fn retryable_failed_runs(
        &self,
        max_attempt: u32,
        error_kinds: &[String],
    ) -> Result<Vec<Run>, DbError> {
        let max_attempt = i32::try_from(max_attempt)
            .map_err(|_| DbError::InvalidInput("max_attempt does not fit a Postgres int".into()))?;
        let rows: Vec<DbRun> = sqlx::query_as(concat!(
            "SELECT ",
            run_columns_qualified!(),
            " FROM runs AS r JOIN arenas AS a ON a.id = r.arena_id \
             WHERE r.status = 'failed' AND r.attempt < $1 \
             AND a.status <> 'cancelled' AND r.error_kind = ANY($2) \
             ORDER BY r.created_at ASC, r.id ASC"
        ))
        .bind(max_attempt)
        .bind(error_kinds.to_vec())
        .fetch_all(&self.pool)
        .await?;
        rows.into_iter().map(DbRun::into_contract).collect()
    }

    /// Return a claimed-but-not-launched run to the queue.
    ///
    /// Used when shutdown wins the race after [`Self::claim_run`] but before a
    /// container exists. No container identity is ever written by the claim, so
    /// the released row cannot point at an orphan.
    pub async fn release_claim(&self, run_id: Uuid) -> Result<Run, DbError> {
        let mut tx = self.pool.begin().await?;
        let row: Option<DbRun> = sqlx::query_as(update_runs_returning!(
            "UPDATE runs SET status = 'queued', queue_ms = NULL, started_at = NULL, \
                 container_id = NULL, volume_name = NULL \
             WHERE id = $1 AND status = 'starting'"
        ))
        .bind(run_id)
        .fetch_optional(&mut *tx)
        .await?;
        let Some(row) = row else {
            let from = run_status_tx(&mut tx, run_id).await?;
            return Err(invalid_transition("run", run_id, from, "queued"));
        };
        let run = row.into_contract()?;
        let arena_id =
            Uuid::parse_str(&run.arena_id).map_err(|_| DbError::InvalidRow("arena_id"))?;
        refresh_arena_tx(&mut tx, arena_id).await?;
        tx.commit().await?;
        Ok(run)
    }

    /// Update upload/reconciliation state.
    ///
    /// `indexed` is terminal: only the index updater may set it, and nothing may
    /// move a run back out of it without an explicit repair migration.
    pub async fn set_export_state(&self, run_id: Uuid, state: ExportState) -> Result<Run, DbError> {
        let current = self.get_run(run_id).await?;
        if current.export_state == state {
            return Ok(current);
        }
        if !export_transition_allowed(current.export_state, state) {
            return Err(invalid_transition(
                "run export",
                run_id,
                export_state_str(current.export_state).to_string(),
                export_state_str(state),
            ));
        }
        // Compare-and-swap on the observed state. A read-then-unconditional
        // UPDATE could demote `indexed` when another uploader transitions the
        // row between the read and the write.
        let observed = export_state_str(current.export_state);
        let row: Option<DbRun> = sqlx::query_as(update_runs_returning!(
            "UPDATE runs SET export_state = $2 WHERE id = $1 AND export_state = $3"
        ))
        .bind(run_id)
        .bind(export_state_str(state))
        .bind(observed)
        .fetch_optional(&self.pool)
        .await?;
        match row {
            Some(row) => row.into_contract(),
            None => {
                let now = self.get_run(run_id).await?;
                if now.export_state == state {
                    // Another writer already reached the same target; this is
                    // an idempotent success, not a lost update.
                    return Ok(now);
                }
                Err(invalid_transition(
                    "run export",
                    run_id,
                    export_state_str(now.export_state).to_string(),
                    export_state_str(state),
                ))
            }
        }
    }

    /// Create (or rotate) the run token. Only the SHA-256 hash is stored; the
    /// plaintext is returned exactly once.
    ///
    /// Callers must use `run deadline + [`RUN_TOKEN_GRACE_SECS`]` as the TTL.
    pub async fn create_run_token(&self, run_id: Uuid, ttl: Duration) -> Result<RunToken, DbError> {
        if ttl.is_zero() {
            return Err(DbError::InvalidInput(
                "run token ttl must be greater than zero".into(),
            ));
        }
        let status: Option<String> = sqlx::query_scalar("SELECT status FROM runs WHERE id = $1")
            .bind(run_id)
            .fetch_optional(&self.pool)
            .await?;
        let Some(status) = status else {
            return Err(DbError::RunNotFound(run_id));
        };
        if !matches!(status.as_str(), "queued" | "starting" | "running") {
            return Err(DbError::TokenRunTerminal(run_id));
        }

        let mut raw = [0u8; 32];
        getrandom::fill(&mut raw)?;
        let token = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(raw);
        let token_hash = sha256_hex(token.as_bytes());
        let expires_at = OffsetDateTime::now_utc()
            + time::Duration::try_from(ttl)
                .map_err(|_| DbError::InvalidInput("ttl is out of range".into()))?;

        sqlx::query(
            "INSERT INTO run_tokens (run_id, token_hash, expires_at, revoked_at) \
             VALUES ($1, $2, $3, NULL) \
             ON CONFLICT (run_id) DO UPDATE \
             SET token_hash = EXCLUDED.token_hash, expires_at = EXCLUDED.expires_at, \
                 revoked_at = NULL",
        )
        .bind(run_id)
        .bind(&token_hash)
        .bind(expires_at)
        .execute(&self.pool)
        .await?;

        Ok(RunToken { token, expires_at })
    }

    /// Validate a run token against its hash, expiry, revocation and run state.
    ///
    /// The hash comparison is constant-time over the 64-byte hex digest; token
    /// values never appear in errors.
    pub async fn validate_run_token(&self, run_id: Uuid, token: &str) -> Result<Run, DbError> {
        let row: Option<(String, OffsetDateTime, Option<OffsetDateTime>)> = sqlx::query_as(
            "SELECT token_hash, expires_at, revoked_at FROM run_tokens WHERE run_id = $1",
        )
        .bind(run_id)
        .fetch_optional(&self.pool)
        .await?;
        let Some((stored_hash, expires_at, revoked_at)) = row else {
            return Err(DbError::InvalidToken);
        };
        let presented = sha256_hex(token.as_bytes());
        if !constant_time_eq(stored_hash.as_bytes(), presented.as_bytes()) {
            return Err(DbError::InvalidToken);
        }
        let now = OffsetDateTime::now_utc();
        if expires_at <= now {
            return Err(DbError::TokenExpired);
        }
        if revoked_at.is_some() {
            return Err(DbError::TokenRevoked);
        }
        let run = self.get_run(run_id).await?;
        if !matches!(
            run.status,
            RunStatus::Queued | RunStatus::Starting | RunStatus::Running
        ) {
            return Err(DbError::TokenRunTerminal(run_id));
        }
        Ok(run)
    }

    /// Validate a run token **without a run id** and return its run.
    ///
    /// The internal LLM proxy only receives `Authorization: Bearer <token>`
    /// from the worker, so the run must be found through the stored hash. The
    /// lookup is indexed (`run_tokens_token_hash_idx`) and the hash comparison
    /// is constant-time; expired, revoked and terminal-run tokens are rejected
    /// exactly like [`Self::validate_run_token`]. Token values never appear in
    /// errors or logs.
    pub async fn validate_any_run_token(&self, token: &str) -> Result<Run, DbError> {
        let presented = sha256_hex(token.as_bytes());
        let row: Option<(String, Uuid, OffsetDateTime, Option<OffsetDateTime>)> = sqlx::query_as(
            "SELECT token_hash, run_id, expires_at, revoked_at \
             FROM run_tokens WHERE token_hash = $1",
        )
        .bind(&presented)
        .fetch_optional(&self.pool)
        .await?;
        let Some((stored_hash, run_id, expires_at, revoked_at)) = row else {
            return Err(DbError::InvalidToken);
        };
        if !constant_time_eq(stored_hash.as_bytes(), presented.as_bytes()) {
            return Err(DbError::InvalidToken);
        }
        if expires_at <= OffsetDateTime::now_utc() {
            return Err(DbError::TokenExpired);
        }
        if revoked_at.is_some() {
            return Err(DbError::TokenRevoked);
        }
        let run = self.get_run(run_id).await?;
        if !matches!(
            run.status,
            RunStatus::Queued | RunStatus::Starting | RunStatus::Running
        ) {
            return Err(DbError::TokenRunTerminal(run_id));
        }
        Ok(run)
    }

    /// Revoke every outstanding token for a run. Idempotent.
    pub async fn revoke_run_tokens(&self, run_id: Uuid) -> Result<u64, DbError> {
        let result = sqlx::query(
            "UPDATE run_tokens SET revoked_at = now() \
             WHERE run_id = $1 AND revoked_at IS NULL",
        )
        .bind(run_id)
        .execute(&self.pool)
        .await?;
        Ok(result.rows_affected())
    }

    async fn current_run_status(&self, run_id: Uuid) -> Result<String, DbError> {
        let status: Option<String> = sqlx::query_scalar("SELECT status FROM runs WHERE id = $1")
            .bind(run_id)
            .fetch_optional(&self.pool)
            .await?;
        status.ok_or(DbError::RunNotFound(run_id))
    }
}

/// Format a timestamp for the JSON contract (`YYYY-MM-DDTHH:MM:SS.mmmZ`).
pub fn format_timestamp(ts: OffsetDateTime) -> Result<String, DbError> {
    Ok(ts.to_offset(UtcOffset::UTC).format(WIRE_TS)?)
}

/// Drop sub-millisecond precision before storing `created_at`.
///
/// The wire contract is millisecond precision, and list cursors are built from
/// that value. Storing micros would make `(created_at, id)` pagination skip or
/// repeat rows at page boundaries.
fn truncate_to_millis(ts: OffsetDateTime) -> OffsetDateTime {
    let nanos = ts.nanosecond();
    let truncated = nanos - (nanos % 1_000_000);
    ts.replace_nanosecond(truncated).unwrap_or(ts)
}

/// TTL for a run token: the run deadline plus [`RUN_TOKEN_GRACE_SECS`].
pub fn run_token_ttl(run_deadline: Duration) -> Duration {
    run_deadline.saturating_add(Duration::from_secs(RUN_TOKEN_GRACE_SECS))
}

/// Build a public export run id: `<scenario>_<YYYY-MM-DDTHH-MM-SS-mmmZ>`.
///
/// The scenario is restricted to characters that are safe in an object key and
/// that keep [`crate::types::scenario_from_run_id`] able to split the id.
pub fn export_run_id(scenario: &str, at: OffsetDateTime) -> Result<String, DbError> {
    if !valid_scenario(scenario) {
        return Err(DbError::InvalidInput(format!(
            "scenario {scenario:?} must be non-empty and contain only ASCII letters, digits, '-' or '_'"
        )));
    }
    Ok(format!(
        "{scenario}_{}",
        at.to_offset(UtcOffset::UTC).format(RUN_ID_TS)?
    ))
}

/// Connection errors can echo the DSN, including its password. Keep the useful
/// parts but replace the exact configured URL before it reaches a log or the
/// API error envelope.
fn redact_connection_url(message: &str, url: &str) -> String {
    if url.is_empty() {
        return message.to_string();
    }
    message.replace(url, "postgres://[redacted]")
}

fn valid_scenario(scenario: &str) -> bool {
    !scenario.is_empty()
        && scenario
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
}

/// SHA-256 as lowercase hex. Used for request bodies and token hashes.
pub fn sha256_hex(input: &[u8]) -> String {
    hex::encode(Sha256::digest(input))
}

fn constant_time_eq(left: &[u8], right: &[u8]) -> bool {
    if left.len() != right.len() {
        return false;
    }
    let mut difference = 0u8;
    for (a, b) in left.iter().zip(right) {
        difference |= a ^ b;
    }
    difference == 0
}

fn invalid_transition(entity: &'static str, id: Uuid, from: String, to: &'static str) -> DbError {
    DbError::InvalidTransition {
        entity,
        id,
        from,
        to,
    }
}

fn is_unique_violation(error: &sqlx::Error) -> bool {
    matches!(error, sqlx::Error::Database(db) if db.is_unique_violation())
}

fn is_export_id_conflict(error: &sqlx::Error) -> bool {
    let sqlx::Error::Database(db) = error else {
        return false;
    };
    if !db.is_unique_violation() {
        return false;
    }
    match db.constraint() {
        Some(name) => name.contains("export_run_id"),
        None => db.message().contains("export_run_id"),
    }
}

fn is_retry_conflict(error: &sqlx::Error) -> bool {
    let sqlx::Error::Database(db) = error else {
        return false;
    };
    db.is_unique_violation() && !is_export_id_conflict(error)
}

fn to_i64_opt(value: Option<u64>, column: &'static str) -> Result<Option<i64>, DbError> {
    value
        .map(|v| i64::try_from(v).map_err(|_| DbError::InvalidRow(column)))
        .transpose()
}

fn option_u64(value: Option<i64>, column: &'static str) -> Result<Option<u64>, DbError> {
    value
        .map(|v| u64::try_from(v).map_err(|_| DbError::InvalidRow(column)))
        .transpose()
}

fn decimal_to_f64(value: Decimal) -> Option<f64> {
    value.to_f64().filter(|v| v.is_finite())
}

fn export_transition_allowed(from: ExportState, to: ExportState) -> bool {
    use ExportState::{Failed, Indexed, Pending, Uploaded};
    matches!(
        (from, to),
        (Pending, Uploaded)
            | (Pending, Failed)
            | (Uploaded, Indexed)
            | (Uploaded, Failed)
            | (Failed, Pending)
            | (Failed, Uploaded)
    )
}

fn run_status_str(status: RunStatus) -> &'static str {
    match status {
        RunStatus::Queued => "queued",
        RunStatus::Starting => "starting",
        RunStatus::Running => "running",
        RunStatus::Finished => "finished",
        RunStatus::Failed => "failed",
        RunStatus::Cancelled => "cancelled",
    }
}

fn agent_status_str(status: AgentStatus) -> &'static str {
    status.as_str()
}

fn build_status_str(status: BuildStatus) -> &'static str {
    match status {
        BuildStatus::NotRun => "not_run",
        BuildStatus::Success => "success",
        BuildStatus::InstallFailed => "install_failed",
        BuildStatus::BuildFailed => "build_failed",
        BuildStatus::Timeout => "timeout",
    }
}

fn preview_status_str(status: PreviewStatus) -> &'static str {
    match status {
        PreviewStatus::NotRun => "not_run",
        PreviewStatus::Success => "success",
        PreviewStatus::Failed => "failed",
        PreviewStatus::Unavailable => "unavailable",
    }
}

fn export_state_str(state: ExportState) -> &'static str {
    match state {
        ExportState::Pending => "pending",
        ExportState::Uploaded => "uploaded",
        ExportState::Indexed => "indexed",
        ExportState::Failed => "failed",
    }
}

fn parse_run_status(raw: &str) -> Result<RunStatus, DbError> {
    match raw {
        "queued" => Ok(RunStatus::Queued),
        "starting" => Ok(RunStatus::Starting),
        "running" => Ok(RunStatus::Running),
        "finished" => Ok(RunStatus::Finished),
        "failed" => Ok(RunStatus::Failed),
        "cancelled" => Ok(RunStatus::Cancelled),
        other => Err(DbError::InvalidStatus("run", other.to_string())),
    }
}

fn parse_arena_status(raw: &str) -> Result<ArenaStatus, DbError> {
    match raw {
        "queued" => Ok(ArenaStatus::Queued),
        "running" => Ok(ArenaStatus::Running),
        "finished" => Ok(ArenaStatus::Finished),
        "failed" => Ok(ArenaStatus::Failed),
        "cancelled" => Ok(ArenaStatus::Cancelled),
        other => Err(DbError::InvalidStatus("arena", other.to_string())),
    }
}

fn parse_agent_status(raw: &str) -> Result<AgentStatus, DbError> {
    match raw {
        "completed" => Ok(AgentStatus::Completed),
        "error" => Ok(AgentStatus::Error),
        "timeout" => Ok(AgentStatus::Timeout),
        "cancelled" => Ok(AgentStatus::Cancelled),
        "limit_exceeded" => Ok(AgentStatus::LimitExceeded),
        other => Err(DbError::InvalidStatus("agent", other.to_string())),
    }
}

fn parse_build_status(raw: &str) -> Result<BuildStatus, DbError> {
    match raw {
        "not_run" => Ok(BuildStatus::NotRun),
        "success" => Ok(BuildStatus::Success),
        "install_failed" => Ok(BuildStatus::InstallFailed),
        "build_failed" => Ok(BuildStatus::BuildFailed),
        "timeout" => Ok(BuildStatus::Timeout),
        other => Err(DbError::InvalidStatus("build", other.to_string())),
    }
}

fn parse_preview_status(raw: &str) -> Result<PreviewStatus, DbError> {
    match raw {
        "not_run" => Ok(PreviewStatus::NotRun),
        "success" => Ok(PreviewStatus::Success),
        "failed" => Ok(PreviewStatus::Failed),
        "unavailable" => Ok(PreviewStatus::Unavailable),
        other => Err(DbError::InvalidStatus("preview", other.to_string())),
    }
}

fn parse_export_state(raw: &str) -> Result<ExportState, DbError> {
    match raw {
        "pending" => Ok(ExportState::Pending),
        "uploaded" => Ok(ExportState::Uploaded),
        "indexed" => Ok(ExportState::Indexed),
        "failed" => Ok(ExportState::Failed),
        other => Err(DbError::InvalidStatus("export", other.to_string())),
    }
}

/// Recompute terminal arena state after a run changed.
///
/// A failed run keeps the arena `running` so an operator can retry it; only
/// finished or fully cancelled arenas close automatically. The caller already
/// holds the arena row lock via `FOR UPDATE`.
async fn refresh_arena_tx(
    tx: &mut Transaction<'_, Postgres>,
    arena_id: Uuid,
) -> Result<(), DbError> {
    let status: Option<String> =
        sqlx::query_scalar("SELECT status FROM arenas WHERE id = $1 FOR UPDATE")
            .bind(arena_id)
            .fetch_optional(&mut **tx)
            .await?;
    let Some(status) = status else {
        return Err(DbError::ArenaNotFound(arena_id));
    };
    if status != "queued" && status != "running" {
        return Ok(());
    }

    let active: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM runs WHERE arena_id = $1 \
         AND status IN ('queued', 'starting', 'running')",
    )
    .bind(arena_id)
    .fetch_one(&mut **tx)
    .await?;
    if active > 0 {
        return Ok(());
    }

    let finished: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM runs WHERE arena_id = $1 AND status = 'finished'")
            .bind(arena_id)
            .fetch_one(&mut **tx)
            .await?;
    let cancelled: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM runs WHERE arena_id = $1 AND status = 'cancelled'",
    )
    .bind(arena_id)
    .fetch_one(&mut **tx)
    .await?;

    if finished > 0 {
        // Never label a partial sum as the arena total: if any finished run
        // has an unknown cost, the total is unknown (NULL), not the sum of the
        // known costs.
        let total: Option<Decimal> = sqlx::query_scalar(
            "SELECT CASE WHEN COUNT(cost_usd) = COUNT(*) THEN SUM(cost_usd) ELSE NULL END \
             FROM runs WHERE arena_id = $1 AND status = 'finished'",
        )
        .bind(arena_id)
        .fetch_one(&mut **tx)
        .await?;
        sqlx::query(
            "UPDATE arenas SET status = 'finished', finished_at = now(), total_cost_usd = $2 \
             WHERE id = $1",
        )
        .bind(arena_id)
        .bind(total)
        .execute(&mut **tx)
        .await?;
    } else if cancelled > 0 {
        sqlx::query("UPDATE arenas SET status = 'cancelled', finished_at = now() WHERE id = $1")
            .bind(arena_id)
            .execute(&mut **tx)
            .await?;
    } else {
        // Every run failed for infrastructure reasons. The arena is terminal
        // until an explicit retry reopens it as `running`.
        sqlx::query(
            "UPDATE arenas SET status = 'failed', finished_at = now(), \
                 error = 'all runs failed' WHERE id = $1",
        )
        .bind(arena_id)
        .execute(&mut **tx)
        .await?;
    }
    Ok(())
}

async fn run_status_tx(
    tx: &mut Transaction<'_, Postgres>,
    run_id: Uuid,
) -> Result<String, DbError> {
    let status: Option<String> = sqlx::query_scalar("SELECT status FROM runs WHERE id = $1")
        .bind(run_id)
        .fetch_optional(&mut **tx)
        .await?;
    status.ok_or(DbError::RunNotFound(run_id))
}

async fn cancel_active_runs_tx(
    tx: &mut Transaction<'_, Postgres>,
    arena_id: Uuid,
    at: OffsetDateTime,
) -> Result<(), DbError> {
    sqlx::query(
        "UPDATE runs SET status = 'cancelled', \
             agent_status = COALESCE(agent_status, 'cancelled'), \
             build_status = COALESCE(build_status, 'not_run'), \
             preview_status = COALESCE(preview_status, 'not_run'), finished_at = $2 \
         WHERE arena_id = $1 AND status IN ('queued', 'starting', 'running')",
    )
    .bind(arena_id)
    .bind(at)
    .execute(&mut **tx)
    .await?;
    Ok(())
}

async fn revoke_arena_tokens_tx(
    tx: &mut Transaction<'_, Postgres>,
    arena_id: Uuid,
    at: OffsetDateTime,
) -> Result<(), DbError> {
    sqlx::query(
        "UPDATE run_tokens SET revoked_at = $2 \
         WHERE revoked_at IS NULL AND run_id IN (SELECT id FROM runs WHERE arena_id = $1)",
    )
    .bind(arena_id)
    .bind(at)
    .execute(&mut **tx)
    .await?;
    Ok(())
}

async fn revoke_tokens_tx(
    tx: &mut Transaction<'_, Postgres>,
    run_id: Uuid,
    at: OffsetDateTime,
) -> Result<(), DbError> {
    sqlx::query("UPDATE run_tokens SET revoked_at = $2 WHERE run_id = $1 AND revoked_at IS NULL")
        .bind(run_id)
        .bind(at)
        .execute(&mut **tx)
        .await?;
    Ok(())
}

impl NewArena {
    fn validate(&self) -> Result<(), DbError> {
        if self.name.trim().is_empty() {
            return Err(DbError::InvalidInput("arena name must not be empty".into()));
        }
        if !valid_scenario(&self.task_id) {
            return Err(DbError::InvalidInput(format!(
                "task id {:?} is not a valid export scenario",
                self.task_id
            )));
        }
        if self.task_version == 0 {
            return Err(DbError::InvalidInput(
                "task_version must be at least 1".into(),
            ));
        }
        if self.task_prompt.trim().is_empty() {
            return Err(DbError::InvalidInput(
                "task prompt must not be empty".into(),
            ));
        }
        if self.prompt_sha256.len() != 64
            || !self.prompt_sha256.chars().all(|c| c.is_ascii_hexdigit())
        {
            return Err(DbError::InvalidInput(
                "prompt_sha256 must be a 64-character hex digest".into(),
            ));
        }
        if self.repetitions == 0 {
            return Err(DbError::InvalidInput(
                "repetitions must be at least 1".into(),
            ));
        }
        if self.repetitions > MAX_REPETITIONS {
            return Err(DbError::InvalidInput(format!(
                "repetitions must not exceed {MAX_REPETITIONS}"
            )));
        }
        if self.models.is_empty() {
            return Err(DbError::InvalidInput(
                "at least one model is required".into(),
            ));
        }
        if self.models.len() > MAX_MODELS {
            return Err(DbError::InvalidInput(format!(
                "at most {MAX_MODELS} models are allowed"
            )));
        }
        if self
            .max_cost_usd
            .is_some_and(|cost| cost.is_sign_negative())
        {
            return Err(DbError::InvalidInput(
                "max_cost_usd must not be negative".into(),
            ));
        }
        if let Some(catalog) = &self.catalog_version {
            if catalog.trim().is_empty() {
                return Err(DbError::InvalidInput(
                    "catalog_version must be null or non-empty".into(),
                ));
            }
        }
        for model in &self.models {
            for (field, value) in [
                ("provider_id", &model.provider_id),
                ("model_id", &model.model_id),
                ("reasoning", &model.reasoning),
            ] {
                if value.trim().is_empty() {
                    return Err(DbError::InvalidInput(format!(
                        "model {field} must not be empty"
                    )));
                }
                if value.contains('\0') || value.contains('\n') {
                    return Err(DbError::InvalidInput(format!(
                        "model {field} must not contain NUL or newlines"
                    )));
                }
            }
            if model.max_output_tokens == 0 {
                return Err(DbError::InvalidInput(
                    "max_output_tokens must be greater than zero".into(),
                ));
            }
            if model.max_output_tokens > i32::MAX as u32 {
                return Err(DbError::InvalidInput(
                    "max_output_tokens does not fit a Postgres int".into(),
                ));
            }
        }
        Ok(())
    }

    pub(crate) fn effective_config(&self) -> Result<serde_json::Value, DbError> {
        let mut config = self.config.clone();
        if let Some(cost) = self.max_cost_usd {
            let number: serde_json::Value = serde_json::from_str(&cost.to_string())?;
            match &mut config {
                serde_json::Value::Object(map) => {
                    map.insert("maxCostUsd".into(), number);
                }
                _ => {
                    return Err(DbError::InvalidInput(
                        "config must be a JSON object when max_cost_usd is set".into(),
                    ))
                }
            }
        }
        Ok(config)
    }

    fn request_hash(&self) -> Result<String, DbError> {
        let bytes = serde_json::to_vec(self)?;
        Ok(sha256_hex(&bytes))
    }

    fn planned_runs(&self) -> Vec<PlannedRun> {
        let mut planned =
            Vec::with_capacity(self.models.len() * usize::try_from(self.repetitions).unwrap_or(0));
        for repetition in 1..=self.repetitions {
            for model in &self.models {
                planned.push(PlannedRun {
                    provider_id: model.provider_id.clone(),
                    model_id: model.model_id.clone(),
                    reasoning: crate::types::clamp_reasoning(
                        &model.reasoning,
                        model.reasoning_levels.as_deref(),
                    ),
                    max_output_tokens: model.max_output_tokens,
                    repetition,
                });
            }
        }
        planned
    }
}

struct PlannedRun {
    provider_id: String,
    model_id: String,
    reasoning: String,
    max_output_tokens: u32,
    repetition: u32,
}

#[derive(Debug, FromRow)]
struct DbArena {
    id: Uuid,
    name: String,
    task_id: String,
    task_version: i32,
    task_prompt: String,
    prompt_sha256: String,
    catalog_version: Option<String>,
    config: serde_json::Value,
    status: String,
    created_at: OffsetDateTime,
    started_at: Option<OffsetDateTime>,
    finished_at: Option<OffsetDateTime>,
    total_cost_usd: Option<Decimal>,
    error: Option<String>,
}

impl DbArena {
    fn into_contract(self) -> Result<Arena, DbError> {
        Ok(Arena {
            id: self.id.to_string(),
            name: self.name,
            task_id: self.task_id,
            task_version: u32::try_from(self.task_version)
                .map_err(|_| DbError::InvalidRow("task_version"))?,
            task_prompt: self.task_prompt,
            prompt_sha256: self.prompt_sha256,
            catalog_version: self.catalog_version,
            config: self.config,
            status: parse_arena_status(&self.status)?,
            created_at: format_timestamp(self.created_at)?,
            started_at: self.started_at.map(format_timestamp).transpose()?,
            finished_at: self.finished_at.map(format_timestamp).transpose()?,
            total_cost_usd: self.total_cost_usd.and_then(decimal_to_f64),
            error: self.error,
        })
    }
}

#[derive(Debug, FromRow)]
struct DbRun {
    id: Uuid,
    arena_id: Uuid,
    export_run_id: String,
    provider_id: String,
    model_id: String,
    reasoning: String,
    max_output_tokens: i32,
    repetition: i32,
    attempt: i32,
    status: String,
    agent_status: Option<String>,
    build_status: Option<String>,
    preview_status: Option<String>,
    created_at: OffsetDateTime,
    started_at: Option<OffsetDateTime>,
    finished_at: Option<OffsetDateTime>,
    queue_ms: Option<i64>,
    agent_ms: Option<i64>,
    install_ms: Option<i64>,
    build_ms: Option<i64>,
    screenshot_ms: Option<i64>,
    tokens: Option<serde_json::Value>,
    cost_usd: Option<Decimal>,
    tool_stats: Option<serde_json::Value>,
    error_kind: Option<String>,
    error_message: Option<String>,
    container_id: Option<String>,
    volume_name: Option<String>,
    export_state: String,
    preview_available: bool,
    retry_of: Option<Uuid>,
}

impl DbRun {
    fn into_contract(self) -> Result<Run, DbError> {
        Ok(Run {
            id: self.id.to_string(),
            arena_id: self.arena_id.to_string(),
            export_run_id: self.export_run_id,
            provider_id: self.provider_id,
            model_id: self.model_id,
            reasoning: self.reasoning,
            max_output_tokens: u32::try_from(self.max_output_tokens)
                .map_err(|_| DbError::InvalidRow("max_output_tokens"))?,
            repetition: u32::try_from(self.repetition)
                .map_err(|_| DbError::InvalidRow("repetition"))?,
            attempt: u32::try_from(self.attempt).map_err(|_| DbError::InvalidRow("attempt"))?,
            status: parse_run_status(&self.status)?,
            agent_status: self
                .agent_status
                .as_deref()
                .map(parse_agent_status)
                .transpose()?,
            build_status: self
                .build_status
                .as_deref()
                .map(parse_build_status)
                .transpose()?,
            preview_status: self
                .preview_status
                .as_deref()
                .map(parse_preview_status)
                .transpose()?,
            created_at: format_timestamp(self.created_at)?,
            started_at: self.started_at.map(format_timestamp).transpose()?,
            finished_at: self.finished_at.map(format_timestamp).transpose()?,
            queue_ms: option_u64(self.queue_ms, "queue_ms")?,
            agent_ms: option_u64(self.agent_ms, "agent_ms")?,
            install_ms: option_u64(self.install_ms, "install_ms")?,
            build_ms: option_u64(self.build_ms, "build_ms")?,
            screenshot_ms: option_u64(self.screenshot_ms, "screenshot_ms")?,
            tokens: self.tokens,
            cost_usd: self.cost_usd.and_then(decimal_to_f64),
            tool_stats: self.tool_stats,
            error_kind: self.error_kind,
            error_message: self.error_message,
            container_id: self.container_id,
            volume_name: self.volume_name,
            export_state: parse_export_state(&self.export_state)?,
            preview_available: self.preview_available,
            retry_of: self.retry_of.map(|id| id.to_string()),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn export_ids_use_the_display_timestamp_format() {
        let at = OffsetDateTime::from_unix_timestamp(1_765_000_000)
            .unwrap()
            .replace_nanosecond(123_456_789)
            .unwrap();
        let id = export_run_id("website-3d", at).unwrap();
        assert!(id.starts_with("website-3d_"));
        assert_eq!(crate::types::scenario_from_run_id(&id), Some("website-3d"));
        assert_eq!(id.rsplit_once('_').unwrap().1.len(), 24);
        assert!(export_run_id("bad id", at).is_err());
        assert!(export_run_id("", at).is_err());
    }

    #[test]
    fn created_at_truncation_keeps_list_cursors_exact() {
        let at = OffsetDateTime::from_unix_timestamp(1_765_000_000)
            .unwrap()
            .replace_nanosecond(123_456_789)
            .unwrap();
        let truncated = truncate_to_millis(at);
        assert_eq!(truncated.nanosecond(), 123_000_000);
        assert_eq!(
            format_timestamp(truncated).unwrap(),
            "2025-12-06T05:46:40.123Z"
        );
    }

    #[test]
    fn token_ttl_is_the_run_deadline_plus_five_minutes() {
        assert_eq!(
            run_token_ttl(Duration::from_secs(900)),
            Duration::from_secs(1200)
        );
    }

    #[test]
    fn connection_errors_redact_the_dsn() {
        let url = "postgres://arena:super-secret@db:5432/lmhub_arena";
        let message = format!("could not connect to {url}: refused");
        let redacted = redact_connection_url(&message, url);
        assert!(!redacted.contains("super-secret"));
        assert!(redacted.contains("postgres://[redacted]"));
    }

    #[test]
    fn new_arena_accepts_the_documented_numeric_budget() {
        let value = serde_json::json!({
            "name": "nightly",
            "taskId": "website",
            "taskVersion": 1,
            "taskPrompt": "prompt",
            "promptSha256": "a".repeat(64),
            "catalogVersion": null,
            "config": {},
            "models": [{"providerId": "openai", "modelId": "gpt-5.5", "reasoning": "high"}],
            "repetitions": 1,
            "maxCostUsd": 5
        });
        let parsed: NewArena = serde_json::from_value(value).unwrap();
        assert_eq!(parsed.max_cost_usd, Some(Decimal::new(5, 0)));
        assert_eq!(parsed.models[0].reasoning_levels, None);
        assert_eq!(
            parsed.models[0].max_output_tokens,
            DEFAULT_MAX_OUTPUT_TOKENS
        );
    }

    #[test]
    fn request_hash_is_stable_and_body_sensitive() {
        let mut body = NewArena {
            name: "nightly".into(),
            task_id: "website".into(),
            task_version: 1,
            task_prompt: "prompt".into(),
            prompt_sha256: "a".repeat(64),
            catalog_version: None,
            config: serde_json::json!({"k": "v"}),
            models: vec![NewRun {
                provider_id: "openai".into(),
                model_id: "gpt-5.5".into(),
                reasoning: "high".into(),
                reasoning_levels: None,
                max_output_tokens: DEFAULT_MAX_OUTPUT_TOKENS,
            }],
            repetitions: 1,
            max_cost_usd: Some(Decimal::new(500, 2)),
        };
        let first = body.request_hash().unwrap();
        assert_eq!(first, body.request_hash().unwrap());
        assert_eq!(first.len(), 64);
        body.name = "other".into();
        assert_ne!(first, body.request_hash().unwrap());
    }
}
