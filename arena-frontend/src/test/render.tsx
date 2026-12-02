import { render } from "@testing-library/react";
import type { ReactElement } from "react";
import { MemoryRouter } from "react-router";
import { TOKEN_STORAGE_KEY } from "@/api/client";
import { AuthProvider } from "@/auth/AuthContext";
import { TEST_TOKEN } from "@/test/fixtures";

export interface RenderOptions {
  route?: string;
  token?: string | null;
}

/** Render a route tree with the real auth provider and a memory router. */
export function renderWithAuth(
  ui: ReactElement,
  { route = "/", token = TEST_TOKEN }: RenderOptions = {},
) {
  sessionStorage.clear();
  if (token) {
    sessionStorage.setItem(TOKEN_STORAGE_KEY, token);
  }
  return render(
    <MemoryRouter initialEntries={[route]}>
      <AuthProvider>{ui}</AuthProvider>
    </MemoryRouter>,
  );
}
