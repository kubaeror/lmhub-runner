//! `arena serve`: HTTP API + internal Unix-socket LLM proxy + queue dispatcher.
//!
//! Startup order is: recover interrupted runs, bind the API, start the proxy,
//! then spawn the dispatcher workers. Queued runs are claimed and executed by
//! the dispatcher; the API never fabricates progress or a finished run.
//!
//! Startup is fail-closed on purpose: a missing `ARENA_TOKEN`, database URL,
//! object-store credentials, task catalog, provider catalog or Docker daemon is
//! a startup error rather than a half-working service. The public listener
//! always requires the bearer token; there is no unauthenticated mode.

use super::catalog::{CatalogProvider, ModelsDevCatalog};
use super::events::EventHub;
use super::{router, ApiState, ArenaCanceller};
use crate::config::{ArenaConfig, ConfigError};
use crate::db::ArenaRepository;
use crate::dispatcher::{
    ArenaPublisher, Dispatcher, DispatcherRepository, DockerRecovery, DockerRunExecutor,
    ExportPublisher, RecoveryDriver, RunExecutor, SHUTDOWN_JOIN_TIMEOUT,
};
use crate::docker::DockerRuntime;
use crate::llm_proxy::{serve_uds_with_ready, ProxyState, RepositoryAuthorizer};
use crate::publish::{PgIndexLock, RepositoryExportState};
use crate::queue;
use crate::s3::ArenaStores;
use lmhub_core::Provider;
use std::collections::HashMap;
use std::future::IntoFuture;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

/// models.dev cache TTL when the process starts. A stale cache is accepted by
/// the loader; a total miss (no cache, no network) fails startup.
const CATALOG_TTL: Duration = Duration::from_secs(24 * 60 * 60);

/// Upper bound for binding/securing the worker proxy socket before the
/// dispatcher is allowed to launch containers.
const PROXY_READY_TIMEOUT: Duration = Duration::from_secs(30);

#[derive(Debug, thiserror::Error)]
pub enum ServeError {
    #[error("invalid arena configuration: {0}")]
    Config(String),
    #[error("database is not configured or unavailable: {0}")]
    Database(String),
    #[error("object stores are not configured: {0}")]
    Stores(String),
    #[error("catalog is unavailable: {0}")]
    Catalog(String),
    #[error("task catalog is unavailable: {0}")]
    Tasks(String),
    #[error("cannot bind API listener {addr}: {source}")]
    Bind {
        addr: SocketAddr,
        #[source]
        source: std::io::Error,
    },
    #[error("llm proxy failed: {0}")]
    Proxy(String),
    #[error("api server failed: {0}")]
    Api(String),
    #[error("cannot prepare the arena runtime: {0}")]
    Runtime(String),
}

impl From<ConfigError> for ServeError {
    fn from(error: ConfigError) -> Self {
        Self::Config(error.to_string())
    }
}

/// Load configuration from the process environment and run the service.
pub async fn run_from_env() -> Result<(), ServeError> {
    run(ArenaConfig::from_env()).await
}

