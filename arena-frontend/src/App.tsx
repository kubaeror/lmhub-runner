import { Navigate, Outlet, Route, Routes, useLocation } from "react-router";
import { useAuth } from "@/auth/AuthContext";
import { Layout } from "@/components/Layout";
import { Button } from "@/components/ui";
import { ArenaDetailPage } from "@/pages/ArenaDetailPage";
import { ArenasPage } from "@/pages/ArenasPage";
import { LoginPage } from "@/pages/LoginPage";
import { NewArenaPage } from "@/pages/NewArenaPage";
import { RunDetailPage } from "@/pages/RunDetailPage";
import { SettingsPage } from "@/pages/SettingsPage";

function RequireAuth() {
  const { token } = useAuth();
  const location = useLocation();
  if (!token) {
    return (
      <Navigate
        to="/login"
        replace
        state={{ from: `${location.pathname}${location.search}` }}
      />
    );
  }
  return <Outlet />;
}

function NotFoundPage() {
  return (
    <div className="rounded-xl border border-dashed border-slate-300 bg-white p-10 text-center">
      <p className="text-sm font-semibold text-slate-900">Page not found</p>
      <p className="mt-1 text-sm text-slate-500">
        The requested admin route does not exist.
      </p>
      <Button className="mt-5" variant="secondary" onClick={() => window.history.back()}>
        Go back
      </Button>
    </div>
  );
}

export function AppRoutes() {
  return (
    <Routes>
      <Route path="/login" element={<LoginPage />} />
      <Route element={<RequireAuth />}>
        <Route element={<Layout />}>
          <Route index element={<ArenasPage />} />
          <Route path="arenas/new" element={<NewArenaPage />} />
          <Route path="arenas/:id" element={<ArenaDetailPage />} />
          <Route path="runs/:id" element={<RunDetailPage />} />
          <Route path="settings" element={<SettingsPage />} />
          <Route path="*" element={<NotFoundPage />} />
        </Route>
      </Route>
    </Routes>
  );
}
