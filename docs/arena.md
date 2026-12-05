# Arena: architecture, local development and API

The Arena is a self-hosted benchmark runner for coding agents. A model gets a
public task prompt and the 15 sandboxed workspace tools, produces a small
website, and the backend exports a public result plus private diagnostics and a
preview bundle. The admin SPA starts arenas, follows live run events and
inspects every artifact.

This document covers the local stack and the API/CLI surface. Deployment and
operations are in [`arena-runbook.md`](arena-runbook.md).

## Components

| Component | Role |
|-----------|------|
| `arena-backend` (`arena serve`) | Admin HTTP API, internal LLM proxy on a Unix socket, queue dispatcher, worker-container lifecycle, artifact publishing |
| `arena-frontend` | Vite/React admin SPA served by Nginx; proxies `/api/` (including SSE) to `arena-backend:8080` |
| Postgres | Arenas, runs, attempts and queue state; the backend runs migrations at startup |
| MinIO | Private artifacts (`lmhub-arena-private`) and preview bundles (`lmhub-arena-preview`) |
| SeaweedFS `lmhub-cache` | Public metrics/results bucket (`arena/…` keys), external in production |
| Worker containers | One ephemeral container per run, created by the backend through the Docker socket; `--network none`, read-only rootfs, no environment |

The public prefix is fixed to `arena/`; it is a contract with the display repo,
not a deployment knob. Private and preview objects use the run/export layout
documented in the worker and S3 modules.

### Why there are two object stores

The public result (`result.json`, public screenshots) is published to the
existing `lmhub-cache` bucket on SeaweedFS. Private statistics, source archives,
logs and the preview bundle stay in MinIO. The display repo gets a separate
read-only MinIO user that can only `GetObject`/`ListBucket` on the preview
bucket; it cannot see private artifacts. See
`docker/minio-policies/display.json` and `docker/minio-policies/backend.json`.

## Local development quickstart

Prerequisites: Docker with the Compose plugin (v2), about 20 GiB free, and a
Linux host for the worker `SETUID`/`SETGID` sandbox. No provider key is needed
to start the stack, browse the panel or run the image smoke test (which uses
`providerId=mock`); creating a real arena through the API needs a key for the
selected provider/model.

```bash
# 1. Start Postgres, MinIO and the one-shot bucket/user init.
docker compose -f docker-compose.dev.yml up -d postgres minio minio-init

# 2. Build and start the backend and frontend.
docker compose -f docker-compose.dev.yml up -d --build arena-backend arena-frontend

# 3. Wait for health, then open the panel.
docker compose -f docker-compose.dev.yml ps
open http://127.0.0.1:8081          # token: dev-token
```

The first backend image build compiles the Rust workspace and seeds the offline
pnpm store/Playwright browsers; expect a long build. Subsequent starts reuse the
image and the shared `arena-pnpm-store` volume.

Default local endpoints:

| Endpoint | Value |
|----------|-------|
| Admin SPA | http://127.0.0.1:8081 |
| API | http://127.0.0.1:8080 |
| API token | `dev-token` |
| MinIO console | http://127.0.0.1:9001 (`arena-dev-root` / `arena-dev-root-password`) |
| Postgres | internal only: `arena:arena@postgres:5432/lmhub_arena` |

Provider keys are optional for starting the stack and using the panel. To
create an arena, export `OPENAI_API_KEY`, `ANTHROPIC_API_KEY` or
`GEMINI_API_KEY` before `docker compose up`, or put them in a git-ignored
`.env`; the dev compose file reads them with empty defaults. The mock worker
used by `scripts/arena-image-smoke.sh` runs directly from a spec and does not
need the dev stack or a provider key.

Useful checks:

```bash
TOKEN=dev-token
curl -sS -H "Authorization: Bearer $TOKEN" \
  http://127.0.0.1:8080/api/health | python3 -m json.tool

docker compose -f docker-compose.dev.yml logs -f arena-backend
docker compose -f docker-compose.dev.yml exec postgres \
  psql -U arena -d lmhub_arena -c 'select count(*) from runs;'
```

Stop the stack with `docker compose -f docker-compose.dev.yml down`. Do **not**
use `down -v` for routine cleanup: it also removes `arena-pnpm-store` (the
shared offline pnpm store), plus the dev database, MinIO data and
export/socket volumes. `arena-pnpm-store` is shared by design; deleting it
forces a reseed and breaks any worker that is installing. Remove only a
specific obsolete volume with `docker volume rm`, never while workers may be
installing.

### Dev volume names

Worker containers mount the LLM socket and pnpm store **by name**. The compose
file therefore pins:

- `arena-dev-llm-sock` — backend and workers share this via
  `ARENA_LLM_SOCKET_VOLUME`; dev uses a dev-only name so it cannot collide with
  a production stack on the same Docker host.
- `arena-pnpm-store` — fixed in the worker code (`DEFAULT_PNPM_STORE_VOLUME`);
  it cannot be renamed by compose or environment. The backend mounts it too, so
  an empty volume is seeded from the backend image on first start.
- `arena-dev-exports` — recovered/downloaded exports for the dev backend.

## Panel routes

The SPA uses React Router and stores the bearer token in this tab's
`sessionStorage` under `ARENA_TOKEN` (never localStorage or a URL). Any API 401
clears it and returns to `/login`. The token is verified against `/api/health`
before it is stored; a 503 still logs in because the credentials were accepted
and the panel should show the degraded dependency.

