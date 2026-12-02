import type {
  ArenaDetail,
  ArenaList,
  ArtifactManifest,
  CancelArenaResponse,
  CatalogResponse,
  CreateArenaRequest,
  CreateArenaResponse,
  HealthResponse,
  ReindexResponse,
  RetryArenaResponse,
  RunDetail,
  SourceFileResponse,
  TaskSummary,
} from "./types";

/** sessionStorage key required by the admin contract. */
export const TOKEN_STORAGE_KEY = "ARENA_TOKEN";

/** The SPA and API are same-origin; Nginx proxies this prefix to the backend. */
export const API_PREFIX = "/api";

export interface ApiErrorDetails {
  status: number;
  code: string;
  requestId?: string;
}

/** Structured API failure. `message` is safe to render. */
export class ApiError extends Error {
  readonly status: number;
  readonly code: string;
  readonly requestId?: string;

  constructor(message: string, details: ApiErrorDetails) {
    super(message);
    this.name = "ApiError";
    this.status = details.status;
    this.code = details.code;
    this.requestId = details.requestId;
  }
}

type UnauthorizedListener = () => void;
let unauthorizedListener: UnauthorizedListener | null = null;

/**
 * Register the one global 401 handler (the auth provider). Keeping this as a
 * module callback avoids leaking the token into URL state and makes every
 * request path — including SSE and downloads — share logout behavior.
 */
export function setUnauthorizedListener(listener: UnauthorizedListener | null): void {
  unauthorizedListener = listener;
}

export function readStoredToken(): string | null {
  try {
    return sessionStorage.getItem(TOKEN_STORAGE_KEY);
  } catch {
    return null;
  }
}

export function storeToken(token: string): void {
  try {
    sessionStorage.setItem(TOKEN_STORAGE_KEY, token);
  } catch {
    // Storage can be unavailable in hardened browsers. The in-memory token
    // still works for this page; only persistence across reloads is lost.
  }
}

export function clearStoredToken(): void {
  try {
    sessionStorage.removeItem(TOKEN_STORAGE_KEY);
  } catch {
    // Ignore: there is nothing else to clear.
  }
}

/** Shared by fetch requests and the SSE reader. */
export function handleUnauthorized(): void {
  clearStoredToken();
  unauthorizedListener?.();
}

interface RequestOptions {
  method?: "GET" | "POST";
  /** `null` disables auth; `undefined` uses the stored session token. */
  token?: string | null;
  body?: unknown;
  signal?: AbortSignal;
  allowStatuses?: readonly number[];
  accept?: string;
}

async function perform(path: string, options: RequestOptions = {}): Promise<Response> {
  const headers = new Headers({ Accept: options.accept ?? "application/json" });
  const token = options.token === undefined ? readStoredToken() : options.token;
  if (token) {
    headers.set("Authorization", `Bearer ${token}`);
  }
  let body: BodyInit | undefined;
  if (options.body !== undefined) {
    headers.set("Content-Type", "application/json");
    body = JSON.stringify(options.body);
  }
  const response = await fetch(path, {
    method: options.method ?? "GET",
    headers,
    body,
    signal: options.signal,
    cache: "no-store",
    credentials: "omit",
  });
  if (response.status === 401) {
    handleUnauthorized();
    throw await apiErrorFromResponse(response);
  }
  if (!response.ok && !(options.allowStatuses ?? []).includes(response.status)) {
    throw await apiErrorFromResponse(response);
  }
  return response;
}

function isRecord(value: unknown): value is Record<string, unknown> {
  return typeof value === "object" && value !== null && !Array.isArray(value);
}

async function apiErrorFromResponse(response: Response): Promise<ApiError> {
  const fallback = `Request failed with status ${response.status}`;
  let text = "";
  try {
    text = await response.text();
  } catch {
    return new ApiError(fallback, { status: response.status, code: "http_error" });
  }
  if (text) {
    try {
      const value: unknown = JSON.parse(text);
      if (isRecord(value) && isRecord(value.error)) {
        const error = value.error;
        const message =
          typeof error.message === "string" && error.message.length > 0
            ? error.message
            : fallback;
        const code =
          typeof error.code === "string" && error.code.length > 0
            ? error.code
            : "http_error";
        const requestId =
          typeof error.requestId === "string" ? error.requestId : undefined;
        return new ApiError(message, { status: response.status, code, requestId });
      }
    } catch {
      // Fall through to the plain-text/status message.
    }
  }
  return new ApiError(text || fallback, {
    status: response.status,
    code: "http_error",
  });
}

async function parseJson<T>(response: Response): Promise<T> {
  const text = await response.text();
  if (!text) {
    throw new ApiError("API returned an empty response", {
      status: response.status,
      code: "response_parsing",
    });
  }
  try {
    return JSON.parse(text) as T;
  } catch {
    throw new ApiError("API returned invalid JSON", {
      status: response.status,
      code: "response_parsing",
    });
  }
}

