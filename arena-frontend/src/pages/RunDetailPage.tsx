import { useCallback, useEffect, useRef, useState } from "react";
import { Link, useParams } from "react-router";
import {
  ApiError,
  downloadAt,
  getLogAt,
  getManifestAt,
  getRun,
  getRunFile,
} from "@/api/client";
import type {
  ArtifactManifest,
  ManifestEntry,
  ResultV2,
  RunDetail,
} from "@/api/types";
import { PreviewBadge, ResultBadge, StatusBadge } from "@/components/StatusBadge";
import {
  Button,
  Card,
  CardHeader,
  ErrorState,
  InlineAlert,
  LoadingState,
  PageHeader,
  Stat,
  cn,
} from "@/components/ui";
import { errorMessage } from "@/utils/errors";
import {
  formatBytes,
  formatCost,
  formatDateTime,
  formatDuration,
  formatPercent,
  shortId,
  titleCase,
} from "@/utils/format";
import {
  buildManifestTree,
  countFiles,
  type ManifestFileNode,
  type ManifestNode,
} from "@/utils/manifest";

type AsyncStatus = "loading" | "ready" | "missing" | "error";

interface LogState {
  status: AsyncStatus;
  text: string;
  message?: string;
}

interface ManifestState {
  status: AsyncStatus;
  manifest?: ArtifactManifest;
  message?: string;
}

interface FileState {
  status: "idle" | "loading" | "ready" | "error";
  path?: string;
  content?: string;
  sizeBytes?: number;
  message?: string;
  entry?: ManifestEntry;
}

const EMPTY_LOG: LogState = { status: "loading", text: "" };

function cacheRate(value: number | null): string {
  return value === null ? "—" : formatPercent(value * 100);
}

function cacheTokens(value: number | null): string {
  return value === null ? "unknown" : value.toLocaleString();
}

