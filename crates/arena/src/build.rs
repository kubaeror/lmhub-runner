//! Offline install/build for an arena worker run.
//!
//! The commands are fixed by the worker, never taken from the model:
//!
//! ```text
//! pnpm install --offline --no-frozen-lockfile --store-dir <work>/.pnpm-store
//! pnpm build
//! ```
//!
//! The workspace has no lockfile (the agent is told not to create one), and
//! `CI=1` would otherwise make pnpm require a frozen lockfile. The explicit
//! `--no-frozen-lockfile` keeps an offline install from failing before it
//! resolves anything.
//!
//! They run through [`lmhub_sandbox::proc::run_fixed_command`] as the spec's
//! unprivileged `agent` UID/GID (when the worker runs as root), with the same
//! rlimits, seccomp filter, process-group timeout and clean environment as a
//! model command. `HOME`/`TMPDIR` stay under `/work`; the extra environment is
//! exactly `CI=1`, `NEXT_TELEMETRY_DISABLED=1`,
//! `COREPACK_ENABLE_PROJECT_SPEC=0` and the pinned npm registry.
//!
//! A failed install/build is a benchmark result, not an infrastructure
//! failure: [`run_build`] always returns [`BuildArtifacts`] so the worker can
//! write terminal artifacts. The dependency check is a metric only — the build
//! is the hard signal.

use crate::types::{BuildStatus, DependencyCheck, RunSpecTask, WrongVersion};
use async_trait::async_trait;
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::time::Duration;
use tokio_util::sync::CancellationToken;

/// Built-in package store inside the worker volume.
pub const PNPM_STORE_DIR: &str = ".pnpm-store";
/// Pinned registry. Workers have no network; this only names the store source.
pub const NPM_REGISTRY: &str = "https://registry.npmjs.org/";
/// Cap for each of `install.log` and `build.log`.
pub const LOG_MAX_BYTES: u64 = 5 * 1024 * 1024;
/// Marker written when a phase was skipped because an earlier phase failed.
pub const NOT_RUN_LOG: &str = "not run\n";

/// Fixed install arguments (the store path is appended by the runner).
///
/// `--no-frozen-lockfile` is explicit because `CI=1` makes pnpm prefer a
/// frozen lockfile, and the arena workspace intentionally has no lockfile.
pub const INSTALL_ARGS: &[&str] = &[
    "install",
    "--offline",
    "--no-frozen-lockfile",
    "--store-dir",
];
/// Fixed build command.
pub const BUILD_ARGS: &[&str] = &["build"];

/// One fixed command invocation's inputs.
#[derive(Debug, Clone)]
pub struct BuildContext {
    pub workspace: PathBuf,
    pub work_root: PathBuf,
    pub store_dir: PathBuf,
    pub home_dir: PathBuf,
    pub tmp_dir: PathBuf,
    /// Root-owned directory for stdout/stderr captures (see
    /// [`ToolRuntime`](lmhub_sandbox::ToolRuntime)); separate from the
    /// agent-owned `tmp_dir`.
    pub capture_dir: PathBuf,
    pub run_as_uid: Option<u32>,
    pub run_as_gid: Option<u32>,
    pub timeout: Duration,
    /// Set by SIGTERM or an embedding test; pending commands are killed and
    /// the phase becomes `timeout` while terminal artifacts still land.
    pub cancel: CancellationToken,
}

impl BuildContext {
    /// The exact install argv for this store.
    pub fn install_argv(&self) -> Vec<String> {
        let mut argv: Vec<String> = std::iter::once("pnpm")
            .chain(INSTALL_ARGS.iter().copied())
            .map(str::to_string)
            .collect();
        argv.push(self.store_dir.to_string_lossy().to_string());
        argv
    }

    pub fn build_argv(&self) -> Vec<String> {
        std::iter::once("pnpm")
            .chain(BUILD_ARGS.iter().copied())
            .map(str::to_string)
            .collect()
    }
}

/// Output of one fixed command, already measured by the runner.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BuildCommandResult {
    pub exit_code: Option<i32>,
    pub timed_out: bool,
    pub duration_ms: u64,
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
}

