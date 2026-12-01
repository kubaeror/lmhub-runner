//! Repository boundary for the admin API.
//!
//! The API state holds `Arc<dyn ApiRepository>` instead of the concrete
//! Postgres repository so unit and integration tests can exercise every route
//! without a live database. Production wires [`ArenaRepository`], which
//! implements this trait by delegating to the existing, transition-guarded
//! SQL methods; [`MemoryRepository`] is the deterministic test double.
//!
//! The trait intentionally exposes only operations the API performs. Queue
//! claiming, container lifecycle and publication stay on the concrete
//! repository until their own slices need an HTTP surface.

use crate::db::{
    ArenaCursor, ArenaRepository, CreateArenaOutcome, DbError, NewArena, MAX_MODELS,
    MAX_REPETITIONS,
};
use crate::types::{
    clamp_reasoning, AgentStatus, Arena, ArenaStatus, BuildStatus, ExportState, PreviewStatus, Run,
    RunStatus,
};
use async_trait::async_trait;
use std::collections::BTreeMap;
use std::sync::Mutex;
use time::format_description::well_known::Rfc3339;
use time::OffsetDateTime;
use uuid::Uuid;

/// Operations the HTTP API needs from the arena store.
#[async_trait]
pub trait ApiRepository: Send + Sync {
    async fn ping(&self) -> Result<(), DbError>;
    async fn queue_depth(&self) -> Result<u64, DbError>;
    async fn create_arena(
        &self,
        new: NewArena,
        idempotency_key: Option<&str>,
    ) -> Result<CreateArenaOutcome, DbError>;
    async fn get_arena(&self, arena_id: Uuid) -> Result<Arena, DbError>;
    async fn list_arenas(
        &self,
        limit: i64,
        cursor: Option<ArenaCursor>,
    ) -> Result<Vec<Arena>, DbError>;
    async fn get_run(&self, run_id: Uuid) -> Result<Run, DbError>;
    async fn runs_for_arena(&self, arena_id: Uuid) -> Result<Vec<Run>, DbError>;
    async fn cancel_arena(&self, arena_id: Uuid) -> Result<Arena, DbError>;
    async fn retry_run(&self, run_id: Uuid) -> Result<Run, DbError>;
}

#[async_trait]
impl ApiRepository for ArenaRepository {
    async fn ping(&self) -> Result<(), DbError> {
        ArenaRepository::ping(self).await
    }

    async fn queue_depth(&self) -> Result<u64, DbError> {
        ArenaRepository::queue_depth(self).await
    }

    async fn create_arena(
        &self,
        new: NewArena,
        idempotency_key: Option<&str>,
    ) -> Result<CreateArenaOutcome, DbError> {
        ArenaRepository::create_arena(self, new, idempotency_key).await
    }

    async fn get_arena(&self, arena_id: Uuid) -> Result<Arena, DbError> {
        ArenaRepository::get_arena(self, arena_id).await
    }

    async fn list_arenas(
        &self,
        limit: i64,
        cursor: Option<ArenaCursor>,
    ) -> Result<Vec<Arena>, DbError> {
        ArenaRepository::list_arenas(self, limit, cursor).await
    }

    async fn get_run(&self, run_id: Uuid) -> Result<Run, DbError> {
        ArenaRepository::get_run(self, run_id).await
    }

    async fn runs_for_arena(&self, arena_id: Uuid) -> Result<Vec<Run>, DbError> {
        ArenaRepository::runs_for_arena(self, arena_id).await
    }

    async fn cancel_arena(&self, arena_id: Uuid) -> Result<Arena, DbError> {
        ArenaRepository::cancel_arena(self, arena_id).await
    }

    async fn retry_run(&self, run_id: Uuid) -> Result<Run, DbError> {
        ArenaRepository::retry_run(self, run_id).await
    }
}

#[derive(Default)]
struct MemoryState {
    arenas: BTreeMap<Uuid, Arena>,
    runs: BTreeMap<Uuid, Run>,
    idempotency: BTreeMap<String, (String, Uuid)>,
}

/// Deterministic in-memory repository used by API tests.
///
/// It enforces the same create validation and transition rules the SQL
/// repository enforces for the operations the API exposes. It is not the
/// queue: runs created here stay `queued`, which is exactly the production
/// behavior until the dispatcher slice lands.
#[derive(Default)]
pub struct MemoryRepository {
    inner: Mutex<MemoryState>,
}

impl MemoryRepository {
    pub fn new() -> Self {
        Self::default()
    }

