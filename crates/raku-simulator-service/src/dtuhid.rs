//! Input through `dtuhidd`, the daemon Xcode 27 runs inside each simulator.
//!
//! The daemon takes input over from the legacy Indigo services: the first
//! client to reach it makes iOS disconnect them, and they do not reliably come
//! back when that client leaves. Indigo events are then accepted and dropped
//! without an error, so Raku has to be a client of the daemon too.
//!
//! The message format follows `FBSimulatorControl` in facebook/idb (MIT).

use std::ffi::{CStr, c_char, c_void};
use std::ptr::{null, null_mut};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use block2::{Block, RcBlock};
use objc2::rc::Retained;
use objc2::runtime::AnyObject;
use objc2_foundation::NSString;
use raku_simulator_service::TouchPhase;

use crate::frameworks::{pointer, responds, send};

const INPUT_SERVICE: &CStr = c"com.apple.coredevice.feature.remote.hid.digitizer";
const KEYBOARD_SERVICE: &CStr = c"com.apple.coredevice.feature.remote.universalhidservice";
/// Names Raku's keyboard to the daemon. Its own keyboard is 0x200.
const KEYBOARD_ID: u64 = 0x252;
/// A report ID, one bit for each key usage, and a byte of state left at zero.
const KEYBOARD_REPORT_LEN: usize = 31;
const KEYBOARD_USAGES: std::ops::RangeInclusive<u32> = 0x04..=0xe7;
/// How long the daemon gets to start. launchd drops messages to one that
/// cannot run, so silence is the only sign of that.
const START_TIMEOUT: Duration = Duration::from_secs(4);
/// How long iOS takes to open a new keyboard after the daemon has created it.
/// Keys sent sooner arrive all at once, which loses Shift and ⌘.
const KEYBOARD_OPEN: Duration = Duration::from_millis(200);
const STATE_DOWN: u64 = 1;
const STATE_UP: u64 = 2;

type XpcObject = *mut c_void;
type EndpointFromPort = unsafe extern "C" fn(port: u32, u64, u64) -> XpcObject;
type EnableSimToHost = unsafe extern "C" fn(connection: XpcObject);

unsafe extern "C" {
    static _xpc_type_error: c_void;

    fn xpc_connection_create_from_endpoint(endpoint: XpcObject) -> XpcObject;
    fn xpc_connection_set_event_handler(connection: XpcObject, handler: &Block<dyn Fn(XpcObject)>);
    fn xpc_connection_resume(connection: XpcObject);
    fn xpc_connection_cancel(connection: XpcObject);
    fn xpc_connection_send_message(connection: XpcObject, message: XpcObject);
    fn xpc_connection_send_message_with_reply(
        connection: XpcObject,
        message: XpcObject,
        queue: *mut c_void,
        handler: &Block<dyn Fn(XpcObject)>,
    );
    fn xpc_connection_send_barrier(connection: XpcObject, barrier: &Block<dyn Fn()>);
    fn xpc_dictionary_create(
        keys: *const *const c_char,
        values: *const XpcObject,
        count: usize,
    ) -> XpcObject;
    fn xpc_dictionary_set_string(object: XpcObject, key: *const c_char, value: *const c_char);
    fn xpc_dictionary_set_bool(object: XpcObject, key: *const c_char, value: bool);
    fn xpc_dictionary_set_uint64(object: XpcObject, key: *const c_char, value: u64);
    fn xpc_dictionary_set_double(object: XpcObject, key: *const c_char, value: f64);
    fn xpc_dictionary_set_value(object: XpcObject, key: *const c_char, value: XpcObject);
    fn xpc_dictionary_set_int64(object: XpcObject, key: *const c_char, value: i64);
    fn xpc_dictionary_set_data(
        object: XpcObject,
        key: *const c_char,
        bytes: *const c_void,
        length: usize,
    );
    fn xpc_array_create(objects: *const XpcObject, count: usize) -> XpcObject;
    fn xpc_get_type(object: XpcObject) -> *const c_void;
    fn xpc_release(object: XpcObject);
}

/// An owned XPC dictionary.
struct Dictionary(XpcObject);

impl Dictionary {
    fn new() -> Self {
        Self(unsafe { xpc_dictionary_create(null(), null(), 0) })
    }

    fn string(self, key: &CStr, value: &CStr) -> Self {
        unsafe { xpc_dictionary_set_string(self.0, key.as_ptr(), value.as_ptr()) };
        self
    }

    fn bool(self, key: &CStr, value: bool) -> Self {
        unsafe { xpc_dictionary_set_bool(self.0, key.as_ptr(), value) };
        self
    }

