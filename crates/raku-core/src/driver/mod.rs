//! Local provider runtime owned by `raku-daemon`.

mod activity;
mod agy;
mod agy_mcp;
mod claude;
mod codex;
mod compaction;
mod context_inspection;
mod mcp_elicitation;
mod pi;
mod prompt_images;
mod support;
mod title_language;
mod title_refresh;

pub(crate) use title_language::hide_title_language_context;

use std::path::PathBuf;
use std::sync::Arc;

use crossbeam_channel::{Receiver, SendError, Sender, unbounded};
use raku_protocol::capabilities::RuntimeCapabilities;

use raku_protocol::context_inspection::ContextDetail;

use crate::model::{
    BackgroundWorkKey, DriverEvent, GoalOperation, PlanDecision, ProviderKind,
    ProviderResumeCursor, RuntimeMode, UserInputAnswer,
};

/// Appended to every provider's system instructions so agents can hand the
/// user a runnable command or a decision required to complete their request.
/// Raku renders `sh run` fences with a Run button and `follow-up` fences as
/// decision cards, reporting the result as the user's next message.
pub(crate) const USER_RUN_INSTRUCTIONS: &str = concat!(
    "You are running inside Raku, a desktop client that can run shell commands in the user's own ",
    "terminal. When the user should run a command on their machine themselves rather than you ",
    "running it with your own tools (for example it touches their private data, needs their ",
    "credentials or a password prompt, or they asked for a command to run), put it in a fenced ",
    "code block whose info string is `sh run` (open the fence with ```sh run). Raku shows a Run ",
    "button on that block. When the user clicks it, Raku runs the block in an interactive terminal ",
    "with their login shell in the session's working directory, and when it exits sends you the ",
    "command, its exit code, and the terminal output so you can continue. Only mark self-contained ",
    "commands that are safe to run as written. Use a plain ```sh or ```bash fence for examples, ",
    "explanations, and commands you intend to run yourself. Never mark destructive commands ",
    "without stating clearly what they will do.\n\n",
    "By default, finish your reply without a follow-up card. Only include one when you cannot ",
    "complete the user's current request without essential missing information, a material ",
    "choice you cannot reasonably infer, or explicit approval required for an action not already ",
    "authorized. Continue work that is already authorized and make reasonable assumptions for ",
    "routine, reversible choices. Never add a card for a completed task, a status report, an ",
    "explanation, optional improvements, an offer to do more, or confirmation of work the user ",
    "already requested. Do not invent a next step just to offer buttons. If you are unsure ",
    "whether an answer is required, omit the card.\n\n",
    "When a user decision is truly required, end the reply with a fenced block whose info ",
    "string is `follow-up`: first one short question, then one line per answer as ",
    "`- Label`, your recommended answer first, at most three, each label one to four words ",
    "written as the user's reply (for example `- Yes, fix it` and `- Not now`). Raku hides the ",
    "block and shows the question as a card with a button per answer; a click sends that label ",
    "to you as the user's reply. Put it last, after your full answer. Do not repeat a question ",
    "you already asked in prose or through a question tool."
);

/// System instructions for a read-only side chat. The transport also removes
/// every tool that could modify the project; this tells the model why.
pub(crate) const SIDE_CHAT_INSTRUCTIONS: &str = concat!(
    "You are a side-chat assistant inside Raku. The user is asking a side question about a ",
    "conversation they are having with a separate coding agent; you do not share its session. ",
    "Their first message gives you that conversation. Treat it as context you both already ",
    "share: answer from it directly, and refer to it naturally rather than describing it. ",
    "When the question needs more than the conversation contains, search: read and search ",
    "project files, or search and fetch the web when your tools allow it. You cannot modify files, run ",
    "commands, or take actions; if the user asks for a change, explain what to change instead. ",
    "Answer concisely."
);

