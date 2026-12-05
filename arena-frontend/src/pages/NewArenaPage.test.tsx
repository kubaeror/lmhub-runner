import { screen } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { Route, Routes, useParams } from "react-router";
import { describe, expect, it } from "vitest";
import { NewArenaPage } from "@/pages/NewArenaPage";
import { catalogResponse, tasksResponse } from "@/test/fixtures";
import {
  errorResponse,
  installApiMock,
  jsonResponse,
} from "@/test/mockApi";
import { renderWithAuth } from "@/test/render";

function CreatedArena() {
  const { id } = useParams();
  return <div>Created arena {id}</div>;
}

function newArenaRoutes() {
  return (
    <Routes>
      <Route path="/arenas/new" element={<NewArenaPage />} />
      <Route path="/arenas/:id" element={<CreatedArena />} />
    </Routes>
  );
}

async function fillForm(user: ReturnType<typeof userEvent.setup>) {
  await user.type(await screen.findByLabelText("Arena name"), "My arena");
  await user.selectOptions(screen.getByLabelText("Task"), "website");
  await user.selectOptions(screen.getByLabelText("Provider 1"), "openai");
  await user.selectOptions(screen.getByLabelText("Model 1"), "gpt-5");
  await user.selectOptions(screen.getByLabelText("Reasoning 1"), "high");
  const repetitions = screen.getByLabelText("Repetitions");
  await user.clear(repetitions);
  await user.type(repetitions, "2");
}

describe("NewArenaPage", () => {
  it("submits the exact create payload and navigates to the arena", async () => {
    const api = installApiMock([
      { path: "/api/tasks", respond: () => jsonResponse(tasksResponse()) },
      { path: "/api/catalog", respond: () => jsonResponse(catalogResponse()) },
      {
        method: "POST",
        path: "/api/arenas",
        respond: () =>
          jsonResponse(
            { arenaId: "arena-42", runIds: ["run-1", "run-2"], requestId: "req-1" },
            201,
          ),
      },
    ]);
    const user = userEvent.setup();
    renderWithAuth(newArenaRoutes(), { route: "/arenas/new" });

    await fillForm(user);
    await user.type(screen.getByLabelText("Budget (USD)"), "5.50");
    await user.click(screen.getByRole("button", { name: "Create arena" }));

    expect(await screen.findByText("Created arena arena-42")).toBeInTheDocument();
    const post = api.calls.find(
      (call) => call.method === "POST" && call.url.pathname === "/api/arenas",
    );
    expect(post).toBeDefined();
    expect(JSON.parse(post?.body ?? "null")).toEqual({
      name: "My arena",
      taskId: "website",
      models: [{ providerId: "openai", modelId: "gpt-5", reasoning: "high" }],
      repetitions: 2,
      maxCostUsd: 5.5,
    });
    expect(post?.headers.get("authorization")).toBe("Bearer test-token-123");
  });

  it("shows the API's duplicate-model 422 error and omits a blank budget", async () => {
    const api = installApiMock([
      { path: "/api/tasks", respond: () => jsonResponse(tasksResponse()) },
      { path: "/api/catalog", respond: () => jsonResponse(catalogResponse()) },
      {
        method: "POST",
        path: "/api/arenas",
        respond: () =>
          errorResponse(
            422,
            "duplicate model openai/gpt-5 with reasoning high",
            "invalid_request",
          ),
      },
    ]);
    const user = userEvent.setup();
    renderWithAuth(newArenaRoutes(), { route: "/arenas/new" });

    await fillForm(user);
    await user.click(screen.getByRole("button", { name: "Create arena" }));

    const alert = await screen.findByRole("alert");
    expect(alert).toHaveTextContent(
      "duplicate model openai/gpt-5 with reasoning high",
    );
    const post = api.calls.find(
      (call) => call.method === "POST" && call.url.pathname === "/api/arenas",
    );
    const body = JSON.parse(post?.body ?? "null") as Record<string, unknown>;
    expect(body).toEqual({
      name: "My arena",
      taskId: "website",
      models: [{ providerId: "openai", modelId: "gpt-5", reasoning: "high" }],
      repetitions: 2,
    });
    expect(Object.prototype.hasOwnProperty.call(body, "maxCostUsd")).toBe(false);
    expect(screen.getByRole("button", { name: "Create arena" })).toBeEnabled();
    expect(screen.queryByText(/Created arena/)).not.toBeInTheDocument();
  });
});
