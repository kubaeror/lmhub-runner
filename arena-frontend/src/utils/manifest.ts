import type { ManifestEntry } from "@/api/types";

export interface ManifestFileNode {
  type: "file";
  name: string;
  path: string;
  entry: ManifestEntry;
}

export interface ManifestDirNode {
  type: "dir";
  name: string;
  path: string;
  children: ManifestNode[];
}

export type ManifestNode = ManifestFileNode | ManifestDirNode;

interface MutableDir {
  dirs: Map<string, MutableDir>;
  files: ManifestFileNode[];
}

function emptyDir(): MutableDir {
  return { dirs: new Map(), files: [] };
}

function convert(dir: MutableDir, prefix: string): ManifestNode[] {
  const directories: ManifestNode[] = [];
  for (const name of [...dir.dirs.keys()].sort((a, b) => a.localeCompare(b))) {
    const path = prefix ? `${prefix}/${name}` : name;
    const child = dir.dirs.get(name);
    if (!child) {
      continue;
    }
    directories.push({
      type: "dir",
      name,
      path,
      children: convert(child, path),
    });
  }
  const files: ManifestNode[] = [...dir.files].sort((a, b) =>
    a.name.localeCompare(b.name),
  );
  return [...directories, ...files];
}

/** Convert the flat manifest into a stable, sorted directory tree. */
export function buildManifestTree(entries: ManifestEntry[]): ManifestNode[] {
  const root = emptyDir();
  for (const entry of entries) {
    const segments = entry.path.split("/").filter(Boolean);
    if (segments.length === 0) {
      continue;
    }
    const fileName = segments[segments.length - 1];
    let current = root;
    for (let index = 0; index < segments.length - 1; index += 1) {
      const segment = segments[index];
      let next = current.dirs.get(segment);
      if (!next) {
        next = emptyDir();
        current.dirs.set(segment, next);
      }
      current = next;
    }
    current.files.push({
      type: "file",
      name: fileName,
      path: entry.path,
      entry,
    });
  }
  return convert(root, "");
}

export function countFiles(nodes: ManifestNode[]): number {
  let total = 0;
  for (const node of nodes) {
    total += node.type === "file" ? 1 : countFiles(node.children);
  }
  return total;
}
