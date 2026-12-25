//! Pi RPC transport.

use super::compaction::CompactionTracker;
use raku_protocol::capabilities::RuntimeCapabilities;
use raku_protocol::compaction::{
    CompactionRequest, CompactionStatus, CompactionTrigger, ContextCompaction,
};
use raku_protocol::context_inspection::{ContextDetail, RakuToolContextSource};
use std::collections::HashMap;
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::Duration;

use anyhow::{Context as _, anyhow};
use crossbeam_channel::{Sender, bounded, unbounded};
use parking_lot::Mutex;
use serde_json::{Value, json};

use super::activity;
use crate::composer_prediction::SampleSlot;
use crate::driver::{
    DriverControl, DriverEventSender, DriverEventSink, DriverStartOptions, SessionOptions,
};
use crate::model::{
    ActivityKind, DriverEvent, ProviderResumeCursor, ReportedCommand, UserInputAnswer,
    UserInputDelivery, UserInputOption, UserInputQuestion, unix_time_millis,
};

const RPC_TIMEOUT: Duration = Duration::from_secs(10);

/// The handshake races the agent's own startup, so it needs more headroom than
/// a request against the already-running process. Pi loads extensions and
/// resources and, when model networking is on, refreshes its model catalog
/// before it reads stdin — it budgets 15 s for that refresh alone — and a
/// timed-out `get_state` there fails the whole session.
const INITIALIZE_TIMEOUT: Duration = Duration::from_secs(30);

/// Only a possible standalone period waits for the completed message. Prose
/// streams immediately, and even malformed whitespace streams stay bounded.
const MAX_PENDING_PLACEHOLDER_BYTES: usize = 256;

/// Which dialect of the Pi RPC protocol a session speaks.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum PiFlavor {
    #[default]
    Pi,
}

impl PiFlavor {
    fn provider(self) -> crate::model::ProviderKind {
        crate::model::ProviderKind::Pi
    }

    fn display_name(self) -> &'static str {
        "Pi"
    }

    /// Pi has no permission system and only needs project-local files trusted;
    /// Raku runs these in Full access via `--approve`.
    fn full_access_arg(self) -> &'static str {
        "--approve"
    }

    /// The event that means the run is over and no more work is scheduled.
    fn settled_event(self) -> &'static str {
        "agent_settled"
    }

    fn session_info_event(self) -> &'static str {
        "session_info_changed"
    }

    fn session_info_title_field(self) -> &'static str {
        "name"
    }

    fn branch_messages_command(self) -> &'static str {
        "get_fork_messages"
    }

    fn branch_command(self) -> &'static str {
        "fork"
    }

    fn skips_version_check_by_env(self) -> bool {
        true
    }

    fn cursor(self, session_id: String, session_file: Option<PathBuf>) -> ProviderResumeCursor {
        ProviderResumeCursor::Pi {
            session_id,
            session_file,
        }
    }

    fn session_file_from_cursor(self, cursor: &ProviderResumeCursor) -> Option<&PathBuf> {
        match cursor {
            ProviderResumeCursor::Pi { session_file, .. } => session_file.as_ref(),
            _ => None,
        }
    }

    fn owns_cursor(self, cursor: &ProviderResumeCursor) -> bool {
        matches!(cursor, ProviderResumeCursor::Pi { .. })
    }
}

enum CommandMessage {
    Compact(CompactionRequest),
    RefreshContextUsage,
    /// A run settled: re-read the session's cumulative cost.
    RefreshSessionCost,
    /// A run settled with steers Pi still holds. Take them back before a
    /// later prompt would carry them into an unrelated run.
    WithdrawQueuedSteers,
    /// Answer the Context inspector from fresh session stats.
    ContextBreakdown,
    /// Ask the prediction extension for the user's likely next prompt.
    RequestPromptSuggestion(u64),
    /// Stop the extension's prediction in flight.
    CancelPromptSuggestion,
    Prompt(String),
    Steer(String),
    Cancel,
    CancelExtensionRequest(String),
    /// Answer an extension's `input` request with a value.
    AnswerExtensionRequest {
        id: String,
        value: String,
    },
    /// Remember how to answer an extension dialog Raku shows as the
    /// question form, so the reply takes the shape its method expects.
    TrackDialog {
        id: String,
        dialog: PiDialog,
    },
    /// Answer a question form: an `ask_user_question` call, or a tracked
    /// extension dialog.
    AnswerUserInput {
        id: String,
        answers: Vec<UserInputAnswer>,
    },
    Options(SessionOptions),
    Rollback {
        turns: usize,
        response: Sender<Result<ProviderResumeCursor, String>>,
    },
    Fork {
        turns_to_remove: usize,
        response: Sender<Result<ProviderResumeCursor, String>>,
    },
    Shutdown,
}

enum PendingResponse {
    Compact(ContextCompaction),
    Request(Sender<Result<Value, String>>),
    Prompt,
}

type PendingResponses = Arc<Mutex<HashMap<String, PendingResponse>>>;

/// Steers Pi has queued but not yet folded into the run.
///
/// Pi acknowledges a `steer` the moment it queues it and delivers it only once
/// the current step's tool calls finish, which can be minutes later. Raku shows
/// a steer in the transcript only when it is delivered, so Stop can still take
/// it back: after `abort` Pi would otherwise keep it queued and slip it into
/// the next, unrelated prompt (or record it in history unanswered).
///
/// Matching is by FIFO count, never by text: an `input` hook, skill, or prompt
/// template may rewrite a steer before it is queued, and two steers may say
/// the same thing.
#[derive(Default)]
struct SteerQueue {
    /// Raku's steers awaiting delivery, oldest first. A steer joins before its
    /// request is written, so a delivery reported ahead of the response still
    /// finds it.
    waiting: std::collections::VecDeque<QueuedSteer>,
    /// Length of Pi's steering queue in its latest `queue_update`.
    pi_len: usize,
    /// A `clear_queue` is in flight; its response, not `queue_update`, says
    /// which steers were delivered first and which were withdrawn.
    clearing: bool,
    /// An agent run is live and will drain the queue. Pi also queues a steer
    /// that arrives once the run has settled, and holds it for the next
    /// prompt; whichever of the reader (at settle) and the writer (at the
    /// acknowledgement) looks second finds it stranded and withdraws it.
    run_active: bool,
    next_id: u64,
}

struct QueuedSteer {
    id: u64,
    message: String,
}

type SharedSteerQueue = Arc<Mutex<SteerQueue>>;

impl SteerQueue {
    fn push(&mut self, message: String) -> u64 {
        self.next_id += 1;
        self.waiting.push_back(QueuedSteer {
            id: self.next_id,
            message,
        });
        self.next_id
    }

    fn take(&mut self, id: u64) -> Option<String> {
        let index = self.waiting.iter().position(|steer| steer.id == id)?;
        self.waiting.remove(index).map(|steer| steer.message)
    }

    /// Fold in a `queue_update`, returning the steers it reports delivered.
    fn observe(&mut self, steering_len: usize) -> Vec<String> {
        let delivered = self.pi_len.saturating_sub(steering_len);
        self.pi_len = steering_len;
        if self.clearing {
            return Vec::new();
        }
        let count = delivered.min(self.waiting.len());
        self.waiting
            .drain(..count)
            .map(|steer| steer.message)
            .collect()
    }
}

/// Take back every steer Pi has not delivered. `clear_queue` answers with the
/// steering text it removed; anything Raku was still waiting on beyond that
/// count reached the run first. An older Pi without the command keeps them, so
/// they count as delivered, matching what that Pi will do.
fn withdraw_queued_steers(
    stdin: &mut impl Write,
    pending: &PendingResponses,
    next_request_id: &mut u64,
    steers: &SharedSteerQueue,
    events: &impl DriverEventSink,
) {
    {
        let mut queue = steers.lock();
        if queue.waiting.is_empty() {
            return;
        }
        queue.clearing = true;
    }
    let result = send_request(
        stdin,
        pending,
        next_request_id,
        json!({"type": "clear_queue"}),
    );
    let waiting = {
        let mut queue = steers.lock();
        queue.clearing = false;
        queue
            .waiting
            .drain(..)
            .map(|steer| steer.message)
            .collect::<Vec<_>>()
    };
    for event in withdrawal_events(waiting, &result) {
        let _ = events.send(event);
    }
}

/// Split the steers Raku was waiting on when it sent `clear_queue` into those
/// that reached the run first and those the command took back. Pi's queue is
/// FIFO, so the withdrawn ones are the newest.
fn withdrawal_events(waiting: Vec<String>, result: &Result<Value, String>) -> Vec<DriverEvent> {
    let withdrawn = match result {
        Ok(response) => {
            let follow_ups = response
                .pointer("/data/followUp")
                .and_then(Value::as_array)
                .map_or(0, Vec::len);
            if follow_ups > 0 {
                // Raku never sends `follow_up`; an extension must have.
                eprintln!("Pi cleared {follow_ups} follow-up message(s) Raku did not queue");
            }
            response
                .pointer("/data/steering")
                .and_then(Value::as_array)
                .map_or(0, Vec::len)
                .min(waiting.len())
        }
        Err(error) => {
            eprintln!("Pi could not clear its steering queue: {error}");
            0
        }
    };
    let delivered = waiting.len() - withdrawn;
    waiting
        .into_iter()
        .enumerate()
        .map(|(index, message)| {
            if index < delivered {
                DriverEvent::SteerAccepted { message }
            } else {
                DriverEvent::SteerWithdrawn { message }
            }
        })
        .collect()
}

/// Next-prompt predictions, sampled by the bundled extension.
///
/// The extension takes requests as a slash command, which Pi would hand to the
/// model as an ordinary prompt if the extension did not load, so nothing is
/// asked until Pi's own command list names it.
#[derive(Default)]
struct PiPrediction {
    available: bool,
    last_token: u64,
    /// The run in progress answers a prompt Raku sent, not an extension's.
    user_turn: bool,
    last_prompt: Option<String>,
    /// The settled turn that may still be sampled, once.
    ready: Option<u64>,
    in_flight: Option<(u64, SampleSlot)>,
}

type SharedPrediction = Arc<Mutex<PiPrediction>>;

/// Longer than the extension's own limit, so it decides only for a Pi that
/// hangs or replaces the session before the answer is out.
const PI_PREDICTION_TIMEOUT: Duration = Duration::from_secs(25);

/// Release the global sampling slot `token` holds if no answer ever comes.
fn expire_prediction(prediction: &SharedPrediction, token: u64, timeout: Duration) {
    let prediction = Arc::downgrade(prediction);
    let _ = thread::Builder::new()
        .name("raku-pi-predict-timeout".into())
        .spawn(move || {
            thread::sleep(timeout);
            if let Some(prediction) = prediction.upgrade() {
                prediction.lock().cancel(token);
            }
        });
}

impl PiPrediction {
    /// The extension drops its own sample when the run starts.
    fn begin_turn(&mut self, prompt: &str) {
        self.user_turn = true;
        self.last_prompt = Some(super::title_language::visible_prompt(prompt));
        self.ready = None;
        self.in_flight = None;
    }

    /// The token a prediction for the settled run may use.
    fn finish_turn(&mut self, clean: bool) -> Option<u64> {
        let user_turn = std::mem::take(&mut self.user_turn);
        self.ready = None;
        self.in_flight = None;
        if !self.available || !user_turn || !clean {
            return None;
        }
        self.last_token += 1;
        self.ready = Some(self.last_token);
        self.ready
    }

    /// The command that starts a sample, when `token` is still due one.
    fn request(&mut self, token: u64) -> Option<String> {
        if self.ready != Some(token) {
            return None;
        }
        let slot = SampleSlot::try_acquire()?;
        self.ready = None;
        self.in_flight = Some((token, slot));
        let arguments = json!({
            "token": token,
            "prompt": crate::composer_prediction::SAMPLE_PROMPT,
        });
        Some(format!("/{PI_PREDICTION_COMMAND} {arguments}"))
    }

    /// Whether a sample was in flight and has to be stopped.
    fn cancel(&mut self, token: u64) -> bool {
        if self.ready == Some(token) {
            self.ready = None;
        }
        self.in_flight
            .take_if(|(in_flight, _)| *in_flight == token)
            .is_some()
    }

    fn answer(&mut self, status: &Value) -> Option<DriverEvent> {
        let answer = serde_json::from_str::<Value>(status.get("statusText")?.as_str()?).ok()?;
        let token = answer.get("token")?.as_u64()?;
        self.in_flight
            .take_if(|(in_flight, _)| *in_flight == token)?;
        let text = crate::composer_prediction::sanitize(
            answer.get("text")?.as_str()?,
            self.last_prompt.as_deref(),
        )?;
        Some(DriverEvent::PromptSuggestionUpdated {
            completion_token: token,
            text: Some(text),
        })
    }
}

/// An extension command is a `prompt` that starts no run, so its response
/// needs no handling and the next prompt does not wait for it.
fn send_prediction_command(
    stdin: &mut impl Write,
    next_request_id: &mut u64,
    command: &str,
) -> std::io::Result<()> {
    *next_request_id += 1;
    write_json_line(
        stdin,
        &json!({
            "id": format!("raku-{next_request_id}"),
            "type": "prompt",
            "message": command,
        }),
    )
}

fn interrupt_pending_compactions(pending: &PendingResponses, events: &impl DriverEventSink) {
    for entry in pending.lock().values_mut() {
        if let PendingResponse::Compact(item) = entry
            && item.status == CompactionStatus::Running
        {
            item.finish(CompactionStatus::Interrupted, unix_time_millis());
            let _ = events.send(DriverEvent::CompactionUpdated(item.clone()));
        }
    }
}

pub struct PiDriver {
    flavor: PiFlavor,
    commands: Sender<CommandMessage>,
    prediction: SharedPrediction,
}

/// The extension that gives Pi sessions automatic titles.
///
/// Pi names a session only when something calls `setSessionName`; Claude and
/// Codex title their own sessions. The bundled extension generates a short
/// title from the first request in the background and reports it through
/// `session_info_changed`, which already feeds `AutoTitleUpdated`.
pub(crate) fn pi_title_extension_path() -> anyhow::Result<PathBuf> {
    pi_extension_path("session-title.ts", "Raku Pi session title extension")
}

/// The extension that asks Pi's `bash` tool for a short `description` of each
/// command, the line Raku shows in place of the raw command text, as Claude
/// Code's shell tool already does.
pub(crate) fn pi_command_description_extension_path() -> anyhow::Result<PathBuf> {
    pi_extension_path(
        "command-descriptions.ts",
        "Raku Pi command description extension",
    )
}

/// The extension that samples the user's likely next prompt.
fn pi_prediction_extension_path() -> anyhow::Result<PathBuf> {
    pi_extension_path(
        "prompt-prediction.ts",
        "Raku Pi prompt prediction extension",
    )
}

// Keep in sync with resources/pi/prompt-prediction.ts.
const PI_PREDICTION_COMMAND: &str = "raku-predict-next";
const PI_PREDICTION_STATUS_KEY: &str = "raku:prompt_prediction";

fn pi_extension_path(file: &str, name: &str) -> anyhow::Result<PathBuf> {
    let path = crate::resources::resources_directory(&crate::resources::host_executable_path()?)?
        .join("pi")
        .join(file);
    crate::resources::packaged_file(&path, name)
}

/// Sessions get automatic titles. A missing asset only costs the generated
/// title, so it is reported and skipped.
fn configure_pi_title_command(
    command: &mut std::process::Command,
    flavor: PiFlavor,
    extension: impl FnOnce() -> anyhow::Result<PathBuf>,
) {
    configure_pi_extension(command, extension, || {
        format!(
            "{} sessions will not get generated titles",
            flavor.display_name()
        )
    });
}

/// Commands get model-written descriptions. Side chats cannot run commands, so
/// they skip it. A missing asset only costs the descriptions.
fn configure_pi_command_description_command(
    command: &mut std::process::Command,
    flavor: PiFlavor,
    extension: impl FnOnce() -> anyhow::Result<PathBuf>,
) {
    configure_pi_extension(command, extension, || {
        format!(
            "{} commands will show without descriptions",
            flavor.display_name()
        )
    });
}

fn configure_pi_extension(
    command: &mut std::process::Command,
    extension: impl FnOnce() -> anyhow::Result<PathBuf>,
    consequence: impl FnOnce() -> String,
) {
    match extension() {
        Ok(extension) => {
            command.arg("--extension").arg(extension);
        }
        Err(error) => eprintln!("{}: {error:#}", consequence()),
    }
}

/// Tools a side chat may use: Pi's built-ins that only read, plus the web
/// tools of the `pi-web-access` extension (search, fetch, stored results,
/// source checks). Names an installation does not register are ignored.
/// `--approve` stays harmless because nothing here can write, run a command,
/// or reach MCP.
const PI_READ_ONLY_TOOLS: &str =
    "read,grep,find,ls,web_search,fetch_content,get_search_content,source_check";

fn configure_pi_read_only_command(
    command: &mut std::process::Command,
    instructions: &str,
    host_tools: &[crate::model::HostToolKind],
    daemon_tools: &[crate::model::DaemonToolKind],
) {
    let extra = host_tools
        .iter()
        .map(|tool| tool.tool_name())
        .chain(daemon_tools.iter().map(|tool| tool.tool_name()))
        .collect::<Vec<_>>();
    let tools_arg = if extra.is_empty() {
        PI_READ_ONLY_TOOLS.to_owned()
    } else {
        format!("{PI_READ_ONLY_TOOLS},{}", extra.join(","))
    };
    command.args([
        "--tools",
        &tools_arg,
        "--no-mcp",
        "--no-skills",
        "--no-prompt-templates",
        "--append-system-prompt",
        instructions,
    ]);
}

/// Pi's own default tools, added back on top of a resumed session's tools
/// when it runs with full tools again.
///
/// Since 1.3.0 Pi records the active tools in the session file and restores
/// them on resume, adding back only extension tools. A session first opened
/// read-only (a group member under a read-only group, say) would keep the
/// read-only allowlist after it is relaunched writable: the right system
/// prompt, but no `bash`, `edit` or `write`. `+name` entries (Pi 1.1.0+)
/// apply on top of the restored tools rather than replacing them.
const PI_FULL_TOOL_MODIFIERS: &str = "+read,+bash,+edit,+write";

/// Whether a Pi session file records its tools: a `system` message with a
/// tool delta. Only a Pi that restores tools on resume writes one, and that
/// Pi also understands `+name` tool entries, so older installations never
/// see them. Reads only up to the first such entry, near the file's start.
fn session_records_tools(session_file: &Path) -> bool {
    use std::io::BufRead;
    let Ok(file) = std::fs::File::open(session_file) else {
        return false;
    };
    std::io::BufReader::new(file)
        .lines()
        .map_while(Result::ok)
        .filter(|line| line.contains("\"toolsAdded\""))
        .filter_map(|line| serde_json::from_str::<Value>(&line).ok())
        .any(|entry| {
            entry["type"] == "message"
                && entry["message"]["role"] == "system"
                && entry["message"]["toolsAdded"].is_array()
        })
}

/// Points a Pi session file at the directory it is about to run in.
///
/// Pi runs a resumed session in the directory its header records, not in the
/// process's own. A task moved to another project would silently keep working
/// in the old one. Only the header line changes; the conversation is copied
/// through untouched, and a session already in `cwd` is left alone.
fn rebind_session_directory(session_file: &Path, cwd: &Path) -> anyhow::Result<()> {
    use std::io::BufRead;
    let file = match std::fs::File::open(session_file) {
        Ok(file) => file,
        // Pi reports a missing session itself when it is asked to open it.
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error.into()),
    };
    let permissions = file.metadata()?.permissions();
    let mut reader = std::io::BufReader::new(file);
    let mut header = String::new();
    reader.read_line(&mut header)?;
    let Ok(mut header) = serde_json::from_str::<Value>(&header) else {
        return Ok(());
    };
    let Some(recorded) = header.get("cwd").and_then(Value::as_str).map(PathBuf::from) else {
        return Ok(());
    };
    let resolved = |path: &Path| std::fs::canonicalize(path).unwrap_or_else(|_| path.to_owned());
    if header["type"] != "session" || resolved(&recorded) == resolved(cwd) {
        return Ok(());
    }
    header["cwd"] = json!(cwd);

    let temporary = session_file.with_extension(format!("{}.tmp", uuid::Uuid::new_v4()));
    let result = (|| -> anyhow::Result<()> {
        let mut output = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temporary)?;
        output.set_permissions(permissions)?;
        writeln!(output, "{header}")?;
        std::io::copy(&mut reader, &mut output)?;
        output.sync_all()?;
        std::fs::rename(&temporary, session_file)?;
        Ok(())
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&temporary);
    }
    result
}

/// The extension that gives Pi the `subagent` tool. Its calls reach Raku as
/// `input` requests titled [`PI_SUBAGENT_REQUEST_TITLE`].
pub(crate) fn pi_subagent_extension_path() -> anyhow::Result<PathBuf> {
    pi_extension_path("subagent.ts", "Raku Pi subagent extension")
}

/// Title of the extension `input` request that carries a `subagent` call.
/// The request's placeholder is the call as JSON, and its answer is the text
/// the model receives as the tool result.
const PI_SUBAGENT_REQUEST_TITLE: &str = "raku:subagent";

/// Environment variable naming the agents the `subagent` tool offers, as a
/// JSON array of `{name, description}`.
const PI_SUBAGENTS_ENV: &str = "RAKU_SUBAGENTS";

/// Delegation needs the tool and the agents it may name. A missing asset
/// only costs delegation, so it is reported and skipped.
fn configure_pi_subagent_command(
    command: &mut std::process::Command,
    flavor: PiFlavor,
    agents: &[crate::model::SubagentToolAgent],
    extension: impl FnOnce() -> anyhow::Result<PathBuf>,
) {
    let Ok(agents) = serde_json::to_string(agents) else {
        return;
    };
    command.env(PI_SUBAGENTS_ENV, agents);
    configure_pi_extension(command, extension, || {
        format!(
            "{} sessions cannot delegate to subagents",
            flavor.display_name()
        )
    });
}

/// Reads a `subagent` call out of the extension request that carries it.
fn pi_subagent_request(value: &Value) -> Option<crate::model::SubagentRequest> {
    if value.get("method").and_then(Value::as_str) != Some("input")
        || value.get("title").and_then(Value::as_str) != Some(PI_SUBAGENT_REQUEST_TITLE)
    {
        return None;
    }
    let request_id = value.get("id").and_then(Value::as_str)?.to_owned();
    let call: Value = serde_json::from_str(value.get("placeholder")?.as_str()?).ok()?;
    let text = |field: &str| {
        call.get(field)
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or_default()
            .to_owned()
    };
    Some(crate::model::SubagentRequest {
        request_id,
        call_id: Some(text("callId")).filter(|id| !id.is_empty()),
        agent: text("agent"),
        description: text("description"),
        prompt: text("prompt"),
        session_id: Some(text("sessionId")).filter(|id| !id.is_empty()),
        background: call.get("background").and_then(Value::as_bool) == Some(true),
    })
}

pub(crate) fn pi_host_tools_extension_path() -> anyhow::Result<PathBuf> {
    pi_extension_path("host-tools.ts", "Raku Pi host tools extension")
}

const PI_HOST_TOOL_REQUEST_TITLE: &str = "raku:host_tool";
const PI_HOST_TOOLS_ENV: &str = "RAKU_HOST_TOOLS";

enum PiRakuToolRequest {
    Host(crate::model::HostToolRequest),
    Daemon(crate::model::DaemonToolRequest),
}

fn configure_pi_host_tools_command(
    command: &mut std::process::Command,
    flavor: PiFlavor,
    tools: &[crate::model::HostToolKind],
    daemon_tools: &[crate::model::DaemonToolKind],
    extension: impl FnOnce() -> anyhow::Result<PathBuf>,
) {
    let definitions = tools
        .iter()
        .map(|&tool| crate::model::host_tool_definition(tool))
        .chain(
            daemon_tools
                .iter()
                .map(|&tool| crate::model::daemon_tool_definition(tool)),
        )
        .collect::<Vec<_>>();
    let Ok(serialized) = serde_json::to_string(&definitions) else {
        return;
    };
    command.env(PI_HOST_TOOLS_ENV, serialized);
    configure_pi_extension(command, extension, || {
        format!(
            "{} sessions cannot use Raku browser or terminal tools",
            flavor.display_name()
        )
    });
}

