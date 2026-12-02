#!/usr/bin/env node
/*
 * Arena static-preview screenshot driver.
 *
 * Usage: node preview-screenshot.cjs <out-dir> <desktop.png> <mobile.png>
 *
 * The script serves <out-dir> on 127.0.0.1 with an ephemeral port (no
 * directory listing, no traversal, no symlink following), waits for HTTP 200
 * on `/`, then captures full-page screenshots at 1440x900 and 390x844 with
 * Playwright's Chromium.
 *
 * Chromium runs as the unprivileged `agent` user inside the worker container.
 * `--no-sandbox` is REQUIRED there: the worker drops all capabilities except
 * SETUID/SETGID for the root process, and the agent user cannot use the
 * Chromium SUID sandbox (nor unprivileged user namespaces under the legacy
 * sandbox). The container/sandbox boundary, not Chromium's own sandbox, is the
 * security boundary; Chromium still runs without privileges.
 *
 * WebGL is forced through SwiftShader (`--use-gl=swiftshader` plus
 * `--enable-unsafe-swiftshader`) because the worker has no GPU, and
 * `--disable-dev-shm-usage` avoids relying on the container's /dev/shm.
 *
 * Playwright must be resolvable from this script (the backend image installs
 * it and sets NODE_PATH; tests skip when it is absent). No network is used:
 * the only URL opened is the loopback static server.
 */
"use strict";

const fs = require("fs");
const http = require("http");
const path = require("path");
const { createRequire } = require("module");

const [outDirArg, desktopArg, mobileArg] = process.argv.slice(2);
if (!outDirArg || !desktopArg || !mobileArg) {
  console.error("usage: preview-screenshot.cjs <out-dir> <desktop.png> <mobile.png>");
  process.exit(2);
}

const root = fs.realpathSync(outDirArg);
const routes = {
  ".html": "text/html; charset=utf-8",
  ".css": "text/css; charset=utf-8",
  ".js": "text/javascript; charset=utf-8",
  ".mjs": "text/javascript; charset=utf-8",
  ".json": "application/json",
  ".png": "image/png",
  ".jpg": "image/jpeg",
  ".jpeg": "image/jpeg",
  ".gif": "image/gif",
  ".svg": "image/svg+xml",
  ".webp": "image/webp",
  ".avif": "image/avif",
  ".ico": "image/x-icon",
  ".txt": "text/plain; charset=utf-8",
  ".woff": "font/woff",
  ".woff2": "font/woff2",
  ".ttf": "font/ttf",
  ".wasm": "application/wasm",
};

function insideRoot(candidate) {
  return candidate === root || candidate.startsWith(root + path.sep);
}

function resolveRequestPath(requestUrl) {
  let pathname;
  try {
    pathname = decodeURIComponent(new URL(requestUrl, "http://127.0.0.1").pathname);
  } catch {
    return null;
  }
  if (pathname.includes("\0")) return null;
  let relative = pathname.replace(/^\/+/, "");
  if (relative === "" || relative.endsWith("/")) relative += "index.html";
  const candidate = path.resolve(root, relative);
  if (!insideRoot(candidate)) return null;
  return candidate;
}

function send(res, status, body, type) {
  res.writeHead(status, {
    "content-type": type || "text/plain; charset=utf-8",
    "cache-control": "no-store",
    "x-content-type-options": "nosniff",
  });
  res.end(body);
}

const server = http.createServer((req, res) => {
  if (req.method !== "GET" && req.method !== "HEAD") {
    send(res, 405, "method not allowed");
    return;
  }
  const candidate = resolveRequestPath(req.url || "/");
  if (!candidate) {
    send(res, 403, "forbidden");
    return;
  }
  let stat;
  try {
    stat = fs.lstatSync(candidate);
  } catch {
    send(res, 404, "not found");
    return;
  }
  if (stat.isSymbolicLink()) {
    send(res, 404, "not found");
    return;
  }
  if (stat.isDirectory()) {
    const index = path.join(candidate, "index.html");
    try {
      stat = fs.lstatSync(index);
      if (stat.isSymbolicLink() || !stat.isFile()) throw new Error("not a file");
    } catch {
      send(res, 404, "not found");
      return;
    }
    return serveFile(index, stat, req, res);
  }
  if (!stat.isFile()) {
    send(res, 404, "not found");
    return;
  }
  serveFile(candidate, stat, req, res);
});

