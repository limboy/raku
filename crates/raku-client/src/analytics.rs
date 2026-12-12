//! Privacy-conscious product analytics for release builds.
//!
//! Event creation is a bounded `try_send` on the UI thread. A dedicated worker
//! owns both TLS state and a single Umami session over minimal HTTP/1.1, so
//! networking, TLS, and response-cache bookkeeping never enter a frame path.
//! Events deliberately contain no prompts, project names or paths, provider
//! output, or provider-account identity. A random installation-scoped ID keeps
//! aggregate sessions coherent across launches.

use std::net::{TcpStream, ToSocketAddrs};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, SyncSender, sync_channel};
use std::time::Duration;

use rustls::pki_types::ServerName;
use rustls::{ClientConfig, ClientConnection, RootCertStore, StreamOwned};
use serde_json::{Value, json};
use url::Url;
use uuid::Uuid;

const EVENT_QUEUE_CAPACITY: usize = 128;
const REQUEST_TIMEOUT: Duration = Duration::from_secs(5);
const MAX_RESPONSE_BYTES: usize = 64 * 1024;

pub struct AnalyticsConfig {
    pub app_version: &'static str,
    pub endpoint: Option<&'static str>,
    pub website_id: Option<&'static str>,
    pub language: &'static str,
    pub distinct_id: Uuid,
    pub sharing_enabled: bool,
}

/// A cheap handle to the background analytics worker.
#[derive(Clone)]
pub struct Analytics {
    events: SyncSender<Event>,
    enabled: Arc<AtomicBool>,
    #[cfg(test)]
    available: bool,
}

impl Analytics {
    /// Starts analytics only for release builds with configuration embedded
    /// at compile time. Any build can opt out with
    /// `RAKU_DISABLE_ANALYTICS=1`.
    pub fn new(config: AnalyticsConfig) -> Self {
        let (events, receiver) = sync_channel(EVENT_QUEUE_CAPACITY);
        let available = analytics_available(config.endpoint, config.website_id);
        let enabled = Arc::new(AtomicBool::new(available && config.sharing_enabled));
        if available && config.sharing_enabled {
            let Some(endpoint) = config.endpoint else {
                drop(receiver);
                return Self {
                    events,
                    enabled,
                    #[cfg(test)]
                    available,
                };
            };
            let Some(website_id) = config.website_id else {
                drop(receiver);
                return Self {
                    events,
                    enabled,
                    #[cfg(test)]
                    available,
                };
            };
            // If the thread cannot be created, its captured receiver is
            // dropped and future `try_send`s simply observe disconnection.
            // Analytics is never allowed to affect app startup or actions.
            let worker_enabled = Arc::clone(&enabled);
            let app_version = config.app_version;
            let language = config.language;
            let distinct_id = config.distinct_id;
            let _ = std::thread::Builder::new()
                .name("raku-analytics".into())
                .spawn(move || {
                    run(
                        receiver,
                        app_version,
                        endpoint,
                        website_id,
                        language,
                        distinct_id,
                        worker_enabled,
                    )
                });
        } else {
            drop(receiver);
        }
        Self {
            events,
            enabled,
            #[cfg(test)]
            available,
        }
    }

    /// Enqueues an event without waiting for queue space or network I/O.
    pub fn track(&self, event: Event) {
        if !self.enabled.load(Ordering::Acquire) {
            return;
        }
        let _ = self.events.try_send(event);
    }

    /// Applies the user's persisted sharing preference. The worker also checks
    /// this flag before sending, so disabling drops events already queued.
    #[cfg(test)]
    pub fn set_enabled(&self, enabled: bool) {
        self.enabled
            .store(self.available && enabled, Ordering::Release);
    }
}

