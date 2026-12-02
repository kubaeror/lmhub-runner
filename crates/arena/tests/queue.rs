//! Integration tests for the Postgres repository/queue and the Docker
//! lifecycle.
//!
//! Both suites skip cleanly when their dependency is unavailable and
//! `ARENA_REQUIRE_INTEGRATION` is not set:
//! - database tests require `TEST_DATABASE_URL`;
//! - Docker tests require a reachable daemon and the `node:26-bookworm-slim`
//!   image locally.
//!
//! Set `ARENA_REQUIRE_INTEGRATION=1` to turn a missing dependency into a hard
//! failure (the live verification command uses this).
//!
//! Database tests share one database, so they serialize on a process-wide
//! mutex and truncate the tables before each case.

use lmhub_arena::db::{
    export_id_retry_count, export_run_id, format_timestamp, reset_export_id_retry_count,
    sha256_hex, ArenaRepository, DbError, NewArena, NewRun, RunContainerRef, RunFinish,
    MAX_LIST_LIMIT,
};
use lmhub_arena::docker::{DockerRuntime, LaunchSpec, RUN_LABEL};
use lmhub_arena::llm_proxy::{RepositoryAuthorizer, RunAuthorizer};
use lmhub_arena::queue;
use lmhub_arena::types::{
    scenario_from_run_id, AgentStatus, ArenaStatus, BuildStatus, ExportState, PreviewStatus,
    RunStatus,
};
use rust_decimal::Decimal;
use serde_json::json;
use sqlx::types::Uuid;
use std::collections::HashSet;
use std::sync::{Arc, OnceLock};
use std::time::Duration;
use time::OffsetDateTime;

const STUB_IMAGE: &str = "alpine:3.20";

static DB_LOCK: OnceLock<tokio::sync::Mutex<()>> = OnceLock::new();
static DOCKER_LOCK: OnceLock<tokio::sync::Mutex<()>> = OnceLock::new();

async fn lock_db() -> tokio::sync::MutexGuard<'static, ()> {
    DB_LOCK
        .get_or_init(|| tokio::sync::Mutex::new(()))
        .lock()
        .await
}

async fn lock_docker() -> (tokio::sync::MutexGuard<'static, ()>, Option<std::fs::File>) {
    let guard = DOCKER_LOCK
        .get_or_init(|| tokio::sync::Mutex::new(()))
        .lock()
        .await;
    (guard, cross_process_docker_lock())
}

/// Serialize Docker suites across test binaries. The in-process mutex only
/// covers this binary; the queue and dispatcher integration tests can run
/// concurrently under nextest.
fn cross_process_docker_lock() -> Option<std::fs::File> {
    #[cfg(unix)]
    {
        use std::os::unix::io::AsRawFd;
        let file = std::fs::OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .truncate(false)
            .open("/tmp/lmhub-arena-docker-suite.lock")
            .ok()?;
        // Blocking is fine in tests: the lock is held only for one Docker case.
        let result = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX) };
        if result == 0 {
            Some(file)
        } else {
            None
        }
    }
    #[cfg(not(unix))]
    {
        None
    }
}

fn require_integration() -> bool {
    std::env::var("ARENA_REQUIRE_INTEGRATION")
        .map(|value| value == "1")
        .unwrap_or(false)
}

async fn test_repo() -> Option<ArenaRepository> {
    let url = match std::env::var("TEST_DATABASE_URL") {
        Ok(url) => url,
        Err(_) if require_integration() => {
            panic!("ARENA_REQUIRE_INTEGRATION=1 but TEST_DATABASE_URL is not set")
        }
        Err(_) => {
            eprintln!("skipping database tests: TEST_DATABASE_URL is not set");
            return None;
        }
    };
    let repo = match ArenaRepository::connect(&url).await {
        Ok(repo) => repo,
        Err(error) => panic!("TEST_DATABASE_URL is set but the database is unreachable: {error}"),
    };
    repo.migrate().await.expect("migrations apply");
    Some(repo)
}

async fn reset(repo: &ArenaRepository) {
    sqlx::query("TRUNCATE TABLE idempotency_keys, run_tokens, runs, arenas, schedules CASCADE")
        .execute(repo.pool())
        .await
        .expect("truncate arena tables");
}

async fn locked_repo() -> Option<(ArenaRepository, tokio::sync::MutexGuard<'static, ()>)> {
    let repo = test_repo().await?;
    let guard = lock_db().await;
    reset(&repo).await;
    Some((repo, guard))
}

fn new_arena(models: &[(&str, &str, &str)], repetitions: u32) -> NewArena {
    NewArena {
        name: "nightly".into(),
        task_id: "website".into(),
        task_version: 1,
        task_prompt: "Build a website from scratch.".into(),
        prompt_sha256: "a".repeat(64),
        catalog_version: Some("catalog-2026-12-01".into()),
        config: json!({"notes": "test"}),
        models: models
            .iter()
            .map(|(provider, model, reasoning)| NewRun {
                provider_id: (*provider).to_string(),
                model_id: (*model).to_string(),
                reasoning: (*reasoning).to_string(),
                reasoning_levels: None,
                max_output_tokens: lmhub_arena::db::DEFAULT_MAX_OUTPUT_TOKENS,
            })
            .collect(),
        repetitions,
        max_cost_usd: Some(Decimal::new(500, 2)),
    }
}

fn uuid_of(run: &lmhub_arena::types::Run) -> Uuid {
    Uuid::parse_str(&run.id).unwrap()
}

fn arena_uuid(arena: &lmhub_arena::types::Arena) -> Uuid {
    Uuid::parse_str(&arena.id).unwrap()
}

fn finish(cost: Decimal) -> RunFinish {
    finish_with_cost(Some(cost))
}

fn finish_with_cost(cost: Option<Decimal>) -> RunFinish {
    RunFinish {
        agent_status: AgentStatus::Completed,
        build_status: BuildStatus::Success,
        preview_status: PreviewStatus::Success,
        preview_available: true,
        finished_at: OffsetDateTime::now_utc(),
        queue_ms: Some(3),
        agent_ms: Some(1000),
        install_ms: Some(2000),
        build_ms: Some(3000),
        screenshot_ms: Some(4000),
        tokens: Some(json!({"input": 10, "output": 20, "total": 30})),
        cost_usd: cost,
        tool_stats: Some(json!({"write_file": 2})),
        error_kind: None,
        error_message: None,
    }
}

fn assert_invalid<T: std::fmt::Debug>(result: Result<T, DbError>) {
    match result {
        Err(DbError::InvalidTransition { .. }) => {}
        other => panic!("expected InvalidTransition, got {other:?}"),
    }
}

fn assert_unique_violation(error: sqlx::Error) {
    match error {
        sqlx::Error::Database(db) => assert!(db.is_unique_violation(), "not a unique violation"),
        other => panic!("expected a database error, got {other:?}"),
    }
}

#[tokio::test]
async fn create_arena_inserts_all_runs_atomically_and_lists_them() {
    let Some((repo, _guard)) = locked_repo().await else {
        eprintln!("skipping: TEST_DATABASE_URL is not set");
        return;
    };

    let outcome = repo
        .create_arena(
            new_arena(
                &[
                    ("openai", "gpt-5.5", "high"),
                    ("anthropic", "claude-sonnet-4-5", "low"),
                ],
                2,
            ),
            None,
        )
        .await
        .unwrap();
    assert!(!outcome.was_replayed());
    assert_eq!(outcome.runs().len(), 4);
    let arena = outcome.arena();
    assert_eq!(arena.status, ArenaStatus::Queued);
    assert_eq!(arena.config["maxCostUsd"], json!(5.00));
    assert!(arena.started_at.is_none());
    assert!(arena.total_cost_usd.is_none());

    let mut export_ids = HashSet::new();
    for run in outcome.runs() {
        assert_eq!(run.status, RunStatus::Queued);
        assert_eq!(run.export_state, ExportState::Pending);
        assert_eq!(run.attempt, 1);
        assert_eq!(run.arena_id, arena.id);
        assert!(["openai", "anthropic"].contains(&run.provider_id.as_str()));
        assert_eq!(run.agent_status, None);
        assert_eq!(scenario_from_run_id(&run.export_run_id), Some("website"));
        assert!(run.export_run_id.starts_with("website_"));
        assert!(export_ids.insert(run.export_run_id.clone()));
        assert_eq!(
            format_timestamp(
                OffsetDateTime::parse(
                    &run.created_at,
                    &time::format_description::well_known::Rfc3339
                )
                .unwrap()
            )
            .unwrap(),
            run.created_at
        );
    }
    let repetitions: HashSet<u32> = outcome.runs().iter().map(|run| run.repetition).collect();
    assert_eq!(repetitions, HashSet::from([1, 2]));

    let listed = repo.list_arenas(10, None).await.unwrap();
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].id, arena.id);

    // A second arena exercises newest-first keyset pagination.
    tokio::time::sleep(Duration::from_millis(2)).await;
    let second = repo
        .create_arena(new_arena(&[("openai", "gpt-5.5", "high")], 1), None)
        .await
        .unwrap();
    let first_page = repo.list_arenas(1, None).await.unwrap();
    assert_eq!(first_page.len(), 1);
    assert_eq!(first_page[0].id, second.arena().id);
    let cursor = lmhub_arena::db::ArenaCursor {
        created_at: OffsetDateTime::parse(
            &first_page[0].created_at,
            &time::format_description::well_known::Rfc3339,
        )
        .unwrap(),
        id: arena_uuid(&first_page[0]),
    };
    let second_page = repo.list_arenas(1, Some(cursor)).await.unwrap();
    assert_eq!(second_page.len(), 1);
    assert_eq!(second_page[0].id, arena.id);

    assert_eq!(
        repo.list_arenas(MAX_LIST_LIMIT + 100, None)
            .await
            .unwrap()
            .len(),
        2
    );
    assert!(matches!(
        repo.list_arenas(0, None).await,
        Err(DbError::InvalidInput(_))
    ));
}

#[tokio::test]
async fn unique_constraints_prevent_duplicate_runs_and_export_ids() {
    let Some((repo, _guard)) = locked_repo().await else {
        eprintln!("skipping: TEST_DATABASE_URL is not set");
        return;
    };
    let outcome = repo
        .create_arena(new_arena(&[("openai", "gpt-5.5", "high")], 1), None)
        .await
        .unwrap();
    let arena = outcome.arena();
    let original = outcome.runs()[0].clone();
    let arena_id = arena_uuid(arena);

    // Same `(arena, provider, model, reasoning, repetition, attempt)` tuple.
    let duplicate_tuple = sqlx::query(
        "INSERT INTO runs \
         (id, arena_id, export_run_id, provider_id, model_id, reasoning, repetition, \
          attempt, status, created_at, export_state) \
         VALUES ($1, $2, $3, $4, $5, $6, 1, 1, 'queued', now(), 'pending')",
    )
    .bind(Uuid::new_v4())
    .bind(arena_id)
    .bind("website_2099-01-01T00-00-00-000Z")
    .bind(&original.provider_id)
    .bind(&original.model_id)
    .bind(&original.reasoning)
    .execute(repo.pool())
    .await
    .unwrap_err();
    assert_unique_violation(duplicate_tuple);

    // Same globally unique export id, different run tuple.
    let duplicate_export = sqlx::query(
        "INSERT INTO runs \
         (id, arena_id, export_run_id, provider_id, model_id, reasoning, repetition, \
          attempt, status, created_at, export_state) \
         VALUES ($1, $2, $3, 'other', 'other-model', 'low', 9, 9, 'queued', now(), 'pending')",
    )
    .bind(Uuid::new_v4())
    .bind(arena_id)
    .bind(&original.export_run_id)
    .execute(repo.pool())
    .await
    .unwrap_err();
    assert_unique_violation(duplicate_export);

    // A retry attempt is allowed because `attempt` is part of the tuple.
    sqlx::query(
        "INSERT INTO runs \
         (id, arena_id, export_run_id, provider_id, model_id, reasoning, repetition, \
          attempt, status, created_at, export_state) \
         VALUES ($1, $2, $3, $4, $5, $6, 1, 2, 'queued', now(), 'pending')",
    )
    .bind(Uuid::new_v4())
    .bind(arena_id)
    .bind("website_2099-01-01T00-00-00-001Z")
    .bind(&original.provider_id)
    .bind(&original.model_id)
    .bind(&original.reasoning)
    .execute(repo.pool())
    .await
    .unwrap();
}

#[tokio::test]
async fn retry_increments_attempt_and_links_the_previous_run() {
    let Some((repo, _guard)) = locked_repo().await else {
        eprintln!("skipping: TEST_DATABASE_URL is not set");
        return;
    };
    let mut arena = new_arena(&[("openai", "gpt-5.5", "high")], 1);
    arena.models[0].max_output_tokens = 2_048;
    let outcome = repo.create_arena(arena, None).await.unwrap();
    let original = outcome.runs()[0].clone();
    assert_eq!(original.max_output_tokens, 2_048);
    let original_id = uuid_of(&original);

    let claimed = repo.claim_run().await.unwrap().unwrap();
    assert_eq!(claimed.id, original.id);
    let failed = repo
        .mark_failed(original_id, "container_start", "daemon rejected the create")
        .await
        .unwrap();
    assert_eq!(failed.status, RunStatus::Failed);
    assert_eq!(failed.error_kind.as_deref(), Some("container_start"));
    assert_eq!(
        repo.get_arena(arena_uuid(outcome.arena()))
            .await
            .unwrap()
            .status,
        ArenaStatus::Failed,
        "an arena whose only run failed is terminal until retried"
    );

    let retry = repo.retry_run(original_id).await.unwrap();
    assert_eq!(retry.attempt, 2);
    assert_eq!(retry.repetition, original.repetition);
    assert_eq!(retry.max_output_tokens, original.max_output_tokens);
    assert_eq!(retry.retry_of.as_deref(), Some(original.id.as_str()));
    assert_eq!(retry.status, RunStatus::Queued);
    assert_ne!(retry.id, original.id);
    assert_ne!(retry.export_run_id, original.export_run_id);
    assert_eq!(scenario_from_run_id(&retry.export_run_id), Some("website"));
    assert_eq!(
        repo.get_arena(arena_uuid(outcome.arena()))
            .await
            .unwrap()
            .status,
        ArenaStatus::Running,
        "an explicit retry reopens a failed arena"
    );

    // A second retry of the same previous run collides on `attempt`.
    assert!(matches!(
        repo.retry_run(original_id).await,
        Err(DbError::Conflict)
    ));

    // Only failed/cancelled runs can be retried.
    let running = repo.claim_run().await.unwrap().unwrap();
    assert_eq!(running.id, retry.id);
    repo.mark_running(
        uuid_of(&running),
        RunContainerRef {
            container_id: "ctr-retry",
            volume_name: "vol-retry",
        },
    )
    .await
    .unwrap();
    assert_invalid(repo.retry_run(uuid_of(&running)).await);
}

#[tokio::test]
async fn idempotency_replay_returns_the_same_arena_and_conflicts_on_a_new_body() {
    let Some((repo, _guard)) = locked_repo().await else {
        eprintln!("skipping: TEST_DATABASE_URL is not set");
        return;
    };
    let body = new_arena(&[("openai", "gpt-5.5", "high")], 1);
    let first = repo
        .create_arena(body.clone(), Some("key-1"))
        .await
        .unwrap();
    let first_id = first.arena().id.clone();
    let first_run_ids: Vec<String> = first.runs().iter().map(|run| run.id.clone()).collect();

    let replay = repo
        .create_arena(body.clone(), Some("key-1"))
        .await
        .unwrap();
    assert!(replay.was_replayed());
    assert_eq!(replay.arena().id, first_id);
    assert_eq!(
        replay
            .runs()
            .iter()
            .map(|run| run.id.clone())
            .collect::<Vec<_>>(),
        first_run_ids
    );
    assert_eq!(repo.list_arenas(10, None).await.unwrap().len(), 1);

    let mut changed = body.clone();
    changed.name = "different body".into();
    assert!(matches!(
        repo.create_arena(changed, Some("key-1")).await,
        Err(DbError::Conflict)
    ));
    assert_eq!(repo.list_arenas(10, None).await.unwrap().len(), 1);

    let other_key = repo
        .create_arena(body.clone(), Some("key-2"))
        .await
        .unwrap();
    assert!(!other_key.was_replayed());
    assert_ne!(other_key.arena().id, first_id);

    let (stored_hash, stored_arena): (String, Uuid) =
        sqlx::query_as("SELECT request_hash, arena_id FROM idempotency_keys WHERE key = 'key-1'")
            .fetch_one(repo.pool())
            .await
            .unwrap();
    assert_eq!(stored_hash.len(), 64);
    assert_eq!(stored_arena.to_string(), first_id);
}

