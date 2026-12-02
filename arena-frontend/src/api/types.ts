/**
 * Wire types for the Arena admin API.
 *
 * These mirror `crates/arena/src/api/routes.rs` and `crates/core/src/model.rs`
 * exactly. Most API documents are camelCase, but `ModelInfo`/`Capabilities`
 * are serialized by `lmhub_core` with their Rust field names (snake_case);
 * keep that distinction rather than normalizing it away.
 */

export const REASONING_LEVELS = [
  "off",
  "minimal",
  "low",
  "medium",
  "high",
  "xhigh",
  "max",
] as const;

export type ReasoningLevel = (typeof REASONING_LEVELS)[number];

export type ArenaStatus =
  | "queued"
  | "running"
  | "finished"
  | "failed"
  | "cancelled";

export type RunStatus =
  | "queued"
  | "starting"
  | "running"
  | "finished"
  | "failed"
  | "cancelled";

export type AgentStatus =
  | "completed"
  | "error"
  | "timeout"
  | "cancelled"
  | "limit_exceeded";

export type BuildStatus =
  | "not_run"
  | "success"
  | "install_failed"
  | "build_failed"
  | "timeout";

export interface Totals {
  runs: number;
  finished: number;
  failed: number;
  /** `null` when pricing is unknown; never a partial sum. */
  costUsd: number | null;
}

export interface ArenaTaskRef {
  id: string;
  version: number;
  promptSha256: string;
}

export interface ArenaSummary {
  id: string;
  name: string;
  status: ArenaStatus;
  createdAt: string;
  totals: Totals;
}

export interface ArenaList {
  arenas: ArenaSummary[];
  next: string | null;
}

export interface RunRow {
  id: string;
  providerId: string;
  modelId: string;
  reasoning: string;
  repetition: number;
  attempt: number;
  status: RunStatus;
  agentStatus: AgentStatus | null;
  buildStatus: BuildStatus | null;
  previewAvailable: boolean;
  durationMs: number | null;
  costUsd: number | null;
  toolCallsFailed: number | null;
}

export interface ArenaDetail {
  id: string;
  name: string;
  task: ArenaTaskRef;
  status: ArenaStatus;
  createdAt: string;
  totals: Totals;
  runs: RunRow[];
}

export interface RunDetail extends RunRow {
  arenaId: string;
  result: ResultV2 | null;
  eventsUrl: string;
  sourceUrl: string;
  manifestUrl?: string;
  buildLogUrl?: string;
  installLogUrl?: string;
}

export interface CreateArenaModel {
  providerId: string;
  modelId: string;
  reasoning: ReasoningLevel;
}

export interface CreateArenaRequest {
  name: string;
  taskId: string;
  models: CreateArenaModel[];
  repetitions: number;
  maxCostUsd?: number;
}

export interface CreateArenaResponse {
  arenaId: string;
  runIds: string[];
  requestId: string;
}

export interface CancelArenaResponse {
  arenaId: string;
  status: ArenaStatus;
  requestId: string;
}

export interface RetryArenaResponse {
  arenaId: string;
  runIds: string[];
  requestId: string;
}

export interface TaskSummary {
  id: string;
  version: number;
  promptSha256: string;
  dependencies: Record<string, string>;
}

export interface ModelCapabilities {
  tool_call: boolean;
  reasoning: boolean;
  prompt_caching: boolean;
  reasoning_levels?: ReasoningLevel[];
  reasoning_budget_min?: number;
  reasoning_budget_max?: number;
}

/** Catalog model. Field names are intentionally snake_case (see file header). */
export interface ModelInfo {
  id: string;
  name: string;
  family: string | null;
  context_window: number | null;
  max_output: number | null;
  capabilities: ModelCapabilities;
}

export interface ProviderInfo {
  id: string;
  name: string;
  models: ModelInfo[];
}

export interface CatalogResponse {
  providers: ProviderInfo[];
}

export interface HealthCheck {
  ok: boolean;
}

export interface DiskCheck extends HealthCheck {
  usedPercent?: number;
  totalBytes?: number;
  availableBytes?: number;
  warnPercent: number;
  error?: string;
}

export interface HealthChecks {
  database: HealthCheck;
  publicStore: HealthCheck;
  privateStore: HealthCheck;
  previewStore: HealthCheck;
  llmSocket: HealthCheck;
  disk: DiskCheck;
}

export interface HealthResponse {
  status: "ok" | "unhealthy";
  startedAt: string;
  uptimeMs: number;
  queueDepth: number | null;
  checks: HealthChecks;
}

export interface ToolCallCount {
  name: string;
  count: number;
}

export interface ResultTokenUsage {
  prompt: number;
  completion: number;
  total: number;
  cacheReadTokens: number | null;
  cacheWriteTokens: number | null;
  cacheHitRate: number | null;
}

export interface ResultBuild {
  installMs: number;
  buildMs: number;
  exitCode: number | null;
}

export interface ResultPhases {
  queueMs: number;
  agentMs: number;
  installMs: number;
  buildMs: number;
  screenshotMs: number;
  totalMs: number;
}

export interface ToolErrorSample {
  message: string;
  count: number;
}

export interface ToolStat {
  name: string;
  calls: number;
  ok: number;
  failed: number;
  durationMsTotal: number;
  durationMsMax: number;
  errors: ToolErrorSample[];
}

export interface WrongVersion {
  name: string;
  expected: string;
  actual: string;
}

export interface DependencyCheck {
  missing: string[];
  extra: string[];
  wrongVersions: WrongVersion[];
}

/** Public `result.json` (schema v2). */
export interface ResultV2 {
  schemaVersion: number;
  model: string;
  modelId: string;
  scenario: string;
  runId: string;
  startedAt: string;
  finishedAt: string;
  durationMs: number;
  turnsUsed: number;
  maxTurns: number;
  totalToolCalls: number;
  toolsCalled: ToolCallCount[];
  tokenUsage: ResultTokenUsage;
  costUsd: number | null;
  stopReason?: string;
  success: boolean;
  status: AgentStatus;
  errors: string[];
  warningsCount: number;
  agentStatus: AgentStatus;
  buildStatus: BuildStatus;
  previewAvailable: boolean;
  build: ResultBuild;
  phases: ResultPhases;
  toolStats: ToolStat[];
  dependencyCheck: DependencyCheck;
}

export interface ManifestEntry {
  path: string;
  size: number;
  sha256: string;
  producedByTool?: string;
}

export interface ArtifactManifest {
  runId: string;
  model: string;
  generatedAt: string;
  entries: ManifestEntry[];
}

export interface SourceFileResponse {
  path: string;
  sizeBytes: number;
  content: string;
}

export interface ReindexResponse {
  requestId: string;
  generatedAt: string;
  resultCount: number;
  skipped: string[];
  indexRuns: number;
  statsModels: number;
  indexKey: string;
  statsKey: string;
}

export interface ArenaUpdatedEvent {
  type: "arena.updated";
  arenaId: string;
  status: ArenaStatus;
  totals: { runs: number; finished: number };
}

export interface RunUpdatedEvent {
  type: "run.updated";
  runId: string;
  arenaId: string;
  status: RunStatus;
  agentStatus: AgentStatus | null;
  buildStatus: BuildStatus | null;
  previewAvailable: boolean;
}

export interface RunLogEvent {
  type: "run.log";
  runId: string;
  line: string;
}

export interface RunFinishedEvent {
  type: "run.finished";
  runId: string;
  status: RunStatus;
}

export type ArenaEvent =
  | ArenaUpdatedEvent
  | RunUpdatedEvent
  | RunLogEvent
  | RunFinishedEvent;
