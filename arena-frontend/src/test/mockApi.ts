import { vi } from "vitest";

export interface RecordedRequest {
  url: URL;
  method: string;
  headers: Headers;
  body: string | null;
  signal: AbortSignal | null;
}

export interface ApiRoute {
  method?: "GET" | "POST";
  path: string;
  respond: (request: RecordedRequest) => Response | Promise<Response>;
}

export interface ApiMock {
  calls: RecordedRequest[];
  restore: () => void;
}

/**
 * Install a deterministic `fetch` mock. Unmatched requests fail loudly so a
 * typo in a page URL cannot silently exercise the wrong path.
 */
export function installApiMock(routes: ApiRoute[]): ApiMock {
  const calls: RecordedRequest[] = [];
  const mock = vi.fn(
    async (
      input: RequestInfo | URL,
      init?: RequestInit,
    ): Promise<Response> => {
      const rawUrl =
        typeof input === "string"
          ? input
          : input instanceof URL
            ? input.toString()
            : input.url;
      const url = new URL(rawUrl, "http://localhost");
      const method = (init?.method ?? "GET").toUpperCase();
      const headers = new Headers(init?.headers);
      const body = typeof init?.body === "string" ? init.body : null;
      const request: RecordedRequest = {
        url,
        method,
        headers,
        body,
        signal: init?.signal ?? null,
      };
      calls.push(request);
      const route = routes.find(
        (candidate) =>
          (candidate.method ?? "GET").toUpperCase() === method &&
          candidate.path === url.pathname,
      );
      if (!route) {
        throw new Error(`Unmocked request: ${method} ${url.pathname}${url.search}`);
      }
      return route.respond(request);
    },
  );
  vi.stubGlobal("fetch", mock);
  return {
    calls,
    restore: () => vi.unstubAllGlobals(),
  };
}

export function jsonResponse(body: unknown, status = 200): Response {
  return new Response(JSON.stringify(body), {
    status,
    headers: { "content-type": "application/json" },
  });
}

export function textResponse(text: string, status = 200): Response {
  return new Response(text, {
    status,
    headers: { "content-type": "text/plain; charset=utf-8" },
  });
}

export function errorResponse(
  status: number,
  message: string,
  code = "invalid_request",
): Response {
  return jsonResponse(
    { error: { code, message, requestId: "req-test" } },
    status,
  );
}

export interface SseMockOptions {
  failAfter?: boolean;
  hang?: boolean;
  signal?: AbortSignal | null;
}

/** Build a `text/event-stream` response from already-formatted frames. */
export function sseResponse(
  frames: string[],
  options: SseMockOptions = {},
): Response {
  const encoder = new TextEncoder();
  let settled = false;
  const stream = new ReadableStream<Uint8Array>({
    start(controller) {
      for (const frame of frames) {
        controller.enqueue(encoder.encode(frame));
      }
      if (options.hang) {
        if (options.signal) {
          const signal = options.signal;
          const abort = () => {
            if (!settled) {
              settled = true;
              try {
                controller.error(new DOMException("aborted", "AbortError"));
              } catch {
                // The stream may already be inactive.
              }
            }
          };
          if (signal.aborted) {
            abort();
          } else {
            signal.addEventListener("abort", abort, { once: true });
          }
        }
        return;
      }
      settled = true;
      if (options.failAfter) {
        controller.error(new Error("mock SSE stream failure"));
        return;
      }
      controller.close();
    },
    cancel() {
      settled = true;
    },
  });
  return new Response(stream, {
    status: 200,
    headers: { "content-type": "text/event-stream" },
  });
}
