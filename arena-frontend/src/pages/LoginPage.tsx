import { useState, type FormEvent } from "react";
import { Navigate, useLocation, useNavigate } from "react-router";
import { useAuth } from "@/auth/AuthContext";
import { Button, InlineAlert } from "@/components/ui";

function isRecord(value: unknown): value is Record<string, unknown> {
  return typeof value === "object" && value !== null;
}

function loginErrorMessage(cause: unknown): string {
  if (cause instanceof Error) {
    if (cause.message.includes("401") || /unauthorized|invalid bearer/i.test(cause.message)) {
      return "The API rejected this token. Check ARENA_TOKEN and try again.";
    }
    return cause.message;
  }
  return "Could not verify the token against /api/health.";
}

export function LoginPage() {
  const { token, login } = useAuth();
  const location = useLocation();
  const navigate = useNavigate();
  const state = location.state;
  const from =
    isRecord(state) && typeof state.from === "string" && !state.from.startsWith("/login")
      ? state.from
      : "/";
  const [value, setValue] = useState("");
  const [showToken, setShowToken] = useState(false);
  const [submitting, setSubmitting] = useState(false);
  const [error, setError] = useState<string | null>(null);

  if (token) {
    return <Navigate to={from} replace />;
  }

  const onSubmit = async (event: FormEvent<HTMLFormElement>) => {
    event.preventDefault();
    setError(null);
    setSubmitting(true);
    try {
      await login(value);
      navigate(from, { replace: true });
    } catch (cause) {
      setError(loginErrorMessage(cause));
    } finally {
      setSubmitting(false);
    }
  };

  return (
    <div className="flex min-h-screen items-center justify-center bg-slate-950 px-4 py-10">
      <div className="w-full max-w-md">
        <div className="mb-6 flex items-center gap-3">
          <span className="flex size-10 items-center justify-center rounded-xl bg-emerald-500/15 text-emerald-400 ring-1 ring-emerald-500/30">
            <svg
              viewBox="0 0 24 24"
              fill="none"
              stroke="currentColor"
              strokeWidth="1.8"
              className="size-5"
              aria-hidden="true"
            >
              <path d="M4 19V5m0 14h16" strokeLinecap="round" />
              <path d="M7 16v-4m4 4V8m4 8v-6m4 6V7" strokeLinecap="round" />
            </svg>
          </span>
          <div>
            <p className="text-lg font-semibold text-white">Arena admin</p>
            <p className="text-xs text-slate-400">Model evaluation control panel</p>
          </div>
        </div>

        <div className="rounded-2xl border border-slate-800 bg-white p-6 shadow-2xl sm:p-8">
          <h1 className="text-xl font-semibold tracking-tight text-slate-900">
            Sign in
          </h1>
          <p className="mt-1 text-sm text-slate-600">
            Enter the Arena bearer token. Access is verified against the
            backend health endpoint before it is stored.
          </p>

          <form className="mt-6 space-y-4" onSubmit={onSubmit}>
            <div>
              <label
                htmlFor="arena-token"
                className="block text-sm font-medium text-slate-700"
              >
                Arena token
              </label>
              <div className="mt-1 flex gap-2">
                <input
                  id="arena-token"
                  name="arena-token"
                  type={showToken ? "text" : "password"}
                  autoComplete="off"
                  autoCapitalize="none"
                  autoCorrect="off"
                  spellCheck={false}
                  required
                  placeholder="ARENA_TOKEN"
                  value={value}
                  onChange={(event) => setValue(event.target.value)}
                  className="min-w-0 flex-1 rounded-md border border-slate-300 bg-white px-3 py-2 font-mono text-sm text-slate-900 shadow-sm outline-none focus:border-slate-500 focus:ring-2 focus:ring-slate-200"
                  aria-describedby="arena-token-help"
                />
                <Button
                  variant="secondary"
                  onClick={() => setShowToken((current) => !current)}
                  aria-label={showToken ? "Hide token" : "Show token"}
                >
                  {showToken ? "Hide" : "Show"}
                </Button>
              </div>
              <p id="arena-token-help" className="mt-1 text-xs text-slate-500">
                Stored in sessionStorage only; it is never written to
                localStorage, cookies or logs.
              </p>
            </div>

            {error ? <InlineAlert>{error}</InlineAlert> : null}

            <Button
              type="submit"
              className="w-full"
              disabled={submitting || value.trim().length === 0}
            >
              {submitting ? "Verifying…" : "Sign in"}
            </Button>
          </form>

          <div className="mt-6 rounded-lg bg-slate-50 px-3 py-2 text-xs text-slate-500">
            <p>
              Health endpoint:{" "}
              <code className="font-mono text-slate-700">GET /api/health</code>
            </p>
            <p className="mt-1">
              Same-origin API behind Nginx. A 401 from any request returns to
              this screen.
            </p>
          </div>
        </div>
      </div>
    </div>
  );
}
