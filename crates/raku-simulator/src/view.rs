use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::anyhow;
use gpui::{
    AnyElement, App, Bounds, ClipboardItem, Context, Div, EventEmitter, ExternalPaths, FocusHandle,
    Focusable, FontWeight, Hsla, IntoElement, KeyDownEvent, MouseButton, MouseDownEvent,
    MouseMoveEvent, MouseUpEvent, PathBuilder, PathPromptOptions, Pixels, Point, Render,
    ScrollDelta, ScrollWheelEvent, Stateful, Task, TouchPhase as ScrollPhase, Window, actions,
    canvas, deferred, div, fill, outline, prelude::*, px, rgb,
};
use objc2::MainThreadMarker;
use objc2_app_kit::NSView;
use raku_simulator_service::{
    ErrorCode, Event, HardwareButton, Orientation, Request, SnapshotNode, TouchPhase,
};
use raku_ui::theme::{SMALL_UI_FONT_SIZE, Theme, sp};
use raku_ui::ui::menu::{
    ContextMenuHandle, MenuAlign, MenuItem, dropdown_menu, scrollable_dropdown_menu,
};
use raku_ui::ui::tooltip::Tooltip;
use raku_ui::ui::{MenuChip, icon, motion};
use raw_window_handle::{HasWindowHandle, RawWindowHandle};

use crate::chrome::{self, DevicePlacement, PlacedButton, RasterizedChrome, ZoomMode};
use crate::client::{self, Attachment, Update};
use crate::host::{Rect, SimulatorHost};
use crate::keys::{self, Chord};
use crate::simctl::{self, Appearance, Device, DeviceState, Recording};
use crate::xcode::{self, Xcode, XcodeStatus};

actions!(simulator, [SendEscape]);

const TOOLBAR_HEIGHT: f32 = 40.0;
const SCREEN_PADDING: f32 = 16.0;
/// SimulatorKit drops moves less than 16 ms apart.
const MOVE_INTERVAL: Duration = Duration::from_millis(17);
const TAP_HOLD: Duration = Duration::from_millis(60);
const BUTTON_HOLD: Duration = Duration::from_millis(80);
/// A wheel has no "finished" event, so lift the finger after a pause.
const SCROLL_IDLE: Duration = Duration::from_millis(120);
const SCREEN_RETRY_DELAY: Duration = Duration::from_millis(500);
const SCREEN_RETRIES: usize = 20;
const SNAPSHOT_TIMEOUT: Duration = Duration::from_secs(20);
const STATUS_DURATION: Duration = Duration::from_secs(3);
const OTHER_DEVICE: &str = "The simulator tab now shows another device";

#[derive(Clone, Copy, Debug, PartialEq)]
struct LocationPreset {
    id: &'static str,
    label_key: &'static str,
    lat: f64,
    lon: f64,
}

const LOCATION_PRESETS: &[LocationPreset] = &[
    LocationPreset {
        id: "apple_park",
        label_key: "simulator.location_apple_park",
        lat: 37.334606,
        lon: -122.009102,
    },
    LocationPreset {
        id: "san_francisco",
        label_key: "simulator.location_san_francisco",
        lat: 37.774929,
        lon: -122.419416,
    },
    LocationPreset {
        id: "new_york",
        label_key: "simulator.location_new_york",
        lat: 40.712776,
        lon: -74.005974,
    },
    LocationPreset {
        id: "tokyo",
        label_key: "simulator.location_tokyo",
        lat: 35.676192,
        lon: 139.650311,
    },
    LocationPreset {
        id: "london",
        label_key: "simulator.location_london",
        lat: 51.507351,
        lon: -0.127758,
    },
    LocationPreset {
        id: "sydney",
        label_key: "simulator.location_sydney",
        lat: -33.86882,
        lon: 151.209296,
    },
];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum AnnotationColor {
    Red,
    Blue,
    Amber,
}

impl AnnotationColor {
    const ALL: [Self; 3] = [Self::Red, Self::Blue, Self::Amber];

    fn rgba(self) -> [u8; 4] {
        match self {
            Self::Red => [239, 68, 68, 255],
            Self::Blue => [59, 130, 246, 255],
            Self::Amber => [245, 158, 11, 255],
        }
    }

    fn hsla(self) -> Hsla {
        let [r, g, b, _] = self.rgba();
        let hex = ((r as u32) << 16) | ((g as u32) << 8) | (b as u32);
        rgb(hex).into()
    }
}

#[derive(Clone, Debug)]
struct AnnotationStroke {
    color: AnnotationColor,
    /// Upright screen fractions `(0..=1, 0..=1)`.
    points: Vec<(f64, f64)>,
}

pub enum SimulatorEvent {
    /// The tab now shows another device, so anything approved for the old
    /// one no longer applies.
    DeviceChanged,
    /// User captured or annotated a screenshot to stage in the chat composer.
    SendScreenshot { filename: String, png: Vec<u8> },
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Gesture {
    /// Positions are fractions of the upright screen.
    Tap { at: (f64, f64), hold: Duration },
    Swipe {
        from: (f64, f64),
        to: (f64, f64),
        hold: Duration,
        duration: Duration,
    },
}

#[derive(Clone, Debug, PartialEq)]
enum Phase {
    Checking,
    NoXcode,
    XcodeTooOld(String),
    NoDevices,
    Shutdown,
    Booting,
    ShuttingDown,
    Connecting,
    Live,
    Unsupported(String),
    Failed(String),
}

#[derive(Clone, Copy, Debug, PartialEq)]
struct Screen {
    width: usize,
    height: usize,
    scale: f64,
    orientation: Orientation,
}

impl Screen {
    /// Size as shown, right way up.
    fn upright_pixels(&self) -> (f64, f64) {
        let (width, height) = (self.width as f64, self.height as f64);
        if self.orientation.is_landscape() {
            (height, width)
        } else {
            (width, height)
        }
    }

    /// Portrait logical device points (used for DeviceKit chrome sizing).
    fn portrait_points(&self) -> (f64, f64) {
        let scale = self.scale.max(1.0);
        (self.width as f64 / scale, self.height as f64 / scale)
    }
}

/// Active finger state for mouse interaction on the simulator screen.
#[derive(Clone, Copy, Debug)]
struct ActiveTouch {
    primary: (f64, f64),
    second: Option<(f64, f64)>,
    pinch_mode: PinchMode,
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum PinchMode {
    Single,
    /// Two fingers mirrored across the screen center (`⌥` + drag).
    MirrorCenter,
    /// Two fingers moving together (`⌥⇧` + drag).
    Parallel { offset: (f64, f64) },
}

/// A finger that a scroll gesture holds on the screen.
struct ScrollTouch {
    at: (f64, f64),
    generation: u64,
}

/// How [`SimulatorView::open_device`] ended.
pub struct Opened {
    /// Identifies the boot if this call started it. Set even when the tab
    /// moved on before the device was ready, because the device still booted.
    pub boot: Option<u32>,
    pub result: anyhow::Result<()>,
}

/// An `open_device` on its way to a live screen, and everyone waiting for it.
struct Opening {
    boot: Rc<Cell<Option<u32>>>,
    waiters: Vec<smol::channel::Sender<Result<(), String>>>,
}

type SnapshotReply = smol::channel::Sender<Result<(Vec<SnapshotNode>, bool), String>>;

struct RecordingState {
    handle: Option<Recording>,
    started_at: Instant,
    path: PathBuf,
}

pub struct SimulatorView {
    focus_handle: FocusHandle,
    home_focus: FocusHandle,
    rotate_focus: FocusHandle,
    screenshot_focus: FocusHandle,
    record_focus: FocusHandle,
    annotate_focus: FocusHandle,
    primary_focus: FocusHandle,
    note_focus: FocusHandle,
    device_menu: ContextMenuHandle,
    device_actions_menu: ContextMenuHandle,
    view_menu: ContextMenuHandle,
    location_menu: ContextMenuHandle,

    xcode: Option<Xcode>,
    dismissed_untested_note: bool,
    devices: Rc<Vec<Device>>,
    udid: Option<String>,
    phase: Phase,

    host: Option<Rc<SimulatorHost>>,
    attachment: Option<Attachment>,
    screen: Option<Screen>,
    /// The picture's place in the window, updated by layout.
    picture: Rc<Cell<Bounds<Pixels>>>,
    /// Last computed chrome + button hit boxes, updated by layout.
    placement: Rc<RefCell<Option<DevicePlacement>>>,

    // Device chrome & view preferences.
    chrome_identifier: Option<String>,
    chrome_raster: Option<Arc<RasterizedChrome>>,
    chrome_generation: u64,
    show_bezel: bool,
    /// Physical device orientation requested by Rotate, tracked separately
    /// from `screen.orientation` (`uiOrientation`) so rotating works visually
    /// even on portrait-locked screens like the iPhone Home Screen.
    device_orientation: Option<Orientation>,
    zoom: ZoomMode,
    pan: (f64, f64),
    pan_drag_start: Option<(Point<Pixels>, (f64, f64))>,

    // Interactive bezel hardware buttons.
    hovered_button: Option<usize>,
    pressed_button: Option<PlacedButton>,

    // Device runtime settings reflected in the Device menu.
    appearance: Appearance,
    hardware_keyboard: bool,
    audio_muted: bool,
    slow_animations: bool,
    active_location: Option<&'static str>,

    // Screen recording.
    recording: Option<RecordingState>,
    _recording_tick: Option<Task<()>>,

    // Annotation overlay mode.
    annotating: bool,
    annotation_color: AnnotationColor,
    annotations: Vec<AnnotationStroke>,
    drawing_stroke: bool,
    sending_annotation: bool,

    // Brief status feedback toast.
    status_message: Option<String>,
    status_generation: u64,

    /// Whether this tab is on screen, as decided by the panel.
    tab_visible: bool,
    window_showing: bool,
    streaming: bool,

    /// Where the user's mouse is holding finger(s) down.
    pressed: Option<ActiveTouch>,
    /// Where an agent's gesture is holding a finger down.
    agent_touch: Option<(f64, f64)>,
    home_held: bool,
    scroll: Option<ScrollTouch>,
    scroll_generation: u64,
    screen_retries: usize,
    next_snapshot: u64,
    snapshots: HashMap<u64, SnapshotReply>,
    opening: Option<Opening>,

    _updates: Option<Task<()>>,
    _refresh: Option<Task<()>>,
    _operation: Option<Task<()>>,
    _chrome_load: Option<Task<()>>,
    _occlusion: Option<Task<()>>,
}

impl EventEmitter<SimulatorEvent> for SimulatorView {}

impl Focusable for SimulatorView {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl SimulatorView {
    /// Shows the first booted device, or offers to boot one.
    pub fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let mut this = Self::empty(window, cx);
        this.refresh(cx);
        this
    }

    /// A tab an agent opened. It stays empty until [`Self::open_device`].
    pub fn new_agent(window: &mut Window, cx: &mut Context<Self>) -> Self {
        Self::empty(window, cx)
    }

    fn empty(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let host = native_parent(window).and_then(|parent| {
            Some(Rc::new(SimulatorHost::new(
                &parent,
                MainThreadMarker::new()?,
            )))
        });
        let mut occlusion = None;
        let mut window_showing = true;
        if let Some(host) = &host {
            window_showing = host.window_is_showing();
            // AppKit may call back while GPUI is mid-update, so only queue.
            let (sender, receiver) = smol::channel::unbounded();
            host.observe_occlusion(move |showing| {
                let _ = sender.try_send(showing);
            });
            occlusion = Some(cx.spawn(async move |this, cx| {
                while let Ok(showing) = receiver.recv().await {
                    let updated = this.update(cx, |this, _| {
                        this.window_showing = showing;
                        this.sync_streaming();
                    });
                    if updated.is_err() {
                        break;
                    }
                }
            }));
        }
        let view = cx.entity().downgrade();
        let device_menu = ContextMenuHandle::new(cx).on_toggle(move |open, _, cx| {
            if open {
                let _ = view.update(cx, |this, cx| this.refresh(cx));
            }
        });
        let view_for_actions = cx.entity().downgrade();
        let device_actions_menu = ContextMenuHandle::new(cx).on_toggle(move |open, _, cx| {
            if open {
                let _ = view_for_actions.update(cx, |this, cx| this.refresh_appearance(cx));
            }
        });
        Self {
            focus_handle: cx.focus_handle(),
            home_focus: cx.focus_handle(),
            rotate_focus: cx.focus_handle(),
            screenshot_focus: cx.focus_handle(),
            record_focus: cx.focus_handle(),
            annotate_focus: cx.focus_handle(),
            primary_focus: cx.focus_handle(),
            note_focus: cx.focus_handle(),
            device_menu,
            device_actions_menu,
            view_menu: ContextMenuHandle::new(cx),
            location_menu: ContextMenuHandle::new(cx),
            xcode: None,
            dismissed_untested_note: false,
            devices: Rc::default(),
            udid: None,
            phase: Phase::Checking,
            host,
            attachment: None,
            screen: None,
            picture: Rc::default(),
            placement: Rc::default(),
            chrome_identifier: None,
            chrome_raster: None,
            chrome_generation: 0,
            show_bezel: true,
            device_orientation: None,
            zoom: ZoomMode::Fit,
            pan: (0.0, 0.0),
            pan_drag_start: None,
            hovered_button: None,
            pressed_button: None,
            appearance: Appearance::Light,
            hardware_keyboard: true,
            audio_muted: false,
            slow_animations: false,
            active_location: None,
            recording: None,
            _recording_tick: None,
            annotating: false,
            annotation_color: AnnotationColor::Red,
            annotations: Vec::new(),
            drawing_stroke: false,
            sending_annotation: false,
            status_message: None,
            status_generation: 0,
            tab_visible: false,
            window_showing,
            streaming: true,
            pressed: None,
            agent_touch: None,
            home_held: false,
            scroll: None,
            scroll_generation: 0,
            screen_retries: 0,
            next_snapshot: 0,
            snapshots: HashMap::new(),
            opening: None,
            _updates: None,
            _refresh: None,
            _operation: None,
            _chrome_load: None,
            _occlusion: occlusion,
        }
    }

