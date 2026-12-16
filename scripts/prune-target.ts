#!/usr/bin/env bun

import { lstat, readdir, rm } from "node:fs/promises";
import { join, resolve } from "node:path";

const root = resolve(import.meta.dir, "..");
const targetDir = resolve(root, process.env.CARGO_TARGET_DIR || "target");

type Options = {
  maxAgeMs: number;
  dryRun: boolean;
  profiles: string[];
};

function parseArgs(argv: string[]): Options {
  let maxAgeMs = 7 * 24 * 60 * 60 * 1000;
  let dryRun = false;
  const profiles: string[] = [];

  for (let i = 0; i < argv.length; i += 1) {
    const arg = argv[i];
    if (arg === "--dry-run" || arg === "-n") {
      dryRun = true;
    } else if (arg === "--days") {
      const value = Number(argv[++i]);
      if (!Number.isFinite(value) || value < 0) {
        throw new Error("--days requires a non-negative number");
      }
      maxAgeMs = value * 24 * 60 * 60 * 1000;
    } else if (arg === "--minutes") {
      const value = Number(argv[++i]);
      if (!Number.isFinite(value) || value < 0) {
        throw new Error("--minutes requires a non-negative number");
      }
      maxAgeMs = value * 60 * 1000;
    } else if (arg === "--profile") {
      const value = argv[++i];
      if (!value) throw new Error("--profile requires a profile name");
      profiles.push(value);
    } else if (arg === "--help" || arg === "-h") {
      console.log(
        [
          "Usage: bun ./scripts/prune-target.ts [options]",
          "",
          "Prune stale Cargo build/incremental hash directories without deleting active binaries or bundles.",
          "",
          "Options:",
          "  --days <N>       Remove artifact dirs untouched for N days (default: 7)",
          "  --minutes <N>    Remove artifact dirs untouched for N minutes",
          "  --profile <name> Restrict to one profile dir (repeatable, e.g. debug)",
          "  -n, --dry-run    Report what would be removed without deleting",
        ].join("\n"),
      );
      process.exit(0);
    } else {
      throw new Error(`Unknown argument: ${arg}`);
    }
  }

  return { maxAgeMs, dryRun, profiles };
}

async function pathStats(
  entryPath: string,
): Promise<{ bytes: number; newestMtimeMs: number }> {
  let bytes = 0;
  let newestMtimeMs = 0;
  const seenInodes = new Set<string>();

  async function walk(current: string): Promise<void> {
    let st;
    try {
      st = await lstat(current);
    } catch {
      return;
    }
    if (st.mtimeMs > newestMtimeMs) newestMtimeMs = st.mtimeMs;
    if (st.isDirectory()) {
      let entries;
      try {
        entries = await readdir(current, { withFileTypes: true });
      } catch {
        return;
      }
      for (const entry of entries) {
        await walk(join(current, entry.name));
      }
      return;
    }
    const inodeKey = `${st.dev}:${st.ino}`;
    if (!seenInodes.has(inodeKey)) {
      seenInodes.add(inodeKey);
      bytes += st.size;
    }
  }

  await walk(entryPath);
  return { bytes, newestMtimeMs };
}

async function buildUnitLastUsedMs(unitDir: string): Promise<number> {
  const invoked = join(unitDir, "fingerprint", "invoked.timestamp");
  try {
    const st = await lstat(invoked);
    return st.mtimeMs;
  } catch {
    const { newestMtimeMs } = await pathStats(unitDir);
    return newestMtimeMs;
  }
}

function formatBytes(bytes: number): string {
  const units = ["B", "KB", "MB", "GB", "TB"];
  let value = bytes;
  let idx = 0;
  while (value >= 1024 && idx < units.length - 1) {
    value /= 1024;
    idx += 1;
  }
  return `${value.toFixed(idx >= 2 ? 2 : 0)} ${units[idx]}`;
}

async function findProfileDirs(filter: string[]): Promise<string[]> {
  let entries;
  try {
    entries = await readdir(targetDir, { withFileTypes: true });
  } catch {
    return [];
  }
  const result: string[] = [];
  for (const entry of entries) {
    if (!entry.isDirectory()) continue;
    if (filter.length > 0 && !filter.includes(entry.name)) continue;
    const candidate = join(targetDir, entry.name);
    const subEntries = await readdir(candidate).catch((): string[] => []);
    if (
      subEntries.includes("build") ||
      subEntries.includes("incremental") ||
      subEntries.includes("deps")
    ) {
      result.push(candidate);
    }
  }
  return result;
}

