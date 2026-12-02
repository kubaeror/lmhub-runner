//! Internal LLM proxy served on a Unix domain socket only.
//!
//! Workers have no TCP network. Their only provider channel is
//! `POST /internal/llm/chat` over `/run/arena/llm.sock`, authenticated with the
//! per-run token from the unlinked worker spec. The proxy owns every provider
//! key: workers never see one, and logging is metadata-only (run id, provider,
//! model, reasoning, duration, status/kind) — never prompts, headers or
//! tokens.
//!
//! Request execution order is deliberate:
//!
//! 1. bearer token is resolved to a run through [`RunAuthorizer`];
//! 2. the body is read under the 8 MiB cap and parsed as [`ChatRequest`];
//! 3. model/reasoning/max-token checks run against the run row;
//! 4. the persisted-cost arena budget guard and the per-run token bucket run;
//! 5. the per-provider semaphore is acquired and the real adapter is called.
//!
//! The provider future is awaited directly (not spawned), so a client
//! disconnect drops it and cancels the upstream request. [`ProxyState::cancel_run`]
//! provides the same cancellation for a backend-side run cancellation.

use crate::db::{ArenaRepository, DbError};
use crate::types::Run;
use axum::body::Body;
use axum::extract::State;
use axum::http::header::{AUTHORIZATION, CONTENT_TYPE};
#[cfg(unix)]
use axum::http::Request;
use axum::http::{HeaderMap, HeaderName, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use axum::Router;
use bytes::Bytes;
use http_body_util::BodyExt as _;
#[cfg(unix)]
use hyper::body::Incoming;
#[cfg(unix)]
use hyper_util::rt::{TokioIo, TokioTimer};
#[cfg(unix)]
use hyper_util::service::TowerToHyperService;
use lmhub_core::{ChatRequest, ChatResponse, CoreError, Provider, ReasoningLevel};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
#[cfg(unix)]
use std::path::Path;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};
use tokio::sync::{oneshot, Semaphore};
use tokio_util::sync::CancellationToken;
#[cfg(unix)]
use tower::ServiceExt as _;
use uuid::Uuid;

/// The only proxy route. Nothing else is exposed, even internally.
pub const LLM_ROUTE: &str = "/internal/llm/chat";
/// Body cap from the plan: 8 MiB.
pub const MAX_BODY_BYTES: usize = 8 * 1024 * 1024;
/// Default concurrent upstream calls per provider.
pub const DEFAULT_PROVIDER_CONCURRENCY: usize = 2;
/// Default per-run request rate.
pub const DEFAULT_RATE_LIMIT_PER_MINUTE: u32 = 60;
/// Global defense ceiling. The run's `max_output_tokens` is the authoritative
/// per-request cap; this only stops a corrupt/compromised run row from asking
/// for an unbounded completion.
pub const MAX_REQUEST_TOKENS: u32 = 200_000;
/// Socket permissions from the plan: backend group may read/write, nothing else.
pub const SOCKET_MODE: u32 = 0o660;
/// Group that owns the socket so worker roots (members of the group) can use it.
pub const SOCKET_GROUP: &str = "arena-llm";
/// Request correlation header echoed on every response.
pub const REQUEST_ID_HEADER: &str = "x-request-id";
/// Maximum concurrent HTTP connections accepted on the Unix socket.
pub const MAX_CONNECTIONS: usize = 128;
/// Bound on waiting for a provider concurrency slot. A provider that is
/// saturated for longer fails the turn instead of queueing forever.
pub const SEMAPHORE_ACQUIRE_TIMEOUT: Duration = Duration::from_secs(60);
/// Bound on reading request headers from a connected group member.
pub const HEADER_READ_TIMEOUT: Duration = Duration::from_secs(15);
/// How long idle per-run rate/cancel state is retained.
const RUN_STATE_RETENTION: Duration = Duration::from_secs(10 * 60);
/// Upper bound on remembered run states before a pruning pass.
const MAX_RUN_STATES: usize = 1024;

/// The authenticated run plus the values copied from the run row.
///
/// Keeping these out of the HTTP handler makes the proxy testable with a fake
/// authorizer and no database.
#[derive(Debug, Clone)]
pub struct AuthorizedRun {
    pub run: Run,
    pub provider_id: String,
    pub model_id: String,
    /// Effective level persisted by `create_arena` (already clamped to the
    /// model's declared levels). The proxy requires an exact match.
    pub reasoning: String,
    pub arena_id: String,
    /// Per-run completion cap. `ChatRequest.max_tokens` above this is rejected.
    pub max_output_tokens: u32,
    /// Persisted-cost budget guard, **not** a live spend cap: it is
    /// `maxCostUsd - SUM(runs.cost_usd)` over rows that already have a recorded
    /// cost. In-flight and unpriced runs contribute zero until their terminal
    /// write. Live accounting and arena cancellation remain Task 4.2.
    /// `None` means the arena has no budget or it cannot be computed without
    /// inventing a cost. A number `<= 0` blocks the call.
    pub budget_remaining: Option<f64>,
}

/// Authorization failures. These never carry token values.
#[derive(Debug, thiserror::Error)]
pub enum AuthorizeError {
    #[error("invalid run token")]
    InvalidToken,
    #[error("run is no longer active")]
    RunNotActive,
    #[error("run authorization is temporarily unavailable: {0}")]
    Unavailable(String),
}

/// Resolves a bearer token to the run that owns it.
#[async_trait::async_trait]
pub trait RunAuthorizer: Send + Sync {
    async fn authorize(&self, token: &str) -> Result<AuthorizedRun, AuthorizeError>;
}

/// Database-backed [`RunAuthorizer`] used by the production backend.
///
/// The budget it reports is a **persisted-cost guard**, not a live spend cap:
/// only `runs.cost_usd` values already written are subtracted from
/// `maxCostUsd`. Task 4.2 owns live accounting.
pub struct RepositoryAuthorizer {
    repo: Arc<ArenaRepository>,
}

