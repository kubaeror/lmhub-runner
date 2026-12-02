//! Publish a worker export to the three arena buckets and maintain the public
//! index/stats documents.
//!
//! Upload order is part of the public contract:
//!
//! 1. private artifacts (`source.tar.gz`, statistics/events/conversation/logs);
//! 2. `preview.tar.gz`;
//! 3. public `result.json` and screenshots;
//! 4. `preview.json` **last** (the preview marker);
//! 5. `arena/index.json` and `arena/stats.json`.
//!
//! An uploader that observes `preview.json` can therefore rely on the preview
//! tar and the public result/screenshots already being durable. The export row
//! is marked `uploaded` only after every artifact object succeeded and
//! `indexed` only after both index and stats were written; a failure in
//! between leaves `uploaded` (or `failed`) for reconciliation.
//!
//! `arena/index.json` is a read-modify-write document. Callers inject an
//! [`IndexLock`] so the production writer can hold a Postgres advisory lock
//! while tests use a no-op/recording lock without a database. The index is
//! merged, never rebuilt from a guessed prior state: a missing or corrupt
//! object starts a fresh index with a warning, which preserves the "never
//! fabricate history" rule.

use crate::config::PUBLIC_PREFIX;
use crate::db::ArenaRepository;
use crate::export::{validate_preview_tar, ExportReport, PreviewError};
use crate::s3::{run_object_key, validate_key, ArenaStore, ArenaStores, StoreError};
use crate::secrets::{
    scan_bytes, scan_source_tar, scan_tar_entries, scan_text_artifact, SecretScanError,
};
use crate::types::{
    model_slug, scenario_ts_from_run_id, Arena, ArenaCostEntry, ArenaStatsV2, ArenaTpsEntry,
    ExportState, IndexModelV2, IndexRunV2, IndexV2, PreviewManifest, ResultV2, Run,
};
use async_trait::async_trait;
use lmhub_core::now_ts;
use lmhub_core::stats::round;
use serde::Serialize;
use sqlx::{PgPool, Postgres, Transaction};
use std::collections::BTreeMap;
use std::path::Path;
use uuid::Uuid;

/// Public index object key.
pub const INDEX_KEY: &str = "arena/index.json";
/// Public stats object key.
pub const STATS_KEY: &str = "arena/stats.json";

/// Private artifacts copied for every exported run, with their content types.
const PRIVATE_FILES: &[(&str, &str)] = &[
    ("source.tar.gz", "application/gzip"),
    ("artifact-manifest.json", "application/json"),
    ("statistics.json", "application/json"),
    ("events.jsonl", "application/x-ndjson"),
    ("conversation.json", "application/json"),
    ("build.log", "text/plain; charset=utf-8"),
    ("install.log", "text/plain; charset=utf-8"),
    ("dependency-check.json", "application/json"),
];

/// Strings that must never appear in a public `result.json`.
///
/// The result type has no source/log fields by construction; this is a second
/// line of defence against a redaction regression that leaves a private path
/// in an error string.
pub(crate) const FORBIDDEN_RESULT_SUBSTRINGS: &[&str] = &[
    "lmhub-arena-private",
    "source.tar.gz",
    "artifact-manifest.json",
    "statistics.json",
    "events.jsonl",
    "conversation.json",
    "build.log",
    "install.log",
    "dependency-check.json",
    "/work/",
];

/// Upload/reconciliation state sink for one run.
///
/// `internal_run_id` is the `runs.id` UUID, not the public `exportRunId`.
#[async_trait]
pub trait ExportStateWriter: Send + Sync {
    async fn set_export_state(
        &self,
        internal_run_id: &str,
        state: ExportState,
    ) -> Result<(), PublishError>;
}

/// Production [`ExportStateWriter`] backed by [`ArenaRepository`].
#[derive(Clone)]
pub struct RepositoryExportState {
    repo: ArenaRepository,
}

impl RepositoryExportState {
    pub fn new(repo: ArenaRepository) -> Self {
        Self { repo }
    }
}

#[async_trait]
impl ExportStateWriter for RepositoryExportState {
    async fn set_export_state(
        &self,
        internal_run_id: &str,
        state: ExportState,
    ) -> Result<(), PublishError> {
        let run_id = Uuid::parse_str(internal_run_id).map_err(|_| {
            PublishError::InvalidExport(format!(
                "internal run id {internal_run_id:?} is not a UUID"
            ))
        })?;
        let current = self
            .repo
            .get_run(run_id)
            .await
            .map_err(|error| PublishError::Database(error.to_string()))?;
        // `indexed` is terminal. Re-exporting an indexed run may rewrite the
        // same objects, but it must not try to demote the row back to
        // uploaded/failed (the DB guard would reject it and abort the retry).
        if current.export_state == ExportState::Indexed && state != ExportState::Indexed {
            return Ok(());
        }
        self.repo
            .set_export_state(run_id, state)
            .await
            .map_err(|error| PublishError::Database(error.to_string()))?;
        Ok(())
    }
}

/// Held while `arena/index.json` is read, merged and written.
#[async_trait]
pub trait IndexLease: Send {
    async fn release(self: Box<Self>) -> Result<(), PublishError>;
}

