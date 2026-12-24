use std::collections::{HashMap, VecDeque};
use std::io;
use std::net::{TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Weak};
use std::time::Duration;

use anyhow::{Context as _, bail};
use crossbeam_channel::{Receiver, Sender, TrySendError, bounded, select, unbounded};
use parking_lot::Mutex;
use polling::{Event, Events, Poller};
use subtle::ConstantTimeEq as _;
use tungstenite::handshake::server::{
    ErrorResponse, Request as HandshakeRequest, Response as HandshakeResponse,
};
use tungstenite::http::StatusCode;
use tungstenite::protocol::WebSocketConfig;
use tungstenite::{Message, WebSocket, accept_hdr_with_config};
use uuid::Uuid;

use crate::model::{
    AgentSession, HostToolRequest, OwnerCapabilities, OwnerRequest, Project, ProviderKind,
    SessionAutomation, SessionStatus, SubagentRequest,
};
use crate::protocol::{
    ClientMessage, Command, PROTOCOL_VERSION, ReplayCursor, Request, ResponseOutcome,
    ResponsePayload, RpcError, SequencedEvent, ServerMessage, WireDriverEvent,
};
use crate::protocol::{MAX_HANDSHAKE_MESSAGE_BYTES, MAX_WIRE_MESSAGE_BYTES};

/// How long the accept loop and idle connections block before rechecking the
/// shared shutdown flag. Sockets and queues wake them as soon as there is
/// work, and an in-band `Shutdown` wakes the accept loop directly, so this
/// only bounds how late a flag set elsewhere (the parent-process monitor,
/// itself polled every 500 ms) is noticed.
const SHUTDOWN_CHECK_INTERVAL: Duration = Duration::from_millis(500);
/// A socket write that makes no progress for this long means the client is
/// not reading. Keeping the connection would let its event queue grow without
/// bound, so it is dropped; clients reconnect and resume from their cursors.
const SOCKET_WRITE_STALL_TIMEOUT: Duration = Duration::from_secs(5);
const MAX_CONNECTIONS: usize = 64;
const MAX_REPLAY_EVENTS_PER_SESSION: usize = 2048;
/// Per-subscriber cap on queued daemon messages. A subscriber that falls this
/// far behind live events is dropped instead of buffered for, so a stalled
/// client cannot make the daemon's heap grow at the stream rate forever.
const MAX_QUEUED_MESSAGES_PER_SUBSCRIBER: usize = 16384;
/// Subscribe replay is capped at half the subscriber queue, keeping the newest
/// events per active runtime so live broadcasts have headroom and reconnecting
/// clients never enter a kick loop when many sessions have full journals.
const MAX_REPLAY_MESSAGES_ON_SUBSCRIBE: usize = MAX_QUEUED_MESSAGES_PER_SUBSCRIBER / 2;
const MAX_CACHED_RESPONSES: usize = 2048;
/// Responses are cached by request id so a client that missed a reply can
/// fetch it after reconnecting. Caching is bounded by bytes as well as count:
/// outcomes such as a hydrated session can be megabytes, and a count-only cap
/// would let a handful of them pin hundreds of megabytes in the daemon.
const MAX_CACHED_RESPONSE_BYTES: usize = 64 * 1024 * 1024;
#[derive(Clone, Debug, Default)]
pub struct ServerOptions {
    /// Only a daemon owned by the desktop process should accept the global
    /// shutdown control message.
    pub allow_shutdown: bool,
}

struct ConnectionPermit(Arc<AtomicUsize>);

impl Drop for ConnectionPermit {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::AcqRel);
    }
}

pub trait Backend: Send + Sync + 'static {
    fn handle(&self, request: Request, events: EventSink) -> anyhow::Result<ResponsePayload>;

    fn hub(&self) -> Option<Arc<Hub>> {
        None
    }

    fn shutdown(&self) {}
}

#[derive(Clone)]
pub struct EventSink {
    session_id: Uuid,
    runtime_id: Uuid,
    hub: Arc<Hub>,
}

impl EventSink {
    pub fn send(&self, event: WireDriverEvent) -> anyhow::Result<()> {
        if matches!(
            event.kind.as_str(),
            "hostToolRequested" | "subagentRequested"
        ) {
            self.hub
                .route_to_owner(self.session_id, self.runtime_id, event);
            return Ok(());
        }
        if event.kind == "requestResolved"
            && let Some(request_id) = event
                .payload
                .get("requestId")
                .and_then(serde_json::Value::as_str)
        {
            self.hub
                .resolve_owner_request(self.session_id, self.runtime_id, request_id);
        }
        self.hub.emit(self.session_id, self.runtime_id, event, true);
        Ok(())
    }