    /// Test helper: insert an arena and its runs exactly as stored.
    pub fn seed(&self, arena: Arena, runs: Vec<Run>) {
        let mut state = self.lock();
        let arena_id = Uuid::parse_str(&arena.id).expect("seed arena id is a UUID");
        for run in runs {
            state.runs.insert(
                Uuid::parse_str(&run.id).expect("seed run id is a UUID"),
                run,
            );
        }
        state.arenas.insert(arena_id, arena);
    }

    /// Test helper: replace one run row.
    pub fn set_run(&self, run: Run) {
        let id = Uuid::parse_str(&run.id).expect("run id is a UUID");
        self.lock().runs.insert(id, run);
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, MemoryState> {
        self.inner.lock().expect("memory repository mutex")
    }
}

#[async_trait]
impl ApiRepository for MemoryRepository {
    async fn ping(&self) -> Result<(), DbError> {
        Ok(())
    }

    async fn queue_depth(&self) -> Result<u64, DbError> {
        let state = self.lock();
        Ok(state
            .runs
            .values()
            .filter(|run| run.status == RunStatus::Queued)
            .count() as u64)
    }

    async fn create_arena(
        &self,
        new: NewArena,
        idempotency_key: Option<&str>,
    ) -> Result<CreateArenaOutcome, DbError> {
        validate_new_arena(&new)?;
        let request_hash = hash_new_arena(&new)?;
        // Mirror the SQL repository: the stored config carries the effective
        // `maxCostUsd` value, not only the caller's original object.
        let effective_config = new.effective_config()?;
        let mut state = self.lock();

        if let Some(key) = idempotency_key {
            if let Some((stored_hash, arena_id)) = state.idempotency.get(key) {
                if stored_hash != &request_hash {
                    return Err(DbError::Conflict);
                }
                let arena = state
                    .arenas
                    .get(arena_id)
                    .cloned()
                    .ok_or(DbError::ArenaNotFound(*arena_id))?;
                let runs = state
                    .runs
                    .values()
                    .filter(|run| run.arena_id == arena.id)
                    .cloned()
                    .collect::<Vec<_>>();
                let runs = sorted_runs(runs);
                return Ok(CreateArenaOutcome::Replayed { arena, runs });
            }
        }

        let now = OffsetDateTime::now_utc();
        let created_at = crate::db::format_timestamp(now)?;
        let arena_id = Uuid::new_v4();
        let mut runs = Vec::new();
        let mut index: i64 = 0;
        for repetition in 1..=new.repetitions {
            for model in &new.models {
                let export_run_id = crate::db::export_run_id(
                    &new.task_id,
                    now + time::Duration::milliseconds(index),
                )?;
                index += 1;
                let reasoning =
                    clamp_reasoning(&model.reasoning, model.reasoning_levels.as_deref());
                let run = Run {
                    id: Uuid::new_v4().to_string(),
                    arena_id: arena_id.to_string(),
                    export_run_id,
                    provider_id: model.provider_id.clone(),
                    model_id: model.model_id.clone(),
                    reasoning,
                    max_output_tokens: model.max_output_tokens,
                    repetition,
                    attempt: 1,
                    status: RunStatus::Queued,
                    agent_status: None,
                    build_status: None,
                    preview_status: None,
                    created_at: created_at.clone(),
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
                };
                runs.push(run);
            }
        }
        let arena = Arena {
            id: arena_id.to_string(),
            name: new.name.clone(),
            task_id: new.task_id.clone(),
            task_version: new.task_version,
            task_prompt: new.task_prompt.clone(),
            prompt_sha256: new.prompt_sha256.clone(),
            catalog_version: new.catalog_version.clone(),
            config: effective_config,
            status: ArenaStatus::Queued,
            created_at,
            started_at: None,
            finished_at: None,
            total_cost_usd: None,
            error: None,
        };
        let runs = sorted_runs(runs);
        for run in &runs {
            state
                .runs
                .insert(Uuid::parse_str(&run.id).expect("new run id"), run.clone());
        }
        state.arenas.insert(arena_id, arena.clone());
        if let Some(key) = idempotency_key {
            state
                .idempotency
                .insert(key.to_string(), (request_hash, arena_id));
        }
        Ok(CreateArenaOutcome::Created { arena, runs })
    }

    async fn get_arena(&self, arena_id: Uuid) -> Result<Arena, DbError> {
        self.lock()
            .arenas
            .get(&arena_id)
            .cloned()
            .ok_or(DbError::ArenaNotFound(arena_id))
    }

