# Pi Integration Plan: Unused RPC Features

A revised plan for adopting high-value parts of Pi's RPC protocol that Raku
does not use yet. Written against Pi `1.9.0` (`@earendil-works/pi-coding-agent`)
and the driver in [driver/pi.rs](../crates/raku-core/src/driver/pi.rs), updated
after code review against Raku's app, daemon, and extension architecture.

---

## 1. Summary

Raku's Pi support already covers the core loop: `prompt`, `steer`, `abort`,
`compact` (driver sends `customInstructions`, though `capabilities.rs` currently
disables focus instructions), `fork` / `clone` / `switch_session`,
`get_session_stats`, `get_commands`, `set_model`, `set_thinking_level`, and
four bundled extensions (`resources/pi/`: `session-title.ts`,
`command-descriptions.ts`, `subagent.ts`, `ask-user-question.ts`). The driver
uses 15 of Pi's 37 RPC commands.

Prioritized work, ordered by value-to-complexity ratio:

| Phase | Change | Why | Size | Gate |
|---|---|---|---|---|
| 0 | Live Pi protocol spike | Verify unconfirmed RPC & extension behaviors before writing code | S | Run first |
| 1 | Quick wins: `/compact <focus>`, docs fix, session cost | Immediate value; fixes stale capability/docs and surfaces USD cost per turn | S | None |
| 2 | Native image input | Eliminates a `read` tool call per image on vision models | S | Phase 0.3 |
| 3 | Stop withdraws undelivered steers | Prevents Pi from running queued steers after Stop (requires pending-steer UI) | M | Phase 0.1–0.2 |
| 4 | Extension UI passthrough (`notify`, `setStatus`) | Surfaces user extension notices and status without dropping or leaking ANSI | M | Phase 0.4 |
| 5 *(optional)* | Tool-approval mode (`Ask` / `AutoAcceptEdits`) | Gates Pi tool calls through Raku's approval cards with fail-closed startup | L | Phase 0.5 |

**Dropped from the active roadmap** (details and blockers in §5): Plan Mode for
Pi, `!command` composer prefix, `setWidget`, and `set_editor_text`.

### Status (2026-12-10)

Phases 0–4 are implemented; Phase 5 stays optional and unbuilt.

Phase 0 findings against Pi 1.9.0 (`openai-codex/gpt-6.2-sol`,
`deepseek/deepseek-v4-pro`, `deepseek/deepseek-flash`):

- **0.1 Abort with a queued steer — Phase 3 needed.** Stop during a tool call:
  Pi delivers the queued steer into history (user `message_start`), records an
  empty `stopReason: "aborted"` reply, and settles; no follow-up run. Stop while
  text streams: the steer *stays queued* (`get_state.pendingMessageCount: 1`)
  and is delivered with the **next** prompt — "Say hello" was answered
  "banana". `clear_queue` before `abort` returns
  `{"steering": [...], "followUp": []}` and leaves nothing behind. Pi also
  queues a `steer` sent while idle (`disposition: "queued"`) and holds it.
- **0.2 Delivery signal.** `turn_start` → `queue_update` with the shorter
  `steering` array → user `message_start`/`message_end`. The `steer` response
  can follow its growing `queue_update`. Input-hook transforms were not
  exercised; delivery is matched by count, so they do not matter.
- **0.3 Images.** A vision model answers from native `images`. A text-only
  model accepts the request, keeps the image in the user message, and the
  provider drops it silently. Paths confirmed: `get_state` →
  `/data/model/input`, `set_model` → `/data/input`.
- **0.4 Extension UI.** `notify` (default `info`) and `setStatus` arrive at
  `session_start`, before any turn; `ctx.ui.theme.fg` styling is forwarded as
  raw ANSI (`\u001b[38;5;140m…\u001b[39m`). `get_session_stats.data.cost` is a
  number, and Pi prices OAuth routes at list price (`totalFromProvider: false`).
- **0.5** not run (Phase 5 not built).

Deviations from the plan: the slash popup now inserts `/compact` for providers
that take focus text (the original reason the flag was turned off was that the
popup ran it immediately); extension status lines are kept across an
in-process rewind, because Pi's extension instances and their statuses survive
`fork`/`switch_session` in the same process, and are cleared with the runtime.

---

## 2. Verified Protocol Surface

Taken from the installed package's `docs/rpc-commands.md`, `docs/json.md`,
`docs/rpc-extension-ui.md`, and `dist/modes/rpc/rpc-types.d.ts`.

