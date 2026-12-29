//! Codex app-server transport.

use super::compaction::CompactionTracker;
use raku_protocol::capabilities::RuntimeCapabilities;
use raku_protocol::compaction::{
    CompactionRequest, CompactionStatus, CompactionTrigger, ContextCompaction,
};
use raku_protocol::context_inspection::{
    ContextBreakdown, ContextDetail, ContextToolCatalog, ContextToolServer, PromptInjection,
    RakuToolContextSource,
};
use std::collections::{HashMap, HashSet};
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Context as _, anyhow};
use crossbeam_channel::{Sender, bounded, unbounded};
use parking_lot::Mutex;
use serde_json::{Value, json};
#[cfg(test)]
use uuid::Uuid;

use crate::composer_prediction::SampleSlot;
use crate::driver::{
    DriverControl, DriverEventSender, DriverEventSink, DriverStartOptions, SessionOptions,
};
use crate::model::{
    ActivityItem, ActivityKind, BackgroundWorkEvent, BackgroundWorkItem, BackgroundWorkKey,
    BackgroundWorkKind, BackgroundWorkStatus, DriverEvent, GoalOperation, NoticeLevel,
    PermissionOption, PlanStep, ProviderResumeCursor, RuntimeMode, ThreadGoal, ThreadGoalStatus,
    UserInputAnswer, UserInputDelivery, UserInputOption, UserInputQuestion, unix_time_millis,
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
        answers: Vec<UserInputAnswer>,
    },
    /// Answer an `item/tool/call` for the `subagent` dynamic tool.
    RespondSubagent {
        request_id: String,
        result: String,
    },
    /// Answer an `item/tool/call` for a Raku `raku_*` host tool.
    RespondHostTool {
        request_id: String,
        response: crate::model::HostToolResponse,
    },
    Rollback {
        turns: usize,
        response: Sender<Result<(), String>>,
    },
    PrepareFork {
        turns_to_remove: usize,
        response: Sender<Result<(String, String), String>>,
    },
    Options(SessionOptions),
    Goal(GoalOperation),
    /// Answer from the newest `thread/tokenUsage/updated` report.
    ContextBreakdown,
    ContextToolsPage {
        request: Box<ContextToolsRequest>,
        cursor: String,
    },
    RefreshBackgroundWork,
    StopBackgroundWork {
        key: BackgroundWorkKey,
        control_id: String,
    },
    FetchTurnsPage {
        cursor: String,
    },
    RetryLegacyResume(Value),
    FetchInitialTurns,
    ReadThreadTurns,
    RetryWithoutAudio(PendingAudioRequest),
    RefreshSkills,
    RequestPromptSuggestion {
        completion_token: u64,
    },
    CancelPromptSuggestion {
        completion_token: u64,
    },
    TimeoutPromptSuggestion {
        rpc_id: u64,
        completion_token: u64,
    },
    Raw(Value),
    GeneratedTitle(String),
    Shutdown,
}

enum PendingAudioRequest {
    TurnStart(Value),
    TurnSteer { params: Value, text: String },
}

enum PendingCodexApproval {
    Permissions { granted: Value },
    CommandExecution { decisions: HashMap<String, Value> },
}

struct CodexTitleRequest {
    prompt: String,
}

struct CodexTitleGeneration {
    enabled: bool,
    launched: bool,
    pending: Option<CodexTitleRequest>,
}

#[derive(Default)]
struct BackgroundRpcState {
    cwd: PathBuf,
    instruction_sources: Vec<String>,
    compactions: HashMap<u64, ContextCompaction>,
    /// Kept through the lifecycle, since the RPC acknowledgement may precede
    /// or follow the native maintenance turn.
    manual_compaction: Option<ContextCompaction>,
    compaction_turn_ids: HashSet<String>,
    lists: HashSet<u64>,
    stops: HashMap<u64, BackgroundWorkKey>,
    unsupported: bool,
    /// Not an RPC: the model `thread/start` or `thread/resume` resolved to.
    /// Shared with the writer because a collaboration mode must name a model
    /// even when the session leaves the choice to Codex.
    thread_model: Option<String>,
    context_tools: HashMap<u64, Box<ContextToolsRequest>>,
    context_generation: u64,
    turns_list_rpcs: HashSet<u64>,
    turns_pages_fetched: usize,
    initial_turns_list_rpcs: HashSet<u64>,
    read_thread_turns_rpcs: HashSet<u64>,
    open_thread_rpc_id: Option<u64>,
    is_resumed_thread: bool,
    legacy_resume_params: Option<Value>,
    audio_unsupported: bool,
    pending_audio_turns: HashMap<u64, PendingAudioRequest>,
    skills_list_rpcs: HashSet<u64>,
    quiet_rpcs: HashSet<u64>,
    prompt_samples: HashMap<u64, PendingPromptSample>,
    next_completion_token: u64,
    latest_completion: Option<(u64, String)>,
    last_sampled_token: Option<u64>,
    in_flight_prompt_sample: Option<(u64, u64)>,
    last_user_prompt: Option<String>,
    pending_approvals: HashMap<String, PendingCodexApproval>,
    pending_elicitations: HashMap<String, Value>,
    enabled_host_tools: Vec<crate::model::HostToolKind>,
    enabled_daemon_tools: Vec<crate::model::DaemonToolKind>,
}

struct ContextToolsRequest {
    breakdown: Box<ContextBreakdown>,
    thread_id: String,
    servers: Vec<ContextToolServer>,
    cursors: HashSet<String>,
    generation: u64,
}

enum PendingBackgroundRpc {
    Compact(ContextCompaction),
    List,
    Stop(BackgroundWorkKey),
    ContextTools(Box<ContextToolsRequest>),
    TurnsPage,
    InitialTurnsList,
    ReadThreadTurns,
    SkillsList,
    Quiet,
    PromptSample {
        id: u64,
        sample: PendingPromptSample,
    },
}

const PROMPT_SAMPLE_TIMEOUT: Duration = Duration::from_secs(15);

struct PendingPromptSample {
    completion_token: u64,
    expected_turn_id: String,
    previous_user_prompt: Option<String>,
    cancelled: bool,
    _slot: Option<SampleSlot>,
}

fn cancel_prompt_sample_in_state(state: &mut BackgroundRpcState) -> Option<u64> {
    let (rpc_id, _) = state.in_flight_prompt_sample.take()?;
    if let Some(sample) = state.prompt_samples.get_mut(&rpc_id) {
        sample.cancelled = true;
    }
    Some(rpc_id)
}

fn prompt_sample_cancel_message(cancel_rpc_id: u64, sample_rpc_id: u64) -> Value {
    json!({
        "method": "thread/sample/cancel",
        "id": cancel_rpc_id,
        "params": {
            "requestId": sample_rpc_id,
        },
    })
}

/// Raku-originated `thread/goal/*` requests awaiting their responses, plus
/// whether this Codex build answered the initial probe with "method not
/// found" — older app-servers have no goal API and should stay quiet.
#[derive(Default)]
struct GoalRpcState {
    pending: HashMap<u64, PendingGoalRpc>,
    unsupported: bool,
}

enum PendingGoalRpc {
    /// `thread/goal/get`. The automatic post-connect probe is `quiet`: its
    /// failure classifies support without surfacing an error.
    Get {
        quiet: bool,
    },
    Set,
    Clear,
    /// The clear half of a replace. Success chains the held set through the
    /// writer so the new objective starts with fresh accounting.
    ClearThenSet {
        objective: Option<String>,
        status: Option<ThreadGoalStatus>,
    },
}

impl BackgroundRpcState {
    fn take(&mut self, id: u64) -> Option<PendingBackgroundRpc> {
        if let Some(item) = self.compactions.remove(&id) {
            Some(PendingBackgroundRpc::Compact(item))
        } else if self.lists.remove(&id) {
            Some(PendingBackgroundRpc::List)
        } else if let Some(request) = self.context_tools.remove(&id) {
            Some(PendingBackgroundRpc::ContextTools(request))
        } else if self.turns_list_rpcs.remove(&id) {
            Some(PendingBackgroundRpc::TurnsPage)
        } else if self.initial_turns_list_rpcs.remove(&id) {
            Some(PendingBackgroundRpc::InitialTurnsList)
        } else if self.read_thread_turns_rpcs.remove(&id) {
            Some(PendingBackgroundRpc::ReadThreadTurns)
        } else if self.skills_list_rpcs.remove(&id) {
            Some(PendingBackgroundRpc::SkillsList)
        } else if self.quiet_rpcs.remove(&id) {
            Some(PendingBackgroundRpc::Quiet)
        } else if let Some(sample) = self.prompt_samples.remove(&id) {
            Some(PendingBackgroundRpc::PromptSample { id, sample })
        } else {
            self.stops.remove(&id).map(PendingBackgroundRpc::Stop)
        }
    }
}

fn context_tools_page(
    id: u64,
    request: Box<ContextToolsRequest>,
    cursor: Option<String>,
    state: &Mutex<BackgroundRpcState>,
) -> Value {
    let message = json!({
        "method": "mcpServerStatus/list",
        "id": id,
        "params": {
            "threadId": request.thread_id,
            "detail": "toolsAndAuthOnly",
            "limit": 100,
            "cursor": cursor,
        },
    });
    state.lock().context_tools.insert(id, request);
    message
}

pub struct CodexDriver {
    commands: Sender<CommandMessage>,
    binary: PathBuf,
    cwd: PathBuf,
    mode: RuntimeMode,
}

impl CodexDriver {
    pub fn start(options: DriverStartOptions, events: DriverEventSender) -> anyhow::Result<Self> {
        let DriverStartOptions {
            binary,
            cwd,
            mode,
            plan_mode,
            model,
            reasoning_effort,
            service_tier,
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
        // A subagent cannot delegate further, and a read-only launch has no
        // tools beyond reading. Codex fixes a thread's tools at
        // `thread/start`, so a task's thread declares the tool even before
        // any agent is enabled. Panel-owning Codex threads also declare all
        // implemented host tools upfront regardless of initial `read_only`
        // state, with Desktop enforcing Read-only/Plan mode structurally.
        let delegates = !read_only && subagent.may_delegate() && subagent.delegates;
        let enabled_host_tools = host_tools.enabled_tools;
        let enabled_daemon_tools: Vec<crate::model::DaemonToolKind> = daemon_tools
            .into_iter()
            .filter(|tool| !read_only || tool.is_read_only())
            .collect();
        let host_tools_for_instructions = crate::model::HostToolLaunch {
            enabled_tools: enabled_host_tools.clone(),
        };
        let provider_session_id = match provider_cursor {
            Some(ProviderResumeCursor::Codex { thread_id }) => Some(thread_id),
            Some(cursor) => {
                return Err(anyhow!(
                    "cannot resume Codex from a {} cursor",
                    cursor.provider().display_name()
                ));
            }
            None => None,
        };
        let title_binary = binary.clone();
        let title_cwd = cwd.clone();
        let mut command = crate::command_env::command(&binary);
        // Codex leaves `update_plan` out unless config turns it on, and that
        // tool is what feeds the pinned task list.
        command.args(["app-server", "--stdio", "-c", UPDATE_PLAN_CONFIG]);
        let mut raku_tool_names = Vec::new();
        if delegates {
            raku_tool_names.push(crate::model::SUBAGENT_TOOL.to_owned());
        }
        for tool in &enabled_host_tools {
            raku_tool_names.push(tool.codex_tool_name().to_owned());
        }
        for tool in &enabled_daemon_tools {
            raku_tool_names.push(tool.codex_tool_name().to_owned());
        }
        let manifest = super::context_inspection::launch_manifest(
            &command,
            &super::system_instructions(
                read_only,
                &subagent,
                &host_tools_for_instructions,
                custom_instructions.as_deref(),
            ),
            raku_tool_names,
            Vec::new(),
        );
        let command = command
            .current_dir(&cwd)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut child =
            crate::command_env::spawn(command).context("failed to start `codex app-server`")?;
        let _ = events.send(DriverEvent::LaunchManifest(Box::new(manifest)));

        let stdin = child
            .stdin
            .take()
            .ok_or_else(|| anyhow!("Codex stdin unavailable"))?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| anyhow!("Codex stdout unavailable"))?;
        let stderr = child
            .stderr
            .take()
            .ok_or_else(|| anyhow!("Codex stderr unavailable"))?;
        let (commands, command_rx) = unbounded();
        let thread_id = Arc::new(Mutex::new(None::<String>));
        // The newest `tokenUsage` report, kept for the Context inspector.
        let token_usage = Arc::new(Mutex::new(None::<Value>));
        let turn_id = Arc::new(Mutex::new(None::<String>));
        let turn_ids = Arc::new(Mutex::new(Vec::<String>::new()));
        let pending_rollbacks = Arc::new(Mutex::new(HashMap::<
            u64,
            (usize, Sender<Result<(), String>>),
        >::new()));
        let pending_steers = Arc::new(Mutex::new(HashMap::<u64, String>::new()));
        let background_rpcs = Arc::new(Mutex::new(BackgroundRpcState {
            cwd: cwd.clone(),
            enabled_host_tools: enabled_host_tools.clone(),
            enabled_daemon_tools: enabled_daemon_tools.clone(),
            ..Default::default()
        }));
        let goal_rpcs = Arc::new(Mutex::new(GoalRpcState::default()));
        let title_generation = Arc::new(Mutex::new(CodexTitleGeneration {
            enabled: provider_session_id.is_none() && !subagent.child,
            launched: false,
            pending: None,
        }));

        let writer_thread_id = thread_id.clone();
        let writer_token_usage = token_usage.clone();
        let writer_turn_id = turn_id.clone();
        let writer_turn_ids = turn_ids.clone();
        let writer_pending_rollbacks = pending_rollbacks.clone();
        let writer_pending_steers = pending_steers.clone();
        let writer_background_rpcs = background_rpcs.clone();
        let writer_goal_rpcs = goal_rpcs.clone();
        let writer_title_generation = title_generation.clone();
        let writer_events = events.clone();
        let writer_commands = commands.clone();
        let writer_cwd = cwd.clone();
        let cwd_string = cwd.display().to_string();
        thread::Builder::new()
            .name("raku-codex-writer".into())
            .spawn(move || {
                let mut stdin = stdin;
                let initialize = json!({
                    "method": "initialize",
                    "id": 0,
                    "params": {
                        "clientInfo": {
                            "name": "raku",
                            "title": "Raku",
                            "version": env!("CARGO_PKG_VERSION")
                        },
                        "capabilities": {
                            "experimentalApi": true,
                            "requiredHumanApproval": true
                        }
                    }
                });
                if write_json_line(&mut stdin, &initialize).is_err()
                    || write_json_line(
                        &mut stdin,
                        &json!({
                            "method": "initialized",
                            "params": {}
                        }),
                    )
                    .is_err()
                {
                    let _ = writer_events.send(DriverEvent::Error(tr!(
                        "errors.initialize_codex_app_server"
                    )));
                    return;
                }

                // Every turn carries its own model, effort and tier, so changing
                // one of those is a new value here rather than a new process.
                // The permission policy is deliberately not in that set — see
                // `apply_options`.
                let (approval_policy, sandbox, approvals_reviewer) = if read_only {
                    // A side chat never asks: anything outside the read-only
                    // sandbox simply fails.
                    ("never", "read-only", "user")
                } else {
                    codex_permissions(mode)
                };
                let developer_instructions = super::system_instructions(
                    read_only,
                    &subagent,
                    &host_tools_for_instructions,
                    custom_instructions.as_deref(),
                );
                let mut model = model;
                let mut reasoning_effort = reasoning_effort;
                let mut service_tier = service_tier;
                let mut plan_mode = plan_mode;
                // The collaboration mode sticks to the thread, so after a plan
                // turn — or on a resumed thread, which may have been left in
                // plan mode — the next default turn must say so explicitly.
                let mut collaboration_mode_dirty = provider_session_id.is_some();
                // A resumed thread's tool description is the agent list of
                // the runtime that started it. The first prompt here carries
                // the current list as a hidden input item.
                let mut agents_note = (delegates && provider_session_id.is_some())
                    .then(|| crate::model::subagent_agents_note(&subagent.agents));
                let open_thread = if let Some(thread_id) = provider_session_id {
                    let mut legacy_params = json!({
                        "threadId": thread_id,
                        "cwd": cwd_string,
                        "approvalPolicy": approval_policy,
                        "sandbox": sandbox,
                        "approvalsReviewer": approvals_reviewer,
                        "developerInstructions": developer_instructions,
                    });
                    if let Some(model) = model.as_deref() {
                        legacy_params["model"] = json!(model);
                    }
                    if let Some(service_tier) = service_tier.as_deref() {
                        legacy_params["serviceTier"] = json!(service_tier);
                    }
                    let mut params = legacy_params.clone();
                    params["excludeTurns"] = json!(true);
                    params["initialTurnsPage"] = json!({
                        "limit": 100,
                        "sortDirection": "desc",
                        "itemsView": "summary"
                    });
                    {
                        let mut bg = writer_background_rpcs.lock();
                        bg.is_resumed_thread = true;
                        bg.legacy_resume_params = Some(legacy_params);
                    }
                    json!({
                        "method": "thread/resume",
                        "id": 1,
                        "params": params
                    })
                } else {
                    let mut params = json!({
                        "cwd": cwd_string,
                        "approvalPolicy": approval_policy,
                        "sandbox": sandbox,
                        "approvalsReviewer": approvals_reviewer,
                        "serviceName": "raku",
                        "developerInstructions": developer_instructions
                    });
                    // A dynamic tool is declared once and stored with the
                    // thread, so a resumed thread keeps it. Its description is
                    // the agent list as of this start; Raku validates the
                    // agent on every call either way.
                    let mut dynamic_tools = Vec::new();
                    if delegates {
                        dynamic_tools.push(json!({
                            "type": "function",
                            "name": crate::model::SUBAGENT_TOOL,
                            "description": crate::model::subagent_tool_description(&subagent.agents),
                            "inputSchema": crate::model::subagent_tool_input_schema(&subagent.agents),
                        }));
                    }
                    for tool in &enabled_host_tools {
                        let def = crate::model::host_tool_definition(*tool);
                        dynamic_tools.push(json!({
                            "type": "function",
                            "name": tool.codex_tool_name(),
                            "description": def.description,
                            "inputSchema": def.input_schema,
                        }));
                    }
                    for tool in &enabled_daemon_tools {
                        let def = crate::model::daemon_tool_definition(*tool);
                        dynamic_tools.push(json!({
                            "type": "function",
                            "name": tool.codex_tool_name(),
                            "description": def.description,
                            "inputSchema": def.input_schema,
                        }));
                    }
                    if !dynamic_tools.is_empty() {
                        params["dynamicTools"] = Value::Array(dynamic_tools);
                    }
                    if let Some(model) = model.as_deref() {
                        params["model"] = json!(model);
                    }
                    if let Some(service_tier) = service_tier.as_deref() {
                        params["serviceTier"] = json!(service_tier);
                    }
                    json!({
                        "method": "thread/start",
                        "id": 1,
                        "params": params
                    })
                };
                let mut last_raku_tools = None;
                if write_json_line(&mut stdin, &open_thread).is_ok()
                    && let Some(definitions) = open_thread.pointer("/params/dynamicTools").and_then(Value::as_array)
                {
                    let tools = super::context_inspection::raku_tool_context(
                        RakuToolContextSource::ToolDefinition,
                        &subagent.agents,
                        Some(definitions.clone()),
                    );
                    let _ = writer_events.send(DriverEvent::RakuToolsUpdated(Box::new(tools.clone())));
                    last_raku_tools = Some(tools);
                }

                let mut next_request_id = 10_u64;
                while let Ok(command) = command_rx.recv() {
                    let mut tools_after_write = None;
                    let message = match command {
                        CommandMessage::Compact(request) => {
                            let cancelled_sample = {
                                let mut bg = writer_background_rpcs.lock();
                                bg.latest_completion = None;
                                cancel_prompt_sample_in_state(&mut bg)
                            };
                            if let Some(sample_rpc_id) = cancelled_sample {
                                next_request_id += 1;
                                writer_background_rpcs.lock().quiet_rpcs.insert(next_request_id);
                                let _ = write_json_line(
                                    &mut stdin,
                                    &prompt_sample_cancel_message(next_request_id, sample_rpc_id),
                                );
                            }
                            let Some(thread_id) = wait_for_thread_id(&writer_thread_id) else {
                                let mut item = ContextCompaction::new(request.id, Some(CompactionTrigger::Manual), unix_time_millis());
                                item.error = Some(tr!("errors.codex_thread_open_incomplete"));
                                item.finish(CompactionStatus::Failed, unix_time_millis());
                                let _ = writer_events.send(DriverEvent::CompactionUpdated(item));
                                continue;
                            };
                            if writer_turn_id.lock().is_some() {
                                let mut item = ContextCompaction::new(request.id, Some(CompactionTrigger::Manual), unix_time_millis());
                                item.error = Some(tr!("compaction.busy"));
                                item.finish(CompactionStatus::Failed, unix_time_millis());
                                let _ = writer_events.send(DriverEvent::CompactionUpdated(item));
                                continue;
                            }
                            next_request_id += 1;
                            let item = ContextCompaction::new(request.id, Some(CompactionTrigger::Manual), unix_time_millis());
                            {
                                let mut background = writer_background_rpcs.lock();
                                background.manual_compaction = Some(item.clone());
                                background.compactions.insert(next_request_id, item);
                            }
                            json!({"method": "thread/compact/start", "id": next_request_id, "params": {"threadId": thread_id}})
                        }

                        CommandMessage::Prompt(text) => {
                            let cancelled_sample = {
                                let mut bg = writer_background_rpcs.lock();
                                bg.latest_completion = None;
                                bg.last_user_prompt = Some(text.clone());
                                cancel_prompt_sample_in_state(&mut bg)
                            };
                            if let Some(sample_rpc_id) = cancelled_sample {
                                next_request_id += 1;
                                writer_background_rpcs.lock().quiet_rpcs.insert(next_request_id);
                                let _ = write_json_line(
                                    &mut stdin,
                                    &prompt_sample_cancel_message(next_request_id, sample_rpc_id),
                                );
                            }
                            let Some(thread_id) = wait_for_thread_id(&writer_thread_id) else {
                                let _ = writer_events.send(DriverEvent::Error(tr!(
                                    "errors.codex_thread_open_incomplete"
                                )));
                                continue;
                            };
                            {
                                let mut title = writer_title_generation.lock();
                                if title.enabled && !title.launched && title.pending.is_none() {
                                    title.pending = Some(CodexTitleRequest {
                                        prompt: crate::model::side_chat_question(&text).to_owned(),
                                    });
                                }
                            }
                            next_request_id += 1;
                            let mut params = turn_start_params(
                                &thread_id,
                                text.clone(),
                                approval_policy,
                                approvals_reviewer,
                                sandbox,
                            );
                            let include_audio = !writer_background_rpcs.lock().audio_unsupported;
                            params["input"] = json!(codex_turn_input(&text, &writer_cwd, include_audio));
                            if let Some(note) = agents_note.take()
                                && let Some(input) = params["input"].as_array_mut()
                            {
                                input.push(json!({"type": "text", "text": note}));
                                tools_after_write = Some(super::context_inspection::raku_tool_context(
                                    RakuToolContextSource::PromptUpdate,
                                    &subagent.agents,
                                    None,
                                ));
                                let _ = writer_events.send(DriverEvent::PromptInjected(
                                    PromptInjection {
                                        label: tr!("context_inspector.injection_agents_note"),
                                        text: note,
                                    },
                                ));
                            }
                            if let Some(model) = model.as_deref() {
                                params["model"] = json!(model);
                            }
                            if let Some(reasoning_effort) = reasoning_effort.as_deref() {
                                params["effort"] = json!(reasoning_effort);
                            }
                            if let Some(service_tier) = service_tier.as_deref() {
                                params["serviceTier"] = json!(service_tier);
                            }
                            if plan_mode || collaboration_mode_dirty {
                                let mode_model = model
                                    .clone()
                                    .or_else(|| writer_background_rpcs.lock().thread_model.clone());
                                if let Some(mode_model) = mode_model {
                                    params["collaborationMode"] = collaboration_mode_params(
                                        plan_mode,
                                        &mode_model,
                                        reasoning_effort.as_deref(),
                                    );
                                    collaboration_mode_dirty = plan_mode;
                                }
                            }
                            if let Some(fallback) = strip_local_audio(&params) {
                                writer_background_rpcs
                                    .lock()
                                    .pending_audio_turns
                                    .insert(next_request_id, PendingAudioRequest::TurnStart(fallback));
                            }
                            json!({
                                "method": "turn/start",
                                "id": next_request_id,
                                "params": params
                            })
                        }
                        CommandMessage::Steer(text) => {
                            let cancelled_sample = {
                                let mut bg = writer_background_rpcs.lock();
                                bg.latest_completion = None;
                                cancel_prompt_sample_in_state(&mut bg)
                            };
                            if let Some(sample_rpc_id) = cancelled_sample {
                                next_request_id += 1;
                                writer_background_rpcs.lock().quiet_rpcs.insert(next_request_id);
                                let _ = write_json_line(
                                    &mut stdin,
                                    &prompt_sample_cancel_message(next_request_id, sample_rpc_id),
                                );
                            }
                            let (thread_id, active_turn_id) = (
                                writer_thread_id.lock().clone(),
                                writer_turn_id.lock().clone(),
                            );
                            let (Some(thread_id), Some(expected_turn_id)) =
                                (thread_id, active_turn_id)
                            else {
                                let _ = writer_events.send(DriverEvent::SteerRejected {
                                    message: text,
                                    reason: tr!(
                                        "errors.provider_no_active_turn",
                                        provider = "Codex"
                                    ),
                                });
                                continue;
                            };
                            next_request_id += 1;
                            let request_id = next_request_id;
                            let include_audio = !writer_background_rpcs.lock().audio_unsupported;
                            let input = codex_turn_input(&text, &writer_cwd, include_audio);
                            let steer_params = json!({
                                "threadId": thread_id,
                                "expectedTurnId": expected_turn_id,
                                "input": input
                            });
                            if let Some(fallback) = strip_local_audio(&steer_params) {
                                writer_background_rpcs.lock().pending_audio_turns.insert(
                                    request_id,
                                    PendingAudioRequest::TurnSteer {
                                        params: fallback,
                                        text: text.clone(),
                                    },
                                );
                            }
                            writer_pending_steers
                                .lock()
                                .insert(request_id, text.clone());
                            let message = json!({
                                "method": "turn/steer",
                                "id": request_id,
                                "params": steer_params
                            });
                            if let Err(error) = write_json_line(&mut stdin, &message) {
                                writer_background_rpcs
                                    .lock()
                                    .pending_audio_turns
                                    .remove(&request_id);
                                if let Some(text) = writer_pending_steers.lock().remove(&request_id)
                                {
                                    let _ = writer_events.send(DriverEvent::SteerRejected {
                                        message: text,
                                        reason: tr!(
                                            "errors.provider_transport_write",
                                            provider = "Codex",
                                            error = error
                                        ),
                                    });
                                }
                            }
                            continue;
                        }
                        CommandMessage::Cancel => {
                            let cancelled_sample = {
                                let mut bg = writer_background_rpcs.lock();
                                bg.latest_completion = None;
                                cancel_prompt_sample_in_state(&mut bg)
                            };
                            if let Some(sample_rpc_id) = cancelled_sample {
                                next_request_id += 1;
                                writer_background_rpcs.lock().quiet_rpcs.insert(next_request_id);
                                let _ = write_json_line(
                                    &mut stdin,
                                    &prompt_sample_cancel_message(next_request_id, sample_rpc_id),
                                );
                            }
                            let (Some(thread_id), Some(turn_id)) = (
                                writer_thread_id.lock().clone(),
                                writer_turn_id.lock().clone(),
                            ) else {
                                continue;
                            };
                            next_request_id += 1;
                            json!({
                                "method": "turn/interrupt",
                                "id": next_request_id,
                                "params": {"threadId": thread_id, "turnId": turn_id}
                            })
                        }
                        CommandMessage::Respond {
                            request_id,
                            option_id,
                        } => {
                            let id = parse_rpc_id(&request_id);
                            let pending = writer_background_rpcs
                                .lock()
                                .pending_approvals
                                .remove(&request_id);
                            match pending {
                                Some(PendingCodexApproval::Permissions { granted }) => {
                                    let (permissions, scope) = match option_id.as_str() {
                                        "accept" => (granted, "turn"),
                                        "acceptForSession" => (granted, "session"),
                                        _ => (json!({}), "turn"),
                                    };
                                    json!({
                                        "id": id,
                                        "result": {
                                            "permissions": permissions,
                                            "scope": scope
                                        }
                                    })
                                }
                                Some(PendingCodexApproval::CommandExecution { mut decisions }) => {
                                    let decision = decisions
                                        .remove(&option_id)
                                        .unwrap_or_else(|| json!(option_id));
                                    json!({
                                        "id": id,
                                        "result": {"decision": decision}
                                    })
                                }
                                None => json!({
                                    "id": id,
                                    "result": {"decision": option_id}
                                }),
                            }
                        }
                        CommandMessage::RespondUserInput {
                            request_id,
                            answers,
                        } => {
                            let id = parse_rpc_id(&request_id);
                            if let Some(elicitation) = writer_background_rpcs
                                .lock()
                                .pending_elicitations
                                .remove(&request_id)
                            {
                                let mut result = super::mcp_elicitation::elicitation_response(
                                    &elicitation,
                                    &answers,
                                );
                                if let Some(object) = result.as_object_mut() {
                                    object.entry("content").or_insert(Value::Null);
                                    object.entry("_meta").or_insert(Value::Null);
                                }
                                json!({"id": id, "result": result})
                            } else {
                                let answers = answers
                                    .into_iter()
                                    .map(|answer| {
                                        (answer.question_id, json!({"answers": answer.answers}))
                                    })
                                    .collect::<serde_json::Map<_, _>>();
                                json!({
                                    "id": id,
                                    "result": {"answers": answers}
                                })
                            }
                        }
                        CommandMessage::RespondSubagent { request_id, result } => json!({
                            "id": parse_rpc_id(&request_id),
                            "result": {
                                "contentItems": [{"type": "inputText", "text": result}],
                                "success": crate::model::subagent_result_succeeded(&result),
                            }
                        }),
                        CommandMessage::RespondHostTool {
                            request_id,
                            response,
                        } => {
                            let content_items = response
                                .content
                                .into_iter()
                                .map(|item| match item {
                                    crate::model::HostToolContent::Text { text } => {
                                        json!({ "type": "inputText", "text": text })
                                    }
                                    crate::model::HostToolContent::Image {
                                        mime_type,
                                        data_base64,
                                        ..
                                    } => {
                                        json!({
                                            "type": "inputImage",
                                            "imageUrl": format!("data:{mime_type};base64,{data_base64}")
                                        })
                                    }
                                    crate::model::HostToolContent::BlobImage {
                                        blob_ref,
                                        path_hint,
                                        width,
                                        height,
                                        ..
                                    } => {
                                        let target = path_hint
                                            .map(|path| path.display().to_string())
                                            .unwrap_or(blob_ref);
                                        json!({
                                            "type": "inputText",
                                            "text": format!("Screenshot image ({width}x{height}) saved at {target}")
                                        })
                                    }
                                })
                                .collect::<Vec<_>>();
                            json!({
                                "id": parse_rpc_id(&request_id),
                                "result": {
                                    "contentItems": content_items,
                                    "success": !response.is_error,
                                }
                            })
                        }
                        CommandMessage::Rollback { turns, response } => {
                            let Some(thread_id) = wait_for_thread_id(&writer_thread_id) else {
                                let _ = response
                                    .send(Err("Codex did not finish opening its thread.".into()));
                                continue;
                            };
                            let Some((turns, before_turn_id)) = revert_before_turn(
                                &writer_turn_ids.lock(),
                                &writer_background_rpcs.lock().compaction_turn_ids,
                                turns,
                            ) else {
                                let _ = response
                                    .send(Err("Codex has no turn to roll back.".into()));
                                continue;
                            };
                            next_request_id += 1;
                            let request_id = next_request_id;
                            writer_pending_rollbacks
                                .lock()
                                .insert(request_id, (turns, response));
                            let message = json!({
                                "method": "thread/revert",
                                "id": request_id,
                                "params": {
                                    "threadId": thread_id,
                                    "beforeTurnId": before_turn_id
                                }
                            });
                            if let Err(error) = write_json_line(&mut stdin, &message)
                                && let Some((_, response)) =
                                    writer_pending_rollbacks.lock().remove(&request_id)
                            {
                                let _ = response
                                    .send(Err(format!("Codex transport write failed: {error}")));
                            }
                            continue;
                        }
                        CommandMessage::PrepareFork {
                            turns_to_remove,
                            response,
                        } => {
                            let Some(thread_id) = wait_for_thread_id(&writer_thread_id) else {
                                let _ = response
                                    .send(Err("Codex did not finish opening its thread.".into()));
                                continue;
                            };
                            let last_turn_id = {
                                let turn_ids = writer_turn_ids.lock();
                                match fork_last_turn_id(&turn_ids, &writer_background_rpcs.lock().compaction_turn_ids, turns_to_remove) {
                                    Ok(turn_id) => turn_id,
                                    Err(error) => {
                                        let _ = response.send(Err(error));
                                        continue;
                                    }
                                }
                            };
                            let _ = response.send(Ok((thread_id, last_turn_id)));
                            continue;
                        }
                        CommandMessage::Options(options) => {
                            let plan_changed = plan_mode != options.plan_mode;
                            let settings_changed = model != options.model
                                || reasoning_effort != options.reasoning_effort
                                || service_tier != options.service_tier
                                || plan_changed;
                            if plan_changed {
                                collaboration_mode_dirty = true;
                            }
                            model = options.model;
                            reasoning_effort = options.reasoning_effort;
                            service_tier = options.service_tier;
                            plan_mode = options.plan_mode;
                            if !settings_changed {
                                continue;
                            }
                            let Some(active_thread_id) = writer_thread_id.lock().clone() else {
                                continue;
                            };
                            next_request_id += 1;
                            let thread_req_id = next_request_id;
                            let mut thread_params = json!({
                                "threadId": active_thread_id,
                                "model": model,
                                "effort": reasoning_effort,
                                "serviceTier": service_tier,
                            });
                            if plan_changed {
                                let mode_model = model
                                    .clone()
                                    .or_else(|| writer_background_rpcs.lock().thread_model.clone());
                                if let Some(mode_model) = mode_model {
                                    thread_params["collaborationMode"] = collaboration_mode_params(
                                        plan_mode,
                                        &mode_model,
                                        reasoning_effort.as_deref(),
                                    );
                                }
                            }
                            writer_background_rpcs
                                .lock()
                                .quiet_rpcs
                                .insert(thread_req_id);
                            let thread_msg = json!({
                                "method": "thread/settings/update",
                                "id": thread_req_id,
                                "params": thread_params,
                            });
                            if let Err(error) = write_json_line(&mut stdin, &thread_msg) {
                                let _ = writer_events.send(DriverEvent::Error(tr!(
                                    "errors.provider_transport_write",
                                    provider = "Codex",
                                    error = error
                                )));
                                break;
                            }
                            if let Some(active_turn_id) = writer_turn_id.lock().clone() {
                                next_request_id += 1;
                                let turn_req_id = next_request_id;
                                writer_background_rpcs
                                    .lock()
                                    .quiet_rpcs
                                    .insert(turn_req_id);
                                json!({
                                    "method": "turn/settings/update",
                                    "id": turn_req_id,
                                    "params": {
                                        "threadId": active_thread_id,
                                        "turnId": active_turn_id,
                                        "model": model,
                                        "effort": reasoning_effort,
                                        "serviceTier": service_tier,
                                    }
                                })
                            } else {
                                continue;
                            }
                        }
                        CommandMessage::Goal(operation) => {
                            let quiet = matches!(operation, GoalOperation::Refresh);
                            if writer_goal_rpcs.lock().unsupported {
                                if !quiet {
                                    let _ = writer_events.send(DriverEvent::Error(tr!(
                                        "errors.codex_goals_unsupported"
                                    )));
                                }
                                continue;
                            }
                            let Some(thread_id) = wait_for_thread_id(&writer_thread_id) else {
                                if !quiet {
                                    let _ = writer_events.send(DriverEvent::Error(tr!(
                                        "errors.codex_thread_open_incomplete"
                                    )));
                                }
                                continue;
                            };
                            next_request_id += 1;
                            let request_id = next_request_id;
                            let (pending, message) = match operation {
                                GoalOperation::Refresh => (
                                    PendingGoalRpc::Get { quiet: true },
                                    json!({
                                        "method": "thread/goal/get",
                                        "id": request_id,
                                        "params": {"threadId": thread_id}
                                    }),
                                ),
                                GoalOperation::Clear => (
                                    PendingGoalRpc::Clear,
                                    json!({
                                        "method": "thread/goal/clear",
                                        "id": request_id,
                                        "params": {"threadId": thread_id, "origin": "user"}
                                    }),
                                ),
                                GoalOperation::Set {
                                    objective,
                                    status,
                                    replace: true,
                                } => (
                                    PendingGoalRpc::ClearThenSet { objective, status },
                                    json!({
                                        "method": "thread/goal/clear",
                                        "id": request_id,
                                        "params": {"threadId": thread_id, "origin": "user"}
                                    }),
                                ),
                                GoalOperation::Set {
                                    objective,
                                    status,
                                    replace: false,
                                } => (
                                    PendingGoalRpc::Set,
                                    json!({
                                        "method": "thread/goal/set",
                                        "id": request_id,
                                        "params": goal_set_params(&thread_id, objective, status)
                                    }),
                                ),
                            };
                            writer_goal_rpcs.lock().pending.insert(request_id, pending);
                            message
                        }
                        CommandMessage::ContextBreakdown => {
                            // Re-publish the runtime's actual record so an
                            // inspector opened after attachment can recover
                            // metadata whose one-shot event was missed.
                            if let Some(tools) = &last_raku_tools {
                                let _ = writer_events.send(DriverEvent::RakuToolsUpdated(Box::new(tools.clone())));
                            }
                            let usage = writer_token_usage.lock().clone();
                            let instruction_sources = writer_background_rpcs
                                .lock()
                                .instruction_sources
                                .clone();
                            let breakdown = Box::new(super::context_inspection::codex_breakdown(
                                usage.as_ref(),
                                &instruction_sources,
                            ));
                            let Some(thread_id) = wait_for_thread_id(&writer_thread_id) else {
                                let _ = writer_events.send(DriverEvent::ContextBreakdownUpdated(breakdown));
                                continue;
                            };
                            let generation = {
                                let mut state = writer_background_rpcs.lock();
                                state.context_generation = state.context_generation.wrapping_add(1);
                                state.context_generation
                            };
                            next_request_id += 1;
                            context_tools_page(
                                next_request_id,
                                Box::new(ContextToolsRequest {
                                    breakdown,
                                    thread_id,
                                    servers: Vec::new(),
                                    cursors: HashSet::new(),
                                    generation,
                                }),
                                None,
                                &writer_background_rpcs,
                            )
                        }
                        CommandMessage::ContextToolsPage { request, cursor } => {
                            if request.generation != writer_background_rpcs.lock().context_generation {
                                continue;
                            }
                            next_request_id += 1;
                            context_tools_page(next_request_id, request, Some(cursor), &writer_background_rpcs)
                        }
                        CommandMessage::RefreshBackgroundWork => {
                            if writer_background_rpcs.lock().unsupported {
                                continue;
                            }
                            let Some(thread_id) = wait_for_thread_id(&writer_thread_id) else {
                                continue;
                            };
                            next_request_id += 1;
                            writer_background_rpcs.lock().lists.insert(next_request_id);
                            json!({
                                "method": "thread/backgroundTerminals/list",
                                "id": next_request_id,
                                "params": {
                                    "threadId": thread_id,
                                    "cursor": null,
                                    "limit": 100
                                }
                            })
                        }
                        CommandMessage::StopBackgroundWork { key, control_id } => {
                            let Some(thread_id) = wait_for_thread_id(&writer_thread_id) else {
                                let _ = writer_events.send(DriverEvent::BackgroundWork(
                                    BackgroundWorkEvent::StopFailed {
                                        key,
                                        message: tr!("errors.codex_thread_open_incomplete"),
                                    },
                                ));
                                continue;
                            };
                            next_request_id += 1;
                            writer_background_rpcs
                                .lock()
                                .stops
                                .insert(next_request_id, key);
                            json!({
                                "method": "thread/backgroundTerminals/terminate",
                                "id": next_request_id,
                                "params": {
                                    "threadId": thread_id,
                                    "processId": control_id
                                }
                            })
                        }
                        CommandMessage::FetchTurnsPage { cursor } => {
                            let Some(thread_id) = wait_for_thread_id(&writer_thread_id) else {
                                continue;
                            };
                            let Some(req_id) = ({
                                let mut bg = writer_background_rpcs.lock();
                                if bg.turns_pages_fetched >= 50 {
                                    None
                                } else {
                                    bg.turns_pages_fetched += 1;
                                    next_request_id += 1;
                                    bg.turns_list_rpcs.insert(next_request_id);
                                    Some(next_request_id)
                                }
                            }) else {
                                continue;
                            };
                            json!({
                                "method": "thread/turns/list",
                                "id": req_id,
                                "params": {
                                    "threadId": thread_id,
                                    "cursor": cursor,
                                    "limit": 100,
                                    "sortDirection": "desc",
                                    "itemsView": "summary"
                                }
                            })
                        }
                        CommandMessage::RetryLegacyResume(params) => {
                            next_request_id += 1;
                            {
                                let mut bg = writer_background_rpcs.lock();
                                bg.open_thread_rpc_id = Some(next_request_id);
                                bg.is_resumed_thread = false;
                            }
                            json!({
                                "method": "thread/resume",
                                "id": next_request_id,
                                "params": params
                            })
                        }
                        CommandMessage::FetchInitialTurns => {
                            let Some(thread_id) = wait_for_thread_id(&writer_thread_id) else {
                                continue;
                            };
                            next_request_id += 1;
                            {
                                let mut bg = writer_background_rpcs.lock();
                                bg.turns_pages_fetched = 0;
                                bg.initial_turns_list_rpcs.insert(next_request_id);
                            }
                            json!({
                                "method": "thread/turns/list",
                                "id": next_request_id,
                                "params": {
                                    "threadId": thread_id,
                                    "limit": 100,
                                    "sortDirection": "desc",
                                    "itemsView": "summary"
                                }
                            })
                        }
                        CommandMessage::RequestPromptSuggestion { completion_token } => {
                            let Some(thread_id) = writer_thread_id.lock().clone() else {
                                continue;
                            };
                            let (expected_turn_id, previous_user_prompt, cancelled_sample) = {
                                let mut bg = writer_background_rpcs.lock();
                                let Some((latest_token, turn_id)) = bg.latest_completion.clone()
                                else {
                                    continue;
                                };
                                if latest_token != completion_token
                                    || bg.last_sampled_token == Some(completion_token)
                                {
                                    continue;
                                }
                                let cancelled_sample = cancel_prompt_sample_in_state(&mut bg);
                                (turn_id, bg.last_user_prompt.clone(), cancelled_sample)
                            };
                            if let Some(sample_rpc_id) = cancelled_sample {
                                next_request_id += 1;
                                writer_background_rpcs.lock().quiet_rpcs.insert(next_request_id);
                                let _ = write_json_line(
                                    &mut stdin,
                                    &prompt_sample_cancel_message(next_request_id, sample_rpc_id),
                                );
                            }
                            let Some(slot) = SampleSlot::try_acquire() else {
                                continue;
                            };
                            next_request_id += 1;
                            let sample_rpc_id = next_request_id;
                            {
                                let mut bg = writer_background_rpcs.lock();
                                bg.last_sampled_token = Some(completion_token);
                                bg.in_flight_prompt_sample = Some((sample_rpc_id, completion_token));
                                bg.prompt_samples.insert(
                                    sample_rpc_id,
                                    PendingPromptSample {
                                        completion_token,
                                        expected_turn_id: expected_turn_id.clone(),
                                        previous_user_prompt,
                                        cancelled: false,
                                        _slot: Some(slot),
                                    },
                                );
                            }
                            let timeout_tx = writer_commands.clone();
                            let _ = std::thread::Builder::new()
                                .name("raku-codex-sample-timeout".into())
                                .spawn(move || {
                                    std::thread::sleep(PROMPT_SAMPLE_TIMEOUT);
                                    let _ = timeout_tx.send(CommandMessage::TimeoutPromptSuggestion {
                                        rpc_id: sample_rpc_id,
                                        completion_token,
                                    });
                                });
                            json!({
                                "method": "thread/sample",
                                "id": sample_rpc_id,
                                "params": {
                                    "threadId": thread_id,
                                    "expectedTurnId": expected_turn_id,
                                    "prompt": crate::composer_prediction::SAMPLE_PROMPT,
                                    "turnTrigger": "composer_predictions",
                                    "disableMcp": true,
                                    "effort": "low",
                                },
                            })
                        }
                        CommandMessage::CancelPromptSuggestion { completion_token } => {
                            let cancelled_sample = {
                                let mut bg = writer_background_rpcs.lock();
                                if bg
                                    .latest_completion
                                    .as_ref()
                                    .is_some_and(|(token, _)| *token == completion_token)
                                {
                                    bg.latest_completion = None;
                                }
                                if bg
                                    .in_flight_prompt_sample
                                    .is_some_and(|(_, token)| token == completion_token)
                                {
                                    cancel_prompt_sample_in_state(&mut bg)
                                } else {
                                    None
                                }
                            };
                            let Some(sample_rpc_id) = cancelled_sample else {
                                continue;
                            };
                            next_request_id += 1;
                            writer_background_rpcs.lock().quiet_rpcs.insert(next_request_id);
                            prompt_sample_cancel_message(next_request_id, sample_rpc_id)
                        }
                        CommandMessage::TimeoutPromptSuggestion {
                            rpc_id,
                            completion_token,
                        } => {
                            let cancelled_sample = {
                                let mut bg = writer_background_rpcs.lock();
                                if bg.in_flight_prompt_sample == Some((rpc_id, completion_token)) {
                                    cancel_prompt_sample_in_state(&mut bg)
                                } else {
                                    None
                                }
                            };
                            let Some(sample_rpc_id) = cancelled_sample else {
                                continue;
                            };
                            next_request_id += 1;
                            writer_background_rpcs.lock().quiet_rpcs.insert(next_request_id);
                            prompt_sample_cancel_message(next_request_id, sample_rpc_id)
                        }
                        CommandMessage::ReadThreadTurns => {
                            let Some(thread_id) = wait_for_thread_id(&writer_thread_id) else {
                                continue;
                            };
                            next_request_id += 1;
                            writer_background_rpcs
                                .lock()
                                .read_thread_turns_rpcs
                                .insert(next_request_id);
                            json!({
                                "method": "thread/read",
                                "id": next_request_id,
                                "params": {
                                    "threadId": thread_id,
                                    "includeTurns": true
                                }
                            })
                        }
                        CommandMessage::RetryWithoutAudio(request) => match request {
                            PendingAudioRequest::TurnStart(params) => {
                                next_request_id += 1;
                                json!({
                                    "method": "turn/start",
                                    "id": next_request_id,
                                    "params": params
                                })
                            }
                            PendingAudioRequest::TurnSteer { params, text } => {
                                next_request_id += 1;
                                let request_id = next_request_id;
                                writer_pending_steers
                                    .lock()
                                    .insert(request_id, text);
                                let message = json!({
                                    "method": "turn/steer",
                                    "id": request_id,
                                    "params": params
                                });
                                if let Err(error) = write_json_line(&mut stdin, &message)
                                    && let Some(text) =
                                        writer_pending_steers.lock().remove(&request_id)
                                {
                                    let _ = writer_events.send(DriverEvent::SteerRejected {
                                        message: text,
                                        reason: tr!(
                                            "errors.provider_transport_write",
                                            provider = "Codex",
                                            error = error
                                        ),
                                    });
                                }
                                continue;
                            }
                        },
                        CommandMessage::RefreshSkills => {
                            next_request_id += 1;
                            writer_background_rpcs
                                .lock()
                                .skills_list_rpcs
                                .insert(next_request_id);
                            json!({
                                "method": "skills/list",
                                "id": next_request_id,
                                "params": {"cwds": [cwd_string]}
                            })
                        }
                        CommandMessage::Raw(raw) => raw,
                        CommandMessage::GeneratedTitle(title) => {
                            let Some(thread_id) = wait_for_thread_id(&writer_thread_id) else {
                                continue;
                            };
                            // Update Raku even if persisting the name back to
                            // Codex fails; the app-server notification will
                            // echo the same value when the write succeeds.
                            let _ = writer_events
                                .send(DriverEvent::AutoTitleUpdated(Some(title.clone())));
                            next_request_id += 1;
                            json!({
                                "method": "thread/name/set",
                                "id": next_request_id,
                                "params": {"threadId": thread_id, "name": title}
                            })
                        }
                        CommandMessage::Shutdown => break,
                    };
                    if let Err(error) = write_json_line(&mut stdin, &message) {
                        let _ = writer_events.send(DriverEvent::Error(tr!(
                            "errors.provider_transport_write",
                            provider = "Codex",
                            error = error
                        )));
                        break;
                    }
                    if let Some(tools) = tools_after_write {
                        let _ = writer_events.send(DriverEvent::RakuToolsUpdated(Box::new(tools.clone())));
                        last_raku_tools = Some(tools);
                    }
                }
            })?;

        let reader_thread_id = thread_id.clone();
        let reader_turn_id = turn_id.clone();
        let reader_turn_ids = turn_ids.clone();
        let reader_pending_rollbacks = pending_rollbacks.clone();
        let reader_pending_steers = pending_steers.clone();
        let reader_background_rpcs = background_rpcs.clone();
        let reader_goal_rpcs = goal_rpcs.clone();
        let reader_title_generation = title_generation;
        let reader_commands = commands.clone();
        let reader_events = events.clone();
        let reader_token_usage = token_usage;
        let reader_thread = thread::Builder::new()
            .name("raku-codex-reader".into())
            .spawn(move || {
                let mut stream_state = CodexStreamState::default();
                for line in BufReader::new(stdout).lines() {
                    match line {
                        Ok(line) if !line.trim().is_empty() => {
                            match serde_json::from_str::<Value>(&line) {
                                Ok(value) => {
                                    if value.get("method").and_then(Value::as_str)
                                        == Some("thread/tokenUsage/updated")
                                        && value
                                            .pointer("/params/threadId")
                                            .and_then(Value::as_str)
                                            .is_none_or(|msg_tid| {
                                                reader_thread_id
                                                    .lock()
                                                    .as_deref()
                                                    .is_none_or(|active| msg_tid == active)
                                            })
                                        && let Some(usage) = value.pointer("/params/tokenUsage")
                                    {
                                        *reader_token_usage.lock() = Some(usage.clone());
                                    }
                                    let main_turn_started = is_codex_turn_started(
                                        &value,
                                        reader_thread_id.lock().as_deref(),
                                    );
                                    handle_codex_message(
                                        value,
                                        &reader_thread_id,
                                        &reader_turn_id,
                                        &reader_turn_ids,
                                        &reader_pending_rollbacks,
                                        &reader_pending_steers,
                                        &reader_background_rpcs,
                                        &reader_goal_rpcs,
                                        &reader_commands,
                                        &reader_events,
                                        &mut stream_state,
                                    );
                                    if main_turn_started {
                                        let request = {
                                            let mut title = reader_title_generation.lock();
                                            if title.enabled && !title.launched {
                                                let request = title.pending.take();
                                                title.launched = request.is_some();
                                                request
                                            } else {
                                                None
                                            }
                                        };
                                        if let Some(request) = request {
                                            let binary = title_binary.clone();
                                            let cwd = title_cwd.clone();
                                            let commands = reader_commands.clone();
                                            let _ = thread::Builder::new()
                                                .name("raku-codex-title".into())
                                                .spawn(move || {
                                                    if let Ok(title) = generate_codex_title(
                                                        &binary,
                                                        &cwd,
                                                        &request.prompt,
                                                    ) {
                                                        let _ = commands.send(
                                                            CommandMessage::GeneratedTitle(title),
                                                        );
                                                    }
                                                });
                                        }
                                    }
                                }
                                Err(error) => {
                                    let _ = reader_events.send(DriverEvent::Error(tr!(
                                        "errors.provider_invalid_json",
                                        provider = "Codex",
                                        error = error
                                    )));
                                }
                            }
                        }
                        Ok(_) => {}
                        Err(error) => {
                            let _ = reader_events.send(DriverEvent::Error(tr!(
                                "errors.provider_transport_read",
                                provider = "Codex",
                                error = error
                            )));
                            break;
                        }
                    }
                }
            })?;

        let last_visible_stderr = Arc::new(Mutex::new(None::<String>));
        let stderr_last_error = last_visible_stderr.clone();
        let stderr_events = events.clone();
        let stderr_thread = thread::Builder::new()
            .name("raku-codex-stderr".into())
            .spawn(move || {
                for line in BufReader::new(stderr).lines().map_while(Result::ok) {
                    if is_visible_stderr_notice(&line) {
                        let error = clean_stderr(&line);
                        *stderr_last_error.lock() = Some(error.clone());
                        let _ = stderr_events.send(DriverEvent::Error(error));
                    }
                }
            })?;

        thread::Builder::new()
            .name("raku-codex-process".into())
            .spawn(move || {
                let status = child.wait();
                let _ = reader_thread.join();
                let _ = stderr_thread.join();
                match status {
                    Ok(status) if !status.success() && last_visible_stderr.lock().is_none() => {
                        let _ = events.send(DriverEvent::Error(tr!(
                            "errors.provider_exited",
                            provider = "Codex app-server",
                            status = status
                        )));
                    }
                    Err(error) => {
                        let _ = events.send(DriverEvent::Error(tr!(
                            "errors.read_provider_exit_status",
                            provider = "Codex app-server",
                            error = error
                        )));
                    }
                    _ => {}
                }
                let _ = events.send(DriverEvent::ProcessExited);
            })?;

        Ok(Self {
            commands,
            binary,
            cwd,
            mode,
        })
    }
}

