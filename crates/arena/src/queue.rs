//! Thin Docker/Postgres orchestration for one claimed run.
//!
//! This module intentionally has no dispatcher loop and no HTTP server. The
//! `dispatcher` module claims runs and calls these functions; keeping the side
//! effects isolated makes crash recovery and integration tests explicit.
//!
//! The lifecycle is:
//!
//! 1. [`launch_claimed`]: create volume/container, start, copy the 0600 spec,
//!    mark the run `running` and record the container identity.
//! 2. [`finish_claimed`]: download the export tree, then remove the container
//!    and volume. It does not decide the agent/build result; the caller maps
//!    artifacts and calls `mark_finished`.
//! 3. [`recover`]: adopt running containers, recover artifacts from stopped
//!    containers or orphan labeled volumes, and mark only truly missing runs
//!    failed.
//! 4. [`reconcile`]: clean up containers/volumes whose run is already terminal
//!    or no longer exists, downloading pending artifacts first.
//!
//! Artifact safety rule: a container/volume is never removed before its export
//! has been downloaded to a local path the caller owns. If a download fails,
//! the container/volume stays in place for a later recovery attempt.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::time::Duration;
use uuid::Uuid;

use crate::db::{ArenaRepository, DbError, RunContainerRef};
use crate::docker::{
    ContainerHandle, DockerError, DockerRuntime, LabeledContainer, LabeledVolume, LaunchSpec,
    MAX_EXPORT_BYTES,
};
use crate::types::{ExportState, Run, RunStatus};

/// Grace period used when recovery has to stop a terminal-run container.
pub const RECOVERY_STOP_GRACE: Duration = Duration::from_secs(10);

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

/// Export artifacts recovered into a local directory. Batch 5 owns uploading
/// them; this batch only guarantees they are no longer trapped in Docker.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecoveredArtifacts {
    pub run_id: String,
    pub arena_id: String,
    pub path: PathBuf,
    /// True when the container was already gone and a helper container read a
    /// labeled volume instead.
    pub from_volume: bool,
}

/// One per-run error encountered while recovering/reconciling. Transient
/// errors (Docker daemon, IO, stop/removal failures) leave the resources for
/// the next pass; permanent validation errors (`UnsafeArchive`,
/// `ArchiveTooLarge`, `EntryTooLarge`) quarantine the copy by removing it and
/// marking an active run failed with `export_invalid`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ArtifactIssue {
    pub run_id: String,
    pub message: String,
    pub permanent: bool,
}

/// Outcome of a startup recovery pass.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct RecoveryReport {
    /// Runs re-attached to a labeled running container.
    pub adopted: Vec<ContainerHandle>,
    /// Artifacts downloaded from stopped containers or orphan volumes.
    pub recovered: Vec<RecoveredArtifacts>,
    /// Runs where neither a container nor a volume had artifacts.
    pub failed: Vec<String>,
    /// Per-run artifact errors that did not abort the whole pass.
    pub errors: Vec<ArtifactIssue>,
    pub removed_containers: Vec<String>,
    pub removed_volumes: Vec<String>,
}

/// Outcome of the terminal/orphan reconciliation pass.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct ReconcileReport {
    pub recovered: Vec<RecoveredArtifacts>,
    pub errors: Vec<ArtifactIssue>,
    pub removed_containers: Vec<String>,
    pub removed_volumes: Vec<String>,
}

impl ReconcileReport {
    fn merge_into(self, report: &mut RecoveryReport) {
        report.recovered.extend(self.recovered);
        report.errors.extend(self.errors);
        report.removed_containers.extend(self.removed_containers);
        report.removed_volumes.extend(self.removed_volumes);
        report.removed_containers.sort();
        report.removed_containers.dedup();
        report.removed_volumes.sort();
        report.removed_volumes.dedup();
    }
}

/// Result of an idempotent cancellation.
#[derive(Debug, Clone, PartialEq)]
pub struct CancelReport {
    pub run: Run,
    /// Downloaded terminal artifacts, when the worker left any behind.
    pub exported: Option<PathBuf>,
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

