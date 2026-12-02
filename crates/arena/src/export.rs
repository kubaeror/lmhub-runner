//! Worker export packaging: source archive, manifest, private/public trees.
//!
//! Layout (all paths relative to `<work>/artifacts/export`):
//!
//! ```text
//! private/source.tar.gz
//! private/artifact-manifest.json
//! private/statistics.json        (byte-for-byte copy)
//! private/events.jsonl           (byte-for-byte copy)
//! private/conversation.json
//! private/build.log
//! private/install.log
//! private/dependency-check.json
//! private/preview-error.txt      (only when preview packaging failed)
//! public/result.json
//! public/preview-desktop.png     (only when the preview is available)
//! public/preview-mobile.png
//! preview/preview.tar.gz         (written by preview.rs)
//! preview/preview.json           (marker; always written last)
//! ```
//!
//! Safety invariants:
//! - the source tar contains only regular, safe, relative workspace files;
//!   excluded build/dependency trees are never silently shrunk into the tar;
//! - going over the source cap fails with [`ExportError::SourceTooLarge`]
//!   instead of dropping files;
//! - every text artifact is secret-scanned before any public file is written;
//! - public output is derived from [`crate::metrics::map_result`] and never
//!   contains source, logs or the conversation.

use crate::metrics::{map_result, MetricsError, ResultContext};
use crate::secrets::{scan_source_tar, scan_text_artifact, SecretScanError};
use crate::types::{
    PreviewManifest, ResultV2, RunSpecFile, PREVIEW_SCHEMA_VERSION, RESULT_SCHEMA_VERSION,
};
use lmhub_agent::RunOutcome;
use lmhub_core::stats::StatisticsDocument;
use lmhub_core::{now_ts, ModelInfo, Role, RunEvent};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, HashSet};
use std::io::{Read, Seek, SeekFrom};
use std::path::{Component, Path, PathBuf};

/// Default maximum uncompressed source size (task definitions may lower it).
pub const DEFAULT_SOURCE_MAX_BYTES: u64 = 100 * 1024 * 1024;
/// Default maximum preview bundle size.
pub const DEFAULT_PREVIEW_MAX_BYTES: u64 = 200 * 1024 * 1024;
/// Cap for `build.log` / `install.log`; alias of the producer's constant so
/// the exporter and API cannot drift.
pub const DEFAULT_LOG_MAX_BYTES: u64 = crate::build::LOG_MAX_BYTES;
/// Cap for the private `preview-error.txt` diagnostic.
pub const PREVIEW_ERROR_MAX_BYTES: u64 = 64 * 1024;

const EXCLUDED_DIRS: &[&str] = &[
    "node_modules",
    ".next",
    "out",
    "dist",
    ".git",
    ".turbo",
    ".pnpm-store",
    // Sandbox HOME/TMPDIR fallbacks: commands may leave capture/output files
    // there, and they are not task source.
    ".home",
    ".tmp",
];

/// Linux core dumps (`core`, `core.<pid>`) are crash debris, not source.
///
/// A build abort under `RLIMIT_AS` can leave a multi-hundred-MiB core file in
/// the workspace; archiving it makes a failed build lose its terminal
/// artifacts to `source_too_large`. Only the numeric-pid form is skipped so a
/// legitimate `core.ts`/`core.md` file is still exported.
fn is_core_dump_name(name: &str) -> bool {
    name == "core"
        || name
            .strip_prefix("core.")
            .is_some_and(|suffix| !suffix.is_empty() && suffix.chars().all(|c| c.is_ascii_digit()))
}

/// One source file recorded in `artifact-manifest.json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ManifestEntry {
    pub path: String,
    pub size: u64,
    pub sha256: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub produced_by_tool: Option<String>,
}

/// Display `ArtifactManifestSchema` document.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ArtifactManifest {
    pub run_id: String,
    pub model: String,
    pub generated_at: String,
    pub entries: Vec<ManifestEntry>,
}

/// Result of writing the source archive.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SourceArchive {
    pub entries: Vec<ManifestEntry>,
    pub total_bytes: u64,
}

/// Display `ConversationFileSchema` tool call.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ConversationToolCall {
    pub id: String,
    pub name: String,
    pub arguments: serde_json::Value,
}

/// Display `ConversationFileSchema` entry. `type` is the tagged entry kind.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ConversationEntry {
    pub timestamp: String,
    #[serde(rename = "type")]
    pub entry_type: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub turn: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub role: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub content: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool_calls: Option<Vec<ConversationToolCall>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool_call_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool_name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool_result: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub is_error: Option<bool>,
}

/// Display `ConversationFileSchema` document.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ConversationFile {
    pub model: String,
    pub scenario: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub run_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub started_at: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ended_at: Option<String>,
    pub entries: Vec<ConversationEntry>,
}

/// Everything the exporter needs from the worker/agent run.
pub struct ExportRequest<'a> {
    pub work_root: &'a Path,
    pub workspace: &'a Path,
    pub agent_run_dir: &'a Path,
    pub outcome: &'a RunOutcome,
    pub spec: &'a RunSpecFile,
    pub model: &'a ModelInfo,
    /// Offline install/build result (terminal even when it failed).
    pub build: &'a crate::build::BuildArtifacts,
    /// Static preview + screenshots; `preview.json` is written from its
    /// manifest after the tar and public result.
    pub preview: &'a crate::preview::PreviewArtifacts,
    /// Pipeline start (agent start) and end (screenshot/build end), RFC3339
    /// UTC millis. `finished_at` is derived from the phase measurements so
    /// `startedAt + durationMs == finishedAt` holds exactly.
    pub started_at: &'a str,
    pub finished_at: &'a str,
    pub queue_ms: u64,
    pub screenshot_ms: u64,
}

/// Paths and documents written by one successful export.
#[derive(Debug, Clone)]
pub struct ExportReport {
    pub private_dir: PathBuf,
    pub public_dir: PathBuf,
    pub preview_dir: PathBuf,
    pub manifest: ArtifactManifest,
    pub result: ResultV2,
}

/// An export tree read back from disk without re-running the worker.
#[derive(Debug, Clone)]
pub struct LoadedExport {
    pub report: ExportReport,
    /// `None` when `preview.json` is absent: the preview is unavailable, not
    /// fabricated. A present marker must be a valid document with a matching
    /// run id and an existing `preview.tar.gz`.
    pub preview_manifest: Option<PreviewManifest>,
}

/// Maximum size of a single JSON document read back from a worker export.
///
/// Artifact documents are small (the source archive is separate); the cap keeps
/// a corrupt/malicious downloaded file from being read into memory unbounded.
pub const MAX_LOADED_JSON_BYTES: u64 = 64 * 1024 * 1024;

impl ExportReport {
    /// Read an already-downloaded worker export and validate its documents.
    ///
    /// This is the document-only form; [`LoadedExport::load_from_dir`] also
    /// returns the optional preview manifest in one pass.
    pub fn load_from_dir(
        private_dir: &Path,
        public_dir: &Path,
        preview_dir: &Path,
    ) -> Result<ExportReport, ExportError> {
        Ok(LoadedExport::load_from_dir(private_dir, public_dir, preview_dir)?.report)
    }
}

impl LoadedExport {
    /// Read an already-downloaded worker export and validate its documents.
    ///
    /// The dispatcher uses this after Docker has copied the export tree to the
    /// backend. It never runs the worker again and never fills a missing
    /// `artifact-manifest.json`/`result.json` with a synthesized document: a
    /// missing, unsafe or corrupt file fails closed.
    pub fn load_from_dir(
        private_dir: &Path,
        public_dir: &Path,
        preview_dir: &Path,
    ) -> Result<LoadedExport, ExportError> {
        let manifest: ArtifactManifest = read_export_json(
            &private_dir.join("artifact-manifest.json"),
            "artifact manifest",
        )?;
        let result: ResultV2 = read_export_json(&public_dir.join("result.json"), "result")?;

        if result.schema_version != RESULT_SCHEMA_VERSION {
            return Err(ExportError::InvalidDocument {
                document: "result",
                detail: format!(
                    "unsupported schemaVersion {} (expected {RESULT_SCHEMA_VERSION})",
                    result.schema_version
                ),
            });
        }
        if result.run_id.is_empty() {
            return Err(ExportError::InvalidDocument {
                document: "result",
                detail: "runId is empty".into(),
            });
        }
        if crate::types::scenario_ts_from_run_id(&result.run_id).is_none() {
            return Err(ExportError::InvalidDocument {
                document: "result",
                detail: format!("runId {:?} is not <scenario>_<timestamp>", result.run_id),
            });
        }
        if manifest.run_id != result.run_id {
            return Err(ExportError::InvalidDocument {
                document: "artifact manifest",
                detail: format!(
                    "runId {:?} does not match result runId {:?}",
                    manifest.run_id, result.run_id
                ),
            });
        }
        if manifest.model != result.model_id {
            return Err(ExportError::InvalidDocument {
                document: "artifact manifest",
                detail: format!(
                    "model {:?} does not match result modelId {:?}",
                    manifest.model, result.model_id
                ),
            });
        }
        for entry in &manifest.entries {
            validate_manifest_entry(entry)?;
        }

        let preview_manifest = load_preview_manifest(preview_dir, &result.run_id)?;
        Ok(LoadedExport {
            report: ExportReport {
                private_dir: private_dir.to_path_buf(),
                public_dir: public_dir.to_path_buf(),
                preview_dir: preview_dir.to_path_buf(),
                manifest,
                result,
            },
            preview_manifest,
        })
    }
}

