import type {
  AgentStatus,
  ArenaStatus,
  BuildStatus,
  RunStatus,
} from "@/api/types";
import { Badge, type BadgeTone } from "@/components/ui";
import { titleCase } from "@/utils/format";

type AnyStatus =
  | ArenaStatus
  | RunStatus
  | AgentStatus
  | BuildStatus
  | "success"
  | "failed"
  | "not_run";

function toneFor(status: AnyStatus): BadgeTone {
  switch (status) {
    case "finished":
    case "success":
    case "completed":
      return "emerald";
    case "running":
    case "starting":
      return "blue";
    case "failed":
    case "error":
    case "install_failed":
    case "build_failed":
    case "limit_exceeded":
      return "rose";
    case "cancelled":
    case "timeout":
      return "amber";
    case "queued":
    case "not_run":
    default:
      return "slate";
  }
}

export function StatusBadge({ status }: { status: AnyStatus }) {
  const active = status === "running" || status === "starting";
  return (
    <Badge tone={toneFor(status)}>
      {active ? (
        <span className="size-1.5 animate-pulse rounded-full bg-current" />
      ) : null}
      {titleCase(status)}
    </Badge>
  );
}

export function PreviewBadge({ available }: { available: boolean }) {
  return (
    <Badge tone={available ? "emerald" : "slate"}>
      {available ? "Available" : "None"}
    </Badge>
  );
}

export function ResultBadge({ success }: { success: boolean }) {
  return (
    <Badge tone={success ? "emerald" : "rose"}>
      {success ? "Success" : "Failed"}
    </Badge>
  );
}
