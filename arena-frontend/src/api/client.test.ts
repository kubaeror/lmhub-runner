import { describe, expect, it } from "vitest";
import {
  TOKEN_STORAGE_KEY,
  downloadAt,
  getLogAt,
  getManifestAt,
} from "@/api/client";
import { installApiMock, jsonResponse, textResponse } from "@/test/mockApi";

describe("asset URL authorization guard", () => {
  it("rejects cross-origin and non-/api asset URLs before fetching", async () => {
    sessionStorage.setItem(TOKEN_STORAGE_KEY, "secret-token");
    const api = installApiMock([]);

    await expect(
      getManifestAt("https://evil.example/api/runs/run-1/manifest"),
    ).rejects.toThrow(/refusing to send the bearer token/i);
    await expect(
      getLogAt("//evil.example/api/runs/run-1/log?name=build"),
    ).rejects.toThrow(/refusing to send the bearer token/i);
    await expect(
      downloadAt("data:application/gzip;base64,AAAA"),
    ).rejects.toThrow(/refusing to send the bearer token/i);
    await expect(getManifestAt("/apian/runs/run-1/manifest")).rejects.toThrow(
      /refusing to send the bearer token/i,
    );

    expect(api.calls).toHaveLength(0);
  });

  it("allows same-origin /api asset URLs and adds the bearer header", async () => {
    sessionStorage.setItem(TOKEN_STORAGE_KEY, "secret-token");
    const api = installApiMock([
      {
        path: "/api/runs/run-1/manifest",
        respond: () =>
          jsonResponse({
            runId: "run-1",
            model: "gpt-5",
            generatedAt: "2026-12-01T12:00:00.000Z",
            entries: [],
          }),
      },
      {
        path: "/api/runs/run-1/log",
        respond: () => textResponse("Build OK\n"),
      },
      {
        path: "/api/runs/run-1/source",
        respond: () =>
          new Response("source-bytes", {
            status: 200,
            headers: { "content-type": "application/gzip" },
          }),
      },
    ]);

    await expect(getManifestAt("/api/runs/run-1/manifest")).resolves.toMatchObject({
      runId: "run-1",
    });
    await expect(
      getLogAt("/api/runs/run-1/log?name=build"),
    ).resolves.toBe("Build OK\n");
    const source = await downloadAt("/api/runs/run-1/source");
    expect(await source.text()).toBe("source-bytes");

    expect(api.calls.map((call) => call.headers.get("authorization"))).toEqual([
      "Bearer secret-token",
      "Bearer secret-token",
      "Bearer secret-token",
    ]);
    const sourceCall = api.calls.find(
      (call) => call.url.pathname === "/api/runs/run-1/source",
    );
    expect(sourceCall?.headers.get("accept")).toBe("application/gzip");
  });
});
