//! Publishing, index/stats aggregation and reindex tests.
//!
//! No live S3 or Postgres: uploads go through a recording `MemoryStore`, the
//! index lock is a no-op, and export-state transitions are recorded by a fake.

use async_trait::async_trait;
use flate2::write::GzEncoder;
use flate2::Compression;
use lmhub_arena::export::{ArtifactManifest, ExportReport, DEFAULT_PREVIEW_MAX_BYTES};
use lmhub_arena::publish::{
    dir_from_result_key, index_from_result, merge_index, publish_export, reindex_public,
    reindex_public_with_force, stats_from_results, ExportStateWriter, IndexLock, NoopIndexLock,
    PublishError, PublishRequest, INDEX_KEY, STATS_KEY,
};
use lmhub_arena::s3::{
    run_object_key, validate_key, ArenaStore, ArenaStores, MemoryStore, StoreError,
};
use lmhub_arena::types::{
    AgentStatus, Arena, ArenaStatsV2, ArenaStatus, BuildStatus, ExportState, IndexModelV2, IndexV2,
    PreviewBuild, PreviewManifest, PreviewStatus, ResultV2, Run, RunStatus,
};
use serde_json::json;
use std::path::Path;
use std::sync::{Arc, Mutex};
use tempfile::TempDir;

const RESULT: &str = include_str!("fixtures/result.json");
const RUN: &str = "website_2026-12-01T12-00-00-000Z";
const DIR: &str = "openai/gpt-5.5";

struct Fixture {
    _temp: TempDir,
    report: ExportReport,
    run: Run,
    arena: Arena,
    result: ResultV2,
    preview: PreviewManifest,
}

fn write_tar_gz(path: &Path, entries: &[(&str, &[u8])]) {
    let file = std::fs::File::create(path).unwrap();
    let encoder = GzEncoder::new(file, Compression::default());
    let mut builder = tar::Builder::new(encoder);
    for (name, data) in entries {
        let mut header = tar::Header::new_gnu();
        header.set_path(name).unwrap();
        header.set_size(data.len() as u64);
        header.set_mode(0o644);
        header.set_uid(0);
        header.set_gid(0);
        header.set_mtime(0);
        header.set_cksum();
        builder.append(&header, *data).unwrap();
    }
    builder.into_inner().unwrap().finish().unwrap();
}

fn fixture(run_id: &str, provider: &str, model: &str) -> Fixture {
    let temp = tempfile::tempdir().unwrap();
    let export_root = temp.path().join("artifacts/export");
    let private_dir = export_root.join("private");
    let public_dir = export_root.join("public");
    let preview_dir = export_root.join("preview");
    std::fs::create_dir_all(&private_dir).unwrap();
    std::fs::create_dir_all(&public_dir).unwrap();
    std::fs::create_dir_all(&preview_dir).unwrap();

    let source_path = private_dir.join("source.tar.gz");
    write_tar_gz(
        &source_path,
        &[(
            "app/page.tsx",
            b"export default function Page() { return null; }",
        )],
    );
    std::fs::write(private_dir.join("artifact-manifest.json"), "{}").unwrap();
    std::fs::write(
        private_dir.join("statistics.json"),
        r#"{"schemaVersion":2}"#,
    )
    .unwrap();
    std::fs::write(private_dir.join("events.jsonl"), "").unwrap();
    std::fs::write(private_dir.join("conversation.json"), "{}").unwrap();
    std::fs::write(private_dir.join("build.log"), "build ok\n").unwrap();
    std::fs::write(private_dir.join("install.log"), "install ok\n").unwrap();
    std::fs::write(private_dir.join("dependency-check.json"), "{}").unwrap();

    let preview_path = preview_dir.join("preview.tar.gz");
    write_tar_gz(
        &preview_path,
        &[
            ("index.html", b"<!doctype html><html></html>"),
            ("_next/static/chunk.js", b"console.log(1)"),
        ],
    );
    let preview_size = std::fs::metadata(&preview_path).unwrap().len();
    std::fs::write(
        public_dir.join("preview-desktop.png"),
        b"\x89PNG\r\n\x1a\n desktop",
    )
    .unwrap();
    std::fs::write(
        public_dir.join("preview-mobile.png"),
        b"\x89PNG\r\n\x1a\n mobile",
    )
    .unwrap();

    let mut result: ResultV2 = serde_json::from_str(RESULT).unwrap();
    result.run_id = run_id.to_string();
    result.scenario = lmhub_arena::types::scenario_from_run_id(run_id)
        .unwrap()
        .to_string();
    result.model = model.to_string();
    result.model_id = model.to_string();
    result.phases.queue_ms = 0;
    std::fs::write(
        public_dir.join("result.json"),
        serde_json::to_vec_pretty(&result).unwrap(),
    )
    .unwrap();

    let dir = format!("{provider}/{model}");
    let preview = PreviewManifest {
        schema_version: 1,
        run_id: run_id.to_string(),
        model: dir.clone(),
        task: "website".into(),
        static_export: true,
        entry: "index.html".into(),
        routes: vec!["/".into()],
        built_at: "2026-12-01T12:04:00.000Z".into(),
        build: PreviewBuild {
            status: BuildStatus::Success,
            exit_code: Some(0),
            build_ms: 51_000,
        },
        source_sha256: "a".repeat(64),
        preview_sha256: "b".repeat(64),
        size_bytes: preview_size,
    };

    let arena = Arena {
        id: "arena-1".into(),
        name: "test arena".into(),
        task_id: "website".into(),
        task_version: 1,
        task_prompt: "Build a website.".into(),
        prompt_sha256: "67661bd67f0b240478593a2d715c79a292bf5a5e98b35afa8dc48963592719a6".into(),
        catalog_version: None,
        config: json!({}),
        status: ArenaStatus::Finished,
        created_at: "2026-12-01T11:59:00.000Z".into(),
        started_at: Some("2026-12-01T12:00:00.000Z".into()),
        finished_at: Some("2026-12-01T12:06:00.000Z".into()),
        total_cost_usd: Some(0.42),
        error: None,
    };

    let run = Run {
        id: "00000000-0000-4000-8000-000000000001".into(),
        arena_id: arena.id.clone(),
        export_run_id: run_id.to_string(),
        provider_id: provider.into(),
        model_id: model.into(),
        reasoning: "high".into(),
        max_output_tokens: 4096,
        repetition: 1,
        attempt: 1,
        status: RunStatus::Finished,
        agent_status: Some(AgentStatus::Completed),
        build_status: Some(BuildStatus::Success),
        preview_status: Some(PreviewStatus::Success),
        created_at: "2026-12-01T11:59:00.000Z".into(),
        started_at: Some("2026-12-01T12:00:00.000Z".into()),
        finished_at: Some("2026-12-01T12:06:00.000Z".into()),
        queue_ms: Some(4_321),
        agent_ms: Some(259_000),
        install_ms: Some(42_000),
        build_ms: Some(51_000),
        screenshot_ms: Some(8_000),
        tokens: None,
        cost_usd: Some(0.42),
        tool_stats: None,
        error_kind: None,
        error_message: None,
        container_id: None,
        volume_name: None,
        export_state: ExportState::Pending,
        preview_available: true,
        retry_of: None,
    };

    let report = ExportReport {
        private_dir,
        public_dir,
        preview_dir,
        manifest: ArtifactManifest {
            run_id: run_id.into(),
            model: model.into(),
            generated_at: "2026-12-01T12:06:00.000Z".into(),
            entries: vec![],
        },
        result: result.clone(),
    };

    Fixture {
        _temp: temp,
        report,
        run,
        arena,
        result,
        preview,
    }
}

