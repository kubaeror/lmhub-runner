//! Worker build/preview pipeline tests with fake runners.
//!
//! No pnpm, Chromium or network is used: the runner seams return
//! deterministic command results and create the static output the real build
//! would produce.

use lmhub_arena::build::{BuildCommandResult, BuildContext, BuildError, BuildRunner};
use lmhub_arena::preview::{ScreenshotRequest, Screenshots, Screenshotter};
use lmhub_arena::types::{
    RunSpecFile, RunSpecLimits, RunSpecProxy, RunSpecSandbox, RunSpecTask, RUN_SPEC_SCHEMA_VERSION,
};
use lmhub_arena::worker::{run_worker_with_root_and_runners, WorkerRunners};
use lmhub_core::{Capabilities, ModelInfo};
use serde_json::Value;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio_util::sync::CancellationToken;

const PNG: &[u8] = b"\x89PNG\r\n\x1a\narena-build-preview-test";

fn spec() -> RunSpecFile {
    RunSpecFile {
        schema_version: RUN_SPEC_SCHEMA_VERSION,
        internal_run_id: "internal-build-preview".into(),
        export_run_id: "website_2026-12-01T12-00-00-000Z".into(),
        arena_id: "arena-build-preview".into(),
        provider_id: "mock".into(),
        model: serde_json::to_value(ModelInfo {
            id: "mock-1".into(),
            name: "Mock One".into(),
            family: Some("Mock".into()),
            context_window: Some(8192),
            max_output: Some(1024),
            capabilities: Capabilities {
                tool_call: true,
                reasoning: true,
                prompt_caching: true,
                reasoning_levels: None,
                reasoning_budget_min: None,
                reasoning_budget_max: None,
            },
        })
        .unwrap(),
        reasoning: "high".into(),
        task: RunSpecTask {
            id: "website".into(),
            version: 1,
            system_prompt: "system".into(),
            prompt: "task".into(),
            prompt_sha256: "sha".into(),
            dependencies: BTreeMap::from([("next".into(), "16.4.6".into())]),
            dev_dependencies: BTreeMap::new(),
            source_max_bytes: None,
        },
        proxy: RunSpecProxy {
            socket: "/run/arena/llm.sock".into(),
            token: "run-token-build-preview".into(),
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
            read_file_max_bytes: 48000,
            write_file_max_bytes: 1_000_000,
            walk_max_depth: 12,
            walk_max_entries: 10_000,
        },
        pricing: None,
        agent_uid: 1001,
        agent_gid: 1001,
    }
}

fn write_spec(root: &Path) -> PathBuf {
    let path = root.join("spec.json");
    std::fs::write(&path, serde_json::to_vec_pretty(&spec()).unwrap()).unwrap();
    path
}

fn result(exit_code: Option<i32>, duration_ms: u64) -> BuildCommandResult {
    BuildCommandResult {
        exit_code,
        timed_out: false,
        duration_ms,
        stdout: b"command output\n".to_vec(),
        stderr: b"command error\n".to_vec(),
    }
}

struct FakeBuild {
    install_exit: Option<i32>,
    build_exit: Option<i32>,
    build_body: Option<&'static str>,
    install_error: Option<&'static str>,
}

#[async_trait::async_trait]
impl BuildRunner for FakeBuild {
    async fn install(&self, _ctx: &BuildContext) -> Result<BuildCommandResult, BuildError> {
        if let Some(message) = self.install_error {
            return Err(BuildError::Infrastructure {
                stage: "install",
                message: message.into(),
            });
        }
        Ok(result(self.install_exit, 7))
    }

    async fn build(&self, ctx: &BuildContext) -> Result<BuildCommandResult, BuildError> {
        if let Some(body) = self.build_body {
            std::fs::create_dir_all(ctx.workspace.join("out")).unwrap();
            std::fs::write(ctx.workspace.join("out/index.html"), body).unwrap();
        }
        Ok(result(self.build_exit, 11))
    }
}

struct FakeShots(Result<Screenshots, String>);

