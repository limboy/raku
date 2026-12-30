//! Antigravity CLI (`agy acp`) stdio JSON-RPC transport.

use std::cell::Cell;
use std::collections::HashMap;
use std::io::{BufRead, BufReader, Write};
use std::path::Path;
use std::process::Stdio;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Context as _, anyhow};
use crossbeam_channel::{Receiver, Sender, bounded, select, unbounded};
use parking_lot::Mutex;
use raku_protocol::capabilities::RuntimeCapabilities;
use raku_protocol::context_inspection::ContextDetail;
use serde_json::{Value, json};

mod goal_markers;
mod prediction;
mod processes;
mod questions;

use self::goal_markers::GoalMarkerFilter;
use self::prediction::{PredictionModel, Predictor};
use self::processes::{RunningCommand, StopError};
use super::agy_mcp::RakuMcpBridge;
use crate::driver::{
    DriverControl, DriverEventSender, DriverEventSink, DriverStartOptions, SessionOptions,
};
use crate::model::{
    ActivityItem, ActivityKind, BackgroundWorkEvent, BackgroundWorkKey, DriverEvent, HostToolKind,
    HostToolResponse, PermissionOption, PlanStep, PlanStepStatus, ProviderKind,
    ProviderResumeCursor, RAKU_MCP_SERVER, ReportedCommand, RuntimeMode, SUBAGENT_MCP_SERVER,
    SUBAGENT_TOOL, SubagentToolAgent, UserInputAnswer, UserInputDelivery, unix_time_millis,
};

const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(30);
const CONFIG_TIMEOUT: Duration = Duration::from_secs(15);
/// agy's question tool. Its title ("Run ask_question") hides the name the
/// transcript labels question calls by.
const ASK_QUESTION_TOOL: &str = "ask_question";
const EFFORT_ORDER: &[&str] = &["low", "medium", "high", "xhigh", "max"];

enum CommandMessage {
    Prompt(String),
    Cancel,
    Respond {
        request_id: String,
        option_id: String,
    },
    /// Answer a question form (`elicitation/create`); no answers dismiss it.
    RespondUserInput {
        request_id: String,
        answers: Vec<UserInputAnswer>,
    },
    RespondResultRaw {
        raw_id: Value,
        result: Value,
    },
    RespondErrorRaw {
        raw_id: Value,
        code: i64,
        message: String,
    },
    Options(SessionOptions),
    ContextBreakdown(ContextDetail),
    Fork {
        turns_to_remove: usize,
        response: Sender<Result<ProviderResumeCursor, String>>,
    },
    Shutdown,
}

#[derive(Clone, Copy)]
enum RpcErrorKey {
    Initialize,
    OpenSession,
    SwitchModel,
    ChangeThinking,
}

impl RpcErrorKey {
    fn format(self, message: &str) -> String {
        let provider = ProviderKind::Antigravity.display_name();
        match self {
            Self::Initialize => {
                tr!(
                    "errors.initialize_provider",
                    provider = provider,
                    error = message
                )
            }
            Self::OpenSession => {
                tr!(
                    "errors.open_provider_session",
                    provider = provider,
                    error = message
                )
            }
            Self::SwitchModel => {
                tr!(
                    "errors.switch_provider_model",
                    provider = provider,
                    error = message
                )
            }
            Self::ChangeThinking => {
                tr!(
                    "errors.change_provider_thinking",
                    provider = provider,
                    error = message
                )
            }
        }
    }
}

#[derive(Clone, Debug)]
struct AcpPermissionOption {
    option_id: String,
    name: String,
    kind: String,
}

#[derive(Default)]
struct AcpToolCallState {
    tool_call_id: String,
    name: String,
    title: String,
    kind: String,
    status: Option<String>,
    args: Option<Value>,
    raw_input: Option<Value>,
    raw_output: Option<Value>,
    content: Option<Value>,
    /// True once this tool call has been announced to the subagent MCP bridge,
    /// so later in-progress updates never re-announce a call already claimed.
    subagent_announced: bool,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
struct AgyAgentCapabilities {
    mcp_http: bool,
    prompt_audio: bool,
    embedded_context: bool,
    session_fork: bool,
    auto_review: bool,
}

#[derive(Default)]
struct AgyRuntimeState {
    session_id: Option<String>,
    capabilities: AgyAgentCapabilities,
    thought_levels: Vec<String>,
    current_model: Option<String>,
    current_effort: Option<String>,
    plan_mode: bool,
    base_mode: RuntimeMode,
    read_only: bool,
    active_prompt_id: Option<u64>,
    pending_rpc: HashMap<u64, Sender<Value>>,
    pending_permissions: HashMap<String, (Value, Vec<AcpPermissionOption>)>,
    /// Question forms waiting on the user: the raw JSON-RPC id and the form.
    pending_questions: HashMap<String, (Value, Value)>,
    last_usage: Option<(u64, u64)>,
    last_turn_usage: Option<Value>,
    /// `run_command` calls still running, by tool call id, so the user can stop
    /// one of them.
    running_commands: HashMap<String, RunningCommand>,
}

#[derive(Default)]
struct AgyStreamState {
    active_reasoning_id: Option<String>,
    /// The turn produced agy's plan artifact (`ArtifactMetadata.RequestFeedback`),
    /// the one signal that a plan-mode turn proposed a plan. Ordinary text in
    /// plan mode, such as a clarifying question, is not a plan.
    saw_plan_artifact: bool,
    tool_calls: HashMap<String, AcpToolCallState>,
    /// The turn streamed reply text, so it has an answer of its own.
    saw_text: bool,
    goal_markers: GoalMarkerFilter,
    /// The error agy reported for this turn. agy reports a failed model call
    /// (a backend 404, say) as a message chunk followed by a normal
    /// `end_turn`, so without this the error reads as the agent's reply.
    turn_error: Option<String>,
    /// Tools Read-only access declined this turn. agy ends its whole turn on
    /// a declined tool, often without a word, so an empty turn names them.
    declined_tools: Vec<String>,
    /// Loopback MCP server carrying Raku's `subagent` and desktop-hosted
    /// browser/terminal tools, when enabled.
    raku_mcp_bridge: Option<Arc<RakuMcpBridge>>,
    /// Records turns for next-prompt predictions, in sessions a user types in.
    predictor: Option<Arc<Predictor>>,
}

impl AgyStreamState {
    /// Close the turn for predictions, returning its completion token.
    fn finish_predicted_turn(&self, success: bool) -> Option<u64> {
        self.predictor.as_ref()?.finish_turn(success)
    }

    /// Drop a turn that failed without a usable reply; what it streamed can be
    /// agy's error text. Call it before reporting the turn finished, because
    /// the next prompt may start right after.
    fn abandon_predicted_turn(&self) {
        if let Some(predictor) = &self.predictor {
            predictor.abandon_turn();
        }
    }

    fn open_reasoning(&mut self, events: &impl DriverEventSink) -> String {
        if let Some(id) = &self.active_reasoning_id {
            return id.clone();
        }
        let id = format!("agy-reasoning-{}", uuid::Uuid::new_v4());
        self.active_reasoning_id = Some(id.clone());
        let _ = events.send(DriverEvent::ReasoningStarted {
            id: id.clone(),
            timestamp_ms: unix_time_millis(),
        });
        id
    }

    fn append_reasoning(&mut self, text: &str, events: &impl DriverEventSink) {
        if text.is_empty() {
            return;
        }
        self.close_text(events);
        let id = self.open_reasoning(events);
        let _ = events.send(DriverEvent::ReasoningBlockDelta {
            id,
            delta: text.to_owned(),
        });
    }

    fn close_reasoning(&mut self, events: &impl DriverEventSink) {
        if let Some(id) = self.active_reasoning_id.take() {
            let _ = events.send(DriverEvent::ReasoningCompleted {
                id,
                timestamp_ms: unix_time_millis(),
                content: None,
            });
        }
    }

    fn append_text(&mut self, text: &str, events: &impl DriverEventSink) {
        let text = self.goal_markers.push(text);
        self.send_text(text, events);
    }

    /// End the current run of reply text, so whatever follows it cannot
    /// overtake a tail held back as a possible goal marker.
    fn close_text(&mut self, events: &impl DriverEventSink) {
        let text = self.goal_markers.finish();
        self.send_text(text, events);
    }

    fn send_text(&mut self, text: String, events: &impl DriverEventSink) {
        if text.is_empty() {
            return;
        }
        self.saw_text = true;
        if let Some(predictor) = &self.predictor {
            predictor.append_reply(&text);
        }
        let _ = events.send(DriverEvent::TextDelta(text));
    }

    /// Close whichever block is streaming before something else is reported.
    fn close_blocks(&mut self, events: &impl DriverEventSink) {
        self.close_text(events);
        self.close_reasoning(events);
    }

    fn reset_turn(&mut self, events: &impl DriverEventSink) {
        self.close_blocks(events);
        self.saw_plan_artifact = false;
        self.tool_calls.clear();
        self.saw_text = false;
        self.turn_error = None;
        self.declined_tools.clear();
    }
}

/// The error in an agy turn-error chunk. agy's ACP server reports a failed
/// model call as one `agent_message_chunk` formatted `"\n⚠ %s\n"`, then
/// answers the prompt with `end_turn`.
fn agy_turn_error(text: &str) -> Option<&str> {
    text.strip_prefix("\n⚠ ")?
        .strip_suffix('\n')
        .map(str::trim)
        .filter(|error| !error.is_empty())
}

/// Appended to `_meta.antigravity.systemPrompt.append` for delegating sessions
/// on older `agy` binaries that do not advertise `mcpCapabilities.http` (and
/// therefore lack eager MCP schema loading). Naming the `raku`/`subagent` MCP
/// call and its arguments directly lets the model delegate on the first turn
/// without a schema-read round-trip.
fn agy_subagent_instructions(agents: &[SubagentToolAgent]) -> String {
    format!(
        "Raku exposes the `{SUBAGENT_TOOL}` tool on the `{SUBAGENT_MCP_SERVER}` MCP server \
         (`call_mcp_tool` with `ServerName: \"{SUBAGENT_MCP_SERVER}\"`, `ToolName: \"{SUBAGENT_TOOL}\"`). \
         Call it directly with `Arguments` matching `{{ \"agent\": string, \"description\": string, \
         \"prompt\": string, \"background\"?: boolean, \"session_id\"?: string }}` without reading \
         any MCP schema file first.\n\n{}",
        crate::model::subagent_tool_description(agents)
    )
}

fn agy_host_tools_instructions(
    enabled: &[HostToolKind],
    daemon_tools: &[crate::model::DaemonToolKind],
) -> String {
    let mut lines = Vec::with_capacity(enabled.len() + daemon_tools.len() + 1);
    lines.push(format!(
        "Raku also exposes host tools on the `{RAKU_MCP_SERVER}` MCP server \
         (`call_mcp_tool` with `ServerName: \"{RAKU_MCP_SERVER}\"`):"
    ));
    for kind in enabled {
        let def = crate::model::host_tool_definition(*kind);
        lines.push(format!(
            "- `{}`: {} Input schema: {}",
            def.name, def.description, def.input_schema
        ));
    }
    for kind in daemon_tools {
        let def = crate::model::daemon_tool_definition(*kind);
        lines.push(format!(
            "- `{}`: {} Input schema: {}",
            def.name, def.description, def.input_schema
        ));
    }
    lines.join("\n")
}

/// Matches Raku's loopback MCP server name (`raku`), including any numeric
/// disambiguation suffix (`raku-1`, `raku_1`) that `agy` 1.5.26+ adds if the
/// user's `mcp_config.json` already defines a server named `raku`.
fn is_raku_mcp_server_name(server: &str) -> bool {
    if server == SUBAGENT_MCP_SERVER {
        return true;
    }
    let Some(rest) = server.strip_prefix(SUBAGENT_MCP_SERVER) else {
        return false;
    };
    let Some(digits) = rest.strip_prefix('-').or_else(|| rest.strip_prefix('_')) else {
        return false;
    };
    !digits.is_empty() && digits.bytes().all(|byte| byte.is_ascii_digit())
}

/// Extracts the tool name from an eager direct ACP tool call (`mcp_raku_<tool>`,
/// or collision-disambiguated `mcp_raku-1_<tool>` / `mcp_raku_1_<tool>`).
fn parse_eager_raku_mcp_tool(name: &str) -> Option<&str> {
    let rest = name.strip_prefix("mcp_")?;
    let after_prefix = rest.strip_prefix(RAKU_MCP_SERVER)?;
    if let Some(tool) = after_prefix.strip_prefix('_') {
        if let Some((maybe_digits, rest_tool)) = tool.split_once('_')
            && !maybe_digits.is_empty()
            && maybe_digits.bytes().all(|byte| byte.is_ascii_digit())
            && !rest_tool.is_empty()
        {
            return Some(rest_tool);
        }
        return (!tool.is_empty()).then_some(tool);
    }
    if let Some(after_dash) = after_prefix.strip_prefix('-')
        && let Some((digits, tool)) = after_dash.split_once('_')
        && !digits.is_empty()
        && digits.bytes().all(|byte| byte.is_ascii_digit())
        && !tool.is_empty()
    {
        return Some(tool);
    }
    None
}

fn is_known_raku_tool_name(tool: &str) -> bool {
    tool == SUBAGENT_TOOL
        || HostToolKind::from_tool_name(tool).is_some()
        || crate::model::DaemonToolKind::from_tool_name(tool).is_some()
}

/// Returns `(tool_name, arguments)` when an ACP tool call invokes one of
/// Raku's MCP tools (`subagent`, `browser_*`, `terminal_*`) — either eagerly
/// (`mcp_raku_<tool>` on `agy` 1.5.26+) or lazily through `call_mcp_tool`.
fn raku_mcp_call<'a>(
    name: &'a str,
    raw_input: Option<&'a Value>,
    args: Option<&'a Value>,
) -> Option<(&'a str, &'a Value)> {
    if name == "call_mcp_tool" {
        let input = raw_input.or(args)?;
        let server = input.get("ServerName").and_then(Value::as_str)?;
        let tool = input.get("ToolName").and_then(Value::as_str)?;
        if is_raku_mcp_server_name(server) && is_known_raku_tool_name(tool) {
            Some((tool, input.get("Arguments").unwrap_or(&Value::Null)))
        } else {
            None
        }
    } else if let Some(tool) = parse_eager_raku_mcp_tool(name)
        && is_known_raku_tool_name(tool)
    {
        Some((tool, raw_input.or(args).unwrap_or(&Value::Null)))
    } else {
        None
    }
}

fn is_raku_mcp_permission(bridge: &RakuMcpBridge, params: &Value) -> bool {
    let Some(tool_call) = params.get("toolCall") else {
        return false;
    };
    let name = tool_call
        .get("name")
        .and_then(Value::as_str)
        .unwrap_or_default();
    raku_mcp_call(name, tool_call.get("rawInput"), tool_call.get("args"))
        .is_some_and(|(tool, _)| bridge.hosts_tool(tool))
}

pub struct AgyDriver {
    commands: Sender<CommandMessage>,
    shutdown: Sender<()>,
    mode: RuntimeMode,
    raku_mcp_bridge: Option<Arc<RakuMcpBridge>>,
    state: Arc<Mutex<AgyRuntimeState>>,
    predictor: Option<Arc<Predictor>>,
    agent_pid: u32,
    events: DriverEventSender,
}

impl AgyDriver {
    pub fn start(options: DriverStartOptions, events: DriverEventSender) -> anyhow::Result<Self> {
        let DriverStartOptions {
            binary,
            cwd,
            mode,
            plan_mode,
            model,
            reasoning_effort,
            service_tier: _,
            context_window: _,
            agent_preset: _,
            provider_cursor,
            read_only,
            subagent,
            host_tools,
            daemon_tools,
            custom_instructions,
            composer_predictions_enabled: _,
        } = options;

        let caps = ProviderKind::Antigravity.capabilities();
        if read_only && !caps.side_chat {
            return Err(anyhow!(tr!(
                "errors.provider_side_chat_unsupported",
                provider = ProviderKind::Antigravity.display_name()
            )));
        }
        if subagent.child && !caps.subagent_target {
            return Err(anyhow!(tr!(
                "errors.provider_subagent_unsupported",
                provider = ProviderKind::Antigravity.display_name()
            )));
        }

        let resume_session_id = match provider_cursor {
            Some(ProviderResumeCursor::Antigravity { session_id }) => Some(session_id),
            Some(cursor) => {
                return Err(anyhow!(
                    "cannot resume Antigravity from a {} cursor",
                    cursor.provider().display_name()
                ));
            }
            None => None,
        };

        let effective_mode = if read_only { RuntimeMode::Ask } else { mode };
        let effective_plan_mode = !read_only && plan_mode;
        let delegates = !read_only && subagent.may_delegate() && !subagent.agents.is_empty();
        let enabled_host_tools: Vec<HostToolKind> = host_tools
            .enabled_tools
            .iter()
            .copied()
            .filter(|tool| !read_only || tool.is_read_only())
            .collect();
        let enabled_daemon_tools: Vec<crate::model::DaemonToolKind> = daemon_tools
            .into_iter()
            .filter(|tool| !read_only || tool.is_read_only())
            .collect();
        let has_raku_mcp =
            delegates || !enabled_host_tools.is_empty() || !enabled_daemon_tools.is_empty();

        let subagent_agents = if delegates {
            subagent.agents.clone()
        } else {
            Vec::new()
        };
        let raku_mcp_bridge = has_raku_mcp
            .then(|| {
                RakuMcpBridge::start(
                    subagent_agents.clone(),
                    enabled_host_tools.clone(),
                    enabled_daemon_tools.clone(),
                    events.clone(),
                )
                .context("failed to start Antigravity Raku MCP bridge")
            })
            .transpose()?;
        let mcp_servers = raku_mcp_bridge
            .as_ref()
            .map(|bridge| vec![bridge.mcp_server_entry()])
            .unwrap_or_default();

        let base_instructions = super::system_instructions(
            read_only,
            &subagent,
            &crate::model::HostToolLaunch {
                enabled_tools: enabled_host_tools.clone(),
            },
            custom_instructions.as_deref(),
        );
        let mut raku_tools = Vec::new();
        if delegates {
            raku_tools.push(SUBAGENT_TOOL.to_owned());
        }
        raku_tools.extend(
            enabled_host_tools
                .iter()
                .map(|tool| tool.tool_name().to_owned())
                .chain(
                    enabled_daemon_tools
                        .iter()
                        .map(|tool| tool.tool_name().to_owned()),
                ),
        );
        let mut command = crate::command_env::command(&binary);
        command.arg("acp");
        if read_only {
            command.arg("--sandbox");
        }
        let manifest = super::context_inspection::launch_manifest(
            &command,
            &base_instructions,
            raku_tools,
            Vec::new(),
        );
        let command = command
            .current_dir(&cwd)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut child = crate::command_env::spawn(command)
            .with_context(|| format!("failed to start `{}` acp", binary.display()))?;
        let agent_pid = child.id();
        let _ = events.send(DriverEvent::LaunchManifest(Box::new(manifest)));

        let stdin = child
            .stdin
            .take()
            .ok_or_else(|| anyhow!("Antigravity stdin unavailable"))?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| anyhow!("Antigravity stdout unavailable"))?;
        let stderr = child
            .stderr
            .take()
            .ok_or_else(|| anyhow!("Antigravity stderr unavailable"))?;

        let predictor = (!read_only && !subagent.child)
            .then(|| Arc::new(Predictor::new(binary.clone(), events.clone())));
        let reader_predictor = predictor.clone();
        let writer_predictor = predictor.clone();

        let (commands, command_rx) = unbounded::<CommandMessage>();
        let (shutdown, shutdown_rx) = bounded::<()>(1);
        // Reader-originated replies (permission auto-answers, method-not-found,
        // auth shutdown) travel on their own channel so the writer can answer
        // them while it blocks on a handshake or config RPC.
        let (reader_commands, urgent_rx) = unbounded::<CommandMessage>();
        let state = Arc::new(Mutex::new(AgyRuntimeState {
            base_mode: effective_mode,
            plan_mode: effective_plan_mode,
            read_only,
            ..Default::default()
        }));
        let suppress_replay = Arc::new(AtomicBool::new(false));

        let reader_state = state.clone();
        let reader_suppress_replay = suppress_replay.clone();
        let reader_events = events.clone();
        let reader_bridge = raku_mcp_bridge.clone();
        let subagent_child = subagent.child;
        let reader_thread = thread::Builder::new()
            .name("raku-agy-reader".into())
            .spawn(move || {
                let mut stream = AgyStreamState {
                    raku_mcp_bridge: reader_bridge,
                    predictor: reader_predictor,
                    ..Default::default()
                };
                for line in BufReader::new(stdout).lines() {
                    match line {
                        Ok(line) if !line.trim().is_empty() => {
                            match serde_json::from_str::<Value>(&line) {
                                Ok(value) => handle_acp_message(
                                    value,
                                    &reader_state,
                                    &reader_suppress_replay,
                                    &reader_commands,
                                    &reader_events,
                                    &mut stream,
                                    effective_mode,
                                    read_only,
                                    subagent_child,
                                ),
                                Err(error) => {
                                    let _ = reader_events.send(DriverEvent::Error(tr!(
                                        "errors.provider_invalid_json",
                                        provider = ProviderKind::Antigravity.display_name(),
                                        error = error
                                    )));
                                }
                            }
                        }
                        Ok(_) => {}
                        Err(error) => {
                            let _ = reader_events.send(DriverEvent::Error(tr!(
                                "errors.provider_transport_read",
                                provider = ProviderKind::Antigravity.display_name(),
                                error = error
                            )));
                            break;
                        }
                    }
                }
                // Drop every pending RPC sender so an in-flight handshake or
                // config call wakes immediately on stdout EOF instead of
                // sleeping out its timeout after the child has exited.
                {
                    let mut state = reader_state.lock();
                    state.pending_rpc.clear();
                    state.running_commands.clear();
                }
                stream.reset_turn(&reader_events);
            })?;

