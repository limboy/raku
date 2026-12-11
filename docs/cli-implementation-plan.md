# Raku CLI Implementation Plan

Implementation plan for a native `raku` CLI (`crates/raku-cli`) built on top of
`raku-client`, `raku-protocol`, and a shared `raku-daemon`.

---

## 1. Summary & Scope

Raku already separates its backend from GPUI: `raku-core` runs provider drivers
behind `raku-daemon`'s versioned WebSocket protocol (`crates/raku-protocol`),
which already supports up to 64 concurrent subscribers, `AttachSession`,
`ReplayCursor`, and `TaskStateChanged` broadcasts (`crates/raku-core/src/server.rs`).

The CLI is a **thin control-plane, launcher, and headless runner**—not a TUI.

### Goals

- **Terminal-to-Desktop handoff**: `raku open [path|session-id]` (and `raku .`)
  to focus Raku Desktop on a project or session.
- **Cross-provider inspection & export**: list, search, show, delete, and export
  unified Raku tasks across Claude Code, Codex CLI, and Pi, plus inspect plan
  usage and provider health—all scriptable with `--json`.
- **Single-daemon concurrency**: Desktop and CLI attach to the same local
  `raku-daemon` process so live sessions stay synchronized and SQLite never sees
  split-brain writers.
- **Headless execution**: `raku run` and live session control (`attach`,
  `steer`, `cancel`) reusing Raku's providers, worktrees, settings, and task
  history.

### Non-Goals

- **No interactive TUI**: Raku wraps `claude`, `codex`, and `pi`; duplicating
  their terminal UIs adds high maintenance cost with no differentiation.
- **No direct SQLite access from the CLI**: all reads and writes go through
  `raku-daemon` so in-memory `Hub` state, `TaskStateChanged` revisions, and
  SQLite remain consistent.
- **No prompt execution via `raku://` URLs**: custom URL schemes can be invoked
  by any browser tab and must stay strictly navigation/focus-only.

### Phased Overview

| Phase | Deliverable | Key Risk / Dependency | Size |
|---|---|---|---|
| 0 | Shared daemon discovery (`service.json` + `daemon.lock`) & idle-exit lifecycle | Preserving `⌘Q` clean shutdown, `raku-debug-daemon` hot-swap, and `StageRestore` | M |
| 1 | `crates/raku-cli` scaffold + read-only/admin commands + shared `session_export` | Moving `src/session_export.rs` into `raku-client` | S |
| 2 | Desktop launcher (`raku open` / `raku .`) & `raku://open` navigation | Safe URL validation; cross-platform activation | S |
| 3 | App bundle packaging, codesigning, and "Install CLI" symlink flow | Keeping CLI/daemon/Desktop versions aligned across Sparkle updates | S |
| 4 | Headless `raku run` + live session control (`attach`, `steer`, `cancel`) | Resolving client-side transcript persistence (`SaveTaskState` single-writer) | L |
| 5 *(optional)* | Daemon-owned routines (`raku routine list/run`) | Moving scheduler from `src/app/routines.rs` into `raku-core` | M |

---

## 2. Current Architectural Gaps

Four concrete seams in the current codebase must be addressed rather than worked
around:

1. **Private child daemon with no discovery**
   ([crates/raku-client/src/process.rs](../crates/raku-client/src/process.rs),
   [crates/raku-daemon/src/main.rs](../crates/raku-daemon/src/main.rs)):
   Desktop spawns `raku-daemon` with `--bind 127.0.0.1:0`, an ephemeral random
   `RAKU_DAEMON_TOKEN`, and `--parent-pid <desktop_pid>`. No external client can
   discover or attach to it, and spawning a second daemon against the same
   `raku.db` risks SQLite contention and diverged in-memory `PersistedState`.
2. **Client-owned transcript assembly**
   ([src/app/runtime.rs](../src/app/runtime.rs),
   [crates/raku-core/src/daemon.rs](../crates/raku-core/src/daemon.rs)):
   `raku-daemon` streams `WireDriverEvent`s and persists checkpoints, blobs, and
   `SaveTaskState` pushes, but **the Desktop client** currently projects
   `DriverEvent`s into `AgentSession` messages/transcript blocks and pushes them
   back via `SaveTaskState`. A headless `raku run` cannot just send
   `Command::Start` + `Command::Prompt` and expect the session to persist unless
   a shared reducer (or daemon-owned turn persistence) handles it without racing
   Desktop.