    let spec = {
        let mut spec = LaunchSpec::for_worker(run.id.clone(), run.arena_id.clone(), image);
        // Integration tests replace this with a shell stub; production always
        // keeps the explicit `arena worker --spec /work/spec.json` command.
        if let Some(command) = docker.worker_command() {
            spec.command = Some(command.to_vec());
        }
        spec
    };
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

/// Downloaded export plus the worker's exit code.
///
/// The dispatcher must see the terminal artifacts even when a worker exits
/// non-zero after writing them (for example a build infrastructure error or a
/// SIGTERM during shutdown). It maps the result itself; [`finish_claimed`]
/// keeps the older strict "non-zero is infrastructure" contract.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FinishedExport {
    pub path: PathBuf,
    pub exit_code: Option<i64>,
}

/// Download a finished worker's export tree and remove its container/volume.
///
/// The run is *not* failed on a non-zero exit code: the caller decides whether
/// the downloaded result is a benchmark result or an infrastructure failure.
/// On a download failure the container/volume are deliberately left in place so
/// a later recovery attempt cannot lose the only artifact copy.
pub async fn finish_claimed_export(
    repo: &ArenaRepository,
    docker: &DockerRuntime,
    run: &Run,
    export_root: &Path,
) -> Result<FinishedExport, QueueError> {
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

    let path = match docker.download_export(&handle, &dest).await {
        Ok(path) => path,
        Err(error) => {
            if permanent_artifact_error(&error) {
                // A malformed/oversized archive cannot become valid on retry.
                mark_failed_best_effort(repo, run_id, "export_invalid", &error.to_string()).await;
                if let Err(remove_error) = docker.remove(&handle).await {
                    tracing::warn!(
                        run_id = %run.id,
                        error = %remove_error,
                        "could not quarantine invalid export container/volume"
                    );
                }
            } else {
                mark_failed_best_effort(repo, run_id, "export_download", &error.to_string()).await;
                // Critical: keep the container and volume. They are the only copy.
            }
            return Err(error.into());
        }
    };

    if let Err(error) = docker.remove(&handle).await {
        tracing::warn!(
            run_id = %run.id,
            error = %error,
            "container/volume cleanup failed after export download; reconciliation will remove them"
        );
    }
    Ok(FinishedExport {
        path,
        exit_code: info.exit_code,
    })
}

/// Download the finished worker's export tree, then remove its container and
/// volume.
///
/// The removal happens only after the archive downloaded successfully. On a
/// download failure the run is marked failed with `export_download` and the
/// container/volume are deliberately left in place so recovery can retry
/// without losing the only artifact copy.
///
/// Returns the local export directory. A non-zero worker exit code is an
/// infrastructure failure (per the worker contract) and marks the run failed;
/// the downloaded artifacts stay on disk for diagnosis.
///
/// If the container itself has disappeared, this marks the run failed and does
/// not attempt volume recovery; a surviving labeled volume is left to
/// [`recover`]/[`reconcile`].
pub async fn finish_claimed(
    repo: &ArenaRepository,
    docker: &DockerRuntime,
    run: &Run,
    export_root: &Path,
) -> Result<PathBuf, QueueError> {
    let finished = finish_claimed_export(repo, docker, run, export_root).await?;
    if let Some(code) = finished.exit_code {
        if code != 0 {
            let message = format!("worker exited with status {code}");
            let run_id =
                Uuid::parse_str(&run.id).map_err(|_| QueueError::InvalidRunId(run.id.clone()))?;
            mark_failed_best_effort(repo, run_id, "worker_exit", &message).await;
            return Err(QueueError::WorkerExit(code));
        }
    }
    Ok(finished.path)
}

