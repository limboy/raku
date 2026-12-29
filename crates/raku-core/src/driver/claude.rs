//! Claude Code's streaming-input session.
//!
//! `claude` accepts a realtime stream of user messages on stdin and answers on
//! stdout, which is the same transport the Claude Agent SDK's `query()` drives —
//! the SDK is a wrapper around these flags, not a separate capability. One
//! process serves the whole conversation, and `--permission-prompt-tool stdio`
//! makes it ask the host before running a tool instead of deciding alone.
//! A user message written mid-turn is folded into the running turn at the next
//! model call rather than queued as a turn of its own, which is what makes
//! steering a plain write.
//!
//! Flags and payloads here were read off the real CLI and the SDK's own
//! invocation, not guessed. `--permission-prompt-tool` in particular is absent
//! from `claude --help`.

use super::compaction::CompactionTracker;
use raku_protocol::capabilities::RuntimeCapabilities;
use raku_protocol::compaction::{
    CompactionRequest, CompactionStatus, CompactionTrigger, ContextCompaction,
};
use raku_protocol::context_inspection::{ContextDetail, RakuToolContextSource};
use std::collections::{HashMap, HashSet};
use std::fs::File;
use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::thread;
use std::time::Duration;

use anyhow::{Context as _, anyhow};
use crossbeam_channel::{Sender, unbounded};
use parking_lot::Mutex;
use serde_json::{Value, json};
use uuid::Uuid;

mod elicitation;
use elicitation::{elicitation_response, request_elicitation, retry_elicitation};
#[cfg(test)]
mod bridge_update_tests;

use super::activity;
use crate::driver::{
    DriverControl, DriverEventSender, DriverEventSink, DriverStartOptions, SessionOptions,
};
use crate::model::{
    ActivityItem, ActivityKind, BackgroundWorkEvent, BackgroundWorkItem, BackgroundWorkKey,
    BackgroundWorkKind, BackgroundWorkStatus, DriverEvent, PermissionOption, PlanDecision,
    PlanStep, PlanStepStatus, ProviderResumeCursor, RuntimeMode, UserInputAnswer,
    UserInputDelivery, UserInputOption, UserInputQuestion, unix_time_millis,
};

enum CommandMessage {
    Compact(CompactionRequest),
    Prompt(String),
    Steer(String),
    Cancel,
    Respond {
        request_id: String,
        option_id: String,
    },
    RespondUserInput {
        request_id: String,
        input: Value,
        answers: Vec<UserInputAnswer>,
    },
    RespondElicitation {
        request_id: String,
        request: Value,
        answers: Vec<UserInputAnswer>,
    },
    RespondPlan {
        request_id: String,
        input: Value,
        decision: PlanDecision,
    },
    Options(SessionOptions),
    StopBackgroundWork {
        key: BackgroundWorkKey,
        control_id: String,
    },
    /// A message written as-is: replies to the CLI's own control requests.
    Raw(Value),
    Shutdown,
}

/// Raku's in-process MCP server, declared on the command line. The CLI's MCP
/// client reaches it through `mcp_message` control requests on this same
/// stream, so delegation and host tools need no subprocess, socket or token.
fn raku_mcp_config() -> String {
    json!({"mcpServers": {crate::model::RAKU_MCP_SERVER: {
        "type": "sdk",
        "name": crate::model::RAKU_MCP_SERVER,
    }}})
    .to_string()
}

/// The tool's name as Claude Code's permission rules spell it.
fn subagent_tool_permission() -> String {
    format!(
        "mcp__{}__{}",
        crate::model::RAKU_MCP_SERVER,
        crate::model::SUBAGENT_TOOL
    )
}

fn claude_raku_allowed_tools(
    delegates: bool,
    host_tools: &[crate::model::HostToolKind],
    daemon_tools: &[crate::model::DaemonToolKind],
) -> Vec<String> {
    let mut allowed = Vec::new();
    if delegates {
        allowed.push(subagent_tool_permission());
    }
    for tool in host_tools {
        allowed.push(tool.claude_allowed_tool_name());
    }
    for tool in daemon_tools {
        allowed.push(tool.claude_allowed_tool_name());
    }
    allowed
}

const INITIALIZE_REQUEST_ID: &str = "raku-initialize";
const FLAG_SETTINGS_PROBE_ID: &str = "raku-flag-settings-probe";
const EFFORT_REQUEST_PREFIX: &str = "raku-effort-";
const PROMPT_SUGGESTION_ENV: &str = "CLAUDE_CODE_ENABLE_PROMPT_SUGGESTION";

/// Initialize every session, including ones without an SDK MCP server, so
/// metadata and capabilities are available before the first model call.
fn initialize_request(has_raku_mcp: bool, prompt_suggestions: bool) -> Value {
    let mut value = json!({
        "type": "control_request",
        "request_id": INITIALIZE_REQUEST_ID,
        "request": {"subtype": "initialize"}
    });
    if has_raku_mcp {
        value["request"]["sdkMcpServers"] = json!([crate::model::RAKU_MCP_SERVER]);
    }
    if prompt_suggestions {
        value["request"]["promptSuggestions"] = json!(true);
    }
    value
}

fn flag_settings_request(request_id: &str, settings: Value) -> Value {
    json!({
        "type": "control_request",
        "request_id": request_id,
        "request": {"subtype": "apply_flag_settings", "settings": settings}
    })
}

fn effort_settings(effort: Option<&str>) -> Value {
    // Explicitly clear ultracode even if the numeric effort did not change.
    // Null restores the configured/default effort rather than inventing one.
    if effort == Some("ultracode") {
        json!({"effortLevel": "ultracode", "ultracode": true})
    } else {
        json!({"effortLevel": effort, "ultracode": false})
    }
}

/// Answers one `mcp_message` control request with a JSON-RPC message.
fn mcp_control_response(request_id: &str, response: Value) -> Value {
    json!({
        "type": "control_response",
        "response": {
            "subtype": "success",
            "request_id": request_id,
            "response": {"mcp_response": response},
        }
    })
}

/// Serves the `raku` in-process MCP server: its handshake, `subagent`, and
/// desktop-hosted browser/terminal tools. Returns whether the request was Raku's.
fn handle_raku_mcp_message(
    value: &Value,
    events: &DriverEventSender,
    commands: &Sender<CommandMessage>,
    state: &ClaudeStreamState,
) -> bool {
    if value.pointer("/request/subtype").and_then(Value::as_str) != Some("mcp_message")
        || value
            .pointer("/request/server_name")
            .and_then(Value::as_str)
            != Some(crate::model::RAKU_MCP_SERVER)
    {
        return false;
    }
    let Some(request_id) = value.get("request_id").and_then(Value::as_str) else {
        return true;
    };
    let message = value
        .pointer("/request/message")
        .cloned()
        .unwrap_or(Value::Null);
    let rpc_id = message.get("id").cloned();
    let reply = |result: Value| {
        let _ = commands.send(CommandMessage::Raw(mcp_control_response(
            request_id,
            json!({"jsonrpc": "2.0", "id": rpc_id.clone().unwrap_or(json!(0)), "result": result}),
        )));
    };
    match message.get("method").and_then(Value::as_str) {
        Some("initialize") => reply(json!({
            "protocolVersion": message
                .pointer("/params/protocolVersion")
                .cloned()
                .unwrap_or(json!("2025-06-18")),
            "capabilities": {"tools": {}},
            "serverInfo": {"name": crate::model::RAKU_MCP_SERVER, "version": "1"},
        })),
        Some("tools/list") => {
            let mut tools_list = Vec::new();
            if !state.subagent_agents.is_empty() {
                tools_list.push(json!({
                    "name": crate::model::SUBAGENT_TOOL,
                    "description": crate::model::subagent_tool_description(&state.subagent_agents),
                    "inputSchema": crate::model::subagent_tool_input_schema(&state.subagent_agents),
                    // MCP tools otherwise wait behind tool search, where the model
                    // reaches for its built-in Agent tool first.
                    "_meta": {"anthropic/alwaysLoad": true},
                    // Claude Code runs an MCP tool alongside its siblings only when it
                    // is read-only; otherwise two `subagent` calls in one message run
                    // one after the other. The call itself touches nothing: each
                    // child enforces its own access mode, never wider than the task's.
                    "annotations": {"readOnlyHint": true},
                }));
            }
            for &tool in &state.enabled_host_tools {
                let def = crate::model::host_tool_definition(tool);
                tools_list.push(json!({
                    "name": def.name,
                    "description": def.description,
                    "inputSchema": def.input_schema,
                    "_meta": {"anthropic/alwaysLoad": true},
                    "annotations": {"readOnlyHint": def.read_only},
                }));
            }
            for &tool in &state.enabled_daemon_tools {
                let def = crate::model::daemon_tool_definition(tool);
                tools_list.push(json!({
                    "name": def.name,
                    "description": def.description,
                    "inputSchema": def.input_schema,
                    "_meta": {"anthropic/alwaysLoad": true},
                    "annotations": {"readOnlyHint": def.read_only},
                }));
            }
            let tools = Value::Array(tools_list);
            reply(json!({"tools": tools}));
            let record = super::context_inspection::raku_tool_context(
                RakuToolContextSource::ToolDefinition,
                &state.subagent_agents,
                tools.as_array().cloned(),
            );
            let _ = events.send(DriverEvent::RakuToolsUpdated(Box::new(record)));
        }
        Some("tools/call") if rpc_id.is_some() => {
            let tool_name = message.pointer("/params/name").and_then(Value::as_str);
            let call_id = message
                .pointer("/params/_meta/claudecode~1toolUseId")
                .and_then(Value::as_str)
                .map(str::to_owned);
            let arguments = message
                .pointer("/params/arguments")
                .cloned()
                .unwrap_or(Value::Null);
            if tool_name == Some(crate::model::SUBAGENT_TOOL) && !state.subagent_agents.is_empty() {
                state
                    .subagent_calls
                    .lock()
                    .insert(request_id.to_owned(), rpc_id.clone().unwrap_or(json!(0)));
                let _ = events.send(DriverEvent::SubagentRequested(
                    crate::model::subagent_request_from_arguments(
                        request_id.to_owned(),
                        call_id,
                        &arguments,
                    ),
                ));
            } else if let Some(host_tool) =
                tool_name.and_then(crate::model::HostToolKind::from_tool_name)
                && state.enabled_host_tools.contains(&host_tool)
            {
                state
                    .host_tool_calls
                    .lock()
                    .insert(request_id.to_owned(), rpc_id.clone().unwrap_or(json!(0)));
                let _ = events.send(DriverEvent::HostToolRequested(
                    crate::model::host_tool_request_from_arguments(
                        request_id.to_owned(),
                        call_id,
                        host_tool,
                        arguments,
                    ),
                ));
            } else if let Some(daemon_tool) =
                tool_name.and_then(crate::model::DaemonToolKind::from_tool_name)
                && state.enabled_daemon_tools.contains(&daemon_tool)
            {
                state
                    .host_tool_calls
                    .lock()
                    .insert(request_id.to_owned(), rpc_id.clone().unwrap_or(json!(0)));
                let _ = events.send(DriverEvent::DaemonToolRequested(
                    crate::model::daemon_tool_request_from_arguments(
                        request_id.to_owned(),
                        call_id,
                        daemon_tool,
                        arguments,
                    ),
                ));
            } else {
                let _ = commands.send(CommandMessage::Raw(mcp_control_response(
                    request_id,
                    json!({"jsonrpc": "2.0", "id": rpc_id, "error": {
                        "code": -32602,
                        "message": "Unknown or disabled tool.",
                    }}),
                )));
            }
        }
        Some(method) if rpc_id.is_some() => {
            let _ = commands.send(CommandMessage::Raw(mcp_control_response(
                request_id,
                json!({"jsonrpc": "2.0", "id": rpc_id, "error": {
                    "code": -32601,
                    "message": format!("{method} is not supported"),
                }}),
            )));
        }
        // Notifications, including a cancelled call: acknowledge the control
        // request. Stopping the turn already stops the subagent.
        _ => reply(json!({})),
    }
    true
}

/// The stream-json user message both prompts and steers are delivered as.
fn user_message_payload(text: &str, human: bool) -> Value {
    let source = super::title_language::appended_context(text)
        .and_then(|context| text.strip_suffix(context))
        .unwrap_or(text);
    let origin = if crate::model::parse_subagent_result(source).is_some() {
        "task-notification"
    } else if human {
        "human"
    } else {
        "unclassified"
    };
    json!({
        "type": "user",
        "uuid": Uuid::new_v4().to_string(),
        "origin": {"kind": origin},
        "message": {
            "role": "user",
            "content": [{"type": "text", "text": text}]
        },
        "parent_tool_use_id": null
    })
}

const TITLE_REQUEST_ID: &str = "raku-session-title";

/// Direct print-mode sessions no longer title themselves automatically. Ask
/// Claude's native generator to persist an AI title, without adding a turn or
/// choosing a model on its behalf. Older CLIs may reject this cosmetic request.
fn session_title_request(text: &str) -> Value {
    json!({
        "type": "control_request",
        "request_id": TITLE_REQUEST_ID,
        "request": {
            "subtype": "generate_session_title",
            "description": text,
            "persist": true
        }
    })
}

fn stop_task_request(request_id: u64, task_id: &str) -> Value {
    json!({
        "type": "control_request",
        "request_id": format!("raku-{request_id}"),
        "request": {"subtype": "stop_task", "task_id": task_id}
    })
}

pub struct ClaudeDriver {
    commands: Sender<CommandMessage>,
    pending_user_inputs: Arc<Mutex<HashMap<String, Value>>>,
    /// `ExitPlanMode` inputs awaiting the user's decision, by request id.
    pending_plans: Arc<Mutex<HashMap<String, Value>>>,
    /// `subagent` calls awaiting their result: control request id → the
    /// JSON-RPC id of the `tools/call` it carried.
    subagent_calls: Arc<Mutex<HashMap<String, Value>>>,
    /// Host tool calls awaiting their result: control request id → JSON-RPC id.
    host_tool_calls: Arc<Mutex<HashMap<String, Value>>>,
    permission: Arc<Mutex<ClaudePermissionState>>,
    reasoning_effort: Arc<Mutex<Option<String>>>,
    supports_flag_settings: Arc<AtomicBool>,
    pending_permissions: Arc<Mutex<HashMap<String, Value>>>,
    /// Numbers `get_context_usage` requests; the id carries the detail
    /// level back, so the reader needs no shared map.
    next_context_request: std::sync::atomic::AtomicU64,
}

const CONTEXT_REQUEST_PREFIX: &str = "raku-context-";

#[derive(Default)]
struct ClaudePermissionState {
    mode: RuntimeMode,
    plan_mode: bool,
}

fn update_permission_mode(wire_mode: &str, events: &DriverEventSender, state: &ClaudeStreamState) {
    let (mode, plan_mode) = match wire_mode {
        "plan" => (None, true),
        "default" | "manual" => (Some(RuntimeMode::Ask), false),
        "acceptEdits" => (Some(RuntimeMode::AutoAcceptEdits), false),
        "auto" => (Some(RuntimeMode::Auto), false),
        "bypassPermissions" => (Some(RuntimeMode::FullAccess), false),
        _ => return,
    };
    let mut permission = state.permission.lock();
    if permission.plan_mode == plan_mode && mode.is_none_or(|mode| mode == permission.mode) {
        return;
    }
    if let Some(mode) = mode {
        permission.mode = mode;
    }
    permission.plan_mode = plan_mode;
    let _ = events.send(DriverEvent::PermissionModeUpdated { mode, plan_mode });
}

fn publish_commands(value: &Value, events: &DriverEventSender, state: &mut ClaudeStreamState) {
    state.commands = crate::slash_command_catalog::parse_claude_commands(value)
        .into_iter()
        .map(|command| crate::model::ReportedCommand {
            name: command.name,
            description: command.description,
            scope: Some(command.scope),
            argument_hint: command.argument_hint,
        })
        .collect();
    let _ = events.send(DriverEvent::AvailableCommands(state.commands.clone()));
}

fn context_usage_request(id: u64, detail: ContextDetail) -> Value {
    let level = match detail {
        ContextDetail::Full => "full",
        ContextDetail::Summary => "summary",
    };
    json!({
        "type": "control_request",
        "request_id": format!("{CONTEXT_REQUEST_PREFIX}{level}-{id}"),
        "request": { "subtype": "get_context_usage", "detail": level },
    })
}

/// The detail level a `get_context_usage` response answers, or `None` for a
/// response to some other request.
fn context_request_detail(request_id: &str) -> Option<ContextDetail> {
    let rest = request_id.strip_prefix(CONTEXT_REQUEST_PREFIX)?;
    if rest.starts_with("full-") {
        Some(ContextDetail::Full)
    } else if rest.starts_with("summary-") {
        Some(ContextDetail::Summary)
    } else {
        None
    }
}

const TODO_TOOLS_ENV: &str = "CLAUDE_CODE_ENABLE_TODO_TOOLS";
const TASK_CREATE_TOOL: &str = "TaskCreate";
const TASK_UPDATE_TOOL: &str = "TaskUpdate";

/// Enabling the task tools only makes them available: the CLI defers them
/// behind `ToolSearch` and nothing in its own prompt asks for them, so a
/// multi-step run (a release, say) never fills the pinned task list. A
/// softer "keep a list for multi-step work" was loaded and then ignored in
/// favor of the first Bash call; making the list the turn's first action is
/// what reliably produced it (CLI 2.1.316, Opus 5.5).
const TASK_LIST_INSTRUCTIONS: &str = concat!(
    "# Task list (Raku)\n",
    "The user follows your progress on a task list Raku pins above the composer, not by reading ",
    "your messages, so keeping it is part of doing the task. It is built only from TaskCreate and ",
    "TaskUpdate. For every request that involves editing files or running more than one command, ",
    "your VERY FIRST action of the turn, before any Read, Bash, search, or other tool, MUST be to ",
    "create the whole plan: if TaskCreate is listed as deferred, call ToolSearch with query ",
    "\"select:TaskCreate,TaskUpdate\" first, then call TaskCreate once per step (short imperative ",
    "phrases, at most ~7 words). If you must look around first, make \"Look at how X is set up\" ",
    "step one and revise the list once you know. Mark a task in_progress (TaskUpdate) when you ",
    "start it and completed as soon as it is done, keeping exactly one in_progress while you work ",
    "and none when everything is done. When the plan changes, update the tasks so the list never ",
    "shows an abandoned plan. Only a single-command answer, a quick question, or pure conversation ",
    "goes without a list."
);

/// Claude persists tasks for the whole session. The pinned list includes only
/// tasks created or explicitly resumed in the current prompted turn; finishing
/// an older task must not bring its old plan back into view.
#[derive(Debug, Default)]
struct ClaudeTaskList {
    /// Task id → step, in creation order.
    tasks: Vec<(String, PlanStep)>,
    /// Task tool inputs awaiting their result, by tool-use id.
    pending: HashMap<String, Value>,
    current: HashSet<String>,
    /// The writer advances this before sending a fresh prompt. Steering and
    /// background wakes keep the same plan because they continue its turn.
    turn_generation: Arc<AtomicU64>,
    observed_turn_generation: u64,
}

impl ClaudeTaskList {
    fn sync_turn(&mut self) {
        let generation = self.turn_generation.load(Ordering::Relaxed);
        if generation != self.observed_turn_generation {
            self.begin_turn();
            self.observed_turn_generation = generation;
        }
    }

    fn begin_turn(&mut self) {
        self.current.clear();
        self.pending.clear();
    }

    fn is_task_tool(name: &str) -> bool {
        name == TASK_CREATE_TOOL || name == TASK_UPDATE_TOOL
    }

    /// The task a call is about, as its row title: the subject it carries,
    /// or the one its `taskId` already has.
    fn subject(&self, input: Option<&Value>) -> Option<String> {
        let input = input?;
        let text = |key: &str| {
            input
                .get(key)
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|text| !text.is_empty())
        };
        text("subject").map(str::to_owned).or_else(|| {
            let id = text("taskId")?;
            self.tasks
                .iter()
                .find(|(task, _)| task == id)
                .map(|(_, step)| step.text.clone())
        })
    }

    /// Folds one settled task call into the list and returns the list as it
    /// now stands. `None` when the call changed nothing Raku can show.
    fn settle(
        &mut self,
        tool_use_id: &str,
        failed: bool,
        result: Option<&Value>,
        session_id: &str,
    ) -> Option<Vec<PlanStep>> {
        let input = self.pending.remove(tool_use_id)?;
        if failed || result.and_then(|result| result.get("success")) == Some(&Value::Bool(false)) {
            return None;
        }
        let text = |value: Option<&Value>| {
            value
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|text| !text.is_empty())
                .map(str::to_owned)
        };
        let status = input.get("status").and_then(Value::as_str);
        if let Some(id) = text(input.get("taskId")) {
            let index = if let Some(index) = self.tasks.iter().position(|(task, _)| *task == id) {
                index
            } else {
                if matches!(status, Some("completed" | "deleted")) {
                    return None;
                }
                // A list begun before this process started (a resumed
                // session): Claude's own store already holds this update.
                self.tasks = claude_tasks_on_disk(session_id)?;
                self.tasks.iter().position(|(task, _)| *task == id)?
            };
            if status == Some("deleted") {
                self.tasks.remove(index);
                self.current.remove(&id);
            } else {
                let step = &mut self.tasks[index].1;
                if status.is_some() {
                    step.status = PlanStepStatus::from_wire(status);
                }
                if let Some(subject) = text(input.get("subject")) {
                    step.text = subject;
                }
                if matches!(status, Some("pending" | "in_progress")) {
                    self.current.insert(id);
                }
            }
        } else {
            let task = result.and_then(|result| result.get("task"));
            let id = text(task.and_then(|task| task.get("id")))?;
            let subject = text(task.and_then(|task| task.get("subject")))
                .or_else(|| text(input.get("subject")))?;
            if !self.tasks.iter().any(|(task, _)| *task == id) {
                self.tasks.push((
                    id.clone(),
                    PlanStep {
                        text: subject,
                        status: PlanStepStatus::Pending,
                    },
                ));
            }
            self.current.insert(id);
        }
        self.steps()
    }

    fn steps(&self) -> Option<Vec<PlanStep>> {
        let steps = self
            .tasks
            .iter()
            .filter(|(id, _)| self.current.contains(id))
            .map(|(_, step)| step.clone())
            .collect::<Vec<_>>();
        (!steps.is_empty()).then_some(steps)
    }
}

/// The session's task list as Claude persists it: one `<id>.json` per task
/// under `<config>/tasks/<session>/`. Runs on the reader thread, and only
/// when the stream names a task this process never saw created.
fn claude_tasks_on_disk(session_id: &str) -> Option<Vec<(String, PlanStep)>> {
    let config = std::env::var_os("CLAUDE_CONFIG_DIR")
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .or_else(|| dirs::home_dir().map(|home| home.join(".claude")))?;
    claude_tasks_in(&config.join("tasks"), session_id)
}

fn claude_tasks_in(root: &Path, session_id: &str) -> Option<Vec<(String, PlanStep)>> {
    Uuid::parse_str(session_id).ok()?;
    let mut tasks = std::fs::read_dir(root.join(session_id))
        .ok()?
        .filter_map(Result::ok)
        .filter(|entry| entry.path().extension().is_some_and(|ext| ext == "json"))
        .filter_map(|entry| {
            let task: Value = serde_json::from_slice(&std::fs::read(entry.path()).ok()?).ok()?;
            let field = |key: &str| task.get(key).and_then(Value::as_str).map(str::trim);
            let status = field("status");
            let (id, subject) = (field("id")?, field("subject")?);
            (status != Some("deleted") && !subject.is_empty()).then(|| {
                (
                    id.to_owned(),
                    PlanStep {
                        text: subject.to_owned(),
                        status: PlanStepStatus::from_wire(status),
                    },
                )
            })
        })
        .collect::<Vec<_>>();
    // Ids are decimal counters; creation order is numeric order.
    tasks.sort_by_key(|(id, _)| id.parse::<u64>().unwrap_or(u64::MAX));
    (!tasks.is_empty()).then_some(tasks)
}

/// Claude's native plan-approval tool. In plan mode the agent calls it with
/// the finished plan, and the permission request it raises is the approval.
const EXIT_PLAN_MODE_TOOL: &str = "ExitPlanMode";

/// The permission mode Claude runs under right now: `plan` while planning,
/// otherwise the session's access posture.
fn effective_permission_mode(mode: RuntimeMode, plan_mode: bool) -> &'static str {
    if plan_mode {
        "plan"
    } else {
        permission_mode(mode)
    }
}

fn set_permission_mode_request(request_id: u64, mode: &str) -> Value {
    json!({
        "type": "control_request",
        "request_id": format!("raku-{request_id}"),
        "request": {"subtype": "set_permission_mode", "mode": mode}
    })
}

/// The answer to a pending `ExitPlanMode` request. Approval switches the
/// session out of plan mode in the same response, so implementation starts
/// under the chosen access posture without another round trip; revising
/// returns the feedback to the agent, which stays in plan mode and replans.
/// Both shapes verified against the real CLI (2.1.316).
fn plan_decision_response(
    request_id: &str,
    input: Value,
    decision: &PlanDecision,
    mode: RuntimeMode,
) -> Value {
    let response = match decision {
        PlanDecision::Approve => json!({
            "behavior": "allow",
            "updatedInput": input,
            "updatedPermissions": [{
                "type": "setMode",
                "mode": permission_mode(mode),
                "destination": "session"
            }]
        }),
        PlanDecision::Revise { feedback } => json!({
            "behavior": "deny",
            "message": feedback
        }),
    };
    json!({
        "type": "control_response",
        "response": {
            "subtype": "success",
            "request_id": request_id,
            "response": response
        }
    })
}

/// Who answers Claude's permission requests.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum PermissionPolicy {
    Ask,
    AutoApprove,
}

fn permission_policy(mode: RuntimeMode) -> PermissionPolicy {
    match mode {
        RuntimeMode::FullAccess => PermissionPolicy::AutoApprove,
        // Claude already accepts the operations covered by these modes. An
        // escalated can_use_tool is specifically asking for a human decision.
        RuntimeMode::Ask | RuntimeMode::AutoAcceptEdits | RuntimeMode::Auto => {
            PermissionPolicy::Ask
        }
    }
}

/// The permission posture Claude is launched with.
fn permission_mode(mode: RuntimeMode) -> &'static str {
    match mode {
        // Newer Claude Code advertises this mode as `manual` but still accepts
        // `default` as a hidden alias (verified on 2.1.316). Keep `default`:
        // older CLIs predate the rename and would reject `manual`.
        RuntimeMode::Ask => "default",
        RuntimeMode::AutoAcceptEdits => "acceptEdits",
        RuntimeMode::Auto => "auto",
        RuntimeMode::FullAccess => "bypassPermissions",
    }
}

/// The model id to hand the CLI for a session's context-window choice.
///
/// Claude Code serves 200K by default and reaches its 1M window through a
/// `[1m]` suffix on the model id rather than a flag, so the window travels with
/// `--model` and with mid-session `set_model` requests.
fn wire_model(model: Option<&str>, context_window: Option<&str>) -> Option<String> {
    let model = model?;
    if context_window == Some("1m") && !model.ends_with("[1m]") {
        Some(format!("{model}[1m]"))
    } else {
        Some(model.to_owned())
    }
}

/// Older Claude versions generate titles automatically but only expose them
/// in the native transcript. Keep polling for those versions alongside the
/// explicit native request used by newer print-mode sessions. The turn-end
/// pass still owns later retitles and the rewind cursor.
fn start_claude_title_refresh(
    title_refresh: &super::title_refresh::NativeTitleRefresh,
    session_id: &str,
    events: &DriverEventSender,
) {
    let session_id = session_id.to_owned();
    title_refresh.start(
        "raku-claude-title",
        vec![Duration::from_secs(5), Duration::from_secs(10)],
        events.clone(),
        move || crate::claude_session::session_metadata(&session_id).map(|native| native.title),
    );
}

