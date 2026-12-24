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
use crate::dtuhid::Daemon;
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
const LOCK_BUTTON: u32 = 1;
const VOLUME_UP_BUTTON: u32 = 2;
const VOLUME_DOWN_BUTTON: u32 = 3;
const RINGER_BUTTON: u32 = 4;
const DIRECTION_DOWN: u32 = 1;
const DIRECTION_UP: u32 = 2;
/// `SimAudioDeviceScopeOutput` bit in CoreSimulator's `SimAudioDeviceScope`.
const AUDIO_SCOPE_OUTPUT: u64 = 1 << 1;
const AUDIO_HOST_DEFAULT_UID: &str = "__sim__hostUseSystemDefaultDeviceUID";
const SLOW_ANIMATIONS_NOTIFICATION: &str = "com.apple.UIKit.SimulatorSlowMotionAnimationState";
const SHAKE_NOTIFICATION: &str = "com.apple.UIKit.SimulatorShake";
const PURPLE_WORKSPACE_PORT: &str = "PurpleWorkspacePort";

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
            | Request::Button { attachment, .. }
            | Request::HidButton { attachment, .. }
            | Request::Rotate { attachment, .. }
            | Request::Shake { attachment }
            | Request::SetHardwareKeyboard { attachment, .. }
            | Request::SetSlowAnimations { attachment, .. }
            | Request::SetAudioMuted { attachment, .. } => (Some(*attachment), None),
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
                second,
            } => {
                if let Some(attached) = self.attachments.get_mut(&attachment) {
                    attached.touch(phase, x, y, second);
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
                button,
                down,
            } => {
                if let Some(attached) = self.attachments.get_mut(&attachment) {
                    attached.button(button, down);
                }
            }
            Request::HidButton {
                attachment,
                usage_page,
                usage,
                down,
            } => {
                if let Some(attached) = self.attachments.get_mut(&attachment) {
                    attached.hid_button(usage_page, usage, down);
                }
            }
            Request::Rotate {
                attachment,
                orientation,
            } => {
                if let Some(attached) = self.attachments.get(&attachment) {
                    attached.rotate(orientation)?;
                }
            }
            Request::Shake { attachment } => {
                if let Some(attached) = self.attachments.get(&attachment) {
                    attached.shake()?;
                }
            }
            Request::SetHardwareKeyboard {
                attachment,
                enabled,
            } => {
                if let Some(attached) = self.attachments.get_mut(&attachment) {
                    attached.set_hardware_keyboard(enabled)?;
                }
            }
            Request::SetSlowAnimations {
                attachment,
                enabled,
            } => {
                if let Some(attached) = self.attachments.get_mut(&attachment) {
                    attached.set_slow_animations(enabled)?;
                }
            }
            Request::SetAudioMuted { attachment, muted } => {
                if let Some(attached) = self.attachments.get_mut(&attachment) {
                    attached.set_audio_muted(muted)?;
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
    id: u64,
    udid: String,
    device: Retained<AnyObject>,
    /// Takes all input when the simulator has it. `hid` is the fallback.
    daemon: Option<Daemon>,
    /// Whether keys come from a hardware keyboard, which hides the on-screen one.
    hardware_keyboard: bool,
    hid: Retained<AnyObject>,
    frameworks: Frameworks,
    screen: Arc<Screen>,
    peer: Peer,
    chrome_identifier: Option<String>,
    callbacks: Option<Retained<NSUUID>>,
    notification: u64,
    held_keys: HashSet<u32>,
    held_buttons: HashSet<u32>,
    held_hid_buttons: HashSet<(u32, u32)>,
    touch: Option<((f64, f64), Option<(f64, f64)>)>,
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
            let chrome_identifier = chrome_identifier(&device);
            let daemon = Daemon::connect(&device);
            let screen = Arc::new(Screen {
                attachment: id,
                descriptor: Shared(descriptor),
                scale: main_screen_scale(&device),
                peer: peer.clone(),
                streaming: AtomicBool::new(true),
                published: Mutex::default(),
            });
            let mut attached = Self {
                id,
                udid: udid.to_owned(),
                device,
                daemon,
                hardware_keyboard: true,
                hid,
                frameworks,
                screen,
                peer,
                chrome_identifier,
                callbacks: None,
                notification,
                held_keys: HashSet::new(),
                held_buttons: HashSet::new(),
                held_hid_buttons: HashSet::new(),
                touch: None,
            };
            attached.publish_device_info();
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

    /// Replaces a daemon connection that died. Only a new press may do this:
    /// the daemon forgets what was held, so a move or release has nothing left
    /// to act on.
    fn revive_daemon(&mut self) {
        if self
            .daemon
            .as_ref()
            .is_some_and(|daemon| !daemon.is_usable())
            && let Some(daemon) = Daemon::connect(&self.device)
        {
            self.daemon = Some(daemon);
        }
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

    fn publish_device_info(&self) {
        let slow_animations = unsafe { read_slow_animations(&self.device) };
        let audio_muted = unsafe { read_audio_muted(&self.device) };
        self.peer.send(&Event::DeviceInfo {
            attachment: self.id,
            chrome_identifier: self.chrome_identifier.clone(),
            slow_animations,
            audio_muted,
        });
    }

    fn touch(&mut self, phase: TouchPhase, x: f64, y: f64, second: Option<(f64, f64)>) {
        if !x.is_finite() || !y.is_finite() {
            return;
        }
        let (x, y) = (x.clamp(0.0, 1.0), y.clamp(0.0, 1.0));
        let second = second
            .filter(|(x2, y2)| x2.is_finite() && y2.is_finite())
            .map(|(x2, y2)| (x2.clamp(0.0, 1.0), y2.clamp(0.0, 1.0)));
        if phase == TouchPhase::Down {
            self.revive_daemon();
        } else if self.touch.is_none() {
            return;
        }
        self.touch = (phase != TouchPhase::Up).then_some(((x, y), second));
        if let Some(daemon) = &self.daemon {
            daemon.touch(phase, (x, y), second);
            return;
        }
        // NSEventType: left mouse down, dragged, and up.
        let event_type = match phase {
            TouchPhase::Down => 1,
            TouchPhase::Move => 6,
            TouchPhase::Up => 2,
        };
        let point = CGPoint::new(x, y);
        let second_point = second.map(|(x2, y2)| CGPoint::new(x2, y2));
        let second_ptr = second_point
            .as_ref()
            .map_or(std::ptr::null(), std::ptr::from_ref);
        let message = unsafe {
            (self.frameworks.mouse_message)(
                &point,
                second_ptr,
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
            self.revive_daemon();
            if self.hardware_keyboard
                && let Some(daemon) = &mut self.daemon
            {
                daemon.plug_in_keyboard(&self.device);
            }
            self.held_keys.insert(usage);
        } else if !self.held_keys.remove(&usage) {
            return;
        }
        if let Some(daemon) = &mut self.daemon {
            daemon.key(usage, down);
            return;
        }
        let direction = if down { DIRECTION_DOWN } else { DIRECTION_UP };
        let message = unsafe { (self.frameworks.key_message)(usage, direction) };
        self.send_input(message);
    }

    fn button(&mut self, button: HardwareButton, down: bool) {
        if self.daemon.is_some() {
            let (usage_page, usage) = match button {
                HardwareButton::Home => (12, 64),
                HardwareButton::Lock => (12, 48),
                HardwareButton::VolumeUp => (12, 233),
                HardwareButton::VolumeDown => (12, 234),
                HardwareButton::Action => (11, 45),
            };
            return self.hid_button(usage_page, usage, down);
        }
        let source = match button {
            HardwareButton::Home => HOME_BUTTON,
            HardwareButton::Lock => LOCK_BUTTON,
            HardwareButton::VolumeUp => VOLUME_UP_BUTTON,
            HardwareButton::VolumeDown => VOLUME_DOWN_BUTTON,
            HardwareButton::Action => RINGER_BUTTON,
        };
        self.button_source(source, down);
    }

    fn button_source(&mut self, source: u32, down: bool) {
        if down {
            self.held_buttons.insert(source);
        } else if !self.held_buttons.remove(&source) {
            return;
        }
        let direction = if down { DIRECTION_DOWN } else { DIRECTION_UP };
        let message = unsafe { (self.frameworks.button_message)(source, direction, BUTTON_TARGET) };
        self.send_input(message);
    }

    fn hid_button(&mut self, usage_page: u32, usage: u32, down: bool) {
        if down {
            self.revive_daemon();
        }
        if let Some(daemon) = &self.daemon {
            if down {
                self.held_hid_buttons.insert((usage_page, usage));
            } else if !self.held_hid_buttons.remove(&(usage_page, usage)) {
                return;
            }
            daemon.button(usage_page, usage, down);
            return;
        }
        // Classic Home button (Consumer page 12, usage 64 = Menu) routes
        // through IndigoHIDMessageForButton for best compatibility.
        if usage_page == 12 && usage == 64 {
            return self.button_source(HOME_BUTTON, down);
        }
        if let Some(hid_arbitrary) = self.frameworks.hid_arbitrary_message {
            if down {
                self.held_hid_buttons.insert((usage_page, usage));
            } else if !self.held_hid_buttons.remove(&(usage_page, usage)) {
                return;
            }
            let direction = if down { DIRECTION_DOWN } else { DIRECTION_UP };
            let message = unsafe { hid_arbitrary(BUTTON_TARGET, usage_page, usage, direction) };
            self.send_input(message);
            return;
        }
        // Fallback if IndigoHIDMessageForHIDArbitrary is unavailable.
        let fallback = match (usage_page, usage) {
            (12, 48) => Some(LOCK_BUTTON),
            (12, 233) => Some(VOLUME_UP_BUTTON),
            (12, 234) => Some(VOLUME_DOWN_BUTTON),
            (11, 45) | (12, 226) => Some(RINGER_BUTTON),
            _ => None,
        };
        if let Some(source) = fallback {
            self.button_source(source, down);
        }
    }

    fn rotate(&self, orientation: Orientation) -> Result<(), ServiceError> {
        unsafe {
            if !responds(&self.device, c"lookup:error:") {
                return Err(ServiceError::new(
                    ErrorCode::Input,
                    "This Xcode does not expose PurpleWorkspacePort lookup",
                ));
            }
            let service = NSString::from_str(PURPLE_WORKSPACE_PORT);
            let mut error: *mut AnyObject = null_mut();
            let port = send!(
                u32,
                pointer(&self.device),
                c"lookup:error:",
                *const NSString = &*service,
                *mut *mut AnyObject = &mut error,
            );
            if port == 0 {
                return Err(ServiceError::new(
                    ErrorCode::Input,
                    describe(error, "Could not look up PurpleWorkspacePort"),
                ));
            }
            let result = send_purple_orientation(port, orientation.to_device_orientation_raw());
            mach_port_deallocate(mach_task_self(), port);
            result
        }
    }

    fn shake(&self) -> Result<(), ServiceError> {
        unsafe { post_darwin_notification(&self.device, SHAKE_NOTIFICATION) }
    }

    fn set_hardware_keyboard(&mut self, enabled: bool) -> Result<(), ServiceError> {
        self.hardware_keyboard = enabled;
        if !enabled && let Some(daemon) = &mut self.daemon {
            daemon.unplug_keyboard();
        }
        unsafe {
            if !responds(
                &self.device,
                c"setHardwareKeyboardEnabled:keyboardType:error:",
            ) {
                return Err(ServiceError::new(
                    ErrorCode::Input,
                    "This Xcode does not support toggling the hardware keyboard",
                ));
            }
            let keyboard_type = self
                .frameworks
                .keyboard_type
                .map_or(40u8, |f| f().min(u8::MAX as u32) as u8);
            let mut error: *mut AnyObject = null_mut();
            let ok = send!(
                bool,
                pointer(&self.device),
                c"setHardwareKeyboardEnabled:keyboardType:error:",
                bool = enabled,
                u8 = keyboard_type,
                *mut *mut AnyObject = &mut error,
            );
            if !ok {
                return Err(ServiceError::new(
                    ErrorCode::Input,
                    describe(error, "Could not change hardware keyboard state"),
                ));
            }
            Ok(())
        }
    }

    fn set_slow_animations(&mut self, enabled: bool) -> Result<(), ServiceError> {
        unsafe {
            if !responds(&self.device, c"darwinNotificationSetState:name:error:") {
                return Err(ServiceError::new(
                    ErrorCode::Input,
                    "This Xcode does not support slow animations",
                ));
            }
            let name = NSString::from_str(SLOW_ANIMATIONS_NOTIFICATION);
            let mut error: *mut AnyObject = null_mut();
            let state: u64 = if enabled { 1 } else { 0 };
            let ok = send!(
                bool,
                pointer(&self.device),
                c"darwinNotificationSetState:name:error:",
                u64 = state,
                *const NSString = &*name,
                *mut *mut AnyObject = &mut error,
            );
            if !ok {
                return Err(ServiceError::new(
                    ErrorCode::Input,
                    describe(error, "Could not set slow animations state"),
                ));
            }
            post_darwin_notification(&self.device, SLOW_ANIMATIONS_NOTIFICATION)?;
        }
        self.publish_device_info();
        Ok(())
    }

    fn set_audio_muted(&mut self, muted: bool) -> Result<(), ServiceError> {
        unsafe {
            let Some(audio) = audio_router(&self.device) else {
                return Err(ServiceError::new(
                    ErrorCode::Input,
                    "This simulator has no routable audio port",
                ));
            };
            let uid = NSString::from_str(if muted { "" } else { AUDIO_HOST_DEFAULT_UID });
            send!(
                (),
                pointer(&audio),
                c"routeGuestDeviceScope:toHostDeviceUID:completionQueue:completionHandler:",
                u64 = AUDIO_SCOPE_OUTPUT,
                *const NSString = &*uid,
                *mut AnyObject = null_mut(),
                *mut c_void = null_mut(),
            );
        }
        self.peer.send(&Event::DeviceInfo {
            attachment: self.id,
            chrome_identifier: self.chrome_identifier.clone(),
            slow_animations: unsafe { read_slow_animations(&self.device) },
            audio_muted: muted,
        });
        Ok(())
    }

    /// Nothing may stay pressed once the app stops sending input.
    fn release_input(&mut self) {
        if let Some(((x, y), second)) = self.touch {
            self.touch(TouchPhase::Up, x, y, second);
        }
        for usage in self.held_keys.iter().copied().collect::<Vec<_>>() {
            self.key(usage, false);
        }
        for source in self.held_buttons.iter().copied().collect::<Vec<_>>() {
            self.button_source(source, false);
        }
        for (page, usage) in self.held_hid_buttons.iter().copied().collect::<Vec<_>>() {
            self.hid_button(page, usage, false);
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

unsafe fn chrome_identifier(device: &Retained<AnyObject>) -> Option<String> {
    unsafe {
        let device_type = send!(*mut AnyObject, pointer(device), c"deviceType");
        if device_type.is_null() || !responds(&*device_type, c"chromeIdentifier") {
            return None;
        }
        let id = send!(*mut AnyObject, device_type, c"chromeIdentifier");
        string(id).filter(|id| !id.is_empty())
    }
}

unsafe fn post_darwin_notification(
    device: &Retained<AnyObject>,
    notification: &str,
) -> Result<(), ServiceError> {
    unsafe {
        if !responds(device, c"postDarwinNotification:error:") {
            return Err(ServiceError::new(
                ErrorCode::Input,
                "This Xcode does not support posting Darwin notifications",
            ));
        }
        let name = NSString::from_str(notification);
        let mut error: *mut AnyObject = null_mut();
        let ok = send!(
            bool,
            pointer(device),
            c"postDarwinNotification:error:",
            *const NSString = &*name,
            *mut *mut AnyObject = &mut error,
        );
        if !ok {
            return Err(ServiceError::new(
                ErrorCode::Input,
                describe(error, "Could not post simulator notification"),
            ));
        }
        Ok(())
    }
}

unsafe fn read_slow_animations(device: &Retained<AnyObject>) -> bool {
    unsafe {
        if !responds(device, c"darwinNotificationGetState:name:error:") {
            return false;
        }
        let name = NSString::from_str(SLOW_ANIMATIONS_NOTIFICATION);
        let mut state: u64 = 0;
        let mut error: *mut AnyObject = null_mut();
        let ok = send!(
            bool,
            pointer(device),
            c"darwinNotificationGetState:name:error:",
            *mut u64 = &mut state,
            *const NSString = &*name,
            *mut *mut AnyObject = &mut error,
        );
        ok && state != 0
    }
}

unsafe fn audio_router(device: &Retained<AnyObject>) -> Option<Retained<AnyObject>> {
    unsafe {
        let io = send!(*mut AnyObject, pointer(device), c"io");
        if io.is_null() {
            return None;
        }
        let ports = send!(*mut AnyObject, io, c"ioPorts");
        for port in array(ports) {
            if !responds(&port, c"descriptor") {
                continue;
            }
            let Some(descriptor) = retain(send!(*mut AnyObject, pointer(&port), c"descriptor"))
            else {
                continue;
            };
            if responds(
                &descriptor,
                c"routeGuestDeviceScope:toHostDeviceUID:completionQueue:completionHandler:",
            ) {
                return Some(descriptor);
            }
        }
        None
    }
}

unsafe fn read_audio_muted(device: &Retained<AnyObject>) -> bool {
    unsafe {
        let Some(audio) = audio_router(device) else {
            return false;
        };
        if !responds(&audio, c"guestOutputHostDeviceUID") {
            return false;
        }
        let uid = send!(*mut AnyObject, pointer(&audio), c"guestOutputHostDeviceUID");
        match string(uid) {
            Some(uid) => uid.is_empty(),
            None => false,
        }
    }
}

unsafe extern "C" {
    fn mach_port_deallocate(task: u32, name: u32) -> i32;
}

unsafe fn mach_task_self() -> u32 {
    unsafe extern "C" {
        static mach_task_self_: u32;
    }
    unsafe { mach_task_self_ }
}

/// Sends a GSEvent orientation message to `PurpleWorkspacePort` (probed in
/// `docs/ios-simulator-plan.md` section 2).
unsafe fn send_purple_orientation(port: u32, orientation: u32) -> Result<(), ServiceError> {
    #[repr(C)]
    struct PurpleOrientationMsg {
        msgh_bits: u32,
        msgh_size: u32,
        msgh_remote_port: u32,
        msgh_local_port: u32,
        msgh_voucher_port: u32,
        msgh_id: i32,
        payload: [u32; 21],
    }
    const _: () = assert!(std::mem::size_of::<PurpleOrientationMsg>() == 108);

    unsafe extern "C" {
        fn mach_msg(
            msg: *mut c_void,
            option: i32,
            send_size: u32,
            rcv_size: u32,
            rcv_name: u32,
            timeout: u32,
            notify: u32,
        ) -> i32;
    }
    const MACH_SEND_MSG: i32 = 0x1;
    const MACH_SEND_TIMEOUT: i32 = 0x10;

    let mut msg = PurpleOrientationMsg {
        msgh_bits: 0x13, // MACH_MSG_TYPE_COPY_SEND
        msgh_size: 108,
        msgh_remote_port: port,
        msgh_local_port: 0,
        msgh_voucher_port: 0,
        msgh_id: 0x7b,
        payload: [0; 21],
    };
    // Header is 24 bytes (0x18), so payload[0] is at offset 0x18,
    // payload[12] is at 0x48, payload[13] is at 0x4c.
    msg.payload[0] = 50 | 0x20000;
    msg.payload[12] = 4;
    msg.payload[13] = orientation;

    let kr = unsafe {
        mach_msg(
            (&raw mut msg).cast(),
            MACH_SEND_MSG | MACH_SEND_TIMEOUT,
            108,
            0,
            0,
            2000,
            0,
        )
    };
    if kr != 0 {
        return Err(ServiceError::new(
            ErrorCode::Input,
            format!("Could not rotate the simulator (Mach error {kr})"),
        ));
    }
    Ok(())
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
