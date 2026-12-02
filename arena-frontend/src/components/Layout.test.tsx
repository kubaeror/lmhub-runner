import { screen, waitFor } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { describe, expect, it } from "vitest";
import { AppRoutes } from "@/App";
import { healthResponse } from "@/test/fixtures";
import { installApiMock, jsonResponse } from "@/test/mockApi";
import { renderWithAuth } from "@/test/render";

describe("Layout mobile drawer", () => {
  it("closes on Escape and on the overlay", async () => {
    installApiMock([
      { path: "/api/health", respond: () => jsonResponse(healthResponse()) },
      {
        path: "/api/arenas",
        respond: () => jsonResponse({ arenas: [], next: null }),
      },
    ]);
    const user = userEvent.setup();
    renderWithAuth(<AppRoutes />, { route: "/" });

    expect(
      await screen.findByRole("heading", { name: "Arenas" }),
    ).toBeInTheDocument();
    const openButton = screen.getByRole("button", { name: "Open navigation" });

    await user.click(openButton);
    expect(openButton).toHaveAttribute("aria-expanded", "true");
    expect(screen.getByLabelText("Close navigation")).toBeInTheDocument();

    await user.keyboard("{Escape}");
    await waitFor(() => {
      expect(screen.queryByLabelText("Close navigation")).not.toBeInTheDocument();
    });
    expect(openButton).toHaveAttribute("aria-expanded", "false");

    await user.click(openButton);
    await user.click(screen.getByLabelText("Close navigation"));
    await waitFor(() => {
      expect(screen.queryByLabelText("Close navigation")).not.toBeInTheDocument();
    });
  });
});
