//! End-to-end HTTP tests for the admin API.
//!
//! These tests use the in-memory repository, three in-memory object stores and
//! a deterministic catalog. No Postgres, Docker or S3 endpoint is required.

use axum::body::{Body, Bytes};
use axum::http::{header, HeaderMap, Method, Request, StatusCode};
use axum::Router;
use flate2::write::GzEncoder;
use flate2::Compression;
use http_body_util::BodyExt as _;
use lmhub_arena::api::catalog::{ProviderInfo, StaticCatalog};
use lmhub_arena::api::client::{ArenaClient, ClientError};
use lmhub_arena::api::events::{ApiEvent, EventHub, SseTotals};
use lmhub_arena::api::health::{DiskUsage, FixedDiskHealth};
use lmhub_arena::api::rate_limit::RateLimiter;
use lmhub_arena::api::repo::{ApiRepository, MemoryRepository};
use lmhub_arena::api::{router, ApiState, ArenaCanceller};
use lmhub_arena::build::LOG_MAX_BYTES;
use lmhub_arena::config::{ArenaConfig, SecretString};
use lmhub_arena::export::{ArtifactManifest, ManifestEntry};
use lmhub_arena::publish::NoopIndexLock;
use lmhub_arena::s3::{ArenaStore, ArenaStores, MemoryStore, StoreError};
use lmhub_arena::types::{
    AgentStatus, Arena, ArenaStatus, BuildStatus, ExportState, PreviewStatus, ResultV2, Run,
    RunStatus,
};
use lmhub_core::{Capabilities, ModelInfo, ReasoningLevel};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tempfile::TempDir;
use tower::ServiceExt as _;
use uuid::Uuid;

const TOKEN: &str = "arena-test-token-0123456789";
const ARENA_ID: &str = "5a4b3c2d-1e0f-4a5b-8c7d-9e0f1a2b3c4d";
const RUN_ID: &str = "0f1e2d3c-4b5a-6978-8796-a5b4c3d2e1f0";
const EXPORT_ID: &str = "website_2026-12-01T12-00-00-000Z";

struct TestEnv {
    router: Router,
    state: ApiState,
    repo: Arc<MemoryRepository>,
    hub: EventHub,
    _socket: Option<tokio::net::UnixListener>,
    _tmp: TempDir,
}

impl TestEnv {
    fn new() -> Self {
        Self::with_stores(ArenaStores::in_memory(), false)
    }

    fn with_socket() -> Self {
        Self::with_stores(ArenaStores::in_memory(), true)
    }

    fn with_stores(stores: ArenaStores, bind_socket: bool) -> Self {
        Self::with_config(ArenaConfig::default(), stores, bind_socket)
    }

    fn with_config(mut config: ArenaConfig, stores: ArenaStores, bind_socket: bool) -> Self {
        let tmp = tempfile::tempdir().unwrap();
        let socket_path = tmp.path().join("llm.sock");
        #[cfg(unix)]
        let socket = bind_socket
            .then(|| tokio::net::UnixListener::bind(&socket_path).expect("test llm socket binds"));
        #[cfg(not(unix))]
        let socket = {
            let _ = bind_socket;
            None
        };
        config.llm_socket = socket_path;
        let repo = Arc::new(MemoryRepository::new());
        let catalog: Arc<dyn lmhub_arena::api::catalog::CatalogProvider> = Arc::new(test_catalog());
        let mut state = ApiState::from_parts(
            repo.clone(),
            stores,
            Arc::new(config),
            SecretString::new(TOKEN),
            catalog,
            tasks_dir(),
            Arc::new(NoopIndexLock),
        );
        state.sse_heartbeat = Duration::from_millis(25);
        let hub = state.events.clone();
        Self {
            router: router(state.clone()),
            state,
            repo,
            hub,
            _socket: socket,
            _tmp: tmp,
        }
    }

    fn with_canceller(canceller: Arc<dyn ArenaCanceller>) -> Self {
        let mut env = Self::with_socket();
        env.state = env.state.clone().with_arena_canceller(canceller);
        env.router = router(env.state.clone());
        env
    }

    fn with_disk_usage(usage: DiskUsage, warn_percent: f64) -> Self {
        let mut env = Self::with_socket();
        env.state = env
            .state
            .clone()
            .with_disk_health(Arc::new(FixedDiskHealth(usage)), warn_percent);
        env.router = router(env.state.clone());
        env
    }

    fn with_rate_limiter(limiter: Arc<RateLimiter>) -> Self {
        let mut env = Self::with_socket();
        env.state = env.state.clone().with_rate_limiter(limiter);
        env.router = router(env.state.clone());
        env
    }
}

#[derive(Default)]
struct RecordingCanceller {
    calls: Mutex<Vec<(Uuid, Vec<String>)>>,
    fail: bool,
}

#[async_trait::async_trait]
impl ArenaCanceller for RecordingCanceller {
    async fn cancel_runs(&self, arena_id: Uuid, run_ids: &[String]) -> Result<(), String> {
        self.calls
            .lock()
            .unwrap()
            .push((arena_id, run_ids.to_vec()));
        if self.fail {
            Err("docker stop failed".into())
        } else {
            Ok(())
        }
    }
}

#[derive(Default)]
struct FailOnceCanceller {
    calls: Mutex<Vec<(Uuid, Vec<String>)>>,
}

#[async_trait::async_trait]
impl ArenaCanceller for FailOnceCanceller {
    async fn cancel_runs(&self, arena_id: Uuid, run_ids: &[String]) -> Result<(), String> {
        let mut calls = self.calls.lock().unwrap();
        calls.push((arena_id, run_ids.to_vec()));
        if calls.len() == 1 {
            Err("docker stop failed once".into())
        } else {
            Ok(())
        }
    }
}

fn tasks_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../arena/tasks")
}

fn model(id: &str, max_output: Option<u64>, levels: Option<Vec<ReasoningLevel>>) -> ModelInfo {
    ModelInfo {
        id: id.into(),
        name: id.into(),
        family: None,
        context_window: Some(200_000),
        max_output,
        capabilities: Capabilities {
            tool_call: true,
            reasoning: levels.is_some(),
            reasoning_levels: levels,
            ..Capabilities::default()
        },
    }
}

fn test_catalog() -> StaticCatalog {
    StaticCatalog::new(vec![
        ProviderInfo {
            id: "openai".into(),
            name: "OpenAI".into(),
            models: vec![model(
                "gpt-5.5",
                Some(4_096),
                Some(vec![ReasoningLevel::Low, ReasoningLevel::High]),
            )],
        },
        ProviderInfo {
            id: "anthropic".into(),
            name: "Anthropic".into(),
            models: vec![model("claude-sonnet-4-5", None, None)],
        },
    ])
    .with_version("test-catalog")
}

fn request(
    method: Method,
    uri: &str,
    token: Option<&str>,
    body: Option<serde_json::Value>,
) -> Request<Body> {
    let mut builder = Request::builder().method(method).uri(uri);
    if let Some(token) = token {
        builder = builder.header(header::AUTHORIZATION, format!("Bearer {token}"));
    }
    match body {
        Some(body) => builder
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(serde_json::to_vec(&body).unwrap()))
            .unwrap(),
        None => builder.body(Body::empty()).unwrap(),
    }
}

fn raw_request(
    method: Method,
    uri: &str,
    token: Option<&str>,
    content_type: Option<&str>,
    body: Vec<u8>,
) -> Request<Body> {
    let mut builder = Request::builder().method(method).uri(uri);
    if let Some(token) = token {
        builder = builder.header(header::AUTHORIZATION, format!("Bearer {token}"));
    }
    if let Some(content_type) = content_type {
        builder = builder.header(header::CONTENT_TYPE, content_type);
    }
    builder.body(Body::from(body)).unwrap()
}

async fn call(env: &TestEnv, request: Request<Body>) -> (StatusCode, HeaderMap, Bytes) {
    let response = env.router.clone().oneshot(request).await.unwrap();
    let status = response.status();
    let headers = response.headers().clone();
    let body = axum::body::to_bytes(response.into_body(), 16 * 1024 * 1024)
        .await
        .unwrap();
    (status, headers, body)
}

fn json(body: &[u8]) -> serde_json::Value {
    serde_json::from_slice(body).unwrap()
}