**Commands Raku uses:** `prompt`, `steer`, `abort`, `get_state`, `set_model`,
`set_thinking_level`, `compact`, `get_session_stats`, `get_commands`,
`get_fork_messages`, `fork`, `clone`, `switch_session`, `get_available_models`,
`extension_ui_response`.

**Commands this plan adds:** `prompt.images` / `steer.images` (Phase 2),
`clear_queue` (Phase 3, if confirmed by Phase 0.1).

**Events this plan starts consuming:**

| Event | Shape | Used by |
|---|---|---|
| `message_end` `usage.cost.total` (or `get_session_stats` on `agent_settled`) | Per-message / cumulative session USD cost | Phase 1 |
| `queue_update` | `{steering: string[], followUp: string[]}` | Phase 3 |
| `message_start` / `message_end` with `role: "user"` | Message entering conversation | Phase 3 |
| `agent_settled.aborted` | `true` when run ended by abort | Phase 3 |
| `extension_ui_request` methods `notify`, `setStatus` | Fire-and-forget; no response expected | Phase 4 |

**Shared plumbing rules (apply to any phase adding `DriverEvent` variants/fields or extensions):**

- **Duplicate wire codec & protocol version:** Every `DriverEvent` change must
  update **both** `crates/raku-protocol/src/driver_wire.rs` and the duplicate
  `event_to_wire` / `event_from_wire` in `crates/raku-core/src/daemon.rs`, bump
  `PROTOCOL_VERSION` in `crates/raku-protocol/src/protocol.rs`, and define
  reconnect/attach replay behavior.
- **Bundled extension packaging:** Any new file in `resources/pi/` must be added
  to the hardcoded lists in `scripts/bundle-windows.ts` and
  `scripts/release.ts` (`scripts/bundle.sh` and `scripts/bundle-linux.sh` glob
  `resources/pi/*.ts`).

---

## 3. Phased Plan

### Phase 0: Protocol Spike (no product code)

Run against the real `pi --mode rpc` (1.9.0) using a cheap model and a
throwaway project. Record exact payloads in the PR description.

1. **Abort with a queued steer.** Prompt a task that makes several tool calls,
   `steer` during the first call, then `abort` before delivery. Confirm whether
   Pi starts a follow-up run after `abort`, and capture `steer` response
   `data.disposition`, `queue_update`, `agent_settled`, and any subsequent
   `agent_start`. **If `abort` does not continue queued steers, drop Phase 3.**
2. **Steer delivery & transforms.** Check which event marks delivery
   (`queue_update.steering` shrinking, user `message_start`, or both, and order
   relative to `turn_start`), and verify what appears in `queue_update` /
   `message_start` when an `input` extension hook (`action: "transform"`) or
   skill/prompt template expands the steer text.
3. **Images & model capability shapes.** Send `prompt` with `images` on a
   vision model and on a text-only model (confirm whether Pi strips images or
   the provider rejects). Verify exact JSON paths for `input`:
   `get_state` (`/data/model/input`) vs `set_model` (`/data/input`).
4. **Extension UI records.** Load a scratch extension calling `ctx.ui.notify`
   (info/warning/error, both inside and outside an active turn) and
   `ctx.ui.setStatus` (including `ctx.ui.theme.fg(...)` styled text). Capture
   whether raw ANSI escape sequences are forwarded verbatim.
5. **Blocking `tool_call` hook & `--approve`.** Confirm:
   - `ctx.ui.input` awaited inside `pi.on("tool_call")` blocks tool execution
     over RPC until answered, and `{block: true, reason}` returns a tool error
     to the model.
   - Sending `extension_ui_response` with `cancelled: true` before `abort`
     unblocks a waiting `tool_call` hook cleanly (since `ToolCallEvent` has no
     `AbortSignal`).
   - What happens when `--approve` is omitted in an untrusted project directory
     containing `.pi/` extensions or settings.

---

### Phase 1: Quick Wins (Compaction Focus, Docs, Session Cost)

**1. Enable compaction focus instructions for Pi.**
- Flip `compaction.instructions` from `false` to `true` for `ProviderKind::Pi`
  in `crates/raku-protocol/src/capabilities.rs`. `driver/pi.rs` already forwards
  `customInstructions` in `CommandMessage::Compact`, so `src/app/compaction.rs`
  currently blocks `/compact <focus>` before it reaches the driver.
- Add a capability/routing unit test.