/// The deliberately small product vocabulary sent to Umami.
pub enum Event {
    AppLaunched {
        task_count: usize,
        project_count: usize,
    },
    ProjectAdded,
    RightPanelOpened,
    TurnSubmitted {
        provider: &'static str,
        model: String,
        turn_number: usize,
        workspace: &'static str,
        projectless: bool,
        attachment_count: usize,
        has_input: bool,
    },
    TurnFinished {
        provider: &'static str,
        turn_number: usize,
        outcome: TurnOutcome,
        duration_seconds: u64,
    },
    PermissionResponded {
        provider: &'static str,
        kind: &'static str,
        decision: &'static str,
    },
    ConversationRolledBack {
        provider: &'static str,
        turns: usize,
    },
    ResponseForked {
        provider: &'static str,
        turn_number: usize,
    },
}

#[derive(Clone, Copy)]
pub enum TurnOutcome {
    Completed,
    Failed,
    Cancelled,
    ProcessExited,
    StartFailed,
    PreparationFailed,
}

impl TurnOutcome {
    fn id(self) -> &'static str {
        match self {
            Self::Completed => "completed",
            Self::Failed => "failed",
            Self::Cancelled => "cancelled",
            Self::ProcessExited => "process_exited",
            Self::StartFailed => "start_failed",
            Self::PreparationFailed => "preparation_failed",
        }
    }
}

impl Event {
    fn into_track(self, app_version: &str) -> (&'static str, Value) {
        let (name, mut data) = match self {
            Self::AppLaunched {
                task_count,
                project_count,
            } => (
                "app.launched",
                json!({
                    "taskCount": task_count,
                    "projectCount": project_count,
                }),
            ),
            Self::ProjectAdded => ("project.added", json!({})),
            Self::RightPanelOpened => ("right_panel.opened", json!({})),
            Self::TurnSubmitted {
                provider,
                model,
                turn_number,
                workspace,
                projectless,
                attachment_count,
                has_input,
            } => (
                "provider.turn.sent",
                json!({
                    "provider": provider,
                    "model": model,
                    "turnNumber": turn_number,
                    "workspace": workspace,
                    "projectless": projectless,
                    "attachmentCount": attachment_count,
                    "hasInput": has_input,
                }),
            ),
            Self::TurnFinished {
                provider,
                turn_number,
                outcome,
                duration_seconds,
            } => (
                "provider.turn.finished",
                json!({
                    "provider": provider,
                    "turnNumber": turn_number,
                    "outcome": outcome.id(),
                    "durationSeconds": duration_seconds,
                }),
            ),
            Self::PermissionResponded {
                provider,
                kind,
                decision,
            } => (
                "provider.request.responded",
                json!({
                    "provider": provider,
                    "kind": kind,
                    "decision": decision,
                }),
            ),
            Self::ConversationRolledBack { provider, turns } => (
                "provider.conversation.rolled_back",
                json!({
                    "provider": provider,
                    "turns": turns,
                }),
            ),
            Self::ResponseForked {
                provider,
                turn_number,
            } => (
                "provider.response.forked",
                json!({
                    "provider": provider,
                    "turnNumber": turn_number,
                }),
            ),
        };

        let properties = data
            .as_object_mut()
            .expect("analytics event data is always an object");
        properties.insert("clientType".into(), json!("desktop"));
        properties.insert("version".into(), json!(app_version));
        properties.insert("platform".into(), json!(std::env::consts::OS));
        properties.insert("arch".into(), json!(std::env::consts::ARCH));
        properties.insert(
            "build".into(),
            json!(if cfg!(debug_assertions) {
                "debug"
            } else {
                "release"
            }),
        );
        (name, data)
    }
}

fn analytics_available(endpoint: Option<&str>, website_id: Option<&str>) -> bool {
    !cfg!(debug_assertions)
        && !env_flag("RAKU_DISABLE_ANALYTICS")
        && endpoint.is_some_and(|value| !value.trim().is_empty())
        && website_id.is_some_and(|value| !value.trim().is_empty())
}

fn env_flag(name: &str) -> bool {
    std::env::var(name).is_ok_and(|value| {
        matches!(
            value.trim().to_ascii_lowercase().as_str(),
            "1" | "true" | "yes" | "on"
        )
    })
}

