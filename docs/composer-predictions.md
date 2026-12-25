# Composer Predictions

Design for post-turn, empty-composer next-prompt ghost text in Raku. Written
against pinned GPUI revision `94515a4`, `PROTOCOL_VERSION = 28`, and verified
against installed CLIs (`claude 2.1.341`, `codex 0.177.3`, `pi 1.10.0`,
`agy 1.6.1`).

---

## 1. Summary & Non-Goals

**Core ownership split:** the provider and daemon own generation and
cancellation; the desktop owns eligibility, acceptance, dismissal, and
presentation. The daemon does not have the UI and queue state required to make
composer eligibility decisions on its own.

**Shipping posture:**

- Opt-in via `composer_predictions_enabled` (default `false`), with explicit
  Settings copy stating that each prediction issues an extra background request
  against the session's prompt cache.
- Native support for **Claude Code** and **Codex CLI**; **Pi** and **Antigravity**
  are sampled by Raku on the session's own provider and model (§5.3, §5.4).
- Ghost text appears only in an empty composer after a clean, user-initiated
  turn completes. Pressing `Tab` or `Right` inserts editable text into the
  composer without sending; `Escape` dismisses. `Enter` never accepts or sends
  a prediction.

**Non-goals (v1):**

- **Mid-typing LLM prefix completion.** Keystroke-debounced calls exhaust quota
  and collide with `/`, `@`, and mode-switching hotkeys (see Gemini CLI
  `#19974`).
- **Cross-provider `text_generation` fallback.** Raku's
  `text_generation` target ([text_generation.rs](../src/app/text_generation.rs))
  may point to a different provider chosen for titles and reasoning headlines;
  sending conversation tails and tool outcomes across providers is a separate
  data-sharing decision requiring explicit consent.
- **Persistence or replay.** Predictions are never written to SQLite, the
  transcript, or the daemon replay journal. Reconnecting or restarting drops any
  in-flight or displayed prediction.