impl RepositoryAuthorizer {
    pub fn new(repo: Arc<ArenaRepository>) -> Self {
        Self { repo }
    }
}

#[async_trait::async_trait]
impl RunAuthorizer for RepositoryAuthorizer {
    async fn authorize(&self, token: &str) -> Result<AuthorizedRun, AuthorizeError> {
        let run = self
            .repo
            .validate_any_run_token(token)
            .await
            .map_err(|error| match error {
                DbError::InvalidToken | DbError::TokenExpired | DbError::TokenRevoked => {
                    AuthorizeError::InvalidToken
                }
                DbError::RunNotFound(_) => AuthorizeError::InvalidToken,
                DbError::TokenRunTerminal(_) => AuthorizeError::RunNotActive,
                other => {
                    tracing::warn!(error = %other, "run token lookup failed");
                    AuthorizeError::Unavailable("database error".into())
                }
            })?;

        let arena_id = Uuid::parse_str(&run.arena_id)
            .map_err(|_| AuthorizeError::Unavailable("run row has an invalid arena id".into()))?;
        let arena = self.repo.get_arena(arena_id).await.map_err(|error| {
            tracing::warn!(error = %error, "arena lookup for the llm proxy failed");
            AuthorizeError::Unavailable("arena lookup failed".into())
        })?;
        let budget_remaining = match arena
            .config
            .get("maxCostUsd")
            .and_then(serde_json::Value::as_f64)
            .filter(|value| value.is_finite() && *value >= 0.0)
        {
            Some(max_cost) => {
                let runs = self.repo.runs_for_arena(arena_id).await.map_err(|error| {
                    tracing::warn!(error = %error, "arena runs lookup for the llm proxy failed");
                    AuthorizeError::Unavailable("arena runs lookup failed".into())
                })?;
                // Persisted-cost guard only. Task 4.2 adds live spend
                // accounting; until then the guard becomes stricter as
                // finished runs record their cost and never fabricates a value
                // for a run whose price is unknown.
                let spent: f64 = runs
                    .iter()
                    .filter_map(|run| run.cost_usd)
                    .filter(|value| value.is_finite() && *value >= 0.0)
                    .sum();
                Some(max_cost - spent)
            }
            None => None,
        };

        Ok(AuthorizedRun {
            provider_id: run.provider_id.clone(),
            model_id: run.model_id.clone(),
            reasoning: run.reasoning.clone(),
            arena_id: run.arena_id.clone(),
            max_output_tokens: run.max_output_tokens,
            run,
            budget_remaining,
        })
    }
}

/// Per-run state shared by every request for that run.
struct RunRuntime {
    bucket: Mutex<RateBucket>,
    cancel: CancellationToken,
}

impl RunRuntime {
    fn new(rate_limit_per_minute: u32) -> Self {
        Self {
            bucket: Mutex::new(RateBucket::new(rate_limit_per_minute)),
            cancel: CancellationToken::new(),
        }
    }
}

/// Classic token bucket: `capacity` requests immediately, refilled at
/// `capacity / 60` requests per second.
struct RateBucket {
    capacity: f64,
    tokens: f64,
    refill_per_sec: f64,
    last: Instant,
}

impl RateBucket {
    fn new(per_minute: u32) -> Self {
        let capacity = f64::from(per_minute.max(1));
        Self {
            capacity,
            tokens: capacity,
            refill_per_sec: capacity / 60.0,
            last: Instant::now(),
        }
    }

    fn allow(&mut self, now: Instant) -> bool {
        let elapsed = now.saturating_duration_since(self.last).as_secs_f64();
        self.tokens = (self.tokens + elapsed * self.refill_per_sec).min(self.capacity);
        self.last = now;
        if self.tokens >= 1.0 {
            self.tokens -= 1.0;
            true
        } else {
            false
        }
    }

    fn last_seen(&self) -> Instant {
        self.last
    }
}

/// Shared proxy configuration. Cheap to clone: every field is immutable or an
/// `Arc`.
#[derive(Clone)]
pub struct ProxyState {
    providers: Arc<HashMap<String, Arc<dyn Provider>>>,
    authorizer: Arc<dyn RunAuthorizer>,
    semaphores: Arc<HashMap<String, Arc<Semaphore>>>,
    runs: Arc<Mutex<HashMap<String, Arc<RunRuntime>>>>,
    max_body_bytes: usize,
    rate_limit_per_minute: u32,
}

impl ProxyState {
    /// Build state for the given provider map. Each provider gets
    /// [`DEFAULT_PROVIDER_CONCURRENCY`] permits.
    pub fn new(
        providers: HashMap<String, Arc<dyn Provider>>,
        authorizer: Arc<dyn RunAuthorizer>,
    ) -> Self {
        let semaphores = providers
            .keys()
            .map(|id| {
                (
                    id.clone(),
                    Arc::new(Semaphore::new(DEFAULT_PROVIDER_CONCURRENCY)),
                )
            })
            .collect();
        Self {
            providers: Arc::new(providers),
            authorizer,
            semaphores: Arc::new(semaphores),
            runs: Arc::new(Mutex::new(HashMap::new())),
            max_body_bytes: MAX_BODY_BYTES,
            rate_limit_per_minute: DEFAULT_RATE_LIMIT_PER_MINUTE,
        }
    }

    /// Override the body cap (tests use a small value; production keeps 8 MiB).
    pub fn with_max_body_bytes(mut self, max_body_bytes: usize) -> Self {
        self.max_body_bytes = max_body_bytes.max(1);
        self
    }

    /// Override the per-run requests-per-minute limit.
    pub fn with_rate_limit_per_minute(mut self, per_minute: u32) -> Self {
        self.rate_limit_per_minute = per_minute.max(1);
        self
    }

    /// Override the concurrent-call limit for one provider.
    pub fn with_provider_concurrency(
        mut self,
        provider_id: impl Into<String>,
        permits: usize,
    ) -> Self {
        Arc::make_mut(&mut self.semaphores)
            .insert(provider_id.into(), Arc::new(Semaphore::new(permits.max(1))));
        self
    }