    fn uint(self, key: &CStr, value: u64) -> Self {
        unsafe { xpc_dictionary_set_uint64(self.0, key.as_ptr(), value) };
        self
    }

    fn double(self, key: &CStr, value: f64) -> Self {
        unsafe { xpc_dictionary_set_double(self.0, key.as_ptr(), value) };
        self
    }

    fn int(self, key: &CStr, value: i64) -> Self {
        unsafe { xpc_dictionary_set_int64(self.0, key.as_ptr(), value) };
        self
    }

    fn data(self, key: &CStr, value: &[u8]) -> Self {
        unsafe {
            xpc_dictionary_set_data(self.0, key.as_ptr(), value.as_ptr().cast(), value.len());
        }
        self
    }

    /// Stores `value` as the only element of an array.
    fn array_of(self, key: &CStr, value: Self) -> Self {
        unsafe {
            let array = xpc_array_create(&value.0, 1);
            xpc_dictionary_set_value(self.0, key.as_ptr(), array);
            xpc_release(array);
        }
        self
    }

    fn dictionary(self, key: &CStr, value: Self) -> Self {
        unsafe { xpc_dictionary_set_value(self.0, key.as_ptr(), value.0) };
        self
    }
}

impl Drop for Dictionary {
    fn drop(&mut self) {
        unsafe { xpc_release(self.0) };
    }
}

#[derive(Default)]
struct Health {
    /// The daemon replied, so it is running.
    answered: AtomicBool,
    /// The daemon went away, and with it whatever was pressed.
    failed: AtomicBool,
}

/// A connection to one of the daemon's services, closed when dropped.
struct Link {
    connection: XpcObject,
    health: Arc<Health>,
    opened: Instant,
}

impl Link {
    /// Connects and sends `hello`, whose reply shows that the daemon runs. Does
    /// not wait for it: messages sent meanwhile are delivered once it does.
    /// Returns `None` if the simulator does not offer the service.
    fn open(device: &Retained<AnyObject>, service: &CStr, hello: Dictionary) -> Option<Self> {
        unsafe {
            let endpoint_from_port: EndpointFromPort =
                std::mem::transmute(symbol(c"xpc_endpoint_create_mach_port_4sim")?);
            let enable_sim_to_host: EnableSimToHost =
                std::mem::transmute(symbol(c"xpc_connection_enable_sim2host_4sim")?);
            if !responds(device, c"lookup:error:") {
                return None;
            }
            let service = NSString::from_str(service.to_str().ok()?);
            let mut error: *mut AnyObject = null_mut();
            let port = send!(
                u32,
                pointer(device),
                c"lookup:error:",
                *const NSString = &*service,
                *mut *mut AnyObject = &mut error,
            );
            if port == 0 {
                return None;
            }
            // The endpoint takes over the port.
            let endpoint = endpoint_from_port(port, 0, 0);
            if endpoint.is_null() {
                return None;
            }
            let connection = xpc_connection_create_from_endpoint(endpoint);
            xpc_release(endpoint);
            if connection.is_null() {
                return None;
            }
            // Without this the daemon sees the connection but no messages.
            enable_sim_to_host(connection);

            let health = Arc::new(Health::default());
            let events = health.clone();
            let handler = RcBlock::new(move |object: XpcObject| {
                if is_error(object) {
                    events.failed.store(true, Ordering::Release);
                }
            });
            xpc_connection_set_event_handler(connection, &handler);
            xpc_connection_resume(connection);

            let replies = health.clone();
            let reply = RcBlock::new(move |object: XpcObject| {
                let result = if is_error(object) {
                    &replies.failed
                } else {
                    &replies.answered
                };
                result.store(true, Ordering::Release);
            });
            xpc_connection_send_message_with_reply(connection, hello.0, null_mut(), &reply);
            Some(Self {
                connection,
                health,
                opened: Instant::now(),
            })
        }
    }

    fn is_usable(&self) -> bool {
        !self.health.failed.load(Ordering::Acquire)
            && (self.health.answered.load(Ordering::Acquire)
                || self.opened.elapsed() < START_TIMEOUT)
    }

