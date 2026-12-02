# syntax=docker/dockerfile:1

# Arena backend/worker image. The worker is the same binary with
# `lmhub-runner arena worker --spec /work/spec.json`; the serve role uses
# `arena serve`. Task 2.3 owns the compose file and the image smoke test.
#
# Build (from the repository root):
#   docker build -f docker/backend.Dockerfile -t lmhub-arena-backend:local .
#
# The pnpm store is seeded at image build time from arena/tasks/*.toml, because
# workers run with --network none and must install offline.

FROM rust:1.98-bookworm AS builder
WORKDIR /src
COPY . .
RUN cargo build --release --locked --bin lmhub-runner

FROM node:26-bookworm-slim AS runtime

ENV DEBIAN_FRONTEND=noninteractive \
    NODE_PATH=/opt/arena/node_modules \
    PLAYWRIGHT_BROWSERS_PATH=/opt/arena/ms-playwright \
    ARENA_TASKS_DIR=/opt/arena/tasks \
    COREPACK_ENABLE_PROJECT_SPEC=0

RUN apt-get update \
    && apt-get install -y --no-install-recommends \
        ca-certificates \
        python3 \
    && rm -rf /var/lib/apt/lists/*

# Pinned package manager (the task lockfiles are pnpm 12.x format).
RUN npm install --global pnpm@12.2.1 \
    && pnpm --version

# Playwright + Chromium live in root-owned /opt/arena. `install --with-deps`
# installs the shared libraries Chromium needs (fonts, NSS, X11, etc.).
RUN mkdir -p /opt/arena \
    && cd /opt/arena \
    && npm install playwright@1.65.2 \
    && ./node_modules/.bin/playwright install --with-deps chromium \
    && chmod -R a+rX /opt/arena/ms-playwright /opt/arena/node_modules

COPY arena/scripts/preview-screenshot.cjs /opt/arena/scripts/preview-screenshot.cjs
COPY docker/prewarm-pnpm-store.py /opt/arena/prewarm-pnpm-store.py
COPY arena/tasks /opt/arena/tasks

# UID/GID 1001 matches the worker spec default; `arena-llm` is the read-only
# LLM proxy socket group (the agent user is deliberately not a member).
RUN groupadd --gid 1001 agent \
    && useradd --uid 1001 --gid 1001 --home-dir /work/.home \
        --no-create-home --shell /usr/sbin/nologin agent \
    && groupadd --gid 1002 arena-llm

RUN mkdir -p /work/workspace /work/artifacts /work/.home /work/tmp /work/.pnpm-store \
    && chown agent:agent /work/workspace /work/.home /work/tmp \
    && chown root:root /work/artifacts \
    && chmod 0755 /work/workspace \
    && chmod 0700 /work/artifacts /work/.home /work/tmp \
    && chmod 0755 /opt/arena /opt/arena/scripts \
    && chmod 0755 /opt/arena/scripts/preview-screenshot.cjs

# Seed the shared store and the agent-visible pnpm metadata cache with every
# exact task pin. This is the only step that needs the network; the worker
# never installs from the registry. The metadata cache must live under
# `/work/.home` because build commands run with HOME=/work/.home and offline
# resolution fails without it.
#
# The task catalog and the seed script stay in the final image: the backend
# reads `<ARENA_TASKS_DIR>/<id>.toml|.md` at runtime for /api/tasks, prompt
# hashing and spec creation. Keep them root-owned and read-only for the agent.
RUN python3 /opt/arena/prewarm-pnpm-store.py /opt/arena/tasks /work/.pnpm-store /work/.home \
    && chown -R agent:agent /work/.pnpm-store /work/.home \
    && chmod -R u+rwX,g+rwX /work/.pnpm-store \
    && chmod 0700 /work/.home \
    && chmod 0755 /opt/arena/prewarm-pnpm-store.py \
    && chmod -R a-w /opt/arena/tasks \
    && test -f /opt/arena/tasks/website.toml \
    && test -f /opt/arena/tasks/website.md \
    && test -f /opt/arena/tasks/website-3d.toml \
    && test -f /opt/arena/tasks/website-3d.md \
    && test -x /opt/arena/prewarm-pnpm-store.py

COPY --from=builder /src/target/release/lmhub-runner /usr/local/bin/lmhub-runner

WORKDIR /work
EXPOSE 8080

# The backend/worker image runs one of two roles. Compose overrides the
# command for `serve`; the default is always a worker with an explicit spec
# path so Docker can never invoke the no-argument TUI.
ENTRYPOINT ["lmhub-runner"]
CMD ["arena", "worker", "--spec", "/work/spec.json"]
