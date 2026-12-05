//! Docker container lifecycle for one arena run.
//!
//! The worker container is the only place model-authored code executes, so the
//! creation config is a security boundary, not a convenience:
//!
//! - `--network none`: the worker's only channel is the read-only
//!   `/run/arena/llm.sock` volume.
//! - `--read-only` root filesystem with a tmpfs `/tmp` and a per-run `/work`
//!   volume; the shared pnpm store is mounted inside `/work`.
//! - resource limits (`4 GiB`, 2 CPUs, 512 pids, 4096 nofile, 1 GiB shm).
//! - `cap-drop ALL` plus only `SETUID`/`SETGID`, `no-new-privileges`, and the
//!   socket group.
//! - labels `lmhub.arena.run_id` / `lmhub.arena.arena_id` for crash recovery.
//! - no environment variables at all: provider/S3/DB secrets never reach the
//!   container. The run token arrives only inside the 0600 `spec.json`.
//!
//! Archive downloads are untrusted input. Extraction rejects absolute paths,
//! `..`, symlinks, hard links, devices and FIFOs, and enforces a byte cap.

use bollard::errors::Error as BollardError;
use bollard::models::{
    ContainerCreateBody, ContainerInspectResponse, ContainerSummary, ContainerSummaryStateEnum,
    HostConfig, Mount, MountType, ResourcesUlimits, Volume, VolumeCreateRequest,
};
use bollard::query_parameters::{
    CreateContainerOptionsBuilder, DownloadFromContainerOptionsBuilder,
    ListContainersOptionsBuilder, ListVolumesOptionsBuilder, LogsOptionsBuilder,
    RemoveContainerOptionsBuilder, StopContainerOptionsBuilder, UploadToContainerOptionsBuilder,
};
use bollard::Docker;
use bytes::Bytes;
use futures::StreamExt;
use std::collections::HashMap;
use std::path::{Component, Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::io::AsyncWriteExt;
use uuid::Uuid;

/// Label carrying the internal run UUID. Recovery matches containers on it.
pub const RUN_LABEL: &str = "lmhub.arena.run_id";
/// Label carrying the arena UUID.
pub const ARENA_LABEL: &str = "lmhub.arena.arena_id";

/// Fixed worker spec path inside the per-run `/work` volume.
pub const WORKER_SPEC_PATH: &str = "/work/spec.json";

/// Default command for a production worker container.
///
/// The image entrypoint is `lmhub-runner`, so Docker runs
/// `lmhub-runner arena worker --spec /work/spec.json`. The image also declares
/// this as `CMD`; setting it on the container is defence in depth so a
/// registry/image change can never start the no-argument TUI in a worker.
pub fn production_worker_command() -> Vec<String> {
    vec![
        "arena".to_string(),
        "worker".to_string(),
        "--spec".to_string(),
        WORKER_SPEC_PATH.to_string(),
    ]
}

/// Default shared volume holding the LLM proxy Unix socket (read-only here).
pub const DEFAULT_SOCKET_VOLUME: &str = "arena-llm-sock";
/// Shared pnpm store volume (public package data only).
pub const DEFAULT_PNPM_STORE_VOLUME: &str = "arena-pnpm-store";
/// Group that owns the proxy socket inside the worker image.
pub const DEFAULT_SOCKET_GROUP: &str = "arena-llm";

/// Upper bound for a downloaded export tree. The private artifacts include the
/// source archive and logs; 512 MiB leaves headroom over the plan's 200 MiB
/// preview cap.
pub const MAX_EXPORT_BYTES: u64 = 512 * 1024 * 1024;
/// Tolerated tar framing overhead on top of [`MAX_EXPORT_BYTES`].
const ARCHIVE_OVERHEAD_BYTES: u64 = 64 * 1024 * 1024;

const GIB: i64 = 1024 * 1024 * 1024;

/// Everything needed to create one worker container.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LaunchSpec {
    pub run_id: String,
    pub arena_id: String,
    pub image: String,
    /// Container command (image `CMD` override). Production sets the explicit
    /// worker command via [`LaunchSpec::for_worker`]; Docker tests use a shell
    /// stub via the runtime's worker-command override.
    pub command: Option<Vec<String>>,
    /// Overrides the image's socket group. Tests use a numeric GID because the
    /// stub `node` image has no `arena-llm` group entry.
    pub socket_group: Option<String>,
    pub volume_name: Option<String>,
    /// Overrides the generated `arena-run-<run_id>` name. Used by the duplicate
    /// source recovery test; production leaves it `None`.
    pub container_name: Option<String>,
    /// Test-only: create the `/work` volume without the run labels, modelling
    /// an anonymous volume that is not listed by labeled-volume recovery.
    pub label_volume: Option<bool>,
}

impl LaunchSpec {
    pub fn new(
        run_id: impl Into<String>,
        arena_id: impl Into<String>,
        image: impl Into<String>,
    ) -> Self {
        Self {
            run_id: run_id.into(),
            arena_id: arena_id.into(),
            image: image.into(),
            command: None,
            socket_group: None,
            volume_name: None,
            container_name: None,
            label_volume: None,
        }
    }

    /// Production launch spec: always carries the explicit worker command.
    pub fn for_worker(
        run_id: impl Into<String>,
        arena_id: impl Into<String>,
        image: impl Into<String>,
    ) -> Self {
        let mut spec = Self::new(run_id, arena_id, image);
        spec.command = Some(production_worker_command());
        spec
    }
}

/// A created container plus the volume that backs `/work`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ContainerHandle {
    pub container_id: String,
    pub container_name: String,
    pub run_id: String,
    pub arena_id: String,
    /// `None` when a container is adopted and its `/work` mount cannot be
    /// resolved (for example a hand-created test container).
    pub volume_name: Option<String>,
}

