# Arena deployment and operations runbook

This is the operator runbook for the Arena backend, admin panel, MinIO
private/preview buckets and the Coolify deployment. Steps marked **[operator]**
are deliberately not automated by this repository: there is no Coolify API
call, DNS change, backup job or production deployment in this change.

The production compose file is [`../docker-compose.coolify.yml`](../docker-compose.coolify.yml);
the local only stack is [`../docker-compose.dev.yml`](../docker-compose.dev.yml).
Architecture and API/CLI details are in [`arena.md`](arena.md).

## What is automated here

- `docker-compose.coolify.yml` renders the backend, frontend, MinIO and
  one-shot `minio-init` services with healthchecks, a private control network
  and explicit volume names.
- `docker/minio-init.sh` waits for MinIO, creates the private/preview buckets,
  creates the backend and display users, and applies the least-privilege
  policies in `docker/minio-policies/`. It is idempotent.
- `docker-compose.dev.yml` brings up Postgres, MinIO, backend and frontend for
  local development.
- `.env.arena.example` lists every required secret/placeholder.

## What remains operator work

- Provision the Coolify host, external Postgres, DNS and Cloudflare Access.
- Build and publish the backend image to GHCR, then pin its digest.
- Create the `.env.arena`/Coolify environment values and deploy.
- Configure off-site backups and **restore drills**.
- Rotate credentials and review advisories on a schedule.

## 1. Prerequisites

- Coolify (or plain Docker Compose v2) on a Linux host with a working Docker
  daemon. The backend needs `/var/run/docker.sock` to create workers; that is
  effectively host root, so restrict who can deploy this stack.
- External PostgreSQL 15+ (18 recommended) with a database and login role for
  Arena. The backend runs `sqlx` migrations at startup.
- The existing SeaweedFS S3 endpoint and `lmhub-cache` bucket for public
  results/metrics. Do not create a second public bucket in the private MinIO.
- A GHCR (or other registry) repository for the backend/worker image, and
  registry credentials available to Coolify if the package is private.
- A DNS name for the admin panel, in a Cloudflare zone you control.
- At least 20 GiB free for images and exports; the worker `/work` volume has a
  5 GiB per-run soft cap, plus MinIO and Postgres data.

Only the frontend gets a published port. The backend has no public port in the
production compose; the Coolify proxy reaches the frontend over the external
`coolify` network (or its published `${ARENA_FRONTEND_PORT}`), and Nginx proxies
`/api/` to `arena-backend:8080` over `arena-control`.

### The MinIO image caveat

Upstream `minio/minio` and `quay.io/minio/minio` images were withdrawn in 2026,
and `minio/mc` was archived with them. This compose uses the maintained,
drop-in-compatible community forks, pinned to multi-arch manifest-list digests:

- `pgsty/minio:RELEASE.2026-08-04T00-00-00Z@sha256:b6bfe7239bfc83fb90d31612d9704d86039dd714f7904b3f1ad68f211e602372`
- `pgsty/mc:RELEASE.2026-11-12T00-00-00Z@sha256:b532278b7a3747dbab6fe45eebb40a653efa704e6758e24e9d9ec54fc96c1800`

They keep the `minio`/`mc` commands, `MINIO_ROOT_*` variables, bucket/IAM API
and health endpoint used by `minio-init`. If your organization requires a
different registry mirror or a newer Silo release, update **both** compose
files, run `docker compose config`, and re-run the policy/rotation test in
section 5. Never replace the digest with a tag-only reference; resolve the new
manifest-list digest with `docker buildx imagetools inspect` or
`docker manifest inspect` first.

## 2. Build, publish and pin the backend image [operator]

Build for the host/worker architecture (normally linux/amd64). The image
contains Playwright/Chromium and the seeded pnpm store; a native build is much
faster than emulation.

```bash
VERSION="$(git rev-parse --short HEAD)"
IMAGE="ghcr.io/OWNER/lmhub-arena-backend:${VERSION}"

docker buildx build \
  --platform linux/amd64 \
  -f docker/backend.Dockerfile \
  -t "$IMAGE" \
  --push .

docker buildx imagetools inspect "$IMAGE"
```