struct RecordingStore {
    label: &'static str,
    inner: MemoryStore,
    events: Arc<Mutex<Vec<String>>>,
    fail_on: Arc<Mutex<Option<String>>>,
}

impl RecordingStore {
    fn new(
        label: &'static str,
        events: Arc<Mutex<Vec<String>>>,
        fail_on: Arc<Mutex<Option<String>>>,
    ) -> Self {
        Self {
            label,
            inner: MemoryStore::new(),
            events,
            fail_on,
        }
    }
}

#[async_trait]
impl ArenaStore for RecordingStore {
    async fn put(
        &self,
        key: &str,
        bytes: Vec<u8>,
        content_type: Option<&str>,
    ) -> Result<(), StoreError> {
        self.events
            .lock()
            .unwrap()
            .push(format!("{}:{key}", self.label));
        if self.fail_on.lock().unwrap().as_deref() == Some(key) {
            return Err(StoreError::Backend {
                operation: "put_object",
                key: key.to_string(),
                message: "simulated upload failure".into(),
            });
        }
        self.inner.put(key, bytes, content_type).await
    }

    async fn get(&self, key: &str) -> Result<Option<Vec<u8>>, StoreError> {
        self.inner.get(key).await
    }

    async fn get_bounded(
        &self,
        key: &str,
        max_bytes: usize,
    ) -> Result<Option<Vec<u8>>, StoreError> {
        self.inner.get_bounded(key, max_bytes).await
    }

    async fn delete(&self, key: &str) -> Result<(), StoreError> {
        self.inner.delete(key).await
    }

    async fn list_prefix(&self, prefix: &str) -> Result<Vec<String>, StoreError> {
        self.inner.list_prefix(prefix).await
    }
}

struct RecordingRepo {
    states: Mutex<Vec<ExportState>>,
}

impl RecordingRepo {
    fn new() -> Self {
        Self {
            states: Mutex::new(Vec::new()),
        }
    }

    fn states(&self) -> Vec<ExportState> {
        self.states.lock().unwrap().clone()
    }
}

#[async_trait]
impl ExportStateWriter for RecordingRepo {
    async fn set_export_state(
        &self,
        _internal_run_id: &str,
        state: ExportState,
    ) -> Result<(), PublishError> {
        let mut states = self.states.lock().unwrap();
        if states.last() != Some(&state) {
            states.push(state);
        }
        Ok(())
    }
}

fn recording_stores(
    events: Arc<Mutex<Vec<String>>>,
    public_fail: Arc<Mutex<Option<String>>>,
) -> (ArenaStores, Arc<Mutex<Vec<String>>>) {
    (
        recording_stores_all(
            events.clone(),
            public_fail,
            Arc::new(Mutex::new(None)),
            Arc::new(Mutex::new(None)),
        ),
        events,
    )
}

fn recording_stores_all(
    events: Arc<Mutex<Vec<String>>>,
    public_fail: Arc<Mutex<Option<String>>>,
    private_fail: Arc<Mutex<Option<String>>>,
    preview_fail: Arc<Mutex<Option<String>>>,
) -> ArenaStores {
    ArenaStores {
        public: Arc::new(RecordingStore::new("public", events.clone(), public_fail)),
        private: Arc::new(RecordingStore::new("private", events.clone(), private_fail)),
        preview: Arc::new(RecordingStore::new("preview", events, preview_fail)),
    }
}

