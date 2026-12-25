# Provider integrations

How Raku talks to each coding agent: the process it launches, the wire protocol
it speaks, how long that process lives, and what has to be emulated because the
CLI does not offer it.

How each of them names a session — which are read from the provider, which are
polled off disk, and the one Raku generates itself — is in
[titles.md](titles.md).

Every provider is reached through the same driver abstraction in
[driver/mod.rs](../crates/raku-core/src/driver/mod.rs). There are four
transport implementations behind four providers, and **every one of them holds a
session that spans the whole conversation**:

| Transport | File | Providers |
| --- | --- | --- |
| Codex app-server (JSON-RPC over stdio) | [driver/codex.rs](../crates/raku-core/src/driver/codex.rs) | Codex CLI |
| Pi RPC mode (NDJSON request/response over stdio) | [driver/pi.rs](../crates/raku-core/src/driver/pi.rs) | Pi |
| Claude streaming-input session (NDJSON over stdio) | [driver/claude.rs](../crates/raku-core/src/driver/claude.rs) | Claude Code |
| Antigravity ACP (JSON-RPC over stdio) | [driver/agy.rs](../crates/raku-core/src/driver/agy.rs) | Antigravity |

## The driver contract

`driver::start(provider, DriverStartOptions, Sender<DriverEvent>)` returns a
`DriverHandle`. The UI never touches a process: it sends commands through
`DriverControl` and receives `DriverEvent`s on a `crossbeam` channel that the
frame loop drains.