/// One labeled container in any lifecycle state. Recovery must inspect all
/// states: a stopped worker still owns the only copy of its artifacts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LabeledContainer {
    pub handle: ContainerHandle,
    pub state: String,
    pub running: bool,
}

/// One labeled per-run volume, used when its container is already gone.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LabeledVolume {
    pub name: String,
    pub run_id: String,
    pub arena_id: String,
}

/// A volume-recovery helper container. `created` is Docker's Unix-seconds
/// timestamp, used to avoid deleting an in-flight helper.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HelperContainer {
    pub name: String,
    pub created: Option<i64>,
}

/// Default age before an orphaned helper container is eligible for cleanup.
pub const DEFAULT_HELPER_GRACE: Duration = Duration::from_secs(10 * 60);

#[derive(Debug, Clone, PartialEq, Eq)]
struct Fault {
    target: Option<String>,
    message: String,
}

/// Minimal runtime state used for cancellation and recovery decisions.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ContainerInfo {
    pub running: bool,
    pub status: String,
    pub exit_code: Option<i64>,
    pub oom_killed: bool,
}

/// Docker failures. `Debug`/`Display` never contain the spec bytes or run
/// token; bollard errors only describe the daemon response.
#[derive(Debug, thiserror::Error)]
pub enum DockerError {
    #[error("docker client error: {0}")]
    Docker(#[from] BollardError),
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
    #[error("container {0} not found")]
    ContainerNotFound(String),
    #[error("no export artifacts at {0}")]
    ArchiveNotFound(String),
    #[error("no worker image configured (set WORKER_IMAGE)")]
    MissingImage,
    #[error("invalid launch spec: {0}")]
    InvalidSpec(String),
    #[error("unsafe archive entry {0:?} (absolute path, `..`, symlink or special file)")]
    UnsafeArchive(String),
    #[error("archive exceeds the {0}-byte limit")]
    ArchiveTooLarge(u64),
    #[error("download destination {0:?} already exists")]
    DestinationExists(PathBuf),
    #[error("archive entry {path:?} is {size} bytes but only {remaining} remain")]
    EntryTooLarge {
        path: String,
        size: u64,
        remaining: u64,
    },
    #[error("image pull failed: {0}")]
    ImagePull(String),
    #[error("injected Docker failure (test hook): {0}")]
    InjectedStopFailure(String),
    #[error("injected archive download failure (test hook): {0}")]
    InjectedDownloadFailure(String),
}

/// Connected Docker daemon plus worker defaults.
#[derive(Clone)]
pub struct DockerRuntime {
    docker: Docker,
    worker_image: Option<String>,
    worker_command: Option<Vec<String>>,
    socket_volume: String,
    pnpm_store_volume: String,
    socket_group: String,
    helper_grace: Duration,
    /// Test-only switch: makes `stop` fail like a daemon error would, so the
    /// queue's "cancel the DB row even if Docker stop fails" path is testable.
    /// `run_id = None` applies to every run.
    stop_fault: Option<Fault>,
    /// Test-only switch for a transient archive download failure on one
    /// container (not its volume-recovery helper).
    download_fault: Option<Fault>,
}

impl DockerRuntime {
    /// Connect through the standard local Docker defaults (`DOCKER_HOST`,
    /// context, `/var/run/docker.sock`) and negotiate the daemon API version.
    ///
    /// This does not ping the daemon; call [`Self::ping`] (or
    /// [`Self::connect_with_image`] in tests) before using the runtime.
    pub async fn connect() -> Result<Self, DockerError> {
        let docker = Docker::connect_with_local_defaults()?;
        let docker = docker.negotiate_version().await?;
        Ok(Self {
            docker,
            worker_image: env_non_empty("WORKER_IMAGE"),
            // Production always has an explicit command; `launch_claimed`
            // also sets it on the spec so per-run containers do not depend on
            // Docker's image `CMD` falling through to the binary default.
            worker_command: Some(production_worker_command()),
            socket_volume: env_non_empty("ARENA_LLM_SOCKET_VOLUME")
                .unwrap_or_else(|| DEFAULT_SOCKET_VOLUME.to_string()),
            // Coolify prefixes Compose volumes with the application UUID.
            // The backend must hand the same concrete name to worker
            // containers, so deployments override this alongside the socket
            // volume (see docker-compose.deploy.yml).
            pnpm_store_volume: env_non_empty("ARENA_PNPM_STORE_VOLUME")
                .unwrap_or_else(|| DEFAULT_PNPM_STORE_VOLUME.to_string()),
            socket_group: DEFAULT_SOCKET_GROUP.to_string(),
            helper_grace: DEFAULT_HELPER_GRACE,
            stop_fault: None,
            download_fault: None,
        })
    }

    /// Connect and require a specific worker image (integration tests).
    pub async fn connect_with_image(image: impl Into<String>) -> Result<Self, DockerError> {
        let mut runtime = Self::connect().await?;
        runtime.worker_image = Some(image.into());
        Ok(runtime)
    }

    pub fn worker_image(&self) -> Option<&str> {
        self.worker_image.as_deref()
    }

    pub fn with_worker_image(mut self, image: impl Into<String>) -> Self {
        self.worker_image = Some(image.into());
        self
    }

    pub fn socket_group(&self) -> &str {
        &self.socket_group
    }

    pub fn socket_volume(&self) -> &str {
        &self.socket_volume
    }

    pub fn pnpm_store_volume(&self) -> &str {
        &self.pnpm_store_volume
    }

    pub fn with_worker_command(mut self, command: Vec<String>) -> Self {
        self.worker_command = Some(command);
        self
    }

    /// Explicit worker command, when configured. Tests override it with a
    /// shell stub; production keeps [`production_worker_command`].
    pub fn worker_command(&self) -> Option<&[String]> {
        self.worker_command.as_deref()
    }

    pub fn with_socket_group(mut self, group: impl Into<String>) -> Self {
        self.socket_group = group.into();
        self
    }

