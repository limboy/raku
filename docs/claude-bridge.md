# Claude Code bridge compatibility

The December 2026 bridge update was checked against Claude Code **2.1.340**
and the matching [Agent SDK type definitions](https://unpkg.com/@anthropic-ai/claude-agent-sdk@0.3.340/sdk.d.ts).
See also the [upstream SDK changelog](https://github.com/anthropics/claude-agent-sdk-typescript/blob/main/CHANGELOG.md).

Every stream starts with `initialize`, even without Raku's MCP server. Its
response retains version, capabilities and settings metadata, and supplies
command descriptions, argument hints, builtin scope and aliases. Later bare
`system/init` command names preserve that metadata; `commands_changed` replaces
the catalog, including an empty catalog.

Live effort changes use `apply_flag_settings`. An empty settings overlay probes
the control handler before Raku accepts live changes. A rejected or unanswered
probe makes `apply_options` request a process restart for an effort change.
Leaving ultracode explicitly sends `ultracode: false`; clearing effort sends
`effortLevel: null`. Optional launch flags (`--safe-mode` and
`--forward-subagent-text`) are detected from CLI help and cached by executable
identity. These probes run on provider workers, outside rendering.

Claude owns the covered approvals in `acceptEdits` and `auto`. Any
`can_use_tool` escalated from those modes waits for the user. Permission
suggestions become explicit session/persistent choices; suppressed rules and
unchecked auto-mode requests offer only one-time approval. Both the actual
snake_case wire hints and older camelCase spellings are accepted. Native
permission notifications are disabled because Raku supplies its own.

MCP form elicitations preserve `property_order`, scalar types, enum values,
optional fields and defaults. URL elicitations expose a user-opened link and
wait for confirmation. Dismissing sends `cancel`; invalid typed answers reopen
the form. Unsupported schemas are cancelled with a visible notice rather than
leaving the MCP call waiting forever.

Subagent envelopes route by stable `agent_id`, falling back to
`parent_tool_use_id`. Task run ids reject late events from earlier runs, and
parent/type/duration/reason metadata is retained. Main-thread envelopes are
retained only for the current turn so `assistant.supersedes` can replay surviving
provider output in order. Aborted replies, plugin failures, persistence loss and
structured startup/terminal reasons surface as diagnostics.

`conversation_reset` keeps Raku's local history readable while replacing the
native cursor and invalidating checkpoints from the discarded context. New
human prompts carry a UUID and explicit human provenance; delegated prompts and
forwarded subagent results do not claim human provenance.

Catalog probes disable all hooks without suppressing command discovery.
One-shot titles, headlines and commit messages use safe mode when supported,
with isolated MCP configuration and disabled hooks as the compatibility
fallback. `--bare` is deliberately avoided because it discards OAuth/keychain
authentication.

Daemon protocol **24** carries the new control events. Run the core/protocol
tests and the native `user_input` tests for regression coverage. Live metadata
and effort control checks need no model calls. UI validation remains opt-in
under the project's development guidance.