fn derive_send_url(instance_url: &str) -> Option<Url> {
    let mut url = Url::parse(instance_url.trim()).ok()?;
    if !matches!(url.scheme(), "http" | "https") {
        return None;
    }
    if url.query().is_some() || url.fragment().is_some() || url.cannot_be_a_base() {
        return None;
    }
    url.host_str()?;
    let segments: Vec<String> = url
        .path_segments()?
        .filter(|segment| !segment.is_empty())
        .map(ToOwned::to_owned)
        .collect();
    if segments.last().map(String::as_str) == Some("send") {
        return Some(url);
    }
    let extra = if segments.last().map(String::as_str) == Some("api") {
        &["send"][..]
    } else {
        &["api", "send"][..]
    };
    url.path_segments_mut().ok()?.pop_if_empty().extend(extra);
    Some(url)
}

fn build_tls_config() -> Option<Arc<ClientConfig>> {
    let mut roots = RootCertStore::empty();
    for cert in rustls_native_certs::load_native_certs().certs {
        let _ = roots.add(cert);
    }
    if roots.is_empty() {
        return None;
    }
    let config = ClientConfig::builder_with_provider(Arc::new(
        rustls::crypto::aws_lc_rs::default_provider(),
    ))
    .with_safe_default_protocol_versions()
    .ok()?
    .with_root_certificates(roots)
    .with_no_client_auth();
    Some(Arc::new(config))
}

fn run(
    receiver: Receiver<Event>,
    app_version: &'static str,
    endpoint: &'static str,
    website_id: &'static str,
    language: &'static str,
    distinct_id: Uuid,
    enabled: Arc<AtomicBool>,
) {
    let Some(send_url) = derive_send_url(endpoint) else {
        return;
    };
    let Ok(website_id) = Uuid::parse_str(website_id.trim()) else {
        return;
    };
    let tls_config = if send_url.scheme() == "https" {
        let Some(config) = build_tls_config() else {
            return;
        };
        Some(config)
    } else {
        None
    };

    let website_id = website_id.to_string();
    let distinct_id = distinct_id.to_string();
    let user_agent = format!(
        "Raku/{app_version} ({}; {})",
        std::env::consts::OS,
        std::env::consts::ARCH
    );
    let mut cache: Option<String> = None;

    while let Ok(event) = receiver.recv() {
        if !enabled.load(Ordering::Acquire) {
            continue;
        }
        let (name, data) = event.into_track(app_version);
        let Ok(body) = serde_json::to_vec(&json!({
            "type": "event",
            "payload": {
                "website": website_id,
                "hostname": "waku.sh",
                "url": "/desktop",
                "title": "Raku",
                "language": language,
                "os": std::env::consts::OS,
                "device": "desktop",
                "id": distinct_id,
                "name": name,
                "data": data,
            }
        })) else {
            continue;
        };
        // A failed analytics request is intentionally terminal only for this
        // event. The next product action gets an independent best-effort send.
        if let Some(next_cache) = send_event(
            &send_url,
            tls_config.as_ref(),
            &user_agent,
            &website_id,
            cache.as_deref(),
            &body,
        ) {
            cache = next_cache;
        }
    }
}