    async fn list_arenas(
        &self,
        limit: i64,
        cursor: Option<ArenaCursor>,
    ) -> Result<Vec<Arena>, DbError> {
        if limit <= 0 {
            return Err(DbError::InvalidInput(
                "list limit must be greater than zero".into(),
            ));
        }
        let state = self.lock();
        let mut arenas: Vec<Arena> = state
            .arenas
            .values()
            .filter(|arena| match cursor {
                None => true,
                Some(cursor) => {
                    let created = parse_ts(&arena.created_at);
                    (created, arena.id.as_str())
                        < (cursor.created_at, cursor.id.to_string().as_str())
                }
            })
            .cloned()
            .collect();
        arenas.sort_by(|a, b| {
            parse_ts(&b.created_at)
                .cmp(&parse_ts(&a.created_at))
                .then_with(|| b.id.cmp(&a.id))
        });
        arenas.truncate(usize::try_from(limit).unwrap_or(usize::MAX));
        Ok(arenas)
    }

    async fn get_run(&self, run_id: Uuid) -> Result<Run, DbError> {
        self.lock()
            .runs
            .get(&run_id)
            .cloned()
            .ok_or(DbError::RunNotFound(run_id))
    }

    async fn runs_for_arena(&self, arena_id: Uuid) -> Result<Vec<Run>, DbError> {
        let state = self.lock();
        if !state.arenas.contains_key(&arena_id) {
            return Err(DbError::ArenaNotFound(arena_id));
        }
        let mut runs: Vec<Run> = state
            .runs
            .values()
            .filter(|run| run.arena_id == arena_id.to_string())
            .cloned()
            .collect();
        runs = sorted_runs(runs);
        Ok(runs)
    }

    async fn cancel_arena(&self, arena_id: Uuid) -> Result<Arena, DbError> {
        let mut state = self.lock();
        let arena = state
            .arenas
            .get(&arena_id)
            .cloned()
            .ok_or(DbError::ArenaNotFound(arena_id))?;
        if !matches!(arena.status, ArenaStatus::Queued | ArenaStatus::Running) {
            return Err(DbError::InvalidTransition {
                entity: "arena",
                id: arena_id,
                from: arena.status.as_str().to_string(),
                to: "cancelled",
            });
        }
        let now = crate::db::format_timestamp(OffsetDateTime::now_utc())?;
        for run in state.runs.values_mut() {
            if run.arena_id != arena_id.to_string() {
                continue;
            }
            if matches!(
                run.status,
                RunStatus::Queued | RunStatus::Starting | RunStatus::Running
            ) {
                run.status = RunStatus::Cancelled;
                run.agent_status.get_or_insert(AgentStatus::Cancelled);
                run.build_status.get_or_insert(BuildStatus::NotRun);
                run.preview_status.get_or_insert(PreviewStatus::NotRun);
                run.finished_at = Some(now.clone());
            }
        }
        let arena = state
            .arenas
            .get_mut(&arena_id)
            .expect("arena was just read");
        arena.status = ArenaStatus::Cancelled;
        arena.finished_at = Some(now);
        Ok(arena.clone())
    }