3. **Settings split between `app.json` and `DaemonSettings`**
   ([crates/raku-client/src/persistence.rs](../crates/raku-client/src/persistence.rs),
   [crates/raku-protocol/src/settings.rs](../crates/raku-protocol/src/settings.rs)):
   Provider overrides and system prompts live in daemon-owned `settings.json`
   (`DaemonSettings`), while default provider, remembered model traits, and
   `subagents: Vec<SubagentDefinition>` live in Desktop's `app.json`.
4. **Desktop-only helpers & scheduler**:
   - [src/session_export.rs](../src/session_export.rs) has zero GPUI
     dependencies but lives in the desktop crate.
   - [src/app/routines.rs](../src/app/routines.rs) owns the 15-second routine
     scheduler, so routines stop when Desktop closes.

---

## 3. Target Architecture

### 3.1 Crate & Binary Layout

Add a new workspace member `crates/raku-cli` to root [Cargo.toml](../Cargo.toml):

```text
crates/raku-protocol   (wire types, models, protocol version)
       ▲
       │
crates/raku-client     (DaemonClient, ServiceDiscovery, DaemonSupervisor, session_export, AppSettings)
  ▲         ▲
  │         │
raku (GPUI) crates/raku-cli   (bin: `raku-cli`, symlinked/installed as `raku`; never depends on raku-core or gpui)

crates/raku-daemon     (bin: `raku-daemon` / `raku-debug-daemon` over crates/raku-core)
```

Keep `raku-cli` lightweight (use `clap` with `derive` or hand-rolled subcommand
dispatch matching `raku-daemon`; avoid pulling `tokio` full features or `gpui`).
`raku-client` is already synchronous/thread-based with `tungstenite` +
`crossbeam-channel`, so `raku-cli` needs no async runtime.

### 3.2 Shared Single-Daemon Lifecycle (`service.json` + `daemon.lock`)

Adopt OpenCode's `service.json` discovery pattern, adapted so **macOS `⌘Q` does
not leak idle daemons and provider subprocesses** when no CLI is active.

#### File Paths (Preserving Debug/Release Isolation)

| Build | Data dir | Lock file | Registration file |
|---|---|---|---|
| Release | `~/.raku/` | `~/.raku/daemon.lock` | `~/.raku/service.json` |
| Debug | `<repo>/temp/` | `<repo>/temp/daemon.lock` | `<repo>/temp/service.json` |
| Override (tests / CI) | `$RAKU_DATA_DIR` | `$RAKU_DATA_DIR/daemon.lock` | `$RAKU_DATA_DIR/service.json` |

#### Registration Schema (`service.json`, mode `0600` on Unix / owner-only ACL on Windows)

```json
{
  "address": "127.0.0.1:54321",
  "token": "<64-hex-or-base64url-secret>",
  "pid": 12345,
  "protocolVersion": 25,
  "daemonVersion": "3.2.12",
  "mode": "on_demand",
  "executable": "/Applications/Raku.app/Contents/MacOS/raku-daemon",
  "startedAt": 1765400000
}
```

- Written atomically (`service.json.tmp` created with `0600` before writing
  bytes, then `rename` into place) **only after** `raku-daemon` acquires an
  exclusive flock on `daemon.lock` and binds its loopback listener.
- Removed on clean daemon shutdown (only if the file still carries this daemon's
  `pid` + `token`).
- Never log `token` in `daemon-connection.log` or CLI verbose output.

#### Daemon Modes (`raku-daemon`)

Replace `--parent-pid`-only ownership with three explicit modes:

1. **`--on-demand` (default for Desktop & shared CLI startup)**:
   - Acquires `daemon.lock`, binds `127.0.0.1:0`, writes `service.json`.
   - Tracks `active_subscribers` (connected WebSockets) and `active_runtimes`
     (live provider turns).
   - Once at least one client has connected, if `active_subscribers == 0` **and**
     `active_runtimes == 0` continuously for a grace window (e.g. `3s`), exits
     cleanly and removes `service.json`.
   - Result: quitting Raku Desktop (`⌘Q`) cleanly terminates `raku-daemon` 3s
     later when no CLI is connected; if `raku run` is mid-turn when Desktop
     quits, the daemon stays alive until `raku run` finishes and disconnects.