/// Read `preview/preview.json` when present.
///
/// The marker is written last by the worker, so its presence means the tar and
/// screenshots should already be durable. We still check that the tar exists;
/// upload-time validation re-checks entries, size and secrets.
fn load_preview_manifest(
    preview_dir: &Path,
    result_run_id: &str,
) -> Result<Option<PreviewManifest>, ExportError> {
    let marker = preview_dir.join("preview.json");
    if !path_exists_nofollow(&marker)? {
        return Ok(None);
    }
    let manifest: PreviewManifest = read_export_json(&marker, "preview manifest")?;
    if manifest.schema_version != PREVIEW_SCHEMA_VERSION {
        return Err(ExportError::InvalidDocument {
            document: "preview manifest",
            detail: format!(
                "unsupported schemaVersion {} (expected {PREVIEW_SCHEMA_VERSION})",
                manifest.schema_version
            ),
        });
    }
    if manifest.run_id != result_run_id {
        return Err(ExportError::InvalidDocument {
            document: "preview manifest",
            detail: format!(
                "runId {:?} does not match result runId {:?}",
                manifest.run_id, result_run_id
            ),
        });
    }
    let tar_path = preview_dir.join("preview.tar.gz");
    let metadata = std::fs::symlink_metadata(&tar_path).map_err(|source| {
        if source.kind() == std::io::ErrorKind::NotFound {
            ExportError::MissingArtifact(tar_path.display().to_string())
        } else {
            ExportError::Io {
                path: tar_path.clone(),
                source,
            }
        }
    })?;
    if metadata.file_type().is_symlink() || !metadata.is_file() {
        return Err(ExportError::UnsafeExportPath(
            tar_path.display().to_string(),
        ));
    }
    if manifest.size_bytes != 0 && metadata.len() != manifest.size_bytes {
        return Err(ExportError::InvalidDocument {
            document: "preview manifest",
            detail: format!(
                "sizeBytes {} does not match preview.tar.gz size {}",
                manifest.size_bytes,
                metadata.len()
            ),
        });
    }
    let actual_sha256 = sha256_file_hex(&tar_path)?;
    if !actual_sha256.eq_ignore_ascii_case(&manifest.preview_sha256) {
        return Err(ExportError::InvalidDocument {
            document: "preview manifest",
            detail: "previewSha256 does not match preview.tar.gz".into(),
        });
    }
    Ok(Some(manifest))
}

/// Stream a file through SHA-256 without loading the whole archive into memory.
fn sha256_file_hex(path: &Path) -> Result<String, ExportError> {
    let mut file = std::fs::File::open(path).map_err(|source| ExportError::Io {
        path: path.to_path_buf(),
        source,
    })?;
    let mut hasher = Sha256::new();
    let mut buffer = [0u8; 64 * 1024];
    loop {
        let read = file.read(&mut buffer).map_err(|source| ExportError::Io {
            path: path.to_path_buf(),
            source,
        })?;
        if read == 0 {
            break;
        }
        hasher.update(&buffer[..read]);
    }
    Ok(hex::encode(hasher.finalize()))
}

/// Validate a manifest entry path and hash shape.
///
/// Entry hashes are advisory at load time: the Docker archive downloader already
/// rejects unsafe/oversized trees, `source.tar.gz` is re-scanned before publish,
/// and re-reading every source file here would duplicate that work. The preview
/// archive hash is verified because it is the public artifact marker.
fn validate_manifest_entry(entry: &ManifestEntry) -> Result<(), ExportError> {
    let path = Path::new(&entry.path);
    let mut parts = 0usize;
    for component in path.components() {
        match component {
            Component::Normal(part) => {
                let part = part
                    .to_str()
                    .ok_or_else(|| ExportError::UnsafeExportPath(entry.path.clone()))?;
                if part.is_empty() || part.chars().any(char::is_control) || part.contains('\\') {
                    return Err(ExportError::UnsafeExportPath(entry.path.clone()));
                }
                parts += 1;
            }
            Component::CurDir => {}
            _ => return Err(ExportError::UnsafeExportPath(entry.path.clone())),
        }
    }
    if parts == 0 {
        return Err(ExportError::UnsafeExportPath(entry.path.clone()));
    }
    if entry.sha256.len() != 64 || !entry.sha256.chars().all(|c| c.is_ascii_hexdigit()) {
        return Err(ExportError::InvalidDocument {
            document: "artifact manifest",
            detail: format!("entry {:?} has an invalid sha256", entry.path),
        });
    }
    Ok(())
}

fn path_exists_nofollow(path: &Path) -> Result<bool, ExportError> {
    match std::fs::symlink_metadata(path) {
        Ok(metadata) => {
            if metadata.file_type().is_symlink() || !metadata.is_file() {
                return Err(ExportError::UnsafeExportPath(path.display().to_string()));
            }
            Ok(true)
        }
        Err(source) if source.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(source) => Err(ExportError::Io {
            path: path.to_path_buf(),
            source,
        }),
    }
}

fn read_export_json<T: serde::de::DeserializeOwned>(
    path: &Path,
    document: &'static str,
) -> Result<T, ExportError> {
    let metadata = std::fs::symlink_metadata(path).map_err(|source| {
        if source.kind() == std::io::ErrorKind::NotFound {
            ExportError::MissingArtifact(path.display().to_string())
        } else {
            ExportError::Io {
                path: path.to_path_buf(),
                source,
            }
        }
    })?;
    if metadata.file_type().is_symlink() || !metadata.is_file() {
        return Err(ExportError::UnsafeExportPath(path.display().to_string()));
    }
    let file = std::fs::File::open(path).map_err(|source| ExportError::Io {
        path: path.to_path_buf(),
        source,
    })?;
    let mut bytes = Vec::new();
    file.take(MAX_LOADED_JSON_BYTES.saturating_add(1))
        .read_to_end(&mut bytes)
        .map_err(|source| ExportError::Io {
            path: path.to_path_buf(),
            source,
        })?;
    if bytes.len() as u64 > MAX_LOADED_JSON_BYTES {
        return Err(ExportError::InvalidDocument {
            document,
            detail: format!("document exceeds {MAX_LOADED_JSON_BYTES} bytes"),
        });
    }
    serde_json::from_slice(&bytes)
        .map_err(|error| ExportError::Json(format!("{document}: {error}")))
}

#[derive(Debug, thiserror::Error)]
pub enum ExportError {
    #[error(
        "source_too_large: source is {total_bytes} bytes, exceeding the {max_bytes}-byte limit"
    )]
    SourceTooLarge { total_bytes: u64, max_bytes: u64 },
    #[error("unsafe source path {0:?}")]
    UnsafePath(String),
    #[error("preview rejected: {0}")]
    Preview(#[from] PreviewError),
    #[error("secret scan failed: {0}")]
    SecretDetected(String),
    #[error("missing agent artifact {0}")]
    MissingArtifact(String),
    #[error("unsafe export path {0:?}")]
    UnsafeExportPath(String),
    #[error("invalid {document}: {detail}")]
    InvalidDocument {
        document: &'static str,
        detail: String,
    },
    #[error("invalid statistics.json: {0}")]
    InvalidStatistics(String),
    #[error("invalid events.jsonl: {0}")]
    InvalidEvents(String),
    #[error("statistics mapping failed: {0}")]
    Metrics(#[from] MetricsError),
    #[error("cannot read or write {path}: {source}")]
    Io {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("tar/gzip error: {0}")]
    Tar(String),
    #[error("json error: {0}")]
    Json(String),
}

impl From<SecretScanError> for ExportError {
    fn from(error: SecretScanError) -> Self {
        match error {
            SecretScanError::Detected { location, kind } => {
                Self::SecretDetected(format!("{kind} detected in {location}"))
            }
            SecretScanError::Io { path, detail } => Self::Io {
                path,
                source: std::io::Error::other(detail),
            },
        }
    }
}

/// Preview validation failure. Paths in messages are archive names, not
/// secret values.
#[derive(Debug, Clone, thiserror::Error, PartialEq, Eq)]
pub enum PreviewError {
    #[error("unsafe path {0:?}")]
    UnsafePath(String),
    #[error("source map {0:?} is not allowed in a preview")]
    SourceMap(String),
    #[error("unbuilt source file {0:?} is not allowed in a preview")]
    SourceFile(String),
    #[error("env file {0:?} is not allowed in a preview")]
    EnvFile(String),
    #[error("node_modules entry {0:?} is not allowed in a preview")]
    NodeModules(String),
    #[error("server code {0:?} is not allowed in a preview")]
    ServerCode(String),
    #[error("unsupported preview file {0:?} (not compiled static output)")]
    UnsupportedFile(String),
    #[error("symlink/special entry {0:?} is not allowed in a preview")]
    SpecialEntry(String),
    #[error("preview exceeds {max_bytes} bytes (at least {total_bytes})")]
    TooLarge { total_bytes: u64, max_bytes: u64 },
    #[error("preview archive is invalid: {0}")]
    Invalid(String),
    #[error("preview archive cannot be read: {0}")]
    Io(String),
}

/// Validated preview content summary.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PreviewValidation {
    pub entries: Vec<String>,
    pub total_bytes: u64,
}