#[track_caller]
fn assert_api_error(
    status: StatusCode,
    headers: &HeaderMap,
    body: &[u8],
    expected_status: StatusCode,
    expected_code: &str,
) {
    assert_eq!(status, expected_status);
    let request_id = headers
        .get("x-request-id")
        .expect("every error carries x-request-id")
        .to_str()
        .unwrap();
    let value = json(body);
    assert_eq!(
        value["error"]["requestId"], request_id,
        "envelope must echo the header request id: {value}"
    );
    assert_eq!(value["error"]["code"], expected_code);
    assert!(
        value["error"]["message"]
            .as_str()
            .is_some_and(|message| !message.is_empty()),
        "error message must be present: {value}"
    );
    assert!(
        !String::from_utf8_lossy(body).contains("arena/"),
        "error body leaked a private key: {value}"
    );
}

fn create_body(reasoning: &str) -> serde_json::Value {
    serde_json::json!({
        "name": "website-2026-12",
        "taskId": "website",
        "models": [
            {"providerId": "openai", "modelId": "gpt-5.5", "reasoning": reasoning},
            {"providerId": "anthropic", "modelId": "claude-sonnet-4-5", "reasoning": "high"}
        ],
        "repetitions": 2,
        "maxCostUsd": 5
    })
}

async fn create_arena(env: &TestEnv, body: serde_json::Value) -> serde_json::Value {
    let (status, _, bytes) = call(
        env,
        request(Method::POST, "/api/arenas", Some(TOKEN), Some(body)),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::CREATED,
        "{}",
        String::from_utf8_lossy(&bytes)
    );
    json(&bytes)
}

fn sample_arena(id: &str, status: ArenaStatus) -> Arena {
    Arena {
        id: id.into(),
        name: "website-2026-12".into(),
        task_id: "website".into(),
        task_version: 1,
        task_prompt: "prompt".into(),
        prompt_sha256: "a".repeat(64),
        catalog_version: Some("test-catalog".into()),
        config: serde_json::json!({}),
        status,
        created_at: "2026-12-01T12:00:00.000Z".into(),
        started_at: None,
        finished_at: None,
        total_cost_usd: None,
        error: None,
    }
}