2. **`--service` (opt-in persistent background daemon via `raku daemon start`)**:
   - Same `daemon.lock` + `service.json`, detached from caller terminal, does
     **not** exit when idle.
   - Stopped explicitly via `raku daemon stop` or replaced on version upgrade.
3. **`--private` (legacy/isolated fallback for `--standalone` or tests)**:
   - Does not touch `daemon.lock` or `service.json`; keeps `--parent-pid`
     monitoring.

#### Client Resolution Policy (`raku-client::service`)

Mirror OpenCode's `discover` / `ensure` split:

- **`discover()`** (read-only, never spawns):
  1. Read `service.json`.
  2. Perform a fast `Hello` handshake (timeout `1.5s`) to verify liveness,
     authentication, and `protocol_version`.
  3. Return `Discovered::Ready(endpoint)` | `Discovered::VersionMismatch(info)` |
     `Discovered::Missing` (including stale PID / dead socket).
- **`ensure(policy)`** (idempotent attach-or-start):
  1. Call `discover()`.
  2. If `Ready`: connect and return.
  3. If `VersionMismatch`:
     - Desktop (`mismatch: ReplaceIfIdleOrForce`): if `protocol_version` differs
       or binary changed (`raku-debug-daemon` hot-swap / Sparkle update), send
       authenticated `ClientMessage::Shutdown`, wait up to `3s` for `daemon.lock`
       release, then spawn the current binary.
     - CLI (`mismatch: WarnOrError`): error with actionable message if
       `protocol_version != PROTOCOL_VERSION` (wire-incompatible); warn on minor
       `daemon_version` skew with matching `PROTOCOL_VERSION` and continue.
  4. If `Missing`: spawn `raku-daemon --on-demand` (or `--service` for
     `raku daemon start`), then poll `service.json` + `Hello` until ready (up to
     `15s`). Because `daemon.lock` serializes daemon startup, two simultaneous
     clients racing will elect one winner and the loser exits cleanly while both
     clients attach to the winner.
- **One-shot CLI commands** (`tasks`, `usage`, `providers`, `run`):
  - Default `autostart: false` for `--service` persistence: attach to any running
    daemon (Desktop or `--service`), or spawn an `--on-demand` daemon that exits
    automatically `3s` after the CLI command disconnects. Zero lingering
    daemons from scripts/CI.

#### Preserving `raku-debug-daemon` Hot-Swap & `StageRestore`

- **Dev hot-swap (`bun run dev`)**: `DaemonSupervisor` continues watching
  `ExecutableStamp` on `raku-debug-daemon`. When the binary changes, it sends
  `ClientMessage::Shutdown` (authenticated) and calls `ensure()` to launch the
  rebuilt daemon. Connected CLI clients see `ServerMessage::ShuttingDown` and
  can reconnect cleanly.
- **Backup restore (`StageRestore`)**: In `src/lib.rs`, `apply_staged()` runs
  before connecting to the daemon. If a persistent `--service` daemon is still
  running when a staged restore is pending, `apply_staged()` must stop the
  registered daemon first (`service::stop()`) before replacing `raku.db`, then
  restart cleanly.

---

## 4. Command Surface

Conventions across all commands:
- `--json` outputs machine-readable JSON to `stdout` (NDJSON for streaming
  commands like `run` and `attach`).
- Diagnostics, progress, and warnings go strictly to `stderr`.
- Standard exit codes: `0` success, `1` runtime/RPC error, `2` usage/arg error,
  `3` daemon/protocol mismatch, `130` interrupted (`SIGINT`).
- Global flags: `--json`, `--data-dir <PATH>`, `--daemon <ADDR>` (connect to
  explicit daemon; reads `RAKU_DAEMON_TOKEN` from env, never as a CLI flag so
  `ps` cannot leak it).

### 4.1 Launcher (Phase 2)

```sh
raku .                                   # shorthand for `raku open .`
raku open [PATH | SESSION_ID]            # focus Raku Desktop on project or session
```

### 4.2 Daemon Management (Phase 1)

