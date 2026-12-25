//! The loopback MCP server that carries Raku's `subagent` and desktop-hosted
//! browser/terminal tools to Antigravity.
//!
//! `agy acp` hosts no client-side tools over ACP, but it connects to the HTTP
//! MCP servers a `session/new` names. A runtime therefore serves one
//! streamable-HTTP endpoint on 127.0.0.1 for its own `agy` process, guarded by
//! a bearer token only that process is handed. `tools/call` becomes
//! `SubagentRequested` or `HostToolRequested`, and its HTTP response waits
//! until the app answers.
//!
//! The MCP call carries no ACP tool call id, so the call is matched to the
//! ACP `tool_call` activity agy announced just before it, keyed by
//! `(tool_name, normalized_arguments)`.

use std::collections::{HashMap, VecDeque};
use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use crossbeam_channel::{Sender, bounded};
use parking_lot::{Condvar, Mutex};
use raku_protocol::context_inspection::RakuToolContextSource;
use serde_json::{Value, json};
use subtle::ConstantTimeEq as _;

use crate::driver::DriverEventSink;
use crate::model::{
    DaemonToolKind, DriverEvent, HostToolContent, HostToolKind, HostToolResponse, RAKU_MCP_SERVER,
    SUBAGENT_TOOL, SubagentToolAgent, daemon_tool_definition, daemon_tool_request_from_arguments,
    host_tool_definition, host_tool_request_from_arguments,
};

const MCP_PATH: &str = "/mcp";
const MAX_HEADER_BYTES: usize = 64 * 1024;
const MAX_BODY_BYTES: usize = 8 * 1024 * 1024;
/// A keep-alive connection that sends nothing for this long is closed; agy
/// reconnects for its next request. A call waiting on its subagent is not
/// reading, so this never cuts a long delegation short.
const IDLE_CONNECTION_TIMEOUT: Duration = Duration::from_secs(300);
/// agy writes the ACP `tool_call` before it posts the MCP call, but the two
/// arrive on different threads, so a call briefly waits for its announcement.
const CALL_MATCH_TIMEOUT: Duration = Duration::from_secs(2);

type EventSink = Arc<dyn DriverEventSink + Send + Sync>;

/// One runtime's `raku` MCP endpoint. Dropping it stops the listener and
/// fails every call still waiting.
pub(super) struct RakuMcpBridge {
    shared: Arc<Shared>,
    addr: SocketAddr,
}

#[cfg(test)]
#[allow(dead_code)]
pub(super) type SubagentBridge = RakuMcpBridge;

enum PendingAnswer {
    Subagent(String),
    HostTool(HostToolResponse),
}

struct Shared {
    token: String,
    agents: Vec<SubagentToolAgent>,
    host_tools: Vec<HostToolKind>,
    daemon_tools: Vec<DaemonToolKind>,
    events: EventSink,
    stopped: AtomicBool,
    /// Calls waiting for the app's answer, by request id.
    pending: Mutex<HashMap<String, PendingCall>>,
    /// Calls agy announced over ACP that no MCP call has claimed yet.
    announced: Mutex<VecDeque<AnnouncedCall>>,
    announced_changed: Condvar,
}

struct PendingCall {
    rpc_id: Value,
    sender: Sender<PendingAnswer>,
}

struct AnnouncedCall {
    tool_name: String,
    call_id: String,
    arguments: Value,
}

impl RakuMcpBridge {
    pub(super) fn start(
        agents: Vec<SubagentToolAgent>,
        host_tools: Vec<HostToolKind>,
        daemon_tools: Vec<DaemonToolKind>,
        events: impl DriverEventSink + Send + Sync + 'static,
    ) -> io::Result<Arc<Self>> {
        let listener = TcpListener::bind("127.0.0.1:0")?;
        let addr = listener.local_addr()?;
        let shared = Arc::new(Shared {
            token: format!(
                "{}{}",
                uuid::Uuid::new_v4().simple(),
                uuid::Uuid::new_v4().simple()
            ),
            agents,
            host_tools,
            daemon_tools,
            events: Arc::new(events),
            stopped: AtomicBool::new(false),
            pending: Mutex::new(HashMap::new()),
            announced: Mutex::new(VecDeque::new()),
            announced_changed: Condvar::new(),
        });
        let accept_shared = shared.clone();
        thread::Builder::new()
            .name("raku-agy-mcp".into())
            .spawn(move || {
                for stream in listener.incoming() {
                    if accept_shared.stopped.load(Ordering::Acquire) {
                        break;
                    }
                    let Ok(stream) = stream else { continue };
                    let shared = accept_shared.clone();
                    let _ = thread::Builder::new()
                        .name("raku-agy-mcp-conn".into())
                        .spawn(move || serve_connection(&shared, stream));
                }
            })?;
        Ok(Arc::new(Self { shared, addr }))
    }

    pub(super) fn hosts_tool(&self, tool_name: &str) -> bool {
        if tool_name == SUBAGENT_TOOL && !self.shared.agents.is_empty() {
            return true;
        }
        if HostToolKind::from_tool_name(tool_name)
            .is_some_and(|kind| self.shared.host_tools.contains(&kind))
        {
            return true;
        }
        DaemonToolKind::from_tool_name(tool_name)
            .is_some_and(|kind| self.shared.daemon_tools.contains(&kind))
    }

