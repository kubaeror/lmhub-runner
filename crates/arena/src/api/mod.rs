//! Admin HTTP API: state, routing, authentication and the error contract.
//!
//! Every route lives under `/api`; the router is also used for the SSE stream
//! and source downloads. Authentication is enforced in middleware rather than
//! per handler so a new route cannot accidentally ship unauthenticated.
//!
//! The API runs alongside the dispatcher: `POST /api/arenas` creates `queued`
//! rows, and the dispatcher (sharing this state's [`EventHub`]) claims and
//! terminalizes them. Nothing in this module fabricates a finished run.

pub mod catalog;
pub mod client;
pub mod events;
pub mod health;
pub mod rate_limit;
pub mod repo;
pub mod routes;
#[cfg(unix)]
pub mod serve;

use crate::config::{ArenaConfig, SecretString};
use crate::db::{ArenaRepository, DbError};
use crate::publish::{IndexLock, PublishError};
use crate::s3::{ArenaStores, StoreError};
use axum::body::Body;
use axum::extract::{Request, State};
use axum::http::{header, HeaderMap, HeaderValue, StatusCode, Uri};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Json, Response};
use axum::routing::{get, post};
use axum::Router;
use catalog::CatalogProvider;
use events::EventHub;
use futures::FutureExt as _;
use health::{DiskHealth, HostDiskHealth, DEFAULT_DISK_WARN_PERCENT};
use rate_limit::{client_key, RateLimiter};
use repo::ApiRepository;
use serde::de::DeserializeOwned;
use serde::Serialize;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};
use time::OffsetDateTime;
use uuid::Uuid;

/// Maximum accepted JSON request body (`POST /api/arenas`).
pub const MAX_BODY_BYTES: usize = 2 * 1024 * 1024;

/// Header echoed on every response and embedded in every error envelope.
pub const REQUEST_ID_HEADER: &str = "x-request-id";
/// Seconds until the client's next rate-limit token.
pub const RETRY_AFTER_HEADER: &str = "retry-after";

/// Side effect that stops active runs after the database records a cancel.
///
/// The API must remain testable without Docker: production wires
/// `QueueArenaCanceller` (in `api::serve`), while API tests inject a fake
/// that records which run ids were active. The handler only passes runs that
/// were queued/starting/running *before* the DB transition; terminal runs are
/// never stopped or signalled.
#[async_trait::async_trait]
pub trait ArenaCanceller: Send + Sync {
    async fn cancel_runs(&self, arena_id: Uuid, run_ids: &[String]) -> Result<(), String>;
}

/// Default used by tests and embedded deployments: the DB cancellation is the
/// only effect.
#[derive(Debug, Default, Clone, Copy)]
pub struct NoopArenaCanceller;

#[async_trait::async_trait]
impl ArenaCanceller for NoopArenaCanceller {
    async fn cancel_runs(&self, _arena_id: Uuid, _run_ids: &[String]) -> Result<(), String> {
        Ok(())
    }
}

/// Shared API state. Immutable except for the in-process SSE hub.
#[derive(Clone)]
pub struct ApiState {
    pub repo: Arc<dyn ApiRepository>,
    pub stores: ArenaStores,
    pub config: Arc<ArenaConfig>,
    pub token: SecretString,
    pub catalog: Arc<dyn CatalogProvider>,
    pub tasks_dir: PathBuf,
    pub events: EventHub,
    pub started_at: OffsetDateTime,
    /// Cross-process lock used by `POST /api/reindex`; production uses the
    /// Postgres advisory lock, tests use the no-op lock.
    pub index_lock: Arc<dyn IndexLock>,
    /// Stops running containers and in-flight proxy calls on arena cancel.
    pub canceller: Arc<dyn ArenaCanceller>,
    /// Host-filesystem probe used by `/api/health`.
    pub disk: Arc<dyn DiskHealth>,
    pub disk_warn_percent: f64,
    /// SSE keep-alive interval. Production keeps the 15 s contract; tests
    /// shorten it so heartbeat behavior is observable without sleeping.
    pub sse_heartbeat: Duration,
    /// Per-client token bucket for the public bearer-only API path.
    pub rate_limiter: Arc<RateLimiter>,
}

