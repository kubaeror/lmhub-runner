import { useEffect, useState } from "react";
import { NavLink, Outlet, useLocation, useNavigate } from "react-router";
import { getHealth } from "@/api/client";
import type { HealthResponse } from "@/api/types";
import { useAuth } from "@/auth/AuthContext";
import { Button, cn } from "@/components/ui";
import { formatUptime } from "@/utils/format";

interface NavItem {
  to: string;
  label: string;
  end?: boolean;
  icon: "arena" | "plus" | "settings";
}

const NAV_ITEMS: NavItem[] = [
  { to: "/", label: "Arenas", end: true, icon: "arena" },
  { to: "/arenas/new", label: "New arena", icon: "plus" },
  { to: "/settings", label: "Settings", icon: "settings" },
];

function NavIcon({ name }: { name: NavItem["icon"] }) {
  const common = "size-4 shrink-0";
  switch (name) {
    case "arena":
      return (
        <svg
          className={common}
          viewBox="0 0 24 24"
          fill="none"
          stroke="currentColor"
          strokeWidth="1.8"
          aria-hidden="true"
        >
          <path d="M4 19V5m0 14h16" strokeLinecap="round" />
          <path d="M7 16v-4m4 4V8m4 8v-6m4 6V7" strokeLinecap="round" />
        </svg>
      );
    case "plus":
      return (
        <svg
          className={common}
          viewBox="0 0 24 24"
          fill="none"
          stroke="currentColor"
          strokeWidth="1.8"
          aria-hidden="true"
        >
          <circle cx="12" cy="12" r="8.5" />
          <path d="M12 8v8m-4-4h8" strokeLinecap="round" />
        </svg>
      );
    case "settings":
      return (
        <svg
          className={common}
          viewBox="0 0 24 24"
          fill="none"
          stroke="currentColor"
          strokeWidth="1.8"
          aria-hidden="true"
        >
          <circle cx="12" cy="12" r="3" />
          <path
            d="M19.4 15a1.7 1.7 0 0 0 .34 1.87l.06.06-2.12 2.12-.06-.06a1.7 1.7 0 0 0-1.87-.34 1.7 1.7 0 0 0-1.03 1.56V20h-3v-.09A1.7 1.7 0 0 0 10.7 18.3a1.7 1.7 0 0 0-1.87.34l-.06.06-2.12-2.12.06-.06A1.7 1.7 0 0 0 7.05 14.6 1.7 1.7 0 0 0 5.5 13.6H5v-3h.5a1.7 1.7 0 0 0 1.55-1.03A1.7 1.7 0 0 0 6.71 7.7l-.06-.06 2.12-2.12.06.06A1.7 1.7 0 0 0 10.7 5.9a1.7 1.7 0 0 0 1.03-1.56V4h3v.34A1.7 1.7 0 0 0 15.76 5.9a1.7 1.7 0 0 0 1.87-.34l.06-.06 2.12 2.12-.06.06a1.7 1.7 0 0 0-.34 1.87 1.7 1.7 0 0 0 1.56 1.03H21v3h-.03A1.7 1.7 0 0 0 19.4 15Z"
            strokeLinecap="round"
            strokeLinejoin="round"
          />
        </svg>
      );
  }
}

function HealthIndicator() {
  const [health, setHealth] = useState<HealthResponse | null>(null);
  const [error, setError] = useState<string | null>(null);

  useEffect(() => {
    const controller = new AbortController();
    let disposed = false;
    const load = async () => {
      try {
        const next = await getHealth(undefined, controller.signal);
        if (!disposed) {
          setHealth(next);
          setError(null);
        }
      } catch (cause) {
        if (!disposed && !controller.signal.aborted) {
          setHealth(null);
          setError(cause instanceof Error ? cause.message : "health check failed");
        }
      }
    };
    void load();
    const timer = window.setInterval(() => {
      void load();
    }, 30_000);
    return () => {
      disposed = true;
      controller.abort();
      window.clearInterval(timer);
    };
  }, []);

  if (error) {
    return (
      <span
        className="inline-flex items-center gap-1.5 rounded-full bg-rose-50 px-2.5 py-1 text-xs font-medium text-rose-700 ring-1 ring-inset ring-rose-200"
        title={error}
        data-testid="health-indicator"
      >
        <span className="size-1.5 rounded-full bg-rose-500" />
        API unreachable
      </span>
    );
  }
  if (!health) {
    return (
      <span
        className="inline-flex items-center gap-1.5 rounded-full bg-slate-100 px-2.5 py-1 text-xs font-medium text-slate-600 ring-1 ring-inset ring-slate-200"
        data-testid="health-indicator"
      >
        <span className="size-1.5 animate-pulse rounded-full bg-slate-400" />
        Checking
      </span>
    );
  }

  const failing = Object.entries(health.checks)
    .filter(([, check]) => !check.ok)
    .map(([name]) => name);
  const healthy = health.status === "ok";
  return (
    <span
      className={cn(
        "inline-flex items-center gap-1.5 rounded-full px-2.5 py-1 text-xs font-medium ring-1 ring-inset",
        healthy
          ? "bg-emerald-50 text-emerald-700 ring-emerald-200"
          : "bg-amber-50 text-amber-800 ring-amber-200",
      )}
      title={
        healthy
          ? `Uptime ${formatUptime(health.uptimeMs)}`
          : `Degraded: ${failing.join(", ") || "unknown"}`
      }
      data-testid="health-indicator"
    >
      <span
        className={cn(
          "size-1.5 rounded-full",
          healthy ? "bg-emerald-500" : "bg-amber-500",
        )}
      />
      {healthy ? "Healthy" : "Degraded"}
    </span>
  );
}

