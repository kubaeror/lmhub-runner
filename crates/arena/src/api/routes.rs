//! HTTP handlers and wire contracts for the admin API.
//!
//! Response shapes follow the plan exactly. The only additive fields are on
//! `GET /api/runs/{id}` (`arenaId`, `eventsUrl`, `sourceUrl`, `manifestUrl`,
//! `buildLogUrl`, `installLogUrl`) and the individual run row fields the plan
//! requires. Unknown cost and unknown duration stay `null`; the API never
//! fabricates `0` for missing data.

use super::catalog::ResolvedModel;
use super::events::{ApiEvent, SseTotals};
use super::{
    finish, json, map_db_error, map_publish_error, map_store_error, now_ts, query_param, read_json,
    read_optional_json, ApiError, ApiId, ApiState, RequestId,
};
use crate::db::{ArenaCursor, NewArena, NewRun, MAX_LIST_LIMIT, MAX_MODELS, MAX_REPETITIONS};
use crate::export::{ArtifactManifest, DEFAULT_LOG_MAX_BYTES};
use crate::s3::{run_object_key, validate_key};
use crate::tasks::{load_task, TaskError};
use crate::types::{
    clamp_reasoning, scenario_from_run_id, AgentStatus, Arena, ArenaStatus, BuildStatus, ResultV2,
    Run, RunStatus, ToolStat,
};
use axum::extract::State;
use axum::http::{header, HeaderMap, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Extension;
use rust_decimal::prelude::FromPrimitive;
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};
use std::io::Read as _;
use std::path::Path as FsPath;
use std::time::Duration;
use time::OffsetDateTime;
use uuid::Uuid;

/// Fail-safe cap on the number of runs one create request may enqueue.
pub const MAX_RUNS_PER_ARENA: usize = 10_000;

const DEFAULT_REPETITIONS: u32 = 1;
const DEFAULT_REASONING: &str = "high";
const MAX_NAME_BYTES: usize = 200;
const MAX_MODEL_FIELD_BYTES: usize = 200;
const MAX_SOURCE_FILE_BYTES: u64 = 2 * 1024 * 1024;
const MAX_SOURCE_ENTRIES_SCANNED: usize = 50_000;
/// Cap for the private `artifact-manifest.json` read by the admin SPA.
const MAX_MANIFEST_BYTES: u64 = 2 * 1024 * 1024;
/// Only these private logs are exposed; the name is never used as a path.
const LOG_NAMES: &[&str] = &["build", "install"];