fn codex_permissions(mode: RuntimeMode) -> (&'static str, &'static str, &'static str) {
    match mode {
        RuntimeMode::Ask => ("untrusted", "read-only", "user"),
        RuntimeMode::AutoAcceptEdits => ("on-request", "workspace-write", "user"),
        RuntimeMode::Auto => ("on-request", "workspace-write", "auto_review"),
        RuntimeMode::FullAccess => ("never", "danger-full-access", "user"),
    }
}

fn codex_sandbox_policy(sandbox: &str) -> Value {
    match sandbox {
        "read-only" => json!({"type": "readOnly"}),
        "danger-full-access" => json!({"type": "dangerFullAccess"}),
        _ => json!({"type": "workspaceWrite"}),
    }
}

fn codex_turn_input(text: &str, cwd: &Path, include_audio: bool) -> Vec<Value> {
    let mut input = vec![json!({"type": "text", "text": text})];
    for (kind, path) in super::prompt_images::media_paths(text, cwd, include_audio) {
        let path = path.to_string_lossy();
        match kind {
            super::prompt_images::PromptMediaKind::Image => {
                input.push(json!({"type": "localImage", "path": path}));
            }
            super::prompt_images::PromptMediaKind::Audio => {
                input.push(json!({"type": "localAudio", "path": path}));
            }
            super::prompt_images::PromptMediaKind::Pdf
            | super::prompt_images::PromptMediaKind::Video => {}
        }
    }
    input
}

fn strip_local_audio(params: &Value) -> Option<Value> {
    let input = params.get("input")?.as_array()?;
    let mut removed = false;
    let filtered = input
        .iter()
        .filter(|item| {
            let is_audio = item.get("type").and_then(Value::as_str) == Some("localAudio");
            if is_audio {
                removed = true;
            }
            !is_audio
        })
        .cloned()
        .collect::<Vec<_>>();
    if !removed {
        return None;
    }
    let mut stripped = params.clone();
    stripped["input"] = Value::Array(filtered);
    Some(stripped)
}

fn is_codex_audio_input_error(value: &Value) -> (bool, bool) {
    let code = value.pointer("/error/code").and_then(Value::as_i64);
    let message = value
        .pointer("/error/message")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_ascii_lowercase();
    let schema_missing_audio = code == Some(-32602)
        && (message.contains("localaudio") || message.contains("unknown variant"));
    let should_retry = schema_missing_audio
        || code == Some(-32602)
        || message.contains("localaudio")
        || message.contains("unknown variant")
        || message.contains("audio")
        || message.contains("unsupported");
    (should_retry, schema_missing_audio)
}

fn turn_start_params(
    thread_id: &str,
    text: String,
    approval_policy: &str,
    approvals_reviewer: &str,
    sandbox: &str,
) -> Value {
    json!({
        "threadId": thread_id,
        "input": [{"type": "text", "text": text}],
        "approvalPolicy": approval_policy,
        "approvalsReviewer": approvals_reviewer,
        "sandboxPolicy": codex_sandbox_policy(sandbox),
        // Some current models default reasoning summaries to `none`. Raku has
        // a native reasoning disclosure, so explicitly request readable text.
        "summary": "auto"
    })
}

/// Codex's native collaboration mode for one turn (experimental API, opted
/// into at `initialize`). It takes precedence over the turn's own model and
/// effort, so it repeats them. `developer_instructions: null` selects Codex's
/// built-in instructions for the mode. In `plan` the agent explores read-only
/// and ends the turn with a `plan` item; verified on codex-cli 0.166.
fn collaboration_mode_params(plan: bool, model: &str, reasoning_effort: Option<&str>) -> Value {
    json!({
        "mode": if plan { "plan" } else { "default" },
        "settings": {
            "model": model,
            "reasoning_effort": reasoning_effort,
            "developer_instructions": null
        }
    })
}

/// `thread/goal/set` params. Omitted fields keep their provider-side value,
/// so a status-only change must not resend the objective.
fn goal_set_params(
    thread_id: &str,
    objective: Option<String>,
    status: Option<ThreadGoalStatus>,
) -> Value {
    let mut params = json!({"threadId": thread_id, "origin": "user"});
    if let Some(objective) = objective {
        params["objective"] = json!(objective);
    }
    if let Some(status) = status
        && let Ok(status) = serde_json::to_value(status)
    {
        params["status"] = status;
    }
    params
}

/// Parse the app-server's `goal` object. [`ThreadGoal`] mirrors its camelCase
/// field names, and serde ignores the extras (`threadId`, timestamps).
fn parse_thread_goal(goal: &Value) -> Option<ThreadGoal> {
    serde_json::from_value(goal.clone()).ok()
}

fn handle_goal_response(
    pending: PendingGoalRpc,
    value: &Value,
    goal_rpcs: &Mutex<GoalRpcState>,
    commands: &Sender<CommandMessage>,
    events: &impl DriverEventSink,
) {
    if let Some(error) = value.pointer("/error/message").and_then(Value::as_str) {
        match pending {
            PendingGoalRpc::Get { quiet } => {
                // The automatic probe classifies support; an older app-server
                // without the goal API should not toast on every connect.
                let lowered = error.to_ascii_lowercase();
                if lowered.contains("method not found") || lowered.contains("unsupported") {
                    goal_rpcs.lock().unsupported = true;
                }
                if !quiet {
                    let _ = events.send(DriverEvent::Error(error.to_owned()));
                }
            }
            PendingGoalRpc::Set | PendingGoalRpc::Clear | PendingGoalRpc::ClearThenSet { .. } => {
                let _ = events.send(DriverEvent::Error(error.to_owned()));
            }
        }
        return;
    }
    match pending {
        PendingGoalRpc::Get { .. } => {
            let goal = value.pointer("/result/goal").and_then(parse_thread_goal);
            let _ = events.send(DriverEvent::GoalUpdated(goal));
        }
        PendingGoalRpc::Set => {
            if let Some(goal) = value.pointer("/result/goal").and_then(parse_thread_goal) {
                let _ = events.send(DriverEvent::GoalUpdated(Some(goal)));
            }
        }
        PendingGoalRpc::Clear => {
            let _ = events.send(DriverEvent::GoalUpdated(None));
        }
        PendingGoalRpc::ClearThenSet { objective, status } => {
            let _ = events.send(DriverEvent::GoalUpdated(None));
            let _ = commands.send(CommandMessage::Goal(GoalOperation::Set {
                objective,
                status,
                replace: false,
            }));
        }
    }
}

impl DriverControl for CodexDriver {
    fn provider(&self) -> crate::model::ProviderKind {
        crate::model::ProviderKind::Codex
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

    fn refresh_background_work(&self) {
        let _ = self.commands.send(CommandMessage::RefreshBackgroundWork);
    }

    fn context_breakdown(&self, _detail: ContextDetail) {
        let _ = self.commands.send(CommandMessage::ContextBreakdown);
    }

    fn stop_background_work(&self, key: BackgroundWorkKey, control_id: String) {
        let _ = self
            .commands
            .send(CommandMessage::StopBackgroundWork { key, control_id });
    }

    fn respond(&self, request_id: String, option_id: String) {
        let _ = self.commands.send(CommandMessage::Respond {
            request_id,
            option_id,
        });
    }

    fn respond_subagent(&self, request_id: String, result: String) {
        let _ = self
            .commands
            .send(CommandMessage::RespondSubagent { request_id, result });
    }

    fn respond_host_tool(&self, request_id: String, response: crate::model::HostToolResponse) {
        let _ = self.commands.send(CommandMessage::RespondHostTool {
            request_id,
            response,
        });
    }

    fn respond_user_input(&self, request_id: String, answers: Vec<UserInputAnswer>) {
        let _ = self.commands.send(CommandMessage::RespondUserInput {
            request_id,
            answers,
        });
    }

    fn goal(&self, operation: GoalOperation) {
        let _ = self.commands.send(CommandMessage::Goal(operation));
    }

    fn request_prompt_suggestion(&self, completion_token: u64) {
        let _ = self
            .commands
            .send(CommandMessage::RequestPromptSuggestion { completion_token });
    }

    fn cancel_prompt_suggestion(&self, completion_token: u64) {
        let _ = self
            .commands
            .send(CommandMessage::CancelPromptSuggestion { completion_token });
    }

    fn apply_options(&self, options: SessionOptions) -> bool {
        // Model, effort, tier and the plan collaboration mode ride on every
        // `turn/start`, so the next turn picks them up. The approval policy and sandbox are not treated the
        // same way even though they are also per-turn fields: loosening or
        // tightening what an already-running agent may touch deserves a fresh
        // thread, so a mode change asks to be restarted instead.
        if options.mode != self.mode {
            return false;
        }
        self.commands.send(CommandMessage::Options(options)).is_ok()
    }

    fn rollback(&self, turns: usize) -> anyhow::Result<Option<ProviderResumeCursor>> {
        if turns == 0 {
            return Ok(None);
        }
        let (response_tx, response_rx) = bounded(1);
        self.commands
            .send(CommandMessage::Rollback {
                turns,
                response: response_tx,
            })
            .context("Codex driver stopped before rollback")?;
        response_rx
            .recv_timeout(Duration::from_secs(15))
            .context("timed out waiting for Codex conversation rollback")?
            .map_err(anyhow::Error::msg)?;
        Ok(None)
    }

    fn fork(&self, turns_to_remove: usize) -> anyhow::Result<ProviderResumeCursor> {
        let (response_tx, response_rx) = bounded(1);
        self.commands
            .send(CommandMessage::PrepareFork {
                turns_to_remove,
                response: response_tx,
            })
            .context("Codex driver stopped before forking")?;
        let (thread_id, last_turn_id) = response_rx
            .recv_timeout(Duration::from_secs(15))
            .context("timed out waiting for Codex conversation fork")?
            .map_err(anyhow::Error::msg)?;
        // Keep the source transport free while the caller's background task
        // creates and closes the fork in its own short-lived app-server.
        crate::codex_session::fork_session_at_turn(
            &self.binary,
            &self.cwd,
            &thread_id,
            &last_turn_id,
        )
    }
}

impl Drop for CodexDriver {
    fn drop(&mut self) {
        let _ = self.commands.send(CommandMessage::Shutdown);
    }
}

fn write_json_line(writer: &mut impl Write, value: &Value) -> std::io::Result<()> {
    serde_json::to_writer(&mut *writer, value)?;
    writer.write_all(b"\n")?;
    writer.flush()
}

const CODEX_TITLE_INSTRUCTIONS: &str = concat!(
    "Generate a concise title for the user's coding task. ",
    "Write the title in the predominant language of the user's request, preserving its script. ",
    "For mixed-language requests, follow the user's prose rather than code, paths, or technical identifiers. ",
    "A mostly Chinese request must receive a Chinese title; keep technical terms in their original form where appropriate. ",
    "Return only a plain title of at most six words, or a similarly short phrase in languages without spaces. ",
    "Do not use tools, quotes, markdown, labels, emoji, or ending punctuation."
);
const CODEX_TITLE_MODEL: &str = "gpt-6-luna";
const CODEX_TITLE_TIMEOUT: Duration = Duration::from_secs(60);

fn is_codex_turn_started(value: &Value, thread_id: Option<&str>) -> bool {
    let Some(thread_id) = thread_id else {
        return false;
    };
    value.get("method").and_then(Value::as_str) == Some("turn/started")
        && value.pointer("/params/threadId").and_then(Value::as_str) == Some(thread_id)
}

fn codex_title_thread_params(cwd: &Path) -> Value {
    json!({
        "cwd": cwd.display().to_string(),
        "approvalPolicy": "never",
        "approvalsReviewer": "user",
        "sandbox": "read-only",
        "model": CODEX_TITLE_MODEL,
        "allowProviderModelFallback": true,
        "environments": [],
        "serviceName": "raku-title",
        "baseInstructions": CODEX_TITLE_INSTRUCTIONS,
        "developerInstructions": CODEX_TITLE_INSTRUCTIONS,
        "ephemeral": true
    })
}

fn codex_title_turn_params(thread_id: &str, user_message: &str) -> Value {
    json!({
        "threadId": thread_id,
        "input": [{"type": "text", "text": user_message}],
        "approvalPolicy": "never",
        "approvalsReviewer": "user",
        "sandboxPolicy": {"type": "readOnly"},
        "effort": "low",
        "summary": "none",
        "outputSchema": {
            "type": "object",
            "properties": {
                "title": {"type": "string", "minLength": 1, "maxLength": 80}
            },
            "required": ["title"],
            "additionalProperties": false
        }
    })
}

/// Codex app-server can persist a thread name but does not generate one. Match
/// Codex Desktop's client-owned behavior with an isolated ephemeral turn, then
/// hand the result back to the main writer for `thread/name/set`.
fn generate_codex_title(binary: &Path, cwd: &Path, prompt: &str) -> anyhow::Result<String> {
    let features = crate::codex_cli::app_server_features(binary);
    if features.disable_feature {
        let (result, thread_opened) = generate_codex_title_once(binary, cwd, prompt, features);
        if result.is_ok() || thread_opened {
            return result;
        }
        return generate_codex_title_once(
            binary,
            cwd,
            prompt,
            crate::codex_cli::CodexAppServerFeatures::default(),
        )
        .0;
    }
    generate_codex_title_once(binary, cwd, prompt, features).0
}

fn generate_codex_title_once(
    binary: &Path,
    cwd: &Path,
    prompt: &str,
    features: crate::codex_cli::CodexAppServerFeatures,
) -> (anyhow::Result<String>, bool) {
    let mut thread_opened = false;
    let mut command = crate::command_env::command(binary);
    command.args(["app-server", "--stdio"]);
    crate::codex_cli::isolate_app_server(&mut command, features);
    command
        .current_dir(cwd)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    let mut child = match crate::command_env::spawn(&mut command)
        .context("failed to start Codex title generation")
    {
        Ok(child) => child,
        Err(error) => return (Err(error), false),
    };
    let mut stdin = match child
        .stdin
        .take()
        .ok_or_else(|| anyhow!("Codex title generation stdin is unavailable"))
    {
        Ok(stdin) => stdin,
        Err(error) => {
            let _ = child.kill();
            let _ = child.wait();
            return (Err(error), false);
        }
    };
    let stdout = match child
        .stdout
        .take()
        .ok_or_else(|| anyhow!("Codex title generation stdout is unavailable"))
    {
        Ok(stdout) => stdout,
        Err(error) => {
            drop(stdin);
            let _ = child.kill();
            let _ = child.wait();
            return (Err(error), false);
        }
    };
    let (messages, message_rx) = unbounded::<Value>();
    let reader = match thread::Builder::new()
        .name("raku-codex-title-reader".into())
        .spawn(move || {
            for line in BufReader::new(stdout).lines().map_while(Result::ok) {
                if let Ok(value) = serde_json::from_str::<Value>(&line) {
                    let _ = messages.send(value);
                }
            }
        }) {
        Ok(reader) => reader,
        Err(error) => {
            drop(stdin);
            let _ = child.kill();
            let _ = child.wait();
            return (Err(error.into()), false);
        }
    };

    let result = (|| -> anyhow::Result<String> {
        write_json_line(
            &mut stdin,
            &json!({
                "method": "initialize",
                "id": 0,
                "params": {
                    "clientInfo": {
                        "name": "raku-title",
                        "title": "Raku Title",
                        "version": env!("CARGO_PKG_VERSION")
                    },
                    "capabilities": {"experimentalApi": true}
                }
            }),
        )?;
        write_json_line(&mut stdin, &json!({"method": "initialized", "params": {}}))?;

        write_json_line(
            &mut stdin,
            &json!({
                "method": "thread/start",
                "id": 1,
                "params": codex_title_thread_params(cwd)
            }),
        )?;

        let deadline = Instant::now() + CODEX_TITLE_TIMEOUT;
        let mut title_thread_id = None::<String>;
        let mut generated = None::<String>;
        loop {
            let remaining = deadline
                .checked_duration_since(Instant::now())
                .ok_or_else(|| anyhow!("Codex title generation timed out"))?;
            let value = message_rx
                .recv_timeout(remaining)
                .context("Codex title generation stopped before completion")?;

            if value.get("id").and_then(Value::as_u64) == Some(1) && value.get("method").is_none() {
                if let Some(error) = value.pointer("/error/message").and_then(Value::as_str) {
                    return Err(anyhow!("Codex could not open a title thread: {error}"));
                }
                let thread_id = value
                    .pointer("/result/thread/id")
                    .and_then(Value::as_str)
                    .ok_or_else(|| anyhow!("Codex returned no title thread ID"))?
                    .to_owned();
                title_thread_id = Some(thread_id.clone());
                thread_opened = true;
                write_json_line(
                    &mut stdin,
                    &json!({
                        "method": "turn/start",
                        "id": 2,
                        "params": codex_title_turn_params(&thread_id, prompt)
                    }),
                )?;
                continue;
            }

            if value.get("method").and_then(Value::as_str) == Some("item/completed")
                && value.pointer("/params/threadId").and_then(Value::as_str)
                    == title_thread_id.as_deref()
                && value.pointer("/params/item/type").and_then(Value::as_str)
                    == Some("agentMessage")
                && let Some(text) = value.pointer("/params/item/text").and_then(Value::as_str)
            {
                generated = Some(text.to_owned());
                continue;
            }

            if value.get("method").and_then(Value::as_str) == Some("turn/completed")
                && value.pointer("/params/threadId").and_then(Value::as_str)
                    == title_thread_id.as_deref()
            {
                let status = value
                    .pointer("/params/turn/status")
                    .and_then(Value::as_str)
                    .unwrap_or("failed");
                if status != "completed" {
                    let message = value
                        .pointer("/params/turn/error/message")
                        .and_then(Value::as_str)
                        .unwrap_or("the title turn did not complete");
                    return Err(anyhow!("Codex title generation failed: {message}"));
                }
                return generated
                    .as_deref()
                    .and_then(normalize_codex_title)
                    .ok_or_else(|| anyhow!("Codex returned an empty task title"));
            }
        }
    })();

    drop(stdin);
    let _ = child.kill();
    let _ = child.wait();
    let _ = reader.join();
    (result, thread_opened)
}

fn normalize_codex_title(raw: &str) -> Option<String> {
    let raw = raw.trim();
    let decoded = serde_json::from_str::<Value>(raw)
        .ok()
        .and_then(|value| match value {
            Value::String(title) => Some(title),
            Value::Object(object) => object
                .get("title")
                .and_then(Value::as_str)
                .map(str::to_owned),
            _ => None,
        });
    let candidate = decoded.as_deref().unwrap_or(raw);
    let line = candidate
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty() && !line.starts_with("```") && *line != "json")?;
    let line = line
        .strip_prefix("Title:")
        .or_else(|| line.strip_prefix("title:"))
        .unwrap_or(line)
        .trim();
    let title = line
        .trim_matches(|character| matches!(character, '"' | '\'' | '`' | '#' | '*' | '_'))
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    let title = title.trim_end_matches(['.', ',', ':', ';']).trim();
    if title.is_empty() {
        return None;
    }
    let title = title.chars().take(80).collect::<String>();
    let title = title.trim_end().to_owned();
    (!title.is_empty()).then_some(title)
}

