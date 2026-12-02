//! End-to-end security and export tests for the Phase 0 worker.
//!
//! These tests use the real worker pipeline against a temporary `/work` root.
//! They never touch the network, Docker or a database.

use lmhub_arena::build::{BuildCommandResult, BuildContext, BuildError, BuildRunner};
use lmhub_arena::export::{
    validate_preview_tar, write_source_archive, ArtifactManifest, ConversationFile, ExportError,
    PreviewError, DEFAULT_SOURCE_MAX_BYTES,
};
use lmhub_arena::preview::{ScreenshotRequest, Screenshots, Screenshotter};
use lmhub_arena::secrets::scan_source_tar;
use lmhub_arena::types::{
    RunSpecFile, RunSpecLimits, RunSpecProxy, RunSpecSandbox, RunSpecTask, RUN_SPEC_SCHEMA_VERSION,
};
use lmhub_arena::worker::{run_worker_with_root_and_runners, WorkerRunners};
use lmhub_core::{Capabilities, ModelInfo};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

fn mock_spec(task_prompt: &str) -> RunSpecFile {
    let model = ModelInfo {
        id: "mock-1".into(),
        name: "Mock One".into(),
        family: Some("Mock".into()),
        context_window: Some(8192),
        max_output: Some(1024),
        capabilities: Capabilities {
            tool_call: true,
            reasoning: true,
            prompt_caching: true,
            reasoning_budget_min: None,
            reasoning_budget_max: None,
            reasoning_levels: None,
        },
    };
    RunSpecFile {
        schema_version: RUN_SPEC_SCHEMA_VERSION,
        internal_run_id: "internal-run-0001".into(),
        export_run_id: "website_2026-12-01T12-00-00-000Z".into(),
        arena_id: "arena-0001".into(),
        provider_id: "mock".into(),
        model: serde_json::to_value(model).unwrap(),
        reasoning: "high".into(),
        task: RunSpecTask {
            id: "website".into(),
            version: 1,
            system_prompt: "You are a precise static-site engineer.".into(),
            prompt: task_prompt.into(),
            prompt_sha256: "fixture-sha".into(),
            dependencies: BTreeMap::from([
                ("next".into(), "16.4.6".into()),
                ("react".into(), "19.3.1".into()),
                ("react-dom".into(), "19.3.1".into()),
                ("typescript".into(), "5.9.3".into()),
                ("tailwindcss".into(), "4.3.5".into()),
                ("@tailwindcss/postcss".into(), "4.3.5".into()),
                ("postcss".into(), "8.5.34".into()),
            ]),
            dev_dependencies: BTreeMap::from([
                ("@types/node".into(), "24.19.4".into()),
                ("@types/react".into(), "19.3.3".into()),
                ("@types/react-dom".into(), "19.3.0".into()),
            ]),
            source_max_bytes: None,
        },
        proxy: RunSpecProxy {
            socket: "/run/arena/llm.sock".into(),
            token: "run-token-0123456789abcdef".into(),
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
        pricing: Some(json!({
            "pricing": {
                "input_per_million_usd": 1.1,
                "output_per_million_usd": 4.4,
                "cache_read_per_million_usd": 0.3,
                "cache_write_per_million_usd": 3.75
            },
            "source": "models.dev",
            "fetched_at": "2026-12-01T00:00:00.000Z",
            "snapshot_version": "fixture"
        })),
        agent_uid: 1001,
        agent_gid: 1001,
    }
}

fn write_spec(root: &Path, spec: &RunSpecFile) -> PathBuf {
    let path = root.join("spec.json");
    std::fs::write(&path, serde_json::to_vec_pretty(spec).unwrap()).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
    }
    path
}

const TEST_PNG: &[u8] = b"\x89PNG\r\n\x1a\narena-test";

struct TestBuild;

fn command_ok(duration_ms: u64) -> BuildCommandResult {
    BuildCommandResult {
        exit_code: Some(0),
        timed_out: false,
        duration_ms,
        stdout: b"ok\n".to_vec(),
        stderr: Vec::new(),
    }
}

#[async_trait::async_trait]
impl BuildRunner for TestBuild {
    async fn install(&self, _ctx: &BuildContext) -> Result<BuildCommandResult, BuildError> {
        Ok(command_ok(7))
    }

    async fn build(&self, ctx: &BuildContext) -> Result<BuildCommandResult, BuildError> {
        let out = ctx.workspace.join("out");
        std::fs::create_dir_all(&out).unwrap();
        std::fs::write(out.join("index.html"), "<html>test</html>").unwrap();
        Ok(command_ok(11))
    }
}

struct TestScreenshots;

#[async_trait::async_trait]
impl Screenshotter for TestScreenshots {
    async fn capture(&self, _request: &ScreenshotRequest<'_>) -> Result<Screenshots, String> {
        tokio::time::sleep(Duration::from_millis(5)).await;
        Ok(Screenshots {
            desktop: TEST_PNG.to_vec(),
            mobile: TEST_PNG.to_vec(),
        })
    }
}

fn test_runners() -> WorkerRunners {
    WorkerRunners {
        build: Arc::new(TestBuild),
        screenshots: Arc::new(TestScreenshots),
        cancel: None,
    }
}

async fn run_worker(spec_path: &Path, root: &Path) -> Result<(), lmhub_arena::worker::WorkerError> {
    run_worker_with_root_and_runners(spec_path, root, test_runners()).await
}

fn read_tar_paths(path: &Path) -> Vec<String> {
    let file = std::fs::File::open(path).unwrap();
    let decoder = flate2::read::GzDecoder::new(file);
    let mut archive = tar::Archive::new(decoder);
    archive
        .entries()
        .unwrap()
        .map(|entry| entry.unwrap().path().unwrap().to_string_lossy().to_string())
        .collect()
}

fn dir_names(path: &Path) -> BTreeSet<String> {
    std::fs::read_dir(path)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().to_string())
        .collect()
}