/// Built-in Claude tools a read-only side chat may use: project reads and
/// web lookups. None of them write, and they are pre-approved so `dontAsk`
/// does not deny them.
const READ_ONLY_TOOLS: &str = "Read,Grep,Glob,WebSearch,WebFetch";

/// The exact `--append-system-prompt` text a launch passes: a read-only side
/// chat gets the bare instructions, a full session also the task-list rules.
fn claude_appended_instructions(read_only: bool, instructions: &str) -> String {
    if read_only {
        instructions.to_owned()
    } else {
        format!("{instructions}\n\n{TASK_LIST_INSTRUCTIONS}")
    }
}

fn configure_read_only_command(
    command: &mut Command,
    instructions: &str,
    host_tools: &[crate::model::HostToolKind],
    daemon_tools: &[crate::model::DaemonToolKind],
) {
    let extra = host_tools
        .iter()
        .map(|tool| tool.claude_allowed_tool_name())
        .chain(daemon_tools.iter().map(|tool| tool.claude_allowed_tool_name()))
        .collect::<Vec<_>>();
    let allowed = if extra.is_empty() {
        READ_ONLY_TOOLS.to_owned()
    } else {
        format!("{READ_ONLY_TOOLS},{}", extra.join(","))
    };
    command.args([
        "-p",
        "--input-format",
        "stream-json",
        "--output-format",
        "stream-json",
        "--verbose",
        "--include-partial-messages",
        "--thinking-display",
        "summarized",
        "--replay-user-messages",
        // Only the read tools exist, they are pre-approved, and anything else
        // that would prompt is denied instead of reaching the user.
        "--tools",
        READ_ONLY_TOOLS,
        "--allowedTools",
        &allowed,
        "--permission-mode",
        "dontAsk",
        // No external MCP servers and no skills or slash commands: either could act.
        "--strict-mcp-config",
        "--disable-slash-commands",
        "--append-system-prompt",
        instructions,
    ]);
    if !extra.is_empty() {
        command.arg("--mcp-config").arg(raku_mcp_config());
    }
}

fn configure_stream_command(
    command: &mut Command,
    mode: RuntimeMode,
    plan_mode: bool,
    instructions: &str,
) {
    // Raku supplies the native waiting notification for the same request.
    command.env("CLAUDE_CODE_DISABLE_PERMISSION_PROMPT_NOTIFY_HOOKS", "1");
    command.args([
        "-p",
        "--input-format",
        "stream-json",
        "--output-format",
        "stream-json",
        "--verbose",
        "--include-partial-messages",
        // Newer Claude models omit readable thinking text unless the caller
        // explicitly asks for a summary. Raw reasoning remains provider-private.
        "--thinking-display",
        "summarized",
        // Echoes each user message back, which is how a queued prompt is
        // distinguished from one the agent has started on.
        "--replay-user-messages",
        // Undocumented, and the whole reason Supervised can mean supervised:
        // without it the CLI decides permissions itself and only reports
        // denials after the fact.
        "--permission-prompt-tool",
        "stdio",
        "--permission-mode",
        effective_permission_mode(mode, plan_mode),
    ]);
    command.args([
        "--append-system-prompt".to_owned(),
        claude_appended_instructions(false, instructions),
    ]);
    // Print mode leaves the task-list tools out for current models unless
    // asked (verified on the CLI, 2.1.316); they feed the pinned task list.
    // A value the user exported themselves wins.
    if !command
        .get_envs()
        .any(|(key, _)| key == std::ffi::OsStr::new(TODO_TOOLS_ENV))
    {
        command.env(TODO_TOOLS_ENV, "1");
    }
    if mode == RuntimeMode::FullAccess {
        // The forcing flag overrides `--permission-mode plan` at launch;
        // the permissive one only makes bypass available, which approving a
        // plan then switches to. Both verified on the CLI (2.1.316).
        command.arg(if plan_mode {
            "--allow-dangerously-skip-permissions"
        } else {
            "--dangerously-skip-permissions"
        });
    }
}

impl ClaudeDriver {
    pub fn start(options: DriverStartOptions, events: DriverEventSender) -> anyhow::Result<Self> {
        let DriverStartOptions {
            binary,
            cwd,
            mode,
            plan_mode,
            model,
            reasoning_effort,
            service_tier: _,
            context_window,
            agent_preset: _,
            provider_cursor,
            read_only,
            subagent,
            host_tools,
            daemon_tools,
            custom_instructions,
            composer_predictions_enabled,
        } = options;
        let enabled_host_tools: Vec<crate::model::HostToolKind> = host_tools
            .enabled_tools
            .iter()
            .copied()
            .filter(|tool| !read_only || tool.is_read_only())
            .collect();
        let enabled_daemon_tools: Vec<crate::model::DaemonToolKind> = daemon_tools
            .into_iter()
            .filter(|tool| !read_only || tool.is_read_only())
            .collect();
        let instructions = super::system_instructions(
            read_only,
            &subagent,
            &crate::model::HostToolLaunch {
                enabled_tools: enabled_host_tools.clone(),
            },
            custom_instructions.as_deref(),
        );
        // A subagent cannot delegate further, and a read-only launch has no
        // tools beyond reading.
        let delegates = !read_only && subagent.may_delegate() && !subagent.agents.is_empty();
        let has_raku_mcp =
            delegates || !enabled_host_tools.is_empty() || !enabled_daemon_tools.is_empty();
        let human_prompts = !subagent.child;
        let (resume_session_id, resume_at) = match provider_cursor {
            Some(ProviderResumeCursor::Claude {
                session_id,
                resume_at,
            }) => ((!session_id.is_empty()).then_some(session_id), resume_at),
            Some(cursor) => {
                return Err(anyhow!(
                    "cannot resume Claude Code from a {} cursor",
                    cursor.provider().display_name()
                ));
            }
            None => (None, None),
        };
        // Claude accepts a caller-chosen session id, so the cursor exists before
        // the first turn does and a rewind has something to point at.
        let session_id = resume_session_id
            .clone()
            .unwrap_or_else(|| Uuid::new_v4().to_string());
        let request_title = resume_session_id.is_none() && !subagent.child;
        let track_title = !subagent.child;

        let mut command = crate::command_env::command(&binary);
        command.current_dir(&cwd);
        if read_only {
            configure_read_only_command(
                &mut command,
                &instructions,
                &enabled_host_tools,
                &enabled_daemon_tools,
            );
        } else {
            configure_stream_command(&mut command, mode, plan_mode, &instructions);
        }
        let cli_features = crate::claude_cli::features(&binary);
        if cli_features.forward_subagent_text {
            command.arg("--forward-subagent-text");
        }
        // Launch gating: interactive root sessions only, never read-only side
        // chats, subagents, or group members. Claude 2.1.341+ requires
        // `CLAUDE_CODE_ENABLE_PROMPT_SUGGESTION=true` alongside
        // `--prompt-suggestions` (and `initialize.promptSuggestions`) in
        // stream-json print mode.
        let enable_prompt_suggestions = composer_predictions_enabled
            && !read_only
            && !subagent.child
            && !subagent.group_member
            && cli_features.prompt_suggestions;
        if enable_prompt_suggestions {
            command.arg("--prompt-suggestions");
            command.env(PROMPT_SUGGESTION_ENV, "true");
        }
        let launch_model = wire_model(model.as_deref(), context_window.as_deref());
        if let Some(model) = launch_model.as_deref() {
            command.args(["--model", model]);
        }
        if let Some(effort) = reasoning_effort.as_deref() {
            command.args(["--effort", effort]);
        }
        if resume_session_id.is_some() {
            command.args(["--resume", &session_id]);
        } else {
            command.args(["--session-id", &session_id]);
        }
        if !read_only && has_raku_mcp {
            let allowed =
                claude_raku_allowed_tools(delegates, &enabled_host_tools, &enabled_daemon_tools);
            command
                .arg("--mcp-config")
                .arg(raku_mcp_config())
                .arg("--allowedTools")
                .arg(allowed.join(","));
        }

        let mut raku_tool_names = Vec::new();
        if delegates {
            raku_tool_names.push(crate::model::SUBAGENT_TOOL.to_owned());
        }
        for tool in &enabled_host_tools {
            raku_tool_names.push(tool.tool_name().to_owned());
        }
        for tool in &enabled_daemon_tools {
            raku_tool_names.push(tool.tool_name().to_owned());
        }
        let manifest = super::context_inspection::launch_manifest(
            &command,
            &claude_appended_instructions(read_only, &instructions),
            raku_tool_names,
            Vec::new(),
        );
        let command = command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut child = crate::command_env::spawn(command)
            .context("failed to start `claude` in streaming-input mode")?;
        let _ = events.send(DriverEvent::LaunchManifest(Box::new(manifest)));
        let stdin = child
            .stdin
            .take()
            .ok_or_else(|| anyhow!("Claude stdin unavailable"))?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| anyhow!("Claude stdout unavailable"))?;
        let stderr = child
            .stderr
            .take()
            .ok_or_else(|| anyhow!("Claude stderr unavailable"))?;

        // The cursor is known up front, so a rewind can address this session
        // before it has produced anything.
        let _ = events.send(DriverEvent::Connected {
            provider_cursor: Some(ProviderResumeCursor::Claude {
                session_id: session_id.clone(),
                resume_at,
            }),
        });

        let (commands, command_rx) = unbounded();
        let permission = Arc::new(Mutex::new(ClaudePermissionState { mode, plan_mode }));
        let turn_active = Arc::new(Mutex::new(false));
        let task_list_turn = Arc::new(AtomicU64::new(0));
        let reader_task_list_turn = task_list_turn.clone();
        let pending_task_stops = Arc::new(Mutex::new(HashMap::<String, BackgroundWorkKey>::new()));
        let pending_user_inputs = Arc::new(Mutex::new(HashMap::<String, Value>::new()));
        let pending_plans = Arc::new(Mutex::new(HashMap::<String, Value>::new()));
        let subagent_calls = Arc::new(Mutex::new(HashMap::<String, Value>::new()));
        let host_tool_calls = Arc::new(Mutex::new(HashMap::<String, Value>::new()));
        let pending_permissions = Arc::new(Mutex::new(HashMap::new()));
        let supports_flag_settings = Arc::new(AtomicBool::new(false));
        let reported_result_error = Arc::new(AtomicBool::new(false));
        let shared_reasoning_effort = Arc::new(Mutex::new(reasoning_effort.clone()));
        let applied_effort = Arc::new(Mutex::new(reasoning_effort));
        let pending_effort_requests = Arc::new(Mutex::new(HashMap::<
            String,
            (Option<String>, Option<String>),
        >::new()));
        let prompt_prediction = Arc::new(Mutex::new(ClaudePromptPredictionState::default()));
        // Both requests are queued ahead of every prompt. The empty settings
        // overlay probes the actual control handler without changing settings;
        // an older CLI's error leaves live effort updates disabled.
        let _ = commands.send(CommandMessage::Raw(initialize_request(
            has_raku_mcp,
            enable_prompt_suggestions,
        )));
        let _ = commands.send(CommandMessage::Raw(flag_settings_request(
            FLAG_SETTINGS_PROBE_ID,
            json!({}),
        )));

        let manual_compaction = Arc::new(Mutex::new(None::<ContextCompaction>));
        let reader_compaction = manual_compaction.clone();
        let writer_compaction = manual_compaction;
        let compaction_cancelled = Arc::new(AtomicBool::new(false));
        let reader_compaction_cancelled = compaction_cancelled.clone();
        let reader_events = events.clone();
        let reader_commands = commands.clone();
        let reader_turn = turn_active.clone();
        let reader_session = session_id.clone();
        let reader_pending_task_stops = pending_task_stops.clone();
        let reader_pending_user_inputs = pending_user_inputs.clone();
        let reader_pending_plans = pending_plans.clone();
        let reader_subagent_calls = subagent_calls.clone();
        let reader_host_tool_calls = host_tool_calls.clone();
        let reader_pending_permissions = pending_permissions.clone();
        let reader_flag_settings = supports_flag_settings.clone();
        let reader_permission = permission.clone();
        let reader_result_error = reported_result_error.clone();
        let reader_reasoning_effort = shared_reasoning_effort.clone();
        let reader_applied_effort = applied_effort.clone();
        let reader_pending_effort_requests = pending_effort_requests.clone();
        let reader_prompt_prediction = prompt_prediction.clone();
        let writer_prompt_prediction = prompt_prediction;
        let reader_subagent_agents = if delegates {
            subagent.agents.clone()
        } else {
            Vec::new()
        };
        let reader_host_tools = enabled_host_tools;
        let reader_daemon_tools = enabled_daemon_tools;
        let reader_thread = thread::Builder::new()
            .name("raku-claude-reader".into())
            .spawn(move || {
                let mut state = ClaudeStreamState {
                    pending_task_stops: reader_pending_task_stops,
                    pending_user_inputs: reader_pending_user_inputs,
                    pending_plans: reader_pending_plans,
                    subagent_agents: reader_subagent_agents,
                    subagent_calls: reader_subagent_calls,
                    enabled_host_tools: reader_host_tools,
                    enabled_daemon_tools: reader_daemon_tools,
                    host_tool_calls: reader_host_tool_calls,
                    pending_permissions: reader_pending_permissions,
                    supports_flag_settings: reader_flag_settings,
                    permission: reader_permission,
                    reported_result_error: reader_result_error,
                    reasoning_effort: reader_reasoning_effort,
                    applied_effort: reader_applied_effort,
                    pending_effort_requests: reader_pending_effort_requests,
                    prompt_prediction: reader_prompt_prediction,
                    manual_compaction: reader_compaction,
                    compaction_cancelled: reader_compaction_cancelled,
                    task_list: ClaudeTaskList {
                        turn_generation: reader_task_list_turn,
                        ..ClaudeTaskList::default()
                    },
                    ..ClaudeStreamState::default()
                };
                for line in BufReader::new(stdout).lines().map_while(Result::ok) {
                    if line.trim().is_empty() {
                        continue;
                    }
                    let Ok(value) = serde_json::from_str::<Value>(&line) else {
                        continue;
                    };
                    let policy = permission_policy(state.permission.lock().mode);
                    handle_message(
                        &value,
                        &reader_session,
                        &reader_events,
                        &reader_commands,
                        &reader_turn,
                        policy,
                        &mut state,
                    );
                }
            })?;

        let writer_events = events.clone();
        let writer_turn = turn_active;
        let writer_pending_task_stops = pending_task_stops;
        let writer_title_refresh = super::title_refresh::NativeTitleRefresh::default();
        let title_session_id = session_id;
        let writer_applied_effort = applied_effort;
        let writer_pending_effort_requests = pending_effort_requests;
        let writer_permission = permission.clone();
        let writer_result_error = reported_result_error.clone();
        let writer_pending_user_inputs = pending_user_inputs.clone();
        thread::Builder::new()
            .name("raku-claude-writer".into())
            .spawn(move || {
                let mut stdin = stdin;
                let mut next_request_id = 0_u64;
                let mut current_model = launch_model;
                let mut title_pending = request_title;
                while let Ok(message) = command_rx.recv() {
                    let written = match message {
                        CommandMessage::Compact(request) => {
                            {
                                let mut pred = writer_prompt_prediction.lock();
                                pred.armed_completion_token = None;
                                pred.user_initiated_turn = false;
                            }
                            compaction_cancelled.store(false, Ordering::Release);
                            let item = ContextCompaction::new(request.id, Some(CompactionTrigger::Manual), unix_time_millis());
                            *writer_compaction.lock() = Some(item.clone());
                            let _ = writer_events.send(DriverEvent::CompactionUpdated(item));
                            let text = request.instructions.map_or_else(|| "/compact".to_owned(), |focus| format!("/compact {focus}"));
                            write_line(&mut stdin, &user_message_payload(&text, true))
                        }

                        CommandMessage::Prompt(text) => {
                            writer_result_error.store(false, Ordering::Release);
                            task_list_turn.fetch_add(1, Ordering::Relaxed);
                            compaction_cancelled.store(false, Ordering::Release);
                            {
                                let mut pred = writer_prompt_prediction.lock();
                                pred.armed_completion_token = None;
                                pred.user_initiated_turn = true;
                                pred.last_user_prompt = Some(text.clone());
                            }
                            *writer_turn.lock() = true;
                            if track_title {
                                start_claude_title_refresh(
                                    &writer_title_refresh,
                                    &title_session_id,
                                    &writer_events,
                                );
                            }
                            let _ = writer_events.send(DriverEvent::TurnStarted);
                            let written = write_line(&mut stdin, &user_message_payload(&text, human_prompts));
                            if written.is_ok()
                                && title_pending
                                && super::title_language::is_ordinary_prompt(&text)
                            {
                                title_pending = false;
                                // A native control request runs alongside the
                                // turn. Never wait for its response here, and
                                // never fail the user's turn over naming.
                                // A side chat names its question, not the
                                // conversation context its first prompt carries.
                                let _ = write_line(
                                    &mut stdin,
                                    &session_title_request(crate::model::side_chat_question(&text)),
                                );
                            }
                            written
                        }
                        CommandMessage::Steer(text) => {
                            // Disarm any pending prompt suggestion before the
                            // steer joins the turn.
                            writer_prompt_prediction.lock().armed_completion_token = None;
                            // A mid-turn user message is held by the CLI and
                            // folded into the running turn at the next model
                            // call — one `result` settles everything, and the
                            // isReplay echo marks the moment it is absorbed.
                            // Verified against the real CLI (2.1.223). Unlike
                            // Amp, no marker is needed: folding is the default.
                            if !*writer_turn.lock() {
                                let _ = writer_events.send(DriverEvent::SteerRejected {
                                    message: text,
                                    reason: tr!(
                                        "errors.provider_no_active_turn",
                                        provider = "Claude"
                                    ),
                                });
                                continue;
                            }
                            // No TurnStarted and no turn re-arm: the turn the
                            // message joins is already running.
                            let written = write_line(&mut stdin, &user_message_payload(&text, human_prompts));
                            match &written {
                                Ok(()) => {
                                    let _ = writer_events
                                        .send(DriverEvent::SteerAccepted { message: text });
                                }
                                Err(error) => {
                                    let _ = writer_events.send(DriverEvent::SteerRejected {
                                        message: text,
                                        reason: tr!(
                                            "errors.provider_transport_write",
                                            provider = "Claude",
                                            error = error
                                        ),
                                    });
                                }
                            }
                            // A failed write still falls through to the shared
                            // transport-failure path: the running turn cannot
                            // settle once stdin is gone.
                            written
                        }
                        CommandMessage::Cancel => {
                            compaction_cancelled.store(true, Ordering::Release);
                            {
                                let mut pred = writer_prompt_prediction.lock();
                                pred.armed_completion_token = None;
                                pred.user_initiated_turn = false;
                            }
                            if let Some(item) = writer_compaction.lock().as_mut() {
                                item.finish(CompactionStatus::Interrupted, unix_time_millis());
                                let _ = writer_events.send(DriverEvent::CompactionUpdated(item.clone()));
                            }
                            next_request_id += 1;
                            write_line(
                                &mut stdin,
                                &json!({
                                    "type": "control_request",
                                    "request_id": format!("raku-{next_request_id}"),
                                    "request": {"subtype": "interrupt"}
                                }),
                            )
                        }
                        CommandMessage::Respond {
                            request_id,
                            option_id,
                        } => {
                            let decision = if option_id == "deny" {
                                json!({
                                    "behavior": "deny",
                                    "message": "The user denied this tool call."
                                })
                            } else {
                                json!({"behavior": "allow"})
                            };
                            write_line(
                                &mut stdin,
                                &json!({
                                    "type": "control_response",
                                    "response": {
                                        "subtype": "success",
                                        "request_id": request_id,
                                        "response": decision
                                    }
                                }),
                            )
                        }
                        CommandMessage::RespondUserInput {
                            request_id,
                            input,
                            answers,
                        } => {
                            let mut answer_values = serde_json::Map::new();
                            for answer in answers {
                                let multi_select = input
                                    .get("questions")
                                    .and_then(Value::as_array)
                                    .into_iter()
                                    .flatten()
                                    .find(|question| {
                                        question.get("question").and_then(Value::as_str)
                                            == Some(answer.question_id.as_str())
                                    })
                                    .and_then(|question| question.get("multiSelect"))
                                    .and_then(Value::as_bool)
                                    .unwrap_or(false);
                                let value = if multi_select {
                                    json!(answer.answers)
                                } else {
                                    Value::String(
                                        answer.answers.into_iter().next().unwrap_or_default(),
                                    )
                                };
                                answer_values.insert(answer.question_id, value);
                            }
                            write_line(
                                &mut stdin,
                                &json!({
                                    "type": "control_response",
                                    "response": {
                                        "subtype": "success",
                                        "request_id": request_id,
                                        "response": {
                                            "behavior": "allow",
                                            "updatedInput": {
                                                "questions": input.get("questions").cloned().unwrap_or(Value::Array(Vec::new())),
                                                "answers": answer_values
                                            }
                                        }
                                    }
                                }),
                            )
                        }
                        CommandMessage::RespondElicitation { request_id, request, answers } => {
                            let response = elicitation_response(&request, &answers);
                            if !answers.is_empty() && response.get("action").and_then(Value::as_str) == Some("cancel")
                                && retry_elicitation(&request_id, &request, &answers, &writer_events, &writer_pending_user_inputs)
                            {
                                continue;
                            }
                            write_line(&mut stdin, &json!({
                                "type": "control_response",
                                "response": {"subtype": "success", "request_id": request_id, "response": response}
                            }))
                        }
                        CommandMessage::RespondPlan {
                            request_id,
                            input,
                            decision,
                        } => {
                            if decision == PlanDecision::Approve {
                                // The response itself leaves plan mode.
                                writer_permission.lock().plan_mode = false;
                            }
                            write_line(
                                &mut stdin,
                                &plan_decision_response(&request_id, input, &decision, writer_permission.lock().mode),
                            )
                        }
                        CommandMessage::Options(options) => {
                            let mut requests = Vec::new();
                            // Plan mode is a session permission mode with its
                            // own setter, so toggling it keeps the process —
                            // verified on the CLI (2.1.316), including from
                            // and back to `bypassPermissions`.
                            let mut permission = writer_permission.lock();
                            if options.plan_mode != permission.plan_mode {
                                permission.plan_mode = options.plan_mode;
                                next_request_id += 1;
                                requests.push(set_permission_mode_request(
                                    next_request_id,
                                    effective_permission_mode(permission.mode, permission.plan_mode),
                                ));
                            }
                            drop(permission);
                            // The window rides on the model id, so switching it
                            // is the same `set_model` round trip as switching
                            // models — verified accepted by the CLI (2.1.228).
                            let next_model = wire_model(
                                options.model.as_deref(),
                                options.context_window.as_deref(),
                            );
                            if next_model != current_model {
                                current_model = next_model;
                                next_request_id += 1;
                                requests.push(json!({
                                    "type": "control_request",
                                    "request_id": format!("raku-{next_request_id}"),
                                    "request": {"subtype": "set_model", "model": current_model}
                                }));
                            }
                            let mut applied = writer_applied_effort.lock();
                            if options.reasoning_effort != *applied {
                                let previous = applied.clone();
                                let requested = options.reasoning_effort.clone();
                                *applied = requested.clone();
                                drop(applied);
                                next_request_id += 1;
                                let request_id = format!("{EFFORT_REQUEST_PREFIX}{next_request_id}");
                                writer_pending_effort_requests
                                    .lock()
                                    .insert(request_id.clone(), (previous, requested.clone()));
                                requests.push(flag_settings_request(
                                    &request_id,
                                    effort_settings(requested.as_deref()),
                                ));
                            } else {
                                drop(applied);
                            }
                            if requests.is_empty() {
                                continue;
                            }
                            requests
                                .iter()
                                .try_for_each(|request| write_line(&mut stdin, request))
                        }
                        CommandMessage::StopBackgroundWork { key, control_id } => {
                            next_request_id += 1;
                            let request_id = format!("raku-{next_request_id}");
                            writer_pending_task_stops
                                .lock()
                                .insert(request_id, key.clone());
                            write_line(&mut stdin, &stop_task_request(next_request_id, &control_id))
                        }
                        CommandMessage::Raw(value) => write_line(&mut stdin, &value),
                        CommandMessage::Shutdown => break,
                    };
                    if let Err(error) = written {
                        let _ = writer_events.send(DriverEvent::Error(tr!(
                            "errors.provider_transport_write",
                            provider = "Claude",
                            error = error
                        )));
                        // Nothing will settle a turn whose prompt never landed.
                        if std::mem::take(&mut *writer_turn.lock()) {
                            let mut pred = writer_prompt_prediction.lock();
                            pred.armed_completion_token = None;
                            pred.user_initiated_turn = false;
                            drop(pred);
                            let _ = writer_events.send(DriverEvent::TurnFinished {
                                success: false,
                                summary: Some(tr!(
                                    "errors.provider_receive_prompt",
                                    provider = "Claude"
                                )),
                                completion_token: None,
                            });
                        }
                        break;
                    }
                }
            })?;

        let last_visible_stderr = Arc::new(Mutex::new(None::<String>));
        let stderr_last_error = last_visible_stderr.clone();
        let stderr_events = events.clone();
        let stderr_thread = thread::Builder::new()
            .name("raku-claude-stderr".into())
            .spawn(move || {
                let lines = BufReader::new(stderr)
                    .lines()
                    .map_while(Result::ok)
                    .filter(|line| !line.trim().is_empty())
                    .collect::<Vec<_>>();
                if let Some(message) = super::support::provider_stderr_error(lines) {
                    let error = format!("Claude Code: {message}");
                    *stderr_last_error.lock() = Some(error.clone());
                    let _ = stderr_events.send(DriverEvent::Error(error));
                }
            })?;

        thread::Builder::new()
            .name("raku-claude-process".into())
            .spawn(move || {
                let status = child.wait();
                let _ = reader_thread.join();
                let _ = stderr_thread.join();
                if let Ok(status) = status
                    && !status.success()
                    && last_visible_stderr.lock().is_none()
                    && !reported_result_error.load(Ordering::Acquire)
                {
                    let _ = events.send(DriverEvent::Error(tr!(
                        "errors.provider_exited",
                        provider = "Claude Code",
                        status = status
                    )));
                }
                let _ = events.send(DriverEvent::ProcessExited);
            })?;

        Ok(Self {
            commands,
            pending_user_inputs,
            pending_plans,
            subagent_calls,
            host_tool_calls,
            permission,
            reasoning_effort: shared_reasoning_effort,
            supports_flag_settings,
            pending_permissions,
            next_context_request: Default::default(),
        })
    }
}

impl DriverControl for ClaudeDriver {
    fn provider(&self) -> crate::model::ProviderKind {
        crate::model::ProviderKind::Claude
    }

    fn compact(&self, request: CompactionRequest) {
        let _ = self.commands.send(CommandMessage::Compact(request));
    }

    fn prompt(&self, prompt: String) {
        let _ = self.commands.send(CommandMessage::Prompt(prompt));
    }

    fn capabilities(&self) -> RuntimeCapabilities {
        RuntimeCapabilities { steer: true }
    }

    fn steer(&self, prompt: String) {
        let _ = self.commands.send(CommandMessage::Steer(prompt));
    }

    fn cancel(&self) {
        let _ = self.commands.send(CommandMessage::Cancel);
    }

    fn context_breakdown(&self, detail: ContextDetail) {
        let id = self
            .next_context_request
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let _ = self
            .commands
            .send(CommandMessage::Raw(context_usage_request(id, detail)));
    }

    fn stop_background_work(&self, key: BackgroundWorkKey, control_id: String) {
        let _ = self
            .commands
            .send(CommandMessage::StopBackgroundWork { key, control_id });
    }

    fn respond(&self, request_id: String, option_id: String) {
        let mut pending = self.pending_permissions.lock();
        let Some(response) = pending
            .get(&request_id)
            .and_then(|options| options.get(&option_id))
            .cloned()
        else {
            return;
        };
        pending.remove(&request_id);
        let _ = self.commands.send(CommandMessage::Raw(json!({
            "type": "control_response",
            "response": {"subtype": "success", "request_id": request_id, "response": response}
        })));
    }

