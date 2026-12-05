# syntax=docker/dockerfile:1

# Arena admin SPA image: Vite build, then Nginx serving the SPA and proxying
# /api/ to the backend (including the SSE endpoint).
#
# Supported build contexts (both are tested):
#   docker build -f docker/frontend.Dockerfile -t lmhub-arena-frontend:smoke .
#   docker build -f docker/frontend.Dockerfile -t lmhub-arena-frontend:smoke arena-frontend
#
# The context is normalized into /src so the rest of the file is identical.

FROM node:26-bookworm-slim AS build

ENV CI=1 \
    PNPM_HOME=/pnpm \
    PATH=/pnpm:$PATH

# The repository pins pnpm 12.2.1; install it explicitly because Node images
# do not guarantee a Corepack shim.
RUN npm install --global pnpm@12.2.1 \
    && pnpm --version

WORKDIR /src

# Copy the context once, then select arena-frontend/ (repository root context)
# or the current directory (arena-frontend context).
COPY . /context
RUN set -eux; \
    if [ -f /context/arena-frontend/package.json ]; then \
        src=/context/arena-frontend; \
    else \
        src=/context; \
    fi; \
    mkdir -p /out; \
    cp -a "$src/." /src/; \
    cp "$src/nginx.conf" /out/nginx.conf; \
    rm -rf /context

RUN pnpm install --frozen-lockfile
RUN pnpm build

FROM nginx:1.29-alpine AS runtime

# Pull patched Alpine packages (brotli/libxslt/openssl/curl and friends) into
# the runtime layer; Coolify's image scan blocks deployments with exploited
# fixed-in CVEs even when the vulnerable package is only a transitive base
# dependency. Keep this before copying the app so it is cached independently.
RUN apk upgrade --no-cache \
    && rm -rf /var/cache/apk/*

# The default page is replaced entirely by the Vite output.
RUN rm -rf /usr/share/nginx/html/*
COPY --from=build /src/dist/ /usr/share/nginx/html/
COPY --from=build /out/nginx.conf /etc/nginx/conf.d/default.conf

# Fail the image build if the config is invalid. proxy_pass uses a variable so
# this check does not resolve the compose-only `arena-backend` hostname.
RUN nginx -t

EXPOSE 80

HEALTHCHECK --interval=30s --timeout=3s --start-period=5s --retries=3 \
    CMD wget -q -O /dev/null http://127.0.0.1/healthz || exit 1

STOPSIGNAL SIGQUIT
CMD ["nginx", "-g", "daemon off;"]
