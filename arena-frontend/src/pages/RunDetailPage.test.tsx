import { screen, waitFor, within } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { Route, Routes, useNavigate } from "react-router";
import { describe, expect, it } from "vitest";
import { RunDetailPage } from "@/pages/RunDetailPage";
import { artifactManifest, resultV2, runDetail } from "@/test/fixtures";
import {
  errorResponse,
  installApiMock,
  jsonResponse,
  textResponse,
} from "@/test/mockApi";
import { renderWithAuth } from "@/test/render";

function runRoutes(refreshIntervalMs?: number) {
  return (
    <Routes>
      <Route
        path="/runs/:id"
        element={<RunDetailPage refreshIntervalMs={refreshIntervalMs} />}
      />
    </Routes>
  );
}

function logAndManifestRoutes(runId = "run-1") {
  return [
    {
      path: `/api/runs/${runId}/log`,
      respond: (request: { url: URL }) =>
        request.url.searchParams.get("name") === "install"
          ? textResponse("Installed dependencies\n")
          : textResponse("Build OK\n"),
    },
    {
      path: `/api/runs/${runId}/manifest`,
      respond: () => jsonResponse(artifactManifest()),
    },
  ];
}

describe("RunDetailPage", () => {
  it("renders the result, build logs, manifest tree and file viewer", async () => {
    const api = installApiMock([
      {
        path: "/api/runs/run-1",
        respond: () => jsonResponse(runDetail()),
      },
      {
        path: "/api/runs/run-1/log",
        respond: (request) =>
          request.url.searchParams.get("name") === "install"
            ? textResponse("Installed dependencies\n")
            : textResponse("Build OK\n<script>alert(1)</script>\n"),
      },
      {
        path: "/api/runs/run-1/manifest",
        respond: () => jsonResponse(artifactManifest()),
      },
      {
        path: "/api/runs/run-1/file",
        respond: (request) => {
          const path = request.url.searchParams.get("path");
          return jsonResponse({
            path,
            sizeBytes: 18,
            content: 'console.log("hi");\n',
          });
        },
      },
    ]);
    const user = userEvent.setup();
    renderWithAuth(runRoutes(), { route: "/runs/run-1" });

    expect(await screen.findByRole("heading", { name: "gpt-5" })).toBeInTheDocument();
    expect(screen.getByText("Result summary")).toBeInTheDocument();
    expect(screen.getAllByText("Success").length).toBeGreaterThan(0);
    expect(screen.getByText("one tool call failed")).toBeInTheDocument();

    await waitFor(() => {
      expect(screen.getByTestId("log-content")).toHaveTextContent("Build OK");
    });
    const log = screen.getByTestId("log-content");
    expect(log).toHaveTextContent("<script>alert(1)</script>");
    expect(log.querySelector("script")).toBeNull();

    await user.click(screen.getByRole("button", { name: /^install/ }));
    await waitFor(() => {
      expect(screen.getByTestId("log-content")).toHaveTextContent(
        "Installed dependencies",
      );
    });

    expect(await screen.findByText("Source manifest")).toBeInTheDocument();
    const mainFile = await screen.findByRole("button", { name: "main.tsx" });
    expect(screen.getByRole("button", { name: "README.md" })).toBeInTheDocument();
    await user.click(mainFile);

    await waitFor(() => {
      expect(screen.getByTestId("file-content")).toHaveTextContent(
        'console.log("hi");',
      );
    });
    const fileCall = api.calls.find(
      (call) => call.url.pathname === "/api/runs/run-1/file",
    );
    expect(fileCall?.url.searchParams.get("path")).toBe("src/main.tsx");
    expect(
      screen.getByRole("button", { name: "Download source" }),
    ).toBeInTheDocument();
  });

  it("renders unknown cache tokens and hit rate as unknown, never zero", async () => {
    const result = resultV2({
      tokenUsage: {
        prompt: 1000,
        completion: 2000,
        total: 3000,
        cacheReadTokens: null,
        cacheWriteTokens: null,
        cacheHitRate: null,
      },
    });
    installApiMock([
      {
        path: "/api/runs/run-1",
        respond: () => jsonResponse(runDetail({ result })),
      },
      ...logAndManifestRoutes(),
    ]);
    renderWithAuth(runRoutes(), { route: "/runs/run-1" });

    expect(await screen.findByRole("heading", { name: "gpt-5" })).toBeInTheDocument();
    const cacheLabel = screen.getByText("Cache");
    const cacheStat = cacheLabel.parentElement;
    expect(cacheStat).not.toBeNull();
    expect(within(cacheStat as HTMLElement).getByText("—")).toBeInTheDocument();
    expect(
      screen.getByText("unknown read / unknown write"),
    ).toBeInTheDocument();
    expect(screen.queryByText("0 read / 0 write")).not.toBeInTheDocument();
  });

  it("shows and clears a stale-snapshot alert when a manual refresh fails", async () => {
    let calls = 0;
    let failRefresh = true;
    const api = installApiMock([
      {
        path: "/api/runs/run-1",
        respond: () => {
          calls += 1;
          if (calls === 1) {
            return jsonResponse(runDetail());
          }
          return failRefresh
            ? errorResponse(503, "refresh unavailable", "s3_unavailable")
            : jsonResponse(runDetail());
        },
      },
      ...logAndManifestRoutes(),
    ]);
    const user = userEvent.setup();
    renderWithAuth(runRoutes(), { route: "/runs/run-1" });

    expect(await screen.findByRole("heading", { name: "gpt-5" })).toBeInTheDocument();
    await user.click(screen.getByRole("button", { name: "Refresh" }));

    expect(
      await screen.findByText(/Live refresh failed: refresh unavailable/),
    ).toBeInTheDocument();
    expect(screen.getByText(/Showing the last loaded snapshot/)).toBeInTheDocument();
    expect(screen.getByRole("heading", { name: "gpt-5" })).toBeInTheDocument();
    expect(screen.getByText("Result summary")).toBeInTheDocument();
    await waitFor(() => {
      expect(
        api.calls.filter((call) => call.url.pathname === "/api/runs/run-1")
          .length,
      ).toBe(2);
    });

    failRefresh = false;
    await user.click(screen.getByRole("button", { name: "Retry refresh" }));
    await waitFor(() => {
      expect(
        screen.queryByText(/Live refresh failed: refresh unavailable/),
      ).not.toBeInTheDocument();
    });
    expect(screen.getByRole("heading", { name: "gpt-5" })).toBeInTheDocument();
  });

  it("queues the auto-refresh instead of cancelling a slow in-flight request", async () => {
    let calls = 0;
    let resolveSlow: ((response: Response) => void) | undefined;
    const running = runDetail({
      status: "running",
      agentStatus: null,
      buildStatus: null,
      previewAvailable: false,
      result: null,
    });
    installApiMock([
      {
        path: "/api/runs/run-1",
        respond: () => {
          calls += 1;
          if (calls === 1) {
            return jsonResponse(running);
          }
          if (calls === 2) {
            return new Promise<Response>((resolve) => {
              resolveSlow = resolve;
            });
          }
          return jsonResponse(running);
        },
      },
      ...logAndManifestRoutes(),
    ]);
    renderWithAuth(runRoutes(25), { route: "/runs/run-1" });

    expect(await screen.findByRole("heading", { name: "gpt-5" })).toBeInTheDocument();
    await waitFor(() => {
      expect(resolveSlow).toBeDefined();
    });
    // Wait past another interval tick: a queued refresh must not start a
    // second request while the slow request is still in flight.
    await new Promise((resolve) => window.setTimeout(resolve, 320));
    expect(calls).toBe(2);

    resolveSlow?.(jsonResponse(running));
    await waitFor(() => {
      expect(calls).toBeGreaterThanOrEqual(3);
    });
  });

  it("aborts an in-flight source file request on run-id change", async () => {
    function NavigationHarness() {
      const navigate = useNavigate();
      return (
        <div>
          <button type="button" onClick={() => navigate("/runs/run-2")}>
            Open run 2
          </button>
          <RunDetailPage refreshIntervalMs={60_000} />
        </div>
      );
    }

    const api = installApiMock([
      {
        path: "/api/runs/run-1",
        respond: () => jsonResponse(runDetail()),
      },
      ...logAndManifestRoutes("run-1"),
      {
        path: "/api/runs/run-1/file",
        respond: () => new Promise<Response>(() => undefined),
      },
      {
        path: "/api/runs/run-2",
        respond: () =>
          jsonResponse(
            runDetail({ id: "run-2", modelId: "claude-4", arenaId: "arena-1" }),
          ),
      },
      ...logAndManifestRoutes("run-2"),
    ]);
    const user = userEvent.setup();
    renderWithAuth(
      <Routes>
        <Route path="/runs/:id" element={<NavigationHarness />} />
      </Routes>,
      { route: "/runs/run-1" },
    );

    expect(await screen.findByRole("heading", { name: "gpt-5" })).toBeInTheDocument();
    const mainFile = await screen.findByRole("button", { name: "main.tsx" });
    await user.click(mainFile);
    await waitFor(() => {
      expect(
        api.calls.find((call) => call.url.pathname === "/api/runs/run-1/file"),
      ).toBeDefined();
    });
    const fileCall = api.calls.find(
      (call) => call.url.pathname === "/api/runs/run-1/file",
    );
    expect(fileCall?.signal?.aborted).toBe(false);

    await user.click(screen.getByRole("button", { name: "Open run 2" }));
    expect(
      await screen.findByRole("heading", { name: "claude-4" }),
    ).toBeInTheDocument();
    await waitFor(() => {
      expect(fileCall?.signal?.aborted).toBe(true);
    });
  });
});