impl BuildCommandResult {
    pub fn success(&self) -> bool {
        !self.timed_out && self.exit_code == Some(0)
    }
}

/// Command runner seam. Tests use a fake; production uses the sandbox process
/// runner. The organizer ([`run_build`]) owns status/validation decisions.
#[async_trait]
pub trait BuildRunner: Send + Sync {
    async fn install(&self, ctx: &BuildContext) -> Result<BuildCommandResult, BuildError>;
    async fn build(&self, ctx: &BuildContext) -> Result<BuildCommandResult, BuildError>;
}

#[derive(Debug, Clone, thiserror::Error, PartialEq, Eq)]
pub enum BuildError {
    /// Environment/worker problem (missing pnpm, spawn failure, sandbox
    /// unavailable). The worker must exit non-zero after writing terminal
    /// artifacts instead of classifying this as a benchmark build failure.
    #[error("{stage} infrastructure error: {message}")]
    Infrastructure {
        stage: &'static str,
        message: String,
    },
    #[error("{stage} cancelled")]
    Cancelled { stage: &'static str },
}

/// Everything the exporter needs from the install/build phase.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BuildArtifacts {
    pub status: BuildStatus,
    pub install_ms: u64,
    pub build_ms: u64,
    pub install_exit_code: Option<i32>,
    pub build_exit_code: Option<i32>,
    /// Redacted and capped to [`LOG_MAX_BYTES`].
    pub install_log: String,
    /// Redacted and capped to [`LOG_MAX_BYTES`].
    pub build_log: String,
    pub dependency_check: DependencyCheck,
    /// Set only for missing/unexecutable tooling or spawn/sandbox failures.
    /// The worker still exports terminal artifacts, then exits non-zero.
    pub infrastructure_error: Option<String>,
}

impl BuildArtifacts {
    pub fn not_run() -> Self {
        Self {
            status: BuildStatus::NotRun,
            install_ms: 0,
            build_ms: 0,
            install_exit_code: None,
            build_exit_code: None,
            install_log: NOT_RUN_LOG.to_string(),
            build_log: NOT_RUN_LOG.to_string(),
            dependency_check: DependencyCheck::default(),
            infrastructure_error: None,
        }
    }
}

/// Run install then build and reduce the outcome to a terminal build status.
pub async fn run_build(
    runner: &dyn BuildRunner,
    ctx: &BuildContext,
    task: &RunSpecTask,
) -> BuildArtifacts {
    let mut artifacts = BuildArtifacts::not_run();

    let install = match runner.install(ctx).await {
        Ok(result) => result,
        Err(BuildError::Infrastructure { stage, message }) => {
            artifacts.status = BuildStatus::NotRun;
            artifacts.infrastructure_error = Some(format!("{stage}: {message}"));
            artifacts.install_log = redacted_capped(&format!(
                "arena build infrastructure error ({stage}): {message}\n"
            ));
            artifacts.build_log = "not run: install infrastructure error\n".to_string();
            artifacts.dependency_check = dependency_check(&ctx.workspace, task);
            return artifacts;
        }
        Err(BuildError::Cancelled { stage }) => {
            artifacts.status = BuildStatus::Timeout;
            artifacts.install_log =
                redacted_capped(&format!("{stage} cancelled by worker shutdown\n"));
            artifacts.build_log = "not run: install cancelled\n".to_string();
            artifacts.dependency_check = dependency_check(&ctx.workspace, task);
            return artifacts;
        }
    };
    artifacts.install_ms = install.duration_ms;
    artifacts.install_exit_code = install.exit_code;
    artifacts.install_log = render_command_log(&install);

    if install.timed_out {
        artifacts.status = BuildStatus::Timeout;
        artifacts.build_log = "not run: install timed out\n".to_string();
        artifacts.dependency_check = dependency_check(&ctx.workspace, task);
        return artifacts;
    }
    if !install.success() {
        artifacts.status = BuildStatus::InstallFailed;
        artifacts.build_log = "not run: install failed\n".to_string();
        artifacts.dependency_check = dependency_check(&ctx.workspace, task);
        return artifacts;
    }

    let build = match runner.build(ctx).await {
        Ok(result) => result,
        Err(BuildError::Infrastructure { stage, message }) => {
            artifacts.status = BuildStatus::NotRun;
            artifacts.infrastructure_error = Some(format!("{stage}: {message}"));
            artifacts.build_log = redacted_capped(&format!(
                "arena build infrastructure error ({stage}): {message}\n"
            ));
            artifacts.dependency_check = dependency_check(&ctx.workspace, task);
            return artifacts;
        }
        Err(BuildError::Cancelled { stage }) => {
            artifacts.status = BuildStatus::Timeout;
            artifacts.build_log =
                redacted_capped(&format!("{stage} cancelled by worker shutdown\n"));
            artifacts.dependency_check = dependency_check(&ctx.workspace, task);
            return artifacts;
        }
    };
    artifacts.build_ms = build.duration_ms;
    artifacts.build_exit_code = build.exit_code;
    artifacts.build_log = render_command_log(&build);

    if build.timed_out {
        artifacts.status = BuildStatus::Timeout;
    } else if !build.success() {
        artifacts.status = BuildStatus::BuildFailed;
    } else if !entry_exists(&ctx.workspace) {
        artifacts.status = BuildStatus::BuildFailed;
        append_note(
            &mut artifacts.build_log,
            "out/index.html was not produced by pnpm build\n",
        );
    } else {
        artifacts.status = BuildStatus::Success;
    }

    artifacts.dependency_check = dependency_check(&ctx.workspace, task);
    artifacts
}

