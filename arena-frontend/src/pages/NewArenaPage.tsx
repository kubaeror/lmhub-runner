import { useEffect, useRef, useState, type FormEvent } from "react";
import { Link, useNavigate } from "react-router";
import { createArena, getCatalog, getTasks } from "@/api/client";
import type {
  CreateArenaModel,
  CreateArenaRequest,
  ModelInfo,
  ProviderInfo,
  ReasoningLevel,
  TaskSummary,
} from "@/api/types";
import { REASONING_LEVELS } from "@/api/types";
import { useAuth } from "@/auth/AuthContext";
import {
  Button,
  Card,
  CardHeader,
  EmptyState,
  ErrorState,
  InlineAlert,
  LoadingState,
  PageHeader,
} from "@/components/ui";
import { errorMessage } from "@/utils/errors";
import { plural } from "@/utils/format";

interface ModelRow {
  key: string;
  providerId: string;
  modelId: string;
  reasoning: ReasoningLevel;
}

function reasoningLevelsFor(model: ModelInfo | undefined): readonly ReasoningLevel[] {
  const declared = model?.capabilities.reasoning_levels;
  return declared && declared.length > 0 ? declared : REASONING_LEVELS;
}

function isReasoningLevel(value: string): value is ReasoningLevel {
  return (REASONING_LEVELS as readonly string[]).includes(value);
}