/// Cross-process index lock.
#[async_trait]
pub trait IndexLock: Send + Sync {
    async fn acquire(&self) -> Result<Box<dyn IndexLease>, PublishError>;
}

/// No-op lock for single-writer tests and local dry runs.
#[derive(Debug, Default, Clone, Copy)]
pub struct NoopIndexLock;

struct NoopLease;

#[async_trait]
impl IndexLease for NoopLease {
    async fn release(self: Box<Self>) -> Result<(), PublishError> {
        Ok(())
    }
}

#[async_trait]
impl IndexLock for NoopIndexLock {
    async fn acquire(&self) -> Result<Box<dyn IndexLease>, PublishError> {
        Ok(Box::new(NoopLease))
    }
}

/// Postgres advisory lock (`hashtext('arena.index')`) held by a transaction.
///
/// The transaction owns a pooled connection, so the lock can never be returned
/// to the pool while still held. Dropping an unreleased lease rolls the
/// transaction back, which releases the lock automatically.
pub struct PgIndexLock {
    pool: PgPool,
}

impl PgIndexLock {
    pub fn new(pool: PgPool) -> Self {
        Self { pool }
    }

    pub fn from_repository(repo: &ArenaRepository) -> Self {
        Self::new(repo.pool().clone())
    }
}

struct PgIndexLease {
    tx: Option<Transaction<'static, Postgres>>,
}

#[async_trait]
impl IndexLease for PgIndexLease {
    async fn release(mut self: Box<Self>) -> Result<(), PublishError> {
        if let Some(tx) = self.tx.take() {
            tx.commit()
                .await
                .map_err(|error| PublishError::Lock(error.to_string()))?;
        }
        Ok(())
    }
}

#[async_trait]
impl IndexLock for PgIndexLock {
    async fn acquire(&self) -> Result<Box<dyn IndexLease>, PublishError> {
        let mut tx = self
            .pool
            .begin()
            .await
            .map_err(|error| PublishError::Lock(error.to_string()))?;
        sqlx::query("SELECT pg_advisory_xact_lock(hashtext('arena.index'))")
            .execute(&mut *tx)
            .await
            .map_err(|error| PublishError::Lock(error.to_string()))?;
        Ok(Box::new(PgIndexLease { tx: Some(tx) }))
    }
}

/// Everything needed to publish one worker export.
pub struct PublishRequest<'a> {
    pub stores: &'a ArenaStores,
    pub report: &'a ExportReport,
    pub run: &'a Run,
    pub arena: &'a Arena,
    /// Final public document. Callers apply database-only fields such as
    /// `phases.queueMs` before publishing; `publish_export` also fills
    /// `queueMs` from `run.queue_ms` when the row has it.
    pub result: &'a ResultV2,
    /// `Some` only when the preview tar and both screenshots are available.
    pub preview_manifest: Option<&'a PreviewManifest>,
    /// Configured `PREVIEW_MAX_BYTES`; the preview tar is revalidated against
    /// this limit before upload.
    pub preview_max_bytes: u64,
    pub locker: &'a dyn IndexLock,
    pub repo: Option<&'a dyn ExportStateWriter>,
}

/// Successful publication summary (keys are in upload order).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PublishReport {
    pub run_id: String,
    pub dir: String,
    pub generated_at: String,
    pub private_keys: Vec<String>,
    pub preview_keys: Vec<String>,
    pub public_keys: Vec<String>,
    pub index_key: String,
    pub stats_key: String,
    pub index_runs: usize,
    pub stats_models: usize,
    pub uploaded: bool,
    pub indexed: bool,
}

/// Rebuild summary for [`reindex_public`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReindexReport {
    pub generated_at: String,
    pub result_count: usize,
    /// Result keys that could not be parsed. They are left untouched.
    pub skipped: Vec<String>,
    pub index_runs: usize,
    pub stats_models: usize,
    pub index_key: String,
    pub stats_key: String,
}

