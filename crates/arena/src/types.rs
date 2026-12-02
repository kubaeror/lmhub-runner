//! Domain types and public wire contracts for the arena.
//!
//! This module is the **single source of truth** for every status enum and
//! every struct that crosses a boundary (public bucket, private bucket,
//! worker spec, admin API). JSON emitted for the display contract is
//! camelCase; the TOML task definition keeps its snake_case keys because it
//! is authored by hand.
//!
//! Two different "status" concepts exist and must not be confused:
//!
//! - [`RunStatus`] — admin lifecycle (`queued` … `finished`), stored in
//!   Postgres and exposed only by the admin API.
//! - [`AgentStatus`] — the agent's terminal result, published as both
//!   `status` and `agentStatus` in the public `result.json`.
//!
//! `success` is never an independent input: it is derived as
//! `agentStatus == completed && buildStatus == success`.

use lmhub_core::ReasoningLevel;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// Version of the public `result.json` document.
pub const RESULT_SCHEMA_VERSION: u32 = 2;
/// Version of the private `preview.json` marker document.
pub const PREVIEW_SCHEMA_VERSION: u32 = 1;
/// Version of the worker spec file written by the backend.
pub const RUN_SPEC_SCHEMA_VERSION: u32 = 1;

/// Clamp a requested reasoning level to the model's declared levels.
///
/// The arena API resolves `reasoning_levels` from the catalog and stores the
/// clamped value in `runs.reasoning`; the worker spec then carries that
/// effective level, and the agent's own clamp becomes a no-op. Unknown
/// declared names are ignored, and an absent/empty/all-unknown declaration or
/// an unknown requested value leaves the request unchanged (never guessed).
pub fn clamp_reasoning(requested: &str, levels: Option<&[String]>) -> String {
    let Some(levels) = levels else {
        return requested.to_string();
    };
    let mut allowed: Vec<ReasoningLevel> = levels
        .iter()
        .filter_map(|level| ReasoningLevel::parse_effort(level))
        .collect();
    allowed.sort();
    allowed.dedup();
    if allowed.is_empty() {
        return requested.to_string();
    }
    let Some(requested_level) = ReasoningLevel::parse_effort(requested) else {
        return requested.to_string();
    };
    requested_level
        .clamp_to(Some(&allowed))
        .as_str()
        .to_string()
}

/// Admin lifecycle of an arena (one benchmark configuration).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ArenaStatus {
    Queued,
    Running,
    Finished,
    Failed,
    Cancelled,
}

impl ArenaStatus {
    /// Stable snake_case wire name, also used by CLI output.
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Queued => "queued",
            Self::Running => "running",
            Self::Finished => "finished",
            Self::Failed => "failed",
            Self::Cancelled => "cancelled",
        }
    }
}

/// Admin lifecycle of a single run (one model × task).
///
/// This is **not** the public result status; see [`AgentStatus`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RunStatus {
    Queued,
    Starting,
    Running,
    Finished,
    Failed,
    Cancelled,
}

impl RunStatus {
    /// Stable snake_case wire name, also used by CLI output.
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Queued => "queued",
            Self::Starting => "starting",
            Self::Running => "running",
            Self::Finished => "finished",
            Self::Failed => "failed",
            Self::Cancelled => "cancelled",
        }
    }
}

/// Terminal agent result, published as `status`/`agentStatus`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AgentStatus {
    Completed,
    Error,
    Timeout,
    Cancelled,
    LimitExceeded,
}

impl AgentStatus {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Completed => "completed",
            Self::Error => "error",
            Self::Timeout => "timeout",
            Self::Cancelled => "cancelled",
            Self::LimitExceeded => "limit_exceeded",
        }
    }
}

/// Outcome of the offline install/build phase.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BuildStatus {
    #[default]
    NotRun,
    Success,
    InstallFailed,
    BuildFailed,
    Timeout,
}

impl BuildStatus {
    /// Stable snake_case wire name, also used by CLI output.
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::NotRun => "not_run",
            Self::Success => "success",
            Self::InstallFailed => "install_failed",
            Self::BuildFailed => "build_failed",
            Self::Timeout => "timeout",
        }
    }
}

/// Outcome of preview packaging. Preview failures never change `success`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PreviewStatus {
    #[default]
    NotRun,
    Success,
    Failed,
    Unavailable,
}