fn request<'a>(
    stores: &'a ArenaStores,
    fixture: &'a Fixture,
    locker: &'a dyn IndexLock,
    repo: Option<&'a dyn ExportStateWriter>,
) -> PublishRequest<'a> {
    PublishRequest {
        stores,
        report: &fixture.report,
        run: &fixture.run,
        arena: &fixture.arena,
        result: &fixture.result,
        preview_manifest: Some(&fixture.preview),
        preview_max_bytes: DEFAULT_PREVIEW_MAX_BYTES,
        locker,
        repo,
    }
}

#[tokio::test]
async fn publish_uploads_in_contract_order_and_layout() {
    let fixture = fixture(RUN, "openai", "gpt-5.5");
    let events = Arc::new(Mutex::new(Vec::new()));
    let fail = Arc::new(Mutex::new(None));
    let (stores, events) = recording_stores(events, fail);
    let repo = RecordingRepo::new();

    let report = publish_export(&request(&stores, &fixture, &NoopIndexLock, Some(&repo)))
        .await
        .unwrap();

    let base = format!("arena/{RUN}/{DIR}");
    let expected = vec![
        format!("private:{base}/source.tar.gz"),
        format!("private:{base}/artifact-manifest.json"),
        format!("private:{base}/statistics.json"),
        format!("private:{base}/events.jsonl"),
        format!("private:{base}/conversation.json"),
        format!("private:{base}/build.log"),
        format!("private:{base}/install.log"),
        format!("private:{base}/dependency-check.json"),
        format!("preview:{base}/preview.tar.gz"),
        format!("public:{base}/result.json"),
        format!("public:{base}/preview-desktop.png"),
        format!("public:{base}/preview-mobile.png"),
        format!("preview:{base}/preview.json"),
        "public:arena/index.json".to_string(),
        "public:arena/stats.json".to_string(),
    ];
    assert_eq!(*events.lock().unwrap(), expected);
    assert_eq!(report.private_keys.len(), 8);
    assert_eq!(
        report.preview_keys,
        vec![
            format!("{base}/preview.tar.gz"),
            format!("{base}/preview.json")
        ]
    );
    assert_eq!(report.public_keys.len(), 3);
    assert!(report.uploaded && report.indexed);
    assert_eq!(
        repo.states(),
        vec![ExportState::Uploaded, ExportState::Indexed]
    );

    // Queue wait is a database-only field; publish fills it into the public
    // result without changing the timing arithmetic.
    let result_bytes = stores
        .public
        .get(&format!("{base}/result.json"))
        .await
        .unwrap()
        .unwrap();
    let published: ResultV2 = serde_json::from_slice(&result_bytes).unwrap();
    assert_eq!(published.phases.queue_ms, 4_321);
    assert_eq!(published.duration_ms, 360_000);
    assert!(!String::from_utf8_lossy(&result_bytes).contains("source.tar.gz"));

    let index_bytes = stores.public.get(INDEX_KEY).await.unwrap().unwrap();
    let index: IndexV2 = serde_json::from_slice(&index_bytes).unwrap();
    assert_eq!(index.runs.len(), 1);
    assert_eq!(index.runs[0].scenario_ts, RUN);
    assert_eq!(
        index.runs[0].task_prompt.as_deref(),
        Some("Build a website.")
    );
    let model = &index.runs[0].models[0];
    assert_eq!(model.model, "gpt-5.5");
    assert_eq!(model.model_id.as_deref(), Some("gpt-5.5"));
    assert_eq!(model.dir.as_deref(), Some(DIR));
    assert_eq!(model.slug.as_deref(), Some("openai~gpt-5.5"));
    assert_eq!(model.build_status, Some(BuildStatus::Success));
    assert_eq!(model.agent_status, Some(AgentStatus::Completed));
    assert_eq!(model.tool_calls_failed, Some(1));
    assert_eq!(model.tokens_in, Some(120_000));
    assert_eq!(model.tokens_out, Some(18_000));

    let stats_bytes = stores.public.get(STATS_KEY).await.unwrap().unwrap();
    let stats: ArenaStatsV2 = serde_json::from_slice(&stats_bytes).unwrap();
    assert_eq!(stats.cost.len(), 1);
    assert_eq!(stats.cost[0].model, "gpt-5.5");
    assert_eq!(stats.cost[0].runs, 1);
    assert_eq!(stats.cost[0].successes, 1);
    assert_eq!(stats.cost[0].total_cost, Some(0.42));
    assert_eq!(stats.cost[0].cost_per_success, Some(0.42));
    assert_eq!(stats.cost[0].avg_cost_per_run, Some(0.42));
    assert_eq!(stats.cost[0].total_tokens, 138_000);
    assert_eq!(stats.tps.len(), 1);
    assert_eq!(stats.tps[0].model_id, "gpt-5.5");
    assert_eq!(stats.tps[0].run_count, 1);
    // 18k completion tokens / 259s agent phase = ~69.5 TPS; total wall time
    // (360s) would incorrectly report 50.
    assert_eq!(stats.tps[0].avg_tps, Some(69.4981));
    assert_eq!(stats.tps[0].max_tps, Some(69.4981));
    assert_eq!(stats.tps[0].avg_cache_hit_rate, Some(0.3333));
    assert_eq!(published.duration_ms, 360_000);
    assert_eq!(published.phases.agent_ms, 259_000);

    // Raw TPS fields use the display's snake_case spelling.
    let stats_json: serde_json::Value = serde_json::from_slice(&stats_bytes).unwrap();
    assert_eq!(stats_json["tps"][0]["model_id"], "gpt-5.5");
    assert!(stats_json["tps"][0].get("modelId").is_none());
    assert!(stats_json["cost"][0].get("totalCost").is_some());
}