impl ApiState {
    /// Production constructor from the concrete Postgres repository.
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        repo: Arc<ArenaRepository>,
        stores: ArenaStores,
        config: Arc<ArenaConfig>,
        token: SecretString,
        catalog: Arc<dyn CatalogProvider>,
        tasks_dir: PathBuf,
        index_lock: Arc<dyn IndexLock>,
    ) -> Self {
        Self::from_parts(repo, stores, config, token, catalog, tasks_dir, index_lock)
    }

    /// Constructor for tests and embedded deployments.
    #[allow(clippy::too_many_arguments)]
    pub fn from_parts(
        repo: Arc<dyn ApiRepository>,
        stores: ArenaStores,
        config: Arc<ArenaConfig>,
        token: SecretString,
        catalog: Arc<dyn CatalogProvider>,
        tasks_dir: PathBuf,
        index_lock: Arc<dyn IndexLock>,
    ) -> Self {
        let rate_limiter = Arc::new(RateLimiter::new(
            config.rate_limit_per_minute,
            config.rate_limit_burst,
        ));
        Self {
            repo,
            stores,
            config,
            token,
            catalog,
            tasks_dir,
            events: EventHub::default(),
            started_at: OffsetDateTime::now_utc(),
            index_lock,
            canceller: Arc::new(NoopArenaCanceller),
            disk: Arc::new(HostDiskHealth::default()),
            disk_warn_percent: DEFAULT_DISK_WARN_PERCENT,
            sse_heartbeat: events::SSE_HEARTBEAT,
            rate_limiter,
        }
    }

    /// Replace the rate limiter (tests use a tiny bucket; production uses the
    /// configured per-IP limits).
    pub fn with_rate_limiter(mut self, limiter: Arc<RateLimiter>) -> Self {
        self.rate_limiter = limiter;
        self
    }

    pub fn with_arena_canceller(mut self, canceller: Arc<dyn ArenaCanceller>) -> Self {
        self.canceller = canceller;
        self
    }

    /// Share the process-wide event hub with the dispatcher. The API and the
    /// dispatcher must publish to the same broadcast channel or SSE clients
    /// would miss every live run update.
    pub fn with_events(mut self, events: EventHub) -> Self {
        self.events = events;
        self
    }

    pub fn with_disk_health(mut self, disk: Arc<dyn DiskHealth>, warn_percent: f64) -> Self {
        self.disk = disk;
        self.disk_warn_percent = warn_percent;
        self
    }
}

/// Build the admin router. All routes and the fallback share the auth and
/// request-id middleware.
pub fn router(state: ApiState) -> Router {
    Router::new()
        .route("/api/health", get(routes::health))
        .route("/api/catalog", get(routes::catalog))
        .route("/api/tasks", get(routes::tasks))
        .route(
            "/api/arenas",
            get(routes::list_arenas).post(routes::create_arena),
        )
        .route("/api/arenas/{id}", get(routes::get_arena))
        .route("/api/arenas/{id}/cancel", post(routes::cancel_arena))
        .route("/api/arenas/{id}/retry", post(routes::retry_arena))
        .route("/api/arenas/{id}/events", get(routes::arena_events))
        .route("/api/runs/{id}", get(routes::get_run))
        .route("/api/runs/{id}/manifest", get(routes::run_manifest))
        .route("/api/runs/{id}/log", get(routes::run_log))
        .route("/api/runs/{id}/source", get(routes::run_source))
        .route("/api/runs/{id}/file", get(routes::run_file))
        // Admin extension used by `arena reindex`; there is no CLI/S3 access.
        .route("/api/reindex", post(routes::reindex))
        .fallback(routes::not_found)
        .method_not_allowed_fallback(routes::not_found)
        .layer(middleware::from_fn_with_state(
            state.clone(),
            api_middleware,
        ))
        .with_state(state)
}

/// Per-request correlation id.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RequestId(pub String);