export function NewArenaPage() {
  const navigate = useNavigate();
  const { token } = useAuth();
  const rowCounter = useRef(2);
  const [tasks, setTasks] = useState<TaskSummary[]>([]);
  const [providers, setProviders] = useState<ProviderInfo[]>([]);
  const [dataLoading, setDataLoading] = useState(true);
  const [dataError, setDataError] = useState<string | null>(null);
  const [reloadKey, setReloadKey] = useState(0);

  const [name, setName] = useState("");
  const [taskId, setTaskId] = useState("");
  const [rows, setRows] = useState<ModelRow[]>([
    { key: "row-1", providerId: "", modelId: "", reasoning: "high" },
  ]);
  const [repetitions, setRepetitions] = useState("1");
  const [budget, setBudget] = useState("");
  const [submitting, setSubmitting] = useState(false);
  const [formError, setFormError] = useState<string | null>(null);

  useEffect(() => {
    const controller = new AbortController();
    let disposed = false;
    setDataLoading(true);
    setDataError(null);
    Promise.all([getTasks(controller.signal), getCatalog(controller.signal)])
      .then(([taskList, catalog]) => {
        if (disposed) {
          return;
        }
        setTasks(taskList);
        setProviders(catalog.providers);
        setTaskId((current) => current || taskList[0]?.id || "");
      })
      .catch((cause: unknown) => {
        if (!disposed && !controller.signal.aborted) {
          setDataError(errorMessage(cause));
        }
      })
      .finally(() => {
        if (!disposed) {
          setDataLoading(false);
        }
      });
    return () => {
      disposed = true;
      controller.abort();
    };
  }, [reloadKey]);

  const selectedTask = tasks.find((task) => task.id === taskId);

  const updateRow = (key: string, patch: Partial<ModelRow>) => {
    setRows((current) =>
      current.map((row) => (row.key === key ? { ...row, ...patch } : row)),
    );
  };

  const providerFor = (row: ModelRow): ProviderInfo | undefined =>
    providers.find((provider) => provider.id === row.providerId);

  const modelFor = (row: ModelRow): ModelInfo | undefined =>
    providerFor(row)?.models.find((model) => model.id === row.modelId);

  const onProviderChange = (row: ModelRow, providerId: string) => {
    updateRow(row.key, {
      providerId,
      modelId: "",
      reasoning: "high",
    });
  };

  const onModelChange = (row: ModelRow, modelId: string) => {
    const provider = providerFor(row);
    const model = provider?.models.find((candidate) => candidate.id === modelId);
    const levels = reasoningLevelsFor(model);
    updateRow(row.key, {
      modelId,
      reasoning: levels.includes(row.reasoning) ? row.reasoning : levels[0],
    });
  };

  const addRow = () => {
    if (rows.length >= 100) {
      return;
    }
    const key = `row-${rowCounter.current}`;
    rowCounter.current += 1;
    setRows((current) => [
      ...current,
      { key, providerId: "", modelId: "", reasoning: "high" },
    ]);
  };

  const removeRow = (key: string) => {
    setRows((current) =>
      current.length === 1 ? current : current.filter((row) => row.key !== key),
    );
  };

  const repetitionsNumber = Number.parseInt(repetitions, 10);
  const plannedRuns =
    Number.isFinite(repetitionsNumber) && repetitionsNumber > 0
      ? rows.length * repetitionsNumber
      : null;

  const validate = (): string | null => {
    const trimmedName = name.trim();
    if (!trimmedName) {
      return "Enter an arena name.";
    }
    if (new TextEncoder().encode(trimmedName).length > 200) {
      return "Arena names must be at most 200 bytes.";
    }
    if (!taskId) {
      return "Choose a task.";
    }
    if (rows.length === 0) {
      return "Add at least one model.";
    }
    if (rows.length > 100) {
      return "An arena can have at most 100 model rows.";
    }
    for (const [index, row] of rows.entries()) {
      if (!row.providerId || !row.modelId) {
        return `Choose a provider and model for row ${index + 1}.`;
      }
    }
    if (!/^\d+$/.test(repetitions) || repetitionsNumber < 1) {
      return "Repetitions must be a whole number of at least 1.";
    }
    if (repetitionsNumber > 1000) {
      return "Repetitions must be at most 1000.";
    }
    if (plannedRuns !== null && plannedRuns > 10_000) {
      return "Models × repetitions must not exceed 10,000 runs.";
    }
    if (budget.trim() !== "") {
      const parsed = Number(budget);
      if (!Number.isFinite(parsed) || parsed < 0) {
        return "Budget must be a finite non-negative USD amount.";
      }
    }
    const seen = new Set<string>();
    for (const row of rows) {
      const tuple = `${row.providerId}/${row.modelId}/${row.reasoning}`;
      if (seen.has(tuple)) {
        return `Duplicate model ${row.providerId}/${row.modelId} with reasoning ${row.reasoning}. Use a different reasoning level or remove the duplicate row.`;
      }
      seen.add(tuple);
    }
    return null;
  };

  const onSubmit = async (event: FormEvent<HTMLFormElement>) => {
    event.preventDefault();
    setFormError(null);
    const problem = validate();
    if (problem) {
      setFormError(problem);
      return;
    }
    const models: CreateArenaModel[] = rows.map((row) => ({
      providerId: row.providerId,
      modelId: row.modelId,
      reasoning: isReasoningLevel(row.reasoning) ? row.reasoning : "high",
    }));
    const body: CreateArenaRequest = {
      name: name.trim(),
      taskId,
      models,
      repetitions: repetitionsNumber,
    };
    if (budget.trim() !== "") {
      body.maxCostUsd = Number(budget);
    }
    setSubmitting(true);
    try {
      const created = await createArena(body);
      navigate(`/arenas/${created.arenaId}`);
    } catch (cause) {
      setFormError(errorMessage(cause));
    } finally {
      setSubmitting(false);
    }
  };

  return (
    <div>
      <PageHeader
        title="New arena"
        description="Pick one task, the models to compare and how many repetitions each route should run. The API resolves models against the live catalog."
        back={
          <Link
            to="/"
            className="text-sm font-medium text-slate-500 hover:text-slate-900"
          >
            ← Arenas
          </Link>
        }
      />

      {dataLoading ? <LoadingState label="Loading tasks and catalog…" /> : null}

      {!dataLoading && dataError ? (
        <ErrorState
          message={dataError}
          onRetry={() => setReloadKey((key) => key + 1)}
        />
      ) : null}

      {!dataLoading && !dataError ? (
        tasks.length === 0 ? (
          <EmptyState
            title="No task definitions"
            description="The backend found no valid task TOML files in ARENA_TASKS_DIR. Add a task before creating an arena."
          />
        ) : (
          <form className="max-w-5xl space-y-5" onSubmit={onSubmit}>
            {!token ? (
              <InlineAlert tone="amber">
                You are not signed in; reload and sign in again.
              </InlineAlert>
            ) : null}
            {formError ? <InlineAlert>{formError}</InlineAlert> : null}

            <Card>
              <CardHeader
                title="Basics"
                description="The name is free-form; the task determines the prompt and dependency pins."
              />
              <div className="grid gap-4 p-4 sm:p-5 lg:grid-cols-2">
                <div className="lg:col-span-2">
                  <label
                    htmlFor="arena-name"
                    className="block text-sm font-medium text-slate-700"
                  >
                    Arena name
                  </label>
                  <input
                    id="arena-name"
                    value={name}
                    onChange={(event) => setName(event.target.value)}
                    placeholder="e.g. website-2026-12 — GPT vs Claude"
                    maxLength={200}
                    required
                    className="mt-1 w-full rounded-md border border-slate-300 bg-white px-3 py-2 text-sm shadow-sm outline-none focus:border-slate-500 focus:ring-2 focus:ring-slate-200"
                  />
                  <p className="mt-1 text-xs text-slate-500">
                    Must not be empty, contain control characters or exceed 200
                    bytes.
                  </p>
                </div>

                <div>
                  <label
                    htmlFor="arena-task"
                    className="block text-sm font-medium text-slate-700"
                  >
                    Task
                  </label>
                  <select
                    id="arena-task"
                    value={taskId}
                    onChange={(event) => setTaskId(event.target.value)}
                    required
                    className="mt-1 w-full rounded-md border border-slate-300 bg-white px-3 py-2 text-sm shadow-sm outline-none focus:border-slate-500 focus:ring-2 focus:ring-slate-200"
                  >
                    {tasks.map((task) => (
                      <option key={task.id} value={task.id}>
                        {task.id} (v{task.version})
                      </option>
                    ))}
                  </select>
                </div>

                <div className="rounded-lg border border-slate-200 bg-slate-50 p-3 text-xs text-slate-600">
                  {selectedTask ? (
                    <>
                      <p className="font-medium text-slate-800">
                        {selectedTask.id} · version {selectedTask.version}
                      </p>
                      <p className="mt-1 break-all font-mono text-[11px] text-slate-500">
                        prompt {selectedTask.promptSha256.slice(0, 24)}…
                      </p>
                      <p className="mt-2 text-slate-500">
                        {Object.keys(selectedTask.dependencies).length === 0
                          ? "No pinned dependencies."
                          : "Pinned dependencies:"}
                      </p>
                      {Object.keys(selectedTask.dependencies).length > 0 ? (
                        <div className="mt-1 flex flex-wrap gap-1">
                          {Object.entries(selectedTask.dependencies).map(
                            ([dependency, version]) => (
                              <span
                                key={dependency}
                                className="rounded bg-white px-1.5 py-0.5 font-mono text-[11px] text-slate-600 ring-1 ring-inset ring-slate-200"
                              >
                                {dependency}@{version}
                              </span>
                            ),
                          )}
                        </div>
                      ) : null}
                    </>
                  ) : (
                    <p>Choose a task to see its dependency summary.</p>
                  )}
                </div>
              </div>
            </Card>

            <Card>
              <CardHeader
                title="Models"
                description="Each row becomes one model route. Duplicate provider/model/reasoning tuples are rejected by the API."
                actions={
                  <Button
                    variant="secondary"
                    size="sm"
                    onClick={addRow}
                    disabled={rows.length >= 100}
                  >
                    Add model
                  </Button>
                }
              />
              <div className="space-y-3 p-4 sm:p-5">
                {rows.map((row, index) => {
                  const provider = providerFor(row);
                  const model = modelFor(row);
                  const levels = reasoningLevelsFor(model);
                  return (
                    <fieldset
                      key={row.key}
                      className="rounded-lg border border-slate-200 bg-slate-50 p-3"
                    >
                      <legend className="px-1 text-xs font-semibold uppercase tracking-wide text-slate-500">
                        Model {index + 1}
                      </legend>
                      <div className="grid gap-3 md:grid-cols-[1fr_1fr_10rem_auto]">
                        <div>
                          <label
                            htmlFor={`provider-${row.key}`}
                            className="block text-xs font-medium text-slate-600"
                          >
                            Provider
                          </label>
                          <select
                            id={`provider-${row.key}`}
                            aria-label={`Provider ${index + 1}`}
                            value={row.providerId}
                            onChange={(event) =>
                              onProviderChange(row, event.target.value)
                            }
                            required
                            className="mt-1 w-full rounded-md border border-slate-300 bg-white px-2.5 py-2 text-sm shadow-sm outline-none focus:border-slate-500 focus:ring-2 focus:ring-slate-200"
                          >
                            <option value="">Select provider…</option>
                            {providers.map((candidate) => (
                              <option key={candidate.id} value={candidate.id}>
                                {candidate.name} ({candidate.id})
                              </option>
                            ))}
                          </select>
                        </div>
                        <div>
                          <label
                            htmlFor={`model-${row.key}`}
                            className="block text-xs font-medium text-slate-600"
                          >
                            Model
                          </label>
                          <select
                            id={`model-${row.key}`}
                            aria-label={`Model ${index + 1}`}
                            value={row.modelId}
                            onChange={(event) =>
                              onModelChange(row, event.target.value)
                            }
                            disabled={!provider}
                            required
                            className="mt-1 w-full rounded-md border border-slate-300 bg-white px-2.5 py-2 text-sm shadow-sm outline-none focus:border-slate-500 focus:ring-2 focus:ring-slate-200 disabled:text-slate-400"
                          >
                            <option value="">
                              {provider ? "Select model…" : "Choose provider first"}
                            </option>
                            {provider?.models.map((candidate) => (
                              <option key={candidate.id} value={candidate.id}>
                                {candidate.name === candidate.id
                                  ? candidate.id
                                  : `${candidate.name} (${candidate.id})`}
                              </option>
                            ))}
                          </select>
                        </div>
                        <div>
                          <label
                            htmlFor={`reasoning-${row.key}`}
                            className="block text-xs font-medium text-slate-600"
                          >
                            Reasoning
                          </label>
                          <select
                            id={`reasoning-${row.key}`}
                            aria-label={`Reasoning ${index + 1}`}
                            value={row.reasoning}
                            onChange={(event) => {
                              const value = event.target.value;
                              if (isReasoningLevel(value)) {
                                updateRow(row.key, { reasoning: value });
                              }
                            }}
                            className="mt-1 w-full rounded-md border border-slate-300 bg-white px-2.5 py-2 text-sm shadow-sm outline-none focus:border-slate-500 focus:ring-2 focus:ring-slate-200"
                          >
                            {levels.map((level) => (
                              <option key={level} value={level}>
                                {level}
                              </option>
                            ))}
                          </select>
                        </div>
                        <div className="flex items-end">
                          <Button
                            variant="ghost"
                            size="sm"
                            onClick={() => removeRow(row.key)}
                            disabled={rows.length === 1}
                            aria-label={`Remove model ${index + 1}`}
                          >
                            Remove
                          </Button>
                        </div>
                      </div>
                      {model ? (
                        <p className="mt-2 text-[11px] text-slate-500">
                          {model.family ? `${model.family} · ` : ""}
                          {model.context_window
                            ? `context ${model.context_window.toLocaleString()} tokens · `
                            : ""}
                          {model.capabilities.reasoning
                            ? "reasoning model"
                            : "no declared reasoning support"}
                        </p>
                      ) : null}
                    </fieldset>
                  );
                })}
              </div>
            </Card>

            <Card>
              <CardHeader
                title="Run policy"
                description="Repetitions apply to every model row. Budget is optional and stored on the arena."
              />
              <div className="grid gap-4 p-4 sm:p-5 md:grid-cols-3">
                <div>
                  <label
                    htmlFor="arena-repetitions"
                    className="block text-sm font-medium text-slate-700"
                  >
                    Repetitions
                  </label>
                  <input
                    id="arena-repetitions"
                    type="number"
                    min={1}
                    max={1000}
                    step={1}
                    value={repetitions}
                    onChange={(event) => setRepetitions(event.target.value)}
                    required
                    className="mt-1 w-full rounded-md border border-slate-300 bg-white px-3 py-2 text-sm shadow-sm outline-none focus:border-slate-500 focus:ring-2 focus:ring-slate-200"
                  />
                  <p className="mt-1 text-xs text-slate-500">1–1000 per model.</p>
                </div>
                <div>
                  <label
                    htmlFor="arena-budget"
                    className="block text-sm font-medium text-slate-700"
                  >
                    Budget (USD)
                  </label>
                  <input
                    id="arena-budget"
                    type="number"
                    min={0}
                    step="0.01"
                    inputMode="decimal"
                    value={budget}
                    onChange={(event) => setBudget(event.target.value)}
                    placeholder="No budget"
                    className="mt-1 w-full rounded-md border border-slate-300 bg-white px-3 py-2 text-sm shadow-sm outline-none focus:border-slate-500 focus:ring-2 focus:ring-slate-200"
                  />
                  <p className="mt-1 text-xs text-slate-500">
                    Leave blank to send no `maxCostUsd`.
                  </p>
                </div>
                <div className="rounded-lg border border-slate-200 bg-slate-50 px-3 py-2">
                  <p className="text-xs font-medium uppercase tracking-wide text-slate-500">
                    Planned
                  </p>
                  <p className="mt-1 text-lg font-semibold text-slate-900">
                    {plannedRuns === null
                      ? "—"
                      : `${plannedRuns} ${plural(plannedRuns, "run")}`}
                  </p>
                  <p className="text-xs text-slate-500">
                    {rows.length} {plural(rows.length, "model")} ×{" "}
                    {Number.isFinite(repetitionsNumber) ? repetitionsNumber : "?"}{" "}
                    repetitions
                  </p>
                </div>
              </div>
            </Card>

            <div className="flex flex-wrap items-center justify-end gap-2">
              <Link
                to="/"
                className="inline-flex items-center justify-center rounded-md border border-slate-300 bg-white px-4 py-2 text-sm font-medium text-slate-800 hover:bg-slate-50"
              >
                Cancel
              </Link>
              <Button type="submit" disabled={submitting}>
                {submitting ? "Creating…" : "Create arena"}
              </Button>
            </div>
          </form>
        )
      ) : null}
    </div>
  );
}
