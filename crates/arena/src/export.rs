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
//! public/result.json             (Phase 0: the only public file)
//! preview/                       (Phase 0: empty)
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
use crate::types::{BuildStatus, DependencyCheck, ResultV2, RunSpecFile};
use lmhub_agent::RunOutcome;
use lmhub_core::stats::StatisticsDocument;
use lmhub_core::{now_ts, ModelInfo, Role, RunEvent};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Component, Path, PathBuf};

/// Default maximum uncompressed source size (task definitions may lower it).
pub const DEFAULT_SOURCE_MAX_BYTES: u64 = 100 * 1024 * 1024;
/// Default maximum preview bundle size.
pub const DEFAULT_PREVIEW_MAX_BYTES: u64 = 200 * 1024 * 1024;
/// Cap for `build.log` / `install.log`.
pub const DEFAULT_LOG_MAX_BYTES: u64 = 5 * 1024 * 1024;
/// Phase 0 fixed log line (build/install phases land in Task 1.4).
pub const PHASE0_LOG: &str = "not run (Phase 0 mock worker)\n";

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
    let mut total_bytes = 0u64;

    for entry in entries {
        let mut entry = entry.map_err(|e| PreviewError::Invalid(e.to_string()))?;
        let path = entry
            .path()
            .map_err(|e| PreviewError::Invalid(e.to_string()))?
            .to_path_buf();
        let name = validate_preview_path(&path)?;
        let file_name = path
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_default();
        let lower = file_name.to_ascii_lowercase();
        if lower.ends_with(".map") {
            return Err(PreviewError::SourceMap(name));
        }
        if lower.ends_with(".ts") || lower.ends_with(".tsx") || lower.ends_with(".jsx") {
            return Err(PreviewError::SourceFile(name));
        }
        if file_name.starts_with(".env") {
            return Err(PreviewError::EnvFile(name));
        }
        if path
            .components()
            .any(|component| component.as_os_str() == "node_modules")
        {
            return Err(PreviewError::NodeModules(name));
        }

        let entry_type = entry.header().entry_type();
        if entry_type.is_symlink()
            || entry_type.is_hard_link()
            || !(entry_type.is_file() || entry_type.is_dir())
        {
            return Err(PreviewError::SpecialEntry(name));
        }
        if entry_type.is_file() {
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
        }
        names.push(name);
    }

    names.sort();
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

