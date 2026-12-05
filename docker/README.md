# Arena Docker images and compose stacks

The repository ships two compose stacks:

| File | Use |
|------|-----|
| `docker-compose.dev.yml` | Local Postgres 18.7 + MinIO + backend + frontend (ports 8080/8081, token `dev-token`) |
| `docker-compose.coolify.yml` | Production/Coolify: external Postgres and SeaweedFS, private MinIO, no public backend port |

Full architecture, API and operator instructions live in
[`docs/arena.md`](../docs/arena.md) and
[`docs/arena-runbook.md`](../docs/arena-runbook.md).

## Local compose quickstart

```bash
docker compose -f docker-compose.dev.yml up -d postgres minio minio-init
docker compose -f docker-compose.dev.yml up -d --build arena-backend arena-frontend
open http://127.0.0.1:8081      # token: dev-token
```

The backend image build is the slow part (Rust release build + pnpm/Playwright
seed). The dev stack uses committed local-only credentials, MinIO for
`lmhub-cache`/private/preview, and provider keys from optional environment
variables. `docker compose -f docker-compose.dev.yml down` stops it. Do **not**
use `down -v` for routine cleanup: it also removes the shared
`arena-pnpm-store` volume (and the dev socket/export volumes), which forces
Docker to reseed the offline store and breaks any worker that is installing.
Remove only a specific obsolete volume with `docker volume rm`, and never while
workers may be installing.

## Production compose notes

- The backend image must be an immutable digest:
  `ARENA_BACKEND_IMAGE=ghcr.io/OWNER/lmhub-arena-backend@sha256:...`. Compose
  passes the same value as `WORKER_IMAGE`.
- The backend has no published port; only the frontend publishes
  `${ARENA_FRONTEND_PORT:-8080}:80` and proxies `/api/` to
  `arena-backend:8080` over `arena-control`.
- `arena-llm-sock` and `arena-pnpm-store` are pinned as **explicit volume
  names** because the backend passes those names to the Docker API when it
  creates worker containers. A Compose project prefix would make workers mount
  empty volumes and break the offline install/LLM proxy.
- MinIO is private/preview only. The public `lmhub-cache` bucket remains the
  existing external SeaweedFS; `S3_*` points at it. Do not create another
  public bucket in MinIO.
- Upstream `minio/minio` and `quay.io/minio/minio` images were withdrawn in
  2026, and `minio/mc` was archived. The compose files use the maintained
  drop-in forks, pinned to multi-arch manifest-list digests:

  ```text
  pgsty/minio:RELEASE.2026-08-04T00-00-00Z@sha256:b6bfe7239bfc83fb90d31612d9704d86039dd714f7904b3f1ad68f211e602372
  pgsty/mc:RELEASE.2026-11-12T00-00-00Z@sha256:b532278b7a3747dbab6fe45eebb40a653efa704e6758e24e9d9ec54fc96c1800
  ```

  They keep the `minio`/`mc` commands, `MINIO_ROOT_*` variables, bucket/IAM API
  and health endpoint used by `minio-init`. To update, resolve the new
  multi-arch digest (`docker buildx imagetools inspect pgsty/minio:TAG` or
  `docker manifest inspect`), change **both** compose files, run
  `docker compose config`, and re-run the MinIO policy/rotation test. Never
  replace the digest with a tag-only reference.
- `docker/minio-init.sh` is idempotent: it waits for MinIO, creates buckets,
  creates/updates the backend and display users, and applies
  `docker/minio-policies/{backend,display}.json` (plus the dev-public policy
  only when `MINIO_CREATE_PUBLIC_BUCKET=1`). It pipes credentials on stdin
  instead of argv, never prints secrets, refuses non-default bucket names that
  would not match the policy resources, and revokes stale users still attached
  to the Arena policies when an access-key ID changes.
- Install a private env copy with
  `install -m 600 .env.arena.example .env.arena`, fill the placeholders, and
  run `docker compose --env-file .env.arena -f docker-compose.coolify.yml config`.
  `.env`, `.env.arena` and `.env.*` are git-ignored; only the example is
  tracked. That command resolves secrets; use the example file when sharing
  output.