    pub fn with_socket_volume(mut self, volume: impl Into<String>) -> Self {
        self.socket_volume = volume.into();
        self
    }

    pub fn with_pnpm_store_volume(mut self, volume: impl Into<String>) -> Self {
        self.pnpm_store_volume = volume.into();
        self
    }

    /// Test-only fault injection for the stop path (all runs).
    #[doc(hidden)]
    pub fn with_stop_fault(mut self, message: impl Into<String>) -> Self {
        self.stop_fault = Some(Fault {
            target: None,
            message: message.into(),
        });
        self
    }

    /// Test-only fault injection for one run's stop path.
    #[doc(hidden)]
    pub fn with_stop_fault_for(
        mut self,
        run_id: impl Into<String>,
        message: impl Into<String>,
    ) -> Self {
        self.stop_fault = Some(Fault {
            target: Some(run_id.into()),
            message: message.into(),
        });
        self
    }

    /// Test-only transient archive download failure for one container.
    #[doc(hidden)]
    pub fn with_download_fault_for_container(
        mut self,
        container_name: impl Into<String>,
        message: impl Into<String>,
    ) -> Self {
        self.download_fault = Some(Fault {
            target: Some(container_name.into()),
            message: message.into(),
        });
        self
    }

    /// Age after which an orphaned helper container is eligible for cleanup.
    pub fn with_helper_grace(mut self, grace: Duration) -> Self {
        self.helper_grace = grace;
        self
    }

    /// Raw inspect response. Used by the security tests to assert the exact
    /// container config (network mode, caps, mounts, limits, no env).
    pub async fn inspect_raw(
        &self,
        handle: &ContainerHandle,
    ) -> Result<ContainerInspectResponse, DockerError> {
        match self
            .docker
            .inspect_container(
                &handle.container_name,
                None::<bollard::query_parameters::InspectContainerOptions>,
            )
            .await
        {
            Ok(info) => Ok(info),
            Err(error) if is_not_found(&error) => Err(DockerError::ContainerNotFound(
                handle.container_name.clone(),
            )),
            Err(error) => Err(error.into()),
        }
    }

    pub async fn ping(&self) -> Result<(), DockerError> {
        self.docker.ping().await?;
        Ok(())
    }

    /// Ensure the image exists locally, pulling it when the daemon reports it
    /// missing. Production uses a digest-pinned image; this never silently
    /// substitutes a different tag.
    pub async fn ensure_image(&self, image: &str) -> Result<(), DockerError> {
        match self
            .docker
            .inspect_image(
                image,
                None::<bollard::query_parameters::InspectImageOptions>,
            )
            .await
        {
            Ok(_) => return Ok(()),
            Err(error) if is_not_found(&error) => {}
            Err(error) => return Err(error.into()),
        }
        let options = bollard::query_parameters::CreateImageOptionsBuilder::new()
            .from_image(image)
            .build();
        let mut stream = self.docker.create_image(
            Some(options),
            None,
            None::<bollard::auth::DockerCredentials>,
        );
        while let Some(item) = stream.next().await {
            let info = item?;
            if let Some(detail) = info.error_detail {
                return Err(DockerError::ImagePull(
                    detail
                        .message
                        .unwrap_or_else(|| format!("could not pull {image}")),
                ));
            }
        }
        Ok(())
    }

    /// Create the per-run volume and container. The container is not started.
    pub async fn create_run(&self, spec: LaunchSpec) -> Result<ContainerHandle, DockerError> {
        if spec.run_id.trim().is_empty() || spec.arena_id.trim().is_empty() {
            return Err(DockerError::InvalidSpec(
                "run_id and arena_id must not be empty".into(),
            ));
        }
        if spec.image.trim().is_empty() {
            return Err(DockerError::MissingImage);
        }
        let volume_name = spec
            .volume_name
            .clone()
            .unwrap_or_else(|| format!("arena-work-{}", spec.run_id));
        let container_name = spec
            .container_name
            .clone()
            .unwrap_or_else(|| format!("arena-run-{}", spec.run_id));

        let labels = HashMap::from([
            (RUN_LABEL.to_string(), spec.run_id.clone()),
            (ARENA_LABEL.to_string(), spec.arena_id.clone()),
        ]);
        let volume = VolumeCreateRequest {
            name: Some(volume_name.clone()),
            labels: if spec.label_volume.unwrap_or(true) {
                Some(labels.clone())
            } else {
                None
            },
            ..Default::default()
        };
        self.docker.create_volume(volume).await?;

        let mut cmd = spec.command.clone();
        if cmd.is_none() {
            cmd = self.worker_command.clone();
        }
        let group = spec
            .socket_group
            .clone()
            .unwrap_or_else(|| self.socket_group.clone());

        let config = ContainerCreateBody {
            image: Some(spec.image.clone()),
            cmd,
            labels: Some(labels),
            attach_stdout: Some(true),
            attach_stderr: Some(true),
            // No `env`: provider/S3/DB credentials must never reach a worker.
            host_config: Some(HostConfig {
                network_mode: Some("none".into()),
                readonly_rootfs: Some(true),
                auto_remove: Some(false),
                memory: Some(4 * GIB),
                nano_cpus: Some(2_000_000_000),
                pids_limit: Some(512),
                shm_size: Some(GIB),
                ulimits: Some(vec![ResourcesUlimits {
                    name: Some("nofile".into()),
                    soft: Some(4096),
                    hard: Some(4096),
                }]),
                cap_drop: Some(vec!["ALL".into()]),
                cap_add: Some(vec!["SETUID".into(), "SETGID".into()]),
                group_add: Some(vec![group]),
                security_opt: Some(vec!["no-new-privileges".into()]),
                tmpfs: Some(HashMap::from([(
                    "/tmp".to_string(),
                    "rw,size=1g".to_string(),
                )])),
                mounts: Some(vec![
                    Mount {
                        target: Some("/work".into()),
                        source: Some(volume_name.clone()),
                        typ: Some(MountType::VOLUME),
                        ..Default::default()
                    },
                    Mount {
                        target: Some("/work/.pnpm-store".into()),
                        source: Some(self.pnpm_store_volume.clone()),
                        typ: Some(MountType::VOLUME),
                        ..Default::default()
                    },
                    Mount {
                        target: Some("/run/arena".into()),
                        source: Some(self.socket_volume.clone()),
                        typ: Some(MountType::VOLUME),
                        read_only: Some(true),
                        ..Default::default()
                    },
                ]),
                ..Default::default()
            }),
            ..Default::default()
        };

        let options = CreateContainerOptionsBuilder::new()
            .name(&container_name)
            .build();
        let created = match self.docker.create_container(Some(options), config).await {
            Ok(created) => created,
            Err(error) => {
                let _ = self
                    .docker
                    .remove_volume(
                        &volume_name,
                        None::<bollard::query_parameters::RemoveVolumeOptions>,
                    )
                    .await;
                return Err(error.into());
            }
        };

        Ok(ContainerHandle {
            container_id: created.id,
            container_name,
            run_id: spec.run_id,
            arena_id: spec.arena_id,
            volume_name: Some(volume_name),
        })
    }

