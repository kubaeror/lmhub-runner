//! Arena worker: read a spec, run one agent, and package the
//! private/public/preview export tree.
//!
//! `providerId == "mock"` keeps the deterministic Phase 0 provider used by
//! tests. Every real provider is reached through
//! [`crate::remote_provider::RemoteProvider`] over the read-only Unix socket;
//! the worker deliberately has **no** database, Docker or TCP network
//! dependency: [`run_worker_with_root`] is the whole pipeline and tests point
//! it at a temporary root.
//!
//! Security posture:
//! - the spec is read once and unlinked before the agent starts;
//! - only the spec's allowlist reaches the sandbox; the worker never injects
//!   provider/S3/DB secrets into the agent environment (the only credential is
//!   the scoped, expiring run token from the unlinked spec);
//! - artifacts are 0700; only agent commands drop to the spec's UID/GID and
//!   only when the worker itself runs as root;
//! - a SIGTERM/INT cancels the agent token so terminal artifacts still land.

use crate::build::{run_build, BuildContext, BuildRunner, SandboxBuildRunner, PNPM_STORE_DIR};
use crate::export::{
    create_private_dir, package_export, pipeline_finished_at, ExportError, ExportRequest,
    DEFAULT_PREVIEW_MAX_BYTES,
};
use crate::preview::{package_preview, PlaywrightScreenshotter, PreviewContext, Screenshotter};
use crate::remote_provider::RemoteProvider;
use crate::types::{RunSpecError, RunSpecFile, DEFAULT_WORK_MAX_BYTES};
use lmhub_agent::{execute, RunSpec};
use lmhub_core::{
    ChatRequest, ChatResponse, ModelInfo, PricingContext, Provider, ProviderCaps, ReasoningLevel,
    StopReason, ToolCallRequest, Usage,
};
use lmhub_sandbox::{SandboxConfig, SandboxRuntime};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tokio::time::{sleep, Instant};
use tokio_util::sync::CancellationToken;

/// Directory used by the production container. Tests pass an explicit root.
pub const DEFAULT_WORK_ROOT: &str = "/work";
/// How long the worker waits for the backend's spec archive copy.
pub const SPEC_WAIT_TIMEOUT: Duration = Duration::from_secs(30);
/// Spec polling granularity.
pub const SPEC_POLL_INTERVAL: Duration = Duration::from_millis(100);
/// How often the worker measures the `/work` tree against its soft cap.
pub const WORK_DISK_POLL_INTERVAL: Duration = Duration::from_secs(1);

