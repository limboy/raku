# Group Chat Discussion Mode

**Status: Proposed design.** Replaces the baseline `docs/group-chat.md` spec
(Phases 0–3, per-message routing, and Edit & Resend have already landed; see
git history for the baseline group-chat implementation).

Discussion Mode adds a single-trigger, bounded, self-converging debate flow to
Raku Group Chats. The user submits a topic once; members answer independently in
parallel, then iterate in turn around a shared **Current Conclusion** until they
converge, hit a clear user-decision point, or reach the round cap — with **no
Coordinator model** and deterministic scheduling owned by Raku.

---

## 1. Goals and Non-goals

### Goals

- **Hands-off convergence on a topic.** Submit once and let the group run up to
  a hard cap (default **5 rounds**, configurable `1..=5`; setting the cap to `1`
  covers single-round manual discussion).
- **Independent first pass, anchored iteration.** Round 1 runs in parallel so
  members are not anchored on each other. Rounds 2–N run sequentially in a fixed
  ring around one evolving **Current Conclusion**.
- **Shared conclusion, author-owned stances.** Any member can revise the shared
  conclusion, but each member's one-line stance is owned exclusively by that
  member. Rewriting the conclusion can never silently erase another member's
  objection or reservation.
- **Deterministic termination in Raku.** No moderator/Coordinator LLM, no
  semantic judging by code, and immediate mid-round stop as soon as everyone has
  reviewed the latest change.
- **Safe read-only execution.** Discussion runs under true read-only access via
  lazy per-round runtime sync, creates no workspace checkpoints, and restores
  writer access automatically on the next normal user message.

### Non-goals

- **No Coordinator or moderator agent.** Group chats continue to have no
  group-level provider or model.
- **No autonomous member-to-member `@` scheduling queues.** Turn order stays
  deterministic.
- **No automatic post-discussion LLM summary.** Members confirmed the final
  `Current Conclusion`, not a post-hoc rewrite by one model. Summary generation
  is an explicit on-demand action.
- **No auto-resume across app restarts.** Like normal `ActiveRound`s, an
  in-progress discussion lives in memory; settled replies and the last
  conclusion snapshot stay persisted, and interrupted members can be inspected
  or retried as usual.

---

## 2. Core Model: Shared Conclusion + Author-Owned Stances

A discussion's live state is split into two orthogonal parts:

1. **Current Conclusion (`v1`, `v2`, …)** — A short, bulleted statement of the
   group's current best answer (target **5–8 concise bullets**), applicable to
   design debates, code reviews, and debugging investigations alike. Any member
   may propose a new version (`vN+1`) accompanied by a one-line `CHANGE` note.
2. **Member Stances (`member_id → MemberStance`)** — Owned strictly by each
   member and stored verbatim by Raku. Only that member's own turn updates its
   stance line.

```rust
pub struct DiscussionConfig {
    /// Total rounds including Round 1 (parallel). Default 5, range 1..=5.
    pub max_rounds: u8,
}

pub enum DiscussionAction {
    /// Accepts `current_version` as-is.
    Agree,
    /// Proposes `current_version + 1` with a new conclusion body.
    Revise,
    /// Flags a trade-off or empirical question that discussion cannot resolve.
    NeedDecision,
}

pub struct ConclusionVersion {
    pub version: u32,
    pub author_id: Uuid,
    pub author_name: String,
    /// One-line summary of what changed from v{version-1} (empty for v1).
    pub change_note: String,
    /// Short bulleted conclusion body.
    pub body: String,
    pub round: u8,
}

pub struct MemberStance {
    pub action: DiscussionAction,
    /// The conclusion version this stance was recorded against.
    pub version: u32,
    /// Author-written one-line stance: what changed since Round 1 / prior turn,
    /// key rationale for agreeing, or the exact question needing user decision.
    pub note: String,
}

pub enum DiscussionOutcome {
    /// Every remaining active participant confirmed `current_version`.
    Consensus,
    /// Full review pass completed with at least one `NeedDecision` and no new `Revise`.
    NeedsDecision,
    /// Hit `max_rounds` before a clean pass completed.
    RoundCapReached,
    /// User pressed Stop.
    StoppedByUser,
    /// Active participants dropped below 2 (errors or member removal).
    Incomplete,
}
```