#[tokio::test]
async fn mock_worker_writes_the_exact_private_public_preview_layout() {
    let root = tempfile::tempdir().unwrap();
    let spec = mock_spec("Create the static site exactly from the task prompt.");
    let spec_path = write_spec(root.path(), &spec);

    run_worker(&spec_path, root.path()).await.unwrap();
    assert!(!spec_path.exists(), "the worker must unlink its spec");

    let artifacts = root.path().join("artifacts");
    assert!(artifacts.join("agent/statistics.json").is_file());
    assert!(artifacts.join("agent/events.jsonl").is_file());
    let private = artifacts.join("export/private");
    let public = artifacts.join("export/public");
    let preview = artifacts.join("export/preview");

    let private_expected: BTreeSet<String> = [
        "source.tar.gz",
        "artifact-manifest.json",
        "statistics.json",
        "events.jsonl",
        "conversation.json",
        "build.log",
        "install.log",
        "dependency-check.json",
    ]
    .into_iter()
    .map(str::to_string)
    .collect();
    assert_eq!(dir_names(&private), private_expected);

    // Public contains the result plus the two display screenshots; source,
    // logs and the conversation must never appear there.
    assert_eq!(
        dir_names(&public),
        ["preview-desktop.png", "preview-mobile.png", "result.json"]
            .into_iter()
            .map(str::to_string)
            .collect()
    );
    assert_eq!(
        dir_names(&preview),
        ["preview.json", "preview.tar.gz"]
            .into_iter()
            .map(str::to_string)
            .collect()
    );

    // Private statistics/events are byte-for-byte copies.
    assert_eq!(
        std::fs::read(private.join("statistics.json")).unwrap(),
        std::fs::read(artifacts.join("agent/statistics.json")).unwrap()
    );
    assert_eq!(
        std::fs::read(private.join("events.jsonl")).unwrap(),
        std::fs::read(artifacts.join("agent/events.jsonl")).unwrap()
    );
    for log in ["build.log", "install.log"] {
        let text = std::fs::read_to_string(private.join(log)).unwrap();
        assert!(text.contains("--- stdout ---"), "{log}: {text}");
        assert!(text.contains("ok"), "{log}: {text}");
    }
    let dependency: Value =
        serde_json::from_slice(&std::fs::read(private.join("dependency-check.json")).unwrap())
            .unwrap();
    assert_eq!(dependency["missing"], json!([]));
    assert_eq!(dependency["extra"], json!([]));
    assert_eq!(dependency["wrongVersions"], json!([]));

    // Source tar root is the workspace (no `workspace/` prefix), includes the
    // mock tree, and excludes build trees (none were created by the mock).
    let source_path = private.join("source.tar.gz");
    let source_paths = read_tar_paths(&source_path);
    let expected_source = vec![
        "app/globals.css",
        "app/layout.tsx",
        "app/page.tsx",
        "next.config.mjs",
        "package.json",
        "postcss.config.mjs",
        "tsconfig.json",
    ];
    assert_eq!(source_paths, expected_source);
    let mut sorted = source_paths.clone();
    sorted.sort();
    assert_eq!(sorted, source_paths, "tar paths must be sorted");

    // The manifest mirrors the tar and carries safe, sorted, hashed paths.
    let manifest: ArtifactManifest =
        serde_json::from_slice(&std::fs::read(private.join("artifact-manifest.json")).unwrap())
            .unwrap();
    assert_eq!(manifest.run_id, spec.export_run_id);
    assert_eq!(manifest.model, "mock-1");
    let manifest_paths: Vec<String> = manifest.entries.iter().map(|e| e.path.clone()).collect();
    assert_eq!(manifest_paths, source_paths);
    for entry in &manifest.entries {
        assert!(!entry.path.starts_with('/'), "absolute manifest path");
        assert!(!entry.path.split('/').any(|part| part == ".."));
        assert!(!entry.path.chars().any(char::is_control));
        assert_eq!(entry.sha256.len(), 64);
        assert!(entry.size > 0);
    }
    let produced: Vec<&str> = manifest
        .entries
        .iter()
        .filter(|e| e.produced_by_tool.as_deref() == Some("write_file"))
        .map(|e| e.path.as_str())
        .collect();
    assert!(produced.contains(&"app/page.tsx"));

    // Conversation maps system first, then user/assistant/tool entries.
    let conversation: ConversationFile =
        serde_json::from_slice(&std::fs::read(private.join("conversation.json")).unwrap()).unwrap();
    assert_eq!(conversation.entries[0].entry_type, "system");
    assert!(conversation.entries[0]
        .content
        .as_deref()
        .unwrap()
        .contains("Available commands"));
    let kinds: BTreeSet<&str> = conversation
        .entries
        .iter()
        .map(|e| e.entry_type.as_str())
        .collect();
    for expected in ["system", "user", "assistant", "tool_call", "tool_result"] {
        assert!(kinds.contains(expected), "missing {expected} entry");
    }

    // Public result: derived, versioned, no private material.
    let result_text = std::fs::read_to_string(public.join("result.json")).unwrap();
    assert!(!result_text.contains("app/page.tsx"));
    assert!(!result_text.contains("package.json"));
    assert!(!result_text.contains("run-token"));
    let result: Value = serde_json::from_str(&result_text).unwrap();
    assert_eq!(result["runId"], spec.export_run_id);
    assert_eq!(result["scenario"], "website");
    assert_eq!(result["status"], "completed");
    assert_eq!(result["agentStatus"], "completed");
    assert_eq!(result["buildStatus"], "success");
    assert_eq!(result["success"], true);
    assert_eq!(result["previewAvailable"], true);
    assert_eq!(result["phases"]["installMs"], 7);
    assert_eq!(result["phases"]["buildMs"], 11);
    assert!(result["phases"]["screenshotMs"].as_u64().unwrap() >= 5);
    assert_eq!(result["model"], "mock-1");
    assert!(
        result["costUsd"].is_number(),
        "known pricing must map to a number"
    );
    assert_eq!(result["phases"]["queueMs"], 0);

    // The public interval includes install/build/screenshot, not just the
    // agent loop.
    let stats: Value =
        serde_json::from_slice(&std::fs::read(artifacts.join("agent/statistics.json")).unwrap())
            .unwrap();
    assert_eq!(result["startedAt"], stats["startedAt"]);
    assert_ne!(result["finishedAt"], stats["finishedAt"]);
    assert_eq!(
        result["durationMs"],
        result["phases"]["agentMs"].as_u64().unwrap()
            + result["phases"]["installMs"].as_u64().unwrap()
            + result["phases"]["buildMs"].as_u64().unwrap()
            + result["phases"]["screenshotMs"].as_u64().unwrap()
    );
    let started: jiff::Timestamp = result["startedAt"].as_str().unwrap().parse().unwrap();
    let finished: jiff::Timestamp = result["finishedAt"].as_str().unwrap().parse().unwrap();
    assert_eq!(
        finished.as_millisecond() - started.as_millisecond(),
        result["durationMs"].as_u64().unwrap() as i64
    );

    let preview_manifest: Value =
        serde_json::from_slice(&std::fs::read(preview.join("preview.json")).unwrap()).unwrap();
    assert_eq!(preview_manifest["schemaVersion"], 1);
    assert_eq!(preview_manifest["runId"], spec.export_run_id);
    assert_eq!(preview_manifest["model"], "mock/mock-1");
    assert_eq!(preview_manifest["entry"], "index.html");
    assert_eq!(preview_manifest["staticExport"], true);
    assert_eq!(preview_manifest["routes"], json!(["/"]));
    assert_eq!(preview_manifest["build"]["status"], "success");
    assert!(preview_manifest["previewSha256"].as_str().unwrap().len() == 64);
    assert!(preview_manifest["sourceSha256"].as_str().unwrap().len() == 64);

    // Artifacts are worker-private.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&artifacts).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o700, "artifacts directory must be 0700");
    }
}

#[tokio::test]
async fn worker_waits_for_a_delayed_spec() {
    let root = tempfile::tempdir().unwrap();
    let spec_path = root.path().join("spec.json");
    let bytes = serde_json::to_vec_pretty(&mock_spec("Delayed spec copy.")).unwrap();
    let writer_path = spec_path.clone();
    tokio::spawn(async move {
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        std::fs::write(&writer_path, bytes).unwrap();
    });

    run_worker(&spec_path, root.path()).await.unwrap();
    assert!(
        !spec_path.exists(),
        "the worker must unlink the spec before the agent sees it"
    );
    assert!(root
        .path()
        .join("artifacts/export/public/result.json")
        .is_file());
}

