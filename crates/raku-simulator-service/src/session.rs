//! One app connection and the devices it is attached to.

use std::collections::{HashMap, HashSet};
use std::ffi::c_void;
use std::ptr::null_mut;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use block2::{Block, ManualBlockEncoding, RcBlock};
use objc2::rc::Retained;
use objc2::runtime::AnyObject;
use objc2_core_foundation::{CGPoint, CGSize};
use objc2_foundation::{NSString, NSUUID};
use parking_lot::Mutex;
use raku_simulator_service::xpc::Surface;
use raku_simulator_service::{ErrorCode, Event, HardwareButton, Orientation, Request, TouchPhase};

use crate::Peer;
use crate::frameworks::{
    Frameworks, IndigoMessage, ServiceError, array, catching, describe, pointer, responds, retain,
    send, string,
};
use crate::snapshot;

/// `SimDeviceState`.
const STATE_BOOTED: usize = 3;
/// Indigo routing target for the main touchscreen.
const TOUCH_TARGET: u32 = 0x32;
/// Indigo routing target for hardware buttons.
const BUTTON_TARGET: u32 = 0x33;
const HOME_BUTTON: u32 = 0;
const DIRECTION_DOWN: u32 = 1;
const DIRECTION_UP: u32 = 2;

/// An object CoreSimulator allows on any thread.
pub struct Shared(pub Retained<AnyObject>);
unsafe impl Send for Shared {}
unsafe impl Sync for Shared {}

pub struct Session {
    peer: Peer,
    attachments: HashMap<u64, Attachment>,
}

impl Session {
    pub fn new(peer: Peer) -> Self {
        Self {
            peer,
            attachments: HashMap::new(),
        }
    }

    pub fn handle(&mut self, request: Request) {
        let (attachment, snapshot_request) = match &request {
            Request::Probe { .. } => (None, None),
            Request::Snapshot {
                attachment,
                request,
                ..
            } => (Some(*attachment), Some(*request)),
            Request::Attach { attachment, .. }
            | Request::Detach { attachment }
            | Request::Stream { attachment, .. }
            | Request::Touch { attachment, .. }
            | Request::Key { attachment, .. }
            | Request::Button { attachment, .. } => (Some(*attachment), None),
        };
        if let Err(error) = catching(ErrorCode::Input, || self.try_handle(request)) {
            let restart = error.code == ErrorCode::XcodeChanged;
            self.peer.send(&Event::Error {
                attachment,
                request: snapshot_request,
                code: error.code,
                message: error.message,
            });
            if restart {
                // Give XPC a moment to deliver the reason, then start over.
                std::thread::sleep(std::time::Duration::from_millis(100));
                std::process::exit(0);
            }
        }
    }

    fn try_handle(&mut self, request: Request) -> Result<(), ServiceError> {
        match request {
            Request::Probe { developer_dir } => {
                Frameworks::load(&developer_dir)?;
                self.peer.send(&Event::Ready);
            }
            Request::Attach {
                attachment,
                udid,
                developer_dir,
            } => {
                self.attachments.remove(&attachment);
                let attached =
                    Attachment::new(attachment, &udid, &developer_dir, self.peer.clone())?;
                self.attachments.insert(attachment, attached);
            }
            Request::Detach { attachment } => {
                self.attachments.remove(&attachment);
            }
            Request::Stream {
                attachment,
                enabled,
            } => {
                if let Some(attached) = self.attachments.get_mut(&attachment) {
                    attached.set_streaming(enabled);
                }
            }
            Request::Touch {
                attachment,
                phase,
                x,
                y,
            } => {
                if let Some(attached) = self.attachments.get_mut(&attachment) {
                    attached.touch(phase, x, y);
                }
            }
            Request::Key {
                attachment,
                usage,
                down,
            } => {
                if let Some(attached) = self.attachments.get_mut(&attachment) {
                    attached.key(usage, down);
                }
            }
            Request::Button {
                attachment,
                button: HardwareButton::Home,
                down,
            } => {
                if let Some(attached) = self.attachments.get_mut(&attachment) {
                    attached.home(down);
                }
            }
            Request::Snapshot {
                attachment,
                request,
                max_nodes,
            } => {
                let attached = self.attachments.get(&attachment).ok_or_else(|| {
                    ServiceError::new(ErrorCode::DeviceNotBooted, "The simulator is not attached")
                })?;
                // Reading a large tree takes a while; keep input responsive.
                let device = Shared(attached.device.clone());
                let udid = attached.udid.clone();
                let peer = self.peer.clone();
                std::thread::spawn(move || {
                    let captured = catching(ErrorCode::Snapshot, || {
                        snapshot::capture(device, &udid, max_nodes)
                    });
                    let event = match captured {
                        Ok((nodes, truncated)) => Event::Snapshot {
                            attachment,
                            request,
                            nodes,
                            truncated,
                        },
                        Err(error) => Event::Error {
                            attachment: Some(attachment),
                            request: Some(request),
                            code: error.code,
                            message: error.message,
                        },
                    };
                    peer.send(&event);
                });
            }
        }
        Ok(())
    }
}

