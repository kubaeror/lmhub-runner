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
- the read-only task catalog at `/opt/arena/tasks`
  (`ARENA_TASKS_DIR=/opt/arena/tasks`) and the prewarm helper script;
- user/group `agent` at UID/GID 1001 and group `arena-llm` (GID 1002);
- `/work/workspace`, `/work/.home`, `/work/tmp` owned by `agent`,
  `/work/artifacts` root-only 0700, and `/work/.pnpm-store` group-writable;
- an offline pnpm store **and metadata cache** seeded from the exact pins in
  `arena/tasks/*.toml`; the metadata cache lives in `/work/.home/.cache` so
  build commands running with `HOME=/work/.home` can resolve without network.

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

The final stage declares `ENTRYPOINT ["lmhub-runner"]` and
`CMD ["arena", "worker", "--spec", "/work/spec.json"]`. Compose overrides the
command for the `serve` role; a worker container must never fall through to
the no-argument TUI. `queue::launch_claimed` also sets the same explicit
command on every container as defence in depth.

`docker/backend.Dockerfile` is **built and smoke-tested in Task 2.3**
(compose, health checks, preview screenshot run). Batch 5a only adds the
image definition; it was not built in this batch. `docker build --check` is a
Dockerfile syntax/lint check only; it does not prove the pnpm store, Playwright
browsers or the real preview path. Task 2.3 must prove all three by running the
built image.

The Task 2.3 image smoke must also run the real capture path with Playwright
available (the opt-in test below, or an equivalent worker run):

```bash
ARENA_REAL_PREVIEW=1 cargo test -p lmhub-arena real_preview_capture_is_opt_in -- --ignored
```