function ResultSummary({ result }: { result: ResultV2 }) {
  const { tokenUsage, phases, toolStats } = result;
  const phasesList = [
    { label: "Queue", value: phases.queueMs },
    { label: "Agent", value: phases.agentMs },
    { label: "Install", value: phases.installMs },
    { label: "Build", value: phases.buildMs },
    { label: "Screenshot", value: phases.screenshotMs },
    { label: "Total", value: phases.totalMs },
  ];
  return (
    <div className="space-y-5">
      <Card>
        <CardHeader
          title="Result summary"
          description="Public result.json (schema v2). Preview failure does not change success."
          actions={<ResultBadge success={result.success} />}
        />
        <div className="grid gap-3 p-4 sm:grid-cols-2 lg:grid-cols-4 sm:p-5">
          <Stat
            label="Agent"
            value={<StatusBadge status={result.agentStatus} />}
            hint={`stop: ${result.stopReason ?? "—"}`}
          />
          <Stat label="Build" value={<StatusBadge status={result.buildStatus} />} />
          <Stat
            label="Preview"
            value={<PreviewBadge available={result.previewAvailable} />}
          />
          <Stat label="Cost" value={formatCost(result.costUsd)} />
          <Stat
            label="Tokens"
            value={tokenUsage.total.toLocaleString()}
            hint={`${tokenUsage.prompt.toLocaleString()} prompt · ${tokenUsage.completion.toLocaleString()} completion`}
          />
          <Stat
            label="Cache"
            value={cacheRate(tokenUsage.cacheHitRate)}
            hint={`${cacheTokens(tokenUsage.cacheReadTokens)} read / ${cacheTokens(tokenUsage.cacheWriteTokens)} write`}
          />
          <Stat
            label="Duration"
            value={formatDuration(result.durationMs)}
            hint={`${result.turnsUsed}/${result.maxTurns} turns · ${result.totalToolCalls} tool calls`}
          />
          <Stat
            label="Warnings"
            value={result.warningsCount}
            hint={`${result.errors.length} errors`}
          />
        </div>
      </Card>

      {result.errors.length > 0 || result.warningsCount > 0 ? (
        <Card>
          <CardHeader
            title="Errors & warnings"
            description="Rendered as plain text from the public result."
          />
          <div className="space-y-3 p-4 sm:p-5">
            {result.errors.length > 0 ? (
              <div>
                <p className="text-xs font-semibold uppercase tracking-wide text-rose-700">
                  Errors
                </p>
                <ul className="mt-2 space-y-1.5">
                  {result.errors.map((error, index) => (
                    <li
                      key={`${index}-${error.slice(0, 24)}`}
                      className="break-words rounded-md border border-rose-200 bg-rose-50 px-3 py-2 font-mono text-xs text-rose-800"
                    >
                      {error}
                    </li>
                  ))}
                </ul>
              </div>
            ) : null}
            <p className="text-sm text-slate-600">
              {result.warningsCount} warning
              {result.warningsCount === 1 ? "" : "s"} recorded.
            </p>
          </div>
        </Card>
      ) : null}

      <Card>
        <CardHeader
          title="Phases"
          description="Wall time by phase; queue time is excluded from the run duration."
        />
        <dl className="grid grid-cols-2 gap-3 p-4 sm:grid-cols-3 lg:grid-cols-6 sm:p-5">
          {phasesList.map((phase) => (
            <div key={phase.label}>
              <dt className="text-xs uppercase tracking-wide text-slate-500">
                {phase.label}
              </dt>
              <dd className="mt-0.5 font-mono text-sm text-slate-900">
                {formatDuration(phase.value)}
              </dd>
            </div>
          ))}
        </dl>
        <div className="border-t border-slate-200 px-4 py-3 text-xs text-slate-500 sm:px-5">
          Build exit code:{" "}
          <span className="font-mono text-slate-700">
            {result.build.exitCode ?? "not run"}
          </span>
        </div>
      </Card>

      <Card>
        <CardHeader
          title="Tool stats"
          description={`${toolStats.length} tools with recorded calls.`}
        />
        {toolStats.length === 0 ? (
          <p className="px-4 py-5 text-sm text-slate-500 sm:px-5">
            No tool statistics were recorded for this run.
          </p>
        ) : (
          <div className="overflow-x-auto">
            <table className="min-w-full divide-y divide-slate-200 text-sm">
              <thead className="bg-slate-50 text-left text-xs font-semibold uppercase tracking-wide text-slate-500">
                <tr>
                  <th className="px-4 py-3">Tool</th>
                  <th className="px-4 py-3">Calls</th>
                  <th className="px-4 py-3">OK</th>
                  <th className="px-4 py-3">Failed</th>
                  <th className="px-4 py-3">Total time</th>
                  <th className="px-4 py-3">Max time</th>
                  <th className="px-4 py-3">Error samples</th>
                </tr>
              </thead>
              <tbody className="divide-y divide-slate-100">
                {toolStats.map((stat) => (
                  <tr key={stat.name}>
                    <td className="px-4 py-3 font-mono text-xs text-slate-900">
                      {stat.name}
                    </td>
                    <td className="px-4 py-3 text-slate-700">{stat.calls}</td>
                    <td className="px-4 py-3 text-emerald-700">{stat.ok}</td>
                    <td className="px-4 py-3 text-rose-700">{stat.failed}</td>
                    <td className="px-4 py-3 text-slate-600">
                      {formatDuration(stat.durationMsTotal)}
                    </td>
                    <td className="px-4 py-3 text-slate-600">
                      {formatDuration(stat.durationMsMax)}
                    </td>
                    <td className="max-w-md px-4 py-3">
                      {stat.errors.length === 0 ? (
                        <span className="text-slate-400">—</span>
                      ) : (
                        <ul className="space-y-1">
                          {stat.errors.map((sample, index) => (
                            <li
                              key={`${index}-${sample.message.slice(0, 20)}`}
                              className="break-words text-xs text-rose-700"
                            >
                              {sample.count}× {sample.message}
                            </li>
                          ))}
                        </ul>
                      )}
                    </td>
                  </tr>
                ))}
              </tbody>
            </table>
          </div>
        )}
      </Card>

      {result.dependencyCheck.missing.length > 0 ||
      result.dependencyCheck.extra.length > 0 ||
      result.dependencyCheck.wrongVersions.length > 0 ? (
        <Card>
          <CardHeader
            title="Dependency check"
            description="Post-run comparison against the task's package pins."
          />
          <div className="space-y-3 p-4 text-sm sm:p-5">
            {result.dependencyCheck.missing.length > 0 ? (
              <p>
                <span className="font-medium text-slate-800">Missing:</span>{" "}
                <span className="text-slate-600">
                  {result.dependencyCheck.missing.join(", ")}
                </span>
              </p>
            ) : null}
            {result.dependencyCheck.extra.length > 0 ? (
              <p>
                <span className="font-medium text-slate-800">Extra:</span>{" "}
                <span className="text-slate-600">
                  {result.dependencyCheck.extra.join(", ")}
                </span>
              </p>
            ) : null}
            {result.dependencyCheck.wrongVersions.map((wrong) => (
              <p key={wrong.name} className="font-mono text-xs text-amber-800">
                {wrong.name}: expected {wrong.expected}, got {wrong.actual}
              </p>
            ))}
          </div>
        </Card>
      ) : null}
    </div>
  );
}

