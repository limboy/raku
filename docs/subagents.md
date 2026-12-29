# Subagents

**Status: phases 1–3 implemented** — Pi, Claude Code, Codex, and Antigravity tasks
delegate in the foreground or background, resume subagents, and launch them
with `/agent`; reports reach the task as notices. Sections marked *Unverified* must be probed
against the real CLIs before the code that depends on them is written.

A subagent is a child agent that a task's main agent delegates a piece of work
to. It runs in its own context window and hands back a final report, so the
parent spends tokens on the conclusion rather than on the search that produced
it.

The design borrows from OpenCode's subagent system, where a subagent is a
first-class child session rather than an in-memory coroutine. It departs from
OpenCode where Raku's architecture differs; see
[Why the app orchestrates](#why-the-app-orchestrates).

## Scope

- **Every provider gets Raku's `subagent` tool**: Pi through a bundled
  extension, Claude Code through an in-process MCP server, Codex as a dynamic
  tool, and Antigravity through a per-runtime loopback HTTP MCP server. See
  [Phase 3 bridge](#phase-3-bridge).
- **Claude Code and Codex keep their native subagents too.** They surface as
  `BackgroundWorkKind::Subagent` through
  [driver/claude.rs](../crates/raku-core/src/driver/claude.rs) and
  [driver/codex.rs](../crates/raku-core/src/driver/codex.rs). Raku's agents
  differ in running on any configured provider and model.
- **A subagent may run on another provider than its task**, as its agent's
  settings say: a Claude Code task can delegate to a cheap Pi model.

## Why the app orchestrates

OpenCode keeps subagent jobs in its server so they survive a client restart.
That does not carry over:

- **The daemon dies with the app.** `raku-daemon` is launched with
  `--parent-pid` and shuts down when the app exits, so there is no UI-less
  period for a job to survive.
- **The daemon does not build transcripts.** It owns provider processes and
  persistence. Turns, messages and the follow-up queue are assembled in the app
  by `handle_driver_event` ([src/app/streaming.rs](../src/app/streaming.rs)) and
  then saved.

So the app orchestrates subagents, exactly as it does side chats, and the
daemon gains only a thin tool bridge. A daemon-owned job system would require
moving the whole transcript reducer into `raku-core` first, for no
user-visible gain. Revisit this if the daemon ever outlives the app.

## Model

A subagent is a hidden child `AgentSession`, the same pattern as
[side chats](side-chat.md):

```rust
pub struct SubagentOrigin {
    parent_session_id: Uuid,
    call_id: Option<String>, // the parent's tool call id = its activity source_id
    agent: String,           // "general" | custom
    description: String,     // 3–5 word label from the model
    read_only: bool,         // launched under the read-only execution policy
    delivered: bool,         // result handed to the parent exactly once
    scheduled_run: Option<Uuid>, // the scheduled run that delegated, if one did
}
// AgentSession.subagent: Option<SubagentOrigin>
```

- **Persistence.** The origin is stored in a nullable `sessions.subagent` JSON
  column, so a list-only startup knows which sessions are subagents before
  hydration.
- **Hidden from task lists.** `AgentSession::is_listed_task` excludes
  subagents, as it does side chats.
- **No task side effects.** A subagent creates no git checkpoints, completion
  notifications, unread markers or provider titles. Its title is its
  `description`. The parent's turn checkpoint covers the child's edits.
- **Workspace.** The child runs in the parent's workspace and never creates a
  worktree of its own.
- **Deletion.** Deleting a task deletes its subagents.
- **Lookups.** Raku keeps a parent → subagents and a (parent, call id) →
  subagent index ([src/app/subagents.rs](../src/app/subagents.rs)), rebuilt
  only when subagents are created or deleted, never per frame.

## Tool

```text
subagent({ agent, description, prompt, background?, session_id? })
```

| Field | Meaning |
| --- | --- |
| `agent` | Which agent to run. The tool description lists the available ones as `- id: description`. |
| `description` | Short label shown in the UI. |
| `prompt` | The task. A fresh child's prompt is prefixed with a line saying it is a subagent spawned by another session. |
| `session_id` | Continue an existing child instead of starting one. Rejected unless that child belongs to the calling parent. |
| `background` | Return immediately and deliver the result later. |

The model-visible result is:

```xml
<subagent session_id="…" state="completed">
…the child's final assistant message…
</subagent>
```

`state` is `running`, `completed`, `failed`, `cancelled`, `interrupted` or
`rejected` (the call could not run: an unknown agent, an unknown or foreign
`session_id`, an empty prompt, too many live subagents). `running` and
`completed` are successful tool results; anything else is reported to the
model as a failed tool call. A `running` result tells the model the subagent
is working in the background, that its report will arrive as a message, and
that it must not sleep, poll or duplicate the work.

A report too long to hand over whole arrives as its start and end; see
[Report length](#report-length).

## Triggering

A subagent starts in one of four ways. The first two need no UI at all.

| Trigger | What happens | Phase |
| --- | --- | --- |
| The model decides | The agent calls `subagent` on its own when the tool description fits the task. | 1 |
| The user asks in prose | "Use a subagent to find every caller of X." The model makes the call. | 1 |
| `@agent` in the composer | Typing `@` offers the available agents beside files in the existing autocomplete. The chosen agent becomes a chip, and the prompt is sent with an instruction to delegate to it. The model still makes the call, so the result returns to it in the same turn. | 1 |
| `/agent <task>` | Launches a background child directly, with no parent model turn. The result arrives through background completion delivery. Works while the parent is busy, for any parent provider. A project, user or provider command of the same name wins over the agent. | 2 |

`agent` here is the name of any enabled agent from
[Settings → Subagents](#custom-agents): with agents named `explore` and
`reviewer`, the composer offers `@explore`, `@reviewer`, `/explore` and
`/reviewer`. Several `@agent` chips may appear in one prompt.

`/agent` commands are listed in the command palette and the slash-command
autocomplete, so every trigger is reachable from the keyboard.

`@agent` needs the parent's model to make the tool call; every provider now
has the tool. `/agent` does not: the app launches the child itself and
delivers the result as a message. Neither is offered in a side chat or a
subagent.

## Bridge

A tool call is a request the app answers, following the existing
`Permission` → `Respond` pattern. It travels **in-band, over the RPC stdio Raku
already holds** — no socket, port or token:

1. A bundled Pi extension ([resources/pi/subagent.ts](../resources/pi/subagent.ts))
   registers the tool. Its `execute` opens an extension `input` dialog titled
   `raku:subagent` whose placeholder is the call as JSON. Pi's RPC mode forwards
   that to the host as an `extension_ui_request` and waits for the answer.
2. The Pi driver recognizes the title and emits
   `DriverEvent::SubagentRequested` instead of auto-cancelling the dialog, as it
   does every other extension prompt.
3. The app queues the request and, once the drain has put every runtime back,
   creates the child, submits the prompt, and when the child's turn settles
   sends `Command::RespondSubagent { request_id, result }`.
4. The driver writes `extension_ui_response { id, value }`; the dialog resolves
   and the tool returns the result to the model.

The dialog has no timeout. The tool's `AbortSignal` resolves it early when the
parent is stopped, and the app stops the child when it sees the parent is no
longer waiting. `executionMode: "parallel"` lets several calls run at once. The
agents on offer reach the extension through `RAKU_SUBAGENTS` (a JSON list of
`{name, description}`), and a runtime without agents, a side chat, or a
subagent itself gets no extension. The event and command are protocol
version 19.

Verified against Pi 1.5.2 by `pi_subagent_call_against_the_real_rpc`
(`cargo test -p raku-core pi_subagent -- --ignored`): the model called the
tool, received the answer, and used it in its reply.

## Agents

| Agent | Access | Model |
| --- | --- | --- |
| `general` | The parent's access mode, never wider | The parent's provider and model |

`general` is the only built-in. An earlier `explore` built-in was retired: a
stored copy still marked built in is dropped when settings load
(`normalize_subagents`), while an agent the user made under that name stays.

When the agent's provider cannot run under the task's access mode — Pi offers
only Full access, so it cannot honour a Supervised task — the child launches
read-only rather than in a mode its provider does support, which could be
wider (`subagent_access` in [src/app/subagents.rs](../src/app/subagents.rs)).
Its panel header shows the read-only badge.

Access is deliberately coarse. Pi has no permission system, so an OpenCode
style rule engine has nothing to enforce against; the launch-time tool
allowlist is the real boundary on every provider.

### Custom agents

**Settings → Subagents** lists the agents and lets the user add, edit, reorder
and delete them. `general` can be edited or disabled but not deleted, and it
always stays first. The others are reordered by dragging the grip at the
start of their row, or from the keyboard by focusing the grip and pressing
↑/↓ (the editor's Move up / Move down buttons do the same).
Each agent has:

| Field | Notes |
| --- | --- |
| Name | Lowercase, unique, no spaces. It is what the user types after `@` or `/` and what the model passes as `agent`. |
| Description | One line telling the model when to pick this agent. Shown in the tool description and in autocomplete. |
| Provider and model | Any installed provider that can run subagents. Agents with none saved, including the built-ins on first launch, take the provider new tasks start on, or the first enabled one that can run subagents. A child may run on a different provider than its parent. |
| Reasoning | Options come from the selected model, as in the side-chat settings. |
| Access | Read-only, or "Read & write", which runs under the parent's mode. Never wider than the parent's mode. |
| Instructions | Optional system prompt for the child. |

Agents are stored with the app settings, beside the side-chat settings in
[persistence.rs](../crates/raku-client/src/persistence.rs), and are global to
all projects. The app sends the enabled list to the bridge when a runtime
starts and again when the list changes, so the tool description and the
composer autocomplete always agree.

**Writing a description with AI.** An agent without a description is marked in
the list, because the delegating model cannot tell when to pick it. The
sparkle button in the field writes one in place with the
[text generation model](../src/app/text_generation.rs), from whatever the
field holds: nothing, a few rough words, or a description to improve. Pressing
it again stops, and so does typing. An undo button restores the previous text
until the new one is edited; ⌘Z does the same
([description_draft.rs](../src/app/subagents/description_draft.rs),
[agent_description.rs](../crates/raku-core/src/agent_description.rs)). It reads:

- the field's text, the instructions, access, and the labels of up to 12
  earlier delegations to the agent. These decide its role.
- the model's blurb in the provider's own catalog (`ProviderModel::description`,
  from Codex and Claude Code), and its entry in OpenRouter's public model list.
  These only add strengths and limits.
- the other enabled agents' descriptions, so the new one can differ from them.

The daemon downloads OpenRouter's whole list without a key, keeps it for an
hour, and searches it locally, so the request never names the agent or model.
A model matches by id or name, ignoring punctuation; no match or more than one
means no listing is used rather than a guess, and the undo button's tooltip
names the listing that was. With nothing but a name to go on, the user is asked
for a few words instead. After an agent's model changes, a warning icon asks
the user to check the description written for the old one.

An agent whose provider is missing or disabled stays in the list, marked
unavailable with an icon and text, and is left out of the tool description and
autocomplete.

Per-project agents as Markdown files with frontmatter are a possible later
addition; Settings is the only source for now.

## Limits

- **Depth 1.** A child is launched without the subagent extension, so it
  cannot spawn children of its own. The limit is structural, not a prompt
  instruction.
- **Concurrency.** At most 4 live children per parent. A further call returns
  an error result the model can act on.
- **No user questions.** A child's user-input request is declined
  automatically, telling it to decide for itself or report back. A background
  child must never hang on a card the user is not looking at.
- **Approvals.** A child's permission request stays on the child's runtime
  and is answered from its task: the task's approval card shows it, labelled
  with the subagent, oldest request first
  ([approvals.rs](../src/app/approvals.rs)). The task's sidebar row shows
  Waiting meanwhile.

## Report length

A report is sent again with every later request of its task until the task
compacts, so a long one keeps costing. Two measures hold it down:

- **The child is asked to be brief.** Its instructions ask it to lead with the
  answer, stay under about 400 words unless the task asks for more, and point
  to code by path and line instead of quoting it.
- **A long report goes to a file.** Above 8,000 characters, the daemon writes
  it to `.raku/reports/<child>-<turn>.md` in the child's workspace. The model
  gets about the first 2,000 and last 1,000 characters, cut between lines
  where possible, around a note with the omitted size and the file's path.

The file sits in the workspace because every provider can read there in every
access mode. `.raku/reports` holds a `.gitignore` of `*`, so its files stay out
of status, commits and checkpoints, and a rewind's `git clean` leaves them. The
daemon refuses a symlinked `.raku` or `reports`, and a `.gitignore` there with
any other content, which it also never deletes
([subagent_report.rs](../crates/raku-core/src/subagent_report.rs)).

The write runs off the UI thread. Until it finishes, the call stays pending
and its turn open, and a message sent to the child queues (see
[Messages from the user](#lifecycle)). If the write fails, the model gets the whole report.

The file is only a copy: the subagent panel shows the full report from the
child's own session. The daemon deletes a child's files when it removes the
child, because only its stored session is sure to name the worktree. A child
removed while its report is written leaves none behind. Files stay behind when
a task moves to another project.

## Lifecycle

- **Foreground (default).** The tool call blocks until the child's turn
  settles. Stopping the parent cancels its foreground children.
- **Background.** `background: true` answers the call with `running` at
  once and launches the child; `/agent` launches one with no call at all.
- **Promotion on steer.** When the user steers, or presses Enter in, a task
  whose model is blocked on subagent calls, the app answers those calls with
  `running` and steers the message in. The children continue in the
  background and the model responds to the user at once. Enter steers rather
  than queues here, as it does for a parked task: a queued message would wait
  on the very calls it should interrupt.
- **Delivery.** A background tool call belongs to the turn that launched
  it. Raku steers its report into that turn when the provider accepts live
  input. If the provider finishes first, the task waits in Background with
  its turn and checkpoint open. If a report arrives first and steering is
  unavailable or rejected, Raku holds it until the provider finishes.
  Once all outstanding reports are in, one prompt resumes the idle provider.
  A user steer can wake it earlier. Only the final reply settles the turn,
  sends a completion notification and drains queued follow-ups. Rewind and
  fork count the extra native prompts in that turn.
- **Stop.** A background child can keep running after its task stops. Its
  report remains in the child panel and cannot restart a stopped or failed
  turn. The work menu and the child's panel can stop the child directly. Its
  task then gets `cancelled` with everything the child had written in that
  run, marked as incomplete; [Report length](#report-length) applies to it
  too.
- **Direct commands.** An independent `/agent` command does not hold a task
  open. Its report steers into a running turn or wakes a waiting one like
  user input. If that steer is rejected, the report joins the follow-up
  queue. When the task is idle, the report can start a turn.
- **Resume.** `session_id` continues a child of the same task with its
  context. An idle child takes the prompt as a new turn, tracked like a fresh
  call (foreground or background). A running background child is steered and
  the call answered `running`; its pending report covers both and now belongs
  to the steering turn, which waits for it. Any other busy child is rejected.
- **Messages from the user.** A message sent in the child's panel is steered
  into its turn. One sent while the child is still starting waits in the queue
  and is steered in once that turn runs; if the start is stopped or fails, it
  stays in the queue. If the provider cannot steer, or the
  steer comes too late, it stays queued and runs only after the child's report
  is handed over; its answer stays in the panel. The report quotes what the
  user steered in, so the model does not take a change of course for a
  mistake. When the child writes nothing after a steer, its reply before the
  steer is the report. A steer from the task's own model that comes too late
  runs before the report is handed over, which then covers both runs. When a
  child finishes while the provider has not yet said what became of such a
  steer, the report waits for that answer.
- **App quit mid-run.** The parent's Pi process, and with it any blocked call,
  ends with the app; on relaunch a child's turn is marked interrupted like any
  orphaned runtime. Nothing is delivered for it yet: reporting
  `state="interrupted"` once on relaunch is still open (see
  [Open](#open)).

## UI

- **Transcript row.** The `subagent` tool row reads `agent · description` and
  carries an open button (panel icon, Tab-focusable, Enter/Space) once the
  child exists. The row and group heading both show Running while the
  child is active, even after the provider's tool call returns. In place of
  the word Running, the row names the child's current action ("Reading
  theme.rs", "Needs approval") when there is one, and always shows the time
  its turn has taken. Once settled it shows how long the run took, kept in
  `SubagentOrigin` because an unopened child has no turns loaded after a
  relaunch. Every call that continues a child gets a row like this too
  (`SubagentOrigin::resumed_calls`): each opens the child, but shows only its
  own run. A call that steers a running child shares that run. Background
  reports appear as compact notices. Within the delegating turn, each
  notice folds with the interim commentary and stays out of navigation and
  the copied answer.
- **Result.** Once the child settles, the row gains a disclosure that expands
  the child's final report in place, rendered as Markdown and collapsed by
  default. It is the same text the parent's model received. Space toggles it;
  a failed child shows its error there instead, and a stopped one what it had
  written. A background
  report is read from its notice's open button.
- **Right panel.** The open button shows the child in the side chat's surface
  (`RightPanelSurface::SideChat`, with a bot tab icon), reusing its
  virtualized transcript. A subagent's rows interleave its tool calls with its
  messages. A header shows status (icon and word), agent, provider and model,
  and read-only access; the composer's Stop button stops the child, which
  answers the parent's call as `cancelled`. While the child runs, the composer
  steers it. Escape returns focus to the main composer.
- **Work menu.** The header's work menu lists the task's subagents under
  **Agents**, beside the provider's own, newest first: title, status (icon and
  word) and a Stop button. A running subagent counts toward the agent badge on
  its trigger. Clicking a row opens the subagent's panel; Stop stops the
  child: a blocked call is answered `cancelled`, and a background child
  delivers a `cancelled` notice. Background subagents are listed and counted
  like any other.
- **Usage.** Child tokens stay out of the parent's context meter and show on
  the child's header.

Everything the row, notice and header draw comes from sessions already in
memory; the notice's prefix check rejects every other message before parsing.
The row's action and time cause no frames of their own: the child's events
already repaint at the stream cadence, and the one-second wake for running
turns covers the time. The row keeps its fixed height, so nothing is
remeasured. `subagent_row_cost` measures what a row costs a frame.
See [performance.md](performance.md).

## Phases

1. **Pi foreground.** Origin column and migration, bridge, extension, the
   settings page with built-in and custom agents, `@agent` in the composer,
   transcript row, right-panel viewer, Stop.
2. **Background.** Promotion on steer, completion delivery, resume, Background
   Work projection, `/agent` direct launch.
3. **Reach.** Claude Code and Codex tasks get the tool and `@agent` through
   the in-band bridges.

## Open

- Reporting `state="interrupted"` once to a task whose subagent was cut off by
  quitting Raku. Delivering it unasked on launch would start a paid turn, so
  it needs a quieter shape — likely a queued notice the user sends.
- Elapsed time in the subagent panel header.
- `@agent` is plain text, not a chip.

## MCP call limits

Phase 3 exposes the `subagent` tool to Claude Code and Codex as an MCP server,
so a foreground call lasts only as long as the CLI lets an MCP tool call
block. Probed on 2026-11-11 against Claude Code 2.1.316 and codex-cli 0.166.0
with a stdio MCP server whose tool waits a given time, called from `claude -p`
and `codex exec` (Codex with approvals bypassed, as Raku's Full access runs
it; under approval policy `never` it refuses MCP calls that need approval).

| | Claude Code | Codex |
| --- | --- | --- |
| Limit | **Idle** timeout: 1800 s with neither a response nor a progress notification | **Total** timeout: 300 s |
| Progress notifications | Reset the idle timer: a 90 s call under a 30 s limit completed with a notification every 10 s, and aborted at 30 s without | Ignored: a 330 s call with a notification every 10 s still timed out at 300 s |
| Raise it | Per-server `timeout` (ms) in the MCP config, or `CLAUDE_CODE_MCP_TOOL_IDLE_TIMEOUT` (ms, 0 disables) | Per-server `tool_timeout_sec`: a 330 s call completed with it at 600 |
| On expiry | Tool error: `MCP server "probe" tool "wait" sent no response or progress for 1800s; aborting` | Tool error: `timed out awaiting tools/call after 300s`, and the server receives `notifications/cancelled` (`MCP response future dropped`) |
| Progress token | Sent on every call | Sent on every call |

Measured: Claude Code completed 70, 330 and 660 s silent calls and aborted a
1800 s one; Codex completed 70 and 90 s calls on its defaults and aborted 330,
660 and 1800 s ones at exactly 300 s.

These limits apply to an MCP server the CLI spawns. Phase 3 does not spawn
one: both CLIs can carry the tool over the connection Raku already holds,
which removes the subprocess, the socket and its token, and — as measured
below — the timeouts.

## Phase 3 bridge

Each provider gets the `subagent` tool in-band, the way Pi's extension dialog
already works. Probed on 2026-11-11 through each CLI's own session protocol.

### Claude Code: an in-process MCP server

The Agent SDK's in-process MCP servers are part of the stream-json control
protocol Raku already speaks:

1. Raku launches with `--mcp-config '{"mcpServers":{"raku":{"type":"sdk","name":"raku"}}}'`
   and `--allowedTools mcp__raku__subagent`, and writes an `initialize` control
   request naming `sdkMcpServers: ["raku"]` before the first prompt.
2. The CLI's MCP client talks to the server through `control_request`s with
   `subtype: "mcp_message"` (`server_name`, `message`); Raku answers each with
   a `control_response` whose `response` is `{mcp_response: <JSON-RPC>}`. It
   answers `initialize`, `tools/list` (the `subagent` tool, listing the
   agents) and `tools/call`.
3. A `tools/call` carries the tool use id in `_meta["claudecode/toolUseId"]`
   and becomes `SubagentRequested`; `respond_subagent` answers it with
   `{content: [text], isError}`.

Measured: a 60 s silent call completed under a 30 s
`CLAUDE_CODE_MCP_TOOL_IDLE_TIMEOUT`, so the idle limit that cut the stdio
server off does not apply here; a per-server `timeout` of 30 s did not stop a
60 s call either. A 1900 s call completed both silent and with progress
notifications, past the 1800 s at which the stdio server was aborted. No
heartbeat is needed.

MCP tools otherwise wait behind Claude Code's tool search, and the model
reaches for its built-in `Agent` tool first — asked to delegate to `explore`,
it ran its own Explore subagent. The tool is listed with
`_meta: {"anthropic/alwaysLoad": true}`, and its description says these agents
are Raku's, not a built-in agent tool, and that `@name` means this tool. With
both, `@explore …` reached Raku's tool in Supervised mode without a prompt.

Claude Code runs an MCP tool alongside the other calls in the same message
only when the tool is concurrency-safe, which for an external server means
`annotations.readOnlyHint`. Without it, two `subagent` calls in one message
ran one after the other: the second child started only once the first had
reported back. The tool is listed as read-only. The call itself writes
nothing. Each child enforces its own access mode, which is never wider than
the task's.

### Codex: a dynamic tool

`codex app-server` takes client-implemented tools (experimental API):

1. `thread/start` declares `dynamicTools: [{type: "function", name: "subagent",
   description, inputSchema}]`.
2. A call arrives as the server request `item/tool/call`
   (`threadId`, `turnId`, `callId`, `tool`, `arguments`) and becomes
   `SubagentRequested`; Raku answers the request with
   `{contentItems: [{type: "inputText", text}], success}`.
3. The transcript sees `item/started` / `item/completed` of type
   `dynamicToolCall`, whose `id` equals the request's `callId`.

Measured: a 330 s call completed, past the 300 s MCP limit. The declaration is
stored with the thread: after `thread/resume` in a new process the tool was
still there and called. Approval policy `never` does not block it.

Two things to handle:

- **Names collide with code mode.** Codex's code mode exposes its own `wait`;
  a dynamic tool named `wait` was never offered to the model. `subagent` does
  not collide, but the name is checked against the live tool list in the live
  test.
- **The tool list is fixed at `thread/start`.** `thread/resume` ignores
  `dynamicTools`, and its `developerInstructions` do not replace the
  originals (both probed: a resumed model still named the agent it started
  with), and `thread/settings/update` changes neither. So:
  - Every task's thread declares the tool, even while no agent is enabled
    (`SubagentLaunch::delegates`), so enabling one later never leaves a
    thread without it. Only threads started before this change lack it.
  - A runtime that resumes a thread sends the current agents with its first
    prompt, as a hidden input item marked `[[raku-subagents]]`
    (`subagent_agents_note`). It is dropped from imported history. Verified
    live: a thread started with no agents, resumed with `beta` enabled, and
    asked to delegate without naming an agent, chose `beta`.
  - The tool's description says its list may be out of date, that an agent
    named with `@name` exists even if unlisted, and that a later note
    replaces the list. Raku checks every call against the current settings.
- **Code mode polls.** While a long call is pending, the model in code mode
  polls it with its built-in `wait`, writing a line each time. The tool
  description asks it to wait quietly.

### Antigravity: a loopback HTTP MCP server

`agy acp` (verified on v1.5.27) advertises `mcpCapabilities.http: true` and
connects to HTTP MCP servers passed in `mcpServers` on `session/new`,
`session/resume`, and `session/load`:

1. Each delegating `AgyDriver` binds a per-runtime streamable-HTTP endpoint on
   `127.0.0.1:0` ([driver/agy_mcp.rs](../crates/raku-core/src/driver/agy_mcp.rs))
   guarded by a random bearer token handed only to that `agy` process.
2. By default `agy` 1.5.26+ loads client MCP servers lazily through
   `call_mcp_tool`, so Raku opts `raku`/`subagent` into eager native tool
   declarations via `_meta: {"antigravity/alwaysLoad": true}` in `tools/list`
   and `_meta.antigravity.eagerMcpServers: ["raku"]` on session open. The model
   gets `mcp_raku_subagent` with its full JSON Schema directly without
   duplicating the description in `systemPrompt.append` (older `agy` binaries
   without `mcpCapabilities.http` fall back to appending the `call_mcp_tool`
   prose instructions).
3. Because MCP `tools/call` carries no ACP `toolCallId`, the driver records
   each `mcp_raku_subagent` (including collision-disambiguated names) or
   `call_mcp_tool` (`ServerName: "raku"`, `ToolName: "subagent"`) announced
   over ACP and matches the HTTP call by arguments (stripping `agy`'s
   `toolSummary` metadata) so the child links to its transcript row. Permission
   requests for `raku`/`subagent` are auto-approved in supervised modes (just
   like Claude Code's `--allowedTools mcp__raku__subagent`); each child still
   enforces its own access mode.
4. **3-minute MCP deadline.** Measured against `agy` v1.5.27: `call_mcp_tool`
   enforces a hard 3m0s total timeout (`context deadline exceeded`) that
   ignores `timeout` / `_meta` on ACP `mcpServers` entries and ignores SSE
   `notifications/progress`. Raku therefore promotes a still-blocking
   Antigravity foreground subagent to the background at 165 s, returning
   `state="running"` before the cutoff so the child finishes and delivers its
   report within the original turn.
5. `agy` executes multiple `call_mcp_tool` calls in one turn sequentially even
   with `readOnlyHint: true`; background calls still run concurrently.

### Shared

- Every bridge answers with the same `<subagent …>` result text, and reports
  every `state` but `running` and `completed` as a failed call.
- Foreground stays the default on all providers (Antigravity promotes calls
  still running at 165 s to the background before its 3-minute MCP limit).
- A subagent never gets the tool (depth 1), and neither does a side chat or a
  read-only launch. A read & write scheduled run does, although it launches as
  a child otherwise; see
  [scheduled-tasks.md](scheduled-tasks.md#subagents).
- Every provider learns its agents when its runtime starts. Saving an agent
  edit releases every idle task runtime (the idle sweep's rule: no turn, no
  live background work, no subagents running for it), so the next prompt
  starts one with the current list. A busy task keeps its runtime until it is
  next released.

