//! Provider-neutral handle implemented by the desktop RPC adapter.

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use crossbeam_channel::{Receiver, SendError, Sender, bounded, select, unbounded};
use parking_lot::Mutex;
use raku_protocol::capabilities::RuntimeCapabilities;
use raku_protocol::context_inspection::ContextDetail;
use raku_protocol::model::{
    BackgroundWorkKey, DriverEvent, GoalOperation, HostToolLaunch, HostToolResponse, PlanDecision,
    ProviderKind, ProviderResumeCursor, RuntimeEventCursor, RuntimeMode, UserInputAnswer,
};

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

pub fn event_channel(
    wake: smol::channel::Sender<()>,
) -> (DriverEventSender, Receiver<DriverEvent>) {
    let (events, receiver) = unbounded();
    (DriverEventSender { events, wake }, receiver)
}

#[derive(Clone)]
pub struct DriverHandle {
    inner: Arc<dyn DriverControl>,
}

impl DriverHandle {
    pub fn from_control(control: Arc<dyn DriverControl>) -> Self {
        Self { inner: control }
    }

    pub fn compact(&self, request: raku_protocol::compaction::CompactionRequest) {
        self.inner.compact(request);
    }

    pub fn runtime_id(&self) -> Option<uuid::Uuid> {
        self.inner.runtime_id()
    }

    pub fn prompt(&self, prompt: String) {
        self.inner.prompt(prompt);
    }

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

    pub fn respond_host_tool(&self, request_id: String, response: HostToolResponse) {
        self.inner.respond_host_tool(request_id, response);
    }

    /// Read or mutate the provider-persisted thread goal. Outcomes arrive
    /// asynchronously as `DriverEvent::GoalUpdated` or `DriverEvent::Error`.
    pub fn goal(&self, operation: GoalOperation) {
        self.inner.goal(operation);
    }

    /// Ask what occupies the context window. The answer arrives as a
    /// `ContextBreakdownUpdated` or `ContextBreakdownFailed` driver event.
    pub fn context_breakdown(&self, detail: ContextDetail) {
        self.inner.context_breakdown(detail);
    }

    /// Ask a demand-driven prediction provider (Codex) to sample the user's
    /// likely next prompt for `completion_token`.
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

    pub fn close(&self) {
        self.inner.close();
    }
}

pub trait DriverControl: Send + Sync {
    fn runtime_id(&self) -> Option<uuid::Uuid> {
        None
    }
    fn compact(&self, _request: raku_protocol::compaction::CompactionRequest) {}
    fn prompt(&self, prompt: String);
    fn capabilities(&self) -> RuntimeCapabilities;
    fn steer(&self, _prompt: String) {}
    fn cancel(&self);
    fn refresh_background_work(&self) {}
    fn stop_background_work(&self, _key: BackgroundWorkKey, _control_id: String) {}
    fn respond(&self, request_id: String, option_id: String);
    fn respond_user_input(&self, _request_id: String, _answers: Vec<UserInputAnswer>) {}
    fn respond_plan(&self, _request_id: String, _decision: PlanDecision) {}
    fn respond_subagent(&self, _request_id: String, _result: String) {}
    fn respond_host_tool(&self, _request_id: String, _response: HostToolResponse) {}
    fn goal(&self, _operation: GoalOperation) {}
    fn context_breakdown(&self, _detail: ContextDetail) {}
    fn request_prompt_suggestion(&self, _completion_token: u64) {}
    fn cancel_prompt_suggestion(&self, _completion_token: u64) {}
    fn apply_options(&self, _options: SessionOptions) -> bool {
        false
    }
    fn rollback(&self, turns: usize) -> anyhow::Result<Option<ProviderResumeCursor>>;
    fn fork(&self, _turns_to_remove: usize) -> anyhow::Result<ProviderResumeCursor> {
        anyhow::bail!("conversation forking is not supported by this provider transport")
    }
    fn close(&self) {}
}