    pub async fn start(&self, handle: &ContainerHandle) -> Result<(), DockerError> {
        self.docker
            .start_container(&handle.container_name, None)
            .await?;
        Ok(())
    }

    /// Copy `spec.json` into `/work` with mode 0600 via the archive API.
    ///
    /// The spec is the one place the run token exists in plaintext inside the
    /// container; restrictive mode plus immediate unlink by the worker keeps
    /// the exposure window short.
    pub async fn copy_spec(
        &self,
        handle: &ContainerHandle,
        spec_bytes: &[u8],
    ) -> Result<(), DockerError> {
        let tar = single_file_tar("spec.json", spec_bytes, 0o600)?;
        let options = UploadToContainerOptionsBuilder::new().path("/work").build();
        self.docker
            .upload_to_container(
                &handle.container_name,
                Some(options),
                bollard::body_full(Bytes::from(tar)),
            )
            .await?;
        Ok(())
    }

    /// Stream container stdout/stderr. `follow=false` returns what is buffered
    /// and ends; `follow=true` keeps the stream open for live SSE.
    pub fn logs(
        &self,
        handle: &ContainerHandle,
        follow: bool,
    ) -> impl futures::Stream<Item = Result<String, DockerError>> + '_ {
        let options = LogsOptionsBuilder::new()
            .follow(follow)
            .stdout(true)
            .stderr(true)
            .build();
        self.docker
            .logs(&handle.container_name, Some(options))
            .map(|item| {
                item.map(|output| output.to_string())
                    .map_err(DockerError::from)
            })
    }

    pub async fn collect_logs(&self, handle: &ContainerHandle) -> Result<String, DockerError> {
        let mut stream = self.logs(handle, false);
        let mut collected = String::new();
        while let Some(chunk) = stream.next().await {
            collected.push_str(&chunk?);
        }
        Ok(collected)
    }

    pub async fn inspect(&self, handle: &ContainerHandle) -> Result<ContainerInfo, DockerError> {
        self.inspect_name(&handle.container_name).await
    }

    async fn inspect_name(&self, name: &str) -> Result<ContainerInfo, DockerError> {
        match self
            .docker
            .inspect_container(
                name,
                None::<bollard::query_parameters::InspectContainerOptions>,
            )
            .await
        {
            Ok(info) => Ok(container_info(info)),
            Err(error) if is_not_found(&error) => {
                Err(DockerError::ContainerNotFound(name.to_string()))
            }
            Err(error) => Err(error.into()),
        }
    }

    /// SIGTERM, wait up to `grace`, then SIGKILL (Docker's `stop` semantics).
    pub async fn stop(
        &self,
        handle: &ContainerHandle,
        grace: Duration,
    ) -> Result<ContainerInfo, DockerError> {
        if let Some(fault) = &self.stop_fault {
            let applies = fault
                .target
                .as_deref()
                .is_none_or(|run_id| run_id == handle.run_id);
            if applies {
                return Err(DockerError::InjectedStopFailure(fault.message.clone()));
            }
        }
        let seconds = i32::try_from(grace.as_secs().max(1)).unwrap_or(i32::MAX);
        let options = StopContainerOptionsBuilder::new().t(seconds).build();
        match self
            .docker
            .stop_container(&handle.container_name, Some(options))
            .await
        {
            Ok(_) => {}
            Err(error) if is_not_found(&error) => {
                return Err(DockerError::ContainerNotFound(
                    handle.container_name.clone(),
                ))
            }
            Err(error) => return Err(error.into()),
        }
        self.inspect(handle).await
    }

    /// Remove the container and its per-run volume. Missing resources are
    /// treated as already removed so recovery is idempotent.
    pub async fn remove(&self, handle: &ContainerHandle) -> Result<(), DockerError> {
        let options = RemoveContainerOptionsBuilder::new().force(true).build();
        match self
            .docker
            .remove_container(&handle.container_name, Some(options))
            .await
        {
            Ok(()) => {}
            Err(error) if is_not_found(&error) => {}
            Err(error) => return Err(error.into()),
        }
        if let Some(volume) = &handle.volume_name {
            self.remove_volume(volume).await?;
        }
        Ok(())
    }

    pub async fn remove_volume(&self, volume_name: &str) -> Result<(), DockerError> {
        match self
            .docker
            .remove_volume(
                volume_name,
                None::<bollard::query_parameters::RemoveVolumeOptions>,
            )
            .await
        {
            Ok(()) => Ok(()),
            Err(error) if is_not_found(&error) => Ok(()),
            Err(error) => Err(error.into()),
        }
    }

