import { useEffect, useRef, useState } from "react";
import { eventsPath } from "@/api/client";
import { connectSse, parseArenaEvent } from "@/api/sse";
import type { ArenaEvent } from "@/api/types";
import { useAuth } from "@/auth/AuthContext";

export type LiveMode = "connecting" | "live" | "polling";

export interface RunLogLine {
  runId: string;
  line: string;
  at: number;
}

export interface UseArenaLiveOptions {
  arenaId: string;
  enabled?: boolean;
  /**
   * Re-fetch the authoritative arena document. Must be safe to call often and
   * should reject when the refresh fails so `onRefreshError` can fire.
   */
  onRefresh: () => void | Promise<void>;
  /**
   * Called when a background refresh (polling or event-driven) fails. The
   * page should surface that the visible snapshot may be stale.
   */
  onRefreshError?: (error: unknown) => void;
  onEvent?: (event: ArenaEvent) => void;
  /** Polling fallback cadence while SSE is unavailable. */
  pollIntervalMs?: number;
  /** First reconnect delay; doubles on each consecutive failure. */
  reconnectBaseMs?: number;
  reconnectMaxMs?: number;
}

export interface UseArenaLiveResult {
  mode: LiveMode;
  logs: RunLogLine[];
}

const DEFAULT_POLL_MS = 2000;
const DEFAULT_RECONNECT_MS = 1000;
const DEFAULT_RECONNECT_MAX_MS = 15000;
const MAX_LOG_LINES = 200;

/**
 * Live arena updates: SSE first, polling as soon as the stream fails.
 *
 * The token travels in the fetch `Authorization` header (EventSource cannot do
 * that). Every effect run owns its controller and timers, so navigation or
 * logout aborts the stream and stops polling without a stray state update.
 */
export function useArenaLive({
  arenaId,
  enabled = true,
  onRefresh,
  onRefreshError,
  onEvent,
  pollIntervalMs = DEFAULT_POLL_MS,
  reconnectBaseMs = DEFAULT_RECONNECT_MS,
  reconnectMaxMs = DEFAULT_RECONNECT_MAX_MS,
}: UseArenaLiveOptions): UseArenaLiveResult {
  const { token } = useAuth();
  const [mode, setMode] = useState<LiveMode>("connecting");
  const [logs, setLogs] = useState<RunLogLine[]>([]);
  const refreshRef = useRef(onRefresh);
  const refreshErrorRef = useRef(onRefreshError);
  const eventRef = useRef(onEvent);
  refreshRef.current = onRefresh;
  refreshErrorRef.current = onRefreshError;
  eventRef.current = onEvent;

  useEffect(() => {
    setLogs([]);
    if (!enabled || !token) {
      setMode("connecting");
      return;
    }

    let disposed = false;
    let controller: AbortController | null = null;
    let reconnectTimer: number | undefined;
    let pollTimer: number | undefined;
    let refreshTimer: number | undefined;
    let pollInFlight = false;
    let attempt = 0;
    let serverRetryMs: number | undefined;

    const stopPolling = () => {
      if (pollTimer !== undefined) {
        window.clearInterval(pollTimer);
        pollTimer = undefined;
      }
    };

    const runRefresh = async () => {
      try {
        await refreshRef.current();
      } catch (cause) {
        if (!disposed) {
          refreshErrorRef.current?.(cause);
        }
      }
    };

    const pollOnce = async () => {
      if (disposed || pollInFlight) {
        return;
      }
      pollInFlight = true;
      try {
        await runRefresh();
      } finally {
        pollInFlight = false;
      }
    };

    const startPolling = () => {
      if (disposed) {
        return;
      }
      setMode("polling");
      if (pollTimer !== undefined) {
        return;
      }
      void pollOnce();
      pollTimer = window.setInterval(() => {
        void pollOnce();
      }, Math.max(50, pollIntervalMs));
    };

    const scheduleRefresh = () => {
      if (disposed || refreshTimer !== undefined) {
        return;
      }
      refreshTimer = window.setTimeout(() => {
        refreshTimer = undefined;
        void runRefresh();
      }, 100);
    };

    const scheduleReconnect = () => {
      if (disposed) {
        return;
      }
      startPolling();
      const base = serverRetryMs ?? reconnectBaseMs;
      const delay = Math.min(
        Math.max(50, reconnectMaxMs),
        Math.max(50, base) * 2 ** Math.min(attempt, 5),
      );
      attempt += 1;
      reconnectTimer = window.setTimeout(() => {
        reconnectTimer = undefined;
        void connect();
      }, delay);
    };

    async function connect(): Promise<void> {
      if (disposed || !token) {
        return;
      }
      controller = new AbortController();
      try {
        await connectSse(eventsPath(arenaId), {
          token,
          signal: controller.signal,
          onOpen: () => {
            if (disposed) {
              return;
            }
            attempt = 0;
            stopPolling();
            setMode("live");
          },
          onRetry: (retryMs) => {
            serverRetryMs = retryMs;
          },
          onFrame: (frame) => {
            const event = parseArenaEvent(frame.data);
            if (!event || disposed) {
              return;
            }
            if (event.type === "run.log") {
              setLogs((previous) => {
                const next = [
                  ...previous,
                  { runId: event.runId, line: event.line, at: Date.now() },
                ];
                return next.length > MAX_LOG_LINES
                  ? next.slice(next.length - MAX_LOG_LINES)
                  : next;
              });
              return;
            }
            eventRef.current?.(event);
            scheduleRefresh();
          },
        });
        // A clean close is still an interruption for a live arena.
        scheduleReconnect();
      } catch {
        if (disposed || controller.signal.aborted) {
          return;
        }
        scheduleReconnect();
      }
    }

    void connect();

    return () => {
      disposed = true;
      controller?.abort();
      if (reconnectTimer !== undefined) {
        window.clearTimeout(reconnectTimer);
      }
      if (refreshTimer !== undefined) {
        window.clearTimeout(refreshTimer);
      }
      stopPolling();
    };
  }, [
    arenaId,
    token,
    enabled,
    pollIntervalMs,
    reconnectBaseMs,
    reconnectMaxMs,
  ]);

  return { mode, logs };
}