**2. Fix stale provider documentation.**
- Update the Pi inbound-stream table in `docs/providers.md`:
  `extension_ui_request` dialogs are already handled as question forms (plus
  subagent and ask-user), not "auto-cancelled".

**3. Session cost in the usage panel (`⌘U`).**
- **Do not rely on existing `get_session_stats` calls alone:** `driver/pi.rs`
  currently requests `get_session_stats` only at handshake, post-compaction,
  and when opening the Context Inspector—never after ordinary turns—which would
  leave cost stuck at `$0` on every fresh session.
- Keep cost fresh after every turn by either:
  - **(Preferred)** Fetching `get_session_stats` on `agent_settled` and after
    `Rollback` (`fork_pi_session`), or
  - Accumulating `message.usage.cost.total` on `message_end` from the handshake
    baseline and rebasing on compaction / `Rollback`.
- Note: `data.tokens` is already parsed in
  `crates/raku-core/src/driver/context_inspection.rs` (`pi_breakdown`); only
  `data.cost` needs new transport plumbing.
- Add a dedicated `DriverEvent::SessionCostUpdated(Option<f64>)` (or an explicit
  update enum/field that distinguishes "cost unchanged" from "cost reset to `0`
  after rewind"), update both wire codecs (`driver_wire.rs` and `daemon.rs`),
  and bump `PROTOCOL_VERSION`.
- Store on session state and render in `src/app/usage_meter.rs` for Pi sessions,
  labeled as an estimate from Pi's model price table, hidden when zero
  (subscription/OAuth providers report no per-token cost).

---

### Phase 2: Native Image Input

**Problem.** Attachments reach Pi only as `@path` text, forcing the model to
spend a `read` tool call per image.

**Change:**

1. Extract `image_mentions` and its MIME/size helpers out of
   `crates/raku-core/src/driver/agy.rs` into a shared module
   (`crates/raku-core/src/driver/prompt_images.rs`) returning
   `Vec<(PathBuf, &'static str)>`. Keep Agy's block builder on top of it.
   - Strip trailing punctuation on inline mentions (e.g. `@shot.png,`).
   - Add a **total image count and total payload cap per request** in addition
     to Agy's existing 10 MiB per-image limit.
2. In `driver/pi.rs`, track `model_accepts_images: bool` and refresh it at all
   three places the active model can change:
   - Handshake (`get_state` → `/data/model/input`).
   - Successful `set_model` (`/data/input` — `set_model` returns the model
     object directly, not nested under `/data/model`).
   - Successful `Rollback` (`fork_pi_session` calls `get_state` →
     `/data/model/input`, since the forked point may use a different model).
3. In `send_prompt` and `CommandMessage::Steer`, include
   `"images": [{"type": "image", "data": <base64>, "mimeType": ...}]` only when
   `model_accepts_images` is `true`. Keep the `@path` text so the model still
   sees filenames and transcripts round-trip unchanged.
4. Read and base64-encode image bytes on `raku-pi-writer` (never the UI thread).

**Tests:** vision vs text-only payloads; deduplication; relative paths resolved
against session `cwd`; trailing punctuation; total count/size cap; model switch
and rollback refresh.

---

### Phase 3: Stop Withdraws Undelivered Steers *(gated on Phase 0.1)*

**Problem.** `driver/pi.rs` emits `SteerAccepted` immediately upon `steer` RPC
acknowledgment, before Pi delivers the steer. On Stop, `CommandMessage::Cancel`
sends only `abort`. If Phase 0.1 confirms Pi still executes queued steers after
`abort`, Stop must withdraw them via `clear_queue`.

**Why this requires app UI + state changes (not driver-only):**
- Keeping immediate `SteerAccepted` while calling `clear_queue` on Stop leaves
  a phantom user message in the transcript that Pi never received.
- Delaying `SteerAccepted` without UI changes makes submitted steers disappear
  for the duration of a long tool call, because `runtime.pending_steers`
  (`src/app.rs`) is only a correlation queue and is **never rendered**.

**Change:**

1. **Client UI (`src/app/`):** Render `runtime.pending_steers` as a quiet
   pending-steer indicator/pill above the composer (keyboard-focusable if
   interactive, or clear status text + icon) until accepted or withdrawn.
2. **Driver queue tracking (`driver/pi.rs`):**
   - Track queued steers in shared FIFO state (`VecDeque<String>`), matching
     delivery by **FIFO order/count**, not exact text comparison (Pi `input`
     hooks and skill/prompt-template expansion can mutate text before queuing,
     and users can submit identical steers twice).
   - On `steer` response:
     - `disposition: "queued"` → push to queue, defer `SteerAccepted` until the
       delivery signal confirmed in Phase 0.2.
     - `disposition: "handled"` → emit `SteerAccepted` immediately.
     - Missing `disposition` (older Pi versions) → fall back to immediate
       `SteerAccepted` so older installs do not hang.
3. **Cancel & withdrawal sequencing:**
   - On `CommandMessage::Cancel`, send `clear_queue` **before** `abort`. If
     `clear_queue` fails (e.g. older Pi without the command), log and still
     send `abort`. Log and drop any non-empty `followUp` array (Raku never
     sends `follow_up`).
   - Do **not** emit withdrawals only on `agent_settled` with `aborted: true`:
     - If the turn already settled naturally or ended with a provider error
       (`aborted: false`) before `Cancel` ran, `aborted: true` never arrives
       and withdrawn/queued steers would be stranded or desynced.
     - Flush withdrawn steers whenever a cancelled run settles (regardless of
       `aborted`), or immediately after `abort` if `!state.run_started`; on
       unsolicited error termination with steers still queued in Pi, clear Pi's
       queue or reconcile `pending_steers`.
4. **Fix the Stop → fast-reprompt race:**
   - `cancel_session_turn` (`src/app/sessions.rs`) transitions the session to
     `Idle` / `TurnStatus::Interrupted` synchronously before `Cancel` reaches
     Pi. If the user immediately sends a new prompt, `src/app/runtime.rs` wipes
     `runtime.pending_steers`, and a late `SteerRejected` from the previous
     turn would hit the `busy` branch in `src/app/streaming.rs` (firing a
     spurious "steer rejected" toast during the new turn and dropping
     attachment metadata).
   - Guard against this by tagging steers/turns with a generation counter (or
     using a dedicated `SteerWithdrawn` event that never triggers the mid-turn
     rejection toast and restores withdrawn submissions into `queued_messages`
     cleanly without colliding with a newly started turn).

**Tests (scripted-stdout harness + app unit tests):**
- Queued steer waits for delivery signal; `"handled"` and legacy missing
  `disposition` accept immediately.
- FIFO matching works when Pi transforms steer text or receives duplicate text.
- `Cancel` writes `clear_queue` before `abort`; older Pi `clear_queue` error
  still sends `abort`.
- Stop followed by natural settle, error settle, idle settle, or immediate next
  prompt never strands a steer or triggers a bogus toast.

---

### Phase 4: Extension UI Passthrough (`notify` and `setStatus`) *(gated on Phase 0.4)*

**Scope.** Implement `notify` and `setStatus` in v1. Ignore `setTitle` (Raku
owns window titles and already syncs session names via `session_info_changed`).
Defer `setWidget` and `set_editor_text` unless specific widely used extensions
require them.

**1. `notify` (`message`, `notifyType`: `info` | `warning` | `error`):**
- **Do not route through `DriverEvent::RichActivity` as-is:** `src/app/streaming.rs`
  drops `RichActivity` whenever `!accepts_turn_output(session_id)`, which would
  silently discard notifications from `session_start`, local commands,
  `agent_settled`, or background extension timers. Either introduce a dedicated
  session-scoped notice event or allow extension notices to bypass
  `accepts_turn_output`.
- **Add `info` severity:** `activity::notice` and `render_notice_row`
  (`src/app/transcript_view.rs`) currently distinguish only `failed: true`
  (danger + `x.svg`) vs `failed: false` (warning + `alert.svg`). Add a proper
  `info` level with a neutral color and distinct info icon (never color alone).
- Strip ANSI codes with `strip_ansi` (`crates/raku-protocol/src/model.rs`) and
  cap length.
- Suppress for child / non-interactive sessions (subagents, side chats, group
  members, routines).

**2. `setStatus` (`statusKey`, `statusText`):**
- Add `DriverEvent::ExtensionStatus { key: String, text: Option<String> }`
  (empty/absent text clears the key). Update both `driver_wire.rs` and
  `daemon.rs`, bump `PROTOCOL_VERSION`, and decide reconnect/attach replay
  behavior (snapshot active keys on attach, or treat as ephemeral).
- **Runtime-only state:** Store on `SessionRuntime`, **not** persisted
  `AgentSession`. Clear all keys when the runtime exits and when the Pi session
  rebinds (`Rollback`, `Fork`, `switch_session`).
- Strip ANSI escapes (`strip_ansi`), cap key count and text length, and render
  as plain text above the composer (no markup interpretation, no per-frame
  parsing in `render`).
- Suppress for child / non-interactive sessions.

---

### Phase 5 (Optional / High Bar): Tool-Approval Mode for Pi *(gated on Phase 0.5)*

**Product framing.** Unlike Claude Code or Codex sandboxes, user and project Pi
extensions load and execute arbitrary code outside `tool_call`. On Pi,
`RuntimeMode::Ask` (labeled "Supervised") and `RuntimeMode::AutoAcceptEdits`
mean **"tool calls require approval"**, not a process sandbox. Document this
limitation clearly in `docs/providers.md` and tooltips. Exclude
`RuntimeMode::Auto` from Pi's `access_modes` (Pi has no approval classifier).

**Mechanism.** Bundled extension `resources/pi/permission.ts` hooking
`pi.on("tool_call")`, loaded only when
`mode != RuntimeMode::FullAccess && !read_only` (and never for headless
routines). Full access keeps its current path with zero hook overhead.

**Mandatory engineering requirements (fail-closed):**

1. **Positive startup confirmation (never fail open):**
   - Hard-fail `PiDriver::start` (`?`) if `permission.ts` is missing; do not
     use soft-fail `configure_pi_extension`.
   - `permission.ts` must emit a startup readiness announcement on
     `session_start` (e.g., an extension UI status/message recognized by the
     driver), and `driver/pi.rs` must refuse to report an `Ask` /
     `AutoAcceptEdits` session as `Connected` until that confirmation arrives.
   - Treat any `extension_error` originating from `permission.ts` as fatal to
     the session rather than continuing with unrestricted tools.
   - In `permission.ts`, fail closed whenever `ctx.ui.input` returns
     `undefined`: always return `{ block: true, reason: "..." }`, never
     `undefined`.
2. **`apply_options` restart on mode change:**
   - Store `mode: RuntimeMode` on `PiDriver` and return `false` from
     `apply_options` when `options.mode != self.mode` (matching `claude.rs`).
3. **Allowlist & v1 decision scope:**
   - Always-allowed tools must include Raku's own tools (`ask_user_question`,
     `subagent`) in addition to `PI_READ_ONLY_TOOLS`, so Supervised mode never
     gates a question card behind a permission card.
   - `Ask` gates `bash`, `edit`, `write`, and any non-read-only extension/MCP
     tool. `AutoAcceptEdits` additionally allows `edit` and `write`.
   - In v1, offer **`allow once`** and **`deny`** only (matching `claude.rs`).
     Do not implement "Allow always" keyed only by `toolName` (which would
     permanently approve arbitrary `bash` commands).
