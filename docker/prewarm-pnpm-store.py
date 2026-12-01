#!/usr/bin/env python3
"""Pre-warm a pnpm store from the exact arena task pins.

Workers run with `--network none`; the backend image must contain every
package the tasks pin so the worker's
`pnpm install --offline --frozen-lockfile --store-dir /work/.pnpm-store`
can resolve from the shared store.

Usage: prewarm-pnpm-store.py <arena/tasks dir> <store dir>
"""

from __future__ import annotations

import json
import pathlib
import subprocess
import sys
import tempfile
import tomllib


def main() -> int:
    if len(sys.argv) != 3:
        print(__doc__, file=sys.stderr)
        return 2
    tasks_dir = pathlib.Path(sys.argv[1])
    store_dir = pathlib.Path(sys.argv[2])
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
        )
    finally:
        # Only the content-addressable store must survive.
        import shutil

        shutil.rmtree(seed, ignore_errors=True)
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