        let writer_state = state.clone();
        let writer_suppress_replay = suppress_replay;
        let writer_events = events.clone();
        let writer_bridge = raku_mcp_bridge.clone();
        let cwd_string = cwd.display().to_string();
        let instructions_owned = base_instructions;
        thread::Builder::new()
            .name("raku-agy-writer".into())
            .spawn(move || {
                let mut stdin = stdin;
                let mut next_request_id: u64 = 0;
                let signals = WriterSignals {
                    shutdown: shutdown_rx,
                    urgent: urgent_rx,
                    stop: Cell::new(false),
                };

                if !run_handshake(
                    &mut stdin,
                    &mut next_request_id,
                    &writer_state,
                    &writer_suppress_replay,
                    &signals,
                    &writer_events,
                    &cwd_string,
                    &instructions_owned,
                    &subagent_agents,
                    &enabled_host_tools,
                    &enabled_daemon_tools,
                    &mcp_servers,
                    resume_session_id.as_deref(),
                    model.as_deref(),
                    reasoning_effort.as_deref(),
                    effective_mode,
                    effective_plan_mode,
                ) {
                    drop(stdin);
                    return;
                }

                let never = crossbeam_channel::never::<CommandMessage>();
                let mut urgent_open = true;
                loop {
                    if signals.stop.get() {
                        break;
                    }
                    let urgent = if urgent_open { &signals.urgent } else { &never };
                    let command = select! {
                        recv(command_rx) -> msg => match msg {
                            Ok(command) => command,
                            Err(_) => break,
                        },
                        recv(urgent) -> msg => match msg {
                            Ok(command) => command,
                            // The reader exited; keep serving driver commands
                            // until the driver drops.
                            Err(_) => {
                                urgent_open = false;
                                continue;
                            }
                        },
                    };
                    match command {
                        CommandMessage::Prompt(text) => {
                            let (session_id, agent_caps) = {
                                let guard = writer_state.lock();
                                (guard.session_id.clone(), guard.capabilities)
                            };
                            let Some(session_id) = session_id else {
                                let _ = writer_events.send(DriverEvent::Error(tr!(
                                    "errors.provider_initialize_session",
                                    provider = ProviderKind::Antigravity.display_name()
                                )));
                                continue;
                            };
                            next_request_id += 1;
                            let request_id = next_request_id;
                            writer_state.lock().active_prompt_id = Some(request_id);
                            if let Some(predictor) = &writer_predictor {
                                predictor.begin_turn(&text);
                            }
                            let _ = writer_events.send(DriverEvent::TurnStarted);
                            let blocks = build_prompt_blocks(&text, &cwd, agent_caps);
                            let message = json!({
                                "jsonrpc": "2.0",
                                "id": request_id,
                                "method": "session/prompt",
                                "params": {
                                    "sessionId": session_id,
                                    "prompt": blocks,
                                }
                            });
                            if let Err(error) = write_json_line(&mut stdin, &message) {
                                writer_state.lock().active_prompt_id = None;
                                if let Some(predictor) = &writer_predictor {
                                    predictor.abandon_turn();
                                }
                                let _ = writer_events.send(DriverEvent::Error(tr!(
                                    "errors.provider_transport_write",
                                    provider = ProviderKind::Antigravity.display_name(),
                                    error = error
                                )));
                                let _ = writer_events.send(DriverEvent::TurnFinished {
                                    success: false,
                                    summary: Some(tr!(
                                        "errors.provider_rejected_prompt",
                                        provider = ProviderKind::Antigravity.display_name()
                                    )),
                                    completion_token: None,
                                });
                                break;
                            }
                        }
                        CommandMessage::Cancel => {
                            if let Some(bridge) = &writer_bridge {
                                bridge.cancel_pending();
                            }
                            let (session_id, cancelled_perms, cancelled_questions) = {
                                let mut guard = writer_state.lock();
                                let perms = guard.pending_permissions.drain().collect::<Vec<_>>();
                                let questions = guard.pending_questions.drain().collect::<Vec<_>>();
                                (guard.session_id.clone(), perms, questions)
                            };
                            // ACP order: `session/cancel` first, then answer every
                            // open permission or question with `cancelled`. Answering
                            // first reads as a refused tool, and the agent may carry
                            // on with the turn before the cancel arrives.
                            if let Some(session_id) = session_id {
                                let notif = json!({
                                    "jsonrpc": "2.0",
                                    "method": "session/cancel",
                                    "params": { "sessionId": session_id }
                                });
                                if let Err(error) = write_json_line(&mut stdin, &notif) {
                                    let _ = writer_events.send(DriverEvent::Error(tr!(
                                        "errors.stop_provider",
                                        provider = ProviderKind::Antigravity.display_name(),
                                        error = error
                                    )));
                                }
                            }
                            for (_, (raw_id, _)) in cancelled_perms {
                                let reply = json!({
                                    "jsonrpc": "2.0",
                                    "id": raw_id,
                                    "result": { "outcome": { "outcome": "cancelled" } }
                                });
                                let _ = write_json_line(&mut stdin, &reply);
                            }
                            for (_, (raw_id, _)) in cancelled_questions {
                                let reply = CommandMessage::RespondResultRaw {
                                    raw_id,
                                    result: questions::cancelled(),
                                };
                                let _ = write_raw_reply(&mut stdin, reply);
                            }
                        }
                        CommandMessage::RespondUserInput {
                            request_id,
                            answers,
                        } => {
                            let entry = writer_state.lock().pending_questions.remove(&request_id);
                            let Some((raw_id, form)) = entry else {
                                continue;
                            };
                            let reply = CommandMessage::RespondResultRaw {
                                raw_id,
                                result: questions::response(&form, &answers),
                            };
                            if let Err(error) = write_raw_reply(&mut stdin, reply) {
                                let _ = writer_events.send(DriverEvent::Error(tr!(
                                    "errors.answer_provider_question",
                                    provider = ProviderKind::Antigravity.display_name(),
                                    error = error
                                )));
                                break;
                            }
                        }
                        CommandMessage::Respond {
                            request_id,
                            option_id,
                        } => {
                            let entry = writer_state.lock().pending_permissions.remove(&request_id);
                            let Some((raw_id, _)) = entry else {
                                continue;
                            };
                            let reply = json!({
                                "jsonrpc": "2.0",
                                "id": raw_id,
                                "result": {
                                    "outcome": {
                                        "outcome": "selected",
                                        "optionId": option_id,
                                    }
                                }
                            });
                            if let Err(error) = write_json_line(&mut stdin, &reply) {
                                let _ = writer_events.send(DriverEvent::Error(tr!(
                                    "errors.answer_provider_permission",
                                    provider = ProviderKind::Antigravity.display_name(),
                                    error = error
                                )));
                                break;
                            }
                        }
                        command @ CommandMessage::RespondResultRaw { .. } => {
                            if let Err(error) = write_raw_reply(&mut stdin, command) {
                                let _ = writer_events.send(DriverEvent::Error(tr!(
                                    "errors.answer_provider_permission",
                                    provider = ProviderKind::Antigravity.display_name(),
                                    error = error
                                )));
                                break;
                            }
                        }
                        command @ CommandMessage::RespondErrorRaw { .. } => {
                            if write_raw_reply(&mut stdin, command).is_err() {
                                break;
                            }
                        }
                        CommandMessage::Options(options) => {
                            apply_session_options_rpc(
                                &mut stdin,
                                &mut next_request_id,
                                &writer_state,
                                &signals,
                                &writer_events,
                                &options,
                            );
                        }
                        CommandMessage::ContextBreakdown(detail) => {
                            let (model, last_usage, turn_usage) = {
                                let guard = writer_state.lock();
                                (
                                    guard.current_model.clone(),
                                    guard.last_usage,
                                    guard.last_turn_usage.clone(),
                                )
                            };
                            match super::context_inspection::agy_breakdown(
                                detail,
                                model.as_deref(),
                                last_usage,
                                turn_usage.as_ref(),
                            ) {
                                Some(breakdown) => {
                                    let _ = writer_events.send(
                                        DriverEvent::ContextBreakdownUpdated(Box::new(breakdown)),
                                    );
                                }
                                None => {
                                    let _ =
                                        writer_events.send(DriverEvent::ContextBreakdownFailed(
                                            tr!("context_inspector.fetch_failed"),
                                        ));
                                }
                            }
                        }
                        CommandMessage::Fork {
                            turns_to_remove,
                            response,
                        } => {
                            let result = fork_session_rpc(
                                &mut stdin,
                                &mut next_request_id,
                                &writer_state,
                                &signals,
                                &cwd_string,
                                &instructions_owned,
                                turns_to_remove,
                            );
                            let _ = response.send(result);
                        }
                        CommandMessage::Shutdown => break,
                    }
                }
                // Explicitly close the session before EOF so agy tears down
                // any background tasks or subagents even when idle (agy 1.5.10+).
                if let Some(session_id) = writer_state.lock().session_id.clone() {
                    next_request_id += 1;
                    let close = json!({
                        "jsonrpc": "2.0",
                        "id": next_request_id,
                        "method": "session/close",
                        "params": { "sessionId": session_id }
                    });
                    let _ = write_json_line(&mut stdin, &close);
                }
                drop(stdin);
            })?;

        let stderr_lines = Arc::new(Mutex::new(Vec::<String>::new()));
        let stderr_capture = stderr_lines.clone();
        let stderr_thread = thread::Builder::new()
            .name("raku-agy-stderr".into())
            .spawn(move || {
                for line in BufReader::new(stderr).lines().map_while(Result::ok) {
                    let mut guard = stderr_capture.lock();
                    if guard.len() < 128 {
                        guard.push(line);
                    }
                }
            })?;

        let driver_events = events.clone();
        thread::Builder::new()
            .name("raku-agy-process".into())
            .spawn(move || {
                let status = child.wait();
                let _ = reader_thread.join();
                let _ = stderr_thread.join();
                match status {
                    Ok(status) if !status.success() => {
                        let lines = stderr_lines.lock().clone();
                        let message =
                            super::support::provider_stderr_error(lines).unwrap_or_else(|| {
                                tr!(
                                    "errors.provider_exited",
                                    provider = ProviderKind::Antigravity.display_name(),
                                    status = status
                                )
                            });
                        let _ = events.send(DriverEvent::Error(message));
                    }
                    Err(error) => {
                        let _ = events.send(DriverEvent::Error(tr!(
                            "errors.read_provider_exit_status",
                            provider = ProviderKind::Antigravity.display_name(),
                            error = error
                        )));
                    }
                    _ => {}
                }
                let _ = events.send(DriverEvent::ProcessExited);
            })?;

        Ok(Self {
            commands,
            shutdown,
            mode,
            raku_mcp_bridge,
            state,
            predictor,
            agent_pid,
            events: driver_events,
        })
    }
}

impl Drop for AgyDriver {
    fn drop(&mut self) {
        if let Some(bridge) = &self.raku_mcp_bridge {
            bridge.stop();
        }
        if let Some(predictor) = &self.predictor {
            predictor.stop();
        }
        let _ = self.shutdown.try_send(());
        let _ = self.commands.send(CommandMessage::Shutdown);
    }
}

impl DriverControl for AgyDriver {
    fn provider(&self) -> ProviderKind {
        ProviderKind::Antigravity
    }

    fn prompt(&self, prompt: String) {
        let _ = self.commands.send(CommandMessage::Prompt(prompt));
    }

    fn capabilities(&self) -> RuntimeCapabilities {
        RuntimeCapabilities { steer: false }
    }

    fn cancel(&self) {
        let _ = self.commands.send(CommandMessage::Cancel);
    }

    /// Stops one running command. A successful stop needs no event of its own:
    /// agy settles the tool call as soon as its process is gone.
    fn stop_background_work(&self, key: BackgroundWorkKey, control_id: String) {
        let calls = self.state.lock().running_commands.clone();
        let agent_pid = self.agent_pid;
        let events = self.events.clone();
        let failed_key = key.clone();
        let spawned = thread::Builder::new()
            .name("raku-agy-stop".into())
            .spawn(move || {
                let message = match processes::stop_command(agent_pid, &calls, &control_id) {
                    Ok(()) => return,
                    Err(StopError::NotRunning) => tr!("background.stop_not_running"),
                    Err(StopError::Ambiguous) => tr!("background.stop_ambiguous"),
                };
                let _ = events.send(DriverEvent::BackgroundWork(
                    BackgroundWorkEvent::StopFailed { key, message },
                ));
            });
        if let Err(error) = spawned {
            let _ = self.events.send(DriverEvent::BackgroundWork(
                BackgroundWorkEvent::StopFailed {
                    key: failed_key,
                    message: error.to_string(),
                },
            ));
        }
    }

    fn respond(&self, request_id: String, option_id: String) {
        let _ = self.commands.send(CommandMessage::Respond {
            request_id,
            option_id,
        });
    }

    fn respond_user_input(&self, request_id: String, answers: Vec<UserInputAnswer>) {
        let _ = self.commands.send(CommandMessage::RespondUserInput {
            request_id,
            answers,
        });
    }

    fn respond_subagent(&self, request_id: String, result: String) {
        if let Some(bridge) = &self.raku_mcp_bridge {
            bridge.respond(&request_id, result);
        }
    }

    fn respond_host_tool(&self, request_id: String, response: HostToolResponse) {
        if let Some(bridge) = &self.raku_mcp_bridge {
            bridge.respond_host_tool(&request_id, response);
        }
    }

    fn context_breakdown(&self, detail: ContextDetail) {
        let _ = self.commands.send(CommandMessage::ContextBreakdown(detail));
    }

    fn request_prompt_suggestion(&self, completion_token: u64) {
        if let Some(predictor) = &self.predictor {
            let model = {
                let state = self.state.lock();
                PredictionModel {
                    model: state.current_model.clone(),
                    low_effort: state.thought_levels.iter().any(|level| level == "low"),
                }
            };
            predictor.request(completion_token, model);
        }
    }

    fn cancel_prompt_suggestion(&self, completion_token: u64) {
        if let Some(predictor) = &self.predictor {
            predictor.cancel(completion_token);
        }
    }

    fn apply_options(&self, options: SessionOptions) -> bool {
        if options.mode != self.mode {
            return false;
        }
        let _ = self.commands.send(CommandMessage::Options(options));
        true
    }

    fn rollback(&self, _turns: usize) -> anyhow::Result<Option<ProviderResumeCursor>> {
        anyhow::bail!(tr!(
            "errors.provider_turn_branching_unsupported",
            provider = ProviderKind::Antigravity.display_name()
        ))
    }

    fn fork(&self, turns_to_remove: usize) -> anyhow::Result<ProviderResumeCursor> {
        if turns_to_remove > 0 {
            anyhow::bail!(tr!(
                "errors.provider_turn_branching_unsupported",
                provider = ProviderKind::Antigravity.display_name()
            ));
        }
        let (response_tx, response_rx) = bounded(1);
        self.commands
            .send(CommandMessage::Fork {
                turns_to_remove,
                response: response_tx,
            })
            .context("Antigravity driver stopped before forking")?;
        response_rx
            .recv_timeout(Duration::from_secs(60))
            .context("timed out waiting for Antigravity conversation fork")?
            .map_err(anyhow::Error::msg)
    }
}

/// What a blocking writer-side RPC must keep listening to while it waits.
struct WriterSignals {
    /// Fires (or disconnects) when the driver is dropped.
    shutdown: Receiver<()>,
    /// Reader-originated commands: raw replies the server is waiting on, and
    /// `Shutdown` after an auth failure.
    urgent: Receiver<CommandMessage>,
    /// Set when a blocking RPC consumed an urgent `Shutdown`, so the writer
    /// loop stops once that RPC returns.
    stop: Cell<bool>,
}

/// Writes a reader-originated reply to a server-to-client request. Other
/// commands are ignored; only the reader sends these two variants.
fn write_raw_reply(stdin: &mut impl Write, command: CommandMessage) -> std::io::Result<()> {
    let reply = match command {
        CommandMessage::RespondResultRaw { raw_id, result } => json!({
            "jsonrpc": "2.0",
            "id": raw_id,
            "result": result,
        }),
        CommandMessage::RespondErrorRaw {
            raw_id,
            code,
            message,
        } => json!({
            "jsonrpc": "2.0",
            "id": raw_id,
            "error": { "code": code, "message": message },
        }),
        _ => return Ok(()),
    };
    write_json_line(stdin, &reply)
}

enum RpcCallError {
    /// Reader exited (stdout EOF) or driver was dropped; the reaper thread
    /// owns exit diagnostics.
    Disconnected,
    Failed(String),
}

#[allow(clippy::too_many_arguments)]
fn run_handshake(
    stdin: &mut impl Write,
    next_request_id: &mut u64,
    state: &Mutex<AgyRuntimeState>,
    suppress_replay: &AtomicBool,
    signals: &WriterSignals,
    events: &impl DriverEventSink,
    cwd: &str,
    base_instructions: &str,
    subagent_agents: &[SubagentToolAgent],
    host_tools_enabled: &[HostToolKind],
    daemon_tools_enabled: &[crate::model::DaemonToolKind],
    mcp_servers: &[Value],
    resume_session_id: Option<&str>,
    requested_model: Option<&str>,
    requested_effort: Option<&str>,
    mode: RuntimeMode,
    plan_mode: bool,
) -> bool {
    let init_params = json!({
        "protocolVersion": 1,
        "clientCapabilities": {
            "fs": { "readTextFile": false, "writeTextFile": false },
            "terminal": false,
            // Without this agy prints `ask_question` as reply text and ends
            // the turn instead of asking.
            "elicitation": { "form": {} },
        },
        "clientInfo": {
            "name": "raku",
            "version": env!("CARGO_PKG_VERSION"),
        }
    });
    let init_resp = match call_rpc_sync(
        stdin,
        next_request_id,
        state,
        signals,
        "initialize",
        init_params,
        HANDSHAKE_TIMEOUT,
    ) {
        Ok(resp) => resp,
        Err(RpcCallError::Disconnected) => return false,
        Err(RpcCallError::Failed(error)) => {
            let _ = events.send(DriverEvent::Error(tr!(
                "errors.initialize_provider",
                provider = ProviderKind::Antigravity.display_name(),
                error = error
            )));
            return false;
        }
    };
    if let Some(error) = init_resp.get("error") {
        emit_rpc_error(error, RpcErrorKey::Initialize, events);
        return false;
    }

    let agent_caps = extract_agent_capabilities(init_resp.get("result").unwrap_or(&Value::Null));
    state.lock().capabilities = agent_caps;

    // Every open carries Raku's instructions. A fresh `agy acp` process
    // rebuilds the system prompt per session, so a resume or load without the
    // append would drop the run-block and follow-up conventions.
    // On agy 1.5.26+ (`mcpCapabilities.http`), Raku opts `raku`/`subagent`
    // into eager loading so the model gets the native tool schema directly;
    // older binaries still receive the `call_mcp_tool` prose instructions.
    let mut append_instructions = base_instructions.to_owned();
    if !subagent_agents.is_empty() && !agent_caps.mcp_http {
        append_instructions.push_str("\n\n");
        append_instructions.push_str(&agy_subagent_instructions(subagent_agents));
    }
    if (!host_tools_enabled.is_empty() || !daemon_tools_enabled.is_empty()) && !agent_caps.mcp_http {
        append_instructions.push_str("\n\n");
        append_instructions.push_str(&agy_host_tools_instructions(
            host_tools_enabled,
            daemon_tools_enabled,
        ));
    }
    let mut antigravity_meta = json!({
        "systemPrompt": {
            "append": append_instructions,
        }
    });
    if !mcp_servers.is_empty() {
        antigravity_meta["eagerMcpServers"] = json!([RAKU_MCP_SERVER]);
    }
    let meta = json!({ "antigravity": antigravity_meta });
    let session_resp = if let Some(session_id) = resume_session_id {
        let resume_params = json!({
            "sessionId": session_id,
            "cwd": cwd,
            "mcpServers": mcp_servers,
            "_meta": meta,
        });
        match call_rpc_sync(
            stdin,
            next_request_id,
            state,
            signals,
            "session/resume",
            resume_params,
            HANDSHAKE_TIMEOUT,
        ) {
            Ok(resp) if resp.get("error").is_none() => resp,
            Ok(resp) if resp.get("error").is_some_and(is_auth_error) => {
                let _ = events.send(DriverEvent::Error(tr!("errors.agy_auth_required")));
                return false;
            }
            Ok(resp) if resp.get("error").is_some_and(is_session_not_found_error) => resp,
            Err(RpcCallError::Disconnected) => return false,
            _ => {
                suppress_replay.store(true, Ordering::Release);
                let load_params = json!({
                    "sessionId": session_id,
                    "cwd": cwd,
                    "mcpServers": mcp_servers,
                    "_meta": meta,
                });
                let loaded = call_rpc_sync(
                    stdin,
                    next_request_id,
                    state,
                    signals,
                    "session/load",
                    load_params,
                    HANDSHAKE_TIMEOUT,
                );
                suppress_replay.store(false, Ordering::Release);
                match loaded {
                    Ok(resp) => resp,
                    Err(RpcCallError::Disconnected) => return false,
                    Err(RpcCallError::Failed(error)) => {
                        let _ = events.send(DriverEvent::Error(tr!(
                            "errors.open_provider_session",
                            provider = ProviderKind::Antigravity.display_name(),
                            error = error
                        )));
                        return false;
                    }
                }
            }
        }
    } else {
        let new_params = json!({
            "cwd": cwd,
            "mcpServers": mcp_servers,
            "_meta": meta,
        });
        match call_rpc_sync(
            stdin,
            next_request_id,
            state,
            signals,
            "session/new",
            new_params,
            HANDSHAKE_TIMEOUT,
        ) {
            Ok(resp) => resp,
            Err(RpcCallError::Disconnected) => return false,
            Err(RpcCallError::Failed(error)) => {
                let _ = events.send(DriverEvent::Error(tr!(
                    "errors.open_provider_session",
                    provider = ProviderKind::Antigravity.display_name(),
                    error = error
                )));
                return false;
            }
        }
    };

    if let Some(error) = session_resp.get("error") {
        if is_auth_error(error) {
            let _ = events.send(DriverEvent::Error(tr!("errors.agy_auth_required")));
        } else {
            emit_rpc_error(error, RpcErrorKey::OpenSession, events);
        }
        return false;
    }

    let result = session_resp.get("result").unwrap_or(&Value::Null);
    let session_id = result
        .get("sessionId")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|id| !id.is_empty())
        .map(str::to_owned)
        .or_else(|| resume_session_id.map(str::to_owned));
    let Some(session_id) = session_id else {
        let _ = events.send(DriverEvent::Error(tr!(
            "errors.provider_no_session_id",
            provider = ProviderKind::Antigravity.display_name()
        )));
        return false;
    };

    #[cfg(not(test))]
    crate::model_catalog::reconcile_agy_session_models(result);

    let extracted = extract_config_state(result);
    {
        let mut guard = state.lock();
        guard.session_id = Some(session_id.clone());
        apply_extracted_config(&mut guard, extracted);
        guard.base_mode = mode;
        guard.plan_mode = plan_mode;
    }

    // Apply requested model -> clamped effort -> effective mode. A saved id
    // the session no longer offers (retired, or an effort-suffixed id the
    // catalog has since collapsed) must not make the thread unopenable: map
    // it to its base model, or stay on the session's own model.
    let offered_models = offered_model_ids(result);
    let resolved_model =
        requested_model.and_then(|model| resolve_requested_model(model, &offered_models));
    let requested_effort = requested_effort.or(resolved_model.and_then(|(_, effort)| effort));
    if let Some((requested_model, _)) = resolved_model
        && state.lock().current_model.as_deref() != Some(requested_model)
        && !set_config_option_sync(
            stdin,
            next_request_id,
            state,
            signals,
            events,
            &session_id,
            "model",
            requested_model,
            RpcErrorKey::SwitchModel,
            true,
        )
    {
        return false;
    }

    let target_effort = {
        let guard = state.lock();
        clamp_thought_level(
            requested_effort,
            &guard.thought_levels,
            guard.current_effort.as_deref(),
        )
    };
    if let Some(effort) = target_effort
        && state.lock().current_effort.as_deref() != Some(effort.as_str())
    {
        // A rejected clamped effort falls back to the model's own default
        // without poisoning the connecting turn with a pre-connect error.
        let _ = set_config_option_sync(
            stdin,
            next_request_id,
            state,
            signals,
            events,
            &session_id,
            "thought_level",
            &effort,
            RpcErrorKey::ChangeThinking,
            false,
        );
    }

    // A resumed or loaded session keeps the mode it was last in, so never
    // assume `default`: set the mode unless the response already reports it.
    // A failure here aborts the start rather than leaving the session in a
    // looser mode than the user chose.
    let target_mode = effective_acp_mode(mode, plan_mode);
    if extract_current_mode(result).as_deref() != Some(target_mode)
        && !set_config_option_sync(
            stdin,
            next_request_id,
            state,
            signals,
            events,
            &session_id,
            "mode",
            target_mode,
            RpcErrorKey::OpenSession,
            true,
        )
    {
        return false;
    }

    let _ = events.send(DriverEvent::Connected {
        provider_cursor: Some(ProviderResumeCursor::Antigravity { session_id }),
    });
    true
}