async function pruneProfile(
  profileDir: string,
  cutoffMs: number,
  dryRun: boolean,
): Promise<{ removedDirs: number; removedFiles: number; freedBytes: number }> {
  let removedDirs = 0;
  let removedFiles = 0;
  let freedBytes = 0;

  // 1. Cargo new build-dir layout: target/<profile>/build/<pkg>/<hash>
  const buildDir = join(profileDir, "build");
  const pkgEntries = await readdir(buildDir, { withFileTypes: true }).catch(
    () => [],
  );
  for (const pkg of pkgEntries) {
    if (!pkg.isDirectory()) continue;
    const pkgPath = join(buildDir, pkg.name);
    const unitEntries = await readdir(pkgPath, { withFileTypes: true }).catch(
      () => [],
    );
    let keptUnits = 0;
    for (const unit of unitEntries) {
      if (!unit.isDirectory()) {
        keptUnits += 1;
        continue;
      }
      const unitPath = join(pkgPath, unit.name);
      const lastUsedMs = await buildUnitLastUsedMs(unitPath);
      if (lastUsedMs > 0 && lastUsedMs < cutoffMs) {
        const { bytes } = await pathStats(unitPath);
        freedBytes += bytes;
        removedDirs += 1;
        if (!dryRun) {
          await rm(unitPath, { recursive: true, force: true });
        }
      } else {
        keptUnits += 1;
      }
    }
    if (keptUnits === 0 && unitEntries.length > 0 && !dryRun) {
      await rm(pkgPath, { recursive: true, force: true }).catch(() => {});
    }
  }

  // 2. Incremental cache: target/<profile>/incremental/<crate>-<hash>
  const incrementalDir = join(profileDir, "incremental");
  const incEntries = await readdir(incrementalDir, {
    withFileTypes: true,
  }).catch(() => []);
  for (const inc of incEntries) {
    if (!inc.isDirectory()) continue;
    const incPath = join(incrementalDir, inc.name);
    const { bytes, newestMtimeMs } = await pathStats(incPath);
    if (newestMtimeMs > 0 && newestMtimeMs < cutoffMs) {
      freedBytes += bytes;
      removedDirs += 1;
      if (!dryRun) {
        await rm(incPath, { recursive: true, force: true });
      }
    }
  }

  // 3. Classic Cargo layout fallback: target/<profile>/deps/*
  const depsDir = join(profileDir, "deps");
  const depEntries = await readdir(depsDir, { withFileTypes: true }).catch(
    () => [],
  );
  for (const dep of depEntries) {
    const depPath = join(depsDir, dep.name);
    const { bytes, newestMtimeMs } = await pathStats(depPath);
    if (newestMtimeMs > 0 && newestMtimeMs < cutoffMs) {
      freedBytes += bytes;
      if (dep.isDirectory()) removedDirs += 1;
      else removedFiles += 1;
      if (!dryRun) {
        await rm(depPath, { recursive: true, force: true });
      }
    }
  }

  return { removedDirs, removedFiles, freedBytes };
}

const options = parseArgs(process.argv.slice(2));
const cutoffMs = Date.now() - options.maxAgeMs;
const profileDirs = await findProfileDirs(options.profiles);

if (profileDirs.length === 0) {
  console.log(`[prune-target] No matching profile directories in ${targetDir}.`);
  process.exit(0);
}

let totalDirs = 0;
let totalFiles = 0;
let totalBytes = 0;

for (const profileDir of profileDirs) {
  const result = await pruneProfile(profileDir, cutoffMs, options.dryRun);
  totalDirs += result.removedDirs;
  totalFiles += result.removedFiles;
  totalBytes += result.freedBytes;
}

const verb = options.dryRun ? "Would reclaim" : "Reclaimed";
console.log(
  `[prune-target] ${verb} ${formatBytes(totalBytes)} (${totalDirs} dirs, ${totalFiles} files) from ${targetDir}.`,
);