    /// The `mcpServers` entry that points agy at this endpoint.
    pub(super) fn mcp_server_entry(&self) -> Value {
        json!({
            "type": "http",
            "name": RAKU_MCP_SERVER,
            "url": format!("http://{}{MCP_PATH}", self.addr),
            "headers": [{
                "name": "Authorization",
                "value": format!("Bearer {}", self.shared.token),
            }],
        })
    }

    /// Answer a waiting `subagent` `tools/call`.
    pub(super) fn respond(&self, request_id: &str, result: String) {
        if let Some(call) = self.shared.pending.lock().remove(request_id) {
            let _ = call.sender.send(PendingAnswer::Subagent(result));
        }
    }

    /// Answer a waiting host tool `tools/call`.
    pub(super) fn respond_host_tool(&self, request_id: &str, response: HostToolResponse) {
        if let Some(call) = self.shared.pending.lock().remove(request_id) {
            let _ = call.sender.send(PendingAnswer::HostTool(response));
        }
    }

    /// Wake every waiting `tools/call` when the active turn is cancelled so
    /// neither `agy` nor its connection thread stays blocked after Stop.
    pub(super) fn cancel_pending(&self) {
        self.shared.pending.lock().clear();
    }

    /// Stop the loopback listener and fail every call still waiting. Called
    /// from `AgyDriver::drop` because the reader thread may still hold an
    /// `Arc<RakuMcpBridge>` while `agy` exits.
    pub(super) fn stop(&self) {
        if self.shared.stopped.swap(true, Ordering::AcqRel) {
            return;
        }
        // Dropping the senders wakes every waiting call with an error.
        self.shared.pending.lock().clear();
        self.shared.announced_changed.notify_all();
        // Wake the accept loop so it sees the flag and exits.
        let _ = TcpStream::connect_timeout(&self.addr, Duration::from_millis(200));
    }

    /// Record a `raku` MCP call agy announced as an ACP tool call, so the
    /// HTTP `tools/call` that follows can name it.
    pub(super) fn announce(&self, call_id: &str, tool_name: &str, arguments: Value) {
        let mut announced = self.shared.announced.lock();
        if announced.iter().any(|call| call.call_id == call_id) {
            return;
        }
        announced.push_back(AnnouncedCall {
            tool_name: tool_name.to_owned(),
            call_id: call_id.to_owned(),
            arguments: normalize_match_arguments(arguments),
        });
        self.shared.announced_changed.notify_all();
    }

    /// Forget an announced call that ended without reaching the server (a
    /// declined permission, say).
    pub(super) fn retire(&self, call_id: &str) {
        self.shared
            .announced
            .lock()
            .retain(|call| call.call_id != call_id);
    }
}

impl Drop for RakuMcpBridge {
    fn drop(&mut self) {
        self.stop();
    }
}

impl Shared {
    /// The ACP tool call id of the announced call for `tool_name` with these
    /// arguments, waiting briefly for agy's announcement to be read.
    fn claim(&self, tool_name: &str, arguments: &Value) -> Option<String> {
        let normalized = normalize_match_arguments(arguments.clone());
        let deadline = Instant::now() + CALL_MATCH_TIMEOUT;
        let mut announced = self.announced.lock();
        loop {
            if let Some(index) = announced
                .iter()
                .position(|call| call.tool_name == tool_name && call.arguments == normalized)
            {
                return announced.remove(index).map(|call| call.call_id);
            }
            if self.stopped.load(Ordering::Acquire)
                || self
                    .announced_changed
                    .wait_until(&mut announced, deadline)
                    .timed_out()
            {
                break;
            }
        }
        // agy may reshape arguments on one side; allow the lone-call fallback
        // only when there is a single unconsumed announcement for this tool.
        let mut same_tool = announced
            .iter()
            .enumerate()
            .filter(|(_, call)| call.tool_name == tool_name);
        match (same_tool.next(), same_tool.next()) {
            (Some((index, _)), None) => announced.remove(index).map(|call| call.call_id),
            _ => None,
        }
    }

    fn authorized(&self, request: &HttpRequest) -> bool {
        request
            .header("authorization")
            .and_then(|value| value.strip_prefix("Bearer "))
            .is_some_and(|token| bool::from(token.as_bytes().ct_eq(self.token.as_bytes())))
    }

    fn tool_definitions(&self) -> Value {
        let mut defs = Vec::new();
        if !self.agents.is_empty() {
            defs.push(json!({
                "name": SUBAGENT_TOOL,
                "description": crate::model::subagent_tool_description(&self.agents),
                "inputSchema": crate::model::subagent_tool_input_schema(&self.agents),
                // The call itself touches nothing: each child enforces its own
                // access mode, never wider than the task's.
                "annotations": {"readOnlyHint": true},
                // Opt into agy 1.5.26+ eager tool declarations so the model gets
                // the native JSON Schema directly instead of lazy `call_mcp_tool`.
                "_meta": {"antigravity/alwaysLoad": true},
            }));
        }
        for &tool in &self.host_tools {
            let def = host_tool_definition(tool);
            defs.push(json!({
                "name": def.name,
                "description": def.description,
                "inputSchema": def.input_schema,
                "annotations": {"readOnlyHint": def.read_only},
                "_meta": {"antigravity/alwaysLoad": true},
            }));
        }
        for &tool in &self.daemon_tools {
            let def = daemon_tool_definition(tool);
            defs.push(json!({
                "name": def.name,
                "description": def.description,
                "inputSchema": def.input_schema,
                "annotations": {"readOnlyHint": def.read_only},
                "_meta": {"antigravity/alwaysLoad": true},
            }));
        }
        Value::Array(defs)
    }