/// System instructions for a subagent. It reports to the agent that
/// delegated to it, so the run-block and follow-up conventions do not apply.
pub(crate) const SUBAGENT_INSTRUCTIONS: &str = concat!(
    "You are a subagent inside Raku. Another coding agent delegated a task to you; your first ",
    "message is that task. You report to that agent, not to a person: nobody can answer ",
    "questions, so make reasonable assumptions and say which ones you made. Work until the task ",
    "is done, then end with one final message that is your complete report. Only that final ",
    "message is returned, so put everything the other agent needs in it: the answer or what you ",
    "changed, the file paths and line numbers that matter, and anything you could not do. ",
    "Lead with the answer. The report stays in that agent's context for the rest of its work, so ",
    "keep it under about 400 words unless the task asks for more or for something in full. Point ",
    "to code by path and line instead of quoting it, and leave out how you got there."
);

/// [`SUBAGENT_INSTRUCTIONS`] for a subagent under the read-only execution
/// policy, whose transport has removed every tool that could act.
pub(crate) const SUBAGENT_READ_ONLY_INSTRUCTIONS: &str = concat!(
    "You are a subagent inside Raku. Another coding agent delegated a task to you; your first ",
    "message is that task. You report to that agent, not to a person: nobody can answer ",
    "questions, so make reasonable assumptions and say which ones you made. You can read and ",
    "search project files, and search and fetch the web when your tools allow it. You cannot ",
    "modify files or run commands; if the task needs a change, report what to change instead. ",
    "Work until the task is done, then end with one final message that is your complete report. ",
    "Only that final message is returned, so put everything the other agent needs in it: the ",
    "answer, and the file paths and line numbers that matter. ",
    "Lead with the answer. The report stays in that agent's context for the rest of its work, so ",
    "keep it under about 400 words unless the task asks for more or for something in full. Point ",
    "to code by path and line instead of quoting it, and leave out how you got there."
);

/// System instructions for a scheduled run that may act. Unlike a subagent it
/// answers the user, and it may delegate.
pub(crate) const SCHEDULED_RUN_INSTRUCTIONS: &str = concat!(
    "You are carrying out a scheduled task inside Raku. Nobody is watching this run, so nobody ",
    "can answer questions or approve anything: make reasonable assumptions and say which ones ",
    "you made. Work until the task is done, then end with one final message for the user, in the ",
    "format the task asks for. Lead with the result, and say plainly what you could not do."
);

/// System instructions for a member of a group chat that may edit the
/// workspace. Its turns arrive as `<group from="…">` blocks, explained in its
/// first prompt; this only sets how it works and what it may not do.
pub(crate) const GROUP_MEMBER_INSTRUCTIONS: &str = concat!(
    "You are a member of a group chat inside Raku: the user and several AI agents share one ",
    "conversation. Each message you receive holds what was said since your last turn. Answer ",
    "the user as yourself, in plain Markdown, concisely. You may read and change project files ",
    "and run commands when the user asks for it. Nobody can answer interactive questions or ",
    "approve follow-up cards here, so ask in your reply if you need something."
);

/// [`GROUP_MEMBER_INSTRUCTIONS`] for a member under the read-only execution
/// policy.
pub(crate) const GROUP_MEMBER_READ_ONLY_INSTRUCTIONS: &str = concat!(
    "You are a member of a group chat inside Raku: the user and several AI agents share one ",
    "conversation. Each message you receive holds what was said since your last turn. Answer ",
    "the user as yourself, in plain Markdown, concisely. You can read and search project files, ",
    "and search and fetch the web when your tools allow it. You cannot modify files or run ",
    "commands; if a change is needed, say what to change instead. Nobody can answer interactive ",
    "questions here, so ask in your reply if you need something."
);

/// Static note appended to system instructions whenever host tools are enabled
/// for a runtime. Never include dynamic per-turn URLs, DOM, or terminal output
/// here so provider prompt caches stay intact.
const HOST_TOOLS_INSTRUCTIONS: &str = concat!(
    "When `browser_*` or `terminal_*` tools are enabled, they reach only this task's ",
    "agent-opened and user-shared right-panel browser tabs and terminals. ",
    "A turn may end with a `[[raku-surfaces]]` note listing currently reachable surfaces and live errors."
);