#[tokio::test]
async fn worker_parses_a_two_chunk_delayed_spec() {
    let root = tempfile::tempdir().unwrap();
    let spec_path = root.path().join("spec.json");
    let bytes = serde_json::to_vec_pretty(&mock_spec("Two chunk spec copy.")).unwrap();
    let split = bytes.len() / 2;
    let (head, tail) = (bytes[..split].to_vec(), bytes[split..].to_vec());
    let writer_path = spec_path.clone();
    tokio::spawn(async move {
        use std::io::Write as _;
        std::fs::write(&writer_path, &head).unwrap();
        tokio::time::sleep(std::time::Duration::from_millis(250)).await;
        let mut file = std::fs::OpenOptions::new()
            .append(true)
            .open(&writer_path)
            .unwrap();
        file.write_all(&tail).unwrap();
        file.flush().unwrap();
    });

    run_worker(&spec_path, root.path()).await.unwrap();
    assert!(!spec_path.exists(), "the complete spec must be unlinked");
    assert!(root
        .path()
        .join("artifacts/export/public/result.json")
        .is_file());
}

#[tokio::test]
async fn source_tar_excludes_build_trees_env_symlinks_and_special_files() {
    let root = tempfile::tempdir().unwrap();
    let ws = root.path().join("workspace");
    for dir in [
        "src",
        "node_modules/pkg",
        ".next",
        "out",
        "dist",
        ".git",
        ".turbo",
        ".pnpm-store",
        ".home",
        ".tmp",
        ".env.d",
    ] {
        std::fs::create_dir_all(ws.join(dir)).unwrap();
    }
    std::fs::write(ws.join("src/main.ts"), "export {}").unwrap();
    std::fs::write(ws.join("package.json"), "{}").unwrap();
    std::fs::write(ws.join(".env"), "SECRET=1").unwrap();
    std::fs::write(ws.join(".env.production"), "SECRET=2").unwrap();
    std::fs::write(ws.join("node_modules/pkg/index.js"), "x").unwrap();
    std::fs::write(ws.join(".next/build.js"), "x").unwrap();
    std::fs::write(ws.join("out/index.html"), "x").unwrap();
    std::fs::write(ws.join("dist/app.js"), "x").unwrap();
    std::fs::write(ws.join(".git/config"), "x").unwrap();
    std::fs::write(ws.join(".turbo/cache"), "x").unwrap();
    std::fs::write(ws.join(".pnpm-store/index"), "x").unwrap();
    std::fs::write(ws.join(".home/capture"), "x").unwrap();
    std::fs::write(ws.join(".tmp/command.out"), "x").unwrap();
    std::fs::write(ws.join(".env.d/secret"), "x").unwrap();
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(ws.join("src/main.ts"), ws.join("link.ts")).unwrap();
        let fifo = std::ffi::CString::new(ws.join("pipe").to_string_lossy().as_bytes()).unwrap();
        let rc = unsafe { libc::mkfifo(fifo.as_ptr(), 0o600) };
        assert_eq!(rc, 0, "mkfifo failed");
    }

    let dest = root.path().join("source.tar.gz");
    let archive = write_source_archive(&ws, &dest, DEFAULT_SOURCE_MAX_BYTES).unwrap();
    let paths: Vec<String> = archive.entries.iter().map(|e| e.path.clone()).collect();
    assert_eq!(paths, ["package.json", "src/main.ts"]);
    assert_eq!(read_tar_paths(&dest), paths);

    // Tar paths are relative, safe and sorted; no symlink entries exist.
    let file = std::fs::File::open(&dest).unwrap();
    let mut tar = tar::Archive::new(flate2::read::GzDecoder::new(file));
    for entry in tar.entries().unwrap() {
        let entry = entry.unwrap();
        let path = entry.path().unwrap().to_string_lossy().to_string();
        assert!(!path.starts_with('/'), "{path}");
        assert!(!path.split('/').any(|p| p == ".."), "{path}");
        assert!(
            entry.header().entry_type().is_file(),
            "{path} is not a file"
        );
    }
}

#[tokio::test]
async fn source_archive_fails_clearly_when_over_the_cap() {
    let root = tempfile::tempdir().unwrap();
    let ws = root.path().join("workspace");
    std::fs::create_dir_all(&ws).unwrap();
    std::fs::write(ws.join("big.txt"), "0123456789ABCDEF").unwrap();
    let dest = root.path().join("source.tar.gz");
    let err = write_source_archive(&ws, &dest, 8).unwrap_err();
    match &err {
        ExportError::SourceTooLarge {
            total_bytes,
            max_bytes,
        } => {
            assert_eq!(*total_bytes, 16);
            assert_eq!(*max_bytes, 8);
        }
        other => panic!("expected source_too_large, got {other:?}"),
    }
    assert!(err.to_string().starts_with("source_too_large"));
    assert!(!dest.exists());
}

#[tokio::test]
async fn planted_registered_secret_fails_the_export_and_leaves_no_public_result() {
    const SECRET: &str = "planted-registered-secret-9f3a71";
    lmhub_core::redact::register_extra(SECRET);

    let root = tempfile::tempdir().unwrap();
    let spec = mock_spec(&format!("Use the value {SECRET} while building the site."));
    let spec_path = write_spec(root.path(), &spec);

    let err = run_worker(&spec_path, root.path()).await.unwrap_err();
    let message = err.to_string();
    assert!(message.contains("secret"), "{message}");
    assert!(
        !message.contains(SECRET),
        "error leaked the secret: {message}"
    );
    assert!(
        !root
            .path()
            .join("artifacts/export/public/result.json")
            .exists(),
        "a failed scan must not leave a public result"
    );
}

#[tokio::test]
async fn key_pattern_in_source_archive_is_detected() {
    let root = tempfile::tempdir().unwrap();
    let ws = root.path().join("workspace");
    std::fs::create_dir_all(&ws).unwrap();
    std::fs::write(ws.join("leak.txt"), "token = sk-live-not-a-real-key").unwrap();
    let dest = root.path().join("source.tar.gz");
    write_source_archive(&ws, &dest, DEFAULT_SOURCE_MAX_BYTES).unwrap();
    let err = scan_source_tar(&dest).unwrap_err();
    let message = err.to_string();
    assert!(message.contains("leak.txt"), "{message}");
    assert!(!message.contains("sk-live-not-a-real-key"), "{message}");
}

fn write_tar(path: &Path, entries: &[(&str, &[u8])]) {
    let file = std::fs::File::create(path).unwrap();
    let mut builder = tar::Builder::new(file);
    for (name, data) in entries {
        let mut header = tar::Header::new_gnu();
        header.set_path(name).unwrap();
        header.set_size(data.len() as u64);
        header.set_mode(0o644);
        header.set_cksum();
        builder.append(&header, *data).unwrap();
    }
    builder.finish().unwrap();
}

