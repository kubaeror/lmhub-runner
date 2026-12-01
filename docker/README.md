# Arena Docker images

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
- user/group `agent` at UID/GID 1001 and group `arena-llm` (GID 1002);
- `/work/workspace`, `/work/.home`, `/work/tmp` owned by `agent`,
  `/work/artifacts` root-only 0700, and `/work/.pnpm-store` group-writable;
- an offline pnpm store seeded from the exact pins in `arena/tasks/*.toml`.

The seed can be reproduced manually:

```bash
python3 docker/prewarm-pnpm-store.py arena/tasks /work/.pnpm-store
```

or from inside the image before the cleanup step:

```bash
python3 /opt/arena/prewarm-pnpm-store.py /opt/arena/tasks /work/.pnpm-store
```

Only this image-build step needs network access. Workers run with
`--network none` and must succeed with
`pnpm install --offline --frozen-lockfile --store-dir /work/.pnpm-store`.

`docker/backend.Dockerfile` is **built and smoke-tested in Task 2.3**
(compose, health checks, preview screenshot run). Batch 5a only adds the
image definition; it was not built in this batch.

The Task 2.3 image smoke must also run the real capture path with Playwright
available (the opt-in test below, or an equivalent worker run):

```bash
ARENA_REAL_PREVIEW=1 cargo test -p lmhub-arena real_preview_capture_is_opt_in
```