/// Adopt running containers and recover artifacts from stopped containers or
/// orphan volumes, then reconcile terminal/orphan resources.
///
/// `export_root` must be a writable directory (normally per-process or per-run
/// storage). Every recovered path is returned in the report; Batch 5 uploads
/// them and only then marks the run finished.
///
/// Residual boundaries:
/// - multiple sources can yield multiple local copies for one run/volume;
///   Batch 5 owns deduplication by run/volume identity;
/// - per-run artifact/stop/removal errors are collected in
///   [`RecoveryReport::errors`] and the pass continues;
/// - DB and Docker *list* failures still propagate (the pass cannot make a safe
///   decision without them).
pub async fn recover(
    repo: &ArenaRepository,
    docker: &DockerRuntime,
    export_root: &Path,
) -> Result<RecoveryReport, QueueError> {
    let active = repo.recover().await?;
    let mut containers = group_containers(docker.list_labeled_containers().await?);
    let mut volumes = group_volumes(docker.list_labeled_volumes().await?);
    let mut report = RecoveryReport::default();

    for run in active {
        let run_id =
            Uuid::parse_str(&run.id).map_err(|_| QueueError::InvalidRunId(run.id.clone()))?;
        let run_containers = containers.remove(&run.id).unwrap_or_default();
        let run_volumes = volumes.remove(&run.id).unwrap_or_default();

        if let Some(running) = run_containers.iter().find(|container| container.running) {
            if run.status == RunStatus::Starting {
                let volume = running
                    .handle
                    .volume_name
                    .clone()
                    .or_else(|| run.volume_name.clone())
                    .unwrap_or_default();
                repo.mark_running(
                    run_id,
                    RunContainerRef {
                        container_id: &running.handle.container_id,
                        volume_name: &volume,
                    },
                )
                .await?;
            }
            report.adopted.push(running.handle.clone());

            // Duplicate stopped containers for the same run still hold
            // artifacts; recover them before cleaning up. A bad duplicate must
            // not abort recovery of the adopted running container.
            for container in run_containers.iter().filter(|container| !container.running) {
                match download_container_artifacts(
                    docker,
                    &container.handle,
                    Some(&run),
                    export_root,
                )
                .await
                {
                    Ok(Some(path)) => report.recovered.push(recovered(&run, path, false)),
                    Ok(None) => {}
                    Err(error) => {
                        let permanent = permanent_artifact_error(&error);
                        record_issue(&mut report, &run.id, &error.to_string(), permanent);
                        if !permanent {
                            continue;
                        }
                    }
                }
                remove_container(docker, &container.handle, &mut report).await?;
            }
            continue;
        }

        let mut recovered_sources: Vec<(PathBuf, bool)> = Vec::new();
        let mut first_container: Option<&LabeledContainer> = None;
        let mut first_started_container: Option<&LabeledContainer> = None;
        let mut first_volume: Option<&LabeledVolume> = None;
        let mut keep_containers: HashSet<String> = HashSet::new();
        let mut keep_volumes: HashSet<String> = HashSet::new();
        let mut had_permanent = false;
        let mut had_transient = false;

        // Evaluate every source. A good container must not hide a bad volume,
        // and a transient container must keep both itself and its volume.
        for container in &run_containers {
            match download_container_artifacts(docker, &container.handle, Some(&run), export_root)
                .await
            {
                Ok(Some(path)) => {
                    if first_container.is_none() {
                        first_container = Some(container);
                    }
                    if first_started_container.is_none() && container_started(container) {
                        first_started_container = Some(container);
                    }
                    recovered_sources.push((path, false));
                }
                Ok(None) => {}
                Err(error) => {
                    let permanent = permanent_artifact_error(&error);
                    record_issue(&mut report, &run.id, &error.to_string(), permanent);
                    if permanent {
                        had_permanent = true;
                    } else {
                        had_transient = true;
                        keep_containers.insert(container.handle.container_name.clone());
                        if let Some(volume) = container
                            .handle
                            .volume_name
                            .clone()
                            .or_else(|| run.volume_name.clone())
                        {
                            keep_volumes.insert(volume);
                        }
                    }
                }
            }
        }
        for volume in &run_volumes {
            match download_volume_artifacts(docker, volume, Some(&run), export_root).await {
                Ok(Some(path)) => {
                    if first_volume.is_none() {
                        first_volume = Some(volume);
                    }
                    recovered_sources.push((path, true));
                }
                Ok(None) => {}
                Err(error) => {
                    let permanent = permanent_artifact_error(&error);
                    record_issue(&mut report, &run.id, &error.to_string(), permanent);
                    if permanent {
                        had_permanent = true;
                        // The volume's own archive is invalid; do not let a
                        // transient container keep a permanently bad volume.
                        // Docker cannot remove an in-use volume, so the
                        // container holding it is quarantined with it.
                        keep_volumes.remove(&volume.name);
                        for container in &run_containers {
                            if container.handle.volume_name.as_deref() == Some(volume.name.as_str())
                            {
                                keep_containers.remove(&container.handle.container_name);
                            }
                        }
                    } else {
                        had_transient = true;
                        keep_volumes.insert(volume.name.clone());
                    }
                }
            }
        }

        for (path, from_volume) in &recovered_sources {
            report
                .recovered
                .push(recovered(&run, path.clone(), *from_volume));
        }

        if !recovered_sources.is_empty() {
            if run.status == RunStatus::Starting {
                if let Some(container) = first_started_container {
                    let volume = container
                        .handle
                        .volume_name
                        .clone()
                        .or_else(|| run.volume_name.clone())
                        .unwrap_or_default();
                    repo.mark_running(
                        run_id,
                        RunContainerRef {
                            container_id: &container.handle.container_id,
                            volume_name: &volume,
                        },
                    )
                    .await?;
                } else if let Some(volume) = first_volume {
                    repo.mark_running_recovered(run_id, &volume.name).await?;
                } else if let Some(container) = first_container {
                    // Created/never-started source with an anonymous volume:
                    // no labeled volume is available, but the container's
                    // /work volume can still carry the artifacts.
                    if let Some(volume) = &container.handle.volume_name {
                        repo.mark_running_recovered(run_id, volume).await?;
                    }
                }
            }
        } else if had_transient {
            // Keep transient sources; quarantine permanent/empty sources for
            // this pass, but do not terminalize the run.
            cleanup_sources(
                docker,
                &run,
                &run_containers,
                &run_volumes,
                &keep_containers,
                &keep_volumes,
                &mut report,
            )
            .await;
            continue;
        } else if had_permanent {
            mark_failed_best_effort(repo, run_id, "export_invalid", "invalid export archive").await;
        } else {
            let result = repo
                .mark_failed(
                    run_id,
                    "container_missing",
                    "container and volume were missing during backend recovery",
                )
                .await;
            match result {
                Ok(_) => report.failed.push(run.id.clone()),
                // The worker may have reached a terminal state while recovery
                // was scanning; that is not a recovery failure.
                Err(DbError::InvalidTransition { .. }) => {}
                Err(error) => return Err(error.into()),
            }
        }

        cleanup_sources(
            docker,
            &run,
            &run_containers,
            &run_volumes,
            &keep_containers,
            &keep_volumes,
            &mut report,
        )
        .await;
    }

    let cleanup = reconcile_inner(repo, docker, export_root).await?;
    cleanup.merge_into(&mut report);
    Ok(report)
}

