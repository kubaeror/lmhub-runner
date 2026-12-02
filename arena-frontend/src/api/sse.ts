import { ApiError, handleUnauthorized } from "./client";
import type {
  AgentStatus,
  ArenaEvent,
  ArenaStatus,
  BuildStatus,
  RunStatus,
} from "./types";

export interface SseFrame {
  event: string;
  data: string;
  id?: string;
  retry?: number;
}

export interface ConnectSseOptions {
  token: string;
  signal: AbortSignal;
  onOpen?: () => void;
  onFrame: (frame: SseFrame) => void;
  onRetry?: (retryMs: number) => void;
}

function nextFrame(buffer: string): { frame: string; rest: string } | null {
  const match = /\r\n\r\n|\n\n|\r\r/.exec(buffer);
  if (!match || match.index === undefined) {
    return null;
  }
  return {
    frame: buffer.slice(0, match.index),
    rest: buffer.slice(match.index + match[0].length),
  };
}

function parseFrame(raw: string): {
  event: string;
  data: string;
  id?: string;
  retry?: number;
} | null {
  let event = "message";
  let id: string | undefined;
  let retry: number | undefined;
  const dataLines: string[] = [];
  for (const line of raw.split(/\r\n|\n|\r/)) {
    if (line.length === 0 || line.startsWith(":")) {
      continue;
    }
    const separator = line.indexOf(":");
    const field = separator === -1 ? line : line.slice(0, separator);
    let value = separator === -1 ? "" : line.slice(separator + 1);
    if (value.startsWith(" ")) {
      value = value.slice(1);
    }
    switch (field) {
      case "event":
        event = value || "message";
        break;
      case "data":
        dataLines.push(value);
        break;
      case "id":
        id = value;
        break;
      case "retry": {
        const parsed = Number.parseInt(value, 10);
        if (Number.isFinite(parsed) && parsed >= 0) {
          retry = parsed;
        }
        break;
      }
      default:
        // Unknown fields are ignored per the SSE specification.
        break;
    }
  }
  if (dataLines.length === 0) {
    return retry === undefined ? null : { event, data: "", id, retry };
  }
  return { event, data: dataLines.join("\n"), id, retry };
}

/**
 * Consume an SSE endpoint with `fetch` so the bearer header is sent.
 * `EventSource` cannot attach an Authorization header, so it is not used.
 *
 * The promise resolves when the server closes the stream and rejects on
 * network/protocol errors; the caller owns reconnection and backoff.
 */
export async function connectSse(
  url: string,
  options: ConnectSseOptions,
): Promise<void> {
  const headers = new Headers({
    Accept: "text/event-stream",
    Authorization: `Bearer ${options.token}`,
    "Cache-Control": "no-cache",
  });
  const response = await fetch(url, {
    method: "GET",
    headers,
    signal: options.signal,
    cache: "no-store",
    credentials: "omit",
  });
  if (response.status === 401) {
    handleUnauthorized();
    throw new ApiError("Session expired; sign in again", {
      status: 401,
      code: "unauthorized",
    });
  }
  if (!response.ok) {
    throw new ApiError(`Live updates unavailable (HTTP ${response.status})`, {
      status: response.status,
      code: "sse_error",
    });
  }
  if (!response.body) {
    throw new ApiError("Live updates unavailable (empty stream)", {
      status: response.status,
      code: "sse_error",
    });
  }
  options.onOpen?.();

  const reader = response.body.getReader();
  const decoder = new TextDecoder();
  let buffer = "";
  try {
    for (;;) {
      const { done, value } = await reader.read();
      if (done) {
        break;
      }
      buffer += decoder.decode(value, { stream: true });
      for (;;) {
        const next = nextFrame(buffer);
        if (!next) {
          break;
        }
        buffer = next.rest;
        const frame = parseFrame(next.frame);
        if (!frame) {
          continue;
        }
        if (frame.retry !== undefined) {
          options.onRetry?.(frame.retry);
        }
        if (frame.data.length > 0) {
          options.onFrame(frame);
        }
      }
    }
    buffer += decoder.decode();
    // A final frame without a trailing blank line is not dispatched, matching
    // the SSE specification and avoiding partial JSON.
  } finally {
    reader.releaseLock();
  }
  if (!options.signal.aborted) {
    throw new Error("SSE stream closed");
  }
}

function isRecord(value: unknown): value is Record<string, unknown> {
  return typeof value === "object" && value !== null && !Array.isArray(value);
}

const ARENA_STATUSES: readonly ArenaStatus[] = [
  "queued",
  "running",
  "finished",
  "failed",
  "cancelled",
];

const RUN_STATUSES: readonly RunStatus[] = [
  "queued",
  "starting",
  "running",
  "finished",
  "failed",
  "cancelled",
];

const AGENT_STATUSES: readonly AgentStatus[] = [
  "completed",
  "error",
  "timeout",
  "cancelled",
  "limit_exceeded",
];

const BUILD_STATUSES: readonly BuildStatus[] = [
  "not_run",
  "success",
  "install_failed",
  "build_failed",
  "timeout",
];

function isArenaStatus(value: unknown): value is ArenaStatus {
  return typeof value === "string" && ARENA_STATUSES.includes(value as ArenaStatus);
}

function isRunStatus(value: unknown): value is RunStatus {
  return typeof value === "string" && RUN_STATUSES.includes(value as RunStatus);
}

function isAgentStatus(value: unknown): value is AgentStatus {
  return typeof value === "string" && AGENT_STATUSES.includes(value as AgentStatus);
}

function isBuildStatus(value: unknown): value is BuildStatus {
  return typeof value === "string" && BUILD_STATUSES.includes(value as BuildStatus);
}

/** Parse and minimally validate an SSE `data:` payload. */
export function parseArenaEvent(raw: string): ArenaEvent | null {
  let value: unknown;
  try {
    value = JSON.parse(raw);
  } catch {
    return null;
  }
  if (!isRecord(value) || typeof value.type !== "string") {
    return null;
  }
  switch (value.type) {
    case "arena.updated": {
      const totals = value.totals;
      if (
        typeof value.arenaId !== "string" ||
        !isArenaStatus(value.status) ||
        !isRecord(totals) ||
        typeof totals.runs !== "number" ||
        typeof totals.finished !== "number"
      ) {
        return null;
      }
      return {
        type: "arena.updated",
        arenaId: value.arenaId,
        status: value.status,
        totals: { runs: totals.runs, finished: totals.finished },
      };
    }
    case "run.updated": {
      const agentStatus = value.agentStatus;
      const buildStatus = value.buildStatus;
      if (
        typeof value.runId !== "string" ||
        typeof value.arenaId !== "string" ||
        !isRunStatus(value.status) ||
        !(agentStatus === null || isAgentStatus(agentStatus)) ||
        !(buildStatus === null || isBuildStatus(buildStatus)) ||
        typeof value.previewAvailable !== "boolean"
      ) {
        return null;
      }
      return {
        type: "run.updated",
        runId: value.runId,
        arenaId: value.arenaId,
        status: value.status,
        agentStatus,
        buildStatus,
        previewAvailable: value.previewAvailable,
      };
    }
    case "run.log":
      if (typeof value.runId !== "string" || typeof value.line !== "string") {
        return null;
      }
      return { type: "run.log", runId: value.runId, line: value.line };
    case "run.finished":
      if (typeof value.runId !== "string" || !isRunStatus(value.status)) {
        return null;
      }
      return { type: "run.finished", runId: value.runId, status: value.status };
    default:
      return null;
  }
}