/// Run the service with an explicit configuration (used by tests/tools).
pub async fn run(config: ArenaConfig) -> Result<(), ServeError> {
    init_logging();
    let prepared = prepare(&config)?;

    // Register every secret before any log line can be emitted. `init()` also
    // scans marker-named env vars; explicit registration covers values such as
    // DATABASE_URL whose name does not contain a marker.
    lmhub_core::redact::register_extra(prepared.token.expose());
    lmhub_core::redact::register_extra(prepared.database_url.expose());
    for secret in [
        config.public_s3.secret_access_key.as_ref(),
        config.minio.secret_access_key.as_ref(),
        config.webhook_secret.as_ref(),
        config.backup_s3.secret_access_key.as_ref(),
        config.provider_keys.openai.as_ref(),
        config.provider_keys.anthropic.as_ref(),
        config.provider_keys.gemini.as_ref(),
    ]
    .into_iter()
    .flatten()
    {
        lmhub_core::redact::register_extra(secret.expose());
    }
    lmhub_core::redact::init();

    let repo = ArenaRepository::connect(prepared.database_url.expose())
        .await
        .map_err(|error| ServeError::Database(error.to_string()))?;
    repo.migrate()
        .await
        .map_err(|error| ServeError::Database(error.to_string()))?;

    let config_dir =
        env_path("LMHUB_CONFIG_DIR").unwrap_or_else(|| PathBuf::from(".config").join("lmhub"));
    let auth_store = Arc::new(Mutex::new(lmhub_core::AuthStore::load(
        lmhub_core::AuthStore::path_for(&config_dir),
    )));
    for secret in auth_store.lock().expect("auth store mutex").all_secrets() {
        lmhub_core::redact::register_extra(&secret);
    }
    lmhub_core::redact::init();

    let providers_dir =
        env_path("LMHUB_PROVIDERS_DIR").unwrap_or_else(|| PathBuf::from("providers"));
    let (registry, provider_errors) =
        lmhub_providers::build_registry(&providers_dir, Arc::clone(&auth_store));
    for error in &provider_errors {
        tracing::warn!(%error, "custom provider skipped");
    }

    let cache_dir = env_path("LMHUB_CACHE_DIR").unwrap_or_else(|| PathBuf::from(".cache/lmhub"));
    let catalog = ModelsDevCatalog::load(&cache_dir, CATALOG_TTL)
        .await
        .map_err(|error| ServeError::Catalog(error.to_string()))?;
    if catalog.providers().is_empty() {
        return Err(ServeError::Catalog(
            "models.dev snapshot contains no providers".into(),
        ));
    }
    let catalog_version = catalog.version().unwrap_or_else(|| "unknown".to_string());

    let tasks_dir = env_path("ARENA_TASKS_DIR").unwrap_or_else(|| PathBuf::from("arena/tasks"));
    if !tasks_dir.is_dir() {
        return Err(ServeError::Tasks(format!(
            "task directory {} does not exist or is not a directory (set ARENA_TASKS_DIR)",
            tasks_dir.display()
        )));
    }
    let loaded_tasks = load_task_catalog(&tasks_dir)?;
    if loaded_tasks == 0 {
        tracing::warn!(
            tasks_dir = %tasks_dir.display(),
            "task directory contains no valid tasks; arena creation will fail until one is added"
        );
    }

    let listener = tokio::net::TcpListener::bind(config.bind)
        .await
        .map_err(|source| ServeError::Bind {
            addr: config.bind,
            source,
        })?;

    let providers: HashMap<String, Arc<dyn Provider>> = registry
        .all()
        .iter()
        .map(|provider| (provider.id().to_string(), Arc::clone(provider)))
        .collect();
    let proxy_state = ProxyState::new(
        providers,
        Arc::new(RepositoryAuthorizer::new(Arc::new(repo.clone()))),
    );

    // Cancelling an arena must stop its running containers and drop any
    // in-flight proxy calls. The dispatcher owns the normal lifecycle; this is
    // the synchronous API side effect.
    let docker = DockerRuntime::connect()
        .await
        .map_err(|error| ServeError::Runtime(format!("cannot connect to Docker: {error}")))?;
    std::fs::create_dir_all(&config.export_root).map_err(|source| {
        ServeError::Runtime(format!(
            "cannot create the arena export directory {}: {source}",
            config.export_root.display()
        ))
    })?;
    let canceller = Arc::new(QueueArenaCanceller {
        repo: repo.clone(),
        docker: docker.clone(),
        export_root: config.export_root.clone(),
        proxy: proxy_state.clone(),
    });

    let catalog: Arc<dyn CatalogProvider> = Arc::new(catalog);
    let stores = ArenaStores::from_config(&config);
    let events = EventHub::default();
    let config = Arc::new(config);
    let index_lock = Arc::new(PgIndexLock::from_repository(&repo));
    let state = ApiState::new(
        Arc::new(repo.clone()),
        stores.clone(),
        Arc::clone(&config),
        prepared.token,
        Arc::clone(&catalog),
        tasks_dir.clone(),
        index_lock.clone(),
    )
    .with_events(events.clone())
    .with_arena_canceller(canceller);

    if let Some(parent) = config.llm_socket.parent() {
        std::fs::create_dir_all(parent).map_err(|source| {
            ServeError::Runtime(format!(
                "cannot create the llm socket directory {}: {source}",
                parent.display()
            ))
        })?;
    }

    tracing::info!(
        bind = %config.bind,
        socket = %config.llm_socket.display(),
        catalog_version = %catalog_version,
        tasks_dir = %tasks_dir.display(),
        providers = registry.all().len(),
        max_concurrent_runs = config.max_concurrent_runs,
        "arena api + llm proxy + dispatcher starting"
    );

    let socket_path = config.llm_socket.clone();
    let (proxy_ready_tx, proxy_ready_rx) = tokio::sync::oneshot::channel();
    let mut proxy_task = tokio::spawn(async move {
        serve_uds_with_ready(&socket_path, proxy_state, proxy_ready_tx).await
    });
    // Do not claim/launch until the worker's only network path exists. A bind
    // failure or a hung bind is a startup error, never a half-working service.
    match tokio::time::timeout(PROXY_READY_TIMEOUT, proxy_ready_rx).await {
        Ok(Ok(())) => {}
        Ok(Err(_)) => {
            return match proxy_task.await {
                Ok(Err(error)) => Err(ServeError::Proxy(error.to_string())),
                _ => Err(ServeError::Proxy(
                    "llm proxy stopped before signalling readiness".into(),
                )),
            };
        }
        Err(_) => {
            proxy_task.abort();
            let _ = proxy_task.await;
            return Err(ServeError::Proxy(format!(
                "llm proxy did not bind within {}s",
                PROXY_READY_TIMEOUT.as_secs()
            )));
        }
    }

    let repo_arc = Arc::new(repo.clone());
    let dispatcher_repo: Arc<dyn DispatcherRepository> = repo_arc.clone();
    let executor: Arc<dyn RunExecutor> = Arc::new(DockerRunExecutor::new(repo_arc, docker.clone()));
    let publisher: Arc<dyn ExportPublisher> = Arc::new(ArenaPublisher::new(
        stores.clone(),
        index_lock,
        Arc::new(RepositoryExportState::new(repo.clone())),
    ));
    let recovery: Arc<dyn RecoveryDriver> = Arc::new(DockerRecovery::new(repo.clone(), docker));
    let dispatcher = Arc::new(Dispatcher::new(
        dispatcher_repo,
        executor,
        publisher,
        recovery,
        catalog,
        Arc::clone(&config),
        tasks_dir.clone(),
        events,
        config.export_root.clone(),
    ));
    let dispatcher_shutdown = CancellationToken::new();
    let mut dispatcher_task = tokio::spawn({
        let dispatcher = Arc::clone(&dispatcher);
        let token = dispatcher_shutdown.clone();
        async move { dispatcher.run(token).await }
    });

    let (shutdown_tx, shutdown_rx) = tokio::sync::oneshot::channel::<()>();
    let api = axum::serve(listener, router(state))
        .with_graceful_shutdown(async move {
            let _ = shutdown_rx.await;
        })
        .into_future();
    tokio::pin!(api);
    let shutdown = shutdown_signal();
    tokio::pin!(shutdown);

    tokio::select! {
        result = &mut api => {
            stop_dispatcher(&mut dispatcher_task, &dispatcher_shutdown).await;
            if proxy_task.is_finished() {
                return finish_finished_proxy(proxy_task).await;
            }
            proxy_task.abort();
            let _ = proxy_task.await;
            result.map_err(|error| ServeError::Api(error.to_string()))?;
            tracing::info!("arena api stopped");
            Ok(())
        }
        result = &mut proxy_task => {
            stop_dispatcher(&mut dispatcher_task, &dispatcher_shutdown).await;
            match result {
                Ok(Ok(())) => Err(ServeError::Proxy("llm proxy exited unexpectedly".into())),
                Ok(Err(error)) => Err(ServeError::Proxy(error.to_string())),
                Err(error) => Err(ServeError::Proxy(format!("llm proxy task failed: {error}"))),
            }
        }
        result = &mut dispatcher_task => {
            // The dispatcher only returns after shutdown; losing it while the
            // API is live means queued runs would never execute.
            match result {
                Ok(()) => Err(ServeError::Runtime("queue dispatcher stopped unexpectedly".into())),
                Err(error) => Err(ServeError::Runtime(format!(
                    "queue dispatcher task failed: {error}"
                ))),
            }
        }
        _ = &mut shutdown => {
            tracing::info!("shutdown signal received; stopping the dispatcher and draining the arena api");
            stop_dispatcher(&mut dispatcher_task, &dispatcher_shutdown).await;
            let _ = shutdown_tx.send(());
            // SSE connections can be long-lived; bound the drain so a client
            // that never disconnects cannot keep the process alive forever.
            let drained = tokio::time::timeout(Duration::from_secs(10), &mut api).await;
            if drained.is_err() {
                tracing::warn!("arena api drain timed out after 10s; closing remaining connections");
            }
            proxy_task.abort();
            let _ = proxy_task.await;
            tracing::info!("arena api stopped");
            Ok(())
        }
    }
}