    /// Cancel every in-flight provider call for a run. The persisted run
    /// status is still authoritative; this makes a cancel take effect before
    /// the next turn reaches the database.
    pub fn cancel_run(&self, run_id: &str) {
        let runs = lock(&self.runs);
        if let Some(runtime) = runs.get(run_id) {
            runtime.cancel.cancel();
        }
    }

    fn runtime_for(&self, run_id: &str) -> Arc<RunRuntime> {
        let now = Instant::now();
        let mut runs = lock(&self.runs);
        if runs.len() >= MAX_RUN_STATES {
            runs.retain(|_, runtime| {
                let last = lock(&runtime.bucket).last_seen();
                !runtime.cancel.is_cancelled()
                    && now.saturating_duration_since(last) < RUN_STATE_RETENTION
            });
        }
        runs.entry(run_id.to_string())
            .or_insert_with(|| Arc::new(RunRuntime::new(self.rate_limit_per_minute)))
            .clone()
    }

    fn router(&self) -> Router {
        Router::new()
            .route(LLM_ROUTE, post(chat_handler))
            .fallback(not_found)
            .with_state(self.clone())
    }
}

/// Serve the proxy forever on a Unix domain socket owned by [`SOCKET_GROUP`].
///
/// Startup is fail-closed:
/// - a stale socket (`ECONNREFUSED`/`ENOENT` on a probe connection) is
///   unlinked; a live socket, a non-socket path, or any other probe failure is
///   refused and never unlinked;
/// - the socket is chmod 0660, chowned to `arena-llm`, and `st_gid` is verified
///   after the chown. A missing group, failed chown or gid mismatch is a
///   startup error, not a warning;
/// - a self-connect verifies the socket is usable before serving.
///
/// Tests and non-production callers that do not want a group can use
/// [`serve_uds_with_group`] with `None`.
#[cfg(unix)]
pub async fn serve_uds(socket_path: impl AsRef<Path>, state: ProxyState) -> Result<(), ProxyError> {
    serve_uds_with_group(socket_path, state, Some(SOCKET_GROUP)).await
}

/// Serve the proxy and signal after the socket is bound and secured.
///
/// The dispatcher must not launch a worker before the UDS exists, otherwise a
/// fast worker can race the proxy and fail its first provider call. Dropping the
/// sender without sending (bind/permission error) tells `serve` to fail startup.
#[cfg(unix)]
pub async fn serve_uds_with_ready(
    socket_path: impl AsRef<Path>,
    state: ProxyState,
    ready: oneshot::Sender<()>,
) -> Result<(), ProxyError> {
    serve_uds_with_group_and_ready(socket_path, state, Some(SOCKET_GROUP), Some(ready)).await
}

/// Serve the proxy with an explicit socket group.
///
/// `Some(group)` is fail-closed: the group must exist, the chown must succeed
/// and the resulting `st_gid` must match. `None` skips the group requirement
/// (tests, local development) while still enforcing mode 0660.
#[cfg(unix)]
pub async fn serve_uds_with_group(
    socket_path: impl AsRef<Path>,
    state: ProxyState,
    group: Option<&str>,
) -> Result<(), ProxyError> {
    serve_uds_with_group_and_ready(socket_path, state, group, None).await
}

#[cfg(unix)]
async fn serve_uds_with_group_and_ready(
    socket_path: impl AsRef<Path>,
    state: ProxyState,
    group: Option<&str>,
    ready: Option<oneshot::Sender<()>>,
) -> Result<(), ProxyError> {
    use std::os::unix::fs::{MetadataExt as _, PermissionsExt as _};

    let path = socket_path.as_ref();
    let group_gid = match group {
        Some(name) => Some((
            name.to_string(),
            lookup_group_gid(name).ok_or_else(|| ProxyError::SocketGroupMissing {
                group: name.to_string(),
            })?,
        )),
        None => None,
    };
    prepare_socket_path(path)?;
    let listener = tokio::net::UnixListener::bind(path).map_err(|source| ProxyError::Bind {
        path: path.to_path_buf(),
        source,
    })?;

    let setup = (|| -> Result<(), ProxyError> {
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(SOCKET_MODE)).map_err(
            |source| ProxyError::Permissions {
                path: path.to_path_buf(),
                source,
            },
        )?;
        if let Some((name, expected_gid)) = &group_gid {
            chown_group_path(path, *expected_gid).map_err(|source| {
                ProxyError::SocketGroupChown {
                    group: name.clone(),
                    source,
                }
            })?;
            let metadata = std::fs::metadata(path).map_err(|source| ProxyError::Inspect {
                path: path.to_path_buf(),
                source,
            })?;
            let actual_gid = metadata.gid();
            if actual_gid != *expected_gid {
                return Err(ProxyError::SocketGroupMismatch {
                    path: path.to_path_buf(),
                    group: name.clone(),
                    expected_gid: *expected_gid,
                    actual_gid,
                });
            }
        }
        verify_socket_writable(path).map_err(|source| ProxyError::NotWritable {
            path: path.to_path_buf(),
            source,
        })
    })();
    if let Err(error) = setup {
        let _ = std::fs::remove_file(path);
        return Err(error);
    }
    if let Some(ready) = ready {
        let _ = ready.send(());
    }

    let router = state.router();
    let service = tower::service_fn(move |request: Request<Incoming>| {
        let router = router.clone();
        async move {
            let (parts, body) = request.into_parts();
            let request = Request::from_parts(parts, Body::new(body));
            router.oneshot(request).await
        }
    });
    let connections = Arc::new(Semaphore::new(MAX_CONNECTIONS));

    loop {
        // Reserve a connection slot before accepting so idle group members
        // cannot make the server spawn unbounded connection tasks.
        let permit = match connections.clone().acquire_owned().await {
            Ok(permit) => permit,
            Err(_) => continue,
        };
        let (stream, _addr) = match listener.accept().await {
            Ok(accepted) => accepted,
            Err(error) => {
                tracing::warn!(error = %error, "llm proxy accept failed; retrying");
                drop(permit);
                tokio::time::sleep(Duration::from_millis(50)).await;
                continue;
            }
        };
        let service = service.clone();
        tokio::spawn(async move {
            let _permit = permit;
            let io = TokioIo::new(stream);
            let service = TowerToHyperService::new(service);
            let mut builder = hyper::server::conn::http1::Builder::new();
            builder.timer(TokioTimer::new());
            builder.header_read_timeout(HEADER_READ_TIMEOUT);
            if let Err(error) = builder.serve_connection(io, service).await {
                if !error.is_incomplete_message() {
                    tracing::warn!(error = %error, "llm proxy connection failed");
                }
            }
        });
    }
}