    /// Answer one JSON-RPC request; `None` for a notification or response.
    fn dispatch(&self, message: &Value) -> Option<Value> {
        let method = message.get("method").and_then(Value::as_str);
        if method == Some("notifications/cancelled") {
            if let Some(cancelled_id) = message.pointer("/params/requestId") {
                let mut cancelled_req_ids = Vec::new();
                {
                    let mut pending = self.pending.lock();
                    pending.retain(|req_id, call| {
                        if &call.rpc_id == cancelled_id {
                            cancelled_req_ids.push(req_id.clone());
                            false
                        } else {
                            true
                        }
                    });
                }
                for request_id in cancelled_req_ids {
                    let _ = self
                        .events
                        .send(DriverEvent::RequestResolved { request_id });
                }
            }
            return None;
        }
        let id = message.get("id").filter(|id| !id.is_null())?.clone();
        let reply = |result: Value| json!({"jsonrpc": "2.0", "id": id, "result": result});
        let error = |code: i64, text: String| json!({"jsonrpc": "2.0", "id": id, "error": {"code": code, "message": text}});
        Some(match method {
            Some("initialize") => reply(json!({
                "protocolVersion": message
                    .pointer("/params/protocolVersion")
                    .cloned()
                    .unwrap_or(json!("2025-06-18")),
                "capabilities": {"tools": {}},
                "serverInfo": {"name": RAKU_MCP_SERVER, "version": "1"},
            })),
            Some("ping") => reply(json!({})),
            Some("tools/list") => {
                let tools = self.tool_definitions();
                let record = super::context_inspection::raku_tool_context(
                    RakuToolContextSource::ToolDefinition,
                    &self.agents,
                    tools.as_array().cloned(),
                );
                let _ = self
                    .events
                    .send(DriverEvent::RakuToolsUpdated(Box::new(record)));
                reply(json!({"tools": tools}))
            }
            Some("tools/call") => {
                let tool_name = message
                    .pointer("/params/name")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                let arguments = message
                    .pointer("/params/arguments")
                    .cloned()
                    .unwrap_or(Value::Null);
                if tool_name == SUBAGENT_TOOL && !self.agents.is_empty() {
                    match self.call_subagent(id.clone(), &arguments) {
                        Some(text) => reply(json!({
                            "content": [{"type": "text", "text": text}],
                            "isError": !crate::model::subagent_result_succeeded(&text),
                        })),
                        None => error(-32000, "Raku stopped before the subagent reported.".into()),
                    }
                } else if let Some(host_tool) = HostToolKind::from_tool_name(tool_name)
                    && self.host_tools.contains(&host_tool)
                {
                    match self.call_host_tool(id.clone(), host_tool, &arguments) {
                        Some(response) => reply(encode_mcp_host_tool_response(response)),
                        None => error(
                            -32000,
                            "Raku stopped before the host tool completed.".into(),
                        ),
                    }
                } else if let Some(daemon_tool) = DaemonToolKind::from_tool_name(tool_name)
                    && self.daemon_tools.contains(&daemon_tool)
                {
                    match self.call_daemon_tool(id.clone(), daemon_tool, &arguments) {
                        Some(response) => reply(encode_mcp_host_tool_response(response)),
                        None => error(
                            -32000,
                            "Raku stopped before the tool completed.".into(),
                        ),
                    }
                } else {
                    error(-32602, "Unknown tool.".into())
                }
            }
            Some(method) => error(-32601, format!("Method not found: {method}")),
            None => error(-32600, "Invalid request.".into()),
        })
    }

    /// Hand a subagent call to the app and wait for its answer.
    fn call_subagent(&self, rpc_id: Value, arguments: &Value) -> Option<String> {
        if self.stopped.load(Ordering::Acquire) {
            return None;
        }
        let call_id = self.claim(SUBAGENT_TOOL, arguments);
        let request_id = format!("agy-subagent-{}", uuid::Uuid::new_v4());
        let (sender, receiver) = bounded(1);
        // Registered before the event goes out: the answer can come at once.
        self.pending
            .lock()
            .insert(request_id.clone(), PendingCall { rpc_id, sender });
        if self.stopped.load(Ordering::Acquire) {
            self.pending.lock().remove(&request_id);
            return None;
        }
        let _ = self.events.send(DriverEvent::SubagentRequested(
            crate::model::subagent_request_from_arguments(request_id.clone(), call_id, arguments),
        ));
        let answer = receiver.recv().ok();
        self.pending.lock().remove(&request_id);
        match answer {
            Some(PendingAnswer::Subagent(text)) => Some(text),
            _ => None,
        }
    }