#[tokio::test]
async fn concurrent_idempotency_requests_converge_on_one_arena() {
    let Some((repo, _guard)) = locked_repo().await else {
        eprintln!("skipping: TEST_DATABASE_URL is not set");
        return;
    };
    let body = new_arena(&[("openai", "gpt-5.5", "high")], 1);
    let (first, second) = tokio::join!(
        repo.create_arena(body.clone(), Some("race-key")),
        repo.create_arena(body.clone(), Some("race-key"))
    );
    let first = first.unwrap();
    let second = second.unwrap();
    assert_eq!(first.arena().id, second.arena().id);
    assert_eq!(
        usize::from(first.was_replayed()) + usize::from(second.was_replayed()),
        1,
        "exactly one request must create and one must replay"
    );
    assert_eq!(repo.list_arenas(10, None).await.unwrap().len(), 1);

    let mut changed = body.clone();
    changed.name = "changed".into();
    let conflict = repo.create_arena(changed, Some("race-key")).await;
    assert!(matches!(conflict, Err(DbError::Conflict)));
}

#[tokio::test]
async fn skip_locked_claims_each_run_once() {
    let Some((repo, _guard)) = locked_repo().await else {
        eprintln!("skipping: TEST_DATABASE_URL is not set");
        return;
    };
    let outcome = repo
        .create_arena(
            new_arena(
                &[
                    ("openai", "gpt-5.5", "high"),
                    ("anthropic", "claude-sonnet-4-5", "low"),
                ],
                1,
            ),
            None,
        )
        .await
        .unwrap();
    let arena_id = outcome.arena().id.clone();

    let (a, b) = tokio::join!(repo.claim_run(), repo.claim_run());
    let a = a.unwrap().expect("first concurrent claim");
    let b = b.unwrap().expect("second concurrent claim");
    assert_ne!(a.id, b.id);
    assert_eq!(a.status, RunStatus::Starting);
    assert_eq!(b.status, RunStatus::Starting);
    assert!(a.queue_ms.is_some());
    assert!(repo.claim_run().await.unwrap().is_none());
    assert_eq!(
        repo.get_arena(Uuid::parse_str(&arena_id).unwrap())
            .await
            .unwrap()
            .status,
        ArenaStatus::Running
    );
}

#[tokio::test]
async fn invalid_transitions_are_rejected() {
    let Some((repo, _guard)) = locked_repo().await else {
        eprintln!("skipping: TEST_DATABASE_URL is not set");
        return;
    };
    let outcome = repo
        .create_arena(new_arena(&[("openai", "gpt-5.5", "high")], 1), None)
        .await
        .unwrap();
    let run = outcome.runs()[0].clone();
    let run_id = uuid_of(&run);
    let refs = RunContainerRef {
        container_id: "ctr",
        volume_name: "vol",
    };

    assert_invalid(repo.mark_running(run_id, refs).await);
    assert_invalid(
        repo.mark_failed(run_id, "early", "queued runs are not running yet")
            .await,
    );
    assert_invalid(repo.mark_finished(run_id, finish(Decimal::new(1, 2))).await);

    repo.claim_run().await.unwrap().unwrap();
    assert_invalid(repo.mark_finished(run_id, finish(Decimal::new(1, 2))).await);
    repo.mark_running(run_id, refs).await.unwrap();
    assert_invalid(repo.mark_running(run_id, refs).await);

    repo.mark_finished(run_id, finish(Decimal::new(1, 2)))
        .await
        .unwrap();
    assert_invalid(
        repo.mark_failed(run_id, "late", "finished is terminal")
            .await,
    );
    assert_invalid(repo.cancel_run(run_id).await);
    assert_invalid(repo.cancel_arena(arena_uuid(outcome.arena())).await);
}

#[tokio::test]
async fn run_tokens_are_hashed_expiring_and_revocable() {
    let Some((repo, _guard)) = locked_repo().await else {
        eprintln!("skipping: TEST_DATABASE_URL is not set");
        return;
    };
    let outcome = repo
        .create_arena(new_arena(&[("openai", "gpt-5.5", "high")], 1), None)
        .await
        .unwrap();
    let run = outcome.runs()[0].clone();
    let run_id = uuid_of(&run);

    let token = repo
        .create_run_token(run_id, Duration::from_secs(60))
        .await
        .unwrap();
    assert_eq!(token.token.len(), 43, "32 bytes base64url without padding");
    assert!(!token.token.contains('='));
    assert!(!format!("{token:?}").contains(&token.token));

    let stored_hash: String =
        sqlx::query_scalar("SELECT token_hash FROM run_tokens WHERE run_id = $1")
            .bind(run_id)
            .fetch_one(repo.pool())
            .await
            .unwrap();
    assert_ne!(stored_hash, token.token);
    assert_eq!(stored_hash, sha256_hex(token.token.as_bytes()));
    assert_eq!(
        repo.validate_run_token(run_id, &token.token)
            .await
            .unwrap()
            .id,
        run.id
    );
    assert!(matches!(
        repo.validate_run_token(run_id, "not-the-token").await,
        Err(DbError::InvalidToken)
    ));

    // Rotation invalidates the previous plaintext.
    let rotated = repo
        .create_run_token(run_id, Duration::from_secs(60))
        .await
        .unwrap();
    assert!(matches!(
        repo.validate_run_token(run_id, &token.token).await,
        Err(DbError::InvalidToken)
    ));
    repo.validate_run_token(run_id, &rotated.token)
        .await
        .unwrap();

    sqlx::query("UPDATE run_tokens SET expires_at = now() - interval '1 second' WHERE run_id = $1")
        .bind(run_id)
        .execute(repo.pool())
        .await
        .unwrap();
    assert!(matches!(
        repo.validate_run_token(run_id, &rotated.token).await,
        Err(DbError::TokenExpired)
    ));

    sqlx::query("UPDATE run_tokens SET expires_at = now() + interval '1 hour' WHERE run_id = $1")
        .bind(run_id)
        .execute(repo.pool())
        .await
        .unwrap();
    assert_eq!(repo.revoke_run_tokens(run_id).await.unwrap(), 1);
    assert_eq!(repo.revoke_run_tokens(run_id).await.unwrap(), 0);
    assert!(matches!(
        repo.validate_run_token(run_id, &rotated.token).await,
        Err(DbError::TokenRevoked)
    ));

    let active = repo
        .create_run_token(run_id, Duration::from_secs(60))
        .await
        .unwrap();
    repo.claim_run().await.unwrap().unwrap();
    repo.mark_running(
        run_id,
        RunContainerRef {
            container_id: "ctr-token",
            volume_name: "vol-token",
        },
    )
    .await
    .unwrap();
    repo.mark_finished(run_id, finish(Decimal::new(1, 2)))
        .await
        .unwrap();
    assert!(matches!(
        repo.validate_run_token(run_id, &active.token).await,
        Err(DbError::TokenRevoked)
    ));
    assert!(matches!(
        repo.create_run_token(run_id, Duration::from_secs(60)).await,
        Err(DbError::TokenRunTerminal(_))
    ));
    assert!(matches!(
        repo.create_run_token(run_id, Duration::ZERO).await,
        Err(DbError::InvalidInput(_))
    ));
    assert!(matches!(
        repo.create_run_token(Uuid::new_v4(), Duration::from_secs(60))
            .await,
        Err(DbError::RunNotFound(_))
    ));
}

#[tokio::test]
async fn run_tokens_are_validated_without_a_run_id() {
    let Some((repo, _guard)) = locked_repo().await else {
        eprintln!("skipping: TEST_DATABASE_URL is not set");
        return;
    };
    let outcome = repo
        .create_arena(
            new_arena(
                &[
                    ("openai", "gpt-5.5", "high"),
                    ("anthropic", "claude-x", "high"),
                ],
                1,
            ),
            None,
        )
        .await
        .unwrap();
    let first = outcome.runs()[0].clone();
    let second = outcome.runs()[1].clone();
    let first_token = repo
        .create_run_token(uuid_of(&first), Duration::from_secs(60))
        .await
        .unwrap();
    let second_token = repo
        .create_run_token(uuid_of(&second), Duration::from_secs(60))
        .await
        .unwrap();

    assert_eq!(
        repo.validate_any_run_token(&first_token.token)
            .await
            .unwrap()
            .id,
        first.id
    );
    assert_eq!(
        repo.validate_any_run_token(&second_token.token)
            .await
            .unwrap()
            .id,
        second.id
    );
    assert!(matches!(
        repo.validate_any_run_token("not-the-token").await,
        Err(DbError::InvalidToken)
    ));

    sqlx::query("UPDATE run_tokens SET expires_at = now() - interval '1 second' WHERE run_id = $1")
        .bind(uuid_of(&first))
        .execute(repo.pool())
        .await
        .unwrap();
    assert!(matches!(
        repo.validate_any_run_token(&first_token.token).await,
        Err(DbError::TokenExpired)
    ));
    sqlx::query("UPDATE run_tokens SET expires_at = now() + interval '1 hour' WHERE run_id = $1")
        .bind(uuid_of(&first))
        .execute(repo.pool())
        .await
        .unwrap();
    assert_eq!(repo.revoke_run_tokens(uuid_of(&first)).await.unwrap(), 1);
    assert!(matches!(
        repo.validate_any_run_token(&first_token.token).await,
        Err(DbError::TokenRevoked)
    ));

    let claimed = repo.claim_run().await.unwrap().unwrap();
    let active = repo
        .create_run_token(uuid_of(&claimed), Duration::from_secs(60))
        .await
        .unwrap();
    repo.mark_running(
        uuid_of(&claimed),
        RunContainerRef {
            container_id: "ctr-token-only",
            volume_name: "vol-token-only",
        },
    )
    .await
    .unwrap();
    // Every production terminal path also revokes the token. Mutate the status
    // directly here so the run-status guard is exercised in isolation rather
    // than being shadowed by the revocation check.
    sqlx::query("UPDATE runs SET status = 'finished' WHERE id = $1")
        .bind(uuid_of(&claimed))
        .execute(repo.pool())
        .await
        .unwrap();
    assert!(matches!(
        repo.validate_any_run_token(&active.token).await,
        Err(DbError::TokenRunTerminal(_))
    ));
}

#[tokio::test]
async fn repository_authorizer_resolves_the_run_and_arena_budget() {
    let Some((repo, _guard)) = locked_repo().await else {
        eprintln!("skipping: TEST_DATABASE_URL is not set");
        return;
    };
    let outcome = repo
        .create_arena(new_arena(&[("openai", "gpt-5.5", "high")], 1), None)
        .await
        .unwrap();
    let run = outcome.runs()[0].clone();
    let token = repo
        .create_run_token(uuid_of(&run), Duration::from_secs(60))
        .await
        .unwrap();
    let authorizer = RepositoryAuthorizer::new(Arc::new(repo.clone()));

    let authorized = authorizer.authorize(&token.token).await.unwrap();
    assert_eq!(authorized.run.id, run.id);
    assert_eq!(authorized.provider_id, "openai");
    assert_eq!(authorized.model_id, "gpt-5.5");
    assert_eq!(authorized.reasoning, "high");
    assert_eq!(
        authorized.max_output_tokens,
        lmhub_arena::db::DEFAULT_MAX_OUTPUT_TOKENS
    );
    assert_eq!(authorized.arena_id, run.arena_id);
    let budget = authorized.budget_remaining.unwrap();
    assert!((budget - 5.0).abs() < 1e-9, "budget was {budget}");

    // Persisted run costs reduce the remaining budget without inventing a
    // value for unpriced runs (they are simply absent from the sum).
    sqlx::query("UPDATE runs SET cost_usd = 4.25 WHERE id = $1")
        .bind(uuid_of(&run))
        .execute(repo.pool())
        .await
        .unwrap();
    let authorized = authorizer.authorize(&token.token).await.unwrap();
    let budget = authorized.budget_remaining.unwrap();
    assert!((budget - 0.75).abs() < 1e-9, "budget was {budget}");

    assert!(authorizer.authorize("not-the-token").await.is_err());
}

#[tokio::test]
async fn create_arena_persists_the_clamped_reasoning_and_output_cap() {
    let Some((repo, _guard)) = locked_repo().await else {
        eprintln!("skipping: TEST_DATABASE_URL is not set");
        return;
    };

    let mut restricted = new_arena(&[("openai", "gpt-5.5", "medium")], 1);
    restricted.models[0].reasoning_levels = Some(vec!["high".to_string(), "max".to_string()]);
    restricted.models[0].max_output_tokens = 2_048;
    let outcome = repo.create_arena(restricted, None).await.unwrap();
    let run = outcome.runs()[0].clone();
    assert_eq!(
        run.reasoning, "high",
        "requested medium must persist as high"
    );
    assert_eq!(run.max_output_tokens, 2_048);

    let token = repo
        .create_run_token(uuid_of(&run), Duration::from_secs(60))
        .await
        .unwrap();
    let authorized = RepositoryAuthorizer::new(Arc::new(repo.clone()))
        .authorize(&token.token)
        .await
        .unwrap();
    assert_eq!(authorized.reasoning, "high");
    assert_eq!(authorized.max_output_tokens, 2_048);

    let unrestricted = new_arena(&[("openai", "gpt-5.5", "medium")], 1);
    let outcome = repo.create_arena(unrestricted, None).await.unwrap();
    assert_eq!(outcome.runs()[0].reasoning, "medium");
    assert_eq!(
        outcome.runs()[0].max_output_tokens,
        lmhub_arena::db::DEFAULT_MAX_OUTPUT_TOKENS
    );
}

#[tokio::test]
async fn cancel_arena_cancels_runs_and_revokes_tokens() {
    let Some((repo, _guard)) = locked_repo().await else {
        eprintln!("skipping: TEST_DATABASE_URL is not set");
        return;
    };
    let outcome = repo
        .create_arena(
            new_arena(
                &[
                    ("openai", "gpt-5.5", "high"),
                    ("anthropic", "claude-sonnet-4-5", "low"),
                ],
                1,
            ),
            None,
        )
        .await
        .unwrap();
    let run = outcome.runs()[0].clone();
    let run_id = uuid_of(&run);
    repo.claim_run().await.unwrap().unwrap();
    let token = repo
        .create_run_token(run_id, Duration::from_secs(600))
        .await
        .unwrap();

    let cancelled = repo
        .cancel_arena(arena_uuid(outcome.arena()))
        .await
        .unwrap();
    assert_eq!(cancelled.status, ArenaStatus::Cancelled);
    assert!(cancelled.finished_at.is_some());

    for run in repo
        .runs_for_arena(arena_uuid(outcome.arena()))
        .await
        .unwrap()
    {
        assert_eq!(run.status, RunStatus::Cancelled);
        assert_eq!(run.agent_status, Some(AgentStatus::Cancelled));
        assert_eq!(run.build_status, Some(BuildStatus::NotRun));
        assert_eq!(run.preview_status, Some(PreviewStatus::NotRun));
    }
    assert!(matches!(
        repo.validate_run_token(run_id, &token.token).await,
        Err(DbError::TokenRevoked) | Err(DbError::TokenRunTerminal(_))
    ));
    assert!(
        repo.claim_run().await.unwrap().is_none(),
        "runs in a cancelled arena must never be claimed"
    );
    assert_invalid(repo.cancel_arena(arena_uuid(&cancelled)).await);

    // Retrying a cancelled run explicitly reopens the cancelled arena.
    let retry = repo.retry_run(run_id).await.unwrap();
    assert_eq!(retry.attempt, 2);
    assert_eq!(retry.status, RunStatus::Queued);
    assert_eq!(
        repo.get_arena(arena_uuid(&cancelled)).await.unwrap().status,
        ArenaStatus::Running
    );
}

#[tokio::test]
async fn finishing_a_run_updates_the_arena_total_and_export_state() {
    let Some((repo, _guard)) = locked_repo().await else {
        eprintln!("skipping: TEST_DATABASE_URL is not set");
        return;
    };
    let outcome = repo
        .create_arena(new_arena(&[("openai", "gpt-5.5", "high")], 1), None)
        .await
        .unwrap();
    let run = outcome.runs()[0].clone();
    let run_id = uuid_of(&run);
    let arena_id = arena_uuid(outcome.arena());

    repo.claim_run().await.unwrap().unwrap();
    repo.mark_running(
        run_id,
        RunContainerRef {
            container_id: "ctr-finish",
            volume_name: "vol-finish",
        },
    )
    .await
    .unwrap();
    let finished = repo
        .mark_finished(run_id, finish(Decimal::new(1234, 2)))
        .await
        .unwrap();
    assert_eq!(finished.status, RunStatus::Finished);
    assert_eq!(finished.agent_status, Some(AgentStatus::Completed));
    assert_eq!(finished.build_status, Some(BuildStatus::Success));
    assert_eq!(finished.preview_status, Some(PreviewStatus::Success));
    assert_eq!(finished.queue_ms, Some(3));
    assert_eq!(finished.agent_ms, Some(1000));
    assert_eq!(finished.cost_usd, Some(12.34));
    assert!(finished.started_at.is_some());
    assert!(finished.finished_at.is_some());
    assert!(finished.preview_available);

    let arena = repo.get_arena(arena_id).await.unwrap();
    assert_eq!(arena.status, ArenaStatus::Finished);
    assert_eq!(arena.total_cost_usd, Some(12.34));
    assert!(arena.finished_at.is_some());

    let uploaded = repo
        .set_export_state(run_id, ExportState::Uploaded)
        .await
        .unwrap();
    assert_eq!(uploaded.export_state, ExportState::Uploaded);
    assert_eq!(
        repo.set_export_state(run_id, ExportState::Indexed)
            .await
            .unwrap()
            .export_state,
        ExportState::Indexed
    );
    assert_invalid(repo.set_export_state(run_id, ExportState::Pending).await);
    assert_invalid(repo.set_export_state(run_id, ExportState::Failed).await);

    // Recovery lists only starting/running runs.
    assert!(repo.recover().await.unwrap().is_empty());
}

