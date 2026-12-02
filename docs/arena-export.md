# Arena export contract notes

The public `result.json` schema is versioned here as
`crates/arena/tests/fixtures/schema/result.v2.schema.json`. The display repo owns
the authoritative Zod contract (`web/packages/contracts/src/arena.ts`); this repo
must not vendor or fork it.

## Preview bundle allowlist

`preview.tar.gz` contains compiled static output only. The validator uses an
allowlist (`html`, `htm`, `css`, `js`, `mjs`, `cjs`, `json`, images, fonts,
`wasm`, `webmanifest`) and rejects unknown extensions. `robots.txt` is always
allowed; other `.txt` files are accepted only when they are a Next.js RSC
payload next to their route's `.html` (`index.txt`, `__next.*.txt`). Source
files, source maps, `.env*`, `node_modules`, server bundles and a plain
`README.md`/`source.txt` are rejected, and the preview is marked unavailable
rather than silently published.

## Private preview diagnostics

A failed preview never changes the public `success`/`buildStatus`; the public
result only contains `previewAvailable=false`. To keep operators able to tell a
Chromium crash from a non-static build, the worker writes
`private/preview-error.txt` (redacted and capped at 64 KiB) whenever
`PreviewArtifacts.error` is set. It lives beside the other private logs, is
secret-scanned, and is never copied into `public/`.

## Source archive crash debris

`source.tar.gz` excludes dependency/build trees (`node_modules`, `.next`,
`out`, ...), env files and symlinks. It also skips Linux core dumps named
`core` or `core.<pid>`: a build abort can leave a multi-hundred-MiB core file
in the workspace, and archiving it would fail the export with
`source_too_large` and lose the terminal artifacts. Other names such as
`core.ts` remain normal source.

## Unknown pricing

`costUsd` is `null` when pricing is unknown. It is never fabricated as `0`.
`tokenUsage.cacheReadTokens`, `cacheWriteTokens` and `cacheHitRate` are also
nullable when the provider does not report them.

## Display-contract gate

The current display `ArenaResultSchema` / `TokenUsageSchema` use `.optional()`
for `costUsd`, `cacheReadTokens`, `cacheWriteTokens` and `cacheHitRate`.
Zod's `.optional()` accepts `undefined`, not `null`. Before the Phase 1
display-contract gate, the display repo must switch those fields to
`.nullish()` (or an equivalent number-or-null schema) so the checked-in
fixtures validate unchanged. That change belongs in the display repo; this
repo only mirrors the contract types and records the requirement here.
