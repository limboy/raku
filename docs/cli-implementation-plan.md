# Raku CLI Implementation Plan

**Status: implemented.**

A small `raku` command that opens a project in Raku Desktop and starts tasks
from the terminal. Raku Desktop does the work; the CLI hands it a request.

---

## 1. Scope

### Goals

- `raku .` opens the current directory as a project in Raku Desktop.
- `raku send "<prompt>"` starts a new task in a project and returns at once
  with a link to it.
- If Raku is not running, the CLI launches it and waits until it is ready.

### Non-goals

- **No headless mode.** The CLI needs a graphical login session. It does not
  work in CI or over plain SSH.
- **No shared or persistent daemon.** Desktop keeps sole ownership of
  `raku-daemon` through `--parent-pid`. Quitting Raku still stops its running
  tasks, with the existing warning ([src/app/quit.rs](../src/app/quit.rs)).
- **No direct access to the daemon or data files.** The CLI never connects to
  `raku-daemon` and never reads `app.db`, `app.json`, or `state.json`.
- **No terminal UI and no streamed output.** The task is followed in Raku.
- **No prompts through `raku://`.** Any web page can open a custom URL, so
  URLs stay navigation-only. This plan adds no new URL actions.

---

## 2. Commands

```sh
raku .                                 # same as `raku open .`
raku open [PATH]                       # open a directory as a project
raku send "fix the failing test"       # new task in the current directory's project
raku send -p my-app "update the deps"  # choose the project by name or path
git diff | raku send "review this"     # append piped text to the prompt
raku completions zsh|bash|fish
```

A bare argument is treated as a path only when it is `.`, `..`, or contains a
`/`. Anything else must be a subcommand.

### `raku open`

Focuses Raku on the project. A directory that is not registered yet is added,
as choosing it under **New Project…** does.

### `raku send`

| Option | Default |
|---|---|
| `-p, --project <NAME\|PATH>` | the project containing the current directory |
| `--provider claude\|codex\|pi\|agy` | the project's remembered provider, or an installed one |
| `--model <ID>` | the project's remembered model for that provider |
| `--mode ask\|accept-edits\|auto\|full` | `full` |
| `--open` | off: Raku stays in the background |
| `--json` | off |

**Behavior**