4. **Concurrency & cancellation:**
   - Serialize permission prompts (in `permission.ts` or the driver) so
     parallel tool calls never overwrite `runtime.pending_permission`
     (`Option<PendingPermission>` in `src/app/streaming.rs`) and deadlock the
     orphaned call.
   - Track pending permission dialog IDs in shared state (`Arc<Mutex<_>>`, not
     only async `CommandMessage::TrackDialog` which races `Cancel`) and send
     `{"type": "extension_ui_response", "id": ..., "cancelled": true}` before
     `abort` on `Cancel`.
5. **Subagents, side chats, routines, and `--approve`:**
   - Side chats pick `RuntimeMode::Ask` once Pi supports it
     (`src/app/side_chat.rs`), so gating on `!read_only` is mandatory to keep
     side chats from loading `permission.ts`.
   - Decide explicitly whether write-capable Pi subagents under an `Ask` parent
     inherit `Ask` (routed through `src/app/approvals.rs`, requiring
     `permission.ts` when `subagent.child && !read_only`) or remain read-only,
     and update existing tests in `capabilities.rs`, `pi.rs`, and
     `src/app/subagents.rs`.
   - Never run headless routines under a blocking `permission.ts` prompt.
   - Keep or drop `--approve` in non-FullAccess modes only after Phase 0.5
     verifies `.pi/` trust behavior in an untrusted project directory.