#[async_trait::async_trait]
impl Screenshotter for FakeShots {
    async fn capture(&self, _request: &ScreenshotRequest<'_>) -> Result<Screenshots, String> {
        tokio::time::sleep(Duration::from_millis(5)).await;
        self.0.clone()
    }
}

/// Build runner that deliberately outlives the 1 s disk-monitor tick so a
/// tiny `workMaxBytes` can trip during the build phase.
struct SlowInstallBuild;

#[async_trait::async_trait]
impl BuildRunner for SlowInstallBuild {
    async fn install(&self, _ctx: &BuildContext) -> Result<BuildCommandResult, BuildError> {
        tokio::time::sleep(Duration::from_millis(1_200)).await;
        Ok(result(Some(0), 7))
    }

    async fn build(&self, ctx: &BuildContext) -> Result<BuildCommandResult, BuildError> {
        std::fs::create_dir_all(ctx.workspace.join("out")).unwrap();
        std::fs::write(ctx.workspace.join("out/index.html"), "<html>ok</html>").unwrap();
        Ok(result(Some(0), 11))
    }
}

fn ok_shots() -> Arc<FakeShots> {
    Arc::new(FakeShots(Ok(Screenshots {
        desktop: PNG.to_vec(),
        mobile: PNG.to_vec(),
    })))
}

fn runners(build: FakeBuild, screenshots: Arc<FakeShots>) -> WorkerRunners {
    WorkerRunners {
        build: Arc::new(build),
        screenshots,
        cancel: None,
    }
}

fn public_result(root: &Path) -> Value {
    serde_json::from_slice(
        &std::fs::read(root.join("artifacts/export/public/result.json")).unwrap(),
    )
    .unwrap()
}

async fn run(root: &Path, build: FakeBuild, shots: Arc<FakeShots>) {
    let spec_path = write_spec(root);
    run_worker_with_root_and_runners(&spec_path, root, runners(build, shots))
        .await
        .unwrap();
}

#[tokio::test]
async fn install_failure_is_a_terminal_result_with_logs() {
    let root = tempfile::tempdir().unwrap();
    run(
        root.path(),
        FakeBuild {
            install_exit: Some(1),
            build_exit: Some(0),
            build_body: Some("<html>never</html>"),
            install_error: None,
        },
        ok_shots(),
    )
    .await;

    let result = public_result(root.path());
    assert_eq!(result["buildStatus"], "install_failed");
    assert_eq!(result["success"], false);
    assert_eq!(result["previewAvailable"], false);
    assert_eq!(result["build"]["exitCode"], Value::Null);
    assert_eq!(result["phases"]["installMs"], 7);
    assert_eq!(result["phases"]["buildMs"], 0);

    let private = root.path().join("artifacts/export/private");
    let install_log = std::fs::read_to_string(private.join("install.log")).unwrap();
    assert!(install_log.contains("command error"), "{install_log}");
    let build_log = std::fs::read_to_string(private.join("build.log")).unwrap();
    assert!(build_log.contains("not run: install failed"), "{build_log}");

    assert!(!root
        .path()
        .join("artifacts/export/public/preview-desktop.png")
        .exists());
    assert!(
        std::fs::read_dir(root.path().join("artifacts/export/preview"))
            .unwrap()
            .next()
            .is_none()
    );
}

#[tokio::test]
async fn missing_build_output_is_build_failed() {
    let root = tempfile::tempdir().unwrap();
    run(
        root.path(),
        FakeBuild {
            install_exit: Some(0),
            build_exit: Some(0),
            build_body: None,
            install_error: None,
        },
        ok_shots(),
    )
    .await;

    let result = public_result(root.path());
    assert_eq!(result["buildStatus"], "build_failed");
    assert_eq!(result["success"], false);
    assert_eq!(result["previewAvailable"], false);
}