fn entry_exists(workspace: &Path) -> bool {
    // Symlinks are never trusted: the agent could point out/index.html at an
    // arbitrary file outside the workspace.
    std::fs::symlink_metadata(workspace.join("out").join("index.html"))
        .map(|meta| meta.is_file())
        .unwrap_or(false)
}

/// Production runner: the sandbox process runner, fixed argv.
#[derive(Debug, Default)]
pub struct SandboxBuildRunner;

#[async_trait]
impl BuildRunner for SandboxBuildRunner {
    async fn install(&self, ctx: &BuildContext) -> Result<BuildCommandResult, BuildError> {
        self.run(
            ctx,
            ctx.install_argv(),
            "install",
            "arena-install",
            lmhub_sandbox::proc::CommandLimits::worker(),
        )
        .await
    }

    async fn build(&self, ctx: &BuildContext) -> Result<BuildCommandResult, BuildError> {
        self.run(
            ctx,
            ctx.build_argv(),
            "build",
            "arena-build",
            // Next.js/Turbopack needs more virtual address space than the
            // install; the 4 GiB container cgroup still bounds real memory.
            lmhub_sandbox::proc::CommandLimits::build(),
        )
        .await
    }
}

impl SandboxBuildRunner {
    async fn run(
        &self,
        ctx: &BuildContext,
        argv: Vec<String>,
        stage: &'static str,
        out_id: &str,
        limits: lmhub_sandbox::proc::CommandLimits,
    ) -> Result<BuildCommandResult, BuildError> {
        let extra_env = build_env();
        let execute = lmhub_sandbox::proc::run_fixed_command(
            &argv,
            &ctx.workspace,
            &ctx.workspace,
            &ctx.tmp_dir,
            &ctx.capture_dir,
            &ctx.home_dir,
            ctx.timeout,
            out_id,
            &lmhub_sandbox::SandboxRuntime::Legacy,
            ctx.run_as_uid,
            ctx.run_as_gid,
            &extra_env,
            limits,
        );
        tokio::pin!(execute);
        let outcome = tokio::select! {
            _ = ctx.cancel.cancelled() => return Err(BuildError::Cancelled { stage }),
            result = &mut execute => result.map_err(|error| BuildError::Infrastructure {
                stage,
                message: error.to_string(),
            })?,
        };

        let stdout = read_capped(&outcome.stdout_path, LOG_MAX_BYTES);
        let stderr = read_capped(&outcome.stderr_path, LOG_MAX_BYTES);
        Ok(BuildCommandResult {
            exit_code: outcome.exit_code,
            timed_out: outcome.timed_out,
            duration_ms: outcome.duration_ms,
            stdout,
            stderr,
        })
    }
}