/// Added only when the simulator tools are, so other tasks never read about them.
const SIMULATOR_TOOLS_INSTRUCTIONS: &str = concat!(
    "The `simulator_*` tools show and control iOS simulators in Raku's right panel. ",
    "Prefer them over `simctl` for looking at or touching a simulator, because the user can watch. ",
    "`open` a device to get a tab, then take a snapshot or screenshot before you tap."
);

/// Added for a scheduled run that has host tools.
const SCHEDULED_RUN_TOOLS_INSTRUCTIONS: &str = concat!(
    "The tabs you open stay in the background. They close when this run ends, which also stops ",
    "whatever runs in them and shuts down simulators you booted. You can send work to another ",
    "project only once per run."
);

/// Introduces the user's own text from Settings → Providers, so the model
/// can tell it apart from Raku's conventions above it.
const CUSTOM_INSTRUCTIONS_HEADER: &str =
    "The user added these instructions for this provider and model in Raku's settings:";

/// The system instructions a runtime launches with: Raku's text for its
/// role — a task's own agent, a read-only side chat, a subagent or a group
/// member of either access — optional static host-tools guidance, then the
/// user's custom text, if any.
pub(crate) fn system_instructions(
    read_only: bool,
    subagent: &crate::model::SubagentLaunch,
    host_tools: &crate::model::HostToolLaunch,
    custom: Option<&str>,
) -> String {
    let mut base = role_instructions(read_only, subagent).to_owned();
    if !host_tools.enabled_tools.is_empty() {
        base.push_str("\n\n");
        base.push_str(HOST_TOOLS_INSTRUCTIONS);
        if host_tools
            .enabled_tools
            .iter()
            .any(|tool| tool.is_simulator())
        {
            base.push_str("\n\n");
            base.push_str(SIMULATOR_TOOLS_INSTRUCTIONS);
        }
        if subagent.scheduled.is_some() {
            base.push_str("\n\n");
            base.push_str(SCHEDULED_RUN_TOOLS_INSTRUCTIONS);
        }
    }
    match custom.map(str::trim).filter(|text| !text.is_empty()) {
        Some(custom) => format!("{base}\n\n{CUSTOM_INSTRUCTIONS_HEADER}\n\n{custom}"),
        None => base,
    }
}

fn role_instructions(read_only: bool, subagent: &crate::model::SubagentLaunch) -> &'static str {
    if subagent.group_member {
        return if read_only {
            GROUP_MEMBER_READ_ONLY_INSTRUCTIONS
        } else {
            GROUP_MEMBER_INSTRUCTIONS
        };
    }
    if subagent.scheduled.is_some() && !read_only {
        return SCHEDULED_RUN_INSTRUCTIONS;
    }
    match (subagent.child, read_only) {
        (true, true) => SUBAGENT_READ_ONLY_INSTRUCTIONS,
        (true, false) => SUBAGENT_INSTRUCTIONS,
        (false, true) => SIDE_CHAT_INSTRUCTIONS,
        (false, false) => USER_RUN_INSTRUCTIONS,
    }
}

/// Provider events remain synchronous to send from reader threads, while the
/// bounded wake channel lets the UI sleep until at least one event is ready.
/// Multiple provider writes coalesce into one wake without ever blocking the
/// provider or dropping the events themselves.
#[derive(Clone)]
pub struct DriverEventSender {
    events: Sender<DriverEvent>,
    wake: smol::channel::Sender<()>,
}

impl DriverEventSender {
    pub fn send(&self, event: DriverEvent) -> Result<(), SendError<DriverEvent>> {
        self.events.send(event)?;
        let _ = self.wake.try_send(());
        Ok(())
    }
}