    /// Every labeled container, in every state (running, created, exited,
    /// restarting, paused).
    ///
    /// Recovery needs stopped/exited containers too: they may still hold the
    /// only copy of the export archive.
    pub async fn list_labeled_containers(&self) -> Result<Vec<LabeledContainer>, DockerError> {
        let mut filters = HashMap::new();
        filters.insert("label".to_string(), vec![RUN_LABEL.to_string()]);
        let options = ListContainersOptionsBuilder::new()
            .all(true)
            .filters(&filters)
            .build();
        let containers = self.docker.list_containers(Some(options)).await?;
        Ok(containers
            .into_iter()
            .filter_map(labeled_from_summary)
            .collect())
    }

    /// Containers currently running with our run label.
    pub async fn adopt_running(&self) -> Result<Vec<ContainerHandle>, DockerError> {
        Ok(self
            .list_labeled_containers()
            .await?
            .into_iter()
            .filter(|container| container.running)
            .map(|container| container.handle)
            .collect())
    }

    /// Helper containers, including their creation timestamp.
    pub async fn list_helpers(&self) -> Result<Vec<HelperContainer>, DockerError> {
        let mut filters = HashMap::new();
        filters.insert(
            "label".to_string(),
            vec!["lmhub.arena.helper=true".to_string()],
        );
        let options = ListContainersOptionsBuilder::new()
            .all(true)
            .filters(&filters)
            .build();
        let containers = self.docker.list_containers(Some(options)).await?;
        Ok(containers
            .into_iter()
            .filter_map(|container| {
                let name = container
                    .names
                    .and_then(|names| names.into_iter().next())
                    .map(|name| name.trim_start_matches('/').to_string())?;
                Some(HelperContainer {
                    name,
                    created: container.created,
                })
            })
            .collect())
    }

    /// Helper container names (kept for diagnostics/tests).
    pub async fn list_helper_containers(&self) -> Result<Vec<String>, DockerError> {
        Ok(self
            .list_helpers()
            .await?
            .into_iter()
            .map(|helper| helper.name)
            .collect())
    }

    /// Remove only helper containers older than [`Self::with_helper_grace`]
    /// (default 10 minutes, configurable for tests).
    ///
    /// This is an age-based safety net: a slow/large export can legitimately
    /// keep a helper alive for minutes, so a concurrent reconciliation must not
    /// kill an in-flight helper. Callers may still remove their own helper
    /// explicitly after a download.
    pub async fn cleanup_helper_containers(&self) -> Result<Vec<String>, DockerError> {
        let now = unix_seconds(SystemTime::now());
        let helpers = self.list_helpers().await?;
        let mut removed = Vec::new();
        for helper in helpers {
            if !helper_is_stale(helper.created, now, self.helper_grace) {
                continue;
            }
            let options = RemoveContainerOptionsBuilder::new().force(true).build();
            match self
                .docker
                .remove_container(&helper.name, Some(options))
                .await
            {
                Ok(()) => removed.push(helper.name),
                Err(error) if is_not_found(&error) => {}
                Err(error) => return Err(error.into()),
            }
        }
        Ok(removed)
    }

    /// Every labeled per-run volume, including volumes whose container is gone.
    pub async fn list_labeled_volumes(&self) -> Result<Vec<LabeledVolume>, DockerError> {
        let mut filters = HashMap::new();
        filters.insert("label".to_string(), vec![RUN_LABEL.to_string()]);
        let options = ListVolumesOptionsBuilder::new().filters(&filters).build();
        let response = self.docker.list_volumes(Some(options)).await?;
        Ok(response
            .volumes
            .unwrap_or_default()
            .into_iter()
            .filter_map(labeled_from_volume)
            .collect())
    }

    /// Remove only the container; the per-run volume is left for reconciliation.
    pub async fn remove_container_only(&self, handle: &ContainerHandle) -> Result<(), DockerError> {
        let options = RemoveContainerOptionsBuilder::new().force(true).build();
        match self
            .docker
            .remove_container(&handle.container_name, Some(options))
            .await
        {
            Ok(()) => Ok(()),
            Err(error) if is_not_found(&error) => Ok(()),
            Err(error) => Err(error.into()),
        }
    }

    pub async fn volume_exists(&self, volume_name: &str) -> Result<bool, DockerError> {
        match self.docker.inspect_volume(volume_name).await {
            Ok(_) => Ok(true),
            Err(error) if is_not_found(&error) => Ok(false),
            Err(error) => Err(error.into()),
        }
    }

    /// Download `/work/artifacts/export` into a new directory.
    ///
    /// `dest` must not exist; the archive download and extraction enforce
    /// [`MAX_EXPORT_BYTES`] and reject every unsafe entry type.
    pub async fn download_export(
        &self,
        handle: &ContainerHandle,
        dest: &Path,
    ) -> Result<PathBuf, DockerError> {
        self.download_archive(handle, "/work/artifacts/export", dest, MAX_EXPORT_BYTES)
            .await
    }

