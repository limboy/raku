# Raku CLI Implementation Plan

Implementation plan for a native `raku` CLI (`crates/raku-cli`) built on top of
`raku-client`, `raku-protocol`, and a shared `raku-daemon`.

---

## 1. Summary & Scope

Raku already separates its backend from GPUI: `raku-core` runs provider drivers
behind `raku-daemon`'s versioned WebSocket protocol (`crates/raku-protocol`),
which already supports up to 64 concurrent connections (`MAX_CONNECTIONS`),
`AttachSession`, `ReplayCursor`, and `TaskStateChanged` broadcasts
(`crates/raku-core/src/server.rs`).

The CLI is a **thin control-plane, launcher, and headless runner**—not a TUI.

### Goals

- **Terminal-to-Desktop handoff**: `raku open [path|session-id]` (and `raku .`)
  to focus Raku Desktop on a project or session.
- **Cross-provider inspection & export**: list, search, show, delete, and export
  unified Raku tasks across Claude Code, Codex CLI, Pi, and Antigravity, plus
  inspect plan usage and provider health—all scriptable with `--json`.
- **Single-daemon concurrency**: Desktop and CLI attach to the same local
  `raku-daemon` process so live sessions stay synchronized and SQLite never sees
  split-brain writers.
- **Headless execution**: `raku run` and live session control (`attach`,
  `steer`, `cancel`) reusing Raku's providers, worktrees, settings, and task
  history.

### Non-Goals

- **No interactive TUI**: Raku wraps `claude`, `codex`, and `pi`; duplicating
  their terminal UIs adds high maintenance cost with no differentiation.
- **No direct data-file access from the CLI**: all reads and writes of
  `app.db`, `app.json`, and `settings.json` go through `raku-daemon` so
  in-memory `Hub` state, `TaskStateChanged` revisions, and SQLite remain
  consistent. The only file the CLI reads itself is `service.json`, for
  discovery.
- **No prompt execution via `raku://` URLs**: custom URL schemes can be invoked
  by any browser tab and must stay strictly navigation/focus-only.

### Phased Overview

Phases are ordered by dependency and payoff: the launcher needs no shared
daemon, so it ships first; turns may only outlive Desktop once the daemon owns
transcript persistence.

| Phase | Deliverable | Key Risk / Dependency | Size |
|---|---|---|---|
| 0 | `crates/raku-cli` scaffold, `raku open` / `raku .`, `raku://open`, shared `session_link`, bundle packaging & "Install CLI" | Safe URL validation; `raku` name clash with Rakudo (macOS) and with Desktop's own `raku` binary (Linux/Windows); version alignment across Sparkle updates | M |
| 1 | Shared daemon discovery (`service.json` + sibling `.lock`), idle-exit lifecycle, `Hello` event opt-out & version-independent status/shutdown | Correct idle accounting (turns, not runtimes); `⌘Q` clean shutdown; `raku-debug-daemon` hot-swap; `StageRestore` swap locking; Debug Pi resource lookup | M |
| 2 | Read-only/admin commands, shared `session_export`, cascade `RemoveSession` | Filtering child sessions (`!is_child()`); per-provider `FetchPlanUsage` requirements | S |
| 3 | Daemon-owned transcript reducer (single writer for turn content) | Extracting the reducer out of `src/app/runtime.rs` (~3.9k lines, entangled with UI state) + daemon-triggered checkpoints without regressing streaming performance | XL |
| 4 | Headless `raku run` + live control (`attach`, `steer`, `cancel`); settings consolidation | Non-interactive permission/subagent handling; `--no-save` (4a) can ship right after Phase 1 | L |
| 5 *(optional)* | Daemon-owned routines (`raku routine list/run`) | Moving scheduler from `src/app/routines.rs` into `raku-core` | M |

---

## 2. Current Architectural Gaps

Eight concrete seams in the current codebase must be addressed rather than
worked around:

1. **Private child daemon with no discovery**
   ([crates/raku-client/src/process.rs](../crates/raku-client/src/process.rs),
   [crates/raku-daemon/src/main.rs](../crates/raku-daemon/src/main.rs)):
   Desktop spawns `raku-daemon` with `--bind 127.0.0.1:0`, an ephemeral random
   `RAKU_DAEMON_TOKEN` passed through the environment, and
   `--parent-pid <desktop_pid>`. The daemon reports `DaemonReady` on stdout and
   exits when the parent dies; `ServerOptions::allow_shutdown` is enabled only
   when `--parent-pid` is set. No external client can discover or attach to it,
   and spawning a second daemon against the same `app.db` risks SQLite
   contention and diverged in-memory `PersistedState`.
2. **Handshake rejects version mismatches before any RPC & replays all journals on connect**
   ([crates/raku-core/src/server.rs](../crates/raku-core/src/server.rs)):
   `handle_connection` immediately closes the WebSocket with `Rejected` when
   `protocol_version != PROTOCOL_VERSION`, so a newer client cannot send a
   normal `Request` (`DaemonStatus`) or `Shutdown` to an older daemon. In
   addition, `Hub::subscribe` unconditionally replays up to
   `MAX_QUEUED_MESSAGES_PER_SUBSCRIBER` (16,384) events across all active
   runtimes on every `Hello` under `self.state.lock()`—which would flood every
   one-shot CLI command (`tasks list`, `daemon status`, `discover()`) and stall
   Desktop's event hub.
3. **Provider runtimes outlive their clients**
   ([crates/raku-core/src/daemon.rs](../crates/raku-core/src/daemon.rs)):
   `RakuBackend::sessions` holds one live `DriverHandle` per open task. Entries
   are removed only by `CloseSession`, `RemoveSession`, or a replacing `Start`—
   never on client disconnect. Today that is harmless because the daemon dies
   with Desktop; in a shared daemon it means "live runtimes" can never be used
   as an idle signal.