#[tokio::test]
async fn runner_spawn_error_is_infrastructure_after_terminal_artifacts() {
    let root = tempfile::tempdir().unwrap();
    let spec_path = write_spec(root.path());
    let error = run_worker_with_root_and_runners(
        &spec_path,
        root.path(),
        runners(
            FakeBuild {
                install_exit: Some(0),
                build_exit: Some(0),
                build_body: Some("<html></html>"),
                install_error: Some("pnpm: command not found"),
            },
            ok_shots(),
        ),
    )
    .await
    .unwrap_err();
    assert!(
        error.to_string().contains("build infrastructure"),
        "{error}"
    );

    let result = public_result(root.path());
    assert_eq!(result["buildStatus"], "not_run");
    assert_eq!(result["success"], false);
    let install_log =
        std::fs::read_to_string(root.path().join("artifacts/export/private/install.log")).unwrap();
    assert!(
        install_log.contains("pnpm: command not found"),
        "{install_log}"
    );
}

struct CancelDuringBuild {
    started: Mutex<Option<tokio::sync::oneshot::Sender<()>>>,
}

#[async_trait::async_trait]
impl BuildRunner for CancelDuringBuild {
    async fn install(&self, ctx: &BuildContext) -> Result<BuildCommandResult, BuildError> {
        if let Some(started) = self.started.lock().unwrap().take() {
            let _ = started.send(());
        }
        ctx.cancel.cancelled().await;
        Err(BuildError::Cancelled { stage: "install" })
    }

    async fn build(&self, _ctx: &BuildContext) -> Result<BuildCommandResult, BuildError> {
        panic!("build must not run after cancellation")
    }
}

#[tokio::test]
async fn injected_cancel_during_build_still_writes_terminal_artifacts() {
    let root = tempfile::tempdir().unwrap();
    let spec_path = write_spec(root.path());
    let cancel = CancellationToken::new();
    let (started_tx, started_rx) = tokio::sync::oneshot::channel();
    let runners = WorkerRunners {
        build: Arc::new(CancelDuringBuild {
            started: Mutex::new(Some(started_tx)),
        }),
        screenshots: ok_shots(),
        cancel: Some(cancel.clone()),
    };
    let root_path = root.path().to_path_buf();
    let worker = tokio::spawn(async move {
        run_worker_with_root_and_runners(&spec_path, &root_path, runners).await
    });
    started_rx.await.unwrap();
    cancel.cancel();
    tokio::time::timeout(Duration::from_secs(10), worker)
        .await
        .expect("worker did not stop after cancellation")
        .unwrap()
        .unwrap();

    let result = public_result(root.path());
    assert_eq!(result["buildStatus"], "timeout");
    assert_eq!(result["success"], false);
    assert_eq!(result["previewAvailable"], false);
    let install_log =
        std::fs::read_to_string(root.path().join("artifacts/export/private/install.log")).unwrap();
    assert!(
        install_log.contains("cancelled by worker shutdown"),
        "{install_log}"
    );
}

#[tokio::test]
async fn screenshot_failure_keeps_the_build_successful_but_preview_unavailable() {
    let root = tempfile::tempdir().unwrap();
    run(
        root.path(),
        FakeBuild {
            install_exit: Some(0),
            build_exit: Some(0),
            build_body: Some("<html>ok</html>"),
            install_error: None,
        },
        Arc::new(FakeShots(Err("chromium crashed".into()))),
    )
    .await;

    let result = public_result(root.path());
    assert_eq!(result["buildStatus"], "success");
    assert_eq!(result["success"], true, "preview is not a success input");
    assert_eq!(result["previewAvailable"], false);
    assert!(result["phases"]["screenshotMs"].as_u64().unwrap() >= 5);

    let export = root.path().join("artifacts/export");
    assert!(!export.join("public/preview-desktop.png").exists());
    assert!(!export.join("public/preview-mobile.png").exists());
    assert!(std::fs::read_dir(export.join("preview"))
        .unwrap()
        .next()
        .is_none());
    let diagnostic = std::fs::read_to_string(export.join("private/preview-error.txt"))
        .expect("private diagnostic");
    assert!(diagnostic.contains("chromium crashed"), "{diagnostic}");
    assert!(
        !export.join("public/preview-error.txt").exists(),
        "preview diagnostics must never be public"
    );
}

