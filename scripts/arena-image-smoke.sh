#!/usr/bin/env bash
#
# Task 2.3 backend-image smoke test.
#
# Builds docker/backend.Dockerfile, checks the baked tooling/task catalog, then
# runs one real providerId=mock worker under the production security envelope:
# no network, read-only rootfs, 4 GiB memory cgroup, 2 CPUs, 512 pids, nofile
# 4096, cap-drop ALL + SETUID/SETGID, no-new-privileges and the arena-llm
# group. The default image CMD (`arena worker --spec /work/spec.json`) is what
# runs, so this exercises the same path as the dispatcher.
#
# It asserts the full pipeline: agent file tools -> offline install -> build ->
# Playwright screenshots -> export. Output is a clear PASS/FAIL; the container,
# volume and temp directory are removed on exit. Set ARENA_SMOKE_KEEP=1 to keep
# them for debugging.
#
# Usage:
#   ./scripts/arena-image-smoke.sh
#   ARENA_IMAGE=lmhub-arena-backend:local ./scripts/arena-image-smoke.sh
#
# Requires: docker, host python3 (assertions and hashing).

set -euo pipefail

REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$REPO_ROOT"

IMAGE="${ARENA_IMAGE:-lmhub-arena-backend:smoke}"
KEEP="${ARENA_SMOKE_KEEP:-0}"
SUFFIX="$$-$(date +%s)"
CONTAINER="arena-image-smoke-${SUFFIX}"
VOLUME="arena-image-smoke-work-${SUFFIX}"
TMP_DIR="$(mktemp -d "${TMPDIR:-/tmp}/arena-image-smoke.XXXXXX")"
EXPORT_DIR="${TMP_DIR}/export"
CAPTURE_DIR="${TMP_DIR}/capture"

log() { printf '\n==> %s\n' "$*"; }
fail() { printf '\nFAIL: %s\n' "$*" >&2; exit 1; }

cleanup() {
  local status=$?
  trap - EXIT
  if [[ "$KEEP" == "1" ]]; then
    printf '\nkept for debugging:\n  container=%s\n  volume=%s\n  artifacts=%s\n' \
      "$CONTAINER" "$VOLUME" "$TMP_DIR"
  else
    docker rm -f "$CONTAINER" >/dev/null 2>&1 || true
    docker volume rm -f "$VOLUME" >/dev/null 2>&1 || true
    rm -rf "$TMP_DIR"
  fi
  exit "$status"
}
trap cleanup EXIT

command -v docker >/dev/null 2>&1 || fail "docker is required"
command -v python3 >/dev/null 2>&1 || fail "host python3 is required"

# --- build ----------------------------------------------------------------
log "building ${IMAGE}"
docker build -f docker/backend.Dockerfile -t "$IMAGE" .
log "image built"

# --- baked tooling --------------------------------------------------------
log "checking image tooling, task catalog, store and agent identity"
docker run --rm --network none --entrypoint sh "$IMAGE" -c '
set -eu
test "$(id -u agent)" = 1001
test "$(id -g agent)" = 1001
test "$(getent group arena-llm | cut -d: -f3)" = 1002
node --version
pnpm --version
python3 --version
test -f /opt/arena/tasks/website.toml
test -f /opt/arena/tasks/website.md
test -f /opt/arena/tasks/website-3d.toml
test -f /opt/arena/tasks/website-3d.md
test -d /opt/arena/ms-playwright
test -n "$(find /opt/arena/ms-playwright -name chrome-headless-shell -type f -print -quit)"
node -e "require(\"/opt/arena/node_modules/playwright\"); console.log(\"playwright module ok\")"
test -d /work/.pnpm-store
test -n "$(ls -A /work/.pnpm-store)"
test -d /work/artifacts
test -d /work/workspace
'

