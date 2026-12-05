import {
  createContext,
  useCallback,
  useContext,
  useEffect,
  useMemo,
  useState,
  type ReactNode,
} from "react";
import {
  clearStoredToken,
  getHealth,
  readStoredToken,
  setUnauthorizedListener,
  storeToken,
} from "@/api/client";

export interface AuthContextValue {
  token: string | null;
  /** Verify the token against `/api/health` before persisting it. */
  login: (token: string) => Promise<void>;
  logout: () => void;
}

const AuthContext = createContext<AuthContextValue | null>(null);

export function AuthProvider({ children }: { children: ReactNode }) {
  const [token, setToken] = useState<string | null>(() => readStoredToken());

  useEffect(() => {
    // The API client owns token storage; this listener only mirrors the
    // logged-out state into React so protected routes redirect immediately.
    setUnauthorizedListener(() => setToken(null));
    return () => setUnauthorizedListener(null);
  }, []);

  const login = useCallback(async (candidate: string) => {
    const next = candidate.trim();
    if (!next) {
      throw new Error("Enter the Arena bearer token.");
    }
    if (/\s/.test(next)) {
      throw new Error("The token must not contain whitespace.");
    }
    await getHealth(next);
    storeToken(next);
    setToken(next);
  }, []);

  const logout = useCallback(() => {
    clearStoredToken();
    setToken(null);
  }, []);

  const value = useMemo<AuthContextValue>(
    () => ({ token, login, logout }),
    [token, login, logout],
  );

  return <AuthContext.Provider value={value}>{children}</AuthContext.Provider>;
}

export function useAuth(): AuthContextValue {
  const value = useContext(AuthContext);
  if (!value) {
    throw new Error("useAuth must be used inside AuthProvider");
  }
  return value;
}
