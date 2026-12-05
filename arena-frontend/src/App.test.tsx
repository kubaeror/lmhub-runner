import { screen } from "@testing-library/react";
import { describe, expect, it } from "vitest";
import { AppRoutes } from "@/App";
import { TOKEN_STORAGE_KEY } from "@/api/client";
import { healthResponse } from "@/test/fixtures";
import { errorResponse, installApiMock, jsonResponse } from "@/test/mockApi";
import { renderWithAuth } from "@/test/render";

describe("global 401 handling", () => {
  it("clears the session token and returns to login", async () => {
    installApiMock([
      { path: "/api/health", respond: () => jsonResponse(healthResponse()) },
      {
        path: "/api/arenas",
        respond: () =>
          errorResponse(401, "missing or invalid bearer token", "unauthorized"),
      },
    ]);

    renderWithAuth(<AppRoutes />, { route: "/" });

    expect(
      await screen.findByRole("heading", { name: "Sign in" }),
    ).toBeInTheDocument();
    expect(sessionStorage.getItem(TOKEN_STORAGE_KEY)).toBeNull();
  });
});