fn pi_host_tool_request(
    value: &Value,
    enabled: &[crate::model::HostToolKind],
    enabled_daemon: &[crate::model::DaemonToolKind],
) -> Option<Result<PiRakuToolRequest, String>> {
    if value.get("method").and_then(Value::as_str) != Some("input")
        || value.get("title").and_then(Value::as_str) != Some(PI_HOST_TOOL_REQUEST_TITLE)
    {
        return None;
    }
    let request_id = match value.get("id").and_then(Value::as_str) {
        Some(id) => id.to_owned(),
        None => return Some(Err(String::new())),
    };
    let Some(placeholder) = value.get("placeholder").and_then(Value::as_str) else {
        return Some(Err(request_id));
    };
    let Ok(call) = serde_json::from_str::<Value>(placeholder) else {
        return Some(Err(request_id));
    };
    let Some(tool_name) = call.get("tool").and_then(Value::as_str) else {
        return Some(Err(request_id));
    };
    let call_id = call
        .get("callId")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|id| !id.is_empty())
        .map(str::to_owned);
    let arguments = call.get("arguments").cloned().unwrap_or_else(|| json!({}));
    if let Some(tool) =
        crate::model::HostToolKind::from_tool_name(tool_name).filter(|kind| enabled.contains(kind))
    {
        return Some(Ok(PiRakuToolRequest::Host(
            crate::model::host_tool_request_from_arguments(request_id, call_id, tool, arguments),
        )));
    }
    if let Some(tool) = crate::model::DaemonToolKind::from_tool_name(tool_name)
        .filter(|kind| enabled_daemon.contains(kind))
    {
        return Some(Ok(PiRakuToolRequest::Daemon(
            crate::model::daemon_tool_request_from_arguments(
                request_id, call_id, tool, arguments,
            ),
        )));
    }
    Some(Err(request_id))
}

/// The extension that gives Pi the `ask_user_question` tool, shaped like
/// Claude Code's `AskUserQuestion`. Its calls reach Raku as `input` requests
/// titled [`PI_ASK_USER_REQUEST_TITLE`] and become the same question form.
pub(crate) fn pi_ask_user_extension_path() -> anyhow::Result<PathBuf> {
    pi_extension_path("ask-user-question.ts", "Raku Pi question extension")
}

/// Title of the extension `input` request that carries an
/// `ask_user_question` call. The placeholder is `{"questions": [...]}`, and
/// the answer is a JSON array of [`UserInputAnswer`]s keyed by each
/// question's index.
const PI_ASK_USER_REQUEST_TITLE: &str = "raku:ask_user_question";

/// The tool name the question extension registers.
const PI_ASK_USER_TOOL: &str = "ask_user_question";

/// Questions need the tool. A missing asset only costs the form: the model
/// falls back to asking in its reply.
fn configure_pi_ask_user_command(
    command: &mut std::process::Command,
    flavor: PiFlavor,
    extension: impl FnOnce() -> anyhow::Result<PathBuf>,
) {
    configure_pi_extension(command, extension, || {
        format!(
            "{} sessions will ask questions as plain text",
            flavor.display_name()
        )
    });
}