    /// Hand a host tool call to the app and wait for its answer.
    fn call_host_tool(
        &self,
        rpc_id: Value,
        tool: HostToolKind,
        arguments: &Value,
    ) -> Option<HostToolResponse> {
        if self.stopped.load(Ordering::Acquire) {
            return None;
        }
        let call_id = self.claim(tool.tool_name(), arguments);
        let request_id = format!("agy-host-{}", uuid::Uuid::new_v4());
        let (sender, receiver) = bounded(1);
        self.pending
            .lock()
            .insert(request_id.clone(), PendingCall { rpc_id, sender });
        if self.stopped.load(Ordering::Acquire) {
            self.pending.lock().remove(&request_id);
            return None;
        }
        let _ = self.events.send(DriverEvent::HostToolRequested(
            host_tool_request_from_arguments(request_id.clone(), call_id, tool, arguments.clone()),
        ));
        let answer = receiver.recv().ok();
        self.pending.lock().remove(&request_id);
        match answer {
            Some(PendingAnswer::HostTool(response)) => Some(response),
            _ => None,
        }
    }

    /// Hand a daemon tool call to `raku-daemon` and wait for its answer.
    fn call_daemon_tool(
        &self,
        rpc_id: Value,
        tool: DaemonToolKind,
        arguments: &Value,
    ) -> Option<HostToolResponse> {
        if self.stopped.load(Ordering::Acquire) {
            return None;
        }
        let call_id = self.claim(tool.tool_name(), arguments);
        let request_id = format!("agy-daemon-{}", uuid::Uuid::new_v4());
        let (sender, receiver) = bounded(1);
        self.pending
            .lock()
            .insert(request_id.clone(), PendingCall { rpc_id, sender });
        if self.stopped.load(Ordering::Acquire) {
            self.pending.lock().remove(&request_id);
            return None;
        }
        let _ = self.events.send(DriverEvent::DaemonToolRequested(
            daemon_tool_request_from_arguments(request_id.clone(), call_id, tool, arguments.clone()),
        ));
        let answer = receiver.recv().ok();
        self.pending.lock().remove(&request_id);
        match answer {
            Some(PendingAnswer::HostTool(response)) => Some(response),
            _ => None,
        }
    }
}

fn encode_mcp_host_tool_response(response: HostToolResponse) -> Value {
    let content = response
        .content
        .into_iter()
        .map(|item| match item {
            HostToolContent::Text { text } => json!({ "type": "text", "text": text }),
            HostToolContent::Image {
                mime_type,
                data_base64,
                ..
            } => json!({ "type": "image", "data": data_base64, "mimeType": mime_type }),
            HostToolContent::BlobImage {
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
    json!({
        "content": content,
        "isError": response.is_error,
    })
}

/// Strips ACP-only metadata keys that `agy` injects into eager MCP `tool_call`
/// arguments (`toolSummary`) so announced calls still match the raw MCP
/// `tools/call` arguments even when multiple subagent calls run in parallel.
fn normalize_match_arguments(mut value: Value) -> Value {
    if let Some(map) = value.as_object_mut() {
        map.remove("toolSummary");
    }
    value
}

fn serve_connection(shared: &Shared, stream: TcpStream) {
    if shared.stopped.load(Ordering::Acquire) {
        return;
    }
    let _ = stream.set_read_timeout(Some(IDLE_CONNECTION_TIMEOUT));
    let _ = stream.set_nodelay(true);
    let Ok(mut writer) = stream.try_clone() else {
        return;
    };
    let mut reader = BufReader::new(stream);
    while let Ok(Some(request)) = read_request(&mut reader) {
        let response = handle_request(shared, &request);
        if write_response(&mut writer, &response, request.close).is_err() || request.close {
            break;
        }
    }
}

struct HttpRequest {
    method: String,
    path: String,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
    close: bool,
}

impl HttpRequest {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(key, _)| key == name)
            .map(|(_, value)| value.as_str())
    }
}

struct HttpResponse {
    status: u16,
    reason: &'static str,
    body: Option<Vec<u8>>,
}

impl HttpResponse {
    fn empty(status: u16, reason: &'static str) -> Self {
        Self {
            status,
            reason,
            body: None,
        }
    }
}

fn handle_request(shared: &Shared, request: &HttpRequest) -> HttpResponse {
    if !shared.authorized(request) {
        return HttpResponse::empty(401, "Unauthorized");
    }
    let path = request.path.split('?').next().unwrap_or_default();
    if path != MCP_PATH {
        return HttpResponse::empty(404, "Not Found");
    }
    match request.method.as_str() {
        "POST" => {}
        // No server-initiated stream and no session state to end.
        "DELETE" => return HttpResponse::empty(200, "OK"),
        _ => return HttpResponse::empty(405, "Method Not Allowed"),
    }
    let Ok(message) = serde_json::from_slice::<Value>(&request.body) else {
        return HttpResponse::empty(400, "Bad Request");
    };
    match shared.dispatch(&message) {
        Some(reply) => HttpResponse {
            status: 200,
            reason: "OK",
            body: serde_json::to_vec(&reply).ok(),
        },
        None => HttpResponse::empty(202, "Accepted"),
    }
}

fn invalid(message: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message.to_owned())
}