    pub fn udid(&self) -> Option<&str> {
        self.udid.as_deref()
    }

    pub fn is_live(&self) -> bool {
        self.phase == Phase::Live
    }

    pub fn device(&self) -> Option<&Device> {
        let udid = self.udid.as_deref()?;
        self.devices.iter().find(|device| device.udid == udid)
    }

    pub fn tab_label(&self) -> Option<String> {
        self.device().map(|device| device.name.clone())
    }

    pub fn overlay_open(&self) -> bool {
        self.device_menu.is_open()
            || self.device_actions_menu.is_open()
            || self.view_menu.is_open()
            || self.location_menu.is_open()
    }

    /// Where the picture is in the window.
    pub fn picture_bounds(&self) -> Bounds<Pixels> {
        self.picture.get()
    }

    fn display_orientation(&self) -> Orientation {
        self.device_orientation
            .or_else(|| self.screen.map(|s| s.orientation))
            .unwrap_or_default()
    }

    /// Size of the upright screen in points.
    pub fn screen_points(&self) -> Option<(f64, f64)> {
        let screen = self.screen.filter(|_| self.is_live())?;
        let (width, height) = screen.upright_pixels();
        Some((width / screen.scale, height / screen.scale))
    }

    /// Called once per frame by the panel. `covered` hides the native view
    /// under a menu in windows where GPUI cannot draw above it.
    pub fn sync_native_state(&mut self, visible: bool, covered: bool) {
        self.tab_visible = visible;
        if let Some(host) = &self.host {
            host.set_visible(visible && !covered && self.phase == Phase::Live);
        }
        self.sync_streaming();
    }

    fn sync_streaming(&mut self) {
        let streaming = self.tab_visible && self.window_showing;
        if self.streaming == streaming {
            return;
        }
        self.streaming = streaming;
        self.send_streaming();
    }

    fn send_streaming(&mut self) {
        let enabled = self.streaming;
        if !enabled {
            // Only the user's: an agent may be working in a hidden tab.
            self.end_scroll();
            if let Some(touch) = self.pressed.take() {
                self.touch_points(TouchPhase::Up, touch.primary, touch.second);
            }
            self.release_pressed_bezel_button();
        }
        self.send(|attachment| Request::Stream {
            attachment,
            enabled,
        });
    }

    /// The service lets go of everything when the connection ends.
    fn forget_held_input(&mut self) {
        self.pressed = None;
        self.scroll = None;
        self.agent_touch = None;
        self.home_held = false;
        self.hovered_button = None;
        self.pressed_button = None;
        self.pan_drag_start = None;
        self.drawing_stroke = false;
    }

    fn send(&self, request: impl FnOnce(u64) -> Request) {
        if let Some(attachment) = &self.attachment {
            attachment.send(request);
        }
    }

    fn show_status(&mut self, message: impl Into<String>, cx: &mut Context<Self>) {
        self.status_generation += 1;
        let generation = self.status_generation;
        self.status_message = Some(message.into());
        cx.notify();
        let timer = cx.background_executor().timer(STATUS_DURATION);
        cx.spawn(async move |this, cx| {
            timer.await;
            let _ = this.update(cx, |this, cx| {
                if this.status_generation == generation {
                    this.status_message = None;
                    cx.notify();
                }
            });
        })
        .detach();
    }

    fn set_phase(&mut self, phase: Phase, cx: &mut Context<Self>) {
        match &phase {
            Phase::Live => self.finish_opening(Ok(())),
            Phase::Failed(message) | Phase::Unsupported(message) => {
                self.finish_opening(Err(message.clone()));
            }
            Phase::Shutdown | Phase::ShuttingDown => {
                self.finish_opening(Err("The simulator is shut down".to_owned()));
            }
            Phase::NoXcode | Phase::XcodeTooOld(_) | Phase::NoDevices => {
                self.finish_opening(Err("No simulator is available".to_owned()));
            }
            Phase::Checking | Phase::Booting | Phase::Connecting => {}
        }
        if phase != Phase::Live {
            self.forget_held_input();
            self.exit_annotation(cx);
            self.cancel_recording();
        }
        self.phase = phase;
        cx.notify();
    }

    fn finish_opening(&mut self, result: Result<(), String>) {
        for waiter in self.opening.take().into_iter().flat_map(|o| o.waiters) {
            let _ = waiter.try_send(result.clone());
        }
    }

    // Devices.

    fn refresh(&mut self, cx: &mut Context<Self>) {
        let listing = cx.background_executor().spawn(async move {
            let status = xcode::detect();
            let devices = match &status {
                XcodeStatus::Ready(xcode) => simctl::list_devices(xcode),
                _ => Ok(Vec::new()),
            };
            (status, devices)
        });
        self._refresh = Some(cx.spawn(async move |this, cx| {
            let (status, devices) = listing.await;
            let _ = this.update(cx, |this, cx| this.apply_listing(status, devices, cx));
        }));
    }

    fn refresh_appearance(&mut self, cx: &mut Context<Self>) {
        let (Some(xcode), Some(udid), true) =
            (self.xcode.clone(), self.udid.clone(), self.is_live())
        else {
            return;
        };
        let target_udid = udid.clone();
        let query = cx
            .background_executor()
            .spawn(async move { simctl::get_appearance(&xcode, &udid) });
        cx.spawn(async move |this, cx| {
            if let Ok(appearance) = query.await {
                let _ = this.update(cx, |this, cx| {
                    if this.udid.as_deref() == Some(target_udid.as_str())
                        && this.appearance != appearance
                    {
                        this.appearance = appearance;
                        cx.notify();
                    }
                });
            }
        })
        .detach();
    }

    fn apply_listing(
        &mut self,
        status: XcodeStatus,
        devices: anyhow::Result<Vec<Device>>,
        cx: &mut Context<Self>,
    ) {
        let xcode = match status {
            XcodeStatus::Ready(xcode) => xcode,
            XcodeStatus::Missing => return self.block(Phase::NoXcode, cx),
            XcodeStatus::TooOld { version } => {
                return self.block(Phase::XcodeTooOld(version), cx);
            }
        };
        self.xcode = Some(xcode);
        match devices {
            Ok(devices) => self.devices = Rc::new(devices),
            Err(error) => {
                if self.attachment.is_none() {
                    self.set_phase(Phase::Failed(error.to_string()), cx);
                }
                return;
            }
        }
        cx.notify();
        // `open_device` checks its own device, and this list may be older.
        if self.device().is_none() && self.opening.is_none() {
            let next = self.devices.first().map(|device| device.udid.clone());
            self.start_over();
            if self.udid != next {
                self.udid = next;
                cx.emit(SimulatorEvent::DeviceChanged);
            }
        }
        let busy = matches!(self.phase, Phase::Booting | Phase::ShuttingDown);
        if busy || self.attachment.is_some() {
            return;
        }
        match self.device().map(|device| device.state) {
            None => self.set_phase(Phase::NoDevices, cx),
            Some(DeviceState::Booted) => {
                // A failure waits for Reconnect instead of looping.
                if !matches!(self.phase, Phase::Failed(_) | Phase::Unsupported(_)) {
                    self.connect(cx);
                }
            }
            Some(DeviceState::Shutdown | DeviceState::ShuttingDown) => {
                self.set_phase(Phase::Shutdown, cx);
            }
            // Someone else started it. Joining in only waits for it.
            Some(DeviceState::Booting) => self.boot(cx),
        }
    }

    fn block(&mut self, phase: Phase, cx: &mut Context<Self>) {
        self.xcode = None;
        self.devices = Rc::default();
        self.disconnect();
        self.set_phase(phase, cx);
    }

    /// Shows another device, which gives up on whatever the tab was opening.
    pub fn choose_device(&mut self, udid: String, cx: &mut Context<Self>) {
        if self.udid.as_deref() == Some(udid.as_str()) {
            return;
        }
        self.finish_opening(Err(OTHER_DEVICE.to_owned()));
        self.start_over();
        self.udid = Some(udid);
        self.active_location = None;
        self.pan = (0.0, 0.0);
        cx.emit(SimulatorEvent::DeviceChanged);
        if self.device().is_some_and(Device::is_booted) {
            self.connect(cx);
        } else {
            self.set_phase(Phase::Shutdown, cx);
        }
    }

    fn boot(&mut self, cx: &mut Context<Self>) {
        let (Some(xcode), Some(udid)) = (self.xcode.clone(), self.udid.clone()) else {
            return;
        };
        self.start_over();
        self.set_phase(Phase::Booting, cx);
        let booting = cx
            .background_executor()
            .spawn(async move { simctl::boot(&xcode, &udid) });
        self._operation = Some(cx.spawn(async move |this, cx| {
            let result = booting.await;
            let _ = this.update(cx, |this, cx| match result {
                Ok(_) => {
                    this.connect(cx);
                    this.refresh(cx);
                }
                Err(error) => this.set_phase(Phase::Failed(error.to_string()), cx),
            });
        }));
    }

    fn shut_down(&mut self, cx: &mut Context<Self>) {
        let (Some(xcode), Some(udid)) = (self.xcode.clone(), self.udid.clone()) else {
            return;
        };
        self.start_over();
        self.set_phase(Phase::ShuttingDown, cx);
        let stopping = cx
            .background_executor()
            .spawn(async move { simctl::shutdown(&xcode, &udid) });
        self._operation = Some(cx.spawn(async move |this, cx| {
            let result = stopping.await;
            let _ = this.update(cx, |this, cx| {
                match result {
                    Ok(()) => this.set_phase(Phase::Shutdown, cx),
                    Err(error) => this.set_phase(Phase::Failed(error.to_string()), cx),
                }
                this.refresh(cx);
            });
        }));
    }

    // Connection & chrome loading.

    /// Drops the connection and any work still in progress, before turning to
    /// a device anew.
    fn start_over(&mut self) {
        self.disconnect();
        self._operation = None;
        self.screen_retries = 0;
    }

    fn disconnect(&mut self) {
        self.attachment = None;
        self._updates = None;
        self._chrome_load = None;
        self.screen = None;
        self.chrome_identifier = None;
        self.chrome_raster = None;
        self.device_orientation = None;
        self.chrome_generation += 1;
        self.snapshots.clear();
        self.placement.borrow_mut().take();
        self.cancel_recording();
        if let Some(host) = &self.host {
            host.set_visible(false);
            host.set_chrome(None);
            host.clear();
        }
    }

    fn connect(&mut self, cx: &mut Context<Self>) {
        let (Some(xcode), Some(udid)) = (self.xcode.clone(), self.udid.clone()) else {
            return;
        };
        let Some(host) = self.host.clone() else {
            self.set_phase(Phase::Failed(tr!("simulator.no_window")), cx);
            return;
        };
        self.disconnect();
        self.set_phase(Phase::Connecting, cx);
        let frames = host.frames();
        let (sender, updates) = smol::channel::unbounded();
        self.attachment = Some(client::shared().attach(
            &udid,
            &xcode.developer_dir,
            move |update| match update {
                // Frames stay off GPUI entirely.
                Update::Event(Event::Damaged { .. }, _) => frames.damaged(),
                Update::Event(event, surface) => {
                    if let Some(surface) = surface {
                        frames.show(surface);
                    }
                    let _ = sender.try_send(Update::Event(event, None));
                }
                update => {
                    let _ = sender.try_send(update);
                }
            },
        ));
        if !self.streaming {
            self.send_streaming();
        }
        self._updates = Some(cx.spawn(async move |this, cx| {
            while let Ok(update) = updates.recv().await {
                if this
                    .update(cx, |this, cx| this.receive(update, cx))
                    .is_err()
                {
                    break;
                }
            }
        }));
    }