fn build_env() -> Vec<(String, String)> {
    vec![
        ("CI".into(), "1".into()),
        ("NEXT_TELEMETRY_DISABLED".into(), "1".into()),
        ("COREPACK_ENABLE_PROJECT_SPEC".into(), "0".into()),
        ("NPM_CONFIG_REGISTRY".into(), NPM_REGISTRY.into()),
    ]
}

fn read_capped(path: &Path, max_bytes: u64) -> Vec<u8> {
    use std::io::Read as _;
    // Capture files live in the agent-owned tmp dir. Never follow a symlink
    // swapped in after the sandbox wrote the file.
    #[cfg(unix)]
    let file = {
        use std::os::unix::fs::OpenOptionsExt;
        let Ok(file) = std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(path)
        else {
            return Vec::new();
        };
        file
    };
    #[cfg(not(unix))]
    let file = {
        let Ok(metadata) = std::fs::symlink_metadata(path) else {
            return Vec::new();
        };
        if metadata.file_type().is_symlink() || !metadata.is_file() {
            return Vec::new();
        }
        let Ok(file) = std::fs::File::open(path) else {
            return Vec::new();
        };
        file
    };
    if !file.metadata().map(|meta| meta.is_file()).unwrap_or(false) {
        return Vec::new();
    }
    let mut bytes = Vec::new();
    if file
        .take(max_bytes.saturating_add(1))
        .read_to_end(&mut bytes)
        .is_err()
    {
        return Vec::new();
    }
    if bytes.len() as u64 > max_bytes {
        bytes.truncate(max_bytes as usize);
    }
    bytes
}

fn render_command_log(result: &BuildCommandResult) -> String {
    let mut text = String::from("--- stdout ---\n");
    push_lossy(&mut text, &result.stdout);
    if !text.ends_with('\n') {
        text.push('\n');
    }
    text.push_str("--- stderr ---\n");
    push_lossy(&mut text, &result.stderr);
    if !text.ends_with('\n') {
        text.push('\n');
    }
    redacted_capped(&text)
}

fn push_lossy(text: &mut String, bytes: &[u8]) {
    text.push_str(&String::from_utf8_lossy(bytes));
}

fn append_note(log: &mut String, note: &str) {
    log.push_str(note);
    let capped = redacted_capped(log);
    *log = capped;
}

/// Redact registered secrets, then cap on a UTF-8 boundary.
fn redacted_capped(text: &str) -> String {
    let scrubbed = lmhub_core::redact::scrub(text);
    truncate_utf8_bytes(&scrubbed, LOG_MAX_BYTES)
}

fn truncate_utf8_bytes(text: &str, max_bytes: u64) -> String {
    let max = max_bytes as usize;
    if text.len() <= max {
        return text.to_string();
    }
    let mut end = max;
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    text[..end].to_string()
}

/// Compare the workspace `package.json` with the task's exact pins.
///
/// Never a hard failure: a missing/invalid package.json simply reports every
/// expected dependency as missing. Versions are compared as exact strings.
pub fn dependency_check(workspace: &Path, task: &RunSpecTask) -> DependencyCheck {
    let mut expected: BTreeMap<String, String> = task.dependencies.clone();
    for (name, version) in &task.dev_dependencies {
        expected
            .entry(name.clone())
            .or_insert_with(|| version.clone());
    }

    let actual = read_package_versions(workspace);
    let Some(actual) = actual else {
        return DependencyCheck {
            missing: expected.keys().cloned().collect(),
            extra: Vec::new(),
            wrong_versions: Vec::new(),
        };
    };

    let mut missing = Vec::new();
    let mut wrong_versions = Vec::new();
    for (name, expected_version) in &expected {
        match actual.get(name) {
            None => missing.push(name.clone()),
            Some(actual_version) if actual_version != expected_version => {
                wrong_versions.push(WrongVersion {
                    name: name.clone(),
                    expected: expected_version.clone(),
                    actual: actual_version.clone(),
                });
            }
            Some(_) => {}
        }
    }
    let expected_names: BTreeSet<&String> = expected.keys().collect();
    let extra: Vec<String> = actual
        .keys()
        .filter(|name| !expected_names.contains(name))
        .cloned()
        .collect();

    DependencyCheck {
        missing,
        extra,
        wrong_versions,
    }
}