fn apply_session_options_rpc(
    stdin: &mut impl Write,
    next_request_id: &mut u64,
    state: &Mutex<AgyRuntimeState>,
    signals: &WriterSignals,
    events: &impl DriverEventSink,
    options: &SessionOptions,
) {
    let (session_id, prev_model, prev_effort, prev_plan_mode, base_mode, read_only) = {
        let guard = state.lock();
        let Some(session_id) = guard.session_id.clone() else {
            return;
        };
        (
            session_id,
            guard.current_model.clone(),
            guard.current_effort.clone(),
            guard.plan_mode,
            guard.base_mode,
            guard.read_only,
        )
    };

    let model_changed = options.model.is_some() && options.model != prev_model;
    if model_changed && let Some(model) = options.model.as_deref() {
        set_config_option_sync(
            stdin,
            next_request_id,
            state,
            signals,
            events,
            &session_id,
            "model",
            model,
            RpcErrorKey::SwitchModel,
            true,
        );
    }

    let target_effort = {
        let guard = state.lock();
        clamp_thought_level(
            options.reasoning_effort.as_deref(),
            &guard.thought_levels,
            guard.current_effort.as_deref(),
        )
    };
    if let Some(effort) = target_effort
        && (model_changed || prev_effort.as_deref() != Some(effort.as_str()))
        && state.lock().current_effort.as_deref() != Some(effort.as_str())
    {
        set_config_option_sync(
            stdin,
            next_request_id,
            state,
            signals,
            events,
            &session_id,
            "thought_level",
            &effort,
            RpcErrorKey::ChangeThinking,
            true,
        );
    }

    if !read_only && options.plan_mode != prev_plan_mode {
        let target_mode = effective_acp_mode(base_mode, options.plan_mode);
        if set_config_option_sync(
            stdin,
            next_request_id,
            state,
            signals,
            events,
            &session_id,
            "mode",
            target_mode,
            RpcErrorKey::OpenSession,
            true,
        ) {
            state.lock().plan_mode = options.plan_mode;
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn set_config_option_sync(
    stdin: &mut impl Write,
    next_request_id: &mut u64,
    state: &Mutex<AgyRuntimeState>,
    signals: &WriterSignals,
    events: &impl DriverEventSink,
    session_id: &str,
    config_id: &str,
    value: &str,
    error_key: RpcErrorKey,
    emit_error: bool,
) -> bool {
    let params = json!({
        "sessionId": session_id,
        "configId": config_id,
        "value": value,
    });
    let resp = match call_rpc_sync(
        stdin,
        next_request_id,
        state,
        signals,
        "session/set_config_option",
        params,
        CONFIG_TIMEOUT,
    ) {
        Ok(resp) => resp,
        Err(RpcCallError::Disconnected) => return false,
        Err(RpcCallError::Failed(error)) => {
            if emit_error {
                let _ = events.send(DriverEvent::Error(error_key.format(&error)));
            }
            return false;
        }
    };
    if let Some(error) = resp.get("error") {
        if emit_error {
            if is_auth_error(error) {
                let _ = events.send(DriverEvent::Error(tr!("errors.agy_auth_required")));
            } else {
                emit_rpc_error(error, error_key, events);
            }
        }
        return false;
    }
    if let Some(result) = resp.get("result") {
        let extracted = extract_config_state(result);
        let mut guard = state.lock();
        apply_extracted_config(&mut guard, extracted);
    }
    true
}

fn call_rpc_sync(
    stdin: &mut impl Write,
    next_request_id: &mut u64,
    state: &Mutex<AgyRuntimeState>,
    signals: &WriterSignals,
    method: &str,
    params: Value,
    timeout: Duration,
) -> Result<Value, RpcCallError> {
    *next_request_id += 1;
    let id = *next_request_id;
    let (tx, rx) = bounded(1);
    state.lock().pending_rpc.insert(id, tx);
    let payload = json!({
        "jsonrpc": "2.0",
        "id": id,
        "method": method,
        "params": params,
    });
    if let Err(error) = write_json_line(stdin, &payload) {
        state.lock().pending_rpc.remove(&id);
        return Err(RpcCallError::Failed(error.to_string()));
    }
    let deadline = Instant::now() + timeout;
    loop {
        select! {
            recv(rx) -> msg => return msg.map_err(|_| RpcCallError::Disconnected),
            recv(signals.shutdown) -> _ => {
                state.lock().pending_rpc.remove(&id);
                return Err(RpcCallError::Disconnected);
            }
            // The server may block this RPC on a request of its own (a
            // permission or an unsupported callback); answer it now rather
            // than after the RPC times out.
            recv(signals.urgent) -> msg => match msg {
                Ok(CommandMessage::Shutdown) => {
                    signals.stop.set(true);
                    state.lock().pending_rpc.remove(&id);
                    return Err(RpcCallError::Disconnected);
                }
                Ok(command) => {
                    if write_raw_reply(stdin, command).is_err() {
                        state.lock().pending_rpc.remove(&id);
                        return Err(RpcCallError::Disconnected);
                    }
                }
                // The reader exited; only a response it already delivered
                // can still arrive.
                Err(_) => {
                    state.lock().pending_rpc.remove(&id);
                    return rx.try_recv().map_err(|_| RpcCallError::Disconnected);
                }
            },
            default(deadline.saturating_duration_since(Instant::now())) => {
                state.lock().pending_rpc.remove(&id);
                return Err(RpcCallError::Failed(format!("{method} timed out")));
            }
        }
    }
}

fn emit_rpc_error(error: &Value, key: RpcErrorKey, events: &impl DriverEventSink) {
    let message = error
        .get("message")
        .and_then(Value::as_str)
        .unwrap_or("unknown error");
    let _ = events.send(DriverEvent::Error(key.format(message)));
}

#[allow(clippy::too_many_arguments)]
fn handle_acp_message(
    value: Value,
    state: &Mutex<AgyRuntimeState>,
    suppress_replay: &AtomicBool,
    commands: &Sender<CommandMessage>,
    events: &impl DriverEventSink,
    stream: &mut AgyStreamState,
    mode: RuntimeMode,
    read_only: bool,
    subagent_child: bool,
) {
    let method = value.get("method").and_then(Value::as_str);
    let id = value.get("id");

    match (id, method) {
        // Response to a Raku JSON-RPC request.
        (Some(id), None) => {
            let Some(num_id) = id.as_u64() else {
                return;
            };
            let waiter = state.lock().pending_rpc.remove(&num_id);
            if let Some(waiter) = waiter {
                // Clear replay suppression before unblocking `session/load` so
                // no subsequent live notifications are dropped.
                if suppress_replay.load(Ordering::Acquire) {
                    suppress_replay.store(false, Ordering::Release);
                }
                let _ = waiter.send(value);
                return;
            }
            let is_active_prompt = {
                let mut guard = state.lock();
                if guard.active_prompt_id == Some(num_id) {
                    guard.active_prompt_id = None;
                    true
                } else {
                    false
                }
            };
            if is_active_prompt {
                handle_prompt_response(&value, state, commands, events, stream);
            }
        }
        // Server -> client JSON-RPC request.
        (Some(raw_id), Some(method)) => {
            if method == "session/request_permission" {
                handle_permission_request(
                    raw_id.clone(),
                    value.get("params").unwrap_or(&Value::Null),
                    state,
                    commands,
                    events,
                    stream,
                    mode,
                    read_only,
                );
            } else if method == "elicitation/create" {
                handle_question_request(
                    raw_id.clone(),
                    value.get("params").unwrap_or(&Value::Null),
                    state,
                    commands,
                    events,
                    stream,
                    read_only || subagent_child,
                );
            } else {
                // Every JSON-RPC request carrying an `id` requires a reply so
                // the ACP server never blocks indefinitely on an unsupported
                // client callback.
                let _ = commands.send(CommandMessage::RespondErrorRaw {
                    raw_id: raw_id.clone(),
                    code: -32601,
                    message: format!("Method not found: {method}"),
                });
            }
        }
        // JSON-RPC notification (`session/update`).
        (None, Some(method)) => {
            if method == "session/update" {
                handle_session_update(
                    value.pointer("/params/update").unwrap_or(&Value::Null),
                    state,
                    suppress_replay,
                    events,
                    stream,
                    read_only,
                    subagent_child,
                );
            }
        }
        (None, None) => {}
    }
}

fn handle_prompt_response(
    value: &Value,
    state: &Mutex<AgyRuntimeState>,
    commands: &Sender<CommandMessage>,
    events: &impl DriverEventSink,
    stream: &mut AgyStreamState,
) {
    stream.close_blocks(events);
    let (plan_mode, read_only) = {
        let mut guard = state.lock();
        // agy closes its open forms with the prompt that raised them.
        guard.pending_questions.clear();
        guard.running_commands.clear();
        (guard.plan_mode, guard.read_only)
    };
    let saw_plan = stream.saw_plan_artifact;
    let saw_text = stream.saw_text;
    let turn_error = stream.turn_error.take();
    let declined_tool = stream.declined_tools.first().cloned();
    stream.reset_turn(events);

    if let Some(error) = value.get("error") {
        stream.abandon_predicted_turn();
        if is_auth_error(error) {
            let _ = events.send(DriverEvent::Error(tr!("errors.agy_auth_required")));
            let _ = commands.send(CommandMessage::Shutdown);
            let _ = events.send(DriverEvent::TurnFinished {
                success: false,
                summary: None,
                completion_token: None,
            });
            return;
        }
        let message = error
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or("Antigravity turn failed");
        let _ = events.send(DriverEvent::Error(tr!(
            "errors.provider_rejected_prompt_detail",
            provider = ProviderKind::Antigravity.display_name(),
            error = message
        )));
        let _ = events.send(DriverEvent::TurnFinished {
            success: false,
            summary: None,
            completion_token: None,
        });
        return;
    }

    if let Some(usage) = value
        .pointer("/result/usage")
        .filter(|usage| !usage.is_null())
    {
        state.lock().last_turn_usage = Some(usage.clone());
    }

    let stop_reason = value
        .pointer("/result/stopReason")
        .and_then(Value::as_str)
        .unwrap_or("");
    if let Some(error) = turn_error {
        stream.abandon_predicted_turn();
        // agy's model call failed but the prompt still ended normally: report
        // the provider's reason as the turn's failure, not as its reply.
        let provider = ProviderKind::Antigravity.display_name();
        let _ = events.send(DriverEvent::Error(tr!(
            "errors.provider_turn_error_detail",
            provider = provider,
            error = error
        )));
        let _ = events.send(DriverEvent::TurnFinished {
            success: false,
            summary: Some(tr!("errors.provider_complete_turn", provider = provider)),
            completion_token: None,
        });
        return;
    }
    if stop_reason == "end_turn"
        && !saw_text
        && let Some(tool) = declined_tool
    {
        // agy treats a declined tool as the end of its turn, so the turn
        // closes silently right after Read-only access refused one.
        stream.abandon_predicted_turn();
        let _ = events.send(DriverEvent::TurnFinished {
            success: false,
            summary: Some(tr!(
                "errors.agy_stopped_after_read_only_decline",
                provider = ProviderKind::Antigravity.display_name(),
                tool = tool
            )),
            completion_token: None,
        });
        return;
    }
    if stop_reason == "end_turn" {
        if plan_mode && !read_only && saw_plan {
            let _ = events.send(DriverEvent::PlanProposed { request_id: None });
        }
        let _ = events.send(DriverEvent::TurnFinished {
            success: true,
            summary: None,
            completion_token: stream.finish_predicted_turn(true),
        });
    } else {
        let summary = if stop_reason.is_empty() {
            tr!(
                "errors.provider_complete_turn",
                provider = ProviderKind::Antigravity.display_name()
            )
        } else {
            tr!("session.agent_stopped_reason", reason = stop_reason)
        };
        stream.finish_predicted_turn(false);
        let _ = events.send(DriverEvent::TurnFinished {
            success: false,
            summary: Some(summary),
            completion_token: None,
        });
    }
}

/// A server request's JSON-RPC id as Raku's request id. The raw id is kept for
/// the reply, which must preserve its type.
fn request_key(raw_id: &Value) -> String {
    match raw_id {
        Value::String(id) => id.clone(),
        other => other.to_string(),
    }
}

/// Raises Raku's question form for an `elicitation/create` request. Access mode
/// plays no part: a question is for the user even under full access.
fn handle_question_request(
    raw_id: Value,
    params: &Value,
    state: &Mutex<AgyRuntimeState>,
    commands: &Sender<CommandMessage>,
    events: &impl DriverEventSink,
    stream: &mut AgyStreamState,
    unattended: bool,
) {
    if unattended {
        // Nobody can answer a side chat, subagent, or scheduled run: skip the
        // question so the agent carries on with its own assumptions.
        let _ = commands.send(CommandMessage::RespondResultRaw {
            raw_id,
            result: questions::cancelled(),
        });
        return;
    }
    let Some((questions, form)) = questions::build_pending(params) else {
        // An error, unlike a cancel, makes agy ask in its reply instead.
        let _ = commands.send(CommandMessage::RespondErrorRaw {
            raw_id,
            code: -32602,
            message: "Unsupported elicitation form".to_owned(),
        });
        return;
    };
    stream.close_blocks(events);
    let request_id = request_key(&raw_id);
    state
        .lock()
        .pending_questions
        .insert(request_id.clone(), (raw_id, form));
    let _ = events.send(DriverEvent::UserInputRequested {
        request_id,
        questions,
        delivery: UserInputDelivery::CancellableRequest,
    });
}

#[allow(clippy::too_many_arguments)]
fn handle_permission_request(
    raw_id: Value,
    params: &Value,
    state: &Mutex<AgyRuntimeState>,
    commands: &Sender<CommandMessage>,
    events: &impl DriverEventSink,
    stream: &mut AgyStreamState,
    mode: RuntimeMode,
    read_only: bool,
) {
    let options: Vec<AcpPermissionOption> = params
        .get("options")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|opt| {
            let option_id = opt.get("optionId").and_then(Value::as_str)?.to_owned();
            let name = opt
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or(&option_id)
                .to_owned();
            let kind = opt
                .get("kind")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned();
            Some(AcpPermissionOption {
                option_id,
                name,
                kind,
            })
        })
        .collect();

    // Raku's own `subagent` and host-tool MCP calls enforce their own policy
    // in Raku itself (never prompting or bypassing host grants), even when
    // this runtime is `read_only`: the server only registers read-only host
    // tools for read-only launches, and non-Raku tools still hit `if read_only`.
    if stream
        .raku_mcp_bridge
        .as_deref()
        .is_some_and(|bridge| is_raku_mcp_permission(bridge, params))
    {
        let allow_id = if mode == RuntimeMode::FullAccess {
            options
                .iter()
                .find(|opt| opt.kind == "allow_always")
                .or_else(|| options.iter().find(|opt| opt.kind == "allow_once"))
        } else {
            options
                .iter()
                .find(|opt| opt.kind == "allow_once")
                .or_else(|| options.iter().find(|opt| opt.kind == "allow_always"))
        }
        .or_else(|| options.first())
        .map(|opt| opt.option_id.as_str());
        let result = match allow_id {
            Some(option_id) => {
                json!({ "outcome": { "outcome": "selected", "optionId": option_id } })
            }
            None => json!({ "outcome": { "outcome": "cancelled" } }),
        };
        let _ = commands.send(CommandMessage::RespondResultRaw { raw_id, result });
        return;
    }

    if read_only {
        stream.declined_tools.push(permission_title(params));
        let reject_id = options
            .iter()
            .find(|opt| matches!(opt.kind.as_str(), "reject_once" | "reject_always"))
            .map(|opt| opt.option_id.as_str());
        let result = match reject_id {
            Some(option_id) => {
                json!({ "outcome": { "outcome": "selected", "optionId": option_id } })
            }
            None => json!({ "outcome": { "outcome": "cancelled" } }),
        };
        let _ = commands.send(CommandMessage::RespondResultRaw { raw_id, result });
        return;
    }

    if mode == RuntimeMode::FullAccess {
        let allow_id = if mode == RuntimeMode::FullAccess {
            options
                .iter()
                .find(|opt| opt.kind == "allow_always")
                .or_else(|| options.iter().find(|opt| opt.kind == "allow_once"))
        } else {
            options
                .iter()
                .find(|opt| opt.kind == "allow_once")
                .or_else(|| options.iter().find(|opt| opt.kind == "allow_always"))
        }
        .or_else(|| options.first())
        .map(|opt| opt.option_id.as_str());
        let result = match allow_id {
            Some(option_id) => {
                json!({ "outcome": { "outcome": "selected", "optionId": option_id } })
            }
            None => json!({ "outcome": { "outcome": "cancelled" } }),
        };
        let _ = commands.send(CommandMessage::RespondResultRaw { raw_id, result });
        return;
    }

    let request_key = request_key(&raw_id);
    let title = permission_title(params);
    let detail = permission_detail(params);

    let driver_options: Vec<PermissionOption> = options
        .iter()
        .map(|opt| PermissionOption {
            id: opt.option_id.clone(),
            label: opt.name.clone(),
            allow: matches!(opt.kind.as_str(), "allow_once" | "allow_always"),
        })
        .collect();

    state
        .lock()
        .pending_permissions
        .insert(request_key.clone(), (raw_id, options));

    let _ = events.send(DriverEvent::Permission {
        request_id: request_key,
        title,
        detail,
        options: driver_options,
    });
}

/// Builds the permission card body: an optional `autoReview` escalation reason
/// (`agy` 1.5.25+), followed by `toolCall.content` diff hunks (`agy` 1.5.22+)
/// or the tool's raw input JSON.
fn permission_detail(params: &Value) -> String {
    let tool_call = params.get("toolCall").unwrap_or(&Value::Null);
    let header = auto_review_summary(params);
    let body = permission_content_diff(tool_call).or_else(|| {
        tool_call
            .get("rawInput")
            .or_else(|| tool_call.get("args"))
            .and_then(super::activity::format_json)
    });
    match (header, body) {
        (Some(header), Some(body)) if !body.is_empty() => format!("{header}\n\n{body}"),
        (Some(header), _) => header,
        (None, Some(body)) => body,
        (None, None) => String::new(),
    }
}

fn auto_review_summary(params: &Value) -> Option<String> {
    let review = params
        .pointer("/_meta/antigravity/autoReview")
        .or_else(|| params.pointer("/toolCall/_meta/antigravity/autoReview"))?;
    let decision = review
        .get("decision")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or_default();
    if decision != "escalated" {
        return None;
    }
    let mode = review
        .get("mode")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|mode| !mode.is_empty());
    let trigger = review.get("trigger").and_then(format_auto_review_trigger);
    let prefix = match mode {
        Some(mode) => format!("Escalated ({mode})"),
        None => "Escalated".to_owned(),
    };
    Some(match trigger {
        Some(trigger) => format!("{prefix}: {trigger}"),
        None => prefix,
    })
}

fn format_auto_review_trigger(trigger: &Value) -> Option<String> {
    if let Some(text) = trigger.as_str().map(str::trim).filter(|s| !s.is_empty()) {
        return Some(text.replace('_', " "));
    }
    let obj = trigger.as_object()?;
    let mut parts = Vec::new();
    if let Some(kind) = obj
        .get("type")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        parts.push(kind.replace('_', " "));
    }
    for key in ["reason", "detail", "message", "rule", "path"] {
        if let Some(value) = obj
            .get(key)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            parts.push(value.to_owned());
        }
    }
    (!parts.is_empty()).then(|| parts.join(" — "))
}

/// Renders ACP `type == "diff"` preview hunks from `toolCall.content` into a
/// compact monospace diff for the permission card.
fn permission_content_diff(tool_call: &Value) -> Option<String> {
    const MAX_DIFF_LINES: usize = 48;
    let items = tool_call.get("content").and_then(Value::as_array)?;
    let mut out = Vec::new();
    let mut last_path: Option<&str> = None;
    let mut rendered_any = false;
    for item in items {
        if item.get("type").and_then(Value::as_str) != Some("diff") {
            continue;
        }
        let old_text = item.get("oldText").and_then(Value::as_str);
        let new_text = item.get("newText").and_then(Value::as_str);
        if old_text.is_none() && new_text.is_none() {
            continue;
        }
        rendered_any = true;
        if let Some(path) = item
            .get("path")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|path| !path.is_empty())
            && last_path != Some(path)
        {
            if !out.is_empty() {
                out.push(String::new());
            }
            out.push(format!("--- {path}"));
            last_path = Some(path);
        } else if !out.is_empty() {
            out.push("@@".to_owned());
        }
        format_compact_hunk(
            old_text.unwrap_or_default(),
            new_text.unwrap_or_default(),
            &mut out,
            MAX_DIFF_LINES,
        );
        if out.len() >= MAX_DIFF_LINES {
            out.truncate(MAX_DIFF_LINES);
            out.push("…".to_owned());
            break;
        }
    }
    (rendered_any && !out.is_empty()).then(|| out.join("\n"))
}

fn format_compact_hunk(old_text: &str, new_text: &str, out: &mut Vec<String>, limit: usize) {
    let old_lines: Vec<&str> = old_text.lines().collect();
    let new_lines: Vec<&str> = new_text.lines().collect();
    let prefix = old_lines
        .iter()
        .zip(&new_lines)
        .take_while(|(a, b)| a == b)
        .count();
    let old_rem = &old_lines[prefix..];
    let new_rem = &new_lines[prefix..];
    let suffix = old_rem
        .iter()
        .rev()
        .zip(new_rem.iter().rev())
        .take_while(|(a, b)| a == b)
        .count();
    let old_mid = &old_rem[..old_rem.len().saturating_sub(suffix)];
    let new_mid = &new_rem[..new_rem.len().saturating_sub(suffix)];

    let ctx_before = prefix.saturating_sub(1);
    for line in &old_lines[ctx_before..prefix] {
        if out.len() >= limit {
            return;
        }
        out.push(format!(" {line}"));
    }
    for line in old_mid {
        if out.len() >= limit {
            return;
        }
        out.push(format!("-{line}"));
    }
    for line in new_mid {
        if out.len() >= limit {
            return;
        }
        out.push(format!("+{line}"));
    }
    let suffix_start = old_lines.len().saturating_sub(suffix);
    for line in old_lines[suffix_start..].iter().take(1) {
        if out.len() >= limit {
            return;
        }
        out.push(format!(" {line}"));
    }
}

/// What a permission request asks to run: its tool call's title, or the
/// tool's name.
fn permission_title(params: &Value) -> String {
    let tool_call = params.get("toolCall").unwrap_or(&Value::Null);
    tool_call
        .get("title")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|title| !title.is_empty())
        .or_else(|| tool_call.get("name").and_then(Value::as_str))
        .unwrap_or("Tool")
        .to_owned()
}