    /// Recover an export from a labeled volume whose container is gone.
    ///
    /// A long-lived helper container mounts the volume read-only at `/work`
    /// and the normal archive validation/cap applies. It is explicitly removed
    /// after the download; `auto_remove` only handles a process crash. Stale
    /// helpers are cleaned up by [`Self::cleanup_helper_containers`] after the
    /// configured grace period, so a slow export is never killed mid-download.
    pub async fn download_export_from_volume(
        &self,
        volume: &LabeledVolume,
        dest: &Path,
    ) -> Result<PathBuf, DockerError> {
        let image = self.worker_image.clone().ok_or(DockerError::MissingImage)?;
        let helper_name = format!("arena-helper-{}", Uuid::new_v4().simple());
        // Deliberately not labeled with RUN_LABEL: a helper must never be
        // mistaken for a worker by a concurrent/repeated recovery scan.
        let labels = HashMap::from([("lmhub.arena.helper".to_string(), "true".to_string())]);
        let config = ContainerCreateBody {
            image: Some(image),
            entrypoint: Some(vec![
                "/bin/sh".into(),
                "-c".into(),
                "while :; do sleep 3600; done".into(),
            ]),
            labels: Some(labels),
            host_config: Some(HostConfig {
                network_mode: Some("none".into()),
                readonly_rootfs: Some(true),
                // Belt and braces: the helper is explicitly removed after the
                // download, but auto-remove prevents a crash from leaking it.
                auto_remove: Some(true),
                memory: Some(256 * 1024 * 1024),
                pids_limit: Some(64),
                cap_drop: Some(vec!["ALL".into()]),
                security_opt: Some(vec!["no-new-privileges".into()]),
                mounts: Some(vec![Mount {
                    target: Some("/work".into()),
                    source: Some(volume.name.clone()),
                    typ: Some(MountType::VOLUME),
                    read_only: Some(true),
                    ..Default::default()
                }]),
                ..Default::default()
            }),
            ..Default::default()
        };
        let options = CreateContainerOptionsBuilder::new()
            .name(&helper_name)
            .build();
        let created = match self.docker.create_container(Some(options), config).await {
            Ok(created) => created,
            Err(error) => return Err(error.into()),
        };
        let handle = ContainerHandle {
            container_id: created.id,
            container_name: helper_name,
            run_id: volume.run_id.clone(),
            arena_id: volume.arena_id.clone(),
            // Do not remove the labeled volume when removing the helper.
            volume_name: None,
        };
        if let Err(error) = self.start(&handle).await {
            let _ = self.remove_container_only(&handle).await;
            return Err(error);
        }
        let result = self
            .download_archive(&handle, "/work/artifacts/export", dest, MAX_EXPORT_BYTES)
            .await;
        if let Err(error) = self.remove_container_only(&handle).await {
            tracing::warn!(
                helper = %handle.container_name,
                error = %error,
                "could not remove volume recovery helper container"
            );
        }
        result
    }

    pub async fn download_archive(
        &self,
        handle: &ContainerHandle,
        container_path: &str,
        dest: &Path,
        max_bytes: u64,
    ) -> Result<PathBuf, DockerError> {
        if let Some(fault) = &self.download_fault {
            let applies = fault
                .target
                .as_deref()
                .is_none_or(|name| name == handle.container_name);
            if applies {
                return Err(DockerError::InjectedDownloadFailure(fault.message.clone()));
            }
        }
        if dest.exists() {
            return Err(DockerError::DestinationExists(dest.to_path_buf()));
        }
        if let Some(parent) = dest.parent() {
            if !parent.as_os_str().is_empty() {
                tokio::fs::create_dir_all(parent).await?;
            }
        }
        let tar_path = dest.with_extension("download.tar");
        let mut file = tokio::fs::File::create(&tar_path).await?;
        let options = DownloadFromContainerOptionsBuilder::new()
            .path(container_path)
            .build();
        let mut stream = self
            .docker
            .download_from_container(&handle.container_name, Some(options));
        let mut downloaded = 0u64;
        let limit = max_bytes.saturating_add(ARCHIVE_OVERHEAD_BYTES);
        while let Some(chunk) = stream.next().await {
            let bytes = match chunk {
                Ok(bytes) => bytes,
                Err(BollardError::DockerResponseServerError {
                    status_code: 404, ..
                }) => {
                    drop(file);
                    let _ = tokio::fs::remove_file(&tar_path).await;
                    return Err(DockerError::ArchiveNotFound(container_path.to_string()));
                }
                Err(error) => {
                    drop(file);
                    let _ = tokio::fs::remove_file(&tar_path).await;
                    return Err(error.into());
                }
            };
            downloaded = downloaded.saturating_add(bytes.len() as u64);
            if downloaded > limit {
                drop(file);
                let _ = tokio::fs::remove_file(&tar_path).await;
                return Err(DockerError::ArchiveTooLarge(max_bytes));
            }
            if let Err(error) = file.write_all(&bytes).await {
                drop(file);
                let _ = tokio::fs::remove_file(&tar_path).await;
                return Err(error.into());
            }
        }
        file.flush().await?;
        drop(file);

        if let Err(error) = tokio::fs::create_dir(dest).await {
            let _ = tokio::fs::remove_file(&tar_path).await;
            return Err(error.into());
        }
        let tar_owned = tar_path.clone();
        let dest_owned = dest.to_path_buf();
        let result = tokio::task::spawn_blocking(move || {
            extract_archive(&tar_owned, &dest_owned, max_bytes)
        })
        .await
        .map_err(|error| DockerError::Io(std::io::Error::other(error)))?;
        let _ = tokio::fs::remove_file(&tar_path).await;
        if let Err(error) = result {
            // A partially extracted or rejected archive is quarantined by
            // removing the local directory; the caller decides whether to
            // remove the container/volume or retry a transient failure.
            let _ = tokio::fs::remove_dir_all(dest).await;
            return Err(error);
        }
        Ok(dest.to_path_buf())
    }
}

fn unix_seconds(now: SystemTime) -> i64 {
    now.duration_since(UNIX_EPOCH)
        .map(|duration| i64::try_from(duration.as_secs()).unwrap_or(i64::MAX))
        .unwrap_or(0)
}

/// A helper is eligible for cleanup only when its creation time is known and
/// older than the grace period. Unknown timestamps are left alone.
fn helper_is_stale(created: Option<i64>, now: i64, grace: Duration) -> bool {
    let Some(created) = created else {
        return false;
    };
    let grace = i64::try_from(grace.as_secs()).unwrap_or(i64::MAX);
    now.saturating_sub(created) > grace
}