## Frontend image (`frontend.Dockerfile`)

Build from the repository root (supported) or with `arena-frontend` as the
context:

```bash
docker build -f docker/frontend.Dockerfile -t lmhub-arena-frontend:local .
docker build -f docker/frontend.Dockerfile -t lmhub-arena-frontend:local arena-frontend
```

The multi-stage image installs pnpm `12.2.1`, runs the Vite build with the
frozen lockfile, then serves `dist/` from `nginx:1.29-alpine`. Nginx provides
SPA fallback, gzip and security headers, and proxies `/api/` (including SSE)
to `arena-backend:8080` with `proxy_buffering off`, `X-Accel-Buffering: no`
and a one-hour read timeout. `/healthz` is used by the image healthcheck.

## Backend/worker image (`backend.Dockerfile`)

Build from the repository root:

```bash
docker build -f docker/backend.Dockerfile -t lmhub-arena-backend:local .
```

The image contains:

- `lmhub-runner` (release build) on Node 26 bookworm-slim;
- pnpm `12.2.1`, Python 3, Playwright `1.65.2` + Chromium in root-owned
  `/opt/arena` (browsers in `/opt/arena/ms-playwright`, modules in
  `/opt/arena/node_modules`, both agent-readable);
- the screenshot driver at `/opt/arena/scripts/preview-screenshot.cjs`;
- the read-only task catalog at `/opt/arena/tasks`
  (`ARENA_TASKS_DIR=/opt/arena/tasks`) and the prewarm helper script;
- user/group `agent` at UID/GID 1001 and group `arena-llm` (GID 1002);
- `/work/workspace` agent-owned **0777**, `/work/screenshots` root-owned
  **0777**, `/work/.home` and `/work/tmp` agent-owned 0700,
  `/work/artifacts` root-only 0700, and `/work/.pnpm-store` group-writable;
- an offline pnpm store **and metadata cache** seeded from the exact pins in
  `arena/tasks/*.toml`; the metadata cache lives in `/work/.home/.cache` so
  build commands running with `HOME=/work/.home` can resolve without network.

### Why the workspace is 0777 (and private dirs stay 0700)

Production workers run as root with `--cap-drop ALL --cap-add SETUID --cap-add
SETGID` and no `DAC_OVERRIDE`. Two identities write the same workspace:

- the root worker's file tools (`write_file`, `create_directory`, ...), and
- agent commands/builds dropped to UID/GID 1001.

The workspace is therefore 0777 and the worker sets `umask 0000` for the agent
phase, so root-created files/dirs are 0666/0777 and the agent can edit them.
The agent-owned `TMPDIR`/`HOME` stay 0700, and the worker's capture directory
is a separate root-owned 0700 directory (`/work/artifacts/capture`): captures
are opened by root before the child drops privileges, so they never require
writing into the agent-owned `/work/tmp`. `/work/artifacts` (statistics,
conversation, source archive, preview errors) stays root-only 0700. Do not add
`DAC_OVERRIDE` or widen these directories; the modes and the container are the
boundary.

Screenshots need the inverse access: Chromium runs as the agent and writes the
PNGs, then the root worker reads and removes them. They go to `/work/screenshots`
(root-owned 0777) rather than `/work/tmp`; Chromium's scratch files still stay
in the agent-owned 0700 TMPDIR. The screenshot command's stdout/stderr captures
go to the private capture directory like every other command.

### Screenshot memory limit

Chromium reserves a very large virtual address space before rendering. The
Playwright command therefore runs with `RLIMIT_AS` unlimited (`FSIZE` 512 MiB,
`NOFILE` 4096). The container memory cgroup (`--memory 4g` in `docker.rs` and
the smoke script) is the real memory bound; install/build keep the 4 GiB
address-space limit and agent tools keep their original limits.

