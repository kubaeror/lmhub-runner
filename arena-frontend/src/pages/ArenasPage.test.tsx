import { screen } from "@testing-library/react";
import { describe, expect, it } from "vitest";
import { AppRoutes } from "@/App";
import { arenaSummary, healthResponse } from "@/test/fixtures";
import { installApiMock, jsonResponse } from "@/test/mockApi";
import { renderWithAuth } from "@/test/render";

describe("ArenasPage", () => {
  it("renders arena rows, statuses, totals and unknown cost", async () => {
    installApiMock([
      { path: "/api/health", respond: () => jsonResponse(healthResponse()) },
      {
        path: "/api/arenas",
        respond: () =>
          jsonResponse({
            arenas: [
              arenaSummary(),
              arenaSummary({
                id: "arena-2",
                name: "Arena two",
                status: "running",
                totals: { runs: 3, finished: 1, failed: 1, costUsd: null },
              }),
            ],
            next: null,
          }),
      },
    ]);

    renderWithAuth(<AppRoutes />, { route: "/" });

    const names = await screen.findAllByText("Arena one");
    expect(names.length).toBeGreaterThan(0);
    expect(screen.getAllByText("Arena two").length).toBeGreaterThan(0);
    expect(screen.getAllByText("Finished").length).toBeGreaterThan(0);
    expect(screen.getAllByText("Running").length).toBeGreaterThan(0);
    expect(screen.getAllByText("2/2 finished").length).toBeGreaterThan(0);
    expect(screen.getAllByText("1/3 finished").length).toBeGreaterThan(0);
    expect(screen.getAllByText("unknown").length).toBeGreaterThan(0);
    expect(screen.getAllByRole("link", { name: "New arena" }).length).toBeGreaterThan(0);
  });

  it("shows the empty state with a create action", async () => {
    installApiMock([
      { path: "/api/health", respond: () => jsonResponse(healthResponse()) },
      {
        path: "/api/arenas",
        respond: () => jsonResponse({ arenas: [], next: null }),
      },
    ]);

    renderWithAuth(<AppRoutes />, { route: "/" });

    expect(await screen.findByText("No arenas yet")).toBeInTheDocument();
    expect(screen.getByRole("link", { name: "Create the first arena" })).toBeInTheDocument();
  });
});