#[tokio::test]
async fn public_result_private_paths_in_tool_errors_are_scrubbed_before_upload() {
    let mut fixture = fixture(RUN, "openai", "gpt-5.5");
    fixture.result.errors = vec![
        "run_command failed: /work/foo: permission denied".into(),
        "could not read statistics.json".into(),
    ];
    fixture.result.tool_stats[0].errors[0].message =
        "write_file refused /work/workspace/private/build.log".into();
    let events = Arc::new(Mutex::new(Vec::new()));
    let fail = Arc::new(Mutex::new(None));
    let (stores, events) = recording_stores(events, fail);
    let repo = RecordingRepo::new();
    publish_export(&request(&stores, &fixture, &NoopIndexLock, Some(&repo)))
        .await
        .expect("benign private paths in error text are normalized");

    let key = run_object_key(RUN, DIR, "result.json");
    let bytes = stores.public.get(&key).await.unwrap().unwrap();
    let text = String::from_utf8(bytes).unwrap();
    for marker in ["/work/", "statistics.json", "build.log"] {
        assert!(
            !text.contains(marker),
            "published result leaked {marker:?}: {text}"
        );
    }
    assert!(text.contains("[private]"));
    assert!(events.lock().unwrap().contains(&format!("public:{key}")));
    assert_eq!(
        repo.states(),
        vec![ExportState::Uploaded, ExportState::Indexed]
    );
}

#[tokio::test]
async fn invalid_preview_tar_is_rejected_before_any_upload() {
    let fixture = fixture(RUN, "openai", "gpt-5.5");
    write_tar_gz(
        &fixture.report.preview_dir.join("preview.tar.gz"),
        &[
            ("index.html", b"<!doctype html>"),
            ("_next/static/chunk.js.map", b"{}"),
        ],
    );
    let events = Arc::new(Mutex::new(Vec::new()));
    let fail = Arc::new(Mutex::new(None));
    let (stores, events) = recording_stores(events, fail);
    let repo = RecordingRepo::new();
    let error = publish_export(&request(&stores, &fixture, &NoopIndexLock, Some(&repo)))
        .await
        .unwrap_err();
    assert!(matches!(error, PublishError::Preview(_)));
    assert!(events.lock().unwrap().is_empty());
    assert_eq!(repo.states(), vec![ExportState::Failed]);
}

#[tokio::test]
async fn preview_tar_with_a_secret_is_rejected_before_upload() {
    let fixture = fixture(RUN, "openai", "gpt-5.5");
    write_tar_gz(
        &fixture.report.preview_dir.join("preview.tar.gz"),
        &[(
            "_next/static/chunk.js",
            b"const key = 'sk-live-very-secret';",
        )],
    );
    let events = Arc::new(Mutex::new(Vec::new()));
    let fail = Arc::new(Mutex::new(None));
    let (stores, events) = recording_stores(events, fail);
    let repo = RecordingRepo::new();
    let error = publish_export(&request(&stores, &fixture, &NoopIndexLock, Some(&repo)))
        .await
        .unwrap_err();
    assert!(matches!(error, PublishError::Secret(_)));
    assert!(!error.to_string().contains("sk-live-very-secret"));
    assert!(events.lock().unwrap().is_empty());
    assert_eq!(repo.states(), vec![ExportState::Failed]);
}

#[tokio::test]
async fn public_result_secret_marks_failed_before_upload() {
    let mut fixture = fixture(RUN, "openai", "gpt-5.5");
    fixture.result.errors = vec!["provider rejected key sk-live-very-secret".into()];
    let events = Arc::new(Mutex::new(Vec::new()));
    let fail = Arc::new(Mutex::new(None));
    let (stores, events) = recording_stores(events, fail);
    let repo = RecordingRepo::new();
    let error = publish_export(&request(&stores, &fixture, &NoopIndexLock, Some(&repo)))
        .await
        .unwrap_err();
    assert!(matches!(error, PublishError::Secret(_)));
    assert!(events.lock().unwrap().is_empty());
    assert_eq!(repo.states(), vec![ExportState::Failed]);
}

#[tokio::test]
async fn missing_private_artifact_marks_failed_before_upload() {
    let fixture = fixture(RUN, "openai", "gpt-5.5");
    std::fs::remove_file(fixture.report.private_dir.join("conversation.json")).unwrap();
    let events = Arc::new(Mutex::new(Vec::new()));
    let fail = Arc::new(Mutex::new(None));
    let (stores, events) = recording_stores(events, fail);
    let repo = RecordingRepo::new();
    let error = publish_export(&request(&stores, &fixture, &NoopIndexLock, Some(&repo)))
        .await
        .unwrap_err();
    assert!(matches!(error, PublishError::InvalidExport(_)));
    assert!(events.lock().unwrap().is_empty());
    assert_eq!(repo.states(), vec![ExportState::Failed]);
}

#[tokio::test]
async fn source_secret_marks_failed_before_upload() {
    let fixture = fixture(RUN, "openai", "gpt-5.5");
    write_tar_gz(
        &fixture.report.private_dir.join("source.tar.gz"),
        &[("src/leak.txt", b"token: sk-live-very-secret")],
    );
    let events = Arc::new(Mutex::new(Vec::new()));
    let fail = Arc::new(Mutex::new(None));
    let (stores, events) = recording_stores(events, fail);
    let repo = RecordingRepo::new();
    let error = publish_export(&request(&stores, &fixture, &NoopIndexLock, Some(&repo)))
        .await
        .unwrap_err();
    assert!(matches!(error, PublishError::Secret(_)));
    assert!(events.lock().unwrap().is_empty());
    assert_eq!(repo.states(), vec![ExportState::Failed]);
}