/// Remove containers/volumes whose run is terminal or missing, downloading any
/// pending artifacts first.
pub async fn reconcile(
    repo: &ArenaRepository,
    docker: &DockerRuntime,
    export_root: &Path,
) -> Result<ReconcileReport, QueueError> {
    reconcile_inner(repo, docker, export_root).await
}

async fn reconcile_inner(
    repo: &ArenaRepository,
    docker: &DockerRuntime,
    export_root: &Path,
) -> Result<ReconcileReport, QueueError> {
    if let Err(error) = docker.cleanup_helper_containers().await {
        tracing::warn!(
            error = %error,
            "could not clean up leftover volume recovery helpers"
        );
    }
    let containers = docker.list_labeled_containers().await?;
    let volumes = docker.list_labeled_volumes().await?;
    let mut report = ReconcileReport::default();

    for container in containers {
        let run = match lookup_run(repo, &container.handle.run_id).await {
            Ok(run) => run,
            Err(error) => {
                record_issue(
                    &mut report,
                    &container.handle.run_id,
                    &error.to_string(),
                    false,
                );
                continue;
            }
        };
        let Some(run) = run else {
            // The container outlived its DB row. Recover whatever it has, then
            // remove both container and volume.
            if container.running {
                match docker.stop(&container.handle, RECOVERY_STOP_GRACE).await {
                    Ok(_) => {}
                    Err(DockerError::ContainerNotFound(_)) => {}
                    Err(error) => {
                        record_issue(
                            &mut report,
                            &container.handle.run_id,
                            &error.to_string(),
                            false,
                        );
                        continue;
                    }
                }
            }
            let mut transient = false;
            match download_container_artifacts(docker, &container.handle, None, export_root).await {
                Ok(Some(path)) => report.recovered.push(RecoveredArtifacts {
                    run_id: container.handle.run_id.clone(),
                    arena_id: container.handle.arena_id.clone(),
                    path,
                    from_volume: false,
                }),
                Ok(None) => {}
                Err(error) => {
                    let permanent = permanent_artifact_error(&error);
                    record_issue(
                        &mut report,
                        &container.handle.run_id,
                        &error.to_string(),
                        permanent,
                    );
                    transient = !permanent;
                }
            }
            if transient {
                continue;
            }
            if let Err(error) = remove_container(docker, &container.handle, &mut report).await {
                record_issue(
                    &mut report,
                    &container.handle.run_id,
                    &error.to_string(),
                    false,
                );
            }
            continue;
        };
        if run_is_active(run.status) {
            continue;
        }

        let persisted = matches!(
            run.export_state,
            ExportState::Uploaded | ExportState::Indexed
        );
        if container.running {
            match docker.stop(&container.handle, RECOVERY_STOP_GRACE).await {
                Ok(_) => {}
                Err(DockerError::ContainerNotFound(_)) => {}
                Err(error) => {
                    record_issue(&mut report, &run.id, &error.to_string(), false);
                    continue;
                }
            }
        }
        let mut transient = false;
        if !persisted {
            match download_container_artifacts(docker, &container.handle, Some(&run), export_root)
                .await
            {
                Ok(Some(path)) => report.recovered.push(recovered(&run, path, false)),
                Ok(None) => {}
                Err(error) => {
                    let permanent = permanent_artifact_error(&error);
                    record_issue(&mut report, &run.id, &error.to_string(), permanent);
                    transient = !permanent;
                }
            }
        }
        if transient {
            continue;
        }
        if let Err(error) = remove_container(docker, &container.handle, &mut report).await {
            record_issue(&mut report, &run.id, &error.to_string(), false);
        }
    }

    for volume in volumes {
        if report.removed_volumes.contains(&volume.name) {
            continue;
        }
        let run = match lookup_run(repo, &volume.run_id).await {
            Ok(run) => run,
            Err(error) => {
                record_issue(&mut report, &volume.run_id, &error.to_string(), false);
                continue;
            }
        };
        if let Some(run) = &run {
            if run_is_active(run.status) {
                continue;
            }
            if matches!(
                run.export_state,
                ExportState::Uploaded | ExportState::Indexed
            ) {
                if let Err(error) = remove_volume(docker, &volume, &mut report).await {
                    record_issue(&mut report, &volume.run_id, &error.to_string(), false);
                }
                continue;
            }
        }
        // Missing run or pending export: recover before removing the volume,
        // unless a container for the same run already yielded a local copy.
        let already_recovered = report
            .recovered
            .iter()
            .any(|artifacts| artifacts.run_id == volume.run_id);
        let mut transient = false;
        if !already_recovered {
            match download_volume_artifacts(docker, &volume, run.as_ref(), export_root).await {
                Ok(Some(path)) => match &run {
                    Some(run) => report.recovered.push(recovered(run, path, true)),
                    None => report.recovered.push(RecoveredArtifacts {
                        run_id: volume.run_id.clone(),
                        arena_id: volume.arena_id.clone(),
                        path,
                        from_volume: true,
                    }),
                },
                Ok(None) => {}
                Err(error) => {
                    let permanent = permanent_artifact_error(&error);
                    record_issue(&mut report, &volume.run_id, &error.to_string(), permanent);
                    transient = !permanent;
                }
            }
        }
        if transient {
            continue;
        }
        if let Err(error) = remove_volume(docker, &volume, &mut report).await {
            record_issue(&mut report, &volume.run_id, &error.to_string(), false);
        }
    }

    report.removed_containers.sort();
    report.removed_containers.dedup();
    report.removed_volumes.sort();
    report.removed_volumes.dedup();
    Ok(report)
}