fn send_event(
    send_url: &Url,
    tls_config: Option<&Arc<ClientConfig>>,
    user_agent: &str,
    website_id: &str,
    cache: Option<&str>,
    body: &[u8],
) -> Option<Option<String>> {
    let host = send_url.host_str()?;
    let port = send_url.port_or_known_default()?;
    let connect_host = host.trim_start_matches('[').trim_end_matches(']');
    let stream = connect_with_timeout(connect_host, port, REQUEST_TIMEOUT)?;
    let _ = stream.set_read_timeout(Some(REQUEST_TIMEOUT));
    let _ = stream.set_write_timeout(Some(REQUEST_TIMEOUT));

    let host_header = match send_url.port() {
        Some(explicit_port) => format!("{host}:{explicit_port}"),
        None => host.to_owned(),
    };
    let mut request = format!(
        "POST {} HTTP/1.1\r\n\
         Host: {host_header}\r\n\
         User-Agent: {user_agent}\r\n\
         Content-Type: application/json\r\n\
         Content-Length: {}\r\n\
         x-umami-website-id: {website_id}\r\n\
         x-umami-hostname: waku.sh\r\n",
        send_url.path(),
        body.len(),
    );
    if let Some(cache) = cache.filter(|value| !value.contains(['\r', '\n'])) {
        request.push_str(&format!("x-umami-cache: {cache}\r\n"));
    }
    request.push_str("Connection: close\r\n\r\n");

    let response_bytes = if send_url.scheme() == "https" {
        let tls_config = Arc::clone(tls_config?);
        let server_name = ServerName::try_from(connect_host.to_owned()).ok()?;
        let connection = ClientConnection::new(tls_config, server_name).ok()?;
        let mut tls_stream = StreamOwned::new(connection, stream);
        write_and_read_response(&mut tls_stream, request.as_bytes(), body)?
    } else {
        let mut stream = stream;
        write_and_read_response(&mut stream, request.as_bytes(), body)?
    };

    parse_track_response(&response_bytes)
}

fn connect_with_timeout(host: &str, port: u16, timeout: Duration) -> Option<TcpStream> {
    let addrs = (host, port).to_socket_addrs().ok()?;
    for addr in addrs {
        if let Ok(stream) = TcpStream::connect_timeout(&addr, timeout) {
            return Some(stream);
        }
    }
    None
}

fn write_and_read_response(
    stream: &mut (impl std::io::Read + std::io::Write),
    headers: &[u8],
    body: &[u8],
) -> Option<Vec<u8>> {
    stream.write_all(headers).ok()?;
    stream.write_all(body).ok()?;
    stream.flush().ok()?;

    let mut response = Vec::with_capacity(1024);
    let mut buf = [0u8; 4096];
    while response.len() < MAX_RESPONSE_BYTES {
        match stream.read(&mut buf) {
            Ok(0) => break,
            Ok(read) => {
                let remaining = MAX_RESPONSE_BYTES - response.len();
                response.extend_from_slice(&buf[..read.min(remaining)]);
                if response_complete(&response) {
                    break;
                }
            }
            Err(error)
                if matches!(
                    error.kind(),
                    std::io::ErrorKind::Interrupted
                ) => {}
            // Some TLS servers close without close_notify; if we already got
            // a complete HTTP response, parsing it will succeed.
            Err(_) => break,
        }
    }
    Some(response)
}

fn response_complete(raw: &[u8]) -> bool {
    let Some(header_end) = raw.windows(4).position(|window| window == b"\r\n\r\n") else {
        return false;
    };
    let Ok(head) = std::str::from_utf8(&raw[..header_end]) else {
        return false;
    };
    let body = &raw[header_end + 4..];
    let mut is_chunked = false;
    let mut content_length = None;
    for line in head.split("\r\n").skip(1) {
        let Some((name, value)) = line.split_once(':') else {
            continue;
        };
        let value = value.trim();
        if name.eq_ignore_ascii_case("transfer-encoding")
            && value.to_ascii_lowercase().contains("chunked")
        {
            is_chunked = true;
        } else if name.eq_ignore_ascii_case("content-length") {
            content_length = value.parse::<usize>().ok();
        }
    }
    if is_chunked {
        decode_chunked(body).is_some()
    } else if let Some(len) = content_length {
        body.len() >= len
    } else {
        false
    }
}