pub struct DriverStartOptions {
    pub binary: PathBuf,
    pub cwd: PathBuf,
    pub mode: RuntimeMode,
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
    pub subagent: raku_protocol::model::SubagentLaunch,
    /// Host tools enabled for this runtime.
    pub host_tools: HostToolLaunch,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SessionOptions {
    pub mode: RuntimeMode,
    pub plan_mode: bool,
    pub model: Option<String>,
    pub reasoning_effort: Option<String>,
    pub service_tier: Option<String>,
    pub context_window: Option<String>,
}

pub fn start_remote(
    daemon: crate::DaemonSupervisor,
    session_id: uuid::Uuid,
    provider: ProviderKind,
    options: DriverStartOptions,
    events: DriverEventSender,
) -> anyhow::Result<DriverHandle> {
    let client = daemon.client();
    let runtime_id = uuid::Uuid::new_v4();
    let command = crate::Command::Start {
        options: crate::WireDriverStartOptions {
            provider: crate::encode_enum(provider)?,
            binary: options.binary,
            cwd: options.cwd,
            mode: crate::encode_enum(options.mode)?,
            plan_mode: options.plan_mode,
            model: options.model,
            reasoning_effort: options.reasoning_effort,
            service_tier: options.service_tier,
            context_window: options.context_window,
            agent_preset: options.agent_preset,
            provider_cursor: options
                .provider_cursor
                .map(serde_json::to_value)
                .transpose()?,
            read_only: options.read_only,
            subagent: options.subagent,
            host_tools: options.host_tools,
        },
    };
    let capabilities = match client.request(session_id, runtime_id, command) {
        Ok(crate::ResponsePayload::Started { capabilities }) => capabilities,
        Ok(_) => anyhow::bail!("Raku daemon returned an invalid start response"),
        Err(error) => return Err(error),
    };
    connect_remote(
        daemon,
        client,
        session_id,
        runtime_id,
        capabilities,
        None,
        events,
    )
}

pub fn attach_remote(
    daemon: crate::DaemonSupervisor,
    client: crate::DaemonClient,
    session_id: uuid::Uuid,
    runtime_id: uuid::Uuid,
    capabilities: RuntimeCapabilities,
    replay_cursor: Option<RuntimeEventCursor>,
    events: DriverEventSender,
) -> anyhow::Result<DriverHandle> {
    connect_remote(
        daemon,
        client,
        session_id,
        runtime_id,
        capabilities,
        replay_cursor,
        events,
    )
}

fn connect_remote(
    daemon: crate::DaemonSupervisor,
    initial_client: crate::DaemonClient,
    session_id: uuid::Uuid,
    runtime_id: uuid::Uuid,
    capabilities: RuntimeCapabilities,
    replay_cursor: Option<RuntimeEventCursor>,
    events: DriverEventSender,
) -> anyhow::Result<DriverHandle> {
    let client_updates = daemon.subscribe_clients();
    let active_client = Arc::new(Mutex::new(initial_client.clone()));
    let forwarding_client = active_client.clone();
    let closed = Arc::new(AtomicBool::new(false));
    let forwarding_closed = closed.clone();
    let (shutdown, forwarding_shutdown) = bounded(1);
    let forwarding_events = events.clone();
    let thread_initial_client = initial_client.clone();
    let spawn = std::thread::Builder::new()
        .name(format!("raku-daemon-session-{session_id}"))
        .spawn(move || {
            let mut client = thread_initial_client;
            let mut remote_events = client.subscribe(session_id, runtime_id);
            loop {
                let disconnected = loop {
                    select! {
                        recv(forwarding_shutdown) -> _ => return,
                        recv(remote_events) -> sequenced => {
                            let Ok(sequenced) = sequenced else {
                                break true;
                            };
                            if replay_cursor.is_some_and(|cursor| {
                                cursor.runtime_id == sequenced.runtime_id
                                    && cursor.epoch == sequenced.epoch
                                    && cursor.sequence >= sequenced.sequence
                            }) {
                                continue;
                            }
                            let cursor = RuntimeEventCursor {
                                runtime_id: sequenced.runtime_id,
                                epoch: sequenced.epoch,
                                sequence: sequenced.sequence,
                            };
                            let event = match crate::event_from_wire(sequenced.event) {
                                Ok(event) => event,
                                Err(error) => DriverEvent::Error(format!(
                                    "Raku daemon sent an invalid event: {error}"
                                )),
                            };
                            let process_exited = matches!(&event, DriverEvent::ProcessExited);
                            if forwarding_events.send(event).is_err()
                                || forwarding_events
                                    .send(DriverEvent::RuntimeEventCursorAdvanced(cursor))
                                    .is_err()
                            {
                                return;
                            }
                            if process_exited {
                                break false;
                            }
                        }
                    }
                };
                client.unsubscribe(session_id, runtime_id);
                if !disconnected || forwarding_closed.load(Ordering::Acquire) {
                    break;
                }

                // A closed WebSocket says nothing about the provider process.
                // Wait for the supervisor's next connection, then ask that
                // daemon whether this exact runtime survived before changing
                // the task status.
                'reconnect: loop {
                    let replacement = loop {
                        select! {
                            recv(forwarding_shutdown) -> _ => return,
                            recv(client_updates) -> replacement => {
                                let Ok(replacement) = replacement else {
                                    return;
                                };
                                if !client.same_connection(&replacement) {
                                    break replacement;
                                }
                            }
                        }
                    };
                    let attached = replacement.request(
                        session_id,
                        uuid::Uuid::nil(),
                        crate::Command::AttachSession,
                    );
                    match attached {
                        Ok(crate::ResponsePayload::SessionRuntime {
                            runtime_id: Some(attached_runtime_id),
                            ..
                        }) if attached_runtime_id == runtime_id => {
                            *forwarding_client.lock() = replacement.clone();
                            client = replacement;
                            remote_events = client.subscribe(session_id, runtime_id);
                            break 'reconnect;
                        }
                        Ok(crate::ResponsePayload::SessionRuntime { .. }) => {
                            let _ = forwarding_events.send(DriverEvent::ProcessExited);
                            return;
                        }
                        Ok(_) => {
                            let _ = forwarding_events.send(DriverEvent::Error(
                                "Raku daemon returned an invalid runtime attachment response"
                                    .into(),
                            ));
                            return;
                        }
                        Err(_) => {
                            // This replacement also disappeared. Its client
                            // channel will be followed by another supervisor
                            // publication; keep waiting inside `'reconnect` until
                            // a connection can answer authoritatively.
                            client = replacement;
                        }
                    }
                }
            }
        });
    if let Err(error) = spawn {
        initial_client.unsubscribe(session_id, runtime_id);
        return Err(error.into());
    }
    Ok(DriverHandle::from_control(Arc::new(RemoteDriverControl {
        client: active_client,
        session_id,
        runtime_id,
        capabilities,
        events,
        closed,
        shutdown,
    })))
}