log "checking arena --help command surface"
HELP="$(docker run --rm --network none "$IMAGE" arena --help)"
for command in serve worker create status cancel retry export reindex; do
  grep -Eq "^[[:space:]]+${command}([[:space:]]|$)" <<<"$HELP" \
    || fail "arena --help does not list ${command}"
done
printf '%s\n' "$HELP" | sed -n '1,14p'

# --- worker spec ----------------------------------------------------------
log "writing mock-worker spec"
RUN_TS="$(date -u +%Y-%m-%dT%H-%M-%S)-000Z"
cat >"${TMP_DIR}/spec.json" <<JSON
{
  "schemaVersion": 1,
  "internalRunId": "smoke-internal-${SUFFIX}",
  "exportRunId": "website_${RUN_TS}",
  "arenaId": "smoke-arena-${SUFFIX}",
  "providerId": "mock",
  "model": {
    "id": "mock-model",
    "name": "Mock",
    "family": "mock",
    "capabilities": {
      "tool_call": true,
      "reasoning": true,
      "prompt_caching": true
    }
  },
  "reasoning": "high",
  "task": {
    "id": "website",
    "version": 1,
    "systemPrompt": "You are a coding agent. Build a small static website.",
    "prompt": "Build the mock static site.",
    "promptSha256": "0000000000000000000000000000000000000000000000000000000000000000",
    "dependencies": {
      "next": "16.4.6",
      "react": "19.3.1",
      "react-dom": "19.3.1",
      "typescript": "5.9.3",
      "tailwindcss": "4.3.5",
      "@tailwindcss/postcss": "4.3.5",
      "postcss": "8.5.34"
    },
    "devDependencies": {
      "@types/node": "24.19.4",
      "@types/react": "19.3.3",
      "@types/react-dom": "19.3.0"
    },
    "sourceMaxBytes": 104857600
  },
  "proxy": {
    "socket": "/run/arena/llm.sock",
    "token": "smoke-token"
  },
  "limits": {
    "maxTurns": 5,
    "maxOutputTokens": 4096,
    "maxHistoryTokens": null,
    "toolResultMaxBytes": 8192,
    "runDeadlineSecs": 300,
    "commandTimeoutSecs": 90,
    "buildTimeoutSecs": 300,
    "screenshotTimeoutSecs": 120,
    "workMaxBytes": 1073741824
  },
  "sandbox": {
    "allowedCommands": ["node", "pnpm", "python3"],
    "readFileMaxBytes": 48000,
    "writeFileMaxBytes": 1000000,
    "walkMaxDepth": 12,
    "walkMaxEntries": 10000
  },
  "pricing": null,
  "agentUid": 1001,
  "agentGid": 1001
}
JSON

# A named volume is initialized from the image's seeded /work, then receives
# the spec. The worker reads and unlinks it before the agent starts.
docker volume create "$VOLUME" >/dev/null
docker run --rm -i --network none -v "${VOLUME}:/work" --entrypoint sh "$IMAGE" -c '
  umask 077
  cat > /work/spec.json
  chmod 0600 /work/spec.json
' <"${TMP_DIR}/spec.json"

# --- production-cap worker ------------------------------------------------
log "running mock worker (production caps: no network, read-only rootfs, 4 GiB cgroup)"
docker create \
  --name "$CONTAINER" \
  --network none \
  --shm-size=1g \
  --pids-limit 512 \
  --memory 4g \
  --cpus 2 \
  --cap-drop ALL \
  --cap-add SETUID \
  --cap-add SETGID \
  --security-opt no-new-privileges \
  --group-add 1002 \
  --read-only \
  --tmpfs /tmp:rw,size=1g \
  --ulimit nofile=4096:4096 \
  -v "${VOLUME}:/work" \
  "$IMAGE" >/dev/null
docker start "$CONTAINER" >/dev/null

set +e
EXIT_CODE="$(docker wait "$CONTAINER")"
set -e
docker logs "$CONTAINER" >"${TMP_DIR}/worker.log" 2>&1 || true
if [[ "$EXIT_CODE" != "0" ]]; then
  printf '\n--- worker log (tail) ---\n' >&2
  tail -80 "${TMP_DIR}/worker.log" >&2 || true
  fail "worker exited ${EXIT_CODE}"