#[tokio::test]
async fn configured_preview_max_is_enforced_before_upload() {
    let fixture = fixture(RUN, "openai", "gpt-5.5");
    let events = Arc::new(Mutex::new(Vec::new()));
    let fail = Arc::new(Mutex::new(None));
    let (stores, events) = recording_stores(events, fail);
    let repo = RecordingRepo::new();
    let error = publish_export(&PublishRequest {
        stores: &stores,
        report: &fixture.report,
        run: &fixture.run,
        arena: &fixture.arena,
        result: &fixture.result,
        preview_manifest: Some(&fixture.preview),
        preview_max_bytes: 1,
        locker: &NoopIndexLock,
        repo: Some(&repo),
    })
    .await
    .unwrap_err();
    assert!(matches!(error, PublishError::Preview(_)));
    assert!(events.lock().unwrap().is_empty());
    assert_eq!(repo.states(), vec![ExportState::Failed]);
}

#[tokio::test]
async fn artifact_store_failures_never_mark_uploaded() {
    let fixture = fixture(RUN, "openai", "gpt-5.5");
    let base = format!("arena/{RUN}/{DIR}");
    for (kind, fail_key) in [
        ("private", format!("{base}/source.tar.gz")),
        ("preview", format!("{base}/preview.tar.gz")),
        ("public", format!("{base}/result.json")),
    ] {
        let events = Arc::new(Mutex::new(Vec::new()));
        let public_fail = Arc::new(Mutex::new(None));
        let private_fail = Arc::new(Mutex::new(None));
        let preview_fail = Arc::new(Mutex::new(None));
        match kind {
            "private" => *private_fail.lock().unwrap() = Some(fail_key),
            "preview" => *preview_fail.lock().unwrap() = Some(fail_key),
            "public" => *public_fail.lock().unwrap() = Some(fail_key),
            _ => unreachable!(),
        }
        let stores = recording_stores_all(events.clone(), public_fail, private_fail, preview_fail);
        let repo = RecordingRepo::new();
        let error = publish_export(&request(&stores, &fixture, &NoopIndexLock, Some(&repo)))
            .await
            .unwrap_err();
        assert!(matches!(error, PublishError::Store(_)), "{kind}: {error}");
        assert_eq!(
            repo.states(),
            vec![ExportState::Failed],
            "{kind} failure must not mark uploaded"
        );
        let events = events.lock().unwrap().clone();
        assert!(
            !events.contains(&format!("preview:{base}/preview.json")),
            "{kind}: preview marker must not be uploaded"
        );
        assert!(
            !events.contains(&format!("public:{INDEX_KEY}")),
            "{kind}: index must not be written"
        );
    }
}

#[tokio::test]
async fn corrupt_index_rebuild_includes_all_existing_results() {
    let first = fixture(RUN, "openai", "gpt-5.5");
    let second = fixture(
        "website_2026-12-01T13-00-00-000Z",
        "anthropic",
        "claude-sonnet-4-5",
    );
    let stores = ArenaStores::in_memory();
    publish_export(&request(&stores, &first, &NoopIndexLock, None))
        .await
        .unwrap();
    stores
        .public
        .put(INDEX_KEY, b"corrupt".to_vec(), Some("application/json"))
        .await
        .unwrap();

    let report = publish_export(&request(&stores, &second, &NoopIndexLock, None))
        .await
        .unwrap();
    assert_eq!(report.index_runs, 2);

    let index: IndexV2 =
        serde_json::from_slice(&stores.public.get(INDEX_KEY).await.unwrap().unwrap()).unwrap();
    assert_eq!(index.runs.len(), 2);
    let scenario_ts: Vec<&str> = index
        .runs
        .iter()
        .map(|run| run.scenario_ts.as_str())
        .collect();
    assert_eq!(
        scenario_ts,
        vec![
            "website_2026-12-01T13-00-00-000Z",
            "website_2026-12-01T12-00-00-000Z"
        ]
    );
    assert_eq!(
        index
            .runs
            .iter()
            .find(|run| run.scenario_ts == RUN)
            .unwrap()
            .models[0]
            .dir
            .as_deref(),
        Some(DIR)
    );

    let stats: ArenaStatsV2 =
        serde_json::from_slice(&stores.public.get(STATS_KEY).await.unwrap().unwrap()).unwrap();
    assert_eq!(stats.cost.len(), 2);
    assert!(stats.cost.iter().all(|entry| entry.runs == 1));
}