Inputs ([driver/mod.rs:67](../crates/raku-core/src/driver/mod.rs#L79)):

```rust
pub struct DriverStartOptions {
    binary, cwd, mode,
    model, reasoning_effort, service_tier,
    provider_cursor,
}
```

Outputs ([model.rs:973](../crates/raku-core/src/model.rs)): `Connected`,
`AvailableCommands`, `TurnStarted`, `TextDelta`, `ReasoningDelta`, `Activity`,
`RichActivity`, `Permission`, `SteerAccepted`, `SteerRejected`,
`TurnFinished`, `Error`, `ProcessExited`.

A transport that can inject a user message into the *running* turn advertises
it through `DriverControl::capabilities().steer` and delivers it with `steer`; the
outcome comes back asynchronously as `SteerAccepted` or `SteerRejected`. When
steering is unsupported, refused, or the session is still connecting, the app
falls back to its own follow-up queue — the message stays visible above the
composer and starts a fresh turn once the current one settles.

Every driver normalizes its tool events into one `ActivityItem`
(`Reasoning | Command | FileChange | Search | Plan | Tool`) via
[driver/activity.rs](../crates/raku-core/src/driver/activity.rs), so the transcript renders
provider-agnostic rows. Tool titles prefer a `title` argument when the tool
supplies one, then fall back to the command, the query, or a de-camel-cased
tool name.

### Capability ownership

[capabilities.rs](../crates/raku-protocol/src/capabilities.rs) separates three
sources of truth:

- `ProviderKind::capabilities()` is the exhaustive declaration of Raku's
  provider-level support: interactive access modes, conversation actions,
  compaction, model discovery, goals, plan mode, read-only side chats (`side_chat`),
  subagent child execution (`subagent_target`), and sessionless one-shot text
  generation (`text_generation`).
  UI visibility, command discovery and daemon validation read this declaration.
- `ProviderModel` describes model-specific reasoning efforts, service tiers and
  context windows discovered from the provider. An empty option list hides its
  control; provider capabilities do not duplicate these model options.
- `DriverControl::capabilities()` returns `RuntimeCapabilities` for the live
  transport. Start and attach responses carry this snapshot as `capabilities`,
  including `steer`; clients never infer runtime support from a provider id.
  This wire shape is protocol version 15.

All lookups read in-memory data. Declaring conversation rollback/fork means
Raku offers the action, including native session helpers; it does not promise
the transport itself can perform it.

The access menu lists only the provider's supported modes. A mode inherited
from another provider or restored from disk is preserved: if incompatible, the
chip marks it unavailable and sending explains the supported choices before
consuming the draft. The daemon also validates starts before replacing a live
runtime and rejects unsupported options/commands before delivery. Review
subtasks use their own execution policy, so Pi's read-only tool
allowlist remains available independently of their interactive access modes.
Rewind-and-resend validates the selected interactive mode before changing
history or Git. Pure history forks may borrow a supported launch mode in a
temporary transport; that transport is closed when the operation ends, and
the source and forked tasks keep their selected interactive mode.

### Context compaction

Compaction belongs to the provider's native session. Raku offers a manual
`/compact` command, a usage-panel action, and a command-palette action for
Codex, Claude Code, and Pi. Pi and Claude accept optional focus instructions
(`/compact <focus>`; picking `/compact` from the slash popup inserts it so the
focus can be typed, where Codex runs it at once); Codex rejects that argument
instead of silently discarding it.

The driver contract carries `CompactionRequest` and complete
`CompactionUpdated` snapshots. Manual requests use Codex's
`thread/compact/start`, Pi's
`compact` RPC, or Claude's native `/compact` user message. An acknowledgement
is not completion. Codex's `contextCompaction` items,
Pi's compaction events/results (including older
`auto_compaction_*` events), and Claude's status/compact-boundary messages
supply the lifecycle. A failed or disconnected operation terminalizes too.

Each operation has its own stable identity.
Summary deltas accumulate in the driver before it emits a snapshot; tool-output
snapshots keep their replacement semantics. Cold import retains
public compaction metadata at its original message boundary, while excluding
provider-private checkpoints and control state.

Compaction activities have their own transcript blocks and remain visible when
a turn's ordinary work folds. Summary/error detail is collapsed and keyboard
operable. Trigger, duration and token counts appear only when known; estimated
after counts are marked as estimates. The occupancy gauge waits for a measured
usage report instead of presenting a summary estimate or stale pre-compaction
count as current usage. Completed snapshots replay idempotently.

Manual compaction can start an idle/cold runtime without creating a user prompt.
New messages queue while compaction runs. Completion resumes that queue; failure
or Stop retains it for the user. Provider-native compaction turns do not create
conversation turns, completion notifications, or Git checkpoints. Claude command
success without a compact boundary is shown as unconfirmed, with its returned
message preserved; it does not claim the context was reduced. Standalone
compaction stays busy across list-only reloads, and forced cleanup terminalizes
both its transcript row and lifecycle metadata. Provider configuration and
automatic thresholds remain owned by the installed CLI.

### Runtime lifetime in the app

A driver is created lazily per session by `ensure_driver`
([src/app/runtime.rs:927](../src/app/runtime.rs#L1016)) and stored in
`Raku::runtimes` keyed by session id. Runtimes are per session, not per view:
switching sessions in the sidebar does not touch them, so a background session
keeps streaming into its transcript.

A runtime — and with it that session's provider process — is dropped when:

| Trigger | Where |
| --- | --- |
| The user stops a turn, **Codex** | [src/app/sessions.rs:3](../src/app/sessions.rs#L3) |
| The provider changes, or an option changes that the transport cannot apply in session | `apply_session_options`, [src/app/runtime.rs](../src/app/runtime.rs) |
| The session is deleted | [src/app/sessions.rs:178](../src/app/sessions.rs#L178) |
| A rewind or branch leaves the driver on a stale native session | [src/app/runtime.rs](../src/app/runtime.rs) |
| The driver reports `ProcessExited` (the handler returns `false`, so the runtime is not reinserted) | [src/app/streaming.rs:352](../src/app/streaming.rs#L352) |
| Nobody has touched the session for 30 minutes | `reap_idle_sessions`, [src/app/runtime.rs](../src/app/runtime.rs) |
| Raku quits | `cx.quit()` |

Stop drops the runtime for Codex, whose app-server owns its provider process
tree; the next prompt resumes the native thread (`thread/resume`). Every other
provider has a protocol interrupt and keeps its runtime
(`retain_runtime_after_cancel`).

Option changes go through `DriverControl::apply_options`, which returns whether
the transport absorbed the change or wants to be restarted:

| Change | Codex | Pi | Claude | Antigravity |
| --- | --- | --- | --- | --- |
| Model, reasoning effort, service tier | in session — they ride on every `turn/start` | in session — `set_model`, `set_thinking_level` | in session — a `set_model` control request | in session — `session/set_config_option` (`model`, `thought_level`) |
| Plan mode | in session — `collaborationMode` rides on every `turn/start` | not offered | in session — a `set_permission_mode` control request | in session — `session/set_config_option` (`mode`) |
| Access mode | restart | restart | restart | restart |
| Provider | restart | restart | restart | restart |

The permission policy is deliberately excluded even for Codex, which does carry
`approvalPolicy` and `sandboxPolicy` on every `turn/start`: loosening or
tightening what an already-running agent may touch deserves a fresh thread. T3
Code draws the line in the same place — it restarts on `runtimeModeChanged` and
keeps the session only for a model change the adapter declares it can switch.

The idle sweep runs at most every 5 minutes off the existing frame tick and skips
any session with an active turn, so a slow tool call or an unanswered approval is
never reaped out from under the user.

Note what is *not* on the teardown list: finishing a turn. `TurnFinished` leaves
the long-lived processes resident and idle, which is the point of them — until
the idle sweep decides otherwise.

### How the long-lived processes actually die

Two shapes, depending on the transport.

**The stdio drivers — Codex, Pi, Claude, and Antigravity — are never
signalled**.
Termination is by **closing stdin**:

1. The driver is dropped, which sends `CommandMessage::Shutdown` (and drops the
   command `Sender`, so a missed send has the same effect).
2. The writer thread breaks out of its loop and returns, dropping the
   `ChildStdin` it owns.
3. The provider sees EOF on stdin and exits.
4. Its stdout closes, ending the reader thread, and `ProcessExited` is emitted.

So the process is asked to leave by having its input closed, and a provider that
ignored stdin EOF would linger. On quit the same thing happens for free:
`cx.quit()` may not run `Drop`, but the OS closes the descriptors, which is the
identical signal.

Each of these drivers moves its `Child` into a dedicated thread that blocks on
`wait()`, so the process is reaped and a non-zero exit status becomes an `Error`
when stderr has not already explained itself. Rust's `Child::drop` neither kills
nor reaps, so a driver that skipped that thread would leave a zombie for the life
of the app — which Pi did until it was given one.

## At a glance

| | Codex CLI | Pi | Claude Code | Antigravity |
| --- | --- | --- | --- | --- |
| Binary | `codex` | `pi` | `claude` | `agy` |
| Wire protocol | JSON-RPC over stdio | NDJSON RPC over stdio | stream-json over stdio | ACP JSON-RPC over stdio |
| Process spans the whole session | yes | yes | yes | yes |
| Process spawned per turn | no | no | no | no |
| Bidirectional | yes | yes | yes | yes |
| Reasoning stream | yes | yes | yes | yes |
| Interactive approvals | yes | no | yes | yes |
| Mid-turn steering | yes | yes | yes | no |
| Model discovery | yes | yes | yes | yes |
| Restricted to Full access | no | yes | no | no |
| Rewind and branch at a turn | yes | yes | yes | no (MVP) |

Every provider now holds a session across turns. That was not true when this
document was first written: five of the seven spawned a process per prompt, and
everything stateful — resume, rewind, branch, approvals — had to be reconstructed
from a session id, an on-disk transcript, or a side-channel. In each case the CLI
turned out to already serve a session protocol; nobody had looked.

---

## Codex CLI

**Launch** — `codex app-server --stdio`
([driver/codex.rs](../crates/raku-core/src/driver/codex.rs)). Auxiliary
metadata/title/one-shot runs (`codex_session.rs`, `generate_codex_title`,
`text_generation.rs`, `git_commit.rs`) probe CLI flags via
[codex_cli.rs](../crates/raku-core/src/codex_cli.rs) and pass `--ignore-rules`
(for `codex exec`) and repeatable `--disable hooks --disable apps --disable
plugins` when supported, without passing `--ignore-user-config` so custom
provider/gateway config remains intact.

**Protocol** — newline-delimited JSON-RPC over stdio, genuinely bidirectional:
Codex can send Raku requests (approvals, user input, MCP elicitations) and Raku
answers them by id. Three threads: writer (owns stdin and the command queue),
reader (parses stdout), stderr collector; a fourth waits on the process and
emits `ProcessExited`.

**Lifetime** — long-lived: one app-server serves the whole session, staying
resident and idle between turns. Changing `model`, `reasoning_effort`,
`service_tier`, or `plan_mode` on an open thread sends live
`thread/settings/update` and (when mid-turn) `turn/settings/update` RPCs so the
process stays alive; changing `RuntimeMode` still restarts the runtime to apply
fresh `approvalPolicy` / `sandbox` / `approvalsReviewer`. It ends when dropped by
closing stdin, never by a signal. See
[Runtime lifetime in the app](#runtime-lifetime-in-the-app).

**Handshake**

1. `initialize` (id `0`) with `clientInfo` and `capabilities: {experimentalApi: true, requiredHumanApproval: true}`.
2. `initialized`.
3. `thread/start` or `thread/resume` (id `1`) with `cwd`, `approvalPolicy`,
   `sandbox`, `approvalsReviewer`, and optional `model` / `serviceTier`.
   `thread/resume` requests `excludeTurns: true` plus `initialTurnsPage`
   (descending `summary` view) and backfills older turn IDs via
   `thread/turns/list`, falling back to `result.thread.turns[]` on older CLIs.
   `result.instructionSources` populates loaded `AGENTS.md` / instruction rows
   in the Context inspector.

The reply to id `1` carries `result.thread.id` (→ `Connected` with a
`ProviderResumeCursor::Codex`), `result.model`, and turn IDs retained in
chronological order because `thread/fork` needs `lastTurnId` and `thread/revert`
needs `beforeTurnId`.

**Per turn** — `turn/start` with `threadId`, `input: [{type: "text", …}]` plus
native `localImage` and `localAudio` entries for resolved `@path` mentions,
`approvalPolicy`, `approvalsReviewer`, `sandboxPolicy`, and optional `model`,
`effort`, `serviceTier`. Title generation (`generate_codex_title`) and commit
messages default to `gpt-6-luna` (with `allowProviderModelFallback: true` and
`environments: []` for ephemeral title threads).

**Inbound stream** ([driver/codex.rs](../crates/raku-core/src/driver/codex.rs)):

| Method | Becomes |
| --- | --- |
| `turn/started` | `TurnStarted` (records the turn id) |
| `item/agentMessage/delta`, `item/plan/delta` | `TextDelta` |
| `item/completed` with a `plan` item | `TextDelta` if the plan never streamed, then `PlanProposed { request_id: None }` |
| `item/reasoning/summaryTextDelta`, `item/reasoning/textDelta` | `ReasoningDelta` / `ReasoningBlockDelta` |
| `item/started`, `item/completed`, `item/fileChange/patchUpdated`, `item/mcpToolCall/progress` | `RichActivity` (command, patch, web search, plan, MCP tool, `subAgentActivity`, `imageView`, `sleep`, review mode transitions; marks `declined`/`interrupted` as failed) |
| `turn/completed` | `TurnFinished { success: status == "completed" }` with rich `TurnError` details |
| `error`, `mcpServer/startupStatus/updated` (failed) | `Error` (or `ExtensionNotice` when `failureReason == "reauthenticationRequired"`) |
| `hook/completed` (failed/blocked/stopped), `item/autoApprovalReview/completed`, `autoApprovalReview/strictReviewRequired`, `guardianWarning`, `configWarning`, `deprecationNotice`, `modelProvider/authRecovery*`, `model/safetyBuffering/updated` | `ExtensionNotice` |
| `skills/changed` | Refreshes `AvailableCommands` via `skills/list` |
| `thread/settings/updated` | Updates cached `thread_model` |
| `account/rateLimits/updated` | `PlanUsageUpdated` (filters out promotional Spark lanes and scopes non-`codex` buckets for sparse merge) |
| `*requestApproval*` (a request, has an `id`) | `Permission` |
| `mcpServer/elicitation/request`, `item/tool/requestUserInput` | `UserInputRequested` (`isBlocking`, `isOther`, `isSecret`, MCP form/URL) |
| `serverRequest/resolved` | `RequestResolved` (clears resolved approval/question prompts) |

Thread-scoped notifications carry `threadId` filtering so notifications belonging
to other threads on a shared server do not mutate the active session.

**Approvals** — Codex supports command, file change, and scoped additional
permission approvals (`item/permissions/requestApproval` returning granted
`permissions` + `"turn" | "session"` scope). `item/commandExecution/requestApproval`
respects `availableDecisions` (including execpolicy and network policy
amendments) and enforces one-time decisions (`accept` / `decline`) for
`kind: "humanCommand"`. Because JSON-RPC ids are per-peer, the reader only
treats method-less messages as replies to Raku's own requests.

**Cancel** — `turn/interrupt {threadId, turnId}`.

**Image generation** — native `imageGeneration` items become ordered,
standalone image rows. The provider keeps control of model/account capability
and feature enablement. Raku handles both base64 `result` and the newer saved
file output (`fileId` / `savedPath`), copies the bytes into its blob store on
the daemon worker, and sends short references to the desktop. Generation
failures and image quota exhaustion remain visible. Completed images stay
outside folded work and open the attachment preview by click or Enter/Space.
Native history import retains their original message boundaries too. Other
providers can use their own image-generation tools; recognized image tools
share the same image row and output handling.

**Steer** — `turn/steer {threadId, expectedTurnId, input}` (with native
`localImage`/`localAudio` attachments). The RPC response resolves the pending
steer to `SteerAccepted`, or to `SteerRejected` with the CLI's reason when the
expected turn no longer matches — the server-side check that makes Codex the one
provider whose steer cannot race a settling turn.

**Rewind** — `thread/revert {threadId, beforeTurnId}`, in place; the cursor is
unchanged. **Branch** — `thread/fork {threadId, lastTurnId}` returns a new
thread id. Both are synchronous from the UI's perspective: the command carries a
response channel and blocks up to 15 s.

**Citations** — Codex marks web citations with private-use characters
(`U+E200`/`U+E201`/`U+E202`). They are buffered across deltas and rewritten into
markdown links against the `webSearch` results captured earlier in the turn;
unknown markers are dropped. Private control markers never reach the transcript.

**Models, usage & session discovery** — `model/list` paged via `nextCursor`, up
to 32 pages ([model_catalog.rs](../crates/raku-core/src/model_catalog.rs)).
Quota polling prefers `account/rateLimits/read` over app-server (falling back to
`~/.codex/auth.json` + `/wham/usage`). Resume session listing passes
`useStateDbOnly: true` and `excludedThreadIds` (falling back for older CLIs), and
history import paginates `thread/turns/list` (`itemsView: "summary"`) with
`thread/read` fallback.

---

## Pi

Pi speaks an NDJSON request/response protocol over stdio ([pi.rs](../crates/raku-core/src/driver/pi.rs)):

**Launch** — `pi --mode rpc --approve` with `PI_SKIP_VERSION_CHECK=1`.

**Protocol** — NDJSON over stdio, request/response rather than JSON-RPC:
Raku stamps each request with a string id (`raku-<n>`) and Pi answers with
`{"type": "response", "id", "success", "data"}`. Everything else on the stream
is an unsolicited event. Requests are issued synchronously by the writer thread
with a 10 s timeout ([pi.rs](../crates/raku-core/src/driver/pi.rs));
events keep flowing on the reader thread meanwhile. The handshake gets 30 s
instead: the agent does not answer at all until it has finished loading its
extensions, resources and — when model networking is on — its model catalog,
which Pi itself budgets 15 s for, so the live-process timeout there would fail
a session that was merely slow to start.

**Lifetime** — long-lived, and unlike Codex it survives Stop: cancelling sends
`abort` over the existing connection. It ends when the runtime is dropped, by
stdin EOF; nothing reaps it afterwards.

**Handshake** — `get_state` → optional `switch_session {sessionPath}` when
resuming → `set_model {provider, modelId}` → `set_thinking_level {level}` →
`get_state`. The final state supplies `/data/sessionId` and `/data/sessionFile`;
both go into the cursor, and resume needs the **file path**, not just the id.

**Per turn** — `{"type": "prompt", "message": …}`. When the active model's
`input` lists `"image"` (read from `get_state`'s `data.model` at the handshake
and after a rewind, and from `set_model`'s `data` on a switch), every
attached image the message `@`-mentions also rides along as native
`images: [{type, data, mimeType}]`, read and base64-encoded on the writer
thread ([prompt_images.rs](../crates/raku-core/src/driver/prompt_images.rs):
10 MiB per image, 10 images and 20 MiB per request). The `@path` text stays
in the message either way. A text-only model gets none: Pi would accept them
and the provider would silently drop them.

**Session cost** — `get_session_stats` reports `data.cost`, Pi's USD estimate
priced from its own model table. Raku re-reads it after every terminal
`agent_settled`, after compaction and a rewind, and at the handshake, and
sends it as `SessionCostUpdated`; the usage panel (`⌘U`) shows it labelled as
an estimate and hides it at zero. Pi prices subscription (OAuth) routes at
list price too, which is why the label says so.

**Inbound stream** ([pi.rs](../crates/raku-core/src/driver/pi.rs)):

| Event | Becomes |
| --- | --- |
| `agent_start`, `turn_start` | `TurnStarted` (once per run) |
| `message_update` → `text_delta` / `thinking_delta` | `TextDelta` / `ReasoningDelta` |
| `message_end` | fallback text/thinking when no delta was streamed |
| `tool_execution_start` / `_update` / `_end` | `RichActivity` |
| `auto_retry_end` | clears or sets the failure flag |
| `agent_settled` | `TurnFinished`, then resets stream state; also refreshes session cost and withdraws any steer still queued |
| `queue_update` | a shrinking `steering` count delivers that many waiting steers, oldest first, as `SteerAccepted` |
| `extension_ui_request` dialogs | Raku's `subagent` and `ask_user_question` extensions, and any other extension's `select`/`confirm`/`input`/`editor`, become question forms in a watched session; non-interactive sessions cancel them |
| `extension_ui_request` `notify` | `ExtensionNotice` → a transcript notice row (info, warning, or error, each with its own icon), in or out of a turn |
| `extension_ui_request` `setStatus` | `ExtensionStatus` → a plain-text status line above the composer, kept on the runtime |
| `extension_ui_request` `setTitle`, `setWidget`, `set_editor_text` | ignored |

Notices and status lines are stripped of the raw ANSI styling Pi forwards from
`ctx.ui.theme`, bounded in length (and status keys in count), and shown only
in a session someone is watching — never a side chat, subagent, group member,
or routine run.

**Access modes** — Full access only, enforced at driver start rather than
degraded silently: any other selection fails with "currently supports Full
access only". Pi has no permission system at all, so `--approve` is the whole story.

**Cancel** — `{"type": "clear_queue"}`, then `{"type": "abort"}`. `abort`
alone keeps queued steers: one queued during a tool call lands in history
unanswered, and one queued while text streams stays queued and slips into the
next, unrelated prompt. `clear_queue` answers with the steering text it
removed; those steers become `SteerWithdrawn` and return to the front of the
task's queue, never run on their own and never toasted as rejected.

**Steer** — `{"type": "steer", "message": …}`, with `images` like a prompt.
Pi answers `disposition: "queued"` at once but delivers the steer only after
the running step's tool calls finish, so Raku holds `SteerAccepted` until
`queue_update` reports the delivery and meanwhile shows the steer as pending
above the composer. Delivery is matched by FIFO count, never text: `input`
hooks, skills, and prompt templates can rewrite a steer, and two steers may
read the same. `"handled"` (an input hook consumed it), an older Pi that
reports no disposition, or an error settle it from the response. Pi also
queues a steer that arrives after the run settled; the driver withdraws it,
as it does any steer still waiting when a run ends or a new prompt is sent.
For a subagent whose turn ended well, a steer withdrawn this way runs next.

**Rewind and branch** — both go through `get_fork_messages` → `fork {entryId}`
or `clone` when nothing is removed, then `get_state`. Rewind adopts the fork
as the session's new cursor. Branch additionally `switch_session`es back to the
source file and verifies it landed on the right session; if that restore fails
the runtime is dropped, because the RPC process may still be sitting on the fork
([runtime.rs](../src/app/runtime.rs)).

**Models** — a separate `pi --mode rpc --no-session --no-skills
--no-prompt-templates --no-context-files` process answering
`get_available_models` and `get_state`. Extensions stay enabled because they can
register model providers. Ids are `provider/model` slugs and are validated as
such before launch. Pi maps reasoning levels through a per-model `thinkingLevelMap`.

---

## Claude Code

**Launch** — `claude -p --input-format stream-json --output-format stream-json
--verbose --include-partial-messages --replay-user-messages
--permission-prompt-tool stdio --permission-mode <mode>`
([driver/claude.rs](../crates/raku-core/src/driver/claude.rs)), plus `--model`, `--effort`,
and `--session-id` or `--resume`.

This is the transport the Claude Agent SDK's `query()` drives; the SDK is a
wrapper around these flags, not a separate capability, and there is no Rust SDK
to use instead. Both `--input-format stream-json` and `--permission-prompt-tool`
were verified against the real binary — **the latter is undocumented and absent
from `claude --help`**, and without it the CLI decides permissions itself and
only reports denials after the fact on `result`.

**Lifetime** — long-lived. One process serves the conversation, with turns fed
as newline-delimited user messages on stdin.

Claude's native tasks also live for the whole conversation. Raku pins only
tasks created or explicitly resumed (`pending` / `in_progress`) in the current
prompted turn. Completing an older task is bookkeeping and does not restore
its plan. Steering and a parked turn's background wake keep the current list.

**Per turn** — write `{"type":"user","message":{"role":"user","content":[…]},
"parent_tool_use_id":null}`; the turn ends with a `result` message carrying
`is_error`, `stop_reason`, usage, and `permission_denials`.

**Inbound stream**

| Message | Becomes |
| --- | --- |
| `system` / `init` | the session id |
| `stream_event` → `text_delta`, `thinking_delta` | `TextDelta`, `ReasoningDelta` |
| `assistant` content blocks | `tool_use` → `RichActivity`; text and thinking only as a fallback when no delta of that kind streamed |
| `user` with `tool_result` | completes the matching activity |
| `user` with `isReplay: true` | ignored — Raku's own prompt echoed by `--replay-user-messages` |
| `result` | `TurnFinished` |
| `system` status/thinking-token notices, `rate_limit_event` | ignored |

**Approvals** — `control_request` / `subtype: "can_use_tool"` carries the tool
name, input, `tool_use_id`, the `blocked_path` that tripped the check, and
`permission_suggestions`. Raku answers with a `control_response` whose result is
`{"behavior":"allow"}` or `{"behavior":"deny","message":…}`. Outside Supervised it
answers allow itself.

**Cancel** — a `control_request` with `subtype: "interrupt"`.

**Steer** — the same user-message write as a prompt, sent while a turn is
running and without arming a new turn. The CLI holds the message and folds it
into the running turn at its next model call — one `result` still settles the
whole exchange, and the `isReplay` echo arrives at the moment of absorption
rather than at write time. Verified against the real CLI by injecting an
instruction while a Bash `sleep` ran: the same turn's reply honored it.

**Model changes** — a `control_request` with `subtype: "set_model"`, so switching
models keeps the session. The permission posture is a launch flag and still
restarts.

**Native checkpoints** — after each turn Raku reads Claude's own transcript at
`$CLAUDE_CONFIG_DIR/projects/**/<session>.jsonl`, walks the `parentUuid` chain to
find the active branch, and records the latest message uuid as the turn's
`provider_resume_at` ([claude_session.rs](../crates/raku-core/src/claude_session.rs)). That
per-turn checkpoint is what makes rewind and branch possible. Because Claude
accepts a caller-chosen `--session-id`, the cursor exists before the first turn
does.

**Rewind and branch** — `claude_session::fork_session_at` rewrites the JSONL
transcript into a *new* session file, truncated at the checkpoint and re-keyed
with fresh uuids; the returned id map is applied to Raku's retained turns.
Rewinding to turn zero clears the cursor and starts clean. The CLI also exposes
`--fork-session` (with `--resume`), which likely replaces this hand-rolled
rewrite — unverified, and the reason it is still hand-rolled is that the flag was
found after the fork code was written.

**Models** — the sessionless SDK `initialize` control response publishes the
same account- and configuration-aware list used by `/model`, including custom
routes resolved through CC Switch. Raku probes it in the background and caches
the last successful catalog; the curated list is only the startup/failure
fallback ([model_catalog.rs](../crates/raku-core/src/model_catalog.rs)).

---

## Access modes across providers

Raku's `RuntimeMode` (Supervised / Auto-accept edits / Auto / Full access)
maps into each CLI's own vocabulary.

| Raku | Codex (`approvalPolicy` / `sandbox` / reviewer) | Claude `--permission-mode` | Antigravity ACP `mode` |
| --- | --- | --- | --- |
| Supervised | `untrusted` / `read-only` / `user` | `default` + `can_use_tool` reaches the user | `default` + `session/request_permission` |
| Auto-accept edits | `on-request` / `workspace-write` / `user` | `acceptEdits` | `accept-edits` |
| Auto | `on-request` / `workspace-write` / `auto_review` | `auto` | `auto` |
| Full access | `never` / `danger-full-access` / `user` | `bypassPermissions` + `--dangerously-skip-permissions` | `auto` + driver auto-approves permissions |

Pi accepts Full access only and always runs wide open (`--approve`).

Side chats use a separate read-only execution policy (`DriverStartOptions::read_only`)
that overrides the access mode: Pi gets a read and web-search tool allowlist with
MCP disabled, Claude gets `Read,Grep,Glob,WebSearch,WebFetch` under `dontAsk`, and Codex runs with
approval `never` in the `read-only` sandbox. See [side-chat.md](side-chat.md).

Codex, Claude, and Antigravity can route Supervised permission requests to Raku. Pi has no
permission system.

## Plan mode

Plan mode (`AgentSession::plan_mode`) is separate from the access mode: the
agent investigates read-only and proposes a plan, and the access mode is what
it implements under once the user approves. Only providers with a native plan
mode offer it (`ProviderCapabilities::plan_mode`); they switch it inside the
live session.

| | Codex | Claude | Antigravity |
| --- | --- | --- | --- |
| Enter / leave | `collaborationMode: {mode: "plan" \| "default", settings: {model, reasoning_effort, developer_instructions: null}}` on `turn/start` (experimental API). The mode sticks to the thread, so the first default turn after a plan turn — or on a resumed thread — names `default` explicitly | `--permission-mode plan` at launch, `set_permission_mode` mid-session. A Full access launch uses `--allow-dangerously-skip-permissions`, because `--dangerously-skip-permissions` overrides `plan` | `session/set_config_option` with `configId: "mode"`, `value: "plan"` vs base mode. `FullAccess` auto-approves in the driver instead of passing `--dangerously-skip-permissions`, keeping plan mode independent |
| The plan | a `plan` item streamed with `item/plan/delta`, ending the turn | `ExitPlanMode` input `plan`, raised as a `can_use_tool` request that blocks the turn | a plan artifact (`ArtifactMetadata.RequestFeedback: true`) ending with `stopReason: "end_turn"`, emitting `PlanProposed { request_id: None }` |
| Approve | Raku leaves plan mode, then sends "Implement the plan." as the next turn | allow with `updatedPermissions: [{type: "setMode", mode: <access mode>, destination: "session"}]` — the agent continues in the same turn | Raku leaves plan mode, then sends "Implement the plan." as the next turn |
| Revise | the user's reply is a new planning turn | deny with the reply as `message`; the agent replans in the same turn | the user's reply is a new planning turn |

Both plans reach the transcript as assistant text and raise
`DriverEvent::PlanProposed`, whose `request_id` says whether the provider is
blocked on the answer. `ExitPlanMode` is never auto-approved, whatever the
access mode, and its raw tool row is hidden. Verified against codex-cli 0.166
and Claude Code 2.1.316.

## Resume cursors

`ProviderResumeCursor` ([model.rs](../crates/raku-protocol/src/model.rs)) is
persisted with the session and is what makes a Raku task outlive its process:

| Provider | Cursor fields | Why |
| --- | --- | --- |
| Codex | `thread_id` | `thread/resume` |
| Pi | `session_id`, `session_file` | `switch_session` needs the path |
| Claude | `session_id`, `resume_at` | `resume_at` is the transcript message uuid used for forking |
| Antigravity | `session_id` | `session/resume` (with `session/load` fallback) |

A cursor from the wrong provider is rejected at driver start rather than
silently ignored.

## Antigravity CLI

**Launch** — `agy acp` ([driver/agy.rs](../crates/raku-core/src/driver/agy.rs)), without `--dangerously-skip-permissions` so `FullAccess` never overrides `plan_mode`.

**Protocol** — Agent Client Protocol (ACP) JSON-RPC over stdio. Bidirectional: `agy` sends `session/request_permission` server→client requests (preserving string or numeric JSON-RPC `id`s) and Raku answers asynchronously via the writer thread.

**Handshake** — `initialize` (`protocolVersion: 1`, recording `agentCapabilities` such as `mcpCapabilities.http`, `promptCapabilities.audio` / `embeddedContext`, `sessionCapabilities.fork`, and `_meta.antigravity.autoReview`) → `session/new` (carrying `_meta.antigravity.systemPrompt.append` and, when delegating, `eagerMcpServers: ["raku"]`) or `session/resume` (short-circuiting `-32002` session-not-found errors and falling back to `session/load` with replay suppression for `user_message_chunk`, `agent_message_chunk`, `agent_thought_chunk`, `tool_call`, `tool_call_update`, and `plan`) → `session/set_config_option` (`model`, clamped `thought_level`, `mode`). Unauthenticated `-32000` errors surface localized login guidance (`agy` / `agy acp --login`). On shutdown, the writer sends a best-effort `session/close` before closing stdin so `agy` tears down idle background tasks and subagents.

**Streaming, prompts, & permissions** — `agent_thought_chunk` maps to `ReasoningStarted` / `ReasoningBlockDelta` / `ReasoningCompleted`; `agent_message_chunk` to `TextDelta`; `tool_call` / `tool_call_update` / `plan` to `RichActivity`; `available_commands_update` to `AvailableCommands`; `usage_update` to `UsageUpdated`; and `session_info_update` to `AutoTitleUpdated`. Prompt `@` mentions attach images, plus native `audio` blocks and embedded `application/pdf` / `video/*` resources when `initialize` advertises `promptCapabilities.audio`. Permission cards surface `_meta.antigravity.autoReview` escalation reasons and multi-hunk `toolCall.content` diff previews when present.

**Stopping one command** — `agy` keeps a turn open until its background commands finish, and ACP can only cancel the whole turn. `agy` runs each `run_command` as a direct child leading its own process group, so Raku finds the call's process by command text and launch time ([driver/agy/processes.rs](../crates/raku-core/src/driver/agy/processes.rs)) and signals that group: SIGTERM, then SIGKILL after 3 s. `agy` then settles the call as `failed` and the turn carries on. When two processes cannot be told apart, nothing is stopped and the row says so.

**Questions** — `initialize` declares `clientCapabilities.elicitation.form`; without it `agy` prints its `ask_question` tool as reply text and ends the turn. `elicitation/create` becomes `UserInputRequested` ([driver/agy/questions.rs](../crates/raku-core/src/driver/agy/questions.rs)): `q1`, `q2`, … carry options as numbered `const`s titled with the option text, and the sibling `q1_other` takes a written answer. A question left out of `content` reads as skipped, and dismissing the form replies `cancel`. Other forms (MCP servers) use the shared MCP translation. A form Raku cannot show is answered with an error, which makes `agy` fall back to asking in its reply. Side chats, subagents, and scheduled runs cancel at once.

**Models** — `agy models` (tab-delimited stdout, collapsing effort suffixes `-low`..`-max` only when 2+ rows share a stem so standalone IDs like `gpt-oss-120b-medium` and tier suffixes stay intact), reconciled on live ACP connect against the session's authoritative base `model` options (`model-cache/agy.json`), with an ACP `initialize` → `session/new` → `session/close` fallback.

**Read-only & child sessions** — Read-only launches (`side_chat`, read-only subagents, read-only group members, routines) run `agy acp --sandbox` in `"default"` mode (`plan_mode` disabled) and auto-decline every `session/request_permission` request without prompting. Read & write subagents and group members run under their resolved access mode (`FullAccess` auto-approves; supervised modes route `DriverEvent::Permission` to the parent task or group approval card) and suppress provider auto-titles.

**Subagent delegation** — Delegating sessions bind a per-runtime loopback HTTP MCP server ([driver/agy_mcp.rs](../crates/raku-core/src/driver/agy_mcp.rs)) passed in `mcpServers` on `session/new`, `session/resume`, and `session/load`, opt `raku`/`subagent` into eager schema loading via `_meta["antigravity/alwaysLoad"]: true` and `_meta.antigravity.eagerMcpServers: ["raku"]` (falling back to `_meta.antigravity.systemPrompt.append` `call_mcp_tool` prose on older `agy` without `mcpCapabilities.http`), auto-approve `raku`/`subagent` permission prompts in supervised modes, normalize both direct `mcp_raku_subagent` and `call_mcp_tool` activities as Raku subagent rows, and auto-promote foreground calls still running at 165 s to the background before `agy`'s hard 3-minute MCP deadline.

**Conversation fork** — Supports head-only forking (`turns_to_remove == 0`) via ACP `session/fork` (followed by `session/close` on the forked handle) when `initialize` advertises `sessionCapabilities.fork`. Earlier-turn forks remain hidden and rejected because `agy acp` has no rollback RPC.

**Current limits** — `text_generation` (every `agy -p` turn creates a persisted conversation in `~/.gemini/antigravity-cli/conversations/`), `conversation.rollback` (and earlier-turn fork), `compaction`, `steer`, and external session import (`session/list` stamps all sessions with the ACP process's cwd) are currently disabled for Antigravity.

---

## Compared with T3 Code

[T3 Code](https://github.com/pingdotgg/t3code) solves the same problem with drivers
registered in `apps/server/src/provider/builtInDrivers.ts` and documented in its
own `docs/internals/providers.md`.

**Its one structural difference: no provider is a per-turn process.** They
hold a long-lived session; the transport differs, the lifetime does not.

| Provider | T3 Code transport | Raku transport |
| --- | --- | --- |
| Codex | `codex app-server` JSON-RPC (`packages/effect-codex-app-server`) | same |
| Claude | `@anthropic-ai/claude-agent-sdk` `query()` with an `AsyncIterable` prompt queue | same protocol, spoken directly — the SDK is a wrapper around these flags |

**They all hold a long-lived session**, and Claude reaches the same place
without the SDK: there is no Rust Agent SDK, but the SDK is a wrapper around the
`claude` CLI's own streaming-input protocol, which Raku speaks directly. No Node
sidecar and no npm dependency.

Raku goes further: Pi, which T3 Code does not
support, is long-lived here too. Every provider holds a session.

What the long-lived session buys, and what Raku pays for not having it:

| Capability | T3 Code | Raku |
| --- | --- | --- |
| Interactive approvals | Claude via the SDK's `canUseTool` (including `AskUserQuestion` and `ExitPlanMode`), Codex via `*requestApproval*` | Codex and Claude route requests into Raku |
| Interrupt | `session/cancel`, `query.interrupt()` (plus `stopTask()` for runaway subagents) | Protocol interrupt everywhere |
| Change model mid-session | `capabilities.sessionModelSwitch: "in-session"` → `session/set_model`, `query.setModel()` | Every transport keeps the session |
| Mid-turn prompt | Queued into the live agent loop as a **steer**, same turn | `⌘↩` steers where the runtime reports support; otherwise queues a follow-up. Plain `Enter` queues a visible, editable follow-up |
| Native rollback | `rollbackThread` on the adapter contract | Codex/Pi natively; the rest emulated out-of-band by the `*_session.rs` helpers |
| Idle cleanup | `ProviderSessionReaper` stops sessions idle 30 min, swept every 5 min, skipping threads with an active turn | same, on the same thresholds |

The adapter contract itself is wider than `DriverControl`:
`startSession` / `sendTurn` / `interruptTurn` / `respondToRequest` /
`respondToUserInput` / `stopSession` / `listSessions` / `hasSession` /
`readThread` / `rollbackThread` / `stopAll` / `streamEvents`, plus a declared
`capabilities` record. Raku's equivalent surface is split between
`DriverControl` and the out-of-band `*_session.rs` helpers, which is why
capabilities like "can Raku fork this provider's history?" live in
`ProviderKind::capabilities().conversation`, while transport support lives in
`RuntimeCapabilities`.

Note the parts that are *not* a gap. Raku's Codex path is the same app-server
protocol against the same methods. Both projects normalize provider events into
one canonical activity/event stream that the UI consumes provider-agnostically.
Both keep a per-session resume cursor and both had to special-case Claude's
transcript uuid as a rewind checkpoint.

## Adding a provider

1. Add the variant to `ProviderKind`
   ([model.rs](../crates/raku-protocol/src/model.rs)) with `id`,
   `display_name`, `short_name` and `command`. Add its explicit declaration to
   `ProviderKind::capabilities()` in
   [capabilities.rs](../crates/raku-protocol/src/capabilities.rs). The
   compiler's non-exhaustive-match errors are the reliable to-do list for
   everything that follows.
2. Add a `ProviderResumeCursor` variant carrying whatever resume actually needs
   (an id is often not enough — see Pi's session file and Claude's message uuid).
3. Pick a transport, and look hard before settling for the one-shot path. Ask
   whether the CLI serves an HTTP API or has a persistent RPC mode; check
   what persistent interface the CLI provides. Route the choice in `driver::start`.
4. Map its stream onto `DriverEvent` and its tools onto `ActivityKind`. **Read
   the payloads off a live provider** — every driver here was written from a
   probe transcript or an OpenAPI document, and the two bugs that reached code
   anyway (a dead event subscription, a discarded permission reason) were both
   caught by running a real turn rather than by unit tests. Preserve ordering,
   and never leak private control markers into the transcript. If the transport
   accepts user messages mid-turn, probe *which* behavior it has before wiring
   `RuntimeCapabilities::steer`: inject an instruction while a slow tool runs
   and count the turn completions. Claude folds a plain message into the running turn.
5. Map the access modes. If the transport can ask the user, route
   Supervised to a real `Permission` event; if it cannot, pick the safe
   degradation and say so in a comment at the call site.
6. Add an `#[ignore]`d integration test that drives the real provider through the
   driver. It is the only check that catches a
   transport wired to nothing.
7. Implement rewind and branch, or emulate them the way Claude does.
   Native truncation is preferable; seeding a fresh session with retained history
   is the fallback.
8. **Do not trust a clean stop reason.** Probe what the provider does when the
   turn cannot run at all: an expired plan, a spent quota, a rejected key.
   Where the cause is recoverable, recover it; where it is not, at least do not
   report success for a turn that produced nothing.
9. Wire model discovery in `model_catalog.rs`, plus a fallback list for when the
   binary is missing or the command fails.