```sh
raku daemon status                       # running/stopped, pid, address, mode, versions, active runtimes
raku daemon start                        # ensure persistent `--service` daemon is running
raku daemon stop [--force]               # graceful stop (refuses without --force if turns active)
raku daemon restart                      # stop + start `--service`
```

### 4.3 Tasks, Projects, Providers & Usage (Phase 1)

```sh
raku projects list [--json]
raku tasks list [--project <NAME|PATH|ID>] [--provider claude|codex|pi] [--limit N] [--json]
raku tasks show <SESSION_ID_OR_PREFIX> [--json]
raku tasks search <QUERY> [--limit N] [--json]
raku tasks export <SESSION_ID_OR_PREFIX> [--scope all|conversation] [-o <FILE>]
raku tasks delete <SESSION_ID_OR_PREFIX> [--yes]
raku providers [--discover-models] [--json]
raku usage [--provider claude|codex|pi] [--json]
```

Notes:
- `<SESSION_ID_OR_PREFIX>` accepts full UUID or unambiguous UUID prefix (like
  git short SHAs), resolving via `LoadTaskState` and failing cleanly on
  ambiguity.
- `tasks export` defaults to writing Markdown to `stdout` (pipe-friendly) or to
  `-o <FILE>` (`-o -` explicit stdout). Uses the shared `session_export` module
  moved from `src/session_export.rs`.

### 4.4 Headless Execution & Live Control (Phase 4)

```sh
raku run [PROMPT...]                     # reads prompt from args or stdin when piped
  --cwd <PATH>                           # default: current working directory
  --provider claude|codex|pi             # default: app.json default_provider
  --model <ID>                           # optional model override
  --reasoning <LEVEL>                    # optional reasoning effort
  --agent <SUBAGENT_NAME>                # resolve SubagentDefinition preset
  --mode ask|auto|full|readonly          # default: readonly (safe fail-closed default) or auto
  --plan                                 # enable plan mode
  --session <SESSION_ID>                 # continue existing Raku session
  --worktree                             # create isolated git worktree via daemon Workspace op
  --title <TEXT>                         # initial session title
  --no-save                              # do not persist into Raku task history
  --json                                 # emit NDJSON SequencedEvent / turn summary stream

raku tasks attach <SESSION_ID> [--json]  # tail live events from an active daemon session
raku tasks steer <SESSION_ID> <PROMPT>   # send Command::Steer to active session
raku tasks cancel <SESSION_ID>           # send Command::Cancel to active session
```

### 4.5 Shell Completions (Phase 1)

```sh
raku completions zsh|bash|fish
```

---

## 5. Phased Implementation Plan

### Phase 0: Shared Daemon Discovery & Lifecycle

**Files to change:**
- [crates/raku-protocol/src/protocol.rs](../crates/raku-protocol/src/protocol.rs)
  - Add `ServiceRegistration` struct (`address`, `token`, `pid`,
    `protocol_version`, `daemon_version`, `mode`, `executable`, `started_at`).
  - Add `Command::DaemonStatus` + `ResponsePayload::DaemonStatus { pid, mode,
    daemon_version, protocol_version, subscriber_count, active_sessions }` (bump
    `PROTOCOL_VERSION` 25 → 26).
- [crates/raku-core/src/server.rs](../crates/raku-core/src/server.rs)
  - Extend `ServerOptions` with `idle_exit: Option<Duration>` and
    `allow_shutdown: bool`.
  - Expose `Hub::subscriber_count()` and `Hub::active_runtime_count()`.
  - Trigger graceful shutdown when `idle_exit` is set, at least one client has
    previously connected, and both counts remain `0` for the grace window.
  - Ensure `ClientMessage::Shutdown` wakes the accept loop and broadcasts
    `ServerMessage::ShuttingDown` to all subscribers before closing.
