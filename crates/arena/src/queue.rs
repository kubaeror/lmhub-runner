//! Thin Docker/Postgres orchestration for one claimed run.
//!
//! This module intentionally has no dispatcher loop and no HTTP server. The
//! later `arena serve` layer claims runs and calls these functions; keeping the
//! side effects isolated makes crash recovery and integration tests explicit.
//!
//! The lifecycle is:
//!
//! 1. [`launch_claimed`]: create volume/container, start, copy the 0600 spec,
//!    mark the run `running` and record the container identity.
//! 2. [`finish_claimed`]: download the export tree, validate the archive, remove
//!    the container and volume. It does not decide the agent/build result; the
//!    caller maps artifacts and calls `mark_finished`.
//! 3. [`recover`]: adopt labeled running containers; a missing container marks
//!    the run failed so an explicit retry can create a fresh attempt.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::Duration;
use uuid::Uuid;

use crate::db::{ArenaRepository, DbError, RunContainerRef};
use crate::docker::{ContainerHandle, DockerError, DockerRuntime, LaunchSpec, MAX_EXPORT_BYTES};
use crate::types::{Run, RunStatus};

/// Failure raised by queue orchestration. Database and Docker errors keep their
/// typed variants so the API can map them to stable error codes.
#[derive(Debug, thiserror::Error)]
pub enum QueueError {
    #[error(transparent)]
    Db(#[from] DbError),
    #[error(transparent)]
    Docker(#[from] DockerError),
    #[error("run {0} is not in the starting state")]
    NotStarting(String),
    #[error("run {0} has no container reference")]
    MissingContainer(String),
    #[error("run {0} has an invalid UUID")]
    InvalidRunId(String),
    #[error("worker container exited with status {0}")]
    WorkerExit(i64),
    #[error("worker container for run {0} is still running")]
    WorkerStillRunning(String),
}

/// Create and start the container for a run already claimed as `starting`.
///
/// On any failure after the container exists, the container/volume are removed
/// best-effort and the run is marked `failed` (infrastructure) so a retry can
/// create a new attempt. The caller must not launch a run that is not
/// `starting`.
pub async fn launch_claimed(
    repo: &ArenaRepository,
    docker: &DockerRuntime,
    run: &Run,
    spec_bytes: &[u8],
) -> Result<ContainerHandle, QueueError> {
    if run.status != RunStatus::Starting {
        return Err(QueueError::NotStarting(run.id.clone()));
    }
    let run_id = Uuid::parse_str(&run.id).map_err(|_| QueueError::InvalidRunId(run.id.clone()))?;
    let image = docker
        .worker_image()
        .ok_or(QueueError::Docker(DockerError::MissingImage))?;

    let spec = LaunchSpec::new(run.id.clone(), run.arena_id.clone(), image);
    let handle = match docker.create_run(spec).await {
        Ok(handle) => handle,
        Err(error) => {
            mark_failed_best_effort(repo, run_id, "docker_unavailable", &error.to_string()).await;
            return Err(error.into());
        }
    };

    if let Err(error) = docker.start(&handle).await {
        remove_best_effort(docker, &handle).await;
        mark_failed_best_effort(repo, run_id, "container_start", &error.to_string()).await;
        return Err(error.into());
    }

    if let Err(error) = docker.copy_spec(&handle, spec_bytes).await {
        remove_best_effort(docker, &handle).await;
        mark_failed_best_effort(repo, run_id, "spec_copy", &error.to_string()).await;
        return Err(error.into());
    }

    let volume = handle.volume_name.clone().unwrap_or_default();
    match repo
        .mark_running(
            run_id,
            RunContainerRef {
                container_id: &handle.container_id,
                volume_name: &volume,
            },
        )
        .await
    {
        Ok(_) => Ok(handle),
        Err(error) => {
            remove_best_effort(docker, &handle).await;
            Err(error.into())
        }
    }
}

/// Download the finished worker's export tree, then remove its container and
/// volume.
///
/// Returns the local export directory. A non-zero worker exit code is an
/// infrastructure failure (per the worker contract) and marks the run failed;
/// the downloaded artifacts stay on disk for diagnosis.
pub async fn finish_claimed(
    repo: &ArenaRepository,
    docker: &DockerRuntime,
    run: &Run,
    export_root: &Path,
) -> Result<PathBuf, QueueError> {
    let run_id = Uuid::parse_str(&run.id).map_err(|_| QueueError::InvalidRunId(run.id.clone()))?;
    let handle = handle_from_run(run)?;
    let dest = export_root.join(format!("{}-export", run.id));

    // A live container may still be writing; never download a partial tree or
    // remove it out from under the worker. The caller waits for exit first.
    let info = match docker.inspect(&handle).await {
        Ok(info) => info,
        Err(DockerError::ContainerNotFound(_)) => {
            mark_failed_best_effort(
                repo,
                run_id,
                "container_missing",
                "worker container disappeared before the export could be downloaded",
            )
            .await;
            return Err(DockerError::ContainerNotFound(handle.container_name.clone()).into());
        }
        Err(error) => return Err(error.into()),
    };
    if info.running {
        return Err(QueueError::WorkerStillRunning(run.id.clone()));
    }

    let download = docker.download_export(&handle, &dest).await;
    if let Err(error) = docker.remove(&handle).await {
        tracing::warn!(
            run_id = %run.id,
            error = %error,
            "could not remove finished worker container; recovery will retry"
        );
    }

    match download {
        Ok(path) => {
            if let Some(code) = info.exit_code {
                if code != 0 {
                    let message = format!("worker exited with status {code}");
                    mark_failed_best_effort(repo, run_id, "worker_exit", &message).await;
                    return Err(QueueError::WorkerExit(code));
                }
            }
            Ok(path)
        }
        Err(error) => {
            mark_failed_best_effort(repo, run_id, "export_download", &error.to_string()).await;
            Err(error.into())
        }
    }
}

/// Outcome of a startup recovery pass.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct RecoveryReport {
    /// Runs re-attached to a labeled running container.
    pub adopted: Vec<ContainerHandle>,
    /// Runs whose container is gone; each was marked failed (retryable).
    pub failed: Vec<String>,
}

/// Adopt still-running containers by label and fail runs whose container is
/// gone.
///
/// A `starting` run with a live container is promoted to `running` (the process
/// was already started before the backend restarted). Running runs are left as
/// they are.
pub async fn recover(
    repo: &ArenaRepository,
    docker: &DockerRuntime,
) -> Result<RecoveryReport, QueueError> {
    let active = repo.recover().await?;
    let containers = docker.adopt_running().await?;
    let mut by_run: HashMap<String, ContainerHandle> = containers
        .into_iter()
        .map(|handle| (handle.run_id.clone(), handle))
        .collect();

    let mut report = RecoveryReport::default();
    for run in active {
        let run_id =
            Uuid::parse_str(&run.id).map_err(|_| QueueError::InvalidRunId(run.id.clone()))?;
        let Some(handle) = by_run.remove(&run.id) else {
            let result = repo
                .mark_failed(
                    run_id,
                    "container_missing",
                    "container was not running during backend recovery",
                )
                .await;
            match result {
                Ok(_) => report.failed.push(run.id.clone()),
                // The worker may have reached a terminal state while recovery
                // was scanning; that is not a recovery failure.
                Err(DbError::InvalidTransition { .. }) => {}
                Err(error) => return Err(error.into()),
            }
            continue;
        };

        if run.status == RunStatus::Starting {
            let volume = handle
                .volume_name
                .clone()
                .or_else(|| run.volume_name.clone())
                .unwrap_or_default();
            repo.mark_running(
                run_id,
                RunContainerRef {
                    container_id: &handle.container_id,
                    volume_name: &volume,
                },
            )
            .await?;
        }
        report.adopted.push(handle);
    }
    Ok(report)
}

/// Stop a running container (SIGTERM then SIGKILL after `grace`), cancel the
/// run and remove the container/volume.
///
/// The worker traps SIGTERM and still writes terminal artifacts; if it does not
/// exit within the grace period Docker sends SIGKILL.
pub async fn cancel_run(
    repo: &ArenaRepository,
    docker: &DockerRuntime,
    run_id: Uuid,
    grace: Duration,
) -> Result<(), QueueError> {
    let run = repo.get_run(run_id).await?;
    let handle = handle_from_run(&run).ok();
    if let Some(handle) = &handle {
        match docker.stop(handle, grace).await {
            Ok(_) => {}
            Err(DockerError::ContainerNotFound(_)) => {}
            Err(error) => return Err(error.into()),
        }
    }
    let cancelled = repo.cancel_run(run_id).await;
    if let Some(handle) = handle {
        // Remove even when the run reached a terminal state while SIGTERM was
        // in flight; otherwise a finished/cancelled run leaks its volume.
        if let Err(error) = docker.remove(&handle).await {
            tracing::warn!(
                run_id = %run_id,
                error = %error,
                "could not remove cancelled worker container"
            );
        }
    }
    cancelled?;
    Ok(())
}

fn handle_from_run(run: &Run) -> Result<ContainerHandle, QueueError> {
    let container_id = run
        .container_id
        .clone()
        .ok_or_else(|| QueueError::MissingContainer(run.id.clone()))?;
    let volume_name = run
        .volume_name
        .clone()
        .ok_or_else(|| QueueError::MissingContainer(run.id.clone()))?;
    Ok(ContainerHandle {
        container_id: container_id.clone(),
        container_name: format!("arena-run-{}", run.id),
        run_id: run.id.clone(),
        arena_id: run.arena_id.clone(),
        volume_name: Some(volume_name),
    })
}

async fn mark_failed_best_effort(repo: &ArenaRepository, run_id: Uuid, kind: &str, message: &str) {
    match repo.mark_failed(run_id, kind, message).await {
        Ok(_) => {}
        Err(error @ DbError::InvalidTransition { .. }) | Err(error @ DbError::RunNotFound(_)) => {
            tracing::warn!(
                run_id = %run_id,
                error = %error,
                "could not mark run failed after an infrastructure error"
            );
        }
        Err(error) => {
            tracing::warn!(
                run_id = %run_id,
                error = %error,
                "database error while marking run failed"
            );
        }
    }
}

async fn remove_best_effort(docker: &DockerRuntime, handle: &ContainerHandle) {
    if let Err(error) = docker.remove(handle).await {
        tracing::warn!(
            run_id = %handle.run_id,
            error = %error,
            "could not remove failed worker container; recovery will retry"
        );
    }
}

/// Export size cap used by [`finish_claimed`]. Kept public so callers can show
/// the same limit in diagnostics.
pub const FINISH_MAX_EXPORT_BYTES: u64 = MAX_EXPORT_BYTES;