4. **Client-owned transcript assembly & subagent orchestration**
   ([src/app/runtime.rs](../src/app/runtime.rs),
   [src/app/subagents.rs](../src/app/subagents.rs)):
   `raku-daemon` streams `WireDriverEvent`s and persists checkpoints, blobs, and
   `SaveTaskState` pushes, but **the Desktop client** projects `DriverEvent`s
   into `AgentSession` messages/transcript blocks, triggers turn checkpoints,
   and orchestrates `subagentRequested` child sessions. `SaveTaskState` is
   already merge-only at the session level (a stale snapshot cannot delete
   another client's tasks), but within a single session it is last-writer-wins.
   A turn that finishes with no client connected is computed and then lost.
5. **Settings split between `app.json` and `DaemonSettings`**
   ([crates/raku-client/src/persistence.rs](../crates/raku-client/src/persistence.rs),
   [crates/raku-protocol/src/settings.rs](../crates/raku-protocol/src/settings.rs)):
   Provider overrides and system prompts live in daemon-owned settings
   (`DaemonSettings`), while default provider, remembered model traits, and
   `subagents: Vec<SubagentDefinition>` live in Desktop's `app.json`.
6. **Desktop-only helpers, non-cascading delete & scheduler**:
   - [src/session_export.rs](../src/session_export.rs) has zero GPUI
     dependencies—it only uses `raku-protocol` types plus
     [src/session_link.rs](../src/session_link.rs) (`session_link::url`)—but
     both sit in the desktop crate.
   - `Command::RemoveSession` in `crates/raku-core/src/daemon.rs` deletes only
     the single target session; cascading removal of side chats, subagents, and
     group members currently lives in Desktop ([src/app/sessions.rs](../src/app/sessions.rs)).
   - [src/app/routines.rs](../src/app/routines.rs) owns the 15-second routine
     scheduler, so routines stop when Desktop closes.
7. **Debug resource resolution depends on Desktop's `RAKU_APP_EXECUTABLE`**
   ([crates/raku-core/src/resources.rs](../crates/raku-core/src/resources.rs),
   [crates/raku-core/src/driver/pi.rs](../crates/raku-core/src/driver/pi.rs)):
   In Debug builds, `raku-debug-daemon` lives in `target/debug/` rather than
   inside `Raku Debug.app/Contents/MacOS/`. Pi extensions (`resources/pi/*.ts`)
   currently resolve via `RAKU_APP_EXECUTABLE` passed by Desktop; if a Debug
   CLI spawns the daemon first, `current_exe()` resolves a nonexistent
   `target/Resources/pi/` path and silently breaks Pi extensions for all
   clients.
8. **Cross-platform Desktop packaging & single-instance gaps**
   ([scripts/bundle-linux.sh](../scripts/bundle-linux.sh),
   [scripts/bundle-windows.ts](../scripts/bundle-windows.ts),
   [src/lib.rs](../src/lib.rs)):
   On Linux (`bin/raku`) and Windows (`raku.exe`), the Desktop GUI binary
   already owns the `raku` executable name, and deep links are only read from
   cold-start `std::env::args()` with no single-instance forwarder.

---

## 3. Target Architecture

### 3.1 Crate & Binary Layout

Add a new workspace member `crates/raku-cli` to root [Cargo.toml](../Cargo.toml):

```text
crates/raku-protocol   (wire types, AgentSession model, session_link, session_export, session_reducer, protocol version)
       ▲
       │
crates/raku-client     (DaemonClient, service discovery, DaemonSupervisor, AppSettings)
  ▲         ▲
  │         │
raku (GPUI) crates/raku-cli   (bin: `raku-cli`; symlinked as `raku` on macOS; never depends on raku-core or gpui)

crates/raku-daemon     (bin: `raku-daemon` / `raku-debug-daemon` over crates/raku-core)
```

Use `clap` (derive) plus `clap_complete` for `raku-cli`; avoid `tokio` and
`gpui`. `raku-client` is already synchronous/thread-based with `tungstenite` +
`crossbeam-channel`, so `raku-cli` needs no async runtime.

**Cross-platform binary naming:** on macOS the GUI binary inside the bundle is
`Raku.app/Contents/MacOS/Raku`, so `Raku.app/Contents/MacOS/raku-cli` can be
symlinked as `/usr/local/bin/raku` without colliding with Desktop. On Linux
(`bin/raku`) and Windows (`raku.exe`), the Desktop GUI binary currently owns
the `raku` name; package the CLI binary as `raku-cli` alongside it until the
naming decision in §7 (either keeping `raku-cli` on Linux/Windows or renaming
the GUI binary to `raku-desktop`) is settled.

### 3.2 File Locations

Paths must match what the daemon and Desktop already use. Debug paths are
derived at compile time from `CARGO_MANIFEST_DIR`, so a Debug `raku-cli` built
from the same checkout resolves the same `temp/` directory.

| File | Release | Debug |
|---|---|---|
| Task store | `<data_local_dir>/Raku/app.db` (macOS: `~/Library/Application Support/Raku/`) | `<repo>/temp/app.db` |
| `service.json` *(new)* | next to `app.db` (`<data>/service.json`) | `<repo>/temp/service.json` |
| Daemon lock *(new)* | sibling of `<data>` (`sibling(data, ".lock")`, e.g. `Raku.lock`) | `<repo>/temp.lock` |
| Daemon settings | `~/.raku/settings.json` | `<repo>/temp/daemon-settings.json` |
| Desktop settings | `~/.raku/app.json` | `<repo>/temp/app.json` |
| Desktop UI state | `<data_local_dir>/Raku/state.json` | `<repo>/temp/state.json` |

`<data_local_dir>` is `dirs::data_local_dir()`: `~/.local/share` on Linux,
`%LOCALAPPDATA%` on Windows.

The lock file lives as a **sibling** of `<data>` (matching `.restore`,
`.previous`, and `.trash-*` in `crates/raku-protocol/src/backup.rs`) rather
than inside `<data>`. `restore::apply_staged()` renames the entire `<data>`
directory to `.previous` and moves `.restore` into place; a sibling lock lets
`apply_staged()` hold the exclusive lock across the swap without racing a
concurrent CLI startup and without failing on Windows with a sharing violation.

**Data-dir override (`RAKU_DATA_DIR`, tests / CI)** does not exist today. When
set, all daemon and desktop state files resolve directly under
`<RAKU_DATA_DIR>` (`app.db`, `daemon-settings.json`, `app.json`, `state.json`,
`service.json`, `daemon-connection.log`, `model-catalog.json`), with the lock
at `sibling(data_dir, ".lock")`, so tests never touch the user's real `~/.raku/`
or `<data_local_dir>/Raku/`. Adding it touches every path resolver, and all of
them must delegate to one shared resolver in `raku-protocol` (alongside
`identity.rs`):
- `raku_core::persistence::StateStore::default_path` **and** its duplicate in
  `raku_client::persistence::StateStore::default_path` (deduplicate into
  `raku-protocol`)
- `raku_protocol::settings::DaemonSettings::default_path`
- `raku_client::persistence::default_app_settings_path` / `default_app_state_path`
- `raku_client::diagnostics` (`daemon-connection.log`), `raku_client::restore`,
  and `raku_client::legacy_data`
- `raku_core::model_catalog` and `src/app/context_inspector.rs`
- a new `raku-daemon --data-dir <PATH>` flag, which the spawning client passes
  explicitly (never relying on env inheritance alone)
- `raku_client::service::service_paths()`

Desktop-only browser profiles (`src/browser.rs`) and updater staging
(`src/updater.rs`, `src/updater/linux.rs`) remain outside `RAKU_DATA_DIR`.

### 3.3 Shared Single-Daemon Lifecycle (`service.json` + sibling `.lock`)

Adopt OpenCode's `service.json` discovery pattern, adapted so **macOS `⌘Q` does
not leak idle daemons and provider subprocesses** when no CLI is active.

#### Registration Schema (`service.json`, mode `0600` on Unix / owner-only ACL on Windows)

`ServiceRegistration` uses `#[serde(rename_all = "camelCase")]` (matching
`DaemonReady`):

```json
{
  "address": "127.0.0.1:54321",
  "token": "<64-hex-or-base64url-secret>",
  "pid": 12345,
  "protocolVersion": 26,
  "daemonVersion": "3.2.12",
  "mode": "onDemand",
  "executable": "/Applications/Raku.app/Contents/MacOS/raku-daemon",
  "startedAt": 1765400000
}
```

- Written atomically (`service.json.tmp` created with `0600` before writing
  bytes, then `rename` into place) **only after** `raku-daemon` acquires an
  exclusive lock on the sibling `.lock` file and binds its loopback listener.
- Removed on clean daemon shutdown (only if the file still carries this daemon's
  `pid` + `token`).
- Excluded from `restore::finalize()`'s carryover copy from `.previous` so a
  backup restore never resurrects a stale `service.json`.
- Never log `token` in `daemon-connection.log` or CLI verbose output.
- **Trust boundary**: the OS user. Any process running as that user can read
  `service.json` and drive the daemon. This is accepted: such a process can
  already read `app.db` and run the provider CLIs directly. The token's job is
  to keep other users and browser-originated loopback requests out.

#### Handshake Event Opt-Out & Version-Mismatch Management (Protocol v26)

Two protocol adjustments in `crates/raku-protocol` + `crates/raku-core/src/server.rs`
prevent CLI connections from overloading the daemon or getting locked out across
upgrades:

1. **Opt-in event subscription on `Hello`**: add
   `#[serde(default)] pub subscribe_events: bool` (or an `EventSubscription`
   enum defaulting to `All`) to `ClientMessage::Hello`. Desktop subscribes to
   `All`; one-shot CLI commands (`discover()`, `daemon status`, `tasks list`,
   `show`, `search`, `export`, `delete`, `projects`, `providers`, `usage`) pass
   `None` so `Hub::subscribe` skips the up-to-16,384-event journal replay and
   avoids holding `HubState`'s lock or risking a 1.5s probe timeout.
2. **Version-independent management handshake**: today `handle_connection`
   rejects any `Hello` with `protocol_version != PROTOCOL_VERSION` and closes
   the socket before any RPC can run. Starting in v26, allow a
   token-authenticated `ClientMessage::Control { token, action: Status | Shutdown }`
   (or handle `DaemonStatus` / `Shutdown` before strict protocol-version
   rejection, with `ServerMessage::ControlStatus { pid, mode, daemon_version,
   protocol_version, subscribers, busy_turns, live_runtimes }`). This
   management frame is frozen as wire-stable (additive optional fields only), so
   any future v27+ client can inspect and cleanly shut down a running v26 daemon
   without sharing its full RPC schema.

#### Idle Accounting

Idle-exit must be based on **work in progress**, not on live runtimes (see gap
3). Track three counters:

- `subscribers`: connected, authenticated WebSockets.
- `busy_turns`: runtimes with a turn in progress (and any live detached
  `BackgroundWork` belonging to a session, matching `src/app/quit.rs`). A
  runtime becomes busy on `Prompt` / `Steer` / `Compact` and idle on its
  terminal turn event (completed / cancelled / failed) or when its driver exits.
- `live_runtimes`: entries in `RakuBackend::sessions` (reported, not used for
  idle decisions).

When `subscribers` drops to `0` and stays there for the grace window:
- **Idle runtimes are reaped** (dropped exactly like `CloseSession`). Desktop
  already re-`Start`s with `provider_cursor` after a daemon restart, so a
  reconnect after the grace window behaves the same way.
- **Busy turns**:
  - *Before Phase 3* (client-owned transcripts): cancel them. Nobody could
    persist their result, which matches today's behavior where the daemon dies
    with Desktop.
  - *After Phase 3* (daemon-owned transcripts): let them finish; they keep the
    daemon alive. A turn blocked on `permissionRequested`,
    `userInputRequested`, `planProposed`, or `subagentRequested` with no
    subscriber is declined/cancelled after `orphan_input_timeout` (default
    `5 min`) so it cannot pin the daemon forever.

Update Desktop's `request_quit` prompt ([src/app/quit.rs](../src/app/quit.rs))
to match each phase: in Phase 1, keep warning when turns will be cancelled (if
Desktop is the last subscriber); in Phase 3, busy turns survive `⌘Q`, so the
prompt only warns when a turn is waiting on interactive input (or omits the
destructive-stop warning).

#### Daemon Modes (`raku-daemon`)

Replace `--parent-pid`-only ownership with three explicit modes:

1. **`--on-demand` (default for Desktop & shared CLI startup)**:
   - Acquires the sibling `.lock`, binds `127.0.0.1:0`, writes `service.json`.
   - **Startup deadline**: if no client completes `Hello` within `30s` of
     startup, exit. This covers a spawner that dies before connecting.
   - After a client has connected: exit cleanly (removing `service.json`) once
     `subscribers == 0` and `busy_turns == 0` have held continuously for the
     grace window (`3s`), applying the reaping rules above.
   - Result: quitting Raku Desktop (`⌘Q`) terminates `raku-daemon` ~3s later
     when no CLI is connected. After Phase 3, if `raku run` is mid-turn when
     Desktop quits, the daemon stays alive until that turn ends and the CLI
     disconnects.
2. **`--service` (opt-in persistent background daemon via `raku daemon start`)**:
   - Same sibling `.lock` + `service.json`, detached from the caller's terminal,
     does **not** exit when idle (idle runtimes are still reaped).
   - Stopped explicitly via `raku daemon stop` or replaced on version upgrade.
3. **`--private` (legacy/isolated fallback for `--standalone` or tests)**:
   - Does not touch the sibling `.lock` or `service.json`; keeps `--parent-pid`
     monitoring and today's stdout `DaemonReady` handshake.

`allow_shutdown` stays `true` in all three modes (it is currently tied to
`--parent-pid`); `Shutdown` is authenticated by the token like any request.

#### Client Resolution Policy (`raku-client::service`)

Mirror OpenCode's `discover` / `ensure` split:

- **`discover()`** (read-only, never spawns):
  1. Read `service.json` (refusing it on Unix unless owned by the current user
     with mode `0600`).
  2. Send a fast token-authenticated `Control::Status` probe (timeout `1.5s`,
     no event subscription / journal replay) to verify liveness, authentication,
     and `protocol_version`.
  3. Return `Discovered::Ready(endpoint)` | `Discovered::VersionMismatch(info)` |
     `Discovered::Missing` (including stale PID / recycled PID / dead socket).
- **`ensure(policy)`** (idempotent attach-or-start):
  1. Call `discover()`.
  2. If `Ready`: connect and return.
  3. If `VersionMismatch` (old daemon still running after a Sparkle update or
     `raku-debug-daemon` rebuild):
     - Use the `ControlStatus` returned by the version-independent probe above.
     - **Idle** (`busy_turns == 0`): send authenticated `Control::Shutdown`,
       wait up to `3s` for the sibling `.lock` to be released, spawn the current
       binary.
     - **Busy**, Desktop policy: do not kill another client's turn. Show
       "Finishing N running task(s) from the previous version…" and retry
       `ensure()` when the old daemon idles out. The user can force it.
     - **Busy**, CLI policy: exit `3` with an actionable message naming the
       running tasks and `raku daemon restart --force`.
     - Debug hot-swap policy (`DaemonSupervisor` with `ExecutableStamp`):
       force-replace; dev-only, interrupting turns is acceptable.
     - Minor `daemon_version` skew with matching `PROTOCOL_VERSION`: warn on
       `stderr` and continue.
  4. If `Missing`: spawn `raku-daemon --on-demand` (or `--service` for
     `raku daemon start`) with `--data-dir` when overridden, then poll
     `service.json` + `Control::Status` until ready (up to `15s`). Because the
     sibling `.lock` serializes startup, simultaneous clients elect one winner;
     losers exit cleanly and every client attaches to the winner.
- **One-shot CLI commands** (`tasks`, `usage`, `providers`, `run`): attach to
  any running daemon (Desktop's or `--service`), or spawn an `--on-demand`
  daemon that exits `3s` after the CLI disconnects. No lingering daemons from
  scripts/CI.

#### Preserving `raku-debug-daemon` Hot-Swap, Debug Resources & `StageRestore`

- **Dev hot-swap (`bun run dev`)**: `DaemonSupervisor` keeps watching
  `ExecutableStamp` on `raku-debug-daemon`. When the binary changes, it sends
  authenticated `Shutdown` and calls `ensure()` to launch the rebuilt daemon.
  Connected CLI clients see `ServerMessage::ShuttingDown` and reconnect.
- **Debug Pi resources**: In `crates/raku-core/src/resources.rs`, add a
  `#[cfg(debug_assertions)]` fallback to `<CARGO_MANIFEST_DIR>/../../resources`
  when `RAKU_APP_EXECUTABLE` is unset so a `raku-debug-daemon` launched by the
  CLI still finds `resources/pi/*.ts`.
- **Backup restore (`StageRestore`)**:
  - In `src/app/backup_settings.rs`, `stage_backup_restore` checks via
    `DaemonStatus` whether another client has busy turns before calling
    `supervisor.shutdown_for_relaunch()`, surfacing a clear error instead of
    silently killing a CLI turn.
  - In `src/lib.rs`, before `raku_client::restore::apply_staged()`, if a staged
    restore is pending: call `service::stop()`, then acquire the exclusive
    sibling `.lock` and hold it across `apply_staged()` so no CLI can spawn a
    daemon mid-rename. `restore::finalize()` skips `service.json` when copying
    unowned files from `.previous`.

---

## 4. Command Surface

Conventions across all commands:
- `--json` outputs machine-readable JSON to `stdout` (NDJSON for streaming
  commands like `run` and `attach`).
- Diagnostics, progress, and warnings go strictly to `stderr`.
- Exit codes: `0` success, `1` runtime/RPC error, `2` usage/arg error,
  `3` daemon/protocol mismatch, `130` interrupted (`SIGINT`), `143` terminated
  (`SIGTERM`).
- Global flags: `--json`, `--data-dir <PATH>`, `--daemon <ADDR>` (connect to an
  explicit daemon; reads `RAKU_DAEMON_TOKEN` from env, never as a CLI flag so
  `ps` cannot leak it).

### 4.1 Launcher (Phase 0)

```sh
raku .                                   # shorthand for `raku open .`
raku open [PATH | SESSION_ID]            # focus Raku Desktop on project or session
```

Subcommands take precedence over bare path shorthand (`raku tasks` runs the
`tasks` subcommand; pass `raku open ./tasks` or `raku ./tasks` for a directory
matching a subcommand name).

### 4.2 Daemon Management (Phase 2)

```sh
raku daemon status                       # running/stopped, pid, address, mode, versions, subscribers, busy turns, live runtimes
raku daemon start                        # ensure persistent `--service` daemon is running
raku daemon stop [--force]               # graceful stop (refuses without --force if turns are busy)
raku daemon restart [--force]            # stop + start `--service`
```

### 4.3 Tasks, Projects, Providers & Usage (Phase 2)

```sh
raku projects list [--json]
raku tasks list [--project <NAME|PATH|ID>] [--provider claude|codex|pi|agy] [--limit N] [--json]
raku tasks show <SESSION_ID_OR_PREFIX> [--json]
raku tasks search <QUERY> [--limit N] [--json]
raku tasks export <SESSION_ID_OR_PREFIX> [--scope all|conversation] [-o <FILE>]
raku tasks delete <SESSION_ID_OR_PREFIX> [--yes]
raku providers [--discover-models] [--json]
raku usage [--provider claude|codex|pi|agy] [--model <ID>] [--json]
```

Notes:
- **Cheap vs. full loads**: `LoadTaskState` already returns
  `AgentSession::list_projection` (no transcripts). `tasks list`, `projects
  list`, and prefix resolution use only that. `tasks show` and `tasks export`
  then `HydrateSession` exactly one session. Never hydrate in a loop.
- **Child sessions filtered**: `LoadTaskState` includes side chats, subagents,
  and group members. `tasks list` and prefix resolution filter to top-level
  tasks (`!session.is_child()`).
- `<SESSION_ID_OR_PREFIX>` accepts a full UUID or an unambiguous prefix (like
  git short SHAs), failing cleanly on ambiguity and listing the candidates.
- `tasks search` uses `SearchSessionMessages`.
- `tasks delete` uses `RemoveSession`, updated in `RakuBackend` to cascade to
  child sessions (side chats, subagents, group members) so CLI deletion matches
  Desktop and leaves no orphans in SQLite.
- `tasks export` defaults to Markdown on `stdout` (pipe-friendly) or `-o <FILE>`
  (`-o -` is explicit stdout), using the shared `session_export` module.
- `usage` queries `FetchPlanUsage`. Because Pi only supports plan usage for
  `opencode-go/*` models and Antigravity accepts an optional model, pass
  `--model <ID>` when specified and gracefully skip providers without an
  available usage fetcher when `--provider` is omitted.

### 4.4 Headless Execution & Live Control (Phase 4)

```sh
raku run [PROMPT...]                     # reads prompt from args or stdin when piped
  --cwd <PATH>                           # default: current working directory
  --provider claude|codex|pi|agy         # default: DaemonSettings default provider
  --model <ID>                           # optional model override
  --reasoning <LEVEL>                    # optional reasoning effort
  --agent <SUBAGENT_NAME>                # resolve SubagentDefinition preset from DaemonSettings
  --mode readonly|ask|auto|full          # default: readonly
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

### 4.5 Shell Completions (Phase 0)

```sh
raku completions zsh|bash|fish
```

---

## 5. Phased Implementation Plan

### Phase 0: CLI Scaffold, Launcher & Packaging

Needs no shared daemon. `raku open <SESSION_ID>` accepts only a full UUID in
this phase; prefix resolution arrives with the daemon commands in Phase 2.

**Security rule:** `raku://` URLs are reachable from untrusted websites. Only
allow navigation/focus actions—never prompt execution, shell commands, or
permission changes.

**Files to change:**
- Move [src/session_link.rs](../src/session_link.rs) →
  `crates/raku-protocol/src/session_link.rs` (only depends on `uuid` and
  `identity::URL_SCHEME`) and extend the parser into an explicit `AppDeepLink`
  enum:
  - `AppDeepLink::Session(Uuid)` → `<scheme>://session/<uuid>` (existing; keep
    paste-attachment behavior scoped to `Session` links only).
  - `AppDeepLink::OpenPath(PathBuf)` → `<scheme>://open?path=...`. Must be
    absolute, canonicalized on open, and an existing directory, otherwise
    ignored. Any other host, action, or extra query key is ignored.
  Sharing this module in `raku-protocol` lets `raku-cli` build the exact URLs
  in Phase 0 and removes the last desktop-only dependency from
  `session_export.rs` ahead of Phase 2.
- Create `crates/raku-cli/`:
  - `Cargo.toml` (depends on `raku-protocol`, `raku-client`, `anyhow`, `clap`,
    `clap_complete`, `serde`, `serde_json`, `uuid`).
  - `src/main.rs`: CLI parsing, `SIGPIPE` / `BrokenPipe` clean handling,
    exit-code mapping.
  - `src/commands/open.rs`: `raku open <target>`, bare `raku .`, and
    `raku <dir>`:
    - Canonicalize the path, or parse the session UUID.
    - Build `<URL_SCHEME>://open?path=<percent-encoded-abs-path>` or
      `<URL_SCHEME>://session/<uuid>` via `raku_protocol::session_link`.
    - macOS: `open -b <bundle id> <url>` so the exact build focuses or launches.
    - Linux: `xdg-open <url>`. Windows: `ShellExecuteW` with the URL. *(Note:
      in Phase 0, Linux/Windows only handle URLs on cold start; focusing an
      already-running Desktop window on Linux/Windows is added in Phase 1 via
      daemon-routed `OpenDeepLink`.)*
  - `src/commands/completions.rs`.
- [src/lib.rs](../src/lib.rs) & [src/app/](../src/app/)
  - Route `AppDeepLink::OpenPath(path)` through `on_open_urls` and cold-start
    args: activate the window, select the matching project if registered (or
    offer to add the folder), and focus the composer. Canonicalization and
    project lookup are one-shot user actions, not frame work.
- [scripts/bundle.sh](../scripts/bundle.sh)
  - Build `raku-cli` in release alongside `raku` and `raku-daemon`.
  - Place it at `Raku.app/Contents/MacOS/raku-cli`, `chmod 755`, and sign it
    with the same Developer ID identity and hardened runtime before signing the
    `.app` bundle.
- [scripts/bundle-linux.sh](../scripts/bundle-linux.sh),
  [scripts/bundle-windows.ts](../scripts/bundle-windows.ts),
  [scripts/release.ts](../scripts/release.ts)
  - Include `raku-cli` (or `raku-cli.exe`) in release archives and
    notarization/verification checks without colliding with Desktop's `bin/raku`
    / `raku.exe` (see §7).
- Desktop menu action `Install Command Line Tool…` (macOS app menu):
  - **Name clash check**: Rakudo (the Raku programming language, formerly
    Perl 6) installs its own `raku` executable, including via Homebrew. Before
    linking, resolve `raku` on `PATH` and in the target directory. If it exists
    and does not point into a Raku.app bundle, **never overwrite it**; offer
    the fallback name instead (see §7).
  - Symlink `/usr/local/bin/<name>` (falling back to `~/.local/bin/<name>` when
    `/usr/local/bin` is not writable without elevation) to
    `<bundle>/Contents/MacOS/raku-cli`.
  - `raku-cli` uses `std::env::current_exe()?.canonicalize()` to find the
    sibling `raku-daemon` even when invoked through a symlink.
- Shipping the CLI inside the bundle means Sparkle upgrades Desktop,
  `raku-daemon`, and `raku-cli` together; the only remaining skew is an old
  daemon still running, which Phase 1's mismatch policy handles.

**Verification gate:**
- `raku .` from a registered project focuses Raku on it; from an unregistered
  directory it offers to add it.
- `raku-debug://open?path=/etc`, `…?path=relative`, `…/run?prompt=x` do
  nothing beyond (at most) focusing the window.
- Install flow on a machine with Rakudo's `raku` on `PATH` leaves it untouched.

---

### Phase 1: Shared Daemon Discovery & Lifecycle

**Files to change:**
- `crates/raku-protocol`
  - Add the shared data-dir resolver (§3.2), honoring `RAKU_DATA_DIR`, and
    switch every path resolver (`raku-core` & `raku-client` `StateStore::default_path`,
    `DaemonSettings::default_path`, `default_app_settings_path`,
    `default_app_state_path`, `diagnostics`, `restore`, `legacy_data`,
    `model_catalog`, `context_inspector`) to it.
  - Add `ServiceRegistration` (`#[serde(rename_all = "camelCase")]`: `address`,
    `token`, `pid`, `protocol_version`, `daemon_version`, `mode`, `executable`,
    `started_at`).
  - Add `subscribe_events` / `EventSubscription` to `ClientMessage::Hello`,
    version-independent `ClientMessage::Control { token, action }` +
    `ServerMessage::ControlStatus` (wire-stable from v26 onward),
    `Command::DaemonStatus` + `ResponsePayload::DaemonStatus`, and
    `Command::OpenDeepLink` + `ServerMessage::OpenDeepLink` (for cross-platform
    single-instance `raku open` focus on Linux/Windows), bumping
    `PROTOCOL_VERSION` 25 → 26.
- [crates/raku-core/src/resources.rs](../crates/raku-core/src/resources.rs)
  - Add `#[cfg(debug_assertions)]` fallback to `<CARGO_MANIFEST_DIR>/../../resources`
    when `RAKU_APP_EXECUTABLE` is unset so Debug CLI-spawned daemons find
    `resources/pi/*.ts`.
- [crates/raku-core/src/daemon.rs](../crates/raku-core/src/daemon.rs)
  - Track per-runtime busy state (set on `Prompt` / `Steer` / `Compact`,
    cleared on terminal turn events and driver exit, plus active detached
    `BackgroundWork`); expose `busy_turn_count()` and `live_runtime_count()`.
  - Add `reap_idle_runtimes()` (same teardown as `CloseSession`) and
    `cancel_busy_turns()`.
- [crates/raku-core/src/server.rs](../crates/raku-core/src/server.rs)
  - Extend `ServerOptions` with `idle_exit: Option<Duration>` and
    `startup_deadline: Option<Duration>` (`allow_shutdown` already exists).
  - Honor `EventSubscription::None` in `Hub::subscribe` (skip journal replay
    and live event broadcasts for one-shot CLI connections).
  - Handle token-authenticated `ClientMessage::Control` (`Status` / `Shutdown`)
    before strict `PROTOCOL_VERSION` rejection.
  - Expose `Hub::subscriber_count()`.
  - Implement the idle accounting in §3.3: grace window → reap idle runtimes →
    cancel busy turns (pre-Phase 3) → exit when `idle_exit` is set.
  - Ensure `Shutdown` broadcasts `ServerMessage::ShuttingDown` to all
    subscribers before closing (the accept loop wake-up already exists via
    `ShutdownSignal`).
- [crates/raku-daemon/src/main.rs](../crates/raku-daemon/src/main.rs)
  - Add flags: `--on-demand`, `--service`, `--private`, `--data-dir <PATH>`.
  - Take the sibling `.lock` with `std::fs::File::try_lock()` (stable since Rust
    1.89; works on Unix and Windows; released automatically on process death,
    which handles crashed daemons without stale-lock cleanup).
  - Write `service.json` atomically with `0600` after bind; remove it on
    shutdown if still owned by this PID + token.
  - In `--on-demand` / `--service`, generate the token inside the daemon when
    `RAKU_DAEMON_TOKEN` is unset, so the secret never passes through a parent's
    environment. Keep removing the env var before spawning any child process.
- [crates/raku-client/src/service.rs](../crates/raku-client/src/service.rs) *(new)*
  - `service_paths()`, `read_registration()`, `discover()`, `ensure(policy)`,
    `stop(force)`, `lock_for_restore()`.
- [crates/raku-client/src/restore.rs](../crates/raku-client/src/restore.rs) &
  [src/app/backup_settings.rs](../src/app/backup_settings.rs)
  - Exclude `service.json` in `restore::finalize()`.
  - Check `DaemonStatus` before `shutdown_for_relaunch()` when staging a restore
    so an active CLI turn isn't killed silently.
- [crates/raku-client/src/process.rs](../crates/raku-client/src/process.rs),
  [src/daemon.rs](../src/daemon.rs), & [src/app/quit.rs](../src/app/quit.rs)
  - `DaemonSupervisor` uses `service::ensure(DesktopPolicy)` instead of always
    owning a private `Child`.
  - Keep `ExecutableStamp` watching for `raku-debug-daemon` hot-swap
    (force-replace policy).
  - On Desktop exit, close the WebSocket without sending `Shutdown`; the
    daemon's idle accounting reaps runtimes and exits. Align `request_quit` with
    whether Desktop is the last subscriber.
  - Surface the "finishing tasks from the previous version" state from the
    busy-mismatch policy.
- [src/lib.rs](../src/lib.rs)
  - Before `raku_client::restore::apply_staged()`, if a staged restore is
    pending, call `service::stop()` and hold the sibling `.lock` across
    `apply_staged()` so `app.db` and `<data>` are never swapped under a live
    daemon.
  - Subscribe Desktop to `ServerMessage::OpenDeepLink` so `raku open` focuses
    the running window on Linux and Windows as well as macOS.

**Phase 4a can ship here**: `raku run --no-save` streams events to stdout,
never calls `SaveTaskState`, and so does not depend on Phase 3.

**Verification gate:**
- Launch Raku Debug → `temp/service.json` exists with mode `0600` next to
  `temp/app.db`, and `temp.lock` exists as its sibling.
- A second `DaemonClient` using `service::discover()` with `EventSubscription::None`
  does not trigger journal replay and completes well within 1.5s even while
  Desktop has active streaming sessions.
- A second `DaemonClient` with `EventSubscription::All` receives the same
  `TaskStateChanged` broadcasts as Desktop.
- Quit Raku Debug with several tasks open but idle → their provider
  subprocesses are reaped and `raku-debug-daemon` exits within ~3s, removing
  `temp/service.json`.
- Quit Raku Debug mid-turn → the turn is cancelled and the daemon exits
  (pre-Phase 3 behavior).
- Quit Raku Debug while a second client stays connected → daemon stays alive
  until that client disconnects, then exits.
- Kill a client between spawn and `Hello` → daemon exits after the 30s startup
  deadline.
- Edit `crates/raku-core` during `bun run dev` → `DaemonSupervisor` replaces
  `raku-debug-daemon` without relaunching `Raku Debug.app`.
- Start `raku-debug-daemon` from the Debug CLI (before Desktop launches) → Pi
  sessions still load `resources/pi/*.ts`.

---

### Phase 2: Read-Only/Admin Commands & Export

**Files to change:**
- Move [src/session_export.rs](../src/session_export.rs) →
  `crates/raku-protocol/src/session_export.rs` (now that `session_link` is in
  `raku-protocol`, all its dependencies live there) and update imports in
  `src/`. Zero behavior change to Desktop export.
- [crates/raku-core/src/daemon.rs](../crates/raku-core/src/daemon.rs)
  - Update `Command::RemoveSession` to cascade removal to child sessions (side
    chats, subagents, group members) so CLI deletion matches Desktop.
- `crates/raku-cli/`:
  - `src/connect.rs`: resolves `--daemon` / `service::ensure(CliPolicy)` using
    `EventSubscription::None` for one-shot RPCs; locates `raku-daemon` (sibling
    of canonicalized `current_exe()`, then `target/debug/raku-debug-daemon` in
    Debug, then `$RAKU_DAEMON_PATH`).
  - `src/commands/daemon.rs`: `status`, `start`, `stop`, `restart`.
  - `src/commands/tasks.rs`: `list` (filtering `!is_child()`), `show`, `search`,
    `export`, `delete`.
  - `src/commands/projects.rs`: `list`.
  - `src/commands/providers.rs`: `ProbeProvider` across configured providers.
  - `src/commands/usage.rs`: `FetchPlanUsage` (with optional `--model` and
    graceful skip for providers without a usage fetcher).
  - `src/output.rs`: TTY-aware table formatter (no ANSI when piped or
    `NO_COLOR` is set) + `--json` emitter.
  - `raku open` gains session-prefix resolution and routes through
    `Command::OpenDeepLink` when a Desktop subscriber is connected, falling back
    to OS app launch otherwise.

**Verification gate:**
- `raku tasks list`, `raku tasks search <q>`, `raku tasks export <id>`,
  `raku usage --json`, `raku daemon status` all work both while Raku Desktop is
  running (attaching to its daemon) and while it is closed (starting an
  `--on-demand` daemon that exits ~3s later).
- `raku tasks list` sends exactly one `LoadTaskState`, no `HydrateSession`, and
  omits side chats/subagents/group members.
- `raku tasks delete` on a session with side chats or subagents removes its
  children cleanly from SQLite.

---

### Phase 3: Daemon-Owned Transcript Reducer

Prerequisite for any turn that may outlive the client that started it
(saved `raku run`, turns surviving `⌘Q`, routines in Phase 5). It also fixes a
Desktop-only weakness: today a Desktop crash mid-turn loses the turn.

**Design:**
- Extract the pure `DriverEvent → AgentSession` state transition from
  [src/app/runtime.rs](../src/app/runtime.rs) into
  `crates/raku-protocol/src/session_reducer.rs`. It must have no GPUI, clock,
  or I/O dependencies so the daemon and Desktop run byte-identical logic.
- The daemon applies the reducer to its resident `AgentSession` for **every**
  persistent runtime it owns, whichever client started it, and triggers
  `capture_turn_checkpoint` on turn completion directly inside `RakuBackend`
  (rather than waiting for Desktop to request it). It persists at turn
  completion and at existing checkpoint boundaries, never per delta.
- Add `ephemeral: bool` (`#[serde(default)]`) to `WireDriverStartOptions` so
  `raku run --no-save` runtimes skip task-state persistence and
  `TaskStateChanged` broadcasts.
- **Field ownership**: the daemon becomes the single writer of turn content
  (`messages`, `transcript_blocks`, `turns`, `usage`, run status). Clients keep
  writing client metadata (title, project, pin/archive, drafts, UI state)
  through `SaveTaskState`, and the daemon ignores turn-content fields in
  `SaveTaskState` for sessions it reduces. Write this down as an explicit
  field list in the code so it cannot drift.
- Desktop keeps running the same reducer locally on the live
  `SequencedEvent` stream for low-latency rendering, and reconciles to the
  daemon's copy on `TaskStateChanged` / `HydrateSession`. Because the logic is
  shared, reconciliation should be a no-op in practice; log when it is not.
- Performance: Desktop's stream commit cadence (≤ ~8.3 Hz) and pulse clock are
  unchanged; read [docs/performance.md](performance.md) before touching the
  event pump. Daemon-side reduction runs on the driver thread, off any UI.
- Enable the post-Phase-3 idle rules in §3.3 (busy turns keep the daemon
  alive; `orphan_input_timeout` for turns blocked on input) and update
  [src/app/quit.rs](../src/app/quit.rs) so `⌘Q` reflects that turns survive
  Desktop exit.

**Verification gate:**
- Desktop transcripts are identical before and after the migration for a
  recorded event corpus covering Claude, Codex, Pi, and Antigravity (text,
  reasoning, tool calls, citations, subagents, plan mode, compaction, cancel,
  error).
- `SIGKILL` Desktop mid-turn, relaunch → the completed turn and its checkpoint
  are present.
- Desktop and a second client open on the same session never overwrite each
  other's turn content.
- Streaming a long transcript stays within the frame budget measured by the
  counter-based playbook in `docs/performance.md`.

---

### Phase 4: Headless Execution (`raku run`) & Live Control

**Settings consolidation (first):** move `default_provider`, remembered model
traits needed for defaults, and `subagents: Vec<SubagentDefinition>` from
`app.json` into `DaemonSettings`, migrating on first daemon start. Desktop reads
them via `GetSettings`. The CLI never reads `app.json`, and remote/headless
daemons do not depend on Desktop's file.

**Execution:** Make `WireDriverStartOptions::binary` `Option<PathBuf>` (daemon
resolves via `provider_binary()` when `None`) so `raku run` can send `Start` +
`Prompt` directly and stream events. With Phase 3 in place the daemon persists
the session (unless `--no-save` sets `ephemeral: true`); the CLI only renders.

**Non-interactive permissions, subagents & signals:**
- **Access policy**: default `--mode readonly`, matching the routine access
  default in [docs/routines.md](routines.md). Writes require an explicit
  `--mode auto|full`.
- **Subagent delegation**: subagent orchestration currently lives in Desktop
  ([src/app/subagents.rs](../src/app/subagents.rs)). Until it moves to the
  daemon, headless `raku run` launches with `SubagentLaunch::default()` (do not
  advertise delegation tools) so models never invoke an un-runnable tool and
  abort the run. `--agent <SUBAGENT_NAME>` still works to select a preset's
  provider/model/instructions/access policy for the headless run itself.
- **Interactive provider requests** (`permissionRequested`,
  `userInputRequested`, `planProposed`, `subagentRequested`):
  - When `stdin` is not a TTY (or `--non-interactive`): decline immediately,
    report the reason on `stderr` (and as an NDJSON event with `--json`), and
    exit non-zero. Never hang.
  - When `stdin` is a TTY and `--mode ask`: prompt on the TTY and answer with
    `Respond` / `RespondUserInput` / `RespondPlan`.
- **Signals**: on `SIGINT`/`SIGTERM`, send `Cancel`, wait up to `5s` for the
  terminal turn event, then exit `130`/`143`.
- **Live control**: `tasks attach` connects with event subscription enabled and
  uses `AttachSession` + replay cursors; `steer` / `cancel` send `Steer` /
  `Cancel` to the attached runtime.

**Verification gate:**
- `echo "summarize README" | raku run --json` streams NDJSON and exits `0`; the
  task appears in Desktop's history.
- `raku run` in CI hitting a permission prompt exits non-zero within a second.
- `⌘Q` Desktop while `raku run` is mid-turn → turn completes, is persisted,
  daemon exits ~3s after `raku run` disconnects.

---

### Phase 5 *(Optional)*: Daemon-Owned Routines

Only needed if users want routines running while Desktop is closed. Depends on
Phase 3.
- Move the routine timer loop and `RoutineAccess` execution from
  [src/app/routines.rs](../src/app/routines.rs) into `crates/raku-core`.
- Add `Command::RunRoutine { session_id }` to `raku-protocol`.
- Expose `raku routines list` and `raku routines run <session-id>`.
- Pair with `raku daemon start` (and optional `launchd` plist generation via
  `raku daemon install-service`) for always-on background checks.

---

## 6. Edge Cases & Verification Matrix

Every phase verifies the rows that apply to it before merging:

| Scenario | Expected Behavior |
|---|---|
| Two CLI invocations + Desktop start simultaneously with no daemon running | Sibling `.lock` elects one `raku-daemon`; losers exit without touching `service.json`; all three clients attach to the winner |
| `service.json` points to a dead PID (or a recycled PID of another process) | `Control::Status` probe fails within `1.5s`; `ensure()` spawns a fresh daemon, which overwrites `service.json` under the sibling `.lock` |
| One-shot CLI (`raku tasks list` / `daemon status`) while Desktop has busy streaming sessions | Connects with `EventSubscription::None`; skips journal replay, does not stall `HubState`, completes quickly |
| Spawning client dies before connecting | Daemon exits at the `30s` startup deadline and removes `service.json` |
| Desktop quits (`⌘Q`) with idle tasks open | Idle runtimes reaped after the grace window; daemon exits; no provider subprocesses left behind |
| Desktop quits (`⌘Q`) while `raku run` is mid-turn | Before Phase 3: `raku run` keeps the daemon alive as a subscriber. After Phase 3: same, plus the turn is persisted even if `raku run` is killed |
| Turn blocked on a permission prompt with no subscriber (post-Phase 3) | Declined/cancelled after `orphan_input_timeout`; daemon then idles out |
| Desktop crashes (`SIGKILL`) while idle | OS closes the socket; `subscribers == 0`; runtimes reaped, daemon exits after `3s` |
| Sparkle updates `Raku.app` while the old daemon is idle | Next launch / CLI call queries `Control::Status` despite version skew, shuts down the old daemon via `Control::Shutdown`, starts the new one; the symlinked CLI already points at the new binary |
| Sparkle updates `Raku.app` while the old daemon has busy turns | Desktop waits and shows "finishing N task(s)…" (force available); CLI exits `3` naming the tasks; nothing is killed silently |
| `StageRestore` pending on Desktop startup while a daemon is registered or CLI starts concurrently | `src/lib.rs` stops the daemon via `service::stop()` and holds the sibling `.lock` across `apply_staged()`; `restore::finalize()` never copies stale `service.json` |
| Debug CLI starts `raku-debug-daemon` before Desktop launches | `resources.rs` debug fallback resolves `<repo>/resources/pi/*.ts`; Pi extensions work for both CLI and Desktop |
| Debug build running alongside installed Release `Raku.app` | Full isolation: Release uses `<data_local_dir>/Raku/` + `~/.raku/` + `raku://`; Debug uses `<repo>/temp/` + `raku-debug://` |
| `RAKU_DATA_DIR` set for a test | Daemon, Desktop, and CLI all resolve every file under it (with sibling `.lock`); nothing touches `~/.raku/` or `<data_local_dir>/Raku/` |
| `raku tasks delete` on a task with side chats or subagents | `Command::RemoveSession` cascades to child sessions; no orphan rows remain in SQLite |
| `raku open` while Desktop is already running on Linux / Windows | Phase 1+ routes through `Command::OpenDeepLink` to focus the existing window instead of launching a second Desktop instance |
| Malicious webpage triggers `raku://open?path=/etc` or `raku://run?...` | Unknown actions ignored; `open` at most focuses the UI, never executes prompts or tools |
| Rakudo's `raku` already on `PATH` | "Install Command Line Tool" never overwrites it and offers the fallback name |
| `raku tasks list \| head -n 5` | Clean exit on `BrokenPipe`, no panic stack trace |
| `raku run` hits a permission prompt in CI (`stdin` closed) | Declines immediately with a structured error on `stderr` / NDJSON and a non-zero exit code; never hangs |

---

## 7. Open Decisions

- **Fallback command name when `raku` is taken** (Rakudo). Recommended: keep
  `raku` as the default on macOS and, on a clash, let the install dialog suggest
  `raku-app` with an editable field. Needs a product decision before Phase 0
  ships.
- **Linux & Windows CLI vs. Desktop executable naming**: Desktop currently ships
  as `bin/raku` on Linux and `raku.exe` on Windows. Decide before cross-platform
  CLI install ships whether to keep the CLI as `raku-cli` on those platforms or
  rename the GUI executable to `raku-desktop` (updating `.desktop` / Inno Setup
  shortcuts) so `raku` is consistently the CLI everywhere.
- **`orphan_input_timeout` default** (`5 min` proposed): long enough to survive
  a Desktop relaunch, short enough not to hold provider processes overnight.