fn env_non_empty(name: &str) -> Option<String> {
    std::env::var(name)
        .ok()
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
}

fn is_not_found(error: &BollardError) -> bool {
    matches!(
        error,
        BollardError::DockerResponseServerError {
            status_code: 404,
            ..
        }
    )
}

fn container_info(info: ContainerInspectResponse) -> ContainerInfo {
    let state = info.state.unwrap_or_default();
    ContainerInfo {
        running: state.running.unwrap_or(false),
        status: state
            .status
            .map(|status| status.to_string())
            .unwrap_or_default(),
        exit_code: state.exit_code,
        oom_killed: state.oom_killed.unwrap_or(false),
    }
}

fn labeled_from_summary(summary: ContainerSummary) -> Option<LabeledContainer> {
    let state = summary.state;
    let running = state == Some(ContainerSummaryStateEnum::RUNNING);
    let state = state.map(|state| state.to_string()).unwrap_or_default();
    let handle = handle_from_summary(&summary)?;
    Some(LabeledContainer {
        handle,
        state,
        running,
    })
}

fn handle_from_summary(summary: &ContainerSummary) -> Option<ContainerHandle> {
    let labels = summary.labels.as_ref()?;
    let run_id = labels.get(RUN_LABEL)?.clone();
    let arena_id = labels.get(ARENA_LABEL).cloned().unwrap_or_default();
    let container_name = summary
        .names
        .as_ref()?
        .first()
        .map(|name| name.trim_start_matches('/').to_string())?;
    let volume_name = summary.mounts.as_ref().and_then(|mounts| {
        mounts
            .iter()
            .find(|mount| mount.destination.as_deref() == Some("/work"))
            .and_then(|mount| mount.name.clone())
    });
    Some(ContainerHandle {
        container_id: summary.id.clone().unwrap_or_default(),
        container_name,
        run_id,
        arena_id,
        volume_name,
    })
}

fn labeled_from_volume(volume: Volume) -> Option<LabeledVolume> {
    let run_id = volume.labels.get(RUN_LABEL)?.clone();
    let arena_id = volume.labels.get(ARENA_LABEL).cloned().unwrap_or_default();
    Some(LabeledVolume {
        name: volume.name,
        run_id,
        arena_id,
    })
}

fn single_file_tar(name: &str, data: &[u8], mode: u32) -> Result<Vec<u8>, DockerError> {
    let mut builder = tar::Builder::new(Vec::new());
    let mut header = tar::Header::new_gnu();
    header.set_path(name)?;
    header.set_size(data.len() as u64);
    header.set_mode(mode);
    header.set_uid(0);
    header.set_gid(0);
    header.set_mtime(0);
    header.set_cksum();
    builder.append(&header, data)?;
    builder
        .into_inner()
        .map_err(|error| DockerError::Io(std::io::Error::other(error)))
}

/// Validate a tar entry path before extraction.
///
/// Only plain relative components are accepted. This is deliberately stricter
/// than `tar`'s own containment check: the caller extracts trusted artifacts
/// from an untrusted worker process.
pub fn safe_relative_path(path: &Path) -> Option<PathBuf> {
    if path.is_absolute() {
        return None;
    }
    let mut clean = PathBuf::new();
    for component in path.components() {
        match component {
            Component::Normal(part) if !part.is_empty() => clean.push(part),
            _ => return None,
        }
    }
    if clean.as_os_str().is_empty() {
        None
    } else {
        Some(clean)
    }
}

fn strip_export_prefix(path: PathBuf) -> Option<PathBuf> {
    let mut components = path.components();
    match components.next() {
        Some(Component::Normal(first)) if first == "export" => {
            let rest: PathBuf = components.collect();
            if rest.as_os_str().is_empty() {
                None
            } else {
                Some(rest)
            }
        }
        _ => Some(path),
    }
}