#[tokio::test]
async fn export_state_cas_never_demotes_indexed() {
    let Some((repo, _guard)) = locked_repo().await else {
        eprintln!("skipping: TEST_DATABASE_URL is not set");
        return;
    };
    let outcome = repo
        .create_arena(new_arena(&[("openai", "gpt-5.5", "high")], 1), None)
        .await
        .unwrap();
    let run_id = uuid_of(&outcome.runs()[0]);
    repo.claim_run().await.unwrap().unwrap();
    repo.mark_running(
        run_id,
        RunContainerRef {
            container_id: "ctr-cas",
            volume_name: "vol-cas",
        },
    )
    .await
    .unwrap();
    repo.mark_finished(run_id, finish(Decimal::new(100, 2)))
        .await
        .unwrap();
    repo.set_export_state(run_id, ExportState::Uploaded)
        .await
        .unwrap();

    // Both start from `uploaded`; only one compare-and-swap may win. If
    // `indexed` wins, the failed transition must not demote it.
    let (indexed, failed) = tokio::join!(
        repo.set_export_state(run_id, ExportState::Indexed),
        repo.set_export_state(run_id, ExportState::Failed)
    );
    assert_eq!(
        usize::from(indexed.is_ok()) + usize::from(failed.is_ok()),
        1,
        "exactly one concurrent transition must win"
    );
    let final_state = repo.get_run(run_id).await.unwrap().export_state;
    assert!(matches!(
        final_state,
        ExportState::Indexed | ExportState::Failed
    ));
    assert_invalid(repo.set_export_state(run_id, ExportState::Pending).await);
    if final_state == ExportState::Indexed {
        assert_invalid(repo.set_export_state(run_id, ExportState::Failed).await);
    }
}

#[tokio::test]
async fn concurrent_cancel_and_finish_do_not_deadlock() {
    let Some((repo, _guard)) = locked_repo().await else {
        eprintln!("skipping: TEST_DATABASE_URL is not set");
        return;
    };
    let outcome = repo
        .create_arena(new_arena(&[("openai", "gpt-5.5", "high")], 1), None)
        .await
        .unwrap();
    let arena_id = arena_uuid(outcome.arena());
    let run_id = uuid_of(&outcome.runs()[0]);
    repo.claim_run().await.unwrap().unwrap();
    repo.mark_running(
        run_id,
        RunContainerRef {
            container_id: "ctr-race",
            volume_name: "vol-race",
        },
    )
    .await
    .unwrap();

    let (cancel, finish) = tokio::time::timeout(Duration::from_secs(10), async {
        tokio::join!(
            repo.cancel_arena(arena_id),
            repo.mark_finished(run_id, finish(Decimal::new(100, 2)))
        )
    })
    .await
    .expect("cancel/finish must not deadlock");
    assert_eq!(
        usize::from(cancel.is_ok()) + usize::from(finish.is_ok()),
        1,
        "exactly one transition must win; cancel={cancel:?} finish={finish:?}"
    );
    let run = repo.get_run(run_id).await.unwrap();
    let arena = repo.get_arena(arena_id).await.unwrap();
    match run.status {
        RunStatus::Cancelled => assert_eq!(arena.status, ArenaStatus::Cancelled),
        RunStatus::Finished => assert_eq!(arena.status, ArenaStatus::Finished),
        other => panic!("unexpected final run status {other:?}"),
    }
}

#[tokio::test]
async fn retry_reopens_a_finished_arena() {
    let Some((repo, _guard)) = locked_repo().await else {
        eprintln!("skipping: TEST_DATABASE_URL is not set");
        return;
    };
    let outcome = repo
        .create_arena(
            new_arena(
                &[
                    ("openai", "gpt-5.5", "high"),
                    ("anthropic", "claude-sonnet-4-5", "low"),
                ],
                1,
            ),
            None,
        )
        .await
        .unwrap();
    let arena_id = arena_uuid(outcome.arena());

    let finished = repo.claim_run().await.unwrap().unwrap();
    repo.mark_running(
        uuid_of(&finished),
        RunContainerRef {
            container_id: "ctr-finished",
            volume_name: "vol-finished",
        },
    )
    .await
    .unwrap();
    repo.mark_finished(uuid_of(&finished), finish(Decimal::new(100, 2)))
        .await
        .unwrap();
    let failed = repo.claim_run().await.unwrap().unwrap();
    repo.mark_running(
        uuid_of(&failed),
        RunContainerRef {
            container_id: "ctr-failed",
            volume_name: "vol-failed",
        },
    )
    .await
    .unwrap();
    repo.mark_failed(uuid_of(&failed), "container_start", "retry me")
        .await
        .unwrap();
    assert_eq!(
        repo.get_arena(arena_id).await.unwrap().status,
        ArenaStatus::Finished
    );

    let retry = repo.retry_run(uuid_of(&failed)).await.unwrap();
    assert_eq!(retry.attempt, 2);
    assert_eq!(retry.status, RunStatus::Queued);
    assert_eq!(
        repo.get_arena(arena_id).await.unwrap().status,
        ArenaStatus::Running,
        "retry is allowed for a finished arena and reopens it"
    );
}

#[tokio::test]
async fn concurrent_cancel_and_retry_never_strand_a_queued_attempt() {
    let Some((repo, _guard)) = locked_repo().await else {
        eprintln!("skipping: TEST_DATABASE_URL is not set");
        return;
    };
    let outcome = repo
        .create_arena(
            new_arena(
                &[
                    ("openai", "gpt-5.5", "high"),
                    ("anthropic", "claude-sonnet-4-5", "low"),
                ],
                1,
            ),
            None,
        )
        .await
        .unwrap();
    let arena_id = arena_uuid(outcome.arena());
    let failed_run = repo.claim_run().await.unwrap().unwrap();
    let failed_run_id = uuid_of(&failed_run);
    repo.mark_failed(failed_run_id, "container_start", "retry me")
        .await
        .unwrap();

    let (cancel, retry) = tokio::time::timeout(Duration::from_secs(10), async {
        tokio::join!(repo.cancel_arena(arena_id), repo.retry_run(failed_run_id))
    })
    .await
    .expect("cancel/retry must not deadlock");
    assert!(
        cancel.is_ok() || retry.is_ok(),
        "cancel={cancel:?} retry={retry:?}"
    );

    let arena = repo.get_arena(arena_id).await.unwrap();
    let runs = repo.runs_for_arena(arena_id).await.unwrap();
    if arena.status == ArenaStatus::Cancelled {
        assert!(
            runs.iter().all(|run| !matches!(
                run.status,
                RunStatus::Queued | RunStatus::Starting | RunStatus::Running
            )),
            "a cancelled arena must not contain claimable runs: {runs:?}"
        );
    } else {
        assert_eq!(arena.status, ArenaStatus::Running);
        let queued: Vec<_> = runs
            .iter()
            .filter(|run| run.status == RunStatus::Queued)
            .collect();
        assert_eq!(queued.len(), 1, "the retry should be the only queued run");
        assert_eq!(queued[0].retry_of.as_deref(), Some(failed_run.id.as_str()));
    }
}

#[tokio::test]
async fn arena_total_is_null_when_any_finished_run_cost_is_unknown() {
    let Some((repo, _guard)) = locked_repo().await else {
        eprintln!("skipping: TEST_DATABASE_URL is not set");
        return;
    };
    let outcome = repo
        .create_arena(
            new_arena(
                &[
                    ("openai", "gpt-5.5", "high"),
                    ("anthropic", "claude-sonnet-4-5", "low"),
                ],
                1,
            ),
            None,
        )
        .await
        .unwrap();
    let arena_id = arena_uuid(outcome.arena());

    for index in 0..2 {
        let claimed = repo.claim_run().await.unwrap().unwrap();
        let run_id = uuid_of(&claimed);
        repo.mark_running(
            run_id,
            RunContainerRef {
                container_id: "ctr-cost",
                volume_name: "vol-cost",
            },
        )
        .await
        .unwrap();
        // First run has a known cost; the second does not.
        let cost = if index == 0 {
            Some(Decimal::new(100, 2))
        } else {
            None
        };
        repo.mark_finished(run_id, finish_with_cost(cost))
            .await
            .unwrap();
    }

    let arena = repo.get_arena(arena_id).await.unwrap();
    assert_eq!(arena.status, ArenaStatus::Finished);
    assert_eq!(
        arena.total_cost_usd, None,
        "a partial sum must never be reported as the arena total"
    );
}

#[tokio::test]
async fn export_id_collision_waits_and_retries() {
    let Some((repo, _guard)) = locked_repo().await else {
        eprintln!("skipping: TEST_DATABASE_URL is not set");
        return;
    };
    let base = OffsetDateTime::now_utc() + time::Duration::hours(1);
    let first = repo
        .create_arena_at(new_arena(&[("openai", "gpt-5.5", "high")], 1), None, base)
        .await
        .unwrap();
    assert_eq!(
        first.runs()[0].export_run_id,
        export_run_id("website", base).unwrap()
    );

    // Same scenario and same base millisecond => the first insert collides,
    // the retry waits 1 ms and then succeeds with a new id.
    reset_export_id_retry_count();
    let second = repo
        .create_arena_at(new_arena(&[("openai", "gpt-5.5", "high")], 1), None, base)
        .await
        .unwrap();
    assert!(
        export_id_retry_count() >= 1,
        "the collision retry must be observable"
    );
    assert_ne!(first.arena().id, second.arena().id);
    let all_ids: HashSet<&str> = first
        .runs()
        .iter()
        .chain(second.runs())
        .map(|run| run.export_run_id.as_str())
        .collect();
    assert_eq!(all_ids.len(), 2);

    // The generated ids always parse as display run ids.
    for id in all_ids {
        assert_eq!(scenario_from_run_id(id), Some("website"));
    }
}

#[tokio::test]
async fn retryable_failed_runs_filter_kind_attempt_and_cancelled_arenas() {
    let Some((repo, _guard)) = locked_repo().await else {
        eprintln!("skipping: TEST_DATABASE_URL is not set");
        return;
    };
    let outcome = repo
        .create_arena(new_arena(&[("openai", "gpt-5.5", "high")], 1), None)
        .await
        .unwrap();
    let run = repo.claim_run().await.unwrap().unwrap();
    repo.mark_running(
        uuid_of(&run),
        RunContainerRef {
            container_id: "container",
            volume_name: "volume",
        },
    )
    .await
    .unwrap();
    repo.mark_failed(uuid_of(&run), "spec_build", "bad spec")
        .await
        .unwrap();

    let kinds = vec!["spec_build".to_string()];
    let eligible = repo.retryable_failed_runs(4, &kinds).await.unwrap();
    assert_eq!(eligible.len(), 1);
    assert_eq!(eligible[0].id, run.id);

    sqlx::query("UPDATE runs SET error_kind = 'agent_error' WHERE id = $1")
        .bind(uuid_of(&run))
        .execute(repo.pool())
        .await
        .unwrap();
    assert!(repo
        .retryable_failed_runs(4, &kinds)
        .await
        .unwrap()
        .is_empty());

    sqlx::query("UPDATE runs SET error_kind = 'spec_build', attempt = 4 WHERE id = $1")
        .bind(uuid_of(&run))
        .execute(repo.pool())
        .await
        .unwrap();
    assert!(repo
        .retryable_failed_runs(4, &kinds)
        .await
        .unwrap()
        .is_empty());

    sqlx::query("UPDATE runs SET attempt = 3 WHERE id = $1")
        .bind(uuid_of(&run))
        .execute(repo.pool())
        .await
        .unwrap();
    assert_eq!(
        repo.retryable_failed_runs(4, &kinds).await.unwrap().len(),
        1
    );

    sqlx::query("UPDATE arenas SET status = 'cancelled' WHERE id = $1")
        .bind(arena_uuid(outcome.arena()))
        .execute(repo.pool())
        .await
        .unwrap();
    assert!(repo
        .retryable_failed_runs(4, &kinds)
        .await
        .unwrap()
        .is_empty());
}

#[tokio::test]
async fn release_claim_returns_a_starting_run_to_the_queue() {
    let Some((repo, _guard)) = locked_repo().await else {
        eprintln!("skipping: TEST_DATABASE_URL is not set");
        return;
    };
    let outcome = repo
        .create_arena(new_arena(&[("openai", "gpt-5.5", "high")], 1), None)
        .await
        .unwrap();
    let claimed = repo.claim_run().await.unwrap().unwrap();
    assert_eq!(claimed.status, RunStatus::Starting);
    let released = repo.release_claim(uuid_of(&claimed)).await.unwrap();
    assert_eq!(released.status, RunStatus::Queued);
    assert!(released.container_id.is_none());
    assert!(released.volume_name.is_none());
    let reclaimed = repo.claim_run().await.unwrap().unwrap();
    assert_eq!(reclaimed.id, claimed.id);
    assert_eq!(outcome.runs()[0].id, claimed.id);
}

#[tokio::test]
async fn recover_lists_starting_and_running_runs() {
    let Some((repo, _guard)) = locked_repo().await else {
        eprintln!("skipping: TEST_DATABASE_URL is not set");
        return;
    };
    let outcome = repo
        .create_arena(
            new_arena(
                &[
                    ("openai", "gpt-5.5", "high"),
                    ("anthropic", "claude-sonnet-4-5", "low"),
                ],
                1,
            ),
            None,
        )
        .await
        .unwrap();
    let first = repo.claim_run().await.unwrap().unwrap();
    repo.mark_running(
        uuid_of(&first),
        RunContainerRef {
            container_id: "ctr-recover",
            volume_name: "vol-recover",
        },
    )
    .await
    .unwrap();
    let second = repo.claim_run().await.unwrap().unwrap();

    let active = repo.recover().await.unwrap();
    assert_eq!(active.len(), 2);
    assert_eq!(
        active
            .iter()
            .map(|run| run.id.clone())
            .collect::<HashSet<_>>(),
        HashSet::from([first.id.clone(), second.id.clone()])
    );
    // A queued run for another arena is not part of recovery.
    repo.create_arena(new_arena(&[("openai", "gpt-5.5", "high")], 1), None)
        .await
        .unwrap();
    assert_eq!(repo.recover().await.unwrap().len(), 2);
    assert_eq!(outcome.runs().len(), 2);
}

// ---------------------------------------------------------------------------
// Docker lifecycle
// ---------------------------------------------------------------------------

fn stub_script() -> Vec<String> {
    vec![
        "sh".into(),
        "-c".into(),
        "trap 'mkdir -p /work/artifacts/export/public; echo term > /work/artifacts/export/public/result.json; exit 0' TERM; \
         mkdir -p /work/artifacts/export/public /work/artifacts/export/private; \
         echo ok > /work/artifacts/export/public/result.json; \
         echo private > /work/artifacts/export/private/source.txt; \
         echo stub-ready; \
         while true; do sleep 1; done"
            .into(),
    ]
}

async fn test_docker() -> Option<(DockerRuntime, String, String)> {
    test_docker_with_command(stub_script()).await
}