/// Stop a running container (SIGTERM then SIGKILL after `grace`), cancel the
/// run, download any terminal artifacts, then remove the container/volume.
///
/// The DB cancellation is attempted even when stopping the container fails, so
/// a provider/agent run cannot remain valid just because Docker is unhealthy.
/// A run that finished while SIGTERM was in flight is treated as already
/// terminal: its export is downloaded before cleanup. Repeating the call is
/// safe.
pub async fn cancel_run(
    repo: &ArenaRepository,
    docker: &DockerRuntime,
    run_id: Uuid,
    grace: Duration,
    export_root: &Path,
) -> Result<CancelReport, QueueError> {
    let run = repo.get_run(run_id).await?;
    let handle = handle_from_run(&run).ok();

    let mut stop_error: Option<DockerError> = None;
    if let Some(handle) = &handle {
        match docker.stop(handle, grace).await {
            Ok(_) => {}
            Err(DockerError::ContainerNotFound(_)) => {}
            Err(error) => stop_error = Some(error),
        }
    }

    let cancel_result = repo.cancel_run(run_id).await;
    let run = match cancel_result {
        Ok(run) => run,
        Err(DbError::InvalidTransition { .. }) => repo.get_run(run_id).await?,
        Err(error) => return Err(error.into()),
    };

    // If stop reported an error but the worker nevertheless exited, continue
    // with artifact collection. If it is still running, leave everything in
    // place for reconciliation after the DB has been cancelled.
    if let Some(error) = stop_error {
        if let Some(handle) = &handle {
            match docker.inspect(handle).await {
                Ok(info) if !info.running => {}
                _ => return Err(error.into()),
            }
        }
    }

    let volume = run
        .volume_name
        .as_deref()
        .filter(|name| !name.is_empty())
        .map(|name| LabeledVolume {
            name: name.to_string(),
            run_id: run.id.clone(),
            arena_id: run.arena_id.clone(),
        });

    let mut exported = None;
    let mut container_transient: Option<DockerError> = None;
    if let Some(handle) = &handle {
        let dest = export_recovery_path(export_root, &run.id, "cancel");
        match docker.download_export(handle, &dest).await {
            Ok(path) => exported = Some(path),
            Err(DockerError::ArchiveNotFound(_)) => {}
            Err(error) if permanent_artifact_error(&error) => {
                tracing::warn!(
                    run_id = %run_id,
                    error = %error,
                    "quarantining invalid container export after cancel"
                );
            }
            Err(error) => {
                tracing::warn!(
                    run_id = %run_id,
                    error = %error,
                    "transient container export failure after cancel"
                );
                container_transient = Some(error);
            }
        }
    }

    let mut volume_transient: Option<DockerError> = None;
    let mut volume_permanent = false;
    let mut volume_empty = false;
    let mut volume_present = false;
    if exported.is_none() {
        if let Some(volume) = &volume {
            if docker.volume_exists(&volume.name).await? {
                volume_present = true;
                let dest = export_recovery_path(export_root, &run.id, "cancel-volume");
                match docker.download_export_from_volume(volume, &dest).await {
                    Ok(path) => exported = Some(path),
                    // An existing volume with no export is empty, not a
                    // transient failure: remove it and keep the cancel result
                    // consistent.
                    Err(DockerError::ArchiveNotFound(_)) => {
                        volume_empty = true;
                    }
                    Err(error) if permanent_artifact_error(&error) => {
                        tracing::warn!(
                            run_id = %run_id,
                            error = %error,
                            "quarantining invalid volume export after cancel"
                        );
                        volume_permanent = true;
                    }
                    Err(error) => {
                        tracing::warn!(
                            run_id = %run_id,
                            error = %error,
                            "transient volume export failure after cancel"
                        );
                        volume_transient = Some(error);
                    }
                }
            }
        }
    }

    // A container whose volume is permanently invalid or empty must be
    // quarantined with it; Docker cannot remove an in-use volume.
    let keep_container =
        exported.is_none() && container_transient.is_some() && !volume_permanent && !volume_empty;
    let keep_volume = exported.is_none() && volume_transient.is_some();

    // Quarantine permanent sources independently; retain transient ones.
    if let Some(handle) = &handle {
        if keep_container {
            if volume_present && !keep_volume {
                if let Some(volume) = &volume {
                    if let Err(error) = docker.remove_volume(&volume.name).await {
                        tracing::warn!(
                            run_id = %run_id,
                            error = %error,
                            "could not remove permanent volume after cancel"
                        );
                    }
                }
            }
        } else if keep_volume {
            if let Err(error) = docker.remove_container_only(handle).await {
                tracing::warn!(
                    run_id = %run_id,
                    error = %error,
                    "could not quarantine permanent container after cancel"
                );
            }
        } else if let Err(error) = docker.remove(handle).await {
            tracing::warn!(
                run_id = %run_id,
                error = %error,
                "container/volume cleanup failed after cancel; reconciliation will remove them"
            );
        }
    }
    if volume_present && !keep_volume {
        if let Some(volume) = &volume {
            if let Err(error) = docker.remove_volume(&volume.name).await {
                tracing::warn!(
                    run_id = %run_id,
                    error = %error,
                    "volume cleanup failed after cancel; reconciliation will remove it"
                );
            }
        }
    }

    if exported.is_none() {
        if let Some(error) = container_transient {
            return Err(error.into());
        }
        if let Some(error) = volume_transient {
            return Err(error.into());
        }
    }
    Ok(CancelReport { run, exported })
}