6. **Packaging:** Add `permission.ts` to `scripts/bundle-windows.ts` and
   `scripts/release.ts`.

---

## 4. Documentation Updates

- `docs/providers.md` Pi section:
  - Phase 1: fix the stale `extension_ui_request` "auto-cancelled" note and
    document `/compact <focus>` and session cost.
  - Phases 2–4: add native images, `clear_queue`/`queue_update` (if built), and
    `notify`/`setStatus` as each phase lands.
  - Phase 5 (if built): add Pi to the access-mode table with an explicit note
    that Pi Supervised mode gates tool calls only (not extension code loading).
- Update `README.md` only for user-visible additions (session cost, Supervised
  mode if shipped).

---

## 5. Dropped / Out of Scope

| Pi feature | Why dropped / out of scope |
|---|---|
| **Plan Mode for Pi** *(dropped from active plan)* | High complexity and fragility for Pi's architecture. Any future attempt must solve: `DriverControl::respond_plan` (not `respond`), emitting plan body via `TextDelta` + suppressing `exit_plan_mode` tool rows, keeping `exit_plan_mode`/`ask_user_question` active alongside `PI_READ_ONLY_TOOLS`, load-order collision with `resources/pi/command-descriptions.ts` (which re-activates `bash` in `session_start`), Pi 1.3.0+ persisted tool lists vs `PI_FULL_TOOL_MODIFIERS` on resume, avoiding prompt-injected `/raku:plan-mode` (which corrupts live turn state via `PendingResponse::Prompt` and leaks into `slash_command_catalog.rs` — restart on toggle instead), and avoiding the Codex-style fallback (Pi has no structured plan item to distinguish a plan from a clarifying question). |
| **`!command` composer prefix (`bash` / `abort_bash`)** *(dropped)* | A Pi-only composer prefix breaks provider parity. If ever built, make it provider-agnostic via `src/app/shell_runs.rs`. Note for any future Pi `bash` RPC use: `bash` does not return until the command finishes, so sending it via blocking `send_request` on `raku-pi-writer` would hit `RPC_TIMEOUT` (10s) and block `abort_bash` on the same thread; it requires non-blocking request tracking like `Compact`/`Prompt`. |
| **`setWidget` and `set_editor_text`** *(deferred)* | Adds multi-line composer layout, background-session draft targeting (must not write to `self.composer` for unselected sessions), and "unchanged since last send" tracking for low v1 gain. Revisit only if concrete Pi extensions need them. |
| `follow_up`, `set_follow_up_mode` | Raku's client-side queue can be edited, survives restarts, and works across all providers. |
| `set_steering_mode` | `one-at-a-time` matches Raku's one-steer-per-submit model. |
| `export_html` | Raku exports Markdown for every provider. |
| `get_tree`, `get_entries`, `new_session` | Rewind and branch already use `fork` / `clone`; Raku owns session creation. |
| `cycle_model`, `cycle_thinking_level`, `get_available_thinking_levels` | Composer selects explicitly; catalog already reads per-model `thinkingLevelMap`. |
| `set_auto_compaction`, `set_auto_retry`, `abort_retry` | Pi's defaults match Raku; `abort` already aborts retries. |
| `get_last_assistant_text`, `get_messages` | Raku builds the transcript from the stream. |
| Codemode, virtual models | Already work inside Pi through the model catalog and tool rows. |