    /// Broadcast a live-only event without retaining it in the replay journal.
    /// High-volume PTY output is meaningful only to a terminal emulator that
    /// is currently attached; replaying raw chunks into a fresh emulator would
    /// also retain an unbounded terminal transcript in daemon memory.
    pub fn send_ephemeral(&self, event: WireDriverEvent) -> anyhow::Result<()> {
        if matches!(
            event.kind.as_str(),
            "hostToolRequested" | "subagentRequested"
        ) {
            self.hub
                .route_to_owner(self.session_id, self.runtime_id, event);
            return Ok(());
        }
        if event.kind == "requestResolved"
            && let Some(request_id) = event
                .payload
                .get("requestId")
                .and_then(serde_json::Value::as_str)
        {
            self.hub
                .resolve_owner_request(self.session_id, self.runtime_id, request_id);
        }
        self.hub
            .emit(self.session_id, self.runtime_id, event, false);
        Ok(())
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum OwnerFailFast {
    HostTool {
        request_id: String,
        code: &'static str,
        message: String,
    },
    Subagent {
        request_id: String,
        message: String,
    },
}

pub type OwnerFailFastFn = Arc<dyn Fn(Uuid, Uuid, OwnerFailFast) + Send + Sync>;

const SUBAGENT_DISCONNECT_GRACE: Duration = Duration::from_secs(15);

#[derive(Clone, Copy, Eq, PartialEq)]
enum OwnerRequestKind {
    HostTool,
    Subagent,
}

enum PendingOwnerKind {
    HostTool,
    Subagent { request: SubagentRequest },
}

impl PendingOwnerKind {
    fn kind(&self) -> OwnerRequestKind {
        match self {
            Self::HostTool => OwnerRequestKind::HostTool,
            Self::Subagent { .. } => OwnerRequestKind::Subagent,
        }
    }
}

struct PendingOwnerRequest {
    kind: PendingOwnerKind,
    owner_subscriber_id: Option<u64>,
    grace_cancel: Option<Sender<()>>,
}

struct FailFastItem {
    session_id: Uuid,
    runtime_id: Uuid,
    detail: OwnerFailFast,
}

/// One connected client's delivery state.
struct Subscriber {
    messages: Sender<ServerMessage>,
    /// Signalled when the subscriber falls too far behind and is dropped from
    /// the hub. The connection polls it and closes, letting the client
    /// reconnect and resume from its last replayed cursor.
    kicked: Sender<()>,
}

impl Subscriber {
    fn new(messages: Sender<ServerMessage>) -> (Self, Receiver<()>) {
        let (kicked, kicked_rx) = unbounded();
        (Self { messages, kicked }, kicked_rx)
    }
}

#[derive(Default)]
struct HubState {
    next_subscriber_id: u64,
    task_state_revision: u64,
    subscribers: HashMap<u64, Subscriber>,
    owner: Option<(u64, OwnerCapabilities)>,
    pending_owner_requests: HashMap<(Uuid, Uuid, String), PendingOwnerRequest>,
    cancel_generations: HashMap<(Uuid, Uuid), u64>,
    active_runtimes: HashMap<Uuid, Uuid>,
    next_sequences: HashMap<(Uuid, Uuid), u64>,
    journal: HashMap<(Uuid, Uuid), VecDeque<SequencedEvent>>,
    responses: VecDeque<(Uuid, ResponseOutcome, usize)>,
    cached_response_bytes: usize,
    catalog_projects: HashMap<Uuid, ProjectCatalogEntry>,
    catalog_sessions: HashMap<Uuid, SessionCatalogEntry>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct ProjectCatalogEntry {
    name: String,
    path: std::path::PathBuf,
    created_at: u64,
}

impl From<&Project> for ProjectCatalogEntry {
    fn from(project: &Project) -> Self {
        Self {
            name: project.name.clone(),
            path: project.path.clone(),
            created_at: project.created_at,
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct SessionCatalogEntry {
    title: String,
    auto_title: Option<String>,
    project_id: Uuid,
    provider: ProviderKind,
    model: Option<String>,
    status: SessionStatus,
    created_at: u64,
    last_reply_at: Option<u64>,
    automation: Option<SessionAutomation>,
}

impl From<&AgentSession> for SessionCatalogEntry {
    fn from(session: &AgentSession) -> Self {
        Self {
            title: session.title.clone(),
            auto_title: session.auto_title.clone(),
            project_id: session.project_id,
            provider: session.provider,
            model: session.model.clone(),
            status: session.status,
            created_at: session.created_at,
            last_reply_at: session.last_reply_at,
            automation: session.automation.clone(),
        }
    }
}

pub struct Hub {
    epoch: Uuid,
    state: Mutex<HubState>,
    fail_fast: Mutex<Option<OwnerFailFastFn>>,
    subagent_grace: Duration,
}

impl Default for Hub {
    fn default() -> Self {
        Self {
            epoch: Uuid::new_v4(),
            state: Mutex::new(HubState::default()),
            fail_fast: Mutex::new(None),
            subagent_grace: SUBAGENT_DISCONNECT_GRACE,
        }
    }
}

struct DispatchedRequest {
    request: Request,
    outgoing: Sender<ServerMessage>,
    source_subscriber_id: u64,
}

struct RuntimeMailbox {
    id: Uuid,
    sender: Sender<DispatchedRequest>,
}

struct RequestDispatcher {
    backend: Arc<dyn Backend>,
    hub: Arc<Hub>,
    /// Ordinary streaming saves are notifications. Keep their commit order
    /// so an awaited save can act as a barrier before taking a backup,
    /// without copying every resident transcript on the UI thread. Snapshot
    /// I/O remains independent and never holds this writer's queue up.
    task_save_mailbox: Mutex<Option<Sender<DispatchedRequest>>>,
    /// A live provider runtime is an actor owned by the daemon, not by any
    /// particular WebSocket connection. One mailbox per session preserves
    /// lifecycle order across desktop and web clients without serializing
    /// unrelated sessions or read-only requests.
    runtime_mailboxes: Arc<Mutex<HashMap<Uuid, RuntimeMailbox>>>,
}

impl Hub {
    #[cfg(test)]
    pub(crate) fn with_subagent_grace_window(grace: Duration) -> Self {
        Self {
            subagent_grace: grace,
            ..Self::default()
        }
    }

    pub fn set_owner_fail_fast(&self, callback: OwnerFailFastFn) {
        *self.fail_fast.lock() = Some(callback);
    }

    fn invoke_fail_fast(&self, items: Vec<FailFastItem>) {
        if items.is_empty() {
            return;
        }
        let callback = self.fail_fast.lock().clone();
        if let Some(callback) = callback {
            for item in items {
                callback(item.session_id, item.runtime_id, item.detail);
            }
        }
    }

    fn cancel_grace_timers(cancels: Vec<Sender<()>>) {
        for cancel in cancels {
            let _ = cancel.send(());
        }
    }

    pub(crate) fn event_sink(self: &Arc<Self>, session_id: Uuid, runtime_id: Uuid) -> EventSink {
        EventSink {
            session_id,
            runtime_id,
            hub: self.clone(),
        }
    }

    pub(crate) fn begin_runtime(&self, session_id: Uuid, runtime_id: Uuid) {
        let cancels = {
            let mut state = self.state.lock();
            state.active_runtimes.insert(session_id, runtime_id);
            state
                .next_sequences
                .retain(|(candidate, _), _| *candidate != session_id);
            state
                .journal
                .retain(|(candidate, _), _| *candidate != session_id);
            state
                .cancel_generations
                .retain(|(candidate, _), _| *candidate != session_id);
            Self::drain_session_owner_requests(&mut state, session_id, None)
        };
        Self::cancel_grace_timers(cancels);
    }

    pub(crate) fn end_runtime(&self, session_id: Uuid, runtime_id: Option<Uuid>) {
        let cancels = {
            let mut state = self.state.lock();
            let matches_active = runtime_id.is_none_or(|runtime_id| {
                state.active_runtimes.get(&session_id) == Some(&runtime_id)
            });
            if !matches_active {
                return;
            }
            state.active_runtimes.remove(&session_id);
            state
                .next_sequences
                .retain(|(candidate, _), _| *candidate != session_id);
            state
                .journal
                .retain(|(candidate, _), _| *candidate != session_id);
            state
                .cancel_generations
                .retain(|(candidate, _), _| *candidate != session_id);
            Self::drain_session_owner_requests(&mut state, session_id, runtime_id)
        };
        Self::cancel_grace_timers(cancels);
    }

    pub(crate) fn clear_runtime_owner_requests(&self, session_id: Uuid, runtime_id: Uuid) {
        let cancels = {
            let mut state = self.state.lock();
            let gen_entry = state
                .cancel_generations
                .entry((session_id, runtime_id))
                .or_default();
            *gen_entry = gen_entry.saturating_add(1);
            Self::drain_session_owner_requests(&mut state, session_id, Some(runtime_id))
        };
        Self::cancel_grace_timers(cancels);
    }

    pub(crate) fn resolve_owner_request(
        &self,
        session_id: Uuid,
        runtime_id: Uuid,
        request_id: &str,
    ) {
        let cancel = {
            let mut state = self.state.lock();
            state
                .pending_owner_requests
                .remove(&(session_id, runtime_id, request_id.to_owned()))
                .and_then(|mut entry| entry.grace_cancel.take())
        };
        if let Some(cancel) = cancel {
            let _ = cancel.send(());
        }
    }

    fn drain_session_owner_requests(
        state: &mut HubState,
        session_id: Uuid,
        runtime_id: Option<Uuid>,
    ) -> Vec<Sender<()>> {
        let matching_keys = state
            .pending_owner_requests
            .keys()
            .filter(|(s, r, _)| *s == session_id && runtime_id.is_none_or(|target| *r == target))
            .cloned()
            .collect::<Vec<_>>();
        let mut cancels = Vec::new();
        for key in matching_keys {
            if let Some(mut entry) = state.pending_owner_requests.remove(&key)
                && let Some(cancel) = entry.grace_cancel.take()
            {
                cancels.push(cancel);
            }
        }
        cancels
    }

    fn route_to_owner(&self, session_id: Uuid, runtime_id: Uuid, event: WireDriverEvent) {
        let (request_id, owner_request, pending_kind, required_host_tool) = match event
            .kind
            .as_str()
        {
            "hostToolRequested" => match serde_json::from_value::<HostToolRequest>(event.payload) {
                Ok(req) => {
                    let request_id = req.request_id.clone();
                    let tool = req.tool;
                    (
                        request_id,
                        OwnerRequest::HostTool(req),
                        PendingOwnerKind::HostTool,
                        Some(tool),
                    )
                }
                Err(error) => {
                    eprintln!("raku-daemon ignored malformed hostToolRequested payload: {error}");
                    return;
                }
            },
            "subagentRequested" => match serde_json::from_value::<SubagentRequest>(event.payload) {
                Ok(req) => {
                    let request_id = req.request_id.clone();
                    (
                        request_id,
                        OwnerRequest::Subagent(req.clone()),
                        PendingOwnerKind::Subagent { request: req },
                        None,
                    )
                }
                Err(error) => {
                    eprintln!("raku-daemon ignored malformed subagentRequested payload: {error}");
                    return;
                }
            },
            _ => return,
        };

        let fail_fast = {
            let mut state = self.state.lock();
            if state.active_runtimes.get(&session_id) != Some(&runtime_id) {
                return;
            }
            let capable_owner = state.owner.as_ref().and_then(|(owner_id, caps)| {
                let capable = caps.owner
                    && match required_host_tool {
                        Some(tool) => caps.host_tools.contains(&tool),
                        None => caps.subagents,
                    };
                capable.then_some(*owner_id)
            });
            let cancel_generation = state
                .cancel_generations
                .get(&(session_id, runtime_id))
                .copied()
                .unwrap_or(0);
            let delivered = if let Some(owner_id) = capable_owner
                && let Some(subscriber) = state.subscribers.get(&owner_id)
            {
                subscriber
                    .messages
                    .try_send(ServerMessage::OwnerRequest {
                        session_id,
                        runtime_id,
                        request: owner_request,
                        cancel_generation,
                    })
                    .is_ok()
            } else {
                false
            };
            if delivered && let Some(owner_id) = capable_owner {
                state.pending_owner_requests.insert(
                    (session_id, runtime_id, request_id),
                    PendingOwnerRequest {
                        kind: pending_kind,
                        owner_subscriber_id: Some(owner_id),
                        grace_cancel: None,
                    },
                );
                return;
            }
            let detail = match required_host_tool {
                Some(tool) => OwnerFailFast::HostTool {
                    request_id,
                    code: "surface_unavailable",
                    message: format!(
                        "No capable desktop surface owner is connected to handle `{}`.",
                        tool.tool_name()
                    ),
                },
                None => OwnerFailFast::Subagent {
                    request_id,
                    message: "No desktop surface owner is connected to host subagent calls.".into(),
                },
            };
            vec![FailFastItem {
                session_id,
                runtime_id,
                detail,
            }]
        };
        self.invoke_fail_fast(fail_fast);
    }

    fn claim_owner_answer(
        &self,
        session_id: Uuid,
        runtime_id: Uuid,
        request_id: &str,
        expected_kind: OwnerRequestKind,
        source_subscriber_id: u64,
    ) -> anyhow::Result<()> {
        let cancel = {
            let mut state = self.state.lock();
            if state.active_runtimes.get(&session_id) != Some(&runtime_id) {
                bail!("runtime {runtime_id} is no longer active");
            }
            if state.owner.as_ref().map(|(owner_id, _)| *owner_id) != Some(source_subscriber_id) {
                bail!("only the active surface owner may answer owner requests");
            }
            let key = (session_id, runtime_id, request_id.to_owned());
            let Some(existing) = state.pending_owner_requests.get(&key) else {
                bail!("owner request {request_id} is not pending");
            };
            if existing.kind.kind() != expected_kind {
                bail!("owner request {request_id} has a different kind");
            }
            if existing.owner_subscriber_id != Some(source_subscriber_id) {
                bail!("owner request {request_id} belongs to another owner connection");
            }
            state
                .pending_owner_requests
                .remove(&key)
                .and_then(|entry| entry.grace_cancel)
        };
        if let Some(cancel) = cancel {
            let _ = cancel.send(());
        }
        Ok(())
    }

    fn emit(&self, session_id: Uuid, runtime_id: Uuid, event: WireDriverEvent, replayable: bool) {
        let mut state = self.state.lock();
        if state.active_runtimes.get(&session_id) != Some(&runtime_id) {
            return;
        }
        let sequence = state
            .next_sequences
            .entry((session_id, runtime_id))
            .or_default();
        *sequence = sequence.saturating_add(1);
        let event = SequencedEvent {
            session_id,
            runtime_id,
            epoch: self.epoch,
            sequence: *sequence,
            event,
        };
        if replayable {
            let journal = state.journal.entry((session_id, runtime_id)).or_default();
            journal.push_back(event.clone());
            while journal.len() > MAX_REPLAY_EVENTS_PER_SESSION {
                journal.pop_front();
            }
        }
        Self::broadcast(&mut state, &ServerMessage::Event(event), None);
    }

    #[cfg(test)]
    fn subscribe(&self, resume_from: &[ReplayCursor], subscriber: Subscriber) -> u64 {
        self.subscribe_with_owner(resume_from, &OwnerCapabilities::default(), subscriber)
    }

    fn subscribe_with_owner(
        &self,
        resume_from: &[ReplayCursor],
        owner: &OwnerCapabilities,
        subscriber: Subscriber,
    ) -> u64 {
        let mut cancels = Vec::new();
        let mut fail_fast = Vec::new();
        let id = {
            let mut state = self.state.lock();
            let id = state.next_subscriber_id;
            state.next_subscriber_id = state.next_subscriber_id.saturating_add(1);
            // Register before replay so no live event between replay and
            // `serve_connection` is missed. Replay runs under the hub lock and is
            // capped to leave headroom for live broadcasts; oversized journals keep
            // each runtime's newest events, and clients reconcile gaps from state.
            let messages = subscriber.messages.clone();
            state.subscribers.insert(id, subscriber);

            if owner.owner {
                state.owner = Some((id, owner.clone()));
                let keys = state
                    .pending_owner_requests
                    .keys()
                    .cloned()
                    .collect::<Vec<_>>();
                for key in keys {
                    let Some(mut entry) = state.pending_owner_requests.remove(&key) else {
                        continue;
                    };
                    if let Some(cancel) = entry.grace_cancel.take() {
                        cancels.push(cancel);
                    }
                    let (session_id, runtime_id, request_id) = key.clone();
                    match entry.kind {
                        PendingOwnerKind::HostTool => {
                            fail_fast.push(FailFastItem {
                                session_id,
                                runtime_id,
                                detail: OwnerFailFast::HostTool {
                                    request_id,
                                    code: "surface_disconnected",
                                    message: "The desktop surface owner connection was replaced before answering.".into(),
                                },
                            });
                        }
                        PendingOwnerKind::Subagent { request } => {
                            let active =
                                state.active_runtimes.get(&session_id) == Some(&runtime_id);
                            if !active {
                                continue;
                            }
                            let cancel_generation = state
                                .cancel_generations
                                .get(&(session_id, runtime_id))
                                .copied()
                                .unwrap_or(0);
                            if owner.subagents
                                && messages
                                    .try_send(ServerMessage::OwnerRequest {
                                        session_id,
                                        runtime_id,
                                        request: OwnerRequest::Subagent(request.clone()),
                                        cancel_generation,
                                    })
                                    .is_ok()
                            {
                                state.pending_owner_requests.insert(
                                    key,
                                    PendingOwnerRequest {
                                        kind: PendingOwnerKind::Subagent { request },
                                        owner_subscriber_id: Some(id),
                                        grace_cancel: None,
                                    },
                                );
                            } else {
                                fail_fast.push(FailFastItem {
                                    session_id,
                                    runtime_id,
                                    detail: OwnerFailFast::Subagent {
                                        request_id,
                                        message: "The replacement desktop owner cannot host subagent calls.".into(),
                                    },
                                });
                            }
                        }
                    }
                }
            }

            let mut pending_journals = Vec::new();
            let mut total_pending = 0usize;
            for (&(session_id, runtime_id), events) in &state.journal {
                let sequence = resume_from
                    .iter()
                    .find(|cursor| {
                        cursor.session_id == session_id
                            && cursor.runtime_id == runtime_id
                            && cursor.epoch == self.epoch
                    })
                    .map(|cursor| cursor.sequence)
                    .unwrap_or_default();
                let start_idx = events.partition_point(|event| event.sequence <= sequence);
                let pending = events.len().saturating_sub(start_idx);
                if pending > 0 {
                    pending_journals.push((events, start_idx, pending));
                    total_pending = total_pending.saturating_add(pending);
                }
            }
            if total_pending > MAX_REPLAY_MESSAGES_ON_SUBSCRIBE {
                pending_journals.sort_by_key(|(_, _, pending)| *pending);
                let mut remaining_budget = MAX_REPLAY_MESSAGES_ON_SUBSCRIBE;
                let len = pending_journals.len();
                for (idx, (_, start_idx, pending)) in pending_journals.iter_mut().enumerate() {
                    let remaining_journals = len - idx;
                    let share = remaining_budget / remaining_journals;
                    let take = (*pending).min(share);
                    remaining_budget -= take;
                    *start_idx += *pending - take;
                    *pending = take;
                }
            }
            'replay: for (events, start_idx, pending) in pending_journals {
                for event in events.range(start_idx..start_idx + pending) {
                    if messages
                        .try_send(ServerMessage::Event(event.clone()))
                        .is_err()
                    {
                        break 'replay;
                    }
                }
            }
            id
        };
        Self::cancel_grace_timers(cancels);
        self.invoke_fail_fast(fail_fast);
        id
    }

    fn unsubscribe(self: &Arc<Self>, subscriber_id: u64) {
        let mut fail_fast = Vec::new();
        let mut grace_timers = Vec::new();
        {
            let mut state = self.state.lock();
            state.subscribers.remove(&subscriber_id);
            if state
                .owner
                .as_ref()
                .is_some_and(|(owner_id, _)| *owner_id == subscriber_id)
            {
                state.owner = None;
                let matching_keys = state
                    .pending_owner_requests
                    .iter()
                    .filter(|(_, entry)| entry.owner_subscriber_id == Some(subscriber_id))
                    .map(|(key, _)| key.clone())
                    .collect::<Vec<_>>();
                for key in matching_keys {
                    let is_host_tool = state
                        .pending_owner_requests
                        .get(&key)
                        .is_some_and(|entry| matches!(entry.kind, PendingOwnerKind::HostTool));
                    if is_host_tool {
                        state.pending_owner_requests.remove(&key);
                        fail_fast.push(FailFastItem {
                            session_id: key.0,
                            runtime_id: key.1,
                            detail: OwnerFailFast::HostTool {
                                request_id: key.2,
                                code: "surface_disconnected",
                                message:
                                    "Desktop surface owner disconnected while handling the request."
                                        .into(),
                            },
                        });
                    } else if let Some(entry) = state.pending_owner_requests.get_mut(&key) {
                        entry.owner_subscriber_id = None;
                        let (cancel_tx, cancel_rx) = bounded(1);
                        entry.grace_cancel = Some(cancel_tx);
                        grace_timers.push((key, cancel_rx));
                    }
                }
            }
        }
        self.invoke_fail_fast(fail_fast);
        for (key, cancel_rx) in grace_timers {
            let weak_hub = Arc::downgrade(self);
            let grace = self.subagent_grace;
            let _ = std::thread::Builder::new()
                .name("raku-subagent-grace".into())
                .spawn(move || {
                    match cancel_rx.recv_timeout(grace) {
                        Ok(()) | Err(crossbeam_channel::RecvTimeoutError::Disconnected) => return,
                        Err(crossbeam_channel::RecvTimeoutError::Timeout) => {}
                    }
                    let Some(hub) = weak_hub.upgrade() else {
                        return;
                    };
                    let item = {
                        let mut state = hub.state.lock();
                        let still_orphaned = state
                            .pending_owner_requests
                            .get(&key)
                            .is_some_and(|entry| entry.owner_subscriber_id.is_none());
                        if !still_orphaned {
                            return;
                        }
                        state.pending_owner_requests.remove(&key);
                        FailFastItem {
                            session_id: key.0,
                            runtime_id: key.1,
                            detail: OwnerFailFast::Subagent {
                                request_id: key.2,
                                message: "Desktop surface owner did not reconnect in time.".into(),
                            },
                        }
                    };
                    hub.invoke_fail_fast(vec![item]);
                });
        }
    }

    /// Sends `message` to every subscriber except `skip`, dropping any whose
    /// bounded queue is full. Buffering a stalled client at the daemon's
    /// event rate is how resident memory grew without bound; a dropped
    /// subscriber's connection observes the kick, closes, and reconnects with
    /// replay cursors, so no event stream is lost permanently.
    fn broadcast(state: &mut HubState, message: &ServerMessage, skip: Option<u64>) {
        let mut overwhelmed = Vec::new();
        for (&subscriber_id, subscriber) in &state.subscribers {
            if Some(subscriber_id) == skip {
                continue;
            }
            if subscriber.messages.len() >= MAX_QUEUED_MESSAGES_PER_SUBSCRIBER
                || subscriber.messages.try_send(message.clone()).is_err()
            {
                overwhelmed.push((subscriber_id, subscriber.kicked.clone()));
            }
        }
        for (subscriber_id, kicked) in overwhelmed {
            state.subscribers.remove(&subscriber_id);
            let _ = kicked.send(());
        }
    }

    fn task_state_changed(&self, source_subscriber_id: u64) {
        let mut state = self.state.lock();
        Self::broadcast_task_state_changed(&mut state, source_subscriber_id);
    }

    fn replace_task_catalog(&self, projects: &[Project], sessions: &[AgentSession]) {
        let mut state = self.state.lock();
        state.catalog_projects = projects
            .iter()
            .map(|project| (project.id, ProjectCatalogEntry::from(project)))
            .collect();
        state.catalog_sessions = sessions
            .iter()
            .map(|session| (session.id, SessionCatalogEntry::from(session)))
            .collect();
    }

    fn task_state_saved(
        &self,
        source_subscriber_id: u64,
        projects: &[Project],
        sessions: &[AgentSession],
    ) {
        let mut state = self.state.lock();
        let mut changed = false;
        for project in projects {
            let next = ProjectCatalogEntry::from(project);
            changed |= state
                .catalog_projects
                .insert(project.id, next.clone())
                .is_none_or(|previous| previous != next);
        }
        for session in sessions {
            let next = SessionCatalogEntry::from(session);
            changed |= state
                .catalog_sessions
                .insert(session.id, next.clone())
                .is_none_or(|previous| previous != next);
        }
        if changed {
            Self::broadcast_task_state_changed(&mut state, source_subscriber_id);
        }
    }

    fn broadcast_task_state_changed(state: &mut HubState, source_subscriber_id: u64) {
        state.task_state_revision = state.task_state_revision.saturating_add(1);
        let message = ServerMessage::TaskStateChanged {
            revision: state.task_state_revision,
        };
        Self::broadcast(state, &message, Some(source_subscriber_id));
    }

    fn cached_response(&self, request_id: Uuid) -> Option<ResponseOutcome> {
        self.state
            .lock()
            .responses
            .iter()
            .rev()
            .find_map(|(cached_id, outcome, _)| (*cached_id == request_id).then(|| outcome.clone()))
    }

    fn cache_response(&self, request_id: Uuid, outcome: ResponseOutcome) {
        // File bytes are bulk data that clients read once; caching a copy per
        // request would duplicate every open file in daemon memory, and the
        // request is cheap to re-run if it is ever retried.
        if matches!(
            &outcome,
            ResponseOutcome::Ok {
                payload: ResponsePayload::BlobData { .. }
            }
        ) {
            return;
        }
        // Outcomes carry serde payloads whose in-memory size tracks their
        // serialized form closely enough for a cache budget.
        let bytes = serde_json::to_string(&outcome)
            .map(|serialized| serialized.len())
            .unwrap_or(0);
        let mut state = self.state.lock();
        state.cached_response_bytes = state.cached_response_bytes.saturating_add(bytes);
        state.responses.push_back((request_id, outcome, bytes));
        while state.responses.len() > MAX_CACHED_RESPONSES
            || state.cached_response_bytes > MAX_CACHED_RESPONSE_BYTES
        {
            if let Some((_, _, evicted_bytes)) = state.responses.pop_front() {
                state.cached_response_bytes =
                    state.cached_response_bytes.saturating_sub(evicted_bytes);
            }
        }
    }
}

impl RequestDispatcher {
    fn new(backend: Arc<dyn Backend>, hub: Arc<Hub>) -> Self {
        Self {
            backend,
            hub,
            task_save_mailbox: Mutex::new(None),
            runtime_mailboxes: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    fn dispatch(
        &self,
        request: Request,
        outgoing: Sender<ServerMessage>,
        source_subscriber_id: u64,
    ) {
        if matches!(&request.command, Command::SaveTaskState { .. }) {
            self.dispatch_task_save(request, outgoing, source_subscriber_id);
        } else if command_targets_runtime(&request.command) {
            self.dispatch_runtime(request, outgoing, source_subscriber_id);
        } else {
            self.dispatch_independent(request, outgoing, source_subscriber_id);
        }
    }

    fn dispatch_task_save(
        &self,
        request: Request,
        outgoing: Sender<ServerMessage>,
        source_subscriber_id: u64,
    ) {
        let mut mailbox = self.task_save_mailbox.lock();
        let mut dispatched = DispatchedRequest {
            request,
            outgoing,
            source_subscriber_id,
        };
        if let Some(sender) = mailbox.as_ref() {
            match sender.send(dispatched) {
                Ok(()) => return,
                Err(error) => dispatched = error.0,
            }
        }
        let request_id = dispatched.request.request_id;
        let outgoing = dispatched.outgoing.clone();
        let (sender, requests) = unbounded::<DispatchedRequest>();
        sender
            .send(dispatched)
            .expect("a new task-save mailbox has its receiver");
        let backend = self.backend.clone();
        let hub = self.hub.clone();
        match std::thread::Builder::new()
            .name("raku-task-state-writer".into())
            .spawn(move || {
                for dispatched in requests {
                    handle_request(
                        dispatched.request,
                        dispatched.outgoing,
                        dispatched.source_subscriber_id,
                        backend.clone(),
                        hub.clone(),
                    );
                }
            }) {
            Ok(_) => *mailbox = Some(sender),
            Err(error) => send_dispatch_error(
                request_id,
                outgoing,
                &self.hub,
                format!("could not start task-state writer: {error}"),
            ),
        }
    }

    fn dispatch_independent(
        &self,
        request: Request,
        outgoing: Sender<ServerMessage>,
        source_subscriber_id: u64,
    ) {
        let backend = self.backend.clone();
        let hub = self.hub.clone();
        let failed_request_id = request.request_id;
        let failed_outgoing = outgoing.clone();
        if let Err(error) = std::thread::Builder::new()
            .name("raku-daemon-request".into())
            .spawn(move || {
                handle_request(request, outgoing, source_subscriber_id, backend, hub);
            })
        {
            send_dispatch_error(
                failed_request_id,
                failed_outgoing,
                &self.hub,
                format!("could not start daemon request worker: {error}"),
            );
        }
    }

    fn dispatch_runtime(
        &self,
        request: Request,
        outgoing: Sender<ServerMessage>,
        source_subscriber_id: u64,
    ) {
        let session_id = request.session_id;
        let failed_request_id = request.request_id;
        let failed_outgoing = outgoing.clone();
        let mut dispatched = DispatchedRequest {
            request,
            outgoing,
            source_subscriber_id,
        };
        loop {
            let mut mailboxes = self.runtime_mailboxes.lock();
            if let Some(mailbox) = mailboxes.get(&session_id) {
                match mailbox.sender.send(dispatched) {
                    Ok(()) => return,
                    Err(error) => {
                        dispatched = error.0;
                        mailboxes.remove(&session_id);
                        continue;
                    }
                }
            }

            let mailbox_id = Uuid::new_v4();
            let (sender, requests) = unbounded();
            sender
                .send(dispatched)
                .expect("a new runtime mailbox still has its receiver");
            mailboxes.insert(
                session_id,
                RuntimeMailbox {
                    id: mailbox_id,
                    sender,
                },
            );

            let backend = self.backend.clone();
            let hub = self.hub.clone();
            let mailbox_registry = Arc::downgrade(&self.runtime_mailboxes);
            let worker = std::thread::Builder::new()
                .name(format!("raku-daemon-runtime-{session_id}"))
                .spawn(move || {
                    run_runtime_mailbox(
                        session_id,
                        mailbox_id,
                        requests,
                        mailbox_registry,
                        backend,
                        hub,
                    );
                });
            if let Err(error) = worker {
                if mailboxes
                    .get(&session_id)
                    .is_some_and(|mailbox| mailbox.id == mailbox_id)
                {
                    mailboxes.remove(&session_id);
                }
                drop(mailboxes);
                send_dispatch_error(
                    failed_request_id,
                    failed_outgoing,
                    &self.hub,
                    format!("could not start runtime worker: {error}"),
                );
            }
            return;
        }
    }
}

pub fn serve(
    listener: TcpListener,
    token: String,
    backend: Arc<dyn Backend>,
    shutdown: Arc<AtomicBool>,
    options: ServerOptions,
) -> anyhow::Result<()> {
    listener
        .set_nonblocking(true)
        .context("could not configure Raku daemon listener")?;
    let hub = backend.hub().unwrap_or_else(|| Arc::new(Hub::default()));
    let dispatcher = Arc::new(RequestDispatcher::new(backend.clone(), hub.clone()));
    let options = Arc::new(options);
    let active_connections = Arc::new(AtomicUsize::new(0));
    // The accept loop used to sleep 25 ms between nonblocking accepts. Block
    // in the OS poller instead: a connection or an in-band shutdown wakes it.
    let accept_poller =
        Arc::new(Poller::new().context("could not create Raku daemon listener poller")?);
    // SAFETY: deregistered below before `listener` is dropped.
    unsafe { accept_poller.add(&listener, Event::readable(0)) }
        .context("could not watch Raku daemon listener")?;
    let result = accept_connections(
        &listener,
        &accept_poller,
        &token,
        &dispatcher,
        &hub,
        &shutdown,
        &options,
        &active_connections,
    );
    let _ = accept_poller.delete(&listener);
    result?;
    backend.shutdown();
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn accept_connections(
    listener: &TcpListener,
    accept_poller: &Arc<Poller>,
    token: &str,
    dispatcher: &Arc<RequestDispatcher>,
    hub: &Arc<Hub>,
    shutdown: &Arc<AtomicBool>,
    options: &Arc<ServerOptions>,
    active_connections: &Arc<AtomicUsize>,
) -> anyhow::Result<()> {
    let mut events = Events::new();
    while !shutdown.load(Ordering::Acquire) {
        match listener.accept() {
            Ok((stream, _)) => {
                if active_connections
                    .try_update(Ordering::AcqRel, Ordering::Acquire, |active| {
                        (active < MAX_CONNECTIONS).then_some(active + 1)
                    })
                    .is_err()
                {
                    continue;
                }
                let connection_permit = ConnectionPermit(active_connections.clone());
                let token = token.to_owned();
                let dispatcher = dispatcher.clone();
                let hub = hub.clone();
                let shutdown = ShutdownSignal {
                    flag: shutdown.clone(),
                    accept_poller: accept_poller.clone(),
                };
                let options = options.clone();
                std::thread::Builder::new()
                    .name("raku-daemon-connection".into())
                    .spawn(move || {
                        let _connection_permit = connection_permit;
                        if let Err(error) =
                            handle_connection(stream, &token, dispatcher, hub, shutdown, &options)
                        {
                            eprintln!("raku-daemon connection ended: {error:#}");
                        }
                    })
                    .context("could not start Raku daemon connection thread")?;
            }
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                accept_poller
                    .modify(listener, Event::readable(0))
                    .context("could not watch Raku daemon listener")?;
                events.clear();
                match accept_poller.wait(&mut events, Some(SHUTDOWN_CHECK_INTERVAL)) {
                    Ok(_) => {}
                    Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                    Err(error) => return Err(error).context("Raku daemon listener poll failed"),
                }
            }
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(error) => return Err(error).context("Raku daemon listener failed"),
        }
    }
    Ok(())
}

/// The daemon-wide shutdown flag plus the accept loop's poller, so a
/// connection that receives `Shutdown` can end the accept wait immediately.
struct ShutdownSignal {
    flag: Arc<AtomicBool>,
    accept_poller: Arc<Poller>,
}

impl ShutdownSignal {
    fn requested(&self) -> bool {
        self.flag.load(Ordering::Acquire)
    }

    fn request(&self) {
        self.flag.store(true, Ordering::Release);
        let _ = self.accept_poller.notify();
    }
}

/// Reports on a channel when a socket becomes readable.
///
/// Connection loops used to read with a 25 ms timeout so they could also
/// drain their outgoing queue between reads. That added up to 25 ms to every
/// response and event in each direction and woke every connection 40 times a
/// second while idle. A helper thread now blocks in the OS poller and signals
/// readiness, so a connection can block on its socket and its queues at once
/// with `select!`. Interest is one-shot: drain the socket to `WouldBlock`,
/// then [`Self::rearm`].
struct ReadableSignal {
    poller: Arc<Poller>,
    /// A duplicate handle of the watched socket, owned so the registration
    /// can be removed before the descriptor closes.
    stream: TcpStream,
    ready: Receiver<()>,
    stopped: Arc<AtomicBool>,
}

impl ReadableSignal {
    fn new(stream: &TcpStream) -> io::Result<Self> {
        let stream = stream.try_clone()?;
        let poller = Arc::new(Poller::new()?);
        // SAFETY: `Drop` deregisters `stream` before it is closed.
        unsafe { poller.add(&stream, Event::readable(0))? };
        let (ready_tx, ready) = bounded(1);
        let stopped = Arc::new(AtomicBool::new(false));
        let thread_poller = poller.clone();
        let thread_stopped = stopped.clone();
        let spawned = std::thread::Builder::new()
            .name("raku-daemon-socket-ready".into())
            .spawn(move || {
                let mut events = Events::new();
                loop {
                    events.clear();
                    let woke = thread_poller.wait(&mut events, None);
                    if thread_stopped.load(Ordering::Acquire) {
                        return;
                    }
                    match woke {
                        Ok(_) => {}
                        Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                        Err(_) => return,
                    }
                    if !events.is_empty()
                        && let Err(TrySendError::Disconnected(())) = ready_tx.try_send(())
                    {
                        return;
                    }
                }
            });
        if let Err(error) = spawned {
            let _ = poller.delete(&stream);
            return Err(error);
        }
        Ok(Self {
            poller,
            stream,
            ready,
            stopped,
        })
    }

    fn rearm(&self) -> io::Result<()> {
        self.poller.modify(&self.stream, Event::readable(0))
    }
}

impl Drop for ReadableSignal {
    fn drop(&mut self) {
        self.stopped.store(true, Ordering::Release);
        let _ = self.poller.notify();
        let _ = self.poller.delete(&self.stream);
    }
}

/// One read that returns `WouldBlock` instead of waiting. The socket stays
/// blocking otherwise, so writes keep their stall timeout.
fn read_nonblocking<S: io::Read + io::Write>(
    socket: &mut WebSocket<S>,
    set_nonblocking: impl Fn(&mut S, bool) -> io::Result<()>,
) -> tungstenite::Result<Message> {
    set_nonblocking(socket.get_mut(), true)?;
    let message = socket.read();
    set_nonblocking(socket.get_mut(), false)?;
    message
}

fn handle_connection(
    stream: TcpStream,
    expected_token: &str,
    dispatcher: Arc<RequestDispatcher>,
    hub: Arc<Hub>,
    shutdown: ShutdownSignal,
    options: &ServerOptions,
) -> anyhow::Result<()> {
    // Accepted sockets can inherit the listener's nonblocking flag on some
    // platforms. The handshake is deliberately blocking; steady-state reads
    // wait on a `ReadableSignal` and then read without blocking.
    stream.set_nonblocking(false)?;
    stream.set_read_timeout(Some(Duration::from_secs(5)))?;
    // A client that stops reading must not let its handshake or outgoing queue
    // stall the daemon indefinitely; a write stalled past this timeout drops it.
    stream.set_write_timeout(Some(SOCKET_WRITE_STALL_TIMEOUT))?;
    let config = WebSocketConfig::default()
        .max_message_size(Some(MAX_HANDSHAKE_MESSAGE_BYTES))
        .max_frame_size(Some(MAX_HANDSHAKE_MESSAGE_BYTES));
    let mut socket = accept_hdr_with_config(
        stream,
        move |request: &HandshakeRequest, response: HandshakeResponse| {
            validate_handshake(request, response)
        },
        Some(config),
    )
    .context("WebSocket handshake failed")?;
    let hello = read_client_message(&mut socket)?;
    let (resume_from, owner) = match hello {
        ClientMessage::Hello {
            protocol_version,
            token,
            resume_from,
            owner,
        } if protocol_version == PROTOCOL_VERSION && token_matches(expected_token, &token) => {
            (resume_from, owner)
        }
        ClientMessage::Hello {
            protocol_version, ..
        } if protocol_version != PROTOCOL_VERSION => {
            write_json(
                &mut socket,
                &ServerMessage::Rejected {
                    message: format!(
                        "protocol {protocol_version} is unsupported; expected {PROTOCOL_VERSION}"
                    ),
                },
            )?;
            return Ok(());
        }
        ClientMessage::Hello { .. } => {
            write_json(
                &mut socket,
                &ServerMessage::Rejected {
                    message: "authentication failed".into(),
                },
            )?;
            return Ok(());
        }
        _ => bail!("first daemon message was not a hello"),
    };
    write_json(
        &mut socket,
        &ServerMessage::Hello {
            protocol_version: PROTOCOL_VERSION,
            daemon_version: env!("CARGO_PKG_VERSION").into(),
        },
    )?;
    socket.set_config(|config| {
        config.max_message_size = Some(MAX_WIRE_MESSAGE_BYTES);
        config.max_frame_size = Some(MAX_WIRE_MESSAGE_BYTES);
    });
    socket.get_mut().set_read_timeout(None)?;
    let readable = ReadableSignal::new(socket.get_ref())?;

    let (outgoing, outgoing_rx) = bounded(MAX_QUEUED_MESSAGES_PER_SUBSCRIBER);
    let (subscriber, kicked) = Subscriber::new(outgoing.clone());
    let subscriber_id = hub.subscribe_with_owner(&resume_from, &owner, subscriber);

    let result = serve_connection(
        &mut socket,
        &readable,
        &outgoing,
        &outgoing_rx,
        &kicked,
        &dispatcher,
        subscriber_id,
        &shutdown,
        options,
    );
    hub.unsubscribe(subscriber_id);
    result
}

#[allow(clippy::too_many_arguments)]
fn serve_connection(
    socket: &mut WebSocket<TcpStream>,
    readable: &ReadableSignal,
    outgoing: &Sender<ServerMessage>,
    outgoing_rx: &Receiver<ServerMessage>,
    kicked: &Receiver<()>,
    dispatcher: &RequestDispatcher,
    subscriber_id: u64,
    shutdown: &ShutdownSignal,
    options: &ServerOptions,
) -> anyhow::Result<()> {
    // The handshake reads may have buffered frames past the hello, which no
    // readiness event will report; drain once before the first wait.
    let mut drain = true;
    while !shutdown.requested() {
        if drain {
            drain = false;
            loop {
                match read_nonblocking(socket, |stream, value| stream.set_nonblocking(value)) {
                    Ok(Message::Text(text)) => match serde_json::from_str(text.as_ref()) {
                        Ok(ClientMessage::Request(request)) => {
                            dispatcher.dispatch(request, outgoing.clone(), subscriber_id);
                        }
                        Ok(ClientMessage::Shutdown) => {
                            if options.allow_shutdown {
                                write_json(socket, &ServerMessage::ShuttingDown)?;
                                shutdown.request();
                                return Ok(());
                            }
                            write_json(
                                socket,
                                &ServerMessage::Rejected {
                                    message: "daemon shutdown is managed by its service owner"
                                        .into(),
                                },
                            )?;
                        }
                        Ok(ClientMessage::Hello { .. }) => {}
                        Err(error) => {
                            eprintln!("raku-daemon ignored invalid message: {error}");
                        }
                    },
                    Ok(Message::Close(_)) => return Ok(()),
                    Ok(Message::Ping(_)) => {
                        let _ = socket.flush();
                    }
                    Ok(_) => {}
                    // Drained. Level-triggered interest reports anything an
                    // interrupted read left behind as soon as it is rearmed.
                    Err(tungstenite::Error::Io(error)) if retryable_io(&error) => break,
                    Err(
                        tungstenite::Error::ConnectionClosed | tungstenite::Error::AlreadyClosed,
                    ) => {
                        return Ok(());
                    }
                    Err(error) => return Err(error).context("Raku daemon WebSocket failed"),
                }
            }
            readable.rearm()?;
        }
        select! {
            recv(kicked) -> _ => return Ok(()),
            recv(outgoing_rx) -> message => {
                let Ok(message) = message else {
                    return Ok(());
                };
                if write_json(socket, &message).is_err() {
                    return Ok(());
                }
                while let Ok(message) = outgoing_rx.try_recv() {
                    if write_json(socket, &message).is_err() {
                        return Ok(());
                    }
                }
            }
            recv(readable.ready) -> ready => {
                if ready.is_err() {
                    return Ok(());
                }
                drain = true;
            }
            default(SHUTDOWN_CHECK_INTERVAL) => {}
        }
    }
    Ok(())
}

fn is_allowed_origin(value: &str) -> bool {
    let Ok(parsed) = url::Url::parse(value) else {
        return false;
    };
    if !matches!(parsed.scheme(), "http" | "https") {
        return false;
    }
    match parsed.host() {
        Some(url::Host::Domain(host)) => host.eq_ignore_ascii_case("localhost"),
        Some(url::Host::Ipv4(ip)) => ip.is_loopback(),
        Some(url::Host::Ipv6(ip)) => ip.is_loopback(),
        None => false,
    }
}

fn validate_handshake(
    request: &HandshakeRequest,
    response: HandshakeResponse,
) -> Result<HandshakeResponse, ErrorResponse> {
    if request.uri().path() != "/v1" {
        return Err(handshake_error(
            StatusCode::NOT_FOUND,
            "unknown daemon endpoint",
        ));
    }
    if let Some(origin) = request.headers().get("origin") {
        let allowed = origin.to_str().is_ok_and(is_allowed_origin);
        if !allowed {
            return Err(handshake_error(StatusCode::FORBIDDEN, "disallowed origin"));
        }
    }
    Ok(response)
}

fn handshake_error(status: StatusCode, message: &str) -> ErrorResponse {
    tungstenite::http::Response::builder()
        .status(status)
        .body(Some(message.to_owned()))
        .expect("static WebSocket rejection is valid")
}

fn token_matches(expected: &str, candidate: &str) -> bool {
    expected.as_bytes().ct_eq(candidate.as_bytes()).into()
}

fn command_targets_runtime(command: &Command) -> bool {
    matches!(
        command,
        Command::AttachSession
            | Command::Start { .. }
            | Command::Prompt { .. }
            | Command::Steer { .. }
            | Command::Cancel
            | Command::Compact { .. }
            | Command::Goal { .. }
            | Command::FetchContextBreakdown { .. }
            | Command::RequestPromptSuggestion { .. }
            | Command::CancelPromptSuggestion { .. }
            | Command::RefreshBackgroundWork
            | Command::StopBackgroundWork { .. }
            | Command::Respond { .. }
            | Command::RespondUserInput { .. }
            | Command::RespondSubagent { .. }
            | Command::RespondHostTool { .. }
            | Command::RespondPlan { .. }
            | Command::ApplyOptions { .. }
            | Command::Rollback { .. }
            | Command::Fork { .. }
            | Command::ForkSessionFromResponse { .. }
            | Command::RewindSessionToMessage { .. }
            | Command::CloseSession
            | Command::RemoveSession
    )
}

fn run_runtime_mailbox(
    session_id: Uuid,
    mailbox_id: Uuid,
    requests: Receiver<DispatchedRequest>,
    mailbox_registry: Weak<Mutex<HashMap<Uuid, RuntimeMailbox>>>,
    backend: Arc<dyn Backend>,
    hub: Arc<Hub>,
) {
    let mut active_runtime_id = None;
    let mut pending = None;
    loop {
        let dispatched = match pending.take() {
            Some(request) => request,
            None => match requests.recv() {
                Ok(request) => request,
                Err(_) => return,
            },
        };
        let runtime_id = dispatched.request.runtime_id;
        let starts_runtime = matches!(&dispatched.request.command, Command::Start { .. });
        let closes_runtime = matches!(
            &dispatched.request.command,
            Command::CloseSession | Command::RemoveSession
        );
        let rewinds_runtime = matches!(
            &dispatched.request.command,
            Command::RewindSessionToMessage { .. }
        );
        let removes_session = matches!(&dispatched.request.command, Command::RemoveSession);
        let handled = handle_request(
            dispatched.request,
            dispatched.outgoing,
            dispatched.source_subscriber_id,
            backend.clone(),
            hub.clone(),
        );

        if handled.executed {
            if starts_runtime {
                active_runtime_id =
                    matches!(&handled.outcome, ResponseOutcome::Ok { .. }).then_some(runtime_id);
            } else if let ResponseOutcome::Ok {
                payload:
                    ResponsePayload::SessionRuntime {
                        runtime_id: Some(attached_runtime_id),
                        ..
                    },
            } = &handled.outcome
            {
                // A replacement mailbox can rediscover a provider runtime
                // that survived its previous actor worker.
                active_runtime_id = Some(*attached_runtime_id);
            } else if closes_runtime {
                if (removes_session || active_runtime_id == Some(runtime_id))
                    && matches!(&handled.outcome, ResponseOutcome::Ok { .. })
                {
                    hub.end_runtime(session_id, (!removes_session).then_some(runtime_id));
                    active_runtime_id = None;
                }
            } else if rewinds_runtime && matches!(&handled.outcome, ResponseOutcome::Ok { .. }) {
                active_runtime_id = None;
            } else if active_runtime_id.is_none()
                && !runtime_id.is_nil()
                && !matches!(
                    &handled.outcome,
                    ResponseOutcome::Ok {
                        payload: ResponsePayload::SessionRuntime { .. }
                    }
                )
                && matches!(&handled.outcome, ResponseOutcome::Ok { .. })
            {
                // Recover the supervisor state if a previous mailbox worker
                // exited unexpectedly while the backend runtime stayed alive.
                active_runtime_id = Some(runtime_id);
            }
        }

        if active_runtime_id.is_none() {
            pending =
                take_queued_request_or_retire(session_id, mailbox_id, &requests, &mailbox_registry);
            if pending.is_none() {
                return;
            }
        }
    }
}

fn take_queued_request_or_retire(
    session_id: Uuid,
    mailbox_id: Uuid,
    requests: &Receiver<DispatchedRequest>,
    mailbox_registry: &Weak<Mutex<HashMap<Uuid, RuntimeMailbox>>>,
) -> Option<DispatchedRequest> {
    let Some(mailbox_registry) = mailbox_registry.upgrade() else {
        return requests.try_recv().ok();
    };
    // Dispatchers send while holding this same lock. Therefore an empty
    // receiver followed by removal is atomic with respect to a new command:
    // it either joins this actor before retirement or creates its successor.
    let mut mailboxes = mailbox_registry.lock();
    match requests.try_recv() {
        Ok(request) => Some(request),
        Err(crossbeam_channel::TryRecvError::Empty) => {
            if mailboxes
                .get(&session_id)
                .is_some_and(|mailbox| mailbox.id == mailbox_id)
            {
                mailboxes.remove(&session_id);
            }
            None
        }
        Err(crossbeam_channel::TryRecvError::Disconnected) => None,
    }
}

struct HandledRequest {
    outcome: ResponseOutcome,
    executed: bool,
}

enum TaskCatalogAction {
    None,
    Load,
    Save { projects: Vec<Project> },
    Changed,
}

fn handle_request(
    request: Request,
    outgoing: Sender<ServerMessage>,
    source_subscriber_id: u64,
    backend: Arc<dyn Backend>,
    hub: Arc<Hub>,
) -> HandledRequest {
    let request_id = request.request_id;
    let notification = request_id.is_nil();
    let session_id = request.session_id;
    let runtime_id = request.runtime_id;
    let task_catalog_action = task_catalog_action(&request.command);
    let starts_runtime = matches!(&request.command, Command::Start { .. });
    let cancels_runtime = matches!(&request.command, Command::Cancel);
    let owner_answer_claim = match &request.command {
        Command::RespondHostTool { request_id, .. } => {
            Some((request_id.clone(), OwnerRequestKind::HostTool))
        }
        Command::RespondSubagent { request_id, .. } => {
            Some((request_id.clone(), OwnerRequestKind::Subagent))
        }
        _ => None,
    };
    let (outcome, executed) = if !notification && let Some(cached) = hub.cached_response(request_id)
    {
        (cached, false)
    } else if let Some((owner_req_id, expected_kind)) = owner_answer_claim
        && let Err(error) = hub.claim_owner_answer(
            session_id,
            runtime_id,
            &owner_req_id,
            expected_kind,
            source_subscriber_id,
        )
    {
        let outcome = ResponseOutcome::Error {
            error: RpcError::from(error),
        };
        if !notification {
            hub.cache_response(request_id, outcome.clone());
        }
        (outcome, false)
    } else {
        if starts_runtime {
            hub.begin_runtime(session_id, runtime_id);
        }
        let outcome = match backend.handle(request, hub.event_sink(session_id, runtime_id)) {
            Ok(payload) => ResponseOutcome::Ok { payload },
            Err(error) => ResponseOutcome::Error {
                error: RpcError::from(error),
            },
        };
        if !notification {
            hub.cache_response(request_id, client_outcome(&outcome));
        }
        (outcome, true)
    };
    if executed && cancels_runtime && matches!(&outcome, ResponseOutcome::Ok { .. }) {
        hub.clear_runtime_owner_requests(session_id, runtime_id);
    }
    if executed && starts_runtime && matches!(&outcome, ResponseOutcome::Error { .. }) {
        hub.end_runtime(session_id, Some(runtime_id));
    }
    if executed {
        match (&task_catalog_action, &outcome) {
            (
                TaskCatalogAction::Load,
                ResponseOutcome::Ok {
                    payload:
                        ResponsePayload::TaskState {
                            projects, sessions, ..
                        },
                },
            ) => hub.replace_task_catalog(projects, sessions),
            (
                TaskCatalogAction::Save { projects },
                ResponseOutcome::Ok {
                    payload: ResponsePayload::TaskStateSaved { sessions, .. },
                },
            ) => hub.task_state_saved(source_subscriber_id, projects, sessions),
            (TaskCatalogAction::Changed, ResponseOutcome::Ok { .. }) => {
                hub.task_state_changed(source_subscriber_id);
            }
            _ => {}
        }
    }
    if !notification {
        let _ = outgoing.send(ServerMessage::Response {
            request_id,
            outcome: client_outcome(&outcome),
        });
    }
    HandledRequest { outcome, executed }
}

/// What a client receives for `outcome`.
///
/// Streaming saves are awaited once a second; sending multi-megabyte transcripts
/// back each time would churn the response cache, so clean saves return `Ack`
/// while rejected deltas or stale full saves return `TaskStateDeltaRejected`.
fn client_outcome(outcome: &ResponseOutcome) -> ResponseOutcome {
    match outcome {
        ResponseOutcome::Ok {
            payload:
                ResponsePayload::TaskStateSaved {
                    rejected_session_ids,
                    stale_session_ids,
                    ..
                },
        } if !rejected_session_ids.is_empty() || !stale_session_ids.is_empty() => {
            ResponseOutcome::Ok {
                payload: ResponsePayload::TaskStateDeltaRejected {
                    session_ids: rejected_session_ids.clone(),
                    stale_session_ids: stale_session_ids.clone(),
                },
            }
        }
        ResponseOutcome::Ok {
            payload: ResponsePayload::TaskStateSaved { .. },
        } => ResponseOutcome::Ok {
            payload: ResponsePayload::Ack,
        },
        outcome => outcome.clone(),
    }
}

fn task_catalog_action(command: &Command) -> TaskCatalogAction {
    match command {
        Command::LoadTaskState => TaskCatalogAction::Load,
        Command::SaveTaskState { projects, .. } => TaskCatalogAction::Save {
            projects: projects.clone(),
        },
        Command::RemoveSession
        | Command::ForkSessionFromResponse { .. }
        | Command::RewindSessionToMessage { .. } => TaskCatalogAction::Changed,
        _ => TaskCatalogAction::None,
    }
}

fn send_dispatch_error(
    request_id: Uuid,
    outgoing: Sender<ServerMessage>,
    hub: &Arc<Hub>,
    message: String,
) {
    if request_id.is_nil() {
        return;
    }
    let outcome = hub
        .cached_response(request_id)
        .unwrap_or_else(|| ResponseOutcome::Error {
            error: RpcError { message },
        });
    hub.cache_response(request_id, outcome.clone());
    let _ = outgoing.send(ServerMessage::Response {
        request_id,
        outcome,
    });
}

fn retryable_io(error: &io::Error) -> bool {
    retryable_error(error)
}

fn retryable_error(error: &(dyn std::error::Error + 'static)) -> bool {
    if let Some(error) = error.downcast_ref::<io::Error>() {
        if matches!(
            error.kind(),
            io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut | io::ErrorKind::Interrupted
        ) {
            return true;
        }
        if error.raw_os_error() == Some(libc::EAGAIN)
            || error.raw_os_error() == Some(libc::EWOULDBLOCK)
        {
            return true;
        }
    }
    error.source().is_some_and(retryable_error)
}

fn read_client_message(socket: &mut WebSocket<TcpStream>) -> anyhow::Result<ClientMessage> {
    loop {
        match socket.read()? {
            Message::Text(text) => return Ok(serde_json::from_str(text.as_ref())?),
            Message::Ping(_) => socket.flush()?,
            Message::Close(_) => bail!("client closed during daemon handshake"),
            _ => {}
        }
    }
}

fn write_json<S: io::Read + io::Write, T: serde::Serialize>(
    socket: &mut WebSocket<S>,
    value: &T,
) -> anyhow::Result<()> {
    socket.send(Message::Text(serde_json::to_string(value)?.into()))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::daemon::RakuBackend;
    use crate::model::Project;
    use crate::model::{AgentSession, ProviderKind};
    use crate::persistence::StateStore;
    use crate::settings::DaemonSettingsStore;
    use crate::{DaemonSettings, WireDriverStartOptions};
    use crossbeam_channel::{RecvTimeoutError, bounded};
    use raku_client::DaemonClient;
    use serde_json::json;
    use std::path::PathBuf;

    #[derive(Default)]
    struct TestBackend {
        runtimes: Mutex<HashMap<Uuid, Uuid>>,
    }

    impl Backend for TestBackend {
        fn handle(&self, request: Request, events: EventSink) -> anyhow::Result<ResponsePayload> {
            let session_id = request.session_id;
            let runtime_id = request.runtime_id;
            match request.command {
                Command::Start { .. } => {
                    self.runtimes.lock().insert(session_id, runtime_id);
                    events.send(WireDriverEvent::new("connected", json!({})))?;
                    Ok(ResponsePayload::Started {
                        capabilities: raku_protocol::capabilities::RuntimeCapabilities {
                            steer: true,
                        },
                    })
                }
                Command::AttachSession => Ok(ResponsePayload::SessionRuntime {
                    runtime_id: self.runtimes.lock().get(&session_id).copied(),
                    capabilities: raku_protocol::capabilities::RuntimeCapabilities { steer: true },
                }),
                Command::GetSettings => Ok(ResponsePayload::Settings {
                    settings: DaemonSettings::default(),
                }),
                Command::Prompt { prompt, .. } => {
                    events.send(WireDriverEvent::new("textDelta", json!(prompt)))?;
                    Ok(ResponsePayload::Ack)
                }
                Command::CloseSession => {
                    self.runtimes.lock().remove(&session_id);
                    Ok(ResponsePayload::Ack)
                }
                _ => Ok(ResponsePayload::Ack),
            }
        }
    }

    #[derive(Default)]
    struct TaskStateBackend {
        sessions: Mutex<Vec<AgentSession>>,
    }

    impl Backend for TaskStateBackend {
        fn handle(&self, request: Request, _events: EventSink) -> anyhow::Result<ResponsePayload> {
            match request.command {
                Command::SaveTaskState { sessions, .. } => {
                    let mut stored = self.sessions.lock();
                    for session in sessions {
                        if let Some(existing) =
                            stored.iter_mut().find(|existing| existing.id == session.id)
                        {
                            *existing = session;
                        } else {
                            stored.push(session);
                        }
                    }
                    Ok(ResponsePayload::TaskStateSaved {
                        sessions: stored.clone(),
                        rejected_session_ids: Vec::new(),
                        stale_session_ids: Vec::new(),
                    })
                }
                Command::LoadTaskState => Ok(ResponsePayload::TaskState {
                    projects: Vec::new(),
                    sessions: self.sessions.lock().clone(),
                    default_cwd: PathBuf::from("/tmp"),
                    projectless_root: Some(PathBuf::from("/tmp/.raku/projects")),
                }),
                _ => Ok(ResponsePayload::Ack),
            }
        }
    }

    #[test]
    fn task_state_revisions_notify_other_clients_only() {
        let hub = Hub::default();
        let (source_tx, source_rx) = unbounded();
        let source_id = hub.subscribe(&[], Subscriber::new(source_tx).0);
        let (observer_tx, observer_rx) = unbounded();
        hub.subscribe(&[], Subscriber::new(observer_tx).0);

        hub.task_state_changed(source_id);

        assert!(source_rx.try_recv().is_err());
        assert!(matches!(
            observer_rx.recv_timeout(Duration::from_secs(1)),
            Ok(ServerMessage::TaskStateChanged { revision: 1 })
        ));
    }

    #[test]
    fn websocket_task_state_changes_reach_another_client() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let shutdown = Arc::new(AtomicBool::new(false));
        let server_shutdown = shutdown.clone();
        let server = std::thread::spawn(move || {
            serve(
                listener,
                "secret".into(),
                Arc::new(TaskStateBackend::default()),
                server_shutdown,
                ServerOptions {
                    allow_shutdown: true,
                    ..ServerOptions::default()
                },
            )
            .unwrap()
        });

        let source = DaemonClient::connect(&address.to_string(), "secret".into()).unwrap();
        let observer = DaemonClient::connect(&address.to_string(), "secret".into()).unwrap();
        let source_revisions = source.subscribe_task_state();
        let observer_revisions = observer.subscribe_task_state();
        // The handshake can finish before the server registers its subscriber.
        // Complete the observer's initial load before another client publishes.
        assert!(matches!(
            observer
                .request(Uuid::nil(), Uuid::nil(), Command::LoadTaskState)
                .unwrap(),
            ResponsePayload::TaskState { .. }
        ));
        let session = AgentSession::new(Uuid::new_v4(), ProviderKind::Codex);
        let session_id = session.id;

        assert!(matches!(
            source
                .request(
                    Uuid::nil(),
                    Uuid::nil(),
                    Command::SaveTaskState {
                        projects: Vec::new(),
                        live_session_ids: vec![session_id],
                        sessions: vec![session],
                        session_deltas: Vec::new(),
                        full_session_revisions: HashMap::new(),
                    },
                )
                .unwrap(),
            ResponsePayload::Ack
        ));
        assert_eq!(
            observer_revisions.recv_timeout(Duration::from_secs(1)),
            Ok(1)
        );
        assert!(source_revisions.try_recv().is_err());
        let ResponsePayload::TaskState { sessions, .. } = observer
            .request(Uuid::nil(), Uuid::nil(), Command::LoadTaskState)
            .unwrap()
        else {
            panic!("expected daemon task state");
        };
        assert_eq!(sessions.len(), 1);
        assert_eq!(sessions[0].id, session_id);

        // Streaming checkpoints update transcript detail and `updated_at`,
        // but do not change anything rendered in another client's task
        // catalog. They must not trigger a list reload for every stream save.
        let mut checkpoint = sessions[0].clone();
        checkpoint.updated_at = checkpoint.updated_at.saturating_add(1);
        source
            .request(
                Uuid::nil(),
                Uuid::nil(),
                Command::SaveTaskState {
                    projects: Vec::new(),
                    live_session_ids: vec![session_id],
                    sessions: vec![checkpoint],
                    session_deltas: Vec::new(),
                    full_session_revisions: HashMap::new(),
                },
            )
            .unwrap();
        assert!(
            observer_revisions
                .recv_timeout(Duration::from_millis(100))
                .is_err()
        );

        // Desktop persistence uses fire-and-forget notifications, while Web
        // uses requests. Both directions must wake the other application's
        // catalog without echoing back to the source connection.
        let second = AgentSession::new(Uuid::new_v4(), ProviderKind::Claude);
        let second_id = second.id;
        observer
            .notify(
                Uuid::nil(),
                Uuid::nil(),
                Command::SaveTaskState {
                    projects: Vec::new(),
                    live_session_ids: vec![session_id, second_id],
                    sessions: vec![second],
                    session_deltas: Vec::new(),
                    full_session_revisions: HashMap::new(),
                },
            )
            .unwrap();
        assert_eq!(source_revisions.recv_timeout(Duration::from_secs(1)), Ok(2));
        assert!(observer_revisions.try_recv().is_err());
        let ResponsePayload::TaskState { sessions, .. } = source
            .request(Uuid::nil(), Uuid::nil(), Command::LoadTaskState)
            .unwrap()
        else {
            panic!("expected daemon task state");
        };
        assert_eq!(sessions.len(), 2);
        assert!(sessions.iter().any(|session| session.id == second_id));

        source.shutdown();
        server.join().unwrap();
    }

    #[test]
    fn stale_projection_cannot_resurrect_a_removed_session() {
        let root = std::env::temp_dir().join(format!("raku-remove-race-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&root).unwrap();
        let backend = RakuBackend::new(
            DaemonSettingsStore::open(root.join("settings.json")).unwrap(),
            StateStore::daemon(root.join("app.db")),
        )
        .unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let shutdown = Arc::new(AtomicBool::new(false));
        let server_shutdown = shutdown.clone();
        let server = std::thread::spawn(move || {
            serve(
                listener,
                "secret".into(),
                Arc::new(backend),
                server_shutdown,
                ServerOptions {
                    allow_shutdown: true,
                    ..ServerOptions::default()
                },
            )
            .unwrap()
        });

        let stale_client = DaemonClient::connect(&address.to_string(), "secret".into()).unwrap();
        let remover = DaemonClient::connect(&address.to_string(), "secret".into()).unwrap();
        let project = Project::from_path(root.join("repo"));
        let mut session = AgentSession::new(project.id, ProviderKind::Codex);
        session.begin_turn("persist me");
        stale_client
            .request(
                Uuid::nil(),
                Uuid::nil(),
                Command::SaveTaskState {
                    projects: vec![project.clone()],
                    live_session_ids: vec![session.id],
                    sessions: vec![session.clone()],
                    session_deltas: Vec::new(),
                    full_session_revisions: HashMap::new(),
                },
            )
            .unwrap();
        remover
            .request(session.id, Uuid::nil(), Command::RemoveSession)
            .unwrap();
        assert!(matches!(
            stale_client
                .request(
                    Uuid::nil(),
                    Uuid::nil(),
                    Command::SaveTaskState {
                        projects: vec![project],
                        live_session_ids: vec![session.id],
                        sessions: vec![session],
                        session_deltas: Vec::new(),
                        full_session_revisions: HashMap::new(),
                    },
                )
                .unwrap(),
            ResponsePayload::Ack
        ));
        let ResponsePayload::TaskState { sessions, .. } = stale_client
            .request(Uuid::nil(), Uuid::nil(), Command::LoadTaskState)
            .unwrap()
        else {
            panic!("expected task state");
        };
        assert!(sessions.is_empty());

        stale_client.shutdown();
        server.join().unwrap();
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn websocket_round_trip_sequences_provider_events() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let shutdown = Arc::new(AtomicBool::new(false));
        let server_shutdown = shutdown.clone();
        let server = std::thread::spawn(move || {
            serve(
                listener,
                "secret".into(),
                Arc::new(TestBackend::default()),
                server_shutdown,
                ServerOptions {
                    allow_shutdown: true,
                    ..ServerOptions::default()
                },
            )
            .unwrap()
        });

        assert!(
            DaemonClient::connect(&address.to_string(), "wrong-secret".into()).is_err(),
            "the server must reject a client before it can issue requests"
        );
        let client = DaemonClient::connect(&address.to_string(), "secret".into()).unwrap();
        let session_id = Uuid::new_v4();
        let runtime_id = Uuid::new_v4();
        let response = client
            .request(
                session_id,
                runtime_id,
                Command::Start {
                    options: WireDriverStartOptions {
                        provider: "codex".into(),
                        binary: PathBuf::from("codex"),
                        cwd: PathBuf::from("."),
                        mode: "fullAccess".into(),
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
                    },
                },
            )
            .unwrap();
        assert!(matches!(
            response,
            ResponsePayload::Started {
                capabilities: raku_protocol::capabilities::RuntimeCapabilities { steer: true }
            }
        ));
        // Start can emit before a refreshed app discovers and subscribes to
        // the daemon-owned runtime. The client must retain that replay.
        let events = client.subscribe(session_id, runtime_id);
        let event = events.recv_timeout(Duration::from_secs(1)).unwrap();
        assert_eq!(event.runtime_id, runtime_id);
        assert_eq!(event.sequence, 1);
        assert_eq!(event.event.kind, "connected");

        client.shutdown();
        assert!(matches!(
            events.recv_timeout(Duration::from_secs(1)),
            Err(RecvTimeoutError::Disconnected)
        ));
        server.join().unwrap();
    }

    #[test]
    fn late_client_attaches_to_replay_and_live_runtime_events() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let shutdown = Arc::new(AtomicBool::new(false));
        let server_shutdown = shutdown.clone();
        let server = std::thread::spawn(move || {
            serve(
                listener,
                "secret".into(),
                Arc::new(TestBackend::default()),
                server_shutdown,
                ServerOptions {
                    allow_shutdown: true,
                    ..ServerOptions::default()
                },
            )
            .unwrap()
        });

        let source = DaemonClient::connect(&address.to_string(), "secret".into()).unwrap();
        let session_id = Uuid::new_v4();
        let runtime_id = Uuid::new_v4();
        let source_events = source.subscribe(session_id, runtime_id);
        source
            .request(
                session_id,
                runtime_id,
                Command::Start {
                    options: WireDriverStartOptions {
                        provider: "codex".into(),
                        binary: PathBuf::from("codex"),
                        cwd: PathBuf::from("."),
                        mode: "fullAccess".into(),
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
                    },
                },
            )
            .unwrap();
        assert_eq!(
            source_events
                .recv_timeout(Duration::from_secs(1))
                .unwrap()
                .event
                .kind,
            "connected"
        );

        let late = DaemonClient::connect(&address.to_string(), "secret".into()).unwrap();
        assert!(matches!(
            late.request(session_id, Uuid::nil(), Command::AttachSession)
                .unwrap(),
            ResponsePayload::SessionRuntime {
                runtime_id: Some(attached),
                capabilities: raku_protocol::capabilities::RuntimeCapabilities { steer: true },
            } if attached == runtime_id
        ));
        let late_events = late.subscribe(session_id, runtime_id);
        let replayed = late_events.recv_timeout(Duration::from_secs(1)).unwrap();
        assert_eq!(replayed.sequence, 1);
        assert_eq!(replayed.event.kind, "connected");

        source
            .request(
                session_id,
                runtime_id,
                Command::Prompt {
                    prompt: "streamed from the first client".into(),
                },
            )
            .unwrap();
        for events in [&source_events, &late_events] {
            let live = events.recv_timeout(Duration::from_secs(1)).unwrap();
            assert_eq!(live.sequence, 2);
            assert_eq!(live.event.kind, "textDelta");
            assert_eq!(live.event.payload, json!("streamed from the first client"));
        }

        source
            .request(session_id, runtime_id, Command::CloseSession)
            .unwrap();
        let after_close = DaemonClient::connect(&address.to_string(), "secret".into()).unwrap();
        assert!(matches!(
            after_close
                .request(session_id, Uuid::nil(), Command::AttachSession)
                .unwrap(),
            ResponsePayload::SessionRuntime {
                runtime_id: None,
                capabilities: raku_protocol::capabilities::RuntimeCapabilities { steer: true },
            }
        ));
        let stale_events = after_close.subscribe(session_id, runtime_id);
        assert!(
            stale_events
                .recv_timeout(Duration::from_millis(100))
                .is_err(),
            "an explicitly closed runtime must not replay into future clients"
        );

        source.shutdown();
        server.join().unwrap();
    }

    #[test]
    fn nil_request_ids_execute_without_responses_or_cache_entries() {
        let (outgoing, responses) = unbounded();
        let hub = Arc::new(Hub::default());
        let handled = handle_request(
            Request {
                request_id: Uuid::nil(),
                session_id: Uuid::nil(),
                runtime_id: Uuid::nil(),
                command: Command::GetSettings,
            },
            outgoing,
            0,
            Arc::new(TestBackend::default()),
            hub.clone(),
        );

        assert!(handled.executed);
        assert!(matches!(handled.outcome, ResponseOutcome::Ok { .. }));
        assert!(responses.try_recv().is_err());
        assert!(hub.cached_response(Uuid::nil()).is_none());
    }

    #[test]
    fn handshake_requires_v1_path() {
        let request = HandshakeRequest::builder().uri("/v1").body(()).unwrap();
        assert!(validate_handshake(&request, HandshakeResponse::new(())).is_ok());

        let invalid = HandshakeRequest::builder()
            .uri("/invalid")
            .body(())
            .unwrap();
        assert_eq!(
            validate_handshake(&invalid, HandshakeResponse::new(()))
                .unwrap_err()
                .status(),
            StatusCode::NOT_FOUND
        );
    }

    #[test]
    fn daemon_tokens_require_an_exact_match() {
        assert!(token_matches("secret", "secret"));
        assert!(!token_matches("secret", "Secret"));
        assert!(!token_matches("secret", "secret-extra"));
    }

    #[test]
    fn replaced_runtime_ignores_late_events_from_the_old_generation() {
        let hub = Arc::new(Hub::default());
        let session_id = Uuid::new_v4();
        let old_runtime_id = Uuid::new_v4();
        let new_runtime_id = Uuid::new_v4();
        let (outgoing, events) = unbounded();
        hub.subscribe(&[], Subscriber::new(outgoing).0);

        hub.begin_runtime(session_id, old_runtime_id);
        let old_sink = hub.event_sink(session_id, old_runtime_id);
        old_sink
            .send(WireDriverEvent::new("old", serde_json::Value::Null))
            .unwrap();
        assert!(matches!(
            events.recv().unwrap(),
            ServerMessage::Event(event) if event.runtime_id == old_runtime_id
        ));

        hub.begin_runtime(session_id, new_runtime_id);
        old_sink
            .send(WireDriverEvent::new("stale", serde_json::Value::Null))
            .unwrap();
        hub.event_sink(session_id, new_runtime_id)
            .send(WireDriverEvent::new("new", serde_json::Value::Null))
            .unwrap();

        let ServerMessage::Event(event) = events.recv().unwrap() else {
            panic!("expected a daemon event");
        };
        assert_eq!(event.runtime_id, new_runtime_id);
        assert_eq!(event.sequence, 1);
        assert_eq!(event.event.kind, "new");
        assert!(events.try_recv().is_err());
    }

    #[test]
    fn replay_cursor_from_an_old_daemon_epoch_does_not_hide_new_events() {
        let hub = Arc::new(Hub::default());
        let session_id = Uuid::new_v4();
        let runtime_id = Uuid::new_v4();
        hub.begin_runtime(session_id, runtime_id);
        hub.event_sink(session_id, runtime_id)
            .send(WireDriverEvent::new("new-daemon", serde_json::Value::Null))
            .unwrap();

        let (outgoing, events) = unbounded();
        hub.subscribe(
            &[ReplayCursor {
                session_id,
                runtime_id,
                epoch: Uuid::nil(),
                sequence: u64::MAX,
            }],
            Subscriber::new(outgoing).0,
        );

        let ServerMessage::Event(event) = events.recv().unwrap() else {
            panic!("expected the new daemon event to replay");
        };
        assert_eq!(event.epoch, hub.epoch);
        assert_eq!(event.sequence, 1);
    }

    #[test]
    fn subscriber_that_cannot_keep_up_is_kicked_and_removed() {
        let hub = Arc::new(Hub::default());
        let session_id = Uuid::new_v4();
        let runtime_id = Uuid::new_v4();
        // Capacity one and no drainer: the second queued message overflows.
        let (outgoing, events) = bounded(1);
        let (subscriber, kicked) = Subscriber::new(outgoing);
        hub.subscribe(&[], subscriber);
        hub.begin_runtime(session_id, runtime_id);
        let sink = hub.event_sink(session_id, runtime_id);

        sink.send(WireDriverEvent::new("one", serde_json::Value::Null))
            .unwrap();
        // Nobody drains, so a second queued message overflows: the subscriber
        // is dropped from the hub and its connection is told to close.
        sink.send(WireDriverEvent::new("two", serde_json::Value::Null))
            .unwrap();
        assert!(kicked.try_recv().is_ok());

        assert!(matches!(
            events.try_recv(),
            Ok(ServerMessage::Event(event)) if event.event.kind == "one"
        ));
        assert!(events.try_recv().is_err());
        sink.send(WireDriverEvent::new("three", serde_json::Value::Null))
            .unwrap();
        assert!(events.try_recv().is_err());
    }

    #[test]
    fn response_cache_evicts_oversized_and_byte_budget_exceeding_outcomes() {
        let hub = Hub::default();
        let oversized_id = Uuid::new_v4();
        let oversized = ResponseOutcome::Ok {
            payload: ResponsePayload::Cursor {
                cursor: Some(serde_json::Value::String(
                    "x".repeat(MAX_CACHED_RESPONSE_BYTES + 1),
                )),
            },
        };
        hub.cache_response(oversized_id, oversized);
        // A single outcome larger than the whole byte budget is never
        // retained; retrying the request runs it again instead of pinning a
        // >64 MB payload in daemon memory.
        assert!(hub.cached_response(oversized_id).is_none());

        let kept_id = Uuid::new_v4();
        hub.cache_response(
            kept_id,
            ResponseOutcome::Ok {
                payload: ResponsePayload::Ack,
            },
        );
        assert!(hub.cached_response(kept_id).is_some());
        assert!(hub.cached_response(oversized_id).is_none());
    }

    struct BlockingProbeBackend {
        probe_started: Sender<()>,
        release_probe: Receiver<()>,
    }

    struct BlockingTaskSaveBackend {
        saves: AtomicUsize,
        first_started: Sender<()>,
        release_first: Receiver<()>,
    }

    impl Backend for BlockingTaskSaveBackend {
        fn handle(&self, _: Request, _: EventSink) -> anyhow::Result<ResponsePayload> {
            if self.saves.fetch_add(1, Ordering::SeqCst) == 0 {
                self.first_started.send(()).unwrap();
                self.release_first.recv().unwrap();
            }
            Ok(ResponsePayload::Ack)
        }
    }

    #[test]
    fn awaited_task_save_waits_for_preceding_notified_saves() {
        let (outgoing, responses) = unbounded();
        let (first_started, started) = bounded(1);
        let (release, release_first) = bounded(1);
        let backend = Arc::new(BlockingTaskSaveBackend {
            saves: AtomicUsize::new(0),
            first_started,
            release_first,
        });
        let dispatcher = RequestDispatcher::new(backend.clone(), Arc::new(Hub::default()));
        let save = |request_id| Request {
            request_id,
            session_id: Uuid::nil(),
            runtime_id: Uuid::nil(),
            command: Command::SaveTaskState {
                projects: Vec::new(),
                live_session_ids: Vec::new(),
                sessions: Vec::new(),
                session_deltas: Vec::new(),
                full_session_revisions: HashMap::new(),
            },
        };
        dispatcher.dispatch(save(Uuid::nil()), outgoing.clone(), 0);
        started.recv_timeout(Duration::from_secs(1)).unwrap();
        let barrier_id = Uuid::new_v4();
        dispatcher.dispatch(save(barrier_id), outgoing, 0);
        assert!(responses.recv_timeout(Duration::from_millis(30)).is_err());
        assert_eq!(backend.saves.load(Ordering::SeqCst), 1);
        release.send(()).unwrap();
        assert!(
            matches!(responses.recv_timeout(Duration::from_secs(1)).unwrap(), ServerMessage::Response { request_id, .. } if request_id == barrier_id)
        );
        assert_eq!(backend.saves.load(Ordering::SeqCst), 2);
    }

    impl Backend for BlockingProbeBackend {
        fn handle(&self, request: Request, _: EventSink) -> anyhow::Result<ResponsePayload> {
            if matches!(request.command, Command::ProbeProvider { .. }) {
                self.probe_started.send(()).unwrap();
                self.release_probe.recv().unwrap();
            }
            Ok(ResponsePayload::Ack)
        }
    }

    #[test]
    fn slow_background_command_does_not_block_session_hydration() {
        let (outgoing, response_rx) = unbounded();
        let (probe_started, probe_started_rx) = bounded(1);
        let (release_probe, release_probe_rx) = bounded(1);
        let backend: Arc<dyn Backend> = Arc::new(BlockingProbeBackend {
            probe_started,
            release_probe: release_probe_rx,
        });
        let hub = Arc::new(Hub::default());
        let dispatcher = RequestDispatcher::new(backend, hub);

        let probe_id = Uuid::new_v4();
        dispatcher.dispatch(
            Request {
                request_id: probe_id,
                session_id: Uuid::nil(),
                runtime_id: Uuid::nil(),
                command: Command::ProbeProvider {
                    provider: crate::model::ProviderKind::Codex,
                    binary_override: None,
                    discover_models: false,
                    probe_version: false,
                },
            },
            outgoing.clone(),
            0,
        );
        probe_started_rx
            .recv_timeout(Duration::from_secs(1))
            .unwrap();

        let hydration_id = Uuid::new_v4();
        dispatcher.dispatch(
            Request {
                request_id: hydration_id,
                session_id: Uuid::nil(),
                runtime_id: Uuid::nil(),
                command: Command::HydrateSession {
                    session_id: Uuid::new_v4(),
                },
            },
            outgoing,
            0,
        );
        assert!(matches!(
            response_rx.recv_timeout(Duration::from_secs(1)).unwrap(),
            ServerMessage::Response { request_id, .. } if request_id == hydration_id
        ));

        release_probe.send(()).unwrap();
        assert!(matches!(
            response_rx.recv_timeout(Duration::from_secs(1)).unwrap(),
            ServerMessage::Response { request_id, .. } if request_id == probe_id
        ));
    }

    struct RuntimeOrderingBackend {
        blocked_session_id: Uuid,
        handled: Sender<(Uuid, &'static str)>,
        release_start: Receiver<()>,
    }

    impl Backend for RuntimeOrderingBackend {
        fn handle(&self, request: Request, _: EventSink) -> anyhow::Result<ResponsePayload> {
            let command = match request.command {
                Command::Start { .. } => {
                    self.handled.send((request.session_id, "start")).unwrap();
                    if request.session_id == self.blocked_session_id {
                        self.release_start.recv().unwrap();
                    }
                    return Ok(ResponsePayload::Started {
                        capabilities: raku_protocol::capabilities::RuntimeCapabilities {
                            steer: true,
                        },
                    });
                }
                Command::Prompt { .. } => "prompt",
                Command::CloseSession => "close",
                _ => "other",
            };
            self.handled.send((request.session_id, command)).unwrap();
            Ok(ResponsePayload::Ack)
        }
    }

    #[test]
    fn runtime_commands_are_ordered_per_session_without_blocking_other_sessions() {
        let blocked_session_id = Uuid::new_v4();
        let blocked_runtime_id = Uuid::new_v4();
        let other_session_id = Uuid::new_v4();
        let other_runtime_id = Uuid::new_v4();
        let (handled, handled_rx) = unbounded();
        let (release_start, release_start_rx) = bounded(1);
        let dispatcher = RequestDispatcher::new(
            Arc::new(RuntimeOrderingBackend {
                blocked_session_id,
                handled,
                release_start: release_start_rx,
            }),
            Arc::new(Hub::default()),
        );
        let (start_outgoing, start_responses) = unbounded();
        let (second_client_outgoing, second_client_responses) = unbounded();
        let (other_outgoing, other_responses) = unbounded();

        let blocked_start_id = Uuid::new_v4();
        dispatcher.dispatch(
            Request {
                request_id: blocked_start_id,
                session_id: blocked_session_id,
                runtime_id: blocked_runtime_id,
                command: Command::Start {
                    options: test_start_options(),
                },
            },
            start_outgoing,
            0,
        );
        assert_eq!(
            handled_rx.recv_timeout(Duration::from_secs(1)).unwrap(),
            (blocked_session_id, "start")
        );

        let prompt_id = Uuid::new_v4();
        dispatcher.dispatch(
            Request {
                request_id: prompt_id,
                session_id: blocked_session_id,
                runtime_id: blocked_runtime_id,
                command: Command::Prompt {
                    prompt: "after start".into(),
                },
            },
            second_client_outgoing,
            0,
        );

        let other_start_id = Uuid::new_v4();
        dispatcher.dispatch(
            Request {
                request_id: other_start_id,
                session_id: other_session_id,
                runtime_id: other_runtime_id,
                command: Command::Start {
                    options: test_start_options(),
                },
            },
            other_outgoing.clone(),
            0,
        );
        assert_eq!(
            handled_rx.recv_timeout(Duration::from_secs(1)).unwrap(),
            (other_session_id, "start")
        );
        assert!(matches!(
            other_responses
                .recv_timeout(Duration::from_secs(1))
                .unwrap(),
            ServerMessage::Response { request_id, .. } if request_id == other_start_id
        ));
        assert!(handled_rx.recv_timeout(Duration::from_millis(50)).is_err());

        release_start.send(()).unwrap();
        assert!(matches!(
            start_responses
                .recv_timeout(Duration::from_secs(1))
                .unwrap(),
            ServerMessage::Response { request_id, .. } if request_id == blocked_start_id
        ));
        assert_eq!(
            handled_rx.recv_timeout(Duration::from_secs(1)).unwrap(),
            (blocked_session_id, "prompt")
        );
        assert!(matches!(
            second_client_responses
                .recv_timeout(Duration::from_secs(1))
                .unwrap(),
            ServerMessage::Response { request_id, .. } if request_id == prompt_id
        ));

        let blocked_close_id = Uuid::new_v4();
        dispatcher.dispatch(
            Request {
                request_id: blocked_close_id,
                session_id: blocked_session_id,
                runtime_id: blocked_runtime_id,
                command: Command::CloseSession,
            },
            other_outgoing.clone(),
            0,
        );
        let other_close_id = Uuid::new_v4();
        dispatcher.dispatch(
            Request {
                request_id: other_close_id,
                session_id: other_session_id,
                runtime_id: other_runtime_id,
                command: Command::CloseSession,
            },
            other_outgoing,
            0,
        );
        let mut close_responses = [false; 2];
        for _ in 0..2 {
            let ServerMessage::Response { request_id, .. } = other_responses
                .recv_timeout(Duration::from_secs(1))
                .unwrap()
            else {
                panic!("expected a close response");
            };
            if request_id == blocked_close_id {
                close_responses[0] = true;
            } else if request_id == other_close_id {
                close_responses[1] = true;
            }
        }
        assert_eq!(close_responses, [true, true]);
    }

    fn test_start_options() -> WireDriverStartOptions {
        WireDriverStartOptions {
            provider: "codex".into(),
            binary: PathBuf::from("codex"),
            cwd: PathBuf::from("."),
            mode: "fullAccess".into(),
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
        }
    }

    #[test]
    fn runtime_command_routing_includes_goal_and_context_breakdown() {
        assert!(command_targets_runtime(&Command::Goal {
            operation: crate::model::GoalOperation::Refresh,
        }));
        assert!(command_targets_runtime(&Command::FetchContextBreakdown {
            detail: raku_protocol::context_inspection::ContextDetail::Summary,
        }));
        assert!(command_targets_runtime(&Command::RequestPromptSuggestion {
            completion_token: 1,
        }));
        assert!(command_targets_runtime(&Command::CancelPromptSuggestion {
            completion_token: 1,
        }));
    }

    #[test]
    fn handshake_validation_restricts_browser_origins_to_loopback() {
        let make_request = |origin: Option<&str>| {
            let mut builder = tungstenite::http::Request::builder().uri("/v1");
            if let Some(origin) = origin {
                builder = builder.header("Origin", origin);
            }
            builder.body(()).unwrap()
        };
        let ok_response = || HandshakeResponse::new(());
        assert!(validate_handshake(&make_request(None), ok_response()).is_ok());
        assert!(
            validate_handshake(&make_request(Some("http://127.0.0.1:3000")), ok_response()).is_ok()
        );
        assert!(
            validate_handshake(&make_request(Some("http://localhost:8080")), ok_response()).is_ok()
        );
        assert!(
            validate_handshake(&make_request(Some("https://[::1]:4000")), ok_response()).is_ok()
        );
        assert!(
            validate_handshake(&make_request(Some("https://evil.example")), ok_response()).is_err()
        );
        assert!(
            validate_handshake(&make_request(Some("javascript://127.0.0.1")), ok_response())
                .is_err()
        );
    }

    #[test]
    fn subscribe_truncates_oversized_replay_without_kicking_subscriber() {
        let hub = Arc::new(Hub::default());
        let mut runtimes = Vec::new();
        for _ in 0..10 {
            let session_id = Uuid::new_v4();
            let runtime_id = Uuid::new_v4();
            hub.begin_runtime(session_id, runtime_id);
            let sink = hub.event_sink(session_id, runtime_id);
            for _ in 0..MAX_REPLAY_EVENTS_PER_SESSION {
                sink.send(WireDriverEvent::new("tick", serde_json::Value::Null))
                    .unwrap();
            }
            runtimes.push((session_id, runtime_id));
        }

        let (outgoing, events) = bounded(MAX_QUEUED_MESSAGES_PER_SUBSCRIBER);
        let (subscriber, kicked) = Subscriber::new(outgoing);
        hub.subscribe(&[], subscriber);
        assert!(kicked.try_recv().is_err());

        let mut latest_by_runtime: HashMap<(Uuid, Uuid), u64> = HashMap::new();
        let mut replayed = 0usize;
        while let Ok(ServerMessage::Event(event)) = events.try_recv() {
            replayed += 1;
            let entry = latest_by_runtime
                .entry((event.session_id, event.runtime_id))
                .or_default();
            *entry = (*entry).max(event.sequence);
        }
        assert!(replayed > 0);
        assert!(replayed <= MAX_REPLAY_MESSAGES_ON_SUBSCRIBE);
        for key in &runtimes {
            assert_eq!(
                latest_by_runtime.get(key).copied(),
                Some(MAX_REPLAY_EVENTS_PER_SESSION as u64)
            );
        }

        let (live_session, live_runtime) = runtimes[0];
        hub.event_sink(live_session, live_runtime)
            .send(WireDriverEvent::new("live", serde_json::Value::Null))
            .unwrap();
        assert!(kicked.try_recv().is_err());
        assert!(matches!(
            events.try_recv(),
            Ok(ServerMessage::Event(event)) if event.event.kind == "live"
        ));
    }

    #[test]
    fn client_outcome_forwards_stale_session_ids_without_treating_as_rejected() {
        let id = Uuid::new_v4();
        let clean = client_outcome(&ResponseOutcome::Ok {
            payload: ResponsePayload::TaskStateSaved {
                sessions: Vec::new(),
                rejected_session_ids: Vec::new(),
                stale_session_ids: Vec::new(),
            },
        });
        assert!(matches!(
            clean,
            ResponseOutcome::Ok {
                payload: ResponsePayload::Ack,
            }
        ));

        let stale = client_outcome(&ResponseOutcome::Ok {
            payload: ResponsePayload::TaskStateSaved {
                sessions: Vec::new(),
                rejected_session_ids: Vec::new(),
                stale_session_ids: vec![id],
            },
        });
        assert!(matches!(
            stale,
            ResponseOutcome::Ok {
                payload: ResponsePayload::TaskStateDeltaRejected {
                    session_ids,
                    stale_session_ids,
                },
            } if session_ids.is_empty() && stale_session_ids == vec![id]
        ));
    }

    fn owner_caps(
        subagents: bool,
        host_tools: Vec<crate::model::HostToolKind>,
    ) -> OwnerCapabilities {
        OwnerCapabilities {
            owner: true,
            subagents,
            host_tools,
        }
    }

    fn host_tool_wire_event(request_id: &str, tool: crate::model::HostToolKind) -> WireDriverEvent {
        WireDriverEvent::new(
            "hostToolRequested",
            serde_json::to_value(HostToolRequest {
                request_id: request_id.to_owned(),
                call_id: Some(format!("call_{request_id}")),
                tool,
                arguments: json!({ "action": "list" }),
            })
            .unwrap(),
        )
    }

    fn subagent_wire_event(request_id: &str) -> WireDriverEvent {
        WireDriverEvent::new(
            "subagentRequested",
            serde_json::to_value(SubagentRequest {
                request_id: request_id.to_owned(),
                call_id: Some(format!("call_{request_id}")),
                agent: "reviewer".into(),
                description: "Inspect patch".into(),
                prompt: "Check for regressions.".into(),
                background: false,
                session_id: None,
            })
            .unwrap(),
        )
    }

    #[test]
    fn owner_requests_unicast_without_journaling_sequences_or_replay() {
        let hub = Arc::new(Hub::default());
        let (owner_tx, owner_rx) = unbounded();
        let _owner_id = hub.subscribe_with_owner(
            &[],
            &owner_caps(true, vec![crate::model::HostToolKind::BrowserInspect]),
            Subscriber::new(owner_tx).0,
        );
        let (viewer_tx, viewer_rx) = unbounded();
        let _viewer_id = hub.subscribe(&[], Subscriber::new(viewer_tx).0);

        let session_id = Uuid::new_v4();
        let runtime_id = Uuid::new_v4();
        hub.begin_runtime(session_id, runtime_id);
        let sink = hub.event_sink(session_id, runtime_id);

        sink.send(host_tool_wire_event(
            "ht-1",
            crate::model::HostToolKind::BrowserInspect,
        ))
        .unwrap();
        sink.send_ephemeral(subagent_wire_event("sub-1")).unwrap();

        let owner_msgs: Vec<_> = std::iter::from_fn(|| owner_rx.try_recv().ok()).collect();
        assert_eq!(owner_msgs.len(), 2);
        assert!(matches!(
            &owner_msgs[0],
            ServerMessage::OwnerRequest {
                session_id: s,
                runtime_id: r,
                request: OwnerRequest::HostTool(req),
                ..
            } if *s == session_id && *r == runtime_id && req.request_id == "ht-1"
        ));
        assert!(matches!(
            &owner_msgs[1],
            ServerMessage::OwnerRequest {
                session_id: s,
                runtime_id: r,
                request: OwnerRequest::Subagent(req),
                ..
            } if *s == session_id && *r == runtime_id && req.request_id == "sub-1"
        ));
        assert!(
            viewer_rx.try_recv().is_err(),
            "viewer must not receive owner requests"
        );

        {
            let state = hub.state.lock();
            assert!(!state.journal.contains_key(&(session_id, runtime_id)));
            assert!(!state.next_sequences.contains_key(&(session_id, runtime_id)));
        }

        // Next sequenced event starts at sequence 1, proving owner requests took no sequence number.
        sink.send(WireDriverEvent::new("tick", serde_json::Value::Null))
            .unwrap();
        let viewer_msg = viewer_rx.try_recv().expect("viewer should receive tick");
        assert!(matches!(
            viewer_msg,
            ServerMessage::Event(SequencedEvent { sequence: 1, .. })
        ));

        // Fresh subscriber after owner requests sees only the sequenced `tick`, never OwnerRequest replay.
        let (fresh_tx, fresh_rx) = unbounded();
        let _fresh_id = hub.subscribe(&[], Subscriber::new(fresh_tx).0);
        let fresh_msgs: Vec<_> = std::iter::from_fn(|| fresh_rx.try_recv().ok()).collect();
        assert_eq!(fresh_msgs.len(), 1);
        assert!(matches!(
            &fresh_msgs[0],
            ServerMessage::Event(SequencedEvent { sequence: 1, .. })
        ));
    }

    #[test]
    fn owner_requests_fail_fast_when_no_capable_owner_is_connected() {
        let hub = Arc::new(Hub::default());
        let (fail_tx, fail_rx) = unbounded();
        hub.set_owner_fail_fast(Arc::new(move |session_id, runtime_id, detail| {
            let _ = fail_tx.send((session_id, runtime_id, detail));
        }));

        let session_id = Uuid::new_v4();
        let runtime_id = Uuid::new_v4();
        hub.begin_runtime(session_id, runtime_id);
        let sink = hub.event_sink(session_id, runtime_id);

        // No owner at all.
        sink.send(host_tool_wire_event(
            "ht-none",
            crate::model::HostToolKind::BrowserInspect,
        ))
        .unwrap();
        sink.send(subagent_wire_event("sub-none")).unwrap();

        let first = fail_rx.try_recv().unwrap();
        assert_eq!(first.0, session_id);
        assert_eq!(first.1, runtime_id);
        assert!(matches!(
            first.2,
            OwnerFailFast::HostTool {
                ref request_id,
                code: "surface_unavailable",
                ..
            } if request_id == "ht-none"
        ));
        let second = fail_rx.try_recv().unwrap();
        assert!(matches!(
            second.2,
            OwnerFailFast::Subagent { ref request_id, .. } if request_id == "sub-none"
        ));

        // Connected owner lacks TerminalRead capability & subagents=false.
        let (owner_tx, owner_rx) = unbounded();
        let _owner_id = hub.subscribe_with_owner(
            &[],
            &owner_caps(false, vec![crate::model::HostToolKind::BrowserInspect]),
            Subscriber::new(owner_tx).0,
        );
        sink.send(host_tool_wire_event(
            "ht-uncapable",
            crate::model::HostToolKind::TerminalRead,
        ))
        .unwrap();
        sink.send(subagent_wire_event("sub-uncapable")).unwrap();
        assert!(owner_rx.try_recv().is_err());

        let third = fail_rx.try_recv().unwrap();
        assert!(matches!(
            third.2,
            OwnerFailFast::HostTool {
                ref request_id,
                code: "surface_unavailable",
                ..
            } if request_id == "ht-uncapable"
        ));
        let fourth = fail_rx.try_recv().unwrap();
        assert!(matches!(
            fourth.2,
            OwnerFailFast::Subagent { ref request_id, .. } if request_id == "sub-uncapable"
        ));
    }

    #[test]
    fn displaced_owner_fails_host_tools_and_rebinds_subagents_to_new_owner() {
        let hub = Arc::new(Hub::default());
        let (fail_tx, fail_rx) = unbounded();
        hub.set_owner_fail_fast(Arc::new(move |session_id, runtime_id, detail| {
            let _ = fail_tx.send((session_id, runtime_id, detail));
        }));

        let (owner1_tx, owner1_rx) = unbounded();
        let owner1_id = hub.subscribe_with_owner(
            &[],
            &owner_caps(true, vec![crate::model::HostToolKind::BrowserInspect]),
            Subscriber::new(owner1_tx).0,
        );
        let session_id = Uuid::new_v4();
        let runtime_id = Uuid::new_v4();
        hub.begin_runtime(session_id, runtime_id);
        let sink = hub.event_sink(session_id, runtime_id);

        sink.send(host_tool_wire_event(
            "ht-disp",
            crate::model::HostToolKind::BrowserInspect,
        ))
        .unwrap();
        sink.send(subagent_wire_event("sub-disp")).unwrap();
        assert_eq!(std::iter::from_fn(|| owner1_rx.try_recv().ok()).count(), 2);

        // Replacement owner connects before owner1 unsubscribes.
        let (owner2_tx, owner2_rx) = unbounded();
        let owner2_id = hub.subscribe_with_owner(
            &[],
            &owner_caps(true, vec![crate::model::HostToolKind::BrowserInspect]),
            Subscriber::new(owner2_tx).0,
        );

        let failed = fail_rx
            .try_recv()
            .expect("displaced host tool must fail immediately");
        assert!(matches!(
            failed.2,
            OwnerFailFast::HostTool {
                ref request_id,
                code: "surface_disconnected",
                ..
            } if request_id == "ht-disp"
        ));
        assert!(
            fail_rx.try_recv().is_err(),
            "subagent must not fail when replacement supports it"
        );

        let redelivered = owner2_rx
            .try_recv()
            .expect("subagent should re-deliver once to new owner");
        assert!(matches!(
            redelivered,
            ServerMessage::OwnerRequest {
                request: OwnerRequest::Subagent(ref req),
                ..
            } if req.request_id == "sub-disp"
        ));
        assert!(owner2_rx.try_recv().is_err());

        // Old owner disconnecting or trying to answer later must not disturb owner2.
        assert!(
            hub.claim_owner_answer(
                session_id,
                runtime_id,
                "sub-disp",
                OwnerRequestKind::Subagent,
                owner1_id,
            )
            .is_err()
        );
        hub.unsubscribe(owner1_id);
        assert!(fail_rx.try_recv().is_err());
        assert!(
            hub.claim_owner_answer(
                session_id,
                runtime_id,
                "sub-disp",
                OwnerRequestKind::Subagent,
                owner2_id,
            )
            .is_ok()
        );
    }

    #[test]
    fn owner_disconnect_fails_host_tool_immediately_while_subagent_uses_grace_window() {
        // Case A: Subagent survives reconnect within grace window.
        let hub = Arc::new(Hub::with_subagent_grace_window(Duration::from_millis(250)));
        let (fail_tx, fail_rx) = unbounded();
        hub.set_owner_fail_fast(Arc::new(move |session_id, runtime_id, detail| {
            let _ = fail_tx.send((session_id, runtime_id, detail));
        }));

        let (owner1_tx, owner1_rx) = unbounded();
        let owner1_id = hub.subscribe_with_owner(
            &[],
            &owner_caps(true, vec![crate::model::HostToolKind::BrowserInspect]),
            Subscriber::new(owner1_tx).0,
        );
        let session_id = Uuid::new_v4();
        let runtime_id = Uuid::new_v4();
        hub.begin_runtime(session_id, runtime_id);
        let sink = hub.event_sink(session_id, runtime_id);
        sink.send(host_tool_wire_event(
            "ht-disc",
            crate::model::HostToolKind::BrowserInspect,
        ))
        .unwrap();
        sink.send(subagent_wire_event("sub-grace-ok")).unwrap();
        let _ = std::iter::from_fn(|| owner1_rx.try_recv().ok()).count();

        hub.unsubscribe(owner1_id);
        let immediate = fail_rx
            .try_recv()
            .expect("host tool fails immediately on disconnect");
        assert!(matches!(
            immediate.2,
            OwnerFailFast::HostTool {
                ref request_id,
                code: "surface_disconnected",
                ..
            } if request_id == "ht-disc"
        ));
        assert!(
            fail_rx.try_recv().is_err(),
            "subagent should enter grace window"
        );

        let (owner2_tx, owner2_rx) = unbounded();
        let owner2_id = hub.subscribe_with_owner(
            &[],
            &owner_caps(true, vec![crate::model::HostToolKind::BrowserInspect]),
            Subscriber::new(owner2_tx).0,
        );
        let rebound = owner2_rx
            .try_recv()
            .expect("subagent should re-deliver to reconnected owner");
        assert!(matches!(
            rebound,
            ServerMessage::OwnerRequest {
                request: OwnerRequest::Subagent(ref req),
                ..
            } if req.request_id == "sub-grace-ok"
        ));
        std::thread::sleep(Duration::from_millis(320));
        assert!(
            fail_rx.try_recv().is_err(),
            "cancelled grace timer must not fire after reconnect"
        );
        assert!(
            hub.claim_owner_answer(
                session_id,
                runtime_id,
                "sub-grace-ok",
                OwnerRequestKind::Subagent,
                owner2_id,
            )
            .is_ok()
        );

        // Case B: Subagent fails after grace window expires without reconnect.
        let hub_exp = Arc::new(Hub::with_subagent_grace_window(Duration::from_millis(40)));
        let (exp_tx, exp_rx) = unbounded();
        hub_exp.set_owner_fail_fast(Arc::new(move |s, r, d| {
            let _ = exp_tx.send((s, r, d));
        }));
        let (o_tx, o_rx) = unbounded();
        let o_id = hub_exp.subscribe_with_owner(
            &[],
            &owner_caps(true, Vec::new()),
            Subscriber::new(o_tx).0,
        );
        hub_exp.begin_runtime(session_id, runtime_id);
        hub_exp
            .event_sink(session_id, runtime_id)
            .send(subagent_wire_event("sub-grace-timeout"))
            .unwrap();
        assert!(o_rx.try_recv().is_ok());

        hub_exp.unsubscribe(o_id);
        assert!(exp_rx.try_recv().is_err());
        let timed_out = exp_rx
            .recv_timeout(Duration::from_millis(500))
            .expect("grace expiry should fail orphaned subagent");
        assert!(matches!(
            timed_out.2,
            OwnerFailFast::Subagent { ref request_id, .. } if request_id == "sub-grace-timeout"
        ));
    }

    #[derive(Default)]
    struct SpyOwnerBackend {
        handled_commands: Mutex<Vec<String>>,
    }

    impl Backend for SpyOwnerBackend {
        fn handle(&self, request: Request, _events: EventSink) -> anyhow::Result<ResponsePayload> {
            match request.command {
                Command::RespondHostTool { request_id, .. } => {
                    self.handled_commands
                        .lock()
                        .push(format!("host:{request_id}"));
                    Ok(ResponsePayload::Ack)
                }
                Command::RespondSubagent { request_id, .. } => {
                    self.handled_commands
                        .lock()
                        .push(format!("sub:{request_id}"));
                    Ok(ResponsePayload::Ack)
                }
                Command::Cancel => {
                    self.handled_commands.lock().push("cancel".into());
                    Ok(ResponsePayload::Ack)
                }
                _ => Ok(ResponsePayload::Ack),
            }
        }
    }

    #[test]
    fn non_owner_wrong_runtime_wrong_kind_and_duplicate_answers_are_rejected_and_cleanup_cancels() {
        let hub = Arc::new(Hub::with_subagent_grace_window(Duration::from_millis(80)));
        let (fail_tx, fail_rx) = unbounded();
        hub.set_owner_fail_fast(Arc::new(move |s, r, d| {
            let _ = fail_tx.send((s, r, d));
        }));
        let backend = Arc::new(SpyOwnerBackend::default());

        let (owner_tx, owner_rx) = unbounded();
        let owner_id = hub.subscribe_with_owner(
            &[],
            &owner_caps(true, vec![crate::model::HostToolKind::BrowserInspect]),
            Subscriber::new(owner_tx).0,
        );
        let (viewer_tx, _viewer_rx) = unbounded();
        let viewer_id = hub.subscribe(&[], Subscriber::new(viewer_tx).0);

        let session_id = Uuid::new_v4();
        let runtime_id = Uuid::new_v4();
        hub.begin_runtime(session_id, runtime_id);
        let sink = hub.event_sink(session_id, runtime_id);
        sink.send(host_tool_wire_event(
            "ht-auth",
            crate::model::HostToolKind::BrowserInspect,
        ))
        .unwrap();
        sink.send(subagent_wire_event("sub-auth")).unwrap();
        let _ = std::iter::from_fn(|| owner_rx.try_recv().ok()).count();

        let (reply_tx, reply_rx) = unbounded();
        let send_cmd = |sub_id: u64, rt: Uuid, cmd: Command| -> ResponseOutcome {
            let req = Request {
                request_id: Uuid::new_v4(),
                session_id,
                runtime_id: rt,
                command: cmd,
            };
            handle_request(req, reply_tx.clone(), sub_id, backend.clone(), hub.clone());
            let ServerMessage::Response { outcome, .. } = reply_rx.try_recv().unwrap() else {
                panic!("expected response");
            };
            outcome
        };

        let ok_ht = || crate::model::HostToolResponse {
            content: vec![crate::model::HostToolContent::Text { text: "ok".into() }],
            is_error: false,
        };

        // 1. Non-owner rejected without touching backend.
        assert!(matches!(
            send_cmd(
                viewer_id,
                runtime_id,
                Command::RespondHostTool {
                    request_id: "ht-auth".into(),
                    response: ok_ht(),
                },
            ),
            ResponseOutcome::Error { .. }
        ));
        assert!(backend.handled_commands.lock().is_empty());

        // 2. Wrong runtime rejected without consuming pending entry.
        assert!(matches!(
            send_cmd(
                owner_id,
                Uuid::new_v4(),
                Command::RespondHostTool {
                    request_id: "ht-auth".into(),
                    response: ok_ht(),
                },
            ),
            ResponseOutcome::Error { .. }
        ));
        assert!(backend.handled_commands.lock().is_empty());

        // 3. Wrong kind rejected without consuming pending entry.
        assert!(matches!(
            send_cmd(
                owner_id,
                runtime_id,
                Command::RespondSubagent {
                    request_id: "ht-auth".into(),
                    result: "wrong".into(),
                },
            ),
            ResponseOutcome::Error { .. }
        ));
        assert!(matches!(
            send_cmd(
                owner_id,
                runtime_id,
                Command::RespondHostTool {
                    request_id: "sub-auth".into(),
                    response: ok_ht(),
                },
            ),
            ResponseOutcome::Error { .. }
        ));
        assert!(backend.handled_commands.lock().is_empty());

        // 4. First valid owner answer succeeds; duplicate answer fails.
        assert!(matches!(
            send_cmd(
                owner_id,
                runtime_id,
                Command::RespondHostTool {
                    request_id: "ht-auth".into(),
                    response: ok_ht(),
                },
            ),
            ResponseOutcome::Ok { .. }
        ));
        assert!(matches!(
            send_cmd(
                owner_id,
                runtime_id,
                Command::RespondHostTool {
                    request_id: "ht-auth".into(),
                    response: ok_ht(),
                },
            ),
            ResponseOutcome::Error { .. }
        ));
        assert_eq!(*backend.handled_commands.lock(), vec!["host:ht-auth"]);

        // 5. Command::Cancel clears pending owner requests; later answers fail.
        assert!(matches!(
            send_cmd(owner_id, runtime_id, Command::Cancel),
            ResponseOutcome::Ok { .. }
        ));
        assert!(matches!(
            send_cmd(
                owner_id,
                runtime_id,
                Command::RespondSubagent {
                    request_id: "sub-auth".into(),
                    result: "late".into(),
                },
            ),
            ResponseOutcome::Error { .. }
        ));

        // 6. end_runtime and clear_runtime_owner_requests cancel active subagent grace timers.
        sink.send(subagent_wire_event("sub-cancel-grace")).unwrap();
        let _ = owner_rx.try_recv();
        hub.unsubscribe(owner_id);
        hub.clear_runtime_owner_requests(session_id, runtime_id);
        std::thread::sleep(Duration::from_millis(120));
        assert!(fail_rx.try_recv().is_err());

        let (owner2_tx, owner2_rx) = unbounded();
        let owner2_id = hub.subscribe_with_owner(
            &[],
            &owner_caps(true, Vec::new()),
            Subscriber::new(owner2_tx).0,
        );
        sink.send(subagent_wire_event("sub-end-runtime")).unwrap();
        assert!(owner2_rx.try_recv().is_ok());
        hub.unsubscribe(owner2_id);
        hub.end_runtime(session_id, Some(runtime_id));
        std::thread::sleep(Duration::from_millis(120));
        assert!(fail_rx.try_recv().is_err());
    }

    #[test]
    fn clear_runtime_owner_requests_bumps_cancel_gen_and_request_resolved_clears_pending() {
        let hub = Arc::new(Hub::with_subagent_grace_window(Duration::from_millis(80)));
        let (fail_tx, fail_rx) = unbounded();
        hub.set_owner_fail_fast(Arc::new(move |s, r, d| {
            let _ = fail_tx.send((s, r, d));
        }));
        let (owner_tx, owner_rx) = unbounded();
        let _owner_id = hub.subscribe_with_owner(
            &[],
            &owner_caps(true, vec![crate::model::HostToolKind::BrowserInspect]),
            Subscriber::new(owner_tx).0,
        );
        let session_id = Uuid::new_v4();
        let runtime_id = Uuid::new_v4();
        hub.begin_runtime(session_id, runtime_id);
        let sink = hub.event_sink(session_id, runtime_id);

        // First request arrives with cancel_generation == 0.
        sink.send(host_tool_wire_event(
            "ht-1",
            crate::model::HostToolKind::BrowserInspect,
        ))
        .unwrap();
        match owner_rx.try_recv().unwrap() {
            ServerMessage::OwnerRequest {
                request: crate::model::OwnerRequest::HostTool(req),
                cancel_generation,
                ..
            } => {
                assert_eq!(req.request_id, "ht-1");
                assert_eq!(cancel_generation, 0);
            }
            other => panic!("unexpected owner message: {other:?}"),
        }

        // Emitting WireDriverEvent("requestResolved") via EventSink purges both host-tool and subagent pending entries.
        sink.send(host_tool_wire_event(
            "ht-2",
            crate::model::HostToolKind::BrowserInspect,
        ))
        .unwrap();
        sink.send(subagent_wire_event("sub-1")).unwrap();
        let _ = std::iter::from_fn(|| owner_rx.try_recv().ok()).count();
        sink.send(WireDriverEvent::new(
            "requestResolved",
            json!({ "requestId": "ht-2" }),
        ))
        .unwrap();
        sink.send(WireDriverEvent::new(
            "requestResolved",
            json!({ "requestId": "sub-1" }),
        ))
        .unwrap();
        hub.resolve_owner_request(session_id, runtime_id, "ht-1");

        // New owner reconnecting sees journaled Event(s) but zero OwnerRequest replays and zero fail_fast.
        let (replay_tx, replay_rx) = unbounded();
        let _owner2 = hub.subscribe_with_owner(
            &[],
            &owner_caps(true, vec![crate::model::HostToolKind::BrowserInspect]),
            Subscriber::new(replay_tx).0,
        );
        while let Ok(msg) = replay_rx.try_recv() {
            assert!(
                !matches!(msg, ServerMessage::OwnerRequest { .. }),
                "resolved request must not replay or re-deliver: {msg:?}"
            );
        }
        assert!(fail_rx.try_recv().is_err());

        // Clearing runtime owner requests bumps cancel_generation so subsequent requests carry gen == 1.
        hub.clear_runtime_owner_requests(session_id, runtime_id);
        sink.send(host_tool_wire_event(
            "ht-3",
            crate::model::HostToolKind::BrowserInspect,
        ))
        .unwrap();
        let mut saw_ht3 = false;
        while let Ok(msg) = replay_rx.try_recv() {
            if let ServerMessage::OwnerRequest {
                request: crate::model::OwnerRequest::HostTool(req),
                cancel_generation,
                ..
            } = msg
                && req.request_id == "ht-3"
            {
                assert_eq!(cancel_generation, 1);
                saw_ht3 = true;
            }
        }
        assert!(saw_ht3);
    }

    #[test]
    fn prompt_suggestion_ephemeral_event_is_live_only_and_never_replayed() {
        let hub = Arc::new(Hub::default());
        let (live_tx, live_rx) = unbounded();
        let _live_id = hub.subscribe(&[], Subscriber::new(live_tx).0);

        let session_id = Uuid::new_v4();
        let runtime_id = Uuid::new_v4();
        hub.begin_runtime(session_id, runtime_id);
        let sink = hub.event_sink(session_id, runtime_id);

        let finished = raku_protocol::event_to_wire(crate::model::DriverEvent::TurnFinished {
            success: true,
            summary: None,
            completion_token: Some(1),
        })
        .unwrap();
        let suggestion =
            raku_protocol::event_to_wire(crate::model::DriverEvent::PromptSuggestionUpdated {
                completion_token: 1,
                text: Some("run the tests".into()),
            })
            .unwrap();

        sink.send(finished).unwrap();
        sink.send_ephemeral(suggestion).unwrap();

        let live_events: Vec<_> = std::iter::from_fn(|| live_rx.try_recv().ok())
            .filter_map(|msg| match msg {
                ServerMessage::Event(ev) => Some((ev.sequence, ev.event.kind)),
                _ => None,
            })
            .collect();
        assert_eq!(
            live_events,
            vec![
                (1, "turnFinished".to_owned()),
                (2, "promptSuggestionUpdated".to_owned()),
            ]
        );

        // A reconnecting client resuming from sequence 0 must receive turnFinished
        // but NEVER the ephemeral promptSuggestionUpdated.
        let (replay_tx, replay_rx) = unbounded();
        let _replay_id = hub.subscribe(&[], Subscriber::new(replay_tx).0);
        let replayed: Vec<_> = std::iter::from_fn(|| replay_rx.try_recv().ok())
            .filter_map(|msg| match msg {
                ServerMessage::Event(ev) => Some((ev.sequence, ev.event.kind)),
                _ => None,
            })
            .collect();
        assert_eq!(replayed, vec![(1, "turnFinished".to_owned())]);
    }
}