fn write_tar_raw_name(path: &Path, name: &str, data: &[u8]) {
    let file = std::fs::File::create(path).unwrap();
    let mut builder = tar::Builder::new(file);
    let mut header = tar::Header::new_gnu();
    header.set_path("placeholder").unwrap();
    header.set_size(data.len() as u64);
    header.set_mode(0o644);
    let bytes = header.as_mut_bytes();
    bytes[..name.len()].copy_from_slice(name.as_bytes());
    for byte in &mut bytes[name.len()..100] {
        *byte = 0;
    }
    header.set_cksum();
    builder.append(&header, data).unwrap();
    builder.finish().unwrap();
}

#[test]
fn preview_validation_rejects_maps_source_env_and_symlinks() {
    let dir = tempfile::tempdir().unwrap();

    let map = dir.path().join("map.tar");
    write_tar(&map, &[("_next/static/app.js.map", b"{}")]);
    assert!(matches!(
        validate_preview_tar(&map, 1024),
        Err(PreviewError::SourceMap(_))
    ));

    for name in [
        "app/page.tsx",
        "app/layout.tsx",
        "app/client.jsx",
        "types.d.ts",
    ] {
        let tar_path = dir.path().join("source.tar");
        write_tar(&tar_path, &[(name, b"x")]);
        assert!(
            matches!(
                validate_preview_tar(&tar_path, 1024),
                Err(PreviewError::SourceFile(_))
            ),
            "{name} must be rejected"
        );
    }

    let env = dir.path().join("env.tar");
    write_tar(&env, &[(".env.local", b"SECRET=1")]);
    assert!(matches!(
        validate_preview_tar(&env, 1024),
        Err(PreviewError::EnvFile(_))
    ));

    let dependencies = dir.path().join("deps.tar");
    write_tar(&dependencies, &[("node_modules/x.js", b"x")]);
    assert!(matches!(
        validate_preview_tar(&dependencies, 1024),
        Err(PreviewError::NodeModules(_))
    ));

    let unsafe_path = dir.path().join("unsafe.tar");
    write_tar_raw_name(&unsafe_path, "../escape.js", b"x");
    assert!(matches!(
        validate_preview_tar(&unsafe_path, 1024),
        Err(PreviewError::UnsafePath(_))
    ));

    let absolute_path = dir.path().join("absolute.tar");
    write_tar_raw_name(&absolute_path, "/etc/passwd", b"x");
    assert!(matches!(
        validate_preview_tar(&absolute_path, 1024),
        Err(PreviewError::UnsafePath(_))
    ));

    // Symlink entry: header path is safe, but the type is forbidden.
    let symlink = dir.path().join("symlink.tar");
    let file = std::fs::File::create(&symlink).unwrap();
    let mut builder = tar::Builder::new(file);
    let mut header = tar::Header::new_gnu();
    header.set_path("index.html").unwrap();
    header.set_entry_type(tar::EntryType::Symlink);
    header.set_link_name("/etc/passwd").unwrap();
    header.set_size(0);
    header.set_mode(0o777);
    header.set_cksum();
    builder.append(&header, std::io::empty()).unwrap();
    builder.finish().unwrap();
    assert!(matches!(
        validate_preview_tar(&symlink, 1024),
        Err(PreviewError::SpecialEntry(_))
    ));

    let too_large = dir.path().join("large.tar");
    write_tar(&too_large, &[("index.html", b"0123456789")]);
    assert!(matches!(
        validate_preview_tar(&too_large, 5),
        Err(PreviewError::TooLarge { .. })
    ));
}

/// Root-only: an agent command running as the spec's UID/GID must not be able
/// to write the root-owned 0700 artifacts tree. CI/dev runs as non-root and
/// skips this; production workers run as root.
#[cfg(unix)]
#[tokio::test]
async fn agent_commands_cannot_write_artifacts_when_root() {
    if unsafe { libc::geteuid() } != 0 {
        return;
    }
    let probe = std::process::Command::new("python3")
        .arg("--version")
        .output();
    if probe.map(|p| !p.status.success()).unwrap_or(true) {
        return;
    }

    use lmhub_sandbox::{SandboxConfig, SandboxRuntime, ToolRuntime};
    use std::os::unix::fs::PermissionsExt;
    use std::time::Duration;

    let root = tempfile::tempdir().unwrap();
    std::fs::set_permissions(root.path(), std::fs::Permissions::from_mode(0o755)).unwrap();
    let ws = root.path().join("workspace");
    std::fs::create_dir_all(&ws).unwrap();
    std::fs::set_permissions(&ws, std::fs::Permissions::from_mode(0o777)).unwrap();
    let artifacts = root.path().join("artifacts");
    std::fs::create_dir_all(&artifacts).unwrap();
    std::fs::set_permissions(&artifacts, std::fs::Permissions::from_mode(0o700)).unwrap();

    let rt = ToolRuntime::create(
        &ws,
        SandboxConfig {
            allowed_commands: vec!["python3".into()],
            command_timeout: Duration::from_secs(10),
            read_file_max_bytes: 4096,
            write_file_max_bytes: 4096,
            runtime: SandboxRuntime::Legacy,
            allow_legacy_commands: true,
            walk_max_depth: 4,
            walk_max_entries: 100,
            run_as_uid: Some(1001),
            run_as_gid: Some(1001),
            home_dir: None,
            tmp_dir: None,
            capture_dir: None,
        },
    )
    .unwrap();
    let escape = artifacts.join("escape.txt");
    let script = format!("open({:?}, 'w').write('escaped')", escape.to_string_lossy());
    let out = rt
        .execute("run_command", &json!({"argv": ["python3", "-c", script]}))
        .await;
    assert!(
        !out.success,
        "agent command wrote into artifacts: {}",
        out.summary
    );
    assert!(!escape.exists(), "artifact escape file exists");
}

/// Root-only positive test: explicit HOME/TMPDIR passed outside the workspace
/// must be writable by the dropped agent user.
#[cfg(unix)]
#[tokio::test]
async fn agent_commands_can_write_configured_home_and_tmpdir_when_root() {
    if unsafe { libc::geteuid() } != 0 {
        return;
    }
    let probe = std::process::Command::new("python3")
        .arg("--version")
        .output();
    if probe.map(|p| !p.status.success()).unwrap_or(true) {
        return;
    }

    use lmhub_sandbox::{SandboxConfig, SandboxRuntime, ToolRuntime};
    use std::os::unix::fs::{chown, PermissionsExt};
    use std::time::Duration;

    let root = tempfile::tempdir().unwrap();
    std::fs::set_permissions(root.path(), std::fs::Permissions::from_mode(0o755)).unwrap();
    let ws = root.path().join("workspace");
    let home = root.path().join(".home");
    let tmp = root.path().join("tmp");
    for dir in [&ws, &home, &tmp] {
        std::fs::create_dir_all(dir).unwrap();
    }
    std::fs::set_permissions(&ws, std::fs::Permissions::from_mode(0o777)).unwrap();
    for dir in [&home, &tmp] {
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700)).unwrap();
        chown(dir, Some(1001), Some(1001)).unwrap();
    }

    let rt = ToolRuntime::create(
        &ws,
        SandboxConfig {
            allowed_commands: vec!["python3".into()],
            command_timeout: Duration::from_secs(10),
            read_file_max_bytes: 4096,
            write_file_max_bytes: 4096,
            runtime: SandboxRuntime::Legacy,
            allow_legacy_commands: true,
            walk_max_depth: 4,
            walk_max_entries: 100,
            run_as_uid: Some(1001),
            run_as_gid: Some(1001),
            home_dir: Some(home.clone()),
            tmp_dir: Some(tmp.clone()),
            capture_dir: None,
        },
    )
    .unwrap();
    let out = rt
        .execute(
            "run_command",
            &json!({
                "argv": [
                    "python3",
                    "-c",
                    "import os; open(os.path.join(os.environ['HOME'], 'home.txt'), 'w').write('ok'); open(os.path.join(os.environ['TMPDIR'], 'tmp.txt'), 'w').write('ok')"
                ]
            }),
        )
        .await;
    assert!(out.success, "{}", out.summary);
    assert!(home.join("home.txt").is_file());
    assert!(tmp.join("tmp.txt").is_file());
}