/// Cancel the dispatcher, give active workers their bounded drain window, then
/// abort as a last resort so a wedged Docker call cannot hang the process.
async fn stop_dispatcher(task: &mut tokio::task::JoinHandle<()>, shutdown: &CancellationToken) {
    shutdown.cancel();
    match tokio::time::timeout(SHUTDOWN_JOIN_TIMEOUT, &mut *task).await {
        Ok(Ok(())) => {}
        Ok(Err(error)) => tracing::error!(%error, "dispatcher task failed during shutdown"),
        Err(_) => {
            tracing::warn!(
                timeout_secs = SHUTDOWN_JOIN_TIMEOUT.as_secs(),
                "dispatcher did not stop in time; aborting it (recovery will adopt containers)"
            );
            task.abort();
            let _ = task.await;
        }
    }
}

#[derive(Debug)]
struct Prepared {
    token: crate::config::SecretString,
    database_url: crate::config::SecretString,
}

/// Production cancel side effects: stop the worker container, recover any
/// terminal artifacts, and cancel in-flight proxy calls. Repeated calls are
/// idempotent; a retry after a stop failure runs the side effects again.
struct QueueArenaCanceller {
    repo: ArenaRepository,
    docker: DockerRuntime,
    export_root: PathBuf,
    proxy: ProxyState,
}

