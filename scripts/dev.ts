#!/usr/bin/env bun

import { $ } from "bun";
import { watch, type FSWatcher } from "node:fs";
import { join, resolve } from "node:path";

const root = resolve(import.meta.dir, "..");
if (process.platform !== "darwin") {
  throw new Error("Raku development requires macOS.");
}

const appName = "Raku Debug";
const targetDir = resolve(root, process.env.CARGO_TARGET_DIR || "target");
const appPath = join(targetDir, "debug/Raku Debug.app");
const daemonPath = join(targetDir, "debug/raku-debug-daemon");
const watchedDirectories = [
  "src",
  "crates",
  "assets",
  "resources",
  "locales",
  "scripts",
];
const watchedFiles = ["Cargo.toml", "Cargo.lock"];
const rebuildDebounceMs = 1_000;
type BuildTarget = "app" | "daemon";

$.cwd(root);

let app: ReturnType<typeof Bun.spawn> | undefined;
let stopping = false;
let building = false;
let queuedBuild: BuildTarget | undefined;
let debouncedBuild: BuildTarget | undefined;
let appChangeRevision = 0;
let daemonChangeRevision = 0;
let rebuildTimer: ReturnType<typeof setTimeout> | undefined;
const watchers: FSWatcher[] = [];

async function build(target: BuildTarget): Promise<boolean> {
  if (target === "daemon") {
    return buildDaemon();
  }

  console.log("[raku-dev] Building app bundle...");
  // Build every binary in one workspace-unified Cargo invocation so shared
  // crates (raku-protocol, objc2-foundation, serde, zerocopy, etc.) resolve one
  // feature set instead of compiling and caching twice.
  const cargoResult =
    await $`cargo build --bin raku --bin raku-cli --bin raku-simulator-service --bin raku-debug-daemon --features raku-daemon/dev-binary`.nothrow();
  if (cargoResult.exitCode !== 0) {
    console.error("[raku-dev] Build failed; keeping the current app open.");
    return false;
  }
  const bundleResult = await $`${join(root, "scripts/bundle.sh")} debug`
    .env({ ...process.env, RAKU_SKIP_CARGO_BUILD: "1" })
    .nothrow();
  if (bundleResult.exitCode !== 0) {
    console.error("[raku-dev] Bundle failed; keeping the current app open.");
    return false;
  }
  return true;
}

async function buildDaemon(): Promise<boolean> {
  console.log("[raku-dev] Building daemon...");
  // Omit `--package raku-daemon` so Cargo unifies features across all workspace
  // default-members while only compiling the `raku-debug-daemon` binary.
  const result =
    await $`cargo build --bin raku-debug-daemon --features raku-daemon/dev-binary`.nothrow();
  if (result.exitCode !== 0) {
    console.error(
      "[raku-dev] Daemon build failed; keeping the current daemon running.",
    );
    return false;
  }
  return true;
}

async function stopApp(): Promise<void> {
  const waiter = app;
  app = undefined;
  await $`pkill -TERM -x ${appName}`.quiet().nothrow();
  if (waiter?.exitCode === null) {
    await waiter.exited;
  }
}

function launchApp(): ReturnType<typeof Bun.spawn> {
  console.log(`[raku-dev] Launching ${appPath}`);
  const launchedApp = Bun.spawn(["open", "-n", "-W", appPath], {
    cwd: root,
    env: { ...process.env, RAKU_DAEMON_PATH: daemonPath },
    stdout: "inherit",
    stderr: "inherit",
  });
  void launchedApp.exited.then((exitCode) => {
    if (stopping || app !== launchedApp) return;
    app = undefined;
    stopping = true;
    closeWatchers();
    clearRebuildTimer();
    console.log("[raku-dev] App exited; stopping the watcher.");
    process.exitCode = exitCode;
  });
  return launchedApp;
}

function clearRebuildTimer(): void {
  if (rebuildTimer === undefined) return;
  clearTimeout(rebuildTimer);
  rebuildTimer = undefined;
}

