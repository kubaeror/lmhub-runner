# Arena admin frontend

React 19 + Vite + TypeScript + Tailwind admin SPA for the Arena backend.
It is served by Nginx in production; all API calls are same-origin under
`/api` and use `Authorization: Bearer <ARENA_TOKEN>`.

## Development

```bash
pnpm install
pnpm dev          # http://127.0.0.1:5173
pnpm typecheck
pnpm test
pnpm build
pnpm preview      # http://127.0.0.1:4173
```

The Vite dev server proxies `/api` to `http://127.0.0.1:8080` by default;
override it with `ARENA_DEV_API=http://host:port pnpm dev`.

## Auth

- Sign-in calls `GET /api/health` with the entered token before storing it.
- The token is stored under `ARENA_TOKEN` in `sessionStorage` only.
- Any `401` clears the token and redirects to `/login`.
- Logout clears `sessionStorage`.

## Routes

`/login`, `/`, `/arenas/new`, `/arenas/:id`, `/runs/:id`, `/settings`.

## SSE

Arena detail uses `fetch` streaming (not `EventSource`) to send the bearer
header. It parses `event:`/`data:` frames, reconnects with exponential backoff,
and starts a 2-second polling fallback on stream failure. The stream is
aborted on unmount.

## Image

Build from the repository root (or with `arena-frontend` as the context):

```bash
docker build -f docker/frontend.Dockerfile -t lmhub-arena-frontend:local .
docker run --rm lmhub-arena-frontend:local nginx -t
```

The image contains the Vite `dist/` build and `nginx.conf`, proxies `/api/`
to `arena-backend:8080`, disables proxy buffering for SSE, and exposes port 80
with a `/healthz` Docker healthcheck.

## Tests

Vitest + jsdom + Testing Library. `fetch` is mocked; no live backend is needed.
Coverage includes login/session behavior, arena list and detail, the exact
create payload, 422 duplicate errors, run logs/manifest/file viewing, SSE
fallback polling and global 401 logout.