fn sample_run(id: &str, arena_id: &str, status: RunStatus) -> Run {
    Run {
        id: id.into(),
        arena_id: arena_id.into(),
        export_run_id: EXPORT_ID.into(),
        provider_id: "openai".into(),
        model_id: "gpt-5.5".into(),
        reasoning: "high".into(),
        max_output_tokens: 4_096,
        repetition: 1,
        attempt: 1,
        status,
        agent_status: None,
        build_status: None,
        preview_status: None,
        created_at: "2026-12-01T12:00:00.000Z".into(),
        started_at: None,
        finished_at: None,
        queue_ms: Some(1_200),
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

fn tar_gz(entries: &[(&str, &[u8])]) -> Vec<u8> {
    let encoder = GzEncoder::new(Vec::new(), Compression::default());
    let mut builder = tar::Builder::new(encoder);
    for (path, data) in entries {
        let mut header = tar::Header::new_gnu();
        header.set_path(path).unwrap();
        header.set_size(data.len() as u64);
        header.set_mode(0o644);
        header.set_cksum();
        builder.append(&header, *data).unwrap();
    }
    builder.into_inner().unwrap().finish().unwrap()
}

#[tokio::test]
async fn health_requires_auth_and_reports_all_checks() {
    let env = TestEnv::with_socket();
    let (status, headers, bytes) =
        call(&env, request(Method::GET, "/api/health", None, None)).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    let request_id = headers
        .get("x-request-id")
        .unwrap()
        .to_str()
        .unwrap()
        .to_string();
    let body = json(&bytes);
    assert_eq!(body["error"]["code"], "unauthorized");
    assert_eq!(body["error"]["requestId"], request_id);

    let (status, _, bytes) =
        call(&env, request(Method::GET, "/api/health", Some(TOKEN), None)).await;
    assert_eq!(
        status,
        StatusCode::OK,
        "{}",
        String::from_utf8_lossy(&bytes)
    );
    let body = json(&bytes);
    assert_eq!(body["status"], "ok");
    assert_eq!(body["queueDepth"], 0);
    assert_eq!(body["checks"]["database"]["ok"], true);
    assert_eq!(body["checks"]["publicStore"]["ok"], true);
}

#[tokio::test]
async fn health_is_503_when_a_store_or_socket_is_missing() {
    let failing = ArenaStores {
        public: Arc::new(MemoryStore::new()),
        private: Arc::new(FailingStore),
        preview: Arc::new(MemoryStore::new()),
    };
    let env = TestEnv::with_stores(failing, true);
    let (status, _, bytes) =
        call(&env, request(Method::GET, "/api/health", Some(TOKEN), None)).await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    let body = json(&bytes);
    assert_eq!(body["status"], "unhealthy");
    assert_eq!(body["checks"]["privateStore"]["ok"], false);

    let env = TestEnv::new();
    let (status, _, _) = call(&env, request(Method::GET, "/api/health", Some(TOKEN), None)).await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
}

#[tokio::test]
async fn health_fails_above_the_injected_disk_threshold() {
    let under = TestEnv::with_disk_usage(
        DiskUsage {
            total_bytes: 1000,
            available_bytes: 250,
        },
        80.0,
    );
    let (status, _, bytes) = call(
        &under,
        request(Method::GET, "/api/health", Some(TOKEN), None),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::OK,
        "{}",
        String::from_utf8_lossy(&bytes)
    );
    let body = json(&bytes);
    assert_eq!(body["checks"]["disk"]["ok"], true);
    assert_eq!(body["checks"]["disk"]["usedPercent"], 75.0);
    assert_eq!(body["checks"]["disk"]["warnPercent"], 80.0);

    let over = TestEnv::with_disk_usage(
        DiskUsage {
            total_bytes: 1000,
            available_bytes: 199,
        },
        80.0,
    );
    let (status, _, bytes) = call(
        &over,
        request(Method::GET, "/api/health", Some(TOKEN), None),
    )
    .await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    let body = json(&bytes);
    assert_eq!(body["status"], "unhealthy");
    assert_eq!(body["checks"]["disk"]["ok"], false);
    assert!(body["checks"]["disk"]["usedPercent"].as_f64().unwrap() > 80.0);
}

#[tokio::test]
async fn request_id_is_echoed_in_headers_and_error_envelopes() {
    let env = TestEnv::new();
    let request = Request::builder()
        .method(Method::POST)
        .uri("/api/arenas")
        .header(header::AUTHORIZATION, format!("Bearer {TOKEN}"))
        .header("x-request-id", "client-request-42")
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from("{"))
        .unwrap();
    let (status, headers, bytes) = call(&env, request).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(headers.get("x-request-id").unwrap(), "client-request-42");
    let body = json(&bytes);
    assert_eq!(body["error"]["requestId"], "client-request-42");
}

#[tokio::test]
async fn rate_limiter_returns_429_with_retry_after_and_is_per_client() {
    let env = TestEnv::with_rate_limiter(Arc::new(RateLimiter::new(1, 1)));

    let allowed = Request::builder()
        .method(Method::GET)
        .uri("/api/health")
        .header(header::AUTHORIZATION, format!("Bearer {TOKEN}"))
        .header("x-forwarded-for", "198.51.100.20")
        .body(Body::empty())
        .unwrap();
    let (status, _, _) = call(&env, allowed).await;
    assert_eq!(status, StatusCode::OK);

    let limited = Request::builder()
        .method(Method::GET)
        .uri("/api/health")
        .header(header::AUTHORIZATION, format!("Bearer {TOKEN}"))
        .header("x-forwarded-for", "198.51.100.20")
        .header("x-request-id", "rate-limited-1")
        .body(Body::empty())
        .unwrap();
    let (status, headers, bytes) = call(&env, limited).await;
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(headers.get("retry-after").unwrap(), "60");
    assert_eq!(headers.get("x-request-id").unwrap(), "rate-limited-1");
    let body = json(&bytes);
    assert_eq!(body["error"]["code"], "rate_limited");
    assert_eq!(body["error"]["requestId"], "rate-limited-1");

    let other_client = Request::builder()
        .method(Method::GET)
        .uri("/api/health")
        .header(header::AUTHORIZATION, format!("Bearer {TOKEN}"))
        .header("x-forwarded-for", "198.51.100.21")
        .body(Body::empty())
        .unwrap();
    let (status, _, _) = call(&env, other_client).await;
    assert_eq!(status, StatusCode::OK);
}

#[tokio::test]
async fn create_arena_enqueues_runs_with_resolved_reasoning_and_output_cap() {
    let env = TestEnv::new();
    let response = create_arena(&env, create_body("medium")).await;
    assert!(response["arenaId"].is_string());
    assert_eq!(response["runIds"].as_array().unwrap().len(), 4);
    assert!(!response["requestId"].as_str().unwrap().is_empty());

    let arena_id = Uuid::parse_str(response["arenaId"].as_str().unwrap()).unwrap();
    let arena = env.repo.get_arena(arena_id).await.unwrap();
    assert_eq!(arena.status, ArenaStatus::Queued);
    assert_eq!(arena.task_version, 1);
    assert_eq!(arena.catalog_version.as_deref(), Some("test-catalog"));
    let task = lmhub_arena::tasks::load_task(&tasks_dir(), "website").unwrap();
    assert_eq!(arena.task_prompt, task.prompt);
    assert_eq!(arena.prompt_sha256, task.prompt_sha256);
    assert_eq!(arena.config["maxCostUsd"].as_f64(), Some(5.0));
    assert_eq!(
        arena.config["models"][0]["reasoning"], "high",
        "the persisted config carries the effective clamped level"
    );
    assert_eq!(
        arena.config["models"][0]["maxOutputTokens"].as_u64(),
        Some(4_096)
    );

    let runs = env.repo.runs_for_arena(arena_id).await.unwrap();
    assert_eq!(runs.len(), 4);
    assert!(runs.iter().all(|run| run.status == RunStatus::Queued));
    let openai = runs.iter().find(|run| run.provider_id == "openai").unwrap();
    assert_eq!(
        openai.reasoning, "high",
        "medium clamps up to the nearest level"
    );
    assert_eq!(openai.max_output_tokens, 4_096);
    let anthropic = runs
        .iter()
        .find(|run| run.provider_id == "anthropic")
        .unwrap();
    assert_eq!(
        anthropic.max_output_tokens, 16_384,
        "unknown cap uses default"
    );
}

#[tokio::test]
async fn create_validation_returns_422_not_500() {
    let env = TestEnv::new();

    let mut duplicate = create_body("high");
    duplicate["models"] = serde_json::json!([
        {"providerId": "openai", "modelId": "gpt-5.5", "reasoning": "high"},
        {"providerId": "openai", "modelId": "gpt-5.5", "reasoning": "medium"}
    ]);
    let (status, _, bytes) = call(
        &env,
        request(Method::POST, "/api/arenas", Some(TOKEN), Some(duplicate)),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(json(&bytes)["error"]["code"], "invalid_request");

    let mut unknown_model = create_body("high");
    unknown_model["models"] = serde_json::json!([
        {"providerId": "openai", "modelId": "not-a-model", "reasoning": "high"}
    ]);
    let (status, _, _) = call(
        &env,
        request(
            Method::POST,
            "/api/arenas",
            Some(TOKEN),
            Some(unknown_model),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);

    let mut unknown_task = create_body("high");
    unknown_task["taskId"] = serde_json::json!("nope");
    let (status, _, _) = call(
        &env,
        request(Method::POST, "/api/arenas", Some(TOKEN), Some(unknown_task)),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    let mut bad_reasoning = create_body("high");
    bad_reasoning["models"] = serde_json::json!([
        {"providerId": "openai", "modelId": "gpt-5.5", "reasoning": "turbo"}
    ]);
    let (status, _, _) = call(
        &env,
        request(
            Method::POST,
            "/api/arenas",
            Some(TOKEN),
            Some(bad_reasoning),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);

    let mut zero_reps = create_body("high");
    zero_reps["repetitions"] = serde_json::json!(0);
    let (status, _, _) = call(
        &env,
        request(Method::POST, "/api/arenas", Some(TOKEN), Some(zero_reps)),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);

    let mut negative_budget = create_body("high");
    negative_budget["maxCostUsd"] = serde_json::json!(-1);
    let (status, _, _) = call(
        &env,
        request(
            Method::POST,
            "/api/arenas",
            Some(TOKEN),
            Some(negative_budget),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);

    let mut empty_name = create_body("high");
    empty_name["name"] = serde_json::json!("  ");
    let (status, _, _) = call(
        &env,
        request(Method::POST, "/api/arenas", Some(TOKEN), Some(empty_name)),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
}

#[tokio::test]
async fn create_is_idempotent_and_conflicts_on_body_changes() {
    let env = TestEnv::new();
    let body = create_body("high");
    let first = {
        let request = Request::builder()
            .method(Method::POST)
            .uri("/api/arenas")
            .header(header::AUTHORIZATION, format!("Bearer {TOKEN}"))
            .header(header::CONTENT_TYPE, "application/json")
            .header("idempotency-key", "arena-key-1")
            .body(Body::from(serde_json::to_vec(&body).unwrap()))
            .unwrap();
        let (status, _, bytes) = call(&env, request).await;
        assert_eq!(status, StatusCode::CREATED);
        json(&bytes)
    };
    let replay = {
        let request = Request::builder()
            .method(Method::POST)
            .uri("/api/arenas")
            .header(header::AUTHORIZATION, format!("Bearer {TOKEN}"))
            .header(header::CONTENT_TYPE, "application/json")
            .header("idempotency-key", "arena-key-1")
            .body(Body::from(serde_json::to_vec(&body).unwrap()))
            .unwrap();
        let (status, _, bytes) = call(&env, request).await;
        assert_eq!(status, StatusCode::OK);
        json(&bytes)
    };
    assert_eq!(first["arenaId"], replay["arenaId"]);
    assert_eq!(first["runIds"], replay["runIds"]);

    let mut changed = body;
    changed["name"] = serde_json::json!("different");
    let request = Request::builder()
        .method(Method::POST)
        .uri("/api/arenas")
        .header(header::AUTHORIZATION, format!("Bearer {TOKEN}"))
        .header(header::CONTENT_TYPE, "application/json")
        .header("idempotency-key", "arena-key-1")
        .body(Body::from(serde_json::to_vec(&changed).unwrap()))
        .unwrap();
    let (status, _, bytes) = call(&env, request).await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(json(&bytes)["error"]["code"], "conflict");
}

#[tokio::test]
async fn list_pagination_uses_an_opaque_cursor() {
    let env = TestEnv::new();
    for (id, created) in [
        (
            "00000000-0000-4000-8000-000000000001",
            "2026-12-01T12:00:00.000Z",
        ),
        (
            "00000000-0000-4000-8000-000000000002",
            "2026-12-02T12:00:00.000Z",
        ),
        (
            "00000000-0000-4000-8000-000000000003",
            "2026-12-03T12:00:00.000Z",
        ),
    ] {
        let mut arena = sample_arena(id, ArenaStatus::Queued);
        arena.created_at = created.into();
        env.repo.seed(arena, vec![]);
    }

    let (status, _, bytes) = call(
        &env,
        request(Method::GET, "/api/arenas?limit=2", Some(TOKEN), None),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let first = json(&bytes);
    assert_eq!(first["arenas"].as_array().unwrap().len(), 2);
    assert_eq!(
        first["arenas"][0]["id"],
        "00000000-0000-4000-8000-000000000003"
    );
    let next = first["next"].as_str().unwrap();
    let (status, _, bytes) = call(
        &env,
        request(
            Method::GET,
            &format!("/api/arenas?limit=2&cursor={next}"),
            Some(TOKEN),
            None,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let second = json(&bytes);
    assert_eq!(second["arenas"].as_array().unwrap().len(), 1);
    assert_eq!(
        second["arenas"][0]["id"],
        "00000000-0000-4000-8000-000000000001"
    );
    assert!(second["next"].is_null());

    let (status, _, bytes) = call(
        &env,
        request(
            Method::GET,
            "/api/arenas?limit=2&cursor=not-base64",
            Some(TOKEN),
            None,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(json(&bytes)["error"]["code"], "invalid_request");
}

#[tokio::test]
async fn pagination_does_not_emit_next_on_an_exactly_full_last_page() {
    let env = TestEnv::new();
    for (id, created) in [
        (
            "00000000-0000-4000-8000-000000000011",
            "2026-12-01T12:00:00.000Z",
        ),
        (
            "00000000-0000-4000-8000-000000000012",
            "2026-12-02T12:00:00.000Z",
        ),
    ] {
        let mut arena = sample_arena(id, ArenaStatus::Queued);
        arena.created_at = created.into();
        env.repo.seed(arena, vec![]);
    }
    let (status, _, bytes) = call(
        &env,
        request(Method::GET, "/api/arenas?limit=2", Some(TOKEN), None),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let body = json(&bytes);
    assert_eq!(body["arenas"].as_array().unwrap().len(), 2);
    assert!(body["next"].is_null());
}

#[tokio::test]
async fn mixed_known_and_unknown_finished_costs_do_not_produce_a_total() {
    let env = TestEnv::new();
    let mut known = sample_run(RUN_ID, ARENA_ID, RunStatus::Finished);
    known.agent_status = Some(AgentStatus::Completed);
    known.build_status = Some(BuildStatus::Success);
    known.cost_usd = Some(0.42);
    let mut unknown = sample_run(
        "6f1e2d3c-4b5a-6978-8796-a5b4c3d2e1f0",
        ARENA_ID,
        RunStatus::Finished,
    );
    unknown.agent_status = Some(AgentStatus::Completed);
    unknown.build_status = Some(BuildStatus::Success);
    unknown.cost_usd = None;
    env.repo.seed(
        sample_arena(ARENA_ID, ArenaStatus::Finished),
        vec![known, unknown],
    );
    let (status, _, bytes) = call(
        &env,
        request(
            Method::GET,
            &format!("/api/arenas/{ARENA_ID}"),
            Some(TOKEN),
            None,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let detail = json(&bytes);
    assert_eq!(detail["totals"]["finished"], 2);
    assert!(
        detail["totals"]["costUsd"].is_null(),
        "a partial sum must not be labelled as the arena total: {detail}"
    );
}

#[tokio::test]
async fn list_and_detail_follow_the_public_shape() {
    let env = TestEnv::new();
    let arena_id = Uuid::parse_str(ARENA_ID).unwrap();
    let mut finished = sample_run(RUN_ID, ARENA_ID, RunStatus::Finished);
    finished.agent_status = Some(AgentStatus::Completed);
    finished.build_status = Some(BuildStatus::Success);
    finished.preview_status = Some(PreviewStatus::Success);
    finished.preview_available = true;
    finished.agent_ms = Some(100);
    finished.install_ms = Some(20);
    finished.build_ms = Some(30);
    finished.screenshot_ms = Some(40);
    finished.cost_usd = Some(0.42);
    finished.tool_stats = Some(serde_json::json!([
        {"name":"write_file","calls":2,"ok":1,"failed":1,"durationMsTotal":10,"durationMsMax":5,"errors":[]}
    ]));
    let mut failed = sample_run(
        "1f1e2d3c-4b5a-6978-8796-a5b4c3d2e1f0",
        ARENA_ID,
        RunStatus::Failed,
    );
    failed.agent_status = Some(AgentStatus::Error);
    failed.build_status = Some(BuildStatus::NotRun);
    failed.error_kind = Some("worker_exit".into());
    let queued = sample_run(
        "2f1e2d3c-4b5a-6978-8796-a5b4c3d2e1f0",
        ARENA_ID,
        RunStatus::Queued,
    );
    env.repo.seed(
        sample_arena(ARENA_ID, ArenaStatus::Running),
        vec![finished, failed, queued],
    );
    assert!(env.repo.get_arena(arena_id).await.is_ok());

    let (status, _, bytes) = call(
        &env,
        request(Method::GET, "/api/arenas?limit=10", Some(TOKEN), None),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let list = json(&bytes);
    assert!(list["next"].is_null());
    assert_eq!(list["arenas"][0]["id"], ARENA_ID);
    assert_eq!(list["arenas"][0]["status"], "running");
    assert_eq!(list["arenas"][0]["totals"]["runs"], 3);
    assert_eq!(list["arenas"][0]["totals"]["finished"], 1);
    assert_eq!(list["arenas"][0]["totals"]["failed"], 1);
    assert_eq!(list["arenas"][0]["totals"]["costUsd"], 0.42);

    let (status, _, bytes) = call(
        &env,
        request(
            Method::GET,
            &format!("/api/arenas/{ARENA_ID}"),
            Some(TOKEN),
            None,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let detail = json(&bytes);
    assert_eq!(detail["task"]["id"], "website");
    assert_eq!(detail["task"]["version"], 1);
    assert_eq!(detail["task"]["promptSha256"], "a".repeat(64));
    assert_eq!(detail["runs"].as_array().unwrap().len(), 3);
    let row = detail["runs"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["id"] == RUN_ID)
        .unwrap();
    assert_eq!(row["agentStatus"], "completed");
    assert_eq!(row["buildStatus"], "success");
    assert_eq!(row["previewAvailable"], true);
    assert_eq!(row["durationMs"], 190);
    assert_eq!(row["costUsd"], 0.42);
    assert_eq!(row["toolCallsFailed"], 1);
}

#[tokio::test]
async fn run_detail_reads_the_public_result_and_never_exposes_private_paths() {
    let env = TestEnv::new();
    let mut run = sample_run(RUN_ID, ARENA_ID, RunStatus::Finished);
    run.agent_status = Some(AgentStatus::Completed);
    run.build_status = Some(BuildStatus::Success);
    run.agent_ms = Some(100);
    run.cost_usd = Some(0.42);
    env.repo
        .seed(sample_arena(ARENA_ID, ArenaStatus::Finished), vec![run]);
    let fixture =
        std::fs::read(PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/result.json"))
            .unwrap();
    let mut stored: ResultV2 = serde_json::from_slice(&fixture).unwrap();
    stored.errors.push("tool failed: /work/foo".into());
    let fixture = serde_json::to_vec(&stored).unwrap();
    env.state
        .stores
        .public
        .put(
            &format!("arena/{EXPORT_ID}/openai/gpt-5.5/result.json"),
            fixture,
            Some("application/json"),
        )
        .await
        .unwrap();

    let (status, _, bytes) = call(
        &env,
        request(
            Method::GET,
            &format!("/api/runs/{RUN_ID}"),
            Some(TOKEN),
            None,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let body = json(&bytes);
    assert_eq!(body["arenaId"], ARENA_ID);
    assert_eq!(body["eventsUrl"], format!("/api/arenas/{ARENA_ID}/events"));
    assert_eq!(body["sourceUrl"], format!("/api/runs/{RUN_ID}/source"));
    assert_eq!(body["manifestUrl"], format!("/api/runs/{RUN_ID}/manifest"));
    assert_eq!(
        body["buildLogUrl"],
        format!("/api/runs/{RUN_ID}/log?name=build")
    );
    assert_eq!(
        body["installLogUrl"],
        format!("/api/runs/{RUN_ID}/log?name=install")
    );
    assert!(body["result"].is_object());
    let text = String::from_utf8_lossy(&bytes);
    assert!(!text.contains("lmhub-arena-private"), "{text}");
    assert!(!text.contains("source.tar.gz"), "{text}");
    assert!(!text.contains("artifact-manifest.json"), "{text}");
    assert!(!text.contains("/work/"), "{text}");
    assert_eq!(body["result"]["errors"][0], "tool failed: [private]foo");

    let mut missing = sample_run(
        "3f1e2d3c-4b5a-6978-8796-a5b4c3d2e1f0",
        ARENA_ID,
        RunStatus::Queued,
    );
    missing.export_run_id = "website_2026-12-02T12-00-00-000Z".into();
    env.repo.seed(
        sample_arena(ARENA_ID, ArenaStatus::Running),
        vec![missing.clone()],
    );
    let (status, _, bytes) = call(
        &env,
        request(
            Method::GET,
            &format!("/api/runs/{}", missing.id),
            Some(TOKEN),
            None,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert!(json(&bytes)["result"].is_null());
}

#[tokio::test]
async fn manifest_endpoint_serves_the_private_document_and_rejects_bad_objects() {
    let env = TestEnv::new();
    let run = sample_run(RUN_ID, ARENA_ID, RunStatus::Finished);
    env.repo
        .seed(sample_arena(ARENA_ID, ArenaStatus::Finished), vec![run]);
    let manifest_key = format!("arena/{EXPORT_ID}/openai/gpt-5.5/artifact-manifest.json");
    let manifest = ArtifactManifest {
        run_id: EXPORT_ID.into(),
        model: "gpt-5.5".into(),
        generated_at: "2026-12-01T12:00:00.000Z".into(),
        entries: vec![ManifestEntry {
            path: "src/main.tsx".into(),
            size: 42,
            sha256: "b".repeat(64),
            produced_by_tool: Some("write_file".into()),
        }],
    };
    env.state
        .stores
        .private
        .put(
            &manifest_key,
            serde_json::to_vec(&manifest).unwrap(),
            Some("application/json"),
        )
        .await
        .unwrap();

    let uri = format!("/api/runs/{RUN_ID}/manifest");
    let (status, headers, bytes) = call(&env, request(Method::GET, &uri, Some(TOKEN), None)).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        headers.get(header::CONTENT_TYPE).unwrap(),
        "application/json"
    );
    assert_eq!(headers.get(header::CACHE_CONTROL).unwrap(), "no-store");
    let body = json(&bytes);
    assert_eq!(body["runId"], EXPORT_ID);
    assert_eq!(body["model"], "gpt-5.5");
    assert_eq!(body["entries"][0]["path"], "src/main.tsx");
    assert_eq!(body["entries"][0]["size"], 42);
    assert_eq!(body["entries"][0]["producedByTool"], "write_file");
    let text = String::from_utf8_lossy(&bytes);
    for leak in ["lmhub-arena-private", "arena/", "artifact-manifest.json"] {
        assert!(!text.contains(leak), "{leak} leaked: {text}");
    }

    // Auth is enforced before the private object is touched.
    let (status, headers, bytes) = call(&env, request(Method::GET, &uri, None, None)).await;
    assert_api_error(
        status,
        &headers,
        &bytes,
        StatusCode::UNAUTHORIZED,
        "unauthorized",
    );

    // Exactly the 2 MiB cap is readable; a valid document at the boundary must
    // still succeed (the cap is a read cap, not a post-parse trim).
    let mut boundary = ArtifactManifest {
        run_id: EXPORT_ID.into(),
        model: "gpt-5.5".into(),
        generated_at: String::new(),
        entries: Vec::new(),
    };
    let base_len = serde_json::to_vec(&boundary).unwrap().len();
    boundary.generated_at = "x".repeat(2 * 1024 * 1024 - base_len);
    let boundary_bytes = serde_json::to_vec(&boundary).unwrap();
    assert_eq!(boundary_bytes.len(), 2 * 1024 * 1024);
    env.state
        .stores
        .private
        .put(&manifest_key, boundary_bytes, Some("application/json"))
        .await
        .unwrap();
    let (status, _, bytes) = call(&env, request(Method::GET, &uri, Some(TOKEN), None)).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(json(&bytes)["runId"], EXPORT_ID);

    // Invalid documents are a client error, not a 500 or a partial body.
    env.state
        .stores
        .private
        .put(&manifest_key, b"{not json".to_vec(), None)
        .await
        .unwrap();
    let (status, headers, bytes) = call(&env, request(Method::GET, &uri, Some(TOKEN), None)).await;
    assert_api_error(
        status,
        &headers,
        &bytes,
        StatusCode::UNPROCESSABLE_ENTITY,
        "invalid_request",
    );

    // One byte over the read cap is rejected before parsing.
    env.state
        .stores
        .private
        .put(&manifest_key, vec![b'{'; 2 * 1024 * 1024 + 1], None)
        .await
        .unwrap();
    let (status, headers, bytes) = call(&env, request(Method::GET, &uri, Some(TOKEN), None)).await;
    assert_api_error(
        status,
        &headers,
        &bytes,
        StatusCode::PAYLOAD_TOO_LARGE,
        "payload_too_large",
    );

    // Missing object and missing run are both 404 with the standard envelope.
    env.state
        .stores
        .private
        .delete(&manifest_key)
        .await
        .unwrap();
    let (status, headers, bytes) = call(&env, request(Method::GET, &uri, Some(TOKEN), None)).await;
    assert_api_error(status, &headers, &bytes, StatusCode::NOT_FOUND, "not_found");

    let (status, headers, bytes) = call(
        &env,
        request(
            Method::GET,
            "/api/runs/00000000-0000-4000-8000-000000000000/manifest",
            Some(TOKEN),
            None,
        ),
    )
    .await;
    assert_api_error(status, &headers, &bytes, StatusCode::NOT_FOUND, "not_found");
}

#[tokio::test]
async fn log_endpoint_serves_only_allowlisted_private_logs_and_enforces_caps() {
    let env = TestEnv::new();
    let run = sample_run(RUN_ID, ARENA_ID, RunStatus::Finished);
    env.repo
        .seed(sample_arena(ARENA_ID, ArenaStatus::Finished), vec![run]);
    let base = format!("arena/{EXPORT_ID}/openai/gpt-5.5");
    let build_key = format!("{base}/build.log");
    let install_key = format!("{base}/install.log");
    env.state
        .stores
        .private
        .put(&build_key, b"build ok\n".to_vec(), Some("text/plain"))
        .await
        .unwrap();
    env.state
        .stores
        .private
        .put(&install_key, b"install ok\n".to_vec(), Some("text/plain"))
        .await
        .unwrap();

    for (name, expected) in [("build", "build ok\n"), ("install", "install ok\n")] {
        let uri = format!("/api/runs/{RUN_ID}/log?name={name}");
        let (status, headers, bytes) =
            call(&env, request(Method::GET, &uri, Some(TOKEN), None)).await;
        assert_eq!(status, StatusCode::OK, "{name}");
        assert_eq!(
            headers.get(header::CONTENT_TYPE).unwrap(),
            "text/plain; charset=utf-8"
        );
        assert_eq!(headers.get(header::CACHE_CONTROL).unwrap(), "no-store");
        assert_eq!(std::str::from_utf8(&bytes).unwrap(), expected);
        assert!(!String::from_utf8_lossy(&bytes).contains("arena/"));
    }

    // Only the two exact names are accepted; caller input never becomes a path.
    for name in [
        "..%2Fetc%2Fpasswd",
        "%2E%2E%2Fsecret",
        "events",
        "build.log",
        "build%2Elog",
        "",
    ] {
        let uri = format!("/api/runs/{RUN_ID}/log?name={name}");
        let (status, headers, bytes) =
            call(&env, request(Method::GET, &uri, Some(TOKEN), None)).await;
        assert_api_error(
            status,
            &headers,
            &bytes,
            StatusCode::UNPROCESSABLE_ENTITY,
            "invalid_request",
        );
    }

    let (status, headers, bytes) = call(
        &env,
        request(
            Method::GET,
            &format!("/api/runs/{RUN_ID}/log"),
            Some(TOKEN),
            None,
        ),
    )
    .await;
    assert_api_error(
        status,
        &headers,
        &bytes,
        StatusCode::UNPROCESSABLE_ENTITY,
        "invalid_request",
    );

    let (status, headers, bytes) = call(
        &env,
        request(
            Method::GET,
            &format!("/api/runs/{RUN_ID}/log?name=build"),
            None,
            None,
        ),
    )
    .await;
    assert_api_error(
        status,
        &headers,
        &bytes,
        StatusCode::UNAUTHORIZED,
        "unauthorized",
    );

    // A run that exists but has no private log object is a 404.
    let mut absent = sample_run(
        "6f1e2d3c-4b5a-6978-8796-a5b4c3d2e1f0",
        ARENA_ID,
        RunStatus::Finished,
    );
    absent.export_run_id = "website_2026-12-04T12-00-00-000Z".into();
    env.repo.seed(
        sample_arena(ARENA_ID, ArenaStatus::Finished),
        vec![absent.clone()],
    );
    let (status, headers, bytes) = call(
        &env,
        request(
            Method::GET,
            &format!("/api/runs/{}/log?name=build", absent.id),
            Some(TOKEN),
            None,
        ),
    )
    .await;
    assert_api_error(status, &headers, &bytes, StatusCode::NOT_FOUND, "not_found");

    // Exactly the producer's 5 MiB cap is readable; one byte over is 413.
    env.state
        .stores
        .private
        .put(&build_key, vec![b'x'; LOG_MAX_BYTES as usize], None)
        .await
        .unwrap();
    let uri = format!("/api/runs/{RUN_ID}/log?name=build");
    let (status, _, bytes) = call(&env, request(Method::GET, &uri, Some(TOKEN), None)).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(bytes.len(), LOG_MAX_BYTES as usize);

    env.state
        .stores
        .private
        .put(&build_key, vec![b'x'; LOG_MAX_BYTES as usize + 1], None)
        .await
        .unwrap();
    let (status, headers, bytes) = call(&env, request(Method::GET, &uri, Some(TOKEN), None)).await;
    assert_api_error(
        status,
        &headers,
        &bytes,
        StatusCode::PAYLOAD_TOO_LARGE,
        "payload_too_large",
    );
}

#[tokio::test]
async fn cancel_and_retry_follow_the_lifecycle() {
    let env = TestEnv::new();
    let response = create_arena(&env, create_body("high")).await;
    let arena_id = response["arenaId"].as_str().unwrap().to_string();

    let (status, _, bytes) = call(
        &env,
        request(
            Method::POST,
            &format!("/api/arenas/{arena_id}/cancel"),
            Some(TOKEN),
            None,
        ),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::OK,
        "{}",
        String::from_utf8_lossy(&bytes)
    );
    assert_eq!(json(&bytes)["status"], "cancelled");

    let (status, _, bytes) = call(
        &env,
        request(
            Method::POST,
            &format!("/api/arenas/{arena_id}/retry"),
            Some(TOKEN),
            None,
        ),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::OK,
        "{}",
        String::from_utf8_lossy(&bytes)
    );
    let retried = json(&bytes);
    assert_eq!(retried["runIds"].as_array().unwrap().len(), 4);
    let arena = env
        .repo
        .get_arena(Uuid::parse_str(&arena_id).unwrap())
        .await
        .unwrap();
    assert_eq!(arena.status, ArenaStatus::Running);
    let runs = env
        .repo
        .runs_for_arena(Uuid::parse_str(&arena_id).unwrap())
        .await
        .unwrap();
    assert!(runs
        .iter()
        .any(|run| run.attempt == 2 && run.status == RunStatus::Queued));

    let (status, _, bytes) = call(
        &env,
        request(
            Method::POST,
            &format!("/api/arenas/{arena_id}/retry"),
            Some(TOKEN),
            None,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(json(&bytes)["error"]["code"], "conflict");

    let (status, _, _) = call(
        &env,
        request(
            Method::POST,
            "/api/arenas/00000000-0000-4000-8000-000000000000/cancel",
            Some(TOKEN),
            None,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    // A running run is cancelled too, not only a queued one.
    let running_arena = Uuid::new_v4().to_string();
    let running_run = Uuid::new_v4().to_string();
    env.repo.seed(
        sample_arena(&running_arena, ArenaStatus::Running),
        vec![sample_run(&running_run, &running_arena, RunStatus::Running)],
    );
    let (status, _, bytes) = call(
        &env,
        request(
            Method::POST,
            &format!("/api/arenas/{running_arena}/cancel"),
            Some(TOKEN),
            None,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(json(&bytes)["status"], "cancelled");
    let cancelled = env
        .repo
        .get_run(Uuid::parse_str(&running_run).unwrap())
        .await
        .unwrap();
    assert_eq!(cancelled.status, RunStatus::Cancelled);
    assert_eq!(cancelled.agent_status, Some(AgentStatus::Cancelled));
}

#[tokio::test]
async fn cancel_signals_active_runs_but_never_terminal_ones() {
    let canceller = Arc::new(RecordingCanceller::default());
    let env = TestEnv::with_canceller(canceller.clone());
    let arena_id = Uuid::new_v4().to_string();
    let running = Uuid::new_v4().to_string();
    let queued = Uuid::new_v4().to_string();
    let finished = Uuid::new_v4().to_string();
    let failed = Uuid::new_v4().to_string();
    env.repo.seed(
        sample_arena(&arena_id, ArenaStatus::Running),
        vec![
            sample_run(&running, &arena_id, RunStatus::Running),
            sample_run(&queued, &arena_id, RunStatus::Queued),
            sample_run(&finished, &arena_id, RunStatus::Finished),
            sample_run(&failed, &arena_id, RunStatus::Failed),
        ],
    );

    let (status, _, bytes) = call(
        &env,
        request(
            Method::POST,
            &format!("/api/arenas/{arena_id}/cancel"),
            Some(TOKEN),
            None,
        ),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::OK,
        "{}",
        String::from_utf8_lossy(&bytes)
    );
    assert_eq!(json(&bytes)["status"], "cancelled");

    let calls = canceller.calls.lock().unwrap().clone();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].0, Uuid::parse_str(&arena_id).unwrap());
    let cancelled: std::collections::HashSet<&str> =
        calls[0].1.iter().map(String::as_str).collect();
    assert!(cancelled.contains(running.as_str()));
    assert!(cancelled.contains(queued.as_str()));
    assert!(!cancelled.contains(finished.as_str()));
    assert!(!cancelled.contains(failed.as_str()));

    // The DB state remains authoritative after the side effects.
    let arena = env
        .repo
        .get_arena(Uuid::parse_str(&arena_id).unwrap())
        .await
        .unwrap();
    assert_eq!(arena.status, ArenaStatus::Cancelled);
    assert_eq!(
        env.repo
            .get_run(Uuid::parse_str(&running).unwrap())
            .await
            .unwrap()
            .status,
        RunStatus::Cancelled
    );
    assert_eq!(
        env.repo
            .get_run(Uuid::parse_str(&finished).unwrap())
            .await
            .unwrap()
            .status,
        RunStatus::Finished
    );
}

#[tokio::test]
async fn cancel_reports_a_failed_side_effect_without_rolling_back_the_database() {
    let canceller = Arc::new(RecordingCanceller {
        calls: Mutex::new(Vec::new()),
        fail: true,
    });
    let env = TestEnv::with_canceller(canceller);
    let arena_id = Uuid::new_v4().to_string();
    let running = Uuid::new_v4().to_string();
    env.repo.seed(
        sample_arena(&arena_id, ArenaStatus::Running),
        vec![sample_run(&running, &arena_id, RunStatus::Running)],
    );
    let (status, _, bytes) = call(
        &env,
        request(
            Method::POST,
            &format!("/api/arenas/{arena_id}/cancel"),
            Some(TOKEN),
            None,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(json(&bytes)["error"]["code"], "docker_unavailable");
    let run = env
        .repo
        .get_run(Uuid::parse_str(&running).unwrap())
        .await
        .unwrap();
    assert_eq!(run.status, RunStatus::Cancelled);
}

#[tokio::test]
async fn repeated_cancel_retries_container_side_effects_after_a_failure() {
    let canceller = Arc::new(FailOnceCanceller::default());
    let env = TestEnv::with_canceller(canceller.clone());
    let arena_id = Uuid::new_v4().to_string();
    let running = Uuid::new_v4().to_string();
    let mut run = sample_run(&running, &arena_id, RunStatus::Running);
    run.container_id = Some("container-id".into());
    run.volume_name = Some("volume-name".into());
    env.repo
        .seed(sample_arena(&arena_id, ArenaStatus::Running), vec![run]);

    let (status, _, _) = call(
        &env,
        request(
            Method::POST,
            &format!("/api/arenas/{arena_id}/cancel"),
            Some(TOKEN),
            None,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(
        env.repo
            .get_run(Uuid::parse_str(&running).unwrap())
            .await
            .unwrap()
            .status,
        RunStatus::Cancelled
    );

    // The arena is already cancelled, but the container may still be alive.
    // A repeated cancel must retry the side effect instead of returning 409.
    let (status, _, bytes) = call(
        &env,
        request(
            Method::POST,
            &format!("/api/arenas/{arena_id}/cancel"),
            Some(TOKEN),
            None,
        ),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::OK,
        "{}",
        String::from_utf8_lossy(&bytes)
    );
    let calls = canceller.calls.lock().unwrap().clone();
    assert_eq!(calls.len(), 2);
    assert_eq!(calls[1].1, vec![running]);

    // A third cancel is still idempotent: the run keeps its container
    // reference, so the canceller is asked again and Docker treats a missing
    // container as already stopped.
    let (status, _, _) = call(
        &env,
        request(
            Method::POST,
            &format!("/api/arenas/{arena_id}/cancel"),
            Some(TOKEN),
            None,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
}

#[tokio::test]
async fn sse_sends_retry_events_and_heartbeats() {
    let env = TestEnv::with_socket();
    let response = create_arena(&env, create_body("high")).await;
    let arena_id = response["arenaId"].as_str().unwrap().to_string();

    let sse_request = request(
        Method::GET,
        &format!("/api/arenas/{arena_id}/events"),
        Some(TOKEN),
        None,
    );
    let response = env.router.clone().oneshot(sse_request).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        response.headers().get(header::CONTENT_TYPE).unwrap(),
        "text/event-stream"
    );
    assert_eq!(response.headers().get("x-accel-buffering").unwrap(), "no");
    let mut body = response.into_body();

    let first = tokio::time::timeout(Duration::from_secs(1), body.frame())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    let first = String::from_utf8_lossy(&first.into_data().unwrap()).into_owned();
    assert!(first.contains("retry: 3000"), "{first}");

    // Idle connections get a keep-alive comment every `sse_heartbeat`.
    let heartbeat = tokio::time::timeout(Duration::from_secs(1), body.frame())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    let heartbeat = String::from_utf8_lossy(&heartbeat.into_data().unwrap()).into_owned();
    assert!(heartbeat.contains("keep-alive"), "{heartbeat}");

    // Events for another arena must not leak into this stream.
    env.hub.publish(ApiEvent::ArenaUpdated {
        arena_id: "00000000-0000-4000-8000-000000000000".into(),
        status: ArenaStatus::Queued,
        totals: SseTotals {
            runs: 9,
            finished: 9,
        },
    });
    env.hub.publish(ApiEvent::ArenaUpdated {
        arena_id: arena_id.clone(),
        status: ArenaStatus::Running,
        totals: SseTotals {
            runs: 4,
            finished: 0,
        },
    });
    let mut collected = String::new();
    for _ in 0..20 {
        let frame = match tokio::time::timeout(Duration::from_secs(1), body.frame()).await {
            Ok(Some(Ok(frame))) => frame,
            _ => break,
        };
        if let Ok(data) = frame.into_data() {
            collected.push_str(&String::from_utf8_lossy(&data));
        }
        if collected.contains("arena.updated") {
            break;
        }
    }
    assert!(collected.contains("event: arena.updated"), "{collected}");
    assert!(
        collected.contains(&format!("\"arenaId\":\"{arena_id}\"")),
        "{collected}"
    );
    assert!(!collected.contains("00000000-0000-4000-8000-000000000000"));

    // Events without an arena id cannot be routed safely; they must be
    // dropped instead of being broadcast to every arena stream.
    env.hub.publish(ApiEvent::RunLog {
        run_id: "orphan-run".into(),
        line: "must not be delivered".into(),
        arena_id: None,
    });
    env.hub.publish(ApiEvent::RunFinished {
        run_id: "orphan-run".into(),
        status: RunStatus::Finished,
        arena_id: None,
    });
    env.hub.publish(ApiEvent::RunFinished {
        run_id: "own-run".into(),
        status: RunStatus::Finished,
        arena_id: Some(arena_id.clone()),
    });
    let mut after_orphans = String::new();
    for _ in 0..20 {
        let frame = match tokio::time::timeout(Duration::from_secs(1), body.frame()).await {
            Ok(Some(Ok(frame))) => frame,
            _ => break,
        };
        if let Ok(data) = frame.into_data() {
            after_orphans.push_str(&String::from_utf8_lossy(&data));
        }
        if after_orphans.contains("event: run.finished") {
            break;
        }
    }
    assert!(
        after_orphans.contains("event: run.finished"),
        "{after_orphans}"
    );
    assert!(
        !after_orphans.contains("event: run.log"),
        "an event without an arena id leaked into the stream: {after_orphans}"
    );
    assert!(!after_orphans.contains("must not be delivered"));

    // A reconnect is a fresh subscription: it receives the retry directive and
    // later events without relying on state from the first connection.
    drop(body);
    let reconnect = request(
        Method::GET,
        &format!("/api/arenas/{arena_id}/events"),
        Some(TOKEN),
        None,
    );
    let response = env.router.clone().oneshot(reconnect).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let mut body = response.into_body();
    let retry = tokio::time::timeout(Duration::from_secs(1), body.frame())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert!(String::from_utf8_lossy(&retry.into_data().unwrap()).contains("retry: 3000"));
    env.hub.publish(ApiEvent::ArenaUpdated {
        arena_id: arena_id.clone(),
        status: ArenaStatus::Finished,
        totals: SseTotals {
            runs: 4,
            finished: 4,
        },
    });
    let mut reconnected = String::new();
    for _ in 0..20 {
        let frame = match tokio::time::timeout(Duration::from_secs(1), body.frame()).await {
            Ok(Some(Ok(frame))) => frame,
            _ => break,
        };
        if let Ok(data) = frame.into_data() {
            reconnected.push_str(&String::from_utf8_lossy(&data));
        }
        if reconnected.contains("\"status\":\"finished\"") {
            break;
        }
    }
    assert!(reconnected.contains("arena.updated"), "{reconnected}");
}

#[tokio::test]
async fn source_download_and_file_viewer_reject_traversal() {
    let env = TestEnv::new();
    let run = sample_run(RUN_ID, ARENA_ID, RunStatus::Finished);
    env.repo
        .seed(sample_arena(ARENA_ID, ArenaStatus::Finished), vec![run]);
    let archive = tar_gz(&[
        ("package.json", br#"{"name":"website"}"#),
        (
            "src/main.tsx",
            b"export default function Page() { return null; }\n",
        ),
    ]);
    env.state
        .stores
        .private
        .put(
            &format!("arena/{EXPORT_ID}/openai/gpt-5.5/source.tar.gz"),
            archive.clone(),
            Some("application/gzip"),
        )
        .await
        .unwrap();

    let (status, headers, bytes) = call(
        &env,
        request(
            Method::GET,
            &format!("/api/runs/{RUN_ID}/source"),
            Some(TOKEN),
            None,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        headers.get(header::CONTENT_TYPE).unwrap(),
        "application/gzip"
    );
    assert_eq!(headers.get(header::CACHE_CONTROL).unwrap(), "no-store");
    assert_eq!(bytes.as_ref(), archive.as_slice());

    let (status, _, bytes) = call(
        &env,
        request(
            Method::GET,
            &format!("/api/runs/{RUN_ID}/file?path=src%2Fmain.tsx"),
            Some(TOKEN),
            None,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let file = json(&bytes);
    assert_eq!(file["path"], "src/main.tsx");
    assert!(file["content"].as_str().unwrap().contains("export default"));

    for path in [
        "..%2Fetc%2Fpasswd",
        "%2Fetc%2Fpasswd",
        "src%2F..%2F..%2Fsecret",
    ] {
        let (status, _, _) = call(
            &env,
            request(
                Method::GET,
                &format!("/api/runs/{RUN_ID}/file?path={path}"),
                Some(TOKEN),
                None,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{path}");
    }

    let (status, _, _) = call(
        &env,
        request(
            Method::GET,
            &format!("/api/runs/{RUN_ID}/file?path=missing.txt"),
            Some(TOKEN),
            None,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    let mut absent = sample_run(
        "5f1e2d3c-4b5a-6978-8796-a5b4c3d2e1f0",
        ARENA_ID,
        RunStatus::Finished,
    );
    absent.export_run_id = "website_2026-12-03T12-00-00-000Z".into();
    env.repo.seed(
        sample_arena(ARENA_ID, ArenaStatus::Finished),
        vec![absent.clone()],
    );
    let (status, _, bytes) = call(
        &env,
        request(
            Method::GET,
            &format!("/api/runs/{}/source", absent.id),
            Some(TOKEN),
            None,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(json(&bytes)["error"]["code"], "not_found");

    let mut unsafe_run = sample_run(
        "4f1e2d3c-4b5a-6978-8796-a5b4c3d2e1f0",
        ARENA_ID,
        RunStatus::Finished,
    );
    unsafe_run.provider_id = "../escape".into();
    env.repo.seed(
        sample_arena(ARENA_ID, ArenaStatus::Finished),
        vec![unsafe_run.clone()],
    );
    let (status, _, _) = call(
        &env,
        request(
            Method::GET,
            &format!("/api/runs/{}/source", unsafe_run.id),
            Some(TOKEN),
            None,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);

    let (status, _, _) = call(
        &env,
        request(
            Method::GET,
            "/api/runs/00000000-0000-4000-8000-000000000000/source",
            Some(TOKEN),
            None,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn source_and_file_enforce_the_configured_and_file_caps() {
    let config = ArenaConfig {
        source_max_bytes: 64,
        ..ArenaConfig::default()
    };
    let env = TestEnv::with_config(config, ArenaStores::in_memory(), false);
    let run = sample_run(RUN_ID, ARENA_ID, RunStatus::Finished);
    env.repo
        .seed(sample_arena(ARENA_ID, ArenaStatus::Finished), vec![run]);
    let source_data = vec![b'x'; 200];
    let oversized_source = tar_gz(&[("package.json", &source_data)]);
    assert!(oversized_source.len() as u64 > 64);
    env.state
        .stores
        .private
        .put(
            &format!("arena/{EXPORT_ID}/openai/gpt-5.5/source.tar.gz"),
            oversized_source,
            Some("application/gzip"),
        )
        .await
        .unwrap();
    for uri in [
        format!("/api/runs/{RUN_ID}/source"),
        format!("/api/runs/{RUN_ID}/file?path=package.json"),
    ] {
        let (status, _, bytes) = call(&env, request(Method::GET, &uri, Some(TOKEN), None)).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{uri}");
        assert_eq!(json(&bytes)["error"]["code"], "invalid_request");
    }

    // The archive may be within SOURCE_MAX_BYTES while one text file exceeds
    // the viewer's per-file cap; that must also be a 422, not a partial read.
    let env = TestEnv::new();
    let run = sample_run(RUN_ID, ARENA_ID, RunStatus::Finished);
    env.repo
        .seed(sample_arena(ARENA_ID, ArenaStatus::Finished), vec![run]);
    let big = vec![b'a'; 2 * 1024 * 1024 + 1];
    let archive = tar_gz(&[("big.txt", &big)]);
    env.state
        .stores
        .private
        .put(
            &format!("arena/{EXPORT_ID}/openai/gpt-5.5/source.tar.gz"),
            archive,
            Some("application/gzip"),
        )
        .await
        .unwrap();
    let (status, _, bytes) = call(
        &env,
        request(
            Method::GET,
            &format!("/api/runs/{RUN_ID}/file?path=big.txt"),
            Some(TOKEN),
            None,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(json(&bytes)["error"]["code"], "invalid_request");
}

#[tokio::test]
async fn catalog_tasks_and_fallbacks_are_reachable_only_with_auth() {
    let env = TestEnv::new();
    for (method, uri) in [
        (Method::GET, "/api/catalog"),
        (Method::GET, "/api/tasks"),
        (Method::GET, "/api/arenas"),
    ] {
        let (status, _, bytes) = call(&env, request(method, uri, None, None)).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "{uri}");
        assert_eq!(json(&bytes)["error"]["code"], "unauthorized");
    }

    let (status, _, bytes) = call(
        &env,
        request(Method::GET, "/api/catalog", Some(TOKEN), None),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let catalog = json(&bytes);
    assert_eq!(catalog["providers"].as_array().unwrap().len(), 2);
    let openai = catalog["providers"]
        .as_array()
        .unwrap()
        .iter()
        .find(|provider| provider["id"] == "openai")
        .unwrap();
    assert_eq!(openai["models"][0]["id"], "gpt-5.5");

    let (status, _, bytes) =
        call(&env, request(Method::GET, "/api/tasks", Some(TOKEN), None)).await;
    assert_eq!(status, StatusCode::OK);
    let tasks = json(&bytes);
    let website = tasks
        .as_array()
        .unwrap()
        .iter()
        .find(|task| task["id"] == "website")
        .unwrap();
    assert_eq!(website["version"], 1);
    assert_eq!(website["promptSha256"].as_str().unwrap().len(), 64);
    assert!(website["dependencies"]["next"].is_string());

    let (status, _, bytes) = call(
        &env,
        request(Method::GET, "/api/not-a-route", Some(TOKEN), None),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(json(&bytes)["error"]["code"], "not_found");

    let (status, _, bytes) = call(
        &env,
        request(Method::DELETE, "/api/arenas", Some(TOKEN), None),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(json(&bytes)["error"]["code"], "not_found");

    let (status, _, _) = call(
        &env,
        request(Method::GET, "/api/arenas/not-a-uuid", Some(TOKEN), None),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);

    let (status, headers, bytes) = call(
        &env,
        request(Method::GET, "/api/arenas/%FF", Some(TOKEN), None),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let request_id = headers.get("x-request-id").unwrap().to_str().unwrap();
    assert_eq!(json(&bytes)["error"]["code"], "invalid_request");
    assert_eq!(json(&bytes)["error"]["requestId"], request_id);
}

#[tokio::test]
async fn create_rejects_non_json_and_oversized_bodies() {
    let env = TestEnv::new();
    let (status, _, bytes) = call(
        &env,
        raw_request(
            Method::POST,
            "/api/arenas",
            Some(TOKEN),
            Some("text/plain"),
            br#"{"name":"x"}"#.to_vec(),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(json(&bytes)["error"]["code"], "invalid_request");

    let mut oversized = vec![b' '; 2 * 1024 * 1024 + 1];
    oversized[0] = b'{';
    oversized[1] = b'}';
    let (status, _, _) = call(
        &env,
        raw_request(
            Method::POST,
            "/api/arenas",
            Some(TOKEN),
            Some("application/json"),
            oversized,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn reindex_endpoint_rebuilds_the_public_index() {
    let env = TestEnv::new();
    let (status, _, bytes) = call(
        &env,
        request(Method::POST, "/api/reindex", Some(TOKEN), None),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::OK,
        "{}",
        String::from_utf8_lossy(&bytes)
    );
    let report = json(&bytes);
    assert_eq!(report["resultCount"], 0);
    assert!(env
        .state
        .stores
        .public
        .get("arena/index.json")
        .await
        .unwrap()
        .is_some());
    assert!(env
        .state
        .stores
        .public
        .get("arena/stats.json")
        .await
        .unwrap()
        .is_some());
}

#[derive(Clone, Default)]
struct LogBuffer(Arc<std::sync::Mutex<Vec<u8>>>);

impl std::io::Write for LogBuffer {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for LogBuffer {
    type Writer = LogBuffer;

    fn make_writer(&'a self) -> Self::Writer {
        self.clone()
    }
}

static GLOBAL_LOGS: std::sync::OnceLock<LogBuffer> = std::sync::OnceLock::new();

fn install_global_logs() -> &'static LogBuffer {
    GLOBAL_LOGS.get_or_init(|| {
        let buffer = LogBuffer::default();
        let subscriber = tracing_subscriber::fmt()
            .with_ansi(false)
            .with_writer(buffer.clone())
            .finish();
        // A global subscriber is installed once per test binary; thread-local
        // subscribers raced with parallel tests that execute the same
        // callsites without a subscriber.
        let _ = tracing::subscriber::set_global_default(subscriber);
        buffer
    })
}

#[tokio::test]
async fn api_logs_include_the_request_id_but_never_the_token() {
    let buffer = install_global_logs();
    buffer.0.lock().unwrap().clear();

    let env = TestEnv::new();
    let request = Request::builder()
        .method(Method::GET)
        .uri("/api/catalog")
        .header(header::AUTHORIZATION, format!("Bearer {TOKEN}"))
        .header("x-request-id", "req-log-1")
        .body(Body::empty())
        .unwrap();
    let (status, _, _) = call(&env, request).await;
    assert_eq!(status, StatusCode::OK);
    let logs = String::from_utf8_lossy(&buffer.0.lock().unwrap()).into_owned();
    assert!(logs.contains("req-log-1"), "{logs}");
    assert!(logs.contains("arena api request"), "{logs}");
    assert!(!logs.contains(TOKEN), "{logs}");
}

#[tokio::test]
async fn cli_client_maps_api_errors_and_never_prints_the_token() {
    let env = TestEnv::new();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let app = env.router.clone();
    let server = tokio::spawn(async move { axum::serve(listener, app).await });
    let client = ArenaClient::new(&format!("http://{addr}"), SecretString::new(TOKEN)).unwrap();

    let error = client.arena("not-a-uuid").await.unwrap_err();
    match error {
        ClientError::Api { status, code, .. } => {
            assert_eq!(status, 400);
            assert_eq!(code, "invalid_request");
        }
        other => panic!("expected API error, got {other:?}"),
    }
    let text = client.arena("not-a-uuid").await.unwrap_err().to_string();
    assert!(!text.contains(TOKEN), "{text}");

    let wrong = ArenaClient::new(
        &format!("http://{addr}"),
        SecretString::new("wrong-token-value"),
    )
    .unwrap();
    match wrong.arena("00000000-0000-4000-8000-000000000000").await {
        Err(ClientError::Api { status, code, .. }) => {
            assert_eq!(status, 401);
            assert_eq!(code, "unauthorized");
        }
        other => panic!("expected unauthorized, got {other:?}"),
    }
    server.abort();
}

struct FailingStore;

#[async_trait::async_trait]
impl ArenaStore for FailingStore {
    async fn put(
        &self,
        _key: &str,
        _bytes: Vec<u8>,
        _content_type: Option<&str>,
    ) -> Result<(), StoreError> {
        Err(StoreError::Backend {
            operation: "put_object",
            key: "test".into(),
            message: "offline".into(),
        })
    }

    async fn get(&self, _key: &str) -> Result<Option<Vec<u8>>, StoreError> {
        Err(StoreError::Backend {
            operation: "get_object",
            key: "test".into(),
            message: "offline".into(),
        })
    }

    async fn get_bounded(
        &self,
        _key: &str,
        _max_bytes: usize,
    ) -> Result<Option<Vec<u8>>, StoreError> {
        Err(StoreError::Backend {
            operation: "get_bounded",
            key: "test".into(),
            message: "offline".into(),
        })
    }

    async fn delete(&self, _key: &str) -> Result<(), StoreError> {
        Err(StoreError::Backend {
            operation: "delete_object",
            key: "test".into(),
            message: "offline".into(),
        })
    }

    async fn list_prefix(&self, _prefix: &str) -> Result<Vec<String>, StoreError> {
        Err(StoreError::Backend {
            operation: "list_objects_v2",
            key: "test".into(),
            message: "offline".into(),
        })
    }
}
