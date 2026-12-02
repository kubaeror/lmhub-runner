# Arena worker scripts

## `preview-screenshot.cjs`

Embedded into `lmhub-runner` at compile time and installed into a root-owned
0755 directory (`/opt/arena/scripts` in the image, or
`<work-root>/.arena-root/scripts` outside it) before use. It never lives in
`/work/tmp`, which is agent-writable. The worker runs it as the unprivileged
`agent` user:

```bash
node preview-screenshot.cjs <out-dir> <desktop.png> <mobile.png>
```

- Serves `<out-dir>` on `127.0.0.1` on an ephemeral port (no directory
  listing, no traversal, symlinks refused) and waits for HTTP 200 before
  opening Chromium.
- Captures full-page screenshots at 1440×900 and 390×844.
- Chromium flags: `--use-gl=swiftshader`, `--enable-unsafe-swiftshader`,
  `--disable-dev-shm-usage`, `--no-sandbox` and `--disable-gpu-sandbox`.
- **`--no-sandbox` is required in the worker container.** The agent UID cannot
  use Chromium's SUID sandbox and the worker drops all Linux capabilities
  except SETUID/SETGID (which the root worker needs to drop privileges). The
  container and sandbox limits are the security boundary; Chromium itself runs
  unprivileged.
- Playwright is resolved with `createRequire` anchored at
  `/opt/arena/scripts/preview-screenshot.cjs` and through the explicitly passed
  `NODE_PATH=/opt/arena/node_modules` (overridable with
  `ARENA_PLAYWRIGHT_NODE_PATH`). It never resolves from the workspace or
  `/work/tmp`.
- The worker passes
  `PLAYWRIGHT_BROWSERS_PATH=/opt/arena/ms-playwright`
  (`ARENA_PLAYWRIGHT_BROWSERS_PATH` overrides it). The script never touches the
  network: the only URL opened is the loopback static server.

## Offline pnpm store

Workers run with `--network none`, so `/work/.pnpm-store` **and the pnpm
metadata cache under `/work/.home/.cache/pnpm`** must be seeded by the backend
image before a run (`docker/backend.Dockerfile`, Task 2.3). `build.rs`
creates/owns the store directory for local runs and always invokes:

```bash
pnpm install --offline --no-frozen-lockfile --store-dir /work/.pnpm-store
pnpm build
```

with `HOME=/work/.home`, `TMPDIR=/work/tmp`, `COREPACK_ENABLE_PROJECT_SPEC=0`
and the pinned `NPM_CONFIG_REGISTRY=https://registry.npmjs.org/`. The explicit
`--no-frozen-lockfile` is needed because the arena workspace has no lockfile
and `CI=1` otherwise expects one. A missing package (or missing metadata) in
the seeded cache is reported as `install_failed`; it is never fetched at run
time.