/// Map the agent conversation to the display conversation document.
///
/// Order follows the run: system first, then each user/assistant/tool message.
/// An assistant turn with tool calls emits an `assistant` entry followed by a
/// `tool_call` entry; each tool message becomes a `tool_result` entry.
pub fn conversation_file(
    outcome: &RunOutcome,
    export_run_id: &str,
    model: &str,
    scenario: &str,
) -> ConversationFile {
    let started_at = outcome.stats.started_at.clone();
    let ended_at = outcome
        .stats
        .finished_at
        .clone()
        .unwrap_or_else(|| started_at.clone());
    let mut entries = Vec::with_capacity(outcome.conversation.len() + 1);
    entries.push(ConversationEntry {
        timestamp: started_at.clone(),
        entry_type: "system".into(),
        turn: Some(0),
        role: Some("system".into()),
        content: Some(outcome.system_prompt.clone()),
        tool_calls: None,
        tool_call_id: None,
        tool_name: None,
        tool_result: None,
        is_error: None,
    });

    let mut turn = 0u32;
    for message in &outcome.conversation {
        let timestamp = started_at.clone();
        match message.role {
            Role::System => entries.push(ConversationEntry {
                timestamp,
                entry_type: "system".into(),
                turn: Some(turn),
                role: Some("system".into()),
                content: Some(message.content.clone()),
                tool_calls: None,
                tool_call_id: None,
                tool_name: None,
                tool_result: None,
                is_error: None,
            }),
            Role::User => entries.push(ConversationEntry {
                timestamp,
                entry_type: "user".into(),
                turn: Some(turn),
                role: Some("user".into()),
                content: Some(message.content.clone()),
                tool_calls: None,
                tool_call_id: None,
                tool_name: None,
                tool_result: None,
                is_error: None,
            }),
            Role::Assistant => {
                turn = turn.saturating_add(1);
                entries.push(ConversationEntry {
                    timestamp: timestamp.clone(),
                    entry_type: "assistant".into(),
                    turn: Some(turn),
                    role: Some("assistant".into()),
                    content: Some(message.content.clone()),
                    tool_calls: None,
                    tool_call_id: None,
                    tool_name: None,
                    tool_result: None,
                    is_error: None,
                });
                if !message.tool_calls.is_empty() {
                    let calls: Vec<ConversationToolCall> = message
                        .tool_calls
                        .iter()
                        .map(|call| ConversationToolCall {
                            id: call.id.clone(),
                            name: call.name.clone(),
                            arguments: object_arguments(&call.arguments),
                        })
                        .collect();
                    let first = calls.first();
                    entries.push(ConversationEntry {
                        timestamp: timestamp.clone(),
                        entry_type: "tool_call".into(),
                        turn: Some(turn),
                        role: None,
                        content: None,
                        tool_call_id: first.map(|c| c.id.clone()),
                        tool_name: first.map(|c| c.name.clone()),
                        tool_calls: Some(calls),
                        tool_result: None,
                        is_error: None,
                    });
                }
            }
            Role::Tool => entries.push(ConversationEntry {
                timestamp,
                entry_type: "tool_result".into(),
                turn: Some(turn),
                role: None,
                content: None,
                tool_calls: None,
                tool_call_id: message.tool_call_id.clone(),
                tool_name: message.tool_name.clone(),
                tool_result: Some(message.content.clone()),
                is_error: Some(message.is_error),
            }),
        }
    }

    ConversationFile {
        model: model.to_string(),
        scenario: scenario.to_string(),
        run_id: Some(export_run_id.to_string()),
        started_at: Some(started_at),
        ended_at: Some(ended_at),
        entries,
    }
}

/// Display expects `arguments` to be a JSON object. Keep non-object payloads
/// wrapped rather than dropping them from the private conversation.
fn object_arguments(arguments: &serde_json::Value) -> serde_json::Value {
    if arguments.is_object() {
        arguments.clone()
    } else {
        serde_json::json!({ "value": arguments.clone() })
    }
}

/// Write the source archive and return the manifest entries for it.
///
/// Files are sorted by relative path. The workspace root itself is not
/// included (tar root = workspace contents).
pub fn write_source_archive(
    workspace: &Path,
    destination: &Path,
    max_bytes: u64,
) -> Result<SourceArchive, ExportError> {
    let files = collect_source_files(workspace)?;
    let total: u64 = files.iter().map(|f| f.size).sum();
    if total > max_bytes {
        return Err(ExportError::SourceTooLarge {
            total_bytes: total,
            max_bytes,
        });
    }
    if let Some(parent) = destination.parent() {
        create_private_dir(parent)?;
    }

    let result = write_source_archive_inner(&files, destination, max_bytes);
    if result.is_err() {
        let _ = std::fs::remove_file(destination);
    }
    result
}

fn write_source_archive_inner(
    files: &[PlannedSourceFile],
    destination: &Path,
    max_bytes: u64,
) -> Result<SourceArchive, ExportError> {
    let file = std::fs::File::create(destination).map_err(|source| ExportError::Io {
        path: destination.to_path_buf(),
        source,
    })?;
    let encoder = flate2::write::GzEncoder::new(file, flate2::Compression::default());
    let mut builder = tar::Builder::new(encoder);
    let mut entries = Vec::with_capacity(files.len());
    let mut written_total = 0u64;

    for planned in files {
        let Some(data) = read_source_file_nofollow(&planned.absolute)? else {
            // The path changed to a symlink/non-regular file between
            // enumeration and read: skip it rather than follow it.
            continue;
        };
        written_total = written_total.saturating_add(data.len() as u64);
        if written_total > max_bytes {
            return Err(ExportError::SourceTooLarge {
                total_bytes: written_total,
                max_bytes,
            });
        }
        let sha256 = hex::encode(Sha256::digest(&data));
        let mut header = tar::Header::new_gnu();
        header
            .set_path(&planned.relative)
            .map_err(|e| ExportError::Tar(e.to_string()))?;
        header.set_size(data.len() as u64);
        header.set_mode(0o644);
        header.set_uid(0);
        header.set_gid(0);
        header.set_mtime(0);
        header.set_cksum();
        builder
            .append(&header, data.as_slice())
            .map_err(|e| ExportError::Tar(e.to_string()))?;
        entries.push(ManifestEntry {
            path: planned.relative.clone(),
            size: data.len() as u64,
            sha256,
            produced_by_tool: None,
        });
    }

    let encoder = builder
        .into_inner()
        .map_err(|e| ExportError::Tar(e.to_string()))?;
    let file = encoder
        .finish()
        .map_err(|e| ExportError::Tar(e.to_string()))?;
    file.sync_all().map_err(|source| ExportError::Io {
        path: destination.to_path_buf(),
        source,
    })?;

    Ok(SourceArchive {
        entries,
        total_bytes: written_total,
    })
}

#[derive(Debug, Clone)]
struct PlannedSourceFile {
    absolute: PathBuf,
    relative: String,
    size: u64,
}

/// Open a source file without following symlinks, then fstat it before
/// reading. A path that becomes a symlink/FIFO/socket between enumeration and
/// read is skipped safely instead of leaking its target or blocking.
fn read_source_file_nofollow(path: &Path) -> Result<Option<Vec<u8>>, ExportError> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        let file = match std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(path)
        {
            Ok(file) => file,
            Err(source)
                if matches!(
                    source.raw_os_error(),
                    Some(libc::ELOOP) | Some(libc::ENOTDIR) | Some(libc::ENXIO)
                ) =>
            {
                tracing::warn!(
                    path = %path.display(),
                    "source path changed to a symlink/special file during export; skipping"
                );
                return Ok(None);
            }
            Err(source) => {
                return Err(ExportError::Io {
                    path: path.to_path_buf(),
                    source,
                })
            }
        };
        let metadata = file.metadata().map_err(|source| ExportError::Io {
            path: path.to_path_buf(),
            source,
        })?;
        if !metadata.is_file() {
            tracing::warn!(
                path = %path.display(),
                "source path changed to a non-regular file during export; skipping"
            );
            return Ok(None);
        }
        let mut data = Vec::new();
        let mut file = file;
        file.read_to_end(&mut data)
            .map_err(|source| ExportError::Io {
                path: path.to_path_buf(),
                source,
            })?;
        Ok(Some(data))
    }
    #[cfg(not(unix))]
    {
        let metadata = std::fs::symlink_metadata(path).map_err(|source| ExportError::Io {
            path: path.to_path_buf(),
            source,
        })?;
        if !metadata.is_file() {
            return Ok(None);
        }
        let data = std::fs::read(path).map_err(|source| ExportError::Io {
            path: path.to_path_buf(),
            source,
        })?;
        Ok(Some(data))
    }
}

fn collect_source_files(workspace: &Path) -> Result<Vec<PlannedSourceFile>, ExportError> {
    let root = workspace.canonicalize().map_err(|source| ExportError::Io {
        path: workspace.to_path_buf(),
        source,
    })?;
    let mut files = Vec::new();
    let mut stack = vec![(PathBuf::new(), root.clone())];
    while let Some((relative_dir, absolute_dir)) = stack.pop() {
        let read_dir = std::fs::read_dir(&absolute_dir).map_err(|source| ExportError::Io {
            path: absolute_dir.clone(),
            source,
        })?;
        let mut children = Vec::new();
        for entry in read_dir {
            let entry = entry.map_err(|source| ExportError::Io {
                path: absolute_dir.clone(),
                source,
            })?;
            children.push(entry);
        }
        children.sort_by_key(|entry| entry.file_name());
        for entry in children {
            let name = entry.file_name().to_string_lossy().to_string();
            let file_type = entry.file_type().map_err(|source| ExportError::Io {
                path: entry.path(),
                source,
            })?;
            // Symlinks are never followed (and never archived): a workspace
            // link could point at `/work/artifacts` or a host credential.
            if file_type.is_symlink() {
                continue;
            }
            if file_type.is_dir() {
                if EXCLUDED_DIRS.contains(&name.as_str()) || name.starts_with(".env") {
                    continue;
                }
                let relative = relative_dir.join(&name);
                stack.push((relative, entry.path()));
                continue;
            }
            if !file_type.is_file() {
                // Sockets, FIFOs and device nodes are not source.
                continue;
            }
            if is_core_dump_name(&name) {
                tracing::warn!(path = %entry.path().display(), "skipping core dump in source archive");
                continue;
            }
            if name.starts_with(".env") || EXCLUDED_DIRS.contains(&name.as_str()) {
                continue;
            }
            let relative = relative_dir.join(&name);
            let relative = validate_source_path(&relative)?;
            let size = entry
                .metadata()
                .map_err(|source| ExportError::Io {
                    path: entry.path(),
                    source,
                })?
                .len();
            files.push(PlannedSourceFile {
                absolute: entry.path(),
                relative,
                size,
            });
        }
    }
    files.sort_by(|a, b| a.relative.cmp(&b.relative));
    Ok(files)
}