    async fn retry_run(&self, run_id: Uuid) -> Result<Run, DbError> {
        let mut state = self.lock();
        let previous = state
            .runs
            .get(&run_id)
            .cloned()
            .ok_or(DbError::RunNotFound(run_id))?;
        if !matches!(previous.status, RunStatus::Failed | RunStatus::Cancelled) {
            return Err(DbError::InvalidTransition {
                entity: "run",
                id: run_id,
                from: previous.status.as_str().to_string(),
                to: "queued(retry)",
            });
        }
        let now = OffsetDateTime::now_utc();
        let created_at = crate::db::format_timestamp(now)?;
        let scenario = crate::types::scenario_from_run_id(&previous.export_run_id)
            .ok_or(DbError::InvalidRow("export_run_id"))?;
        let new = Run {
            id: Uuid::new_v4().to_string(),
            arena_id: previous.arena_id.clone(),
            export_run_id: crate::db::export_run_id(scenario, now)?,
            provider_id: previous.provider_id.clone(),
            model_id: previous.model_id.clone(),
            reasoning: previous.reasoning.clone(),
            max_output_tokens: previous.max_output_tokens,
            repetition: previous.repetition,
            attempt: previous.attempt + 1,
            status: RunStatus::Queued,
            agent_status: None,
            build_status: None,
            preview_status: None,
            created_at,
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
            retry_of: Some(run_id.to_string()),
        };
        state
            .runs
            .insert(Uuid::parse_str(&new.id).expect("new run id"), new.clone());
        if let Some(arena) = state
            .arenas
            .get_mut(&Uuid::parse_str(&previous.arena_id).expect("arena id"))
        {
            arena.status = ArenaStatus::Running;
            arena.finished_at = None;
            arena.error = None;
        }
        Ok(new)
    }
}

fn parse_ts(value: &str) -> OffsetDateTime {
    OffsetDateTime::parse(value, &Rfc3339).unwrap_or(OffsetDateTime::UNIX_EPOCH)
}

/// Stable ordering shared by create/replay/list: repetition, provider, model,
/// attempt. Postgres uses the same order in `runs_for_arena`.
fn sorted_runs(mut runs: Vec<Run>) -> Vec<Run> {
    runs.sort_by(|a, b| {
        a.repetition
            .cmp(&b.repetition)
            .then_with(|| a.provider_id.cmp(&b.provider_id))
            .then_with(|| a.model_id.cmp(&b.model_id))
            .then_with(|| a.attempt.cmp(&b.attempt))
    });
    runs
}

fn hash_new_arena(new: &NewArena) -> Result<String, DbError> {
    let bytes = serde_json::to_vec(new)?;
    Ok(crate::db::sha256_hex(&bytes))
}

/// Mirror the SQL repository's create validation closely enough that the API
/// tests exercise the same rejection classes as production.
fn validate_new_arena(new: &NewArena) -> Result<(), DbError> {
    if new.name.trim().is_empty() {
        return Err(DbError::InvalidInput("arena name must not be empty".into()));
    }
    if new.task_version == 0 {
        return Err(DbError::InvalidInput(
            "task_version must be at least 1".into(),
        ));
    }
    if new.task_prompt.trim().is_empty() {
        return Err(DbError::InvalidInput(
            "task prompt must not be empty".into(),
        ));
    }
    if new.prompt_sha256.len() != 64 || !new.prompt_sha256.chars().all(|c| c.is_ascii_hexdigit()) {
        return Err(DbError::InvalidInput(
            "prompt_sha256 must be a 64-character hex digest".into(),
        ));
    }
    if new.repetitions == 0 || new.repetitions > MAX_REPETITIONS {
        return Err(DbError::InvalidInput("invalid repetitions".into()));
    }
    if new.models.is_empty() || new.models.len() > MAX_MODELS {
        return Err(DbError::InvalidInput("invalid model count".into()));
    }
    if new.max_cost_usd.is_some_and(|cost| cost.is_sign_negative()) {
        return Err(DbError::InvalidInput(
            "max_cost_usd must not be negative".into(),
        ));
    }
    let mut tuples = std::collections::BTreeSet::new();
    for model in &new.models {
        if model.provider_id.trim().is_empty()
            || model.model_id.trim().is_empty()
            || model.reasoning.trim().is_empty()
        {
            return Err(DbError::InvalidInput(
                "model provider/model/reasoning must not be empty".into(),
            ));
        }
        if model.max_output_tokens == 0 {
            return Err(DbError::InvalidInput(
                "max_output_tokens must be greater than zero".into(),
            ));
        }
        let reasoning = clamp_reasoning(&model.reasoning, model.reasoning_levels.as_deref());
        if !tuples.insert((model.provider_id.clone(), model.model_id.clone(), reasoning)) {
            return Err(DbError::InvalidInput(
                "duplicate provider/model/reasoning entry".into(),
            ));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn arena(id: &str, status: ArenaStatus, created_at: &str) -> Arena {
        Arena {
            id: id.into(),
            name: "test".into(),
            task_id: "website".into(),
            task_version: 1,
            task_prompt: "prompt".into(),
            prompt_sha256: "a".repeat(64),
            catalog_version: None,
            config: serde_json::json!({}),
            status,
            created_at: created_at.into(),
            started_at: None,
            finished_at: None,
            total_cost_usd: None,
            error: None,
        }
    }

    fn run(id: &str, arena_id: &str, status: RunStatus) -> Run {
        Run {
            id: id.into(),
            arena_id: arena_id.into(),
            export_run_id: "website_2026-12-01T12-00-00-000Z".into(),
            provider_id: "openai".into(),
            model_id: "gpt-5.5".into(),
            reasoning: "high".into(),
            max_output_tokens: 16_384,
            repetition: 1,
            attempt: 1,
            status,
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

    fn new_arena(reasoning: &str) -> NewArena {
        NewArena {
            name: "test".into(),
            task_id: "website".into(),
            task_version: 1,
            task_prompt: "prompt".into(),
            prompt_sha256: "a".repeat(64),
            catalog_version: None,
            config: serde_json::json!({}),
            models: vec![crate::db::NewRun {
                provider_id: "openai".into(),
                model_id: "gpt-5.5".into(),
                reasoning: reasoning.into(),
                reasoning_levels: Some(vec!["low".into(), "high".into()]),
                max_output_tokens: 1024,
            }],
            repetitions: 1,
            max_cost_usd: None,
        }
    }

    #[tokio::test]
    async fn create_is_idempotent_and_rejects_body_changes() {
        let repo = MemoryRepository::new();
        let first = repo
            .create_arena(new_arena("medium"), Some("key-1"))
            .await
            .unwrap();
        assert!(!first.was_replayed());
        let replay = repo
            .create_arena(new_arena("medium"), Some("key-1"))
            .await
            .unwrap();
        assert!(replay.was_replayed());
        assert_eq!(first.arena().id, replay.arena().id);
        assert_eq!(first.runs().len(), 1);
        assert_eq!(first.runs()[0].reasoning, "high", "clamped to declared");

        let conflict = repo
            .create_arena(new_arena("low"), Some("key-1"))
            .await
            .unwrap_err();
        assert!(matches!(conflict, DbError::Conflict));
    }

    #[tokio::test]
    async fn duplicate_tuples_are_rejected_before_insert() {
        let repo = MemoryRepository::new();
        let mut new = new_arena("high");
        let mut duplicate = new.models[0].clone();
        duplicate.reasoning = "medium".into();
        new.models.push(duplicate);
        let error = repo.create_arena(new, None).await.unwrap_err();
        assert!(matches!(error, DbError::InvalidInput(_)), "{error}");
    }

    #[tokio::test]
    async fn cancel_and_retry_follow_the_lifecycle() {
        let repo = MemoryRepository::new();
        repo.seed(
            arena(
                "5a4b3c2d-1e0f-4a5b-8c7d-9e0f1a2b3c4d",
                ArenaStatus::Running,
                "2026-12-01T12:00:00.000Z",
            ),
            vec![run(
                "0f1e2d3c-4b5a-6978-8796-a5b4c3d2e1f0",
                "5a4b3c2d-1e0f-4a5b-8c7d-9e0f1a2b3c4d",
                RunStatus::Running,
            )],
        );
        let arena_id = Uuid::parse_str("5a4b3c2d-1e0f-4a5b-8c7d-9e0f1a2b3c4d").unwrap();
        let cancelled = repo.cancel_arena(arena_id).await.unwrap();
        assert_eq!(cancelled.status, ArenaStatus::Cancelled);
        let runs = repo.runs_for_arena(arena_id).await.unwrap();
        assert_eq!(runs[0].status, RunStatus::Cancelled);
        assert_eq!(runs[0].agent_status, Some(AgentStatus::Cancelled));

        let run_id = Uuid::parse_str("0f1e2d3c-4b5a-6978-8796-a5b4c3d2e1f0").unwrap();
        let retried = repo.retry_run(run_id).await.unwrap();
        assert_eq!(retried.status, RunStatus::Queued);
        assert_eq!(retried.attempt, 2);
        assert_eq!(
            retried.retry_of.as_deref(),
            Some(run_id.to_string().as_str())
        );
        let arena = repo.get_arena(arena_id).await.unwrap();
        assert_eq!(arena.status, ArenaStatus::Running);
    }

    #[tokio::test]
    async fn list_orders_newest_first_and_applies_the_cursor() {
        let repo = MemoryRepository::new();
        for (i, id) in [
            "00000000-0000-4000-8000-000000000001",
            "00000000-0000-4000-8000-000000000002",
            "00000000-0000-4000-8000-000000000003",
        ]
        .iter()
        .enumerate()
        {
            repo.seed(
                arena(
                    id,
                    ArenaStatus::Queued,
                    &format!("2026-12-0{}T12:00:00.000Z", i + 1),
                ),
                vec![],
            );
        }
        let page = repo.list_arenas(2, None).await.unwrap();
        assert_eq!(page.len(), 2);
        assert_eq!(page[0].id, "00000000-0000-4000-8000-000000000003");
        assert_eq!(page[1].id, "00000000-0000-4000-8000-000000000002");
        let cursor = ArenaCursor {
            created_at: parse_ts(&page[1].created_at),
            id: Uuid::parse_str(&page[1].id).unwrap(),
        };
        let next = repo.list_arenas(2, Some(cursor)).await.unwrap();
        assert_eq!(next.len(), 1);
        assert_eq!(next[0].id, "00000000-0000-4000-8000-000000000001");
    }
}
