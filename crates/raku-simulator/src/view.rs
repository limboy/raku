use std::cell::Cell;
use std::collections::HashMap;
use std::rc::Rc;
use std::time::Duration;

use anyhow::anyhow;
use gpui::{
    AnyElement, App, Bounds, Context, Div, EventEmitter, FocusHandle, Focusable, FontWeight,
    IntoElement, KeyDownEvent, MouseButton, MouseDownEvent, MouseMoveEvent, MouseUpEvent, Pixels,
    Point, Render, ScrollDelta, ScrollWheelEvent, Stateful, Task, TouchPhase as ScrollPhase,
    Window, actions, canvas, div, outline, prelude::*, px,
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

use crate::client::{self, Attachment, Update};
use crate::host::{Rect, SimulatorHost};
use crate::keys::{self, Chord};
use crate::simctl::{self, Device, DeviceState};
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
const OTHER_DEVICE: &str = "The simulator tab now shows another device";

pub enum SimulatorEvent {
    /// The tab now shows another device, so anything approved for the old
    /// one no longer applies.
    DeviceChanged,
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

pub struct SimulatorView {
    focus_handle: FocusHandle,
    home_focus: FocusHandle,
    primary_focus: FocusHandle,
    note_focus: FocusHandle,
    device_menu: ContextMenuHandle,
    more_menu: ContextMenuHandle,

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

    /// Whether this tab is on screen, as decided by the panel.
    tab_visible: bool,
    window_showing: bool,
    streaming: bool,

    /// Where the user's mouse is holding a finger down.
    pressed: Option<(f64, f64)>,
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
        Self {
            focus_handle: cx.focus_handle(),
            home_focus: cx.focus_handle(),
            primary_focus: cx.focus_handle(),
            note_focus: cx.focus_handle(),
            device_menu,
            more_menu: ContextMenuHandle::new(cx),
            xcode: None,
            dismissed_untested_note: false,
            devices: Rc::default(),
            udid: None,
            phase: Phase::Checking,
            host,
            attachment: None,
            screen: None,
            picture: Rc::default(),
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
        self.device_menu.is_open() || self.more_menu.is_open()
    }

    /// Where the picture is in the window.
    pub fn picture_bounds(&self) -> Bounds<Pixels> {
        self.picture.get()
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
            if let Some(at) = self.pressed.take() {
                self.touch(TouchPhase::Up, at);
            }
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
    }

    fn send(&self, request: impl FnOnce(u64) -> Request) {
        if let Some(attachment) = &self.attachment {
            attachment.send(request);
        }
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

    // Connection.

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
        self.screen = None;
        self.snapshots.clear();
        if let Some(host) = &self.host {
            host.set_visible(false);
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
            }
            Event::Orientation { orientation, .. } => {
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
            // One lost touch or key does not end a working connection.
            ErrorCode::Input if self.is_live() => {}
            _ => {
                self.disconnect();
                self.set_phase(Phase::Failed(message), cx);
            }
        }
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

    fn touch(&self, phase: TouchPhase, (u, v): (f64, f64)) {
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
        });
    }

    fn mouse_down(&mut self, event: &MouseDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        window.focus(&self.focus_handle, cx);
        let Some(at) = self.position(event.position) else {
            return;
        };
        if (0.0..=1.0).contains(&at.0) && (0.0..=1.0).contains(&at.1) {
            self.end_scroll();
            self.pressed = Some(at);
            self.touch(TouchPhase::Down, at);
        }
    }

    fn mouse_moved(&mut self, event: &MouseMoveEvent) {
        if self.pressed.is_some()
            && let Some(at) = self.position(event.position)
        {
            self.pressed = Some(at);
            self.touch(TouchPhase::Move, at);
        }
    }

    fn mouse_up(&mut self, event: &MouseUpEvent) {
        if let Some(last) = self.pressed.take() {
            let at = self.position(event.position).unwrap_or(last);
            self.touch(TouchPhase::Up, at);
        }
    }

    /// Scrolling drags a finger, the only way iOS apps scroll by touch.
    fn scrolled(&mut self, event: &ScrollWheelEvent, window: &mut Window, cx: &mut Context<Self>) {
        cx.stop_propagation();
        if self.pressed.is_some() {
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
                this.touch(TouchPhase::Down, from);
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
                    this.touch(TouchPhase::Move, at);
                })?;
            }
            this.update(cx, |this, _| {
                this.agent_touch = None;
                this.touch(TouchPhase::Up, to);
            })?;
            Ok(())
        })
    }

    /// Lets go of whatever an interrupted agent action still holds.
    pub fn release_input(&mut self) {
        if let Some(at) = self.agent_touch.take() {
            self.touch(TouchPhase::Up, at);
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
        enabled: bool,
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
            .size(px(26.0))
            .rounded(px(6.0))
            .flex_none()
            .flex()
            .items_center()
            .justify_center()
            .cursor_default()
            .border_1()
            .border_color(theme.accent.opacity(0.0))
            .focus_visible(|style| style.border_color(theme.accent));
        if !enabled {
            return base.child(icon(icon_path, 14.0, theme.text_ghost));
        }
        let on_key = on_activate.clone();
        base.hover(|style| style.bg(theme.overlay))
            .active(|style| style.bg(theme.overlay_strong))
            .child(icon(icon_path, 14.0, theme.text_secondary))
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
        let view = cx.entity().downgrade();
        let more = dropdown_menu(
            div()
                .id("simulator-more")
                .size(px(26.0))
                .rounded(px(6.0))
                .flex()
                .items_center()
                .justify_center()
                .border_1()
                .border_color(theme.accent.opacity(0.0))
                .focus_visible(|style| style.border_color(theme.accent))
                .when(self.more_menu.is_open(), |style| {
                    style.bg(theme.overlay_strong)
                })
                .hover(|style| style.bg(theme.overlay))
                .child(icon("icons/ellipsis.svg", 14.0, theme.text_secondary))
                .tooltip(Tooltip::text(tr!("simulator.device_menu"))),
            "simulator-more-menu",
            &self.more_menu,
            MenuAlign::BelowRight,
            move |_| {
                let send_tab = view.clone();
                let shut_down = view.clone();
                vec![
                    MenuItem::new(tr!("simulator.send_tab"), move |_, cx| {
                        let _ = send_tab.update(cx, |this, _| {
                            this.press_chord(&Chord::plain(keys::TAB));
                        });
                    })
                    .disabled(!live),
                    MenuItem::Separator,
                    MenuItem::new(tr!("simulator.shut_down"), move |_, cx| {
                        let _ = shut_down.update(cx, |this, cx| this.shut_down(cx));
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
            .child(self.icon_button(
                "simulator-home",
                &self.home_focus,
                "icons/ant/home.svg",
                live,
                tr!("simulator.home"),
                |this, _, cx| this.press_home(cx).detach(),
                cx,
            ))
            .child(more)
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
        let screen = self.screen;
        let focus = self.focus_handle.clone();
        let view = cx.entity().downgrade();
        div()
            .id("simulator-screen")
            .track_focus(&self.focus_handle)
            .tab_index(0)
            .key_context("Simulator")
            .flex_1()
            .min_h_0()
            .relative()
            .on_action(cx.listener(|this, _: &SendEscape, _, cx| {
                if this.is_live() {
                    this.press_chord(&Chord::plain(keys::ESCAPE));
                } else {
                    cx.propagate();
                }
            }))
            .on_key_down(cx.listener(|this, event: &KeyDownEvent, _, cx| this.key_down(event, cx)))
            .on_mouse_down(MouseButton::Left, cx.listener(Self::mouse_down))
            .on_scroll_wheel(cx.listener(Self::scrolled))
            .child(
                canvas(
                    move |bounds, _, _| {
                        if let (Some(host), Some(screen)) = (&host, screen) {
                            let fitted = fit(bounds, screen.upright_pixels());
                            picture.set(fitted);
                            host.set_layout(
                                Rect {
                                    x: f64::from(fitted.origin.x),
                                    y: f64::from(fitted.origin.y),
                                    width: f64::from(fitted.size.width),
                                    height: f64::from(fitted.size.height),
                                },
                                screen.orientation,
                            );
                            return Some(fitted);
                        }
                        None
                    },
                    move |_, fitted, window, _| {
                        if focus.is_focused(window)
                            && let Some(fitted) = fitted
                        {
                            window.paint_quad(
                                outline(fitted.dilate(px(4.0)), theme.accent, Default::default())
                                    .corner_radii(px(10.0)),
                            );
                        }
                        // A drag keeps going outside the picture.
                        let moving = view.clone();
                        window.on_mouse_event(move |event: &MouseMoveEvent, phase, _, cx| {
                            if phase.bubble() {
                                let _ = moving.update(cx, |this, _| this.mouse_moved(event));
                            }
                        });
                        window.on_mouse_event(move |event: &MouseUpEvent, phase, _, cx| {
                            if phase.bubble() && event.button == MouseButton::Left {
                                let _ = view.update(cx, |this, _| this.mouse_up(event));
                            }
                        });
                    },
                )
                .size_full(),
            )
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
                    true,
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

/// The largest centered rectangle with the screen's shape.
fn fit(bounds: Bounds<Pixels>, (width, height): (f64, f64)) -> Bounds<Pixels> {
    let available_width = (f32::from(bounds.size.width) - 2.0 * SCREEN_PADDING).max(0.0);
    let available_height = (f32::from(bounds.size.height) - 2.0 * SCREEN_PADDING).max(0.0);
    let (width, height) = (width as f32, height as f32);
    let scale = (available_width / width).min(available_height / height);
    let size = gpui::size(px((width * scale).round()), px((height * scale).round()));
    Bounds::new(
        gpui::point(
            (bounds.origin.x + (bounds.size.width - size.width) / 2.0).round(),
            (bounds.origin.y + (bounds.size.height - size.height) / 2.0).round(),
        ),
        size,
    )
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
        for shape in [(1206.0, 2622.0), (2622.0, 1206.0)] {
            let picture = fit(panel, shape);
            assert!(picture.left() >= panel.left() && picture.right() <= panel.right());
            assert!(picture.top() >= panel.top() && picture.bottom() <= panel.bottom());
            let ratio = f64::from(picture.size.width / picture.size.height);
            assert!((ratio - shape.0 / shape.1).abs() < 0.01);
        }
        // A panel narrower than the padding must not go negative.
        let tiny = Bounds::new(
            gpui::point(px(0.0), px(0.0)),
            gpui::size(px(10.0), px(10.0)),
        );
        assert_eq!(fit(tiny, (1206.0, 2622.0)).size.width, px(0.0));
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
}