/// Path id extractor that turns axum's rejection into the API envelope.
///
/// `Path<String>` still performs the routing/percent-decoding work; only the
/// rejection shape is replaced, so an invalid path cannot produce a plain-text
/// 400 that bypasses `requestId`.
#[derive(Debug, Clone)]
pub struct ApiId(pub String);

impl<S> axum::extract::FromRequestParts<S> for ApiId
where
    S: Send + Sync,
{
    type Rejection = Response;

    async fn from_request_parts(
        parts: &mut axum::http::request::Parts,
        state: &S,
    ) -> Result<Self, Self::Rejection> {
        let request_id = parts
            .extensions
            .get::<RequestId>()
            .cloned()
            .unwrap_or_else(|| RequestId("unknown".into()));
        match axum::extract::Path::<String>::from_request_parts(parts, state).await {
            Ok(axum::extract::Path(id)) => Ok(Self(id)),
            Err(_) => {
                Err(ApiError::invalid_request("invalid path parameter").response(&request_id))
            }
        }
    }
}

impl RequestId {
    fn from_headers(headers: &HeaderMap) -> Self {
        let candidate = headers
            .get(REQUEST_ID_HEADER)
            .and_then(|value| value.to_str().ok())
            .filter(|value| valid_request_id(value));
        Self(match candidate {
            Some(value) => value.to_string(),
            None => Uuid::new_v4().simple().to_string(),
        })
    }
}

fn valid_request_id(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 128
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
}

/// Request-id, auth and access-log middleware.
async fn api_middleware(
    State(state): State<ApiState>,
    mut request: Request,
    next: Next,
) -> Response {
    let request_id = RequestId::from_headers(request.headers());
    request.extensions_mut().insert(request_id.clone());

    // Rate limit before authentication: invalid-token brute force must be
    // bounded too. The identity comes from the edge proxy headers; direct
    // origin access is not exposed.
    let client = client_key(request.headers());
    if let Some(retry_after) = state.rate_limiter.check(&client) {
        tracing::warn!(
            request_id = %request_id.0,
            client = %client,
            method = %request.method(),
            path = %request.uri().path(),
            retry_after,
            "arena api request rate-limited"
        );
        let mut response = ApiError::new(
            StatusCode::TOO_MANY_REQUESTS,
            "rate_limited",
            "too many requests; retry later",
        )
        .response(&request_id);
        if let Ok(value) = HeaderValue::from_str(&retry_after.to_string()) {
            response
                .headers_mut()
                .insert(header::HeaderName::from_static(RETRY_AFTER_HEADER), value);
        }
        return add_common_headers(response, &request_id);
    }

    if !request_is_authorized(state.token.expose(), request.headers()) {
        tracing::warn!(
            request_id = %request_id.0,
            method = %request.method(),
            path = %request.uri().path(),
            "arena api request rejected: invalid bearer token"
        );
        return add_common_headers(ApiError::unauthorized().response(&request_id), &request_id);
    }

    let method = request.method().clone();
    let path = request.uri().path().to_string();
    let started = Instant::now();
    let response = match std::panic::AssertUnwindSafe(next.run(request))
        .catch_unwind()
        .await
    {
        Ok(response) => response,
        Err(_) => {
            // Do not log the panic payload: it can contain request/model text.
            tracing::error!(
                request_id = %request_id.0,
                method = %method,
                path = %path,
                "arena api handler panicked"
            );
            return add_common_headers(
                ApiError::internal("handler panicked").response(&request_id),
                &request_id,
            );
        }
    };
    let elapsed_ms = started.elapsed().as_millis();
    tracing::info!(
        request_id = %request_id.0,
        method = %method,
        path = %path,
        status = response.status().as_u16(),
        elapsed_ms,
        "arena api request"
    );
    add_common_headers(response, &request_id)
}

/// Echo the request id and the API's no-sniff policy on every response,
/// including early auth failures that never reach a handler.
fn add_common_headers(mut response: Response, request_id: &RequestId) -> Response {
    response.headers_mut().insert(
        header::HeaderName::from_static(REQUEST_ID_HEADER),
        HeaderValue::from_str(&request_id.0)
            .unwrap_or_else(|_| HeaderValue::from_static("invalid-request-id")),
    );
    response.headers_mut().insert(
        header::HeaderName::from_static("x-content-type-options"),
        HeaderValue::from_static("nosniff"),
    );
    response
}

