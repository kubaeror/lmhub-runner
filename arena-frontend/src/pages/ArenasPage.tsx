import { useEffect, useRef, useState } from "react";
import { Link } from "react-router";
import { listArenas } from "@/api/client";
import type { ArenaSummary } from "@/api/types";
import { StatusBadge } from "@/components/StatusBadge";
import {
  Button,
  Card,
  EmptyState,
  ErrorState,
  LoadingState,
  PageHeader,
  Stat,
} from "@/components/ui";
import { errorMessage } from "@/utils/errors";
import {
  formatCost,
  formatDateTime,
  plural,
} from "@/utils/format";

export function ArenasPage() {
  const [arenas, setArenas] = useState<ArenaSummary[]>([]);
  const [next, setNext] = useState<string | null>(null);
  const [loading, setLoading] = useState(true);
  const [loadingMore, setLoadingMore] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const [loadMoreError, setLoadMoreError] = useState<string | null>(null);
  const [reloadKey, setReloadKey] = useState(0);
  const mountedRef = useRef(true);

  useEffect(() => {
    mountedRef.current = true;
    return () => {
      mountedRef.current = false;
    };
  }, []);

  useEffect(() => {
    const controller = new AbortController();
    let disposed = false;
    setLoading(true);
    setError(null);
    listArenas(undefined, controller.signal)
      .then((page) => {
        if (!disposed) {
          setArenas(page.arenas);
          setNext(page.next);
        }
      })
      .catch((cause: unknown) => {
        if (!disposed && !controller.signal.aborted) {
          setError(errorMessage(cause));
        }
      })
      .finally(() => {
        if (!disposed) {
          setLoading(false);
        }
      });
    return () => {
      disposed = true;
      controller.abort();
    };
  }, [reloadKey]);

  const loadMore = async () => {
    if (!next || loadingMore) {
      return;
    }
    setLoadingMore(true);
    setLoadMoreError(null);
    try {
      const page = await listArenas(next);
      if (mountedRef.current) {
        setArenas((current) => [...current, ...page.arenas]);
        setNext(page.next);
      }
    } catch (cause) {
      if (mountedRef.current) {
        setLoadMoreError(errorMessage(cause));
      }
    } finally {
      if (mountedRef.current) {
        setLoadingMore(false);
      }
    }
  };

  const active = arenas.filter(
    (arena) => arena.status === "queued" || arena.status === "running",
  ).length;
  const failedRuns = arenas.reduce((total, arena) => total + arena.totals.failed, 0);
  const knownCost = arenas.every((arena) => arena.totals.costUsd !== null)
    ? arenas.reduce((total, arena) => total + (arena.totals.costUsd ?? 0), 0)
    : null;

  return (
    <div>
      <PageHeader
        title="Arenas"
        description="Every evaluation arena queues one run per model × repetition. Costs show as unknown when pricing is incomplete."
        actions={
          <Link
            to="/arenas/new"
            className="inline-flex items-center justify-center gap-1.5 rounded-md bg-slate-900 px-4 py-2 text-sm font-medium text-white transition-colors hover:bg-slate-700 focus-visible:outline-2 focus-visible:outline-offset-2 focus-visible:outline-slate-900"
          >
            New arena
          </Link>
        }
      />

      {!loading && !error && arenas.length > 0 ? (
        <div className="mb-5 grid grid-cols-2 gap-3 sm:grid-cols-4">
          <Stat label="Loaded" value={arenas.length} hint={plural(arenas.length, "arena")} />
          <Stat label="Active" value={active} hint="queued or running" />
          <Stat label="Failed runs" value={failedRuns} hint="across loaded arenas" />
          <Stat
            label="Cost"
            value={formatCost(knownCost)}
            hint="loaded arenas; unknown if any cost is missing"
          />
        </div>
      ) : null}

      {loading ? <LoadingState label="Loading arenas…" /> : null}

      {!loading && error ? (
        <ErrorState message={error} onRetry={() => setReloadKey((key) => key + 1)} />
      ) : null}

      {!loading && !error && arenas.length === 0 ? (
        <EmptyState
          title="No arenas yet"
          description="Create an arena to run one task across models and repetitions. Runs appear here with live status, cost and build results."
          action={
            <Link
              to="/arenas/new"
              className="inline-flex items-center justify-center rounded-md bg-slate-900 px-4 py-2 text-sm font-medium text-white hover:bg-slate-700"
            >
              Create the first arena
            </Link>
          }
        />
      ) : null}

      {!loading && !error && arenas.length > 0 ? (
        <Card>
          <div className="hidden overflow-x-auto md:block">
            <table className="min-w-full divide-y divide-slate-200 text-sm">
              <thead className="bg-slate-50 text-left text-xs font-semibold uppercase tracking-wide text-slate-500">
                <tr>
                  <th className="px-4 py-3">Arena</th>
                  <th className="px-4 py-3">Status</th>
                  <th className="px-4 py-3">Runs</th>
                  <th className="px-4 py-3">Failed</th>
                  <th className="px-4 py-3">Cost</th>
                  <th className="px-4 py-3">Created</th>
                </tr>
              </thead>
              <tbody className="divide-y divide-slate-100">
                {arenas.map((arena) => (
                  <tr key={arena.id} className="hover:bg-slate-50">
                    <td className="max-w-xs px-4 py-3">
                      <Link
                        to={`/arenas/${arena.id}`}
                        className="font-medium text-slate-900 hover:text-blue-700 hover:underline"
                      >
                        {arena.name}
                      </Link>
                      <p className="mt-0.5 font-mono text-[11px] text-slate-400">
                        {arena.id}
                      </p>
                    </td>
                    <td className="px-4 py-3">
                      <StatusBadge status={arena.status} />
                    </td>
                    <td className="px-4 py-3 text-slate-700">
                      {arena.totals.finished}/{arena.totals.runs} finished
                    </td>
                    <td className="px-4 py-3 text-slate-700">{arena.totals.failed}</td>
                    <td className="px-4 py-3 text-slate-700">
                      {formatCost(arena.totals.costUsd)}
                    </td>
                    <td className="px-4 py-3 text-slate-500">
                      {formatDateTime(arena.createdAt)}
                    </td>
                  </tr>
                ))}
              </tbody>
            </table>
          </div>

          <ul className="divide-y divide-slate-200 md:hidden">
            {arenas.map((arena) => (
              <li key={arena.id} className="p-4">
                <div className="flex items-start justify-between gap-3">
                  <Link
                    to={`/arenas/${arena.id}`}
                    className="min-w-0 font-medium text-slate-900 hover:text-blue-700"
                  >
                    <span className="block truncate">{arena.name}</span>
                    <span className="mt-0.5 block truncate font-mono text-[11px] text-slate-400">
                      {arena.id}
                    </span>
                  </Link>
                  <StatusBadge status={arena.status} />
                </div>
                <dl className="mt-3 grid grid-cols-2 gap-2 text-xs text-slate-600">
                  <div>
                    <dt className="text-slate-400">Runs</dt>
                    <dd>
                      {arena.totals.finished}/{arena.totals.runs} finished
                    </dd>
                  </div>
                  <div>
                    <dt className="text-slate-400">Failed</dt>
                    <dd>{arena.totals.failed}</dd>
                  </div>
                  <div>
                    <dt className="text-slate-400">Cost</dt>
                    <dd>{formatCost(arena.totals.costUsd)}</dd>
                  </div>
                  <div>
                    <dt className="text-slate-400">Created</dt>
                    <dd>{formatDateTime(arena.createdAt)}</dd>
                  </div>
                </dl>
              </li>
            ))}
          </ul>

          {next || loadMoreError ? (
            <div className="border-t border-slate-200 px-4 py-3">
              {loadMoreError ? (
                <p className="mb-2 text-sm text-rose-700" role="alert">
                  {loadMoreError}
                </p>
              ) : null}
              {next ? (
                <Button
                  variant="secondary"
                  size="sm"
                  onClick={() => void loadMore()}
                  disabled={loadingMore}
                >
                  {loadingMore ? "Loading…" : "Load more"}
                </Button>
              ) : null}
            </div>
          ) : null}
        </Card>
      ) : null}
    </div>
  );
}