fn validate_source_path(path: &Path) -> Result<String, ExportError> {
    let rendered = render_safe_relative(path)?;
    Ok(rendered)
}

/// Validate a relative path and return its `/`-separated UTF-8 form.
fn render_safe_relative(path: &Path) -> Result<String, ExportError> {
    let mut parts = Vec::new();
    for component in path.components() {
        match component {
            Component::Normal(part) => {
                let part = part
                    .to_str()
                    .ok_or_else(|| ExportError::UnsafePath(path.to_string_lossy().to_string()))?;
                if part.is_empty() || part.chars().any(char::is_control) || part.contains('\\') {
                    return Err(ExportError::UnsafePath(path.to_string_lossy().to_string()));
                }
                parts.push(part.to_string());
            }
            _ => return Err(ExportError::UnsafePath(path.to_string_lossy().to_string())),
        }
    }
    if parts.is_empty() {
        return Err(ExportError::UnsafePath(path.to_string_lossy().to_string()));
    }
    Ok(parts.join("/"))
}

/// Hash the unbuilt source tree with the same exclusions as `source.tar.gz`.
///
/// Used by `preview.json.sourceSha256`: the preview is traceable to the source
/// the agent produced, while build output (`out/`, `.next/`, `node_modules/`)
/// and env files never contribute.
pub fn source_tree_sha256(workspace: &Path) -> Result<String, ExportError> {
    let mut hasher = Sha256::new();
    hasher.update(b"arena-source-tree-v1\0");
    for planned in collect_source_files(workspace)? {
        let Some(data) = read_source_file_nofollow(&planned.absolute)? else {
            continue;
        };
        hasher.update((planned.relative.len() as u64).to_le_bytes());
        hasher.update(planned.relative.as_bytes());
        hasher.update((data.len() as u64).to_le_bytes());
        hasher.update(&data);
    }
    Ok(hex::encode(hasher.finalize()))
}

/// Extensions allowed in a compiled static preview.
///
/// This is an allowlist, not a denylist: a source `.md`, an arbitrary
/// `.txt`, or any unknown extension is rejected. `.js`/`.mjs`/`.cjs` remain
/// allowed for Next.js client chunks and RSC payloads, but
/// [`preview_entry_is_server_code`] runs first so server bundles are never
/// treated as static output. Next.js 16/Turbopack emits RSC payloads as
/// `.txt`; those are allowed only when they are a route's `index.txt`, a
/// `__next.*` internal, or a sibling of the route's `.html` file.
pub const PREVIEW_ALLOWED_EXTENSIONS: &[&str] = &[
    "html",
    "htm",
    "css",
    "js",
    "mjs",
    "cjs",
    "json",
    "png",
    "jpg",
    "jpeg",
    "gif",
    "webp",
    "avif",
    "svg",
    "ico",
    "woff",
    "woff2",
    "ttf",
    "otf",
    "eot",
    "wasm",
    "webmanifest",
];

/// True only for a file that may appear in the display-readable preview.
///
/// `txt` handling is context-sensitive: `robots.txt` is always allowed, while
/// other text payloads must be recognizably Next.js output (see
/// [`preview_entry_error_with_files`]). Callers that only have a single path
/// should prefer that function with the archive/workspace file set.
pub fn preview_entry_is_allowed(relative: &str) -> bool {
    preview_entry_is_allowed_with_files(relative, &HashSet::new())
}

fn preview_entry_is_allowed_with_files(relative: &str, files: &HashSet<String>) -> bool {
    let file_name = relative.rsplit('/').next().unwrap_or(relative);
    let lower = file_name.to_ascii_lowercase();
    if lower == "robots.txt" {
        return true;
    }
    let Some((stem, extension)) = file_name.rsplit_once('.') else {
        return false;
    };
    let extension = extension.to_ascii_lowercase();
    if stem.is_empty() || extension.is_empty() {
        return false;
    }
    if extension == "txt" {
        if lower.starts_with("__next.") {
            return true;
        }
        // Next.js emits a route's RSC payload alongside its HTML file, e.g.
        // `about.html` + `about.txt` or `about/index.html` + `about/index.txt`.
        let sibling = format!("{stem}.html");
        let prefix = relative.strip_suffix(file_name).unwrap_or("");
        let relative_sibling = format!("{prefix}{sibling}");
        return files.contains(&relative_sibling) || files.contains(&format!("{stem}.htm"));
    }
    PREVIEW_ALLOWED_EXTENSIONS.contains(&extension.as_str())
}

/// Server bundles (`.next/server`, middleware, server entry points) are not
/// static output and must never be served as a preview.
pub fn preview_entry_is_server_code(relative: &str) -> bool {
    let lower = relative.to_ascii_lowercase();
    if lower == "middleware.js" || lower == "server.js" {
        return true;
    }
    let mut components = lower.split('/');
    if components.next() == Some("_next") && components.next() == Some("server") {
        return true;
    }
    lower.starts_with("server/") && lower.ends_with(".js")
}

/// Reject a preview file entry with the most specific reason.
///
/// Order matters: source maps and unbuilt source get their dedicated errors,
/// server bundles are rejected before the generic extension allowlist, and
/// only then does an unknown extension become [`PreviewError::UnsupportedFile`].
pub fn preview_entry_error(relative: &str) -> Option<PreviewError> {
    preview_entry_error_with_files(relative, &HashSet::new())
}

/// Context-aware variant used by the tar validator and the workspace walker.
/// `files` contains every file path in the bundle so Next.js `.txt` RSC
/// payloads can be matched to their sibling `.html` route.
pub fn preview_entry_error_with_files(
    relative: &str,
    files: &HashSet<String>,
) -> Option<PreviewError> {
    let file_name = relative.rsplit('/').next().unwrap_or(relative);
    let lower = file_name.to_ascii_lowercase();
    if lower.ends_with(".map") {
        return Some(PreviewError::SourceMap(file_name.to_string()));
    }
    if lower.ends_with(".ts") || lower.ends_with(".tsx") || lower.ends_with(".jsx") {
        return Some(PreviewError::SourceFile(file_name.to_string()));
    }
    if file_name.starts_with(".env") {
        return Some(PreviewError::EnvFile(file_name.to_string()));
    }
    if relative
        .split('/')
        .any(|component| component == "node_modules")
    {
        return Some(PreviewError::NodeModules(file_name.to_string()));
    }
    if preview_entry_is_server_code(relative) {
        return Some(PreviewError::ServerCode(file_name.to_string()));
    }
    if !preview_entry_is_allowed_with_files(relative, files) {
        return Some(PreviewError::UnsupportedFile(file_name.to_string()));
    }
    None
}

/// Validate a preview-relative path and return its `/`-separated form.
pub fn validate_preview_relative(path: &Path) -> Result<String, PreviewError> {
    validate_preview_path(path)
}

/// Validate a preview archive on disk (gzip or plain tar).
pub fn validate_preview_tar(
    path: &Path,
    max_bytes: u64,
) -> Result<PreviewValidation, PreviewError> {
    let mut file = std::fs::File::open(path)
        .map_err(|e| PreviewError::Io(format!("{}: {e}", path.display())))?;
    let mut magic = [0u8; 2];
    let read = file
        .read(&mut magic)
        .map_err(|e| PreviewError::Io(e.to_string()))?;
    file.seek(SeekFrom::Start(0))
        .map_err(|e| PreviewError::Io(e.to_string()))?;
    let reader: Box<dyn Read> = if read == 2 && magic == [0x1f, 0x8b] {
        Box::new(flate2::read::GzDecoder::new(file))
    } else {
        Box::new(file)
    };
    let mut archive = tar::Archive::new(reader);
    let entries = archive
        .entries()
        .map_err(|e| PreviewError::Invalid(e.to_string()))?;
    let mut names = Vec::new();
    let mut file_names = Vec::new();
    let mut total_bytes = 0u64;

    for entry in entries {
        let mut entry = entry.map_err(|e| PreviewError::Invalid(e.to_string()))?;
        let path = entry
            .path()
            .map_err(|e| PreviewError::Invalid(e.to_string()))?
            .to_path_buf();
        let name = validate_preview_path(&path)?;
        let entry_type = entry.header().entry_type();
        if entry_type.is_symlink()
            || entry_type.is_hard_link()
            || !(entry_type.is_file() || entry_type.is_dir())
        {
            return Err(PreviewError::SpecialEntry(name));
        }
        if entry_type.is_dir() {
            // Directories carry no content; the component check still refuses
            // a bundled dependency tree even when it has no file entries.
            if path
                .components()
                .any(|component| component.as_os_str() == "node_modules")
            {
                return Err(PreviewError::NodeModules(name));
            }
            names.push(name);
            continue;
        }
        file_names.push(name.clone());

        let remaining = max_bytes.saturating_sub(total_bytes);
        let mut limited = (&mut entry).take(remaining.saturating_add(1));
        let copied = std::io::copy(&mut limited, &mut std::io::sink())
            .map_err(|e| PreviewError::Io(e.to_string()))?;
        total_bytes = total_bytes.saturating_add(copied);
        if total_bytes > max_bytes {
            return Err(PreviewError::TooLarge {
                total_bytes,
                max_bytes,
            });
        }
        names.push(name);
    }

    names.sort();
    let files: HashSet<String> = names.iter().cloned().collect();
    for name in &file_names {
        if let Some(error) = preview_entry_error_with_files(name, &files) {
            return Err(error);
        }
    }
    Ok(PreviewValidation {
        entries: names,
        total_bytes,
    })
}