function SidebarContent({ onNavigate }: { onNavigate?: () => void }) {
  const { logout } = useAuth();
  const navigate = useNavigate();
  return (
    <div className="flex h-full flex-col">
      <div className="flex h-16 items-center gap-2.5 border-b border-slate-800 px-5">
        <span className="flex size-8 items-center justify-center rounded-lg bg-emerald-500/15 text-emerald-400 ring-1 ring-emerald-500/30">
          <svg
            viewBox="0 0 24 24"
            fill="none"
            stroke="currentColor"
            strokeWidth="1.8"
            className="size-4"
            aria-hidden="true"
          >
            <path d="M4 19V5m0 14h16" strokeLinecap="round" />
            <path d="M7 16v-4m4 4V8m4 8v-6m4 6V7" strokeLinecap="round" />
          </svg>
        </span>
        <div>
          <p className="text-sm font-semibold text-white">Arena</p>
          <p className="text-[11px] text-slate-400">Model evaluation admin</p>
        </div>
      </div>

      <nav className="flex-1 space-y-1 px-3 py-4" aria-label="Main navigation">
        {NAV_ITEMS.map((item) => (
          <NavLink
            key={item.to}
            to={item.to}
            end={item.end}
            onClick={onNavigate}
            className={({ isActive }) =>
              cn(
                "flex items-center gap-2.5 rounded-lg px-3 py-2 text-sm font-medium transition-colors",
                isActive
                  ? "bg-slate-800 text-white"
                  : "text-slate-400 hover:bg-slate-900 hover:text-slate-100",
              )
            }
          >
            <NavIcon name={item.icon} />
            {item.label}
          </NavLink>
        ))}
      </nav>

      <div className="border-t border-slate-800 px-3 py-4">
        <p className="px-3 text-[11px] leading-5 text-slate-500">
          Token is scoped to this browser tab. Closing it signs you out.
        </p>
        <Button
          variant="ghost"
          className="mt-2 w-full justify-start text-slate-300 hover:bg-slate-800 hover:text-white"
          onClick={() => {
            logout();
            navigate("/login", { replace: true });
          }}
        >
          Log out
        </Button>
      </div>
    </div>
  );
}

function currentSection(pathname: string): string {
  if (pathname.startsWith("/arenas/new")) {
    return "New arena";
  }
  if (pathname.startsWith("/arenas/")) {
    return "Arena detail";
  }
  if (pathname.startsWith("/runs/")) {
    return "Run detail";
  }
  if (pathname.startsWith("/settings")) {
    return "Settings";
  }
  return "Arenas";
}

export function Layout() {
  const location = useLocation();
  const [menuOpen, setMenuOpen] = useState(false);

  useEffect(() => {
    setMenuOpen(false);
  }, [location.pathname]);

  useEffect(() => {
    if (!menuOpen) {
      return;
    }
    const onKeyDown = (event: KeyboardEvent) => {
      if (event.key === "Escape") {
        event.preventDefault();
        setMenuOpen(false);
      }
    };
    window.addEventListener("keydown", onKeyDown);
    return () => window.removeEventListener("keydown", onKeyDown);
  }, [menuOpen]);

  return (
    <div className="min-h-screen bg-slate-100 text-slate-900">
      <aside className="fixed inset-y-0 left-0 z-30 hidden w-64 bg-slate-950 lg:block">
        <SidebarContent />
      </aside>

      {menuOpen ? (
        <div className="fixed inset-0 z-40 lg:hidden">
          <button
            type="button"
            aria-label="Close navigation"
            className="absolute inset-0 bg-slate-950/60"
            onClick={() => setMenuOpen(false)}
          />
          <aside className="absolute inset-y-0 left-0 w-72 bg-slate-950 shadow-xl">
            <SidebarContent onNavigate={() => setMenuOpen(false)} />
          </aside>
        </div>
      ) : null}

      <div className="lg:pl-64">
        <header className="sticky top-0 z-20 flex h-16 items-center justify-between gap-3 border-b border-slate-200 bg-white/90 px-4 backdrop-blur sm:px-6 lg:px-8">
          <div className="flex min-w-0 items-center gap-3">
            <button
              type="button"
              className="inline-flex size-9 items-center justify-center rounded-lg border border-slate-300 text-slate-600 hover:bg-slate-50 lg:hidden"
              aria-label="Open navigation"
              aria-expanded={menuOpen}
              onClick={() => setMenuOpen(true)}
            >
              <svg
                viewBox="0 0 24 24"
                fill="none"
                stroke="currentColor"
                strokeWidth="2"
                className="size-5"
                aria-hidden="true"
              >
                <path d="M4 7h16M4 12h16M4 17h16" strokeLinecap="round" />
              </svg>
            </button>
            <div className="min-w-0">
              <p className="text-[11px] font-medium uppercase tracking-wider text-slate-400">
                Arena admin
              </p>
              <p className="truncate text-sm font-semibold text-slate-800">
                {currentSection(location.pathname)}
              </p>
            </div>
          </div>
          <div className="flex items-center gap-3">
            <HealthIndicator />
            <span className="hidden items-center gap-1.5 text-xs text-slate-500 sm:inline-flex">
              <span className="size-1.5 rounded-full bg-emerald-500" />
              Bearer session
            </span>
          </div>
        </header>

        <main className="mx-auto w-full max-w-[100rem] p-4 sm:p-6 lg:p-8">
          <Outlet />
        </main>
      </div>
    </div>
  );
}