pub(crate) trait DriverEventSink {
    fn send(&self, event: DriverEvent) -> Result<(), SendError<DriverEvent>>;
}

impl DriverEventSink for DriverEventSender {
    fn send(&self, event: DriverEvent) -> Result<(), SendError<DriverEvent>> {
        DriverEventSender::send(self, event)
    }
}

#[cfg(test)]
impl DriverEventSink for Sender<DriverEvent> {
    fn send(&self, event: DriverEvent) -> Result<(), SendError<DriverEvent>> {
        Sender::send(self, event)
    }
}

pub fn event_channel(
    wake: smol::channel::Sender<()>,
) -> (DriverEventSender, Receiver<DriverEvent>) {
    let (events, receiver) = unbounded();
    (DriverEventSender { events, wake }, receiver)
}

#[cfg(test)]
pub(crate) fn test_event_channel() -> (DriverEventSender, Receiver<DriverEvent>) {
    let (wake, _wakes) = smol::channel::bounded(1);
    event_channel(wake)
}

#[derive(Clone)]
pub struct DriverHandle {
    inner: Arc<dyn DriverControl>,
    title_language: Arc<title_language::TitleLanguageContext>,
    /// Reports text this handle appends to prompts to the Context inspector.
    events: Option<DriverEventSender>,
    /// The custom system prompt the transport launched with. A model change
    /// that resolves to different text needs a relaunch to take effect.
    custom_instructions: Option<String>,
}

impl DriverHandle {
    pub fn from_control(control: Arc<dyn DriverControl>) -> Self {
        Self {
            inner: control,
            title_language: Arc::default(),
            events: None,
            custom_instructions: None,
        }
    }

    pub fn custom_instructions(&self) -> Option<&str> {
        self.custom_instructions.as_deref()
    }

    pub fn provider(&self) -> ProviderKind {
        self.inner.provider()
    }

    pub fn compact(&self, request: raku_protocol::compaction::CompactionRequest) {
        self.inner.compact(request);
    }

    pub fn prompt(&self, prompt: String) {
        let typed = prompt.len();
        let prepared = self.title_language.prepare(prompt);
        if let Some(events) = &self.events
            && prepared.len() > typed
            && let Some(suffix) = title_language::appended_context(&prepared)
        {
            let _ = events.send(DriverEvent::PromptInjected(
                raku_protocol::context_inspection::PromptInjection {
                    label: tr!("context_inspector.injection_title_language"),
                    text: suffix.trim().to_owned(),
                },
            ));
        }
        self.inner.prompt(prepared);
    }

    /// Support reported by this live transport, without I/O or locking.
    pub fn capabilities(&self) -> RuntimeCapabilities {
        self.inner.capabilities()
    }

    pub fn steer(&self, prompt: String) {
        self.inner.steer(prompt);
    }

    pub fn cancel(&self) {
        self.inner.cancel();
    }

    pub fn refresh_background_work(&self) {
        self.inner.refresh_background_work();
    }

    pub fn stop_background_work(&self, key: BackgroundWorkKey, control_id: String) {
        self.inner.stop_background_work(key, control_id);
    }

    pub fn respond(&self, request_id: String, option_id: String) {
        self.inner.respond(request_id, option_id);
    }

    pub fn respond_user_input(&self, request_id: String, answers: Vec<UserInputAnswer>) {
        self.inner.respond_user_input(request_id, answers);
    }

    pub fn respond_plan(&self, request_id: String, decision: PlanDecision) {
        self.inner.respond_plan(request_id, decision);
    }

    pub fn respond_subagent(&self, request_id: String, result: String) {
        self.inner.respond_subagent(request_id, result);
    }

    pub fn respond_host_tool(&self, request_id: String, response: crate::model::HostToolResponse) {
        self.inner.respond_host_tool(request_id, response);
    }