    fn ensure_chrome_loaded(&mut self, cx: &mut Context<Self>) {
        let (Some(identifier), Some(screen)) = (self.chrome_identifier.clone(), self.screen) else {
            return;
        };
        if screen.width <= 1 || screen.height <= 1 {
            return;
        }
        let screen_points = screen.portrait_points();
        if let Some(raster) = &self.chrome_raster
            && raster.chrome.identifier == identifier
            && (raster.screen_points.0 - screen_points.0).abs() < 0.5
            && (raster.screen_points.1 - screen_points.1).abs() < 0.5
        {
            return;
        }
        let backing_scale = self
            .host
            .as_ref()
            .map_or(2.0, |host| host.backing_scale_factor());
        self.chrome_generation += 1;
        let generation = self.chrome_generation;
        let loading = cx
            .background_executor()
            .spawn(async move { chrome::prepare_chrome(&identifier, screen_points, backing_scale) });
        self._chrome_load = Some(cx.spawn(async move |this, cx| {
            let raster = loading.await;
            let _ = this.update(cx, |this, cx| {
                if this.chrome_generation != generation {
                    return;
                }
                this.chrome_raster = raster.clone();
                if let Some(host) = &this.host {
                    host.set_chrome(raster);
                }
                cx.notify();
            });
        }));
    }

    fn receive(&mut self, update: Update, cx: &mut Context<Self>) {
        let event = match update {
            Update::Event(event, _) => event,
            Update::Disconnected { may_retry } => {
                self.attachment = None;
                self.snapshots.clear();
                if may_retry {
                    self.connect(cx);
                } else {
                    self.set_phase(Phase::Failed(tr!("simulator.service_stopped")), cx);
                }
                return;
            }
        };
        match event {
            Event::Surface {
                width,
                height,
                scale,
                ..
            } => {
                let orientation = self
                    .screen
                    .map(|screen| screen.orientation)
                    .unwrap_or_default();
                self.screen = Some(Screen {
                    width,
                    height,
                    scale,
                    orientation,
                });
                self.screen_retries = 0;
                self.set_phase(Phase::Live, cx);
                self.ensure_chrome_loaded(cx);
                self.refresh_appearance(cx);
            }
            Event::Orientation { orientation, .. } => {
                let changed = self
                    .screen
                    .is_some_and(|screen| screen.orientation != orientation);
                match &mut self.screen {
                    Some(screen) => screen.orientation = orientation,
                    // Orientation arrives just before the first surface.
                    None => {
                        self.screen = Some(Screen {
                            width: 1,
                            height: 1,
                            scale: 1.0,
                            orientation,
                        });
                    }
                }
                if self.device_orientation.is_none() || changed {
                    self.device_orientation = Some(orientation);
                }
                cx.notify();
            }
            Event::DeviceInfo {
                chrome_identifier,
                slow_animations,
                audio_muted,
                ..
            } => {
                self.chrome_identifier = chrome_identifier;
                self.slow_animations = slow_animations;
                self.audio_muted = audio_muted;
                self.ensure_chrome_loaded(cx);
                cx.notify();
            }
            Event::DeviceGone { .. } => {
                self.disconnect();
                self.set_phase(Phase::Shutdown, cx);
                self.refresh(cx);
            }
            Event::Snapshot {
                request,
                nodes,
                truncated,
                ..
            } => {
                if let Some(reply) = self.snapshots.remove(&request) {
                    let _ = reply.try_send(Ok((nodes, truncated)));
                }
            }
            Event::Error {
                request,
                code,
                message,
                ..
            } => {
                if let Some(reply) = request.and_then(|request| self.snapshots.remove(&request)) {
                    let _ = reply.try_send(Err(message));
                    return;
                }
                self.connection_failed(code, message, cx);
            }
            Event::Ready | Event::Damaged { .. } => {}
        }
    }

    fn connection_failed(&mut self, code: ErrorCode, message: String, cx: &mut Context<Self>) {
        match code {
            ErrorCode::UnsupportedXcode => {
                self.disconnect();
                self.set_phase(Phase::Unsupported(message), cx);
            }
            // The service restarts itself, which arrives as a disconnect.
            ErrorCode::XcodeChanged => {}
            ErrorCode::DeviceNotBooted => {
                self.disconnect();
                self.set_phase(Phase::Shutdown, cx);
            }
            // The display appears shortly after the device reports booted.
            ErrorCode::NoScreen if self.screen_retries < SCREEN_RETRIES => {
                self.screen_retries += 1;
                let delay = cx.background_executor().timer(SCREEN_RETRY_DELAY);
                self._operation = Some(cx.spawn(async move |this, cx| {
                    delay.await;
                    let _ = this.update(cx, |this, cx| this.connect(cx));
                }));
            }
            // One failed control or touch does not end a working connection,
            // but surface the reason so failures are never silent.
            ErrorCode::Input if self.is_live() => {
                if !message.is_empty() {
                    self.show_status(message, cx);
                }
            }
            _ => {
                self.disconnect();
                self.set_phase(Phase::Failed(message), cx);
            }
        }
    }

    // Device & View actions.

    fn set_appearance(&mut self, appearance: Appearance, cx: &mut Context<Self>) {
        let (Some(xcode), Some(udid), true) =
            (self.xcode.clone(), self.udid.clone(), self.is_live())
        else {
            return;
        };
        self.appearance = appearance;
        cx.notify();
        let target_udid = udid.clone();
        let running = cx
            .background_executor()
            .spawn(async move { simctl::set_appearance(&xcode, &udid, appearance) });
        cx.spawn(async move |this, cx| {
            if let Err(error) = running.await {
                let _ = this.update(cx, |this, cx| {
                    if this.udid.as_deref() == Some(target_udid.as_str()) {
                        this.show_status(error.to_string(), cx);
                    }
                });
            }
        })
        .detach();
    }

    fn toggle_hardware_keyboard(&mut self, cx: &mut Context<Self>) {
        if !self.is_live() {
            return;
        }
        self.hardware_keyboard = !self.hardware_keyboard;
        let enabled = self.hardware_keyboard;
        self.send(|attachment| Request::SetHardwareKeyboard {
            attachment,
            enabled,
        });
        cx.notify();
    }

    fn toggle_software_keyboard(&self) {
        if self.is_live() {
            self.press_chord(&Chord::command(keys::K));
        }
    }

    fn toggle_audio_muted(&mut self, cx: &mut Context<Self>) {
        if !self.is_live() {
            return;
        }
        self.audio_muted = !self.audio_muted;
        let muted = self.audio_muted;
        self.send(|attachment| Request::SetAudioMuted { attachment, muted });
        cx.notify();
    }

    fn toggle_slow_animations(&mut self, cx: &mut Context<Self>) {
        if !self.is_live() {
            return;
        }
        self.slow_animations = !self.slow_animations;
        let enabled = self.slow_animations;
        self.send(|attachment| Request::SetSlowAnimations {
            attachment,
            enabled,
        });
        cx.notify();
    }

    fn rotate_left(&mut self, cx: &mut Context<Self>) {
        if !self.is_live() {
            return;
        }
        let orientation = self.display_orientation().rotated_left();
        self.device_orientation = Some(orientation);
        self.send(|attachment| Request::Rotate {
            attachment,
            orientation,
        });
        cx.notify();
    }

    fn rotate_right(&mut self, cx: &mut Context<Self>) {
        if !self.is_live() {
            return;
        }
        let orientation = self.display_orientation().rotated_right();
        self.device_orientation = Some(orientation);
        self.send(|attachment| Request::Rotate {
            attachment,
            orientation,
        });
        cx.notify();
    }

    fn trigger_shake(&self) {
        if self.is_live() {
            self.send(|attachment| Request::Shake { attachment });
        }
    }

    fn press_hardware_button(&mut self, button: HardwareButton, cx: &mut Context<Self>) {
        if !self.is_live() {
            return;
        }
        self.send(|attachment| Request::Button {
            attachment,
            button,
            down: true,
        });
        let hold = cx.background_executor().timer(BUTTON_HOLD);
        cx.spawn(async move |this, cx| {
            hold.await;
            let _ = this.update(cx, |this, _| {
                this.send(|attachment| Request::Button {
                    attachment,
                    button,
                    down: false,
                });
            });
        })
        .detach();
    }

    fn toggle_bezel(&mut self, cx: &mut Context<Self>) {
        self.show_bezel = !self.show_bezel;
        self.hovered_button = None;
        self.release_pressed_bezel_button();
        cx.notify();
    }

    fn set_zoom(&mut self, zoom: ZoomMode, cx: &mut Context<Self>) {
        self.zoom = zoom;
        if zoom == ZoomMode::Fit {
            self.pan = (0.0, 0.0);
        }
        cx.notify();
    }

    fn current_scale(&self) -> f64 {
        self.placement
            .borrow()
            .as_ref()
            .map(|p| p.scale)
            .filter(|scale| *scale > 0.0)
            .unwrap_or(1.0)
    }

    fn zoom_in(&mut self, cx: &mut Context<Self>) {
        let next = (self.current_scale() * 1.25).clamp(0.25, 3.0);
        self.set_zoom(ZoomMode::Scale(next), cx);
    }

    fn zoom_out(&mut self, cx: &mut Context<Self>) {
        let next = (self.current_scale() / 1.25).clamp(0.25, 3.0);
        self.set_zoom(ZoomMode::Scale(next), cx);
    }

    fn prompt_add_items(&mut self, cx: &mut Context<Self>) {
        if !self.is_live() {
            return;
        }
        let receiver = cx.prompt_for_paths(PathPromptOptions {
            files: true,
            directories: true,
            multiple: true,
            prompt: Some(tr!("simulator.add_items_prompt").into()),
        });
        cx.spawn(async move |this, cx| {
            if let Ok(Ok(Some(paths))) = receiver.await {
                let _ = this.update(cx, |this, cx| this.add_paths(paths, cx));
            }
        })
        .detach();
    }

    fn add_paths(&mut self, paths: Vec<PathBuf>, cx: &mut Context<Self>) {
        if paths.is_empty() {
            return;
        }
        let (Some(xcode), Some(udid), true) =
            (self.xcode.clone(), self.udid.clone(), self.is_live())
        else {
            return;
        };
        let work = cx
            .background_executor()
            .spawn(async move { simctl::add_items(&xcode, &udid, &paths) });
        cx.spawn(async move |this, cx| {
            let result = work.await;
            let _ = this.update(cx, |this, cx| match result {
                Ok(summary) => {
                    let mut parts = Vec::new();
                    if summary.apps_installed > 0 {
                        parts.push(tr!(
                            "simulator.installed_apps",
                            count = summary.apps_installed
                        ));
                    }
                    if summary.media_added > 0 {
                        parts.push(tr!("simulator.added_media", count = summary.media_added));
                    }
                    if summary.files_copied > 0 {
                        parts.push(tr!("simulator.copied_files", count = summary.files_copied));
                    }
                    if !parts.is_empty() {
                        this.show_status(parts.join(" · "), cx);
                    }
                }
                Err(error) => this.show_status(error.to_string(), cx),
            });
        })
        .detach();
    }

    fn copy_from_device(&mut self, cx: &mut Context<Self>) {
        let (Some(xcode), Some(udid), true) =
            (self.xcode.clone(), self.udid.clone(), self.is_live())
        else {
            return;
        };
        self.press_chord(&Chord::command(keys::C));
        let delay = cx.background_executor().timer(Duration::from_millis(90));
        cx.spawn(async move |this, cx| {
            delay.await;
            let text = cx
                .background_executor()
                .spawn(async move { simctl::get_clipboard(&xcode, &udid) })
                .await;
            if let Ok(text) = text
                && !text.is_empty()
            {
                let _ = this.update(cx, |this, cx| {
                    cx.write_to_clipboard(ClipboardItem::new_string(text));
                    this.show_status(tr!("simulator.copied_from_device"), cx);
                });
            }
        })
        .detach();
    }

    fn paste_to_device(&mut self, cx: &mut Context<Self>) {
        let (Some(xcode), Some(udid), true) =
            (self.xcode.clone(), self.udid.clone(), self.is_live())
        else {
            return;
        };
        let Some(text) = cx
            .read_from_clipboard()
            .and_then(|item| item.text())
            .filter(|text| !text.is_empty())
        else {
            return;
        };
        let copying = cx
            .background_executor()
            .spawn(async move { simctl::set_clipboard(&xcode, &udid, &text) });
        cx.spawn(async move |this, cx| {
            if copying.await.is_ok() {
                let _ = this.update(cx, |this, _| {
                    this.press_chord(&Chord::command(keys::V));
                });
            }
        })
        .detach();
    }

    fn set_location_preset(&mut self, preset: Option<LocationPreset>, cx: &mut Context<Self>) {
        let (Some(xcode), Some(udid), true) =
            (self.xcode.clone(), self.udid.clone(), self.is_live())
        else {
            return;
        };
        self.active_location = preset.map(|p| p.id);
        cx.notify();
        let work = cx.background_executor().spawn(async move {
            match preset {
                Some(p) => simctl::set_location(&xcode, &udid, p.lat, p.lon),
                None => simctl::clear_location(&xcode, &udid),
            }
        });
        cx.spawn(async move |this, cx| {
            let result = work.await;
            let _ = this.update(cx, |this, cx| match result {
                Ok(()) => {
                    let message = match preset {
                        Some(p) => tr!("simulator.location_set", place = tr!(p.label_key)),
                        None => tr!("simulator.location_cleared"),
                    };
                    this.show_status(message, cx);
                }
                Err(error) => this.show_status(error.to_string(), cx),
            });
        })
        .detach();
    }