### Stale Stance Invariant

Every `MemberStance` binds to the `version` it evaluated. Whenever a member
submits `Revise` and advances `current_version` from `v_k` to `v_{k+1}`:

- The reviser is immediately recorded as confirming `v_{k+1}`.
- Every other member whose `stance.version < current_version` is treated as
  **stale** and rendered as **Pending review (last: `v_k`)** until that member
  speaks on `v_{k+1}`.

The UI must never display a member's `Agree` from `v_k` as if it approved
`v_{k+1}`.

---

## 3. Lifecycle and State Machine

An entire discussion runs as **one long `ActiveRound`** backed by **one
`AgentTurn`** on the group session. That keeps Stop, read-only enforcement,
collapsible transcript rendering, and Edit & Resend aligned on a single turn
boundary.

### Triggering and Participants

- **Primary entry (Composer route).** Extend `GroupRoute` with an optional
  one-shot `discussion: Option<DiscussionConfig>` choice in the composer's
  recipient/order control (e.g., `Discuss · Until consensus (max 5)` with cap
  selectable `1..=5`). Like other route fields, it is spent by the sent
  message and survives the queue.
- **Participant resolution.** Reuse `GroupSpec::routed_members`:
  - If the prompt explicitly `@`-mentions members, only those members
    participate, in mention order.
  - Otherwise, all active members participate, in roster order.
  - Discussion requires **at least 2 active participants**. If fewer than 2
    resolve, the composer control is disabled (or falls back to a normal round
    with a notice).
- **Optional post-round entry.** Starting a discussion from an already-settled
  round skips Round 1 and enters directly at Round 2 using the previous round's
  addressed active participants (or all active members if the previous round
  addressed only 1 member).

### Round Progression

| Phase | Mode | Behaviour |
| --- | --- | --- |
| **Round 1** | `Parallel` | All participants answer the topic independently using `ActiveRound.boundary` so nobody sees peers' replies. No conclusion version or stance tag is emitted. |
| **Round 2, Speaker 1** | `InTurn` | First participant in the ring synthesizes **all** Round 1 replies into **Current Conclusion `v1`**. Prompt explicitly forbids copying only its own Round 1 answer. Sets `current_version = 1`. |
| **Round 2 (rest) – Round `N`** | `InTurn` | Participants cycle in fixed ring order. Each reads the latest `group_delta` and emits `Agree`, `Revise` (creating `vN+1`), or `NeedDecision`, plus their one-line `STANCE`. |

Round counting is bounded strictly by total member turns after Round 1: at most
`(max_rounds - 1) * initial_participant_count` sequential review turns (for 3
members and `max_rounds = 5`, at most `3 + 12 = 15` total turns). Mid-discussion
user steers never extend this budget.

### Single Unified Termination Rule

Evaluated immediately after **every** member reply settles (stopping mid-round
as soon as the condition holds):

> **After any new content appears, stop as soon as every other active
> participant has reviewed it without introducing further new content.**

What constitutes **new content** (resets the `reviewed_since_change: HashSet<Uuid>`
set):

1. **`Revise`** — Bumps `current_version` to `vN+1`, clears
   `need_decision_triggered_on_version`, and sets `reviewed_since_change = {author}`.
2. **First `NeedDecision` on `current_version`** — Only the **first**
   `NeedDecision` raised against `current_version` resets
   `reviewed_since_change = {author}` and sets
   `need_decision_triggered_on_version = true`. This guarantees every other
   member gets one chance to `Revise` and resolve the blocker, while preventing
   multiple members raising different `NeedDecision` points on the same version
   from looping until the round cap. All members' `NeedDecision` notes remain
   visible in their own stance rows.