/// Constant-time bearer comparison.
///
/// The length comparison is the only early return; the byte loop always runs
/// over the full equal-length input, so a wrong token cannot be found byte by
/// byte from timing.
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

fn request_is_authorized(expected: &str, headers: &HeaderMap) -> bool {
    if expected.is_empty() {
        return false;
    }
    let Some(value) = headers
        .get(header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
    else {
        return false;
    };
    let Some((scheme, token)) = value.split_once(' ') else {
        return false;
    };
    scheme.eq_ignore_ascii_case("bearer")
        && !token.is_empty()
        && constant_time_eq(token.as_bytes(), expected.as_bytes())
}

/// Stable API error codes and their HTTP statuses.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ApiError {
    pub status: StatusCode,
    pub code: &'static str,
    /// Safe to return to the caller.
    pub message: String,
    /// Logged only (scrubbed); never serialized.
    detail: Option<String>,
}

impl ApiError {
    pub fn new(status: StatusCode, code: &'static str, message: impl Into<String>) -> Self {
        Self {
            status,
            code,
            message: message.into(),
            detail: None,
        }
    }

    pub fn invalid_request(message: impl Into<String>) -> Self {
        Self::new(StatusCode::BAD_REQUEST, "invalid_request", message)
    }

    pub fn unauthorized() -> Self {
        Self::new(
            StatusCode::UNAUTHORIZED,
            "unauthorized",
            "missing or invalid bearer token",
        )
    }

    pub fn not_found(message: impl Into<String>) -> Self {
        Self::new(StatusCode::NOT_FOUND, "not_found", message)
    }

    pub fn conflict(message: impl Into<String>) -> Self {
        Self::new(StatusCode::CONFLICT, "conflict", message)
    }

    pub fn validation(message: impl Into<String>) -> Self {
        // The plan's stable code set is invalid_request/budget_exceeded; a
        // semantic model/name error is still a client error, not a new code.
        Self::new(StatusCode::UNPROCESSABLE_ENTITY, "invalid_request", message)
    }

    pub fn budget_exceeded(message: impl Into<String>) -> Self {
        Self::new(StatusCode::UNPROCESSABLE_ENTITY, "budget_exceeded", message)
    }

    /// A private artifact exceeded its endpoint's fixed read cap. The caller
    /// gets a distinct status (`413`) and code so the SPA can explain that the
    /// object is too large rather than treating it as malformed.
    pub fn payload_too_large(message: impl Into<String>) -> Self {
        Self::new(StatusCode::PAYLOAD_TOO_LARGE, "payload_too_large", message)
    }

    pub fn s3_unavailable(detail: impl Into<String>) -> Self {
        Self {
            status: StatusCode::SERVICE_UNAVAILABLE,
            code: "s3_unavailable",
            message: "object store is unavailable".into(),
            detail: Some(detail.into()),
        }
    }

    pub fn docker_unavailable(message: impl Into<String>) -> Self {
        Self::new(
            StatusCode::SERVICE_UNAVAILABLE,
            "docker_unavailable",
            message,
        )
    }

    pub fn internal(detail: impl Into<String>) -> Self {
        Self {
            status: StatusCode::INTERNAL_SERVER_ERROR,
            code: "internal",
            message: "internal server error".into(),
            detail: Some(detail.into()),
        }
    }

    fn log(&self, request_id: &RequestId) {
        if let Some(detail) = &self.detail {
            let detail = lmhub_core::redact::scrub(detail);
            let detail: String = detail.chars().take(512).collect();
            if self.status.is_server_error() {
                tracing::error!(
                    request_id = %request_id.0,
                    code = self.code,
                    status = self.status.as_u16(),
                    detail = %detail,
                    "arena api error"
                );
            } else {
                tracing::warn!(
                    request_id = %request_id.0,
                    code = self.code,
                    status = self.status.as_u16(),
                    detail = %detail,
                    "arena api error"
                );
            }
        }
    }