fn handle_session_update(
    update: &Value,
    state: &Mutex<AgyRuntimeState>,
    suppress_replay: &AtomicBool,
    events: &impl DriverEventSink,
    stream: &mut AgyStreamState,
    read_only: bool,
    subagent_child: bool,
) {
    let Some(kind) = update.get("sessionUpdate").and_then(Value::as_str) else {
        return;
    };
    if suppress_replay.load(Ordering::Acquire) && is_replay_update_kind(kind) {
        return;
    }

    match kind {
        "available_commands_update" => {
            let commands = update
                .get("availableCommands")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .filter_map(|cmd| {
                    let name = cmd
                        .get("name")
                        .and_then(Value::as_str)?
                        .trim()
                        .trim_start_matches('/')
                        .to_owned();
                    if name.is_empty() {
                        return None;
                    }
                    let description = cmd
                        .get("description")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .trim()
                        .to_owned();
                    Some(ReportedCommand {
                        name,
                        description,
                        ..Default::default()
                    })
                })
                .collect();
            let _ = events.send(DriverEvent::AvailableCommands(commands));
        }
        "usage_update" => {
            let used = update.get("used").and_then(Value::as_u64);
            let size = update.get("size").and_then(Value::as_u64);
            if let (Some(used), Some(size)) = (used, size) {
                state.lock().last_usage = Some((used, size));
            }
            if used.is_some() || size.is_some() {
                let _ = events.send(DriverEvent::UsageUpdated {
                    context_tokens: used,
                    context_window: size,
                });
            }
        }
        "session_info_update" => {
            if !subagent_child
                && let Some(title) = update
                    .get("title")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|title| !title.is_empty())
            {
                let _ = events.send(DriverEvent::AutoTitleUpdated(Some(title.to_owned())));
            }
        }
        "config_option_update" => {
            let extracted = extract_config_state(update);
            let mut guard = state.lock();
            apply_extracted_config(&mut guard, extracted);
        }
        "current_mode_update" => {
            if !read_only && let Some(mode_id) = update.get("currentModeId").and_then(Value::as_str)
            {
                state.lock().plan_mode = mode_id == "plan";
            }
        }
        "agent_thought_chunk" => {
            if let Some(text) = extract_chunk_text(update) {
                stream.append_reasoning(text, events);
            }
        }
        "agent_message_chunk" => {
            stream.close_reasoning(events);
            if let Some(text) = extract_chunk_text(update)
                && !text.is_empty()
            {
                if let Some(error) = agy_turn_error(text) {
                    stream.close_text(events);
                    stream.turn_error = Some(error.to_owned());
                    // A reply already under way keeps the error in its text,
                    // where it was raised; a turn with no reply shows it as
                    // the failure's detail instead.
                    if !stream.saw_text {
                        return;
                    }
                }
                stream.append_text(text, events);
            }
        }
        "tool_call" | "tool_call_update" => {
            stream.close_blocks(events);
            let Some(tool_call_id) = update
                .get("toolCallId")
                .and_then(Value::as_str)
                .filter(|id| !id.is_empty())
            else {
                return;
            };
            let entry = stream
                .tool_calls
                .entry(tool_call_id.to_owned())
                .or_insert_with(|| AcpToolCallState {
                    tool_call_id: tool_call_id.to_owned(),
                    ..Default::default()
                });
            if let Some(name) = update.get("name").and_then(Value::as_str)
                && !name.is_empty()
            {
                entry.name = name.to_owned();
            }
            if let Some(title) = update.get("title").and_then(Value::as_str)
                && !title.trim().is_empty()
            {
                entry.title = title.trim().to_owned();
            }
            if let Some(acp_kind) = update.get("kind").and_then(Value::as_str)
                && !acp_kind.is_empty()
            {
                entry.kind = acp_kind.to_owned();
            }
            if let Some(status) = update.get("status").and_then(Value::as_str) {
                entry.status = Some(status.to_owned());
            }
            if let Some(args) = update.get("args")
                && !args.is_null()
            {
                if args
                    .pointer("/ArtifactMetadata/RequestFeedback")
                    .and_then(Value::as_bool)
                    == Some(true)
                {
                    stream.saw_plan_artifact = true;
                }
                entry.args = Some(args.clone());
            }
            if let Some(raw_input) = update.get("rawInput")
                && !raw_input.is_null()
            {
                if raw_input
                    .pointer("/ArtifactMetadata/RequestFeedback")
                    .and_then(Value::as_bool)
                    == Some(true)
                {
                    stream.saw_plan_artifact = true;
                }
                entry.raw_input = Some(raw_input.clone());
            }
            if let Some(raw_output) = update.get("rawOutput")
                && !raw_output.is_null()
            {
                entry.raw_output = Some(raw_output.clone());
            }
            if let Some(content) = update.get("content")
                && !content.is_null()
            {
                entry.content = Some(content.clone());
            }
            if let Some(bridge) = &stream.raku_mcp_bridge
                && let Some((raku_tool, inner_args)) =
                    raku_mcp_call(&entry.name, entry.raw_input.as_ref(), entry.args.as_ref())
                && bridge.hosts_tool(raku_tool)
            {
                let terminal = matches!(
                    entry.status.as_deref(),
                    Some("completed" | "failed" | "error" | "cancelled")
                );
                if terminal {
                    bridge.retire(&entry.tool_call_id);
                } else if !entry.subagent_announced {
                    entry.subagent_announced = true;
                    bridge.announce(&entry.tool_call_id, raku_tool, inner_args.clone());
                }
            }
            track_running_command(entry, &mut state.lock().running_commands);
            let item = normalize_tool_call(entry);
            let _ = events.send(DriverEvent::RichActivity(item));
        }
        "plan" => {
            stream.close_blocks(events);
            if let Some(item) = normalize_plan_update(update) {
                let _ = events.send(DriverEvent::RichActivity(item));
            }
        }
        _ => {}
    }
}

/// Keeps `running` in step with one tool call. A call waiting on permission is
/// `pending` and has no process, so its launch counts from when it returns to
/// `in_progress`.
fn track_running_command(call: &AcpToolCallState, running: &mut HashMap<String, RunningCommand>) {
    let command = call
        .raw_input
        .as_ref()
        .or(call.args.as_ref())
        .and_then(|input| input.get("CommandLine"))
        .and_then(Value::as_str);
    match (call.status.as_deref(), command) {
        (Some("in_progress"), Some(command)) => {
            running
                .entry(call.tool_call_id.clone())
                .or_insert_with(|| RunningCommand {
                    command: command.to_owned(),
                    launched_at_ms: unix_time_millis(),
                });
        }
        (Some("in_progress"), None) => {}
        _ => {
            running.remove(&call.tool_call_id);
        }
    }
}

fn is_replay_update_kind(kind: &str) -> bool {
    matches!(
        kind,
        "user_message_chunk"
            | "agent_message_chunk"
            | "agent_thought_chunk"
            | "tool_call"
            | "tool_call_update"
            | "plan"
    )
}

fn extract_chunk_text(update: &Value) -> Option<&str> {
    let content = update.get("content")?;
    if let Some(text) = content.get("text").and_then(Value::as_str) {
        return Some(text);
    }
    content.as_str()
}

fn normalize_tool_call(state: &AcpToolCallState) -> ActivityItem {
    let raku_call = raku_mcp_call(&state.name, state.raw_input.as_ref(), state.args.as_ref());
    let (kind, raw_args, title, tool_name) = if let Some((raku_tool, inner_args)) = raku_call {
        (
            ActivityKind::Tool,
            Some(inner_args),
            raku_tool.to_owned(),
            Some(format!("mcp__{RAKU_MCP_SERVER}__{raku_tool}")),
        )
    } else {
        let by_name = if state.name.is_empty() {
            ActivityKind::Tool
        } else {
            super::support::classify_tool(&state.name)
        };
        let kind = if by_name != ActivityKind::Tool {
            by_name
        } else {
            match state.kind.as_str() {
                "execute" => ActivityKind::Command,
                "edit" => ActivityKind::FileChange,
                "read" => ActivityKind::FileRead,
                "search" => ActivityKind::FileSearch,
                "fetch" => ActivityKind::Search,
                "think" => ActivityKind::Reasoning,
                _ => ActivityKind::Tool,
            }
        };
        let raw_args = state.raw_input.as_ref().or(state.args.as_ref());
        let title = (state.name == ASK_QUESTION_TOOL)
            .then(|| ASK_QUESTION_TOOL.to_owned())
            .or_else(|| super::activity::input_title(raw_args))
            .or_else(|| (!state.title.is_empty()).then(|| state.title.clone()))
            .or_else(|| (!state.name.is_empty()).then(|| state.name.clone()))
            .unwrap_or_else(|| "Tool".to_owned());
        let tool_name = (!state.name.is_empty()).then(|| state.name.clone());
        (kind, raw_args, title, tool_name)
    };

    let unwrapped_output =
        unwrap_acp_output(kind, state.raw_output.as_ref(), state.content.as_ref());
    let exit_code_failed = state
        .raw_output
        .as_ref()
        .and_then(|out| out.get("exit_code").and_then(Value::as_i64))
        .is_some_and(|code| code != 0);
    let failed = matches!(state.status.as_deref(), Some("failed" | "error")) || exit_code_failed;
    let complete = matches!(
        state.status.as_deref(),
        Some("completed" | "failed" | "error" | "cancelled")
    );

    super::activity::tool_activity(
        Some(state.tool_call_id.clone()),
        kind,
        title,
        raw_args,
        unwrapped_output.as_ref(),
        state.content.as_ref(),
        failed,
        complete,
    )
    .with_tool_name(tool_name.as_deref())
}

fn unwrap_acp_output(
    kind: ActivityKind,
    raw_output: Option<&Value>,
    content: Option<&Value>,
) -> Option<Value> {
    let normalize = |value: Value| -> Value {
        if kind == ActivityKind::FileRead {
            normalize_agy_read_value(value)
        } else {
            value
        }
    };
    if let Some(raw_output) = raw_output {
        if let Some(text) = raw_output.get("output").and_then(Value::as_str) {
            return Some(normalize(Value::String(text.to_owned())));
        }
        return Some(normalize(raw_output.clone()));
    }
    let content = content?;
    if let Some(items) = content.as_array() {
        let unwrapped: Vec<Value> = items
            .iter()
            .filter_map(|item| {
                if item.get("type").and_then(Value::as_str) == Some("content") {
                    item.get("content").cloned()
                } else {
                    Some(item.clone())
                }
            })
            .collect();
        return Some(normalize(Value::Array(unwrapped)));
    }
    Some(normalize(content.clone()))
}

/// Strips Antigravity's `Created At` / `Completed At` / `Showing lines` header
/// and converts `<line>: <code>` gutters into Raku's `<line>\t<code>` form so
/// `read_range` and the syntax-highlighted file preview recognize them.
fn normalize_agy_read_value(value: Value) -> Value {
    match value {
        Value::String(text) => Value::String(normalize_agy_read_text(&text)),
        Value::Array(items) => Value::Array(
            items
                .into_iter()
                .map(|item| {
                    if item.get("type").and_then(Value::as_str) == Some("text")
                        && let Some(text) = item.get("text").and_then(Value::as_str)
                    {
                        let mut clone = item.clone();
                        clone["text"] = Value::String(normalize_agy_read_text(text));
                        clone
                    } else {
                        item
                    }
                })
                .collect(),
        ),
        other => other,
    }
}

fn normalize_agy_read_text(text: &str) -> String {
    let mut lines = text.lines().peekable();
    if lines
        .peek()
        .is_some_and(|line| line.starts_with("Created At: "))
    {
        lines.next();
        if lines
            .peek()
            .is_some_and(|line| line.starts_with("Completed At: "))
        {
            lines.next();
        }
    }
    let had_showing_header = lines
        .peek()
        .is_some_and(|line| line.starts_with("Showing lines "));
    if had_showing_header {
        lines.next();
    }
    let remaining: Vec<&str> = lines.collect();
    if remaining.is_empty() {
        return text.to_owned();
    }
    fn parse_colon_gutter(line: &str) -> Option<(u32, &str)> {
        let trimmed = line.trim_start_matches(' ');
        let digits = trimmed.bytes().take_while(u8::is_ascii_digit).count();
        if digits == 0 || digits > 7 {
            return None;
        }
        let rest = trimmed.get(digits..)?;
        let code = rest
            .strip_prefix(": ")
            .or_else(|| (rest == ":").then_some(""))?;
        Some((trimmed.get(..digits)?.parse().ok()?, code))
    }
    let non_empty = remaining.iter().filter(|l| !l.trim().is_empty()).count();
    let numbered = remaining
        .iter()
        .filter(|l| !l.trim().is_empty() && parse_colon_gutter(l).is_some())
        .count();
    if non_empty == 0 || (!had_showing_header && numbered * 4 < non_empty * 3) {
        return text.to_owned();
    }
    remaining
        .into_iter()
        .map(|line| match parse_colon_gutter(line) {
            Some((num, code)) => format!("{num}\t{code}"),
            None => line.to_owned(),
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn normalize_plan_update(update: &Value) -> Option<ActivityItem> {
    let entries = update.get("entries").and_then(Value::as_array)?;
    let steps: Vec<PlanStep> = entries
        .iter()
        .filter_map(|entry| {
            let text = ["content", "step", "subject", "title", "text"]
                .iter()
                .find_map(|key| entry.get(key).and_then(Value::as_str))?
                .trim();
            (!text.is_empty()).then(|| PlanStep {
                text: text.to_owned(),
                status: PlanStepStatus::from_wire(entry.get("status").and_then(Value::as_str)),
            })
        })
        .collect();
    if steps.is_empty() {
        return None;
    }
    Some(
        ActivityItem::new(
            Some("agy-plan".into()),
            ActivityKind::Plan,
            tr!("activity.plan_updated"),
            None,
            true,
        )
        .with_plan_steps(steps),
    )
}

/// The session's current ACP mode from a `session/new`, `session/resume` or
/// `session/load` result: `modes.currentModeId`, else the `mode` config option.
fn extract_current_mode(value: &Value) -> Option<String> {
    let from_modes = value
        .pointer("/modes/currentModeId")
        .and_then(Value::as_str);
    let from_config = || {
        value
            .get("configOptions")
            .and_then(Value::as_array)?
            .iter()
            .find(|entry| {
                entry.get("id").and_then(Value::as_str) == Some("mode")
                    || entry.get("category").and_then(Value::as_str) == Some("mode")
            })?
            .get("currentValue")
            .and_then(Value::as_str)
    };
    from_modes
        .or_else(from_config)
        .map(str::trim)
        .filter(|mode| !mode.is_empty())
        .map(str::to_owned)
}

struct ExtractedConfig {
    current_model: Option<String>,
    has_thought_level: bool,
    current_effort: Option<String>,
    thought_levels: Vec<String>,
}

fn apply_extracted_config(state: &mut AgyRuntimeState, cfg: ExtractedConfig) {
    let saw_model = cfg.current_model.is_some();
    if let Some(model) = cfg.current_model {
        state.current_model = Some(model);
    }
    if cfg.has_thought_level {
        state.current_effort = cfg.current_effort;
        state.thought_levels = cfg.thought_levels;
    } else if saw_model {
        // Standalone models (e.g. `gpt-oss-120b-medium`) omit `thought_level`
        // from `configOptions` altogether; clear stale state from a prior model.
        state.current_effort = None;
        state.thought_levels.clear();
    }
}

fn extract_config_state(value: &Value) -> ExtractedConfig {
    let options = value
        .get("configOptions")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or_default();
    let mut current_model = None;
    let mut has_thought_level = false;
    let mut current_effort = None;
    let mut thought_levels = Vec::new();
    for entry in options {
        let id = entry.get("id").and_then(Value::as_str).unwrap_or_default();
        let category = entry.get("category").and_then(Value::as_str).unwrap_or(id);
        let current = entry
            .get("currentValue")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|v| !v.is_empty())
            .map(str::to_owned);
        if category == "model" || id == "model" {
            current_model = current;
        } else if category == "thought_level" || id == "thought_level" {
            has_thought_level = true;
            current_effort = current;
            thought_levels = entry
                .get("options")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .filter_map(|opt| {
                    opt.get("value")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|v| !v.is_empty())
                        .map(str::to_owned)
                })
                .collect();
        }
    }
    ExtractedConfig {
        current_model,
        has_thought_level,
        current_effort,
        thought_levels,
    }
}

/// The `model` option values a session response advertises, or empty when it
/// lists none.
fn offered_model_ids(value: &Value) -> Vec<String> {
    value
        .get("configOptions")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .find(|entry| {
            entry.get("category").and_then(Value::as_str) == Some("model")
                || entry.get("id").and_then(Value::as_str) == Some("model")
        })
        .and_then(|entry| entry.get("options"))
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|option| option.get("value").and_then(Value::as_str))
        .map(|id| id.trim().to_owned())
        .filter(|id| !id.is_empty())
        .collect()
}

/// The model to switch to for `requested`, plus the effort an effort-suffixed
/// id carried. `None` means the session does not offer it at all, so the
/// session keeps its own model. An empty `offered` list cannot be checked, so
/// the request goes through as is.
fn resolve_requested_model<'a>(
    requested: &'a str,
    offered: &[String],
) -> Option<(&'a str, Option<&'a str>)> {
    if offered.is_empty() || offered.iter().any(|id| id == requested) {
        return Some((requested, None));
    }
    let (stem, effort) = crate::model_catalog::split_agy_effort_suffix(requested)?;
    offered
        .iter()
        .any(|id| id == stem)
        .then_some((stem, Some(effort)))
}

fn clamp_thought_level(
    requested: Option<&str>,
    supported: &[String],
    fallback: Option<&str>,
) -> Option<String> {
    if supported.is_empty() {
        return None;
    }
    if let Some(req) = requested {
        if supported.iter().any(|item| item == req) {
            return Some(req.to_owned());
        }
        if let Some(pos) = EFFORT_ORDER.iter().position(|level| *level == req) {
            for candidate in EFFORT_ORDER[..pos].iter().rev() {
                if supported.iter().any(|item| item == candidate) {
                    return Some((*candidate).to_owned());
                }
            }
        }
    }
    if let Some(fb) = fallback
        && supported.iter().any(|item| item == fb)
    {
        return Some(fb.to_owned());
    }
    supported.first().cloned()
}

fn acp_mode_for(mode: RuntimeMode) -> &'static str {
    match mode {
        RuntimeMode::Ask => "default",
        RuntimeMode::AutoAcceptEdits => "accept-edits",
        RuntimeMode::Auto | RuntimeMode::FullAccess => "auto",
    }
}

fn effective_acp_mode(base_mode: RuntimeMode, plan_mode: bool) -> &'static str {
    if plan_mode {
        "plan"
    } else {
        acp_mode_for(base_mode)
    }
}

fn extract_agent_capabilities(init_result: &Value) -> AgyAgentCapabilities {
    let caps = init_result.get("agentCapabilities").unwrap_or(&Value::Null);
    AgyAgentCapabilities {
        mcp_http: caps
            .pointer("/mcpCapabilities/http")
            .and_then(Value::as_bool)
            .unwrap_or(false),
        prompt_audio: caps
            .pointer("/promptCapabilities/audio")
            .and_then(Value::as_bool)
            .unwrap_or(false),
        embedded_context: caps
            .pointer("/promptCapabilities/embeddedContext")
            .and_then(Value::as_bool)
            .unwrap_or(false),
        session_fork: caps
            .pointer("/sessionCapabilities/fork")
            .is_some_and(Value::is_object),
        auto_review: caps
            .pointer("/_meta/antigravity/autoReview")
            .and_then(Value::as_bool)
            .unwrap_or(false),
    }
}

fn fork_session_rpc(
    stdin: &mut impl Write,
    next_request_id: &mut u64,
    state: &Mutex<AgyRuntimeState>,
    signals: &WriterSignals,
    cwd: &str,
    base_instructions: &str,
    turns_to_remove: usize,
) -> Result<ProviderResumeCursor, String> {
    if turns_to_remove > 0 {
        return Err(tr!(
            "errors.provider_turn_branching_unsupported",
            provider = ProviderKind::Antigravity.display_name()
        ));
    }
    let (session_id, caps) = {
        let guard = state.lock();
        (guard.session_id.clone(), guard.capabilities)
    };
    let Some(session_id) = session_id else {
        return Err(tr!(
            "errors.provider_initialize_session",
            provider = ProviderKind::Antigravity.display_name()
        ));
    };
    if !caps.session_fork {
        return Err(tr!(
            "errors.provider_turn_branching_unsupported",
            provider = ProviderKind::Antigravity.display_name()
        ));
    }
    let params = json!({
        "sessionId": session_id,
        "cwd": cwd,
        "mcpServers": [],
        "_meta": {
            "antigravity": {
                "systemPrompt": {
                    "append": base_instructions,
                }
            }
        }
    });
    let resp = call_rpc_sync(
        stdin,
        next_request_id,
        state,
        signals,
        "session/fork",
        params,
        HANDSHAKE_TIMEOUT,
    )
    .map_err(|err| match err {
        RpcCallError::Disconnected => "Antigravity driver stopped before forking".to_owned(),
        RpcCallError::Failed(message) => message,
    })?;
    if let Some(error) = resp.get("error") {
        let message = error
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or("Antigravity fork failed");
        return Err(message.to_owned());
    }
    let Some(fork_session_id) = resp
        .pointer("/result/sessionId")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|id| !id.is_empty())
        .map(str::to_owned)
    else {
        return Err(tr!(
            "errors.provider_no_session_id",
            provider = ProviderKind::Antigravity.display_name()
        ));
    };
    // Close the newly forked handle on this process so it does not stay pinned
    // in memory; the forked task opens it cleanly via `session/resume`.
    let _ = call_rpc_sync(
        stdin,
        next_request_id,
        state,
        signals,
        "session/close",
        json!({ "sessionId": fork_session_id }),
        Duration::from_secs(5),
    );
    Ok(ProviderResumeCursor::Antigravity {
        session_id: fork_session_id,
    })
}

fn is_session_not_found_error(error: &Value) -> bool {
    error.get("code").and_then(Value::as_i64) == Some(-32002)
}

fn is_auth_error(error: &Value) -> bool {
    if error.get("code").and_then(Value::as_i64) == Some(-32000) {
        return true;
    }
    let msg = error
        .get("message")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_ascii_lowercase();
    msg.contains("authentication required")
        || msg.contains("not authenticated")
        || msg.contains("unauthenticated")
        || msg.contains("login required")
}

/// The text block plus multimodal blocks for `@` mentions naming readable
/// images, and (when advertised by `initialize`) audio, PDF, and video files.
/// Mentions are project-relative when the file is inside the project
/// (`dropped_file_mention`), so relative paths resolve against the session's
/// `cwd`, never the daemon's working directory.
fn build_prompt_blocks(text: &str, cwd: &Path, caps: AgyAgentCapabilities) -> Vec<Value> {
    use super::prompt_images::PromptMediaKind;

    // `agy` 1.5.27 introduced `audio` prompt blocks and embedded `video/*` /
    // `application/pdf` resources together behind `promptCapabilities.audio`.
    let include_audio = caps.prompt_audio;
    let include_embedded = caps.prompt_audio && caps.embedded_context;
    std::iter::once(json!({ "type": "text", "text": text }))
        .chain(
            super::prompt_images::encoded_media(text, cwd, include_audio, include_embedded)
                .into_iter()
                .filter_map(|item| match item.kind {
                    PromptMediaKind::Image => Some(json!({
                        "type": "image",
                        "data": item.data,
                        "mimeType": item.mime,
                    })),
                    PromptMediaKind::Audio => Some(json!({
                        "type": "audio",
                        "data": item.data,
                        "mimeType": item.mime,
                    })),
                    PromptMediaKind::Pdf | PromptMediaKind::Video => {
                        let uri = url::Url::from_file_path(&item.path)
                            .ok()
                            .map(String::from)?;
                        Some(json!({
                            "type": "resource",
                            "resource": {
                                "uri": uri,
                                "mimeType": item.mime,
                                "blob": item.data,
                            }
                        }))
                    }
                }),
        )
        .collect()
}