#[async_trait::async_trait]
impl ArenaCanceller for QueueArenaCanceller {
    async fn cancel_runs(&self, arena_id: Uuid, run_ids: &[String]) -> Result<(), String> {
        let mut errors = Vec::new();
        for run_id in run_ids {
            // Cancel the proxy first: even if Docker is unhealthy, an
            // in-flight provider call must be dropped as soon as possible.
            self.proxy.cancel_run(run_id);
            let parsed = match Uuid::parse_str(run_id) {
                Ok(parsed) => parsed,
                Err(_) => {
                    errors.push(format!("run {run_id} is not a valid UUID"));
                    continue;
                }
            };
            match queue::cancel_run(
                &self.repo,
                &self.docker,
                parsed,
                queue::RECOVERY_STOP_GRACE,
                &self.export_root,
            )
            .await
            {
                Ok(_) => tracing::info!(
                    %arena_id,
                    %run_id,
                    "arena cancel stopped the active run container"
                ),
                Err(error) => {
                    tracing::error!(
                        %arena_id,
                        %run_id,
                        %error,
                        "arena cancel could not stop the active run container"
                    );
                    errors.push(format!("run {run_id}: {error}"));
                }
            }
        }
        if errors.is_empty() {
            Ok(())
        } else {
            Err(errors.join("; "))
        }
    }
}