    fn capture_screenshot_to_composer(&mut self, cx: &mut Context<Self>) {
        let task = self.screenshot(cx);
        let name = self
            .device()
            .map(|d| d.name.clone())
            .unwrap_or_else(|| "simulator".to_owned());
        cx.spawn(async move |this, cx| {
            let result = task.await;
            let _ = this.update(cx, |this, cx| match result {
                Ok(png) => {
                    let filename = format!("{}.png", sanitize_filename(&name));
                    cx.emit(SimulatorEvent::SendScreenshot { filename, png });
                    this.show_status(tr!("simulator.screenshot_attached"), cx);
                }
                Err(error) => this.show_status(error.to_string(), cx),
            });
        })
        .detach();
    }

    fn toggle_recording(&mut self, cx: &mut Context<Self>) {
        if let Some(mut state) = self.recording.take() {
            self._recording_tick = None;
            cx.notify();
            if let Some(handle) = state.handle.take() {
                let stopping = cx.background_executor().spawn(async move { handle.stop() });
                cx.spawn(async move |this, cx| {
                    let result = stopping.await;
                    let _ = this.update(cx, |this, cx| match result {
                        Ok(path) => {
                            let name = path
                                .file_name()
                                .map(|n| n.to_string_lossy().into_owned())
                                .unwrap_or_else(|| path.display().to_string());
                            this.show_status(tr!("simulator.recording_saved", file = name), cx);
                        }
                        Err(error) => this.show_status(error.to_string(), cx),
                    });
                })
                .detach();
            }
            return;
        }
        let (Some(xcode), Some(udid), true) =
            (self.xcode.clone(), self.udid.clone(), self.is_live())
        else {
            return;
        };
        let dir = dirs::desktop_dir()
            .or_else(dirs::home_dir)
            .unwrap_or_else(std::env::temp_dir);
        let stamp = chrono::Local::now().format("%Y-%m-%d at %H.%M.%S");
        let path = dir.join(format!("Simulator Recording {stamp}.mp4"));
        let path_for_spawn = path.clone();
        let starting = cx
            .background_executor()
            .spawn(async move { Recording::start(&xcode, &udid, path_for_spawn) });
        cx.spawn(async move |this, cx| {
            let result = starting.await;
            let _ = this.update(cx, |this, cx| match result {
                Ok(handle) => {
                    this.recording = Some(RecordingState {
                        handle: Some(handle),
                        started_at: Instant::now(),
                        path,
                    });
                    this._recording_tick = Some(cx.spawn(async move |this, cx| {
                        loop {
                            cx.background_executor().timer(Duration::from_secs(1)).await;
                            let keep_going = this
                                .update(cx, |this, cx| {
                                    if this.recording.is_some() {
                                        cx.notify();
                                        true
                                    } else {
                                        false
                                    }
                                })
                                .unwrap_or(false);
                            if !keep_going {
                                break;
                            }
                        }
                    }));
                    cx.notify();
                }
                Err(error) => this.show_status(error.to_string(), cx),
            });
        })
        .detach();
    }

    fn cancel_recording(&mut self) {
        self._recording_tick = None;
        if let Some(mut state) = self.recording.take() {
            let _ = state.handle.take();
            let _ = state.path;
        }
    }

    fn toggle_annotation(&mut self, cx: &mut Context<Self>) {
        if !self.is_live() {
            return;
        }
        if self.annotating {
            self.exit_annotation(cx);
        } else {
            self.end_scroll();
            if let Some(touch) = self.pressed.take() {
                self.touch_points(TouchPhase::Up, touch.primary, touch.second);
            }
            self.annotating = true;
            self.annotations.clear();
            self.drawing_stroke = false;
            self.sending_annotation = false;
            cx.notify();
        }
    }

    fn exit_annotation(&mut self, cx: &mut Context<Self>) {
        if self.annotating || !self.annotations.is_empty() {
            self.annotating = false;
            self.annotations.clear();
            self.drawing_stroke = false;
            self.sending_annotation = false;
            cx.notify();
        }
    }

    fn send_annotated_screenshot(&mut self, cx: &mut Context<Self>) {
        if !self.annotating || self.sending_annotation {
            return;
        }
        let (Some(xcode), Some(udid), true) =
            (self.xcode.clone(), self.udid.clone(), self.is_live())
        else {
            return;
        };
        self.sending_annotation = true;
        cx.notify();
        let strokes = self.annotations.clone();
        let name = self
            .device()
            .map(|d| d.name.clone())
            .unwrap_or_else(|| "simulator".to_owned());
        let task = cx.background_executor().spawn(async move {
            let png = simctl::screenshot(&xcode, &udid)?;
            if strokes.is_empty() {
                return Ok(png);
            }
            composite_annotations(&png, &strokes)
        });
        cx.spawn(async move |this, cx| {
            let result = task.await;
            let _ = this.update(cx, |this, cx| {
                this.sending_annotation = false;
                match result {
                    Ok(png) => {
                        let filename = format!("{}-annotated.png", sanitize_filename(&name));
                        cx.emit(SimulatorEvent::SendScreenshot { filename, png });
                        this.exit_annotation(cx);
                        this.show_status(tr!("simulator.screenshot_attached"), cx);
                    }
                    Err(error) => {
                        this.show_status(error.to_string(), cx);
                        cx.notify();
                    }
                }
            });
        })
        .detach();
    }

    // Input from the user.

    /// Position on the upright screen as fractions, unclamped.
    fn position(&self, point: Point<Pixels>) -> Option<(f64, f64)> {
        let picture = self.picture.get();
        if !self.is_live() || picture.size.width <= px(0.0) || picture.size.height <= px(0.0) {
            return None;
        }
        Some((
            f64::from((point.x - picture.origin.x) / picture.size.width),
            f64::from((point.y - picture.origin.y) / picture.size.height),
        ))
    }

    fn hit_test_bezel_button(&self, point: Point<Pixels>) -> Option<PlacedButton> {
        if !self.show_bezel || !self.is_live() || self.annotating {
            return None;
        }
        let placement = self.placement.borrow();
        let placement = placement.as_ref()?;
        placement
            .buttons
            .iter()
            .find(|btn| btn.hit_bounds.contains(&point))
            .cloned()
    }

    fn release_pressed_bezel_button(&mut self) {
        if let Some(button) = self.pressed_button.take() {
            self.send(|attachment| Request::HidButton {
                attachment,
                usage_page: button.usage_page,
                usage: button.usage,
                down: false,
            });
        }
    }

    fn touch(&self, phase: TouchPhase, point: (f64, f64)) {
        self.touch_points(phase, point, None);
    }

    fn touch_points(&self, phase: TouchPhase, (u, v): (f64, f64), second: Option<(f64, f64)>) {
        if self.screen.is_none() {
            return;
        }
        let orientation = self.display_orientation();
        let (x, y) = orientation.to_framebuffer(u.clamp(0.0, 1.0), v.clamp(0.0, 1.0));
        let second = second.map(|(u2, v2)| {
            orientation.to_framebuffer(u2.clamp(0.0, 1.0), v2.clamp(0.0, 1.0))
        });
        self.send(|attachment| Request::Touch {
            attachment,
            phase,
            x,
            y,
            second,
        });
    }

    fn agent_touch_point(&self, phase: TouchPhase, (u, v): (f64, f64)) {
        let Some(screen) = self.screen else {
            return;
        };
        let (x, y) = screen
            .orientation
            .to_framebuffer(u.clamp(0.0, 1.0), v.clamp(0.0, 1.0));
        self.send(|attachment| Request::Touch {
            attachment,
            phase,
            x,
            y,
            second: None,
        });
    }

    fn mouse_down(&mut self, event: &MouseDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        window.focus(&self.focus_handle, cx);
        if self.annotating {
            if let Some(at) = self.position(event.position)
                && (0.0..=1.0).contains(&at.0)
                && (0.0..=1.0).contains(&at.1)
            {
                self.drawing_stroke = true;
                self.annotations.push(AnnotationStroke {
                    color: self.annotation_color,
                    points: vec![at],
                });
                cx.notify();
            }
            return;
        }

        // Cmd+Option drag pans when zoomed in.
        if self.zoom != ZoomMode::Fit && event.modifiers.platform && event.modifiers.alt {
            self.pan_drag_start = Some((event.position, self.pan));
            return;
        }

        // Bezel hardware buttons sit around the screen (or on the chin).
        if let Some(button) = self.hit_test_bezel_button(event.position) {
            self.hovered_button = Some(button.index);
            self.send(|attachment| Request::HidButton {
                attachment,
                usage_page: button.usage_page,
                usage: button.usage,
                down: true,
            });
            self.pressed_button = Some(button);
            cx.notify();
            return;
        }

        let Some(at) = self.position(event.position) else {
            return;
        };
        if (0.0..=1.0).contains(&at.0) && (0.0..=1.0).contains(&at.1) {
            self.end_scroll();
            let (pinch_mode, second) = if event.modifiers.alt && event.modifiers.shift {
                let offset = (0.12, 0.0);
                let second = (
                    (at.0 + offset.0).clamp(0.02, 0.98),
                    (at.1 + offset.1).clamp(0.02, 0.98),
                );
                (PinchMode::Parallel { offset }, Some(second))
            } else if event.modifiers.alt {
                let second = ((1.0 - at.0).clamp(0.02, 0.98), (1.0 - at.1).clamp(0.02, 0.98));
                (PinchMode::MirrorCenter, Some(second))
            } else {
                (PinchMode::Single, None)
            };
            self.pressed = Some(ActiveTouch {
                primary: at,
                second,
                pinch_mode,
            });
            self.touch_points(TouchPhase::Down, at, second);
            if second.is_some() {
                cx.notify();
            }
        }
    }

    fn mouse_moved(&mut self, event: &MouseMoveEvent, cx: &mut Context<Self>) {
        if self.annotating {
            if self.drawing_stroke
                && let Some(at) = self.position(event.position)
            {
                let clamped = (at.0.clamp(0.0, 1.0), at.1.clamp(0.0, 1.0));
                if let Some(stroke) = self.annotations.last_mut() {
                    let should_push = stroke.points.last().is_none_or(|prev| {
                        let dx = prev.0 - clamped.0;
                        let dy = prev.1 - clamped.1;
                        dx * dx + dy * dy >= 0.00004
                    });
                    if should_push {
                        stroke.points.push(clamped);
                        cx.notify();
                    }
                }
            }
            return;
        }

        if let Some((start_pos, start_pan)) = self.pan_drag_start {
            self.pan = (
                start_pan.0 + f64::from(event.position.x - start_pos.x),
                start_pan.1 + f64::from(event.position.y - start_pos.y),
            );
            cx.notify();
            return;
        }

        if let Some(mut touch) = self.pressed {
            if let Some(at) = self.position(event.position) {
                let second = match touch.pinch_mode {
                    PinchMode::Single => None,
                    PinchMode::MirrorCenter => {
                        Some(((1.0 - at.0).clamp(0.02, 0.98), (1.0 - at.1).clamp(0.02, 0.98)))
                    }
                    PinchMode::Parallel { offset } => Some((
                        (at.0 + offset.0).clamp(0.02, 0.98),
                        (at.1 + offset.1).clamp(0.02, 0.98),
                    )),
                };
                touch.primary = at;
                touch.second = second;
                self.pressed = Some(touch);
                self.touch_points(TouchPhase::Move, at, second);
                if second.is_some() {
                    cx.notify();
                }
            }
            return;
        }

        if self.pressed_button.is_none() {
            let hovered = self.hit_test_bezel_button(event.position).map(|b| b.index);
            if self.hovered_button != hovered {
                self.hovered_button = hovered;
                cx.notify();
            }
        }
    }

    fn mouse_up(&mut self, event: &MouseUpEvent, cx: &mut Context<Self>) {
        if self.drawing_stroke {
            self.drawing_stroke = false;
            cx.notify();
            return;
        }
        if self.pan_drag_start.take().is_some() {
            return;
        }
        if self.pressed_button.is_some() {
            self.release_pressed_bezel_button();
            self.hovered_button = self.hit_test_bezel_button(event.position).map(|b| b.index);
            cx.notify();
            return;
        }
        if let Some(last) = self.pressed.take() {
            let at = self.position(event.position).unwrap_or(last.primary);
            let second = match last.pinch_mode {
                PinchMode::Single => None,
                PinchMode::MirrorCenter => {
                    Some(((1.0 - at.0).clamp(0.02, 0.98), (1.0 - at.1).clamp(0.02, 0.98)))
                }
                PinchMode::Parallel { offset } => Some((
                    (at.0 + offset.0).clamp(0.02, 0.98),
                    (at.1 + offset.1).clamp(0.02, 0.98),
                )),
            };
            self.touch_points(TouchPhase::Up, at, second);
            if last.second.is_some() {
                cx.notify();
            }
        }
    }