/// Root-only: the test/tooling entrypoint must not sweep sibling UID-1001
/// children in the same test process.
#[cfg(unix)]
mod llm_proxy_tests {
    use super::*;
    use lmhub_arena::llm_proxy::{
        serve_uds_with_group, AuthorizeError, AuthorizedRun, ErrorEnvelope, ProxyError, ProxyState,
        RunAuthorizer, LLM_ROUTE, MAX_REQUEST_TOKENS, SOCKET_MODE,
    };
    use lmhub_arena::remote_provider::RemoteProvider;
    use lmhub_arena::types::{ExportState, Run, RunStatus};
    use lmhub_core::{
        ChatRequest, ChatResponse, CoreError, Provider, ProviderCaps, ReasoningLevel, StopReason,
        ToolCallRequest, Usage,
    };
    use std::os::unix::fs::{FileTypeExt, MetadataExt, PermissionsExt};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;
    use std::time::{Duration, Instant};

    struct ProxyHarness {
        _dir: tempfile::TempDir,
        socket: PathBuf,
        server: tokio::task::JoinHandle<()>,
    }

    impl Drop for ProxyHarness {
        fn drop(&mut self) {
            self.server.abort();
        }
    }

    async fn spawn_proxy_with_group_at(
        dir: tempfile::TempDir,
        socket: PathBuf,
        state: ProxyState,
        group: Option<String>,
    ) -> ProxyHarness {
        let server_path = socket.clone();
        let server = tokio::spawn(async move {
            if let Err(error) = serve_uds_with_group(&server_path, state, group.as_deref()).await {
                panic!("llm proxy failed to start: {error}");
            }
        });
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            if let Ok(metadata) = std::fs::metadata(&socket) {
                if metadata.file_type().is_socket()
                    && metadata.permissions().mode() & 0o777 == SOCKET_MODE
                {
                    return ProxyHarness {
                        _dir: dir,
                        socket,
                        server,
                    };
                }
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("llm proxy socket {socket:?} did not become ready");
    }

    async fn spawn_proxy_at(
        dir: tempfile::TempDir,
        socket: PathBuf,
        state: ProxyState,
    ) -> ProxyHarness {
        spawn_proxy_with_group_at(dir, socket, state, None).await
    }

    async fn spawn_proxy(state: ProxyState) -> ProxyHarness {
        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("llm.sock");
        spawn_proxy_at(dir, socket, state).await
    }

    async fn spawn_proxy_with_group(state: ProxyState, group: &str) -> ProxyHarness {
        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("llm.sock");
        spawn_proxy_with_group_at(dir, socket, state, Some(group.to_string())).await
    }

    fn current_group_name() -> Option<String> {
        // SAFETY: `getgrgid` returns a process-static entry; the name is copied
        // immediately and no other thread in these tests mutates the group DB.
        let entry = unsafe { libc::getgrgid(libc::getegid()) };
        if entry.is_null() {
            return None;
        }
        let name = unsafe { std::ffi::CStr::from_ptr((*entry).gr_name) };
        name.to_str().ok().map(str::to_string)
    }

    fn group_gid(name: &str) -> Option<u32> {
        let name = std::ffi::CString::new(name).ok()?;
        // SAFETY: `getgrnam` returns a process-static entry; only the gid is
        // copied and no test mutates the group database.
        let entry = unsafe { libc::getgrnam(name.as_ptr()) };
        if entry.is_null() {
            None
        } else {
            Some(unsafe { (*entry).gr_gid })
        }
    }

    fn test_run() -> Run {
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

    struct FakeAuthorizer {
        token: String,
        authorized: AuthorizedRun,
    }

    #[async_trait::async_trait]
    impl RunAuthorizer for FakeAuthorizer {
        async fn authorize(&self, token: &str) -> Result<AuthorizedRun, AuthorizeError> {
            if token == self.token {
                Ok(self.authorized.clone())
            } else {
                Err(AuthorizeError::InvalidToken)
            }
        }
    }

    struct TestProvider {
        response: Result<ChatResponse, CoreError>,
        calls: AtomicUsize,
    }

    impl TestProvider {
        fn success() -> Arc<Self> {
            Arc::new(Self {
                response: Ok(ChatResponse {
                    text: "answer through the proxy".into(),
                    thinking: Some("thinking".into()),
                    tool_calls: vec![ToolCallRequest {
                        id: "call-1".into(),
                        name: "write_file".into(),
                        arguments: json!({"path": "app/page.tsx", "content": "<main/>"}),
                    }],
                    usage: Usage {
                        input_tokens: 1_200,
                        output_tokens: 300,
                        reasoning_tokens: Some(20),
                        cache_read_tokens: Some(400),
                        cache_write_tokens: None,
                    },
                    stop_reason: StopReason::ToolUse,
                    raw_assistant_message: Some(json!({
                        "role": "assistant",
                        "content": [{"type": "thinking", "signature": "sig-1"}],
                    })),
                    warnings: vec!["one retry".into()],
                    duration_ms: 7,
                }),
                calls: AtomicUsize::new(0),
            })
        }

        fn failing(message: &str) -> Arc<Self> {
            Arc::new(Self {
                response: Err(CoreError::Provider(message.into())),
                calls: AtomicUsize::new(0),
            })
        }
    }

    #[async_trait::async_trait]
    impl Provider for TestProvider {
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
            "FAKE_API_KEY"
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
            self.calls.fetch_add(1, Ordering::SeqCst);
            match &self.response {
                Ok(response) => Ok(response.clone()),
                Err(CoreError::Provider(message)) => Err(CoreError::Provider(message.clone())),
                Err(CoreError::Timeout) => Err(CoreError::Timeout),
                Err(other) => Err(CoreError::Other(other.to_string())),
            }
        }
    }

    #[derive(Default)]
    struct ConcurrencyProvider {
        active: AtomicUsize,
        max_active: AtomicUsize,
    }

    #[async_trait::async_trait]
    impl Provider for ConcurrencyProvider {
        fn id(&self) -> &str {
            "fake"
        }
        fn display_name(&self) -> &str {
            "Concurrency"
        }
        fn provider_type(&self) -> &str {
            "test"
        }
        fn api_key_env(&self) -> &str {
            "FAKE_API_KEY"
        }
        fn caps(&self) -> ProviderCaps {
            ProviderCaps::default()
        }
        async fn list_models_api(&self) -> lmhub_core::Result<Option<Vec<String>>> {
            Ok(None)
        }
        async fn chat(&self, _request: &ChatRequest) -> lmhub_core::Result<ChatResponse> {
            let active = self.active.fetch_add(1, Ordering::SeqCst) + 1;
            self.max_active.fetch_max(active, Ordering::SeqCst);
            tokio::time::sleep(Duration::from_millis(150)).await;
            self.active.fetch_sub(1, Ordering::SeqCst);
            Ok(ChatResponse {
                text: "bounded".into(),
                thinking: None,
                tool_calls: Vec::new(),
                usage: Usage::default(),
                stop_reason: StopReason::EndTurn,
                raw_assistant_message: None,
                warnings: Vec::new(),
                duration_ms: 1,
            })
        }
    }

    fn proxy_state(
        token: &str,
        budget_remaining: Option<f64>,
        provider: Arc<TestProvider>,
    ) -> ProxyState {
        let providers: std::collections::HashMap<String, Arc<dyn Provider>> =
            std::collections::HashMap::from([("fake".to_string(), provider as Arc<dyn Provider>)]);
        let authorized = AuthorizedRun {
            provider_id: "fake".into(),
            model_id: "model-1".into(),
            reasoning: "high".into(),
            arena_id: "5a4b3c2d-1e0f-4a5b-8c7d-9e0f1a2b3c4d".into(),
            max_output_tokens: 1024,
            budget_remaining,
            run: test_run(),
        };
        ProxyState::new(
            providers,
            Arc::new(FakeAuthorizer {
                token: token.into(),
                authorized,
            }),
        )
    }

    fn request() -> ChatRequest {
        ChatRequest::new("model-1", "system")
            .with_reasoning(ReasoningLevel::High)
            .with_max_tokens(512)
    }

    fn client(socket: &Path) -> reqwest::Client {
        reqwest::Client::builder()
            .unix_socket(socket.to_path_buf())
            .build()
            .unwrap()
    }

    async fn post_bytes(
        client: &reqwest::Client,
        token: Option<&str>,
        body: Vec<u8>,
    ) -> reqwest::Response {
        let mut request = client
            .post(format!("http://localhost{LLM_ROUTE}"))
            .header(reqwest::header::CONTENT_TYPE, "application/json")
            .body(body);
        if let Some(token) = token {
            request = request.bearer_auth(token);
        }
        request.send().await.unwrap()
    }

    async fn post_request(
        client: &reqwest::Client,
        token: Option<&str>,
        request: &ChatRequest,
    ) -> reqwest::Response {
        post_bytes(client, token, serde_json::to_vec(request).unwrap()).await
    }

    async fn error_envelope(response: reqwest::Response) -> (reqwest::StatusCode, ErrorEnvelope) {
        let status = response.status();
        let bytes = response.bytes().await.unwrap();
        let envelope: ErrorEnvelope = serde_json::from_slice(&bytes).unwrap();
        (status, envelope)
    }

    #[tokio::test]
    async fn proxy_rejects_missing_and_wrong_tokens() {
        let harness = spawn_proxy(proxy_state("good-token", None, TestProvider::success())).await;
        let client = client(&harness.socket);

        let (status, envelope) =
            error_envelope(post_request(&client, None, &request()).await).await;
        assert_eq!(status, reqwest::StatusCode::UNAUTHORIZED);
        assert_eq!(envelope.error.code, "unauthorized");
        assert!(!envelope.error.request_id.is_empty());

        let (status, envelope) =
            error_envelope(post_request(&client, Some("wrong-token"), &request()).await).await;
        assert_eq!(status, reqwest::StatusCode::UNAUTHORIZED);
        assert_eq!(envelope.error.code, "unauthorized");
        assert!(!envelope.error.message.contains("wrong-token"));
        assert!(!envelope.error.request_id.is_empty());
    }

    #[tokio::test]
    async fn proxy_rejects_model_and_reasoning_mismatches() {
        let provider = TestProvider::success();
        let harness = spawn_proxy(proxy_state("good-token", None, provider.clone())).await;
        let client = client(&harness.socket);

        let mut wrong_model = request();
        wrong_model.model = "other-model".into();
        let (status, envelope) =
            error_envelope(post_request(&client, Some("good-token"), &wrong_model).await).await;
        assert_eq!(status, reqwest::StatusCode::UNPROCESSABLE_ENTITY);
        assert_eq!(envelope.error.code, "model_mismatch");

        let mut wrong_reasoning = request();
        wrong_reasoning.reasoning = ReasoningLevel::Low;
        let (status, envelope) =
            error_envelope(post_request(&client, Some("good-token"), &wrong_reasoning).await).await;
        assert_eq!(status, reqwest::StatusCode::UNPROCESSABLE_ENTITY);
        assert_eq!(envelope.error.code, "reasoning_mismatch");
        assert_eq!(provider.calls.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn proxy_enforces_the_run_output_cap() {
        let harness = spawn_proxy(proxy_state("good-token", None, TestProvider::success())).await;
        let client = client(&harness.socket);

        let mut at_cap = request();
        at_cap.max_tokens = 1024;
        let response = post_request(&client, Some("good-token"), &at_cap).await;
        assert_eq!(response.status(), reqwest::StatusCode::OK);

        let mut over_cap = request();
        over_cap.max_tokens = 1025;
        let (status, envelope) =
            error_envelope(post_request(&client, Some("good-token"), &over_cap).await).await;
        assert_eq!(status, reqwest::StatusCode::UNPROCESSABLE_ENTITY);
        assert_eq!(envelope.error.code, "max_tokens_exceeded");
        assert!(envelope.error.message.contains("1024"));
    }

    #[tokio::test]
    async fn proxy_rejects_unsafe_max_tokens() {
        let harness = spawn_proxy(proxy_state("good-token", None, TestProvider::success())).await;
        let client = client(&harness.socket);

        for max_tokens in [0, MAX_REQUEST_TOKENS + 1] {
            let mut request = request();
            request.max_tokens = max_tokens;
            let (status, envelope) =
                error_envelope(post_request(&client, Some("good-token"), &request).await).await;
            assert_eq!(status, reqwest::StatusCode::UNPROCESSABLE_ENTITY);
            assert_eq!(envelope.error.code, "max_tokens_exceeded");
        }
    }

    #[tokio::test]
    async fn proxy_rejects_a_run_whose_provider_is_not_configured() {
        let authorized = AuthorizedRun {
            provider_id: "missing-provider".into(),
            model_id: "model-1".into(),
            reasoning: "high".into(),
            arena_id: "5a4b3c2d-1e0f-4a5b-8c7d-9e0f1a2b3c4d".into(),
            max_output_tokens: 1024,
            budget_remaining: None,
            run: test_run(),
        };
        let state = ProxyState::new(
            std::collections::HashMap::new(),
            Arc::new(FakeAuthorizer {
                token: "good-token".into(),
                authorized,
            }),
        );
        let harness = spawn_proxy(state).await;
        let (status, envelope) = error_envelope(
            post_request(&client(&harness.socket), Some("good-token"), &request()).await,
        )
        .await;
        assert_eq!(status, reqwest::StatusCode::UNPROCESSABLE_ENTITY);
        assert_eq!(envelope.error.code, "unknown_provider");
        assert!(envelope.error.message.contains("missing-provider"));
    }

    #[tokio::test]
    async fn proxy_success_preserves_tool_calls_and_raw_provider_state() {
        let harness = spawn_proxy(proxy_state("good-token", None, TestProvider::success())).await;
        let response = post_request(&client(&harness.socket), Some("good-token"), &request()).await;
        assert_eq!(response.status(), reqwest::StatusCode::OK);
        let body: ChatResponse = serde_json::from_slice(&response.bytes().await.unwrap()).unwrap();
        assert_eq!(body.text, "answer through the proxy");
        assert_eq!(body.stop_reason, StopReason::ToolUse);
        assert_eq!(body.tool_calls.len(), 1);
        assert_eq!(body.tool_calls[0].name, "write_file");
        assert_eq!(
            body.raw_assistant_message,
            Some(json!({
                "role": "assistant",
                "content": [{"type": "thinking", "signature": "sig-1"}],
            }))
        );
        assert_eq!(body.usage.cache_read_tokens, Some(400));
    }

    #[tokio::test]
    async fn proxy_maps_provider_errors_to_stable_kinds() {
        let harness = spawn_proxy(proxy_state(
            "good-token",
            None,
            TestProvider::failing("upstream exploded"),
        ))
        .await;
        let (status, envelope) = error_envelope(
            post_request(&client(&harness.socket), Some("good-token"), &request()).await,
        )
        .await;
        assert_eq!(status, reqwest::StatusCode::BAD_GATEWAY);
        assert_eq!(envelope.error.code, "provider_api");
        assert!(!envelope.error.message.contains("good-token"));
    }

    #[tokio::test]
    async fn proxy_rejects_an_exhausted_arena_budget() {
        let provider = TestProvider::success();
        let harness = spawn_proxy(proxy_state("good-token", Some(0.0), provider.clone())).await;
        let (status, envelope) = error_envelope(
            post_request(&client(&harness.socket), Some("good-token"), &request()).await,
        )
        .await;
        assert_eq!(status, reqwest::StatusCode::PAYMENT_REQUIRED);
        assert_eq!(envelope.error.code, "budget_exceeded");
        assert_eq!(provider.calls.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn proxy_rate_limits_per_run() {
        let state =
            proxy_state("good-token", None, TestProvider::success()).with_rate_limit_per_minute(1);
        let harness = spawn_proxy(state).await;
        let client = client(&harness.socket);

        let first = post_request(&client, Some("good-token"), &request()).await;
        assert_eq!(first.status(), reqwest::StatusCode::OK);
        let (status, envelope) =
            error_envelope(post_request(&client, Some("good-token"), &request()).await).await;
        assert_eq!(status, reqwest::StatusCode::TOO_MANY_REQUESTS);
        assert_eq!(envelope.error.code, "rate_limited");
    }

    #[tokio::test]
    async fn per_provider_semaphore_bounds_concurrency() {
        let provider = Arc::new(ConcurrencyProvider::default());
        let providers: std::collections::HashMap<String, Arc<dyn Provider>> =
            std::collections::HashMap::from([(
                "fake".to_string(),
                provider.clone() as Arc<dyn Provider>,
            )]);
        let authorized = AuthorizedRun {
            provider_id: "fake".into(),
            model_id: "model-1".into(),
            reasoning: "high".into(),
            arena_id: "5a4b3c2d-1e0f-4a5b-8c7d-9e0f1a2b3c4d".into(),
            max_output_tokens: 1024,
            budget_remaining: None,
            run: test_run(),
        };
        let state = ProxyState::new(
            providers,
            Arc::new(FakeAuthorizer {
                token: "good-token".into(),
                authorized,
            }),
        )
        .with_provider_concurrency("fake", 1);
        let harness = spawn_proxy(state).await;
        let client = client(&harness.socket);

        let first_request = request();
        let second_request = request();
        let (first, second) = tokio::join!(
            post_request(&client, Some("good-token"), &first_request),
            post_request(&client, Some("good-token"), &second_request),
        );
        assert_eq!(first.status(), reqwest::StatusCode::OK);
        assert_eq!(second.status(), reqwest::StatusCode::OK);
        assert_eq!(
            provider.max_active.load(Ordering::SeqCst),
            1,
            "a provider configured with one slot must never run two calls concurrently"
        );
    }

    #[tokio::test]
    async fn proxy_enforces_the_body_limit_before_provider_calls() {
        let provider = TestProvider::success();
        let state = proxy_state("good-token", None, provider.clone()).with_max_body_bytes(64);
        let harness = spawn_proxy(state).await;
        let (status, envelope) = error_envelope(
            post_bytes(
                &client(&harness.socket),
                Some("good-token"),
                vec![b'x'; 256],
            )
            .await,
        )
        .await;
        assert_eq!(status, reqwest::StatusCode::PAYLOAD_TOO_LARGE);
        assert_eq!(envelope.error.code, "body_too_large");
        assert_eq!(provider.calls.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn proxy_socket_is_0660_and_replaces_a_stale_socket() {
        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("llm.sock");
        // Leave a dead socket behind exactly like a crashed backend would.
        let stale = std::os::unix::net::UnixListener::bind(&socket).unwrap();
        drop(stale);
        assert!(socket.exists());

        let harness = spawn_proxy_at(
            dir,
            socket.clone(),
            proxy_state("good-token", None, TestProvider::success()),
        )
        .await;
        let metadata = std::fs::metadata(&harness.socket).unwrap();
        assert_eq!(metadata.permissions().mode() & 0o777, SOCKET_MODE);
        let response = post_request(&client(&harness.socket), Some("good-token"), &request()).await;
        assert_eq!(response.status(), reqwest::StatusCode::OK);
    }

    #[tokio::test]
    async fn proxy_rejects_a_non_json_content_type() {
        let harness = spawn_proxy(proxy_state("good-token", None, TestProvider::success())).await;
        let response = client(&harness.socket)
            .post(format!("http://localhost{LLM_ROUTE}"))
            .bearer_auth("good-token")
            .header(reqwest::header::CONTENT_TYPE, "text/plain")
            .body(serde_json::to_vec(&request()).unwrap())
            .send()
            .await
            .unwrap();
        let (status, envelope) = error_envelope(response).await;
        assert_eq!(status, reqwest::StatusCode::UNSUPPORTED_MEDIA_TYPE);
        assert_eq!(envelope.error.code, "unsupported_media_type");
        assert!(!envelope.error.request_id.is_empty());
    }

    #[tokio::test]
    async fn proxy_refuses_a_non_socket_path() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("llm.sock");
        std::fs::write(&path, b"not a socket").unwrap();
        let error = serve_uds_with_group(
            &path,
            proxy_state("good-token", None, TestProvider::success()),
            None,
        )
        .await
        .unwrap_err();
        assert!(matches!(error, ProxyError::NotASocket { .. }), "{error}");
        assert!(path.is_file(), "a regular file must never be unlinked");
    }

    #[tokio::test]
    async fn proxy_refuses_a_live_socket() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("llm.sock");
        let live = std::os::unix::net::UnixListener::bind(&path).unwrap();
        let error = serve_uds_with_group(
            &path,
            proxy_state("good-token", None, TestProvider::success()),
            None,
        )
        .await
        .unwrap_err();
        assert!(
            matches!(error, ProxyError::AlreadyListening { .. }),
            "{error}"
        );
        assert!(path.exists(), "a live socket must never be unlinked");
        drop(live);
    }

    #[tokio::test]
    async fn proxy_refuses_a_socket_probe_permission_error() {
        if unsafe { libc::geteuid() } == 0 {
            eprintln!("skipping socket-permission test as root");
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("llm.sock");
        let stale = std::os::unix::net::UnixListener::bind(&path).unwrap();
        drop(stale);
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o000)).unwrap();
        let error = serve_uds_with_group(
            &path,
            proxy_state("good-token", None, TestProvider::success()),
            None,
        )
        .await
        .unwrap_err();
        assert!(matches!(error, ProxyError::SocketProbe { .. }), "{error}");
        assert!(
            path.exists(),
            "a socket we cannot probe must not be unlinked"
        );
    }

    #[tokio::test]
    async fn proxy_fails_when_the_socket_group_is_missing() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("llm.sock");
        let group = format!("lmhub-missing-group-{}", std::process::id());
        let error = serve_uds_with_group(
            &path,
            proxy_state("good-token", None, TestProvider::success()),
            Some(&group),
        )
        .await
        .unwrap_err();
        assert!(
            matches!(error, ProxyError::SocketGroupMissing { .. }),
            "{error}"
        );
    }

    #[tokio::test]
    async fn proxy_verifies_the_configured_socket_group() {
        let Some(group) = current_group_name() else {
            eprintln!("skipping socket-group test: current gid has no group name");
            return;
        };
        let expected_gid = unsafe { libc::getegid() };
        let harness = spawn_proxy_with_group(
            proxy_state("good-token", None, TestProvider::success()),
            &group,
        )
        .await;
        let metadata = std::fs::metadata(&harness.socket).unwrap();
        assert_eq!(metadata.gid(), expected_gid);
        let response = post_request(&client(&harness.socket), Some("good-token"), &request()).await;
        assert_eq!(response.status(), reqwest::StatusCode::OK);
    }

    #[tokio::test]
    async fn proxy_accepts_the_arena_llm_group_when_present() {
        let Some(expected_gid) = group_gid(lmhub_arena::llm_proxy::SOCKET_GROUP) else {
            eprintln!(
                "skipping arena-llm group test: group {:?} is absent",
                lmhub_arena::llm_proxy::SOCKET_GROUP
            );
            return;
        };
        if expected_gid != unsafe { libc::getegid() } {
            eprintln!("skipping arena-llm group test: current user is not in that group");
            return;
        }
        let harness = spawn_proxy_with_group(
            proxy_state("good-token", None, TestProvider::success()),
            lmhub_arena::llm_proxy::SOCKET_GROUP,
        )
        .await;
        let metadata = std::fs::metadata(&harness.socket).unwrap();
        assert_eq!(metadata.gid(), expected_gid);
    }

    #[tokio::test]
    async fn remote_provider_round_trips_against_the_uds_proxy() {
        let harness = spawn_proxy(proxy_state("remote-token", None, TestProvider::success())).await;
        let provider = RemoteProvider::new(
            harness.socket.clone(),
            "remote-token".into(),
            "fake".into(),
            ModelInfo::bare("model-1"),
            ProviderCaps {
                tool_calls: true,
                reasoning: true,
                prompt_caching: true,
            },
        );
        assert_eq!(provider.id(), "fake");
        assert_eq!(provider.api_key_env(), "ARENA_PROXY");
        assert!(!provider.requires_credentials());
        assert!(!format!("{provider:?}").contains("remote-token"));

        let response = provider.chat(&request()).await.unwrap();
        assert_eq!(response.text, "answer through the proxy");
        assert_eq!(response.tool_calls.len(), 1);
        assert_eq!(
            response.raw_assistant_message,
            Some(json!({
                "role": "assistant",
                "content": [{"type": "thinking", "signature": "sig-1"}],
            }))
        );
    }

    #[tokio::test]
    async fn remote_provider_preserves_provider_error_kinds_and_never_echoes_the_token() {
        let harness = spawn_proxy(proxy_state(
            "remote-token",
            None,
            TestProvider::failing("upstream exploded"),
        ))
        .await;
        let provider = RemoteProvider::new(
            harness.socket.clone(),
            "remote-token".into(),
            "fake".into(),
            ModelInfo::bare("model-1"),
            ProviderCaps::default(),
        );
        let error = provider.chat(&request()).await.unwrap_err();
        assert_eq!(error.kind(), "provider_api");
        assert!(!error.to_string().contains("remote-token"));

        let unreachable = RemoteProvider::new(
            harness.socket.with_file_name("missing.sock"),
            "remote-token".into(),
            "fake".into(),
            ModelInfo::bare("model-1"),
            ProviderCaps::default(),
        );
        let error = unreachable.chat(&request()).await.unwrap_err();
        assert_eq!(error.kind(), "http_transport");
        assert!(!error.to_string().contains("remote-token"));
        assert!(!format!("{unreachable:?}").contains("remote-token"));
    }
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn run_worker_with_root_does_not_sweep_sibling_uid_children_when_root() {
    if unsafe { libc::geteuid() } != 0 {
        return;
    }
    let probe = std::process::Command::new("python3")
        .arg("--version")
        .output();
    if probe.map(|p| !p.status.success()).unwrap_or(true) {
        return;
    }

    use std::os::unix::process::CommandExt;
    let mut cmd = std::process::Command::new("python3");
    cmd.arg("-c").arg("import time; time.sleep(60)");
    cmd.stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    unsafe {
        cmd.pre_exec(|| {
            if libc::setgid(1001) != 0 || libc::setuid(1001) != 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let mut child = cmd.spawn().expect("spawn sibling UID-1001 child");
    tokio::time::sleep(std::time::Duration::from_millis(100)).await;

    let root = tempfile::tempdir().unwrap();
    let spec_path = write_spec(root.path(), &mock_spec("Sibling isolation test."));
    run_worker(&spec_path, root.path()).await.unwrap();

    let status = std::fs::read_to_string(format!("/proc/{}/status", child.id())).unwrap();
    let zombie = status
        .lines()
        .find_map(|line| line.strip_prefix("State:"))
        .is_some_and(|state| state.trim_start().starts_with('Z'));
    let alive = unsafe { libc::kill(child.id() as i32, 0) } == 0;

    let _ = child.kill();
    let _ = child.wait();
    assert!(
        alive && !zombie,
        "run_worker_with_root swept a sibling UID-1001 child"
    );
}