- **Always a new task.** It never adds to an existing task or reuses a draft.
- **Full Access by default.** The default is fixed. It does not follow the
  mode last used in the app, so a script behaves the same every time. See
  [§5](#5-security).
- **An unsupported mode is an error**, never a silent fallback. Pi supports
  only Full Access, so `--provider pi --mode ask` fails before a task exists.
- **Returns on acceptance.** The prompt is in the transcript and the turn has
  begun. It does not mean the provider started: a start failure appears in the
  task, as it does for a task sent from the composer.
- **A missing default provider is replaced.** If the remembered provider is not
  installed or is turned off, and neither `--provider` nor `--model` is given,
  the first installed one that supports the mode is used. An explicit choice is
  never replaced.
- **Overrides are for one task.** They do not change the project's remembered
  provider and model or the app's last-used access mode.
- **Runs in the project's checkout.** Worktrees are out of scope for now.

**Choosing the project**

1. `-p` with a value that starts with `/`, `.`, or `~`, or contains a `/`, is
   a path. Any other value is matched against project names, ignoring case.
2. A path, or the current directory, selects the deepest registered project
   that contains it. Both sides are canonicalized first.
3. No match is an error that suggests `raku .`. Several matches are an error
   that lists each candidate's path. The CLI never guesses.

Projects removed from the sidebar and projectless workspaces never match.

**Standard input**

- With no prompt argument, the prompt is read from stdin. A TTY is a usage
  error.
- With a prompt argument, piped text is appended after a blank line. If nothing
  arrives within 3 seconds, the CLI warns on stderr and continues without it,
  so an inherited pipe that never closes cannot hang a script.
- The combined prompt is limited to 1 MiB of UTF-8.

### Output and exit codes

```text
$ raku send "fix the failing test"
Started in my-app · Claude Code · Full Access
raku://session/6f0c…
```

`--json` prints the response from [§3](#messages) instead. Results go to
stdout; warnings and progress go to stderr. Every failure prints an error
object too, including those that never reach Raku: `invalidArguments`,
`unavailable`, and `connectionLost`.

| Code | Meaning |
|---|---|
| `0` | accepted |
| `1` | Raku refused the request or the connection failed |
| `2` | bad arguments, or the project is missing or ambiguous |
| `3` | Raku could not be launched, did not become ready, or runs another version |

---

## 3. Architecture

```text
raku send ──Unix socket──▶ Raku Desktop ──existing submission path──▶ raku-daemon
```

The CLI talks to Desktop because Desktop owns what sending a message involves:
creating the session, recording the user message and turn, taking checkpoints,
queueing follow-ups, and orchestrating subagents. The daemon only runs the
provider. Its wire protocol does not change.

### Socket

| Build | Path |
|---|---|
| Release | `~/Library/Application Support/Raku/cli.sock` |
| Debug | `<repo>/temp/cli.sock` |

- It sits beside `app.db`, so Debug and Release never reach each other.
- **Binding.** The instance holding an exclusive lock on `cli.lock`, beside the
  socket, owns it. The system releases the lock however the process ends, so
  the owner can always replace a socket file left by a crash. Another instance
  leaves the socket alone and retries every 5 seconds, taking over once the
  owner quits.
- **Never unlinked on exit**, so an instance that is quitting cannot delete the
  socket of the one replacing it.
- **Failure is not fatal.** If binding fails, Desktop logs the reason and runs
  without CLI support. macOS limits socket paths to 104 bytes, which a deeply
  nested Debug checkout can exceed.
- A backup restore renames the data directory before the socket is bound. Any
  stale file carried over is handled by the binding rule.

### Messages

Each connection carries one JSON request line and one JSON response line. The
types live in `crates/raku-protocol/src/cli.rs`.

```json
{
  "version": 1,
  "requestId": "6f0c…",
  "command": {
    "type": "send",
    "project": { "type": "path", "path": "/Users/me/my-app" },
    "prompt": "fix the failing test",
    "provider": null,
    "model": null,
    "mode": "fullAccess",
    "open": false
  }
}
```

```json
{
  "type": "accepted",
  "sessionId": "6f0c…",
  "url": "raku://session/6f0c…",
  "project": "my-app",
  "provider": "claude",
  "model": "…",
  "mode": "fullAccess"
}
```

- `open` requests carry a path and return the project name.
- Errors are `{ "type": "error", "code": "…", "message": "…", "candidates": [] }`.
  The CLI maps `code` to an exit code.
- **`requestId` becomes the new session's ID.** If a session with that ID
  exists, Desktop returns it instead of creating another, so a repeated
  request cannot start two tasks.
- The CLI retries connecting, but never resends by itself once a request has
  been written. If the response is lost, it says the task may have started.
- The CLI ships in the app bundle, so versions differ only when Raku was
  updated on disk but not restarted. An unknown `version` returns an error
  telling the user to restart Raku (exit `3`).

### Launching Raku

1. Connect to the socket. If that works, send the request.
2. Otherwise launch the app that contains the CLI, found from the
   canonicalized `current_exe()`:
   `open -g <Raku.app> --args --background`. A Debug CLI in `target/debug/`
   uses `Raku Debug.app` beside it.
3. Retry the connection for up to 30 seconds, then exit `3`.

- `open` starts Raku through launchd, so it does not inherit the terminal's
  environment or its process group. Ctrl-C in the terminal cannot stop it.
- `--background` is needed because
  [src/main.rs](../src/main.rs) activates the app unconditionally at launch,
  which would defeat `open -g`. `raku open` and `raku send --open` omit both.
- An already running app ignores the launch arguments.
- macOS ignores a background app that activates itself. For `raku open` and
  `raku send --open`, the CLI therefore runs `open` on the bundle of the
  process at the other end of the socket once the request is accepted.

### Handling a request in Desktop

1. A listener thread accepts the connection, checks the peer's user ID, and
   reads the request with a 5-second timeout and a size limit. It never touches
   GPUI state.
2. The request reaches the main window over a channel, as session links do in
   `src/main.rs`.
3. Paths are canonicalized on the background executor, never on the UI thread.
4. **Wait for provider detection.** At launch no provider has a binary path
   yet, and a task started then fails with "provider not found". Hold the
   request until `provider_detection_checked_at` is set, for at most
   20 seconds. The CLI waits longer than that for its response.
5. Validate before creating anything: the provider is enabled and installed
   (`provider_enabled`), and supports the mode (`validate_access_mode`).
   Reject `/compact`, which the submission path treats as an operation on
   existing history rather than a message.
6. Create the task, submit the prompt, and respond.
7. For `--open`, select the task and activate the window.

**Creating the task.** `create_session_for` cannot be used: it selects the
task, reuses an existing draft, and inherits the access mode of the task on
screen. Add a function that:

- starts from `state.new_session(project_id)`, which applies the project's
  remembered provider and model;
- sets `id` from `requestId` and always sets `runtime_mode` from the request;
- clears the model, reasoning, service tier, and context window when the
  provider is overridden, since they belong to the previous provider;
- adds it with `state.push_session` and leaves the selection unchanged.

**Submitting.** `submit_submission_for_session`
([src/app/runtime.rs](../src/app/runtime.rs)) takes a session ID and does not
need the task to be selected. Closing Raku's window only hides it, so requests
also work with no window visible.

---

## 4. Implementation

Two phases. Each can ship by itself.

### Phase 1: `raku open`, launch, and packaging

- **`crates/raku-protocol`**
  - Add `src/cli.rs` with the message types and the socket path.
  - Add one data-directory resolver and make both `StateStore::default_path`
    copies (`raku-core`, `raku-client`) delegate to it, so the socket cannot
    drift from `app.db`.
- **`crates/raku-cli`** *(new, binary `raku-cli`)*
  - Depends on `raku-protocol`, `anyhow`, `clap`, `clap_complete`, `serde`,
    `serde_json`, and `uuid`. It needs neither GPUI, `raku-core`,
    `raku-client`, nor an async runtime.
  - Add it to the workspace `members` and `default-members`.
- **Desktop**
  - Add `src/app/cli.rs` for the listener, request handling, and project
    lookup. Share the "register or reveal" logic with `add_project`
    ([src/app/sessions.rs](../src/app/sessions.rs)).
  - Honor `--background` in `src/main.rs`.
- **Packaging**
  - [scripts/bundle.sh](../scripts/bundle.sh): build, copy to
    `Contents/MacOS/raku-cli`, and sign it as `<bundle id>.cli` before the
    bundle, as `raku-daemon` is.
  - [scripts/release.ts](../scripts/release.ts) and
    [release.yml](../.github/workflows/release.yml): both list binaries by
    name. Add `raku-cli` to the build, architecture, and DMG checks.
  - [scripts/dev.ts](../scripts/dev.ts): build `raku-cli` with the app.
- **Install Command Line Tool…** in the app menu
  - Debug installs `raku-debug`, so it never takes over the Release command.
  - Link `/usr/local/bin/raku` to the bundled `raku-cli`, or
    `~/.local/bin/raku` when the first is not writable. Say so if the chosen
    directory is not on the login shell's `PATH`. If the shell does not answer
    within 5 seconds, check the usual directories for conflicts instead and say
    that `PATH` could not be read.
  - The Raku programming language also installs a `raku` command. If `raku`
    exists and does not point into a Raku app bundle, leave it alone and offer
    `raku-app` instead.
  - Refuse to link while Raku runs from a disk image or a translocated path.
  - Add strings for every locale in [locales/](../locales/).

**Done when**

- `raku .` focuses a registered project and adds an unregistered one, with
  Raku running, hidden, and not running.
- Two instances never take each other's socket, and a stale socket left by a
  crash is replaced on the next launch.
- The install action leaves an existing Rakudo `raku` untouched.
- A release build passes signing and notarization with `raku-cli` included.

### Phase 2: `raku send`

- **CLI**: the `send` command, project arguments, stdin rules, output, and
  exit codes.
- **Desktop**: project matching, waiting for provider detection, validation,
  background task creation, and submission.

**Done when**

- `raku send` from a project subdirectory starts a task without changing the
  selected task, the composer draft, or the focused app.
- The same holds from a cold start, including the first task's provider being
  found.
- With no `--mode`, the task runs in Full Access even when the app last used
  another mode. `--mode ask` runs in Ask. Neither changes what the app's own
  next task uses.
- `--provider` without `--model` does not carry over the other provider's
  model.
- Unknown and ambiguous projects, disabled or missing providers, unsupported
  modes, and `/compact` all fail without creating a task.
- Sending the same `requestId` twice yields one task.
- A provider that fails to start leaves a task that shows the prompt and the
  error.
- `git diff | raku send "review"` includes the diff, and an open but silent
  stdin does not hang.
- The UI stays responsive while requests arrive. No filesystem, socket, or
  provider work runs on the UI thread.

**Tests.** Cover project matching, mode and provider validation, model reset,
and request deduplication as unit tests in the desktop crate. Cover argument
parsing, prompt assembly, and exit codes in `raku-cli`. Test the socket's stale,
in-use, and oversized-request cases against a temporary path.

---

## 5. Security

- **The boundary is the macOS user.** The socket is mode `0600`, and Desktop
  also checks the peer with `getpeereid`, since Release's data directory is
  readable by other users. Web pages cannot open a Unix socket.
- **Accepted risk: Full Access by default.** Any process running as the user
  can start an unsupervised Full Access task, including an agent that Raku is
  running in Ask mode and that is allowed to run `raku send`. This keeps the
  CLI consistent with the app's own default. `raku send` always prints the
  mode, and the task is visible in the sidebar.
- **The socket exposes no other capability.** It cannot answer permission
  prompts, change settings, read transcripts, or drive the browser and
  terminal surfaces.

---

## 6. Later, if needed

None of these requires redesigning the above. They add commands to the same
socket.

- `raku send --session <ID>` to continue a task.
- `raku send --wait` to stream the reply and exit with the turn's result.
- `raku send --worktree`. A failed worktree currently removes the message and
  returns it to the composer only if the task is selected, so a background task
  would lose its prompt. Fix that first.
- `raku tasks list`, `search`, and `export`, and `raku usage`.

Running without Desktop is a separate project. It would need a daemon that
several clients share and that builds and saves transcripts itself. Desktop
does that work today.
