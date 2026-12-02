import { useCallback, useEffect, useRef, useState } from "react";
import { Link, useParams } from "react-router";
import { cancelArena, getArena, retryArena } from "@/api/client";
import type { ArenaDetail } from "@/api/types";
import { useArenaLive, type LiveMode } from "@/hooks/useArenaLive";
import { PreviewBadge, StatusBadge } from "@/components/StatusBadge";
import {
  Button,
  Card,
  CardHeader,
  ConfirmDialog,
  EmptyState,
  ErrorState,
  InlineAlert,
  LoadingState,
  PageHeader,
  Stat,
  cn,
} from "@/components/ui";
import { errorMessage } from "@/utils/errors";
import {
  formatCost,
  formatDateTime,
  formatDuration,
  shortId,
} from "@/utils/format";

function liveLabel(mode: LiveMode): string {
  switch (mode) {
    case "live":
      return "Live";
    case "polling":
      return "Polling fallback";
    case "connecting":
    default:
      return "Connecting…";
  }
}

function LiveIndicator({ mode }: { mode: LiveMode }) {
  return (
    <span
      className={cn(
        "inline-flex items-center gap-1.5 rounded-full px-2.5 py-1 text-xs font-medium ring-1 ring-inset",
        mode === "live"
          ? "bg-emerald-50 text-emerald-700 ring-emerald-200"
          : mode === "polling"
            ? "bg-amber-50 text-amber-800 ring-amber-200"
            : "bg-slate-100 text-slate-600 ring-slate-200",
      )}
      data-testid="live-mode"
      title={
        mode === "polling"
          ? "SSE is unavailable; refreshing the arena every 2 seconds."
          : mode === "live"
            ? "Connected to the arena event stream."
            : "Opening the arena event stream."
      }
    >
      <span
        className={cn(
          "size-1.5 rounded-full",
          mode === "live"
            ? "bg-emerald-500"
            : mode === "polling"
              ? "bg-amber-500"
              : "animate-pulse bg-slate-400",
        )}
      />
      {liveLabel(mode)}
    </span>
  );
}

type ConfirmKind = "cancel" | "retry" | null;
type LoadResult = { ok: true } | { ok: false; error: unknown };

export interface ArenaDetailPageProps {
  /** Tests shorten the fallback polling cadence; production keeps 2 s. */
  pollIntervalMs?: number;
}