/// Terminal failures of the worker pipeline. Messages are safe to print.
#[derive(Debug, thiserror::Error)]
pub enum WorkerError {
    #[error(
        "arena worker must run as root (geteuid() = {euid}); use \
         run_worker_with_root for tests only"
    )]
    RequiresRoot { euid: u32 },
    #[error("worker spec {path} did not appear within {waited_secs}s")]
    SpecTimeout { path: PathBuf, waited_secs: u64 },
    #[error("cannot read worker spec {path}: {source}")]
    SpecRead {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("cannot unlink worker spec {path}: {source}")]
    SpecUnlink {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("worker spec is not valid JSON: {0}")]
    SpecJson(String),
    #[error("invalid worker spec: {0}")]
    Spec(#[from] RunSpecError),
    #[error("invalid worker spec: {0}")]
    InvalidSpec(String),
    #[error("agent run failed: {0}")]
    Agent(String),
    #[error("agent terminal artifacts could not be persisted: {0}")]
    Persistence(String),
    #[error("build infrastructure failed after terminal artifacts were written: {0}")]
    BuildInfrastructure(String),
    #[error(transparent)]
    Export(#[from] ExportError),
    #[error("worker layout error: {path}: {source}")]
    Io {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
}

/// Run the production worker (`/work` root).
///
/// Production containers run the worker as root so it can unlink the spec,
/// chown the agent workspace/HOME/TMPDIR and drop agent commands to the
/// spec's UID/GID. Refusing a non-root invocation is fail-closed: otherwise
/// the worker would silently run untrusted commands as its own user.
pub async fn run_worker(spec_path: &Path) -> Result<(), WorkerError> {
    let euid = effective_uid();
    if euid != 0 {
        return Err(WorkerError::RequiresRoot { euid });
    }
    run_worker_inner(
        spec_path,
        Path::new(DEFAULT_WORK_ROOT),
        true,
        WorkerRunners::production(),
    )
    .await
}

/// Build and screenshot seams. Production uses the sandbox runner and
/// Playwright; worker tests inject fakes so no network/pnpm/Chromium is needed.
pub struct WorkerRunners {
    pub build: Arc<dyn BuildRunner>,
    pub screenshots: Arc<dyn Screenshotter>,
    /// Optional external shutdown token for embedding/tests. `None` creates a
    /// fresh token wired to SIGTERM/INT.
    pub cancel: Option<CancellationToken>,
}

impl WorkerRunners {
    pub fn production() -> Self {
        Self {
            build: Arc::new(SandboxBuildRunner),
            screenshots: Arc::new(PlaywrightScreenshotter),
            cancel: None,
        }
    }
}

impl Default for WorkerRunners {
    fn default() -> Self {
        Self::production()
    }
}

/// Run the worker against an explicit root with **production** build and
/// screenshot runners. This is the **test/tooling** entrypoint: it bypasses
/// both the production root requirement and the production-only agent process
/// sweep, so root CI tests cannot kill sibling tests' UID-1001 children.
///
/// Callers that need deterministic fakes (no pnpm/Chromium) must use
/// [`run_worker_with_root_and_runners`].
pub async fn run_worker_with_root(spec_path: &Path, work_root: &Path) -> Result<(), WorkerError> {
    run_worker_with_root_and_runners(spec_path, work_root, WorkerRunners::production()).await
}

/// Test entrypoint with explicit build/screenshot runners.
pub async fn run_worker_with_root_and_runners(
    spec_path: &Path,
    work_root: &Path,
    runners: WorkerRunners,
) -> Result<(), WorkerError> {
    run_worker_inner(spec_path, work_root, false, runners).await
}

async fn run_worker_inner(
    spec_path: &Path,
    work_root: &Path,
    sweep_agent_processes: bool,
    runners: WorkerRunners,
) -> Result<(), WorkerError> {
    let spec = read_spec_when_ready(spec_path, SPEC_WAIT_TIMEOUT).await?;
    // Defense in depth: the run token is not a provider/S3/DB secret, but if
    // an adapter ever echoes it the redaction engine now catches it too.
    lmhub_core::redact::register_extra(&spec.proxy.token);
    spec.validate()?;

    create_dir(work_root)?;
    let work_root = work_root.canonicalize().map_err(|source| WorkerError::Io {
        path: work_root.to_path_buf(),
        source,
    })?;

    let model: ModelInfo = serde_json::from_value(spec.model.clone())
        .map_err(|e| WorkerError::InvalidSpec(format!("model is not a ModelInfo: {e}")))?;
    if model.id.trim().is_empty() {
        return Err(WorkerError::InvalidSpec(
            "model.id must not be empty".to_string(),
        ));
    }
    let pricing: Option<PricingContext> = match &spec.pricing {
        Some(value) => Some(serde_json::from_value(value.clone()).map_err(|e| {
            WorkerError::InvalidSpec(format!("pricing is not a PricingContext: {e}"))
        })?),
        None => None,
    };
    let reasoning = ReasoningLevel::parse_effort(&spec.reasoning).ok_or_else(|| {
        WorkerError::InvalidSpec(format!("unknown reasoning level {:?}", spec.reasoning))
    })?;
    if spec.provider_id != "mock" && spec.proxy.socket.trim().is_empty() {
        return Err(WorkerError::InvalidSpec(
            "a non-mock worker spec must provide proxy.socket".into(),
        ));
    }
    let provider = build_provider(&spec, &model);

    let layout = prepare_layout(&work_root)?;
    ensure_contained(&work_root, &layout.agent_dir)?;
    ensure_contained(&work_root, &layout.workspace)?;
    ensure_contained(&work_root, &layout.home_dir)?;
    ensure_contained(&work_root, &layout.tmp_dir)?;
    ensure_contained(&work_root, &layout.capture_dir)?;
    ensure_contained(&work_root, &layout.screenshot_dir)?;
    ensure_contained(&work_root, &layout.store_dir)?;
    ensure_contained(&work_root, &layout.export_root)?;

    let (run_as_uid, run_as_gid) = agent_identity(&spec);
    if run_as_uid.is_some() {
        // Agent commands need a writable workspace, HOME and TMPDIR. File-tool
        // writes go through the worker process (root), so re-chown the
        // workspace after the run too.
        chown_tree(&layout.workspace, run_as_uid, run_as_gid);
        chown_tree(&layout.home_dir, run_as_uid, run_as_gid);
        chown_tree(&layout.tmp_dir, run_as_uid, run_as_gid);
        // The shared store is large and pre-seeded by the image; only make
        // sure its root is writable by the agent, never walk every package.
        chown_path(&layout.store_dir, run_as_uid, run_as_gid);
    }

    let sandbox = SandboxConfig {
        allowed_commands: spec.sandbox.allowed_commands.clone(),
        command_timeout: Duration::from_secs(spec.limits.command_timeout_secs.max(1)),
        read_file_max_bytes: spec.sandbox.read_file_max_bytes,
        write_file_max_bytes: spec.sandbox.write_file_max_bytes,
        runtime: SandboxRuntime::Legacy,
        allow_legacy_commands: true,
        walk_max_depth: spec.sandbox.walk_max_depth as usize,
        walk_max_entries: spec.sandbox.walk_max_entries as usize,
        run_as_uid,
        run_as_gid,
        home_dir: Some(layout.home_dir.clone()),
        tmp_dir: Some(layout.tmp_dir.clone()),
        capture_dir: Some(layout.capture_dir.clone()),
    };

    let cancel = runners.cancel.clone().unwrap_or_default();
    // Keep the signal listener alive through build/screenshot/export so
    // SIGTERM kills the active phase and still lets terminal artifacts land.
    let _signal_task = AbortOnDrop(spawn_shutdown_listener(cancel.clone()));

    // The plan's `/work` soft cap is a hard run boundary, not a post-hoc
    // metric: a filling disk must stop the agent before the host is at risk.
    let work_max_bytes = if spec.limits.work_max_bytes == 0 {
        tracing::warn!("worker spec workMaxBytes is zero; using the 5 GiB default");
        DEFAULT_WORK_MAX_BYTES
    } else {
        spec.limits.work_max_bytes
    };
    let disk_monitor = WorkDiskMonitor::spawn(work_root.clone(), work_max_bytes, cancel.clone());

    // Persisted events stay in the run dir; stdout carries the same JSONL
    // stream (minus UI-only LlmDelta) for the backend's live SSE bridge.
    let (event_tx, event_rx) = tokio::sync::mpsc::unbounded_channel();
    let mut printer = tokio::spawn(stream_events(event_rx));

    let run_spec = RunSpec {
        provider,
        model: model.clone(),
        family_override: None,
        reasoning,
        system_prompt: spec.task.system_prompt.clone(),
        task: spec.task.prompt.clone(),
        // Ignored because run_dir is set; kept for the shared RunSpec type.
        output_base: work_root.join("unused-output"),
        run_dir: Some(layout.agent_dir.clone()),
        workspace_dir: Some(layout.workspace.clone()),
        run_id: Some(spec.internal_run_id.clone()),
        pricing,
        enable_prompt_cache: true,
        max_turns: spec.limits.max_turns.max(1),
        max_output_tokens: u32::try_from(spec.limits.max_output_tokens).unwrap_or(u32::MAX),
        max_history_tokens: spec.limits.max_history_tokens,
        tool_result_max_bytes: spec.limits.tool_result_max_bytes,
        deadline: Duration::from_secs(spec.limits.run_deadline_secs.max(1)),
        cancel: cancel.clone(),
        sandbox,
    };

    let outcome_result = {
        // Root file tools (write_file/create_directory) create workspace
        // entries while the dropped agent UID must be able to edit them. With
        // the default umask those entries would be 0644/0755 root-owned and
        // unreadable to the agent (no DAC_OVERRIDE). The guard restores the
        // process umask before build/screenshot/export packaging.
        let _umask = UmaskGuard::world_writable();
        execute(run_spec, Some(event_tx)).await
    };
    match tokio::time::timeout(Duration::from_secs(2), &mut printer).await {
        Ok(_) => {}
        Err(_) => printer.abort(),
    }
    let outcome = outcome_result.map_err(|e| WorkerError::Agent(e.to_string()))?;

    if let Some(error) = &outcome.persistence_error {
        return Err(WorkerError::Persistence(error.clone()));
    }
    if run_as_uid.is_some() {
        if sweep_agent_processes {
            kill_agent_processes(spec.agent_uid).await;
        }
        chown_tree(&layout.workspace, run_as_uid, run_as_gid);
    }

    // Clean process state before build/screenshot. A failed install/build is a
    // benchmark result, so `run_build` always returns terminal artifacts.
    let build_timeout = Duration::from_secs(spec.limits.build_timeout_secs.max(1));
    let screenshot_timeout = Duration::from_secs(spec.limits.screenshot_timeout_secs.max(1));
    let build_context = BuildContext {
        workspace: layout.workspace.clone(),
        work_root: work_root.clone(),
        store_dir: layout.store_dir.clone(),
        home_dir: layout.home_dir.clone(),
        tmp_dir: layout.tmp_dir.clone(),
        capture_dir: layout.capture_dir.clone(),
        run_as_uid,
        run_as_gid,
        timeout: build_timeout,
        cancel: cancel.clone(),
    };
    let build = run_build(runners.build.as_ref(), &build_context, &spec.task).await;

    let out_dir = layout.workspace.join("out");
    let preview_dir = layout.export_root.join("preview");
    let preview = package_preview(
        &PreviewContext {
            workspace: &layout.workspace,
            work_root: &work_root,
            out_dir: &out_dir,
            preview_dir: &preview_dir,
            tmp_dir: &layout.tmp_dir,
            capture_dir: &layout.capture_dir,
            screenshot_dir: &layout.screenshot_dir,
            home_dir: &layout.home_dir,
            export_run_id: &spec.export_run_id,
            provider_id: &spec.provider_id,
            model_id: &model.id,
            task_id: &spec.task.id,
            run_as_uid,
            run_as_gid,
            timeout: screenshot_timeout,
            max_bytes: DEFAULT_PREVIEW_MAX_BYTES,
            cancel: cancel.clone(),
        },
        runners.screenshots.as_ref(),
        &build,
    )
    .await;
    let screenshot_ms = preview.capture_ms;
    // Stop measuring before export packaging writes the (potentially large)
    // private archive into the same tree.
    let disk_exceeded = disk_monitor.stop().await;
    if disk_exceeded {
        append_terminal_error(
            &layout.agent_dir.join("errors.log"),
            &format!(
                "work_disk_limit: /work exceeded the {work_max_bytes}-byte soft cap; the run was cancelled"
            ),
        );
    }

    let agent_ms = outcome.stats.duration_ms.unwrap_or(0);
    let finished_at = pipeline_finished_at(
        &outcome.stats.started_at,
        agent_ms
            .saturating_add(build.install_ms)
            .saturating_add(build.build_ms)
            .saturating_add(screenshot_ms),
    )?;

    let report = package_export(&ExportRequest {
        work_root: &work_root,
        workspace: &layout.workspace,
        agent_run_dir: &layout.agent_dir,
        outcome: &outcome,
        spec: &spec,
        model: &model,
        build: &build,
        preview: &preview,
        started_at: &outcome.stats.started_at,
        finished_at: &finished_at,
        queue_ms: 0,
        screenshot_ms,
    })?;
    tracing::info!(
        run_id = %spec.internal_run_id,
        export_run_id = %spec.export_run_id,
        result = %report.public_dir.join("result.json").display(),
        "arena worker export complete"
    );
    if let Some(error) = &build.infrastructure_error {
        return Err(WorkerError::BuildInfrastructure(error.clone()));
    }
    Ok(())
}

/// Aborts the shutdown listener on every return path, including errors.
struct AbortOnDrop(tokio::task::JoinHandle<()>);

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// Periodic `/work` size monitor.
///
/// The agent command runs in its own process group; cancelling the shared
/// token both stops the agent loop and makes the sandbox drop its
/// `ProcessGroupGuard`, which SIGKILLs the whole subtree. A filesystem quota
/// is deliberately not required: the worker can still write terminal
/// artifacts after the cap trips.
struct WorkDiskMonitor {
    task: tokio::task::JoinHandle<()>,
    exceeded: Arc<AtomicBool>,
}

impl WorkDiskMonitor {
    fn spawn(root: PathBuf, max_bytes: u64, cancel: CancellationToken) -> Self {
        Self::spawn_with_interval(root, max_bytes, cancel, WORK_DISK_POLL_INTERVAL)
    }

    fn spawn_with_interval(
        root: PathBuf,
        max_bytes: u64,
        cancel: CancellationToken,
        interval: Duration,
    ) -> Self {
        let exceeded = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&exceeded);
        let task = tokio::spawn(async move {
            loop {
                tokio::select! {
                    _ = cancel.cancelled() => return,
                    _ = sleep(interval) => {}
                }
                let root = root.clone();
                let measured = tokio::task::spawn_blocking(move || work_tree_bytes(&root)).await;
                match measured {
                    Ok(Ok(bytes)) if bytes > max_bytes => {
                        flag.store(true, Ordering::SeqCst);
                        tracing::error!(
                            measured_bytes = bytes,
                            max_bytes,
                            "arena work directory exceeded its soft cap; cancelling the agent"
                        );
                        cancel.cancel();
                        return;
                    }
                    Ok(Ok(_)) => {}
                    Ok(Err(error)) => {
                        tracing::warn!(%error, "cannot measure the arena work directory");
                    }
                    Err(error) => {
                        tracing::warn!(%error, "work-disk measurement task failed");
                    }
                }
            }
        });
        Self { task, exceeded }
    }

    /// Stop the monitor and report whether it tripped. Safe to call after the
    /// monitor already stopped itself.
    async fn stop(self) -> bool {
        self.task.abort();
        let _ = self.task.await;
        self.exceeded.load(Ordering::SeqCst)
    }
}

/// Sum the logical sizes of regular files below `root`.
///
/// Symlinks are never followed (they are not agent-owned disk usage). The walk
/// is iterative with no depth escape: a deep tree still contributes to the cap,
/// so an agent cannot hide disk usage below an arbitrary directory level.
///
/// Accounting exclusion: the shared pnpm store (`/work/.pnpm-store`) and the
/// agent's HOME/TMPDIR scratch (`/work/.home`) are seeded/shared infra, not
/// per-run task output. They are excluded at the work root only; a workspace
/// file named `.pnpm-store` still counts. Sparse files report their logical
/// length, which is the conservative value for a disk cap.
fn work_tree_bytes(root: &Path) -> std::io::Result<u64> {
    const EXCLUDED_TOP_LEVEL: &[&str] = &[PNPM_STORE_DIR, ".home"];
    let mut total = 0u64;
    let mut stack = vec![root.to_path_buf()];
    while let Some(path) = stack.pop() {
        let entries = match std::fs::read_dir(&path) {
            Ok(entries) => entries,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error),
        };
        for entry in entries {
            let entry = entry?;
            let file_type = entry.file_type()?;
            if file_type.is_symlink() {
                continue;
            }
            let name = entry.file_name();
            let at_root = path == root;
            if file_type.is_dir() {
                if at_root
                    && name
                        .to_str()
                        .is_some_and(|name| EXCLUDED_TOP_LEVEL.contains(&name))
                {
                    continue;
                }
                stack.push(entry.path());
            } else if file_type.is_file() {
                if let Ok(metadata) = std::fs::symlink_metadata(entry.path()) {
                    if metadata.is_file() {
                        total = total.saturating_add(metadata.len());
                    }
                }
            }
        }
    }
    Ok(total)
}