#[tokio::test]
async fn non_static_output_makes_the_preview_unavailable_without_failing_the_run() {
    let root = tempfile::tempdir().unwrap();
    // Build succeeds, but `out/` contains server code and must not be published.
    let spec_path = write_spec(root.path());
    let runners = WorkerRunners {
        build: Arc::new(ServerOutputBuild),
        screenshots: ok_shots(),
        cancel: None,
    };
    run_worker_with_root_and_runners(&spec_path, root.path(), runners)
        .await
        .unwrap();

    let result = public_result(root.path());
    assert_eq!(result["buildStatus"], "success");
    assert_eq!(result["success"], true);
    assert_eq!(result["previewAvailable"], false);
    let preview = root.path().join("artifacts/export/preview");
    assert!(std::fs::read_dir(preview).unwrap().next().is_none());
    let diagnostic = std::fs::read_to_string(
        root.path()
            .join("artifacts/export/private/preview-error.txt"),
    )
    .expect("private preview diagnostic");
    assert!(diagnostic.contains("server code"), "{diagnostic}");
}

struct ServerOutputBuild;

#[async_trait::async_trait]
impl BuildRunner for ServerOutputBuild {
    async fn install(&self, _ctx: &BuildContext) -> Result<BuildCommandResult, BuildError> {
        Ok(result(Some(0), 3))
    }

    async fn build(&self, ctx: &BuildContext) -> Result<BuildCommandResult, BuildError> {
        let out = ctx.workspace.join("out");
        std::fs::create_dir_all(out.join("_next/server/app")).unwrap();
        std::fs::write(out.join("index.html"), "<html>ok</html>").unwrap();
        std::fs::write(out.join("_next/server/app/page.js"), "server").unwrap();
        Ok(result(Some(0), 5))
    }
}

#[tokio::test]
async fn dependency_check_is_public_and_never_fails_the_build() {
    let root = tempfile::tempdir().unwrap();
    run(
        root.path(),
        FakeBuild {
            install_exit: Some(0),
            build_exit: Some(0),
            build_body: Some("<html>ok</html>"),
            install_error: None,
        },
        ok_shots(),
    )
    .await;

    // The mock agent wrote a broader package.json than this spec pins. The
    // check reports the metric and the build still succeeds.
    let result = public_result(root.path());
    assert_eq!(result["buildStatus"], "success");
    assert_eq!(result["success"], true);
    assert!(result["dependencyCheck"]["extra"]
        .as_array()
        .unwrap()
        .iter()
        .any(|name| name == "react"));
    assert!(result["dependencyCheck"]["missing"]
        .as_array()
        .unwrap()
        .is_empty());
    let private: Value = serde_json::from_slice(
        &std::fs::read(
            root.path()
                .join("artifacts/export/private/dependency-check.json"),
        )
        .unwrap(),
    )
    .unwrap();
    assert_eq!(private, result["dependencyCheck"]);
    assert!(
        !root
            .path()
            .join("artifacts/export/private/preview-error.txt")
            .exists(),
        "a successful preview must not leave a failure diagnostic"
    );
}

#[tokio::test]
async fn work_disk_cap_cancels_the_run_and_records_a_terminal_error() {
    let root = tempfile::tempdir().unwrap();
    let mut spec = spec();
    spec.limits.work_max_bytes = 1;
    let spec_path = root.path().join("spec.json");
    std::fs::write(&spec_path, serde_json::to_vec_pretty(&spec).unwrap()).unwrap();
    run_worker_with_root_and_runners(
        &spec_path,
        root.path(),
        WorkerRunners {
            build: Arc::new(SlowInstallBuild),
            screenshots: ok_shots(),
            cancel: None,
        },
    )
    .await
    .unwrap();

    let agent_log = std::fs::read_to_string(root.path().join("artifacts/agent/errors.log"))
        .expect("agent errors.log");
    assert!(
        agent_log.contains("work_disk_limit"),
        "terminal artifacts must record the disk cap: {agent_log}"
    );
    assert!(
        agent_log.contains("1-byte soft cap"),
        "the configured cap is reported: {agent_log}"
    );
    let result = public_result(root.path());
    assert!(
        result["errors"]
            .as_array()
            .unwrap()
            .iter()
            .any(|line| line.as_str().unwrap_or("").contains("work_disk_limit")),
        "public result errors carry the terminal disk failure: {result}"
    );
}