    pub fn respond_daemon_tool(&self, request_id: String, response: crate::model::HostToolResponse) {
        self.inner.respond_daemon_tool(request_id, response);
    }

    /// Read or mutate the provider-persisted thread goal. Outcomes arrive
    /// asynchronously as `DriverEvent::GoalUpdated` or `DriverEvent::Error`.
    pub fn goal(&self, operation: GoalOperation) {
        self.inner.goal(operation);
    }

    /// Ask what occupies the context window. The answer arrives as
    /// `DriverEvent::ContextBreakdownUpdated` or `ContextBreakdownFailed`.
    pub fn context_breakdown(&self, detail: ContextDetail) {
        self.inner.context_breakdown(detail);
    }

    /// Ask a demand-driven prediction provider to sample the user's
    /// likely next prompt for the specified settled completion token.
    pub fn request_prompt_suggestion(&self, completion_token: u64) {
        self.inner.request_prompt_suggestion(completion_token);
    }

    /// Cancel any in-flight prompt suggestion sample for `completion_token`.
    pub fn cancel_prompt_suggestion(&self, completion_token: u64) {
        self.inner.cancel_prompt_suggestion(completion_token);
    }

    pub fn apply_options(&self, options: SessionOptions) -> bool {
        self.inner.apply_options(options)
    }

    pub fn rollback(&self, turns: usize) -> anyhow::Result<Option<ProviderResumeCursor>> {
        self.inner.rollback(turns)
    }

    pub fn fork(&self, turns_to_remove: usize) -> anyhow::Result<ProviderResumeCursor> {
        self.inner.fork(turns_to_remove)
    }
}

pub trait DriverControl: Send + Sync {
    fn provider(&self) -> ProviderKind;
    fn compact(&self, _request: raku_protocol::compaction::CompactionRequest) {}
    fn prompt(&self, prompt: String);
    fn capabilities(&self) -> RuntimeCapabilities;
    /// Deliver a steering message to the running turn. Implementations report
    /// the outcome asynchronously through `DriverEvent::SteerAccepted` or
    /// `DriverEvent::SteerRejected`.
    fn steer(&self, _prompt: String) {}
    fn cancel(&self);
    fn refresh_background_work(&self) {}
    fn stop_background_work(&self, _key: BackgroundWorkKey, _control_id: String) {}
    fn respond(&self, request_id: String, option_id: String);
    fn respond_user_input(&self, _request_id: String, _answers: Vec<UserInputAnswer>) {}
    /// Answer a plan the provider is blocked on. Only transports that emit
    /// `PlanProposed` with a request id implement this.
    fn respond_plan(&self, _request_id: String, _decision: PlanDecision) {}
    /// Answer a `SubagentRequested` event. Only transports that expose the
    /// `subagent` tool implement this.
    fn respond_subagent(&self, _request_id: String, _result: String) {}
    /// Answer a `HostToolRequested` event. Only transports that expose Raku's
    /// browser or terminal tools implement this.
    fn respond_host_tool(&self, _request_id: String, _response: crate::model::HostToolResponse) {}
    /// Answer a `DaemonToolRequested` event. Defaults to `respond_host_tool`
    /// so transports sharing the same pending-call map need no duplicate path.
    fn respond_daemon_tool(&self, request_id: String, response: crate::model::HostToolResponse) {
        self.respond_host_tool(request_id, response);
    }
    /// Providers without persisted goals ignore the request; the UI only
    /// offers goal controls where the provider reports one.
    fn goal(&self, _operation: GoalOperation) {}
    /// Answer with `DriverEvent::ContextBreakdownUpdated` or
    /// `ContextBreakdownFailed`; never blocks the caller on the provider.
    fn context_breakdown(&self, detail: ContextDetail);
    /// No-op for drivers that do not support demand-driven prompt suggestions.
    fn request_prompt_suggestion(&self, _completion_token: u64) {}
    /// No-op for drivers that do not support demand-driven prompt suggestions.
    fn cancel_prompt_suggestion(&self, _completion_token: u64) {}
    /// Applies changed turn options to the live session, returning whether the
    /// transport could do it without being restarted. A `false` answer is the
    /// driver asking to be torn down and recreated with the new options.
    fn apply_options(&self, _options: SessionOptions) -> bool {
        false
    }
    fn rollback(&self, turns: usize) -> anyhow::Result<Option<ProviderResumeCursor>>;
    fn fork(&self, _turns_to_remove: usize) -> anyhow::Result<ProviderResumeCursor> {
        anyhow::bail!("conversation forking is not supported by this provider transport")
    }
}