#[tokio::test]
async fn crash_after_artifacts_leaves_uploaded_until_index_succeeds() {
    let fixture = fixture(RUN, "openai", "gpt-5.5");
    let events = Arc::new(Mutex::new(Vec::new()));
    let fail = Arc::new(Mutex::new(Some(INDEX_KEY.to_string())));
    let (stores, _events) = recording_stores(events, fail.clone());
    let repo = RecordingRepo::new();

    let error = publish_export(&request(&stores, &fixture, &NoopIndexLock, Some(&repo)))
        .await
        .unwrap_err();
    assert!(matches!(error, PublishError::Store(_)));
    assert_eq!(repo.states(), vec![ExportState::Uploaded]);
    assert_eq!(
        stores.public.get(INDEX_KEY).await.unwrap(),
        None,
        "a failed index write must not be visible"
    );
    assert!(stores
        .public
        .get(&format!("arena/{RUN}/{DIR}/result.json"))
        .await
        .unwrap()
        .is_some());
    assert!(stores
        .preview
        .get(&format!("arena/{RUN}/{DIR}/preview.json"))
        .await
        .unwrap()
        .is_some());

    *fail.lock().unwrap() = None;
    let report = publish_export(&request(&stores, &fixture, &NoopIndexLock, Some(&repo)))
        .await
        .unwrap();
    assert!(report.indexed);
    assert_eq!(
        repo.states(),
        vec![ExportState::Uploaded, ExportState::Indexed]
    );
    assert!(stores.public.get(INDEX_KEY).await.unwrap().is_some());
}

#[tokio::test]
async fn crash_after_index_before_stats_never_marks_indexed() {
    let fixture = fixture(RUN, "openai", "gpt-5.5");
    let events = Arc::new(Mutex::new(Vec::new()));
    let fail = Arc::new(Mutex::new(Some(STATS_KEY.to_string())));
    let (stores, _events) = recording_stores(events, fail.clone());
    let repo = RecordingRepo::new();

    let error = publish_export(&request(&stores, &fixture, &NoopIndexLock, Some(&repo)))
        .await
        .unwrap_err();
    assert!(matches!(error, PublishError::Store(_)));
    assert_eq!(repo.states(), vec![ExportState::Uploaded]);
    assert!(
        stores.public.get(INDEX_KEY).await.unwrap().is_some(),
        "the index is already written when stats fails"
    );
    assert!(stores.public.get(STATS_KEY).await.unwrap().is_none());

    // Reindex repairs the missing stats without a database row; the export
    // row stays `uploaded` for the API reconciler to promote.
    *fail.lock().unwrap() = None;
    reindex_public(&stores, &NoopIndexLock).await.unwrap();
    assert!(stores.public.get(STATS_KEY).await.unwrap().is_some());
    assert_eq!(repo.states(), vec![ExportState::Uploaded]);
}

#[tokio::test]
async fn index_merge_preserves_other_runs_and_replaces_the_same_dir() {
    let first = fixture(RUN, "openai", "gpt-5.5");
    let second = fixture(
        "website_2026-12-01T13-00-00-000Z",
        "anthropic",
        "claude-sonnet-4-5",
    );

    let mut index = IndexV2::default();
    merge_index(&mut index, index_from_result(&first.result, DIR).unwrap());
    merge_index(
        &mut index,
        index_from_result(&second.result, "anthropic/claude-sonnet-4-5").unwrap(),
    );
    assert_eq!(index.runs.len(), 2);
    assert_eq!(
        index.runs[0].scenario_ts, "website_2026-12-01T13-00-00-000Z",
        "newest run sorts first"
    );
    index
        .runs
        .iter_mut()
        .find(|run| run.scenario_ts == RUN)
        .unwrap()
        .models[0]
        .judge_score = Some(0.8);

    let mut updated = first.result.clone();
    updated.duration_ms = 1;
    updated.cost_usd = Some(9.99);
    merge_index(&mut index, index_from_result(&updated, DIR).unwrap());

    assert_eq!(index.runs.len(), 2, "same run must not be duplicated");
    let first_run = index
        .runs
        .iter()
        .find(|run| run.scenario_ts == RUN)
        .unwrap();
    assert_eq!(first_run.models.len(), 1, "same dir replaces one entry");
    assert_eq!(first_run.models[0].duration_ms, Some(1));
    assert_eq!(first_run.models[0].cost, Some(9.99));
    assert_eq!(first_run.models[0].judge_score, Some(0.8));
    let second_run = index
        .runs
        .iter()
        .find(|run| run.scenario_ts == "website_2026-12-01T13-00-00-000Z")
        .unwrap();
    assert_eq!(
        second_run.models[0].dir.as_deref(),
        Some("anthropic/claude-sonnet-4-5")
    );
}

#[test]
fn stats_key_cost_and_tps_by_model_id_not_display_name() {
    let fixture = fixture(RUN, "openai", "gpt-5.5");
    let mut alpha = fixture.result.clone();
    alpha.model = "shared-name".into();
    alpha.model_id = "alpha".into();
    let mut beta = fixture.result.clone();
    beta.model = "shared-name".into();
    beta.model_id = "beta".into();

    let stats = stats_from_results(&[alpha, beta], "t");
    assert_eq!(stats.cost.len(), 2, "different model ids must not merge");
    assert_eq!(stats.tps.len(), 2);
    let cost_models: Vec<&str> = stats
        .cost
        .iter()
        .map(|entry| entry.model.as_str())
        .collect();
    assert_eq!(cost_models, ["shared-name", "shared-name"]);
    let tps_ids: Vec<&str> = stats
        .tps
        .iter()
        .map(|entry| entry.model_id.as_str())
        .collect();
    assert_eq!(tps_ids, ["alpha", "beta"]);
}

