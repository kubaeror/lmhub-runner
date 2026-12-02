import { ApiError } from "@/api/client";

/** Human-readable, safe error text for UI state. */
export function errorMessage(
  cause: unknown,
  fallback = "The request failed.",
): string {
  if (cause instanceof ApiError) {
    return cause.requestId
      ? `${cause.message} (request ${cause.requestId})`
      : cause.message;
  }
  if (cause instanceof Error) {
    return cause.message || fallback;
  }
  return fallback;
}