    /// Scrolling drags a finger, the only way iOS apps scroll by touch.
    fn scrolled(&mut self, event: &ScrollWheelEvent, window: &mut Window, cx: &mut Context<Self>) {
        cx.stop_propagation();
        if self.annotating || self.pressed.is_some() {
            return;
        }
        // When zoomed in, holding Option scrolls/pans the zoomed viewport.
        if self.zoom != ZoomMode::Fit && event.modifiers.alt {
            let delta = event.delta.pixel_delta(window.line_height());
            self.pan = (
                self.pan.0 + f64::from(delta.x),
                self.pan.1 + f64::from(delta.y),
            );
            cx.notify();
            return;
        }
        let Some(pointer) = self.position(event.position) else {
            return;
        };
        if event.touch_phase == ScrollPhase::Ended {
            self.end_scroll();
            return;
        }
        // A trackpad keeps sending momentum after the fingers lift. iOS adds
        // its own, so only a new gesture may touch down again.
        let precise = matches!(event.delta, ScrollDelta::Pixels(_));
        if self.scroll.is_none() && precise && event.touch_phase != ScrollPhase::Started {
            return;
        }
        let delta = event.delta.pixel_delta(window.line_height());
        let picture = self.picture.get();
        let step = (
            f64::from(delta.x / picture.size.width),
            f64::from(delta.y / picture.size.height),
        );
        let from = match &self.scroll {
            Some(scroll) => scroll.at,
            None if step == (0.0, 0.0) && event.touch_phase != ScrollPhase::Started => return,
            None => {
                let start = (pointer.0.clamp(0.05, 0.95), pointer.1.clamp(0.1, 0.9));
                self.touch(TouchPhase::Down, start);
                start
            }
        };
        let mut to = (from.0 + step.0, from.1 + step.1);
        // Out of room: lift and carry on from the pointer.
        if !(0.02..=0.98).contains(&to.0) || !(0.05..=0.95).contains(&to.1) {
            self.touch(TouchPhase::Up, from);
            to = (pointer.0.clamp(0.05, 0.95), pointer.1.clamp(0.1, 0.9));
            self.touch(TouchPhase::Down, to);
        } else {
            self.touch(TouchPhase::Move, to);
        }
        self.scroll_generation += 1;
        let generation = self.scroll_generation;
        self.scroll = Some(ScrollTouch { at: to, generation });
        let idle = cx.background_executor().timer(SCROLL_IDLE);
        cx.spawn(async move |this, cx| {
            idle.await;
            let _ = this.update(cx, |this, _| {
                if this
                    .scroll
                    .as_ref()
                    .is_some_and(|scroll| scroll.generation == generation)
                {
                    this.end_scroll();
                }
            });
        })
        .detach();
    }

    fn end_scroll(&mut self) {
        if let Some(scroll) = self.scroll.take() {
            self.touch(TouchPhase::Up, scroll.at);
        }
    }

    fn key_down(&mut self, event: &KeyDownEvent, cx: &mut Context<Self>) {
        if !self.is_live() {
            return;
        }
        if self.annotating {
            if event.keystroke.key == "escape" {
                self.exit_annotation(cx);
                cx.stop_propagation();
            } else if event.keystroke.modifiers.platform
                && !event.keystroke.modifiers.control
                && !event.keystroke.modifiers.alt
                && event.keystroke.key == "z"
            {
                self.annotations.pop();
                cx.notify();
                cx.stop_propagation();
            }
            return;
        }
        // Bridge Mac clipboard on ⌘C / ⌘V when the simulator screen is focused.
        let mods = &event.keystroke.modifiers;
        if mods.platform && !mods.control && !mods.alt && !mods.shift {
            match event.keystroke.key.as_str() {
                "v" => {
                    self.paste_to_device(cx);
                    cx.stop_propagation();
                    return;
                }
                "c" => {
                    self.copy_from_device(cx);
                    cx.stop_propagation();
                    return;
                }
                _ => {}
            }
        }
        if let Some(chord) = keys::chord_for_keystroke(&event.keystroke) {
            self.press_chord(&chord);
            cx.stop_propagation();
        }
    }

    fn press_chord(&self, chord: &Chord) {
        for (usage, down) in chord.strokes() {
            self.send(|attachment| Request::Key {
                attachment,
                usage,
                down,
            });
        }
    }

    // Shared with agents.

    pub fn press_home(&mut self, cx: &mut Context<Self>) -> Task<()> {
        self.send_home(true);
        let hold = cx.background_executor().timer(BUTTON_HOLD);
        cx.spawn(async move |this, cx| {
            hold.await;
            let _ = this.update(cx, |this, _| this.send_home(false));
        })
    }

    fn send_home(&mut self, down: bool) {
        if std::mem::replace(&mut self.home_held, down) == down {
            return;
        }
        self.send(|attachment| Request::Button {
            attachment,
            button: HardwareButton::Home,
            down,
        });
    }

    /// Boots `udid` if needed and shows it. Resolves once the screen is live.
    /// Calling this again while the device is starting waits for the same boot.
    pub fn open_device(&mut self, udid: String, cx: &mut Context<Self>) -> Task<Opened> {
        let same_device = self.udid.as_deref() == Some(udid.as_str());
        if same_device && self.is_live() {
            return Task::ready(Opened {
                boot: None,
                result: Ok(()),
            });
        }
        let (sender, ready) = smol::channel::bounded::<Result<(), String>>(1);
        let ready = async move {
            match ready.recv().await {
                Ok(result) => result.map_err(|message| anyhow!(message)),
                Err(_) => Err(anyhow!("the simulator tab closed")),
            }
        };
        if same_device && let Some(opening) = &mut self.opening {
            opening.waiters.push(sender);
            let boot = opening.boot.clone();
            return cx.spawn(async move |_, _| {
                let result = ready.await;
                Opened {
                    boot: boot.get(),
                    result,
                }
            });
        }

        self.finish_opening(Err(OTHER_DEVICE.to_owned()));
        self.start_over();
        self.udid = Some(udid.clone());
        self.set_phase(Phase::Booting, cx);
        let boot = Rc::new(Cell::new(None));
        self.opening = Some(Opening {
            boot: boot.clone(),
            waiters: vec![sender],
        });
        let booting = cx.background_executor().spawn(async move {
            let xcode = match xcode::detect() {
                XcodeStatus::Ready(xcode) => xcode,
                XcodeStatus::Missing => return Err(anyhow!("Xcode is not installed")),
                XcodeStatus::TooOld { version } => {
                    return Err(anyhow!(
                        "Xcode {version} is selected, but simulators need Xcode {} or later",
                        xcode::OLDEST_SUPPORTED_MAJOR
                    ));
                }
            };
            let devices = simctl::list_devices(&xcode)?;
            if !devices.iter().any(|device| device.udid == udid) {
                return Err(anyhow!("no available iOS simulator has the UDID {udid}"));
            }
            let boot = simctl::boot(&xcode, &udid)?;
            let devices = simctl::list_devices(&xcode)?;
            Ok((xcode, devices, boot))
        });
        cx.spawn(async move |this, cx| {
            let booted = booting.await;
            if let Ok((_, _, started)) = &booted {
                boot.set(*started);
            }
            let _ = this.update(cx, |this, cx| {
                // The tab may have turned to another device since.
                let current = this
                    .opening
                    .as_ref()
                    .is_some_and(|opening| Rc::ptr_eq(&opening.boot, &boot));
                if !current {
                    return;
                }
                match booted {
                    Ok((xcode, devices, _)) => {
                        this.xcode = Some(xcode);
                        this.devices = Rc::new(devices);
                        this.connect(cx);
                    }
                    Err(error) => this.set_phase(Phase::Failed(error.to_string()), cx),
                }
            });
            let result = ready.await;
            Opened {
                boot: boot.get(),
                result,
            }
        })
    }

    pub fn perform(
        &mut self,
        gesture: Gesture,
        cx: &mut Context<Self>,
    ) -> Task<anyhow::Result<()>> {
        if !self.is_live() {
            return Task::ready(Err(anyhow!("the simulator is not running")));
        }
        self.end_scroll();
        self.release_input();
        cx.spawn(async move |this, cx| {
            let (from, to, hold, duration) = match gesture {
                Gesture::Tap { at, hold } => (at, at, hold.max(TAP_HOLD), Duration::ZERO),
                Gesture::Swipe {
                    from,
                    to,
                    hold,
                    duration,
                } => (from, to, hold, duration.max(MOVE_INTERVAL)),
            };
            this.update(cx, |this, _| {
                this.agent_touch = Some(from);
                this.agent_touch_point(TouchPhase::Down, from);
            })?;
            cx.background_executor().timer(hold).await;
            let steps = (duration.as_millis() / MOVE_INTERVAL.as_millis()) as u32;
            for step in 1..=steps {
                cx.background_executor().timer(MOVE_INTERVAL).await;
                let progress = f64::from(step) / f64::from(steps);
                let at = (
                    from.0 + (to.0 - from.0) * progress,
                    from.1 + (to.1 - from.1) * progress,
                );
                this.update(cx, |this, _| {
                    this.agent_touch = Some(at);
                    this.agent_touch_point(TouchPhase::Move, at);
                })?;
            }
            this.update(cx, |this, _| {
                this.agent_touch = None;
                this.agent_touch_point(TouchPhase::Up, to);
            })?;
            Ok(())
        })
    }

    /// Lets go of whatever an interrupted agent action still holds.
    pub fn release_input(&mut self) {
        if let Some(at) = self.agent_touch.take() {
            self.agent_touch_point(TouchPhase::Up, at);
        }
        self.send_home(false);
    }

    /// Types text the device's keyboard can produce, and pastes anything
    /// else, which replaces the device's clipboard.
    pub fn type_text(&mut self, text: String, cx: &mut Context<Self>) -> Task<anyhow::Result<()>> {
        if !self.is_live() {
            return Task::ready(Err(anyhow!("the simulator is not running")));
        }
        if let Some(chords) = keys::chords_for_text(&text) {
            return cx.spawn(async move |this, cx| {
                for chord in chords {
                    this.update(cx, |this, _| this.press_chord(&chord))?;
                    cx.background_executor()
                        .timer(Duration::from_millis(12))
                        .await;
                }
                Ok(())
            });
        }
        let (Some(xcode), Some(udid)) = (self.xcode.clone(), self.udid.clone()) else {
            return Task::ready(Err(anyhow!("the simulator is not running")));
        };
        let copying = cx
            .background_executor()
            .spawn(async move { simctl::set_clipboard(&xcode, &udid, &text) });
        cx.spawn(async move |this, cx| {
            copying.await?;
            this.update(cx, |this, _| this.press_chord(&Chord::command(keys::V)))?;
            Ok(())
        })
    }

    pub fn screenshot(&self, cx: &App) -> Task<anyhow::Result<Vec<u8>>> {
        let (Some(xcode), Some(udid), true) =
            (self.xcode.clone(), self.udid.clone(), self.is_live())
        else {
            return Task::ready(Err(anyhow!("the simulator is not running")));
        };
        cx.background_executor()
            .spawn(async move { simctl::screenshot(&xcode, &udid) })
    }

    /// The frontmost app's elements, and whether the list was cut short.
    pub fn snapshot(
        &mut self,
        max_nodes: usize,
        cx: &mut Context<Self>,
    ) -> Task<anyhow::Result<(Vec<SnapshotNode>, bool)>> {
        if !self.is_live() {
            return Task::ready(Err(anyhow!("the simulator is not running")));
        }
        self.next_snapshot += 1;
        let request = self.next_snapshot;
        let (sender, reply) = smol::channel::bounded(1);
        self.snapshots.insert(request, sender);
        self.send(|attachment| Request::Snapshot {
            attachment,
            request,
            max_nodes,
        });
        let timeout = cx.background_executor().timer(SNAPSHOT_TIMEOUT);
        cx.spawn(async move |this, cx| {
            let result = smol::future::or(
                async {
                    reply
                        .recv()
                        .await
                        .unwrap_or_else(|_| Err("the simulator disconnected".to_owned()))
                },
                async {
                    timeout.await;
                    Err("the simulator took too long to describe its screen".to_owned())
                },
            )
            .await;
            let _ = this.update(cx, |this, _| this.snapshots.remove(&request));
            result.map_err(|message| anyhow!(message))
        })
    }

    pub fn xcode(&self) -> Option<Xcode> {
        self.xcode.clone()
    }

    // Rendering.