pub struct DriverStartOptions {
    pub binary: PathBuf,
    pub cwd: PathBuf,
    pub mode: RuntimeMode,
    /// Start in the provider's native plan mode. See `AgentSession::plan_mode`.
    pub plan_mode: bool,
    pub model: Option<String>,
    pub reasoning_effort: Option<String>,
    pub service_tier: Option<String>,
    pub context_window: Option<String>,
    pub agent_preset: Option<String>,
    pub provider_cursor: Option<ProviderResumeCursor>,
    /// Side-chat execution policy: the agent may read and search the project
    /// but has no tools that modify files, run commands, or reach MCP servers.
    pub read_only: bool,
    /// Delegation role: which agents this runtime's model may delegate to,
    /// and whether the runtime is itself a subagent.
    pub subagent: crate::model::SubagentLaunch,
    /// Host tools enabled for this runtime on launch.
    pub host_tools: crate::model::HostToolLaunch,
    /// Daemon-hosted read-only data tools (such as `history`) enabled for this
    /// runtime on launch. Injected through the same provider tool channel, but
    /// executed directly inside `raku-daemon`.
    pub daemon_tools: Vec<crate::model::DaemonToolKind>,
    /// The user's system prompt for this provider and model, resolved by the
    /// daemon from its settings. Appended after Raku's own instructions.
    pub custom_instructions: Option<String>,
    /// Daemon setting resolved at launch, for providers that prepare for
    /// predictions when they start (Claude `--prompt-suggestions`, Pi's
    /// prediction extension).
    pub composer_predictions_enabled: bool,
}

/// The subset of `DriverStartOptions` a user can change without starting a new
/// task. Transports that carry these per turn can absorb a change in place;
/// the rest have to be restarted.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SessionOptions {
    pub mode: RuntimeMode,
    pub plan_mode: bool,
    pub model: Option<String>,
    pub reasoning_effort: Option<String>,
    pub service_tier: Option<String>,
    pub context_window: Option<String>,
}

pub(crate) fn start_local(
    provider: ProviderKind,
    options: DriverStartOptions,
    events: DriverEventSender,
) -> anyhow::Result<DriverHandle> {
    provider.validate_access_mode(options.mode)?;
    let title_language = Arc::new(title_language::TitleLanguageContext::new(provider));
    let handle_events = events.clone();
    let custom_instructions = options.custom_instructions.clone();
    let inner: Arc<dyn DriverControl> = match provider {
        ProviderKind::Codex => Arc::new(codex::CodexDriver::start(options, events)?),
        ProviderKind::Pi => Arc::new(pi::PiDriver::start(options, events)?),
        // Claude serves a realtime stream of user messages on stdin — the same
        // transport the Agent SDK drives — which is what lets its Supervised
        // mode ask rather than decide alone.
        ProviderKind::Claude => Arc::new(claude::ClaudeDriver::start(options, events)?),
        ProviderKind::Antigravity => Arc::new(agy::AgyDriver::start(options, events)?),
    };
    Ok(DriverHandle {
        inner,
        title_language,
        events: Some(handle_events),
        custom_instructions,
    })
}