/// Failures that prevent the Unix socket from serving.
#[derive(Debug, thiserror::Error)]
pub enum ProxyError {
    #[error("llm socket path {path} exists but is not a Unix socket; refusing to unlink it")]
    NotASocket { path: PathBuf },
    #[error("llm socket {path} is already accepting connections; refusing to replace it")]
    AlreadyListening { path: PathBuf },
    #[error("cannot probe llm socket {path}; refusing to treat it as stale: {source}")]
    SocketProbe {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("llm socket group {group:?} does not exist; refusing to start")]
    SocketGroupMissing { group: String },
    #[error("cannot chown llm socket to group {group:?}: {source}")]
    SocketGroupChown {
        group: String,
        #[source]
        source: std::io::Error,
    },
    #[error(
        "llm socket {path} group mismatch: expected {expected_gid} ({group:?}), got {actual_gid}"
    )]
    SocketGroupMismatch {
        path: PathBuf,
        group: String,
        expected_gid: u32,
        actual_gid: u32,
    },
    #[error("cannot inspect llm socket path {path}: {source}")]
    Inspect {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("cannot unlink stale llm socket {path}: {source}")]
    Unlink {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("cannot bind llm socket {path}: {source}")]
    Bind {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("cannot set llm socket {path} to mode 0660: {source}")]
    Permissions {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("llm socket {path} is not writable: {source}")]
    NotWritable {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
}

