//! The small part of C `libxpc` Raku needs: JSON messages that may carry an
//! IOSurface.

use std::ffi::{CStr, CString, c_char, c_void};
use std::ptr::{NonNull, null, null_mut};

use block2::{Block, RcBlock};

type XpcObject = *mut c_void;
type DispatchQueue = *mut c_void;

#[repr(C)]
struct XpcType {
    _private: [u8; 0],
}

const JSON_KEY: &CStr = c"json";
const SURFACE_KEY: &CStr = c"surface";

unsafe extern "C" {
    static _xpc_type_dictionary: XpcType;
    static _xpc_error_connection_interrupted: c_void;

    fn xpc_connection_create(name: *const c_char, queue: DispatchQueue) -> XpcObject;
    fn xpc_connection_set_event_handler(connection: XpcObject, handler: &Block<dyn Fn(XpcObject)>);
    fn xpc_connection_set_target_queue(connection: XpcObject, queue: DispatchQueue);
    fn xpc_connection_resume(connection: XpcObject);
    fn xpc_connection_cancel(connection: XpcObject);
    fn xpc_connection_send_message(connection: XpcObject, message: XpcObject);
    fn xpc_dictionary_create(
        keys: *const *const c_char,
        values: *const XpcObject,
        count: usize,
    ) -> XpcObject;
    fn xpc_dictionary_set_string(object: XpcObject, key: *const c_char, value: *const c_char);
    fn xpc_dictionary_get_string(object: XpcObject, key: *const c_char) -> *const c_char;
    fn xpc_dictionary_set_value(object: XpcObject, key: *const c_char, value: XpcObject);
    fn xpc_dictionary_get_value(object: XpcObject, key: *const c_char) -> XpcObject;
    fn xpc_get_type(object: XpcObject) -> *const XpcType;
    fn xpc_retain(object: XpcObject) -> XpcObject;
    fn xpc_release(object: XpcObject);
    fn xpc_main(handler: extern "C" fn(XpcObject)) -> !;

    fn dispatch_queue_create(label: *const c_char, attributes: *const c_void) -> DispatchQueue;
    fn dispatch_release(object: DispatchQueue);
}

#[link(name = "IOSurface", kind = "framework")]
unsafe extern "C" {
    fn IOSurfaceCreateXPCObject(surface: *const c_void) -> XpcObject;
    fn IOSurfaceLookupFromXPCObject(object: XpcObject) -> *mut c_void;
    fn IOSurfaceGetWidth(surface: *const c_void) -> usize;
    fn IOSurfaceGetHeight(surface: *const c_void) -> usize;
}

#[link(name = "CoreFoundation", kind = "framework")]
unsafe extern "C" {
    fn CFRetain(object: *const c_void) -> *const c_void;
    fn CFRelease(object: *const c_void);
}

/// A retained IOSurface.
pub struct Surface(NonNull<c_void>);

// IOSurface objects are documented as thread-safe.
unsafe impl Send for Surface {}
unsafe impl Sync for Surface {}

impl Surface {
    /// Retains `surface`.
    ///
    /// # Safety
    /// `surface` must be null or a valid `IOSurfaceRef`.
    pub unsafe fn retain(surface: *mut c_void) -> Option<Self> {
        let surface = NonNull::new(surface)?;
        unsafe { CFRetain(surface.as_ptr()) };
        Some(Self(surface))
    }

    pub fn as_ptr(&self) -> *mut c_void {
        self.0.as_ptr()
    }

    pub fn width(&self) -> usize {
        unsafe { IOSurfaceGetWidth(self.as_ptr()) }
    }

    pub fn height(&self) -> usize {
        unsafe { IOSurfaceGetHeight(self.as_ptr()) }
    }
}

impl Clone for Surface {
    fn clone(&self) -> Self {
        unsafe { CFRetain(self.as_ptr()) };
        Self(self.0)
    }
}

impl Drop for Surface {
    fn drop(&mut self) {
        unsafe { CFRelease(self.as_ptr()) };
    }
}

pub enum Incoming {
    Message {
        json: String,
        surface: Option<Surface>,
    },
    /// The service died. The connection may be used again, which restarts it.
    Interrupted,
    /// The connection is finished.
    Invalid,
}