3. **Mid-discussion user steer** — Appends the user's message to the canonical
   transcript, clears `need_decision_triggered_on_version`, and sets
   `reviewed_since_change = ∅` so every active participant sees the new
   constraint.

#### Stop Outcomes

When `reviewed_since_change` contains every remaining active participant:

- If **zero** active participants have `action == NeedDecision` on
  `current_version` → stop with **`Consensus`**.
- If **at least one** active participant has `action == NeedDecision` on
  `current_version` → stop with **`NeedsDecision`**.

Additional hard stops:

- Turn budget reaches `max_rounds` → stop with **`RoundCapReached`**.
- User presses **Stop** → cancel live members, stop with **`StoppedByUser`**.
- Remaining active participants drops below **2** (due to provider errors or
  member removal) → stop immediately with **`Incomplete`**.

### Example Trace

```text
Round 1 (Parallel)   astra, neon, opus answer independently
Round 2 (In turn)    astra drafts v1              → reviewed = {astra}
                     neon  Revise → v2            → reviewed = {neon}
                     opus  Agree (v2)             → reviewed = {neon, opus}
Round 3 (In turn)    astra Agree (v2)             → reviewed = {neon, opus, astra}
                     → all 3 confirmed v2 → stop immediately (Consensus, 7 turns total)
```

---

## 4. Prompt Contract and Parsing Robustness

### Security Boundary

Do **not** relax the existing rule that only `from="user"` messages carry
instructions (`<group-notice>` remains strictly informational for membership and
settings updates). Both the initial discussion trigger and any mid-discussion
steering message are persisted as normal `MessageRole::User` messages in the
group transcript, and discussion instructions are injected alongside the user's
delta for that turn.

### Member Instructions (Round 2+)

Each Round 2+ prompt instructs the member:

- **Reaching agreement is not the goal.** Do not capitulate to end the
  discussion early. Maintain evidence-backed objections, and use `NEED_DECISION`
  when a split is a product/value trade-off or needs empirical testing.
- **Round 2, Speaker 1 (`v1` draft).** Synthesize the key points and real
  tensions across **all** Round 1 replies into a concise 5–8 bullet conclusion; do
  not copy only your own Round 1 answer.
- **Review turns.** Address at most 2 high-impact points in prose. Keep the
  `Current Conclusion` concise (5–8 bullets).
- **Stance line.** In one line, state what changed compared to your Round 1 or
  previous turn (or the key reason you accept the current version), or the exact
  question requiring user decision. Do not invent fake reservations when you
  have none.

### Control Trailer Format

Because group members run across heterogeneous providers (Claude Code, Codex
CLI, Pi, Antigravity) without a uniform structured-output tool, Round 2+ replies
end with a strict fenced control block that Raku parses when the turn settles
and **strips** before persisting or displaying the transcript bubble (never
exposing private control markers in the transcript):

````markdown
```raku-discussion
ACTION: AGREE | REVISE | NEED_DECISION
STANCE: <single line in this member's own words>
CHANGE: <required only for REVISE (v2+): single line summarizing what changed>
CONCLUSION:
- <required only for v1 draft and REVISE: 5–8 concise bullets>
```
````

### Fallback and Error Handling

- **Missing or malformed control block.** Never counts as `Agree`. Raku keeps
  the previous valid `Current Conclusion` intact on the sticky card, marks the
  member's stance as unconfirmed (`Not agreed — formatting error`), and resets
  `reviewed_since_change = ∅` so the next speaker can incorporate any prose
  objection into the next valid revision.
- **`REVISE` with empty/missing `CONCLUSION`.** Handled identically — never
  overwrite the sticky card with blank or corrupt text.
- **Provider failure or timeout.** Leaves the standard group error reply, drops
  the failed member from the active discussion ring for this round, and marks it
  `Dropped (error)` on the card. If fewer than 2 active participants remain, the
  discussion terminates immediately with `Incomplete`.
- **Member removed mid-discussion.** Removed from the active ring; partial reply
  is dropped (matching existing group behaviour). If fewer than 2 remain, stop
  with `Incomplete`.

---