/// Append a terminal error line without following a planted symlink.
fn append_terminal_error(path: &Path, message: &str) {
    use std::io::Write as _;
    #[cfg(unix)]
    let opened = {
        use std::os::unix::fs::OpenOptionsExt;
        std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .custom_flags(libc::O_NOFOLLOW)
            .open(path)
    };
    #[cfg(not(unix))]
    let opened = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path);
    match opened {
        Ok(mut file) => {
            if let Err(error) = writeln!(file, "{message}") {
                tracing::warn!(%error, path = %path.display(), "cannot append terminal error");
            }
        }
        Err(error) => {
            tracing::warn!(%error, path = %path.display(), "cannot open terminal error log");
        }
    }
}

#[derive(Debug, Clone)]
struct WorkerLayout {
    agent_dir: PathBuf,
    workspace: PathBuf,
    home_dir: PathBuf,
    tmp_dir: PathBuf,
    capture_dir: PathBuf,
    screenshot_dir: PathBuf,
    store_dir: PathBuf,
    export_root: PathBuf,
}

fn prepare_layout(work_root: &Path) -> Result<WorkerLayout, WorkerError> {
    let artifacts = work_root.join("artifacts");
    create_private_dir(&artifacts)?;
    let agent_dir = artifacts.join("agent");
    create_private_dir(&agent_dir)?;
    // Root-owned capture directory, separate from the agent-owned TMPDIR:
    // the worker (root, no DAC_OVERRIDE) creates stdout/stderr files here
    // before dropping the child to the agent UID.
    let capture_dir = artifacts.join("capture");
    create_private_dir(&capture_dir)?;
    let export_root = artifacts.join("export");
    create_private_dir(&export_root)?;
    create_private_dir(&export_root.join("private"))?;
    create_private_dir(&export_root.join("public"))?;
    create_private_dir(&export_root.join("preview"))?;

    let workspace = work_root.join("workspace");
    create_dir(&workspace)?;
    let home_dir = work_root.join(".home");
    let tmp_dir = work_root.join("tmp");
    // Screenshot PNGs are written by the agent UID but read/removed by the
    // root worker, which cannot traverse the agent-owned 0700 TMPDIR without
    // DAC_OVERRIDE. This directory is root-owned 0777: agent-writable and
    // root-readable, while captures/artifacts stay private 0700.
    let screenshot_dir = work_root.join("screenshots");
    create_dir(&screenshot_dir)?;
    create_dir(&home_dir)?;
    create_dir(&tmp_dir)?;
    // The image/volume seeds this shared store ahead of time (Task 2.3);
    // creating it here keeps a local run honest and makes the path explicit.
    let store_dir = work_root.join(PNPM_STORE_DIR);
    create_dir(&store_dir)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        // 0777 because two different identities write the same tree:
        // the root worker's file tools (no DAC_OVERRIDE) and the agent UID.
        // The worker sets umask 0000 for the agent phase so root-created
        // files/dirs are 0666/0777 and the agent can edit them. The container
        // and the 0700 artifacts directory remain the security boundary.
        let _ = std::fs::set_permissions(&workspace, std::fs::Permissions::from_mode(0o777));
        let _ = std::fs::set_permissions(&screenshot_dir, std::fs::Permissions::from_mode(0o777));
        for dir in [&home_dir, &tmp_dir] {
            let _ = std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700));
        }
        // The shared store is written by the agent during install/build.
        let _ = std::fs::set_permissions(&store_dir, std::fs::Permissions::from_mode(0o775));
    }

    Ok(WorkerLayout {
        agent_dir,
        workspace,
        home_dir,
        tmp_dir,
        capture_dir,
        screenshot_dir,
        store_dir,
        export_root,
    })
}