    /// Waits for the reply to `hello`, up to a second.
    fn wait(&self) {
        while !self.health.answered.load(Ordering::Acquire)
            && !self.health.failed.load(Ordering::Acquire)
            && self.opened.elapsed() < Duration::from_secs(1)
        {
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    fn send(&self, message: &Dictionary) {
        unsafe { xpc_connection_send_message(self.connection, message.0) };
    }
}

impl Drop for Link {
    fn drop(&mut self) {
        // Cancelling discards unsent messages, such as the final release.
        let connection = self.connection;
        let close = RcBlock::new(move || unsafe {
            xpc_connection_cancel(connection);
            xpc_release(connection);
        });
        unsafe { xpc_connection_send_barrier(connection, &close) };
    }
}

/// Touches, buttons, and keys for one simulator.
pub struct Daemon {
    input: Link,
    keyboard: Option<Keyboard>,
}

impl Daemon {
    /// Returns `None` if the simulator does not offer the daemon.
    pub fn connect(device: &Retained<AnyObject>) -> Option<Self> {
        // Usage 0 presses nothing.
        let hello = envelope(c"IndigoKeyboardButtonEvent", key_event(0, false), true);
        Some(Self {
            input: Link::open(device, INPUT_SERVICE, hello)?,
            keyboard: None,
        })
    }

    /// Whether events still arrive. Connect again before the next press if not.
    pub fn is_usable(&self) -> bool {
        self.input.is_usable()
    }

    pub fn touch(&self, phase: TouchPhase, first: (f64, f64), second: Option<(f64, f64)>) {
        self.send(c"IndigoDigitizerEvent", touch_event(phase, first, second));
    }

    pub fn button(&self, usage_page: u32, usage: u32, down: bool) {
        let event = key_event(usage, down).uint(c"usagePage", usage_page.into());
        self.send(c"IndigoButtonEvent", event);
    }

    /// Plugs in a hardware keyboard for the keys that follow, and waits until it
    /// works. iOS treats the daemon's own keyboard as an on-screen one, and asks
    /// for permission whenever ⌘V on it pastes.
    pub fn plug_in_keyboard(&mut self, device: &Retained<AnyObject>) {
        if self
            .keyboard
            .as_ref()
            .is_none_or(|keyboard| !keyboard.link.is_usable())
        {
            self.keyboard = Keyboard::plug_in(device);
        }
    }

    pub fn unplug_keyboard(&mut self) {
        self.keyboard = None;
    }

    pub fn key(&mut self, usage: u32, down: bool) {
        match &mut self.keyboard {
            Some(keyboard) => keyboard.key(usage, down),
            None => self.send(c"IndigoKeyboardButtonEvent", key_event(usage, down)),
        }
    }

    fn send(&self, message_type: &CStr, payload: Dictionary) {
        self.input.send(&envelope(message_type, payload, false));
    }
}

/// A hardware keyboard that stays plugged in until dropped.
struct Keyboard {
    link: Link,
    report: [u8; KEYBOARD_REPORT_LEN],
}

impl Keyboard {
    fn plug_in(device: &Retained<AnyObject>) -> Option<Self> {
        let int = |value| Dictionary::new().int(c"int", value);
        let text = |value| Dictionary::new().string(c"string", value);
        let usage = Dictionary::new()
            .dictionary(c"DeviceUsagePage", int(1))
            .dictionary(c"DeviceUsage", int(6));
        let properties = Dictionary::new()
            .dictionary(c"_ServiceID", Dictionary::new().uint(c"uint", KEYBOARD_ID))
            .dictionary(c"Product", text(c"Raku keyboard"))
            .dictionary(c"Transport", text(c"CoreDevice"))
            .dictionary(c"DeviceTypeHint", text(c"Keyboard"))
            .dictionary(c"PrimaryUsagePage", int(1))
            .dictionary(c"PrimaryUsage", int(6))
            .dictionary(
                c"DeviceUsagePairs",
                Dictionary::new()
                    .array_of(c"array", Dictionary::new().dictionary(c"dictionary", usage)),
            );
        let create = Dictionary::new().dictionary(
            c"_0",
            Dictionary::new().dictionary(c"_CoreDevice_codablePropertyStorage", properties),
        );
        let hello = keyboard_request(c"createService", create);
        let link = Link::open(device, KEYBOARD_SERVICE, hello)?;
        link.wait();
        std::thread::sleep(KEYBOARD_OPEN);
        Some(Self {
            link,
            report: empty_report(),
        })
    }

    fn key(&mut self, usage: u32, down: bool) {
        if !set_key(&mut self.report, usage, down) {
            return;
        }
        let send = Dictionary::new()
            .data(c"_0", &self.report)
            .uint(c"_1", KEYBOARD_ID);
        self.link.send(&keyboard_request(c"send", send));
    }
}

fn keyboard_request(name: &CStr, arguments: Dictionary) -> Dictionary {
    Dictionary::new()
        .bool(c"isBarrier", false)
        .dictionary(c"payload", Dictionary::new().dictionary(name, arguments))
}

fn empty_report() -> [u8; KEYBOARD_REPORT_LEN] {
    let mut report = [0; KEYBOARD_REPORT_LEN];
    report[0] = 1;
    report
}

/// Marks a key held or released. Returns `false` for one the report cannot
/// carry.
fn set_key(report: &mut [u8; KEYBOARD_REPORT_LEN], usage: u32, down: bool) -> bool {
    if !KEYBOARD_USAGES.contains(&usage) {
        return false;
    }
    let byte = &mut report[1 + usage as usize / 8];
    let bit = 1 << (usage % 8);
    if down {
        *byte |= bit;
    } else {
        *byte &= !bit;
    }
    true
}

fn envelope(message_type: &CStr, payload: Dictionary, wants_reply: bool) -> Dictionary {
    Dictionary::new()
        .string(c"messageType", message_type)
        .string(c"featureIdentifier", INPUT_SERVICE)
        .bool(c"isBarrier", wants_reply)
        .dictionary(c"payload", payload)
}

fn touch_event(phase: TouchPhase, first: (f64, f64), second: Option<(f64, f64)>) -> Dictionary {
    let point = |(x, y)| Dictionary::new().double(c"x", x).double(c"y", y);
    let event = Dictionary::new()
        .dictionary(c"pointOne", point(first))
        .uint(
            c"eventType",
            match phase {
                TouchPhase::Down => 0,
                TouchPhase::Move => 1,
                TouchPhase::Up => 2,
            },
        )
        .uint(c"edge", 0)
        .uint(c"target", 0);
    match second {
        Some(second) => event.dictionary(c"pointTwo", point(second)),
        None => event,
    }
}

fn key_event(usage: u32, down: bool) -> Dictionary {
    Dictionary::new()
        .uint(c"usageCode", usage.into())
        .uint(c"state", if down { STATE_DOWN } else { STATE_UP })
}

unsafe fn is_error(object: XpcObject) -> bool {
    unsafe { std::ptr::eq(xpc_get_type(object), &raw const _xpc_type_error) }
}

fn symbol(name: &CStr) -> Option<*mut c_void> {
    let address = unsafe { libc::dlsym(libc::RTLD_DEFAULT, name.as_ptr()) };
    (!address.is_null()).then_some(address)
}

#[cfg(test)]
mod tests {
    use super::*;

    unsafe extern "C" {
        fn xpc_dictionary_get_uint64(object: XpcObject, key: *const c_char) -> u64;
        fn xpc_dictionary_get_double(object: XpcObject, key: *const c_char) -> f64;
        fn xpc_dictionary_get_value(object: XpcObject, key: *const c_char) -> XpcObject;
    }

    /// The daemon drops a client whose message it cannot decode.
    #[test]
    fn touches_are_encoded_the_way_the_daemon_decodes_them() {
        for (phase, raw) in [
            (TouchPhase::Down, 0),
            (TouchPhase::Move, 1),
            (TouchPhase::Up, 2),
        ] {
            let message = envelope(
                c"IndigoDigitizerEvent",
                touch_event(phase, (0.25, 0.75), None),
                false,
            );
            unsafe {
                let payload = xpc_dictionary_get_value(message.0, c"payload".as_ptr());
                assert_eq!(
                    xpc_dictionary_get_uint64(payload, c"eventType".as_ptr()),
                    raw
                );
                let point = xpc_dictionary_get_value(payload, c"pointOne".as_ptr());
                assert_eq!(xpc_dictionary_get_double(point, c"x".as_ptr()), 0.25);
                assert_eq!(xpc_dictionary_get_double(point, c"y".as_ptr()), 0.75);
                // One finger leaves the second out rather than sending a null.
                assert!(xpc_dictionary_get_value(payload, c"pointTwo".as_ptr()).is_null());
            }
        }
    }

    #[test]
    fn key_states_start_at_one() {
        for (down, raw) in [(true, 1), (false, 2)] {
            let event = key_event(4, down);
            unsafe {
                assert_eq!(xpc_dictionary_get_uint64(event.0, c"state".as_ptr()), raw);
                assert_eq!(xpc_dictionary_get_uint64(event.0, c"usageCode".as_ptr()), 4);
            }
        }
    }

    #[test]
    fn keyboard_reports_hold_every_pressed_key() {
        const LEFT_COMMAND: u32 = 0xe3;
        const V: u32 = 0x19;
        let mut report = empty_report();
        assert!(set_key(&mut report, LEFT_COMMAND, true));
        assert!(set_key(&mut report, V, true));
        assert_eq!((report[29], report[4]), (0b1000, 0b10));
        assert!(set_key(&mut report, V, false));
        assert!(set_key(&mut report, LEFT_COMMAND, false));
        assert_eq!(report, empty_report());
        assert!(!set_key(&mut report, 0xe8, true));
    }
}
