# Browser & Terminal Bridge

**Status: design specification (not yet implemented)** — Sections marked *Unverified* must be probed against the real provider CLIs and platform webviews before code that depends on them is written.

This document specifies bidirectional communication between Raku's right-panel builtin browser ([crates/raku-browser](../crates/raku-browser/src/lib.rs)) and builtin terminal ([crates/raku-terminal](../crates/raku-terminal/src/lib.rs)) and all four agent providers (`Claude`, `Codex`, `Pi`, and `Antigravity`).

## Scope & Non-Goals

### Scope

- **Agent → Surface (all four providers):** Give the task's agent structured, permission-checked tools to inspect and drive the task's own right-panel browser tabs and terminals (`browser_inspect`, `browser_act`, `terminal_read`, `terminal_write`).
- **Surface → Agent (explicit & ambient):** Let the user push selected browser elements, console/network errors, terminal selections, and failed commands into the composer; keep the agent aware of open surfaces without invalidating provider prompt caches.
- **Session & privilege isolation:** Scope every tool call to the calling task's `session_id`, enforce `read_only` / `Supervised` / `Full` access policies, and protect the user's logged-in browser profile and interactive terminal prompts.

### Non-Goals

- **No CDP / Playwright / external Chromium:** macOS hosts `WKWebView` via `wry`, Windows hosts composition-rendered `ICoreWebView2` via `webview2-com`, and Linux currently has no embedded webview host (`host_error`). `WKWebView` has no Chrome DevTools Protocol; the bridge targets the common native capabilities of `WKWebView` + `WebView2` and omits browser tools on Linux.
- **No external CLI or localhost HTTP API exposed to workspace shells:** Agent-to-surface calls must not go through a bash-invoked CLI or `RAKU_API_TOKEN` in shell env (that fails in sandboxed/read-only runtimes, lets untrusted workspace scripts hijack the user's browser or terminal, breaks per-session scoping, and cannot return multimodal screenshots inline).
- **No daemon-owned PTY migration in Phase 1:** `TerminalView` currently owns the PTY inside GPUI, and `raku-daemon` exits with Desktop. Keep PTYs in Desktop for Phase 1 while keeping the wire protocol decoupled from GPUI so `TerminalSession` can move into `raku-core` when [docs/cli-implementation-plan.md](cli-implementation-plan.md) Phase 3+ decouples daemon lifetime.
- **No unsolicited automatic agent turns:** Console errors, failed requests, or background terminal output never start an agent turn on their own. Automatic continuation remains restricted to explicit user actions (like `sh run` in [src/app/shell_runs.rs](../src/app/shell_runs.rs)) or bounded blocking tool calls (`wait`).

---

## 1. Architecture & Transport Topology

Raku already routes client-hosted tools in-band across all four providers for `subagent` ([docs/subagents.md](subagents.md)). Browser and terminal communication generalizes that pattern into a **Host Tool Bridge** (`HostToolRequested` / `RespondHostTool`) shared by `subagent` and future desktop-hosted surfaces.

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
  │  • Non-replayable (`replayable = false`)
  │  • Unicast strictly to the single Surface Owner subscriber
  │  • Fails fast with `surface_unavailable` if absent or disconnected
  ▼  WebSocket (PROTOCOL_VERSION = 28)                               [crates/raku-protocol/src/protocol.rs]
Raku Desktop HostToolsState                                          [src/app/host_tools.rs (new)]
  │  1. Queued from streaming drain; reconciled once runtimes are in place
  │  2. Resolves session_id → RightPanelSessionState (strict session isolation)
  │  3. Enforces read_only / Supervised origin & PTY guards
  │  4. Runs async capture / extraction off the UI thread
  ▼
RightPanel → BrowserView / TerminalView
  │  Command::RespondHostTool { request_id, response }
  ▼
raku-daemon Hub → DriverControl::respond_host_tool → Provider tool result
```

### Why Generalized In-Band RPC Wins Over Alternatives

| Approach | Sandbox / Read-Only | Session & Auth Isolation | Multimodal Return | Transcript Integration | Verdict |
| --- | --- | --- | --- | --- | --- |
| **In-band Host Tool Bridge (chosen)** | Works in every sandboxed and read-only mode | No tokens in child env; bound to driver's authoritative `session_id` | Native MCP/extension image blocks (with blob fallback) | First-class activity rows linked by `call_id` | **Use** |
| **External CLI / Localhost HTTP via Bash** | Blocked by sandboxed shells without loopback networking | Env vars leak to untrusted tests/`postinstall` scripts; trivial privilege escalation | Requires temp files + second tool call to read | Collapses into generic Bash command rows | Reject |
| **CDP / Playwright sidecar** | Requires external browser or WebView2 debug flags | Separate browser profile; disconnected from `WKWebView` user sees | Yes, via extra socket | External to Raku UI | Reject (`WKWebView` lacks CDP) |

### Desktop vs. Daemon Ownership Seam

Today, `raku-daemon` dies with Desktop (`--parent-pid`), and Desktop owns `RightPanel` ([src/app/right_panel/mod.rs](../src/app/right_panel/mod.rs)), `BrowserView`, and `TerminalView`. Defining `HostToolRequest` and `HostToolResponse` purely in `raku-protocol` without GPUI types creates a clean seam:

1. **Phase 1 (Desktop-hosted surfaces):** `raku-daemon` routes `HostToolRequested` to the Desktop Surface Owner subscriber; `raku-cli` and secondary viewers set `owner = false` and never receive requests.
2. **Phase 2 (Daemon-hosted terminals, optional after [cli-implementation-plan.md](cli-implementation-plan.md) Phase 3):** Once `TerminalSession` (PTY + headless `alacritty_terminal::Term`) moves into `raku-core` and `TerminalView` becomes a thin subscriber, `raku-daemon` can handle `TerminalRead` / `TerminalWrite` locally when no Desktop Surface Owner is attached (enabling headless `raku run` terminal workflows without touching any provider driver). `BrowserView` always remains Desktop-owned because `WKWebView` and composition-hosted `WebView2` require a native GUI window.

---

## 2. Protocol & Hub Routing (`raku-protocol`, `raku-core`, `raku-client`)

Bump `PROTOCOL_VERSION` from `27` to `28` in [crates/raku-protocol/src/protocol.rs](../crates/raku-protocol/src/protocol.rs). Keep `subagent` on `SubagentRequested` / `RespondSubagent` in Phase 1 to avoid unnecessary churn; all browser and terminal host tools use the generalized `HostTool*` messages below.

### Wire Types (`raku-protocol`)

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

#[derive(Clone, Debug, Default, Deserialize, Serialize, Eq, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct HostToolCapabilities {
    /// True only for the GUI Desktop client that owns RightPanel surfaces.
    /// CLI and secondary read-only viewers pass false.
    pub owner: bool,
    /// Platform- and config-filtered tools this owner can execute (e.g.
    /// Linux omits BrowserInspect and BrowserAct).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tools: Vec<HostToolKind>,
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
    /// Fallback when a provider rejects inline base64 images or when an
    /// attachment reference is preferred.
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

#### Payload Size Cap

Keep encoded `HostToolContent::Image` payloads **≤ 1.5 MiB** (`data_base64` ≤ 2.0 MiB). This stays well below `MAX_BODY_BYTES` (`8 * 1024 * 1024` in [crates/raku-core/src/driver/agy_mcp.rs](../crates/raku-core/src/driver/agy_mcp.rs#L32)) and `MAX_WIRE_MESSAGE_BYTES` (`48 * 1024 * 1024` in [crates/raku-protocol/src/protocol.rs](../crates/raku-protocol/src/protocol.rs#L26)).

### Protocol, Driver & Client Wiring Sites

| Crate | File | Addition |
| --- | --- | --- |
| `raku-protocol` | [protocol.rs](../crates/raku-protocol/src/protocol.rs) | Bump `PROTOCOL_VERSION` to `28`; add `#[serde(default)] host_tools: HostToolCapabilities` to `ClientMessage::Hello`; add `Command::RespondHostTool { request_id: String, response: HostToolResponse }`; add `host_tools: HostToolLaunch` to `WireDriverStartOptions` |
| `raku-protocol` | [model.rs](../crates/raku-protocol/src/model.rs) | Add `HostTool*` types above; add `DriverEvent::HostToolRequested(HostToolRequest)` |
| `raku-protocol` | [driver_wire.rs](../crates/raku-protocol/src/driver_wire.rs) | Encode/decode `DriverEvent::HostToolRequested` (`"hostToolRequested"`) |
| `raku-core` | [driver/mod.rs](../crates/raku-core/src/driver/mod.rs) | Add `DriverStartOptions.host_tools: HostToolLaunch`; add `DriverHandle::respond_host_tool` and `DriverControl::respond_host_tool(&self, request_id: String, response: HostToolResponse)` |
| `raku-core` | [daemon.rs](../crates/raku-core/src/daemon.rs) | Forward `Command::RespondHostTool { request_id, response }` to `driver.respond_host_tool(request_id, response)` |
| `raku-core` | [server.rs](../crates/raku-core/src/server.rs) | Add `Command::RespondHostTool { .. }` to `command_targets_runtime`; implement Surface Owner registration and unicast routing in `Hub` |
| `raku-client` | [process.rs](../crates/raku-client/src/process.rs) | Send `HostToolCapabilities` in `ClientMessage::Hello` (set `owner: true` only for Desktop GUI client; omit `Browser*` on `#[cfg(not(any(target_os = "macos", target_os = "windows")))]`) |
| `raku-client` | [driver.rs](../crates/raku-client/src/driver.rs) | Add `respond_host_tool(&self, request_id: String, response: HostToolResponse)` sending `Command::RespondHostTool` |

### Mandatory `Hub` Routing Invariants ([crates/raku-core/src/server.rs](../crates/raku-core/src/server.rs))

`raku-daemon` supports up to `MAX_CONNECTIONS` concurrent WebSocket clients. Broadcasting `HostToolRequested` or storing it in the replay journal would execute mutating actions (`click`, `terminal_write`) multiple times or hang when headless CLI clients are connected. `Hub` must enforce four invariants:

1. **Single Surface Owner registration:**
   `HubState` tracks `surface_owner: Option<(u64, HostToolCapabilities)>`. When a `Hello` sets `host_tools.owner == true`, it becomes the registered owner (superseding any stale previous owner, or rejecting a second live owner if multi-window is unsupported — in Raku's single-window architecture, the newest authenticated Desktop connection replaces an orphaned handle and any displaced owner's pending requests are failed immediately).
2. **Non-replayable (`replayable = false`):**
   `HostToolRequested` MUST NEVER be pushed into `HubState::journal`. Reconnecting clients must never replay old browser clicks or terminal writes.
3. **Unicast delivery (never `Self::broadcast`):**
   Add `Hub::emit_to_surface_owner(&self, session_id, runtime_id, event)`:
   - Look up `state.surface_owner`.
   - Verify `state.active_runtimes.get(&session_id) == Some(&runtime_id)`.
   - Assign the next per-runtime `sequence` (preserving sequence monotonicity on the stream, or send on a dedicated `ServerMessage::HostToolRequest` / ephemeral `ServerMessage::Event` with `replayable = false` — if using `ServerMessage::Event`, skip `journal` and send only to `owner_subscriber.messages`).
   - Record `(session_id, runtime_id, request_id) -> owner_subscriber_id` in `HubState::pending_host_tools: HashMap<(Uuid, Uuid, String), u64>`.
4. **Fail-fast on absence, disconnect, cancel, or runtime exit:**
   - **No owner connected at emit time** (or `owner.messages.try_send` fails / queue full): do not drop silently — immediately call `backend.respond_host_tool(session_id, runtime_id, request_id, error_response("surface_unavailable", ...))` on a worker/backend handle outside `HubState` lock.
   - **Owner disconnects (`Hub::unsubscribe`):** Drain every `(sess, rt, req_id)` in `pending_host_tools` owned by `subscriber_id` and immediately respond with `surface_disconnected` so no provider driver blocks until timeout.
   - **Owner answers (`Command::RespondHostTool`):** Remove `(session_id, runtime_id, request_id)` from `pending_host_tools` before forwarding to `backend`.
   - **Cancel / runtime teardown:** `Command::Cancel` and `Hub::end_runtime` remove matching `(session_id, runtime_id, _)` entries from `pending_host_tools`.

---

## 3. Tool Contract & Schemas (4-Tool Privilege Split)

### Why 4 Tools (Not 20, Not 2)

- **Why not 20 single-verb tools:** Codex freezes `dynamicTools` in the thread at `thread/start` and ignores updates on `thread/resume` ([docs/subagents.md](subagents.md#L410-L424)). Adding a single browser or terminal action later would break resumed Codex threads, and 20 separate schemas waste context tokens on every provider.
- **Why not 1 `browser` + 1 `terminal` mega-tool:** Claude Code gates parallel tool execution and `--allowedTools` per tool name using `annotations.readOnlyHint` ([driver/claude.rs](../crates/raku-core/src/driver/claude.rs#L208-L212)). Merging read and write actions into one tool either forces unsafe auto-approval of `eval`/`terminal_write` or forces harmless `snapshot`/`terminal_read` calls behind user approval prompts and blocks read-only side chats/subagents from inspecting surfaces.

Expose **4 coarse, privilege-split tools** with an `action` discriminator:

| Tool Name | `readOnlyHint` | Supervised Mode Default | Read-Only SideChat / Subagent | Actions |
| --- | --- | --- | --- | --- |
| `browser_inspect` | `true` | Auto-allow (`localhost`; prompt optional for external) | Allowed (if policy allows) | `list`, `snapshot`, `screenshot`, `console`, `network`, `selection` |
| `browser_act` | `false` | Prompt (auto-allow `localhost` configurable) | Disabled | `open`, `navigate`, `back`, `forward`, `reload`, `click`, `type`, `press_key`, `scroll`, `wait`, `eval`, `close` |
| `terminal_read` | `true` | Auto-allow | Allowed | `list`, `read`, `status`, `wait` |
| `terminal_write` | `false` | Prompt | Disabled | `create`, `run_command`, `send_keys`, `interrupt`, `close` |

### Strict Timeout Cap

Every blocking action (`browser_act` `navigate` / `wait` / `eval`, `terminal_read` `wait`, `terminal_write` `run_command` with `wait_ms`) **must enforce a hard server-side cap of `30_000 ms`** (default `10_000 ms` or `15_000 ms`). Antigravity enforces a hard 180 s total timeout on MCP calls that ignores progress notifications ([docs/subagents.md](subagents.md#L454-L460)). On timeout, return `is_error: false` with `{ "timed_out": true, ...partial_state }` for `wait` / `run_command(wait_ms)`, or structured `timeout` error for hard failures, rather than letting the transport kill the MCP call.

### Tool 1: `browser_inspect`

`annotations.readOnlyHint = true`

| Action | Required Fields | Optional Fields | Return Payload (JSON in text block, plus Image block for `screenshot`) |
| --- | --- | --- | --- |
| `list` | — | — | `{ tabs: [{ tab_id, title, url, active, loading, ephemeral, error_count }] }` |
| `snapshot` | — | `tab_id`, `max_nodes` (default `400`), `include_console` (`bool`), `include_network` (`bool`) | `{ tab_id, url, title, loading, tree, truncated, console?, network? }` |
| `screenshot` | — | `tab_id`, `selector`, `max_edge` (default `1280`, max `1920`) | Text metadata `{ tab_id, url, title, width, height }` + `HostToolContent::Image` (or `BlobImage`) |
| `console` | — | `tab_id`, `since_seq` (`u64`), `level` (`"all" \| "error" \| "warn"`) | `{ tab_id, next_seq, entries: [{ seq, level, text, source, ts }] }` |
| `network` | — | `tab_id`, `since_seq` (`u64`), `failed_only` (`bool`) | `{ tab_id, next_seq, entries: [{ seq, method, url, status, ok, duration_ms, error }] }` |
| `selection` | — | `tab_id` | `{ tab_id, url, text, html_snippet? }` |

If `tab_id` is omitted, target the active `RightPanelSurface::Browser` of the calling session (returning `not_found` if the session has no browser tab).

**Input schema example:**

```json
{
  "type": "object",
  "properties": {
    "action": { "type": "string", "enum": ["list", "snapshot", "screenshot", "console", "network", "selection"] },
    "tab_id": { "type": "string", "description": "Browser tab UUID from list; defaults to active browser tab of this task." },
    "max_nodes": { "type": "integer", "minimum": 1, "maximum": 1000 },
    "include_console": { "type": "boolean" },
    "include_network": { "type": "boolean" },
    "selector": { "type": "string", "description": "Optional CSS selector to crop screenshot." },
    "max_edge": { "type": "integer", "minimum": 256, "maximum": 1920 },
    "since_seq": { "type": "integer", "minimum": 0 },
    "level": { "type": "string", "enum": ["all", "error", "warn"] },
    "failed_only": { "type": "boolean" }
  },
  "required": ["action"],
  "additionalProperties": false
}
```

### Tool 2: `browser_act`

`annotations.readOnlyHint = false`

| Action | Required Fields | Optional Fields | Return Payload |
| --- | --- | --- | --- |
| `open` | `url` | `ephemeral` (`bool`, default `true` for agent-opened tabs), `reveal` (`bool`, default `true`), `wait_until` (`"load" \| "domcontentloaded" \| "none"`), `timeout_ms` | `{ tab_id, url, title, loading, timed_out, new_console_errors }` |
| `navigate` | `url` | `tab_id`, `wait_until`, `timeout_ms` | Compound state (below) |
| `back` / `forward` / `reload` | — | `tab_id`, `hard` (`bool` for `reload`), `wait_until`, `timeout_ms` | Compound state |
| `click` | `ref` or `selector` | `tab_id`, `button` (`"left" \| "right" \| "middle"`), `click_count` (`1 \| 2`) | Compound state |
| `type` | `ref` or `selector`, `text` | `tab_id`, `clear` (`bool`), `submit` (`bool`) | Compound state |
| `press_key` | `key` | `tab_id`, `modifiers` (`["cmd" \| "ctrl" \| "alt" \| "shift"]`) | Compound state |
| `scroll` | — | `tab_id`, `ref` or `selector`, `delta_x`, `delta_y`, `to` (`"top" \| "bottom"`) | Compound state |
| `wait` | — | `tab_id`, `selector`, `text`, `load_state`, `timeout_ms` (default `10000`, max `30000`) | Compound state + `matched: bool`, `timed_out: bool` |
| `eval` | `expression` | `tab_id`, `await_promise` (`bool`, default `true`), `timeout_ms` (max `15000`) | `{ tab_id, url, value, new_console_errors }` |
| `close` | `tab_id` | — | `{ closed: true, tab_id }` |

**Compound post-action metadata (essential for Antigravity):** Because `agy` executes MCP calls sequentially even when `readOnlyHint: true` ([docs/subagents.md](subagents.md#L461-L462)), every mutating `browser_act` action returns `{ ok, tab_id, url, title, loading, new_console_errors }` in the same response so the model sees page navigation and JS exceptions immediately without a follow-up `browser_inspect` call.

### Tool 3: `terminal_read`

`annotations.readOnlyHint = true`

| Action | Required Fields | Optional Fields | Return Payload |
| --- | --- | --- | --- |
| `list` | — | — | `{ terminals: [{ terminal_id, title, cwd, active, exited, exit_code, command_state, fg_process, alt_screen }] }` |
| `read` | — | `terminal_id`, `mode` (`"screen" \| "scrollback" \| "delta"`, default `"screen"`), `cursor` (`u64` output_seq for `delta`), `tail_lines` (default `200`, max `2000`), `max_chars` (default `16384`, max `32768`), `ansi` (`bool`, default `false`) | `{ terminal_id, mode, cursor, truncated, alt_screen, awaiting_secret_input, command_state, last_exit_code, text }` |
| `status` | — | `terminal_id` | `{ terminal_id, cwd, fg_process, alt_screen, bracketed_paste, echo_enabled, command_state, last_exit_code, exited, exit_code, grid_size, output_seq }` |
| `wait` | `for` (`"command_finish" \| "pattern" \| "idle"`) | `terminal_id`, `pattern` (regex, required for `"pattern"`), `idle_ms` (default `1000`), `timeout_ms` (default `15000`, max `30000`) | `{ terminal_id, matched, timed_out, cursor, command_state, last_exit_code, tail }` |

### Tool 4: `terminal_write`

`annotations.readOnlyHint = false`

| Action | Required Fields | Optional Fields | Return Payload |
| --- | --- | --- | --- |
| `create` | — | `cwd` (must stay within task workspace unless approved), `title`, `reveal` (`bool`, default `true`) | `{ terminal_id, cwd, command_state }` |
| `run_command` | `command` | `terminal_id`, `wait_ms` (default `5000`, max `30000`; `0` = return immediately after write) | `{ terminal_id, command_seq, settled, exit_code, timed_out, cursor, tail }` |
| `send_keys` | `keys` | `terminal_id`, `bracketed_paste` (`bool`) | `{ terminal_id, cursor, alt_screen }` |
| `interrupt` | — | `terminal_id`, `signal` (`"INT" \| "TERM" \| "EOF"`, default `"INT"`) | `{ terminal_id, sent: true }` |
| `close` | `terminal_id` | — | `{ closed: true, terminal_id }` |

### Standard Error Codes

All errors return `HostToolResponse { is_error: true, content: [Text { text: json!({ error: code, message, ...details }) }] }`:

| Code | Meaning |
| --- | --- |
| `surface_unavailable` / `surface_disconnected` | No Desktop Surface Owner is connected, or it disconnected mid-call |
| `not_found` | Target `tab_id` or `terminal_id` does not exist in this session |
| `cross_session_denied` | Target surface belongs to another task |
| `permission_denied` | User declined the action on the approval card |
| `origin_blocked` | Target URL scheme/origin blocked by policy (`file://` outside workspace, restricted internal schemes) |
| `read_only_mode` | Write tool invoked inside a read-only side chat or read-only subagent |
| `timeout` | Operation exceeded its bounded deadline |
| `cancelled` | Task turn cancelled (`Command::Cancel`) or session closed |
| `alt_screen_active` | `run_command` refused because a full-screen TUI (`vim`, `less`, `htop`) owns the terminal |
| `awaiting_secret_input` | PTY `ECHO` is disabled (password/passphrase prompt); hand off to user via `sh run` or prompt |
| `user_input_active` | User typed into the terminal within the collision window (2 s) |
| `command_in_progress` | `run_command` refused because a foreground command is already running |
| `webview_not_ready` | Windows WebView2 composition controller not yet initialized or failed to load |
| `unsupported_platform` | Browser surface unavailable on this OS (Linux) |

---

## 4. Provider Bridge Wiring (All 4 Providers)

Reuse the existing transport mechanisms built for `subagent` ([docs/subagents.md#phase-3-bridge](subagents.md#phase-3-bridge)), gated by `DriverStartOptions.host_tools.enabled_tools`:

### Shared Tool Definition Helpers

Centralize schema and description builders in `crates/raku-protocol/src/model.rs` alongside `subagent_tool_description` / `subagent_tool_input_schema`:

- `RAKU_MCP_SERVER = "raku"` (rename or alias `SUBAGENT_MCP_SERVER`).
- `host_tool_definition(tool: HostToolKind) -> HostToolDefinition` returning `{ name, description, input_schema, read_only }`.
- `host_tool_request_from_arguments(request_id, call_id, tool, arguments) -> HostToolRequest`.

### 4.1 Claude Code ([crates/raku-core/src/driver/claude.rs](../crates/raku-core/src/driver/claude.rs))

1. **Reuse SDK MCP server `"raku"`:** Enable `--mcp-config '{"mcpServers":{"raku":{"type":"sdk","name":"raku"}}}'` and `initialize.request.sdkMcpServers: ["raku"]` whenever **either** `delegates` **or** `!host_tools.enabled_tools.is_empty()`.
2. **Allowlist read-only tools automatically:** Pass `--allowedTools` entries for `mcp__raku__browser_inspect` and `mcp__raku__terminal_read` (when enabled) so read-only inspection never blocks on permission prompts in Supervised mode; leave `mcp__raku__browser_act` and `mcp__raku__terminal_write` governed by Raku's access mode / desktop approval policy.
3. **Expose in `tools/list`:** In `handle_subagent_mcp_message` (rename to `handle_raku_mcp_message`), list enabled host tools alongside `subagent`, each with:
   - `"_meta": {"anthropic/alwaysLoad": true}` (prevents hiding behind tool search)
   - `"annotations": {"readOnlyHint": tool.is_read_only()}` (allows Claude Code to run `browser_inspect` / `terminal_read` concurrently with sibling read calls).
4. **Dispatch `tools/call`:** Match `params.name` against enabled `HostToolKind`s, extract `_meta["claudecode/toolUseId"]` as `call_id`, insert into `pending_host_tools` (alongside `subagent_calls`), and emit `DriverEvent::HostToolRequested`.
5. **Respond (`CommandMessage::RespondHostTool`):** Map `HostToolResponse` to MCP JSON-RPC result:
   - `HostToolContent::Text { text }` → `{"type": "text", "text": text}`
   - `HostToolContent::Image { mime_type, data_base64, .. }` → `{"type": "image", "data": data_base64, "mimeType": mime_type}`
   - `HostToolContent::BlobImage { path_hint, blob_ref, .. }` → `{"type": "text", "text": format!("Screenshot saved: {}", ...)}`
   - `"isError": response.is_error`.

### 4.2 Codex ([crates/raku-core/src/driver/codex.rs](../crates/raku-core/src/driver/codex.rs))

1. **Tool naming:** Prefix Codex dynamic tools as `raku_browser_inspect`, `raku_browser_act`, `raku_terminal_read`, `raku_terminal_write` to avoid collisions with Codex's built-in code-mode tool names (per [docs/subagents.md](subagents.md#L406-L409)).
2. **Thread-start freeze workaround:** Codex stores `dynamicTools` on `thread/start` and ignores updates on `thread/resume`. Therefore:
   - On every non-read-only task thread, declare all 4 tools (`raku_browser_*` only if platform supports it, or declare all 4 and return `unsupported_platform` on Linux if a thread migrates).
   - On `read_only` threads (side chat / read-only subagent), declare only `raku_browser_inspect` and `raku_terminal_read`.
   - Enforce live enable/disable flags and platform checks inside Desktop's dispatcher as well.
3. **Dispatch & reply:** `item/tool/call` for any `raku_*` name emits `DriverEvent::HostToolRequested`; `CommandMessage::RespondHostTool` replies with `{ id, result: { contentItems, success: !response.is_error } }`.
4. **Unverified — Codex `inputImage` support in `item/tool/call`:** Probe `codex app-server` to verify whether `contentItems` accepts `{"type": "inputImage", "imageUrl": "data:image/png;base64,..."}` (or similar schema). If rejected, fall back to storing the screenshot as a workspace-readable temp PNG / `BlobStore` path and returning `{"type": "inputText", "text": "<path + dimensions>"}`.

### 4.3 Pi ([crates/raku-core/src/driver/pi.rs](../crates/raku-core/src/driver/pi.rs) + `resources/pi/host-tools.ts` *(new)*)

1. **Bundled extension (`resources/pi/host-tools.ts` *(new)*):** Mirror [resources/pi/subagent.ts](../resources/pi/subagent.ts) and `ask-user-question.ts`:
   - Pass enabled tool names/flags via `RAKU_HOST_TOOLS` env var (JSON array of enabled `HostToolKind`s).
   - Register each enabled tool (`browser_inspect`, `browser_act`, `terminal_read`, `terminal_write`) with `executionMode: "parallel"` for read-only tools and sequential for write tools.
   - Inside `execute(toolCallId, params, signal, _onUpdate, ctx)`, call `ctx.ui.input("raku:host_tool", JSON.stringify({ callId: toolCallId, tool, arguments: params }), { signal })`.
2. **Driver bridge (`driver/pi.rs`):** Recognize `PI_HOST_TOOL_REQUEST_TITLE = "raku:host_tool"` in `extension_ui_request`, emit `DriverEvent::HostToolRequested`, and answer `CommandMessage::RespondHostTool` as serialized JSON `{ content, isError }` via `extension_ui_response { id, value }`.
3. **Extension decoding:** Parse the JSON `{ content, isError }` answer; if `isError`, throw `new Error(text)`; otherwise map `text` and `image` blocks into Pi's `{ content: [...], details: {} }`.
4. **Unverified — Pi extension `image` content block format:** Verify against the bundled Pi version that `{ type: "image", data: base64, mimeType: "image/png" }` in a custom tool's `execute` return is forwarded to the model.

### 4.4 Antigravity ([crates/raku-core/src/driver/agy.rs](../crates/raku-core/src/driver/agy.rs) & [crates/raku-core/src/driver/agy_mcp.rs](../crates/raku-core/src/driver/agy_mcp.rs))

1. **Generalize `SubagentBridge` → `RakuMcpBridge`:** Serve enabled host tools alongside `subagent` on the existing per-runtime bearer-gated `127.0.0.1:0/mcp` server, with `_meta: {"antigravity/alwaysLoad": true}` and `_meta.antigravity.eagerMcpServers: ["raku"]`.
2. **Required bug fix in `agy_mcp.rs` `Shared::claim()`:**
   Currently `AnnouncedCall` in [crates/raku-core/src/driver/agy_mcp.rs](../crates/raku-core/src/driver/agy_mcp.rs#L67-L70) only stores `(call_id, arguments)`, and `Shared::claim()` ([L184-L209](../crates/raku-core/src/driver/agy_mcp.rs#L184-L209)) matches ACP `tool_call` announcements to HTTP `tools/call` requests by **arguments alone**. Once multiple tools share the `"raku"` MCP server, `AnnouncedCall` and `claim()` **must match on `(tool_name, normalized_arguments)`** (preserving FIFO order for identical repeated calls) so `browser_inspect` and `terminal_read` calls with overlapping keys (`{ action: "list" }`) never steal each other's `call_id`.
3. **Permission auto-approval:** In [driver/agy.rs](../crates/raku-core/src/driver/agy.rs#L298-L307), extend `is_raku_subagent_permission` into `raku_mcp_auto_approve_permission(params)`: auto-approve `subagent`, `browser_inspect`, and `terminal_read` on `raku` MCP server in Supervised mode; prompt or defer `browser_act` / `terminal_write` according to desktop origin/access policy.
4. **Sequentiality mitigation:** Because `agy` runs MCP tool calls sequentially regardless of `readOnlyHint`, keep compound payloads on `browser_inspect(snapshot, include_console: true)` and `browser_act` return values so multi-step checks take fewer turns.
5. **Unverified — `agy` MCP `image` content blocks & max payload:** Probe `agy acp` (v1.5.27+) to confirm whether `tools/call` responses containing `{"type": "image", "data": ..., "mimeType": "image/png"}` reach the model intact and verify the exact body size ceiling below `MAX_BODY_BYTES` (8 MiB).

---

## 5. Browser Bridge Implementation (`crates/raku-browser` & `RightPanel`)

### 5.1 JS World & IPC Isolation

**Never expose a privileged page-to-host message channel (`window.webkit.messageHandlers.*` / `window.chrome.webview.postMessage`) to arbitrary web origins.** Any loaded page could call it to spoof logs or trigger host actions.

- **macOS (`WKWebView`):**
  - Run inspector, DOM snapshot, click, type, scroll, and wait scripts inside **`WKContentWorld::defaultClientWorld`** via `callAsyncJavaScript:arguments:inFrame:inContentWorld:completionHandler:`. Scripts in `defaultClientWorld` see the live DOM without colliding with page globals or being tampered with by page scripts.
  - Run `browser_act(eval)` in **`WKContentWorld::pageWorld`** only when explicitly authorized by the user/origin policy.
  - **Console & network capture:** Install a minimal `DocumentStart` `WKUserScript` in `pageWorld` via `WKUserContentController` that wraps `console.{log,info,warn,error,debug}`, `window.onerror`, `unhandledrejection`, and `fetch`/`XMLHttpRequest` failures, writing into a **strictly bounded ring buffer** (`200` entries, `64 KiB` text cap) stored via a closure / non-writable symbol or per-navigation random nonce. `defaultClientWorld` drains the buffer when `browser_inspect(console | network | snapshot)` runs — eliminating untrusted page-to-native IPC altogether.
  - **`Cargo.toml` note:** Enable `WKContentWorld`, `WKUserContentController`, `WKUserScript`, `WKScriptMessageHandler`, `WKWebsiteDataStore`, and `WKWebViewConfiguration` features on `objc2-web-kit` in [Cargo.toml](../Cargo.toml#L112-L120).
- **Windows (`ICoreWebView2`):**
  - Install the same bounded ring-buffer log shim via `AddScriptToExecuteOnDocumentCreated`.
  - Replace the current fire-and-forget `evaluate_script` ([crates/raku-browser/src/lib.rs](../crates/raku-browser/src/lib.rs#L683-L685)) with `ExecuteScriptWithResult` using an async completion handler routed through `Deferred` ([crates/raku-browser/src/lib.rs](../crates/raku-browser/src/lib.rs#L1235-L1252)) so structured JSON return values and JS exceptions return cleanly without re-entering GPUI borrows.
- **Native input limitation (`event.isTrusted`):**
  - Isolated-world JS `click()` / `dispatchEvent()` / native value setter handles ~95% of dev/QA flows, but pages checking `event.isTrusted` (native file pickers, certain OAuth/payment widgets, clipboard writes) reject synthetic DOM events. Document this clearly in tool results when a click has no effect; if native trusted clicks are needed later, Windows already forwards mouse events via `SendMouseInput` ([crates/raku-browser/src/lib.rs](../crates/raku-browser/src/lib.rs#L944-L965)), while macOS would require AppKit `NSEvent` synthesis or user handoff.

### 5.2 Compact DOM / Accessibility Snapshot (`crates/raku-browser/src/inspector.js` *(new)*)

Returning raw `document.body.outerHTML` overwhelms context windows with SVG paths, Tailwind classes, and hydration state. Instead, embed a single self-contained JS module (`crates/raku-browser/src/inspector.js`):

- Walks visible DOM elements in document order, skipping `script`/`style`/`svg` internals/hidden subtrees.
- Assigns ephemeral integer refs (`e1`, `e2`, ...) stored in a `WeakMap` / `Map` inside `defaultClientWorld` (re-keyed per snapshot, invalidated on navigation).
- Formats a compact indented tree capped at `max_nodes` (default `400`) and `24 KiB` text:
  ```text
  [doc] "Checkout — Localhost" (http://localhost:3000/checkout)
    [nav]
      [e1] link "Home" href="/"
    [main]
      [e2] textbox "Email" value="user@example.com" required
      [e3] checkbox "Remember me" checked=false
      [e4] button "Pay $42.00"
  ```
- Resolves `click` / `type` / `scroll` targets by `ref` (fast O(1) lookup) or fallback CSS `selector`, verifying visibility/enabled state and scrolling into view before acting.

### 5.3 Navigation, Focus & Off-UI-Thread Screenshots

- **Agent navigation must not steal keyboard focus:** `BrowserView::navigate_to_url` calls `self.focus_page(cx)` ([crates/raku-browser/src/lib.rs](../crates/raku-browser/src/lib.rs#L1830)), which steals focus from the chat composer. Add `navigate_for_agent(&mut self, url, wait_until, timeout, cx)` following `load_local_file`'s non-focusing pattern.
- **Navigation waiter state:** Add `navigation_epoch: u64` and `pending_nav_waiters: Vec<NavWaiter>` to `BrowserView`. `page_load_changed` (`PageLoad::Finished`), `source_changed`, and `navigation_failed` resolve waiters matching the active epoch, returning provisional navigation errors immediately instead of waiting for timeout.
- **Off-UI-thread screenshot encoding (performance invariant):**
  - Capture raw pixels on the main thread (macOS: `WKWebView::takeSnapshotWithConfiguration_completionHandler`, reusing the pattern in `request_snapshot` at [crates/raku-browser/src/lib.rs](../crates/raku-browser/src/lib.rs#L2046-L2081); Windows: `ICoreWebView2::CapturePreview` to an in-memory `IStream` — currently unimplemented at line 2084).
  - Copy raw RGBA bytes off the native object and send them to **`cx.background_executor().spawn(...)`** to crop (if `selector` bounding box given), downscale to `max_edge` (default `1280 px`), and PNG-encode (`image` crate already enables `"png"` in [Cargo.toml](../Cargo.toml#L59)) before invoking the `RespondHostTool` callback. Never encode PNGs on the UI thread.

### 5.4 Surface Enumeration & Background/Offscreen Lifecycle ([src/app/right_panel/mod.rs](../src/app/right_panel/mod.rs))

1. **Critical codebase pitfall — `RightPanel::browsers` is mixed-use:**
   `RightPanel::browsers` holds **both** user browser tabs (`RightPanelSurface::Browser(id)`) **and** file editor HTML/PDF preview webviews (`RightPanelFileEditor.webview_id`) ([src/app/right_panel/mod.rs](../src/app/right_panel/mod.rs#L152-L153), [L1427-L1452](../src/app/right_panel/mod.rs#L1427-L1452)).
   - **Invariant:** The dispatcher must discover and validate browser tabs **exclusively** by iterating the calling `session_id`'s `RightPanelSessionState.surfaces` (active session's `self.surfaces` or background session's `self.session_states.get(&session_id)`), matching only `RightPanelSurface::Browser(id)`. Never iterate `RightPanel::browsers` directly, or an agent could navigate a PDF preview or read another task's tab.
2. **Offscreen / Background-Session Creation & Sizing:**
   - Creating a `BrowserView` requires `&mut Window` (`wry::WebViewBuilder::build_as_child(window)` on macOS; `window_hwnd` + `window.create_native_surface()` on Windows). Pass `window` from `Raku`'s drain / dispatcher context.
   - Currently a newly built `WKWebView` starts at `0×0` until painted in a visible tab (`sync_bounds` in `render_page_area`). Layout, `getBoundingClientRect()`, and `takeSnapshotWithConfiguration` fail or return empty on a `0×0` view. When a `BrowserView` is created or driven offscreen (background session or panel collapsed), apply a fallback offscreen layout size (e.g., `1280×800`, keeping `set_visible(false)`) until a visible frame paints real bounds.
   - On Windows, `WebviewHost::create` completes asynchronously (`webview_ready` at [crates/raku-browser/src/lib.rs](../crates/raku-browser/src/lib.rs#L1677-L1699)). Queue incoming agent JS/screenshot requests in a `PendingAgentOp` queue behind `webview_ready` (alongside `pending_load`) with cancellation/timeout support so early calls against a freshly opened tab never silently drop.
3. **Ephemeral vs. Persistent Profile:**
   - Today both `WKWebView` (default `WKWebsiteDataStore`) and `WebView2` ([user_data_folder](../crates/raku-browser/src/lib.rs#L550-L556)) share persistent cookies/auth with the user.
   - Default `browser_act(open)` to `ephemeral: true` (isolated non-persistent store) so automated browsing does not inherit personal logins unless the user explicitly opens/attaches a persistent tab or passes `ephemeral: false` with approval.
   - **Unverified — Ephemeral WebView profiles under pinned `wry` 0.56 & `webview2-com` 0.38:** Verify how to attach `WKWebsiteDataStore::nonPersistentDataStore` via `wry::WebViewBuilder` (or direct `objc2-web-kit` `WKWebViewConfiguration` if `wry` doesn't expose it) on macOS and `ICoreWebView2EnvironmentOptions` / `ICoreWebView2ControllerOptions::SetIsInPrivateModeEnabled(true)` on Windows alongside `CreateCoreWebView2CompositionControllerWithOptions`.

---

## 6. Terminal Bridge Implementation (`crates/raku-terminal`)

### 6.1 Two-Tier Command Boundary & State Model

Raw PTY streams give no signal for when a shell command ends or what its exit code was. Avoid `write` → `sleep` → `read` polling loops using a two-tier model:

#### Tier 1: Shell Integration (OSC 133 + OSC 7)

Provide opt-outable shell integration hooks (loaded via `ZDOTDIR`/env shim for `zsh`, `--rcfile`/shim for `bash`, `-C` init for `fish`, prompt hook for `pwsh` when starting interactive right-panel shells in `TerminalSession::new`):

- **OSC 133 (`FinalTerm` / semantic prompt):**
  - `\x1b]133;A\x07`: prompt start
  - `\x1b]133;B\x07`: command input start (prompt end)
  - `\x1b]133;C\x07`: command execution start
  - `\x1b]133;D;<exit_code>\x07`: command finished with integer exit code
- **OSC 7:** `file://host/path` live `cwd` updates.

Maintain a `CommandTracker` inside `TerminalSession`:

```rust
pub enum CommandState {
    Unknown, // Shell lacks integration, or inside SSH / subshell / REPL
    Prompt,  // Between OSC 133 B and C (idle at prompt)
    Running { seq: u64, started_at: Instant, command_line: Option<String> },
}
```

- **Unverified — `alacritty_terminal` 0.26 VTE / PTY hook point:** Verify whether `alacritty_terminal::event::EventListener` surfaces unknown OSC sequences (`133`/`7`) or whether `raku-terminal` must wrap/tee the PTY reader or `vte::Perform` before feeding `Term` ([Cargo.toml](../Cargo.toml#L38), [crates/raku-terminal/src/lib.rs](../crates/raku-terminal/src/lib.rs#L157-L200)).

#### Tier 2: Deterministic Fallback (Non-Integrated Shells, SSH, REPLs, TUIs)

When `CommandState == Unknown` (SSH session, nested `python` REPL, `nix develop`, user disabled shell hooks):

- Track a monotonic **`output_seq: u64`** and `last_output_at: Instant` plus a bounded cleaned-text delta buffer (`VecDeque` capped at ~256 KiB).
- `terminal_read(mode: "delta", cursor)` returns only bytes/lines produced since `cursor` plus the new `cursor`.
- `terminal_read(wait)` supports `for: "command_finish"` (resolves immediately on OSC 133 `D` or falls back cleanly if `CommandState::Unknown`), `for: "pattern"` (regex over incremental output), and `for: "idle"` (no PTY output for `idle_ms`), always capped at `30_000 ms`.
- Query **live terminal state** (`terminal_read(status)`):
  - `alt_screen`: `term.mode().contains(TermMode::ALT_SCREEN)`
  - `bracketed_paste`: `term.mode().contains(TermMode::BRACKETED_PASTE)`
  - `fg_process`: Unix `tcgetpgrp(pty_fd)` + `proc_pidinfo` / `/proc/<pgid>` on `cx.background_executor()` (never in `render`)
  - `echo_enabled`: Unix `termios` `ECHO` bit check on the PTY master/slave fd
  - `exited` / `exit_code`: from `TerminalUiEvent::ChildExited` ([crates/raku-terminal/src/lib.rs](../crates/raku-terminal/src/lib.rs#L128)).

### 6.2 Non-Blocking Extraction & Safety Guards

1. **Off-UI-thread reads:** `TerminalSession::full_text()` ([crates/raku-terminal/src/lib.rs](../crates/raku-terminal/src/lib.rs#L363-L375)) locks `FairMutex<Term>` across up to `10_000` scrollback lines. Clone `Arc<FairMutex<Term>>` and extract/strip-ANSI/truncate (default `16 KiB` tail, matching `REPORT_TAIL_CHARS` in [src/app/shell_runs.rs](../src/app/shell_runs.rs#L17)) on `cx.background_executor()`.
2. **Password / `ECHO`-off guard:** Before executing `terminal_write(run_command | send_keys)`, check PTY `ECHO` (Unix `tcgetattr`). If `ECHO` is cleared (e.g., `sudo`, `ssh` passphrase, `npm login`), **refuse the write** with `awaiting_secret_input` and do not capture or return secret prompt echoes.
3. **Human-typing & TUI collision guards:**
   - Record `last_user_input_at: Instant` whenever `TerminalView` forwards keyboard input from the user.
   - `terminal_write(run_command)` checks:
     - If `ALT_SCREEN` is active → return `alt_screen_active` (agent must use `send_keys` / `interrupt` or create a new terminal).
     - If `CommandState::Running` or foreground process is not the shell → return `command_in_progress`.
     - If `last_user_input_at` was < 2 seconds ago → return `user_input_active`.
   - When `TermMode::BRACKETED_PASTE` is set and `command` contains newlines (or non-trivial shell text), wrap with `\x1b[200~` + `command` + `\x1b[201~` before `\r` so multi-line commands do not execute line-by-line prematurely.
4. **Preserve OSC 52 security:** Keep `Event::ClipboardLoad` ignored ([crates/raku-terminal/src/lib.rs](../crates/raku-terminal/src/lib.rs#L175-L178)) so untrusted PTY output cannot read the user's clipboard.
5. **Relationship to `sh run` ([src/app/shell_runs.rs](../src/app/shell_runs.rs)):**
   `sh run` stays the user-initiated, one-shot inline terminal for private data, `sudo`/password prompts, and explicit user-approved commands. Right-panel terminals are persistent workspace shells (dev servers, test watchers, REPLs) shared cleanly between user and agent.

---

## 7. Desktop Dispatcher, Security Policy & Surface → Agent UX

### 7.1 Desktop HostToolsDispatcher (`src/app/host_tools.rs` *(new)*)

Follow the exact queuing and drain architecture of `SubagentsState` ([src/app/subagents.rs](../src/app/subagents.rs#L64-L96), [src/app/streaming.rs](../src/app/streaming.rs#L606-L610), [src/app/runtime.rs](../src/app/runtime.rs#L3813-L3816)):

1. `handle_driver_event` in `src/app/streaming.rs` catches `DriverEvent::HostToolRequested(request)` and pushes `(session_id, request)` onto `self.host_tools.queue_request(session_id, request)`.
2. At the end of the runtime drain in `src/app/runtime.rs`, `self.reconcile_host_tools(window, cx)` pops queued requests once all session runtimes are back in place.
3. For each request:
   - Look up `session = self.state.sessions.iter().find(|s| s.id == session_id)`.
   - Verify policy (`read_only` check, origin check, Supervised approval if needed).
   - Register a cancellation token (`Arc<AtomicBool>`) in `HostToolsState::in_flight` keyed by `(session_id, request_id)`.
   - Dispatch to the target `BrowserView` / `TerminalView` (resolved strictly from `session_id`'s `RightPanelSessionState.surfaces`), running heavy capture/extraction on `cx.background_executor()` and marshalling native callbacks via `Deferred` / `foreground_executor`.
   - On completion (if not cancelled), send `runtime.driver.respond_host_tool(request_id, response)`.
4. **Cancellation & cleanup:** `Command::Cancel`, session stop, or session removal flips all matching cancellation tokens in `HostToolsState::in_flight`, drops pending approval cards, and wakes any waiting `wait` / `navigate` futures immediately with `cancelled`.

### 7.2 Security & Prompt-Injection Defenses

Because `browser_inspect` reads untrusted web pages and `terminal_read` reads arbitrary process output (build logs, `curl` output, remote SSH), a hostile webpage or log line can try to prompt-inject the model into calling `browser_act(eval)` or `terminal_write(run_command)`.

1. **Strict session isolation:** A session can read/write **only** `RightPanelSurface::Browser` and `RightPanelSurface::Terminal` entries inside its own `RightPanelSessionState.surfaces` (never another task's tabs, never `RightPanelFileEditor.webview_id`).
2. **Structural read-only restriction:** Side chats and read-only subagents never receive `browser_act` or `terminal_write` in `DriverStartOptions.host_tools`; `HostToolsState` also rejects write tools defensively if `session.read_only` is true.
3. **Browser origin policy & approval cards ([src/app/approvals.rs](../src/app/approvals.rs)):**
   - `about:blank`, `localhost`, `127.0.0.1`, `[::1]`: allowed automatically in `Supervised` mode for `browser_inspect` (and optionally `browser_act` via a setting toggle).
   - External `http://` / `https://` origins: in `Supervised` mode, prompt the user via Raku's existing approval card (`src/app/approvals.rs`) showing the exact origin, tool action, and target/expression before navigating or acting (with session-scoped "Allow this origin for this task" option).
   - `file://` URLs: reject unless canonical path resides inside the task's workspace directory (`origin_blocked`).
   - Block dangerous schemes (`javascript:`, `vbscript:`, `data:` top-level navigation).
4. **Untrusted-output framing:** Wrap DOM snapshots, console logs, network bodies, and terminal text in collision-proof dynamic delimiters (reusing `longest_backtick_run` from [src/app/shell_runs.rs](../src/app/shell_runs.rs#L272-L284)) tagged as untrusted external surface data so page text cannot close its own block.

### 7.3 Reverse Direction: Surface → Agent

1. **Explicit User Push (Highest Signal):**
   - **Browser → Composer:**
     - **Element Picker** button in `BrowserView` toolbar: enters isolated-world hover highlight overlay; clicking an element captures `{ url, selector, tag, text, bounding_box, computed_styles_subset }` plus a cropped PNG screenshot and attaches a compact chip to the composer.
     - **Send Console Errors** action when `error_count > 0` attaches recent error entries as an attachment chip.
   - **Terminal → Composer:**
     - Right-click context menu action **"Send to Agent"** on terminal selection ([crates/raku-terminal/src/lib.rs](../crates/raku-terminal/src/lib.rs#L12)) attaches `{ terminal_id, cwd, selected_text }`.
     - Optional quick-attach affordance on OSC 133 non-zero command failures (`D;<nonzero>`).
   - **Composer `@` mentions ([src/app/autocomplete.rs](../src/app/autocomplete.rs)):** Offer `@browser` (active tab snapshot/URL) and `@terminal` (active terminal tail/cwd) in `@` autocomplete whenever the active task has open browser/terminal surfaces, inserting structured attachment chips or tokens.
2. **Ambient Awareness Without Prompt-Cache Busting:**
   - **Never mutate system instructions per turn** with changing URLs, DOM trees, or terminal output — that busts Anthropic/OpenAI/Gemini prompt prefix caches on every message.
   - Append **two static sentences** to `USER_RUN_INSTRUCTIONS` in [crates/raku-core/src/driver/mod.rs](../crates/raku-core/src/driver/mod.rs#L36-L63) stating that `browser_*` and `terminal_*` inspect and control this task's own right-panel browser and terminal tabs (when enabled).
   - Optionally append a **turn-local hidden suffix** on the *user prompt* only when the task actually has open browser or terminal surfaces:
     ```text
     [[raku-surfaces]]
     browser: tab=<uuid> url="http://localhost:3000" loading=false errors=2
     terminal: id=<uuid> cwd="/path/to/repo" state=running fg="vite"
     [[/raku-surfaces]]
     ```
     Strip `[[raku-surfaces]]...[[/raku-surfaces]]` from displayed/imported history using the same mechanism as `[[raku-session-title-language=...]]` ([title_language.rs](../crates/raku-core/src/driver/title_language.rs)) and `[[raku-subagents]]` ([model.rs](../crates/raku-protocol/src/model.rs#L1340-L1341)).
3. **Transcript Activity Rows:**
   - Render `browser_*` and `terminal_*` calls with distinct icons (`icons/globe.svg`, `icons/terminal.svg`), compact action summaries (e.g., `Click [e4] "Save"`, `Run npm test`), inline failure/timeout badges, and a focusable **"Open tab"** button that reveals and focuses the corresponding `RightPanelSurface::Browser(id)` or `RightPanelSurface::Terminal(id)`.

---

## 8. Phased Implementation Plan, Verification & Unverified Probes

### Unverified Probes (Must Run in Phase 0)

| # | Area | What to Probe | Target |
| --- | --- | --- | --- |
| 1 | Codex `dynamicTools` images | Whether `item/tool/call` `contentItems` accepts `{"type":"inputImage","imageUrl":"data:image/png;base64,..."}` | [driver/codex.rs](../crates/raku-core/src/driver/codex.rs) |
| 2 | Antigravity MCP images & size | Whether `agy acp` forwards MCP `{"type":"image","data":...,"mimeType":"image/png"}` from `tools/call` and its max HTTP response size | [driver/agy_mcp.rs](../crates/raku-core/src/driver/agy_mcp.rs) |
| 3 | Pi extension image blocks | Exact return shape (`{ type: "image", data, mimeType }`) supported by the bundled Pi SDK | [driver/pi.rs](../crates/raku-core/src/driver/pi.rs) |
| 4 | `alacritty_terminal` 0.26 OSC tap | Whether `EventListener` exposes OSC 133/7 or if `raku-terminal` must tee PTY bytes before `Term` | [crates/raku-terminal/src/lib.rs](../crates/raku-terminal/src/lib.rs) |
| 5 | Ephemeral WebView stores | How `WKWebsiteDataStore::nonPersistentDataStore` hooks into `wry` 0.56 and `SetIsInPrivateModeEnabled` into `webview2-com` 0.38 composition controllers | [crates/raku-browser/src/lib.rs](../crates/raku-browser/src/lib.rs) |
| 6 | macOS `WKContentWorld` flags | Exact `objc2-web-kit` 0.3.2 Cargo features (`WKContentWorld`, `WKUserContentController`, `WKUserScript`) and `callAsyncJavaScript` block signature | [Cargo.toml](../Cargo.toml) |

### Implementation Phases

#### Phase 0 — Probes
- Run ignored probe tests against real `claude`, `codex`, `pi`, and `agy` binaries plus a standalone `WKWebView` / `alacritty_terminal` probe test.
- Update the 6 *Unverified* items above with measured findings before implementing Phase 1+.

#### Phase 1 — Protocol, Hub Routing & 4-Provider Plumbing
- **Files:**
  - [crates/raku-protocol/src/protocol.rs](../crates/raku-protocol/src/protocol.rs), [model.rs](../crates/raku-protocol/src/model.rs), [driver_wire.rs](../crates/raku-protocol/src/driver_wire.rs)
  - [crates/raku-core/src/server.rs](../crates/raku-core/src/server.rs), [daemon.rs](../crates/raku-core/src/daemon.rs), [driver/mod.rs](../crates/raku-core/src/driver/mod.rs)
  - [crates/raku-core/src/driver/claude.rs](../crates/raku-core/src/driver/claude.rs), [codex.rs](../crates/raku-core/src/driver/codex.rs), [pi.rs](../crates/raku-core/src/driver/pi.rs), [agy.rs](../crates/raku-core/src/driver/agy.rs), [agy_mcp.rs](../crates/raku-core/src/driver/agy_mcp.rs)
  - `resources/pi/host-tools.ts` *(new)*
  - [crates/raku-client/src/process.rs](../crates/raku-client/src/process.rs), [driver.rs](../crates/raku-client/src/driver.rs)
  - `src/app/host_tools.rs` *(new)*, [src/app/streaming.rs](../src/app/streaming.rs), [src/app/runtime.rs](../src/app/runtime.rs)
- **Deliverables:**
  - `PROTOCOL_VERSION = 28`, `HostTool*` types, `Hub` Surface Owner unicast + non-replayable emit + fail-fast disconnect synthesis.
  - `agy_mcp.rs` `AnnouncedCall` / `Shared::claim()` fix keyed on `(tool_name, normalized_arguments)`.
  - All 4 provider drivers wired end-to-end with stub/echo `list` handlers in `src/app/host_tools.rs`.
- **Exit criteria:** Unit tests verify `Hub` unicast, non-replay on reconnect, disconnect synthesis, and `agy_mcp` multi-tool claim; real-CLI tests on each provider complete a round-trip tool call.

#### Phase 2 — Terminal Bridge (`crates/raku-terminal`)
- **Files:**
  - [crates/raku-terminal/src/lib.rs](../crates/raku-terminal/src/lib.rs) (plus shell hook assets under `resources/`)
  - [src/app/right_panel/mod.rs](../src/app/right_panel/mod.rs), `src/app/host_tools.rs` *(new)*
- **Deliverables:**
  - OSC 133 (`A`/`B`/`C`/`D`) + OSC 7 parser and `CommandTracker`, `output_seq` delta ring buffer, async `FairMutex<Term>` extraction on `background_executor`.
  - Unix `termios` `ECHO`-off check, `alt_screen` / `last_user_input_at` / `command_in_progress` guards, bracketed paste wrapping, `terminal_read` & `terminal_write` execution.
- **Exit criteria:** Unit/integration tests cover OSC 133 command boundaries, delta cursor reads, `alt_screen` & `ECHO`-off rejection, and user-typing conflict rejection.

#### Phase 3 — Browser Bridge (`crates/raku-browser`)
- **Files:**
  - [Cargo.toml](../Cargo.toml), [crates/raku-browser/Cargo.toml](../crates/raku-browser/Cargo.toml)
  - [crates/raku-browser/src/lib.rs](../crates/raku-browser/src/lib.rs), `crates/raku-browser/src/inspector.js` *(new)*
  - [src/app/right_panel/mod.rs](../src/app/right_panel/mod.rs), [src/app/approvals.rs](../src/app/approvals.rs), `src/app/host_tools.rs` *(new)*
- **Deliverables:**
  - `WKContentWorld::defaultClientWorld` + `DocumentStart` bounded log ring buffer (macOS); `AddScriptToExecuteOnDocumentCreated` + `ExecuteScriptWithResult` + `CapturePreview` + `PendingAgentOp` queue (Windows).
  - Non-focusing `navigate_for_agent`, monotonic `navigation_epoch` waiters, offscreen `1280×800` fallback sizing, off-UI-thread screenshot downscale + PNG encoding.
  - Session-scoped `RightPanelSurface::Browser` lookup (excluding `RightPanelFileEditor.webview_id`), origin policy + approval cards, dynamic untrusted-output delimiters.
- **Exit criteria:** Real `WKWebView` / `WebView2` tests verify `snapshot` ref generation, `click`/`type`/`wait`, console error capture, off-UI-thread `screenshot`, and cross-session / `file://` rejection.

#### Phase 4 — Surface → Agent UX & Entry Points
- **Files:**
  - [crates/raku-browser/src/lib.rs](../crates/raku-browser/src/lib.rs), [crates/raku-terminal/src/lib.rs](../crates/raku-terminal/src/lib.rs)
  - [src/app/right_panel/mod.rs](../src/app/right_panel/mod.rs) (unhide browser/terminal entry points where ready), [src/app/autocomplete.rs](../src/app/autocomplete.rs), [src/app/composer.rs](../src/app/composer.rs), [src/app/transcript_view.rs](../src/app/transcript_view.rs)
  - [crates/raku-core/src/driver/mod.rs](../crates/raku-core/src/driver/mod.rs), [crates/raku-protocol/src/model.rs](../crates/raku-protocol/src/model.rs)
- **Deliverables:**
  - Element picker + cropped image chip, "Send console errors", terminal "Send to Agent", `@browser` / `@terminal` autocomplete, `[[raku-surfaces]]` turn-local context note + history stripping, transcript rows with "Open tab" affordance.
- **Exit criteria:** Keyboard-accessible controls pass manual validation in the rebuilt `Raku Debug.app` against real provider turns without UI-thread stalls or prompt-cache regressions.

### Verification Commands

```sh
# Protocol & Hub routing unit tests
cargo test -p raku-protocol
cargo test -p raku-core server::

# Antigravity MCP multi-tool claim & driver tests
cargo test -p raku-core agy_mcp

# Browser & Terminal crate tests
cargo test -p raku-browser
cargo test -p raku-terminal

# Full workspace check
cargo test --workspace

# Live provider probe tests (once implemented as #[ignore] tests, mirroring pi_subagent)
cargo test -p raku-core host_tools -- --ignored
```