---

## 6. Verification

- Unit tests per phase in `crates/raku-core/src/driver/pi.rs` (scripted-stdout
  harness), plus wire-codec round-trip tests in `driver_wire.rs` and `daemon.rs`
  for any protocol change, and live-RPC tests next to
  `pi_context_usage_against_the_real_rpc`.
- Validate visible changes in the freshly rebuilt, signed `Raku Debug.app`
  managed by `bun ./scripts/dev.ts` against live Pi:
  - Phase 1: `/compact <focus>` and non-zero cost updating after a turn and
    resetting after rewind.
  - Phase 2: attached image on vision model vs text-only model, and after model
    switch / rollback.
  - Phase 3 (if built): pending-steer visibility during a long tool call, Stop
    withdrawing the steer without a follow-up run, and Stop + immediate next
    prompt.
  - Phase 4: scratch extension calling `notify` (in-turn and idle, all three
    severities) and `setStatus` (ANSI-styled text, cleared on exit/rollback).
  - Phase 5 (if built): approval, denial, Cancel while waiting, parallel tool
    calls, mode switch restart, and startup failure when `permission.ts` fails
    to load.
- Accessibility: pending-steer pills, notices, status lines, and approval cards
  must pair icons/text with color and remain keyboard operable with visible
  focus.
- Performance: all new state updates happen when events arrive; `render` and
  row builders read only in-memory state with zero I/O or per-frame parsing.