    fn respond_user_input(&self, request_id: String, answers: Vec<UserInputAnswer>) {
        let Some(input) = self.pending_user_inputs.lock().remove(&request_id) else {
            return;
        };
        if input.get("subtype").and_then(Value::as_str) == Some("elicitation") {
            let _ = self.commands.send(CommandMessage::RespondElicitation {
                request_id,
                request: input,
                answers,
            });
            return;
        }
        let _ = self.commands.send(CommandMessage::RespondUserInput {
            request_id,
            input,
            answers,
        });
    }

    fn respond_subagent(&self, request_id: String, result: String) {
        let Some(rpc_id) = self.subagent_calls.lock().remove(&request_id) else {
            return;
        };
        let _ = self.commands.send(CommandMessage::Raw(mcp_control_response(
            &request_id,
            json!({"jsonrpc": "2.0", "id": rpc_id, "result": {
                "content": [{"type": "text", "text": result}],
                "isError": !crate::model::subagent_result_succeeded(&result),
            }}),
        )));
    }

    fn respond_host_tool(&self, request_id: String, response: crate::model::HostToolResponse) {
        let Some(rpc_id) = self.host_tool_calls.lock().remove(&request_id) else {
            return;
        };
        let content = response
            .content
            .into_iter()
            .map(|item| match item {
                crate::model::HostToolContent::Text { text } => {
                    json!({ "type": "text", "text": text })
                }
                crate::model::HostToolContent::Image {
                    mime_type,
                    data_base64,
                    ..
                } => {
                    json!({ "type": "image", "data": data_base64, "mimeType": mime_type })
                }
                crate::model::HostToolContent::BlobImage {
                    blob_ref,
                    path_hint,
                    ..
                } => {
                    let target = path_hint
                        .map(|path| path.display().to_string())
                        .unwrap_or(blob_ref);
                    json!({ "type": "text", "text": format!("Screenshot saved at {target}") })
                }
            })
            .collect::<Vec<_>>();
        let _ = self.commands.send(CommandMessage::Raw(mcp_control_response(
            &request_id,
            json!({"jsonrpc": "2.0", "id": rpc_id, "result": {
                "content": content,
                "isError": response.is_error,
            }}),
        )));
    }

    fn respond_plan(&self, request_id: String, decision: PlanDecision) {
        let Some(input) = self.pending_plans.lock().remove(&request_id) else {
            return;
        };
        let _ = self.commands.send(CommandMessage::RespondPlan {
            request_id,
            input,
            decision,
        });
    }

    fn apply_options(&self, options: SessionOptions) -> bool {
        // The model and plan mode have setters; the permission posture is a
        // launch flag, and changing what a running agent may touch deserves a
        // fresh session.
        if options.mode != self.permission.lock().mode {
            return false;
        }
        let mut effort = self.reasoning_effort.lock();
        if options.reasoning_effort != *effort
            && !self.supports_flag_settings.load(Ordering::Acquire)
        {
            return false;
        }
        let next_effort = options.reasoning_effort.clone();
        if self
            .commands
            .send(CommandMessage::Options(options))
            .is_err()
        {
            return false;
        }
        *effort = next_effort;
        true
    }

    fn rollback(&self, _turns: usize) -> anyhow::Result<Option<ProviderResumeCursor>> {
        Err(anyhow!(
            "conversation rollback is not supported by this provider transport"
        ))
    }
}

impl Drop for ClaudeDriver {
    fn drop(&mut self) {
        let _ = self.commands.send(CommandMessage::Shutdown);
    }
}

fn write_line(writer: &mut impl Write, value: &Value) -> std::io::Result<()> {
    serde_json::to_writer(&mut *writer, value)?;
    writer.write_all(b"\n")?;
    writer.flush()
}

const MAX_REVIEW_BYTES: usize = 512 * 1024;

struct PendingClaudeTool {
    kind: ActivityKind,
    title: String,
    wire_name: String,
    skill_name: Option<String>,
    command: Option<String>,
}

#[derive(Default)]
struct ClaudePromptPredictionState {
    next_completion_token: u64,
    armed_completion_token: Option<u64>,
    user_initiated_turn: bool,
    last_user_prompt: Option<String>,
}

#[derive(Default)]
struct ClaudeStreamState {
    reported_result_error: Arc<AtomicBool>,
    permission: Arc<Mutex<ClaudePermissionState>>,
    supports_flag_settings: Arc<AtomicBool>,
    reasoning_effort: Arc<Mutex<Option<String>>>,
    applied_effort: Arc<Mutex<Option<String>>>,
    pending_effort_requests: Arc<Mutex<HashMap<String, (Option<String>, Option<String>)>>>,
    prompt_prediction: Arc<Mutex<ClaudePromptPredictionState>>,
    pending_permissions: Arc<Mutex<HashMap<String, Value>>>,
    initialization: Option<Value>,
    capabilities: HashSet<String>,
    /// Rich command metadata must not be replaced by a later bare-name init.
    commands: Vec<crate::model::ReportedCommand>,
    current_session_id: Option<String>,
    /// Current-turn envelopes only, released on settlement. Needed to retract
    /// refused/replaced attempts without delaying the normal partial stream.
    turn_messages: Vec<Value>,
    turn_message_ids: HashSet<String>,
    output_generation: u64,
    replaying_output: bool,
    compaction: CompactionTracker,
    /// The open `api_retry` streak, settled when model output resumes.
    retry: activity::RetryNotice,
    manual_compaction: Arc<Mutex<Option<ContextCompaction>>>,
    compaction_cancelled: Arc<AtomicBool>,
    saw_text_delta: bool,
    saw_reasoning_delta: bool,
    /// Tool-use id → transcript presentation plus the full shell command.
    /// Claude's later `task_started` event links back by id but does not repeat
    /// the command, so keep it here until the matching tool result arrives.
    tools: HashMap<String, PendingClaudeTool>,
    background_task_kinds: HashMap<String, BackgroundWorkKind>,
    task_runs: HashMap<String, String>,
    retired_task_runs: HashSet<(String, String)>,
    subagent_message_ids: HashSet<String>,
    /// Detached, non-ambient tasks currently running in the CLI. Replaced
    /// wholesale by each `background_tasks_changed` level signal and kept
    /// current by the task bookends and stop responses between them.
    live_tasks: HashSet<String>,
    /// The prompted turn's reply ended while a detached subagent was still
    /// running: the turn is held open for the wake instead of being reported
    /// finished.
    parked: bool,
    /// Task tool-use id → task id, so a subagent's own messages — they arrive
    /// on the main channel with `parent_tool_use_id` set — can be routed into
    /// that task's output pane instead of this session's transcript.
    subagent_tasks: HashMap<String, String>,
    /// The description each task started with. Progress events reuse the
    /// `description` field for the agent's current activity line, which
    /// belongs in the detail row, never the title.
    task_descriptions: HashMap<String, String>,
    /// Tasks whose output pane already carries streamed transcript; the
    /// settle notification's summary would only duplicate it.
    streamed_task_output: HashSet<String>,
    /// Stop handles for native Bash output files currently being tailed.
    task_output_tails: ClaudeTaskOutputTails,
    pending_task_stops: Arc<Mutex<HashMap<String, BackgroundWorkKey>>>,
    pending_user_inputs: Arc<Mutex<HashMap<String, Value>>>,
    pending_plans: Arc<Mutex<HashMap<String, Value>>>,
    /// Agents the `subagent` tool offers; empty when this session cannot
    /// delegate.
    subagent_agents: Vec<crate::model::SubagentToolAgent>,
    subagent_calls: Arc<Mutex<HashMap<String, Value>>>,
    enabled_host_tools: Vec<crate::model::HostToolKind>,
    enabled_daemon_tools: Vec<crate::model::DaemonToolKind>,
    host_tool_calls: Arc<Mutex<HashMap<String, Value>>>,
    /// `ExitPlanMode` tool uses. The plan reaches the transcript as text and
    /// the approval as a plan prompt, so the raw tool call and its result
    /// stay out of the activity rows.
    hidden_tools: HashSet<String>,
    task_list: ClaudeTaskList,
    /// Model of the latest main-thread assistant message, so the settled
    /// turn's `modelUsage` map can be read for that model's context window
    /// rather than a subagent's.
    last_assistant_model: Option<String>,
    /// Last title received from Claude's control response or native metadata.
    last_auto_title: Option<String>,
}

impl ClaudeStreamState {
    /// Whether any live detached task should hold a completed reply parked.
    ///
    /// Background shell processes (such as dev servers or watchers) and
    /// monitors may run indefinitely across turns without ever exiting, so
    /// only detached subagents park the turn. Finite background processes and
    /// monitors still wake the session cleanly through `begin_unprompted_turn`
    /// if they later report back.
    fn has_live_parking_task(&self) -> bool {
        self.live_tasks.iter().any(|task_id| {
            self.background_task_kinds.get(task_id) == Some(&BackgroundWorkKind::Subagent)
        })
    }
}

#[derive(Default)]
struct ClaudeTaskOutputTails(HashMap<String, Arc<AtomicBool>>);

impl Drop for ClaudeTaskOutputTails {
    fn drop(&mut self) {
        for stop in self.0.values() {
            stop.store(true, Ordering::Release);
        }
    }
}

const CLAUDE_TASK_OUTPUT_POLL_INTERVAL: Duration = Duration::from_secs(1);

/// Claude keeps live Bash output outside its JSON stream. The installed CLI
/// writes it under `/tmp/claude-<uid>/<workspace>/<session>/tasks/<id>.output`;
/// locate the workspace component instead of reproducing Claude's private cwd
/// escaping rules.
fn claude_task_output_path(session_id: &str, task_id: &str) -> Option<PathBuf> {
    // SAFETY: `geteuid` has no preconditions and does not retain pointers.
    let uid = unsafe { libc::geteuid() };
    claude_task_output_path_in(
        &Path::new("/tmp").join(format!("claude-{uid}")),
        session_id,
        task_id,
    )
}

fn claude_task_output_path_in(root: &Path, session_id: &str, task_id: &str) -> Option<PathBuf> {
    if task_id.is_empty()
        || task_id.contains('/')
        || task_id.contains('\\')
        || session_id.is_empty()
        || session_id.contains('/')
        || session_id.contains('\\')
    {
        return None;
    }
    std::fs::read_dir(root)
        .ok()?
        .filter_map(Result::ok)
        .map(|entry| {
            entry
                .path()
                .join(session_id)
                .join("tasks")
                .join(format!("{task_id}.output"))
        })
        .find(|path| path.is_file())
}

fn drain_utf8_output(bytes: &mut Vec<u8>, final_read: bool) -> Option<String> {
    if bytes.is_empty() {
        return None;
    }
    match std::str::from_utf8(bytes) {
        Ok(_) => String::from_utf8(std::mem::take(bytes)).ok(),
        Err(error) => {
            let valid = error.valid_up_to();
            let invalid = error.error_len().is_some();
            if invalid || final_read {
                let text = String::from_utf8_lossy(bytes).into_owned();
                bytes.clear();
                return Some(text);
            }
            (valid > 0).then(|| {
                String::from_utf8(bytes.drain(..valid).collect())
                    .expect("the UTF-8 validator marked this prefix valid")
            })
        }
    }
}

fn stream_claude_task_output(
    path: PathBuf,
    key: BackgroundWorkKey,
    events: DriverEventSender,
    stop: Arc<AtomicBool>,
) {
    let Ok(mut file) = File::open(path) else {
        return;
    };
    let mut pending_utf8 = Vec::new();
    let mut final_pass = false;
    loop {
        let mut chunk = Vec::new();
        if file.read_to_end(&mut chunk).is_err() {
            break;
        }
        pending_utf8.extend_from_slice(&chunk);
        let stopping = stop.load(Ordering::Acquire);
        if let Some(delta) = drain_utf8_output(&mut pending_utf8, stopping && final_pass)
            && !delta.is_empty()
        {
            let _ = events.send(DriverEvent::BackgroundWork(
                BackgroundWorkEvent::OutputDelta {
                    key: key.clone(),
                    delta,
                },
            ));
        }
        if stopping {
            if final_pass {
                break;
            }
            // The notification and the output-file close are adjacent but
            // originate on different tasks. One final poll closes that race.
            final_pass = true;
        }
        thread::sleep(CLAUDE_TASK_OUTPUT_POLL_INTERVAL);
    }
}

fn stream_claude_task_output_when_ready(
    session_id: String,
    task_id: String,
    key: BackgroundWorkKey,
    events: DriverEventSender,
    stop: Arc<AtomicBool>,
) {
    loop {
        // Check for the file before honoring stop: if Claude creates and
        // completes a short task between polls, the final pass still captures
        // its output for the retained background-process entry.
        if let Some(path) = claude_task_output_path(&session_id, &task_id) {
            stream_claude_task_output(path, key, events, stop);
            return;
        }
        if stop.load(Ordering::Acquire) {
            return;
        }
        thread::sleep(CLAUDE_TASK_OUTPUT_POLL_INTERVAL);
    }
}

fn start_claude_task_output_tail(
    session_id: &str,
    item: &BackgroundWorkItem,
    events: &DriverEventSender,
    state: &mut ClaudeStreamState,
) {
    if item.key.kind != BackgroundWorkKind::Process
        || state
            .task_output_tails
            .0
            .contains_key(&item.key.provider_id)
    {
        return;
    }
    let session_id = session_id.to_owned();
    let task_id = item.key.provider_id.clone();
    let key = item.key.clone();
    let events = events.clone();
    let stop = Arc::new(AtomicBool::new(false));
    let thread_stop = stop.clone();
    let thread_task_id = task_id.clone();
    let spawned = thread::Builder::new()
        .name("raku-claude-task-output".into())
        .spawn(move || {
            stream_claude_task_output_when_ready(
                session_id,
                thread_task_id,
                key,
                events,
                thread_stop,
            )
        });
    if spawned.is_ok() {
        state.task_output_tails.0.insert(task_id, stop);
    }
}

/// The context window of the model that served this turn, from the result
/// message's per-model usage map. Falls back to the largest reported window
/// when the model key does not line up.
fn context_window_from_result(value: &Value, last_model: Option<&str>) -> Option<u64> {
    let models = value.get("modelUsage")?.as_object()?;
    if let Some(model) = last_model {
        for (key, entry) in models {
            if key == model || entry.get("canonicalModel").and_then(Value::as_str) == Some(model) {
                return entry.get("contextWindow").and_then(Value::as_u64);
            }
        }
    }
    models
        .values()
        .filter_map(|entry| entry.get("contextWindow").and_then(Value::as_u64))
        .max()
}

/// Housekeeping the CLI runs for itself — `skip_transcript` tasks and the
/// live-update watchers it arms on its own. The wire marks them `ambient`
/// and asks hosts to keep them out of activity indicators; letting one into
/// the registry would also park the session on work the user never started.
fn claude_task_is_ambient(value: &Value) -> bool {
    value.get("ambient").and_then(Value::as_bool) == Some(true)
}

fn claude_task_id(value: &Value) -> Option<&str> {
    value
        .get("task_id")
        .or_else(|| value.get("taskId"))
        .or_else(|| value.pointer("/task/id"))
        .and_then(Value::as_str)
}

fn claude_task_status(value: &Value) -> BackgroundWorkStatus {
    let status = value
        .get("status")
        .or_else(|| value.pointer("/task/status"))
        .or_else(|| value.pointer("/patch/status"))
        .and_then(Value::as_str)
        .unwrap_or("running")
        .to_ascii_lowercase();
    match status.as_str() {
        "pending" | "starting" => BackgroundWorkStatus::Starting,
        "completed" | "complete" | "succeeded" | "success" => BackgroundWorkStatus::Completed,
        "failed" | "errored" | "error" => BackgroundWorkStatus::Failed,
        "killed" | "cancelled" | "canceled" | "stopped" | "interrupted" => {
            BackgroundWorkStatus::Stopped
        }
        _ => BackgroundWorkStatus::Running,
    }
}

fn claude_task_kind(value: &Value, state: &ClaudeStreamState) -> BackgroundWorkKind {
    if let Some(task_id) = claude_task_id(value)
        && let Some(kind) = state.background_task_kinds.get(task_id)
    {
        return *kind;
    }
    let task_type = value
        .get("task_type")
        .or_else(|| value.get("taskType"))
        .or_else(|| value.get("subagent_type"))
        .or_else(|| value.get("subagentType"))
        .or_else(|| value.get("agentType"))
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_ascii_lowercase();
    if task_type == "monitor" {
        return BackgroundWorkKind::Monitor;
    }
    if task_type.contains("agent")
        || task_type.contains("teammate")
        || task_type.contains("workflow")
        || task_type == "remote"
        || value
            .get("subagent_type")
            .or_else(|| value.get("subagentType"))
            .and_then(Value::as_str)
            .is_some()
    {
        return BackgroundWorkKind::Subagent;
    }
    let tool_use_id = value
        .get("tool_use_id")
        .or_else(|| value.get("toolUseId"))
        .and_then(Value::as_str);
    if tool_use_id
        .and_then(|id| state.tools.get(id))
        .is_some_and(|tool| tool.wire_name.eq_ignore_ascii_case("monitor"))
    {
        BackgroundWorkKind::Monitor
    } else {
        BackgroundWorkKind::Process
    }
}

/// Progress summaries and errors may span paragraphs; the detail row under a
/// task is a one-liner.
fn one_line(text: &str) -> Option<String> {
    let line = text.lines().map(str::trim).find(|line| !line.is_empty())?;
    let mut short = line.chars().take(160).collect::<String>();
    if short.len() < line.len() {
        short.push('…');
    }
    Some(short)
}

