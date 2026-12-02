import { screen } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { Route, Routes } from "react-router";
import { describe, expect, it } from "vitest";
import { TOKEN_STORAGE_KEY } from "@/api/client";
import { LoginPage } from "@/pages/LoginPage";
import { TEST_TOKEN, healthResponse } from "@/test/fixtures";
import { errorResponse, installApiMock, jsonResponse } from "@/test/mockApi";
import { renderWithAuth } from "@/test/render";

function loginRoutes() {
  return (
    <Routes>
      <Route path="/login" element={<LoginPage />} />
      <Route path="/" element={<div>Dashboard</div>} />
    </Routes>
  );
}

describe("LoginPage", () => {
  it("verifies the token with /api/health and stores it in sessionStorage", async () => {
    const api = installApiMock([
      { path: "/api/health", respond: () => jsonResponse(healthResponse()) },
    ]);
    const user = userEvent.setup();
    renderWithAuth(loginRoutes(), { route: "/login", token: null });

    await user.type(screen.getByLabelText("Arena token"), TEST_TOKEN);
    await user.click(screen.getByRole("button", { name: "Sign in" }));

    expect(await screen.findByText("Dashboard")).toBeInTheDocument();
    expect(sessionStorage.getItem(TOKEN_STORAGE_KEY)).toBe(TEST_TOKEN);

    const healthCall = api.calls.find((call) => call.url.pathname === "/api/health");
    expect(healthCall?.method).toBe("GET");
    expect(healthCall?.headers.get("authorization")).toBe(`Bearer ${TEST_TOKEN}`);
  });

  it("does not store a token the API rejects", async () => {
    installApiMock([
      {
        path: "/api/health",
        respond: () => errorResponse(401, "missing or invalid bearer token", "unauthorized"),
      },
    ]);
    const user = userEvent.setup();
    renderWithAuth(loginRoutes(), { route: "/login", token: null });

    await user.type(screen.getByLabelText("Arena token"), "bad-token");
    await user.click(screen.getByRole("button", { name: "Sign in" }));

    const alert = await screen.findByRole("alert");
    expect(alert).toHaveTextContent(/rejected|invalid/i);
    expect(sessionStorage.getItem(TOKEN_STORAGE_KEY)).toBeNull();
    expect(screen.queryByText("Dashboard")).not.toBeInTheDocument();
  });
});