// CoreSimulator forwards these callbacks through a proxy that reads their
// signatures, which must match the `SimScreen` protocol exactly.

struct FrameEncoding;
unsafe impl ManualBlockEncoding for FrameEncoding {
    type Arguments = ();
    type Return = ();
    const ENCODING_CSTR: &'static std::ffi::CStr = c"v8@?0";
}

struct SurfacesEncoding;
unsafe impl ManualBlockEncoding for SurfacesEncoding {
    type Arguments = (*mut AnyObject, *mut AnyObject);
    type Return = ();
    const ENCODING_CSTR: &'static std::ffi::CStr = c"v24@?0@\"IOSurface\"8@\"IOSurface\"16";
}

struct PropertiesEncoding;
unsafe impl ManualBlockEncoding for PropertiesEncoding {
    type Arguments = (*mut AnyObject,);
    type Return = ();
    const ENCODING_CSTR: &'static std::ffi::CStr = c"v16@?0@\"<SimScreenProperties>\"8";
}

/// What framework callbacks need. They run on CoreSimulator's queues.
struct Screen {
    attachment: u64,
    descriptor: Shared,
    scale: f64,
    peer: Peer,
    /// Whether the app wants to hear about each frame.
    streaming: AtomicBool,
    published: Mutex<Published>,
}

#[derive(Default)]
struct Published {
    surface: Option<Surface>,
    orientation: Option<Orientation>,
}

impl Screen {
    fn current_surface(&self) -> Option<Surface> {
        let descriptor = pointer(&self.descriptor.0);
        unsafe {
            // The masked surface already has the device's rounded corners.
            let masked = if responds(&self.descriptor.0, c"maskedFramebufferSurface") {
                send!(*mut c_void, descriptor, c"maskedFramebufferSurface")
            } else {
                null_mut()
            };
            let surface = if masked.is_null() {
                send!(*mut c_void, descriptor, c"framebufferSurface")
            } else {
                masked
            };
            Surface::retain(surface)
        }
    }

    // Callbacks run concurrently. Reading under the lock keeps a slow one from
    // sending an older value last.

    fn publish_surface(&self) {
        let mut published = self.published.lock();
        let Some(surface) = self.current_surface() else {
            return;
        };
        self.peer.send_with_surface(
            &Event::Surface {
                attachment: self.attachment,
                width: surface.width(),
                height: surface.height(),
                scale: self.scale,
            },
            Some(&surface),
        );
        published.surface = Some(surface);
    }

    fn publish_orientation(&self) {
        let mut published = self.published.lock();
        let orientation = unsafe {
            let properties = send!(
                *mut AnyObject,
                pointer(&self.descriptor.0),
                c"screenProperties"
            );
            if properties.is_null() {
                return;
            }
            Orientation::from_raw(send!(u32, properties, c"uiOrientation"))
        };
        if published.orientation != Some(orientation) {
            published.orientation = Some(orientation);
            self.peer.send(&Event::Orientation {
                attachment: self.attachment,
                orientation,
            });
        }
    }
}

struct Attachment {
    udid: String,
    device: Retained<AnyObject>,
    hid: Retained<AnyObject>,
    frameworks: Frameworks,
    screen: Arc<Screen>,
    callbacks: Option<Retained<NSUUID>>,
    notification: u64,
    held_keys: HashSet<u32>,
    touch: Option<(f64, f64)>,
    home_held: bool,
}

unsafe extern "C" {
    fn dispatch_get_global_queue(identifier: isize, flags: usize) -> *mut AnyObject;
}