#[cfg(unix)]
fn prepare_socket_path(path: &Path) -> Result<(), ProxyError> {
    use std::os::unix::fs::FileTypeExt as _;

    match std::fs::symlink_metadata(path) {
        Ok(metadata) => {
            if !metadata.file_type().is_socket() {
                return Err(ProxyError::NotASocket {
                    path: path.to_path_buf(),
                });
            }
            // Only a dead socket (ECONNREFUSED) or a file that vanished between
            // metadata and the probe (ENOENT) is safe to treat as stale. A
            // live socket, EACCES or any other probe error is refused.
            match std::os::unix::net::UnixStream::connect(path) {
                Ok(_) => {
                    return Err(ProxyError::AlreadyListening {
                        path: path.to_path_buf(),
                    })
                }
                Err(error)
                    if error.raw_os_error() == Some(libc::ECONNREFUSED)
                        || error.kind() == std::io::ErrorKind::NotFound => {}
                Err(source) => {
                    return Err(ProxyError::SocketProbe {
                        path: path.to_path_buf(),
                        source,
                    })
                }
            }
            match std::fs::remove_file(path) {
                Ok(()) => Ok(()),
                Err(source) if source.kind() == std::io::ErrorKind::NotFound => Ok(()),
                Err(source) => Err(ProxyError::Unlink {
                    path: path.to_path_buf(),
                    source,
                }),
            }
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(source) => Err(ProxyError::Inspect {
            path: path.to_path_buf(),
            source,
        }),
    }
}

#[cfg(unix)]
fn verify_socket_writable(path: &Path) -> std::io::Result<()> {
    // Connecting queues one connection on the listener; the accept loop drops
    // it immediately after startup. This is the same permission check a worker
    // performs when it opens the socket.
    std::os::unix::net::UnixStream::connect(path).map(|_| ())
}

#[cfg(unix)]
fn lookup_group_gid(name: &str) -> Option<u32> {
    use std::ffi::CString;
    use std::mem::MaybeUninit;

    let name = CString::new(name).ok()?;
    let mut group = MaybeUninit::<libc::group>::zeroed();
    let mut buffer = vec![0u8; 16 * 1024];
    let mut result: *mut libc::group = std::ptr::null_mut();
    // SAFETY: `name` is NUL-terminated, `group` and `buffer` are valid for the
    // call, and `result` receives a pointer into `group` on success.
    let status = unsafe {
        libc::getgrnam_r(
            name.as_ptr(),
            group.as_mut_ptr(),
            buffer.as_mut_ptr().cast(),
            buffer.len(),
            &mut result,
        )
    };
    if status == 0 && !result.is_null() {
        // SAFETY: `result` points at the initialized `group` above.
        Some(unsafe { (*result).gr_gid })
    } else {
        None
    }
}

#[cfg(unix)]
fn chown_group_path(path: &Path, gid: u32) -> std::io::Result<()> {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt as _;

    let path = CString::new(path.as_os_str().as_bytes())
        .map_err(|_| std::io::Error::new(std::io::ErrorKind::InvalidInput, "path contains NUL"))?;
    // `!0` keeps the current owner; only the group changes.
    let status = unsafe { libc::chown(path.as_ptr(), !0 as libc::uid_t, gid as libc::gid_t) };
    if status == 0 {
        Ok(())
    } else {
        Err(std::io::Error::last_os_error())
    }
}

async fn chat_handler(State(state): State<ProxyState>, headers: HeaderMap, body: Body) -> Response {
    let started = Instant::now();
    let request_id = request_id(&headers);
    let mut log_run: Option<AuthorizedRun> = None;
    let outcome = execute_chat(&state, &headers, &request_id, body, &mut log_run).await;
    match &outcome {
        Ok(_) => log_request(
            tracing::Level::INFO,
            &request_id,
            log_run.as_ref(),
            StatusCode::OK,
            "ok",
            started.elapsed(),
        ),
        Err(rejection) => log_request(
            tracing::Level::WARN,
            &request_id,
            log_run.as_ref(),
            rejection.status,
            rejection.code,
            started.elapsed(),
        ),
    }
    let mut response = match outcome {
        Ok(response) => axum::Json(response).into_response(),
        Err(rejection) => rejection.into_response_with(&request_id),
    };
    if let Ok(value) = HeaderValue::from_str(&request_id) {
        response
            .headers_mut()
            .insert(HeaderName::from_static(REQUEST_ID_HEADER), value);
    }
    response
}

/// Use the caller's `X-Request-Id` when it is a safe token; otherwise mint a
/// UUID so every request log line still has one.
fn request_id(headers: &HeaderMap) -> String {
    headers
        .get(REQUEST_ID_HEADER)
        .and_then(|value| value.to_str().ok())
        .map(str::trim)
        .filter(|value| {
            !value.is_empty()
                && value.len() <= 128
                && value
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.'))
        })
        .map(str::to_string)
        .unwrap_or_else(|| Uuid::new_v4().to_string())
}

async fn execute_chat(
    state: &ProxyState,
    headers: &HeaderMap,
    request_id: &str,
    body: Body,
    log_run: &mut Option<AuthorizedRun>,
) -> Result<ChatResponse, Rejection> {
    let token = bearer_token(headers).ok_or_else(Rejection::unauthorized)?;
    let authorized = state.authorizer.authorize(token).await.map_err(|error| {
        let rejection = authorize_rejection(error);
        tracing::warn!(
            request_id,
            status = rejection.status.as_u16(),
            kind = rejection.code,
            "llm proxy authorization failed"
        );
        rejection
    })?;
    *log_run = Some(authorized.clone());

    if !content_type_is_json(headers) {
        return Err(Rejection::new(
            StatusCode::UNSUPPORTED_MEDIA_TYPE,
            "unsupported_media_type",
            "content type must be application/json",
        ));
    }

    let runtime = state.runtime_for(&authorized.run.id);
    if runtime.cancel.is_cancelled() {
        return Err(run_cancelled());
    }

    let bytes = read_body(body, state.max_body_bytes).await?;
    let request: ChatRequest = serde_json::from_slice(&bytes).map_err(|error| {
        Rejection::new(
            StatusCode::BAD_REQUEST,
            "invalid_json",
            format!("request body is not a ChatRequest: {error}"),
        )
    })?;
    validate_request(&authorized, &request)?;

    if matches!(authorized.budget_remaining, Some(remaining) if remaining <= 0.0) {
        return Err(Rejection::new(
            StatusCode::PAYMENT_REQUIRED,
            "budget_exceeded",
            "the arena budget is exhausted",
        ));
    }

    {
        let now = Instant::now();
        if !lock(&runtime.bucket).allow(now) {
            return Err(Rejection::new(
                StatusCode::TOO_MANY_REQUESTS,
                "rate_limited",
                "per-run request rate exceeded",
            ));
        }
    }

    let provider = state
        .providers
        .get(&authorized.provider_id)
        .cloned()
        .ok_or_else(|| {
            Rejection::new(
                StatusCode::UNPROCESSABLE_ENTITY,
                "unknown_provider",
                format!(
                    "provider {} is not configured in the llm proxy",
                    authorized.provider_id
                ),
            )
        })?;
    let semaphore = state
        .semaphores
        .get(&authorized.provider_id)
        .cloned()
        .ok_or_else(|| {
            Rejection::new(
                StatusCode::SERVICE_UNAVAILABLE,
                "provider_unavailable",
                "provider concurrency state is missing",
            )
        })?;

    let _permit = tokio::select! {
        biased;
        _ = runtime.cancel.cancelled() => return Err(run_cancelled()),
        acquired = tokio::time::timeout(
            SEMAPHORE_ACQUIRE_TIMEOUT,
            semaphore.acquire_owned(),
        ) => match acquired {
            Ok(Ok(permit)) => permit,
            Ok(Err(_)) => {
                return Err(Rejection::new(
                    StatusCode::SERVICE_UNAVAILABLE,
                    "provider_unavailable",
                    "provider concurrency limit is unavailable",
                ))
            }
            Err(_) => {
                return Err(Rejection::new(
                    StatusCode::SERVICE_UNAVAILABLE,
                    "provider_busy",
                    "timed out waiting for a provider concurrency slot",
                ))
            }
        },
    };

    let call = provider.chat(&request);
    let response = tokio::select! {
        biased;
        _ = runtime.cancel.cancelled() => return Err(run_cancelled()),
        response = call => response,
    };
    response.map_err(Rejection::from_core)
}

fn validate_request(authorized: &AuthorizedRun, request: &ChatRequest) -> Result<(), Rejection> {
    if request.model != authorized.model_id {
        return Err(Rejection::new(
            StatusCode::UNPROCESSABLE_ENTITY,
            "model_mismatch",
            format!(
                "request model {} does not match the run model {}",
                request.model, authorized.model_id
            ),
        ));
    }
    let expected = ReasoningLevel::parse_effort(&authorized.reasoning).ok_or_else(|| {
        Rejection::new(
            StatusCode::UNPROCESSABLE_ENTITY,
            "reasoning_mismatch",
            "the run row has an unknown reasoning level",
        )
    })?;
    if request.reasoning != expected {
        return Err(Rejection::new(
            StatusCode::UNPROCESSABLE_ENTITY,
            "reasoning_mismatch",
            format!(
                "request reasoning {} does not match the run reasoning {}",
                request.reasoning, authorized.reasoning
            ),
        ));
    }
    let cap = authorized.max_output_tokens.min(MAX_REQUEST_TOKENS);
    if request.max_tokens == 0 || request.max_tokens > cap {
        return Err(Rejection::new(
            StatusCode::UNPROCESSABLE_ENTITY,
            "max_tokens_exceeded",
            format!("max_tokens must be between 1 and {cap}"),
        ));
    }
    Ok(())
}

fn authorize_rejection(error: AuthorizeError) -> Rejection {
    match error {
        AuthorizeError::InvalidToken => Rejection::unauthorized(),
        AuthorizeError::RunNotActive => Rejection::new(
            StatusCode::CONFLICT,
            "run_not_active",
            "the run is no longer active",
        ),
        AuthorizeError::Unavailable(_) => Rejection::new(
            StatusCode::SERVICE_UNAVAILABLE,
            "authorization_unavailable",
            "run authorization is temporarily unavailable",
        ),
    }
}

fn run_cancelled() -> Rejection {
    Rejection::new(
        StatusCode::CONFLICT,
        "run_cancelled",
        "the run was cancelled",
    )
}

fn bearer_token(headers: &HeaderMap) -> Option<&str> {
    let value = headers.get(AUTHORIZATION)?.to_str().ok()?.trim();
    let (scheme, token) = value.split_once(' ')?;
    if !scheme.eq_ignore_ascii_case("bearer") {
        return None;
    }
    let token = token.trim();
    (!token.is_empty() && !token.contains(' ')).then_some(token)
}

fn content_type_is_json(headers: &HeaderMap) -> bool {
    headers
        .get(CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.split(';').next())
        .map(|media_type| media_type.trim().eq_ignore_ascii_case("application/json"))
        .unwrap_or(false)
}

async fn read_body(body: Body, limit: usize) -> Result<Bytes, Rejection> {
    let mut collected = Vec::new();
    let mut body = body;
    while let Some(frame) = body.frame().await {
        let frame = frame.map_err(|_| {
            Rejection::new(
                StatusCode::BAD_REQUEST,
                "request_body",
                "could not read the request body",
            )
        })?;
        if let Ok(data) = frame.into_data() {
            if collected.len().saturating_add(data.len()) > limit {
                return Err(Rejection::new(
                    StatusCode::PAYLOAD_TOO_LARGE,
                    "body_too_large",
                    format!("request body exceeds {limit} bytes"),
                ));
            }
            collected.extend_from_slice(&data);
        }
    }
    Ok(Bytes::from(collected))
}

async fn not_found(headers: HeaderMap) -> Response {
    let request_id = request_id(&headers);
    Rejection::new(StatusCode::NOT_FOUND, "not_found", "route not found")
        .into_response_with(&request_id)
}

fn log_request(
    level: tracing::Level,
    request_id: &str,
    run: Option<&AuthorizedRun>,
    status: StatusCode,
    kind: &str,
    elapsed: Duration,
) {
    let duration_ms = u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX);
    match (level, run) {
        (tracing::Level::INFO, Some(run)) => tracing::info!(
            request_id,
            run_id = %run.run.id,
            provider = %run.provider_id,
            model = %run.model_id,
            reasoning = %run.reasoning,
            status = status.as_u16(),
            kind,
            duration_ms,
            "llm proxy request"
        ),
        (_, Some(run)) => tracing::warn!(
            request_id,
            run_id = %run.run.id,
            provider = %run.provider_id,
            model = %run.model_id,
            reasoning = %run.reasoning,
            status = status.as_u16(),
            kind,
            duration_ms,
            "llm proxy request rejected"
        ),
        (_, None) => tracing::warn!(
            request_id,
            status = status.as_u16(),
            kind,
            duration_ms,
            "llm proxy request rejected before authorization"
        ),
    }
}