    fn icon_button(
        &self,
        id: &'static str,
        focus: &FocusHandle,
        icon_path: &'static str,
        icon_color: Option<Hsla>,
        enabled: bool,
        active: bool,
        label: String,
        on_activate: impl Fn(&mut Self, &mut Window, &mut Context<Self>) + Clone + 'static,
        cx: &mut Context<Self>,
    ) -> Stateful<Div> {
        let theme = Theme::current(cx);
        let base = div()
            .id(id)
            .track_focus(focus)
            .tab_index(0)
            .tab_stop(enabled)
            .size(px(28.0))
            .rounded(px(7.0))
            .flex_none()
            .flex()
            .items_center()
            .justify_center()
            .cursor_default()
            .border_1()
            .border_color(theme.accent.opacity(0.0))
            .focus_visible(|style| style.border_color(theme.accent));
        if !enabled {
            return base.child(icon(icon_path, 15.0, theme.text_ghost));
        }
        let color = icon_color.unwrap_or(theme.text_secondary);
        let on_key = on_activate.clone();
        base.when(active, |style| style.bg(theme.overlay))
            .hover(|style| style.bg(theme.overlay))
            .active(|style| style.bg(theme.overlay_strong))
            .child(icon(icon_path, 15.0, color))
            .tooltip(Tooltip::text(label))
            .on_click(cx.listener(move |this, _, window, cx| {
                on_activate(this, window, cx);
                cx.stop_propagation();
            }))
            .on_key_down(cx.listener(move |this, event: &KeyDownEvent, window, cx| {
                if is_activation(event) {
                    on_key(this, window, cx);
                    cx.stop_propagation();
                }
            }))
    }

    fn render_toolbar(&self, cx: &mut Context<Self>) -> Div {
        let theme = Theme::current(cx);
        let live = self.is_live();
        let label = self.device().map_or_else(
            || tr!("simulator.choose_device"),
            |device| format!("{} · {}", device.name, device.runtime),
        );
        let devices = self.devices.clone();
        let selected = self.udid.clone();
        let view = cx.entity().downgrade();
        let picker = scrollable_dropdown_menu(
            MenuChip::new("simulator-device")
                .icon("icons/ant/mobile-app.svg", theme.text_secondary)
                .label(label)
                .disabled(self.devices.is_empty())
                .selected(self.device_menu.is_open()),
            "simulator-device-menu",
            &self.device_menu,
            MenuAlign::BelowLeft,
            move |_| {
                let mut items = Vec::new();
                let mut group = None;
                for device in devices.iter() {
                    // The list is sorted, so each heading appears once.
                    let heading = if device.is_booted() {
                        tr!("simulator.booted")
                    } else {
                        device.runtime.clone()
                    };
                    if group.as_ref() != Some(&heading) {
                        items.push(MenuItem::Header(heading.clone().into()));
                        group = Some(heading);
                    }
                    let label = if device.is_booted() {
                        format!("{} · {}", device.name, device.runtime)
                    } else {
                        device.name.clone()
                    };
                    let view = view.clone();
                    let udid = device.udid.clone();
                    items.push(
                        MenuItem::new(label, move |_, cx| {
                            let _ =
                                view.update(cx, |this, cx| this.choose_device(udid.clone(), cx));
                        })
                        .selected(selected.as_deref() == Some(device.udid.as_str())),
                    );
                }
                items
            },
        );

        let appearance = self.appearance;
        let hardware_keyboard = self.hardware_keyboard;
        let audio_muted = self.audio_muted;
        let slow_animations = self.slow_animations;
        let view_device = cx.entity().downgrade();
        let device_actions = dropdown_menu(
            MenuChip::new("simulator-device-actions")
                .label(tr!("simulator.menu_device"))
                .disabled(!live)
                .selected(self.device_actions_menu.is_open()),
            "simulator-device-actions-menu",
            &self.device_actions_menu,
            MenuAlign::BelowRight,
            move |_| {
                let appearance_label = match appearance {
                    Appearance::Light => tr!("simulator.appearance_light"),
                    Appearance::Dark => tr!("simulator.appearance_dark"),
                };
                let app_view = view_device.clone();
                let kb_view = view_device.clone();
                let add_view = view_device.clone();
                let mute_view = view_device.clone();
                let slow_view = view_device.clone();
                let lock_view = view_device.clone();
                let shake_view = view_device.clone();
                let shutdown_view = view_device.clone();
                vec![
                    MenuItem::submenu(tr!("simulator.appearance"), move |_| {
                        let light_view = app_view.clone();
                        let dark_view = app_view.clone();
                        vec![
                            MenuItem::new(tr!("simulator.appearance_light"), move |_, cx| {
                                let _ = light_view.update(cx, |this, cx| {
                                    this.set_appearance(Appearance::Light, cx)
                                });
                            })
                            .selected(appearance == Appearance::Light),
                            MenuItem::new(tr!("simulator.appearance_dark"), move |_, cx| {
                                let _ = dark_view.update(cx, |this, cx| {
                                    this.set_appearance(Appearance::Dark, cx)
                                });
                            })
                            .selected(appearance == Appearance::Dark),
                        ]
                    })
                    .detail(appearance_label)
                    .disabled(!live),
                    MenuItem::submenu(tr!("simulator.keyboard"), move |_| {
                        let hw_view = kb_view.clone();
                        let sw_view = kb_view.clone();
                        let tab_view = kb_view.clone();
                        let copy_view = kb_view.clone();
                        let paste_view = kb_view.clone();
                        vec![
                            MenuItem::new(tr!("simulator.hardware_keyboard"), move |_, cx| {
                                let _ = hw_view
                                    .update(cx, |this, cx| this.toggle_hardware_keyboard(cx));
                            })
                            .selected(hardware_keyboard),
                            MenuItem::new(tr!("simulator.software_keyboard"), move |_, cx| {
                                let _ = sw_view.update(cx, |this, _| {
                                    this.toggle_software_keyboard();
                                });
                            }),
                            MenuItem::new(tr!("simulator.send_tab"), move |_, cx| {
                                let _ = tab_view.update(cx, |this, _| {
                                    this.press_chord(&Chord::plain(keys::TAB));
                                });
                            }),
                            MenuItem::Separator,
                            MenuItem::new(tr!("simulator.copy_from_device"), move |_, cx| {
                                let _ =
                                    copy_view.update(cx, |this, cx| this.copy_from_device(cx));
                            }),
                            MenuItem::new(tr!("simulator.paste_to_device"), move |_, cx| {
                                let _ =
                                    paste_view.update(cx, |this, cx| this.paste_to_device(cx));
                            }),
                        ]
                    })
                    .disabled(!live),
                    MenuItem::new(tr!("simulator.add_items"), move |_, cx| {
                        let _ = add_view.update(cx, |this, cx| this.prompt_add_items(cx));
                    })
                    .disabled(!live),
                    MenuItem::Separator,
                    MenuItem::new(tr!("simulator.mute_sound"), move |_, cx| {
                        let _ = mute_view.update(cx, |this, cx| this.toggle_audio_muted(cx));
                    })
                    .selected(audio_muted)
                    .disabled(!live),
                    MenuItem::new(tr!("simulator.slow_animations"), move |_, cx| {
                        let _ = slow_view.update(cx, |this, cx| this.toggle_slow_animations(cx));
                    })
                    .selected(slow_animations)
                    .disabled(!live),
                    MenuItem::Separator,
                    MenuItem::new(tr!("simulator.lock"), move |_, cx| {
                        let _ = lock_view.update(cx, |this, cx| {
                            this.press_hardware_button(HardwareButton::Lock, cx)
                        });
                    })
                    .disabled(!live),
                    MenuItem::new(tr!("simulator.shake"), move |_, cx| {
                        let _ = shake_view.update(cx, |this, _| this.trigger_shake());
                    })
                    .disabled(!live),
                    MenuItem::new(tr!("simulator.shut_down"), move |_, cx| {
                        let _ = shutdown_view.update(cx, |this, cx| this.shut_down(cx));
                    })
                    .disabled(!live),
                ]
            },
        );

        let show_bezel = self.show_bezel;
        let zoom = self.zoom;
        let view_menu_ref = cx.entity().downgrade();
        let view_actions = dropdown_menu(
            MenuChip::new("simulator-view-actions")
                .label(tr!("simulator.menu_view"))
                .disabled(!live)
                .selected(self.view_menu.is_open()),
            "simulator-view-actions-menu",
            &self.view_menu,
            MenuAlign::BelowRight,
            move |_| {
                let bezel_view = view_menu_ref.clone();
                let fit_view = view_menu_ref.clone();
                let actual_view = view_menu_ref.clone();
                let zoom_in_view = view_menu_ref.clone();
                let zoom_out_view = view_menu_ref.clone();
                let left_view = view_menu_ref.clone();
                let right_view = view_menu_ref.clone();
                vec![
                    MenuItem::new(tr!("simulator.show_bezel"), move |_, cx| {
                        let _ = bezel_view.update(cx, |this, cx| this.toggle_bezel(cx));
                    })
                    .selected(show_bezel),
                    MenuItem::Separator,
                    MenuItem::new(tr!("simulator.zoom_fit"), move |_, cx| {
                        let _ = fit_view.update(cx, |this, cx| this.set_zoom(ZoomMode::Fit, cx));
                    })
                    .selected(zoom == ZoomMode::Fit),
                    MenuItem::new(tr!("simulator.zoom_actual"), move |_, cx| {
                        let _ = actual_view
                            .update(cx, |this, cx| this.set_zoom(ZoomMode::Scale(1.0), cx));
                    })
                    .selected(matches!(zoom, ZoomMode::Scale(s) if (s - 1.0).abs() < 0.01)),
                    MenuItem::new(tr!("simulator.zoom_in"), move |_, cx| {
                        let _ = zoom_in_view.update(cx, |this, cx| this.zoom_in(cx));
                    }),
                    MenuItem::new(tr!("simulator.zoom_out"), move |_, cx| {
                        let _ = zoom_out_view.update(cx, |this, cx| this.zoom_out(cx));
                    }),
                    MenuItem::Separator,
                    MenuItem::new(tr!("simulator.rotate_left"), move |_, cx| {
                        let _ = left_view.update(cx, |this, cx| this.rotate_left(cx));
                    })
                    .disabled(!live),
                    MenuItem::new(tr!("simulator.rotate_right"), move |_, cx| {
                        let _ = right_view.update(cx, |this, cx| this.rotate_right(cx));
                    })
                    .disabled(!live),
                ]
            },
        );

        div()
            .h(px(TOOLBAR_HEIGHT))
            .flex_none()
            .px(px(10.0))
            .flex()
            .items_center()
            .gap(px(4.0))
            .border_b_1()
            .border_color(theme.border)
            .child(div().flex_1().min_w_0().flex().child(picker))
            .child(device_actions)
            .child(view_actions)
    }