struct RemoteDriverControl {
    client: Arc<Mutex<crate::DaemonClient>>,
    session_id: uuid::Uuid,
    runtime_id: uuid::Uuid,
    capabilities: RuntimeCapabilities,
    events: DriverEventSender,
    closed: Arc<AtomicBool>,
    shutdown: Sender<()>,
}

impl RemoteDriverControl {
    fn notify(&self, command: crate::Command) {
        let client = self.client.lock().clone();
        if let Err(error) = client.notify(self.session_id, self.runtime_id, command) {
            let _ = self.events.send(DriverEvent::Error(format!(
                "Raku daemon command failed: {error}"
            )));
        }
    }
}

impl DriverControl for RemoteDriverControl {
    fn runtime_id(&self) -> Option<uuid::Uuid> {
        Some(self.runtime_id)
    }

    fn compact(&self, request: raku_protocol::compaction::CompactionRequest) {
        self.notify(crate::Command::Compact { request });
    }

    fn prompt(&self, prompt: String) {
        self.notify(crate::Command::Prompt { prompt });
    }

    fn capabilities(&self) -> RuntimeCapabilities {
        self.capabilities
    }

    fn steer(&self, prompt: String) {
        self.notify(crate::Command::Steer { prompt });
    }

    fn cancel(&self) {
        self.notify(crate::Command::Cancel);
    }