#[tokio::test]
async fn stats_keep_unknown_cost_null_and_withhold_cost_per_success() {
    let fixture = fixture(RUN, "openai", "gpt-5.5");
    let mut unknown = fixture.result.clone();
    unknown.cost_usd = None;

    let stats = stats_from_results(&[unknown.clone()], "2026-12-01T12:10:00.000Z");
    let entry = &stats.cost[0];
    assert_eq!(entry.total_cost, None);
    assert_eq!(entry.cost_per_success, None);
    assert_eq!(entry.avg_cost_per_run, None);
    assert_eq!(entry.total_tokens, 138_000);

    let value = serde_json::to_value(entry).unwrap();
    assert!(value["totalCost"].is_null());
    assert!(value["costPerSuccess"].is_null());
    assert!(value["avgCostPerRun"].is_null());
    assert_eq!(value["successRate"], 1.0);

    let mut failed = fixture.result.clone();
    failed.cost_usd = Some(1.0);
    failed.success = false;
    failed.agent_status = AgentStatus::Error;
    failed.status = AgentStatus::Error;
    let stats = stats_from_results(&[failed], "t");
    assert_eq!(stats.cost[0].total_cost, Some(1.0));
    assert_eq!(stats.cost[0].cost_per_success, None);
    assert_eq!(stats.cost[0].avg_cost_per_run, Some(1.0));

    let stats = stats_from_results(&[unknown, fixture.result.clone()], "t");
    assert_eq!(
        stats.cost[0].total_cost, None,
        "a partial known sum must not be reported as the total"
    );
    assert_eq!(stats.cost[0].runs, 2);
    assert_eq!(stats.cost[0].successes, 2);
}

#[tokio::test]
async fn corrupt_or_missing_index_is_repaired_from_public_results() {
    let fixture = fixture(RUN, "openai", "gpt-5.5");
    let stores = ArenaStores::in_memory();
    stores
        .public
        .put(INDEX_KEY, b"{not json".to_vec(), Some("application/json"))
        .await
        .unwrap();

    publish_export(&PublishRequest {
        stores: &stores,
        report: &fixture.report,
        run: &fixture.run,
        arena: &fixture.arena,
        result: &fixture.result,
        preview_manifest: Some(&fixture.preview),
        preview_max_bytes: DEFAULT_PREVIEW_MAX_BYTES,
        locker: &NoopIndexLock,
        repo: None,
    })
    .await
    .unwrap();

    let index: IndexV2 =
        serde_json::from_slice(&stores.public.get(INDEX_KEY).await.unwrap().unwrap()).unwrap();
    assert_eq!(index.runs.len(), 1);
    assert_eq!(index.runs[0].scenario_ts, RUN);
    assert!(index.generated_at.ends_with('Z'));

    // Missing index heals the same way.
    stores.public.delete(INDEX_KEY).await.unwrap();
    let report = publish_export(&PublishRequest {
        stores: &stores,
        report: &fixture.report,
        run: &fixture.run,
        arena: &fixture.arena,
        result: &fixture.result,
        preview_manifest: Some(&fixture.preview),
        preview_max_bytes: DEFAULT_PREVIEW_MAX_BYTES,
        locker: &NoopIndexLock,
        repo: None,
    })
    .await
    .unwrap();
    assert_eq!(report.index_runs, 1);
    assert!(stores.public.get(INDEX_KEY).await.unwrap().is_some());
}

#[tokio::test]
async fn reindex_rebuilds_index_and_stats_without_deleting_unknown_objects() {
    let first = fixture(RUN, "openai", "gpt-5.5");
    let second = fixture(
        "website_2026-12-01T13-00-00-000Z",
        "anthropic",
        "claude-sonnet-4-5",
    );
    let stores = ArenaStores::in_memory();
    let repo = RecordingRepo::new();
    for fixture in [&first, &second] {
        publish_export(&request(&stores, fixture, &NoopIndexLock, Some(&repo)))
            .await
            .unwrap();
    }

    // Lose the index and stats, and leave unrelated objects in place.
    stores
        .public
        .put(INDEX_KEY, b"corrupt".to_vec(), Some("application/json"))
        .await
        .unwrap();
    stores.public.delete(STATS_KEY).await.unwrap();
    stores
        .public
        .put(
            "arena/manual/keep.txt",
            b"keep".to_vec(),
            Some("text/plain"),
        )
        .await
        .unwrap();
    let corrupt_result = "arena/website_2026-12-01T14-00-00-000Z/openai/gpt-5.5/result.json";
    stores
        .public
        .put(corrupt_result, b"{".to_vec(), Some("application/json"))
        .await
        .unwrap();

    let report = reindex_public(&stores, &NoopIndexLock).await.unwrap();
    assert_eq!(report.result_count, 2);
    assert_eq!(report.skipped, vec![corrupt_result.to_string()]);
    assert_eq!(report.index_runs, 2);
    assert_eq!(report.stats_models, 2);

    let index: IndexV2 =
        serde_json::from_slice(&stores.public.get(INDEX_KEY).await.unwrap().unwrap()).unwrap();
    assert_eq!(index.runs.len(), 2);
    assert_eq!(
        index.runs[0].scenario_ts,
        "website_2026-12-01T13-00-00-000Z"
    );
    assert_eq!(
        index.runs[0].models[0].dir.as_deref(),
        Some("anthropic/claude-sonnet-4-5")
    );
    assert_eq!(
        stores.public.get("arena/manual/keep.txt").await.unwrap(),
        Some(b"keep".to_vec())
    );
    assert_eq!(
        stores.public.get(corrupt_result).await.unwrap(),
        Some(b"{".to_vec())
    );

    let stats: ArenaStatsV2 =
        serde_json::from_slice(&stores.public.get(STATS_KEY).await.unwrap().unwrap()).unwrap();
    assert_eq!(stats.cost.len(), 2);
    assert!(stats.cost.iter().all(|entry| entry.runs == 1));

    // Repeating is idempotent: same runs/models, same skipped object.
    let before = (index.runs.len(), stats.cost.len());
    let again = reindex_public(&stores, &NoopIndexLock).await.unwrap();
    assert_eq!(again.result_count, 2);
    assert_eq!(again.skipped, vec![corrupt_result.to_string()]);
    assert_eq!(again.index_runs, before.0);
    assert_eq!(again.stats_models, before.1);
}