impl PreviewStatus {
    /// Stable snake_case wire name used in private diagnostics and result
    /// mapping.
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::NotRun => "not_run",
            Self::Success => "success",
            Self::Failed => "failed",
            Self::Unavailable => "unavailable",
        }
    }
}

/// Upload/reconciliation state for a finished run's artifacts.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ExportState {
    Pending,
    Uploaded,
    Indexed,
    Failed,
}

/// A named benchmark configuration: task + pinned catalog + selected models.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Arena {
    pub id: String,
    pub name: String,
    pub task_id: String,
    pub task_version: u32,
    /// Public benchmark prompt (rendered task template); safe to publish.
    pub task_prompt: String,
    pub prompt_sha256: String,
    pub catalog_version: Option<String>,
    pub config: serde_json::Value,
    pub status: ArenaStatus,
    pub created_at: String,
    pub started_at: Option<String>,
    pub finished_at: Option<String>,
    pub total_cost_usd: Option<f64>,
    pub error: Option<String>,
}

/// One model × task execution. Mirrors the `runs` table.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Run {
    pub id: String,
    pub arena_id: String,
    pub export_run_id: String,
    pub provider_id: String,
    pub model_id: String,
    /// Effective reasoning level persisted by `create_arena` (the requested
    /// level clamped to the model's declared levels). The worker spec and the
    /// proxy both use this value, so the agent's own clamp is a no-op.
    pub reasoning: String,
    /// Per-run completion cap requested from the provider. The proxy rejects
    /// a `ChatRequest.max_tokens` above this value.
    pub max_output_tokens: u32,
    pub repetition: u32,
    pub attempt: u32,
    pub status: RunStatus,
    pub agent_status: Option<AgentStatus>,
    pub build_status: Option<BuildStatus>,
    pub preview_status: Option<PreviewStatus>,
    pub created_at: String,
    pub started_at: Option<String>,
    pub finished_at: Option<String>,
    pub queue_ms: Option<u64>,
    pub agent_ms: Option<u64>,
    pub install_ms: Option<u64>,
    pub build_ms: Option<u64>,
    pub screenshot_ms: Option<u64>,
    /// Raw statistics `tokens` block (jsonb in Postgres).
    pub tokens: Option<serde_json::Value>,
    pub cost_usd: Option<f64>,
    /// Raw statistics `toolCalls` block plus per-tool details (jsonb).
    pub tool_stats: Option<serde_json::Value>,
    pub error_kind: Option<String>,
    pub error_message: Option<String>,
    pub container_id: Option<String>,
    pub volume_name: Option<String>,
    pub export_state: ExportState,
    pub preview_available: bool,
    pub retry_of: Option<String>,
}

/// Task definition loaded from `arena/tasks/<id>.toml`.
///
/// The dependency tables must contain exact versions only — a range would
/// make the published prompt hash meaningless and break the offline store.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TaskSpec {
    pub id: String,
    pub version: u32,
    pub build_command: Vec<String>,
    pub preview_entry: String,
    #[serde(default = "default_source_max_bytes")]
    pub source_max_bytes: u64,
    #[serde(default)]
    pub dependencies: BTreeMap<String, String>,
    #[serde(default)]
    pub dev_dependencies: BTreeMap<String, String>,
}

fn default_source_max_bytes() -> u64 {
    100 * 1024 * 1024
}

impl TaskSpec {
    /// Hard-fail an invalid task definition at load time, not at run time.
    pub fn validate(&self) -> Result<(), TaskSpecError> {
        if self.id.is_empty() {
            return Err(TaskSpecError::EmptyId);
        }
        if self.version == 0 {
            return Err(TaskSpecError::ZeroVersion);
        }
        if self.build_command.is_empty() || self.build_command[0].trim().is_empty() {
            return Err(TaskSpecError::EmptyBuildCommand);
        }
        if self
            .build_command
            .iter()
            .any(|part| part.contains('\0') || part.contains('\n'))
        {
            return Err(TaskSpecError::InvalidBuildCommand);
        }
        if self.preview_entry.is_empty()
            || self.preview_entry.starts_with('/')
            || self.preview_entry.split('/').any(|p| p == ".." || p == ".")
            || !self.preview_entry.ends_with(".html")
        {
            return Err(TaskSpecError::InvalidPreviewEntry(
                self.preview_entry.clone(),
            ));
        }
        if self.source_max_bytes == 0 {
            return Err(TaskSpecError::ZeroSourceMax);
        }
        if self.dependencies.is_empty() {
            return Err(TaskSpecError::EmptyDependencies);
        }
        validate_dependency_table(&self.dependencies, "dependencies")?;
        validate_dependency_table(&self.dev_dependencies, "devDependencies")?;
        for name in self.dependencies.keys() {
            if self.dev_dependencies.contains_key(name) {
                return Err(TaskSpecError::DuplicateDependency(name.clone()));
            }
        }
        Ok(())
    }