impl Attachment {
    fn new(id: u64, udid: &str, developer_dir: &str, peer: Peer) -> Result<Self, ServiceError> {
        let frameworks = Frameworks::load(developer_dir)?;
        let device = frameworks.device(developer_dir, udid)?;
        unsafe {
            if send!(usize, pointer(&device), c"state") != STATE_BOOTED {
                return Err(ServiceError::new(
                    ErrorCode::DeviceNotBooted,
                    "The simulator is not booted",
                ));
            }
            let descriptor = main_screen(&device)?;
            let mut error: *mut AnyObject = null_mut();
            let allocated = send!(
                *mut AnyObject,
                std::ptr::from_ref(frameworks.hid_client).cast_mut().cast(),
                c"alloc"
            );
            let hid = Retained::from_raw(send!(
                *mut AnyObject,
                allocated,
                c"initWithDevice:error:",
                *mut AnyObject = pointer(&device),
                *mut *mut AnyObject = &mut error,
            ))
            .ok_or_else(|| {
                ServiceError::new(
                    ErrorCode::Input,
                    describe(error, "Could not connect input to the simulator"),
                )
            })?;

            let notification = watch_device(&device, id, peer.clone());
            let screen = Arc::new(Screen {
                attachment: id,
                descriptor: Shared(descriptor),
                scale: main_screen_scale(&device),
                peer,
                streaming: AtomicBool::new(true),
                published: Mutex::default(),
            });
            let mut attached = Self {
                udid: udid.to_owned(),
                device,
                hid,
                frameworks,
                screen,
                callbacks: None,
                notification,
                held_keys: HashSet::new(),
                touch: None,
                home_held: false,
            };
            attached.watch_screen();
            Ok(attached)
        }
    }

    /// A hidden tab skips frames but still hears about rotation, which an
    /// agent working in it needs for its taps to land.
    fn set_streaming(&mut self, enabled: bool) {
        let was_streaming = self.screen.streaming.swap(enabled, Ordering::Relaxed);
        if enabled && !was_streaming {
            // Shows whatever changed in the meantime.
            self.screen.publish_surface();
        }
    }

    fn watch_screen(&mut self) {
        let id = NSUUID::new();
        // The arguments repeat what the descriptor already holds. Reading it
        // there keeps attach and update on one path.
        let screen = self.screen.clone();
        let frame = RcBlock::with_encoding::<_, _, _, FrameEncoding>(move || {
            if screen.streaming.load(Ordering::Relaxed) {
                screen.peer.send(&Event::Damaged {
                    attachment: screen.attachment,
                });
            }
        });
        let screen = self.screen.clone();
        let surfaces = RcBlock::with_encoding::<_, _, _, SurfacesEncoding>(
            move |_: *mut AnyObject, _: *mut AnyObject| screen.publish_surface(),
        );
        let screen = self.screen.clone();
        let properties =
            RcBlock::with_encoding::<_, _, _, PropertiesEncoding>(move |_: *mut AnyObject| {
                screen.publish_orientation()
            });
        unsafe {
            send!(
                (),
                pointer(&self.screen.descriptor.0),
                c"registerScreenCallbacksWithUUID:callbackQueue:frameCallback:surfacesChangedCallback:propertiesChangedCallback:",
                *const NSUUID = &*id,
                *mut AnyObject = dispatch_get_global_queue(0x19, 0),
                &Block<dyn Fn()> = &frame,
                &Block<dyn Fn(*mut AnyObject, *mut AnyObject)> = &surfaces,
                &Block<dyn Fn(*mut AnyObject)> = &properties,
            );
        }
        self.callbacks = Some(id);
        self.screen.publish_orientation();
        self.screen.publish_surface();
    }

    /// `message` is null when SimulatorKit drops an event, as it does for
    /// moves less than 16 ms apart.
    fn send_input(&self, message: IndigoMessage) {
        if message.is_null() {
            return;
        }
        unsafe {
            send!(
                (),
                pointer(&self.hid),
                c"sendWithMessage:freeWhenDone:completionQueue:completion:",
                IndigoMessage = message,
                bool = true,
                *mut AnyObject = null_mut(),
                *mut c_void = null_mut(),
            );
        }
    }

    fn touch(&mut self, phase: TouchPhase, x: f64, y: f64) {
        if !x.is_finite() || !y.is_finite() {
            return;
        }
        let (x, y) = (x.clamp(0.0, 1.0), y.clamp(0.0, 1.0));
        // NSEventType: left mouse down, dragged, and up.
        let event_type = match phase {
            TouchPhase::Down => 1,
            TouchPhase::Move if self.touch.is_some() => 6,
            TouchPhase::Up if self.touch.is_some() => 2,
            TouchPhase::Move | TouchPhase::Up => return,
        };
        self.touch = (phase != TouchPhase::Up).then_some((x, y));
        let point = CGPoint::new(x, y);
        let message = unsafe {
            (self.frameworks.mouse_message)(
                &point,
                std::ptr::null(),
                TOUCH_TARGET,
                event_type,
                CGSize::new(1.0, 1.0),
                0,
            )
        };
        self.send_input(message);
    }

    fn key(&mut self, usage: u32, down: bool) {
        if down {
            self.held_keys.insert(usage);
        } else if !self.held_keys.remove(&usage) {
            return;
        }
        let direction = if down { DIRECTION_DOWN } else { DIRECTION_UP };
        let message = unsafe { (self.frameworks.key_message)(usage, direction) };
        self.send_input(message);
    }

