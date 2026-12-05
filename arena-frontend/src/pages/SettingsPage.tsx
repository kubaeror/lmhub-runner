import { useEffect, useState } from "react";
import { useNavigate } from "react-router";
import { getHealth, reindex } from "@/api/client";
import type { HealthResponse, ReindexResponse } from "@/api/types";
import { useAuth } from "@/auth/AuthContext";
import {
  Badge,
  Button,
  Card,
  CardHeader,
  ConfirmDialog,
  InlineAlert,
  LoadingState,
  PageHeader,
  Stat,
} from "@/components/ui";
import { errorMessage } from "@/utils/errors";
import {
  clampPercent,
  formatBytes,
  formatDateTime,
  formatUptime,
  maskToken,
} from "@/utils/format";

const HEALTH_ROWS = [
  { key: "database", label: "Postgres database" },
  { key: "publicStore", label: "Public object store" },
  { key: "privateStore", label: "Private object store" },
  { key: "previewStore", label: "Preview object store" },
  { key: "llmSocket", label: "LLM proxy socket" },
] as const;

export function SettingsPage() {
  const { token, logout } = useAuth();
  const navigate = useNavigate();
  const [health, setHealth] = useState<HealthResponse | null>(null);
  const [healthError, setHealthError] = useState<string | null>(null);
  const [healthLoading, setHealthLoading] = useState(true);
  const [healthReload, setHealthReload] = useState(0);

  const [force, setForce] = useState(false);
  const [confirmOpen, setConfirmOpen] = useState(false);
  const [reindexing, setReindexing] = useState(false);
  const [reindexResult, setReindexResult] = useState<ReindexResponse | null>(null);
  const [reindexError, setReindexError] = useState<string | null>(null);

  useEffect(() => {
    const controller = new AbortController();
    let disposed = false;
    setHealthLoading(true);
    setHealthError(null);
    getHealth(undefined, controller.signal)
      .then((next) => {
        if (!disposed) {
          setHealth(next);
        }
      })
      .catch((cause: unknown) => {
        if (!disposed && !controller.signal.aborted) {
          setHealth(null);
          setHealthError(errorMessage(cause));
        }
      })
      .finally(() => {
        if (!disposed) {
          setHealthLoading(false);
        }
      });
    return () => {
      disposed = true;
      controller.abort();
    };
  }, [healthReload]);

  const onReindex = async () => {
    setReindexing(true);
    setReindexError(null);
    setReindexResult(null);
    try {
      const result = await reindex(force);
      setReindexResult(result);
      setConfirmOpen(false);
    } catch (cause) {
      setReindexError(errorMessage(cause));
      setConfirmOpen(false);
    } finally {
      setReindexing(false);
    }
  };

  const disk = health?.checks.disk;
  const diskUsed = clampPercent(disk?.usedPercent);

  return (
    <div>
      <PageHeader
        title="Settings"
        description="Session credentials, backend health, API wiring and the public index reindex action."
      />

      <div className="grid gap-5 xl:grid-cols-2">
        <Card>
          <CardHeader
            title="Session"
            description="The token lives only in this tab's sessionStorage."
            actions={
              <Button
                variant="secondary"
                size="sm"
                onClick={() => {
                  logout();
                  navigate("/login", { replace: true });
                }}
              >
                Log out
              </Button>
            }
          />
          <dl className="space-y-3 p-4 text-sm sm:p-5">
            <div>
              <dt className="text-xs font-medium uppercase tracking-wide text-slate-500">
                Bearer token
              </dt>
              <dd className="mt-1 flex flex-wrap items-center gap-2">
                <code className="break-all rounded bg-slate-100 px-2 py-1 font-mono text-xs text-slate-700">
                  {maskToken(token)}
                </code>
                <Badge tone="emerald">sessionStorage</Badge>
              </dd>
            </div>
            <div>
              <dt className="text-xs font-medium uppercase tracking-wide text-slate-500">
                Storage key
              </dt>
              <dd className="mt-1 font-mono text-xs text-slate-700">ARENA_TOKEN</dd>
            </div>
            <p className="rounded-lg bg-slate-50 px-3 py-2 text-xs text-slate-500">
              Logging out and every API 401 remove the token and return to the
              login screen. The token is never placed in a URL, localStorage,
              a cookie or a log line.
            </p>
          </dl>
        </Card>

        <Card>
          <CardHeader
            title="API"
            description="Same-origin requests proxied by Nginx."
            actions={
              <Button
                variant="secondary"
                size="sm"
                onClick={() => setHealthReload((value) => value + 1)}
              >
                Refresh health
              </Button>
            }
          />
          <dl className="space-y-3 p-4 text-sm sm:p-5">
            <div className="flex flex-wrap justify-between gap-2">
              <dt className="text-slate-500">Origin</dt>
              <dd className="break-all font-mono text-xs text-slate-800">
                {typeof window !== "undefined" ? window.location.origin : "—"}
              </dd>
            </div>
            <div className="flex flex-wrap justify-between gap-2">
              <dt className="text-slate-500">API prefix</dt>
              <dd className="font-mono text-xs text-slate-800">/api</dd>
            </div>
            <div className="flex flex-wrap justify-between gap-2">
              <dt className="text-slate-500">Authorization</dt>
              <dd className="font-mono text-xs text-slate-800">
                Bearer &lt;ARENA_TOKEN&gt;
              </dd>
            </div>
            <div className="flex flex-wrap justify-between gap-2">
              <dt className="text-slate-500">Live events</dt>
              <dd className="font-mono text-xs text-slate-800">
                /api/arenas/&lt;id&gt;/events
              </dd>
            </div>
          </dl>
        </Card>
      </div>

      <Card className="mt-5">
        <CardHeader
          title="Health"
          description="Backend dependency checks from GET /api/health."
          actions={
            health ? (
              <Badge tone={health.status === "ok" ? "emerald" : "amber"}>
                {health.status === "ok" ? "All checks healthy" : "Degraded"}
              </Badge>
            ) : null
          }
        />
        <div className="p-4 sm:p-5">
          {healthLoading && !health ? (
            <LoadingState label="Checking backend health…" />
          ) : null}
          {healthError ? (
            <ErrorStateInline
              message={healthError}
              onRetry={() => setHealthReload((value) => value + 1)}
            />
          ) : null}
          {health ? (
            <>
              <div className="mb-4 grid grid-cols-2 gap-3 lg:grid-cols-4">
                <Stat
                  label="Status"
                  value={health.status === "ok" ? "Healthy" : "Degraded"}
                />
                <Stat
                  label="Queue depth"
                  value={health.queueDepth ?? "unknown"}
                  hint="claimed + queued runs"
                />
                <Stat label="Uptime" value={formatUptime(health.uptimeMs)} />
                <Stat
                  label="Started"
                  value={formatDateTime(health.startedAt)}
                  hint="backend process"
                />
              </div>
              <ul className="divide-y divide-slate-100 rounded-lg border border-slate-200">
                {HEALTH_ROWS.map((row) => {
                  const check = health.checks[row.key];
                  return (
                    <li
                      key={row.key}
                      className="flex items-center justify-between gap-3 px-3 py-2.5 text-sm"
                    >
                      <span className="text-slate-700">{row.label}</span>
                      <Badge tone={check.ok ? "emerald" : "rose"}>
                        {check.ok ? "OK" : "Failing"}
                      </Badge>
                    </li>
                  );
                })}
                <li className="px-3 py-3 text-sm">
                  <div className="flex items-center justify-between gap-3">
                    <span className="text-slate-700">Host disk</span>
                    <Badge tone={disk?.ok ? "emerald" : "rose"}>
                      {disk?.ok ? "OK" : "Failing"}
                    </Badge>
                  </div>
                  {disk ? (
                    <div className="mt-2">
                      <div className="flex justify-between gap-3 text-xs text-slate-500">
                        <span>
                          {disk.usedPercent === undefined
                            ? (disk.error ?? "usage unavailable")
                            : `${formatPercentLocal(disk.usedPercent)} used`}
                        </span>
                        <span>
                          {formatBytes(disk.availableBytes)} available of{" "}
                          {formatBytes(disk.totalBytes)}
                        </span>
                      </div>
                      <div className="mt-1 h-2 overflow-hidden rounded-full bg-slate-100">
                        <div
                          className={
                            disk.usedPercent !== undefined &&
                            disk.usedPercent >= disk.warnPercent
                              ? "h-full bg-amber-500"
                              : "h-full bg-emerald-500"
                          }
                          style={{ width: `${diskUsed}%` }}
                        />
                      </div>
                      <p className="mt-1 text-[11px] text-slate-400">
                        Warn threshold {formatPercentLocal(disk.warnPercent)}.
                      </p>
                    </div>
                  ) : null}
                </li>
              </ul>
            </>
          ) : null}
        </div>
      </Card>

      <Card className="mt-5">
        <CardHeader
          title="Reindex public index"
          description="Rebuild arena/index.json and stats.json from the public result objects."
        />
        <div className="space-y-4 p-4 sm:p-5">
          <p className="text-sm text-slate-600">
            Reindexing is safe when no other job holds the lock. Force overrides
            that lock and should only be used after verifying no other reindex
            is running.
          </p>
          {reindexError ? <InlineAlert>{reindexError}</InlineAlert> : null}
          {reindexResult ? (
            <div className="rounded-lg border border-emerald-200 bg-emerald-50 p-4 text-sm text-emerald-900">
              <p className="font-semibold">Reindex complete</p>
              <dl className="mt-2 grid grid-cols-2 gap-2 text-xs sm:grid-cols-4">
                <div>
                  <dt className="text-emerald-700">Results</dt>
                  <dd className="font-semibold">{reindexResult.resultCount}</dd>
                </div>
                <div>
                  <dt className="text-emerald-700">Index runs</dt>
                  <dd className="font-semibold">{reindexResult.indexRuns}</dd>
                </div>
                <div>
                  <dt className="text-emerald-700">Stats models</dt>
                  <dd className="font-semibold">{reindexResult.statsModels}</dd>
                </div>
                <div>
                  <dt className="text-emerald-700">Generated</dt>
                  <dd className="font-semibold">
                    {formatDateTime(reindexResult.generatedAt)}
                  </dd>
                </div>
              </dl>
              <p className="mt-2 break-all font-mono text-[11px] text-emerald-800">
                {reindexResult.indexKey}
              </p>
              {reindexResult.skipped.length > 0 ? (
                <div className="mt-2">
                  <p className="text-xs font-medium">Skipped:</p>
                  <ul className="mt-1 list-inside list-disc break-all font-mono text-[11px]">
                    {reindexResult.skipped.map((entry) => (
                      <li key={entry}>{entry}</li>
                    ))}
                  </ul>
                </div>
              ) : null}
            </div>
          ) : null}
          <label className="flex items-start gap-2 text-sm text-slate-700">
            <input
              type="checkbox"
              checked={force}
              onChange={(event) => setForce(event.target.checked)}
              className="mt-0.5 size-4 rounded border-slate-300 text-slate-900 focus:ring-slate-500"
            />
            <span>
              <span className="font-medium">Force reindex</span>
              <span className="block text-xs text-slate-500">
                Override an existing reindex lock. Requires confirmation.
              </span>
            </span>
          </label>
          <Button variant="danger" onClick={() => setConfirmOpen(true)}>
            Reindex public index
          </Button>
        </div>
      </Card>

      <ConfirmDialog
        open={confirmOpen}
        title={force ? "Force reindex public index?" : "Reindex public index?"}
        description={
          force
            ? "Force mode bypasses the cross-process reindex lock. Rebuild index.json and stats.json now?"
            : "This rebuilds index.json and stats.json from public results. It fails if another reindex holds the lock."
        }
        confirmLabel={force ? "Force reindex" : "Reindex"}
        tone="danger"
        pending={reindexing}
        onCancel={() => setConfirmOpen(false)}
        onConfirm={() => void onReindex()}
      />
    </div>
  );
}

function formatPercentLocal(value: number): string {
  return `${value.toFixed(1)}%`;
}

function ErrorStateInline({
  message,
  onRetry,
}: {
  message: string;
  onRetry: () => void;
}) {
  return (
    <div className="rounded-lg border border-rose-200 bg-rose-50 p-4" role="alert">
      <p className="text-sm font-medium text-rose-800">{message}</p>
      <Button className="mt-3" variant="secondary" size="sm" onClick={onRetry}>
        Try again
      </Button>
    </div>
  );
}