    fn render_bottom_pill(&self, cx: &mut Context<Self>) -> Div {
        let theme = Theme::current(cx);
        let live = self.is_live();

        let pill = if self.annotating {
            let color_swatches = AnnotationColor::ALL.into_iter().map(|color| {
                let selected = self.annotation_color == color;
                let id = match color {
                    AnnotationColor::Red => "simulator-annotate-red",
                    AnnotationColor::Blue => "simulator-annotate-blue",
                    AnnotationColor::Amber => "simulator-annotate-amber",
                };
                div()
                    .id(id)
                    .size(px(24.0))
                    .rounded(px(6.0))
                    .flex()
                    .items_center()
                    .justify_center()
                    .when(selected, |s| s.bg(theme.overlay_strong))
                    .hover(|s| s.bg(theme.overlay))
                    .child(
                        div()
                            .size(px(12.0))
                            .rounded_full()
                            .bg(color.hsla())
                            .border_1()
                            .border_color(theme.border_strong),
                    )
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.annotation_color = color;
                        cx.notify();
                        cx.stop_propagation();
                    }))
            });
            let can_undo = !self.annotations.is_empty() && !self.sending_annotation;
            div()
                .flex()
                .items_center()
                .gap(px(2.0))
                .children(color_swatches)
                .child(
                    div()
                        .w(px(1.0))
                        .h(px(16.0))
                        .mx(px(4.0))
                        .bg(theme.border),
                )
                .child(self.icon_button(
                    "simulator-annotate-undo",
                    &self.home_focus,
                    "icons/ant/undo.svg",
                    None,
                    can_undo,
                    false,
                    tr!("simulator.annotate_undo"),
                    |this, _, cx| {
                        this.annotations.pop();
                        cx.notify();
                    },
                    cx,
                ))
                .child(self.icon_button(
                    "simulator-annotate-clear",
                    &self.rotate_focus,
                    "icons/ant/trash.svg",
                    None,
                    can_undo,
                    false,
                    tr!("simulator.annotate_clear"),
                    |this, _, cx| {
                        this.annotations.clear();
                        cx.notify();
                    },
                    cx,
                ))
                .child(
                    div()
                        .w(px(1.0))
                        .h(px(16.0))
                        .mx(px(4.0))
                        .bg(theme.border),
                )
                .child(self.icon_button(
                    "simulator-annotate-cancel",
                    &self.screenshot_focus,
                    "icons/ant/x.svg",
                    None,
                    !self.sending_annotation,
                    false,
                    tr!("simulator.annotate_cancel"),
                    |this, _, cx| this.exit_annotation(cx),
                    cx,
                ))
                .child(self.icon_button(
                    "simulator-annotate-send",
                    &self.annotate_focus,
                    "icons/ant/check.svg",
                    Some(theme.accent),
                    !self.sending_annotation,
                    false,
                    tr!("simulator.annotate_send"),
                    |this, _, cx| this.send_annotated_screenshot(cx),
                    cx,
                ))
        } else {
            let recording_elapsed = self.recording.as_ref().map(|r| {
                let secs = r.started_at.elapsed().as_secs();
                format!("{}:{:02}", secs / 60, secs % 60)
            });
            let active_location = self.active_location;
            let loc_view = cx.entity().downgrade();
            let location_button = dropdown_menu(
                div()
                    .id("simulator-location")
                    .size(px(28.0))
                    .rounded(px(7.0))
                    .flex_none()
                    .flex()
                    .items_center()
                    .justify_center()
                    .cursor_default()
                    .border_1()
                    .border_color(theme.accent.opacity(0.0))
                    .focus_visible(|style| style.border_color(theme.accent))
                    .when(self.location_menu.is_open(), |style| {
                        style.bg(theme.overlay_strong)
                    })
                    .hover(|style| style.bg(theme.overlay))
                    .child(icon(
                        "icons/ant/navigation.svg",
                        15.0,
                        if active_location.is_some() {
                            theme.accent
                        } else {
                            theme.text_secondary
                        },
                    ))
                    .tooltip(Tooltip::text(tr!("simulator.location"))),
                "simulator-location-menu",
                &self.location_menu,
                MenuAlign::AboveRight,
                move |_| {
                    let clear_view = loc_view.clone();
                    let mut items = vec![
                        MenuItem::new(tr!("simulator.location_none"), move |_, cx| {
                            let _ = clear_view
                                .update(cx, |this, cx| this.set_location_preset(None, cx));
                        })
                        .selected(active_location.is_none()),
                        MenuItem::Separator,
                    ];
                    for &preset in LOCATION_PRESETS {
                        let v = loc_view.clone();
                        items.push(
                            MenuItem::new(tr!(preset.label_key), move |_, cx| {
                                let _ = v.update(cx, |this, cx| {
                                    this.set_location_preset(Some(preset), cx)
                                });
                            })
                            .selected(active_location == Some(preset.id)),
                        );
                    }
                    items
                },
            );

            div()
                .flex()
                .items_center()
                .gap(px(2.0))
                .child(self.icon_button(
                    "simulator-home",
                    &self.home_focus,
                    "icons/ant/home.svg",
                    None,
                    live,
                    false,
                    tr!("simulator.home"),
                    |this, _, cx| this.press_home(cx).detach(),
                    cx,
                ))
                .child(self.icon_button(
                    "simulator-rotate",
                    &self.rotate_focus,
                    "icons/ant/rotate-cw.svg",
                    None,
                    live,
                    false,
                    tr!("simulator.rotate"),
                    |this, _, cx| this.rotate_right(cx),
                    cx,
                ))
                .child(self.icon_button(
                    "simulator-screenshot",
                    &self.screenshot_focus,
                    "icons/ant/camera.svg",
                    None,
                    live,
                    false,
                    tr!("simulator.screenshot"),
                    |this, _, cx| this.capture_screenshot_to_composer(cx),
                    cx,
                ))
                .child(
                    div()
                        .flex()
                        .items_center()
                        .child(self.icon_button(
                            "simulator-record",
                            &self.record_focus,
                            if recording_elapsed.is_some() {
                                "icons/ant/stop-circle.svg"
                            } else {
                                "icons/ant/video.svg"
                            },
                            recording_elapsed.as_ref().map(|_| theme.danger),
                            live,
                            recording_elapsed.is_some(),
                            if recording_elapsed.is_some() {
                                tr!("simulator.stop_recording")
                            } else {
                                tr!("simulator.record_video")
                            },
                            |this, _, cx| this.toggle_recording(cx),
                            cx,
                        ))
                        .when_some(recording_elapsed, |el, elapsed| {
                            el.child(
                                div()
                                    .pr(px(6.0))
                                    .text_size(sp(11.0))
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(theme.danger)
                                    .child(elapsed),
                            )
                        }),
                )
                .child(location_button)
                .child(self.icon_button(
                    "simulator-annotate",
                    &self.annotate_focus,
                    "icons/ant/pencil.svg",
                    None,
                    live,
                    self.annotating,
                    tr!("simulator.annotate"),
                    |this, _, cx| this.toggle_annotation(cx),
                    cx,
                ))
        };

        let banner_message = self.status_message.clone().or_else(|| {
            self.annotating
                .then(|| tr!("simulator.annotate_hint"))
        });

        div()
            .flex_none()
            .pt(px(4.0))
            .pb(px(14.0))
            .flex()
            .flex_col()
            .items_center()
            .gap(px(6.0))
            .when_some(banner_message, |el, message| {
                el.child(
                    div()
                        .px(px(10.0))
                        .py(px(3.0))
                        .rounded(px(999.0))
                        .bg(theme.menu)
                        .border_1()
                        .border_color(if self.annotating && self.status_message.is_none() {
                            theme.accent.opacity(0.5)
                        } else {
                            theme.border
                        })
                        .text_size(sp(11.0))
                        .text_color(theme.text_secondary)
                        .child(message),
                )
            })
            .child(
                div()
                    .px(px(6.0))
                    .py(px(4.0))
                    .rounded(px(12.0))
                    .bg(theme.menu)
                    .border_1()
                    .border_color(theme.border_strong)
                    .shadow_md()
                    .child(pill),
            )
    }

    fn render_message(
        &self,
        title: String,
        description: String,
        action: Option<(String, fn(&mut Self, &mut Context<Self>))>,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let theme = Theme::current(cx);
        div()
            .flex_1()
            .min_h_0()
            .flex()
            .flex_col()
            .items_center()
            .justify_center()
            .px(px(20.0))
            .pb(px(32.0))
            .child(
                div()
                    .text_size(sp(13.0))
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(theme.text)
                    .child(title),
            )
            .when(!description.is_empty(), |element| {
                element.child(
                    div()
                        .mt(px(6.0))
                        .max_w(px(320.0))
                        .text_center()
                        .text_size(sp(SMALL_UI_FONT_SIZE))
                        .line_height(sp(17.0))
                        .text_color(theme.text_tertiary)
                        .child(description),
                )
            })
            .when_some(action, |element, (label, run)| {
                element.child(
                    div()
                        .id("simulator-primary-action")
                        .track_focus(&self.primary_focus)
                        .tab_index(0)
                        .mt(px(14.0))
                        .h(px(28.0))
                        .px(px(14.0))
                        .rounded(px(7.0))
                        .flex()
                        .items_center()
                        .bg(theme.inverse)
                        .text_size(sp(SMALL_UI_FONT_SIZE))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(theme.on_inverse)
                        .border_1()
                        .border_color(theme.accent.opacity(0.0))
                        .focus_visible(|style| style.border_color(theme.accent))
                        .hover(|style| style.opacity(0.9))
                        .child(label)
                        .on_click(cx.listener(move |this, _, _, cx| run(this, cx)))
                        .on_key_down(cx.listener(move |this, event: &KeyDownEvent, _, cx| {
                            if is_activation(event) {
                                run(this, cx);
                                cx.stop_propagation();
                            }
                        })),
                )
            })
            .into_any_element()
    }

    fn render_progress(&self, title: String, cx: &mut Context<Self>) -> AnyElement {
        let theme = Theme::current(cx);
        div()
            .flex_1()
            .min_h_0()
            .flex()
            .items_center()
            .justify_center()
            .gap(px(8.0))
            .pb(px(32.0))
            .text_size(sp(13.0))
            .text_color(theme.text_secondary)
            // The shared pulse clock, which honors reduced motion.
            .child(motion::spin(icon(
                "icons/loader-circle.svg",
                14.0,
                theme.text_secondary,
            )))
            .child(title)
            .into_any_element()
    }

    fn render_screen(&self, cx: &mut Context<Self>) -> AnyElement {
        let theme = Theme::current(cx);
        let host = self.host.clone();
        let picture = self.picture.clone();
        let placement_cell = self.placement.clone();
        let screen = self.screen;
        let display_orientation = self.display_orientation();
        let chrome = self
            .show_bezel
            .then(|| self.chrome_raster.as_ref().map(|r| r.chrome.clone()))
            .flatten();
        let show_bezel = self.show_bezel && chrome.is_some();
        let zoom = self.zoom;
        let pan = self.pan;
        let hovered_button = self.hovered_button;
        let pressed_button = self.pressed_button.as_ref().map(|b| b.index);
        let focus = self.focus_handle.clone();
        let view = cx.entity().downgrade();
        let active_pinch = self
            .pressed
            .filter(|t| t.second.is_some())
            .map(|t| (t.primary, t.second.unwrap()));
        let annotations = if self.annotating {
            self.annotations.clone()
        } else {
            Vec::new()
        };
        let annotating = self.annotating;

        let show_overlay = annotating || active_pinch.is_some();
        let overlay_placement = self.placement.clone();
        let overlay_accent = theme.accent;

        div()
            .flex_1()
            .min_h_0()
            .flex()
            .flex_col()
            .child(
                div()
                    .id("simulator-screen")
                    .track_focus(&self.focus_handle)
                    .tab_index(0)
                    .key_context("Simulator")
                    .flex_1()
                    .min_h_0()
                    .relative()
                    .when(annotating, |s| s.cursor_crosshair())
                    .when(!annotating && hovered_button.is_some(), |s| s.cursor_pointer())
                    .drag_over::<ExternalPaths>(move |style, _, _, _| {
                        style.border_2().border_color(theme.accent)
                    })
                    .on_drop(cx.listener(|this, paths: &ExternalPaths, _, cx| {
                        this.add_paths(paths.paths().to_vec(), cx);
                    }))
                    .on_action(cx.listener(|this, _: &SendEscape, _, cx| {
                        if this.annotating {
                            this.exit_annotation(cx);
                        } else if this.is_live() {
                            this.press_chord(&Chord::plain(keys::ESCAPE));
                        } else {
                            cx.propagate();
                        }
                    }))
                    .on_key_down(
                        cx.listener(|this, event: &KeyDownEvent, _, cx| this.key_down(event, cx)),
                    )
                    .on_mouse_down(MouseButton::Left, cx.listener(Self::mouse_down))
                    .on_scroll_wheel(cx.listener(Self::scrolled))
                    .child(
                        canvas(
                            move |bounds, _, _| {
                                if let Some(screen) = screen {
                                    let placed = chrome::layout_device(
                                        bounds,
                                        SCREEN_PADDING,
                                        screen.portrait_points(),
                                        display_orientation,
                                        chrome.as_deref(),
                                        zoom,
                                        pan,
                                    );
                                    picture.set(placed.screen_bounds);
                                    *placement_cell.borrow_mut() = Some(placed.clone());
                                    if let Some(host) = &host {
                                        host.set_layout(
                                            Rect {
                                                x: f64::from(bounds.origin.x),
                                                y: f64::from(bounds.origin.y),
                                                width: f64::from(bounds.size.width),
                                                height: f64::from(bounds.size.height),
                                            },
                                            Rect {
                                                x: f64::from(placed.outer_bounds.origin.x),
                                                y: f64::from(placed.outer_bounds.origin.y),
                                                width: f64::from(placed.outer_bounds.size.width),
                                                height: f64::from(placed.outer_bounds.size.height),
                                            },
                                            display_orientation,
                                            placed.scale,
                                            show_bezel,
                                            hovered_button,
                                            pressed_button,
                                        );
                                    }
                                    return Some(placed);
                                }
                                None
                            },
                            move |bounds, placed, window, _| {
                                // Focus ring wraps the outer device (behind the native
                                // view's transparent margin so it never engages the
                                // overlay plane during idle streaming).
                                if let Some(placed) = placed
                                    && focus.is_focused(window)
                                    && !annotating
                                {
                                    let ring = placed.outer_bounds.dilate(px(3.0));
                                    let clamped = ring.intersect(&bounds);
                                    if clamped.size.width > px(0.0)
                                        && clamped.size.height > px(0.0)
                                    {
                                        let max_r = f32::from(
                                            clamped.size.width.min(clamped.size.height),
                                        ) / 2.0;
                                        let radius = if show_bezel {
                                            ((76.0 * placed.scale) as f32).min(max_r)
                                        } else {
                                            10.0_f32.min(max_r)
                                        };
                                        window.paint_quad(
                                            outline(clamped, theme.accent, Default::default())
                                                .corner_radii(px(radius)),
                                        );
                                    }
                                }

                                // Track pointer movement & release even outside the screen.
                                let moving = view.clone();
                                window.on_mouse_event(move |event: &MouseMoveEvent, phase, _, cx| {
                                    if phase.bubble() {
                                        let _ = moving
                                            .update(cx, |this, cx| this.mouse_moved(event, cx));
                                    }
                                });
                                window.on_mouse_event(move |event: &MouseUpEvent, phase, _, cx| {
                                    if phase.bubble() && event.button == MouseButton::Left {
                                        let _ =
                                            view.update(cx, |this, cx| this.mouse_up(event, cx));
                                    }
                                });
                            },
                        )
                        .size_full(),
                    )
                    // Deferred overlay paints into `GPUIOverlayView`, directly
                    // ABOVE the native `SimulatorScreenView`, so annotation
                    // strokes and pinch indicators are visible over the live
                    // simulator screen. Priority 0 keeps menus (1+) above it.
                    .when(show_overlay, move |el| {
                        el.child(
                            deferred(
                                div().absolute().inset_0().child(
                                    canvas(
                                        |_, _, _| {},
                                        move |_, _, window, _| {
                                            let Some(placed) =
                                                overlay_placement.borrow().clone()
                                            else {
                                                return;
                                            };
                                            let screen = placed.screen_bounds;

                                            // Dual-finger indicators while Option-pinching.
                                            if let Some((p1, p2)) = active_pinch {
                                                for (u, v) in [p1, p2] {
                                                    let cx = screen.origin.x
                                                        + screen.size.width * (u as f32);
                                                    let cy = screen.origin.y
                                                        + screen.size.height * (v as f32);
                                                    let dot = Bounds::new(
                                                        gpui::point(cx - px(10.0), cy - px(10.0)),
                                                        gpui::size(px(20.0), px(20.0)),
                                                    );
                                                    window.paint_quad(
                                                        fill(dot, overlay_accent.opacity(0.28))
                                                            .corner_radii(px(10.0)),
                                                    );
                                                    window.paint_quad(
                                                        outline(
                                                            dot,
                                                            overlay_accent,
                                                            Default::default(),
                                                        )
                                                        .corner_radii(px(10.0)),
                                                    );
                                                }
                                            }

                                            // Freehand annotations painted directly over the live screen.
                                            if annotating {
                                                let max_r = f32::from(
                                                    screen.size.width.min(screen.size.height),
                                                ) / 2.0;
                                                let radius = if show_bezel {
                                                    ((54.0 * placed.scale) as f32).min(max_r)
                                                } else {
                                                    8.0_f32.min(max_r)
                                                };
                                                window.paint_quad(
                                                    outline(
                                                        screen,
                                                        overlay_accent.opacity(0.85),
                                                        Default::default(),
                                                    )
                                                    .corner_radii(px(radius)),
                                                );
                                                for stroke in &annotations {
                                                    if stroke.points.is_empty() {
                                                        continue;
                                                    }
                                                    let color = stroke.color.hsla();
                                                    let to_px = |(u, v): (f64, f64)| {
                                                        gpui::point(
                                                            screen.origin.x
                                                                + screen.size.width * (u as f32),
                                                            screen.origin.y
                                                                + screen.size.height * (v as f32),
                                                        )
                                                    };
                                                    if stroke.points.len() == 1 {
                                                        let p = to_px(stroke.points[0]);
                                                        let dot = Bounds::new(
                                                            gpui::point(
                                                                p.x - px(2.5),
                                                                p.y - px(2.5),
                                                            ),
                                                            gpui::size(px(5.0), px(5.0)),
                                                        );
                                                        window.paint_quad(
                                                            fill(dot, color).corner_radii(px(2.5)),
                                                        );
                                                    } else {
                                                        let mut builder =
                                                            PathBuilder::stroke(px(3.5));
                                                        builder.move_to(to_px(stroke.points[0]));
                                                        for &pt in &stroke.points[1..] {
                                                            builder.line_to(to_px(pt));
                                                        }
                                                        if let Ok(path) = builder.build() {
                                                            window.paint_path(path, color);
                                                        }
                                                    }
                                                }
                                            }
                                        },
                                    )
                                    .size_full(),
                                ),
                            )
                            .with_priority(0),
                        )
                    }),
            )
            .child(self.render_bottom_pill(cx))
            .into_any_element()
    }

    fn render_untested_note(&self, cx: &mut Context<Self>) -> Option<Div> {
        let xcode = self.xcode.as_ref()?;
        if self.dismissed_untested_note || !xcode.is_untested() {
            return None;
        }
        let theme = Theme::current(cx);
        Some(
            div()
                .flex_none()
                .px(px(12.0))
                .py(px(6.0))
                .flex()
                .items_center()
                .gap(px(8.0))
                .border_b_1()
                .border_color(theme.border)
                .text_size(sp(SMALL_UI_FONT_SIZE))
                .text_color(theme.text_secondary)
                .child(icon("icons/alert.svg", 12.0, theme.warning))
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .child(tr!("simulator.untested_xcode", version = xcode.version)),
                )
                .child(self.icon_button(
                    "simulator-dismiss-note",
                    &self.note_focus,
                    "icons/x.svg",
                    None,
                    true,
                    false,
                    tr!("simulator.dismiss"),
                    |this, _, cx| {
                        this.dismissed_untested_note = true;
                        cx.notify();
                    },
                    cx,
                )),
        )
    }
}

