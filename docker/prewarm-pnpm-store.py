#!/usr/bin/env python3
"""Pre-warm a pnpm store and metadata cache from the exact arena task pins.

Workers run with `--network none`; the backend image must contain every
package the tasks pin so the worker's
`pnpm install --offline --no-frozen-lockfile --store-dir /work/.pnpm-store`
can resolve from the shared store. The pnpm metadata cache is as important as
the content-addressable store: offline resolution fails with
`ERR_PNPM_NO_OFFLINE_META` without it. It must live in the agent-visible HOME
(`/work/.home`), because build commands run with `HOME=/work/.home`.

Usage: prewarm-pnpm-store.py <arena/tasks dir> <store dir> [agent home dir]

When `agent home dir` is supplied, pnpm runs with `HOME=<home>` and
`XDG_CACHE_HOME=<home>/.cache`; the caller owns chowning those trees to the
agent UID after this script finishes.
"""

from __future__ import annotations

import json
import os
import pathlib
import subprocess
import sys
import tempfile
import tomllib


def main() -> int:
    if len(sys.argv) not in (3, 4):
        print(__doc__, file=sys.stderr)
        return 2
    tasks_dir = pathlib.Path(sys.argv[1])
    store_dir = pathlib.Path(sys.argv[2])
    home_dir = pathlib.Path(sys.argv[3]) if len(sys.argv) == 4 else None
    if not tasks_dir.is_dir():
        print(f"task directory not found: {tasks_dir}", file=sys.stderr)
        return 2

    dependencies: dict[str, str] = {}
    dev_dependencies: dict[str, str] = {}

    for task_file in sorted(tasks_dir.glob("*.toml")):
        with task_file.open("rb") as handle:
            task = tomllib.load(handle)
        for section, target in (
            ("dependencies", dependencies),
            ("dev_dependencies", dev_dependencies),
        ):
            for name, version in task.get(section, {}).items():
                existing = target.get(name)
                if existing is not None and existing != version:
                    raise SystemExit(
                        f"conflicting pins for {name}: {existing} vs {version} "
                        f"in {task_file.name}"
                    )
                target[name] = version

    if not dependencies:
        raise SystemExit("no task dependencies found")

    store_dir.mkdir(parents=True, exist_ok=True)
    env = os.environ.copy()
    if home_dir is not None:
        cache_dir = home_dir / ".cache"
        cache_dir.mkdir(parents=True, exist_ok=True)
        env["HOME"] = str(home_dir)
        env["XDG_CACHE_HOME"] = str(cache_dir)
        # pnpm also honours PNPM_HOME for global binaries; keep it inside the
        # agent-visible home rather than leaking a root-owned path into specs.
        env["PNPM_HOME"] = str(home_dir / ".local" / "share" / "pnpm")
        pathlib.Path(env["PNPM_HOME"]).mkdir(parents=True, exist_ok=True)
    seed = pathlib.Path(tempfile.mkdtemp(prefix="arena-pnpm-seed-"))
    try:
        package = {
            "name": "arena-pnpm-store-seed",
            "private": True,
            "dependencies": dependencies,
            "devDependencies": dev_dependencies,
        }
        (seed / "package.json").write_text(json.dumps(package, indent=2) + "\n")
        print(
            f"prewarming {store_dir} with {len(dependencies)} dependencies and "
            f"{len(dev_dependencies)} devDependencies from {tasks_dir}"
        )
        if home_dir is not None:
            print(f"pnpm metadata cache home: {home_dir} (XDG_CACHE_HOME={env['XDG_CACHE_HOME']})")
        subprocess.run(
            [
                "pnpm",
                "install",
                "--ignore-scripts",
                "--store-dir",
                str(store_dir),
                "--dir",
                str(seed),
            ],
            check=True,
            env=env,
        )
    finally:
        # Only the content-addressable store and metadata cache must survive.
        import shutil

        shutil.rmtree(seed, ignore_errors=True)
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