Record the immutable digest:

```text
ARENA_BACKEND_IMAGE=ghcr.io/OWNER/lmhub-arena-backend@sha256:<digest>
```

The compose file passes that exact value as `WORKER_IMAGE`. Backend and workers
must always run the same digest; a tag that moves between the two roles can
produce a worker without the expected task catalog/tooling. The frontend can be
built by Coolify from `docker/frontend.Dockerfile` or prebuilt separately and
referenced with `ARENA_FRONTEND_IMAGE`.

Optionally smoke the exact image before publishing:

```bash
ARENA_IMAGE="$IMAGE" ./scripts/arena-image-smoke.sh
```

### Backend image checks after deploy

```bash
docker compose --env-file .env.arena -f docker-compose.coolify.yml \
  exec arena-backend lmhub-runner --version
docker inspect --format '{{.Config.Image}}' <arena-backend-container>
docker inspect --format '{{range .Mounts}}{{println .Name .Destination}}{{end}}' \
  <arena-worker-container>
```

Do not print `docker compose config` with real values into a ticket; it resolves
secrets. Use `.env.arena.example` for reviewable output.

## 3. Secrets and environment [operator]

Install a private copy with
`install -m 600 .env.arena.example .env.arena` on the deployment host, or enter
the same keys in the Coolify environment UI. Never commit the filled-in file;
`.env`, `.env.arena` and `.env.*` are git-ignored (only
`.env.arena.example` is tracked). If the file already exists, `chmod 600
.env.arena` before filling it.

| Variable | Required | Notes |
|----------|----------|-------|
| `ARENA_BACKEND_IMAGE` | yes | Immutable digest; also supplied to workers as `WORKER_IMAGE` |
| `ARENA_FRONTEND_PORT` | no | Host port for the frontend, default `8080` |
| `ARENA_TOKEN` | yes | Admin bearer token; `openssl rand -hex 32` |
| `DATABASE_URL` | yes | External Postgres; use TLS as required by your provider |
| `S3_ENDPOINT`, `S3_ACCESS_KEY_ID`, `S3_SECRET_ACCESS_KEY` | yes | Existing SeaweedFS public bucket |
| `S3_REGION`, `S3_BUCKET`, `S3_FORCE_PATH_STYLE` | no | Defaults `auto`, `lmhub-cache`, `1` |
| `MINIO_ROOT_USER`, `MINIO_ROOT_PASSWORD` | yes | MinIO server + one-shot init only; never given to the backend |
| `MINIO_ACCESS_KEY_ID`, `MINIO_SECRET_ACCESS_KEY` | yes | Backend private/preview read-write user |
| `MINIO_DISPLAY_ACCESS_KEY`, `MINIO_DISPLAY_SECRET_KEY` | yes | Display preview read-only user; not mounted into any service |
| `OPENAI_API_KEY`, `ANTHROPIC_API_KEY`, `GEMINI_API_KEY` | no | Backend only; workers receive no environment |
| `ARENA_WEBHOOK_SECRET` | no | Only if a webhook integration is configured |
| `BACKUP_S3_*` | no | Optional backup target understood by the binary; no backup job is scheduled here |
| `MAX_CONCURRENT_RUNS`, `RUN_TIMEOUT_SECS`, `BUILD_TIMEOUT_SECS` | no | Defaults 2, 900, 600 |
| `ARENA_RATE_LIMIT_PER_MINUTE`, `ARENA_RATE_LIMIT_BURST` | no | Per-client API token bucket; defaults 120/min, burst 60 |
| `RETENTION_PRIVATE_DAYS`, `RETENTION_PREVIEW_DAYS` | no | Defaults 30, 14 |
| `RUST_LOG` | no | Default `info`; never enable request-body/header logging |

Generate values with a password manager or:

```bash
openssl rand -hex 32                     # ARENA_TOKEN
openssl rand -base64 36 | tr -d '/+='    # passwords
```