function ManifestNodeList({
  nodes,
  depth,
  selectedPath,
  onSelect,
}: {
  nodes: ManifestNode[];
  depth: number;
  selectedPath?: string;
  onSelect: (node: ManifestFileNode) => void;
}) {
  return (
    <ul className={cn(depth > 0 ? "ml-3 border-l border-slate-200 pl-2" : "")}>
      {nodes.map((node) =>
        node.type === "dir" ? (
          <li key={node.path}>
            <div className="flex items-center gap-1.5 py-1 text-xs font-medium text-slate-600">
              <span aria-hidden="true">▾</span>
              {node.name}
            </div>
            <ManifestNodeList
              nodes={node.children}
              depth={depth + 1}
              selectedPath={selectedPath}
              onSelect={onSelect}
            />
          </li>
        ) : (
          <li key={node.path}>
            <button
              type="button"
              onClick={() => onSelect(node)}
              className={cn(
                "w-full truncate rounded px-2 py-1 text-left font-mono text-xs hover:bg-slate-100",
                selectedPath === node.path
                  ? "bg-blue-50 text-blue-800"
                  : "text-slate-600",
              )}
              title={node.path}
            >
              {node.name}
            </button>
          </li>
        ),
      )}
    </ul>
  );
}

export interface RunDetailPageProps {
  /** Tests shorten the auto-refresh cadence; production keeps 3 s. */
  refreshIntervalMs?: number;
}

type LoadResult = { ok: true } | { ok: false; error: unknown };