- **Speculative tool execution.** Copy-on-write overlay execution (like Claude
  Code's internal `speculation.ts`) carries high complexity and unverified ROI.
- **Adaptive unused-streak backoff.** Defer until live usage data justifies it.
  If added later, count only **shown and ignored** suggestions locally on the
  desktop (not requests, null responses, filtered results, or hidden sessions).
- **`Enter`-to-accept/send.** Explicitly forbidden.

---

## 2. Industry Precedent & Pitfalls Avoided

| Agent | Post-turn empty-composer ghost text | Mid-typing autocomplete | Architecture |
|---|---|---|---|
| **Claude Code** | Yes (CLI, Desktop, VS Code, SDK) | No | Forked query reusing parent model, tools, and KV cache (`runForkedAgent`); denies tools client-side via `canUseTool` |
| **OpenAI Codex** | Yes (Desktop, ChatGPT Work; removed from CLI/TUI) | No | App-server `thread/sample` ephemeral fork with `SampleInterceptor`, 30s timeout, 64 KiB cap; proprietary client gating and remote sampling |
| **VS Code / Copilot** | Yes (Next Action Prediction, Dec 2026) | Prefix-match of active NAP reply only | Runtime-pushed (`@microsoft/copilot-sdk`) `reply`, `steer`, `answers`, `planReviews` over `x-vscode-nap`; `externalInstruction` warning |
| **T3 Code** | Yes (default on, Dec 2026) | No | Consumes native Claude SDK `promptSuggestions` and calls Codex `thread/sample` (`effort: "low"`, `turnTrigger: "automation"`, no `disableMcp`); in-memory server map |
| **OpenCode** | In progress (PR `#70391`, flagged off) | Third-party TUI plugin only | Server-side in-memory append onto exact last-step model/system/tools/messages prefix with `NO_SUGGESTION` sentinel |
| **Cursor** | No (tried and declined Oct 2026) | Yes (Autocomplete for Agent) | Mid-typing completion grounded in recent diffs, files, and plan files; declined post-turn prediction over per-turn LLM cost |
| **Gemini CLI** | No | Removed (PR `#19974`, Feb 2026) | Was 250ms debounced `gemini-2.5-flash-lite` prefix call with no chat history; removed for quota burn |

Concrete failure modes this design explicitly avoids:

- **2× cache-read spend & prefix cache busting.** Re-reading a warm KV cache at
  0.1× (or 0.05×) per token still adds a second full cache-read pass per turn
  (measured via proxy in `anthropics/claude-code#89659`). Altering tool schemas
  (`tools: []`) or unverified parameter overrides breaks the cache key.
- **Codex MCP stdio process/RSS leaks (`openai/codex#54700`).** In Codex
  `0.177.3`, `disableMcp: true` suppresses MCP startup **only** when
  `disable_mcp && Responses Lite && AdditionalTools` all hold. Because
  `ThreadSampleParams` uses ordinary Serde deserialization, older CLIs silently
  ignore unknown optional fields, so a retry-without-`disableMcp` fallback
  cannot verify enforcement.
- **`Enter` auto-submit hazards.** Claude Code added `Enter` accept+submit in
  `2.0.70` and reverted it in `2.1.136` after stray `Enter`, voice-dictation
  pauses, and pasted-image submissions triggered unintended actions
  (`#29343`, `#16032`, `#20439`).
- **Timing races & stale-turn leakage.** Background calls can finish before the
  main turn leaves streaming state (`anthropics/claude-code#23859`), take
  18s–30s on long threads (`openai/codex#56925`), or outlive steered/rolled-back
  turns (T3 Code `#33706`, `#57123`).
- **Transcript contamination & prompt injection.** Synthetic markers,
  attachment captions, and command-like suggestions (e.g. `/compact`, which
  takes a privileged path in [runtime.rs](../src/app/runtime.rs#L3042-L3061))
  must never leak into the composer.
- **Async composer reflow.** Putting a long prediction into an auto-sizing text
  layout resizes the composer and shifts the transcript when the prediction
  arrives.

---

## 3. Ownership Model & Request Lifecycle

The daemon cannot run the full eligibility policy by itself.
`WireDriverStartOptions` and `WireSessionOptions`
([protocol.rs](../crates/raku-protocol/src/protocol.rs#L315-L355)) carry
provider configuration, `read_only`, delegation, and host-tool metadata, but
they do not know:

- which session is selected in the foreground,
- the current composer draft, attachments, or pending session-link imports,
- queued messages, pending submissions, or checkpoint-delayed queue drains,
- dismissed `follow-up` cards, active permissions, or user-input questions,
- the desktop's final transcript settlement and `split_follow_up` parse
  ([runtime.rs](../src/app/runtime.rs), [streaming.rs](../src/app/streaming.rs),
  [follow_up.rs](../src/app/follow_up.rs#L140-L159)).

Because of that split, the two native providers use different triggers:

- **Claude (provider-pushed).** `--prompt-suggestions` is passed at launch on
  eligible interactive root sessions. The driver arms suggestion delivery only
  after a genuine, successful, user-initiated `result` settlement (never parked
  turns or unsolicited background wakes) and disarms immediately on the next
  submission, before `TurnStarted`. Desktop-only conditions (e.g. a `follow-up`
  card or non-empty draft) can suppress display after Claude has already
  generated the suggestion; Settings must disclose this difference.
- **Codex (desktop-triggered / demand-driven).** Sampling in Codex's
  `turn/completed` handler would race desktop message finalization, pending
  questions, checkpoints, and queued-message drains. Instead, after the desktop
  finishes draining the completion batch and queue transitions for an eligible
  foreground session, it issues a fire-and-forget sample request keyed by the
  runtime's completion token. The daemon checks its native completion identity,
  deduplicates, runs `thread/sample`, and sends `thread/sample/cancel` on
  invalidation or timeout.

```mermaid
sequenceDiagram
    participant C as "Codex / Claude CLI"
    participant D as "Daemon Driver"
    participant UI as "Desktop (SessionRuntime)"

    Note over C,UI: "Codex (demand-driven)"
    C->>D: "turn/completed (id, status=completed)"
    D->>D: "Record completion_token -> native turn_id"
    D->>UI: "TurnFinished (replayable)"
    UI->>UI: "Drain batch, check follow-up, queues, eligibility"
    UI->>D: "request_prompt_suggestion (completion_token)"
    D->>C: "thread/sample (threadId, expectedTurnId, disableMcp)"
    alt "Invalidated or 15s timeout"
        UI->>D: "cancel_prompt_suggestion (completion_token)"
        D->>C: "thread/sample/cancel (request_id)"
    else "Valid text"
        C-->>D: "sourceTurnId + text"
        D->>D: "Filter via composer_prediction.rs"
        D->>UI: "send_ephemeral: PromptSuggestionUpdated (completion_token, text)"
    end

    Note over C,UI: "Claude (provider-pushed)"
    C->>D: "result (user-initiated, not parked)"
    D->>D: "Arm completion_token"
    D->>UI: "TurnFinished (replayable)"
    C-->>D: "prompt_suggestion (suggestion)"
    D->>D: "Check armed token + filter"
    D->>UI: "send_ephemeral: PromptSuggestionUpdated (completion_token, text)"
```

---

## 4. Protocol, Ephemeral Delivery & Correlation

### 4.1 Capabilities & Settings

- **`ProviderCapabilities`** ([capabilities.rs](../crates/raku-protocol/src/capabilities.rs#L28)):
  add `composer_prediction: ComposerPredictionSupport`:

```rust
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ComposerPredictionSupport {
    None,
    /// Runtime pushes suggestions automatically after settled turns (Claude).
    NativePush,
    /// Desktop requests a sample after settlement checks complete (Codex, Pi,
    /// Antigravity).
    NativeSample,
}
```

| Provider | `composer_prediction` |
|---|---|
| Claude | `ComposerPredictionSupport::NativePush` |
| Codex | `ComposerPredictionSupport::NativeSample` |
| Pi | `ComposerPredictionSupport::NativeSample` |
| Antigravity | `ComposerPredictionSupport::NativeSample` |

- **Settings** ([settings.rs](../crates/raku-protocol/src/settings.rs)):
  add `composer_predictions_enabled: bool` (default `false`).

### 4.2 Wire Protocol Changes

Bump `PROTOCOL_VERSION` from `28` to `29` in
[protocol.rs](../crates/raku-protocol/src/protocol.rs#L24) and update both wire
codecs (`crates/raku-protocol/src/driver_wire.rs` and the duplicate codec path
in `crates/raku-core/src/daemon.rs`):

- **Event** on `DriverEvent` ([model.rs](../crates/raku-protocol/src/model.rs#L3215)):

```rust
PromptSuggestionUpdated {
    /// Mandatory per-runtime monotonic completion token mapped to the local
    /// turn UUID at settlement.
    completion_token: u64,
    /// Filtered single-line suggestion, or `None` to clear.
    text: Option<String>,
},
```

  Wire kind: `"promptSuggestionUpdated"`.

- **Commands** on `Command` ([protocol.rs](../crates/raku-protocol/src/protocol.rs#L113))
  and `DriverControl` ([driver/mod.rs](../crates/raku-core/src/driver/mod.rs)):
  - `request_prompt_suggestion(completion_token: u64)`
  - `cancel_prompt_suggestion(completion_token: u64)`

  Both are no-ops for drivers that do not support demand-driven sampling.

### 4.3 Truly Ephemeral Delivery

Adding a `DriverEvent` variant and forwarding it through `events.send` in
[daemon.rs](../crates/raku-core/src/daemon.rs#L957-L973) would push predictions
into the daemon replay journal, advance persisted cursors in
[raku-client/src/driver.rs](../crates/raku-client/src/driver.rs#L289-L305),
and trigger `save()`, `queue_reasoning_headlines()`, and row remeasurement in
[runtime.rs](../src/app/runtime.rs#L3961-L4006).

Instead:

1. Route `DriverEvent::PromptSuggestionUpdated` through
   `EventSink::send_ephemeral`
   ([server.rs](../crates/raku-core/src/server.rs#L113)) so it is never stored
   in `state.journal`. Note that `Hub::emit(..., false)`
   ([server.rs](../crates/raku-core/src/server.rs#L581-L606)) still assigns a
   monotonic `sequence` number, so client `RuntimeEventCursorAdvanced` ordering
   remains consistent.
2. Classify `PromptSuggestionUpdated` as **presentation-only** in the desktop
   event pump ([runtime.rs](../src/app/runtime.rs)): update only the runtime's
   in-memory prediction slot and call `cx.notify()`. Do not call `save()`, do
   not scan reasoning headlines, and do not remeasure transcript rows.
3. Store prediction state on `SessionRuntime` ([app.rs](../src/app.rs#L844))
   alongside runtime-only extension status. Clear it on disconnect, runtime
   replacement, or reconnect.

### 4.4 Completion-Token Correlation

Never use an optional `turn_id: Option<String>` — it conflates three distinct
identities:

- Raku's local turn `Uuid`,
- Codex's native turn ID,
- Claude's `prompt_suggestion` message UUID (which carries no source-turn ID).

Instead, assign a mandatory per-runtime monotonic `completion_token: u64` when a
user-initiated turn settles cleanly and map it to the local turn `Uuid` at
settlement. Carry that token on `PromptSuggestionUpdated`, demand-driven sample
and cancel requests, acceptance, and dismissal. Never attach an uncorrelated
prediction to "whichever turn happens to be latest on arrival."

*(Note: include `completion_token: u64` alongside settlement when coordinating
between daemon and desktop — either on `TurnFinished` or as a paired settlement
field — so both sides agree on the exact token before any sample or push is
matched.)*

---

## 5. Provider Specifications

### 5.1 Claude Code (`claude_cli.rs`, `driver/claude.rs`)

- **Flag probing:** extend the existing executable-keyed help probe in
  [claude_cli.rs](../crates/raku-core/src/claude_cli.rs) to detect
  `--prompt-suggestions`. Do not introduce a separate probe.
- **Launch gating:** pass `--prompt-suggestions` in `configure_stream_command`
  ([claude.rs](../crates/raku-core/src/driver/claude.rs#L820)) for interactive
  root sessions when `composer_predictions_enabled` is `true`. Never pass it in
  `configure_read_only_command`
  ([claude.rs](../crates/raku-core/src/driver/claude.rs#L775)), subagents,
  group members, or automations.
- **Settlement arming:** `result` handling in
  [claude.rs](../crates/raku-core/src/driver/claude.rs#L3458-L3504) can park
  the turn when detached subagents are still live (`TurnParked`) and can also
  run on unsolicited background wakes. Arm suggestion delivery (with a fresh
  `completion_token`) **only** on a genuine, successful, user-initiated
  `TurnFinished { success: true, .. }`. Disarm immediately on the next
  `prompt`, `steer`, or `cancel` (before `TurnStarted` returns). Drop late or
  ambiguous `prompt_suggestion` frames.
- **Dynamic toggle:** do **not** assume `apply_flag_settings`
  ([claude.rs](../crates/raku-core/src/driver/claude.rs#L144)) toggles prompt
  suggestions dynamically — Raku's existing probe only checks an empty settings
  overlay for effort. The installed Claude `2.1.341` binary exposes
  `set_prompt_suggestions_paused`, whose embedded description warns that some
  versions acknowledge the request while continuing generation. Treat it as an
  optional optimization pending Phase 0 live verification. On mid-session
  disable, suppress display immediately in Raku without restarting the active
  Claude process, and document in Settings that provider-side generation stops
  on the next session launch (unless pause is verified).
- **Hook hygiene:** if Raku configures Claude hooks later, never return
  `additionalContext` from `SubagentStop` for `prompt_suggestion` forks (avoids
  the 9–12 request amplification loop observed on Claude Code `2.1.291`).

### 5.2 Codex CLI (`driver/codex.rs`)

- **Compatibility range:** target tested CLIs (`codex >= 0.177.3`, where
  `thread/sample` and `thread/sample/cancel` exist). Do **not** retry without
  `disableMcp` on error — Serde silently ignores unknown optional fields on
  older builds. Do **not** call `thread/prediction/request` (still returns
  `method_not_found` in `0.177.3`).
- **Capture native turn identity before clearing:** the `turn/completed` handler
  at [codex.rs](../crates/raku-core/src/driver/codex.rs#L3206-L3245) clears
  `*turn_id.lock() = None` immediately. Capture and validate `/turn/id` before
  clearing it, require explicit `status == "completed"`, reject
  `stream_state.maintenance_turn`, and consume each completion at most once when
  storing `(completion_token -> native_turn_id)`.
- **Sample request:** on `request_prompt_suggestion(completion_token)` (over the
  existing `experimentalApi: true` pipe), verify the token matches the latest
  consumed completion and has not already been sampled, then send
  `thread/sample` with:
  - `threadId`
  - `expectedTurnId`
  - nonblank `prompt` (see §6)
  - `turnTrigger: "composer_predictions"`
  - `disableMcp: true`
  - `effort: "low"` (Codex `0.177.3` restricts effort overrides to OpenAI models
    that support cache-preserving updates; still log
    `cachedInputTokens / inputTokens` in debug output to catch regressions)
- **Response validation & error isolation:** register the RPC in
  `BackgroundRpcState` / `PendingBackgroundRpc`
  ([codex.rs](../crates/raku-core/src/driver/codex.rs#L119-L160)). Consume
  failed, cancelled, unsupported, and late sample responses **before** the
  generic RPC error handler
  ([codex.rs](../crates/raku-core/src/driver/codex.rs#L2880-L2894)), otherwise
  a failed optional prediction surfaces an error toast and contaminates
  `last_driver_error`. Verify `sourceTurnId` matches `expectedTurnId`; treat
  `text: null` as normal abstention.
- **Cancellation & timeout:** enforce a 15-second timeout. On invalidation or
  timeout, send `thread/sample/cancel` with the original request ID, consume its
  ack silently, and retain enough bookkeeping to discard late replies. Never
  block the reader or writer thread awaiting a sample.
- **MCP isolation gate (Phase 0 blocker):** because `disableMcp: true` only
  skips MCP startup on Responses Lite + `AdditionalTools`, verify repeated
  sampling against a real stdio MCP fixture (surviving child process count and
  RSS) before enabling Codex predictions broadly. Treat unknown MCP
  configurations conservatively if startup leaks outside that path.

### 5.3 Pi (`driver/pi.rs`, `resources/pi/prompt-prediction.ts`)

Verified against `pi 1.11.0`. `fork` switches the active session on disk, so it
is never used for a prediction. A bundled extension samples beside the session:

- **Exact prefix.** It keeps the last request's messages from
  `context_with_system` (after every other extension's changes), adds the final
  reply and the shared prompt, and calls `modelRegistry.streamSimple` with the
  session's model, session ID, and thinking level. Changing the level would
  lose the provider's cache. A live two-turn check read 97-98% of the input
  from cache and answered in 1-4 seconds.
- **No side effects.** Nothing enters the conversation, and a tool call in the
  answer is discarded. The spend is recorded with `appendUsage`.
- **Request.** RPC has no custom requests, so Raku sends the extension command
  `/raku-predict-next {token, prompt}`; without arguments it cancels. Pi would
  send an unknown command to the model as a prompt, so the driver issues no
  completion token until `get_commands` lists it, and hides it from the menu.
- **Answer.** `setStatus` under the reserved key `raku:prompt_prediction`,
  consumed before extension statuses are shown. Every request gets one, with a
  null text on failure, abstention, cancellation, or the 20-second timeout. The
  driver releases its sampling slot after 25 seconds regardless.
- **Launch gating.** The extension loads only when the setting is on at launch,
  because it keeps a copy of each request.

### 5.4 Antigravity (`driver/agy/prediction.rs`)

Verified against `agy 1.6.4`. ACP exposes no prediction request, and a prompt in
a forked session could call tools. Each prediction is a headless `agy -p` run:

- **Context.** The last four turns seen by this runtime, trimmed (the start of
  requests, the end of replies). A resumed session has none until a turn ends.
- **No tools.** `--agent raku-next-prompt` with `excludeDefaultComponents: true`,
  loaded from a directory of Raku's own, declares no tools and drops agy's
  prompt: about 35,000 input tokens become 700-6,000, uncached. A run whose
  `init` event does not name the agent is stopped.
- **Model.** The session's current model, at `low` effort where it has levels.
- **Cleanup.** agy saves every headless run. The ID arrives in `init`, before
  the model is asked, so cancelled runs wait for it. Raku then runs
  `agy conversations clean --yes <id>` and removes the leftover `brain/<id>`.
- **Known costs.** A run takes about 7 seconds, 3 of them startup, and starts
  the user's global MCP servers; agy has no switch for that. Timeout: 30 seconds.

---

## 6. Prompting, Filtering & `follow-up` Mutual Exclusion

### 6.1 Shared Prompt (Codex, Pi, Antigravity)

- Instruct the model to predict the human user's literal next message in their
  own language and style, single line, concise (target ≤ 100 characters), no
  quotes, no prefix, no tool calls.
- Instruct it to never mimic automatic notifications, Raku metadata markers, or
  assistant voice.
- Require the literal sentinel `NO_SUGGESTION` when no next step is obvious
  (pure Q&A, finished work, errors needing user diagnosis, or open-ended
  ambiguity).

### 6.2 Shared Sanitizer & Filter (`crates/raku-core/src/composer_prediction.rs`)

Run on **every** provider's output, including Claude's native suggestions:

1. **Line & quote normalization:** normalize CRLF, trim, require **exactly one**
   non-empty line (reject multiline outputs), strip symmetric outer quotes
   (`"`, `'`, `` ` ``, `“”`), collapse internal whitespace.
2. **Length & script bounds:** reject strings longer than **100 Unicode chars**
   (do not truncate — dropping a trailing qualifier can invert meaning). Do not
   use space-delimited word counts, which break CJK/Thai. Require at least one
   alphanumeric character (`char::is_alphanumeric`).
3. **Control & directional safety:** reject ASCII/Unicode control characters and
   invisible bidi/directional overrides (`U+202A..=U+202E`, `U+2066..=U+2069`,
   `U+200E`, `U+200F`, `U+061C`).
4. **Command exclusion:** reject leading `/` command-like outputs so a predicted
   message cannot become a privileged composer operation (e.g. `/compact` in
   [runtime.rs](../src/app/runtime.rs#L3042-L3061)) or trigger the slash menu.
5. **Sentinel, refusals, labels, and filler:**
   - Reject exact `NO_SUGGESTION`, `none`, `nothing`, `nothing to suggest`,
     `stay silent`, bare `done`, and whole-text `(...)` / `[...]`.
   - Reject explicit label prefixes (`suggestion:`, `next prompt:`, `user:`,
     `assistant:`). Do **not** use Claude Code's broad `/^\w+:\s/` regex, which
     drops valid conventional-commit prompts like `fix: handle nil`.
   - Reject assistant-voice openings (`let me`, `i'll`, `here's`, `sure,`,
     `would you like`, etc.).
   - Reject evaluative filler via **full-string** match (`thanks`, `thank you`,
     `looks good`, `lgtm`, `nice`, `great`, `perfect`, `ok`, `okay`), not
     unanchored substring match (which drops `"greater-than"`).
6. **Raku-specific markers & echoes:** reject text containing `[[raku-`,
   ```` ```follow-up ````, ```` ```sh run ````, attachment-only bootstrap text,
   or an exact match of the user's previous prompt.

### 6.3 Mutual Exclusion with `follow-up` Cards

Run `split_follow_up` ([follow_up.rs](../src/app/follow_up.rs#L26)) **once** on
the settled assistant message at completion (covering both `follow-up` and
`followup` spellings and unclosed-fence rules). If a follow-up card is present:

- Do not request a Codex sample.
- Permanently suppress prediction for that `completion_token` (so dismissing
  the card later never reveals a hidden ghost prediction).

---

## 7. GPUI Input, Keybindings & Accessibility

### 7.1 `raku-input` Ghost Prediction Slot (`crates/raku-input/src/lib.rs`)

- Add a dedicated `prediction: Option<SharedString>` field and
  `set_prediction(&mut self, prediction: Option<SharedString>, cx: &mut Context<Self>)`
  method. Do **not** overwrite `placeholder` — locale reloads and
  `sync_group_composer_placeholder` mutate it independently.
- **No layout reflow:** keep prediction rendering out of `InputElement`'s
  auto-sizing text layout so async arrival never grows the composer or shifts
  the transcript. When `content` is empty and `prediction` is `Some`:
  - Suppress the ordinary placeholder.
  - Paint the prediction as a **single-line ellipsized overlay**, reusing the
    shaping and truncation approach of `paint_trailing_hint`
    ([raku-input/src/lib.rs](../crates/raku-input/src/lib.rs#L3450)) and
    `ghost_text_color`
    ([raku-input/src/lib.rs](../crates/raku-input/src/lib.rs#L3439)) so macOS
    light-theme glyph dilation remains handled. (Existing trailing hints require
    non-empty content and serve slash-command arguments.)
  - Reserve trailing horizontal space for the `Tab` badge.
- **Acceptance path:** insert text using `ComposerInput::replace_range(0..0, text, cx)`
  ([raku-input/src/lib.rs](../crates/raku-input/src/lib.rs#L4342)). Its splice
  creates a discrete undo step, moves the caret to the end, and emits `Edited`.
  Do **not** use `set_content`, which resets undo history.

### 7.2 Composite GPUI `KeyContext` (`src/app/composer.rs`, `src/app/composer_history.rs`)

In pinned GPUI `94515a4`, `Div::key_context` assigns a single context (repeated
calls overwrite rather than stack), and `composer_history_available`
([composer_history.rs](../src/app/composer_history.rs#L79)) returns `true` on
nearly every eligible empty composer. Separate `.when(..., |card| card.key_context(...))`
branches will break either history or prediction.

Instead, emit a **single composite `KeyContext`** on the composer card:

| Active state | Card `key_context` |
|---|---|
| Autocomplete actionable | `"ComposerAutocomplete"` |
| Autocomplete loading | `"ComposerAutocompleteLoading"` |
| Both history and prediction eligible | `"ComposerHistory ComposerPrediction"` |
| History only | `"ComposerHistory"` |
| Prediction only | `"ComposerPrediction"` |

- Define `actions!(composer_prediction, [AcceptPrediction, DismissPrediction]);`.
- Bind on `"ComposerPrediction > TextInput"`, registered after input
  initialization:
  - `tab` → `AcceptPrediction`
  - `right` → `AcceptPrediction`
  - `escape` → `DismissPrediction`
- Preserve `Up` / `Down` / `Ctrl-P` / `Ctrl-N` history bindings, `Shift-Tab`
  focus traversal/mode cycling, `TextInput::Clear`, and root `CancelTurn`.
- **`Enter` is unbound.**

### 7.3 Shared Eligibility Predicate & Invalidation

Use a single helper shared by rendering **and** revalidated inside
`AcceptPrediction` / `DismissPrediction` (because a rendered binding can outlive
the state that enabled it). It returns `Some((completion_token, &str))` only
when all hold:

- `composer_predictions_enabled` is `true`
- Selected foreground session matches the prediction's session and active
  `completion_token`
- Not a group chat, not busy, not preparing (`submission_preparations` /
  `response_fork_preparations`), no queued messages
- No pending permission, `pending_user_input`, pending plan, or `follow-up` card
  (nor a `completion_token` suppressed at settlement by a `follow-up` card)
- Composer content is truly empty, no attachments, no pending session-link
  imports, no IME marked range (`marked_range` is `None`)
- No autocomplete popup (including loading state) and not actively browsing
  recalled history
- Token has not been accepted, dismissed, or invalidated

**One-shot lifecycle:** invalidate the token on the first real edit,
acceptance, or dismissal. Deleting a draft or pressing Undo after acceptance
must **not** resurrect the ghost.

### 7.4 Accessibility & Performance

- Do not distinguish predictions from the idle placeholder by gray color alone:
  render a compact, visible trailing `Tab` badge that is clickable with the mouse
  without stealing focus. Do not add a second focus trap inside the composer;
  keyboard users can dismiss with `Escape` and continue normal focus traversal.
- No decorative animations (respects `reduce_motion` by construction).
- Zero per-frame I/O: lookup in `render_composer` is O(1) in-memory against
  `SessionRuntime`.
- Concurrency cap: at most one outstanding sample per runtime, plus a modest
  global concurrency limit across sessions.

---

## 8. Phased Implementation & Verification Plan

| Phase | Scope | Gate |
|---|---|---|
| **0** | Live CLI spikes (no product code): verify Claude `2.1.341+` `--prompt-suggestions` frame shape and `set_prompt_suggestions_paused`; verify Codex `0.177.3+` `thread/sample` + `thread/sample/cancel` against a live stdio MCP server fixture (child process count, RSS) and record `cachedInputTokens / inputTokens` with `effort: "low"` | Must pass before Phase 2/3 broad enablement |
| **1** | Shared plumbing & UI: `PROTOCOL_VERSION = 29`, `ComposerPredictionSupport`, `PromptSuggestionUpdated` via `send_ephemeral` + presentation-only pump handling, `completion_token` on `SessionRuntime`, `composer_prediction.rs`, Settings toggle (default `false` + cost disclosure), `raku-input` single-line ellipsized overlay + `Tab` badge + composite `KeyContext` + `replace_range` accept | Unit & GPUI key-dispatch tests |
| **2** | Claude native driver: extend `claude_cli.rs` probe, `--prompt-suggestions` launch gating, parked-turn/wake-safe arming/disarming, immediate local suppression on mid-session disable | Live Claude CLI validation |
| **3** | Codex demand-driven sampler: desktop-triggered foreground sample after drain, `BackgroundRpcState` silent error/cancel consumption, `thread/sample/cancel` on timeout/invalidation | Phase 0 MCP/cache gate passed |

### High-Value Test Matrix

- **Staleness & lifecycle:** late suggestion arriving after a new prompt; parked
  Claude turns with detached subagents and unsolicited background wakes;
  reconnect/replay leaving no stale ghost; rollback / Edit-from-here; queue
  drains delayed by checkpoints; async user-input questions surviving turn
  completion.
- **Mutual exclusion:** turn ending with a `follow-up` (and `followup`) card
  suppresses sampling and dismissing the card does not reveal a ghost.
- **Input & GPUI dispatch:** simultaneous `ComposerHistory` +
  `ComposerPrediction` bindings (`Up`/`Down` vs `Tab`/`Right`/`Escape`);
  `Escape` vs `TextInput::Clear` and root `CancelTurn`; autocomplete loading
  taking priority; `Enter` and `Shift-Tab` unaffected; IME marked-range guard;
  undo after `Tab` acceptance does not resurrect the ghost; pending
  session-link import guard.
- **Filter edge cases:** CJK single-line text under 100 chars; oversized text
  rejected (not truncated); conventional commits (`fix: handle nil`) accepted;
  leading `/compact` rejected; bidi overrides and control chars rejected;
  `"greater-than"` accepted while `"great"` rejected; `[[raku-...]]`,
  ```` ```follow-up ````, ```` ```sh run ````, and exact prior-turn echoes
  rejected.
- **Codex MCP & error isolation:** repeated `thread/sample` calls with a live
  stdio MCP process (no growing child count or RSS); failed, cancelled, and
  unsupported sample responses never trigger error toasts or set
  `last_driver_error`.