fi

docker cp "${CONTAINER}:/work/artifacts/export" "$EXPORT_DIR"
docker cp "${CONTAINER}:/work/artifacts/capture" "$CAPTURE_DIR"

# --- layout modes ---------------------------------------------------------
log "checking production layout modes"
MODES="$(docker run --rm --network none -v "${VOLUME}:/work" --entrypoint sh "$IMAGE" -c '
set -eu
printf "workspace=%s\n" "$(stat -c %a /work/workspace)"
printf "screenshots=%s\n" "$(stat -c %a /work/screenshots)"
printf "home=%s\n" "$(stat -c %a /work/.home)"
printf "tmp=%s\n" "$(stat -c %a /work/tmp)"
printf "artifacts=%s\n" "$(stat -c %a /work/artifacts)"
printf "capture=%s\n" "$(stat -c %a /work/artifacts/capture)"
printf "package=%s\n" "$(stat -c %a /work/workspace/package.json)"
printf "app=%s\n" "$(stat -c %a /work/workspace/app)"
')"
printf '%s\n' "$MODES"
grep -qx 'workspace=777' <<<"$MODES" || fail "workspace must be 0777"
grep -qx 'screenshots=777' <<<"$MODES" || fail "screenshot output dir must be 0777"
grep -qx 'home=700' <<<"$MODES" || fail "/work/.home must be 0700"
grep -qx 'tmp=700' <<<"$MODES" || fail "/work/tmp must be 0700"
grep -qx 'artifacts=700' <<<"$MODES" || fail "/work/artifacts must be 0700"
grep -qx 'capture=700' <<<"$MODES" || fail "capture dir must be 0700"
grep -qx 'package=666' <<<"$MODES" || fail "root-created workspace file must be 0666 (umask 0000)"
grep -qx 'app=777' <<<"$MODES" || fail "root-created workspace dir must be 0777 (umask 0000)"

# --- export assertions ----------------------------------------------------
log "asserting export, preview and public/private separation"
python3 - "$EXPORT_DIR" "$CAPTURE_DIR" <<'PY'
import hashlib
import json
import os
import sys
import tarfile

export_dir, capture_dir = sys.argv[1:3]


def fail(message):
    print(f"FAIL: {message}", file=sys.stderr)
    raise SystemExit(1)


def files(path):
    return sorted(
        name
        for name in os.listdir(path)
        if os.path.isfile(os.path.join(path, name))
    )


def read_json(path):
    with open(path, "r", encoding="utf-8") as handle:
        return json.load(handle)


public = os.path.join(export_dir, "public")
private = os.path.join(export_dir, "private")
preview = os.path.join(export_dir, "preview")

expected_public = ["preview-desktop.png", "preview-mobile.png", "result.json"]
actual_public = files(public)
if actual_public != expected_public:
    fail(f"public tree is {actual_public}, expected only {expected_public}")
for name in ("preview-desktop.png", "preview-mobile.png"):
    with open(os.path.join(public, name), "rb") as handle:
        if not handle.read(8).startswith(b"\x89PNG\r\n\x1a\n"):
            fail(f"public/{name} is not a PNG")

result = read_json(os.path.join(public, "result.json"))
if result.get("success") is not True:
    fail(f"result.success is {result.get('success')!r}: {result}")
if result.get("buildStatus") != "success":
    fail(f"buildStatus is {result.get('buildStatus')!r}: {result}")
if result.get("previewAvailable") is not True:
    fail(f"previewAvailable is {result.get('previewAvailable')!r}: {result}")
if result.get("status") != "completed" or result.get("agentStatus") != "completed":
    fail(f"agent is not completed: {result}")
if result.get("totalToolCalls", 0) < 1 or not result.get("toolsCalled"):
    fail(f"agent did not run file tools: {result}")