impl Render for SimulatorView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = Theme::current(cx);
        let body = match self.phase.clone() {
            Phase::Checking => self.render_progress(tr!("simulator.checking"), cx),
            Phase::NoXcode => self.render_message(
                tr!("simulator.no_xcode"),
                tr!(
                    "simulator.no_xcode_description",
                    version = xcode::OLDEST_SUPPORTED_MAJOR
                ),
                Some((tr!("simulator.check_again"), Self::check_again)),
                cx,
            ),
            Phase::XcodeTooOld(version) => self.render_message(
                tr!(
                    "simulator.xcode_too_old",
                    version = xcode::OLDEST_SUPPORTED_MAJOR
                ),
                tr!("simulator.xcode_too_old_description", version = version),
                Some((tr!("simulator.check_again"), Self::check_again)),
                cx,
            ),
            Phase::NoDevices => self.render_message(
                tr!("simulator.no_devices"),
                tr!("simulator.no_devices_description"),
                Some((tr!("simulator.check_again"), Self::check_again)),
                cx,
            ),
            Phase::Shutdown => self.render_message(
                self.device().map_or_else(
                    || tr!("simulator.shut_down_state"),
                    |device| device.name.clone(),
                ),
                tr!("simulator.shut_down_state"),
                Some((tr!("simulator.boot"), Self::boot)),
                cx,
            ),
            Phase::Booting => self.render_progress(tr!("simulator.booting"), cx),
            Phase::ShuttingDown => self.render_progress(tr!("simulator.shutting_down"), cx),
            Phase::Connecting => self.render_progress(tr!("simulator.connecting"), cx),
            Phase::Live => self.render_screen(cx),
            Phase::Unsupported(detail) => self.render_message(
                tr!("simulator.unsupported_xcode"),
                tr!(
                    "simulator.unsupported_xcode_description",
                    version = self
                        .xcode
                        .as_ref()
                        .map_or("?", |xcode| xcode.version.as_str()),
                    detail = detail
                ),
                Some((tr!("simulator.reconnect"), Self::reconnect)),
                cx,
            ),
            Phase::Failed(message) => self.render_message(
                tr!("simulator.failed"),
                message,
                Some((tr!("simulator.reconnect"), Self::reconnect)),
                cx,
            ),
        };
        div()
            .id("simulator-surface")
            .flex_1()
            .min_h_0()
            .w_full()
            .flex()
            .flex_col()
            .bg(theme.surface)
            .child(self.render_toolbar(cx))
            .children(self.render_untested_note(cx))
            .child(body)
    }
}

impl SimulatorView {
    fn check_again(&mut self, cx: &mut Context<Self>) {
        self.set_phase(Phase::Checking, cx);
        self.refresh(cx);
    }

    /// The device may have been shut down or removed since the failure.
    fn reconnect(&mut self, cx: &mut Context<Self>) {
        self.start_over();
        self.check_again(cx);
    }
}

fn is_activation(event: &KeyDownEvent) -> bool {
    !event.keystroke.modifiers.modified()
        && matches!(event.keystroke.key.as_str(), "enter" | "space")
}

fn sanitize_filename(name: &str) -> String {
    let cleaned: String = name
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c.to_ascii_lowercase()
            } else {
                '-'
            }
        })
        .collect();
    let trimmed = cleaned.trim_matches('-');
    if trimmed.is_empty() {
        "simulator".to_owned()
    } else {
        trimmed.to_owned()
    }
}

/// Composites normalized freehand strokes onto a PNG screenshot.
fn composite_annotations(png: &[u8], strokes: &[AnnotationStroke]) -> anyhow::Result<Vec<u8>> {
    let mut img = image::load_from_memory(png)?.to_rgba8();
    let (w, h) = img.dimensions();
    if w == 0 || h == 0 {
        return Ok(png.to_vec());
    }
    let radius = ((w.min(h) as f64) / 160.0).clamp(3.0, 14.0);
    for stroke in strokes {
        if stroke.points.is_empty() {
            continue;
        }
        let color = image::Rgba(stroke.color.rgba());
        let to_px = |(u, v): (f64, f64)| (u * (w - 1) as f64, v * (h - 1) as f64);
        if stroke.points.len() == 1 {
            let (x, y) = to_px(stroke.points[0]);
            paint_disc(&mut img, x, y, radius, color);
        } else {
            for pair in stroke.points.windows(2) {
                let (x0, y0) = to_px(pair[0]);
                let (x1, y1) = to_px(pair[1]);
                let dist = ((x1 - x0).hypot(y1 - y0)).max(1.0);
                let steps = (dist / (radius * 0.35).max(1.0)).ceil() as usize;
                for i in 0..=steps {
                    let t = i as f64 / steps.max(1) as f64;
                    paint_disc(
                        &mut img,
                        x0 + (x1 - x0) * t,
                        y0 + (y1 - y0) * t,
                        radius,
                        color,
                    );
                }
            }
        }
    }
    let mut out = Vec::new();
    let mut cursor = std::io::Cursor::new(&mut out);
    image::DynamicImage::ImageRgba8(img).write_to(&mut cursor, image::ImageFormat::Png)?;
    Ok(out)
}

fn paint_disc(img: &mut image::RgbaImage, cx: f64, cy: f64, r: f64, color: image::Rgba<u8>) {
    let (w, h) = img.dimensions();
    let min_x = (cx - r).floor().max(0.0) as u32;
    let max_x = (cx + r).ceil().min((w - 1) as f64) as u32;
    let min_y = (cy - r).floor().max(0.0) as u32;
    let max_y = (cy + r).ceil().min((h - 1) as f64) as u32;
    let r_sq = r * r;
    for y in min_y..=max_y {
        let dy = y as f64 - cy;
        for x in min_x..=max_x {
            let dx = x as f64 - cx;
            if dx * dx + dy * dy <= r_sq {
                img.put_pixel(x, y, color);
            }
        }
    }
}

fn native_parent(window: &Window) -> Option<objc2::rc::Retained<NSView>> {
    let RawWindowHandle::AppKit(handle) = HasWindowHandle::window_handle(window).ok()?.as_raw()
    else {
        return None;
    };
    unsafe { objc2::rc::Retained::retain(handle.ns_view.as_ptr().cast::<NSView>()) }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn screen_fits_inside_the_panel_and_keeps_its_shape() {
        let panel = Bounds::new(
            gpui::point(px(100.0), px(40.0)),
            gpui::size(px(400.0), px(900.0)),
        );
        for (orientation, expected_ratio) in [
            (Orientation::Portrait, 402.0 / 874.0),
            (Orientation::LandscapeLeft, 874.0 / 402.0),
        ] {
            let placed = chrome::layout_device(
                panel,
                SCREEN_PADDING,
                (402.0, 874.0),
                orientation,
                None,
                ZoomMode::Fit,
                (0.0, 0.0),
            );
            let picture = placed.screen_bounds;
            assert!(picture.left() >= panel.left() && picture.right() <= panel.right());
            assert!(picture.top() >= panel.top() && picture.bottom() <= panel.bottom());
            let ratio = f64::from(picture.size.width / picture.size.height);
            assert!((ratio - expected_ratio).abs() < 0.01);
        }
        // A panel narrower than the padding must not go negative.
        let tiny = Bounds::new(
            gpui::point(px(0.0), px(0.0)),
            gpui::size(px(10.0), px(10.0)),
        );
        let placed = chrome::layout_device(
            tiny,
            SCREEN_PADDING,
            (402.0, 874.0),
            Orientation::Portrait,
            None,
            ZoomMode::Fit,
            (0.0, 0.0),
        );
        assert_eq!(placed.screen_bounds.size.width, px(0.0));
    }

    #[test]
    fn landscape_screens_swap_their_size() {
        let screen = Screen {
            width: 1206,
            height: 2622,
            scale: 3.0,
            orientation: Orientation::LandscapeLeft,
        };
        assert_eq!(screen.upright_pixels(), (2622.0, 1206.0));
    }

    #[test]
    fn composite_annotations_paints_strokes_onto_png() {
        let base = image::DynamicImage::ImageRgba8(image::RgbaImage::from_pixel(
            40,
            40,
            image::Rgba([255, 255, 255, 255]),
        ));
        let mut bytes = Vec::new();
        base.write_to(&mut std::io::Cursor::new(&mut bytes), image::ImageFormat::Png)
            .unwrap();
        let strokes = vec![AnnotationStroke {
            color: AnnotationColor::Red,
            points: vec![(0.25, 0.5), (0.75, 0.5)],
        }];
        let out = composite_annotations(&bytes, &strokes).unwrap();
        let decoded = image::load_from_memory(&out).unwrap().to_rgba8();
        assert_eq!(decoded.get_pixel(20, 20).0, AnnotationColor::Red.rgba());
    }
}
