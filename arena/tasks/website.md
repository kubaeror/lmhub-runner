# Task: build a website from scratch

The working directory is empty. Create every file from scratch; do not look
for or assume any existing code, configuration, or assets.

## Rules

- Use pnpm only for package management and for running scripts. Do not use
  npm, yarn, bun, or npx.
- Dependencies are installed offline by the harness from the fixed
  `package.json`. Do not run `pnpm install` or any other package-manager
  install command; the harness runs the offline install and `pnpm build`
  after your turn.
- Build with Next.js using the App Router.
- Configure a static export in `next.config.mjs` (or `next.config.ts`) with
  exactly these settings:

  ```json
  {
    "output": "export",
    "images": { "unoptimized": true }
  }
  ```

  In other words use `output: "export"` and `images.unoptimized: true`.

- Create `postcss.config.mjs` using `@tailwindcss/postcss`, and a global
  stylesheet named `globals.css` that imports `tailwindcss`.
- No external fonts, images, APIs, or network assets. Everything must be
  self-contained: bundle fonts and images locally or use system fonts and CSS.
- Add a `"build"` script. `pnpm build` must succeed and must produce
  `out/index.html`.
- Do not use server actions, API routes, middleware, or any dynamic server
  features. The result must be fully static HTML, CSS, and client JavaScript.
- Use the App Router page/layout conventions; client components are allowed
  only when they do not fetch from the network.
- The finished site must render correctly when served as plain static files
  from `out/`, with no build-time-only behavior.

## package.json (fixed)

The pins are fixed: do not change, add, or remove any dependency version, and
do not add extra packages. Dependency versions may not be changed. Write this
exact `package.json` and install from it.

```json
{{package_json}}
```

## Deliverable

Create a polished, responsive multi-section website appropriate for the
scenario. Implement the requested design completely, including every section,
navigation entry, and interaction. When you are done, the harness runs
`pnpm install --offline` and `pnpm build`; that build must produce
`out/index.html`. Do not run `pnpm install` yourself.