| Route | Purpose |
|-------|---------|
| `/login` | Enter/verify the admin bearer token |
| `/` | Arena list, status badges, totals, cursor pagination |
| `/arenas/new` | Pick a task, models and reasoning levels, repetitions and optional budget |
| `/arenas/:id` | Live arena detail (SSE with polling fallback), runs, cancel/retry |
| `/runs/:id` | Run result, source manifest/download, build/install logs, preview availability |
| `/settings` | Session/token info, dependency health, disk usage, public index reindex |

The Arena detail page follows `GET /api/arenas/{id}/events`; if SSE is blocked
by a proxy it falls back to polling. The Nginx config disables proxy buffering
and raises the read timeout for that path.

## API

All routes are under `/api` and require:

```http
Authorization: Bearer <ARENA_TOKEN>
```

There is no unauthenticated mode. Errors use one JSON envelope and echo
`x-request-id`:

```json
{ "error": { "code": "invalid_request", "message": "…", "requestId": "…" } }
```

| Method | Path | Notes |
|--------|------|-------|
| GET | `/api/health` | 200 healthy, 503 degraded; checks Postgres, all three stores, LLM socket and host disk (warn above 80%) |
| GET | `/api/catalog` | models.dev providers/models visible to the panel |
| GET | `/api/tasks` | bundled task catalog (`website`, `website-3d`) |
| GET | `/api/arenas?limit=&cursor=` | list; `limit` 1..200 |
| POST | `/api/arenas` | create; optional `Idempotency-Key` header |
| GET | `/api/arenas/{id}` | arena, totals and run rows |
| POST | `/api/arenas/{id}/cancel` | stop queued/running containers and mark cancelled |
| POST | `/api/arenas/{id}/retry` | queue new attempts for failed/cancelled latest runs |
| GET | `/api/arenas/{id}/events` | SSE live events; heartbeat + polling fallback in the panel |
| GET | `/api/runs/{id}` | run detail, result and artifact URLs |
| GET | `/api/runs/{id}/manifest` | private `artifact-manifest.json` |
| GET | `/api/runs/{id}/log?name=build\|install` | private log text |
| GET | `/api/runs/{id}/source` | source archive (`tar.gz`) |
| GET | `/api/runs/{id}/file?path=…` | one UTF-8 source file from the archive |
| POST | `/api/reindex` | rebuild the public `arena/index.json`; body `{"force":false}` |

Example create:

```bash
TOKEN=dev-token
curl -sS -X POST http://127.0.0.1:8080/api/arenas \
  -H "Authorization: Bearer $TOKEN" \
  -H 'Content-Type: application/json' \
  -H 'Idempotency-Key: demo-1' \
  -d '{
    "name": "demo",
    "taskId": "website",
    "models": [
      { "providerId": "PROVIDER_ID", "modelId": "MODEL_ID", "reasoning": "high" }
    ],
    "repetitions": 1,
    "maxCostUsd": 5
  }'
```

A create response contains `arenaId`, `runIds` and `requestId`. The dispatcher
claims queued runs and starts one worker container at a time per configured
concurrency; the API never fabricates progress. Use `GET /api/health` for
liveness/readiness (the authenticated check is also the compose healthcheck).

## CLI

`lmhub-runner arena <command>` is a thin HTTP client for `create`, `status`,
`cancel`, `retry` and `reindex`; it reads `ARENA_URL` and `ARENA_TOKEN` and never
opens the database, Docker socket or S3. `serve` and `worker` are the
service/container roles. `export` is intentionally unsupported: artifacts are
published by the backend at the end of a run and there is no upload endpoint.

```bash
export ARENA_URL=http://127.0.0.1:8080
export ARENA_TOKEN=dev-token

cargo run -- arena create --task website \
  --model "$PROVIDER_ID/$MODEL_ID" --reps 1 --budget 5
cargo run -- arena status <arena-id> --watch
cargo run -- arena cancel <arena-id>
cargo run -- arena retry <arena-id>
cargo run -- arena reindex
```

Inside the backend container the binary is on `PATH`:

```bash
docker compose -f docker-compose.dev.yml exec \
  -e ARENA_URL=http://127.0.0.1:8080 arena-backend \
  lmhub-runner arena status <arena-id>
```

## Images and smoke tests

Build from the repository root:

```bash
docker build -f docker/backend.Dockerfile -t lmhub-arena-backend:local .
docker build -f docker/frontend.Dockerfile -t lmhub-arena-frontend:smoke .
```

The backend/worker image is one image with two roles: `arena serve` for the
backend and `arena worker --spec /work/spec.json` for workers. It contains Node
26, pnpm, Python 3, Playwright/Chromium, the task catalog, the seeded offline
pnpm store and the agent UID/GID layout. The frontend image builds the Vite SPA
and serves it from Nginx.

Run the backend image smoke test (builds, checks baked tooling, runs a real
mock worker under the production sandbox envelope and validates artifacts):

```bash
./scripts/arena-image-smoke.sh
ARENA_IMAGE=lmhub-arena-backend:local ./scripts/arena-image-smoke.sh
```

See [`../docker/README.md`](../docker/README.md) for image details, the
PNPM-store/HOME rationale and the compose stacks. For production, publish the
backend image to GHCR and deploy by immutable digest; never let backend and
workers resolve different tags.