fn status_for_kind(kind: &str) -> StatusCode {
    match kind {
        "provider_api" | "http_transport" | "response_parsing" => StatusCode::BAD_GATEWAY,
        "timeout" => StatusCode::GATEWAY_TIMEOUT,
        "cancelled" => StatusCode::from_u16(499).unwrap_or(StatusCode::CONFLICT),
        "limit_exceeded" => StatusCode::TOO_MANY_REQUESTS,
        "sandbox_violation" | "sandbox_unavailable" => StatusCode::INTERNAL_SERVER_ERROR,
        "missing_api_key" | "io" | "other" => StatusCode::INTERNAL_SERVER_ERROR,
        _ => StatusCode::INTERNAL_SERVER_ERROR,
    }
}

/// Response body for every proxy rejection.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ErrorEnvelope {
    /// The stable machine-readable failure.
    pub error: ErrorBody,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ErrorBody {
    /// Stable code (`provider_api`, `budget_exceeded`, …); never a secret.
    pub code: String,
    /// Human-readable detail. Logs never include this field.
    pub message: String,
    /// Correlation id from `X-Request-Id` (or a generated UUID).
    #[serde(rename = "requestId", default)]
    pub request_id: String,
}

struct Rejection {
    status: StatusCode,
    code: &'static str,
    message: String,
}

impl Rejection {
    fn new(status: StatusCode, code: &'static str, message: impl Into<String>) -> Self {
        Self {
            status,
            code,
            message: message.into(),
        }
    }

    fn unauthorized() -> Self {
        Self::new(
            StatusCode::UNAUTHORIZED,
            "unauthorized",
            "missing or invalid run token",
        )
    }

    fn from_core(error: CoreError) -> Self {
        Self {
            status: status_for_kind(error.kind()),
            code: error.kind(),
            // An upstream error can quote response text; scrub every
            // registered provider/auth secret before it reaches the worker.
            message: lmhub_core::redact::scrub(&error.to_string()),
        }
    }