fn group_containers(containers: Vec<LabeledContainer>) -> HashMap<String, Vec<LabeledContainer>> {
    let mut grouped: HashMap<String, Vec<LabeledContainer>> = HashMap::new();
    for container in containers {
        grouped
            .entry(container.handle.run_id.clone())
            .or_default()
            .push(container);
    }
    grouped
}

fn group_volumes(volumes: Vec<LabeledVolume>) -> HashMap<String, Vec<LabeledVolume>> {
    let mut grouped: HashMap<String, Vec<LabeledVolume>> = HashMap::new();
    for volume in volumes {
        grouped
            .entry(volume.run_id.clone())
            .or_default()
            .push(volume);
    }
    grouped
}

async fn lookup_run(repo: &ArenaRepository, run_id: &str) -> Result<Option<Run>, QueueError> {
    let run_id =
        Uuid::parse_str(run_id).map_err(|_| QueueError::InvalidRunId(run_id.to_string()))?;
    match repo.get_run(run_id).await {
        Ok(run) => Ok(Some(run)),
        Err(DbError::RunNotFound(_)) => Ok(None),
        Err(error) => Err(error.into()),
    }
}

fn run_is_active(status: RunStatus) -> bool {
    matches!(
        status,
        RunStatus::Queued | RunStatus::Starting | RunStatus::Running
    )
}