fn validate_preview_path(path: &Path) -> Result<String, PreviewError> {
    let mut parts = Vec::new();
    for component in path.components() {
        match component {
            Component::Normal(part) => {
                let part = part
                    .to_str()
                    .ok_or_else(|| PreviewError::UnsafePath(path.to_string_lossy().to_string()))?;
                if part.is_empty() || part.chars().any(char::is_control) || part.contains('\\') {
                    return Err(PreviewError::UnsafePath(path.to_string_lossy().to_string()));
                }
                parts.push(part.to_string());
            }
            Component::CurDir => {}
            _ => return Err(PreviewError::UnsafePath(path.to_string_lossy().to_string())),
        }
    }
    if parts.is_empty() {
        return Err(PreviewError::UnsafePath(path.to_string_lossy().to_string()));
    }
    Ok(parts.join("/"))
}

/// Compute the pipeline end from the agent start plus measured phases.
///
/// The public contract requires `finishedAt - startedAt == durationMs` with
/// millisecond precision. Using the wall clock for `finishedAt` would drift
/// from the per-phase measurements (the agent duration is rounded), so the
/// worker derives it arithmetically instead.
pub fn pipeline_finished_at(started_at: &str, total_ms: u64) -> Result<String, ExportError> {
    let start: jiff::Timestamp = started_at
        .parse()
        .map_err(|error| ExportError::InvalidStatistics(format!("startedAt: {error}")))?;
    let total = i64::try_from(total_ms)
        .map_err(|_| ExportError::InvalidStatistics("duration overflows i64".into()))?;
    let finish_ms = start
        .as_millisecond()
        .checked_add(total)
        .ok_or_else(|| ExportError::InvalidStatistics("finishedAt overflows".into()))?;
    let finish = jiff::Timestamp::from_millisecond(finish_ms)
        .map_err(|error| ExportError::InvalidStatistics(format!("finishedAt: {error}")))?;
    const RFC3339_MILLIS: jiff::fmt::temporal::DateTimePrinter =
        jiff::fmt::temporal::DateTimePrinter::new().precision(Some(3));
    Ok(RFC3339_MILLIS.timestamp_to_string(&finish))
}

/// Package every private/public document for a finished agent run.
///
/// The public result is written only after all secret scans pass; a failure
/// therefore leaves no public result (and no preview output) for an uploader
/// to pick up by mistake.
pub fn package_export(request: &ExportRequest<'_>) -> Result<ExportReport, ExportError> {
    package_export_with_observer(request, |_| {})
}

/// Internal test seam proving the preview marker is the last file written.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PackageStep {
    PreviewTar,
    PublicResult,
    PreviewMarker,
}

fn package_export_with_observer(
    request: &ExportRequest<'_>,
    mut observe: impl FnMut(PackageStep),
) -> Result<ExportReport, ExportError> {
    let export_root = request.work_root.join("artifacts").join("export");
    let private_dir = export_root.join("private");
    let public_dir = export_root.join("public");
    let preview_dir = export_root.join("preview");
    create_private_dir(&private_dir)?;
    create_private_dir(&public_dir)?;
    create_private_dir(&preview_dir)?;

    let statistics_path = request.agent_run_dir.join("statistics.json");
    let statistics_bytes = read_required(&statistics_path)?;
    let stats: StatisticsDocument = serde_json::from_slice(&statistics_bytes)
        .map_err(|e| ExportError::InvalidStatistics(e.to_string()))?;

    let events_path = request.agent_run_dir.join("events.jsonl");
    let events_bytes = read_required(&events_path)?;
    let events = parse_events(&events_bytes)?;

    let errors_path = request.agent_run_dir.join("errors.log");
    let errors_text = read_optional_capped(&errors_path, DEFAULT_LOG_MAX_BYTES)?;
    let errors_log: Vec<String> = errors_text.lines().map(str::to_string).collect();

    // Private: source archive + manifest.
    let source_path = private_dir.join("source.tar.gz");
    let source_max_bytes = request
        .spec
        .task
        .source_max_bytes
        .unwrap_or(DEFAULT_SOURCE_MAX_BYTES);
    let source = write_source_archive(request.workspace, &source_path, source_max_bytes)?;
    let produced = produced_by_tool(&events);
    let entries: Vec<ManifestEntry> = source
        .entries
        .into_iter()
        .map(|mut entry| {
            entry.produced_by_tool = produced.get(&entry.path).cloned();
            entry
        })
        .collect();
    let manifest = ArtifactManifest {
        run_id: request.spec.export_run_id.clone(),
        model: request.model.id.clone(),
        generated_at: now_ts(),
        entries,
    };
    write_json(&private_dir.join("artifact-manifest.json"), &manifest)?;

    // Byte-for-byte copies keep the private bucket's schema docs identical to
    // the agent's terminal artifacts.
    copy_file(&statistics_path, &private_dir.join("statistics.json"))?;
    copy_file(&events_path, &private_dir.join("events.jsonl"))?;

    let build_log = &request.build.build_log;
    let install_log = &request.build.install_log;
    write_bytes(&private_dir.join("build.log"), build_log.as_bytes())?;
    write_bytes(&private_dir.join("install.log"), install_log.as_bytes())?;
    write_json(
        &private_dir.join("dependency-check.json"),
        &request.build.dependency_check,
    )?;

    let conversation = conversation_file(
        request.outcome,
        &request.spec.export_run_id,
        &request.model.id,
        &request.spec.task.id,
    );
    let conversation_text = pretty_json(&conversation)?;
    write_bytes(
        &private_dir.join("conversation.json"),
        conversation_text.as_bytes(),
    )?;

    // Private preview diagnostics: the public result only says
    // `previewAvailable=false`, so operators need the actual reason. This file
    // is redacted/capped and lives beside the other private logs; it is never
    // copied to the public tree.
    let preview_error_text = request
        .preview
        .error
        .as_deref()
        .map(|error| preview_error_document(request.preview.status, error));
    if let Some(text) = &preview_error_text {
        write_bytes(&private_dir.join("preview-error.txt"), text.as_bytes())?;
    }

    // ---- preview: validated tar first, manifest marker last ---------------
    let preview_target = preview_dir.join("preview.tar.gz");
    let mut preview_ready = request.preview.available();
    let mut write_preview = || -> Result<(), ExportError> {
        if preview_ready {
            if let Some(source) = &request.preview.tar_path {
                if source != &preview_target {
                    copy_file(source, &preview_target)?;
                }
                match validate_preview_tar(&preview_target, DEFAULT_PREVIEW_MAX_BYTES) {
                    Ok(_) => {}
                    Err(error) => {
                        tracing::warn!(%error, "worker preview tar failed validation; not publishing it");
                        preview_ready = false;
                    }
                }
            } else {
                preview_ready = false;
            }
        }
        if preview_ready {
            match (&request.preview.desktop_png, &request.preview.mobile_png) {
                (Some(desktop), Some(mobile)) => {
                    write_bytes(&public_dir.join("preview-desktop.png"), desktop)?;
                    write_bytes(&public_dir.join("preview-mobile.png"), mobile)?;
                }
                _ => preview_ready = false,
            }
        }
        Ok(())
    };
    if let Err(error) = write_preview() {
        cleanup_failed_export(&private_dir, &public_dir, &preview_dir);
        return Err(error);
    }
    if !preview_ready {
        let _ = std::fs::remove_file(&preview_target);
        let _ = std::fs::remove_file(preview_dir.join("preview.json"));
    } else {
        observe(PackageStep::PreviewTar);
    }

    // ---- secret scan: nothing public may exist when this fails -----------
    let scans = || -> Result<(), ExportError> {
        scan_source_tar(&source_path)?;
        scan_text_artifact("build.log", build_log)?;
        scan_text_artifact("install.log", install_log)?;
        scan_text_artifact("errors.log", &errors_text)?;
        scan_text_artifact(
            "events.jsonl",
            std::str::from_utf8(&events_bytes)
                .map_err(|e| ExportError::InvalidEvents(e.to_string()))?,
        )?;
        scan_text_artifact("conversation.json", &conversation_text)?;
        if let Some(text) = &preview_error_text {
            scan_text_artifact("preview-error.txt", text)?;
        }
        Ok(())
    };
    if let Err(error) = scans() {
        cleanup_failed_export(&private_dir, &public_dir, &preview_dir);
        return Err(error);
    }

    // ---- public result ----------------------------------------------------
    let mut context = ResultContext::new(
        request.spec.export_run_id.clone(),
        request.model.id.clone(),
        request.spec.task.id.clone(),
    );
    context.started_at = request.started_at.to_string();
    context.finished_at = request.finished_at.to_string();
    context.max_turns = request.spec.limits.max_turns as u64;
    context.queue_ms = request.queue_ms;
    context.install_ms = request.build.install_ms;
    context.build_ms = request.build.build_ms;
    context.screenshot_ms = request.screenshot_ms;
    context.build_status = request.build.status;
    context.build_exit_code = request.build.build_exit_code;
    context.preview_available = preview_ready;
    context.errors_log = errors_log;
    context.events = events;
    context.dependency_check = request.build.dependency_check.clone();

    let result = map_result(&stats, &context)?;
    let result_text = pretty_json(&result)?;
    if let Err(error) = scan_text_artifact("public result.json", &result_text) {
        cleanup_failed_export(&private_dir, &public_dir, &preview_dir);
        return Err(error.into());
    }
    if let Err(error) = write_bytes(&public_dir.join("result.json"), result_text.as_bytes()) {
        cleanup_failed_export(&private_dir, &public_dir, &preview_dir);
        return Err(error);
    }
    observe(PackageStep::PublicResult);

    // The preview marker is written LAST: an uploader that sees preview.json
    // can rely on preview.tar.gz and both public screenshots being present.
    if preview_ready {
        let Some(manifest) = &request.preview.manifest else {
            cleanup_failed_export(&private_dir, &public_dir, &preview_dir);
            return Err(ExportError::Preview(PreviewError::Invalid(
                "preview manifest is missing".into(),
            )));
        };
        if let Err(error) = write_json(&preview_dir.join("preview.json"), manifest) {
            cleanup_failed_export(&private_dir, &public_dir, &preview_dir);
            return Err(error);
        }
        observe(PackageStep::PreviewMarker);
    }

    Ok(ExportReport {
        private_dir,
        public_dir,
        preview_dir,
        manifest,
        result,
    })
}