## 5. Access Control, Steering, Persistence, and Edit & Resend

### True Read-Only with Lazy Runtime Sync

- A discussion round sets `ActiveRound.read_only = true` without modifying
  `GroupSpec.read_only`.
- `member_access` takes the active round's `read_only` flag and syncs member
  runtimes **lazily at round start** (`reset_session_runtime` preserves
  `provider_cursor` and `seen_through`, so conversation context is kept):
  - Entering a discussion switches writer members to read-only once for the
    entire 1–5 round run — **zero** restarts between rounds.
  - Settling a discussion does **not** eagerly restore writer runtimes;
    consecutive discussions stay read-only with zero restarts.
  - The user's next normal (non-discussion) message lazily switches writer
    members back to the group's configured access mode.
- Discussion rounds set `checkpointed = false` and never capture Git baselines
  or ending snapshots.

### Mid-Discussion Steering

During a normal round, composer submissions wait in the queue until the whole
round settles. During an active discussion round, submitting a message acts as a
**steer**:

1. The user message is appended to the canonical group transcript immediately
   (so it persists across restarts and reaches members via normal `group_delta`
   as `<group from="user">…</group>`).
2. If Round 1 (parallel) is still running, the steer takes effect when Round 1
   finishes; during Rounds 2–N, it takes effect as soon as the currently replying
   member settles.
3. The steer resets `reviewed_since_change = ∅` and clears
   `need_decision_triggered_on_version`, without increasing `max_rounds`.

### Persistence and Restart Recovery

- Add `#[serde(default, skip_serializing_if = "Option::is_none")] pub discussion: Option<DiscussionRecord>`
  to `AgentTurn` in [model.rs](../crates/raku-protocol/src/model.rs) (no new
  SQLite columns or migrations required; turns are already serialized as JSON).
- `DiscussionRecord` snapshots the live conclusion versions, per-member stances,
  round progress, confirmation ratio, and `DiscussionOutcome`, updated each time
  a member settles so even a crash/quit mid-discussion preserves the latest
  settled state.
- Each settled member reply is saved as a normal `Message` with `speaker` and
  stripped control trailer, plus optional lightweight display metadata (round
  number and action).
- Reopening the app after a quit mid-discussion does not auto-resume the loop;
  the card renders with `Incomplete (interrupted)` alongside the settled replies.

### Edit & Resend

Because the whole discussion is a single `AgentTurn` and `ActiveRound`:

- Editing the triggering user message rewinds the entire discussion turn and
  resets members that saw discarded messages via the existing
  `reset_rewound_members` path ([group_chat.rs](../src/app/group_chat.rs)).
- Because discussion rounds take no workspace checkpoints, Edit & Resend never
  needs to roll back files for a discussion turn.
- If a discussion included mid-discussion steering messages, editing the
  triggering message rewinds through those steers too (they are part of the
  same group transcript slice after the edited message).

---

## 6. UI, Accessibility, and Performance

### Composer

- The existing recipient/order pill (`GroupRoute`) offers a one-shot
  **Discuss** option (`Until consensus · Max 5 rounds`, with a compact `1–5`
  round cap selector). Once sent, the route resets to the group's default.

### Discussion Card

Pinned at the top of the discussion turn (live while running, persisted once
settled):

```text
Current Conclusion v3 · Round 3/5 · 14.2k tokens              [Stop]

• Single-trigger auto discussion, max 5 rounds
• Shared conclusion + author-owned stances; deterministic stop
• True read-only via lazy per-round sync

✓ astra   Agreed (v3)       Switched to in-turn; dropped invite queue
! neon    Needs decision    Confirm whether 5-round cost cap is acceptable
◌ opus    Reviewing v3…     Last stance (v2): Agreed

[History (v1–v3)]
```

#### Key Display Rules

- **Confirmation ratio on non-consensus stops.** When a discussion hits
  `RoundCapReached`, `StoppedByUser`, or `Incomplete`, the header explicitly
  states how many participants confirmed the displayed version (e.g.,
  `v5 · 1/3 confirmed · Reached 5-round limit`) so an unreviewed last-turn
  revision is never mistaken for consensus.