    /// Serialize the error envelope. `requestId` is always present.
    pub fn response(&self, request_id: &RequestId) -> Response {
        self.log(request_id);
        let body = Json(serde_json::json!({
            "error": {
                "code": self.code,
                "message": self.message,
                "requestId": request_id.0,
            }
        }));
        (self.status, body).into_response()
    }
}

/// Map repository failures to the stable API error contract.
pub fn map_db_error(error: DbError) -> ApiError {
    match error {
        DbError::ArenaNotFound(id) => ApiError::not_found(format!("arena {id} not found")),
        DbError::RunNotFound(id) => ApiError::not_found(format!("run {id} not found")),
        DbError::Conflict => ApiError::conflict("request conflicts with the current arena state"),
        DbError::InvalidTransition {
            entity,
            id,
            from,
            to,
        } => ApiError::conflict(format!(
            "{entity} {id} cannot transition from {from} to {to}"
        )),
        DbError::InvalidInput(message) => ApiError::validation(message),
        DbError::InvalidToken | DbError::TokenExpired | DbError::TokenRevoked => {
            ApiError::unauthorized()
        }
        other => ApiError::internal(other.to_string()),
    }
}

/// Create requests are the one operation where a repository conflict has a
/// precise meaning (the idempotency key was reused with a different body).
pub fn map_create_db_error(error: DbError) -> ApiError {
    match error {
        DbError::Conflict => {
            ApiError::conflict("idempotency key was already used with a different request body")
        }
        other => map_db_error(other),
    }
}

/// Map object-store failures to the stable API contract.
///
/// A bounded read that hits its cap becomes `413 payload_too_large`; every
/// other failure stays `503 s3_unavailable`. `StoreError::Display` prints only
/// the final key segment, so the logged detail never contains a full private
/// object key.
pub fn map_store_error(error: StoreError) -> ApiError {
    match error {
        StoreError::TooLarge { max_bytes, .. } => ApiError::payload_too_large(format!(
            "private artifact exceeds the {max_bytes}-byte read cap"
        )),
        other => ApiError::s3_unavailable(other.to_string()),
    }
}

/// Map publish/reindex failures.
pub fn map_publish_error(error: PublishError) -> ApiError {
    match error {
        PublishError::Store(error) => map_store_error(error),
        PublishError::Refused(message) => ApiError::conflict(message),
        PublishError::InvalidExport(message) => ApiError::validation(message),
        PublishError::UnsafeResult(message) => {
            ApiError::internal(format!("publish guard rejected the index: {message}"))
        }
        PublishError::Secret(error) => {
            ApiError::internal(format!("publish guard rejected the index: {error}"))
        }
        other => ApiError::internal(other.to_string()),
    }
}

/// Build a JSON response.
pub fn json<T: Serialize>(status: StatusCode, value: T) -> Response {
    (status, Json(value)).into_response()
}

/// Run a handler body and attach the request id to any error envelope.
pub fn finish<T: IntoResponse>(request_id: &RequestId, result: Result<T, ApiError>) -> Response {
    match result {
        Ok(value) => value.into_response(),
        Err(error) => error.response(request_id),
    }
}

/// Read and validate a required JSON body.
pub async fn read_json<T: DeserializeOwned>(
    request: Request,
    context: &str,
) -> Result<T, ApiError> {
    let content_type_ok = request_is_json(request.headers());
    let bytes = read_body(request.into_body()).await?;
    if bytes.is_empty() {
        return Err(ApiError::invalid_request(format!(
            "{context} requires a JSON body"
        )));
    }
    if !content_type_ok {
        return Err(ApiError::invalid_request(
            "Content-Type must be application/json",
        ));
    }
    serde_json::from_slice(&bytes).map_err(|error| {
        ApiError::invalid_request(format!("invalid JSON body: {}", json_error_summary(&error)))
    })
}

