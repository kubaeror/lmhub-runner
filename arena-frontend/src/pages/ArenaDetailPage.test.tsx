import { screen, waitFor } from "@testing-library/react";
import { Route, Routes } from "react-router";
import { describe, expect, it } from "vitest";
import { ArenaDetailPage } from "@/pages/ArenaDetailPage";
import { arenaDetail, runRow } from "@/test/fixtures";
import {
  errorResponse,
  installApiMock,
  jsonResponse,
  sseResponse,
} from "@/test/mockApi";
import { renderWithAuth } from "@/test/render";

function arenaRoutes(pollIntervalMs: number) {
  return (
    <Routes>
      <Route
        path="/arenas/:id"
        element={<ArenaDetailPage pollIntervalMs={pollIntervalMs} />}
      />
    </Routes>
  );
}

describe("ArenaDetailPage", () => {
  it("renders arena totals and run rows", async () => {
    installApiMock([
      {
        path: "/api/arenas/arena-1",
        respond: () => jsonResponse(arenaDetail()),
      },
      {
        path: "/api/arenas/arena-1/events",
        respond: (request) =>
          sseResponse([], { hang: true, signal: request.signal }),
      },
    ]);

    renderWithAuth(arenaRoutes(10_000), { route: "/arenas/arena-1" });

    expect(await screen.findByRole("heading", { name: "Arena one" })).toBeInTheDocument();
    expect(screen.getByText("gpt-5")).toBeInTheDocument();
    expect(screen.getByText("claude-4")).toBeInTheDocument();
    expect(screen.getByText("2/2")).toBeInTheDocument();
    expect(screen.getByRole("button", { name: "Cancel arena" })).toBeDisabled();
    expect(screen.getByRole("button", { name: "Retry failed" })).toBeDisabled();
    expect(await screen.findByText("Live")).toBeInTheDocument();
  });

  it("falls back to 2s-style polling when the SSE fetch fails", async () => {
    const detail = arenaDetail({
      status: "running",
      totals: { runs: 2, finished: 1, failed: 0, costUsd: null },
      runs: [
        runRow({
          status: "running",
          agentStatus: null,
          buildStatus: null,
          previewAvailable: false,
          durationMs: null,
          costUsd: null,
          toolCallsFailed: null,
        }),
        runRow({ id: "run-2", providerId: "anthropic", modelId: "claude-4" }),
      ],
    });
    const api = installApiMock([
      {
        path: "/api/arenas/arena-1",
        respond: () => jsonResponse(detail),
      },
      {
        path: "/api/arenas/arena-1/events",
        respond: (request) =>
          sseResponse([], { failAfter: true, signal: request.signal }),
      },
    ]);

    renderWithAuth(arenaRoutes(25), { route: "/arenas/arena-1" });

    expect(await screen.findByText("Polling fallback")).toBeInTheDocument();
    expect(await screen.findByText("gpt-5")).toBeInTheDocument();
    await waitFor(
      () => {
        const detailCalls = api.calls.filter(
          (call) => call.url.pathname === "/api/arenas/arena-1",
        );
        expect(detailCalls.length).toBeGreaterThan(1);
      },
      { timeout: 1500 },
    );
  });

  it("shows and clears a stale-snapshot alert across failed and successful refreshes", async () => {
    let detailCalls = 0;
    let failRefresh = true;
    const api = installApiMock([
      {
        path: "/api/arenas/arena-1",
        respond: () => {
          detailCalls += 1;
          if (detailCalls === 1) {
            return jsonResponse(arenaDetail());
          }
          return failRefresh
            ? errorResponse(503, "backend unavailable", "s3_unavailable")
            : jsonResponse(arenaDetail());
        },
      },
      {
        path: "/api/arenas/arena-1/events",
        respond: (request) =>
          sseResponse([], { failAfter: true, signal: request.signal }),
      },
    ]);

    renderWithAuth(arenaRoutes(25), { route: "/arenas/arena-1" });

    expect(
      await screen.findByText(/Live refresh failed: backend unavailable/),
    ).toBeInTheDocument();
    expect(screen.getByText(/Showing the last loaded snapshot/)).toBeInTheDocument();
    expect(screen.getByText("gpt-5")).toBeInTheDocument();
    expect(screen.queryByText("Something went wrong")).not.toBeInTheDocument();
    await waitFor(() => {
      expect(
        api.calls.filter((call) => call.url.pathname === "/api/arenas/arena-1")
          .length,
      ).toBeGreaterThan(1);
    });

    failRefresh = false;
    await waitFor(() => {
      expect(
        screen.queryByText(/Live refresh failed: backend unavailable/),
      ).not.toBeInTheDocument();
    });
    expect(screen.getByText("gpt-5")).toBeInTheDocument();
  });

  it("appends live run.log lines from SSE", async () => {
    const frame = `event: run.log\ndata: ${JSON.stringify({
      type: "run.log",
      runId: "run-1",
      line: "building the page",
    })}\n\n`;
    installApiMock([
      {
        path: "/api/arenas/arena-1",
        respond: () => jsonResponse(arenaDetail()),
      },
      {
        path: "/api/arenas/arena-1/events",
        respond: (request) =>
          sseResponse([frame], { hang: true, signal: request.signal }),
      },
    ]);

    renderWithAuth(arenaRoutes(10_000), { route: "/arenas/arena-1" });

    expect(await screen.findByText(/building the page/)).toBeInTheDocument();
    expect(screen.getByTestId("live-mode")).toHaveTextContent("Live");
  });
});