The seed can be reproduced manually (the optional third argument is the
agent-visible HOME used for pnpm's metadata cache):

```bash
python3 docker/prewarm-pnpm-store.py arena/tasks /work/.pnpm-store /work/.home
```

or from inside the image at any time (the task catalog and helper stay in the
final image):

```bash
python3 /opt/arena/prewarm-pnpm-store.py /opt/arena/tasks /work/.pnpm-store /work/.home
```

`ARENA_TASKS_DIR` points the backend at `/opt/arena/tasks`; the worker image
must never delete it because `/api/tasks`, prompt hashing and worker-spec
creation read `<id>.toml`/`<id>.md` from there. The image build asserts the
four task files exist and makes the catalog read-only for the agent.

Only this image-build step needs network access. Workers run with
`--network none` and must succeed with:

```bash
pnpm install --offline --no-frozen-lockfile --store-dir /work/.pnpm-store
pnpm build
```

The workspace has no lockfile by design (the model is told not to run
`pnpm install`), and `CI=1` would otherwise require a frozen lockfile, so the
explicit `--no-frozen-lockfile` is required. The metadata cache is as
important as the content-addressable store: without it pnpm fails offline with
`ERR_PNPM_NO_OFFLINE_META`.

Install runs under the worker's 4 GiB `RLIMIT_AS`. The fixed `pnpm build`
command uses an 8 GiB address-space guard: Next.js 16/Turbopack's Rust SWC
workers intermittently abort with a Rust `memory allocation failed` under a
4 GiB `RLIMIT_AS` even when the 4 GiB memory cgroup did not OOM-kill anything
(`OOMKilled=false`). The cgroup remains the real memory bound; the larger
address-space guard only prevents a runaway mapping. A build that still aborts
may leave a `core`/`core.<pid>` file; those are crash debris and are excluded
from `source.tar.gz` (a legitimate `core.ts` is not). Agent tool commands keep
their original 2 GiB limits.

The final stage declares `ENTRYPOINT ["lmhub-runner"]` and
`CMD ["arena", "worker", "--spec", "/work/spec.json"]`. Compose overrides the
command for the `serve` role; a worker container must never fall through to
the no-argument TUI. `queue::launch_claimed` also sets the same explicit
command on every container as defence in depth.

`docker/backend.Dockerfile` is **built and smoke-tested in Task 2.3** by
`scripts/arena-image-smoke.sh` (below). Batch 5a only adds the image
definition; it was not built in that batch. `docker build --check` is a Dockerfile
syntax/lint check only; it does not prove the pnpm store, Playwright browsers or
the real preview path. The smoke script proves all three by running the built
image.

## Image smoke (`scripts/arena-image-smoke.sh`)

This is the Task 2.3 backend-image smoke. It builds the image, checks the baked
tooling/catalog, then runs one real `providerId=mock` worker under the
production security envelope:

```bash
./scripts/arena-image-smoke.sh
# ARENA_IMAGE=lmhub-arena-backend:local ./scripts/arena-image-smoke.sh
```

The worker container uses `--network none --shm-size=1g --pids-limit 512
--memory 4g --cpus 2 --cap-drop ALL --cap-add SETUID --cap-add SETGID
--security-opt no-new-privileges --group-add 1002`, a read-only rootfs with a
tmpfs `/tmp`, and the image's default CMD
(`arena worker --spec /work/spec.json`). The script asserts:

- `arena --help` lists the commands; Node, pnpm, Python 3, Playwright/Chromium,
  the task catalog, the offline store and the agent UID/GID are present;
- exit 0, `result.success=true`, `buildStatus=success`,
  `previewAvailable=true`;
- both screenshots, `preview.tar.gz`/`preview.json`, and a source tar without
  `node_modules`;
- `private/statistics.json` schema 2 and the public tree contains only
  `result.json` + the two screenshots (private diagnostics stay private);
- `/work/workspace` is 0777, private directories are 0700, and root-created
  workspace files are 0666.

The script prints `PASS`/`FAIL` and removes its container, volume and temp
directory on exit. It needs Docker and host Python 3. Set
`ARENA_SMOKE_KEEP=1` to keep the export tree for debugging.

The opt-in real-capture test below is still useful from a development shell:

```bash
ARENA_REAL_PREVIEW=1 cargo test -p lmhub-arena real_preview_capture_is_opt_in -- --ignored
```
