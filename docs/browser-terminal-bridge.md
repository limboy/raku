# Browser & Terminal Bridge

**Status: design specification (not yet implemented).** Sections marked *Unverified* need a probe against the real provider CLIs, WebKit, or a live PTY before any code that depends on them is written.

This document specifies two-way communication between Raku's right-panel browser ([crates/raku-browser](../crates/raku-browser/src/lib.rs)) and terminal ([crates/raku-terminal](../crates/raku-terminal/src/lib.rs)) and all four agent providers (`Claude`, `Codex`, `Pi`, and `Antigravity`).

## Scope & Non-Goals

### Scope

- **Surface → Agent (first):** Let the user push selected browser elements, console and network errors, terminal selections, and failed commands into the composer. This gets most of the everyday value without any new permissions.
- **Agent → Surface:** Give the task's agent structured, permission-checked tools to inspect and drive browser tabs and terminals it owns or the user has explicitly attached (`browser_inspect`, `browser_act`, `terminal_read`, `terminal_write`).
- **Explicit surface ownership:** Separate *agent-owned* surfaces (the agent opened them) from *user-owned* surfaces (the user's logged-in browser and interactive shells). The agent can reach a user-owned surface only through an explicit, visible, revocable handoff. See [§1](#1-surface-ownership).
- **Session & privilege isolation:** Scope every tool call to the calling task's `session_id` and enforce the task's access mode (Read-only, Supervised, Auto-accept edits, Auto, Full access; `RuntimeMode` plus the read-only flag in code).

### Non-Goals

- **No Chrome DevTools Protocol.** Raku hosts `WKWebView` through `wry`, and `WKWebView` has no CDP. The bridge uses WebKit's native APIs.
- **No external CLI or localhost HTTP API exposed to workspace shells.** Agent-to-surface calls never go through a bash-invoked CLI or a `RAKU_API_TOKEN` in the shell environment. That approach fails in sandboxed and read-only runtimes, lets untrusted workspace scripts hijack the user's browser or terminal, breaks per-session scoping, and cannot return screenshots inline.
- **No replacement for provider shells.** Claude Code, Codex, Pi, and Antigravity already run commands, including long-running background processes, inside their own sandboxes. Agent-driven right-panel terminals would duplicate that while running *outside* the provider sandbox. They are therefore the last and most restricted capability ([§7.4](#74-agent-owned-terminals-phase-4)), not the first.
- **No daemon-owned PTY migration.** `TerminalView` owns the PTY inside GPUI, and `raku-daemon` exits with Desktop. PTYs stay in Desktop. The wire protocol stays free of GPUI types, so `TerminalSession` can move into `raku-core` once [docs/cli-implementation-plan.md](cli-implementation-plan.md) Phase 3+ decouples the daemon's lifetime.
- **No unsolicited agent turns.** Console errors, failed requests, and background terminal output never start an agent turn on their own. Automatic continuation stays limited to explicit user actions (such as `sh run` in [src/app/shell_runs.rs](../src/app/shell_runs.rs)) and bounded blocking tool calls (`wait`).

---

## 1. Surface Ownership

Every `RightPanelSurface::Browser` and `RightPanelSurface::Terminal` carries an owner and, for user-owned surfaces, an attachment grant:

```rust
pub enum SurfaceOwner {
    /// Opened by this task's agent (`browser_act(open)`, `terminal_write(create)`).
    Agent,
    /// Opened by the user.
    User { grant: AttachGrant },
}

pub enum AttachGrant {
    /// Default. Invisible to agent tools: absent from `list`, and any id
    /// lookup returns `not_attached`.
    None,
    /// `browser_inspect` / `terminal_read` allowed.
    Read,
    /// Read plus `browser_act` / `terminal_write`, still subject to the
    /// task's access-mode approval policy.
    Control,
}
```

| | Agent-owned | User-owned, `None` | User-owned, `Read` | User-owned, `Control` |
| --- | --- | --- | --- | --- |
| Listed in `list` | Yes | No | Yes | Yes |
| `browser_inspect` / `terminal_read` | Yes | `not_attached` | Yes | Yes |
| `browser_act` / `terminal_write` | Per access mode ([§4.2](#42-permission-policy-by-access-mode)) | `not_attached` | `control_not_granted` | Per access mode |
| Browser data store | Per-session non-persistent store ([§6.4](#64-surface-enumeration-lifecycle--data-stores)) | User's default persistent store | ← | ← |

Rules:

- **Granting is always a user action.** It happens from the tab's context menu or toolbar ("Share with agent" → Read, "Allow agent control" → Control), or by mentioning `@browser` / `@terminal` in the composer, which grants `Read` on that surface. The agent can never raise a grant.
- **Grants are visible and revocable.** A granted tab shows a persistent badge with an icon plus text ("Shared" / "Agent control"), never color alone. Revoking cancels in-flight calls on that surface with `not_attached`.
- **Grants are session-scoped.** They belong to the task, are dropped when the surface closes, and are not persisted across app restarts.
- **Agent-owned surfaces are labeled too** ("Agent"), so the user always knows which tabs an agent is driving.

This split resolves most of the permission questions below. An agent may freely inspect the dev-server tab it opened, but reaching the user's logged-in browser or interactive shell is an intentional handoff.

---

## 2. Architecture & Transport Topology

Raku already routes client-hosted tools in-band for `subagent` on all four providers ([docs/subagents.md](subagents.md), "Phase 3 bridge"). Browser and terminal tools generalize that pattern into a **Host Tool Bridge** (`HostToolRequested` / `RespondHostTool`).

```text
Agent (Claude / Codex / Pi / Antigravity)
  │  Provider-native in-band tool call (`raku` namespace):
  │   • Claude Code: SDK MCP `control_request` (`mcp_message`)       [driver/claude.rs]
  │   • Codex:       `dynamicTools` → `item/tool/call`               [driver/codex.rs]
  │   • Pi:          bundled extension → `extension_ui_request`      [driver/pi.rs]
  │   • Antigravity: per-runtime loopback HTTP MCP (bearer-gated)    [driver/agy_mcp.rs]
  ▼
raku-core Driver
  │  DriverEvent::HostToolRequested(HostToolRequest)
  ▼
raku-daemon Hub                                                      [crates/raku-core/src/server.rs]
  │  • `EventSink::send` diverts owner requests away from `Hub::emit`
  │  • Not journaled, no sequence number, never broadcast
  │  • Unicast to the registered Surface Owner as `ServerMessage::OwnerRequest`
  │  • Fails fast with `surface_unavailable` if no owner is connected
  ▼  WebSocket (PROTOCOL_VERSION = 28)                               [crates/raku-protocol/src/protocol.rs]
Raku Desktop HostToolsState                                          [src/app/host_tools.rs (new)]
  │  1. Queued from the streaming drain; reconciled once runtimes are back in place
  │  2. Resolves session_id → RightPanelSessionState (strict session isolation)
  │  3. Checks ownership / grant, read-only, access-mode approval, origin
  │  4. Runs capture and extraction off the UI thread
  ▼
RightPanel → BrowserView / TerminalView
  │  Command::RespondHostTool { request_id, response }
  ▼
raku-daemon Hub → DriverControl::respond_host_tool → provider tool result
```

### Why In-Band RPC Wins Over Alternatives

| Approach | Sandbox / Read-Only | Session & Auth Isolation | Image Return | Transcript Integration | Verdict |
| --- | --- | --- | --- | --- | --- |
| **In-band Host Tool Bridge (chosen)** | Works in every sandboxed and read-only mode | No tokens in child env; bound to the driver's authoritative `session_id` | Native MCP/extension image blocks (file fallback) | First-class activity rows linked by `call_id` | **Use** |
| **External CLI / localhost HTTP via Bash** | Blocked by sandboxed shells without loopback networking | Env vars leak to untrusted tests and `postinstall` scripts | Needs temp files and a second tool call | Collapses into generic Bash rows | Reject |
| **CDP / Playwright sidecar** | Requires an external browser | Separate profile, disconnected from the `WKWebView` the user sees | Yes, via an extra socket | External to Raku UI | Reject (`WKWebView` lacks CDP) |

### Desktop vs. Daemon Ownership Seam

Today `raku-daemon` dies with Desktop (`--parent-pid`), and Desktop owns `RightPanel` ([src/app/right_panel/mod.rs](../src/app/right_panel/mod.rs)), `BrowserView`, and `TerminalView`. Because `HostToolRequest` and `HostToolResponse` are defined in `raku-protocol` without GPUI types, there is a clean seam:

1. **Desktop-hosted surfaces (this spec):** `raku-daemon` routes owner requests to the Desktop. `raku-cli` and secondary viewers register with `owner = false` and never receive them.
2. **Daemon-hosted terminals (optional, after [cli-implementation-plan.md](cli-implementation-plan.md) Phase 3):** Once `TerminalSession` (PTY plus headless `alacritty_terminal::Term`) moves into `raku-core`, `raku-daemon` can serve `terminal_read` / `terminal_write` itself when no Desktop is attached. `BrowserView` always stays Desktop-owned because `WKWebView` needs a native window.

---

## 3. Protocol & Hub Routing (`raku-protocol`, `raku-core`, `raku-client`)

Bump `PROTOCOL_VERSION` from `27` to `28` in [crates/raku-protocol/src/protocol.rs](../crates/raku-protocol/src/protocol.rs).

### 3.1 `subagent` Uses the Same Owner Routing

Today `SubagentRequested` goes through `EventSink::send` → `Hub::emit(.., replayable = true)`. That means it is **journaled and broadcast to every subscriber**, exactly the delivery that §3.3 forbids for host tools. It is harmless today only because the Desktop is the only client that handles it and it resumes from replay cursors. It becomes a real bug once `raku-cli` or a second viewer connects: a fresh subscriber with no cursor replays the journal, and `SubagentsState::queue_request` ([src/app/subagents.rs](../src/app/subagents.rs)) does not deduplicate by `request_id`.

So `SubagentRequested` moves onto the owner-routing path in the same change. Its own types (`SubagentRequest`, `Command::RespondSubagent`) are kept, so the provider drivers do not change. Only the hub routing and the Desktop's decoding of `ServerMessage::OwnerRequest` change.

### 3.2 Wire Types (`raku-protocol`)

Add to [crates/raku-protocol/src/model.rs](../crates/raku-protocol/src/model.rs) (and re-export via `raku-core` / `raku-client`):

```rust
#[derive(Clone, Copy, Debug, Deserialize, Serialize, Eq, PartialEq, Hash)]
#[serde(rename_all = "snake_case")]
pub enum HostToolKind {
    BrowserInspect,
    BrowserAct,
    TerminalRead,
    TerminalWrite,
}

impl HostToolKind {
    pub fn tool_name(self) -> &'static str {
        match self {
            Self::BrowserInspect => "browser_inspect",
            Self::BrowserAct => "browser_act",
            Self::TerminalRead => "terminal_read",
            Self::TerminalWrite => "terminal_write",
        }
    }

    pub fn is_read_only(self) -> bool {
        matches!(self, Self::BrowserInspect | Self::TerminalRead)
    }
}

/// Sent in `ClientMessage::Hello`.
#[derive(Clone, Debug, Default, Deserialize, Serialize, Eq, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct OwnerCapabilities {
    /// True only for the Desktop GUI client. CLI and secondary viewers pass false.
    pub owner: bool,
    /// The owner hosts `subagent` calls.
    #[serde(default)]
    pub subagents: bool,
    /// Host tools this owner can execute with its current settings.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub host_tools: Vec<HostToolKind>,
}

/// Delivered only to the owner, outside the sequenced event stream.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(tag = "kind", rename_all = "camelCase")]
pub enum OwnerRequest {
    HostTool(HostToolRequest),
    Subagent(SubagentRequest),
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct HostToolRequest {
    pub request_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub call_id: Option<String>,
    pub tool: HostToolKind,
    pub arguments: serde_json::Value,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(tag = "type", rename_all = "camelCase", rename_all_fields = "camelCase")]
pub enum HostToolContent {
    Text {
        text: String,
    },
    Image {
        mime_type: String,
        data_base64: String,
        width: u32,
        height: u32,
    },
    /// Fallback when a provider rejects inline base64 images.
    BlobImage {
        mime_type: String,
        blob_ref: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        path_hint: Option<std::path::PathBuf>,
        width: u32,
        height: u32,
    },
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct HostToolResponse {
    pub content: Vec<HostToolContent>,
    pub is_error: bool,
}

#[derive(Clone, Debug, Default, Deserialize, Serialize, Eq, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct HostToolLaunch {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub enabled_tools: Vec<HostToolKind>,
}
```

**Payload size cap:** Keep encoded images **≤ 1.5 MiB** (`data_base64` ≤ 2.0 MiB). That is well below `MAX_BODY_BYTES` (8 MiB, [agy_mcp.rs](../crates/raku-core/src/driver/agy_mcp.rs)) and `MAX_WIRE_MESSAGE_BYTES` (48 MiB, [protocol.rs](../crates/raku-protocol/src/protocol.rs)).

### 3.3 Wiring Sites

| Crate | File | Addition |
| --- | --- | --- |
| `raku-protocol` | [protocol.rs](../crates/raku-protocol/src/protocol.rs) | `PROTOCOL_VERSION = 28`; `#[serde(default)] owner: OwnerCapabilities` on `ClientMessage::Hello`; `ServerMessage::OwnerRequest { session_id, runtime_id, request: OwnerRequest }`; `Command::RespondHostTool { request_id, response }`; `host_tools: HostToolLaunch` on `WireDriverStartOptions` |
| `raku-protocol` | [model.rs](../crates/raku-protocol/src/model.rs) | Types above; `DriverEvent::HostToolRequested(HostToolRequest)` |
| `raku-protocol` | [driver_wire.rs](../crates/raku-protocol/src/driver_wire.rs) | Encode/decode `DriverEvent::HostToolRequested` (`"hostToolRequested"`) |
| `raku-core` | [driver/mod.rs](../crates/raku-core/src/driver/mod.rs) | `DriverStartOptions.host_tools`; `DriverHandle::respond_host_tool` / `DriverControl::respond_host_tool(request_id, response)` |
| `raku-core` | [daemon.rs](../crates/raku-core/src/daemon.rs) | Forward `Command::RespondHostTool` to `driver.respond_host_tool` |
| `raku-core` | [server.rs](../crates/raku-core/src/server.rs) | `EventSink::send` diverts `HostToolRequested` and `SubagentRequested` to `Hub::route_to_owner`; owner registration; `RespondHostTool` in `command_targets_runtime` |
| `raku-client` | [process.rs](../crates/raku-client/src/process.rs) | Send `OwnerCapabilities` in `Hello` (`owner: true` only for Desktop) |
| `raku-client` | [driver.rs](../crates/raku-client/src/driver.rs) | `respond_host_tool`; turn `ServerMessage::OwnerRequest` back into `DriverEvent::{HostToolRequested, SubagentRequested}` for the existing Desktop handlers |

### 3.4 Mandatory `Hub` Routing Invariants

`raku-daemon` accepts up to `MAX_CONNECTIONS` WebSocket clients. Broadcasting an owner request, or journaling it, would run mutating actions (`click`, `terminal_write`, spawning a subagent) more than once, or hang when only headless clients are connected.

1. **Single owner.** `HubState` tracks `owner: Option<(u64, OwnerCapabilities)>`. A `Hello` with `owner == true` becomes the owner. Raku is single-window, so the newest authenticated Desktop connection replaces an orphaned previous owner, and the displaced owner's pending requests fail immediately with `surface_disconnected`.
2. **Outside the sequenced stream.** `Hub::route_to_owner` never calls `Hub::emit`. It assigns no per-runtime `sequence` (other clients would otherwise see gaps) and never touches `HubState::journal`. It sends `ServerMessage::OwnerRequest` only to the owner subscriber's `messages`. The request can therefore arrive before or after the sequenced tool-call row with the same `call_id`. The Desktop keys everything by `request_id` and links rows by `call_id`, so ordering between the two does not matter.
3. **Active runtime only.** Route only if `state.active_runtimes.get(&session_id) == Some(&runtime_id)`, and only if the owner's capabilities include that tool (or `subagents`). Record `(session_id, runtime_id, request_id) → owner_subscriber_id` in `HubState::pending_owner_requests`.
4. **Fail fast, never drop silently:**
   - **No capable owner, or `try_send` fails:** respond immediately with `surface_unavailable` through the backend, outside the `HubState` lock.
   - **Owner disconnects (`Hub::unsubscribe`):** drain its entries in `pending_owner_requests` and respond with `surface_disconnected`.
   - **Owner answers:** remove the entry before forwarding to the backend. Answers from a non-owner subscriber are rejected.
   - **`Command::Cancel` / `Hub::end_runtime`:** remove the matching `(session_id, runtime_id, _)` entries.

---

## 4. Tool Contract & Permissions

### 4.1 Why 4 Tools (Not 20, Not 2)

- **Not 20 single-verb tools:** Codex freezes `dynamicTools` at `thread/start` and ignores them on `thread/resume` ([docs/subagents.md](subagents.md), "Codex: a dynamic tool"). Twenty schemas also cost context tokens on every turn.
- **Not one `browser` plus one `terminal` mega-tool:** Claude Code applies `--allowedTools` and parallel execution (`annotations.readOnlyHint`) per tool name. Merging reads and writes would either auto-approve `eval` / `terminal_write` or hide harmless reads behind prompts, and it would block read-only side chats and subagents from inspecting anything.

| Tool | `readOnlyHint` | Read-only side chat / subagent | Actions |
| --- | --- | --- | --- |
| `browser_inspect` | `true` | Declared | `list`, `snapshot`, `screenshot`, `console`, `network`, `selection` |
| `browser_act` | `false` | Not declared | `open`, `navigate`, `back`, `forward`, `reload`, `click`, `type`, `press_key`, `scroll`, `wait`, `close`; `eval` (Phase 4) |
| `terminal_read` | `true` | Declared | `list`, `read`, `status`, `wait` |
| `terminal_write` | `false` | Not declared | `create`, `run_command`, `send_keys`, `interrupt`, `close` (Phase 4) |

Each phase declares only the tools it implements. Codex threads keep the tool set they started with, so a thread created before an upgrade lacks newer tools. That is acceptable and matches how `subagent` behaves.

### 4.2 Permission Policy by Access Mode

**The Desktop dispatcher is the only enforcement point.** Every provider is configured to auto-allow every `raku` tool ([§5](#5-provider-bridge-wiring-all-4-providers)), so the user never sees a provider-native prompt *and* a Raku approval card for the same call. Ownership and grants ([§1](#1-surface-ownership)) are checked first; the table below applies only once the target surface is reachable.

| Tool / target | Supervised (`Ask`) | Auto-accept edits (`AutoAcceptEdits`) | Auto (`Auto`) | Full access (`FullAccess`) |
| --- | --- | --- | --- | --- |
| `browser_inspect`, `terminal_read` | Allow | Allow | Allow | Allow |
| `browser_act` on loopback (`localhost`, `127.0.0.1`, `[::1]`, `about:blank`) | Prompt | Prompt | Allow | Allow |
| `browser_act` on an external origin | Prompt | Prompt | Prompt (with "allow this origin for this task") | Allow |
| `browser_act(eval)` | Prompt | Prompt | Prompt | Prompt on user-owned tabs, allow on agent-owned |
| `terminal_write` on an agent-owned terminal | Prompt | Prompt | Prompt | Allow |
| `terminal_write` on a user `Control`-granted terminal | Prompt | Prompt | Prompt | Prompt |

- A Read-only session (the composer's Read-only mode, side chats, read-only subagents) never receives write tools, and the dispatcher also rejects them with `read_only_mode` as a backstop.
- `file://` is allowed only when the canonical path is inside the task's workspace. `javascript:`, `vbscript:`, and top-level `data:` navigations are always `origin_blocked`.
- Approval cards reuse [src/app/approvals.rs](../src/app/approvals.rs) and show the exact origin, action, and target or command text.

### 4.3 Timeouts & Approval Waits

Two separate budgets apply:

- **Action cap:** Every blocking action (`navigate`, `wait`, `eval`, `terminal_read(wait)`, `run_command` with `wait_ms`) has a hard server-side cap of `30_000 ms` (defaults `10_000`–`15_000 ms`). When the cap is hit, `wait` and `run_command(wait_ms)` return `is_error: false` with `{ "timed_out": true, ...partial_state }`. Hard failures return a structured `timeout` error.
- **Approval wait:** Time spent waiting on an approval card does not count toward the action cap, but it does count toward the provider's transport deadline. Antigravity kills MCP calls after 180 s regardless of progress notifications ([docs/subagents.md](subagents.md), "MCP call limits"). So for Antigravity the approval wait is capped at `APPROVAL_WAIT_LIMIT_AGY = 120 s`, which leaves room for a full 30 s action inside the same 165 s budget that `AGY_SUBAGENT_FOREGROUND_LIMIT` uses. When that limit expires, the card is dismissed and the call returns `approval_timeout`, with a message telling the model the user did not respond. Other providers have no approval cap; the card stays until the user answers or the turn is cancelled.

### 4.4 Tool 1: `browser_inspect`

| Action | Required | Optional | Returns (JSON text block; plus Image for `screenshot`) |
| --- | --- | --- | --- |
| `list` | — | — | `{ tabs: [{ tab_id, owner, grant, title, url, active, loading, ephemeral, error_count }] }`; reachable tabs only |
| `snapshot` | — | `tab_id`, `max_nodes` (default `400`), `include_console`, `include_network` | `{ tab_id, snapshot_id, url, title, loading, tree, truncated, console?, network? }` |
| `screenshot` | — | `tab_id`, `selector`, `max_edge` (default `1280`, max `1920`) | `{ tab_id, url, title, width, height }` + `Image` (or `BlobImage`) |
| `console` | — | `tab_id`, `since_seq`, `level` (`all` \| `error` \| `warn`) | `{ tab_id, next_seq, entries: [{ seq, level, text, source, ts }] }` |
| `network` | — | `tab_id`, `since_seq`, `failed_only` | `{ tab_id, next_seq, entries: [{ seq, method, url, status, ok, duration_ms, error }] }` |
| `selection` | — | `tab_id` | `{ tab_id, url, text, html_snippet? }` |

If `tab_id` is omitted, the call targets the session's active *reachable* browser tab, or returns `not_found` if there is none.

**Input schema example:**

```json
{
  "type": "object",
  "properties": {
    "action": { "type": "string", "enum": ["list", "snapshot", "screenshot", "console", "network", "selection"] },
    "tab_id": { "type": "string", "description": "Browser tab id from list; defaults to this task's active reachable browser tab." },
    "max_nodes": { "type": "integer", "minimum": 1, "maximum": 1000 },
    "include_console": { "type": "boolean" },
    "include_network": { "type": "boolean" },
    "selector": { "type": "string", "description": "Optional CSS selector to crop the screenshot." },
    "max_edge": { "type": "integer", "minimum": 256, "maximum": 1920 },
    "since_seq": { "type": "integer", "minimum": 0 },
    "level": { "type": "string", "enum": ["all", "error", "warn"] },
    "failed_only": { "type": "boolean" }
  },
  "required": ["action"],
  "additionalProperties": false
}
```

### 4.5 Tool 2: `browser_act`

| Action | Required | Optional | Returns |
| --- | --- | --- | --- |
| `open` | `url` | `reveal` (default `true`), `wait_until` (`load` \| `domcontentloaded` \| `none`), `timeout_ms` | `{ tab_id, url, title, loading, timed_out, new_console_errors }`; always agent-owned and ephemeral |
| `navigate` | `url` | `tab_id`, `wait_until`, `timeout_ms` | Compound state |
| `back` / `forward` / `reload` | — | `tab_id`, `hard` (`reload`), `wait_until`, `timeout_ms` | Compound state |
| `click` | `ref` or `selector` | `tab_id`, `button`, `click_count` (`1` \| `2`) | Compound state |
| `type` | `ref` or `selector`, `text` | `tab_id`, `clear`, `submit` | Compound state |
| `press_key` | `key` | `tab_id`, `modifiers` | Compound state |
| `scroll` | — | `tab_id`, `ref` or `selector`, `delta_x`, `delta_y`, `to` (`top` \| `bottom`) | Compound state |
| `wait` | — | `tab_id`, `selector`, `text`, `load_state`, `timeout_ms` (default `10000`, max `30000`) | Compound state + `matched`, `timed_out` |
| `close` | `tab_id` | — | `{ closed: true, tab_id }`; agent-owned tabs only, otherwise `control_not_granted` |
| `eval` *(Phase 4)* | `expression` | `tab_id`, `await_promise` (default `true`), `timeout_ms` (max `15000`) | `{ tab_id, url, value, new_console_errors }` |

An agent cannot open a persistent (logged-in) tab itself. To act on the user's session, the user grants `Control` on one of their own tabs.

**Compound post-action state:** Every mutating action returns `{ ok, tab_id, url, title, loading, snapshot_id, new_console_errors }`, so the model sees navigation and JS exceptions without a follow-up `browser_inspect` call. This matters most on Antigravity, which runs MCP calls one at a time even when `readOnlyHint` is true.

**Element refs are tied to a snapshot.** Refs have the form `<snapshot_id>:e<n>` (for example `7:e12`). `snapshot_id` increments on every snapshot and every navigation, per tab. An action whose ref carries an old `snapshot_id`, or whose element has been disconnected or no longer matches the role and accessible name recorded at snapshot time, fails with `stale_ref` instead of clicking whatever now occupies that slot.

### 4.6 Tool 3: `terminal_read`

| Action | Required | Optional | Returns |
| --- | --- | --- | --- |
| `list` | — | — | `{ terminals: [{ terminal_id, owner, grant, title, cwd, active, exited, exit_code, command_state, fg_process, alt_screen }] }`; reachable terminals only |
| `read` | — | `terminal_id`, `mode` (`screen` \| `scrollback` \| `delta`, default `screen`), `cursor` (for `delta`), `tail_lines` (default `200`, max `2000`), `max_chars` (default `16384`, max `32768`) | `{ terminal_id, mode, cursor, truncated, alt_screen, command_state, last_exit_code, text }` |
| `status` | — | `terminal_id` | `{ terminal_id, cwd, fg_process, alt_screen, bracketed_paste, command_state, last_exit_code, exited, exit_code, grid_size, output_seq }` |
| `wait` | `for` (`command_finish` \| `pattern` \| `idle`) | `terminal_id`, `pattern` (required for `pattern`), `idle_ms` (default `1000`), `timeout_ms` (default `15000`, max `30000`) | `{ terminal_id, matched, timed_out, cursor, command_state, last_exit_code, tail }` |

`command_state` and `last_exit_code` are `unknown` until shell integration lands ([§7.1](#71-command-boundaries)). `wait(for: "command_finish")` without shell integration returns `{ matched: false, command_state: "unknown" }` immediately, so the model falls back to `pattern` or `idle`.

### 4.7 Tool 4: `terminal_write` *(Phase 4)*

| Action | Required | Optional | Returns |
| --- | --- | --- | --- |
| `create` | — | `cwd` (must stay inside the task workspace), `title`, `reveal` (default `true`) | `{ terminal_id, cwd, command_state }`; always agent-owned |
| `run_command` | `command` | `terminal_id`, `wait_ms` (default `5000`, max `30000`; `0` returns right after the write) | `{ terminal_id, command_seq, settled, exit_code, timed_out, cursor, tail }` |
| `send_keys` | `keys` | `terminal_id`, `bracketed_paste` | `{ terminal_id, cursor, alt_screen }` |
| `interrupt` | — | `terminal_id`, `signal` (`INT` \| `TERM` \| `EOF`, default `INT`) | `{ terminal_id, sent: true }` |
| `close` | `terminal_id` | — | `{ closed: true, terminal_id }`; agent-owned only |

### 4.8 Standard Error Codes

All errors return `HostToolResponse { is_error: true, content: [Text { text: json!({ error: code, message, ...details }) }] }`:

| Code | Meaning |
| --- | --- |
| `surface_unavailable` / `surface_disconnected` | No Desktop owner is connected, or it disconnected mid-call |
| `not_found` | No such `tab_id` / `terminal_id` in this session |
| `not_attached` | The surface is user-owned and not shared with the agent (or the grant was revoked) |
| `control_not_granted` | The surface is shared read-only, or the action requires an agent-owned surface |
| `permission_denied` | The user declined the approval card |
| `approval_timeout` | The approval card expired before the provider's transport deadline |
| `origin_blocked` | URL scheme or origin is blocked by policy |
| `read_only_mode` | A write tool was invoked from a read-only side chat or subagent |
| `stale_ref` | The element ref belongs to an older snapshot or no longer matches its element |
| `timeout` | The operation exceeded its bounded deadline |
| `cancelled` | The turn was cancelled or the session closed |
| `alt_screen_active` | `run_command` refused: a full-screen TUI owns the terminal |
| `awaiting_secret_input` | The terminal appears to be at a password prompt ([§7.3](#73-safety-guards)) |
| `user_input_active` | The user typed into the terminal within the last 2 s |
| `command_in_progress` | `run_command` refused: a foreground command is already running |
| `webview_not_ready` | The webview has not initialized or failed to load |

Cross-session targets are reported as `not_found`, so a task cannot probe whether another task's surface ids exist.

---

## 5. Provider Bridge Wiring (All 4 Providers)

Reuse the transports built for `subagent` ([docs/subagents.md](subagents.md), "Phase 3 bridge"), gated by `DriverStartOptions.host_tools.enabled_tools`. Every provider auto-allows every `raku` tool; policy lives in the Desktop ([§4.2](#42-permission-policy-by-access-mode)).

### Shared Tool Definition Helpers

Put these in `crates/raku-protocol/src/model.rs`, next to `subagent_tool_description` / `subagent_tool_input_schema`:

- `RAKU_MCP_SERVER = "raku"` (rename or alias `SUBAGENT_MCP_SERVER`).
- `host_tool_definition(tool: HostToolKind) -> HostToolDefinition` returning `{ name, description, input_schema, read_only }`.
- `host_tool_request_from_arguments(request_id, call_id, tool, arguments) -> HostToolRequest`.

### 5.1 Claude Code ([driver/claude.rs](../crates/raku-core/src/driver/claude.rs))

1. **SDK MCP server `"raku"`:** Enable the `--mcp-config` / `sdkMcpServers` entry whenever there are delegates **or** host tools are enabled.
2. **Allowlist every enabled `mcp__raku__*` tool** via `--allowedTools`, so Claude never sends `can_use_tool` for them. Writes are gated by the Desktop approval card instead.
3. **`tools/list`:** In `handle_subagent_mcp_message` (rename to `handle_raku_mcp_message`), list the enabled host tools with `"_meta": {"anthropic/alwaysLoad": true}` and `"annotations": {"readOnlyHint": tool.is_read_only()}`.
4. **`tools/call`:** Match `params.name`, take `_meta["claudecode/toolUseId"]` as `call_id`, track the call next to `subagent_calls`, and emit `DriverEvent::HostToolRequested`.
5. **Respond:** Map `Text` → `{"type":"text"}`, `Image` → `{"type":"image","data","mimeType"}`, `BlobImage` → a text block naming the saved path; set `"isError"`.

### 5.2 Codex ([driver/codex.rs](../crates/raku-core/src/driver/codex.rs))

1. **Naming:** `raku_browser_inspect`, `raku_browser_act`, `raku_terminal_read`, `raku_terminal_write`, to avoid collisions with Codex built-ins.
2. **Thread-start freeze:** Declare all tools implemented so far on non-read-only threads, and only the read tools on read-only threads. Live state (grants, access-mode changes) is enforced in the Desktop.
3. **Dispatch and reply:** `item/tool/call` for a `raku_*` name emits `HostToolRequested`; reply with `{ id, result: { contentItems, success: !response.is_error } }`.
4. ***Unverified* — images:** Probe whether `contentItems` accepts `{"type":"inputImage","imageUrl":"data:image/png;base64,..."}`. If not, save a workspace-readable temp PNG and return `inputText` with the path and dimensions.

### 5.3 Pi ([driver/pi.rs](../crates/raku-core/src/driver/pi.rs) + `resources/pi/host-tools.ts` *(new)*)

1. **Bundled extension:** Mirror [resources/pi/subagent.ts](../resources/pi/subagent.ts). Pass enabled tools via `RAKU_HOST_TOOLS` (JSON array). Register read tools with `executionMode: "parallel"` and write tools as sequential. In `execute`, call `ctx.ui.input("raku:host_tool", JSON.stringify({ callId, tool, arguments }), { signal })`.
2. **Driver bridge:** Recognize `PI_HOST_TOOL_REQUEST_TITLE = "raku:host_tool"`, emit `HostToolRequested`, and answer with `extension_ui_response { id, value: JSON({ content, isError }) }`.
3. **Extension decoding:** Throw on `isError`; otherwise map `text` / `image` blocks into `{ content, details: {} }`.
4. ***Unverified* — image blocks:** Confirm the bundled Pi version forwards `{ type: "image", data, mimeType }` from a custom tool to the model.

Pi supports only full access, so Pi sessions always use the Full access column of §4.2.

### 5.4 Antigravity ([driver/agy.rs](../crates/raku-core/src/driver/agy.rs), [driver/agy_mcp.rs](../crates/raku-core/src/driver/agy_mcp.rs))

1. **Generalize `SubagentBridge` → `RakuMcpBridge`:** Serve host tools next to `subagent` on the existing bearer-gated loopback server, with `_meta: {"antigravity/alwaysLoad": true}` and `eagerMcpServers: ["raku"]`.
2. **Required fix in `Shared::claim()`:** `AnnouncedCall` stores only `(call_id, arguments)`, and `claim()` matches ACP `tool_call` announcements to HTTP `tools/call` requests by normalized arguments alone. It also falls back to "a lone announced call is this one". With several tools on one server, `{ "action": "list" }` from `browser_inspect` and `terminal_read` would collide, and the lone-call fallback could hand a call the wrong `call_id`. `AnnouncedCall` and `claim()` must key on `(tool_name, normalized_arguments)`, keep FIFO order for identical calls, and restrict the fallback to a lone call *with the same tool name*.
3. **Permissions:** Extend `is_raku_subagent_permission` into `is_raku_mcp_permission`, auto-approving every tool on the `raku` server.
4. **Sequential execution:** `agy` runs MCP calls one at a time, so the compound results of `snapshot(include_console)` and `browser_act` save whole turns.
5. **Deadline:** See [§4.3](#43-timeouts--approval-waits).
6. ***Unverified* — images and size:** Probe whether `agy acp` forwards MCP `image` blocks intact, and its real response size ceiling below 8 MiB.

---

## 6. Browser Implementation (`crates/raku-browser` & `RightPanel`)

### 6.1 JS Worlds & Isolation

**Never expose a privileged page-to-host channel (`window.webkit.messageHandlers.*`) to the page world.** Any loaded page could call it.

- **Inspector work runs in `WKContentWorld::defaultClientWorld`** via `callAsyncJavaScript:arguments:inFrame:inContentWorld:completionHandler:`: snapshot, ref resolution, click/type/scroll/wait, the element picker, and selection. That world shares the DOM with the page but not its JS globals, so page scripts cannot tamper with Raku's code or its ref map.
- **Console and network capture must live in `pageWorld`,** because only page-world code can wrap the page's `console`, `fetch`, `XMLHttpRequest`, `onerror`, and `unhandledrejection`. JS worlds have separate globals, so `defaultClientWorld` **cannot** read a buffer created in `pageWorld`. The design is:
  - A `DocumentStart` `WKUserScript` in `pageWorld` keeps a bounded ring buffer (`200` entries, `64 KiB` text) inside a closure and exposes one drain function on a per-navigation random property name.
  - Native code drains it with a separate `pageWorld` evaluation when `console`, `network`, or `snapshot(include_console)` runs.
  - The page can always see, call, or overwrite that function. That is acceptable because console output is page-produced data anyway. A hostile page can only make its own logs lie, which it could already do by calling `console.error`. Native code treats the drained result as **untrusted**: it validates the schema, enforces the size caps, and falls back to `[]` on a malformed result.
- **`browser_act(eval)` (Phase 4) runs in `pageWorld`** under the §4.2 policy.
- **`Cargo.toml`:** Enable `WKContentWorld`, `WKUserContentController`, `WKUserScript`, `WKWebsiteDataStore`, and `WKWebViewConfiguration` on `objc2-web-kit` ([Cargo.toml](../Cargo.toml)). `WKScriptMessageHandler` is not needed.
- **`event.isTrusted`:** Synthetic clicks and typing can be rejected by pages that check `isTrusted`. When an action produces no observable change, report that instead of claiming success. Trusted input would need AppKit event synthesis or a handoff to the user.

### 6.2 Compact DOM Snapshot (`crates/raku-browser/src/inspector.js` *(new)*)

Raw `outerHTML` floods context with SVG paths, utility classes, and hydration state. A self-contained module in `defaultClientWorld`:

- Walks visible elements in document order, skipping `script`, `style`, `svg` internals, and hidden subtrees.
- Assigns refs `<snapshot_id>:e<n>` and stores `ref → { element, role, name }` in a `Map` that is replaced on each snapshot and cleared on navigation ([§4.5](#45-tool-2-browser_act)).
- Emits a compact indented tree capped at `max_nodes` (default `400`) and `24 KiB`:
  ```text
  [doc] "Checkout — Localhost" (http://localhost:3000/checkout) snapshot=7
    [nav]
      [7:e1] link "Home" href="/"
    [main]
      [7:e2] textbox "Email" value="user@example.com" required
      [7:e3] checkbox "Remember me" checked=false
      [7:e4] button "Pay $42.00"
  ```
- Resolves targets by ref (O(1)) or CSS `selector`. It checks `isConnected`, the recorded role and name, visibility, and enabled state, and scrolls the element into view before acting.

### 6.3 Navigation, Focus & Screenshots

- **Agent navigation must not steal focus.** `BrowserView::navigate_to_url` calls `focus_page`, which pulls focus out of the composer. Add `navigate_for_agent(url, wait_until, timeout, cx)` that follows `load_local_file`'s non-focusing path.
- **Navigation waiters:** Add `navigation_epoch: u64` and `pending_nav_waiters` to `BrowserView`. `page_load_changed` (`PageLoad::Finished`), `source_changed`, and `navigation_failed` resolve waiters for the current epoch, and return navigation errors immediately instead of waiting for the timeout. Bumping the epoch also bumps the tab's `snapshot_id`.
- **Screenshots never encode on the UI thread.** Capture with `takeSnapshotWithConfiguration:completionHandler:` (as `request_snapshot` does). Copy the RGBA bytes out of the native image, then crop, downscale to `max_edge`, and PNG-encode on `cx.background_executor()` before responding.

### 6.4 Surface Enumeration, Lifecycle & Data Stores

1. **`RightPanel::browsers` is mixed-use.** It holds both browser tabs (`RightPanelSurface::Browser(id)`) and file-editor HTML/PDF preview webviews (`RightPanelFileEditor.webview_id`). The dispatcher must find tabs **only** by iterating the calling session's `RightPanelSessionState.surfaces` (the active session's `self.surfaces`, or `self.session_states.get(&session_id)` for background sessions), match only `RightPanelSurface::Browser(id)`, and then apply the [§1](#1-surface-ownership) reachability check. It must never iterate `RightPanel::browsers` directly.
2. **Offscreen sizing:** A newly built `WKWebView` stays `0×0` until it paints in a visible tab (`sync_bounds`), and layout, `getBoundingClientRect()`, and snapshots fail at that size. A `BrowserView` that is created or driven offscreen (background session or collapsed panel) gets a fallback `1280×800` layout size with `set_visible(false)` until a visible frame paints real bounds.
3. **One ephemeral data store per session:** `WKWebsiteDataStore::nonPersistentDataStore()` returns a fresh store on every call. If each agent tab got its own, logging into the dev server in one tab would leave the next tab logged out. So `RightPanelSessionState` lazily creates **one** non-persistent store and reuses it for every agent-owned tab in that session, and drops it when the session closes. User-owned tabs keep the default persistent store. ***Unverified:*** how to pass a custom `WKWebsiteDataStore` through `wry::WebViewBuilder` 0.56, or whether `BrowserView` must build its `WKWebViewConfiguration` directly via `objc2-web-kit`.

---

## 7. Terminal Implementation (`crates/raku-terminal`)

### 7.1 Command Boundaries

Raw PTY streams give no signal for when a command ends or what its exit code was. There are two tiers.

**Tier 1 — Shell integration (Phase 4, with `terminal_write`).** Opt-out hooks loaded through a `ZDOTDIR` shim (`zsh`), an `--rcfile` shim (`bash`), or `-C` init (`fish`) when `TerminalSession::new` starts an interactive right-panel shell:

- **OSC 133:** `A` prompt start, `B` input start, `C` execution start, `D;<exit>` finished.
- **OSC 7:** `file://host/path` cwd updates.

The shims must source the user's real startup files first and must fail open: a broken hook leaves `CommandState::Unknown` rather than a broken shell.

```rust
pub enum CommandState {
    Unknown, // no integration, or inside SSH / subshell / REPL
    Prompt,  // between OSC 133 B and C
    Running { seq: u64, started_at: Instant, command_line: Option<String> },
}
```

**Tier 2 — Deterministic fallback (Phase 2, always available):**

- A monotonic `output_seq: u64`, `last_output_at: Instant`, and a bounded **independent output buffer** (§7.2).
- `terminal_read(mode: "delta", cursor)` returns only output after `cursor`, plus the new cursor.
- `wait(for: "pattern" | "idle")`, capped at `30_000 ms`.
- Live state from `Term` under a short lock: `alt_screen` (`TermMode::ALT_SCREEN`) and `bracketed_paste` (`TermMode::BRACKETED_PASTE`). From the OS, on the background executor (never in `render`): `fg_process` (`tcgetpgrp` + `proc_pidinfo`). `exited` / `exit_code` come from `TerminalUiEvent::ChildExited`.

***Unverified* — PTY tap point:** Check whether `alacritty_terminal` 0.26's `EventListener` surfaces unknown OSC sequences, or whether `raku-terminal` must tee the PTY reader before feeding `Term`. The tee is needed anyway for the §7.2 buffer, so Tier 1 should parse OSC 133/7 from the same tee.

### 7.2 Reads Never Contend With Rendering

`TerminalSession::full_text()` locks `FairMutex<Term>` while it walks up to `10_000` scrollback lines. Running it on a background thread does **not** fix the cost: rendering needs the same lock and stalls for as long as the reader holds it. So:

- **`screen` mode** locks `Term` only to copy the visible rows (≤ grid height). That is bounded and cheap.
- **`scrollback` and `delta` modes** never read `Term`. The PTY tee strips ANSI on the reader thread and appends cleaned text to a separate ring buffer (`VecDeque`, ~256 KiB, indexed by `output_seq`) behind its own lock, which rendering never takes. Truncation to `tail_lines` / `max_chars` (default 16 KiB, matching `REPORT_TAIL_CHARS` in [src/app/shell_runs.rs](../src/app/shell_runs.rs)) happens on the background executor.
- `full_text()` stays a one-shot used by `sh run` completion. Host tools do not call it.

### 7.3 Safety Guards

1. **Password-prompt detection is not "ECHO is off".** Measured: fresh macOS `zsh` and `bash` PTYs both have `ECHO` cleared at an ordinary idle prompt, because line editors (ZLE, readline) turn off echo and redraw input themselves. An `ECHO`-only guard would reject every normal command. The candidate signal is:
   - `ECHO` off **and** `ICANON` on. `getpass`-style prompts (`sudo`, `ssh`, `passwd`) keep canonical mode, while line editors turn `ICANON` off. And:
   - the foreground process group is not the shell (`tcgetpgrp`), or OSC 133 reports `Running`.

   When OSC 133 reports `Prompt`, it is never a secret prompt. ***Unverified:*** confirm `ICANON` behavior for `sudo`, `ssh`, `npm login`, `gpg`, and `zsh`/`bash`/`fish` idle prompts before relying on it. When it matches, `terminal_write` refuses with `awaiting_secret_input`, and `terminal_read` replaces the tail after the prompt line with `[input hidden]`.
2. **Human-typing and TUI collisions (for `run_command`):**
   - `ALT_SCREEN` active → `alt_screen_active` (use `send_keys` / `interrupt`, or a new terminal).
   - `CommandState::Running`, or a foreground process that is not the shell → `command_in_progress`.
   - `last_user_input_at` (recorded whenever `TerminalView` forwards user keystrokes) less than 2 s ago → `user_input_active`.
   - Under `BRACKETED_PASTE`, wrap multi-line commands in `\x1b[200~` … `\x1b[201~` before `\r`.
3. **OSC 52 stays blocked.** Keep ignoring `Event::ClipboardLoad`, so PTY output cannot read the clipboard.

### 7.4 Agent-Owned Terminals (Phase 4)

A right-panel PTY runs with the user's full privileges, **outside** the provider's sandbox. That is the main difference from a provider's own background shell, and the reason this capability comes last:

- `terminal_write(create)` is offered only to non-read-only sessions, and `cwd` must be inside the task workspace.
- `run_command` / `send_keys` follow §4.2: allowed without a prompt only in Full access on agent-owned terminals, and every call prompts in other modes. A user terminal with a `Control` grant always prompts, because the user may have state in it (an SSH session, a REPL, `sudo` credentials cached).
- **Relationship to `sh run`:** `sh run` ([src/app/shell_runs.rs](../src/app/shell_runs.rs)) stays the user-initiated, one-shot inline terminal for private data and password prompts. Right-panel terminals are persistent shells (dev servers, watchers, REPLs) that the user and agent share.

---

## 8. Desktop Dispatcher, Security & Surface → Agent UX

### 8.1 `HostToolsState` (`src/app/host_tools.rs` *(new)*)

Follow the queue-and-drain design of `SubagentsState` ([src/app/subagents.rs](../src/app/subagents.rs)):

1. `handle_driver_event` in [src/app/streaming.rs](../src/app/streaming.rs) catches `DriverEvent::HostToolRequested` (decoded from `ServerMessage::OwnerRequest`) and calls `self.host_tools.queue_request(session_id, request)`.
2. After the runtime drain in [src/app/runtime.rs](../src/app/runtime.rs), `reconcile_host_tools(window, cx)` pops the queued requests once all runtimes are back in place.
3. For each request:
   - Resolve the session and the target surface strictly from its `RightPanelSessionState.surfaces`.
   - Check, in order: reachability (§1), read-only, access-mode policy and origin (§4.2). Show an approval card if needed, with the §4.3 deadline.
   - Register a cancellation token in `HostToolsState::in_flight`, keyed by `(session_id, request_id)`.
   - Dispatch to the `BrowserView` / `TerminalView`. Heavy work runs on `cx.background_executor()`; native callbacks come back through the foreground executor.
   - Unless cancelled, call `runtime.driver.respond_host_tool(request_id, response)`.
4. **Cancellation:** `Command::Cancel`, session stop or removal, surface close, and grant revocation flip the matching tokens, dismiss pending approval cards, and wake waiting `wait` / `navigate` futures with `cancelled` (or `not_attached` on revocation).

### 8.2 Prompt-Injection Defenses

`browser_inspect` reads untrusted pages and `terminal_read` reads arbitrary process output, so a hostile page or log line may try to steer the model into `browser_act` or `terminal_write`.

1. **Session isolation and ownership:** A session reaches only its own agent-owned surfaces and the user surfaces explicitly granted to it. File-editor webviews are never reachable.
2. **Structural read-only:** Read-only sessions never receive write tools, and the dispatcher rejects them as a backstop.
3. **Mutations outside loopback need a human** in every mode except Full access (§4.2), and `eval` on user tabs always does.
4. **Untrusted-output framing:** Wrap DOM snapshots, console and network entries, and terminal text in collision-proof fences (reuse `longest_backtick_run` from [src/app/shell_runs.rs](../src/app/shell_runs.rs)), labeled as untrusted surface data, so content cannot close its own block. The same framing applies to Surface → Agent pushes (§8.3).

### 8.3 Surface → Agent (Phase 1)

These features need no host-tool bridge. They produce ordinary composer attachments: text blocks, plus images for providers that accept user images.

1. **Browser → composer:**
   - **Element picker** in the `BrowserView` toolbar (keyboard-operable: toggle, arrow keys to move through candidates, `enter` to pick, `escape` to cancel). It draws a highlight overlay from `defaultClientWorld` and captures `{ url, selector, tag, text, bounding_box, computed_styles_subset }` plus a cropped screenshot.
   - **Send console errors** when `error_count > 0`. This needs the §6.1 capture script, so that script ships in Phase 1.
2. **Terminal → composer:**
   - **"Send to Agent"** in the terminal selection context menu: `{ terminal_id, cwd, selected_text }`.
   - *(After shell integration)* a quick-attach affordance on non-zero OSC 133 `D` results.
3. **`@browser` / `@terminal` mentions** ([src/app/autocomplete.rs](../src/app/autocomplete.rs)) when the task has open surfaces. In Phase 1 they insert a snapshot of the active tab (URL plus compact tree) or terminal (cwd plus tail). From Phase 2 on, they also grant `Read` on that surface (§1).

### 8.4 Ambient Awareness Without Cache Busting (Phase 2)

- **Never change system instructions per turn** with URLs, DOM, or terminal output; that busts provider prompt caches.
- Append **two static sentences** to `USER_RUN_INSTRUCTIONS` ([driver/mod.rs](../crates/raku-core/src/driver/mod.rs)), when host tools are enabled, saying that `browser_*` / `terminal_*` reach this task's agent-opened and user-shared right-panel surfaces.
- Optionally append a turn-local suffix to the *user prompt*, only when the task has reachable surfaces:
  ```text
  [[raku-surfaces]]
  browser: tab=<uuid> owner=agent url="http://localhost:3000" loading=false errors=2
  terminal: id=<uuid> owner=user grant=read cwd="/path/to/repo" state=unknown fg="vite"
  [[/raku-surfaces]]
  ```
  Strip it from displayed and imported history the same way as `[[raku-session-title-language=...]]` ([title_language.rs](../crates/raku-core/src/driver/title_language.rs)) and `SUBAGENT_NOTE_START` / `[[raku-subagents]]` ([model.rs](../crates/raku-protocol/src/model.rs)).

### 8.5 Transcript Activity Rows (Phase 2)

Render `browser_*` and `terminal_*` calls with distinct icons (`icons/globe.svg`, `icons/terminal.svg`), compact summaries (`Click [7:e4] "Pay $42.00"`, `Run npm test`), failure and timeout badges with text, and a focusable **"Open tab"** button that reveals the matching surface.

---

## 9. Phases, Probes & Verification

### 9.1 Probes (Phase 0)

| # | Area | What to probe | Target | Needed by |
| --- | --- | --- | --- | --- |
| 1 | Codex images | Does `item/tool/call` `contentItems` accept `inputImage` data URLs? | [driver/codex.rs](../crates/raku-core/src/driver/codex.rs) | Phase 2 |
| 2 | Antigravity images & size | Are MCP `image` blocks forwarded? Real response size ceiling? | [driver/agy_mcp.rs](../crates/raku-core/src/driver/agy_mcp.rs) | Phase 2 |
| 3 | Pi images | Does the bundled Pi SDK forward `{ type: "image", data, mimeType }`? | [driver/pi.rs](../crates/raku-core/src/driver/pi.rs) | Phase 2 |
| 4 | PTY tap | Does `EventListener` expose OSC 133/7, or must we tee before `Term`? | [crates/raku-terminal](../crates/raku-terminal/src/lib.rs) | Phase 2 (tee), Phase 4 (OSC) |
| 5 | Ephemeral store | How to attach a shared non-persistent `WKWebsiteDataStore` via `wry` 0.56 | [crates/raku-browser](../crates/raku-browser/src/lib.rs) | Phase 3 |
| 6 | `WKContentWorld` | `objc2-web-kit` 0.3.2 features and the `callAsyncJavaScript` block signature | [Cargo.toml](../Cargo.toml) | Phase 1 |
| 7 | Secret-prompt signal | `ECHO`/`ICANON` state for `sudo`, `ssh`, `npm login`, `gpg`, and idle `zsh`/`bash`/`fish` prompts. Already measured: `ECHO` is off at idle `zsh` and `bash` prompts | [crates/raku-terminal](../crates/raku-terminal/src/lib.rs) | Phase 4 |
| 8 | Claude allowlist | Do `--allowedTools mcp__raku__*` entries suppress `can_use_tool` for SDK MCP write tools in every Claude permission mode? | [driver/claude.rs](../crates/raku-core/src/driver/claude.rs) | Phase 2 |

### 9.2 Implementation Phases

#### Phase 1 — Surface → Agent (no bridge, no new permissions)
- **Files:** [crates/raku-browser/src/lib.rs](../crates/raku-browser/src/lib.rs), `crates/raku-browser/src/inspector.js` *(new)*, [crates/raku-terminal/src/lib.rs](../crates/raku-terminal/src/lib.rs), [src/app/right_panel/mod.rs](../src/app/right_panel/mod.rs), [src/app/autocomplete.rs](../src/app/autocomplete.rs), [src/app/composer.rs](../src/app/composer.rs), [Cargo.toml](../Cargo.toml).
- **Deliverables:** `defaultClientWorld` script plumbing; page-world console/network capture plus the untrusted drain; compact snapshot (reused by `@browser`); element picker with cropped image; "Send console errors"; terminal "Send to Agent"; `@browser` / `@terminal`; untrusted framing.
- **Exit:** Keyboard-operable controls validated in the rebuilt `Raku Debug.app` on real provider turns, with no UI-thread stalls.

#### Phase 2 — Bridge plumbing & read-only inspection
- **Files:** `raku-protocol` ([protocol.rs](../crates/raku-protocol/src/protocol.rs), [model.rs](../crates/raku-protocol/src/model.rs), [driver_wire.rs](../crates/raku-protocol/src/driver_wire.rs)); `raku-core` ([server.rs](../crates/raku-core/src/server.rs), [daemon.rs](../crates/raku-core/src/daemon.rs), [driver/mod.rs](../crates/raku-core/src/driver/mod.rs), all four drivers, [agy_mcp.rs](../crates/raku-core/src/driver/agy_mcp.rs)); `resources/pi/host-tools.ts` *(new)*; `raku-client` ([process.rs](../crates/raku-client/src/process.rs), [driver.rs](../crates/raku-client/src/driver.rs)); `src/app/host_tools.rs` *(new)*, [streaming.rs](../src/app/streaming.rs), [runtime.rs](../src/app/runtime.rs), [right_panel/mod.rs](../src/app/right_panel/mod.rs), [transcript_view.rs](../src/app/transcript_view.rs).
- **Deliverables:**
  - `PROTOCOL_VERSION = 28`, `OwnerRequest` unicast routing for host tools **and** `subagent`, fail-fast synthesis.
  - `agy_mcp` claim fix.
  - Provider auto-allow for `raku` tools on all four providers.
  - Surface ownership and grant UI.
  - `browser_inspect` (all actions) and `terminal_read` (`screen`/`scrollback`/`delta`, `status`, `wait` for `pattern`/`idle`), with the PTY tee buffer.
  - Ambient suffix and transcript rows.
- **Exit:** Unit tests for owner unicast, no replay to a fresh subscriber (for both `subagent` and host tools), disconnect synthesis, non-owner answers rejected, multi-tool `agy` claim, `not_attached` on ungranted surfaces, and no `Term` lock taken by `scrollback`/`delta`. Real-CLI round-trips on each provider.

#### Phase 3 — Browser interaction
- **Files:** [crates/raku-browser/src/lib.rs](../crates/raku-browser/src/lib.rs), `inspector.js`, [right_panel/mod.rs](../src/app/right_panel/mod.rs), [approvals.rs](../src/app/approvals.rs), `host_tools.rs`.
- **Deliverables:** `browser_act` without `eval`; agent-owned tabs on the shared per-session ephemeral store; non-focusing `navigate_for_agent`; navigation waiters; offscreen sizing; snapshot-bound refs with `stale_ref`; access-mode approval cards with the Antigravity approval deadline.
- **Exit:** Real `WKWebView` tests for ref generation and staleness, `click`/`type`/`wait`, console capture, off-UI-thread screenshots, cross-session and `file://` rejection, and login persistence across two agent tabs in one session but not across sessions.

#### Phase 4 — Advanced control
- **Files:** [crates/raku-terminal/src/lib.rs](../crates/raku-terminal/src/lib.rs) plus shell hook assets under `resources/`, `host_tools.rs`, [approvals.rs](../src/app/approvals.rs).
- **Deliverables:** `browser_act(eval)`; shell integration (OSC 133/7, `CommandTracker`); `terminal_write` on agent-owned terminals; `Control` grants on user terminals; secret-prompt, alt-screen, user-typing, and in-progress guards; bracketed paste.
- **Exit:** Tests for OSC 133 boundaries, an idle prompt **not** flagged as secret, `sudo`/`ssh` prompts flagged, alt-screen and user-typing rejection, and a broken shell hook failing open.

### 9.3 Verification Commands

Per the project's development notes, don't run `cargo` while `bun ./scripts/dev.ts` is rebuilding; wait for the watcher to settle first.

```sh
cargo test -p raku-protocol
cargo test -p raku-core server::
cargo test -p raku-core agy_mcp
cargo test -p raku-browser
cargo test -p raku-terminal
cargo test --workspace

# Live provider probes (#[ignore] tests, mirroring pi_subagent)
cargo test -p raku-core host_tools -- --ignored
```