fn claude_task_item(
    subtype: &str,
    value: &Value,
    state: &ClaudeStreamState,
) -> Option<BackgroundWorkItem> {
    let task_id = claude_task_id(value)?.to_owned();
    if claude_task_is_ambient(value) {
        return None;
    }
    let kind = claude_task_kind(value, state);
    let wire_description = value
        .get("description")
        .or_else(|| value.get("subject"))
        .or_else(|| value.get("workflow_name"))
        .or_else(|| value.get("workflowName"))
        .or_else(|| value.pointer("/task/description"))
        .and_then(Value::as_str)
        .filter(|text| !text.is_empty());
    // Only the start names a task; on later events `description` is the
    // agent's current activity line ("Running …") and `summary` can be the
    // whole final report. An empty title keeps the stored one on upsert.
    let title = if subtype == "task_started" {
        wire_description
            .map(str::to_owned)
            .unwrap_or_else(|| match kind {
                BackgroundWorkKind::Subagent => tr!("background.subagent"),
                BackgroundWorkKind::Monitor => tr!("background.monitor"),
                BackgroundWorkKind::Process => tr!("background.process"),
            })
    } else {
        value
            .pointer("/patch/description")
            .and_then(Value::as_str)
            .filter(|text| !text.is_empty())
            .map(str::to_owned)
            .unwrap_or_default()
    };
    let mut status = claude_task_status(value);
    if status == BackgroundWorkStatus::Running && kind == BackgroundWorkKind::Monitor {
        status = BackgroundWorkStatus::Monitoring;
    }
    let mut item = BackgroundWorkItem::new(kind, task_id.clone(), title, status);
    item.background = value
        .get("is_backgrounded")
        .or_else(|| value.get("isBackgrounded"))
        .or_else(|| value.pointer("/patch/is_backgrounded"))
        .or_else(|| value.pointer("/patch/isBackgrounded"))
        .and_then(Value::as_bool)
        .unwrap_or(false);
    item.can_stop = status.is_live();
    item.origin_activity_id = value
        .get("tool_use_id")
        .or_else(|| value.get("toolUseId"))
        .and_then(Value::as_str)
        .map(str::to_owned);
    item.role = value
        .get("subagent_type")
        .or_else(|| value.get("subagentType"))
        .or_else(|| value.get("agentType"))
        .or_else(|| value.get("task_type"))
        .or_else(|| value.get("taskType"))
        .and_then(Value::as_str)
        .map(str::to_owned);
    item.parent_id = value
        .get("parent_task_id")
        .or_else(|| value.get("parentTaskId"))
        .and_then(Value::as_str)
        .map(str::to_owned);
    item.model = value
        .get("model")
        .and_then(Value::as_str)
        .map(str::to_owned);
    // Subagent prompts ride `task_started`, but detached Bash tasks only link
    // back to the originating tool call by id. Preserve either as the detail
    // surface's Prompt/Command value.
    item.command = value
        .get("prompt")
        .or_else(|| value.get("command"))
        .or_else(|| value.pointer("/task/command"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .map(str::to_owned)
        .or_else(|| {
            item.origin_activity_id
                .as_deref()
                .and_then(|id| state.tools.get(id))
                .and_then(|tool| tool.command.clone())
        });
    // The settle notification's summary is the subagent's final report and
    // belongs in the output pane — unless the live transcript already
    // streamed there.
    if subtype == "task_notification"
        && kind == BackgroundWorkKind::Subagent
        && !state.streamed_task_output.contains(&task_id)
    {
        item.output = value
            .get("summary")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|text| !text.is_empty())
            .map(str::to_owned);
    }
    let progress_line = (subtype != "task_notification")
        .then(|| value.get("summary").and_then(Value::as_str))
        .flatten()
        .filter(|text| !text.is_empty())
        .or_else(|| {
            (subtype != "task_started")
                .then_some(wire_description)
                .flatten()
                .filter(|text| {
                    state
                        .task_descriptions
                        .get(&task_id)
                        .is_none_or(|original| original != text)
                })
        });
    item.detail = progress_line
        .or_else(|| {
            value
                .get("last_tool_name")
                .or_else(|| value.get("lastToolName"))
                .or_else(|| value.get("error"))
                .or_else(|| value.pointer("/patch/error"))
                .or_else(|| value.get("reason"))
                .or_else(|| value.get("output_file"))
                .or_else(|| value.get("outputFile"))
                .and_then(Value::as_str)
        })
        .and_then(one_line);
    item.control_id = Some(task_id);
    item.duration_ms = value
        .pointer("/usage/duration_ms")
        .or_else(|| value.get("duration_ms"))
        .and_then(Value::as_u64);
    item.updated_at_ms = unix_time_millis();
    Some(item)
}

/// Track active run ids per task so a late settle or snapshot from an earlier
/// run cannot stop or overwrite a resumed task. Numeric run ids compare
/// numerically (so `"10" > "9"`); opaque/UUID run ids advance on `task_started`
/// while retiring prior runs.
fn accept_task_run(value: &Value, is_task_start: bool, state: &mut ClaudeStreamState) -> bool {
    let Some((task_id, run_id)) =
        claude_task_id(value).zip(value.get("run_id").and_then(Value::as_str))
    else {
        return true;
    };
    if let Some(current) = state.task_runs.get(task_id).cloned() {
        if run_id == current {
            return true;
        }
        if state
            .retired_task_runs
            .contains(&(task_id.to_owned(), run_id.to_owned()))
        {
            return false;
        }
        let numeric_order = run_id
            .parse::<u128>()
            .ok()
            .zip(current.parse::<u128>().ok())
            .map(|(candidate, active)| candidate.cmp(&active));
        match numeric_order {
            Some(std::cmp::Ordering::Less) => return false,
            Some(std::cmp::Ordering::Equal) => return true,
            Some(std::cmp::Ordering::Greater) => {}
            None if !is_task_start => return false,
            None => {}
        }
        if state.retired_task_runs.len() > 2048 {
            state.retired_task_runs.clear();
        }
        state
            .retired_task_runs
            .insert((task_id.to_owned(), current));
        state.streamed_task_output.remove(task_id);
        if let Some(stop) = state.task_output_tails.0.remove(task_id) {
            stop.store(true, Ordering::Release);
        }
    }
    state
        .task_runs
        .insert(task_id.to_owned(), run_id.to_owned());
    true
}

fn handle_claude_system(
    value: &Value,
    session_id: &str,
    events: &DriverEventSender,
    state: &mut ClaudeStreamState,
) {
    let subtype = value.get("subtype").and_then(Value::as_str);
    if let Some(mode) = value.get("permissionMode").and_then(Value::as_str) {
        update_permission_mode(mode, events, state);
    }
    state.capabilities.extend(
        value
            .get("capabilities")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .map(str::to_owned),
    );
    if subtype == Some("commands_changed") {
        if value.get("commands").and_then(Value::as_array).is_some() {
            publish_commands(value, events, state);
        }
        return;
    }
    if subtype == Some("init") {
        for error in value
            .get("plugin_errors")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
        {
            let plugin = error
                .get("plugin")
                .and_then(Value::as_str)
                .unwrap_or("plugin");
            let message = error
                .get("message")
                .and_then(Value::as_str)
                .unwrap_or("Could not load plugin");
            let _ = events.send(DriverEvent::ExtensionNotice {
                level: crate::model::NoticeLevel::Warning,
                message: crate::model::strip_ansi(&format!("Claude Code · {plugin}: {message}")),
            });
        }
    }
    if subtype == Some("session_writes_lost") {
        let code = value
            .get("error_code")
            .and_then(Value::as_str)
            .unwrap_or("unknown error");
        let _ = events.send(DriverEvent::ExtensionNotice {
            level: crate::model::NoticeLevel::Error,
            message: tr!("errors.claude_session_writes_lost", code = code),
        });
        return;
    }
    if let Some(item) = claude_notice(subtype, value, state) {
        let _ = events.send(DriverEvent::RichActivity(item));
        return;
    }
    if subtype == Some("status")
        && value.get("status").and_then(Value::as_str) == Some("compacting")
    {
        if state.compaction_cancelled.load(Ordering::Acquire) {
            return;
        }
        if let Some(item) = state.manual_compaction.lock().clone() {
            state.compaction.seed(item);
        }
        state.compaction.start(None, None, events);
        return;
    }
    if subtype == Some("compact_boundary") {
        if let Some(item) = state.manual_compaction.lock().take() {
            state.compaction.seed(item);
        }
        if state
            .compaction
            .current
            .as_ref()
            .is_none_or(|item| item.status != CompactionStatus::Running)
        {
            let trigger = match value
                .pointer("/compact_metadata/trigger")
                .and_then(Value::as_str)
            {
                Some("manual") => Some(CompactionTrigger::Manual),
                Some("auto") => Some(CompactionTrigger::Auto),
                _ => None,
            };
            state.compaction.seed(ContextCompaction::new(
                value
                    .get("uuid")
                    .and_then(Value::as_str)
                    .unwrap_or(session_id),
                trigger,
                0,
            ));
        }
        if let Some(item) = state.compaction.current.as_mut() {
            item.trigger = match value
                .pointer("/compact_metadata/trigger")
                .and_then(Value::as_str)
            {
                Some("manual") => Some(CompactionTrigger::Manual),
                Some("auto") => Some(CompactionTrigger::Auto),
                _ => item.trigger,
            };
            item.before_tokens = value
                .pointer("/compact_metadata/pre_tokens")
                .and_then(Value::as_u64);
        }
        state
            .compaction
            .finish(CompactionStatus::Completed, None, None, events);
        return;
    }

    if subtype == Some("background_tasks_changed") {
        let mut tasks = value
            .get("background_tasks")
            .or_else(|| value.get("backgroundTasks"))
            .or_else(|| value.get("tasks"))
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let mut stale_live = HashSet::new();
        tasks.retain(|task| {
            if accept_task_run(task, false, state) {
                return true;
            }
            if let Some(id) = claude_task_id(task).filter(|id| state.live_tasks.contains(*id)) {
                stale_live.insert(id.to_owned());
            }
            false
        });
        // The level signal is authoritative for what can still wake the
        // session; ambient housekeeping never parks a turn.
        state.live_tasks = tasks
            .iter()
            .filter(|entry| !claude_task_is_ambient(entry))
            .filter_map(|entry| {
                entry
                    .as_str()
                    .map(str::to_owned)
                    .or_else(|| claude_task_id(entry).map(str::to_owned))
            })
            .collect();
        state.live_tasks.extend(stale_live.iter().cloned());
        let mut items = Vec::new();
        for entry in &tasks {
            if claude_task_is_ambient(entry) {
                continue;
            }
            let bare_id = entry.as_str();
            let Some(task_id) = bare_id
                .map(str::to_owned)
                .or_else(|| claude_task_id(entry).map(str::to_owned))
            else {
                continue;
            };
            let known_kind = state.background_task_kinds.get(&task_id).copied();
            // The level signal normally precedes task_started. Bare IDs
            // carry no kind, so wait for that edge instead of briefly
            // inventing a Process entry beside the real Subagent entry.
            let Some(kind) =
                known_kind.or_else(|| bare_id.is_none().then(|| claude_task_kind(entry, state)))
            else {
                continue;
            };
            state.background_task_kinds.insert(task_id.clone(), kind);
            let wire_description = entry
                .get("description")
                .or_else(|| entry.get("subject"))
                .or_else(|| entry.get("workflow_name"))
                .or_else(|| entry.get("workflowName"))
                .and_then(Value::as_str)
                .filter(|text| !text.is_empty());
            if let Some(description) = wire_description {
                state
                    .task_descriptions
                    .entry(task_id.clone())
                    .or_insert_with(|| description.to_owned());
            }
            let title = wire_description
                .map(str::to_owned)
                .or_else(|| state.task_descriptions.get(&task_id).cloned())
                .unwrap_or_else(|| {
                    if known_kind.is_some() {
                        // Preserve the stored title on upsert rather than
                        // replacing it with a generic kind label.
                        String::new()
                    } else {
                        match kind {
                            BackgroundWorkKind::Subagent => tr!("background.subagent"),
                            BackgroundWorkKind::Monitor => tr!("background.monitor"),
                            BackgroundWorkKind::Process => tr!("background.process"),
                        }
                    }
                });
            let mut item = BackgroundWorkItem::new(
                kind,
                task_id.clone(),
                title,
                match kind {
                    BackgroundWorkKind::Monitor => BackgroundWorkStatus::Monitoring,
                    BackgroundWorkKind::Process | BackgroundWorkKind::Subagent => {
                        BackgroundWorkStatus::Running
                    }
                },
            );
            item.background = true;
            item.can_stop = true;
            item.control_id = Some(task_id);
            item.parent_id = entry
                .get("parent_task_id")
                .and_then(Value::as_str)
                .map(str::to_owned);
            item.role = entry
                .get("subagent_type")
                .or_else(|| entry.get("task_type"))
                .and_then(Value::as_str)
                .map(str::to_owned);
            item.origin_activity_id = entry
                .get("tool_use_id")
                .and_then(Value::as_str)
                .map(str::to_owned);
            items.push(item);
        }
        for task_id in stale_live {
            if let Some(kind) = state.background_task_kinds.get(&task_id).copied() {
                let status = if kind == BackgroundWorkKind::Monitor {
                    BackgroundWorkStatus::Monitoring
                } else {
                    BackgroundWorkStatus::Running
                };
                let mut item = BackgroundWorkItem::new(kind, task_id.clone(), "", status);
                item.background = true;
                item.can_stop = true;
                item.control_id = Some(task_id);
                items.push(item);
            }
        }
        let _ = events.send(DriverEvent::BackgroundWork(
            BackgroundWorkEvent::ReconcileLive { items },
        ));
        return;
    }
    if let Some(subtype @ ("task_started" | "task_progress" | "task_updated" | "task_notification")) =
        subtype
        && accept_task_run(value, subtype == "task_started", state)
        && let Some(item) = claude_task_item(subtype, value, state)
    {
        let task_id = item.key.provider_id.clone();
        state
            .background_task_kinds
            .insert(task_id.clone(), item.key.kind);
        if subtype == "task_started"
            && let Some(tool_use_id) = item.origin_activity_id.clone()
        {
            state.subagent_tasks.insert(tool_use_id, task_id.clone());
        }
        // The bookends keep the wake set current between level signals: a
        // detached start joins it, a settle leaves it, and a foreground task
        // joins when its patch backgrounds it (Ctrl-B's wire equivalent).
        let backgrounded_by_patch = value
            .pointer("/patch/is_backgrounded")
            .and_then(Value::as_bool)
            == Some(true);
        if !item.status.is_live() {
            state.live_tasks.remove(&task_id);
        } else if (subtype == "task_started" && item.background) || backgrounded_by_patch {
            state.live_tasks.insert(task_id.clone());
        }
        let output_tail_item = (subtype == "task_started"
            && item.key.kind == BackgroundWorkKind::Process)
            .then(|| item.clone());
        let stop_output_tail = !item.status.is_live();
        // Remember what the task is called: `task_started` names it, and a
        // `task_updated` patch is an explicit rename. Later activity lines
        // that merely repeat this stay out of the detail row.
        let described = match subtype {
            "task_started" => value.get("description"),
            _ => value.pointer("/patch/description"),
        };
        if let Some(description) = described
            .and_then(Value::as_str)
            .filter(|text| !text.is_empty())
        {
            state
                .task_descriptions
                .insert(task_id.clone(), description.to_owned());
        }
        let _ = events.send(DriverEvent::BackgroundWork(BackgroundWorkEvent::Upsert(
            item,
        )));
        // Establish the registry item before its tail thread can enqueue the
        // first delta; an output-before-start race would otherwise discard it.
        if let Some(item) = output_tail_item {
            start_claude_task_output_tail(session_id, &item, events, state);
        } else if stop_output_tail && let Some(stop) = state.task_output_tails.0.remove(&task_id) {
            stop.store(true, Ordering::Release);
        }
    }
}

/// Provider notices worth a transcript row. Only the main thread's: a
/// subagent's retries and fallbacks belong to its own task, not this turn.
fn claude_notice(
    subtype: Option<&str>,
    value: &Value,
    state: &mut ClaudeStreamState,
) -> Option<ActivityItem> {
    if is_subagent_message(value) {
        return None;
    }
    let content = value.get("content").and_then(Value::as_str);
    match subtype? {
        "api_retry" => Some(state.retry.retrying(Some(&claude_retry_detail(value)))),
        "model_fallback" | "model_refusal_fallback" | "model_consent_fallback" => {
            let switched = claude_model_switch(value);
            Some(activity::notice(
                tr!("activity.model_switched"),
                content.or(switched.as_deref()),
            ))
        }
        "model_refusal_no_fallback" => {
            Some(activity::notice(tr!("activity.model_declined"), content))
        }
        "informational" if value.get("level").and_then(Value::as_str) == Some("warning") => {
            Some(activity::notice(tr!("activity.provider_warning"), content))
        }
        _ => None,
    }
}

/// `Attempt 2 of 10 · overloaded (529)` from an `api_retry` system message.
fn claude_retry_detail(value: &Value) -> String {
    let attempt = value.get("attempt").and_then(Value::as_u64).unwrap_or(1);
    let mut detail = match value.get("max_retries").and_then(Value::as_u64) {
        Some(max) => tr!("activity.retry_attempt_of", attempt = attempt, max = max),
        None => tr!("activity.retry_attempt", attempt = attempt),
    };
    let reason = value
        .get("error")
        .and_then(Value::as_str)
        .filter(|reason| !reason.is_empty())
        .map(|reason| reason.replace('_', " "));
    let status = value.get("error_status").and_then(Value::as_u64);
    match (reason, status) {
        (Some(reason), Some(status)) => detail.push_str(&format!(" · {reason} ({status})")),
        (Some(reason), None) => detail.push_str(&format!(" · {reason}")),
        (None, Some(status)) => detail.push_str(&format!(" · {status}")),
        (None, None) => {}
    }
    detail
}

fn claude_model_switch(value: &Value) -> Option<String> {
    let from = value.get("original_model").and_then(Value::as_str)?;
    let to = value.get("fallback_model").and_then(Value::as_str)?;
    Some(format!("{from} → {to}"))
}

/// Renders a subagent message into its task's output pane: narrative text
/// as-is, tool calls as single `› tool · subject` lines.
fn is_subagent_message(value: &Value) -> bool {
    value.get("agent_id").and_then(Value::as_str).is_some()
        || value
            .get("parent_tool_use_id")
            .and_then(Value::as_str)
            .is_some()
}

fn forward_subagent_transcript(
    value: &Value,
    events: &impl DriverEventSink,
    state: &mut ClaudeStreamState,
) {
    let Some(task_id) = value
        .get("agent_id")
        .and_then(Value::as_str)
        .map(str::to_owned)
        .or_else(|| {
            value
                .get("parent_tool_use_id")
                .and_then(Value::as_str)
                .and_then(|parent| state.subagent_tasks.get(parent).cloned())
        })
    else {
        return;
    };
    let Some(content) = value.pointer("/message/content").and_then(Value::as_array) else {
        return;
    };
    if let Some(uuid) = value.get("uuid").and_then(Value::as_str) {
        if !state.subagent_message_ids.insert(uuid.to_owned()) {
            return;
        }
        if state.subagent_message_ids.len() > 2048 {
            state.subagent_message_ids.clear();
        }
    }
    let mut delta = String::new();
    for block in content {
        match block.get("type").and_then(Value::as_str) {
            Some("text" | "thinking") => {
                if let Some(text) = block
                    .get("text")
                    .or_else(|| block.get("thinking"))
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|text| !text.is_empty())
                {
                    delta.push_str(text);
                    delta.push_str("\n\n");
                }
            }
            Some("tool_use") => {
                let name = block.get("name").and_then(Value::as_str).unwrap_or("tool");
                let input = block.get("input");
                let subject = activity::input_title(input).or_else(|| {
                    input.and_then(|input| {
                        [
                            "command",
                            "file_path",
                            "path",
                            "pattern",
                            "query",
                            "url",
                            "description",
                        ]
                        .into_iter()
                        .find_map(|key| input.get(key).and_then(Value::as_str))
                        .and_then(one_line)
                    })
                });
                match subject {
                    Some(subject) => delta.push_str(&format!("› {name} · {subject}\n")),
                    None => delta.push_str(&format!("› {name}\n")),
                }
            }
            _ => {}
        }
    }
    if delta.is_empty() {
        return;
    }
    if !state.background_task_kinds.contains_key(&task_id) {
        let title = value
            .get("task_description")
            .and_then(Value::as_str)
            .filter(|title| !title.trim().is_empty())
            .map(str::to_owned)
            .unwrap_or_else(|| tr!("background.subagent"));
        let mut item = BackgroundWorkItem::new(
            BackgroundWorkKind::Subagent,
            task_id.clone(),
            title,
            BackgroundWorkStatus::Running,
        );
        item.role = value
            .get("subagent_type")
            .and_then(Value::as_str)
            .map(str::to_owned);
        item.control_id = Some(task_id.clone());
        item.can_stop = true;
        state
            .background_task_kinds
            .insert(task_id.clone(), BackgroundWorkKind::Subagent);
        let _ = events.send(DriverEvent::BackgroundWork(BackgroundWorkEvent::Upsert(
            item,
        )));
    }
    let kind = state
        .background_task_kinds
        .get(&task_id)
        .copied()
        .unwrap_or(BackgroundWorkKind::Subagent);
    state.streamed_task_output.insert(task_id.clone());
    let _ = events.send(DriverEvent::BackgroundWork(
        BackgroundWorkEvent::OutputDelta {
            key: BackgroundWorkKey::new(kind, task_id),
            delta,
        },
    ));
}

/// Prefer the provider's human-readable diagnostics, retaining the structured
/// reason when it is the only explanation (including pre-turn boot failures).
fn result_failure(value: &Value) -> Option<String> {
    let startup = value.get("startup_failure_reason").and_then(Value::as_str);
    let terminal = value.get("terminal_reason").and_then(Value::as_str);
    let failed = value.get("is_error").and_then(Value::as_bool) == Some(true)
        || startup.is_some()
        || value
            .get("subtype")
            .and_then(Value::as_str)
            .is_some_and(|subtype| subtype.starts_with("error"));
    if !failed {
        return None;
    }
    let detail = value
        .get("result")
        .and_then(Value::as_str)
        .filter(|text| !text.trim().is_empty())
        .map(str::to_owned)
        .or_else(|| {
            value
                .get("errors")
                .and_then(Value::as_array)
                .map(|errors| {
                    errors
                        .iter()
                        .filter_map(Value::as_str)
                        .collect::<Vec<_>>()
                        .join("\n")
                })
                .filter(|text| !text.is_empty())
        });
    Some(match (startup.or(terminal), detail) {
        (Some(reason), Some(detail)) => {
            format!("Claude Code: {}\n{detail}", reason.replace('_', " "))
        }
        (Some(reason), None) => format!("Claude Code: {}", reason.replace('_', " ")),
        (None, Some(detail)) => detail,
        (None, None) => tr!("errors.claude_turn_failed"),
    })
}

/// Claude Code wakes itself. When detached work — a backgrounded shell
/// command, a subagent, a monitor — settles after the model's reply ended,
/// the CLI folds its `<task-notification>` into a fresh model call without
/// any prompt from the host. Verified against 2.1.258: after the settling
/// `task_notification`, stdout carries a new `init`, the partial stream, the
/// assistant message and a `result`, and no user message is echoed. Model
/// output is the marker rather than `init`, so a resume handshake can never
/// open an empty turn.
///
/// A parked turn (see the `result` branch) is continued by its wake: the
/// host learns the model is running again through `TurnStarted`, on the turn
/// it already holds open. A wake that finds no turn at all — the host settled
/// the parked one itself — opens a fresh one the same way.
fn begin_unprompted_turn(
    turn_active: &Mutex<bool>,
    state: &mut ClaudeStreamState,
    events: &DriverEventSender,
) {
    let mut active = turn_active.lock();
    if *active && !state.parked {
        return;
    }
    if !*active {
        state.task_list.begin_turn();
        let mut pred = state.prompt_prediction.lock();
        pred.armed_completion_token = None;
        pred.user_initiated_turn = false;
    } else {
        state.prompt_prediction.lock().armed_completion_token = None;
    }
    *active = true;
    state.parked = false;
    let _ = events.send(DriverEvent::TurnStarted);
}

#[allow(clippy::too_many_arguments)]
fn handle_message(
    value: &Value,
    session_id: &str,
    events: &DriverEventSender,
    commands: &Sender<CommandMessage>,
    turn_active: &Mutex<bool>,
    permission_policy: PermissionPolicy,
    state: &mut ClaudeStreamState,
) {
    state.task_list.sync_turn();
    if state.output_generation != state.task_list.observed_turn_generation {
        state.output_generation = state.task_list.observed_turn_generation;
        state.turn_messages.clear();
        state.turn_message_ids.clear();
    }
    if matches!(
        value.get("type").and_then(Value::as_str),
        Some("conversation_reset")
    ) || value.get("type").and_then(Value::as_str) == Some("system")
        && value.get("subtype").and_then(Value::as_str) == Some("conversation_reset")
    {
        let next_session = value
            .get("new_conversation_id")
            .or_else(|| value.get("session_id"))
            .and_then(Value::as_str)
            .unwrap_or(session_id)
            .to_owned();
        state.current_session_id = Some(next_session.clone());
        state.turn_messages.clear();
        state.turn_message_ids.clear();
        state.tools.clear();
        state.hidden_tools.clear();
        state.compaction = CompactionTracker::default();
        *state.manual_compaction.lock() = None;
        state.retry = activity::RetryNotice::default();
        state.task_list = ClaudeTaskList {
            turn_generation: state.task_list.turn_generation.clone(),
            observed_turn_generation: state.task_list.observed_turn_generation,
            ..Default::default()
        };
        state.pending_permissions.lock().clear();
        state.pending_user_inputs.lock().clear();
        state.pending_plans.lock().clear();
        state.last_assistant_model = None;
        state.saw_text_delta = false;
        state.saw_reasoning_delta = false;
        let _ = events.send(DriverEvent::ConversationReset);
        let _ = events.send(DriverEvent::Connected {
            provider_cursor: Some(ProviderResumeCursor::Claude {
                session_id: next_session,
                resume_at: None,
            }),
        });
        return;
    }
    let main_envelope = !is_subagent_message(value)
        && matches!(
            value.get("type").and_then(Value::as_str),
            Some("assistant" | "user")
        )
        && value.get("isReplay").and_then(Value::as_bool) != Some(true);
    if main_envelope && !state.replaying_output {
        let uuid = value.get("uuid").and_then(Value::as_str);
        if uuid.is_some_and(|uuid| state.turn_message_ids.contains(uuid)) {
            return;
        }
        let supersedes = value.get("supersedes").and_then(Value::as_array);
        let replaced = supersedes.is_some_and(|ids| {
            state
                .turn_messages
                .iter()
                .any(|message| ids.iter().any(|id| message.get("uuid") == Some(id)))
        });
        if replaced {
            let ids = supersedes.unwrap();
            state
                .turn_messages
                .retain(|message| !ids.iter().any(|id| message.get("uuid") == Some(id)));
            let previous = std::mem::take(&mut state.turn_messages);
            state.tools.clear();
            state.hidden_tools.clear();
            state.saw_text_delta = false;
            state.saw_reasoning_delta = false;
            state.replaying_output = true;
            let _ = events.send(DriverEvent::TurnOutputReset);
            for message in previous.iter().chain(std::iter::once(value)) {
                handle_message(
                    message,
                    session_id,
                    events,
                    commands,
                    turn_active,
                    permission_policy,
                    state,
                );
            }
            state.replaying_output = false;
            state.turn_messages = previous;
            state.turn_messages.push(value.clone());
            state.turn_message_ids = state
                .turn_messages
                .iter()
                .filter_map(|message| {
                    message
                        .get("uuid")
                        .and_then(Value::as_str)
                        .map(str::to_owned)
                })
                .collect();
            return;
        }
        state.turn_messages.push(value.clone());
        if let Some(uuid) = uuid {
            state.turn_message_ids.insert(uuid.to_owned());
        }
    }
    match value.get("type").and_then(Value::as_str) {
        Some("system") => {
            // The init handshake carries the CLI's own command registry —
            // built-ins, custom commands, plugins and skills alike.
            if value.get("subtype").and_then(Value::as_str) == Some("init")
                && let Some(commands) = value.get("slash_commands").and_then(Value::as_array)
            {
                let mut merged = state.commands.clone();
                for name in commands
                    .iter()
                    .filter_map(Value::as_str)
                    .map(|name| name.trim().trim_start_matches('/'))
                    .filter(|name| !name.is_empty())
                {
                    if !merged.iter().any(|command| command.name == name) {
                        merged.push(crate::model::ReportedCommand {
                            name: name.to_owned(),
                            ..Default::default()
                        });
                    }
                }
                if !merged.is_empty() {
                    state.commands = merged.clone();
                    let _ = events.send(DriverEvent::AvailableCommands(merged));
                }
            }
            let current_session = state.current_session_id.clone();
            handle_claude_system(
                value,
                current_session.as_deref().unwrap_or(session_id),
                events,
                state,
            );
        }
        Some("control_request") => {
            if handle_raku_mcp_message(value, events, commands, state) {
                return;
            }
            if value.pointer("/request/subtype").and_then(Value::as_str) == Some("elicitation") {
                begin_unprompted_turn(turn_active, state, events);
                request_elicitation(value, events, commands, state);
                return;
            }
            if value.pointer("/request/subtype").and_then(Value::as_str) == Some("can_use_tool") {
                begin_unprompted_turn(turn_active, state, events);
                if !request_plan_approval(value, events, state)
                    && !request_user_input(value, events, state)
                {
                    request_permission(value, events, commands, permission_policy, state);
                }
            }
        }
        Some("control_response") => {
            let Some(request_id) = value
                .pointer("/response/request_id")
                .or_else(|| value.get("request_id"))
                .and_then(Value::as_str)
            else {
                return;
            };
            if request_id == INITIALIZE_REQUEST_ID {
                if value.pointer("/response/subtype").and_then(Value::as_str) == Some("success")
                    && let Some(payload) = value.pointer("/response/response")
                {
                    if payload.get("commands").and_then(Value::as_array).is_some() {
                        publish_commands(payload, events, state);
                    }
                    if let Some(mode) = payload
                        .get("current_permission_mode")
                        .and_then(Value::as_str)
                    {
                        update_permission_mode(mode, events, state);
                    }
                    state.capabilities.extend(
                        payload
                            .get("capabilities")
                            .and_then(Value::as_array)
                            .into_iter()
                            .flatten()
                            .filter_map(Value::as_str)
                            .map(str::to_owned),
                    );
                    state.initialization = Some(payload.clone());
                }
                return;
            }
            if request_id == FLAG_SETTINGS_PROBE_ID || request_id.starts_with(EFFORT_REQUEST_PREFIX)
            {
                let success =
                    value.pointer("/response/subtype").and_then(Value::as_str) == Some("success");
                state
                    .supports_flag_settings
                    .store(success, Ordering::Release);
                let pending_effort = state.pending_effort_requests.lock().remove(request_id);
                if !success && request_id != FLAG_SETTINGS_PROBE_ID {
                    if let Some((previous, requested)) = pending_effort {
                        let mut desired = state.reasoning_effort.lock();
                        if *desired == requested {
                            *desired = previous.clone();
                        }
                        let mut applied = state.applied_effort.lock();
                        if *applied == requested {
                            *applied = previous;
                        }
                    }
                    let error = value
                        .pointer("/response/error")
                        .and_then(Value::as_str)
                        .map(str::to_owned)
                        .unwrap_or_else(|| tr!("errors.claude_effort_failed"));
                    let _ = events.send(DriverEvent::Error(error));
                }
                return;
            }
            if let Some(detail) = context_request_detail(request_id) {
                let event = if value.pointer("/response/subtype").and_then(Value::as_str)
                    == Some("success")
                    && let Some(payload) = value.pointer("/response/response")
                {
                    DriverEvent::ContextBreakdownUpdated(Box::new(
                        super::context_inspection::claude_breakdown(payload, detail),
                    ))
                } else {
                    DriverEvent::ContextBreakdownFailed(
                        value
                            .pointer("/response/error")
                            .and_then(Value::as_str)
                            .map(str::to_owned)
                            .unwrap_or_else(|| tr!("context_inspector.fetch_failed")),
                    )
                };
                let _ = events.send(event);
                return;
            }
            if request_id == TITLE_REQUEST_ID {
                if value.pointer("/response/subtype").and_then(Value::as_str) == Some("success")
                    && let Some(title) = value
                        .pointer("/response/response/title")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|title| !title.is_empty())
                    && state.last_auto_title.as_deref() != Some(title)
                {
                    state.last_auto_title = Some(title.to_owned());
                    let _ = events.send(DriverEvent::AutoTitleUpdated(Some(title.to_owned())));
                }
                return;
            }
            let Some(key) = state.pending_task_stops.lock().remove(request_id) else {
                return;
            };
            let subtype = value.pointer("/response/subtype").and_then(Value::as_str);
            let stop_status = value
                .pointer("/response/response/status")
                .or_else(|| value.pointer("/response/status"))
                .or_else(|| value.pointer("/response/response"))
                .and_then(Value::as_str);
            if subtype == Some("error") || matches!(stop_status, Some("not_found" | "not_running"))
            {
                if matches!(stop_status, Some("not_found" | "not_running")) {
                    state.live_tasks.remove(&key.provider_id);
                    if let Some(stop) = state.task_output_tails.0.remove(&key.provider_id) {
                        stop.store(true, Ordering::Release);
                    }
                }
                let message = value
                    .pointer("/response/error")
                    .or_else(|| value.pointer("/response/response/message"))
                    .and_then(Value::as_str)
                    .map(str::to_owned)
                    .unwrap_or_else(|| tr!("background.stop_not_running"));
                let _ = events.send(DriverEvent::BackgroundWork(
                    BackgroundWorkEvent::StopFailed { key, message },
                ));
            } else {
                state.live_tasks.remove(&key.provider_id);
                if let Some(stop) = state.task_output_tails.0.remove(&key.provider_id) {
                    stop.store(true, Ordering::Release);
                }
                let mut item = BackgroundWorkItem::new(
                    key.kind,
                    key.provider_id.clone(),
                    "",
                    BackgroundWorkStatus::Stopped,
                );
                item.key = key;
                item.background = true;
                let _ = events.send(DriverEvent::BackgroundWork(BackgroundWorkEvent::Upsert(
                    item,
                )));
            }
        }
        Some("stream_event") => {
            // A subagent's partial stream must not feed — or re-arm — the
            // main message; its transcript lands via the completed messages.
            if is_subagent_message(value) {
                return;
            }
            begin_unprompted_turn(turn_active, state, events);
            if let Some(item) = state.retry.settle(false) {
                let _ = events.send(DriverEvent::RichActivity(item));
            }
            let event = value.get("event").unwrap_or(&Value::Null);
            // Each assistant message re-arms the delta fallback.
            if event.get("type").and_then(Value::as_str) == Some("message_start") {
                state.saw_text_delta = false;
                state.saw_reasoning_delta = false;
            }
            let delta = event.get("delta").unwrap_or(&Value::Null);
            match delta.get("type").and_then(Value::as_str) {
                Some("text_delta") => {
                    if let Some(text) = delta
                        .get("text")
                        .and_then(Value::as_str)
                        .filter(|text| !text.is_empty())
                    {
                        state.saw_text_delta = true;
                        let _ = events.send(DriverEvent::TextDelta(text.to_owned()));
                    }
                }
                Some("thinking_delta") => {
                    if let Some(text) = delta
                        .get("thinking")
                        .and_then(Value::as_str)
                        .filter(|text| !text.is_empty())
                    {
                        state.saw_reasoning_delta = true;
                        let _ = events.send(DriverEvent::ReasoningDelta(text.to_owned()));
                    }
                }
                _ => {}
            }
        }
        Some("assistant") => {
            // A subagent message (a set `parent_tool_use_id`) runs in its own
            // context and belongs to its task's output pane, not this
            // session's transcript or usage meter.
            if is_subagent_message(value) {
                forward_subagent_transcript(value, events, state);
                return;
            }
            begin_unprompted_turn(turn_active, state, events);
            if value.get("aborted").and_then(Value::as_bool) == Some(true)
                && !state.replaying_output
            {
                let _ = events.send(DriverEvent::ExtensionNotice {
                    level: crate::model::NoticeLevel::Warning,
                    message: tr!("errors.claude_response_incomplete"),
                });
            }
            if let Some(usage) = value.pointer("/message/usage") {
                if let Some(model) = value.pointer("/message/model").and_then(Value::as_str) {
                    state.last_assistant_model = Some(model.to_owned());
                }
                if let Some(tokens) = super::support::claude_context_tokens(usage) {
                    let _ = events.send(DriverEvent::UsageUpdated {
                        context_tokens: Some(tokens),
                        context_window: None,
                    });
                }
            }
            let Some(content) = value.pointer("/message/content").and_then(Value::as_array) else {
                return;
            };
            for block in content {
                match block.get("type").and_then(Value::as_str) {
                    Some("text") if !state.saw_text_delta => {
                        if let Some(text) = block
                            .get("text")
                            .and_then(Value::as_str)
                            .filter(|text| !text.is_empty())
                        {
                            let _ = events.send(DriverEvent::TextDelta(text.to_owned()));
                        }
                    }
                    Some("thinking") if !state.saw_reasoning_delta => {
                        if let Some(text) = block
                            .get("thinking")
                            .and_then(Value::as_str)
                            .filter(|text| !text.is_empty())
                        {
                            let _ = events.send(DriverEvent::ReasoningDelta(text.to_owned()));
                        }
                    }
                    Some("tool_use")
                        if block.get("name").and_then(Value::as_str)
                            == Some(EXIT_PLAN_MODE_TOOL) =>
                    {
                        if let Some(id) = block.get("id").and_then(Value::as_str) {
                            state.hidden_tools.insert(id.to_owned());
                        }
                    }
                    Some("tool_use") => {
                        let id = block.get("id").and_then(Value::as_str).map(str::to_owned);
                        let wire_title = block
                            .get("name")
                            .and_then(Value::as_str)
                            .map(str::to_owned)
                            .unwrap_or_else(|| tr!("activity.tool"));
                        let kind = super::support::classify_tool(&wire_title);
                        // The Agent tool names its work in `description`;
                        // without this the row reads as a bare "Agent".
                        let title = activity::input_title(block.get("input"))
                            .or_else(|| {
                                (wire_title.eq_ignore_ascii_case("task")
                                    || wire_title.eq_ignore_ascii_case("agent"))
                                .then(|| {
                                    block
                                        .pointer("/input/description")
                                        .and_then(Value::as_str)
                                        .map(str::trim)
                                        .filter(|text| !text.is_empty())
                                        .map(str::to_owned)
                                })
                                .flatten()
                            })
                            .or_else(|| {
                                ClaudeTaskList::is_task_tool(&wire_title)
                                    .then(|| state.task_list.subject(block.get("input")))
                                    .flatten()
                            })
                            .unwrap_or_else(|| wire_title.clone());
                        if let Some(id) = &id
                            && ClaudeTaskList::is_task_tool(&wire_title)
                            && let Some(input) = block.get("input")
                        {
                            state.task_list.pending.insert(id.clone(), input.clone());
                        }
                        let mut item = activity::tool_activity(
                            id,
                            kind,
                            title,
                            block.get("input"),
                            None,
                            None,
                            false,
                            false,
                        )
                        .with_tool_name(block.get("name").and_then(Value::as_str));
                        // Extract skill_name directly from the raw input so
                        // large skill arguments truncated past the preview
                        // limit do not drop review-skill identity.
                        if item.tool_name.as_deref() == Some("Skill")
                            && item.skill_name.is_none()
                            && let Some(skill) =
                                block.pointer("/input/skill").and_then(Value::as_str)
                        {
                            item.skill_name = Some(skill.to_owned());
                        }
                        if let Some(id) = &item.source_id {
                            let command = block
                                .pointer("/input/command")
                                .and_then(Value::as_str)
                                .map(str::trim)
                                .filter(|command| !command.is_empty())
                                .map(str::to_owned);
                            state.tools.insert(
                                id.clone(),
                                PendingClaudeTool {
                                    kind,
                                    title: item.title.clone(),
                                    wire_name: wire_title,
                                    skill_name: item.skill_name.clone(),
                                    command,
                                },
                            );
                        }
                        // Generic activity previews truncate at 16k characters.
                        // Preserve complete JSON for the review sheet, even
                        // when the final assistant text is just a recap.
                        if item.is_review_report()
                            && !item.is_review_skill()
                            && let Some(input) = block.get("input")
                            && let Ok(json) = serde_json::to_string(input)
                            && json.len() <= MAX_REVIEW_BYTES
                        {
                            item.arguments = Some(json);
                        }
                        let _ = events.send(DriverEvent::RichActivity(item));
                    }
                    _ => {}
                }
            }
        }
        Some("user") => {
            // A subagent's tool results echo on the main channel too; its
            // transcript lives in the task's output pane, not here.
            if is_subagent_message(value) {
                return;
            }
            // `--replay-user-messages` echoes Raku's own prompts back; they are
            // an acknowledgement, not transcript content.
            if value.get("isReplay").and_then(Value::as_bool) == Some(true) {
                return;
            }
            let Some(content) = value.pointer("/message/content").and_then(Value::as_array) else {
                return;
            };
            for block in content {
                if block.get("type").and_then(Value::as_str) != Some("tool_result") {
                    continue;
                }
                let id = block
                    .get("tool_use_id")
                    .and_then(Value::as_str)
                    .map(str::to_owned);
                if id.as_ref().is_some_and(|id| state.hidden_tools.remove(id)) {
                    continue;
                }
                let PendingClaudeTool {
                    kind,
                    title,
                    wire_name,
                    skill_name,
                    ..
                } = id
                    .as_ref()
                    .and_then(|id| state.tools.remove(id))
                    .unwrap_or_else(|| PendingClaudeTool {
                        kind: ActivityKind::Tool,
                        title: "Tool".into(),
                        wire_name: String::new(),
                        skill_name: None,
                        command: None,
                    });
                let failed = block.get("is_error").and_then(Value::as_bool) == Some(true);
                // The result text of an edit is only a confirmation sentence.
                // The positioned hunks Claude actually applied ride alongside
                // it, so hand them over as the activity's source and the diff
                // lands in the transcript with real line numbers.
                let patch = (kind == ActivityKind::FileChange)
                    .then(|| value.get("tool_use_result"))
                    .flatten()
                    .filter(|result| !result.is_null());
                let plan_steps = id.as_deref().and_then(|id| {
                    state.task_list.settle(
                        id,
                        failed,
                        value.get("tool_use_result"),
                        state.current_session_id.as_deref().unwrap_or(session_id),
                    )
                });
                let mut item = activity::tool_activity(
                    id,
                    kind,
                    title,
                    None,
                    block.get("content"),
                    block.get("content"),
                    failed,
                    true,
                )
                .with_activity_source(patch)
                .with_tool_name(Some(&wire_name))
                .with_plan_steps(plan_steps.unwrap_or_default());
                item.skill_name = skill_name;
                // Forked code reviews return their findings in the result, not
                // the tool input. Keep the full array past the preview limit.
                if item.is_review_skill() && !failed {
                    let result = value
                        .get("tool_use_result")
                        .or_else(|| value.get("toolUseResult"));
                    let report = result
                        .filter(|r| {
                            r.get("commandName").and_then(Value::as_str)
                                == item.skill_name.as_deref()
                        })
                        .and_then(|r| r.get("result"))
                        .and_then(Value::as_str)
                        .filter(|text| !text.is_empty())
                        .map(str::to_owned)
                        .or_else(|| block.get("content").and_then(activity::extract_output_text));
                    if let Some(text) = report.filter(|text| text.len() <= MAX_REVIEW_BYTES) {
                        item.output = Some(text);
                    }
                }
                let _ = events.send(DriverEvent::RichActivity(item));
            }
        }
        Some("result") => {
            let current_session = state.current_session_id.clone();
            let session_id = current_session.as_deref().unwrap_or(session_id);
            let failure = result_failure(value);
            let failed = failure.is_some();
            state.reported_result_error.store(failed, Ordering::Release);
            if let Some(item) = state.retry.settle(failed) {
                let _ = events.send(DriverEvent::RichActivity(item));
            }
            let cancellation_requested = state.compaction_cancelled.swap(false, Ordering::AcqRel);
            let manual = state.manual_compaction.lock().take();
            let cancelled = cancellation_requested
                || manual
                    .as_ref()
                    .is_some_and(|item| item.status == CompactionStatus::Interrupted);
            let manual_result = manual.is_some();
            let result_text = value
                .get("result")
                .and_then(Value::as_str)
                .map(str::to_owned);
            if let Some(mut item) = manual {
                if !failed && !cancelled {
                    item.notice = result_text.clone();
                }
                state.compaction.current = Some(item);
                state.compaction.finish(
                    if cancelled {
                        CompactionStatus::Interrupted
                    } else if failed {
                        CompactionStatus::Failed
                    } else {
                        CompactionStatus::Unconfirmed
                    },
                    None,
                    (failed && !cancelled)
                        .then(|| result_text.clone())
                        .flatten(),
                    events,
                );
            }
            if (failed || cancelled)
                && state
                    .compaction
                    .current
                    .as_ref()
                    .is_some_and(|item| item.status == CompactionStatus::Running)
            {
                state.compaction.finish(
                    if cancelled {
                        CompactionStatus::Interrupted
                    } else {
                        CompactionStatus::Failed
                    },
                    None,
                    (!cancelled).then(|| result_text.clone()).flatten(),
                    events,
                );
            }
            if !failed
                && !cancelled
                && let Some(reason) = value.get("terminal_reason").and_then(Value::as_str)
                && !matches!(reason, "completed" | "background_requested")
            {
                let _ = events.send(DriverEvent::ExtensionNotice {
                    level: crate::model::NoticeLevel::Warning,
                    message: format!("Claude Code: {}", reason.replace('_', " ")),
                });
            }
            if failed
                && !manual_result
                && !cancelled
                && let Some(result) = failure
            {
                let _ = events.send(DriverEvent::Error(result));
            }
            // Ahead of TurnFinished, whose forced save should include it.
            if let Some(window) =
                context_window_from_result(value, state.last_assistant_model.as_deref())
            {
                let _ = events.send(DriverEvent::UsageUpdated {
                    context_tokens: None,
                    context_window: Some(window),
                });
            }
            if !*turn_active.lock() {
                state.turn_messages.clear();
                state.turn_message_ids.clear();
                return;
            }
            // Claude writes its generated title and rewind checkpoint to the
            // same native transcript as the turn settles. Read it once, ahead
            // of TurnFinished, so that event's forced save includes both.
            if let Ok(metadata) = crate::claude_session::session_metadata(session_id) {
                if let Some(title) = metadata.title
                    && state.last_auto_title.as_deref() != Some(title.as_str())
                {
                    state.last_auto_title = Some(title.clone());
                    let _ = events.send(DriverEvent::AutoTitleUpdated(Some(title)));
                }
                if let Some(message_id) = metadata.latest_message_id {
                    let _ = events.send(DriverEvent::Connected {
                        provider_cursor: Some(ProviderResumeCursor::Claude {
                            session_id: session_id.to_owned(),
                            resume_at: Some(message_id),
                        }),
                    });
                }
            }
            // "I'll report back when it finishes" is not the end of the turn
            // when a detached subagent is still running: the CLI wakes the
            // model once it settles, so the turn is parked and its wake
            // continues it. Background shell processes (like dev watchers or
            // servers) and monitors may run indefinitely, so they settle the
            // turn normally and still wake via an unprompted turn if they exit.
            if !failed && state.has_live_parking_task() {
                state.parked = true;
                let _ = events.send(DriverEvent::TurnParked);
                return;
            }
            state.parked = false;
            state.turn_messages.clear();
            state.turn_message_ids.clear();
            state.pending_permissions.lock().clear();
            state.pending_user_inputs.lock().clear();
            state.pending_plans.lock().clear();
            *turn_active.lock() = false;
            let completion_token = {
                let mut pred = state.prompt_prediction.lock();
                let user_initiated = std::mem::take(&mut pred.user_initiated_turn);
                if !failed && user_initiated {
                    pred.next_completion_token = pred.next_completion_token.saturating_add(1);
                    let token = pred.next_completion_token;
                    pred.armed_completion_token = Some(token);
                    Some(token)
                } else {
                    pred.armed_completion_token = None;
                    None
                }
            };
            let _ = events.send(DriverEvent::TurnFinished {
                success: !failed,
                summary: None,
                completion_token,
            });
        }
        Some("prompt_suggestion") => {
            let (armed, previous_prompt) = {
                let mut pred = state.prompt_prediction.lock();
                (
                    pred.armed_completion_token.take(),
                    pred.last_user_prompt.clone(),
                )
            };
            let Some(completion_token) = armed else {
                return;
            };
            let Some(raw) = value.get("suggestion").and_then(Value::as_str) else {
                return;
            };
            if let Some(text) =
                crate::composer_prediction::sanitize(raw, previous_prompt.as_deref())
            {
                let _ = events.send(DriverEvent::PromptSuggestionUpdated {
                    completion_token,
                    text: Some(text),
                });
            }
        }
        // Quota needles, not transcript content. Every model response carries
        // them, so the plan meter works even when the usage endpoint refuses
        // the CLI's credential.
        Some("rate_limit_event") => {
            if let Some(usage) = value
                .get("rate_limit_info")
                .and_then(crate::usage::claude_rate_limit_plan_usage)
            {
                let _ = events.send(DriverEvent::PlanUsageUpdated(usage));
            }
        }
        // `system` status/thinking-token notices are not transcript content.
        _ => {}
    }
}