/// Cap for the dependency-check `package.json` read.
pub const MAX_PACKAGE_JSON_BYTES: u64 = 1024 * 1024;

/// Read a regular file without following a symlink and without unbounded
/// allocation. A symlink/FIFO/oversized file simply yields `None`; the check
/// then reports every expected pin as missing rather than failing the build.
fn read_regular_nofollow_capped(path: &Path, max_bytes: u64) -> Option<Vec<u8>> {
    use std::io::Read as _;
    #[cfg(unix)]
    let file = {
        use std::os::unix::fs::OpenOptionsExt;
        match std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(path)
        {
            Ok(file) => file,
            Err(_) => return None,
        }
    };
    #[cfg(not(unix))]
    let file = {
        let metadata = std::fs::symlink_metadata(path).ok()?;
        if metadata.file_type().is_symlink() || !metadata.is_file() {
            return None;
        }
        std::fs::File::open(path).ok()?
    };
    let metadata = file.metadata().ok()?;
    if !metadata.is_file() || metadata.len() > max_bytes {
        return None;
    }
    let mut bytes = Vec::new();
    file.take(max_bytes.saturating_add(1))
        .read_to_end(&mut bytes)
        .ok()?;
    if bytes.len() as u64 > max_bytes {
        return None;
    }
    Some(bytes)
}