/// Read an optional JSON body. An empty body deserializes to `T::default()`.
pub async fn read_optional_json<T: DeserializeOwned + Default>(
    request: Request,
) -> Result<T, ApiError> {
    let content_type_ok = request_is_json(request.headers());
    let bytes = read_body(request.into_body()).await?;
    if bytes.is_empty() {
        return Ok(T::default());
    }
    if !content_type_ok {
        return Err(ApiError::invalid_request(
            "Content-Type must be application/json",
        ));
    }
    serde_json::from_slice(&bytes).map_err(|error| {
        ApiError::invalid_request(format!("invalid JSON body: {}", json_error_summary(&error)))
    })
}

fn request_is_json(headers: &HeaderMap) -> bool {
    headers
        .get(header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.split(';').next())
        .is_some_and(|value| value.trim().eq_ignore_ascii_case("application/json"))
}

async fn read_body(body: Body) -> Result<Vec<u8>, ApiError> {
    use futures::StreamExt as _;
    let mut stream = body.into_data_stream();
    let mut bytes = Vec::new();
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.map_err(|_| ApiError::invalid_request("could not read request body"))?;
        if bytes.len().saturating_add(chunk.len()) > MAX_BODY_BYTES {
            return Err(ApiError::invalid_request(format!(
                "request body exceeds {MAX_BODY_BYTES} bytes"
            )));
        }
        bytes.extend_from_slice(&chunk);
    }
    Ok(bytes)
}

fn json_error_summary(error: &serde_json::Error) -> String {
    // Never echo the request body; line/column is enough for an operator and
    // does not leak model prompts or tokens.
    format!("at line {} column {}", error.line(), error.column())
}

/// Strict query-string decoding for the few parameters the API accepts.
pub fn query_param(uri: &Uri, name: &str) -> Result<Option<String>, ApiError> {
    let Some(query) = uri.query() else {
        return Ok(None);
    };
    let mut found = None;
    for pair in query.split('&') {
        let (raw_key, raw_value) = pair.split_once('=').unwrap_or((pair, ""));
        let Some(key) = percent_decode(raw_key) else {
            return Err(ApiError::invalid_request("invalid query encoding"));
        };
        if key != name {
            continue;
        }
        let Some(value) = percent_decode(raw_value) else {
            return Err(ApiError::invalid_request("invalid query encoding"));
        };
        found = Some(value);
    }
    Ok(found)
}

fn percent_decode(input: &str) -> Option<String> {
    let bytes = input.as_bytes();
    let mut decoded = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        match bytes[index] {
            b'+' => {
                decoded.push(b' ');
                index += 1;
            }
            b'%' => {
                if index + 2 >= bytes.len() {
                    return None;
                }
                let high = hex_value(bytes[index + 1])?;
                let low = hex_value(bytes[index + 2])?;
                decoded.push(high << 4 | low);
                index += 3;
            }
            other => {
                decoded.push(other);
                index += 1;
            }
        }
    }
    String::from_utf8(decoded).ok()
}