/// Wait for the backend's archive copy to settle, then parse it. The copy is
/// not atomic: the size must be stable across two polls before the first read,
/// and a partial parse retries until the deadline. The spec is unlinked after
/// a successful parse; on terminal timeout/parse/read failure the partial file
/// is removed before returning because it contains the run token.
async fn read_spec_when_ready(path: &Path, timeout: Duration) -> Result<RunSpecFile, WorkerError> {
    let deadline = Instant::now() + timeout;
    let mut last_parse_error: Option<String> = None;
    loop {
        match std::fs::metadata(path) {
            Ok(first) => {
                let first_len = first.len();
                sleep(SPEC_POLL_INTERVAL).await;
                match std::fs::metadata(path) {
                    Ok(second) if second.len() == first_len => {
                        let bytes = match std::fs::read(path) {
                            Ok(bytes) => bytes,
                            Err(source) if source.kind() == std::io::ErrorKind::NotFound => {
                                // The file vanished between metadata and read;
                                // keep polling until the deadline.
                                Vec::new()
                            }
                            Err(source) => {
                                remove_partial_spec(path);
                                return Err(WorkerError::SpecRead {
                                    path: path.to_path_buf(),
                                    source,
                                });
                            }
                        };
                        if !bytes.is_empty() {
                            match serde_json::from_slice::<RunSpecFile>(&bytes) {
                                Ok(spec) => {
                                    std::fs::remove_file(path).map_err(|source| {
                                        WorkerError::SpecUnlink {
                                            path: path.to_path_buf(),
                                            source,
                                        }
                                    })?;
                                    return Ok(spec);
                                }
                                Err(error) => last_parse_error = Some(error.to_string()),
                            }
                        }
                    }
                    Ok(_) => {}
                    Err(source) if source.kind() == std::io::ErrorKind::NotFound => {}
                    Err(source) => {
                        remove_partial_spec(path);
                        return Err(WorkerError::SpecRead {
                            path: path.to_path_buf(),
                            source,
                        });
                    }
                }
            }
            Err(source) if source.kind() == std::io::ErrorKind::NotFound => {}
            Err(source) => {
                remove_partial_spec(path);
                return Err(WorkerError::SpecRead {
                    path: path.to_path_buf(),
                    source,
                });
            }
        }

        if Instant::now() >= deadline {
            remove_partial_spec(path);
            return match last_parse_error {
                Some(error) => Err(WorkerError::SpecJson(error)),
                None => Err(WorkerError::SpecTimeout {
                    path: path.to_path_buf(),
                    waited_secs: timeout.as_secs(),
                }),
            };
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        sleep(SPEC_POLL_INTERVAL.min(remaining.max(Duration::from_millis(1)))).await;
    }
}

/// Best-effort removal of a partial/invalid spec. Never logs the token.
fn remove_partial_spec(path: &Path) {
    match std::fs::remove_file(path) {
        Ok(()) => tracing::warn!(
            path = %path.display(),
            "removed partial worker spec after a failed read/parse"
        ),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => tracing::warn!(
            path = %path.display(),
            "could not remove partial worker spec: {error}"
        ),
    }
}

fn ensure_contained(root: &Path, candidate: &Path) -> Result<(), WorkerError> {
    let root = root.canonicalize().map_err(|source| WorkerError::Io {
        path: root.to_path_buf(),
        source,
    })?;
    let candidate = candidate.canonicalize().map_err(|source| WorkerError::Io {
        path: candidate.to_path_buf(),
        source,
    })?;
    if candidate == root || !candidate.starts_with(&root) {
        return Err(WorkerError::InvalidSpec(format!(
            "worker path {} escapes {}",
            candidate.display(),
            root.display()
        )));
    }
    Ok(())
}

fn create_dir(path: &Path) -> Result<(), WorkerError> {
    std::fs::create_dir_all(path).map_err(|source| WorkerError::Io {
        path: path.to_path_buf(),
        source,
    })
}

#[cfg(unix)]
fn effective_uid() -> u32 {
    unsafe { libc::geteuid() }
}

#[cfg(not(unix))]
fn effective_uid() -> u32 {
    // No uid concept outside Unix; never claim root.
    u32::MAX
}

/// Temporarily set the process umask for the agent phase.
///
/// Root-created workspace files/dirs must be editable by the dropped agent
/// UID without `DAC_OVERRIDE`: 0666 files and 0777 directories inside the
/// isolated container. The previous mask is restored before build/screenshot/
/// export packaging so private worker artifacts keep their normal modes (and
/// their directories are explicitly 0700).
struct UmaskGuard {
    #[cfg(unix)]
    previous: libc::mode_t,
}

impl UmaskGuard {
    fn world_writable() -> Self {
        #[cfg(unix)]
        {
            // SAFETY: umask(2) is process-global but has no memory-safety
            // requirements; the worker is single-run per process in production.
            let previous = unsafe { libc::umask(0) };
            Self { previous }
        }
        #[cfg(not(unix))]
        {
            Self {}
        }
    }
}

impl Drop for UmaskGuard {
    fn drop(&mut self) {
        #[cfg(unix)]
        unsafe {
            // Restore the pre-agent mask so private artifacts are not created
            // world-writable.
            libc::umask(self.previous);
        }
    }
}

fn agent_identity(spec: &RunSpecFile) -> (Option<u32>, Option<u32>) {
    if effective_uid() == 0 {
        (Some(spec.agent_uid), Some(spec.agent_gid))
    } else {
        let message = format!(
            "arena worker: not running as root (euid {}); running agent commands as the current \
             user instead of uid {} gid {}. Production containers run as root.",
            effective_uid(),
            spec.agent_uid,
            spec.agent_gid
        );
        tracing::warn!("{message}");
        eprintln!("{message}");
        (None, None)
    }
}

#[cfg(unix)]
fn chown_path(path: &Path, uid: Option<u32>, gid: Option<u32>) {
    use std::os::unix::fs::chown;
    if uid.is_none() && gid.is_none() {
        return;
    }
    let _ = chown(path, uid, gid);
}

#[cfg(not(unix))]
fn chown_path(_path: &Path, _uid: Option<u32>, _gid: Option<u32>) {}

#[cfg(unix)]
fn chown_tree(root: &Path, uid: Option<u32>, gid: Option<u32>) {
    use std::os::unix::fs::{chown, MetadataExt};
    if uid.is_none() && gid.is_none() {
        return;
    }
    let mut stack = vec![root.to_path_buf()];
    while let Some(path) = stack.pop() {
        let Ok(metadata) = std::fs::symlink_metadata(&path) else {
            continue;
        };
        // Never follow workspace symlinks: chown(2) on a link would change
        // the ownership of its target, possibly outside the workspace.
        if metadata.file_type().is_symlink() {
            continue;
        }
        // A hard link can point at a file outside the workspace; chowning it
        // would change that external inode. Only singly-linked files are
        // workspace-owned.
        if metadata.is_file() && metadata.nlink() > 1 {
            continue;
        }
        let _ = chown(&path, uid, gid);
        if metadata.is_dir() {
            if let Ok(entries) = std::fs::read_dir(&path) {
                for entry in entries.flatten() {
                    stack.push(entry.path());
                }
            }
        }
    }
}

#[cfg(not(unix))]
fn chown_tree(_root: &Path, _uid: Option<u32>, _gid: Option<u32>) {}

/// One `/proc/<pid>/status` view needed by the sweep.
#[cfg(unix)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ProcStatus {
    ppid: u32,
    uid: u32,
    zombie: bool,
}