/// Fail startup clearly when a required piece is absent.
fn prepare(config: &ArenaConfig) -> Result<Prepared, ServeError> {
    config.validate()?;
    let token = config
        .arena_token
        .clone()
        .filter(|token| !token.expose().trim().is_empty())
        .ok_or_else(|| ServeError::Config("ARENA_TOKEN is required".into()))?;
    let database_url = config
        .database_url
        .clone()
        .filter(|url| !url.is_empty())
        .ok_or_else(|| ServeError::Database("DATABASE_URL is required".into()))?;
    require_store_config(config)?;
    Ok(Prepared {
        token,
        database_url,
    })
}

fn load_task_catalog(tasks_dir: &Path) -> Result<usize, ServeError> {
    let entries = std::fs::read_dir(tasks_dir).map_err(|error| {
        ServeError::Tasks(format!(
            "cannot read task directory {}: {error}",
            tasks_dir.display()
        ))
    })?;
    let mut valid = 0;
    for entry in entries {
        let entry = entry.map_err(|error| {
            ServeError::Tasks(format!(
                "cannot read task directory {}: {error}",
                tasks_dir.display()
            ))
        })?;
        let path = entry.path();
        if path.extension().and_then(|ext| ext.to_str()) != Some("toml") {
            continue;
        }
        let Some(id) = path.file_stem().and_then(|stem| stem.to_str()) else {
            tracing::warn!(path = %path.display(), "task file has no UTF-8 id");
            continue;
        };
        match crate::tasks::load_task(tasks_dir, id) {
            Ok(_) => valid += 1,
            Err(error) => {
                tracing::warn!(
                    path = %path.display(),
                    %error,
                    "invalid task definition; it will be unavailable through the API"
                );
            }
        }
    }
    tracing::info!(tasks = valid, tasks_dir = %tasks_dir.display(), "task catalog loaded");
    Ok(valid)
}

fn require_store_config(config: &ArenaConfig) -> Result<(), ServeError> {
    if config.public_s3.endpoint.is_none()
        || config.public_s3.access_key_id.is_none()
        || config.public_s3.secret_access_key.is_none()
    {
        return Err(ServeError::Stores(
            "S3_ENDPOINT, S3_ACCESS_KEY_ID and S3_SECRET_ACCESS_KEY are required".into(),
        ));
    }
    if config.minio.endpoint.is_none()
        || config.minio.access_key_id.is_none()
        || config.minio.secret_access_key.is_none()
    {
        return Err(ServeError::Stores(
            "MINIO_ENDPOINT, MINIO_ACCESS_KEY_ID and MINIO_SECRET_ACCESS_KEY are required".into(),
        ));
    }
    Ok(())
}

async fn finish_finished_proxy(
    proxy_task: tokio::task::JoinHandle<Result<(), crate::llm_proxy::ProxyError>>,
) -> Result<(), ServeError> {
    match proxy_task.await {
        Ok(Ok(())) => Err(ServeError::Proxy("llm proxy exited unexpectedly".into())),
        Ok(Err(error)) => Err(ServeError::Proxy(error.to_string())),
        Err(error) => Err(ServeError::Proxy(format!("llm proxy task failed: {error}"))),
    }
}

fn env_path(name: &str) -> Option<PathBuf> {
    std::env::var_os(name)
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
}

fn init_logging() {
    use tracing_subscriber::EnvFilter;
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info"));
    let _ = tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_writer(std::io::stderr)
        .try_init();
}