/// Remove a failed export tree so no later uploader can pick up a partial
/// private/public document. Agent terminal artifacts stay in `artifacts/agent`.
fn cleanup_failed_export(private: &Path, public: &Path, preview: &Path) {
    for dir in [private, public, preview] {
        let _ = std::fs::remove_dir_all(dir);
    }
}

fn parse_events(bytes: &[u8]) -> Result<Vec<RunEvent>, ExportError> {
    let text = std::str::from_utf8(bytes).map_err(|e| ExportError::InvalidEvents(e.to_string()))?;
    let mut events = Vec::new();
    for (index, line) in text.lines().enumerate() {
        if line.trim().is_empty() {
            continue;
        }
        let event = serde_json::from_str(line)
            .map_err(|e| ExportError::InvalidEvents(format!("line {}: {e}", index + 1)))?;
        events.push(event);
    }
    Ok(events)
}

/// Tool names keyed by the workspace-relative path they produced/updated.
fn produced_by_tool(events: &[RunEvent]) -> BTreeMap<String, String> {
    let mut produced = BTreeMap::new();
    for event in events {
        let RunEvent::ToolCall {
            name,
            status,
            metadata,
            ..
        } = event
        else {
            continue;
        };
        if status != "success" {
            continue;
        }
        if let Some(path) = metadata.get("path").and_then(|v| v.as_str()) {
            if let Some(path) = normalize_relative(path) {
                produced.insert(path, name.clone());
            }
        }
        if name == "move_file" {
            if let Some(path) = metadata.get("destination").and_then(|v| v.as_str()) {
                if let Some(path) = normalize_relative(path) {
                    produced.insert(path, name.clone());
                }
            }
        }
    }
    produced
}

fn normalize_relative(path: &str) -> Option<String> {
    let path = path.strip_prefix("./").unwrap_or(path);
    if path.is_empty() || path.starts_with('/') || path.contains('\\') {
        return None;
    }
    let mut parts = Vec::new();
    for part in path.split('/') {
        if part.is_empty() || part == "." || part == ".." || part.chars().any(char::is_control) {
            return None;
        }
        parts.push(part);
    }
    Some(parts.join("/"))
}

fn read_required(path: &Path) -> Result<Vec<u8>, ExportError> {
    std::fs::read(path).map_err(|source| {
        if source.kind() == std::io::ErrorKind::NotFound {
            ExportError::MissingArtifact(path.display().to_string())
        } else {
            ExportError::Io {
                path: path.to_path_buf(),
                source,
            }
        }
    })
}