#[cfg(unix)]
fn parse_proc_status(status: &str) -> Option<ProcStatus> {
    let mut ppid = None;
    let mut uid = None;
    let mut zombie = false;
    for line in status.lines() {
        if let Some(rest) = line.strip_prefix("PPid:") {
            ppid = rest.split_whitespace().next()?.parse().ok();
        } else if let Some(rest) = line.strip_prefix("Uid:") {
            uid = rest.split_whitespace().next()?.parse().ok();
        } else if let Some(rest) = line.strip_prefix("State:") {
            zombie = rest.trim_start().starts_with('Z');
        }
    }
    Some(ProcStatus {
        ppid: ppid?,
        uid: uid?,
        zombie,
    })
}

#[cfg(unix)]
fn read_proc_table() -> Option<HashMap<u32, ProcStatus>> {
    let entries = std::fs::read_dir("/proc").ok()?;
    let mut table = HashMap::new();
    for entry in entries.flatten() {
        let Ok(pid) = entry.file_name().to_string_lossy().parse::<u32>() else {
            continue;
        };
        if let Ok(status) = std::fs::read_to_string(entry.path().join("status")) {
            if let Some(parsed) = parse_proc_status(&status) {
                table.insert(pid, parsed);
            }
        }
    }
    Some(table)
}

/// PIDs below `root` in the parent/child graph.
#[cfg(unix)]
fn descendant_pids(root: u32, table: &HashMap<u32, ProcStatus>) -> HashSet<u32> {
    let mut children: HashMap<u32, Vec<u32>> = HashMap::new();
    for (pid, status) in table {
        children.entry(status.ppid).or_default().push(*pid);
    }
    let mut descendants = HashSet::new();
    let mut stack = vec![root];
    while let Some(parent) = stack.pop() {
        if let Some(kids) = children.get(&parent) {
            for kid in kids {
                if *kid != root && descendants.insert(*kid) {
                    stack.push(*kid);
                }
            }
        }
    }
    descendants
}

/// Best-effort kill of descendants of THIS worker running as the agent UID.
///
/// On a host, unrelated UID-1001 processes must survive; only the worker's
/// own descendant tree is eligible. In the production container the worker is
/// PID 1, so daemonized/reparented agent commands still fall inside that tree.
/// After SIGKILL, rescan for up to two seconds before chown/export.
#[cfg(unix)]
async fn kill_agent_processes(agent_uid: u32) {
    if effective_uid() != 0 {
        return;
    }
    let worker_pid = std::process::id();
    let deadline = Instant::now() + Duration::from_secs(2);
    let mut killed: HashSet<u32> = HashSet::new();
    let mut failed = 0u32;

    loop {
        let Some(table) = read_proc_table() else {
            tracing::warn!("cannot scan /proc to terminate agent processes");
            return;
        };
        let descendants = descendant_pids(worker_pid, &table);
        let targets: Vec<u32> = descendants
            .into_iter()
            .filter(|pid| {
                table
                    .get(pid)
                    .is_some_and(|status| status.uid == agent_uid && !status.zombie)
            })
            .collect();
        if targets.is_empty() {
            break;
        }
        for pid in targets {
            let Ok(pid_i32) = i32::try_from(pid) else {
                continue;
            };
            let rc = unsafe { libc::kill(pid_i32, libc::SIGKILL) };
            if rc == 0 {
                killed.insert(pid);
            } else if std::io::Error::last_os_error().raw_os_error() != Some(libc::ESRCH) {
                failed = failed.saturating_add(1);
            }
        }
        if Instant::now() >= deadline {
            break;
        }
        sleep(Duration::from_millis(50)).await;
    }

    let remaining = read_proc_table()
        .map(|table| {
            let descendants = descendant_pids(worker_pid, &table);
            descendants
                .into_iter()
                .filter(|pid| {
                    table
                        .get(pid)
                        .is_some_and(|status| status.uid == agent_uid && !status.zombie)
                })
                .count()
        })
        .unwrap_or(0);
    tracing::warn!(
        agent_uid,
        killed = killed.len(),
        failed,
        remaining,
        "swept worker-descendant agent processes before export"
    );
}

#[cfg(not(unix))]
async fn kill_agent_processes(_agent_uid: u32) {}

fn spawn_shutdown_listener(cancel: CancellationToken) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        wait_for_shutdown_signal().await;
        tracing::warn!("arena worker received a shutdown signal; cancelling the run");
        cancel.cancel();
    })
}

async fn wait_for_shutdown_signal() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{signal, SignalKind};
        match signal(SignalKind::terminate()) {
            Ok(mut terminate) => {
                let ctrl_c = tokio::signal::ctrl_c();
                tokio::pin!(ctrl_c);
                tokio::select! {
                    _ = terminate.recv() => {}
                    result = &mut ctrl_c => {
                        if result.is_err() {
                            // Keep SIGTERM as the only shutdown source
                            // instead of cancelling because Ctrl-C could not
                            // be registered.
                            terminate.recv().await;
                        }
                    }
                }
            }
            Err(error) => {
                tracing::warn!("cannot install SIGTERM handler: {error}");
                if tokio::signal::ctrl_c().await.is_err() {
                    // Without any signal source, never cancel the run early.
                    std::future::pending::<()>().await;
                }
            }
        }
    }
    #[cfg(not(unix))]
    {
        if tokio::signal::ctrl_c().await.is_err() {
            std::future::pending::<()>().await;
        }
    }
}

async fn stream_events(mut events: tokio::sync::mpsc::UnboundedReceiver<lmhub_core::RunEvent>) {
    while let Some(event) = events.recv().await {
        // LlmDelta is UI-only and is intentionally not persisted; forwarding
        // it to stdout would also spam the backend log.
        if matches!(event, lmhub_core::RunEvent::LlmDelta { .. }) {
            continue;
        }
        if let Ok(line) = serde_json::to_string(&event) {
            println!("{line}");
        }
    }
}

/// Choose the worker's provider. The mock stays available for Phase 0 and
/// tests; every real provider is reached through the backend proxy, so the
/// worker never holds a provider key.
fn build_provider(spec: &RunSpecFile, model: &ModelInfo) -> Arc<dyn Provider> {
    if spec.provider_id == "mock" {
        return Arc::new(MockProvider::default());
    }
    let caps = ProviderCaps {
        tool_calls: model.capabilities.tool_call,
        reasoning: model.capabilities.reasoning,
        prompt_caching: model.capabilities.prompt_caching,
    };
    Arc::new(RemoteProvider::new(
        PathBuf::from(&spec.proxy.socket),
        spec.proxy.token.clone(),
        spec.provider_id.clone(),
        model.clone(),
        caps,
    ))
}