/// Package every private/public document for a finished agent run.
///
/// The public result is written only after all secret scans pass; a failure
/// therefore leaves no public result (and no preview output) for an uploader
/// to pick up by mistake.
pub fn package_export(request: &ExportRequest<'_>) -> Result<ExportReport, ExportError> {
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
    let started_at = stats.started_at.clone();
    let finished_at = stats
        .finished_at
        .as_deref()
        .ok_or_else(|| ExportError::InvalidStatistics("finishedAt is missing".into()))?;
    let finished_at = clamp_finished_at(&started_at, finished_at);

    let events_path = request.agent_run_dir.join("events.jsonl");
    let events_bytes = read_required(&events_path)?;
    let events = parse_events(&events_bytes)?;

    let errors_path = request.agent_run_dir.join("errors.log");
    let errors_text = read_optional_capped(&errors_path, DEFAULT_LOG_MAX_BYTES)?;
    let errors_log: Vec<String> = errors_text.lines().map(str::to_string).collect();

    // Private: source archive + manifest.
    let source_path = private_dir.join("source.tar.gz");
    let source = write_source_archive(request.workspace, &source_path, DEFAULT_SOURCE_MAX_BYTES)?;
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

    let build_log = redacted_capped(PHASE0_LOG, DEFAULT_LOG_MAX_BYTES);
    let install_log = redacted_capped(PHASE0_LOG, DEFAULT_LOG_MAX_BYTES);
    write_bytes(&private_dir.join("build.log"), build_log.as_bytes())?;
    write_bytes(&private_dir.join("install.log"), install_log.as_bytes())?;
    write_json(
        &private_dir.join("dependency-check.json"),
        &DependencyCheck::default(),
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

    // ---- secret scan: nothing public may exist when this fails -----------
    let scans = || -> Result<(), ExportError> {
        scan_source_tar(&source_path)?;
        scan_text_artifact("build.log", &build_log)?;
        scan_text_artifact("install.log", &install_log)?;
        scan_text_artifact("errors.log", &errors_text)?;
        scan_text_artifact(
            "events.jsonl",
            std::str::from_utf8(&events_bytes)
                .map_err(|e| ExportError::InvalidEvents(e.to_string()))?,
        )?;
        scan_text_artifact("conversation.json", &conversation_text)?;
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
    context.started_at = started_at;
    context.finished_at = finished_at;
    context.max_turns = request.spec.limits.max_turns as u64;
    context.queue_ms = 0;
    context.install_ms = 0;
    context.build_ms = 0;
    context.screenshot_ms = 0;
    context.build_status = BuildStatus::NotRun;
    context.build_exit_code = None;
    context.preview_available = false;
    context.errors_log = errors_log;
    context.events = events;
    context.dependency_check = DependencyCheck::default();

    let result = map_result(&stats, &context)?;
    let result_text = pretty_json(&result)?;
    if let Err(error) = scan_text_artifact("public result.json", &result_text) {
        cleanup_failed_export(&private_dir, &public_dir, &preview_dir);
        return Err(error.into());
    }
    write_bytes(&public_dir.join("result.json"), result_text.as_bytes())?;

    Ok(ExportReport {
        private_dir,
        public_dir,
        preview_dir,
        manifest,
        result,
    })
}

/// Never publish an inverted interval. A backwards wall-clock jump clamps the
/// finish to the start and emits a warning; the agent's own duration is
/// already clamped to zero, so Phase 0 keeps the arithmetic invariant.
fn clamp_finished_at(started_at: &str, finished_at: &str) -> String {
    let Ok(started) = started_at.parse::<jiff::Timestamp>() else {
        return finished_at.to_string();
    };
    let Ok(finished) = finished_at.parse::<jiff::Timestamp>() else {
        return finished_at.to_string();
    };
    if finished < started {
        tracing::warn!(
            started_at,
            finished_at,
            "worker wall clock moved backwards; clamping finishedAt to startedAt"
        );
        started_at.to_string()
    } else {
        finished_at.to_string()
    }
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

/// Redact registered secrets, then cap the byte length on a char boundary.
fn redacted_capped(text: &str, max_bytes: u64) -> String {
    let scrubbed = lmhub_core::redact::scrub(text);
    truncate_utf8_bytes(&scrubbed, max_bytes)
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
        #[cfg(unix)]
        std::os::unix::fs::symlink(ws.join("src/main.ts"), ws.join("link.ts")).unwrap();

        let dest = dir.path().join("source.tar.gz");
        let archive = write_source_archive(&ws, &dest, DEFAULT_SOURCE_MAX_BYTES).unwrap();
        let paths: Vec<&str> = archive.entries.iter().map(|e| e.path.as_str()).collect();
        assert_eq!(paths, ["package.json", "src/main.ts"]);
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
    fn backwards_wall_clock_finish_is_clamped_to_start() {
        assert_eq!(
            clamp_finished_at("2026-12-01T12:00:01.000Z", "2026-12-01T12:00:00.000Z"),
            "2026-12-01T12:00:01.000Z"
        );
        assert_eq!(
            clamp_finished_at("2026-12-01T12:00:00.000Z", "2026-12-01T12:00:01.000Z"),
            "2026-12-01T12:00:01.000Z"
        );
        assert_eq!(
            clamp_finished_at("bad", "2026-12-01T12:00:01.000Z"),
            "2026-12-01T12:00:01.000Z"
        );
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