    fn home(&mut self, down: bool) {
        self.home_held = down;
        let direction = if down { DIRECTION_DOWN } else { DIRECTION_UP };
        let message =
            unsafe { (self.frameworks.button_message)(HOME_BUTTON, direction, BUTTON_TARGET) };
        self.send_input(message);
    }

    /// Nothing may stay pressed once the app stops sending input.
    fn release_input(&mut self) {
        if let Some((x, y)) = self.touch {
            self.touch(TouchPhase::Up, x, y);
        }
        for usage in self.held_keys.iter().copied().collect::<Vec<_>>() {
            self.key(usage, false);
        }
        if self.home_held {
            self.home(false);
        }
    }
}

impl Drop for Attachment {
    fn drop(&mut self) {
        // The device may be gone. A step that fails must not skip the others.
        let attempt = |step: &mut dyn FnMut()| {
            objc2::rc::autoreleasepool(|_| {
                let _ = catching(ErrorCode::DeviceNotBooted, || {
                    step();
                    Ok(())
                });
            });
        };
        attempt(&mut || self.release_input());
        if let Some(id) = self.callbacks.take() {
            attempt(&mut || unsafe {
                send!(
                    (),
                    pointer(&self.screen.descriptor.0),
                    c"unregisterScreenCallbacksWithUUID:",
                    *const NSUUID = &*id
                );
            });
        }
        attempt(&mut || unsafe {
            let mut error: *mut AnyObject = null_mut();
            send!(
                bool,
                pointer(&self.device),
                c"unregisterNotificationHandler:error:",
                u64 = self.notification,
                *mut *mut AnyObject = &mut error,
            );
        });
    }
}

/// Finds the display that is showing something. CarPlay and TV outputs have
/// no surface unless they are turned on, and never come first.
unsafe fn main_screen(device: &Retained<AnyObject>) -> Result<Retained<AnyObject>, ServiceError> {
    unsafe {
        let io = send!(*mut AnyObject, pointer(device), c"io");
        let ports = if io.is_null() {
            null_mut()
        } else {
            send!(*mut AnyObject, io, c"ioPorts")
        };
        for port in array(ports) {
            if !responds(&port, c"descriptor") {
                continue;
            }
            let Some(descriptor) = retain(send!(*mut AnyObject, pointer(&port), c"descriptor"))
            else {
                continue;
            };
            if !responds(&descriptor, c"framebufferSurface")
                || !responds(&descriptor, c"screenProperties")
                || send!(*mut c_void, pointer(&descriptor), c"framebufferSurface").is_null()
            {
                continue;
            }
            if !responds(
                &descriptor,
                c"registerScreenCallbacksWithUUID:callbackQueue:frameCallback:surfacesChangedCallback:propertiesChangedCallback:",
            ) {
                return Err(ServiceError::new(
                    ErrorCode::UnsupportedXcode,
                    "Missing SimScreen callbacks",
                ));
            }
            return Ok(descriptor);
        }
        Err(ServiceError::new(
            ErrorCode::NoScreen,
            "The simulator has no screen yet",
        ))
    }
}

unsafe fn main_screen_scale(device: &Retained<AnyObject>) -> f64 {
    unsafe {
        let device_type = send!(*mut AnyObject, pointer(device), c"deviceType");
        if device_type.is_null() || !responds(&*device_type, c"mainScreenScale") {
            return 1.0;
        }
        let key = NSString::from_str("mainScreenScale");
        let number = send!(
            *mut AnyObject,
            device_type,
            c"valueForKey:",
            *const NSString = &*key
        );
        let scale = string(number)
            .and_then(|number| number.parse::<f64>().ok())
            .unwrap_or(1.0);
        if scale > 0.0 { scale } else { 1.0 }
    }
}

unsafe fn watch_device(device: &Retained<AnyObject>, attachment: u64, peer: Peer) -> u64 {
    let watched = Shared(device.clone());
    let reported = AtomicU64::new(0);
    let handler = RcBlock::new(move |_info: *mut AnyObject| {
        let watched = &watched;
        let state = unsafe { send!(usize, pointer(&watched.0), c"state") };
        if state != STATE_BOOTED && reported.swap(1, Ordering::Relaxed) == 0 {
            peer.send(&Event::DeviceGone { attachment });
        }
    });
    unsafe {
        send!(
            u64,
            pointer(device),
            c"registerNotificationHandlerOnQueue:handler:",
            *mut AnyObject = dispatch_get_global_queue(0, 0),
            &Block<dyn Fn(*mut AnyObject)> = &handler,
        )
    }
}