fn parse_track_response(raw: &[u8]) -> Option<Option<String>> {
    let header_end = raw.windows(4).position(|window| window == b"\r\n\r\n")?;
    let head = std::str::from_utf8(&raw[..header_end]).ok()?;
    let mut lines = head.split("\r\n");
    let status_line = lines.next()?;
    let status_code: u16 = status_line.split_whitespace().nth(1)?.parse().ok()?;
    if !(200..300).contains(&status_code) {
        return None;
    }

    let mut is_chunked = false;
    let mut content_length: Option<usize> = None;
    for line in lines {
        let Some((name, value)) = line.split_once(':') else {
            continue;
        };
        let value = value.trim();
        if name.eq_ignore_ascii_case("transfer-encoding")
            && value.to_ascii_lowercase().contains("chunked")
        {
            is_chunked = true;
        } else if name.eq_ignore_ascii_case("content-length") {
            content_length = value.parse::<usize>().ok();
        }
    }

    let body_raw = &raw[header_end + 4..];
    let body = if is_chunked {
        decode_chunked(body_raw)?
    } else if let Some(len) = content_length {
        body_raw.get(..len)?.to_vec()
    } else {
        body_raw.to_vec()
    };

    if body.is_empty() {
        return Some(None);
    }
    let parsed: Value = serde_json::from_slice(&body).ok()?;
    let cache = parsed
        .get("cache")
        .and_then(Value::as_str)
        .map(ToOwned::to_owned);
    Some(cache)
}