Least privilege: the backend gets `MINIO_ACCESS_KEY_ID`/`MINIO_SECRET_ACCESS_KEY`
only; the root and display credentials are only in the MinIO server and
`minio-init`. Do not add display/root credentials to the backend service. Do not
add any provider/S3/DB secret to a worker; the dispatcher creates workers with
no environment by design.

### Rotation

- **Backend MinIO user**: changing only `MINIO_SECRET_ACCESS_KEY` (same
  `MINIO_ACCESS_KEY_ID`) updates the existing user in place; the old secret is
  rejected immediately. Changing `MINIO_ACCESS_KEY_ID` creates the new user and
  `minio-init` removes every other user still attached to the `arena-backend`
  (or dev-public) policy, so the old access key is revoked rather than left
  enabled. Redeploy `minio-init` and the backend together to avoid a 403
  window. The cleanup only touches users attached to the Arena policies; it
  never removes unrelated MinIO users.
- **Display MinIO user**: the same rules apply to `MINIO_DISPLAY_ACCESS_KEY` /
  `MINIO_DISPLAY_SECRET_KEY`; the stale display user is removed because it is
  attached to `arena-display`. Update the display deployment after rotating.
  The display can only read the preview bucket.
- **MinIO root**: change both root values, recreate the MinIO container, then
  recreate `minio-init`. Root is not used by the backend, so no backend
  restart is needed if the backend credentials are unchanged.
- **ARENA_TOKEN**: change the value and redeploy the backend and frontend (the
  frontend only stores the token entered at login, so operators must log in
  again). Existing sessions get 401 and are cleared by the SPA.
- **Postgres/S3/provider keys**: update the secret and restart the backend; no
  worker restart is needed for idle workers, but a running worker already has
  its run token and no provider credentials.

## 4. Coolify deployment [operator]

1. Create a Docker Compose resource in Coolify pointing at this repository and
   `docker-compose.coolify.yml`.
2. Add the variables from section 3 as Coolify secrets. Set
   `ARENA_BACKEND_IMAGE` to the digest, not a moving tag.
3. Confirm the external `coolify` network exists (`docker network ls`). The
   stack declares it `external: true`; if the Coolify installation uses a
   different proxy network, adjust the compose network name or attach the
   frontend to the actual network. Keep the backend and MinIO off public
   networks beyond the backend's egress membership in `coolify`.
4. Set the panel domain on the frontend service / Coolify UI. The container
   listens on port 80; the compose default publishes `${ARENA_FRONTEND_PORT}`
   (8080). Enable HTTPS in Coolify/Cloudflare.
5. Deploy. `minio-init` runs once after MinIO is healthy; the backend starts
   only after `minio-init` exits successfully; the frontend starts after the
   backend healthcheck passes.
6. Verify:
   ```bash
   docker compose --env-file .env.arena -f docker-compose.coolify.yml ps
   docker compose --env-file .env.arena -f docker-compose.coolify.yml \
     logs --tail=200 minio-init arena-backend
   ```
   `minio-init` must end with `minio-init: done` and exit 0.
7. Check that no backend port is published: `docker compose ps` should show a
   host mapping only for `arena-frontend` (and no `9000/9001` MinIO ports).
8. Open the panel, enter `ARENA_TOKEN`, and confirm the dashboard and Settings
   health page load. A 503 from `/api/health` is a dependency failure; inspect
   the JSON checks before assuming the token is wrong.
9. Configure Cloudflare Access before announcing the hostname (section 6).

Do not run `docker-compose.dev.yml` on the same Docker host as production
without care: both stacks deliberately pin the global `arena-pnpm-store` volume,
and each backend's worker code mounts it by that fixed name. The socket volumes
are dev/prod distinct, but the pnpm store is shared package data. Use separate
hosts or stop one stack when testing the other. Stop a stack with plain
`docker compose down`; do **not** use `down -v`, which removes the shared pnpm
store along with the dev database/MinIO/export/socket volumes.

## 5. MinIO init and policy verification [operator]

The `minio-init` service is automatic. It is safe to re-run after changing
policies or user credentials:

```bash
docker compose --env-file .env.arena -f docker-compose.coolify.yml \
  up -d --force-recreate minio-init
docker compose --env-file .env.arena -f docker-compose.coolify.yml \
  logs --tail=100 minio-init
```

The script creates:

- `lmhub-arena-private` and `lmhub-arena-preview` buckets (production);
- `lmhub-cache` too when `MINIO_CREATE_PUBLIC_BUCKET=1` (dev only);
- `arena-backend` with read/write private+preview (plus dev public in dev);
- `arena-display` with `GetObject`/`ListBucket` on preview only;
- policies `arena-backend`, `arena-display`, and (dev only)
  `arena-backend-dev-public`.

It never prints secrets, passes credentials to `mc` on stdin rather than argv,
refuses non-default bucket names that do not match the checked-in policy
resources, and uses `mc admin user add` for in-place secret rotation. When an
access-key ID changes, it also removes every other user still attached to
`arena-backend`, `arena-display` or `arena-backend-dev-public`, so an old ID is
revoked instead of remaining enabled. Users outside those policies are never
touched. To inspect without exposing credentials, reuse the service
environment:

```bash
docker compose --env-file .env.arena -f docker-compose.coolify.yml \
  run --rm --no-deps --entrypoint sh minio-init -c '
    mc alias set local "$MINIO_ENDPOINT" "$MINIO_ROOT_USER" "$MINIO_ROOT_PASSWORD" >/dev/null
    mc ls local
    mc admin user info local "$MINIO_ACCESS_KEY_ID"
    mc admin user info local "$MINIO_DISPLAY_ACCESS_KEY"
    mc admin policy info local arena-backend
    mc admin policy info local arena-display
  '
```

Expected access:

| User | private | preview | lmhub-cache |
|------|---------|---------|-------------|
| `arena-backend` | read/write/list/delete | read/write/list/delete | dev only read/write |
| `arena-display` | denied | read/list | denied |

The local verification in this repository starts only MinIO and `minio-init`
from the dev compose, then proves: both buckets exist; backend can put/get
private and preview; display can list/get preview; display is denied private
list/get and preview write. It also rotates both access-key IDs and verifies
the old backend/display credentials are rejected after `minio-init` removes the
stale users, then restores the default dev IDs. See the task report for the
captured output. Re-run the equivalent checks after changing policies or
upgrading MinIO.

## 6. Cloudflare Access and DNS [operator]

1. Point the panel hostname at Coolify (proxied through Cloudflare).
2. Create a Cloudflare Access application for the hostname. Use an allow policy
   for the operator identity/provider, or a service token for automation.
3. Keep the backend off public DNS. Only the frontend hostname should resolve
   to this stack. The backend bearer token is still required after Access; the
   two controls are independent.
4. If the CLI must reach the API remotely, remember that `ArenaClient` sends
   only `Authorization: Bearer`; it does not send Cloudflare Access service
   token headers. Run the CLI from the Docker host/private network, or put it
   behind a proxy that injects Access credentials. Do not disable Access just
   to make the CLI work.
5. Verify Access is enforced in a private browser window (unauthenticated
   request should redirect/block) and that `/api/health` still requires the
   bearer token when called from inside the network.
6. Nginx already sends CSP, `X-Frame-Options: DENY`, `nosniff`, a no-referrer
   policy and a restrictive permissions policy; keep HTTPS termination at
   Coolify/Cloudflare and do not add a second permissive proxy.

## 7. Health, disk and logs [operator]

Authenticated health check:

```bash
TOKEN=... # from the secret store
curl -fsS -H "Authorization: Bearer $TOKEN" \
  https://arena.example.com/api/health | python3 -m json.tool
```

Healthy is HTTP 200 and `"status":"ok"`. A 503 is a real dependency failure,
not an auth failure; the body lists:

- `database` — Postgres ping/queue depth;
- `publicStore` — external SeaweedFS `lmhub-cache`;
- `privateStore`, `previewStore` — MinIO buckets;
- `llmSocket` — the backend's own Unix-socket proxy at
  `/run/arena/llm.sock`;
- `disk` — host filesystem above the 80% warning threshold fails health.

