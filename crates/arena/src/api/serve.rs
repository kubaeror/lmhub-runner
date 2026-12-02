//! `arena serve`: HTTP API + internal Unix-socket LLM proxy.
//!
//! **Scope note:** this starts the API and the proxy only. The queue dispatcher
//! is the next slice; runs created through the API stay `queued` until that
//! dispatcher claims them. `serve` never fabricates progress or a finished run.
//!
//! Startup is fail-closed on purpose: a missing `ARENA_TOKEN`, database URL,
//! object-store credentials, task catalog or provider catalog is a startup
//! error rather than a half-working API. The public listener always requires
//! the bearer token; there is no unauthenticated mode.

use super::catalog::{CatalogProvider, ModelsDevCatalog};
use super::{router, ApiState, ArenaCanceller};
use crate::config::{ArenaConfig, ConfigError};
use crate::db::ArenaRepository;
use crate::docker::DockerRuntime;
use crate::llm_proxy::{serve_uds, ProxyState, RepositoryAuthorizer};
use crate::publish::PgIndexLock;
use crate::queue;
use crate::s3::ArenaStores;
use lmhub_core::Provider;
use std::collections::HashMap;
use std::future::IntoFuture;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use uuid::Uuid;

/// models.dev cache TTL when the process starts. A stale cache is accepted by
/// the loader; a total miss (no cache, no network) fails startup.
const CATALOG_TTL: Duration = Duration::from_secs(24 * 60 * 60);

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

    let stores = ArenaStores::from_config(&config);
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
    // in-flight proxy calls. The queue dispatcher is a later slice, but the
    // cancel path is usable today and must not leave a worker running.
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
        docker,
        export_root: config.export_root.clone(),
        proxy: proxy_state.clone(),
    });

    let state = ApiState::new(
        Arc::new(repo.clone()),
        stores,
        Arc::new(config.clone()),
        prepared.token,
        Arc::new(catalog),
        tasks_dir.clone(),
        Arc::new(PgIndexLock::from_repository(&repo)),
    )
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
        "arena api + llm proxy starting; queue dispatcher is not part of this slice"
    );
    tracing::warn!(
        "queue dispatcher is not running: queued runs stay queued until the dispatch slice lands"
    );

    let socket_path = config.llm_socket.clone();
    let mut proxy_task = tokio::spawn(async move { serve_uds(&socket_path, proxy_state).await });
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
            match result {
                Ok(Ok(())) => Err(ServeError::Proxy("llm proxy exited unexpectedly".into())),
                Ok(Err(error)) => Err(ServeError::Proxy(error.to_string())),
                Err(error) => Err(ServeError::Proxy(format!("llm proxy task failed: {error}"))),
            }
        }
        _ = &mut shutdown => {
            tracing::info!("shutdown signal received; draining the arena api");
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

#[derive(Debug)]
struct Prepared {
    token: crate::config::SecretString,
    database_url: crate::config::SecretString,
}

/// Production cancel side effects: stop the worker container, recover any
/// terminal artifacts, and cancel in-flight proxy calls.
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