    /// The exact `package.json` block rendered into the prompt.
    ///
    /// `BTreeMap` ordering makes the output stable, which is required for
    /// `prompt_sha256` to be a reproducible benchmark identifier.
    pub fn package_json(&self) -> String {
        let scripts = serde_json::json!({
            "dev": "next dev",
            "build": "next build",
            "start": "next start",
        });
        let package = serde_json::json!({
            "name": self.id,
            "private": true,
            "scripts": scripts,
            "dependencies": self.dependencies,
            "devDependencies": self.dev_dependencies,
        });
        serde_json::to_string_pretty(&package).expect("package.json is serializable")
    }
}

fn validate_dependency_table(
    table: &BTreeMap<String, String>,
    kind: &'static str,
) -> Result<(), TaskSpecError> {
    for (name, version) in table {
        if name.trim().is_empty() {
            return Err(TaskSpecError::EmptyDependencyName);
        }
        if !is_exact_version(version) {
            return Err(TaskSpecError::NonExactVersion {
                name: name.clone(),
                version: version.clone(),
                kind,
            });
        }
    }
    Ok(())
}

/// True only for a concrete `major.minor.patch` version (optional pre-release
/// / build suffix). Ranges, tags and partial versions are rejected.
pub fn is_exact_version(version: &str) -> bool {
    if version.trim() != version || version.is_empty() {
        return false;
    }
    // Strip build metadata and pre-release: `1.2.3+build`, `1.2.3-rc.1`.
    // The suffixes themselves must be non-empty and well-formed enough not to
    // turn a partial version (`1.2.3-`, `1.2.3+`) into a false exact match.
    let without_build = match version.split_once('+') {
        Some((core, build)) if !build.is_empty() && !build.contains('+') => core,
        Some(_) => return false,
        None => version,
    };
    let core = match without_build.split_once('-') {
        Some((core, pre)) if !pre.is_empty() => core,
        Some(_) => return false,
        None => without_build,
    };
    let parts: Vec<&str> = core.split('.').collect();
    parts.len() == 3
        && parts
            .iter()
            .all(|p| !p.is_empty() && p.chars().all(|c| c.is_ascii_digit()))
}

/// Validation failures for a task definition.
#[derive(Debug, Clone, thiserror::Error, PartialEq, Eq)]
pub enum TaskSpecError {
    #[error("task id must not be empty")]
    EmptyId,
    #[error("task version must be at least 1")]
    ZeroVersion,
    #[error("build_command must not be empty")]
    EmptyBuildCommand,
    #[error("build_command entries must not contain NUL or newlines")]
    InvalidBuildCommand,
    #[error("preview_entry must be a relative .html path without `..`: {0}")]
    InvalidPreviewEntry(String),
    #[error("source_max_bytes must be greater than zero")]
    ZeroSourceMax,
    #[error("the dependency table must not be empty")]
    EmptyDependencies,
    #[error("dependency name must not be empty")]
    EmptyDependencyName,
    #[error("{kind} entry {name} = {version:?} is not an exact version")]
    NonExactVersion {
        name: String,
        version: String,
        kind: &'static str,
    },
    #[error("dependency {0} appears in both dependencies and devDependencies")]
    DuplicateDependency(String),
}

/// Worker spec copied to `/work/spec.json` (mode 0600, unlinked on read).
///
/// `model` and `pricing` carry the serialized core values so the worker does
/// not need to re-resolve the catalog; `pricing` is `null` when unknown.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RunSpecFile {
    pub schema_version: u32,
    /// Internal UUID; never the public `runId`.
    pub internal_run_id: String,
    pub export_run_id: String,
    pub arena_id: String,
    pub provider_id: String,
    pub model: serde_json::Value,
    pub reasoning: String,
    pub task: RunSpecTask,
    pub proxy: RunSpecProxy,
    pub limits: RunSpecLimits,
    pub sandbox: RunSpecSandbox,
    pub pricing: Option<serde_json::Value>,
    pub agent_uid: u32,
    pub agent_gid: u32,
}