- [crates/raku-daemon/src/main.rs](../crates/raku-daemon/src/main.rs)
  - Add CLI flags: `--on-demand` (default idle grace `3s`), `--service`,
    `--private`, `--data-dir <PATH>`.
  - Add `daemon.lock` (OS advisory file lock via `fs2` or `std::fs::File::try_lock`
    — Rust 1.89+ stabilizes `File::try_lock` / `File::lock`; Raku requires Rust
    1.96+ so use `std::fs::File::try_lock()` with zero extra crates).
  - Write `service.json` atomically with `0600` permissions (Unix
    `OpenOptionsExt::mode(0o600)`) after bind; clean up on Drop/shutdown if
    still owned by this PID+token.
  - Keep `RAKU_DAEMON_TOKEN` removal before spawning any child process; in
    `--on-demand` / `--service` mode, generate token inside the daemon when
    `RAKU_DAEMON_TOKEN` is unset (so the secret never even passes through parent
    process env!).
- [crates/raku-client/src/service.rs](../crates/raku-client/src/service.rs) *(new)*
  - Implement `service_paths(data_dir_override)`, `discover()`, `ensure()`,
    `stop()`, and `read_registration()`.
  - Enforce `0600` / owner check on Unix before trusting `service.json`.
- [crates/raku-client/src/process.rs](../crates/raku-client/src/process.rs) &
  [src/daemon.rs](../src/daemon.rs)
  - Update `DaemonSupervisor` to attach/ensure the shared `--on-demand` daemon
    via `raku-client::service::ensure` instead of always owning a private
    `Child`.
  - Retain `ExecutableStamp` watching for `raku-debug-daemon` hot-swap: when
    the binary changes, call `service::stop()` and re-`ensure()`.
  - On Desktop exit (`Drop`), disconnect the WebSocket cleanly without sending
    `ClientMessage::Shutdown` (letting the daemon's idle-exit timer reap it if
    no other client or active turn remains).
- [src/lib.rs](../src/lib.rs)
  - Before `raku_client::restore::apply_staged()`, call `service::stop()` if a
    staged restore directory exists so SQLite files are never swapped underneath
    a live `--service` daemon.

**Verification gate for Phase 0:**
- Launch Raku Debug → verify `temp/service.json` created with mode `0600`.
- Connect a second `DaemonClient` from a test binary using `service::discover()`
  → both receive `TaskStateChanged` broadcasts.
- Quit Raku Debug while idle → `raku-debug-daemon` exits within ~3s and removes
  `temp/service.json`.
- Quit Raku Debug while a second client holds an open connection → daemon stays
  alive until the second client disconnects, then exits.
- Edit a file in `crates/raku-core` during `bun run dev` → `DaemonSupervisor`
  replaces `raku-debug-daemon` seamlessly without relaunching `Raku Debug.app`.

---

### Phase 1: `crates/raku-cli` Scaffold, Read-Only Commands & Export

**Files to change:**
- Move [src/session_export.rs](../src/session_export.rs) →
  `crates/raku-client/src/session_export.rs` and re-export from `raku-client`
  (update imports in `src/`). Zero behavior change to Desktop export.
- Create `crates/raku-cli/`:
  - `Cargo.toml` (depends on `raku-client`, `raku-protocol`, `anyhow`, `clap`,
    `serde`, `serde_json`, `uuid`, `chrono`).
  - `src/main.rs`: top-level CLI parsing, `SIGPIPE` clean handling, exit-code
    mapping.
  - `src/connect.rs`: resolves `--daemon` / `service::ensure` / `service::discover`,
    locates `raku-daemon` binary (sibling of `current_exe()`, `Raku.app/Contents/MacOS/raku-daemon`,
    `target/debug/raku-debug-daemon` in debug, or `$RAKU_DAEMON_PATH`).
  - `src/commands/daemon.rs`: `status`, `start`, `stop`, `restart`.
  - `src/commands/tasks.rs`: `list`, `show`, `search`, `export`, `delete`.
  - `src/commands/projects.rs`: `list`.
  - `src/commands/providers.rs`: `providers` (`Command::ProbeProvider` across
    configured providers).
  - `src/commands/usage.rs`: `usage` (`Command::FetchPlanUsage`).
  - `src/output.rs`: table formatter (TTY-aware, no ANSI when piped or
    `NO_COLOR` set) + `--json` emitter.

**Verification gate for Phase 1:**
- `raku tasks list`, `raku tasks search <q>`, `raku tasks export <id>`,
  `raku usage --json`, `raku daemon status` all work both while Raku Desktop is
  running (attaching to its daemon) and when Raku Desktop is closed (starting an
  `--on-demand` daemon that exits 3s afterward).

---