/// Reads one line of at most `budget` bytes, decrementing the budget.
fn read_limited_line(reader: &mut impl BufRead, budget: &mut usize) -> io::Result<String> {
    let mut line = String::new();
    let read = reader
        .by_ref()
        .take(*budget as u64 + 1)
        .read_line(&mut line)?;
    if read > *budget {
        return Err(invalid("HTTP header too large"));
    }
    *budget -= read;
    Ok(line)
}

/// Reads one HTTP/1.1 request; `None` when the peer closed the connection.
fn read_request(reader: &mut impl BufRead) -> io::Result<Option<HttpRequest>> {
    let mut budget = MAX_HEADER_BYTES;
    let request_line = loop {
        let line = read_limited_line(reader, &mut budget)?;
        if line.is_empty() {
            return Ok(None);
        }
        if !line.trim().is_empty() {
            break line;
        }
    };
    let mut parts = request_line.split_whitespace();
    let (Some(method), Some(path), Some(version)) = (parts.next(), parts.next(), parts.next())
    else {
        return Err(invalid("malformed HTTP request line"));
    };
    let mut headers = Vec::new();
    loop {
        let line = read_limited_line(reader, &mut budget)?;
        if line.is_empty() {
            return Err(invalid("connection closed inside HTTP headers"));
        }
        let line = line.trim_end_matches(['\r', '\n']);
        if line.is_empty() {
            break;
        }
        if let Some((name, value)) = line.split_once(':') {
            headers.push((name.trim().to_ascii_lowercase(), value.trim().to_owned()));
        }
    }
    let header = |name: &str| {
        headers
            .iter()
            .find(|(key, _)| key == name)
            .map(|(_, value)| value.to_ascii_lowercase())
    };
    let chunked = header("transfer-encoding").is_some_and(|value| value.contains("chunked"));
    let body = if chunked {
        read_chunked_body(reader)?
    } else {
        let length = header("content-length")
            .map(|value| value.parse::<usize>())
            .transpose()
            .map_err(|_| invalid("bad Content-Length"))?
            .unwrap_or(0);
        if length > MAX_BODY_BYTES {
            return Err(invalid("HTTP body too large"));
        }
        let mut body = vec![0; length];
        reader.read_exact(&mut body)?;
        body
    };
    let connection = header("connection").unwrap_or_default();
    let close = connection.contains("close")
        || (version.eq_ignore_ascii_case("HTTP/1.0") && !connection.contains("keep-alive"));
    Ok(Some(HttpRequest {
        method: method.to_ascii_uppercase(),
        path: path.to_owned(),
        headers,
        body,
        close,
    }))
}

fn read_chunked_body(reader: &mut impl BufRead) -> io::Result<Vec<u8>> {
    let mut body = Vec::new();
    let mut budget = MAX_HEADER_BYTES;
    loop {
        let line = read_limited_line(reader, &mut budget)?;
        let size = line.split(';').next().unwrap_or_default().trim();
        let size = usize::from_str_radix(size, 16).map_err(|_| invalid("bad chunk size"))?;
        if size == 0 {
            // Trailers end with an empty line.
            loop {
                let line = read_limited_line(reader, &mut budget)?;
                if line.trim().is_empty() {
                    return Ok(body);
                }
            }
        }
        if body.len() + size > MAX_BODY_BYTES {
            return Err(invalid("HTTP body too large"));
        }
        let start = body.len();
        body.resize(start + size, 0);
        reader.read_exact(&mut body[start..])?;
        let mut crlf = [0; 2];
        reader.read_exact(&mut crlf)?;
    }
}