fn extract_archive(tar_path: &Path, dest: &Path, max_bytes: u64) -> Result<(), DockerError> {
    let file = std::fs::File::open(tar_path)?;
    let mut archive = tar::Archive::new(file);
    let mut total = 0u64;
    for entry in archive.entries()? {
        let mut entry = entry?;
        let raw_path = entry.path()?.to_path_buf();
        let Some(relative) = safe_relative_path(&raw_path) else {
            return Err(DockerError::UnsafeArchive(raw_path.display().to_string()));
        };
        let Some(relative) = strip_export_prefix(relative) else {
            continue;
        };
        let kind = entry.header().entry_type();
        if kind.is_symlink() || kind.is_hard_link() || (!kind.is_file() && !kind.is_dir()) {
            return Err(DockerError::UnsafeArchive(relative.display().to_string()));
        }
        // A root-owned setuid/setgid file extracted onto the backend host is
        // never a legitimate benchmark artifact. Reject instead of sanitizing,
        // so a malicious worker cannot hide an escalation attempt.
        if entry.header().mode()? & 0o6000 != 0 {
            return Err(DockerError::UnsafeArchive(format!(
                "{} has setuid/setgid mode",
                relative.display()
            )));
        }
        if kind.is_file() {
            let size = entry.header().size()?;
            let remaining = max_bytes.saturating_sub(total);
            if size > remaining {
                return Err(DockerError::EntryTooLarge {
                    path: relative.display().to_string(),
                    size,
                    remaining,
                });
            }
            total = total.saturating_add(size);
        }
        let target = dest.join(&relative);
        if let Some(parent) = target.parent() {
            std::fs::create_dir_all(parent)?;
        }
        entry.unpack(&target)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    #[test]
    fn safe_relative_paths_reject_traversal_and_absolute_paths() {
        assert!(safe_relative_path(Path::new("public/result.json")).is_some());
        assert!(safe_relative_path(Path::new("../result.json")).is_none());
        assert!(safe_relative_path(Path::new("public/../../result.json")).is_none());
        assert!(safe_relative_path(Path::new("/etc/passwd")).is_none());
        assert!(safe_relative_path(Path::new("./result.json")).is_none());
        assert!(safe_relative_path(Path::new("")).is_none());
    }

    #[test]
    fn single_file_tar_sets_mode_0600_and_exact_name() {
        let tar = single_file_tar("spec.json", b"not-a-real-secret", 0o600).unwrap();
        let mut archive = tar::Archive::new(std::io::Cursor::new(tar));
        let entry = archive.entries().unwrap().next().unwrap().unwrap();
        assert_eq!(entry.path().unwrap().to_str(), Some("spec.json"));
        assert_eq!(entry.header().mode().unwrap(), 0o600);
        assert_eq!(entry.header().size().unwrap(), 17);
    }

    #[test]
    fn extraction_rejects_symlink_entries() {
        let mut builder = tar::Builder::new(Vec::new());
        let mut header = tar::Header::new_gnu();
        header.set_path("export/public/link").unwrap();
        header.set_entry_type(tar::EntryType::Symlink);
        header.set_size(0);
        header.set_mode(0o777);
        header.set_link_name("/etc/passwd").unwrap();
        header.set_cksum();
        builder.append(&header, std::io::empty()).unwrap();
        let tar = builder.into_inner().unwrap();

        let dir = tempfile::tempdir().unwrap();
        let tar_path = dir.path().join("evil.tar");
        let mut file = std::fs::File::create(&tar_path).unwrap();
        file.write_all(&tar).unwrap();
        drop(file);
        let dest = dir.path().join("out");
        std::fs::create_dir(&dest).unwrap();
        let error = extract_archive(&tar_path, &dest, 1024).unwrap_err();
        assert!(matches!(error, DockerError::UnsafeArchive(_)));
        assert!(!dest.join("public/link").exists());
    }

    #[test]
    fn extraction_rejects_setuid_and_setgid_modes() {
        for mode in [0o4755, 0o2755] {
            let mut builder = tar::Builder::new(Vec::new());
            let mut header = tar::Header::new_gnu();
            header.set_path("export/public/tool").unwrap();
            header.set_size(2);
            header.set_mode(mode);
            header.set_cksum();
            builder.append(&header, &b"ok"[..]).unwrap();
            let tar = builder.into_inner().unwrap();

            let dir = tempfile::tempdir().unwrap();
            let tar_path = dir.path().join("modes.tar");
            std::fs::write(&tar_path, &tar).unwrap();
            let dest = dir.path().join("out");
            std::fs::create_dir(&dest).unwrap();
            assert!(matches!(
                extract_archive(&tar_path, &dest, 1024),
                Err(DockerError::UnsafeArchive(_))
            ));
        }
    }

    #[test]
    fn extraction_strips_the_export_directory_and_enforces_the_cap() {
        let mut builder = tar::Builder::new(Vec::new());
        let data = b"ok";
        let mut header = tar::Header::new_gnu();
        header.set_path("export/public/result.json").unwrap();
        header.set_size(data.len() as u64);
        header.set_mode(0o644);
        header.set_cksum();
        builder.append(&header, &data[..]).unwrap();
        let tar = builder.into_inner().unwrap();

        let dir = tempfile::tempdir().unwrap();
        let tar_path = dir.path().join("export.tar");
        std::fs::write(&tar_path, &tar).unwrap();
        let dest = dir.path().join("out");
        std::fs::create_dir(&dest).unwrap();
        extract_archive(&tar_path, &dest, 1024).unwrap();
        assert_eq!(
            std::fs::read(dest.join("public/result.json")).unwrap(),
            b"ok"
        );

        let dest2 = dir.path().join("out2");
        std::fs::create_dir(&dest2).unwrap();
        let error = extract_archive(&tar_path, &dest2, 1).unwrap_err();
        assert!(matches!(error, DockerError::EntryTooLarge { .. }));
    }

    #[test]
    fn helper_cleanup_only_targets_stale_helpers() {
        let grace = Duration::from_secs(600);
        assert!(!helper_is_stale(Some(1_000), 1_000, grace));
        assert!(!helper_is_stale(Some(1_000), 1_599, grace));
        assert!(helper_is_stale(Some(1_000), 1_601, grace));
        assert!(!helper_is_stale(None, 10_000, grace));
    }

    #[test]
    fn container_labels_are_the_recovery_contract() {
        assert_eq!(RUN_LABEL, "lmhub.arena.run_id");
        assert_eq!(ARENA_LABEL, "lmhub.arena.arena_id");
    }

    #[test]
    fn production_launch_spec_names_the_worker_and_spec_path() {
        let spec = LaunchSpec::for_worker("run-1", "arena-1", "image:tag");
        let expected: Vec<String> = ["arena", "worker", "--spec", "/work/spec.json"]
            .into_iter()
            .map(str::to_string)
            .collect();
        assert_eq!(spec.command.as_deref(), Some(expected.as_slice()));
        // This is the command Docker receives; the image entrypoint supplies
        // the leading `lmhub-runner` binary.
        assert_eq!(WORKER_SPEC_PATH, "/work/spec.json");
    }

    #[test]
    fn dockerfile_has_an_explicit_worker_default_command() {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../docker/backend.Dockerfile");
        let text = std::fs::read_to_string(&path).expect("backend Dockerfile is readable");
        assert!(
            text.lines()
                .any(|line| line.trim() == "ENTRYPOINT [\"lmhub-runner\"]"),
            "worker image must keep the lmhub-runner entrypoint"
        );
        assert!(
            text.lines().any(|line| line.trim()
                == "CMD [\"arena\", \"worker\", \"--spec\", \"/work/spec.json\"]"),
            "worker image needs CMD [\"arena\", \"worker\", \"--spec\", \"/work/spec.json\"]"
        );
    }
}