### Phase 2: Desktop Launcher (`raku open` / `raku .`)

**Security rule:** `raku://` URLs are reachable from untrusted websites. Only
allow navigation/focus actions—never prompt execution, shell commands, or
permission changes.

**Files to change:**
- [src/session_link.rs](../src/session_link.rs)
  - Extend URL parser into an explicit `AppDeepLink` enum:
    - `AppDeepLink::Session(Uuid)` → `raku://session/<uuid>` (existing, keep
      paste-attachment behavior strictly scoped to `Session` links).
    - `AppDeepLink::OpenPath(PathBuf)` → `raku://open?path=<percent-encoded-abs-path>`
      (must be canonicalized/validated on open; if not an existing directory,
      ignore safely).
- [src/lib.rs](../src/lib.rs) & [src/app/](../src/app/)
  - Route `AppDeepLink::OpenPath(path)` through `on_open_urls` and cold-start
    args: activate window, select matching project if registered (or offer/open
    the project folder), and focus the composer.
- `crates/raku-cli/src/commands/open.rs`
  - `raku open <target>` (and bare `raku .` / `raku <dir>` convenience):
    - Canonicalize path (or resolve session UUID/prefix via daemon).
    - Build `raku://open?path=...` or `raku://session/<uuid>` (using
      `raku-debug://` in debug builds).
    - macOS: invoke `open <url>` (or `open -b sh.raku <url>` so the exact bundle
      opens).
    - Linux: `xdg-open <url>` (or spawn sibling `raku` binary with URL arg).
    - Windows: `ShellExecuteW` / `cmd /C start` via URL scheme or sibling exe.

---

### Phase 3: Packaging, Signing & "Install CLI" Flow

Shipping the CLI **inside** the app bundle and symlinking it into `PATH` (Zed's
model) guarantees Sparkle updates upgrade Desktop, `raku-daemon`, and `raku-cli`
atomically—eliminating version skew.

**Files to change:**
- [scripts/bundle.sh](../scripts/bundle.sh)
  - Build `raku-cli` in release (`cargo build --release --package raku --bin raku
    --package raku-daemon --bin raku-daemon --package raku-cli --bin raku-cli`).
  - Place at `Raku.app/Contents/SharedSupport/bin/raku` (or
    `Contents/MacOS/raku-cli`) with `chmod 755` and sign it with the same
    Developer ID identity and hardened runtime before signing the `.app` bundle.
- [scripts/bundle-linux.sh](../scripts/bundle-linux.sh),
  [scripts/bundle-windows.ts](../scripts/bundle-windows.ts),
  [scripts/release.ts](../scripts/release.ts)
  - Include `raku-cli` binary in release archives and notarization/verification
    checks.
- Desktop menu action (`Install "raku" Command in PATH` in macOS app menu):
  - Symlinks `/usr/local/bin/raku` (falling back to `~/.local/bin/raku` if
    `/usr/local/bin` is not writable without elevation, or prompting cleanly) to
    `<bundle>/Contents/SharedSupport/bin/raku`.
  - Uses `std::env::current_exe().canonicalize()` inside `raku-cli` to locate
    sibling `raku-daemon` inside the `.app` bundle even when invoked through a
    symlink.

---

### Phase 4: Headless Execution (`raku run`) & Live Control

This is the highest-complexity phase because of **transcript persistence
ownership**.

#### Solving the `SaveTaskState` Single-Writer Problem

Today, `src/app/runtime.rs` reduces incoming `DriverEvent`s into
`AgentSession` fields (`messages`, `transcript_blocks`, `turns`, `usage`,
`status`) and periodically calls `Command::SaveTaskState`.

If `raku run` creates a session and also reduces `DriverEvent`s client-side, two
bugs happen whenever Desktop is also open:
1. Both Desktop and CLI attach/react to the same session and overwrite each
   other's `SaveTaskState` snapshots.
2. If the CLI process is killed (`SIGKILL`) mid-turn, the daemon still finishes
   the provider turn, but nobody persists the final assistant message.

**Recommended design (do this before implementing `raku run`):**
- Extract the pure `DriverEvent -> AgentSession` state transition logic into a
  shared module in `crates/raku-protocol` (or `crates/raku-core`) so **the
  daemon itself** updates its resident `AgentSession` and persists on turn
  completion / checkpoints for daemon-driven turns (or mark a session as
  `daemon_persisted` while a headless turn is running).
