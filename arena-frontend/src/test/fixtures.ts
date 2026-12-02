import type {
  ArenaDetail,
  ArenaSummary,
  ArtifactManifest,
  CatalogResponse,
  HealthResponse,
  ResultV2,
  RunDetail,
  RunRow,
  TaskSummary,
} from "@/api/types";

export const TEST_TOKEN = "test-token-123";

export function healthResponse(
  overrides: Partial<HealthResponse> = {},
): HealthResponse {
  return {
    status: "ok",
    startedAt: "2026-12-01T10:00:00.000Z",
    uptimeMs: 3_600_000,
    queueDepth: 0,
    checks: {
      database: { ok: true },
      publicStore: { ok: true },
      privateStore: { ok: true },
      previewStore: { ok: true },
      llmSocket: { ok: true },
      disk: {
        ok: true,
        usedPercent: 42.5,
        totalBytes: 100_000_000_000,
        availableBytes: 57_500_000_000,
        warnPercent: 80,
      },
    },
    ...overrides,
  };
}

export function arenaSummary(
  overrides: Partial<ArenaSummary> = {},
): ArenaSummary {
  return {
    id: "arena-1",
    name: "Arena one",
    status: "finished",
    createdAt: "2026-12-01T12:00:00.000Z",
    totals: { runs: 2, finished: 2, failed: 0, costUsd: 1.23 },
    ...overrides,
  };
}

export function runRow(overrides: Partial<RunRow> = {}): RunRow {
  return {
    id: "run-1",
    providerId: "openai",
    modelId: "gpt-5",
    reasoning: "high",
    repetition: 1,
    attempt: 1,
    status: "finished",
    agentStatus: "completed",
    buildStatus: "success",
    previewAvailable: true,
    durationMs: 120_000,
    costUsd: 0.42,
    toolCallsFailed: 1,
    ...overrides,
  };
}

export function arenaDetail(
  overrides: Partial<ArenaDetail> = {},
): ArenaDetail {
  return {
    id: "arena-1",
    name: "Arena one",
    task: {
      id: "website",
      version: 1,
      promptSha256:
        "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef",
    },
    status: "finished",
    createdAt: "2026-12-01T12:00:00.000Z",
    totals: { runs: 2, finished: 2, failed: 0, costUsd: 1.23 },
    runs: [
      runRow(),
      runRow({
        id: "run-2",
        providerId: "anthropic",
        modelId: "claude-4",
        reasoning: "medium",
        costUsd: 0.81,
        previewAvailable: false,
        buildStatus: "build_failed",
        agentStatus: "completed",
      }),
    ],
    ...overrides,
  };
}

export function resultV2(overrides: Partial<ResultV2> = {}): ResultV2 {
  return {
    schemaVersion: 2,
    model: "GPT-5",
    modelId: "gpt-5",
    scenario: "website",
    runId: "website_2026-12-01T12-00-00-000Z",
    startedAt: "2026-12-01T12:00:00.000Z",
    finishedAt: "2026-12-01T12:02:00.000Z",
    durationMs: 120_000,
    turnsUsed: 14,
    maxTurns: 80,
    totalToolCalls: 22,
    toolsCalled: [
      { name: "write_file", count: 10 },
      { name: "run_command", count: 12 },
    ],
    tokenUsage: {
      prompt: 1000,
      completion: 2000,
      total: 3000,
      cacheReadTokens: 400,
      cacheWriteTokens: null,
      cacheHitRate: 0.4,
    },
    costUsd: 0.42,
    stopReason: "completed",
    success: true,
    status: "completed",
    errors: ["one tool call failed"],
    warningsCount: 2,
    agentStatus: "completed",
    buildStatus: "success",
    previewAvailable: true,
    build: { installMs: 1000, buildMs: 2000, exitCode: 0 },
    phases: {
      queueMs: 500,
      agentMs: 100_000,
      installMs: 1000,
      buildMs: 2000,
      screenshotMs: 500,
      totalMs: 103_500,
    },
    toolStats: [
      {
        name: "write_file",
        calls: 10,
        ok: 9,
        failed: 1,
        durationMsTotal: 1200,
        durationMsMax: 300,
        errors: [{ message: "permission denied", count: 1 }],
      },
      {
        name: "run_command",
        calls: 12,
        ok: 12,
        failed: 0,
        durationMsTotal: 5000,
        durationMsMax: 900,
        errors: [],
      },
    ],
    dependencyCheck: { missing: [], extra: [], wrongVersions: [] },
    ...overrides,
  };
}

export function runDetail(overrides: Partial<RunDetail> = {}): RunDetail {
  return {
    ...runRow(),
    arenaId: "arena-1",
    result: resultV2(),
    eventsUrl: "/api/arenas/arena-1/events",
    sourceUrl: "/api/runs/run-1/source",
    manifestUrl: "/api/runs/run-1/manifest",
    buildLogUrl: "/api/runs/run-1/log?name=build",
    installLogUrl: "/api/runs/run-1/log?name=install",
    ...overrides,
  };
}

export function artifactManifest(
  overrides: Partial<ArtifactManifest> = {},
): ArtifactManifest {
  return {
    runId: "website_2026-12-01T12-00-00-000Z",
    model: "gpt-5",
    generatedAt: "2026-12-01T12:02:00.000Z",
    entries: [
      {
        path: "src/main.tsx",
        size: 26,
        sha256: "abcdef0123456789abcdef0123456789",
        producedByTool: "write_file",
      },
      {
        path: "README.md",
        size: 12,
        sha256: "1234567890abcdef1234567890abcdef",
      },
    ],
    ...overrides,
  };
}

export function catalogResponse(): CatalogResponse {
  return {
    providers: [
      {
        id: "openai",
        name: "OpenAI",
        models: [
          {
            id: "gpt-5",
            name: "GPT-5",
            family: "gpt",
            context_window: 400_000,
            max_output: 128_000,
            capabilities: {
              tool_call: true,
              reasoning: true,
              prompt_caching: true,
              reasoning_levels: ["low", "medium", "high"],
            },
          },
        ],
      },
      {
        id: "anthropic",
        name: "Anthropic",
        models: [
          {
            id: "claude-4",
            name: "Claude 4",
            family: "claude",
            context_window: 200_000,
            max_output: 64_000,
            capabilities: {
              tool_call: true,
              reasoning: true,
              prompt_caching: true,
            },
          },
        ],
      },
    ],
  };
}

export function tasksResponse(): TaskSummary[] {
  return [
    {
      id: "website",
      version: 1,
      promptSha256:
        "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef",
      dependencies: { next: "16.0.0", react: "19.3.1" },
    },
    {
      id: "dashboard",
      version: 2,
      promptSha256:
        "abcdef0123456789abcdef0123456789abcdef0123456789abcdef0123456789",
      dependencies: {},
    },
  ];
}