impl RunSpecFile {
    /// The worker rejects an unknown spec schema instead of guessing fields.
    pub fn validate(&self) -> Result<(), RunSpecError> {
        if self.schema_version != RUN_SPEC_SCHEMA_VERSION {
            return Err(RunSpecError::UnsupportedSchema(self.schema_version));
        }
        if self.proxy.token.is_empty() {
            return Err(RunSpecError::EmptyToken);
        }
        if self.export_run_id.is_empty() || self.internal_run_id.is_empty() {
            return Err(RunSpecError::MissingRunId);
        }
        if self.agent_uid == 0 {
            return Err(RunSpecError::ZeroAgentUid);
        }
        if self.agent_gid == 0 {
            return Err(RunSpecError::ZeroAgentGid);
        }
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RunSpecTask {
    pub id: String,
    pub version: u32,
    pub system_prompt: String,
    pub prompt: String,
    pub prompt_sha256: String,
    /// Exact task pins used by the post-run dependency check. Older specs
    /// deserialize with empty tables so the worker never guesses a version.
    #[serde(default)]
    pub dependencies: BTreeMap<String, String>,
    #[serde(default)]
    pub dev_dependencies: BTreeMap<String, String>,
    /// Optional source cap; the worker uses [`crate::export::DEFAULT_SOURCE_MAX_BYTES`]
    /// when the spec omits it.
    #[serde(default)]
    pub source_max_bytes: Option<u64>,
}

#[derive(Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RunSpecProxy {
    pub socket: String,
    pub token: String,
}

impl std::fmt::Debug for RunSpecProxy {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RunSpecProxy")
            .field("socket", &self.socket)
            .field("token", &"[redacted]")
            .finish()
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RunSpecLimits {
    pub max_turns: u32,
    pub max_output_tokens: u64,
    pub max_history_tokens: Option<u64>,
    pub tool_result_max_bytes: u64,
    pub run_deadline_secs: u64,
    /// Timeout for one agent `run_command` tool call.
    pub command_timeout_secs: u64,
    /// Offline install/build phase timeout (backend `BUILD_TIMEOUT_SECS`).
    #[serde(default = "default_build_timeout_secs")]
    pub build_timeout_secs: u64,
    /// Static preview screenshot timeout.
    #[serde(default = "default_screenshot_timeout_secs")]
    pub screenshot_timeout_secs: u64,
    /// Per-run `/work` soft cap. The worker measures the work root and cancels
    /// the agent when it is exceeded; older specs default to 5 GiB.
    #[serde(default = "default_work_max_bytes")]
    pub work_max_bytes: u64,
}

/// Default per-run `/work` soft cap (plan: 5 GiB, kill on exceed).
pub const DEFAULT_WORK_MAX_BYTES: u64 = 5 * 1024 * 1024 * 1024;

fn default_work_max_bytes() -> u64 {
    DEFAULT_WORK_MAX_BYTES
}

fn default_build_timeout_secs() -> u64 {
    600
}

fn default_screenshot_timeout_secs() -> u64 {
    120
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RunSpecSandbox {
    pub allowed_commands: Vec<String>,
    pub read_file_max_bytes: u64,
    pub write_file_max_bytes: u64,
    pub walk_max_depth: u32,
    pub walk_max_entries: u32,
}

#[derive(Debug, Clone, thiserror::Error, PartialEq, Eq)]
pub enum RunSpecError {
    #[error("unsupported worker spec schema version {0}")]
    UnsupportedSchema(u32),
    #[error("worker spec proxy token must not be empty")]
    EmptyToken,
    #[error("worker spec run ids must not be empty")]
    MissingRunId,
    #[error("worker spec agentUid must not be 0 (refusing to run agent commands as root)")]
    ZeroAgentUid,
    #[error("worker spec agentGid must not be 0 (refusing to run agent commands as root)")]
    ZeroAgentGid,
}

/// Public `result.json` (schema v2). Contains no source, paths or conversation.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ResultV2 {
    pub schema_version: u32,
    pub model: String,
    pub model_id: String,
    pub scenario: String,
    pub run_id: String,
    pub started_at: String,
    pub finished_at: String,
    /// Wall time from agent start to screenshot finish, queue excluded.
    pub duration_ms: u64,
    pub turns_used: u64,
    pub max_turns: u64,
    pub total_tool_calls: u64,
    pub tools_called: Vec<ToolCallCount>,
    pub token_usage: ResultTokenUsage,
    /// `None` means pricing is unknown. Serialized as `null`, never `0`.
    pub cost_usd: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stop_reason: Option<String>,
    pub success: bool,
    pub status: AgentStatus,
    pub errors: Vec<String>,
    pub warnings_count: u32,
    pub agent_status: AgentStatus,
    pub build_status: BuildStatus,
    pub preview_available: bool,
    pub build: ResultBuild,
    pub phases: ResultPhases,
    pub tool_stats: Vec<ToolStat>,
    pub dependency_check: DependencyCheck,
}

impl ResultV2 {
    /// The only definition of success: a completed agent and a good build.
    /// Preview failure is reported as `previewAvailable=false` only.
    pub fn compute_success(agent: AgentStatus, build: BuildStatus) -> bool {
        agent == AgentStatus::Completed && build == BuildStatus::Success
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ToolCallCount {
    pub name: String,
    pub count: u64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ResultTokenUsage {
    pub prompt: u64,
    pub completion: u64,
    pub total: u64,
    pub cache_read_tokens: Option<u64>,
    pub cache_write_tokens: Option<u64>,
    pub cache_hit_rate: Option<f64>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ResultBuild {
    pub install_ms: u64,
    pub build_ms: u64,
    pub exit_code: Option<i32>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ResultPhases {
    pub queue_ms: u64,
    pub agent_ms: u64,
    pub install_ms: u64,
    pub build_ms: u64,
    pub screenshot_ms: u64,
    pub total_ms: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ToolStat {
    pub name: String,
    pub calls: u64,
    pub ok: u64,
    pub failed: u64,
    pub duration_ms_total: u64,
    pub duration_ms_max: u64,
    pub errors: Vec<ToolErrorSample>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ToolErrorSample {
    pub message: String,
    pub count: u64,
}

/// Post-run comparison of the produced `package.json` with the task pins.
///
/// A metric, not a hard failure: the build is the hard signal.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DependencyCheck {
    pub missing: Vec<String>,
    pub extra: Vec<String>,
    pub wrong_versions: Vec<WrongVersion>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WrongVersion {
    pub name: String,
    pub expected: String,
    pub actual: String,
}

/// Public `arena/index.json`, matching the display `ArenaIndexSchema` and
/// additionally carrying the arena-specific optional fields.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct IndexV2 {
    pub generated_at: String,
    pub runs: Vec<IndexRunV2>,
}

/// One scenario run (all models) in the public index.
///
/// `scenarioTs` is required by the display schema and is the public run id
/// (`<scenario>_<timestamp>`); see [`scenario_ts_from_run_id`].
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct IndexRunV2 {
    pub scenario_ts: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub scenario: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub synced_at: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stale: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sync_attempts: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sync_error: Option<String>,
    /// Public benchmark definition; not source code.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub task_prompt: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub prompt_sha256: Option<String>,
    pub models: Vec<IndexModelV2>,
}

impl IndexRunV2 {
    /// Build an index entry from a public run id, deriving `scenarioTs` and
    /// the scenario name. Returns `None` when the id has no valid timestamp.
    pub fn for_run(run_id: &str) -> Option<Self> {
        let scenario_ts = scenario_ts_from_run_id(run_id)?;
        let scenario = scenario_from_run_id(run_id).map(str::to_string);
        Some(Self {
            scenario_ts,
            scenario,
            ..Self::default()
        })
    }
}

/// One model's entry inside an [`IndexRunV2`].
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct IndexModelV2 {
    pub model: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model_id: Option<String>,
    /// Raw `provider/model` directory (may contain `/`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub dir: Option<String>,
    /// URL-safe form of `dir` (`provider~model`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub slug: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub started_at: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ended_at: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub status: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub turns: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tokens_in: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tokens_out: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cost: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub duration_ms: Option<u64>,
    /// Written by the judge only; publication/reindex preserve an existing
    /// value when a new result has no score.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub judge_score: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub success: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub build_status: Option<BuildStatus>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub preview_available: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub agent_status: Option<AgentStatus>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool_calls_failed: Option<u64>,
}

/// Public `arena/stats.json`, matching the display `ArenaStatsSchema`.
///
/// `cost` and `tps` are always present (possibly empty); `observability` is
/// optional and omitted when no producer supplies it.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ArenaStatsV2 {
    pub generated_at: String,
    pub cost: Vec<ArenaCostEntry>,
    pub tps: Vec<ArenaTpsEntry>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub observability: Option<serde_json::Value>,
}

/// Per-model cost aggregate in `arena/stats.json` (camelCase contract).
///
/// Unknown costs stay `null`: when any run for a model has no price, the
/// aggregate is withheld rather than reporting a partial sum as the total.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ArenaCostEntry {
    pub model: String,
    pub runs: u64,
    pub successes: u64,
    pub success_rate: f64,
    pub total_cost: Option<f64>,
    pub cost_per_success: Option<f64>,
    pub avg_cost_per_run: Option<f64>,
    pub total_tokens: u64,
}

/// Per-model throughput aggregate in `arena/stats.json`.
///
/// The display contract spells these fields in snake_case; unknown values are
/// omitted instead of serialized as zero.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ArenaTpsEntry {
    pub model_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub provider_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub avg_tps: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_tps: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub avg_cache_hit_rate: Option<f64>,
    pub run_count: u64,
}

/// Preview bucket marker, written after `preview.tar.gz`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PreviewManifest {
    pub schema_version: u32,
    pub run_id: String,
    /// Raw `provider/model` directory.
    pub model: String,
    pub task: String,
    pub static_export: bool,
    pub entry: String,
    pub routes: Vec<String>,
    pub built_at: String,
    pub build: PreviewBuild,
    /// SHA-256 over the sorted unbuilt source tree (same exclusions as
    /// `source.tar.gz`); never build output.
    pub source_sha256: String,
    /// SHA-256 of `preview.tar.gz`.
    pub preview_sha256: String,
    /// Compressed `preview.tar.gz` size.
    pub size_bytes: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PreviewBuild {
    pub status: BuildStatus,
    pub exit_code: Option<i32>,
    pub build_ms: u64,
}

/// Display rule: `openai/gpt-5.5` → `openai~gpt-5.5`.
pub fn model_slug(dir: &str) -> String {
    dir.replace('/', "~")
}

/// The scenario part of `<scenario>_<timestamp>`; scenario names may contain
/// underscores, so only the final segment is the timestamp.
pub fn scenario_from_run_id(run_id: &str) -> Option<&str> {
    let (scenario, timestamp) = run_id.rsplit_once('_')?;
    if scenario.is_empty() || !valid_run_timestamp(timestamp) {
        return None;
    }
    Some(scenario)
}

/// Validate a run id and return its `scenarioTs` value.
///
/// The display contract's `scenarioTs` is the run id itself (it parses the
/// epoch back out of the trailing timestamp). We validate that timestamp
/// before publishing so an index entry can never carry an unparseable id.
pub fn scenario_ts_from_run_id(run_id: &str) -> Option<String> {
    scenario_from_run_id(run_id)?;
    Some(run_id.to_string())
}

/// Format used by run ids: `YYYY-MM-DDTHH-MM-SS-mmmZ`.
fn valid_run_timestamp(ts: &str) -> bool {
    let bytes = ts.as_bytes();
    if bytes.len() != 24 {
        return false;
    }
    let digits_at = [
        0usize, 1, 2, 3, 5, 6, 8, 9, 11, 12, 14, 15, 17, 18, 20, 21, 22,
    ];
    let dash_at = [4usize, 7, 13, 16, 19];
    if !digits_at.iter().all(|&i| bytes[i].is_ascii_digit())
        || !dash_at.iter().all(|&i| bytes[i] == b'-')
        || bytes[10] != b'T'
        || bytes[23] != b'Z'
    {
        return false;
    }
    let number = |start: usize, end: usize| -> u32 {
        ts[start..end]
            .parse()
            .expect("structurally numeric timestamp")
    };
    let (year, month, day) = (number(0, 4), number(5, 7), number(8, 10));
    let (hour, minute, second) = (number(11, 13), number(14, 16), number(17, 19));
    let leap = year % 4 == 0 && (year % 100 != 0 || year % 400 == 0);
    let days_in_month = match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 if leap => 29,
        2 => 28,
        _ => return false,
    };
    (1970..=9999).contains(&year)
        && (1..=12).contains(&month)
        && (1..=days_in_month).contains(&day)
        && hour < 24
        && minute < 60
        && second < 60
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn status_wire_names_are_stable() {
        let json = serde_json::to_string(&AgentStatus::LimitExceeded).unwrap();
        assert_eq!(json, "\"limit_exceeded\"");
        assert_eq!(
            serde_json::to_string(&BuildStatus::InstallFailed).unwrap(),
            "\"install_failed\""
        );
        assert_eq!(
            serde_json::to_string(&PreviewStatus::Unavailable).unwrap(),
            "\"unavailable\""
        );
    }

    #[test]
    fn run_id_helpers_match_display_rules() {
        let id = "website_2026-12-01T12-00-00-000Z";
        assert_eq!(
            scenario_ts_from_run_id(id).as_deref(),
            Some("website_2026-12-01T12-00-00-000Z")
        );
        assert_eq!(scenario_from_run_id(id), Some("website"));
        assert_eq!(
            scenario_from_run_id("website_3d_2026-12-01T12-00-00-000Z"),
            Some("website_3d")
        );
        assert!(scenario_ts_from_run_id("website").is_none());
        assert!(scenario_ts_from_run_id("website_2026-13-01T12-00-00-000Z").is_none());
        assert!(scenario_ts_from_run_id("website_2026-12-01T12:00:00.000Z").is_none());
        assert!(scenario_ts_from_run_id("website_2026-02-29T12-00-00-000Z").is_none());
        assert!(scenario_ts_from_run_id("website_2024-02-29T12-00-00-000Z").is_some());
        assert!(scenario_ts_from_run_id("website_2026-04-31T12-00-00-000Z").is_none());
        assert!(scenario_ts_from_run_id("website_2026-01-32T12-00-00-000Z").is_none());
        assert!(scenario_ts_from_run_id("website_2026-12-01T24-00-00-000Z").is_none());
    }

    #[test]
    fn index_entry_emits_required_scenario_ts() {
        let run = IndexRunV2::for_run("website_2026-12-01T12-00-00-000Z").unwrap();
        assert_eq!(run.scenario.as_deref(), Some("website"));
        let value = serde_json::to_value(&run).unwrap();
        assert_eq!(value["scenarioTs"], "website_2026-12-01T12-00-00-000Z");
    }

    #[test]
    fn exact_versions_reject_ranges() {
        assert!(is_exact_version("16.4.6"));
        assert!(is_exact_version("0.187.0"));
        assert!(is_exact_version("1.2.3-rc.1"));
        assert!(is_exact_version("1.2.3-rc-1"));
        assert!(is_exact_version("1.2.3+build.5"));
        assert!(is_exact_version("1.2.3-rc.1+build.5"));
        assert!(!is_exact_version("^16.4.6"));
        assert!(!is_exact_version("~16.4.6"));
        assert!(!is_exact_version(">=16.4.6"));
        assert!(!is_exact_version("16.x"));
        assert!(!is_exact_version("latest"));
        assert!(!is_exact_version("16.4"));
        assert!(!is_exact_version("1.2.3-"));
        assert!(!is_exact_version("1.2.3+"));
        assert!(!is_exact_version("1.2.3-rc.1+"));
        assert!(!is_exact_version("1.2.3+build+extra"));
    }

    #[test]
    fn model_slug_replaces_every_slash() {
        assert_eq!(model_slug("openai/gpt-5.5"), "openai~gpt-5.5");
        assert_eq!(model_slug("a/b/c"), "a~b~c");
    }

    #[test]
    fn success_requires_completed_agent_and_successful_build() {
        assert!(ResultV2::compute_success(
            AgentStatus::Completed,
            BuildStatus::Success
        ));
        assert!(!ResultV2::compute_success(
            AgentStatus::Completed,
            BuildStatus::BuildFailed
        ));
        assert!(!ResultV2::compute_success(
            AgentStatus::Error,
            BuildStatus::Success
        ));
    }

    #[test]
    fn unknown_cost_serializes_as_null() {
        let usage = ResultTokenUsage {
            prompt: 1,
            completion: 2,
            total: 3,
            cache_read_tokens: None,
            cache_write_tokens: None,
            cache_hit_rate: None,
        };
        let value = serde_json::to_value(usage).unwrap();
        assert!(value.get("cacheReadTokens").is_some());
        assert!(value["cacheReadTokens"].is_null());
    }

    #[test]
    fn run_spec_task_dependency_metadata_is_backward_compatible() {
        let task: RunSpecTask = serde_json::from_value(serde_json::json!({
            "id": "website",
            "version": 1,
            "systemPrompt": "system",
            "prompt": "prompt",
            "promptSha256": "sha"
        }))
        .unwrap();
        assert!(task.dependencies.is_empty());
        assert!(task.dev_dependencies.is_empty());
        assert_eq!(task.source_max_bytes, None);

        let task: RunSpecTask = serde_json::from_value(serde_json::json!({
            "id": "website",
            "version": 1,
            "systemPrompt": "system",
            "prompt": "prompt",
            "promptSha256": "sha",
            "dependencies": {"next": "16.4.6"},
            "devDependencies": {"@types/node": "24.19.4"},
            "sourceMaxBytes": 1024
        }))
        .unwrap();
        assert_eq!(
            task.dependencies.get("next").map(String::as_str),
            Some("16.4.6")
        );
        assert_eq!(task.source_max_bytes, Some(1024));
    }

    #[test]
    fn run_spec_limits_default_build_and_screenshot_timeouts() {
        let limits: RunSpecLimits = serde_json::from_value(serde_json::json!({
            "maxTurns": 5,
            "maxOutputTokens": 1024,
            "maxHistoryTokens": null,
            "toolResultMaxBytes": 8192,
            "runDeadlineSecs": 900,
            "commandTimeoutSecs": 90
        }))
        .unwrap();
        assert_eq!(limits.build_timeout_secs, 600);
        assert_eq!(limits.screenshot_timeout_secs, 120);
        assert_eq!(limits.work_max_bytes, 5 * 1024 * 1024 * 1024);
        let explicit: RunSpecLimits = serde_json::from_value(serde_json::json!({
            "maxTurns": 5,
            "maxOutputTokens": 1024,
            "maxHistoryTokens": null,
            "toolResultMaxBytes": 8192,
            "runDeadlineSecs": 900,
            "commandTimeoutSecs": 90,
            "buildTimeoutSecs": 42,
            "screenshotTimeoutSecs": 7,
            "workMaxBytes": 4096
        }))
        .unwrap();
        assert_eq!(explicit.build_timeout_secs, 42);
        assert_eq!(explicit.screenshot_timeout_secs, 7);
        assert_eq!(explicit.work_max_bytes, 4096);
    }

    #[test]
    fn worker_spec_debug_never_prints_the_run_token() {
        let proxy = RunSpecProxy {
            socket: "/run/arena/llm.sock".into(),
            token: "run-token-value".into(),
        };
        let debug = format!("{proxy:?}");
        assert!(debug.contains("/run/arena/llm.sock"));
        assert!(!debug.contains("run-token-value"));
        assert!(debug.contains("redacted"));
    }

    #[test]
    fn reasoning_clamps_to_the_nearest_declared_level() {
        let levels = vec!["high".to_string(), "max".to_string()];
        assert_eq!(clamp_reasoning("medium", Some(&levels)), "high");
        assert_eq!(clamp_reasoning("off", Some(&levels)), "high");
        assert_eq!(clamp_reasoning("max", Some(&levels)), "max");
    }

    #[test]
    fn reasoning_without_a_declaration_is_unchanged() {
        assert_eq!(clamp_reasoning("medium", None), "medium");
        assert_eq!(clamp_reasoning("medium", Some(&[])), "medium");
    }

    #[test]
    fn reasoning_with_unknown_levels_is_unchanged() {
        let unknown = vec!["turbo".to_string(), "ultra".to_string()];
        assert_eq!(clamp_reasoning("medium", Some(&unknown)), "medium");
        assert_eq!(clamp_reasoning("turbo", Some(&unknown)), "turbo");
        let mixed = vec!["turbo".to_string(), "high".to_string()];
        assert_eq!(clamp_reasoning("medium", Some(&mixed)), "high");
        assert_eq!(
            clamp_reasoning("unknown-request", Some(&mixed)),
            "unknown-request"
        );
    }
}