export function ArenaDetailPage({ pollIntervalMs }: ArenaDetailPageProps) {
  const { id } = useParams();
  const arenaId = id ?? "";
  const [arena, setArena] = useState<ArenaDetail | null>(null);
  const [loading, setLoading] = useState(true);
  const [initialError, setInitialError] = useState<string | null>(null);
  const [refreshError, setRefreshError] = useState<string | null>(null);
  const [actionError, setActionError] = useState<string | null>(null);
  const [notice, setNotice] = useState<string | null>(null);
  const [confirmKind, setConfirmKind] = useState<ConfirmKind>(null);
  const [actionPending, setActionPending] = useState(false);
  const aliveRef = useRef(true);
  const sequenceRef = useRef(0);
  const arenaRef = useRef<ArenaDetail | null>(null);

  useEffect(() => {
    aliveRef.current = true;
    return () => {
      aliveRef.current = false;
    };
  }, []);

  const load = useCallback(
    async (showLoading: boolean): Promise<LoadResult> => {
      if (!arenaId) {
        return { ok: false, error: new Error("Missing arena id.") };
      }
      const sequence = sequenceRef.current + 1;
      sequenceRef.current = sequence;
      if (showLoading) {
        setLoading(true);
        setInitialError(null);
      }
      try {
        const next = await getArena(arenaId);
        if (!aliveRef.current || sequenceRef.current !== sequence) {
          return { ok: true };
        }
        arenaRef.current = next;
        setArena(next);
        setInitialError(null);
        setRefreshError(null);
        return { ok: true };
      } catch (cause) {
        if (!aliveRef.current || sequenceRef.current !== sequence) {
          return { ok: true };
        }
        const message = errorMessage(cause);
        if (arenaRef.current) {
          setRefreshError(message);
        } else {
          setInitialError(message);
        }
        return { ok: false, error: cause };
      } finally {
        if (aliveRef.current && sequenceRef.current === sequence && showLoading) {
          setLoading(false);
        }
      }
    },
    [arenaId],
  );

  useEffect(() => {
    sequenceRef.current += 1;
    arenaRef.current = null;
    setArena(null);
    setInitialError(null);
    setRefreshError(null);
    setActionError(null);
    setNotice(null);
    setConfirmKind(null);
    if (!arenaId) {
      setLoading(false);
      setInitialError("Missing arena id.");
      return;
    }
    setLoading(true);
    void load(true);
  }, [arenaId, load]);

  const { mode, logs } = useArenaLive({
    arenaId,
    enabled: Boolean(arenaId) && arena !== null,
    onRefresh: async () => {
      const result = await load(false);
      if (!result.ok) {
        throw result.error;
      }
    },
    onRefreshError: (cause) => {
      if (arenaRef.current) {
        setRefreshError(errorMessage(cause));
      }
    },
    pollIntervalMs,
  });

  const applyAction = async (kind: Exclude<ConfirmKind, null>) => {
    if (!arenaId) {
      return;
    }
    setActionPending(true);
    setActionError(null);
    setNotice(null);
    try {
      if (kind === "cancel") {
        await cancelArena(arenaId);
        setNotice("Cancellation requested. Active runs are being stopped.");
      } else {
        const result = await retryArena(arenaId);
        setNotice(
          `Queued ${result.runIds.length} retry ${
            result.runIds.length === 1 ? "attempt" : "attempts"
          }.`,
        );
      }
      setConfirmKind(null);
      await load(false);
    } catch (cause) {
      setActionError(errorMessage(cause));
      setConfirmKind(null);
    } finally {
      setActionPending(false);
    }
  };

  const canCancel =
    arena?.status === "queued" || arena?.status === "running";
  const canRetry =
    arena?.runs.some((run) => run.status === "failed" || run.status === "cancelled") ??
    false;

  if (loading && !arena) {
    return <LoadingState label="Loading arena…" />;
  }

  if (initialError && !arena) {
    return (
      <div>
        <PageHeader
          title="Arena"
          back={
            <Link
              to="/"
              className="text-sm font-medium text-slate-500 hover:text-slate-900"
            >
              ← Arenas
            </Link>
          }
        />
        <ErrorState message={initialError} onRetry={() => void load(true)} />
      </div>
    );
  }

  if (!arena) {
    return <ErrorState message="Arena not found." />;
  }

  return (
    <div>
      <PageHeader
        title={arena.name}
        description={
          <span className="block">
            Arena <span className="font-mono text-xs">{arena.id}</span> · created{" "}
            {formatDateTime(arena.createdAt)}
          </span>
        }
        back={
          <Link
            to="/"
            className="text-sm font-medium text-slate-500 hover:text-slate-900"
          >
            ← Arenas
          </Link>
        }
        actions={
          <div className="flex flex-wrap items-center gap-2">
            <LiveIndicator mode={mode} />
            <Button
              variant="secondary"
              size="sm"
              onClick={() => void load(true)}
            >
              Refresh
            </Button>
            <Button
              variant="danger"
              size="sm"
              disabled={!canCancel}
              title={canCancel ? "Cancel queued and running runs" : "Arena already terminal"}
              onClick={() => setConfirmKind("cancel")}
            >
              Cancel arena
            </Button>
            <Button
              variant="secondary"
              size="sm"
              disabled={!canRetry}
              title={canRetry ? "Retry failed/cancelled runs" : "No failed or cancelled runs"}
              onClick={() => setConfirmKind("retry")}
            >
              Retry failed
            </Button>
          </div>
        }
      />

      {actionError ? <InlineAlert>{actionError}</InlineAlert> : null}
      {notice ? (
        <div className="mb-4">
          <InlineAlert tone="emerald">{notice}</InlineAlert>
        </div>
      ) : null}
      {refreshError ? (
        <div className="mb-4">
          <InlineAlert tone="amber">
            <span className="flex flex-wrap items-center gap-2">
              <span>
                Live refresh failed: {refreshError}. Showing the last loaded
                snapshot.
              </span>
              <Button
                variant="secondary"
                size="sm"
                onClick={() => void load(true)}
              >
                Retry refresh
              </Button>
            </span>
          </InlineAlert>
        </div>
      ) : null}

      <div className="mb-5 grid grid-cols-2 gap-3 lg:grid-cols-4">
        <Stat label="Status" value={<StatusBadge status={arena.status} />} />
        <Stat
          label="Runs"
          value={`${arena.totals.finished}/${arena.totals.runs}`}
          hint="finished"
        />
        <Stat label="Failed" value={arena.totals.failed} hint="runs" />
        <Stat
          label="Cost"
          value={formatCost(arena.totals.costUsd)}
          hint="unknown when any finished run lacks pricing"
        />
      </div>

      <div className="grid gap-5 xl:grid-cols-[minmax(0,1fr)_22rem]">
        <Card>
          <CardHeader
            title="Runs"
            description={`${arena.runs.length} run rows · task ${arena.task.id} v${arena.task.version}`}
          />
          {arena.runs.length === 0 ? (
            <div className="p-5">
              <EmptyState
                title="No runs queued"
                description="The arena has no run rows yet. Refresh after the dispatcher claims the queue."
              />
            </div>
          ) : (
            <div className="overflow-x-auto">
              <table className="min-w-[980px] divide-y divide-slate-200 text-sm">
                <thead className="bg-slate-50 text-left text-xs font-semibold uppercase tracking-wide text-slate-500">
                  <tr>
                    <th className="px-4 py-3">Model</th>
                    <th className="px-4 py-3">Reasoning</th>
                    <th className="px-4 py-3">Rep / attempt</th>
                    <th className="px-4 py-3">Status</th>
                    <th className="px-4 py-3">Agent</th>
                    <th className="px-4 py-3">Build</th>
                    <th className="px-4 py-3">Preview</th>
                    <th className="px-4 py-3">Duration</th>
                    <th className="px-4 py-3">Cost</th>
                    <th className="px-4 py-3">Failed tools</th>
                  </tr>
                </thead>
                <tbody className="divide-y divide-slate-100">
                  {arena.runs.map((run) => (
                    <tr key={run.id} className="hover:bg-slate-50">
                      <td className="px-4 py-3">
                        <Link
                          to={`/runs/${run.id}`}
                          className="font-medium text-slate-900 hover:text-blue-700 hover:underline"
                        >
                          {run.modelId}
                        </Link>
                        <p className="text-[11px] text-slate-400">{run.providerId}</p>
                      </td>
                      <td className="px-4 py-3">
                        <span className="rounded bg-slate-100 px-1.5 py-0.5 font-mono text-xs text-slate-600">
                          {run.reasoning}
                        </span>
                      </td>
                      <td className="px-4 py-3 text-slate-600">
                        {run.repetition}
                        {run.attempt > 1 ? ` / #${run.attempt}` : ""}
                      </td>
                      <td className="px-4 py-3">
                        <StatusBadge status={run.status} />
                      </td>
                      <td className="px-4 py-3">
                        {run.agentStatus ? (
                          <StatusBadge status={run.agentStatus} />
                        ) : (
                          <span className="text-slate-400">—</span>
                        )}
                      </td>
                      <td className="px-4 py-3">
                        {run.buildStatus ? (
                          <StatusBadge status={run.buildStatus} />
                        ) : (
                          <span className="text-slate-400">—</span>
                        )}
                      </td>
                      <td className="px-4 py-3">
                        <PreviewBadge available={run.previewAvailable} />
                      </td>
                      <td className="px-4 py-3 text-slate-600">
                        {formatDuration(run.durationMs)}
                      </td>
                      <td className="px-4 py-3 text-slate-600">
                        {formatCost(run.costUsd)}
                      </td>
                      <td className="px-4 py-3 text-slate-600">
                        {run.toolCallsFailed ?? "—"}
                      </td>
                    </tr>
                  ))}
                </tbody>
              </table>
            </div>
          )}
        </Card>

        <div className="space-y-5">
          <Card>
            <CardHeader
              title="Task"
              description="Prompt hash is fixed when the arena is created."
            />
            <dl className="space-y-2 p-4 text-sm">
              <div className="flex justify-between gap-3">
                <dt className="text-slate-500">Task</dt>
                <dd className="font-medium text-slate-900">{arena.task.id}</dd>
              </div>
              <div className="flex justify-between gap-3">
                <dt className="text-slate-500">Version</dt>
                <dd className="text-slate-900">{arena.task.version}</dd>
              </div>
              <div>
                <dt className="text-slate-500">Prompt SHA-256</dt>
                <dd className="mt-1 break-all font-mono text-[11px] text-slate-600">
                  {arena.task.promptSha256}
                </dd>
              </div>
            </dl>
          </Card>

          <Card>
            <CardHeader
              title="Recent activity"
              description="Live `run.log` lines from SSE; newest first."
            />
            <div className="max-h-96 overflow-y-auto p-4">
              {logs.length === 0 ? (
                <p className="text-sm text-slate-500">
                  No live log lines yet. The log stream populates when workers
                  emit events.
                </p>
              ) : (
                <ul className="space-y-1.5 font-mono text-[11px] leading-4 text-slate-600">
                  {[...logs].reverse().slice(0, 50).map((entry, index) => (
                    <li key={`${entry.at}-${index}`} className="break-words">
                      <span className="text-slate-400">[{shortId(entry.runId, 6)}]</span>{" "}
                      {entry.line}
                    </li>
                  ))}
                </ul>
              )}
            </div>
          </Card>
        </div>
      </div>

      <ConfirmDialog
        open={confirmKind !== null}
        title={confirmKind === "retry" ? "Retry failed runs?" : "Cancel this arena?"}
        description={
          confirmKind === "retry"
            ? "A new attempt is queued for every failed or cancelled run that is still the latest attempt. Existing results stay as history."
            : "Queued and running runs are stopped and marked cancelled. Runs that already finished are unchanged."
        }
        confirmLabel={confirmKind === "retry" ? "Retry runs" : "Cancel arena"}
        tone="danger"
        pending={actionPending}
        onCancel={() => setConfirmKind(null)}
        onConfirm={() => {
          if (confirmKind) {
            void applyAction(confirmKind);
          }
        }}
      />
    </div>
  );
}