async fn test_docker_with_command(command: Vec<String>) -> Option<(DockerRuntime, String, String)> {
    let runtime = match DockerRuntime::connect_with_image(STUB_IMAGE).await {
        Ok(runtime) => runtime,
        Err(error) if require_integration() => {
            panic!("ARENA_REQUIRE_INTEGRATION=1 but Docker is unavailable: {error}")
        }
        Err(error) => {
            eprintln!("skipping docker tests: Docker is unavailable: {error}");
            return None;
        }
    };
    if let Err(error) = runtime.ping().await {
        if require_integration() {
            panic!("ARENA_REQUIRE_INTEGRATION=1 but the Docker daemon is not reachable: {error}");
        }
        eprintln!("skipping docker tests: daemon not reachable: {error}");
        return None;
    }
    // CI runners have a daemon but not every stub image; pull it once so the
    // lifecycle/security assertions run instead of failing on a missing tag.
    if let Err(error) = runtime.ensure_image(STUB_IMAGE).await {
        if require_integration() {
            panic!("ARENA_REQUIRE_INTEGRATION=1 but {STUB_IMAGE} cannot be ensured: {error}");
        }
        eprintln!("skipping docker tests: cannot ensure {STUB_IMAGE}: {error}");
        return None;
    }
    let suffix = Uuid::new_v4().simple().to_string();
    let socket_volume = format!("arena-test-sock-{suffix}");
    let store_volume = format!("arena-test-store-{suffix}");
    let runtime = runtime
        .with_socket_group("1001")
        .with_socket_volume(socket_volume.clone())
        .with_pnpm_store_volume(store_volume.clone())
        .with_worker_command(command);
    Some((runtime, socket_volume, store_volume))
}

async fn cleanup_shared_volumes(docker: &DockerRuntime, socket: &str, store: &str) {
    let _ = docker.remove_volume(socket).await;
    let _ = docker.remove_volume(store).await;
}