    fn into_response_with(self, request_id: &str) -> Response {
        let envelope = ErrorEnvelope {
            error: ErrorBody {
                code: self.code.to_string(),
                message: self.message,
                request_id: request_id.to_string(),
            },
        };
        (self.status, axum::Json(envelope)).into_response()
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::{ExportState, RunStatus};
    use async_trait::async_trait;
    use std::io::Write as _;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[derive(Clone, Default)]
    struct LogBuffer(Arc<Mutex<Vec<u8>>>);

    impl LogBuffer {
        fn contents(&self) -> String {
            String::from_utf8_lossy(&lock(&self.0)).into_owned()
        }
    }

    impl std::io::Write for LogBuffer {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            lock(&self.0).extend_from_slice(bytes);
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

    struct FakeAuthorizer {
        token: String,
        authorized: AuthorizedRun,
    }

    #[async_trait]
    impl RunAuthorizer for FakeAuthorizer {
        async fn authorize(&self, token: &str) -> Result<AuthorizedRun, AuthorizeError> {
            if token == self.token {
                Ok(self.authorized.clone())
            } else {
                Err(AuthorizeError::InvalidToken)
            }
        }
    }

    struct FakeProvider {
        calls: AtomicUsize,
        error: Option<CoreError>,
    }

    #[async_trait]
    impl Provider for FakeProvider {
        fn id(&self) -> &str {
            "fake"
        }
        fn display_name(&self) -> &str {
            "Fake"
        }
        fn provider_type(&self) -> &str {
            "test"
        }
        fn api_key_env(&self) -> &str {
            "FAKE_KEY"
        }
        fn caps(&self) -> lmhub_core::ProviderCaps {
            lmhub_core::ProviderCaps::default()
        }
        async fn list_models_api(&self) -> lmhub_core::Result<Option<Vec<String>>> {
            Ok(None)
        }
        async fn chat(&self, _request: &ChatRequest) -> lmhub_core::Result<ChatResponse> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            if let Some(error) = &self.error {
                return Err(match error {
                    CoreError::Provider(message) => CoreError::Provider(message.clone()),
                    CoreError::Timeout => CoreError::Timeout,
                    other => CoreError::Other(other.to_string()),
                });
            }
            Ok(ChatResponse {
                text: "proxy answer".into(),
                thinking: None,
                tool_calls: Vec::new(),
                usage: lmhub_core::Usage {
                    input_tokens: 10,
                    output_tokens: 2,
                    ..Default::default()
                },
                stop_reason: lmhub_core::StopReason::EndTurn,
                raw_assistant_message: Some(serde_json::json!({"raw": "kept"})),
                warnings: Vec::new(),
                duration_ms: 1,
            })
        }
    }

    fn run() -> Run {
        Run {
            id: "0f1e2d3c-4b5a-6978-8796-a5b4c3d2e1f0".into(),
            arena_id: "5a4b3c2d-1e0f-4a5b-8c7d-9e0f1a2b3c4d".into(),
            export_run_id: "website_2026-12-01T12-00-00-000Z".into(),
            provider_id: "fake".into(),
            model_id: "model-1".into(),
            reasoning: "high".into(),
            max_output_tokens: 1024,
            repetition: 1,
            attempt: 1,
            status: RunStatus::Running,
            agent_status: None,
            build_status: None,
            preview_status: None,
            created_at: "2026-12-01T12:00:00.000Z".into(),
            started_at: Some("2026-12-01T12:00:01.000Z".into()),
            finished_at: None,
            queue_ms: Some(1_000),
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

    fn state(
        token: &str,
        budget_remaining: Option<f64>,
        error: Option<CoreError>,
    ) -> (ProxyState, Arc<FakeProvider>) {
        let provider = Arc::new(FakeProvider {
            calls: AtomicUsize::new(0),
            error,
        });
        let providers: HashMap<String, Arc<dyn Provider>> =
            HashMap::from([("fake".to_string(), provider.clone() as Arc<dyn Provider>)]);
        let authorized = AuthorizedRun {
            provider_id: "fake".into(),
            model_id: "model-1".into(),
            reasoning: "high".into(),
            arena_id: "5a4b3c2d-1e0f-4a5b-8c7d-9e0f1a2b3c4d".into(),
            max_output_tokens: 1024,
            budget_remaining,
            run: run(),
        };
        (
            ProxyState::new(
                providers,
                Arc::new(FakeAuthorizer {
                    token: token.into(),
                    authorized,
                }),
            ),
            provider,
        )
    }

    fn headers(token: &str) -> HeaderMap {
        let mut headers = HeaderMap::new();
        headers.insert(AUTHORIZATION, format!("Bearer {token}").parse().unwrap());
        headers.insert(CONTENT_TYPE, "application/json".parse().unwrap());
        headers
    }

    fn request_body() -> Body {
        let request = ChatRequest::new("model-1", "system prompt that must never be logged")
            .with_reasoning(ReasoningLevel::High)
            .with_max_tokens(128);
        Body::from(serde_json::to_vec(&request).unwrap())
    }

    #[tokio::test]
    async fn readiness_fires_after_the_socket_is_bound_and_secured() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("llm.sock");
        let (proxy_state, _provider) = state("token", None, None);
        let (ready_tx, ready_rx) = oneshot::channel();
        let server_path = path.clone();
        let task = tokio::spawn(async move {
            serve_uds_with_group_and_ready(&server_path, proxy_state, None, Some(ready_tx)).await
        });
        tokio::time::timeout(Duration::from_secs(2), ready_rx)
            .await
            .expect("readiness is signalled")
            .expect("socket bound");
        let metadata = std::fs::metadata(&path).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::{FileTypeExt as _, PermissionsExt as _};
            assert!(metadata.file_type().is_socket());
            assert_eq!(metadata.permissions().mode() & 0o777, 0o660);
        }
        task.abort();
        let _ = task.await;
    }

    #[tokio::test(flavor = "current_thread")]
    async fn proxy_logs_are_metadata_only() {
        let buffer = LogBuffer::default();
        let subscriber = tracing_subscriber::fmt()
            .with_ansi(false)
            .with_writer(buffer.clone())
            .finish();
        let _guard = tracing::subscriber::set_default(subscriber);

        let token = "run-token-that-must-never-be-logged";
        let (state, _provider) = state(token, None, None);
        let response = chat_handler(
            State(state),
            headers(token),
            Body::from(
                serde_json::to_vec(
                    &ChatRequest::new("model-1", "prompt text that must never be logged")
                        .with_reasoning(ReasoningLevel::High)
                        .with_max_tokens(128),
                )
                .unwrap(),
            ),
        )
        .await;
        assert_eq!(response.status(), StatusCode::OK);

        let logs = buffer.contents();
        assert!(logs.contains("llm proxy request"), "{logs}");
        assert!(logs.contains("run_id"), "{logs}");
        assert!(logs.contains("provider"), "{logs}");
        assert!(!logs.contains(token), "{logs}");
        assert!(!logs.contains("prompt text"), "{logs}");
    }

    #[tokio::test(flavor = "current_thread")]
    async fn request_id_is_echoed_on_the_response() {
        let (state, _provider) = state("good-token", None, None);
        let mut headers = headers("good-token");
        headers.insert("x-request-id", HeaderValue::from_static("req-123"));
        let response = chat_handler(State(state), headers, request_body()).await;
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(response.headers().get("x-request-id").unwrap(), "req-123");
    }

    #[test]
    fn unsafe_request_ids_are_replaced() {
        let mut headers = HeaderMap::new();
        headers.insert(
            "x-request-id",
            HeaderValue::from_static("bad id with spaces"),
        );
        let generated = request_id(&headers);
        assert_ne!(generated, "bad id with spaces");
        assert!(Uuid::parse_str(&generated).is_ok());
    }

    #[tokio::test(flavor = "current_thread")]
    async fn rejected_logs_never_include_the_presented_token() {
        let buffer = LogBuffer::default();
        let subscriber = tracing_subscriber::fmt()
            .with_ansi(false)
            .with_writer(buffer.clone())
            .finish();
        let _guard = tracing::subscriber::set_default(subscriber);

        let token = "wrong-token-that-must-never-be-logged";
        let (state, _provider) = state("right-token", None, None);
        let mut headers = headers(token);
        headers.insert("x-request-id", HeaderValue::from_static("req-auth-failure"));
        let response = chat_handler(State(state), headers, request_body()).await;
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
        let logs = buffer.contents();
        assert!(!logs.contains(token), "{logs}");
        assert!(logs.contains("req-auth-failure"), "{logs}");
        assert!(logs.contains("unauthorized"), "{logs}");
    }

    struct HangingProvider;

    #[async_trait]
    impl Provider for HangingProvider {
        fn id(&self) -> &str {
            "fake"
        }
        fn display_name(&self) -> &str {
            "Hanging"
        }
        fn provider_type(&self) -> &str {
            "test"
        }
        fn api_key_env(&self) -> &str {
            "FAKE_KEY"
        }
        fn caps(&self) -> lmhub_core::ProviderCaps {
            lmhub_core::ProviderCaps::default()
        }
        async fn list_models_api(&self) -> lmhub_core::Result<Option<Vec<String>>> {
            Ok(None)
        }
        async fn chat(&self, _request: &ChatRequest) -> lmhub_core::Result<ChatResponse> {
            tokio::time::sleep(Duration::from_secs(60)).await;
            unreachable!("the hanging provider is always cancelled by the test")
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn cancelling_a_run_drops_the_in_flight_provider_call() {
        let providers: HashMap<String, Arc<dyn Provider>> = HashMap::from([(
            "fake".to_string(),
            Arc::new(HangingProvider) as Arc<dyn Provider>,
        )]);
        let authorized = AuthorizedRun {
            provider_id: "fake".into(),
            model_id: "model-1".into(),
            reasoning: "high".into(),
            arena_id: "5a4b3c2d-1e0f-4a5b-8c7d-9e0f1a2b3c4d".into(),
            max_output_tokens: 1024,
            budget_remaining: None,
            run: run(),
        };
        let state = ProxyState::new(
            providers,
            Arc::new(FakeAuthorizer {
                token: "good-token".into(),
                authorized,
            }),
        );
        let run_id = run().id;
        let task_state = state.clone();
        let task = tokio::spawn(async move {
            chat_handler(State(task_state), headers("good-token"), request_body()).await
        });
        tokio::time::sleep(Duration::from_millis(25)).await;
        state.cancel_run(&run_id);
        let response = tokio::time::timeout(Duration::from_secs(2), task)
            .await
            .expect("cancel must interrupt the provider call")
            .unwrap();
        assert_eq!(response.status(), StatusCode::CONFLICT);
    }

    #[test]
    fn rate_bucket_refills_and_rejects_bursts() {
        let mut bucket = RateBucket::new(1);
        let now = Instant::now();
        assert!(bucket.allow(now));
        assert!(!bucket.allow(now));
        assert!(bucket.allow(now + Duration::from_secs(60)));
    }

    #[test]
    fn error_envelope_matches_the_documented_shape() {
        let envelope = ErrorEnvelope {
            error: ErrorBody {
                code: "provider_api".into(),
                message: "boom".into(),
                request_id: "req-1".into(),
            },
        };
        let value = serde_json::to_value(envelope).unwrap();
        assert_eq!(value["error"]["code"], "provider_api");
        assert_eq!(value["error"]["message"], "boom");
        assert_eq!(value["error"]["requestId"], "req-1");
    }

    #[test]
    fn status_mapping_uses_stable_kinds() {
        assert_eq!(status_for_kind("provider_api"), StatusCode::BAD_GATEWAY);
        assert_eq!(status_for_kind("timeout"), StatusCode::GATEWAY_TIMEOUT);
        assert_eq!(
            status_for_kind("limit_exceeded"),
            StatusCode::TOO_MANY_REQUESTS
        );
        assert_eq!(
            status_for_kind("missing_api_key"),
            StatusCode::INTERNAL_SERVER_ERROR
        );
    }

    // Keep the `Write` import used on targets where the fmt subscriber chooses
    // a different writer path; the helper is part of the test contract.
    #[test]
    fn log_buffer_is_a_writer() {
        let mut buffer = LogBuffer::default();
        buffer.write_all(b"x").unwrap();
        assert_eq!(buffer.contents(), "x");
    }
}