fn wait_for_thread_id(thread_id: &Mutex<Option<String>>) -> Option<String> {
    for _ in 0..500 {
        if let Some(thread_id) = thread_id.lock().clone() {
            return Some(thread_id);
        }
        thread::sleep(Duration::from_millis(20));
    }
    None
}

fn fork_last_turn_id(
    turn_ids: &[String],
    compaction_turn_ids: &HashSet<String>,
    turns_to_remove: usize,
) -> Result<String, String> {
    turn_ids
        .iter()
        .rev()
        .filter(|id| !compaction_turn_ids.contains(*id))
        .nth(turns_to_remove)
        .cloned()
        .ok_or_else(|| "Codex has no completed turn at that response.".to_owned())
}

fn rollback_native_turn_count(
    turn_ids: &[String],
    compaction_turn_ids: &HashSet<String>,
    visible_turns: usize,
) -> usize {
    if visible_turns == 0 {
        return 0;
    }
    turn_ids
        .iter()
        .enumerate()
        .rev()
        .filter(|(_, id)| !compaction_turn_ids.contains(*id))
        .nth(visible_turns - 1)
        .map_or(turn_ids.len(), |(index, _)| turn_ids.len() - index)
}

/// The `-c` override that offers Codex's `update_plan` tool to the model.
const UPDATE_PLAN_CONFIG: &str = "tools.update_plan.enabled=true";

/// One activity per `turn/plan/updated`, like each Claude task-tool call. Its
/// plan steps feed the pinned task list; the app keeps Plan activities out of
/// the transcript, so the title and checklist detail are never shown there.
///
/// Codex 0.166 only offers the `update_plan` tool when config sets
/// `tools.update_plan.enabled`, so the driver passes [`UPDATE_PLAN_CONFIG`].
fn codex_plan_activity(params: &Value) -> Option<ActivityItem> {
    let steps = params
        .get("plan")
        .and_then(Value::as_array)?
        .iter()
        .filter_map(|entry| {
            let step = entry.get("step").and_then(Value::as_str)?.trim();
            (!step.is_empty()).then(|| (step, entry.get("status").and_then(Value::as_str)))
        })
        .collect::<Vec<_>>();
    if steps.is_empty() {
        return None;
    }
    let completed = steps
        .iter()
        .filter(|(_, status)| *status == Some("completed"))
        .count();
    let title = steps
        .iter()
        .find(|(_, status)| *status == Some("inProgress"))
        .map(|(step, _)| (*step).to_owned())
        .unwrap_or_else(|| {
            if completed == steps.len() {
                tr!("activity.plan_completed", count = steps.len())
            } else {
                tr!("activity.plan_updated")
            }
        });
    let mut checklist = params
        .get("explanation")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .map(|text| format!("{text}\n\n"))
        .unwrap_or_default();
    for (step, status) in &steps {
        let marker = match *status {
            Some("completed") => "✓",
            Some("inProgress") => "→",
            _ => "○",
        };
        checklist.push_str(&format!("{marker} {step}\n"));
    }
    checklist.push_str(&tr!(
        "activity.plan_progress",
        completed = completed,
        total = steps.len()
    ));
    Some(
        ActivityItem::new(
            Some(format!("plan-{}", uuid::Uuid::new_v4())),
            ActivityKind::Plan,
            title,
            Some(checklist),
            true,
        )
        .with_plan_steps(PlanStep::list_from_value(params)),
    )
}

/// The native turn count to drop and the first turn `thread/revert` removes.
///
/// Codex replaced `thread/rollback { numTurns }` with
/// `thread/revert { beforeTurnId }`, which drops that turn and every later
/// one. `None` when Raku knows no native turn to cut at.
fn revert_before_turn(
    turn_ids: &[String],
    compaction_turn_ids: &HashSet<String>,
    visible_turns: usize,
) -> Option<(usize, String)> {
    let turns = rollback_native_turn_count(turn_ids, compaction_turn_ids, visible_turns);
    let before_turn_id = turn_ids.get(turn_ids.len().checked_sub(turns)?)?;
    (turns > 0).then(|| (turns, before_turn_id.clone()))
}

const CODEX_CITATION_START: char = '\u{e200}';
const CODEX_CITATION_END: char = '\u{e201}';
const CODEX_CITATION_SEPARATOR: char = '\u{e202}';

#[derive(Default)]
struct CodexStreamState {
    compaction: CompactionTracker,
    /// The open retry streak from `error` notifications with `willRetry`,
    /// settled by the next item or the turn's end.
    retry: super::activity::RetryNotice,
    maintenance_turn: bool,
    citations: HashMap<String, String>,
    citation_numbers: HashMap<String, usize>,
    citation_buffer: String,
    next_citation_number: usize,
    /// Item id and part index of the reasoning chunk currently streaming.
    reasoning_part: Option<(String, u64)>,
    /// Agent messages whose text streamed this turn. A message that settles
    /// without any deltas (Codex synthesizes async questions that way) is
    /// otherwise invisible, so its completed text is emitted instead.
    streamed_messages: HashSet<String>,
    /// A delta arrived without an item id, so `streamed_messages` cannot
    /// tell which message it belonged to; never backfill this turn.
    untracked_message_delta: bool,
    /// The agent message that wrote the transcript's latest text, cleared
    /// once any other item or reasoning lands after it. Codex can settle a
    /// commentary message and the final answer back to back; the app keeps
    /// appending to one assistant message until the stream changes phase,
    /// so the second needs its own paragraph break.
    open_text_message: Option<String>,
    /// Snapshot of currently running items keyed by item ID so delta/progress
    /// notifications preserve the item's title, tool metadata, and arguments.
    active_items: HashMap<String, Value>,
}

impl CodexStreamState {
    fn begin_turn(&mut self) {
        self.citations.clear();
        self.citation_numbers.clear();
        self.citation_buffer.clear();
        self.next_citation_number = 1;
        self.reasoning_part = None;
        self.streamed_messages.clear();
        self.untracked_message_delta = false;
        self.open_text_message = None;
        self.active_items.clear();
    }

    /// Text for agent message `id` is about to reach the transcript. When it
    /// directly follows a different message's text, separate the two with a
    /// paragraph break so their sentences do not run together.
    fn begin_message_text(&mut self, id: &str, events: &impl DriverEventSink) {
        if self.open_text_message.as_deref() == Some(id) {
            return;
        }
        if self.open_text_message.is_some() {
            let _ = events.send(DriverEvent::TextDelta("\n\n".to_owned()));
        }
        self.open_text_message = Some(id.to_owned());
    }

    /// Text of a completed agent message that never streamed, so the
    /// transcript still shows it.
    fn unstreamed_message_text(&mut self, item: &Value) -> Option<String> {
        if self.untracked_message_delta {
            return None;
        }
        let id = item.get("id").and_then(Value::as_str)?;
        if self.streamed_messages.contains(id) {
            return None;
        }
        let text = item.get("text").and_then(Value::as_str)?;
        if text.trim().is_empty() {
            return None;
        }
        let text = self.rewrite_citation_delta(text);
        // The item is complete; an unterminated marker is not going to close.
        self.citation_buffer.clear();
        (!text.is_empty()).then_some(text)
    }

    fn capture_citations(&mut self, item: &Value) {
        if item.get("type").and_then(Value::as_str) != Some("webSearch") {
            return;
        }
        let Some(results) = item.get("results").and_then(Value::as_array) else {
            return;
        };
        for result in results {
            let reference = result
                .get("ref_id")
                .or_else(|| result.get("refId"))
                .and_then(Value::as_str)
                .filter(|reference| !reference.is_empty());
            let url = result
                .get("url")
                .and_then(Value::as_str)
                .filter(|url| !url.is_empty());
            if let (Some(reference), Some(url)) = (reference, url) {
                self.citations.insert(reference.into(), url.into());
            }
        }
    }

    fn rewrite_citation_delta(&mut self, delta: &str) -> String {
        self.citation_buffer.push_str(delta);
        let mut input = std::mem::take(&mut self.citation_buffer);
        let mut output = String::with_capacity(input.len());

        loop {
            let Some(start) = input.find(CODEX_CITATION_START) else {
                output.push_str(&input);
                break;
            };
            output.push_str(&input[..start]);
            let marker_start = start + CODEX_CITATION_START.len_utf8();
            let Some(end_offset) = input[marker_start..].find(CODEX_CITATION_END) else {
                self.citation_buffer.push_str(&input[start..]);
                break;
            };
            let marker_end = marker_start + end_offset;
            let marker = &input[marker_start..marker_end];
            let citation = self.render_citation(marker);
            if !citation.is_empty() {
                if output
                    .chars()
                    .last()
                    .is_some_and(|character| !character.is_whitespace())
                {
                    output.push(' ');
                }
                output.push_str(&citation);
            }
            input.drain(..marker_end + CODEX_CITATION_END.len_utf8());
        }

        output
    }

    fn render_citation(&mut self, marker: &str) -> String {
        let mut parts = marker.split(CODEX_CITATION_SEPARATOR);
        if parts.next() != Some("cite") {
            return String::new();
        }

        let mut links = Vec::new();
        for reference in parts.filter(|part| !part.is_empty()) {
            let Some(url) = self.citations.get(reference).cloned() else {
                continue;
            };
            let number = *self
                .citation_numbers
                .entry(reference.into())
                .or_insert_with(|| {
                    let number = self.next_citation_number;
                    self.next_citation_number += 1;
                    number
                });
            links.push(format!("[{number}]({})", markdown_link_destination(&url)));
        }
        links.join(" ")
    }
}

fn markdown_link_destination(url: &str) -> String {
    url.replace('\\', "\\\\")
        .replace('(', "\\(")
        .replace(')', "\\)")
}

fn json_id(value: Option<&Value>) -> Option<String> {
    match value? {
        Value::String(value) => Some(value.clone()),
        Value::Number(value) => Some(value.to_string()),
        _ => None,
    }
}

fn codex_background_terminal(item: &Value) -> Option<BackgroundWorkItem> {
    let item_id = json_id(item.get("itemId").or_else(|| item.get("id")))?;
    let process_id = json_id(item.get("processId"))?;
    let command = item
        .get("command")
        .and_then(Value::as_str)
        .map(str::to_owned)
        .unwrap_or_else(|| tr!("background.process"));
    let mut work = BackgroundWorkItem::new(
        BackgroundWorkKind::Process,
        item_id,
        command.clone(),
        BackgroundWorkStatus::Running,
    );
    work.command = Some(command);
    work.cwd = item.get("cwd").and_then(Value::as_str).map(str::to_owned);
    let mut telemetry = Vec::new();
    if let Some(pid) = item.get("osPid").and_then(Value::as_u64) {
        telemetry.push(format!("PID {pid}"));
    }
    if let Some(cpu) = item.get("cpuPercent").and_then(Value::as_f64) {
        telemetry.push(format!("CPU {cpu:.1}%"));
    }
    if let Some(rss_kb) = item.get("rssKb").and_then(Value::as_u64) {
        telemetry.push(format!("{:.1} MB", (rss_kb as f64 / 1024.0).max(0.1)));
    }
    if !telemetry.is_empty() {
        work.detail = Some(telemetry.join("  ·  "));
    }
    work.background = true;
    work.can_stop = true;
    work.control_id = Some(process_id);
    work.updated_at_ms = unix_time_millis();
    Some(work)
}

fn codex_command_work(item: &Value, complete: bool) -> Option<BackgroundWorkItem> {
    if item.get("type").and_then(Value::as_str) != Some("commandExecution") {
        return None;
    }
    let item_id = item.get("id").and_then(Value::as_str)?.to_owned();
    let command = item
        .get("command")
        .and_then(Value::as_str)
        .map(str::to_owned)
        .unwrap_or_else(|| tr!("background.command"));
    let exit_code = item
        .get("exitCode")
        .and_then(Value::as_i64)
        .and_then(|code| i32::try_from(code).ok());
    let status = if !complete {
        BackgroundWorkStatus::Running
    } else if codex_item_failed(item) || exit_code.is_some_and(|code| code != 0) {
        BackgroundWorkStatus::Failed
    } else {
        BackgroundWorkStatus::Completed
    };
    let mut work = BackgroundWorkItem::new(
        BackgroundWorkKind::Process,
        item_id.clone(),
        command.clone(),
        status,
    );
    work.command = Some(command);
    work.cwd = item.get("cwd").and_then(Value::as_str).map(str::to_owned);
    work.output = item
        .get("aggregatedOutput")
        .and_then(Value::as_str)
        .filter(|output| !output.is_empty())
        .map(str::to_owned);
    work.duration_ms = item
        .get("durationMs")
        .or_else(|| item.get("duration_ms"))
        .and_then(Value::as_u64);
    work.exit_code = exit_code;
    work.control_id = json_id(item.get("processId"));
    work.origin_activity_id = Some(item_id);
    work.updated_at_ms = unix_time_millis();
    Some(work)
}

fn codex_agent_status(status: &str) -> BackgroundWorkStatus {
    match status {
        "pendingInit" => BackgroundWorkStatus::Starting,
        "running" => BackgroundWorkStatus::Running,
        "completed" | "shutdown" => BackgroundWorkStatus::Completed,
        "interrupted" => BackgroundWorkStatus::Stopped,
        "errored" | "notFound" => BackgroundWorkStatus::Failed,
        _ => BackgroundWorkStatus::Running,
    }
}

fn codex_subagent_work(item: &Value) -> Vec<BackgroundWorkItem> {
    if item.get("type").and_then(Value::as_str) != Some("collabAgentToolCall") {
        return Vec::new();
    }
    let origin = item.get("id").and_then(Value::as_str).map(str::to_owned);
    let prompt = item
        .get("prompt")
        .and_then(Value::as_str)
        .and_then(|prompt| prompt.lines().find(|line| !line.trim().is_empty()))
        .map(str::trim)
        .filter(|prompt| !prompt.is_empty())
        .map(|prompt| {
            let mut title = prompt.chars().take(96).collect::<String>();
            if prompt.chars().count() > 96 {
                title.push('…');
            }
            title
        })
        .unwrap_or_else(|| tr!("background.subagent"));
    let model = item.get("model").and_then(Value::as_str).map(str::to_owned);
    let parent_id = item
        .get("senderThreadId")
        .and_then(Value::as_str)
        .map(str::to_owned);
    let role = item
        .get("agentType")
        .or_else(|| item.get("role"))
        .or_else(|| item.get("tool"))
        .and_then(Value::as_str)
        .map(split_camel_case);
    item.get("agentsStates")
        .and_then(Value::as_object)
        .into_iter()
        .flatten()
        .map(|(thread_id, state)| {
            let status = codex_agent_status(
                state
                    .get("status")
                    .and_then(Value::as_str)
                    .unwrap_or("running"),
            );
            let mut work = BackgroundWorkItem::new(
                BackgroundWorkKind::Subagent,
                thread_id,
                prompt.clone(),
                status,
            );
            work.detail = state
                .get("message")
                .and_then(Value::as_str)
                .filter(|message| !message.is_empty())
                .map(str::to_owned);
            work.background = true;
            work.origin_activity_id = origin.clone();
            work.role = role.clone();
            work.model = model.clone();
            work.parent_id = parent_id.clone();
            work.updated_at_ms = unix_time_millis();
            work
        })
        .collect()
}