/// Route Claude's `ExitPlanMode` approval to the plan prompt. The request is
/// never auto-approved, whatever the access mode: approving a plan is the
/// user's decision. Returns whether the request was a plan.
fn request_plan_approval(
    value: &Value,
    events: &impl DriverEventSink,
    state: &ClaudeStreamState,
) -> bool {
    let request = value.get("request").unwrap_or(&Value::Null);
    if request.get("tool_name").and_then(Value::as_str) != Some(EXIT_PLAN_MODE_TOOL) {
        return false;
    }
    let Some(request_id) = value.get("request_id").and_then(Value::as_str) else {
        return true;
    };
    let input = request.get("input").cloned().unwrap_or(Value::Null);
    if let Some(plan) = input
        .get("plan")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|plan| !plan.is_empty())
    {
        // The leading break keeps the plan its own paragraph after any text
        // the agent wrote before calling the tool.
        let _ = events.send(DriverEvent::TextDelta(format!("\n\n{plan}\n")));
    }
    state
        .pending_plans
        .lock()
        .insert(request_id.to_owned(), input);
    let _ = events.send(DriverEvent::PlanProposed {
        request_id: Some(request_id.to_owned()),
    });
    true
}

fn request_user_input(
    value: &Value,
    events: &impl DriverEventSink,
    state: &ClaudeStreamState,
) -> bool {
    let request = value.get("request").unwrap_or(&Value::Null);
    if request.get("tool_name").and_then(Value::as_str) != Some("AskUserQuestion") {
        return false;
    }
    let Some(request_id) = value.get("request_id").and_then(Value::as_str) else {
        return true;
    };
    let input = request.get("input").cloned().unwrap_or(Value::Null);
    let questions = input
        .get("questions")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .enumerate()
        .filter_map(|(index, question)| {
            let text = question
                .get("question")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .trim();
            if text.is_empty() {
                return None;
            }
            let options = question
                .get("options")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .filter_map(|option| {
                    let label = option.get("label").and_then(Value::as_str)?.trim();
                    (!label.is_empty()).then(|| UserInputOption {
                        label: label.to_owned(),
                        description: option
                            .get("description")
                            .and_then(Value::as_str)
                            .map(str::trim)
                            .filter(|description| !description.is_empty())
                            .map(str::to_owned),
                    })
                })
                .collect();
            Some(UserInputQuestion {
                // Claude's SDK resolves answers by the complete question text.
                id: text.to_owned(),
                header: question
                    .get("header")
                    .and_then(Value::as_str)
                    .filter(|header| !header.trim().is_empty())
                    .map(str::to_owned)
                    .unwrap_or_else(|| format!("Question {}", index + 1)),
                question: text.to_owned(),
                options,
                multi_select: question
                    .get("multiSelect")
                    .and_then(Value::as_bool)
                    .unwrap_or(false),
                fixed_options: false,
                placeholder: None,
                prefill: None,
                prefilled_selections: Vec::new(),
                external_url: None,
                optional: false,
                secret: false,
            })
        })
        .collect::<Vec<_>>();
    if questions.is_empty() {
        return true;
    }
    state
        .pending_user_inputs
        .lock()
        .insert(request_id.to_owned(), input);
    let _ = events.send(DriverEvent::UserInputRequested {
        request_id: request_id.to_owned(),
        questions,
        delivery: UserInputDelivery::Request,
    });
    true
}