- **No auto-summary; manual Summarize button.** Once a discussion settles, the
  card offers an on-demand **Summarize** action (with a member picker defaulting
  to the first active participant) for users who want a narrative recap — most
  useful when a discussion hit the cap without converging.
- **Collapsible transcript turns.** While active, live member rows stream
  normally. Once settled, intermediate replies collapse behind a single
  disclosure (`9 replies across 3 rounds`) beneath the card so the transcript
  stays scannable.
- **Accessibility.** Every status pairs an icon with explicit text (`Agreed`,
  `Pending review (v2)`, `Needs decision`, `Reviewing`, `Dropped`) — never color
  alone. All controls (`Stop`, `History`, `Expand replies`, `Summarize`, member
  picker) support `track_focus`, `tab_index`, `tab_stop`, `focus_visible`,
  Enter/Space activation, and Escape dismissal. Progress spinners respect
  `cx.reduce_motion()`.

### Performance Invariants

- **Zero work in `render`.** Trailer parsing, stripping, version diffing, and
  `DiscussionRecord` updates execute **once** inside `settle_member`, never in
  row builders or frame paths.
- **No new streaming cadence.** Uses the existing 120 ms `drain_driver_events`
  pass and `remeasure_transcript_tail` coverage for group rounds
  ([performance.md](performance.md)).
- **Streaming trailer suppression.** While a member streams, its live row shows
  normal prose and suppresses the trailing ```` ```raku-discussion ```` block
  once the opening fence appears (O(1) tail scan on the live buffer), avoiding
  raw protocol flicker.

---

## 7. Validation Plan and Phased Rollout

### Phase 0: Prompt Validation (Before Writing Code)

Manually test the Round 1 → `v1` draft → sequential review prompt contract
across **3 real topics** in an existing Raku group chat (Claude Code + Codex +
Antigravity/Pi):

1. Two convergent technical/product design topics;
2. **At least one non-convergent trade-off topic** (no objectively unique
   answer, e.g. latency vs. cost or simplicity vs. extensibility).

Exit criteria before implementation:

- On convergent topics, the final `Current Conclusion` is materially stronger
  than the best single Round 1 reply.
- On the trade-off topic, members do **not** capitulate to false consensus and
  reliably emit `NEED_DECISION`.
- All built-in providers reliably produce the `raku-discussion` trailer block.

### Phase 1: State Machine, Protocol, and Access

- Add `DiscussionConfig`, `DiscussionRecord`, `ConclusionVersion`,
  `MemberStance`, and `DiscussionOutcome` to
  [crates/raku-protocol/src/group.rs](../crates/raku-protocol/src/group.rs) and
  [crates/raku-protocol/src/model.rs](../crates/raku-protocol/src/model.rs).
- Implement control-trailer parser, stripper, and Round 2+ prompt formatting in
  `raku-protocol::group`.
- Extend `ActiveRound` in [src/app/group_chat.rs](../src/app/group_chat.rs) with
  `DiscussionState`, lazy per-round `read_only` sync, unified termination check,
  error-drop / `< 2` abort, and mid-discussion steer handling.
- Add unit tests covering: consensus mid-round stop, stale stance tracking,
  first-vs-second `NEED_DECISION` per version, `RoundCapReached` confirmation
  ratio, malformed trailer fallback, 2-member error abort, mid-discussion steer,
  and lazy read-only transitions across consecutive rounds.

### Phase 2: UI, On-Demand Summary, and Localization

- Add composer `Discuss` one-shot route option with `1..=5` cap selector.
- Render the sticky Discussion Card (conclusion, version history disclosure,
  per-member stance rows with stale badges, Stop, and post-settle Summarize).
- Collapse settled intermediate replies behind a keyboard-accessible disclosure.
- Add strings to `locales/app.yml`, `locales/zh-CN.yml`, and `locales/ja.yml`.
- Validate end-to-end in the live debug app across multi-provider groups.