#[derive(Debug, thiserror::Error)]
pub enum PublishError {
    #[error(transparent)]
    Store(#[from] StoreError),
    #[error("preview rejected: {0}")]
    Preview(#[from] PreviewError),
    #[error("secret scan failed: {0}")]
    Secret(#[from] SecretScanError),
    #[error("invalid export: {0}")]
    InvalidExport(String),
    #[error("public result contains private data: {0}")]
    UnsafeResult(String),
    #[error("refused: {0}")]
    Refused(String),
    #[error("index lock failed: {0}")]
    Lock(String),
    #[error("database error: {0}")]
    Database(String),
    #[error("json error: {0}")]
    Json(#[from] serde_json::Error),
    #[error("cannot read or write {path}: {source}")]
    Io {
        path: std::path::PathBuf,
        #[source]
        source: std::io::Error,
    },
}

/// One object ready to upload.
struct PreparedObject {
    key: String,
    bytes: Vec<u8>,
    content_type: &'static str,
}

struct PreparedUpload {
    private: Vec<PreparedObject>,
    preview_tar: Option<PreparedObject>,
    public: Vec<PreparedObject>,
    preview_marker: Option<PreparedObject>,
    result: ResultV2,
}

/// Publish one export and update the global index/stats.
///
/// Idempotent: every object is overwritten, the index entry for this run/dir
/// is replaced, and stats are rebuilt from the public results. A retry after a
/// partial failure is therefore safe.
pub async fn publish_export(request: &PublishRequest<'_>) -> Result<PublishReport, PublishError> {
    let run_id = request.run.export_run_id.clone();
    let dir = format!("{}/{}", request.run.provider_id, request.run.model_id);
    // A validation/packaging failure happens before any object upload. It must
    // still leave a reconciliation signal: `failed` (the repository adapter
    // refuses to demote an already-indexed row).
    let prepared = match prepare_validated(request, &run_id, &dir) {
        Ok(prepared) => prepared,
        Err(error) => {
            mark_failed(request).await;
            return Err(error);
        }
    };
    let mut report = PublishReport {
        run_id: run_id.clone(),
        dir: dir.clone(),
        generated_at: String::new(),
        private_keys: prepared.private.iter().map(|o| o.key.clone()).collect(),
        preview_keys: Vec::new(),
        public_keys: prepared.public.iter().map(|o| o.key.clone()).collect(),
        index_key: INDEX_KEY.to_string(),
        stats_key: STATS_KEY.to_string(),
        index_runs: 0,
        stats_models: 0,
        uploaded: false,
        indexed: false,
    };
    if let Some(tar) = &prepared.preview_tar {
        report.preview_keys.push(tar.key.clone());
    }
    if let Some(marker) = &prepared.preview_marker {
        report.preview_keys.push(marker.key.clone());
    }

    // 1. private artifacts ---------------------------------------------------
    if let Err(error) = upload_objects(request.stores.private.as_ref(), prepared.private).await {
        mark_failed(request).await;
        return Err(error);
    }

    // 2. preview tar ---------------------------------------------------------
    if let Some(tar) = prepared.preview_tar {
        if let Err(error) = upload_objects(request.stores.preview.as_ref(), vec![tar]).await {
            mark_failed(request).await;
            return Err(error);
        }
    }

    // 3. public result + screenshots ----------------------------------------
    if let Err(error) = upload_objects(request.stores.public.as_ref(), prepared.public).await {
        mark_failed(request).await;
        return Err(error);
    }

    // 4. preview marker LAST -------------------------------------------------
    if let Some(marker) = prepared.preview_marker {
        if let Err(error) = upload_objects(request.stores.preview.as_ref(), vec![marker]).await {
            mark_failed(request).await;
            return Err(error);
        }
    }

    // Every artifact object is durable; only now may the row be `uploaded`.
    if let Some(repo) = request.repo {
        repo.set_export_state(&request.run.id, ExportState::Uploaded)
            .await?;
    }
    report.uploaded = true;

    // 5. index + stats under the cross-process lock --------------------------
    let lease = request.locker.acquire().await?;
    let outcome = write_index_and_stats(request, &prepared.result, &run_id, &dir).await;
    let counts = match outcome {
        Ok(counts) => {
            lease.release().await?;
            counts
        }
        Err(error) => {
            if let Err(release_error) = lease.release().await {
                tracing::warn!(%release_error, "index lock release failed after publish error");
            }
            return Err(error);
        }
    };
    report.generated_at = counts.generated_at;
    report.index_runs = counts.index_runs;
    report.stats_models = counts.stats_models;

    // Both documents are durable; the run is fully indexed.
    if let Some(repo) = request.repo {
        repo.set_export_state(&request.run.id, ExportState::Indexed)
            .await?;
    }
    report.indexed = true;

    Ok(report)
}

struct PublishedCounts {
    generated_at: String,
    index_runs: usize,
    stats_models: usize,
}

fn prepare_validated(
    request: &PublishRequest<'_>,
    run_id: &str,
    dir: &str,
) -> Result<PreparedUpload, PublishError> {
    validate_run_id(run_id)?;
    validate_run_dir(dir)?;
    if request.result.run_id != run_id {
        return Err(PublishError::InvalidExport(format!(
            "result runId {:?} does not match export run id {run_id:?}",
            request.result.run_id
        )));
    }
    prepare_upload(request, run_id, dir)
}

fn prepare_upload(
    request: &PublishRequest<'_>,
    run_id: &str,
    dir: &str,
) -> Result<PreparedUpload, PublishError> {
    let mut result = request.result.clone();
    // Queue wait lives only in the database; the worker cannot know it.
    if let Some(queue_ms) = request.run.queue_ms {
        result.phases.queue_ms = queue_ms;
    }
    // Tool errors often echo the worker's private path (`/work/...`) without
    // leaking any content. Normalize those benign mentions before the guard
    // so a normal failed command cannot block publication; the guard then
    // remains the last line of defence for every other field.
    scrub_public_result(&mut result);
    let result_text = pretty_json(&result)?;
    guard_public_result(&result_text)?;
    scan_text_artifact("public result.json", &result_text)?;

    let mut private = Vec::with_capacity(PRIVATE_FILES.len());
    for (name, content_type) in PRIVATE_FILES {
        let path = request.report.private_dir.join(name);
        let bytes = read_required(&path)?;
        if *name == "source.tar.gz" {
            scan_source_tar(&path)?;
        } else {
            let text = String::from_utf8_lossy(&bytes);
            scan_text_artifact(name, &text)?;
        }
        private.push(PreparedObject {
            key: run_object_key(run_id, dir, name),
            bytes,
            content_type,
        });
    }

    let mut public = vec![PreparedObject {
        key: run_object_key(run_id, dir, "result.json"),
        bytes: result_text.into_bytes(),
        content_type: "application/json",
    }];

    let (preview_tar, preview_marker) = match request.preview_manifest {
        Some(manifest) => {
            if !result.preview_available {
                return Err(PublishError::InvalidExport(
                    "preview manifest supplied but result.previewAvailable is false".into(),
                ));
            }
            if manifest.run_id != run_id {
                return Err(PublishError::InvalidExport(format!(
                    "preview manifest runId {:?} does not match export run id {run_id:?}",
                    manifest.run_id
                )));
            }
            if manifest.model != dir {
                return Err(PublishError::InvalidExport(format!(
                    "preview manifest model {:?} does not match run dir {dir:?}",
                    manifest.model
                )));
            }

            let tar_path = request.report.preview_dir.join("preview.tar.gz");
            validate_preview_tar(&tar_path, request.preview_max_bytes)?;
            scan_tar_entries(&tar_path, "preview archive")?;
            let tar_bytes = read_required(&tar_path)?;

            public.push(PreparedObject {
                key: run_object_key(run_id, dir, "preview-desktop.png"),
                bytes: read_public_binary(&request.report.public_dir.join("preview-desktop.png"))?,
                content_type: "image/png",
            });
            public.push(PreparedObject {
                key: run_object_key(run_id, dir, "preview-mobile.png"),
                bytes: read_public_binary(&request.report.public_dir.join("preview-mobile.png"))?,
                content_type: "image/png",
            });

            let marker_text = pretty_json(manifest)?;
            scan_text_artifact("preview.json", &marker_text)?;
            let marker = PreparedObject {
                key: run_object_key(run_id, dir, "preview.json"),
                bytes: marker_text.into_bytes(),
                content_type: "application/json",
            };
            let tar = PreparedObject {
                key: run_object_key(run_id, dir, "preview.tar.gz"),
                bytes: tar_bytes,
                content_type: "application/gzip",
            };
            (Some(tar), Some(marker))
        }
        None => {
            if result.preview_available {
                return Err(PublishError::InvalidExport(
                    "result.previewAvailable is true but no preview manifest was supplied".into(),
                ));
            }
            (None, None)
        }
    };

    Ok(PreparedUpload {
        private,
        preview_tar,
        public,
        preview_marker,
        result,
    })
}

fn read_public_binary(path: &Path) -> Result<Vec<u8>, PublishError> {
    let bytes = read_required(path)?;
    if let Some(kind) = scan_bytes(&bytes) {
        return Err(PublishError::Secret(SecretScanError::Detected {
            location: path
                .file_name()
                .map(|name| name.to_string_lossy().to_string())
                .unwrap_or_else(|| "public binary".to_string()),
            kind,
        }));
    }
    Ok(bytes)
}

async fn upload_objects(
    store: &dyn ArenaStore,
    objects: Vec<PreparedObject>,
) -> Result<(), PublishError> {
    for object in objects {
        // The public prefix guard is repeated here so a permissive store
        // implementation can never widen the security boundary.
        validate_key(&object.key)?;
        store
            .put(&object.key, object.bytes, Some(object.content_type))
            .await?;
    }
    Ok(())
}

async fn mark_failed(request: &PublishRequest<'_>) {
    if let Some(repo) = request.repo {
        if let Err(error) = repo
            .set_export_state(&request.run.id, ExportState::Failed)
            .await
        {
            tracing::warn!(%error, run = %request.run.id, "could not record failed export state");
        }
    }
}

async fn write_index_and_stats(
    request: &PublishRequest<'_>,
    result: &ResultV2,
    run_id: &str,
    dir: &str,
) -> Result<PublishedCounts, PublishError> {
    let mut results = load_public_results(request.stores.public.as_ref()).await?;
    // Insert the document we just uploaded even if a list is eventually
    // consistent; S3 listings are not part of the correctness argument.
    let current_key = run_object_key(run_id, dir, "result.json");
    results.results.insert(current_key, result.clone());

    let generated_at = now_ts();
    let read = read_index(request.stores.public.as_ref()).await?;
    let entry = index_from_result_with_arena(result, dir, request.arena).ok_or_else(|| {
        PublishError::InvalidExport(format!("run id {run_id:?} is not a valid scenario id"))
    })?;

    let mut index = if read.recovered {
        // A corrupt/missing index cannot be merged safely. Rebuild from every
        // durable result and overlay the current entry (which carries the
        // benchmark prompt metadata) instead of losing all prior history.
        let mut rebuilt = build_index_from_results(&results.results, &generated_at, None);
        merge_index(&mut rebuilt, entry);
        rebuilt
    } else {
        let mut index = read.index;
        index.generated_at = generated_at.clone();
        merge_index(&mut index, entry);
        index
    };
    index.generated_at = generated_at.clone();

    let values: Vec<ResultV2> = results.results.into_values().collect();
    let stats = stats_from_results(&values, &generated_at);

    put_json(request.stores.public.as_ref(), INDEX_KEY, &index).await?;
    put_json(request.stores.public.as_ref(), STATS_KEY, &stats).await?;

    Ok(PublishedCounts {
        generated_at,
        index_runs: index.runs.len(),
        stats_models: stats.cost.len(),
    })
}

/// Rebuild `arena/index.json` and `arena/stats.json` from every public result.
///
/// Unknown objects are never deleted. A missing/corrupt index is replaced, and
/// unparseable result documents are skipped (reported, not fabricated). An
/// empty result listing does not erase a non-empty index unless
/// [`reindex_public_with_force`] is used with `force=true`.
pub async fn reindex_public(
    stores: &ArenaStores,
    locker: &dyn IndexLock,
) -> Result<ReindexReport, PublishError> {
    reindex_public_with_force(stores, locker, false).await
}

/// Reindex with an explicit force flag for an empty/renamed bucket.
pub async fn reindex_public_with_force(
    stores: &ArenaStores,
    locker: &dyn IndexLock,
    force: bool,
) -> Result<ReindexReport, PublishError> {
    // Lock before listing so a concurrent publish cannot write a result after
    // our listing but before our index write.
    let lease = locker.acquire().await?;
    let outcome = reindex_locked(stores, force).await;
    match outcome {
        Ok(report) => {
            lease.release().await?;
            Ok(report)
        }
        Err(error) => {
            if let Err(release_error) = lease.release().await {
                tracing::warn!(%release_error, "index lock release failed after reindex error");
            }
            Err(error)
        }
    }
}

async fn reindex_locked(stores: &ArenaStores, force: bool) -> Result<ReindexReport, PublishError> {
    let read = read_index(stores.public.as_ref()).await?;
    let previous = (!read.recovered).then_some(&read.index);
    let loaded = load_public_results(stores.public.as_ref()).await?;
    let generated_at = now_ts();

    if !force && loaded.results.is_empty() {
        let prior_has_runs = previous.is_some_and(|index| !index.runs.is_empty());
        if prior_has_runs {
            return Err(PublishError::Refused(
                "refusing to replace a non-empty arena/index.json with an empty result listing; use force to proceed"
                    .into(),
            ));
        }
    }

    let mut index = build_index_from_results(&loaded.results, &generated_at, previous);
    index.generated_at = generated_at.clone();
    let mut skipped = loaded.skipped;
    // `build_index_from_results` skips results whose key/run id cannot produce
    // an index entry; report those too.
    for key in loaded.results.keys() {
        let Some(dir) = dir_from_result_key(key) else {
            skipped.push(key.clone());
            continue;
        };
        let result = &loaded.results[key];
        if index_from_result(result, dir).is_none() {
            skipped.push(key.clone());
        }
    }
    skipped.sort();
    skipped.dedup();

    let values: Vec<ResultV2> = loaded.results.values().cloned().collect();
    let stats = stats_from_results(&values, &generated_at);

    put_json(stores.public.as_ref(), INDEX_KEY, &index).await?;
    put_json(stores.public.as_ref(), STATS_KEY, &stats).await?;

    Ok(ReindexReport {
        generated_at,
        result_count: loaded.results.len(),
        skipped,
        index_runs: index.runs.len(),
        stats_models: stats.cost.len(),
        index_key: INDEX_KEY.to_string(),
        stats_key: STATS_KEY.to_string(),
    })
}

/// Build an index from every durable result key.
fn build_index_from_results(
    results: &BTreeMap<String, ResultV2>,
    generated_at: &str,
    previous: Option<&IndexV2>,
) -> IndexV2 {
    let mut index = IndexV2 {
        generated_at: generated_at.to_string(),
        runs: Vec::new(),
    };
    for (key, result) in results {
        if let Some(dir) = dir_from_result_key(key) {
            if let Some(entry) = index_from_result(result, dir) {
                merge_index(&mut index, entry);
            }
        }
    }
    if let Some(previous) = previous {
        preserve_index_metadata(&mut index, previous);
    }
    index
}

/// Keep fields owned by the judge/sync layer when rebuilding from results.
///
/// `result.json` has no judge score or sync bookkeeping; rebuilding must not
/// erase values that a prior valid index supplied. The judge is the only writer
/// of `judgeScore`, so it always wins over a rebuild's `None`.
fn preserve_index_metadata(index: &mut IndexV2, previous: &IndexV2) {
    for run in &mut index.runs {
        let Some(old) = previous
            .runs
            .iter()
            .find(|old| old.scenario_ts == run.scenario_ts)
        else {
            continue;
        };
        if run.task_prompt.is_none() {
            run.task_prompt = old.task_prompt.clone();
        }
        if run.prompt_sha256.is_none() {
            run.prompt_sha256 = old.prompt_sha256.clone();
        }
        run.synced_at = old.synced_at.clone();
        run.stale = old.stale;
        run.sync_attempts = old.sync_attempts;
        run.sync_error = old.sync_error.clone();
        for model in &mut run.models {
            if model.judge_score.is_none() {
                if let Some(old_model) = old
                    .models
                    .iter()
                    .find(|old_model| same_model(old_model, model))
                {
                    model.judge_score = old_model.judge_score;
                }
            }
        }
    }
}

struct LoadedResults {
    results: BTreeMap<String, ResultV2>,
    skipped: Vec<String>,
}

async fn load_public_results(store: &dyn ArenaStore) -> Result<LoadedResults, PublishError> {
    let keys = store.list_prefix(PUBLIC_PREFIX).await?;
    let mut results = BTreeMap::new();
    let mut skipped = Vec::new();
    for key in keys {
        if !is_result_key(&key) {
            continue;
        }
        let Some(bytes) = store.get(&key).await? else {
            skipped.push(key);
            continue;
        };
        match serde_json::from_slice::<ResultV2>(&bytes) {
            Ok(result) => {
                results.insert(key, result);
            }
            Err(error) => {
                tracing::warn!(key, %error, "skipping unparseable public result");
                skipped.push(key);
            }
        }
    }
    skipped.sort();
    Ok(LoadedResults { results, skipped })
}

fn is_result_key(key: &str) -> bool {
    key.starts_with(PUBLIC_PREFIX) && key.ends_with("/result.json")
}

/// Extract the raw `provider/model` dir from `arena/<runId>/<dir>/result.json`.
pub fn dir_from_result_key(key: &str) -> Option<&str> {
    let rest = key
        .strip_prefix(PUBLIC_PREFIX)?
        .strip_suffix("/result.json")?;
    let (run_id, dir) = rest.split_once('/')?;
    if run_id.is_empty() || dir.is_empty() {
        return None;
    }
    Some(dir)
}

/// Build one run entry from a public result. `None` when `result.runId` cannot
/// be parsed as `<scenario>_<timestamp>` (the index requires `scenarioTs`).
pub fn index_from_result(result: &ResultV2, dir: &str) -> Option<IndexRunV2> {
    let mut run = IndexRunV2::for_run(&result.run_id)?;
    run.models.push(index_model_from_result(result, dir));
    Some(run)
}

/// Like [`index_from_result`], adding the public benchmark definition.
pub fn index_from_result_with_arena(
    result: &ResultV2,
    dir: &str,
    arena: &Arena,
) -> Option<IndexRunV2> {
    let mut run = index_from_result(result, dir)?;
    run.task_prompt = Some(arena.task_prompt.clone());
    run.prompt_sha256 = Some(arena.prompt_sha256.clone());
    Some(run)
}

fn index_model_from_result(result: &ResultV2, dir: &str) -> IndexModelV2 {
    IndexModelV2 {
        model: result.model.clone(),
        model_id: Some(result.model_id.clone()),
        dir: Some(dir.to_string()),
        slug: Some(model_slug(dir)),
        started_at: Some(result.started_at.clone()),
        ended_at: Some(result.finished_at.clone()),
        status: Some(result.status.as_str().to_string()),
        turns: Some(result.turns_used),
        tokens_in: Some(result.token_usage.prompt),
        tokens_out: Some(result.token_usage.completion),
        cost: result.cost_usd,
        duration_ms: Some(result.duration_ms),
        judge_score: None,
        success: Some(result.success),
        build_status: Some(result.build_status),
        preview_available: Some(result.preview_available),
        agent_status: Some(result.agent_status),
        tool_calls_failed: Some(
            result
                .tool_stats
                .iter()
                .map(|tool| tool.failed)
                .fold(0u64, u64::saturating_add),
        ),
    }
}

/// Merge one run entry into an existing index.
///
/// Same `scenarioTs` + same `dir` replaces only that model entry; other runs,
/// other models and optional sync metadata are preserved. Runs are sorted
/// newest `scenarioTs` first, models deterministically by `dir`/`model`.
pub fn merge_index(index: &mut IndexV2, entry: IndexRunV2) {
    if let Some(existing) = index
        .runs
        .iter_mut()
        .find(|run| run.scenario_ts == entry.scenario_ts)
    {
        if entry.scenario.is_some() {
            existing.scenario = entry.scenario;
        }
        if entry.task_prompt.is_some() {
            existing.task_prompt = entry.task_prompt;
        }
        if entry.prompt_sha256.is_some() {
            existing.prompt_sha256 = entry.prompt_sha256;
        }
        for model in entry.models {
            match existing
                .models
                .iter_mut()
                .find(|old| same_model(old, &model))
            {
                Some(old) => {
                    let mut replacement = model;
                    // `judgeScore` is written by the judge, not by a new
                    // result upload; an upload must not erase it.
                    if replacement.judge_score.is_none() {
                        replacement.judge_score = old.judge_score;
                    }
                    *old = replacement;
                }
                None => existing.models.push(model),
            }
        }
    } else {
        index.runs.push(entry);
    }

    index
        .runs
        .sort_by(|a, b| run_sort_key(&b.scenario_ts).cmp(run_sort_key(&a.scenario_ts)));
    for run in &mut index.runs {
        run.models.sort_by(|a, b| {
            a.dir
                .as_deref()
                .unwrap_or(&a.model)
                .cmp(b.dir.as_deref().unwrap_or(&b.model))
                .then_with(|| a.model.cmp(&b.model))
                .then_with(|| a.model_id.cmp(&b.model_id))
        });
    }
}

/// Sort key for run ids: the trailing fixed-width timestamp, so scenarios with
/// different names still sort chronologically. Invalid ids fall back to the
/// whole string (reindex skips them anyway).
fn run_sort_key(run_id: &str) -> &str {
    run_id
        .rsplit_once('_')
        .map(|(_, timestamp)| timestamp)
        .unwrap_or(run_id)
}

fn same_model(a: &IndexModelV2, b: &IndexModelV2) -> bool {
    match (a.dir.as_deref(), b.dir.as_deref()) {
        (Some(left), Some(right)) => left == right,
        _ => {
            a.model == b.model
                && (a.model_id == b.model_id
                    || a.slug
                        .as_deref()
                        .zip(b.slug.as_deref())
                        .is_some_and(|(left, right)| left == right))
        }
    }
}

/// Aggregate public results per model into `arena/stats.json`.
///
/// Unknown costs stay `null`: if any run for a model has no price, the total
/// and derived averages are withheld rather than summing a known subset.
///
/// TPS is **model throughput**, not total wall time: completion tokens over
/// `phases.agentMs` (the agent loop, including its own tool waits), excluding
/// install/build/screenshot. Runs with zero completion tokens or zero agent
/// time contribute no TPS sample. Cache-hit averages include only runs that
/// report a rate.
///
/// Cost rows are keyed by `modelId` (display name in `model`), matching the TPS
/// keying. Public results do not carry a provider id, so providers sharing the
/// same model id are intentionally aggregated; different model ids are never
/// merged even when their display names match.
pub fn stats_from_results(results: &[ResultV2], generated_at: &str) -> ArenaStatsV2 {
    let mut cost: BTreeMap<String, CostAccumulator> = BTreeMap::new();
    let mut tps: BTreeMap<String, TpsAccumulator> = BTreeMap::new();

    for result in results {
        let cost_acc = cost
            .entry(result.model_id.clone())
            .or_insert_with(|| CostAccumulator {
                model: result.model.clone(),
                ..CostAccumulator::default()
            });
        cost_acc.runs = cost_acc.runs.saturating_add(1);
        cost_acc.successes = cost_acc
            .successes
            .saturating_add(if result.success { 1 } else { 0 });
        cost_acc.total_tokens = cost_acc
            .total_tokens
            .saturating_add(result.token_usage.total);
        match result.cost_usd {
            Some(value) if value.is_finite() && value >= 0.0 => {
                cost_acc.cost_sum += value;
            }
            _ => cost_acc.cost_unknown = true,
        }

        let tps_acc = tps
            .entry(result.model_id.clone())
            .or_insert_with(|| TpsAccumulator {
                name: Some(result.model.clone()),
                ..TpsAccumulator::default()
            });
        tps_acc.run_count = tps_acc.run_count.saturating_add(1);
        let agent_ms = result.phases.agent_ms;
        if agent_ms > 0 && result.token_usage.completion > 0 {
            let value = result.token_usage.completion as f64 / (agent_ms as f64 / 1000.0);
            if value.is_finite() && value >= 0.0 {
                tps_acc.tps_sum += value;
                tps_acc.tps_count = tps_acc.tps_count.saturating_add(1);
                tps_acc.max_tps = Some(tps_acc.max_tps.map_or(value, |max| max.max(value)));
            }
        }
        if let Some(rate) = result.token_usage.cache_hit_rate {
            if rate.is_finite() && (0.0..=1.0).contains(&rate) {
                tps_acc.cache_sum += rate;
                tps_acc.cache_count = tps_acc.cache_count.saturating_add(1);
            }
        }
    }

    let cost = cost
        .into_values()
        .map(|acc| {
            let total_cost = (!acc.cost_unknown).then(|| round(acc.cost_sum, 6));
            ArenaCostEntry {
                model: acc.model,
                runs: acc.runs,
                successes: acc.successes,
                success_rate: if acc.runs == 0 {
                    0.0
                } else {
                    round(acc.successes as f64 / acc.runs as f64, 4)
                },
                total_cost,
                cost_per_success: if acc.successes == 0 {
                    None
                } else {
                    total_cost.map(|value| round(value / acc.successes as f64, 6))
                },
                avg_cost_per_run: total_cost.map(|value| round(value / acc.runs.max(1) as f64, 6)),
                total_tokens: acc.total_tokens,
            }
        })
        .collect();

    let tps = tps
        .into_iter()
        .map(|(model_id, acc)| ArenaTpsEntry {
            model_id,
            name: acc.name,
            provider_id: None,
            avg_tps: (acc.tps_count > 0).then(|| round(acc.tps_sum / acc.tps_count as f64, 4)),
            max_tps: acc.max_tps.map(|value| round(value, 4)),
            avg_cache_hit_rate: (acc.cache_count > 0)
                .then(|| round(acc.cache_sum / acc.cache_count as f64, 4)),
            run_count: acc.run_count,
        })
        .collect();

    ArenaStatsV2 {
        generated_at: generated_at.to_string(),
        cost,
        tps,
        observability: None,
    }
}

#[derive(Default)]
struct CostAccumulator {
    model: String,
    runs: u64,
    successes: u64,
    total_tokens: u64,
    cost_sum: f64,
    cost_unknown: bool,
}

#[derive(Default)]
struct TpsAccumulator {
    name: Option<String>,
    run_count: u64,
    tps_sum: f64,
    tps_count: u64,
    max_tps: Option<f64>,
    cache_sum: f64,
    cache_count: u64,
}

struct ReadIndex {
    index: IndexV2,
    /// True when the object was missing or invalid. Callers must rebuild from
    /// durable results instead of merging into an empty index (which would
    /// erase prior history).
    recovered: bool,
}

async fn read_index(store: &dyn ArenaStore) -> Result<ReadIndex, PublishError> {
    match store.get(INDEX_KEY).await? {
        Some(bytes) => match serde_json::from_slice::<IndexV2>(&bytes) {
            Ok(index) => Ok(ReadIndex {
                index,
                recovered: false,
            }),
            Err(error) => {
                tracing::warn!(
                    %error,
                    "arena/index.json is invalid; rebuilding it from public results instead of fabricating history"
                );
                Ok(ReadIndex {
                    index: IndexV2::default(),
                    recovered: true,
                })
            }
        },
        None => Ok(ReadIndex {
            index: IndexV2::default(),
            recovered: true,
        }),
    }
}

async fn put_json<T: Serialize>(
    store: &dyn ArenaStore,
    key: &str,
    value: &T,
) -> Result<(), PublishError> {
    validate_key(key)?;
    let text = pretty_json(value)?;
    store
        .put(key, text.into_bytes(), Some("application/json"))
        .await?;
    Ok(())
}

fn pretty_json<T: Serialize>(value: &T) -> Result<String, PublishError> {
    let mut text = serde_json::to_string_pretty(value)?;
    text.push('\n');
    Ok(text)
}

fn read_required(path: &Path) -> Result<Vec<u8>, PublishError> {
    let metadata = std::fs::symlink_metadata(path).map_err(|source| {
        if source.kind() == std::io::ErrorKind::NotFound {
            PublishError::InvalidExport(format!("missing artifact {}", path.display()))
        } else {
            PublishError::Io {
                path: path.to_path_buf(),
                source,
            }
        }
    })?;
    if metadata.file_type().is_symlink() || !metadata.is_file() {
        return Err(PublishError::InvalidExport(format!(
            "artifact {} is not a regular file",
            path.display()
        )));
    }
    std::fs::read(path).map_err(|source| PublishError::Io {
        path: path.to_path_buf(),
        source,
    })
}

fn validate_run_id(run_id: &str) -> Result<(), PublishError> {
    if scenario_ts_from_run_id(run_id).is_none() {
        return Err(PublishError::InvalidExport(format!(
            "export run id {run_id:?} is not <scenario>_<timestamp>"
        )));
    }
    Ok(())
}

fn validate_run_dir(dir: &str) -> Result<(), PublishError> {
    let invalid = dir.is_empty()
        || dir.starts_with('/')
        || dir.contains('\\')
        || dir.chars().any(char::is_control)
        || dir
            .split('/')
            .any(|part| part.is_empty() || part == "." || part == "..");
    if invalid {
        return Err(PublishError::InvalidExport(format!(
            "run dir {dir:?} is not a safe provider/model path"
        )));
    }
    Ok(())
}

/// Normalize private markers out of free-form public error text.
///
/// A tool may legitimately report `cannot open /work/foo` or mention a
/// `statistics.json` path it failed to read. Those strings carry no source or
/// secret, but the blanket marker guard would otherwise reject the whole
/// result. Structured fields (model, scenario, run id) are never scrubbed;
/// [`guard_public_result`] still rejects a marker anywhere after this pass.
pub fn scrub_public_result(result: &mut ResultV2) {
    for message in result.errors.iter_mut() {
        *message = scrub_public_message(message);
    }
    for stat in &mut result.tool_stats {
        for sample in &mut stat.errors {
            sample.message = scrub_public_message(&sample.message);
        }
    }
}

fn scrub_public_message(message: &str) -> String {
    let mut scrubbed = message.to_string();
    for marker in FORBIDDEN_RESULT_SUBSTRINGS {
        if scrubbed.contains(marker) {
            scrubbed = scrubbed.replace(marker, "[private]");
        }
    }
    scrubbed
}

/// True when a serialized result contains no private marker. Callers that
/// read historical objects should scrub first, then check; publication
/// applies both steps before every upload.
pub fn result_is_publicly_safe(result: &ResultV2) -> bool {
    let Ok(text) = serde_json::to_string(result) else {
        return false;
    };
    !FORBIDDEN_RESULT_SUBSTRINGS
        .iter()
        .any(|marker| text.contains(marker))
}

fn guard_public_result(text: &str) -> Result<(), PublishError> {
    for marker in FORBIDDEN_RESULT_SUBSTRINGS {
        if text.contains(marker) {
            return Err(PublishError::UnsafeResult(format!(
                "result contains private marker {marker:?}"
            )));
        }
    }
    Ok(())
}
