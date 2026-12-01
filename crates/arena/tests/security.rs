//! End-to-end security and export tests for the Phase 0 worker.
//!
//! These tests use the real worker pipeline against a temporary `/work` root.
//! They never touch the network, Docker or a database.

use lmhub_arena::export::{
    validate_preview_tar, write_source_archive, ArtifactManifest, ConversationFile, ExportError,
    PreviewError, DEFAULT_SOURCE_MAX_BYTES,
};
use lmhub_arena::secrets::scan_source_tar;
use lmhub_arena::types::{
    RunSpecFile, RunSpecLimits, RunSpecProxy, RunSpecSandbox, RunSpecTask, RUN_SPEC_SCHEMA_VERSION,
};
use lmhub_arena::worker::run_worker_with_root;
use lmhub_core::{Capabilities, ModelInfo};
use serde_json::{json, Value};
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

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

    run_worker_with_root(&spec_path, root.path()).await.unwrap();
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

    // Public Phase 0 contains exactly the result; source/logs/conversation
    // must never appear there.
    assert_eq!(dir_names(&public), ["result.json".to_string()].into());
    assert!(dir_names(&preview).is_empty(), "Phase 0 preview is empty");

    // Private statistics/events are byte-for-byte copies.
    assert_eq!(
        std::fs::read(private.join("statistics.json")).unwrap(),
        std::fs::read(artifacts.join("agent/statistics.json")).unwrap()
    );
    assert_eq!(
        std::fs::read(private.join("events.jsonl")).unwrap(),
        std::fs::read(artifacts.join("agent/events.jsonl")).unwrap()
    );
    assert_eq!(
        std::fs::read_to_string(private.join("build.log")).unwrap(),
        "not run (Phase 0 mock worker)\n"
    );
    assert_eq!(
        std::fs::read_to_string(private.join("install.log")).unwrap(),
        "not run (Phase 0 mock worker)\n"
    );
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
    let public_files = dir_names(&public);
    assert_eq!(public_files.len(), 1);
    let result_text = std::fs::read_to_string(public.join("result.json")).unwrap();
    assert!(!result_text.contains("app/page.tsx"));
    assert!(!result_text.contains("package.json"));
    assert!(!result_text.contains("run-token"));
    let result: Value = serde_json::from_str(&result_text).unwrap();
    assert_eq!(result["runId"], spec.export_run_id);
    assert_eq!(result["scenario"], "website");
    assert_eq!(result["status"], "completed");
    assert_eq!(result["agentStatus"], "completed");
    assert_eq!(result["buildStatus"], "not_run");
    assert_eq!(result["success"], false);
    assert_eq!(result["previewAvailable"], false);
    assert_eq!(result["model"], "mock-1");
    assert!(
        result["costUsd"].is_number(),
        "known pricing must map to a number"
    );
    assert_eq!(result["phases"]["queueMs"], 0);

    // Phase 0: finishedAt is the agent end so arithmetic holds exactly.
    let stats: Value =
        serde_json::from_slice(&std::fs::read(artifacts.join("agent/statistics.json")).unwrap())
            .unwrap();
    assert_eq!(result["finishedAt"], stats["finishedAt"]);
    let started: jiff::Timestamp = result["startedAt"].as_str().unwrap().parse().unwrap();
    let finished: jiff::Timestamp = result["finishedAt"].as_str().unwrap().parse().unwrap();
    assert_eq!(
        finished.as_millisecond() - started.as_millisecond(),
        result["durationMs"].as_u64().unwrap() as i64
    );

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

    run_worker_with_root(&spec_path, root.path()).await.unwrap();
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

    run_worker_with_root(&spec_path, root.path()).await.unwrap();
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

    let err = run_worker_with_root(&spec_path, root.path())
        .await
        .unwrap_err();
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
    run_worker_with_root(&spec_path, root.path()).await.unwrap();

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