- Desktop switches from pushing whole transcripts for those turns to observing
  `SequencedEvent`s live and reconciling on `TaskStateChanged` / `HydrateSession`
  (which it already supports for remote/multi-client sync).
- Keep `--no-save` on `raku run` for ephemeral scripting runs that stream stdout
  and skip `SaveTaskState` completely (can even ship early before the reducer
  migration if needed as a Phase 4a).

#### Non-Interactive Permissions & Signals

- **Access policy**: Default `raku run` to read-only unless `--mode auto|full`
  is passed (matching `RoutineAccess` in [docs/routines.md](routines.md)).
- **Interactive provider requests** (`permissionRequested`, `userInputRequested`,
  `planProposed`, `subagentRequested`):
  - When `stdin` is not a TTY (or `--non-interactive`): decline permission
    requests automatically and surface the reason on `stderr` rather than
    hanging forever.
  - When `stdin` is a TTY and `--mode ask`: optionally prompt on `stderr`/`tty`
    for `Respond` / `RespondPlan`.
- **Signal handling**: Catch `SIGINT`/`SIGTERM`, send `Command::Cancel` to the
  daemon runtime, wait up to `5s` for `agent_settled` / `turn_cancelled`, then
  exit `130`/`143`.
- **Subagent preset resolution (`--agent <name>`)**: Read `app.json` read-only
  via `raku-client::persistence` (or promote `SubagentDefinition` into
  `DaemonSettings` so remote/headless daemons don't depend on `app.json`).

---

### Phase 5 *(Optional)*: Daemon-Owned Routines

Only needed if users want scheduled routines running while Desktop is closed:
- Move the routine timer loop and `RoutineAccess` execution from
  [src/app/routines.rs](../src/app/routines.rs) into `crates/raku-core`.
- Add `Command::RunRoutine { session_id }` to `raku-protocol`.
- Expose `raku routines list` and `raku routines run <session-id>` in
  `crates/raku-cli`.
- Pair with `raku daemon start` (and optional `launchd` plist generation via
  `raku daemon install-service`) for always-on background checks.

---

## 6. Edge Cases & Verification Matrix

Every phase should verify these specific failure modes before merging:

| Scenario | Expected Behavior |
|---|---|
| Two CLI invocations + Desktop start simultaneously with no daemon running | `daemon.lock` elects one `raku-daemon`; losers exit without corrupting `service.json`; all three clients attach to the winner |
| `service.json` points to a dead PID (or recycled PID of another process) | `Hello` probe fails/times out within `1.5s`; `ensure()` spawns a fresh daemon which overwrites `service.json` under `daemon.lock` |
| Desktop quits (`⌘Q`) while `raku run` is mid-turn | Desktop closes its WS without `Shutdown`; daemon stays alive until `raku run` finishes and disconnects, then idle-exits after `3s` |
| Desktop crashes (`SIGKILL`) while idle | OS closes WS TCP socket; daemon sees `active_subscribers == 0`, idle-exits after `3s`, removes `service.json` |
| Sparkle updates `Raku.app` while `--service` daemon is running | Next Desktop launch or CLI check sees version/protocol mismatch, gracefully shuts down old daemon, starts new one; symlinked `/usr/local/bin/raku` automatically points to updated binary |
| `StageRestore` pending on Desktop startup while `--service` daemon is open | `src/lib.rs` stops the registered daemon via `service::stop()` before replacing `raku.db` |
| Debug build running alongside installed Release `Raku.app` | Complete isolation: Release uses `~/.raku/{daemon.lock,service.json}` + `raku://`; Debug uses `temp/{daemon.lock,service.json}` + `raku-debug://` |
| Malicious webpage triggers `raku://open?path=/etc` or `raku://run?...` | Unknown schemes/actions ignored; `open` only focuses UI without executing prompts or tools |
| `raku tasks list \| head -n 5` | Clean exit on `BrokenPipe` (`SIGPIPE`), no Rust panic stack trace |
| `raku run` hits a permission prompt in CI (`stdin` closed) | Declines immediately with structured error on `stderr` / JSON event and non-zero exit code; never hangs |