#[cfg(test)]
pub(crate) fn test_solid_red_png_base64() -> String {
    use base64::Engine as _;

    fn crc32(data: &[u8]) -> u32 {
        let mut crc = 0xFFFF_FFFFu32;
        for &byte in data {
            crc ^= u32::from(byte);
            for _ in 0..8 {
                let mask = (crc & 1).wrapping_neg();
                crc = (crc >> 1) ^ (0xEDB8_8320 & mask);
            }
        }
        !crc
    }

    fn adler32(data: &[u8]) -> u32 {
        let (mut s1, mut s2) = (1u32, 0u32);
        for &byte in data {
            s1 = (s1 + u32::from(byte)) % 65521;
            s2 = (s2 + s1) % 65521;
        }
        (s2 << 16) | s1
    }

    fn chunk(kind: &[u8; 4], data: &[u8], out: &mut Vec<u8>) {
        out.extend_from_slice(&(data.len() as u32).to_be_bytes());
        out.extend_from_slice(kind);
        out.extend_from_slice(data);
        let mut crc_input = Vec::with_capacity(4 + data.len());
        crc_input.extend_from_slice(kind);
        crc_input.extend_from_slice(data);
        out.extend_from_slice(&crc32(&crc_input).to_be_bytes());
    }

    let mut raw = Vec::new();
    for _ in 0..16 {
        raw.push(0);
        for _ in 0..16 {
            raw.extend_from_slice(&[255, 0, 0, 255]);
        }
    }
    let mut zlib = vec![0x78, 0x01, 0x01];
    let len = raw.len() as u16;
    zlib.extend_from_slice(&len.to_le_bytes());
    zlib.extend_from_slice(&(!len).to_le_bytes());
    zlib.extend_from_slice(&raw);
    zlib.extend_from_slice(&adler32(&raw).to_be_bytes());

    let mut ihdr = Vec::new();
    ihdr.extend_from_slice(&16u32.to_be_bytes());
    ihdr.extend_from_slice(&16u32.to_be_bytes());
    ihdr.extend_from_slice(&[8, 6, 0, 0, 0]);

    let mut png = vec![137, 80, 78, 71, 13, 10, 26, 10];
    chunk(b"IHDR", &ihdr, &mut png);
    chunk(b"IDAT", &zlib, &mut png);
    chunk(b"IEND", &[], &mut png);
    base64::engine::general_purpose::STANDARD.encode(&png)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_group_member_answers_the_user_rather_than_reporting_to_an_agent() {
        let member = crate::model::SubagentLaunch {
            child: true,
            group_member: true,
            ..Default::default()
        };
        let no_host_tools = crate::model::HostToolLaunch::default();
        assert_eq!(
            system_instructions(true, &member, &no_host_tools, None),
            GROUP_MEMBER_READ_ONLY_INSTRUCTIONS
        );
        assert_eq!(
            system_instructions(false, &member, &no_host_tools, None),
            GROUP_MEMBER_INSTRUCTIONS
        );
        let with_host_tools = crate::model::HostToolLaunch {
            enabled_tools: vec![crate::model::HostToolKind::BrowserInspect],
        };
        let group_with_tools = system_instructions(true, &member, &with_host_tools, None);
        assert!(group_with_tools.starts_with(GROUP_MEMBER_READ_ONLY_INSTRUCTIONS));
        assert!(group_with_tools.contains(HOST_TOOLS_INSTRUCTIONS));

        let subagent = crate::model::SubagentLaunch {
            child: true,
            ..Default::default()
        };
        assert_eq!(
            system_instructions(false, &subagent, &no_host_tools, None),
            SUBAGENT_INSTRUCTIONS
        );
    }

    #[test]
    fn a_scheduled_run_may_delegate_but_a_subagent_or_member_may_not() {
        let subagent = crate::model::SubagentLaunch {
            child: true,
            ..Default::default()
        };
        let member = crate::model::SubagentLaunch {
            group_member: true,
            ..subagent.clone()
        };
        let scheduled = crate::model::SubagentLaunch {
            scheduled: Some(uuid::Uuid::new_v4()),
            ..subagent.clone()
        };
        assert!(crate::model::SubagentLaunch::default().may_delegate());
        assert!(!subagent.may_delegate());
        assert!(!member.may_delegate());
        assert!(scheduled.may_delegate());
        assert!(!scheduled.is_default());
        assert_eq!(
            system_instructions(
                false,
                &scheduled,
                &crate::model::HostToolLaunch::default(),
                None
            ),
            SCHEDULED_RUN_INSTRUCTIONS
        );

        let with_host_tools = crate::model::HostToolLaunch {
            enabled_tools: vec![crate::model::HostToolKind::BrowserInspect],
        };
        let run = system_instructions(false, &scheduled, &with_host_tools, None);
        assert!(run.starts_with(SCHEDULED_RUN_INSTRUCTIONS));
        assert!(run.ends_with(SCHEDULED_RUN_TOOLS_INSTRUCTIONS));
        let task = crate::model::SubagentLaunch::default();
        assert!(
            !system_instructions(false, &task, &with_host_tools, None)
                .contains(SCHEDULED_RUN_TOOLS_INSTRUCTIONS)
        );
    }

    #[test]
    fn custom_instructions_follow_raku_s_own() {
        let launch = crate::model::SubagentLaunch::default();
        let no_host_tools = crate::model::HostToolLaunch::default();
        assert_eq!(
            system_instructions(false, &launch, &no_host_tools, Some("  \n ")),
            USER_RUN_INSTRUCTIONS
        );
        let text = system_instructions(
            false,
            &launch,
            &no_host_tools,
            Some("  Answer in French.\n"),
        );
        assert!(text.starts_with(USER_RUN_INSTRUCTIONS));
        assert!(text.ends_with(&format!(
            "\n\n{CUSTOM_INSTRUCTIONS_HEADER}\n\nAnswer in French."
        )));

        let with_tools = crate::model::HostToolLaunch {
            enabled_tools: vec![crate::model::HostToolKind::BrowserInspect],
        };
        let text_with_tools =
            system_instructions(false, &launch, &with_tools, Some("Answer in French."));
        assert!(text_with_tools.contains(HOST_TOOLS_INSTRUCTIONS));
        assert!(text_with_tools.ends_with(&format!(
            "\n\n{CUSTOM_INSTRUCTIONS_HEADER}\n\nAnswer in French."
        )));
    }

    #[test]
    fn unsupported_access_modes_fail_before_opening_a_transport() {
        for mode in [RuntimeMode::Ask, RuntimeMode::Auto] {
            let (wake, _) = smol::channel::bounded(1);
            let (events, _) = event_channel(wake);
            let result = start_local(
                ProviderKind::Pi,
                DriverStartOptions {
                    binary: "/missing/raku-capability-test-provider".into(),
                    cwd: "/missing/raku-capability-test-workspace".into(),
                    mode,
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
            );
            let error = result
                .err()
                .expect("unsupported start must fail")
                .downcast::<raku_protocol::capabilities::UnsupportedAccessMode>()
                .unwrap();
            assert_eq!(error.provider, ProviderKind::Pi);
            assert_eq!(error.mode, mode);
        }
    }

    #[test]
    fn provider_events_coalesce_wakes_without_dropping_payloads() {
        let (wake, wakes) = smol::channel::bounded(1);
        let (events, received) = event_channel(wake);

        events.send(DriverEvent::TextDelta("one".into())).unwrap();
        events.send(DriverEvent::TextDelta("two".into())).unwrap();

        assert_eq!(wakes.try_recv(), Ok(()));
        assert!(matches!(
            wakes.try_recv(),
            Err(smol::channel::TryRecvError::Empty)
        ));
        assert!(matches!(received.try_recv(), Ok(DriverEvent::TextDelta(text)) if text == "one"));
        assert!(matches!(received.try_recv(), Ok(DriverEvent::TextDelta(text)) if text == "two"));
    }
}