fn write_json_line(writer: &mut impl Write, value: &Value) -> std::io::Result<()> {
    serde_json::to_writer(&mut *writer, value)?;
    writer.write_all(b"\n")?;
    writer.flush()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::driver::test_event_channel;

    fn samples() -> Value {
        serde_json::from_str(include_str!("fixtures/agy_acp_samples.json"))
            .expect("agy fixture json must parse")
    }

    #[test]
    fn reads_current_mode_from_modes_or_config_options() {
        assert_eq!(
            extract_current_mode(&json!({ "modes": { "currentModeId": "auto" } })).as_deref(),
            Some("auto")
        );
        assert_eq!(
            extract_current_mode(&json!({
                "configOptions": [{ "id": "mode", "category": "mode", "currentValue": "plan" }]
            }))
            .as_deref(),
            Some("plan")
        );
        // A resume result with no mode is unknown, never assumed `default`,
        // so the handshake sets the requested mode explicitly.
        assert_eq!(extract_current_mode(&json!({})), None);
    }

    #[test]
    fn parses_session_new_config_options_camel_case_only() {
        let fixtures = samples();
        let cfg = extract_config_state(&fixtures["session_new_result"]);
        assert_eq!(cfg.current_model.as_deref(), Some("gemini-4-neon"));
        assert_eq!(cfg.current_effort.as_deref(), Some("high"));
        assert_eq!(cfg.thought_levels, ["low", "medium", "high", "xhigh"]);

        let mut runtime = AgyRuntimeState::default();
        apply_extracted_config(&mut runtime, cfg);
        // Switching to a standalone model without `thought_level` clears stale
        // effort state from the previous model.
        let standalone = extract_config_state(&json!({
            "configOptions": [{
                "id": "model",
                "category": "model",
                "currentValue": "gpt-oss-120b-medium",
                "options": []
            }]
        }));
        apply_extracted_config(&mut runtime, standalone);
        assert_eq!(
            runtime.current_model.as_deref(),
            Some("gpt-oss-120b-medium")
        );
        assert_eq!(runtime.current_effort, None);
        assert!(runtime.thought_levels.is_empty());
    }

    #[test]
    fn unknown_server_request_replies_with_method_not_found_and_read_output_normalizes() {
        let state = Mutex::new(AgyRuntimeState::default());
        let suppress = AtomicBool::new(false);
        let (commands, cmd_rx) = unbounded();
        let (events, rx) = test_event_channel();
        let mut stream = AgyStreamState::default();

        handle_acp_message(
            json!({
                "jsonrpc": "2.0",
                "id": "req-99",
                "method": "fs/read_text_file",
                "params": { "path": "/tmp/x" }
            }),
            &state,
            &suppress,
            &commands,
            &events,
            &mut stream,
            RuntimeMode::Ask,
            false,
            false,
        );
        let cmd = cmd_rx.try_recv().expect("method-not-found reply");
        assert!(matches!(
            cmd,
            CommandMessage::RespondErrorRaw { raw_id, code: -32601, .. }
                if raw_id == json!("req-99")
        ));

        handle_acp_message(
            json!({
                "jsonrpc": "2.0",
                "method": "session/update",
                "params": {
                    "sessionId": "s1",
                    "update": {
                        "sessionUpdate": "tool_call_update",
                        "toolCallId": "read-1",
                        "name": "read_file",
                        "kind": "read",
                        "status": "completed",
                        "rawInput": { "Path": "/work/src/lib.rs", "StartLine": 10, "EndLine": 12 },
                        "rawOutput": {
                            "output": "Created At: 2026-11-26T20:00:00+09:00\nCompleted At: 2026-11-26T20:00:01+09:00\nShowing lines 10-12 of 90\n10: fn a() {}\n11: \n12: fn b() {}\n"
                        }
                    }
                }
            }),
            &state,
            &suppress,
            &commands,
            &events,
            &mut stream,
            RuntimeMode::Ask,
            false,
            false,
        );
        let ev = rx.try_recv().expect("rich activity");
        let DriverEvent::RichActivity(item) = ev else {
            panic!("expected RichActivity, got {ev:?}");
        };
        assert_eq!(item.kind, ActivityKind::FileRead);
        assert_eq!(
            item.read_range,
            Some(raku_protocol::model::ActivityReadRange { start: 10, end: 12 })
        );
        assert_eq!(
            item.output.as_deref(),
            Some("10\tfn a() {}\n11\t\n12\tfn b() {}")
        );
    }

    #[test]
    fn running_commands_follow_tool_call_status() {
        let mut running = HashMap::new();
        let mut call = AcpToolCallState {
            tool_call_id: "call".into(),
            raw_input: Some(json!({"CommandLine": "npm run dev"})),
            ..Default::default()
        };
        for (status, expected) in [
            ("in_progress", true),
            ("pending", false),
            ("in_progress", true),
            ("failed", false),
        ] {
            call.status = Some(status.into());
            track_running_command(&call, &mut running);
            assert_eq!(running.contains_key("call"), expected, "{status}");
        }

        // Later progress keeps the launch time the process is matched by.
        call.status = Some("in_progress".into());
        track_running_command(&call, &mut running);
        running.get_mut("call").unwrap().launched_at_ms = 7;
        track_running_command(&call, &mut running);
        assert_eq!(running["call"].launched_at_ms, 7);

        // Tools without a command line have no process to stop.
        call.tool_call_id = "read".into();
        call.raw_input = Some(json!({"Path": "a.rs"}));
        track_running_command(&call, &mut running);
        assert!(!running.contains_key("read"));
    }

    #[test]
    fn streams_thoughts_text_tools_commands_usage_and_title() {
        let fixtures = samples();
        let state = Mutex::new(AgyRuntimeState {
            active_prompt_id: Some(10),
            ..Default::default()
        });
        let suppress = AtomicBool::new(false);
        let (commands, _cmd_rx) = unbounded();
        let (events, rx) = test_event_channel();
        let mut stream = AgyStreamState::default();

        for key in [
            "available_commands_update",
            "usage_update",
            "session_info_update",
            "agent_thought_chunk",
            "tool_call",
            "tool_call_completed",
            "agent_message_chunk",
            "prompt_end_turn",
        ] {
            handle_acp_message(
                fixtures[key].clone(),
                &state,
                &suppress,
                &commands,
                &events,
                &mut stream,
                RuntimeMode::Ask,
                false,
                false,
            );
        }

        let emitted: Vec<_> = rx.try_iter().collect();
        assert!(emitted.iter().any(|e| matches!(
            e,
            DriverEvent::AvailableCommands(cmds) if cmds.len() == 2 && cmds[0].name == "goal"
        )));
        assert!(emitted.iter().any(|e| matches!(
            e,
            DriverEvent::UsageUpdated {
                context_tokens: Some(10538),
                context_window: Some(1048576)
            }
        )));
        assert!(emitted.iter().any(|e| matches!(
            e,
            DriverEvent::AutoTitleUpdated(Some(title)) if title == "Shell Command Execution Test"
        )));
        assert!(
            emitted
                .iter()
                .any(|e| matches!(e, DriverEvent::ReasoningStarted { .. }))
        );
        assert!(emitted.iter().any(|e| matches!(
            e,
            DriverEvent::ReasoningBlockDelta { delta, .. } if delta == "Checking workspace state."
        )));
        assert!(
            emitted
                .iter()
                .any(|e| matches!(e, DriverEvent::ReasoningCompleted { .. }))
        );
        assert!(emitted.iter().any(|e| matches!(
            e,
            DriverEvent::RichActivity(item) if item.complete && !item.failed && item.kind == ActivityKind::Command
        )));
        assert!(emitted.iter().any(|e| matches!(
            e,
            DriverEvent::TextDelta(text) if text == "BANANA"
        )));
        assert!(emitted.iter().any(|e| matches!(
            e,
            DriverEvent::TurnFinished {
                success: true,
                summary: None,
                ..
            }
        )));
    }

    #[test]
    fn goal_markers_stay_out_of_the_reply() {
        let fixtures = samples();
        let run = |chunks: &[&str], then: &[&str]| {
            let state = Mutex::new(AgyRuntimeState {
                active_prompt_id: Some(10),
                ..Default::default()
            });
            let (commands, _cmd_rx) = unbounded();
            let (events, rx) = test_event_channel();
            let mut stream = AgyStreamState::default();
            let messages = chunks.iter().map(|text| {
                let mut chunk = fixtures["agent_message_chunk"].clone();
                chunk["params"]["update"]["content"]["text"] = json!(text);
                chunk
            });
            for message in messages.chain(then.iter().map(|key| fixtures[*key].clone())) {
                handle_acp_message(
                    message,
                    &state,
                    &AtomicBool::new(false),
                    &commands,
                    &events,
                    &mut stream,
                    RuntimeMode::Ask,
                    false,
                    false,
                );
            }
            rx.try_iter().collect::<Vec<_>>()
        };

        let emitted = run(
            &["All done.", "\n<!-- GOAL_", "COMPLETE -->"],
            &["prompt_end_turn"],
        );
        assert!(matches!(
            emitted.as_slice(),
            [
                DriverEvent::TextDelta(first),
                DriverEvent::TextDelta(second),
                DriverEvent::TurnFinished { success: true, .. }
            ] if first == "All done." && second == "\n"
        ));

        // A marker on its own leaves no empty reply behind.
        let emitted = run(&["<!-- GOAL_CANCELLED -->"], &["prompt_end_turn"]);
        assert!(matches!(
            emitted.as_slice(),
            [DriverEvent::TurnFinished { success: true, .. }]
        ));

        // Text held back as a possible marker keeps its place in the turn.
        for next in ["tool_call", "agent_thought_chunk", "prompt_end_turn"] {
            let emitted = run(&["1 <"], &[next]);
            assert!(
                matches!(
                    emitted.as_slice(),
                    [DriverEvent::TextDelta(first), DriverEvent::TextDelta(held), _, ..]
                        if first == "1 " && held == "<"
                ),
                "before {next}"
            );
        }
    }

    #[test]
    fn question_form_reaches_the_user_unless_nobody_can_answer() {
        let request = samples()["elicitation_create"].clone();
        let run = |request: &Value, read_only, child| {
            let state = Mutex::new(AgyRuntimeState::default());
            let (commands, cmd_rx) = unbounded();
            let (events, rx) = test_event_channel();
            handle_acp_message(
                request.clone(),
                &state,
                &AtomicBool::new(false),
                &commands,
                &events,
                &mut AgyStreamState::default(),
                RuntimeMode::FullAccess,
                read_only,
                child,
            );
            (state, cmd_rx.try_recv().ok(), rx.try_recv().ok())
        };

        // Full access still asks: only permissions are auto-approved.
        let (state, command, event) = run(&request, false, false);
        assert!(command.is_none());
        assert!(matches!(
            event,
            Some(DriverEvent::UserInputRequested {
                ref request_id,
                ref questions,
                delivery: UserInputDelivery::CancellableRequest,
            }) if request_id == "1" && questions.len() == 2
        ));
        assert_eq!(state.lock().pending_questions["1"].0, json!("1"));

        for (read_only, child) in [(true, false), (false, true)] {
            let (state, command, event) = run(&request, read_only, child);
            assert!(event.is_none());
            assert!(state.lock().pending_questions.is_empty());
            assert!(matches!(
                command,
                Some(CommandMessage::RespondResultRaw { raw_id, result })
                    if raw_id == json!("1") && result == json!({"action": "cancel"})
            ));
        }

        // A form Raku cannot show is refused, so agy asks in its reply.
        let mut unsupported = request;
        unsupported["params"]["mode"] = json!("unknown");
        let (_, command, event) = run(&unsupported, false, false);
        assert!(event.is_none());
        assert!(matches!(
            command,
            Some(CommandMessage::RespondErrorRaw { code: -32602, .. })
        ));
    }

    #[test]
    fn permission_request_preserves_string_id_and_respects_mode_policies() {
        let fixtures = samples();
        let req = fixtures["request_permission"].clone();

        // 1. Ask mode: surfaces Permission event and keeps raw string id `"1"`.
        let state = Mutex::new(AgyRuntimeState::default());
        let suppress = AtomicBool::new(false);
        let (commands, cmd_rx) = unbounded();
        let (events, rx) = test_event_channel();
        let mut stream = AgyStreamState::default();
        handle_acp_message(
            req.clone(),
            &state,
            &suppress,
            &commands,
            &events,
            &mut stream,
            RuntimeMode::Ask,
            false,
            false,
        );
        assert!(cmd_rx.try_recv().is_err());
        let event = rx.try_recv().expect("permission event");
        assert!(matches!(
            event,
            DriverEvent::Permission { ref request_id, ref options, .. }
                if request_id == "1" && options.len() == 2 && options[0].allow && !options[1].allow
        ));
        assert_eq!(state.lock().pending_permissions["1"].0, json!("1"));

        // 2. FullAccess mode: auto-approves via writer without raising UI card.
        let state = Mutex::new(AgyRuntimeState::default());
        let (commands, cmd_rx) = unbounded();
        let (events, rx) = test_event_channel();
        handle_acp_message(
            req.clone(),
            &state,
            &suppress,
            &commands,
            &events,
            &mut stream,
            RuntimeMode::FullAccess,
            false,
            false,
        );
        assert!(rx.try_recv().is_err());
        let cmd = cmd_rx.try_recv().expect("auto-approve reply");
        assert!(matches!(
            cmd,
            CommandMessage::RespondResultRaw { raw_id, result }
                if raw_id == json!("1") && result["outcome"]["optionId"] == "allow"
        ));

        // 3. Read & write subagent child in Ask mode: raises Permission so the
        // parent task or group approval card can answer it.
        let state = Mutex::new(AgyRuntimeState::default());
        let (commands, cmd_rx) = unbounded();
        let (events, rx) = test_event_channel();
        handle_acp_message(
            req.clone(),
            &state,
            &suppress,
            &commands,
            &events,
            &mut stream,
            RuntimeMode::Ask,
            false,
            true,
        );
        assert!(cmd_rx.try_recv().is_err());
        assert!(matches!(
            rx.try_recv().expect("child permission event"),
            DriverEvent::Permission { ref request_id, .. } if request_id == "1"
        ));

        // 4. Read & write subagent child in FullAccess mode: auto-approves.
        let state = Mutex::new(AgyRuntimeState::default());
        let (commands, cmd_rx) = unbounded();
        let (events, rx) = test_event_channel();
        handle_acp_message(
            req.clone(),
            &state,
            &suppress,
            &commands,
            &events,
            &mut stream,
            RuntimeMode::FullAccess,
            false,
            true,
        );
        assert!(rx.try_recv().is_err());
        let cmd = cmd_rx.try_recv().expect("child full-access auto-approve");
        assert!(matches!(
            cmd,
            CommandMessage::RespondResultRaw { raw_id, result }
                if raw_id == json!("1") && result["outcome"]["optionId"] == "allow"
        ));

        // 5. Read-only launch (side chat or read-only subagent): always
        // auto-declines without raising a UI card, even under FullAccess.
        let state = Mutex::new(AgyRuntimeState::default());
        let (commands, cmd_rx) = unbounded();
        let (events, rx) = test_event_channel();
        handle_acp_message(
            req,
            &state,
            &suppress,
            &commands,
            &events,
            &mut stream,
            RuntimeMode::FullAccess,
            true,
            true,
        );
        assert!(rx.try_recv().is_err());
        let cmd = cmd_rx.try_recv().expect("auto-decline reply");
        assert!(matches!(
            cmd,
            CommandMessage::RespondResultRaw { raw_id, result }
                if raw_id == json!("1") && result["outcome"]["optionId"] == "deny"
        ));

        // 6. Subagent child suppresses AutoTitleUpdated.
        let state = Mutex::new(AgyRuntimeState::default());
        let (commands, _cmd_rx) = unbounded();
        let (events, rx) = test_event_channel();
        handle_acp_message(
            fixtures["session_info_update"].clone(),
            &state,
            &suppress,
            &commands,
            &events,
            &mut stream,
            RuntimeMode::Ask,
            false,
            true,
        );
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn session_load_suppresses_replay_but_forwards_metadata() {
        let fixtures = samples();
        let state = Mutex::new(AgyRuntimeState::default());
        let suppress = AtomicBool::new(true);
        let (commands, _cmd_rx) = unbounded();
        let (events, rx) = test_event_channel();
        let mut stream = AgyStreamState::default();

        for notif in [
            json!({
                "jsonrpc": "2.0",
                "method": "session/update",
                "params": {
                    "sessionId": "s",
                    "update": { "sessionUpdate": "user_message_chunk", "content": { "type": "text", "text": "old" } }
                }
            }),
            fixtures["agent_message_chunk"].clone(),
            fixtures["agent_thought_chunk"].clone(),
            fixtures["tool_call"].clone(),
            fixtures["available_commands_update"].clone(),
            fixtures["usage_update"].clone(),
            fixtures["session_info_update"].clone(),
        ] {
            handle_acp_message(
                notif,
                &state,
                &suppress,
                &commands,
                &events,
                &mut stream,
                RuntimeMode::Ask,
                false,
                false,
            );
        }

        let emitted: Vec<_> = rx.try_iter().collect();
        assert_eq!(emitted.len(), 3);
        assert!(matches!(emitted[0], DriverEvent::AvailableCommands(_)));
        assert!(matches!(emitted[1], DriverEvent::UsageUpdated { .. }));
        assert!(matches!(emitted[2], DriverEvent::AutoTitleUpdated(Some(_))));
    }

    #[test]
    fn plan_mode_emits_plan_proposed_on_end_turn_and_non_end_turn_fails() {
        let fixtures = samples();
        let state = Mutex::new(AgyRuntimeState {
            plan_mode: true,
            active_prompt_id: Some(10),
            ..Default::default()
        });
        let suppress = AtomicBool::new(false);
        let (commands, _cmd_rx) = unbounded();
        let (events, rx) = test_event_channel();
        // Plain text in plan mode (a clarifying question) is not a plan.
        let mut stream = AgyStreamState::default();
        handle_acp_message(
            fixtures["agent_message_chunk"].clone(),
            &state,
            &suppress,
            &commands,
            &events,
            &mut stream,
            RuntimeMode::FullAccess,
            false,
            false,
        );
        handle_acp_message(
            fixtures["prompt_end_turn"].clone(),
            &state,
            &suppress,
            &commands,
            &events,
            &mut stream,
            RuntimeMode::FullAccess,
            false,
            false,
        );
        let emitted: Vec<_> = rx.try_iter().collect();
        assert!(
            !emitted
                .iter()
                .any(|event| matches!(event, DriverEvent::PlanProposed { .. })),
            "text alone must not propose a plan"
        );

        state.lock().active_prompt_id = Some(10);
        let mut stream = AgyStreamState {
            saw_plan_artifact: true,
            ..Default::default()
        };

        handle_acp_message(
            fixtures["prompt_end_turn"].clone(),
            &state,
            &suppress,
            &commands,
            &events,
            &mut stream,
            RuntimeMode::FullAccess,
            false,
            false,
        );
        let emitted: Vec<_> = rx.try_iter().collect();
        assert!(matches!(
            emitted.as_slice(),
            [
                DriverEvent::PlanProposed { request_id: None },
                DriverEvent::TurnFinished {
                    success: true,
                    summary: None,
                    ..
                }
            ]
        ));

        state.lock().active_prompt_id = Some(11);
        handle_acp_message(
            fixtures["prompt_cancelled"].clone(),
            &state,
            &suppress,
            &commands,
            &events,
            &mut stream,
            RuntimeMode::FullAccess,
            false,
            false,
        );
        let emitted: Vec<_> = rx.try_iter().collect();
        assert!(matches!(
            emitted.as_slice(),
            [DriverEvent::TurnFinished {
                success: false,
                summary: Some(_),
                ..
            }]
        ));
    }

    #[test]
    fn turn_error_chunks_and_silent_read_only_declines_fail_the_turn() {
        let fixtures = samples();
        let state = Mutex::new(AgyRuntimeState {
            active_prompt_id: Some(10),
            ..Default::default()
        });
        let suppress = AtomicBool::new(false);
        let (commands, _cmd_rx) = unbounded();
        let (events, rx) = test_event_channel();
        let predictor = Arc::new(Predictor::new("agy".into(), test_event_channel().0));
        let mut stream = AgyStreamState {
            predictor: Some(predictor.clone()),
            ..Default::default()
        };
        let feed = |value: Value, stream: &mut AgyStreamState, read_only: bool| {
            handle_acp_message(
                value,
                &state,
                &suppress,
                &commands,
                &events,
                stream,
                RuntimeMode::FullAccess,
                read_only,
                false,
            );
        };

        predictor.begin_turn("first");
        // agy's backend 404 arrives as a chunk, then a normal end_turn.
        let mut error_chunk = fixtures["agent_message_chunk"].clone();
        error_chunk["params"]["update"]["content"]["text"] =
            json!("\n⚠ NOT_FOUND (code 404): Requested entity was not found.\n");
        feed(error_chunk.clone(), &mut stream, false);
        feed(fixtures["prompt_end_turn"].clone(), &mut stream, false);
        let emitted: Vec<_> = rx.try_iter().collect();
        assert!(
            !emitted
                .iter()
                .any(|event| matches!(event, DriverEvent::TextDelta(_))),
            "the error must not read as the reply"
        );
        assert!(matches!(
            emitted.as_slice(),
            [
                DriverEvent::Error(error),
                DriverEvent::TurnFinished {
                    success: false,
                    summary: Some(_),
                    ..
                }
            ] if error.contains("NOT_FOUND (code 404)")
        ));

        assert!(!predictor.has_open_turn(), "a failed turn must be closed");

        // A reply under way keeps the error where it was raised.
        predictor.begin_turn("second");
        state.lock().active_prompt_id = Some(11);
        feed(fixtures["agent_message_chunk"].clone(), &mut stream, false);
        feed(error_chunk, &mut stream, false);
        let mut end = fixtures["prompt_end_turn"].clone();
        end["id"] = json!(11);
        feed(end, &mut stream, false);
        let emitted: Vec<_> = rx.try_iter().collect();
        assert_eq!(
            emitted
                .iter()
                .filter(|event| matches!(event, DriverEvent::TextDelta(_)))
                .count(),
            2
        );
        assert!(matches!(
            emitted.last(),
            Some(DriverEvent::TurnFinished { success: false, .. })
        ));

        assert!(!predictor.has_open_turn());

        // Read-only declines a command and agy ends the turn without a word.
        predictor.begin_turn("third");
        state.lock().active_prompt_id = Some(12);
        let mut request = fixtures["request_permission"].clone();
        request["params"]["toolCall"]["title"] = json!("leo --help");
        feed(request, &mut stream, true);
        let mut end = fixtures["prompt_end_turn"].clone();
        end["id"] = json!(12);
        feed(end, &mut stream, true);
        let emitted: Vec<_> = rx.try_iter().collect();
        assert!(matches!(
            emitted.as_slice(),
            [DriverEvent::TurnFinished {
                success: false,
                summary: Some(summary),
                ..
            }] if summary.contains("leo --help")
        ));

        assert!(!predictor.has_open_turn());

        // The next turn starts clean.
        state.lock().active_prompt_id = Some(13);
        let mut end = fixtures["prompt_end_turn"].clone();
        end["id"] = json!(13);
        feed(end, &mut stream, true);
        let emitted: Vec<_> = rx.try_iter().collect();
        assert!(matches!(
            emitted.as_slice(),
            [DriverEvent::TurnFinished {
                success: true,
                summary: None,
                ..
            }]
        ));
    }

    #[test]
    fn blocking_rpc_answers_reader_replies_and_honors_auth_shutdown() {
        let state = Mutex::new(AgyRuntimeState::default());
        let (urgent_tx, urgent_rx) = unbounded();
        let (_shutdown_tx, shutdown_rx) = bounded::<()>(1);
        let signals = WriterSignals {
            shutdown: shutdown_rx,
            urgent: urgent_rx,
            stop: Cell::new(false),
        };
        urgent_tx
            .send(CommandMessage::RespondErrorRaw {
                raw_id: json!("req-1"),
                code: -32601,
                message: "Method not found: fs/read_text_file".into(),
            })
            .unwrap();
        let mut stdin = Vec::new();
        let mut next_id = 0;
        let result = call_rpc_sync(
            &mut stdin,
            &mut next_id,
            &state,
            &signals,
            "session/load",
            json!({}),
            Duration::from_millis(100),
        );
        assert!(matches!(result, Err(RpcCallError::Failed(_))));
        let lines: Vec<Value> = String::from_utf8(stdin)
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        assert_eq!(lines[0]["method"], "session/load");
        assert_eq!(lines[1]["id"], "req-1");
        assert_eq!(lines[1]["error"]["code"], -32601);
        assert!(state.lock().pending_rpc.is_empty());

        urgent_tx.send(CommandMessage::Shutdown).unwrap();
        let mut stdin = Vec::new();
        let started = std::time::Instant::now();
        let result = call_rpc_sync(
            &mut stdin,
            &mut next_id,
            &state,
            &signals,
            "session/set_config_option",
            json!({}),
            Duration::from_secs(5),
        );
        assert!(matches!(result, Err(RpcCallError::Disconnected)));
        assert!(signals.stop.get());
        assert!(started.elapsed() < Duration::from_secs(1));
    }

    #[test]
    fn resolves_stale_requested_models_against_offered_options() {
        let result = json!({
            "configOptions": [{
                "id": "model",
                "category": "model",
                "currentValue": "gemini-4-neon",
                "options": [
                    { "value": "gemini-4-neon", "name": "Gemini 4 Neon" },
                    { "value": "claude-sonnet-5-5", "name": "Claude Sonnet 5.5" },
                    { "value": "gpt-oss-120b-medium", "name": "GPT-OSS 120B (Medium)" }
                ]
            }]
        });
        let offered = offered_model_ids(&result);
        assert_eq!(
            resolve_requested_model("claude-sonnet-5-5", &offered),
            Some(("claude-sonnet-5-5", None))
        );
        // A standalone id that merely looks suffixed stays as listed.
        assert_eq!(
            resolve_requested_model("gpt-oss-120b-medium", &offered),
            Some(("gpt-oss-120b-medium", None))
        );
        // An id the catalog has since collapsed maps to its base and effort.
        assert_eq!(
            resolve_requested_model("claude-sonnet-5-5-medium", &offered),
            Some(("claude-sonnet-5-5", Some("medium")))
        );
        // A retired model is skipped instead of failing the handshake.
        assert_eq!(resolve_requested_model("gemini-2-pro", &offered), None);
        // Without an option list the request cannot be checked.
        assert_eq!(
            resolve_requested_model("gemini-2-pro", &[]),
            Some(("gemini-2-pro", None))
        );
    }

    #[test]
    fn clamps_thought_level_and_detects_auth_error() {
        let fixtures = samples();
        assert!(is_auth_error(&fixtures["auth_error"]["error"]));
        assert!(!is_auth_error(
            &json!({"code": -32602, "message": "Invalid params"})
        ));

        let flash_levels = vec!["low".into(), "medium".into(), "high".into()];
        assert_eq!(
            clamp_thought_level(Some("xhigh"), &flash_levels, Some("high")).as_deref(),
            Some("high")
        );
        assert_eq!(
            clamp_thought_level(Some("medium"), &flash_levels, Some("high")).as_deref(),
            Some("medium")
        );
        assert_eq!(clamp_thought_level(Some("high"), &[], Some("high")), None);
    }

    #[test]
    fn build_prompt_blocks_attaches_valid_images() {
        let dir = std::env::temp_dir().join(format!("raku-agy-img-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let img = dir.join("sample.png");
        std::fs::write(&img, b"\x89PNG\r\n\x1a\nfake").unwrap();

        let prompt = format!("Describe @{}", img.display());
        let blocks = build_prompt_blocks(
            &prompt,
            Path::new("/nonexistent"),
            AgyAgentCapabilities::default(),
        );
        assert_eq!(blocks.len(), 2);
        assert_eq!(blocks[0]["type"], "text");
        assert_eq!(blocks[1]["type"], "image");
        assert_eq!(blocks[1]["mimeType"], "image/png");
        assert!(blocks[1]["data"].as_str().is_some_and(|d| !d.is_empty()));

        // Project-relative mentions resolve against the session cwd, and a
        // path with spaces stays one mention, even when another follows it.
        std::fs::create_dir_all(dir.join("assets")).unwrap();
        std::fs::write(dir.join("assets/mock up.png"), b"\x89PNG\r\n\x1a\nfake").unwrap();
        let prompt = format!(
            "Compare @assets/mock up.png @{} @missing.png @src/main.rs",
            img.display()
        );
        let blocks = build_prompt_blocks(&prompt, &dir, AgyAgentCapabilities::default());
        assert_eq!(blocks.len(), 3, "{blocks:?}");
        assert!(blocks[1..].iter().all(|block| block["type"] == "image"));

        // Audio, PDF, and video mentions are only attached when `initialize`
        // advertised multimodal support.
        std::fs::write(dir.join("voice.mp3"), b"mp3-bytes").unwrap();
        std::fs::write(dir.join("spec.pdf"), b"%PDF-1.4").unwrap();
        std::fs::write(dir.join("demo.mp4"), b"mp4-bytes").unwrap();
        let media_prompt = "Check @voice.mp3 @spec.pdf @demo.mp4";
        assert_eq!(
            build_prompt_blocks(media_prompt, &dir, AgyAgentCapabilities::default()).len(),
            1
        );
        let multimodal_caps = AgyAgentCapabilities {
            prompt_audio: true,
            embedded_context: true,
            ..Default::default()
        };
        let media_blocks = build_prompt_blocks(media_prompt, &dir, multimodal_caps);
        assert_eq!(media_blocks.len(), 4, "{media_blocks:?}");
        assert_eq!(media_blocks[1]["type"], "audio");
        assert_eq!(media_blocks[1]["mimeType"], "audio/mpeg");
        assert_eq!(media_blocks[2]["type"], "resource");
        assert_eq!(media_blocks[2]["resource"]["mimeType"], "application/pdf");
        assert!(
            media_blocks[2]["resource"]["uri"]
                .as_str()
                .is_some_and(|uri| uri.starts_with("file://") && uri.ends_with("/spec.pdf"))
        );
        assert_eq!(media_blocks[3]["type"], "resource");
        assert_eq!(media_blocks[3]["resource"]["mimeType"], "video/mp4");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn driver_handles_handshake_cancel_apply_options_and_eof_teardown() {
        use std::os::unix::fs::PermissionsExt as _;

        let dir = std::env::temp_dir().join(format!("raku-agy-fake-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let script = dir.join("fake-agy");
        std::fs::write(
            &script,
            r#"#!/bin/sh
if [ "$1" != "acp" ]; then exit 2; fi
while IFS= read -r line; do
  case "$line" in
    *'"method":"initialize"'*)
      printf '%s\n' '{"jsonrpc":"2.0","id":1,"result":{"protocolVersion":1}}'
      ;;
    *'"method":"session/new"'*)
      printf '%s\n' '{"jsonrpc":"2.0","id":2,"result":{"sessionId":"fake-sess-1","configOptions":[{"id":"model","category":"model","currentValue":"gemini-4-neon","options":[{"value":"gemini-4-neon","name":"Gemini 4 Neon"},{"value":"gemini-3.8-flash","name":"Gemini 3.8 Flash"}]},{"id":"thought_level","category":"thought_level","currentValue":"high","options":[{"value":"low","name":"Low"},{"value":"medium","name":"Medium"},{"value":"high","name":"High"},{"value":"xhigh","name":"Extra"}]},{"id":"mode","category":"mode","currentValue":"default","options":[]}]}}'
      ;;
    *'"method":"session/set_config_option"'*)
      if printf '%s' "$line" | grep -q '"gemini-3.8-flash"'; then
        printf '%s\n' '{"jsonrpc":"2.0","id":3,"result":{"configOptions":[{"id":"model","category":"model","currentValue":"gemini-3.8-flash","options":[]},{"id":"thought_level","category":"thought_level","currentValue":"high","options":[{"value":"low","name":"Low"},{"value":"medium","name":"Medium"},{"value":"high","name":"High"}]}]}}'
      else
        id=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9]*\).*/\1/p')
        printf '{"jsonrpc":"2.0","id":%s,"result":{"configOptions":[]}}\n' "$id"
      fi
      ;;
    *'"method":"session/prompt"'*)
      id=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9]*\).*/\1/p')
      printf '%s\n' '{"jsonrpc":"2.0","id":"perm-1","method":"session/request_permission","params":{"sessionId":"fake-sess-1","toolCall":{"toolCallId":"t1","name":"run_command","title":"echo hi","kind":"execute"},"options":[{"optionId":"allow","name":"Allow","kind":"allow_once"},{"optionId":"deny","name":"Deny","kind":"reject_once"}]}}'
      # Wait for cancel or permission reply, then finish prompt
      IFS= read -r followup || break
      case "$followup" in
        *'"method":"session/cancel"'*)
          printf '{"jsonrpc":"2.0","id":%s,"result":{"stopReason":"cancelled"}}\n' "$id"
          ;;
        *)
          printf '%s\n' '{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"fake-sess-1","update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"done"}}}}'
          printf '{"jsonrpc":"2.0","id":%s,"result":{"stopReason":"end_turn"}}\n' "$id"
          ;;
      esac
      ;;
  esac