// ---------------------------------------------------------------------------
// Wire contracts
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct Totals {
    pub runs: u64,
    pub finished: u64,
    pub failed: u64,
    /// Sum of the finished runs' known costs. `null` when no run has a known
    /// cost **or** when any finished run's cost is unknown; never a partial
    /// sum and never a fabricated zero.
    pub cost_usd: Option<f64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ArenaTaskRef {
    pub id: String,
    pub version: u32,
    pub prompt_sha256: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ArenaSummary {
    pub id: String,
    pub name: String,
    pub status: ArenaStatus,
    pub created_at: String,
    pub totals: Totals,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ArenaList {
    pub arenas: Vec<ArenaSummary>,
    pub next: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RunRow {
    pub id: String,
    pub provider_id: String,
    pub model_id: String,
    pub reasoning: String,
    pub repetition: u32,
    pub attempt: u32,
    pub status: RunStatus,
    pub agent_status: Option<AgentStatus>,
    pub build_status: Option<BuildStatus>,
    pub preview_available: bool,
    /// Agent/build/screenshot wall time, queue excluded. `null` until known.
    pub duration_ms: Option<u64>,
    pub cost_usd: Option<f64>,
    /// Aggregated failed tool calls. `null` when the run has no tool stats.
    pub tool_calls_failed: Option<u64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ArenaDetail {
    pub id: String,
    pub name: String,
    pub task: ArenaTaskRef,
    pub status: ArenaStatus,
    pub created_at: String,
    pub totals: Totals,
    pub runs: Vec<RunRow>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RunDetail {
    pub arena_id: String,
    #[serde(flatten)]
    pub run: RunRow,
    /// Public `result.json` once exported; `null` before publication.
    pub result: Option<ResultV2>,
    pub events_url: String,
    pub source_url: String,
    /// Private manifest endpoint; absent only when a run cannot be addressed.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub manifest_url: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub build_log_url: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub install_log_url: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CreateArenaResponse {
    pub arena_id: String,
    pub run_ids: Vec<String>,
    pub request_id: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CreateArenaRequest {
    pub name: String,
    pub task_id: String,
    pub models: Vec<CreateArenaModel>,
    #[serde(default = "default_repetitions")]
    pub repetitions: u32,
    #[serde(default)]
    pub max_cost_usd: Option<f64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CreateArenaModel {
    pub provider_id: String,
    pub model_id: String,
    #[serde(default = "default_reasoning")]
    pub reasoning: String,
}

fn default_repetitions() -> u32 {
    DEFAULT_REPETITIONS
}

fn default_reasoning() -> String {
    DEFAULT_REASONING.to_string()
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TaskSummary {
    pub id: String,
    pub version: u32,
    pub prompt_sha256: String,
    pub dependencies: BTreeMap<String, String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CancelArenaResponse {
    pub arena_id: String,
    pub status: ArenaStatus,
    pub request_id: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RetryArenaResponse {
    pub arena_id: String,
    pub run_ids: Vec<String>,
    pub request_id: String,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ReindexRequest {
    #[serde(default)]
    pub force: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ReindexResponse {
    pub request_id: String,
    pub generated_at: String,
    pub result_count: usize,
    pub skipped: Vec<String>,
    pub index_runs: usize,
    pub stats_models: usize,
    pub index_key: String,
    pub stats_key: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SourceFileResponse {
    pub path: String,
    pub size_bytes: u64,
    pub content: String,
}

// ---------------------------------------------------------------------------
// Handlers
// ---------------------------------------------------------------------------

/// `GET /api/health`
pub async fn health(
    State(state): State<ApiState>,
    Extension(_rid): Extension<RequestId>,
) -> Response {
    let (database, queue_depth, public_store, private_store, preview_store) = tokio::join!(
        state.repo.ping(),
        state.repo.queue_depth(),
        state.stores.public.health(),
        state.stores.private.health(),
        state.stores.preview.health(),
    );
    let llm_socket = llm_socket_ok(&state.config.llm_socket).await;
    let disk = state.disk.usage();
    let disk_ok = disk
        .as_ref()
        .map(|usage| !usage.is_over(state.disk_warn_percent))
        .unwrap_or(false);
    if let Ok(usage) = &disk {
        if usage.is_over(state.disk_warn_percent) {
            tracing::warn!(
                used_percent = usage.used_percent(),
                warn_percent = state.disk_warn_percent,
                total_bytes = usage.total_bytes,
                available_bytes = usage.available_bytes,
                "arena host disk is above its warning threshold"
            );
        }
    }
    let healthy = database.is_ok()
        && queue_depth.is_ok()
        && public_store.is_ok()
        && private_store.is_ok()
        && preview_store.is_ok()
        && llm_socket
        && disk_ok;
    let status = if healthy { "ok" } else { "unhealthy" };
    let disk_check = match &disk {
        Ok(usage) => serde_json::json!({
            "ok": disk_ok,
            "usedPercent": usage.used_percent(),
            "totalBytes": usage.total_bytes,
            "availableBytes": usage.available_bytes,
            "warnPercent": state.disk_warn_percent,
        }),
        Err(error) => serde_json::json!({
            "ok": false,
            "warnPercent": state.disk_warn_percent,
            "error": error,
        }),
    };
    let body = serde_json::json!({
        "status": status,
        "startedAt": crate::db::format_timestamp(state.started_at)
            .unwrap_or_else(|_| now_ts()),
        "uptimeMs": (OffsetDateTime::now_utc() - state.started_at)
            .whole_milliseconds()
            .max(0),
        "queueDepth": queue_depth.ok(),
        "checks": {
            "database": { "ok": database.is_ok() },
            "publicStore": { "ok": public_store.is_ok() },
            "privateStore": { "ok": private_store.is_ok() },
            "previewStore": { "ok": preview_store.is_ok() },
            "llmSocket": { "ok": llm_socket },
            "disk": disk_check,
        }
    });
    let code = if healthy {
        StatusCode::OK
    } else {
        StatusCode::SERVICE_UNAVAILABLE
    };
    json(code, body)
}

#[cfg(unix)]
async fn llm_socket_ok(path: &FsPath) -> bool {
    use std::os::unix::fs::FileTypeExt as _;
    match std::fs::metadata(path) {
        Ok(metadata) if metadata.file_type().is_socket() => {}
        _ => return false,
    }
    matches!(
        tokio::time::timeout(
            Duration::from_millis(500),
            tokio::net::UnixStream::connect(path)
        )
        .await,
        Ok(Ok(_))
    )
}

#[cfg(not(unix))]
async fn llm_socket_ok(path: &FsPath) -> bool {
    std::fs::metadata(path).is_ok()
}

/// `GET /api/catalog`
pub async fn catalog(
    State(state): State<ApiState>,
    Extension(_rid): Extension<RequestId>,
) -> Response {
    let providers = state.catalog.providers();
    json(
        StatusCode::OK,
        serde_json::json!({ "providers": providers }),
    )
}

/// `GET /api/tasks`
pub async fn tasks(
    State(state): State<ApiState>,
    Extension(rid): Extension<RequestId>,
) -> Response {
    match list_tasks(&state.tasks_dir, &rid) {
        Ok(tasks) => json(StatusCode::OK, tasks),
        Err(error) => error.response(&rid),
    }
}

/// `GET /api/arenas`
pub async fn list_arenas(
    State(state): State<ApiState>,
    Extension(rid): Extension<RequestId>,
    request: axum::extract::Request,
) -> Response {
    let result = list_arenas_inner(&state, request).await;
    finish(&rid, result)
}

async fn list_arenas_inner(
    state: &ApiState,
    request: axum::extract::Request,
) -> Result<Response, ApiError> {
    let uri = request.uri().clone();
    let limit = match query_param(&uri, "limit")? {
        None => 20i64,
        Some(raw) => raw
            .parse::<i64>()
            .map_err(|_| ApiError::invalid_request("limit must be an integer"))?,
    };
    if !(1..=MAX_LIST_LIMIT).contains(&limit) {
        return Err(ApiError::invalid_request(format!(
            "limit must be between 1 and {MAX_LIST_LIMIT}"
        )));
    }
    let cursor = query_param(&uri, "cursor")?
        .map(|raw| decode_cursor(&raw))
        .transpose()?;
    let arenas = state
        .repo
        .list_arenas(limit, cursor)
        .await
        .map_err(map_db_error)?;
    // Probe one row past the page instead of guessing from a full page. This
    // keeps `next` null on an exactly-full last page without a repository
    // lookahead API.
    let next = match arenas.last() {
        Some(last) if arenas.len() as i64 == limit => {
            let encoded = encode_cursor(last);
            let probe = decode_cursor(&encoded)?;
            let more = !state
                .repo
                .list_arenas(1, Some(probe))
                .await
                .map_err(map_db_error)?
                .is_empty();
            more.then_some(encoded)
        }
        _ => None,
    };
    let mut summaries = Vec::with_capacity(arenas.len());
    for arena in &arenas {
        let runs = state
            .repo
            .runs_for_arena(arena_id(arena)?)
            .await
            .map_err(map_db_error)?;
        summaries.push(ArenaSummary {
            id: arena.id.clone(),
            name: arena.name.clone(),
            status: arena.status,
            created_at: arena.created_at.clone(),
            totals: totals(&runs),
        });
    }
    Ok(json(
        StatusCode::OK,
        ArenaList {
            arenas: summaries,
            next,
        },
    ))
}

/// `POST /api/arenas`
pub async fn create_arena(
    State(state): State<ApiState>,
    Extension(rid): Extension<RequestId>,
    request: axum::extract::Request,
) -> Response {
    let result = create_arena_inner(&state, &rid, request).await;
    finish(&rid, result)
}

async fn create_arena_inner(
    state: &ApiState,
    rid: &RequestId,
    request: axum::extract::Request,
) -> Result<Response, ApiError> {
    let idempotency_key = idempotency_key(request.headers())?;
    let body: CreateArenaRequest = read_json(request, "POST /api/arenas").await?;
    let prepared = prepare_create(state, body)?;
    let outcome = state
        .repo
        .create_arena(prepared.new_arena, idempotency_key.as_deref())
        .await
        .map_err(super::map_create_db_error)?;
    let runs = outcome.runs().to_vec();
    let run_ids: Vec<String> = runs.iter().map(|run| run.id.clone()).collect();
    let finished = runs
        .iter()
        .filter(|run| run.status == RunStatus::Finished)
        .count() as u64;
    let status = if outcome.was_replayed() {
        StatusCode::OK
    } else {
        StatusCode::CREATED
    };
    state.events.publish(ApiEvent::ArenaUpdated {
        arena_id: outcome.arena().id.clone(),
        status: outcome.arena().status,
        totals: SseTotals {
            runs: runs.len() as u64,
            finished,
        },
    });
    if outcome.was_replayed() {
        tracing::info!(
            request_id = %rid.0,
            arena_id = %outcome.arena().id,
            runs = runs.len(),
            "arena create replayed"
        );
    } else {
        tracing::info!(
            request_id = %rid.0,
            arena_id = %outcome.arena().id,
            runs = runs.len(),
            "arena created"
        );
    }
    Ok(json(
        status,
        CreateArenaResponse {
            arena_id: outcome.arena().id.clone(),
            run_ids,
            request_id: rid.0.clone(),
        },
    ))
}

struct PreparedCreate {
    new_arena: NewArena,
}

fn prepare_create(state: &ApiState, body: CreateArenaRequest) -> Result<PreparedCreate, ApiError> {
    let task = load_task(&state.tasks_dir, &body.task_id).map_err(|error| match error {
        TaskError::Read { source, .. } if source.kind() == std::io::ErrorKind::NotFound => {
            ApiError::not_found(format!("task {:?} not found", body.task_id))
        }
        TaskError::InvalidTaskId(_) => {
            ApiError::validation(format!("invalid task id {:?}", body.task_id))
        }
        other => ApiError::internal(other.to_string()),
    })?;

    validate_text("arena name", &body.name, MAX_NAME_BYTES)?;
    if body.repetitions == 0 || body.repetitions > MAX_REPETITIONS {
        return Err(ApiError::validation(format!(
            "repetitions must be between 1 and {MAX_REPETITIONS}"
        )));
    }
    if body.models.is_empty() {
        return Err(ApiError::validation("at least one model is required"));
    }
    if body.models.len() > MAX_MODELS {
        return Err(ApiError::validation(format!(
            "at most {MAX_MODELS} models are allowed"
        )));
    }
    let planned = (body.models.len() as u64).saturating_mul(u64::from(body.repetitions));
    if planned > MAX_RUNS_PER_ARENA as u64 {
        return Err(ApiError::validation(format!(
            "models × repetitions must not exceed {MAX_RUNS_PER_ARENA} runs"
        )));
    }
    let max_cost_usd = match body.max_cost_usd {
        None => None,
        Some(value) if !value.is_finite() || value < 0.0 => {
            return Err(ApiError::validation(
                "maxCostUsd must be a finite non-negative number",
            ))
        }
        Some(value) => Some(Decimal::from_f64(value).ok_or_else(|| {
            ApiError::validation("maxCostUsd is outside the representable range")
        })?),
    };

    let mut new_runs = Vec::with_capacity(body.models.len());
    let mut model_config = Vec::with_capacity(body.models.len());
    let mut tuples = BTreeSet::new();
    for model in &body.models {
        validate_text("providerId", &model.provider_id, MAX_MODEL_FIELD_BYTES)?;
        validate_text("modelId", &model.model_id, MAX_MODEL_FIELD_BYTES)?;
        validate_text("reasoning", &model.reasoning, MAX_MODEL_FIELD_BYTES)?;
        let parsed =
            lmhub_core::ReasoningLevel::parse_effort(&model.reasoning).ok_or_else(|| {
                ApiError::validation(format!("unknown reasoning level {:?}", model.reasoning))
            })?;
        let resolved = state
            .catalog
            .resolve(&model.provider_id, &model.model_id)
            .ok_or_else(|| {
                ApiError::validation(format!(
                    "unknown model {}/{}",
                    model.provider_id, model.model_id
                ))
            })?;
        let effective = clamp_reasoning(parsed.as_str(), resolved.reasoning_levels.as_deref());
        if !tuples.insert((
            model.provider_id.clone(),
            model.model_id.clone(),
            effective.clone(),
        )) {
            return Err(ApiError::validation(format!(
                "duplicate model {}/{} with reasoning {effective}",
                model.provider_id, model.model_id
            )));
        }
        let max_output_tokens = max_output_tokens(&resolved);
        model_config.push(model_config_json(
            &model.provider_id,
            &model.model_id,
            &effective,
            &resolved,
            max_output_tokens,
        ));
        new_runs.push(NewRun {
            provider_id: model.provider_id.clone(),
            model_id: model.model_id.clone(),
            reasoning: effective,
            reasoning_levels: resolved.reasoning_levels,
            max_output_tokens,
        });
    }

    let config = serde_json::json!({
        "repetitions": body.repetitions,
        "models": model_config,
    });
    Ok(PreparedCreate {
        new_arena: NewArena {
            name: body.name,
            task_id: task.spec.id.clone(),
            task_version: task.spec.version,
            task_prompt: task.prompt.clone(),
            prompt_sha256: task.prompt_sha256.clone(),
            catalog_version: state.catalog.version(),
            config,
            models: new_runs,
            repetitions: body.repetitions,
            max_cost_usd,
        },
    })
}

fn model_config_json(
    provider_id: &str,
    model_id: &str,
    reasoning: &str,
    resolved: &ResolvedModel,
    max_output_tokens: u32,
) -> Value {
    serde_json::json!({
        "providerId": provider_id,
        "modelId": model_id,
        "reasoning": reasoning,
        "reasoningLevels": resolved.reasoning_levels,
        "maxOutputTokens": max_output_tokens,
        "pricing": resolved.pricing,
    })
}

fn max_output_tokens(resolved: &ResolvedModel) -> u32 {
    let cap = resolved
        .model
        .max_output
        .filter(|value| *value > 0)
        .map(|value| value.min(u64::from(crate::llm_proxy::MAX_REQUEST_TOKENS)))
        .unwrap_or(u64::from(crate::db::DEFAULT_MAX_OUTPUT_TOKENS));
    u32::try_from(cap)
        .ok()
        .filter(|value| *value > 0)
        .unwrap_or(crate::db::DEFAULT_MAX_OUTPUT_TOKENS)
}

/// `GET /api/arenas/{id}`
pub async fn get_arena(
    State(state): State<ApiState>,
    Extension(rid): Extension<RequestId>,
    ApiId(id): ApiId,
) -> Response {
    finish(&rid, get_arena_inner(&state, &id).await)
}

async fn get_arena_inner(state: &ApiState, id: &str) -> Result<Response, ApiError> {
    let arena_id = parse_uuid(id, "arena id")?;
    let arena = state.repo.get_arena(arena_id).await.map_err(map_db_error)?;
    let runs = state
        .repo
        .runs_for_arena(arena_id)
        .await
        .map_err(map_db_error)?;
    Ok(json(
        StatusCode::OK,
        ArenaDetail {
            id: arena.id,
            name: arena.name,
            task: ArenaTaskRef {
                id: arena.task_id,
                version: arena.task_version,
                prompt_sha256: arena.prompt_sha256,
            },
            status: arena.status,
            created_at: arena.created_at,
            totals: totals(&runs),
            runs: runs.iter().map(run_row).collect(),
        },
    ))
}

/// `POST /api/arenas/{id}/cancel`
pub async fn cancel_arena(
    State(state): State<ApiState>,
    Extension(rid): Extension<RequestId>,
    ApiId(id): ApiId,
) -> Response {
    finish(&rid, cancel_arena_inner(&state, &id, &rid).await)
}

async fn cancel_arena_inner(
    state: &ApiState,
    id: &str,
    rid: &RequestId,
) -> Result<Response, ApiError> {
    let arena_id = parse_uuid(id, "arena id")?;
    // Capture which runs need side effects before the DB transition hides
    // their active state. Terminal runs are deliberately excluded, except for
    // an already-cancelled arena: a previous cancel may have recorded the DB
    // cancellation and then failed to stop the container. Retrying must re-run
    // those idempotent side effects instead of returning an already-cancelled
    // transition error.
    let before = state
        .repo
        .runs_for_arena(arena_id)
        .await
        .map_err(map_db_error)?;
    let arena_before = state.repo.get_arena(arena_id).await.map_err(map_db_error)?;
    let retrying_cancelled_arena = arena_before.status == ArenaStatus::Cancelled;
    let active_run_ids: Vec<String> = before
        .iter()
        .filter(|run| {
            matches!(
                run.status,
                RunStatus::Queued | RunStatus::Starting | RunStatus::Running
            ) || (retrying_cancelled_arena
                && run.status == RunStatus::Cancelled
                && (run.container_id.is_some() || run.volume_name.is_some()))
        })
        .map(|run| run.id.clone())
        .collect();
    let arena = if retrying_cancelled_arena {
        arena_before
    } else {
        state
            .repo
            .cancel_arena(arena_id)
            .await
            .map_err(map_db_error)?
    };
    let cancellation = state.canceller.cancel_runs(arena_id, &active_run_ids).await;
    let runs = state
        .repo
        .runs_for_arena(arena_id)
        .await
        .map_err(map_db_error)?;
    let counts = totals(&runs);
    state.events.publish(ApiEvent::ArenaUpdated {
        arena_id: arena.id.clone(),
        status: arena.status,
        totals: SseTotals {
            runs: counts.runs,
            finished: counts.finished,
        },
    });
    for run in runs.iter().filter(|run| run.status == RunStatus::Cancelled) {
        state.events.publish(ApiEvent::RunFinished {
            run_id: run.id.clone(),
            status: RunStatus::Cancelled,
            arena_id: Some(arena.id.clone()),
        });
    }
    if let Err(error) = cancellation {
        tracing::error!(
            request_id = %rid.0,
            %arena_id,
            error = %lmhub_core::redact::scrub(&error),
            "arena cancelled in the database but container/proxy cancellation failed"
        );
        return Err(ApiError::docker_unavailable(
            "arena was cancelled but an active run could not be stopped; retry cancel",
        ));
    }
    tracing::info!(
        request_id = %rid.0,
        %arena_id,
        active_runs = active_run_ids.len(),
        "arena cancelled and active runs stopped"
    );
    Ok(json(
        StatusCode::OK,
        CancelArenaResponse {
            arena_id: arena.id,
            status: arena.status,
            request_id: rid.0.clone(),
        },
    ))
}

/// `POST /api/arenas/{id}/retry`
pub async fn retry_arena(
    State(state): State<ApiState>,
    Extension(rid): Extension<RequestId>,
    ApiId(id): ApiId,
) -> Response {
    finish(&rid, retry_arena_inner(&state, &id, &rid).await)
}

async fn retry_arena_inner(
    state: &ApiState,
    id: &str,
    rid: &RequestId,
) -> Result<Response, ApiError> {
    let arena_id = parse_uuid(id, "arena id")?;
    let arena = state.repo.get_arena(arena_id).await.map_err(map_db_error)?;
    let runs = state
        .repo
        .runs_for_arena(arena_id)
        .await
        .map_err(map_db_error)?;
    // Only the latest attempt for each tuple can be retried; older attempts
    // stay as history and must not create a second new attempt.
    let mut latest: BTreeMap<(String, String, String, u32), &Run> = BTreeMap::new();
    for run in &runs {
        latest.insert(
            (
                run.provider_id.clone(),
                run.model_id.clone(),
                run.reasoning.clone(),
                run.repetition,
            ),
            run,
        );
    }
    let candidates: Vec<&Run> = latest
        .values()
        .copied()
        .filter(|run| matches!(run.status, RunStatus::Failed | RunStatus::Cancelled))
        .collect();
    if candidates.is_empty() {
        return Err(ApiError::conflict(
            "arena has no failed or cancelled runs to retry",
        ));
    }
    let mut run_ids = Vec::with_capacity(candidates.len());
    for run in candidates {
        let run_id = parse_uuid(&run.id, "run id")?;
        let retried = state.repo.retry_run(run_id).await.map_err(map_db_error)?;
        state.events.publish(ApiEvent::RunUpdated {
            run_id: retried.id.clone(),
            arena_id: arena.id.clone(),
            status: retried.status,
            agent_status: retried.agent_status,
            build_status: retried.build_status,
            preview_available: retried.preview_available,
        });
        run_ids.push(retried.id);
    }
    let runs = state
        .repo
        .runs_for_arena(arena_id)
        .await
        .map_err(map_db_error)?;
    let counts = totals(&runs);
    state.events.publish(ApiEvent::ArenaUpdated {
        arena_id: arena.id.clone(),
        status: ArenaStatus::Running,
        totals: SseTotals {
            runs: counts.runs,
            finished: counts.finished,
        },
    });
    tracing::info!(request_id = %rid.0, %arena_id, retried = run_ids.len(), "arena retried");
    Ok(json(
        StatusCode::OK,
        RetryArenaResponse {
            arena_id: arena.id,
            run_ids,
            request_id: rid.0.clone(),
        },
    ))
}

/// `GET /api/arenas/{id}/events` (SSE)
pub async fn arena_events(
    State(state): State<ApiState>,
    Extension(rid): Extension<RequestId>,
    ApiId(id): ApiId,
) -> Response {
    match parse_uuid(&id, "arena id") {
        Ok(arena_id) => match state.repo.get_arena(arena_id).await {
            Ok(_) => super::events::arena_event_stream(
                &state.events,
                arena_id.to_string(),
                state.sse_heartbeat,
                rid.0.clone(),
            ),
            Err(error) => map_db_error(error).response(&rid),
        },
        Err(error) => error.response(&rid),
    }
}

/// `GET /api/runs/{id}`
pub async fn get_run(
    State(state): State<ApiState>,
    Extension(rid): Extension<RequestId>,
    ApiId(id): ApiId,
) -> Response {
    finish(&rid, get_run_inner(&state, &id, &rid).await)
}

async fn get_run_inner(state: &ApiState, id: &str, rid: &RequestId) -> Result<Response, ApiError> {
    let run_id = parse_uuid(id, "run id")?;
    let run = state.repo.get_run(run_id).await.map_err(map_db_error)?;
    let dir = artifact_dir(&run)?;
    if run.export_run_id.is_empty() {
        return Err(ApiError::internal("run has no export id"));
    }
    let key = run_object_key(&run.export_run_id, &dir, "result.json");
    let bytes = state
        .stores
        .public
        .get(&key)
        .await
        .map_err(map_store_error)?;
    let result = match bytes {
        Some(bytes) => match serde_json::from_slice::<ResultV2>(&bytes) {
            Ok(mut result) => {
                // Historical objects may predate publication-time scrubbing.
                crate::publish::scrub_public_result(&mut result);
                if crate::publish::result_is_publicly_safe(&result) {
                    Some(result)
                } else {
                    tracing::warn!(
                        request_id = %rid.0,
                        %run_id,
                        "public result.json contains a private marker; returning null"
                    );
                    None
                }
            }
            Err(error) => {
                tracing::warn!(
                    request_id = %rid.0,
                    %run_id,
                    %error,
                    "public result.json is not a valid ResultV2; returning null"
                );
                None
            }
        },
        None => None,
    };
    Ok(json(
        StatusCode::OK,
        RunDetail {
            arena_id: run.arena_id.clone(),
            events_url: format!("/api/arenas/{}/events", run.arena_id),
            source_url: format!("/api/runs/{}/source", run.id),
            manifest_url: Some(format!("/api/runs/{}/manifest", run.id)),
            build_log_url: Some(format!("/api/runs/{}/log?name=build", run.id)),
            install_log_url: Some(format!("/api/runs/{}/log?name=install", run.id)),
            run: run_row(&run),
            result,
        },
    ))
}

/// `GET /api/runs/{id}/manifest`
///
/// Returns the private `artifact-manifest.json` as parsed JSON. The raw object
/// is capped before parsing so a corrupt/oversized document cannot exhaust
/// memory; only document fields (never the bucket key) reach the caller.
pub async fn run_manifest(
    State(state): State<ApiState>,
    Extension(rid): Extension<RequestId>,
    ApiId(id): ApiId,
) -> Response {
    finish(&rid, run_manifest_inner(&state, &id).await)
}

async fn run_manifest_inner(state: &ApiState, id: &str) -> Result<Response, ApiError> {
    let run_id = parse_uuid(id, "run id")?;
    let run = state.repo.get_run(run_id).await.map_err(map_db_error)?;
    let dir = artifact_dir(&run)?;
    let key = run_object_key(&run.export_run_id, &dir, "artifact-manifest.json");
    let bytes = state
        .stores
        .private
        .get(&key)
        .await
        .map_err(map_store_error)?
        .ok_or_else(|| ApiError::not_found("artifact manifest not found for this run"))?;
    if bytes.len() as u64 > MAX_MANIFEST_BYTES {
        return Err(ApiError::payload_too_large(format!(
            "artifact manifest exceeds {MAX_MANIFEST_BYTES} bytes"
        )));
    }
    let manifest: ArtifactManifest = serde_json::from_slice(&bytes)
        .map_err(|_| ApiError::validation("artifact manifest is not valid JSON"))?;
    let mut response = json(StatusCode::OK, manifest);
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    Ok(response)
}

/// `GET /api/runs/{id}/log?name=build|install`
///
/// The name is an exact allowlist key, never a caller-controlled path: only
/// `<name>.log` under the run's private artifact directory can be read. Logs
/// are text documents capped by the exporter's `DEFAULT_LOG_MAX_BYTES`.
pub async fn run_log(
    State(state): State<ApiState>,
    Extension(rid): Extension<RequestId>,
    ApiId(id): ApiId,
    request: axum::extract::Request,
) -> Response {
    finish(&rid, run_log_inner(&state, &id, request.uri()).await)
}

async fn run_log_inner(
    state: &ApiState,
    id: &str,
    uri: &axum::http::Uri,
) -> Result<Response, ApiError> {
    let name = query_param(uri, "name")?;
    let name = match name.as_deref() {
        Some(name) if LOG_NAMES.contains(&name) => name.to_string(),
        _ => return Err(ApiError::validation("name must be one of build, install")),
    };
    let run_id = parse_uuid(id, "run id")?;
    let run = state.repo.get_run(run_id).await.map_err(map_db_error)?;
    let dir = artifact_dir(&run)?;
    let key = run_object_key(&run.export_run_id, &dir, &format!("{name}.log"));
    let bytes = state
        .stores
        .private
        .get(&key)
        .await
        .map_err(map_store_error)?
        .ok_or_else(|| ApiError::not_found(format!("{name} log not found for this run")))?;
    if bytes.len() as u64 > DEFAULT_LOG_MAX_BYTES {
        return Err(ApiError::payload_too_large(format!(
            "{name} log exceeds {DEFAULT_LOG_MAX_BYTES} bytes"
        )));
    }
    let mut response = (
        StatusCode::OK,
        [(
            header::CONTENT_TYPE,
            HeaderValue::from_static("text/plain; charset=utf-8"),
        )],
        axum::body::Body::from(bytes),
    )
        .into_response();
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    Ok(response)
}

/// `GET /api/runs/{id}/source`
///
/// The object-store abstraction returns a complete object, so this handler is
/// buffered and bounded by `SOURCE_MAX_BYTES` (default 100 MiB). A future
/// streaming store API can replace it without changing the HTTP contract.
pub async fn run_source(
    State(state): State<ApiState>,
    Extension(rid): Extension<RequestId>,
    ApiId(id): ApiId,
) -> Response {
    finish(&rid, run_source_inner(&state, &id).await)
}

async fn run_source_inner(state: &ApiState, id: &str) -> Result<Response, ApiError> {
    let run_id = parse_uuid(id, "run id")?;
    let run = state.repo.get_run(run_id).await.map_err(map_db_error)?;
    let bytes = source_bytes(state, &run).await?;
    let filename = format!("{}.tar.gz", run.export_run_id);
    let disposition = HeaderValue::from_str(&format!("attachment; filename=\"{filename}\""))
        .map_err(|_| ApiError::internal("unsafe source filename"))?;
    let length = HeaderValue::from_str(&bytes.len().to_string())
        .map_err(|_| ApiError::internal("invalid source length"))?;
    let mut response = (
        StatusCode::OK,
        [(
            header::CONTENT_TYPE,
            HeaderValue::from_static("application/gzip"),
        )],
        axum::body::Body::from(bytes),
    )
        .into_response();
    response
        .headers_mut()
        .insert(header::CONTENT_DISPOSITION, disposition);
    response
        .headers_mut()
        .insert(header::CONTENT_LENGTH, length);
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    Ok(response)
}

/// `GET /api/runs/{id}/file?path=...`
///
/// The source archive is fetched whole (bounded by `SOURCE_MAX_BYTES`) and the
/// gzip/tar scan runs on a blocking pool so a large archive cannot stall the
/// async runtime. The requested file is capped separately at 2 MiB.
pub async fn run_file(
    State(state): State<ApiState>,
    Extension(rid): Extension<RequestId>,
    ApiId(id): ApiId,
    request: axum::extract::Request,
) -> Response {
    finish(&rid, run_file_inner(&state, &id, request).await)
}

async fn run_file_inner(
    state: &ApiState,
    id: &str,
    request: axum::extract::Request,
) -> Result<Response, ApiError> {
    let wanted = query_param(request.uri(), "path")?
        .ok_or_else(|| ApiError::invalid_request("path query parameter is required"))?;
    validate_source_path(&wanted)?;
    let run_id = parse_uuid(id, "run id")?;
    let run = state.repo.get_run(run_id).await.map_err(map_db_error)?;
    let bytes = source_bytes(state, &run).await?;
    let wanted_for_scan = wanted.clone();
    let content = tokio::task::spawn_blocking(move || read_source_entry(&bytes, &wanted_for_scan))
        .await
        .map_err(|error| ApiError::internal(format!("source scan task failed: {error}")))??
        .ok_or_else(|| ApiError::not_found(format!("{wanted:?} not found in source archive")))?;
    let size_bytes = content.len() as u64;
    let content = String::from_utf8(content)
        .map_err(|_| ApiError::validation("requested source file is not valid UTF-8 text"))?;
    let mut response = json(
        StatusCode::OK,
        SourceFileResponse {
            path: wanted,
            size_bytes,
            content,
        },
    );
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    Ok(response)
}

/// `POST /api/reindex` (admin extension used by `arena reindex`)
pub async fn reindex(
    State(state): State<ApiState>,
    Extension(rid): Extension<RequestId>,
    request: axum::extract::Request,
) -> Response {
    finish(&rid, reindex_inner(&state, &rid, request).await)
}

async fn reindex_inner(
    state: &ApiState,
    rid: &RequestId,
    request: axum::extract::Request,
) -> Result<Response, ApiError> {
    let body: ReindexRequest = read_optional_json(request).await?;
    let report = crate::publish::reindex_public_with_force(
        &state.stores,
        state.index_lock.as_ref(),
        body.force,
    )
    .await
    .map_err(map_publish_error)?;
    tracing::info!(
        request_id = %rid.0,
        results = report.result_count,
        index_runs = report.index_runs,
        "public index rebuilt"
    );
    Ok(json(
        StatusCode::OK,
        ReindexResponse {
            request_id: rid.0.clone(),
            generated_at: report.generated_at,
            result_count: report.result_count,
            skipped: report.skipped,
            index_runs: report.index_runs,
            stats_models: report.stats_models,
            index_key: report.index_key,
            stats_key: report.stats_key,
        },
    ))
}

/// Router fallback: every unknown `/api` path gets the error envelope.
pub async fn not_found(Extension(rid): Extension<RequestId>) -> Response {
    ApiError::not_found("endpoint not found").response(&rid)
}

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

/// Load every valid task for `GET /api/tasks`.
fn list_tasks(tasks_dir: &FsPath, rid: &RequestId) -> Result<Vec<TaskSummary>, ApiError> {
    let entries = std::fs::read_dir(tasks_dir).map_err(|error| {
        ApiError::internal(format!(
            "cannot read task directory {}: {error}",
            tasks_dir.display()
        ))
    })?;
    let mut tasks = Vec::new();
    for entry in entries {
        let entry = match entry {
            Ok(entry) => entry,
            Err(error) => {
                tracing::warn!(request_id = %rid.0, %error, "cannot read task directory entry");
                continue;
            }
        };
        let path = entry.path();
        if path.extension().and_then(|ext| ext.to_str()) != Some("toml") {
            continue;
        }
        let Some(id) = path.file_stem().and_then(|stem| stem.to_str()) else {
            tracing::warn!(request_id = %rid.0, path = %path.display(), "task file has no UTF-8 id");
            continue;
        };
        match load_task(tasks_dir, id) {
            Ok(task) => tasks.push(TaskSummary {
                id: task.spec.id,
                version: task.spec.version,
                prompt_sha256: task.prompt_sha256,
                dependencies: task.spec.dependencies,
            }),
            Err(error) => {
                tracing::warn!(
                    request_id = %rid.0,
                    path = %path.display(),
                    %error,
                    "skipping invalid task definition"
                );
            }
        }
    }
    tasks.sort_by(|a, b| a.id.cmp(&b.id));
    Ok(tasks)
}

fn run_row(run: &Run) -> RunRow {
    RunRow {
        id: run.id.clone(),
        provider_id: run.provider_id.clone(),
        model_id: run.model_id.clone(),
        reasoning: run.reasoning.clone(),
        repetition: run.repetition,
        attempt: run.attempt,
        status: run.status,
        agent_status: run.agent_status,
        build_status: run.build_status,
        preview_available: run.preview_available,
        duration_ms: duration_ms(run),
        cost_usd: run.cost_usd,
        tool_calls_failed: tool_calls_failed(run.tool_stats.as_ref()),
    }
}

fn duration_ms(run: &Run) -> Option<u64> {
    let agent_ms = run.agent_ms?;
    Some(
        agent_ms
            .saturating_add(run.install_ms.unwrap_or(0))
            .saturating_add(run.build_ms.unwrap_or(0))
            .saturating_add(run.screenshot_ms.unwrap_or(0)),
    )
}

fn tool_calls_failed(stats: Option<&Value>) -> Option<u64> {
    let value = stats?;
    let array = if value.is_array() {
        value
    } else {
        value.get("toolStats").or_else(|| value.get("tool_stats"))?
    };
    let stats: Vec<ToolStat> = serde_json::from_value(array.clone()).ok()?;
    Some(stats.iter().map(|stat| stat.failed).sum())
}

fn totals(runs: &[Run]) -> Totals {
    let finished = runs
        .iter()
        .filter(|run| run.status == RunStatus::Finished)
        .count() as u64;
    let failed = runs
        .iter()
        .filter(|run| run.status == RunStatus::Failed)
        .count() as u64;
    // A partial sum must never be labelled as the arena total. If any
    // finished run has an unknown cost (null), the total is unknown too; a
    // known zero-cost run still counts as a real zero, not an unknown.
    let mut cost_usd = 0.0;
    let mut any_known_cost = false;
    let mut incomplete = false;
    for run in runs {
        match run.cost_usd {
            Some(cost) => {
                any_known_cost = true;
                cost_usd += cost;
            }
            None if run.status == RunStatus::Finished => incomplete = true,
            None => {}
        }
    }
    let cost_usd = (any_known_cost && !incomplete).then_some(cost_usd);
    Totals {
        runs: runs.len() as u64,
        finished,
        failed,
        cost_usd,
    }
}

fn arena_id(arena: &Arena) -> Result<Uuid, ApiError> {
    parse_uuid(&arena.id, "arena id")
}

fn parse_uuid(value: &str, label: &str) -> Result<Uuid, ApiError> {
    Uuid::parse_str(value).map_err(|_| ApiError::invalid_request(format!("{label} must be a UUID")))
}

fn encode_cursor(arena: &Arena) -> String {
    use base64::Engine as _;
    let millis = OffsetDateTime::parse(
        &arena.created_at,
        &time::format_description::well_known::Rfc3339,
    )
    .map(|ts| ts.unix_timestamp_nanos() / 1_000_000)
    .unwrap_or(0);
    let raw = format!("{millis}-{}", arena.id);
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(raw)
}

fn decode_cursor(raw: &str) -> Result<ArenaCursor, ApiError> {
    use base64::Engine as _;
    let bytes = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(raw)
        .map_err(|_| ApiError::invalid_request("cursor is not valid base64"))?;
    let raw = String::from_utf8(bytes)
        .map_err(|_| ApiError::invalid_request("cursor is not valid UTF-8"))?;
    let (millis, id) = raw
        .split_once('-')
        .ok_or_else(|| ApiError::invalid_request("cursor is malformed"))?;
    let millis: i128 = millis
        .parse()
        .map_err(|_| ApiError::invalid_request("cursor timestamp is malformed"))?;
    let nanos = i64::try_from(millis)
        .ok()
        .and_then(|millis| millis.checked_mul(1_000_000))
        .ok_or_else(|| ApiError::invalid_request("cursor timestamp is out of range"))?;
    let created_at = OffsetDateTime::from_unix_timestamp_nanos(i128::from(nanos))
        .map_err(|_| ApiError::invalid_request("cursor timestamp is out of range"))?;
    let id =
        Uuid::parse_str(id).map_err(|_| ApiError::invalid_request("cursor id is malformed"))?;
    Ok(ArenaCursor { created_at, id })
}

fn idempotency_key(headers: &HeaderMap) -> Result<Option<String>, ApiError> {
    let Some(value) = headers.get("idempotency-key") else {
        return Ok(None);
    };
    let value = value
        .to_str()
        .map_err(|_| ApiError::invalid_request("Idempotency-Key must be ASCII"))?;
    if value.is_empty() || value.len() > 200 || !value.bytes().all(|byte| byte.is_ascii_graphic()) {
        return Err(ApiError::invalid_request(
            "Idempotency-Key must be 1-200 printable ASCII characters",
        ));
    }
    Ok(Some(value.to_string()))
}

fn validate_text(label: &str, value: &str, max_bytes: usize) -> Result<(), ApiError> {
    if value.trim().is_empty() {
        return Err(ApiError::validation(format!("{label} must not be empty")));
    }
    if value.len() > max_bytes {
        return Err(ApiError::validation(format!(
            "{label} must not exceed {max_bytes} bytes"
        )));
    }
    if value.chars().any(char::is_control) {
        return Err(ApiError::validation(format!(
            "{label} must not contain control characters"
        )));
    }
    Ok(())
}

/// Validate the raw `provider/model` artifact directory. Model ids may contain
/// `/` (some catalogs use `org/model`), so each segment is checked instead of
/// rejecting slashes outright. The object store applies its own final guard.
fn artifact_dir(run: &Run) -> Result<String, ApiError> {
    let scenario = scenario_from_run_id(&run.export_run_id)
        .ok_or_else(|| ApiError::invalid_request("run has an unsafe export id"))?;
    if scenario.is_empty()
        || !scenario
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    {
        return Err(ApiError::invalid_request("run has an unsafe export id"));
    }
    safe_segments("providerId", &run.provider_id)?;
    safe_segments("modelId", &run.model_id)?;
    let dir = format!("{}/{}", run.provider_id, run.model_id);
    validate_key(&format!(
        "arena/{}/{}/source.tar.gz",
        run.export_run_id, dir
    ))
    .map_err(|_| ApiError::invalid_request("run has an unsafe artifact path"))?;
    Ok(dir)
}

fn safe_segments(label: &str, value: &str) -> Result<(), ApiError> {
    if value.is_empty()
        || value.contains('\\')
        || value.chars().any(char::is_control)
        || value
            .split('/')
            .any(|segment| segment.is_empty() || segment == "." || segment == "..")
    {
        return Err(ApiError::invalid_request(format!(
            "{label} is not a safe artifact path"
        )));
    }
    Ok(())
}

async fn source_bytes(state: &ApiState, run: &Run) -> Result<Vec<u8>, ApiError> {
    let dir = artifact_dir(run)?;
    let key = run_object_key(&run.export_run_id, &dir, "source.tar.gz");
    let bytes = state
        .stores
        .private
        .get(&key)
        .await
        .map_err(map_store_error)?
        .ok_or_else(|| ApiError::not_found("source archive not found for this run"))?;
    // The store trait returns a whole object, so this endpoint is bounded by
    // the exporter's SOURCE_MAX_BYTES cap (default 100 MiB). A future streaming
    // store API can replace this buffering without changing the contract.
    let cap = state.config.source_max_bytes;
    if bytes.len() as u64 > cap {
        return Err(ApiError::validation(format!(
            "source archive exceeds the configured SOURCE_MAX_BYTES cap of {cap} bytes"
        )));
    }
    Ok(bytes)
}

/// Validate a viewer-provided relative file path. The same rule is applied to
/// tar entry names before comparison, so an archive containing `..` can never
/// turn a safe request into a traversal.
fn validate_source_path(path: &str) -> Result<(), ApiError> {
    if path.is_empty()
        || path.len() > 1024
        || path.starts_with('/')
        || path.contains('\\')
        || path.chars().any(char::is_control)
        || path
            .split('/')
            .any(|segment| segment.is_empty() || segment == "." || segment == "..")
    {
        return Err(ApiError::invalid_request(
            "path must be a safe relative file path without `.` or `..` segments",
        ));
    }
    Ok(())
}

fn read_source_entry(archive: &[u8], wanted: &str) -> Result<Option<Vec<u8>>, ApiError> {
    let decoder = flate2::read::GzDecoder::new(archive);
    let mut tar = tar::Archive::new(decoder);
    let entries = tar
        .entries()
        .map_err(|error| ApiError::invalid_request(format!("invalid source archive: {error}")))?;
    for (index, entry) in entries.enumerate() {
        if index >= MAX_SOURCE_ENTRIES_SCANNED {
            return Err(ApiError::validation(
                "source archive has too many entries to search",
            ));
        }
        let entry = entry.map_err(|error| {
            ApiError::invalid_request(format!("invalid source archive entry: {error}"))
        })?;
        let path = match entry.path() {
            Ok(path) => path.to_string_lossy().into_owned(),
            Err(_) => continue,
        };
        if validate_source_path(&path).is_err() || path != wanted {
            continue;
        }
        if !entry.header().entry_type().is_file() {
            return Err(ApiError::validation("requested path is not a regular file"));
        }
        let mut content = Vec::new();
        entry
            .take(MAX_SOURCE_FILE_BYTES + 1)
            .read_to_end(&mut content)
            .map_err(|error| {
                ApiError::invalid_request(format!("cannot read source archive entry: {error}"))
            })?;
        if content.len() as u64 > MAX_SOURCE_FILE_BYTES {
            return Err(ApiError::validation(format!(
                "requested file exceeds {MAX_SOURCE_FILE_BYTES} bytes"
            )));
        }
        return Ok(Some(content));
    }
    Ok(None)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn artifact_dirs_accept_model_slashes_but_reject_traversal() {
        let mut run = Run {
            id: Uuid::new_v4().to_string(),
            arena_id: Uuid::new_v4().to_string(),
            export_run_id: "website_2026-12-01T12-00-00-000Z".into(),
            provider_id: "openai".into(),
            model_id: "org/gpt-5.5".into(),
            reasoning: "high".into(),
            max_output_tokens: 1024,
            repetition: 1,
            attempt: 1,
            status: RunStatus::Queued,
            agent_status: None,
            build_status: None,
            preview_status: None,
            created_at: now_ts(),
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
            export_state: crate::types::ExportState::Pending,
            preview_available: false,
            retry_of: None,
        };
        assert_eq!(artifact_dir(&run).unwrap(), "openai/org/gpt-5.5");
        run.provider_id = "../escape".into();
        assert!(artifact_dir(&run).is_err());
        run.provider_id = "openai".into();
        run.model_id = "org//gpt".into();
        assert!(artifact_dir(&run).is_err());
        run.model_id = "org/../gpt".into();
        assert!(artifact_dir(&run).is_err());
        run.export_run_id = "../../etc/passwd".into();
        assert!(artifact_dir(&run).is_err());
    }

    #[test]
    fn source_paths_reject_traversal_and_absolute_paths() {
        assert!(validate_source_path("src/main.tsx").is_ok());
        assert!(validate_source_path("package.json").is_ok());
        for path in [
            "",
            "/etc/passwd",
            "../secret",
            "src/../../secret",
            "src//main.tsx",
            "src\\main.tsx",
            "./package.json",
            "src/\0main.tsx",
        ] {
            assert!(validate_source_path(path).is_err(), "{path:?}");
        }
    }

    #[test]
    fn totals_never_invent_a_zero_cost() {
        let mut run = Run {
            id: Uuid::new_v4().to_string(),
            arena_id: Uuid::new_v4().to_string(),
            export_run_id: "website_2026-12-01T12-00-00-000Z".into(),
            provider_id: "openai".into(),
            model_id: "gpt-5.5".into(),
            reasoning: "high".into(),
            max_output_tokens: 1024,
            repetition: 1,
            attempt: 1,
            status: RunStatus::Finished,
            agent_status: Some(AgentStatus::Completed),
            build_status: Some(BuildStatus::Success),
            preview_status: None,
            created_at: now_ts(),
            started_at: None,
            finished_at: None,
            queue_ms: None,
            agent_ms: Some(10),
            install_ms: Some(2),
            build_ms: Some(3),
            screenshot_ms: Some(4),
            tokens: None,
            cost_usd: None,
            tool_stats: None,
            error_kind: None,
            error_message: None,
            container_id: None,
            volume_name: None,
            export_state: crate::types::ExportState::Pending,
            preview_available: false,
            retry_of: None,
        };
        assert_eq!(totals(std::slice::from_ref(&run)).cost_usd, None);
        run.cost_usd = Some(0.5);
        assert_eq!(totals(std::slice::from_ref(&run)).cost_usd, Some(0.5));

        // A known price for one finished run cannot be presented as the arena
        // total while another finished run's price is unknown.
        let mut unknown = run.clone();
        unknown.id = Uuid::new_v4().to_string();
        unknown.cost_usd = None;
        assert_eq!(totals(&[run.clone(), unknown]).cost_usd, None);

        // A known zero is still a complete total, unlike an unknown null.
        run.cost_usd = Some(0.0);
        assert_eq!(totals(&[run]).cost_usd, Some(0.0));
    }

    #[test]
    fn duration_excludes_queue_but_includes_worker_phases() {
        let mut run = Run {
            id: "r".into(),
            arena_id: "a".into(),
            export_run_id: "website_2026-12-01T12-00-00-000Z".into(),
            provider_id: "openai".into(),
            model_id: "gpt".into(),
            reasoning: "high".into(),
            max_output_tokens: 1,
            repetition: 1,
            attempt: 1,
            status: RunStatus::Running,
            agent_status: None,
            build_status: None,
            preview_status: None,
            created_at: now_ts(),
            started_at: None,
            finished_at: None,
            queue_ms: Some(9_999),
            agent_ms: Some(100),
            install_ms: Some(20),
            build_ms: Some(30),
            screenshot_ms: Some(40),
            tokens: None,
            cost_usd: None,
            tool_stats: None,
            error_kind: None,
            error_message: None,
            container_id: None,
            volume_name: None,
            export_state: crate::types::ExportState::Pending,
            preview_available: false,
            retry_of: None,
        };
        assert_eq!(duration_ms(&run), Some(190));
        run.agent_ms = None;
        assert_eq!(duration_ms(&run), None);
    }

    #[test]
    fn tool_failures_are_summed_only_when_stats_exist() {
        let stats = serde_json::json!([
            {"name":"write_file","calls":2,"ok":1,"failed":1,"durationMsTotal":10,"durationMsMax":5,"errors":[]},
            {"name":"run_command","calls":1,"ok":1,"failed":0,"durationMsTotal":4,"durationMsMax":4,"errors":[]}
        ]);
        assert_eq!(tool_calls_failed(Some(&stats)), Some(1));
        assert_eq!(tool_calls_failed(None), None);
        assert_eq!(
            tool_calls_failed(Some(&serde_json::json!({"toolStats": stats}))),
            Some(1)
        );
        assert_eq!(
            tool_calls_failed(Some(&serde_json::json!({"bad": 1}))),
            None
        );
    }

    #[test]
    fn cursors_round_trip() {
        let arena = Arena {
            id: Uuid::new_v4().to_string(),
            name: "n".into(),
            task_id: "website".into(),
            task_version: 1,
            task_prompt: "p".into(),
            prompt_sha256: "a".repeat(64),
            catalog_version: None,
            config: serde_json::json!({}),
            status: ArenaStatus::Queued,
            created_at: "2026-12-01T12:00:00.000Z".into(),
            started_at: None,
            finished_at: None,
            total_cost_usd: None,
            error: None,
        };
        let cursor = decode_cursor(&encode_cursor(&arena)).unwrap();
        assert_eq!(cursor.id.to_string(), arena.id);
        assert_eq!(
            cursor.created_at.unix_timestamp(),
            OffsetDateTime::parse(
                &arena.created_at,
                &time::format_description::well_known::Rfc3339
            )
            .unwrap()
            .unix_timestamp()
        );
        assert!(decode_cursor("not base64").is_err());
    }

    #[test]
    fn public_results_with_private_markers_are_scrubbed_for_display() {
        let mut result: ResultV2 =
            serde_json::from_str(include_str!("../../tests/fixtures/result.json")).unwrap();
        assert!(crate::publish::result_is_publicly_safe(&result));
        result
            .errors
            .push("/work/artifacts/build.log: permission denied".into());
        assert!(!crate::publish::result_is_publicly_safe(&result));
        crate::publish::scrub_public_result(&mut result);
        assert!(crate::publish::result_is_publicly_safe(&result));
        assert!(result.errors[0].contains("[private]"));
    }

    #[test]
    fn idempotency_keys_are_bounded_and_printable() {
        let mut headers = HeaderMap::new();
        assert_eq!(idempotency_key(&headers).unwrap(), None);
        headers.insert("idempotency-key", "abc-123".parse().unwrap());
        assert_eq!(
            idempotency_key(&headers).unwrap().as_deref(),
            Some("abc-123")
        );
        headers.insert("idempotency-key", "bad key".parse().unwrap());
        assert!(idempotency_key(&headers).is_err());
        headers.insert("idempotency-key", "".parse().unwrap());
        assert!(idempotency_key(&headers).is_err());
    }
}