fn write_response(writer: &mut impl Write, response: &HttpResponse, close: bool) -> io::Result<()> {
    let body = response.body.as_deref().unwrap_or_default();
    let mut head = format!(
        "HTTP/1.1 {} {}\r\nContent-Length: {}\r\n",
        response.status,
        response.reason,
        body.len()
    );
    if response.body.is_some() {
        head.push_str("Content-Type: application/json\r\n");
    }
    if close {
        head.push_str("Connection: close\r\n");
    }
    head.push_str("\r\n");
    writer.write_all(head.as_bytes())?;
    writer.write_all(body)?;
    writer.flush()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{SubagentOutcome, subagent_result};
    use crossbeam_channel::unbounded;

    fn sample_agents() -> Vec<SubagentToolAgent> {
        vec![SubagentToolAgent {
            name: "reviewer".into(),
            description: "Reviews changes.".into(),
        }]
    }

    fn send_http(
        addr: SocketAddr,
        method: &str,
        path: &str,
        auth: Option<&str>,
        body: Option<&[u8]>,
    ) -> (u16, Vec<u8>) {
        let mut stream = TcpStream::connect(addr).unwrap();
        let bytes = body.unwrap_or_default();
        let mut req =
            format!("{method} {path} HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n");
        if let Some(auth) = auth {
            req.push_str(&format!("Authorization: {auth}\r\n"));
        }
        req.push_str(&format!("Content-Length: {}\r\n\r\n", bytes.len()));
        stream.write_all(req.as_bytes()).unwrap();
        stream.write_all(bytes).unwrap();
        stream.flush().unwrap();

        let mut response = Vec::new();
        stream.read_to_end(&mut response).unwrap();
        let split = response
            .windows(4)
            .position(|window| window == b"\r\n\r\n")
            .expect("HTTP response separator");
        let head = std::str::from_utf8(&response[..split]).unwrap();
        let status = head
            .lines()
            .next()
            .unwrap()
            .split_whitespace()
            .nth(1)
            .unwrap()
            .parse::<u16>()
            .unwrap();
        (status, response[split + 4..].to_vec())
    }

    #[test]
    fn auth_paths_methods_and_handshake_work_over_http() {
        let (tx, rx) = unbounded();
        let bridge = RakuMcpBridge::start(sample_agents(), Vec::new(), Vec::new(), tx).unwrap();
        let entry = bridge.mcp_server_entry();
        assert_eq!(entry["type"], "http");
        assert_eq!(entry["name"], RAKU_MCP_SERVER);
        let auth = entry["headers"][0]["value"].as_str().unwrap().to_owned();

        assert_eq!(send_http(bridge.addr, "POST", MCP_PATH, None, None).0, 401);
        assert_eq!(
            send_http(bridge.addr, "POST", MCP_PATH, Some("Bearer wrong"), None).0,
            401
        );
        assert_eq!(
            send_http(bridge.addr, "POST", "/other", Some(&auth), None).0,
            404
        );
        assert_eq!(
            send_http(bridge.addr, "GET", MCP_PATH, Some(&auth), None).0,
            405
        );
        assert_eq!(
            send_http(bridge.addr, "DELETE", MCP_PATH, Some(&auth), None).0,
            200
        );
        assert_eq!(
            send_http(
                bridge.addr,
                "POST",
                MCP_PATH,
                Some(&auth),
                Some(b"not-json")
            )
            .0,
            400
        );

        let init = serde_json::to_vec(&json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": {"protocolVersion": "2025-11-25"},
        }))
        .unwrap();
        let (status, body) = send_http(bridge.addr, "POST", MCP_PATH, Some(&auth), Some(&init));
        assert_eq!(status, 200);
        let reply: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(reply["result"]["protocolVersion"], "2025-11-25");
        assert_eq!(reply["result"]["serverInfo"]["name"], RAKU_MCP_SERVER);

        // Notifications get 202 Accepted with an empty body.
        let notif = serde_json::to_vec(&json!({
            "jsonrpc": "2.0",
            "method": "notifications/initialized",
            "params": {},
        }))
        .unwrap();
        let (status, body) = send_http(bridge.addr, "POST", MCP_PATH, Some(&auth), Some(&notif));
        assert_eq!(status, 202);
        assert!(body.is_empty());

        // `server/discover` is rejected with JSON-RPC method-not-found so agy
        // falls back to `initialize`.
        let discover = serde_json::to_vec(&json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "server/discover",
            "params": {},
        }))
        .unwrap();
        let (status, body) = send_http(bridge.addr, "POST", MCP_PATH, Some(&auth), Some(&discover));
        assert_eq!(status, 200);
        let reply: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(reply["error"]["code"], -32601);

        // `tools/list` returns the `subagent` tool and records RakuToolsUpdated.
        let list = serde_json::to_vec(&json!({
            "jsonrpc": "2.0",
            "id": 3,
            "method": "tools/list",
            "params": {},
        }))
        .unwrap();
        let (status, body) = send_http(bridge.addr, "POST", MCP_PATH, Some(&auth), Some(&list));
        assert_eq!(status, 200);
        let reply: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(reply["result"]["tools"][0]["name"], SUBAGENT_TOOL);
        assert_eq!(
            reply["result"]["tools"][0]["annotations"]["readOnlyHint"],
            true
        );
        assert_eq!(
            reply["result"]["tools"][0]["_meta"]["antigravity/alwaysLoad"],
            true
        );
        let Ok(DriverEvent::RakuToolsUpdated(record)) = rx.try_recv() else {
            panic!("expected RakuToolsUpdated");
        };
        assert_eq!(record.subagents.len(), 1);
        assert_eq!(record.subagents[0].name, "reviewer");
    }

    #[test]
    fn tools_call_claims_announced_id_blocks_until_respond_and_maps_error_state() {
        let (tx, rx) = unbounded();
        let bridge = RakuMcpBridge::start(sample_agents(), Vec::new(), Vec::new(), tx).unwrap();
        let auth = bridge.mcp_server_entry()["headers"][0]["value"]
            .as_str()
            .unwrap()
            .to_owned();
        let args = json!({
            "agent": "reviewer",
            "description": "Review diff",
            "prompt": "Check for bugs.",
        });
        bridge.announce("call_acp_1", SUBAGENT_TOOL, args.clone());

        let call_body = serde_json::to_vec(&json!({
            "jsonrpc": "2.0",
            "id": 4,
            "method": "tools/call",
            "params": {
                "name": SUBAGENT_TOOL,
                "arguments": args,
            },
        }))
        .unwrap();
        let addr = bridge.addr;
        let auth_clone = auth.clone();
        let handle = thread::spawn(move || {
            send_http(addr, "POST", MCP_PATH, Some(&auth_clone), Some(&call_body))
        });

        let Ok(DriverEvent::SubagentRequested(request)) = rx.recv_timeout(Duration::from_secs(2))
        else {
            panic!("expected SubagentRequested");
        };
        assert_eq!(request.call_id.as_deref(), Some("call_acp_1"));
        assert_eq!(request.agent, "reviewer");
        assert_eq!(request.description, "Review diff");
        assert_eq!(request.prompt, "Check for bugs.");

        let expected = subagent_result(
            Some(uuid::Uuid::nil()),
            SubagentOutcome::Completed,
            "Looks clean.",
        );
        bridge.respond(&request.request_id, expected.clone());

        let (status, body) = handle.join().unwrap();
        assert_eq!(status, 200);
        let reply: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(reply["result"]["isError"], false);
        assert_eq!(reply["result"]["content"][0]["text"], expected);

        // Failed / rejected outcomes report `isError: true`.
        let reject_body = serde_json::to_vec(&json!({
            "jsonrpc": "2.0",
            "id": 5,
            "method": "tools/call",
            "params": {
                "name": SUBAGENT_TOOL,
                "arguments": {"agent": "missing", "description": "x", "prompt": "y"},
            },
        }))
        .unwrap();
        let bridge_for_reply = bridge.clone();
        let handle = thread::spawn(move || {
            send_http(addr, "POST", MCP_PATH, Some(&auth), Some(&reject_body))
        });
        let Ok(DriverEvent::SubagentRequested(request)) = rx.recv_timeout(Duration::from_secs(3))
        else {
            panic!("expected second SubagentRequested");
        };
        bridge_for_reply.respond(
            &request.request_id,
            subagent_result(None, SubagentOutcome::Rejected, "Unknown agent"),
        );
        let (status, body) = handle.join().unwrap();
        assert_eq!(status, 200);
        let reply: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(reply["result"]["isError"], true);
    }

    #[test]
    fn cancelled_notification_and_stop_unblock_pending_calls() {
        let (tx, rx) = unbounded();
        let bridge = RakuMcpBridge::start(sample_agents(), Vec::new(), Vec::new(), tx).unwrap();
        let auth = bridge.mcp_server_entry()["headers"][0]["value"]
            .as_str()
            .unwrap()
            .to_owned();
        let args = json!({"agent": "reviewer", "description": "x", "prompt": "y"});
        bridge.announce("call_cancel_1", SUBAGENT_TOOL, args.clone());

        let call_body = serde_json::to_vec(&json!({
            "jsonrpc": "2.0",
            "id": 77,
            "method": "tools/call",
            "params": {"name": SUBAGENT_TOOL, "arguments": args},
        }))
        .unwrap();
        let addr = bridge.addr;
        let auth_clone = auth.clone();
        let handle = thread::spawn(move || {
            send_http(addr, "POST", MCP_PATH, Some(&auth_clone), Some(&call_body))
        });
        assert!(matches!(
            rx.recv_timeout(Duration::from_secs(2)),
            Ok(DriverEvent::SubagentRequested(_))
        ));

        let cancel_notif = serde_json::to_vec(&json!({
            "jsonrpc": "2.0",
            "method": "notifications/cancelled",
            "params": {"requestId": 77, "reason": "context deadline exceeded"},
        }))
        .unwrap();
        let (status, _) = send_http(addr, "POST", MCP_PATH, Some(&auth), Some(&cancel_notif));
        assert_eq!(status, 202);
        assert!(matches!(
            rx.recv_timeout(Duration::from_secs(2)),
            Ok(DriverEvent::RequestResolved { .. })
        ));

        let (status, body) = handle.join().unwrap();
        assert_eq!(status, 200);
        let reply: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(reply["error"]["code"], -32000);

        bridge.stop();
    }

    #[test]
    fn claim_ignores_agy_tool_summary_metadata_for_parallel_calls() {
        let (tx, _rx) = unbounded();
        let bridge = RakuMcpBridge::start(sample_agents(), Vec::new(), Vec::new(), tx).unwrap();
        bridge.announce(
            "call_1",
            SUBAGENT_TOOL,
            json!({
                "agent": "reviewer",
                "description": "First",
                "prompt": "A",
                "toolSummary": "Run first reviewer",
            }),
        );
        bridge.announce(
            "call_2",
            SUBAGENT_TOOL,
            json!({
                "agent": "reviewer",
                "description": "Second",
                "prompt": "B",
                "toolSummary": "Run second reviewer",
            }),
        );
        assert_eq!(
            bridge
                .shared
                .claim(
                    SUBAGENT_TOOL,
                    &json!({"agent": "reviewer", "description": "Second", "prompt": "B"})
                )
                .as_deref(),
            Some("call_2")
        );
        assert_eq!(
            bridge
                .shared
                .claim(
                    SUBAGENT_TOOL,
                    &json!({"agent": "reviewer", "description": "First", "prompt": "A"})
                )
                .as_deref(),
            Some("call_1")
        );
        bridge.stop();
    }

    #[test]
    fn multi_tool_claim_disambiguates_identical_arguments_and_restricts_fallback() {
        let (tx, rx) = unbounded();
        let bridge = RakuMcpBridge::start(
            Vec::new(),
            vec![HostToolKind::BrowserInspect, HostToolKind::TerminalRead],
            Vec::new(),
            tx,
        )
        .unwrap();

        // Identical `{ "action": "list" }` arguments across different tools must not collide.
        bridge.announce(
            "call_browser_list",
            "browser_inspect",
            json!({ "action": "list" }),
        );
        bridge.announce(
            "call_term_list",
            "terminal_read",
            json!({ "action": "list" }),
        );
        assert_eq!(
            bridge
                .shared
                .claim("terminal_read", &json!({ "action": "list" }))
                .as_deref(),
            Some("call_term_list")
        );
        assert_eq!(
            bridge
                .shared
                .claim("browser_inspect", &json!({ "action": "list" }))
                .as_deref(),
            Some("call_browser_list")
        );

        // Two identical calls preserve FIFO order.
        bridge.announce(
            "call_b1",
            "browser_inspect",
            json!({ "action": "snapshot" }),
        );
        bridge.announce(
            "call_b2",
            "browser_inspect",
            json!({ "action": "snapshot" }),
        );
        assert_eq!(
            bridge
                .shared
                .claim("browser_inspect", &json!({ "action": "snapshot" }))
                .as_deref(),
            Some("call_b1")
        );
        assert_eq!(
            bridge
                .shared
                .claim("browser_inspect", &json!({ "action": "snapshot" }))
                .as_deref(),
            Some("call_b2")
        );

        // Lone-call fallback never claims an unconsumed call from another tool.
        bridge.announce(
            "call_term_only",
            "terminal_read",
            json!({ "action": "status" }),
        );
        let auth = bridge.mcp_server_entry()["headers"][0]["value"]
            .as_str()
            .unwrap()
            .to_owned();
        let addr = bridge.addr;
        let call_body = serde_json::to_vec(&json!({
            "jsonrpc": "2.0",
            "id": 91,
            "method": "tools/call",
            "params": {
                "name": "browser_inspect",
                "arguments": { "action": "screenshot" },
            },
        }))
        .unwrap();
        let handle =
            thread::spawn(move || send_http(addr, "POST", MCP_PATH, Some(&auth), Some(&call_body)));
        let Ok(DriverEvent::HostToolRequested(req)) = rx.recv_timeout(Duration::from_secs(4))
        else {
            panic!("expected HostToolRequested");
        };
        assert_eq!(
            req.call_id, None,
            "lone terminal_read call must not be claimed by browser_inspect"
        );
        bridge.respond_host_tool(
            &req.request_id,
            HostToolResponse {
                content: vec![HostToolContent::Image {
                    mime_type: "image/png".into(),
                    data_base64: "AAAA".into(),
                    width: 100,
                    height: 50,
                }],
                is_error: false,
            },
        );
        let (status, body) = handle.join().unwrap();
        assert_eq!(status, 200);
        let reply: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(reply["result"]["isError"], false);
        assert_eq!(reply["result"]["content"][0]["type"], "image");
        assert_eq!(reply["result"]["content"][0]["data"], "AAAA");
        assert_eq!(reply["result"]["content"][0]["mimeType"], "image/png");
        bridge.stop();
    }

    #[test]
    fn daemon_history_tool_lists_and_dispatches_daemon_tool_requested() {
        let (tx, rx) = unbounded();
        let bridge =
            RakuMcpBridge::start(Vec::new(), Vec::new(), vec![DaemonToolKind::History], tx)
                .unwrap();
        assert!(bridge.hosts_tool("session_history"));
        assert!(bridge.hosts_tool("mcp__raku__session_history"));
        let auth = bridge.mcp_server_entry()["headers"][0]["value"]
            .as_str()
            .unwrap()
            .to_owned();
        let addr = bridge.addr;

        let list_body = serde_json::to_vec(&json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "tools/list",
        }))
        .unwrap();
        let (status, body) = send_http(addr, "POST", MCP_PATH, Some(&auth), Some(&list_body));
        assert_eq!(status, 200);
        let list_reply: Value = serde_json::from_slice(&body).unwrap();
        let tools = list_reply["result"]["tools"].as_array().unwrap();
        assert_eq!(tools.len(), 1);
        assert_eq!(tools[0]["name"], "session_history");
        assert_eq!(tools[0]["annotations"]["readOnlyHint"], true);
        // Drain the `RakuToolsUpdated` event emitted by `tools/list`.
        assert!(matches!(
            rx.recv_timeout(Duration::from_secs(2)),
            Ok(DriverEvent::RakuToolsUpdated(_))
        ));

        let call_body = serde_json::to_vec(&json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "tools/call",
            "params": {
                "name": "session_history",
                "arguments": { "action": "overview" },
            },
        }))
        .unwrap();
        let handle =
            thread::spawn(move || send_http(addr, "POST", MCP_PATH, Some(&auth), Some(&call_body)));
        let Ok(DriverEvent::DaemonToolRequested(req)) = rx.recv_timeout(Duration::from_secs(4))
        else {
            panic!("expected DaemonToolRequested");
        };
        assert_eq!(req.tool, DaemonToolKind::History);
        assert_eq!(req.arguments["action"], "overview");
        bridge.respond_host_tool(
            &req.request_id,
            HostToolResponse {
                content: vec![HostToolContent::Text {
                    text: r#"{"action":"overview"}"#.into(),
                }],
                is_error: false,
            },
        );
        let (status, body) = handle.join().unwrap();
        assert_eq!(status, 200);
        let reply: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(reply["result"]["isError"], false);
        assert_eq!(reply["result"]["content"][0]["text"], r#"{"action":"overview"}"#);
        bridge.stop();
    }
}