async fn shutdown_signal() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{signal, SignalKind};
        match signal(SignalKind::terminate()) {
            Ok(mut terminate) => {
                tokio::select! {
                    _ = tokio::signal::ctrl_c() => {}
                    _ = terminate.recv() => {}
                }
            }
            Err(_) => {
                let _ = tokio::signal::ctrl_c().await;
            }
        }
    }
    #[cfg(not(unix))]
    {
        let _ = tokio::signal::ctrl_c().await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    fn config(pairs: &[(&str, &str)]) -> ArenaConfig {
        let map: BTreeMap<String, String> = pairs
            .iter()
            .map(|(key, value)| ((*key).to_string(), (*value).to_string()))
            .collect();
        ArenaConfig::from_map(&map)
    }

    fn complete() -> ArenaConfig {
        config(&[
            ("ARENA_TOKEN", "token-value"),
            ("DATABASE_URL", "postgres://arena:pw@db:5432/lmhub_arena"),
            ("S3_ENDPOINT", "http://seaweedfs:8333"),
            ("S3_ACCESS_KEY_ID", "ak"),
            ("S3_SECRET_ACCESS_KEY", "sk"),
            ("MINIO_ENDPOINT", "http://minio:9000"),
            ("MINIO_ACCESS_KEY_ID", "mak"),
            ("MINIO_SECRET_ACCESS_KEY", "msk"),
        ])
    }

    #[test]
    fn startup_requires_auth_database_and_stores() {
        assert!(prepare(&complete()).is_ok());

        let missing_token = config(&[
            ("DATABASE_URL", "postgres://arena:pw@db:5432/lmhub_arena"),
            ("S3_ENDPOINT", "http://seaweedfs:8333"),
            ("S3_ACCESS_KEY_ID", "ak"),
            ("S3_SECRET_ACCESS_KEY", "sk"),
            ("MINIO_ENDPOINT", "http://minio:9000"),
            ("MINIO_ACCESS_KEY_ID", "mak"),
            ("MINIO_SECRET_ACCESS_KEY", "msk"),
        ]);
        assert!(matches!(
            prepare(&missing_token),
            Err(ServeError::Config(_))
        ));

        let missing_db = config(&[
            ("ARENA_TOKEN", "token-value"),
            ("S3_ENDPOINT", "http://seaweedfs:8333"),
            ("S3_ACCESS_KEY_ID", "ak"),
            ("S3_SECRET_ACCESS_KEY", "sk"),
            ("MINIO_ENDPOINT", "http://minio:9000"),
            ("MINIO_ACCESS_KEY_ID", "mak"),
            ("MINIO_SECRET_ACCESS_KEY", "msk"),
        ]);
        assert!(matches!(prepare(&missing_db), Err(ServeError::Database(_))));

        let missing_store = config(&[
            ("ARENA_TOKEN", "token-value"),
            ("DATABASE_URL", "postgres://arena:pw@db:5432/lmhub_arena"),
        ]);
        assert!(matches!(
            prepare(&missing_store),
            Err(ServeError::Stores(_))
        ));
    }

    #[test]
    fn serve_never_starts_without_a_token() {
        let mut config = complete();
        config.arena_token = None;
        let text = prepare(&config).unwrap_err().to_string();
        assert!(text.contains("ARENA_TOKEN"));

        let mut whitespace = complete();
        whitespace.arena_token = Some(crate::config::SecretString::new("   \t "));
        let text = prepare(&whitespace).unwrap_err().to_string();
        assert!(text.contains("ARENA_TOKEN"));
    }

    #[test]
    fn task_catalog_loads_valid_files_and_reports_a_missing_directory() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("website.toml"),
            r#"
id = "website"
version = 1
build_command = ["pnpm", "build"]
preview_entry = "out/index.html"

[dependencies]
next = "16.4.6"
"#,
        )
        .unwrap();
        std::fs::write(dir.path().join("website.md"), "{{package_json}}").unwrap();
        std::fs::write(dir.path().join("broken.toml"), "not = [valid").unwrap();
        assert_eq!(load_task_catalog(dir.path()).unwrap(), 1);

        let missing = dir.path().join("missing");
        assert!(matches!(
            load_task_catalog(&missing),
            Err(ServeError::Tasks(_))
        ));
    }
}
