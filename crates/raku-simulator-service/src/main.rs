//! XPC service that owns Apple's private simulator frameworks.

mod dtuhid;
mod frameworks;
mod session;
mod snapshot;

use std::sync::{Arc, OnceLock, mpsc};

use raku_simulator_service::xpc::{Connection, Incoming, PendingPeer, Surface, run_service};
use raku_simulator_service::{Event, Request};

/// Sends events to the app. Cheap to clone into framework callbacks.
#[derive(Clone)]
pub struct Peer(Arc<OnceLock<Connection>>);

impl Peer {
    pub fn send(&self, event: &Event) {
        self.send_with_surface(event, None);
    }

    pub fn send_with_surface(&self, event: &Event, surface: Option<&Surface>) {
        if let Ok(json) = serde_json::to_string(event) {
            // Requests can arrive just before `accept` stores the connection.
            self.0.wait().send(&json, surface);
        }
    }
}

fn accept(pending: PendingPeer) {
    let peer = Peer(Arc::new(OnceLock::new()));
    // Attaching talks to CoreSimulator and may block, so requests run in
    // order on their own thread instead of on the XPC queue.
    let (requests, inbox) = mpsc::channel::<Request>();
    let requests = parking_lot::Mutex::new(Some(requests));
    let worker_peer = peer.clone();
    std::thread::spawn(move || {
        let mut session = session::Session::new(worker_peer);
        while let Ok(request) = inbox.recv() {
            objc2::rc::autoreleasepool(|_| session.handle(request));
        }
    });
    let connection = pending.start(move |incoming| match incoming {
        Incoming::Message { json, .. } => {
            if let Ok(request) = serde_json::from_str(&json)
                && let Some(requests) = requests.lock().as_ref()
            {
                let _ = requests.send(request);
            }
        }
        // Raku quit or closed the connection. Dropping the sender ends the
        // worker, which detaches everything.
        Incoming::Interrupted | Incoming::Invalid => {
            requests.lock().take();
        }
    });
    let _ = peer.0.set(connection);
}

fn main() {
    run_service(accept)
}