The compose backend healthcheck uses the same endpoint with `ARENA_TOKEN` read
from the process environment; it does not print the token. Coolify will restart
the backend after repeated failures.

Routine checks:

```bash
docker compose --env-file .env.arena -f docker-compose.coolify.yml ps
docker compose --env-file .env.arena -f docker-compose.coolify.yml \
  logs --tail=200 arena-backend
df -h
docker system df
docker volume inspect arena-minio-data arena-exports
```

Watch for: repeated restarts, `minio-init` non-zero exit, health 503,
disk >80%, MinIO volume growth, Postgres connection errors, and worker
containers left in `created`/`running` after a backend crash (the dispatcher
recovers labeled containers on restart). Backend logs are redacted, but still
treat them as sensitive: they can contain run ids, model ids and error text.

`arena-exports` is the local recovery/download area; published artifacts remain
in MinIO/SeaweedFS. Do not prune labeled worker volumes while a run is active.

## 8. Backups and restore [operator]

No backup job is scheduled by this repository. Treat the following as an
outline and test it in a staging environment before relying on it.

### What to back up

- **Postgres**: arenas/runs/attempts/queue state. Use `pg_dump -Fc` or the
  provider's PITR. This is the source of truth for the panel.
- **MinIO private bucket** (`lmhub-arena-private`): statistics, logs, manifests,
  source archives. Needed to inspect and re-download past runs.
- **MinIO preview bucket** (`lmhub-arena-preview`): preview bundles served to
  the display.
- **`arena-exports` volume**: recovery downloads; optional if MinIO is backed
  up, but useful for fast restore.
- **Environment/secrets**: `ARENA_TOKEN`, DB/S3/MinIO credentials and provider
  keys in a secret manager — not in the backup archive.
- **Image digest**: record `ARENA_BACKEND_IMAGE` with each backup so a restore
  can reproduce the exact binary.
- **Public `lmhub-cache`**: owned by the external SeaweedFS service; back it up
  under that service's policy. The public index can be rebuilt with
  `arena reindex` from public `result.json` objects, but source objects are not
  regenerated by a reindex.

Example logical backup (run from a host with access; adjust names):

```bash
# Postgres, custom format; encrypt before copying off-site.
pg_dump -Fc "$DATABASE_URL" -f "arena-$(date -u +%Y%m%dT%H%M%SZ).dump"

# MinIO buckets. The minio-init service is read-only, so mount a writable
# backup directory at /backup for this one-off run. Credentials are piped on
# stdin, never passed as mc argv.
BACKUP_DIR="${ARENA_BACKUP_DIR:-/secure/arena-backup}"
install -d -m 700 "$BACKUP_DIR/private" "$BACKUP_DIR/preview"
docker compose --env-file .env.arena -f docker-compose.coolify.yml \
  run --rm --no-deps \
  -v "$BACKUP_DIR:/backup:rw" \
  --entrypoint sh minio-init -c '
    printf "%s\n%s\n" "$MINIO_ROOT_USER" "$MINIO_ROOT_PASSWORD" \
      | mc alias set local "$MINIO_ENDPOINT" >/dev/null
    mc mirror --preserve local/lmhub-arena-private /backup/private
    mc mirror --preserve local/lmhub-arena-preview /backup/preview
  '
```

For an off-site target, create a second alias from a secret-manager-provided
credential pair (again via stdin, not argv) and mirror to `backup/<bucket>`;
encrypt the target and restrict read access. Never put the root password in a
shell history line or a command argument.

Prefer `mc mirror` to an off-site S3/immutable target, or a volume snapshot
coordinated with MinIO. Encrypt at rest/in transit, restrict who can read the
backup, and set retention longer than the artifact retention windows.

### Restore outline

1. Stop the frontend and backend (and therefore new workers). Leave MinIO and
   Postgres running only as needed for the restore.
2. Restore Postgres into a fresh database, or restore the provider snapshot.
   Point `DATABASE_URL` at it.
3. Restore both MinIO buckets with `mc mirror`/snapshot. Preserve object keys
   and bucket names; policies/users are recreated by `minio-init`.