async fn wait_for_export(
    docker: &DockerRuntime,
    handle: &lmhub_arena::docker::ContainerHandle,
    probe_root: &std::path::Path,
) -> std::path::PathBuf {
    for attempt in 0..30 {
        let dest = probe_root.join(format!("probe-{attempt}"));
        if let Ok(path) = docker.download_export(handle, &dest).await {
            return path;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    panic!("stub worker did not produce an export archive");
}

async fn wait_for_stopped(docker: &DockerRuntime, handle: &lmhub_arena::docker::ContainerHandle) {
    for _ in 0..50 {
        match docker.inspect(handle).await {
            Ok(info) if !info.running => return,
            Err(lmhub_arena::docker::DockerError::ContainerNotFound(_)) => return,
            _ => tokio::time::sleep(Duration::from_millis(50)).await,
        }
    }
    panic!("container did not reach a stopped state in time");
}

async fn wait_for_no_helpers(docker: &DockerRuntime) {
    for _ in 0..40 {
        if docker.list_helper_containers().await.unwrap().is_empty() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!(
        "helper containers leaked: {:?}",
        docker.list_helper_containers().await.unwrap()
    );
}

#[tokio::test]
async fn docker_lifecycle_creates_copies_downloads_and_removes() {
    let Some((docker, socket_volume, store_volume)) = test_docker().await else {
        return;
    };
    let _docker_guard = lock_docker().await;
    let run_id = Uuid::new_v4().to_string();
    let arena_id = Uuid::new_v4().to_string();
    let spec = LaunchSpec::new(run_id.clone(), arena_id.clone(), STUB_IMAGE);
    let handle = docker.create_run(spec).await.unwrap();

    let raw = docker.inspect_raw(&handle).await.unwrap();
    let host = raw.host_config.as_ref().unwrap();
    assert_eq!(host.network_mode.as_deref(), Some("none"));
    assert_eq!(host.readonly_rootfs, Some(true));
    assert_eq!(host.memory, Some(4 * 1024 * 1024 * 1024));
    assert_eq!(host.nano_cpus, Some(2_000_000_000));
    assert_eq!(host.pids_limit, Some(512));
    assert_eq!(host.shm_size, Some(1024 * 1024 * 1024));
    assert_eq!(host.cap_drop.as_deref(), Some(&["ALL".to_string()][..]));
    assert_eq!(
        host.cap_add.as_deref(),
        Some(&["SETUID".to_string(), "SETGID".to_string()][..])
    );
    assert_eq!(host.group_add.as_deref(), Some(&["1001".to_string()][..]));
    assert_eq!(
        host.security_opt.as_deref(),
        Some(&["no-new-privileges".to_string()][..])
    );
    assert_eq!(
        host.ulimits.as_ref().unwrap()[0].soft,
        Some(4096),
        "nofile soft limit"
    );
    assert_eq!(host.ulimits.as_ref().unwrap()[0].hard, Some(4096));
    let mounts = host.mounts.as_ref().unwrap();
    assert_eq!(mounts.len(), 3);
    let socket_mount = mounts
        .iter()
        .find(|mount| mount.target.as_deref() == Some("/run/arena"))
        .unwrap();
    assert_eq!(socket_mount.read_only, Some(true));
    assert_eq!(socket_mount.source.as_deref(), Some(socket_volume.as_str()));
    assert!(mounts
        .iter()
        .any(|mount| mount.target.as_deref() == Some("/work")));
    assert!(mounts
        .iter()
        .any(|mount| mount.target.as_deref() == Some("/work/.pnpm-store")));
    assert!(
        mounts.iter().all(|mount| mount
            .source
            .as_deref()
            .is_some_and(|source| !source.starts_with('/'))),
        "worker mounts must be named volumes, never host paths"
    );
    assert_eq!(
        host.tmpfs
            .as_ref()
            .and_then(|tmpfs| tmpfs.get("/tmp"))
            .map(String::as_str),
        Some("rw,size=1g")
    );
    // The node image contributes PATH/NODE_VERSION, but the backend must not
    // add provider, database or object-store variables.
    let env = raw.config.as_ref().unwrap().env.clone().unwrap_or_default();
    for forbidden in [
        "OPENAI_API_KEY",
        "ANTHROPIC_API_KEY",
        "DATABASE_URL",
        "S3_SECRET_ACCESS_KEY",
        "MINIO_SECRET_ACCESS_KEY",
        "ARENA_TOKEN",
    ] {
        assert!(
            !env.iter()
                .any(|entry| entry.starts_with(&format!("{forbidden}="))),
            "worker env leaked {forbidden}: {env:?}"
        );
    }
    assert_eq!(
        raw.config
            .as_ref()
            .unwrap()
            .labels
            .as_ref()
            .unwrap()
            .get(RUN_LABEL)
            .map(String::as_str),
        Some(run_id.as_str())
    );

    docker.start(&handle).await.unwrap();
    docker
        .copy_spec(
            &handle,
            br#"{"schemaVersion":1,"proxy":{"token":"do-not-log"}}"#,
        )
        .await
        .unwrap();

    let dir = tempfile::tempdir().unwrap();
    let spec_dir = dir.path().join("spec");
    let spec_path = docker
        .download_archive(&handle, "/work/spec.json", &spec_dir, 1024 * 1024)
        .await
        .unwrap();
    let spec_file = spec_path.join("spec.json");
    assert_eq!(
        std::fs::read(&spec_file).unwrap(),
        br#"{"schemaVersion":1,"proxy":{"token":"do-not-log"}}"#
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            std::fs::metadata(&spec_file).unwrap().permissions().mode() & 0o777,
            0o600
        );
    }

    // The stub writes its export immediately; poll briefly to avoid a race on
    // slow container starts.
    let mut export = None;
    for attempt in 0..20 {
        let dest = dir.path().join(format!("export-{attempt}"));
        match docker.download_export(&handle, &dest).await {
            Ok(path) => {
                export = Some(path);
                break;
            }
            Err(_) => tokio::time::sleep(Duration::from_millis(100)).await,
        }
    }
    let export = export.expect("stub export became available");
    assert_eq!(
        std::fs::read(export.join("public/result.json")).unwrap(),
        b"ok\n"
    );
    assert_eq!(
        std::fs::read(export.join("private/source.txt")).unwrap(),
        b"private\n"
    );

    let logs = docker.collect_logs(&handle).await.unwrap();
    assert!(logs.contains("stub-ready"), "logs were {logs:?}");

    let info = docker.stop(&handle, Duration::from_secs(5)).await.unwrap();
    assert_eq!(info.exit_code, Some(0));
    docker.remove(&handle).await.unwrap();
    assert!(matches!(
        docker.inspect(&handle).await,
        Err(lmhub_arena::docker::DockerError::ContainerNotFound(_))
    ));
    cleanup_shared_volumes(&docker, &socket_volume, &store_volume).await;
}

#[tokio::test]
async fn docker_cancel_sends_sigterm_and_the_worker_writes_terminal_artifacts() {
    let Some((docker, socket_volume, store_volume)) = test_docker().await else {
        return;
    };
    let _docker_guard = lock_docker().await;
    let run_id = Uuid::new_v4().to_string();
    let arena_id = Uuid::new_v4().to_string();
    let handle = docker
        .create_run(LaunchSpec::new(run_id, arena_id, STUB_IMAGE))
        .await
        .unwrap();
    docker.start(&handle).await.unwrap();
    tokio::time::sleep(Duration::from_millis(300)).await;

    let started = std::time::Instant::now();
    let info = docker.stop(&handle, Duration::from_secs(5)).await.unwrap();
    assert!(started.elapsed() < Duration::from_secs(10));
    assert_eq!(
        info.exit_code,
        Some(0),
        "trap should exit cleanly on SIGTERM"
    );

    let dir = tempfile::tempdir().unwrap();
    let export = docker
        .download_export(&handle, &dir.path().join("export"))
        .await
        .unwrap();
    assert_eq!(
        std::fs::read(export.join("public/result.json")).unwrap(),
        b"term\n"
    );
    docker.remove(&handle).await.unwrap();
    cleanup_shared_volumes(&docker, &socket_volume, &store_volume).await;
}

#[tokio::test]
async fn docker_adopts_running_containers_by_label() {
    let Some((docker, socket_volume, store_volume)) = test_docker().await else {
        return;
    };
    let _docker_guard = lock_docker().await;
    let run_id = Uuid::new_v4().to_string();
    let arena_id = Uuid::new_v4().to_string();
    let handle = docker
        .create_run(LaunchSpec::new(
            run_id.clone(),
            arena_id.clone(),
            STUB_IMAGE,
        ))
        .await
        .unwrap();
    docker.start(&handle).await.unwrap();
    tokio::time::sleep(Duration::from_millis(150)).await;

    let adopted = docker.adopt_running().await.unwrap();
    let found = adopted
        .iter()
        .find(|candidate| candidate.run_id == run_id)
        .expect("labeled container was adopted");
    assert_eq!(found.container_id, handle.container_id);
    assert_eq!(found.arena_id, arena_id);
    assert_eq!(found.volume_name.as_deref(), handle.volume_name.as_deref());

    docker.remove(&handle).await.unwrap();
    cleanup_shared_volumes(&docker, &socket_volume, &store_volume).await;
}

#[tokio::test]
async fn queue_recover_promotes_a_starting_run_with_a_live_container() {
    let Some((repo, _guard)) = locked_repo().await else {
        eprintln!("skipping: TEST_DATABASE_URL is not set");
        return;
    };
    let Some((docker, socket_volume, store_volume)) = test_docker().await else {
        return;
    };
    let _docker_guard = lock_docker().await;

    let outcome = repo
        .create_arena(new_arena(&[("openai", "gpt-5.5", "high")], 1), None)
        .await
        .unwrap();
    let claimed = repo.claim_run().await.unwrap().unwrap();
    assert_eq!(claimed.id, outcome.runs()[0].id);
    assert_eq!(claimed.status, RunStatus::Starting);

    let handle = docker
        .create_run(LaunchSpec::new(
            claimed.id.clone(),
            claimed.arena_id.clone(),
            STUB_IMAGE,
        ))
        .await
        .unwrap();
    docker.start(&handle).await.unwrap();
    docker
        .copy_spec(&handle, br#"{"schemaVersion":1}"#)
        .await
        .unwrap();

    let recovery_root = tempfile::tempdir().unwrap();
    let report = queue::recover(&repo, &docker, recovery_root.path())
        .await
        .unwrap();
    assert!(report
        .adopted
        .iter()
        .any(|candidate| candidate.run_id == claimed.id));
    let recovered = repo.get_run(uuid_of(&claimed)).await.unwrap();
    assert_eq!(recovered.status, RunStatus::Running);
    assert_eq!(
        recovered.container_id.as_deref(),
        Some(handle.container_id.as_str())
    );
    assert_eq!(
        recovered.volume_name.as_deref(),
        handle.volume_name.as_deref()
    );

    let _ = docker.stop(&handle, Duration::from_secs(5)).await;
    wait_for_stopped(&docker, &handle).await;
    docker.remove(&handle).await.unwrap();
    cleanup_shared_volumes(&docker, &socket_volume, &store_volume).await;
}

#[tokio::test]
async fn queue_launch_finish_and_recovery_with_a_stub_worker() {
    let Some((repo, _guard)) = locked_repo().await else {
        eprintln!("skipping: TEST_DATABASE_URL is not set");
        return;
    };
    let Some((docker, socket_volume, store_volume)) = test_docker().await else {
        return;
    };
    let _docker_guard = lock_docker().await;

    let outcome = repo
        .create_arena(new_arena(&[("openai", "gpt-5.5", "high")], 1), None)
        .await
        .unwrap();
    let queued = outcome.runs()[0].clone();
    let claimed = repo.claim_run().await.unwrap().unwrap();
    assert_eq!(claimed.id, queued.id);
    let claimed_id = uuid_of(&claimed);

    let handle = queue::launch_claimed(
        &repo,
        &docker,
        &claimed,
        br#"{"schemaVersion":1,"exportRunId":"stub"}"#,
    )
    .await
    .unwrap();
    let running = repo.get_run(claimed_id).await.unwrap();
    assert_eq!(running.status, RunStatus::Running);
    assert_eq!(
        running.container_id.as_deref(),
        Some(handle.container_id.as_str())
    );
    assert_eq!(
        running.volume_name.as_deref(),
        handle.volume_name.as_deref()
    );

    // A second recovery pass sees and adopts the live container.
    let export_root = tempfile::tempdir().unwrap();
    let report = queue::recover(&repo, &docker, export_root.path())
        .await
        .unwrap();
    assert!(report
        .adopted
        .iter()
        .any(|candidate| candidate.run_id == running.id));
    assert!(report.failed.is_empty());

    // A live worker must not be downloaded from or removed.
    assert!(matches!(
        queue::finish_claimed(&repo, &docker, &running, export_root.path()).await,
        Err(queue::QueueError::WorkerStillRunning(_))
    ));

    // Wait for the stub to exit, then download and remove; the caller would
    // parse artifacts and mark the run finished.
    docker.stop(&handle, Duration::from_secs(5)).await.unwrap();
    wait_for_stopped(&docker, &handle).await;
    let export = queue::finish_claimed(&repo, &docker, &running, export_root.path())
        .await
        .unwrap();
    assert!(export.join("public/result.json").exists());
    repo.mark_finished(claimed_id, finish(Decimal::new(250, 2)))
        .await
        .unwrap();

    // Simulate a crash leaving a claimed run with no container: recovery marks
    // it failed and an explicit retry creates attempt 2.
    let second = repo
        .create_arena(new_arena(&[("openai", "gpt-5.5", "high")], 1), None)
        .await
        .unwrap();
    let orphan = repo.claim_run().await.unwrap().unwrap();
    assert_eq!(orphan.id, second.runs()[0].id);
    let orphan_root = tempfile::tempdir().unwrap();
    let report = queue::recover(&repo, &docker, orphan_root.path())
        .await
        .unwrap();
    assert_eq!(report.failed, vec![orphan.id.clone()]);
    let failed = repo.get_run(uuid_of(&orphan)).await.unwrap();
    assert_eq!(failed.status, RunStatus::Failed);
    assert_eq!(failed.error_kind.as_deref(), Some("container_missing"));
    let retry = repo.retry_run(uuid_of(&orphan)).await.unwrap();
    assert_eq!(retry.attempt, 2);
    assert_eq!(retry.retry_of.as_deref(), Some(orphan.id.as_str()));

    cleanup_shared_volumes(&docker, &socket_volume, &store_volume).await;
}

#[tokio::test]
async fn recovery_downloads_from_a_stopped_container_before_removal() {
    let Some((repo, _guard)) = locked_repo().await else {
        eprintln!("skipping: TEST_DATABASE_URL is not set");
        return;
    };
    let Some((docker, socket_volume, store_volume)) = test_docker().await else {
        return;
    };
    let _docker_guard = lock_docker().await;
    repo.create_arena(new_arena(&[("openai", "gpt-5.5", "high")], 1), None)
        .await
        .unwrap();
    let claimed = repo.claim_run().await.unwrap().unwrap();
    let handle = queue::launch_claimed(&repo, &docker, &claimed, br#"{"schemaVersion":1}"#)
        .await
        .unwrap();
    let probe_root = tempfile::tempdir().unwrap();
    wait_for_export(&docker, &handle, probe_root.path()).await;
    docker.stop(&handle, Duration::from_secs(5)).await.unwrap();
    wait_for_stopped(&docker, &handle).await;

    let recovery_root = tempfile::tempdir().unwrap();
    let report = queue::recover(&repo, &docker, recovery_root.path())
        .await
        .unwrap();
    let container_copy = report
        .recovered
        .iter()
        .find(|artifacts| !artifacts.from_volume)
        .expect("container copy");
    assert_eq!(
        std::fs::read(container_copy.path.join("public/result.json")).unwrap(),
        b"term\n",
        "the stopped worker's terminal artifact must be downloaded before removal"
    );
    // Every source was evaluated, including the run volume.
    assert!(!report.recovered.is_empty());
    assert!(report.failed.is_empty());
    let run = repo.get_run(uuid_of(&claimed)).await.unwrap();
    assert_eq!(run.status, RunStatus::Running);
    assert!(matches!(
        docker.inspect(&handle).await,
        Err(lmhub_arena::docker::DockerError::ContainerNotFound(_))
    ));
    if let Some(volume) = &handle.volume_name {
        assert!(!docker.volume_exists(volume).await.unwrap());
    }
    cleanup_shared_volumes(&docker, &socket_volume, &store_volume).await;
}

#[tokio::test]
async fn recovery_uses_a_helper_container_for_an_orphan_volume() {
    let Some((repo, _guard)) = locked_repo().await else {
        eprintln!("skipping: TEST_DATABASE_URL is not set");
        return;
    };
    let Some((docker, socket_volume, store_volume)) = test_docker().await else {
        return;
    };
    let _docker_guard = lock_docker().await;
    repo.create_arena(new_arena(&[("openai", "gpt-5.5", "high")], 1), None)
        .await
        .unwrap();
    let claimed = repo.claim_run().await.unwrap().unwrap();
    let handle = queue::launch_claimed(&repo, &docker, &claimed, br#"{"schemaVersion":1}"#)
        .await
        .unwrap();
    let probe_root = tempfile::tempdir().unwrap();
    wait_for_export(&docker, &handle, probe_root.path()).await;
    docker.stop(&handle, Duration::from_secs(5)).await.unwrap();
    wait_for_stopped(&docker, &handle).await;
    docker.remove_container_only(&handle).await.unwrap();
    let volume = handle.volume_name.clone().unwrap();
    assert!(docker.volume_exists(&volume).await.unwrap());

    let recovery_root = tempfile::tempdir().unwrap();
    let report = queue::recover(&repo, &docker, recovery_root.path())
        .await
        .unwrap();
    assert_eq!(report.recovered.len(), 1);
    assert!(report.recovered[0].from_volume);
    assert_eq!(
        std::fs::read(report.recovered[0].path.join("public/result.json")).unwrap(),
        b"term\n"
    );
    assert!(report.failed.is_empty());
    assert_eq!(
        repo.get_run(uuid_of(&claimed)).await.unwrap().status,
        RunStatus::Running
    );
    assert!(!docker.volume_exists(&volume).await.unwrap());
    wait_for_no_helpers(&docker).await;
    cleanup_shared_volumes(&docker, &socket_volume, &store_volume).await;
}

#[tokio::test]
async fn recovery_marks_failed_only_when_neither_container_nor_volume_has_artifacts() {
    let Some((repo, _guard)) = locked_repo().await else {
        eprintln!("skipping: TEST_DATABASE_URL is not set");
        return;
    };
    let Some((docker, socket_volume, store_volume)) = test_docker().await else {
        return;
    };
    let _docker_guard = lock_docker().await;
    let outcome = repo
        .create_arena(new_arena(&[("openai", "gpt-5.5", "high")], 1), None)
        .await
        .unwrap();
    let claimed = repo.claim_run().await.unwrap().unwrap();
    let recovery_root = tempfile::tempdir().unwrap();
    let report = queue::recover(&repo, &docker, recovery_root.path())
        .await
        .unwrap();
    assert_eq!(report.failed, vec![claimed.id.clone()]);
    let run = repo.get_run(uuid_of(&claimed)).await.unwrap();
    assert_eq!(run.status, RunStatus::Failed);
    assert_eq!(run.error_kind.as_deref(), Some("container_missing"));
    assert_eq!(outcome.runs()[0].id, claimed.id);
    cleanup_shared_volumes(&docker, &socket_volume, &store_volume).await;
}

#[tokio::test]
async fn finish_failure_keeps_the_only_artifact_copy() {
    let Some((repo, _guard)) = locked_repo().await else {
        eprintln!("skipping: TEST_DATABASE_URL is not set");
        return;
    };
    let Some((docker, socket_volume, store_volume)) =
        test_docker_with_command(vec!["sh".into(), "-c".into(), "sleep 60".into()]).await
    else {
        return;
    };
    let _docker_guard = lock_docker().await;
    let outcome = repo
        .create_arena(new_arena(&[("openai", "gpt-5.5", "high")], 1), None)
        .await
        .unwrap();
    let claimed = repo.claim_run().await.unwrap().unwrap();
    let handle = queue::launch_claimed(&repo, &docker, &claimed, br#"{"schemaVersion":1}"#)
        .await
        .unwrap();
    docker.stop(&handle, Duration::from_secs(5)).await.unwrap();
    wait_for_stopped(&docker, &handle).await;

    let running = repo.get_run(uuid_of(&claimed)).await.unwrap();
    let export_root = tempfile::tempdir().unwrap();
    let finish_result = queue::finish_claimed(&repo, &docker, &running, export_root.path()).await;
    assert!(finish_result.is_err());
    let failed = repo.get_run(uuid_of(&claimed)).await.unwrap();
    assert_eq!(failed.status, RunStatus::Failed);
    assert_eq!(failed.error_kind.as_deref(), Some("export_download"));
    assert!(
        docker.inspect(&handle).await.is_ok(),
        "failed download must keep the container"
    );
    let volume = handle.volume_name.clone().unwrap();
    assert!(
        docker.volume_exists(&volume).await.unwrap(),
        "failed download must keep the volume"
    );

    // Reconciliation is allowed to remove now because there are no artifacts.
    let cleanup = queue::reconcile(&repo, &docker, export_root.path())
        .await
        .unwrap();
    assert!(cleanup.recovered.is_empty());
    assert_eq!(outcome.runs()[0].id, claimed.id);
    assert!(!docker.volume_exists(&volume).await.unwrap());
    cleanup_shared_volumes(&docker, &socket_volume, &store_volume).await;
}

#[tokio::test]
async fn finish_quarantines_a_malformed_archive() {
    let Some((repo, _guard)) = locked_repo().await else {
        eprintln!("skipping: TEST_DATABASE_URL is not set");
        return;
    };
    let Some((docker, socket_volume, store_volume)) = test_docker().await else {
        return;
    };
    let _docker_guard = lock_docker().await;
    repo.create_arena(new_arena(&[("openai", "gpt-5.5", "high")], 1), None)
        .await
        .unwrap();
    let claimed = repo.claim_run().await.unwrap().unwrap();
    let mut spec = LaunchSpec::new(claimed.id.clone(), claimed.arena_id.clone(), STUB_IMAGE);
    spec.command = Some(vec![
        "sh".into(),
        "-c".into(),
        "mkdir -p /work/artifacts/export/public; \
         echo ok > /work/artifacts/export/public/result.json; \
         ln -s /etc/passwd /work/artifacts/export/public/evil; \
         sleep 60"
            .into(),
    ]);
    let handle = docker.create_run(spec).await.unwrap();
    docker.start(&handle).await.unwrap();
    docker
        .copy_spec(&handle, br#"{"schemaVersion":1}"#)
        .await
        .unwrap();
    repo.mark_running(
        uuid_of(&claimed),
        RunContainerRef {
            container_id: &handle.container_id,
            volume_name: handle.volume_name.as_deref().unwrap(),
        },
    )
    .await
    .unwrap();
    tokio::time::sleep(Duration::from_millis(300)).await;
    docker.stop(&handle, Duration::from_secs(5)).await.unwrap();
    wait_for_stopped(&docker, &handle).await;

    let running = repo.get_run(uuid_of(&claimed)).await.unwrap();
    let export_root = tempfile::tempdir().unwrap();
    assert!(
        queue::finish_claimed(&repo, &docker, &running, export_root.path())
            .await
            .is_err()
    );
    let failed = repo.get_run(uuid_of(&claimed)).await.unwrap();
    assert_eq!(failed.status, RunStatus::Failed);
    assert_eq!(failed.error_kind.as_deref(), Some("export_invalid"));
    assert!(matches!(
        docker.inspect(&handle).await,
        Err(lmhub_arena::docker::DockerError::ContainerNotFound(_))
    ));
    cleanup_shared_volumes(&docker, &socket_volume, &store_volume).await;
}

#[tokio::test]
async fn reconcile_removes_terminal_containers_and_volumes_after_download() {
    let Some((repo, _guard)) = locked_repo().await else {
        eprintln!("skipping: TEST_DATABASE_URL is not set");
        return;
    };
    let Some((docker, socket_volume, store_volume)) = test_docker().await else {
        return;
    };
    let _docker_guard = lock_docker().await;
    let outcome = repo
        .create_arena(new_arena(&[("openai", "gpt-5.5", "high")], 1), None)
        .await
        .unwrap();
    let claimed = repo.claim_run().await.unwrap().unwrap();
    let handle = queue::launch_claimed(&repo, &docker, &claimed, br#"{"schemaVersion":1}"#)
        .await
        .unwrap();
    let probe_root = tempfile::tempdir().unwrap();
    wait_for_export(&docker, &handle, probe_root.path()).await;
    docker.stop(&handle, Duration::from_secs(5)).await.unwrap();
    wait_for_stopped(&docker, &handle).await;
    repo.mark_finished(uuid_of(&claimed), finish(Decimal::new(100, 2)))
        .await
        .unwrap();
    let volume = handle.volume_name.clone().unwrap();

    let cleanup_root = tempfile::tempdir().unwrap();
    let cleanup = queue::reconcile(&repo, &docker, cleanup_root.path())
        .await
        .unwrap();
    assert_eq!(cleanup.recovered.len(), 1);
    assert_eq!(
        std::fs::read(cleanup.recovered[0].path.join("public/result.json")).unwrap(),
        b"term\n"
    );
    assert!(cleanup.removed_containers.contains(&handle.container_name));
    assert!(cleanup.removed_volumes.contains(&volume));
    assert!(!docker.volume_exists(&volume).await.unwrap());
    assert_eq!(outcome.runs()[0].id, claimed.id);
    cleanup_shared_volumes(&docker, &socket_volume, &store_volume).await;
}

#[tokio::test]
async fn reconcile_recovers_a_terminal_runs_orphan_volume() {
    let Some((repo, _guard)) = locked_repo().await else {
        eprintln!("skipping: TEST_DATABASE_URL is not set");
        return;
    };
    let Some((docker, socket_volume, store_volume)) = test_docker().await else {
        return;
    };
    let _docker_guard = lock_docker().await;
    repo.create_arena(new_arena(&[("openai", "gpt-5.5", "high")], 1), None)
        .await
        .unwrap();
    let claimed = repo.claim_run().await.unwrap().unwrap();
    let handle = queue::launch_claimed(&repo, &docker, &claimed, br#"{"schemaVersion":1}"#)
        .await
        .unwrap();
    let probe_root = tempfile::tempdir().unwrap();
    wait_for_export(&docker, &handle, probe_root.path()).await;
    docker.stop(&handle, Duration::from_secs(5)).await.unwrap();
    wait_for_stopped(&docker, &handle).await;
    docker.remove_container_only(&handle).await.unwrap();
    repo.mark_finished(uuid_of(&claimed), finish(Decimal::new(100, 2)))
        .await
        .unwrap();
    let volume = handle.volume_name.clone().unwrap();

    let cleanup_root = tempfile::tempdir().unwrap();
    let cleanup = queue::reconcile(&repo, &docker, cleanup_root.path())
        .await
        .unwrap();
    assert_eq!(cleanup.recovered.len(), 1);
    assert!(cleanup.recovered[0].from_volume);
    assert_eq!(
        std::fs::read(cleanup.recovered[0].path.join("public/result.json")).unwrap(),
        b"term\n"
    );
    assert!(cleanup.removed_volumes.contains(&volume));
    assert!(!docker.volume_exists(&volume).await.unwrap());
    cleanup_shared_volumes(&docker, &socket_volume, &store_volume).await;
}

#[tokio::test]
async fn cancel_while_running_collects_terminal_artifacts() {
    let Some((repo, _guard)) = locked_repo().await else {
        eprintln!("skipping: TEST_DATABASE_URL is not set");
        return;
    };
    let Some((docker, socket_volume, store_volume)) = test_docker().await else {
        return;
    };
    let _docker_guard = lock_docker().await;
    let outcome = repo
        .create_arena(new_arena(&[("openai", "gpt-5.5", "high")], 1), None)
        .await
        .unwrap();
    let claimed = repo.claim_run().await.unwrap().unwrap();
    let handle = queue::launch_claimed(&repo, &docker, &claimed, br#"{"schemaVersion":1}"#)
        .await
        .unwrap();
    let export_root = tempfile::tempdir().unwrap();
    let report = queue::cancel_run(
        &repo,
        &docker,
        uuid_of(&claimed),
        Duration::from_secs(5),
        export_root.path(),
    )
    .await
    .unwrap();
    assert_eq!(report.run.status, RunStatus::Cancelled);
    let exported = report.exported.expect("SIGTERM terminal artifacts");
    assert_eq!(
        std::fs::read(exported.join("public/result.json")).unwrap(),
        b"term\n"
    );
    assert_eq!(outcome.runs()[0].id, claimed.id);
    assert!(matches!(
        docker.inspect(&handle).await,
        Err(lmhub_arena::docker::DockerError::ContainerNotFound(_))
    ));

    // Repeating the cancel is idempotent (the container is already gone).
    let second = queue::cancel_run(
        &repo,
        &docker,
        uuid_of(&claimed),
        Duration::from_secs(5),
        export_root.path(),
    )
    .await
    .unwrap();
    assert_eq!(second.run.status, RunStatus::Cancelled);
    assert!(second.exported.is_none());
    cleanup_shared_volumes(&docker, &socket_volume, &store_volume).await;
}

#[tokio::test]
async fn cancel_retry_after_a_stop_failure_stops_the_container() {
    let Some((repo, _guard)) = locked_repo().await else {
        eprintln!("skipping: TEST_DATABASE_URL is not set");
        return;
    };
    let Some((docker, socket_volume, store_volume)) = test_docker().await else {
        return;
    };
    let _docker_guard = lock_docker().await;
    let outcome = repo
        .create_arena(new_arena(&[("openai", "gpt-5.5", "high")], 1), None)
        .await
        .unwrap();
    let claimed = repo.claim_run().await.unwrap().unwrap();
    let handle = queue::launch_claimed(&repo, &docker, &claimed, br#"{"schemaVersion":1}"#)
        .await
        .unwrap();

    let faulty = docker.clone().with_stop_fault("injected stop failure");
    let export_root = tempfile::tempdir().unwrap();
    let error = queue::cancel_run(
        &repo,
        &faulty,
        uuid_of(&claimed),
        Duration::from_secs(5),
        export_root.path(),
    )
    .await
    .unwrap_err();
    assert!(error.to_string().contains("injected stop failure"));
    let cancelled = repo.get_run(uuid_of(&claimed)).await.unwrap();
    assert_eq!(cancelled.status, RunStatus::Cancelled);
    assert!(
        matches!(docker.inspect(&handle).await, Ok(info) if info.running),
        "the first cancel must leave the only container alive"
    );

    // The API-level retry calls the same helper again; the DB row is already
    // cancelled but the side effects must still run.
    let report = queue::cancel_run(
        &repo,
        &docker,
        uuid_of(&claimed),
        Duration::from_secs(5),
        export_root.path(),
    )
    .await
    .unwrap();
    assert_eq!(report.run.status, RunStatus::Cancelled);
    assert!(report.exported.is_some());
    assert!(matches!(
        docker.inspect(&handle).await,
        Err(lmhub_arena::docker::DockerError::ContainerNotFound(_))
    ));
    assert_eq!(outcome.runs()[0].id, claimed.id);
    cleanup_shared_volumes(&docker, &socket_volume, &store_volume).await;
}

#[tokio::test]
async fn cancel_recovers_a_surviving_labeled_volume() {
    let Some((repo, _guard)) = locked_repo().await else {
        eprintln!("skipping: TEST_DATABASE_URL is not set");
        return;
    };
    let Some((docker, socket_volume, store_volume)) = test_docker().await else {
        return;
    };
    let _docker_guard = lock_docker().await;
    let outcome = repo
        .create_arena(new_arena(&[("openai", "gpt-5.5", "high")], 1), None)
        .await
        .unwrap();
    let claimed = repo.claim_run().await.unwrap().unwrap();
    let handle = queue::launch_claimed(&repo, &docker, &claimed, br#"{"schemaVersion":1}"#)
        .await
        .unwrap();
    let probe_root = tempfile::tempdir().unwrap();
    wait_for_export(&docker, &handle, probe_root.path()).await;
    docker.stop(&handle, Duration::from_secs(5)).await.unwrap();
    wait_for_stopped(&docker, &handle).await;
    docker.remove_container_only(&handle).await.unwrap();
    let volume = handle.volume_name.clone().unwrap();
    assert!(docker.volume_exists(&volume).await.unwrap());

    let export_root = tempfile::tempdir().unwrap();
    let report = queue::cancel_run(
        &repo,
        &docker,
        uuid_of(&claimed),
        Duration::from_secs(5),
        export_root.path(),
    )
    .await
    .unwrap();
    assert_eq!(report.run.status, RunStatus::Cancelled);
    let exported = report.exported.expect("orphan volume artifacts");
    assert_eq!(
        std::fs::read(exported.join("public/result.json")).unwrap(),
        b"term\n"
    );
    assert!(!docker.volume_exists(&volume).await.unwrap());
    assert_eq!(outcome.runs()[0].id, claimed.id);
    wait_for_no_helpers(&docker).await;
    cleanup_shared_volumes(&docker, &socket_volume, &store_volume).await;
}

#[tokio::test]
async fn cancel_removes_an_empty_surviving_volume_without_error() {
    let Some((repo, _guard)) = locked_repo().await else {
        eprintln!("skipping: TEST_DATABASE_URL is not set");
        return;
    };
    let Some((docker, socket_volume, store_volume)) =
        test_docker_with_command(vec!["sh".into(), "-c".into(), "sleep 60".into()]).await
    else {
        return;
    };
    let _docker_guard = lock_docker().await;
    repo.create_arena(new_arena(&[("openai", "gpt-5.5", "high")], 1), None)
        .await
        .unwrap();
    let claimed = repo.claim_run().await.unwrap().unwrap();
    let handle = queue::launch_claimed(&repo, &docker, &claimed, br#"{"schemaVersion":1}"#)
        .await
        .unwrap();
    docker.stop(&handle, Duration::from_secs(5)).await.unwrap();
    wait_for_stopped(&docker, &handle).await;
    docker.remove_container_only(&handle).await.unwrap();
    let volume = handle.volume_name.clone().unwrap();
    assert!(docker.volume_exists(&volume).await.unwrap());

    let export_root = tempfile::tempdir().unwrap();
    let report = queue::cancel_run(
        &repo,
        &docker,
        uuid_of(&claimed),
        Duration::from_secs(5),
        export_root.path(),
    )
    .await
    .unwrap();
    assert_eq!(report.run.status, RunStatus::Cancelled);
    assert!(report.exported.is_none());
    assert!(
        !docker.volume_exists(&volume).await.unwrap(),
        "an empty surviving volume must be removed without a repeated error"
    );
    cleanup_shared_volumes(&docker, &socket_volume, &store_volume).await;
}

#[tokio::test]
async fn cancel_quarantines_a_malformed_archive() {
    let Some((repo, _guard)) = locked_repo().await else {
        eprintln!("skipping: TEST_DATABASE_URL is not set");
        return;
    };
    let Some((docker, socket_volume, store_volume)) = test_docker().await else {
        return;
    };
    let _docker_guard = lock_docker().await;
    repo.create_arena(new_arena(&[("openai", "gpt-5.5", "high")], 1), None)
        .await
        .unwrap();
    let claimed = repo.claim_run().await.unwrap().unwrap();
    let mut spec = LaunchSpec::new(claimed.id.clone(), claimed.arena_id.clone(), STUB_IMAGE);
    spec.command = Some(vec![
        "sh".into(),
        "-c".into(),
        "mkdir -p /work/artifacts/export/public; \
         echo ok > /work/artifacts/export/public/result.json; \
         ln -s /etc/passwd /work/artifacts/export/public/evil; \
         sleep 60"
            .into(),
    ]);
    let handle = docker.create_run(spec).await.unwrap();
    docker.start(&handle).await.unwrap();
    docker
        .copy_spec(&handle, br#"{"schemaVersion":1}"#)
        .await
        .unwrap();
    repo.mark_running(
        uuid_of(&claimed),
        RunContainerRef {
            container_id: &handle.container_id,
            volume_name: handle.volume_name.as_deref().unwrap(),
        },
    )
    .await
    .unwrap();
    tokio::time::sleep(Duration::from_millis(300)).await;

    let export_root = tempfile::tempdir().unwrap();
    let report = queue::cancel_run(
        &repo,
        &docker,
        uuid_of(&claimed),
        Duration::from_secs(5),
        export_root.path(),
    )
    .await
    .unwrap();
    assert_eq!(report.run.status, RunStatus::Cancelled);
    assert!(report.exported.is_none());
    assert!(matches!(
        docker.inspect(&handle).await,
        Err(lmhub_arena::docker::DockerError::ContainerNotFound(_))
    ));
    cleanup_shared_volumes(&docker, &socket_volume, &store_volume).await;
}

#[tokio::test]
async fn cancel_quarantines_permanent_container_and_keeps_transient_volume() {
    let Some((repo, _guard)) = locked_repo().await else {
        eprintln!("skipping: TEST_DATABASE_URL is not set");
        return;
    };
    let Some((docker, socket_volume, store_volume)) = test_docker().await else {
        return;
    };
    let _docker_guard = lock_docker().await;
    repo.create_arena(new_arena(&[("openai", "gpt-5.5", "high")], 1), None)
        .await
        .unwrap();
    let claimed = repo.claim_run().await.unwrap().unwrap();
    let mut spec = LaunchSpec::new(claimed.id.clone(), claimed.arena_id.clone(), STUB_IMAGE);
    spec.command = Some(vec![
        "sh".into(),
        "-c".into(),
        "mkdir -p /work/artifacts/export/public; \
         echo ok > /work/artifacts/export/public/result.json; \
         ln -s /etc/passwd /work/artifacts/export/public/evil; \
         sleep 60"
            .into(),
    ]);
    let handle = docker.create_run(spec).await.unwrap();
    docker.start(&handle).await.unwrap();
    docker
        .copy_spec(&handle, br#"{"schemaVersion":1}"#)
        .await
        .unwrap();
    repo.mark_running(
        uuid_of(&claimed),
        RunContainerRef {
            container_id: &handle.container_id,
            volume_name: handle.volume_name.as_deref().unwrap(),
        },
    )
    .await
    .unwrap();
    tokio::time::sleep(Duration::from_millis(300)).await;
    docker.stop(&handle, Duration::from_secs(5)).await.unwrap();
    wait_for_stopped(&docker, &handle).await;
    let volume = handle.volume_name.clone().unwrap();

    // Container archive permanent; volume helper transient.
    let docker = docker.with_worker_image("");
    let export_root = tempfile::tempdir().unwrap();
    let result = queue::cancel_run(
        &repo,
        &docker,
        uuid_of(&claimed),
        Duration::from_secs(5),
        export_root.path(),
    )
    .await;
    assert!(matches!(result, Err(queue::QueueError::Docker(_))));
    assert_eq!(
        repo.get_run(uuid_of(&claimed)).await.unwrap().status,
        RunStatus::Cancelled
    );
    assert!(
        matches!(
            docker.inspect(&handle).await,
            Err(lmhub_arena::docker::DockerError::ContainerNotFound(_))
        ),
        "the permanent container must be quarantined"
    );
    assert!(
        docker.volume_exists(&volume).await.unwrap(),
        "the transient volume must survive"
    );

    let _ = docker.remove_volume(&volume).await;
    cleanup_shared_volumes(&docker, &socket_volume, &store_volume).await;
}

#[tokio::test]
async fn cancel_quarantines_a_transient_container_with_a_permanent_volume() {
    let Some((repo, _guard)) = locked_repo().await else {
        eprintln!("skipping: TEST_DATABASE_URL is not set");
        return;
    };
    let Some((docker, socket_volume, store_volume)) = test_docker().await else {
        return;
    };
    let _docker_guard = lock_docker().await;
    repo.create_arena(new_arena(&[("openai", "gpt-5.5", "high")], 1), None)
        .await
        .unwrap();
    let claimed = repo.claim_run().await.unwrap().unwrap();
    let mut spec = LaunchSpec::new(claimed.id.clone(), claimed.arena_id.clone(), STUB_IMAGE);
    spec.command = Some(vec![
        "sh".into(),
        "-c".into(),
        "mkdir -p /work/artifacts/export/public; \
         echo ok > /work/artifacts/export/public/result.json; \
         ln -s /etc/passwd /work/artifacts/export/public/evil; \
         sleep 60"
            .into(),
    ]);
    let handle = docker.create_run(spec).await.unwrap();
    docker.start(&handle).await.unwrap();
    docker
        .copy_spec(&handle, br#"{"schemaVersion":1}"#)
        .await
        .unwrap();
    repo.mark_running(
        uuid_of(&claimed),
        RunContainerRef {
            container_id: &handle.container_id,
            volume_name: handle.volume_name.as_deref().unwrap(),
        },
    )
    .await
    .unwrap();
    tokio::time::sleep(Duration::from_millis(300)).await;
    docker.stop(&handle, Duration::from_secs(5)).await.unwrap();
    wait_for_stopped(&docker, &handle).await;
    let volume = handle.volume_name.clone().unwrap();

    // Container archive transient; volume helper permanent.
    let docker = docker.with_download_fault_for_container(
        &handle.container_name,
        "injected transient archive failure",
    );
    let export_root = tempfile::tempdir().unwrap();
    let result = queue::cancel_run(
        &repo,
        &docker,
        uuid_of(&claimed),
        Duration::from_secs(5),
        export_root.path(),
    )
    .await;
    assert!(matches!(result, Err(queue::QueueError::Docker(_))));
    assert_eq!(
        repo.get_run(uuid_of(&claimed)).await.unwrap().status,
        RunStatus::Cancelled
    );
    assert!(
        matches!(
            docker.inspect(&handle).await,
            Err(lmhub_arena::docker::DockerError::ContainerNotFound(_))
        ),
        "the container holding a permanently invalid volume is quarantined with it"
    );
    assert!(
        !docker.volume_exists(&volume).await.unwrap(),
        "the permanent volume must be quarantined"
    );
    cleanup_shared_volumes(&docker, &socket_volume, &store_volume).await;
}

#[tokio::test]
async fn cancel_records_db_state_even_when_docker_stop_fails() {
    let Some((repo, _guard)) = locked_repo().await else {
        eprintln!("skipping: TEST_DATABASE_URL is not set");
        return;
    };
    let Some((docker, socket_volume, store_volume)) = test_docker().await else {
        return;
    };
    let _docker_guard = lock_docker().await;
    let outcome = repo
        .create_arena(new_arena(&[("openai", "gpt-5.5", "high")], 1), None)
        .await
        .unwrap();
    let claimed = repo.claim_run().await.unwrap().unwrap();
    repo.mark_running(
        uuid_of(&claimed),
        RunContainerRef {
            container_id: "missing-container",
            volume_name: "missing-volume",
        },
    )
    .await
    .unwrap();

    let docker = docker.with_stop_fault("daemon returned HTTP 500");
    let export_root = tempfile::tempdir().unwrap();
    let result = queue::cancel_run(
        &repo,
        &docker,
        uuid_of(&claimed),
        Duration::from_secs(5),
        export_root.path(),
    )
    .await;
    assert!(matches!(result, Err(queue::QueueError::Docker(_))));
    assert_eq!(
        repo.get_run(uuid_of(&claimed)).await.unwrap().status,
        RunStatus::Cancelled,
        "a Docker stop failure must not leave the run running"
    );
    assert_eq!(outcome.runs()[0].id, claimed.id);
    cleanup_shared_volumes(&docker, &socket_volume, &store_volume).await;
}

#[tokio::test]
async fn cancel_after_finish_keeps_the_result_and_downloads_before_removal() {
    let Some((repo, _guard)) = locked_repo().await else {
        eprintln!("skipping: TEST_DATABASE_URL is not set");
        return;
    };
    let Some((docker, socket_volume, store_volume)) = test_docker().await else {
        return;
    };
    let _docker_guard = lock_docker().await;
    let outcome = repo
        .create_arena(new_arena(&[("openai", "gpt-5.5", "high")], 1), None)
        .await
        .unwrap();
    let claimed = repo.claim_run().await.unwrap().unwrap();
    let handle = queue::launch_claimed(&repo, &docker, &claimed, br#"{"schemaVersion":1}"#)
        .await
        .unwrap();
    let probe_root = tempfile::tempdir().unwrap();
    wait_for_export(&docker, &handle, probe_root.path()).await;
    docker.stop(&handle, Duration::from_secs(5)).await.unwrap();
    wait_for_stopped(&docker, &handle).await;
    repo.mark_finished(uuid_of(&claimed), finish(Decimal::new(100, 2)))
        .await
        .unwrap();

    let export_root = tempfile::tempdir().unwrap();
    let report = queue::cancel_run(
        &repo,
        &docker,
        uuid_of(&claimed),
        Duration::from_secs(5),
        export_root.path(),
    )
    .await
    .unwrap();
    assert_eq!(report.run.status, RunStatus::Finished);
    let exported = report.exported.expect("finished result artifacts");
    assert_eq!(
        std::fs::read(exported.join("public/result.json")).unwrap(),
        b"term\n"
    );
    assert_eq!(outcome.runs()[0].id, claimed.id);
    assert!(matches!(
        docker.inspect(&handle).await,
        Err(lmhub_arena::docker::DockerError::ContainerNotFound(_))
    ));
    cleanup_shared_volumes(&docker, &socket_volume, &store_volume).await;
}

#[tokio::test]
async fn cancel_survives_a_missing_container() {
    let Some((repo, _guard)) = locked_repo().await else {
        eprintln!("skipping: TEST_DATABASE_URL is not set");
        return;
    };
    let Some((docker, socket_volume, store_volume)) = test_docker().await else {
        return;
    };
    let _docker_guard = lock_docker().await;
    let outcome = repo
        .create_arena(new_arena(&[("openai", "gpt-5.5", "high")], 1), None)
        .await
        .unwrap();
    let claimed = repo.claim_run().await.unwrap().unwrap();
    let run_id = uuid_of(&claimed);
    repo.mark_running(
        run_id,
        RunContainerRef {
            container_id: "missing-container",
            volume_name: "missing-volume",
        },
    )
    .await
    .unwrap();
    let export_root = tempfile::tempdir().unwrap();
    let report = queue::cancel_run(
        &repo,
        &docker,
        run_id,
        Duration::from_secs(5),
        export_root.path(),
    )
    .await
    .unwrap();
    assert_eq!(report.run.status, RunStatus::Cancelled);
    assert!(report.exported.is_none());
    assert_eq!(outcome.runs()[0].id, claimed.id);
    cleanup_shared_volumes(&docker, &socket_volume, &store_volume).await;
}

#[tokio::test]
async fn recovery_promotes_a_starting_run_from_an_orphan_volume() {
    let Some((repo, _guard)) = locked_repo().await else {
        eprintln!("skipping: TEST_DATABASE_URL is not set");
        return;
    };
    let Some((docker, socket_volume, store_volume)) = test_docker().await else {
        return;
    };
    let _docker_guard = lock_docker().await;
    let outcome = repo
        .create_arena(new_arena(&[("openai", "gpt-5.5", "high")], 1), None)
        .await
        .unwrap();
    let claimed = repo.claim_run().await.unwrap().unwrap();
    assert_eq!(claimed.status, RunStatus::Starting);
    let handle = docker
        .create_run(LaunchSpec::new(
            claimed.id.clone(),
            claimed.arena_id.clone(),
            STUB_IMAGE,
        ))
        .await
        .unwrap();
    docker.start(&handle).await.unwrap();
    docker
        .copy_spec(&handle, br#"{"schemaVersion":1}"#)
        .await
        .unwrap();
    let probe_root = tempfile::tempdir().unwrap();
    wait_for_export(&docker, &handle, probe_root.path()).await;
    docker.stop(&handle, Duration::from_secs(5)).await.unwrap();
    wait_for_stopped(&docker, &handle).await;
    docker.remove_container_only(&handle).await.unwrap();
    let volume = handle.volume_name.clone().unwrap();

    let recovery_root = tempfile::tempdir().unwrap();
    let report = queue::recover(&repo, &docker, recovery_root.path())
        .await
        .unwrap();
    assert_eq!(report.recovered.len(), 1);
    assert!(report.recovered[0].from_volume);
    let run = repo.get_run(uuid_of(&claimed)).await.unwrap();
    assert_eq!(run.status, RunStatus::Running);
    assert!(run.started_at.is_some(), "recovered start time is required");
    assert!(run.container_id.is_none());
    // The run is now terminalizable by Batch 5.
    repo.mark_finished(uuid_of(&claimed), finish(Decimal::new(100, 2)))
        .await
        .unwrap();
    assert!(!docker.volume_exists(&volume).await.unwrap());
    assert_eq!(outcome.runs()[0].id, claimed.id);
    cleanup_shared_volumes(&docker, &socket_volume, &store_volume).await;
}

#[tokio::test]
async fn recovery_does_not_promote_a_never_started_container() {
    let Some((repo, _guard)) = locked_repo().await else {
        eprintln!("skipping: TEST_DATABASE_URL is not set");
        return;
    };
    let Some((docker, socket_volume, store_volume)) = test_docker().await else {
        return;
    };
    let _docker_guard = lock_docker().await;
    repo.create_arena(new_arena(&[("openai", "gpt-5.5", "high")], 1), None)
        .await
        .unwrap();
    let claimed = repo.claim_run().await.unwrap().unwrap();
    let handle = docker
        .create_run(LaunchSpec::new(
            claimed.id.clone(),
            claimed.arena_id.clone(),
            STUB_IMAGE,
        ))
        .await
        .unwrap();
    // Deliberately never start the container and never copy a spec.

    let recovery_root = tempfile::tempdir().unwrap();
    let report = queue::recover(&repo, &docker, recovery_root.path())
        .await
        .unwrap();
    assert_eq!(report.failed, vec![claimed.id.clone()]);
    let failed = repo.get_run(uuid_of(&claimed)).await.unwrap();
    assert_eq!(failed.status, RunStatus::Failed);
    assert!(
        failed.started_at.is_none(),
        "a created/never-started container must not be promoted to running"
    );
    assert!(matches!(
        docker.inspect(&handle).await,
        Err(lmhub_arena::docker::DockerError::ContainerNotFound(_))
    ));
    let volume = handle.volume_name.clone().unwrap();
    assert!(!docker.volume_exists(&volume).await.unwrap());
    cleanup_shared_volumes(&docker, &socket_volume, &store_volume).await;
}

#[tokio::test]
async fn one_bad_archive_does_not_abort_recovery_of_other_runs() {
    let Some((repo, _guard)) = locked_repo().await else {
        eprintln!("skipping: TEST_DATABASE_URL is not set");
        return;
    };
    let Some((docker, socket_volume, store_volume)) = test_docker().await else {
        return;
    };
    let _docker_guard = lock_docker().await;
    repo.create_arena(
        new_arena(
            &[
                ("openai", "gpt-5.5", "high"),
                ("anthropic", "claude-sonnet-4-5", "low"),
            ],
            1,
        ),
        None,
    )
    .await
    .unwrap();
    let bad_run = repo.claim_run().await.unwrap().unwrap();
    let good_run = repo.claim_run().await.unwrap().unwrap();

    let bad_script = vec![
        "sh".into(),
        "-c".into(),
        "mkdir -p /work/artifacts/export/public; \
         echo ok > /work/artifacts/export/public/result.json; \
         ln -s /etc/passwd /work/artifacts/export/public/evil; \
         sleep 60"
            .into(),
    ];
    let mut bad_spec = LaunchSpec::new(bad_run.id.clone(), bad_run.arena_id.clone(), STUB_IMAGE);
    bad_spec.command = Some(bad_script);
    let bad_handle = docker.create_run(bad_spec).await.unwrap();
    docker.start(&bad_handle).await.unwrap();
    docker
        .copy_spec(&bad_handle, br#"{"schemaVersion":1}"#)
        .await
        .unwrap();
    repo.mark_running(
        uuid_of(&bad_run),
        RunContainerRef {
            container_id: &bad_handle.container_id,
            volume_name: bad_handle.volume_name.as_deref().unwrap(),
        },
    )
    .await
    .unwrap();

    let mut good_spec = LaunchSpec::new(good_run.id.clone(), good_run.arena_id.clone(), STUB_IMAGE);
    good_spec.command = Some(stub_script());
    let good_handle = docker.create_run(good_spec).await.unwrap();
    docker.start(&good_handle).await.unwrap();
    docker
        .copy_spec(&good_handle, br#"{"schemaVersion":1}"#)
        .await
        .unwrap();
    repo.mark_running(
        uuid_of(&good_run),
        RunContainerRef {
            container_id: &good_handle.container_id,
            volume_name: good_handle.volume_name.as_deref().unwrap(),
        },
    )
    .await
    .unwrap();

    tokio::time::sleep(Duration::from_millis(500)).await;
    docker
        .stop(&bad_handle, Duration::from_secs(5))
        .await
        .unwrap();
    docker
        .stop(&good_handle, Duration::from_secs(5))
        .await
        .unwrap();
    wait_for_stopped(&docker, &bad_handle).await;
    wait_for_stopped(&docker, &good_handle).await;

    let recovery_root = tempfile::tempdir().unwrap();
    let report = queue::recover(&repo, &docker, recovery_root.path())
        .await
        .unwrap();
    assert_eq!(report.errors.len(), 1, "{report:?}");
    assert!(report.errors[0].permanent);
    assert_eq!(report.errors[0].run_id, bad_run.id);
    assert!(report
        .recovered
        .iter()
        .any(|artifacts| artifacts.run_id == good_run.id));
    assert!(!report
        .recovered
        .iter()
        .any(|artifacts| artifacts.run_id == bad_run.id));
    assert!(report.failed.is_empty());

    let bad = repo.get_run(uuid_of(&bad_run)).await.unwrap();
    assert_eq!(bad.status, RunStatus::Failed);
    assert_eq!(bad.error_kind.as_deref(), Some("export_invalid"));
    let good = repo.get_run(uuid_of(&good_run)).await.unwrap();
    assert_eq!(good.status, RunStatus::Running);
    assert!(matches!(
        docker.inspect(&bad_handle).await,
        Err(lmhub_arena::docker::DockerError::ContainerNotFound(_))
    ));
    assert!(matches!(
        docker.inspect(&good_handle).await,
        Err(lmhub_arena::docker::DockerError::ContainerNotFound(_))
    ));
    cleanup_shared_volumes(&docker, &socket_volume, &store_volume).await;
}

#[tokio::test]
async fn recovery_quarantines_only_a_bad_duplicate_and_uses_the_good_one() {
    let Some((repo, _guard)) = locked_repo().await else {
        eprintln!("skipping: TEST_DATABASE_URL is not set");
        return;
    };
    let Some((docker, socket_volume, store_volume)) = test_docker().await else {
        return;
    };
    let _docker_guard = lock_docker().await;
    repo.create_arena(new_arena(&[("openai", "gpt-5.5", "high")], 1), None)
        .await
        .unwrap();
    let claimed = repo.claim_run().await.unwrap().unwrap();
    let suffix = Uuid::new_v4().simple().to_string();

    // Create the good duplicate first and the bad one second; Docker lists
    // newest first, so the bad archive is evaluated first.
    let mut good_spec = LaunchSpec::new(claimed.id.clone(), claimed.arena_id.clone(), STUB_IMAGE);
    good_spec.command = Some(stub_script());
    good_spec.container_name = Some(format!("arena-test-good-{suffix}"));
    good_spec.volume_name = Some(format!("arena-test-good-vol-{suffix}"));
    let good = docker.create_run(good_spec).await.unwrap();
    docker.start(&good).await.unwrap();
    docker
        .copy_spec(&good, br#"{"schemaVersion":1}"#)
        .await
        .unwrap();

    let mut bad_spec = LaunchSpec::new(claimed.id.clone(), claimed.arena_id.clone(), STUB_IMAGE);
    bad_spec.command = Some(vec![
        "sh".into(),
        "-c".into(),
        "mkdir -p /work/artifacts/export/public; \
         echo ok > /work/artifacts/export/public/result.json; \
         ln -s /etc/passwd /work/artifacts/export/public/evil; \
         sleep 60"
            .into(),
    ]);
    bad_spec.container_name = Some(format!("arena-test-bad-{suffix}"));
    bad_spec.volume_name = Some(format!("arena-test-bad-vol-{suffix}"));
    let bad = docker.create_run(bad_spec).await.unwrap();
    docker.start(&bad).await.unwrap();
    docker
        .copy_spec(&bad, br#"{"schemaVersion":1}"#)
        .await
        .unwrap();
    repo.mark_running(
        uuid_of(&claimed),
        RunContainerRef {
            container_id: &good.container_id,
            volume_name: good.volume_name.as_deref().unwrap(),
        },
    )
    .await
    .unwrap();

    tokio::time::sleep(Duration::from_millis(500)).await;
    docker.stop(&good, Duration::from_secs(5)).await.unwrap();
    docker.stop(&bad, Duration::from_secs(5)).await.unwrap();
    wait_for_stopped(&docker, &good).await;
    wait_for_stopped(&docker, &bad).await;

    let recovery_root = tempfile::tempdir().unwrap();
    let report = queue::recover(&repo, &docker, recovery_root.path())
        .await
        .unwrap();
    assert!(report
        .recovered
        .iter()
        .any(|artifacts| artifacts.run_id == claimed.id
            && artifacts.path.join("public/result.json").exists()));
    assert!(
        report
            .errors
            .iter()
            .any(|issue| issue.run_id == claimed.id && issue.permanent),
        "the bad duplicate should be recorded/quarantined: {report:?}"
    );
    assert!(report.failed.is_empty());
    assert_eq!(
        repo.get_run(uuid_of(&claimed)).await.unwrap().status,
        RunStatus::Running
    );
    assert!(matches!(
        docker.inspect(&good).await,
        Err(lmhub_arena::docker::DockerError::ContainerNotFound(_))
    ));
    assert!(matches!(
        docker.inspect(&bad).await,
        Err(lmhub_arena::docker::DockerError::ContainerNotFound(_))
    ));
    cleanup_shared_volumes(&docker, &socket_volume, &store_volume).await;
}

#[tokio::test]
async fn recovery_keeps_a_transient_volume_with_a_good_container() {
    let Some((repo, _guard)) = locked_repo().await else {
        eprintln!("skipping: TEST_DATABASE_URL is not set");
        return;
    };
    let Some((docker, socket_volume, store_volume)) = test_docker().await else {
        return;
    };
    let _docker_guard = lock_docker().await;
    repo.create_arena(new_arena(&[("openai", "gpt-5.5", "high")], 1), None)
        .await
        .unwrap();
    let claimed = repo.claim_run().await.unwrap().unwrap();
    let handle = docker
        .create_run(LaunchSpec::new(
            claimed.id.clone(),
            claimed.arena_id.clone(),
            STUB_IMAGE,
        ))
        .await
        .unwrap();
    docker.start(&handle).await.unwrap();
    docker
        .copy_spec(&handle, br#"{"schemaVersion":1}"#)
        .await
        .unwrap();
    let probe_root = tempfile::tempdir().unwrap();
    wait_for_export(&docker, &handle, probe_root.path()).await;
    docker.stop(&handle, Duration::from_secs(5)).await.unwrap();
    wait_for_stopped(&docker, &handle).await;
    let volume = handle.volume_name.clone().unwrap();

    // Container archive succeeds, volume helper is transiently broken.
    let docker = docker.with_worker_image("");
    let recovery_root = tempfile::tempdir().unwrap();
    let report = queue::recover(&repo, &docker, recovery_root.path())
        .await
        .unwrap();
    assert!(report
        .recovered
        .iter()
        .any(|artifacts| !artifacts.from_volume));
    assert!(
        report
            .errors
            .iter()
            .any(|issue| issue.run_id == claimed.id && !issue.permanent),
        "the volume helper error should be transient: {report:?}"
    );
    assert_eq!(
        repo.get_run(uuid_of(&claimed)).await.unwrap().status,
        RunStatus::Running
    );
    assert!(
        docker.inspect(&handle).await.is_err(),
        "the good container is removed after its copy is local"
    );
    assert!(
        docker.volume_exists(&volume).await.unwrap(),
        "a transient volume must survive its container's cleanup"
    );

    // Force cleanup of the kept volume for the test fixtures.
    let _ = docker.remove_volume(&volume).await;
    cleanup_shared_volumes(&docker, &socket_volume, &store_volume).await;
}

#[tokio::test]
async fn recovery_keeps_a_transient_container_and_uses_its_good_volume() {
    let Some((repo, _guard)) = locked_repo().await else {
        eprintln!("skipping: TEST_DATABASE_URL is not set");
        return;
    };
    let Some((docker, socket_volume, store_volume)) = test_docker().await else {
        return;
    };
    let _docker_guard = lock_docker().await;
    repo.create_arena(new_arena(&[("openai", "gpt-5.5", "high")], 1), None)
        .await
        .unwrap();
    let claimed = repo.claim_run().await.unwrap().unwrap();
    let handle = queue::launch_claimed(&repo, &docker, &claimed, br#"{"schemaVersion":1}"#)
        .await
        .unwrap();
    let probe_root = tempfile::tempdir().unwrap();
    wait_for_export(&docker, &handle, probe_root.path()).await;
    docker.stop(&handle, Duration::from_secs(5)).await.unwrap();
    wait_for_stopped(&docker, &handle).await;
    let volume = handle.volume_name.clone().unwrap();

    // The container archive is transiently unavailable; the volume is good.
    let docker = docker.with_download_fault_for_container(
        &handle.container_name,
        "injected transient archive failure",
    );
    let recovery_root = tempfile::tempdir().unwrap();
    let report = queue::recover(&repo, &docker, recovery_root.path())
        .await
        .unwrap();
    assert!(report
        .recovered
        .iter()
        .any(|artifacts| artifacts.run_id == claimed.id && artifacts.from_volume));
    assert!(report
        .errors
        .iter()
        .any(|issue| issue.run_id == claimed.id && !issue.permanent));
    assert_eq!(
        repo.get_run(uuid_of(&claimed)).await.unwrap().status,
        RunStatus::Running
    );
    assert!(
        docker.inspect(&handle).await.is_ok(),
        "the transient container must be kept"
    );
    assert!(
        docker.volume_exists(&volume).await.unwrap(),
        "the transient container's volume must be kept"
    );

    docker.remove(&handle).await.unwrap();
    cleanup_shared_volumes(&docker, &socket_volume, &store_volume).await;
}

#[tokio::test]
async fn recovery_keeps_a_permanent_and_transient_mix_active() {
    let Some((repo, _guard)) = locked_repo().await else {
        eprintln!("skipping: TEST_DATABASE_URL is not set");
        return;
    };
    let Some((docker, socket_volume, store_volume)) = test_docker().await else {
        return;
    };
    let _docker_guard = lock_docker().await;
    repo.create_arena(new_arena(&[("openai", "gpt-5.5", "high")], 1), None)
        .await
        .unwrap();
    let claimed = repo.claim_run().await.unwrap().unwrap();
    let mut spec = LaunchSpec::new(claimed.id.clone(), claimed.arena_id.clone(), STUB_IMAGE);
    spec.command = Some(vec![
        "sh".into(),
        "-c".into(),
        "mkdir -p /work/artifacts/export/public; \
         echo ok > /work/artifacts/export/public/result.json; \
         ln -s /etc/passwd /work/artifacts/export/public/evil; \
         sleep 60"
            .into(),
    ]);
    let handle = docker.create_run(spec).await.unwrap();
    docker.start(&handle).await.unwrap();
    docker
        .copy_spec(&handle, br#"{"schemaVersion":1}"#)
        .await
        .unwrap();
    repo.mark_running(
        uuid_of(&claimed),
        RunContainerRef {
            container_id: &handle.container_id,
            volume_name: handle.volume_name.as_deref().unwrap(),
        },
    )
    .await
    .unwrap();
    tokio::time::sleep(Duration::from_millis(300)).await;
    docker.stop(&handle, Duration::from_secs(5)).await.unwrap();
    wait_for_stopped(&docker, &handle).await;
    let volume = handle.volume_name.clone().unwrap();

    // The container archive is permanently invalid; the volume helper is
    // transiently unavailable. The run must stay active and the transient
    // volume must survive.
    let docker = docker.with_worker_image("");
    let recovery_root = tempfile::tempdir().unwrap();
    let report = queue::recover(&repo, &docker, recovery_root.path())
        .await
        .unwrap();
    assert!(report
        .errors
        .iter()
        .any(|issue| issue.run_id == claimed.id && issue.permanent));
    assert!(report
        .errors
        .iter()
        .any(|issue| issue.run_id == claimed.id && !issue.permanent));
    assert!(report.failed.is_empty());
    assert_eq!(
        repo.get_run(uuid_of(&claimed)).await.unwrap().status,
        RunStatus::Running,
        "a permanent+transient mix must not terminalize the run"
    );
    assert!(matches!(
        docker.inspect(&handle).await,
        Err(lmhub_arena::docker::DockerError::ContainerNotFound(_))
    ));
    assert!(
        docker.volume_exists(&volume).await.unwrap(),
        "the transient source volume must be kept"
    );

    let _ = docker.remove_volume(&volume).await;
    cleanup_shared_volumes(&docker, &socket_volume, &store_volume).await;
}

#[tokio::test]
async fn recovery_quarantines_a_permanent_volume_beside_a_transient_container() {
    let Some((repo, _guard)) = locked_repo().await else {
        eprintln!("skipping: TEST_DATABASE_URL is not set");
        return;
    };
    let Some((docker, socket_volume, store_volume)) = test_docker().await else {
        return;
    };
    let _docker_guard = lock_docker().await;
    repo.create_arena(new_arena(&[("openai", "gpt-5.5", "high")], 1), None)
        .await
        .unwrap();
    let claimed = repo.claim_run().await.unwrap().unwrap();
    let mut spec = LaunchSpec::new(claimed.id.clone(), claimed.arena_id.clone(), STUB_IMAGE);
    spec.command = Some(vec![
        "sh".into(),
        "-c".into(),
        "mkdir -p /work/artifacts/export/public; \
         echo ok > /work/artifacts/export/public/result.json; \
         ln -s /etc/passwd /work/artifacts/export/public/evil; \
         sleep 60"
            .into(),
    ]);
    let handle = docker.create_run(spec).await.unwrap();
    docker.start(&handle).await.unwrap();
    docker
        .copy_spec(&handle, br#"{"schemaVersion":1}"#)
        .await
        .unwrap();
    repo.mark_running(
        uuid_of(&claimed),
        RunContainerRef {
            container_id: &handle.container_id,
            volume_name: handle.volume_name.as_deref().unwrap(),
        },
    )
    .await
    .unwrap();
    tokio::time::sleep(Duration::from_millis(300)).await;
    docker.stop(&handle, Duration::from_secs(5)).await.unwrap();
    wait_for_stopped(&docker, &handle).await;
    let volume = handle.volume_name.clone().unwrap();

    // Transient container; the volume's own archive is permanently invalid.
    let docker = docker.with_download_fault_for_container(
        &handle.container_name,
        "injected transient archive failure",
    );
    let recovery_root = tempfile::tempdir().unwrap();
    let report = queue::recover(&repo, &docker, recovery_root.path())
        .await
        .unwrap();
    assert!(report
        .errors
        .iter()
        .any(|issue| issue.run_id == claimed.id && !issue.permanent));
    assert!(report
        .errors
        .iter()
        .any(|issue| issue.run_id == claimed.id && issue.permanent));
    assert!(report.failed.is_empty());
    assert!(
        matches!(
            docker.inspect(&handle).await,
            Err(lmhub_arena::docker::DockerError::ContainerNotFound(_))
        ),
        "Docker cannot remove an in-use volume; the container is quarantined with it"
    );
    assert!(
        !docker.volume_exists(&volume).await.unwrap(),
        "the permanently invalid volume is quarantined even though the container is transient"
    );
    cleanup_shared_volumes(&docker, &socket_volume, &store_volume).await;
}

#[tokio::test]
async fn recovery_ignores_an_empty_archive() {
    let Some((repo, _guard)) = locked_repo().await else {
        eprintln!("skipping: TEST_DATABASE_URL is not set");
        return;
    };
    let Some((docker, socket_volume, store_volume)) = test_docker_with_command(vec![
        "sh".into(),
        "-c".into(),
        "mkdir -p /work/artifacts/export/public; sleep 60".into(),
    ])
    .await
    else {
        return;
    };
    let _docker_guard = lock_docker().await;
    repo.create_arena(new_arena(&[("openai", "gpt-5.5", "high")], 1), None)
        .await
        .unwrap();
    let claimed = repo.claim_run().await.unwrap().unwrap();
    let handle = queue::launch_claimed(&repo, &docker, &claimed, br#"{"schemaVersion":1}"#)
        .await
        .unwrap();
    docker.stop(&handle, Duration::from_secs(5)).await.unwrap();
    wait_for_stopped(&docker, &handle).await;

    let recovery_root = tempfile::tempdir().unwrap();
    let report = queue::recover(&repo, &docker, recovery_root.path())
        .await
        .unwrap();
    assert!(
        report.recovered.is_empty(),
        "an empty export must not count as recovered: {report:?}"
    );
    assert_eq!(report.failed, vec![claimed.id.clone()]);
    assert_eq!(
        repo.get_run(uuid_of(&claimed)).await.unwrap().status,
        RunStatus::Failed
    );
    cleanup_shared_volumes(&docker, &socket_volume, &store_volume).await;
}

#[tokio::test]
async fn recovery_promotes_from_a_created_container_with_an_unlabeled_volume() {
    let Some((repo, _guard)) = locked_repo().await else {
        eprintln!("skipping: TEST_DATABASE_URL is not set");
        return;
    };
    let Some((docker, socket_volume, store_volume)) = test_docker().await else {
        return;
    };
    let _docker_guard = lock_docker().await;
    repo.create_arena(new_arena(&[("openai", "gpt-5.5", "high")], 1), None)
        .await
        .unwrap();
    let claimed = repo.claim_run().await.unwrap().unwrap();

    let mut writer_spec = LaunchSpec::new(claimed.id.clone(), claimed.arena_id.clone(), STUB_IMAGE);
    writer_spec.label_volume = Some(false);
    let writer = docker.create_run(writer_spec).await.unwrap();
    docker.start(&writer).await.unwrap();
    docker
        .copy_spec(&writer, br#"{"schemaVersion":1}"#)
        .await
        .unwrap();
    let probe_root = tempfile::tempdir().unwrap();
    wait_for_export(&docker, &writer, probe_root.path()).await;
    docker.stop(&writer, Duration::from_secs(5)).await.unwrap();
    wait_for_stopped(&docker, &writer).await;
    docker.remove_container_only(&writer).await.unwrap();
    let volume = writer.volume_name.clone().unwrap();
    assert!(
        !docker
            .list_labeled_volumes()
            .await
            .unwrap()
            .iter()
            .any(|labeled| labeled.name == volume),
        "the test volume must not be discoverable by labels"
    );

    let mut created_spec =
        LaunchSpec::new(claimed.id.clone(), claimed.arena_id.clone(), STUB_IMAGE);
    created_spec.container_name = Some(format!("arena-anon-{}", Uuid::new_v4().simple()));
    created_spec.volume_name = Some(volume.clone());
    created_spec.label_volume = Some(false);
    let created = docker.create_run(created_spec).await.unwrap();

    let recovery_root = tempfile::tempdir().unwrap();
    let report = queue::recover(&repo, &docker, recovery_root.path())
        .await
        .unwrap();
    assert!(
        report
            .recovered
            .iter()
            .any(|artifacts| !artifacts.from_volume),
        "the created container source should be recovered: {report:?}"
    );
    let run = repo.get_run(uuid_of(&claimed)).await.unwrap();
    assert_eq!(run.status, RunStatus::Running);
    assert!(run.started_at.is_some());
    assert_eq!(run.volume_name.as_deref(), Some(volume.as_str()));
    assert!(matches!(
        docker.inspect(&created).await,
        Err(lmhub_arena::docker::DockerError::ContainerNotFound(_))
    ));
    cleanup_shared_volumes(&docker, &socket_volume, &store_volume).await;
}

#[tokio::test]
async fn recovery_prefers_a_started_container_over_a_created_one() {
    let Some((repo, _guard)) = locked_repo().await else {
        eprintln!("skipping: TEST_DATABASE_URL is not set");
        return;
    };
    let Some((docker, socket_volume, store_volume)) = test_docker().await else {
        return;
    };
    let _docker_guard = lock_docker().await;
    repo.create_arena(new_arena(&[("openai", "gpt-5.5", "high")], 1), None)
        .await
        .unwrap();
    let claimed = repo.claim_run().await.unwrap().unwrap();
    let started = docker
        .create_run(LaunchSpec::new(
            claimed.id.clone(),
            claimed.arena_id.clone(),
            STUB_IMAGE,
        ))
        .await
        .unwrap();
    docker.start(&started).await.unwrap();
    docker
        .copy_spec(&started, br#"{"schemaVersion":1}"#)
        .await
        .unwrap();
    let probe_root = tempfile::tempdir().unwrap();
    wait_for_export(&docker, &started, probe_root.path()).await;
    docker.stop(&started, Duration::from_secs(5)).await.unwrap();
    wait_for_stopped(&docker, &started).await;
    let volume = started.volume_name.clone().unwrap();

    // Created after the started container, so Docker lists it first.
    let mut created_spec =
        LaunchSpec::new(claimed.id.clone(), claimed.arena_id.clone(), STUB_IMAGE);
    created_spec.container_name = Some(format!("arena-created-{}", Uuid::new_v4().simple()));
    created_spec.volume_name = Some(volume.clone());
    let created = docker.create_run(created_spec).await.unwrap();

    let recovery_root = tempfile::tempdir().unwrap();
    let report = queue::recover(&repo, &docker, recovery_root.path())
        .await
        .unwrap();
    assert!(!report.recovered.is_empty());
    let run = repo.get_run(uuid_of(&claimed)).await.unwrap();
    assert_eq!(run.status, RunStatus::Running);
    assert_eq!(
        run.container_id.as_deref(),
        Some(started.container_id.as_str()),
        "promotion must prefer the started container over a created one"
    );
    assert!(matches!(
        docker.inspect(&created).await,
        Err(lmhub_arena::docker::DockerError::ContainerNotFound(_))
    ));
    cleanup_shared_volumes(&docker, &socket_volume, &store_volume).await;
}

#[tokio::test]
async fn recovery_promotes_from_a_volume_when_the_container_never_started() {
    let Some((repo, _guard)) = locked_repo().await else {
        eprintln!("skipping: TEST_DATABASE_URL is not set");
        return;
    };
    let Some((docker, socket_volume, store_volume)) = test_docker().await else {
        return;
    };
    let _docker_guard = lock_docker().await;
    repo.create_arena(new_arena(&[("openai", "gpt-5.5", "high")], 1), None)
        .await
        .unwrap();
    let claimed = repo.claim_run().await.unwrap().unwrap();

    // Populate a volume with a real export using a throwaway started worker.
    let writer = docker
        .create_run(LaunchSpec::new(
            claimed.id.clone(),
            claimed.arena_id.clone(),
            STUB_IMAGE,
        ))
        .await
        .unwrap();
    docker.start(&writer).await.unwrap();
    docker
        .copy_spec(&writer, br#"{"schemaVersion":1}"#)
        .await
        .unwrap();
    let probe_root = tempfile::tempdir().unwrap();
    wait_for_export(&docker, &writer, probe_root.path()).await;
    docker.stop(&writer, Duration::from_secs(5)).await.unwrap();
    wait_for_stopped(&docker, &writer).await;
    docker.remove_container_only(&writer).await.unwrap();
    let volume = writer.volume_name.clone().unwrap();

    // A created/never-started container with the same labeled volume; its
    // archive may be empty, but the volume holds the export.
    let mut created_spec =
        LaunchSpec::new(claimed.id.clone(), claimed.arena_id.clone(), STUB_IMAGE);
    created_spec.container_name = Some(format!("arena-created-{}", Uuid::new_v4().simple()));
    created_spec.volume_name = Some(volume.clone());
    let created = docker.create_run(created_spec).await.unwrap();

    let recovery_root = tempfile::tempdir().unwrap();
    let report = queue::recover(&repo, &docker, recovery_root.path())
        .await
        .unwrap();
    assert!(
        report
            .recovered
            .iter()
            .any(|artifacts| artifacts.from_volume),
        "the volume source must be evaluated: {report:?}"
    );
    let run = repo.get_run(uuid_of(&claimed)).await.unwrap();
    assert_eq!(run.status, RunStatus::Running);
    assert!(run.started_at.is_some());
    assert!(matches!(
        docker.inspect(&created).await,
        Err(lmhub_arena::docker::DockerError::ContainerNotFound(_))
    ));
    assert!(!docker.volume_exists(&volume).await.unwrap());
    cleanup_shared_volumes(&docker, &socket_volume, &store_volume).await;
}

#[tokio::test]
async fn recovery_promotes_from_a_container_source_without_a_labeled_volume() {
    let Some((repo, _guard)) = locked_repo().await else {
        eprintln!("skipping: TEST_DATABASE_URL is not set");
        return;
    };
    let Some((docker, socket_volume, store_volume)) = test_docker().await else {
        return;
    };
    let _docker_guard = lock_docker().await;
    repo.create_arena(new_arena(&[("openai", "gpt-5.5", "high")], 1), None)
        .await
        .unwrap();
    let claimed = repo.claim_run().await.unwrap().unwrap();
    let handle = docker
        .create_run(LaunchSpec::new(
            claimed.id.clone(),
            claimed.arena_id.clone(),
            STUB_IMAGE,
        ))
        .await
        .unwrap();
    docker.start(&handle).await.unwrap();
    docker
        .copy_spec(&handle, br#"{"schemaVersion":1}"#)
        .await
        .unwrap();
    let probe_root = tempfile::tempdir().unwrap();
    wait_for_export(&docker, &handle, probe_root.path()).await;
    docker.stop(&handle, Duration::from_secs(5)).await.unwrap();
    wait_for_stopped(&docker, &handle).await;
    // Simulate a run whose DB row never learned the volume/label.
    sqlx::query("UPDATE runs SET volume_name = NULL WHERE id = $1")
        .bind(uuid_of(&claimed))
        .execute(repo.pool())
        .await
        .unwrap();

    let recovery_root = tempfile::tempdir().unwrap();
    let report = queue::recover(&repo, &docker, recovery_root.path())
        .await
        .unwrap();
    assert!(report
        .recovered
        .iter()
        .any(|artifacts| artifacts.run_id == claimed.id));
    let run = repo.get_run(uuid_of(&claimed)).await.unwrap();
    assert_eq!(run.status, RunStatus::Running);
    assert!(run.started_at.is_some());
    assert_eq!(run.volume_name.as_deref(), handle.volume_name.as_deref());
    cleanup_shared_volumes(&docker, &socket_volume, &store_volume).await;
}

#[tokio::test]
async fn reconcile_isolates_a_transient_stop_error_and_continues() {
    let Some((repo, _guard)) = locked_repo().await else {
        eprintln!("skipping: TEST_DATABASE_URL is not set");
        return;
    };
    let Some((docker, socket_volume, store_volume)) = test_docker().await else {
        return;
    };
    let _docker_guard = lock_docker().await;

    repo.create_arena(new_arena(&[("openai", "gpt-5.5", "high")], 1), None)
        .await
        .unwrap();
    let bad_run = repo.claim_run().await.unwrap().unwrap();
    let bad_handle = queue::launch_claimed(&repo, &docker, &bad_run, br#"{"schemaVersion":1}"#)
        .await
        .unwrap();
    let bad_probe = tempfile::tempdir().unwrap();
    wait_for_export(&docker, &bad_handle, bad_probe.path()).await;
    repo.mark_finished(uuid_of(&bad_run), finish(Decimal::new(100, 2)))
        .await
        .unwrap();

    repo.create_arena(
        new_arena(&[("anthropic", "claude-sonnet-4-5", "low")], 1),
        None,
    )
    .await
    .unwrap();
    let good_run = repo.claim_run().await.unwrap().unwrap();
    let good_handle = queue::launch_claimed(&repo, &docker, &good_run, br#"{"schemaVersion":1}"#)
        .await
        .unwrap();
    let good_probe = tempfile::tempdir().unwrap();
    wait_for_export(&docker, &good_handle, good_probe.path()).await;
    docker
        .stop(&good_handle, Duration::from_secs(5))
        .await
        .unwrap();
    wait_for_stopped(&docker, &good_handle).await;
    repo.mark_finished(uuid_of(&good_run), finish(Decimal::new(100, 2)))
        .await
        .unwrap();

    let docker = docker.with_stop_fault_for(&bad_run.id, "injected stop failure");
    let cleanup_root = tempfile::tempdir().unwrap();
    let report = queue::reconcile(&repo, &docker, cleanup_root.path())
        .await
        .unwrap();
    assert!(
        report.errors.iter().any(|issue| issue.run_id == bad_run.id),
        "stop failure should be recorded: {report:?}"
    );
    assert!(
        docker.inspect(&bad_handle).await.is_ok(),
        "bad run resources must be kept after a transient stop error"
    );
    assert!(
        matches!(
            docker.inspect(&good_handle).await,
            Err(lmhub_arena::docker::DockerError::ContainerNotFound(_))
        ),
        "the pass must continue to the good run"
    );

    // Force cleanup of the intentionally stuck bad container.
    let _ = docker.stop(&bad_handle, Duration::from_secs(1)).await;
    docker.remove(&bad_handle).await.unwrap();
    cleanup_shared_volumes(&docker, &socket_volume, &store_volume).await;
}

#[tokio::test]
async fn archive_path_validation_rejects_unsafe_names() {
    use lmhub_arena::docker::safe_relative_path;
    use std::path::Path;

    assert!(safe_relative_path(Path::new("public/result.json")).is_some());
    assert!(safe_relative_path(Path::new("../escape")).is_none());
    assert!(safe_relative_path(Path::new("/etc/passwd")).is_none());
    assert!(safe_relative_path(Path::new("public/../../escape")).is_none());
}