fn hex_value(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

/// RFC3339 timestamp for API responses.
pub fn now_ts() -> String {
    crate::db::format_timestamp(OffsetDateTime::now_utc())
        .unwrap_or_else(|_| "1970-01-01T00:00:00.000Z".to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn request_ids_accept_safe_shapes_and_replace_unsafe_ones() {
        assert!(valid_request_id("req-123_abc.def"));
        assert!(!valid_request_id(""));
        assert!(!valid_request_id("with space"));
        assert!(!valid_request_id(&"x".repeat(129)));
        assert!(!valid_request_id("req\n123"));
    }

    #[test]
    fn constant_time_compare_is_exact() {
        assert!(constant_time_eq(b"secret", b"secret"));
        assert!(!constant_time_eq(b"secret", b"secreT"));
        assert!(!constant_time_eq(b"secret", b"secret2"));
        assert!(!constant_time_eq(b"", b"x"));
    }

    #[test]
    fn query_decoding_handles_spaces_and_rejects_bad_escapes() {
        let uri: Uri = "/api/runs/x/file?path=src%2Fmain.tsx&q=a+b"
            .parse()
            .unwrap();
        assert_eq!(
            query_param(&uri, "path").unwrap().as_deref(),
            Some("src/main.tsx")
        );
        assert_eq!(query_param(&uri, "q").unwrap().as_deref(), Some("a b"));
        assert!(query_param(&uri, "missing").unwrap().is_none());
        let bad: Uri = "/api/runs/x/file?path=%zz".parse().unwrap();
        assert!(query_param(&bad, "path").is_err());
    }

    #[tokio::test]
    async fn handler_panics_become_internal_error_envelopes() {
        use crate::publish::NoopIndexLock;
        use crate::s3::ArenaStores;
        use tower::ServiceExt as _;

        async fn boom() -> Response {
            panic!("test panic")
        }

        let state = ApiState::from_parts(
            Arc::new(crate::api::repo::MemoryRepository::new()),
            ArenaStores::in_memory(),
            Arc::new(ArenaConfig::default()),
            SecretString::new("token"),
            Arc::new(crate::api::catalog::StaticCatalog::default()),
            PathBuf::from("."),
            Arc::new(NoopIndexLock),
        );
        let app = Router::new()
            .route("/api/panic", get(boom))
            .layer(middleware::from_fn_with_state(
                state.clone(),
                api_middleware,
            ))
            .with_state(state);
        let request = Request::builder()
            .uri("/api/panic")
            .header(header::AUTHORIZATION, "Bearer token")
            .body(Body::empty())
            .unwrap();
        let response = app.oneshot(request).await.unwrap();
        assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
        let bytes = axum::body::to_bytes(response.into_body(), 4096)
            .await
            .unwrap();
        let body: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(body["error"]["code"], "internal");
        assert!(body["error"]["requestId"].is_string());
    }

    #[test]
    fn store_errors_redact_private_keys_and_map_too_large_to_413() {
        let full_key = "arena/private-run-id/openai/gpt-5.5/build.log";
        let backend = map_store_error(StoreError::Backend {
            operation: "get_object",
            key: full_key.into(),
            message: "offline".into(),
        });
        assert_eq!(backend.status, StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(backend.code, "s3_unavailable");
        let detail = backend.detail.as_deref().unwrap();
        assert!(detail.contains("build.log"), "{detail}");
        assert!(!detail.contains("arena/private-run-id"), "{detail}");

        let too_large = map_store_error(StoreError::TooLarge {
            key: full_key.into(),
            max_bytes: 5 * 1024 * 1024,
        });
        assert_eq!(too_large.status, StatusCode::PAYLOAD_TOO_LARGE);
        assert_eq!(too_large.code, "payload_too_large");
        assert!(
            too_large.message.contains("5242880"),
            "{}",
            too_large.message
        );
        assert!(
            !too_large.message.contains("arena/"),
            "{}",
            too_large.message
        );
    }

    #[tokio::test]
    async fn error_envelope_is_stable() {
        let rid = RequestId("req-1".into());
        let response = ApiError::validation("bad model").response(&rid);
        assert_eq!(response.status(), StatusCode::UNPROCESSABLE_ENTITY);
        assert_eq!(response.headers().get(REQUEST_ID_HEADER), None);
        let bytes = axum::body::to_bytes(response.into_body(), 4096)
            .await
            .unwrap();
        let value: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(value["error"]["code"], "invalid_request");
        assert_eq!(value["error"]["message"], "bad model");
        assert_eq!(value["error"]["requestId"], "req-1");
    }

    #[test]
    fn bearer_auth_is_case_insensitive_on_the_scheme_only() {
        let mut headers = HeaderMap::new();
        headers.insert(header::AUTHORIZATION, "bearer token".parse().unwrap());
        assert!(request_is_authorized("token", &headers));
        headers.insert(header::AUTHORIZATION, "Bearer TOKEN".parse().unwrap());
        assert!(!request_is_authorized("token", &headers));
        headers.insert(header::AUTHORIZATION, "Basic token".parse().unwrap());
        assert!(!request_is_authorized("token", &headers));
        assert!(!request_is_authorized("", &headers));
    }
}