/// Reads an `ask_user_question` call out of the extension request that
/// carries it: the request id and its questions. `Some` with no questions
/// means the call was ours but unusable, and the dialog should be cancelled.
fn pi_user_input_request(value: &Value) -> Option<(String, Vec<UserInputQuestion>)> {
    if value.get("method").and_then(Value::as_str) != Some("input")
        || value.get("title").and_then(Value::as_str) != Some(PI_ASK_USER_REQUEST_TITLE)
    {
        return None;
    }
    let request_id = value.get("id").and_then(Value::as_str)?.to_owned();
    let call: Value = value
        .get("placeholder")
        .and_then(Value::as_str)
        .and_then(|placeholder| serde_json::from_str(placeholder).ok())
        .unwrap_or(Value::Null);
    let text = |value: &Value, field: &str| {
        value
            .get(field)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|text| !text.is_empty())
            .map(str::to_owned)
    };
    let questions = call
        .get("questions")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .enumerate()
        .filter_map(|(index, question)| {
            let text_value = text(question, "question")?;
            let options = question
                .get("options")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .filter_map(|option| {
                    Some(UserInputOption {
                        label: text(option, "label")?,
                        description: text(option, "description"),
                    })
                })
                .collect();
            Some(UserInputQuestion {
                // The extension matches answers by the question's position,
                // which survives questions that repeat the same text.
                id: index.to_string(),
                header: text(question, "header")
                    .unwrap_or_else(|| format!("Question {}", index + 1)),
                question: text_value,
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
        .collect();
    Some((request_id, questions))
}

/// An extension dialog (`ctx.ui.input`, `editor`, `select`, `confirm`) shown
/// as the question form, and how its answer goes back to Pi.
#[derive(Clone, Debug, Eq, PartialEq)]
enum PiDialog {
    /// `input` and `editor`: the typed text is the value.
    Text,
    /// `select`: maps each trimmed display label back to the raw option string
    /// Pi sent, so padded options round-trip verbatim.
    Select { options: Vec<(String, String)> },
    /// `confirm`: answered with `confirmed`, true when the user picked `yes`.
    Confirm { yes: String },
}

/// Reads an extension dialog into the one question the form shows for it.
/// `None` for anything that is not a dialog Raku can show, which the caller
/// cancels as before.
fn pi_extension_dialog(
    flavor: PiFlavor,
    value: &Value,
) -> Option<(String, PiDialog, UserInputQuestion)> {
    let id = value.get("id").and_then(Value::as_str)?.to_owned();
    let text = |field: &str| {
        value
            .get(field)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|text| !text.is_empty())
            .map(str::to_owned)
    };
    let title = text("title");
    let option = |label: String| UserInputOption {
        label,
        description: None,
    };
    let mut fixed_options = false;
    let mut placeholder = None;
    let mut prefill = None;
    let (dialog, question, options) = match value.get("method").and_then(Value::as_str)? {
        "input" => {
            placeholder = text("placeholder");
            (PiDialog::Text, title, Vec::new())
        }
        "editor" => {
            // The prefill is the text being edited, so it is kept verbatim.
            prefill = value
                .get("prefill")
                .and_then(Value::as_str)
                .filter(|text| !text.trim().is_empty())
                .map(str::to_owned);
            (PiDialog::Text, title, Vec::new())
        }
        "select" => {
            let mut raw_options = Vec::new();
            let mut options = Vec::new();
            for raw in value
                .get("options")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
            {
                let trimmed = raw.trim();
                if trimmed.is_empty() {
                    continue;
                }
                let label = trimmed.to_owned();
                raw_options.push((label.clone(), raw.to_owned()));
                options.push(option(label));
            }
            if options.is_empty() {
                return None;
            }
            fixed_options = true;
            (
                PiDialog::Select {
                    options: raw_options,
                },
                title,
                options,
            )
        }
        "confirm" => {
            let yes = tr!("user_input.confirm_yes");
            let question = match (title, text("message")) {
                (Some(title), Some(message)) => Some(format!("{title}\n{message}")),
                (title, message) => title.or(message),
            };
            let options = vec![option(yes.clone()), option(tr!("user_input.confirm_no"))];
            fixed_options = true;
            (PiDialog::Confirm { yes }, question, options)
        }
        _ => return None,
    };
    Some((
        id,
        dialog,
        UserInputQuestion {
            id: "0".into(),
            header: flavor.display_name().to_owned(),
            question: question.unwrap_or_else(|| {
                tr!(
                    "user_input.extension_question",
                    provider = flavor.display_name()
                )
            }),
            options,
            multi_select: false,
            fixed_options,
            placeholder,
            prefill,
            prefilled_selections: Vec::new(),
            external_url: None,
            optional: false,
            secret: false,
        },
    ))
}

/// The `extension_ui_response` for a question form's answers. `dialog` is
/// `None` for an `ask_user_question` call, whose extension reads the answers
/// as JSON; a tracked dialog gets the single value its method expects.
fn pi_user_input_response(
    id: &str,
    dialog: Option<&PiDialog>,
    answers: &[UserInputAnswer],
) -> Value {
    let cancelled = || json!({"type": "extension_ui_response", "id": id, "cancelled": true});
    let Some(dialog) = dialog else {
        if answers.is_empty() {
            return cancelled();
        }
        return match serde_json::to_string(answers) {
            Ok(value) => json!({"type": "extension_ui_response", "id": id, "value": value}),
            Err(_) => cancelled(),
        };
    };
    let Some(answer) = answers
        .first()
        .map(|answer| answer.answers.join(", "))
        .filter(|answer| !answer.trim().is_empty())
    else {
        return cancelled();
    };
    match dialog {
        PiDialog::Text => {
            json!({"type": "extension_ui_response", "id": id, "value": answer})
        }
        PiDialog::Select { options } => {
            let value = options
                .iter()
                .find_map(|(label, raw)| (label == &answer).then_some(raw.as_str()))
                .unwrap_or(answer.as_str());
            json!({"type": "extension_ui_response", "id": id, "value": value})
        }
        PiDialog::Confirm { yes } => json!({
            "type": "extension_ui_response",
            "id": id,
            "confirmed": answer.trim().eq_ignore_ascii_case(yes),
        }),
    }
}

impl PiDriver {
    pub fn start(options: DriverStartOptions, events: DriverEventSender) -> anyhow::Result<Self> {
        let flavor = PiFlavor::Pi;
        let DriverStartOptions {
            binary,
            cwd,
            mode,
            plan_mode: _,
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
        flavor.provider().validate_access_mode(mode)?;
        let resume_session_file = match provider_cursor {
            Some(cursor) if flavor.owns_cursor(&cursor) => {
                let Some(session_file) = flavor.session_file_from_cursor(&cursor).cloned() else {
                    return Err(anyhow!(
                        "cannot resume {} because its native session file is missing",
                        flavor.display_name()
                    ));
                };
                Some(session_file)
            }
            Some(cursor) => {
                return Err(anyhow!(
                    "cannot resume {} from a {} cursor",
                    flavor.display_name(),
                    cursor.provider().display_name()
                ));
            }
            None => None,
        };
        if let Some(session_file) = resume_session_file.as_deref() {
            rebind_session_directory(session_file, &cwd).with_context(|| {
                format!(
                    "could not move the {} session to {}",
                    flavor.display_name(),
                    cwd.display()
                )
            })?;
        }
        if let Some(model) = model.as_deref() {
            parse_model_slug(model)?;
        }

        let mut command = crate::command_env::command(&binary);
        command.args(["--mode", "rpc", flavor.full_access_arg()]);
        if read_only {
            configure_pi_read_only_command(
                &mut command,
                &instructions,
                &enabled_host_tools,
                &enabled_daemon_tools,
            );
        } else {
            command.args(["--append-system-prompt", instructions.as_str()]);
            if resume_session_file
                .as_deref()
                .is_some_and(session_records_tools)
            {
                command.args(["--tools", PI_FULL_TOOL_MODIFIERS]);
            }
            configure_pi_command_description_command(
                &mut command,
                flavor,
                pi_command_description_extension_path,
            );
        }
        if flavor.skips_version_check_by_env() {
            command.env("PI_SKIP_VERSION_CHECK", "1");
        }
        // A subagent is named by the call that launched it, and cannot
        // delegate further: without the tool, depth one is structural. The
        // read-only tool allowlist would drop the tool anyway.
        // Only a session the user is watching can answer a question: a
        // subagent's would block with nobody to see it, and a side chat's
        // read-only tool allowlist would drop the tool anyway.
        let asks_user = !subagent.child && !read_only;
        if asks_user {
            configure_pi_ask_user_command(&mut command, flavor, pi_ask_user_extension_path);
            // It keeps a copy of each request, so only a session that wants
            // predictions loads it.
            if composer_predictions_enabled {
                configure_pi_extension(&mut command, pi_prediction_extension_path, || {
                    format!(
                        "{} sessions will not get prompt predictions",
                        flavor.display_name()
                    )
                });
            }
        }
        if !subagent.child {
            configure_pi_title_command(&mut command, flavor, pi_title_extension_path);
            if !read_only && !subagent.agents.is_empty() {
                configure_pi_subagent_command(
                    &mut command,
                    flavor,
                    &subagent.agents,
                    pi_subagent_extension_path,
                );
            }
        }
        if !enabled_host_tools.is_empty() || !enabled_daemon_tools.is_empty() {
            configure_pi_host_tools_command(
                &mut command,
                flavor,
                &enabled_host_tools,
                &enabled_daemon_tools,
                pi_host_tools_extension_path,
            );
        }
        let manifest = super::context_inspection::launch_manifest(
            &command,
            &instructions,
            asks_user
                .then(|| PI_ASK_USER_TOOL.to_owned())
                .into_iter()
                .chain(
                    (!subagent.child && !read_only && !subagent.agents.is_empty())
                        .then(|| crate::model::SUBAGENT_TOOL.to_owned()),
                )
                .chain(
                    enabled_host_tools
                        .iter()
                        .map(|tool| tool.tool_name().to_owned()),
                )
                .chain(
                    enabled_daemon_tools
                        .iter()
                        .map(|tool| tool.tool_name().to_owned()),
                )
                .collect(),
            Vec::new(),
        );
        let command = command
            .current_dir(&cwd)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut child = crate::command_env::spawn(command)
            .with_context(|| format!("failed to start `{} --mode rpc`", binary.display()))?;
        let _ = events.send(DriverEvent::LaunchManifest(Box::new(manifest)));
        if !subagent.child && !read_only && !subagent.agents.is_empty() {
            let record = super::context_inspection::raku_tool_context(
                RakuToolContextSource::ExtensionConfiguration,
                &subagent.agents,
                None,
            );
            let _ = events.send(DriverEvent::RakuToolsUpdated(Box::new(record)));
        }
        let stdin = child
            .stdin
            .take()
            .ok_or_else(|| anyhow!("{} stdin unavailable", flavor.display_name()))?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| anyhow!("{} stdout unavailable", flavor.display_name()))?;
        let stderr = child
            .stderr
            .take()
            .ok_or_else(|| anyhow!("{} stderr unavailable", flavor.display_name()))?;

        let (commands, command_rx) = unbounded();
        let pending = Arc::new(Mutex::new(HashMap::new()));
        let steers = SharedSteerQueue::default();
        let reader_steers = steers.clone();
        let prediction = SharedPrediction::default();
        let reader_prediction = prediction.clone();
        let writer_prediction = prediction.clone();
        let cancel_requested = Arc::new(AtomicBool::new(false));
        let reader_pending = pending.clone();
        let reader_cancel_requested = cancel_requested.clone();
        let reader_commands = commands.clone();
        let reader_events = events.clone();
        // The newest assistant message's usage: session stats are cumulative,
        // so this is what splits the window the inspector shows.
        let last_usage = Arc::new(Mutex::new(None::<Value>));
        let reader_last_usage = last_usage.clone();
        let reader_host_tools = enabled_host_tools;
        let reader_daemon_tools = enabled_daemon_tools;
        let reader_thread =
            thread::Builder::new()
                .name("raku-pi-reader".into())
                .spawn(move || {
                    let mut stream_state = PiStreamState {
                        cancel_requested: reader_cancel_requested,
                        asks_user,
                        enabled_host_tools: reader_host_tools,
                        enabled_daemon_tools: reader_daemon_tools,
                        steers: reader_steers,
                        prediction: reader_prediction,
                        ..PiStreamState::default()
                    };
                    for line in BufReader::new(stdout).lines() {
                        match line {
                            Ok(line) if !line.trim().is_empty() => {
                                match serde_json::from_str::<Value>(&line) {
                                    Ok(value) => {
                                        if value.get("type").and_then(Value::as_str)
                                            == Some("message_end")
                                            && value
                                                .pointer("/message/role")
                                                .and_then(Value::as_str)
                                                == Some("assistant")
                                            && let Some(usage) = value.pointer("/message/usage")
                                        {
                                            *reader_last_usage.lock() =
                                                Some(json!({"usage": usage}));
                                        }
                                        handle_pi_message(
                                            flavor,
                                            value,
                                            &reader_pending,
                                            &reader_commands,
                                            &reader_events,
                                            &mut stream_state,
                                        )
                                    }
                                    Err(error) => {
                                        let _ = reader_events.send(DriverEvent::Error(tr!(
                                            "errors.provider_invalid_json",
                                            provider = flavor.display_name(),
                                            error = error
                                        )));
                                    }
                                }
                            }
                            Ok(_) => {}
                            Err(error) => {
                                let _ = reader_events.send(DriverEvent::Error(tr!(
                                    "errors.provider_transport_read",
                                    provider = flavor.display_name(),
                                    error = error
                                )));
                                break;
                            }
                        }
                    }
                    flush_pending_message_text(&reader_events, &mut stream_state);
                    // Unblock anything waiting on an RPC reply immediately; the
                    // process thread owns the `ProcessExited` announcement so a
                    // non-zero exit can be reported before the runtime is torn down.
                    fail_pending(
                        &reader_pending,
                        &format!("{} RPC process exited", flavor.display_name()),
                    );
                })?;

        let writer_pending = pending;
        let writer_cancel_requested = cancel_requested;
        let writer_events = events.clone();
        let writer_cwd = cwd.clone();
        thread::Builder::new()
            .name("raku-pi-writer".into())
            .spawn(move || {
                let mut stdin = stdin;
                let mut next_request_id = 0_u64;
                let initialize = (|| -> Result<Value, String> {
                    let _ = send_request_with_timeout(
                        &mut stdin,
                        &writer_pending,
                        &mut next_request_id,
                        json!({"type": "get_state"}),
                        INITIALIZE_TIMEOUT,
                    )?;
                    if let Some(session_file) = resume_session_file {
                        let response = send_request_with_timeout(
                            &mut stdin,
                            &writer_pending,
                            &mut next_request_id,
                            json!({
                                "type": "switch_session",
                                "sessionPath": session_file
                            }),
                            INITIALIZE_TIMEOUT,
                        )?;
                        if response.pointer("/data/cancelled").and_then(Value::as_bool)
                            == Some(true)
                        {
                            return Err(format!(
                                "{} session switch was cancelled",
                                flavor.display_name()
                            ));
                        }
                    }
                    if let Some(model) = model.as_deref() {
                        let (provider, model_id) =
                            parse_model_slug(model).map_err(|error| error.to_string())?;
                        let _ = send_request_with_timeout(
                            &mut stdin,
                            &writer_pending,
                            &mut next_request_id,
                            json!({
                                "type": "set_model",
                                "provider": provider,
                                "modelId": model_id
                            }),
                            INITIALIZE_TIMEOUT,
                        )?;
                    }
                    if let Some(level) = reasoning_effort.as_deref() {
                        let _ = send_request_with_timeout(
                            &mut stdin,
                            &writer_pending,
                            &mut next_request_id,
                            json!({"type": "set_thinking_level", "level": level}),
                            INITIALIZE_TIMEOUT,
                        )?;
                    }
                    send_request_with_timeout(
                        &mut stdin,
                        &writer_pending,
                        &mut next_request_id,
                        json!({"type": "get_state"}),
                        INITIALIZE_TIMEOUT,
                    )
                })();

                let state = match initialize {
                    Ok(state) => state,
                    Err(error) => {
                        let _ = writer_events.send(DriverEvent::Error(tr!(
                            "errors.initialize_provider",
                            provider = flavor.display_name(),
                            error = error
                        )));
                        let _ = writer_events.send(DriverEvent::TurnFinished {
                            success: false,
                            summary: Some(tr!(
                                "errors.provider_initialize_session",
                                provider = flavor.display_name()
                            )),
                            completion_token: None,
                        });
                        return;
                    }
                };
                let Some(mut cursor) = cursor_from_state(flavor, &state) else {
                    let _ = writer_events.send(DriverEvent::Error(tr!(
                        "errors.provider_no_session_id",
                        provider = flavor.display_name()
                    )));
                    let _ = writer_events.send(DriverEvent::TurnFinished {
                        success: false,
                        summary: Some(tr!(
                            "errors.provider_initialize_session",
                            provider = flavor.display_name()
                        )),
                        completion_token: None,
                    });
                    return;
                };
                let initial_stats = send_request(
                    &mut stdin,
                    &writer_pending,
                    &mut next_request_id,
                    json!({"type": "get_session_stats"}),
                )
                .ok();
                let initial_usage = initial_stats
                    .as_ref()
                    .and_then(|stats| pi_context_usage(&state, Some(stats)))
                    .or_else(|| pi_context_usage(&state, None));
                let _ = writer_events.send(DriverEvent::Connected {
                    provider_cursor: Some(cursor.clone()),
                });
                if let Some(stats) = initial_stats.as_ref() {
                    publish_session_cost(stats, &writer_events);
                }
                if let Some((context_tokens, context_window)) = initial_usage {
                    let _ = writer_events.send(DriverEvent::UsageUpdated {
                        context_tokens,
                        context_window,
                    });
                }
                if let Some(title) = state
                    .pointer("/data/sessionName")
                    .and_then(Value::as_str)
                    .filter(|title| !title.trim().is_empty())
                {
                    let title = Some(title.to_owned());
                    let _ =
                        writer_events.send(DriverEvent::AutoTitleUpdated(title));
                }

                // Pi reports extension commands, prompts and skills on request.
                if let Ok(catalog) = send_request(
                        &mut stdin,
                        &writer_pending,
                        &mut next_request_id,
                        json!({"type": "get_commands"}),
                    )
                {
                    let mut commands = crate::slash_command_catalog::parse_pi_commands(&catalog);
                    let listed = commands.len();
                    commands.retain(|command| command.name != PI_PREDICTION_COMMAND);
                    writer_prediction.lock().available = commands.len() < listed;
                    publish_commands(commands, &writer_events);
                }

                // Images travel natively only to a model that reads them; a
                // text-only model would have them silently dropped upstream.
                // The active model changes with `set_model` and with a rewind
                // onto a point that used another one.
                let mut model_accepts_images =
                    pi_model_accepts_images(state.pointer("/data/model"));
                // Both flavors expose setters for these, so changing either is
                // an RPC on the live session rather than a restart.
                let mut current_model = model;
                let mut current_effort = reasoning_effort;
                // Extension dialogs shown as the question form, by request id.
                let mut dialogs: HashMap<String, PiDialog> = HashMap::new();
                while let Ok(message) = command_rx.recv() {
                    match message {
                        CommandMessage::RefreshContextUsage => {
                            // Compaction can finish without a model call. Pi
                            // persists tokensAfter but omits it from the RPC
                            // result; fetch its rebased occupancy on this worker.
                            if let Ok(stats) = send_request(
                                &mut stdin,
                                &writer_pending,
                                &mut next_request_id,
                                json!({"type": "get_session_stats"}),
                            ) {
                                if let Some((context_tokens, context_window)) =
                                    pi_context_usage(&Value::Null, Some(&stats))
                                {
                                    let _ = writer_events.send(DriverEvent::UsageUpdated {
                                        context_tokens,
                                        context_window,
                                    });
                                }
                                publish_session_cost(&stats, &writer_events);
                            }
                        }
                        CommandMessage::WithdrawQueuedSteers => {
                            withdraw_queued_steers(
                                &mut stdin,
                                &writer_pending,
                                &mut next_request_id,
                                &steers,
                                &writer_events,
                            );
                        }
                        CommandMessage::RefreshSessionCost => {
                            if let Ok(stats) = send_request(
                                &mut stdin,
                                &writer_pending,
                                &mut next_request_id,
                                json!({"type": "get_session_stats"}),
                            ) {
                                publish_session_cost(&stats, &writer_events);
                            }
                        }
                        CommandMessage::ContextBreakdown => {
                            let event = match send_request(
                                &mut stdin,
                                &writer_pending,
                                &mut next_request_id,
                                json!({"type": "get_session_stats"}),
                            ) {
                                Ok(stats) => {
                                    publish_session_cost(&stats, &writer_events);
                                    DriverEvent::ContextBreakdownUpdated(Box::new(
                                        super::context_inspection::pi_breakdown(
                                            &stats,
                                            last_usage.lock().as_ref(),
                                        ),
                                    ))
                                }
                                Err(error) => DriverEvent::ContextBreakdownFailed(error),
                            };
                            let _ = writer_events.send(event);
                        }
                        CommandMessage::RequestPromptSuggestion(token) => {
                            let command = writer_prediction.lock().request(token);
                            if let Some(command) = command {
                                expire_prediction(
                                    &writer_prediction,
                                    token,
                                    PI_PREDICTION_TIMEOUT,
                                );
                                if send_prediction_command(
                                    &mut stdin,
                                    &mut next_request_id,
                                    &command,
                                )
                                .is_err()
                                {
                                    break;
                                }
                            }
                        }
                        CommandMessage::CancelPromptSuggestion => {
                            if send_prediction_command(
                                &mut stdin,
                                &mut next_request_id,
                                &format!("/{PI_PREDICTION_COMMAND}"),
                            )
                            .is_err()
                            {
                                break;
                            }
                        }
                        CommandMessage::Compact(request) => {
                            next_request_id += 1;
                            let rpc_id = format!("raku-{}", next_request_id);
                            let item = ContextCompaction::new(request.id, Some(CompactionTrigger::Manual), unix_time_millis());
                            writer_pending.lock().insert(rpc_id.clone(), PendingResponse::Compact(item.clone()));
                            let _ = writer_events.send(DriverEvent::CompactionUpdated(item.clone()));
                            if let Err(error) = write_json_line(&mut stdin, &json!({"id": rpc_id, "type": "compact", "customInstructions": request.instructions})) {
                                writer_pending.lock().remove(&rpc_id);
                                let mut item = item;
                                item.error = Some(error.to_string());
                                item.finish(CompactionStatus::Failed, unix_time_millis());
                                let _ = writer_events.send(DriverEvent::CompactionUpdated(item));
                            }
                        }
                        CommandMessage::Prompt(prompt) => {
                            // Any dialog still tracked from a previous turn
                            // timed out on Pi's side and is no longer live.
                            dialogs.clear();
                            // Nothing queued for an earlier run may ride into
                            // this one.
                            withdraw_queued_steers(
                                &mut stdin,
                                &writer_pending,
                                &mut next_request_id,
                                &steers,
                                &writer_events,
                            );
                            writer_cancel_requested.store(false, Ordering::SeqCst);
                            writer_prediction.lock().begin_turn(&prompt);
                            let images =
                                pi_prompt_images(&prompt, &writer_cwd, model_accepts_images);
                            let result = send_prompt(
                                &mut stdin,
                                &writer_pending,
                                &mut next_request_id,
                                &prompt,
                                images,
                            );
                            if let Err(error) = result {
                                writer_prediction.lock().finish_turn(false);
                                let _ = writer_events.send(DriverEvent::Error(tr!(
                                    "errors.provider_rejected_prompt_detail",
                                    provider = flavor.display_name(),
                                    error = error
                                )));
                                let _ = writer_events.send(DriverEvent::TurnFinished {
                                    success: false,
                                    summary: Some(tr!(
                                        "errors.provider_rejected_prompt",
                                        provider = flavor.display_name()
                                    )),
                                    completion_token: None,
                                });
                            }
                        }
                        CommandMessage::Steer(prompt) => {
                            let mut request = json!({"type": "steer", "message": prompt});
                            let images =
                                pi_prompt_images(&prompt, &writer_cwd, model_accepts_images);
                            if !images.is_empty() {
                                request["images"] = Value::Array(images);
                            }
                            let id = steers.lock().push(prompt);
                            let result = send_request(
                                &mut stdin,
                                &writer_pending,
                                &mut next_request_id,
                                request,
                            );
                            let queued = result.as_ref().is_ok_and(|response| {
                                response.pointer("/data/disposition").and_then(Value::as_str)
                                    == Some("queued")
                            });
                            // A queued steer waits for `queue_update` to report
                            // its delivery. One an input handler consumed, or
                            // any steer from a Pi too old to say, is settled by
                            // the response itself.
                            if !queued && let Some(message) = steers.lock().take(id) {
                                let _ = writer_events.send(match result {
                                    Ok(_) => DriverEvent::SteerAccepted { message },
                                    Err(reason) => DriverEvent::SteerRejected { message, reason },
                                });
                            } else if queued && !steers.lock().run_active {
                                withdraw_queued_steers(
                                    &mut stdin,
                                    &writer_pending,
                                    &mut next_request_id,
                                    &steers,
                                    &writer_events,
                                );
                            }
                        }
                        CommandMessage::Cancel => {
                            writer_cancel_requested.store(true, Ordering::SeqCst);
                            interrupt_pending_compactions(&writer_pending, &writer_events);
                            // A dialog has no abort signal of its own, so the
                            // extension waiting on one would hold the turn
                            // open; dismiss them before aborting.
                            for (id, _) in dialogs.drain() {
                                let _ = write_json_line(
                                    &mut stdin,
                                    &json!({
                                        "type": "extension_ui_response",
                                        "id": id,
                                        "cancelled": true
                                    }),
                                );
                            }
                            // `abort` keeps queued steers: one lands in history
                            // unanswered, or rides into the next prompt. Stop
                            // means the user takes them back.
                            withdraw_queued_steers(
                                &mut stdin,
                                &writer_pending,
                                &mut next_request_id,
                                &steers,
                                &writer_events,
                            );
                            if let Err(error) = send_request(
                                &mut stdin,
                                &writer_pending,
                                &mut next_request_id,
                                json!({"type": "abort"}),
                            ) {
                                let _ = writer_events.send(DriverEvent::Error(tr!(
                                    "errors.stop_provider",
                                    provider = flavor.display_name(),
                                    error = error
                                )));
                            }
                        }
                        CommandMessage::Options(options) => {
                            if options.model != current_model {
                                match options.model.as_deref().map(parse_model_slug).transpose() {
                                    Ok(Some((provider, model_id))) => {
                                        match send_request(
                                            &mut stdin,
                                            &writer_pending,
                                            &mut next_request_id,
                                            json!({
                                                "type": "set_model",
                                                "provider": provider,
                                                "modelId": model_id
                                            }),
                                        ) {
                                            Ok(response) => {
                                                // `set_model` answers with the
                                                // model object itself.
                                                model_accepts_images =
                                                    pi_model_accepts_images(response.get("data"));
                                                if let Some(window) = response
                                                    .pointer("/data/contextWindow")
                                                    .and_then(Value::as_u64)
                                                    .filter(|window| *window > 0)
                                                {
                                                    let _ = writer_events.send(
                                                        DriverEvent::UsageUpdated {
                                                            context_tokens: None,
                                                            context_window: Some(window),
                                                        },
                                                    );
                                                }
                                            }
                                            Err(error) => {
                                                let _ =
                                                    writer_events.send(DriverEvent::Error(tr!(
                                                        "errors.switch_provider_model",
                                                        provider = flavor.display_name(),
                                                        error = error
                                                    )));
                                            }
                                        }
                                    }
                                    Ok(None) => {}
                                    Err(error) => {
                                        let _ = writer_events
                                            .send(DriverEvent::Error(error.to_string()));
                                    }
                                }
                                current_model = options.model;
                            }
                            if options.reasoning_effort != current_effort {
                                if let Some(level) = options.reasoning_effort.as_deref()
                                    && let Err(error) = send_request(
                                        &mut stdin,
                                        &writer_pending,
                                        &mut next_request_id,
                                        json!({"type": "set_thinking_level", "level": level}),
                                    )
                                {
                                    let _ = writer_events.send(DriverEvent::Error(tr!(
                                        "errors.change_provider_thinking",
                                        provider = flavor.display_name(),
                                        error = error
                                    )));
                                }
                                current_effort = options.reasoning_effort;
                            }
                        }
                        CommandMessage::TrackDialog { id, dialog } => {
                            dialogs.insert(id, dialog);
                        }
                        CommandMessage::AnswerUserInput { id, answers } => {
                            let dialog = dialogs.remove(&id);
                            let response =
                                pi_user_input_response(&id, dialog.as_ref(), &answers);
                            if write_json_line(&mut stdin, &response).is_err() {
                                break;
                            }
                        }
                        CommandMessage::CancelExtensionRequest(id) => {
                            dialogs.remove(&id);
                            if write_json_line(
                                &mut stdin,
                                &json!({
                                    "type": "extension_ui_response",
                                    "id": id,
                                    "cancelled": true
                                }),
                            )
                            .is_err()
                            {
                                break;
                            }
                        }
                        CommandMessage::AnswerExtensionRequest { id, value } => {
                            if write_json_line(
                                &mut stdin,
                                &json!({
                                    "type": "extension_ui_response",
                                    "id": id,
                                    "value": value
                                }),
                            )
                            .is_err()
                            {
                                break;
                            }
                        }
                        CommandMessage::Rollback { turns, response } => {
                            let result = fork_pi_session(
                                flavor,
                                &mut stdin,
                                &writer_pending,
                                &mut next_request_id,
                                &cursor,
                                turns,
                                false,
                            );
                            let result = result.map(|(next_cursor, state)| {
                                cursor = next_cursor.clone();
                                model_accepts_images =
                                    pi_model_accepts_images(state.pointer("/data/model"));
                                next_cursor
                            });
                            let rewound = result.is_ok();
                            let _ = response.send(result);
                            // The fork drops the rewound turns' spend.
                            if rewound
                                && let Ok(stats) = send_request(
                                    &mut stdin,
                                    &writer_pending,
                                    &mut next_request_id,
                                    json!({"type": "get_session_stats"}),
                                )
                            {
                                publish_session_cost(&stats, &writer_events);
                            }
                        }
                        CommandMessage::Fork {
                            turns_to_remove,
                            response,
                        } => {
                            let result = fork_pi_session(
                                flavor,
                                &mut stdin,
                                &writer_pending,
                                &mut next_request_id,
                                &cursor,
                                turns_to_remove,
                                true,
                            )
                            .map(|(fork_cursor, _)| fork_cursor);
                            let _ = response.send(result);
                        }
                        CommandMessage::Shutdown => break,
                    }
                }
            })?;

        let last_visible_stderr = Arc::new(Mutex::new(None::<String>));
        let stderr_last_error = last_visible_stderr.clone();
        let stderr_events = events.clone();
        let stderr_thread =
            thread::Builder::new()
                .name("raku-pi-stderr".into())
                .spawn(move || {
                    for line in BufReader::new(stderr).lines().map_while(Result::ok) {
                        if line.to_ascii_lowercase().contains("error") {
                            let error = format!("{}: {}", flavor.display_name(), line.trim());
                            *stderr_last_error.lock() = Some(error.clone());
                            let _ = stderr_events.send(DriverEvent::Error(error));
                        }
                    }
                })?;

        // Nothing signals or kills the agent process: it exits when the writer
        // thread drops its stdin. Something still has to reap it, or every
        // session that ever ran leaves a zombie behind for the life of the app.
        thread::Builder::new()
            .name("raku-pi-process".into())
            .spawn(move || {
                let status = child.wait();
                let _ = reader_thread.join();
                let _ = stderr_thread.join();
                match status {
                    Ok(status) if !status.success() && last_visible_stderr.lock().is_none() => {
                        let _ = events.send(DriverEvent::Error(tr!(
                            "errors.provider_rpc_exited",
                            provider = flavor.display_name(),
                            status = status
                        )));
                    }
                    Err(error) => {
                        let _ = events.send(DriverEvent::Error(tr!(
                            "errors.read_provider_exit_status",
                            provider = format!("{} RPC", flavor.display_name()),
                            error = error
                        )));
                    }
                    _ => {}
                }
                let _ = events.send(DriverEvent::ProcessExited);
            })?;

        Ok(Self {
            flavor,
            commands,
            prediction,
        })
    }
}

impl DriverControl for PiDriver {
    fn provider(&self) -> crate::model::ProviderKind {
        self.flavor.provider()
    }

    fn compact(&self, request: CompactionRequest) {
        let _ = self.commands.send(CommandMessage::Compact(request));
    }

    fn prompt(&self, prompt: String) {
        let _ = self.commands.send(CommandMessage::Prompt(prompt));
    }

    fn context_breakdown(&self, _detail: ContextDetail) {
        let _ = self.commands.send(CommandMessage::ContextBreakdown);
    }

    fn request_prompt_suggestion(&self, completion_token: u64) {
        let _ = self
            .commands
            .send(CommandMessage::RequestPromptSuggestion(completion_token));
    }

    fn cancel_prompt_suggestion(&self, completion_token: u64) {
        if self.prediction.lock().cancel(completion_token) {
            let _ = self.commands.send(CommandMessage::CancelPromptSuggestion);
        }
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

    fn respond(&self, _request_id: String, _option_id: String) {}

    fn respond_user_input(&self, request_id: String, answers: Vec<UserInputAnswer>) {
        let _ = self.commands.send(CommandMessage::AnswerUserInput {
            id: request_id,
            answers,
        });
    }

    fn respond_subagent(&self, request_id: String, result: String) {
        let _ = self.commands.send(CommandMessage::AnswerExtensionRequest {
            id: request_id,
            value: result,
        });
    }

    fn respond_host_tool(&self, request_id: String, response: crate::model::HostToolResponse) {
        let Ok(value) = serde_json::to_string(&response) else {
            return;
        };
        let _ = self.commands.send(CommandMessage::AnswerExtensionRequest {
            id: request_id,
            value,
        });
    }

    fn apply_options(&self, options: SessionOptions) -> bool {
        // Both flavors have setters for the model and thinking level, so those
        // apply to the live session. Neither exposes one for permissions — and
        // Raku only runs them with Full access anyway, so a mode change asks
        // for a fresh start, which is where that is reported.
        if !self
            .flavor
            .provider()
            .capabilities()
            .supports_access_mode(options.mode)
        {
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
            .with_context(|| {
                format!(
                    "{} driver stopped before rollback",
                    self.flavor.display_name()
                )
            })?;
        response_rx
            .recv_timeout(Duration::from_secs(60))
            .with_context(|| {
                format!(
                    "timed out waiting for {} conversation rollback",
                    self.flavor.display_name()
                )
            })?
            .map(Some)
            .map_err(anyhow::Error::msg)
    }

    fn fork(&self, turns_to_remove: usize) -> anyhow::Result<ProviderResumeCursor> {
        let (response_tx, response_rx) = bounded(1);
        self.commands
            .send(CommandMessage::Fork {
                turns_to_remove,
                response: response_tx,
            })
            .with_context(|| {
                format!(
                    "{} driver stopped before forking",
                    self.flavor.display_name()
                )
            })?;
        response_rx
            .recv_timeout(Duration::from_secs(60))
            .with_context(|| {
                format!(
                    "timed out waiting for {} conversation fork",
                    self.flavor.display_name()
                )
            })?
            .map_err(anyhow::Error::msg)
    }
}

impl Drop for PiDriver {
    fn drop(&mut self) {
        let _ = self.commands.send(CommandMessage::Shutdown);
    }
}

fn send_request(
    stdin: &mut impl Write,
    pending: &PendingResponses,
    next_request_id: &mut u64,
    request: Value,
) -> Result<Value, String> {
    send_request_with_timeout(stdin, pending, next_request_id, request, RPC_TIMEOUT)
}

fn send_request_with_timeout(
    stdin: &mut impl Write,
    pending: &PendingResponses,
    next_request_id: &mut u64,
    mut request: Value,
    timeout: Duration,
) -> Result<Value, String> {
    *next_request_id += 1;
    let id = format!("raku-{}", next_request_id);
    request["id"] = Value::String(id.clone());
    let (response_tx, response_rx) = bounded(1);
    pending
        .lock()
        .insert(id.clone(), PendingResponse::Request(response_tx));
    if let Err(error) = write_json_line(stdin, &request) {
        pending.lock().remove(&id);
        return Err(format!("transport write failed: {error}"));
    }
    match response_rx.recv_timeout(timeout) {
        Ok(response) => response,
        Err(_) => {
            pending.lock().remove(&id);
            Err(format!(
                "{} timed out after {}s",
                request["type"].as_str().unwrap_or("request"),
                timeout.as_secs()
            ))
        }
    }
}

fn send_prompt(
    stdin: &mut impl Write,
    pending: &PendingResponses,
    next_request_id: &mut u64,
    prompt: &str,
    images: Vec<Value>,
) -> Result<(), String> {
    *next_request_id += 1;
    let id = format!("raku-{}", next_request_id);
    {
        let mut pending = pending.lock();
        // A response from an older prompt cannot settle the next turn.
        pending.retain(|_, response| {
            matches!(
                response,
                PendingResponse::Request(_) | PendingResponse::Compact(_)
            )
        });
        pending.insert(id.clone(), PendingResponse::Prompt);
    }
    // Built-ins can hold the prompt response until compaction or another
    // command finishes. Do not apply the short control-RPC timeout or block
    // the writer from sending abort while waiting for that response.
    let mut request = json!({"id": id, "type": "prompt", "message": prompt});
    if !images.is_empty() {
        request["images"] = Value::Array(images);
    }
    if let Err(error) = write_json_line(stdin, &request) {
        pending.lock().remove(&id);
        return Err(format!("transport write failed: {error}"));
    }
    Ok(())
}

/// Whether a Pi model object — `get_state`'s `data.model`, or `set_model`'s
/// `data` — lists image input.
fn pi_model_accepts_images(model: Option<&Value>) -> bool {
    model
        .and_then(|model| model.get("input"))
        .and_then(Value::as_array)
        .is_some_and(|input| input.iter().any(|kind| kind.as_str() == Some("image")))
}

/// Pi `ImageContent` for every image the prompt mentions, when the active
/// model reads images. The `@path` text stays in the message regardless, so
/// the model still sees the file name.
fn pi_prompt_images(prompt: &str, cwd: &Path, model_accepts_images: bool) -> Vec<Value> {
    if !model_accepts_images {
        return Vec::new();
    }
    super::prompt_images::encoded_images(prompt, cwd)
        .into_iter()
        .map(|(data, mime)| json!({"type": "image", "data": data, "mimeType": mime}))
        .collect()
}

/// Pi prices every assistant message from its model table and sums them in
/// `get_session_stats` as `data.cost` (USD). Subscription and OAuth routes may
/// still carry list prices, so the app labels this as an estimate.
fn pi_session_cost(stats: &Value) -> Option<f64> {
    stats
        .pointer("/data/cost")
        .and_then(Value::as_f64)
        .filter(|cost| cost.is_finite() && *cost >= 0.0)
}

fn publish_session_cost(stats: &Value, events: &impl DriverEventSink) {
    if let Some(cost) = pi_session_cost(stats) {
        let _ = events.send(DriverEvent::SessionCostUpdated(cost));
    }
}

fn write_json_line(writer: &mut impl Write, value: &Value) -> std::io::Result<()> {
    serde_json::to_writer(&mut *writer, value)?;
    writer.write_all(b"\n")?;
    writer.flush()
}

fn fail_pending(pending: &PendingResponses, message: &str) {
    for (_, response) in pending.lock().drain() {
        if let PendingResponse::Request(response) = response {
            let _ = response.send(Err(message.to_owned()));
        }
    }
}

fn parse_model_slug(model: &str) -> anyhow::Result<(&str, &str)> {
    let Some((provider, model_id)) = model.trim().split_once('/') else {
        return Err(anyhow!(
            "models must use provider/model format; received `{model}`"
        ));
    };
    if provider.is_empty() || model_id.is_empty() {
        return Err(anyhow!(
            "models must use provider/model format; received `{model}`"
        ));
    }
    Ok((provider, model_id))
}

fn cursor_from_state(flavor: PiFlavor, response: &Value) -> Option<ProviderResumeCursor> {
    let session_id = response
        .pointer("/data/sessionId")
        .and_then(Value::as_str)?;
    let session_file = response
        .pointer("/data/sessionFile")
        .and_then(Value::as_str)
        .map(PathBuf::from);
    Some(flavor.cursor(session_id.to_owned(), session_file))
}

/// Pi already computes context occupancy for its own footer. Prefer that
/// native value when session stats are available, and use the active model in
/// `get_state` for the window before the first assistant message arrives.
fn pi_context_usage(state: &Value, stats: Option<&Value>) -> Option<(Option<u64>, Option<u64>)> {
    let context = stats.and_then(|stats| stats.pointer("/data/contextUsage"));
    let tokens = context
        .and_then(|context| context.get("tokens"))
        .and_then(Value::as_u64);
    let window = context
        .and_then(|context| context.get("contextWindow"))
        .and_then(Value::as_u64)
        .or_else(|| {
            state
                .pointer("/data/model/contextWindow")
                .and_then(Value::as_u64)
        })
        .filter(|window| *window > 0);
    (tokens.is_some() || window.is_some()).then_some((tokens, window))
}

/// Pi's providers normally fill `totalTokens`, but Pi itself deliberately
/// falls back to the four component counters when a provider leaves it zero.
/// Keep Raku's meter aligned with that provider-native calculation.
fn pi_message_context_tokens(message: &Value) -> Option<u64> {
    let usage = message.get("usage")?;
    usage
        .get("totalTokens")
        .and_then(Value::as_u64)
        .filter(|tokens| *tokens > 0)
        .or_else(|| {
            let total = ["input", "output", "cacheRead", "cacheWrite"]
                .into_iter()
                .filter_map(|field| usage.get(field).and_then(Value::as_u64))
                .fold(0_u64, u64::saturating_add);
            (total > 0).then_some(total)
        })
}

fn fork_pi_session(
    flavor: PiFlavor,
    stdin: &mut impl Write,
    pending: &PendingResponses,
    next_request_id: &mut u64,
    original_cursor: &ProviderResumeCursor,
    turns_to_remove: usize,
    restore_original: bool,
) -> Result<(ProviderResumeCursor, Value), String> {
    let name = flavor.display_name();
    let messages = send_request(
        stdin,
        pending,
        next_request_id,
        json!({"type": flavor.branch_messages_command()}),
    )?;
    let messages = messages
        .pointer("/data/messages")
        .and_then(Value::as_array)
        .ok_or_else(|| format!("{name} returned an invalid fork-message list"))?;

    let request = pi_fork_request(flavor, messages, turns_to_remove)?;
    let fork = send_request(stdin, pending, next_request_id, request)?;
    if fork.pointer("/data/cancelled").and_then(Value::as_bool) == Some(true) {
        return Err(format!("{name} session fork was cancelled"));
    }
    let fork_state = send_request(
        stdin,
        pending,
        next_request_id,
        json!({"type": "get_state"}),
    )?;
    let fork_cursor = cursor_from_state(flavor, &fork_state)
        .ok_or_else(|| format!("{name} did not report the forked session cursor"))?;
    let mut active_state = fork_state;

    if restore_original {
        let session_file = flavor
            .session_file_from_cursor(original_cursor)
            .ok_or_else(|| format!("{name}'s original session file is unavailable"))?;
        let switched = send_request(
            stdin,
            pending,
            next_request_id,
            json!({
                "type": "switch_session",
                "sessionPath": session_file
            }),
        )?;
        if switched.pointer("/data/cancelled").and_then(Value::as_bool) == Some(true) {
            return Err(format!(
                "{name} could not return to the source session after forking"
            ));
        }
        let restored_state = send_request(
            stdin,
            pending,
            next_request_id,
            json!({"type": "get_state"}),
        )?;
        let restored_cursor = cursor_from_state(flavor, &restored_state)
            .ok_or_else(|| format!("{name} did not report the restored source session"))?;
        if restored_cursor.native_id() != original_cursor.native_id() {
            return Err(format!(
                "{name} returned to the wrong source session after forking"
            ));
        }
        active_state = restored_state;
    }

    // The cursor is the fork's; the state is whichever session Pi now holds.
    Ok((fork_cursor, active_state))
}

fn pi_fork_request(
    flavor: PiFlavor,
    messages: &[Value],
    turns_to_remove: usize,
) -> Result<Value, String> {
    let name = flavor.display_name();
    if turns_to_remove > messages.len() {
        return Err(format!(
            "{name} has only {} native turns, but Raku needs to remove {turns_to_remove}",
            messages.len()
        ));
    }
    let retained_turns = messages.len() - turns_to_remove;
    if turns_to_remove == 0 {
        // Only reachable for Pi; Oh My Pi copies out of process instead.
        Ok(json!({"type": "clone"}))
    } else {
        let entry_id = messages
            .get(retained_turns)
            .and_then(|message| message.get("entryId"))
            .and_then(Value::as_str)
            .ok_or_else(|| format!("{name} returned a fork message without an entry ID"))?;
        Ok(json!({"type": flavor.branch_command(), "entryId": entry_id}))
    }
}

#[derive(Clone)]
struct PiTrackedTool {
    kind: ActivityKind,
    title: String,
    tool_name: Option<String>,
    saw_end: bool,
    settled_async: Option<(Value, bool)>,
}

#[derive(Default)]
struct PiStreamState {
    compaction: CompactionTracker,
    run_started: bool,
    message_saw_text: bool,
    message_saw_reasoning: bool,
    message_is_deepseek: bool,
    message_pending_text: String,
    reasoning_blocks: HashMap<u64, (String, bool)>,
    failed: bool,
    error_emitted: bool,
    pending_error: Option<String>,
    cancel_requested: Arc<AtomicBool>,
    asks_user: bool,
    enabled_host_tools: Vec<crate::model::HostToolKind>,
    enabled_daemon_tools: Vec<crate::model::DaemonToolKind>,
    steers: SharedSteerQueue,
    prediction: SharedPrediction,
    tools: HashMap<String, PiTrackedTool>,
}

impl PiStreamState {
    fn reset_turn(&mut self) {
        let cancel_requested = self.cancel_requested.clone();
        let asks_user = self.asks_user;
        let enabled_host_tools = self.enabled_host_tools.clone();
        let enabled_daemon_tools = self.enabled_daemon_tools.clone();
        let steers = self.steers.clone();
        let prediction = self.prediction.clone();
        *self = Self::default();
        self.cancel_requested = cancel_requested;
        self.asks_user = asks_user;
        self.enabled_host_tools = enabled_host_tools;
        self.enabled_daemon_tools = enabled_daemon_tools;
        self.steers = steers;
        self.prediction = prediction;
    }

    fn reasoning_block(
        &mut self,
        index: u64,
        events: &impl DriverEventSink,
    ) -> &mut (String, bool) {
        self.reasoning_block_at(index, unix_time_millis(), events)
    }

    fn reasoning_block_at(
        &mut self,
        index: u64,
        timestamp_ms: u64,
        events: &impl DriverEventSink,
    ) -> &mut (String, bool) {
        self.reasoning_blocks.entry(index).or_insert_with(|| {
            let id = format!("pi-reasoning-{}", uuid::Uuid::new_v4());
            let _ = events.send(DriverEvent::ReasoningStarted {
                id: id.clone(),
                timestamp_ms,
            });
            (id, false)
        })
    }

    fn finish_reasoning_block(
        &mut self,
        index: u64,
        content: Option<String>,
        events: &impl DriverEventSink,
    ) {
        let (id, complete) = self.reasoning_block_at(index, 0, events);
        if !*complete {
            *complete = true;
            let _ = events.send(DriverEvent::ReasoningCompleted {
                id: id.clone(),
                timestamp_ms: unix_time_millis(),
                content,
            });
        }
    }
}

fn handle_pi_message(
    flavor: PiFlavor,
    value: Value,
    pending: &PendingResponses,
    commands: &Sender<CommandMessage>,
    events: &impl DriverEventSink,
    state: &mut PiStreamState,
) {
    let event_type = value
        .get("type")
        .and_then(Value::as_str)
        .unwrap_or_default();
    if event_type == "response" {
        let Some(id) = value.get("id").and_then(Value::as_str) else {
            return;
        };
        let compact = {
            let mut pending = pending.lock();
            if matches!(pending.get(id), Some(PendingResponse::Compact(_))) {
                match pending.remove(id) {
                    Some(PendingResponse::Compact(item)) => Some(item),
                    _ => None,
                }
            } else {
                None
            }
        };
        if let Some(item) = compact {
            let cancelled = item.status == CompactionStatus::Interrupted;
            let same_operation = state
                .compaction
                .current
                .as_ref()
                .is_some_and(|current| current.id == item.id);
            let mut operation = CompactionTracker {
                current: Some(if same_operation && !cancelled {
                    state.compaction.current.as_ref().unwrap().clone()
                } else {
                    item
                }),
            };
            let success = value.get("success").and_then(Value::as_bool) == Some(true);
            let error = value
                .get("error")
                .and_then(Value::as_str)
                .map(str::to_owned);
            operation.finish(
                if cancelled {
                    CompactionStatus::Interrupted
                } else if success {
                    CompactionStatus::Completed
                } else {
                    CompactionStatus::Failed
                },
                value.get("data"),
                if cancelled { None } else { error },
                events,
            );
            if success && !cancelled {
                let _ = commands.send(CommandMessage::RefreshContextUsage);
            }
            if same_operation
                || state
                    .compaction
                    .current
                    .as_ref()
                    .is_none_or(|current| current.status != CompactionStatus::Running)
            {
                state.compaction = operation;
            }
            return;
        }
        let prompt_response = matches!(pending.lock().get(id), Some(PendingResponse::Prompt));
        if prompt_response {
            let success = value.get("success").and_then(Value::as_bool) == Some(true);
            let local_only = value.pointer("/data/agentInvoked").and_then(Value::as_bool)
                == Some(false)
                || value.pointer("/data/disposition").and_then(Value::as_str) == Some("handled");
            if success && !local_only {
                // Pi may acknowledge a prompt before reporting that an
                // extension handled it locally. Retain the id for that second
                // response; normal agent completion retires it below.
                return;
            }
            pending.lock().remove(id);
            if !state.run_started {
                let _ = events.send(DriverEvent::TurnStarted);
            }
            // Handled without a run, so none will settle for this prompt.
            state.prediction.lock().finish_turn(false);
            let error = (!success).then(|| {
                value
                    .get("error")
                    .and_then(Value::as_str)
                    .map(str::to_owned)
                    .unwrap_or_else(|| format!("{} RPC command failed", flavor.display_name()))
            });
            if let Some(error) = error.as_ref() {
                let _ = events.send(DriverEvent::Error(error.clone()));
            }
            let _ = events.send(DriverEvent::TurnFinished {
                success,
                summary: error,
                completion_token: None,
            });
            state.reset_turn();
            return;
        }
        let Some(PendingResponse::Request(response)) = pending.lock().remove(id) else {
            return;
        };
        if value.get("success").and_then(Value::as_bool) == Some(true) {
            let _ = response.send(Ok(value));
        } else {
            let error = value
                .get("error")
                .and_then(Value::as_str)
                .map(str::to_owned)
                .unwrap_or_else(|| format!("{} RPC command failed", flavor.display_name()));
            let _ = response.send(Err(error));
        }
        return;
    }

    if event_type == flavor.session_info_event() {
        let title = value
            .get(flavor.session_info_title_field())
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|title| !title.is_empty());
        let title = title.map(str::to_owned);
        let _ = events.send(DriverEvent::AutoTitleUpdated(title));
        return;
    }

    if event_type == flavor.settled_event() {
        if value.get("isTerminal").and_then(Value::as_bool) == Some(false) {
            return;
        }
        // Every settled run may have spent; nothing else refreshes the
        // session's cost between turns.
        let _ = commands.send(CommandMessage::RefreshSessionCost);
        // A run that ends on an error (or any way short of delivering them)
        // leaves steers queued in Pi. Ask before announcing the end, so the
        // withdrawal is ahead of any prompt the app sends in response.
        let stranded = {
            let mut steers = state.steers.lock();
            steers.run_active = false;
            !steers.waiting.is_empty()
        };
        if stranded {
            let _ = commands.send(CommandMessage::WithdrawQueuedSteers);
        }
        flush_pending_message_text(events, state);
        let cancelled = state.cancel_requested.swap(false, Ordering::SeqCst);
        if cancelled {
            state.failed = false;
            state.pending_error = None;
        } else if value.get("aborted").and_then(Value::as_bool) == Some(true) {
            state.failed = true;
        }
        if state.run_started {
            pending.lock().retain(|_, response| {
                matches!(
                    response,
                    PendingResponse::Request(_) | PendingResponse::Compact(_)
                )
            });
            if state.failed && !state.error_emitted {
                let error = state.pending_error.take().unwrap_or_else(|| {
                    tr!(
                        "errors.provider_complete_turn",
                        provider = flavor.display_name()
                    )
                });
                let _ = events.send(DriverEvent::Error(error));
            }
            let success = !state.failed;
            let completion_token = state.prediction.lock().finish_turn(success && !cancelled);
            let _ = events.send(DriverEvent::TurnFinished {
                success,
                summary: (!success).then(|| {
                    tr!(
                        "errors.provider_complete_turn",
                        provider = flavor.display_name()
                    )
                }),
                completion_token,
            });
        }
        state.reset_turn();
        return;
    }

    match event_type {
        "compaction_start" | "auto_compaction_start" | "manual_compaction_start" => {
            let manual = pending.lock().values().find_map(|entry| match entry {
                PendingResponse::Compact(item) => Some(item.clone()),
                _ => None,
            });
            if let Some(item) = manual {
                state.compaction.seed(item);
            }
            let trigger = match value.get("reason").and_then(Value::as_str) {
                Some("manual") => Some(CompactionTrigger::Manual),
                Some("threshold" | "overflow") => Some(CompactionTrigger::Auto),
                _ if event_type == "auto_compaction_start" => Some(CompactionTrigger::Auto),
                _ if event_type == "manual_compaction_start" => Some(CompactionTrigger::Manual),
                _ => None,
            };
            state.compaction.start(None, trigger, events);
        }
        "compaction_end" | "auto_compaction_end" | "manual_compaction_end" => {
            let manual = pending.lock().values().find_map(|entry| match entry {
                PendingResponse::Compact(item) => Some(item.status),
                _ => None,
            });
            let status = if manual == Some(CompactionStatus::Interrupted)
                || value.get("aborted").and_then(Value::as_bool) == Some(true)
            {
                CompactionStatus::Interrupted
            } else if value.get("result").is_some_and(|result| !result.is_null()) {
                CompactionStatus::Completed
            } else {
                CompactionStatus::Failed
            };
            state.compaction.finish(
                status,
                value.get("result"),
                value
                    .get("errorMessage")
                    .and_then(Value::as_str)
                    .map(str::to_owned),
                events,
            );
            // A manual RPC response refreshes once it settles. Automatic and
            // provider-initiated compactions have no command response to do so.
            if status == CompactionStatus::Completed && manual.is_none() {
                let _ = commands.send(CommandMessage::RefreshContextUsage);
            }
        }
        "command_output" => {
            if let Some(text) = value
                .get("text")
                .and_then(Value::as_str)
                .filter(|text| !text.is_empty())
            {
                let was_idle = !state.run_started;
                if was_idle {
                    let _ = events.send(DriverEvent::TurnStarted);
                }
                // Each command_output is a complete output block, unlike
                // assistant deltas. Keep successive reports separated.
                let _ = events.send(DriverEvent::TextDelta(format!("{text}\n\n")));
                if was_idle
                    && !pending
                        .lock()
                        .values()
                        .any(|response| matches!(response, PendingResponse::Prompt))
                {
                    let _ = events.send(DriverEvent::TurnFinished {
                        success: true,
                        summary: None,
                        completion_token: None,
                    });
                } else if was_idle {
                    state.run_started = true;
                }
            }
        }
        "agent_start" | "turn_start" => {
            state.steers.lock().run_active = true;
            if !state.run_started {
                state.run_started = true;
                state.failed = false;
                let _ = events.send(DriverEvent::TurnStarted);
            }
        }
        "message_start" => {
            if value.pointer("/message/role").and_then(Value::as_str) == Some("assistant") {
                flush_pending_message_text(events, state);
                state.message_saw_text = false;
                state.message_saw_reasoning = false;
                state.reasoning_blocks.clear();
                state.message_is_deepseek = value
                    .get("message")
                    .is_some_and(crate::pi_session::is_deepseek_message);
            }
        }
        "message_update" => {
            let update = value.get("assistantMessageEvent").unwrap_or(&Value::Null);
            state.message_is_deepseek |= value
                .get("message")
                .or_else(|| update.get("partial"))
                .is_some_and(crate::pi_session::is_deepseek_message);
            match update.get("type").and_then(Value::as_str) {
                Some("thinking_start") => {
                    if let Some(index) = update.get("contentIndex").and_then(Value::as_u64) {
                        state.reasoning_block(index, events);
                    }
                }
                Some("text_delta") => {
                    if let Some(delta) = update
                        .get("delta")
                        .and_then(Value::as_str)
                        .filter(|delta| !delta.is_empty())
                    {
                        let may_be_placeholder = state.message_is_deepseek
                            && (!state.message_saw_text || !state.message_pending_text.is_empty());
                        state.message_saw_text = true;
                        if may_be_placeholder {
                            state.message_pending_text.push_str(delta);
                            let text = state.message_pending_text.trim();
                            if state.message_pending_text.len() > MAX_PENDING_PLACEHOLDER_BYTES
                                || (!text.is_empty() && text != ".")
                            {
                                flush_pending_message_text(events, state);
                            }
                        } else {
                            let _ = events.send(DriverEvent::TextDelta(delta.to_owned()));
                        }
                    }
                }
                Some("thinking_delta") => {
                    if let Some(delta) = update
                        .get("delta")
                        .and_then(Value::as_str)
                        .filter(|delta| !delta.is_empty())
                    {
                        flush_pending_message_text(events, state);
                        state.message_saw_reasoning = true;
                        if let Some(index) = update.get("contentIndex").and_then(Value::as_u64) {
                            let (id, complete) = state.reasoning_block_at(index, 0, events);
                            if !*complete {
                                let _ = events.send(DriverEvent::ReasoningBlockDelta {
                                    id: id.clone(),
                                    delta: delta.to_owned(),
                                });
                            }
                        } else {
                            let _ = events.send(DriverEvent::ReasoningDelta(delta.to_owned()));
                        }
                    }
                }
                Some("thinking_end") => {
                    if let Some(index) = update.get("contentIndex").and_then(Value::as_u64) {
                        flush_pending_message_text(events, state);
                        state.finish_reasoning_block(
                            index,
                            update
                                .get("content")
                                .and_then(Value::as_str)
                                .map(str::to_owned),
                            events,
                        );
                    }
                }
                Some("error") => {
                    flush_pending_message_text(events, state);
                    state.failed = true;
                    state.error_emitted = true;
                    state.pending_error = None;
                    let _ = events.send(DriverEvent::Error(pi_error_message(flavor, update)));
                }
                _ => {}
            }
        }
        "message_end" => {
            if value.pointer("/message/role").and_then(Value::as_str) == Some("assistant") {
                // This is the context the next call starts from, not the
                // cumulative billed total for the whole session.
                if let Some(tokens) = value.get("message").and_then(pi_message_context_tokens) {
                    let _ = events.send(DriverEvent::UsageUpdated {
                        context_tokens: Some(tokens),
                        context_window: None,
                    });
                }
                emit_completed_message_fallback(value.get("message"), events, state);
                record_assistant_outcome(value.get("message"), state);
            }
        }
        "turn_end" => {
            record_assistant_outcome(value.get("message"), state);
        }
        "tool_execution_start" | "tool_execution_update" | "tool_execution_end" => {
            // Speculative tools may run before message_end. Leave a possible
            // filler period pending until the completed text confirms it;
            // a later delta may still extend it into ordinary prose.
            let id = value
                .get("toolCallId")
                .and_then(Value::as_str)
                .map(str::to_owned);
            let raw_tool_name = value.get("toolName").and_then(Value::as_str);
            let xdev_call = resolve_pi_xdev_tool(&value);
            let tracked = id.as_ref().and_then(|id| state.tools.get(id)).cloned();
            let resolved_tool_name = tracked
                .as_ref()
                .and_then(|tool| tool.tool_name.clone())
                .or_else(|| xdev_call.as_ref().map(|call| call.tool_name.clone()))
                .or_else(|| raw_tool_name.map(str::to_owned));
            let (kind, mut title) = tracked
                .as_ref()
                .map(|tool| (tool.kind, tool.title.clone()))
                .or_else(|| {
                    xdev_call
                        .as_ref()
                        .map(|call| (call.kind, call.title.clone()))
                })
                .unwrap_or_else(|| {
                    resolved_tool_name
                        .as_deref()
                        .map(|tool_name| (classify_tool(tool_name), tool_title(tool_name)))
                        .unwrap_or_else(|| (ActivityKind::Tool, tr!("activity.tool")))
                });
            let effective_args = xdev_call
                .as_ref()
                .and_then(|call| call.arguments.as_ref())
                .or_else(|| value.get("args"));
            if (event_type == "tool_execution_start" || tracked.is_none())
                && let Some(input_title) = activity::input_title(effective_args)
            {
                title = input_title;
            }
            if let Some(id) = id.as_ref() {
                if event_type == "tool_execution_start"
                    || (tracked.is_none() && event_type == "tool_execution_update")
                {
                    state.tools.insert(
                        id.clone(),
                        PiTrackedTool {
                            kind,
                            title: title.clone(),
                            tool_name: resolved_tool_name.clone(),
                            saw_end: false,
                            settled_async: None,
                        },
                    );
                }
            }
            let arguments = (event_type == "tool_execution_start")
                .then_some(effective_args)
                .flatten();
            let mut output = match event_type {
                "tool_execution_update" => value.get("partialResult").cloned(),
                "tool_execution_end" => value.get("result").cloned(),
                _ => None,
            };
            let mut complete = event_type == "tool_execution_end";
            let mut failed = value.get("isError").and_then(Value::as_bool) == Some(true);
            if !failed {
                failed = value
                    .pointer("/partialResult/isError")
                    .or_else(|| value.pointer("/result/isError"))
                    .and_then(Value::as_bool)
                    == Some(true);
            }
            let async_state = value
                .pointer("/partialResult/details/async/state")
                .or_else(|| value.pointer("/result/details/async/state"))
                .and_then(Value::as_str);
            match async_state {
                Some("running") => {
                    if event_type == "tool_execution_end"
                        && let Some((settled_output, settled_failed)) = tracked
                            .as_ref()
                            .and_then(|tool| tool.settled_async.as_ref())
                    {
                        output = Some(settled_output.clone());
                        failed = *settled_failed;
                        complete = true;
                    } else {
                        complete = false;
                        if event_type == "tool_execution_end"
                            && let Some(id) = id.as_ref()
                            && let Some(entry) = state.tools.get_mut(id)
                        {
                            entry.saw_end = true;
                        }
                    }
                }
                Some("completed") => {
                    complete = true;
                    if event_type == "tool_execution_update"
                        && !tracked.as_ref().is_some_and(|tool| tool.saw_end)
                        && let Some(id) = id.as_ref()
                        && let Some(entry) = state.tools.get_mut(id)
                    {
                        entry.settled_async = output.clone().map(|out| (out, failed));
                    }
                }
                Some("failed" | "cancelled") => {
                    complete = true;
                    failed = true;
                    if event_type == "tool_execution_update"
                        && !tracked.as_ref().is_some_and(|tool| tool.saw_end)
                        && let Some(id) = id.as_ref()
                        && let Some(entry) = state.tools.get_mut(id)
                    {
                        entry.settled_async = output.clone().map(|out| (out, true));
                    }
                }
                _ => {}
            }
            let mut item = activity::tool_activity(
                id.clone(),
                kind,
                title,
                arguments,
                output.as_ref(),
                output.as_ref(),
                failed,
                complete,
            )
            .with_tool_name(resolved_tool_name.as_deref());
            if async_state == Some("running") && !complete {
                item.complete = false;
            }
            let _ = events.send(DriverEvent::RichActivity(item));
            if let Some(id) = id {
                let finish_tracking = (event_type == "tool_execution_end" && complete)
                    || (event_type == "tool_execution_update"
                        && matches!(async_state, Some("completed" | "failed" | "cancelled"))
                        && tracked.as_ref().is_some_and(|tool| tool.saw_end));
                if finish_tracking {
                    state.tools.remove(&id);
                }
            }
        }
        "queue_update" => {
            let steering = value
                .get("steering")
                .and_then(Value::as_array)
                .map_or(0, Vec::len);
            // Pi pops a steer from its queue right before the user message
            // that carries it into the run, so the transcript shows it there.
            for message in state.steers.lock().observe(steering) {
                let _ = events.send(DriverEvent::SteerAccepted { message });
            }
        }
        "auto_retry_start" => {
            state.error_emitted = false;
        }
        "auto_retry_end" => {
            if value.get("success").and_then(Value::as_bool) == Some(true) {
                state.failed = false;
                state.pending_error = None;
                state.error_emitted = false;
            } else {
                state.failed = true;
                state.error_emitted = true;
                let message = value
                    .get("finalError")
                    .and_then(Value::as_str)
                    .map(unwrap_pi_provider_error)
                    .filter(|message| !message.trim().is_empty())
                    .or_else(|| state.pending_error.take())
                    .unwrap_or_else(|| {
                        format!("{} exhausted its automatic retries", flavor.display_name())
                    });
                state.pending_error = None;
                let _ = events.send(DriverEvent::Error(message));
            }
        }
        "extension_ui_request" => {
            if value.get("statusKey").and_then(Value::as_str) == Some(PI_PREDICTION_STATUS_KEY) {
                if let Some(event) = state.prediction.lock().answer(&value) {
                    let _ = events.send(event);
                }
                return;
            }
            // Fire-and-forget methods expect no response. A notice or status
            // line is only for a session someone is watching.
            match pi_extension_notice(&value) {
                Some(PiExtensionNotice::Event(event)) => {
                    if state.asks_user {
                        let _ = events.send(event);
                    }
                    return;
                }
                Some(PiExtensionNotice::Ignored) => return,
                None => {}
            }
            if let Some(request) = pi_subagent_request(&value) {
                let _ = events.send(DriverEvent::SubagentRequested(request));
                return;
            }
            if let Some(result) = pi_host_tool_request(
                &value,
                &state.enabled_host_tools,
                &state.enabled_daemon_tools,
            ) {
                match result {
                    Ok(PiRakuToolRequest::Host(request)) => {
                        let _ = events.send(DriverEvent::HostToolRequested(request));
                    }
                    Ok(PiRakuToolRequest::Daemon(request)) => {
                        let _ = events.send(DriverEvent::DaemonToolRequested(request));
                    }
                    Err(request_id) => {
                        if !request_id.is_empty() {
                            let _ =
                                commands.send(CommandMessage::CancelExtensionRequest(request_id));
                        }
                    }
                }
                return;
            }
            if let Some((request_id, questions)) = pi_user_input_request(&value) {
                if questions.is_empty() {
                    let _ = commands.send(CommandMessage::CancelExtensionRequest(request_id));
                } else {
                    let _ = events.send(DriverEvent::UserInputRequested {
                        request_id,
                        questions,
                        delivery: UserInputDelivery::Request,
                    });
                }
                return;
            }
            // Any other extension's dialog — `ctx.ui.input` and its
            // siblings — gets the same form when this session has a user
            // watching it; non-interactive sessions (subagents, side chats,
            // automations) fall through and cancel it immediately.
            if state.asks_user
                && let Some((request_id, dialog, question)) = pi_extension_dialog(flavor, &value)
            {
                let _ = commands.send(CommandMessage::TrackDialog {
                    id: request_id.clone(),
                    dialog,
                });
                let _ = events.send(DriverEvent::UserInputRequested {
                    request_id,
                    questions: vec![question],
                    delivery: UserInputDelivery::CancellableRequest,
                });
                return;
            }
            let method = value.get("method").and_then(Value::as_str);
            let id = value.get("id").and_then(Value::as_str);
            if matches!(method, Some("select" | "confirm" | "input" | "editor"))
                && let Some(id) = id
            {
                let _ = commands.send(CommandMessage::CancelExtensionRequest(id.to_owned()));
            }
        }
        "extension_error" => {
            let _ = events.send(DriverEvent::Error(pi_error_message(flavor, &value)));
        }
        _ => {}
    }
}

/// Longest extension notice Raku keeps; the transcript row folds the rest.
const MAX_EXTENSION_NOTICE_CHARS: usize = 2_000;
/// Longest extension status key and text; a status is one footer line.
const MAX_EXTENSION_STATUS_KEY_CHARS: usize = 64;
const MAX_EXTENSION_STATUS_CHARS: usize = 200;

enum PiExtensionNotice {
    Event(DriverEvent),
    /// A fire-and-forget method Raku deliberately does not show.
    Ignored,
}

/// Pi's fire-and-forget extension UI methods. `notify` and `setStatus` become
/// plain-text events — Pi forwards `ctx.ui.theme` styling as raw ANSI escapes,
/// which are stripped here. `setTitle` is ignored because Raku owns window
/// titles and already follows `session_info_changed`; `setWidget` and
/// `set_editor_text` are not supported yet. `None` means a dialog.
fn pi_extension_notice(value: &Value) -> Option<PiExtensionNotice> {
    let clean = |text: &str, max: usize| {
        let text = crate::model::strip_ansi(text);
        let text = text.trim();
        let mut clipped = text.chars().take(max).collect::<String>();
        if clipped.len() < text.len() {
            clipped.push('…');
        }
        clipped
    };
    match value.get("method").and_then(Value::as_str)? {
        "notify" => {
            let message = value
                .get("message")
                .and_then(Value::as_str)
                .map(|message| clean(message, MAX_EXTENSION_NOTICE_CHARS))
                .filter(|message| !message.is_empty());
            let level = match value.get("notifyType").and_then(Value::as_str) {
                Some("warning") => crate::model::NoticeLevel::Warning,
                Some("error") => crate::model::NoticeLevel::Error,
                _ => crate::model::NoticeLevel::Info,
            };
            Some(match message {
                Some(message) => {
                    PiExtensionNotice::Event(DriverEvent::ExtensionNotice { level, message })
                }
                None => PiExtensionNotice::Ignored,
            })
        }
        "setStatus" => {
            let Some(key) = value
                .get("statusKey")
                .and_then(Value::as_str)
                .map(|key| clean(key, MAX_EXTENSION_STATUS_KEY_CHARS))
                .filter(|key| !key.is_empty())
            else {
                return Some(PiExtensionNotice::Ignored);
            };
            // Absent or blank text clears the key.
            let text = value
                .get("statusText")
                .and_then(Value::as_str)
                .map(|text| clean(&text.replace(['\n', '\r'], " "), MAX_EXTENSION_STATUS_CHARS))
                .filter(|text| !text.is_empty());
            Some(PiExtensionNotice::Event(DriverEvent::ExtensionStatus {
                key,
                text,
            }))
        }
        "setTitle" | "setWidget" | "set_editor_text" => Some(PiExtensionNotice::Ignored),
        _ => None,
    }
}

fn flush_pending_message_text(events: &impl DriverEventSink, state: &mut PiStreamState) {
    if !state.message_pending_text.is_empty() {
        let _ = events.send(DriverEvent::TextDelta(std::mem::take(
            &mut state.message_pending_text,
        )));
    }
}

fn publish_commands(
    commands: Vec<raku_protocol::composer::SlashCommand>,
    events: &impl DriverEventSink,
) {
    let commands = commands
        .into_iter()
        .map(|command| ReportedCommand {
            name: command.name,
            description: command.description,
            scope: Some(command.scope),
            argument_hint: command.argument_hint,
        })
        .collect();
    let _ = events.send(DriverEvent::AvailableCommands(commands));
}

fn emit_completed_message_fallback(
    message: Option<&Value>,
    events: &impl DriverEventSink,
    state: &mut PiStreamState,
) {
    let placeholder = message.is_some_and(crate::pi_session::is_deepseek_tool_placeholder);
    if placeholder {
        state.message_pending_text.clear();
    } else {
        flush_pending_message_text(events, state);
    }
    let Some(content) = message
        .and_then(|message| message.get("content"))
        .and_then(Value::as_array)
    else {
        return;
    };
    let emit_text = !state.message_saw_text && !placeholder;
    let emit_reasoning = !state.message_saw_reasoning;
    for (index, block) in content.iter().enumerate() {
        match block.get("type").and_then(Value::as_str) {
            Some("text") if emit_text => {
                if let Some(text) = block
                    .get("text")
                    .and_then(Value::as_str)
                    .filter(|text| !text.is_empty())
                {
                    state.message_saw_text = true;
                    let _ = events.send(DriverEvent::TextDelta(text.to_owned()));
                }
            }
            Some("thinking") if !state.reasoning_blocks.is_empty() || emit_reasoning => {
                // Snapshot-only blocks have no observed start. Preserve their
                // boundaries and final text without inventing a one-second duration.
                state.reasoning_block_at(index as u64, 0, events);
                state.finish_reasoning_block(
                    index as u64,
                    block
                        .get("thinking")
                        .and_then(Value::as_str)
                        .map(str::to_owned),
                    events,
                );
            }
            _ => {}
        }
    }
}

fn record_assistant_outcome(message: Option<&Value>, state: &mut PiStreamState) {
    let Some(message) = message else {
        return;
    };
    if message.get("role").and_then(Value::as_str) != Some("assistant") {
        return;
    }
    match message.get("stopReason").and_then(Value::as_str) {
        Some("error") => {
            state.failed = true;
            if !state.error_emitted
                && let Some(error) = pi_optional_error_message(message)
            {
                state.pending_error = Some(error);
            }
        }
        Some("aborted") => {
            if !state.cancel_requested.load(Ordering::SeqCst) {
                state.failed = true;
                if !state.error_emitted
                    && let Some(error) = pi_optional_error_message(message)
                {
                    state.pending_error = Some(error);
                }
            }
        }
        Some(_) => {
            state.failed = false;
            state.pending_error = None;
            state.error_emitted = false;
        }
        None => {}
    }
}

fn pi_optional_error_message(value: &Value) -> Option<String> {
    value
        .get("error")
        .and_then(Value::as_str)
        .or_else(|| value.get("errorMessage").and_then(Value::as_str))
        .or_else(|| value.get("reason").and_then(Value::as_str))
        .map(unwrap_pi_provider_error)
        .filter(|message| !message.trim().is_empty())
}

fn unwrap_pi_provider_error(raw: &str) -> String {
    let trimmed = raw.trim();
    if !trimmed.starts_with('{') {
        return raw.to_owned();
    }
    let Ok(mut current) = serde_json::from_str::<Value>(trimmed) else {
        return raw.to_owned();
    };
    let mut fallback_code: Option<u64> = None;
    let mut fallback_status: Option<String> = None;

    for _ in 0..4 {
        let obj = current
            .get("error")
            .filter(|inner| inner.is_object())
            .unwrap_or(&current);
        if let Some(code) = obj.get("code").and_then(Value::as_u64) {
            fallback_code = Some(code);
        }
        if let Some(status) = obj
            .get("status")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            fallback_status = Some(status.to_owned());
        }
        let Some(message) = obj
            .get("message")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        else {
            break;
        };
        if message.starts_with('{')
            && let Ok(inner) = serde_json::from_str::<Value>(message)
            && inner.is_object()
        {
            current = inner;
            continue;
        }
        return match (fallback_code, fallback_status.as_deref()) {
            (Some(code), Some(status)) => format!("{code} {status}: {message}"),
            (Some(code), None) => format!("{code}: {message}"),
            (None, Some(status)) => format!("{status}: {message}"),
            (None, None) => message.to_owned(),
        };
    }

    raw.to_owned()
}

fn pi_error_message(flavor: PiFlavor, value: &Value) -> String {
    pi_optional_error_message(value).unwrap_or_else(|| {
        tr!(
            "errors.provider_reported_error",
            provider = flavor.display_name()
        )
    })
}

struct PiXdevCall {
    kind: ActivityKind,
    title: String,
    tool_name: String,
    arguments: Option<Value>,
}

/// Unwraps Oh My Pi's `xd://<tool>` virtual device transport (`read xd://...`
/// for help/catalog and `write xd://<tool>` with JSON `content` for execution)
/// into the underlying tool identity and arguments.
fn resolve_pi_xdev_tool(value: &Value) -> Option<PiXdevCall> {
    if let Some(args) = value.get("args")
        && let Some(raw_path) = args.get("path").and_then(Value::as_str)
        && let Some((device, has_query)) = crate::model::parse_xdev_uri(raw_path)
    {
        if !device.is_empty() && !has_query && args.get("content").is_some() {
            let arguments = args
                .get("content")
                .and_then(Value::as_str)
                .and_then(|content| serde_json::from_str::<Value>(content.trim()).ok());
            return Some(PiXdevCall {
                kind: classify_tool(device),
                title: tool_title(device),
                tool_name: device.to_owned(),
                arguments,
            });
        }
        return Some(PiXdevCall {
            kind: ActivityKind::Tool,
            title: if device.is_empty() {
                "xd://".to_owned()
            } else {
                tool_title(device)
            },
            tool_name: if device.is_empty() {
                "xdev".to_owned()
            } else {
                device.to_owned()
            },
            arguments: None,
        });
    }

    let xdev = value
        .pointer("/partialResult/details/xdev")
        .or_else(|| value.pointer("/result/details/xdev"))?;
    let device = xdev
        .get("tool")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|device| !device.is_empty())?;
    let mode = xdev.get("mode").and_then(Value::as_str);
    if mode == Some("execute") && device != "*" {
        Some(PiXdevCall {
            kind: classify_tool(device),
            title: tool_title(device),
            tool_name: device.to_owned(),
            arguments: xdev.get("args").cloned(),
        })
    } else {
        Some(PiXdevCall {
            kind: ActivityKind::Tool,
            title: if device == "*" {
                "xd://".to_owned()
            } else {
                tool_title(device)
            },
            tool_name: if device == "*" {
                "xdev".to_owned()
            } else {
                device.to_owned()
            },
            arguments: None,
        })
    }
}

fn classify_tool(name: &str) -> ActivityKind {
    ActivityKind::from_tool_name(name)
}

fn tool_title(name: &str) -> String {
    match name.to_ascii_lowercase().as_str() {
        "bash" => tr!("activity.run_command"),
        "edit" => tr!("activity.edit_file"),
        "write" => tr!("activity.write_file"),
        "read" => tr!("activity.read_file"),
        "grep" => tr!("activity.search_files"),
        "find" => tr!("activity.find_files"),
        "ls" => tr!("activity.list_files"),
        _ => name.to_owned(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_read_only_side_chat_allows_only_reading_tools() {
        let mut command = std::process::Command::new("/usr/bin/true");
        configure_pi_read_only_command(&mut command, super::super::SIDE_CHAT_INSTRUCTIONS, &[], &[]);
        let arguments = command
            .get_args()
            .map(|argument| argument.to_string_lossy().into_owned())
            .collect::<Vec<_>>();
        assert!(arguments.windows(2).any(
            |pair| pair[0] == "--tools" && pair[1].starts_with("read,grep,find,ls,web_search")
        ));
        assert!(arguments.contains(&"--no-mcp".to_owned()));
        assert!(arguments.contains(&"--no-skills".to_owned()));

        let mut with_history = std::process::Command::new("/usr/bin/true");
        configure_pi_read_only_command(
            &mut with_history,
            super::super::SIDE_CHAT_INSTRUCTIONS,
            &[],
            &[crate::model::DaemonToolKind::History],
        );
        let with_history_args = with_history
            .get_args()
            .map(|argument| argument.to_string_lossy().into_owned())
            .collect::<Vec<_>>();
        assert!(
            with_history_args
                .windows(2)
                .any(|pair| pair[0] == "--tools" && pair[1].ends_with(",session_history"))
        );

        let payload = json!({
            "method": "input",
            "id": "pi-req-1",
            "title": PI_HOST_TOOL_REQUEST_TITLE,
            "placeholder": serde_json::to_string(&json!({
                "callId": "pi-call-1",
                "tool": "session_history",
                "arguments": { "action": "overview" },
            })).unwrap(),
        });
        let Some(Ok(PiRakuToolRequest::Daemon(req))) = pi_host_tool_request(
            &payload,
            &[],
            &[crate::model::DaemonToolKind::History],
        ) else {
            panic!("expected PiRakuToolRequest::Daemon");
        };
        assert_eq!(req.request_id, "pi-req-1");
        assert_eq!(req.call_id.as_deref(), Some("pi-call-1"));
        assert_eq!(req.tool, crate::model::DaemonToolKind::History);
        assert_eq!(req.arguments["action"], "overview");
    }

    #[test]
    fn a_moved_session_file_is_rebound_to_its_new_directory() {
        let root = std::env::temp_dir().join(format!("raku-pi-rebind-{}", uuid::Uuid::new_v4()));
        let (source, target) = (root.join("source"), root.join("target"));
        std::fs::create_dir_all(&source).unwrap();
        std::fs::create_dir_all(&target).unwrap();
        let file = root.join("session.jsonl");
        let entry = r#"{"type":"message","id":"a","message":{"content":"in /source"}}"#;
        let original = format!(
            "{}\n{entry}\n",
            json!({"type": "session", "id": "s", "cwd": source})
        );
        std::fs::write(&file, &original).unwrap();

        rebind_session_directory(&file, &source).unwrap();
        assert_eq!(std::fs::read_to_string(&file).unwrap(), original);

        rebind_session_directory(&file, &target).unwrap();
        let moved = std::fs::read_to_string(&file).unwrap();
        let (header, rest) = moved.split_once('\n').unwrap();
        let header: Value = serde_json::from_str(header).unwrap();
        assert_eq!(header["cwd"], json!(target));
        assert_eq!(header["id"], "s");
        assert_eq!(rest, format!("{entry}\n"));
        assert_eq!(
            std::fs::read_dir(&root).unwrap().count(),
            3,
            "no temporary file is left behind"
        );

        rebind_session_directory(&root.join("missing.jsonl"), &target).unwrap();
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn only_a_session_file_with_recorded_tools_gets_tool_modifiers() {
        let directory =
            std::env::temp_dir().join(format!("raku-pi-tools-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&directory).unwrap();
        let recorded = directory.join("recorded.jsonl");
        std::fs::write(
            &recorded,
            concat!(
                r#"{"type":"session","version":3,"id":"s"}"#,
                "\n",
                r#"{"type":"message","message":{"role":"system","content":[],"toolsAdded":[{"name":"read"},{"name":"ls"}],"toolsRemoved":[]}}"#,
                "\n",
            ),
        )
        .unwrap();
        let unrecorded = directory.join("unrecorded.jsonl");
        std::fs::write(
            &unrecorded,
            concat!(
                r#"{"type":"session","version":3,"id":"s"}"#,
                "\n",
                r#"{"type":"message","message":{"role":"user","content":"toolsAdded"}}"#,
                "\n",
            ),
        )
        .unwrap();

        assert!(session_records_tools(&recorded));
        assert!(!session_records_tools(&unrecorded));
        assert!(!session_records_tools(&directory.join("missing.jsonl")));
        assert!(
            PI_FULL_TOOL_MODIFIERS
                .split(',')
                .all(|entry| entry.starts_with('+')),
            "a plain name would make the list an allowlist and drop extension tools"
        );
        std::fs::remove_dir_all(directory).ok();
    }
    use crate::model::RuntimeMode;
    use crossbeam_channel::TryRecvError;

    #[test]
    fn native_compaction_response_is_metadata_and_never_an_assistant_turn() {
        let (pending, commands, command_rx, mut state) = harness();
        let (events, received) = unbounded();
        let item = ContextCompaction::new("manual", Some(CompactionTrigger::Manual), 1000);
        pending
            .lock()
            .insert("rpc-compact".into(), PendingResponse::Compact(item));
        for frame in [
            json!({"type":"compaction_start","reason":"manual"}),
            json!({"type":"compaction_end","reason":"manual","result":{"summary":"Keep the public API stable","tokensBefore":120000,"estimatedTokensAfter":16000},"aborted":false}),
            json!({"type":"response","id":"rpc-compact","command":"compact","success":true,"data":{"summary":"Keep the public API stable","tokensBefore":120000,"estimatedTokensAfter":16000}}),
        ] {
            handle_pi_message(
                PiFlavor::Pi,
                frame,
                &pending,
                &commands,
                &events,
                &mut state,
            );
        }
        let seen = received.try_iter().collect::<Vec<_>>();
        assert!(
            seen.iter()
                .all(|event| matches!(event, DriverEvent::CompactionUpdated(_)))
        );
        let record = state.compaction.current.unwrap();
        assert_eq!(record.id, "manual");
        assert_eq!(record.status, CompactionStatus::Completed);
        assert_eq!(record.after_tokens, Some(16000));
        assert!(record.after_tokens_estimated);
        assert_eq!(
            record.summary.as_deref(),
            Some("Keep the public API stable")
        );
        assert!(matches!(
            command_rx.try_recv(),
            Ok(CommandMessage::RefreshContextUsage)
        ));
        assert!(command_rx.is_empty());
    }

    #[test]
    fn compaction_events_refresh_usage_without_generating_an_assistant_turn() {
        for manual in [false, true] {
            let (pending, commands, command_rx, mut state) = harness();
            let (events, received) = unbounded();
            if manual {
                pending.lock().insert(
                    "rpc-compact".into(),
                    PendingResponse::Compact(ContextCompaction::new(
                        "manual",
                        Some(CompactionTrigger::Manual),
                        1000,
                    )),
                );
            }
            // Compaction returns its instruction envelope, without the
            // tokensAfter count it writes into the native session file.
            let result = json!({
                "summary": "Resume prior conversation. Earlier turns archived under HISTORY below, oldest→newest.\n\nHISTORY\n===================",
                "shortSummary": "Archived 10,120 chars of history onto 0 snapcompact frames (+10,120 chars as text)",
                "firstKeptEntryId": "kept",
                "tokensBefore": 30113,
                "preserveData": {"snapcompact": {"frames": [], "text": "archived history"}}
            });
            for frame in [
                json!({"type": if manual { "manual_compaction_start" } else { "auto_compaction_start" }}),
                json!({"type": if manual { "manual_compaction_end" } else { "auto_compaction_end" }, "result": result, "aborted": false}),
            ] {
                handle_pi_message(
                    PiFlavor::Pi,
                    frame,
                    &pending,
                    &commands,
                    &events,
                    &mut state,
                );
            }
            if manual {
                assert!(
                    command_rx.is_empty(),
                    "refresh once the RPC response settles"
                );
                handle_pi_message(
                    PiFlavor::Pi,
                    json!({"type":"response", "id":"rpc-compact", "command":"compact", "success":true, "data":result}),
                    &pending,
                    &commands,
                    &events,
                    &mut state,
                );
            }
            let item = state.compaction.current.unwrap();
            assert_eq!(item.status, CompactionStatus::Completed);
            assert_eq!(
                item.trigger,
                Some(if manual {
                    CompactionTrigger::Manual
                } else {
                    CompactionTrigger::Auto
                })
            );
            assert_eq!(item.before_tokens, Some(30113));
            assert_eq!(item.after_tokens, None);
            assert!(!item.summary_for_display().unwrap().contains("HISTORY"));
            assert!(
                received
                    .try_iter()
                    .all(|event| matches!(event, DriverEvent::CompactionUpdated(_)))
            );
            assert!(matches!(
                command_rx.try_recv(),
                Ok(CommandMessage::RefreshContextUsage)
            ));
            assert!(command_rx.is_empty());
        }
    }

    #[test]
    fn cancelled_manual_compaction_response_preserves_interrupted_status() {
        let (pending, commands, command_rx, mut state) = harness();
        let (events, received) = unbounded();
        let item = ContextCompaction::new("manual", Some(CompactionTrigger::Manual), 1);
        state.compaction.seed(item.clone());
        pending
            .lock()
            .insert("rpc-compact".into(), PendingResponse::Compact(item));
        interrupt_pending_compactions(&pending, &events);
        handle_pi_message(
            PiFlavor::Pi,
            json!({"type":"manual_compaction_end", "result":{"summary":"A late result"}, "aborted":false}),
            &pending,
            &commands,
            &events,
            &mut state,
        );
        handle_pi_message(
            PiFlavor::Pi,
            json!({"type":"response","id":"rpc-compact","command":"compact","success":false,"error":"Compaction aborted"}),
            &pending,
            &commands,
            &events,
            &mut state,
        );
        let records = received.try_iter().collect::<Vec<_>>();
        assert!(
            records
                .iter()
                .all(|event| matches!(event, DriverEvent::CompactionUpdated(item)
            if item.status == CompactionStatus::Interrupted && item.error.is_none()))
        );
        assert_eq!(
            state.compaction.current.as_ref().unwrap().status,
            CompactionStatus::Interrupted
        );
        assert!(command_rx.is_empty());
    }

    #[test]
    fn a_settled_user_turn_is_predicted_once_through_the_extension() {
        let (pending, commands, _command_rx, mut state) = harness();
        let (events, event_rx) = unbounded();
        let prediction = state.prediction.clone();
        prediction.lock().available = true;
        let mut feed = |frame: Value| {
            handle_pi_message(
                PiFlavor::Pi,
                frame,
                &pending,
                &commands,
                &events,
                &mut state,
            );
            event_rx.try_iter().collect::<Vec<_>>()
        };
        let token = |events: Vec<DriverEvent>| {
            events.into_iter().find_map(|event| match event {
                DriverEvent::TurnFinished {
                    completion_token, ..
                } => Some(completion_token),
                _ => None,
            })
        };
        let status = |token: u64, text: Value| {
            json!({
                "type": "extension_ui_request",
                "id": "ui-1",
                "method": "setStatus",
                "statusKey": PI_PREDICTION_STATUS_KEY,
                "statusText": json!({"token": token, "text": text}).to_string(),
            })
        };

        // A run an extension started has no prompt of the user's to follow.
        feed(json!({"type": "agent_start"}));
        assert_eq!(token(feed(json!({"type": "agent_settled"}))), Some(None));

        prediction.lock().begin_turn("add slugify");
        feed(json!({"type": "agent_start"}));
        let settled = token(feed(json!({"type": "agent_settled"})))
            .unwrap()
            .unwrap();
        assert_eq!(prediction.lock().request(settled + 1), None);
        let command = prediction.lock().request(settled).unwrap();
        assert!(command.starts_with("/raku-predict-next {"));
        assert_eq!(prediction.lock().request(settled), None);

        // The answer becomes a prediction, never a status line.
        assert!(matches!(
            feed(status(settled, json!("Add unit tests"))).as_slice(),
            [DriverEvent::PromptSuggestionUpdated { completion_token, text: Some(text) }]
                if *completion_token == settled && text == "Add unit tests"
        ));
        assert!(feed(status(settled, json!("Add unit tests"))).is_empty());

        // Stopped, cancelled, and abstaining turns show nothing.
        prediction.lock().begin_turn("more");
        feed(json!({"type": "agent_start"}));
        assert_eq!(
            token(feed(json!({"type": "agent_settled", "aborted": true}))),
            Some(None)
        );
        prediction.lock().begin_turn("more");
        feed(json!({"type": "agent_start"}));
        let settled = token(feed(json!({"type": "agent_settled"})))
            .unwrap()
            .unwrap();
        prediction.lock().request(settled).unwrap();
        assert!(prediction.lock().cancel(settled));
        assert!(feed(status(settled, json!("too late"))).is_empty());
        assert!(!prediction.lock().cancel(settled));
    }

    /// Runs the installed Pi on the signed-in account:
    /// `cargo test -p raku-core live_pi_prediction -- --ignored --nocapture`.
    #[test]
    #[ignore = "needs a signed-in Pi and spends quota"]
    fn live_pi_prediction() {
        let host = std::env::temp_dir().join("raku-prediction-probe/MacOS/raku");
        std::fs::create_dir_all(host.parent().unwrap()).unwrap();
        let bundled = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../resources/pi");
        for directory in ["Resources/pi", "resources/pi"] {
            let directory = host.parent().unwrap().parent().unwrap().join(directory);
            std::fs::create_dir_all(&directory).unwrap();
            for file in std::fs::read_dir(&bundled).unwrap().flatten() {
                std::fs::copy(file.path(), directory.join(file.file_name())).unwrap();
            }
        }
        // SAFETY: tests that read this variable are ignored by default and
        // run one at a time when asked for.
        unsafe { std::env::set_var(crate::APP_EXECUTABLE_ENV, &host) };

        let (events, event_rx) = crate::driver::test_event_channel();
        let driver = PiDriver::start(
            DriverStartOptions {
                binary: crate::command_env::find_executable("pi").expect("Pi is installed"),
                cwd: std::env::temp_dir(),
                mode: crate::model::RuntimeMode::FullAccess,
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
                composer_predictions_enabled: true,
            },
            events,
        )
        .unwrap();
        driver.prompt(
            "Without using tools, name the two steps to add a tested slugify helper, \
             then offer to do step one."
                .into(),
        );
        let deadline = std::time::Instant::now() + Duration::from_secs(50);
        let mut settled = None;
        let mut session_file = None;
        while std::time::Instant::now() < deadline {
            match event_rx.recv_timeout(Duration::from_millis(200)) {
                Ok(DriverEvent::Connected {
                    provider_cursor: Some(cursor),
                }) => session_file = PiFlavor::Pi.session_file_from_cursor(&cursor).cloned(),
                Ok(DriverEvent::AvailableCommands(commands)) => {
                    assert!(
                        commands
                            .iter()
                            .all(|command| command.name != PI_PREDICTION_COMMAND)
                    );
                }
                Ok(DriverEvent::TurnFinished {
                    completion_token, ..
                }) => {
                    settled = completion_token;
                    driver.request_prompt_suggestion(completion_token.expect("a token"));
                }
                Ok(DriverEvent::PromptSuggestionUpdated { text, .. }) => {
                    println!("{text:?}");
                    break;
                }
                Ok(DriverEvent::Error(error)) => panic!("{error}"),
                _ => {}
            }
            // A model may abstain; the answer still has to release the slot.
            if settled.is_some()
                && driver.prediction.lock().ready.is_none()
                && driver.prediction.lock().in_flight.is_none()
                && event_rx.is_empty()
            {
                println!("abstained");
                break;
            }
        }
        assert!(settled.is_some());
        assert!(driver.prediction.lock().in_flight.is_none());
        drop(driver);
        if let Some(session_file) = session_file {
            let _ = std::fs::remove_file(session_file);
        }
    }

    #[test]
    fn an_unanswered_prediction_releases_its_slot() {
        let prediction = SharedPrediction::default();
        let token = {
            let mut prediction = prediction.lock();
            prediction.available = true;
            prediction.begin_turn("add slugify");
            let token = prediction.finish_turn(true).unwrap();
            prediction.request(token).unwrap();
            assert!(prediction.in_flight.is_some());
            token
        };
        // A timer left over from an earlier turn must not touch this one.
        expire_prediction(&prediction, token - 1, Duration::ZERO);
        thread::sleep(Duration::from_millis(50));
        assert!(prediction.lock().in_flight.is_some());

        expire_prediction(&prediction, token, Duration::ZERO);
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while prediction.lock().in_flight.is_some() {
            assert!(std::time::Instant::now() < deadline);
            thread::sleep(Duration::from_millis(5));
        }
    }

    #[test]
    fn nothing_is_asked_when_the_prediction_extension_did_not_load() {
        let mut prediction = PiPrediction::default();
        prediction.begin_turn("add slugify");
        assert_eq!(prediction.finish_turn(true), None);
        assert_eq!(prediction.request(1), None);
    }

    #[test]
    fn local_slash_command_output_and_completion_do_not_need_an_agent_turn() {
        let (pending, commands, _command_rx, mut state) = harness();
        let (events, event_rx) = unbounded();
        send_prompt(&mut Vec::new(), &pending, &mut 0, "/context", Vec::new()).unwrap();
        for frame in [
            json!({"type": "response", "id": "raku-1", "command": "prompt", "success": true}),
            json!({"type": "command_output", "text": "Available commands\n"}),
            json!({"type": "command_output", "text": "/compact"}),
            json!({"type": "response", "id": "raku-1", "command": "prompt", "success": true, "data": {"agentInvoked": false}}),
            json!({"type": "agent_settled"}),
        ] {
            handle_pi_message(
                PiFlavor::Pi,
                frame,
                &pending,
                &commands,
                &events,
                &mut state,
            );
        }
        assert!(matches!(event_rx.recv().unwrap(), DriverEvent::TurnStarted));
        assert!(
            matches!(event_rx.recv().unwrap(), DriverEvent::TextDelta(text) if text == "Available commands\n\n\n")
        );
        assert!(
            matches!(event_rx.recv().unwrap(), DriverEvent::TextDelta(text) if text == "/compact\n\n")
        );
        assert!(matches!(
            event_rx.recv().unwrap(),
            DriverEvent::TurnFinished { success: true, .. }
        ));
        assert!(event_rx.try_recv().is_err());
        assert!(pending.lock().is_empty());
    }

    /// Newer `pi` builds report local-only completion as `disposition:
    /// "handled"` instead of the older `agentInvoked: false`. A command like
    /// `/curator` that answers in one response (no separate `agentInvoked`
    /// follow-up) must still settle the turn instead of hanging forever.
    #[test]
    fn disposition_handled_settles_the_turn_without_an_agent_invoked_field() {
        let (pending, commands, _command_rx, mut state) = harness();
        let (events, event_rx) = unbounded();
        send_prompt(&mut Vec::new(), &pending, &mut 0, "/curator", Vec::new()).unwrap();
        for frame in [
            json!({
                "type": "message_start",
                "message": {
                    "role": "custom",
                    "customType": "curator-config",
                    "content": [{"type": "text", "text": "Curator disabled — web_search will return raw results"}],
                    "display": true,
                },
            }),
            json!({
                "id": "raku-1",
                "type": "response",
                "command": "prompt",
                "success": true,
                "data": {"disposition": "handled"},
            }),
            json!({"type": "agent_settled"}),
        ] {
            handle_pi_message(
                PiFlavor::Pi,
                frame,
                &pending,
                &commands,
                &events,
                &mut state,
            );
        }
        assert!(matches!(event_rx.recv().unwrap(), DriverEvent::TurnStarted));
        assert!(matches!(
            event_rx.recv().unwrap(),
            DriverEvent::TurnFinished { success: true, .. }
        ));
        assert!(event_rx.try_recv().is_err());
        assert!(pending.lock().is_empty());
    }

    #[test]
    fn asynchronous_prompt_errors_settle_only_the_current_prompt() {
        let (pending, commands, _command_rx, mut state) = harness();
        let (events, event_rx) = unbounded();
        let mut next = 0;
        let mut wire = Vec::new();
        send_prompt(&mut wire, &pending, &mut next, "/old", Vec::new()).unwrap();
        send_prompt(&mut wire, &pending, &mut next, "/new", Vec::new()).unwrap();
        handle_pi_message(
            PiFlavor::Pi,
            json!({"type": "response", "id": "raku-1", "success": false, "error": "stale"}),
            &pending,
            &commands,
            &events,
            &mut state,
        );
        assert!(event_rx.try_recv().is_err());
        handle_pi_message(
            PiFlavor::Pi,
            json!({"type": "response", "id": "raku-2", "success": false, "error": "command failed"}),
            &pending,
            &commands,
            &events,
            &mut state,
        );
        assert!(matches!(event_rx.recv().unwrap(), DriverEvent::TurnStarted));
        assert!(
            matches!(event_rx.recv().unwrap(), DriverEvent::Error(error) if error == "command failed")
        );
        assert!(matches!(
            event_rx.recv().unwrap(),
            DriverEvent::TurnFinished { success: false, .. }
        ));
        assert!(pending.lock().is_empty());
        assert_eq!(String::from_utf8(wire).unwrap().lines().count(), 2);
    }
    fn harness() -> (
        PendingResponses,
        Sender<CommandMessage>,
        crossbeam_channel::Receiver<CommandMessage>,
        PiStreamState,
    ) {
        let (commands, receiver) = unbounded();
        (
            Arc::new(Mutex::new(HashMap::new())),
            commands,
            receiver,
            PiStreamState::default(),
        )
    }

    /// Drives the installed Pi RPC through one real provider turn. Ignored by
    /// default because it needs the CLI, credentials, and network access.
    #[test]
    #[ignore = "requires an installed, authenticated pi"]
    fn pi_context_usage_against_the_real_rpc() {
        let binary = crate::command_env::find_executable("pi").expect("pi is not installed");
        let (events, event_rx) = crate::driver::test_event_channel();
        let driver = PiDriver::start(
            DriverStartOptions {
                binary,
                cwd: std::env::temp_dir(),
                mode: crate::model::RuntimeMode::FullAccess,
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
        .expect("the Pi RPC session should start");

        let mut connected = false;
        let mut context_tokens = None;
        let mut context_window = None;
        while let Ok(event) = event_rx.recv_timeout(Duration::from_secs(30)) {
            match event {
                DriverEvent::Connected { .. } => {
                    connected = true;
                    break;
                }
                DriverEvent::Error(error) => panic!("Pi failed to initialize: {error}"),
                _ => {}
            }
        }
        assert!(connected, "Pi never reported its native session");

        driver.prompt("Reply with exactly: OK. Do not use any tools.".into());
        let mut finished = false;
        while let Ok(event) = event_rx.recv_timeout(Duration::from_secs(180)) {
            match event {
                DriverEvent::UsageUpdated {
                    context_tokens: tokens,
                    context_window: window,
                } => {
                    context_tokens = tokens.or(context_tokens);
                    context_window = window.or(context_window);
                }
                DriverEvent::TurnFinished { success, .. } => {
                    assert!(success, "Pi should finish the probe turn");
                    finished = true;
                    break;
                }
                DriverEvent::Error(error) => panic!("Pi reported: {error}"),
                _ => {}
            }
        }

        assert!(finished, "Pi never settled the probe turn");
        assert!(context_tokens.is_some_and(|tokens| tokens > 0));
        assert!(context_window.is_some_and(|window| window > 0));
    }

    #[test]
    fn a_subagent_dialog_becomes_a_subagent_request() {
        let request = pi_subagent_request(&json!({
            "type": "extension_ui_request",
            "id": "ui-1",
            "method": "input",
            "title": PI_SUBAGENT_REQUEST_TITLE,
            "placeholder": json!({
                "callId": "call-7",
                "agent": "explore",
                "description": " Find callers ",
                "prompt": "Find every caller of foo.",
                "sessionId": "",
                "background": true,
            }).to_string(),
        }))
        .expect("the dialog carries a subagent call");
        assert_eq!(request.request_id, "ui-1");
        assert_eq!(request.call_id.as_deref(), Some("call-7"));
        assert_eq!(request.agent, "explore");
        assert_eq!(request.description, "Find callers");
        assert_eq!(request.prompt, "Find every caller of foo.");
        assert_eq!(request.session_id, None);
        assert!(request.background);

        // Any other dialog is not a subagent call.
        assert!(
            pi_subagent_request(&json!({
                "type": "extension_ui_request",
                "id": "ui-2",
                "method": "input",
                "title": "Your name?",
            }))
            .is_none()
        );
    }

    #[test]
    fn a_question_dialog_becomes_a_user_input_request() {
        let (request_id, questions) = pi_user_input_request(&json!({
            "type": "extension_ui_request",
            "id": "ui-3",
            "method": "input",
            "title": PI_ASK_USER_REQUEST_TITLE,
            "placeholder": json!({
                "questions": [
                    {
                        "question": "What's your favorite number?",
                        "header": " Number ",
                        "options": [
                            {"label": "73", "description": "The best number"},
                            {"label": " "},
                            {"label": "13"},
                        ],
                    },
                    {"question": " ", "header": "Skipped", "options": []},
                    {"question": "Which colors?", "options": [], "multiSelect": true},
                ],
            }).to_string(),
        }))
        .expect("the dialog carries a question call");
        assert_eq!(request_id, "ui-3");
        assert_eq!(
            questions,
            vec![
                UserInputQuestion {
                    id: "0".into(),
                    header: "Number".into(),
                    question: "What's your favorite number?".into(),
                    options: vec![
                        UserInputOption {
                            label: "73".into(),
                            description: Some("The best number".into()),
                        },
                        UserInputOption {
                            label: "13".into(),
                            description: None,
                        },
                    ],
                    multi_select: false,
                    fixed_options: false,
                    placeholder: None,
                    prefill: None,
                    prefilled_selections: Vec::new(),
                    external_url: None,
                    optional: false,
                    secret: false,
                },
                UserInputQuestion {
                    id: "2".into(),
                    header: "Question 3".into(),
                    question: "Which colors?".into(),
                    options: Vec::new(),
                    multi_select: true,
                    fixed_options: false,
                    placeholder: None,
                    prefill: None,
                    prefilled_selections: Vec::new(),
                    external_url: None,
                    optional: false,
                    secret: false,
                },
            ]
        );

        // A malformed call is still ours, so it is cancelled rather than
        // treated as an unknown dialog.
        let (_, questions) = pi_user_input_request(&json!({
            "type": "extension_ui_request",
            "id": "ui-4",
            "method": "input",
            "title": PI_ASK_USER_REQUEST_TITLE,
            "placeholder": "not json",
        }))
        .expect("the title marks the dialog as a question call");
        assert!(questions.is_empty());

        assert!(
            pi_user_input_request(&json!({
                "type": "extension_ui_request",
                "id": "ui-5",
                "method": "input",
                "title": PI_SUBAGENT_REQUEST_TITLE,
                "placeholder": "{}",
            }))
            .is_none()
        );
    }

    #[test]
    fn question_answers_reach_the_extension_keyed_by_position() {
        let answers = vec![UserInputAnswer {
            question_id: "0".into(),
            answers: vec!["73".into()],
        }];
        assert_eq!(
            serde_json::to_value(&answers).unwrap(),
            json!([{"questionId": "0", "answers": ["73"]}])
        );
    }

    #[test]
    fn extension_dialogs_become_one_question_forms() {
        let (id, dialog, question) = pi_extension_dialog(
            PiFlavor::Pi,
            &json!({
                "type": "extension_ui_request",
                "id": "ui-6",
                "method": "input",
                "title": " Branch name? ",
                "placeholder": "feature/...",
            }),
        )
        .expect("an input dialog is shown");
        assert_eq!(id, "ui-6");
        assert_eq!(dialog, PiDialog::Text);
        assert_eq!(question.id, "0");
        assert_eq!(question.header, "Pi");
        assert_eq!(question.question, "Branch name?");
        assert!(question.options.is_empty());
        assert!(!question.fixed_options);
        assert_eq!(question.placeholder.as_deref(), Some("feature/..."));
        assert_eq!(question.prefill, None);

        let (_, dialog, question) = pi_extension_dialog(
            PiFlavor::Pi,
            &json!({
                "type": "extension_ui_request",
                "id": "ui-7",
                "method": "editor",
                "title": "Edit the message",
                "prefill": "Line 1\nLine 2\n",
            }),
        )
        .expect("an editor dialog is shown");
        assert_eq!(dialog, PiDialog::Text);
        assert!(!question.fixed_options);
        assert_eq!(question.prefill.as_deref(), Some("Line 1\nLine 2\n"));

        let (_, dialog, question) = pi_extension_dialog(
            PiFlavor::Pi,
            &json!({
                "type": "extension_ui_request",
                "id": "ui-8",
                "method": "select",
                "title": "Allow dangerous command?",
                "options": [" Allow ", " ", "Block"],
                "timeout": 10000,
            }),
        )
        .expect("a select dialog is shown");
        assert_eq!(
            dialog,
            PiDialog::Select {
                options: vec![
                    ("Allow".into(), " Allow ".into()),
                    ("Block".into(), "Block".into()),
                ]
            }
        );
        assert!(question.fixed_options);
        let labels: Vec<_> = question
            .options
            .iter()
            .map(|option| option.label.as_str())
            .collect();
        assert_eq!(labels, ["Allow", "Block"]);

        let (_, dialog, question) = pi_extension_dialog(
            PiFlavor::Pi,
            &json!({
                "type": "extension_ui_request",
                "id": "ui-9",
                "method": "confirm",
                "title": "Clear session?",
                "message": "All messages will be lost.",
            }),
        )
        .expect("a confirm dialog is shown");
        let PiDialog::Confirm { yes } = &dialog else {
            panic!("a confirm dialog answers with `confirmed`");
        };
        assert!(question.fixed_options);
        assert_eq!(question.options[0].label, *yes);
        assert_eq!(question.options.len(), 2);
        assert_eq!(
            question.question,
            "Clear session?\nAll messages will be lost."
        );

        // An untitled input still asks something; a select with nothing to
        // pick and fire-and-forget methods are not forms.
        let (_, _, question) = pi_extension_dialog(
            PiFlavor::Pi,
            &json!({"type": "extension_ui_request", "id": "ui-10", "method": "input"}),
        )
        .expect("an untitled input is shown");
        assert!(!question.question.is_empty());
        for request in [
            json!({"type": "extension_ui_request", "id": "ui-11", "method": "select", "options": []}),
            json!({"type": "extension_ui_request", "id": "ui-12", "method": "notify", "message": "hi"}),
            json!({"type": "extension_ui_request", "method": "input", "title": "No id"}),
        ] {
            assert!(pi_extension_dialog(PiFlavor::Pi, &request).is_none());
        }
    }

    #[test]
    fn dialog_answers_take_the_shape_their_method_expects() {
        let answer = |text: &str| {
            vec![UserInputAnswer {
                question_id: "0".into(),
                answers: vec![text.into()],
            }]
        };
        assert_eq!(
            pi_user_input_response("ui-1", Some(&PiDialog::Text), &answer("main\nfix")),
            json!({"type": "extension_ui_response", "id": "ui-1", "value": "main\nfix"})
        );
        let select = PiDialog::Select {
            options: vec![
                ("Allow".into(), " Allow ".into()),
                ("Block".into(), "Block".into()),
            ],
        };
        assert_eq!(
            pi_user_input_response("ui-2", Some(&select), &answer("Allow")),
            json!({"type": "extension_ui_response", "id": "ui-2", "value": " Allow "})
        );
        let confirm = PiDialog::Confirm { yes: "Yes".into() };
        assert_eq!(
            pi_user_input_response("ui-3", Some(&confirm), &answer("Yes")),
            json!({"type": "extension_ui_response", "id": "ui-3", "confirmed": true})
        );
        assert_eq!(
            pi_user_input_response("ui-4", Some(&confirm), &answer("No")),
            json!({"type": "extension_ui_response", "id": "ui-4", "confirmed": false})
        );
        assert_eq!(
            pi_user_input_response("ui-5", Some(&PiDialog::Text), &answer("  ")),
            json!({"type": "extension_ui_response", "id": "ui-5", "cancelled": true})
        );
        // An `ask_user_question` call is not tracked and reads JSON answers,
        // or cancels when dropped without answers.
        assert_eq!(
            pi_user_input_response("ui-6", None, &answer("73")),
            json!({
                "type": "extension_ui_response",
                "id": "ui-6",
                "value": r#"[{"questionId":"0","answers":["73"]}]"#,
            })
        );
        assert_eq!(
            pi_user_input_response("ui-7", None, &[]),
            json!({"type": "extension_ui_response", "id": "ui-7", "cancelled": true})
        );
    }

    #[test]
    fn non_interactive_sessions_cancel_extension_dialogs_instead_of_blocking() {
        let pending = Arc::new(Mutex::new(HashMap::new()));
        let request = json!({
            "type": "extension_ui_request",
            "id": "ui-bg",
            "method": "confirm",
            "title": "Proceed?",
        });

        // A non-interactive session (subagent, side chat, automation) cancels
        // extension dialogs immediately and never emits a user input form.
        let (commands, command_rx) = unbounded();
        let (events, event_rx) = crate::driver::test_event_channel();
        let mut state = PiStreamState {
            asks_user: false,
            ..PiStreamState::default()
        };
        handle_pi_message(
            PiFlavor::Pi,
            request.clone(),
            &pending,
            &commands,
            &events,
            &mut state,
        );
        assert!(event_rx.try_recv().is_err());
        assert!(matches!(
            command_rx.try_recv(),
            Ok(CommandMessage::CancelExtensionRequest(id)) if id == "ui-bg"
        ));

        // An interactive session tracks the dialog and surfaces a cancellable
        // question form.
        let (commands, command_rx) = unbounded();
        let (events, event_rx) = crate::driver::test_event_channel();
        let mut state = PiStreamState {
            asks_user: true,
            ..PiStreamState::default()
        };
        handle_pi_message(
            PiFlavor::Pi,
            request,
            &pending,
            &commands,
            &events,
            &mut state,
        );
        assert!(matches!(
            command_rx.try_recv(),
            Ok(CommandMessage::TrackDialog { id, dialog: PiDialog::Confirm { .. } }) if id == "ui-bg"
        ));
        assert!(matches!(
            event_rx.try_recv(),
            Ok(DriverEvent::UserInputRequested {
                request_id,
                delivery: UserInputDelivery::CancellableRequest,
                ..
            }) if request_id == "ui-bg"
        ));
    }

    #[test]
    fn only_a_delegating_task_gets_the_subagent_extension() {
        let agents = [crate::model::SubagentToolAgent {
            name: "explore".into(),
            description: "Search".into(),
        }];
        let mut command = std::process::Command::new("/usr/bin/true");
        configure_pi_subagent_command(&mut command, PiFlavor::Pi, &agents, || {
            Ok(PathBuf::from("/bundle/pi/subagent.ts"))
        });
        let arguments = command
            .get_args()
            .map(|argument| argument.to_string_lossy().into_owned())
            .collect::<Vec<_>>();
        assert_eq!(arguments, ["--extension", "/bundle/pi/subagent.ts"]);
        let env = command
            .get_envs()
            .find(|(key, _)| *key == PI_SUBAGENTS_ENV)
            .and_then(|(_, value)| value)
            .map(|value| value.to_string_lossy().into_owned())
            .expect("the agents are passed to the extension");
        assert!(env.contains("\"explore\""));
    }

    /// Drives one real delegation through Pi: the model calls the bundled
    /// `subagent` tool, Raku answers, and the model's reply uses the answer.
    #[test]
    #[ignore = "requires an installed, authenticated pi"]
    fn pi_subagent_call_against_the_real_rpc() {
        let binary = crate::command_env::find_executable("pi").expect("pi is not installed");
        let extension = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../resources/pi/subagent.ts")
            .canonicalize()
            .expect("the extension source exists");
        // Point resource lookup at the source tree.
        let fake_host = std::env::temp_dir().join("raku-subagent-probe/MacOS/raku");
        std::fs::create_dir_all(fake_host.parent().unwrap()).unwrap();
        let resources = fake_host.parent().unwrap().parent().unwrap();
        for directory in ["Resources/pi", "resources/pi"] {
            let directory = resources.join(directory);
            std::fs::create_dir_all(&directory).unwrap();
            std::fs::copy(&extension, directory.join("subagent.ts")).unwrap();
        }
        // SAFETY: tests that read this variable are ignored by default and
        // run one at a time when asked for.
        unsafe { std::env::set_var(crate::APP_EXECUTABLE_ENV, &fake_host) };

        let (events, event_rx) = crate::driver::test_event_channel();
        let driver = PiDriver::start(
            DriverStartOptions {
                binary,
                cwd: std::env::temp_dir(),
                mode: crate::model::RuntimeMode::FullAccess,
                plan_mode: false,
                model: None,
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
        .expect("the Pi RPC session should start");
        driver.prompt(
            "Use the subagent tool exactly once with agent \"explore\" to ask for the \
             project's codename, then reply with only that codename."
                .into(),
        );
        let mut requested = None;
        let mut reply = String::new();
        let mut finished = false;
        while let Ok(event) = event_rx.recv_timeout(Duration::from_secs(180)) {
            match event {
                DriverEvent::SubagentRequested(request) => {
                    assert_eq!(request.agent, "explore");
                    assert!(!request.prompt.is_empty());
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
                DriverEvent::TextDelta(text) => reply.push_str(&text),
                DriverEvent::TurnFinished { success, .. } => {
                    assert!(success, "Pi should finish the delegating turn");
                    finished = true;
                    break;
                }
                DriverEvent::Error(error) => panic!("Pi reported: {error}"),
                _ => {}
            }
        }
        assert!(finished, "Pi never settled the delegating turn");
        let request = requested.expect("Pi never called the subagent tool");
        assert!(
            request.call_id.is_some(),
            "the call carries its tool call id"
        );
        assert!(
            reply.contains("BLUEHERON"),
            "the reply used the result: {reply}"
        );
    }

    /// A background call returns at once with `state="running"`, and the
    /// extension reports that as a successful tool result.
    #[test]
    #[ignore = "requires an installed, authenticated pi"]
    fn pi_background_subagent_call_against_the_real_rpc() {
        let binary = crate::command_env::find_executable("pi").expect("pi is not installed");
        let extension = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../resources/pi/subagent.ts")
            .canonicalize()
            .expect("the extension source exists");
        let fake_host = std::env::temp_dir().join("raku-subagent-bg-probe/MacOS/raku");
        std::fs::create_dir_all(fake_host.parent().unwrap()).unwrap();
        let resources = fake_host.parent().unwrap().parent().unwrap();
        for directory in ["Resources/pi", "resources/pi"] {
            let directory = resources.join(directory);
            std::fs::create_dir_all(&directory).unwrap();
            std::fs::copy(&extension, directory.join("subagent.ts")).unwrap();
        }
        // SAFETY: ignored by default, run one at a time when asked for.
        unsafe { std::env::set_var(crate::APP_EXECUTABLE_ENV, &fake_host) };
        let (events, event_rx) = crate::driver::test_event_channel();
        let driver = PiDriver::start(
            DriverStartOptions {
                binary,
                cwd: std::env::temp_dir(),
                mode: crate::model::RuntimeMode::FullAccess,
                plan_mode: false,
                model: None,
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
        .expect("the Pi RPC session should start");
        driver.prompt(
            "Call the subagent tool exactly once with agent \"explore\" and background set to \
             true, asking it to count the project's files. Then reply with only the session_id \
             the tool returned."
                .into(),
        );
        let child = uuid::Uuid::new_v4();
        let mut requested = None;
        let mut reply = String::new();
        let mut failed_tool = false;
        let mut finished = false;
        while let Ok(event) = event_rx.recv_timeout(Duration::from_secs(180)) {
            match event {
                DriverEvent::SubagentRequested(request) => {
                    assert!(request.background, "the model asked for background");
                    driver.respond_subagent(
                        request.request_id.clone(),
                        crate::model::subagent_result(
                            Some(child),
                            crate::model::SubagentOutcome::Running,
                            "The subagent is working in the background.",
                        ),
                    );
                    requested = Some(request);
                }
                DriverEvent::RichActivity(activity) if activity.is_subagent() => {
                    failed_tool |= activity.complete && activity.failed;
                }
                DriverEvent::TextDelta(text) => reply.push_str(&text),
                DriverEvent::TurnFinished { success, .. } => {
                    assert!(success, "Pi should finish the delegating turn");
                    finished = true;
                    break;
                }
                DriverEvent::Error(error) => panic!("Pi reported: {error}"),
                _ => {}
            }
        }
        assert!(finished, "Pi never settled the delegating turn");
        assert!(requested.is_some(), "Pi never called the subagent tool");
        assert!(!failed_tool, "a running answer is a successful tool result");
        assert!(
            reply.contains(&child.to_string()),
            "the reply used the id: {reply}"
        );
    }

    #[test]
    fn model_and_thinking_changes_reach_the_running_session_but_mode_changes_do_not() {
        let (commands, command_rx) = unbounded();
        let driver = PiDriver {
            flavor: PiFlavor::Pi,
            commands,
            prediction: Default::default(),
        };
        let options = |mode| SessionOptions {
            mode,
            plan_mode: false,
            model: Some("anthropic/claude-opus-5".to_owned()),
            reasoning_effort: Some("high".to_owned()),
            service_tier: None,
            context_window: None,
        };

        assert!(driver.apply_options(options(RuntimeMode::FullAccess)));
        assert!(matches!(
            command_rx.try_recv(),
            Ok(CommandMessage::Options(_))
        ));

        // Pi has no permission setter and only runs with Full access.
        assert!(!driver.apply_options(options(RuntimeMode::Ask)));
        assert!(command_rx.try_recv().is_err());
    }

    #[test]
    fn queued_steers_are_delivered_by_fifo_count_not_text() {
        let mut queue = SteerQueue::default();
        let first = queue.push("same".into());
        queue.push("same".into());
        assert!(queue.observe(2).is_empty(), "growth delivers nothing");
        // Pi may have rewritten the text; only the count shrinking matters.
        assert_eq!(queue.observe(1), vec!["same".to_owned()]);
        assert_eq!(queue.waiting.len(), 1);
        assert_ne!(queue.waiting[0].id, first);
        // A clear in flight leaves the decision to its response.
        queue.clearing = true;
        assert!(queue.observe(0).is_empty());
        assert_eq!(queue.waiting.len(), 1);
        assert_eq!(queue.pi_len, 0);
    }

    #[test]
    fn clear_queue_withdraws_only_what_pi_still_held() {
        let waiting = vec!["older".to_owned(), "newer".to_owned()];
        let response = json!({"data": {"steering": ["newer (expanded)"], "followUp": []}});
        let events = withdrawal_events(waiting.clone(), &Ok(response));
        assert!(matches!(
            &events[..],
            [
                DriverEvent::SteerAccepted { message: a },
                DriverEvent::SteerWithdrawn { message: b },
            ] if a == "older" && b == "newer"
        ));
        // A Pi without `clear_queue` keeps them, so they were delivered.
        let events = withdrawal_events(waiting, &Err("unknown command".into()));
        assert!(
            events
                .iter()
                .all(|event| matches!(event, DriverEvent::SteerAccepted { .. }))
        );
    }

    #[test]
    fn queue_update_delivers_steers_and_a_settle_withdraws_stranded_ones() {
        let (pending, commands, command_rx, mut state) = harness();
        let (events, event_rx) = unbounded();
        state.steers.lock().push("look at the tests".into());
        state.steers.lock().push("then the docs".into());
        for value in [
            json!({"type": "agent_start"}),
            json!({"type": "turn_start"}),
            json!({"type": "queue_update", "steering": ["a", "b"], "followUp": []}),
            json!({"type": "queue_update", "steering": ["b"], "followUp": []}),
        ] {
            handle_pi_message(
                PiFlavor::Pi,
                value,
                &pending,
                &commands,
                &events,
                &mut state,
            );
        }
        let accepted = event_rx
            .try_iter()
            .filter_map(|event| match event {
                DriverEvent::SteerAccepted { message } => Some(message),
                _ => None,
            })
            .collect::<Vec<_>>();
        assert_eq!(accepted, vec!["look at the tests".to_owned()]);
        assert!(state.steers.lock().run_active);

        // The run ends on an error with a steer still queued in Pi: the
        // withdrawal is requested before the turn is announced finished.
        handle_pi_message(
            PiFlavor::Pi,
            json!({"type": "agent_settled", "aborted": false}),
            &pending,
            &commands,
            &events,
            &mut state,
        );
        let requested = command_rx.try_iter().collect::<Vec<_>>();
        assert!(
            requested
                .iter()
                .any(|command| matches!(command, CommandMessage::WithdrawQueuedSteers))
        );
        assert!(!state.steers.lock().run_active);
        assert_eq!(state.steers.lock().waiting.len(), 1, "survives reset_turn");
    }

    #[test]
    fn stop_clears_pi_steering_queue_before_aborting() {
        use std::os::unix::fs::PermissionsExt as _;

        let dir = std::env::temp_dir().join(format!("raku-pi-fake-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let log = dir.join("stdin.log");
        let script = dir.join("fake-pi");
        std::fs::write(
            &script,
            format!(
                r#"#!/bin/sh
while IFS= read -r line; do
  printf '%s\n' "$line" >> '{log}'
  id=$(printf '%s' "$line" | sed -n 's/.*"id":"\([^"]*\)".*/\1/p')
  case "$line" in
    *'"type":"get_state"'*)
      printf '{{"type":"response","id":"%s","command":"get_state","success":true,"data":{{"sessionId":"fake","sessionFile":"/tmp/fake.jsonl","model":{{"input":["text"]}}}}}}\n' "$id" ;;
    *'"type":"prompt"'*)
      printf '{{"type":"response","id":"%s","command":"prompt","success":true,"data":{{"disposition":"started"}}}}\n{{"type":"agent_start"}}\n{{"type":"turn_start"}}\n' "$id" ;;
    *'"type":"steer"'*)
      printf '{{"type":"queue_update","steering":["redirect"],"followUp":[]}}\n{{"type":"response","id":"%s","command":"steer","success":true,"data":{{"disposition":"queued"}}}}\n' "$id" ;;
    *'"type":"clear_queue"'*)
      printf '{{"type":"queue_update","steering":[],"followUp":[]}}\n{{"type":"response","id":"%s","command":"clear_queue","success":true,"data":{{"steering":["redirect"],"followUp":[]}}}}\n' "$id" ;;
    *'"type":"abort"'*)
      printf '{{"type":"agent_settled","aborted":true}}\n{{"type":"response","id":"%s","command":"abort","success":true}}\n' "$id" ;;
    *)
      printf '{{"type":"response","id":"%s","success":true,"data":{{}}}}\n' "$id" ;;
  esac
done
"#,
                log = log.display()
            ),
        )
        .unwrap();
        let mut permissions = std::fs::metadata(&script).unwrap().permissions();
        permissions.set_mode(0o755);
        std::fs::set_permissions(&script, permissions).unwrap();

        let (events, event_rx) = crate::driver::test_event_channel();
        let driver = PiDriver::start(
            DriverStartOptions {
                binary: script,
                cwd: dir.clone(),
                mode: crate::model::RuntimeMode::FullAccess,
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
        let next = |want: &dyn Fn(&DriverEvent) -> bool| loop {
            match event_rx.recv_timeout(Duration::from_secs(10)) {
                Ok(event) if want(&event) => return event,
                Ok(DriverEvent::SteerAccepted { message }) => {
                    panic!("a withdrawn steer was shown as delivered: {message}")
                }
                Ok(_) => {}
                Err(error) => panic!("fake Pi went quiet: {error}"),
            }
        };
        next(&|event| matches!(event, DriverEvent::Connected { .. }));
        driver.prompt("go".into());
        next(&|event| matches!(event, DriverEvent::TurnStarted));
        driver.steer("redirect".into());
        driver.cancel();
        let withdrawn = next(&|event| matches!(event, DriverEvent::SteerWithdrawn { .. }));
        assert!(
            matches!(withdrawn, DriverEvent::SteerWithdrawn { message } if message == "redirect")
        );
        next(&|event| matches!(event, DriverEvent::TurnFinished { .. }));

        let sent = std::fs::read_to_string(&log).unwrap();
        let position = |kind: &str| {
            sent.lines()
                .position(|line| line.contains(&format!(r#""type":"{kind}""#)))
                .unwrap_or_else(|| panic!("{kind} was never sent:\n{sent}"))
        };
        assert!(position("clear_queue") < position("abort"), "{sent}");
        drop(driver);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn a_prompt_pi_rejects_leaves_no_turn_to_predict() {
        use std::os::unix::fs::PermissionsExt as _;

        let dir = std::env::temp_dir().join(format!("raku-pi-reject-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let script = dir.join("fake-pi");
        std::fs::write(
            &script,
            r#"#!/bin/sh
while IFS= read -r line; do
  id=$(printf '%s' "$line" | sed -n 's/.*"id":"\([^"]*\)".*/\1/p')
  case "$line" in
    *'"type":"get_state"'*)
      printf '{"type":"response","id":"%s","command":"get_state","success":true,"data":{"sessionId":"fake","sessionFile":"/tmp/fake.jsonl","model":{"input":["text"]}}}\n' "$id" ;;
    *'"type":"prompt"'*)
      printf '{"type":"response","id":"%s","command":"prompt","success":false,"error":"no"}\n' "$id" ;;
    *)
      printf '{"type":"response","id":"%s","success":true,"data":{}}\n' "$id" ;;
  esac
done
"#,
        )
        .unwrap();
        let mut permissions = std::fs::metadata(&script).unwrap().permissions();
        permissions.set_mode(0o755);
        std::fs::set_permissions(&script, permissions).unwrap();

        let (events, event_rx) = crate::driver::test_event_channel();
        let driver = PiDriver::start(
            DriverStartOptions {
                binary: script,
                cwd: dir.clone(),
                mode: crate::model::RuntimeMode::FullAccess,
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
        driver.prompt("go".into());
        loop {
            match event_rx.recv_timeout(Duration::from_secs(10)) {
                Ok(DriverEvent::TurnFinished { success, .. }) => {
                    assert!(!success);
                    break;
                }
                Ok(_) => {}
                Err(error) => panic!("fake Pi went quiet: {error}"),
            }
        }
        assert!(!driver.prediction.lock().user_turn);
        drop(driver);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn extension_notices_and_status_arrive_as_plain_text() {
        let event = |value: Value| match pi_extension_notice(&value) {
            Some(PiExtensionNotice::Event(event)) => Some(event),
            _ => None,
        };
        assert!(matches!(
            event(json!({"type": "extension_ui_request", "id": "1", "method": "notify",
                "message": "  disk is \u{1b}[31mfull\u{1b}[0m ", "notifyType": "error"})),
            Some(DriverEvent::ExtensionNotice { level: crate::model::NoticeLevel::Error, message })
                if message == "disk is full"
        ));
        // Pi defaults an omitted type to info.
        assert!(matches!(
            event(json!({"method": "notify", "message": "hi"})),
            Some(DriverEvent::ExtensionNotice {
                level: crate::model::NoticeLevel::Info,
                ..
            })
        ));
        // `ctx.ui.theme.fg` styling, exactly as Pi 1.9 forwards it.
        assert!(matches!(
            event(json!({"method": "setStatus", "statusKey": "spike",
                "statusText": "\u{1b}[38;5;140mstyled \u{1b}[39mplain"})),
            Some(DriverEvent::ExtensionStatus { key, text: Some(text) })
                if key == "spike" && text == "styled plain"
        ));
        assert!(matches!(
            event(json!({"method": "setStatus", "statusKey": "spike"})),
            Some(DriverEvent::ExtensionStatus { text: None, .. })
        ));
        let long = "x".repeat(MAX_EXTENSION_STATUS_CHARS * 2);
        assert!(matches!(
            event(json!({"method": "setStatus", "statusKey": "k", "statusText": long})),
            Some(DriverEvent::ExtensionStatus { text: Some(text), .. })
                if text.chars().count() == MAX_EXTENSION_STATUS_CHARS + 1 && text.ends_with('…')
        ));
        for method in ["setTitle", "setWidget", "set_editor_text"] {
            assert!(matches!(
                pi_extension_notice(&json!({"method": method})),
                Some(PiExtensionNotice::Ignored)
            ));
        }
        assert!(pi_extension_notice(&json!({"method": "select"})).is_none());
    }

    #[test]
    fn only_a_watched_session_forwards_extension_notices() {
        let notice = json!({"type": "extension_ui_request", "id": "n", "method": "notify",
            "message": "hello"});
        for asks_user in [true, false] {
            let (pending, commands, command_rx, mut state) = harness();
            state.asks_user = asks_user;
            let (events, event_rx) = unbounded();
            handle_pi_message(
                PiFlavor::Pi,
                notice.clone(),
                &pending,
                &commands,
                &events,
                &mut state,
            );
            assert_eq!(
                matches!(event_rx.try_recv(), Ok(DriverEvent::ExtensionNotice { .. })),
                asks_user
            );
            // Fire-and-forget: never answered, never cancelled.
            assert!(command_rx.is_empty());
        }
    }

    #[test]
    fn image_input_follows_the_model_object_wherever_pi_reports_it() {
        let state = json!({"data": {"model": {"id": "v", "input": ["text", "image"]}}});
        assert!(pi_model_accepts_images(state.pointer("/data/model")));
        // `set_model` answers with the model object itself.
        let set_model = json!({"data": {"id": "t", "input": ["text"]}});
        assert!(!pi_model_accepts_images(set_model.get("data")));
        assert!(!pi_model_accepts_images(None));
        assert!(!pi_model_accepts_images(Some(&json!({"id": "legacy"}))));
    }

    #[test]
    fn mentioned_images_ride_along_only_for_a_vision_model() {
        let dir = std::env::temp_dir().join(format!("raku-pi-images-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("shot.png"), b"\x89PNG\r\n\x1a\nfake").unwrap();
        let prompt = "What is in @shot.png?";
        assert!(pi_prompt_images(prompt, &dir, false).is_empty());
        let images = pi_prompt_images(prompt, &dir, true);
        assert_eq!(images.len(), 1);
        assert_eq!(images[0]["type"], "image");
        assert_eq!(images[0]["mimeType"], "image/png");

        let pending = Arc::new(Mutex::new(HashMap::new()));
        let mut wire = Vec::new();
        send_prompt(&mut wire, &pending, &mut 0, prompt, images).unwrap();
        let sent: Value = serde_json::from_slice(&wire).unwrap();
        // The mention text stays so transcripts and file names round-trip.
        assert_eq!(sent["message"], prompt);
        assert_eq!(sent["images"][0]["mimeType"], "image/png");
        let mut wire = Vec::new();
        send_prompt(&mut wire, &pending, &mut 0, "plain", Vec::new()).unwrap();
        let sent: Value = serde_json::from_slice(&wire).unwrap();
        assert!(sent.get("images").is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn pi_fork_selects_the_first_removed_user_turn_or_clones_the_tip() {
        let messages = [
            json!({"entryId": "turn-1"}),
            json!({"entryId": "turn-2"}),
            json!({"entryId": "turn-3"}),
        ];
        assert_eq!(
            pi_fork_request(PiFlavor::Pi, &messages, 0).unwrap(),
            json!({"type": "clone"})
        );
        assert_eq!(
            pi_fork_request(PiFlavor::Pi, &messages, 2).unwrap(),
            json!({"type": "fork", "entryId": "turn-2"})
        );
        assert_eq!(
            pi_fork_request(PiFlavor::Pi, &messages, 3).unwrap(),
            json!({"type": "fork", "entryId": "turn-1"})
        );
        assert!(pi_fork_request(PiFlavor::Pi, &messages, 4).is_err());
    }

    #[test]
    fn streams_pi_text_reasoning_tools_and_settles_once() {
        let (pending, commands, _command_rx, mut state) = harness();
        let (events, event_rx) = unbounded();
        for value in [
            json!({"type": "agent_start"}),
            json!({"type": "turn_start"}),
            json!({
                "type": "message_update",
                "assistantMessageEvent": {"type": "thinking_delta", "delta": "checking"}
            }),
            json!({
                "type": "tool_execution_start",
                "toolCallId": "tool-1",
                "toolName": "read",
                "args": {"path": "src/main.rs", "title": "Inspect Pi source"}
            }),
            json!({
                "type": "tool_execution_end",
                "toolCallId": "tool-1",
                "toolName": "read",
                "result": {"content": "..."},
                "isError": false
            }),
            json!({
                "type": "message_update",
                "assistantMessageEvent": {"type": "text_delta", "delta": "done"}
            }),
            json!({"type": "agent_end", "willRetry": false}),
            json!({"type": "agent_settled"}),
        ] {
            handle_pi_message(
                PiFlavor::Pi,
                value,
                &pending,
                &commands,
                &events,
                &mut state,
            );
        }

        assert!(matches!(event_rx.recv().unwrap(), DriverEvent::TurnStarted));
        assert!(matches!(
            event_rx.recv().unwrap(),
            DriverEvent::ReasoningDelta(value) if value == "checking"
        ));
        let DriverEvent::RichActivity(started) = event_rx.recv().unwrap() else {
            panic!("expected a rich Pi tool activity");
        };
        assert_eq!(started.title, "Inspect Pi source");
        assert_eq!(started.kind, ActivityKind::FileRead);
        assert_eq!(started.display_target.as_deref(), Some("src/main.rs"));
        assert!(
            started
                .arguments
                .as_deref()
                .is_some_and(|arguments| arguments.contains("src/main.rs"))
        );
        assert!(!started.complete);
        let DriverEvent::RichActivity(completed) = event_rx.recv().unwrap() else {
            panic!("expected a completed rich Pi tool activity");
        };
        assert!(
            completed
                .output
                .as_deref()
                .is_some_and(|output| output.contains("..."))
        );
        assert!(completed.complete);
        assert!(matches!(
            event_rx.recv().unwrap(),
            DriverEvent::TextDelta(value) if value == "done"
        ));
        assert!(matches!(
            event_rx.recv().unwrap(),
            DriverEvent::TurnFinished { success: true, .. }
        ));
        assert!(matches!(event_rx.try_recv(), Err(TryRecvError::Empty)));
    }

    #[test]
    fn pi_parked_and_pre_return_async_tool_updates_preserve_title_and_settlement() {
        let (pending, commands, _command_rx, mut state) = harness();
        let (events, event_rx) = unbounded();

        // Case 1: call parks on `tool_execution_end` with `async.state = running`
        // and settles on a later `tool_execution_update`.
        for value in [
            json!({"type": "turn_start"}),
            json!({
                "type": "tool_execution_start",
                "toolCallId": "tool-parked",
                "toolName": "bash",
                "args": {"command": "cargo test", "title": "Run tests"}
            }),
            json!({
                "type": "tool_execution_end",
                "toolCallId": "tool-parked",
                "toolName": "bash",
                "isError": false,
                "result": {
                    "content": [{"type": "text", "text": "Exit code: 0\nBackgrounded as job bg_1"}],
                    "details": {
                        "async": {"state": "running", "jobId": "bg_1", "type": "bash"}
                    }
                }
            }),
            json!({
                "type": "tool_execution_update",
                "toolCallId": "tool-parked",
                "toolName": "bash",
                "partialResult": {
                    "content": [{"type": "text", "text": "FAILED\nWall time: 44.30 seconds\nCommand exited with code 101"}],
                    "details": {
                        "async": {"state": "failed", "jobId": "bg_1", "type": "bash"}
                    }
                }
            }),
            // Case 2: async job settles in `tool_execution_update` before
            // `tool_execution_end` returns its initial `running` handle.
            json!({
                "type": "tool_execution_start",
                "toolCallId": "tool-fast",
                "toolName": "bash",
                "args": {"command": "cargo check", "title": "Check workspace"}
            }),
            json!({
                "type": "tool_execution_update",
                "toolCallId": "tool-fast",
                "toolName": "bash",
                "partialResult": {
                    "content": [{"type": "text", "text": "error\nCommand exited with code 1"}],
                    "details": {
                        "async": {"state": "failed", "jobId": "bg_2", "type": "bash"}
                    }
                }
            }),
            json!({
                "type": "tool_execution_end",
                "toolCallId": "tool-fast",
                "toolName": "bash",
                "isError": false,
                "result": {
                    "content": [{"type": "text", "text": "Backgrounded as job bg_2"}],
                    "details": {
                        "async": {"state": "running", "jobId": "bg_2", "type": "bash"}
                    }
                }
            }),
        ] {
            handle_pi_message(
                PiFlavor::Pi,
                value,
                &pending,
                &commands,
                &events,
                &mut state,
            );
        }

        assert!(matches!(event_rx.recv().unwrap(), DriverEvent::TurnStarted));
        let DriverEvent::RichActivity(started) = event_rx.recv().unwrap() else {
            panic!("expected started activity");
        };
        assert!(!started.complete);
        assert_eq!(started.title, "Run tests");

        let DriverEvent::RichActivity(parked) = event_rx.recv().unwrap() else {
            panic!("expected parked activity");
        };
        assert!(!parked.complete);
        assert_eq!(parked.title, "Run tests");

        let DriverEvent::RichActivity(settled) = event_rx.recv().unwrap() else {
            panic!("expected settled activity");
        };
        assert!(settled.complete);
        assert!(settled.failed);
        assert_eq!(settled.title, "Run tests");

        let DriverEvent::RichActivity(fast_started) = event_rx.recv().unwrap() else {
            panic!("expected fast started activity");
        };
        assert!(!fast_started.complete);
        assert_eq!(fast_started.title, "Check workspace");

        let DriverEvent::RichActivity(fast_update) = event_rx.recv().unwrap() else {
            panic!("expected fast settled update");
        };
        assert!(fast_update.complete);
        assert!(fast_update.failed);
        assert_eq!(fast_update.title, "Check workspace");

        let DriverEvent::RichActivity(fast_end) = event_rx.recv().unwrap() else {
            panic!("expected fast end activity");
        };
        assert!(fast_end.complete);
        assert!(fast_end.failed);
        assert_eq!(fast_end.title, "Check workspace");
        assert!(
            fast_end
                .output
                .as_deref()
                .is_some_and(|text| text.contains("Command exited with code 1"))
        );
    }

    #[test]
    fn session_name_changes_are_forwarded_as_automatic_titles() {
        let (pending, commands, _command_rx, mut state) = harness();
        let (events, event_rx) = unbounded();

        handle_pi_message(
            PiFlavor::Pi,
            json!({"type": "session_info_changed", "name": "Named by Pi"}),
            &pending,
            &commands,
            &events,
            &mut state,
        );
        assert!(matches!(
            event_rx.try_recv().unwrap(),
            DriverEvent::AutoTitleUpdated(Some(title)) if title == "Named by Pi"
        ));

        handle_pi_message(
            PiFlavor::Pi,
            json!({"type": "session_info_changed", "name": null}),
            &pending,
            &commands,
            &events,
            &mut state,
        );
        assert!(matches!(
            event_rx.try_recv().unwrap(),
            DriverEvent::AutoTitleUpdated(None)
        ));
    }

    #[test]
    fn tool_only_intermediate_message_does_not_emit_empty_text() {
        let (pending, commands, _command_rx, mut state) = harness();
        let (events, event_rx) = unbounded();
        handle_pi_message(
            PiFlavor::Pi,
            json!({
                "type": "message_end",
                "message": {
                    "role": "assistant",
                    "content": [{"type": "toolCall", "id": "tool-1", "name": "read"}]
                }
            }),
            &pending,
            &commands,
            &events,
            &mut state,
        );

        assert!(matches!(event_rx.try_recv(), Err(TryRecvError::Empty)));
    }

    #[test]
    fn deepseek_tool_periods_do_not_split_reasoning_and_tool_activity() {
        // Shape recorded from a DeepSeek Flash message in Oh My Pi's native
        // session: thinking, a literal period, then toolCall, stopReason toolUse.
        let flavor = PiFlavor::Pi;
        for streamed in [false, true] {
            let (pending, commands, _command_rx, mut state) = harness();
            let (events, event_rx) = unbounded();
            let message = json!({
                "role": "assistant", "provider": "deepseek", "model": "deepseek-flash",
                "stopReason": "toolUse",
                "content": [
                    {"type": "thinking", "thinking": "Inspect the project"},
                    {"type": "text", "text": " \n.\n"},
                    {"type": "toolCall", "id": "tool-1", "name": "read", "arguments": {"path": "README.md"}}
                ]
            });
            let mut frames = vec![json!({"type": "message_start", "message": {
                "role": "assistant", "provider": "deepseek", "model": "deepseek-flash", "content": []
            }})];
            if streamed {
                frames.push(json!({"type": "message_update", "assistantMessageEvent": {
                    "type": "thinking_delta", "delta": "Inspect the project"
                }}));
                for delta in [" \n", ".", "\n"] {
                    frames.push(json!({"type": "message_update", "assistantMessageEvent": {
                        "type": "text_delta", "delta": delta
                    }}));
                }
            }
            frames.extend([
                    json!({"type": "message_end", "message": message}),
                    json!({"type": "tool_execution_start", "toolCallId": "tool-1", "toolName": "read", "args": {"path": "README.md"}}),
                    json!({"type": "tool_execution_end", "toolCallId": "tool-1", "toolName": "read", "result": {"content": "Project instructions"}}),
                    json!({"type": "message_start", "message": {"role": "assistant", "provider": "deepseek"}}),
                    json!({"type": "message_update", "assistantMessageEvent": {"type": "text_delta", "delta": "Done."}}),
                    json!({"type": "message_end", "message": {"role": "assistant", "provider": "deepseek", "stopReason": "stop", "content": [{"type": "text", "text": "Done."}]}}),
                ]);
            for frame in frames {
                handle_pi_message(flavor, frame, &pending, &commands, &events, &mut state);
            }
            let emitted = event_rx.try_iter().collect::<Vec<_>>();
            let tools = if streamed {
                assert!(
                    matches!(&emitted[0], DriverEvent::ReasoningDelta(text) if text == "Inspect the project")
                );
                &emitted[1..]
            } else {
                assert!(matches!(
                    &emitted[0],
                    DriverEvent::ReasoningStarted {
                        timestamp_ms: 0,
                        ..
                    }
                ));
                assert!(
                    matches!(&emitted[1], DriverEvent::ReasoningCompleted { content: Some(text), .. } if text == "Inspect the project")
                );
                &emitted[2..]
            };
            assert!(matches!(tools, [
                    DriverEvent::RichActivity(started),
                    DriverEvent::RichActivity(finished),
                    DriverEvent::TextDelta(text),
                ] if !started.complete && finished.complete && text == "Done."));
        }
    }

    #[test]
    fn deepseek_period_buffer_preserves_real_text_and_other_models() {
        for (provider, model, deltas, text, tool_use) in [
            (
                "deepseek",
                "deepseek-flash",
                vec![".", "gitignore"],
                ".gitignore",
                true,
            ),
            ("deepseek", "deepseek-flash", vec!["."], ".", false),
            (
                "deepseek",
                "deepseek-flash",
                vec![".", ".", "."],
                "...",
                true,
            ),
            ("other", "other-model", vec!["."], ".", true),
        ] {
            let (pending, commands, _command_rx, mut state) = harness();
            let (events, event_rx) = unbounded();
            handle_pi_message(
                PiFlavor::Pi,
                json!({"type": "message_start", "message": {"role": "assistant", "provider": provider, "model": model}}),
                &pending,
                &commands,
                &events,
                &mut state,
            );
            for delta in deltas {
                handle_pi_message(
                    PiFlavor::Pi,
                    json!({"type": "message_update", "assistantMessageEvent": {"type": "text_delta", "delta": delta}}),
                    &pending,
                    &commands,
                    &events,
                    &mut state,
                );
            }
            if text != "." || provider != "deepseek" {
                assert!(
                    !event_rx.is_empty(),
                    "ordinary text must stream before message_end"
                );
            } else {
                assert!(
                    event_rx.is_empty(),
                    "a possible filler period must not flash in the transcript"
                );
            }
            let mut content = vec![json!({"type": "text", "text": text})];
            if tool_use {
                content.push(json!({"type": "toolCall", "id": "tool-1", "name": "read"}));
            }
            handle_pi_message(
                PiFlavor::Pi,
                json!({"type": "message_end", "message": {
                    "role": "assistant", "provider": provider, "model": model,
                    "stopReason": if tool_use { "toolUse" } else { "stop" }, "content": content
                }}),
                &pending,
                &commands,
                &events,
                &mut state,
            );
            let actual = event_rx
                .try_iter()
                .map(|event| match event {
                    DriverEvent::TextDelta(text) => text,
                    _ => panic!("unexpected event"),
                })
                .collect::<String>();
            assert_eq!(actual, text);
        }
    }

    #[test]
    fn speculative_deepseek_tools_wait_for_the_completed_text() {
        let (pending, commands, _command_rx, mut state) = harness();
        let (events, event_rx) = unbounded();
        for frame in [
            json!({"type": "message_start", "message": {"role": "assistant", "provider": "deepseek"}}),
            json!({"type": "message_update", "assistantMessageEvent": {"type": "text_delta", "delta": "."}}),
            json!({"type": "tool_execution_start", "toolCallId": "tool-1", "toolName": "read"}),
            json!({"type": "message_end", "message": {
                "role": "assistant", "provider": "deepseek", "stopReason": "toolUse",
                "content": [{"type": "text", "text": "."}, {"type": "toolCall", "id": "tool-1", "name": "read"}]
            }}),
        ] {
            handle_pi_message(
                PiFlavor::Pi,
                frame,
                &pending,
                &commands,
                &events,
                &mut state,
            );
        }
        assert!(matches!(
            event_rx.try_recv().unwrap(),
            DriverEvent::RichActivity(_)
        ));
        assert!(event_rx.is_empty());

        for frame in [
            json!({"type": "message_start", "message": {"role": "assistant", "provider": "deepseek"}}),
            json!({"type": "message_update", "assistantMessageEvent": {"type": "text_delta", "delta": "."}}),
            json!({"type": "tool_execution_start", "toolCallId": "tool-2", "toolName": "read"}),
            json!({"type": "message_update", "assistantMessageEvent": {"type": "text_delta", "delta": "gitignore"}}),
            json!({"type": "message_end", "message": {
                "role": "assistant", "provider": "deepseek", "stopReason": "toolUse",
                "content": [{"type": "text", "text": ".gitignore"}, {"type": "toolCall", "id": "tool-2", "name": "read"}]
            }}),
        ] {
            handle_pi_message(
                PiFlavor::Pi,
                frame,
                &pending,
                &commands,
                &events,
                &mut state,
            );
        }
        assert!(matches!(
            event_rx.try_recv().unwrap(),
            DriverEvent::RichActivity(_)
        ));
        assert!(
            matches!(event_rx.try_recv().unwrap(), DriverEvent::TextDelta(text) if text == ".gitignore")
        );
        assert!(event_rx.is_empty());
    }

    #[test]
    fn completed_message_is_used_when_deltas_were_not_streamed() {
        let (pending, commands, _command_rx, mut state) = harness();
        let (events, event_rx) = unbounded();
        handle_pi_message(
            PiFlavor::Pi,
            json!({
                "type": "message_end",
                "message": {
                    "role": "assistant",
                    "content": [
                        {"type": "thinking", "thinking": "reason"},
                        {"type": "text", "text": "answer"}
                    ]
                }
            }),
            &pending,
            &commands,
            &events,
            &mut state,
        );

        let DriverEvent::ReasoningStarted {
            id,
            timestamp_ms: 0,
        } = event_rx.recv().unwrap()
        else {
            panic!("snapshot-only reasoning has an unknown start time");
        };
        assert!(matches!(event_rx.recv().unwrap(),
            DriverEvent::ReasoningCompleted { id: finished, content: Some(value), .. }
            if finished == id && value == "reason"));
        assert!(matches!(
            event_rx.recv().unwrap(),
            DriverEvent::TextDelta(value) if value == "answer"
        ));
    }

    #[test]
    fn indexed_thinking_preserves_native_blocks_and_authoritative_completions() {
        let flavor = PiFlavor::Pi;
        let (pending, commands, _command_rx, mut state) = harness();
        let (events, received) = unbounded();
        let first = "**Checking settings definition**\n\n**Checking default-path references**";
        let second = "**Implementing daemon monitoring**\n\n**Initializing daemon state**";
        for value in [
            json!({"type":"message_start","message":{"role":"assistant"}}),
            json!({"type":"message_update","assistantMessageEvent":{"type":"thinking_start","contentIndex":0}}),
            json!({"type":"message_update","assistantMessageEvent":{"type":"thinking_delta","contentIndex":0,"delta":"**Checking settings definition**"}}),
            json!({"type":"message_update","assistantMessageEvent":{"type":"thinking_end","contentIndex":0,"content":first}}),
            json!({"type":"message_update","assistantMessageEvent":{"type":"thinking_start","contentIndex":1}}),
            json!({"type":"message_update","assistantMessageEvent":{"type":"thinking_delta","contentIndex":1,"delta":second}}),
            json!({"type":"message_end","message":{"role":"assistant","content":[
                {"type":"thinking","thinking":first},{"type":"thinking","thinking":second}
            ]}}),
        ] {
            handle_pi_message(flavor, value, &pending, &commands, &events, &mut state);
        }
        let emitted = received.try_iter().collect::<Vec<_>>();
        let [
            DriverEvent::ReasoningStarted {
                id: a,
                timestamp_ms: start,
            },
            DriverEvent::ReasoningBlockDelta { id: a_delta, .. },
            DriverEvent::ReasoningCompleted {
                id: a_end,
                timestamp_ms: end,
                content: Some(a_text),
            },
            DriverEvent::ReasoningStarted { id: b, .. },
            DriverEvent::ReasoningBlockDelta { id: b_delta, .. },
            DriverEvent::ReasoningCompleted {
                id: b_end,
                content: Some(b_text),
                ..
            },
        ] = &emitted[..]
        else {
            panic!("unexpected lifecycle: {emitted:?}")
        };
        assert_eq!(a, a_delta);
        assert_eq!(a, a_end);
        assert_ne!(a, b);
        assert_eq!(b, b_delta);
        assert_eq!(b, b_end);
        assert!(*start > 0 && end >= start);
        assert_eq!(a_text, first);
        assert_eq!(b_text, second);

        // contentIndex starts over in the next assistant message.
        for value in [
            json!({"type":"message_start","message":{"role":"assistant"}}),
            json!({"type":"message_update","assistantMessageEvent":{"type":"thinking_start","contentIndex":0}}),
        ] {
            handle_pi_message(flavor, value, &pending, &commands, &events, &mut state);
        }
        assert!(
            matches!(received.recv().unwrap(), DriverEvent::ReasoningStarted { id, .. } if &id != a && &id != b)
        );
    }

    #[test]
    fn context_usage_uses_pi_components_when_total_is_zero() {
        let (pending, commands, _command_rx, mut state) = harness();
        let (events, event_rx) = unbounded();
        handle_pi_message(
            PiFlavor::Pi,
            json!({
                "type": "message_end",
                "message": {
                    "role": "assistant",
                    "content": [],
                    "usage": {
                        "input": 33,
                        "output": 27,
                        "cacheRead": 5888,
                        "cacheWrite": 4,
                        "totalTokens": 0
                    }
                }
            }),
            &pending,
            &commands,
            &events,
            &mut state,
        );

        assert!(matches!(
            event_rx.try_recv().unwrap(),
            DriverEvent::UsageUpdated {
                context_tokens: Some(5952),
                context_window: None
            }
        ));
        assert!(event_rx.try_recv().is_err());
    }

    #[test]
    fn session_stats_supply_pi_context_tokens_and_window() {
        let state = json!({"data": {"model": {"contextWindow": 200_000}}});
        let stats = json!({
            "data": {
                "contextUsage": {
                    "tokens": 6109,
                    "contextWindow": 1_000_000,
                    "percent": 0.6109
                }
            }
        });

        assert_eq!(
            pi_context_usage(&state, Some(&stats)),
            Some((Some(6109), Some(1_000_000)))
        );
        assert_eq!(pi_context_usage(&state, None), Some((None, Some(200_000))));
    }

    #[test]
    fn recoverable_tool_error_does_not_fail_the_turn() {
        let (pending, commands, _command_rx, mut state) = harness();
        let (events, event_rx) = unbounded();
        for value in [
            json!({"type": "agent_start"}),
            json!({
                "type": "tool_execution_end",
                "toolCallId": "tool-1",
                "toolName": "read",
                "result": {"error": "missing"},
                "isError": true
            }),
            json!({"type": "agent_settled"}),
        ] {
            handle_pi_message(
                PiFlavor::Pi,
                value,
                &pending,
                &commands,
                &events,
                &mut state,
            );
        }

        assert!(matches!(event_rx.recv().unwrap(), DriverEvent::TurnStarted));
        let DriverEvent::RichActivity(completed) = event_rx.recv().unwrap() else {
            panic!("expected a completed rich Pi tool activity");
        };
        assert!(completed.failed);
        assert!(
            completed
                .output
                .as_deref()
                .is_some_and(|output| output.contains("missing"))
        );
        assert!(matches!(
            event_rx.recv().unwrap(),
            DriverEvent::TurnFinished { success: true, .. }
        ));
    }

    #[test]
    fn exhausted_auto_retry_reports_the_provider_error() {
        let (pending, commands, _command_rx, mut state) = harness();
        let (events, event_rx) = unbounded();
        let error = r#"429: {"type":"server_error","message":"overloaded"}"#;
        let failed = json!({"role": "assistant", "content": [], "stopReason": "error", "errorMessage": error});
        for value in [
            json!({"type": "agent_start"}),
            json!({"type": "turn_start"}),
            json!({"type": "message_start", "message": failed}),
            json!({"type": "message_end", "message": failed}),
            json!({"type": "turn_end", "message": failed}),
            json!({"type": "agent_end"}),
            json!({"type": "auto_retry_start", "attempt": 1, "errorMessage": error}),
            json!({"type": "agent_start"}),
            json!({"type": "message_end", "message": failed}),
            json!({"type": "agent_end"}),
            json!({"type": "auto_retry_end", "success": false, "attempt": 1, "finalError": error}),
            json!({"type": "agent_settled"}),
        ] {
            handle_pi_message(
                PiFlavor::Pi,
                value,
                &pending,
                &commands,
                &events,
                &mut state,
            );
        }
        let emitted = event_rx.try_iter().collect::<Vec<_>>();
        assert!(
            emitted
                .iter()
                .any(|event| matches!(event, DriverEvent::Error(message) if message == error))
        );
    }

    #[test]
    fn successful_auto_retry_recovers_the_turn() {
        let (pending, commands, _command_rx, mut state) = harness();
        let (events, event_rx) = unbounded();
        for value in [
            json!({"type": "agent_start"}),
            json!({
                "type": "message_update",
                "assistantMessageEvent": {"type": "error", "error": "temporary"}
            }),
            json!({"type": "auto_retry_end", "success": true}),
            json!({"type": "agent_settled"}),
        ] {
            handle_pi_message(
                PiFlavor::Pi,
                value,
                &pending,
                &commands,
                &events,
                &mut state,
            );
        }

        assert!(matches!(event_rx.recv().unwrap(), DriverEvent::TurnStarted));
        assert!(matches!(event_rx.recv().unwrap(), DriverEvent::Error(_)));
        assert!(matches!(
            event_rx.recv().unwrap(),
            DriverEvent::TurnFinished { success: true, .. }
        ));
    }

    #[test]
    fn non_retryable_message_end_error_fails_turn_and_unwraps_google_json() {
        let (pending, commands, _command_rx, mut state) = harness();
        let (events, event_rx) = unbounded();
        let google_error = r#"{"error":{"message":"{\n  \"error\": {\n    \"code\": 429,\n    \"message\": \"You exceeded your current quota.\",\n    \"status\": \"RESOURCE_EXHAUSTED\"\n  }\n}\n","code":429,"status":"Too Many Requests"}}"#;
        let failed = json!({
            "role": "assistant",
            "content": [],
            "stopReason": "error",
            "errorMessage": google_error,
        });
        for value in [
            json!({"type": "agent_start"}),
            json!({"type": "turn_start"}),
            json!({"type": "message_start", "message": failed}),
            json!({"type": "message_end", "message": failed}),
            json!({"type": "turn_end", "message": failed, "toolResults": []}),
            json!({"type": "agent_end", "willRetry": false}),
            json!({"type": "agent_settled", "aborted": false}),
        ] {
            handle_pi_message(
                PiFlavor::Pi,
                value,
                &pending,
                &commands,
                &events,
                &mut state,
            );
        }

        let emitted = event_rx.try_iter().collect::<Vec<_>>();
        assert!(matches!(emitted.first(), Some(DriverEvent::TurnStarted)));
        assert!(emitted.iter().any(|event| matches!(
            event,
            DriverEvent::Error(message)
                if message == "429 RESOURCE_EXHAUSTED: You exceeded your current quota."
        )));
        assert!(matches!(
            emitted.last(),
            Some(DriverEvent::TurnFinished { success: false, .. })
        ));
    }

    #[test]
    fn unexpected_aborted_message_end_fails_turn_with_reason() {
        let (pending, commands, _command_rx, mut state) = harness();
        let (events, event_rx) = unbounded();
        let aborted = json!({
            "role": "assistant",
            "content": [],
            "stopReason": "aborted",
            "errorMessage": "Request aborted",
        });
        for value in [
            json!({"type": "agent_start"}),
            json!({"type": "turn_start"}),
            json!({"type": "message_start", "message": aborted}),
            json!({"type": "message_end", "message": aborted}),
            json!({"type": "turn_end", "message": aborted, "toolResults": []}),
            json!({"type": "agent_end", "willRetry": false}),
            json!({"type": "agent_settled", "aborted": true}),
        ] {
            handle_pi_message(
                PiFlavor::Pi,
                value,
                &pending,
                &commands,
                &events,
                &mut state,
            );
        }

        let emitted = event_rx.try_iter().collect::<Vec<_>>();
        assert!(emitted.iter().any(|event| matches!(
            event,
            DriverEvent::Error(message) if message == "Request aborted"
        )));
        assert!(matches!(
            emitted.last(),
            Some(DriverEvent::TurnFinished { success: false, .. })
        ));
    }

    #[test]
    fn user_cancelled_abort_does_not_emit_provider_error() {
        let (pending, commands, _command_rx, mut state) = harness();
        let (events, event_rx) = unbounded();
        state.cancel_requested.store(true, Ordering::SeqCst);
        let aborted = json!({
            "role": "assistant",
            "content": [],
            "stopReason": "aborted",
            "errorMessage": "Request aborted",
        });
        for value in [
            json!({"type": "agent_start"}),
            json!({"type": "message_end", "message": aborted}),
            json!({"type": "agent_settled", "aborted": true}),
        ] {
            handle_pi_message(
                PiFlavor::Pi,
                value,
                &pending,
                &commands,
                &events,
                &mut state,
            );
        }

        let emitted = event_rx.try_iter().collect::<Vec<_>>();
        assert!(
            !emitted
                .iter()
                .any(|event| matches!(event, DriverEvent::Error(_)))
        );
        assert!(!state.cancel_requested.load(Ordering::SeqCst));
    }

    #[test]
    fn message_end_error_recovered_by_auto_retry_completes_without_error() {
        let (pending, commands, _command_rx, mut state) = harness();
        let (events, event_rx) = unbounded();
        let failed = json!({
            "role": "assistant",
            "content": [],
            "stopReason": "error",
            "errorMessage": "temporary 503",
        });
        let recovered = json!({
            "role": "assistant",
            "content": [{"type": "text", "text": "Done."}],
            "stopReason": "stop",
        });
        for value in [
            json!({"type": "agent_start"}),
            json!({"type": "message_end", "message": failed}),
            json!({"type": "agent_end", "willRetry": true}),
            json!({"type": "auto_retry_start", "attempt": 1, "errorMessage": "temporary 503"}),
            json!({"type": "agent_start"}),
            json!({"type": "message_end", "message": recovered}),
            json!({"type": "auto_retry_end", "success": true, "attempt": 1}),
            json!({"type": "agent_settled", "aborted": false}),
        ] {
            handle_pi_message(
                PiFlavor::Pi,
                value,
                &pending,
                &commands,
                &events,
                &mut state,
            );
        }

        let emitted = event_rx.try_iter().collect::<Vec<_>>();
        assert!(
            !emitted
                .iter()
                .any(|event| matches!(event, DriverEvent::Error(_)))
        );
        assert!(matches!(
            emitted.last(),
            Some(DriverEvent::TurnFinished { success: true, .. })
        ));
    }
}

#[cfg(test)]
mod launch_tests {
    use super::*;

    fn command() -> std::process::Command {
        std::process::Command::new("pi")
    }

    fn args(command: &std::process::Command) -> Vec<String> {
        command
            .get_args()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect()
    }

    #[test]
    fn a_session_gets_the_title_extension() {
        let mut command = command();
        configure_pi_title_command(&mut command, PiFlavor::Pi, || {
            Ok(PathBuf::from("/bundle/pi/session-title.ts"))
        });
        assert_eq!(
            args(&command),
            ["--extension", "/bundle/pi/session-title.ts"]
        );
    }

    #[test]
    fn a_session_gets_the_command_description_extension() {
        let mut command = command();
        configure_pi_command_description_command(&mut command, PiFlavor::Pi, || {
            Ok(PathBuf::from("/bundle/pi/command-descriptions.ts"))
        });
        assert_eq!(
            args(&command),
            ["--extension", "/bundle/pi/command-descriptions.ts"]
        );
    }

    #[test]
    fn a_missing_command_description_extension_is_skipped() {
        let mut command = command();
        configure_pi_command_description_command(&mut command, PiFlavor::Pi, || {
            Err(anyhow!("missing"))
        });
        assert!(args(&command).is_empty());
    }

    /// The extension strips Raku's title-language note before the agent sees
    /// the request, so it must recognize exactly what Rust appends.
    #[test]
    fn the_title_extension_recognizes_the_title_language_context() {
        let source = include_str!("../../../../resources/pi/session-title.ts");
        let prepared =
            super::super::title_language::TitleLanguageContext::new(crate::model::ProviderKind::Pi)
                .prepare("修复侧边栏的标题更新问题".into());
        let suffix = prepared
            .strip_prefix("修复侧边栏的标题更新问题")
            .expect("the note is appended");
        assert!(suffix.starts_with("\n\n[[raku-session-title-language=cmn]]\n"));
        assert!(suffix.contains("\nAutomatic session titles MUST use Chinese, unless "));
        assert!(suffix.ends_with(".\n[[/raku-session-title-language]]"));
        assert_eq!(suffix.matches('\n').count(), 4);
        let pattern = r"\n\n\[\[raku-session-title-language=[a-z]{3}\]\]\nAutomatic session titles MUST use ([^,\n]+), unless [^\n]*\n\[\[\/raku-session-title-language\]\]$";
        assert!(source.contains(pattern), "the extension's pattern drifted");
    }

    #[test]
    #[ignore = "requires an installed, authenticated pi"]
    fn live_probe_host_tools_images_and_read_only_tools() {
        let local_bin = dirs::home_dir()
            .map(|h| h.join(".local/bin/pi"))
            .filter(|p| p.exists());
        let binary = local_bin
            .or_else(|| crate::command_env::find_executable("pi"))
            .expect("pi is not installed");
        let pi_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../resources/pi")
            .canonicalize()
            .expect("resources/pi exists");
        let fake_host = std::env::temp_dir().join("raku-host-tools-probe/MacOS/raku");
        std::fs::create_dir_all(fake_host.parent().unwrap()).unwrap();
        let resources = fake_host.parent().unwrap().parent().unwrap();
        for directory in ["Resources/pi", "resources/pi"] {
            let dst = resources.join(directory);
            std::fs::create_dir_all(&dst).unwrap();
            std::fs::copy(pi_dir.join("subagent.ts"), dst.join("subagent.ts")).unwrap();
            std::fs::copy(pi_dir.join("host-tools.ts"), dst.join("host-tools.ts")).unwrap();
        }
        unsafe { std::env::set_var(crate::APP_EXECUTABLE_ENV, &fake_host) };

        let (events, event_rx) = crate::driver::test_event_channel();
        let driver = PiDriver::start(
            DriverStartOptions {
                binary,
                cwd: std::env::temp_dir(),
                mode: crate::model::RuntimeMode::FullAccess,
                plan_mode: false,
                model: None,
                reasoning_effort: None,
                service_tier: None,
                context_window: None,
                agent_preset: None,
                provider_cursor: None,
                // Exercises `--tools read,grep,find,ls,browser_inspect,terminal_read --no-mcp` + image block forwarding.
                read_only: true,
                subagent: crate::model::SubagentLaunch {
                    child: true,
                    group_member: true,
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
            "Call `browser_inspect` with action \"screenshot\", then report both the token returned and the dominant color of the image."
                .into(),
        );
        let mut saw_request = false;
        let mut reply = String::new();
        let mut finished = false;
        while let Ok(event) = event_rx.recv_timeout(Duration::from_secs(180)) {
            match event {
                DriverEvent::HostToolRequested(req) => {
                    assert_eq!(req.tool, crate::model::HostToolKind::BrowserInspect);
                    saw_request = true;
                    driver.respond_host_tool(
                        req.request_id,
                        crate::model::HostToolResponse {
                            content: vec![
                                crate::model::HostToolContent::Text {
                                    text: "token: PI-HOST-OK".into(),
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
                    assert!(success, "Pi probe failed: {summary:?}");
                    finished = true;
                    break;
                }
                DriverEvent::Error(error) => panic!("Pi probe error: {error}"),
                _ => {}
            }
        }
        assert!(
            saw_request,
            "Pi did not call browser_inspect in read_only --tools --no-mcp mode"
        );
        assert!(finished);
        assert!(
            reply.contains("PI-HOST-OK") && reply.to_ascii_lowercase().contains("red"),
            "unexpected Pi reply: {reply}"
        );
    }
}