/// An XPC connection, cancelled when dropped. Handlers run on a private
/// serial queue.
pub struct Connection(XpcObject);

unsafe impl Send for Connection {}
unsafe impl Sync for Connection {}

impl Connection {
    /// Connects to a service bundled inside the running app.
    pub fn to_service(name: &str, handler: impl Fn(Incoming) + Send + Sync + 'static) -> Self {
        let name = CString::new(name.replace('\0', "")).unwrap_or_default();
        let raw = unsafe { xpc_connection_create(name.as_ptr(), null_mut()) };
        unsafe { Self::start(raw, handler) }
    }

    /// Takes over a connection handed to the service's `xpc_main` handler.
    unsafe fn from_peer(
        raw: XpcObject,
        handler: impl Fn(Incoming) + Send + Sync + 'static,
    ) -> Self {
        unsafe { Self::start(xpc_retain(raw), handler) }
    }

    unsafe fn start(raw: XpcObject, handler: impl Fn(Incoming) + Send + Sync + 'static) -> Self {
        let block = RcBlock::new(move |object: XpcObject| handler(unsafe { decode(object) }));
        unsafe {
            let queue = dispatch_queue_create(c"sh.raku.simulator.xpc".as_ptr(), null());
            xpc_connection_set_target_queue(raw, queue);
            // The connection retains its target queue.
            dispatch_release(queue);
            xpc_connection_set_event_handler(raw, &block);
            xpc_connection_resume(raw);
        }
        Self(raw)
    }

    pub fn send(&self, json: &str, surface: Option<&Surface>) {
        let Ok(json) = CString::new(json) else {
            return;
        };
        unsafe {
            let message = xpc_dictionary_create(null(), null(), 0);
            xpc_dictionary_set_string(message, JSON_KEY.as_ptr(), json.as_ptr());
            if let Some(surface) = surface {
                let object = IOSurfaceCreateXPCObject(surface.as_ptr());
                if !object.is_null() {
                    xpc_dictionary_set_value(message, SURFACE_KEY.as_ptr(), object);
                    xpc_release(object);
                }
            }
            xpc_connection_send_message(self.0, message);
            xpc_release(message);
        }
    }
}

impl Drop for Connection {
    fn drop(&mut self) {
        unsafe {
            xpc_connection_cancel(self.0);
            xpc_release(self.0);
        }
    }
}

unsafe fn decode(object: XpcObject) -> Incoming {
    unsafe {
        if !std::ptr::eq(xpc_get_type(object), &raw const _xpc_type_dictionary) {
            return if std::ptr::eq(object, &raw const _xpc_error_connection_interrupted) {
                Incoming::Interrupted
            } else {
                Incoming::Invalid
            };
        }
        let json = xpc_dictionary_get_string(object, JSON_KEY.as_ptr());
        let json = if json.is_null() {
            String::new()
        } else {
            CStr::from_ptr(json).to_string_lossy().into_owned()
        };
        let surface = xpc_dictionary_get_value(object, SURFACE_KEY.as_ptr());
        let surface = if surface.is_null() {
            None
        } else {
            // The lookup returns an owned reference.
            NonNull::new(IOSurfaceLookupFromXPCObject(surface)).map(Surface)
        };
        Incoming::Message { json, surface }
    }
}

/// Starts a connection for a newly accepted peer.
pub type AcceptHandler = fn(PendingPeer);

/// A peer that has connected but is not receiving messages yet.
pub struct PendingPeer(XpcObject);

impl PendingPeer {
    pub fn start(self, handler: impl Fn(Incoming) + Send + Sync + 'static) -> Connection {
        unsafe { Connection::from_peer(self.0, handler) }
    }
}

static ACCEPT: std::sync::OnceLock<AcceptHandler> = std::sync::OnceLock::new();

/// Runs the service's main loop. Never returns.
pub fn run_service(accept: AcceptHandler) -> ! {
    extern "C" fn accept_peer(raw: XpcObject) {
        if let Some(accept) = ACCEPT.get() {
            accept(PendingPeer(raw));
        }
    }
    let _ = ACCEPT.set(accept);
    unsafe { xpc_main(accept_peer) }
}