#[tokio::test]
async fn reindex_preserves_sync_metadata_and_judge_scores() {
    let fixture = fixture(RUN, "openai", "gpt-5.5");
    let stores = ArenaStores::in_memory();
    publish_export(&request(&stores, &fixture, &NoopIndexLock, None))
        .await
        .unwrap();

    let mut index: IndexV2 =
        serde_json::from_slice(&stores.public.get(INDEX_KEY).await.unwrap().unwrap()).unwrap();
    index.runs[0].synced_at = Some("2026-12-01T12:20:00.000Z".into());
    index.runs[0].stale = Some(false);
    index.runs[0].sync_attempts = Some(3);
    index.runs[0].sync_error = Some("previous retry".into());
    index.runs[0].models[0].judge_score = Some(0.75);
    stores
        .public
        .put(
            INDEX_KEY,
            serde_json::to_vec(&index).unwrap(),
            Some("application/json"),
        )
        .await
        .unwrap();

    reindex_public(&stores, &NoopIndexLock).await.unwrap();
    let rebuilt: IndexV2 =
        serde_json::from_slice(&stores.public.get(INDEX_KEY).await.unwrap().unwrap()).unwrap();
    let run = &rebuilt.runs[0];
    assert_eq!(run.synced_at.as_deref(), Some("2026-12-01T12:20:00.000Z"));
    assert_eq!(run.stale, Some(false));
    assert_eq!(run.sync_attempts, Some(3));
    assert_eq!(run.sync_error.as_deref(), Some("previous retry"));
    assert_eq!(run.task_prompt.as_deref(), Some("Build a website."));
    assert_eq!(run.models[0].judge_score, Some(0.75));
}

#[tokio::test]
async fn reindex_refuses_to_erase_a_non_empty_index_without_force() {
    let fixture = fixture(RUN, "openai", "gpt-5.5");
    let stores = ArenaStores::in_memory();
    publish_export(&request(&stores, &fixture, &NoopIndexLock, None))
        .await
        .unwrap();
    let before = stores.public.get(INDEX_KEY).await.unwrap().unwrap();
    let result_key = format!("arena/{RUN}/{DIR}/result.json");
    stores.public.delete(&result_key).await.unwrap();

    let error = reindex_public(&stores, &NoopIndexLock).await.unwrap_err();
    assert!(matches!(error, PublishError::Refused(_)));
    assert_eq!(
        stores.public.get(INDEX_KEY).await.unwrap(),
        Some(before),
        "a refused reindex must not overwrite the index"
    );

    let report = reindex_public_with_force(&stores, &NoopIndexLock, true)
        .await
        .unwrap();
    assert_eq!(report.result_count, 0);
    let index: IndexV2 =
        serde_json::from_slice(&stores.public.get(INDEX_KEY).await.unwrap().unwrap()).unwrap();
    assert!(index.runs.is_empty());
}

#[tokio::test]
async fn public_prefix_guard_rejects_non_arena_keys_before_upload() {
    for key in [
        "catalog/catalog.json",
        "ARENA/index.json",
        "arena/../index.json",
    ] {
        assert!(validate_key(key).is_err(), "{key:?} must be rejected");
    }
    let public = MemoryStore::new();
    assert!(matches!(
        public.put("catalog/catalog.json", vec![], None).await,
        Err(StoreError::InvalidKey { .. })
    ));

    let mut fixture = fixture(RUN, "openai", "gpt-5.5");
    fixture.run.model_id = "../escape".into();
    let events = Arc::new(Mutex::new(Vec::new()));
    let fail = Arc::new(Mutex::new(None));
    let (stores, events) = recording_stores(events, fail);
    let error = publish_export(&request(&stores, &fixture, &NoopIndexLock, None))
        .await
        .unwrap_err();
    assert!(matches!(error, PublishError::InvalidExport(_)));
    assert!(
        events.lock().unwrap().is_empty(),
        "an unsafe dir must fail before the first upload"
    );
}

#[test]
fn result_key_parser_keeps_raw_dir_segments() {
    assert_eq!(
        dir_from_result_key("arena/website_2026-12-01T12-00-00-000Z/openai/gpt-5.5/result.json"),
        Some("openai/gpt-5.5")
    );
    assert_eq!(dir_from_result_key("arena/index.json"), None);
    assert_eq!(dir_from_result_key("catalog/run/dir/result.json"), None);
}

#[test]
fn index_from_result_requires_a_valid_scenario_timestamp() {
    let fixture = fixture(RUN, "openai", "gpt-5.5");
    assert!(index_from_result(&fixture.result, DIR).is_some());
    let mut bad = fixture.result.clone();
    bad.run_id = "not-a-run-id".into();
    assert!(index_from_result(&bad, DIR).is_none());
}

#[test]
fn index_model_round_trips_with_expected_optional_fields() {
    let model = IndexModelV2 {
        model: "gpt-5.5".into(),
        model_id: Some("gpt-5.5".into()),
        dir: Some(DIR.into()),
        slug: Some("openai~gpt-5.5".into()),
        ..IndexModelV2::default()
    };
    let value = serde_json::to_value(model).unwrap();
    assert_eq!(value["dir"], DIR);
    assert_eq!(value["slug"], "openai~gpt-5.5");
}