#[allow(clippy::too_many_arguments)]
#[allow(clippy::too_many_arguments)]
fn handle_codex_message(
    value: Value,
    thread_id: &Mutex<Option<String>>,
    turn_id: &Mutex<Option<String>>,
    turn_ids: &Mutex<Vec<String>>,
    pending_rollbacks: &Mutex<HashMap<u64, (usize, Sender<Result<(), String>>)>>,
    pending_steers: &Mutex<HashMap<u64, String>>,
    background_rpcs: &Mutex<BackgroundRpcState>,
    goal_rpcs: &Mutex<GoalRpcState>,
    commands: &Sender<CommandMessage>,
    events: &impl DriverEventSink,
    stream_state: &mut CodexStreamState,
) {
    // JSON-RPC IDs are scoped to each peer, so an app-server request may use
    // the same numeric ID as one of Raku's earlier requests. Only messages
    // without a method are responses to Raku-originated requests.
    let is_response = value.get("method").is_none();
    let pending_goal = is_response
        .then(|| value.get("id").and_then(Value::as_u64))
        .flatten()
        .and_then(|id| goal_rpcs.lock().pending.remove(&id));
    if let Some(pending) = pending_goal {
        handle_goal_response(pending, &value, goal_rpcs, commands, events);
        return;
    }
    let pending_background = is_response
        .then(|| value.get("id").and_then(Value::as_u64))
        .flatten()
        .and_then(|id| background_rpcs.lock().take(id));
    if let Some(pending) = pending_background {
        match pending {
            PendingBackgroundRpc::ContextTools(mut request) => {
                if request.generation != background_rpcs.lock().context_generation {
                    return;
                }
                let error = value.pointer("/error/message").and_then(Value::as_str);
                let result = value.get("result");
                let valid = result
                    .and_then(|result| result.get("data"))
                    .is_some_and(Value::is_array);
                let mut error = error
                    .map(str::to_owned)
                    .or_else(|| (!valid).then(|| tr!("context_inspector.tools_fetch_failed")));
                if let Some(result) = result.filter(|_| valid) {
                    request
                        .servers
                        .extend(super::context_inspection::codex_tool_servers(result));
                    if let Some(cursor) = result.get("nextCursor").and_then(Value::as_str) {
                        if request.cursors.len() < 32 && request.cursors.insert(cursor.to_owned()) {
                            let _ = commands.send(CommandMessage::ContextToolsPage {
                                request,
                                cursor: cursor.to_owned(),
                            });
                            return;
                        }
                        error = Some(tr!("context_inspector.tools_incomplete"));
                    }
                }
                request
                    .servers
                    .sort_by(|left, right| left.name.cmp(&right.name));
                request.breakdown.tools = Some(ContextToolCatalog {
                    builtin: None,
                    mcp: (valid || !request.servers.is_empty()).then_some(request.servers),
                    error,
                });
                let _ = events.send(DriverEvent::ContextBreakdownUpdated(request.breakdown));
            }
            PendingBackgroundRpc::Compact(mut item) => {
                if let Some(error) = value.pointer("/error/message").and_then(Value::as_str) {
                    {
                        let mut background = background_rpcs.lock();
                        if background
                            .manual_compaction
                            .as_ref()
                            .is_some_and(|pending| pending.id == item.id)
                        {
                            background.manual_compaction = None;
                        }
                    }
                    item.error = Some(error.to_owned());
                    item.finish(CompactionStatus::Failed, unix_time_millis());
                    if stream_state
                        .compaction
                        .current
                        .as_ref()
                        .is_some_and(|current| current.id == item.id)
                    {
                        stream_state.compaction.current = Some(item.clone());
                    }
                    let _ = events.send(DriverEvent::CompactionUpdated(item));
                } else if stream_state
                    .compaction
                    .current
                    .as_ref()
                    .is_none_or(|current| current.id != item.id)
                {
                    stream_state.compaction.seed(item.clone());
                    let _ = events.send(DriverEvent::CompactionUpdated(item));
                }
            }
            PendingBackgroundRpc::List => {
                if let Some(error) = value.pointer("/error/message").and_then(Value::as_str) {
                    if error.to_ascii_lowercase().contains("method not found")
                        || error.to_ascii_lowercase().contains("unsupported")
                    {
                        background_rpcs.lock().unsupported = true;
                    }
                } else {
                    let items = value
                        .pointer("/result/data")
                        .or_else(|| value.pointer("/result/items"))
                        .or_else(|| value.get("result"))
                        .and_then(Value::as_array)
                        .into_iter()
                        .flatten()
                        .filter_map(codex_background_terminal)
                        .collect();
                    let _ = events.send(DriverEvent::BackgroundWork(
                        BackgroundWorkEvent::ReconcileProcesses { items },
                    ));
                }
            }
            PendingBackgroundRpc::Stop(key) => {
                if let Some(error) = value.pointer("/error/message").and_then(Value::as_str) {
                    let _ = events.send(DriverEvent::BackgroundWork(
                        BackgroundWorkEvent::StopFailed {
                            key,
                            message: error.to_owned(),
                        },
                    ));
                } else if value.pointer("/result/terminated").and_then(Value::as_bool)
                    == Some(false)
                {
                    let _ = events.send(DriverEvent::BackgroundWork(
                        BackgroundWorkEvent::StopFailed {
                            key,
                            message: tr!("background.stop_not_running"),
                        },
                    ));
                } else {
                    let mut item = BackgroundWorkItem::new(
                        key.kind,
                        key.provider_id.clone(),
                        "",
                        BackgroundWorkStatus::Stopped,
                    );
                    item.key = key;
                    item.background = true;
                    item.updated_at_ms = unix_time_millis();
                    let _ = events.send(DriverEvent::BackgroundWork(BackgroundWorkEvent::Upsert(
                        item,
                    )));
                }
            }
            PendingBackgroundRpc::TurnsPage => {
                if value.pointer("/error").is_some_and(|e| !e.is_null()) {
                    return;
                }
                if let Some(turns) = value.pointer("/result/data").and_then(Value::as_array) {
                    ingest_codex_turns_page(turns, turn_ids, background_rpcs);
                }
                if let Some(cursor) = value
                    .pointer("/result/nextCursor")
                    .and_then(Value::as_str)
                    .filter(|cursor| !cursor.is_empty())
                {
                    let _ = commands.send(CommandMessage::FetchTurnsPage {
                        cursor: cursor.to_owned(),
                    });
                }
            }
            PendingBackgroundRpc::InitialTurnsList => {
                if value.pointer("/error").is_some_and(|e| !e.is_null()) {
                    let _ = commands.send(CommandMessage::ReadThreadTurns);
                    return;
                }
                if let Some(turns) = value.pointer("/result/data").and_then(Value::as_array) {
                    ingest_codex_turns_page(turns, turn_ids, background_rpcs);
                }
                if let Some(cursor) = value
                    .pointer("/result/nextCursor")
                    .and_then(Value::as_str)
                    .filter(|cursor| !cursor.is_empty())
                {
                    let _ = commands.send(CommandMessage::FetchTurnsPage {
                        cursor: cursor.to_owned(),
                    });
                }
            }
            PendingBackgroundRpc::ReadThreadTurns => {
                if value.pointer("/error").is_some_and(|e| !e.is_null()) {
                    return;
                }
                if let Some(turns) = value
                    .pointer("/result/thread/turns")
                    .and_then(Value::as_array)
                {
                    ingest_codex_chronological_turns(turns, turn_ids, background_rpcs);
                }
            }
            PendingBackgroundRpc::SkillsList => {
                if value.pointer("/error").is_some_and(|e| !e.is_null()) {
                    return;
                }
                if value.pointer("/result/data").is_some() {
                    let cwd = background_rpcs.lock().cwd.clone();
                    let commands_list =
                        crate::slash_command_catalog::codex_reported_skills(&value, &cwd);
                    let _ = events.send(DriverEvent::AvailableCommands(commands_list));
                }
            }
            PendingBackgroundRpc::Quiet => {}
            PendingBackgroundRpc::PromptSample { id, sample } => {
                {
                    let mut bg = background_rpcs.lock();
                    if bg
                        .in_flight_prompt_sample
                        .is_some_and(|(rpc_id, _)| rpc_id == id)
                    {
                        bg.in_flight_prompt_sample = None;
                    }
                }
                if sample.cancelled {
                    return;
                }
                if value.pointer("/error").is_some_and(|e| !e.is_null()) {
                    return;
                }
                let Some(result) = value.get("result") else {
                    return;
                };
                if result.get("sourceTurnId").and_then(Value::as_str)
                    != Some(sample.expected_turn_id.as_str())
                {
                    return;
                }
                #[cfg(debug_assertions)]
                if let (Some(cached), Some(input)) = (
                    result.get("cachedInputTokens").and_then(Value::as_u64),
                    result.get("inputTokens").and_then(Value::as_u64),
                ) && input > 0
                {
                    let ratio = cached as f64 / input as f64;
                    eprintln!(
                        "codex prompt sample cache ratio: {cached}/{input} ({:.1}%)",
                        ratio * 100.0
                    );
                }
                let Some(raw_text) = result.get("text").and_then(Value::as_str) else {
                    return;
                };
                let still_current = background_rpcs
                    .lock()
                    .latest_completion
                    .as_ref()
                    .is_some_and(|(token, _)| *token == sample.completion_token);
                if !still_current {
                    return;
                }
                if let Some(text) = crate::composer_prediction::sanitize(
                    raw_text,
                    sample.previous_user_prompt.as_deref(),
                ) {
                    let _ = events.send(DriverEvent::PromptSuggestionUpdated {
                        completion_token: sample.completion_token,
                        text: Some(text),
                    });
                }
            }
        }
        return;
    }
    let open_id = background_rpcs.lock().open_thread_rpc_id.unwrap_or(1);
    let pending_audio = if is_response
        && let Some(id) = value.get("id").and_then(Value::as_u64)
        && id != open_id
    {
        background_rpcs
            .lock()
            .pending_audio_turns
            .remove(&id)
            .map(|req| (id, req))
    } else {
        None
    };
    if let Some((id, pending_audio)) = pending_audio {
        if value.pointer("/error").is_some_and(|e| !e.is_null()) {
            let (should_retry, disable_permanently) = is_codex_audio_input_error(&value);
            if should_retry {
                if disable_permanently {
                    background_rpcs.lock().audio_unsupported = true;
                }
                if matches!(pending_audio, PendingAudioRequest::TurnSteer { .. }) {
                    pending_steers.lock().remove(&id);
                }
                let _ = commands.send(CommandMessage::RetryWithoutAudio(pending_audio));
                return;
            }
        }
        match pending_audio {
            PendingAudioRequest::TurnStart(_) => {
                if let Some(error) = value.pointer("/error/message").and_then(Value::as_str) {
                    let _ = events.send(DriverEvent::Error(error.to_owned()));
                }
                return;
            }
            PendingAudioRequest::TurnSteer { .. } => {}
        }
    }
    if is_response
        && let Some(id) = value.get("id").and_then(Value::as_u64)
        && id != open_id
        && let Some(message) = pending_steers.lock().remove(&id)
    {
        if let Some(error) = value.pointer("/error/message").and_then(Value::as_str) {
            let _ = events.send(DriverEvent::SteerRejected {
                message,
                reason: error.to_owned(),
            });
        } else {
            let _ = events.send(DriverEvent::SteerAccepted { message });
        }
        return;
    }

    if is_response
        && let Some(id) = value.get("id").and_then(Value::as_u64)
        && id != open_id
        && let Some((turns, response)) = pending_rollbacks.lock().remove(&id)
    {
        let result = value
            .pointer("/error/message")
            .and_then(Value::as_str)
            .map_or_else(|| Ok(()), |error| Err(error.to_owned()));
        if result.is_ok() {
            let mut turn_ids = turn_ids.lock();
            let retained = turn_ids.len().saturating_sub(turns);
            turn_ids.truncate(retained);
            background_rpcs
                .lock()
                .compaction_turn_ids
                .retain(|id| turn_ids.contains(id));
        }
        let _ = response.send(result);
        return;
    }

    if is_response && value.get("id").and_then(Value::as_u64) == Some(open_id) {
        if let Some(id) = value.pointer("/result/thread/id").and_then(Value::as_str) {
            let has_initial_page = value
                .pointer("/result/initialTurnsPage/data")
                .and_then(Value::as_array)
                .is_some();
            if let Some(page_turns) = value
                .pointer("/result/initialTurnsPage/data")
                .and_then(Value::as_array)
            {
                let mut chrono_turns = page_turns.iter().collect::<Vec<_>>();
                chrono_turns.reverse();
                background_rpcs.lock().compaction_turn_ids = chrono_turns
                    .iter()
                    .copied()
                    .filter(|turn| crate::codex_session::is_compaction_turn(turn))
                    .filter_map(|turn| turn.get("id").and_then(Value::as_str).map(str::to_owned))
                    .collect();
                *turn_ids.lock() = chrono_turns
                    .iter()
                    .filter_map(|turn| turn.get("id").and_then(Value::as_str).map(str::to_owned))
                    .collect();
                if let Some(cursor) = value
                    .pointer("/result/initialTurnsPage/nextCursor")
                    .and_then(Value::as_str)
                    .filter(|cursor| !cursor.is_empty())
                {
                    background_rpcs.lock().turns_pages_fetched = 0;
                    let _ = commands.send(CommandMessage::FetchTurnsPage {
                        cursor: cursor.to_owned(),
                    });
                }
            } else {
                background_rpcs.lock().compaction_turn_ids = value
                    .pointer("/result/thread/turns")
                    .and_then(Value::as_array)
                    .into_iter()
                    .flatten()
                    .filter(|turn| crate::codex_session::is_compaction_turn(turn))
                    .filter_map(|turn| turn.get("id").and_then(Value::as_str).map(str::to_owned))
                    .collect();
                *turn_ids.lock() = value
                    .pointer("/result/thread/turns")
                    .and_then(Value::as_array)
                    .into_iter()
                    .flatten()
                    .filter_map(|turn| turn.get("id").and_then(Value::as_str).map(str::to_owned))
                    .collect();
            }
            let is_resumed_thread = {
                let mut bg = background_rpcs.lock();
                bg.legacy_resume_params = None;
                bg.thread_model = value
                    .pointer("/result/model")
                    .or_else(|| value.pointer("/result/collaborationMode/settings/model"))
                    .and_then(Value::as_str)
                    .map(str::to_owned);
                bg.instruction_sources = value
                    .pointer("/result/instructionSources")
                    .and_then(Value::as_array)
                    .into_iter()
                    .flatten()
                    .filter_map(Value::as_str)
                    .map(str::to_owned)
                    .collect();
                bg.is_resumed_thread
            };
            let should_fetch_initial_turns =
                !has_initial_page && is_resumed_thread && turn_ids.lock().is_empty();
            *thread_id.lock() = Some(id.to_owned());
            if should_fetch_initial_turns {
                let _ = commands.send(CommandMessage::FetchInitialTurns);
            }
            if let Some(title) = value
                .pointer("/result/thread/name")
                .and_then(Value::as_str)
                .filter(|title| !title.trim().is_empty())
            {
                let _ = events.send(DriverEvent::AutoTitleUpdated(Some(title.to_owned())));
            }
            let _ = events.send(DriverEvent::Connected {
                provider_cursor: Some(ProviderResumeCursor::Codex {
                    thread_id: id.to_owned(),
                }),
            });
            // A resumed thread may carry a goal set in an earlier run; probe
            // once so the client shows it without waiting for a notification.
            let _ = commands.send(CommandMessage::Goal(GoalOperation::Refresh));
        } else if let Some(error) = value.pointer("/error/message").and_then(Value::as_str) {
            let fallback = background_rpcs.lock().legacy_resume_params.take();
            if let Some(fallback_params) = fallback {
                let _ = commands.send(CommandMessage::RetryLegacyResume(fallback_params));
            } else {
                let _ = events.send(DriverEvent::Error(error.to_owned()));
            }
        }
        return;
    }

    let Some(method) = value.get("method").and_then(Value::as_str) else {
        if let Some(error) = value.pointer("/error/message").and_then(Value::as_str) {
            let _ = events.send(DriverEvent::Error(error.to_owned()));
        }
        return;
    };
    let params = value.get("params").cloned().unwrap_or(Value::Null);

    if let Some(msg_thread_id) = params.get("threadId").and_then(Value::as_str)
        && let Some(active_thread_id) = thread_id.lock().as_deref()
        && msg_thread_id != active_thread_id
    {
        if let Some(raw_id) = value.get("id").filter(|id| !id.is_null()) {
            let _ = commands.send(CommandMessage::Raw(foreign_thread_request_rejection(
                method,
                raw_id.clone(),
            )));
        }
        return;
    }

    if method.starts_with("item/")
        && let Some(item) = stream_state.retry.settle(false)
    {
        let _ = events.send(DriverEvent::RichActivity(item));
    }

    match method {
        "turn/started" => {
            stream_state.begin_turn();
            stream_state.maintenance_turn = background_rpcs.lock().manual_compaction.is_some();
            {
                let mut bg = background_rpcs.lock();
                bg.latest_completion = None;
                let _ = cancel_prompt_sample_in_state(&mut bg);
            }
            if let Some(id) = params.pointer("/turn/id").and_then(Value::as_str) {
                *turn_id.lock() = Some(id.to_owned());
                let mut turn_ids = turn_ids.lock();
                if turn_ids.last().is_none_or(|last| last != id) {
                    turn_ids.push(id.to_owned());
                }
                if stream_state.maintenance_turn {
                    background_rpcs
                        .lock()
                        .compaction_turn_ids
                        .insert(id.to_owned());
                }
            }
            if !stream_state.maintenance_turn {
                let _ = events.send(DriverEvent::TurnStarted);
            }
        }
        // A proposed plan streams like an agent message: it is the answer of
        // a plan-mode turn, so it lands in the transcript as text.
        "item/agentMessage/delta" | "item/plan/delta" => {
            if stream_state.maintenance_turn {
                return;
            }
            let item_id = params.get("itemId").and_then(Value::as_str);
            match item_id {
                Some(id) => {
                    if !stream_state.streamed_messages.contains(id) {
                        stream_state.streamed_messages.insert(id.to_owned());
                    }
                }
                None => stream_state.untracked_message_delta = true,
            }
            if let Some(delta) = params.get("delta").and_then(Value::as_str) {
                let delta = stream_state.rewrite_citation_delta(delta);
                if !delta.is_empty() {
                    if let Some(id) = item_id {
                        stream_state.begin_message_text(id, events);
                    }
                    let _ = events.send(DriverEvent::TextDelta(delta));
                }
            }
        }
        "item/reasoning/summaryTextDelta" | "item/reasoning/textDelta" => {
            if stream_state.maintenance_turn {
                return;
            }
            stream_state.open_text_message = None;
            if let Some(delta) = params
                .get("delta")
                .and_then(Value::as_str)
                .filter(|delta| !delta.is_empty())
            {
                // Codex splits reasoning into parts and numbers them, but the deltas
                // carry no separator of their own. Concatenating them runs the parts
                // together, which also glues the bold headers into `****`.
                let part = params
                    .get("summaryIndex")
                    .or_else(|| params.get("contentIndex"))
                    .and_then(Value::as_u64)
                    .map(|index| {
                        (
                            params
                                .get("itemId")
                                .and_then(Value::as_str)
                                .unwrap_or_default()
                                .to_owned(),
                            index,
                        )
                    });
                if let Some(part) = part {
                    let previous = stream_state.reasoning_part.replace(part.clone());
                    if previous.is_some_and(|previous| previous.0 == part.0 && previous.1 != part.1)
                    {
                        let _ = events.send(DriverEvent::ReasoningBlockDelta {
                            id: part.0,
                            delta: "\n\n".to_owned(),
                        });
                    }
                }
                if let Some(id) = params.get("itemId").and_then(Value::as_str) {
                    let _ = events.send(DriverEvent::ReasoningBlockDelta {
                        id: id.to_owned(),
                        delta: delta.to_owned(),
                    });
                } else {
                    let _ = events.send(DriverEvent::ReasoningDelta(delta.to_owned()));
                }
            }
        }
        "item/commandExecution/outputDelta" => {
            if let (Some(item_id), Some(delta)) = (
                params.get("itemId").and_then(Value::as_str),
                params.get("delta").and_then(Value::as_str),
            ) && !delta.is_empty()
            {
                let _ = events.send(DriverEvent::BackgroundWork(
                    BackgroundWorkEvent::OutputDelta {
                        key: BackgroundWorkKey::new(BackgroundWorkKind::Process, item_id),
                        delta: delta.to_owned(),
                    },
                ));
            }
        }
        "item/fileChange/patchUpdated" => {
            if stream_state.maintenance_turn {
                return;
            }
            if let Some(item_id) = params.get("itemId").and_then(Value::as_str) {
                let mut item = stream_state
                    .active_items
                    .get(item_id)
                    .cloned()
                    .unwrap_or_else(|| json!({"type": "fileChange", "id": item_id}));
                item["changes"] = params.get("changes").cloned().unwrap_or(Value::Null);
                stream_state
                    .active_items
                    .insert(item_id.to_owned(), item.clone());
                emit_codex_item_activity(&item, false, events);
            }
        }
        "item/mcpToolCall/progress" => {
            if stream_state.maintenance_turn {
                return;
            }
            if let (Some(item_id), Some(message)) = (
                params.get("itemId").and_then(Value::as_str),
                params
                    .get("message")
                    .and_then(Value::as_str)
                    .filter(|m| !m.trim().is_empty()),
            ) {
                let activity = if let Some(started) = stream_state.active_items.get(item_id) {
                    ActivityItem::new(
                        Some(item_id.to_owned()),
                        ActivityKind::Tool,
                        codex_item_title(started),
                        Some(message.to_owned()),
                        false,
                    )
                    .with_tool_name(started.get("tool").and_then(Value::as_str))
                    .with_mcp_server(started.get("server").and_then(Value::as_str))
                    .with_arguments(codex_item_arguments(started))
                    .with_activity_source(Some(started))
                    .with_output(Some(message.to_owned()))
                } else {
                    ActivityItem::new(
                        Some(item_id.to_owned()),
                        ActivityKind::Tool,
                        tr!("activity.mcp_tool_progress"),
                        Some(message.to_owned()),
                        false,
                    )
                    .with_output(Some(message.to_owned()))
                };
                let _ = events.send(DriverEvent::RichActivity(activity));
            }
        }
        "item/started" | "item/completed" => {
            if let Some(item) = params.get("item") {
                if item.get("type").and_then(Value::as_str) == Some("plan") {
                    if stream_state.maintenance_turn || method != "item/completed" {
                        return;
                    }
                    // The completed item is authoritative; it only fills in
                    // when no deltas streamed.
                    if let Some(text) = stream_state.unstreamed_message_text(item) {
                        if let Some(id) = item.get("id").and_then(Value::as_str) {
                            stream_state.begin_message_text(id, events);
                        }
                        let _ = events.send(DriverEvent::TextDelta(text));
                    }
                    let _ = events.send(DriverEvent::PlanProposed { request_id: None });
                    return;
                }
                if item.get("type").and_then(Value::as_str) != Some("agentMessage") {
                    // Activity between two messages already splits them.
                    stream_state.open_text_message = None;
                }
                if item.get("type").and_then(Value::as_str) == Some("contextCompaction") {
                    if method == "item/started" {
                        if let Some(pending) = background_rpcs.lock().manual_compaction.clone()
                            && stream_state
                                .compaction
                                .current
                                .as_ref()
                                .is_none_or(|current| current.id != pending.id)
                        {
                            stream_state.compaction.seed(pending.clone());
                            let _ = events.send(DriverEvent::CompactionUpdated(pending));
                        }
                        stream_state.compaction.start(
                            item.get("id").and_then(Value::as_str),
                            None,
                            events,
                        );
                    } else {
                        if stream_state.compaction.current.is_none() {
                            let mut current = ContextCompaction::new(
                                item.get("id").and_then(Value::as_str).unwrap_or("imported"),
                                None,
                                0,
                            );
                            current.started_at_ms = 0;
                            stream_state.compaction.seed(current);
                        }
                        stream_state.compaction.finish(
                            CompactionStatus::Completed,
                            None,
                            None,
                            events,
                        );
                    }
                    return;
                }
                if stream_state.maintenance_turn {
                    return;
                }
                if item.get("type").and_then(Value::as_str) == Some("imageGeneration") {
                    let _ = events.send(DriverEvent::RichActivity(
                        crate::image_generation::codex_activity(item, method == "item/completed"),
                    ));
                    return;
                }
                stream_state.capture_citations(item);
                let complete = method == "item/completed";
                if let Some(item_id) = item.get("id").and_then(Value::as_str) {
                    if complete {
                        stream_state.active_items.remove(item_id);
                    } else {
                        stream_state
                            .active_items
                            .insert(item_id.to_owned(), item.clone());
                    }
                }
                if complete && item.get("type").and_then(Value::as_str) == Some("agentMessage") {
                    if let Some(text) = stream_state.unstreamed_message_text(item) {
                        if let Some(id) = item.get("id").and_then(Value::as_str) {
                            stream_state.begin_message_text(id, events);
                        }
                        let _ = events.send(DriverEvent::TextDelta(text));
                    }
                    if let Some(event) = codex_async_user_input(item) {
                        let _ = events.send(event);
                    }
                    return;
                }
                if item.get("type").and_then(Value::as_str) == Some("reasoning")
                    && let Some(id) = item.get("id").and_then(Value::as_str)
                {
                    let event = if complete {
                        let text = |key| {
                            item.get(key)
                                .and_then(Value::as_array)
                                .map(|parts| {
                                    parts
                                        .iter()
                                        .filter_map(|part| {
                                            part.as_str().or_else(|| {
                                                part.get("text").and_then(Value::as_str)
                                            })
                                        })
                                        .collect::<Vec<_>>()
                                        .join("\n\n")
                                })
                                .filter(|text| !text.is_empty())
                        };
                        DriverEvent::ReasoningCompleted {
                            id: id.to_owned(),
                            timestamp_ms: unix_time_millis(),
                            content: text("summary").or_else(|| text("content")),
                        }
                    } else {
                        DriverEvent::ReasoningStarted {
                            id: id.to_owned(),
                            timestamp_ms: unix_time_millis(),
                        }
                    };
                    let _ = events.send(event);
                }
                if let Some(work) = codex_command_work(item, complete) {
                    let _ = events.send(DriverEvent::BackgroundWork(BackgroundWorkEvent::Upsert(
                        work,
                    )));
                }
                for work in codex_subagent_work(item) {
                    let _ = events.send(DriverEvent::BackgroundWork(BackgroundWorkEvent::Upsert(
                        work,
                    )));
                }
                emit_codex_item_activity(item, complete, events);
            }
        }
        "turn/completed" => {
            stream_state.citation_buffer.clear();
            let completed_turn_id = params
                .pointer("/turn/id")
                .and_then(Value::as_str)
                .filter(|id| !id.is_empty())
                .map(str::to_owned)
                .or_else(|| turn_id.lock().clone());
            *turn_id.lock() = None;
            let explicit_status = params.pointer("/turn/status").and_then(Value::as_str);
            let status = explicit_status.unwrap_or("completed");
            if let Some(item) = stream_state.retry.settle(status == "failed") {
                let _ = events.send(DriverEvent::RichActivity(item));
            }
            let error = format_codex_turn_error(params.pointer("/turn/error"));
            if stream_state
                .compaction
                .current
                .as_ref()
                .is_some_and(|item| item.status == CompactionStatus::Running)
            {
                stream_state.compaction.finish(
                    if status == "completed" {
                        CompactionStatus::Completed
                    } else if status == "interrupted" {
                        CompactionStatus::Interrupted
                    } else {
                        CompactionStatus::Failed
                    },
                    None,
                    error.clone(),
                    events,
                );
            }
            if stream_state.maintenance_turn {
                stream_state.maintenance_turn = false;
                background_rpcs.lock().manual_compaction = None;
                return;
            }
            let completion_token = if explicit_status == Some("completed") {
                if let Some(native_turn_id) = completed_turn_id {
                    let mut bg = background_rpcs.lock();
                    bg.next_completion_token = bg.next_completion_token.saturating_add(1);
                    let token = bg.next_completion_token;
                    bg.latest_completion = Some((token, native_turn_id));
                    Some(token)
                } else {
                    None
                }
            } else {
                background_rpcs.lock().latest_completion = None;
                None
            };
            let _ = events.send(DriverEvent::TurnFinished {
                success: status == "completed",
                summary: error,
                completion_token,
            });
        }
        "thread/name/updated" => {
            let current_thread_id = thread_id.lock().clone();
            if params.get("threadId").and_then(Value::as_str) == current_thread_id.as_deref() {
                let title = params
                    .get("threadName")
                    .and_then(Value::as_str)
                    .map(str::to_owned);
                let _ = events.send(DriverEvent::AutoTitleUpdated(title));
            }
        }
        "thread/tokenUsage/updated" => {
            // `last` is the newest model call, so its total is what occupies
            // the context window right now; `total` sums the whole thread.
            let usage = params.get("tokenUsage");
            let tokens = usage
                .and_then(|usage| usage.pointer("/last/totalTokens"))
                .and_then(Value::as_u64)
                .filter(|tokens| *tokens > 0);
            let window = usage
                .and_then(|usage| usage.get("modelContextWindow"))
                .and_then(Value::as_u64)
                .filter(|window| *window > 0);
            if tokens.is_some() || window.is_some() {
                let _ = events.send(DriverEvent::UsageUpdated {
                    context_tokens: tokens,
                    context_window: window,
                });
            }
        }
        "account/rateLimits/updated" => {
            if let Some(plan) = codex_plan_usage(params.get("rateLimits")) {
                let _ = events.send(DriverEvent::PlanUsageUpdated(plan));
            }
        }
        "thread/settings/updated" => {
            if let Some(updated_model) = params
                .pointer("/threadSettings/model")
                .and_then(Value::as_str)
                .filter(|model| !model.trim().is_empty())
            {
                background_rpcs.lock().thread_model = Some(updated_model.to_owned());
            }
        }
        "skills/changed" => {
            let _ = commands.send(CommandMessage::RefreshSkills);
        }
        "thread/goal/updated" => {
            if params.get("threadId").and_then(Value::as_str) == thread_id.lock().as_deref()
                && let Some(goal) = params.get("goal").and_then(parse_thread_goal)
            {
                let _ = events.send(DriverEvent::GoalUpdated(Some(goal)));
            }
        }
        "thread/goal/cleared" => {
            if params.get("threadId").and_then(Value::as_str) == thread_id.lock().as_deref() {
                let _ = events.send(DriverEvent::GoalUpdated(None));
            }
        }
        // `{error: TurnError, willRetry}`. A retry is progress, not failure;
        // a final error also fails the turn, and `turn/completed` reports it.
        "error" => {
            if params.get("willRetry").and_then(Value::as_bool) == Some(true) {
                let message = params.pointer("/error/message").and_then(Value::as_str);
                let item = stream_state.retry.retrying(message);
                let _ = events.send(DriverEvent::RichActivity(item));
            } else if let Some(message) = params.get("message").and_then(Value::as_str) {
                // Older app-servers sent a bare message.
                let _ = events.send(DriverEvent::Error(message.to_owned()));
            }
        }
        "turn/plan/updated" => {
            if !stream_state.maintenance_turn
                && let Some(item) = codex_plan_activity(&params)
            {
                let _ = events.send(DriverEvent::RichActivity(item));
            }
        }
        "model/rerouted" => {
            let reason = params
                .get("reason")
                .and_then(Value::as_str)
                .map(|reason| match reason {
                    "highRiskCyberActivity" => tr!("activity.reroute_reason_cyber"),
                    other => other.to_owned(),
                });
            let detail = match (
                params.get("fromModel").and_then(Value::as_str),
                params.get("toModel").and_then(Value::as_str),
            ) {
                (Some(from), Some(to)) => Some(match reason {
                    Some(reason) => format!("{from} → {to} · {reason}"),
                    None => format!("{from} → {to}"),
                }),
                _ => reason,
            };
            let item = super::activity::notice(tr!("activity.model_switched"), detail.as_deref());
            let _ = events.send(DriverEvent::RichActivity(item));
        }
        "warning" => {
            if let Some(message) = params.get("message").and_then(Value::as_str) {
                let item = super::activity::notice(tr!("activity.provider_warning"), Some(message));
                let _ = events.send(DriverEvent::RichActivity(item));
            }
        }
        "guardianWarning" => {
            if let Some(message) = params
                .get("message")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|message| !message.is_empty())
            {
                let _ = events.send(DriverEvent::ExtensionNotice {
                    level: NoticeLevel::Warning,
                    message: message.to_owned(),
                });
            }
        }
        "configWarning" => {
            if let Some(message) = format_codex_summary_notice(&params, true) {
                let _ = events.send(DriverEvent::ExtensionNotice {
                    level: NoticeLevel::Warning,
                    message,
                });
            }
        }
        "deprecationNotice" => {
            if let Some(message) = format_codex_summary_notice(&params, false) {
                let _ = events.send(DriverEvent::ExtensionNotice {
                    level: NoticeLevel::Info,
                    message,
                });
            }
        }
        "hook/completed" => {
            if let Some(message) = format_hook_failure_notice(&params) {
                let _ = events.send(DriverEvent::ExtensionNotice {
                    level: NoticeLevel::Warning,
                    message,
                });
            }
        }
        "item/autoApprovalReview/completed" => {
            if let Some(message) = format_auto_approval_review_notice(&params) {
                let _ = events.send(DriverEvent::ExtensionNotice {
                    level: NoticeLevel::Warning,
                    message,
                });
            }
        }
        "autoApprovalReview/strictReviewRequired" => {
            let _ = events.send(DriverEvent::ExtensionNotice {
                level: NoticeLevel::Info,
                message: tr!("notice.codex_strict_review_required"),
            });
        }
        "modelProvider/authRecoveryStarted" | "modelProvider/authRecoveryCompleted" => {
            let provider = params
                .get("provider")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|provider| !provider.is_empty())
                .unwrap_or("Codex");
            let message = params
                .get("message")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|message| !message.is_empty())
                .map(str::to_owned)
                .unwrap_or_else(|| {
                    if method == "modelProvider/authRecoveryStarted" {
                        tr!("notice.codex_auth_recovery_started", provider = provider)
                    } else {
                        tr!("notice.codex_auth_recovery_completed", provider = provider)
                    }
                });
            let _ = events.send(DriverEvent::ExtensionNotice {
                level: NoticeLevel::Info,
                message,
            });
        }
        "model/safetyBuffering/updated" => {
            if params.get("showBufferingUi").and_then(Value::as_bool) == Some(true) {
                let model = params
                    .get("model")
                    .and_then(Value::as_str)
                    .unwrap_or("Codex");
                let faster = params
                    .get("fasterModel")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|faster| !faster.is_empty());
                let message = match faster {
                    Some(faster) => tr!(
                        "notice.codex_safety_buffering_with_faster",
                        model = model,
                        faster = faster
                    ),
                    None => tr!("notice.codex_safety_buffering", model = model),
                };
                let _ = events.send(DriverEvent::ExtensionNotice {
                    level: NoticeLevel::Info,
                    message,
                });
            }
        }
        "mcpServer/startupStatus/updated"
            if params.get("status").and_then(Value::as_str) == Some("failed") =>
        {
            let name = params.get("name").and_then(Value::as_str).unwrap_or("MCP");
            let error_text = params
                .get("error")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|text| !text.is_empty());
            if params.get("failureReason").and_then(Value::as_str)
                == Some("reauthenticationRequired")
            {
                let mut message = tr!("notice.codex_mcp_reauth_required", name = name);
                if let Some(error_text) = error_text {
                    message.push_str(": ");
                    message.push_str(error_text);
                }
                let _ = events.send(DriverEvent::ExtensionNotice {
                    level: NoticeLevel::Warning,
                    message,
                });
            } else if let Some(error_text) = error_text {
                let _ = events.send(DriverEvent::Error(format!("{name}: {error_text}")));
            }
        }
        "serverRequest/resolved" => {
            if let Some(request_id) = params.get("requestId").map(rpc_id_string) {
                {
                    let mut bg = background_rpcs.lock();
                    bg.pending_approvals.remove(&request_id);
                    bg.pending_elicitations.remove(&request_id);
                }
                let _ = events.send(DriverEvent::RequestResolved { request_id });
            }
        }
        "mcpServer/elicitation/request" if value.get("id").is_some() => {
            let request_id = rpc_id_string(value.get("id").unwrap());
            if let Some((questions, pending)) = super::mcp_elicitation::build_pending(&params) {
                background_rpcs
                    .lock()
                    .pending_elicitations
                    .insert(request_id.clone(), pending);
                let _ = events.send(DriverEvent::UserInputRequested {
                    request_id,
                    questions,
                    delivery: UserInputDelivery::CancellableRequest,
                });
            } else {
                let _ = commands.send(CommandMessage::Raw(json!({
                    "id": parse_rpc_id(&request_id),
                    "result": {
                        "action": "cancel",
                        "content": Value::Null,
                        "_meta": Value::Null
                    }
                })));
                let _ = events.send(DriverEvent::ExtensionNotice {
                    level: NoticeLevel::Warning,
                    message: tr!("errors.codex_mcp_form_unsupported"),
                });
            }
        }
        "item/tool/call" if value.get("id").is_some() => {
            let rpc_id = rpc_id_string(value.get("id").unwrap());
            let call_id = params
                .get("callId")
                .and_then(Value::as_str)
                .map(str::to_owned);
            let tool_name = params
                .get("tool")
                .and_then(Value::as_str)
                .unwrap_or_default();
            let arguments = params.get("arguments").cloned().unwrap_or(Value::Null);
            if tool_name == crate::model::SUBAGENT_TOOL {
                let _ = events.send(DriverEvent::SubagentRequested(
                    crate::model::subagent_request_from_arguments(rpc_id, call_id, &arguments),
                ));
            } else if let Some(host_tool) = crate::model::HostToolKind::from_tool_name(tool_name)
                && background_rpcs
                    .lock()
                    .enabled_host_tools
                    .contains(&host_tool)
            {
                let _ = events.send(DriverEvent::HostToolRequested(
                    crate::model::host_tool_request_from_arguments(
                        rpc_id, call_id, host_tool, arguments,
                    ),
                ));
            } else if let Some(daemon_tool) =
                crate::model::DaemonToolKind::from_tool_name(tool_name)
                && background_rpcs
                    .lock()
                    .enabled_daemon_tools
                    .contains(&daemon_tool)
            {
                let _ = events.send(DriverEvent::DaemonToolRequested(
                    crate::model::daemon_tool_request_from_arguments(
                        rpc_id,
                        call_id,
                        daemon_tool,
                        arguments,
                    ),
                ));
            } else {
                let _ = commands.send(CommandMessage::Raw(json!({
                    "id": parse_rpc_id(&rpc_id),
                    "result": {
                        "contentItems": [{
                            "type": "inputText",
                            "text": format!("Unsupported or disabled dynamic tool `{tool_name}`.")
                        }],
                        "success": false
                    }
                })));
            }
        }
        "item/tool/requestUserInput" if value.get("id").is_some() => {
            let request_id = rpc_id_string(value.get("id").unwrap());
            let questions = codex_user_input_questions(&params);
            let is_blocking = params
                .get("isBlocking")
                .and_then(Value::as_bool)
                .unwrap_or(true);
            let has_secret = questions.iter().any(|question| question.secret);
            if questions.is_empty() {
                let _ = commands.send(CommandMessage::Raw(json!({
                    "id": parse_rpc_id(&request_id),
                    "result": {"answers": {}}
                })));
            } else if !is_blocking && !has_secret {
                let _ = commands.send(CommandMessage::Raw(json!({
                    "id": parse_rpc_id(&request_id),
                    "result": {"answers": {}}
                })));
                let _ = events.send(DriverEvent::UserInputRequested {
                    request_id,
                    questions,
                    delivery: UserInputDelivery::Message,
                });
            } else {
                let _ = events.send(DriverEvent::UserInputRequested {
                    request_id,
                    questions,
                    delivery: UserInputDelivery::Request,
                });
            }
        }
        method if value.get("id").is_some() && method.contains("requestApproval") => {
            let request_id = rpc_id_string(value.get("id").unwrap());
            handle_codex_approval(method, &request_id, &params, background_rpcs, events);
        }
        _ => {}
    }
}

fn codex_user_input_questions(params: &Value) -> Vec<UserInputQuestion> {
    params
        .get("questions")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .enumerate()
        .filter_map(|(index, question)| {
            let text = question.get("question").and_then(Value::as_str)?.trim();
            if text.is_empty() {
                return None;
            }
            let id = question
                .get("id")
                .and_then(Value::as_str)
                .filter(|id| !id.is_empty())
                .map(str::to_owned)
                .unwrap_or_else(|| format!("question-{index}"));
            let header = question
                .get("header")
                .and_then(Value::as_str)
                .filter(|header| !header.trim().is_empty())
                .unwrap_or("Question")
                .to_owned();
            let options: Vec<UserInputOption> = question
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
                id,
                header,
                question: text.to_owned(),
                fixed_options: !options.is_empty()
                    && !question
                        .get("isOther")
                        .and_then(Value::as_bool)
                        .unwrap_or(true),
                options,
                // Codex's current request schema is single-select. Keeping
                // this explicit lets the shared UI support providers that do
                // ask for multiple choices without changing the wire shape.
                multi_select: false,
                placeholder: None,
                prefill: None,
                prefilled_selections: Vec::new(),
                external_url: None,
                optional: false,
                secret: question
                    .get("isSecret")
                    .and_then(Value::as_bool)
                    .unwrap_or(false),
            })
        })
        .collect()
}

/// Questions Codex asked without blocking (`request_user_input_async`). They
/// arrive as an `agentMessage` with `delivery: "async"` rather than a server
/// request: the tool returns at once, the turn carries on, and the answer is
/// expected as the next user message.
fn codex_async_user_input(item: &Value) -> Option<DriverEvent> {
    if item.get("delivery").and_then(Value::as_str) != Some("async") {
        return None;
    }
    let questions: Vec<_> = item
        .get("questions")
        .and_then(Value::as_array)?
        .iter()
        .enumerate()
        .filter_map(|(index, question)| {
            let text = question.get("title").and_then(Value::as_str)?.trim();
            if text.is_empty() {
                return None;
            }
            let options: Vec<UserInputOption> = question
                .get("options")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
                .map(str::trim)
                .filter(|label| !label.is_empty())
                .map(|label| UserInputOption {
                    label: label.to_owned(),
                    description: None,
                })
                .collect();
            Some(UserInputQuestion {
                id: format!("question-{index}"),
                header: "Question".to_owned(),
                question: text.to_owned(),
                options,
                multi_select: false,
                fixed_options: false,
                placeholder: None,
                prefill: None,
                prefilled_selections: Vec::new(),
                external_url: None,
                optional: false,
                secret: false,
            })
        })
        .collect();
    if questions.is_empty() {
        return None;
    }
    Some(DriverEvent::UserInputRequested {
        request_id: item.get("id").and_then(Value::as_str)?.to_owned(),
        questions,
        delivery: UserInputDelivery::Message,
    })
}

/// Map an `account/rateLimits/updated` snapshot into the panel's plan rows.
fn codex_plan_usage(snapshot: Option<&Value>) -> Option<crate::usage::PlanUsage> {
    crate::usage::codex_rate_limit_snapshot_usage(snapshot)
}

fn ingest_codex_turns<'a>(
    turns: impl Iterator<Item = &'a Value>,
    turn_ids: &Mutex<Vec<String>>,
    background_rpcs: &Mutex<BackgroundRpcState>,
) {
    let mut page_turn_ids = Vec::new();
    let mut compaction_ids = Vec::new();
    for turn in turns {
        let Some(id) = turn.get("id").and_then(Value::as_str) else {
            continue;
        };
        if crate::codex_session::is_compaction_turn(turn) {
            compaction_ids.push(id.to_owned());
        }
        page_turn_ids.push(id.to_owned());
    }
    if !compaction_ids.is_empty() {
        background_rpcs
            .lock()
            .compaction_turn_ids
            .extend(compaction_ids);
    }
    if !page_turn_ids.is_empty() {
        let mut current = turn_ids.lock();
        let existing = current.iter().cloned().collect::<HashSet<_>>();
        let older = page_turn_ids
            .into_iter()
            .filter(|id| !existing.contains(id))
            .collect::<Vec<_>>();
        if !older.is_empty() {
            current.splice(0..0, older);
        }
    }
}

fn ingest_codex_turns_page(
    turns: &[Value],
    turn_ids: &Mutex<Vec<String>>,
    background_rpcs: &Mutex<BackgroundRpcState>,
) {
    ingest_codex_turns(turns.iter().rev(), turn_ids, background_rpcs);
}

fn ingest_codex_chronological_turns(
    turns: &[Value],
    turn_ids: &Mutex<Vec<String>>,
    background_rpcs: &Mutex<BackgroundRpcState>,
) {
    ingest_codex_turns(turns.iter(), turn_ids, background_rpcs);
}

fn emit_codex_item_activity(item: &Value, complete: bool, events: &impl DriverEventSink) {
    let Some(kind) = codex_activity_kind(item) else {
        return;
    };
    let title = codex_item_title(item);
    let output = codex_item_output(item);
    let image_urls = codex_item_image_urls(item);
    let detail = codex_item_detail(item, output.as_deref());
    let tool_name = match item.get("type").and_then(Value::as_str) {
        Some("subAgentActivity") => Some("sub_agent_activity"),
        _ => item.get("tool").and_then(Value::as_str),
    };
    let activity = ActivityItem::new(
        item.get("id").and_then(Value::as_str).map(str::to_owned),
        kind,
        title,
        detail,
        complete,
    )
    .with_tool_name(tool_name)
    .with_mcp_server(item.get("server").and_then(Value::as_str))
    .with_arguments(codex_item_arguments(item))
    .with_activity_source(Some(item))
    .with_output(output)
    .with_image_urls(image_urls)
    .with_failed(codex_item_failed(item));
    let _ = events.send(DriverEvent::RichActivity(activity));
}

fn foreign_thread_request_rejection(method: &str, id: Value) -> Value {
    match method {
        "item/permissions/requestApproval" => {
            json!({"id": id, "result": {"permissions": {}, "scope": "turn"}})
        }
        method if method.contains("requestApproval") => {
            json!({"id": id, "result": {"decision": "decline"}})
        }
        "item/tool/requestUserInput" => {
            json!({"id": id, "result": {"answers": {}}})
        }
        "mcpServer/elicitation/request" => {
            json!({
                "id": id,
                "result": {
                    "action": "cancel",
                    "content": Value::Null,
                    "_meta": Value::Null
                }
            })
        }
        "item/tool/call" => {
            json!({
                "id": id,
                "result": {
                    "contentItems": [{
                        "type": "inputText",
                        "text": "Tool calls from subagent threads are not supported by this client."
                    }],
                    "success": false
                }
            })
        }
        _ => json!({
            "id": id,
            "error": {
                "code": -32601,
                "message": format!("Unsupported server request for background thread: {method}")
            }
        }),
    }
}

fn format_codex_turn_error(error: Option<&Value>) -> Option<String> {
    let error = error.filter(|value| !value.is_null())?;
    let mut parts = Vec::new();
    if let Some(message) = error
        .get("message")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|message| !message.is_empty())
    {
        parts.push(message.to_owned());
    }
    if let Some(details) = error
        .get("additionalDetails")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|details| !details.is_empty())
        && parts.first().is_none_or(|msg| !msg.contains(details))
    {
        parts.push(details.to_owned());
    }
    if let Some(explanation) = error
        .pointer("/misalignment/detailedExplanation")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|explanation| !explanation.is_empty())
        && parts.iter().all(|part| !part.contains(explanation))
    {
        parts.push(explanation.to_owned());
    }
    if let Some(info) = error.get("codexErrorInfo").filter(|info| !info.is_null())
        && let Some(obj) = info.as_object()
    {
        for (variant, inner) in obj {
            if let Some(code) = inner.get("httpStatusCode").and_then(Value::as_u64) {
                parts.push(format!("{variant} (HTTP {code})"));
            }
        }
    }
    (!parts.is_empty()).then(|| parts.join("\n"))
}