4. Restore `arena-exports` if it was backed up.
5. Start/recreate MinIO, then `minio-init`, then the backend, then the frontend
   (compose ordering does this). Confirm `minio-init: done`.
6. Verify `/api/health`, a known arena in the panel, a run manifest, a preview
   URL and the source download. Run `arena reindex` only if the public index is
   stale or missing.
7. Record the restore time, image digest and any data loss window.

## 9. Upgrade and rollback [operator]

Upgrade:

1. Take a Postgres backup and note the current backend digest.
2. Build/publish the new backend image and smoke it (`scripts/arena-image-smoke.sh`).
3. Update `ARENA_BACKEND_IMAGE` to the new digest; deploy. Migrations run at
   backend startup.
4. Verify `minio-init` still exits 0 (policy/image changes), health is 200,
   and a small mock/real arena completes.

Rollback:

1. Set `ARENA_BACKEND_IMAGE` back to the previous digest and redeploy. The
   compose file derives `WORKER_IMAGE` from it, so backend and workers roll
   back together.
2. Volumes (Postgres data, MinIO data, exports) are preserved by compose; do
   not `down -v` during a rollback.
3. Migrations in this repo are forward-only SQL (`crates/arena/migrations`).
   If the new backend applied an incompatible migration, rolling back the image
   is not enough: restore the pre-upgrade Postgres backup. Plan a maintenance
   window for schema changes.
4. A backend stop has a 120s grace period; the dispatcher recovers labeled
   running containers on the next start. Avoid forcing `docker kill` unless the
   host is unhealthy.

## 10. Troubleshooting

| Symptom | Check |
|---------|-------|
| `minio-init` fails | MinIO container healthy? `MINIO_ROOT_*` changed? policy files mounted at `/policies`? bucket env names still the defaults? image tag pullable? |
| Backend unhealthy, DB check fails | `DATABASE_URL`, network/TLS, role privileges, migrations in logs |
| Backend unhealthy, publicStore fails | external SeaweedFS endpoint/credentials/`lmhub-cache`; this is not MinIO |
| Backend unhealthy, private/preview fails | MinIO healthy, backend user/policy from `minio-init`, bucket names |
| Backend unhealthy, llmSocket fails | `/run/arena/llm.sock` exists and is a socket; `arena-llm-sock` volume mounted at `/run/arena` in backend |
| Backend unhealthy, disk check fails | free space above 80%; clean old exports/worker volumes or grow the disk |
| Frontend 502 | backend health; Nginx resolves `arena-backend` over `arena-control`; both services on that network |
| Frontend loads but API 401 | token mismatch, Access in front, or browser sessionStorage cleared; verify with curl inside the network |
| Worker container fails immediately | `WORKER_IMAGE` digest, image pull credentials, task catalog, `docker logs arena-run-*`; workers have no provider/S3/DB env by design |
| Workers cannot install pnpm packages | `arena-pnpm-store` was deleted/replaced or not the exact fixed name; first start should seed it from the backend image |
| Coolify cannot route frontend | external `coolify` network exists and frontend is attached; domain/port 80; no backend public route |
| MinIO console needed | production does not publish 9001; use an SSH tunnel or `docker compose exec` (do not expose it publicly) |

## 11. Security checklist

- Backend has no public port and is never behind a permissive route.
- Docker socket access is restricted to the backend host/Coolify project.
- `ARENA_TOKEN` is long, random and stored as a secret.
- Cloudflare Access protects the panel; bearer auth remains enabled.
- If `/api/*` is Access-bypassed so the SPA and CLI can use the bearer token,
  keep `ARENA_RATE_LIMIT_PER_MINUTE`/`_BURST` enabled and never expose the API
  without the bearer check. The panel origin stays behind Access.
- MinIO root credentials are not in the backend environment; the display user
  is preview-read-only; the backend user is private/preview only in production.
- Workers: `--network none`, read-only rootfs, cap-drop, no environment, and the
  backend image's agent UID/GID/group layout.
- `docker compose config` output is treated as secret because it resolves
  environment values.
- Backups are encrypted, access-controlled and restore-tested.