    fn refresh_background_work(&self) {
        self.notify(crate::Command::RefreshBackgroundWork);
    }

    fn stop_background_work(&self, key: BackgroundWorkKey, control_id: String) {
        match serde_json::to_value(key) {
            Ok(key) => self.notify(crate::Command::StopBackgroundWork { key, control_id }),
            Err(error) => {
                let _ = self.events.send(DriverEvent::Error(format!(
                    "could not encode background-work command: {error}"
                )));
            }
        }
    }

    fn respond(&self, request_id: String, option_id: String) {
        self.notify(crate::Command::Respond {
            request_id,
            option_id,
        });
    }

    fn respond_user_input(
        &self,
        request_id: String,
        answers: Vec<UserInputAnswer>,
    ) {
        self.notify(crate::Command::RespondUserInput {
            request_id,
            answers,
        });
    }

    fn respond_subagent(&self, request_id: String, result: String) {
        self.notify(crate::Command::RespondSubagent { request_id, result });
    }

    fn respond_host_tool(&self, request_id: String, response: HostToolResponse) {
        self.notify(crate::Command::RespondHostTool {
            request_id,
            response,
        });
    }

    fn respond_plan(&self, request_id: String, decision: PlanDecision) {
        self.notify(crate::Command::RespondPlan {
            request_id,
            decision,
        });
    }

    fn goal(&self, operation: GoalOperation) {
        self.notify(crate::Command::Goal { operation });
    }

    fn context_breakdown(&self, detail: ContextDetail) {
        self.notify(crate::Command::FetchContextBreakdown { detail });
    }

    fn request_prompt_suggestion(&self, completion_token: u64) {
        self.notify(crate::Command::RequestPromptSuggestion { completion_token });
    }

    fn cancel_prompt_suggestion(&self, completion_token: u64) {
        self.notify(crate::Command::CancelPromptSuggestion { completion_token });
    }

    fn apply_options(&self, options: SessionOptions) -> bool {
        let options = (|| {
            Ok::<_, anyhow::Error>(crate::WireSessionOptions {
                mode: crate::encode_enum(options.mode)?,
                plan_mode: options.plan_mode,
                model: options.model,
                reasoning_effort: options.reasoning_effort,
                service_tier: options.service_tier,
                context_window: options.context_window,
            })
        })();
        let Ok(options) = options else {
            return false;
        };
        let client = self.client.lock().clone();
        matches!(
            client.request(
                self.session_id,
                self.runtime_id,
                crate::Command::ApplyOptions { options }
            ),
            Ok(crate::ResponsePayload::OptionsApplied { applied: true })
        )
    }

    fn rollback(&self, turns: usize) -> anyhow::Result<Option<ProviderResumeCursor>> {
        let client = self.client.lock().clone();
        match client.request(
            self.session_id,
            self.runtime_id,
            crate::Command::Rollback { turns },
        )? {
            crate::ResponsePayload::Cursor { cursor } => cursor
                .map(serde_json::from_value)
                .transpose()
                .map_err(Into::into),
            _ => anyhow::bail!("Raku daemon returned an invalid rollback response"),
        }
    }

    fn fork(&self, turns_to_remove: usize) -> anyhow::Result<ProviderResumeCursor> {
        let client = self.client.lock().clone();
        match client.request(
            self.session_id,
            self.runtime_id,
            crate::Command::Fork { turns_to_remove },
        )? {
            crate::ResponsePayload::Cursor {
                cursor: Some(cursor),
            } => serde_json::from_value(cursor).map_err(Into::into),
            _ => anyhow::bail!("Raku daemon returned an invalid fork response"),
        }
    }

    fn close(&self) {
        self.notify(crate::Command::CloseSession);
    }
}

impl Drop for RemoteDriverControl {
    fn drop(&mut self) {
        self.closed.store(true, Ordering::Release);
        let _ = self.shutdown.try_send(());
        let client = self.client.lock().clone();
        client.unsubscribe(self.session_id, self.runtime_id);
    }
}
