import { screen, within } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { Route, Routes } from "react-router";
import { describe, expect, it } from "vitest";
import { SettingsPage } from "@/pages/SettingsPage";
import { TEST_TOKEN, healthResponse } from "@/test/fixtures";
import { installApiMock, jsonResponse } from "@/test/mockApi";
import { renderWithAuth } from "@/test/render";

function settingsRoutes() {
  return (
    <Routes>
      <Route path="/settings" element={<SettingsPage />} />
    </Routes>
  );
}

describe("SettingsPage", () => {
  it("masks the token, shows health checks and confirms a forced reindex", async () => {
    const api = installApiMock([
      { path: "/api/health", respond: () => jsonResponse(healthResponse()) },
      {
        method: "POST",
        path: "/api/reindex",
        respond: () =>
          jsonResponse({
            requestId: "req-reindex",
            generatedAt: "2026-12-01T12:05:00.000Z",
            resultCount: 4,
            skipped: [],
            indexRuns: 4,
            statsModels: 2,
            indexKey: "arena/index.json",
            statsKey: "arena/stats.json",
          }),
      },
    ]);
    const user = userEvent.setup();
    renderWithAuth(settingsRoutes(), { route: "/settings" });

    expect(await screen.findByText("Postgres database")).toBeInTheDocument();
    expect(screen.getByText("Public object store")).toBeInTheDocument();
    expect(screen.getByText("Host disk")).toBeInTheDocument();
    expect(screen.queryByText(TEST_TOKEN)).not.toBeInTheDocument();
    expect(screen.getAllByText(/sessionStorage/).length).toBeGreaterThan(0);

    await user.click(screen.getByRole("checkbox", { name: /Force reindex/ }));
    await user.click(screen.getByRole("button", { name: "Reindex public index" }));

    const dialog = screen.getByRole("dialog");
    expect(dialog).toHaveTextContent("Force reindex public index?");
    await user.click(within(dialog).getByRole("button", { name: "Force reindex" }));

    expect(await screen.findByText("Reindex complete")).toBeInTheDocument();
    expect(
      screen.getByRole("button", { name: "Reindex public index" }),
    ).toHaveFocus();
    const post = api.calls.find(
      (call) => call.method === "POST" && call.url.pathname === "/api/reindex",
    );
    expect(JSON.parse(post?.body ?? "null")).toEqual({ force: true });
  });
});
