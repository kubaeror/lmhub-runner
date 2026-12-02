import { describe, expect, it, vi } from "vitest";
import { connectSse } from "@/api/sse";
import { installApiMock, sseResponse } from "@/test/mockApi";

describe("connectSse", () => {
  it("sends the bearer header and parses retry, comments and data frames", async () => {
    const payload = JSON.stringify({
      type: "run.log",
      runId: "run-1",
      line: "compiling",
    });
    const api = installApiMock([
      {
        path: "/api/arenas/arena-1/events",
        respond: () =>
          sseResponse([
            ": keep-alive\n\n",
            "retry: 2500\n\n",
            `event: run.log\ndata: ${payload}\n\n`,
          ]),
      },
    ]);
    const onFrame = vi.fn();
    const onRetry = vi.fn();
    const onOpen = vi.fn();
    const controller = new AbortController();

    await expect(
      connectSse("/api/arenas/arena-1/events", {
        token: "secret-token",
        signal: controller.signal,
        onOpen,
        onRetry,
        onFrame,
      }),
    ).rejects.toThrow("SSE stream closed");

    expect(api.calls[0]?.headers.get("authorization")).toBe("Bearer secret-token");
    expect(api.calls[0]?.headers.get("accept")).toBe("text/event-stream");
    expect(onOpen).toHaveBeenCalledTimes(1);
    expect(onRetry).toHaveBeenCalledWith(2500);
    expect(onFrame).toHaveBeenCalledWith({
      event: "run.log",
      data: payload,
      id: undefined,
      retry: undefined,
    });
  });
});