fn container_started(container: &LabeledContainer) -> bool {
    container.running
        || matches!(
            container.state.as_str(),
            "exited" | "paused" | "restarting" | "dead" | "removing" | "stopping" | "stopped"
        )
}

/// Permanent archive validation failures must not be retried forever. Docker
/// daemon/IO/config failures are transient and leave the resource in place for
/// the next recovery pass.
fn permanent_artifact_error(error: &DockerError) -> bool {
    matches!(
        error,
        DockerError::UnsafeArchive(_)
            | DockerError::ArchiveTooLarge(_)
            | DockerError::EntryTooLarge { .. }
    )
}

fn record_issue(report: &mut impl ReportIssues, run_id: &str, message: &str, permanent: bool) {
    report.issue(ArtifactIssue {
        run_id: run_id.to_string(),
        message: message.to_string(),
        permanent,
    });
}

fn recovered(run: &Run, path: PathBuf, from_volume: bool) -> RecoveredArtifacts {
    RecoveredArtifacts {
        run_id: run.id.clone(),
        arena_id: run.arena_id.clone(),
        path,
        from_volume,
    }
}

async fn download_container_artifacts(
    docker: &DockerRuntime,
    handle: &ContainerHandle,
    run: Option<&Run>,
    export_root: &Path,
) -> Result<Option<PathBuf>, DockerError> {
    let run_id = run.map(|run| run.id.as_str()).unwrap_or(&handle.run_id);
    let dest = export_recovery_path(export_root, run_id, "container");
    match docker.download_export(handle, &dest).await {
        Ok(path) if directory_has_regular_file(&path) => Ok(Some(path)),
        Ok(path) => {
            // An empty created-container archive is not a recovered source.
            let _ = std::fs::remove_dir_all(&path);
            Ok(None)
        }
        Err(DockerError::ArchiveNotFound(_)) => Ok(None),
        Err(error) => Err(error),
    }
}

async fn download_volume_artifacts(
    docker: &DockerRuntime,
    volume: &LabeledVolume,
    run: Option<&Run>,
    export_root: &Path,
) -> Result<Option<PathBuf>, DockerError> {
    let run_id = run.map(|run| run.id.as_str()).unwrap_or(&volume.run_id);
    let dest = export_recovery_path(export_root, run_id, "volume");
    match docker.download_export_from_volume(volume, &dest).await {
        Ok(path) if directory_has_regular_file(&path) => Ok(Some(path)),
        Ok(path) => {
            let _ = std::fs::remove_dir_all(&path);
            Ok(None)
        }
        Err(DockerError::ArchiveNotFound(_)) => Ok(None),
        Err(error) => Err(error),
    }
}