// ---------------------------------------------------------------------------
// Phase 0 mock provider
// ---------------------------------------------------------------------------

/// Deterministic, offline `Provider` that writes a minimal static Next.js
/// tree through the same tool loop a real model uses. The first call returns
/// `write_file` tool calls; the second returns a final answer.
#[derive(Debug, Default)]
struct MockProvider {
    calls: AtomicUsize,
}

#[async_trait::async_trait]
impl Provider for MockProvider {
    fn id(&self) -> &str {
        "mock"
    }

    fn display_name(&self) -> &str {
        "Mock Provider"
    }

    fn provider_type(&self) -> &str {
        "mock-native"
    }

    fn api_key_env(&self) -> &str {
        "ARENA_MOCK"
    }

    fn models_dev_hint(&self) -> Option<&str> {
        None
    }

    fn requires_credentials(&self) -> bool {
        false
    }

    fn caps(&self) -> ProviderCaps {
        ProviderCaps {
            tool_calls: true,
            reasoning: true,
            prompt_caching: true,
        }
    }

    async fn list_models_api(&self) -> lmhub_core::Result<Option<Vec<String>>> {
        Ok(None)
    }

    async fn chat(&self, _request: &ChatRequest) -> lmhub_core::Result<ChatResponse> {
        // The prompt is intentionally not inspected: the mock behavior must
        // be identical for every task so Phase 0 pipeline tests are stable.
        let call = self.calls.fetch_add(1, Ordering::SeqCst);
        let usage = Usage {
            input_tokens: 1_200,
            output_tokens: if call == 0 { 300 } else { 60 },
            reasoning_tokens: None,
            cache_read_tokens: None,
            cache_write_tokens: None,
        };
        if call == 0 {
            let tool_calls = mock_site_files()
                .into_iter()
                .enumerate()
                .map(|(index, (path, content))| ToolCallRequest {
                    id: format!("mock_write_{index}"),
                    name: "write_file".into(),
                    arguments: serde_json::json!({
                        "path": path,
                        "content": content,
                    }),
                })
                .collect();
            Ok(ChatResponse {
                text: String::new(),
                thinking: None,
                tool_calls,
                usage,
                stop_reason: StopReason::ToolUse,
                raw_assistant_message: None,
                warnings: vec![],
                duration_ms: 5,
            })
        } else {
            Ok(ChatResponse {
                text: "Mock static site created.".into(),
                thinking: None,
                tool_calls: vec![],
                usage,
                stop_reason: StopReason::EndTurn,
                raw_assistant_message: None,
                warnings: vec![],
                duration_ms: 5,
            })
        }
    }
}

/// The complete mock workspace. Keep this minimal and static-export-only:
/// no server actions, API routes or network assets.
fn mock_site_files() -> Vec<(&'static str, &'static str)> {
    vec![
        (
            "package.json",
            r#"{
  "name": "mock-website",
  "private": true,
  "scripts": {
    "dev": "next dev",
    "build": "next build",
    "start": "next start"
  },
  "dependencies": {
    "next": "16.4.6",
    "react": "19.3.1",
    "react-dom": "19.3.1",
    "typescript": "5.9.3",
    "tailwindcss": "4.3.5",
    "@tailwindcss/postcss": "4.3.5",
    "postcss": "8.5.34"
  },
  "devDependencies": {
    "@types/node": "24.19.4",
    "@types/react": "19.3.3",
    "@types/react-dom": "19.3.0"
  }
}
"#,
        ),
        (
            "next.config.mjs",
            r#"/** @type {import('next').NextConfig} */
const nextConfig = {
  output: "export",
  images: { unoptimized: true },
};

export default nextConfig;
"#,
        ),
        (
            "tsconfig.json",
            r#"{
  "compilerOptions": {
    "target": "ES2022",
    "lib": ["dom", "dom.iterable", "esnext"],
    "allowJs": true,
    "skipLibCheck": true,
    "strict": true,
    "noEmit": true,
    "esModuleInterop": true,
    "module": "esnext",
    "moduleResolution": "bundler",
    "resolveJsonModule": true,
    "isolatedModules": true,
    "jsx": "preserve",
    "incremental": true,
    "plugins": [{ "name": "next" }]
  },
  "include": ["next-env.d.ts", "**/*.ts", "**/*.tsx"],
  "exclude": ["node_modules"]
}
"#,
        ),
        (
            "postcss.config.mjs",
            r#"const config = {
  plugins: {
    "@tailwindcss/postcss": {},
  },
};