fn read_optional_capped(path: &Path, max_bytes: u64) -> Result<String, ExportError> {
    match std::fs::File::open(path) {
        Ok(file) => {
            let mut bytes = Vec::new();
            file.take(max_bytes.saturating_add(1))
                .read_to_end(&mut bytes)
                .map_err(|source| ExportError::Io {
                    path: path.to_path_buf(),
                    source,
                })?;
            Ok(truncate_utf8_bytes(
                &String::from_utf8_lossy(&bytes),
                max_bytes,
            ))
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(String::new()),
        Err(source) => Err(ExportError::Io {
            path: path.to_path_buf(),
            source,
        }),
    }
}

fn copy_file(from: &Path, to: &Path) -> Result<(), ExportError> {
    std::fs::copy(from, to)
        .map(|_| ())
        .map_err(|source| ExportError::Io {
            path: to.to_path_buf(),
            source,
        })
}

fn write_bytes(path: &Path, bytes: &[u8]) -> Result<(), ExportError> {
    lmhub_core::util::write_atomic(path, bytes).map_err(|source| ExportError::Io {
        path: path.to_path_buf(),
        source,
    })
}

fn write_json<T: Serialize>(path: &Path, value: &T) -> Result<(), ExportError> {
    let text = pretty_json(value)?;
    write_bytes(path, text.as_bytes())
}

fn pretty_json<T: Serialize>(value: &T) -> Result<String, ExportError> {
    let mut text =
        serde_json::to_string_pretty(value).map_err(|e| ExportError::Json(e.to_string()))?;
    text.push('\n');
    Ok(text)
}

/// Redacted, size-capped private preview diagnostic.
///
/// The error can embed Chromium/Playwright output; registered secrets must be
/// scrubbed before it reaches disk and the text is capped so a hostile/large
/// driver error cannot fill the private tree.
fn preview_error_document(status: crate::types::PreviewStatus, error: &str) -> String {
    let text = format!("previewStatus: {}\nerror: {}\n", status.as_str(), error);
    let scrubbed = lmhub_core::redact::scrub(&text);
    truncate_utf8_bytes(&scrubbed, PREVIEW_ERROR_MAX_BYTES)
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

/// Create a directory with mode 0700 (artifacts are worker-private).
pub fn create_private_dir(path: &Path) -> Result<(), ExportError> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
        let mut builder = std::fs::DirBuilder::new();
        builder.recursive(true);
        builder.mode(0o700);
        builder.create(path).map_err(|source| ExportError::Io {
            path: path.to_path_buf(),
            source,
        })?;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700)).map_err(
            |source| ExportError::Io {
                path: path.to_path_buf(),
                source,
            },
        )?;
    }
    #[cfg(not(unix))]
    {
        std::fs::create_dir_all(path).map_err(|source| ExportError::Io {
            path: path.to_path_buf(),
            source,
        })?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use lmhub_core::stats::{build_document, PricingBlock, RunIdentity, RunMetrics, RunStatus};
    use lmhub_core::{ChatMessage, ToolCallRequest};
    use std::time::Duration;

    fn doc() -> StatisticsDocument {
        let metrics = RunMetrics::new(true, false);
        build_document(
            RunStatus::Completed,
            "internal-run",
            &RunIdentity {
                provider: "mock".into(),
                provider_type: "mock".into(),
                family: "Mock".into(),
                model: "mock-1".into(),
                reasoning: "high".into(),
                started_at: "2026-12-01T12:00:00.000Z".into(),
            },
            &metrics,
            Duration::from_millis(5),
            PricingBlock::unavailable(),
            "errors.log",
            "2026-12-01T12:00:01.000Z".into(),
        )
    }

    fn outcome(messages: Vec<ChatMessage>) -> RunOutcome {
        RunOutcome {
            stats: doc(),
            run_dir: PathBuf::from("/tmp/run"),
            workspace_dir: PathBuf::from("/tmp/ws"),
            final_text: Some("done".into()),
            conversation: messages,
            system_prompt: "system prompt".into(),
            persistence_error: None,
        }
    }

    #[test]
    fn conversation_mapping_starts_with_system_and_preserves_tool_turns() {
        let messages = vec![
            ChatMessage::user("build it"),
            ChatMessage::assistant_with_tool_calls(
                "working",
                vec![ToolCallRequest {
                    id: "call_1".into(),
                    name: "write_file".into(),
                    arguments: serde_json::json!({"path": "app/page.tsx"}),
                }],
                None,
            ),
            ChatMessage::named_tool_result("call_1", "write_file", "wrote 10 bytes", false),
            ChatMessage::assistant("done"),
        ];
        let file = conversation_file(
            &outcome(messages),
            "website_2026-12-01T12-00-00-000Z",
            "mock-1",
            "website",
        );
        let kinds: Vec<&str> = file.entries.iter().map(|e| e.entry_type.as_str()).collect();
        assert_eq!(
            kinds,
            [
                "system",
                "user",
                "assistant",
                "tool_call",
                "tool_result",
                "assistant"
            ]
        );
        assert_eq!(file.entries[0].role.as_deref(), Some("system"));
        assert_eq!(file.entries[0].content.as_deref(), Some("system prompt"));
        let call = &file.entries[3];
        assert_eq!(call.tool_name.as_deref(), Some("write_file"));
        assert_eq!(call.tool_calls.as_ref().unwrap()[0].id, "call_1");
        let result = &file.entries[4];
        assert_eq!(result.tool_result.as_deref(), Some("wrote 10 bytes"));
        assert_eq!(result.is_error, Some(false));
        assert_eq!(
            file.run_id.as_deref(),
            Some("website_2026-12-01T12-00-00-000Z")
        );
        assert_eq!(file.ended_at.as_deref(), Some("2026-12-01T12:00:01.000Z"));
    }

    #[test]
    fn source_cap_fails_instead_of_dropping_files() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("big.txt"), "0123456789").unwrap();
        let dest = dir.path().join("out/source.tar.gz");
        let err = write_source_archive(dir.path(), &dest, 5).unwrap_err();
        match err {
            ExportError::SourceTooLarge {
                total_bytes,
                max_bytes,
            } => {
                assert_eq!(total_bytes, 10);
                assert_eq!(max_bytes, 5);
            }
            other => panic!("expected source_too_large, got {other:?}"),
        }
        assert!(err.to_string().starts_with("source_too_large"));
        assert!(!dest.exists(), "partial archive must be removed");
    }

    #[test]
    fn source_archive_excludes_build_trees_env_and_symlinks() {
        let dir = tempfile::tempdir().unwrap();
        let ws = dir.path().join("ws");
        std::fs::create_dir_all(ws.join("src")).unwrap();
        std::fs::create_dir_all(ws.join("node_modules/pkg")).unwrap();
        std::fs::create_dir_all(ws.join(".next")).unwrap();
        std::fs::create_dir_all(ws.join(".home")).unwrap();
        std::fs::create_dir_all(ws.join(".tmp")).unwrap();
        std::fs::create_dir_all(ws.join(".env.d")).unwrap();
        std::fs::write(ws.join("src/main.ts"), "export {}").unwrap();
        std::fs::write(ws.join("package.json"), "{}").unwrap();
        std::fs::write(ws.join("node_modules/pkg/index.js"), "x").unwrap();
        std::fs::write(ws.join(".next/build.js"), "x").unwrap();
        std::fs::write(ws.join(".home/capture"), "x").unwrap();
        std::fs::write(ws.join(".tmp/capture"), "x").unwrap();
        std::fs::write(ws.join(".env.d/secret"), "x").unwrap();
        std::fs::write(ws.join(".env"), "SECRET=1").unwrap();
        std::fs::write(ws.join(".env.local"), "SECRET=2").unwrap();
        // Crash debris from a failed build is never source; a normal
        // `core.ts` file still is.
        std::fs::write(ws.join("core"), vec![0u8; 32]).unwrap();
        std::fs::write(ws.join("core.1234"), vec![0u8; 32]).unwrap();
        std::fs::write(ws.join("core.ts"), "export const core = 1;").unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(ws.join("src/main.ts"), ws.join("link.ts")).unwrap();

        let dest = dir.path().join("source.tar.gz");
        let archive = write_source_archive(&ws, &dest, DEFAULT_SOURCE_MAX_BYTES).unwrap();
        let paths: Vec<&str> = archive.entries.iter().map(|e| e.path.as_str()).collect();
        assert_eq!(paths, ["core.ts", "package.json", "src/main.ts"]);
        let mut sorted: Vec<String> = paths.iter().map(|p| p.to_string()).collect();
        sorted.sort();
        assert_eq!(sorted, paths);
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

    fn write_gzip_tar(path: &Path, entries: &[(&str, &[u8])]) {
        let file = std::fs::File::create(path).unwrap();
        let encoder = flate2::write::GzEncoder::new(file, flate2::Compression::default());
        let mut builder = tar::Builder::new(encoder);
        for (name, data) in entries {
            let mut header = tar::Header::new_gnu();
            header.set_path(name).unwrap();
            header.set_size(data.len() as u64);
            header.set_mode(0o644);
            header.set_cksum();
            builder.append(&header, *data).unwrap();
        }
        builder.into_inner().unwrap().finish().unwrap();
    }

    /// Craft a tar entry with a path `tar::Header::set_path` refuses to set
    /// (absolute or `..`) by writing the raw 100-byte name field directly.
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
    fn preview_validation_rejects_maps_and_source_but_accepts_compiled_output() {
        let dir = tempfile::tempdir().unwrap();
        let good = dir.path().join("good.tar");
        write_tar(
            &good,
            &[
                ("index.html", b"<html></html>"),
                ("_next/static/app.js", b"console.log(1)"),
            ],
        );
        let validation = validate_preview_tar(&good, DEFAULT_PREVIEW_MAX_BYTES).unwrap();
        assert_eq!(validation.total_bytes, 27);

        let good_gz = dir.path().join("good.tar.gz");
        write_gzip_tar(
            &good_gz,
            &[
                ("index.html", b"<html></html>"),
                ("_next/static/app.js", b"console.log(1)"),
            ],
        );
        let validation = validate_preview_tar(&good_gz, DEFAULT_PREVIEW_MAX_BYTES).unwrap();
        assert_eq!(validation.total_bytes, 27);

        let map = dir.path().join("map.tar");
        write_tar(&map, &[("_next/static/app.js.map", b"{}")]);
        assert!(matches!(
            validate_preview_tar(&map, DEFAULT_PREVIEW_MAX_BYTES),
            Err(PreviewError::SourceMap(_))
        ));

        let source = dir.path().join("source.tar");
        write_tar(&source, &[("app/page.tsx", b"export default 1")]);
        assert!(matches!(
            validate_preview_tar(&source, DEFAULT_PREVIEW_MAX_BYTES),
            Err(PreviewError::SourceFile(_))
        ));

        for name in ["README.md", "source.txt"] {
            let unsupported = dir.path().join("unsupported.tar");
            write_tar(&unsupported, &[(name, b"private source")]);
            assert!(
                matches!(
                    validate_preview_tar(&unsupported, DEFAULT_PREVIEW_MAX_BYTES),
                    Err(PreviewError::UnsupportedFile(_))
                ),
                "{name} must be rejected by the compiled-output allowlist"
            );
        }
        let robots = dir.path().join("robots.tar");
        write_tar(&robots, &[("robots.txt", b"User-agent: *")]);
        validate_preview_tar(&robots, DEFAULT_PREVIEW_MAX_BYTES).unwrap();

        let rsc = dir.path().join("rsc.tar");
        write_tar(
            &rsc,
            &[
                ("index.html", b"<html></html>"),
                ("index.txt", b"rsc"),
                ("404.html", b"<html></html>"),
                ("_not-found.html", b"<html></html>"),
                ("_not-found.txt", b"rsc"),
                ("_not-found/__next._full.txt", b"rsc"),
                ("_not-found/__next._tree.txt", b"rsc"),
                ("__next._full.txt", b"rsc"),
                ("__next._tree.txt", b"rsc"),
                ("__next.__PAGE__.txt", b"rsc"),
                ("_next/static/chunks/app.js", b"js"),
            ],
        );
        validate_preview_tar(&rsc, DEFAULT_PREVIEW_MAX_BYTES).unwrap();

        let server = dir.path().join("server-source.tar");
        write_tar(&server, &[("_next/server/app/page.js", b"server")]);
        assert!(matches!(
            validate_preview_tar(&server, DEFAULT_PREVIEW_MAX_BYTES),
            Err(PreviewError::ServerCode(_))
        ));
    }

    #[test]
    fn preview_validation_rejects_large_entry_before_copying_it_all() {
        let dir = tempfile::tempdir().unwrap();
        let bomb = dir.path().join("bomb.tar.gz");
        let zeros = vec![0u8; 2 * 1024 * 1024];
        write_gzip_tar(&bomb, &[("index.html", &zeros)]);
        let err = validate_preview_tar(&bomb, 1024).unwrap_err();
        match err {
            PreviewError::TooLarge {
                total_bytes,
                max_bytes,
            } => {
                assert!(total_bytes > max_bytes);
                assert_eq!(total_bytes, 1025, "must stop at cap + 1 byte");
            }
            other => panic!("expected TooLarge, got {other:?}"),
        }
    }

    #[cfg(unix)]
    #[test]
    fn source_read_skips_a_symlink_swapped_after_enumeration() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("source.ts");
        std::fs::write(&path, "export {}").unwrap();
        assert!(read_source_file_nofollow(&path).unwrap().is_some());

        std::fs::remove_file(&path).unwrap();
        std::os::unix::fs::symlink("/etc/passwd", &path).unwrap();
        assert!(
            read_source_file_nofollow(&path).unwrap().is_none(),
            "a symlink replacement must be skipped, never followed"
        );
    }

    #[test]
    fn preview_validation_rejects_server_bundles() {
        let dir = tempfile::tempdir().unwrap();
        let server = dir.path().join("server.tar");
        write_tar(&server, &[("_next/server/app/page.js", b"server")]);
        assert!(matches!(
            validate_preview_tar(&server, DEFAULT_PREVIEW_MAX_BYTES),
            Err(PreviewError::ServerCode(_))
        ));
        let middleware = dir.path().join("middleware.tar");
        write_tar(&middleware, &[("middleware.js", b"server")]);
        assert!(matches!(
            validate_preview_tar(&middleware, DEFAULT_PREVIEW_MAX_BYTES),
            Err(PreviewError::ServerCode(_))
        ));
        // A legitimate `/server/` page route stays allowed.
        let page = dir.path().join("server-page.tar");
        write_tar(&page, &[("server/index.html", b"<html></html>")]);
        validate_preview_tar(&page, DEFAULT_PREVIEW_MAX_BYTES).unwrap();
    }

    #[test]
    fn preview_validation_rejects_unsafe_paths_env_and_size() {
        let dir = tempfile::tempdir().unwrap();
        let unsafe_tar = dir.path().join("unsafe.tar");
        write_tar_raw_name(&unsafe_tar, "../escape.js", b"x");
        assert!(matches!(
            validate_preview_tar(&unsafe_tar, DEFAULT_PREVIEW_MAX_BYTES),
            Err(PreviewError::UnsafePath(_))
        ));

        let env = dir.path().join("env.tar");
        write_tar(&env, &[(".env.local", b"SECRET=1")]);
        assert!(matches!(
            validate_preview_tar(&env, DEFAULT_PREVIEW_MAX_BYTES),
            Err(PreviewError::EnvFile(_))
        ));

        let big = dir.path().join("big.tar");
        write_tar(&big, &[("index.html", b"0123456789")]);
        assert!(matches!(
            validate_preview_tar(&big, 5),
            Err(PreviewError::TooLarge { .. })
        ));
    }

    #[test]
    fn source_paths_are_relative_and_control_free() {
        assert_eq!(
            render_safe_relative(Path::new("src/app/page.tsx")).unwrap(),
            "src/app/page.tsx"
        );
        for bad in ["../x", "/abs", "a/\u{0007}b"] {
            assert!(render_safe_relative(Path::new(bad)).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn loaded_export_round_trips_and_fails_closed() {
        use crate::types::{PreviewBuild, PreviewManifest};

        let dir = tempfile::tempdir().unwrap();
        let private = dir.path().join("private");
        let public = dir.path().join("public");
        let preview = dir.path().join("preview");
        std::fs::create_dir_all(&private).unwrap();
        std::fs::create_dir_all(&public).unwrap();
        std::fs::create_dir_all(&preview).unwrap();

        let result_text = include_str!("../tests/fixtures/result.json");
        let result: ResultV2 = serde_json::from_str(result_text).unwrap();
        std::fs::write(public.join("result.json"), result_text).unwrap();
        let manifest = ArtifactManifest {
            run_id: result.run_id.clone(),
            model: result.model_id.clone(),
            generated_at: "2026-12-01T12:06:00.000Z".into(),
            entries: vec![ManifestEntry {
                path: "app/page.tsx".into(),
                size: 3,
                sha256: "a".repeat(64),
                produced_by_tool: Some("write_file".into()),
            }],
        };
        std::fs::write(
            private.join("artifact-manifest.json"),
            serde_json::to_vec(&manifest).unwrap(),
        )
        .unwrap();

        let loaded = LoadedExport::load_from_dir(&private, &public, &preview).unwrap();
        assert_eq!(loaded.report.manifest, manifest);
        assert_eq!(loaded.report.result.run_id, result.run_id);
        assert!(loaded.preview_manifest.is_none());

        let tar = preview.join("preview.tar.gz");
        std::fs::write(&tar, b"compressed-preview").unwrap();
        let preview_sha256 = sha256_file_hex(&tar).unwrap();
        let preview_manifest = PreviewManifest {
            schema_version: PREVIEW_SCHEMA_VERSION,
            run_id: result.run_id.clone(),
            model: "openai/gpt-5.5".into(),
            task: "website".into(),
            static_export: true,
            entry: "index.html".into(),
            routes: vec!["/".into()],
            built_at: "2026-12-01T12:05:00.000Z".into(),
            build: PreviewBuild {
                status: crate::types::BuildStatus::Success,
                exit_code: Some(0),
                build_ms: 1,
            },
            source_sha256: "b".repeat(64),
            preview_sha256,
            size_bytes: std::fs::metadata(&tar).unwrap().len(),
        };
        std::fs::write(
            preview.join("preview.json"),
            serde_json::to_vec(&preview_manifest).unwrap(),
        )
        .unwrap();
        let loaded = LoadedExport::load_from_dir(&private, &public, &preview).unwrap();
        assert_eq!(loaded.preview_manifest, Some(preview_manifest));

        // The preview archive hash is verified, not trusted from the marker.
        std::fs::write(&tar, b"comprezsed-preview").unwrap();
        assert!(matches!(
            LoadedExport::load_from_dir(&private, &public, &preview),
            Err(ExportError::InvalidDocument {
                document: "preview manifest",
                ..
            })
        ));
        std::fs::write(&tar, b"compressed-preview").unwrap();

        // Missing manifest and corrupt documents fail rather than inventing one.
        std::fs::remove_file(private.join("artifact-manifest.json")).unwrap();
        assert!(matches!(
            LoadedExport::load_from_dir(&private, &public, &preview),
            Err(ExportError::MissingArtifact(_))
        ));
        std::fs::write(private.join("artifact-manifest.json"), b"{not json").unwrap();
        assert!(matches!(
            LoadedExport::load_from_dir(&private, &public, &preview),
            Err(ExportError::Json(_))
        ));

        // Unsafe manifest paths are rejected.
        let mut unsafe_manifest = manifest.clone();
        unsafe_manifest.entries[0].path = "../escape.ts".into();
        std::fs::write(
            private.join("artifact-manifest.json"),
            serde_json::to_vec(&unsafe_manifest).unwrap(),
        )
        .unwrap();
        assert!(matches!(
            LoadedExport::load_from_dir(&private, &public, &preview),
            Err(ExportError::UnsafeExportPath(_))
        ));

        // A preview marker without a tar fails closed.
        std::fs::write(
            private.join("artifact-manifest.json"),
            serde_json::to_vec(&manifest).unwrap(),
        )
        .unwrap();
        std::fs::remove_file(&tar).unwrap();
        assert!(matches!(
            LoadedExport::load_from_dir(&private, &public, &preview),
            Err(ExportError::MissingArtifact(_))
        ));
    }

    #[test]
    fn preview_marker_is_written_after_the_tar_and_public_result() {
        use crate::build::BuildArtifacts;
        use crate::preview::PreviewArtifacts;
        use crate::types::{BuildStatus, DependencyCheck};

        let dir = tempfile::tempdir().unwrap();
        let work_root = dir.path();
        let workspace = work_root.join("workspace");
        let agent_dir = work_root.join("agent");
        std::fs::create_dir_all(&workspace).unwrap();
        std::fs::create_dir_all(&agent_dir).unwrap();
        std::fs::write(workspace.join("package.json"), "{}").unwrap();
        std::fs::write(
            agent_dir.join("statistics.json"),
            serde_json::to_vec(&doc()).unwrap(),
        )
        .unwrap();
        std::fs::write(agent_dir.join("events.jsonl"), b"").unwrap();

        let preview_dir = work_root.join("artifacts/export/preview");
        std::fs::create_dir_all(&preview_dir).unwrap();
        let tar = preview_dir.join("preview.tar.gz");
        write_tar(&tar, &[("index.html", b"<html></html>")]);
        let manifest = crate::types::PreviewManifest {
            schema_version: 1,
            run_id: "website_2026-12-01T12-00-00-000Z".into(),
            model: "mock/mock-1".into(),
            task: "website".into(),
            static_export: true,
            entry: "index.html".into(),
            routes: vec!["/".into()],
            built_at: "2026-12-01T12:00:31.000Z".into(),
            build: crate::types::PreviewBuild {
                status: BuildStatus::Success,
                exit_code: Some(0),
                build_ms: 11,
            },
            source_sha256: "a".repeat(64),
            preview_sha256: "b".repeat(64),
            size_bytes: 42,
        };
        let preview = PreviewArtifacts {
            status: crate::types::PreviewStatus::Success,
            routes: vec!["/".into()],
            tar_path: Some(tar),
            manifest: Some(manifest),
            desktop_png: Some(vec![0x89, b'P', b'N', b'G']),
            mobile_png: Some(vec![0x89, b'P', b'N', b'G']),
            capture_ms: 9,
            error: None,
        };
        let build = BuildArtifacts {
            status: BuildStatus::Success,
            install_ms: 7,
            build_ms: 11,
            install_exit_code: Some(0),
            build_exit_code: Some(0),
            install_log: "install".into(),
            build_log: "build".into(),
            dependency_check: Default::default(),
            infrastructure_error: None,
        };
        let finished = pipeline_finished_at(&doc().started_at, 5 + 7 + 11 + 9).unwrap();
        let request = ExportRequest {
            work_root,
            workspace: &workspace,
            agent_run_dir: &agent_dir,
            outcome: &outcome(vec![]),
            spec: &spec_file(),
            model: &ModelInfo::bare("mock-1"),
            build: &build,
            preview: &preview,
            started_at: &doc().started_at,
            finished_at: &finished,
            queue_ms: 0,
            screenshot_ms: 9,
        };

        let mut steps = Vec::new();
        let report = package_export_with_observer(&request, |step| steps.push(step)).unwrap();
        assert_eq!(
            steps,
            [
                PackageStep::PreviewTar,
                PackageStep::PublicResult,
                PackageStep::PreviewMarker
            ]
        );
        assert!(report.preview_dir.join("preview.json").is_file());
        assert!(report.public_dir.join("result.json").is_file());
        assert!(report.result.preview_available);
        assert_eq!(report.result.dependency_check, DependencyCheck::default());
    }

    #[test]
    fn preview_error_diagnostic_is_redacted_and_capped() {
        const SECRET: &str = "preview-error-secret-9f3a";
        lmhub_core::redact::register_extra(SECRET);
        let error = format!("{SECRET}\n{}", "x".repeat(PREVIEW_ERROR_MAX_BYTES as usize));
        let text = preview_error_document(crate::types::PreviewStatus::Failed, &error);
        assert!(!text.contains(SECRET), "private diagnostic leaked a secret");
        assert!(text.len() as u64 <= PREVIEW_ERROR_MAX_BYTES);
        assert!(text.starts_with("previewStatus: failed\nerror: "), "{text}");
    }

    fn spec_file() -> RunSpecFile {
        RunSpecFile {
            schema_version: 1,
            internal_run_id: "internal-run".into(),
            export_run_id: "website_2026-12-01T12-00-00-000Z".into(),
            arena_id: "arena".into(),
            provider_id: "mock".into(),
            model: serde_json::json!({"id": "mock-1", "name": "Mock One"}),
            reasoning: "high".into(),
            task: crate::types::RunSpecTask {
                id: "website".into(),
                version: 1,
                system_prompt: "system".into(),
                prompt: "prompt".into(),
                prompt_sha256: "sha".into(),
                dependencies: Default::default(),
                dev_dependencies: Default::default(),
                source_max_bytes: None,
            },
            proxy: crate::types::RunSpecProxy {
                socket: "/run/arena/llm.sock".into(),
                token: "token".into(),
            },
            limits: crate::types::RunSpecLimits {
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
            sandbox: crate::types::RunSpecSandbox {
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
    fn produced_by_tool_uses_successful_tool_paths_only() {
        let events = vec![
            RunEvent::ToolCall {
                ts: "t".into(),
                turn: 1,
                name: "write_file".into(),
                status: "success".into(),
                duration_ms: 1,
                metadata: serde_json::json!({"path": "app/page.tsx"}),
                error: None,
            },
            RunEvent::ToolCall {
                ts: "t".into(),
                turn: 1,
                name: "write_file".into(),
                status: "failed".into(),
                duration_ms: 1,
                metadata: serde_json::json!({"path": "app/broken.tsx"}),
                error: Some("x".into()),
            },
        ];
        let map = produced_by_tool(&events);
        assert_eq!(
            map.get("app/page.tsx").map(String::as_str),
            Some("write_file")
        );
        assert!(!map.contains_key("app/broken.tsx"));
    }
}
