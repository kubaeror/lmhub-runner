//! Dispatcher integration tests.
//!
//! The export bridge and spec builder run without infrastructure. The live
//! end-to-end case needs `TEST_DATABASE_URL` and Docker; it skips cleanly when
//! either is absent and becomes a hard failure under
//! `ARENA_REQUIRE_INTEGRATION=1`.

use lmhub_arena::api::catalog::{ProviderInfo, StaticCatalog};
use lmhub_arena::config::ArenaConfig;
use lmhub_arena::db::{ArenaRepository, NewArena, NewRun};
use lmhub_arena::dispatcher::{
    build_run_spec, serialize_run_spec, ArenaPublisher, Dispatcher, DockerRunExecutor,
    RecoveryDriver,
};
use lmhub_arena::docker::DockerRuntime;
use lmhub_arena::export::{ExportReport, LoadedExport};
use lmhub_arena::publish::{NoopIndexLock, RepositoryExportState};
use lmhub_arena::queue::{QueueError, RecoveryReport};
use lmhub_arena::s3::ArenaStores;
use lmhub_arena::tasks::{load_task, LoadedTask};
use lmhub_arena::types::{
    AgentStatus, Arena, ArenaStatus, BuildStatus, ExportState, PreviewStatus, ResultBuild,
    ResultPhases, ResultTokenUsage, ResultV2, Run, RunStatus, ToolStat, RESULT_SCHEMA_VERSION,
};
use lmhub_core::pricing::ModelPricing;
use lmhub_core::{Capabilities, ModelInfo};
use serde_json::json;
use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

const STUB_IMAGE: &str = "alpine:3.20";

fn require_integration() -> bool {
    std::env::var("ARENA_REQUIRE_INTEGRATION")
        .map(|value| value == "1")
        .unwrap_or(false)
}

fn task_dir() -> (tempfile::TempDir, LoadedTask) {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("website.toml"),
        r#"
id = "website"
version = 1
build_command = ["pnpm", "build"]
preview_entry = "out/index.html"
source_max_bytes = 104857600

[dependencies]
next = "16.4.6"
"#,
    )
    .unwrap();
    std::fs::write(
        dir.path().join("website.md"),
        "Build a site.\n\n{{package_json}}\n",
    )
    .unwrap();
    let task = load_task(dir.path(), "website").unwrap();
    (dir, task)
}