/// Merge `dependencies` and `devDependencies` into one name → version map.
fn read_package_versions(workspace: &Path) -> Option<BTreeMap<String, String>> {
    let path = workspace.join("package.json");
    let bytes = read_regular_nofollow_capped(&path, MAX_PACKAGE_JSON_BYTES)?;
    let value: serde_json::Value = serde_json::from_slice(&bytes).ok()?;
    let mut versions = BTreeMap::new();
    for section in ["dependencies", "devDependencies"] {
        let Some(table) = value.get(section).and_then(|value| value.as_object()) else {
            continue;
        };
        for (name, version) in table {
            let rendered = version
                .as_str()
                .map(str::to_string)
                .unwrap_or_else(|| version.to_string());
            versions.insert(name.clone(), rendered);
        }
    }
    Some(versions)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    struct FakeRunner {
        install: Result<BuildCommandResult, BuildError>,
        build: Result<BuildCommandResult, BuildError>,
        calls: Mutex<Vec<&'static str>>,
        create_entry: bool,
    }

    impl FakeRunner {
        fn success(create_entry: bool) -> Self {
            Self {
                install: Ok(ok(7)),
                build: Ok(ok(11)),
                calls: Mutex::new(Vec::new()),
                create_entry,
            }
        }
    }

    fn ok(duration_ms: u64) -> BuildCommandResult {
        BuildCommandResult {
            exit_code: Some(0),
            timed_out: false,
            duration_ms,
            stdout: b"ok\n".to_vec(),
            stderr: Vec::new(),
        }
    }

    fn exit(code: i32, duration_ms: u64) -> BuildCommandResult {
        BuildCommandResult {
            exit_code: Some(code),
            timed_out: false,
            duration_ms,
            stdout: b"command output\n".to_vec(),
            stderr: b"command error\n".to_vec(),
        }
    }

    fn timed_out(duration_ms: u64) -> BuildCommandResult {
        BuildCommandResult {
            exit_code: None,
            timed_out: true,
            duration_ms,
            stdout: Vec::new(),
            stderr: b"killed\n".to_vec(),
        }
    }

    #[async_trait]
    impl BuildRunner for FakeRunner {
        async fn install(&self, _ctx: &BuildContext) -> Result<BuildCommandResult, BuildError> {
            self.calls.lock().unwrap().push("install");
            self.install.clone()
        }

        async fn build(&self, _ctx: &BuildContext) -> Result<BuildCommandResult, BuildError> {
            self.calls.lock().unwrap().push("build");
            if self.create_entry {
                let out = _ctx.workspace.join("out");
                std::fs::create_dir_all(&out).unwrap();
                std::fs::write(out.join("index.html"), "<html></html>").unwrap();
            }
            self.build.clone()
        }
    }

    fn context(root: &Path) -> BuildContext {
        BuildContext {
            workspace: root.join("workspace"),
            work_root: root.to_path_buf(),
            store_dir: root.join(".pnpm-store"),
            home_dir: root.join(".home"),
            tmp_dir: root.join("tmp"),
            capture_dir: root.join("capture"),
            run_as_uid: None,
            run_as_gid: None,
            timeout: Duration::from_secs(30),
            cancel: CancellationToken::new(),
        }
    }

    fn task() -> RunSpecTask {
        RunSpecTask {
            id: "website".into(),
            version: 1,
            system_prompt: "system".into(),
            prompt: "prompt".into(),
            prompt_sha256: "sha".into(),
            dependencies: BTreeMap::from([("next".into(), "16.4.6".into())]),
            dev_dependencies: BTreeMap::from([("@types/node".into(), "24.19.4".into())]),
            source_max_bytes: None,
        }
    }

    fn setup(root: &Path) {
        std::fs::create_dir_all(root.join("workspace")).unwrap();
        std::fs::create_dir_all(root.join("tmp")).unwrap();
        std::fs::create_dir_all(root.join(".home")).unwrap();
    }

    #[tokio::test]
    async fn install_failure_is_install_failed_and_build_is_not_run() {
        let dir = tempfile::tempdir().unwrap();
        setup(dir.path());
        let runner = FakeRunner {
            install: Ok(exit(1, 9)),
            build: Ok(ok(1)),
            calls: Mutex::new(Vec::new()),
            create_entry: true,
        };
        let artifacts = run_build(&runner, &context(dir.path()), &task()).await;
        assert_eq!(artifacts.status, BuildStatus::InstallFailed);
        assert_eq!(artifacts.install_exit_code, Some(1));
        assert_eq!(artifacts.build_exit_code, None);
        assert_eq!(artifacts.install_ms, 9);
        assert_eq!(artifacts.build_ms, 0);
        assert!(artifacts.install_log.contains("command error"));
        assert_eq!(artifacts.build_log, "not run: install failed\n");
        assert_eq!(runner.calls.lock().unwrap().as_slice(), ["install"]);
    }

    #[tokio::test]
    async fn build_failure_is_build_failed() {
        let dir = tempfile::tempdir().unwrap();
        setup(dir.path());
        let runner = FakeRunner {
            install: Ok(ok(7)),
            build: Ok(exit(2, 11)),
            calls: Mutex::new(Vec::new()),
            create_entry: true,
        };
        let artifacts = run_build(&runner, &context(dir.path()), &task()).await;
        assert_eq!(artifacts.status, BuildStatus::BuildFailed);
        assert_eq!(artifacts.build_exit_code, Some(2));
        assert_eq!(artifacts.build_ms, 11);
        assert!(artifacts.build_log.contains("command output"));
        assert_eq!(
            runner.calls.lock().unwrap().as_slice(),
            ["install", "build"]
        );
    }

    #[tokio::test]
    async fn missing_static_entry_is_build_failed_even_with_exit_zero() {
        let dir = tempfile::tempdir().unwrap();
        setup(dir.path());
        let runner = FakeRunner::success(false);
        let artifacts = run_build(&runner, &context(dir.path()), &task()).await;
        assert_eq!(artifacts.status, BuildStatus::BuildFailed);
        assert_eq!(artifacts.build_exit_code, Some(0));
        assert!(artifacts.build_log.contains("out/index.html"));
    }

    #[tokio::test]
    async fn timeout_is_timeout_for_either_phase() {
        let dir = tempfile::tempdir().unwrap();
        setup(dir.path());
        let install_timeout = FakeRunner {
            install: Ok(timed_out(3)),
            build: Ok(ok(1)),
            calls: Mutex::new(Vec::new()),
            create_entry: true,
        };
        let artifacts = run_build(&install_timeout, &context(dir.path()), &task()).await;
        assert_eq!(artifacts.status, BuildStatus::Timeout);
        assert_eq!(artifacts.build_log, "not run: install timed out\n");

        let build_timeout = FakeRunner {
            install: Ok(ok(3)),
            build: Ok(timed_out(5)),
            calls: Mutex::new(Vec::new()),
            create_entry: true,
        };
        let artifacts = run_build(&build_timeout, &context(dir.path()), &task()).await;
        assert_eq!(artifacts.status, BuildStatus::Timeout);
        assert_eq!(artifacts.build_ms, 5);
    }

    #[tokio::test]
    async fn successful_build_measures_both_phases() {
        let dir = tempfile::tempdir().unwrap();
        setup(dir.path());
        let runner = FakeRunner::success(true);
        let artifacts = run_build(&runner, &context(dir.path()), &task()).await;
        assert_eq!(artifacts.status, BuildStatus::Success);
        assert_eq!(artifacts.install_ms, 7);
        assert_eq!(artifacts.build_ms, 11);
        assert_eq!(artifacts.build_exit_code, Some(0));
        assert!(artifacts.build_log.contains("--- stdout ---"));
    }

    #[tokio::test]
    async fn infrastructure_errors_are_not_benchmark_failures() {
        let dir = tempfile::tempdir().unwrap();
        setup(dir.path());
        let runner = FakeRunner {
            install: Err(BuildError::Infrastructure {
                stage: "install",
                message: "pnpm is unavailable".into(),
            }),
            build: Ok(ok(1)),
            calls: Mutex::new(Vec::new()),
            create_entry: true,
        };
        let artifacts = run_build(&runner, &context(dir.path()), &task()).await;
        assert_eq!(artifacts.status, BuildStatus::NotRun);
        assert_eq!(
            artifacts.infrastructure_error.as_deref(),
            Some("install: pnpm is unavailable")
        );
        assert!(artifacts.install_log.contains("pnpm is unavailable"));
        assert_eq!(artifacts.install_exit_code, None);
    }

    #[tokio::test]
    async fn cancellation_during_build_is_timeout_and_terminal() {
        let dir = tempfile::tempdir().unwrap();
        setup(dir.path());
        let runner = FakeRunner {
            install: Ok(ok(7)),
            build: Err(BuildError::Cancelled { stage: "build" }),
            calls: Mutex::new(Vec::new()),
            create_entry: true,
        };
        let artifacts = run_build(&runner, &context(dir.path()), &task()).await;
        assert_eq!(artifacts.status, BuildStatus::Timeout);
        assert!(artifacts.build_log.contains("cancelled by worker shutdown"));
        assert!(artifacts.infrastructure_error.is_none());
    }

    #[cfg(unix)]
    #[test]
    fn capture_log_reads_refuse_symlinks() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("target.txt");
        std::fs::write(&target, "PRIVATE").unwrap();
        let link = dir.path().join("capture.out");
        std::os::unix::fs::symlink(&target, &link).unwrap();
        assert!(read_capped(&link, 1024).is_empty());
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "PRIVATE");
    }

    #[tokio::test]
    async fn logs_are_capped_and_redacted() {
        const SECRET: &str = "build-log-secret-4c21";
        lmhub_core::redact::register_extra(SECRET);
        let dir = tempfile::tempdir().unwrap();
        setup(dir.path());
        let huge = format!("{SECRET}\n{}", "x".repeat(LOG_MAX_BYTES as usize + 1024));
        let runner = FakeRunner {
            install: Ok(ok(1)),
            build: Ok(BuildCommandResult {
                exit_code: Some(0),
                timed_out: false,
                duration_ms: 1,
                stdout: huge.clone().into_bytes(),
                stderr: huge.into_bytes(),
            }),
            calls: Mutex::new(Vec::new()),
            create_entry: true,
        };
        let artifacts = run_build(&runner, &context(dir.path()), &task()).await;
        assert_eq!(artifacts.status, BuildStatus::Success);
        assert!(artifacts.build_log.len() as u64 <= LOG_MAX_BYTES);
        assert!(!artifacts.build_log.contains(SECRET));
    }

    #[test]
    fn dependency_check_reports_missing_extra_and_wrong_versions() {
        let dir = tempfile::tempdir().unwrap();
        let workspace = dir.path();
        std::fs::write(
            workspace.join("package.json"),
            r#"{
                "dependencies": {"next": "^16.4.6", "extra": "1.0.0"},
                "devDependencies": {"@types/node": "24.19.4"}
            }"#,
        )
        .unwrap();
        let check = dependency_check(workspace, &task());
        assert_eq!(check.missing, Vec::<String>::new());
        assert_eq!(check.extra, vec!["extra".to_string()]);
        assert_eq!(
            check.wrong_versions,
            vec![WrongVersion {
                name: "next".into(),
                expected: "16.4.6".into(),
                actual: "^16.4.6".into(),
            }]
        );
    }

    #[cfg(unix)]
    #[test]
    fn dependency_check_refuses_symlinked_and_oversized_package_json() {
        let dir = tempfile::tempdir().unwrap();
        let real = dir.path().join("real-package.json");
        std::fs::write(
            &real,
            r#"{"dependencies":{"next":"16.4.6"},"devDependencies":{"@types/node":"24.19.4"}}"#,
        )
        .unwrap();
        std::os::unix::fs::symlink(&real, dir.path().join("package.json")).unwrap();
        let check = dependency_check(dir.path(), &task());
        assert_eq!(check.missing, vec!["@types/node", "next"]);
        assert!(check.extra.is_empty());
        assert!(check.wrong_versions.is_empty());

        std::fs::remove_file(dir.path().join("package.json")).unwrap();
        std::fs::write(
            dir.path().join("package.json"),
            vec![b' '; (MAX_PACKAGE_JSON_BYTES + 1) as usize],
        )
        .unwrap();
        let check = dependency_check(dir.path(), &task());
        assert_eq!(check.missing, vec!["@types/node", "next"]);
    }

    #[test]
    fn dependency_check_missing_package_json_reports_all_expected_missing() {
        let dir = tempfile::tempdir().unwrap();
        let check = dependency_check(dir.path(), &task());
        assert_eq!(check.missing, vec!["@types/node", "next"]);
        assert!(check.extra.is_empty());
        assert!(check.wrong_versions.is_empty());
    }

    #[test]
    fn install_argv_and_env_are_fixed() {
        let ctx = BuildContext {
            workspace: PathBuf::from("/work/workspace"),
            work_root: PathBuf::from("/work"),
            store_dir: PathBuf::from("/work/.pnpm-store"),
            home_dir: PathBuf::from("/work/.home"),
            tmp_dir: PathBuf::from("/work/tmp"),
            capture_dir: PathBuf::from("/work/artifacts/capture"),
            run_as_uid: Some(1001),
            run_as_gid: Some(1001),
            timeout: Duration::from_secs(30),
            cancel: CancellationToken::new(),
        };
        assert_eq!(
            ctx.install_argv(),
            [
                "pnpm",
                "install",
                "--offline",
                "--no-frozen-lockfile",
                "--store-dir",
                "/work/.pnpm-store"
            ]
        );
        assert_eq!(ctx.build_argv(), ["pnpm", "build"]);
        let env: BTreeMap<String, String> = build_env().into_iter().collect();
        assert_eq!(env["CI"], "1");
        assert_eq!(env["NEXT_TELEMETRY_DISABLED"], "1");
        assert_eq!(env["COREPACK_ENABLE_PROJECT_SPEC"], "0");
        assert_eq!(env["NPM_CONFIG_REGISTRY"], NPM_REGISTRY);
    }

    #[tokio::test]
    #[ignore = "requires pnpm, an offline store and a real Next.js workspace"]
    async fn real_pnpm_build_is_optional() {
        let dir = tempfile::tempdir().unwrap();
        setup(dir.path());
        let ctx = context(dir.path());
        let artifacts = run_build(&SandboxBuildRunner, &ctx, &task()).await;
        assert!(
            artifacts.status != BuildStatus::Success,
            "empty workspace must not build"
        );
    }
}