function arenaPath(id: string): string {
  return `${API_PREFIX}/arenas/${encodeURIComponent(id)}`;
}

function runPath(id: string): string {
  return `${API_PREFIX}/runs/${encodeURIComponent(id)}`;
}

/**
 * Asset URLs come from API documents. Resolve them and refuse anything that
 * would send the bearer token off-origin or outside the same-origin `/api/`
 * proxy. The returned path is relative so `fetch` keeps its existing
 * same-origin/cache behavior.
 */
function resolveApiAssetUrl(url: string): string {
  const origin =
    typeof window !== "undefined" && window.location.origin !== "null"
      ? window.location.origin
      : "http://localhost";
  let resolved: URL;
  try {
    resolved = new URL(url, origin);
  } catch {
    throw new ApiError("Asset URL is not a valid URL", {
      status: 0,
      code: "unsafe_asset_url",
    });
  }
  if (
    resolved.origin !== origin ||
    resolved.username !== "" ||
    resolved.password !== "" ||
    !resolved.pathname.startsWith(`${API_PREFIX}/`)
  ) {
    throw new ApiError(
      `Refusing to send the bearer token to ${resolved.origin}${resolved.pathname}`,
      { status: 0, code: "unsafe_asset_url" },
    );
  }
  return `${resolved.pathname}${resolved.search}`;
}

export async function getHealth(
  token?: string,
  signal?: AbortSignal,
): Promise<HealthResponse> {
  // 503 means the token was accepted but a dependency is unhealthy; login
  // should still succeed and the UI shows the degraded status.
  const response = await perform(`${API_PREFIX}/health`, {
    token,
    signal,
    allowStatuses: [503],
  });
  return parseJson<HealthResponse>(response);
}

export async function listArenas(
  cursor?: string,
  signal?: AbortSignal,
): Promise<ArenaList> {
  const params = new URLSearchParams({ limit: "20" });
  if (cursor) {
    params.set("cursor", cursor);
  }
  const response = await perform(`${API_PREFIX}/arenas?${params.toString()}`, {
    signal,
  });
  return parseJson<ArenaList>(response);
}

export async function getArena(
  id: string,
  signal?: AbortSignal,
): Promise<ArenaDetail> {
  const response = await perform(arenaPath(id), { signal });
  return parseJson<ArenaDetail>(response);
}

export async function createArena(
  body: CreateArenaRequest,
): Promise<CreateArenaResponse> {
  const response = await perform(`${API_PREFIX}/arenas`, {
    method: "POST",
    body,
  });
  return parseJson<CreateArenaResponse>(response);
}

export async function cancelArena(id: string): Promise<CancelArenaResponse> {
  const response = await perform(`${arenaPath(id)}/cancel`, { method: "POST" });
  return parseJson<CancelArenaResponse>(response);
}

export async function retryArena(id: string): Promise<RetryArenaResponse> {
  const response = await perform(`${arenaPath(id)}/retry`, { method: "POST" });
  return parseJson<RetryArenaResponse>(response);
}

export async function getCatalog(signal?: AbortSignal): Promise<CatalogResponse> {
  const response = await perform(`${API_PREFIX}/catalog`, { signal });
  return parseJson<CatalogResponse>(response);
}

export async function getTasks(signal?: AbortSignal): Promise<TaskSummary[]> {
  const response = await perform(`${API_PREFIX}/tasks`, { signal });
  return parseJson<TaskSummary[]>(response);
}

export async function getRun(
  id: string,
  signal?: AbortSignal,
): Promise<RunDetail> {
  const response = await perform(runPath(id), { signal });
  return parseJson<RunDetail>(response);
}

export async function getManifestAt(
  url: string,
  signal?: AbortSignal,
): Promise<ArtifactManifest> {
  const response = await perform(resolveApiAssetUrl(url), { signal });
  return parseJson<ArtifactManifest>(response);
}

export async function getLogAt(
  url: string,
  signal?: AbortSignal,
): Promise<string> {
  const response = await perform(resolveApiAssetUrl(url), {
    signal,
    accept: "text/plain",
  });
  return response.text();
}

export async function getRunFile(
  id: string,
  path: string,
  signal?: AbortSignal,
): Promise<SourceFileResponse> {
  const response = await perform(
    `${runPath(id)}/file?path=${encodeURIComponent(path)}`,
    { signal },
  );
  return parseJson<SourceFileResponse>(response);
}

export async function downloadAt(
  url: string,
  signal?: AbortSignal,
): Promise<Blob> {
  const response = await perform(resolveApiAssetUrl(url), {
    signal,
    accept: "application/gzip",
  });
  return response.blob();
}

export async function reindex(force: boolean): Promise<ReindexResponse> {
  const response = await perform(`${API_PREFIX}/reindex`, {
    method: "POST",
    body: { force },
  });
  return parseJson<ReindexResponse>(response);
}

export function eventsPath(arenaId: string): string {
  return `${arenaPath(arenaId)}/events`;
}
