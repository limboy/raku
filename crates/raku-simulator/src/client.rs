//! Raku's end of the XPC connection to the simulator service.

use std::collections::{HashMap, VecDeque};
use std::sync::Arc;
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use objc2_foundation::NSBundle;
use parking_lot::Mutex;
use raku_simulator_service::xpc::{Connection, Incoming, Surface};
use raku_simulator_service::{Event, Request, SERVICE_SUFFIX};

const CRASH_WINDOW: Duration = Duration::from_secs(60);
const CRASH_LIMIT: usize = 3;

pub enum Update {
    Event(Event, Option<Surface>),
    /// The service died or could not start. Attach again to recover.
    Disconnected {
        may_retry: bool,
    },
}

type Handler = Arc<dyn Fn(Update) + Send + Sync>;

#[derive(Default)]
struct State {
    connection: Option<Arc<Connection>>,
    generation: u64,
    handlers: HashMap<u64, Handler>,
    next_id: u64,
    crashes: VecDeque<Instant>,
}

/// One connection serves every simulator tab.
pub struct Client {
    state: Mutex<State>,
}

pub fn shared() -> &'static Client {
    static CLIENT: OnceLock<Client> = OnceLock::new();
    CLIENT.get_or_init(|| Client {
        state: Mutex::default(),
    })
}

impl Client {
    /// Starts receiving a booted device's screen. `handler` runs on a
    /// background queue.
    pub fn attach(
        &'static self,
        udid: &str,
        developer_dir: &str,
        handler: impl Fn(Update) + Send + Sync + 'static,
    ) -> Attachment {
        let id = {
            let mut state = self.state.lock();
            state.next_id += 1;
            let id = state.next_id;
            state.handlers.insert(id, Arc::new(handler));
            id
        };
        self.send(&Request::Attach {
            attachment: id,
            udid: udid.to_owned(),
            developer_dir: developer_dir.to_owned(),
        });
        Attachment { client: self, id }
    }

    fn send(&'static self, request: &Request) {
        let Ok(json) = serde_json::to_string(request) else {
            return;
        };
        if let Some(connection) = self.connection() {
            connection.send(&json, None);
        } else {
            self.disconnected(None, false);
        }
    }

    fn connection(&'static self) -> Option<Arc<Connection>> {
        let mut state = self.state.lock();
        if let Some(connection) = &state.connection {
            return Some(connection.clone());
        }
        // Debug and release builds each talk to their own bundled service.
        let app = NSBundle::mainBundle().bundleIdentifier()?.to_string();
        state.generation += 1;
        let generation = state.generation;
        let connection = Arc::new(Connection::to_service(
            &format!("{app}{SERVICE_SUFFIX}"),
            move |incoming| self.receive(generation, incoming),
        ));
        state.connection = Some(connection.clone());
        Some(connection)
    }

    fn receive(&'static self, generation: u64, incoming: Incoming) {
        match incoming {
            Incoming::Message { json, surface } => {
                let Ok(event) = serde_json::from_str::<Event>(&json) else {
                    return;
                };
                // Look the handler up at delivery so events for a closed
                // attachment are dropped.
                let handler = event
                    .attachment()
                    .and_then(|id| self.state.lock().handlers.get(&id).cloned());
                if let Some(handler) = handler {
                    handler(Update::Event(event, surface));
                }
            }
            Incoming::Interrupted => self.disconnected(Some(generation), true),
            Incoming::Invalid => self.disconnected(Some(generation), false),
        }
    }

    fn disconnected(&'static self, generation: Option<u64>, crashed: bool) {
        let (handlers, may_retry, _connection) = {
            let mut state = self.state.lock();
            if generation.is_some_and(|generation| generation != state.generation) {
                return;
            }
            let may_retry = crashed && record_crash(&mut state.crashes, Instant::now());
            let handlers: Vec<_> = state.handlers.drain().map(|(_, handler)| handler).collect();
            // Dropped after the lock: cancelling must not re-enter it.
            (handlers, may_retry, state.connection.take())
        };
        for handler in handlers {
            handler(Update::Disconnected { may_retry });
        }
    }
}

/// Whether to reconnect without asking: not after three crashes in a minute.
fn record_crash(crashes: &mut VecDeque<Instant>, now: Instant) -> bool {
    while crashes
        .front()
        .is_some_and(|crash| now.duration_since(*crash) > CRASH_WINDOW)
    {
        crashes.pop_front();
    }
    crashes.push_back(now);
    crashes.len() < CRASH_LIMIT
}

/// A device's screen and input. Dropping it detaches.
pub struct Attachment {
    client: &'static Client,
    id: u64,
}

impl Attachment {
    pub fn id(&self) -> u64 {
        self.id
    }

    /// Sends `request` for this attachment.
    pub fn send(&self, request: impl FnOnce(u64) -> Request) {
        if self.client.state.lock().handlers.contains_key(&self.id) {
            self.client.send(&request(self.id));
        }
    }
}

impl Drop for Attachment {
    fn drop(&mut self) {
        let attached = self.client.state.lock().handlers.remove(&self.id);
        if attached.is_some() {
            self.client.send(&Request::Detach {
                attachment: self.id,
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_third_crash_within_a_minute_stops_automatic_retries() {
        let mut crashes = VecDeque::new();
        let start = Instant::now();
        assert!(record_crash(&mut crashes, start));
        assert!(record_crash(&mut crashes, start + Duration::from_secs(5)));
        assert!(!record_crash(&mut crashes, start + Duration::from_secs(10)));
        assert!(record_crash(&mut crashes, start + Duration::from_secs(200)));
    }
}