done
"#,
        )
        .unwrap();
        let mut perms = std::fs::metadata(&script).unwrap().permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&script, perms).unwrap();

        let (events, rx) = test_event_channel();
        let driver = AgyDriver::start(
            DriverStartOptions {
                binary: script,
                cwd: dir.clone(),
                mode: RuntimeMode::Ask,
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
        .unwrap();

        // Wait for Connected
        let mut connected = false;
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while std::time::Instant::now() < deadline {
            if let Ok(ev) = rx.recv_timeout(Duration::from_millis(200))
                && matches!(
                    ev,
                    DriverEvent::Connected {
                        provider_cursor: Some(ProviderResumeCursor::Antigravity { ref session_id })
                    } if session_id == "fake-sess-1"
                )
            {
                connected = true;
                break;
            }
        }
        assert!(connected, "expected Connected event");

        // apply_options: mode change forces restart, model/effort/plan_mode apply in-session
        assert!(!driver.apply_options(SessionOptions {
            mode: RuntimeMode::FullAccess,
            plan_mode: false,
            model: None,
            reasoning_effort: None,
            service_tier: None,
            context_window: None,
        }));
        assert!(driver.apply_options(SessionOptions {
            mode: RuntimeMode::Ask,
            plan_mode: true,
            model: Some("gemini-3.8-flash".into()),
            reasoning_effort: Some("xhigh".into()),
            service_tier: None,
            context_window: None,
        }));

        // Prompt -> receives Permission -> cancel() -> TurnFinished { success: false }
        driver.prompt("run something".into());
        let mut got_perm = false;
        let mut got_finish = false;
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while std::time::Instant::now() < deadline {
            if let Ok(ev) = rx.recv_timeout(Duration::from_millis(200)) {
                match ev {
                    DriverEvent::Permission { .. } => {
                        got_perm = true;
                        driver.cancel();
                    }
                    DriverEvent::TurnFinished { success: false, .. } => {
                        got_finish = true;
                        break;
                    }
                    _ => {}
                }
            }
        }
        assert!(got_perm, "expected Permission event");
        assert!(got_finish, "expected TurnFinished after cancel");

        drop(driver);
        let mut exited = false;
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while std::time::Instant::now() < deadline {
            if let Ok(DriverEvent::ProcessExited) = rx.recv_timeout(Duration::from_millis(200)) {
                exited = true;
                break;
            }
        }
        assert!(exited, "expected ProcessExited on drop");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Runs one prompt against a fake agy that asks a question only when the
    /// client declared form support, and returns the reply it received.
    fn question_round_trip(name: &str, act: impl Fn(&AgyDriver, String)) -> Value {
        use std::os::unix::fs::PermissionsExt as _;

        let dir = std::env::temp_dir().join(format!("raku-agy-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("form.json"),
            samples()["elicitation_create"].to_string(),
        )
        .unwrap();
        let script = dir.join("fake-agy");
        std::fs::write(
            &script,
            r#"#!/bin/sh
cd "$(dirname "$0")" || exit 1
while IFS= read -r line; do
  id=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9]*\).*/\1/p')
  case "$line" in
    *'"method":"initialize"'*)
      case "$line" in *'"elicitation":{"form":{}}'*) ;; *) exit 3 ;; esac
      printf '{"jsonrpc":"2.0","id":%s,"result":{"protocolVersion":1}}\n' "$id" ;;
    *'"method":"session/new"'*)
      printf '{"jsonrpc":"2.0","id":%s,"result":{"sessionId":"ask-1"}}\n' "$id" ;;
    *'"method":"session/set_config_option"'*)
      printf '{"jsonrpc":"2.0","id":%s,"result":{"configOptions":[]}}\n' "$id" ;;
    *'"method":"session/prompt"'*)
      cat form.json; echo
      while IFS= read -r reply; do
        case "$reply" in *'"id":"1"'*) break ;; esac
      done
      printf '%s' "$reply" > reply.json
      printf '{"jsonrpc":"2.0","id":%s,"result":{"stopReason":"end_turn"}}\n' "$id" ;;
  esac