fn format_codex_summary_notice(params: &Value, include_path: bool) -> Option<String> {
    let summary = params
        .get("summary")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|text| !text.is_empty())?;
    let mut parts = vec![summary.to_owned()];
    if let Some(details) = params
        .get("details")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|text| !text.is_empty())
    {
        parts.push(details.to_owned());
    }
    if include_path
        && let Some(path) = params
            .get("path")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|text| !text.is_empty())
    {
        parts.push(path.to_owned());
    }
    Some(parts.join("\n"))
}

fn format_hook_failure_notice(params: &Value) -> Option<String> {
    let run = params.get("run")?;
    let status = run.get("status").and_then(Value::as_str)?;
    if !matches!(status, "failed" | "blocked" | "stopped") {
        return None;
    }
    let event_name = run
        .get("eventName")
        .and_then(Value::as_str)
        .unwrap_or("Hook");
    let detail = run
        .get("statusMessage")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .or_else(|| {
            run.get("entries")
                .and_then(Value::as_array)
                .and_then(|entries| {
                    entries.iter().find_map(|entry| {
                        entry
                            .get("text")
                            .and_then(Value::as_str)
                            .map(str::trim)
                            .filter(|text| !text.is_empty())
                    })
                })
        });
    Some(match detail {
        Some(detail) => format!("{event_name} ({status}): {detail}"),
        None => tr!(
            "notice.codex_hook_failed",
            event = event_name,
            status = status
        ),
    })
}

fn format_auto_approval_review_notice(params: &Value) -> Option<String> {
    let review = params.get("review")?;
    let status = review.get("status").and_then(Value::as_str)?;
    if !matches!(status, "denied" | "timedOut" | "aborted") {
        return None;
    }
    let rationale = review
        .get("rationale")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|text| !text.is_empty());
    Some(match rationale {
        Some(rationale) => format!(
            "{} ({status}): {rationale}",
            tr!("notice.codex_auto_approval_blocked")
        ),
        None => format!("{} ({status})", tr!("notice.codex_auto_approval_blocked")),
    })
}

fn handle_codex_approval(
    method: &str,
    request_id: &str,
    params: &Value,
    background_rpcs: &Mutex<BackgroundRpcState>,
    events: &impl DriverEventSink,
) {
    if method == "item/permissions/requestApproval" {
        let mut granted = serde_json::Map::new();
        if let Some(perms) = params.get("permissions") {
            if let Some(network) = perms.get("network").filter(|v| v.is_object()) {
                granted.insert("network".into(), network.clone());
            }
            if let Some(fs_perm) = perms.get("fileSystem").filter(|v| v.is_object()) {
                granted.insert("fileSystem".into(), fs_perm.clone());
            }
        }
        background_rpcs.lock().pending_approvals.insert(
            request_id.to_owned(),
            PendingCodexApproval::Permissions {
                granted: Value::Object(granted),
            },
        );
        let (title, detail) = permissions_approval_copy(params);
        let _ = events.send(DriverEvent::Permission {
            request_id: request_id.to_owned(),
            title,
            detail,
            options: vec![
                PermissionOption {
                    id: "accept".into(),
                    label: tr!("permission.allow_once"),
                    allow: true,
                },
                PermissionOption {
                    id: "acceptForSession".into(),
                    label: tr!("permission.allow_for_session"),
                    allow: true,
                },
                PermissionOption {
                    id: "decline".into(),
                    label: tr!("common.deny"),
                    allow: false,
                },
            ],
        });
        return;
    }

    if method == "item/commandExecution/requestApproval" {
        let is_human = params.get("kind").and_then(Value::as_str) == Some("humanCommand");
        let mut decisions = HashMap::new();
        let mut options = Vec::new();
        let mut has_decline = false;
        let mut cancel_decision: Option<Value> = None;

        if let Some(available) = params.get("availableDecisions").and_then(Value::as_array) {
            for (index, entry) in available.iter().enumerate() {
                match entry.as_str() {
                    Some("accept") => {
                        decisions.insert("accept".into(), json!("accept"));
                        options.push(PermissionOption {
                            id: "accept".into(),
                            label: tr!("permission.allow_once"),
                            allow: true,
                        });
                    }
                    Some("acceptForSession") if !is_human => {
                        decisions.insert("acceptForSession".into(), json!("acceptForSession"));
                        options.push(PermissionOption {
                            id: "acceptForSession".into(),
                            label: tr!("permission.allow_for_session"),
                            allow: true,
                        });
                    }
                    Some("decline") => {
                        has_decline = true;
                        decisions.insert("decline".into(), json!("decline"));
                        options.push(PermissionOption {
                            id: "decline".into(),
                            label: tr!("common.deny"),
                            allow: false,
                        });
                    }
                    Some("cancel") => {
                        cancel_decision = Some(json!("cancel"));
                    }
                    _ if !is_human => {
                        if let Some(obj) = entry.as_object() {
                            if obj.contains_key("acceptWithExecpolicyAmendment") {
                                let id = format!("execpolicy:{index}");
                                decisions.insert(id.clone(), entry.clone());
                                options.push(PermissionOption {
                                    id,
                                    label: tr!("permission.always_allow"),
                                    allow: true,
                                });
                            } else if let Some(amendment) = obj.get("applyNetworkPolicyAmendment") {
                                let rule = amendment
                                    .get("network_policy_amendment")
                                    .unwrap_or(amendment);
                                let host =
                                    rule.get("host").and_then(Value::as_str).unwrap_or("host");
                                let action = rule
                                    .get("action")
                                    .and_then(Value::as_str)
                                    .unwrap_or("allow");
                                let id = format!("network:{index}");
                                let allow = action != "deny";
                                let label = if allow {
                                    tr!("permission.allow_host", host = host)
                                } else {
                                    tr!("permission.deny_host", host = host)
                                };
                                decisions.insert(id.clone(), entry.clone());
                                options.push(PermissionOption { id, label, allow });
                            }
                        }
                    }
                    _ => {}
                }
            }
        }

        if !has_decline && let Some(cancel) = cancel_decision {
            has_decline = true;
            decisions.insert("cancel".into(), cancel);
            options.push(PermissionOption {
                id: "cancel".into(),
                label: tr!("common.deny"),
                allow: false,
            });
        }

        if options.is_empty() {
            decisions.insert("accept".into(), json!("accept"));
            options.push(PermissionOption {
                id: "accept".into(),
                label: tr!("permission.allow_once"),
                allow: true,
            });
            if !is_human {
                decisions.insert("acceptForSession".into(), json!("acceptForSession"));
                options.push(PermissionOption {
                    id: "acceptForSession".into(),
                    label: tr!("permission.allow_for_session"),
                    allow: true,
                });
            }
            decisions.insert("decline".into(), json!("decline"));
            options.push(PermissionOption {
                id: "decline".into(),
                label: tr!("common.deny"),
                allow: false,
            });
        } else if !has_decline {
            decisions.insert("decline".into(), json!("decline"));
            options.push(PermissionOption {
                id: "decline".into(),
                label: tr!("common.deny"),
                allow: false,
            });
        }

        background_rpcs.lock().pending_approvals.insert(
            request_id.to_owned(),
            PendingCodexApproval::CommandExecution { decisions },
        );
        let (title, detail) = approval_copy(method, params);
        let _ = events.send(DriverEvent::Permission {
            request_id: request_id.to_owned(),
            title,
            detail,
            options,
        });
        return;
    }

    let (title, detail) = approval_copy(method, params);
    let _ = events.send(DriverEvent::Permission {
        request_id: request_id.to_owned(),
        title,
        detail,
        options: vec![
            PermissionOption {
                id: "accept".into(),
                label: tr!("permission.allow_once"),
                allow: true,
            },
            PermissionOption {
                id: "acceptForSession".into(),
                label: tr!("permission.allow_for_session"),
                allow: true,
            },
            PermissionOption {
                id: "decline".into(),
                label: tr!("common.deny"),
                allow: false,
            },
        ],
    });
}

fn permissions_approval_copy(params: &Value) -> (String, String) {
    let mut parts = Vec::new();
    if let Some(reason) = params
        .get("reason")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|reason| !reason.is_empty())
    {
        parts.push(reason.to_owned());
    }
    if params
        .pointer("/permissions/network/enabled")
        .and_then(Value::as_bool)
        == Some(true)
    {
        parts.push(tr!("permission.network_access"));
    }
    if let Some(fs_perm) = params.pointer("/permissions/fileSystem") {
        for key in ["read", "write"] {
            if let Some(paths) = fs_perm.get(key).and_then(Value::as_array) {
                let list = paths
                    .iter()
                    .filter_map(Value::as_str)
                    .collect::<Vec<_>>()
                    .join(", ");
                if !list.is_empty() {
                    parts.push(format!("{key}: {list}"));
                }
            }
        }
        if let Some(entries) = fs_perm.get("entries").and_then(Value::as_array) {
            let list = entries
                .iter()
                .filter_map(|entry| {
                    let access = entry.get("access").and_then(Value::as_str)?;
                    let path = entry.get("path")?.to_string();
                    Some(format!("{access}: {path}"))
                })
                .collect::<Vec<_>>()
                .join(", ");
            if !list.is_empty() {
                parts.push(list);
            }
        }
    }
    if let Some(cwd) = params.get("cwd").and_then(Value::as_str)
        && parts.is_empty()
    {
        parts.push(cwd.to_owned());
    }
    (
        tr!("permission.agent_asks_for_permission"),
        if parts.is_empty() {
            tr!("permission.additional_permissions")
        } else {
            parts.join("\n")
        },
    )
}

fn codex_activity_kind(item: &Value) -> Option<ActivityKind> {
    let item_type = item
        .get("type")
        .and_then(Value::as_str)?
        .to_ascii_lowercase();
    if item_type.contains("command") {
        Some(
            codex_command_action_presentation(item)
                .map(|(kind, _)| kind)
                .unwrap_or(ActivityKind::Command),
        )
    } else if item_type.contains("filechange") || item_type.contains("patch") {
        Some(ActivityKind::FileChange)
    } else if item_type.contains("websearch") {
        Some(ActivityKind::Search)
    } else if item_type.contains("plan") || item_type.contains("todo") {
        Some(ActivityKind::Plan)
    } else if item_type == "subagentactivity" {
        Some(ActivityKind::Tool)
    } else if item_type == "imageview" {
        Some(ActivityKind::FileRead)
    } else if item_type == "sleep"
        || item_type == "enteredreviewmode"
        || item_type == "exitedreviewmode"
    {
        Some(ActivityKind::Tool)
    } else if item_type.contains("tool") || item_type.contains("collab") {
        Some(
            item.get("tool")
                .or_else(|| item.get("name"))
                .and_then(Value::as_str)
                .map(ActivityKind::from_tool_name)
                .unwrap_or(ActivityKind::Tool),
        )
    } else {
        None
    }
}

fn codex_item_title(item: &Value) -> String {
    if let Some((_, title)) = codex_command_action_presentation(item) {
        return title;
    }
    if let Some(command) = item.get("command").and_then(Value::as_str) {
        return command.to_owned();
    }
    if let Some(query) = non_empty_string(item.get("query")) {
        return tr!("activity.search_for", query = query);
    }
    if item.get("type").and_then(Value::as_str) == Some("webSearch") {
        return codex_web_search_title(item);
    }
    match item.get("type").and_then(Value::as_str) {
        Some("imageView") => {
            return non_empty_string(item.get("path"))
                .map(|path| {
                    let name = Path::new(path)
                        .file_name()
                        .and_then(|name| name.to_str())
                        .unwrap_or(path);
                    tr!("activity.read_named_file", file = name)
                })
                .unwrap_or_else(|| tr!("activity.read_file"));
        }
        Some("sleep") => {
            return match item
                .get("durationMs")
                .and_then(Value::as_u64)
                .filter(|ms| *ms > 0)
            {
                Some(ms) => tr!("activity.sleep_duration", duration = format_duration_ms(ms)),
                None => tr!("activity.waiting"),
            };
        }
        Some("enteredReviewMode") => return tr!("activity.entered_review_mode"),
        Some("exitedReviewMode") => return tr!("activity.exited_review_mode"),
        Some("subAgentActivity") => {
            let action = item
                .get("kind")
                .and_then(Value::as_str)
                .map(split_camel_case)
                .unwrap_or_else(|| tr!("activity.activity"));
            if let Some(path) = non_empty_string(item.get("agentPath")) {
                return format!("{path} · {action}");
            }
            return action;
        }
        _ => {}
    }
    if item.get("type").and_then(Value::as_str) == Some("mcpToolCall")
        && let Some(title) = item
            .pointer("/arguments/title")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|title| !title.is_empty())
    {
        return title.to_owned();
    }
    if let Some(name) = item.get("tool").and_then(Value::as_str) {
        return split_camel_case(name);
    }
    item.get("type")
        .and_then(Value::as_str)
        .map(split_camel_case)
        .unwrap_or_else(|| tr!("activity.activity"))
}

fn codex_web_search_title(item: &Value) -> String {
    let Some(action) = item.get("action") else {
        return tr!("activity.searched_web");
    };

    match action.get("type").and_then(Value::as_str) {
        Some("search") => {
            if let Some(query) = non_empty_string(action.get("query")) {
                return tr!("activity.search_for", query = query);
            }
            if let Some(query) =
                action
                    .get("queries")
                    .and_then(Value::as_array)
                    .and_then(|queries| {
                        queries
                            .iter()
                            .find_map(|query| non_empty_string(Some(query)))
                    })
            {
                return tr!("activity.search_for", query = query);
            }
            tr!("activity.searched_web")
        }
        Some("openPage") => non_empty_string(action.get("url"))
            .map(|url| tr!("activity.open_url", url = url))
            .unwrap_or_else(|| tr!("activity.opened_web_page")),
        Some("findInPage") => match (
            non_empty_string(action.get("pattern")),
            non_empty_string(action.get("url")),
        ) {
            (Some(pattern), Some(url)) => {
                tr!("activity.find_in_url", pattern = pattern, url = url)
            }
            (Some(pattern), None) => tr!("activity.find_on_page", pattern = pattern),
            (None, Some(url)) => tr!("activity.search_within_url", url = url),
            (None, None) => tr!("activity.searched_within_page"),
        },
        _ => item
            .get("results")
            .and_then(Value::as_array)
            .filter(|results| !results.is_empty())
            .map(|results| {
                if results.len() == 1 {
                    tr!("activity.browsed_page", count = results.len())
                } else {
                    tr!("activity.browsed_pages", count = results.len())
                }
            })
            .unwrap_or_else(|| tr!("activity.browsed_web")),
    }
}

fn non_empty_string(value: Option<&Value>) -> Option<&str> {
    value
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
}

fn codex_item_detail(item: &Value, output: Option<&str>) -> Option<String> {
    if codex_item_failed(item)
        && let Some(first_line) =
            output.and_then(|output| output.lines().map(str::trim).find(|line| !line.is_empty()))
    {
        return Some(first_line.to_owned());
    }
    if item.get("type").and_then(Value::as_str) == Some("fileChange") {
        return None;
    }
    item.get("cwd")
        .and_then(Value::as_str)
        .or_else(|| item.get("path").and_then(Value::as_str))
        .or_else(|| item.get("status").and_then(Value::as_str))
        .map(str::to_owned)
}

fn codex_item_arguments(item: &Value) -> Option<String> {
    match item.get("type").and_then(Value::as_str) {
        Some("mcpToolCall" | "dynamicToolCall") => item
            .get("arguments")
            .filter(|value| !value.is_null())
            .and_then(format_activity_json),
        Some("fileChange") => item
            .get("changes")
            .filter(|value| !value.is_null())
            .and_then(format_activity_json),
        Some("commandExecution") => {
            let mut arguments = serde_json::Map::new();
            if let Some(command) = item.get("command") {
                arguments.insert("command".into(), command.clone());
            }
            if let Some(cwd) = item.get("cwd") {
                arguments.insert("cwd".into(), cwd.clone());
            }
            if let Some(action) = codex_single_presentable_command_action(item) {
                arguments.insert("action".into(), action.clone());
            }
            (!arguments.is_empty())
                .then(|| Value::Object(arguments))
                .as_ref()
                .and_then(format_activity_json)
        }
        Some("subAgentActivity") => {
            let mut arguments = serde_json::Map::new();
            for key in [
                "kind",
                "agentPath",
                "agentThreadId",
                "model",
                "reasoningEffort",
            ] {
                if let Some(val) = item.get(key).filter(|val| !val.is_null()) {
                    arguments.insert(key.into(), val.clone());
                }
            }
            (!arguments.is_empty())
                .then(|| Value::Object(arguments))
                .as_ref()
                .and_then(format_activity_json)
        }
        Some("sleep") => item
            .get("durationMs")
            .filter(|val| !val.is_null())
            .map(|ms| json!({"durationMs": ms}))
            .as_ref()
            .and_then(format_activity_json),
        _ => None,
    }
}

fn codex_single_presentable_command_action(item: &Value) -> Option<&Value> {
    if item.get("type").and_then(Value::as_str) != Some("commandExecution") {
        return None;
    }
    let [action] = item.get("commandActions")?.as_array()?.as_slice() else {
        return None;
    };
    matches!(
        action.get("type").and_then(Value::as_str),
        Some("read" | "listFiles" | "search")
    )
    .then_some(action)
}

fn codex_command_action_presentation(item: &Value) -> Option<(ActivityKind, String)> {
    match codex_single_presentable_command_action(item)?
        .get("type")
        .and_then(Value::as_str)?
    {
        "read" => Some((ActivityKind::FileRead, tr!("activity.read_file"))),
        "listFiles" => Some((ActivityKind::FileList, tr!("activity.list_files"))),
        "search" => Some((ActivityKind::FileSearch, tr!("activity.search_files"))),
        _ => None,
    }
}

fn codex_item_output(item: &Value) -> Option<String> {
    match item.get("type").and_then(Value::as_str) {
        // What the client answered: Raku's `subagent` result, as text.
        Some("dynamicToolCall") => non_empty_activity_text(
            item.get("contentItems")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .filter_map(|content| content.get("text").and_then(Value::as_str))
                .collect::<Vec<_>>()
                .join("\n"),
        ),
        Some("mcpToolCall") => {
            if let Some(message) = item.pointer("/error/message").and_then(Value::as_str) {
                return non_empty_activity_text(message.to_owned());
            }
            let result = item.get("result").filter(|value| !value.is_null())?;
            if let Some(structured) = result
                .get("structuredContent")
                .filter(|value| !value.is_null())
            {
                return format_activity_json(structured);
            }
            result
                .get("content")
                .filter(|value| !value.is_null())
                .and_then(|content| {
                    let text_items = content
                        .as_array()?
                        .iter()
                        .filter(|item| !is_image_content_item(item));
                    let output = text_items
                        .filter_map(|item| {
                            if item.get("type").and_then(Value::as_str) == Some("text") {
                                item.get("text").and_then(Value::as_str).map(str::to_owned)
                            } else {
                                format_activity_json(item)
                            }
                        })
                        .collect::<Vec<_>>()
                        .join("\n\n");
                    non_empty_activity_text(output)
                })
        }
        Some("commandExecution") => {
            let output = item
                .get("aggregatedOutput")
                .and_then(Value::as_str)
                .unwrap_or_default();
            let exit = item.get("exitCode").and_then(Value::as_i64);
            let text = match (output.trim().is_empty(), exit) {
                (false, Some(exit)) => tr!(
                    "activity.output_with_exit_code",
                    output = output.trim_end(),
                    code = exit
                ),
                (false, None) => output.trim_end().to_owned(),
                (true, Some(exit)) => tr!("activity.exit_code", code = exit),
                (true, None) => return None,
            };
            non_empty_activity_text(text)
        }
        Some("enteredReviewMode" | "exitedReviewMode") => item
            .get("review")
            .and_then(Value::as_str)
            .and_then(|review| non_empty_activity_text(review.to_owned())),
        _ => None,
    }
}

fn codex_item_image_urls(item: &Value) -> Vec<String> {
    let content = match item.get("type").and_then(Value::as_str) {
        Some("mcpToolCall") => item.pointer("/result/content"),
        Some("dynamicToolCall") => item.get("contentItems"),
        _ => None,
    };
    content
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(image_content_url)
        .collect()
}

fn image_content_url(item: &Value) -> Option<String> {
    let item_type = item.get("type").and_then(Value::as_str);
    if !matches!(item_type, Some("inputImage" | "image")) {
        return None;
    }
    item.get("imageUrl")
        .or_else(|| item.get("image_url"))
        .or_else(|| item.get("url"))
        .and_then(Value::as_str)
        .map(str::to_owned)
        .or_else(|| {
            let data = item.get("data").and_then(Value::as_str)?;
            let mime_type = item
                .get("mimeType")
                .or_else(|| item.get("mime_type"))
                .and_then(Value::as_str)
                .unwrap_or("image/png");
            Some(format!("data:{mime_type};base64,{data}"))
        })
}

fn is_image_content_item(item: &Value) -> bool {
    matches!(
        item.get("type").and_then(Value::as_str),
        Some("inputImage" | "image")
    )
}

fn format_duration_ms(ms: u64) -> String {
    if ms < 1_000 {
        format!("{ms}ms")
    } else if ms < 60_000 {
        if ms % 1_000 == 0 {
            format!("{}s", ms / 1_000)
        } else {
            format!("{:.1}s", ms as f64 / 1_000.0)
        }
    } else {
        let secs = ms / 1_000;
        let mins = secs / 60;
        let rem = secs % 60;
        if rem == 0 {
            format!("{mins}m")
        } else {
            format!("{mins}m {rem}s")
        }
    }
}

fn codex_item_failed(item: &Value) -> bool {
    matches!(
        item.get("status").and_then(Value::as_str),
        Some("failed" | "declined" | "interrupted")
    ) || (item.get("type").and_then(Value::as_str) == Some("subAgentActivity")
        && item.get("kind").and_then(Value::as_str) == Some("interrupted"))
        || item.get("success").and_then(Value::as_bool) == Some(false)
        || item.get("error").is_some_and(|error| !error.is_null())
        || item
            .get("exitCode")
            .and_then(Value::as_i64)
            .is_some_and(|code| code != 0)
}

fn format_activity_json(value: &Value) -> Option<String> {
    serde_json::to_string_pretty(value)
        .ok()
        .and_then(non_empty_activity_text)
}

fn non_empty_activity_text(value: String) -> Option<String> {
    const MAX_CHARS: usize = 16_000;
    let value = value.trim().to_owned();
    if value.is_empty() {
        return None;
    }
    if value.chars().count() <= MAX_CHARS {
        return Some(value);
    }
    let mut truncated = value.chars().take(MAX_CHARS).collect::<String>();
    truncated.push_str("\n\n… output truncated");
    Some(truncated)
}

fn approval_copy(method: &str, params: &Value) -> (String, String) {
    if method.contains("commandExecution") {
        let title = match params.get("kind").and_then(Value::as_str) {
            Some("humanCommand") => tr!("permission.human_command_approval"),
            Some("writeStdin") => tr!("permission.stdin_approval"),
            _ => "Command approval".into(),
        };
        let mut parts = Vec::new();
        if let Some(command) = params
            .get("command")
            .and_then(Value::as_str)
            .filter(|cmd| !cmd.trim().is_empty())
        {
            parts.push(command.to_owned());
        }
        if let Some(net) = params
            .get("networkApprovalContext")
            .filter(|v| v.is_object())
            && let Some(host) = net.get("host").and_then(Value::as_str)
        {
            let proto = net
                .get("protocol")
                .and_then(Value::as_str)
                .unwrap_or("https");
            parts.push(format!("{proto}://{host}"));
        }
        if let Some(reason) = params
            .get("reason")
            .and_then(Value::as_str)
            .filter(|reason| !reason.trim().is_empty())
        {
            parts.push(reason.to_owned());
        }
        if let Some(cwd) = params
            .get("cwd")
            .and_then(Value::as_str)
            .filter(|cwd| !cwd.trim().is_empty())
            && parts.len() <= 1
        {
            parts.push(cwd.to_owned());
        }
        let detail = if parts.is_empty() {
            "Run a command".into()
        } else {
            parts.join("\n")
        };
        (title, detail)
    } else {
        let reason = params
            .get("reason")
            .and_then(Value::as_str)
            .unwrap_or("Apply the proposed file changes");
        ("File change approval".into(), reason.into())
    }
}

fn rpc_id_string(value: &Value) -> String {
    value
        .as_str()
        .map(str::to_owned)
        .unwrap_or_else(|| value.to_string())
}

fn parse_rpc_id(value: &str) -> Value {
    value
        .parse::<u64>()
        .map(Value::from)
        .unwrap_or_else(|_| Value::String(value.to_owned()))
}

fn split_camel_case(value: &str) -> String {
    let mut output = String::with_capacity(value.len() + 4);
    for (index, character) in value.chars().enumerate() {
        if character == '_' || character == '-' {
            if !output.ends_with(' ') {
                output.push(' ');
            }
            continue;
        }
        if index > 0 && character.is_ascii_uppercase() {
            output.push(' ');
        }
        output.push(character);
    }
    let mut characters = output.chars();
    characters
        .next()
        .map(|first| first.to_uppercase().collect::<String>() + characters.as_str())
        .unwrap_or_else(|| "Activity".into())
}

fn clean_stderr(line: &str) -> String {
    line.split_once(": ")
        .map(|(_, message)| message.to_owned())
        .unwrap_or_else(|| line.to_owned())
}