function serveFile(file, stat, req, res) {
  let real;
  try {
    real = fs.realpathSync(file);
  } catch {
    send(res, 404, "not found");
    return;
  }
  if (!insideRoot(real)) {
    send(res, 403, "forbidden");
    return;
  }
  const type = routes[path.extname(real).toLowerCase()] || "application/octet-stream";
  res.writeHead(200, {
    "content-type": type,
    "content-length": stat.size,
    "cache-control": "no-store",
    "x-content-type-options": "nosniff",
  });
  if (req.method === "HEAD") {
    res.end();
    return;
  }
  fs.createReadStream(real).on("error", () => res.destroy()).pipe(res);
}

function waitForHttp(url, timeoutMs) {
  const deadline = Date.now() + timeoutMs;
  return new Promise((resolve, reject) => {
    const attempt = () => {
      const request = http.get(url, (response) => {
        response.resume();
        if (response.statusCode === 200) {
          resolve();
          return;
        }
        retry(new Error(`HTTP ${response.statusCode}`));
      });
      request.on("error", retry);
      request.setTimeout(2000, () => request.destroy(new Error("timeout")));
    };
    const retry = (error) => {
      if (Date.now() >= deadline) {
        reject(new Error(`static server did not return 200: ${error.message}`));
        return;
      }
      setTimeout(attempt, 100);
    };
    attempt();
  });
}

function loadPlaywright() {
  // Anchor module resolution at the root-owned /opt/arena tree (or the
  // configured NODE_PATH), never at the workspace or /work/tmp. NODE_PATH is
  // passed explicitly by the worker because the sandbox clears the env.
  const anchor =
    process.env.ARENA_PLAYWRIGHT_REQUIRE || "/opt/arena/scripts/preview-screenshot.cjs";
  const arenaRequire = createRequire(anchor);
  const candidates = ["playwright", "playwright-core", "@playwright/test"];
  for (const name of candidates) {
    try {
      return arenaRequire(name);
    } catch {
      // Try the next layout.
    }
  }
  throw new Error(
    "Playwright is not installed; expected playwright/playwright-core under /opt/arena/node_modules"
  );
}

async function main() {
  await new Promise((resolve, reject) => {
    server.once("error", reject);
    server.listen(0, "127.0.0.1", resolve);
  });
  const port = server.address().port;
  const base = `http://127.0.0.1:${port}`;
  await waitForHttp(`${base}/`, 15000);

  const { chromium } = loadPlaywright();
  const browser = await chromium.launch({
    headless: true,
    args: [
      "--use-gl=swiftshader",
      "--enable-unsafe-swiftshader",
      "--disable-dev-shm-usage",
      // Required in this container: see the header comment. Chromium still
      // runs as the unprivileged agent user inside the worker sandbox.
      "--no-sandbox",
      "--disable-gpu-sandbox",
      "--hide-scrollbars",
    ],
  });

  try {
    for (const [file, viewport] of [
      [desktopArg, { width: 1440, height: 900 }],
      [mobileArg, { width: 390, height: 844 }],
    ]) {
      const page = await browser.newPage({ viewport });
      try {
        await page.goto(`${base}/`, { waitUntil: "networkidle", timeout: 30000 });
        await page.screenshot({ path: file, fullPage: true });
      } finally {
        await page.close();
      }
    }
  } finally {
    await browser.close();
  }
}

main()
  .then(() => {
    server.close();
    process.exit(0);
  })
  .catch((error) => {
    console.error(error && error.stack ? error.stack : String(error));
    server.close();
    process.exit(1);
  });