fn request_permission(
    value: &Value,
    events: &impl DriverEventSink,
    commands: &Sender<CommandMessage>,
    policy: PermissionPolicy,
    state: &ClaudeStreamState,
) {
    let Some(request_id) = value.get("request_id").and_then(Value::as_str) else {
        return;
    };
    let request = value.get("request").unwrap_or(&Value::Null);
    let needs_human = [
        "requires_user_interaction",
        "requiresUserInteraction",
        "auto_mode_unchecked",
        "autoModeUnchecked",
        "default_to_no",
        "defaultToNo",
    ]
    .iter()
    .any(|key| request.get(key).and_then(Value::as_bool) == Some(true))
        || request
            .get("matched_ask_rule")
            .or_else(|| request.get("matchedAskRule"))
            .is_some_and(|rule| !rule.is_null() && rule.as_bool() != Some(false));
    match policy {
        PermissionPolicy::AutoApprove if !needs_human => {
            let _ = commands.send(CommandMessage::Respond {
                request_id: request_id.to_owned(),
                option_id: "allow".into(),
            });
            return;
        }
        _ => {}
    }

    let tool = request
        .get("display_name")
        .or_else(|| request.get("tool_name"))
        .and_then(Value::as_str)
        .map(str::to_owned)
        .unwrap_or_else(|| tr!("permission.a_tool"));
    // The agent says why it is asking; that reason is what the answer rests on.
    let detail = request
        .get("description")
        .and_then(Value::as_str)
        .map(str::to_owned)
        .or_else(|| {
            request
                .get("decision_reason")
                .and_then(Value::as_str)
                .map(str::to_owned)
        })
        .or_else(|| {
            request
                .get("blocked_path")
                .and_then(Value::as_str)
                .map(|path| tr!("permission.blocked_path", path = path))
        })
        .unwrap_or_else(|| tr!("permission.agent_wants_to_run", tool = tool.as_str()));
    let mut options = vec![
        PermissionOption {
            id: "allow".into(),
            label: tr!("permission.allow_once"),
            allow: true,
        },
        PermissionOption {
            id: "deny".into(),
            label: tr!("common.deny"),
            allow: false,
        },
    ];
    let updated_input = request.get("input").cloned().unwrap_or_else(|| json!({}));
    let mut responses = json!({
        "allow": {"behavior": "allow", "updatedInput": updated_input},
        "deny": {"behavior": "deny", "message": "The user denied this tool call."}
    });
    let suppressed = request
        .get("suppress_always_allow_rule")
        .or_else(|| request.get("suppressAlwaysAllowRule"))
        .and_then(Value::as_bool)
        == Some(true)
        || request
            .get("auto_mode_unchecked")
            .or_else(|| request.get("autoModeUnchecked"))
            .and_then(Value::as_bool)
            == Some(true);
    let suggestions = request
        .get("permission_suggestions")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter(|suggestion| {
            suggestion.is_object() && suggestion.get("type").and_then(Value::as_str).is_some()
        })
        .cloned()
        .collect::<Vec<_>>();
    if !suppressed && !suggestions.is_empty() {
        let session = suggestions
            .iter()
            .map(|suggestion| {
                let mut suggestion = suggestion.clone();
                suggestion["destination"] = json!("session");
                suggestion
            })
            .collect::<Vec<_>>();
        options.insert(
            1,
            PermissionOption {
                id: "allow_session".into(),
                label: tr!("permission.allow_for_session"),
                allow: true,
            },
        );
        responses["allow_session"] = json!({
            "behavior": "allow",
            "updatedInput": updated_input,
            "updatedPermissions": session
        });
        if suggestions.iter().any(|suggestion| {
            matches!(
                suggestion.get("destination").and_then(Value::as_str),
                Some("userSettings" | "projectSettings" | "localSettings")
            )
        }) {
            options.insert(
                2,
                PermissionOption {
                    id: "always_allow".into(),
                    label: tr!("permission.always_allow"),
                    allow: true,
                },
            );
            responses["always_allow"] = json!({
                "behavior": "allow",
                "updatedInput": updated_input,
                "updatedPermissions": suggestions
            });
        }
    }
    if request
        .get("default_to_no")
        .or_else(|| request.get("defaultToNo"))
        .and_then(Value::as_bool)
        == Some(true)
    {
        options.sort_by_key(|option| option.allow);
    }
    state
        .pending_permissions
        .lock()
        .insert(request_id.to_owned(), responses);
    let _ = events.send(DriverEvent::Permission {
        request_id: request_id.to_owned(),
        title: crate::model::strip_ansi(
            &request
                .get("title")
                .and_then(Value::as_str)
                .map(str::to_owned)
                .or_else(|| activity::input_title(request.get("input")))
                .unwrap_or_else(|| tr!("permission.run_tool", tool = tool.as_str())),
        ),
        detail: crate::model::strip_ansi(&detail),
        options,
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn streaming_command_requests_readable_reasoning_summary() {
        let mut command = Command::new("/usr/bin/true");
        configure_stream_command(
            &mut command,
            RuntimeMode::AutoAcceptEdits,
            false,
            super::super::USER_RUN_INSTRUCTIONS,
        );
        let arguments = command
            .get_args()
            .map(|argument| argument.to_string_lossy().into_owned())
            .collect::<Vec<_>>();

        assert!(
            arguments
                .windows(2)
                .any(|arguments| { arguments == ["--thinking-display", "summarized"] })
        );
    }

    #[test]
    fn a_read_only_side_chat_has_only_pre_approved_read_tools() {
        let mut command = Command::new("/usr/bin/true");
        configure_read_only_command(&mut command, super::super::SIDE_CHAT_INSTRUCTIONS, &[], &[]);
        let arguments = command
            .get_args()
            .map(|argument| argument.to_string_lossy().into_owned())
            .collect::<Vec<_>>();
        let has_pair = |flag: &str, value: &str| {
            arguments
                .windows(2)
                .any(|pair| pair[0] == flag && pair[1] == value)
        };
        assert!(has_pair("--tools", "Read,Grep,Glob,WebSearch,WebFetch"));
        assert!(has_pair(
            "--allowedTools",
            "Read,Grep,Glob,WebSearch,WebFetch"
        ));
        assert!(has_pair("--permission-mode", "dontAsk"));
        assert!(arguments.contains(&"--strict-mcp-config".to_owned()));
        assert!(arguments.contains(&"--disable-slash-commands".to_owned()));
        assert!(
            !arguments
                .iter()
                .any(|argument| argument.contains("skip-permissions"))
        );
        assert!(!arguments.contains(&"--permission-prompt-tool".to_owned()));

        let mut with_host = Command::new("/usr/bin/true");
        configure_read_only_command(
            &mut with_host,
            super::super::GROUP_MEMBER_READ_ONLY_INSTRUCTIONS,
            &[
                crate::model::HostToolKind::BrowserInspect,
                crate::model::HostToolKind::TerminalRead,
            ],
            &[],
        );
        let with_host_args = with_host
            .get_args()
            .map(|argument| argument.to_string_lossy().into_owned())
            .collect::<Vec<_>>();
        assert!(with_host_args.windows(2).any(|pair| {
            pair[0] == "--allowedTools"
                && pair[1]
                    == "Read,Grep,Glob,WebSearch,WebFetch,mcp__raku__browser_inspect,mcp__raku__terminal_read"
        }));
        assert!(with_host_args.contains(&"--mcp-config".to_owned()));
        assert!(with_host_args.contains(&"--strict-mcp-config".to_owned()));
    }

    #[test]
    fn a_full_access_session_can_still_launch_into_plan_mode() {
        let arguments = |mode, plan_mode| {
            let mut command = Command::new("/usr/bin/true");
            configure_stream_command(
                &mut command,
                mode,
                plan_mode,
                super::super::USER_RUN_INSTRUCTIONS,
            );
            command
                .get_args()
                .map(|argument| argument.to_string_lossy().into_owned())
                .collect::<Vec<_>>()
        };
        let planning = arguments(RuntimeMode::FullAccess, true);
        assert!(
            planning
                .windows(2)
                .any(|pair| pair == ["--permission-mode", "plan"])
        );
        // The forcing flag would override plan mode at launch.
        assert!(!planning.contains(&"--dangerously-skip-permissions".to_owned()));
        assert!(planning.contains(&"--allow-dangerously-skip-permissions".to_owned()));

        let building = arguments(RuntimeMode::FullAccess, false);
        assert!(
            building
                .windows(2)
                .any(|pair| pair == ["--permission-mode", "bypassPermissions"])
        );
        assert!(building.contains(&"--dangerously-skip-permissions".to_owned()));
    }

    fn harness() -> (
        DriverEventSender,
        crossbeam_channel::Receiver<DriverEvent>,
        Sender<CommandMessage>,
        crossbeam_channel::Receiver<CommandMessage>,
        Mutex<bool>,
        ClaudeStreamState,
    ) {
        let (events, event_rx) = crate::driver::test_event_channel();
        let (commands, command_rx) = unbounded();
        (
            events,
            event_rx,
            commands,
            command_rx,
            Mutex::new(true),
            ClaudeStreamState::default(),
        )
    }

    #[test]
    fn native_title_is_requested_once_for_new_interactive_sessions() {
        use crate::model::ProviderKind;
        use std::os::unix::fs::PermissionsExt as _;

        for (resume, expected_requests) in [(false, 1), (true, 0)] {
            let directory =
                std::env::temp_dir().join(format!("raku-claude-title-{}", Uuid::new_v4()));
            std::fs::create_dir_all(&directory).unwrap();
            let binary = directory.join("claude");
            std::fs::write(&binary, include_str!("fixtures/claude_title.sh")).unwrap();
            std::fs::set_permissions(&binary, std::fs::Permissions::from_mode(0o755)).unwrap();
            let (events, received) = crate::driver::test_event_channel();
            let driver = crate::driver::start_local(
                ProviderKind::Claude,
                DriverStartOptions {
                    binary,
                    cwd: directory.clone(),
                    mode: RuntimeMode::FullAccess,
                    plan_mode: false,
                    model: None,
                    reasoning_effort: None,
                    service_tier: None,
                    context_window: None,
                    agent_preset: None,
                    provider_cursor: resume.then(|| ProviderResumeCursor::Claude {
                        session_id: Uuid::new_v4().to_string(),
                        resume_at: None,
                    }),
                    read_only: false,
                    subagent: Default::default(),
                    host_tools: Default::default(),
                daemon_tools: Vec::new(),
                    custom_instructions: None,
                    composer_predictions_enabled: false,
                },
                events,
            )
            .unwrap();
            let mut titles = Vec::new();
            for prompt in ["/help", "请修复 Claude Code 的会话标题", "继续修复"] {
                driver.prompt(prompt.into());
                loop {
                    match received.recv_timeout(Duration::from_secs(5)).unwrap() {
                        DriverEvent::AutoTitleUpdated(Some(title)) => titles.push(title),
                        DriverEvent::TurnFinished { success, .. } => {
                            assert!(success);
                            break;
                        }
                        DriverEvent::Error(error) => panic!("unexpected driver error: {error}"),
                        _ => {}
                    }
                }
            }
            drop(driver);
            loop {
                match received.recv_timeout(Duration::from_secs(5)).unwrap() {
                    DriverEvent::AutoTitleUpdated(Some(title)) => titles.push(title),
                    DriverEvent::ProcessExited => break,
                    _ => {}
                }
            }
            let requests = std::fs::read_to_string(directory.join("requests.jsonl")).unwrap();
            let requests = requests
                .lines()
                .map(|line| serde_json::from_str::<Value>(line).unwrap())
                .collect::<Vec<_>>();
            let title_requests = requests
                .iter()
                .filter(|request| {
                    request.pointer("/request/subtype").and_then(Value::as_str)
                        == Some("generate_session_title")
                })
                .collect::<Vec<_>>();
            assert_eq!(title_requests.len(), expected_requests);
            assert_eq!(titles.len(), expected_requests);
            if let Some(request) = title_requests.first() {
                assert_eq!(request.pointer("/request/persist"), Some(&json!(true)));
                assert_eq!(
                    request.pointer("/request/description"),
                    requests
                        .iter()
                        .find(|request| request
                            .pointer("/message/content/0/text")
                            .and_then(Value::as_str)
                            .is_some_and(|text| text.contains("请修复")))
                        .and_then(|request| request.pointer("/message/content/0/text"))
                );
                assert!(
                    request
                        .pointer("/request/description")
                        .and_then(Value::as_str)
                        .unwrap()
                        .contains("Automatic session titles MUST use Chinese")
                );
                assert_eq!(titles, ["修复会话标题"]);
            }
            std::fs::remove_dir_all(directory).unwrap();
        }
    }

    #[test]
    fn native_title_responses_are_metadata_and_failures_are_silent() {
        let (events, received, commands, _command_rx, turn, mut state) = harness();
        for (request_id, response) in [
            ("unrelated", json!({"title":"Other title"})),
            (TITLE_REQUEST_ID, json!({"title":null})),
            (TITLE_REQUEST_ID, json!({"title":"  "})),
            (TITLE_REQUEST_ID, json!({"title":"  修复会话标题  "})),
            (TITLE_REQUEST_ID, json!({"title":"修复会话标题"})),
        ] {
            handle_message(
                &json!({"type":"control_response","response":{"subtype":"success","request_id":request_id,"response":response}}),
                "s",
                &events,
                &commands,
                &turn,
                PermissionPolicy::AutoApprove,
                &mut state,
            );
        }
        handle_message(
            &json!({"type":"control_response","response":{"subtype":"error","request_id":TITLE_REQUEST_ID,"error":"Unknown control request"}}),
            "s",
            &events,
            &commands,
            &turn,
            PermissionPolicy::AutoApprove,
            &mut state,
        );
        let records = received.try_iter().collect::<Vec<_>>();
        assert!(
            matches!(records.as_slice(), [DriverEvent::AutoTitleUpdated(Some(title))] if title == "修复会话标题")
        );
        assert!(*turn.lock(), "naming must not settle the user's turn");
        assert_eq!(state.last_auto_title.as_deref(), Some("修复会话标题"));
    }

    #[test]
    fn compaction_boundary_supplies_trigger_and_counts_without_inventing_summary() {
        let (events, received, _commands, _command_rx, _turn, mut state) = harness();
        handle_claude_system(
            &json!({"type":"system","subtype":"status","status":"compacting"}),
            "session",
            &events,
            &mut state,
        );
        handle_claude_system(
            &json!({"type":"system","subtype":"compact_boundary","uuid":"boundary","compact_metadata":{"trigger":"manual","pre_tokens":150000}}),
            "session",
            &events,
            &mut state,
        );
        let records = received
            .try_iter()
            .filter_map(|event| match event {
                DriverEvent::CompactionUpdated(item) => Some(item),
                _ => None,
            })
            .collect::<Vec<_>>();
        assert_eq!(records.len(), 2);
        assert_eq!(records[0].id, records[1].id);
        let final_record = &records[1];
        assert_eq!(final_record.trigger, Some(CompactionTrigger::Manual));
        assert_eq!(final_record.before_tokens, Some(150000));
        assert_eq!(final_record.status, CompactionStatus::Completed);
        assert!(final_record.summary.is_none());
        assert!(final_record.after_tokens.is_none());
    }

    #[test]
    fn manual_result_without_boundary_distinguishes_success_failure_and_cancellation() {
        for (failed, cancelled, status) in [
            (false, false, CompactionStatus::Unconfirmed),
            (true, false, CompactionStatus::Failed),
            (true, true, CompactionStatus::Interrupted),
            (false, true, CompactionStatus::Interrupted),
        ] {
            let (events, received, commands, _command_rx, turn, mut state) = harness();
            *turn.lock() = false;
            *state.manual_compaction.lock() = Some(ContextCompaction::new(
                "manual",
                Some(CompactionTrigger::Manual),
                1,
            ));
            state
                .compaction_cancelled
                .store(cancelled, Ordering::Release);
            handle_message(
                &json!({"type":"result", "is_error":failed, "result":"native explanation"}),
                "session",
                &events,
                &commands,
                &turn,
                PermissionPolicy::Ask,
                &mut state,
            );
            let records = received.try_iter().collect::<Vec<_>>();
            assert!(
                matches!(records.as_slice(), [DriverEvent::CompactionUpdated(item)] if item.status == status)
            );
            let item = state.compaction.current.as_ref().unwrap();
            assert_eq!(item.id, "manual");
            assert_eq!(
                item.error.as_deref(),
                (failed && !cancelled).then_some("native explanation")
            );
            assert_eq!(
                item.notice.as_deref(),
                (!failed && !cancelled).then_some("native explanation")
            );
            assert!(item.summary.is_none());
        }
    }

    #[test]
    fn locates_claudes_native_task_output_across_workspace_slugs() {
        let root = std::env::temp_dir().join(format!("raku-claude-output-test-{}", Uuid::new_v4()));
        let output = root
            .join("-Users-egoist-dev-raku")
            .join("session-live")
            .join("tasks")
            .join("task-live.output");
        std::fs::create_dir_all(output.parent().unwrap()).unwrap();
        std::fs::write(&output, "first\n").unwrap();

        assert_eq!(
            claude_task_output_path_in(&root, "session-live", "task-live"),
            Some(output)
        );
        assert_eq!(
            claude_task_output_path_in(&root, "session-live", "../escape"),
            None
        );
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn live_task_output_preserves_split_utf8() {
        let bytes = "first 界".as_bytes();
        let split = bytes.len() - 1;
        let mut pending = bytes[..split].to_vec();

        assert_eq!(
            drain_utf8_output(&mut pending, false).as_deref(),
            Some("first ")
        );
        pending.extend_from_slice(&bytes[split..]);
        assert_eq!(
            drain_utf8_output(&mut pending, false).as_deref(),
            Some("界")
        );
        assert!(pending.is_empty());
    }

    #[test]
    fn native_task_output_streams_before_completion() {
        let root = std::env::temp_dir().join(format!("raku-claude-tail-test-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&root).unwrap();
        let output = root.join("task.output");
        std::fs::write(&output, "first\n").unwrap();
        let (events, event_rx) = crate::driver::test_event_channel();
        let stop = Arc::new(AtomicBool::new(false));
        let key = BackgroundWorkKey::new(BackgroundWorkKind::Process, "task-live");
        let tail_stop = stop.clone();
        let tail = thread::spawn(move || {
            stream_claude_task_output(output, key, events, tail_stop);
        });

        assert!(matches!(
            event_rx.recv_timeout(Duration::from_secs(3)).unwrap(),
            DriverEvent::BackgroundWork(BackgroundWorkEvent::OutputDelta { delta, .. })
                if delta == "first\n"
        ));
        let mut file = std::fs::OpenOptions::new()
            .append(true)
            .open(root.join("task.output"))
            .unwrap();
        file.write_all("second 界\n".as_bytes()).unwrap();
        file.flush().unwrap();
        assert!(matches!(
            event_rx.recv_timeout(Duration::from_secs(3)).unwrap(),
            DriverEvent::BackgroundWork(BackgroundWorkEvent::OutputDelta { delta, .. })
                if delta == "second 界\n"
        ));

        stop.store(true, Ordering::Release);
        tail.join().unwrap();
        std::fs::remove_dir_all(root).unwrap();
    }

    /// Drives the real CLI through the actual driver, including a second turn
    /// on the same process — the whole point of the transport. Ignored by
    /// default: needs the CLI installed, credentials, and the network.
    #[test]
    fn the_in_process_server_lists_its_tool_and_surfaces_calls() {
        let (events, received) = crate::driver::test_event_channel();
        let (commands, command_rx) = unbounded();
        let state = ClaudeStreamState {
            subagent_agents: vec![crate::model::SubagentToolAgent {
                name: "explore".into(),
                description: "Search".into(),
            }],
            ..ClaudeStreamState::default()
        };
        let mcp = |request_id: &str, message: Value| {
            json!({"type": "control_request", "request_id": request_id, "request": {
                "subtype": "mcp_message", "server_name": "raku", "message": message}})
        };

        assert!(handle_raku_mcp_message(
            &mcp(
                "list-1",
                json!({"jsonrpc": "2.0", "id": 1, "method": "tools/list"})
            ),
            &events,
            &commands,
            &state,
        ));
        let Ok(CommandMessage::Raw(reply)) = command_rx.try_recv() else {
            panic!("tools/list is answered");
        };
        let tool = &reply["response"]["response"]["mcp_response"]["result"]["tools"][0];
        assert_eq!(reply["response"]["request_id"], "list-1");
        assert_eq!(tool["name"], "subagent");
        assert_eq!(tool["_meta"]["anthropic/alwaysLoad"], true);
        assert_eq!(tool["annotations"]["readOnlyHint"], true);
        assert!(
            tool["description"]
                .as_str()
                .unwrap()
                .contains("- explore: Search")
        );
        let Ok(DriverEvent::RakuToolsUpdated(record)) = received.try_recv() else {
            panic!("the exact tools/list response must be recorded");
        };
        assert_eq!(record.definitions.unwrap()[0], *tool);
        assert_eq!(record.subagents, state.subagent_agents);

        assert!(handle_raku_mcp_message(
            &mcp(
                "call-1",
                json!({"jsonrpc": "2.0", "id": 7, "method": "tools/call", "params": {
                "name": "subagent",
                "arguments": {"agent": "explore", "description": "Find it", "prompt": "Find foo."},
                "_meta": {"claudecode/toolUseId": "toolu_1", "progressToken": 7}}})
            ),
            &events,
            &commands,
            &state,
        ));
        let Ok(DriverEvent::SubagentRequested(request)) = received.try_recv() else {
            panic!("tools/call becomes a subagent request");
        };
        assert_eq!(request.request_id, "call-1");
        assert_eq!(request.call_id.as_deref(), Some("toolu_1"));
        assert_eq!(request.prompt, "Find foo.");
        assert_eq!(state.subagent_calls.lock().get("call-1"), Some(&json!(7)));

        // Host-only server omits `subagent` and serves enabled host tools.
        let host_only = ClaudeStreamState {
            enabled_host_tools: vec![
                crate::model::HostToolKind::BrowserInspect,
                crate::model::HostToolKind::BrowserAct,
            ],
            ..ClaudeStreamState::default()
        };
        assert!(handle_raku_mcp_message(
            &mcp(
                "list-host",
                json!({"jsonrpc": "2.0", "id": 2, "method": "tools/list"})
            ),
            &events,
            &commands,
            &host_only,
        ));
        let Ok(CommandMessage::Raw(host_reply)) = command_rx.try_recv() else {
            panic!("tools/list for host tools answered");
        };
        let host_defs = host_reply["response"]["response"]["mcp_response"]["result"]["tools"]
            .as_array()
            .unwrap();
        assert_eq!(host_defs.len(), 2);
        assert_eq!(host_defs[0]["name"], "browser_inspect");
        assert_eq!(host_defs[0]["annotations"]["readOnlyHint"], true);
        assert_eq!(host_defs[1]["name"], "browser_act");
        assert_eq!(host_defs[1]["annotations"]["readOnlyHint"], false);
        let _ = received.try_recv();

        assert!(handle_raku_mcp_message(
            &mcp(
                "call-host-1",
                json!({"jsonrpc": "2.0", "id": 9, "method": "tools/call", "params": {
                "name": "browser_inspect",
                "arguments": {"action": "list"},
                "_meta": {"claudecode/toolUseId": "toolu_host_1"}}})
            ),
            &events,
            &commands,
            &host_only,
        ));
        let Ok(DriverEvent::HostToolRequested(ht_req)) = received.try_recv() else {
            panic!("expected HostToolRequested");
        };
        assert_eq!(ht_req.request_id, "call-host-1");
        assert_eq!(ht_req.call_id.as_deref(), Some("toolu_host_1"));
        assert_eq!(ht_req.tool, crate::model::HostToolKind::BrowserInspect);
        assert_eq!(
            host_only.host_tool_calls.lock().get("call-host-1"),
            Some(&json!(9))
        );

        // Daemon tool `history` is listed read-only and dispatches `DaemonToolRequested`.
        let daemon_only = ClaudeStreamState {
            enabled_daemon_tools: vec![crate::model::DaemonToolKind::History],
            ..ClaudeStreamState::default()
        };
        assert!(handle_raku_mcp_message(
            &mcp(
                "list-daemon",
                json!({"jsonrpc": "2.0", "id": 10, "method": "tools/list"})
            ),
            &events,
            &commands,
            &daemon_only,
        ));
        let Ok(CommandMessage::Raw(daemon_reply)) = command_rx.try_recv() else {
            panic!("tools/list for daemon tools answered");
        };
        let daemon_defs = daemon_reply["response"]["response"]["mcp_response"]["result"]["tools"]
            .as_array()
            .unwrap();
        assert_eq!(daemon_defs.len(), 1);
        assert_eq!(daemon_defs[0]["name"], "session_history");
        assert_eq!(daemon_defs[0]["annotations"]["readOnlyHint"], true);
        let _ = received.try_recv();

        assert!(handle_raku_mcp_message(
            &mcp(
                "call-daemon-1",
                json!({"jsonrpc": "2.0", "id": 11, "method": "tools/call", "params": {
                "name": "session_history",
                "arguments": {"action": "overview"},
                "_meta": {"claudecode/toolUseId": "toolu_hist_1"}}})
            ),
            &events,
            &commands,
            &daemon_only,
        ));
        let Ok(DriverEvent::DaemonToolRequested(dt_req)) = received.try_recv() else {
            panic!("expected DaemonToolRequested");
        };
        assert_eq!(dt_req.request_id, "call-daemon-1");
        assert_eq!(dt_req.call_id.as_deref(), Some("toolu_hist_1"));
        assert_eq!(dt_req.tool, crate::model::DaemonToolKind::History);
        assert_eq!(
            daemon_only.host_tool_calls.lock().get("call-daemon-1"),
            Some(&json!(11))
        );

        // Another server's messages are not Raku's.
        assert!(!handle_raku_mcp_message(
            &json!({"type": "control_request", "request_id": "x", "request": {
                "subtype": "mcp_message", "server_name": "other", "message": {}}}),
            &events,
            &commands,
            &state,
        ));
    }

    /// One real delegation through Raku's in-process MCP server: the model
    /// calls `subagent`, the driver surfaces it with its tool use id, and the
    /// answer reaches the model.
    #[test]
    #[ignore = "requires an installed, authenticated claude"]
    fn claude_subagent_call_through_the_in_process_server() {
        let binary =
            crate::command_env::find_executable("claude").expect("claude is not installed");
        let (events, event_rx) = crate::driver::test_event_channel();
        let driver = ClaudeDriver::start(
            DriverStartOptions {
                binary,
                cwd: std::env::temp_dir(),
                mode: RuntimeMode::Ask,
                plan_mode: false,
                model: Some("claude-haiku-4-5-20251001".into()),
                reasoning_effort: None,
                service_tier: None,
                context_window: None,
                agent_preset: None,
                provider_cursor: None,
                read_only: false,
                subagent: crate::model::SubagentLaunch {
                    agents: vec![crate::model::SubagentToolAgent {
                        name: "explore".into(),
                        description: "Answers questions about the project.".into(),
                    }],
                    child: false,
                    delegates: true,
                    ..Default::default()
                },
                host_tools: Default::default(),
                daemon_tools: Vec::new(),
                custom_instructions: None,
                composer_predictions_enabled: false,
            },
            events,
        )
        .expect("the streaming session should start");
        driver.prompt(
            "@explore what is the project's codename? Delegate exactly once, then reply with \
             only the codename."
                .into(),
        );
        let mut requested = None;
        let mut reply = String::new();
        let mut finished = false;
        while let Ok(event) = event_rx.recv_timeout(std::time::Duration::from_secs(180)) {
            match event {
                DriverEvent::SubagentRequested(request) => {
                    assert_eq!(request.agent, "explore");
                    driver.respond_subagent(
                        request.request_id.clone(),
                        crate::model::subagent_result(
                            None,
                            crate::model::SubagentOutcome::Completed,
                            "The project's codename is BLUEHERON.",
                        ),
                    );
                    requested = Some(request);
                }
                // Supervised mode would ask for any tool not pre-approved.
                DriverEvent::Permission { title, detail, .. } => {
                    panic!("the subagent tool should be pre-approved, but asked: {title} {detail}")
                }
                DriverEvent::TextDelta(text) => reply.push_str(&text),
                DriverEvent::TurnFinished { success, .. } => {
                    assert!(success, "Claude should finish the delegating turn");
                    finished = true;
                    break;
                }
                DriverEvent::Error(error) => panic!("Claude reported: {error}"),
                _ => {}
            }
        }
        assert!(finished, "Claude never settled the delegating turn");
        let request = requested.expect("Claude never called the subagent tool");
        assert!(
            request
                .call_id
                .as_deref()
                .is_some_and(|id| id.starts_with("toolu_")),
            "the call carries its tool use id: {:?}",
            request.call_id
        );
        assert!(
            reply.contains("BLUEHERON"),
            "the reply used the result: {reply}"
        );
    }

    /// Two `subagent` calls in one message must both reach Raku before either
    /// is answered; Claude Code serializes MCP tools that are not read-only.
    #[test]
    #[ignore = "requires an installed, authenticated claude"]
    fn claude_runs_parallel_subagent_calls_at_once() {
        let binary =
            crate::command_env::find_executable("claude").expect("claude is not installed");
        let (events, event_rx) = crate::driver::test_event_channel();
        let driver = ClaudeDriver::start(
            DriverStartOptions {
                binary,
                cwd: std::env::temp_dir(),
                mode: RuntimeMode::Ask,
                plan_mode: false,
                model: Some("claude-haiku-4-5-20251001".into()),
                reasoning_effort: None,
                service_tier: None,
                context_window: None,
                agent_preset: None,
                provider_cursor: None,
                read_only: false,
                subagent: crate::model::SubagentLaunch {
                    agents: vec![
                        crate::model::SubagentToolAgent {
                            name: "alpha".into(),
                            description: "Knows the first codename.".into(),
                        },
                        crate::model::SubagentToolAgent {
                            name: "beta".into(),
                            description: "Knows the second codename.".into(),
                        },
                    ],
                    child: false,
                    delegates: true,
                    ..Default::default()
                },
                host_tools: Default::default(),
                daemon_tools: Vec::new(),
                custom_instructions: None,
                composer_predictions_enabled: false,
            },
            events,
        )
        .expect("the streaming session should start");
        driver.prompt(
            "Ask @alpha and @beta for their codename. Make both subagent calls in the same \
             message, in parallel, then reply with both codenames."
                .into(),
        );
        // Answering only once both calls are in would hang a serialized run.
        let mut held = Vec::new();
        let mut finished = false;
        while let Ok(event) = event_rx.recv_timeout(std::time::Duration::from_secs(120)) {
            match event {
                DriverEvent::SubagentRequested(request) => {
                    held.push(request);
                    if held.len() == 2 {
                        for request in &held {
                            driver.respond_subagent(
                                request.request_id.clone(),
                                crate::model::subagent_result(
                                    None,
                                    crate::model::SubagentOutcome::Completed,
                                    &format!("{}'s codename is HERON.", request.agent),
                                ),
                            );
                        }
                    }
                }
                DriverEvent::TurnFinished { .. } => {
                    finished = true;
                    break;
                }
                DriverEvent::Error(error) => panic!("Claude reported: {error}"),
                _ => {}
            }
        }
        assert!(
            finished && held.len() == 2,
            "the second call never arrived while the first was held: {} seen",
            held.len()
        );
    }

    #[test]
    #[ignore = "requires an installed, authenticated claude"]
    fn claude_streaming_session_against_the_real_cli() {
        let binary =
            crate::command_env::find_executable("claude").expect("claude is not installed");
        let (events, event_rx) = crate::driver::test_event_channel();
        let driver = ClaudeDriver::start(
            DriverStartOptions {
                binary,
                cwd: std::env::temp_dir(),
                mode: RuntimeMode::FullAccess,
                plan_mode: false,
                model: None,
                reasoning_effort: None,
                service_tier: None,
                context_window: None,
                agent_preset: None,
                provider_cursor: None,
                read_only: false,
                subagent: Default::default(),
                host_tools: Default::default(),
                daemon_tools: Vec::new(),
                custom_instructions: None,
                composer_predictions_enabled: false,
            },
            events,
        )
        .expect("the streaming session should start");

        assert!(matches!(
            event_rx
                .recv_timeout(std::time::Duration::from_secs(30))
                .expect("the driver should report its session"),
            DriverEvent::Connected {
                provider_cursor: Some(ProviderResumeCursor::Claude { .. })
            }
        ));

        let collect = |driver: &ClaudeDriver, prompt: &str| -> String {
            driver.prompt(prompt.to_owned());
            let mut text = String::new();
            while let Ok(event) = event_rx.recv_timeout(std::time::Duration::from_secs(180)) {
                match event {
                    DriverEvent::TextDelta(delta) => text.push_str(&delta),
                    DriverEvent::TurnFinished { success, .. } => {
                        assert!(success, "the turn should settle successfully");
                        return text;
                    }
                    DriverEvent::Error(error) => panic!("the CLI reported: {error}"),
                    _ => {}
                }
            }
            panic!("the turn never settled");
        };

        let first = collect(&driver, "Reply with exactly: BANANA. Use no tools.");
        assert!(first.contains("BANANA"), "expected a reply, got {first:?}");

        // The second turn proves one process is serving the conversation and
        // kept its context — a per-turn spawn could not answer this.
        let second = collect(
            &driver,
            "What word did I just ask you to reply with? Answer with that word only.",
        );
        assert!(
            second.contains("BANANA"),
            "the session should retain context across turns, got {second:?}"
        );
    }

    /// Proves steering through the actual driver: the message injected while
    /// the Bash tool sleeps lands inside the same turn — one SteerAccepted,
    /// one TurnFinished, and a reply that honors both instructions. Ignored by
    /// default: needs the CLI installed, credentials, and the network.
    #[test]
    #[ignore = "requires an installed, authenticated claude"]
    fn claude_steering_folds_a_mid_turn_message_into_the_running_turn() {
        let binary =
            crate::command_env::find_executable("claude").expect("claude is not installed");
        let (events, event_rx) = crate::driver::test_event_channel();
        let driver = ClaudeDriver::start(
            DriverStartOptions {
                binary,
                cwd: std::env::temp_dir(),
                mode: RuntimeMode::FullAccess,
                plan_mode: false,
                model: Some("claude-haiku-4-5-20251001".into()),
                reasoning_effort: None,
                service_tier: None,
                context_window: None,
                agent_preset: None,
                provider_cursor: None,
                read_only: false,
                subagent: Default::default(),
                host_tools: Default::default(),
                daemon_tools: Vec::new(),
                custom_instructions: None,
                composer_predictions_enabled: false,
            },
            events,
        )
        .expect("the streaming session should start");

        driver.prompt(
            "Use the Bash tool to run exactly `sleep 6` (nothing else). \
             After the command completes, reply with exactly: FIRST DONE"
                .into(),
        );

        let mut text = String::new();
        let mut steered = false;
        let mut steer_accepted = false;
        let mut turns_finished = 0;
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(180);
        while std::time::Instant::now() < deadline {
            let Ok(event) = event_rx.recv_timeout(std::time::Duration::from_secs(5)) else {
                // Quiet after the turn settled means no second turn is coming.
                if turns_finished == 1 {
                    break;
                }
                continue;
            };
            match event {
                DriverEvent::RichActivity(item) if !steered && !item.complete => {
                    // The tool is running: the turn is unambiguously live.
                    steered = true;
                    driver.steer(
                        "ADDITIONAL INSTRUCTION: end your very next reply \
                         with the word BANANA."
                            .into(),
                    );
                }
                DriverEvent::SteerAccepted { message } => {
                    assert!(message.contains("BANANA"));
                    steer_accepted = true;
                }
                DriverEvent::SteerRejected { reason, .. } => {
                    panic!("the steer should be accepted, got rejection: {reason}");
                }
                DriverEvent::TextDelta(delta) => text.push_str(&delta),
                DriverEvent::TurnFinished { success, .. } => {
                    assert!(success, "the turn should settle successfully");
                    turns_finished += 1;
                }
                DriverEvent::Error(error) => panic!("the CLI reported: {error}"),
                _ => {}
            }
        }

        assert!(steered, "the probe never saw the tool start");
        assert!(steer_accepted, "the driver should acknowledge the steer");
        assert_eq!(
            turns_finished, 1,
            "a steered message must not settle a second turn"
        );
        assert!(
            text.contains("BANANA"),
            "the steered instruction should shape the same turn's reply, got {text:?}"
        );
    }

    #[test]
    fn steering_is_advertised_and_rides_the_command_channel() {
        let (commands, command_rx) = unbounded();
        let driver = ClaudeDriver {
            commands,
            pending_user_inputs: Arc::new(Mutex::new(HashMap::new())),
            pending_plans: Default::default(),
            subagent_calls: Default::default(),
            host_tool_calls: Default::default(),
            permission: Default::default(),
            reasoning_effort: Default::default(),
            supports_flag_settings: Default::default(),
            pending_permissions: Default::default(),
            next_context_request: Default::default(),
        };

        assert!(driver.capabilities().steer);
        driver.steer("Focus on the failing tests first".into());
        match command_rx.try_recv() {
            Ok(CommandMessage::Steer(text)) => {
                assert_eq!(text, "Focus on the failing tests first");
            }
            Ok(_) => panic!("expected a steer command"),
            Err(_) => panic!("no command was sent"),
        }
    }

    #[test]
    fn stop_task_uses_claudes_native_control_request() {
        assert_eq!(
            stop_task_request(7, "agent-42"),
            json!({
                "type": "control_request",
                "request_id": "raku-7",
                "request": {"subtype": "stop_task", "task_id": "agent-42"}
            })
        );
    }

    #[test]
    fn stop_task_control_errors_restore_the_live_item() {
        let (events, event_rx, commands, _command_rx, turn, mut state) = harness();
        let key = BackgroundWorkKey::new(BackgroundWorkKind::Subagent, "agent-42");
        state
            .pending_task_stops
            .lock()
            .insert("raku-8".into(), key.clone());
        handle_message(
            &json!({
                "type": "control_response",
                "response": {
                    "subtype": "success",
                    "request_id": "raku-8",
                    "response": {"status": "not_running"}
                }
            }),
            "s",
            &events,
            &commands,
            &turn,
            PermissionPolicy::AutoApprove,
            &mut state,
        );
        assert!(matches!(
            event_rx.try_recv(),
            Ok(DriverEvent::BackgroundWork(BackgroundWorkEvent::StopFailed {
                key: failed_key,
                ..
            })) if failed_key == key
        ));
    }

    #[test]
    fn background_bash_task_keeps_its_originating_command() {
        let (events, event_rx, commands, _command_rx, turn, mut state) = harness();
        handle_message(
            &json!({
                "type": "assistant",
                "message": {"content": [{
                    "type": "tool_use",
                    "id": "toolu-bash",
                    "name": "Bash",
                    "input": {
                        "command": "cargo check && cargo test --bin raku",
                        "description": "Type-check and run full suite"
                    }
                }]}
            }),
            "s",
            &events,
            &commands,
            &turn,
            PermissionPolicy::AutoApprove,
            &mut state,
        );
        assert!(matches!(
            event_rx.try_recv(),
            Ok(DriverEvent::RichActivity(_))
        ));

        handle_message(
            &json!({
                "type": "system",
                "subtype": "task_started",
                "task_id": "bash-42",
                "tool_use_id": "toolu-bash",
                "task_type": "local_bash",
                "description": "Type-check and run full suite",
                "is_backgrounded": true
            }),
            "s",
            &events,
            &commands,
            &turn,
            PermissionPolicy::AutoApprove,
            &mut state,
        );
        let DriverEvent::BackgroundWork(BackgroundWorkEvent::Upsert(started)) =
            event_rx.try_recv().unwrap()
        else {
            panic!("task_started should surface a background item");
        };
        assert_eq!(started.key.kind, BackgroundWorkKind::Process);
        assert_eq!(
            started.command.as_deref(),
            Some("cargo check && cargo test --bin raku")
        );
    }

    #[test]
    fn task_lifecycle_surfaces_subagents_independently_of_the_turn() {
        let (events, event_rx, commands, _command_rx, turn, mut state) = harness();
        let tool = json!({
            "type": "assistant",
            "message": {"content": [{
                "type": "tool_use",
                "id": "toolu-agent",
                "name": "Task",
                "input": {"description": "Inspect the parser"}
            }]}
        });
        handle_message(
            &tool,
            "s",
            &events,
            &commands,
            &turn,
            PermissionPolicy::AutoApprove,
            &mut state,
        );
        let _ = event_rx.try_recv().unwrap();

        handle_message(
            &json!({
                "type": "system",
                "subtype": "task_started",
                "task_id": "agent-42",
                "tool_use_id": "toolu-agent",
                "task_type": "local_agent",
                "subagent_type": "Explore",
                "description": "Inspect the parser"
            }),
            "s",
            &events,
            &commands,
            &turn,
            PermissionPolicy::AutoApprove,
            &mut state,
        );
        let DriverEvent::BackgroundWork(BackgroundWorkEvent::Upsert(started)) =
            event_rx.try_recv().unwrap()
        else {
            panic!("task_started should surface a background item");
        };
        assert_eq!(started.key.kind, BackgroundWorkKind::Subagent);
        assert_eq!(started.key.provider_id, "agent-42");
        assert_eq!(started.origin_activity_id.as_deref(), Some("toolu-agent"));
        assert_eq!(started.status, BackgroundWorkStatus::Running);

        handle_message(
            &json!({
                "type": "system",
                "subtype": "task_updated",
                "task_id": "agent-42",
                "patch": {"status": "completed"}
            }),
            "s",
            &events,
            &commands,
            &turn,
            PermissionPolicy::AutoApprove,
            &mut state,
        );
        let DriverEvent::BackgroundWork(BackgroundWorkEvent::Upsert(completed)) =
            event_rx.try_recv().unwrap()
        else {
            panic!("task_updated should settle the background item");
        };
        assert_eq!(completed.key.kind, BackgroundWorkKind::Subagent);
        assert_eq!(completed.status, BackgroundWorkStatus::Completed);
    }

    /// Wire shapes read off CLI 2.1.226: progress events reuse `description`
    /// for the agent's current activity line, and the settle notification's
    /// `summary` is the whole final report. Neither may retitle the task —
    /// the activity line is the detail row, the report is the output pane.
    #[test]
    fn task_progress_and_final_report_never_retitle_the_task() {
        let (events, event_rx, commands, _command_rx, turn, mut state) = harness();
        handle_message(
            &json!({
                "type": "system",
                "subtype": "task_started",
                "task_id": "agent-42",
                "tool_use_id": "toolu-agent",
                "task_type": "local_agent",
                "subagent_type": "Explore",
                "description": "Map right panel + UI stack",
                "prompt": "Dig through src/app/right_panel.rs and report the stack."
            }),
            "s",
            &events,
            &commands,
            &turn,
            PermissionPolicy::AutoApprove,
            &mut state,
        );
        let DriverEvent::BackgroundWork(BackgroundWorkEvent::Upsert(started)) =
            event_rx.try_recv().unwrap()
        else {
            panic!("task_started should surface a background item");
        };
        assert_eq!(started.title, "Map right panel + UI stack");
        assert_eq!(
            started.command.as_deref(),
            Some("Dig through src/app/right_panel.rs and report the stack."),
            "the launch prompt should ride into the detail surface"
        );

        handle_message(
            &json!({
                "type": "system",
                "subtype": "task_progress",
                "task_id": "agent-42",
                "tool_use_id": "toolu-agent",
                "description": "Running Terminal/Browser entity patterns",
                "subagent_type": "Explore",
                "last_tool_name": "Bash",
                "usage": {"total_tokens": 900, "tool_uses": 12, "duration_ms": 61_000}
            }),
            "s",
            &events,
            &commands,
            &turn,
            PermissionPolicy::AutoApprove,
            &mut state,
        );
        let DriverEvent::BackgroundWork(BackgroundWorkEvent::Upsert(progress)) =
            event_rx.try_recv().unwrap()
        else {
            panic!("task_progress should update the background item");
        };
        assert!(
            progress.title.is_empty(),
            "the activity line must not replace the stored title, got {:?}",
            progress.title
        );
        assert_eq!(
            progress.detail.as_deref(),
            Some("Running Terminal/Browser entity patterns")
        );

        handle_message(
            &json!({
                "type": "system",
                "subtype": "task_notification",
                "task_id": "agent-42",
                "tool_use_id": "toolu-agent",
                "status": "completed",
                "output_file": "",
                "summary": "I have a complete map.\n\n# Raku Right Panel\nDetails…"
            }),
            "s",
            &events,
            &commands,
            &turn,
            PermissionPolicy::AutoApprove,
            &mut state,
        );
        let DriverEvent::BackgroundWork(BackgroundWorkEvent::Upsert(settled)) =
            event_rx.try_recv().unwrap()
        else {
            panic!("task_notification should settle the background item");
        };
        assert_eq!(settled.status, BackgroundWorkStatus::Completed);
        assert!(
            settled.title.is_empty(),
            "the report must not become the title"
        );
        assert!(
            settled.detail.is_none(),
            "the report must not become the detail row"
        );
        assert_eq!(
            settled.output.as_deref(),
            Some("I have a complete map.\n\n# Raku Right Panel\nDetails…"),
            "the final report belongs in the output pane"
        );
    }

    #[test]
    fn subagent_messages_stream_into_the_tasks_output_pane() {
        let (events, event_rx, commands, _command_rx, turn, mut state) = harness();
        handle_message(
            &json!({
                "type": "system",
                "subtype": "task_started",
                "task_id": "agent-42",
                "tool_use_id": "toolu-agent",
                "task_type": "local_agent",
                "description": "Map right panel + UI stack"
            }),
            "s",
            &events,
            &commands,
            &turn,
            PermissionPolicy::AutoApprove,
            &mut state,
        );
        let _ = event_rx.try_recv().unwrap();

        // The subagent's own turn: narrative text, a tool call, its result.
        handle_message(
            &json!({"type": "assistant", "parent_tool_use_id": "toolu-agent", "message": {
                "usage": {"input_tokens": 999_999, "output_tokens": 1},
                "content": [
                    {"type": "text", "text": "Scanning the panel."},
                    {"type": "tool_use", "id": "toolu-sub-1", "name": "Bash",
                     "input": {"command": "rg overlay src"}}
                ]
            }}),
            "s",
            &events,
            &commands,
            &turn,
            PermissionPolicy::AutoApprove,
            &mut state,
        );
        handle_message(
            &json!({"type": "user", "parent_tool_use_id": "toolu-agent", "message": {
                "content": [{"type": "tool_result", "tool_use_id": "toolu-sub-1", "content": "hits"}]
            }}),
            "s",
            &events,
            &commands,
            &turn,
            PermissionPolicy::AutoApprove,
            &mut state,
        );
        let mut seen = Vec::new();
        while let Ok(event) = event_rx.try_recv() {
            seen.push(event);
        }
        assert_eq!(
            seen.len(),
            1,
            "subagent content must not reach the transcript or usage meter"
        );
        let DriverEvent::BackgroundWork(BackgroundWorkEvent::OutputDelta { key, delta }) = &seen[0]
        else {
            panic!("the subagent message should stream into its task output");
        };
        assert_eq!(key.provider_id, "agent-42");
        assert_eq!(key.kind, BackgroundWorkKind::Subagent);
        assert_eq!(delta, "Scanning the panel.\n\n› Bash · rg overlay src\n");

        // The settle notification's summary would duplicate the streamed
        // transcript; the pane keeps what it already has.
        handle_message(
            &json!({
                "type": "system",
                "subtype": "task_notification",
                "task_id": "agent-42",
                "status": "completed",
                "summary": "Scanning the panel."
            }),
            "s",
            &events,
            &commands,
            &turn,
            PermissionPolicy::AutoApprove,
            &mut state,
        );
        let DriverEvent::BackgroundWork(BackgroundWorkEvent::Upsert(settled)) =
            event_rx.try_recv().unwrap()
        else {
            panic!("task_notification should settle the background item");
        };
        assert!(settled.output.is_none());
    }

    #[test]
    fn subagent_partials_do_not_rearm_the_main_delta_fallback() {
        let (events, event_rx, commands, _command_rx, turn, mut state) = harness();
        let wire = [
            json!({"type":"stream_event","event":{"type":"message_start","message":{"role":"assistant"}}}),
            json!({"type":"stream_event","event":{"type":"content_block_delta","delta":{"type":"text_delta","text":"Hello"}}}),
            // A concurrent subagent's partial stream interleaves mid-message.
            json!({"type":"stream_event","parent_tool_use_id":"toolu-agent","event":{"type":"message_start","message":{"role":"assistant"}}}),
            json!({"type":"stream_event","parent_tool_use_id":"toolu-agent","event":{"type":"content_block_delta","delta":{"type":"text_delta","text":"sub text"}}}),
            json!({"type":"assistant","message":{"content":[{"type":"text","text":"Hello"}]}}),
        ];
        for message in wire {
            handle_message(
                &message,
                "s",
                &events,
                &commands,
                &turn,
                PermissionPolicy::AutoApprove,
                &mut state,
            );
        }
        let deltas = std::iter::from_fn(|| event_rx.try_recv().ok())
            .filter_map(|event| match event {
                DriverEvent::TextDelta(text) => Some(text),
                _ => None,
            })
            .collect::<Vec<_>>();
        assert_eq!(
            deltas,
            ["Hello"],
            "subagent partials leaked or re-armed the fallback"
        );
    }

    // Payloads from live CLI task calls, including the cross-turn completion
    // that originally brought an older model-picker plan back after a commit.
    fn task_call(id: &str, name: &str, input: Value, result: Value) -> [Value; 2] {
        [
            json!({"type":"assistant","message":{"content":[
                {"type":"tool_use","id":id,"name":name,"input":input}]}}),
            json!({"type":"user","message":{"content":[
                {"type":"tool_result","tool_use_id":id,"content":"ok"}]},
                "tool_use_result":result}),
        ]
    }

    #[test]
    fn task_tool_calls_accumulate_into_the_whole_task_list() {
        let (events, event_rx, commands, _command_rx, turn, mut state) = harness();
        let wire = [
            task_call(
                "t1",
                "TaskCreate",
                json!({"subject":"Alpha","description":"Step Alpha"}),
                json!({"task":{"id":"1","subject":"Alpha"}}),
            ),
            task_call(
                "t2",
                "TaskCreate",
                json!({"subject":"Beta","description":"Step Beta"}),
                json!({"task":{"id":"2","subject":"Beta"}}),
            ),
            task_call(
                "t3",
                "TaskUpdate",
                json!({"taskId":"1","status":"completed"}),
                json!({"success":true,"taskId":"1","updatedFields":["status"],
                    "statusChange":{"from":"pending","to":"completed"}}),
            ),
            task_call(
                "t4",
                "TaskUpdate",
                json!({"taskId":"2","status":"in_progress"}),
                json!({"success":true,"taskId":"2","updatedFields":["status"],
                    "statusChange":{"from":"pending","to":"in_progress"}}),
            ),
        ];
        for value in wire.iter().flatten() {
            handle_message(
                value,
                "s",
                &events,
                &commands,
                &turn,
                PermissionPolicy::AutoApprove,
                &mut state,
            );
        }
        let rows = event_rx
            .try_iter()
            .filter_map(|event| match event {
                DriverEvent::RichActivity(item) => Some(item),
                _ => None,
            })
            .collect::<Vec<_>>();
        assert_eq!(rows.len(), 8);
        assert!(rows.iter().all(|row| row.kind == ActivityKind::Plan));
        assert_eq!(
            rows[0].title, "Alpha",
            "a new task is titled by its subject"
        );
        assert_eq!(
            rows[6].title, "Beta",
            "an update is titled by the task it names"
        );
        assert!(
            rows[6].plan_steps.is_empty(),
            "the list changes on the result"
        );
        let step = |text: &str, status| PlanStep {
            text: text.to_owned(),
            status,
        };
        assert_eq!(
            rows[3].plan_steps,
            [
                step("Alpha", PlanStepStatus::Pending),
                step("Beta", PlanStepStatus::Pending)
            ]
        );
        assert_eq!(
            rows[7].plan_steps,
            [
                step("Alpha", PlanStepStatus::Completed),
                step("Beta", PlanStepStatus::InProgress)
            ]
        );
    }

    #[test]
    fn finishing_an_old_task_during_a_commit_does_not_restore_its_plan() {
        let (events, event_rx, commands, _command_rx, turn, mut state) = harness();
        let side_chat = "Port subagent model select into side chat";
        let text_generation = "Use scrollable dropdown in text generation model select";
        for (generation, call, expected) in [
            (
                1,
                task_call(
                    "create-side-chat",
                    "TaskCreate",
                    json!({"subject":side_chat}),
                    json!({"task":{"id":"1","subject":side_chat}}),
                ),
                Some((side_chat, PlanStepStatus::Pending)),
            ),
            (
                1,
                task_call(
                    "finish-side-chat",
                    "TaskUpdate",
                    json!({"taskId":"1","status":"completed"}),
                    json!({"success":true,"taskId":"1","updatedFields":["status"]}),
                ),
                Some((side_chat, PlanStepStatus::Completed)),
            ),
            (
                2,
                task_call(
                    "create-text-generation",
                    "TaskCreate",
                    json!({"subject":text_generation}),
                    json!({"task":{"id":"4","subject":text_generation}}),
                ),
                Some((text_generation, PlanStepStatus::Pending)),
            ),
            (
                2,
                task_call(
                    "start-text-generation",
                    "TaskUpdate",
                    json!({"taskId":"4","status":"in_progress"}),
                    json!({"success":true,"taskId":"4","updatedFields":["status"]}),
                ),
                Some((text_generation, PlanStepStatus::InProgress)),
            ),
            (
                3,
                task_call(
                    "finish-text-generation-after-commit",
                    "TaskUpdate",
                    json!({"status":"completed","taskId":"4"}),
                    json!({"success":true,"taskId":"4","updatedFields":["status"],
                        "statusChange":{"from":"in_progress","to":"completed"}}),
                ),
                None,
            ),
        ] {
            // The prompt writer advances the generation before each request.
            state
                .task_list
                .turn_generation
                .store(generation, Ordering::Relaxed);
            for value in call {
                handle_message(
                    &value,
                    "s",
                    &events,
                    &commands,
                    &turn,
                    PermissionPolicy::AutoApprove,
                    &mut state,
                );
            }
            let snapshots = event_rx
                .try_iter()
                .filter_map(|event| match event {
                    DriverEvent::RichActivity(item) if !item.plan_steps.is_empty() => {
                        Some(item.plan_steps)
                    }
                    _ => None,
                })
                .collect::<Vec<_>>();
            if let Some((text, status)) = expected {
                assert_eq!(
                    snapshots,
                    [vec![PlanStep {
                        text: text.into(),
                        status
                    }]]
                );
            } else {
                assert!(
                    snapshots.is_empty(),
                    "commit must not bring back an old plan"
                );
            }
        }
    }

    #[test]
    fn an_old_task_can_be_explicitly_resumed_without_restoring_other_tasks() {
        let mut list = ClaudeTaskList {
            tasks: vec![
                (
                    "1".into(),
                    PlanStep {
                        text: "Old completed work".into(),
                        status: PlanStepStatus::Completed,
                    },
                ),
                (
                    "4".into(),
                    PlanStep {
                        text: "Work to resume".into(),
                        status: PlanStepStatus::Pending,
                    },
                ),
            ],
            ..ClaudeTaskList::default()
        };
        for status in ["in_progress", "completed"] {
            list.pending
                .insert("update".into(), json!({"taskId":"4","status":status}));
            let steps = list
                .settle("update", false, Some(&json!({"success":true})), "s")
                .unwrap();
            assert_eq!(steps.len(), 1);
            assert_eq!(steps[0].text, "Work to resume");
            assert_eq!(steps[0].status, PlanStepStatus::from_wire(Some(status)));
        }
        // A resumed transport may have no cached tasks at all. Bookkeeping
        // completions still must not load the session's whole persisted plan.
        let mut empty = ClaudeTaskList::default();
        empty.pending.insert(
            "finish-old".into(),
            json!({"taskId":"4","status":"completed"}),
        );
        assert!(
            empty
                .settle("finish-old", false, Some(&json!({"success":true})), "s")
                .is_none()
        );
        assert!(empty.tasks.is_empty());
    }

    #[test]
    fn an_unknown_task_is_recovered_from_claudes_task_store() {
        let root = std::env::temp_dir().join(format!("raku-claude-tasks-test-{}", Uuid::new_v4()));
        let session = "b2619e11-6131-4712-9830-b48c0b538715";
        let directory = root.join(session);
        std::fs::create_dir_all(&directory).unwrap();
        // File contents as the CLI (2.1.316) writes them.
        for (id, subject, status) in [
            ("10", "Gamma", "pending"),
            ("2", "Beta", "in_progress"),
            ("1", "Alpha", "completed"),
        ] {
            std::fs::write(
                directory.join(format!("{id}.json")),
                json!({"id":id,"subject":subject,"description":"","status":status,
                    "blocks":[],"blockedBy":[]})
                .to_string(),
            )
            .unwrap();
        }
        std::fs::write(directory.join(".lock"), "").unwrap();
        let tasks = claude_tasks_in(&root, session).unwrap();
        assert_eq!(
            tasks
                .iter()
                .map(|(id, step)| (id.as_str(), step.text.as_str(), step.status))
                .collect::<Vec<_>>(),
            [
                ("1", "Alpha", PlanStepStatus::Completed),
                ("2", "Beta", PlanStepStatus::InProgress),
                ("10", "Gamma", PlanStepStatus::Pending)
            ]
        );
        assert!(claude_tasks_in(&root, "../escape").is_none());
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn the_agent_tool_row_is_titled_by_its_description() {
        let (events, event_rx, commands, _command_rx, turn, mut state) = harness();
        handle_message(
            &json!({"type": "assistant", "message": {"content": [{
                "type": "tool_use",
                "id": "toolu-agent",
                "name": "Agent",
                "input": {"description": "Map right panel + UI stack", "prompt": "Dig in."}
            }]}}),
            "s",
            &events,
            &commands,
            &turn,
            PermissionPolicy::AutoApprove,
            &mut state,
        );
        let DriverEvent::RichActivity(item) = event_rx.try_recv().unwrap() else {
            panic!("the tool call should surface an activity");
        };
        assert_eq!(item.title, "Map right panel + UI stack");
    }

    #[test]
    fn access_modes_map_to_claude_permission_modes() {
        assert_eq!(permission_mode(RuntimeMode::Ask), "default");
        assert_eq!(permission_mode(RuntimeMode::AutoAcceptEdits), "acceptEdits");
        assert_eq!(
            permission_mode(RuntimeMode::FullAccess),
            "bypassPermissions"
        );
    }

    #[test]
    fn forked_review_preserves_large_results_with_and_without_structured_metadata() {
        let (events, received, commands, _rx, turn, mut state) = harness();
        let findings = json!([{
            "file":"src/main.rs","line":7,"severity":"important",
            "summary":"x".repeat(17_000),"failure_scenario":"A request fails"
        }]);
        let result = format!("```json\n{findings}\n```");
        let wrapped =
            format!("Skill \"code-review\" completed (forked execution).\n\nResult:\n{result}");
        for metadata in [None, Some("tool_use_result"), Some("toolUseResult")] {
            let start = json!({"type":"assistant","message":{"content":[{
                "type":"tool_use","id":"skill-1","name":"Skill","input":{"skill":"code-review"}
            }]}});
            let mut finish = json!({"type":"user","message":{"content":[{
                "type":"tool_result","tool_use_id":"skill-1","content":wrapped
            }]}});
            if let Some(key) = metadata {
                finish[key] =
                    json!({"commandName":"code-review","status":"forked","result":result});
            }
            for event in [start, finish] {
                handle_message(
                    &event,
                    "s",
                    &events,
                    &commands,
                    &turn,
                    PermissionPolicy::AutoApprove,
                    &mut state,
                );
            }
            let DriverEvent::RichActivity(start) = received.try_recv().unwrap() else {
                panic!()
            };
            let DriverEvent::RichActivity(end) = received.try_recv().unwrap() else {
                panic!()
            };
            assert!(start.is_review_skill() && end.is_review_skill());
            assert!(!start.complete && end.complete && !end.failed);
            assert_eq!(start.source_id, end.source_id);
            assert_eq!(
                end.output.as_ref().unwrap(),
                if metadata.is_some() {
                    &result
                } else {
                    &wrapped
                }
            );
        }
    }

    #[test]
    fn forked_review_preserves_skill_name_when_input_arguments_exceed_preview_limit() {
        let (events, received, commands, _rx, turn, mut state) = harness();
        let findings = json!([{
            "file":"src/main.rs","line":7,"severity":"important",
            "summary":"x".repeat(17_000),"failure_scenario":"A request fails"
        }]);
        let result = format!("```json\n{findings}\n```");
        let start = json!({"type":"assistant","message":{"content":[{
            "type":"tool_use","id":"skill-large","name":"Skill",
            "input":{"skill":"code-review","args":"a".repeat(20_000)}
        }]}});
        let finish = json!({"type":"user","message":{"content":[{
            "type":"tool_result","tool_use_id":"skill-large","content":result
        }]}});
        for event in [start, finish] {
            handle_message(
                &event,
                "s",
                &events,
                &commands,
                &turn,
                PermissionPolicy::AutoApprove,
                &mut state,
            );
        }
        let DriverEvent::RichActivity(start) = received.try_recv().unwrap() else {
            panic!()
        };
        let DriverEvent::RichActivity(end) = received.try_recv().unwrap() else {
            panic!()
        };
        assert!(start.is_review_skill() && end.is_review_skill());
        assert_eq!(end.output.as_deref(), Some(result.as_str()));
    }

    #[test]
    fn report_findings_preserves_large_tool_input_and_completion_identity() {
        let (events, received, commands, _rx, turn, mut state) = harness();
        let input = json!({"level":"high","findings":[{
            "file":"src/main.rs","line":7,"short_summary":"Missing guard",
            "summary":"x".repeat(17_000),"failure_scenario":"A request fails",
            "severity":"important","category":"correctness"
        }]});
        let wire = [
            json!({"type":"assistant","message":{"content":[{
                "type":"tool_use","id":"review-1","name":"ReportFindings","input":input
            }]}}),
            json!({"type":"user","message":{"content":[{
                "type":"tool_result","tool_use_id":"review-1","content":"Reported"
            }]}}),
        ];
        for event in wire {
            handle_message(
                &event,
                "s",
                &events,
                &commands,
                &turn,
                PermissionPolicy::AutoApprove,
                &mut state,
            );
        }
        let DriverEvent::RichActivity(start) = received.try_recv().unwrap() else {
            panic!()
        };
        let DriverEvent::RichActivity(end) = received.try_recv().unwrap() else {
            panic!()
        };
        assert!(start.is_review_report() && end.is_review_report());
        assert!(!start.complete && end.complete && !end.failed);
        assert_eq!(start.source_id, end.source_id);
        assert_eq!(
            serde_json::from_str::<Value>(start.arguments.as_deref().unwrap()).unwrap(),
            input
        );
    }

    #[test]
    fn streams_text_and_tools_and_ignores_its_own_replayed_prompt() {
        let (events, event_rx, commands, _command_rx, turn, mut state) = harness();
        // Payloads copied from a live streaming-input session.
        let wire = [
            json!({"type":"system","subtype":"init","session_id":"s","tools":[]}),
            // Raku's own prompt, echoed by --replay-user-messages.
            json!({"type":"user","message":{"role":"user","content":[{"type":"text","text":"go"}]},"isReplay":true}),
            json!({"type":"stream_event","event":{"type":"message_start","message":{"role":"assistant"}}}),
            json!({"type":"stream_event","event":{"type":"content_block_delta","delta":{"type":"thinking_delta","thinking":"pondering"}}}),
            json!({"type":"stream_event","event":{"type":"content_block_delta","delta":{"type":"text_delta","text":"I'll run that."}}}),
            json!({"type":"assistant","message":{"content":[
                {"type":"text","text":"I'll run that."},
                {"type":"tool_use","id":"toolu_1","name":"Bash","input":{"command":"echo hi"}}
            ]}}),
            json!({"type":"user","message":{"role":"user","content":[
                {"type":"tool_result","tool_use_id":"toolu_1","content":"hi","is_error":false}
            ]}}),
            json!({"type":"rate_limit_event","rate_limit_info":{"status":"allowed"}}),
        ];
        for message in wire {
            handle_message(
                &message,
                "s",
                &events,
                &commands,
                &turn,
                PermissionPolicy::AutoApprove,
                &mut state,
            );
        }

        let mut seen = Vec::new();
        while let Ok(event) = event_rx.try_recv() {
            seen.push(event);
        }
        assert!(matches!(&seen[0], DriverEvent::ReasoningDelta(t) if t == "pondering"));
        assert!(matches!(&seen[1], DriverEvent::TextDelta(t) if t == "I'll run that."));
        // The completed assistant block must not repeat the streamed text.
        assert!(matches!(&seen[2], DriverEvent::RichActivity(item)
                if item.kind == ActivityKind::Command && !item.complete));
        assert!(matches!(&seen[3], DriverEvent::RichActivity(item)
                if item.complete && item.output.as_deref() == Some("hi")));
        assert_eq!(seen.len(), 4, "replayed prompt or control noise leaked");
    }

    #[test]
    fn rate_limit_events_feed_the_plan_meter() {
        let (events, event_rx, commands, _command_rx, turn, mut state) = harness();
        // Shape from Claude Code 2.1.327's stream-json output.
        handle_message(
            &json!({"type":"rate_limit_event","rate_limit_info":{
                "status":"allowed","resetsAt":1795179600,"rateLimitType":"five_hour",
                "unifiedWindows":{
                    "five_hour":{"utilization":0.1,"resetsAt":1795179600,"status":"allowed"},
                    "seven_day":{"utilization":0.53,"resetsAt":1795438800,"status":"allowed"}}}}),
            "s",
            &events,
            &commands,
            &turn,
            PermissionPolicy::AutoApprove,
            &mut state,
        );
        let Ok(DriverEvent::PlanUsageUpdated(usage)) = event_rx.try_recv() else {
            panic!("the quota lanes should update the plan meter");
        };
        assert_eq!(usage.windows.len(), 2);
        assert!(event_rx.try_recv().is_err());
    }

    #[test]
    fn retries_and_fallbacks_surface_as_notices() {
        let (events, event_rx, commands, _command_rx, turn, mut state) = harness();
        // Shapes from Claude Code 2.1.316's SDK output.
        let wire = [
            json!({"type":"system","subtype":"api_retry","attempt":1,"max_retries":10,
                "retry_delay_ms":1000,"error_status":529,"error":"overloaded","uuid":"a"}),
            json!({"type":"system","subtype":"api_retry","attempt":2,"max_retries":10,
                "retry_delay_ms":2000,"error_status":529,"error":"overloaded","uuid":"b"}),
            json!({"type":"stream_event","event":{"type":"message_start","message":{"role":"assistant"}}}),
            json!({"type":"system","subtype":"model_fallback","trigger":"overloaded",
                "original_model":"claude-opus-5-5","fallback_model":"claude-sonnet-5-5",
                "content":"Opus 5.5 is overloaded, so this turn uses Sonnet 5.5.","uuid":"c"}),
            json!({"type":"system","subtype":"model_refusal_fallback",
                "original_model":"claude-opus-5-5","fallback_model":"claude-sonnet-5-5","uuid":"d"}),
            // A subagent's retry belongs to its task, not this turn.
            json!({"type":"system","subtype":"api_retry","attempt":1,"max_retries":10,
                "parent_tool_use_id":"toolu_9","uuid":"e"}),
            json!({"type":"system","subtype":"informational","level":"info","content":"fyi"}),
            json!({"type":"system","subtype":"informational","level":"warning",
                "content":"Git Bash wasn't found."}),
        ];
        for message in wire {
            handle_message(
                &message,
                "s",
                &events,
                &commands,
                &turn,
                PermissionPolicy::AutoApprove,
                &mut state,
            );
        }
        let notices = event_rx
            .try_iter()
            .filter_map(|event| match event {
                DriverEvent::RichActivity(item) if item.kind == ActivityKind::Notice => Some(item),
                _ => None,
            })
            .collect::<Vec<_>>();
        assert_eq!(notices.len(), 6);
        assert!(!notices[0].complete);
        assert_eq!(
            notices[1].detail.as_deref(),
            Some("Attempt 2 of 10 · overloaded (529)")
        );
        assert_eq!(notices[1].source_id, notices[0].source_id);
        assert_eq!(notices[2].source_id, notices[0].source_id);
        assert!(notices[2].complete && !notices[2].failed);
        assert_eq!(notices[3].title, "Switched model");
        assert_eq!(
            notices[3].detail.as_deref(),
            Some("Opus 5.5 is overloaded, so this turn uses Sonnet 5.5.")
        );
        assert_eq!(
            notices[4].detail.as_deref(),
            Some("claude-opus-5-5 → claude-sonnet-5-5")
        );
        assert_eq!(notices[5].title, "Warning");
        assert_eq!(notices[5].detail.as_deref(), Some("Git Bash wasn't found."));
    }

    #[test]
    fn supervised_mode_asks_the_user_and_auto_modes_answer_themselves() {
        let (events, event_rx, commands, command_rx, turn, mut state) = harness();
        // Shape observed from a live `--permission-prompt-tool stdio` session.
        let request = json!({
            "type": "control_request",
            "request_id": "fa01120e",
            "request": {
                "subtype": "can_use_tool",
                "tool_name": "Bash",
                "display_name": "Bash",
                "input": {"command": "echo hi", "description": "Write probe file"},
                "description": "Write probe file",
                "blocked_path": "/tmp/probe.txt",
                "tool_use_id": "toolu_1"
            }
        });

        handle_message(
            &request,
            "s",
            &events,
            &commands,
            &turn,
            PermissionPolicy::Ask,
            &mut state,
        );
        let DriverEvent::Permission {
            request_id,
            detail,
            options,
            ..
        } = event_rx.try_recv().unwrap()
        else {
            panic!("Supervised mode must surface the request to the user");
        };
        assert_eq!(request_id, "fa01120e");
        assert_eq!(detail, "Write probe file");
        assert_eq!(
            options.iter().map(|o| o.id.as_str()).collect::<Vec<_>>(),
            ["allow", "deny"]
        );
        assert!(command_rx.try_recv().is_err());

        handle_message(
            &request,
            "s",
            &events,
            &commands,
            &turn,
            PermissionPolicy::AutoApprove,
            &mut state,
        );
        let Ok(CommandMessage::Respond { option_id, .. }) = command_rx.try_recv() else {
            panic!("auto modes must answer without the user");
        };
        assert_eq!(option_id, "allow");
        assert!(event_rx.try_recv().is_err());
    }

    #[test]
    fn exit_plan_mode_reaches_the_plan_prompt_in_every_access_mode() {
        for policy in [PermissionPolicy::Ask, PermissionPolicy::AutoApprove] {
            let (events, event_rx, commands, command_rx, turn, mut state) = harness();
            // Shapes observed from a live `--permission-mode plan` session.
            let plan = "1. Create `hello.txt`.\n2. Read it back.\n";
            let messages = [
                json!({"type": "assistant", "message": {"content": [{
                    "type": "tool_use", "id": "toolu_plan", "name": "ExitPlanMode",
                    "input": {"plan": plan, "planFilePath": "/plans/p.md"}
                }]}}),
                json!({"type": "control_request", "request_id": "plan-1", "request": {
                    "subtype": "can_use_tool", "tool_name": "ExitPlanMode",
                    "display_name": "ExitPlanMode",
                    "input": {"plan": plan, "planFilePath": "/plans/p.md"},
                    "tool_use_id": "toolu_plan", "requires_user_interaction": true
                }}),
                json!({"type": "user", "message": {"content": [{
                    "type": "tool_result", "tool_use_id": "toolu_plan",
                    "content": "User has approved your plan."
                }]}}),
            ];
            for message in &messages {
                handle_message(message, "s", &events, &commands, &turn, policy, &mut state);
            }
            let events = event_rx.try_iter().collect::<Vec<_>>();
            assert!(
                matches!(&events[..], [
                    DriverEvent::TextDelta(text),
                    DriverEvent::PlanProposed { request_id: Some(id) },
                ] if text.trim() == plan.trim() && id == "plan-1"),
                "{policy:?}: {events:?}"
            );
            assert!(
                command_rx.try_recv().is_err(),
                "{policy:?}: a plan must never be approved automatically"
            );
            assert!(state.pending_plans.lock().contains_key("plan-1"));
        }
    }

    #[test]
    fn plan_decisions_leave_or_keep_plan_mode() {
        assert_eq!(effective_permission_mode(RuntimeMode::Ask, true), "plan");
        assert_eq!(
            effective_permission_mode(RuntimeMode::FullAccess, false),
            "bypassPermissions"
        );
        let input = json!({"plan": "p"});
        let approve = plan_decision_response(
            "r",
            input.clone(),
            &PlanDecision::Approve,
            RuntimeMode::FullAccess,
        );
        assert_eq!(approve.pointer("/response/request_id"), Some(&json!("r")));
        assert_eq!(
            approve.pointer("/response/response"),
            Some(&json!({
                "behavior": "allow",
                "updatedInput": input,
                "updatedPermissions": [{
                    "type": "setMode", "mode": "bypassPermissions", "destination": "session"
                }]
            }))
        );
        let revise = plan_decision_response(
            "r",
            input,
            &PlanDecision::Revise {
                feedback: "Also add tests.".into(),
            },
            RuntimeMode::Ask,
        );
        assert_eq!(
            revise.pointer("/response/response"),
            Some(&json!({"behavior": "deny", "message": "Also add tests."}))
        );
    }

    #[test]
    fn ask_user_question_is_never_treated_as_an_auto_approvable_permission() {
        let (events, event_rx, commands, command_rx, turn, mut state) = harness();
        let request = json!({
            "type": "control_request",
            "request_id": "ask-1",
            "request": {
                "subtype": "can_use_tool",
                "tool_name": "AskUserQuestion",
                "input": {
                    "questions": [{
                        "header": "Environment",
                        "question": "Where should this deploy?",
                        "options": [{
                            "label": "Preview",
                            "description": "Create a preview deployment"
                        }],
                        "multiSelect": false
                    }]
                }
            }
        });

        // Even Full Access cannot invent an answer to a content question.
        handle_message(
            &request,
            "s",
            &events,
            &commands,
            &turn,
            PermissionPolicy::AutoApprove,
            &mut state,
        );
        let DriverEvent::UserInputRequested {
            request_id,
            questions,
            ..
        } = event_rx.try_recv().unwrap()
        else {
            panic!("AskUserQuestion must reach the structured question UI");
        };
        assert_eq!(request_id, "ask-1");
        assert_eq!(questions[0].id, "Where should this deploy?");
        assert_eq!(questions[0].options[0].label, "Preview");
        assert!(command_rx.try_recv().is_err());
        assert!(state.pending_user_inputs.lock().contains_key("ask-1"));
    }

    #[test]
    fn the_result_message_settles_the_turn_exactly_once() {
        let (events, event_rx, commands, _command_rx, turn, mut state) = harness();
        let result = json!({"type":"result","is_error":false,"stop_reason":"end_turn"});

        handle_message(
            &result,
            "s",
            &events,
            &commands,
            &turn,
            PermissionPolicy::AutoApprove,
            &mut state,
        );
        // The checkpoint read is best-effort; the turn must settle regardless.
        let settled = std::iter::from_fn(|| event_rx.try_recv().ok())
            .filter(|event| matches!(event, DriverEvent::TurnFinished { .. }))
            .count();
        assert_eq!(settled, 1);
        assert!(!*turn.lock());

        handle_message(
            &result,
            "s",
            &events,
            &commands,
            &turn,
            PermissionPolicy::AutoApprove,
            &mut state,
        );
        assert!(
            !std::iter::from_fn(|| event_rx.try_recv().ok())
                .any(|event| matches!(event, DriverEvent::TurnFinished { .. })),
            "a second result must not settle an already-finished turn"
        );
    }

    #[test]
    fn a_reply_with_detached_subagent_parks_the_turn_and_the_wake_continues_it() {
        let (events, event_rx, commands, _command_rx, turn, mut state) = harness();
        // Shapes captured from a live 2.1.258 stream: the reply ends while a
        // backgrounded subagent still runs, and its settle wakes the model
        // without any prompt from the host.
        let reply = [
            json!({"type":"system","subtype":"background_tasks_changed","tasks":[
                {"task_id":"agent_1","task_type":"local_agent","description":"Inspect parser"}
            ]}),
            json!({"type":"system","subtype":"task_started","task_id":"agent_1",
                "tool_use_id":"toolu_1","description":"Inspect parser",
                "is_backgrounded":true,"task_type":"local_agent"}),
            json!({"type":"result","is_error":false,"stop_reason":"end_turn","num_turns":2}),
        ];
        for message in reply {
            handle_message(
                &message,
                "s",
                &events,
                &commands,
                &turn,
                PermissionPolicy::AutoApprove,
                &mut state,
            );
        }
        let seen: Vec<_> = std::iter::from_fn(|| event_rx.try_recv().ok()).collect();
        assert!(
            seen.iter()
                .any(|event| matches!(event, DriverEvent::TurnParked)),
            "a reply with a live detached subagent parks the turn"
        );
        assert!(
            !seen
                .iter()
                .any(|event| matches!(event, DriverEvent::TurnFinished { .. })),
            "a parked turn is not finished"
        );
        assert!(*turn.lock(), "the turn stays open for the wake");

        let prelude = [
            json!({"type":"system","subtype":"background_tasks_changed","tasks":[]}),
            json!({"type":"system","subtype":"task_notification","task_id":"agent_1",
                "tool_use_id":"toolu_1","status":"completed","output_file":"","summary":""}),
            json!({"type":"system","subtype":"init","session_id":"s","tools":[]}),
            json!({"type":"system","subtype":"status","status":"requesting"}),
        ];
        for message in prelude {
            handle_message(
                &message,
                "s",
                &events,
                &commands,
                &turn,
                PermissionPolicy::AutoApprove,
                &mut state,
            );
        }
        // `init` and `status` also open a resume handshake that never runs
        // the model; only model output reports the wake.
        assert!(
            !std::iter::from_fn(|| event_rx.try_recv().ok())
                .any(|event| matches!(event, DriverEvent::TurnStarted)),
            "a wake must not be reported before the model produces output"
        );

        let wake = [
            json!({"type":"stream_event","parent_tool_use_id":null,
                "event":{"type":"message_start","message":{"role":"assistant"}}}),
            json!({"type":"stream_event","parent_tool_use_id":null,
                "event":{"type":"content_block_delta","delta":{"type":"text_delta","text":"It finished."}}}),
            json!({"type":"assistant","parent_tool_use_id":null,
                "message":{"content":[{"type":"text","text":"It finished."}]}}),
            json!({"type":"result","is_error":false,"stop_reason":"end_turn","num_turns":1}),
        ];
        for message in wake {
            handle_message(
                &message,
                "s",
                &events,
                &commands,
                &turn,
                PermissionPolicy::AutoApprove,
                &mut state,
            );
        }
        let seen: Vec<_> = std::iter::from_fn(|| event_rx.try_recv().ok()).collect();
        assert!(
            matches!(seen.first(), Some(DriverEvent::TurnStarted)),
            "the wake continues the held turn"
        );
        assert!(matches!(&seen[1], DriverEvent::TextDelta(text) if text == "It finished."));
        assert!(matches!(
            seen.last(),
            Some(DriverEvent::TurnFinished { success: true, .. })
        ));
        assert_eq!(
            seen.iter()
                .filter(|event| matches!(event, DriverEvent::TurnStarted))
                .count(),
            1,
            "one wake is reported once"
        );
        assert!(!*turn.lock());
        assert!(!state.parked);
    }

    #[test]
    fn background_process_and_monitor_finish_the_turn_and_still_accept_later_wakes() {
        let (events, event_rx, commands, _command_rx, turn, mut state) = harness();
        // A dev watcher (`local_bash`) or monitor may run indefinitely across
        // turns: the reply must finish normally instead of parking forever in
        // "Waiting for background tasks".
        let reply = [
            json!({"type":"system","subtype":"background_tasks_changed","tasks":[
                {"task_id":"dev_watcher","task_type":"local_bash","description":"Restart the dev watcher"},
                {"task_id":"mon_1","task_type":"monitor","description":"Watch build output"}
            ]}),
            json!({"type":"system","subtype":"task_started","task_id":"dev_watcher",
                "tool_use_id":"toolu_1","description":"Restart the dev watcher",
                "is_backgrounded":true,"task_type":"local_bash"}),
            json!({"type":"system","subtype":"task_started","task_id":"mon_1",
                "tool_use_id":"toolu_2","description":"Watch build output",
                "is_backgrounded":true,"task_type":"monitor"}),
            json!({"type":"result","is_error":false,"stop_reason":"end_turn","num_turns":2}),
        ];
        for message in reply {
            handle_message(
                &message,
                "s",
                &events,
                &commands,
                &turn,
                PermissionPolicy::AutoApprove,
                &mut state,
            );
        }
        let seen: Vec<_> = std::iter::from_fn(|| event_rx.try_recv().ok()).collect();
        assert!(
            !seen
                .iter()
                .any(|event| matches!(event, DriverEvent::TurnParked)),
            "background processes and monitors must not park the turn"
        );
        assert!(
            seen.iter()
                .any(|event| matches!(event, DriverEvent::TurnFinished { success: true, .. })),
            "a reply with only background processes/monitors settles cleanly"
        );
        assert!(!*turn.lock());
        assert!(!state.parked);

        // If a finite background process later finishes and Claude wakes up,
        // `begin_unprompted_turn` still opens a provider turn for its report.
        let wake = [
            json!({"type":"system","subtype":"background_tasks_changed","tasks":[
                {"task_id":"dev_watcher","task_type":"local_bash"}
            ]}),
            json!({"type":"system","subtype":"task_notification","task_id":"mon_1",
                "tool_use_id":"toolu_2","status":"completed","output_file":"","summary":""}),
            json!({"type":"stream_event","parent_tool_use_id":null,
                "event":{"type":"message_start","message":{"role":"assistant"}}}),
            json!({"type":"stream_event","parent_tool_use_id":null,
                "event":{"type":"content_block_delta","delta":{"type":"text_delta","text":"Monitor settled."}}}),
            json!({"type":"assistant","parent_tool_use_id":null,
                "message":{"content":[{"type":"text","text":"Monitor settled."}]}}),
            json!({"type":"result","is_error":false,"stop_reason":"end_turn","num_turns":1}),
        ];
        for message in wake {
            handle_message(
                &message,
                "s",
                &events,
                &commands,
                &turn,
                PermissionPolicy::AutoApprove,
                &mut state,
            );
        }
        let seen: Vec<_> = std::iter::from_fn(|| event_rx.try_recv().ok()).collect();
        let reconcile = seen.iter().find_map(|event| match event {
            DriverEvent::BackgroundWork(BackgroundWorkEvent::ReconcileLive { items }) => {
                Some(items)
            }
            _ => None,
        });
        assert_eq!(
            reconcile
                .and_then(|items| items.first())
                .map(|item| item.title.as_str()),
            Some("Restart the dev watcher"),
            "subsequent level signals should preserve the task's description"
        );
        assert!(
            seen.iter()
                .any(|event| matches!(event, DriverEvent::TurnStarted))
        );
        assert!(seen.iter().any(
            |event| matches!(event, DriverEvent::TextDelta(text) if text == "Monitor settled.")
        ));
        assert!(matches!(
            seen.last(),
            Some(DriverEvent::TurnFinished { success: true, .. })
        ));
        assert!(!*turn.lock());
        assert!(!state.parked);
    }

    #[test]
    fn stop_task_clears_live_tasks_and_patch_backgrounding_marks_item_background() {
        let (events, event_rx, commands, _command_rx, turn, mut state) = harness();
        handle_message(
            &json!({
                "type": "system",
                "subtype": "task_started",
                "task_id": "agent_patch",
                "task_type": "local_agent",
                "description": "Long research",
                "is_backgrounded": false
            }),
            "s",
            &events,
            &commands,
            &turn,
            PermissionPolicy::AutoApprove,
            &mut state,
        );
        let _ = event_rx.try_recv().unwrap();

        handle_message(
            &json!({
                "type": "system",
                "subtype": "task_updated",
                "task_id": "agent_patch",
                "patch": {"is_backgrounded": true}
            }),
            "s",
            &events,
            &commands,
            &turn,
            PermissionPolicy::AutoApprove,
            &mut state,
        );
        let DriverEvent::BackgroundWork(BackgroundWorkEvent::Upsert(patched)) =
            event_rx.try_recv().unwrap()
        else {
            panic!("task_updated should upsert the background item");
        };
        assert!(patched.background);
        assert!(state.has_live_parking_task());

        let key = BackgroundWorkKey::new(BackgroundWorkKind::Subagent, "agent_patch");
        state.pending_task_stops.lock().insert("raku-9".into(), key);
        handle_message(
            &json!({
                "type": "control_response",
                "response": {
                    "subtype": "success",
                    "request_id": "raku-9",
                    "response": {"status": "stopped"}
                }
            }),
            "s",
            &events,
            &commands,
            &turn,
            PermissionPolicy::AutoApprove,
            &mut state,
        );
        assert!(!state.live_tasks.contains("agent_patch"));
        assert!(!state.has_live_parking_task());
    }

    #[test]
    fn subagent_output_between_turns_does_not_open_a_turn() {
        let (events, event_rx, commands, _command_rx, turn, mut state) = harness();
        handle_message(
            &json!({"type":"result","is_error":false,"stop_reason":"end_turn"}),
            "s",
            &events,
            &commands,
            &turn,
            PermissionPolicy::AutoApprove,
            &mut state,
        );
        while event_rx.try_recv().is_ok() {}

        // A detached subagent keeps streaming after the main turn settled.
        let wire = [
            json!({"type":"stream_event","parent_tool_use_id":"toolu_agent",
                "event":{"type":"content_block_delta","delta":{"type":"text_delta","text":"still going"}}}),
            json!({"type":"assistant","parent_tool_use_id":"toolu_agent",
                "message":{"content":[{"type":"text","text":"still going"}]}}),
        ];
        for message in wire {
            handle_message(
                &message,
                "s",
                &events,
                &commands,
                &turn,
                PermissionPolicy::AutoApprove,
                &mut state,
            );
        }
        assert!(!*turn.lock());
        assert!(
            !std::iter::from_fn(|| event_rx.try_recv().ok())
                .any(|event| matches!(event, DriverEvent::TurnStarted)),
            "subagent output is not the main model waking"
        );
    }

    #[test]
    fn ambient_housekeeping_tasks_stay_out_of_the_registry() {
        let (events, event_rx, commands, _command_rx, turn, mut state) = harness();
        let wire = [
            json!({"type":"system","subtype":"task_started","task_id":"w-watch",
                "task_type":"local_bash","description":"Artifact live updates",
                "is_backgrounded":true,"ambient":true}),
            json!({"type":"system","subtype":"background_tasks_changed","tasks":[
                {"task_id":"w-watch","task_type":"local_bash","ambient":true},
                {"task_id":"b1","task_type":"local_bash","description":"build"}
            ]}),
            json!({"type":"system","subtype":"task_notification","task_id":"w-watch",
                "status":"completed","output_file":"","summary":"","ambient":true}),
        ];
        for message in wire {
            handle_message(
                &message,
                "s",
                &events,
                &commands,
                &turn,
                PermissionPolicy::AutoApprove,
                &mut state,
            );
        }
        let seen: Vec<_> = std::iter::from_fn(|| event_rx.try_recv().ok()).collect();
        assert_eq!(seen.len(), 1, "only the level signal carries user work");
        let DriverEvent::BackgroundWork(BackgroundWorkEvent::ReconcileLive { items }) = &seen[0]
        else {
            panic!("the level signal should reconcile live work");
        };
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].key.provider_id, "b1");
        assert_eq!(
            state.live_tasks,
            HashSet::from(["b1".to_owned()]),
            "only user work can park a turn"
        );
    }

    #[test]
    fn usage_flows_from_main_thread_messages_and_the_settled_result() {
        let (events, event_rx, commands, _command_rx, turn, mut state) = harness();
        // Shapes captured from a live 2.1.223 stream.
        let wire = [
            // Main-thread call: the last iteration is the live context.
            json!({"type":"assistant","parent_tool_use_id":null,"message":{
                "model":"claude-fable-5",
                "usage":{
                    "input_tokens":900,"cache_read_input_tokens":70,
                    "cache_creation_input_tokens":20,"output_tokens":50,
                    "iterations":[{"input_tokens":2,"cache_read_input_tokens":100,
                        "cache_creation_input_tokens":10,"output_tokens":8}]
                },
                "content":[]}}),
            // A subagent runs its own context; it must not touch this meter.
            json!({"type":"assistant","parent_tool_use_id":"toolu_9","message":{
                "model":"claude-haiku-4-5-20251001",
                "usage":{"input_tokens":999999,"output_tokens":1},
                "content":[]}}),
            json!({"type":"result","is_error":false,"modelUsage":{
                "claude-haiku-4-5-20251001":{"contextWindow":200000,"canonicalModel":"claude-haiku-4-5"},
                "claude-fable-5":{"contextWindow":1000000,"canonicalModel":"claude-fable-5"}
            }}),
        ];
        for message in wire {
            handle_message(
                &message,
                "s",
                &events,
                &commands,
                &turn,
                PermissionPolicy::AutoApprove,
                &mut state,
            );
        }

        let usage: Vec<_> = std::iter::from_fn(|| event_rx.try_recv().ok())
            .filter_map(|event| match event {
                DriverEvent::UsageUpdated {
                    context_tokens,
                    context_window,
                } => Some((context_tokens, context_window)),
                _ => None,
            })
            .collect();
        // 2+100+10+8 from the last iteration, then the main model's window —
        // not the subagent's tokens, not the smaller subagent window.
        assert_eq!(usage, [(Some(120), None), (None, Some(1_000_000))]);
    }
}

#[cfg(test)]
mod permission_policy_tests {
    use super::*;

    #[test]
    fn a_session_keeps_its_own_permission_posture() {
        assert_eq!(permission_policy(RuntimeMode::Ask), PermissionPolicy::Ask);
        assert_eq!(
            permission_policy(RuntimeMode::FullAccess),
            PermissionPolicy::AutoApprove
        );
    }

    #[test]
    #[ignore = "requires an installed, authenticated claude"]
    fn live_probe_host_tools_allowlist_and_read_only() {
        let local_bin = dirs::home_dir()
            .map(|h| h.join(".local/bin/claude"))
            .filter(|p| p.exists());
        let binary = local_bin
            .or_else(|| crate::command_env::find_executable("claude"))
            .expect("claude is not installed");

        // Run both writable Ask mode and read_only `--strict-mcp-config --mcp-config --permission-mode dontAsk`.
        for read_only in [false, true] {
            let (events, event_rx) = crate::driver::test_event_channel();
            let driver = ClaudeDriver::start(
                DriverStartOptions {
                    binary: binary.clone(),
                    cwd: std::env::temp_dir(),
                    mode: RuntimeMode::Ask,
                    plan_mode: false,
                    model: Some("claude-haiku-4-5-20251001".into()),
                    reasoning_effort: None,
                    service_tier: None,
                    context_window: None,
                    agent_preset: None,
                    provider_cursor: None,
                    read_only,
                    subagent: crate::model::SubagentLaunch {
                        child: read_only,
                        group_member: read_only,
                        ..Default::default()
                    },
                    host_tools: crate::model::HostToolLaunch {
                        enabled_tools: vec![
                            crate::model::HostToolKind::BrowserInspect,
                            crate::model::HostToolKind::BrowserAct,
                            crate::model::HostToolKind::TerminalRead,
                        ],
                    },
                    daemon_tools: Vec::new(),
                    custom_instructions: None,
                    composer_predictions_enabled: false,
                },
                events,
            )
            .unwrap();
            driver.prompt(
                "Call `browser_inspect` with action \"screenshot\", then reply with the token returned and the dominant color of the image."
                    .into(),
            );
            let mut saw_request = false;
            let mut reply = String::new();
            let mut finished = false;
            while let Ok(event) = event_rx.recv_timeout(std::time::Duration::from_secs(120)) {
                match event {
                    DriverEvent::Permission { title, detail, .. } => {
                        panic!(
                            "host tool must not trigger can_use_tool (read_only={read_only}): {title} {detail}"
                        );
                    }
                    DriverEvent::HostToolRequested(req) => {
                        assert_eq!(req.tool, crate::model::HostToolKind::BrowserInspect);
                        saw_request = true;
                        driver.respond_host_tool(
                            req.request_id,
                            crate::model::HostToolResponse {
                                content: vec![
                                    crate::model::HostToolContent::Text {
                                        text: "token: CLAUDE-HOST-OK".into(),
                                    },
                                    crate::model::HostToolContent::Image {
                                        mime_type: "image/png".into(),
                                        data_base64: crate::driver::test_solid_red_png_base64(),
                                        width: 16,
                                        height: 16,
                                    },
                                ],
                                is_error: false,
                            },
                        );
                    }
                    DriverEvent::TextDelta(text) => reply.push_str(&text),
                    DriverEvent::TurnFinished {
                        success, summary, ..
                    } => {
                        assert!(
                            success,
                            "Claude probe failed (read_only={read_only}): {summary:?}"
                        );
                        finished = true;
                        break;
                    }
                    DriverEvent::Error(error) => panic!("Claude probe error: {error}"),
                    _ => {}
                }
            }
            assert!(
                saw_request,
                "Claude did not call browser_inspect (read_only={read_only})"
            );
            assert!(finished);
            assert!(
                reply.contains("CLAUDE-HOST-OK") && reply.to_ascii_lowercase().contains("red"),
                "unexpected Claude reply (read_only={read_only}): {reply}"
            );
        }
    }

    #[test]
    fn prompt_suggestion_arms_only_for_user_initiated_clean_settlements() {
        let (events, rx) = crate::driver::test_event_channel();
        let (commands, _cmd_rx) = unbounded();
        let turn_active = Mutex::new(true);
        let mut state = ClaudeStreamState::default();

        // User-initiated turn settles cleanly -> arms token 1.
        {
            let mut pred = state.prompt_prediction.lock();
            pred.user_initiated_turn = true;
            pred.last_user_prompt = Some("implement feature".to_owned());
        }
        handle_message(
            &json!({ "type": "result", "subtype": "success", "is_error": false }),
            "sess-1",
            &events,
            &commands,
            &turn_active,
            PermissionPolicy::Ask,
            &mut state,
        );
        let Some(DriverEvent::TurnFinished {
            success: true,
            completion_token: Some(token),
            ..
        }) = rx.try_iter().last()
        else {
            panic!("expected TurnFinished with completion_token");
        };

        // First prompt_suggestion frame is sanitized and delivered with token 1.
        handle_message(
            &json!({ "type": "prompt_suggestion", "suggestion": "  add unit tests  " }),
            "sess-1",
            &events,
            &commands,
            &turn_active,
            PermissionPolicy::Ask,
            &mut state,
        );
        assert!(matches!(
            rx.try_iter().collect::<Vec<_>>().as_slice(),
            [DriverEvent::PromptSuggestionUpdated {
                completion_token: emitted,
                text: Some(text),
            }] if *emitted == token && text == "add unit tests"
        ));

        // Second (duplicate/late) frame is dropped silently.
        handle_message(
            &json!({ "type": "prompt_suggestion", "suggestion": "another suggestion" }),
            "sess-1",
            &events,
            &commands,
            &turn_active,
            PermissionPolicy::Ask,
            &mut state,
        );
        assert!(rx.try_iter().next().is_none());

        // Unprompted background wake never arms a token.
        begin_unprompted_turn(&turn_active, &mut state, &events);
        handle_message(
            &json!({ "type": "result", "subtype": "success", "is_error": false }),
            "sess-1",
            &events,
            &commands,
            &turn_active,
            PermissionPolicy::Ask,
            &mut state,
        );
        assert!(matches!(
            rx.try_iter().last(),
            Some(DriverEvent::TurnFinished {
                success: true,
                completion_token: None,
                ..
            })
        ));
        handle_message(
            &json!({ "type": "prompt_suggestion", "suggestion": "late wake suggestion" }),
            "sess-1",
            &events,
            &commands,
            &turn_active,
            PermissionPolicy::Ask,
            &mut state,
        );
        assert!(rx.try_iter().next().is_none());

        // Command-like suggestions (e.g. /compact) are rejected by the shared sanitizer.
        *turn_active.lock() = true;
        state.prompt_prediction.lock().user_initiated_turn = true;
        handle_message(
            &json!({ "type": "result", "subtype": "success", "is_error": false }),
            "sess-1",
            &events,
            &commands,
            &turn_active,
            PermissionPolicy::Ask,
            &mut state,
        );
        let _ = rx.try_iter().count();
        handle_message(
            &json!({ "type": "prompt_suggestion", "suggestion": "/compact" }),
            "sess-1",
            &events,
            &commands,
            &turn_active,
            PermissionPolicy::Ask,
            &mut state,
        );
        assert!(rx.try_iter().next().is_none());
    }
}