public_text = json.dumps(result).lower()
for leak in ("chromium", "preview-error", "previewerror"):
    if leak in public_text:
        fail(f"public result leaked private preview diagnostics: {leak}")

required_private = [
    "artifact-manifest.json",
    "build.log",
    "conversation.json",
    "dependency-check.json",
    "events.jsonl",
    "install.log",
    "source.tar.gz",
    "statistics.json",
]
missing = [name for name in required_private if name not in files(private)]
if missing:
    fail(f"private export missing {missing}")
if "preview-error.txt" in files(private):
    fail("successful preview left private/preview-error.txt")

statistics = read_json(os.path.join(private, "statistics.json"))
if statistics.get("schemaVersion") != 2:
    fail(f"statistics schemaVersion is {statistics.get('schemaVersion')!r}, expected 2")
if statistics.get("status") != "completed":
    fail(f"statistics status is {statistics.get('status')!r}")

source_names = tarfile.open(os.path.join(private, "source.tar.gz")).getnames()
for required in ("package.json", "app/page.tsx", "app/layout.tsx"):
    if required not in source_names:
        fail(f"source.tar.gz is missing {required}")
for name in source_names:
    if name == "node_modules" or name.startswith("node_modules/"):
        fail("source.tar.gz contains node_modules")
    if name == "out" or name.startswith("out/"):
        fail("source.tar.gz contains build output")
    if ".next" in name.split("/"):
        fail("source.tar.gz contains .next")
    base = name.rsplit("/", 1)[-1]
    if base.startswith(".env"):
        fail(f"source.tar.gz contains env file {name}")

expected_preview = ["preview.json", "preview.tar.gz"]
actual_preview = files(preview)
if actual_preview != expected_preview:
    fail(f"preview tree is {actual_preview}, expected only {expected_preview}")
manifest = read_json(os.path.join(preview, "preview.json"))
tar_path = os.path.join(preview, "preview.tar.gz")
with open(tar_path, "rb") as handle:
    tar_bytes = handle.read()
if manifest.get("runId") != result.get("runId"):
    fail("preview.json runId does not match result.json")
if manifest.get("sizeBytes") != len(tar_bytes):
    fail("preview.json sizeBytes does not match preview.tar.gz")
if manifest.get("previewSha256") != hashlib.sha256(tar_bytes).hexdigest():
    fail("preview.json previewSha256 does not match preview.tar.gz")
preview_names = tarfile.open(tar_path).getnames()
if "index.html" not in preview_names:
    fail("preview.tar.gz has no index.html")
if any(name == "node_modules" or name.startswith("node_modules/") for name in preview_names):
    fail("preview.tar.gz contains node_modules")

expected_captures = [
    "arena-install.out",
    "arena-install.err",
    "arena-build.out",
    "arena-build.err",
    "arena-screenshot.out",
    "arena-screenshot.err",
]
missing_captures = [
    name for name in expected_captures if not os.path.isfile(os.path.join(capture_dir, name))
]
if missing_captures:
    fail(f"root capture directory is missing {missing_captures}")
for name in ("arena-install.out", "arena-build.out"):
    if os.path.getsize(os.path.join(capture_dir, name)) == 0:
        fail(f"{name} is empty; the captured command did not run")

print(
    "export ok: "
    f"runId={result['runId']} tools={result['totalToolCalls']} "
    f"previewRoutes={manifest.get('routes')} "
    f"installMs={result['phases']['installMs']} buildMs={result['phases']['buildMs']} "
    f"screenshotMs={result['phases']['screenshotMs']}"
)
PY

log "PASS: arena backend image smoke"
printf 'image:      %s\n' "$IMAGE"
printf 'run:        website_%s\n' "$RUN_TS"
printf 'export:     %s\n' "$EXPORT_DIR"
printf 'worker log: %s\n' "${TMP_DIR}/worker.log"