fn decode_chunked(mut data: &[u8]) -> Option<Vec<u8>> {
    let mut out = Vec::new();
    loop {
        let line_end = data.windows(2).position(|window| window == b"\r\n")?;
        let size_line = std::str::from_utf8(&data[..line_end]).ok()?;
        let size_hex = size_line.split(';').next()?.trim();
        let size = usize::from_str_radix(size_hex, 16).ok()?;
        data = &data[line_end + 2..];
        if size == 0 {
            return Some(out);
        }
        let chunk = data.get(..size)?;
        out.extend_from_slice(chunk);
        data = data.get(size + 2..)?;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufRead as _, BufReader, Read as _, Write as _};
    use std::net::TcpListener;

    #[cfg(debug_assertions)]
    #[test]
    fn debug_builds_never_enable_analytics() {
        assert!(!analytics_available(
            Some("https://example.com"),
            Some("00000000-0000-0000-0000-000000000000")
        ));
    }

    #[test]
    fn sharing_preference_gates_events_before_the_queue() {
        let (events, receiver) = sync_channel(1);
        let analytics = Analytics {
            events,
            enabled: Arc::new(AtomicBool::new(false)),
            available: true,
        };

        analytics.track(Event::ProjectAdded);
        assert!(receiver.try_recv().is_err());

        analytics.set_enabled(true);
        analytics.track(Event::ProjectAdded);
        assert!(receiver.try_recv().is_ok());

        analytics.set_enabled(false);
        analytics.track(Event::ProjectAdded);
        assert!(receiver.try_recv().is_err());
    }

    #[test]
    fn turn_events_expose_only_coarse_product_metadata() {
        let (name, data) = Event::TurnSubmitted {
            provider: "codex",
            model: "gpt-5".into(),
            turn_number: 2,
            workspace: "worktree",
            projectless: false,
            attachment_count: 1,
            has_input: true,
        }
        .into_track("3.3.0");

        assert_eq!(name, "provider.turn.sent");
        assert_eq!(data["provider"], "codex");
        assert_eq!(data["model"], "gpt-5");
        assert_eq!(data["workspace"], "worktree");
        assert_eq!(data["clientType"], "desktop");
        assert_eq!(data["version"], "3.3.0");
        assert!(data.get("prompt").is_none());
        assert!(data.get("project_path").is_none());
        assert!(data.get("user_id").is_none());
    }

    #[test]
    fn derives_send_endpoints_from_supported_inputs() {
        for (input, expected) in [
            ("https://example.com", "https://example.com/api/send"),
            (
                "https://example.com/umami/",
                "https://example.com/umami/api/send",
            ),
            ("https://example.com/api", "https://example.com/api/send"),
            (
                "https://example.com/api/send",
                "https://example.com/api/send",
            ),
        ] {
            assert_eq!(derive_send_url(input).unwrap().as_str(), expected);
        }
        for invalid in [
            "file:///tmp/umami",
            "https://example.com?foo=bar",
            "https://example.com#frag",
        ] {
            assert!(derive_send_url(invalid).is_none(), "{invalid}");
        }
    }

    #[test]
    fn posts_umami_payload_and_reuses_chunked_cache_token() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let website_id = Uuid::new_v4().to_string();
        let distinct_id = Uuid::new_v4();

        let server = std::thread::spawn(move || {
            let mut captured = Vec::new();
            for index in 0..2 {
                let (mut socket, _) = listener.accept().unwrap();
                let mut reader = BufReader::new(socket.try_clone().unwrap());
                let mut request_line = String::new();
                reader.read_line(&mut request_line).unwrap();
                let mut headers = std::collections::HashMap::new();
                loop {
                    let mut line = String::new();
                    reader.read_line(&mut line).unwrap();
                    let trimmed = line.trim_end_matches(['\r', '\n']);
                    if trimmed.is_empty() {
                        break;
                    }
                    if let Some((k, v)) = trimmed.split_once(':') {
                        headers.insert(k.to_ascii_lowercase(), v.trim().to_owned());
                    }
                }
                let content_len: usize = headers["content-length"].parse().unwrap();
                let mut body = vec![0u8; content_len];
                reader.read_exact(&mut body).unwrap();
                let json_body: Value = serde_json::from_slice(&body).unwrap();
                captured.push((request_line, headers, json_body));

                let response_json = if index == 0 {
                    r#"{"cache":"cached-session-1","sessionId":"s1","visitId":"v1"}"#
                } else {
                    r#"{"sessionId":"s1","visitId":"v1"}"#
                };
                let chunk = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n{:x}\r\n{}\r\n0\r\n\r\n",
                    response_json.len(),
                    response_json
                );
                socket.write_all(chunk.as_bytes()).unwrap();
            }
            captured
        });

        let send_url = derive_send_url(&format!("http://{addr}")).unwrap();
        let user_agent = "Raku/3.3.0 (macos; aarch64)";
        let (name1, data1) = Event::AppLaunched {
            task_count: 3,
            project_count: 2,
        }
        .into_track("3.3.0");
        let body1 = serde_json::to_vec(&json!({
            "type": "event",
            "payload": {
                "website": website_id,
                "hostname": "waku.sh",
                "url": "/desktop",
                "title": "Raku",
                "language": "en",
                "os": std::env::consts::OS,
                "device": "desktop",
                "id": distinct_id.to_string(),
                "name": name1,
                "data": data1,
            }
        }))
        .unwrap();
        let cache = send_event(&send_url, None, user_agent, &website_id, None, &body1).unwrap();
        assert_eq!(cache.as_deref(), Some("cached-session-1"));

        let (name2, data2) = Event::ProjectAdded.into_track("3.3.0");
        let body2 = serde_json::to_vec(&json!({
            "type": "event",
            "payload": {
                "website": website_id,
                "hostname": "waku.sh",
                "url": "/desktop",
                "title": "Raku",
                "language": "en",
                "os": std::env::consts::OS,
                "device": "desktop",
                "id": distinct_id.to_string(),
                "name": name2,
                "data": data2,
            }
        }))
        .unwrap();
        let next_cache = send_event(
            &send_url,
            None,
            user_agent,
            &website_id,
            cache.as_deref(),
            &body2,
        )
        .unwrap();
        assert_eq!(next_cache, None);

        let captured = server.join().unwrap();
        assert_eq!(captured[0].0, "POST /api/send HTTP/1.1\r\n");
        assert_eq!(captured[0].1["x-umami-website-id"], website_id);
        assert_eq!(captured[0].1["x-umami-hostname"], "waku.sh");
        assert_eq!(captured[0].1["user-agent"], user_agent);
        assert_eq!(captured[0].1["content-type"], "application/json");
        assert!(!captured[0].1.contains_key("x-umami-cache"));
        assert_eq!(captured[0].2["type"], "event");
        assert_eq!(captured[0].2["payload"]["name"], "app.launched");
        assert_eq!(captured[0].2["payload"]["data"]["version"], "3.3.0");
        assert_eq!(captured[1].1["x-umami-cache"], "cached-session-1");
        assert_eq!(captured[1].2["payload"]["name"], "project.added");
    }
}
