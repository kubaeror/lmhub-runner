import { screen, waitFor } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { Route, Routes } from "react-router";
import { describe, expect, it } from "vitest";
import { RunDetailPage } from "@/pages/RunDetailPage";
import { artifactManifest, runDetail } from "@/test/fixtures";
import {
  installApiMock,
  jsonResponse,
  textResponse,
} from "@/test/mockApi";
import { renderWithAuth } from "@/test/render";

function runRoutes() {
  return (
    <Routes>
      <Route path="/runs/:id" element={<RunDetailPage />} />
    </Routes>
  );
}

describe("RunDetailPage", () => {
  it("renders the result, build logs, manifest tree and source file viewer", async () => {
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
    expect(screen.getAllByRole("button", { name: "Download source" }).length).toBeGreaterThan(0);
  });
});