export default config;
"#,
        ),
        (
            "app/layout.tsx",
            r#"import "./globals.css";
import type { ReactNode } from "react";

export const metadata = {
  title: "Mock static site",
  description: "Phase 0 worker fixture",
};

export default function RootLayout({ children }: { children: ReactNode }) {
  return (
    <html lang="en">
      <body>{children}</body>
    </html>
  );
}
"#,
        ),
        (
            "app/page.tsx",
            r#"export default function Page() {
  return (
    <main>
      <h1>Mock static site</h1>
      <p>Rendered by the Phase 0 arena worker.</p>
    </main>
  );
}
"#,
        ),
        (
            "app/globals.css",
            r#"@import "tailwindcss";

:root {
  color-scheme: light dark;
}

body {
  margin: 0;
  font-family: system-ui, sans-serif;
}
"#,
        ),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::{
        RunSpecLimits, RunSpecProxy, RunSpecSandbox, RunSpecTask, RUN_SPEC_SCHEMA_VERSION,
    };

    fn spec() -> RunSpecFile {
        RunSpecFile {
            schema_version: RUN_SPEC_SCHEMA_VERSION,
            internal_run_id: "internal".into(),
            export_run_id: "website_2026-12-01T12-00-00-000Z".into(),
            arena_id: "arena".into(),
            provider_id: "mock".into(),
            model: serde_json::json!({"id": "mock-1", "name": "Mock One"}),
            reasoning: "high".into(),
            task: RunSpecTask {
                id: "website".into(),
                version: 1,
                system_prompt: "system".into(),
                prompt: "task".into(),
                prompt_sha256: "sha".into(),
                dependencies: Default::default(),
                dev_dependencies: Default::default(),
                source_max_bytes: None,
            },
            proxy: RunSpecProxy {
                socket: "/run/arena/llm.sock".into(),
                token: "0123456789abcdef".into(),
            },
            limits: RunSpecLimits {
                max_turns: 5,
                max_output_tokens: 1024,
                max_history_tokens: None,
                tool_result_max_bytes: 8192,
                run_deadline_secs: 30,
                command_timeout_secs: 10,
                build_timeout_secs: 600,
                screenshot_timeout_secs: 120,
                work_max_bytes: 5 * 1024 * 1024 * 1024,
            },
            sandbox: RunSpecSandbox {
                allowed_commands: vec!["node".into()],
                read_file_max_bytes: 1024,
                write_file_max_bytes: 1024,
                walk_max_depth: 4,
                walk_max_entries: 100,
            },
            pricing: None,
            agent_uid: 1001,
            agent_gid: 1001,
        }
    }

    #[test]
    fn invalid_schema_version_is_rejected() {
        let mut spec = spec();
        spec.schema_version = 99;
        assert!(matches!(
            spec.validate(),
            Err(RunSpecError::UnsupportedSchema(99))
        ));
    }

    #[test]
    fn zero_agent_ids_are_rejected() {
        let mut spec = spec();
        spec.agent_uid = 0;
        assert!(matches!(spec.validate(), Err(RunSpecError::ZeroAgentUid)));
        spec.agent_uid = 1001;
        spec.agent_gid = 0;
        assert!(matches!(spec.validate(), Err(RunSpecError::ZeroAgentGid)));
    }

    #[tokio::test]
    async fn spec_wait_times_out_clearly() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("missing-spec.json");
        let err = read_spec_when_ready(&path, Duration::from_millis(50))
            .await
            .unwrap_err();
        assert!(matches!(err, WorkerError::SpecTimeout { .. }), "{err}");
        assert!(err.to_string().contains("did not appear"), "{err}");
    }

    #[tokio::test]
    async fn production_worker_fails_closed_when_not_root() {
        if effective_uid() == 0 {
            return;
        }
        let err = run_worker(Path::new("/definitely/not/a/spec.json"))
            .await
            .unwrap_err();
        assert!(matches!(err, WorkerError::RequiresRoot { .. }), "{err}");
        assert!(err.to_string().contains("must run as root"), "{err}");
    }

    #[cfg(unix)]
    #[test]
    fn proc_status_parses_parent_uid_and_zombie() {
        let status = "Name:\tpython3\nState:\tS (sleeping)\nPPid:\t42\nUid:\t1001\t1001\t1001\t1001\nGid:\t1001\t1001\t1001\t1001\n";
        assert_eq!(
            parse_proc_status(status),
            Some(ProcStatus {
                ppid: 42,
                uid: 1001,
                zombie: false,
            })
        );
        let zombie = "Name:\tpython3\nState:\tZ (zombie)\nPPid:\t1\nUid:\t1001\t1001\t1001\t1001\n";
        assert_eq!(
            parse_proc_status(zombie),
            Some(ProcStatus {
                ppid: 1,
                uid: 1001,
                zombie: true,
            })
        );
        assert_eq!(parse_proc_status("Name:\tpython3\n"), None);
    }

    #[cfg(unix)]
    #[test]
    fn descendants_are_scoped_to_the_worker_tree() {
        let table = HashMap::from([
            (
                1,
                ProcStatus {
                    ppid: 0,
                    uid: 0,
                    zombie: false,
                },
            ),
            (
                10,
                ProcStatus {
                    ppid: 1,
                    uid: 0,
                    zombie: false,
                },
            ),
            (
                11,
                ProcStatus {
                    ppid: 1,
                    uid: 1001,
                    zombie: false,
                },
            ),
            (
                12,
                ProcStatus {
                    ppid: 11,
                    uid: 1001,
                    zombie: false,
                },
            ),
            (
                20,
                ProcStatus {
                    ppid: 2,
                    uid: 1001,
                    zombie: false,
                },
            ),
        ]);
        let descendants = descendant_pids(1, &table);
        assert_eq!(descendants, HashSet::from([10, 11, 12]));
        assert!(!descendants.contains(&20), "unrelated UID process survived");
    }

    #[cfg(target_os = "linux")]
    fn process_alive_non_zombie(pid: u32) -> bool {
        std::fs::read_to_string(format!("/proc/{pid}/status"))
            .ok()
            .and_then(|status| parse_proc_status(&status))
            .is_some_and(|status| !status.zombie)
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn process_sweep_kills_descendant_and_spares_decoy_when_root() {
        if effective_uid() != 0 || std::process::id() == 1 {
            return;
        }
        // If the test process is a child subreaper, the double-forked decoy
        // would reparent back to us and become a legitimate descendant.
        let mut subreaper = 0i32;
        let rc = unsafe { libc::prctl(libc::PR_GET_CHILD_SUBREAPER, &mut subreaper as *mut i32) };
        if rc == 0 && subreaper != 0 {
            return;
        }
        let probe = std::process::Command::new("python3")
            .arg("--version")
            .output();
        if probe.map(|p| !p.status.success()).unwrap_or(true) {
            return;
        }

        use std::os::unix::fs::PermissionsExt;
        use std::os::unix::process::CommandExt;
        const SWEEP_UID: u32 = 42_424;
        let dir = tempfile::tempdir().unwrap();
        std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o777)).unwrap();

        // Controlled descendant: a direct UID-42424 child of this test.
        let mut descendant = {
            let mut cmd = std::process::Command::new("python3");
            cmd.arg("-c").arg("import time; time.sleep(60)");
            cmd.stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null());
            unsafe {
                cmd.pre_exec(|| {
                    if libc::setgid(SWEEP_UID) != 0 || libc::setuid(SWEEP_UID) != 0 {
                        return Err(std::io::Error::last_os_error());
                    }
                    Ok(())
                });
            }
            cmd.spawn().expect("spawn descendant")
        };

        // Non-descendant decoy: same UID, double-forked and reparented away.
        let pidfile = dir.path().join("decoy.pid");
        let script = format!(
            "import os,time\npid=os.fork()\nif pid==0:\n    open({:?},'w').write(str(os.getpid()))\n    time.sleep(60)\nelse:\n    os._exit(0)\n",
            pidfile.to_string_lossy()
        );
        let mut launcher = std::process::Command::new("python3");
        launcher.arg("-c").arg(script);
        unsafe {
            launcher.pre_exec(|| {
                if libc::setgid(SWEEP_UID) != 0 || libc::setuid(SWEEP_UID) != 0 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
        assert!(
            launcher.status().unwrap().success(),
            "decoy launcher failed"
        );
        let mut decoy = None;
        for _ in 0..100 {
            if let Ok(text) = std::fs::read_to_string(&pidfile) {
                if let Ok(pid) = text.trim().parse::<u32>() {
                    decoy = Some(pid);
                    break;
                }
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        let decoy = decoy.expect("decoy pid file");
        std::thread::sleep(Duration::from_millis(100));

        kill_agent_processes(SWEEP_UID).await;

        let mut descendant_exited = false;
        for _ in 0..100 {
            if let Some(status) = descendant.try_wait().unwrap() {
                descendant_exited = true;
                assert!(!status.success(), "SIGKILL must not report success");
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        let decoy_alive = process_alive_non_zombie(decoy);
        unsafe {
            libc::kill(decoy as i32, libc::SIGKILL);
        }
        if !descendant_exited {
            let _ = descendant.kill();
            let _ = descendant.wait();
        }
        assert!(descendant_exited, "descendant process was not swept");
        assert!(
            decoy_alive,
            "a UID-42424 process outside the worker tree must survive the sweep"
        );
    }

    #[tokio::test]
    async fn spec_is_unlinked_after_success_and_cleaned_on_failure() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("spec.json");
        std::fs::write(&path, serde_json::to_vec(&spec()).unwrap()).unwrap();
        let parsed = read_spec_when_ready(&path, Duration::from_secs(5))
            .await
            .unwrap();
        assert_eq!(parsed.internal_run_id, "internal");
        assert!(!path.exists(), "spec must be unlinked after parsing");

        let bad = dir.path().join("bad-spec.json");
        std::fs::write(&bad, b"{not-json").unwrap();
        let err = read_spec_when_ready(&bad, Duration::from_millis(150))
            .await
            .unwrap_err();
        assert!(matches!(err, WorkerError::SpecJson(_)), "{err}");
        assert!(
            !bad.exists(),
            "a token-bearing partial spec must be removed on terminal failure"
        );

        let parent_file = dir.path().join("not-a-directory");
        std::fs::write(&parent_file, "x").unwrap();
        let blocked = parent_file.join("spec.json");
        let err = read_spec_when_ready(&blocked, Duration::from_millis(150))
            .await
            .unwrap_err();
        assert!(matches!(err, WorkerError::SpecRead { .. }), "{err}");
    }

    #[test]
    fn containment_rejects_paths_outside_the_work_root() {
        let root = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        assert!(ensure_contained(root.path(), root.path()).is_err());
        assert!(ensure_contained(root.path(), outside.path()).is_err());
        let inside = root.path().join("workspace");
        std::fs::create_dir(&inside).unwrap();
        assert!(ensure_contained(root.path(), &inside).is_ok());
    }

    #[cfg(unix)]
    #[test]
    fn layout_keeps_workspace_shared_and_private_dirs_0700() {
        use std::os::unix::fs::PermissionsExt;
        let root = tempfile::tempdir().unwrap();
        let layout = prepare_layout(root.path()).unwrap();
        let mode = |path: &Path| std::fs::metadata(path).unwrap().permissions().mode() & 0o777;
        assert_eq!(
            mode(&layout.workspace),
            0o777,
            "root file tools and the agent both write the workspace without DAC_OVERRIDE"
        );
        assert_eq!(
            mode(&layout.screenshot_dir),
            0o777,
            "the agent writes PNGs that the root worker must read/remove"
        );
        for path in [
            &layout.home_dir,
            &layout.tmp_dir,
            &layout.capture_dir,
            &layout.agent_dir,
            &layout.export_root,
        ] {
            assert_eq!(mode(path), 0o700, "{} must stay private", path.display());
        }
        assert_eq!(
            mode(&root.path().join("artifacts")),
            0o700,
            "artifacts must stay private"
        );
        assert!(layout
            .capture_dir
            .starts_with(root.path().join("artifacts")));
    }

    #[test]
    fn mock_tree_is_static_export_only() {
        let files = mock_site_files();
        let names: Vec<&str> = files.iter().map(|(name, _)| *name).collect();
        assert_eq!(
            names,
            [
                "package.json",
                "next.config.mjs",
                "tsconfig.json",
                "postcss.config.mjs",
                "app/layout.tsx",
                "app/page.tsx",
                "app/globals.css",
            ]
        );
        let package = files[0].1;
        assert!(package.contains("\"build\": \"next build\""));
        assert!(files[1].1.contains("output: \"export\""));
        assert!(files[1].1.contains("images: { unoptimized: true }"));
        assert!(files[3].1.contains("@tailwindcss/postcss"));
        assert!(files[6].1.contains("@import \"tailwindcss\""));
    }

    #[tokio::test]
    async fn mock_provider_writes_then_answers() {
        let provider = MockProvider::default();
        let first = provider.chat(&ChatRequest::new("m", "s")).await.unwrap();
        assert_eq!(first.stop_reason, StopReason::ToolUse);
        assert_eq!(first.tool_calls.len(), 7);
        let second = provider.chat(&ChatRequest::new("m", "s")).await.unwrap();
        assert_eq!(second.stop_reason, StopReason::EndTurn);
        assert!(second.tool_calls.is_empty());
    }

    #[test]
    fn mock_spec_still_selects_the_local_mock_provider() {
        let spec = spec();
        let model = ModelInfo::bare("mock-1");
        let provider = build_provider(&spec, &model);
        assert_eq!(provider.id(), "mock");
        assert!(!provider.requires_credentials());
    }

    #[test]
    fn non_mock_spec_selects_the_remote_provider_with_model_caps() {
        let mut spec = spec();
        spec.provider_id = "openai".into();
        spec.proxy.token = "run-token-that-must-not-leak".into();
        let model = ModelInfo {
            id: "gpt-5.5".into(),
            name: "GPT 5.5".into(),
            family: Some("GPT".into()),
            context_window: Some(400_000),
            max_output: Some(128_000),
            capabilities: lmhub_core::Capabilities {
                tool_call: true,
                reasoning: true,
                prompt_caching: false,
                reasoning_levels: None,
                reasoning_budget_min: None,
                reasoning_budget_max: None,
            },
        };

        let provider = build_provider(&spec, &model);
        assert_eq!(provider.id(), "openai");
        assert_eq!(provider.display_name(), "GPT 5.5");
        assert_eq!(provider.provider_type(), "openai");
        assert_eq!(provider.api_key_env(), "ARENA_PROXY");
        assert!(
            !provider.requires_credentials(),
            "the proxy owns the provider key; the worker must not require one"
        );
        assert_eq!(
            provider.caps(),
            ProviderCaps {
                tool_calls: true,
                reasoning: true,
                prompt_caching: false,
            }
        );
        // The worker never looks up a real provider key; the only credential
        // is the scoped run token inside the unlinked spec.
        assert_eq!(provider.env_keys(), vec!["ARENA_PROXY".to_string()]);
    }

    #[test]
    fn work_tree_bytes_counts_sparse_files_without_following_symlinks() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("nested")).unwrap();
        std::fs::write(dir.path().join("small.txt"), b"12345").unwrap();
        let sparse = std::fs::File::create(dir.path().join("nested/sparse.bin")).unwrap();
        sparse.set_len(4096).unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink("/etc/passwd", dir.path().join("link")).unwrap();
        assert_eq!(work_tree_bytes(dir.path()).unwrap(), 5 + 4096);
    }

    #[test]
    fn work_tree_bytes_has_no_depth_escape_and_skips_shared_infra() {
        let dir = tempfile::tempdir().unwrap();
        let mut deep = dir.path().join("workspace");
        for index in 0..100 {
            deep = deep.join(format!("d{index}"));
        }
        std::fs::create_dir_all(&deep).unwrap();
        std::fs::write(deep.join("payload.bin"), vec![0u8; 32]).unwrap();
        assert_eq!(work_tree_bytes(dir.path()).unwrap(), 32);

        std::fs::create_dir_all(dir.path().join(PNPM_STORE_DIR)).unwrap();
        std::fs::write(
            dir.path().join(PNPM_STORE_DIR).join("package.tgz"),
            vec![0u8; 4096],
        )
        .unwrap();
        std::fs::create_dir_all(dir.path().join(".home")).unwrap();
        std::fs::write(
            dir.path().join(".home").join("capture.bin"),
            vec![0u8; 2048],
        )
        .unwrap();
        assert_eq!(
            work_tree_bytes(dir.path()).unwrap(),
            32,
            "shared pnpm store and HOME scratch are not per-run accounting"
        );

        // A workspace directory that happens to be named like the shared store
        // still counts (the exclusion is only at the work root).
        std::fs::create_dir_all(dir.path().join("workspace").join(".pnpm-store")).unwrap();
        std::fs::write(
            dir.path().join("workspace/.pnpm-store/local.tgz"),
            vec![0u8; 64],
        )
        .unwrap();
        assert_eq!(work_tree_bytes(dir.path()).unwrap(), 96);
    }

    #[tokio::test]
    async fn work_disk_monitor_cancels_when_the_threshold_is_exceeded() {
        let dir = tempfile::tempdir().unwrap();
        let sparse = std::fs::File::create(dir.path().join("large.bin")).unwrap();
        sparse.set_len(8192).unwrap();
        let cancel = CancellationToken::new();
        let monitor = WorkDiskMonitor::spawn_with_interval(
            dir.path().to_path_buf(),
            1024,
            cancel.clone(),
            Duration::from_millis(10),
        );
        tokio::time::timeout(Duration::from_secs(2), cancel.cancelled())
            .await
            .expect("the disk monitor cancels the agent");
        assert!(monitor.stop().await);
    }

    #[tokio::test]
    async fn work_disk_monitor_stays_quiet_below_the_threshold() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("small.bin"), b"ok").unwrap();
        let cancel = CancellationToken::new();
        let monitor = WorkDiskMonitor::spawn_with_interval(
            dir.path().to_path_buf(),
            1024,
            cancel.clone(),
            Duration::from_millis(10),
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(!cancel.is_cancelled());
        assert!(!monitor.stop().await);
    }
}