export function RunDetailPage({
  refreshIntervalMs = 3000,
}: RunDetailPageProps = {}) {
  const { id } = useParams();
  const runId = id ?? "";
  const [run, setRun] = useState<RunDetail | null>(null);
  const [loading, setLoading] = useState(true);
  const [initialError, setInitialError] = useState<string | null>(null);
  const [refreshError, setRefreshError] = useState<string | null>(null);
  const [logs, setLogs] = useState<Record<"build" | "install", LogState>>({
    build: EMPTY_LOG,
    install: EMPTY_LOG,
  });
  const [activeLog, setActiveLog] = useState<"build" | "install">("build");
  const [manifest, setManifest] = useState<ManifestState>({ status: "loading" });
  const [selectedFile, setSelectedFile] = useState<FileState>({ status: "idle" });
  const [downloading, setDownloading] = useState(false);
  const [downloadError, setDownloadError] = useState<string | null>(null);
  const fileAbortRef = useRef<AbortController | null>(null);
  const requestRef = useRef<AbortController | null>(null);
  const runRef = useRef<RunDetail | null>(null);
  const mountedRef = useRef(true);
  const inFlightRef = useRef(false);
  const queuedRefreshRef = useRef(false);

  useEffect(() => {
    mountedRef.current = true;
    return () => {
      mountedRef.current = false;
      requestRef.current?.abort();
      fileAbortRef.current?.abort();
    };
  }, []);

  const loadRun = useCallback(
    async (initial: boolean): Promise<LoadResult> => {
      if (!runId || !mountedRef.current) {
        return { ok: false, error: new Error("Missing run id.") };
      }
      if (inFlightRef.current) {
        queuedRefreshRef.current = true;
        return { ok: true };
      }
      inFlightRef.current = true;
      const controller = new AbortController();
      requestRef.current = controller;
      if (initial) {
        setLoading(true);
        setInitialError(null);
      }
      try {
        const next = await getRun(runId, controller.signal);
        if (!mountedRef.current || controller.signal.aborted) {
          return { ok: true };
        }
        runRef.current = next;
        setRun(next);
        setInitialError(null);
        setRefreshError(null);
        return { ok: true };
      } catch (cause) {
        if (!mountedRef.current || controller.signal.aborted) {
          return { ok: true };
        }
        const message = errorMessage(cause);
        if (runRef.current) {
          setRefreshError(message);
        } else {
          setInitialError(message);
        }
        return { ok: false, error: cause };
      } finally {
        if (requestRef.current === controller) {
          requestRef.current = null;
          inFlightRef.current = false;
          if (mountedRef.current && queuedRefreshRef.current) {
            queuedRefreshRef.current = false;
            void loadRun(false);
          }
        }
        if (mountedRef.current && initial) {
          setLoading(false);
        }
      }
    },
    [runId],
  );

  useEffect(() => {
    // Route changes must never show the previous run while the new one loads.
    requestRef.current?.abort();
    requestRef.current = null;
    inFlightRef.current = false;
    queuedRefreshRef.current = false;
    fileAbortRef.current?.abort();
    fileAbortRef.current = null;
    runRef.current = null;
    setRun(null);
    setInitialError(null);
    setRefreshError(null);
    setSelectedFile({ status: "idle" });
    setDownloadError(null);
    setLogs({ build: EMPTY_LOG, install: EMPTY_LOG });
    setManifest({ status: "loading" });
    setActiveLog("build");
    if (!runId) {
      setLoading(false);
      setInitialError("Missing run id.");
      return;
    }
    setLoading(true);
    void loadRun(true);
  }, [runId, loadRun]);

  useEffect(() => {
    if (
      !run ||
      (run.status !== "queued" &&
        run.status !== "starting" &&
        run.status !== "running")
    ) {
      return;
    }
    const timer = window.setInterval(() => {
      // `loadRun` skips or queues when a request is already in flight, so a
      // slow request is never cancelled by the polling cadence.
      void loadRun(false);
    }, Math.max(250, refreshIntervalMs));
    return () => window.clearInterval(timer);
  }, [run?.id, run?.status, loadRun, refreshIntervalMs]);

  useEffect(() => {
    if (!run) {
      return;
    }
    const controller = new AbortController();
    let disposed = false;
    setLogs({ build: EMPTY_LOG, install: EMPTY_LOG });
    const buildUrl =
      run.buildLogUrl ??
      `/api/runs/${encodeURIComponent(run.id)}/log?name=build`;
    const installUrl =
      run.installLogUrl ??
      `/api/runs/${encodeURIComponent(run.id)}/log?name=install`;
    const loadOne = async (url: string): Promise<LogState> => {
      try {
        const text = await getLogAt(url, controller.signal);
        return { status: "ready", text };
      } catch (cause) {
        if (controller.signal.aborted) {
          return EMPTY_LOG;
        }
        if (cause instanceof ApiError && cause.status === 404) {
          return { status: "missing", text: "" };
        }
        return {
          status: "error",
          text: "",
          message: errorMessage(cause),
        };
      }
    };
    void Promise.all([loadOne(buildUrl), loadOne(installUrl)]).then(
      ([build, install]) => {
        if (!disposed) {
          setLogs({ build, install });
        }
      },
    );
    return () => {
      disposed = true;
      controller.abort();
    };
  }, [run?.id, run?.status]);

  useEffect(() => {
    if (!run) {
      return;
    }
    const controller = new AbortController();
    let disposed = false;
    setManifest({ status: "loading" });
    const manifestUrl =
      run.manifestUrl ?? `/api/runs/${encodeURIComponent(run.id)}/manifest`;
    getManifestAt(manifestUrl, controller.signal)
      .then((next) => {
        if (!disposed) {
          setManifest({ status: "ready", manifest: next });
        }
      })
      .catch((cause: unknown) => {
        if (disposed || controller.signal.aborted) {
          return;
        }
        if (cause instanceof ApiError && cause.status === 404) {
          setManifest({ status: "missing" });
        } else {
          setManifest({ status: "error", message: errorMessage(cause) });
        }
      });
    return () => {
      disposed = true;
      controller.abort();
    };
  }, [run?.id, run?.status]);

  const selectFile = useCallback(
    async (node: ManifestFileNode) => {
      if (!run) {
        return;
      }
      fileAbortRef.current?.abort();
      const controller = new AbortController();
      fileAbortRef.current = controller;
      setSelectedFile({
        status: "loading",
        path: node.path,
        entry: node.entry,
      });
      try {
        const file = await getRunFile(run.id, node.path, controller.signal);
        if (!controller.signal.aborted) {
          setSelectedFile({
            status: "ready",
            path: file.path,
            content: file.content,
            sizeBytes: file.sizeBytes,
            entry: node.entry,
          });
        }
      } catch (cause) {
        if (!controller.signal.aborted) {
          setSelectedFile({
            status: "error",
            path: node.path,
            entry: node.entry,
            message: errorMessage(cause),
          });
        }
      }
    },
    [run],
  );

  const downloadSource = async () => {
    if (!run) {
      return;
    }
    setDownloading(true);
    setDownloadError(null);
    try {
      const blob = await downloadAt(run.sourceUrl);
      if (
        typeof URL.createObjectURL !== "function" ||
        typeof URL.revokeObjectURL !== "function"
      ) {
        throw new Error("This browser cannot create local downloads.");
      }
      const url = URL.createObjectURL(blob);
      const anchor = document.createElement("a");
      anchor.href = url;
      anchor.download = `${run.id}.tar.gz`;
      anchor.rel = "noopener";
      document.body.appendChild(anchor);
      anchor.click();
      anchor.remove();
      window.setTimeout(() => URL.revokeObjectURL(url), 0);
    } catch (cause) {
      setDownloadError(errorMessage(cause));
    } finally {
      setDownloading(false);
    }
  };

  if (loading && !run) {
    return <LoadingState label="Loading run…" />;
  }

  if (initialError && !run) {
    return (
      <div>
        <PageHeader
          title="Run"
          back={
            <Link
              to="/"
              className="text-sm font-medium text-slate-500 hover:text-slate-900"
            >
              ← Arenas
            </Link>
          }
        />
        <ErrorState
          message={initialError}
          onRetry={() => void loadRun(true)}
        />
      </div>
    );
  }

  if (!run) {
    return <ErrorState message={initialError ?? "Run not found."} />;
  }

  const log = logs[activeLog];
  const tree =
    manifest.status === "ready" && manifest.manifest
      ? buildManifestTree(manifest.manifest.entries)
      : [];

  return (
    <div>
      <PageHeader
        title={run.modelId}
        description={
          <span className="block">
            {run.providerId} · reasoning{" "}
            <span className="font-mono">{run.reasoning}</span> · repetition{" "}
            {run.repetition} · attempt {run.attempt}
          </span>
        }
        back={
          <Link
            to={`/arenas/${run.arenaId}`}
            className="text-sm font-medium text-slate-500 hover:text-slate-900"
          >
            ← Back to arena
          </Link>
        }
        actions={
          <div className="flex flex-wrap gap-2">
            <Button
              variant="secondary"
              size="sm"
              onClick={() => void loadRun(false)}
            >
              Refresh
            </Button>
            <Button
              variant="secondary"
              size="sm"
              onClick={() => void downloadSource()}
              disabled={downloading}
            >
              {downloading ? "Downloading…" : "Download source"}
            </Button>
          </div>
        }
      />

      <div className="mb-5 flex flex-wrap items-center gap-2">
        <StatusBadge status={run.status} />
        {run.agentStatus ? <StatusBadge status={run.agentStatus} /> : null}
        {run.buildStatus ? <StatusBadge status={run.buildStatus} /> : null}
        <PreviewBadge available={run.previewAvailable} />
        <span className="font-mono text-xs text-slate-400">{run.id}</span>
        {run.status === "queued" ||
        run.status === "starting" ||
        run.status === "running" ? (
          <span className="text-xs text-amber-700">Auto-refreshing every 3 s</span>
        ) : null}
      </div>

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
                onClick={() => void loadRun(false)}
              >
                Retry refresh
              </Button>
            </span>
          </InlineAlert>
        </div>
      ) : null}
      {downloadError ? <InlineAlert>{downloadError}</InlineAlert> : null}

      <div className="mb-5 grid grid-cols-2 gap-3 lg:grid-cols-4">
        <Stat label="Duration" value={formatDuration(run.durationMs)} />
        <Stat label="Cost" value={formatCost(run.costUsd)} />
        <Stat
          label="Failed tools"
          value={run.toolCallsFailed ?? "—"}
          hint={run.toolCallsFailed === null ? "no tool stats" : "aggregated calls"}
        />
        <Stat
          label="Attempt"
          value={run.attempt}
          hint={`repetition ${run.repetition} · build ${titleCase(run.buildStatus ?? "not run")}`}
        />
      </div>

      {run.result ? (
        <ResultSummary result={run.result} />
      ) : (
        <Card>
          <CardHeader title="Result" description="Public result.json" />
          <div className="p-4 sm:p-5">
            <InlineAlert tone="slate">
              No public result is available yet. It appears after the run
              finishes and is exported; a terminal run without a result points
              to an export or storage problem.
            </InlineAlert>
          </div>
        </Card>
      )}

      <Card className="mt-5">
        <CardHeader
          title="Build logs"
          description="Private build/install logs. Rendered as plain text only."
          actions={
            <div className="inline-flex rounded-md border border-slate-300 bg-white p-0.5">
              {(["build", "install"] as const).map((name) => (
                <button
                  key={name}
                  type="button"
                  onClick={() => setActiveLog(name)}
                  className={cn(
                    "rounded px-2.5 py-1 text-xs font-medium capitalize",
                    activeLog === name
                      ? "bg-slate-900 text-white"
                      : "text-slate-600 hover:bg-slate-100",
                  )}
                  aria-pressed={activeLog === name}
                >
                  {name}
                  {logs[name].status === "loading" ? "…" : ""}
                </button>
              ))}
            </div>
          }
        />
        <div className="p-4 sm:p-5">
          {log.status === "loading" ? (
            <p className="text-sm text-slate-500">Loading {activeLog} log…</p>
          ) : null}
          {log.status === "missing" ? (
            <p className="text-sm text-slate-500">
              No {activeLog} log was exported for this run.
            </p>
          ) : null}
          {log.status === "error" ? (
            <InlineAlert>{log.message ?? "Could not load the log."}</InlineAlert>
          ) : null}
          {log.status === "ready" ? (
            <pre
              data-testid="log-content"
              className="max-h-[32rem] overflow-auto whitespace-pre-wrap break-words rounded-lg bg-slate-950 p-4 font-mono text-xs leading-5 text-slate-100"
            >
              {log.text || "(log is empty)"}
            </pre>
          ) : null}
        </div>
      </Card>

      <Card className="mt-5">
        <CardHeader
          title="Source manifest"
          description={
            manifest.status === "ready" && manifest.manifest
              ? `${countFiles(tree)} files · generated ${formatDateTime(manifest.manifest.generatedAt)} · ${manifest.manifest.model}`
              : "Private artifact-manifest.json"
          }
          actions={
            <Button
              variant="secondary"
              size="sm"
              onClick={() => void downloadSource()}
              disabled={downloading}
            >
              Download .tar.gz
            </Button>
          }
        />
        <div className="grid gap-0 lg:grid-cols-[20rem_minmax(0,1fr)]">
          <div className="border-b border-slate-200 p-4 lg:border-b-0 lg:border-r">
            {manifest.status === "loading" ? (
              <p className="text-sm text-slate-500">Loading manifest…</p>
            ) : null}
            {manifest.status === "missing" ? (
              <p className="text-sm text-slate-500">
                No manifest was exported for this run yet.
              </p>
            ) : null}
            {manifest.status === "error" ? (
              <InlineAlert>{manifest.message ?? "Could not load manifest."}</InlineAlert>
            ) : null}
            {manifest.status === "ready" ? (
              <div className="max-h-[28rem] overflow-auto">
                {tree.length === 0 ? (
                  <p className="text-sm text-slate-500">The manifest is empty.</p>
                ) : (
                  <ManifestNodeList
                    nodes={tree}
                    depth={0}
                    selectedPath={selectedFile.path}
                    onSelect={(node) => void selectFile(node)}
                  />
                )}
              </div>
            ) : null}
          </div>
          <div className="min-w-0 p-4">
            {selectedFile.status === "idle" ? (
              <p className="text-sm text-slate-500">
                Select a file to view its UTF-8 contents. The backend caps file
                reads at 2 MiB.
              </p>
            ) : null}
            {selectedFile.status === "loading" ? (
              <p className="text-sm text-slate-500">Loading file…</p>
            ) : null}
            {selectedFile.status === "error" ? (
              <InlineAlert>
                {selectedFile.message ?? "Could not load the file."}
              </InlineAlert>
            ) : null}
            {selectedFile.status === "ready" ? (
              <div>
                <div className="flex flex-wrap items-baseline justify-between gap-2">
                  <p className="break-all font-mono text-xs text-slate-700">
                    {selectedFile.path}
                  </p>
                  <p className="text-xs text-slate-500">
                    {formatBytes(selectedFile.sizeBytes)} · sha256{" "}
                    <span className="font-mono">
                      {shortId(selectedFile.entry?.sha256 ?? "", 12)}
                    </span>
                  </p>
                </div>
                <pre className="mt-3 max-h-[28rem] overflow-auto whitespace-pre-wrap break-words rounded-lg border border-slate-200 bg-slate-50 p-3 font-mono text-xs leading-5 text-slate-800" data-testid="file-content">
                  {selectedFile.content}
                </pre>
              </div>
            ) : null}
          </div>
        </div>
      </Card>
    </div>
  );
}