fn catalog() -> StaticCatalog {
    StaticCatalog::new(vec![ProviderInfo {
        id: "openai".into(),
        name: "OpenAI".into(),
        models: vec![ModelInfo {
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
        }],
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

fn config() -> ArenaConfig {
    ArenaConfig::from_map(&BTreeMap::from([
        ("ARENA_AGENT_UID".into(), "1001".into()),
        ("ARENA_AGENT_GID".into(), "1001".into()),
        ("MAX_CONCURRENT_RUNS".into(), "1".into()),
        ("RUN_TIMEOUT_SECS".into(), "30".into()),
        ("ARENA_LLM_SOCKET".into(), "/run/arena/llm.sock".into()),
    ]))
}

fn arena(task: &LoadedTask) -> Arena {
    Arena {
        id: Uuid::new_v4().to_string(),
        name: "dispatcher-e2e".into(),
        task_id: task.spec.id.clone(),
        task_version: task.spec.version,
        task_prompt: task.prompt.clone(),
        prompt_sha256: task.prompt_sha256.clone(),
        catalog_version: Some("snapshot-1".into()),
        config: json!({}),
        status: ArenaStatus::Queued,
        created_at: "2026-12-01T12:00:00.000Z".into(),
        started_at: None,
        finished_at: None,
        total_cost_usd: None,
        error: None,
    }
}

fn run(arena: &Arena) -> Run {
    Run {
        id: Uuid::new_v4().to_string(),
        arena_id: arena.id.clone(),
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
        dependency_check: Default::default(),
    }
}

fn write_export(root: &Path, result: &ResultV2) {
    let private = root.join("private");
    let public = root.join("public");
    let preview = root.join("preview");
    std::fs::create_dir_all(&private).unwrap();
    std::fs::create_dir_all(&public).unwrap();
    std::fs::create_dir_all(&preview).unwrap();
    std::fs::write(
        private.join("artifact-manifest.json"),
        serde_json::to_vec(&lmhub_arena::export::ArtifactManifest {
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
        serde_json::to_vec(result).unwrap(),
    )
    .unwrap();
    std::fs::write(preview.join("preview.json"), b"not used").unwrap();
    std::fs::remove_file(preview.join("preview.json")).unwrap();
    // The bridge only needs the two documents; publication is covered by the
    // e2e case and the publish suite.
}

#[test]
fn export_bridge_reads_an_existing_downloaded_export() {
    let dir = tempfile::tempdir().unwrap();
    let tasks = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../arena/tasks");
    let run = run(&arena(&load_task(&tasks, "website").unwrap()));
    let result = result(&run);
    let root = dir.path().join("export");
    write_export(&root, &result);

    let report = ExportReport::load_from_dir(
        &root.join("private"),
        &root.join("public"),
        &root.join("preview"),
    )
    .unwrap();
    assert_eq!(report.result.run_id, run.export_run_id);
    assert_eq!(report.manifest.run_id, run.export_run_id);
    let loaded = LoadedExport::load_from_dir(
        &root.join("private"),
        &root.join("public"),
        &root.join("preview"),
    )
    .unwrap();
    assert!(loaded.preview_manifest.is_none());

    std::fs::write(root.join("public/result.json"), b"not json").unwrap();
    assert!(LoadedExport::load_from_dir(
        &root.join("private"),
        &root.join("public"),
        &root.join("preview")
    )
    .is_err());
}

#[test]
fn spec_builder_checks_the_task_hash_and_model() {
    let (dir, task) = task_dir();
    let arena = arena(&task);
    let run = run(&arena);
    let catalog = catalog();
    let config = config();
    let spec = build_run_spec(&arena, &run, dir.path(), &catalog, &config, "token").unwrap();
    assert_eq!(spec.task.version, arena.task_version);
    assert_eq!(spec.task.prompt_sha256, arena.prompt_sha256);
    assert_eq!(spec.pricing.as_ref().unwrap()["source"], "models.dev");
    let bytes = serialize_run_spec(&spec).unwrap();
    assert!(!bytes.is_empty());

    let mut stale = arena.clone();
    stale.prompt_sha256 = "f".repeat(64);
    assert!(build_run_spec(&stale, &run, dir.path(), &catalog, &config, "token").is_err());

    let mut unknown = run.clone();
    unknown.model_id = "missing".into();
    assert!(build_run_spec(&arena, &unknown, dir.path(), &catalog, &config, "token").is_err());
}

struct TestDb {
    repo: ArenaRepository,
    base_url: String,
    schema: String,
}

impl TestDb {
    async fn cleanup(self) {
        if let Ok(pool) = sqlx::PgPool::connect(&self.base_url).await {
            // Schema names come from a fixed prefix plus a UUID, never input.
            let sql = sqlx::AssertSqlSafe(format!("DROP SCHEMA IF EXISTS {} CASCADE", self.schema));
            let _ = sqlx::query(sql).execute(&pool).await;
        }
    }
}

/// Isolate the dispatcher e2e from the queue suite's shared schema.
async fn test_repo() -> Option<TestDb> {
    let url = match std::env::var("TEST_DATABASE_URL") {
        Ok(url) => url,
        Err(_) if require_integration() => {
            panic!("ARENA_REQUIRE_INTEGRATION=1 but TEST_DATABASE_URL is not set")
        }
        Err(_) => {
            eprintln!("skipping dispatcher e2e: TEST_DATABASE_URL is not set");
            return None;
        }
    };
    let schema = format!("arena_dispatcher_{}", Uuid::new_v4().simple());
    let admin = sqlx::PgPool::connect(&url)
        .await
        .expect("test database admin connection");
    let sql = sqlx::AssertSqlSafe(format!("CREATE SCHEMA {schema}"));
    sqlx::query(sql)
        .execute(&admin)
        .await
        .expect("create isolated schema");
    let separator = if url.contains('?') { '&' } else { '?' };
    let scoped = format!("{url}{separator}options=-c%20search_path%3D{schema}");
    let repo = ArenaRepository::connect(&scoped)
        .await
        .expect("test database in isolated schema");
    repo.migrate().await.expect("migrations apply");
    Some(TestDb {
        repo,
        base_url: url,
        schema,
    })
}

struct NoopRecovery;

#[async_trait::async_trait]
impl RecoveryDriver for NoopRecovery {
    async fn recover(&self, _export_root: &Path) -> Result<RecoveryReport, QueueError> {
        Ok(RecoveryReport::default())
    }
}

async fn test_docker() -> Option<(DockerRuntime, String, String)> {
    let runtime = match DockerRuntime::connect_with_image(STUB_IMAGE).await {
        Ok(runtime) => runtime,
        Err(error) if require_integration() => panic!("Docker is unavailable: {error}"),
        Err(error) => {
            eprintln!("skipping dispatcher e2e: Docker is unavailable: {error}");
            return None;
        }
    };
    if let Err(error) = runtime.ping().await {
        if require_integration() {
            panic!("Docker daemon is not reachable: {error}");
        }
        eprintln!("skipping dispatcher e2e: daemon not reachable: {error}");
        return None;
    }
    if let Err(error) = runtime.ensure_image(STUB_IMAGE).await {
        if require_integration() {
            panic!("cannot ensure {STUB_IMAGE}: {error}");
        }
        eprintln!("skipping dispatcher e2e: cannot ensure {STUB_IMAGE}: {error}");
        return None;
    }
    let suffix = Uuid::new_v4().simple().to_string();
    let socket_volume = format!("arena-dispatcher-sock-{suffix}");
    let store_volume = format!("arena-dispatcher-store-{suffix}");
    let runtime = runtime
        .with_socket_group("1001")
        .with_socket_volume(socket_volume.clone())
        .with_pnpm_store_volume(store_volume.clone())
        .with_worker_command(stub_worker());
    Some((runtime, socket_volume, store_volume))
}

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

fn stub_worker() -> Vec<String> {
    let script = r#"
set -eu
sleep 1
RUN=$(sed -n 's/.*"exportRunId":"\([^"]*\)".*/\1/p' /work/spec.json)
OUT=/work/artifacts/export
mkdir -p "$OUT/private" "$OUT/public" "$OUT/preview"
printf 'export default 1\n' > /tmp/page.tsx
tar -czf "$OUT/private/source.tar.gz" -C /tmp page.tsx
cat > "$OUT/private/artifact-manifest.json" <<EOF
{"runId":"$RUN","model":"gpt-5.5","generatedAt":"2026-12-01T12:06:00.000Z","entries":[]}
EOF
printf '{"schemaVersion":2}\n' > "$OUT/private/statistics.json"
: > "$OUT/private/events.jsonl"
printf '{"model":"gpt-5.5","scenario":"website","entries":[]}\n' > "$OUT/private/conversation.json"
: > "$OUT/private/build.log"
: > "$OUT/private/install.log"
printf '{"missing":[],"extra":[],"wrongVersions":[]}\n' > "$OUT/private/dependency-check.json"
cat > "$OUT/public/result.json" <<EOF
{"schemaVersion":2,"model":"gpt-5.5","modelId":"gpt-5.5","scenario":"website","runId":"$RUN","startedAt":"2026-12-01T12:00:00.000Z","finishedAt":"2026-12-01T12:06:00.000Z","durationMs":360000,"turnsUsed":18,"maxTurns":30,"totalToolCalls":0,"toolsCalled":[],"tokenUsage":{"prompt":120000,"completion":18000,"total":138000,"cacheReadTokens":40000,"cacheWriteTokens":null,"cacheHitRate":0.3333},"costUsd":0.42,"stopReason":"end_turn","success":true,"status":"completed","errors":[],"warningsCount":0,"agentStatus":"completed","buildStatus":"success","previewAvailable":false,"build":{"installMs":42000,"buildMs":51000,"exitCode":0},"phases":{"queueMs":0,"agentMs":259000,"installMs":42000,"buildMs":51000,"screenshotMs":8000,"totalMs":360000},"toolStats":[],"dependencyCheck":{"missing":[],"extra":[],"wrongVersions":[]}}
EOF
"#;
    vec!["sh".into(), "-c".into(), script.into()]
}

#[tokio::test]
async fn live_stub_run_claims_launches_finishes_publishes_and_indexes() {
    let Some(_docker_lock) = cross_process_docker_lock() else {
        eprintln!("skipping dispatcher e2e: Docker suite lock unavailable");
        return;
    };
    let Some(db) = test_repo().await else {
        return;
    };
    let repo = db.repo.clone();
    let Some((docker, socket_volume, store_volume)) = test_docker().await else {
        return;
    };
    let (tasks, task) = task_dir();
    let arena = arena(&task);
    let run = run(&arena);
    let outcome = repo
        .create_arena(
            NewArena {
                name: arena.name.clone(),
                task_id: arena.task_id.clone(),
                task_version: arena.task_version,
                task_prompt: arena.task_prompt.clone(),
                prompt_sha256: arena.prompt_sha256.clone(),
                catalog_version: arena.catalog_version.clone(),
                config: json!({}),
                models: vec![NewRun {
                    provider_id: run.provider_id.clone(),
                    model_id: run.model_id.clone(),
                    reasoning: run.reasoning.clone(),
                    reasoning_levels: None,
                    max_output_tokens: run.max_output_tokens,
                }],
                repetitions: 1,
                max_cost_usd: None,
            },
            None,
        )
        .await
        .unwrap();
    let db_run = outcome.runs()[0].clone();
    let stores = ArenaStores::in_memory();
    let repo_arc = Arc::new(repo.clone());
    let dispatcher_repo: Arc<dyn lmhub_arena::dispatcher::DispatcherRepository> = repo_arc.clone();
    let publisher = Arc::new(ArenaPublisher::new(
        stores.clone(),
        Arc::new(NoopIndexLock),
        Arc::new(RepositoryExportState::new(repo.clone())),
    ));
    let executor = Arc::new(DockerRunExecutor::new(repo_arc, docker.clone()));
    let recovery = Arc::new(NoopRecovery);
    let export_root = tempfile::tempdir().unwrap();
    let dispatcher = Arc::new(Dispatcher::new(
        dispatcher_repo,
        executor,
        publisher,
        recovery,
        Arc::new(catalog()),
        Arc::new(config()),
        tasks.path().to_path_buf(),
        lmhub_arena::api::events::EventHub::default(),
        export_root.path().to_path_buf(),
    ));
    let token = CancellationToken::new();
    let worker_token = token.clone();
    let task = tokio::spawn(async move { dispatcher.run(worker_token).await });

    let mut finished = None;
    for _ in 0..200 {
        let current = repo
            .get_run(Uuid::parse_str(&db_run.id).unwrap())
            .await
            .unwrap();
        if current.status == RunStatus::Finished && current.export_state == ExportState::Indexed {
            finished = Some(current);
            break;
        }
        if current.status == RunStatus::Failed {
            panic!("dispatcher failed the run: {:?}", current.error_message);
        }
        if current.status == RunStatus::Finished && current.export_state == ExportState::Failed {
            panic!("publication failed for a finished run");
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    token.cancel();
    let _ = tokio::time::timeout(Duration::from_secs(10), task).await;
    let finished = finished.expect("run must finish");
    assert_eq!(finished.agent_status, Some(AgentStatus::Completed));
    assert_eq!(finished.build_status, Some(BuildStatus::Success));
    assert_eq!(finished.preview_status, Some(PreviewStatus::Unavailable));
    assert_eq!(finished.export_state, ExportState::Indexed);
    let key = format!(
        "arena/{}/openai/gpt-5.5/result.json",
        finished.export_run_id
    );
    assert!(stores.public.get(&key).await.unwrap().is_some());
    let index = stores
        .public
        .get("arena/index.json")
        .await
        .unwrap()
        .unwrap();
    let index: serde_json::Value = serde_json::from_slice(&index).unwrap();
    assert!(index["runs"].as_array().unwrap().iter().any(|run| {
        run["scenarioTs"] == serde_json::Value::String(finished.export_run_id.clone())
    }));

    let _ = docker_cleanup(&socket_volume, &store_volume).await;
    db.cleanup().await;
}

async fn docker_cleanup(socket: &str, store: &str) {
    if let Ok(docker) = DockerRuntime::connect().await {
        let _ = docker.remove_volume(socket).await;
        let _ = docker.remove_volume(store).await;
    }
}