fn is_visible_stderr_notice(line: &str) -> bool {
    let lowercase = line.to_ascii_lowercase();
    if lowercase.contains("transport channel closed")
        || lowercase.contains("missing authorization header")
    {
        return false;
    }
    line.contains(" ERROR ")
        || lowercase.starts_with("error:")
        || line.contains('⚠')
        || lowercase.contains("fatal")
        || lowercase.contains("warning")
        || lowercase.contains("no such file or directory")
        || lowercase.contains("mcp startup incomplete")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::PlanStepStatus;
    use std::fs;

    #[test]
    fn native_image_generation_notifications_preserve_item_identity_and_order() {
        let harness = GoalHarness::new();
        let mut stream = CodexStreamState::default();
        for frame in [
            json!({"method":"item/started", "params":{"item":{
                "id":"image-1", "type":"imageGeneration", "status":"in_progress", "result":""
            }}}),
            json!({"method":"item/completed", "params":{"item":{
                "id":"image-1", "type":"imageGeneration", "status":"completed", "result":"iVBORw0KGgo=",
                "revisedPrompt":"A blue circle", "savedPath":null
            }}}),
        ] {
            handle_codex_message(
                frame,
                &harness.thread_id,
                &harness.turn_id,
                &harness.turn_ids,
                &harness.rollbacks,
                &harness.steers,
                &harness.background,
                &harness.goals,
                &harness.commands,
                &harness.events,
                &mut stream,
            );
        }
        let records = harness.received.try_iter().collect::<Vec<_>>();
        let [
            DriverEvent::RichActivity(start),
            DriverEvent::RichActivity(end),
        ] = records.as_slice()
        else {
            panic!("expected ordered image lifecycle: {records:?}");
        };
        assert_eq!(start.kind, ActivityKind::ImageGeneration);
        assert_eq!(start.source_id, end.source_id);
        assert!(!start.complete);
        assert!(start.image_urls.is_empty());
        assert!(end.complete);
        assert_eq!(end.image_urls, ["data:image/png;base64,iVBORw0KGgo="]);
        assert!(end.output.is_none());
    }

    #[test]
    fn native_compaction_lifecycle_and_failed_turn_both_terminalize() {
        let harness = GoalHarness::new();
        let mut stream = CodexStreamState::default();
        for frame in [
            json!({"method":"item/started","params":{"item":{"id":"compact-first","type":"contextCompaction"}}}),
            json!({"method":"item/completed","params":{"item":{"id":"compact-first","type":"contextCompaction"}}}),
            json!({"method":"item/started","params":{"item":{"id":"compact-second","type":"contextCompaction"}}}),
            json!({"method":"turn/completed","params":{"turn":{"status":"failed","error":{"message":"context too large"}}}}),
        ] {
            handle_codex_message(
                frame,
                &harness.thread_id,
                &harness.turn_id,
                &harness.turn_ids,
                &harness.rollbacks,
                &harness.steers,
                &harness.background,
                &harness.goals,
                &harness.commands,
                &harness.events,
                &mut stream,
            );
        }
        let records = harness
            .received
            .try_iter()
            .filter_map(|event| match event {
                DriverEvent::CompactionUpdated(item) => Some(item),
                _ => None,
            })
            .collect::<Vec<_>>();
        assert_eq!(
            records.len(),
            4,
            "each attempt has one start and one terminal event"
        );
        assert!(
            records.iter().any(
                |item| item.id == "compact-first" && item.status == CompactionStatus::Completed
            )
        );
        let last = records.last().unwrap();
        assert_eq!(last.id, "compact-second");
        assert_eq!(last.status, CompactionStatus::Failed);
        assert_eq!(last.error.as_deref(), Some("context too large"));
    }

    #[test]
    fn manual_compaction_emits_no_conversation_turn_and_starts_once_in_every_ack_order() {
        for ack_index in 0..=4 {
            let harness = GoalHarness::new();
            let mut stream = CodexStreamState::default();
            let item = ContextCompaction::new("manual", Some(CompactionTrigger::Manual), 1);
            {
                let mut background = harness.background.lock();
                background.manual_compaction = Some(item.clone());
                background.compactions.insert(42, item);
            }
            let mut frames = vec![
                json!({"method":"turn/started","params":{"turn":{"id":"maintenance"}}}),
                json!({"method":"item/started","params":{"item":{"id":"native-item","type":"contextCompaction"}}}),
                json!({"method":"item/completed","params":{"item":{"id":"native-item","type":"contextCompaction"}}}),
                json!({"method":"turn/completed","params":{"turn":{"id":"maintenance","status":"completed"}}}),
            ];
            frames.insert(ack_index, json!({"id":42,"result":{}}));
            for frame in frames {
                handle_codex_message(
                    frame,
                    &harness.thread_id,
                    &harness.turn_id,
                    &harness.turn_ids,
                    &harness.rollbacks,
                    &harness.steers,
                    &harness.background,
                    &harness.goals,
                    &harness.commands,
                    &harness.events,
                    &mut stream,
                );
            }
            let records = harness.received.try_iter().collect::<Vec<_>>();
            assert!(
                matches!(records.as_slice(), [DriverEvent::CompactionUpdated(start), DriverEvent::CompactionUpdated(end)]
                if start.id == "manual" && start.status == CompactionStatus::Running
                    && end.id == "manual" && end.status == CompactionStatus::Completed),
                "ack index {ack_index}: {records:?}"
            );
            assert!(
                harness
                    .background
                    .lock()
                    .compaction_turn_ids
                    .contains("maintenance")
            );
            assert!(harness.background.lock().manual_compaction.is_none());
            assert!(harness.turn_id.lock().is_none());
        }
    }

    #[test]
    fn fork_and_rollback_count_visible_turns_across_native_compaction_turns() {
        let turns = [
            "first",
            "compact-1",
            "second",
            "compact-2",
            "third",
            "compact-3",
        ]
        .map(str::to_owned);
        let hidden = ["compact-1", "compact-2", "compact-3"]
            .map(str::to_owned)
            .into_iter()
            .collect();
        assert_eq!(fork_last_turn_id(&turns, &hidden, 0), Ok("third".into()));
        assert_eq!(fork_last_turn_id(&turns, &hidden, 1), Ok("second".into()));
        assert_eq!(fork_last_turn_id(&turns, &hidden, 2), Ok("first".into()));
        assert_eq!(rollback_native_turn_count(&turns, &hidden, 0), 0);
        assert_eq!(rollback_native_turn_count(&turns, &hidden, 1), 2);
        assert_eq!(rollback_native_turn_count(&turns, &hidden, 2), 4);
        assert_eq!(rollback_native_turn_count(&turns, &hidden, 3), 6);
        assert_eq!(revert_before_turn(&turns, &hidden, 0), None);
        assert_eq!(
            revert_before_turn(&turns, &hidden, 1),
            Some((2, "third".into()))
        );
        assert_eq!(
            revert_before_turn(&turns, &hidden, 3),
            Some((6, "first".into()))
        );
        assert_eq!(revert_before_turn(&[], &hidden, 1), None);
    }

    #[test]
    fn context_records_subagent_definitions_from_the_actual_transport() {
        use std::os::unix::fs::PermissionsExt as _;
        for resumed in [false, true] {
            let directory =
                std::env::temp_dir().join(format!("raku-context-rpc-{}", Uuid::new_v4()));
            fs::create_dir_all(&directory).unwrap();
            let binary = directory.join("codex");
            fs::write(&binary, include_str!("fixtures/codex_context.sh")).unwrap();
            fs::set_permissions(&binary, fs::Permissions::from_mode(0o755)).unwrap();
            let (events, received) = crate::driver::test_event_channel();
            let driver = CodexDriver::start(
                DriverStartOptions {
                    binary,
                    cwd: directory.clone(),
                    mode: RuntimeMode::Ask,
                    plan_mode: false,
                    model: None,
                    reasoning_effort: None,
                    service_tier: None,
                    context_window: None,
                    agent_preset: None,
                    provider_cursor: resumed.then(|| ProviderResumeCursor::Codex {
                        thread_id: "thread-context".into(),
                    }),
                    read_only: false,
                    subagent: crate::model::SubagentLaunch {
                        agents: vec![crate::model::SubagentToolAgent {
                            name: "beta".into(),
                            description: "Find answers".into(),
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
            .unwrap();
            let mut connected = false;
            let mut recorded = None;
            while !connected || (!resumed && recorded.is_none()) {
                match received.recv_timeout(Duration::from_secs(5)).unwrap() {
                    DriverEvent::Connected { .. } => connected = true,
                    DriverEvent::RakuToolsUpdated(tools) => recorded = Some(*tools),
                    DriverEvent::Error(error) => panic!("provider failed: {error}"),
                    _ => {}
                }
            }
            if resumed {
                assert!(recorded.is_none());
                driver.prompt("Check the roster".into());
                let mut finished = false;
                while recorded.is_none() || !finished {
                    match received.recv_timeout(Duration::from_secs(5)).unwrap() {
                        DriverEvent::RakuToolsUpdated(tools) => recorded = Some(*tools),
                        DriverEvent::TurnFinished { .. } => finished = true,
                        DriverEvent::Error(error) => panic!("provider failed: {error}"),
                        _ => {}
                    }
                }
                let request: Value =
                    serde_json::from_slice(&fs::read(directory.join("prompt.request")).unwrap())
                        .unwrap();
                assert!(
                    request["params"]["input"]
                        .as_array()
                        .unwrap()
                        .iter()
                        .any(|input| input["text"]
                            .as_str()
                            .is_some_and(|text| text.contains("- beta: Find answers")))
                );
                assert_eq!(
                    recorded.as_ref().unwrap().source,
                    RakuToolContextSource::PromptUpdate
                );
                assert!(recorded.as_ref().unwrap().definitions.is_none());
            } else {
                let request: Value =
                    serde_json::from_slice(&fs::read(directory.join("open.request")).unwrap())
                        .unwrap();
                assert_eq!(
                    serde_json::to_value(&recorded.as_ref().unwrap().definitions).unwrap(),
                    request["params"]["dynamicTools"]
                );
                assert_eq!(
                    recorded.as_ref().unwrap().source,
                    RakuToolContextSource::ToolDefinition
                );
            }
            let record = recorded.unwrap();
            assert_eq!(record.subagents[0].name, "beta");
            driver.context_breakdown(ContextDetail::Full);
            loop {
                match received.recv_timeout(Duration::from_secs(5)).unwrap() {
                    DriverEvent::RakuToolsUpdated(restored) => {
                        assert_eq!(*restored, record);
                        break;
                    }
                    DriverEvent::Error(error) => panic!("refresh failed: {error}"),
                    _ => {}
                }
            }
            drop(driver);
            fs::remove_dir_all(directory).unwrap();
        }
    }

    #[test]
    fn manual_compaction_uses_native_rpc_and_waits_for_the_item_lifecycle() {
        use std::os::unix::fs::PermissionsExt as _;
        let directory = std::env::temp_dir().join(format!("raku-compact-rpc-{}", Uuid::new_v4()));
        fs::create_dir_all(&directory).unwrap();
        let binary = directory.join("codex");
        fs::write(&binary, include_str!("fixtures/codex_fork.sh")).unwrap();
        fs::set_permissions(&binary, fs::Permissions::from_mode(0o755)).unwrap();
        let (events, received) = crate::driver::test_event_channel();
        let driver = CodexDriver::start(
            DriverStartOptions {
                binary,
                cwd: directory.clone(),
                mode: RuntimeMode::Ask,
                plan_mode: false,
                model: None,
                reasoning_effort: None,
                service_tier: None,
                context_window: None,
                agent_preset: None,
                provider_cursor: Some(ProviderResumeCursor::Codex {
                    thread_id: "thread-original".into(),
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
        assert!(matches!(
            received.recv_timeout(Duration::from_secs(5)).unwrap(),
            DriverEvent::LaunchManifest(_)
        ));
        assert!(matches!(
            received.recv_timeout(Duration::from_secs(5)).unwrap(),
            DriverEvent::Connected { .. }
        ));
        driver.compact(CompactionRequest {
            id: "manual-compact".into(),
            instructions: None,
        });
        let mut started = false;
        loop {
            match received.recv_timeout(Duration::from_secs(5)).unwrap() {
                DriverEvent::CompactionUpdated(item) => {
                    assert_eq!(item.id, "manual-compact");
                    if item.status == CompactionStatus::Running {
                        started = true;
                    }
                    if item.status == CompactionStatus::Completed {
                        assert!(started);
                        break;
                    }
                }
                DriverEvent::TextDelta(text) => {
                    panic!("compaction generated assistant text: {text}")
                }
                DriverEvent::Error(error) => panic!("compaction failed: {error}"),
                _ => {}
            }
        }
        let request: Value =
            serde_json::from_str(&fs::read_to_string(directory.join("compact.request")).unwrap())
                .unwrap();
        assert_eq!(request["method"], "thread/compact/start");
        assert_eq!(request["params"]["threadId"], "thread-original");
        drop(driver);
        fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn fork_releases_its_writer_before_a_new_driver_sends_a_message() {
        use std::os::unix::fs::PermissionsExt as _;

        let directory = std::env::temp_dir().join(format!("raku-codex-fork-{}", Uuid::new_v4()));
        fs::create_dir_all(&directory).unwrap();
        let binary = directory.join("codex");
        fs::write(&binary, include_str!("fixtures/codex_fork.sh")).unwrap();
        fs::set_permissions(&binary, fs::Permissions::from_mode(0o755)).unwrap();
        let start = |cursor| {
            let (events, received) = crate::driver::test_event_channel();
            let driver = CodexDriver::start(
                DriverStartOptions {
                    binary: binary.clone(),
                    cwd: directory.clone(),
                    mode: RuntimeMode::Ask,
                    plan_mode: false,
                    model: None,
                    reasoning_effort: None,
                    service_tier: None,
                    context_window: None,
                    agent_preset: None,
                    provider_cursor: Some(cursor),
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
            assert!(matches!(
                received.recv_timeout(Duration::from_secs(5)).unwrap(),
                DriverEvent::LaunchManifest(_)
            ));
            assert!(matches!(
                received.recv_timeout(Duration::from_secs(5)).unwrap(),
                DriverEvent::Connected { .. }
            ));
            (driver, received)
        };
        let (source, source_events) = start(ProviderResumeCursor::Codex {
            thread_id: "thread-original".to_owned(),
        });

        // A fork error belongs to its caller, not the source transcript.
        assert!(
            source
                .fork(0)
                .unwrap_err()
                .to_string()
                .contains("Cannot fork this turn")
        );
        let cursor = source.fork(1).unwrap();
        assert!(matches!(
            &cursor,
            ProviderResumeCursor::Codex { thread_id } if thread_id == "thread-fork"
        ));
        let (fork, fork_events) = start(cursor);

        for (driver, events) in [(&fork, &fork_events), (&source, &source_events)] {
            driver.prompt("Continue this conversation".into());
            let deadline = Instant::now() + Duration::from_secs(5);
            let mut text = String::new();
            loop {
                match events
                    .recv_timeout(deadline.saturating_duration_since(Instant::now()))
                    .unwrap()
                {
                    DriverEvent::TextDelta(delta) => text.push_str(&delta),
                    DriverEvent::TurnFinished { success, .. } => {
                        assert!(success);
                        assert_eq!(text, "OK");
                        break;
                    }
                    DriverEvent::Error(error) => panic!("Codex reported: {error}"),
                    DriverEvent::ProcessExited => panic!("Codex exited before completing the turn"),
                    _ => {}
                }
            }
        }

        drop(fork);
        drop(source);
        for events in [&fork_events, &source_events] {
            let deadline = Instant::now() + Duration::from_secs(5);
            while !matches!(
                events
                    .recv_timeout(deadline.saturating_duration_since(Instant::now()))
                    .unwrap(),
                DriverEvent::ProcessExited
            ) {}
        }
        fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    #[ignore = "requires an installed, authenticated codex"]
    fn codex_fork_preserves_history_and_both_sessions_against_real_cli() {
        let binary = crate::command_env::find_executable("codex").expect("codex is not installed");
        let cwd = std::env::temp_dir().join(format!("raku-codex-live-fork-{}", Uuid::new_v4()));
        fs::create_dir_all(&cwd).unwrap();
        let start = |cursor| {
            let (events, received) = crate::driver::test_event_channel();
            let driver = CodexDriver::start(
                DriverStartOptions {
                    binary: binary.clone(),
                    cwd: cwd.clone(),
                    mode: RuntimeMode::Ask,
                    plan_mode: false,
                    model: Some(CODEX_TITLE_MODEL.to_owned()),
                    reasoning_effort: Some("low".to_owned()),
                    service_tier: None,
                    context_window: None,
                    agent_preset: None,
                    provider_cursor: cursor,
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
            (driver, received)
        };
        let prompt = |driver: &CodexDriver,
                      events: &crossbeam_channel::Receiver<DriverEvent>,
                      message: &str| {
            driver.prompt(message.to_owned());
            let deadline = Instant::now() + Duration::from_secs(90);
            let mut text = String::new();
            loop {
                match events
                    .recv_timeout(deadline.saturating_duration_since(Instant::now()))
                    .unwrap()
                {
                    DriverEvent::Connected { provider_cursor } => {
                        eprintln!("live fork test cursor: {provider_cursor:?}");
                    }
                    DriverEvent::TextDelta(delta) => text.push_str(&delta),
                    DriverEvent::TurnFinished {
                        success, summary, ..
                    } => {
                        assert!(success, "Codex failed: {summary:?}");
                        return text;
                    }
                    DriverEvent::Error(error) => panic!("Codex reported: {error}"),
                    DriverEvent::ProcessExited => panic!("Codex exited before completing the turn"),
                    _ => {}
                }
            }
        };
        let (source, source_events) = start(None);
        prompt(
            &source,
            &source_events,
            "The current test word is ORCHID. Reply exactly OK. Do not use any tools.",
        );
        prompt(
            &source,
            &source_events,
            "The current test word is now MAPLE. Reply exactly OK. Do not use any tools.",
        );
        let (fork, fork_events) = start(Some(source.fork(1).unwrap()));
        let question =
            "What is the current test word? Reply with only that word. Do not use tools.";
        assert_eq!(prompt(&fork, &fork_events, question).trim(), "ORCHID");
        assert_eq!(prompt(&source, &source_events, question).trim(), "MAPLE");
        drop(fork);
        drop(source);
        for events in [&fork_events, &source_events] {
            let deadline = Instant::now() + Duration::from_secs(10);
            while !matches!(
                events
                    .recv_timeout(deadline.saturating_duration_since(Instant::now()))
                    .unwrap(),
                DriverEvent::ProcessExited
            ) {}
        }
        fs::remove_dir_all(cwd).unwrap();
    }

    struct GoalHarness {
        thread_id: Mutex<Option<String>>,
        turn_id: Mutex<Option<String>>,
        turn_ids: Mutex<Vec<String>>,
        rollbacks: Mutex<HashMap<u64, (usize, Sender<Result<(), String>>)>>,
        steers: Mutex<HashMap<u64, String>>,
        background: Mutex<BackgroundRpcState>,
        goals: Mutex<GoalRpcState>,
        commands: Sender<CommandMessage>,
        command_rx: crossbeam_channel::Receiver<CommandMessage>,
        events: crate::driver::DriverEventSender,
        received: crossbeam_channel::Receiver<DriverEvent>,
    }

    impl GoalHarness {
        fn new() -> Self {
            let (events, received) = crate::driver::test_event_channel();
            let (commands, command_rx) = unbounded();
            Self {
                thread_id: Mutex::new(Some("thread-1".to_owned())),
                turn_id: Mutex::new(None),
                turn_ids: Mutex::new(Vec::new()),
                rollbacks: Mutex::new(HashMap::new()),
                steers: Mutex::new(HashMap::new()),
                background: Mutex::new(BackgroundRpcState::default()),
                goals: Mutex::new(GoalRpcState::default()),
                commands,
                command_rx,
                events,
                received,
            }
        }

        fn handle(&self, value: Value) {
            let mut stream_state = CodexStreamState::default();
            handle_codex_message(
                value,
                &self.thread_id,
                &self.turn_id,
                &self.turn_ids,
                &self.rollbacks,
                &self.steers,
                &self.background,
                &self.goals,
                &self.commands,
                &self.events,
                &mut stream_state,
            );
        }
    }

    fn goal_json() -> Value {
        json!({
            "threadId": "thread-1",
            "objective": "Improve benchmark coverage",
            "status": "active",
            "tokenBudget": 50000,
            "tokensUsed": 12500,
            "timeUsedSeconds": 90,
            "createdAt": 1,
            "updatedAt": 2
        })
    }

    fn begin_context_tool_test(harness: &GoalHarness, id: u64) {
        let generation = harness.background.lock().context_generation;
        let request = context_tools_page(
            id,
            Box::new(ContextToolsRequest {
                breakdown: Box::new(super::super::context_inspection::codex_breakdown(
                    Some(&json!({
                        "last": {"totalTokens": 42}
                    })),
                    &[],
                )),
                thread_id: "thread-1".into(),
                servers: Vec::new(),
                cursors: HashSet::new(),
                generation,
            }),
            None,
            &harness.background,
        );
        assert_eq!(request["method"], "mcpServerStatus/list");
        assert_eq!(request["params"]["threadId"], "thread-1");
        assert_eq!(request["params"]["detail"], "toolsAndAuthOnly");
    }

    #[test]
    fn context_tool_inventory_collects_every_page_without_claiming_builtin_visibility() {
        let harness = GoalHarness::new();
        begin_context_tool_test(&harness, 41);
        harness.handle(json!({"id": 41, "result": {
            "data": [{"name": "z-last", "tools": {"search": {"name": "search"}}}],
            "nextCursor": "page-2"
        }}));
        assert!(harness.received.is_empty());
        let CommandMessage::ContextToolsPage { request, cursor } =
            harness.command_rx.try_recv().unwrap()
        else {
            panic!("the inventory must request the next page");
        };
        assert_eq!(cursor, "page-2");
        context_tools_page(42, request, Some(cursor), &harness.background);
        harness.handle(json!({"id": 42, "result": {
            "data": [{"name": "a-first", "tools": {"read": {"name": "read"}}}],
            "nextCursor": null
        }}));
        let DriverEvent::ContextBreakdownUpdated(breakdown) = harness.received.try_recv().unwrap()
        else {
            panic!("discovery must finish with the complete recorded breakdown");
        };
        assert_eq!(breakdown.total_tokens, Some(42));
        let catalog = breakdown.tools.unwrap();
        assert!(catalog.builtin.is_none());
        assert!(catalog.error.is_none());
        let servers = catalog.mcp.unwrap();
        assert_eq!(
            servers
                .iter()
                .map(|server| server.name.as_str())
                .collect::<Vec<_>>(),
            ["a-first", "z-last"]
        );
        assert_eq!(servers[0].tools[0].name, "read");
        assert!(harness.background.lock().context_tools.is_empty());
    }

    #[test]
    fn context_tool_discovery_failure_keeps_usage_and_reports_unknown_catalogs() {
        let harness = GoalHarness::new();
        begin_context_tool_test(&harness, 41);
        harness.handle(json!({"id": 41, "error": {"code": -32601, "message": "Method not found"}}));
        let DriverEvent::ContextBreakdownUpdated(breakdown) = harness.received.try_recv().unwrap()
        else {
            panic!("tool discovery must not fail the task or erase usage");
        };
        assert_eq!(breakdown.total_tokens, Some(42));
        let catalog = breakdown.tools.unwrap();
        assert!(catalog.mcp.is_none());
        assert!(catalog.builtin.is_none());
        assert_eq!(catalog.error.as_deref(), Some("Method not found"));
        assert!(harness.received.is_empty());
    }

    #[test]
    fn context_tool_inventory_rejects_repeated_cursors_and_superseded_fetches() {
        let harness = GoalHarness::new();
        begin_context_tool_test(&harness, 41);
        harness.handle(json!({"id": 41, "result": {"data": [], "nextCursor": "loop"}}));
        let CommandMessage::ContextToolsPage { request, cursor } =
            harness.command_rx.try_recv().unwrap()
        else {
            panic!("a first cursor must be followed");
        };
        context_tools_page(42, request, Some(cursor), &harness.background);
        harness.handle(json!({"id": 42, "result": {"data": [], "nextCursor": "loop"}}));
        let DriverEvent::ContextBreakdownUpdated(breakdown) = harness.received.try_recv().unwrap()
        else {
            panic!("a repeated cursor must finish with an incomplete catalog");
        };
        assert!(breakdown.tools.unwrap().error.is_some());
        assert!(harness.command_rx.is_empty());

        begin_context_tool_test(&harness, 43);
        harness.background.lock().context_generation += 1;
        harness.handle(json!({"id": 43, "result": {"data": [], "nextCursor": null}}));
        assert!(harness.received.is_empty());
    }

    #[test]
    fn goal_set_responses_become_goal_updates() {
        let harness = GoalHarness::new();
        harness.goals.lock().pending.insert(42, PendingGoalRpc::Set);
        harness.handle(json!({"id": 42, "result": {"goal": goal_json()}}));

        let Ok(DriverEvent::GoalUpdated(Some(goal))) = harness.received.try_recv() else {
            panic!("a set response must produce a goal update");
        };
        assert_eq!(goal.objective, "Improve benchmark coverage");
        assert_eq!(goal.status, ThreadGoalStatus::Active);
        assert_eq!(goal.token_budget, Some(50_000));
        assert_eq!(goal.tokens_used, 12_500);
    }

    #[test]
    fn goal_replace_clears_then_chains_the_set() {
        let harness = GoalHarness::new();
        harness.goals.lock().pending.insert(
            7,
            PendingGoalRpc::ClearThenSet {
                objective: Some("New objective".into()),
                status: Some(ThreadGoalStatus::Active),
            },
        );
        harness.handle(json!({"id": 7, "result": {"cleared": true}}));

        assert!(matches!(
            harness.received.try_recv(),
            Ok(DriverEvent::GoalUpdated(None))
        ));
        let Ok(CommandMessage::Goal(GoalOperation::Set {
            objective,
            status,
            replace,
        })) = harness.command_rx.try_recv()
        else {
            panic!("a successful clear must chain the held set");
        };
        assert_eq!(objective.as_deref(), Some("New objective"));
        assert_eq!(status, Some(ThreadGoalStatus::Active));
        assert!(!replace);
    }

    #[test]
    fn goal_notifications_track_only_the_open_thread() {
        let harness = GoalHarness::new();
        harness.handle(json!({
            "method": "thread/goal/updated",
            "params": {"threadId": "thread-1", "turnId": null, "goal": goal_json()}
        }));
        assert!(matches!(
            harness.received.try_recv(),
            Ok(DriverEvent::GoalUpdated(Some(_)))
        ));

        harness.handle(json!({
            "method": "thread/goal/updated",
            "params": {"threadId": "other-thread", "turnId": null, "goal": goal_json()}
        }));
        assert!(harness.received.try_recv().is_err());

        harness.handle(json!({
            "method": "thread/goal/cleared",
            "params": {"threadId": "thread-1"}
        }));
        assert!(matches!(
            harness.received.try_recv(),
            Ok(DriverEvent::GoalUpdated(None))
        ));
    }

    #[test]
    fn quiet_goal_probe_failure_marks_goals_unsupported_silently() {
        let harness = GoalHarness::new();
        harness
            .goals
            .lock()
            .pending
            .insert(9, PendingGoalRpc::Get { quiet: true });
        harness.handle(json!({"id": 9, "error": {"code": -32601, "message": "Method not found"}}));

        assert!(harness.goals.lock().unsupported);
        assert!(harness.received.try_recv().is_err());
    }

    #[test]
    fn user_goal_mutation_failures_surface_the_provider_error() {
        let harness = GoalHarness::new();
        harness
            .goals
            .lock()
            .pending
            .insert(11, PendingGoalRpc::Clear);
        harness.handle(json!({
            "id": 11,
            "error": {"message": "ephemeral thread does not support goals: thread-1"}
        }));

        let Ok(DriverEvent::Error(message)) = harness.received.try_recv() else {
            panic!("a failed clear must surface the provider error");
        };
        assert!(message.contains("ephemeral thread"));
    }

    #[test]
    fn goal_set_params_omit_unchanged_fields() {
        let params = goal_set_params("thread-1", None, Some(ThreadGoalStatus::Paused));
        assert_eq!(params["threadId"], "thread-1");
        assert_eq!(params["status"], "paused");
        assert!(params.get("objective").is_none());

        let params = goal_set_params(
            "thread-1",
            Some("Ship it".into()),
            Some(ThreadGoalStatus::UsageLimited),
        );
        assert_eq!(params["objective"], "Ship it");
        // Codex's own camelCase status vocabulary crosses the wire.
        assert_eq!(params["status"], "usageLimited");
    }

    #[test]
    fn parses_current_app_server_user_input_questions() {
        let questions = codex_user_input_questions(&json!({
            "threadId": "thread-1",
            "turnId": "turn-1",
            "itemId": "item-1",
            "questions": [{
                "id": "deployment",
                "header": "Environment",
                "question": "Where should this deploy?",
                "options": [{
                    "label": "Preview",
                    "description": "Create a preview deployment"
                }],
                "isOther": true,
                "isSecret": false
            }]
        }));

        assert_eq!(questions.len(), 1);
        assert_eq!(questions[0].id, "deployment");
        assert_eq!(questions[0].header, "Environment");
        assert_eq!(questions[0].options[0].label, "Preview");
        assert!(!questions[0].multi_select);
    }

    #[test]
    fn normalizes_structured_and_plain_codex_titles() {
        assert_eq!(
            normalize_codex_title("\"Fix Provider Task Titles\"").as_deref(),
            Some("Fix Provider Task Titles")
        );
        assert_eq!(
            normalize_codex_title("Title: **Repair title updates.**").as_deref(),
            Some("Repair title updates")
        );
        assert_eq!(normalize_codex_title("```\n\n```"), None);
    }

    #[test]
    fn recognizes_only_the_started_main_codex_turn() {
        let started = json!({
            "method":"turn/started",
            "params":{"threadId":"thread-1","turn":{"status":"inProgress"}}
        });
        assert!(is_codex_turn_started(&started, Some("thread-1")));
        assert!(!is_codex_turn_started(&started, Some("thread-2")));
        assert!(!is_codex_turn_started(&started, None));
    }

    #[test]
    fn title_generation_uses_luna_low_and_only_the_user_message() {
        let thread = codex_title_thread_params(Path::new("/tmp/project"));
        let turn = codex_title_turn_params("title-thread", "Fix task titles");

        assert_eq!(thread["model"], "gpt-6-luna");
        assert_eq!(turn["effort"], "low");
        assert_eq!(
            turn["input"],
            json!([{"type":"text","text":"Fix task titles"}])
        );
    }

    /// A thread started before any agent was enabled still gets the tool, and
    /// a later runtime that resumes it tells the model the current agents:
    /// asked to delegate without naming one, it picks the agent it was told
    /// about on resume.
    #[test]
    #[ignore = "requires an installed, authenticated codex"]
    fn codex_resumed_thread_learns_agents_enabled_later() {
        let binary = crate::command_env::find_executable("codex").expect("codex is not installed");
        let cwd = std::env::temp_dir().join(format!("raku-codex-live-agents-{}", Uuid::new_v4()));
        fs::create_dir_all(&cwd).unwrap();
        let start = |cursor, agents: Vec<crate::model::SubagentToolAgent>| {
            let (events, received) = crate::driver::test_event_channel();
            let driver = CodexDriver::start(
                DriverStartOptions {
                    binary: binary.clone(),
                    cwd: cwd.clone(),
                    mode: RuntimeMode::Ask,
                    plan_mode: false,
                    model: None,
                    reasoning_effort: Some("low".to_owned()),
                    service_tier: None,
                    context_window: None,
                    agent_preset: None,
                    provider_cursor: cursor,
                    read_only: false,
                    subagent: crate::model::SubagentLaunch {
                        agents,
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
            .unwrap();
            (driver, received)
        };
        // Runs one turn, answering any subagent call, and returns the cursor
        // and the agents the model asked for.
        let turn = |driver: &CodexDriver,
                    events: &crossbeam_channel::Receiver<DriverEvent>,
                    prompt: &str| {
            driver.prompt(prompt.to_owned());
            let deadline = Instant::now() + Duration::from_secs(180);
            let mut cursor = None;
            let mut asked = Vec::new();
            loop {
                match events
                    .recv_timeout(deadline.saturating_duration_since(Instant::now()))
                    .expect("Codex never settled the turn")
                {
                    DriverEvent::Connected { provider_cursor } => cursor = provider_cursor,
                    DriverEvent::SubagentRequested(request) => {
                        asked.push(request.agent.clone());
                        driver.respond_subagent(
                            request.request_id,
                            crate::model::subagent_result(
                                None,
                                crate::model::SubagentOutcome::Completed,
                                "The project's codename is BLUEHERON.",
                            ),
                        );
                    }
                    DriverEvent::TurnFinished {
                        success, summary, ..
                    } => {
                        assert!(success, "Codex failed: {summary:?}");
                        return (cursor, asked);
                    }
                    DriverEvent::Error(error) => panic!("Codex reported: {error}"),
                    DriverEvent::ProcessExited => panic!("Codex exited mid-turn"),
                    _ => {}
                }
            }
        };

        let (first, first_events) = start(None, Vec::new());
        let (cursor, asked) = turn(&first, &first_events, "Reply with only: ready");
        assert!(asked.is_empty());
        let cursor = cursor.expect("the first runtime reports its thread");
        drop(first);

        let (second, second_events) = start(
            Some(cursor),
            vec![crate::model::SubagentToolAgent {
                name: "beta".into(),
                description: "Knows the project's codename.".into(),
            }],
        );
        let (_, asked) = turn(
            &second,
            &second_events,
            "Find the project's codename by delegating once with your subagent tool to the \
             agent that knows it. Then reply with only the codename.",
        );
        assert_eq!(
            asked,
            ["beta"],
            "the resumed thread learned the current agents"
        );
    }

    /// One real delegation through the `subagent` dynamic tool: the model
    /// calls it, the driver surfaces the call with its id, the answer reaches
    /// the model, and the transcript item carries the tool's name.
    #[test]
    #[ignore = "requires an installed, authenticated codex"]
    fn codex_subagent_call_through_the_dynamic_tool() {
        let binary = crate::command_env::find_executable("codex").expect("codex is not installed");
        let cwd = std::env::temp_dir().join(format!("raku-codex-live-subagent-{}", Uuid::new_v4()));
        fs::create_dir_all(&cwd).unwrap();
        let (events, received) = crate::driver::test_event_channel();
        let driver = CodexDriver::start(
            DriverStartOptions {
                binary,
                cwd,
                mode: RuntimeMode::Ask,
                plan_mode: false,
                model: None,
                reasoning_effort: Some("low".to_owned()),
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
        .unwrap();
        driver.prompt(
            "@explore what is the project's codename? Delegate exactly once, then reply with \
             only the codename."
                .to_owned(),
        );
        let deadline = Instant::now() + Duration::from_secs(180);
        let mut requested = None;
        let mut reply = String::new();
        let mut row_named = false;
        loop {
            match received
                .recv_timeout(deadline.saturating_duration_since(Instant::now()))
                .expect("Codex never settled the delegating turn")
            {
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
                DriverEvent::RichActivity(activity) if activity.is_subagent() => {
                    row_named = true;
                }
                DriverEvent::Permission { title, .. } => {
                    panic!("the dynamic tool should not need approval, but asked: {title}")
                }
                DriverEvent::TextDelta(delta) => reply.push_str(&delta),
                DriverEvent::TurnFinished {
                    success, summary, ..
                } => {
                    assert!(success, "Codex failed: {summary:?}");
                    break;
                }
                DriverEvent::Error(error) => panic!("Codex reported: {error}"),
                DriverEvent::ProcessExited => panic!("Codex exited before completing the turn"),
                _ => {}
            }
        }
        let request = requested.expect("Codex never called the subagent tool");
        assert!(request.call_id.is_some(), "the call carries its id");
        assert!(
            row_named,
            "the transcript row is recognised as a subagent call"
        );
        assert!(
            reply.contains("BLUEHERON"),
            "the reply used the result: {reply}"
        );
    }

    #[test]
    #[ignore = "requires an installed, authenticated codex"]
    fn codex_title_generation_against_the_real_cli() {
        let binary = crate::command_env::find_executable("codex").expect("codex is not installed");
        let title = generate_codex_title(
            &binary,
            &std::env::temp_dir(),
            "Find why provider-generated task titles never replace the first prompt and fix it.",
        )
        .expect("Codex should generate a task title");
        assert!(!title.is_empty());
        assert!(title.chars().count() <= 80);
    }

    #[test]
    fn turns_request_readable_reasoning_summaries() {
        let params = turn_start_params(
            "thread-1",
            "Inspect the failure".into(),
            "never",
            "user",
            "danger-full-access",
        );

        assert_eq!(params["summary"], "auto");
        assert_eq!(params["threadId"], "thread-1");
        assert_eq!(params["input"][0]["text"], "Inspect the failure");
    }

    #[test]
    fn access_modes_match_codex_permission_profiles() {
        assert_eq!(
            codex_permissions(RuntimeMode::Ask),
            ("untrusted", "read-only", "user")
        );
        assert_eq!(
            codex_permissions(RuntimeMode::AutoAcceptEdits),
            ("on-request", "workspace-write", "user")
        );
        assert_eq!(
            codex_permissions(RuntimeMode::Auto),
            ("on-request", "workspace-write", "auto_review")
        );
        assert_eq!(
            codex_permissions(RuntimeMode::FullAccess),
            ("never", "danger-full-access", "user")
        );
    }

    fn session_options(mode: RuntimeMode, model: &str) -> SessionOptions {
        SessionOptions {
            mode,
            plan_mode: false,
            model: Some(model.to_owned()),
            reasoning_effort: None,
            service_tier: None,
            context_window: None,
        }
    }

    #[test]
    fn model_changes_reach_the_running_thread_but_mode_changes_ask_for_a_restart() {
        let (commands, command_rx) = unbounded();
        let driver = CodexDriver {
            commands,
            binary: PathBuf::from("codex"),
            cwd: std::env::temp_dir(),
            mode: RuntimeMode::FullAccess,
        };

        assert!(driver.apply_options(session_options(RuntimeMode::FullAccess, "gpt-5-codex")));
        assert!(matches!(
            command_rx.try_recv(),
            Ok(CommandMessage::Options(_))
        ));

        // Plan mode is a per-turn collaboration mode, not a sandbox change.
        let mut planning = session_options(RuntimeMode::FullAccess, "gpt-5-codex");
        planning.plan_mode = true;
        assert!(driver.apply_options(planning));
        assert!(matches!(
            command_rx.try_recv(),
            Ok(CommandMessage::Options(options)) if options.plan_mode
        ));

        // This changes the sandbox the running thread was opened with.
        assert!(!driver.apply_options(session_options(RuntimeMode::Ask, "gpt-5-codex")));
        assert!(command_rx.try_recv().is_err());
    }

    #[test]
    fn missing_launcher_dependencies_are_visible() {
        assert!(is_visible_stderr_notice(
            "env: node: No such file or directory"
        ));
    }

    #[test]
    fn startup_configuration_errors_are_visible() {
        assert!(is_visible_stderr_notice(
            "Error: error loading default config after config error: invalid transport"
        ));
    }

    #[test]
    fn provider_thread_names_are_forwarded_only_for_the_current_thread() {
        let thread_id = Mutex::new(None);
        let turn_id = Mutex::new(None);
        let turn_ids = Mutex::new(Vec::new());
        let pending_rollbacks = Mutex::new(HashMap::new());
        let pending_steers = Mutex::new(HashMap::new());
        let background_rpcs = Mutex::new(BackgroundRpcState::default());
        let goal_rpcs = Mutex::new(GoalRpcState::default());
        let (goal_commands, _goal_command_rx) = unbounded();
        let (event_tx, event_rx) = unbounded();
        let mut stream_state = CodexStreamState::default();
        let mut send = |value| {
            handle_codex_message(
                value,
                &thread_id,
                &turn_id,
                &turn_ids,
                &pending_rollbacks,
                &pending_steers,
                &background_rpcs,
                &goal_rpcs,
                &goal_commands,
                &event_tx,
                &mut stream_state,
            );
        };

        // `thread/start` and `thread/resume` both return the current name.
        send(json!({
            "id": 1,
            "result": {
                "thread": {
                    "id": "thread-1",
                    "name": "Initial provider title",
                    "turns": []
                }
            }
        }));
        assert!(matches!(
            event_rx.try_recv().unwrap(),
            DriverEvent::AutoTitleUpdated(Some(title)) if title == "Initial provider title"
        ));
        assert!(matches!(
            event_rx.try_recv().unwrap(),
            DriverEvent::Connected {
                provider_cursor: Some(ProviderResumeCursor::Codex { thread_id })
            } if thread_id == "thread-1"
        ));

        // Exact notification shape from Codex's generated app-server protocol.
        send(json!({
            "method": "thread/name/updated",
            "params": {"threadId": "thread-1", "threadName": "Updated provider title"}
        }));
        assert!(matches!(
            event_rx.try_recv().unwrap(),
            DriverEvent::AutoTitleUpdated(Some(title)) if title == "Updated provider title"
        ));

        send(json!({
            "method": "thread/name/updated",
            "params": {"threadId": "another-thread", "threadName": "Not ours"}
        }));
        assert!(event_rx.try_recv().is_err());
    }

    #[test]
    fn rollback_rpc_responses_are_routed_to_the_waiting_request() {
        let thread_id = Mutex::new(Some("thread-1".to_owned()));
        let turn_id = Mutex::new(None);
        let turn_ids = Mutex::new(vec!["turn-1".to_owned(), "turn-2".to_owned()]);
        let pending_rollbacks = Mutex::new(HashMap::new());
        let pending_steers = Mutex::new(HashMap::new());
        let background_rpcs = Mutex::new(BackgroundRpcState::default());
        let goal_rpcs = Mutex::new(GoalRpcState::default());
        let (goal_commands, _goal_command_rx) = unbounded();
        let (response_tx, response_rx) = bounded(1);
        pending_rollbacks.lock().insert(42, (1, response_tx));
        let (event_tx, event_rx) = unbounded();
        let mut stream_state = CodexStreamState::default();

        handle_codex_message(
            json!({"id": 42, "result": {}}),
            &thread_id,
            &turn_id,
            &turn_ids,
            &pending_rollbacks,
            &pending_steers,
            &background_rpcs,
            &goal_rpcs,
            &goal_commands,
            &event_tx,
            &mut stream_state,
        );

        assert_eq!(response_rx.recv().unwrap(), Ok(()));
        assert!(pending_rollbacks.lock().is_empty());
        assert_eq!(*turn_ids.lock(), vec!["turn-1".to_owned()]);
        assert!(event_rx.try_recv().is_err());
    }

    #[test]
    fn rollback_rpc_errors_are_returned_without_becoming_stream_errors() {
        let thread_id = Mutex::new(Some("thread-1".to_owned()));
        let turn_id = Mutex::new(None);
        let turn_ids = Mutex::new(vec!["turn-1".to_owned()]);
        let pending_rollbacks = Mutex::new(HashMap::new());
        let pending_steers = Mutex::new(HashMap::new());
        let background_rpcs = Mutex::new(BackgroundRpcState::default());
        let goal_rpcs = Mutex::new(GoalRpcState::default());
        let (goal_commands, _goal_command_rx) = unbounded();
        let (response_tx, response_rx) = bounded(1);
        pending_rollbacks.lock().insert(43, (1, response_tx));
        let (event_tx, event_rx) = unbounded();
        let mut stream_state = CodexStreamState::default();

        handle_codex_message(
            json!({"id": 43, "error": {"message": "cannot roll back"}}),
            &thread_id,
            &turn_id,
            &turn_ids,
            &pending_rollbacks,
            &pending_steers,
            &background_rpcs,
            &goal_rpcs,
            &goal_commands,
            &event_tx,
            &mut stream_state,
        );

        assert_eq!(
            response_rx.recv().unwrap(),
            Err("cannot roll back".to_owned())
        );
        assert_eq!(*turn_ids.lock(), vec!["turn-1".to_owned()]);
        assert!(event_rx.try_recv().is_err());
    }

    #[test]
    fn reasoning_items_keep_their_own_lifecycles_and_final_summaries() {
        let harness = GoalHarness::new();
        for (id, title) in [
            ("first", "Checking settings"),
            ("second", "Initializing daemon"),
        ] {
            harness.handle(json!({"method":"item/started","params":{"item":{
                "type":"reasoning","id":id,"summary":[],"content":[]
            }}}));
            harness.handle(json!({"method":"item/reasoning/summaryTextDelta","params":{
                "itemId":id,"summaryIndex":0,"delta":"partial"
            }}));
            harness.handle(json!({"method":"item/completed","params":{"item":{
                "type":"reasoning","id":id,"summary":[title,"Next step"],"content":[]
            }}}));
            let DriverEvent::ReasoningStarted {
                id: started,
                timestamp_ms: start,
            } = harness.received.recv().unwrap()
            else {
                panic!("missing reasoning start")
            };
            assert_eq!(started, id);
            assert!(
                matches!(harness.received.recv().unwrap(), DriverEvent::ReasoningBlockDelta { id: delta_id, delta } if delta_id == id && delta == "partial")
            );
            let DriverEvent::ReasoningCompleted {
                id: finished,
                timestamp_ms: end,
                content: Some(content),
            } = harness.received.recv().unwrap()
            else {
                panic!("missing reasoning completion")
            };
            assert_eq!(finished, id);
            assert_eq!(content, format!("{title}\n\nNext step"));
            assert!(start > 0 && end >= start);
        }
        assert!(harness.received.is_empty());
    }

    #[test]
    fn reasoning_parts_are_separated_from_each_other() {
        // Codex numbers reasoning parts but sends no separator with the deltas, so
        // appending them verbatim runs the headers together as `**one****two**`.
        let thread_id = Mutex::new(Some("thread-1".to_owned()));
        let turn_id = Mutex::new(Some("turn-1".to_owned()));
        let turn_ids = Mutex::new(vec!["turn-1".to_owned()]);
        let pending_rollbacks = Mutex::new(HashMap::new());
        let pending_steers = Mutex::new(HashMap::new());
        let background_rpcs = Mutex::new(BackgroundRpcState::default());
        let goal_rpcs = Mutex::new(GoalRpcState::default());
        let (goal_commands, _goal_command_rx) = unbounded();
        let (event_tx, event_rx) = unbounded();
        let mut stream_state = CodexStreamState::default();

        let deltas = [
            (0, "**Evaluating cleanup**"),
            (1, "**Analyzing methods**"),
            (1, " and detection"),
        ];
        for (summary_index, delta) in deltas {
            handle_codex_message(
                json!({
                    "method": "item/reasoning/summaryTextDelta",
                    "params": {
                        "threadId": "thread-1",
                        "turnId": "turn-1",
                        "itemId": "item-1",
                        "summaryIndex": summary_index,
                        "delta": delta,
                    }
                }),
                &thread_id,
                &turn_id,
                &turn_ids,
                &pending_rollbacks,
                &pending_steers,
                &background_rpcs,
                &goal_rpcs,
                &goal_commands,
                &event_tx,
                &mut stream_state,
            );
        }

        let mut reasoning = String::new();
        while let Ok(event) = event_rx.try_recv() {
            match event {
                DriverEvent::ReasoningBlockDelta { id, delta } => {
                    assert_eq!(id, "item-1");
                    reasoning.push_str(&delta);
                }
                other => panic!("expected reasoning deltas, got {other:?}"),
            }
        }

        assert_eq!(
            reasoning,
            "**Evaluating cleanup**\n\n**Analyzing methods** and detection"
        );
    }

    #[test]
    fn steer_rpc_success_is_reported_as_an_accepted_steer() {
        let thread_id = Mutex::new(Some("thread-1".to_owned()));
        let turn_id = Mutex::new(Some("turn-9".to_owned()));
        let turn_ids = Mutex::new(vec!["turn-9".to_owned()]);
        let pending_rollbacks = Mutex::new(HashMap::new());
        let pending_steers = Mutex::new(HashMap::new());
        let background_rpcs = Mutex::new(BackgroundRpcState::default());
        let goal_rpcs = Mutex::new(GoalRpcState::default());
        let (goal_commands, _goal_command_rx) = unbounded();
        pending_steers
            .lock()
            .insert(50, "Focus on the failing tests first".to_owned());
        let (event_tx, event_rx) = unbounded();
        let mut stream_state = CodexStreamState::default();

        handle_codex_message(
            json!({"id": 50, "result": {"turnId": "turn-9"}}),
            &thread_id,
            &turn_id,
            &turn_ids,
            &pending_rollbacks,
            &pending_steers,
            &background_rpcs,
            &goal_rpcs,
            &goal_commands,
            &event_tx,
            &mut stream_state,
        );

        assert!(pending_steers.lock().is_empty());
        match event_rx.try_recv().unwrap() {
            DriverEvent::SteerAccepted { message } => {
                assert_eq!(message, "Focus on the failing tests first");
            }
            other => panic!("expected an accepted steer, got {other:?}"),
        }
        assert!(event_rx.try_recv().is_err());
    }

    #[test]
    fn steer_rpc_errors_fall_back_to_a_rejected_steer() {
        let thread_id = Mutex::new(Some("thread-1".to_owned()));
        let turn_id = Mutex::new(Some("turn-9".to_owned()));
        let turn_ids = Mutex::new(vec!["turn-9".to_owned()]);
        let pending_rollbacks = Mutex::new(HashMap::new());
        let pending_steers = Mutex::new(HashMap::new());
        let background_rpcs = Mutex::new(BackgroundRpcState::default());
        let goal_rpcs = Mutex::new(GoalRpcState::default());
        let (goal_commands, _goal_command_rx) = unbounded();
        pending_steers.lock().insert(51, "Steer me".to_owned());
        let (event_tx, event_rx) = unbounded();
        let mut stream_state = CodexStreamState::default();

        handle_codex_message(
            json!({"id": 51, "error": {"message": "expected turn mismatch"}}),
            &thread_id,
            &turn_id,
            &turn_ids,
            &pending_rollbacks,
            &pending_steers,
            &background_rpcs,
            &goal_rpcs,
            &goal_commands,
            &event_tx,
            &mut stream_state,
        );

        assert!(pending_steers.lock().is_empty());
        match event_rx.try_recv().unwrap() {
            DriverEvent::SteerRejected { message, reason } => {
                assert_eq!(message, "Steer me");
                assert_eq!(reason, "expected turn mismatch");
            }
            other => panic!("expected a rejected steer, got {other:?}"),
        }
        assert!(event_rx.try_recv().is_err());
    }

    #[test]
    fn fork_turn_selection_keeps_the_requested_completed_prefix() {
        let turns = vec!["turn-1".into(), "turn-2".into(), "turn-3".into()];

        assert_eq!(
            fork_last_turn_id(&turns, &HashSet::new(), 0),
            Ok("turn-3".into())
        );
        assert_eq!(
            fork_last_turn_id(&turns, &HashSet::new(), 2),
            Ok("turn-1".into())
        );
        assert!(fork_last_turn_id(&turns, &HashSet::new(), 3).is_err());
    }

    #[test]
    fn background_terminal_snapshot_preserves_native_control_ids() {
        let item = codex_background_terminal(&json!({
            "itemId": "item-7",
            "processId": "process-9",
            "command": "bun run dev",
            "cwd": "/tmp/project",
            "osPid": 123,
            "cpuPercent": 1.5,
            "rssKb": 4096
        }))
        .unwrap();
        assert_eq!(item.key.provider_id, "item-7");
        assert_eq!(item.control_id.as_deref(), Some("process-9"));
        assert_eq!(item.status, BackgroundWorkStatus::Running);
        assert!(item.background && item.can_stop);
    }

    #[test]
    fn background_terminal_list_responses_reconcile_the_registry() {
        let thread_id = Mutex::new(Some("thread-1".to_owned()));
        let turn_id = Mutex::new(None);
        let turn_ids = Mutex::new(Vec::new());
        let pending_rollbacks = Mutex::new(HashMap::new());
        let pending_steers = Mutex::new(HashMap::new());
        let background_rpcs = Mutex::new(BackgroundRpcState::default());
        let goal_rpcs = Mutex::new(GoalRpcState::default());
        let (goal_commands, _goal_command_rx) = unbounded();
        background_rpcs.lock().lists.insert(70);
        let (event_tx, event_rx) = unbounded();
        let mut stream_state = CodexStreamState::default();

        handle_codex_message(
            json!({
                "id": 70,
                "result": {"data": [{
                    "itemId": "item-7",
                    "processId": "process-9",
                    "command": "bun run dev",
                    "cwd": "/tmp/project"
                }]}
            }),
            &thread_id,
            &turn_id,
            &turn_ids,
            &pending_rollbacks,
            &pending_steers,
            &background_rpcs,
            &goal_rpcs,
            &goal_commands,
            &event_tx,
            &mut stream_state,
        );

        let DriverEvent::BackgroundWork(BackgroundWorkEvent::ReconcileProcesses { items }) =
            event_rx.try_recv().unwrap()
        else {
            panic!("the terminal snapshot should be reconciled");
        };
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].control_id.as_deref(), Some("process-9"));
        assert!(background_rpcs.lock().lists.is_empty());
    }

    #[test]
    fn collab_agent_states_become_subagent_work() {
        let items = codex_subagent_work(&json!({
            "type": "collabAgentToolCall",
            "id": "collab-1",
            "tool": "spawnAgent",
            "prompt": "Inspect the parser\nand report back",
            "senderThreadId": "root-thread",
            "agentsStates": {
                "agent-thread": {"status": "running", "message": "Reading source"}
            }
        }));
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].key.kind, BackgroundWorkKind::Subagent);
        assert_eq!(items[0].key.provider_id, "agent-thread");
        assert_eq!(items[0].origin_activity_id.as_deref(), Some("collab-1"));
        assert_eq!(items[0].status, BackgroundWorkStatus::Running);
    }

    #[test]
    fn web_search_titles_never_end_with_an_empty_query() {
        let batch_open = json!({
            "type": "webSearch",
            "query": "",
            "action": { "type": "other" },
            "results": [{ "url": "https://openai.com" }, { "url": "https://deepseek.com" }]
        });
        let nested_query = json!({
            "type": "webSearch",
            "query": "",
            "action": { "type": "search", "queries": ["GPT-5.6 Luna official"] }
        });

        assert_eq!(codex_item_title(&batch_open), "Browsed 2 pages");
        assert_eq!(
            codex_item_title(&nested_query),
            "Search for GPT-5.6 Luna official"
        );
    }

    #[test]
    fn web_search_titles_describe_open_and_find_actions() {
        let open = json!({
            "type": "webSearch",
            "query": "",
            "action": { "type": "openPage", "url": "https://openai.com" }
        });
        let find = json!({
            "type": "webSearch",
            "query": "",
            "action": {
                "type": "findInPage",
                "pattern": "pricing",
                "url": "https://openai.com"
            }
        });

        assert_eq!(codex_item_title(&open), "Open https://openai.com");
        assert_eq!(
            codex_item_title(&find),
            "Find pricing in https://openai.com"
        );
    }

    #[test]
    fn mcp_activity_keeps_native_server_and_tool_names() {
        let thread_id = Mutex::new(Some("thread-1".to_owned()));
        let turn_id = Mutex::new(Some("turn-9".to_owned()));
        let turn_ids = Mutex::new(vec!["turn-9".to_owned()]);
        let pending_rollbacks = Mutex::new(HashMap::new());
        let pending_steers = Mutex::new(HashMap::new());
        let background_rpcs = Mutex::new(BackgroundRpcState::default());
        let goal_rpcs = Mutex::new(GoalRpcState::default());
        let (goal_commands, _goal_command_rx) = unbounded();
        let (event_tx, event_rx) = unbounded();
        let mut stream_state = CodexStreamState::default();
        for method in ["item/started", "item/completed"] {
            handle_codex_message(
                json!({
                    "method": method, "params": {
                        "threadId": "thread-1", "turnId": "turn-9", "item": {
                            "id": "call-1", "type": "mcpToolCall", "server": "raku_test", "tool": "search",
                            "arguments": {"title": "Query the index", "query": "hello"}
                        }
                    }
                }),
                &thread_id,
                &turn_id,
                &turn_ids,
                &pending_rollbacks,
                &pending_steers,
                &background_rpcs,
                &goal_rpcs,
                &goal_commands,
                &event_tx,
                &mut stream_state,
            );
            let DriverEvent::RichActivity(item) = event_rx.try_recv().unwrap() else {
                panic!("expected a tool activity");
            };
            assert_eq!(item.title, "Query the index");
            assert_eq!(item.tool_name.as_deref(), Some("search"));
            assert_eq!(item.mcp_server.as_deref(), Some("raku_test"));
            assert_eq!(item.complete, method == "item/completed");
        }
    }

    #[test]
    fn mcp_tool_title_prefers_the_human_facing_argument() {
        let titled = json!({
            "type": "mcpToolCall",
            "server": "raku_test",
            "tool": "search",
            "arguments": {
                "title": "Inspect the index",
                "query": "hello"
            }
        });
        let untitled = json!({
            "type": "mcpToolCall",
            "server": "raku_test",
            "tool": "search",
            "arguments": { "query": "hello" }
        });

        assert_eq!(codex_item_title(&titled), "Inspect the index");
        assert_eq!(codex_item_title(&untitled), "Search");
    }

    #[test]
    fn mcp_file_tools_use_the_shared_file_presentation_metadata() {
        let item = json!({
            "id": "read-1",
            "type": "mcpToolCall",
            "server": "filesystem",
            "tool": "read_file",
            "arguments": {"path": "/tmp/raku/src/model.rs"},
            "status": "inProgress"
        });

        let kind = codex_activity_kind(&item).expect("MCP call should be an activity");
        let activity = ActivityItem::new(
            Some("read-1".into()),
            kind,
            codex_item_title(&item),
            None,
            false,
        )
        .with_arguments(codex_item_arguments(&item))
        .with_activity_source(Some(&item));

        assert_eq!(activity.kind, ActivityKind::FileRead);
        assert_eq!(
            activity.display_target.as_deref(),
            Some("/tmp/raku/src/model.rs")
        );
    }

    #[test]
    fn command_actions_use_semantic_file_presentation() {
        for (action, expected_kind, expected_title, expected_target) in [
            (
                json!({
                    "type": "read",
                    "command": "sed -n '12,20p' crates/raku-core/src/driver/codex.rs",
                    "name": "codex.rs",
                    "path": "/tmp/raku/crates/raku-core/src/driver/codex.rs"
                }),
                ActivityKind::FileRead,
                tr!("activity.read_file"),
                "/tmp/raku/crates/raku-core/src/driver/codex.rs",
            ),
            (
                json!({
                    "type": "listFiles",
                    "command": "rg --files crates/raku-core/src",
                    "path": "crates/raku-core/src"
                }),
                ActivityKind::FileList,
                tr!("activity.list_files"),
                "crates/raku-core/src",
            ),
            (
                json!({
                    "type": "search",
                    "command": "rg commandActions crates/raku-core/src",
                    "query": "commandActions",
                    "path": "crates/raku-core/src"
                }),
                ActivityKind::FileSearch,
                tr!("activity.search_files"),
                "commandActions",
            ),
        ] {
            let item = json!({
                "id": "command-1",
                "type": "commandExecution",
                "command": action["command"],
                "cwd": "/tmp/raku",
                "commandActions": [action],
                "status": "completed"
            });

            let kind = codex_activity_kind(&item).expect("command should be an activity");
            let activity = ActivityItem::new(
                Some("command-1".into()),
                kind,
                codex_item_title(&item),
                None,
                true,
            )
            .with_arguments(codex_item_arguments(&item))
            .with_activity_source(Some(&item));

            assert_eq!(activity.kind, expected_kind);
            assert_eq!(activity.title, expected_title);
            assert_eq!(activity.display_target.as_deref(), Some(expected_target));
        }
    }

    #[test]
    fn unknown_or_compound_command_actions_keep_the_raw_command() {
        for command_actions in [
            json!([{"type": "unknown", "command": "sed -i '' file.txt"}]),
            json!([
                {
                    "type": "search",
                    "command": "rg needle src",
                    "query": "needle",
                    "path": "src"
                },
                {
                    "type": "read",
                    "command": "cat src/main.rs",
                    "name": "main.rs",
                    "path": "/tmp/raku/src/main.rs"
                }
            ]),
        ] {
            let item = json!({
                "type": "commandExecution",
                "command": "inspect files",
                "cwd": "/tmp/raku",
                "commandActions": command_actions
            });

            assert_eq!(codex_activity_kind(&item), Some(ActivityKind::Command));
            assert_eq!(codex_item_title(&item), "inspect files");
        }
    }

    #[test]
    fn file_change_arguments_preserve_provider_diff_metadata() {
        let item = json!({
            "id": "patch-1",
            "type": "fileChange",
            "changes": [{
                "path": "src/app.rs",
                "kind": {"type": "update"},
                "diff": "@@ -1 +1,2 @@\n-old\n+new\n+more"
            }],
            "status": "completed"
        });

        let arguments = codex_item_arguments(&item).expect("file changes should be retained");
        let activity = ActivityItem::new(
            Some("patch-1".into()),
            ActivityKind::FileChange,
            codex_item_title(&item),
            None,
            true,
        )
        .with_arguments(Some(arguments));

        assert_eq!(activity.file_changes.len(), 1);
        assert_eq!(activity.file_changes[0].path, "src/app.rs");
        assert_eq!(activity.file_changes[0].additions, Some(2));
        assert_eq!(activity.file_changes[0].deletions, Some(1));
        assert_eq!(codex_item_detail(&item, None), None);
    }

    #[test]
    fn citation_markers_become_stable_markdown_links_across_deltas() {
        let mut state = CodexStreamState::default();
        state.begin_turn();
        state.capture_citations(&json!({
            "type": "webSearch",
            "results": [
                { "ref_id": "turn3view0", "url": "https://openai.com/model" },
                { "ref_id": "turn2view2", "url": "https://deepseek.com/model" }
            ]
        }));

        assert_eq!(state.rewrite_citation_delta("Claim.\u{e200}ci"), "Claim.");
        assert_eq!(
            state.rewrite_citation_delta(
                "te\u{e202}turn3view0\u{e202}turn2view2\u{e201}\nNext. \u{e200}cite\u{e202}turn2view2\u{e201}"
            ),
            "[1](https://openai.com/model) [2](https://deepseek.com/model)\nNext. [2](https://deepseek.com/model)"
        );
        assert!(state.citation_buffer.is_empty());
    }

    #[test]
    fn unknown_citation_markers_are_removed() {
        let mut state = CodexStreamState::default();

        assert_eq!(
            state.rewrite_citation_delta("Claim.\u{e200}cite\u{e202}turn9search0\u{e201} After."),
            "Claim. After."
        );
    }

    #[test]
    fn mcp_image_content_is_removed_from_text_and_kept_as_an_image() {
        let item = json!({
            "type": "mcpToolCall",
            "result": {
                "content": [
                    {"type": "text", "text": "Screenshot captured."},
                    {"type": "image", "mimeType": "image/png", "data": "aGVsbG8="}
                ]
            }
        });

        assert_eq!(
            codex_item_output(&item).as_deref(),
            Some("Screenshot captured.")
        );
        assert_eq!(
            codex_item_image_urls(&item),
            vec!["data:image/png;base64,aGVsbG8=".to_owned()]
        );
    }

    #[test]
    fn rate_limit_snapshots_become_plan_rows() {
        // Shape from the app-server protocol schema (v2): RateLimitSnapshot.
        let snapshot = json!({
            "planType": "plus",
            "primary": {"usedPercent": 37, "windowDurationMins": 300, "resetsAt": 1_800_000_000},
            "secondary": {"usedPercent": 8, "windowDurationMins": 10080, "resetsAt": 1_800_500_000}
        });

        let plan = codex_plan_usage(Some(&snapshot)).expect("both windows should map");
        assert_eq!(plan.plan_label.as_deref(), Some("Plus"));
        assert_eq!(
            plan.windows
                .iter()
                .map(|window| (window.label.as_str(), window.percent, window.resets_at))
                .collect::<Vec<_>>(),
            [
                ("5-hour limit", 37.0, Some(1_800_000_000)),
                ("Weekly limit", 8.0, Some(1_800_500_000)),
            ]
        );

        assert!(codex_plan_usage(Some(&json!({"planType": "plus"}))).is_none());
        assert!(codex_plan_usage(None).is_none());
    }

    fn activities(events: Vec<DriverEvent>) -> Vec<ActivityItem> {
        events
            .into_iter()
            .filter_map(|event| match event {
                DriverEvent::RichActivity(item) => Some(item),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn plan_updates_become_checklist_rows() {
        // Payloads from a live Codex 0.166 turn with `tools.update_plan` on.
        let plan = |statuses: [&str; 3]| {
            json!({"method":"turn/plan/updated","params":{
            "threadId":"thread-1","turnId":"turn-1","explanation":null,
            "plan":[
                {"step":"Choose a quiet natural image","status":statuses[0]},
                {"step":"Shape it into 5–7–5 syllables","status":statuses[1]},
                {"step":"Polish the haiku’s final wording","status":statuses[2]}
            ]}})
        };
        let rows = activities(feed_codex_messages(vec![
            plan(["completed", "inProgress", "pending"]),
            plan(["completed", "completed", "completed"]),
            json!({"method":"turn/plan/updated","params":{"threadId":"thread-1","turnId":"turn-1","plan":[]}}),
        ]));
        assert_eq!(rows.len(), 2, "an empty plan adds no row");
        assert!(
            rows.iter()
                .all(|row| row.kind == ActivityKind::Plan && row.complete)
        );
        assert_ne!(rows[0].source_id, rows[1].source_id);
        assert_eq!(rows[0].title, "Shape it into 5–7–5 syllables");
        assert_eq!(
            rows[0]
                .plan_steps
                .iter()
                .map(|step| step.status)
                .collect::<Vec<_>>(),
            [
                PlanStepStatus::Completed,
                PlanStepStatus::InProgress,
                PlanStepStatus::Pending
            ]
        );
        assert_eq!(
            rows[0].plan_steps[2].text,
            "Polish the haiku’s final wording"
        );
        assert_eq!(
            rows[0].detail.as_deref(),
            Some(
                "✓ Choose a quiet natural image\n→ Shape it into 5–7–5 syllables\n\
                 ○ Polish the haiku’s final wording\n1 of 3 done"
            )
        );
        assert_eq!(rows[1].title, "All 3 steps completed");
    }

    #[test]
    fn retries_hold_one_running_row_until_output_resumes() {
        let retry = |message: &str| {
            json!({"method":"error","params":{"threadId":"thread-1","turnId":"turn-1",
                "willRetry":true,"error":{"message":message}}})
        };
        let events = feed_codex_messages(vec![
            retry("Reconnecting... 1/5"),
            retry("Reconnecting... 2/5"),
            json!({"method":"item/started","params":{"item":{"id":"r1","type":"reasoning"}}}),
        ]);
        assert!(
            !events
                .iter()
                .any(|event| matches!(event, DriverEvent::Error(_))),
            "a retry is not an error"
        );
        let rows = activities(events)
            .into_iter()
            .filter(|row| row.kind == ActivityKind::Notice)
            .collect::<Vec<_>>();
        assert_eq!(rows.len(), 3);
        assert!(rows.iter().all(|row| row.source_id == rows[0].source_id));
        assert!(!rows[1].complete);
        assert_eq!(rows[1].detail.as_deref(), Some("Reconnecting... 2/5"));
        assert!(rows[2].complete && !rows[2].failed);
        assert_eq!(rows[2].title, "Retried request");

        let failed = activities(feed_codex_messages(vec![
            retry("Reconnecting... 5/5"),
            json!({"method":"turn/completed","params":{"turn":{"id":"turn-1","status":"failed",
                "error":{"message":"stream disconnected"}}}}),
        ]));
        let settled = failed.last().unwrap();
        assert!(settled.complete && settled.failed);
        assert_eq!(settled.title, "Request failed after retrying");
    }

    #[test]
    fn reroutes_and_warnings_become_notices() {
        let rows = activities(feed_codex_messages(vec![
            json!({"method":"model/rerouted","params":{"threadId":"thread-1","turnId":"turn-1",
                "fromModel":"gpt-6.1-sol","toModel":"gpt-6-sol","reason":"highRiskCyberActivity"}}),
            json!({"method":"warning","params":{"threadId":"thread-1","message":"Sandbox fell back to read-only"}}),
            // A final error is left to `turn/completed`, which fails the turn.
            json!({"method":"error","params":{"threadId":"thread-1","turnId":"turn-1",
                "willRetry":false,"error":{"message":"boom"}}}),
        ]));
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].kind, ActivityKind::Notice);
        assert_eq!(rows[0].title, "Switched model");
        assert_eq!(
            rows[0].detail.as_deref(),
            Some("gpt-6.1-sol → gpt-6-sol · flagged as high-risk cyber activity")
        );
        assert_eq!(rows[1].title, "Warning");
        assert_eq!(
            rows[1].detail.as_deref(),
            Some("Sandbox fell back to read-only")
        );
    }

    fn feed_codex_messages(messages: Vec<Value>) -> Vec<DriverEvent> {
        let thread_id = Mutex::new(Some("thread-1".to_owned()));
        let turn_id = Mutex::new(None);
        let turn_ids = Mutex::new(Vec::new());
        let pending_rollbacks = Mutex::new(HashMap::new());
        let pending_steers = Mutex::new(HashMap::new());
        let background_rpcs = Mutex::new(BackgroundRpcState::default());
        let goal_rpcs = Mutex::new(GoalRpcState::default());
        let (commands, _command_rx) = unbounded();
        let (event_tx, event_rx) = unbounded();
        let mut stream_state = CodexStreamState::default();
        for message in messages {
            handle_codex_message(
                message,
                &thread_id,
                &turn_id,
                &turn_ids,
                &pending_rollbacks,
                &pending_steers,
                &background_rpcs,
                &goal_rpcs,
                &commands,
                &event_tx,
                &mut stream_state,
            );
        }
        event_rx.try_iter().collect()
    }

    #[test]
    fn plan_mode_turns_name_the_native_collaboration_mode() {
        assert_eq!(
            collaboration_mode_params(true, "gpt-6.1-sol", Some("low")),
            json!({"mode": "plan", "settings": {
                "model": "gpt-6.1-sol", "reasoning_effort": "low", "developer_instructions": null
            }})
        );
        assert_eq!(
            collaboration_mode_params(false, "gpt-6.1-sol", None)["mode"],
            "default"
        );
    }

    #[test]
    fn proposed_plans_stream_as_text_and_ask_for_approval() {
        // Shapes observed from codex-cli 0.166 in plan mode.
        let events = feed_codex_messages(vec![
            json!({"method": "item/agentMessage/delta", "params": {"itemId": "m1", "delta": "Checking."}}),
            json!({"method": "item/completed", "params": {"item": {
                "type": "agentMessage", "id": "m1", "text": "Checking."
            }}}),
            json!({"method": "item/started", "params": {"item": {"type": "plan", "id": "t-plan", "text": ""}}}),
            json!({"method": "item/plan/delta", "params": {"itemId": "t-plan", "delta": "### Plan\n"}}),
            json!({"method": "item/plan/delta", "params": {"itemId": "t-plan", "delta": "- Do it\n"}}),
            json!({"method": "item/completed", "params": {"item": {
                "type": "plan", "id": "t-plan", "text": "### Plan\n- Do it\n"
            }}}),
        ]);
        let text = events
            .iter()
            .filter_map(|event| match event {
                DriverEvent::TextDelta(text) => Some(text.as_str()),
                _ => None,
            })
            .collect::<String>();
        assert_eq!(text, "Checking.\n\n### Plan\n- Do it\n");
        assert!(matches!(
            events.last(),
            Some(DriverEvent::PlanProposed { request_id: None })
        ));
        assert!(
            !events.iter().any(|event| matches!(
                event,
                DriverEvent::Activity { .. } | DriverEvent::RichActivity(_)
            )),
            "{events:?}"
        );

        // A plan that never streamed is filled in from the completed item.
        let events = feed_codex_messages(vec![json!({"method": "item/completed", "params": {
            "item": {"type": "plan", "id": "t-plan", "text": "Only plan"}
        }})]);
        assert!(matches!(
            &events[..],
            [DriverEvent::TextDelta(text), DriverEvent::PlanProposed { request_id: None }]
                if text == "Only plan"
        ));
    }

    #[test]
    fn async_questions_surface_as_message_delivered_user_input() {
        // Shape recorded from Codex 0.166 `request_user_input_async`: no
        // server request and no deltas, only a settled agent message.
        let events = feed_codex_messages(vec![json!({
            "method": "item/completed",
            "params": {"threadId": "thread-1", "turnId": "turn-1", "item": {
                "type": "agentMessage",
                "id": "call_ad50",
                "text": "Approve publishing?\n- Publish\n- Hold",
                "phase": "final_answer",
                "delivery": "async",
                "questions": [
                    {"title": "Approve publishing?", "options": ["Publish", " ", "Hold"]},
                    {"title": "  "}
                ]
            }}
        })]);

        assert!(matches!(
            &events[0],
            DriverEvent::TextDelta(text) if text == "Approve publishing?\n- Publish\n- Hold"
        ));
        let DriverEvent::UserInputRequested {
            request_id,
            questions,
            delivery,
        } = &events[1]
        else {
            panic!("an async question must reach the question sheet");
        };
        assert_eq!(request_id, "call_ad50");
        assert_eq!(*delivery, UserInputDelivery::Message);
        assert_eq!(questions.len(), 1);
        assert_eq!(questions[0].question, "Approve publishing?");
        let labels: Vec<_> = questions[0]
            .options
            .iter()
            .map(|option| option.label.as_str())
            .collect();
        assert_eq!(labels, ["Publish", "Hold"]);
        assert_eq!(events.len(), 2);
    }

    #[test]
    fn streamed_agent_messages_are_not_repeated_on_completion() {
        let events = feed_codex_messages(vec![
            json!({"method": "item/agentMessage/delta", "params": {"itemId": "m1", "delta": "Hi"}}),
            json!({"method": "item/completed", "params": {"item": {
                "type": "agentMessage", "id": "m1", "text": "Hi"
            }}}),
        ]);
        assert_eq!(events.len(), 1);
        assert!(matches!(&events[0], DriverEvent::TextDelta(text) if text == "Hi"));
    }

    #[test]
    fn consecutive_agent_messages_are_separated_by_a_paragraph_break() {
        let events = feed_codex_messages(vec![
            json!({"method": "item/completed", "params": {"item": {
                "type": "agentMessage", "id": "m1", "text": "Ready for approval.",
                "phase": "commentary"
            }}}),
            json!({"method": "item/completed", "params": {"item": {
                "type": "agentMessage", "id": "m2", "text": "Prepared v2.2.5.",
                "phase": "final_answer"
            }}}),
            json!({"method": "item/agentMessage/delta", "params": {"itemId": "m3", "delta": "More"}}),
            json!({"method": "item/agentMessage/delta", "params": {"itemId": "m3", "delta": " text"}}),
        ]);
        let text: Vec<_> = events
            .iter()
            .map(|event| match event {
                DriverEvent::TextDelta(text) => text.as_str(),
                other => panic!("unexpected event {other:?}"),
            })
            .collect();
        assert_eq!(
            text,
            [
                "Ready for approval.",
                "\n\n",
                "Prepared v2.2.5.",
                "\n\n",
                "More",
                " text"
            ]
        );
    }

    #[test]
    fn activity_between_agent_messages_needs_no_paragraph_break() {
        let events = feed_codex_messages(vec![
            json!({"method": "item/agentMessage/delta", "params": {"itemId": "m1", "delta": "Checking."}}),
            json!({"method": "item/started", "params": {"item": {
                "type": "commandExecution", "id": "c1", "command": "ls"
            }}}),
            json!({"method": "item/agentMessage/delta", "params": {"itemId": "m2", "delta": "Done."}}),
        ]);
        assert!(
            !events
                .iter()
                .any(|event| matches!(event, DriverEvent::TextDelta(text) if text == "\n\n"))
        );
    }

    #[test]
    fn untracked_deltas_disable_completion_backfill_for_the_turn() {
        let events = feed_codex_messages(vec![
            json!({"method": "item/agentMessage/delta", "params": {"delta": "Hi"}}),
            json!({"method": "item/completed", "params": {"item": {
                "type": "agentMessage", "id": "m1", "text": "Hi"
            }}}),
        ]);
        assert_eq!(events.len(), 1);
    }

    #[test]
    fn codex_0177_thread_filter_and_server_request_resolved_behavior() {
        let harness = GoalHarness::new();
        let mut stream = CodexStreamState::default();
        *harness.thread_id.lock() = Some("thread-active".into());

        // Foreign thread events are ignored cleanly.
        handle_codex_message(
            json!({"method": "item/agentMessage/delta", "params": {"threadId": "thread-other", "itemId": "m-foreign", "delta": "secret"}}),
            &harness.thread_id,
            &harness.turn_id,
            &harness.turn_ids,
            &harness.rollbacks,
            &harness.steers,
            &harness.background,
            &harness.goals,
            &harness.commands,
            &harness.events,
            &mut stream,
        );
        assert!(harness.received.try_iter().next().is_none());

        // Active thread elicitation + serverRequest/resolved lifecycle.
        handle_codex_message(
            json!({
                "method": "mcpServer/elicitation/request",
                "id": 77,
                "params": {
                    "threadId": "thread-active",
                    "turnId": "turn-1",
                    "serverName": "github",
                    "mode": "form",
                    "message": "Authorize scope",
                    "requestedSchema": {
                        "type": "object",
                        "properties": {
                            "repo": {"type": "string", "title": "Repository"}
                        },
                        "required": ["repo"]
                    }
                }
            }),
            &harness.thread_id,
            &harness.turn_id,
            &harness.turn_ids,
            &harness.rollbacks,
            &harness.steers,
            &harness.background,
            &harness.goals,
            &harness.commands,
            &harness.events,
            &mut stream,
        );
        assert!(
            harness
                .background
                .lock()
                .pending_elicitations
                .contains_key("77")
        );

        handle_codex_message(
            json!({
                "method": "serverRequest/resolved",
                "params": {"threadId": "thread-active", "requestId": 77}
            }),
            &harness.thread_id,
            &harness.turn_id,
            &harness.turn_ids,
            &harness.rollbacks,
            &harness.steers,
            &harness.background,
            &harness.goals,
            &harness.commands,
            &harness.events,
            &mut stream,
        );
        assert!(
            !harness
                .background
                .lock()
                .pending_elicitations
                .contains_key("77")
        );

        let events: Vec<_> = harness.received.try_iter().collect();
        assert!(matches!(
            &events[0],
            DriverEvent::UserInputRequested { request_id, .. } if request_id == "77"
        ));
        assert!(matches!(
            &events[1],
            DriverEvent::RequestResolved { request_id } if request_id == "77"
        ));
    }

    #[test]
    fn codex_0177_permissions_and_command_execution_decisions_are_tracked() {
        let harness = GoalHarness::new();
        let mut stream = CodexStreamState::default();

        handle_codex_message(
            json!({
                "method": "item/permissions/requestApproval",
                "id": 88,
                "params": {
                    "threadId": "thread-1",
                    "turnId": "turn-1",
                    "itemId": "item-1",
                    "environmentId": null,
                    "startedAtMs": 1,
                    "cwd": "/tmp",
                    "reason": "Need network",
                    "permissions": {
                        "network": {"enabled": true},
                        "fileSystem": {"read": ["/etc/hosts"], "write": null}
                    }
                }
            }),
            &harness.thread_id,
            &harness.turn_id,
            &harness.turn_ids,
            &harness.rollbacks,
            &harness.steers,
            &harness.background,
            &harness.goals,
            &harness.commands,
            &harness.events,
            &mut stream,
        );
        assert!(matches!(
            harness.background.lock().pending_approvals.get("88"),
            Some(PendingCodexApproval::Permissions { granted })
                if granted["network"]["enabled"] == true
                && granted["fileSystem"]["read"][0] == "/etc/hosts"
        ));

        // Human command forces one-time decision even if availableDecisions included session/policy.
        handle_codex_message(
            json!({
                "method": "item/commandExecution/requestApproval",
                "id": 89,
                "params": {
                    "kind": "humanCommand",
                    "threadId": "thread-1",
                    "turnId": "turn-1",
                    "itemId": "item-2",
                    "startedAtMs": 1,
                    "environmentId": null,
                    "command": "rm -rf /tmp/x",
                    "availableDecisions": [
                        "accept",
                        "acceptForSession",
                        {"acceptWithExecpolicyAmendment": {"execpolicy_amendment": ["rm"]}},
                        "decline"
                    ]
                }
            }),
            &harness.thread_id,
            &harness.turn_id,
            &harness.turn_ids,
            &harness.rollbacks,
            &harness.steers,
            &harness.background,
            &harness.goals,
            &harness.commands,
            &harness.events,
            &mut stream,
        );

        // Normal command preserves execpolicy & network policy amendments.
        handle_codex_message(
            json!({
                "method": "item/commandExecution/requestApproval",
                "id": 90,
                "params": {
                    "kind": "command",
                    "threadId": "thread-1",
                    "turnId": "turn-1",
                    "itemId": "item-3",
                    "startedAtMs": 1,
                    "environmentId": null,
                    "command": "curl https://api.github.com",
                    "networkApprovalContext": {"host": "api.github.com", "protocol": "https"},
                    "availableDecisions": [
                        "accept",
                        {"applyNetworkPolicyAmendment": {"network_policy_amendment": {"host": "api.github.com", "action": "allow"}}},
                        "decline"
                    ]
                }
            }),
            &harness.thread_id,
            &harness.turn_id,
            &harness.turn_ids,
            &harness.rollbacks,
            &harness.steers,
            &harness.background,
            &harness.goals,
            &harness.commands,
            &harness.events,
            &mut stream,
        );

        let events: Vec<_> = harness.received.try_iter().collect();
        let DriverEvent::Permission {
            options: human_opts,
            ..
        } = &events[1]
        else {
            panic!("expected humanCommand permission: {events:?}");
        };
        assert_eq!(
            human_opts.iter().map(|o| o.id.as_str()).collect::<Vec<_>>(),
            ["accept", "decline"]
        );
        let DriverEvent::Permission {
            options: net_opts,
            detail: net_detail,
            ..
        } = &events[2]
        else {
            panic!("expected network permission: {events:?}");
        };
        assert!(net_detail.contains("https://api.github.com"));
        assert!(net_opts.iter().any(|o| o.id.starts_with("network:")));
    }

    #[test]
    fn codex_0177_items_user_input_flags_and_notifications_behave_cleanly() {
        let harness = GoalHarness::new();
        let mut stream = CodexStreamState::default();

        // requestUserInput with isSecret: true and isBlocking: false must stay a
        // blocking Request (and NOT auto-reply {"answers": {}}) so secrets never land in chat.
        handle_codex_message(
            json!({
                "method": "item/tool/requestUserInput",
                "id": 101,
                "params": {
                    "threadId": "thread-1",
                    "turnId": "turn-1",
                    "itemId": "q1",
                    "isBlocking": false,
                    "questions": [{
                        "id": "token",
                        "header": "Token",
                        "question": "Paste API token",
                        "isOther": false,
                        "isSecret": true,
                        "options": [{"label": "Use env", "description": "Read env"}]
                    }]
                }
            }),
            &harness.thread_id,
            &harness.turn_id,
            &harness.turn_ids,
            &harness.rollbacks,
            &harness.steers,
            &harness.background,
            &harness.goals,
            &harness.commands,
            &harness.events,
            &mut stream,
        );
        assert!(harness.command_rx.try_recv().is_err());

        // Non-secret non-blocking requestUserInput auto-replies and emits Message delivery.
        handle_codex_message(
            json!({
                "method": "item/tool/requestUserInput",
                "id": 102,
                "params": {
                    "threadId": "thread-1",
                    "turnId": "turn-1",
                    "itemId": "q2",
                    "isBlocking": false,
                    "questions": [{
                        "id": "choice",
                        "header": "Choice",
                        "question": "Continue?",
                        "isOther": true,
                        "isSecret": false,
                        "options": [{"label": "Yes", "description": "Proceed"}]
                    }]
                }
            }),
            &harness.thread_id,
            &harness.turn_id,
            &harness.turn_ids,
            &harness.rollbacks,
            &harness.steers,
            &harness.background,
            &harness.goals,
            &harness.commands,
            &harness.events,
            &mut stream,
        );
        assert!(matches!(
            harness.command_rx.try_recv(),
            Ok(CommandMessage::Raw(raw)) if raw["id"] == 102 && raw["result"]["answers"] == json!({})
        ));

        // New ThreadItem variants + declined status
        for frame in [
            json!({"method": "item/completed", "params": {"item": {
                "type": "subAgentActivity",
                "id": "sa1",
                "kind": "interrupted",
                "agentThreadId": "child-1",
                "agentPath": "reviewer",
                "model": "gpt-6.2-sol",
                "reasoningEffort": "medium"
            }}}),
            json!({"method": "item/completed", "params": {"item": {
                "type": "imageView",
                "id": "iv1",
                "path": "/tmp/diagram.png"
            }}}),
            json!({"method": "item/completed", "params": {"item": {
                "type": "sleep",
                "id": "sl1",
                "durationMs": 2000
            }}}),
            json!({"method": "item/completed", "params": {"item": {
                "type": "enteredReviewMode",
                "id": "rm1",
                "review": "Checking auth patch"
            }}}),
            json!({"method": "item/completed", "params": {"item": {
                "type": "commandExecution",
                "id": "cmd-declined",
                "command": "rm -rf /tmp/y",
                "status": "declined"
            }}}),
            json!({"method": "item/fileChange/patchUpdated", "params": {
                "threadId": "thread-1",
                "turnId": "turn-1",
                "itemId": "fc1",
                "changes": [{"path": "src/lib.rs", "kind": {"type": "update"}, "diff": "@@ -1 +1 @@"}]
            }}),
            json!({"method": "item/mcpToolCall/progress", "params": {
                "threadId": "thread-1",
                "turnId": "turn-1",
                "itemId": "mcp1",
                "message": "Fetching rows..."
            }}),
            json!({"method": "hook/completed", "params": {
                "threadId": "thread-1",
                "run": {"id": "h1", "eventName": "PreToolUse", "status": "blocked", "statusMessage": "Denied by policy", "entries": []}
            }}),
            json!({"method": "autoApprovalReview/strictReviewRequired", "params": {
                "threadId": "thread-1", "turnId": "turn-1", "startedAtMs": 1
            }}),
            json!({"method": "guardianWarning", "params": {
                "threadId": "thread-1", "message": "Potential credential exposure"
            }}),
            json!({"method": "configWarning", "params": {
                "summary": "Deprecated setting", "details": "Use model_provider instead", "path": "config.toml"
            }}),
            json!({"method": "modelProvider/authRecoveryStarted", "params": {
                "threadId": "thread-1", "turnId": "turn-1", "provider": "openai", "message": ""
            }}),
            json!({"method": "model/safetyBuffering/updated", "params": {
                "threadId": "thread-1", "turnId": "turn-1", "model": "gpt-6.2-sol", "useCases": [], "reasons": [], "showBufferingUi": true, "fasterModel": "gpt-6-luna"
            }}),
            json!({"method": "mcpServer/startupStatus/updated", "params": {
                "name": "linear", "status": "failed", "failureReason": "reauthenticationRequired", "error": "token expired"
            }}),
            json!({"method": "skills/changed", "params": {}}),
            json!({"method": "turn/completed", "params": {"turn": {
                "id": "turn-1",
                "status": "failed",
                "error": {
                    "message": "Request failed",
                    "additionalDetails": "Upstream 502",
                    "codexErrorInfo": {"httpConnectionFailed": {"httpStatusCode": 502}}
                }
            }}}),
        ] {
            handle_codex_message(
                frame,
                &harness.thread_id,
                &harness.turn_id,
                &harness.turn_ids,
                &harness.rollbacks,
                &harness.steers,
                &harness.background,
                &harness.goals,
                &harness.commands,
                &harness.events,
                &mut stream,
            );
        }

        let events: Vec<_> = harness.received.try_iter().collect();
        let DriverEvent::UserInputRequested {
            questions,
            delivery,
            ..
        } = &events[0]
        else {
            panic!("expected secret user input: {events:?}");
        };
        assert_eq!(*delivery, UserInputDelivery::Request);
        assert!(questions[0].fixed_options);
        assert!(questions[0].secret);

        let DriverEvent::UserInputRequested {
            questions: q2,
            delivery: d2,
            ..
        } = &events[1]
        else {
            panic!("expected nonblocking non-secret user input: {events:?}");
        };
        assert_eq!(*d2, UserInputDelivery::Message);
        assert!(!q2[0].secret);

        let DriverEvent::RichActivity(subagent_act) = &events[2] else {
            panic!("expected subAgentActivity: {events:?}");
        };
        assert!(!subagent_act.is_subagent());
        assert!(subagent_act.failed);

        let DriverEvent::RichActivity(img_view) = &events[3] else {
            panic!("expected imageView: {events:?}");
        };
        assert_eq!(img_view.kind, ActivityKind::FileRead);

        assert!(events.iter().any(|e| matches!(
            e,
            DriverEvent::RichActivity(item) if item.source_id.as_deref() == Some("cmd-declined") && item.failed
        )));
        assert!(events.iter().any(|e| matches!(
            e,
            DriverEvent::RichActivity(item) if item.source_id.as_deref() == Some("fc1") && !item.file_changes.is_empty() && !item.complete
        )));
        assert!(events.iter().any(|e| matches!(
            e,
            DriverEvent::RichActivity(item) if item.source_id.as_deref() == Some("mcp1") && item.detail.as_deref() == Some("Fetching rows...")
        )));

        assert!(events.iter().any(|e| matches!(e, DriverEvent::TurnFinished { success: false, summary: Some(s), .. } if s.contains("HTTP 502"))));
        assert!(events.iter().any(|e| matches!(e, DriverEvent::ExtensionNotice { level: NoticeLevel::Warning, message } if message.contains("PreToolUse"))));
        assert!(events.iter().any(|e| matches!(e, DriverEvent::ExtensionNotice { level: NoticeLevel::Warning, message } if message.contains("linear"))));
        assert!(events.iter().any(|e| matches!(e, DriverEvent::ExtensionNotice { level: NoticeLevel::Info, message } if message.contains("gpt-6-luna"))));
    }

    #[test]
    fn codex_0177_paginated_resume_and_title_params_work() {
        let harness = GoalHarness::new();
        let mut stream = CodexStreamState::default();

        handle_codex_message(
            json!({
                "id": 1,
                "result": {
                    "thread": {"id": "thread-paginated", "turns": []},
                    "model": "gpt-6.2-sol",
                    "instructionSources": ["/repo/AGENTS.md"],
                    "initialTurnsPage": {
                        "data": [
                            {"id": "t3", "status": "completed", "items": []},
                            {"id": "t2", "status": "completed", "items": []}
                        ],
                        "nextCursor": "page-2"
                    }
                }
            }),
            &harness.thread_id,
            &harness.turn_id,
            &harness.turn_ids,
            &harness.rollbacks,
            &harness.steers,
            &harness.background,
            &harness.goals,
            &harness.commands,
            &harness.events,
            &mut stream,
        );
        assert_eq!(*harness.turn_ids.lock(), vec!["t2", "t3"]);
        assert_eq!(
            harness.background.lock().instruction_sources,
            vec!["/repo/AGENTS.md"]
        );

        // Simulate receiving page 2 via turns/list
        harness.background.lock().turns_list_rpcs.insert(55);
        handle_codex_message(
            json!({
                "id": 55,
                "result": {
                    "data": [
                        {"id": "t1", "status": "completed", "items": []}
                    ],
                    "nextCursor": null
                }
            }),
            &harness.thread_id,
            &harness.turn_id,
            &harness.turn_ids,
            &harness.rollbacks,
            &harness.steers,
            &harness.background,
            &harness.goals,
            &harness.commands,
            &harness.events,
            &mut stream,
        );
        assert_eq!(*harness.turn_ids.lock(), vec!["t1", "t2", "t3"]);

        let title_params = codex_title_thread_params(Path::new("/tmp"));
        assert_eq!(title_params["model"], "gpt-6-luna");
        assert_eq!(title_params["allowProviderModelFallback"], true);
        assert_eq!(title_params["environments"], json!([]));

        let dir =
            std::env::temp_dir().join(format!("raku-codex-media-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let img = dir.join("shot.png");
        let audio = dir.join("clip.wav");
        fs::write(&img, b"\x89PNG\r\n\x1a\n").unwrap();
        fs::write(&audio, b"RIFF").unwrap();
        let input = codex_turn_input("See @shot.png and @clip.wav", &dir, true);
        assert_eq!(input[0]["type"], "text");
        assert_eq!(input[1]["type"], "localImage");
        assert_eq!(input[2]["type"], "localAudio");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn final_turn_errors_do_not_duplicate_into_driver_error_events() {
        let events = feed_codex_messages(vec![
            json!({
                "method": "error",
                "params": {"threadId": "thread-1", "turnId": "turn-1", "willRetry": false, "error": {"message": "boom"}}
            }),
            json!({
                "method": "turn/completed",
                "params": {"turn": {"id": "turn-1", "status": "failed", "error": {"message": "boom"}}}
            }),
        ]);
        assert!(!events.iter().any(|e| matches!(e, DriverEvent::Error(_))));
        assert!(events.iter().any(|e| matches!(
            e,
            DriverEvent::TurnFinished { success: false, summary: Some(s), .. } if s == "boom"
        )));

        let legacy = feed_codex_messages(vec![json!({
            "method": "error",
            "params": {"threadId": "thread-1", "willRetry": false, "message": "legacy"}
        })]);
        assert!(matches!(
            &legacy[..],
            [DriverEvent::Error(msg)] if msg == "legacy"
        ));
    }

    #[test]
    fn foreign_thread_requests_are_replied_with_rejection_and_zero_events() {
        let harness = GoalHarness::new();
        let mut stream = CodexStreamState::default();
        *harness.thread_id.lock() = Some("thread-active".into());

        for frame in [
            json!({"method": "item/permissions/requestApproval", "id": 11, "params": {"threadId": "thread-other"}}),
            json!({"method": "item/commandExecution/requestApproval", "id": 12, "params": {"threadId": "thread-other"}}),
            json!({"method": "item/tool/requestUserInput", "id": 13, "params": {"threadId": "thread-other"}}),
            json!({"method": "mcpServer/elicitation/request", "id": 14, "params": {"threadId": "thread-other"}}),
            json!({"method": "item/tool/call", "id": 15, "params": {"threadId": "thread-other", "tool": "subagent"}}),
            json!({"method": "custom/unknownRequest", "id": "req-16", "params": {"threadId": "thread-other"}}),
        ] {
            handle_codex_message(
                frame,
                &harness.thread_id,
                &harness.turn_id,
                &harness.turn_ids,
                &harness.rollbacks,
                &harness.steers,
                &harness.background,
                &harness.goals,
                &harness.commands,
                &harness.events,
                &mut stream,
            );
        }

        assert!(harness.received.try_iter().next().is_none());
        let replies = harness
            .command_rx
            .try_iter()
            .map(|cmd| match cmd {
                CommandMessage::Raw(raw) => raw,
                other => panic!(
                    "expected Raw reply, got {:?}",
                    std::mem::discriminant(&other)
                ),
            })
            .collect::<Vec<_>>();
        assert_eq!(replies.len(), 6);
        assert_eq!(
            replies[0]["result"],
            json!({"permissions": {}, "scope": "turn"})
        );
        assert_eq!(replies[1]["result"], json!({"decision": "decline"}));
        assert_eq!(replies[2]["result"], json!({"answers": {}}));
        assert_eq!(
            replies[3]["result"],
            json!({"action": "cancel", "content": null, "_meta": null})
        );
        assert_eq!(replies[4]["result"]["success"], false);
        assert_eq!(replies[5]["id"], "req-16");
        assert_eq!(replies[5]["error"]["code"], -32601);
    }

    #[test]
    fn codex_dynamic_tool_call_routes_raku_history_to_daemon_tool_requested() {
        let harness = GoalHarness::new();
        let mut stream = CodexStreamState::default();
        *harness.thread_id.lock() = Some("thread-active".into());
        harness
            .background
            .lock()
            .enabled_daemon_tools
            .push(crate::model::DaemonToolKind::History);

        handle_codex_message(
            json!({
                "method": "item/tool/call",
                "id": 42,
                "params": {
                    "threadId": "thread-active",
                    "callId": "call_hist_1",
                    "tool": "raku_session_history",
                    "arguments": { "action": "overview" }
                }
            }),
            &harness.thread_id,
            &harness.turn_id,
            &harness.turn_ids,
            &harness.rollbacks,
            &harness.steers,
            &harness.background,
            &harness.goals,
            &harness.commands,
            &harness.events,
            &mut stream,
        );

        let Ok(DriverEvent::DaemonToolRequested(req)) = harness.received.try_recv() else {
            panic!("expected DaemonToolRequested");
        };
        assert_eq!(req.request_id, "42");
        assert_eq!(req.call_id.as_deref(), Some("call_hist_1"));
        assert_eq!(req.tool, crate::model::DaemonToolKind::History);
        assert_eq!(req.arguments["action"], "overview");
    }

    #[test]
    fn thread_resume_fallbacks_recover_turns_and_retry_legacy_resume() {
        // (a) Empty turns without initialTurnsPage -> FetchInitialTurns -> ReadThreadTurns
        let harness = GoalHarness::new();
        let mut stream = CodexStreamState::default();
        harness.background.lock().is_resumed_thread = true;
        handle_codex_message(
            json!({
                "id": 1,
                "result": {"thread": {"id": "thread-1", "turns": []}}
            }),
            &harness.thread_id,
            &harness.turn_id,
            &harness.turn_ids,
            &harness.rollbacks,
            &harness.steers,
            &harness.background,
            &harness.goals,
            &harness.commands,
            &harness.events,
            &mut stream,
        );
        assert!(
            harness
                .command_rx
                .try_iter()
                .any(|cmd| matches!(cmd, CommandMessage::FetchInitialTurns))
        );

        harness.background.lock().initial_turns_list_rpcs.insert(21);
        handle_codex_message(
            json!({"id": 21, "error": {"code": -32601, "message": "Method not found"}}),
            &harness.thread_id,
            &harness.turn_id,
            &harness.turn_ids,
            &harness.rollbacks,
            &harness.steers,
            &harness.background,
            &harness.goals,
            &harness.commands,
            &harness.events,
            &mut stream,
        );
        assert!(
            harness
                .command_rx
                .try_iter()
                .any(|cmd| matches!(cmd, CommandMessage::ReadThreadTurns))
        );

        harness.background.lock().read_thread_turns_rpcs.insert(22);
        handle_codex_message(
            json!({
                "id": 22,
                "result": {
                    "thread": {
                        "turns": [
                            {"id": "t1", "items": []},
                            {"id": "t2", "items": []}
                        ]
                    }
                }
            }),
            &harness.thread_id,
            &harness.turn_id,
            &harness.turn_ids,
            &harness.rollbacks,
            &harness.steers,
            &harness.background,
            &harness.goals,
            &harness.commands,
            &harness.events,
            &mut stream,
        );
        assert_eq!(*harness.turn_ids.lock(), vec!["t1", "t2"]);

        // (b) thread/resume error triggers RetryLegacyResume without emitting DriverEvent::Error
        let retry_harness = GoalHarness::new();
        let mut retry_stream = CodexStreamState::default();
        retry_harness.background.lock().legacy_resume_params = Some(json!({"threadId": "t"}));
        handle_codex_message(
            json!({"id": 1, "error": {"code": -32602, "message": "unknown field initialTurnsPage"}}),
            &retry_harness.thread_id,
            &retry_harness.turn_id,
            &retry_harness.turn_ids,
            &retry_harness.rollbacks,
            &retry_harness.steers,
            &retry_harness.background,
            &retry_harness.goals,
            &retry_harness.commands,
            &retry_harness.events,
            &mut retry_stream,
        );
        assert!(retry_harness.received.try_iter().next().is_none());
        assert!(matches!(
            retry_harness.command_rx.try_recv(),
            Ok(CommandMessage::RetryLegacyResume(params)) if params["threadId"] == "t"
        ));
    }

    #[test]
    fn local_audio_rejection_retries_preserving_images_and_marks_unsupported() {
        let harness = GoalHarness::new();
        let mut stream = CodexStreamState::default();

        let start_params = json!({
            "threadId": "thread-1",
            "input": [
                {"type": "text", "text": "check @img.png @clip.wav"},
                {"type": "localImage", "path": "/tmp/img.png"},
                {"type": "localAudio", "path": "/tmp/clip.wav"}
            ]
        });
        let start_fallback = strip_local_audio(&start_params).unwrap();
        harness
            .background
            .lock()
            .pending_audio_turns
            .insert(31, PendingAudioRequest::TurnStart(start_fallback));
        handle_codex_message(
            json!({"id": 31, "error": {"code": -32602, "message": "unknown variant `localAudio`"}}),
            &harness.thread_id,
            &harness.turn_id,
            &harness.turn_ids,
            &harness.rollbacks,
            &harness.steers,
            &harness.background,
            &harness.goals,
            &harness.commands,
            &harness.events,
            &mut stream,
        );
        assert!(harness.background.lock().audio_unsupported);
        assert!(harness.received.try_iter().next().is_none());
        match harness.command_rx.try_recv() {
            Ok(CommandMessage::RetryWithoutAudio(PendingAudioRequest::TurnStart(params))) => {
                let items = params["input"].as_array().unwrap();
                assert_eq!(items.len(), 2);
                assert_eq!(items[0]["type"], "text");
                assert_eq!(items[1]["type"], "localImage");
            }
            _ => panic!("expected TurnStart retry without audio"),
        }

        let steer_params = json!({
            "threadId": "thread-1",
            "expectedTurnId": "turn-1",
            "input": [
                {"type": "text", "text": "steer @img.png @clip.wav"},
                {"type": "localImage", "path": "/tmp/img.png"},
                {"type": "localAudio", "path": "/tmp/clip.wav"}
            ]
        });
        let steer_fallback = strip_local_audio(&steer_params).unwrap();
        harness
            .steers
            .lock()
            .insert(32, "steer @img.png @clip.wav".into());
        harness.background.lock().pending_audio_turns.insert(
            32,
            PendingAudioRequest::TurnSteer {
                params: steer_fallback,
                text: "steer @img.png @clip.wav".into(),
            },
        );
        handle_codex_message(
            json!({"id": 32, "error": {"code": -32602, "message": "audio input unsupported"}}),
            &harness.thread_id,
            &harness.turn_id,
            &harness.turn_ids,
            &harness.rollbacks,
            &harness.steers,
            &harness.background,
            &harness.goals,
            &harness.commands,
            &harness.events,
            &mut stream,
        );
        assert!(!harness.steers.lock().contains_key(&32));
        assert!(harness.received.try_iter().next().is_none());
        match harness.command_rx.try_recv() {
            Ok(CommandMessage::RetryWithoutAudio(PendingAudioRequest::TurnSteer {
                params,
                text,
            })) => {
                assert_eq!(text, "steer @img.png @clip.wav");
                let items = params["input"].as_array().unwrap();
                assert_eq!(items.len(), 2);
                assert_eq!(items[1]["type"], "localImage");
            }
            _ => panic!("expected TurnSteer retry without audio"),
        }
    }

    #[test]
    #[ignore = "requires an installed, authenticated codex"]
    fn live_probe_host_tools_images() {
        let local_bin = dirs::home_dir()
            .map(|h| h.join(".local/bin/codex"))
            .filter(|p| p.exists());
        let binary = local_bin
            .or_else(|| crate::command_env::find_executable("codex"))
            .expect("codex is not installed");
        let cwd = std::env::temp_dir().join(format!("raku-codex-host-probe-{}", Uuid::new_v4()));
        fs::create_dir_all(&cwd).unwrap();
        let (events, event_rx) = crate::driver::test_event_channel();
        let driver = CodexDriver::start(
            DriverStartOptions {
                binary,
                cwd: cwd.clone(),
                mode: RuntimeMode::Ask,
                plan_mode: false,
                model: None,
                reasoning_effort: Some("low".to_owned()),
                service_tier: None,
                context_window: None,
                agent_preset: None,
                provider_cursor: None,
                read_only: false,
                subagent: Default::default(),
                host_tools: crate::model::HostToolLaunch {
                    enabled_tools: vec![
                        crate::model::HostToolKind::BrowserInspect,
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
            "Call `raku_browser_inspect` with {\"action\": \"list\"}, then report both the color of the attached image and the text returned."
                .into(),
        );
        let mut saw_host_tool = false;
        let mut reply = String::new();
        let mut finished = false;
        let deadline = Instant::now() + Duration::from_secs(90);
        while let Ok(event) =
            event_rx.recv_timeout(deadline.saturating_duration_since(Instant::now()))
        {
            match event {
                DriverEvent::HostToolRequested(req) => {
                    assert_eq!(req.tool, crate::model::HostToolKind::BrowserInspect);
                    saw_host_tool = true;
                    driver.respond_host_tool(
                        req.request_id,
                        crate::model::HostToolResponse {
                            content: vec![
                                crate::model::HostToolContent::Text {
                                    text: "token: CODEX-HOST-OK".into(),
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
                    assert!(success, "Codex probe failed: {summary:?}");
                    finished = true;
                    break;
                }
                DriverEvent::Error(error) => panic!("Codex probe error: {error}"),
                _ => {}
            }
        }
        assert!(saw_host_tool, "Codex did not call raku_browser_inspect");
        assert!(finished);
        assert!(
            reply.contains("CODEX-HOST-OK") && reply.to_ascii_lowercase().contains("red"),
            "unexpected Codex reply: {reply}"
        );
        drop(driver);
        let _ = fs::remove_dir_all(&cwd);
    }

    #[test]
    fn prompt_sample_isolates_errors_cancels_and_mismatched_source_turn_ids() {
        let (events, rx) = crate::driver::test_event_channel();
        let (commands, _cmd_rx) = unbounded();
        let thread_id = Mutex::new(Some("thread-1".to_owned()));
        let turn_id = Mutex::new(Some("turn-1".to_owned()));
        let turn_ids = Mutex::new(vec!["turn-1".to_owned()]);
        let pending_rollbacks = Mutex::new(HashMap::new());
        let pending_steers = Mutex::new(HashMap::new());
        let background_rpcs = Mutex::new(BackgroundRpcState::default());
        let goal_rpcs = Mutex::new(GoalRpcState::default());
        let mut stream_state = CodexStreamState::default();

        // 1. turn/completed with explicit status == "completed" captures native turn id and issues a token.
        handle_codex_message(
            json!({
                "method": "turn/completed",
                "params": {
                    "threadId": "thread-1",
                    "turn": { "id": "turn-1", "status": "completed" }
                }
            }),
            &thread_id,
            &turn_id,
            &turn_ids,
            &pending_rollbacks,
            &pending_steers,
            &background_rpcs,
            &goal_rpcs,
            &commands,
            &events,
            &mut stream_state,
        );
        let emitted: Vec<_> = rx.try_iter().collect();
        let Some(DriverEvent::TurnFinished {
            success: true,
            completion_token: Some(token),
            ..
        }) = emitted.last()
        else {
            panic!("expected TurnFinished with completion_token, got {emitted:?}");
        };
        let token = *token;
        assert_eq!(
            background_rpcs.lock().latest_completion.as_ref(),
            Some(&(token, "turn-1".to_owned()))
        );

        // 2. Failed sample RPC must be consumed silently (no DriverEvent::Error).
        background_rpcs.lock().prompt_samples.insert(
            41,
            PendingPromptSample {
                completion_token: token,
                expected_turn_id: "turn-1".to_owned(),
                previous_user_prompt: None,
                cancelled: false,
                _slot: None,
            },
        );
        handle_codex_message(
            json!({ "id": 41, "error": { "code": -32601, "message": "method not found" } }),
            &thread_id,
            &turn_id,
            &turn_ids,
            &pending_rollbacks,
            &pending_steers,
            &background_rpcs,
            &goal_rpcs,
            &commands,
            &events,
            &mut stream_state,
        );
        assert!(rx.try_iter().next().is_none());

        // 3. Mismatched sourceTurnId is dropped silently.
        background_rpcs.lock().prompt_samples.insert(
            42,
            PendingPromptSample {
                completion_token: token,
                expected_turn_id: "turn-1".to_owned(),
                previous_user_prompt: None,
                cancelled: false,
                _slot: None,
            },
        );
        handle_codex_message(
            json!({
                "id": 42,
                "result": { "sourceTurnId": "turn-0", "text": "run the tests" }
            }),
            &thread_id,
            &turn_id,
            &turn_ids,
            &pending_rollbacks,
            &pending_steers,
            &background_rpcs,
            &goal_rpcs,
            &commands,
            &events,
            &mut stream_state,
        );
        assert!(rx.try_iter().next().is_none());

        // 4. Cancelled late reply is dropped silently.
        background_rpcs.lock().prompt_samples.insert(
            43,
            PendingPromptSample {
                completion_token: token,
                expected_turn_id: "turn-1".to_owned(),
                previous_user_prompt: None,
                cancelled: true,
                _slot: None,
            },
        );
        handle_codex_message(
            json!({
                "id": 43,
                "result": { "sourceTurnId": "turn-1", "text": "run the tests" }
            }),
            &thread_id,
            &turn_id,
            &turn_ids,
            &pending_rollbacks,
            &pending_steers,
            &background_rpcs,
            &goal_rpcs,
            &commands,
            &events,
            &mut stream_state,
        );
        assert!(rx.try_iter().next().is_none());

        // 5. Valid matching reply is sanitized and emitted ephemerally with completion_token.
        background_rpcs.lock().prompt_samples.insert(
            44,
            PendingPromptSample {
                completion_token: token,
                expected_turn_id: "turn-1".to_owned(),
                previous_user_prompt: Some("fix the bug".to_owned()),
                cancelled: false,
                _slot: None,
            },
        );
        handle_codex_message(
            json!({
                "id": 44,
                "result": { "sourceTurnId": "turn-1", "text": "  \"run the unit tests\" " }
            }),
            &thread_id,
            &turn_id,
            &turn_ids,
            &pending_rollbacks,
            &pending_steers,
            &background_rpcs,
            &goal_rpcs,
            &commands,
            &events,
            &mut stream_state,
        );
        let emitted: Vec<_> = rx.try_iter().collect();
        assert!(matches!(
            emitted.as_slice(),
            [DriverEvent::PromptSuggestionUpdated {
                completion_token: emitted_token,
                text: Some(text),
            }] if *emitted_token == token && text == "run the unit tests"
        ));

        // 6. Missing explicit turn status never assigns a completion token.
        handle_codex_message(
            json!({
                "method": "turn/completed",
                "params": {
                    "threadId": "thread-1",
                    "turn": { "id": "turn-2" }
                }
            }),
            &thread_id,
            &turn_id,
            &turn_ids,
            &pending_rollbacks,
            &pending_steers,
            &background_rpcs,
            &goal_rpcs,
            &commands,
            &events,
            &mut stream_state,
        );
        assert!(matches!(
            rx.try_iter().last(),
            Some(DriverEvent::TurnFinished {
                success: true,
                completion_token: None,
                ..
            })
        ));
    }
}