function closeWatchers(): void {
  for (const watcher of watchers.splice(0)) watcher.close();
}

function reportWatcherError(error: Error): void {
  console.error("[raku-dev] File watcher failed:", error);
  process.exitCode = 1;
  void cleanup();
}

function mergedTarget(
  current: BuildTarget | undefined,
  next: BuildTarget,
): BuildTarget {
  return current === "app" || next === "app" ? "app" : "daemon";
}

function targetForChange(
  directory: string,
  filename: string | Buffer | null,
): BuildTarget {
  if (directory !== "crates" || filename === null) return "app";
  const relativePath = filename.toString();
  if (
    relativePath.startsWith("raku-daemon/") ||
    relativePath.startsWith("raku-core/")
  ) {
    return "daemon";
  }
  return "app";
}

function scheduleBuild(target: BuildTarget): void {
  if (stopping) return;
  daemonChangeRevision += 1;
  if (target === "app") appChangeRevision += 1;
  debouncedBuild = mergedTarget(debouncedBuild, target);
  clearRebuildTimer();
  rebuildTimer = setTimeout(() => {
    rebuildTimer = undefined;
    if (debouncedBuild !== undefined) {
      queuedBuild = mergedTarget(queuedBuild, debouncedBuild);
      debouncedBuild = undefined;
    }
    void drainBuildQueue();
  }, rebuildDebounceMs);
}

function startWatchers(): void {
  for (const directory of watchedDirectories) {
    const watcher = watch(
      join(root, directory),
      { recursive: true },
      (_eventType, filename) =>
        scheduleBuild(targetForChange(directory, filename)),
    );
    watcher.on("error", reportWatcherError);
    watchers.push(watcher);
  }

  const rootWatcher = watch(root, (_eventType, filename) => {
    if (filename && watchedFiles.includes(filename.toString()))
      scheduleBuild("app");
  });
  rootWatcher.on("error", reportWatcherError);
  watchers.push(rootWatcher);
}

async function drainBuildQueue(): Promise<void> {
  if (building || stopping) return;
  building = true;
  try {
    while (queuedBuild !== undefined && !stopping) {
      const target = queuedBuild;
      queuedBuild = undefined;
      const buildAppRevision = appChangeRevision;
      const buildDaemonRevision = daemonChangeRevision;
      if (!(await build(target)) || stopping) continue;

      if (target === "daemon") {
        if (daemonChangeRevision === buildDaemonRevision) {
          console.log(
            "[raku-dev] Daemon rebuilt; Raku will swap the process without relaunching.",
          );
        }
        continue;
      }

      // App changes make a bundle compiled from an older revision stale. A
      // daemon-only edit does not: launch the app, then let its supervisor pick
      // up the independently rebuilt daemon.
      if (appChangeRevision !== buildAppRevision) {
        console.log(
          "[raku-dev] More changes arrived during the build; waiting to rebuild.",
        );
        continue;
      }

      await stopApp();
      if (!stopping) app = launchApp();
    }
  } finally {
    building = false;
    if (queuedBuild !== undefined && !stopping) void drainBuildQueue();
  }
}

async function cleanup(): Promise<void> {
  if (stopping) return;
  stopping = true;
  console.log("[raku-dev] Stopping watcher and app...");
  closeWatchers();
  clearRebuildTimer();
  await stopApp();
}

process.on("SIGINT", () => void cleanup());
process.on("SIGTERM", () => void cleanup());

startWatchers();
building = true;
const initialAppRevision = appChangeRevision;
const initialBuildSucceeded = await build("app");
building = false;
if (!initialBuildSucceeded) {
  closeWatchers();
  process.exit(1);
}

if (appChangeRevision === initialAppRevision) {
  await stopApp();
  if (!stopping) app = launchApp();
} else {
  console.log(
    "[raku-dev] Changes arrived during the initial build; waiting to rebuild.",
  );
  if (queuedBuild !== undefined) void drainBuildQueue();
}

console.log(
  "[raku-dev] Watching for source changes. Daemon-only edits hot-reload without relaunching Raku.",
);