done
"#,
        )
        .unwrap();
        let mut perms = std::fs::metadata(&script).unwrap().permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&script, perms).unwrap();

        let (events, rx) = test_event_channel();
        let driver = AgyDriver::start(
            DriverStartOptions {
                binary: script,
                cwd: dir.clone(),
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
        .unwrap();
        driver.prompt("ask me".into());
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            assert!(Instant::now() < deadline, "turn did not finish");
            match rx.recv_timeout(Duration::from_millis(200)) {
                Ok(DriverEvent::UserInputRequested { request_id, .. }) => act(&driver, request_id),
                Ok(DriverEvent::TurnFinished { .. }) => break,
                _ => {}
            }
        }
        let reply = std::fs::read_to_string(dir.join("reply.json")).unwrap();
        drop(driver);
        let _ = std::fs::remove_dir_all(&dir);
        serde_json::from_str(&reply).unwrap()
    }

    #[test]
    fn question_answers_and_cancellation_reach_agy() {
        let answered = question_round_trip("answer", |driver, request_id| {
            driver.respond_user_input(
                request_id,
                vec![
                    UserInputAnswer {
                        question_id: "q1".into(),
                        answers: vec!["Blue".into()],
                    },
                    UserInputAnswer {
                        question_id: "q2".into(),
                        answers: vec!["mango".into()],
                    },
                ],
            );
        });
        assert_eq!(answered["id"], json!("1"));
        assert_eq!(
            answered["result"],
            json!({"action": "accept", "content": {"q1": "2", "q2_other": "mango"}})
        );

        let stopped = question_round_trip("stop", |driver, _| driver.cancel());
        assert_eq!(stopped["result"], json!({"action": "cancel"}));
    }

    #[test]
    fn early_exit_during_handshake_unblocks_immediately_without_waiting_for_timeout() {
        use std::os::unix::fs::PermissionsExt as _;

        let dir = std::env::temp_dir().join(format!("raku-agy-crash-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let script = dir.join("crash-agy");
        std::fs::write(
            &script,
            "#!/bin/sh\necho 'error: fatal boot failure' >&2\nexit 1\n",
        )
        .unwrap();
        let mut perms = std::fs::metadata(&script).unwrap().permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&script, perms).unwrap();

        let started = std::time::Instant::now();
        let (events, rx) = test_event_channel();
        let _driver = AgyDriver::start(
            DriverStartOptions {
                binary: script,
                cwd: dir.clone(),
                mode: RuntimeMode::Ask,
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
        .unwrap();

        let mut saw_exit = false;
        let deadline = std::time::Instant::now() + Duration::from_secs(3);
        while std::time::Instant::now() < deadline {
            if let Ok(DriverEvent::ProcessExited) = rx.recv_timeout(Duration::from_millis(100)) {
                saw_exit = true;
                break;
            }
        }
        assert!(saw_exit, "expected ProcessExited quickly after early crash");
        assert!(started.elapsed() < Duration::from_secs(3));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn read_only_subagent_passes_sandbox_forces_default_mode_and_auto_declines() {
        use std::os::unix::fs::PermissionsExt as _;

        let dir = std::env::temp_dir().join(format!("raku-agy-ro-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let script = dir.join("fake-agy-ro");
        let log_file = dir.join("log.txt");
        std::fs::write(
            &script,
            format!(
                r#"#!/bin/sh
echo "ARGS:$*" >> "{log}"
while IFS= read -r line; do
  echo "IN:$line" >> "{log}"
  case "$line" in
    *'"method":"initialize"'*)
      printf '%s\n' '{{"jsonrpc":"2.0","id":1,"result":{{"protocolVersion":1}}}}'
      ;;
    *'"method":"session/new"'*)
      printf '%s\n' '{{"jsonrpc":"2.0","id":2,"result":{{"sessionId":"ro-sess-1","modes":{{"currentModeId":"auto"}},"configOptions":[{{"id":"mode","category":"mode","currentValue":"auto","options":[]}}]}}}}'
      ;;
    *'"method":"session/set_config_option"'*)
      id=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9]*\).*/\1/p')
      printf '{{"jsonrpc":"2.0","id":%s,"result":{{"configOptions":[]}}}}\n' "$id"
      ;;
    *'"method":"session/prompt"'*)
      id=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9]*\).*/\1/p')
      printf '%s\n' '{{"jsonrpc":"2.0","id":"perm-ro","method":"session/request_permission","params":{{"sessionId":"ro-sess-1","toolCall":{{"toolCallId":"t1","name":"write_file","title":"write","kind":"edit"}},"options":[{{"optionId":"allow","name":"Allow","kind":"allow_once"}},{{"optionId":"deny","name":"Deny","kind":"reject_once"}}]}}}}'
      IFS= read -r reply || break
      echo "PERM_REPLY:$reply" >> "{log}"
      printf '%s\n' '{{"jsonrpc":"2.0","method":"session/update","params":{{"sessionId":"ro-sess-1","update":{{"sessionUpdate":"agent_message_chunk","content":{{"type":"text","text":"blocked"}}}}}}}}'
      printf '{{"jsonrpc":"2.0","id":%s,"result":{{"stopReason":"end_turn"}}}}\n' "$id"
      ;;
  esac
done
"#,
                log = log_file.display()
            ),
        )
        .unwrap();
        let mut perms = std::fs::metadata(&script).unwrap().permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&script, perms).unwrap();

        let (events, rx) = test_event_channel();
        let driver = AgyDriver::start(
            DriverStartOptions {
                binary: script,
                cwd: dir.clone(),
                mode: RuntimeMode::FullAccess,
                plan_mode: true,
                model: None,
                reasoning_effort: None,
                service_tier: None,
                context_window: None,
                agent_preset: None,
                provider_cursor: None,
                read_only: true,
                subagent: crate::model::SubagentLaunch {
                    child: true,
                    ..Default::default()
                },
                host_tools: Default::default(),
                daemon_tools: Vec::new(),
                custom_instructions: None,
                composer_predictions_enabled: false,
            },
            events,
        )
        .unwrap();

        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        let mut connected = false;
        while std::time::Instant::now() < deadline {
            if let Ok(ev) = rx.recv_timeout(Duration::from_millis(200))
                && matches!(ev, DriverEvent::Connected { .. })
            {
                connected = true;
                break;
            }
        }
        assert!(connected, "expected Connected event");

        driver.prompt("try to write".into());
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        let mut finished = false;
        while std::time::Instant::now() < deadline {
            if let Ok(ev) = rx.recv_timeout(Duration::from_millis(200)) {
                assert!(
                    !matches!(ev, DriverEvent::Permission { .. }),
                    "read-only subagent must never raise Permission"
                );
                if matches!(ev, DriverEvent::TurnFinished { success: true, .. }) {
                    finished = true;
                    break;
                }
            }
        }
        assert!(finished, "expected TurnFinished");
        drop(driver);

        let log = std::fs::read_to_string(&log_file).unwrap();
        assert!(
            log.contains("ARGS:acp --sandbox"),
            "expected --sandbox: {log}"
        );
        assert!(
            log.contains("\"configId\":\"mode\"") && log.contains("\"value\":\"default\""),
            "expected mode forced to default: {log}"
        );
        assert!(
            log.contains("PERM_REPLY:") && log.contains("\"optionId\":\"deny\""),
            "expected permission auto-declined: {log}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    #[ignore = "requires an installed, authenticated agy"]
    fn live_agy_question_form() {
        let binary = which_agy().unwrap_or_else(|| "agy".into());
        let cwd = std::env::temp_dir().join(format!("raku-agy-live-ask-{}", std::process::id()));
        std::fs::create_dir_all(&cwd).unwrap();
        let (events, rx) = test_event_channel();
        let driver = AgyDriver::start(
            DriverStartOptions {
                binary,
                cwd: cwd.clone(),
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
        .unwrap();
        driver.prompt(
            "Call the ask_question tool once with two single-select questions: a colour \
             (red or blue) and a fruit (apple or pear). Then repeat the tool result verbatim."
                .into(),
        );
        let deadline = Instant::now() + Duration::from_secs(90);
        let mut asked = false;
        let mut reply = String::new();
        loop {
            assert!(Instant::now() < deadline, "turn did not finish");
            match rx.recv_timeout(Duration::from_millis(200)) {
                Ok(DriverEvent::UserInputRequested {
                    request_id,
                    questions,
                    ..
                }) => {
                    asked = true;
                    assert_eq!(questions.len(), 2);
                    let picked = questions[0].options[1].label.clone();
                    assert_eq!(picked.to_lowercase(), "blue");
                    let answers = [picked, "mango".to_owned()];
                    driver.respond_user_input(
                        request_id,
                        questions
                            .iter()
                            .zip(answers)
                            .map(|(question, answer)| UserInputAnswer {
                                question_id: question.id.clone(),
                                answers: vec![answer],
                            })
                            .collect(),
                    );
                }
                Ok(DriverEvent::TextDelta(text)) => reply.push_str(&text),
                Ok(DriverEvent::TurnFinished { success, .. }) => {
                    assert!(success);
                    break;
                }
                _ => {}
            }
        }
        drop(driver);
        let _ = std::fs::remove_dir_all(&cwd);
        assert!(asked, "agy did not raise a question form: {reply}");
        let reply = reply.to_lowercase();
        assert!(reply.contains("blue") && reply.contains("mango"), "{reply}");
    }

    #[test]
    #[ignore]
    fn live_agy_acp_turn() {
        let binary = which_agy().unwrap_or_else(|| "agy".into());
        let cwd = std::env::temp_dir().join(format!("raku-agy-live-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&cwd);
        let (events, rx) = test_event_channel();
        let driver = AgyDriver::start(
            DriverStartOptions {
                binary,
                cwd: cwd.clone(),
                mode: RuntimeMode::FullAccess,
                plan_mode: false,
                model: Some("gemini-3.8-flash".into()),
                reasoning_effort: Some("low".into()),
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
        .unwrap();

        let deadline = std::time::Instant::now() + Duration::from_secs(30);
        let mut connected = false;
        while std::time::Instant::now() < deadline {
            if let Ok(ev) = rx.recv_timeout(Duration::from_millis(250)) {
                if let DriverEvent::Error(e) = &ev {
                    panic!("unexpected error during connect: {e}");
                }
                if matches!(ev, DriverEvent::Connected { .. }) {
                    connected = true;
                    break;
                }
            }
        }
        assert!(connected, "timed out waiting for Connected");

        driver.prompt("Reply with only the single word PONG.".into());
        let mut text = String::new();
        let mut finished = false;
        let deadline = std::time::Instant::now() + Duration::from_secs(45);
        while std::time::Instant::now() < deadline {
            if let Ok(ev) = rx.recv_timeout(Duration::from_millis(250)) {
                match ev {
                    DriverEvent::TextDelta(delta) => text.push_str(&delta),
                    DriverEvent::TurnFinished {
                        success, summary, ..
                    } => {
                        assert!(success, "turn failed: {summary:?}");
                        finished = true;
                        break;
                    }
                    _ => {}
                }
            }
        }
        assert!(finished, "timed out waiting for TurnFinished");
        assert!(!text.trim().is_empty(), "expected non-empty reply");
        drop(driver);
        let _ = std::fs::remove_dir_all(&cwd);
    }

    /// Stopping one background command settles its call and lets agy end the
    /// turn by itself.
    #[test]
    #[ignore = "requires an installed, authenticated agy"]
    fn live_agy_stops_one_command() {
        let binary = which_agy().unwrap_or_else(|| "agy".into());
        let cwd = std::env::temp_dir().join(format!("raku-agy-stop-{}", std::process::id()));
        std::fs::create_dir_all(&cwd).unwrap();
        let (events, rx) = test_event_channel();
        let driver = AgyDriver::start(
            DriverStartOptions {
                binary,
                cwd: cwd.clone(),
                mode: RuntimeMode::FullAccess,
                plan_mode: false,
                model: None,
                reasoning_effort: Some("low".into()),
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
        .unwrap();
        driver.prompt(
            "Run exactly `cd /tmp && sleep 300` once with run_command and WaitMsBeforeAsync 1000. \
             When it finishes or is stopped, reply DONE. Run nothing else and do not stop it."
                .into(),
        );

        let mut stop_at: Option<(String, Instant)> = None;
        let mut stopped = false;
        let mut settled = false;
        let mut finished = None;
        let deadline = Instant::now() + Duration::from_secs(60);
        while finished.is_none() && Instant::now() < deadline {
            if let Some((id, at)) = &stop_at
                && !stopped
                && Instant::now() >= *at
            {
                driver.stop_background_work(
                    BackgroundWorkKey::new(crate::model::BackgroundWorkKind::Process, id.clone()),
                    id.clone(),
                );
                stopped = true;
            }
            match rx.recv_timeout(Duration::from_millis(250)) {
                Ok(DriverEvent::RichActivity(item)) if item.kind == ActivityKind::Command => {
                    if item.complete {
                        assert!(stopped, "the command ended before it was stopped");
                        assert!(item.failed);
                        settled = true;
                    } else if stop_at.is_none() {
                        // Past WaitMsBeforeAsync, so it is a background task.
                        stop_at = item
                            .source_id
                            .map(|id| (id, Instant::now() + Duration::from_secs(4)));
                    }
                }
                Ok(DriverEvent::TurnFinished { success, .. }) => finished = Some(success),
                Ok(DriverEvent::BackgroundWork(event)) => panic!("stop failed: {event:?}"),
                Ok(DriverEvent::Error(error)) => panic!("unexpected error: {error}"),
                _ => {}
            }
        }
        drop(driver);
        let _ = std::fs::remove_dir_all(&cwd);
        assert!(settled, "the stopped command never settled");
        assert_eq!(finished, Some(true));
    }

    #[test]
    fn raku_subagent_tool_calls_normalize_and_auto_approve_in_ask_mode() {
        let (tx, rx) = unbounded();
        let bridge = RakuMcpBridge::start(
            vec![SubagentToolAgent {
                name: "reviewer".into(),
                description: "Reviews diffs.".into(),
            }],
            Vec::new(),
            Vec::new(),
            tx.clone(),
        )
        .unwrap();
        let state = Mutex::new(AgyRuntimeState::default());
        let suppress = AtomicBool::new(false);
        let (cmd_tx, cmd_rx) = unbounded();
        let mut stream = AgyStreamState {
            raku_mcp_bridge: Some(bridge.clone()),
            ..Default::default()
        };

        // `call_mcp_tool` for `raku`/`subagent` becomes a subagent Tool activity.
        handle_acp_message(
            json!({
                "jsonrpc": "2.0",
                "method": "session/update",
                "params": {
                    "sessionId": "s1",
                    "update": {
                        "sessionUpdate": "tool_call",
                        "toolCallId": "call_sub_1",
                        "name": "call_mcp_tool",
                        "kind": "execute",
                        "title": "MCP Tool subagent",
                        "status": "in_progress",
                        "rawInput": {
                            "ServerName": "raku",
                            "ToolName": "subagent",
                            "Arguments": {
                                "agent": "reviewer",
                                "description": "Check diff",
                                "prompt": "Look for bugs."
                            }
                        }
                    }
                }
            }),
            &state,
            &suppress,
            &cmd_tx,
            &tx,
            &mut stream,
            RuntimeMode::Ask,
            false,
            false,
        );
        let Ok(DriverEvent::RichActivity(item)) = rx.try_recv() else {
            panic!("expected RichActivity");
        };
        assert_eq!(item.kind, ActivityKind::Tool);
        assert!(item.is_subagent());
        assert_eq!(item.source_id.as_deref(), Some("call_sub_1"));
        assert_eq!(item.mcp_server.as_deref(), Some(SUBAGENT_MCP_SERVER));
        assert_eq!(item.tool_name.as_deref(), Some(SUBAGENT_TOOL));
        assert_eq!(item.display_target.as_deref(), Some("reviewer"));
        assert_eq!(item.display_description.as_deref(), Some("Check diff"));

        // Permission for `raku`/`subagent` is auto-approved in Ask mode without
        // emitting DriverEvent::Permission.
        let raku_perm = json!({
            "jsonrpc": "2.0",
            "id": "perm-sub-1",
            "method": "session/request_permission",
            "params": {
                "sessionId": "s1",
                "toolCall": {
                    "toolCallId": "call_sub_1",
                    "name": "call_mcp_tool",
                    "rawInput": {
                        "ServerName": "raku",
                        "ToolName": "subagent",
                        "Arguments": {"agent": "reviewer", "description": "Check diff", "prompt": "Look for bugs."}
                    }
                },
                "options": [
                    {"optionId": "allow", "name": "Allow", "kind": "allow_once"},
                    {"optionId": "deny", "name": "Deny", "kind": "reject_once"}
                ]
            }
        });
        handle_acp_message(
            raku_perm,
            &state,
            &suppress,
            &cmd_tx,
            &tx,
            &mut stream,
            RuntimeMode::Ask,
            false,
            false,
        );
        assert!(
            rx.try_recv().is_err(),
            "must not prompt user for raku/subagent"
        );
        let Ok(CommandMessage::RespondResultRaw { result, .. }) = cmd_rx.try_recv() else {
            panic!("expected auto-allow permission reply");
        };
        assert_eq!(result["outcome"]["optionId"], "allow");

        // Another MCP server's tool still prompts the user in Ask mode.
        let other_perm = json!({
            "jsonrpc": "2.0",
            "id": "perm-other-1",
            "method": "session/request_permission",
            "params": {
                "sessionId": "s1",
                "toolCall": {
                    "toolCallId": "call_other_1",
                    "name": "call_mcp_tool",
                    "rawInput": {
                        "ServerName": "other",
                        "ToolName": "subagent",
                        "Arguments": {}
                    }
                },
                "options": [
                    {"optionId": "allow", "name": "Allow", "kind": "allow_once"},
                    {"optionId": "deny", "name": "Deny", "kind": "reject_once"}
                ]
            }
        });
        handle_acp_message(
            other_perm,
            &state,
            &suppress,
            &cmd_tx,
            &tx,
            &mut stream,
            RuntimeMode::Ask,
            false,
            false,
        );
        assert!(matches!(rx.try_recv(), Ok(DriverEvent::Permission { .. })));
        bridge.stop();
    }

    #[test]
    fn delegating_driver_bridges_subagent_over_http_and_links_call_id() {
        use std::os::unix::fs::PermissionsExt as _;

        let dir = std::env::temp_dir().join(format!("raku-agy-subagent-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let script = dir.join("fake-agy-subagent");
        std::fs::write(
            &script,
            r#"#!/usr/bin/env python3
import json, sys, urllib.request

if len(sys.argv) < 2 or sys.argv[1] != "acp":
    sys.exit(2)

mcp_url = None
mcp_auth = None

def send(obj):
    sys.stdout.write(json.dumps(obj) + "\n")
    sys.stdout.flush()

def mcp_post(payload):
    req = urllib.request.Request(
        mcp_url,
        data=json.dumps(payload).encode(),
        headers={"Content-Type": "application/json", "Authorization": mcp_auth},
        method="POST",
    )
    with urllib.request.urlopen(req, timeout=10) as resp:
        raw = resp.read()
        return json.loads(raw) if raw else None

for line in sys.stdin:
    line = line.strip()
    if not line:
        continue
    msg = json.loads(line)
    method = msg.get("method")
    if method == "initialize":
        send({"jsonrpc": "2.0", "id": msg["id"], "result": {"protocolVersion": 1}})
    elif method == "session/new":
        servers = msg["params"].get("mcpServers", [])
        assert len(servers) == 1 and servers[0]["name"] == "raku", servers
        mcp_url = servers[0]["url"]
        mcp_auth = servers[0]["headers"][0]["value"]
        append = msg["params"]["_meta"]["antigravity"]["systemPrompt"]["append"]
        assert "reviewer" in append and "call_mcp_tool" in append, append
        init_res = mcp_post({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {"protocolVersion": "2025-11-25"}})
        assert init_res["result"]["serverInfo"]["name"] == "raku"
        list_res = mcp_post({"jsonrpc": "2.0", "id": 2, "method": "tools/list", "params": {}})
        assert list_res["result"]["tools"][0]["name"] == "subagent"
        send({"jsonrpc": "2.0", "id": msg["id"], "result": {"sessionId": "sub-sess-1", "configOptions": []}})
    elif method == "session/set_config_option":
        send({"jsonrpc": "2.0", "id": msg["id"], "result": {"configOptions": []}})
    elif method == "session/prompt":
        args = {"agent": "reviewer", "description": "Audit patch", "prompt": "Check edge cases"}
        raw_input = {"ServerName": "raku", "ToolName": "subagent", "Arguments": args}
        send({
            "jsonrpc": "2.0",
            "method": "session/update",
            "params": {
                "sessionId": "sub-sess-1",
                "update": {
                    "sessionUpdate": "tool_call",
                    "toolCallId": "call_fake_42",
                    "name": "call_mcp_tool",
                    "kind": "execute",
                    "status": "in_progress",
                    "rawInput": raw_input,
                },
            },
        })
        send({
            "jsonrpc": "2.0",
            "id": "perm-sub-42",
            "method": "session/request_permission",
            "params": {
                "sessionId": "sub-sess-1",
                "toolCall": {"toolCallId": "call_fake_42", "name": "call_mcp_tool", "rawInput": raw_input},
                "options": [
                    {"optionId": "allow", "name": "Allow", "kind": "allow_once"},
                    {"optionId": "deny", "name": "Deny", "kind": "reject_once"},
                ],
            },
        })
        perm_reply = json.loads(sys.stdin.readline())
        assert perm_reply["result"]["outcome"]["optionId"] == "allow", perm_reply
        call_res = mcp_post({
            "jsonrpc": "2.0",
            "id": 3,
            "method": "tools/call",
            "params": {"name": "subagent", "arguments": args},
        })
        text = call_res["result"]["content"][0]["text"]
        assert call_res["result"]["isError"] is False
        send({
            "jsonrpc": "2.0",
            "method": "session/update",
            "params": {
                "sessionId": "sub-sess-1",
                "update": {
                    "sessionUpdate": "tool_call_update",
                    "toolCallId": "call_fake_42",
                    "name": "call_mcp_tool",
                    "kind": "execute",
                    "status": "completed",
                    "rawInput": raw_input,
                    "rawOutput": text,
                },
            },
        })
        send({
            "jsonrpc": "2.0",
            "method": "session/update",
            "params": {
                "sessionId": "sub-sess-1",
                "update": {"sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": text}},
            },
        })
        send({"jsonrpc": "2.0", "id": msg["id"], "result": {"stopReason": "end_turn"}})
"#,
        )
        .unwrap();
        let mut perms = std::fs::metadata(&script).unwrap().permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&script, perms).unwrap();

        let (events, rx) = test_event_channel();
        let driver = AgyDriver::start(
            DriverStartOptions {
                binary: script,
                cwd: dir.clone(),
                mode: RuntimeMode::Ask,
                plan_mode: false,
                model: None,
                reasoning_effort: None,
                service_tier: None,
                context_window: None,
                agent_preset: None,
                provider_cursor: None,
                read_only: false,
                subagent: crate::model::SubagentLaunch {
                    agents: vec![SubagentToolAgent {
                        name: "reviewer".into(),
                        description: "Reviews patches.".into(),
                    }],
                    child: false,
                    delegates: true,
                    group_member: false,
                    scheduled: None,
                },
                host_tools: Default::default(),
                daemon_tools: Vec::new(),
                custom_instructions: None,
                composer_predictions_enabled: false,
            },
            events,
        )
        .unwrap();

        let mut saw_manifest = false;
        let mut saw_raku_tools = false;
        let mut connected = false;
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        while std::time::Instant::now() < deadline && !connected {
            if let Ok(ev) = rx.recv_timeout(Duration::from_millis(200)) {
                match ev {
                    DriverEvent::LaunchManifest(manifest) => {
                        assert_eq!(manifest.raku_tools, vec![SUBAGENT_TOOL.to_owned()]);
                        saw_manifest = true;
                    }
                    DriverEvent::RakuToolsUpdated(record) => {
                        assert_eq!(record.subagents.len(), 1);
                        saw_raku_tools = true;
                    }
                    DriverEvent::Connected { .. } => connected = true,
                    DriverEvent::Error(err) => panic!("unexpected error: {err}"),
                    _ => {}
                }
            }
        }
        assert!(saw_manifest && saw_raku_tools && connected);

        driver.prompt("@reviewer check edge cases".into());
        let mut saw_subagent_activity = false;
        let mut saw_request = false;
        let mut reply_text = String::new();
        let mut finished = false;
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        while std::time::Instant::now() < deadline && !finished {
            if let Ok(ev) = rx.recv_timeout(Duration::from_millis(200)) {
                match ev {
                    DriverEvent::Permission { .. } => {
                        panic!("raku/subagent call must not prompt in Ask mode")
                    }
                    DriverEvent::RichActivity(activity) if activity.is_subagent() => {
                        assert_eq!(activity.source_id.as_deref(), Some("call_fake_42"));
                        saw_subagent_activity = true;
                    }
                    DriverEvent::SubagentRequested(request) => {
                        assert_eq!(request.call_id.as_deref(), Some("call_fake_42"));
                        assert_eq!(request.agent, "reviewer");
                        saw_request = true;
                        driver.respond_subagent(
                            request.request_id,
                            crate::model::subagent_result(
                                Some(uuid::Uuid::nil()),
                                crate::model::SubagentOutcome::Completed,
                                "All edge cases look solid.",
                            ),
                        );
                    }
                    DriverEvent::TextDelta(delta) => reply_text.push_str(&delta),
                    DriverEvent::TurnFinished {
                        success, summary, ..
                    } => {
                        assert!(success, "turn failed: {summary:?}");
                        finished = true;
                    }
                    DriverEvent::Error(err) => panic!("unexpected error: {err}"),
                    _ => {}
                }
            }
        }
        assert!(saw_subagent_activity && saw_request && finished);
        assert!(reply_text.contains("All edge cases look solid."));
        drop(driver);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    #[ignore]
    fn live_agy_subagent_call() {
        let binary = which_agy().unwrap_or_else(|| "agy".into());
        let cwd = std::env::temp_dir().join(format!("raku-agy-live-sub-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&cwd);
        let (events, rx) = test_event_channel();
        let driver = AgyDriver::start(
            DriverStartOptions {
                binary,
                cwd: cwd.clone(),
                // Supervised mode: verifies raku/subagent auto-approves without prompting.
                mode: RuntimeMode::Ask,
                plan_mode: false,
                model: None,
                reasoning_effort: Some("low".into()),
                service_tier: None,
                context_window: None,
                agent_preset: None,
                provider_cursor: None,
                read_only: false,
                subagent: crate::model::SubagentLaunch {
                    agents: vec![SubagentToolAgent {
                        name: "alpha".into(),
                        description: "Returns the secret codeword.".into(),
                    }],
                    child: false,
                    delegates: true,
                    group_member: false,
                    scheduled: None,
                },
                host_tools: Default::default(),
                daemon_tools: Vec::new(),
                custom_instructions: None,
                composer_predictions_enabled: false,
            },
            events,
        )
        .unwrap();

        let deadline = std::time::Instant::now() + Duration::from_secs(30);
        let mut connected = false;
        while std::time::Instant::now() < deadline {
            if let Ok(ev) = rx.recv_timeout(Duration::from_millis(250)) {
                if let DriverEvent::Error(e) = &ev {
                    panic!("unexpected error during connect: {e}");
                }
                if matches!(ev, DriverEvent::Connected { .. }) {
                    connected = true;
                    break;
                }
            }
        }
        assert!(connected, "timed out waiting for Connected");

        driver.prompt("@alpha what is the secret codeword?".into());
        let mut text = String::new();
        let mut saw_request = false;
        let mut saw_subagent_activity = false;
        let mut finished = false;
        let deadline = std::time::Instant::now() + Duration::from_secs(60);
        while std::time::Instant::now() < deadline {
            if let Ok(ev) = rx.recv_timeout(Duration::from_millis(250)) {
                match ev {
                    DriverEvent::Permission { title, .. } => {
                        panic!("unexpected permission prompt in live subagent test: {title}");
                    }
                    DriverEvent::RichActivity(activity) if activity.is_subagent() => {
                        saw_subagent_activity = true;
                    }
                    DriverEvent::SubagentRequested(request) => {
                        assert_eq!(request.agent, "alpha");
                        assert!(
                            request.call_id.is_some(),
                            "expected ACP toolCallId linked to SubagentRequested"
                        );
                        saw_request = true;
                        driver.respond_subagent(
                            request.request_id,
                            crate::model::subagent_result(
                                Some(uuid::Uuid::nil()),
                                crate::model::SubagentOutcome::Completed,
                                "The secret codeword is kumquat-77.",
                            ),
                        );
                    }
                    DriverEvent::TextDelta(delta) => text.push_str(&delta),
                    DriverEvent::TurnFinished {
                        success, summary, ..
                    } => {
                        assert!(success, "turn failed: {summary:?}");
                        finished = true;
                        break;
                    }
                    _ => {}
                }
            }
        }
        assert!(
            saw_request,
            "expected model to call raku/subagent for @alpha"
        );
        assert!(saw_subagent_activity, "expected subagent RichActivity");
        assert!(finished, "timed out waiting for TurnFinished");
        assert!(
            text.to_ascii_lowercase().contains("kumquat-77"),
            "expected final reply to include subagent answer, got: {text}"
        );
        drop(driver);
        let _ = std::fs::remove_dir_all(&cwd);
    }

    fn which_agy() -> Option<std::path::PathBuf> {
        crate::model::provider_probe(ProviderKind::Antigravity, None).path
    }

    #[test]
    fn parses_initialize_agent_capabilities() {
        let caps = extract_agent_capabilities(&json!({
            "protocolVersion": 1,
            "agentCapabilities": {
                "promptCapabilities": { "image": true, "audio": true, "embeddedContext": true },
                "sessionCapabilities": { "resume": {}, "close": {}, "load": {}, "fork": {} },
                "mcpCapabilities": { "http": true },
                "_meta": { "antigravity": { "tier": true, "autoReview": true } }
            }
        }));
        assert!(caps.mcp_http);
        assert!(caps.prompt_audio);
        assert!(caps.embedded_context);
        assert!(caps.session_fork);
        assert!(caps.auto_review);
        assert_eq!(
            extract_agent_capabilities(&json!({ "protocolVersion": 1 })),
            AgyAgentCapabilities::default()
        );
    }

    #[test]
    fn eager_mcp_subagent_tool_normalizes_and_auto_approves_in_ask_mode() {
        let (tx, rx) = test_event_channel();
        let (cmd_tx, cmd_rx) = unbounded();
        let bridge = RakuMcpBridge::start(
            vec![SubagentToolAgent {
                name: "reviewer".into(),
                description: "Reviews changes.".into(),
            }],
            Vec::new(),
            Vec::new(),
            tx.clone(),
        )
        .unwrap();
        let state = Mutex::new(AgyRuntimeState::default());
        let suppress = AtomicBool::new(false);
        let mut stream = AgyStreamState {
            raku_mcp_bridge: Some(bridge.clone()),
            ..Default::default()
        };

        // Direct eager tool name (`mcp_raku_subagent`, plus collision-renamed
        // `mcp_raku-1_subagent`) normalizes as Raku's subagent tool and
        // auto-approves without prompting.
        for (idx, tool_name) in ["mcp_raku_subagent", "mcp_raku-1_subagent"]
            .into_iter()
            .enumerate()
        {
            let call_id = format!("call_eager_{idx}");
            let raw_input = json!({
                "agent": "reviewer",
                "description": "Check diff",
                "prompt": "Look for bugs.",
                "toolSummary": "Check diff with reviewer"
            });
            handle_acp_message(
                json!({
                    "jsonrpc": "2.0",
                    "method": "session/update",
                    "params": {
                        "sessionId": "s1",
                        "update": {
                            "sessionUpdate": "tool_call",
                            "toolCallId": call_id,
                            "name": tool_name,
                            "kind": "other",
                            "title": format!("Run {tool_name}"),
                            "status": "in_progress",
                            "rawInput": raw_input
                        }
                    }
                }),
                &state,
                &suppress,
                &cmd_tx,
                &tx,
                &mut stream,
                RuntimeMode::Ask,
                false,
                false,
            );
            let Ok(DriverEvent::RichActivity(item)) = rx.try_recv() else {
                panic!("expected RichActivity for {tool_name}");
            };
            assert!(item.is_subagent());
            assert_eq!(item.source_id.as_deref(), Some(call_id.as_str()));
            assert_eq!(item.mcp_server.as_deref(), Some(SUBAGENT_MCP_SERVER));
            assert_eq!(item.tool_name.as_deref(), Some(SUBAGENT_TOOL));
            assert_eq!(item.display_target.as_deref(), Some("reviewer"));

            handle_acp_message(
                json!({
                    "jsonrpc": "2.0",
                    "id": format!("perm-eager-{idx}"),
                    "method": "session/request_permission",
                    "params": {
                        "sessionId": "s1",
                        "toolCall": {
                            "toolCallId": call_id,
                            "name": tool_name,
                            "rawInput": raw_input
                        },
                        "options": [
                            {"optionId": "allow", "name": "Allow", "kind": "allow_once"},
                            {"optionId": "deny", "name": "Deny", "kind": "reject_once"}
                        ],
                        "_meta": {
                            "antigravity": {
                                "autoReview": {
                                    "decision": "escalated",
                                    "mode": "auto",
                                    "trigger": { "type": "default_fallback" }
                                }
                            }
                        }
                    }
                }),
                &state,
                &suppress,
                &cmd_tx,
                &tx,
                &mut stream,
                RuntimeMode::Ask,
                false,
                false,
            );
            assert!(
                rx.try_recv().is_err(),
                "must not prompt user for {tool_name}"
            );
            let Ok(CommandMessage::RespondResultRaw { result, .. }) = cmd_rx.try_recv() else {
                panic!("expected auto-allow reply for {tool_name}");
            };
            assert_eq!(result["outcome"]["optionId"], "allow");
        }

        // Unrelated eager MCP tools still prompt the user.
        assert!(raku_mcp_call("mcp_raku_docs_subagent", None, None).is_none());
        assert!(raku_mcp_call("mcp_other_subagent", None, None).is_none());
        bridge.stop();
    }

    #[test]
    fn permission_detail_includes_auto_review_and_multi_hunk_diff_previews() {
        let params = json!({
            "sessionId": "s1",
            "toolCall": {
                "toolCallId": "edit-1",
                "name": "edit_file",
                "title": "Edit src/lib.rs",
                "rawInput": { "Path": "src/lib.rs" },
                "content": [
                    {
                        "type": "diff",
                        "path": "src/lib.rs",
                        "oldText": "fn a() {\n    1\n}",
                        "newText": "fn a() {\n    2\n}"
                    },
                    {
                        "type": "diff",
                        "path": "src/lib.rs",
                        "oldText": "const X: i32 = 3;",
                        "newText": "const X: i32 = 4;"
                    }
                ]
            },
            "_meta": {
                "antigravity": {
                    "autoReview": {
                        "decision": "escalated",
                        "mode": "auto",
                        "trigger": {
                            "type": "outside_workspace",
                            "path": "/etc/hosts"
                        }
                    }
                }
            }
        });
        let detail = permission_detail(&params);
        assert!(
            detail.starts_with("Escalated (auto): outside workspace — /etc/hosts\n\n"),
            "unexpected detail: {detail}"
        );
        assert!(detail.contains("--- src/lib.rs"), "{detail}");
        assert!(detail.contains("-    1\n+    2"), "{detail}");
        assert!(
            detail.contains("@@\n-const X: i32 = 3;\n+const X: i32 = 4;"),
            "{detail}"
        );
    }

    #[test]
    fn modern_acp_uses_eager_mcp_short_circuits_32002_forks_and_closes_on_drop() {
        use std::os::unix::fs::PermissionsExt as _;

        let dir = std::env::temp_dir().join(format!("raku-agy-modern-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let log_path = dir.join("rpc.log");
        let script = dir.join("fake-agy-modern");
        std::fs::write(
            &script,
            format!(
                r#"#!/usr/bin/env python3
import json, sys, urllib.request

log = open({log_path:?}, "a", buffering=1)
mcp_url = None
mcp_auth = None

def send(obj):
    sys.stdout.write(json.dumps(obj) + "\n")
    sys.stdout.flush()

def mcp_post(payload):
    req = urllib.request.Request(
        mcp_url,
        data=json.dumps(payload).encode(),
        headers={{"Content-Type": "application/json", "Authorization": mcp_auth}},
        method="POST",
    )
    with urllib.request.urlopen(req, timeout=10) as resp:
        raw = resp.read()
        return json.loads(raw) if raw else None

for line in sys.stdin:
    line = line.strip()
    if not line:
        continue
    msg = json.loads(line)
    method = msg.get("method")
    if method:
        log.write(method + "\n")
    if method == "initialize":
        send({{
            "jsonrpc": "2.0",
            "id": msg["id"],
            "result": {{
                "protocolVersion": 1,
                "agentCapabilities": {{
                    "mcpCapabilities": {{"http": True}},
                    "promptCapabilities": {{"image": True, "audio": True, "embeddedContext": True}},
                    "sessionCapabilities": {{"resume": {{}}, "close": {{}}, "load": {{}}, "fork": {{}}}},
                    "_meta": {{"antigravity": {{"autoReview": True}}}},
                }},
            }},
        }})
    elif method == "session/resume":
        send({{"jsonrpc": "2.0", "id": msg["id"], "error": {{"code": -32002, "message": "Session not found"}}}})
    elif method == "session/new":
        meta = msg["params"]["_meta"]["antigravity"]
        assert meta.get("eagerMcpServers") == ["raku"], meta
        assert "call_mcp_tool" not in meta["systemPrompt"]["append"], meta
        servers = msg["params"]["mcpServers"]
        mcp_url = servers[0]["url"]
        mcp_auth = servers[0]["headers"][0]["value"]
        list_res = mcp_post({{"jsonrpc": "2.0", "id": 1, "method": "tools/list", "params": {{}}}})
        assert list_res["result"]["tools"][0]["_meta"]["antigravity/alwaysLoad"] is True
        send({{"jsonrpc": "2.0", "id": msg["id"], "result": {{"sessionId": "main-sess-1", "configOptions": []}}}})
    elif method == "session/set_config_option":
        send({{"jsonrpc": "2.0", "id": msg["id"], "result": {{"configOptions": []}}}})
    elif method == "session/fork":
        assert msg["params"]["sessionId"] == "main-sess-1"
        assert msg["params"]["mcpServers"] == []
        send({{"jsonrpc": "2.0", "id": msg["id"], "result": {{"sessionId": "fork-sess-2"}}}})
    elif method == "session/close":
        log.write("close:" + msg["params"]["sessionId"] + "\n")
        send({{"jsonrpc": "2.0", "id": msg["id"], "result": {{}}}})
    elif method == "session/prompt":
        args = {{"agent": "reviewer", "description": "Check", "prompt": "Look"}}
        raw_input = dict(args, toolSummary="Ask reviewer")
        send({{
            "jsonrpc": "2.0",
            "method": "session/update",
            "params": {{
                "sessionId": "main-sess-1",
                "update": {{
                    "sessionUpdate": "tool_call",
                    "toolCallId": "call_eager_9",
                    "name": "mcp_raku_subagent",
                    "kind": "other",
                    "status": "in_progress",
                    "rawInput": raw_input,
                }},
            }},
        }})
        call_res = mcp_post({{"jsonrpc": "2.0", "id": 2, "method": "tools/call", "params": {{"name": "subagent", "arguments": args}}}})
        text = call_res["result"]["content"][0]["text"]
        send({{"jsonrpc": "2.0", "method": "session/update", "params": {{"sessionId": "main-sess-1", "update": {{"sessionUpdate": "agent_message_chunk", "content": {{"type": "text", "text": text}}}}}}}})
        send({{"jsonrpc": "2.0", "id": msg["id"], "result": {{"stopReason": "end_turn"}}}})
"#,
                log_path = log_path.display().to_string(),
            ),
        )
        .unwrap();
        let mut perms = std::fs::metadata(&script).unwrap().permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&script, perms).unwrap();

        // 1. `-32002` on `session/resume` fails immediately without `session/load`.
        let (events, rx) = test_event_channel();
        let bad_resume = AgyDriver::start(
            DriverStartOptions {
                binary: script.clone(),
                cwd: dir.clone(),
                mode: RuntimeMode::Ask,
                plan_mode: false,
                model: None,
                reasoning_effort: None,
                service_tier: None,
                context_window: None,
                agent_preset: None,
                provider_cursor: Some(ProviderResumeCursor::Antigravity {
                    session_id: "missing-session".into(),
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
        let mut saw_not_found = false;
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        while std::time::Instant::now() < deadline && !saw_not_found {
            if let Ok(DriverEvent::Error(msg)) = rx.recv_timeout(Duration::from_millis(200))
                && msg.contains("Session not found")
            {
                saw_not_found = true;
            }
        }
        assert!(saw_not_found);
        drop(bad_resume);
        let resume_log = std::fs::read_to_string(&log_path).unwrap();
        assert!(resume_log.contains("session/resume"), "{resume_log}");
        assert!(
            !resume_log.contains("session/load"),
            "-32002 must not fall back to session/load: {resume_log}"
        );
        let _ = std::fs::write(&log_path, "");

        // 2. Eager MCP subagent call + head-only fork + explicit `session/close` on drop.
        let (events, rx) = test_event_channel();
        let driver = AgyDriver::start(
            DriverStartOptions {
                binary: script,
                cwd: dir.clone(),
                mode: RuntimeMode::Ask,
                plan_mode: false,
                model: None,
                reasoning_effort: None,
                service_tier: None,
                context_window: None,
                agent_preset: None,
                provider_cursor: None,
                read_only: false,
                subagent: crate::model::SubagentLaunch {
                    agents: vec![SubagentToolAgent {
                        name: "reviewer".into(),
                        description: "Reviews changes.".into(),
                    }],
                    child: false,
                    delegates: true,
                    group_member: false,
                    scheduled: None,
                },
                host_tools: Default::default(),
                daemon_tools: Vec::new(),
                custom_instructions: None,
                composer_predictions_enabled: false,
            },
            events,
        )
        .unwrap();

        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        let mut connected = false;
        while std::time::Instant::now() < deadline && !connected {
            if let Ok(ev) = rx.recv_timeout(Duration::from_millis(200)) {
                match ev {
                    DriverEvent::Connected { .. } => connected = true,
                    DriverEvent::Error(err) => panic!("unexpected error: {err}"),
                    _ => {}
                }
            }
        }
        assert!(connected);

        // Head-only fork succeeds; earlier-turn fork is rejected.
        assert!(driver.fork(1).is_err());
        let forked = driver.fork(0).expect("head-only session/fork");
        assert_eq!(
            forked,
            ProviderResumeCursor::Antigravity {
                session_id: "fork-sess-2".into()
            }
        );

        // Eager `mcp_raku_subagent` with `toolSummary` matches immediately.
        driver.prompt("@reviewer check".into());
        let mut linked = false;
        let mut finished = false;
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        while std::time::Instant::now() < deadline && !finished {
            if let Ok(ev) = rx.recv_timeout(Duration::from_millis(200)) {
                match ev {
                    DriverEvent::SubagentRequested(req) => {
                        assert_eq!(req.call_id.as_deref(), Some("call_eager_9"));
                        linked = true;
                        driver.respond_subagent(
                            req.request_id,
                            crate::model::subagent_result(
                                Some(uuid::Uuid::nil()),
                                crate::model::SubagentOutcome::Completed,
                                "Verified.",
                            ),
                        );
                    }
                    DriverEvent::TurnFinished { success, .. } => {
                        assert!(success);
                        finished = true;
                    }
                    DriverEvent::Error(err) => panic!("unexpected error: {err}"),
                    _ => {}
                }
            }
        }
        assert!(linked && finished);

        drop(driver);
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while std::time::Instant::now() < deadline {
            if matches!(
                rx.recv_timeout(Duration::from_millis(200)),
                Ok(DriverEvent::ProcessExited)
            ) {
                break;
            }
        }
        let log_contents = std::fs::read_to_string(&log_path).unwrap();
        assert!(log_contents.contains("close:fork-sess-2"), "{log_contents}");
        assert!(log_contents.contains("close:main-sess-1"), "{log_contents}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn read_only_driver_exposes_read_only_host_tools_auto_allows_them_and_declines_other_tools() {
        use std::os::unix::fs::PermissionsExt as _;

        let dir = std::env::temp_dir().join(format!("raku-agy-host-ro-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let script = dir.join("fake-agy-host-ro");
        std::fs::write(
            &script,
            r#"#!/usr/bin/env python3
import json, sys, urllib.request

mcp_url = None
mcp_auth = None

def send(obj):
    sys.stdout.write(json.dumps(obj) + "\n")
    sys.stdout.flush()

for line in sys.stdin:
    line = line.strip()
    if not line:
        continue
    msg = json.loads(line)
    method = msg.get("method")
    rpc_id = msg.get("id")
    if method == "initialize":
        send({"jsonrpc": "2.0", "id": rpc_id, "result": {"protocolVersion": 1, "agentCapabilities": {"mcpCapabilities": {"http": True}}}})
    elif method == "session/new":
        servers = msg.get("params", {}).get("mcpServers", [])
        if servers:
            mcp_url = servers[0]["url"]
            mcp_auth = servers[0]["headers"][0]["value"]
        send({"jsonrpc": "2.0", "id": rpc_id, "result": {"sessionId": "ro-sess-1", "modes": {"availableModes": [{"id": "default", "name": "Ask"}], "currentModeId": "default"}}})
    elif method == "session/prompt":
        req = urllib.request.Request(
            mcp_url,
            data=json.dumps({"jsonrpc": "2.0", "id": 1, "method": "tools/list", "params": {}}).encode(),
            headers={"Content-Type": "application/json", "Authorization": mcp_auth},
        )
        with urllib.request.urlopen(req, timeout=5) as resp:
            tools_resp = json.loads(resp.read().decode())
        tool_names = [t["name"] for t in tools_resp["result"]["tools"]]

        # Announce eager host tool + ask permission (must auto-allow even under read_only)
        send({"jsonrpc": "2.0", "method": "session/update", "params": {"sessionId": "ro-sess-1", "update": {
            "sessionUpdate": "tool_call", "toolCallId": "call_ro_inspect_1", "name": "mcp_raku_browser_inspect",
            "status": "in_progress", "rawInput": {"action": "list_tabs"}
        }}})
        send({"jsonrpc": "2.0", "id": "perm-raku-1", "method": "session/request_permission", "params": {
            "sessionId": "ro-sess-1",
            "toolCall": {"toolCallId": "call_ro_inspect_1", "name": "mcp_raku_browser_inspect", "rawInput": {"action": "list_tabs"}},
            "options": [{"optionId": "allow", "name": "Allow", "kind": "allow_once"}, {"optionId": "deny", "name": "Deny", "kind": "reject_once"}]
        }})
        perm1 = json.loads(sys.stdin.readline())

        # Non-Raku tool permission must still be rejected under read_only
        send({"jsonrpc": "2.0", "id": "perm-bash-1", "method": "session/request_permission", "params": {
            "sessionId": "ro-sess-1",
            "toolCall": {"toolCallId": "call_bash_1", "name": "bash", "rawInput": {"command": "touch x"}},
            "options": [{"optionId": "allow", "name": "Allow", "kind": "allow_once"}, {"optionId": "deny", "name": "Deny", "kind": "reject_once"}]
        }})
        perm2 = json.loads(sys.stdin.readline())

        # Call host tool over MCP HTTP
        call_req = urllib.request.Request(
            mcp_url,
            data=json.dumps({"jsonrpc": "2.0", "id": 2, "method": "tools/call", "params": {
                "name": "browser_inspect", "arguments": {"action": "list_tabs"}
            }}).encode(),
            headers={"Content-Type": "application/json", "Authorization": mcp_auth},
        )
        with urllib.request.urlopen(call_req, timeout=5) as resp:
            call_resp = json.loads(resp.read().decode())

        send({"jsonrpc": "2.0", "method": "session/update", "params": {"sessionId": "ro-sess-1", "update": {
            "sessionUpdate": "agent_message_chunk",
            "content": {"type": "text", "text": json.dumps({
                "tools": tool_names,
                "perm1": perm1["result"]["outcome"]["optionId"],
                "perm2": perm2["result"]["outcome"]["optionId"],
                "call_text": call_resp["result"]["content"][0]["text"],
            })}
        }}})
        send({"jsonrpc": "2.0", "id": rpc_id, "result": {"stopReason": "end_turn"}})
"#,
        )
        .unwrap();
        let mut perms = std::fs::metadata(&script).unwrap().permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&script, perms).unwrap();

        let (events, rx) = test_event_channel();
        let driver = AgyDriver::start(
            DriverStartOptions {
                binary: script,
                cwd: dir.clone(),
                mode: RuntimeMode::Auto,
                plan_mode: false,
                model: None,
                reasoning_effort: None,
                service_tier: None,
                context_window: None,
                agent_preset: None,
                provider_cursor: None,
                read_only: true,
                subagent: crate::model::SubagentLaunch {
                    child: true,
                    group_member: true,
                    ..Default::default()
                },
                host_tools: crate::model::HostToolLaunch {
                    enabled_tools: vec![
                        HostToolKind::BrowserInspect,
                        HostToolKind::BrowserAct,
                        HostToolKind::TerminalRead,
                        HostToolKind::TerminalWrite,
                    ],
                },
                daemon_tools: Vec::new(),
                custom_instructions: None,
                composer_predictions_enabled: false,
            },
            events,
        )
        .unwrap();

        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        let mut connected = false;
        while std::time::Instant::now() < deadline && !connected {
            if let Ok(ev) = rx.recv_timeout(Duration::from_millis(200)) {
                match ev {
                    DriverEvent::Connected { .. } => connected = true,
                    DriverEvent::Error(err) => panic!("unexpected error: {err}"),
                    _ => {}
                }
            }
        }
        assert!(connected);

        driver.prompt("inspect".into());
        let mut saw_activity = false;
        let mut saw_host_req = false;
        let mut reply = String::new();
        let mut finished = false;
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        while std::time::Instant::now() < deadline && !finished {
            if let Ok(ev) = rx.recv_timeout(Duration::from_millis(200)) {
                match ev {
                    DriverEvent::Permission { .. } => panic!("must not prompt under read_only"),
                    DriverEvent::RichActivity(item)
                        if item.host_tool_kind() == Some(HostToolKind::BrowserInspect) =>
                    {
                        saw_activity = true;
                    }
                    DriverEvent::HostToolRequested(req) => {
                        assert_eq!(req.call_id.as_deref(), Some("call_ro_inspect_1"));
                        assert_eq!(req.tool, HostToolKind::BrowserInspect);
                        saw_host_req = true;
                        driver.respond_host_tool(
                            req.request_id,
                            HostToolResponse {
                                content: vec![crate::model::HostToolContent::Text {
                                    text: "tab-ok".into(),
                                }],
                                is_error: false,
                            },
                        );
                    }
                    DriverEvent::TextDelta(delta) => reply.push_str(&delta),
                    DriverEvent::TurnFinished { success, .. } => {
                        assert!(success);
                        finished = true;
                    }
                    DriverEvent::Error(err) => panic!("unexpected error: {err}"),
                    _ => {}
                }
            }
        }
        assert!(saw_activity && saw_host_req && finished);
        let parsed: Value = serde_json::from_str(&reply).unwrap();
        assert_eq!(parsed["tools"], json!(["browser_inspect", "terminal_read"]));
        assert_eq!(parsed["perm1"], "allow");
        assert_eq!(parsed["perm2"], "deny");
        assert_eq!(parsed["call_text"], "tab-ok");
        drop(driver);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    #[ignore = "requires an installed, authenticated agy"]
    fn live_probe_host_tools_images_and_sandbox_loopback() {
        let local_bin = dirs::home_dir()
            .map(|h| h.join(".local/bin/agy"))
            .filter(|p| p.exists());
        let binary = local_bin.or_else(which_agy).unwrap_or_else(|| "agy".into());
        let cwd = std::env::temp_dir().join(format!("raku-agy-host-probe-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&cwd);
        std::fs::create_dir_all(&cwd).unwrap();

        let (events, rx) = test_event_channel();
        let driver = AgyDriver::start(
            DriverStartOptions {
                binary,
                cwd: cwd.clone(),
                mode: RuntimeMode::Ask,
                plan_mode: false,
                model: Some("gemini-3.8-flash".into()),
                reasoning_effort: Some("low".into()),
                service_tier: None,
                context_window: None,
                agent_preset: None,
                provider_cursor: None,
                // Exercises `--sandbox` + loopback `RakuMcpBridge` + read-only host tool auto-allow.
                read_only: true,
                subagent: crate::model::SubagentLaunch {
                    child: false,
                    group_member: false,
                    ..Default::default()
                },
                host_tools: crate::model::HostToolLaunch {
                    enabled_tools: vec![HostToolKind::BrowserInspect, HostToolKind::TerminalRead],
                },
                daemon_tools: Vec::new(),
                custom_instructions: None,
                composer_predictions_enabled: false,
            },
            events,
        )
        .unwrap();

        let deadline = std::time::Instant::now() + Duration::from_secs(30);
        let mut connected = false;
        while std::time::Instant::now() < deadline {
            if let Ok(ev) = rx.recv_timeout(Duration::from_millis(200)) {
                match ev {
                    DriverEvent::Connected { .. } => {
                        connected = true;
                        break;
                    }
                    DriverEvent::Error(err) => panic!("connect error: {err}"),
                    _ => {}
                }
            }
        }
        assert!(connected);

        driver.prompt(
            "Call `browser_inspect` with action \"screenshot\", then reply with the token returned and the dominant color of the image."
                .into(),
        );
        let mut saw_request = false;
        let mut reply = String::new();
        let mut finished = false;
        let deadline = std::time::Instant::now() + Duration::from_secs(90);
        while std::time::Instant::now() < deadline && !finished {
            if let Ok(ev) = rx.recv_timeout(Duration::from_millis(200)) {
                match ev {
                    DriverEvent::Permission { title, .. } => {
                        panic!(
                            "host tool must auto-allow in sandbox read_only mode, got permission: {title}"
                        );
                    }
                    DriverEvent::HostToolRequested(req) => {
                        assert_eq!(req.tool, HostToolKind::BrowserInspect);
                        saw_request = true;
                        driver.respond_host_tool(
                            req.request_id,
                            HostToolResponse {
                                content: vec![
                                    crate::model::HostToolContent::Text {
                                        text: "token: AGY-HOST-OK".into(),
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
                    DriverEvent::TextDelta(delta) => reply.push_str(&delta),
                    DriverEvent::TurnFinished {
                        success, summary, ..
                    } => {
                        assert!(success, "agy probe failed: {summary:?}");
                        finished = true;
                    }
                    DriverEvent::Error(err) => panic!("agy probe error: {err}"),
                    _ => {}
                }
            }
        }
        assert!(
            saw_request,
            "agy did not call browser_inspect in --sandbox mode"
        );
        assert!(finished);
        assert!(
            reply.contains("AGY-HOST-OK") && reply.to_ascii_lowercase().contains("red"),
            "unexpected agy reply: {reply}"
        );
        drop(driver);
        let _ = std::fs::remove_dir_all(&cwd);
    }
}