fn directory_has_regular_file(root: &Path) -> bool {
    fn walk(path: &Path, depth: usize) -> bool {
        if depth > 32 {
            return false;
        }
        let Ok(entries) = std::fs::read_dir(path) else {
            return false;
        };
        for entry in entries.flatten() {
            let Ok(file_type) = entry.file_type() else {
                continue;
            };
            if file_type.is_file() {
                return true;
            }
            if file_type.is_dir() && walk(&entry.path(), depth + 1) {
                return true;
            }
        }
        false
    }
    walk(root, 0)
}

fn export_recovery_path(export_root: &Path, run_id: &str, source: &str) -> PathBuf {
    export_root.join(format!(
        "{run_id}-{source}-export-{}",
        Uuid::new_v4().simple()
    ))
}

async fn cleanup_sources(
    docker: &DockerRuntime,
    run: &Run,
    containers: &[LabeledContainer],
    volumes: &[LabeledVolume],
    keep_containers: &HashSet<String>,
    keep_volumes: &HashSet<String>,
    report: &mut RecoveryReport,
) {
    for container in containers {
        if keep_containers.contains(&container.handle.container_name) {
            continue;
        }
        let keep_volume = container
            .handle
            .volume_name
            .as_ref()
            .is_some_and(|volume| keep_volumes.contains(volume));
        let result = if keep_volume {
            docker.remove_container_only(&container.handle).await
        } else {
            docker.remove(&container.handle).await
        };
        match result {
            Ok(()) => {
                report.removed_container(&container.handle.container_name);
                if !keep_volume {
                    if let Some(volume) = &container.handle.volume_name {
                        report.removed_volume(volume);
                    }
                }
            }
            Err(error) => record_issue(report, &run.id, &error.to_string(), false),
        }
    }
    for volume in volumes {
        if keep_volumes.contains(&volume.name) {
            continue;
        }
        if let Err(error) = remove_volume(docker, volume, report).await {
            record_issue(report, &run.id, &error.to_string(), false);
        }
    }
}

async fn remove_container(
    docker: &DockerRuntime,
    handle: &ContainerHandle,
    report: &mut impl ReportRemovals,
) -> Result<(), QueueError> {
    docker.remove(handle).await?;
    report.removed_container(&handle.container_name);
    if let Some(volume) = &handle.volume_name {
        report.removed_volume(volume);
    }
    Ok(())
}

async fn remove_volume(
    docker: &DockerRuntime,
    volume: &LabeledVolume,
    report: &mut impl ReportRemovals,
) -> Result<(), QueueError> {
    docker.remove_volume(&volume.name).await?;
    report.removed_volume(&volume.name);
    Ok(())
}

trait ReportIssues {
    fn issue(&mut self, issue: ArtifactIssue);
}

impl ReportIssues for RecoveryReport {
    fn issue(&mut self, issue: ArtifactIssue) {
        push_issue(&mut self.errors, issue);
    }
}

impl ReportIssues for ReconcileReport {
    fn issue(&mut self, issue: ArtifactIssue) {
        push_issue(&mut self.errors, issue);
    }
}

fn push_issue(errors: &mut Vec<ArtifactIssue>, issue: ArtifactIssue) {
    if !errors.iter().any(|existing| {
        existing.run_id == issue.run_id
            && existing.message == issue.message
            && existing.permanent == issue.permanent
    }) {
        errors.push(issue);
    }
}

/// Small abstraction so recovery and reconciliation can share removal helpers.
trait ReportRemovals {
    fn removed_container(&mut self, name: &str);
    fn removed_volume(&mut self, name: &str);
}

impl ReportRemovals for RecoveryReport {
    fn removed_container(&mut self, name: &str) {
        self.removed_containers.push(name.to_string());
    }

    fn removed_volume(&mut self, name: &str) {
        self.removed_volumes.push(name.to_string());
    }
}

impl ReportRemovals for ReconcileReport {
    fn removed_container(&mut self, name: &str) {
        self.removed_containers.push(name.to_string());
    }

    fn removed_volume(&mut self, name: &str) {
        self.removed_volumes.push(name.to_string());
    }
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
            "container/volume cleanup failed; reconciliation will remove them"
        );
    }
}

/// Export size cap used by [`finish_claimed`]. Kept public so callers can show
/// the same limit in diagnostics.
pub const FINISH_MAX_EXPORT_BYTES: u64 = MAX_EXPORT_BYTES;
